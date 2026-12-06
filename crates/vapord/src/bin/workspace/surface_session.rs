//! Private pipe protocol for the packaged CLI. Bearers never enter argv or the environment.
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use vapor_app_core::{SurfaceSession, surface_request};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    endpoint: String,
    relay: bool,
    bearer: Option<String>,
}

#[tokio::main(flavor = "current_thread")]
pub async fn run(resource: Option<&str>) -> Result<(), String> {
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut config = Vec::new();
    (&mut stdin)
        .take(32 * 1024 + 1)
        .read_until(b'\n', &mut config)
        .await
        .map_err(|e| e.to_string())?;
    if config.len() > 32 * 1024 || config.last() != Some(&b'\n') {
        return Err("invalid surface target".into());
    }
    let Target {
        endpoint,
        relay,
        bearer,
    } = serde_json::from_slice(&config).map_err(|_| "invalid surface target")?;
    drop(config);
    let mut out = tokio::io::stdout();
    if let Some(resource) = resource {
        let path = match resource {
            "tasks" => "/v1/tasks",
            "snapshot" => "/v1/snapshot",
            _ => return Err("unsupported surface resource".into()),
        };
        let response = match surface_request(
            endpoint,
            relay,
            bearer,
            "GET".into(),
            path.into(),
            Vec::new(),
            8 * 1024 * 1024,
        )
        .await
        {
            Ok(response) => response,
            // Values below 100 are private pipe statuses, distinct from every HTTP reply.
            Err(vapor_app_core::bindings::SurfaceError::Unavailable { .. }) => {
                return out.write_u16(0).await.map_err(|e| e.to_string());
            }
            Err(_) => return out.write_u16(1).await.map_err(|e| e.to_string()),
        };
        out.write_u16(response.status)
            .await
            .map_err(|e| e.to_string())?;
        return out
            .write_all(&response.body)
            .await
            .map_err(|e| e.to_string());
    }
    let session = SurfaceSession::open(endpoint, relay, bearer).map_err(|e| e.to_string())?;
    let mut command = Vec::new();
    let result = loop {
        if command.len() >= 32 {
            break Err("invalid surface control".into());
        }
        let mut bounded = (&mut stdin).take(32 - command.len() as u64);
        tokio::select! {
            read = bounded.read_until(b'\n', &mut command) => {
                match (read, command.as_slice()) {
                    (Ok(0), _) | (Ok(_), b"stop\n") => break Ok(()),
                    (Ok(_), bytes) => {
                        let request = bytes.strip_prefix(b"refresh ").and_then(|s| s.strip_suffix(b"\n"))
                            .and_then(|s| std::str::from_utf8(s).ok()).and_then(|s| s.parse::<u64>().ok())
                            .ok_or("invalid surface control")?;
                        let generation = session.refresh();
                        let ack = format!("{{\"kind\":\"refresh_ack\",\"request\":{request},\"refresh_generation\":{generation}}}\n");
                        out.write_all(ack.as_bytes()).await.map_err(|e| e.to_string())?;
                        out.flush().await.map_err(|e| e.to_string())?;
                    },
                    _ => break Err("invalid surface control".into()),
                }
                command.clear();
            }
            frame = session.next_message() => {
                let Some(frame) = frame else { break Ok(()); };
                if out.write_all(frame.as_bytes()).await.is_err()
                    || out.write_all(b"\n").await.is_err()
                    || out.flush().await.is_err()
                {
                    break Err("surface output disconnected".into());
                }
            }
        }
    };
    session.stop();
    result
}
