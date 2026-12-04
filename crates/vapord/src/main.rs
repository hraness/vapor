//! `vapord` — lightweight Vapor pool coordinator daemon.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use vapor_core::RoutingPolicy;
use vapord::http::serve_tcp_with_shutdown;
#[cfg(unix)]
use vapord::http::serve_unix_with_shutdown;
use vapord::plugins::PluginRegistry;
use vapord::rex_client::CliRexClient;
use vapord::state::DaemonState;

const DEFAULT_LISTEN: &str = "127.0.0.1:7845";
const DEFAULT_REAPER_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_PROBE_INTERVAL_SECS: u64 = 900;
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Default)]
struct CliConfig {
    listen: Option<SocketAddr>,
    socket: Option<PathBuf>,
    state: Option<PathBuf>,
    reset_hook: Option<String>,
    plugins_dir: Option<PathBuf>,
    probe_interval_secs: Option<u64>,
    show_help: bool,
    show_version: bool,
}

fn parse_args<I>(args: I) -> Result<CliConfig, String>
where
    I: IntoIterator<Item = String>,
{
    let mut cfg = CliConfig::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => cfg.show_help = true,
            "--version" | "-V" => cfg.show_version = true,
            "--listen" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--listen requires an <addr> argument".to_string())?;
                let addr = val
                    .parse::<SocketAddr>()
                    .map_err(|err| format!("invalid --listen address '{val}': {err}"))?;
                cfg.listen = Some(addr);
            }
            "--socket" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--socket requires a <path> argument".to_string())?;
                cfg.socket = Some(PathBuf::from(val));
            }
            "--state" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--state requires a <path> argument".to_string())?;
                cfg.state = Some(PathBuf::from(val));
            }
            "--reset-hook" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--reset-hook requires a <cmd> argument".to_string())?;
                cfg.reset_hook = Some(val);
            }
            "--plugins-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--plugins-dir requires a <path> argument".to_string())?;
                cfg.plugins_dir = Some(PathBuf::from(val));
            }
            "--probe-interval-secs" => {
                let val = iter.next().ok_or_else(|| {
                    "--probe-interval-secs requires a <secs> argument".to_string()
                })?;
                let secs = val
                    .parse::<u64>()
                    .map_err(|err| format!("invalid --probe-interval-secs '{val}': {err}"))?;
                cfg.probe_interval_secs = Some(secs);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }
    Ok(cfg)
}

