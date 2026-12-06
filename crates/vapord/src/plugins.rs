//! Lifecycle plugin manifest loader, observer dispatcher, and capability action router.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;
use vapor_proto::{PluginActionRequest, PluginActionResponse, PluginInfo, PoolEvent};

const DEFAULT_MODE: &str = "hook";
const DEFAULT_TIMEOUT_SECS: u64 = 60;
const DEFAULT_MAX_CONCURRENCY: usize = 1;
const MAX_HOOK_OUTPUT_BYTES: u64 = 1024 * 1024;
const HOOK_TERMINATE_GRACE: Duration = Duration::from_millis(50);
/// How often, at most, the plugins folder is looked at for changes.
const RESCAN_INTERVAL: Duration = Duration::from_secs(1);
/// The longest value a hook gets in one environment variable.
const MAX_ENV_VALUE_BYTES: usize = 4096;
/// The longest failure line kept per plugin.
const MAX_RECORDED_ERROR_BYTES: usize = 300;

/// The hook starts as this group's leader. Keep that child unreaped until all
/// group signals have been sent, so the numeric group ID cannot be reused.
#[cfg(unix)]
struct OwnedHookGroup {
    id: nix::unistd::Pid,
    armed: bool,
}

#[cfg(unix)]
impl OwnedHookGroup {
    /// The caller spawned this child with `Command::process_group(0)` and has
    /// not reaped it. Successful spawn establishes group ownership even if the
    /// leader has already exited: macOS's getpgid then returns ESRCH while its
    /// descendants can still hold the inherited pipes and group alive.
    fn for_spawned_group_leader(child: &Child) -> Result<Self, String> {
        let id = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw)
            .ok_or_else(|| "hook child has no live process identity".to_string())?;
        match nix::unistd::getpgid(Some(id)) {
            Ok(group) if group == id => {}
            // The known spawn contract and unreaped child retain ownership
            // when macOS can no longer look up the exited group leader.
            Err(nix::errno::Errno::ESRCH) => {}
            Ok(_) => return Err("hook child does not own its process group".to_string()),
            Err(err) => return Err(err.to_string()),
        }
        Ok(Self { id, armed: true })
    }

    fn signal(&self, signal: nix::sys::signal::Signal) -> Result<(), String> {
        match nix::sys::signal::killpg(self.id, signal) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(err) => Err(format!(
                "failed sending {signal} to owned hook group: {err}"
            )),
        }
    }

    fn force_stop(&mut self) -> Result<(), String> {
        let result = self.signal(nix::sys::signal::Signal::SIGKILL);
        self.armed = false;
        result
    }
}

#[cfg(unix)]
impl Drop for OwnedHookGroup {
    fn drop(&mut self) {
        if self.armed {
            // Cancellation cannot await a grace period. Enforce this invocation's
            // lifetime before Child's kill-on-drop can reap the group leader.
            let _ = self.signal(nix::sys::signal::Signal::SIGTERM);
            let _ = self.force_stop();
        }
    }
}

/// Parsed plugin manifest loaded from `plugin.toml` or `plugin.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginManifest {
    pub name: String,
    pub command: Vec<String>,
    pub sandbox: Option<String>,
    pub mode: String,
    pub events: Vec<String>,
    pub capabilities: Vec<String>,
    pub timeout_secs: u64,
    pub max_concurrency: usize,
    pub enabled: bool,
    pub manifest_path: PathBuf,
}

impl PluginManifest {
    /// Converts this manifest into the public `PluginInfo` wire representation.
    pub fn to_info(&self) -> PluginInfo {
        PluginInfo {
            name: self.name.clone(),
            mode: self.mode.clone(),
            events: self.events.clone(),
            capabilities: self.capabilities.clone(),
            command: self.command.clone(),
            manifest_path: self.manifest_path.display().to_string(),
            enabled: self.enabled,
            builtin: false,
            last_error: None,
            last_run_secs: None,
        }
    }

    fn validate(self) -> Result<Self, String> {
        if self.name.trim().is_empty() {
            return Err("manifest field 'name' is required and must be non-empty".to_string());
        }
        if self.command.is_empty() || self.command[0].trim().is_empty() {
            return Err(
                "manifest field 'command' must be a non-empty array of strings".to_string(),
            );
        }
        if self.mode != "hook" && self.mode != "worker" && self.mode != "mcp" {
            return Err(format!(
                "manifest field 'mode' must be \"hook\", \"worker\", or \"mcp\", got {:?}",
                self.mode
            ));
        }
        if self
            .sandbox
            .as_deref()
            .is_some_and(|p| !matches!(p, "read-only" | "private-data"))
        {
            return Err("sandbox must be read-only or private-data".into());
        }
        if self.timeout_secs == 0 {
            return Err("manifest field 'timeout_secs' must be >= 1".to_string());
        }
        Ok(self)
    }
}

#[derive(Debug, Deserialize)]
struct RawJsonManifest {
    name: Option<String>,
    command: Option<Vec<String>>,
    sandbox: Option<String>,
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default = "default_timeout_secs")]
    timeout_secs: u64,
    #[serde(default = "default_max_concurrency")]
    max_concurrency: usize,
    #[serde(default = "default_enabled")]
    enabled: bool,
}

fn default_mode() -> String {
    DEFAULT_MODE.to_string()
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

fn default_max_concurrency() -> usize {
    DEFAULT_MAX_CONCURRENCY
}

fn default_enabled() -> bool {
    true
}

/// Returns the default Vapor plugins directory: `<home_dir>/.config/vapor/plugins`.
pub fn default_plugins_dir(home_dir: &Path) -> PathBuf {
    home_dir.join(".config").join("vapor").join("plugins")
}

/// Parses a `plugin.json` manifest.
pub fn parse_plugin_json(raw: &str, manifest_path: PathBuf) -> Result<PluginManifest, String> {
    let parsed: RawJsonManifest =
        serde_json::from_str(raw).map_err(|err| format!("invalid JSON manifest: {err}"))?;
    let name = parsed
        .name
        .ok_or_else(|| "manifest missing required field 'name'".to_string())?;
    let command = parsed
        .command
        .ok_or_else(|| "manifest missing required field 'command'".to_string())?;

    PluginManifest {
        name,
        command,
        sandbox: parsed.sandbox,
        mode: parsed.mode,
        events: parsed.events,
        capabilities: parsed.capabilities,
        timeout_secs: parsed.timeout_secs,
        max_concurrency: parsed.max_concurrency,
        enabled: parsed.enabled,
        manifest_path,
    }
    .validate()
}

/// Parses a `plugin.toml` manifest using a zero-dependency TOML subset parser.
///
/// Supports `key = "string"`, `key = 'literal'`, `key = 123`, `key = true|false`,
/// `key = ["a", "b"]` (single-line or multi-line), `# comments`, and blank lines.
pub fn parse_plugin_toml(raw: &str, manifest_path: PathBuf) -> Result<PluginManifest, String> {
    let mut parser = TomlSubsetParser::new(raw);
    let mut seen_keys = HashSet::new();

    let mut sandbox = None;
    let mut name: Option<String> = None;
    let mut command: Option<Vec<String>> = None;
    let mut mode = DEFAULT_MODE.to_string();
    let mut events = Vec::new();
    let mut capabilities = Vec::new();
    let mut timeout_secs = DEFAULT_TIMEOUT_SECS;
    let mut max_concurrency = DEFAULT_MAX_CONCURRENCY;
    let mut enabled = true;

    while let Some((key, value, line)) = parser.next_entry()? {
        if !seen_keys.insert(key.clone()) {
            return Err(format!("line {line}: duplicate key '{key}'"));
        }
        match key.as_str() {
            "name" => name = Some(value.into_string(&key, line)?),
            "command" => command = Some(value.into_string_array(&key, line)?),
            "sandbox" => sandbox = Some(value.into_string(&key, line)?),
            "mode" => mode = value.into_string(&key, line)?,
            "events" => events = value.into_string_array(&key, line)?,
            "capabilities" => capabilities = value.into_string_array(&key, line)?,
            "timeout_secs" => timeout_secs = value.into_u64(&key, line)?,
            "max_concurrency" => {
                let n = value.into_u64(&key, line)?;
                max_concurrency = usize::try_from(n)
                    .map_err(|_| format!("line {line}: '{key}' value {n} out of range"))?;
            }
            "enabled" => enabled = value.into_bool(&key, line)?,
            _ => {
                // Ignore unknown keys for forward compatibility.
            }
        }
    }

    let name = name.ok_or_else(|| "manifest missing required field 'name'".to_string())?;
    let command = command.ok_or_else(|| "manifest missing required field 'command'".to_string())?;

    PluginManifest {
        name,
        command,
        sandbox,
        mode,
        events,
        capabilities,
        timeout_secs,
        max_concurrency,
        enabled,
        manifest_path,
    }
    .validate()
}

#[derive(Debug)]
enum TomlValue {
    String(String),
    Integer(u64),
    Bool(bool),
    StringArray(Vec<String>),
}

impl TomlValue {
    fn into_string(self, key: &str, line: usize) -> Result<String, String> {
        match self {
            Self::String(s) => Ok(s),
            _ => Err(format!("line {line}: expected string for '{key}'")),
        }
    }

    fn into_string_array(self, key: &str, line: usize) -> Result<Vec<String>, String> {
        match self {
            Self::StringArray(items) => Ok(items),
            _ => Err(format!(
                "line {line}: expected array of strings for '{key}'"
            )),
        }
    }

    fn into_u64(self, key: &str, line: usize) -> Result<u64, String> {
        match self {
            Self::Integer(n) => Ok(n),
            _ => Err(format!("line {line}: expected integer for '{key}'")),
        }
    }

    fn into_bool(self, key: &str, line: usize) -> Result<bool, String> {
        match self {
            Self::Bool(b) => Ok(b),
            _ => Err(format!("line {line}: expected boolean for '{key}'")),
        }
    }
}

struct TomlSubsetParser<'a> {
    src: &'a str,
    pos: usize,
    line: usize,
}

