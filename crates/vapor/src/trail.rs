//! Invoke the locally installed Trail or ask the daemon for a read-only route forecast.
use crate::VaporClient;
use vapor_proto::ProviderKind;

pub async fn run(args: Vec<String>) -> Result<i32, String> {
    if args.first().is_some_and(|s| s == "advise") {
        let usage =
            "vapor trail advise --provider <codex|claude|agy> --fuel <amount> [--model <exact-id>]";
        if args.get(1).is_some_and(|s| s == "--help" || s == "-h") {
            println!("{usage}");
            return Ok(0);
        }
        let mut provider = None;
        let mut fuel = None;
        let mut model = None;
        for pair in args[1..].chunks(2) {
            let [name, value] = pair else {
                return Err(usage.to_owned());
            };
            match name.as_str() {
                "--provider" if provider.is_none() => {
                    provider = Some(match value.as_str() {
                        "openai" | "codex" => ProviderKind::Codex,
                        "anthropic" | "claude" => ProviderKind::Claude,
                        "google" | "antigravity" | "agy" => ProviderKind::Antigravity,
                        _ => return Err(usage.to_owned()),
                    })
                }
                "--model" if model.is_none() && vapor_providers::trail::model_id(value) => {
                    model = Some(value.as_str())
                }
                "--fuel" if fuel.is_none() => {
                    fuel = Some(
                        value
                            .parse::<f64>()
                            .ok()
                            .filter(|x| x.is_finite() && *x > 0.0)
                            .ok_or(usage)?,
                    )
                }
                _ => return Err(usage.to_owned()),
            }
        }
        let advice = VaporClient::from_env()?
            .trail_advice(provider.ok_or(usage)?, fuel.ok_or(usage)?, model)
            .await?;
        println!(
            "{}",
            serde_json::to_string_pretty(&advice).map_err(|e| e.to_string())?
        );
        return Ok(0);
    }
    let path = vapor_providers::trail::archive_path().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new("python3");
    cmd.arg("-I").arg(path).args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(format!(
            "cannot launch Vapor Trail with Python 3.9+: {}",
            cmd.exec()
        ))
    }
    #[cfg(not(unix))]
    {
        cmd.status()
            .map(|s| s.code().unwrap_or(1))
            .map_err(|e| e.to_string())
    }
}

/// All paths here come from the wrapper's own child and are confined to the
/// provider profile. Directory-wide modification time cannot identify a writer.
#[derive(Clone)]
pub(crate) struct NativeSource {
    pub bin: String,
    pub profile_key: String,
    pub kind: ProviderKind,
    pub profile: std::path::PathBuf,
    pub cwd: String,
    pub explicit_id: Option<String>,
    pub pid: u32,
}