fn print_help() {
    println!(
        "vapord {VERSION} - Vapor pool coordinator daemon\n\n\
         USAGE:\n    \
             vapord [OPTIONS]\n\n\
         OPTIONS:\n    \
             --listen <addr>      TCP bind address (default: {DEFAULT_LISTEN} when --socket is not set)\n    \
             --socket <path>      Unix domain socket path\n    \
             --state <path>                Optional JSON file for atomic pool persistence (e.g. pool.json)\n    \
             --reset-hook <cmd>            Shell command spawned on ResetEligible events\n    \
             --plugins-dir <path>          Directory containing lifecycle plugin manifests\n    \
             --probe-interval-secs <secs>  Background usage probe interval in seconds (default: {DEFAULT_PROBE_INTERVAL_SECS}, 0 disables)\n    \
             -h, --help                    Print help\n    \
             -V, --version                 Print version"
    );
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

async fn run(cfg: CliConfig) -> Result<(), String> {
    let listen_addr = match (cfg.listen, &cfg.socket) {
        (Some(addr), _) => Some(addr),
        (None, None) => Some(
            DEFAULT_LISTEN
                .parse::<SocketAddr>()
                .expect("default listen addr is valid"),
        ),
        (None, Some(_)) => None,
    };

    let mut state = DaemonState::load_or_new(RoutingPolicy::default(), cfg.state, cfg.reset_hook)
        .map_err(|err| format!("failed to initialize daemon state: {err}"))?;
    if let Some(plugins_dir) = cfg.plugins_dir {
        state = state.with_plugins(PluginRegistry::load_from_dir(&plugins_dir));
    }

    let tcp_bound = if let Some(addr) = listen_addr {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|err| format!("failed to bind TCP {addr}: {err}"))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| format!("failed to read local TCP addr: {err}"))?;
        Some((listener, local_addr))
    } else {
        None
    };

    #[cfg(unix)]
    let unix_bound = if let Some(socket_path) = cfg.socket {
        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create socket parent directory {}: {err}",
                    parent.display()
                )
            })?;
        }
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }
        let listener = tokio::net::UnixListener::bind(&socket_path).map_err(|err| {
            format!(
                "failed to bind Unix socket {}: {err}",
                socket_path.display()
            )
        })?;
        Some((listener, socket_path))
    } else {
        None
    };

    #[cfg(not(unix))]
    if cfg.socket.is_some() {
        return Err("--socket is only supported on Unix platforms".to_string());
    }

    // Pass VAPOR_DAEMON_URL to Rex-spawned panes whenever vapord is bound to a non-default
    // TCP address or a Unix domain socket.
    #[cfg(unix)]
    let custom_daemon_url = if let Some((_, ref socket_path)) = unix_bound {
        Some(format!("unix://{}", socket_path.display()))
    } else if let Some((_, local_addr)) = tcp_bound {
        (local_addr.to_string() != DEFAULT_LISTEN).then(|| format!("http://{local_addr}"))
    } else {
        None
    };
    #[cfg(not(unix))]
    let custom_daemon_url = tcp_bound.as_ref().and_then(|(_, local_addr)| {
        (local_addr.to_string() != DEFAULT_LISTEN).then(|| format!("http://{local_addr}"))
    });

    if let Some(url) = custom_daemon_url {
        state = state.with_rex_client(Arc::new(CliRexClient::new().with_daemon_url(url)));
    }

    let reaper = state.spawn_reaper(DEFAULT_REAPER_INTERVAL);
    let probe_interval_secs = cfg
        .probe_interval_secs
        .unwrap_or(DEFAULT_PROBE_INTERVAL_SECS);
    let prober = (probe_interval_secs > 0)
        .then(|| state.spawn_prober(Duration::from_secs(probe_interval_secs)));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let mut server_handles = Vec::new();

    if let Some((listener, local_addr)) = tcp_bound {
        eprintln!("vapord {VERSION} listening on http://{local_addr}");

        let state_clone = state.clone();
        let mut rx = shutdown_rx.clone();
        server_handles.push(tokio::spawn(async move {
            serve_tcp_with_shutdown(listener, state_clone, async move {
                let _ = rx.changed().await;
            })
            .await
        }));
    }

    #[cfg(unix)]
    let socket_cleanup_path = if let Some((listener, socket_path)) = unix_bound {
        eprintln!(
            "vapord {VERSION} listening on unix://{}",
            socket_path.display()
        );

        let state_clone = state.clone();
        let mut rx = shutdown_rx.clone();
        server_handles.push(tokio::spawn(async move {
            serve_unix_with_shutdown(listener, state_clone, async move {
                let _ = rx.changed().await;
            })
            .await
        }));
        Some(socket_path)
    } else {
        None
    };

    shutdown_signal().await;
    eprintln!("vapord shutting down...");
    let _ = shutdown_tx.send(true);
    reaper.abort();
    if let Some(prober) = prober {
        prober.abort();
    }

    for handle in server_handles {
        match handle.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => eprintln!("vapord server error: {err}"),
            Err(err) => eprintln!("vapord server task panicked: {err}"),
        }
    }

    if let Err(err) = state.persist().await {
        eprintln!("vapord: failed to persist state on shutdown: {err}");
    }

    #[cfg(unix)]
    if let Some(path) = socket_cleanup_path {
        let _ = std::fs::remove_file(path);
    }

    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let cfg = match parse_args(std::env::args().skip(1)) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}\nRun `vapord --help` for usage.");
            return ExitCode::from(2);
        }
    };

    if cfg.show_help {
        print_help();
        return ExitCode::SUCCESS;
    }

    if cfg.show_version {
        println!("vapord {VERSION}");
        return ExitCode::SUCCESS;
    }

    if let Err(err) = run(cfg).await {
        eprintln!("vapord: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
