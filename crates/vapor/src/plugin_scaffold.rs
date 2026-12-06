//! Plugin starting points: `vapor plugin eject` writes an editable copy of a built-in, and
//! `vapor plugin new` a small commented plugin to fill in.

use std::fs;
use std::path::{Path, PathBuf};

/// The built-ins that can be ejected, by the name after `builtin:`.
pub const EJECTABLE: &[&str] = &["session-namer", "bonsai-namer", "forum"];

/// Events a plugin can subscribe to in `events = [...]`.
pub const KNOWN_EVENTS: &[&str] = &[
    "task_lifecycle",
    "task_updated",
    "task_removed",
    "session_started",
    "session_ended",
    "limit_hit",
    "handoff_committed",
    "reset_eligible",
    "lease_acquired",
    "lease_released",
    "account_updated",
    "usage_observed",
    "snapshot",
    "*",
];

/// Capabilities a plugin can answer in `capabilities = [...]` (plus `claim_reset:<provider>`).
pub const KNOWN_CAPABILITIES: &[&str] = &[
    "name_task",
    "route_dispatch",
    "select_account",
    "claim_reset:<provider>",
];

/// `plugin.toml` of the ejected session namer.
pub const SESSION_NAMER_MANIFEST: &str = r#"# session-namer: names each session after what it is working on.
#
# This is your own copy of Vapor's built-in namer (`builtin:session-namer`). While this
# folder exists Vapor asks name.sh instead of the built-in. Edit name.sh however you like:
# the next rename uses it, with no restart. To go back to the built-in, delete this folder
# or set `enabled = false`.
#
#   vapor plugin ls      shows which namer is active, and the last error if one failed
#   vapor plugin reload  rereads this file right away (it is also picked up by itself)

name = "session-namer"
command = ["./name.sh"]
capabilities = ["name_task"]

# The built-in namer answers instead when name.sh takes longer than this.
timeout_secs = 5
"#;

/// `name.sh` of the ejected session namer: the built-in's behavior for the common cases.
pub const SESSION_NAMER_SCRIPT: &str = r#"#!/bin/sh
# Names a session. Vapor runs this each time a session's name may need to change, from
# this folder, with what it knows in the environment:
#
#   VAPOR_NAME_REASON     why now: created, terminal_title, idle or unpinned
#   VAPOR_TERMINAL_TITLE  the window title the client (Claude Code, Codex, ...) last set
#   VAPOR_TASK_TITLE      the session's current name
#   VAPOR_TASK_PROMPT     the prompt it was started with (empty when started by hand)
#   VAPOR_TASK_CWD        its folder
#   VAPOR_TASK_STATE      launching, working, waiting, idle, exited or failed
#   VAPOR_TASK_ID  VAPOR_TASK_PROJECT  VAPOR_TASK_PROVIDER  VAPOR_TASK_HEADLINE
#   VAPOR_PLUGIN_DIR      this folder
#   VAPOR_DAEMON_URL      where the Vapor daemon listens
#
# The same facts arrive as one line of JSON on stdin, {"task": ..., "signals": ...}, for
# programs that would rather parse that.
#
# Print the new name (or {"title": "..."}) to rename the session. Print nothing to keep
# its current name. A name someone set by hand is never replaced: Vapor does not ask
# while one is pinned. If this script fails, the built-in namer answers instead and
# `vapor plugin ls` shows why.

title=$VAPOR_TERMINAL_TITLE

# One line with single spaces and no control characters.
title=$(printf '%s' "$title" | tr -d '\000-\010\013-\037\177' | tr -s '[:space:]' ' ')
title=${title# }
title=${title% }

# 1. Clients animate a status glyph in front of the title ("✳ ", "◐ ", "⠙ "). Drop a short
#    first word that has no letter or digit in it.
strip_glyph() {
  case "$title" in
    *" "*)
      first=${title%% *}
      case "$first" in
        *[A-Za-z0-9]*) ;;
        *) [ "${#first}" -le 4 ] && title=${title#* } ;;
      esac
      ;;
  esac
}
strip_glyph
strip_glyph

# 2. Codex appends the folder: "<thread name> | <folder>".
folder=${VAPOR_TASK_CWD%/}
folder=${folder##*/}
if [ -n "$folder" ]; then
  title=${title%" | $folder"}
fi

# 3. A title that is just the app's name, the folder, or a lone glyph says nothing about
#    the work: keep the current name.
lower=$(printf '%s' "$title" | tr '[:upper:]' '[:lower:]')
case "$lower" in
  "" | "claude code" | claude | codex | "openai codex" | antigravity | agy | vapor) exit 0 ;;
