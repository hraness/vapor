# Extensions

A plugin is a folder with a manifest and a program. Vapor runs the program when something happens (an **event**), or asks it a question and uses the answer (a **capability**). There is nothing to compile and no API to link against: the program reads one line of JSON on stdin, or just its environment, and can be a ten-line shell script.

```
~/.config/vapor/plugins/
  notify/
    plugin.toml     what the plugin is and when to run it
    run.sh          the program
```

```bash
vapor plugin new notify                  # scaffold one that runs on task changes
vapor plugin new notify --events limit_hit,handoff_committed
vapor plugin new namer --capability name_task
vapor plugin eject session-namer         # an editable copy of a built-in (--dir overrides folder)
vapor plugin ls                          # what is loaded, and each one's last error
vapor plugin test notify                 # run it once with a sample event
vapor plugin reload                      # reread the folder now
```

Vapor rereads the plugins folder when a plugin folder or a manifest in it changes, within a second or two, so adding or editing a plugin needs no restart. The program is started fresh for every run, so an edit to your script applies the next time it runs.

## The manifest

`plugin.toml` (or `plugin.json` with the same fields):

```toml
name = "notify"
command = ["./run.sh"]            # ./ is this plugin's folder; a bare name is found on PATH
mode = "hook"                     # hook (default), worker, or mcp
events = ["task_lifecycle"]       # run for these events
capabilities = []                 # answer these questions
timeout_secs = 60                 # stop a run that takes longer
max_concurrency = 1               # runs of this plugin at the same time
enabled = true
```

Only `name` and `command` are required.

### Confining a native helper

Set `sandbox = "read-only"` for a single-process helper that reads its package, system executables
and runtime libraries. Set `sandbox = "private-data"` to also allow writes inside the package's
`data/` directory. Vapor passes the event over stdin and exposes the documented request variables
and a system PATH. Both policies block network access and spawning child processes. The daemon
continues to enforce the configured timeout and output limit.

macOS applies a Seatbelt profile. Linux x86-64 and arm64 require Landlock ABI 3 or newer and
seccomp filters. An unavailable policy fails the invocation before executing the plugin.
Existing manifests can opt in by adding the field.

## How a plugin runs

- Its working directory is its own folder, so it can keep files next to itself.
- Stdin carries one line of JSON: the event, or the question.
- The same facts are in the environment, so a shell script needs no JSON parser:

| Variable | Meaning |
| --- | --- |
| `VAPOR_EVENT` | The event or capability this run is for, such as `task_lifecycle` or `name_task` |
| `VAPOR_PLUGIN_DIR` | The plugin's folder |
| `VAPOR_PLUGIN_NAME` | The plugin's name |
| `VAPOR_DAEMON_URL` | Where the Vapor service listens. The `vapor` CLI reads it too, so `vapor tasks rename "$VAPOR_TASK_ID" ...` inside a plugin talks to the right service. |
| `VAPOR_TASK_ID`, `VAPOR_TASK_TITLE`, `VAPOR_TASK_PROMPT`, `VAPOR_TASK_CWD`, `VAPOR_TASK_STATE`, `VAPOR_TASK_PROJECT`, `VAPOR_TASK_PROVIDER`, `VAPOR_TASK_HEADLINE` | The task, for runs about one (`task_updated`, `task_lifecycle`, `name_task`). `VAPOR_TASK_STATE` is `launching`, `working`, `waiting`, `idle`, `exited` or `failed`. |
| `VAPOR_TRANSITION` | For `task_lifecycle`: what changed (below) |
| `VAPOR_TERMINAL_TITLE` | For `task_lifecycle` and `name_task`: the window title the client last set, without its status glyph |
| `VAPOR_NAME_REASON` | For `name_task`: `created`, `terminal_title`, `idle` or `unpinned` |

A value longer than 4096 bytes (a long prompt) is cut in the environment; stdin has it whole.

A plugin is your own program running as you. It is handed prompts, folders and account names, so do not print them where they should not go. Output is limited to 1 MiB per stream, and a run that outlives its deadline is stopped along with anything it started.

