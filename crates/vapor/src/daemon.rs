//! macOS `LaunchAgent` (`town.vapor.vapord`) lifecycle management for `vapor daemon`.
//!
//! Plist rendering, binary discovery, and path validation are pure functions so they
//! are unit-testable on both macOS and Linux.

#[cfg(target_os = "macos")]
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

use crate::client::VaporClient;

/// Reverse-DNS LaunchAgent label for `vapord`.
pub const LAUNCH_AGENT_LABEL: &str = "town.vapor.vapord";

/// Default TCP listen address for the installed LaunchAgent.
pub const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:7845";

/// Configuration rendered into `~/Library/LaunchAgents/town.vapor.vapord.plist`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchAgentConfig {
    pub label: String,
    pub vapord_bin: PathBuf,
    pub listen: String,
    pub state_path: PathBuf,
    pub log_path: PathBuf,
    pub path_env: String,
    pub relay: bool,
}

/// Options for `vapor daemon install`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOptions {
    pub listen: String,
    pub state: Option<String>,
    pub force: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN_ADDR.to_string(),
            state: None,
            force: false,
        }
    }
}

/// Parsed summary of `launchctl print gui/<uid>/town.vapor.vapord`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchctlStatus {
    pub loaded: bool,
    pub state: Option<String>,
    pub pid: Option<u32>,
}

/// Returns `~/Library/LaunchAgents/town.vapor.vapord.plist`.
pub fn default_plist_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}

/// Returns `~/.config/vapor/pool.json`.
pub fn default_state_path(home: &Path) -> PathBuf {
    home.join(".config").join("vapor").join("pool.json")
}

/// Returns `~/Library/Logs/vapord.log`.
pub fn default_log_path(home: &Path) -> PathBuf {
    home.join("Library").join("Logs").join("vapord.log")
}

/// Returns the default `PATH` for the `LaunchAgent` so `vapord` launched under
/// `launchd` can locate `claude`, `codex`, `agy`, and `vapor`.
pub fn default_launch_agent_path(home: &Path) -> String {
    let local_bin = home.join(".local").join("bin");
    format!(
        "{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        local_bin.to_string_lossy()
    )
}

/// Expands a leading `~` or `~/` against `home`.
pub fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Returns `true` if `path` points inside a Cargo `/target/debug/` build directory.
pub fn is_debug_build_path(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    normalized.contains("/target/debug/")
}

/// Validates a candidate `vapord` binary path, rejecting `/target/debug/` unless `force` is true.
pub fn validate_vapord_binary(path: &Path, force: bool) -> Result<PathBuf, String> {
    if !path.is_file() {
        return Err(format!("vapord binary not found at `{}`", path.display()));
    }
    if is_debug_build_path(path) && !force {
        return Err(format!(
            "refusing to install debug binary `{}` (contains `/target/debug/`); build/install a release binary or pass `--force`",
            path.display()
        ));
    }
    Ok(path.to_path_buf())
}

/// Resolves the `vapord` binary from:
/// 1. Sibling of `current_exe` (if provided)
/// 2. `<home>/.local/bin/vapord`
/// 3. `/opt/homebrew/bin/vapord`
///
/// Rejects `/target/debug/` candidates unless `force == true`.
pub fn resolve_vapord_binary(
    current_exe: Option<&Path>,
    home: &Path,
    force: bool,
) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(exe) = current_exe
        && let Some(parent) = exe.parent()
    {
        candidates.push(parent.join("vapord"));
    }
    candidates.push(home.join(".local").join("bin").join("vapord"));
    candidates.push(PathBuf::from("/opt/homebrew/bin/vapord"));

    resolve_vapord_binary_from_candidates(&candidates, force)
}

/// Pure helper that selects the first valid `vapord` binary from `candidates`.
pub fn resolve_vapord_binary_from_candidates(
    candidates: &[PathBuf],
    force: bool,
) -> Result<PathBuf, String> {
    let mut rejected_debug: Option<PathBuf> = None;

    for candidate in candidates {
        if !candidate.is_file() {
            continue;
        }
        if is_debug_build_path(candidate) && !force {
            if rejected_debug.is_none() {
                rejected_debug = Some(candidate.clone());
            }
            continue;
        }
        return Ok(candidate.clone());
    }

    if let Some(debug_path) = rejected_debug {
        return Err(format!(
            "refusing to install debug binary `{}` (contains `/target/debug/`); build/install a release binary or pass `--force`",
            debug_path.display()
        ));
    }

    Err(
        "could not locate `vapord` binary (checked next to `vapor`, `~/.local/bin/vapord`, and `/opt/homebrew/bin/vapord`)"
            .to_string(),
    )
}

