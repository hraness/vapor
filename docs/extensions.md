# Extensions

A plugin is a directory containing a manifest and an executable. Vapor invokes the plugin on stdin when a lifecycle event occurs (an **event**), or queries it synchronously and applies the response (a **capability**). No SDK or compilation step is required: the executable reads one JSON line from stdin (or reads its environment variables) and can be a short shell script.

```text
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

Vapor watches `~/.config/vapor/plugins/` and reloads manifests within 1 to 2 seconds whenever a plugin directory or manifest changes, with no daemon restart. Each invocation spawns a fresh process, so edits to your script take effect on the next run.

## The manifest

`plugin.toml` (or `plugin.json` with the same fields):

```toml
name = "notify"
command = ["./run.sh"]            # ./ is this plugin's folder; a bare name is found on PATH
mode = "hook"                     # hook (default; worker and mcp are reserved metadata modes, not spawned by vapord)
events = ["task_lifecycle"]       # run for these events
capabilities = []                 # answer these questions
timeout_secs = 60                 # stop a run that takes longer
max_concurrency = 1               # runs of this plugin at the same time
enabled = true
```

Only `name` and `command` are required.

### Confining a native helper

Set `sandbox = "read-only"` for a single-process helper that reads its package, system executables, and runtime libraries. Set `sandbox = "private-data"` to also allow writes inside the package's `data/` directory. Vapor passes the event over stdin and exposes the documented request variables and a system `PATH`. Both policies block network access and spawning child processes while enforcing the configured timeout and output limit.

macOS applies a Seatbelt profile; Linux x86_64 and ARM64 require Landlock ABI 3 or newer and seccomp filters. An unavailable policy fails the invocation before executing the plugin. Manifests opt in by adding the `sandbox` field.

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
| `VAPOR_TASK_ID`, `VAPOR_TASK_TITLE`, `VAPOR_TASK_PROMPT`, `VAPOR_TASK_CWD`, `VAPOR_TASK_STATE`, `VAPOR_TASK_PROJECT`, `VAPOR_TASK_PROVIDER`, `VAPOR_TASK_HEADLINE` | The task, for runs about one (`task_updated`, `task_lifecycle`, `name_task`). `VAPOR_TASK_STATE` is `launching`, `working`, `waiting`, `idle`, `exited`, or `failed`. |
| `VAPOR_TRANSITION` | For `task_lifecycle`: what changed (below) |
| `VAPOR_TERMINAL_TITLE` | For `task_lifecycle` and `name_task`: the window title the client last set, without its status glyph |
| `VAPOR_NAME_REASON` | For `name_task`: `created`, `terminal_title`, `idle`, or `unpinned` |

A value longer than 4096 bytes (a long prompt) is cut in the environment; stdin has it whole.

A plugin is your own program running as you. It is handed prompts, folders, and account names, so do not print them where they should not go. Output is limited to 1 MiB per stream, and a run that outlives its deadline is stopped along with anything it started.

## Events

Event plugins run asynchronously and their stdout is ignored. If an invocation exits non-zero or exceeds its timeout, `vapord` records the error in `vapor plugin ls` and continues normal operation.

| Event | When |
| --- | --- |
| `task_lifecycle` | A task changed in a way worth acting on. One run per change, with `transition` (and `VAPOR_TRANSITION`) set to `created`, `state_changed`, `needs_you` (it is waiting on a person), `idle` (a turn finished), `exited`, or `renamed`. The payload is `{"event":"task_lifecycle","transition":...,"task":{...},"previous_state":...,"previous_title":...,"terminal_title":...}`. |
| `task_updated`, `task_removed` | Every change to a task record, and its removal. Chattier than `task_lifecycle`. |
| `session_started`, `session_ended` | An agent session began or ended. |
| `limit_hit`, `handoff_committed` | An account hit its limit; the session moved to another account. |
| `reset_eligible` | A free reset can be claimed. |
| `lease_acquired`, `lease_released`, `account_updated`, `usage_observed`, `snapshot` | Account bookkeeping. |
| `*` | Every event above. |

## Capabilities

A capability plugin receives a JSON request on stdin and returns one response line on stdout within its deadline. If a plugin exits non-zero, returns invalid JSON, or times out, `vapord` skips it and falls back to the built-in behavior. The first enabled plugin declaring a capability handles it.

| Capability | Question | Answer | Deadline |
| --- | --- | --- | --- |
| `name_task` | What should this session be called? | `{"title": "..."}`, or raw text (the first non-empty line). `{}` or empty output keeps the current name. | 10 s |
| `route_dispatch` | Where should this dispatched task go? | See [programmable routing](programmable-routing.md). | 1.5 s |
| `select_account` | Which account should this session get? | See [programmable routing](programmable-routing.md). | 1 s |
| `claim_reset:<provider>` | Claim this account's free reset. | A claim result. | The manifest's timeout |

### Naming sessions

Session titles resolve in priority order:

1. **Pinned name.** Run `vapor tasks rename <id> "My name"`, or press `⌘R` in `Vapor.app`. Automatic naming skips pinned sessions until you run `vapor tasks rename <id> --auto`.
2. **Capability namer (`name_task`).** Invoked when a session starts, updates its terminal window title, finishes a turn, or unpins its name. The built-in namer (`builtin:session-namer`) strips status glyphs, client names, and directory prefixes from the terminal title.
3. **Initial fallback.** Uses the opening words of the prompt (or the working directory name for interactive sessions) until `name_task` returns a title.

Automatic renames throttle to once every few seconds per session and update the matching Rex pane label.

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

## Over HTTP, UI slots, and signed packages

`GET /v1/plugins` lists plugins and built-ins (`builtin`, `enabled`, `last_error`, `last_run_secs`). `POST /v1/plugins/reload` rereads the folder. `POST /v1/plugins/{name}/test` runs one with a sample event. These three are local only: they are not reachable through Cloud Relay.

A lens granted `session.detail.footer` can add a summary beneath the selected session. A lens granted `composer.text_transforms` can offer `ActionButton` nodes with IDs `composer.trim`, `composer.quote`, or `composer.bullets`. Select an action to edit the draft in place; the terminal displays its `F3`, `F4`, or `F5` shortcut alongside the label, and sending uses the standard composer action.

A page can return `{kind:"isolated_web_surface", title, html, height_pt}` once the device grants both its page or slot and the `web.surface` UI permission. The runtime binds the document to its publisher, capping titles at 160 UTF-8 bytes, HTML at 32 KiB, and heights between 64 and 600 points. Apple clients serve the document from an ephemeral custom scheme with network access disabled, while the terminal displays its title.

### Account, project, and Forum post facets

Daemon snapshots expose an optional `facets` map on accounts, projects, and Forum posts. Read one entry with `GET /v1/facets/{kind}/{id}?namespace=example%2Fcolor`, or replace it with `PATCH` to the same URL and body `{"value":{"color":"purple"}}` (`null` removes the entry; missing entries return `404` and writes return `204`). Authenticated host routes accept an optional `host_id`. Use `account` with the account ID, `forum_post` with the post ID, or `project` with the opaque `facet_id` returned by `/v1/projects` (projects under `$HOME` keep their identity across machines sharing the same relative checkout path).

Each namespace tracks its own durable last-write clock and outbox entry while keeping Forum post bodies append-only. Facet updates sync only the entity key, namespace, and value; provider profiles, account configuration, and filesystem paths stay on the host, and the sync worker verifies the relay account binding before uploading or applying deltas.

### Install a signed workspace package

List published packages with `vapor plugin registry list` (each version, publisher, and SHA-256 identifies an immutable bundle), then preview and install:

```sh
vapor plugin registry preview <id> <version> <sha256>
vapor plugin registry install <id> <version> <sha256> <approval-token> --approve
```

`preview` displays the requested capabilities and permissions on this device and issues an approval token bound to the current grant state. Clients verify the SHA-256 digest, Ed25519-signed source, declared permissions, and pinned first-party publisher from `https://registry.vapor.town/index.json` before installation.