impl NativeSource {
    fn live_payer(&self, now: u64) -> Option<String> {
        let cwd = std::path::Path::new(&self.cwd);
        let subject = match self.kind {
            ProviderKind::Codex => {
                let reading = vapor_providers::codex_rpc::probe_codex_child_usage(
                    &self.bin,
                    &self.profile,
                    cwd,
                    now,
                )
                .ok()?;
                vapor_providers::trail::codex_subject(&reading)?
            }
            ProviderKind::Claude => {
                if !claude_billing_settings_clear(&self.profile, cwd) {
                    return None;
                }
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                let output = runtime
                    .block_on(async {
                        tokio::time::timeout(
                            std::time::Duration::from_secs(4),
                            tokio::process::Command::new(&self.bin)
                                .args(["auth", "status", "--json"])
                                .env("CLAUDE_CONFIG_DIR", &self.profile)
                                .current_dir(cwd)
                                .stdin(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .kill_on_drop(true)
                                .output(),
                        )
                        .await
                    })
                    .ok()?
                    .ok()?;
                if !output.status.success() || output.stdout.len() > 65536 {
                    return None;
                }
                let auth: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
                if auth["apiProvider"] != "firstParty" {
                    return None;
                }
                vapor_providers::trail::claude_subject(&auth, &self.profile)?
            }
            ProviderKind::Antigravity => return None,
        };
        Some(vapor_providers::trail::account_key(self.kind, &subject))
    }

    pub(crate) fn receipt_source(&self) -> Option<(String, std::path::PathBuf)> {
        use vapor_providers::trail::uuid;
        if self.kind == ProviderKind::Claude
            && let Some(id) = &self.explicit_id
        {
            if !uuid(id) {
                return None;
            }
            // The UUID was passed to this exact child. Claude may create the project
            // directory and transcript only on the first turn. Reserve no account binding
            // until the file materializes at this exact, unredirected location.
            let mut path = self.profile.canonicalize().ok()?;
            for component in [
                "projects".to_owned(),
                vapor_providers::claude::slug_for_cwd(&self.cwd),
                format!("{id}.jsonl"),
            ] {
                path.push(component);
                match path.symlink_metadata() {
                    Ok(metadata) if metadata.is_symlink() => return None,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
            }
            return Some((id.clone(), path));
        }
        let root = match self.kind {
            ProviderKind::Claude => self
                .profile
                .join("projects")
                .join(vapor_providers::claude::slug_for_cwd(&self.cwd)),
            ProviderKind::Codex => self.profile.join("sessions"),
            ProviderKind::Antigravity => return None,
        }
        .canonicalize()
        .ok()?;

        let mut matches = std::collections::BTreeSet::new();
        for path in writable_files(self.pid) {
            let Ok(path) = path.canonicalize() else {
                continue;
            };
            if !path.starts_with(&root)
                || path.extension().and_then(|p| p.to_str()) != Some("jsonl")
            {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|p| p.to_str()) else {
                continue;
            };
            let id = match self.kind {
                ProviderKind::Codex if stem.starts_with("rollout-") => {
                    stem.get(stem.len().saturating_sub(36)..)
                }
                ProviderKind::Claude if path.parent() == Some(root.as_path()) => Some(stem),
                _ => None,
            };
            if let Some(id) = id.filter(|s| uuid(s)) {
                if self.kind == ProviderKind::Codex && !codex_subscription_rollout(&path, id) {
                    continue;
                }
                matches.insert((id.to_owned(), path));
            }
        }
        (matches.len() == 1).then(|| matches.pop_first()).flatten()
    }
}

fn codex_subscription_rollout(path: &std::path::Path, id: &str) -> bool {
    use std::io::{BufRead, BufReader, Read};
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut line = Vec::new();
    if BufReader::new(file)
        .take(512 * 1024)
        .read_until(b'\n', &mut line)
        .is_err()
    {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line) else {
        return false;
    };
    value["type"] == "session_meta"
        && value["payload"]["id"] == id
        && value["payload"]["model_provider"] == "openai"
}

#[cfg(target_os = "linux")]
fn writable_files(pid: u32) -> Vec<std::path::PathBuf> {
    let base = std::path::PathBuf::from(format!("/proc/{pid}"));
    let Ok(entries) = std::fs::read_dir(base.join("fd")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let flags = std::fs::read_to_string(base.join("fdinfo").join(e.file_name())).ok()?;
            let value = flags.lines().find_map(|s| s.strip_prefix("flags:"))?.trim();
            if u32::from_str_radix(value, 8).ok()? & 3 == 0 {
                return None;
            }
            std::fs::read_link(e.path()).ok()
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn writable_files(pid: u32) -> Vec<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let Ok(out) = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-w", "-b", "-a", "-p", &pid.to_string(), "-F0fan"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let mut write = false;
    let mut result = Vec::new();
    for field in out.stdout.split(|&b| b == 0) {
        let field = field.strip_prefix(b"\n").unwrap_or(field);
        match field.first() {
            Some(b'f') => write = false,
            Some(b'a') => write = matches!(&field[1..], b"w" | b"u"),
            Some(b'n') if write => result.push(std::path::PathBuf::from(
                std::ffi::OsStr::from_bytes(&field[1..]),
            )),
            _ => {}
        }
    }
    result
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn writable_files(_: u32) -> Vec<std::path::PathBuf> {
    Vec::new()
}

type Receipt = (String, std::path::PathBuf);
struct Observation {
    token: vapor_proto::LeaseToken,
    account: String,
    receipt: Receipt,
    since: f64,
    seen: f64,
    meter_at: u64,
}

impl Observation {
    fn advance(&mut self, previous: Option<Self>) -> Option<(f64, f64)> {
        let old = previous?;
        if self.token != old.token
            || self.account != old.account
            || self.receipt != old.receipt
            || self.seen <= old.seen
            || self.seen - old.seen > 120.0
            || self.meter_at < old.meter_at
        {
            return None;
        }
        self.since = old.since;
        let until = self.seen.min(self.meter_at as f64);
        (self.meter_at > old.meter_at && until > old.since).then_some((old.since, until))
    }
}

pub(crate) struct Tracker {
    previous: Option<Observation>,
    first_payer: Option<(vapor_proto::LeaseToken, String, bool)>,
    archive: std::path::PathBuf,
}

impl Tracker {
    pub fn new() -> Option<Self> {
        Some(Self {
            previous: None,
            first_payer: None,
            archive: vapor_providers::trail::archive_path().ok()?,
        })
    }

    /// Observe both ends. Nothing before the first sample, after a swap, or on a
    /// shared server whose transcript writer we cannot identify is assigned.
    pub fn sample<T: vapor_core::PoolTransport>(
        &mut self,
        transport: &T,
        token: vapor_proto::LeaseToken,
        session: &vapor_proto::SessionId,
        source: &NativeSource,
    ) {
        let previous = self.previous.take();
        let Some(binding) = transport.trail_binding(token) else {
            return;
        };
        if binding.profile_key != source.profile_key
            || vapor_providers::trail::profile_key(&source.profile).as_ref()
                != Some(&source.profile_key)
            || binding.provider != source.kind
            || &binding.session_id != session
            || binding.account.len() != 64
            || !binding.account.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return;
        }
        let Some(receipt) = source.receipt_source() else {
            return;
        };
        let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
            return;
        };
        let now = now.as_secs_f64();
        if (binding.acquired_at as f64) > now || (binding.observed_at as f64) > now {
            return;
        }
        if self
            .first_payer
            .as_ref()
            .is_none_or(|(old, _, _)| *old != token)
        {
            self.first_payer = Some((token, binding.account.clone(), false));
        }
        let (_, first, changed) = self
            .first_payer
            .as_mut()
            .expect("lease has an initial payer");
        *changed |= first != &binding.account;
        if *changed {
            return;
        }
        // Recheck the child's own profile and working directory at each boundary. The
        // daemon deliberately uses isolated, first-party probe options which can differ.
        if previous
            .as_ref()
            .is_none_or(|old| old.token != token || old.meter_at != binding.observed_at)
        {
            match source.live_payer(now as u64) {
                Some(key) if &key == first => {}
                Some(_) => {
                    *changed = true;
                    return;
                }
                None => return,
            }
        }
        let mut next = Observation {
            token,
            account: binding.account.clone(),
            receipt: receipt.clone(),
            since: now,
            seen: now,
            meter_at: binding.observed_at,
        };
        let interval = next.advance(previous);
        self.previous = Some(next);
        let Some((from, until)) = interval else {
            return;
        };
        let key = binding.account;
        let (id, path) = receipt;
        if !path.is_file() {
            return;
        }
        let ok = self
            .command()
            .args([
                "bind-window",
                "--account",
                &key,
                "--provider",
                vapor_providers::trail::provider(source.kind),
                "--session",
                &id,
                "--from",
                &from.to_string(),
                "--until",
                &until.to_string(),
            ])
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            if let Some(last) = &mut self.previous {
                last.since = until;
            }
            let option = match source.kind {
                ProviderKind::Claude => "--claude",
                ProviderKind::Codex => "--codex",
                ProviderKind::Antigravity => return,
            };
            let _ = self.command().args(["sync", option]).arg(path).status();
        }
    }

    fn command(&self) -> std::process::Command {
        use std::process::Stdio;
        let mut command = std::process::Command::new("python3");
        command
            .arg("-I")
            .arg(&self.archive)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }
}

/// A first-party login can coexist with a higher-precedence API helper in settings.
/// Inspect only routing keys. Values and project content never leave the process.
fn claude_billing_settings_clear(profile: &std::path::Path, cwd: &std::path::Path) -> bool {
    use std::{fs, path::PathBuf};
    let mut files = vec![
        profile.join("settings.json"),
        profile.join("settings.local.json"),
    ];
    for dir in cwd.ancestors() {
        files.push(dir.join(".claude/settings.json"));
        files.push(dir.join(".claude/settings.local.json"));
    }
    let managed = if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode")
    } else {
        PathBuf::from("/etc/claude-code")
    };
    files.push(managed.join("managed-settings.json"));
    match fs::read_dir(managed.join("managed-settings.d")) {
        Ok(items) => {
            for item in items {
                let Ok(item) = item else { return false };
                if item.path().extension().is_some_and(|x| x == "json") {
                    files.push(item.path());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    if cfg!(target_os = "macos")
        && PathBuf::from("/Library/Managed Preferences/com.anthropic.claudecode.plist").exists()
    {
        return false;
    }
    files.iter().all(|file| {
        use std::io::Read;
        let handle = match fs::File::open(file) {
            Ok(f) => f,
            Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
        };
        let mut text = Vec::new();
        if handle.take(1024 * 1024 + 1).read_to_end(&mut text).is_err() || text.len() > 1024 * 1024
        {
            return false;
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&text) else {
            return false;
        };
        v.is_object()
            && v.get("apiKeyHelper").is_none()
            && !v.get("env").and_then(|x| x.as_object()).is_some_and(|env| {
                env.keys()
                    .any(|key| CLAUDE_BILLING_ENV.contains(&key.as_str()))
            })
    })
}

const CLAUDE_BILLING_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CONFIG_DIR_OVERRIDE",
    "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
];

/// Custom billing routes, including API or cloud sessions, cannot use the enrollment's
/// subscription evidence. Only instrument the ordinary local interactive form.
pub(crate) fn local_subscription(spec: &vapor_core::SpawnSpec, kind: ProviderKind) -> bool {
    if !matches!(
        (kind, spec.program.as_str()),
        (ProviderKind::Claude, "claude") | (ProviderKind::Codex, "codex")
    ) {
        return false;
    }
    let markers: &[&str] = match kind {
        ProviderKind::Claude => CLAUDE_BILLING_ENV,
        ProviderKind::Codex => &[
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "OPENAI_BASE_URL",
            "CODEX_REMOTE_APP_SERVER_URL",
        ],
        ProviderKind::Antigravity => return false,
    };
    if markers
        .iter()
        .any(|k| std::env::var_os(k).is_some() || spec.env.iter().any(|(name, _)| name == k))
    {
        return false;
    }
    // A queued prompt follows "--". It can contain arbitrary prose.
    let mut args = spec.argv.iter().take_while(|s| *s != "--");
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--model" | "-m" if args.next().is_some() => {}
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(token: u64, seen: f64, meter_at: u64) -> Observation {
        Observation {
            token: vapor_proto::LeaseToken(token),
            account: "a".to_string(),
            receipt: ("id".to_string(), "/synthetic/file".into()),
            since: seen,
            seen,
            meter_at,
        }
    }

    #[test]
    fn bracket_only_same_receipt_on_unbroken_lease_with_new_account_evidence() {
        let first = sample(1, 101.1, 99);
        let mut same = sample(1, 115.0, 99);
        assert_eq!(same.advance(Some(first)), None);
        let mut refresh = sample(1, 125.0, 122);
        assert_eq!(refresh.advance(Some(same)), Some((101.1, 122.0)));
        let mut rotated = sample(2, 131.0, 129);
        assert_eq!(rotated.advance(Some(refresh)), None);
        let mut resumed = sample(2, 500.0, 495);
        assert_eq!(resumed.advance(Some(rotated)), None);
        let mut next = sample(2, 505.0, 503);
        next.account = "b".into();
        assert_eq!(next.advance(Some(resumed)), None);
    }

    #[test]
    fn project_billing_helper_disables_subscription_attribution() {
        let profile = std::env::temp_dir().join(format!(
            "vapor-trail-project-settings-{}",
            std::process::id()
        ));
        let project = profile.join("workspace");
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        std::fs::write(
            project.join(".claude/settings.local.json"),
            br#"{"apiKeyHelper":"fixture"}"#,
        )
        .unwrap();
        assert!(!claude_billing_settings_clear(&profile, &project));
        std::fs::remove_dir_all(&profile).unwrap();
    }

    #[test]
    fn generated_claude_session_can_be_observed_before_its_first_turn() {
        let id = vapor_providers::trail::new_claude_id(&[]).unwrap();
        let profile = std::env::temp_dir().join(format!("vapor-trail-before-turn-{id}"));
        std::fs::create_dir(&profile).unwrap();
        let source = NativeSource {
            kind: ProviderKind::Claude,
            bin: "claude".into(),
            cwd: "/workspace".into(),
            explicit_id: Some(id.clone()),
            pid: std::process::id(),
            profile_key: vapor_providers::trail::profile_key(&profile).unwrap(),
            profile: profile.clone(),
        };
        let expected = profile
            .canonicalize()
            .unwrap()
            .join("projects/-workspace")
            .join(format!("{id}.jsonl"));
        assert_eq!(source.receipt_source(), Some((id, expected)));
        std::fs::remove_dir(&profile).unwrap();
    }

    #[test]
    fn uniquely_open_native_writer_identifies_the_wrapped_codex_session() {
        use std::io::Write;
        let id = vapor_providers::trail::new_claude_id(&[]).unwrap();
        let profile = std::env::temp_dir().join(format!("vapor-trail-writer-{id}"));
        let sessions = profile.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let path = sessions.join(format!("rollout-fixture-{id}.jsonl"));
        let mut writer = std::fs::File::create(&path).unwrap();
        writeln!(
            writer,
            "{}",
            serde_json::json!({"type":"session_meta","payload":{"id":id,"model_provider":"openai"}})
        )
        .unwrap();
        let source = NativeSource {
            kind: ProviderKind::Codex,
            bin: "codex".into(),
            cwd: "/".into(),
            explicit_id: None,
            pid: std::process::id(),
            profile_key: vapor_providers::trail::profile_key(&profile).unwrap(),
            profile: profile.clone(),
        };
        assert_eq!(
            source.receipt_source(),
            Some((id, path.canonicalize().unwrap()))
        );
        drop(writer);
        assert!(source.receipt_source().is_none());
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn verify_native_codex_rollout_identity_and_billing_route() {
        use std::io::Write;
        let id = "8842a3a5-b05f-49eb-82c5-afc979c92bd0";
        let path = std::env::temp_dir().join(format!(
            "vapor-trail-test-{}-{}.jsonl",
            std::process::id(),
            id
        ));
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({"type":"session_meta","payload":{"id":id,"model_provider":"custom"}})
        )
        .unwrap();
        assert!(!codex_subscription_rollout(&path, id));
        std::fs::write(&path, serde_json::json!({"type":"session_meta","payload":{"id":id,"model_provider":"openai"}}).to_string()).unwrap();
        assert!(codex_subscription_rollout(&path, id));
        assert!(!codex_subscription_rollout(&path, "another-id"));
        drop(f);
        std::fs::remove_file(&path).unwrap();
    }
}
