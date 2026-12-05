//! `RexClient` abstraction and `CliRexClient` implementation for driving Rex sessions/windows/blocks.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use vapor_core::{RexBlockSlot, RexSessionInfo, RexWindowInfo, SplitDirection};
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
        direction: SplitDirection,
        cwd: &str,
        pane_label: &str,
        task_id: &str,
        provider: ProviderKind,
    ) -> Result<RexSpawnResult, String>;

    /// Makes Rex show a task: its session's tab becomes the active one and its block takes
    /// the focus. Any of the three may be stale or missing (a session started by hand only
    /// knows its block); the answer carries what Rex has now.
    fn focus_block(
        &self,
        rex_session: &str,
        rex_window: Option<&str>,
        rex_block: Option<&str>,
    ) -> Result<FocusTaskResponse, String>;

    /// Whether the program in a block is still running. `None` when Rex cannot say.
    fn block_process(
        &self,
        _session_id: &str,
        _block_id: &str,
    ) -> Result<Option<BlockProcess>, String> {
        Ok(None)
    }

    /// Sets the label Rex shows for a block.
    fn rename_block(&self, _session_id: &str, _block_id: &str, _label: &str) -> Result<(), String> {
        Ok(())
    }

    /// Closes a block.
    fn close_block(&self, _session_id: &str, _block_id: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Whether the program a block was started with is still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockProcess {
    Running,
    Exited,
}

/// Production `RexClient` backed by the `rex` CLI binary.
///
/// Rex ships two copies of its CLI that can differ in version: the one its running server
/// was started from (on `PATH` inside Rex) and the one inside the app bundle. vapord passes
/// only flags both understand, and hands the pane its environment through the command line
/// rather than `--env`, which older copies reject and an older server drops without a word.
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

    /// Resolves the `rex` executable path: an explicit one, else the first of
    /// [`rex_binary_candidates`] that is an executable file.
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
        let _ = self.rename_block(session_id, block_id, pane_label);
    }

    /// `rex ARGS... --autostart=false --timeout=2s`: a query that must never start a server
    /// or hang the daemon.
    fn query_rex(&self, args: &[&str]) -> Result<String, String> {
        let mut argv: Vec<String> = args.iter().map(ToString::to_string).collect();
        argv.push("--autostart=false".to_string());
        argv.push("--timeout=2s".to_string());
        self.run_rex(&argv)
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

    fn block_process(
        &self,
        session_id: &str,
        block_id: &str,
    ) -> Result<Option<BlockProcess>, String> {
        let raw =
            self.query_rex(&["block", "call", "-s", session_id, "-b", block_id, "process"])?;
        Ok(parse_block_process(&raw))
    }

    fn rename_block(&self, session_id: &str, block_id: &str, label: &str) -> Result<(), String> {
        let label = label.trim();
        if block_id.trim().is_empty() || label.is_empty() {
            return Ok(());
        }
        let mut args = vec!["block", "rename"];
        if !session_id.trim().is_empty() {
            args.extend(["-s", session_id]);
        }
        args.extend([block_id, label]);
        self.query_rex(&args).map(|_| ())
    }

    fn close_block(&self, session_id: &str, block_id: &str) -> Result<(), String> {
        self.query_rex(&["block", "close", "-s", session_id, block_id])
            .map(|_| ())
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
        direction: SplitDirection,
        cwd: &str,
        pane_label: &str,
        task_id: &str,
        provider: ProviderKind,
    ) -> Result<RexSpawnResult, String> {
        let vapor_bin = resolve_vapor_binary();
        let args = build_split_block_args(
            session_id,
            anchor_block_id,
            direction,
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
        // What the task recorded can be stale (a label from before the session existed, a
        // closed block) or partial (a session started by hand only knows its block), so go
        // by what Rex has now.
        let sessions = self.list_sessions().unwrap_or_default();
        let target = locate_focus_target(&sessions, rex_session, rex_window, rex_block);
        let session_id = target.session_id.clone().unwrap_or_default();

        // Focusing a block also makes its tab the session's active one. With the block gone,
        // its tab is the closest thing left.
        let focused_block = match (&target.block_id, &target.window_id) {
            (Some(block), _) => self.query_rex(&["focus", "-s", &session_id, block]).is_ok(),
            (None, Some(window)) => {
                let _ = self.query_rex(&["window", "focus", "-s", &session_id, window]);
                false
            }
            (None, None) => false,
        };

        // Asking the app itself to switch session only works with Remote Control turned on
        // in Rex's settings. Otherwise the caller has to do it (`needs_app_activate`).
        let mut needs_app_activate = true;
        if !session_id.is_empty()
            && let Ok(clients_raw) = self.query_rex(&["client", "ls", "--json"])
        {
            for client_id in parse_gui_client_ids(&clients_raw) {
                let select_session = format!("session_id={session_id}");
                let mut args = vec!["-C", &client_id, "do", "session.select", &select_session];
                let select_window = target.window_id.as_ref().map(|w| format!("window_id={w}"));
                if let Some(arg) = select_window.as_deref() {
                    args.push(arg);
                }
                if self.query_rex(&args).is_ok() {
                    needs_app_activate = false;
                    break;
                }
            }
        }

        Ok(FocusTaskResponse {
            focused_block,
            needs_app_activate,
            rex_session: session_id,
            rex_window: target
                .window_id
                .or_else(|| rex_window.map(ToString::to_string)),
            rex_block: target
                .block_id
                .or_else(|| rex_block.map(ToString::to_string)),
            rex_session_label: target.session_label,
        })
    }
}

/// Where a task lives in Rex right now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FocusTarget {
    pub session_id: Option<String>,
    pub session_label: Option<String>,
    pub window_id: Option<String>,
    pub block_id: Option<String>,
}