When account sync is enabled, other paired devices see installed packages as offers, approve their own copy independently, and can fetch verified bytes from `GET /v1/registry/blobs/<sha256>.vpkg` or directly from the public registry. Published bundles also carry a detached signature at `blobs/<sha256>.vpkg.minisig`; verify offline with `minisign -V -H -p publisher.minisign.pub -m <sha256>.vpkg` using `registry/publisher.minisign.pub`.

### Open an approved workspace page

In `vapor tui`, press **4** for Plugins, select a page with **j/k**, open it with **Enter**, and return to the catalog with **Esc**. Refreshing the catalog removes uninstalled pages, while lifecycle hook plugins stay listed below workspace pages. On a paired relay, select a host session first or set `VAPOR_HOST_ID` so the catalog and opened page target the same host.

Native clients read `GET /v1/ui/pages` and `GET /v1/ui/pages/{id}` (exposed under `/api/relay` with `host_id` on Cloud Relay). Discovery returns `id`, `title`, and `plugin_id` for pages holding a local `workspace.pages` grant; rendering sends `{"page_id":"<id>"}` and returns a `ViewNode`. The reserved `forum` page renders a private Forum snapshot only for the bundled Forum or a signed personal Forum fork holding the local `@vapor/forum` read grant.

Mouse input selects sessions or pages, scrolls with the wheel, opens session menus on right-click, and navigates back from compact detail views. On a verified Mac loopback or selected paired host, the terminal displays an **Open in Vapor** link for `isolated_web_surface` pages using the destination from the signed page catalog.