esac
[ "$title" = "$folder" ] && exit 0
case "$title" in
  *[A-Za-z0-9]*) ;;
  *) [ "${#title}" -le 4 ] && exit 0 ;;
esac

# 4. Keep it short: at most 48 characters, cut at a word. (Titles with characters outside
#    plain ASCII are left as they are; Vapor caps any name at 80 characters itself.)
max=48
case "$title" in
  *[!\ -~]*) ;;
  *)
    if [ "${#title}" -gt "$max" ]; then
      title=$(printf '%s' "$title" | cut -c1-$((max - 1)))
      case "$title" in
        *" "*)
          head=${title% *}
          [ "${#head}" -ge $((max / 2)) ] && title=$head
          ;;
      esac
      while :; do
        case "$title" in
          *[\ ,\;:\|-]) title=${title%?} ;;
          *) break ;;
        esac
      done
      title="$title…"
    fi
    ;;
esac

printf '%s\n' "$title"
"#;

/// What `vapor plugin new` scaffolds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scaffold {
    /// Runs for each of these events; nothing waits on it.
    Events(Vec<String>),
    /// Answers a question the daemon asks, such as `name_task`.
    Capability(String),
}

/// One file of a scaffolded plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScaffoldFile {
    pub name: &'static str,
    pub contents: String,
    pub executable: bool,
}

/// Checks a plugin (folder) name: lowercase letters, digits, `-` and `_`, starting with a
/// letter or digit.
pub fn validate_plugin_name(name: &str) -> Result<(), String> {
    let ok_chars = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    let ok_start = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if name.is_empty() || name.len() > 48 || !ok_chars || !ok_start {
        return Err(format!(
            "`{name}` is not a usable plugin name: use lowercase letters, digits, `-` and `_` \
             (at most 48), starting with a letter or digit"
        ));
    }
    Ok(())
}

/// Checks the names given to `--events`.
pub fn validate_events(events: &[String]) -> Result<(), String> {
    if events.is_empty() {
        return Err("`--events` needs at least one event name".to_string());
    }
    for event in events {
        if !KNOWN_EVENTS.contains(&event.as_str()) {
            return Err(format!(
                "unknown event `{event}` (events: {})",
                KNOWN_EVENTS.join(", ")
            ));
        }
    }
    Ok(())
}

/// Checks the capability name given to `--capability`.
pub fn validate_capability(capability: &str) -> Result<(), String> {
    let valid = matches!(
        capability,
        "name_task" | "route_dispatch" | "select_account"
    ) || capability
        .strip_prefix("claim_reset:")
        .is_some_and(|provider| validate_plugin_name(provider).is_ok());
    if !valid {
        return Err(format!(
            "unknown capability `{capability}` (capabilities: {})",
            KNOWN_CAPABILITIES.join(", ")
        ));
    }
    Ok(())
}

/// The files of the ejected copy of a built-in.
pub fn eject_files(builtin: &str) -> Result<Vec<ScaffoldFile>, String> {
    match builtin.strip_prefix("builtin:").unwrap_or(builtin) {
        "session-namer" => Ok(vec![
            ScaffoldFile {
                name: "plugin.toml",
                contents: SESSION_NAMER_MANIFEST.to_string(),
                executable: false,
            },
            ScaffoldFile {
                name: "name.sh",
                contents: SESSION_NAMER_SCRIPT.to_string(),
                executable: true,
            },
        ]),
        name @ ("forum" | "bonsai-namer") => Ok(vec![ScaffoldFile {
            name: "plugin.ts",
            executable: false,
            contents: match name {
                "forum" => include_str!("../../vapor-app-core/plugins/forum-plugin.ts"),
                _ => include_str!("../../vapor-app-core/plugins/bonsai-namer.ts"),
            }
            .into(),
        }]),
        other => Err(format!(
            "`{other}` is not a built-in that can be ejected (built-ins: {})",
            EJECTABLE.join(", ")
        )),
    }
}

const ENV_NOTES: &str = r#"#   VAPOR_EVENT        what this run is for
#   VAPOR_PLUGIN_DIR   this folder (also the working directory)
#   VAPOR_DAEMON_URL   where the Vapor daemon listens, for calling its HTTP API
#   VAPOR_TASK_ID  VAPOR_TASK_TITLE  VAPOR_TASK_PROMPT  VAPOR_TASK_CWD  VAPOR_TASK_STATE
#   VAPOR_TASK_PROJECT  VAPOR_TASK_PROVIDER  VAPOR_TASK_HEADLINE   (when it is about a task)"#;