/// Finds a task in the live Rex sessions. The block is the most exact thing a task knows,
/// so the session and window holding it win over what the task recorded; without it the
/// session is matched by id, then by label, and the window by id, then by label.
pub fn locate_focus_target(
    sessions: &[RexSessionInfo],
    rex_session: &str,
    rex_window: Option<&str>,
    rex_block: Option<&str>,
) -> FocusTarget {
    fn clean(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|v| !v.is_empty())
    }
    let block = clean(rex_block);
    let window = clean(rex_window);
    let session = clean(Some(rex_session));

    if let Some(block) = block {
        for sess in sessions {
            if let Some(win) = sess
                .windows
                .iter()
                .find(|w| w.block_ids.iter().any(|b| b == block))
            {
                return FocusTarget {
                    session_id: Some(sess.id.clone()),
                    session_label: Some(sess.label.clone()),
                    window_id: Some(win.id.clone()),
                    block_id: Some(block.to_string()),
                };
            }
        }
    }
    let Some(sess) = session.and_then(|wanted| {
        sessions
            .iter()
            .find(|s| s.id == wanted)
            .or_else(|| sessions.iter().find(|s| s.label == wanted))
    }) else {
        return FocusTarget::default();
    };
    let win = window.and_then(|wanted| {
        sess.windows.iter().find(|w| w.id == wanted).or_else(|| {
            sess.windows
                .iter()
                .find(|w| w.label.as_deref() == Some(wanted))
        })
    });
    FocusTarget {
        session_id: Some(sess.id.clone()),
        session_label: Some(sess.label.clone()),
        window_id: win.map(|w| w.id.clone()),
        block_id: None,
    }
}

/// Reads `rex block call ... process`: a block whose program ended has a `last_exit` and no
/// `child`.
pub fn parse_block_process(raw: &str) -> Option<BlockProcess> {
    let value: Value = serde_json::from_str(raw.trim()).ok()?;
    let has_child = value.get("child").is_some_and(|c| !c.is_null());
    let has_exit = value.get("last_exit").is_some_and(|e| !e.is_null());
    match (has_child, has_exit) {
        (true, _) => Some(BlockProcess::Running),
        (false, true) => Some(BlockProcess::Exited),
        (false, false) => None,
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

/// The command a pane runs, after Rex's own flags: `-- /usr/bin/env NAME=VALUE... vapor
/// <provider> --task <id>`. The environment travels in the command because every Rex
/// version runs it as given, while `--env` is rejected by older CLIs and dropped without a
/// word by an older server.
fn pane_command(
    task_id: &str,
    provider: ProviderKind,
    vapor_bin: &str,
    daemon_url: Option<&str>,
) -> Vec<String> {
    let mut command = vec![
        "--".to_string(),
        "/usr/bin/env".to_string(),
        format!("VAPOR_TASK_ID={task_id}"),
    ];
    if let Some(url) = daemon_url.map(str::trim).filter(|u| !u.is_empty()) {
        command.push(format!("VAPOR_DAEMON_URL={url}"));
    }
    command.extend([
        vapor_bin.to_string(),
        provider_cli_subcommand(provider).to_string(),
        "--task".to_string(),
        task_id.to_string(),
    ]);
    command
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
    ];
    args.extend(pane_command(task_id, provider, vapor_bin, daemon_url));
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
    ];
    args.extend(pane_command(task_id, provider, vapor_bin, daemon_url));
    args
}

