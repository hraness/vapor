//! `vapord` — lightweight Vapor pool coordinator daemon.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use vapor_core::RoutingPolicy;
use vapor_proto::HostId;
use vapord::http::serve_tcp_with_auth_and_shutdown;
#[cfg(unix)]
use vapord::http::serve_unix_with_auth_and_shutdown;
use vapord::plugins::PluginRegistry;
use vapord::relay::{
    DEFAULT_RELAY_URL, RelayConfig, load_cloud_config, load_or_create_host_id, run_relay_agent,
};
use vapord::rex_client::CliRexClient;
use vapord::state::{DaemonState, local_hostname};

const DEFAULT_LISTEN: &str = "127.0.0.1:7845";
const DEFAULT_REAPER_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_PROBE_INTERVAL_SECS: u64 = 180;
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
struct CliConfig {
    listen: Option<SocketAddr>,
    socket: Option<PathBuf>,
    state: Option<PathBuf>,
    reset_hook: Option<String>,
    plugins_dir: Option<PathBuf>,
    probe_interval_secs: Option<u64>,
    auth_token: Option<String>,
    relay: bool,
    sync: bool,
    relay_url: Option<String>,
    relay_token: Option<String>,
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
            "--auth-token" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--auth-token requires a <token> argument".to_string())?;
                cfg.auth_token = Some(val);
            }
            "--sync" => {
                cfg.sync = true;
                cfg.relay = true;
            }
            "--relay" => {
                cfg.relay = true;
            }
            "--relay-url" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--relay-url requires a <url> argument".to_string())?;
                cfg.relay_url = Some(val);
            }
            "--relay-token" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--relay-token requires a <token> argument".to_string())?;
                cfg.relay_token = Some(val);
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
             --auth-token <token>          Require Authorization: Bearer <token> on /v1/* endpoints (env: VAPOR_AUTH_TOKEN)\n    \
             --relay                       Connect outbound to Vapor Cloud Relay (auto-reads ~/.config/vapor/cloud.json)\n    \
             --sync                        Replicate local tasks and Forum data to your linked Pro account\n    \
             --relay-url <url>             Cloud Relay base URL (env: VAPOR_RELAY_URL, default: {DEFAULT_RELAY_URL})\n    \
             --relay-token <token>         Cloud Relay Bearer token (env: VAPOR_RELAY_TOKEN)\n    \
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
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is required for stable host identity".to_string())?;
    let install_host_id = load_or_create_host_id(&home)
        .map_err(|err| format!("failed to initialize host identity: {err}"))?;
    let listen_addr = match (cfg.listen, &cfg.socket) {
        (Some(addr), _) => Some(addr),
        (None, None) => Some(
            DEFAULT_LISTEN
                .parse::<SocketAddr>()
                .expect("default listen addr is valid"),
        ),
        (None, Some(_)) => None,
    };

    let auth_token = cfg
        .auth_token
        .or_else(|| std::env::var("VAPOR_AUTH_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if listen_addr.is_some_and(|addr| !addr.ip().is_loopback()) && auth_token.is_none() {
        return Err("non-loopback listeners require VAPOR_AUTH_TOKEN or --auth-token".to_string());
    }

    let env_relay_url = std::env::var("VAPOR_RELAY_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_relay_token = std::env::var("VAPOR_RELAY_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let relay_requested = cfg.relay
        || cfg.relay_token.is_some()
        || env_relay_token.is_some()
        || cfg.relay_url.is_some();

    let cloud_cfg = if relay_requested {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .and_then(|home| load_cloud_config(&home))
    } else {
        None
    };

    let relay_config = if relay_requested {
        let relay_url = cfg
            .relay_url
            .or(env_relay_url)
            .or_else(|| cloud_cfg.as_ref().map(|c| c.relay_url.clone()))
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_RELAY_URL.to_string());
        let origin = vapord::relay::http_to_ws_origin(&relay_url)?;
        let token = cfg
            .relay_token
            .or(env_relay_token)
            .or_else(|| {
                cloud_cfg
                    .as_ref()
                    .filter(|saved| {
                        vapord::relay::http_to_ws_origin(&saved.relay_url)
                            .ok()
                            .as_ref()
                            == Some(&origin)
                    })
                    .map(|c| c.token.clone())
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        match token {
            Some(token) => {
                let host_name = local_hostname();
                let host_id = std::env::var("VAPOR_HOST_ID")
                    .ok()
                    .or_else(|| cloud_cfg.as_ref().and_then(|c| c.host_id.clone()))
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| install_host_id.0.clone());
                if host_id != install_host_id.0 {
                    return Err("linked cloud identity does not match this installation; run `vapor login` again".to_string());
                }
                Some(RelayConfig {
                    relay_url,
                    token,
                    host_id,
                    host_name,
                })
            }
            None => {
                return Err(
                    "vapord: --relay enabled but no token found in --relay-token, VAPOR_RELAY_TOKEN, \
                     or a matching ~/.config/vapor/cloud.json; run `vapor login` to link this host".to_string()
                );
            }
        }
    } else {
        None
    };

    let mut state = DaemonState::load_for_host(
        RoutingPolicy::default(),
        cfg.state,
        cfg.reset_hook,
        install_host_id.clone(),
    )
    .map_err(|err| format!("failed to initialize daemon state: {err}"))?;

    if let Some(ref relay) = relay_config {
        state = state.with_host_id(HostId(relay.host_id.clone()));
    }
    vapord::plugin_host::set_local_directory(
        cfg.plugins_dir
            .clone()
            .unwrap_or_else(|| vapord::plugins::default_plugins_dir(&home)),
    );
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

    // Plugins are told where to reach this daemon, whichever address it listens on.
    state.plugins().set_daemon_url(
        custom_daemon_url
            .clone()
            .unwrap_or_else(|| format!("http://{DEFAULT_LISTEN}")),
    );
    if let Some(url) = custom_daemon_url {
        state = state.with_rex_client(Arc::new(CliRexClient::new().with_daemon_url(url)));
    }

    // Sessions that ended with a machine restart left tasks whose process ids now belong
    // to other programs; settle those before anything reads the task list.
    if let Err(err) = state.reap_reused_pids().await {
        eprintln!("vapord: failed to settle tasks left over from before a restart: {err}");
    }
    let reaper = state.spawn_reaper(DEFAULT_REAPER_INTERVAL);
    let probe_interval_secs = cfg
        .probe_interval_secs
        .unwrap_or(DEFAULT_PROBE_INTERVAL_SECS);
    if probe_interval_secs > 0 {
        let initial_probe_state = state.clone();
        vapord::spawn_background(async move {
            if let Err(err) = initial_probe_state.probe_local_usage().await {
                eprintln!("vapord: initial background usage probe failed: {err}");
            }
        });
    }
    let prober = (probe_interval_secs > 0)
        .then(|| state.spawn_prober(Duration::from_secs(probe_interval_secs)));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    #[cfg(target_os = "macos")]
    let embedding_index = vapord::spawn_background(vapord::index_local_embeddings(
        state.clone(),
        shutdown_rx.clone(),
    ));

    let mut server_handles = Vec::new();

    if let Some((listener, local_addr)) = tcp_bound {
        eprintln!("vapord {VERSION} listening on http://{local_addr}");

        let state_clone = state.clone();
        let token_clone = auth_token.clone();
        let mut rx = shutdown_rx.clone();
        server_handles.push(vapord::spawn_background(async move {
            serve_tcp_with_auth_and_shutdown(listener, state_clone, token_clone, async move {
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
        let token_clone = auth_token.clone();
        let mut rx = shutdown_rx.clone();
        server_handles.push(vapord::spawn_background(async move {
            serve_unix_with_auth_and_shutdown(listener, state_clone, token_clone, async move {
                let _ = rx.changed().await;
            })
            .await
        }));
        Some(socket_path)
    } else {
        None
    };

    let sync_handle = if cfg.sync {
        Some(vapord::spawn_background(vapord::sync::run(
            relay_config.clone().ok_or("sync requires a linked relay")?,
            state.clone(),
            shutdown_rx.clone(),
        )))
    } else {
        None
    };

    let relay_handle = relay_config.map(|relay_cfg| {
        let state_clone = state.clone();
        let rx = shutdown_rx.clone();
        vapord::spawn_background(async move {
            run_relay_agent(relay_cfg, state_clone, rx).await;
        })
    });

    shutdown_signal().await;
    eprintln!("vapord shutting down...");
    let _ = shutdown_tx.send(true);
    #[cfg(target_os = "macos")]
    embedding_index.abort();
    reaper.abort();
    if let Some(prober) = prober {
        prober.abort();
    }
    if let Some(sync) = sync_handle {
        let _ = sync.await;
    }
    if let Some(relay) = relay_handle {
        let _ = tokio::time::timeout(Duration::from_secs(2), relay).await;
    }

    for handle in server_handles {
        match handle.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => eprintln!("vapord server error: {err}"),
            Err(err) => eprintln!("vapord server task panicked: {err}"),
        }
    }

    if let Err(err) = state.persist_tasks().await {
        eprintln!("vapord: failed to persist task state: {err}");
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
