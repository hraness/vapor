use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use vapor::client::{DAEMON_URL_ENV, DEFAULT_DAEMON_URL, VaporClient};
use vapor::cloud::{
    cloud_status, link_cloud_from_stdin, login_cloud, logout_cloud, unlink_cloud_from_stdin,
};
use vapor::daemon::{
    DEFAULT_LISTEN_ADDR, InstallOptions, install_daemon, restart_daemon, start_daemon,
    status_daemon, stop_daemon, uninstall_daemon,
};
use vapor::doctor::{collect_doctor_report, format_doctor_report};
use vapor::plugin_scaffold::{self, Scaffold};
use vapor::rex::{RexEnv, open_url_via_rex, rex_status_summary};
use vapor::surface_session::FeedStatus;
use vapor::swap::{PtySessionRunner, RunnerConfig};
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, AdoptSessionRequest, AttachTaskRequest,
    ClaimResetStatus, DispatchRequest, HostId, PluginInfo, ProviderKind, TaskState,
};
use vapor_tui::{TuiAction, TuiConfig, run_tui_with_updates};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Trail(Vec<String>),
    Search {
        query: String,
        project: Option<String>,
    },
    IndexMedia {
        path: PathBuf,
        project: Option<String>,
    },
    Help,
    Version,
    Tui {
        override_graphics: Option<bool>,
    },
    RunProvider {
        provider: ProviderKind,
        extra_args: Vec<String>,
    },
    PoolLs,
    PoolAdd {
        id: String,
        provider: ProviderKind,
        label: String,
        config_dir: Option<String>,
        host: Option<String>,
    },
    PoolImport,
    PoolStatus,
    PoolHold {
        account_id: String,
        reason: Option<String>,
    },
    PoolQualify {
        account_id: String,
    },
    PoolUnhold {
        account_id: String,
    },
    PoolRm {
        account_id: String,
        force: bool,
    },
    PoolClaimReset {
        account_id: String,
    },
    DaemonInstall(InstallOptions),
    DaemonStart,
    DaemonRestart,
    DaemonStop,
    DaemonUninstall,
    DaemonStatus,
    Login {
        url: Option<String>,
    },
    Logout,
    CloudStatus,
    CloudLink,
    CloudUnlink,
    PluginLs,
    PluginTest {
        name: String,
    },
    PluginReload,
    PluginBundle(Vec<String>),
    PluginRegistry(String, Option<serde_json::Value>),
    /// Write an editable copy of a built-in into the plugins folder.
    PluginEject {
        builtin: String,
        force: bool,
        dir: Option<PathBuf>,
    },
    /// Scaffold a new plugin in the plugins folder.
    PluginNew {
        name: String,
        scaffold: Scaffold,
        force: bool,
        dir: Option<PathBuf>,
    },
    /// Pin a task's name, or with `title: None` return it to its automatic name.
    TaskRename {
        id: String,
        title: Option<String>,
    },
    RexStatus,
    Dispatch {
        project: Option<String>,
        cwd: Option<String>,
        provider: Option<ProviderKind>,
        host_id: Option<HostId>,
        prompt: String,
    },
    Tasks,
    Doctor {
        json: bool,
    },
}

fn parse_args<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Ok(Command::Tui {
            override_graphics: None,
        });
    };

    match first.as_str() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" | "version" => Ok(Command::Version),
        "tui" => parse_tui_args(iter),
        "trail" => Ok(Command::Trail(iter.collect())),
        "claude" => Ok(Command::RunProvider {
            provider: ProviderKind::Claude,
            extra_args: iter.collect(),
        }),
        "codex" => Ok(Command::RunProvider {
            provider: ProviderKind::Codex,
            extra_args: iter.collect(),
        }),
        "agy" | "antigravity" => Ok(Command::RunProvider {
            provider: ProviderKind::Antigravity,
            extra_args: iter.collect(),
        }),
        "pool" => parse_pool_args(iter),
        "daemon" => parse_daemon_args(iter),
        "plugin" | "plugins" => parse_plugin_args(iter),
        "rex" => parse_rex_args(iter),
        "dispatch" => parse_dispatch_args(iter),
        "tasks" => match iter.next().as_deref() {
            None => Ok(Command::Tasks),
            Some("-h" | "--help") => Ok(Command::Help),
            Some("rename") => parse_task_rename_args(iter),
            Some(flag) => Err(format!("unexpected argument `{flag}` for `vapor tasks`")),
        },
        "search" | "index-media" => {
            let media = first == "index-media";
            let usage = if media {
                "usage: vapor index-media <file> [--project <name>]"
            } else {
                "usage: vapor search <query> [--project <name>]"
            };
            let query = iter.next().filter(|q| !q.trim().is_empty()).ok_or(usage)?;
            let project = match iter.next().as_deref() {
                None => None,
                Some("--project") => Some(iter.next().ok_or("missing project name")?),
                Some(_) => return Err(usage.into()),
            };
            if iter.next().is_some() {
                return Err(usage.into());
            }
            if media {
                Ok(Command::IndexMedia {
                    path: query.into(),
                    project,
                })
            } else {
                Ok(Command::Search { query, project })
            }
        }
        "doctor" => parse_doctor_args(iter),
        "login" => parse_login_args(iter),
        "logout" => {
            if let Some(flag) = iter.next() {
                if matches!(flag.as_str(), "-h" | "--help") {
                    return Ok(Command::Help);
                }
                return Err(format!("unexpected argument `{flag}` for `vapor logout`"));
            }
            Ok(Command::Logout)
        }
        "cloud" => parse_cloud_args(iter),
        other => Err(format!(
            "unknown subcommand `{other}` (run `vapor --help` for usage)"
        )),
    }
}

fn parse_tui_args<I>(iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut override_graphics: Option<bool> = None;
    for flag in iter {
        match flag.as_str() {
            "--no-graphics" => override_graphics = Some(false),
            "--graphics" => override_graphics = Some(true),
            "-h" | "--help" => return Ok(Command::Help),
            other => {
                return Err(format!("unknown flag `{other}` for `vapor tui`"));
            }
        }
    }
    Ok(Command::Tui { override_graphics })
}

fn parse_doctor_args<I>(iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut json = false;
    for flag in iter {
        match flag.as_str() {
            "--json" => json = true,
            "-h" | "--help" => return Ok(Command::Help),
            other => {
                return Err(format!("unknown flag `{other}` for `vapor doctor`"));
            }
        }
    }
    Ok(Command::Doctor { json })
}

fn parse_login_args<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut url: Option<String> = None;
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--url" => {
                url = Some(next_flag_value(&mut iter, "--url")?);
            }
            "-h" | "--help" => return Ok(Command::Help),
            other => {
                return Err(format!("unknown flag `{other}` for `vapor login`"));
            }
        }
    }
    Ok(Command::Login { url })
}

fn parse_cloud_args<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let Some(sub) = iter.next() else {
        return Err("missing `cloud` subcommand (expected: status)".to_string());
    };
    match sub.as_str() {
        "link" => {
            if iter.next().as_deref() != Some("--json-stdin") || iter.next().is_some() {
                return Err(
                    "use `vapor cloud link --json-stdin` with a credential JSON document on stdin"
                        .to_string(),
                );
            }
            Ok(Command::CloudLink)
        }
        "unlink" => {
            if iter.next().as_deref() != Some("--json-stdin") || iter.next().is_some() {
                return Err("use `vapor cloud unlink --json-stdin` with a credential JSON document on stdin".to_string());
            }
            Ok(Command::CloudUnlink)
        }
        "status" => {
            if let Some(flag) = iter.next() {
                if matches!(flag.as_str(), "-h" | "--help") {
                    return Ok(Command::Help);
                }
                return Err(format!(
                    "unexpected argument `{flag}` for `vapor cloud status`"
                ));
            }
            Ok(Command::CloudStatus)
        }
        "-h" | "--help" => Ok(Command::Help),
        other => Err(format!(
            "unknown `cloud` subcommand `{other}` (expected: status)"
        )),
    }
}

