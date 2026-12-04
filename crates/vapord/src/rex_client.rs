//! `RexClient` abstraction and `CliRexClient` implementation for driving Rex sessions/windows/blocks.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use vapor_core::{RexSessionInfo, RexWindowInfo};
use vapor_proto::{FocusTaskResponse, ProviderKind};

/// Default macOS Rex.app helper binary path.
pub const MACOS_REX_APP_BINARY: &str =
    "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";

/// Result of creating a Rex session, window, or split block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RexSpawnResult {
    pub session_id: String,
    pub window_id: Option<String>,
    pub block_id: Option<String>,
}

/// Abstraction over Rex CLI operations so `vapord` can be tested deterministically with a mock.
pub trait RexClient: Send + Sync {
    /// Lists currently open Rex sessions and their windows/blocks.
    fn list_sessions(&self) -> Result<Vec<RexSessionInfo>, String>;

    /// Creates a new Rex session running `vapor <provider> --task <task_id>`.
    fn create_session(
        &self,
        label: &str,
        cwd: &str,
        window_label: &str,
        pane_label: &str,
        task_id: &str,
        provider: ProviderKind,
    ) -> Result<RexSpawnResult, String>;

    /// Creates a new Rex window inside `session_id` running `vapor <provider> --task <task_id>`.
    fn create_window(
        &self,
        session_id: &str,
        cwd: &str,
        window_label: &str,
        pane_label: &str,
        task_id: &str,
        provider: ProviderKind,
    ) -> Result<RexSpawnResult, String>;

    /// Splits an existing block in Rex running `vapor <provider> --task <task_id>`.
    #[allow(clippy::too_many_arguments)]
    fn split_block(
        &self,
        session_id: &str,
        window_id: &str,
        anchor_block_id: &str,
        cwd: &str,
        pane_label: &str,
        task_id: &str,
        provider: ProviderKind,
    ) -> Result<RexSpawnResult, String>;

    /// Focuses a Rex block and attempts to select its session/window on a connected Rex client.
    fn focus_block(
        &self,
        rex_session: &str,
        rex_window: Option<&str>,
        rex_block: Option<&str>,
    ) -> Result<FocusTaskResponse, String>;

