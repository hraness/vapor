//! Integration tests for `vapord` HTTP/1.1, WebSocket, persistence, reaper, and reset hook.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use vapor_core::RoutingPolicy;
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, AcquireLeaseRequest, BasisPoints,
    ClaimResetResponse, ClaimResetStatus, EmitEventRequest, HandoffReceipt, HostId,
    ImportAccountsResponse, Lease, LeaseToken, ModelTier, PluginInfo, PoolEvent, PoolSnapshot,
    ProviderKind, QuotaWindow, RemoveAccountConflict, RemoveAccountResponse, SessionId, SwapEpoch,
    UsageSnapshot,
};
use vapord::http::{
    HealthResponse, ReleaseLeaseRequest, ReleaseLeaseResponse, RenewLeaseRequest,
    RenewLeaseResponse, serve_tcp,
};
use vapord::plugins::PluginRegistry;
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
        id: AccountId(id.to_string()),
        label: id.to_string(),
        provider,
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
    assert_eq!(health.version, "0.1.0");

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
    assert_eq!(entries, vec!["pool.json"]);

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
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0].name, "echo-plugin");
    assert_eq!(plugins[0].events, vec!["session_ended".to_string()]);
    assert!(plugins[0].enabled);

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
