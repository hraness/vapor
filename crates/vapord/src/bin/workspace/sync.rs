//! Opt-in account-scoped SQLite replication. Every HTTP exchange is bounded and
//! the outbox is acknowledged only after the relay confirms the batch committed.
use axum::body::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use vapor_proto::{SyncPullResponse, SyncPushRequest, SyncPushResponse};
use vapor_store::VaporStore;
#[cfg(test)]
use vapord::relay::RelayConfig;
use vapord::{
    DaemonState,
    sync::{Job, Reply},
};

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

struct Transport {
    uri: hyper::Uri,
    tls: Arc<rustls::ClientConfig>,
    token: String,
}
impl Transport {
    fn new(origin: &str, token: &str) -> Result<Self, String> {
        let uri: hyper::Uri = origin
            .trim_end_matches('/')
            .parse()
            .map_err(|_| "invalid relay origin")?;
        let host = uri.host().ok_or("missing relay host")?;
        if uri.path() != "/" && !uri.path().is_empty()
            || uri.query().is_some()
            || uri.authority().is_some_and(|a| a.as_str().contains('@'))
        {
            return Err("expected a relay origin".into());
        }
        if uri.scheme_str() != Some("https")
            && !(uri.scheme_str() == Some("http")
                && host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback()))
        {
            return Err("sync requires HTTPS or loopback HTTP".into());
        }
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        vapord::relay::install_tls_provider();
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            uri,
            tls: Arc::new(tls),
            token: token.into(),
        })
    }
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Bytes,
        mime: &str,
    ) -> Result<Bytes, String> {
        tokio::time::timeout(Duration::from_secs(20), async {
            let host = self
                .uri
                .host()
                .ok_or("missing host")?
                .trim_matches(['[', ']']);
            let secure = self.uri.scheme_str() == Some("https");
            let stream = tokio::net::TcpStream::connect((
                host,
                self.uri.port_u16().unwrap_or(if secure { 443 } else { 80 }),
            ))
            .await
            .map_err(|e| e.to_string())?;
            let stream: Box<dyn Stream> = if secure {
                let name = rustls::pki_types::ServerName::try_from(host.to_owned())
                    .map_err(|e| e.to_string())?;
                Box::new(
                    tokio_rustls::TlsConnector::from(self.tls.clone())
                        .connect(name, stream)
                        .await
                        .map_err(|e| e.to_string())?,
                )
            } else {
                Box::new(stream)
            };
            let (mut send, conn) = http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|e| e.to_string())?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = hyper::Request::builder()
                .method(method)
                .uri(path)
                .header(
                    "host",
                    self.uri
                        .authority()
                        .ok_or("missing relay authority")?
                        .as_str(),
                )
                .header("authorization", format!("Bearer {}", self.token))
                .header("connection", "close")
                .header("content-type", mime)
                .body(Full::new(body))
                .map_err(|_| "invalid sync request")?;
            let resp = send.send_request(req).await.map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!("relay returned HTTP {}", resp.status().as_u16()));
            }
            Limited::new(resp.into_body(), 8 * 1024 * 1024)
                .collect()
                .await
                .map(|c| c.to_bytes())
                .map_err(|_| "sync response exceeded limit".into())
        })
        .await
        .map_err(|_| "relay sync timeout")?
    }
}