fn parse_pool_args<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let Some(sub) = iter.next() else {
        return Err(
            "missing `pool` subcommand (expected: ls, add, import, status, hold, unhold, qualify, rm, claim-reset)"
                .to_string(),
        );
    };

    match sub.as_str() {
        "ls" | "list" => Ok(Command::PoolLs),
        "import" => Ok(Command::PoolImport),
        "status" => Ok(Command::PoolStatus),
        "hold" => {
            let Some(account_id) = iter.next().filter(|v| !v.is_empty()) else {
                return Err("missing `<account-id>` for `vapor pool hold`".to_string());
            };
            if matches!(account_id.as_str(), "-h" | "--help") {
                return Ok(Command::Help);
            }
            let mut reason: Option<String> = None;
            while let Some(flag) = iter.next() {
                match flag.as_str() {
                    "--reason" => {
                        reason = Some(next_flag_value(&mut iter, "--reason")?);
                    }
                    "-h" | "--help" => return Ok(Command::Help),
                    other => {
                        return Err(format!("unknown flag `{other}` for `vapor pool hold`"));
                    }
                }
            }
            Ok(Command::PoolHold { account_id, reason })
        }
        "unhold" | "qualify" => {
            let Some(account_id) = iter.next().filter(|v| !v.is_empty()) else {
                return Err(format!("missing account ID for `vapor pool {sub}`"));
            };
            if matches!(account_id.as_str(), "-h" | "--help") {
                return Ok(Command::Help);
            }
            if let Some(extra) = iter.next() {
                return Err(format!(
                    "unexpected argument `{extra}` for `vapor pool {sub}`"
                ));
            }
            Ok(if sub == "qualify" {
                Command::PoolQualify { account_id }
            } else {
                Command::PoolUnhold { account_id }
            })
        }
        "rm" | "remove" => {
            let mut account_id: Option<String> = None;
            let mut force = false;
            for arg in iter {
                match arg.as_str() {
                    "--force" | "-f" => force = true,
                    "-h" | "--help" => return Ok(Command::Help),
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag `{other}` for `vapor pool rm`"));
                    }
                    other => {
                        if account_id.is_some() {
                            return Err(format!(
                                "unexpected argument `{other}` for `vapor pool rm`"
                            ));
                        }
                        account_id = Some(other.to_string());
                    }
                }
            }
            let account_id = account_id
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "missing `<account-id>` for `vapor pool rm`".to_string())?;
            Ok(Command::PoolRm { account_id, force })
        }
        "claim-reset" => {
            let Some(account_id) = iter.next().filter(|v| !v.is_empty()) else {
                return Err("missing `<account-id>` for `vapor pool claim-reset`".to_string());
            };
            if matches!(account_id.as_str(), "-h" | "--help") {
                return Ok(Command::Help);
            }
            if let Some(extra) = iter.next() {
                return Err(format!(
                    "unexpected argument `{extra}` for `vapor pool claim-reset`"
                ));
            }
            Ok(Command::PoolClaimReset { account_id })
        }
        "add" => {
            let mut id: Option<String> = None;
            let mut provider: Option<ProviderKind> = None;
            let mut label: Option<String> = None;
            let mut config_dir: Option<String> = None;
            let mut host: Option<String> = None;

            while let Some(flag) = iter.next() {
                match flag.as_str() {
                    "--id" => {
                        id = Some(next_flag_value(&mut iter, "--id")?);
                    }
                    "--provider" => {
                        let raw = next_flag_value(&mut iter, "--provider")?;
                        provider = Some(parse_provider(&raw)?);
                    }
                    "--label" => {
                        label = Some(next_flag_value(&mut iter, "--label")?);
                    }
                    "--config-dir" => {
                        config_dir = Some(next_flag_value(&mut iter, "--config-dir")?);
                    }
                    "--host" => {
                        host = Some(next_flag_value(&mut iter, "--host")?);
                    }
                    "-h" | "--help" => return Ok(Command::Help),
                    other => {
                        return Err(format!("unknown flag `{other}` for `vapor pool add`"));
                    }
                }
            }

            let id = id.ok_or_else(|| "missing required flag `--id <id>`".to_string())?;
            let provider = provider.ok_or_else(|| {
                "missing required flag `--provider <claude|codex|agy>`".to_string()
            })?;
            let label =
                label.ok_or_else(|| "missing required flag `--label <label>`".to_string())?;

            Ok(Command::PoolAdd {
                id,
                provider,
                label,
                config_dir,
                host,
            })
        }
        "-h" | "--help" => Ok(Command::Help),
        other => Err(format!(
            "unknown `pool` subcommand `{other}` (expected: ls, add, import, status, hold, unhold, qualify, rm, claim-reset)"
        )),
    }
}

fn parse_daemon_args<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let Some(sub) = iter.next() else {
        return Err(
            "missing `daemon` subcommand (expected: install, start, stop, uninstall, status)"
                .to_string(),
        );
    };

    match sub.as_str() {
        "install" => {
            let mut opts = InstallOptions {
                listen: DEFAULT_LISTEN_ADDR.to_string(),
                state: None,
                force: false,
            };
            while let Some(flag) = iter.next() {
                match flag.as_str() {
                    "--listen" => {
                        opts.listen = next_flag_value(&mut iter, "--listen")?;
                    }
                    "--state" => {
                        opts.state = Some(next_flag_value(&mut iter, "--state")?);
                    }
                    "--force" => {
                        opts.force = true;
                    }
                    "-h" | "--help" => return Ok(Command::Help),
                    other => {
                        return Err(format!("unknown flag `{other}` for `vapor daemon install`"));
                    }
                }
            }
            Ok(Command::DaemonInstall(opts))
        }
        "start" => Ok(Command::DaemonStart),
        "restart" => Ok(Command::DaemonRestart),
        "stop" => Ok(Command::DaemonStop),
        "uninstall" => Ok(Command::DaemonUninstall),
        "status" => Ok(Command::DaemonStatus),
        "-h" | "--help" => Ok(Command::Help),
        other => Err(format!(
            "unknown `daemon` subcommand `{other}` (expected: install, start, restart, stop, uninstall, status)"
        )),
    }
}

/// `vapor tasks rename <id> <title...>` pins a name; `vapor tasks rename <id> --auto`
/// returns the task to its automatic name.
fn parse_task_rename_args<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    const USAGE: &str =
        "usage: vapor tasks rename <id> <title...> | vapor tasks rename <id> --auto";
    let Some(id) = iter.next().filter(|v| !v.is_empty()) else {
        return Err(USAGE.to_string());
    };
    if matches!(id.as_str(), "-h" | "--help") {
        return Ok(Command::Help);
    }
    let rest: Vec<String> = iter.collect();
    if rest.iter().any(|arg| arg == "--auto") {
        if rest.len() > 1 {
            return Err(format!("`--auto` takes no title ({USAGE})"));
        }
        return Ok(Command::TaskRename { id, title: None });
    }
    let title = rest.join(" ");
    if title.trim().is_empty() {
        return Err(format!("missing a title, or `--auto` ({USAGE})"));
    }
    Ok(Command::TaskRename {
        id,
        title: Some(title.trim().to_string()),
    })
}

/// The flags `plugin eject` and `plugin new` share, plus `--capability` / `--events`.
struct ScaffoldFlags {
    positional: Vec<String>,
    force: bool,
    dir: Option<PathBuf>,
    capability: Option<String>,
    events: Option<Vec<String>>,
}

fn parse_scaffold_flags<I>(iter: I, command: &str) -> Result<ScaffoldFlags, String>
where
    I: Iterator<Item = String>,
{
    let mut flags = ScaffoldFlags {
        positional: Vec::new(),
        force: false,
        dir: None,
        capability: None,
        events: None,
    };
    let mut iter = iter.peekable();
    while let Some(arg) = iter.next() {
        let mut value = |flag: &str| {
            iter.next()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("`{flag}` needs a value for `vapor plugin {command}`"))
        };
        match arg.as_str() {
            "--force" => flags.force = true,
            "--dir" => flags.dir = Some(PathBuf::from(value("--dir")?)),
            "--capability" if command == "new" => flags.capability = Some(value("--capability")?),
            "--events" if command == "new" => {
                flags.events = Some(
                    value("--events")?
                        .split(',')
                        .map(|event| event.trim().to_string())
                        .filter(|event| !event.is_empty())
                        .collect(),
                );
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown flag `{other}` for `vapor plugin {command}`"
                ));
            }
            _ => flags.positional.push(arg),
        }
    }
    Ok(flags)
}

fn parse_plugin_args<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    const EXPECTED: &str = "expected: ls, test, reload, new, eject, inspect, install, registry";
    let Some(sub) = iter.next() else {
        return Err(format!("missing `plugin` subcommand ({EXPECTED})"));
    };
    match sub.as_str() {
        "registry" => {
            let args = iter.collect::<Vec<_>>();
            match args.as_slice(){
                [action] if action=="list"=>Ok(Command::PluginRegistry("list".into(),None)),
                [action,id,version,sha] if action=="preview"=>Ok(Command::PluginRegistry(action.clone(),Some(serde_json::json!({"id":id,"version":version,"sha256":sha})))),
                [action,id,version,sha,token,flag] if action=="install" && flag=="--approve" =>Ok(Command::PluginRegistry(action.clone(),Some(serde_json::json!({"id":id,"version":version,"sha256":sha,"approve_permissions":true,"approval_token":token})))),
                _=>Err("usage: vapor plugin registry list | preview <id> <version> <sha256> | install <id> <version> <sha256> <approval-token> --approve".into()),
            }
        }
        "ls" | "list" => Ok(Command::PluginLs),
        "install" | "inspect" => {
            let args = std::iter::once(sub).chain(iter).collect::<Vec<_>>();
            if args.len() < 3 || args.len() > 4 {
                return Err("usage: vapor plugin <inspect|install> <file.vpkg> <publisher-public-key> [--approve]".into());
            }
            Ok(Command::PluginBundle(args))
        }
        "reload" => match iter.next() {
            None => Ok(Command::PluginReload),
            Some(extra) => Err(format!(
                "unexpected argument `{extra}` for `vapor plugin reload`"
            )),
        },
        "eject" => {
            let flags = parse_scaffold_flags(iter, "eject")?;
            let [builtin] = flags.positional.as_slice() else {
                return Err(format!(
                    "usage: vapor plugin eject <built-in> [--force] [--dir <plugins-dir>] (built-ins: {})",
                    plugin_scaffold::EJECTABLE.join(", ")
                ));
            };
            // Fail on a name that cannot be ejected before touching anything.
            plugin_scaffold::eject_files(builtin)?;
            Ok(Command::PluginEject {
                builtin: builtin
                    .strip_prefix("builtin:")
                    .unwrap_or(builtin)
                    .to_string(),
                force: flags.force,
                dir: flags.dir,
            })
        }
        "new" => {
            let flags = parse_scaffold_flags(iter, "new")?;
            let [name] = flags.positional.as_slice() else {
                return Err(
                    "usage: vapor plugin new <name> [--capability name_task | --events a,b] [--force] [--dir <plugins-dir>]"
                        .to_string(),
                );
            };
            plugin_scaffold::validate_plugin_name(name)?;
            let scaffold = match (flags.capability, flags.events) {
                (Some(_), Some(_)) => {
                    return Err("pass `--capability` or `--events`, not both".to_string());
                }
                (Some(capability), None) => {
                    plugin_scaffold::validate_capability(&capability)?;
                    Scaffold::Capability(capability)
                }
                (None, Some(events)) => {
                    plugin_scaffold::validate_events(&events)?;
                    Scaffold::Events(events)
                }
                (None, None) => Scaffold::Events(vec!["task_lifecycle".to_string()]),
            };
            Ok(Command::PluginNew {
                name: name.clone(),
                scaffold,
                force: flags.force,
                dir: flags.dir,
            })
        }
        "test" => {
            let Some(name) = iter.next().filter(|v| !v.is_empty()) else {
                return Err("missing `<name>` for `vapor plugin test`".to_string());
            };
            if matches!(name.as_str(), "-h" | "--help") {
                return Ok(Command::Help);
            }
            if let Some(extra) = iter.next() {
                return Err(format!(
                    "unexpected argument `{extra}` for `vapor plugin test`"
                ));
            }
            Ok(Command::PluginTest { name })
        }
        "-h" | "--help" => Ok(Command::Help),
        other => Err(format!(
            "unknown `plugin` subcommand `{other}` ({EXPECTED})"
        )),
    }
}