impl<'a> TomlSubsetParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            line: 1,
        }
    }

    fn remaining(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.remaining().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
        }
        Some(ch)
    }

    fn skip_horizontal_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if ch == ' ' || ch == '\t' || ch == '\r' {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(' ' | '\t' | '\r' | '\n') => {
                    self.bump();
                }
                Some('#') => {
                    while let Some(ch) = self.bump() {
                        if ch == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn next_entry(&mut self) -> Result<Option<(String, TomlValue, usize)>, String> {
        self.skip_ws_and_comments();
        if self.peek().is_none() {
            return Ok(None);
        }

        let start_line = self.line;
        let key = self.parse_key()?;
        self.skip_horizontal_ws();
        match self.bump() {
            Some('=') => {}
            Some(other) => {
                return Err(format!(
                    "line {}: expected '=' after key '{}', found {:?}",
                    self.line, key, other
                ));
            }
            None => {
                return Err(format!(
                    "line {}: unexpected end of input after key '{}'",
                    self.line, key
                ));
            }
        }
        self.skip_horizontal_ws();

        let value = self.parse_value()?;
        self.skip_horizontal_ws();
        match self.peek() {
            None => {}
            Some('\n') => {
                self.bump();
            }
            Some('#') => {
                while let Some(ch) = self.bump() {
                    if ch == '\n' {
                        break;
                    }
                }
            }
            Some(other) => {
                return Err(format!(
                    "line {}: unexpected trailing character {:?} after value for '{}'",
                    self.line, other, key
                ));
            }
        }

        Ok(Some((key, value, start_line)))
    }

    fn parse_key(&mut self) -> Result<String, String> {
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                self.bump();
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(format!(
                "line {}: expected key, found {:?}",
                self.line,
                self.peek()
            ));
        }
        Ok(self.src[start..self.pos].to_string())
    }

    fn parse_value(&mut self) -> Result<TomlValue, String> {
        match self.peek() {
            Some('"') => Ok(TomlValue::String(self.parse_basic_string()?)),
            Some('\'') => Ok(TomlValue::String(self.parse_literal_string()?)),
            Some('[') => Ok(TomlValue::StringArray(self.parse_string_array()?)),
            Some(ch) if ch.is_ascii_digit() => Ok(TomlValue::Integer(self.parse_u64()?)),
            Some('t' | 'f') => Ok(TomlValue::Bool(self.parse_bool()?)),
            Some(other) => Err(format!(
                "line {}: unexpected character {:?} at start of value",
                self.line, other
            )),
            None => Err(format!(
                "line {}: expected value, found end of input",
                self.line
            )),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String, String> {
        let start_line = self.line;
        debug_assert_eq!(self.peek(), Some('"'));
        self.bump();

        let mut out = String::new();
        while let Some(ch) = self.bump() {
            match ch {
                '"' => return Ok(out),
                '\\' => match self.bump() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        return Err(format!(
                            "line {}: unsupported escape sequence '\\{}'",
                            self.line, other
                        ));
                    }
                    None => {
                        return Err(format!(
                            "line {start_line}: unterminated escape sequence in string"
                        ));
                    }
                },
                '\n' => {
                    return Err(format!("line {start_line}: unterminated string literal"));
                }
                other => out.push(other),
            }
        }

        Err(format!("line {start_line}: unterminated string literal"))
    }

    fn parse_literal_string(&mut self) -> Result<String, String> {
        let start_line = self.line;
        debug_assert_eq!(self.peek(), Some('\''));
        self.bump();

        let mut out = String::new();
        while let Some(ch) = self.bump() {
            match ch {
                '\'' => return Ok(out),
                '\n' => {
                    return Err(format!(
                        "line {start_line}: unterminated single-quoted string literal"
                    ));
                }
                other => out.push(other),
            }
        }

        Err(format!(
            "line {start_line}: unterminated single-quoted string literal"
        ))
    }

    fn parse_string_array(&mut self) -> Result<Vec<String>, String> {
        let start_line = self.line;
        debug_assert_eq!(self.peek(), Some('['));
        self.bump();

        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            match self.peek() {
                Some(']') => {
                    self.bump();
                    return Ok(items);
                }
                Some('"') => items.push(self.parse_basic_string()?),
                Some('\'') => items.push(self.parse_literal_string()?),
                Some(other) => {
                    return Err(format!(
                        "line {}: expected string or ']' in array, found {:?}",
                        self.line, other
                    ));
                }
                None => {
                    return Err(format!("line {start_line}: unterminated array"));
                }
            }

            self.skip_ws_and_comments();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some(']') => {
                    self.bump();
                    return Ok(items);
                }
                Some(other) => {
                    return Err(format!(
                        "line {}: expected ',' or ']' after array element, found {:?}",
                        self.line, other
                    ));
                }
                None => {
                    return Err(format!("line {start_line}: unterminated array"));
                }
            }
        }
    }

    fn parse_u64(&mut self) -> Result<u64, String> {
        let start_line = self.line;
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_digit() || ch == '_' {
                self.bump();
            } else {
                break;
            }
        }
        let raw = &self.src[start..self.pos];
        let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
        cleaned
            .parse::<u64>()
            .map_err(|err| format!("line {start_line}: invalid integer '{raw}': {err}"))
    }

    fn parse_bool(&mut self) -> Result<bool, String> {
        let start_line = self.line;
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphabetic() {
                self.bump();
            } else {
                break;
            }
        }
        match &self.src[start..self.pos] {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(format!("line {start_line}: invalid boolean '{other}'")),
        }
    }
}

/// Scans `<plugins_dir>/*/{plugin.toml,plugin.json}` in deterministic sorted order.
///
/// Ignores hidden directories (starting with `.`) and skips unreadable or malformed
/// manifests without crashing, logging warnings to stderr.
pub fn discover_plugins(plugins_dir: &Path) -> Vec<PluginManifest> {
    let entries = match std::fs::read_dir(plugins_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            eprintln!(
                "vapord: plugins: unable to read directory {}: {err}",
                plugins_dir.display()
            );
            return Vec::new();
        }
    };

    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(|entry| match entry {
            Ok(entry) => {
                let path = entry.path();
                let name = entry.file_name();
                if name.to_string_lossy().starts_with('.') {
                    return None;
                }
                if path.is_dir() { Some(path) } else { None }
            }
            Err(err) => {
                eprintln!(
                    "vapord: plugins: error reading entry in {}: {err}",
                    plugins_dir.display()
                );
                None
            }
        })
        .collect();

    subdirs.sort();

    let mut manifests = Vec::new();
    for dir in subdirs {
        let toml_path = dir.join("plugin.toml");
        let json_path = dir.join("plugin.json");

        let (manifest_path, is_toml) = if toml_path.is_file() {
            (toml_path, true)
        } else if json_path.is_file() {
            (json_path, false)
        } else {
            continue;
        };

        let raw = match std::fs::read_to_string(&manifest_path) {
            Ok(raw) => raw,
            Err(err) => {
                eprintln!(
                    "vapord: plugins: failed reading {}: {err}",
                    manifest_path.display()
                );
                continue;
            }
        };

        let parsed = if is_toml {
            parse_plugin_toml(&raw, manifest_path.clone())
        } else {
            parse_plugin_json(&raw, manifest_path.clone())
        };

        match parsed {
            Ok(manifest) => manifests.push(manifest),
            Err(err) => {
                eprintln!(
                    "vapord: plugins: skipping malformed manifest {}: {err}",
                    manifest_path.display()
                );
            }
        }
    }

    manifests
}

/// How a plugin's most recent run went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginHealth {
    pub last_error: Option<String>,
    pub last_run_secs: Option<u64>,
}

#[derive(Debug, Clone)]
struct PluginEntry {
    manifest: PluginManifest,
    semaphore: Arc<Semaphore>,
    health: Arc<StdMutex<PluginHealth>>,
}

impl PluginEntry {
    fn new(manifest: PluginManifest) -> Self {
        let permits = manifest.max_concurrency.max(1);
        Self {
            manifest,
            semaphore: Arc::new(Semaphore::new(permits)),
            health: Arc::default(),
        }
    }

    fn runs_hooks(&self) -> bool {
        self.manifest.enabled && self.manifest.mode == "hook"
    }

    fn provides(&self, capability: &str) -> bool {
        self.runs_hooks() && self.manifest.capabilities.iter().any(|c| c == capability)
    }

    /// Records how a run ended, so `vapor plugin ls` can show a plugin that keeps failing.
    fn record(&self, outcome: Result<(), &str>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if let Ok(mut health) = self.health.lock() {
            health.last_run_secs = Some(now);
            health.last_error = outcome.err().map(|err| {
                let mut line = err.lines().next().unwrap_or("").to_string();
                if line.len() > MAX_RECORDED_ERROR_BYTES {
                    let mut end = MAX_RECORDED_ERROR_BYTES;
                    while !line.is_char_boundary(end) {
                        end -= 1;
                    }
                    line.truncate(end);
                }
                line
            });
        }
    }

