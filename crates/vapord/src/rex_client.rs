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
}

impl CliRexClient {
    /// Creates a `CliRexClient` that discovers `rex` via `PATH` or `Rex.app`.
    pub fn new() -> Self {
        Self {
            explicit_binary: None,
        }
    }

    /// Creates a `CliRexClient` pinned to an explicit `rex` binary path (useful in tests).
    pub fn with_binary(path: PathBuf) -> Self {
        Self {
            explicit_binary: Some(path),
        }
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
}

impl RexClient for CliRexClient {
    fn list_sessions(&self) -> Result<Vec<RexSessionInfo>, String> {
        let raw = self.run_rex(&[
            "session".to_string(),
            "ls".to_string(),
            "--json".to_string(),
        ])?;
        parse_sessions_json(&raw)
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
        let args =
            build_create_session_args(label, cwd, window_label, pane_label, task_id, provider);
        let raw = self.run_rex(&args)?;
        Ok(parse_spawn_result(&raw, label, Some(window_label)))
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
        let args =
            build_create_window_args(session_id, cwd, window_label, pane_label, task_id, provider);
        let raw = self.run_rex(&args)?;
        Ok(parse_spawn_result(&raw, session_id, Some(window_label)))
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
        let args = build_split_block_args(anchor_block_id, cwd, pane_label, task_id, provider);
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
                .run_rex(&["focus".to_string(), block_id.to_string()])
                .is_ok(),
            _ => false,
        };