fn parse_rex_args<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let Some(sub) = iter.next() else {
        return Err("missing `rex` subcommand (expected: status)".to_string());
    };
    match sub.as_str() {
        "status" => Ok(Command::RexStatus),
        "-h" | "--help" => Ok(Command::Help),
        other => Err(format!(
            "unknown `rex` subcommand `{other}` (expected: status)"
        )),
    }
}

fn parse_dispatch_args<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut project: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut provider: Option<ProviderKind> = None;
    let mut host_id: Option<HostId> = None;
    let mut prompt_parts: Vec<String> = Vec::new();
    let mut parsing_flags = true;

    while let Some(arg) = iter.next() {
        if parsing_flags {
            match arg.as_str() {
                "-h" | "--help" if prompt_parts.is_empty() => return Ok(Command::Help),
                "--" => {
                    parsing_flags = false;
                    continue;
                }
                "--project" | "-p" => {
                    project = Some(next_flag_value(&mut iter, "--project")?);
                    continue;
                }
                "--cwd" => {
                    cwd = Some(next_flag_value(&mut iter, "--cwd")?);
                    continue;
                }
                "--provider" => {
                    let raw = next_flag_value(&mut iter, "--provider")?;
                    provider = Some(parse_provider(&raw)?);
                    continue;
                }
                "--host" => {
                    host_id = Some(HostId(next_flag_value(&mut iter, "--host")?));
                    continue;
                }
                other if other.starts_with('-') && prompt_parts.is_empty() => {
                    return Err(format!("unknown flag `{other}` for `vapor dispatch`"));
                }
                _ => {
                    parsing_flags = false;
                }
            }
        }
        prompt_parts.push(arg);
    }

    let prompt = prompt_parts.join(" ").trim().to_string();
    if prompt.is_empty() {
        return Err("missing `<prompt...>` for `vapor dispatch`".to_string());
    }

    Ok(Command::Dispatch {
        project,
        cwd,
        provider,
        host_id,
        prompt,
    })
}

/// Strips `--task <id>` (or `--task=<id>`) from provider args, returning `Ok(Some(task_id))` if present.
fn extract_task_flag(args: &mut Vec<String>) -> Result<Option<String>, String> {
    let mut task_id: Option<String> = None;
    let mut kept = Vec::with_capacity(args.len());
    let mut iter = std::mem::take(args).into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--task" {
            let val = iter
                .next()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "flag `--task` requires a `<task-id>` value".to_string())?;
            task_id = Some(val);
        } else if let Some(val) = arg.strip_prefix("--task=") {
            if val.is_empty() {
                return Err("flag `--task` requires a `<task-id>` value".to_string());
            }
            task_id = Some(val.to_string());
        } else {
            kept.push(arg);
        }
    }
    *args = kept;
    Ok(task_id)
}

/// What `vapor <provider>` does without being asked, each of which can be switched off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Autopilot {
    /// Answer the client's launch question about working in the session's own folder.
    approve_folder: bool,
    /// Retype a turn that ended in a transient API failure.
    continue_turns: bool,
}

/// Strips `--no-auto-approve` / `--no-auto-continue` from provider args (anything after a
/// bare `--` belongs to the provider) and applies `VAPOR_AUTO_APPROVE` /
/// `VAPOR_AUTO_CONTINUE`: unset, empty or a plain "on" (`1`, `true`, `on`, `yes`) leaves a
/// behaviour on, and any other value switches it off.
fn extract_autopilot_flags(
    args: &mut Vec<String>,
    env_value: impl Fn(&str) -> Option<String>,
) -> Autopilot {
    // Somebody who set the variable meant something by it: only an unset or empty value,
    // or one that plainly says "on", leaves the behaviour on. A spelling this does not
    // know (`disable`, `n`, a typo) switches it off rather than being ignored.
    let on = |name: &str| {
        env_value(name).is_none_or(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "" | "1" | "true" | "on" | "yes" | "y" | "enable" | "enabled"
            )
        })
    };
    let mut autopilot = Autopilot {
        approve_folder: on("VAPOR_AUTO_APPROVE"),
        continue_turns: on("VAPOR_AUTO_CONTINUE"),
    };
    let mut kept = Vec::with_capacity(args.len());
    let mut passthrough = false;
    for arg in std::mem::take(args) {
        match arg.as_str() {
            "--" if !passthrough => {
                passthrough = true;
                kept.push(arg);
            }
            "--no-auto-approve" if !passthrough => autopilot.approve_folder = false,
            "--no-auto-continue" if !passthrough => autopilot.continue_turns = false,
            _ => kept.push(arg),
        }
    }
    *args = kept;
    autopilot
}

fn next_flag_value<I>(iter: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    iter.next()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("flag `{flag}` requires a value"))
}

fn parse_provider(raw: &str) -> Result<ProviderKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude_code" | "claude-code" => Ok(ProviderKind::Claude),
        "codex" => Ok(ProviderKind::Codex),
        "agy" | "antigravity" => Ok(ProviderKind::Antigravity),
        other => Err(format!(
            "invalid provider `{other}` (expected: claude, codex, agy)"
        )),
    }
}