/// Builds the top-level `rex split` argv. Only the opaque `task_id` is passed — never prompts or secrets.
#[allow(clippy::too_many_arguments)]
pub fn build_split_block_args(
    session_id: &str,
    anchor_block_id: &str,
    direction: SplitDirection,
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
        "--split".to_string(),
        direction.as_rex_arg().to_string(),
        "--cwd".to_string(),
        cwd.to_string(),
        "--label".to_string(),
        pane_label.to_string(),
        "--keep-open".to_string(),
        "--focus=false".to_string(),
    ];
    args.extend(pane_command(task_id, provider, vapor_bin, daemon_url));
    args
}

/// Where a `rex` binary may live, best first: each `PATH` directory in order (inside Rex
/// that is the copy the running server came from, so it always speaks the server's
/// version), then the copy inside the macOS app bundle.
pub fn rex_binary_candidates(path_var: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = path_var
        .map(|paths| env::split_paths(paths).map(|dir| dir.join("rex")).collect())
        .unwrap_or_default();
    candidates.push(PathBuf::from(MACOS_REX_APP_BINARY));
    candidates
}

/// Picks the first candidate that is an executable file.
pub fn select_rex_binary(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|c| is_executable_file(c)).cloned()
}

/// Searches `PATH` and the standard macOS Rex.app bundle location for the `rex` binary.
pub fn find_rex_binary() -> Option<PathBuf> {
    select_rex_binary(&rex_binary_candidates(env::var_os("PATH").as_deref()))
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
        let mut slots = Vec::new();
        if let Some(layers) = win.get("layers").and_then(Value::as_array) {
            // `rex session inspect`: each layer lists its blocks and, for tiled layers, the
            // split tree with every block's rectangle.
            for layer in layers {
                if let Some(layout) = layer.get("layout") {
                    collect_layout_slots(layout, &mut slots, 0);
                }
            }
            block_ids.extend(slots.iter().map(|slot| slot.block_id.clone()));
            for layer in layers {
                for block in layer
                    .get("blocks")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(id) = block.get("block_id").and_then(Value::as_str)
                        && !block_ids.iter().any(|known| known == id)
                    {
                        block_ids.push(id.to_string());
                    }
                }
            }
        } else if let Some(ids) = win.get("block_ids").and_then(Value::as_array) {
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
            slots,
            id: win_id,
            label: win_label,
            block_ids,
        });
    }
    windows
}

