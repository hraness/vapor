//! Integration tests for `vapord` HTTP/1.1, WebSocket, persistence, reaper, and reset hook.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use vapor_core::{RexBlockSlot, RexSessionInfo, RexWindowInfo, RoutingPolicy, SplitDirection};
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, AcquireLeaseRequest, AdoptSessionRequest,
    AttachTaskRequest, AttentionKind, BasisPoints, ClaimResetResponse, ClaimResetStatus,
    DismissTaskResponse, DispatchRequest, DispatchResponse, EmitEventRequest, FocusTaskResponse,
    HandoffReceipt, HostId, ImportAccountsResponse, Lease, LeaseToken, ModelTier, PluginInfo,
    PoolEvent, PoolSnapshot, ProjectInfo, ProviderKind, QuotaWindow, RemoveAccountConflict,
    RemoveAccountResponse, SessionActivity, SessionId, SwapEpoch, TaskAttention, TaskOrigin,
    TaskRecord, TaskState, UsageSnapshot,
};
use vapord::http::{
    HealthResponse, ReleaseLeaseRequest, ReleaseLeaseResponse, RenewLeaseRequest,
    RenewLeaseResponse, RoutingStatus, serve_tcp,
};
use vapord::plugins::PluginRegistry;
use vapord::rex_client::{BlockProcess, RexClient, RexSpawnResult, locate_focus_target};
use vapord::state::DaemonState;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(label: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("vapord-test-{label}-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn make_account(id: &str, provider: ProviderKind) -> AccountRecord {
    AccountRecord {
        facets: Default::default(),
        id: AccountId(id.to_string()),
        label: id.to_string(),
        provider,
        host_id: None,
        pinned_host: None,
        config_dir: None,
        readiness: AccountReadiness::Ready,
        usage: None,
        active_sessions: 0,
        active_frontier_sessions: 0,
        supports_images: true,
    }
}

async fn spawn_test_server(state: DaemonState) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        let _ = serve_tcp(listener, state).await;
    });
    (addr, handle)
}

/// Minimal raw HTTP/1.1 client over `TcpStream` (no `reqwest` dependency needed).
async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connect to vapord");
    let req = match body {
        Some(payload) => format!(
            "{method} {path} HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {payload}",
            payload.len()
        ),
        None => format!(
            "{method} {path} HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Connection: close\r\n\r\n"
        ),
    };
    stream.write_all(req.as_bytes()).await.expect("write req");
    stream.flush().await.expect("flush req");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read resp");
    let text = String::from_utf8(raw).expect("utf8 http response");
    let (head, body_part) = text
        .split_once("\r\n\r\n")
        .expect("valid HTTP header/body separator");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code token")
        .parse()
        .expect("numeric status code");
    (status, body_part.to_string())
}

/// Reads one unmasked server-to-client WebSocket text frame from a raw stream.
async fn read_ws_text_frame(stream: &mut TcpStream) -> String {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).await.expect("read ws header");
    let opcode = hdr[0] & 0x0f;
    assert_eq!(opcode, 0x1, "expected text frame opcode 1, got {opcode}");
    assert_eq!(hdr[1] & 0x80, 0, "server frames must not be masked");

    let len_byte = hdr[1] & 0x7f;
    let payload_len: usize = match len_byte {
        0..=125 => usize::from(len_byte),
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.expect("read 16-bit len");
            usize::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.expect("read 64-bit len");
            usize::try_from(u64::from_be_bytes(ext)).expect("payload len fits usize")
        }
        _ => unreachable!(),
    };

    let mut payload = vec![0u8; payload_len];
    stream
        .read_exact(&mut payload)
        .await
        .expect("read ws payload");
    String::from_utf8(payload).expect("valid utf8 ws payload")
}