## Events

Nothing waits on an event plugin, and its output is ignored. If it exits non-zero or times out, the failure is recorded and shown by `vapor plugin ls`; Vapor carries on.

| Event | When |
| --- | --- |
| `task_lifecycle` | A task changed in a way worth acting on. One run per change, with `transition` (and `VAPOR_TRANSITION`) set to `created`, `state_changed`, `needs_you` (it is waiting on a person), `idle` (a turn finished), `exited` or `renamed`. The payload is `{"event":"task_lifecycle","transition":...,"task":{...},"previous_state":...,"previous_title":...,"terminal_title":...}`. |
| `task_updated`, `task_removed` | Every change to a task record, and its removal. Chattier than `task_lifecycle`. |
| `session_started`, `session_ended` | An agent session began or ended. |
| `limit_hit`, `handoff_committed` | An account hit its limit; the session moved to another account. |
| `reset_eligible` | A free reset can be claimed. |
| `lease_acquired`, `lease_released`, `account_updated`, `usage_observed`, `snapshot` | Account bookkeeping. |
| `*` | Every event above. |

## Capabilities

A capability plugin is asked a question and its answer is used. Each has a deadline; a plugin that fails, answers nonsense or is too slow is skipped and Vapor does what it would have done without it. The first enabled plugin that declares a capability gets it.

| Capability | Question | Answer | Deadline |
| --- | --- | --- | --- |
| `name_task` | What should this session be called? | `{"title": "..."}`, or plain text (the first non-empty line). `{}` or nothing keeps the current name. | 10 s |
| `route_dispatch` | Where should this dispatched task go? | See [programmable routing](programmable-routing.md). | 1.5 s |
| `select_account` | Which account should this session get? | See [programmable routing](programmable-routing.md). | 1 s |
| `claim_reset:<provider>` | Claim this account's free reset. | A claim result. | The manifest's timeout |

### Naming sessions

A session's name follows its work. In order:

1. **A name you set.** `vapor tasks rename <id> My name`, or rename in the Mac app. It is pinned: nothing automatic replaces it. `vapor tasks rename <id> --auto` unpins it.
2. **The namer.** Asked when a session appears, when the client changes its window title, when a turn finishes, and when a name is unpinned. The built-in namer, listed as `builtin:session-namer`, uses the client's own window title, with the status glyph, the app's name and the folder cleaned off.
3. **The prompt's first words**, or the folder for a session you started yourself, until the namer has something better.

Automatic renames happen at most once every few seconds per session, and the session's Rex pane is relabelled to match.

`name_task` gets `{"action":"name_task","reason":...,"task":{...},"signals":{"terminal_title":...,"prompt":...,"cwd":...,"headline":...,"state":...}}` on stdin.

### Changing a built-in: eject and edit

Built-ins are listed with the plugins (`vapor plugin ls`) and step aside when a plugin declares the same capability. To change how sessions are named:

```bash
vapor plugin eject session-namer
$EDITOR ~/.config/vapor/plugins/session-namer/name.sh
```

That writes a commented shell script that does what the built-in does. While the folder exists Vapor asks it instead, and `vapor plugin ls` shows the built-in as `replaced`. Delete the folder to go back. `eject` never overwrites a folder that is already there unless you pass `--force`.

## Examples

[`examples/plugins`](../examples/plugins) has three small ones: a desktop notification when a session needs you, a namer that puts the project in front of the topic, and a dated journal of what each session did.

A namer in four lines:

```sh
#!/bin/sh
# plugin.toml: name = "namer", command = ["./run.sh"], capabilities = ["name_task"]
[ -n "$VAPOR_TERMINAL_TITLE" ] && printf '%s: %s\n' "$VAPOR_TASK_PROJECT" "$VAPOR_TERMINAL_TITLE"
```

## Over HTTP

`GET /v1/plugins` lists plugins and built-ins (`builtin`, `enabled`, `last_error`, `last_run_secs`). `POST /v1/plugins/reload` rereads the folder. `POST /v1/plugins/{name}/test` runs one with a sample event. These three are local only: they are not reachable through Cloud Relay.