    fn info(&self) -> PluginInfo {
        let health = self.health.lock().map(|h| h.clone()).unwrap_or_default();
        PluginInfo {
            last_error: health.last_error,
            last_run_secs: health.last_run_secs,
            ..self.manifest.to_info()
        }
    }
}

/// A behavior that ships inside the daemon and is listed beside the plugins, so it can be
/// seen, and replaced by a plugin that declares the same capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinPlugin {
    /// The listed name, `builtin:<name>`.
    pub name: &'static str,
    pub capability: &'static str,
}

/// The built-ins, in listing order.
pub const BUILTIN_PLUGINS: &[BuiltinPlugin] = &[BuiltinPlugin {
    name: "builtin:session-namer",
    capability: "name_task",
}];

/// What the plugins folder looked like when it was last scanned: the newest change time of
/// the folder, each plugin's folder and each manifest, and how many of them there were.
type DirStamp = (Option<std::time::SystemTime>, usize);

fn dir_stamp(plugins_dir: &Path) -> DirStamp {
    let mtime = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    };
    let mut newest = mtime(plugins_dir);
    let mut count = 0;
    if let Ok(entries) = std::fs::read_dir(plugins_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            for candidate in [
                path.clone(),
                path.join("plugin.toml"),
                path.join("plugin.json"),
            ] {
                if let Some(changed) = mtime(&candidate) {
                    count += 1;
                    newest = newest.max(Some(changed));
                }
            }
        }
    }
    (newest, count)
}

#[derive(Debug, Default)]
struct RegistryState {
    entries: Vec<PluginEntry>,
    /// The folder the plugins were discovered in; `None` for a fixed list.
    source_dir: Option<PathBuf>,
    stamp: DirStamp,
    last_check: Option<std::time::Instant>,
    daemon_url: Option<String>,
}

/// Runtime registry of discovered plugins with per-plugin concurrency limits.
///
/// A registry loaded from a folder keeps itself current: a manifest that is added, edited or
/// removed is picked up within a second or two, without restarting the daemon.
#[derive(Debug, Clone, Default)]
pub struct PluginRegistry {
    state: Arc<StdRwLock<RegistryState>>,
}

impl PluginRegistry {
    /// Discovers plugins from `plugins_dir` and constructs a registry that follows it.
    pub fn load_from_dir(plugins_dir: &Path) -> Self {
        let registry = Self::from_manifests(discover_plugins(plugins_dir));
        if let Ok(mut state) = registry.state.write() {
            state.source_dir = Some(plugins_dir.to_path_buf());
            state.stamp = dir_stamp(plugins_dir);
            state.last_check = Some(std::time::Instant::now());
        }
        registry
    }

    /// Builds a registry from an explicit list of manifests.
    pub fn from_manifests(manifests: Vec<PluginManifest>) -> Self {
        let entries = manifests.into_iter().map(PluginEntry::new).collect();
        Self {
            state: Arc::new(StdRwLock::new(RegistryState {
                entries,
                ..RegistryState::default()
            })),
        }
    }

    /// Sets the address plugins reach this daemon at (`VAPOR_DAEMON_URL`).
    pub fn set_daemon_url(&self, url: impl Into<String>) {
        if let Ok(mut state) = self.state.write() {
            state.daemon_url = Some(url.into());
        }
    }

    /// The folder this registry follows, if it was loaded from one.
    pub fn source_dir(&self) -> Option<PathBuf> {
        self.state.read().ok()?.source_dir.clone()
    }

    /// Scans the plugins folder again. Plugins whose manifest did not change keep their
    /// place in line and their recorded health. Returns how many plugins are loaded.
    pub fn reload(&self) -> usize {
        let Some(dir) = self.source_dir() else {
            return self.state.read().map_or(0, |state| state.entries.len());
        };
        let stamp = dir_stamp(&dir);
        let manifests = discover_plugins(&dir);
        let Ok(mut state) = self.state.write() else {
            return 0;
        };
        let mut previous = std::mem::take(&mut state.entries);
        state.entries = manifests
            .into_iter()
            .map(
                |manifest| match previous.iter().position(|old| old.manifest == manifest) {
                    Some(at) => previous.swap_remove(at),
                    None => PluginEntry::new(manifest),
                },
            )
            .collect();
        state.stamp = stamp;
        state.last_check = Some(std::time::Instant::now());
        state.entries.len()
    }

    /// Reloads when the plugins folder changed since it was last scanned. Looks at most
    /// once per [`RESCAN_INTERVAL`], so calling it on every event costs nothing.
    fn refresh_if_changed(&self) {
        let dir = {
            let Ok(state) = self.state.read() else {
                return;
            };
            let Some(dir) = state.source_dir.clone() else {
                return;
            };
            if state
                .last_check
                .is_some_and(|at| at.elapsed() < RESCAN_INTERVAL)
            {
                return;
            }
            dir
        };
        let stamp = dir_stamp(&dir);
        let changed = match self.state.write() {
            Ok(mut state) => {
                state.last_check = Some(std::time::Instant::now());
                state.stamp != stamp
            }
            Err(_) => false,
        };
        if changed {
            self.reload();
        }
    }

    fn entries(&self) -> Vec<PluginEntry> {
        self.refresh_if_changed();
        self.state
            .read()
            .map(|state| state.entries.clone())
            .unwrap_or_default()
    }

    fn base_env(&self, entry: &PluginEntry, event: &str) -> Vec<(String, String)> {
        let mut env = vec![
            ("VAPOR_EVENT".to_string(), event.to_string()),
            ("VAPOR_PLUGIN_NAME".to_string(), entry.manifest.name.clone()),
        ];
        if let Some(dir) = entry.manifest.manifest_path.parent() {
            env.push(("VAPOR_PLUGIN_DIR".to_string(), dir.display().to_string()));
        }
        if let Some(url) = self.state.read().ok().and_then(|s| s.daemon_url.clone()) {
            env.push(("VAPOR_DAEMON_URL".to_string(), url));
        }
        env
    }

    /// Returns public `PluginInfo` summaries: the built-ins, then every discovered plugin.
    /// A built-in is listed as disabled while a discovered plugin provides its capability.
    pub fn list_info(&self) -> Vec<PluginInfo> {
        let entries = self.entries();
        let mut infos: Vec<PluginInfo> = BUILTIN_PLUGINS
            .iter()
            .map(|builtin| PluginInfo {
                name: builtin.name.to_string(),
                mode: "builtin".to_string(),
                events: Vec::new(),
                capabilities: vec![builtin.capability.to_string()],
                command: Vec::new(),
                manifest_path: String::new(),
                enabled: !entries.iter().any(|e| e.provides(builtin.capability)),
                builtin: true,
                last_error: None,
                last_run_secs: None,
            })
            .collect();
        infos.extend(entries.iter().map(PluginEntry::info));
        infos
    }

    /// Finds a plugin manifest by name.
    pub fn find_by_name(&self, name: &str) -> Option<PluginManifest> {
        self.entries()
            .into_iter()
            .find(|entry| entry.manifest.name == name)
            .map(|entry| entry.manifest)
    }

    /// Returns the first enabled `"hook"` plugin declaring `capability`.
    pub fn capability_provider(&self, capability: &str) -> Option<PluginManifest> {
        self.entries()
            .into_iter()
            .find(|entry| entry.provides(capability))
            .map(|entry| entry.manifest)
    }

    /// Returns the name of the first enabled `"hook"` plugin declaring `capability`.
    pub fn active_capability_plugin(&self, capability: &str) -> Option<String> {
        self.capability_provider(capability)
            .map(|manifest| manifest.name)
    }

    /// Non-blocking fan-out of a `PoolEvent` to all enabled `"hook"` plugins subscribed
    /// to `event.event_name()` or `"*"`.
    pub fn dispatch_event(&self, event: &PoolEvent) {
        let event_name = event.event_name();
        if !self.has_subscriber(event_name) {
            return;
        }
        let payload = match serde_json::to_string(event) {
            Ok(json) => json,
            Err(err) => {
                eprintln!("vapord: plugins: failed serializing event '{event_name}': {err}");
                return;
            }
        };
        let env = match event {
            PoolEvent::TaskUpdated(task) => task_env(task),
            _ => Vec::new(),
        };
        self.dispatch_payload(event_name, payload, env);
    }

    /// Whether any enabled `"hook"` plugin subscribes to `event_name` (or to `"*"`).
    pub fn has_subscriber(&self, event_name: &str) -> bool {
        self.entries()
            .iter()
            .any(|entry| entry.subscribes(event_name))
    }