/// Renders a canonical macOS `launchd` property list XML document for `town.vapor.vapord`.
pub fn render_launch_agent_plist(cfg: &LaunchAgentConfig) -> String {
    let label = xml_escape(&cfg.label);
    let bin = xml_escape(&cfg.vapord_bin.to_string_lossy());
    let listen = xml_escape(&cfg.listen);
    let state = xml_escape(&cfg.state_path.to_string_lossy());
    let log = xml_escape(&cfg.log_path.to_string_lossy());
    let path_env = xml_escape(&cfg.path_env);

    let relay_arg = if cfg.relay {
        "\n    <string>--relay</string>"
    } else {
        ""
    };

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>--listen</string>
    <string>{listen}</string>
    <string>--state</string>
    <string>{state}</string>{relay_arg}
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path_env}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Parses key fields from `launchctl print gui/<uid>/town.vapor.vapord` output.
pub fn parse_launchctl_print_output(stdout: &str) -> LaunchctlStatus {
    let mut state = None;
    let mut pid = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("state =") {
            let val = rest.trim();
            if !val.is_empty() {
                state = Some(val.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("pid =")
            && let Ok(parsed) = rest.trim().parse::<u32>()
        {
            pid = Some(parsed);
        }
    }

    LaunchctlStatus {
        loaded: true,
        state,
        pid,
    }
}

fn resolve_home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is not set".to_string())
}

#[cfg(target_os = "macos")]
fn current_uid() -> Result<String, String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| format!("failed to run `id -u`: {e}"))?;
    if !output.status.success() {
        return Err(format!("`id -u` exited with {}", output.status));
    }
    let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if uid.is_empty() {
        return Err("`id -u` returned empty output".to_string());
    }
    Ok(uid)
}

#[cfg(target_os = "macos")]
fn launchctl_domain() -> Result<String, String> {
    Ok(format!("gui/{}", current_uid()?))
}

#[cfg(target_os = "macos")]
fn launchctl_service_target() -> Result<String, String> {
    Ok(format!("{}/{LAUNCH_AGENT_LABEL}", launchctl_domain()?))
}

#[cfg(target_os = "macos")]
fn run_launchctl(args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("launchctl")
        .args(args)
        .output()
        .map_err(|e| format!("failed to invoke `launchctl {}`: {e}", args.join(" ")))
}

/// Installs and bootstraps the `town.vapor.vapord` LaunchAgent on macOS.
pub fn install_daemon(opts: &InstallOptions) -> Result<(), String> {
    if opts.listen.parse::<SocketAddr>().is_err() {
        return Err(format!(
            "invalid `--listen` address `{}` (expected host:port, e.g. {DEFAULT_LISTEN_ADDR})",
            opts.listen
        ));
    }

    let home = resolve_home_dir()?;
    let current_exe = std::env::current_exe().ok();
    let vapord_bin = resolve_vapord_binary(current_exe.as_deref(), &home, opts.force)?;
    let state_path = match &opts.state {
        Some(raw) => expand_tilde(raw, &home),
        None => default_state_path(&home),
    };
    let log_path = default_log_path(&home);
    let plist_path = default_plist_path(&home);

    let relay = crate::cloud::cloud_config_path(&home).is_file();
    let cfg = LaunchAgentConfig {
        label: LAUNCH_AGENT_LABEL.to_string(),
        vapord_bin: vapord_bin.clone(),
        listen: opts.listen.clone(),
        state_path: state_path.clone(),
        log_path: log_path.clone(),
        path_env: default_launch_agent_path(&home),
        relay,
    };
    let plist_xml = render_launch_agent_plist(&cfg);

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (plist_path, plist_xml);
        Err("`vapor daemon install` LaunchAgent management is only supported on macOS".to_string())
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create LaunchAgents directory `{}`: {e}",
                    parent.display()
                )
            })?;
        }
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create Logs directory `{}`: {e}",
                    parent.display()
                )
            })?;
        }
        if let Some(parent) = state_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create state directory `{}`: {e}",
                    parent.display()
                )
            })?;
        }

        fs::write(&plist_path, plist_xml)
            .map_err(|e| format!("failed to write plist `{}`: {e}", plist_path.display()))?;

        let domain = launchctl_domain()?;
        let service = launchctl_service_target()?;
        // Unload any previous instance before bootstrapping the updated plist.
        let _ = run_launchctl(&["bootout", &service]);

        let plist_str = plist_path.to_string_lossy().into_owned();
        let output = run_launchctl(&["bootstrap", &domain, &plist_str])?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "`launchctl bootstrap {domain} {plist_str}` failed: {stderr}"
            ));
        }

        println!("Installed LaunchAgent `{LAUNCH_AGENT_LABEL}`");
        println!("  Plist:   {}", plist_path.display());
        println!("  Binary:  {}", vapord_bin.display());
        println!("  Listen:  {}", opts.listen);
        println!("  State:   {}", state_path.display());
        println!("  Log:     {}", log_path.display());
        if relay {
            println!("  Relay:   enabled (--relay)");
        }
        Ok(())
    }
}

