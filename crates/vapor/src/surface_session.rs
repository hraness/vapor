//! Packaged helper transport shared with the native clients. The terminal never loads TLS or UniFFI.
use crate::client::{DaemonEndpoint, HttpResponse};
use std::{io, path::PathBuf, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};

const RESPONSE_LIMIT: u64 = 8 * 1024 * 1024;
// A JSON string inside a wire frame can be larger than its decoded HTTP response.
const FRAME_LIMIT: u64 = RESPONSE_LIMIT + 4096;

pub(crate) fn installed_helper() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let mut dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("invalid installation directory"))?;
    if cfg!(debug_assertions) && dir.ends_with("deps") {
        dir = dir
            .parent()
            .ok_or_else(|| io::Error::other("invalid test directory"))?;
    }
    Ok(dir.join("vapor-plugin-host"))
}

async fn launch(
    ep: &DaemonEndpoint,
    bearer: Option<&str>,
    resource: Option<&str>,
) -> io::Result<Child> {
    let (endpoint, relay) = ep.surface_target()?;
    let mut config = serde_json::to_vec(
        &serde_json::json!({"endpoint":endpoint,"relay":relay,"bearer":bearer}),
    )?;
    config.push(b'\n');
    if config.len() > 32 * 1024 {
        return Err(io::Error::other("surface target is too large"));
    }
    let mut child = Command::new(installed_helper()?)
        .arg("--surface-session")
        .args(resource)
        .env_clear()
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(&config)
        .await?;
    Ok(child)
}

pub(crate) enum ReadFailure {
    Unavailable(String),
    Invalid(String),
}
impl ReadFailure {
    pub(crate) fn message(self) -> String {
        match self {
            Self::Unavailable(message) | Self::Invalid(message) => message,
        }
    }
}

/// A missing pre-session helper can use the legacy transport. A completed HTTP status is authoritative.
pub(crate) async fn fetch(
    ep: &DaemonEndpoint,
    bearer: Option<&str>,
    resource: &str,
) -> Result<Option<HttpResponse>, ReadFailure> {
    use ReadFailure::{Invalid, Unavailable};
    let mut child = match launch(ep, bearer, Some(resource)).await {
        Ok(child) => child,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Invalid(format!("cannot start surface session: {e}"))),
    };
    drop(child.stdin.take());
    let mut reader = child.stdout.take().expect("piped stdout");
    tokio::time::timeout(Duration::from_secs(18), async {
        let status = reader
            .read_u16()
            .await
            .map_err(|_| Invalid("surface helper closed unexpectedly".into()))?;
        let mut body = Vec::new();
        reader
            .take(RESPONSE_LIMIT + 1)
            .read_to_end(&mut body)
            .await
            .map_err(|e| Invalid(e.to_string()))?;
        if body.len() as u64 > RESPONSE_LIMIT {
            return Err(Invalid("surface response too large".into()));
        }
        if !child
            .wait()
            .await
            .map_err(|e| Invalid(e.to_string()))?
            .success()
        {
            return Err(Invalid("surface response interrupted".into()));
        }
        match status {
            0 => Err(Unavailable("surface endpoint is unavailable".into())),
            100..=599 => Ok(Some(HttpResponse { status, body })),
            _ => Err(Invalid("invalid surface request or connection".into())),
        }
    })
    .await
    .map_err(|_| Invalid("surface helper timed out".into()))?
}

pub struct SurfaceFeed {
    frames: mpsc::Receiver<Vec<u8>>,
    projection: vapor_tui::surface_feed::SurfaceProjection,
    showing_fallback: bool,
    controls: watch::Sender<u64>,
    reader: tokio::task::JoinHandle<()>,
}

impl SurfaceFeed {
    pub(crate) async fn open(ep: &DaemonEndpoint, bearer: Option<&str>) -> io::Result<Self> {
        let mut child = launch(ep, bearer, None).await?;
        let mut output = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut input = child.stdin.take().expect("piped stdin");
        let (frames, rx) = mpsc::channel(8);
        let (controls, mut refresh) = watch::channel(0u64);
        let reader = tokio::spawn(async move {
            let mut line = Vec::new();
            loop {
                if line.len() as u64 > FRAME_LIMIT {
                    break;
                }
                let mut bounded = (&mut output).take(FRAME_LIMIT + 1 - line.len() as u64);
                tokio::select! {
                    _ = frames.closed() => break,
                    control = refresh.changed() => {
                        let request = *refresh.borrow_and_update();
                        if control.is_err() || input.write_all(format!("refresh {request}\n").as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    read = bounded.read_until(b'\n', &mut line) => {
                        if !matches!(read, Ok(n) if n > 0) || line.last() != Some(&b'\n') || line.len() as u64 > FRAME_LIMIT {
                            break;
                        }
                        if frames.send(std::mem::take(&mut line)).await.is_err() {
                            break;
                        }
                    }
                }
            }
            drop(input);
            drop(output);
            if tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
        });
        Ok(Self {
            frames: rx,
            projection: Default::default(),
            showing_fallback: false,
            controls,
            reader,
        })
    }
    fn refresh(&self) -> u64 {
        let mut request = 0;
        self.controls.send_modify(|current| {
            *current = current.saturating_add(1);
            request = *current;
        });
        request
    }

    pub fn after_mutation(&mut self) {
        let request = self.refresh();
        self.projection.after_mutation(request);
    }

    pub fn drain(
        &mut self,
        state: &mut vapor_tui::TuiState,
        client: &crate::client::VaporClient,
    ) -> FeedStatus {
        use vapor_tui::surface_feed::SurfaceUpdate;
        for _ in 0..8 {
            let frame = match self.frames.try_recv() {
                Ok(frame) => frame,
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => return FeedStatus::Unavailable,
            };
            match self.projection.receive(state, &frame) {
                Ok(SurfaceUpdate::Refresh) => {
                    self.refresh();
                }
                Ok(SurfaceUpdate::Offline)
                    if !self.showing_fallback && client.allows_standalone_view() =>
                {
                    if let Some(snap) = client.standalone_snapshot() {
                        state.update_snapshot(snap);
                        self.showing_fallback = true;
                    }
                }
                Ok(SurfaceUpdate::Snapshot) => self.showing_fallback = false,
                Ok(SurfaceUpdate::Denied) => {
                    self.frames.close();
                    return FeedStatus::Denied;
                }
                Ok(_) => {}
                Err(err) => state.status_message = Some(err),
            }
        }
        FeedStatus::Active
    }
    pub async fn stop(self) {
        drop(self.frames);
        drop(self.controls);
        let _ = self.reader.await;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FeedStatus {
    Active,
    Unavailable,
    Denied,
}