    /// Non-blocking fan-out of an already serialized payload to all enabled `"hook"` plugins
    /// subscribed to `event_name` or `"*"`. `env` is added to each hook's environment.
    pub fn dispatch_payload(&self, event_name: &str, payload: String, env: Vec<(String, String)>) {
        let matching: Vec<PluginEntry> = self
            .entries()
            .into_iter()
            .filter(|entry| entry.subscribes(event_name))
            .collect();
        if matching.is_empty() {
            return;
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            eprintln!(
                "vapord: plugins: cannot dispatch event '{event_name}' without an active Tokio runtime"
            );
            return;
        };

        for entry in matching {
            let payload = payload.clone();
            let event_name = event_name.to_string();
            let mut hook_env = self.base_env(&entry, &event_name);
            hook_env.extend(env.iter().cloned());
            handle.spawn(async move {
                let Ok(_permit) = entry.semaphore.clone().acquire_owned().await else {
                    return;
                };
                let failure = match run_hook_process(&entry.manifest, &payload, &hook_env).await {
                    Ok(output) if output.status.success() => None,
                    Ok(output) => {
                        let stderr_tail = output.stderr.trim();
                        Some(if stderr_tail.is_empty() {
                            format!("exited with {} on event '{event_name}'", output.status)
                        } else {
                            format!(
                                "exited with {} on event '{event_name}': {stderr_tail}",
                                output.status
                            )
                        })
                    }
                    Err(err) => Some(format!("failed on event '{event_name}': {err}")),
                };
                if let Some(ref failure) = failure {
                    eprintln!("vapord: plugins: hook '{}' {failure}", entry.manifest.name);
                }
                entry.record(failure.as_deref().map_or(Ok(()), Err));
            });
        }
    }

    /// Invokes the first enabled `"hook"` plugin providing `capability`, sending `request`
    /// as JSON on stdin and parsing `PluginActionResponse` from stdout.
    pub async fn invoke_action(
        &self,
        capability: &str,
        request: &PluginActionRequest,
    ) -> Result<(String, PluginActionResponse), String> {
        match self.invoke_json_action(capability, request, None).await {
            Some(result) => result,
            None => Err(format!(
                "no enabled hook plugin provides capability '{capability}'"
            )),
        }
    }

    /// Invokes the first enabled `"hook"` plugin providing `capability` with an arbitrary
    /// JSON request/response pair and an optional upper timeout clamp.
    ///
    /// Returns `None` if no enabled `"hook"` plugin declares `capability`.
    pub async fn invoke_json_action<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        capability: &str,
        request: &Req,
        max_timeout: Option<Duration>,
    ) -> Option<Result<(String, Resp), String>> {
        let payload = match serde_json::to_string(request) {
            Ok(json) => json,
            Err(err) => {
                return Some(Err(format!(
                    "failed serializing plugin action request: {err}"
                )));
            }
        };
        let (name, stdout) = match self
            .invoke_raw_action(capability, payload, Vec::new(), max_timeout)
            .await?
        {
            Ok(answer) => answer,
            Err(err) => return Some(Err(err)),
        };
        Some(match parse_json_response::<Resp>(&stdout) {
            Ok(response) => Ok((name, response)),
            Err(_) => {
                let err = format!("plugin '{name}' returned invalid action response");
                self.record_failure(&name, &err);
                Err(err)
            }
        })
    }

    /// Marks `name`'s last run as failed, for an answer that ran but could not be used.
    pub fn record_failure(&self, name: &str, error: &str) {
        if let Some(entry) = self
            .entries()
            .into_iter()
            .find(|entry| entry.manifest.name == name)
        {
            entry.record(Err(error));
        }
    }

    /// Runs the first enabled `"hook"` plugin providing `capability` with `payload` on stdin
    /// and returns its name and what it wrote to stdout. `env` is added to its environment.
    ///
    /// Returns `None` if no enabled `"hook"` plugin declares `capability`.
    pub async fn invoke_raw_action(
        &self,
        capability: &str,
        payload: String,
        env: Vec<(String, String)>,
        max_timeout: Option<Duration>,
    ) -> Option<Result<(String, String), String>> {
        let entry = self
            .entries()
            .into_iter()
            .find(|entry| entry.provides(capability))?;
        let mut hook_env = self.base_env(&entry, capability);
        hook_env.extend(env);

        let manifest_timeout = Duration::from_secs(entry.manifest.timeout_secs.max(1));
        let timeout = match max_timeout {
            Some(limit) => manifest_timeout.min(limit.max(Duration::from_millis(1))),
            None => manifest_timeout,
        };
        let deadline = tokio::time::Instant::now() + timeout;
        let _permit = match tokio::time::timeout_at(
            deadline,
            entry.semaphore.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                return Some(Err(format!(
                    "plugin '{}' semaphore closed",
                    entry.manifest.name
                )));
            }
            Err(_) => {
                let err = format!(
                    "plugin '{}' timed out waiting for a slot",
                    entry.manifest.name
                );
                entry.record(Err(&err));
                return Some(Err(err));
            }
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let output =
            match run_hook_process_with_timeout(&entry.manifest, &payload, remaining, &hook_env)
                .await
            {
                Ok(out) => out,
                Err(err) => {
                    entry.record(Err(&err));
                    return Some(Err(err));
                }
            };

        if !output.status.success() {
            // Plugin output can include request details. Keep daemon diagnostics to
            // plugin identity and exit status instead of echoing arbitrary stderr.
            let err = format!(
                "plugin '{}' exited with {}",
                entry.manifest.name, output.status
            );
            entry.record(Err(&err));
            return Some(Err(err));
        }
        entry.record(Ok(()));
        Some(Ok((entry.manifest.name, output.stdout)))
    }

    /// Runs a named `"hook"` plugin once with `sample_event` on stdin and returns its
    /// exit status and stdout summary (used by `vapor plugin test <name>`).
    pub async fn test_plugin(
        &self,
        name: &str,
        sample_event: &PoolEvent,
    ) -> Result<String, String> {
        let entry = self
            .entries()
            .into_iter()
            .find(|entry| entry.manifest.name == name)
            .ok_or_else(|| format!("plugin '{name}' not found"))?;

        if entry.manifest.mode != "hook" {
            return Err(format!(
                "plugin '{}' has mode '{}'; only 'hook' plugins can be tested via stdio",
                entry.manifest.name, entry.manifest.mode
            ));
        }

        let payload = serde_json::to_string(sample_event)
            .map_err(|err| format!("failed serializing sample event: {err}"))?;
        let mut env = self.base_env(&entry, sample_event.event_name());
        if let PoolEvent::TaskUpdated(task) = sample_event {
            env.extend(task_env(task));
        }

        let _permit = entry
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| format!("plugin '{}' semaphore closed", entry.manifest.name))?;

        let output = match run_hook_process(&entry.manifest, &payload, &env).await {
            Ok(output) => output,
            Err(err) => {
                entry.record(Err(&err));
                return Err(err);
            }
        };
        let stdout = output.stdout.trim();
        let stderr = output.stderr.trim();

        if !output.status.success() {
            let err = if stderr.is_empty() {
                format!(
                    "plugin '{}' exited with {}",
                    entry.manifest.name, output.status
                )
            } else {
                format!(
                    "plugin '{}' exited with {}: {}",
                    entry.manifest.name, output.status, stderr
                )
            };
            entry.record(Err(&err));
            return Err(err);
        }
        entry.record(Ok(()));

        if stdout.is_empty() && stderr.is_empty() {
            Ok(format!("exit={}", output.status))
        } else if stderr.is_empty() {
            Ok(format!("exit={}\n{}", output.status, stdout))
        } else if stdout.is_empty() {
            Ok(format!("exit={}\nstderr: {}", output.status, stderr))
        } else {
            Ok(format!(
                "exit={}\n{}\nstderr: {}",
                output.status, stdout, stderr
            ))
        }
    }
}

impl PluginEntry {
    fn subscribes(&self, event_name: &str) -> bool {
        self.runs_hooks()
            && self
                .manifest
                .events
                .iter()
                .any(|e| e == event_name || e == "*")
    }
}

/// An environment value a hook can take: no NUL bytes, and bounded so a long prompt can
/// never push the process past the system's argument limit.
fn env_value(raw: &str) -> String {
    let mut value: String = raw.chars().filter(|c| *c != '\0').collect();
    if value.len() > MAX_ENV_VALUE_BYTES {
        let mut end = MAX_ENV_VALUE_BYTES;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
    }
    value
}

/// A task's fields as flat environment variables, so a shell hook needs no JSON parser.
pub fn task_env(task: &vapor_proto::TaskRecord) -> Vec<(String, String)> {
    vec![
        ("VAPOR_TASK_ID".to_string(), env_value(&task.id)),
        ("VAPOR_TASK_TITLE".to_string(), env_value(&task.title)),
        ("VAPOR_TASK_PROMPT".to_string(), env_value(&task.prompt)),
        ("VAPOR_TASK_CWD".to_string(), env_value(&task.cwd)),
        ("VAPOR_TASK_PROJECT".to_string(), env_value(&task.project)),
        ("VAPOR_TASK_STATE".to_string(), wire_word(&task.state)),
        ("VAPOR_TASK_PROVIDER".to_string(), wire_word(&task.provider)),
        ("VAPOR_TASK_HEADLINE".to_string(), env_value(&task.headline)),
    ]
}

/// The snake_case word a wire enum serializes as.
pub fn wire_word<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(ToString::to_string))
        .unwrap_or_default()
}

/// Reads a `name_task` answer: `{"title": "..."}`, `{}` to keep the current name, or plain
/// text whose first non-empty line is the title. `Ok(None)` keeps the current name.
pub fn parse_name_answer(stdout: &str) -> Result<Option<String>, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !trimmed.starts_with('{') {
        return Ok(vapor_core::tidy_title(trimmed));
    }
    let value: serde_json::Value = parse_json_response(trimmed)?;
    match value.get("title") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(title)) => Ok(vapor_core::tidy_title(title)),
        Some(_) => Err("`title` must be a string".to_string()),
    }
}