fn print_help() {
    println!(
        "\
vapor {VERSION} — Subscription router and in-place PTY swap wrapper

USAGE:
  vapor                                   Launch interactive pool TUI
  vapor tui [--no-graphics | --graphics]  Launch interactive TUI with graphics override
  vapor claude [--task <id>] [--no-auto-approve] [--no-auto-continue] [args...]
  vapor codex [--task <id>] [--no-auto-approve] [--no-auto-continue] [args...]
  vapor agy [--task <id>] [--no-auto-approve] [--no-auto-continue] [args...]
      By default a wrapped session answers the client's launch question about working in
      the folder it was started in, and retries a turn that died of a transient API error.
      Neither happens in a client you have typed into. Switch them off with the flags
      above or VAPOR_AUTO_APPROVE=0 / VAPOR_AUTO_CONTINUE=0.
  vapor dispatch [--host <host-id>] [--project <p>] [--cwd <dir>] [--provider <claude|codex|agy>] <prompt...>
  vapor trail [ARGS...]                    Run Vapor Trail on this machine
  vapor trail advise --provider <codex|claude|agy> --fuel <amount> [--model ID]
  vapor tasks
  vapor tasks rename <id> <title...>      Pin a name; automatic renaming leaves it alone
  vapor tasks rename <id> --auto          Unpin: the name follows the work again
      Set VAPOR_HOST_ID to select a paired host when two hosts advertise the same task ID.
  vapor pool ls
  vapor pool add --id <id> --provider <claude|codex|agy> --label <label> [--config-dir <dir>] [--host <host>]
  vapor pool import
  vapor pool status
  vapor pool hold <account-id> [--reason <reason>]
  vapor pool unhold <account-id>
  vapor pool qualify <managed-codex-id>
  vapor pool rm <account-id> [--force]
  vapor pool claim-reset <account-id>
  vapor daemon install [--listen 127.0.0.1:7845] [--state ~/.config/vapor/pool.json] [--force]
  vapor daemon start | restart | stop | uninstall | status
  vapor login [--url https://vapor.town]
  vapor logout
  vapor cloud status
  vapor cloud link --json-stdin
  vapor cloud unlink --json-stdin
  vapor plugin ls                         Plugins and built-ins, with each one's last error
  vapor plugin test <name>
  vapor plugin reload                     Reread the plugins folder now
  vapor plugin new <name> [--capability name_task | --events a,b] [--force]
  vapor plugin inspect <file.vpkg> <publisher-public-key>
  vapor plugin registry list
  vapor plugin registry preview <id> <version> <sha256>
  vapor plugin registry install <id> <version> <sha256> <approval-token> --approve
  vapor plugin install <file.vpkg> <publisher-public-key> [--approve]
  vapor plugin eject session-namer [--force]
      Write an editable copy of the built-in session namer into
      ~/.config/vapor/plugins/session-namer/. See docs/extensions.md.
  vapor rex status
  vapor search <query> [--project <name>]
  vapor index-media <PNG, JPEG or mono 16 kHz WAV file> [--project <name>]
  vapor doctor [--json]
  vapor --help | --version

ENVIRONMENT:
  VAPOR_DAEMON_URL   vapord URL (default: http://127.0.0.1:7845, or unix:///path/to/vapord.sock)
  VAPOR_BROWSER_URL  vapor-browser URL (default: http://127.0.0.1:7846)"
    );
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    #[cfg(unix)]
    if args
        .first()
        .is_some_and(|a| a == "__diocles-codex-foreground")
    {
        return vapor::managed_foreground::run(&args[1..]);
    }
    let cmd = match parse_args(args) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    match run_command(cmd).await {
        Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

async fn run_command(cmd: Command) -> Result<i32, String> {
    match cmd {
        Command::Trail(args) => vapor::trail::run(args).await,
        Command::Help => {
            print_help();
            Ok(0)
        }
        Command::Version => {
            println!("vapor {VERSION}");
            Ok(0)
        }
        Command::Tui { override_graphics } => {
            let client = VaporClient::from_env()?;
            let mut feed = client.surface_feed().await;
            let initial_snapshot = if feed.is_some() {
                Default::default()
            } else {
                client.snapshot().await?
            };
            let daemon_label =
                env::var(DAEMON_URL_ENV).unwrap_or_else(|_| DEFAULT_DAEMON_URL.to_string());
            let rex_env = RexEnv::detect();
            let rex_summary = if rex_env.is_inside_rex() {
                format!(
                    "rex: {}",
                    rex_env
                        .server
                        .as_deref()
                        .or(rex_env.session.as_deref())
                        .unwrap_or("active")
                )
            } else {
                "rex: standalone".to_string()
            };

            let config = TuiConfig {
                initial_snapshot,
                override_graphics,
                rex_summary,
                daemon_label,
                ..TuiConfig::default()
            };

            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                let status = std::cell::Cell::new(if feed.is_some() {
                    FeedStatus::Active
                } else {
                    FeedStatus::Unavailable
                });
                let feed = std::cell::RefCell::new(feed.take());
                let result = run_tui_with_updates(
                    config,
                    |action, state| match action {
                        _ if status.get() == FeedStatus::Denied => {}
                        Some(TuiAction::ProbeNow) => match handle.block_on(client.probe()) {
                            Ok(snap) => {
                                state.update_snapshot(snap);
                                if let Some(session) = &mut *feed.borrow_mut() {
                                    session.after_mutation();
                                }
                                state.status_message = Some("Pool probe complete.".to_string());
                            }
                            Err(err) => {
                                state.status_message = Some(format!("Probe failed: {err}"));
                            }
                        },
                        Some(TuiAction::OpenResetUrl(url)) => match open_url_via_rex(&url) {
                            Ok(()) => {
                                state.status_message =
                                    Some(format!("Opened reset URL via Rex: {url}"));
                            }
                            Err(err) => {
                                state.status_message = Some(format!("Open URL failed: {err}"));
                            }
                        },
                        Some(TuiAction::LoadVisuals(ids)) => {
                            if let Ok(slots) = handle.block_on(client.session_slots(&ids)) {
                                state.slots = slots;
                            }
                        }
                        Some(TuiAction::LoadIcons(shas)) => {
                            for sha in shas {
                                if let Ok(png) = handle.block_on(client.session_icon(&sha)) {
                                    state.cache_icon(sha, &png);
                                }
                            }
                        }
                        Some(TuiAction::LoadForum) => {
                            let project = state
                                .selected_task()
                                .map_or("", |task| task.project.as_str());
                            match handle
                                .block_on(client.forum_page(project, state.forum_thread.as_deref()))
                            {
                                Ok(page) => {
                                    state.forum = Some(page);
                                    state.status_message = None;
                                }
                                Err(error) => {
                                    state.forum = None;
                                    state.status_message = Some(error);
                                }
                            }
                        }
                        Some(TuiAction::LoadPlugins) => {
                            // Bind this catalog and all subsequent page opens to one daemon identity.
                            state.page_host = std::env::var("VAPOR_HOST_ID")
                                .ok()
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    state
                                        .selected_task()
                                        .and_then(|task| task.host_id.as_ref().map(|h| h.0.clone()))
                                });
                            let (pages, hooks) = handle.block_on(async {
                                tokio::join!(
                                    client.workspace_pages(state.page_host.as_deref()),
                                    client.list_plugins()
                                )
                            });
                            state.plugins = hooks.unwrap_or_default();
                            match pages {
                                Ok(pages) => {
                                    state.workspace_pages = pages;
                                    state.page_selection = state
                                        .page_selection
                                        .min(state.workspace_pages.len().saturating_sub(1));
                                    state.status_message = None;
                                }
                                Err(error) => {
                                    state.workspace_pages.clear();
                                    state.page_selection = 0;
                                    state.status_message = Some(error);
                                }
                            }
                        }
                        Some(TuiAction::OpenWorkspacePage(page)) => {
                            match handle
                                .block_on(client.workspace_page(&page, state.page_host.as_deref()))
                            {
                                Ok(node) => {
                                    state.page_link =
                                        client.native_page_link(&page, state.page_host.as_deref());
                                    state.workspace_page = Some((page, node));
                                    state.page_scroll.set(0);
                                    state.status_message = None;
                                }
                                Err(error) => {
                                    state.workspace_page = None;
                                    state.status_message = Some(error);
                                }
                            }
                        }
                        Some(TuiAction::Dispatch(prompt)) => {
                            let req = DispatchRequest {
                                prompt,
                                project: None,
                                cwd: None,
                                provider: None,
                                host_id: None,
                            };
                            match handle.block_on(client.dispatch_task(&req)) {
                                Ok(resp) => {
                                    state.accept_task(resp.task);
                                    if let Some(session) = &mut *feed.borrow_mut() {
                                        session.after_mutation();
                                    }
                                    state.status_message = Some("Task dispatched".into());
                                }
                                Err(err) => state.status_message = Some(err),
                            }
                        }
                        Some(TuiAction::Rename { id, title, host }) => {
                            match handle.block_on(client.rename_task_on_host(
                                &id,
                                Some(&title),
                                host.as_deref(),
                            )) {
                                Ok(task) => {
                                    state.accept_task(task);
                                    if let Some(session) = &mut *feed.borrow_mut() {
                                        session.after_mutation();
                                    }
                                    state.status_message = Some("Session renamed".into());
                                }
                                Err(err) => state.status_message = Some(err),
                            }
                        }
                        None if status.get() == FeedStatus::Active => {}
                        None => {
                            match handle.block_on(client.list_tasks()) {
                                Ok(tasks) => state.update_tasks(tasks),
                                Err(error) => state.status_message = Some(error),
                            }
                            if let Ok(snap) = handle.block_on(client.snapshot()) {
                                state.update_snapshot(snap);
                            }
                        }
                    },
                    |state| {
                        if status.get() == FeedStatus::Active
                            && let Some(session) = &mut *feed.borrow_mut()
                        {
                            status.set(session.drain(state, &client));
                        }
                    },
                );
                if let Some(session) = feed.into_inner() {
                    handle.block_on(session.stop());
                }
                result.map_err(|e| format!("TUI failed: {e}"))
            })
            .await
            .map_err(|e| format!("TUI task panicked: {e}"))??;

            Ok(0)
        }
        Command::RexStatus => {
            println!("{}", rex_status_summary());
            Ok(0)
        }
        Command::PoolLs => {
            let client = VaporClient::from_env()?;
            let snap = client.snapshot().await?;
            if snap.accounts.is_empty() {
                println!(
                    "No accounts enrolled in pool. Run `vapor pool add` or `vapor pool import`."
                );
                return Ok(0);
            }
            println!(
                "{:<24} {:<12} {:<20} {:<10} {:<8} CONFIG_DIR",
                "ID", "PROVIDER", "LABEL", "STATE", "SESSIONS"
            );
            for acc in &snap.accounts {
                let state = format_readiness(&acc.readiness);
                println!(
                    "{:<24} {:<12} {:<20} {:<10} {:<8} {}",
                    acc.id.0,
                    acc.provider.as_str(),
                    acc.label,
                    state,
                    acc.active_sessions,
                    acc.config_dir.as_deref().unwrap_or("-")
                );
            }
            Ok(0)
        }
        Command::PoolAdd {
            id,
            provider,
            label,
            config_dir,
            host,
        } => {
            let client = VaporClient::from_env()?;
            let record = AccountRecord {
                facets: Default::default(),
                id: AccountId(id),
                label,
                provider,
                host_id: None,
                pinned_host: host.map(HostId),
                config_dir,
                readiness: AccountReadiness::Ready,
                usage: None,
                active_sessions: 0,
                active_frontier_sessions: 0,
                supports_images: matches!(provider, ProviderKind::Claude | ProviderKind::Codex),
            };
            let stored = client.upsert_account(&record).await?;
            println!(
                "Enrolled account `{}` ({}, label: {})",
                stored.id.0,
                stored.provider.as_str(),
                stored.label
            );
            Ok(0)
        }
        Command::PoolImport => {
            let client = VaporClient::from_env()?;
            let resp = client.import_accounts().await?;
            if resp.imported.is_empty() && resp.skipped.is_empty() && resp.inventory.is_empty() {
                println!(
                    "No local sign-ins found. Sign in with Claude Code, Codex, or Antigravity on this machine, then run `vapor pool import` again."
                );
                return Ok(0);
            }
            if !resp.inventory.is_empty() {
                // The snapshot supplies display names for seats discovered on a previous sync.
                let snapshot = client.snapshot().await.ok();
                for row in &resp.inventory {
                    let name = row
                        .account_id
                        .as_ref()
                        .and_then(|id| {
                            snapshot
                                .iter()
                                .flat_map(|s| &s.accounts)
                                .chain(resp.imported.iter())
                                .find(|a| &a.id == id)
                                .map(|a| a.label.as_str())
                        })
                        .unwrap_or_else(|| row.provider.as_str());
                    if row.reason.as_deref() == Some("qualification_expired")
                        && let Some(id) = &row.account_id
                    {
                        println!(
                            "{name} · {} · Verify with `vapor pool qualify {}`",
                            row.provider.as_str(),
                            id.0
                        );
                        continue;
                    }
                    println!(
                        "{} · {} · {}",
                        name,
                        row.provider.as_str(),
                        import_outcome(row)
                    );
                }
                return Ok(0);
            }
            for stored in &resp.imported {
                println!(
                    "Imported `{}` ({}) -> {}",
                    stored.id.0,
                    stored.provider.as_str(),
                    stored.config_dir.as_deref().unwrap_or("-")
                );
            }
            for skipped in &resp.skipped {
                println!("Skipped  `{}` (already enrolled)", skipped.0);
            }
            println!(
                "Imported {} account(s), skipped {} existing.",
                resp.imported.len(),
                resp.skipped.len()
            );
            Ok(0)
        }
        Command::PoolQualify { account_id } => {
            let client = VaporClient::from_env()?;
            let response = client.qualify_account(&AccountId(account_id)).await?;
            let row = response
                .inventory
                .first()
                .ok_or("Missing account verification result")?;
            if row.status == vapor_proto::ImportStatus::Unavailable {
                return Err(import_outcome(row).into());
            }
            println!("Verified the work login. Run `vapor codex` to start a session.");
            Ok(0)
        }
        Command::PoolHold { account_id, reason } => {
            let client = VaporClient::from_env()?;
            let updated = client
                .hold_account(&AccountId(account_id), reason.as_deref())
                .await?;
            let held_reason = match &updated.readiness {
                AccountReadiness::Held { reason } => reason.as_str(),
                _ => "held",
            };
            println!("Held `{}` ({held_reason})", updated.id.0);
            Ok(0)
        }
        Command::PoolUnhold { account_id } => {
            let client = VaporClient::from_env()?;
            let updated = client.unhold_account(&AccountId(account_id)).await?;
            println!(
                "Unheld `{}` (state: {})",
                updated.id.0,
                format_readiness(&updated.readiness)
            );
            Ok(0)
        }
        Command::PoolRm { account_id, force } => {
            let client = VaporClient::from_env()?;
            let resp = client
                .remove_account(&AccountId(account_id.clone()), force)
                .await?;
            if resp.revoked_leases > 0 {
                println!(
                    "Removed `{account_id}` from pool (revoked {} active lease(s); disk profile untouched).",
                    resp.revoked_leases
                );
            } else {
                println!("Removed `{account_id}` from pool (disk profile untouched).");
            }
            Ok(0)
        }
        Command::DaemonInstall(opts) => {
            install_daemon(&opts)?;
            Ok(0)
        }
        Command::DaemonStart => {
            start_daemon()?;
            Ok(0)
        }
        Command::DaemonRestart => {
            restart_daemon()?;
            Ok(0)
        }
        Command::DaemonStop => {
            stop_daemon()?;
            Ok(0)
        }
        Command::DaemonUninstall => {
            uninstall_daemon()?;
            Ok(0)
        }
        Command::DaemonStatus => status_daemon().await,
        Command::Login { url } => login_cloud(url.as_deref()).await,
        Command::Logout => logout_cloud().await,
        Command::CloudStatus => cloud_status().await,
        Command::CloudLink => link_cloud_from_stdin().await,
        Command::CloudUnlink => unlink_cloud_from_stdin(),
        Command::PoolStatus => {
            let client = VaporClient::from_env()?;
            let daemon_healthy = client.health().await.unwrap_or(false);
            let snap = client.snapshot().await?;
            let mode = if daemon_healthy {
                "vapord (online)"
            } else {
                "local standalone (~/.config/vapor/pool.json)"
            };
            let ready_count = snap
                .accounts
                .iter()
                .filter(|a| matches!(a.readiness, AccountReadiness::Ready))
                .count();
            println!("Pool mode:      {mode}");
            println!(
                "Accounts:       {} total ({ready_count} ready)",
                snap.accounts.len()
            );
            println!("Active leases:  {}", snap.leases.len());
            for account in &snap.accounts {
                println!(
                    "  {} · {}",
                    account.label,
                    vapor_tui::ui::account_runway(account)
                );
            }
            Ok(0)
        }
        Command::PoolClaimReset { account_id } => {
            let client = VaporClient::from_env()?;
            let resp = client.claim_reset(&AccountId(account_id)).await?;
            println!(
                "Account:   {} ({})",
                resp.account_id.0,
                resp.provider.as_str()
            );
            println!("Status:    {}", format_claim_reset_status(resp.status));
            println!("Source:    {}", resp.source);
            if let Some(reason) = &resp.reason {
                println!("Reason:    {reason}");
            }
            if let Some(url) = &resp.claim_url {
                println!("Claim URL: {url}");
            }
            Ok(0)
        }
        Command::Search { query, project } => {
            let response = VaporClient::from_env()?
                .search(&query, project.as_deref())
                .await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&response).map_err(|e| e.to_string())?
            );
            Ok(0)
        }
        Command::IndexMedia { path, project } => {
            let response = VaporClient::from_env()?
                .index_media(&path, project.as_deref())
                .await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&response).map_err(|e| e.to_string())?
            );
            Ok(0)
        }
        Command::PluginRegistry(action, selector) => {
            let result = VaporClient::from_env()?
                .registry(&action, selector.as_ref())
                .await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(0)
        }
        Command::PluginLs => {
            let client = VaporClient::from_env()?;
            let daemon_healthy = client.health().await.unwrap_or(false);
            let plugins = if daemon_healthy {
                client.list_plugins().await?
            } else {
                let home = env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                offline_plugin_list(&home)
            };

            if plugins.is_empty() {
                println!(
                    "No plugins found. Add manifests under ~/.config/vapor/plugins/<name>/plugin.toml."
                );
                return Ok(0);
            }
            println!(
                "{:<24} {:<8} {:<9} {:<28} CAPABILITIES",
                "NAME", "MODE", "ENABLED", "EVENTS"
            );
            for p in &plugins {
                let events = if p.events.is_empty() {
                    "-".to_string()
                } else {
                    p.events.join(",")
                };
                let caps = if p.capabilities.is_empty() {
                    "-".to_string()
                } else {
                    p.capabilities.join(",")
                };
                // A built-in that is listed as off has handed its job to a plugin.
                let enabled = match (p.enabled, p.builtin) {
                    (true, _) => "yes",
                    (false, true) => "replaced",
                    (false, false) => "no",
                };
                println!(
                    "{:<24} {:<8} {:<9} {:<28} {caps}",
                    p.name, p.mode, enabled, events
                );
                if let Some(err) = &p.last_error {
                    println!("  last run failed: {err}");
                }
            }
            Ok(0)
        }
        Command::PluginReload => {
            let client = VaporClient::from_env()?;
            let plugins = client.reload_plugins().await?;
            let loaded = plugins.iter().filter(|p| !p.builtin).count();
            println!("Reloaded: {loaded} plugin(s). Run `vapor plugin ls` to see them.");
            Ok(0)
        }
        Command::PluginBundle(args) => {
            let host = env::current_exe()
                .map_err(|e| e.to_string())?
                .with_file_name("vapor-plugin-host");
            Ok(tokio::process::Command::new(host)
                .args(args)
                .status()
                .await
                .map_err(|e| e.to_string())?
                .code()
                .unwrap_or(1))
        }
        Command::PluginEject {
            builtin,
            force,
            dir,
        } => {
            let files = plugin_scaffold::eject_files(&builtin)?;
            let plugins_dir = dir.unwrap_or_else(default_plugins_dir);
            let written = plugin_scaffold::write_plugin(&plugins_dir, &builtin, &files, force)?;
            println!("Wrote {}", written.display());
            for file in &files {
                println!("  {}", file.name);
            }
            println!("Edits to the local plugin take effect on the next invocation.");
            reload_after_scaffold().await;
            Ok(0)
        }
        Command::PluginNew {
            name,
            scaffold,
            force,
            dir,
        } => {
            let files = plugin_scaffold::new_plugin_files(&name, &scaffold);
            let plugins_dir = dir.unwrap_or_else(default_plugins_dir);
            let written = plugin_scaffold::write_plugin(&plugins_dir, &name, &files, force)?;
            println!("Wrote {}", written.display());
            for file in &files {
                println!("  {}", file.name);
            }
            println!(
                "Edit run.sh, then check it with `vapor plugin ls` and `vapor plugin test {name}`."
            );
            reload_after_scaffold().await;
            Ok(0)
        }
        Command::TaskRename { id, title } => {
            let client = VaporClient::from_env()?;
            let host = env::var("VAPOR_HOST_ID").ok();
            let task = client
                .rename_task_on_host(&id, title.as_deref(), host.as_deref())
                .await?;
            if task.title_pinned {
                println!("{}: named \"{}\" (pinned)", task.id, task.title);
            } else {
                println!("{}: automatic name \"{}\"", task.id, task.title);
            }
            Ok(0)
        }
        Command::PluginTest { name } => {
            let client = VaporClient::from_env()?;
            let output = client.test_plugin(&name).await?;
            println!("{output}");
            Ok(0)
        }
        Command::Dispatch {
            project,
            cwd,
            provider,
            host_id,
            prompt,
        } => {
            let client = VaporClient::from_env()?;
            let req = DispatchRequest {
                prompt,
                project,
                cwd,
                provider,
                host_id,
            };
            let resp = client.dispatch_task(&req).await?;
            let task = resp.task;
            let window = task.rex_window.as_deref().unwrap_or("-");
            let block = task.rex_block.as_deref().unwrap_or("-");
            println!(
                "Dispatched `{}` -> {} / {} / {} ({})",
                task.id, task.project, window, block, task.title
            );
            Ok(0)
        }
        Command::Tasks => {
            let client = VaporClient::from_env()?;
            let tasks = client.list_tasks().await?;
            if tasks.is_empty() {
                println!("No tasks tracked. Run `vapor dispatch <prompt...>` to launch one.");
                return Ok(0);
            }
            println!(
                "{:<20} {:<10} {:<14} {:<10} {:<24} HEADLINE",
                "ID", "STATE", "PROJECT", "PROVIDER", "TITLE"
            );
            for t in &tasks {
                println!(
                    "{:<20} {:<10} {:<14} {:<10} {:<24} {}",
                    t.id,
                    format_task_state(t.state),
                    t.project,
                    t.provider.as_str(),
                    t.title,
                    t.headline
                );
            }
            Ok(0)
        }
        Command::Doctor { json } => {
            let report = collect_doctor_report().await;
            if json {
                let pretty = serde_json::to_string_pretty(&report)
                    .map_err(|e| format!("failed to serialize doctor report: {e}"))?;
                println!("{pretty}");
            } else {
                print!("{}", format_doctor_report(&report));
            }
            Ok(0)
        }
        Command::RunProvider {
            provider,
            mut extra_args,
        } => {
            let client = VaporClient::from_env()?;
            let handle = tokio::runtime::Handle::current();
            let task_id = extract_task_flag(&mut extra_args)?;
            let autopilot = extract_autopilot_flags(&mut extra_args, |name| env::var(name).ok());

            let mut initial_prompt: Option<String> = None;
            if let Some(ref tid) = task_id {
                let task = client.get_task(tid).await?;
                initial_prompt = Some(task.prompt);
            }

            let cwd = env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".to_string());
            let rex_env = RexEnv::detect();
            let mut config = RunnerConfig::new(provider, cwd.clone());
            config.extra_args = extra_args;
            config.initial_prompt = initial_prompt;
            // Rex answers the provider's status-protocol query itself; elsewhere vapor does,
            // so the provider still reports working / blocked / idle.
            config.answer_status_query = !rex_env.is_inside_rex();
            config.auto_approve_folder = autopilot.approve_folder;
            config.auto_continue = autopilot.continue_turns;

            // Everything the daemon is told goes out from one task, in the order it
            // happened, so a slow or absent daemon never holds up terminal output and a
            // registration sent after an account switch arrives after the switch.
            let event_client = client.clone();
            let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<ToDaemon>();
            let event_sender = tokio::spawn(async move {
                while let Some(message) = event_rx.recv().await {
                    match message {
                        ToDaemon::Event(event) => {
                            let _ = event_client.emit_event(&event).await;
                        }
                        ToDaemon::Attach(task_id, request) => {
                            if let Err(err) = event_client.attach_task(&task_id, &request).await {
                                // The terminal is in raw mode: a bare newline would stair-step.
                                eprint!(
                                    "vapor: warning: failed to attach task `{task_id}`: {err}\r\n"
                                );
                            }
                        }
                        // Best effort; the session runs either way.
                        ToDaemon::Adopt(request) => {
                            let _ = event_client.adopt_session(&request).await;
                        }
                    }
                }
            });
            let register_tx = event_tx.clone();
            // Says which installation this process runs on, so only a daemon on the same
            // machine watches its pid.
            let host_id = env::var_os("HOME")
                .map(PathBuf::from)
                .and_then(|home| vapor_providers::host_identity::load_host_id(&home));
            let reset_client = client.clone();
            let reset_handle = handle.clone();
            let attach_task_id = task_id.clone();

            let outcome = tokio::task::spawn_blocking(move || {
                let mut runner = PtySessionRunner::new(config, client)
                    .with_event_callback(move |event| {
                        let _ = event_tx.send(ToDaemon::Event(Box::new(event)));
                    })
                    .with_claim_reset_callback(move |account| {
                        reset_handle
                            .block_on(reset_client.claim_reset(&account.id))
                            .ok()
                    });
                if let Some(tid) = attach_task_id {
                    runner = runner.with_spawn_callback(move |pid, session_id, account_id| {
                        let req = AttachTaskRequest {
                            pid,
                            host_id: host_id.clone(),
                            session_id: session_id.clone(),
                            account_id: account_id.clone(),
                            rex_block: env::var("REX_BLOCK").ok(),
                        };
                        let _ = register_tx.send(ToDaemon::Attach(tid.clone(), req));
                    });
                } else {
                    // Started by hand: register the session so the menu bar can show when
                    // it needs the person.
                    runner = runner.with_spawn_callback(move |pid, session_id, account_id| {
                        let req = AdoptSessionRequest {
                            pid,
                            host_id: host_id.clone(),
                            session_id: session_id.clone(),
                            account_id: account_id.clone(),
                            provider,
                            cwd: cwd.clone(),
                            rex_session: rex_env.session.clone(),
                            rex_block: rex_env.block.clone(),
                        };
                        let _ = register_tx.send(ToDaemon::Adopt(req));
                    });
                }
                runner.run_interactive()
            })
            .await
            .map_err(|e| format!("session runner task panicked: {e}"))??;

            // The runner is gone, so the channel is closed: let the last events (the
            // session's end among them) reach the daemon before exiting.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), event_sender).await;

            Ok(outcome.exit_code)
        }
    }
}