/// Walks a Rex layout tree in layout order, recording each block's rectangle in thousandths
/// of its window.
fn collect_layout_slots(node: &Value, slots: &mut Vec<RexBlockSlot>, depth: usize) {
    if depth > 64 {
        return;
    }
    if let Some(block_id) = node.get("block_id").and_then(Value::as_str) {
        let rect: Vec<u16> = node
            .get("rect")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .map(|part| {
                        let thousandths = (part.as_f64().unwrap_or(0.0) * 1000.0).round();
                        thousandths.clamp(0.0, 1000.0) as u16
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let [x, y, w, h] = rect[..] {
            slots.push(RexBlockSlot {
                block_id: block_id.to_string(),
                x,
                y,
                w,
                h,
                reusable: false,
            });
        }
        return;
    }
    if let Some(split) = node.get("split") {
        for side in ["before", "after"] {
            if let Some(child) = split.get(side) {
                collect_layout_slots(child, slots, depth + 1);
            }
        }
    }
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
        // Current Rex describes a client under `info`; a connection without one is not a
        // window anyone looks at.
        if let Some(info) = item.get("info") {
            if info.get("kind").and_then(Value::as_str) != Some("app") {
                continue;
            }
        } else if item.get("principal").is_some() || is_cli_client(item) {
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
                "--",
                "/usr/bin/env",
                "VAPOR_TASK_ID=task-99",
                "VAPOR_DAEMON_URL=http://127.0.0.1:9999",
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
                "--",
                "/usr/bin/env",
                "VAPOR_TASK_ID=task-100",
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
            SplitDirection::Below,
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
                "--split",
                "below",
                "--cwd",
                "/Users/dev/src/vapor",
                "--label",
                "fix-lint",
                "--keep-open",
                "--focus=false",
                "--",
                "/usr/bin/env",
                "VAPOR_TASK_ID=task-101",
                "VAPOR_DAEMON_URL=unix:///tmp/vapord.sock",
                "/opt/homebrew/bin/vapor",
                "agy",
                "--task",
                "task-101",
            ]
        );

        // `--env` exists only in newer Rex CLIs, and an older server drops it silently, so
        // no Rex flag carries the environment.
        for args in [&sess_args, &win_args, &split_args] {
            let rex_flags = args.iter().take_while(|arg| *arg != "--");
            assert!(!rex_flags.clone().any(|arg| arg == "--env"), "{args:?}");
        }
    }

    /// `rex session inspect --json` as Rex 0.1.0-preview.25 prints it for a window tiled as
    /// a 2×2 grid (ids shortened).
    const REAL_INSPECT_GRID: &str = r#"{
      "revision": 15,
      "session_id": "session:01a2",
      "label": "vapor",
      "active_window_id": "window:w1",
      "windows": [
        {
          "window_id": "window:w1",
          "label": "main",
          "focused_block_id": "block:b3",
          "layers": [
            {
              "layer_id": "layer:l1",
              "kind": "tiled",
              "bounds": [0, 0, 1, 1],
              "layout": {
                "rect": [0, 0, 1, 1],
                "split": {
                  "split_id": "split:s1",
                  "direction": "horizontal",
                  "ratio": 0.5,
                  "before": {
                    "rect": [0, 0, 0.5, 1],
                    "split": {
                      "split_id": "split:s2",
                      "direction": "vertical",
                      "ratio": 0.5,
                      "before": {"rect": [0, 0, 0.5, 0.5], "block_id": "block:b1"},
                      "after": {"rect": [0, 0.5, 0.5, 0.5], "block_id": "block:b3"}
                    }
                  },
                  "after": {
                    "rect": [0.5, 0, 0.5, 1],
                    "split": {
                      "split_id": "split:s3",
                      "direction": "vertical",
                      "ratio": 0.5,
                      "before": {"rect": [0.5, 0, 0.5, 0.5], "block_id": "block:b2"},
                      "after": {"rect": [0.5, 0.5, 0.5, 0.5], "block_id": "block:b4"}
                    }
                  }
                }
              },
              "blocks": [
                {"block_id": "block:b1", "label": "shell"},
                {"block_id": "block:b3", "label": "three"},
                {"block_id": "block:b2", "label": "two"},
                {"block_id": "block:b4", "label": "four"}
              ]
            }
          ]
        },
        {
          "window_id": "window:w2",
          "label": "main-2",
          "focused_block_id": "block:b5",
          "layers": [
            {
              "layer_id": "layer:l2",
              "kind": "tiled",
              "bounds": [0, 0, 1, 1],
              "layout": {"rect": [0, 0, 1, 1], "block_id": "block:b5"},
              "blocks": [{"block_id": "block:b5", "label": "shell"}]
            }
          ]
        }
      ],
      "clients": []
    }"#;

    #[test]
    fn parses_the_layout_rex_really_reports() {
        let (cwd, windows) = parse_session_inspect_json(REAL_INSPECT_GRID).expect("parse");
        assert_eq!(cwd, None);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label.as_deref(), Some("main"));
        assert_eq!(
            windows[0].block_ids,
            vec!["block:b1", "block:b3", "block:b2", "block:b4"],
            "blocks come in layout order"
        );
        let rects: Vec<_> = windows[0]
            .slots
            .iter()
            .map(|s| (s.block_id.as_str(), s.x, s.y, s.w, s.h))
            .collect();
        assert_eq!(
            rects,
            vec![
                ("block:b1", 0, 0, 500, 500),
                ("block:b3", 0, 500, 500, 500),
                ("block:b2", 500, 0, 500, 500),
                ("block:b4", 500, 500, 500, 500),
            ]
        );
        assert_eq!(windows[1].block_ids, vec!["block:b5"]);
        assert_eq!(windows[1].slots.len(), 1);
        assert_eq!((windows[1].slots[0].w, windows[1].slots[0].h), (1000, 1000));
    }

    #[test]
    fn finds_a_task_in_live_sessions_by_block_then_session_then_label() {
        let (_, windows) = parse_session_inspect_json(REAL_INSPECT_GRID).unwrap();
        let sessions = vec![RexSessionInfo {
            id: "session:01a2".into(),
            label: "vapor".into(),
            cwd: None,
            windows,
        }];
        // A session started by hand knows only its block.
        let by_block = locate_focus_target(&sessions, "", None, Some("block:b4"));
        assert_eq!(by_block.session_id.as_deref(), Some("session:01a2"));
        assert_eq!(by_block.session_label.as_deref(), Some("vapor"));
        assert_eq!(by_block.window_id.as_deref(), Some("window:w1"));
        assert_eq!(by_block.block_id.as_deref(), Some("block:b4"));

        // The block is gone: the recorded window is the closest thing left.
        let by_window = locate_focus_target(
            &sessions,
            "session:01a2",
            Some("window:w2"),
            Some("block:gone"),
        );
        assert_eq!(by_window.window_id.as_deref(), Some("window:w2"));
        assert_eq!(by_window.block_id, None);

        // A task that never got its ids recorded still has labels.
        let by_label = locate_focus_target(&sessions, "vapor", Some("main-2"), None);
        assert_eq!(by_label.session_id.as_deref(), Some("session:01a2"));
        assert_eq!(by_label.window_id.as_deref(), Some("window:w2"));

        assert_eq!(
            locate_focus_target(&sessions, "session:closed", None, Some("block:gone")),
            FocusTarget::default()
        );
    }

    #[test]
    fn reads_whether_a_block_program_ended() {
        assert_eq!(
            parse_block_process(r#"{"last_exit":{"exit_code":0},"home":"/Users/dev"}"#),
            Some(BlockProcess::Exited)
        );
        assert_eq!(
            parse_block_process(
                r#"{"last_exit":null,"child":{"pid":19053,"name":"sleep"},"home":"/Users/dev"}"#
            ),
            Some(BlockProcess::Running)
        );
        assert_eq!(parse_block_process(r#"{"home":"/Users/dev"}"#), None);
        assert_eq!(parse_block_process("Error: block target not found"), None);
    }

    #[cfg(unix)]
    #[test]
    fn rex_binary_is_the_first_executable_candidate_path_before_the_app_bundle() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("vapor-rex-select-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (first, second) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        // The first PATH entry holds a `rex` that is not executable; the second a real one.
        std::fs::write(first.join("rex"), "not a program").unwrap();
        std::fs::set_permissions(first.join("rex"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        std::fs::write(second.join("rex"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(second.join("rex"), std::fs::Permissions::from_mode(0o755))
            .unwrap();

        let path_var = std::env::join_paths([&first, &second]).unwrap();
        let candidates = rex_binary_candidates(Some(&path_var));
        assert_eq!(
            candidates,
            vec![
                first.join("rex"),
                second.join("rex"),
                PathBuf::from(MACOS_REX_APP_BINARY)
            ]
        );
        assert_eq!(select_rex_binary(&candidates), Some(second.join("rex")));
        assert_eq!(select_rex_binary(&[first.join("rex")]), None);
        assert_eq!(
            rex_binary_candidates(None),
            vec![PathBuf::from(MACOS_REX_APP_BINARY)]
        );
        let _ = std::fs::remove_dir_all(&dir);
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

        // What Rex really lists: the app, a second connection of the app without a
        // description, and the CLI asking.
        let real = r#"{"clients": [
            {"client_id": "client:app", "info": {"kind": "app", "platform": "macos", "name": "Rex"},
             "principal": {"kind": "peer", "pid": 10654}, "session_ids": ["session:1"]},
            {"client_id": "client:bare", "principal": {"kind": "peer", "pid": 10654}},
            {"client_id": "client:cli", "info": {"kind": "cli", "name": "rex"},
             "principal": {"kind": "peer", "pid": 53765}}
        ]}"#;
        assert_eq!(parse_gui_client_ids(real), vec!["client:app".to_string()]);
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
        assert_eq!(focus.rex_session, "sess:1");
        assert_eq!(focus.rex_session_label.as_deref(), Some("vapor"));

        // Focusing a task whose Rex session was closed reports an empty rex_session.
        let missing = client
            .focus_block("sess:closed", Some("win:gone"), Some("blk:gone"))
            .expect("focus_block for closed session");
        assert!(!missing.focused_block);
        assert!(missing.needs_app_activate);
        assert_eq!(missing.rex_session, "");
        assert_eq!(missing.rex_session_label, None);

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
