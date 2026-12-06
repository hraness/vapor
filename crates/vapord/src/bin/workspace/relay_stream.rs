//! The outbound relay's byte transport. WebSocket framing, authorization, RPC
//! dispatch and lifecycle stay with vapord; this process only establishes TLS.
use std::io::{BufRead, Read};
use tokio::io::{AsyncWriteExt, copy};

pub(super) fn run() -> Result<(), String> {
    let mut origin = String::new();
    std::io::stdin()
        .lock()
        .take(2049)
        .read_line(&mut origin)
        .map_err(|e| e.to_string())?;
    let origin = origin.trim_end();
    if origin.len() > 2048 {
        return Err("invalid relay origin".into());
    }
    let validated = vapord::relay::http_to_ws_origin(origin)?;
    let uri: hyper::Uri = validated.parse().map_err(|_| "invalid relay origin")?;
    if uri.scheme_str() != Some("wss") {
        return Err("TLS origin required".into());
    }
    let host = uri
        .host()
        .ok_or("missing relay host")?
        .trim_matches(['[', ']']);
    let name =
        rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|e| e.to_string())?;
    vapord::relay::install_tls_provider();
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let result = runtime
        .block_on(async {
            let socket =
                tokio::net::TcpStream::connect((host, uri.port_u16().unwrap_or(443))).await?;
            let stream = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config))
                .connect(name, socket)
                .await?;
            let (mut rx, mut tx) = tokio::io::split(stream);
            let (mut input, mut output) = (tokio::io::stdin(), tokio::io::stdout());
            // Signal that stdin is ready for the WebSocket handshake. No application
            // bytes are sent before the blocking origin read has relinquished stdin.
            output.write_all(&[1]).await?;
            output.flush().await?;
            tokio::select! {
                result=copy(&mut input,&mut tx)=>{result?;tx.shutdown().await?;},
                result=copy(&mut rx,&mut output)=>{result?;output.flush().await?;},
            }
            Ok::<_, std::io::Error>(())
        })
        .map_err(|e| e.to_string());
    runtime.shutdown_background();
    result
}