/// Starts the `town.vapor.vapord` LaunchAgent.
pub fn start_daemon() -> Result<(), String> {
    #[cfg(not(target_os = "macos"))]
    {
        Err("`vapor daemon start` LaunchAgent management is only supported on macOS".to_string())
    }

    #[cfg(target_os = "macos")]
    {
        let home = resolve_home_dir()?;
        let plist_path = default_plist_path(&home);
        let domain = launchctl_domain()?;
        let service = launchctl_service_target()?;

        let print_out = run_launchctl(&["print", &service])?;
        if print_out.status.success() {
            let kick = run_launchctl(&["kickstart", "-k", &service])?;
            if !kick.status.success() {
                let stderr = String::from_utf8_lossy(&kick.stderr).trim().to_string();
                return Err(format!(
                    "`launchctl kickstart -k {service}` failed: {stderr}"
                ));
            }
            println!("Started `{LAUNCH_AGENT_LABEL}`.");
            return Ok(());
        }

        if !plist_path.is_file() {
            return Err(format!(
                "LaunchAgent plist `{}` is not installed; run `vapor daemon install` first",
                plist_path.display()
            ));
        }
        let plist_str = plist_path.to_string_lossy().into_owned();
        let boot = run_launchctl(&["bootstrap", &domain, &plist_str])?;
        if !boot.status.success() {
            let stderr = String::from_utf8_lossy(&boot.stderr).trim().to_string();
            return Err(format!(
                "`launchctl bootstrap {domain} {plist_str}` failed: {stderr}"
            ));
        }
        println!("Started `{LAUNCH_AGENT_LABEL}`.");
        Ok(())
    }
}

/// Restarts the `town.vapor.vapord` LaunchAgent.
pub fn restart_daemon() -> Result<(), String> {
    start_daemon()
}

/// Stops the `town.vapor.vapord` LaunchAgent.
pub fn stop_daemon() -> Result<(), String> {
    #[cfg(not(target_os = "macos"))]
    {
        Err("`vapor daemon stop` LaunchAgent management is only supported on macOS".to_string())
    }

    #[cfg(target_os = "macos")]
    {
        let service = launchctl_service_target()?;
        let print_out = run_launchctl(&["print", &service])?;
        if !print_out.status.success() {
            println!("`{LAUNCH_AGENT_LABEL}` is not loaded.");
            return Ok(());
        }
        let out = run_launchctl(&["bootout", &service])?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!("`launchctl bootout {service}` failed: {stderr}"));
        }
        println!("Stopped `{LAUNCH_AGENT_LABEL}`.");
        Ok(())
    }
}