/// The files `vapor plugin new <name>` writes.
pub fn new_plugin_files(name: &str, scaffold: &Scaffold) -> Vec<ScaffoldFile> {
    let header = format!(
        "# {name}: a Vapor plugin. `vapor plugin ls` shows whether it loaded and its last \
         error;\n# edits to run.sh apply on its next run, and edits to this file are picked \
         up by themselves.\n\nname = \"{name}\"\ncommand = [\"./run.sh\"]\n"
    );
    let (manifest, script) = match scaffold {
        Scaffold::Events(events) => {
            let list = events
                .iter()
                .map(|event| format!("\"{event}\""))
                .collect::<Vec<_>>()
                .join(", ");
            (
                format!(
                    "{header}events = [{list}]\n\n# Runs of this plugin at the same time, at most.\nmax_concurrency = 1\n"
                ),
                format!(
                    r#"#!/bin/sh
# Runs once for each event listed in plugin.toml. Nothing waits on it and its output is
# ignored; a failure is recorded and shown by `vapor plugin ls`.
#
# The event is one line of JSON on stdin. The useful parts are also in the environment:
#
{ENV_NOTES}
#   VAPOR_TRANSITION   for task_lifecycle: created, state_changed, needs_you, idle,
#                      exited or renamed
#   VAPOR_TERMINAL_TITLE  for task_lifecycle: the window title the client last set

read -r event

# Replace this with what you want to happen. As written it keeps a small log.
printf '%s %s %s %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$VAPOR_EVENT" \
  "${{VAPOR_TRANSITION:--}}" "${{VAPOR_TASK_TITLE:--}}" >> events.log
"#
                ),
            )
        }
        Scaffold::Capability(capability) if capability == "name_task" => (
            format!(
                "{header}capabilities = [\"name_task\"]\n\n# The built-in namer answers instead when run.sh takes longer than this.\ntimeout_secs = 5\n"
            ),
            format!(
                r#"#!/bin/sh
# Names a session. While this plugin is enabled Vapor asks it instead of the built-in
# namer (`vapor plugin eject session-namer` writes a copy of that one to start from).
#
# Print the new name (or {{"title": "..."}}) to rename the session; print nothing to keep
# its current name. A name someone set by hand is never replaced.
#
# The request is one line of JSON on stdin, {{"task": ..., "signals": ...}}. The same
# facts are in the environment:
#
{ENV_NOTES}
#   VAPOR_NAME_REASON     why now: created, terminal_title, idle or unpinned
#   VAPOR_TERMINAL_TITLE  the window title the client last set

# Replace this with your own naming. As written it uses the client's window title.
if [ -n "$VAPOR_TERMINAL_TITLE" ]; then
  printf '%s\n' "$VAPOR_TERMINAL_TITLE"
fi
"#
            ),
        ),
        Scaffold::Capability(capability) => (
            format!("{header}capabilities = [\"{capability}\"]\ntimeout_secs = 5\n"),
            format!(
                r#"#!/bin/sh
# Answers `{capability}`. The request is one line of JSON on stdin; the answer is one
# line of JSON on stdout. An empty object leaves Vapor's own decision as it is. See
# docs/programmable-routing.md and docs/extensions.md for the request and answer fields.
#
{ENV_NOTES}

cat >/dev/null
echo '{{}}'
"#
            ),
        ),
    };
    vec![
        ScaffoldFile {
            name: "plugin.toml",
            contents: manifest,
            executable: false,
        },
        ScaffoldFile {
            name: "run.sh",
            contents: script,
            executable: true,
        },
    ]
}