        let mut needs_app_activate = true;
        if let Ok(clients_raw) =
            self.run_rex(&["client".to_string(), "ls".to_string(), "--json".to_string()])
            && let Some(client_id) = parse_first_client_id(&clients_raw)
        {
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
            if self.run_rex(&args).is_ok() {
                needs_app_activate = false;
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

/// Builds the `rex session new` argv. Only the opaque `task_id` is passed — never prompts or secrets.
pub fn build_create_session_args(
    label: &str,
    cwd: &str,
    window_label: &str,
    pane_label: &str,
    task_id: &str,
    provider: ProviderKind,
) -> Vec<String> {
    vec![
        "session".to_string(),
        "new".to_string(),
        "--json".to_string(),
        "--label".to_string(),
        label.to_string(),
        "--cwd".to_string(),
        cwd.to_string(),
        "--window-label".to_string(),
        window_label.to_string(),
        "--block-label".to_string(),
        pane_label.to_string(),
        "--keep-open".to_string(),
        "--focus=false".to_string(),
        "--env".to_string(),
        format!("VAPOR_TASK_ID={task_id}"),
        "--".to_string(),
        "vapor".to_string(),
        provider_cli_subcommand(provider).to_string(),
        "--task".to_string(),
        task_id.to_string(),
    ]
}

/// Builds the `rex window new` argv. Only the opaque `task_id` is passed — never prompts or secrets.
pub fn build_create_window_args(
    session_id: &str,
    cwd: &str,
    window_label: &str,
    pane_label: &str,
    task_id: &str,
    provider: ProviderKind,
) -> Vec<String> {
    vec![
        "window".to_string(),
        "new".to_string(),
        "--json".to_string(),
        "--session".to_string(),
        session_id.to_string(),
        "--cwd".to_string(),
        cwd.to_string(),
        "--label".to_string(),
        window_label.to_string(),
        "--block-label".to_string(),
        pane_label.to_string(),
        "--keep-open".to_string(),
        "--focus=false".to_string(),
        "--env".to_string(),
        format!("VAPOR_TASK_ID={task_id}"),
        "--".to_string(),
        "vapor".to_string(),
        provider_cli_subcommand(provider).to_string(),
        "--task".to_string(),
        task_id.to_string(),
    ]
}

/// Builds the `rex block split` argv. Only the opaque `task_id` is passed — never prompts or secrets.
pub fn build_split_block_args(
    anchor_block_id: &str,
    cwd: &str,
    pane_label: &str,
    task_id: &str,
    provider: ProviderKind,
) -> Vec<String> {
    vec![
        "block".to_string(),
        "split".to_string(),
        "--json".to_string(),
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
        "--".to_string(),
        "vapor".to_string(),
        provider_cli_subcommand(provider).to_string(),
        "--task".to_string(),
        task_id.to_string(),
    ]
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
            .get("id")
            .or_else(|| item.get("session_id"))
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

        let mut windows = Vec::new();
        if let Some(win_arr) = item.get("windows").and_then(Value::as_array) {
            for win in win_arr {
                let Some(win_id) = win
                    .get("id")
                    .or_else(|| win.get("window_id"))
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
                            .get("id")
                            .or_else(|| b.get("block_id"))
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
        }

        sessions.push(RexSessionInfo {
            id,
            label,
            cwd,
            windows,
        });
    }
    Ok(sessions)
}

fn parse_spawn_result(
    raw: &str,
    fallback_session: &str,
    fallback_window: Option<&str>,
) -> RexSpawnResult {
    let parsed: Option<Value> = serde_json::from_str(raw.trim()).ok();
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
                .and_then(Value::as_str)
        })
        .map(ToString::to_string)
        .or_else(|| fallback_window.map(ToString::to_string));
    let block_id = parsed
        .as_ref()
        .and_then(|v| {
            v.get("block_id")
                .or_else(|| v.get("block").and_then(|b| b.get("id")))
                .and_then(Value::as_str)
        })
        .map(ToString::to_string);

    RexSpawnResult {
        session_id,
        window_id,
        block_id,
    }
}

fn parse_first_client_id(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw.trim()).ok()?;
    let arr = value
        .as_array()
        .or_else(|| value.get("clients").and_then(Value::as_array))?;
    for item in arr {
        if let Some(id) = item
            .get("id")
            .or_else(|| item.get("client_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_args_only_pass_opaque_task_id_and_required_flags() {
        let args = build_create_session_args(
            "vapor",
            "/Users/dev/src/vapor",
            "ci",
            "fix-lint",
            "task-99",
            ProviderKind::Claude,
        );
        assert!(args.contains(&"--json".to_string()));
        assert!(args.contains(&"--keep-open".to_string()));
        assert!(args.contains(&"--focus=false".to_string()));
        assert!(args.contains(&"VAPOR_TASK_ID=task-99".to_string()));
        assert!(args.ends_with(&[
            "--".to_string(),
            "vapor".to_string(),
            "claude".to_string(),
            "--task".to_string(),
            "task-99".to_string(),
        ]));
    }

    #[test]
    fn parses_rex_sessions_and_spawn_json() {
        let json = r#"{
            "sessions": [{
                "id": "sess-1",
                "label": "vapor",
                "cwd": "/Users/dev/src/vapor",
                "windows": [{
                    "id": "win-1",
                    "label": "main",
                    "blocks": [{"id": "blk-1"}, {"id": "blk-2"}]
                }]
            }]
        }"#;
        let sessions = parse_sessions_json(json).expect("parse sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].label, "vapor");
        assert_eq!(sessions[0].windows[0].block_ids, vec!["blk-1", "blk-2"]);

        let spawn = parse_spawn_result(
            r#"{"session_id":"sess-1","window_id":"win-2","block_id":"blk-9"}"#,
            "fallback",
            None,
        );
        assert_eq!(spawn.session_id, "sess-1");
        assert_eq!(spawn.window_id.as_deref(), Some("win-2"));
        assert_eq!(spawn.block_id.as_deref(), Some("blk-9"));
    }

    #[test]
    fn parses_first_client_id() {
        assert_eq!(
            parse_first_client_id(r#"[{"id":"client-abc"}]"#).as_deref(),
            Some("client-abc")
        );
        assert_eq!(
            parse_first_client_id(r#"{"clients":[{"client_id":"c-2"}]}"#).as_deref(),
            Some("c-2")
        );
        assert_eq!(parse_first_client_id("[]"), None);
    }
}