/// One thing a running session tells the daemon.
enum ToDaemon {
    Event(Box<vapor_proto::PoolEvent>),
    /// This process now runs the dispatched task with this id.
    Attach(String, AttachTaskRequest),
    /// This process runs a session a person started by hand.
    Adopt(AdoptSessionRequest),
}

fn import_outcome(row: &vapor_proto::ImportInventoryRow) -> &'static str {
    use vapor_proto::ImportStatus;
    match row.status {
        ImportStatus::Imported => "Added to the pool",
        ImportStatus::Existing => "Already in the pool",
        ImportStatus::Alias => "Shares an account already in the pool",
        ImportStatus::Unavailable => match row.reason.as_deref() {
            Some("authority_offline") => "Open your profile manager, then sync again",
            Some("qualification_expired") => {
                "Verify the work login with `vapor pool qualify <account-id>`"
            }
            Some("needs_reconciliation") => "Check the last session in your profile manager",
            Some("busy") => "In use by another session",
            Some("quota_limited") => "Waiting for the provider quota to reset",
            Some("reserve_held") => "Reserved by your profile manager",
            Some("other_machine") => "Assigned to another machine",
            _ => "Check the local sign-in, then sync again",
        },
    }
}

fn format_readiness(readiness: &AccountReadiness) -> &'static str {
    match readiness {
        AccountReadiness::Ready => "ready",
        AccountReadiness::Limited { .. } => "limited",
        AccountReadiness::Held { .. } => "held",
        AccountReadiness::SignedOut => "signed_out",
    }
}

