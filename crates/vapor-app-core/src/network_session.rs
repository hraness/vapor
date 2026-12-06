//! Shared client session for the local daemon and authenticated cloud relay.
#[cfg(test)]
mod tests;
mod transport;
use crate::bindings::SurfaceError;
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use transport::Endpoint;

const MAX_BYTES: usize = 8 * 1024 * 1024;
const HTTP_LIMIT: usize = 24 * 1024 * 1024;
const RESOURCES: [&str; 5] = ["snapshot", "tasks", "projects", "hosts", "health"];

#[derive(uniffi::Record)]
pub struct SurfaceHttpReply {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(uniffi::Record)]
pub struct SurfaceRequestOptions {
    pub response_limit: u32,
    pub timeout_ms: u32,
    pub content_type: Option<String>,
}
impl SurfaceRequestOptions {
    fn json(response_limit: u32) -> Self {
        Self {
            response_limit,
            timeout_ms: 15_000,
            content_type: Some("application/json".into()),
        }
    }
}

/// Dropping the caller's future also drops the owned transport or upgrade.
struct OwnedTask<T>(JoinHandle<T>);
impl<T> Drop for OwnedTask<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn invalid(message: &str) -> SurfaceError {
    SurfaceError::Invalid {
        message: message.into(),
    }
}
fn transport_failure(message: &'static str) -> SurfaceError {
    match message {
        "could not connect to configured host"
        | "local daemon unavailable"
        | "HTTP request timed out" => SurfaceError::Unavailable {
            message: message.into(),
        },
        _ => invalid(message),
    }
}

fn runtime() -> Result<&'static Runtime, SurfaceError> {
    static RUNTIME: OnceLock<Result<Runtime, std::io::Error>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("vapor-session")
                .enable_all()
                .build()
        })
        .as_ref()
        .map_err(|_| invalid("connection runtime unavailable"))
}

async fn on_runtime<F, T>(future: F) -> Result<T, SurfaceError>
where
    F: std::future::Future<Output = Result<T, &'static str>> + Send + 'static,
    T: Send + 'static,
{
    let mut task = OwnedTask(runtime()?.spawn(future));
    (&mut task.0)
        .await
        .map_err(|_| invalid("connection task stopped"))?
        .map_err(transport_failure)
}

#[uniffi::export]
pub async fn surface_request(
    endpoint: String,
    relay: bool,
    bearer: Option<String>,
    method: String,
    path: String,
    body: Vec<u8>,
    response_limit: u32,
) -> Result<SurfaceHttpReply, SurfaceError> {
    surface_request_with_options(
        endpoint,
        relay,
        bearer,
        method,
        path,
        body,
        SurfaceRequestOptions::json(response_limit),
    )
    .await
}

#[uniffi::export]
pub async fn surface_request_with_options(
    endpoint: String,
    relay: bool,
    bearer: Option<String>,
    method: String,
    path: String,
    body: Vec<u8>,
    options: SurfaceRequestOptions,
) -> Result<SurfaceHttpReply, SurfaceError> {
    let endpoint = Endpoint::new(&endpoint, relay, bearer).map_err(invalid)?;
    on_runtime(async move {
        endpoint
            .request_with_options(&method, &path, body, &options)
            .await
    })
    .await
}

/// Same-origin, credentialed replica traffic permits only identity, sync and content-addressed blobs.
pub async fn paired_request(
    endpoint: &str,
    bearer: &str,
    method: &str,
    path: &str,
    body: Vec<u8>,
    content_type: &str,
    response_limit: u32,
) -> Result<SurfaceHttpReply, SurfaceError> {
    let endpoint = Endpoint::new(endpoint, true, Some(bearer.to_owned())).map_err(invalid)?;
    let (method, path, mime) = (method.to_owned(), path.to_owned(), content_type.to_owned());
    on_runtime(async move {
        endpoint
            .paired(&method, &path, body, &mime, response_limit)
            .await
    })
    .await
}

#[derive(uniffi::Object)]
pub struct SurfaceSession {
    endpoint: Arc<Endpoint>,
    stop: watch::Sender<bool>,
    refresh: watch::Sender<u64>,
    authorization: watch::Receiver<u16>,
    messages: Mutex<mpsc::Receiver<String>>,
}