fn parse_json_response<Resp: DeserializeOwned>(stdout: &str) -> Result<Resp, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err("empty stdout".to_string());
    }

    if let Ok(resp) = serde_json::from_str::<Resp>(trimmed) {
        return Ok(resp);
    }

    if let Some(last_line) = trimmed
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
    {
        return serde_json::from_str::<Resp>(last_line).map_err(|err| err.to_string());
    }

    Err("no JSON response line found on stdout".to_string())
}

pub(crate) struct ProcessOutput {
    pub(crate) status: std::process::ExitStatus,
    pub(crate) stdout: String,
    stderr: String,
}

async fn run_hook_process(
    manifest: &PluginManifest,
    stdin_payload: &str,
    env: &[(String, String)],
) -> Result<ProcessOutput, String> {
    let timeout = Duration::from_secs(manifest.timeout_secs.max(1));
    run_hook_process_with_timeout(manifest, stdin_payload, timeout, env).await
}

/// The program a manifest names. A relative path with a slash (`./namer.sh`) is taken from
/// the plugin's own folder, so a plugin can be copied anywhere and still find its script; a
/// bare name is looked up on `PATH`.
fn resolve_program(program: &str, plugin_dir: Option<&Path>) -> PathBuf {
    let path = Path::new(program);
    match plugin_dir {
        Some(dir) if path.is_relative() && program.contains('/') => dir.join(path),
        _ => path.to_path_buf(),
    }
}

async fn run_hook_process_with_timeout(
    manifest: &PluginManifest,
    stdin_payload: &str,
    timeout: Duration,
    env: &[(String, String)],
) -> Result<ProcessOutput, String> {
    let (program, args) = manifest
        .command
        .split_first()
        .ok_or_else(|| format!("plugin '{}' has empty command", manifest.name))?;
    let plugin_dir = manifest.manifest_path.parent().filter(|dir| dir.is_dir());

    let deadline = tokio::time::Instant::now() + timeout;
    let mut command = if let Some(policy) = &manifest.sandbox {
        let directory = plugin_dir.ok_or("sandbox requires a package directory")?;
        let mut command = crate::plugin_host::helper_command()?;
        command
            .arg("--native-helper")
            .arg(policy)
            .arg(resolve_program(program, Some(directory)));
        command.env("PATH", "/usr/bin:/bin");
        command
    } else {
        Command::new(resolve_program(program, plugin_dir))
    };
    command
        .args(args)
        .envs(env.iter().map(|(name, value)| (name, value)))
        .env_remove("VAPOR_RELAY_TOKEN")
        .env_remove("VAPOR_AUTH_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = plugin_dir {
        command.current_dir(dir);
    }
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|err| format!("failed spawning '{}': {err}", program))?;

    collect_hook_output(&mut child, stdin_payload, deadline, &manifest.name).await
}

pub(crate) async fn collect_hook_output(
    child: &mut Child,
    stdin_payload: &str,
    deadline: tokio::time::Instant,
    name: &str,
) -> Result<ProcessOutput, String> {
    collect_bounded_output(child, stdin_payload, deadline, name, MAX_HOOK_OUTPUT_BYTES).await
}