#[derive(Deserialize)]
struct Identity {
    device: Id,
    user: Id,
}
#[derive(Deserialize)]
struct Id {
    id: String,
}
fn icon_digest(value: &serde_json::Value) -> Option<&str> {
    value
        .pointer("/facets/session-art/icon_sha256")?
        .as_str()
        .filter(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}
async fn cycle(
    client: &Transport,
    db: &VaporStore,
    device: &str,
    pull: bool,
) -> Result<Reply, String> {
    let ops = db.pending_outbox_ops(40)?;
    let cursor = db.sync_watermark_seq()?;
    if let Some(last) = ops.last().map(|o| o.local_seq) {
        for sha in ops
            .iter()
            .filter_map(|o| icon_digest(&o.envelope))
            .collect::<std::collections::BTreeSet<_>>()
        {
            if let Some(blob) = db.get_blob(sha)? {
                client
                    .call(
                        "PUT",
                        &format!("/api/relay/v1/blobs/{sha}"),
                        Bytes::from(blob.data),
                        &blob.mime,
                    )
                    .await?;
            }
        }
        let req = SyncPushRequest {
            device_id: device.into(),
            watermark_seq: cursor,
            ops,
        };
        let raw = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
        let data = client
            .call(
                "POST",
                "/api/relay/v1/sync/push",
                Bytes::from(raw),
                "application/json",
            )
            .await?;
        let ack: SyncPushResponse = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
        if ack.rejected_quota {
            return Err("relay sync quota reached".into());
        }
        db.ack_pushed_ops(last)?;
    }
    if pull {
        let mut limit = 40usize;
        let page: SyncPullResponse = loop {
            match client
                .call(
                    "GET",
                    &format!("/api/relay/v1/sync/pull?sinceSeq={cursor}&limit={limit}"),
                    Bytes::new(),
                    "application/json",
                )
                .await
            {
                Ok(data) => break serde_json::from_slice(&data).map_err(|e| e.to_string())?,
                Err(message) if message == "sync response exceeded limit" && limit > 1 => {
                    limit = limit.div_ceil(2);
                }
                Err(message) => return Err(message),
            }
        };
        let mut seq = cursor;
        for ch in &page.changes {
            if ch.server_seq <= seq
                || ch.server_seq > page.head_seq
                || ch.hlc.parse_parts().is_none()
            {
                return Err("invalid ordered sync page".into());
            }
            seq = ch.server_seq;
            if let Some(sha) = icon_digest(&ch.envelope)
                && db.get_blob(sha)?.is_none()
            {
                let blob = client
                    .call(
                        "GET",
                        &format!("/api/relay/v1/blobs/{sha}"),
                        Bytes::new(),
                        "application/octet-stream",
                    )
                    .await?;
                use sha2::{Digest, Sha256};
                if vapor_store::hex_encode(&Sha256::digest(&blob)) != sha {
                    return Err("relay blob failed digest verification".into());
                }
                db.put_blob("image/png", &blob, DaemonState::now_secs())?;
            }
        }
        if !page.changes.is_empty() {
            return Ok(Reply {
                device: device.to_owned(),
                more: seq < page.head_seq,
                changes: page.changes,
            });
        }
    }
    Ok(Reply {
        device: device.to_owned(),
        more: false,
        changes: vec![],
    })
}
pub fn execute(input: &[u8]) -> Result<(), String> {
    let job: Job = serde_json::from_slice(input).map_err(|_| "invalid sync job")?;
    let io = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let result = io.block_on(async {
        let client = Transport::new(&job.origin, &job.token)?;
        let db = VaporStore::open(&job.path, &job.host)?;
        let device = match job.device {
            Some(id) => id,
            None => {
                let raw = client
                    .call(
                        "GET",
                        "/api/device/current",
                        Bytes::new(),
                        "application/json",
                    )
                    .await?;
                let identity: Identity = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                if identity.user.id.is_empty() || identity.device.id.is_empty() {
                    return Err("missing relay identity".into());
                }
                db.bind_sync_account(&client.uri.to_string(), &identity.user.id)?;
                identity.device.id
            }
        };
        cycle(&client, &db, &device, job.pull).await
    });
    serde_json::to_writer(std::io::stdout().lock(), &result).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn test_config(url: String) -> RelayConfig {
        RelayConfig {
            relay_url: url,
            token: "synthetic".into(),
            host_id: "fixture".into(),
            host_name: "fixture".into(),
        }
    }

    #[tokio::test]
    async fn quota_retry_and_sequenced_pull_preserve_pending_local_edits() {
        let state = DaemonState::new(Default::default(), None, None);
        let db = state.vapor_store().unwrap();
        let quota = Arc::new(AtomicBool::new(true));
        let q = quota.clone();
        let routes = Router::new()
            .route("/api/relay/v1/sync/push",post(move |headers:axum::http::HeaderMap, Json(req):Json<SyncPushRequest>| {
                let reject=q.swap(false,Ordering::SeqCst);
                async move {
                    assert_eq!(headers["authorization"],"Bearer synthetic");
                    assert_eq!(req.device_id,"device-1");
                    assert_eq!(req.ops.len(),2);
                    Json(json!({"accepted":if reject {0} else {2},"serverSeq":4,"rejectedQuota":reject}))
                }
            }))
            .route("/api/relay/v1/sync/pull",get(||async {
                Json(json!({"headSeq":4,"watermarkSeq":0,"changes":[{"namespace":"core","table":"core_tasks","pk":"foreign","op":"upsert","serverSeq":4,
                    "hlc":"18000000000000000-0000000000000002","fence":0,"colHlcs":{},"envelope":{
                    "id":"foreign","prompt":"test","project":"test","title":"Remote session","state":"working","cwd":"/tmp","rex_session":"other",
                    "provider":"codex","headline":"remote","created_at_secs":1,"updated_at_secs":2,"pid":42,"host_id":"another-machine"}}]}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let client = Transport::new(&test_config(origin.clone()).relay_url, "synthetic").unwrap();
        db.bind_sync_account(&origin, "owner").unwrap();
        assert!(db.bind_sync_account(&origin, "other").is_err());
        db.forum_post(
            "project",
            None,
            "Discussion",
            "test",
            "synthetic fixture",
            1,
        )
        .unwrap();
        assert!(
            cycle(&client, &db, "device-1", true)
                .await
                .unwrap_err()
                .contains("quota")
        );
        assert_eq!(db.outbox_len().unwrap(), 2);
        assert_eq!(db.sync_watermark_seq().unwrap(), 0);
        let page = cycle(&client, &db, "device-1", true).await.unwrap();
        state.merge_remote_tasks(&db, &page.changes).unwrap();
        assert_eq!(db.outbox_len().unwrap(), 0);
        assert_eq!(db.sync_watermark_seq().unwrap(), 4);
        let task = state.get_task("foreign").unwrap();
        assert_eq!(task.pid, None);
        assert_eq!(task.title, "Remote session");
        assert!(state.focus_task("foreign").await.is_err());
        assert_eq!(Value::from(task.host_id.unwrap().0), "another-machine");
        server.abort();
    }
}