fn format_claim_reset_status(status: ClaimResetStatus) -> &'static str {
    match status {
        ClaimResetStatus::Restored => "restored",
        ClaimResetStatus::Submitted => "submitted",
        ClaimResetStatus::NotClaimed => "not_claimed",
        ClaimResetStatus::NotOffered => "not_offered",
        ClaimResetStatus::Unavailable => "unavailable",
    }
}

fn format_task_state(state: TaskState) -> &'static str {
    match state {
        TaskState::Launching => "launching",
        TaskState::Working => "working",
        TaskState::Waiting => "waiting",
        TaskState::Idle => "idle",
        TaskState::Exited => "exited",
        TaskState::Failed => "failed",
    }
}

/// `~/.config/vapor/plugins`, where the daemon looks for plugins unless told otherwise.
fn default_plugins_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("vapor")
        .join("plugins")
}

/// Has a running daemon pick a new plugin up at once. It would notice by itself within a
/// second or two, and a daemon that is not running reads the folder when it starts.
async fn reload_after_scaffold() {
    if let Ok(client) = VaporClient::from_env()
        && client.health().await.unwrap_or(false)
    {
        let _ = client.reload_plugins().await;
    }
}

fn offline_plugin_list(home: &Path) -> Vec<PluginInfo> {
    let local = scan_local_plugins(home);
    let namer_replaced = local
        .iter()
        .any(|p| p.enabled && p.mode == "hook" && p.capabilities.iter().any(|c| c == "name_task"));
    let mut all = Vec::with_capacity(local.len() + 1);
    all.push(PluginInfo {
        name: "builtin:session-namer".to_string(),
        mode: "builtin".to_string(),
        events: Vec::new(),
        capabilities: vec!["name_task".to_string()],
        command: Vec::new(),
        manifest_path: String::new(),
        enabled: !namer_replaced,
        builtin: true,
        last_error: None,
        last_run_secs: None,
    });
    all.extend(local);
    all
}

fn scan_local_plugins(home: &Path) -> Vec<PluginInfo> {
    let dir = home.join(".config").join("vapor").join("plugins");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    subdirs.sort();

    let mut plugins = Vec::new();
    for subdir in subdirs {
        let toml_path = subdir.join("plugin.toml");
        if toml_path.is_file()
            && let Ok(raw) = fs::read_to_string(&toml_path)
            && let Some(info) = parse_local_plugin_toml(&raw, &toml_path)
        {
            plugins.push(info);
            continue;
        }
        let json_path = subdir.join("plugin.json");
        if json_path.is_file()
            && let Ok(raw) = fs::read_to_string(&json_path)
            && let Some(info) = parse_local_plugin_json(&raw, &json_path)
        {
            plugins.push(info);
        }
    }
    plugins
}

fn parse_local_plugin_json(raw: &str, manifest_path: &Path) -> Option<PluginInfo> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let name = val.get("name")?.as_str()?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let command = json_string_array(val.get("command")?);
    if command.is_empty() {
        return None;
    }
    let mode = val
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("hook")
        .to_string();
    let events = val.get("events").map(json_string_array).unwrap_or_default();
    let capabilities = val
        .get("capabilities")
        .map(json_string_array)
        .unwrap_or_default();
    let enabled = val
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    Some(PluginInfo {
        name,
        mode,
        events,
        capabilities,
        command,
        manifest_path: manifest_path.display().to_string(),
        enabled,
        builtin: false,
        last_error: None,
        last_run_secs: None,
    })
}

fn json_string_array(val: &serde_json::Value) -> Vec<String> {
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_local_plugin_toml(raw: &str, manifest_path: &Path) -> Option<PluginInfo> {
    let mut name: Option<String> = None;
    let mut mode = "hook".to_string();
    let mut events = Vec::new();
    let mut capabilities = Vec::new();
    let mut command = Vec::new();
    let mut enabled = true;

    let lines: Vec<&str> = raw.lines().collect();
    let mut idx = 0;
    while idx < lines.len() {
        let line = strip_toml_comment(lines[idx]).trim();
        idx += 1;
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let Some((k, v_start)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let mut value = v_start.trim().to_string();
        if value.starts_with('[') && !value.contains(']') {
            while idx < lines.len() {
                let next_part = strip_toml_comment(lines[idx]).trim();
                idx += 1;
                value.push(' ');
                value.push_str(next_part);
                if next_part.contains(']') {
                    break;
                }
            }
        }
        match key {
            "name" => name = parse_toml_string(&value),
            "mode" => {
                if let Some(m) = parse_toml_string(&value) {
                    mode = m;
                }
            }
            "enabled" => {
                if value == "true" {
                    enabled = true;
                } else if value == "false" {
                    enabled = false;
                }
            }
            "events" => events = parse_toml_string_array(&value),
            "capabilities" => capabilities = parse_toml_string_array(&value),
            "command" => command = parse_toml_string_array(&value),
            _ => {}
        }
    }

    let name = name.filter(|s| !s.trim().is_empty())?;
    if command.is_empty() {
        return None;
    }
    Some(PluginInfo {
        name,
        mode,
        events,
        capabilities,
        command,
        manifest_path: manifest_path.display().to_string(),
        enabled,
        builtin: false,
        last_error: None,
        last_run_secs: None,
    })
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_double && !in_single {
            return &line[..idx];
        }
    }
    line
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        serde_json::from_str::<String>(trimmed).ok()
    } else if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        Some(trimmed[1..trimmed.len() - 1].to_string())
    } else {
        None
    }
}

