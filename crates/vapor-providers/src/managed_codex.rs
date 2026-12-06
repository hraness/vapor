//! Local Diocles work seats. Keys select authority bindings, never executable paths.
use serde::Deserialize;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use vapor_core::contracts::SpawnSpec;
use vapor_proto::{AccountRecord, UsageSnapshot};

pub const PREFIX: &str = "codex:managed:";
const BRIDGE: &str = include_str!("managed_codex.mjs");

#[derive(Debug, Deserialize)]
pub struct ManagedCodexSeat {
    pub profile_key: String,
    pub label: String,
    pub ready: bool,
    pub reason: String,
    pub identity: Option<String>,
}

#[derive(Deserialize)]
pub struct Observation {
    pub reason: String,
    pub usage: Option<UsageSnapshot>,
    pub subject: Option<String>,
    pub plan: Option<String>,
}

pub fn valid_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// Old/manual enrollments must not turn a managed, personal or control home into a raw launch.
pub fn owns_profile(_home: &Path, path: &Path) -> bool {
    fn reserved(path: &Path) -> bool {
        path.ancestors().any(|dir| {
            dir.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(valid_key)
                && dir
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| matches!(name, "codex-profiles" | "codex-personal"))
        })
    }
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    reserved(path) || reserved(&resolved)
}

fn node() -> io::Result<PathBuf> {
    for bin in [
        "/opt/homebrew/bin/node",
        "/usr/local/bin/node",
        "/usr/bin/node",
    ] {
        if Path::new(bin).is_file() {
            return Ok(bin.into());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Diocles requires a system Node runtime",
    ))
}

fn arguments(home: &Path, op: &str) -> Vec<String> {
    vec![
        "--input-type=module".into(),
        "-e".into(),
        BRIDGE.into(),
        "--".into(),
        op.into(),
        home.to_string_lossy().into_owned(),
    ]
}

fn read_output(home: &Path, op: &str, key: Option<&str>) -> io::Result<Vec<u8>> {
    let mut child = Command::new(node()?)
        .args(arguments(home, op))
        .args(key)
        .current_dir(std::env::temp_dir())
        .env("HOME", home)
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now()
        + Duration::from_secs(match op {
            "inventory" => 8,
            "qualify" => 90,
            _ => 30,
        });
    let mut output = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Diocles pipe missing"))?;
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = (|| {
            let mut bytes = vec![];
            (&mut output).take(131073).read_to_end(&mut bytes)?;
            Ok::<_, io::Error>(bytes)
        })();
        let _ = send.send(result);
    });
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(io::Error::other("Diocles authority unavailable"));
            }
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Diocles authority timeout",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let bytes = receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Diocles pipe timeout"))??;
    if bytes.len() > 131072 {
        return Err(io::Error::other("Diocles response too large"));
    }
    Ok(bytes)
}

fn read<T: serde::de::DeserializeOwned>(home: &Path, op: &str, key: Option<&str>) -> io::Result<T> {
    serde_json::from_slice(&read_output(home, op, key)?).map_err(io::Error::other)
}

pub fn inventory(home: &Path) -> io::Result<Vec<ManagedCodexSeat>> {
    if !home.join(".config/oh/config.json").is_file()
        && !home.join(".config/diocles/config.json").is_file()
    {
        return Ok(vec![]);
    }
    let rows: Vec<ManagedCodexSeat> = read(home, "inventory", None)?;
    if rows.len() > 64
        || rows.iter().any(|r| {
            !valid_key(&r.profile_key)
                || r.label.is_empty()
                || r.label.len() > 254
                || r.ready != (r.reason == "ready")
        })
    {
        return Err(io::Error::other("Invalid Diocles inventory"));
    }
    Ok(rows)
}
pub fn observe(home: &Path, key: &str) -> io::Result<Observation> {
    if !valid_key(key) {
        return Err(io::Error::other("Invalid Diocles binding"));
    }
    read(home, "observe", Some(key))
}
/// Renew the local authority's account-only work proof. This never signs a user in.
pub fn qualify(home: &Path, key: &str) -> io::Result<ManagedCodexSeat> {
    if !valid_key(key) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid Diocles binding",
        ));
    }
    read(home, "qualify", Some(key))
}
pub fn spawn_spec(
    account: &AccountRecord,
    cwd: &str,
    args: Vec<String>,
) -> Result<SpawnSpec, String> {
    let key = account
        .id
        .0
        .strip_prefix(PREFIX)
        .filter(|k| valid_key(k))
        .ok_or("Invalid managed Codex seat")?;
    if account.config_dir.is_some() {
        return Err("A managed Codex seat cannot supply a config directory".into());
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("No local home")?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut argv = arguments(&home, "launch");
    argv.push(key.into());
    argv.push(exe.to_string_lossy().into_owned());
    argv.extend(args);
    Ok(SpawnSpec {
        program: node()
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .into_owned(),
        argv,
        env: vec![
            ("NODE_OPTIONS".into(), String::new()),
            ("NODE_PATH".into(), String::new()),
        ],
        cwd: cwd.into(),
        initial_prompt_via_queue: true,
    })
}