A lens granted `session.detail.footer` can add a summary beneath the selected session.
A lens granted `composer.text_transforms` can offer `ActionButton` nodes with IDs
`composer.trim`, `composer.quote`, or `composer.bullets`. Select an action to edit the draft
in place. The terminal shows its F3, F4, or F5 shortcut alongside the supplied label.
The host edits the text locally. Sending still requires the ordinary composer action.

A page can return `{kind:"isolated_web_surface", title, html, height_pt}` after the device
grants both its page or slot and the additional `web.surface` UI permission. The runtime
binds the document to its actual publisher. Titles accept up to 160 UTF-8 bytes and HTML
up to 32 KiB. Heights range from 64 to 600 points. Apple clients serve the document from
an ephemeral custom scheme with network access disabled. The terminal displays its title.

### Account, project and Forum post facets

Daemon snapshots expose an optional `facets` map on accounts, projects and Forum posts. Read one entry with
`GET /v1/facets/{kind}/{id}?namespace=example%2Fcolor`. Replace that entry with a PATCH to the same URL
and a JSON body of `{"value":{"color":"purple"}}`. A null value removes the entry. Missing entries return
404 and successful writes return 204. These authenticated host routes accept an optional `host_id`.
Use `account` with the account ID, `forum_post` with the post ID, or `project` with the opaque
`facet_id` returned by `/v1/projects`. A project under the home directory retains its identity across
machines with the same relative checkout path, including machines with different home directories.

Each namespace has a separate durable last-write clock and outbox entry. Forum post text stays
append-only. A facet update transports its entity key, namespace and value only. Provider profiles,
account configuration and project paths stay on the host. The sync worker binds the SQLite database
to its verified relay account before uploading or applying any changes.

### Install a signed workspace package

List published packages with `vapor plugin registry list`. The version, publisher and SHA-256 identify an immutable package. Preview it before installing.

```sh
vapor plugin registry preview <id> <version> <sha256>
vapor plugin registry install <id> <version> <sha256> <approval-token> --approve
```

The preview shows the requested capabilities and the permissions the package would gain on this device. An installation uses the token from that preview. A changed local grant or installed revision requires a fresh preview. The official index is published at `https://registry.vapor.town/index.json`. Clients verify the digest, signed source, declared permissions and pinned first-party publisher before installation.

When account sync is enabled, other devices can discover a signed package as an offer. Each device approves its own copy. A paired client can obtain the original verified bytes from its selected host at `GET /v1/registry/blobs/<sha256>.vpkg`. That endpoint returns the publisher, SHA-256, byte count and Base64-encoded package data. The public registry serves immutable package files directly.

The published package also has a detached signature at `blobs/<sha256>.vpkg.minisig`. Pin `registry/publisher.minisign.pub` from the verified Vapor release source and run `minisign -V -H -p publisher.minisign.pub -m <sha256>.vpkg` with both files in the same directory.

### Open an approved workspace page

In the terminal, press **4** for Plugins. Select a page with **j/k**, open it with **Enter**,
and return to the catalog with **Esc**. A catalog refresh discards removed pages. When using
a paired relay, select a host session first or supply its exact `VAPOR_HOST_ID`. The catalog
and opened page use the same host. Lifecycle hook plugins remain visible below workspace pages.

Native clients read `GET /v1/ui/pages` and `GET /v1/ui/pages/{id}`. The paired relay exposes
these routes under `/api/relay` and requires `host_id`. Discovery returns `id`, `title`, and
`plugin_id` for pages with a local `workspace.pages` grant. A generic page render receives
`{ "page_id": "<id>" }` and returns a ViewNode. The reserved `forum` page can render a
private Forum snapshot when its current publisher is pinned. The runtime admits only the
bundled Forum or a signed personal Forum fork with the local `@vapor/forum` read grant.

Mouse users can select a session or page, scroll with the wheel, open a session menu
with right-click, and return from a compact detail using the back control. The terminal
shows an Open in Vapor link for web surfaces on a verified Mac loopback or selected
paired host. Its destination comes from the signed page catalog.