#[uniffi::export]
impl SurfaceSession {
    #[uniffi::constructor]
    pub fn open(
        endpoint: String,
        relay: bool,
        bearer: Option<String>,
    ) -> Result<Arc<Self>, SurfaceError> {
        let endpoint = Arc::new(Endpoint::new(&endpoint, relay, bearer).map_err(invalid)?);
        let (stop, mut cancelled) = watch::channel(false);
        let (refresh, requests) = watch::channel(0);
        let (denial, authorization) = watch::channel(0);
        let (output, messages) = mpsc::channel(4);
        let target = endpoint.clone();
        runtime()?.spawn(async move {
            tokio::select! {
                biased;
                _ = cancelled.changed() => {},
                _ = coordinate(target, relay, requests, output, denial) => {},
            }
        });
        Ok(Arc::new(Self {
            endpoint,
            stop,
            refresh,
            authorization,
            messages: Mutex::new(messages),
        }))
    }

    pub async fn next_message(&self) -> Option<String> {
        let mut stop = self.stop.subscribe();
        if *stop.borrow() {
            return None;
        }
        tokio::select! {
            biased;
            _ = stop.changed() => None,
            next = async { self.messages.lock().await.recv().await } => next,
        }
    }

    pub fn refresh(&self) -> u64 {
        let mut generation = 0;
        self.refresh.send_modify(|v| {
            *v = v.saturating_add(1);
            generation = *v;
        });
        generation
    }
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    pub async fn request(
        &self,
        method: String,
        path: String,
        body: Vec<u8>,
        response_limit: u32,
    ) -> Result<SurfaceHttpReply, SurfaceError> {
        self.request_with_options(
            method,
            path,
            body,
            SurfaceRequestOptions::json(response_limit),
        )
        .await
    }
    pub async fn request_with_options(
        &self,
        method: String,
        path: String,
        body: Vec<u8>,
        options: SurfaceRequestOptions,
    ) -> Result<SurfaceHttpReply, SurfaceError> {
        let target = self.endpoint.clone();
        let mut stop = self.stop.subscribe();
        if *stop.borrow() {
            return Err(invalid("session stopped"));
        }
        let mut authorization = self.authorization.clone();
        let denied_reply = |status| {
            Ok(SurfaceHttpReply {
                status,
                body: Vec::new(),
            })
        };
        let status = *authorization.borrow_and_update();
        if status != 0 {
            return denied_reply(status);
        }
        tokio::select! {
            biased;
            _ = stop.changed() => Err(invalid("session stopped")),
            changed = authorization.changed() => match changed {
                Ok(()) => denied_reply(*authorization.borrow()),
                Err(_) => Err(invalid("session ended")),
            },
            result = on_runtime(async move {
                target.request_with_options(&method, &path, body, &options).await
            }) => result,
        }
    }
}