    /// Optional best-effort process status check for a Rex block.
    fn block_process_status(&self, _block_id: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// Production `RexClient` backed by the `rex` CLI binary.
#[derive(Debug, Clone, Default)]
pub struct CliRexClient {
    explicit_binary: Option<PathBuf>,
    daemon_url: Option<String>,
}

impl CliRexClient {
    /// Creates a `CliRexClient` that discovers `rex` via `PATH` or `Rex.app`.
    pub fn new() -> Self {
        let daemon_url = env::var("VAPOR_DAEMON_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            explicit_binary: None,
            daemon_url,
        }
    }

    /// Creates a `CliRexClient` pinned to an explicit `rex` binary path (useful in tests).
    pub fn with_binary(path: PathBuf) -> Self {
        Self {
            explicit_binary: Some(path),
            daemon_url: None,
        }
    }

    /// Configures the `VAPOR_DAEMON_URL` passed to Rex-spawned `vapor` panes.
    pub fn with_daemon_url(mut self, url: impl Into<String>) -> Self {
        let trimmed = url.into().trim().to_string();
        self.daemon_url = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    /// Resolves the `rex` executable path (`PATH`, then `/Applications/Rex.app/...`).
    pub fn resolve_binary(&self) -> Result<PathBuf, String> {
        if let Some(path) = &self.explicit_binary {
            return Ok(path.clone());
        }
        find_rex_binary()
            .ok_or_else(|| format!("rex binary not found in PATH or `{MACOS_REX_APP_BINARY}`"))
    }

    fn run_rex(&self, args: &[String]) -> Result<String, String> {
        let bin = self.resolve_binary()?;
        let output = Command::new(&bin)
            .args(args)
            .output()
            .map_err(|e| format!("failed to run `{}`: {e}", bin.display()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(format!(
                "rex {:?} failed ({}): {detail}",
                args.first().map(String::as_str).unwrap_or(""),
                output.status
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn rename_block_best_effort(&self, session_id: &str, block_id: &str, pane_label: &str) {
        let label = pane_label.trim();
        if block_id.trim().is_empty() || label.is_empty() {
            return;
        }
        let _ = self.run_rex(&[
            "block".to_string(),
            "rename".to_string(),
            "-s".to_string(),
            session_id.to_string(),
            block_id.to_string(),
            label.to_string(),
        ]);
    }
}

impl RexClient for CliRexClient {
    fn list_sessions(&self) -> Result<Vec<RexSessionInfo>, String> {
        let raw = self.run_rex(&[
            "session".to_string(),
            "ls".to_string(),
            "--json".to_string(),
            "--autostart=false".to_string(),
            "--timeout=2s".to_string(),
        ])?;
        let mut sessions = parse_sessions_json(&raw)?;
        for session in &mut sessions {
            if let Ok(inspect_raw) = self.run_rex(&[
                "session".to_string(),
                "inspect".to_string(),
                session.id.clone(),
                "--json".to_string(),
                "--autostart=false".to_string(),
                "--timeout=2s".to_string(),
            ]) && let Ok((inspected_cwd, inspected_windows)) =
                parse_session_inspect_json(&inspect_raw)
            {
                if session.cwd.is_none() {
                    session.cwd = inspected_cwd;
                }
                if !inspected_windows.is_empty() {
                    session.windows = inspected_windows;
                }
            }
        }
        Ok(sessions)
    }

    fn create_session(
        &self,
        label: &str,
        cwd: &str,
        window_label: &str,
        pane_label: &str,
        task_id: &str,
        provider: ProviderKind,
    ) -> Result<RexSpawnResult, String> {
        let vapor_bin = resolve_vapor_binary();
        let args = build_create_session_args(
            label,
            cwd,
            window_label,
            task_id,
            provider,
            &vapor_bin,
            self.daemon_url.as_deref(),
        );
        let raw = self.run_rex(&args)?;
        let result = parse_spawn_result(&raw, label, Some(window_label));
        if let Some(ref block_id) = result.block_id {
            self.rename_block_best_effort(&result.session_id, block_id, pane_label);
        }
        Ok(result)
    }

    fn create_window(
        &self,
        session_id: &str,
        cwd: &str,
        window_label: &str,
        pane_label: &str,
        task_id: &str,
        provider: ProviderKind,
    ) -> Result<RexSpawnResult, String> {
        let vapor_bin = resolve_vapor_binary();
        let args = build_create_window_args(
            session_id,
            cwd,
            window_label,
            task_id,
            provider,
            &vapor_bin,
            self.daemon_url.as_deref(),
        );
        let raw = self.run_rex(&args)?;
        let result = parse_spawn_result(&raw, session_id, Some(window_label));
        if let Some(ref block_id) = result.block_id {
            self.rename_block_best_effort(&result.session_id, block_id, pane_label);
        }
        Ok(result)
    }

    fn split_block(
        &self,
        session_id: &str,
        window_id: &str,
        anchor_block_id: &str,
        cwd: &str,
        pane_label: &str,
        task_id: &str,
        provider: ProviderKind,
    ) -> Result<RexSpawnResult, String> {
        let vapor_bin = resolve_vapor_binary();
        let args = build_split_block_args(
            session_id,
            anchor_block_id,
            cwd,
            pane_label,
            task_id,
            provider,
            &vapor_bin,
            self.daemon_url.as_deref(),
        );
        let raw = self.run_rex(&args)?;
        Ok(parse_spawn_result(&raw, session_id, Some(window_id)))
    }

    fn focus_block(
        &self,
        rex_session: &str,
        rex_window: Option<&str>,
        rex_block: Option<&str>,
    ) -> Result<FocusTaskResponse, String> {
        let focused_block = match rex_block {
            Some(block_id) if !block_id.trim().is_empty() => self
                .run_rex(&[
                    "focus".to_string(),
                    "-s".to_string(),
                    rex_session.to_string(),
                    block_id.to_string(),
                    "--autostart=false".to_string(),
                    "--timeout=2s".to_string(),
                ])
                .is_ok(),
            _ => false,
        };

        let mut needs_app_activate = true;
        if let Ok(clients_raw) = self.run_rex(&[
            "client".to_string(),
            "ls".to_string(),
            "--json".to_string(),
            "--autostart=false".to_string(),
            "--timeout=2s".to_string(),
        ]) {
            for client_id in parse_gui_client_ids(&clients_raw) {
                let mut args = vec![
                    "-C".to_string(),
                    client_id,
                    "do".to_string(),
                    "session.select".to_string(),
                    format!("session_id={rex_session}"),
                ];
                if let Some(win) = rex_window.filter(|w| !w.trim().is_empty()) {
                    args.push(format!("window_id={win}"));
                }
                args.push("--autostart=false".to_string());
                args.push("--timeout=2s".to_string());
                if self.run_rex(&args).is_ok() {
                    needs_app_activate = false;
                    break;
                }
            }
        }

        Ok(FocusTaskResponse {
            focused_block,
            needs_app_activate,
            rex_session: rex_session.to_string(),
            rex_window: rex_window.map(ToString::to_string),
            rex_block: rex_block.map(ToString::to_string),
        })
    }
}

fn provider_cli_subcommand(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Claude => "claude",
        ProviderKind::Codex => "codex",
        ProviderKind::Antigravity => "agy",
    }
}

/// Resolves the `vapor` executable path: sibling of current exe, `~/.local/bin/vapor`,
/// `/opt/homebrew/bin/vapor`, or fallback `"vapor"`.
pub fn resolve_vapor_binary() -> String {
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("vapor");
        if is_executable_file(&sibling) {
            return sibling.to_string_lossy().into_owned();
        }
    }
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        let local_bin = home.join(".local").join("bin").join("vapor");
        if is_executable_file(&local_bin) {
            return local_bin.to_string_lossy().into_owned();
        }
    }
    let homebrew = Path::new("/opt/homebrew/bin/vapor");
    if is_executable_file(homebrew) {
        return homebrew.to_string_lossy().into_owned();
    }
    "vapor".to_string()
}

/// Builds the `rex session new` argv. Only the opaque `task_id` is passed — never prompts or secrets.
pub fn build_create_session_args(
    label: &str,
    cwd: &str,
    window_label: &str,
    task_id: &str,
    provider: ProviderKind,
    vapor_bin: &str,
    daemon_url: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "session".to_string(),
        "new".to_string(),
        "--json".to_string(),
        label.to_string(),
        "--window".to_string(),
        window_label.to_string(),
        "--cwd".to_string(),
        cwd.to_string(),
        "--keep-open".to_string(),
        "--env".to_string(),
        format!("VAPOR_TASK_ID={task_id}"),
    ];
    if let Some(url) = daemon_url.map(str::trim).filter(|u| !u.is_empty()) {
        args.push("--env".to_string());
        args.push(format!("VAPOR_DAEMON_URL={url}"));
    }
    args.extend([
        "--".to_string(),
        vapor_bin.to_string(),
        provider_cli_subcommand(provider).to_string(),
        "--task".to_string(),
        task_id.to_string(),
    ]);
    args
}

/// Builds the `rex window new` argv. Only the opaque `task_id` is passed — never prompts or secrets.
pub fn build_create_window_args(
    session_id: &str,
    cwd: &str,
    window_label: &str,
    task_id: &str,
    provider: ProviderKind,
    vapor_bin: &str,
    daemon_url: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "window".to_string(),
        "new".to_string(),
        "--json".to_string(),
        "-s".to_string(),
        session_id.to_string(),
        window_label.to_string(),
        "--cwd".to_string(),
        cwd.to_string(),
        "--keep-open".to_string(),
        "--focus=false".to_string(),
        "--env".to_string(),
        format!("VAPOR_TASK_ID={task_id}"),
    ];
    if let Some(url) = daemon_url.map(str::trim).filter(|u| !u.is_empty()) {
        args.push("--env".to_string());
        args.push(format!("VAPOR_DAEMON_URL={url}"));
    }
    args.extend([
        "--".to_string(),
        vapor_bin.to_string(),
        provider_cli_subcommand(provider).to_string(),
        "--task".to_string(),
        task_id.to_string(),
    ]);
    args
}

/// Builds the top-level `rex split` argv. Only the opaque `task_id` is passed — never prompts or secrets.
#[allow(clippy::too_many_arguments)]
pub fn build_split_block_args(
    session_id: &str,
    anchor_block_id: &str,
    cwd: &str,
    pane_label: &str,
    task_id: &str,
    provider: ProviderKind,
    vapor_bin: &str,
    daemon_url: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "split".to_string(),
        "--json".to_string(),
        "-s".to_string(),
        session_id.to_string(),
        "--block".to_string(),
        anchor_block_id.to_string(),
        "--cwd".to_string(),
        cwd.to_string(),
        "--label".to_string(),
        pane_label.to_string(),
        "--keep-open".to_string(),
        "--focus=false".to_string(),
        "--env".to_string(),
        format!("VAPOR_TASK_ID={task_id}"),
    ];
    if let Some(url) = daemon_url.map(str::trim).filter(|u| !u.is_empty()) {
        args.push("--env".to_string());
        args.push(format!("VAPOR_DAEMON_URL={url}"));
    }
    args.extend([
        "--".to_string(),
        vapor_bin.to_string(),
        provider_cli_subcommand(provider).to_string(),
        "--task".to_string(),
        task_id.to_string(),
    ]);
    args
}

/// Searches `PATH` and the standard macOS Rex.app bundle location for the `rex` binary.
pub fn find_rex_binary() -> Option<PathBuf> {
    let path_var = env::var_os("PATH");
    if let Some(paths) = path_var {
        for dir in env::split_paths(&paths) {
            let candidate = dir.join("rex");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    let fallback = Path::new(MACOS_REX_APP_BINARY);
    if is_executable_file(fallback) {
        return Some(fallback.to_path_buf());
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn parse_windows_array(item: &Value) -> Vec<RexWindowInfo> {
    let mut windows = Vec::new();
    let Some(win_arr) = item.get("windows").and_then(Value::as_array) else {
        return windows;
    };
    for win in win_arr {
        let Some(win_id) = win
            .get("window_id")
            .or_else(|| win.get("id"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
        else {
            continue;
        };
        let win_label = win
            .get("label")
            .or_else(|| win.get("name"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let mut block_ids = Vec::new();
        if let Some(ids) = win.get("block_ids").and_then(Value::as_array) {
            for b in ids {
                if let Some(s) = b.as_str() {
                    block_ids.push(s.to_string());
                }
            }
        } else if let Some(blocks) = win.get("blocks").and_then(Value::as_array) {
            for b in blocks {
                if let Some(s) = b
                    .get("block_id")
                    .or_else(|| b.get("id"))
                    .and_then(Value::as_str)
                {
                    block_ids.push(s.to_string());
                }
            }
        }
        windows.push(RexWindowInfo {
            id: win_id,
            label: win_label,
            block_ids,
        });
    }
    windows
}

/// Parses `rex session ls --json` output into `Vec<RexSessionInfo>`.
pub fn parse_sessions_json(raw: &str) -> Result<Vec<RexSessionInfo>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let value: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid rex sessions JSON: {e}"))?;
    let items = if let Some(arr) = value.as_array() {
        arr.as_slice()
    } else if let Some(arr) = value.get("sessions").and_then(Value::as_array) {
        arr.as_slice()
    } else {
        return Ok(Vec::new());
    };

    let mut sessions = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item
            .get("session_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
        else {
            continue;
        };
        let label = item
            .get("label")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();
        let cwd = item
            .get("cwd")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let windows = parse_windows_array(item);

        sessions.push(RexSessionInfo {
            id,
            label,
            cwd,
            windows,
        });
    }
    Ok(sessions)
}

/// Parses `rex session inspect <id> --json` output into `(cwd, windows)`.
pub fn parse_session_inspect_json(
    raw: &str,
) -> Result<(Option<String>, Vec<RexWindowInfo>), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok((None, Vec::new()));
    }
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("invalid rex session inspect JSON: {e}"))?;
    let target = value.get("session").unwrap_or(&value);
    let cwd = target
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string);
    let windows = parse_windows_array(target);
    Ok((cwd, windows))
}

fn parse_spawn_result(
    raw: &str,
    fallback_session: &str,
    fallback_window: Option<&str>,
) -> RexSpawnResult {
    let parsed: Option<Value> = serde_json::from_str(raw.trim()).ok();
    let initial_window = parsed
        .as_ref()
        .and_then(|v| v.get("initial_windows"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());

    let session_id = parsed
        .as_ref()
        .and_then(|v| {
            v.get("session_id")
                .or_else(|| v.get("session").and_then(|s| s.get("id")))
                .or_else(|| v.get("id"))
                .and_then(Value::as_str)
        })
        .unwrap_or(fallback_session)
        .to_string();

    let window_id = parsed
        .as_ref()
        .and_then(|v| {
            v.get("window_id")
                .or_else(|| v.get("window").and_then(|w| w.get("id")))
                .or_else(|| initial_window.and_then(|w| w.get("window_id").or_else(|| w.get("id"))))
                .and_then(Value::as_str)
        })
        .map(ToString::to_string)
        .or_else(|| fallback_window.map(ToString::to_string));

    let block_id = parsed
        .as_ref()
        .and_then(|v| {
            v.get("block_id")
                .or_else(|| v.get("block").and_then(|b| b.get("id")))
                .or_else(|| {
                    v.get("block_ids")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                })
                .or_else(|| {
                    initial_window
                        .and_then(|w| w.get("block_ids"))
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                })
                .or_else(|| {
                    initial_window
                        .and_then(|w| w.get("blocks"))
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(|b| b.get("block_id").or_else(|| b.get("id")))
                })
                .and_then(Value::as_str)
        })
        .map(ToString::to_string);

    RexSpawnResult {
        session_id,
        window_id,
        block_id,
    }
}

fn is_cli_client(item: &Value) -> bool {
    if item.get("is_cli").and_then(Value::as_bool) == Some(true)
        || item.get("cli").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    for key in ["kind", "type", "client_kind", "client_type", "role"] {
        if let Some(val) = item.get(key).and_then(Value::as_str) {
            let lower = val.trim().to_ascii_lowercase();
            if lower == "cli"
                || lower == "rex-cli"
                || lower == "command_line"
                || lower == "command-line"
                || lower.starts_with("cli:")
            {
                return true;
            }
        }
    }
    for key in ["name", "product", "app", "program", "client_name"] {
        if let Some(val) = item.get(key).and_then(Value::as_str) {
            let lower = val.trim().to_ascii_lowercase();
            if lower == "rex" || lower == "rex-cli" || lower == "cli" {
                return true;
            }
        }
    }
    false
}

/// Parses `rex client ls --json` output and returns non-CLI (GUI/app) client IDs in order.
pub fn parse_gui_client_ids(raw: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let Some(arr) = value
        .as_array()
        .or_else(|| value.get("clients").and_then(Value::as_array))
    else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for item in arr {
        if is_cli_client(item) {
            continue;
        }
        if let Some(id) = item
            .get("client_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            ids.push(id.to_string());
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_args_match_real_rex_flags_and_only_pass_opaque_task_id() {
        let sess_args = build_create_session_args(
            "vapor",
            "/Users/dev/src/vapor",
            "ci",
            "task-99",
            ProviderKind::Claude,
            "/usr/local/bin/vapor",
            Some("http://127.0.0.1:9999"),
        );
        assert_eq!(
            sess_args,
            vec![
                "session",
                "new",
                "--json",
                "vapor",
                "--window",
                "ci",
                "--cwd",
                "/Users/dev/src/vapor",
                "--keep-open",
                "--env",
                "VAPOR_TASK_ID=task-99",
                "--env",
                "VAPOR_DAEMON_URL=http://127.0.0.1:9999",
                "--",
                "/usr/local/bin/vapor",
                "claude",
                "--task",
                "task-99",
            ]
        );
        assert!(!sess_args.contains(&"--label".to_string()));
        assert!(!sess_args.contains(&"--window-label".to_string()));
        assert!(!sess_args.contains(&"--block-label".to_string()));
        assert!(!sess_args.contains(&"--focus=false".to_string()));

        let win_args = build_create_window_args(
            "sess-1",
            "/Users/dev/src/vapor",
            "ci-2",
            "task-100",
            ProviderKind::Codex,
            "vapor",
            None,
        );
        assert_eq!(
            win_args,
            vec![
                "window",
                "new",
                "--json",
                "-s",
                "sess-1",
                "ci-2",
                "--cwd",
                "/Users/dev/src/vapor",
                "--keep-open",
                "--focus=false",
                "--env",
                "VAPOR_TASK_ID=task-100",
                "--",
                "vapor",
                "codex",
                "--task",
                "task-100",
            ]
        );
        assert!(!win_args.contains(&"--label".to_string()));
        assert!(!win_args.contains(&"--block-label".to_string()));

        let split_args = build_split_block_args(
            "sess-1",
            "blk-1",
            "/Users/dev/src/vapor",
            "fix-lint",
            "task-101",
            ProviderKind::Antigravity,
            "/opt/homebrew/bin/vapor",
            Some("unix:///tmp/vapord.sock"),
        );
        assert_eq!(
            split_args,
            vec![
                "split",
                "--json",
                "-s",
                "sess-1",
                "--block",
                "blk-1",
                "--cwd",
                "/Users/dev/src/vapor",
                "--label",
                "fix-lint",
                "--keep-open",
                "--focus=false",
                "--env",
                "VAPOR_TASK_ID=task-101",
                "--env",
                "VAPOR_DAEMON_URL=unix:///tmp/vapord.sock",
                "--",
                "/opt/homebrew/bin/vapor",
                "agy",
                "--task",
                "task-101",
            ]
        );
    }

    #[test]
    fn parses_real_rex_session_window_split_and_inspect_json() {
        // rex session new --json shape
        let sess_spawn = parse_spawn_result(
            r#"{
                "session_id": "session:aaa",
                "initial_windows": [{
                    "window_id": "window:bbb",
                    "block_ids": ["block:ccc"]
                }]
            }"#,
            "fallback",
            Some("ci"),
        );
        assert_eq!(sess_spawn.session_id, "session:aaa");
        assert_eq!(sess_spawn.window_id.as_deref(), Some("window:bbb"));
        assert_eq!(sess_spawn.block_id.as_deref(), Some("block:ccc"));

        // rex window new --json shape
        let win_spawn = parse_spawn_result(
            r#"{"window_id":"window:ddd","block_ids":["block:eee"]}"#,
            "session:aaa",
            Some("ci-2"),
        );
        assert_eq!(win_spawn.session_id, "session:aaa");
        assert_eq!(win_spawn.window_id.as_deref(), Some("window:ddd"));
        assert_eq!(win_spawn.block_id.as_deref(), Some("block:eee"));

        // rex split --json shape
        let split_spawn = parse_spawn_result(
            r#"{"block_ids":["block:fff"]}"#,
            "session:aaa",
            Some("window:ddd"),
        );
        assert_eq!(split_spawn.session_id, "session:aaa");
        assert_eq!(split_spawn.window_id.as_deref(), Some("window:ddd"));
        assert_eq!(split_spawn.block_id.as_deref(), Some("block:fff"));

        // rex session inspect --json shape
        let (cwd, windows) = parse_session_inspect_json(
            r#"{
                "session_id": "session:aaa",
                "cwd": "/Users/dev/src/vapor",
                "windows": [{
                    "window_id": "window:bbb",
                    "label": "ci",
                    "block_ids": ["block:ccc", "block:fff"]
                }]
            }"#,
        )
        .expect("parse inspect");
        assert_eq!(cwd.as_deref(), Some("/Users/dev/src/vapor"));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "window:bbb");
        assert_eq!(windows[0].label.as_deref(), Some("ci"));
        assert_eq!(windows[0].block_ids, vec!["block:ccc", "block:fff"]);
    }

    #[test]
    fn parses_gui_client_ids_and_skips_cli_clients() {
        let json = r#"{
            "clients": [
                {"client_id": "client:cli-1", "kind": "cli", "name": "rex"},
                {"client_id": "client:cli-2", "is_cli": true},
                {"client_id": "client:gui-1", "kind": "app", "name": "Rex.app"},
                {"id": "client:gui-2", "type": "gui"}
            ]
        }"#;
        assert_eq!(
            parse_gui_client_ids(json),
            vec!["client:gui-1".to_string(), "client:gui-2".to_string()]
        );
        assert!(parse_gui_client_ids("[]").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn cli_rex_client_list_sessions_inspects_and_focus_skips_cli_clients() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("vapor-rex-client-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_file = dir.join("calls.log");
        let fake_rex = dir.join("rex");

        let script = format!(
            r#"#!/bin/sh
echo "$*" >> "{log}"
case "$1 $2" in
  "session ls")
    echo '{{"sessions":[{{"session_id":"sess:1","label":"vapor"}}]}}'
    ;;
  "session inspect")
    echo '{{"session_id":"sess:1","cwd":"/tmp/vapor","windows":[{{"window_id":"win:1","label":"ci","block_ids":["blk:1"]}}]}}'
    ;;
  "focus -s")
    exit 0
    ;;
  "client ls")
    echo '{{"clients":[{{"client_id":"cli:self","kind":"cli"}},{{"client_id":"gui:dead","kind":"app"}},{{"client_id":"gui:live","kind":"app"}}]}}'
    ;;
  "-C gui:dead")
    exit 1
    ;;
  "-C gui:live")
    exit 0
    ;;
  *)
    exit 1
    ;;
esac
"#,
            log = log_file.display()
        );
        std::fs::write(&fake_rex, script).unwrap();
        std::fs::set_permissions(&fake_rex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = CliRexClient::with_binary(fake_rex);
        let sessions = client.list_sessions().expect("list_sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "sess:1");
        assert_eq!(sessions[0].cwd.as_deref(), Some("/tmp/vapor"));
        assert_eq!(sessions[0].windows.len(), 1);
        assert_eq!(sessions[0].windows[0].id, "win:1");
        assert_eq!(sessions[0].windows[0].block_ids, vec!["blk:1"]);

        let focus = client
            .focus_block("sess:1", Some("win:1"), Some("blk:1"))
            .expect("focus_block");
        assert!(focus.focused_block);
        assert!(!focus.needs_app_activate);

        let log = std::fs::read_to_string(&log_file).unwrap();
        assert!(log.contains("session ls --json --autostart=false --timeout=2s"));
        assert!(log.contains("session inspect sess:1 --json --autostart=false --timeout=2s"));
        assert!(log.contains("focus -s sess:1 blk:1 --autostart=false --timeout=2s"));
        assert!(!log.contains("-C cli:self"));
        assert!(log.contains("-C gui:dead do session.select session_id=sess:1 window_id=win:1"));
        assert!(log.contains("-C gui:live do session.select session_id=sess:1 window_id=win:1"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
