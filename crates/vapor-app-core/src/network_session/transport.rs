use futures_util::SinkExt;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderValue};
use hyper::{Method, Request, Uri};
use hyper_util::rt::TokioIo;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{
    Error, Message, client::IntoClientRequest, protocol::WebSocketConfig,
};

use super::{MAX_BYTES, SurfaceHttpReply};

pub(super) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
pub(super) type Socket = WebSocketStream<Box<dyn Stream>>;

enum Address {
    #[cfg(unix)]
    Unix(PathBuf),
    Internet {
        host: String,
        port: u16,
        secure: bool,
    },
}

pub(super) struct Endpoint {
    address: Address,
    authority: String,
    prefix: String,
    authorization: Option<HeaderValue>,
}

fn tls() -> Result<&'static Arc<rustls::ClientConfig>, &'static str> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, &'static str>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            // Use the same pinned TLS provider as the packaged daemon and CLI helper.
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|_| "TLS configuration unavailable")?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Ok(Arc::new(config))
        })
        .as_ref()
        .map_err(|e| *e)
}

impl Endpoint {
    pub(super) fn new(
        raw: &str,
        relay: bool,
        bearer: Option<String>,
    ) -> Result<Self, &'static str> {
        let bearer = bearer.filter(|value| !value.is_empty());
        if relay && bearer.is_none() {
            return Err("relay authentication required");
        }
        let authorization = bearer
            .map(|token| {
                if token.len() > 8192 {
                    return Err("invalid bearer credential");
                }
                let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| "invalid bearer credential")?;
                header.set_sensitive(true);
                Ok(header)
            })
            .transpose()?;
        #[cfg(unix)]
        if let Some(path) = raw.strip_prefix("unix://") {
            if relay
                || !path.starts_with('/')
                || path.contains(['?', '#', '\0'])
                || path.len() > 1024
            {
                return Err("invalid local socket path");
            }
            return Ok(Self {
                address: Address::Unix(path.into()),
                authority: "localhost".into(),
                prefix: String::new(),
                authorization,
            });
        }
        let uri: Uri = raw.parse().map_err(|_| "invalid HTTP origin")?;
        let authority = uri.authority().ok_or("missing HTTP authority")?.as_str();
        if authority.contains('@') || raw.contains('#') || uri.query().is_some() {
            return Err("invalid HTTP origin");
        }
        let secure = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => return Err("expected an HTTP or HTTPS origin"),
        };
        // http::Uri accepts opaque port text and reports None for a port outside u16.
        // An explicitly configured port must never fall back to another credentialed origin.
        let after_host = authority
            .rsplit_once(']')
            .map_or(authority, |(_, tail)| tail);
        let port = match after_host.split_once(':') {
            Some((_, raw)) if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) => {
                raw.parse::<u16>().map_err(|_| "invalid HTTP origin port")?
            }
            Some(_) => return Err("invalid HTTP origin port"),
            None if secure => 443,
            None => 80,
        };
        let host = uri.host().ok_or("missing host")?.trim_matches(['[', ']']);
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if !secure && !loopback && (relay || authorization.is_some()) {
            return Err("authenticated connections require verified TLS or loopback");
        }
        let prefix = uri.path().trim_end_matches('/');
        if (relay && !matches!(prefix, "" | "/api/relay")) || !safe_path(prefix) {
            return Err("invalid API base path");
        }
        Ok(Self {
            address: Address::Internet {
                host: host.into(),
                port,
                secure,
            },
            authority: authority.into(),
            prefix: if relay && prefix.is_empty() {
                "/api/relay".into()
            } else {
                prefix.into()
            },
            authorization,
        })
    }

    async fn stream(&self) -> Result<Box<dyn Stream>, &'static str> {
        match &self.address {
            #[cfg(unix)]
            Address::Unix(path) => Ok(Box::new(
                tokio::net::UnixStream::connect(path)
                    .await
                    .map_err(|e| match e.kind() {
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::InvalidInput => {
                            "local daemon connection denied"
                        }
                        _ => "local daemon unavailable",
                    })?,
            )),
            Address::Internet { host, port, secure } => {
                let stream = if !secure && host.eq_ignore_ascii_case("localhost") {
                    let addresses = [
                        std::net::SocketAddr::from(([127, 0, 0, 1], *port)),
                        std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, *port)),
                    ];
                    tokio::net::TcpStream::connect(&addresses[..]).await
                } else {
                    tokio::net::TcpStream::connect((host.as_str(), *port)).await
                }
                .map_err(|e| match e.kind() {
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::InvalidInput => {
                        "invalid host or connection denied"
                    }
                    _ => "could not connect to configured host",
                })?;
                if !secure {
                    return Ok(Box::new(stream));
                }
                let name = rustls::pki_types::ServerName::try_from(host.clone())
                    .map_err(|_| "invalid TLS name")?;
                let secured = tokio_rustls::TlsConnector::from(tls()?.clone())
                    .connect(name, stream)
                    .await
                    .map_err(|_| "TLS verification or connection failed")?;
                Ok(Box::new(secured))
            }
        }
    }

    pub(super) async fn request(
        &self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        limit: u32,
    ) -> Result<SurfaceHttpReply, &'static str> {
        self.request_with_options(
            method,
            path,
            body,
            &super::SurfaceRequestOptions::json(limit),
        )
        .await
    }

    pub(super) async fn request_with_options(
        &self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        options: &super::SurfaceRequestOptions,
    ) -> Result<SurfaceHttpReply, &'static str> {
        if !path.starts_with("/v1/")
            || !safe_path(path.split('?').next().unwrap_or_default())
            || path.len() > 8192
            || path.contains('#')
        {
            return Err("invalid API path");
        }
        self.send(method, &format!("{}{path}", self.prefix), body, options)
            .await
    }

    pub(super) async fn paired(
        &self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        content_type: &str,
        limit: u32,
    ) -> Result<SurfaceHttpReply, &'static str> {
        let resource = path.split('?').next().unwrap_or_default();
        let allowed = matches!(
            (method, resource),
            ("GET", "/api/device/current")
                | ("GET", "/api/relay/v1/sync/pull")
                | ("POST", "/api/relay/v1/sync/push")
        ) || matches!(method, "GET" | "PUT")
            && resource
                .strip_prefix("/api/relay/v1/blobs/")
                .is_some_and(|id| {
                    id.len() == 64
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                });
        if !allowed || path.len() > 8192 || path.contains('#') {
            return Err("invalid paired API route");
        }
        self.send(
            method,
            path,
            body,
            &super::SurfaceRequestOptions {
                response_limit: limit,
                timeout_ms: 15_000,
                content_type: Some(content_type.into()),
            },
        )
        .await
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        options: &super::SurfaceRequestOptions,
    ) -> Result<SurfaceHttpReply, &'static str> {
        let limit = options.response_limit;
        if !(1..=180_000).contains(&options.timeout_ms) {
            return Err("invalid HTTP timeout");
        }
        let content_type = options
            .content_type
            .as_deref()
            .unwrap_or("application/octet-stream");
        if content_type.len() > 128
            || !content_type.contains('/')
            || !content_type
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/!#$&^_.+-; =".contains(&b))
        {
            return Err("invalid content type");
        }
        if !matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD")
            || body.len() > super::HTTP_LIMIT
            || limit as usize > super::HTTP_LIMIT
            || limit == 0
        {
            return Err("invalid request or byte limit");
        }
        let method = Method::from_bytes(method.as_bytes()).map_err(|_| "invalid HTTP method")?;
        // Bound simultaneous bodies across sessions and one-shot callers.
        static REQUEST_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(24);
        let _permit = REQUEST_SLOTS
            .try_acquire()
            .map_err(|_| "client request capacity reached")?;
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, self.authority.as_str());
        if !body.is_empty() {
            req = req.header(CONTENT_TYPE, content_type);
        }
        if let Some(auth) = &self.authorization {
            req = req.header(AUTHORIZATION, auth);
        }
        let request = req
            .body(Full::new(Bytes::from(body)))
            .map_err(|_| "invalid HTTP request")?;
        tokio::time::timeout(
            Duration::from_millis(u64::from(options.timeout_ms)),
            async {
                let stream = self.stream().await?;
                let (mut sender, conn) =
                    hyper::client::conn::http1::handshake(TokioIo::new(stream))
                        .await
                        .map_err(|_| "HTTP handshake failed")?;
                let driver = super::OwnedTask(tokio::spawn(conn));
                let response = sender
                    .send_request(request)
                    .await
                    .map_err(|_| "HTTP request failed")?;
                let status = response.status();
                let cap = if status.is_success() {
                    limit as usize
                } else {
                    (limit as usize).min(4096)
                };
                if status.is_success()
                    && response
                        .headers()
                        .get(CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok())
                        .is_some_and(|v| v > cap as u64)
                {
                    return Err("HTTP response exceeds byte limit");
                }
                let mut data = Vec::new();
                let mut body = response.into_body();
                while let Some(frame) = body.frame().await {
                    let frame = frame.map_err(|_| "HTTP response interrupted")?;
                    if let Ok(bytes) = frame.into_data() {
                        let available = cap - data.len();
                        if bytes.len() > available {
                            if status.is_success() {
                                return Err("HTTP response exceeds byte limit");
                            }
                            data.extend_from_slice(&bytes[..available]);
                            break;
                        }
                        data.extend_from_slice(&bytes);
                    }
                }
                drop(driver);
                Ok(SurfaceHttpReply {
                    status: status.as_u16(),
                    body: data,
                })
            },
        )
        .await
        .map_err(|_| "HTTP request timed out")?
    }

    pub(super) async fn websocket(&self) -> Result<Socket, u16> {
        tokio::time::timeout(Duration::from_secs(10), async {
            let stream = self.stream().await.map_err(|_| 0u16)?;
            let mut req = format!("ws://{}{}/v1/events", self.authority, self.prefix)
                .into_client_request()
                .map_err(|_| 0u16)?;
            if let Some(auth) = &self.authorization {
                req.headers_mut().insert(AUTHORIZATION, auth.clone());
            }
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_BYTES))
                .max_frame_size(Some(MAX_BYTES));
            tokio_tungstenite::client_async_with_config(req, stream, Some(config))
                .await
                .map(|(socket, _)| socket)
                .map_err(|e| match e {
                    Error::Http(resp) => resp.status().as_u16(),
                    _ => 0,
                })
        })
        .await
        .unwrap_or(Err(0))
    }
}

pub(super) async fn ping(socket: &mut Socket) -> bool {
    tokio::time::timeout(
        Duration::from_secs(2),
        socket.send(Message::Ping(Bytes::new())),
    )
    .await
    .is_ok_and(|r| r.is_ok())
}

fn safe_path(path: &str) -> bool {
    !path.contains(['\\', '\0'])
        && !path.split('/').any(|part| {
            let decoded = part
                .to_ascii_lowercase()
                .replace("%2e", ".")
                .replace("%2f", "/");
            decoded.split('/').any(|p| matches!(p, "." | "..")) || decoded.contains("%5c")
        })
}