impl Drop for SurfaceSession {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

struct Delivery {
    sequence: u64,
    sender: mpsc::Sender<String>,
}
impl Delivery {
    async fn publish(&mut self, mut frame: Value) -> Result<(), ()> {
        self.sequence += 1;
        frame["sequence"] = json!(self.sequence);
        self.sender.send(frame.to_string()).await.map_err(|_| ())
    }
}

async fn fetch(
    target: Arc<Endpoint>,
    resource: &'static str,
    started: u64,
    generation: u64,
) -> Value {
    let limit = if resource == "health" {
        64 * 1024
    } else {
        MAX_BYTES as u32
    };
    let result = target
        .request("GET", &format!("/v1/{resource}"), Vec::new(), limit)
        .await;
    let (status, body, failure) = match result {
        Ok(reply) => match serde_json::from_slice::<Value>(&reply.body) {
            Ok(value) => (reply.status, value, None),
            Err(_) if (200..300).contains(&reply.status) => (0, Value::Null, Some("invalid")),
            Err(_) => (reply.status, Value::Null, None),
        },
        Err(message) => {
            let kind = match transport_failure(message) {
                SurfaceError::Unavailable { .. } => "unavailable",
                SurfaceError::Invalid { .. } => "invalid",
            };
            (0, Value::Null, Some(kind))
        }
    };
    json!({"kind":"http","resource":resource,"started_sequence":started,"refresh_generation":generation,"status":status,"body":body,"failure":failure})
}

async fn coordinate(
    target: Arc<Endpoint>,
    relay: bool,
    mut refresh: watch::Receiver<u64>,
    sender: mpsc::Sender<String>,
    denial: watch::Sender<u16>,
) -> Result<(), ()> {
    let mut writer = Delivery {
        sender,
        sequence: 0,
    };
    let (events, mut network) = mpsc::channel(2);
    let _socket = OwnedTask(tokio::spawn(socket_loop(target.clone(), events)));
    let mut reads = FuturesUnordered::new();
    let mut pending = true;
    let mut connected = false;
    let poll = Duration::from_secs(if relay { 60 } else { 10 });
    let mut fallback = tokio::time::interval_at(Instant::now() + poll, poll);
    fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if pending && reads.is_empty() {
            pending = false;
            let generation = *refresh.borrow_and_update();
            for resource in RESOURCES {
                reads.push(fetch(target.clone(), resource, writer.sequence, generation));
            }
        }
        tokio::select! {
            message = network.recv(), if !network.is_closed() || !network.is_empty() => {
                if let Some(message) = message {
                    match message["kind"].as_str() {
                        Some("connected") => {
                            connected = true;
                            pending = true;
                        }
                        Some("reconnecting") => {
                            connected = false;
                            let status = message["status"].as_u64().unwrap_or(0) as u16;
                            if relay && matches!(status, 401..=403) {
                                denial.send_replace(status);
                                let generation = *refresh.borrow();
                                writer.publish(json!({"kind":"http","resource":"events","status":status,
                                    "body":null,"started_sequence":writer.sequence,
                                    "refresh_generation":generation})).await?;
                                return Ok(());
                            }
                        }
                        Some("event") if message.pointer("/body/type").and_then(Value::as_str) == Some("snapshot") => pending = true,
                        _ => {}
                    }
                    writer.publish(message).await?;
                }
            }
            Some(response) = reads.next(), if !reads.is_empty() => {
                let status = response["status"].as_u64().unwrap_or(0) as u16;
                if relay && matches!(status, 401..=403) {
                    denial.send_replace(status);
                    writer.publish(response).await?;
                    return Ok(());
                }
                writer.publish(response).await?;
            }
            changed = refresh.changed() => {
                if changed.is_err() { return Ok(()); }
                pending = true;
            }
            _ = fallback.tick(), if !connected => pending = true,
        }
    }
}

async fn socket_loop(target: Arc<Endpoint>, send: mpsc::Sender<Value>) {
    let mut attempt = 0u32;
    loop {
        if send
            .send(json!({"kind":"connecting","attempt":attempt}))
            .await
            .is_err()
        {
            return;
        }
        let began = Instant::now();
        let (status, received) = match target.websocket().await {
            Ok(mut socket) => {
                if send.send(json!({"kind":"connected"})).await.is_err() {
                    return;
                }
                let mut received = false;
                let mut heartbeat = Instant::now() + Duration::from_secs(30);
                let mut awaiting_pong = false;
                loop {
                    tokio::select! {
                        _=tokio::time::sleep_until(heartbeat)=>{
                            if awaiting_pong || !transport::ping(&mut socket).await {break;}
                            awaiting_pong=true;
                            heartbeat=Instant::now()+Duration::from_secs(10);
                        }
                        incoming=socket.next()=>{
                            let bytes=match incoming{
                                Some(Ok(Message::Text(s)))=>s.as_bytes().to_vec(),
                                Some(Ok(Message::Binary(b)))=>b.to_vec(),
                                Some(Ok(Message::Pong(_)))=>{awaiting_pong=false; heartbeat=Instant::now()+Duration::from_secs(30);continue;}
                                Some(Ok(Message::Ping(_)|Message::Frame(_)))=>continue,
                                _=>break,
                            };
                            if let Ok(value)=serde_json::from_slice::<Value>(&bytes)
                                && value.get("type").is_some_and(Value::is_string){
                                received=true;
                                if send.send(json!({"kind":"event","body":value})).await.is_err(){return;}
                            }
                        }
                    }
                }
                (0, received)
            }
            Err(status) => (status, false),
        };
        if received && began.elapsed() >= Duration::from_secs(30) {
            attempt = 0;
        }
        attempt = attempt.saturating_add(1);
        let base = (1000u64 << (attempt - 1).min(5)).min(30_000);
        let jitter = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64
            % 401;
        let delay_ms = base * (800 + jitter) / 1000;
        if send.send(json!({"kind":"reconnecting","attempt":attempt,"status":status,"delay_ms":delay_ms})).await.is_err(){return;}
        if matches!(status, 401..=403) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
}