#[tokio::test]
async fn full_http_api_lifecycle() {
    let state = DaemonState::new(RoutingPolicy::default(), None, None);
    let (addr, handle) = spawn_test_server(state).await;

    // 1. Health check
    let (status, body) = http_request(addr, "GET", "/v1/health", None).await;
    assert_eq!(status, 200);
    let health: HealthResponse = serde_json::from_str(&body).expect("parse health");
    assert_eq!(health.status, "ok");
    assert_eq!(health.version, env!("CARGO_PKG_VERSION"));

    // 2. Upsert accounts
    let acc1 = make_account("claude-a", ProviderKind::Claude);
    let acc2 = make_account("codex-a", ProviderKind::Codex);
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/accounts",
        Some(&serde_json::to_string(&acc1).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let stored1: AccountRecord = serde_json::from_str(&body).expect("parse stored account");
    assert_eq!(stored1.id, AccountId("claude-a".into()));

    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/accounts",
        Some(&serde_json::to_string(&acc2).unwrap()),
    )
    .await;
    assert_eq!(status, 200);

    // 3. Snapshot lists both accounts and 0 leases
    let (status, body) = http_request(addr, "GET", "/v1/snapshot", None).await;
    assert_eq!(status, 200);
    let snap: PoolSnapshot = serde_json::from_str(&body).expect("parse snapshot");
    assert_eq!(snap.accounts.len(), 2);
    assert!(snap.leases.is_empty());

    // 4. Acquire lease
    let req = AcquireLeaseRequest {
        session_id: SessionId("sess-1".into()),
        host_id: HostId("rex-home".into()),
        provider: ProviderKind::Claude,
        tier: ModelTier::Frontier,
        exclude_accounts: vec![],
        allow_model_fallback: true,
        allow_cross_provider: true,
        has_queued_images: false,
        ttl_secs: 60,
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/leases/acquire",
        Some(&serde_json::to_string(&req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let lease: Option<Lease> = serde_json::from_str(&body).expect("parse lease");
    let lease = lease.expect("expected acquired lease");
    assert_eq!(lease.account_id, AccountId("claude-a".into()));
    assert_eq!(lease.token, LeaseToken(1));

    // 5. Renew lease (valid & invalid token)
    let renew_req = RenewLeaseRequest {
        token: lease.token,
        ttl_secs: 120,
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/leases/renew",
        Some(&serde_json::to_string(&renew_req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let renew_resp: RenewLeaseResponse = serde_json::from_str(&body).expect("parse renew");
    assert!(renew_resp.renewed);

    let bad_renew = RenewLeaseRequest {
        token: LeaseToken(999),
        ttl_secs: 60,
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/leases/renew",
        Some(&serde_json::to_string(&bad_renew).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let bad_resp: RenewLeaseResponse = serde_json::from_str(&body).expect("parse bad renew");
    assert!(!bad_resp.renewed);

    // 6. Commit handoff receipt
    let receipt = HandoffReceipt {
        session_id: SessionId("sess-1".into()),
        swap_epoch: SwapEpoch(1),
        from_account: AccountId("claude-a".into()),
        to_account: AccountId("codex-a".into()),
        to_provider: ProviderKind::Codex,
        committed_at_secs: DaemonState::now_secs(),
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/handoffs",
        Some(&serde_json::to_string(&receipt).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let returned: HandoffReceipt = serde_json::from_str(&body).expect("parse handoff");
    assert_eq!(returned, receipt);

    // 7. Release lease (first succeeds, second returns false)
    let release_req = ReleaseLeaseRequest { token: lease.token };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/leases/release",
        Some(&serde_json::to_string(&release_req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let rel_resp: ReleaseLeaseResponse = serde_json::from_str(&body).expect("parse release");
    assert!(rel_resp.released);

    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/leases/release",
        Some(&serde_json::to_string(&release_req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let rel_resp2: ReleaseLeaseResponse = serde_json::from_str(&body).expect("parse release 2");
    assert!(!rel_resp2.released);

    // Snapshot now shows 0 active leases and 0 active_sessions on claude-a.
    let (status, body) = http_request(addr, "GET", "/v1/snapshot", None).await;
    assert_eq!(status, 200);
    let snap: PoolSnapshot = serde_json::from_str(&body).expect("parse final snapshot");
    assert!(snap.leases.is_empty());
    let claude = snap
        .accounts
        .iter()
        .find(|a| a.id == AccountId("claude-a".into()))
        .unwrap();
    assert_eq!(claude.active_sessions, 0);

    handle.abort();
}

#[tokio::test]
async fn state_persistence_round_trip() {
    let dir = unique_temp_dir("persist");
    let state_path = dir.join("pool.json");

    {
        let state =
            DaemonState::load_or_new(RoutingPolicy::default(), Some(state_path.clone()), None)
                .expect("init empty state");
        let (addr, handle) = spawn_test_server(state).await;

        let acc = make_account("claude-persist", ProviderKind::Claude);
        let (status, _) = http_request(
            addr,
            "POST",
            "/v1/accounts",
            Some(&serde_json::to_string(&acc).unwrap()),
        )
        .await;
        assert_eq!(status, 200);

        handle.abort();
    }

    // Verify pool.json exists and no leftover temp files remain.
    assert!(state_path.exists());
    let entries: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(entries.iter().any(|file| file == "vapor.db"));
    assert!(
        entries.iter().all(|file| matches!(
            file.as_str(),
            "pool.json" | "vapor.db" | "vapor.db-shm" | "vapor.db-wal"
        )),
        "unexpected state files: {entries:?}"
    );

    // Reload a fresh DaemonState from pool.json and verify account is restored.
    let reloaded =
        DaemonState::load_or_new(RoutingPolicy::default(), Some(state_path.clone()), None)
            .expect("reload state");
    let snap = reloaded.snapshot().await;
    assert_eq!(snap.accounts.len(), 1);
    assert_eq!(snap.accounts[0].id, AccountId("claude-persist".into()));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn websocket_pushes_initial_snapshot_and_live_events() {
    let state = DaemonState::new(RoutingPolicy::default(), None, None);
    let (addr, handle) = spawn_test_server(state).await;

    // Upgrade a raw TcpStream to WebSocket at /v1/events.
    let mut ws = TcpStream::connect(addr).await.expect("connect ws");
    let upgrade_req = format!(
        "GET /v1/events HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    ws.write_all(upgrade_req.as_bytes())
        .await
        .expect("write ws upgrade");

    // Read HTTP 101 response headers byte-by-byte until \r\n\r\n so we don't over-read WS frames.
    let mut header_buf = Vec::new();
    let mut byte = [0u8; 1];
    while !header_buf.ends_with(b"\r\n\r\n") {
        ws.read_exact(&mut byte).await.expect("read ws header byte");
        header_buf.push(byte[0]);
    }
    let header_str = String::from_utf8(header_buf).expect("utf8 ws upgrade response");
    assert!(
        header_str.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols, got: {header_str}"
    );

    // 1. Initial event must be PoolEvent::Snapshot.
    let first = tokio::time::timeout(Duration::from_secs(2), read_ws_text_frame(&mut ws))
        .await
        .expect("initial snapshot frame");
    let ev1: PoolEvent = serde_json::from_str(&first).expect("parse initial event");
    assert!(matches!(ev1, PoolEvent::Snapshot(s) if s.accounts.is_empty()));

    // 2. Upsert an account over HTTP -> WS receives PoolEvent::AccountUpdated.
    let acc = make_account("ws-acc", ProviderKind::Claude);
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/accounts",
        Some(&serde_json::to_string(&acc).unwrap()),
    )
    .await;
    assert_eq!(status, 200);

    let second = tokio::time::timeout(Duration::from_secs(2), read_ws_text_frame(&mut ws))
        .await
        .expect("account updated frame");
    let ev2: PoolEvent = serde_json::from_str(&second).expect("parse account updated");
    assert!(matches!(ev2, PoolEvent::AccountUpdated(a) if a.id == AccountId("ws-acc".into())));

    // 3. Acquire a lease -> WS receives PoolEvent::LeaseAcquired.
    let req = AcquireLeaseRequest {
        session_id: SessionId("ws-sess".into()),
        host_id: HostId("rex-1".into()),
        provider: ProviderKind::Claude,
        tier: ModelTier::Frontier,
        exclude_accounts: vec![],
        allow_model_fallback: true,
        allow_cross_provider: true,
        has_queued_images: false,
        ttl_secs: 30,
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/leases/acquire",
        Some(&serde_json::to_string(&req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);

    let third = tokio::time::timeout(Duration::from_secs(2), read_ws_text_frame(&mut ws))
        .await
        .expect("lease acquired frame");
    let ev3: PoolEvent = serde_json::from_str(&third).expect("parse lease acquired");
    assert!(
        matches!(ev3, PoolEvent::LeaseAcquired(l) if l.session_id == SessionId("ws-sess".into()))
    );

    handle.abort();
}

#[tokio::test]
async fn reaper_expires_stale_leases_and_reset_hook_runs() {
    let dir = unique_temp_dir("reaper-hook");
    let hook_out = dir.join("hook.out");
    let hook_cmd = format!(
        "printf '%s|%s|%s' \"$VAPOR_ACCOUNT_ID\" \"$VAPOR_PROVIDER\" \"$VAPOR_CLAIM_URL\" > \"{}\"",
        hook_out.display()
    );

    let state = DaemonState::new(RoutingPolicy::default(), None, Some(hook_cmd));
    let mut rx = state.subscribe();
    let reaper = state.spawn_reaper(Duration::from_millis(50));

    // Upsert an account with earned_reset_available = true.
    let mut acc = make_account("claude-reset", ProviderKind::Claude);
    acc.usage = Some(UsageSnapshot {
        observed_at_secs: DaemonState::now_secs(),
        five_hour: None,
        weekly: None,
        groups: vec![],
        earned_reset_available: true,
    });
    state.upsert_account(acc).await.expect("upsert");

    // Expect AccountUpdated followed by ResetEligible.
    let ev1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ev1, PoolEvent::AccountUpdated(_)));
    let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ev2,
        PoolEvent::ResetEligible {
            ref account_id,
            provider: ProviderKind::Claude,
            ..
        } if account_id == &AccountId("claude-reset".into())
    ));

    // Wait briefly for the async reset hook process to write its output file.
    let mut hook_content = None;
    for _ in 0..40 {
        if let Ok(content) = std::fs::read_to_string(&hook_out)
            && !content.is_empty()
        {
            hook_content = Some(content);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(hook_content.as_deref(), Some("claude-reset|claude|"));

    // Acquire a lease with ttl_secs = 0 so it is immediately stale and reaped by the background reaper.
    let req = AcquireLeaseRequest {
        session_id: SessionId("ephemeral-sess".into()),
        host_id: HostId("rex-1".into()),
        provider: ProviderKind::Claude,
        tier: ModelTier::Standard,
        exclude_accounts: vec![],
        allow_model_fallback: true,
        allow_cross_provider: true,
        has_queued_images: false,
        ttl_secs: 0,
    };
    let lease = state
        .acquire_lease(req)
        .await
        .expect("acquire")
        .expect("lease");

    let ev3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ev3, PoolEvent::LeaseAcquired(l) if l.token == lease.token));

    let ev4 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ev4,
        PoolEvent::LeaseReleased { token, ref session_id }
            if token == lease.token && session_id == &SessionId("ephemeral-sess".into())
    ));

    let snap = state.snapshot().await;
    assert!(snap.leases.is_empty());

    reaper.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_serves_health_endpoint() {
    use tokio::net::{UnixListener, UnixStream};
    use vapord::http::serve_unix;

    let dir = unique_temp_dir("uds");
    let sock_path = dir.join("vapord.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind uds");

    let state = DaemonState::new(RoutingPolicy::default(), None, None);
    let handle = tokio::spawn(async move {
        let _ = serve_unix(listener, state).await;
    });

    let mut stream = UnixStream::connect(&sock_path).await.expect("connect uds");
    stream
        .write_all(b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write uds req");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read uds resp");
    let resp = String::from_utf8(buf).expect("utf8 uds resp");
    assert!(resp.starts_with("HTTP/1.1 200"));
    let (_, body) = resp.split_once("\r\n\r\n").unwrap();
    let health: HealthResponse = serde_json::from_str(body).expect("parse uds health");
    assert_eq!(health.status, "ok");

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn plugins_list_and_test_endpoints() {
    use std::os::unix::fs::PermissionsExt;

    let dir = unique_temp_dir("plugins-api");
    let plugin_dir = dir.join("echo-plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let script = plugin_dir.join("run.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat >/dev/null\nprintf 'hello-from-plugin\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let manifest = format!(
        "name = \"echo-plugin\"\nmode = \"hook\"\nevents = [\"session_ended\"]\ncommand = [\"{}\"]\n",
        script.display()
    );
    std::fs::write(plugin_dir.join("plugin.toml"), manifest).unwrap();

    let registry = PluginRegistry::load_from_dir(&dir);
    let state = DaemonState::new(RoutingPolicy::default(), None, None).with_plugins(registry);
    let (addr, handle) = spawn_test_server(state).await;

    // 1. GET /v1/plugins lists our discovered plugin.
    let (status, body) = http_request(addr, "GET", "/v1/plugins", None).await;
    assert_eq!(status, 200);
    let plugins: Vec<PluginInfo> = serde_json::from_str(&body).expect("parse plugins list");
    assert_eq!(plugins[0].name, "builtin:session-namer");
    assert!(plugins[0].builtin && plugins[0].enabled);
    let plugins: Vec<PluginInfo> = plugins.into_iter().filter(|p| !p.builtin).collect();
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0].name, "echo-plugin");
    assert_eq!(plugins[0].events, vec!["session_ended".to_string()]);
    assert!(plugins[0].enabled);
    assert_eq!(plugins[0].last_run_secs, None, "it has not run yet");

    // 2. POST /v1/plugins/echo-plugin/test executes the hook and returns its output.
    let (status, body) = http_request(addr, "POST", "/v1/plugins/echo-plugin/test", None).await;
    assert_eq!(status, 200);
    let resp: serde_json::Value = serde_json::from_str(&body).expect("parse plugin test resp");
    let output = resp["output"].as_str().expect("output string");
    assert!(
        output.contains("hello-from-plugin"),
        "unexpected test output: {output}"
    );

    // 3. Unknown plugin returns 404.
    let (status, _) = http_request(addr, "POST", "/v1/plugins/missing-plugin/test", None).await;
    assert_eq!(status, 404);

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn emit_event_broadcasts_over_ws_and_triggers_observer_plugin() {
    use std::os::unix::fs::PermissionsExt;

    let dir = unique_temp_dir("emit-event");
    let plugin_dir = dir.join("session-observer");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let observed_file = dir.join("observed.json");
    let script = plugin_dir.join("observe.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ncat > \"{}\"\n", observed_file.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let manifest = format!(
        "name = \"session-observer\"\nmode = \"hook\"\nevents = [\"session_ended\"]\ncommand = [\"{}\"]\n",
        script.display()
    );
    std::fs::write(plugin_dir.join("plugin.toml"), manifest).unwrap();

    let registry = PluginRegistry::load_from_dir(&dir);
    let state = DaemonState::new(RoutingPolicy::default(), None, None).with_plugins(registry);
    let (addr, handle) = spawn_test_server(state).await;

    // Connect WebSocket listener to /v1/events.
    let mut ws = TcpStream::connect(addr).await.expect("connect ws");
    let upgrade_req = format!(
        "GET /v1/events HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    ws.write_all(upgrade_req.as_bytes())
        .await
        .expect("write ws upgrade");

    let mut header_buf = Vec::new();
    let mut byte = [0u8; 1];
    while !header_buf.ends_with(b"\r\n\r\n") {
        ws.read_exact(&mut byte).await.expect("read ws header byte");
        header_buf.push(byte[0]);
    }
    let header_str = String::from_utf8(header_buf).expect("utf8 ws upgrade");
    assert!(header_str.starts_with("HTTP/1.1 101"));

    // Drain initial Snapshot frame.
    let first = tokio::time::timeout(Duration::from_secs(2), read_ws_text_frame(&mut ws))
        .await
        .expect("initial snapshot frame");
    let ev1: PoolEvent = serde_json::from_str(&first).expect("parse snapshot");
    assert!(matches!(ev1, PoolEvent::Snapshot(_)));

    // Emit SessionEnded via POST /v1/events/emit.
    let emit_req = EmitEventRequest {
        event: PoolEvent::SessionEnded {
            session_id: SessionId("sess-42".into()),
            account_id: AccountId("claude:work".into()),
            provider: ProviderKind::Claude,
            cwd: "/tmp/demo".to_string(),
            exit_code: 0,
            transcript_path: Some("/tmp/demo/transcript.jsonl".to_string()),
            duration_secs: 120,
        },
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/events/emit",
        Some(&serde_json::to_string(&emit_req).unwrap()),
    )
    .await;
    assert_eq!(status, 204);

    // 1. WebSocket receives the emitted SessionEnded event.
    let second = tokio::time::timeout(Duration::from_secs(2), read_ws_text_frame(&mut ws))
        .await
        .expect("session_ended frame");
    let ev2: PoolEvent = serde_json::from_str(&second).expect("parse session_ended");
    assert_eq!(ev2, emit_req.event);

    // 2. Observer plugin receives the same event JSON on stdin.
    let mut plugin_payload = None;
    for _ in 0..40 {
        if let Ok(content) = std::fs::read_to_string(&observed_file)
            && !content.is_empty()
        {
            plugin_payload = Some(content);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let raw = plugin_payload.expect("observer plugin wrote stdin payload");
    let observed: PoolEvent = serde_json::from_str(&raw).expect("parse plugin stdin payload");
    assert_eq!(observed, emit_req.event);

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn claim_reset_dispatches_to_claude_capability_plugin() {
    use std::os::unix::fs::PermissionsExt;

    let dir = unique_temp_dir("claim-reset-plugin");
    let plugin_dir = dir.join("claude-reset");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let script = plugin_dir.join("claim.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
cat >/dev/null
printf '{"status":"submitted","reason":"clicked claim","claim_url":"https://claude.ai/settings/usage"}\n'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let manifest = format!(
        "name = \"claude-reset\"\nmode = \"hook\"\ncapabilities = [\"claim_reset:claude\"]\ncommand = [\"{}\"]\n",
        script.display()
    );
    std::fs::write(plugin_dir.join("plugin.toml"), manifest).unwrap();

    let registry = PluginRegistry::load_from_dir(&dir);
    let state = DaemonState::new(RoutingPolicy::default(), None, None).with_plugins(registry);
    let (addr, handle) = spawn_test_server(state).await;

    let acc = make_account("claude-work", ProviderKind::Claude);
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/accounts",
        Some(&serde_json::to_string(&acc).unwrap()),
    )
    .await;
    assert_eq!(status, 200);

    let (status, body) =
        http_request(addr, "POST", "/v1/accounts/claude-work/claim-reset", None).await;
    assert_eq!(status, 200);
    let resp: ClaimResetResponse = serde_json::from_str(&body).expect("parse claim reset resp");
    assert_eq!(resp.account_id, AccountId("claude-work".into()));
    assert_eq!(resp.provider, ProviderKind::Claude);
    assert_eq!(resp.status, ClaimResetStatus::Submitted);
    assert_eq!(resp.source, "plugin:claude-reset");
    assert_eq!(
        resp.claim_url.as_deref(),
        Some("https://claude.ai/settings/usage")
    );

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn import_accounts_is_insert_only_and_preserves_existing_state() {
    let home = unique_temp_dir("import-home");
    let state_path = home.join("state/pool.json");

    let claude_dir = home.join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(
        home.join(".claude.json"),
        r#"{"oauthAccount":{"emailAddress":"dev@example.com"}}"#,
    )
    .unwrap();

    let codex_dir = home.join(".codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(
        codex_dir.join("auth.json"),
        r#"{"email":"codex@example.com"}"#,
    )
    .unwrap();

    let state = DaemonState::new(RoutingPolicy::default(), Some(state_path.clone()), None)
        .with_home_dir(home.clone());
    let mut rx = state.subscribe();

    // Pre-enroll an account with a custom ID and Held readiness pointing to the same claude_dir.
    let mut existing = make_account("claude:custom", ProviderKind::Claude);
    existing.label = "My Custom Claude".to_string();
    existing.config_dir = Some(claude_dir.to_string_lossy().into_owned());
    existing.readiness = AccountReadiness::Held {
        reason: "keep-held".to_string(),
    };
    existing.usage = Some(UsageSnapshot {
        observed_at_secs: 1_700_000_000,
        five_hour: Some(QuotaWindow {
            used: BasisPoints(4_200),
            resets_at_secs: Some(1_700_010_000),
            window_secs: 18_000,
        }),
        weekly: None,
        groups: vec![],
        earned_reset_available: false,
    });
    state.upsert_account(existing.clone()).await.unwrap();
    let _ = rx.recv().await; // drain pre-enroll AccountUpdated

    let (addr, handle) = spawn_test_server(state.clone()).await;

    // First import: skips claude (same config_dir), imports codex.
    let (status, body) = http_request(addr, "POST", "/v1/accounts/import", None).await;
    assert_eq!(status, 200);
    let resp: ImportAccountsResponse = serde_json::from_str(&body).expect("parse import resp");
    assert_eq!(resp.imported.len(), 1);
    assert_eq!(resp.imported[0].provider, ProviderKind::Codex);
    assert_eq!(resp.skipped.len(), 1);

    // Broadcasts AccountUpdated for the newly imported account.
    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ev,
        PoolEvent::AccountUpdated(a) if a.provider == ProviderKind::Codex
    ));

    // Existing claude account was NOT clobbered.
    let snap = state.snapshot().await;
    let stored = snap
        .accounts
        .iter()
        .find(|a| a.id == AccountId("claude:custom".into()))
        .expect("custom account still present");
    assert_eq!(stored.label, "My Custom Claude");
    assert_eq!(stored.readiness, existing.readiness);
    assert_eq!(stored.usage, existing.usage);

    // Second import: skips everything.
    let (status, body) = http_request(addr, "POST", "/v1/accounts/import", None).await;
    assert_eq!(status, 200);
    let resp2: ImportAccountsResponse = serde_json::from_str(&body).expect("parse import resp 2");
    assert!(resp2.imported.is_empty());
    assert_eq!(resp2.skipped.len(), 2);

    handle.abort();
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn hold_unhold_and_delete_account_endpoints() {
    let dir = unique_temp_dir("hold-delete");
    let state_path = dir.join("pool.json");
    let profile_dir = dir.join("profile-claude-a");
    std::fs::create_dir_all(&profile_dir).unwrap();
    std::fs::write(profile_dir.join("sentinel.txt"), "do-not-delete").unwrap();

    let state = DaemonState::new(RoutingPolicy::default(), Some(state_path.clone()), None);
    let mut rx = state.subscribe();
    let (addr, handle) = spawn_test_server(state.clone()).await;

    // 404 on unknown account for hold, unhold, and delete.
    let (status, _) = http_request(addr, "POST", "/v1/accounts/missing/hold", None).await;
    assert_eq!(status, 404);
    let (status, _) = http_request(addr, "POST", "/v1/accounts/missing/unhold", None).await;
    assert_eq!(status, 404);
    let (status, _) = http_request(addr, "DELETE", "/v1/accounts/missing", None).await;
    assert_eq!(status, 404);

    // Enroll an account with usage and config_dir.
    let mut acc = make_account("claude:a", ProviderKind::Claude);
    acc.config_dir = Some(profile_dir.to_string_lossy().into_owned());
    acc.usage = Some(UsageSnapshot {
        observed_at_secs: 1_700_000_000,
        five_hour: Some(QuotaWindow {
            used: BasisPoints(2_000),
            resets_at_secs: Some(1_700_018_000),
            window_secs: 18_000,
        }),
        weekly: None,
        groups: vec![],
        earned_reset_available: false,
    });
    state.upsert_account(acc.clone()).await.unwrap();
    let _ = rx.recv().await;

    // Hold with omitted body -> default reason "held by operator", preserves usage.
    let (status, body) = http_request(addr, "POST", "/v1/accounts/claude:a/hold", None).await;
    assert_eq!(status, 200);
    let held: AccountRecord = serde_json::from_str(&body).expect("parse held");
    assert_eq!(
        held.readiness,
        AccountReadiness::Held {
            reason: "held by operator".to_string()
        }
    );
    assert_eq!(held.usage, acc.usage);
    let ev = rx.recv().await.unwrap();
    assert!(matches!(
        ev,
        PoolEvent::AccountUpdated(a) if a.readiness == AccountReadiness::Held { reason: "held by operator".into() }
    ));

    // Hold with explicit reason.
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/accounts/claude:a/hold",
        Some(r#"{"reason":"quota audit"}"#),
    )
    .await;
    assert_eq!(status, 200);
    let held2: AccountRecord = serde_json::from_str(&body).expect("parse held2");
    assert_eq!(
        held2.readiness,
        AccountReadiness::Held {
            reason: "quota audit".to_string()
        }
    );
    assert_eq!(held2.usage, acc.usage);
    let _ = rx.recv().await;

    // Unhold -> Ready, preserves usage.
    let (status, body) = http_request(addr, "POST", "/v1/accounts/claude:a/unhold", None).await;
    assert_eq!(status, 200);
    let unheld: AccountRecord = serde_json::from_str(&body).expect("parse unheld");
    assert_eq!(unheld.readiness, AccountReadiness::Ready);
    assert_eq!(unheld.usage, acc.usage);
    let _ = rx.recv().await;

    // Acquire a lease on claude:a so active_sessions == 1.
    let lease_req = AcquireLeaseRequest {
        session_id: SessionId("sess-del".into()),
        host_id: HostId("host-1".into()),
        provider: ProviderKind::Claude,
        tier: ModelTier::Frontier,
        exclude_accounts: vec![],
        allow_model_fallback: true,
        allow_cross_provider: true,
        has_queued_images: false,
        ttl_secs: 60,
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/leases/acquire",
        Some(&serde_json::to_string(&lease_req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let _ = rx.recv().await; // LeaseAcquired

    // DELETE without force -> 409 Conflict with active_sessions == 1.
    let (status, body) = http_request(addr, "DELETE", "/v1/accounts/claude:a", None).await;
    assert_eq!(status, 409);
    let conflict: RemoveAccountConflict = serde_json::from_str(&body).expect("parse conflict");
    assert_eq!(conflict.error, "account has active sessions");
    assert_eq!(conflict.active_sessions, 1);

    // DELETE with ?force=true -> 200 OK, revokes lease, removes account, broadcasts Snapshot.
    let (status, body) =
        http_request(addr, "DELETE", "/v1/accounts/claude:a?force=true", None).await;
    assert_eq!(status, 200);
    let removed: RemoveAccountResponse = serde_json::from_str(&body).expect("parse removed");
    assert!(removed.removed);
    assert_eq!(removed.revoked_leases, 1);

    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ev,
        PoolEvent::Snapshot(s) if s.accounts.is_empty() && s.leases.is_empty()
    ));

    // Profile directory on disk must NEVER be deleted!
    assert!(profile_dir.join("sentinel.txt").is_file());

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Default)]
struct MockRexState {
    sessions: Vec<RexSessionInfo>,
    next_id: usize,
    focus_calls: Vec<(String, Option<String>, Option<String>)>,
    /// Each split as (anchor block, side the new pane took).
    splits: Vec<(String, SplitDirection)>,
    /// Each relabel as (block, label).
    renames: Vec<(String, String)>,
    closed: Vec<String>,
    /// Blocks whose program has ended.
    exited: Vec<String>,
}

fn full_window_slot(block_id: &str) -> RexBlockSlot {
    RexBlockSlot {
        block_id: block_id.to_string(),
        x: 0,
        y: 0,
        w: 1000,
        h: 1000,
        reusable: false,
    }
}

struct MockRexClient {
    inner: Mutex<MockRexState>,
}

impl MockRexClient {
    fn new() -> Self {
        Self {
            inner: Mutex::new(MockRexState::default()),
        }
    }
}

impl RexClient for MockRexClient {
    fn list_sessions(&self) -> Result<Vec<RexSessionInfo>, String> {
        Ok(self.inner.lock().unwrap().sessions.clone())
    }

    fn create_session(
        &self,
        label: &str,
        cwd: &str,
        window_label: &str,
        _pane_label: &str,
        _task_id: &str,
        _provider: ProviderKind,
    ) -> Result<RexSpawnResult, String> {
        let mut st = self.inner.lock().unwrap();
        st.next_id += 1;
        let sess_id = format!("rex-sess-{}", st.next_id);
        let win_id = format!("rex-win-{}", st.next_id);
        let blk_id = format!("rex-blk-{}", st.next_id);
        st.sessions.push(RexSessionInfo {
            id: sess_id.clone(),
            label: label.to_string(),
            cwd: Some(cwd.to_string()),
            windows: vec![RexWindowInfo {
                slots: vec![full_window_slot(&blk_id)],
                id: win_id.clone(),
                label: Some(window_label.to_string()),
                block_ids: vec![blk_id.clone()],
            }],
        });
        Ok(RexSpawnResult {
            session_id: sess_id,
            window_id: Some(win_id),
            block_id: Some(blk_id),
        })
    }

    fn create_window(
        &self,
        session_id: &str,
        _cwd: &str,
        window_label: &str,
        _pane_label: &str,
        _task_id: &str,
        _provider: ProviderKind,
    ) -> Result<RexSpawnResult, String> {
        let mut st = self.inner.lock().unwrap();
        st.next_id += 1;
        let win_id = format!("rex-win-{}", st.next_id);
        let blk_id = format!("rex-blk-{}", st.next_id);
        let sess = st
            .sessions
            .iter_mut()
            .find(|s| s.id == session_id)
            .ok_or_else(|| format!("missing session {session_id}"))?;
        sess.windows.push(RexWindowInfo {
            slots: vec![full_window_slot(&blk_id)],
            id: win_id.clone(),
            label: Some(window_label.to_string()),
            block_ids: vec![blk_id.clone()],
        });
        Ok(RexSpawnResult {
            session_id: session_id.to_string(),
            window_id: Some(win_id),
            block_id: Some(blk_id),
        })
    }

    fn split_block(
        &self,
        session_id: &str,
        window_id: &str,
        anchor_block_id: &str,
        direction: SplitDirection,
        _cwd: &str,
        _pane_label: &str,
        _task_id: &str,
        _provider: ProviderKind,
    ) -> Result<RexSpawnResult, String> {
        let mut st = self.inner.lock().unwrap();
        st.next_id += 1;
        let blk_id = format!("rex-blk-{}", st.next_id);
        st.splits.push((anchor_block_id.to_string(), direction));
        let sess = st
            .sessions
            .iter_mut()
            .find(|s| s.id == session_id)
            .ok_or_else(|| format!("missing session {session_id}"))?;
        let win = sess
            .windows
            .iter_mut()
            .find(|w| w.id == window_id)
            .ok_or_else(|| format!("missing window {window_id}"))?;
        // As Rex does: the anchor keeps the left or top half, and the new block follows it
        // in layout order.
        assert!(win.block_ids.iter().any(|id| id == anchor_block_id));
        let Some(at) = win
            .slots
            .iter()
            .position(|slot| slot.block_id == anchor_block_id)
        else {
            // A window set up without a layout: only the order of blocks is known.
            win.block_ids.push(blk_id.clone());
            return Ok(RexSpawnResult {
                session_id: session_id.to_string(),
                window_id: Some(window_id.to_string()),
                block_id: Some(blk_id),
            });
        };
        let old = win.slots[at].clone();
        let (kept, added) = match direction {
            SplitDirection::Right => (
                RexBlockSlot {
                    w: old.w / 2,
                    ..old.clone()
                },
                RexBlockSlot {
                    block_id: blk_id.clone(),
                    x: old.x + old.w / 2,
                    w: old.w / 2,
                    ..old.clone()
                },
            ),
            SplitDirection::Below => (
                RexBlockSlot {
                    h: old.h / 2,
                    ..old.clone()
                },
                RexBlockSlot {
                    block_id: blk_id.clone(),
                    y: old.y + old.h / 2,
                    h: old.h / 2,
                    ..old.clone()
                },
            ),
        };
        win.slots[at] = kept;
        win.slots.insert(at + 1, added);
        win.block_ids = win.slots.iter().map(|slot| slot.block_id.clone()).collect();
        Ok(RexSpawnResult {
            session_id: session_id.to_string(),
            window_id: Some(window_id.to_string()),
            block_id: Some(blk_id),
        })
    }

    fn focus_block(
        &self,
        rex_session: &str,
        rex_window: Option<&str>,
        rex_block: Option<&str>,
    ) -> Result<FocusTaskResponse, String> {
        self.inner.lock().unwrap().focus_calls.push((
            rex_session.to_string(),
            rex_window.map(ToString::to_string),
            rex_block.map(ToString::to_string),
        ));
        let sessions = self.inner.lock().unwrap().sessions.clone();
        let target = locate_focus_target(&sessions, rex_session, rex_window, rex_block);
        Ok(FocusTaskResponse {
            focused_block: target.block_id.is_some(),
            needs_app_activate: true,
            rex_session: target.session_id.unwrap_or_else(|| rex_session.to_string()),
            rex_window: target
                .window_id
                .or_else(|| rex_window.map(ToString::to_string)),
            rex_block: target
                .block_id
                .or_else(|| rex_block.map(ToString::to_string)),
            rex_session_label: target.session_label,
        })
    }

    fn block_process(
        &self,
        _session_id: &str,
        block_id: &str,
    ) -> Result<Option<BlockProcess>, String> {
        let exited = self
            .inner
            .lock()
            .unwrap()
            .exited
            .iter()
            .any(|b| b == block_id);
        Ok(Some(if exited {
            BlockProcess::Exited
        } else {
            BlockProcess::Running
        }))
    }

    fn rename_block(&self, _session_id: &str, block_id: &str, label: &str) -> Result<(), String> {
        self.inner
            .lock()
            .unwrap()
            .renames
            .push((block_id.to_string(), label.to_string()));
        Ok(())
    }

    fn close_block(&self, _session_id: &str, block_id: &str) -> Result<(), String> {
        let mut st = self.inner.lock().unwrap();
        st.closed.push(block_id.to_string());
        for session in &mut st.sessions {
            for window in &mut session.windows {
                window.slots.retain(|slot| slot.block_id != block_id);
                window.block_ids.retain(|id| id != block_id);
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn dispatch_attach_focus_events_dismiss_and_projects_lifecycle() {
    let dir = unique_temp_dir("dispatch-lifecycle");
    let home = dir.join("home");
    let vapor_repo = home.join("src").join("vapor");
    std::fs::create_dir_all(vapor_repo.join(".git")).unwrap();
    let state_path = dir.join("pool.json");

    let mock_rex = Arc::new(MockRexClient::new());
    let state = DaemonState::load_or_new(RoutingPolicy::default(), Some(state_path.clone()), None)
        .unwrap()
        .with_home_dir(home.clone())
        .with_rex_client(mock_rex.clone());
    let mut rx = state.subscribe();
    let attach_host = state.host_id().clone();
    let (addr, handle) = spawn_test_server(state).await;

    // 1. GET /v1/projects discovers ~/src/vapor before any Rex session is open.
    let (status, body) = http_request(addr, "GET", "/v1/projects", None).await;
    assert_eq!(status, 200);
    let projects: Vec<ProjectInfo> = serde_json::from_str(&body).expect("parse projects");
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].name, "vapor");
    assert!(!projects[0].active_rex_session);

    // 2. First dispatch creates a new Rex session in window "ci".
    let req1 = DispatchRequest {
        host_id: None,
        prompt: "@vapor fix ci lint errors".to_string(),
        project: None,
        cwd: None,
        provider: Some(ProviderKind::Claude),
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/dispatch",
        Some(&serde_json::to_string(&req1).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let resp1: DispatchResponse = serde_json::from_str(&body).expect("parse dispatch 1");
    assert_eq!(resp1.task.project, "vapor");
    assert_eq!(resp1.task.title, "fix-ci-lint");
    assert_eq!(resp1.task.state, TaskState::Launching);
    assert_eq!(resp1.task.rex_session, "rex-sess-1");
    assert_eq!(resp1.task.rex_window.as_deref(), Some("rex-win-1"));
    assert_eq!(resp1.task.rex_block.as_deref(), Some("rex-blk-1"));

    // WebSocket/broadcast receives TaskUpdated.
    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ev, PoolEvent::TaskUpdated(t) if t.id == resp1.task.id));

    // GET /v1/projects now marks vapor as active_rex_session = true.
    let (status, body) = http_request(addr, "GET", "/v1/projects", None).await;
    assert_eq!(status, 200);
    let projects: Vec<ProjectInfo> = serde_json::from_str(&body).expect("parse projects 2");
    assert!(projects[0].active_rex_session);

    // 3. Second dispatch in same bucket ("ci") splits rex-win-1, to the right of the first.
    let req2 = DispatchRequest {
        host_id: None,
        prompt: "@vapor run test suite".to_string(),
        project: None,
        cwd: None,
        provider: Some(ProviderKind::Codex),
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/dispatch",
        Some(&serde_json::to_string(&req2).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let resp2: DispatchResponse = serde_json::from_str(&body).expect("parse dispatch 2");
    assert_eq!(resp2.task.rex_session, "rex-sess-1");
    assert_eq!(resp2.task.rex_window.as_deref(), Some("rex-win-1"));
    assert_eq!(resp2.task.rex_block.as_deref(), Some("rex-blk-2"));
    let _ = rx.recv().await;

    // 4. Third dispatch in "ci" joins the same group (four panes fit), below the first.
    let req3 = DispatchRequest {
        host_id: None,
        prompt: "@vapor check build release".to_string(),
        project: None,
        cwd: None,
        provider: None,
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/dispatch",
        Some(&serde_json::to_string(&req3).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let resp3: DispatchResponse = serde_json::from_str(&body).expect("parse dispatch 3");
    assert_eq!(resp3.task.rex_session, "rex-sess-1");
    assert_eq!(resp3.task.rex_window.as_deref(), Some("rex-win-1"));
    assert_eq!(
        mock_rex.inner.lock().unwrap().splits,
        vec![
            ("rex-blk-1".to_string(), SplitDirection::Right),
            ("rex-blk-1".to_string(), SplitDirection::Below),
        ]
    );
    let _ = rx.recv().await;

    // 5. GET /v1/tasks lists all 3 tasks; GET /v1/tasks/{id} returns task 1.
    let (status, body) = http_request(addr, "GET", "/v1/tasks", None).await;
    assert_eq!(status, 200);
    let tasks: Vec<TaskRecord> = serde_json::from_str(&body).expect("parse tasks");
    assert_eq!(tasks.len(), 3);

    let (status, body) =
        http_request(addr, "GET", &format!("/v1/tasks/{}", resp1.task.id), None).await;
    assert_eq!(status, 200);
    let fetched: TaskRecord = serde_json::from_str(&body).expect("parse task 1");
    assert_eq!(fetched.prompt, "@vapor fix ci lint errors");

    // 6. POST /v1/tasks/{id}/attach transitions task 1 to Working.
    let attach = AttachTaskRequest {
        pid: 9876,
        host_id: Some(attach_host),
        session_id: SessionId("sess-task-1".into()),
        account_id: AccountId("claude:work".into()),
        rex_block: Some("rex-blk-1".into()),
    };
    let (status, body) = http_request(
        addr,
        "POST",
        &format!("/v1/tasks/{}/attach", resp1.task.id),
        Some(&serde_json::to_string(&attach).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let attached: TaskRecord = serde_json::from_str(&body).expect("parse attached");
    assert_eq!(attached.state, TaskState::Working);
    assert_eq!(attached.pid, Some(9876));
    assert_eq!(attached.account_id, Some(AccountId("claude:work".into())));
    let _ = rx.recv().await;

    // 7. LimitHit starts an automatic account switch, so the task keeps working; only a
    //    SessionStatus with a reason makes it wait on the person. SessionEnded(0) -> Exited.
    let limit_ev = EmitEventRequest {
        event: PoolEvent::LimitHit {
            session_id: SessionId("sess-task-1".into()),
            account_id: AccountId("claude:work".into()),
            provider: ProviderKind::Claude,
            reason: "5h limit".into(),
        },
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/events/emit",
        Some(&serde_json::to_string(&limit_ev).unwrap()),
    )
    .await;
    assert_eq!(status, 204);
    let (status, body) =
        http_request(addr, "GET", &format!("/v1/tasks/{}", resp1.task.id), None).await;
    assert_eq!(status, 200);
    let switching: TaskRecord = serde_json::from_str(&body).unwrap();
    assert_eq!(switching.state, TaskState::Working);
    assert_eq!(switching.attention, None);

    let needs_you_ev = EmitEventRequest {
        event: PoolEvent::SessionStatus {
            session_id: SessionId("sess-task-1".into()),
            activity: SessionActivity::NeedsYou,
            attention: Some(TaskAttention {
                kind: AttentionKind::Permission,
                message: "Allow Bash: cargo test".into(),
                since_secs: 1_765_000_000,
            }),
            detail: None,
        },
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/events/emit",
        Some(&serde_json::to_string(&needs_you_ev).unwrap()),
    )
    .await;
    assert_eq!(status, 204);
    let (status, body) =
        http_request(addr, "GET", &format!("/v1/tasks/{}", resp1.task.id), None).await;
    assert_eq!(status, 200);
    let waiting: TaskRecord = serde_json::from_str(&body).unwrap();
    assert_eq!(waiting.state, TaskState::Waiting);
    assert_eq!(
        waiting.attention.as_ref().map(|a| a.kind),
        Some(AttentionKind::Permission)
    );
    assert_eq!(waiting.headline, "Allow Bash: cargo test");

    let ended_ev = EmitEventRequest {
        event: PoolEvent::SessionEnded {
            session_id: SessionId("sess-task-1".into()),
            account_id: AccountId("claude:work".into()),
            provider: ProviderKind::Claude,
            cwd: vapor_repo.to_string_lossy().into_owned(),
            exit_code: 0,
            transcript_path: None,
            duration_secs: 45,
        },
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/events/emit",
        Some(&serde_json::to_string(&ended_ev).unwrap()),
    )
    .await;
    assert_eq!(status, 204);
    let (status, body) =
        http_request(addr, "GET", &format!("/v1/tasks/{}", resp1.task.id), None).await;
    assert_eq!(status, 200);
    let exited: TaskRecord = serde_json::from_str(&body).unwrap();
    assert_eq!(exited.state, TaskState::Exited);

    // 8. POST /v1/tasks/{id}/focus invokes RexClient::focus_block.
    let (status, body) = http_request(
        addr,
        "POST",
        &format!("/v1/tasks/{}/focus", resp1.task.id),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let focus: FocusTaskResponse = serde_json::from_str(&body).expect("parse focus");
    assert!(focus.focused_block);
    assert!(
        focus.needs_app_activate,
        "the app was not switched, so the caller is told to do it"
    );
    assert_eq!(focus.rex_session, "rex-sess-1");
    assert_eq!(focus.rex_session_label.as_deref(), Some("vapor"));
    assert_eq!(focus.rex_window.as_deref(), Some("rex-win-1"));
    assert_eq!(focus.rex_block.as_deref(), Some("rex-blk-1"));

    // 9. DELETE /v1/tasks/{id} dismisses the task and broadcasts TaskRemoved.
    let (status, body) = http_request(
        addr,
        "DELETE",
        &format!("/v1/tasks/{}", resp1.task.id),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let dismissed: DismissTaskResponse = serde_json::from_str(&body).expect("parse dismiss");
    assert!(dismissed.dismissed);

    let (status, _) =
        http_request(addr, "GET", &format!("/v1/tasks/{}", resp1.task.id), None).await;
    assert_eq!(status, 404);

    // 10. Verify SQLite persistence round-trip beside pool.json.
    assert!(dir.join("vapor.db").is_file());
    let reloaded =
        DaemonState::load_or_new(RoutingPolicy::default(), Some(state_path), None).unwrap();
    assert_eq!(reloaded.list_tasks().len(), 2);

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn terminal_sessions_are_adopted_tracked_and_forgotten_when_they_end() {
    let state = DaemonState::new(RoutingPolicy::default(), None, None);
    let mut rx = state.subscribe();
    let (addr, handle) = spawn_test_server(state.clone()).await;

    let here = state.host_id().clone();
    let adopt = |session: &str, pid: u32| AdoptSessionRequest {
        pid,
        host_id: Some(here.clone()),
        session_id: SessionId(session.into()),
        account_id: AccountId("claude:work".into()),
        provider: ProviderKind::Claude,
        cwd: "/work/acme-api".into(),
        rex_session: None,
        rex_block: Some("rex-blk-9".into()),
    };

    // A person runs `vapor claude` themselves: one task appears for the session.
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/sessions/adopt",
        Some(&serde_json::to_string(&adopt("sess-term-1", std::process::id())).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let adopted: TaskRecord = serde_json::from_str(&body).expect("parse adopted");
    assert_eq!(adopted.id, "session-sess-term-1");
    assert_eq!(adopted.title, "acme-api");
    assert_eq!(adopted.origin, TaskOrigin::Terminal);
    assert_eq!(adopted.state, TaskState::Working);
    assert!(matches!(rx.recv().await, Ok(PoolEvent::TaskUpdated(_))));

    // It reports needing the person: subscribers see the task change, never the raw report.
    let needs_you = EmitEventRequest {
        event: PoolEvent::SessionStatus {
            session_id: SessionId("sess-term-1".into()),
            activity: SessionActivity::NeedsYou,
            attention: Some(TaskAttention {
                kind: AttentionKind::Permission,
                message: "trust this folder".into(),
                since_secs: 1_765_000_000,
            }),
            detail: None,
        },
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/events/emit",
        Some(&serde_json::to_string(&needs_you).unwrap()),
    )
    .await;
    assert_eq!(status, 204);
    match rx.recv().await {
        Ok(PoolEvent::TaskUpdated(task)) => {
            assert_eq!(task.state, TaskState::Waiting);
            assert_eq!(
                task.attention.map(|a| a.message),
                Some("trust this folder".to_string())
            );
        }
        other => panic!("expected task_updated, got {other:?}"),
    }

    // The process is alive, so the liveness sweep leaves it alone.
    assert_eq!(state.reap_dead_tasks().await.unwrap(), 0);
    assert_eq!(state.list_tasks().len(), 1);

    // When the session ends its row is gone rather than kept as history.
    let ended = EmitEventRequest {
        event: PoolEvent::SessionEnded {
            session_id: SessionId("sess-term-1".into()),
            account_id: AccountId("claude:work".into()),
            provider: ProviderKind::Claude,
            cwd: "/work/acme-api".into(),
            exit_code: 0,
            transcript_path: None,
            duration_secs: 12,
        },
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/events/emit",
        Some(&serde_json::to_string(&ended).unwrap()),
    )
    .await;
    assert_eq!(status, 204);
    assert!(matches!(
        rx.recv().await,
        Ok(PoolEvent::SessionEnded { .. })
    ));
    match rx.recv().await {
        Ok(PoolEvent::TaskRemoved { task_id }) => assert_eq!(task_id, "session-sess-term-1"),
        other => panic!("expected task_removed, got {other:?}"),
    }
    assert!(state.list_tasks().is_empty());

    // A wrapper that died without reporting an exit is settled by the liveness sweep.
    let mut gone = std::process::Command::new("true").spawn().expect("spawn");
    let dead_pid = gone.id();
    gone.wait().expect("wait");
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/sessions/adopt",
        Some(&serde_json::to_string(&adopt("sess-term-2", dead_pid)).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let _ = rx.recv().await;
    assert_eq!(state.reap_dead_tasks().await.unwrap(), 1);
    assert!(matches!(rx.recv().await, Ok(PoolEvent::TaskRemoved { .. })));
    assert!(state.list_tasks().is_empty());

    // A wrapper on another machine, or one that does not say where it runs, reports a pid
    // that names nothing here. Its session is live however that number looks locally.
    for (session, host) in [
        ("sess-far", Some(HostId("another-machine".into()))),
        ("sess-old", None),
    ] {
        let mut request = adopt(session, dead_pid);
        request.host_id = host;
        let (status, body) = http_request(
            addr,
            "POST",
            "/v1/sessions/adopt",
            Some(&serde_json::to_string(&request).unwrap()),
        )
        .await;
        assert_eq!(status, 200);
        let task: TaskRecord = serde_json::from_str(&body).expect("parse adopted");
        assert_eq!(task.pid, None, "{session}");
    }
    assert_eq!(state.reap_dead_tasks().await.unwrap(), 0);
    assert_eq!(state.list_tasks().len(), 2);

    handle.abort();
}

#[tokio::test]
async fn a_pid_taken_over_by_a_newer_process_is_settled_when_the_daemon_starts() {
    let state = DaemonState::new(RoutingPolicy::default(), None, None);
    let here = state.host_id().clone();
    let session = SessionId("sess-before-reboot".into());
    let request = AdoptSessionRequest {
        // This test process stands in for whatever now holds the wrapper's old number.
        pid: std::process::id(),
        host_id: Some(here),
        session_id: session.clone(),
        account_id: AccountId("claude:work".into()),
        provider: ProviderKind::Claude,
        cwd: "/work/acme-api".into(),
        rex_session: None,
        rex_block: None,
    };
    state.adopt_session(request.clone()).await.unwrap();

    // Registered just now by a process that was already running: nothing to settle.
    assert_eq!(state.reap_reused_pids().await.unwrap(), 0);
    // The liveness sweep alone cannot tell: the number is alive.
    assert_eq!(state.reap_dead_tasks().await.unwrap(), 0);
    assert_eq!(state.list_tasks().len(), 1);

    // The task was last heard from long before the process holding that number started
    // (the machine restarted since): the session it stood for is gone.
    state.backdate_task_for_test(&session, 3600);
    assert_eq!(state.reap_reused_pids().await.unwrap(), 1);
    assert!(state.list_tasks().is_empty());
}

#[tokio::test]
async fn dispatch_validates_prompt_and_cwd_and_serializes_concurrent_spawns() {
    let dir = unique_temp_dir("dispatch-hardening");
    let home = dir.join("home");
    let vapor_repo = home.join("src").join("vapor");
    std::fs::create_dir_all(vapor_repo.join(".git")).unwrap();

    let mock_rex = Arc::new(MockRexClient::new());
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(home.clone())
        .with_rex_client(mock_rex.clone());
    let (addr, handle) = spawn_test_server(state).await;

    // 1. Empty prompt body after @project prefix -> 400 Bad Request.
    let empty_body_req = DispatchRequest {
        host_id: None,
        prompt: "@vapor   ".to_string(),
        project: None,
        cwd: None,
        provider: None,
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/dispatch",
        Some(&serde_json::to_string(&empty_body_req).unwrap()),
    )
    .await;
    assert_eq!(status, 400);

    // 2. Non-existent cwd -> 400 Bad Request.
    let bad_cwd_req = DispatchRequest {
        host_id: None,
        prompt: "fix lint".to_string(),
        project: None,
        cwd: Some(dir.join("does-not-exist").to_string_lossy().into_owned()),
        provider: None,
    };
    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/dispatch",
        Some(&serde_json::to_string(&bad_cwd_req).unwrap()),
    )
    .await;
    assert_eq!(status, 400);

    // 3. Concurrent dispatches to the same project/bucket are serialized:
    // 3 concurrent ci tasks must produce 1 session with one group of 3 panes, never 3 sessions.
    let mut futs = Vec::new();
    for idx in 0..3 {
        let req = DispatchRequest {
            host_id: None,
            prompt: format!("@vapor fix ci flake {idx}"),
            project: None,
            cwd: None,
            provider: Some(ProviderKind::Claude),
        };
        let payload = serde_json::to_string(&req).unwrap();
        futs.push(tokio::spawn(async move {
            http_request(addr, "POST", "/v1/dispatch", Some(&payload)).await
        }));
    }
    for fut in futs {
        let (status, _) = fut.await.unwrap();
        assert_eq!(status, 200);
    }

    let sessions = mock_rex.list_sessions().unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "concurrent dispatches must create exactly 1 session, got: {sessions:?}"
    );
    assert_eq!(sessions[0].windows.len(), 1);
    assert_eq!(sessions[0].windows[0].block_ids.len(), 3);

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn declarative_routing_toml_overrides_window_pane_and_provider() {
    let dir = unique_temp_dir("routing-toml");
    let home = dir.join("home");
    let vapor_repo = home.join("src").join("vapor");
    std::fs::create_dir_all(vapor_repo.join(".git")).unwrap();

    let vapor_cfg_dir = home.join(".config").join("vapor");
    std::fs::create_dir_all(&vapor_cfg_dir).unwrap();
    let routing_toml = vapor_cfg_dir.join("routing.toml");
    std::fs::write(
        &routing_toml,
        r#"
max_panes_per_window = 3

[buckets]
deploy = ["deploy", "helm"]

[[rules]]
project = "vapor"
prompt_contains = ["migration"]
set_window = "db-ops"
set_pane = "run-migration"
set_provider = "codex"
"#,
    )
    .unwrap();

    let mock_rex = Arc::new(MockRexClient::new());
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(home.clone())
        .with_plugins(PluginRegistry::default())
        .with_rex_client(mock_rex.clone());
    let (addr, handle) = spawn_test_server(state).await;

    // 1. GET /v1/routing reports config_path, rule_count, bucket_count, and no plugins.
    let (status, body) = http_request(addr, "GET", "/v1/routing", None).await;
    assert_eq!(status, 200);
    let routing_status: RoutingStatus = serde_json::from_str(&body).expect("parse routing status");
    assert_eq!(
        routing_status.config_path.as_deref(),
        Some(routing_toml.to_string_lossy().as_ref())
    );
    assert_eq!(routing_status.rule_count, 1);
    assert_eq!(routing_status.bucket_count, 1);
    assert_eq!(routing_status.route_dispatch_plugin, None);
    assert_eq!(routing_status.select_account_plugin, None);

    // 2. POST /v1/dispatch matches the rule and overrides window, pane, and provider.
    let req = DispatchRequest {
        host_id: None,
        prompt: "@vapor apply database migration".to_string(),
        project: None,
        cwd: None,
        provider: Some(ProviderKind::Claude),
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/dispatch",
        Some(&serde_json::to_string(&req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let resp: DispatchResponse = serde_json::from_str(&body).expect("parse dispatch");
    assert_eq!(resp.task.project, "vapor");
    assert_eq!(resp.task.title, "run-migration");
    assert_eq!(resp.task.provider, ProviderKind::Codex);
    assert_eq!(resp.task.headline, "Launching in vapor/db-ops");

    let sessions = mock_rex.list_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].label, "vapor");
    assert_eq!(sessions[0].windows[0].label.as_deref(), Some("db-ops"));

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn route_dispatch_hook_plugin_overrides_routing_and_is_reported_by_routing_endpoint() {
    use std::os::unix::fs::PermissionsExt;

    let dir = unique_temp_dir("routing-plugin-ok");
    let home = dir.join("home");
    let vapor_repo = home.join("src").join("vapor");
    let alt_repo = home.join("src").join("ops");
    std::fs::create_dir_all(vapor_repo.join(".git")).unwrap();
    std::fs::create_dir_all(&alt_repo).unwrap();

    let plugins_dir = dir.join("plugins");
    let plugin_dir = plugins_dir.join("smart-router");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let script_path = plugin_dir.join("route.sh");
    std::fs::write(
        &script_path,
        format!(
            "#!/bin/sh\ncat >/dev/null\necho '{{\"session_label\":\"ops\",\"window_label\":\"canary\",\"pane_label\":\"plugin-pane\",\"provider\":\"codex\",\"cwd\":\"{}\"}}'\n",
            alt_repo.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).unwrap();

    std::fs::write(
        plugin_dir.join("plugin.toml"),
        format!(
            r#"
name = "smart-router"
mode = "hook"
capabilities = ["route_dispatch"]
command = ["{}"]
timeout_secs = 5
"#,
            script_path.display()
        ),
    )
    .unwrap();

    let registry = PluginRegistry::load_from_dir(&plugins_dir);
    let mock_rex = Arc::new(MockRexClient::new());
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(home.clone())
        .with_plugins(registry)
        .with_rex_client(mock_rex.clone());
    let (addr, handle) = spawn_test_server(state).await;

    // Verify GET /v1/routing reports active route_dispatch plugin.
    let (status, body) = http_request(addr, "GET", "/v1/routing", None).await;
    assert_eq!(status, 200);
    let routing_status: RoutingStatus = serde_json::from_str(&body).expect("parse routing status");
    assert_eq!(
        routing_status.route_dispatch_plugin.as_deref(),
        Some("smart-router")
    );

    // POST /v1/dispatch applies the plugin's overrides.
    let req = DispatchRequest {
        host_id: None,
        prompt: "@vapor fix ci lint errors".to_string(),
        project: None,
        cwd: None,
        provider: Some(ProviderKind::Claude),
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/dispatch",
        Some(&serde_json::to_string(&req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let resp: DispatchResponse = serde_json::from_str(&body).expect("parse dispatch");
    assert_eq!(resp.task.title, "plugin-pane");
    assert_eq!(resp.task.provider, ProviderKind::Codex);
    assert_eq!(resp.task.cwd, alt_repo.to_string_lossy());
    assert_eq!(resp.task.headline, "Launching in ops/canary");

    let sessions = mock_rex.list_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].label, "ops");
    assert_eq!(sessions[0].windows[0].label.as_deref(), Some("canary"));

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn failing_route_dispatch_plugin_fails_open_to_default_plan() {
    use std::os::unix::fs::PermissionsExt;

    // 1. Failing (non-zero exit) plugin fails open to deterministic default_plan.
    let dir = unique_temp_dir("routing-plugin-failopen");
    let home = dir.join("home");
    let vapor_repo = home.join("src").join("vapor");
    std::fs::create_dir_all(vapor_repo.join(".git")).unwrap();

    let plugins_dir = dir.join("plugins");
    let plugin_dir = plugins_dir.join("broken-router");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let script_path = plugin_dir.join("fail.sh");
    std::fs::write(&script_path, "#!/bin/sh\necho 'boom' >&2\nexit 1\n").unwrap();
    let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).unwrap();

    std::fs::write(
        plugin_dir.join("plugin.toml"),
        format!(
            r#"
name = "broken-router"
mode = "hook"
capabilities = ["route_dispatch"]
command = ["{}"]
timeout_secs = 5
"#,
            script_path.display()
        ),
    )
    .unwrap();

    let mock_rex = Arc::new(MockRexClient::new());
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(home.clone())
        .with_plugins(PluginRegistry::load_from_dir(&plugins_dir))
        .with_rex_client(mock_rex.clone());
    let (addr, handle) = spawn_test_server(state).await;

    let req = DispatchRequest {
        host_id: None,
        prompt: "@vapor fix ci lint errors".to_string(),
        project: None,
        cwd: None,
        provider: Some(ProviderKind::Claude),
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/dispatch",
        Some(&serde_json::to_string(&req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let resp: DispatchResponse = serde_json::from_str(&body).expect("parse dispatch");
    assert_eq!(resp.task.project, "vapor");
    assert_eq!(resp.task.title, "fix-ci-lint");
    assert_eq!(resp.task.provider, ProviderKind::Claude);
    assert_eq!(resp.task.headline, "Launching in vapor/ci");
    handle.abort();

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn routing_hook(dir: &std::path::Path, capability: &str, output: &str) -> PluginRegistry {
    use std::os::unix::fs::PermissionsExt;
    let plugin = dir.join("router");
    std::fs::create_dir_all(&plugin).unwrap();
    let script = plugin.join("route.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{output}'\n"),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let manifest = serde_json::json!({
        "name":"router", "mode":"hook", "command":[script],
        "capabilities":[capability], "timeout_secs":2,
    });
    std::fs::write(plugin.join("plugin.json"), manifest.to_string()).unwrap();
    PluginRegistry::load_from_dir(dir)
}

#[cfg(unix)]
#[tokio::test]
async fn select_account_hook_prefers_ready_accounts_and_fails_open_for_ineligible_suggestions() {
    let dir = unique_temp_dir("select-account");
    let registry = routing_hook(&dir, "select_account", r#"{"account_id":"preferred"}"#);
    let state = DaemonState::new(RoutingPolicy::default(), None, None).with_plugins(registry);
    state
        .upsert_account(make_account("fallback", ProviderKind::Claude))
        .await
        .unwrap();
    state
        .upsert_account(make_account("preferred", ProviderKind::Claude))
        .await
        .unwrap();
    let (addr, handle) = spawn_test_server(state.clone()).await;
    let mut req = AcquireLeaseRequest {
        session_id: SessionId("one".into()),
        host_id: HostId("local".into()),
        provider: ProviderKind::Claude,
        tier: ModelTier::Standard,
        exclude_accounts: vec![],
        allow_model_fallback: false,
        allow_cross_provider: false,
        has_queued_images: false,
        ttl_secs: 60,
    };
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/leases/acquire",
        Some(&serde_json::to_string(&req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let selected: Option<Lease> = serde_json::from_str(&body).unwrap();
    assert_eq!(selected.unwrap().account_id.0, "preferred");
    req.session_id = SessionId("two".into());
    req.exclude_accounts = vec![AccountId("preferred".into())];
    let (status, body) = http_request(
        addr,
        "POST",
        "/v1/leases/acquire",
        Some(&serde_json::to_string(&req).unwrap()),
    )
    .await;
    assert_eq!(status, 200);
    let selected: Option<Lease> = serde_json::from_str(&body).unwrap();
    assert_eq!(selected.unwrap().account_id.0, "fallback");
    assert_eq!(state.snapshot().await.leases.len(), 2);
    let (_, body) = http_request(addr, "GET", "/v1/routing", None).await;
    let status: RoutingStatus = serde_json::from_str(&body).unwrap();
    assert_eq!(status.select_account_plugin.as_deref(), Some("router"));
    handle.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn invalid_routing_paths_and_plugin_json_fail_open_without_losing_the_rule_cap() {
    let dir = unique_temp_dir("invalid-routing");
    let home = dir.join("home");
    let config = home.join(".config/vapor");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("routing.json"), r#"{"rules":[{"set_cwd":"/this/path/must/not/exist","set_window":"ci","max_panes_per_window":1}]}"#).unwrap();
    let registry = routing_hook(
        &dir.join("plugins"),
        "route_dispatch",
        r#"{"window_label":"ci","cwd":"/this/path/must/not/exist"}"#,
    );
    let mock = Arc::new(MockRexClient::new());
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(home.clone())
        .with_plugins(registry)
        .with_rex_client(mock.clone());
    let req = DispatchRequest {
        host_id: None,
        prompt: "build".into(),
        project: None,
        cwd: None,
        provider: None,
    };
    let first = state.dispatch_task(req.clone()).await.unwrap();
    let second = state.dispatch_task(req.clone()).await.unwrap();
    assert_eq!(first.task.cwd, home.to_string_lossy());
    assert_eq!(second.task.cwd, home.to_string_lossy());
    assert!(
        mock.list_sessions().unwrap()[0]
            .windows
            .iter()
            .all(|w| w.block_ids.len() == 1)
    );
    let malformed = routing_hook(&dir.join("malformed"), "route_dispatch", "this is not JSON");
    let state = state.with_plugins(malformed);
    let third = state.dispatch_task(req).await.unwrap();
    assert_eq!(third.task.provider, ProviderKind::Claude);
    assert_eq!(third.task.cwd, home.to_string_lossy());
    std::fs::write(config.join("routing.toml"), "invalid TOML").unwrap();
    let (_, parsed) = vapord::state::load_routing_config(&home);
    assert_eq!(parsed, vapor_core::RoutingConfig::default());
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn route_plugin_composition_preserves_bucket_intent_after_source_spill() {
    for (index, output, bucket, cap_override) in [
        (0, r#"{"session_label":"ops"}"#, "ci", false),
        (1, r#"{"project":"ops"}"#, "ci", false),
        (2, r#"{"max_panes_per_window":5}"#, "ci", true),
        (3, r#"{"session_label":"ops"}"#, "ci-2", false),
    ] {
        let dir = unique_temp_dir(&format!("routing-compose-{index}"));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        if bucket == "ci-2" {
            let config = home.join(".config/vapor");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(config.join("routing.toml"), "[buckets]\nci-2 = ['build']\n").unwrap();
        }
        let mock = Arc::new(MockRexClient::new());
        mock.inner.lock().unwrap().sessions = vec![
            RexSessionInfo {
                id: "source".into(),
                label: "vapor".into(),
                cwd: None,
                windows: vec![RexWindowInfo {
                    slots: Vec::new(),
                    id: "source-window".into(),
                    label: Some(bucket.into()),
                    // A full group at the default of four panes.
                    block_ids: vec!["a".into(), "b".into(), "e".into(), "f".into()],
                }],
            },
            RexSessionInfo {
                id: "target".into(),
                label: "ops".into(),
                cwd: None,
                windows: vec![RexWindowInfo {
                    slots: Vec::new(),
                    id: "target-window".into(),
                    label: Some(bucket.into()),
                    block_ids: vec!["c".into()],
                }],
            },
        ];
        let state = DaemonState::new(RoutingPolicy::default(), None, None)
            .with_home_dir(home)
            .with_rex_client(mock.clone())
            .with_plugins(routing_hook(&dir.join("plugins"), "route_dispatch", output));
        let response = state
            .dispatch_task(DispatchRequest {
                host_id: None,
                prompt: "build".into(),
                project: Some("vapor".into()),
                cwd: None,
                provider: None,
            })
            .await
            .unwrap();
        let expected = if cap_override {
            "source-window"
        } else {
            "target-window"
        };
        assert_eq!(
            response.task.rex_window.as_deref(),
            Some(expected),
            "hook case {index}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn load_or_new_restores_unexpired_leases_and_recomputes_counts() {
    let dir = unique_temp_dir("lease-restore");
    let state_path = dir.join("pool.json");
    let now = DaemonState::now_secs();

    let snapshot = PoolSnapshot {
        generated_at_secs: now,
        accounts: vec![
            make_account("claude:work", ProviderKind::Claude),
            make_account("codex:work", ProviderKind::Codex),
        ],
        leases: vec![
            Lease {
                token: LeaseToken(5),
                session_id: SessionId("sess-expired".into()),
                host_id: HostId("mac-1".into()),
                account_id: AccountId("claude:work".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Frontier,
                acquired_at_secs: now.saturating_sub(200),
                expires_at_secs: now.saturating_sub(1),
            },
            Lease {
                token: LeaseToken(9),
                session_id: SessionId("sess-live".into()),
                host_id: HostId("mac-1".into()),
                account_id: AccountId("claude:work".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Frontier,
                acquired_at_secs: now,
                expires_at_secs: now + 300,
            },
        ],
        metadata: Default::default(),
    };
    vapord::state::save_snapshot_atomic(&state_path, &snapshot).expect("save pool.json");

    let restored =
        DaemonState::load_or_new(RoutingPolicy::default(), Some(state_path.clone()), None)
            .expect("reload DaemonState");
    let snap = restored.snapshot().await;
    assert_eq!(snap.leases.len(), 1);
    assert_eq!(snap.leases[0].token, LeaseToken(9));

    let claude = snap
        .accounts
        .iter()
        .find(|a| a.id == AccountId("claude:work".into()))
        .unwrap();
    assert_eq!(claude.active_sessions, 1);
    assert_eq!(claude.active_frontier_sessions, 1);

    // Acquiring a new lease must issue a strictly greater fencing token (> 9).
    let next_lease = restored
        .acquire_lease(AcquireLeaseRequest {
            session_id: SessionId("sess-next".into()),
            host_id: HostId("mac-1".into()),
            provider: ProviderKind::Codex,
            tier: ModelTier::Frontier,
            exclude_accounts: vec![],
            allow_model_fallback: true,
            allow_cross_provider: true,
            has_queued_images: false,
            ttl_secs: 60,
        })
        .await
        .unwrap()
        .expect("acquire next lease");
    assert_eq!(next_lease.token, LeaseToken(10));

    // Released tokens remain fenced after another persisted restart.
    restored.release_lease(next_lease.token).await.unwrap();
    let restarted =
        DaemonState::load_or_new(RoutingPolicy::default(), Some(state_path), None).unwrap();
    let after_release = restarted
        .acquire_lease(AcquireLeaseRequest {
            session_id: SessionId("after-release".into()),
            host_id: HostId("mac-1".into()),
            provider: ProviderKind::Codex,
            tier: ModelTier::Standard,
            exclude_accounts: vec![],
            allow_model_fallback: true,
            allow_cross_provider: true,
            has_queued_images: false,
            ttl_secs: 60,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_release.token, LeaseToken(11));
    restarted.ledger().read().await.verify_invariants().unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn projects_and_dispatched_tasks_are_tagged_with_local_host_id() {
    let dir = unique_temp_dir("host-tag");
    let repo_dir = dir.join("src").join("alpha");
    std::fs::create_dir_all(repo_dir.join(".git")).unwrap();

    let mock_rex = Arc::new(MockRexClient::new());
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(dir.clone())
        .with_host_id(HostId("studio-m4".to_string()))
        .with_rex_client(mock_rex);

    let projects = state.list_projects().await;
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].name, "alpha");
    assert_eq!(projects[0].host_id, Some(HostId("studio-m4".to_string())));
    let (addr, server) = spawn_test_server(state.clone()).await;
    let (status, body) = http_request(addr, "GET", "/v1/hosts", None).await;
    assert_eq!(status, 200);
    let hosts: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(hosts[0]["host_id"], "studio-m4");
    assert_eq!(hosts[0]["project_count"], 1);
    server.abort();

    assert!(
        state
            .dispatch_task(DispatchRequest {
                prompt: "run tests".to_string(),
                project: None,
                cwd: None,
                provider: None,
                host_id: Some(HostId("another-host".to_string())),
            })
            .await
            .is_err()
    );
    assert!(state.list_tasks().is_empty());

    let resp = state
        .dispatch_task(DispatchRequest {
            prompt: "@alpha run unit tests".to_string(),
            project: None,
            cwd: None,
            provider: Some(ProviderKind::Claude),
            host_id: None,
        })
        .await
        .expect("dispatch");
    assert_eq!(resp.task.host_id, Some(HostId("studio-m4".to_string())));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_rpc_dispatches_through_real_daemon_routes_and_rejects_other_hosts() {
    let home = unique_temp_dir("relay-dispatch");
    std::fs::create_dir_all(home.join("src/relay-project/.git")).unwrap();
    let rex = Arc::new(MockRexClient::new());
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(home.clone())
        .with_host_id(HostId("linked-host".to_string()))
        .with_rex_client(rex.clone());
    let app = vapord::http::router(state.clone());
    let (status, body) = vapord::relay::execute_rpc(
        &app,
        "POST",
        "/v1/dispatch",
        Some(serde_json::json!({
            "prompt":"@relay-project run tests", "provider":"claude", "host_id":"linked-host"
        })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let response: DispatchResponse = serde_json::from_value(body).unwrap();
    assert_eq!(
        response.task.host_id,
        Some(HostId("linked-host".to_string()))
    );
    assert_eq!(response.task.project, "relay-project");
    assert_eq!(rex.list_sessions().unwrap().len(), 1);
    let (status, _) = vapord::relay::execute_rpc(
        &app,
        "POST",
        "/v1/dispatch",
        Some(serde_json::json!({
            "prompt":"run tests", "host_id":"different-host"
        })),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(state.list_tasks().len(), 1);
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
async fn bearer_auth_middleware_protects_v1_http_and_ws_while_leaving_health_open() {
    let state = DaemonState::new(RoutingPolicy::default(), None, None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = vapord::http::serve_tcp_with_auth_and_shutdown(
            listener,
            state,
            Some("super-secret-token".to_string()),
            std::future::pending(),
        )
        .await;
    });

    // Public health endpoints remain open without Authorization.
    let (status, _) = http_request(addr, "GET", "/v1/health", None).await;
    assert_eq!(status, 200);
    let (status, _) = http_request(addr, "GET", "/healthz", None).await;
    assert_eq!(status, 200);

    // Protected HTTP endpoint without token -> 401.
    let (status, _) = http_request(addr, "GET", "/v1/snapshot", None).await;
    assert_eq!(status, 401);

    // Protected HTTP endpoint with wrong token -> 401.
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            format!(
                "GET /v1/snapshot HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer wrong\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    assert!(String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 401 "));

    // Protected HTTP endpoint with valid token -> 200.
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            format!(
                "GET /v1/snapshot HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer super-secret-token\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    assert!(String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 200 "));

    // Protected WS endpoint without token -> 401.
    let mut ws_unauth = TcpStream::connect(addr).await.unwrap();
    ws_unauth
        .write_all(
            format!(
                "GET /v1/events HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    // Rejected upgrades remain ordinary keep-alive HTTP connections. Read the
    // response header instead of waiting forever for the server to close it.
    let mut raw = [0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(2), ws_unauth.read(&mut raw))
        .await
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&raw[..n]).starts_with("HTTP/1.1 401 "));

    // Protected WS endpoint with valid token -> 101 Switching Protocols.
    let mut ws_auth = TcpStream::connect(addr).await.unwrap();
    ws_auth
        .write_all(
            format!(
                "GET /v1/events HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer super-secret-token\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut hdr_buf = [0u8; 256];
    let n = ws_auth.read(&mut hdr_buf).await.unwrap();
    assert!(String::from_utf8_lossy(&hdr_buf[..n]).starts_with("HTTP/1.1 101 "));

    handle.abort();
}

fn dispatch_req(prompt: &str) -> DispatchRequest {
    DispatchRequest {
        host_id: None,
        prompt: prompt.to_string(),
        project: Some("vapor".into()),
        cwd: None,
        provider: Some(ProviderKind::Claude),
    }
}

/// A daemon with a mock Rex and a `~/src/vapor` project to dispatch into.
fn state_with_project(label: &str, mock: &Arc<MockRexClient>) -> (DaemonState, PathBuf) {
    let dir = unique_temp_dir(label);
    let home = dir.join("home");
    std::fs::create_dir_all(home.join("src").join("vapor").join(".git")).unwrap();
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(home)
        .with_rex_client(mock.clone());
    (state, dir)
}

/// Attaches a wrapper to `task`, so events for `session` reach it.
async fn attach(state: &DaemonState, task: &TaskRecord, session: &str) {
    state
        .attach_task(
            &task.id,
            AttachTaskRequest {
                pid: std::process::id(),
                host_id: Some(state.host_id().clone()),
                session_id: SessionId(session.into()),
                account_id: AccountId("claude:work".into()),
                rex_block: task.rex_block.clone(),
            },
        )
        .await
        .unwrap()
        .expect("task exists");
}

fn end_session(state: &DaemonState, session: &str) {
    state.emit_event(PoolEvent::SessionEnded {
        session_id: SessionId(session.into()),
        account_id: AccountId("claude:work".into()),
        provider: ProviderKind::Claude,
        cwd: "/tmp".into(),
        exit_code: 0,
        transcript_path: None,
        duration_secs: 1,
    });
}

fn report_title(state: &DaemonState, session: &str, title: &str) {
    state.emit_event(PoolEvent::SessionTitle {
        session_id: SessionId(session.into()),
        title: title.into(),
    });
}

/// Waits until the task's title is `want`, or fails with what it was.
async fn wait_for_title(state: &DaemonState, id: &str, want: &str) {
    for _ in 0..400 {
        if state.get_task(id).is_some_and(|task| task.title == want) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "title never became {want:?}; it is {:?}",
        state.get_task(id).map(|task| task.title)
    );
}

#[tokio::test]
async fn a_group_fills_as_a_grid_of_four_then_the_next_group_opens() {
    let mock = Arc::new(MockRexClient::new());
    let (state, dir) = state_with_project("grid", &mock);

    let mut tasks = Vec::new();
    for n in 1..=5 {
        let resp = state
            .dispatch_task(dispatch_req(&format!("tidy module number {n}")))
            .await
            .unwrap();
        tasks.push(resp.task);
    }
    {
        let st = mock.inner.lock().unwrap();
        // 2nd right of the 1st, 3rd below the 1st, 4th below the 2nd.
        assert_eq!(
            st.splits,
            vec![
                ("rex-blk-1".to_string(), SplitDirection::Right),
                ("rex-blk-1".to_string(), SplitDirection::Below),
                ("rex-blk-2".to_string(), SplitDirection::Below),
            ]
        );
        let windows = &st.sessions[0].windows;
        assert_eq!(windows.len(), 2, "the fifth task opens the next group");
        assert_eq!(windows[0].label.as_deref(), Some("main"));
        assert_eq!(windows[1].label.as_deref(), Some("main-2"));
        let quarters: Vec<_> = windows[0]
            .slots
            .iter()
            .map(|s| (s.x, s.y, s.w, s.h))
            .collect();
        assert_eq!(
            quarters,
            vec![
                (0, 0, 500, 500),
                (0, 500, 500, 500),
                (500, 0, 500, 500),
                (500, 500, 500, 500)
            ]
        );
    }
    assert_eq!(tasks[3].rex_window, tasks[0].rex_window);
    assert_ne!(tasks[4].rex_window, tasks[0].rex_window);

    // A pane in the first group closes: the next task fills that group again instead of
    // going to the second.
    mock.close_block("rex-sess-1", "rex-blk-3").unwrap();
    let refill = state
        .dispatch_task(dispatch_req("tidy module number 6"))
        .await
        .unwrap();
    assert_eq!(refill.task.rex_window, tasks[0].rex_window);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_finished_task_gives_up_its_pane_before_another_group_opens() {
    let mock = Arc::new(MockRexClient::new());
    let (state, dir) = state_with_project("reuse", &mock);
    std::fs::create_dir_all(dir.join("home/.config/vapor")).unwrap();
    std::fs::write(
        dir.join("home/.config/vapor/routing.toml"),
        "max_panes_per_window = 2\n",
    )
    .unwrap();

    let first = state
        .dispatch_task(dispatch_req("tidy one"))
        .await
        .unwrap()
        .task;
    let second = state
        .dispatch_task(dispatch_req("tidy two"))
        .await
        .unwrap()
        .task;
    assert_eq!(
        second.rex_window, first.rex_window,
        "two panes fill the group"
    );

    // The first task's client quits; its pane stays open, showing what it printed.
    attach(&state, &first, "sess-one").await;
    end_session(&state, "sess-one");
    assert_eq!(state.get_task(&first.id).unwrap().state, TaskState::Exited);

    // Rex still runs something in that pane (not yet reported as ended): leave it alone.
    let third = state
        .dispatch_task(dispatch_req("tidy three"))
        .await
        .unwrap()
        .task;
    assert_ne!(third.rex_window, first.rex_window);
    assert!(mock.inner.lock().unwrap().closed.is_empty());
    let fourth = state
        .dispatch_task(dispatch_req("tidy four"))
        .await
        .unwrap()
        .task;
    assert_eq!(fourth.rex_window, third.rex_window);

    // Both groups are full and Rex says the first pane's program ended: the next task takes
    // its place, and the finished pane is closed.
    mock.inner.lock().unwrap().exited.push("rex-blk-1".into());
    let fifth = state
        .dispatch_task(dispatch_req("tidy five"))
        .await
        .unwrap()
        .task;
    assert_eq!(fifth.rex_window, first.rex_window);
    let st = mock.inner.lock().unwrap();
    assert_eq!(st.closed, vec!["rex-blk-1".to_string()]);
    assert_eq!(st.sessions[0].windows.len(), 2, "no third group was opened");
    assert_eq!(st.sessions[0].windows[0].block_ids.len(), 2);
    drop(st);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn dispatch_persists_model_title_and_content_addressed_icon() {
    // Run with the same sibling helper layout as a released daemon. Cargo's generated test
    // executable may live in deps/ or build/<crate>/<hash>/out, depending on the toolchain.
    let executable = std::env::current_exe().unwrap();
    if executable.file_name().and_then(|n| n.to_str()) != Some("vapord") {
        let install = unique_temp_dir("namer-install");
        let test_bin = install.join("vapord");
        let helper = std::path::Path::new(env!("CARGO_BIN_EXE_vapor-plugin-host"));
        for (from, to) in [
            (executable.as_path(), test_bin.clone()),
            (helper, install.join("vapor-plugin-host")),
        ] {
            if std::fs::hard_link(from, &to).is_err() {
                std::fs::copy(from, to).unwrap();
            }
        }
        let status = std::process::Command::new(test_bin)
            .args([
                "--exact",
                "dispatch_persists_model_title_and_content_addressed_icon",
                "--nocapture",
            ])
            .status()
            .unwrap();
        std::fs::remove_dir_all(install).unwrap();
        assert!(status.success(), "installed daemon naming fixture failed");
        return;
    }
    use axum::{Json, Router, routing::post};
    use base64::Engine;
    let root = std::path::Path::new("/tmp").join(format!("vapor-name-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let socket_dir = root.join(".local/state/vapor");
    std::fs::create_dir_all(&socket_dir).unwrap();
    std::fs::create_dir_all(root.join("src/vapor/.git")).unwrap();
    let image = vapor_app_core::generate_procedural_icon_png("model fixture", None, 128).unwrap();
    let reply = serde_json::json!({"width":128,"height":128,"sha256":image.sha256,"png_base64":base64::engine::general_purpose::STANDARD.encode(&image.png_bytes),"generator":"model-fixture"});
    let app = Router::new()
        .route(
            "/v1/ml/complete",
            post(|Json(req): Json<serde_json::Value>| async move {
                assert_eq!(req["prompt"], "repair the parser");
                Json(serde_json::json!({"text":"Parser repair","model_id":"local-fixture"}))
            }),
        )
        .route(
            "/v1/ml/icon",
            post(move |Json(req): Json<serde_json::Value>| async move {
                assert_eq!(req["prompt"], "Parser repair");
                Json(reply)
            }),
        );
    let socket = tokio::net::UnixListener::bind(socket_dir.join("ml.sock")).unwrap();
    let service = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(root.clone())
        .with_rex_client(Arc::new(MockRexClient::new()));
    let mut events = state.subscribe();
    let task = state
        .dispatch_task(dispatch_req("repair the parser"))
        .await
        .unwrap()
        .task;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let current = state.get_task(&task.id).unwrap();
            if current.title == "Parser repair"
                && current
                    .facets
                    .get("session-art")
                    .is_some_and(|f| f["icon_sha256"] == image.sha256)
            {
                break;
            }
            events.recv().await.unwrap();
        }
    })
    .await
    .expect("live session receives local model title and art");
    let blob = state
        .vapor_store()
        .unwrap()
        .get_blob(&image.sha256)
        .unwrap()
        .unwrap();
    assert_eq!(blob.data, image.png_bytes);
    service.abort();
}

#[tokio::test]
async fn titles_follow_the_terminal_title_until_a_person_pins_one() {
    let mock = Arc::new(MockRexClient::new());
    let (state, dir) = state_with_project("rename", &mock);
    state.set_auto_rename_interval_for_test(Duration::from_millis(80));
    let mut rx = state.subscribe();
    let (addr, handle) = spawn_test_server(state.clone()).await;

    let task = state
        .dispatch_task(dispatch_req("fix the router lint"))
        .await
        .unwrap()
        .task;
    assert_eq!(task.title, "fix-router-lint");
    assert!(!task.title_pinned);
    attach(&state, &task, "sess-rename").await;

    // The client's own name and an empty title say nothing about the work.
    report_title(&state, "sess-rename", "Claude Code");
    report_title(&state, "sess-rename", "");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(state.get_task(&task.id).unwrap().title, "fix-router-lint");

    // A real title renames the task, and the pane's label follows.
    report_title(&state, "sess-rename", "Router lint cleanup");
    wait_for_title(&state, &task.id, "Router lint cleanup").await;
    for _ in 0..200 {
        if !mock.inner.lock().unwrap().renames.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        mock.inner.lock().unwrap().renames,
        vec![("rex-blk-1".to_string(), "router-lint-cleanup".to_string())]
    );
    assert_eq!(
        mock.inner.lock().unwrap().sessions[0].windows[0]
            .label
            .as_deref(),
        Some("ci"),
        "window labels are what routing matches on, and stay"
    );

    // Titles that change faster than the pause allows: only the newest lands, after it.
    report_title(&state, "sess-rename", "Router lint: step 1");
    report_title(&state, "sess-rename", "Router lint: step 2");
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert_eq!(
        state.get_task(&task.id).unwrap().title,
        "Router lint cleanup",
        "a second automatic rename waits for the pause"
    );
    wait_for_title(&state, &task.id, "Router lint: step 2").await;
    // From here on an automatic rename would land at once, if one were allowed.
    state.set_auto_rename_interval_for_test(Duration::ZERO);

    // POST /v1/tasks/{id}/rename pins a name.
    let (status, body) = http_request(
        addr,
        "POST",
        &format!("/v1/tasks/{}/rename", task.id),
        Some(r#"{"title": "  My   router work \n"}"#),
    )
    .await;
    assert_eq!(status, 200);
    let pinned: TaskRecord = serde_json::from_str(&body).unwrap();
    assert_eq!(pinned.title, "My router work");
    assert!(pinned.title_pinned);
    assert!(body.contains(r#""title_pinned":true"#));
    let mut saw_update = false;
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
        if matches!(&event, PoolEvent::TaskUpdated(t) if t.title == "My router work" && t.title_pinned)
        {
            saw_update = true;
            break;
        }
    }
    assert!(saw_update, "a rename is announced as TaskUpdated");

    // A pinned name is never renamed automatically.
    report_title(&state, "sess-rename", "Something else entirely");
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(state.get_task(&task.id).unwrap().title, "My router work");

    // {"title": null} unpins and returns to the automatic name: the newest terminal title.
    let (status, body) = http_request(
        addr,
        "POST",
        &format!("/v1/tasks/{}/rename", task.id),
        Some(r#"{"title": null}"#),
    )
    .await;
    assert_eq!(status, 200);
    let unpinned: TaskRecord = serde_json::from_str(&body).unwrap();
    assert_eq!(unpinned.title, "Something else entirely");
    assert!(!unpinned.title_pinned);
    assert!(!body.contains("title_pinned"), "omitted when false");

    // A task with no terminal title falls back to its prompt's slug when unpinned.
    let other = state
        .dispatch_task(dispatch_req("write the changelog entry"))
        .await
        .unwrap()
        .task;
    let renamed = state
        .rename_task(&other.id, Some("Notes"))
        .await
        .unwrap()
        .unwrap();
    assert!(renamed.title_pinned);
    let back = state
        .rename_task(&other.id, Some("   "))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.title, "write-changelog-entry");
    assert!(!back.title_pinned);

    let (status, _) = http_request(
        addr,
        "POST",
        "/v1/tasks/no-such-task/rename",
        Some(r#"{"title": "x"}"#),
    )
    .await;
    assert_eq!(status, 404);

    handle.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

/// Writes a plugin folder: a manifest and an executable `run.sh` with `body`.
#[cfg(unix)]
fn write_plugin(plugins: &std::path::Path, name: &str, manifest_extra: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = plugins.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("run.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            "name = \"{name}\"\ncommand = [\"./run.sh\"]\ntimeout_secs = 5\n{manifest_extra}\n"
        ),
    )
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_name_task_plugin_replaces_the_built_in_namer_and_failures_fall_back_to_it() {
    let mock = Arc::new(MockRexClient::new());
    let (state, dir) = state_with_project("name-plugin", &mock);
    let plugins = dir.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let state = state.with_plugins(PluginRegistry::load_from_dir(&plugins));
    state.plugins().set_daemon_url("http://127.0.0.1:7845");
    state.set_auto_rename_interval_for_test(Duration::ZERO);
    let (addr, handle) = spawn_test_server(state.clone()).await;

    let listed = state.list_plugins();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].builtin && listed[0].enabled);

    // A plugin that answers in plain text, run from its own folder with the task's fields
    // in its environment.
    write_plugin(
        &plugins,
        "my-namer",
        "capabilities = [\"name_task\"]",
        r#"cat >/dev/null
printf '%s|%s|%s|%s|%s|%s\n' "$PWD" "$VAPOR_PLUGIN_DIR" "$VAPOR_EVENT" "$VAPOR_DAEMON_URL" "$VAPOR_TASK_ID" "$VAPOR_TASK_STATE" > seen.txt
[ -n "$VAPOR_TERMINAL_TITLE" ] && echo "namer: $VAPOR_TERMINAL_TITLE""#,
    );
    // The folder changed, so the daemon picks the plugin up by itself; reload makes it now.
    let (status, body) = http_request(addr, "POST", "/v1/plugins/reload", None).await;
    assert_eq!(status, 200);
    let reloaded: Vec<PluginInfo> = serde_json::from_str(&body).unwrap();
    assert_eq!(
        reloaded
            .iter()
            .map(|p| (p.name.as_str(), p.enabled))
            .collect::<Vec<_>>(),
        vec![("builtin:session-namer", false), ("my-namer", true)],
        "the built-in steps aside for a plugin that names tasks"
    );

    let task = state
        .dispatch_task(dispatch_req("fix the router lint"))
        .await
        .unwrap()
        .task;
    attach(&state, &task, "sess-plugin").await;
    report_title(&state, "sess-plugin", "Router lint");
    wait_for_title(&state, &task.id, "namer: Router lint").await;

    let plugin_dir = std::fs::canonicalize(plugins.join("my-namer")).unwrap();
    let seen = std::fs::read_to_string(plugin_dir.join("seen.txt")).unwrap();
    let fields: Vec<&str> = seen.trim().split('|').collect();
    assert_eq!(std::fs::canonicalize(fields[0]).unwrap(), plugin_dir, "cwd");
    assert_eq!(std::fs::canonicalize(fields[1]).unwrap(), plugin_dir);
    assert_eq!(
        fields[2..5],
        ["name_task", "http://127.0.0.1:7845", task.id.as_str()]
    );
    let ran = state
        .list_plugins()
        .into_iter()
        .find(|p| p.name == "my-namer")
        .unwrap();
    assert!(ran.last_run_secs.is_some());
    assert_eq!(ran.last_error, None);

    // The plugin is edited to answer JSON; `{}` keeps the current name.
    write_plugin(
        &plugins,
        "my-namer",
        "capabilities = [\"name_task\"]",
        r#"cat >/dev/null
case "$VAPOR_TERMINAL_TITLE" in
  keep*) echo '{}'; : > asked-to-keep ;;
  *) printf '{"title": "json: %s"}\n' "$VAPOR_TERMINAL_TITLE" ;;
esac"#,
    );
    report_title(&state, "sess-plugin", "Second topic");
    wait_for_title(&state, &task.id, "json: Second topic").await;
    let mut updates = state.subscribe();
    report_title(&state, "sess-plugin", "keep this one");
    let asked = plugins.join("my-namer").join("asked-to-keep");
    for _ in 0..400 {
        if asked.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(asked.exists(), "the plugin was asked about the new title");
    assert_eq!(
        state.get_task(&task.id).unwrap().title,
        "json: Second topic"
    );

    // A plugin that fails is recorded, and the built-in namer answers instead.
    write_plugin(
        &plugins,
        "my-namer",
        "capabilities = [\"name_task\"]",
        "cat >/dev/null\nexit 3",
    );
    report_title(&state, "sess-plugin", "Third topic");
    wait_for_title(&state, &task.id, "Third topic").await;
    // Every rename is announced, and none of them was to the title the plugin passed on.
    let mut announced = Vec::new();
    while let Ok(event) = updates.try_recv() {
        if let PoolEvent::TaskUpdated(updated) = event {
            announced.push(updated.title);
        }
    }
    assert!(
        announced.contains(&"Third topic".to_string()),
        "{announced:?}"
    );
    assert!(
        announced.iter().all(|title| !title.contains("keep")),
        "an empty answer keeps the current name: {announced:?}"
    );
    let failed = state
        .list_plugins()
        .into_iter()
        .find(|p| p.name == "my-namer")
        .unwrap();
    assert!(
        failed
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("exited with")),
        "{failed:?}"
    );

    // Removing the plugin's folder hands naming back to the built-in.
    std::fs::remove_dir_all(plugins.join("my-namer")).unwrap();
    let after = state.reload_plugins();
    assert_eq!(after.len(), 1);
    assert!(after[0].builtin && after[0].enabled);

    handle.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn task_lifecycle_plugins_hear_each_transition_with_flat_task_fields() {
    let mock = Arc::new(MockRexClient::new());
    let (state, dir) = state_with_project("lifecycle-plugin", &mock);
    let plugins = dir.join("plugins");
    write_plugin(
        &plugins,
        "journal",
        "events = [\"task_lifecycle\"]",
        r#"read -r payload
printf '%s %s %s\n' "$VAPOR_TRANSITION" "$VAPOR_TASK_STATE" "$VAPOR_TASK_TITLE" >> journal.txt
printf '%s\n' "$payload" >> payloads.jsonl"#,
    );
    let state = state.with_plugins(PluginRegistry::load_from_dir(&plugins));
    state.set_auto_rename_interval_for_test(Duration::ZERO);

    let task = state
        .dispatch_task(dispatch_req("fix the router lint"))
        .await
        .unwrap()
        .task;
    attach(&state, &task, "sess-life").await;
    report_title(&state, "sess-life", "Router lint");
    wait_for_title(&state, &task.id, "Router lint").await;
    state.emit_event(PoolEvent::SessionStatus {
        session_id: SessionId("sess-life".into()),
        activity: SessionActivity::NeedsYou,
        attention: Some(TaskAttention {
            kind: AttentionKind::Permission,
            message: "Allow Bash: cargo test".into(),
            since_secs: DaemonState::now_secs(),
        }),
        detail: None,
    });
    state.emit_event(PoolEvent::SessionStatus {
        session_id: SessionId("sess-life".into()),
        activity: SessionActivity::Idle,
        attention: None,
        detail: None,
    });
    end_session(&state, "sess-life");

    let journal_path = plugins.join("journal").join("journal.txt");
    let want = [
        "created launching fix-router-lint",
        "state_changed working fix-router-lint",
        "renamed working Router lint",
        "state_changed waiting Router lint",
        "needs_you waiting Router lint",
        "state_changed idle Router lint",
        "idle idle Router lint",
        "state_changed exited Router lint",
        "exited exited Router lint",
    ];
    let mut lines = Vec::new();
    for _ in 0..300 {
        lines = std::fs::read_to_string(&journal_path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        if lines.len() >= want.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Hooks run one at a time per plugin but are started in no particular order.
    let mut got = lines.clone();
    got.sort();
    let mut expected: Vec<String> = want.iter().map(ToString::to_string).collect();
    expected.sort();
    assert_eq!(got, expected, "journal: {lines:#?}");

    let payloads = std::fs::read_to_string(plugins.join("journal").join("payloads.jsonl")).unwrap();
    let renamed: serde_json::Value = payloads
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|payload| payload["transition"] == "renamed")
        .expect("a renamed payload");
    assert_eq!(renamed["event"], "task_lifecycle");
    assert_eq!(renamed["task"]["id"], task.id.as_str());
    assert_eq!(renamed["task"]["title"], "Router lint");
    assert_eq!(renamed["previous_title"], "fix-router-lint");
    assert_eq!(renamed["terminal_title"], "Router lint");

    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn reuse_checks_are_scoped_to_target_group_and_work_after_plugin_redirect() {
    let mock = Arc::new(MockRexClient::new());
    let (state, dir) = state_with_project("target-proj", &mock);
    std::fs::create_dir_all(dir.join("home/src/other-proj/.git")).unwrap();
    std::fs::create_dir_all(dir.join("home/.config/vapor")).unwrap();
    std::fs::write(
        dir.join("home/.config/vapor/routing.toml"),
        "max_panes_per_window = 2\n",
    )
    .unwrap();
    let plugins = dir.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let state = state.with_plugins(PluginRegistry::load_from_dir(&plugins));

    // Create 10 exited panes in an unrelated project session ("other-proj"), exceeding MAX_REUSE_CHECKS (8).
    for i in 1..=10 {
        let mut req = dispatch_req(&format!("unrelated work {i}"));
        req.project = Some("other-proj".to_string());
        let t = state.dispatch_task(req).await.unwrap().task;
        attach(&state, &t, &format!("other-sess-{i}")).await;
        end_session(&state, &format!("other-sess-{i}"));
        if let Some(ref blk) = t.rex_block {
            mock.inner.lock().unwrap().exited.push(blk.clone());
        }
    }

    // Fill target-proj's `ci` bucket (2 panes) and mark its first pane exited.
    let ci_one = state
        .dispatch_task(dispatch_req("run ci build one"))
        .await
        .unwrap()
        .task;
    let ci_two = state
        .dispatch_task(dispatch_req("run ci build two"))
        .await
        .unwrap()
        .task;
    assert_eq!(ci_one.rex_window, ci_two.rex_window);
    attach(&state, &ci_one, "ci-sess-1").await;
    end_session(&state, "ci-sess-1");
    mock.inner
        .lock()
        .unwrap()
        .exited
        .push(ci_one.rex_block.clone().unwrap());

    // Add 1 pane in `main` so a non-CI prompt defaults to SplitBlock in `main`, then have a
    // route_dispatch plugin redirect it to `ci` (which is full, with an exited pane).
    let _main_one = state
        .dispatch_task(dispatch_req("draft notes"))
        .await
        .unwrap()
        .task;
    write_plugin(
        &plugins,
        "redirect-ci",
        "capabilities = [\"route_dispatch\"]",
        "cat >/dev/null\necho '{\"window_label\":\"ci\"}'",
    );
    state.reload_plugins();

    let redirected = state
        .dispatch_task(dispatch_req("draft second note"))
        .await
        .unwrap()
        .task;
    assert_eq!(
        redirected.rex_window, ci_one.rex_window,
        "plugin redirect into full `ci` window must reuse its exited pane even with 10 exited panes in other-proj"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn slow_unpin_cannot_overwrite_a_title_pinned_while_namer_ran() {
    let mock = Arc::new(MockRexClient::new());
    let (state, dir) = state_with_project("unpin-race", &mock);
    let plugins = dir.join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let state = state.with_plugins(PluginRegistry::load_from_dir(&plugins));

    let plugin = plugins.join("slow-namer");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        r#"
name = "slow-namer"
command = ["/bin/sh", "run.sh"]
capabilities = ["name_task"]
"#,
    )
    .unwrap();
    std::fs::write(
        plugin.join("run.sh"),
        r#"
cat >/dev/null
if [ "$VAPOR_NAME_REASON" = unpinned ]; then
    touch started
    while [ ! -f release ]; do sleep 0.01; done
    echo 'Stale auto name'
else
    echo 'Initial auto name'
fi
"#,
    )
    .unwrap();
    state.reload_plugins();

    let task = state
        .dispatch_task(dispatch_req("investigate unpin race"))
        .await
        .unwrap()
        .task;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !state
            .get_task(&task.id)
            .is_some_and(|t| t.title == "Initial auto name")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("creation naming must complete before exercising unpin");
    state
        .rename_task(&task.id, Some("Initial pin"))
        .await
        .unwrap();

    // Start unpinning (`None`), wait until slow-namer is running, then pin "Release blocker".
    let state_for_unpin = state.clone();
    let id_for_unpin = task.id.clone();
    let unpin_fut =
        tokio::spawn(async move { state_for_unpin.rename_task(&id_for_unpin, None).await });

    tokio::time::timeout(Duration::from_secs(8), async {
        while !plugin.join("started").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("unpin naming must start before the new pin");

    let pinned = state
        .rename_task(&task.id, Some("Release blocker"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pinned.title, "Release blocker");
    assert!(pinned.title_pinned);

    std::fs::write(plugin.join("release"), "").unwrap();
    let after_unpin = unpin_fut.await.unwrap().unwrap().unwrap();
    assert_eq!(after_unpin.title, "Release blocker");
    assert!(after_unpin.title_pinned);
    let final_task = state.get_task(&task.id).unwrap();
    assert_eq!(final_task.title, "Release blocker");
    assert!(final_task.title_pinned);

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn entity_facets_routes_project_account_and_immutable_forum_posts() {
    let home = unique_temp_dir("entity-facets");
    std::fs::create_dir_all(home.join("src/work/.git")).unwrap();
    let state = DaemonState::new(RoutingPolicy::default(), None, None)
        .with_home_dir(home.clone())
        .with_host_id(HostId("facet-host".into()))
        .with_rex_client(Arc::new(MockRexClient::new()));
    let mut account = make_account("test-account", ProviderKind::Codex);
    account.config_dir = Some("/private/account/config".into());
    // Older wire records can be enrolled and read without a facet map.
    let legacy_account = serde_json::to_string(&account).unwrap();
    assert!(!legacy_account.contains("facets"));
    state
        .upsert_account(serde_json::from_str(&legacy_account).unwrap())
        .await
        .unwrap();
    let db = state.vapor_store().unwrap();
    let (_, post) = db
        .forum_post("work", None, "Title", "synthetic", "original", 1)
        .unwrap();
    let legacy_post:vapor_proto::ForumPost=serde_json::from_value(serde_json::json!({
        "id":"old", "thread_id":"t", "project":"work", "author":"a","body":"legacy","created_at_secs":1
    })).unwrap();
    assert!(legacy_post.facets.is_empty());
    let legacy_project: ProjectInfo = serde_json::from_value(serde_json::json!({
        "name":"work","path":"/src/work","active_rex_session":false
    }))
    .unwrap();
    assert!(legacy_project.facets.is_empty() && legacy_project.facet_id.is_empty());
    let project = state.list_projects().await.remove(0);
    let (addr, server) = spawn_test_server(state.clone()).await;
    let url = |kind: &str, id: &str| format!("/v1/facets/{kind}/{id}?namespace=example%2Fcolor");
    for (kind, id) in [
        ("project", project.facet_id.as_str()),
        ("forum_post", post.id.as_str()),
        ("account", "test-account"),
    ] {
        let uri = url(kind, id);
        assert_eq!(
            http_request(addr, "PATCH", &uri, Some(r#"{"value":"purple"}"#))
                .await
                .0,
            204
        );
        let (status, body) = http_request(addr, "GET", &uri, None).await;
        assert_eq!(status, 200);
        assert_eq!(body, "\"purple\"");
        assert_eq!(
            http_request(addr, "GET", &uri.replace("color", "unrelated"), None)
                .await
                .0,
            404
        );
        assert_eq!(
            http_request(
                addr,
                "PATCH",
                &uri,
                Some(r#"{"value":"blue","namespace":"neighbor"}"#)
            )
            .await
            .0,
            422
        );
    }
    assert_eq!(
        state.snapshot().await.accounts[0].facets["example/color"],
        "purple"
    );
    assert_eq!(
        state.list_projects().await[0].facets["example/color"],
        "purple"
    );
    let visible = db.forum_snapshot("work").unwrap().posts.remove(0);
    assert_eq!(visible.facets["example/color"], "purple");
    assert_eq!(visible.body, "original");
    assert!(
        !serde_json::to_string(&db.pending_outbox_ops(10).unwrap())
            .unwrap()
            .contains("/private/account/config")
    );
    assert_eq!(
        http_request(
            addr,
            "PATCH",
            &url("account", "test-account"),
            Some(r#"{"value":{"credentials":"private"}}"#)
        )
        .await
        .0,
        400
    );
    assert_eq!(
        http_request(
            addr,
            "PATCH",
            &(url("account", "test-account") + "&host_id=wrong"),
            Some(r#"{"value":null}"#)
        )
        .await
        .0,
        404
    );
    assert_eq!(
        http_request(
            addr,
            "PATCH",
            &url("account", "test-account"),
            Some(r#"{"value":null}"#)
        )
        .await
        .0,
        204
    );
    assert!(state.snapshot().await.accounts[0].facets.is_empty());
    server.abort();
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn history_is_scoped_to_the_addressed_host_and_rejects_partial_cursors() {
    let dir = unique_temp_dir("history-http");
    let state = DaemonState::new(RoutingPolicy::default(), Some(dir.join("pool.json")), None);
    let (addr, server) = spawn_test_server(state).await;
    let (status, body) = http_request(addr, "GET", "/v1/history/tasks?q=old&limit=1", None).await;
    assert_eq!(status, 200, "{body}");
    let page: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(page["tasks"], serde_json::json!([]));
    assert!(page["next_cursor"].is_null());
    for query in [
        "limit=51",
        "before_id=without-clock",
        "before_updated_at=99",
        "limit=1&limit=2",
        "unexpected=1",
    ] {
        assert_eq!(
            http_request(addr, "GET", &format!("/v1/history/tasks?{query}"), None)
                .await
                .0,
            400,
            "{query}"
        );
    }
    assert_eq!(
        http_request(
            addr,
            "GET",
            "/v1/history/tasks?host_id=some-other-host",
            None
        )
        .await
        .0,
        404
    );
    server.abort();
}