pub(crate) async fn collect_bounded_output(
    child: &mut Child,
    stdin_payload: &str,
    deadline: tokio::time::Instant,
    name: &str,
    max_stdout: u64,
) -> Result<ProcessOutput, String> {
    #[cfg(unix)]
    let mut group = OwnedHookGroup::for_spawned_group_leader(child)?;
    let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
    // Reserve cleanup inside the caller's budget, including short routing caps.
    let grace = HOOK_TERMINATE_GRACE.min(timeout / 4);
    let io_deadline = deadline - grace * 2;
    let child_stdin = child.stdin.take();
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();

    let io_and_wait = async {
        let write_stdin = async {
            if let Some(mut stdin) = child_stdin {
                let mut buf = Vec::with_capacity(stdin_payload.len() + 1);
                buf.extend_from_slice(stdin_payload.as_bytes());
                buf.push(b'\n');
                if let Err(err) = stdin.write_all(&buf).await
                    && err.kind() != std::io::ErrorKind::BrokenPipe
                {
                    return Err(format!("failed writing stdin: {err}"));
                }
                let _ = stdin.shutdown().await;
                drop(stdin);
            }
            Ok::<(), String>(())
        };

        let read_stdout = async {
            let mut buf = Vec::new();
            if let Some(stdout) = child_stdout {
                stdout
                    .take(max_stdout + 1)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|err| format!("failed reading stdout: {err}"))?;
            }
            if buf.len() > max_stdout as usize {
                return Err(format!(
                    "plugin stdout exceeds {} MiB",
                    max_stdout / (1024 * 1024)
                ));
            }
            Ok::<Vec<u8>, String>(buf)
        };

        let read_stderr = async {
            let mut buf = Vec::new();
            if let Some(stderr) = child_stderr {
                stderr
                    .take(MAX_HOOK_OUTPUT_BYTES + 1)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|err| format!("failed reading stderr: {err}"))?;
            }
            if buf.len() > MAX_HOOK_OUTPUT_BYTES as usize {
                return Err("plugin stderr exceeds 1 MiB".into());
            }
            Ok::<Vec<u8>, String>(buf)
        };

        let ((), stdout_bytes, stderr_bytes) =
            tokio::try_join!(write_stdin, read_stdout, read_stderr)?;
        // Do not reap while descendants can keep inherited pipes open. A pending
        // wait retains the leader; a completed wait disarms synchronously before
        // any further await, including exceptional loss of child ownership.
        let status_res = child.wait().await;
        #[cfg(unix)]
        {
            group.armed = false;
        }
        let status = status_res.map_err(|err| format!("failed waiting on process: {err}"))?;

        Ok::<ProcessOutput, String>(ProcessOutput {
            status,
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    };

    let result = match tokio::time::timeout_at(io_deadline, io_and_wait).await {
        Ok(result) => result,
        Err(_) => Err(format!(
            "plugin '{}' timed out after {}ms",
            name,
            timeout.as_millis()
        )),
    };
    let error = match result {
        Ok(output) => return Ok(output),
        Err(error) => error,
    };
    #[cfg(unix)]
    if group.armed {
        let terminate_result = group.signal(nix::sys::signal::Signal::SIGTERM);
        tokio::time::sleep_until((tokio::time::Instant::now() + grace).min(deadline)).await;
        let stop_result = group.force_stop();
        let _ = tokio::time::timeout_at(deadline, child.wait()).await;
        if let Err(cleanup_error) = terminate_result.and(stop_result) {
            return Err(format!("{error}; {cleanup_error}"));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.start_kill();
        let _ = tokio::time::timeout_at(deadline, child.wait()).await;
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use vapor_proto::{
        AccountId, AccountReadiness, AccountRecord, ClaimResetStatus, ProviderKind, SessionId,
    };

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "vapord-plugins-{prefix}-{}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[cfg(unix)]
    fn write_executable_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).expect("write script");
        let mut perms = std::fs::metadata(path).expect("metadata").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod +x");
    }

    fn sample_account() -> AccountRecord {
        AccountRecord {
            facets: Default::default(),
            id: AccountId("claude-1".to_string()),
            label: "Claude One".to_string(),
            provider: ProviderKind::Claude,
            host_id: None,
            pinned_host: None,
            config_dir: Some("/tmp/claude-1".to_string()),
            readiness: AccountReadiness::Limited {
                resets_at_secs: Some(1_700_000_000),
                reason: "rate limit".to_string(),
            },
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: true,
        }
    }

    #[test]
    fn parse_toml_valid_full_manifest_with_comments() {
        let raw = r#"
# Claude reset claimer plugin
name = "claude-reset"
command = [
    "vapor-plugin-claude-reset", # binary name
    "--profile", "claude#1",     # hash inside string is preserved
]
mode = "hook" # per-event/action stdio JSON
events = ["reset_eligible"]
capabilities = ["claim_reset:claude"]
timeout_secs = 240
max_concurrency = 2
enabled = true
"#;
        let path = PathBuf::from("/tmp/claude-reset/plugin.toml");
        let manifest = parse_plugin_toml(raw, path.clone()).expect("valid toml");

        assert_eq!(manifest.name, "claude-reset");
        assert_eq!(
            manifest.command,
            vec!["vapor-plugin-claude-reset", "--profile", "claude#1"]
        );
        assert_eq!(manifest.mode, "hook");
        assert_eq!(manifest.events, vec!["reset_eligible"]);
        assert_eq!(manifest.capabilities, vec!["claim_reset:claude"]);
        assert_eq!(manifest.timeout_secs, 240);
        assert_eq!(manifest.max_concurrency, 2);
        assert!(manifest.enabled);
        assert_eq!(manifest.manifest_path, path);

        let info = manifest.to_info();
        assert_eq!(info.name, "claude-reset");
        assert_eq!(info.manifest_path, "/tmp/claude-reset/plugin.toml");
        assert!(info.enabled);
    }

    #[test]
    fn parse_toml_applies_defaults() {
        let raw = r#"
name = "tokscale"
command = ["tokscale-hook"]
"#;
        let manifest =
            parse_plugin_toml(raw, PathBuf::from("/tmp/tokscale/plugin.toml")).expect("valid");
        assert_eq!(manifest.mode, "hook");
        assert!(manifest.events.is_empty());
        assert!(manifest.capabilities.is_empty());
        assert_eq!(manifest.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(manifest.max_concurrency, DEFAULT_MAX_CONCURRENCY);
        assert!(manifest.enabled);
    }

    #[test]
    fn read_only_and_private_data_are_the_only_native_policies() {
        for policy in ["read-only", "private-data", "other"] {
            let raw = format!("name = \"demo\"\ncommand = [\"./helper\"]\nsandbox = \"{policy}\"");
            let result = parse_plugin_toml(&raw, PathBuf::from("demo/plugin.toml"));
            let json = format!(r#"{{"name":"demo","command":["./helper"],"sandbox":"{policy}"}}"#);
            let second = parse_plugin_json(&json, PathBuf::from("demo/plugin.json"));
            for parsed in [result, second] {
                if policy == "other" {
                    assert!(parsed.is_err());
                } else {
                    assert_eq!(parsed.unwrap().sandbox.as_deref(), Some(policy));
                }
            }
        }
    }

    #[test]
    fn parse_toml_accepts_mcp_mode_manifest() {
        let raw = r#"
name = "browser"
mode = "mcp"
command = ["/Users/bg/.local/bin/vapor-browser", "mcp"]
description = "Shared multi-profile macOS WKWebView browser daemon"
"#;
        let path = PathBuf::from("/tmp/browser/plugin.toml");
        let manifest = parse_plugin_toml(raw, path.clone()).expect("valid mcp manifest");
        assert_eq!(manifest.name, "browser");
        assert_eq!(manifest.mode, "mcp");
        assert_eq!(
            manifest.command,
            vec!["/Users/bg/.local/bin/vapor-browser", "mcp"]
        );
        assert!(manifest.enabled);
        assert_eq!(manifest.manifest_path, path);

        let info = manifest.to_info();
        assert_eq!(info.name, "browser");
        assert_eq!(info.mode, "mcp");
    }

    #[test]
    fn parse_toml_rejects_missing_and_malformed_fields() {
        let path = PathBuf::from("/tmp/bad/plugin.toml");

        // Missing name
        assert!(parse_plugin_toml(r#"command = ["echo"]"#, path.clone()).is_err());

        // Missing command
        assert!(parse_plugin_toml(r#"name = "x""#, path.clone()).is_err());

        // Empty command array
        assert!(parse_plugin_toml("name = \"x\"\ncommand = []\n", path.clone()).is_err());

        // Invalid mode
        assert!(
            parse_plugin_toml(
                "name = \"x\"\ncommand = [\"echo\"]\nmode = \"rpc\"\n",
                path.clone()
            )
            .is_err()
        );

        // Unterminated quote
        assert!(
            parse_plugin_toml(
                "name = \"unterminated\ncommand = [\"echo\"]\n",
                path.clone()
            )
            .is_err()
        );

        // Unterminated array
        assert!(parse_plugin_toml("name = \"x\"\ncommand = [\"echo\"\n", path.clone()).is_err());

        // Non-string in array
        assert!(parse_plugin_toml("name = \"x\"\ncommand = [123]\n", path.clone()).is_err());

        // Wrong type for integer
        assert!(
            parse_plugin_toml(
                "name = \"x\"\ncommand = [\"echo\"]\ntimeout_secs = \"fast\"\n",
                path.clone()
            )
            .is_err()
        );

        // Trailing garbage
        assert!(
            parse_plugin_toml(
                "name = \"x\"\ncommand = [\"echo\"]\nenabled = true junk\n",
                path
            )
            .is_err()
        );
    }

    #[test]
    fn discover_plugins_loads_toml_and_json_and_skips_invalid_and_hidden() {
        let tmp = TempDir::new("discover");
        let root = tmp.path();

        // 1. Valid plugin.toml
        let p_toml = root.join("alpha");
        std::fs::create_dir_all(&p_toml).unwrap();
        std::fs::write(
            p_toml.join("plugin.toml"),
            r#"
name = "alpha-observer"
command = ["alpha-bin"]
events = ["session_ended"]
enabled = true
"#,
        )
        .unwrap();

        // 2. Valid plugin.json
        let p_json = root.join("beta");
        std::fs::create_dir_all(&p_json).unwrap();
        std::fs::write(
            p_json.join("plugin.json"),
            r#"{
  "name": "beta-claimer",
  "command": ["beta-bin"],
  "capabilities": ["claim_reset:claude"],
  "timeout_secs": 30,
  "enabled": true
}"#,
        )
        .unwrap();

        // 3. Disabled plugin
        let p_disabled = root.join("gamma-disabled");
        std::fs::create_dir_all(&p_disabled).unwrap();
        std::fs::write(
            p_disabled.join("plugin.toml"),
            r#"
name = "gamma-disabled"
command = ["gamma-bin"]
capabilities = ["claim_reset:claude"]
events = ["session_ended"]
enabled = false
"#,
        )
        .unwrap();

        // 4. Malformed manifest (must be skipped cleanly)
        let p_bad = root.join("delta-broken");
        std::fs::create_dir_all(&p_bad).unwrap();
        std::fs::write(p_bad.join("plugin.toml"), "name = \"broken\n").unwrap();

        // 5. Hidden directory (must be ignored)
        let p_hidden = root.join(".hidden-plugin");
        std::fs::create_dir_all(&p_hidden).unwrap();
        std::fs::write(
            p_hidden.join("plugin.toml"),
            "name = \"hidden\"\ncommand = [\"hidden-bin\"]\n",
        )
        .unwrap();

        let discovered = discover_plugins(root);
        let names: Vec<&str> = discovered.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["alpha-observer", "beta-claimer", "gamma-disabled"]
        );

        let registry = PluginRegistry::from_manifests(discovered);
        let listed = registry.list_info();
        assert_eq!(listed.iter().filter(|p| !p.builtin).count(), 3);
        assert_eq!(listed[0].name, "builtin:session-namer");
        assert!(
            listed[0].enabled,
            "no plugin names tasks, so the built-in does"
        );
        assert_eq!(
            registry
                .capability_provider("claim_reset:claude")
                .map(|m| m.name)
                .as_deref(),
            Some("beta-claimer")
        );
        assert!(registry.find_by_name("gamma-disabled").is_some());
        assert_eq!(
            default_plugins_dir(Path::new("/Users/tester")),
            PathBuf::from("/Users/tester/.config/vapor/plugins")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn observer_plugin_receives_exact_session_ended_json() {
        let tmp = TempDir::new("observer");
        let script = tmp.path().join("tokscale-mock.sh");
        let proof_file = tmp.path().join("proof.json");

        write_executable_script(
            &script,
            &format!("#!/bin/sh\ncat > '{}'\n", proof_file.display()),
        );

        let manifest = PluginManifest {
            sandbox: None,
            name: "tokscale".to_string(),
            command: vec![script.display().to_string()],
            mode: "hook".to_string(),
            events: vec!["session_ended".to_string()],
            capabilities: Vec::new(),
            timeout_secs: 10,
            max_concurrency: 1,
            enabled: true,
            manifest_path: tmp.path().join("plugin.toml"),
        };
        let registry = PluginRegistry::from_manifests(vec![manifest]);

        let event = PoolEvent::SessionEnded {
            session_id: SessionId("sess-42".to_string()),
            account_id: AccountId("claude-1".to_string()),
            provider: ProviderKind::Claude,
            cwd: "/Users/bg/src/vapor".to_string(),
            exit_code: 0,
            transcript_path: Some("/tmp/transcript.jsonl".to_string()),
            duration_secs: 125,
        };

        registry.dispatch_event(&event);

        // Wait for async hook task to write the proof file.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut received = None;
        while tokio::time::Instant::now() < deadline {
            if let Ok(contents) = std::fs::read_to_string(&proof_file)
                && !contents.trim().is_empty()
            {
                received = Some(contents);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let raw = received.expect("observer plugin should write proof file");
        let decoded: PoolEvent = serde_json::from_str(raw.trim()).expect("valid PoolEvent JSON");
        assert_eq!(decoded, event);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capability_plugin_handles_claim_reset_and_diagnostic_stdout() {
        let tmp = TempDir::new("capability");
        let script = tmp.path().join("claude-reset-mock.sh");
        let seen_req = tmp.path().join("seen_req.json");

        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\ncat > '{}'\necho 'diagnostic: opening browser'\necho '{{\"status\":\"submitted\",\"reason\":\"clicked claim\",\"claim_url\":\"https://claude.ai/reset\"}}'\n",
                seen_req.display()
            ),
        );

        let manifest = PluginManifest {
            sandbox: None,
            name: "claude-reset".to_string(),
            command: vec![script.display().to_string()],
            mode: "hook".to_string(),
            events: Vec::new(),
            capabilities: vec!["claim_reset:claude".to_string()],
            timeout_secs: 10,
            max_concurrency: 1,
            enabled: true,
            manifest_path: tmp.path().join("plugin.toml"),
        };
        let registry = PluginRegistry::from_manifests(vec![manifest]);

        let req = PluginActionRequest::ClaimReset {
            idempotency_key: "idem-123".to_string(),
            account: sample_account(),
            claim_url: Some("https://claude.ai/reset".to_string()),
        };

        let (plugin_name, resp) = registry
            .invoke_action("claim_reset:claude", &req)
            .await
            .expect("invoke_action succeeds");

        assert_eq!(plugin_name, "claude-reset");
        assert_eq!(resp.status, ClaimResetStatus::Submitted);
        assert_eq!(resp.reason.as_deref(), Some("clicked claim"));
        assert_eq!(resp.claim_url.as_deref(), Some("https://claude.ai/reset"));

        let captured = std::fs::read_to_string(&seen_req).expect("read captured request");
        let decoded_req: PluginActionRequest =
            serde_json::from_str(captured.trim()).expect("valid PluginActionRequest");
        assert_eq!(decoded_req, req);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slow_plugin_is_killed_on_timeout() {
        let tmp = TempDir::new("timeout");
        let script = tmp.path().join("slow-plugin.sh");

        write_executable_script(&script, "#!/bin/sh\nexec sleep 30\n");

        let manifest = PluginManifest {
            sandbox: None,
            name: "slow-claimer".to_string(),
            command: vec![script.display().to_string()],
            mode: "hook".to_string(),
            events: Vec::new(),
            capabilities: vec!["claim_reset:claude".to_string()],
            timeout_secs: 1,
            max_concurrency: 1,
            enabled: true,
            manifest_path: tmp.path().join("plugin.toml"),
        };
        let registry = PluginRegistry::from_manifests(vec![manifest]);

        let req = PluginActionRequest::ClaimReset {
            idempotency_key: "idem-timeout".to_string(),
            account: sample_account(),
            claim_url: None,
        };

        // The manifest allows a second; the caller's own limit is the shorter one.
        let started = tokio::time::Instant::now();
        let err = registry
            .invoke_json_action::<_, PluginActionResponse>(
                "claim_reset:claude",
                &req,
                Some(Duration::from_millis(100)),
            )
            .await
            .expect("a plugin claims resets")
            .expect_err("slow plugin must time out");
        let elapsed = started.elapsed();

        assert!(
            err.contains("timed out"),
            "expected timeout error, got: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "timeout should kill promptly, elapsed: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn max_concurrency_serializes_parallel_invocations() {
        let tmp = TempDir::new("concurrency");
        let script = tmp.path().join("serial-plugin.sh");
        let lock_dir = tmp.path().join("active.lock");
        let overlap_flag = tmp.path().join("overlap.txt");

        // `mkdir` is atomic on POSIX: if two invocations run concurrently, the second
        // `mkdir` fails and records an overlap marker.
        write_executable_script(
            &script,
            &format!(
                r#"#!/bin/sh
cat >/dev/null
if ! mkdir '{}' 2>/dev/null; then
    echo overlap >> '{}'
fi
sleep 0.1
rmdir '{}' 2>/dev/null || true
echo '{{"status":"submitted"}}'
"#,
                lock_dir.display(),
                overlap_flag.display(),
                lock_dir.display()
            ),
        );

        let manifest = PluginManifest {
            sandbox: None,
            name: "serial-claimer".to_string(),
            command: vec![script.display().to_string()],
            mode: "hook".to_string(),
            events: Vec::new(),
            capabilities: vec!["claim_reset:claude".to_string()],
            timeout_secs: 10,
            max_concurrency: 1,
            enabled: true,
            manifest_path: tmp.path().join("plugin.toml"),
        };
        let registry = Arc::new(PluginRegistry::from_manifests(vec![manifest]));

        let req1 = PluginActionRequest::ClaimReset {
            idempotency_key: "k1".to_string(),
            account: sample_account(),
            claim_url: None,
        };
        let req2 = PluginActionRequest::ClaimReset {
            idempotency_key: "k2".to_string(),
            account: sample_account(),
            claim_url: None,
        };

        let r1 = registry.clone();
        let r2 = registry.clone();
        let (res1, res2) = tokio::join!(
            async move { r1.invoke_action("claim_reset:claude", &req1).await },
            async move { r2.invoke_action("claim_reset:claude", &req2).await },
        );

        assert!(res1.is_ok(), "first invocation failed: {res1:?}");
        assert!(res2.is_ok(), "second invocation failed: {res2:?}");
        assert!(
            !overlap_flag.exists(),
            "max_concurrency = 1 should prevent concurrent execution"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_plugin_runs_named_hook_and_returns_stdout_summary() {
        let tmp = TempDir::new("test_plugin");
        let script = tmp.path().join("echo-hook.sh");

        write_executable_script(&script, "#!/bin/sh\ncat\n");

        let manifest = PluginManifest {
            sandbox: None,
            name: "echo-hook".to_string(),
            command: vec![script.display().to_string()],
            mode: "hook".to_string(),
            events: vec!["*".to_string()],
            capabilities: Vec::new(),
            timeout_secs: 10,
            max_concurrency: 1,
            enabled: true,
            manifest_path: tmp.path().join("plugin.toml"),
        };
        let registry = PluginRegistry::from_manifests(vec![manifest]);

        let sample = PoolEvent::ResetEligible {
            account_id: AccountId("claude-1".to_string()),
            provider: ProviderKind::Claude,
            claim_url: Some("https://claude.ai/reset".to_string()),
        };

        let summary = registry
            .test_plugin("echo-hook", &sample)
            .await
            .expect("test_plugin succeeds");

        assert!(summary.contains("exit="), "unexpected summary: {summary}");
        assert!(
            summary.contains("\"type\":\"reset_eligible\""),
            "expected echoed event JSON in summary: {summary}"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn routing_timeout_includes_waiting_for_a_plugin_slot() {
        let manifest = PluginManifest {
            sandbox: None,
            name: "busy-router".into(),
            command: vec!["must-not-launch".into()],
            mode: "hook".into(),
            events: Vec::new(),
            capabilities: vec!["route_dispatch".into()],
            timeout_secs: 30,
            max_concurrency: 1,
            enabled: true,
            manifest_path: PathBuf::from("plugin.toml"),
        };
        let registry = PluginRegistry::from_manifests(vec![manifest]);
        let _occupied = registry.entries()[0]
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let result = tokio::time::timeout(
            Duration::from_millis(20),
            registry.invoke_json_action::<_, serde_json::Value>(
                "route_dispatch",
                &serde_json::json!({"action":"route_dispatch"}),
                Some(Duration::from_millis(10)),
            ),
        )
        .await;
        assert!(
            matches!(result, Ok(Some(Err(ref message))) if message.contains("timed out")),
            "the routing deadline must include semaphore contention: {result:?}"
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_action_diagnostics_do_not_echo_response_values() {
        let tmp = TempDir::new("response-redaction");
        let script = tmp.path().join("hook.sh");
        write_executable_script(
            &script,
            r#"#!/bin/sh
cat >/dev/null
printf '%s\n' '{"provider":"sensitive-plugin-output"}'
"#,
        );
        let registry = PluginRegistry::from_manifests(vec![PluginManifest {
            sandbox: None,
            name: "router".into(),
            command: vec![script.display().to_string()],
            mode: "hook".into(),
            events: vec![],
            capabilities: vec!["route_dispatch".into()],
            timeout_secs: 2,
            max_concurrency: 1,
            enabled: true,
            manifest_path: tmp.path().join("plugin.toml"),
        }]);
        let error = registry
            .invoke_json_action::<_, vapor_core::RouteOverride>(
                "route_dispatch",
                &serde_json::json!({"action":"route_dispatch"}),
                None,
            )
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            !error.contains("sensitive-plugin-output"),
            "response value leaked: {error}"
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn routing_execution_deadline_kills_and_reaps_the_owned_child() {
        // The child has no way to exit until the routing deadline stops it.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "while :; do :; done"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        assert!(child.id().is_some());
        let result = collect_hook_output(
            &mut child,
            "{}",
            tokio::time::Instant::now() + Duration::from_millis(40),
            "blocked-router",
        )
        .await;
        assert!(
            matches!(result, Err(ref error) if error.contains("timed out")),
            "unexpected hook result: {:?}",
            result.as_ref().err()
        );
        assert!(
            child.try_wait().unwrap().is_some(),
            "timed-out child must be reaped"
        );
        assert!(child.id().is_none());
    }

    #[cfg(unix)]
    async fn spawn_descendant_fixture(
        tmp: &TempDir,
        ignore_termination: bool,
    ) -> (Child, tokio::net::UnixStream, PathBuf) {
        let socket_path = tmp.path().join("s");
        let marker = tmp.path().join("survived");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let child = Command::new("python3")
            .args([
                "-c",
                r#"import os, pathlib, signal, socket, sys
if sys.argv[3] == 'ignore':
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
if os.fork():
    sys.exit(0)
with socket.socket(socket.AF_UNIX) as connection:
    connection.connect(sys.argv[1])
    connection.sendall(b'R')
    if connection.recv(1):
        pathlib.Path(sys.argv[2]).touch()
        connection.sendall(b'W')
"#,
            ])
            .arg(&socket_path)
            .arg(&marker)
            .arg(if ignore_termination {
                "ignore"
            } else {
                "handle"
            })
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut connection, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("owned descendant connects")
            .unwrap();
        assert_eq!(connection.read_u8().await.unwrap(), b'R');
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                // Observe the leader's exit without reaping it: its descendant
                // still owns the pipes, and cleanup must retain the group ID.
                let mut info = unsafe { std::mem::zeroed::<nix::libc::siginfo_t>() };
                let result = unsafe {
                    nix::libc::waitid(
                        nix::libc::P_PID,
                        child.id().unwrap() as nix::libc::id_t,
                        &mut info,
                        nix::libc::WEXITED | nix::libc::WNOWAIT | nix::libc::WNOHANG,
                    )
                };
                assert_eq!(result, 0, "observe unreaped fixture leader");
                if info.si_signo == nix::libc::SIGCHLD {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture leader exits before hook collection");
        (child, connection, marker)
    }

    #[cfg(unix)]
    async fn assert_descendant_stopped(connection: &mut tokio::net::UnixStream, marker: &Path) {
        // If the timed-out descendant is still running, let it finish itself
        // before asserting, so the red regression leaves no fixture orphan.
        let _ = connection.write_all(b"P").await;
        let mut acknowledgement = [0];
        let response = tokio::time::timeout(
            Duration::from_secs(1),
            connection.read(&mut acknowledgement),
        )
        .await;
        // Linux can reset the socket when the killed peer has unread data;
        // macOS reports EOF. Both prove closure, while a surviving child sends
        // an acknowledgement and writes the marker checked below.
        assert!(
            matches!(&response, Ok(Ok(0)))
                || matches!(&response, Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionReset),
            "descendant survived: {response:?}"
        );
        assert!(
            !marker.exists(),
            "descendant wrote after its hook timed out"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn routing_timeout_stops_descendant_after_its_parent_exits() {
        for ignore_termination in [false, true] {
            let tmp = TempDir::new("d");
            let (mut child, mut connection, marker) =
                spawn_descendant_fixture(&tmp, ignore_termination).await;
            let result = collect_hook_output(
                &mut child,
                "{}",
                tokio::time::Instant::now() + Duration::from_millis(40),
                "descendant-router",
            )
            .await;
            assert_descendant_stopped(&mut connection, &marker).await;
            assert!(
                matches!(result, Err(ref error) if error.contains("timed out")),
                "unexpected hook result: {:?}",
                result.as_ref().err()
            );
            assert!(child.try_wait().unwrap().is_some());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_group_rejects_a_live_child_outside_its_owned_group() {
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let result = OwnedHookGroup::for_spawned_group_leader(&child);
        let rejected = result.is_err();
        drop(result);
        child.start_kill().unwrap();
        child.wait().await.unwrap();
        assert!(rejected, "a live foreign group must remain rejected");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_routing_hook_stops_its_owned_descendant() {
        use std::future::Future;
        use std::task::Poll;

        let tmp = TempDir::new("d");
        let (mut child, mut connection, marker) = spawn_descendant_fixture(&tmp, true).await;
        let mut operation = Box::pin(collect_hook_output(
            &mut child,
            "{}",
            tokio::time::Instant::now() + Duration::from_secs(30),
            "cancelled-router",
        ));
        let pending =
            std::future::poll_fn(|cx| Poll::Ready(operation.as_mut().poll(cx).is_pending())).await;
        assert!(pending, "fixture must be blocked before cancellation");
        drop(operation);
        assert_descendant_stopped(&mut connection, &marker).await;
        tokio::time::timeout(Duration::from_secs(1), child.wait())
            .await
            .expect("cancelled owned leader is reaped")
            .unwrap();
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn the_example_plugins_load_and_the_example_namer_answers() {
        use std::os::unix::fs::PermissionsExt;

        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins");
        let registry = PluginRegistry::load_from_dir(&examples);
        let listed: Vec<PluginInfo> = registry
            .list_info()
            .into_iter()
            .filter(|plugin| !plugin.builtin)
            .collect();
        assert_eq!(
            listed.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            vec![
                "notify-needs-you",
                "project-prefix-namer",
                "session-journal"
            ]
        );
        for plugin in &listed {
            assert_eq!(
                plugin.command,
                vec!["./run.sh".to_string()],
                "{}",
                plugin.name
            );
            let script = Path::new(&plugin.manifest_path).with_file_name("run.sh");
            let mode = std::fs::metadata(&script).unwrap().permissions().mode();
            assert!(mode & 0o111 != 0, "{} must be executable", script.display());
        }

        let env = vec![
            (
                "VAPOR_TERMINAL_TITLE".to_string(),
                "⠙ fix the sync test | api".to_string(),
            ),
            (
                "VAPOR_TASK_CWD".to_string(),
                "/Users/dev/src/api".to_string(),
            ),
            ("VAPOR_TASK_PROJECT".to_string(), "api".to_string()),
        ];
        let (name, stdout) = registry
            .invoke_raw_action("name_task", "{}".to_string(), env, None)
            .await
            .expect("a plugin names tasks")
            .expect("it runs");
        assert_eq!(name, "project-prefix-namer");
        assert_eq!(
            parse_name_answer(&stdout).unwrap().as_deref(),
            Some("api · fix the sync test")
        );
    }

    #[test]
    fn name_answers_are_json_or_plain_text() {
        assert_eq!(parse_name_answer("").unwrap(), None);
        assert_eq!(parse_name_answer("{}\n").unwrap(), None);
        assert_eq!(parse_name_answer(r#"{"title": null}"#).unwrap(), None);
        assert_eq!(
            parse_name_answer(r#"{"title": "  Router   lint "}"#)
                .unwrap()
                .as_deref(),
            Some("Router lint")
        );
        assert_eq!(
            parse_name_answer("\n  Router lint\nsecond line\n")
                .unwrap()
                .as_deref(),
            Some("Router lint")
        );
        assert!(parse_name_answer(r#"{"title": 7}"#).is_err());
        assert!(parse_name_answer("{not json").is_err());
    }

    #[test]
    fn a_relative_command_is_taken_from_the_plugins_folder() {
        let dir = Path::new("/plugins/namer");
        assert_eq!(
            resolve_program("./name.sh", Some(dir)),
            dir.join("./name.sh")
        );
        assert_eq!(resolve_program("bin/run", Some(dir)), dir.join("bin/run"));
        // A bare name is left for PATH, and an absolute path is used as given.
        assert_eq!(
            resolve_program("python3", Some(dir)),
            PathBuf::from("python3")
        );
        assert_eq!(
            resolve_program("/usr/local/bin/notify", Some(dir)),
            PathBuf::from("/usr/local/bin/notify")
        );
        assert_eq!(
            resolve_program("./name.sh", None),
            PathBuf::from("./name.sh")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plugin_processes_do_not_inherit_daemon_auth_or_relay_tokens() {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var_os("VAPOR_TEST_SCRUB_SUBPROC").is_none() {
            let exe = std::env::current_exe().expect("current test binary");
            let out = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "plugins::tests::plugin_processes_do_not_inherit_daemon_auth_or_relay_tokens",
                    "--nocapture",
                ])
                .env("VAPOR_TEST_SCRUB_SUBPROC", "1")
                .env("VAPOR_RELAY_TOKEN", "secret-relay-token")
                .env("VAPOR_AUTH_TOKEN", "secret-auth-token")
                .output()
                .expect("spawn child test process");
            assert!(
                out.status.success(),
                "subproc test failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }

        assert_eq!(
            std::env::var("VAPOR_RELAY_TOKEN").as_deref(),
            Ok("secret-relay-token")
        );
        assert_eq!(
            std::env::var("VAPOR_AUTH_TOKEN").as_deref(),
            Ok("secret-auth-token")
        );

        let tmp = TempDir::new("scrub-secrets");
        let plugin_dir = tmp.path().join("env-check");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let script = plugin_dir.join("run.sh");
        let dump = plugin_dir.join("seen.txt");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >/dev/null\nprintf 'relay=%s|auth=%s\\n' \"${{VAPOR_RELAY_TOKEN:-}}\" \"${{VAPOR_AUTH_TOKEN:-}}\" > '{}'\necho '{{\"title\":\"clean\"}}'\n",
                dump.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let manifest_path = plugin_dir.join("plugin.toml");
        std::fs::write(
            &manifest_path,
            "name = \"env-check\"\ncommand = [\"./run.sh\"]\ncapabilities = [\"name_task\"]\n",
        )
        .unwrap();

        let manifest = parse_plugin_toml(
            &std::fs::read_to_string(&manifest_path).unwrap(),
            manifest_path,
        )
        .unwrap();

        let res = run_hook_process_with_timeout(
            &manifest,
            "{}",
            Duration::from_secs(2),
            &[("VAPOR_EVENT".to_string(), "name_task".to_string())],
        )
        .await;
        assert!(res.is_ok(), "{}", res.err().unwrap_or_default());
        let seen = std::fs::read_to_string(&dump).unwrap();
        assert_eq!(seen.trim(), "relay=|auth=");
    }

    #[test]
    fn refresh_if_changed_picks_up_manifest_edits_without_explicit_reload() {
        let tmp = TempDir::new("auto-refresh");
        let dir = tmp.path().join("namer");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("plugin.toml");
        std::fs::write(
            &manifest,
            "name = \"namer\"\ncommand = [\"/bin/true\"]\ncapabilities = [\"name_task\"]\nenabled = true\n",
        )
        .unwrap();
        let registry = PluginRegistry::load_from_dir(tmp.path());
        assert!(registry.active_capability_plugin("name_task").is_some());

        // Add a second plugin folder so count/stamp definitely changes regardless of fs mtime granularity.
        let dir2 = tmp.path().join("extra");
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(
            dir2.join("plugin.toml"),
            "name = \"extra\"\ncommand = [\"/bin/true\"]\nevents = [\"task_lifecycle\"]\n",
        )
        .unwrap();
        std::fs::write(
            &manifest,
            "name = \"namer\"\ncommand = [\"/bin/true\"]\ncapabilities = [\"name_task\"]\nenabled = false\n",
        )
        .unwrap();
        registry.state.write().unwrap().last_check = None;
        assert!(registry.active_capability_plugin("name_task").is_none());
        assert_eq!(registry.list_info().len(), 3);
    }
}