/// Writes a plugin's files into `plugins_dir/<name>/`. An existing folder is left alone
/// unless `force`, which replaces the listed files and keeps everything else in it.
pub fn write_plugin(
    plugins_dir: &Path,
    name: &str,
    files: &[ScaffoldFile],
    force: bool,
) -> Result<PathBuf, String> {
    let dir = plugins_dir.join(name);
    if fs::symlink_metadata(&dir).is_ok() && !force {
        return Err(format!(
            "{} already exists; edit it there, or pass --force to replace its files",
            dir.display()
        ));
    }
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::remove_file(&dir)
            .map_err(|e| format!("cannot replace symlink {}: {e}", dir.display()))?;
    }
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    for file in files {
        let path = dir.join(file.name);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            fs::remove_file(&path)
                .map_err(|e| format!("cannot replace symlink {}: {e}", path.display()))?;
        }
        fs::write(&path, &file.contents)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        #[cfg(unix)]
        if file.executable {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("cannot make {} executable: {e}", path.display()))?;
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vapor-scaffold-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn run_namer(dir: &Path, terminal_title: &str, cwd: &str) -> String {
        let out = std::process::Command::new("./name.sh")
            .current_dir(dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("VAPOR_TERMINAL_TITLE", terminal_title)
            .env("VAPOR_TASK_CWD", cwd)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run name.sh");
        assert!(
            out.status.success(),
            "name.sh failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn ejected_session_namer_answers_like_the_built_in() {
        let plugins = temp_dir("eject");
        let files = eject_files("session-namer").unwrap();
        let dir = write_plugin(&plugins, "session-namer", &files, false).unwrap();

        let cwd = "/Users/dev/src/vapor";
        for title in [
            "✳ Claude Code",
            "Claude Code",
            "",
            "✳",
            "◐ Ok reply",
            "⠙ tidy the changelog | vapor",
            "⠹ vapor",
            "vapor",
            "Fix\tthe   router ",
            "compare with | other",
            "reply with just the word ok, nothing else at all and then stop please",
            "a-very-long-single-word-title-that-keeps-going-and-going-without-any-space",
            "3 things to fix",
        ] {
            let built_in = vapor_core::builtin_session_name(&vapor_core::NameSignals {
                terminal_title: Some(title.to_string()),
                cwd: cwd.to_string(),
                ..Default::default()
            })
            .unwrap_or_default();
            assert_eq!(run_namer(&dir, title, cwd), built_in, "title {title:?}");
        }
        // The manifest is one the daemon accepts, and names the capability.
        assert!(SESSION_NAMER_MANIFEST.contains("capabilities = [\"name_task\"]"));
        assert!(SESSION_NAMER_MANIFEST.contains("command = [\"./name.sh\"]"));
        fs::remove_dir_all(plugins).unwrap();
    }

    #[test]
    fn an_existing_plugin_folder_is_only_replaced_with_force() {
        let plugins = temp_dir("force");
        let files = eject_files("builtin:session-namer").unwrap();
        let dir = write_plugin(&plugins, "session-namer", &files, false).unwrap();
        fs::write(dir.join("name.sh"), "#!/bin/sh\necho mine\n").unwrap();
        fs::write(dir.join("notes.txt"), "keep me").unwrap();

        let err = write_plugin(&plugins, "session-namer", &files, false).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(
            fs::read_to_string(dir.join("name.sh")).unwrap(),
            "#!/bin/sh\necho mine\n",
            "the edited copy is untouched"
        );

        write_plugin(&plugins, "session-namer", &files, true).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("name.sh")).unwrap(),
            SESSION_NAMER_SCRIPT
        );
        assert_eq!(
            fs::read_to_string(dir.join("notes.txt")).unwrap(),
            "keep me"
        );
        assert!(eject_files("dispatcher").is_err());
        fs::remove_dir_all(plugins).unwrap();
    }

    #[test]
    fn new_plugins_are_scaffolded_for_events_and_capabilities() {
        assert!(validate_plugin_name("my-notifier_2").is_ok());
        for bad in ["", "Notify", "-x", "a b", "builtin:session-namer", "../x"] {
            assert!(validate_plugin_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_events(&["task_lifecycle".into(), "limit_hit".into()]).is_ok());
        assert!(validate_events(&["task_lifecyle".into()]).is_err());
        assert!(validate_events(&[]).is_err());

        for good in [
            "name_task",
            "route_dispatch",
            "select_account",
            "claim_reset:claude",
            "claim_reset:codex",
        ] {
            assert!(validate_capability(good).is_ok(), "{good:?}");
        }
        for bad in [
            "",
            "task_name",
            "claim_reset",
            "claim_reset:",
            "claim_reset:../x",
            "name_task\"\ncommand = [\"/bin/sh",
            "name_task\nid",
        ] {
            assert!(validate_capability(bad).is_err(), "{bad:?}");
        }

        let events = new_plugin_files(
            "notify",
            &Scaffold::Events(vec!["task_lifecycle".into(), "limit_hit".into()]),
        );
        assert_eq!(events[0].name, "plugin.toml");
        assert!(events[0].contents.contains("name = \"notify\""));
        assert!(
            events[0]
                .contents
                .contains("events = [\"task_lifecycle\", \"limit_hit\"]")
        );
        assert!(events[1].executable);
        assert!(events[1].contents.starts_with("#!/bin/sh\n"));
        assert!(events[1].contents.contains("${VAPOR_TRANSITION:--}"));

        let namer = new_plugin_files("namer", &Scaffold::Capability("name_task".into()));
        assert!(namer[0].contents.contains("capabilities = [\"name_task\"]"));
        assert!(namer[1].contents.contains("{\"title\": \"...\"}"));

        let router = new_plugin_files("router", &Scaffold::Capability("route_dispatch".into()));
        assert!(
            router[0]
                .contents
                .contains("capabilities = [\"route_dispatch\"]")
        );
        assert!(router[1].contents.contains("echo '{}'"));
    }
}
