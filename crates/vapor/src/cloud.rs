//! Vapor Cloud device-flow login, logout, and status commands.
//!
//! Credentials are persisted with `0600` permissions at `~/.config/vapor/cloud.json`.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vapor_providers::host_identity::load_or_create_host_id;

use crate::client::{
    AUTH_TOKEN_ENV, DAEMON_URL_ENV, DEFAULT_DAEMON_URL, DaemonEndpoint, VaporClient,
    http_request_async_with_auth,
};
use crate::rex::open_url_via_rex;

/// Default Vapor Cloud relay URL.
pub const DEFAULT_CLOUD_URL: &str = "https://vapor.town";

/// Pricing page URL shown when a Vapor Cloud subscription is not yet active.
pub const PRICING_URL: &str = "https://vapor.town/pricing";

const CLOUD_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CLOUD_IO_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_POLL_INTERVAL_SECS: u64 = 3;
const DEFAULT_DEVICE_EXPIRES_SECS: u64 = 600;
const MAX_LINK_INPUT_BYTES: usize = 16 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Persisted Vapor Cloud credentials at `~/.config/vapor/cloud.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudConfig {
    pub relay_url: String,
    pub token: String,
    pub device_id: String,
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

impl std::fmt::Debug for CloudConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudConfig")
            .field("relay_url", &self.relay_url)
            .field("token", &"[redacted]")
            .field("device_id", &self.device_id)
            .field("host_id", &self.host_id)
            .finish_non_exhaustive()
    }
}

/// Returns `<home>/.config/vapor/cloud.json`.
pub fn cloud_config_path(home: &Path) -> PathBuf {
    home.join(".config").join("vapor").join("cloud.json")
}

/// Loads `<home>/.config/vapor/cloud.json` if present and valid.
pub fn load_cloud_config(home: &Path) -> Option<CloudConfig> {
    let raw = fs::read_to_string(cloud_config_path(home)).ok()?;
    serde_json::from_str::<CloudConfig>(&raw).ok()
}

/// Atomically writes `cloud.json` with `0600` permissions on Unix.
pub fn save_cloud_config_atomic(path: &Path, cfg: &CloudConfig) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create `{}`: {e}", parent.display()))?;
    }

    let _lock = lock_cloud_config(path)?;
    let payload = serde_json::to_vec_pretty(cfg)
        .map_err(|e| format!("failed to serialize cloud config: {e}"))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cloud.json");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut owned_temporary = false;
    let write_res = (|| -> Result<(), String> {
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
                .map_err(|e| format!("failed to create temp file `{}`: {e}", tmp_path.display()))?
        };
        #[cfg(not(unix))]
        let mut file = fs::File::create(&tmp_path)
            .map_err(|e| format!("failed to create temp file `{}`: {e}", tmp_path.display()))?;
        owned_temporary = true;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
        }

        file.write_all(&payload)
            .map_err(|e| format!("failed to write cloud config: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync cloud config: {e}"))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        if owned_temporary {
            let _ = fs::remove_file(&tmp_path);
        }
        return Err(err);
    }

    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to persist `{}`: {e}", path.display())
    })
}

fn lock_cloud_config(path: &Path) -> Result<fs::File, String> {
    let lock_path = path.with_file_name("cloud.json.lock");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(lock_path)
        .map_err(|_| "failed to open cloud credential lock".to_string())?;
    lock.lock()
        .map_err(|_| "failed to lock cloud credentials".to_string())?;
    Ok(lock)
}

fn constant_time_token_eq(left: &str, right: &str) -> bool {
    let mut difference = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        difference |= usize::from(
            left.as_bytes().get(index).copied().unwrap_or(0)
                ^ right.as_bytes().get(index).copied().unwrap_or(0),
        );
    }
    difference == 0
}

/// Removes only the exact native credential, preserving independent CLI logins.
pub fn unlink_cloud_in_home(home: &Path, token: &str) -> Result<bool, String> {
    let path = cloud_config_path(home);
    if !path.exists() {
        return Ok(false);
    }
    let _lock = lock_cloud_config(&path)?;
    let Some(config) = load_cloud_config(home) else {
        return Ok(false);
    };
    if !constant_time_token_eq(&config.token, token) {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("failed to remove linked cloud credential".to_string()),
    }
}

/// Resolves the local hostname used as `deviceName` and `hostId`.
pub fn local_hostname() -> String {
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Ok(raw) = fs::read_to_string("/etc/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(output) = Command::new("hostname").arg("-s").output()
        && output.status.success()
    {
        let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    "local".to_string()
}

fn resolve_home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is not set".to_string())
}

fn open_browser_best_effort(url: &str) {
    if open_url_via_rex(url).is_ok() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(url).status();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(url).status();
    }
}

#[derive(Debug, Deserialize)]
struct DeviceStartResponse {
    #[serde(alias = "deviceCode", alias = "device_code")]
    device_code: String,
    #[serde(alias = "userCode", alias = "user_code")]
    user_code: String,
    #[serde(alias = "verificationUrl", alias = "verification_url")]
    verification_url: String,
    #[serde(default, alias = "intervalSecs", alias = "interval_secs")]
    interval: Option<u64>,
    #[serde(default, alias = "expiresIn", alias = "expires_in")]
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct DevicePollResponse {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default, alias = "deviceId", alias = "device_id")]
    device_id: Option<String>,
    #[serde(default, alias = "hostId", alias = "host_id")]
    host_id: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(
        default,
        alias = "subscriptionActive",
        alias = "subscription_active",
        alias = "active"
    )]
    subscription_active: Option<bool>,
    #[serde(default)]
    device: Option<DevicePollDevice>,
    #[serde(default)]
    user: Option<DevicePollUser>,
    #[serde(default)]
    subscription: Option<DevicePollSubscription>,
}

#[derive(Debug, Deserialize)]
struct DevicePollDevice {
    id: String,
    #[serde(rename = "hostId")]
    host_id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DevicePollUser {
    email: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DevicePollSubscription {
    active: Option<bool>,
}

#[derive(Deserialize)]
struct LinkInput {
    token: String,
    #[serde(default, alias = "cloudUrl")]
    cloud_url: Option<String>,
}

#[derive(Deserialize)]
struct CurrentDeviceResponse {
    device: DevicePollDevice,
    user: Option<DevicePollUser>,
}

fn local_daemon_client() -> Result<VaporClient, String> {
    let url = std::env::var(DAEMON_URL_ENV).unwrap_or_else(|_| DEFAULT_DAEMON_URL.to_string());
    let endpoint = DaemonEndpoint::parse(&url)?;
    require_local_daemon_endpoint(&endpoint)?;
    Ok(VaporClient::new(&url, None)?.with_bearer_token(std::env::var(AUTH_TOKEN_ENV).ok()))
}

fn require_local_daemon_endpoint(endpoint: &DaemonEndpoint) -> Result<(), String> {
    if let DaemonEndpoint::Tcp { host, .. } = endpoint
        && !host.eq_ignore_ascii_case("localhost")
        && !host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return Err("cloud host linking requires a loopback or Unix-socket daemon".to_string());
    }
    Ok(())
}

async fn local_daemon_host_ids(client: &VaporClient) -> Result<Vec<String>, String> {
    let endpoint = client
        .endpoint()
        .ok_or_else(|| "local daemon endpoint missing".to_string())?;
    let response = http_request_async_with_auth(
        endpoint,
        "GET",
        "/v1/hosts",
        None,
        client.bearer_token(),
        CLOUD_CONNECT_TIMEOUT,
        CLOUD_IO_TIMEOUT,
    )
    .await
    .map_err(|_| {
        "cannot reach the local daemon; start or update vapord before linking this host".to_string()
    })?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "local daemon host identity returned HTTP {}; update or authenticate vapord",
            response.status
        ));
    }
    let hosts: Vec<vapor_proto::HostSummary> = serde_json::from_slice(&response.body)
        .map_err(|_| "local daemon returned invalid host identities".to_string())?;
    Ok(hosts.into_iter().map(|host| host.host_id.0).collect())
}

/// Native applications pipe a bounded credential JSON document to this command;
/// tokens never occur on argv, stdout, or in generated error messages.
pub async fn link_cloud_from_stdin() -> Result<i32, String> {
    let mut input = Vec::new();
    std::io::stdin()
        .lock()
        .take((MAX_LINK_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut input)
        .map_err(|_| "failed to read cloud link input".to_string())?;
    let home = resolve_home_dir()?;
    let config = link_cloud_with_options(&input, &home, &local_daemon_client()?).await?;
    println!(
        "{}",
        serde_json::json!({"ok":true,"host_id":config.host_id,"device_id":config.device_id,"relay_url":config.relay_url})
    );
    Ok(0)
}

/// Native sign-out sends the revoked token on stdin for conditional local removal.
pub fn unlink_cloud_from_stdin() -> Result<i32, String> {
    let mut input = Vec::new();
    std::io::stdin()
        .lock()
        .take((MAX_LINK_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut input)
        .map_err(|_| "failed to read cloud unlink input".to_string())?;
    if input.len() > MAX_LINK_INPUT_BYTES {
        return Err("cloud unlink input exceeds 16 KiB".to_string());
    }
    let input: LinkInput = serde_json::from_slice(&input)
        .map_err(|_| "cloud unlink expects JSON containing token".to_string())?;
    if input.token.is_empty() || input.token.len() > 1024 {
        return Err("invalid cloud credential".to_string());
    }
    let unlinked = unlink_cloud_in_home(&resolve_home_dir()?, &input.token)?;
    println!("{}", serde_json::json!({"ok":true,"unlinked":unlinked}));
    Ok(0)
}

/// Verifies both the cloud device and local daemon identity before persisting.
pub async fn link_cloud_with_options(
    input: &[u8],
    home: &Path,
    daemon: &VaporClient,
) -> Result<CloudConfig, String> {
    require_local_daemon_endpoint(
        daemon
            .endpoint()
            .ok_or_else(|| "local daemon endpoint missing".to_string())?,
    )?;
    if input.len() > MAX_LINK_INPUT_BYTES {
        return Err("cloud link input exceeds 16 KiB".to_string());
    }
    let input: LinkInput = serde_json::from_slice(input).map_err(|_| {
        "cloud link expects JSON containing token and optional cloud_url".to_string()
    })?;
    if input.token.is_empty()
        || input.token.len() > 1024
        || input
            .token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("invalid cloud credential".to_string());
    }
    let relay_url = input
        .cloud_url
        .as_deref()
        .unwrap_or(DEFAULT_CLOUD_URL)
        .trim_end_matches('/');
    let endpoint = parse_cloud_origin(relay_url)?;
    let response = http_request_async_with_auth(
        &endpoint,
        "GET",
        "/api/device/current",
        None,
        Some(&input.token),
        CLOUD_CONNECT_TIMEOUT,
        CLOUD_IO_TIMEOUT,
    )
    .await
    .map_err(|_| "cloud credential verification failed".to_string())?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "cloud credential verification returned HTTP {}",
            response.status
        ));
    }
    let current: CurrentDeviceResponse = serde_json::from_slice(&response.body)
        .map_err(|_| "cloud returned an invalid current-device response".to_string())?;
    let host_id = current
        .device
        .host_id
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "cloud device is not bound to a host".to_string())?;
    if !matches!(
        current.device.kind.as_deref(),
        Some("mac" | "cli" | "host" | "linux")
    ) || current.device.id.is_empty()
    {
        return Err("cloud credential must belong to a host device".to_string());
    }
    if !local_daemon_host_ids(daemon).await?.contains(&host_id) {
        return Err("cloud device host identity does not match the local daemon".to_string());
    }
    let install_host = load_or_create_host_id(home)
        .map_err(|_| "failed to load persistent installation identity".to_string())?;
    if host_id != install_host.0 {
        return Err("cloud device host identity does not match this installation".to_string());
    }
    let config = CloudConfig {
        relay_url: relay_url.to_string(),
        token: input.token,
        device_id: current.device.id,
        host_id,
        email: current.user.and_then(|user| user.email),
    };
    save_cloud_config_atomic(&cloud_config_path(home), &config)?;
    Ok(config)
}

/// Runs `vapor login [--url <url>]` using the device-code authorization flow.
pub async fn login_cloud(url: Option<&str>) -> Result<i32, String> {
    let home = resolve_home_dir()?;
    let base_url = url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_CLOUD_URL)
        .trim_end_matches('/');
    let host_name = local_hostname();

    let local_host = match local_daemon_client() {
        Ok(client) => local_daemon_host_ids(&client)
            .await
            .ok()
            .and_then(|hosts| hosts.into_iter().next()),
        Err(_) => None,
    };
    let (cfg, subscription_active) =
        login_cloud_with_host(base_url, &host_name, &home, true, local_host).await?;

    println!();
    match cfg.email.as_deref() {
        Some(email) => println!("Logged in to Vapor Cloud as {email}"),
        None => println!("Logged in to Vapor Cloud ({})", cfg.relay_url),
    }
    println!("  Config:  {}", cloud_config_path(&home).display());
    println!("  Host ID: {}", cfg.host_id);
    println!("  Device:  {}", cfg.device_id);
    println!();
    println!("Next steps:");
    println!("  1. Install/update LaunchAgent with relay enabled: vapor daemon install");
    println!("  2. Restart the daemon to connect:                 vapor daemon restart");
    if subscription_active == Some(false) {
        println!();
        println!("Note: Your Vapor Cloud subscription is not yet active.");
        println!("      Activate it at {PRICING_URL}");
    }
    Ok(0)
}

/// Internal testable implementation of the device-auth login flow.
pub async fn login_cloud_with_options(
    base_url: &str,
    host_name: &str,
    home: &Path,
    open_browser: bool,
) -> Result<(CloudConfig, Option<bool>), String> {
    login_cloud_with_host(base_url, host_name, home, open_browser, None).await
}

async fn login_cloud_with_host(
    base_url: &str,
    host_name: &str,
    home: &Path,
    open_browser: bool,
    local_host: Option<String>,
) -> Result<(CloudConfig, Option<bool>), String> {
    login_cloud_with_wait(
        base_url,
        host_name,
        home,
        open_browser,
        local_host,
        tokio::time::sleep,
    )
    .await
}

async fn login_cloud_with_wait<W, F>(
    base_url: &str,
    host_name: &str,
    home: &Path,
    open_browser: bool,
    local_host: Option<String>,
    mut wait: W,
) -> Result<(CloudConfig, Option<bool>), String>
where
    W: FnMut(Duration) -> F,
    F: std::future::Future<Output = ()>,
{
    let endpoint = parse_cloud_origin(base_url)?;
    let host_id = load_or_create_host_id(home)
        .map_err(|_| "failed to load persistent installation identity".to_string())?
        .0;
    if local_host
        .as_ref()
        .is_some_and(|daemon_host| daemon_host != &host_id)
    {
        return Err("local daemon identity does not match this installation; restart or update vapord before login".to_string());
    }
    let start_body = serde_json::to_vec(&serde_json::json!({
        "deviceName": host_name,
        "kind": if cfg!(target_os = "macos") { "mac" } else { "host" },
        "hostId": host_id,
    }))
    .map_err(|e| format!("failed to serialize device start request: {e}"))?;

    let start_resp = http_request_async_with_auth(
        &endpoint,
        "POST",
        "/api/device/start",
        Some(&start_body),
        None,
        CLOUD_CONNECT_TIMEOUT,
        CLOUD_IO_TIMEOUT,
    )
    .await?;

    if !(200..300).contains(&start_resp.status) {
        let detail = String::from_utf8_lossy(&start_resp.body);
        return Err(format!(
            "device auth start failed (HTTP {}): {}",
            start_resp.status,
            detail.trim()
        ));
    }

    let started: DeviceStartResponse = serde_json::from_slice(&start_resp.body)
        .map_err(|e| format!("invalid /api/device/start JSON: {e}"))?;
    let verification_endpoint = DaemonEndpoint::parse(&started.verification_url)?;
    if !endpoint.same_origin(&verification_endpoint) {
        return Err("device verification URL must use the configured relay origin".to_string());
    }

    println!("Authorize this host with Vapor Cloud:");
    println!("  Code: {}", started.user_code);
    println!("  URL:  {}", started.verification_url);
    println!("Waiting for approval...");

    if open_browser {
        open_browser_best_effort(&started.verification_url);
    }

    let mut poll_interval = Duration::from_secs(
        started
            .interval
            .unwrap_or(DEFAULT_POLL_INTERVAL_SECS)
            .clamp(1, 30),
    );
    let expires_in = Duration::from_secs(
        started
            .expires_in
            .unwrap_or(DEFAULT_DEVICE_EXPIRES_SECS)
            .clamp(10, DEFAULT_DEVICE_EXPIRES_SECS),
    );
    let deadline = Instant::now() + expires_in;
    let poll_body = serde_json::to_vec(&serde_json::json!({
        "deviceCode": started.device_code,
    }))
    .map_err(|e| format!("failed to serialize device poll request: {e}"))?;

    loop {
        if Instant::now() >= deadline {
            return Err("device login timed out waiting for approval".to_string());
        }

        let poll_resp = http_request_async_with_auth(
            &endpoint,
            "POST",
            "/api/device/poll",
            Some(&poll_body),
            None,
            CLOUD_CONNECT_TIMEOUT,
            CLOUD_IO_TIMEOUT,
        )
        .await?;

        if poll_resp.status == 202 || poll_resp.status == 428 {
            wait(poll_interval).await;
            continue;
        }

        if let Ok(parsed) = serde_json::from_slice::<DevicePollResponse>(&poll_resp.body) {
            if (200..300).contains(&poll_resp.status)
                && let Some(token) = parsed.token.filter(|t| !t.trim().is_empty())
            {
                let device_id = parsed
                    .device
                    .as_ref()
                    .map(|d| d.id.clone())
                    .or(parsed.device_id)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        "approved device response did not include a device ID".to_string()
                    })?;
                let approved_host_id = parsed
                    .device
                    .and_then(|d| d.host_id)
                    .or(parsed.host_id)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        "approved device response did not include a host ID".to_string()
                    })?;
                if approved_host_id != host_id {
                    return Err(
                        "approved device identity does not match this installation".to_string()
                    );
                }
                let cfg = CloudConfig {
                    relay_url: base_url.trim_end_matches('/').to_string(),
                    token,
                    device_id,
                    host_id: approved_host_id,
                    email: parsed.user.and_then(|u| u.email).or(parsed.email),
                };
                save_cloud_config_atomic(&cloud_config_path(home), &cfg)?;
                return Ok((
                    cfg,
                    parsed
                        .subscription
                        .and_then(|s| s.active)
                        .or(parsed.subscription_active),
                ));
            }

            let status_or_err = parsed
                .status
                .as_deref()
                .or_else(|| {
                    parsed.error.as_ref().and_then(|err| {
                        err.as_str()
                            .or_else(|| err.get("code").and_then(Value::as_str))
                    })
                })
                .unwrap_or("")
                .to_ascii_lowercase();

            match status_or_err.as_str() {
                "pending" | "authorization_pending" => {
                    wait(poll_interval).await;
                    continue;
                }
                "slow_down" => {
                    poll_interval =
                        (poll_interval + Duration::from_secs(2)).min(Duration::from_secs(15));
                    wait(poll_interval).await;
                    continue;
                }
                "expired" | "expired_token" => {
                    return Err("device code expired; run `vapor login` again".to_string());
                }
                "denied" | "access_denied" => {
                    return Err("device login was denied".to_string());
                }
                _ => {}
            }
        }

        if !(200..300).contains(&poll_resp.status) {
            let detail = String::from_utf8_lossy(&poll_resp.body);
            return Err(format!(
                "device auth poll failed (HTTP {}): {}",
                poll_resp.status,
                detail.trim()
            ));
        }

        wait(poll_interval).await;
    }
}

/// Cloud credentials must use TLS, with loopback HTTP reserved for local development.
pub fn require_secure_cloud_endpoint(endpoint: &DaemonEndpoint) -> Result<(), String> {
    match endpoint {
        DaemonEndpoint::Tcp { host, tls, .. }
            if *tls
                || host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback()) =>
        {
            Ok(())
        }
        _ => Err(
            "Vapor Cloud requires HTTPS (HTTP is supported only on loopback for development)"
                .to_string(),
        ),
    }
}

fn parse_cloud_origin(raw: &str) -> Result<DaemonEndpoint, String> {
    let endpoint = DaemonEndpoint::parse(raw).map_err(|_| "invalid cloud origin".to_string())?;
    require_secure_cloud_endpoint(&endpoint)?;
    if !matches!(&endpoint, DaemonEndpoint::Tcp { base_path, .. } if base_path.is_empty()) {
        return Err("cloud URL must be an origin without a path or query".to_string());
    }
    Ok(endpoint)
}

/// Runs `vapor logout`: revokes the device via `DELETE /api/devices/:id`
/// and removes `~/.config/vapor/cloud.json`.
pub async fn logout_cloud() -> Result<i32, String> {
    let home = resolve_home_dir()?;
    logout_cloud_in_home(&home).await
}

/// Testable implementation of `vapor logout`.
pub async fn logout_cloud_in_home(home: &Path) -> Result<i32, String> {
    let path = cloud_config_path(home);
    let Some(cfg) = load_cloud_config(home) else {
        if path.exists() {
            return Err(
                "local cloud credentials are malformed; preserved the file for repair".to_string(),
            );
        }
        println!("Not logged in to Vapor Cloud.");
        return Ok(0);
    };

    if !cfg.device_id.trim().is_empty() {
        let endpoint = parse_cloud_origin(&cfg.relay_url)?;
        let revoke_path = format!("/api/devices/{}", cfg.device_id);
        let response = http_request_async_with_auth(
            &endpoint,
            "DELETE",
            &revoke_path,
            None,
            Some(&cfg.token),
            CLOUD_CONNECT_TIMEOUT,
            CLOUD_IO_TIMEOUT,
        )
        .await.map_err(|_| "remote device revocation failed; retained local credential so `vapor logout` can be retried".to_string())?;
        if !(200..300).contains(&response.status) && !matches!(response.status, 401 | 404 | 410) {
            return Err(format!(
                "remote device revocation returned HTTP {}; retained local credential for retry",
                response.status
            ));
        }
    }

    if !unlink_cloud_in_home(home, &cfg.token)? {
        println!("Revoked the prior cloud device; a newer local sign-in remains linked.");
        return Ok(0);
    }

    println!("Logged out of Vapor Cloud and removed {}.", path.display());
    Ok(0)
}

/// Runs `vapor cloud status`: checks `/api/billing/status` and `/api/devices`.
pub async fn cloud_status() -> Result<i32, String> {
    let home = resolve_home_dir()?;
    let output = fetch_cloud_status_in_home(&home).await?;
    print!("{output}");
    Ok(0)
}

/// Testable implementation of `vapor cloud status`.
pub async fn fetch_cloud_status_in_home(home: &Path) -> Result<String, String> {
    let Some(cfg) = load_cloud_config(home) else {
        return Err(
            "not logged in to Vapor Cloud (run `vapor login` to link this host)".to_string(),
        );
    };

    let endpoint = parse_cloud_origin(&cfg.relay_url)?;
    let (billing_res, devices_res) = tokio::join!(
        http_request_async_with_auth(
            &endpoint,
            "GET",
            "/api/billing/status",
            None,
            Some(&cfg.token),
            CLOUD_CONNECT_TIMEOUT,
            CLOUD_IO_TIMEOUT,
        ),
        http_request_async_with_auth(
            &endpoint,
            "GET",
            "/api/devices",
            None,
            Some(&cfg.token),
            CLOUD_CONNECT_TIMEOUT,
            CLOUD_IO_TIMEOUT,
        ),
    );

    let mut out = String::new();
    out.push_str(&format!("Relay URL: {}\n", cfg.relay_url));
    out.push_str(&format!("Host ID:   {}\n", cfg.host_id));
    out.push_str(&format!("Device ID: {}\n", cfg.device_id));
    if let Some(ref email) = cfg.email {
        out.push_str(&format!("Account:   {email}\n"));
    }

    match billing_res {
        Ok(resp) if (200..300).contains(&resp.status) => {
            if let Ok(val) = serde_json::from_slice::<Value>(&resp.body) {
                let status = val
                    .get("status")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        val.get("active")
                            .and_then(Value::as_bool)
                            .map(|b| if b { "active" } else { "inactive" })
                    })
                    .unwrap_or("unknown");
                let plan = val
                    .get("plan")
                    .and_then(Value::as_str)
                    .or_else(|| val.get("tier").and_then(Value::as_str));
                match plan {
                    Some(p) => out.push_str(&format!("Billing:   {status} ({p})\n")),
                    None => out.push_str(&format!("Billing:   {status}\n")),
                }
                if status == "inactive" || status == "none" || status == "canceled" {
                    out.push_str(&format!("Pricing:   {PRICING_URL}\n"));
                }
            } else {
                out.push_str("Billing:   ok\n");
            }
        }
        Ok(resp) => {
            out.push_str(&format!("Billing:   HTTP {}\n", resp.status));
        }
        Err(err) => {
            out.push_str(&format!("Billing:   error ({err})\n"));
        }
    }

    match devices_res {
        Ok(resp) if (200..300).contains(&resp.status) => {
            if let Ok(val) = serde_json::from_slice::<Value>(&resp.body) {
                let list = val
                    .as_array()
                    .or_else(|| val.get("devices").and_then(Value::as_array));
                if let Some(devices) = list {
                    out.push_str(&format!("Devices:   {}\n", devices.len()));
                    for dev in devices {
                        let id = dev.get("id").and_then(Value::as_str).unwrap_or("-");
                        let name = dev
                            .get("name")
                            .or_else(|| dev.get("deviceName"))
                            .and_then(Value::as_str)
                            .unwrap_or("-");
                        let kind = dev.get("kind").and_then(Value::as_str).unwrap_or("-");
                        out.push_str(&format!("  - {name} ({kind}, id: {id})\n"));
                    }
                } else {
                    out.push_str("Devices:   ok\n");
                }
            } else {
                out.push_str("Devices:   ok\n");
            }
        }
        Ok(resp) => {
            out.push_str(&format!("Devices:   HTTP {}\n", resp.status));
        }
        Err(err) => {
            out.push_str(&format!("Devices:   error ({err})\n"));
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn temp_home(label: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapor-cloud-test-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_install_identity(home: &Path, id: &str) {
        let path = vapor_providers::host_identity::host_id_path(home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("{id}\n")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn saves_cloud_config_with_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("perms");
        let path = cloud_config_path(&home);
        let cfg = CloudConfig {
            relay_url: "https://vapor.town".to_string(),
            token: "secret-tok".to_string(),
            device_id: "dev-1".to_string(),
            host_id: "mac-1".to_string(),
            email: Some("dev@vapor.town".to_string()),
        };
        save_cloud_config_atomic(&path, &cfg).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(load_cloud_config(&home).unwrap(), cfg);
        assert!(!format!("{cfg:?}").contains("secret-tok"));
        let _ = fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn rejected_remote_logout_keeps_credential_for_safe_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let home = temp_home("logout-retry");
        let cfg = CloudConfig {
            relay_url: format!("http://{addr}"),
            token: "test-token".to_string(),
            device_id: "dev-1".to_string(),
            host_id: "host-1".to_string(),
            email: None,
        };
        save_cloud_config_atomic(&cloud_config_path(&home), &cfg).unwrap();
        assert!(logout_cloud_in_home(&home).await.is_err());
        assert_eq!(load_cloud_config(&home).unwrap(), cfg);
        server.await.unwrap();
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn conditional_unlink_preserves_independent_login_and_is_idempotent() {
        let home = temp_home("conditional-unlink");
        let path = cloud_config_path(&home);
        let mut config = CloudConfig {
            relay_url: DEFAULT_CLOUD_URL.to_string(),
            token: "native-token".to_string(),
            device_id: "dev-native".to_string(),
            host_id: "host-1".to_string(),
            email: None,
        };
        save_cloud_config_atomic(&path, &config).unwrap();
        assert!(!unlink_cloud_in_home(&home, "other-token").unwrap());
        config.token = "independent-cli-token".to_string();
        save_cloud_config_atomic(&path, &config).unwrap();
        assert!(!unlink_cloud_in_home(&home, "native-token").unwrap());
        assert_eq!(load_cloud_config(&home).unwrap(), config);
        assert!(unlink_cloud_in_home(&home, "independent-cli-token").unwrap());
        assert!(!unlink_cloud_in_home(&home, "independent-cli-token").unwrap());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn already_revoked_cloud_device_can_finish_local_logout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = [0u8; 4096];
            let _ = socket.read(&mut raw).await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let home = temp_home("revoked-logout");
        let config = CloudConfig {
            relay_url: format!("http://{addr}"),
            token: "revoked-fixture".to_string(),
            device_id: "revoked-device".to_string(),
            host_id: "host-1".to_string(),
            email: None,
        };
        save_cloud_config_atomic(&cloud_config_path(&home), &config).unwrap();
        assert_eq!(logout_cloud_in_home(&home).await.unwrap(), 0);
        assert!(!cloud_config_path(&home).exists());
        server.await.unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn native_link_verifies_cloud_device_and_local_host_before_saving() {
        for (kind, device_host, install_host, expect_ok) in [
            ("mac", "local-host", "local-host", true),
            ("ios", "local-host", "local-host", false),
            ("mac", "other-host", "local-host", false),
            ("mac", "local-host", "other-install", false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let requests = if kind == "ios" { 1 } else { 2 };
                for _ in 0..requests {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut raw = [0u8; 4096];
                    let count = socket.read(&mut raw).await.unwrap();
                    let request = String::from_utf8_lossy(&raw[..count]);
                    let body = if request.starts_with("GET /api/device/current ") {
                        assert!(request.contains("Authorization: Bearer cloud-link-token"));
                        serde_json::json!({"device":{"id":"dev-native","kind":kind,"hostId":device_host},"user":{"email":"owner@example.com"}})
                    } else {
                        assert!(request.starts_with("GET /v1/hosts "));
                        assert!(request.contains("Authorization: Bearer local-test-token"));
                        serde_json::json!([{"host_id":"local-host","name":"Test Host","online":true,"last_seen_secs":1,"project_count":0,"active_tasks":0}])
                    }.to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let home = temp_home("native-link");
            seed_install_identity(&home, install_host);
            let url = format!("http://{addr}");
            let client = VaporClient::new(&url, None)
                .unwrap()
                .with_bearer_token(Some("local-test-token".to_string()));
            let input = serde_json::to_vec(
                &serde_json::json!({"token":"cloud-link-token","cloud_url":url}),
            )
            .unwrap();
            let linked = link_cloud_with_options(&input, &home, &client).await;
            assert_eq!(linked.is_ok(), expect_ok);
            if expect_ok {
                let config = load_cloud_config(&home).unwrap();
                assert_eq!(config.device_id, "dev-native");
                assert_eq!(config.host_id, "local-host");
                assert_eq!(config.email.as_deref(), Some("owner@example.com"));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(
                        fs::metadata(cloud_config_path(&home))
                            .unwrap()
                            .permissions()
                            .mode()
                            & 0o777,
                        0o600
                    );
                }
            } else {
                assert!(!cloud_config_path(&home).exists());
            }
            server.await.unwrap();
            let _ = fs::remove_dir_all(home);
        }
    }

    #[tokio::test]
    async fn native_link_rejects_oversized_or_malformed_input_without_io() {
        let home = temp_home("link-input");
        let client = VaporClient::new("http://127.0.0.1:1", None).unwrap();
        for input in [
            vec![b' '; MAX_LINK_INPUT_BYTES + 1],
            b"not json".to_vec(),
            br#"{"token":"contains\nnewline"}"#.to_vec(),
        ] {
            let result = link_cloud_with_options(&input, &home, &client).await;
            assert!(result.is_err());
            assert!(!cloud_config_path(&home).exists());
        }
        let _ = fs::remove_dir_all(home);
    }

    #[tokio::test]
    async fn offline_daemon_login_and_relogin_keep_the_persisted_install_identity() {
        let home = temp_home("offline-login-identity");
        let identity_path = home.join(".config/vapor/host-id");
        fs::create_dir_all(identity_path.parent().unwrap()).unwrap();
        fs::write(&identity_path, "host-existing-install\n").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut observed_hosts = Vec::new();
            let mut pending_host = String::new();
            for _ in 0..5 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let header_end = loop {
                    let mut chunk = [0u8; 1024];
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&chunk[..count]);
                    if let Some(offset) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        break offset + 4;
                    }
                    assert!(request.len() < 16 * 1024);
                };
                let header = String::from_utf8(request[..header_end].to_vec()).unwrap();
                let body_len: usize = header
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
                    .map(|(_, value)| value.trim().parse().unwrap())
                    .unwrap_or(0);
                while request.len() < header_end + body_len {
                    let mut chunk = [0u8; 1024];
                    let count = socket.read(&mut chunk).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&chunk[..count]);
                }
                let response_body = if header.starts_with("POST /api/device/start ") {
                    let body: Value = serde_json::from_slice(&request[header_end..header_end + body_len]).unwrap();
                    pending_host = body["hostId"].as_str().unwrap().to_string();
                    observed_hosts.push(pending_host.clone());
                    serde_json::json!({"deviceCode":"fixture-code","userCode":"TEST-CODE","verificationUrl":format!("http://{addr}/device"),"intervalSecs":1})
                } else if header.starts_with("POST /api/device/poll ") {
                    serde_json::json!({"status":"approved","token":"fixture-device-token","device":{"id":"fixture-device","hostId":pending_host},"user":{"email":"owner@example.com"},"subscription":{"active":true}})
                } else {
                    assert!(header.starts_with("DELETE /api/devices/fixture-device "));
                    serde_json::json!({"revoked":true})
                }.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            observed_hosts
        });
        let origin = format!("http://{addr}");
        let (first, _) = login_cloud_with_options(&origin, "Same Laptop Name", &home, false)
            .await
            .unwrap();
        logout_cloud_in_home(&home).await.unwrap();
        assert!(!cloud_config_path(&home).exists());
        let (second, _) = login_cloud_with_options(&origin, "Renamed Laptop", &home, false)
            .await
            .unwrap();
        let observed = server.await.unwrap();
        assert_eq!(observed, ["host-existing-install", "host-existing-install"]);
        assert_eq!(first.host_id, "host-existing-install");
        assert_eq!(second.host_id, first.host_id);
        assert_eq!(
            fs::read_to_string(identity_path).unwrap(),
            "host-existing-install\n"
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn online_daemon_identity_must_match_the_persisted_installation() {
        let home = temp_home("online-host-mismatch");
        seed_install_identity(&home, "host-installation");
        let result = login_cloud_with_host(
            "http://127.0.0.1:1",
            "Laptop",
            &home,
            false,
            Some("different-daemon".to_string()),
        )
        .await;
        assert!(result.unwrap_err().contains("local daemon identity"));
        assert!(!cloud_config_path(&home).exists());
        assert_eq!(
            load_or_create_host_id(&home).unwrap().0,
            "host-installation"
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn login_rejects_cloud_approval_for_a_different_installation() {
        let home = temp_home("cloud-host-mismatch");
        seed_install_identity(&home, "host-installation");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let bodies = [
                serde_json::json!({"deviceCode":"fixture-code","userCode":"TEST-CODE","verificationUrl":format!("http://{addr}/device")}),
                serde_json::json!({"status":"approved","token":"fixture-token","device":{"id":"fixture-device","hostId":"different-installation"}}),
            ];
            for body in bodies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut raw = [0u8; 4096];
                let _ = socket.read(&mut raw).await.unwrap();
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let result =
            login_cloud_with_options(&format!("http://{addr}"), "Laptop", &home, false).await;
        assert!(result.unwrap_err().contains("approved device identity"));
        assert!(!cloud_config_path(&home).exists());
        assert_eq!(
            load_or_create_host_id(&home).unwrap().0,
            "host-installation"
        );
        server.await.unwrap();
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn login_status_and_logout_flow_against_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let poll_count = Arc::new(AtomicUsize::new(0));
        let revoked_count = Arc::new(AtomicUsize::new(0));

        let poll_counter = Arc::clone(&poll_count);
        let revoke_counter = Arc::clone(&revoked_count);
        let server = tokio::spawn(async move {
            for _ in 0..7 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("POST /api/device/start ") {
                    (
                        "200 OK",
                        format!(
                            r#"{{"deviceCode":"dc-1","userCode":"ABCD-1234","verificationUrl":"http://{addr}/device","interval":1,"expiresIn":60}}"#
                        ),
                    )
                } else if first_line.starts_with("POST /api/device/poll ") {
                    let count = poll_counter.fetch_add(1, Ordering::SeqCst);
                    if count == 0 {
                        ("200 OK", r#"{"status":"pending"}"#.to_string())
                    } else if count == 1 {
                        ("200 OK", r#"{"error":"slow_down"}"#.to_string())
                    } else {
                        (
                            "200 OK",
                            r#"{"status":"approved","token":"cloud-tok-99","device":{"id":"dev-42","hostId":"mac-test"},"user":{"email":"alice@vapor.town"},"subscription":{"active":true,"plan":"pro","status":"active"}}"#.to_string(),
                        )
                    }
                } else if first_line.starts_with("GET /api/billing/status ") {
                    assert!(req.contains("Authorization: Bearer cloud-tok-99"));
                    ("200 OK", r#"{"status":"active","plan":"pro"}"#.to_string())
                } else if first_line.starts_with("GET /api/devices ") {
                    assert!(req.contains("Authorization: Bearer cloud-tok-99"));
                    (
                        "200 OK",
                        r#"{"devices":[{"id":"dev-42","name":"mac-test","kind":"mac"}]}"#
                            .to_string(),
                    )
                } else if first_line.starts_with("DELETE /api/devices/dev-42 ") {
                    assert!(req.contains("Authorization: Bearer cloud-tok-99"));
                    revoke_counter.fetch_add(1, Ordering::SeqCst);
                    ("200 OK", r#"{"revoked":true}"#.to_string())
                } else {
                    ("404 Not Found", r#"{"error":"not found"}"#.to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let home = temp_home("flow");
        seed_install_identity(&home, "mac-test");
        let base_url = format!("http://{addr}");
        let mut waits = Vec::new();
        let (cfg, sub_active) =
            login_cloud_with_wait(&base_url, "mac-test", &home, false, None, |interval| {
                waits.push(interval);
                std::future::ready(())
            })
            .await
            .unwrap();
        assert_eq!(waits, [Duration::from_secs(1), Duration::from_secs(3)]);
        assert_eq!(poll_count.load(Ordering::SeqCst), 3);
        assert_eq!(cfg.token, "cloud-tok-99");
        assert_eq!(cfg.device_id, "dev-42");
        assert_eq!(cfg.email.as_deref(), Some("alice@vapor.town"));
        assert_eq!(sub_active, Some(true));
        assert!(cloud_config_path(&home).is_file());

        let status_out = fetch_cloud_status_in_home(&home).await.unwrap();
        assert!(status_out.contains("alice@vapor.town"));
        assert!(status_out.contains("Billing:   active (pro)"));
        assert!(status_out.contains("mac-test (mac, id: dev-42)"));

        logout_cloud_in_home(&home).await.unwrap();
        assert!(!cloud_config_path(&home).exists());
        assert_eq!(revoked_count.load(Ordering::SeqCst), 1);

        server.abort();
        let _ = fs::remove_dir_all(&home);
    }
}