/// Unloads and removes the `town.vapor.vapord` LaunchAgent plist.
pub fn uninstall_daemon() -> Result<(), String> {
    #[cfg(not(target_os = "macos"))]
    {
        Err(
            "`vapor daemon uninstall` LaunchAgent management is only supported on macOS"
                .to_string(),
        )
    }

    #[cfg(target_os = "macos")]
    {
        let home = resolve_home_dir()?;
        let plist_path = default_plist_path(&home);
        let service = launchctl_service_target()?;

        let _ = run_launchctl(&["bootout", &service]);
        if plist_path.exists() {
            fs::remove_file(&plist_path)
                .map_err(|e| format!("failed to remove plist `{}`: {e}", plist_path.display()))?;
        }
        println!(
            "Uninstalled LaunchAgent `{LAUNCH_AGENT_LABEL}` ({}).",
            plist_path.display()
        );
        Ok(())
    }
}

/// Checks `GET /v1/health` and `launchctl print gui/<uid>/town.vapor.vapord`.
pub async fn status_daemon() -> Result<i32, String> {
    let client = VaporClient::from_env()?;
    let health = client.health_info().await?;

    let home = resolve_home_dir().ok();
    let plist_path = home.as_deref().map(default_plist_path);
    let plist_installed = plist_path.as_ref().is_some_and(|p| p.is_file());

    #[cfg(target_os = "macos")]
    let launchctl_status = {
        let service = launchctl_service_target()?;
        let out = run_launchctl(&["print", &service])?;
        if out.status.success() {
            Some(parse_launchctl_print_output(&String::from_utf8_lossy(
                &out.stdout,
            )))
        } else {
            Some(LaunchctlStatus {
                loaded: false,
                state: None,
                pid: None,
            })
        }
    };

    #[cfg(not(target_os = "macos"))]
    let launchctl_status: Option<LaunchctlStatus> = None;

    match &health {
        Some(h) => println!("HTTP /v1/health:  {} (vapord {})", h.status, h.version),
        None => println!("HTTP /v1/health:  unreachable"),
    }

    if let Some(ref plist) = plist_path {
        println!(
            "LaunchAgent:      {} ({})",
            if plist_installed {
                "installed"
            } else {
                "not installed"
            },
            plist.display()
        );
    }

    if let Some(ref lc) = launchctl_status {
        if lc.loaded {
            let state = lc.state.as_deref().unwrap_or("loaded");
            match lc.pid {
                Some(pid) => println!("launchctl:        {state} (pid {pid})"),
                None => println!("launchctl:        {state}"),
            }
        } else {
            println!("launchctl:        not loaded");
        }
    }

    if health.is_some() { Ok(0) } else { Ok(1) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapor-daemon-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn renders_valid_launch_agent_plist() {
        let home = Path::new("/Users/alice");
        let cfg = LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            vapord_bin: PathBuf::from("/opt/homebrew/bin/vapord"),
            listen: "127.0.0.1:7845".to_string(),
            state_path: default_state_path(home),
            log_path: default_log_path(home),
            path_env: default_launch_agent_path(home),
            relay: false,
        };
        let xml = render_launch_agent_plist(&cfg);

        assert!(xml.contains("<key>Label</key>\n  <string>town.vapor.vapord</string>"));
        assert!(xml.contains("<string>/opt/homebrew/bin/vapord</string>"));
        assert!(xml.contains("<string>--listen</string>\n    <string>127.0.0.1:7845</string>"));
        assert!(xml.contains(
            "<string>--state</string>\n    <string>/Users/alice/.config/vapor/pool.json</string>"
        ));
        assert!(!xml.contains("<string>--relay</string>"));

        let relay_cfg = LaunchAgentConfig { relay: true, ..cfg };
        let relay_xml = render_launch_agent_plist(&relay_cfg);
        assert!(relay_xml.contains("<string>--relay</string>"));
        assert!(xml.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(xml.contains(
            "<key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>"
        ));
        assert!(xml.contains(
            "<key>StandardOutPath</key>\n  <string>/Users/alice/Library/Logs/vapord.log</string>"
        ));
        assert!(xml.contains(
            "<key>StandardErrorPath</key>\n  <string>/Users/alice/Library/Logs/vapord.log</string>"
        ));
    }

    #[test]
    fn plist_includes_environment_variables_path() {
        let home = Path::new("/Users/alice");
        let cfg = LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            vapord_bin: PathBuf::from("/opt/homebrew/bin/vapord"),
            listen: "127.0.0.1:7845".to_string(),
            state_path: default_state_path(home),
            log_path: default_log_path(home),
            path_env: default_launch_agent_path(home),
            relay: false,
        };
        let xml = render_launch_agent_plist(&cfg);

        assert!(xml.contains(
            "<key>EnvironmentVariables</key>\n  <dict>\n    <key>PATH</key>\n    <string>/Users/alice/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>\n  </dict>"
        ));
    }

    #[test]
    fn plist_escapes_xml_special_characters() {
        let home = Path::new("/Users/a&b");
        let cfg = LaunchAgentConfig {
            label: LAUNCH_AGENT_LABEL.to_string(),
            vapord_bin: PathBuf::from("/Users/a&b/bin/vapord"),
            listen: "127.0.0.1:7845".to_string(),
            state_path: PathBuf::from("/Users/a&b/<pool>.json"),
            log_path: PathBuf::from("/Users/a&b/vapord.log"),
            path_env: default_launch_agent_path(home),
            relay: false,
        };
        let xml = render_launch_agent_plist(&cfg);
        assert!(xml.contains("/Users/a&amp;b/bin/vapord"));
        assert!(xml.contains("/Users/a&amp;b/&lt;pool&gt;.json"));
        assert!(xml.contains("/Users/a&amp;b/.local/bin:/opt/homebrew/bin"));
    }

    #[test]
    fn rejects_target_debug_binary_unless_force_is_set() {
        let root = temp_dir("debug-reject");
        let debug_dir = root.join("repo/target/debug");
        fs::create_dir_all(&debug_dir).unwrap();
        let debug_bin = debug_dir.join("vapord");
        fs::write(&debug_bin, "#!/bin/sh\n").unwrap();

        assert!(is_debug_build_path(&debug_bin));
        let err = resolve_vapord_binary_from_candidates(std::slice::from_ref(&debug_bin), false)
            .unwrap_err();
        assert!(err.contains("/target/debug/"));
        assert!(err.contains("--force"));

        let ok = resolve_vapord_binary_from_candidates(std::slice::from_ref(&debug_bin), true)
            .expect("force allows debug binary");
        assert_eq!(ok, debug_bin);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_sibling_release_or_fallback_local_bin() {
        let root = temp_dir("resolve-order");
        let release_dir = root.join("repo/target/release");
        let local_bin_dir = root.join("home/.local/bin");
        fs::create_dir_all(&release_dir).unwrap();
        fs::create_dir_all(&local_bin_dir).unwrap();

        let sibling_vapord = release_dir.join("vapord");
        let local_vapord = local_bin_dir.join("vapord");
        fs::write(&local_vapord, "local").unwrap();

        // When sibling doesn't exist, falls back to ~/.local/bin/vapord.
        let resolved =
            resolve_vapord_binary(Some(&release_dir.join("vapor")), &root.join("home"), false)
                .unwrap();
        assert_eq!(resolved, local_vapord);

        // When sibling exists, prefers sibling next to current_exe.
        fs::write(&sibling_vapord, "sibling").unwrap();
        let resolved2 =
            resolve_vapord_binary(Some(&release_dir.join("vapor")), &root.join("home"), false)
                .unwrap();
        assert_eq!(resolved2, sibling_vapord);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn expands_tilde_and_default_paths() {
        let home = Path::new("/Users/bob");
        assert_eq!(expand_tilde("~", home), PathBuf::from("/Users/bob"));
        assert_eq!(
            expand_tilde("~/.config/vapor/pool.json", home),
            PathBuf::from("/Users/bob/.config/vapor/pool.json")
        );
        assert_eq!(
            expand_tilde("/var/lib/vapor/pool.json", home),
            PathBuf::from("/var/lib/vapor/pool.json")
        );
        assert_eq!(
            default_plist_path(home),
            PathBuf::from("/Users/bob/Library/LaunchAgents/town.vapor.vapord.plist")
        );
    }

    #[test]
    fn parses_launchctl_print_output() {
        let sample = "\
gui/501/town.vapor.vapord = {
    active count = 1
    state = running
    pid = 4242
}
";
        let status = parse_launchctl_print_output(sample);
        assert!(status.loaded);
        assert_eq!(status.state.as_deref(), Some("running"));
        assert_eq!(status.pid, Some(4242));
    }
}