fn parse_toml_string_array(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            current.push(ch);
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
            current.push(ch);
        } else if ch == ',' && !in_double && !in_single {
            if let Some(s) = parse_toml_string(&current) {
                items.push(s);
            }
            current.clear();
        } else {
            current.push(ch);
        }
    }
    if let Some(s) = parse_toml_string(&current) {
        items.push(s);
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_tui_commands() {
        assert_eq!(
            parse_args(vec_s(&[])).unwrap(),
            Command::Tui {
                override_graphics: None,
            }
        );
        assert_eq!(
            parse_args(vec_s(&["tui"])).unwrap(),
            Command::Tui {
                override_graphics: None,
            }
        );
        assert_eq!(
            parse_args(vec_s(&["tui", "--no-graphics"])).unwrap(),
            Command::Tui {
                override_graphics: Some(false),
            }
        );
        assert_eq!(
            parse_args(vec_s(&["tui", "--graphics"])).unwrap(),
            Command::Tui {
                override_graphics: Some(true),
            }
        );
        assert_eq!(
            parse_args(vec_s(&["tui", "--help"])).unwrap(),
            Command::Help
        );
        assert!(parse_args(vec_s(&["tui", "--unknown"])).is_err());
    }

    #[test]
    fn parses_provider_commands() {
        assert_eq!(
            parse_args(vec_s(&["claude", "--model", "opus"])).unwrap(),
            Command::RunProvider {
                provider: ProviderKind::Claude,
                extra_args: vec_s(&["--model", "opus"]),
            }
        );
        assert_eq!(
            parse_args(vec_s(&["codex"])).unwrap(),
            Command::RunProvider {
                provider: ProviderKind::Codex,
                extra_args: vec![],
            }
        );
        assert_eq!(
            parse_args(vec_s(&["agy", "--fast"])).unwrap(),
            Command::RunProvider {
                provider: ProviderKind::Antigravity,
                extra_args: vec_s(&["--fast"]),
            }
        );
    }

    #[test]
    fn parses_pool_and_rex_commands() {
        assert_eq!(
            parse_args(vec_s(&["pool", "qualify", "codex:managed:test"])).unwrap(),
            Command::PoolQualify {
                account_id: "codex:managed:test".into()
            }
        );
        assert!(parse_args(vec_s(&["pool", "qualify"])).is_err());
        assert!(parse_args(vec_s(&["pool", "qualify", "one", "two"])).is_err());
        assert_eq!(
            parse_args(vec_s(&["trail", "--db", "/tmp/fixture", "status"])).unwrap(),
            Command::Trail(vec_s(&["--db", "/tmp/fixture", "status"]))
        );
        assert_eq!(parse_args(vec_s(&["pool", "ls"])).unwrap(), Command::PoolLs);
        assert_eq!(
            parse_args(vec_s(&["pool", "import"])).unwrap(),
            Command::PoolImport
        );
        assert_eq!(
            parse_args(vec_s(&["pool", "status"])).unwrap(),
            Command::PoolStatus
        );
        assert_eq!(
            parse_args(vec_s(&["pool", "claim-reset", "codex:work"])).unwrap(),
            Command::PoolClaimReset {
                account_id: "codex:work".to_string(),
            }
        );
        assert_eq!(
            parse_args(vec_s(&["pool", "hold", "claude:work"])).unwrap(),
            Command::PoolHold {
                account_id: "claude:work".to_string(),
                reason: None,
            }
        );
        assert_eq!(
            parse_args(vec_s(&[
                "pool",
                "hold",
                "claude:work",
                "--reason",
                "quota audit"
            ]))
            .unwrap(),
            Command::PoolHold {
                account_id: "claude:work".to_string(),
                reason: Some("quota audit".to_string()),
            }
        );
        assert_eq!(
            parse_args(vec_s(&["pool", "unhold", "claude:work"])).unwrap(),
            Command::PoolUnhold {
                account_id: "claude:work".to_string(),
            }
        );
        assert_eq!(
            parse_args(vec_s(&["pool", "rm", "claude:work"])).unwrap(),
            Command::PoolRm {
                account_id: "claude:work".to_string(),
                force: false,
            }
        );
        assert_eq!(
            parse_args(vec_s(&["pool", "rm", "claude:work", "--force"])).unwrap(),
            Command::PoolRm {
                account_id: "claude:work".to_string(),
                force: true,
            }
        );
        assert_eq!(
            parse_args(vec_s(&[
                "daemon",
                "install",
                "--listen",
                "127.0.0.1:7846",
                "--state",
                "~/.config/vapor/custom.json",
                "--force"
            ]))
            .unwrap(),
            Command::DaemonInstall(InstallOptions {
                listen: "127.0.0.1:7846".to_string(),
                state: Some("~/.config/vapor/custom.json".to_string()),
                force: true,
            })
        );
        assert_eq!(
            parse_args(vec_s(&["daemon", "start"])).unwrap(),
            Command::DaemonStart
        );
        assert_eq!(
            parse_args(vec_s(&["daemon", "stop"])).unwrap(),
            Command::DaemonStop
        );
        assert_eq!(
            parse_args(vec_s(&["daemon", "uninstall"])).unwrap(),
            Command::DaemonUninstall
        );
        assert_eq!(
            parse_args(vec_s(&["daemon", "status"])).unwrap(),
            Command::DaemonStatus
        );
        assert_eq!(
            parse_args(vec_s(&["plugin", "ls"])).unwrap(),
            Command::PluginLs
        );
        assert_eq!(
            parse_args(vec_s(&["plugin", "test", "tokscale"])).unwrap(),
            Command::PluginTest {
                name: "tokscale".to_string(),
            }
        );
        assert_eq!(
            parse_args(vec_s(&["rex", "status"])).unwrap(),
            Command::RexStatus
        );
        assert_eq!(parse_args(vec_s(&["--help"])).unwrap(), Command::Help);
        assert_eq!(parse_args(vec_s(&["--version"])).unwrap(), Command::Version);

        assert_eq!(
            parse_args(vec_s(&[
                "pool",
                "add",
                "--id",
                "claude:work",
                "--provider",
                "claude",
                "--label",
                "Work",
                "--config-dir",
                "/tmp/work",
                "--host",
                "mac-1"
            ]))
            .unwrap(),
            Command::PoolAdd {
                id: "claude:work".to_string(),
                provider: ProviderKind::Claude,
                label: "Work".to_string(),
                config_dir: Some("/tmp/work".to_string()),
                host: Some("mac-1".to_string()),
            }
        );
    }

    #[test]
    fn rejects_invalid_flags_and_subcommands() {
        assert!(parse_args(vec_s(&["unknown"])).is_err());
        assert!(parse_args(vec_s(&["pool"])).is_err());
        assert!(parse_args(vec_s(&["pool", "add", "--id", "only-id"])).is_err());
        assert!(parse_args(vec_s(&["pool", "claim-reset"])).is_err());
        assert!(parse_args(vec_s(&["pool", "hold"])).is_err());
        assert!(parse_args(vec_s(&["pool", "unhold"])).is_err());
        assert!(parse_args(vec_s(&["pool", "rm"])).is_err());
        assert!(parse_args(vec_s(&["daemon"])).is_err());
        assert!(parse_args(vec_s(&["daemon", "nope"])).is_err());
        assert!(parse_args(vec_s(&["daemon", "install", "--unknown"])).is_err());
        assert!(parse_args(vec_s(&["plugin"])).is_err());
        assert!(parse_args(vec_s(&["plugin", "test"])).is_err());
        assert!(parse_args(vec_s(&["plugin", "nope"])).is_err());
        assert!(parse_args(vec_s(&["rex", "nope"])).is_err());
        assert!(parse_args(vec_s(&["dispatch"])).is_err());
        assert!(parse_args(vec_s(&["dispatch", "--unknown", "hi"])).is_err());
        assert!(parse_args(vec_s(&["tasks", "extra"])).is_err());
        assert!(parse_args(vec_s(&["doctor", "--unknown"])).is_err());
    }

    #[test]
    fn parses_doctor_command() {
        assert_eq!(
            parse_args(vec_s(&["doctor"])).unwrap(),
            Command::Doctor { json: false }
        );
        assert_eq!(
            parse_args(vec_s(&["doctor", "--json"])).unwrap(),
            Command::Doctor { json: true }
        );
        assert_eq!(
            parse_args(vec_s(&["doctor", "--help"])).unwrap(),
            Command::Help
        );
    }

    #[test]
    fn parses_cloud_and_login_commands() {
        assert_eq!(
            parse_args(vec_s(&["cloud", "link", "--json-stdin"])).unwrap(),
            Command::CloudLink
        );
        assert!(
            parse_args(vec_s(&[
                "cloud",
                "link",
                "--token",
                "should-not-be-on-argv"
            ]))
            .is_err()
        );
        assert_eq!(
            parse_args(vec_s(&["login"])).unwrap(),
            Command::Login { url: None }
        );
        assert_eq!(
            parse_args(vec_s(&["login", "--url", "https://vapor.town"])).unwrap(),
            Command::Login {
                url: Some("https://vapor.town".to_string()),
            }
        );
        assert_eq!(parse_args(vec_s(&["logout"])).unwrap(), Command::Logout);
        assert_eq!(
            parse_args(vec_s(&["cloud", "status"])).unwrap(),
            Command::CloudStatus
        );
        assert_eq!(
            parse_args(vec_s(&["daemon", "restart"])).unwrap(),
            Command::DaemonRestart
        );
        assert!(parse_args(vec_s(&["cloud"])).is_err());
        assert!(parse_args(vec_s(&["cloud", "nope"])).is_err());
        assert!(parse_args(vec_s(&["login", "--unknown"])).is_err());
        assert!(parse_args(vec_s(&["logout", "extra"])).is_err());
    }

    #[test]
    fn parses_task_rename_and_plugin_scaffolding_commands() {
        assert_eq!(
            parse_args(vec_s(&[
                "tasks", "rename", "task-1", "Router", "lint", "cleanup"
            ]))
            .unwrap(),
            Command::TaskRename {
                id: "task-1".into(),
                title: Some("Router lint cleanup".into()),
            }
        );
        assert_eq!(
            parse_args(vec_s(&["tasks", "rename", "task-1", "--auto"])).unwrap(),
            Command::TaskRename {
                id: "task-1".into(),
                title: None,
            }
        );
        for bad in [
            &["tasks", "rename"][..],
            &["tasks", "rename", "task-1"],
            &["tasks", "rename", "task-1", "--auto", "name"],
        ] {
            assert!(parse_args(vec_s(bad)).is_err(), "{bad:?}");
        }

        assert_eq!(
            parse_args(vec_s(&["plugin", "reload"])).unwrap(),
            Command::PluginReload
        );
        assert_eq!(
            parse_args(vec_s(&[
                "plugin",
                "eject",
                "builtin:session-namer",
                "--force"
            ]))
            .unwrap(),
            Command::PluginEject {
                builtin: "session-namer".into(),
                force: true,
                dir: None,
            }
        );
        assert!(parse_args(vec_s(&["plugin", "eject", "dispatcher"])).is_err());
        assert!(parse_args(vec_s(&["plugin", "eject"])).is_err());

        assert_eq!(
            parse_args(vec_s(&["plugin", "new", "notify"])).unwrap(),
            Command::PluginNew {
                name: "notify".into(),
                scaffold: Scaffold::Events(vec!["task_lifecycle".into()]),
                force: false,
                dir: None,
            }
        );
        assert_eq!(
            parse_args(vec_s(&[
                "plugin",
                "new",
                "namer",
                "--capability",
                "name_task",
                "--dir",
                "/tmp/plugins"
            ]))
            .unwrap(),
            Command::PluginNew {
                name: "namer".into(),
                scaffold: Scaffold::Capability("name_task".into()),
                force: false,
                dir: Some(PathBuf::from("/tmp/plugins")),
            }
        );
        assert_eq!(
            parse_args(vec_s(&[
                "plugin",
                "new",
                "log",
                "--events",
                "limit_hit, task_removed"
            ]))
            .unwrap(),
            Command::PluginNew {
                name: "log".into(),
                scaffold: Scaffold::Events(vec!["limit_hit".into(), "task_removed".into()]),
                force: false,
                dir: None,
            }
        );
        for bad in [
            &["plugin", "new"][..],
            &["plugin", "new", "Bad Name"],
            &["plugin", "new", "x", "--events", "no_such_event"],
            &[
                "plugin",
                "new",
                "x",
                "--events",
                "limit_hit",
                "--capability",
                "name_task",
            ],
            &["plugin", "new", "x", "--nope"],
            &["plugin", "reload", "extra"],
        ] {
            assert!(parse_args(vec_s(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_dispatch_tasks_and_extracts_task_flag() {
        assert_eq!(
            parse_args(vec_s(&[
                "dispatch",
                "--project",
                "vapor",
                "--cwd",
                "/tmp/vapor",
                "--provider",
                "codex",
                "fix",
                "ci",
                "lint"
            ]))
            .unwrap(),
            Command::Dispatch {
                project: Some("vapor".to_string()),
                cwd: Some("/tmp/vapor".to_string()),
                provider: Some(ProviderKind::Codex),
                host_id: None,
                prompt: "fix ci lint".to_string(),
            }
        );
        assert_eq!(parse_args(vec_s(&["tasks"])).unwrap(), Command::Tasks);
        assert_eq!(
            parse_args(vec_s(&["dispatch", "--host", "host-1", "run tests"])).unwrap(),
            Command::Dispatch {
                project: None,
                cwd: None,
                provider: None,
                host_id: Some(HostId("host-1".to_string())),
                prompt: "run tests".to_string(),
            }
        );

        let mut args = vec_s(&["--task", "task-42", "--model", "opus"]);
        let tid = extract_task_flag(&mut args).unwrap();
        assert_eq!(tid.as_deref(), Some("task-42"));
        assert_eq!(args, vec_s(&["--model", "opus"]));

        let mut eq_args = vec_s(&["--task=task-99", "--verbose"]);
        let tid2 = extract_task_flag(&mut eq_args).unwrap();
        assert_eq!(tid2.as_deref(), Some("task-99"));
        assert_eq!(eq_args, vec_s(&["--verbose"]));

        let mut bad_args = vec_s(&["--task"]);
        assert!(extract_task_flag(&mut bad_args).is_err());
    }

    #[test]
    fn autopilot_is_on_by_default_and_switched_off_by_flag_or_environment() {
        let none = |_: &str| None;
        let mut args = vec_s(&["--model", "opus"]);
        assert_eq!(
            extract_autopilot_flags(&mut args, none),
            Autopilot {
                approve_folder: true,
                continue_turns: true
            }
        );
        assert_eq!(args, vec_s(&["--model", "opus"]));

        let mut args = vec_s(&["--no-auto-approve", "--resume", "--no-auto-continue"]);
        assert_eq!(
            extract_autopilot_flags(&mut args, none),
            Autopilot {
                approve_folder: false,
                continue_turns: false
            }
        );
        assert_eq!(args, vec_s(&["--resume"]));

        // The environment switches each off on its own. A value that does not plainly
        // say "on" counts as off: a person who wrote `disable` did not mean "enabled".
        for off in ["0", "false", "OFF", "no", "n", "disable", "nope"] {
            let env = |name: &str| (name == "VAPOR_AUTO_APPROVE").then(|| off.to_string());
            assert_eq!(
                extract_autopilot_flags(&mut Vec::new(), env),
                Autopilot {
                    approve_folder: false,
                    continue_turns: true
                },
                "{off}"
            );
        }
        for on in ["", " 1 ", "true", "On", "yes", "enabled"] {
            let env = |name: &str| (name == "VAPOR_AUTO_CONTINUE").then(|| on.to_string());
            assert_eq!(
                extract_autopilot_flags(&mut Vec::new(), env),
                Autopilot {
                    approve_folder: true,
                    continue_turns: true
                },
                "{on:?}"
            );
        }

        // After `--` everything is the provider's, including a look-alike flag.
        let mut args = vec_s(&["--", "--no-auto-approve"]);
        assert_eq!(
            extract_autopilot_flags(&mut args, none),
            Autopilot {
                approve_folder: true,
                continue_turns: true
            }
        );
        assert_eq!(args, vec_s(&["--", "--no-auto-approve"]));

        let env = |name: &str| match name {
            "VAPOR_AUTO_APPROVE" => Some(" Off ".to_string()),
            "VAPOR_AUTO_CONTINUE" => Some("1".to_string()),
            _ => None,
        };
        let mut args = Vec::new();
        assert_eq!(
            extract_autopilot_flags(&mut args, env),
            Autopilot {
                approve_folder: false,
                continue_turns: true
            }
        );
    }

    #[test]
    fn scans_local_plugin_toml_and_json_manifests() {
        let dir = std::env::temp_dir().join(format!("vapor-plugin-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let p1 = dir.join(".config/vapor/plugins/tokscale");
        let p2 = dir.join(".config/vapor/plugins/custom-reset");
        fs::create_dir_all(&p1).unwrap();
        fs::create_dir_all(&p2).unwrap();

        fs::write(
            p1.join("plugin.toml"),
            "name = \"tokscale\"\n\
             mode = \"hook\"\n\
             events = [\n\
               \"session_ended\",\n\
               \"handoff_committed\",\n\
             ]\n\
             command = [\"tokscale\", \"sync\"]\n",
        )
        .unwrap();
        fs::write(
            p2.join("plugin.json"),
            r#"{"name":"custom-reset","mode":"hook","capabilities":["claim_reset"],"command":["/bin/true"],"enabled":false}"#,
        )
        .unwrap();

        let plugins = scan_local_plugins(&dir);
        assert_eq!(plugins.len(), 2);
        assert_eq!(plugins[0].name, "custom-reset");
        assert_eq!(plugins[0].capabilities, vec!["claim_reset"]);
        assert!(!plugins[0].enabled);
        assert_eq!(plugins[1].name, "tokscale");
        assert_eq!(
            plugins[1].events,
            vec!["session_ended", "handoff_committed"]
        );
        assert!(plugins[1].enabled);

        // Hidden dot-directories are ignored, and the offline CLI list includes the built-in namer.
        let hidden = dir.join(".config/vapor/plugins/.hidden");
        fs::create_dir_all(&hidden).unwrap();
        fs::write(
            hidden.join("plugin.toml"),
            "name = \"hidden\"\ncommand = [\"/bin/true\"]\ncapabilities = [\"name_task\"]\n",
        )
        .unwrap();
        let listed = offline_plugin_list(&dir);
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].name, "builtin:session-namer");
        assert!(listed[0].builtin && listed[0].enabled);

        let _ = fs::remove_dir_all(&dir);
    }
}
