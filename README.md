<p align="center">
  <a href="https://vapor.town">
    <img alt="Vapor" src="https://vapor.town/studio-icons/vapor.svg" width="80" height="80" />
  </a>
</p>

<h1 align="center">Vapor</h1>

<p align="center">
  Vapor pools your local Claude Code, Codex, and Antigravity subscriptions behind one CLI and daemon (<code>vapor</code> + <code>vapord</code>), rotating rate-limited sessions in place on macOS and Linux (FSL-1.1-MIT).
  <br /><br />
  <a href="#install">Install</a>
  ·
  <a href="#quickstart">Quickstart</a>
  ·
  <a href="#how-vapor-routes-sessions">How it works</a>
  ·
  <a href="#cli-reference">CLI</a>
  ·
  <a href="#limits">Limits</a>
  ·
  <a href="#vapor-suite">Suite</a>
  ·
  <a href="https://vapor.town/docs/getting-started">Docs</a>
  ·
  <a href="https://vapor.town">vapor.town</a>
</p>

<p align="center">
  <img alt="Vapor menu beside a terminal running Claude Code and Codex in split panes, with active sessions and 5-hour and weekly usage meters." src="docs/images/menu-and-terminal.png" width="100%" />
</p>

## How Vapor routes sessions

- **Pools your local subscriptions.** Run `vapor claude`, `vapor codex`, or `vapor agy` in any terminal; `vapord` assigns the account with the most 5-hour and weekly headroom.
- **Rotates in the same pane.** At a quota limit, Vapor confirms the stalled CLI has exited and starts your next ready account with a 20-turn handoff file.
- **Dispatches into 2×2 Rex tabs.** `vapor dispatch` and `Vapor.app` (`⌘⇧V`) tile four panes per tab in [Rex](https://www.superlogical.com/rex), Superlogical's programmable terminal, reusing exited panes first.
- **Supervises running sessions.** Approves launch-folder trust prompts, retries transient API errors with exponential backoff, redeems banked Codex resets, and tracks sessions waiting on you.

Free on one machine under [FSL-1.1-MIT](LICENSE). [Vapor Pro](https://vapor.town/pricing) ($10/month) links multiple Macs, Linux hosts, and iPhone over Cloud Relay.

## Install

**Mac menu bar app + CLI** (Apple silicon, macOS 14 or later):

```bash
curl -fsSL https://raw.githubusercontent.com/vaportown/vapor-mac/main/scripts/install.sh | sh -s -- --with-vapor
```

**CLI only** (Apple silicon macOS, Linux x86_64, and Linux ARM64):

```bash
curl -fsSL https://raw.githubusercontent.com/vaportown/vapor/main/scripts/install.sh | sh
```

The installer places `vapor`, `vapord`, and `vapor-plugin-host` in `~/.local/bin` (override with `VAPOR_INSTALL_DIR`). From source: `cargo install --git https://github.com/vaportown/vapor.git vapor vapord`.

## Quickstart

1. Start the local `vapord` service.
2. Import your local CLI sign-ins.
3. Launch Claude Code on the subscription with the most headroom.

```bash
vapor daemon install
vapor pool import
vapor claude
```

Vapor checks the provider CLIs and supported local profile managers. Run the import again after signing in or switching accounts. The result shows which seats were added, which share a subscription, and which need attention.

```text
Claude (default) · claude · Added to the pool
Studio · codex · Already in the pool
Work · codex · Verify with `vapor pool qualify <managed-codex-id>`
```

Codex sessions on managed accounts use the work profile's assigned host and session lock. A personal copy of a work login shares that subscription. Antigravity uses one active login per host. On supported CLI versions, the local account view shows the Google email and plan reported by the native status line.

Run `vapor pool status` at any time to inspect enrolled accounts, readiness, and active session counts. On Linux, start the daemon with `vapord --state ~/.config/vapor/pool.json &` in place of `vapor daemon install`.

`vapord` polls 5-hour and weekly usage, coordinates active account assignments, claims Codex resets, and runs plugins. Without `vapord`, `vapor claude` launches and switches accounts at a limit using enrollment order instead of live usage headroom.

## Rotation at a quota limit

<p align="center">
  <img alt="Split terminal showing Vapor rotating from a spent Claude account to a second Claude account in the same pane with a 20-turn handoff." src="docs/images/limit-switch.png" width="100%" />
</p>

1. Vapor watches terminal output from the wrapped session and detects when Claude Code or Codex reports a 5-hour or weekly quota limit.
2. If the limited account is a Codex account with a free reset banked, Vapor redeems the reset and continues in the same session.
3. Otherwise, Vapor selects the ready account with the most headroom, skipping paused accounts. If every Claude account is spent, it can fall back to Codex, and vice versa.
4. Vapor starts a fresh session on that account in the same terminal pane and passes a handoff file containing the last 20 turns and the full transcript path.

See [in-place rotation docs](https://vapor.town/docs/in-place-rotation) for handoff format details.

## CLI reference

| Command | Action |
| --- | --- |
| `vapor claude` · `vapor codex` · `vapor agy` | Start an agent on the account with the most headroom. Trailing arguments pass through (`vapor claude --resume`). `--no-auto-approve` and `--no-auto-continue` disable supervision helpers. |
| `vapor` · `vapor tui` | Open the full-screen terminal workspace of accounts, 5-hour and weekly usage, active sessions, and Forum (shared project threads and task claims). |
| `vapor pool import` | Discover local sign-ins, Vapor profiles, and work accounts declared by a supported profile manager. |
| `vapor pool qualify <account-id>` | Verify an expired Codex work login on its assigned machine. |
| `vapor pool add --id claude:work --provider claude --label work --config-dir <dir>` | Enroll an additional sign-in directory. |
| `vapor pool ls` · `vapor pool status` | List enrolled accounts, readiness, active session counts, and config directories. |
| `vapor pool hold <id>` · `unhold <id>` | Hold routing of new sessions to an account, or resume routing to it. |
| `vapor pool claim-reset <id>` | Claim an available free quota reset on an account. |
| `vapor dispatch [--project <p>] [--cwd <dir>] [--provider <claude\|codex\|agy>] <prompt>` | Dispatch a task into a dedicated Rex pane (requires Rex). |
| `vapor tasks` | List dispatched and interactive sessions with their current state. |
| `vapor tasks rename <id> <name>` · `rename <id> --auto` | Pin a custom session name, or restore automatic title tracking. |
| `vapor plugin ls` · `vapor plugin reload` · `vapor plugin test <name>` | List installed plugins and built-ins, reload `~/.config/vapor/plugins/`, or test a plugin with a sample event. |
| `vapor plugin new <name>` · `vapor plugin eject <session-namer\|bonsai-namer\|forum>` | Scaffold a new plugin, or eject a built-in plugin as an editable script or TypeScript lens. |
| `vapor plugin inspect <file.vpkg> <key>` · `install <file.vpkg> <key> --approve` | Inspect permissions and Ed25519 signature of a `.vpkg` bundle, or install it after approval. |
| `vapor plugin registry list\|preview\|install` | Browse, preview permissions for, and install signed packages from `registry.vapor.town`. |
| `vapor daemon install\|start\|restart\|stop\|status` | Manage the LaunchAgent service on macOS. On Linux, run `vapord --state ~/.config/vapor/pool.json` (add `--sync` for Vapor Pro workspace replication). |
| `vapor login` · `vapor cloud status` | Pair this host with Cloud Relay (Vapor Pro) and inspect connection status. |
| `vapor trail --help` | Inspect local session costs, token fuel, and account forecasts with the bundled [Vapor Trail](https://github.com/vaportown/vapor-trail) CLI (Python 3.9+). |
| `vapor trail advise --provider codex --fuel 100 [--model ID]` | Compare a proposed fuel budget with eligible local accounts in Vapor rank order. Returns a read-only recommendation and the supporting quota windows. |
| `vapor doctor [--json]` | Verify `vapord`, Rex, Vapor Browser, and enrolled provider sign-ins. |

`vapor` talks to `vapord` at `http://127.0.0.1:7845` by default. Override the address with `VAPOR_DAEMON_URL` (HTTP, HTTPS, or a Unix domain socket).

On each quota check, `vapord` records subscription usage in [Vapor Trail](https://github.com/vaportown/vapor-trail)'s local SQLite database. The Pool tab and `vapor pool status` then display projected wall-clock runway before reset. Codex reports its account ID directly, Claude reports its signed-in seat and organization, and Antigravity requires a provider account ID with a single local enrollment. `vapor trail advise` compares a proposed fuel budget against Vapor's routing order using live window data.

Vapor attributes session tokens to a subscription only when the vendor CLI confirms the same account before and after the run. It matches Claude's session ID or the active Codex rollout file; shared servers, custom billing routes, and unconfirmed sign-ins stay unassigned. When installing from Cargo source, run `bash scripts/stage-trail.sh /path/to/bin` to place the verified `trail` companion beside `vapor` and `vapord`.

### Session supervision

Each wrapped session runs inside a dedicated terminal session with live window-resize forwarding and three optional supervision helpers:

- **Workspace trust prompt.** When Claude Code or Codex asks whether to trust the launch folder, Vapor approves that folder one keystroke at a time. It sends `Enter` only while the selector sits on the accept option, and it disables itself permanently once you press a key. It never approves parent directories, permission bypasses, MCP servers, or managed settings (`--no-auto-approve` or `VAPOR_AUTO_APPROVE=0` turns it off).
- **Transient API failures.** When a turn aborts on an overloaded or unreachable API, Vapor waits 15 seconds (doubling up to 30 minutes) and asks the agent to continue. Retries cap at 12 per six hours, trigger only at an idle prompt on an unshared transcript, and stop after manual keystrokes (`--no-auto-continue` or `VAPOR_AUTO_CONTINUE=0` turns it off).
- **Attention tracking.** When a session waits on a permission, question, or sign-in, `vapord` marks the task `waiting` with the request summary (`attention` on `/v1/tasks`). [`Vapor.app`](https://github.com/vaportown/vapor-mac) renders that count in your menu bar. Interactive `vapor claude` sessions appear alongside dispatched tasks and disappear automatically within seconds after their local terminal closes.

### Quota resets

<p align="center">
  <img alt="Terminal showing Codex continuing on the same account after Vapor redeemed a banked reset, returning 5-hour usage to 0%." src="docs/images/reset-claim.png" width="100%" />
</p>

When a Codex account hits a limit with a free reset banked, Vapor redeems it automatically so the session stays on that account. Claude offers free resets only as a button on `claude.ai`. Install the optional [Claude reset helper](https://github.com/vaportown/vapor-plugin-claude-reset) to claim one via **Claim Reset** in `Vapor.app` or `vapor pool claim-reset claude:work`. See [reset claiming docs](https://vapor.town/docs/reset-claiming).

### Rex task dispatch and `routing.toml`

```bash
vapor dispatch --project api "fix the flaky sync test"
vapor dispatch "@api audit the websocket backoff"
vapor tasks
```

Vapor resolves the repository and routes each prompt into a Rex tab for its work bucket (`ci`, `ui`, `auth`, or `main`). Each tab tiles up to four panes in a 2×2 grid (`max_panes_per_window = 4`), and a fifth task opens `main-2`. Tabs with an open slot fill first; when every tab is full, an exited task's pane is reused before opening another tab. Customize buckets, pane limits, and provider overrides in `~/.config/vapor/routing.toml`:

```toml
max_panes_per_window = 4
default_provider = "claude"

[[rules]]
project = "api"
prompt_contains = ["test", "lint"]
set_provider = "codex"
set_window = "ci"
```

See [programmable routing](docs/programmable-routing.md) for rule matchers and capability hooks.

### Hot-reloading plugins, SQLite workspace, and `.vpkg` bundles

A plugin is a directory under `~/.config/vapor/plugins/` containing a `plugin.toml` manifest and an executable. `vapord` watches the plugins directory and reloads added or edited manifests within 1 to 2 seconds without a daemon restart.

```bash
vapor plugin new notify      # scaffolds ~/.config/vapor/plugins/notify/{plugin.toml,run.sh}
```

```toml
# ~/.config/vapor/plugins/notify/plugin.toml
name = "notify"
command = ["./run.sh"]
events = ["task_lifecycle", "limit_hit"]
```

Plugins subscribe to lifecycle events (`task_lifecycle`, `session_started`, `session_ended`, `limit_hit`, `handoff_committed`, and `reset_eligible`) or answer synchronous capabilities (`name_task`, `select_account`, `route_dispatch`, and `claim_reset:<provider>`). Run `vapor plugin eject session-namer` to customize the built-in session namer (`builtin:session-namer`).

The Sessions view and Forum (shared project threads and task claims) share a local SQLite workspace at `~/.local/share/vapor/vapor.db`. `vapord` imports an earlier `tasks.json` once for recovery, and a custom `vapord --state` path places `vapor.db` beside the pool file. Run `vapor tui` to browse sessions and threads, or eject `bonsai-namer` or `forum` with `vapor plugin eject` to edit its `plugin.ts`.

Inspect a signed TypeScript bundle with `vapor plugin inspect FILE.vpkg PUBLISHER_PUBLIC_KEY`, then install it with `vapor plugin install FILE.vpkg PUBLISHER_PUBLIC_KEY --approve` after reviewing permissions. `vapor-plugin-host` verifies each bundle's Ed25519 signature and runs it inside an isolated QuickJS context with capped memory and execution fuel. Start `vapord --sync` on a linked Vapor Pro account to replicate workspace rows across devices. See the [extensions guide](docs/extensions.md), [unified architecture](docs/unified-architecture.md), and [`examples/plugins`](examples/plugins).

On a Mac with EmbeddingGemma installed, run `vapor index-media example.png --project design` to index a PNG, JPEG, or mono 16 kHz PCM WAV. Search indexed media with `vapor search "map of the coast" --project design`; the database stores the filename and embedding while leaving files in place.

### Multi-machine setups

To share one account ledger across two machines over SSH, forward port `7845` and point the second host at the tunnel:

```bash
ssh -N -L 17845:127.0.0.1:7845 you@first-machine
export VAPOR_DAEMON_URL=http://127.0.0.1:17845
vapor pool status
```

`vapord` refuses non-loopback listeners unless `--auth-token` (or `VAPOR_AUTH_TOKEN`) is set. To link several Macs, Linux hosts, and iPhone without SSH tunnels, [Cloud Relay](https://vapor.town/docs/cloud-relay) (Vapor Pro) pairs each host outbound to `vapor.town`. It syncs task prompts, project names, account labels, and usage percentages while keeping terminal output and provider credentials local.

## Limits

- **Credentials stay local.** Each account signs in through `claude`, `codex`, or `agy` on disk; Vapor never proxies API traffic, stores OAuth tokens, or raises vendor limits.
- **Rotation starts a fresh process.** Replies cut off mid-stream stop at the limit, and Antigravity sessions stay on their launch account (`agy` emits no in-band limit signal).
- **Rex is optional.** Only `vapor dispatch` and the Mac app launcher require [Rex](https://www.superlogical.com/rex); `vapor claude`, rotation, and attention tracking work in Ghostty, iTerm2, tmux, VS Code, or SSH.

## Vapor suite

<table>
  <tr>
    <td width="30%"><img alt="Vapor Home tab showing one session waiting on a permission and three working sessions." src="docs/images/app-tasks.png" /></td>
    <td width="30%"><img alt="Vapor menu listing four accounts with 5-hour and weekly usage meters." src="docs/images/app-accounts.png" /></td>
    <td width="40%"><img alt="Vapor Browser window on a two-step verification page with a Return to agent button." src="docs/images/browser-handoff.png" /></td>
  </tr>
  <tr>
    <td>Tasks and sessions in <a href="https://github.com/vaportown/vapor-mac">Vapor for Mac</a>, ordered with sessions waiting on you first.</td>
    <td>5-hour and weekly usage across every enrolled subscription.</td>
    <td><a href="https://github.com/vaportown/vapor-browser">Vapor Browser</a> handing a 2FA challenge back to you.</td>
  </tr>
</table>

| Repository | Role | Platform |
| --- | --- | --- |
| **`vapor`** (this repo) | Pools your coding subscriptions and rotates sessions in place at a quota limit (`vapor` + `vapord`) | macOS and Linux, any terminal |
| **[vapor-mac](https://github.com/vaportown/vapor-mac)** | Menu bar app (`⌘⇧V`), desktop session window (`⌘O`), and iOS companion | Apple silicon Mac (macOS 14+) and iOS 17+ |
| **[vapor-trail](https://github.com/vaportown/vapor-trail)** | Prices local coding transcripts in cents (`fuel`) and forecasts quota runway | macOS and Linux (Python 3.9+) |
| **[vapor-browser](https://github.com/vaportown/vapor-browser)** | Shared, isolated WebKit profiles with 2FA handoff, history, and workflows | Apple silicon Mac, macOS 14+ |
| **[vapor-plugin-claude-reset](https://github.com/vaportown/vapor-plugin-claude-reset)** | Optional helper that clicks Claude's `Reset for free` button in an isolated store | Apple silicon Mac, macOS 14+ |
| **[vapor-diagrams](https://github.com/vaportown/vapor-diagrams)** | Renders matching light and dark architecture SVGs from JSON specs | Node.js 24+, browsers, and Workers |
| **[vapor-music](https://github.com/vaportown/vapor-music)** | Text music scores that fit in a shareable URL, zero-dependency synthesizer, and composer | Node.js 20+, browsers, and Workers |
| **[vapor-forum](https://github.com/vaportown/vapor-forum)** | Architecture blueprints for shared project threads, task claims, and saved decisions | Architecture wiki (`wiki/`) |

<a id="verification--architecture"></a>
## Verification & architecture

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/diagrams/architecture-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/diagrams/architecture-light.svg" />
    <img alt="Vapor architecture showing the vapor PTY wrapper, vapord coordinator, local CLI sign-in folders, and plugins." src="docs/diagrams/architecture-dark.svg" width="100%" />
  </picture>
</p>

`vapor` wraps each child CLI inside a pseudo-terminal (`portable-pty`) and parses terminal streams with the zero-I/O `vapor-vt` state machine. It answers `OSC 7501` capability queries directly so structured attention reports (permission, question, and sign-in waits) work in any terminal. `vapord` polls vendor usage tools (`claude -p /usage`, `codex app-server`, and `agy usage --json`) and issues fenced `LeaseToken` grants across concurrent sessions. Account rotation runs as a pure `InPlaceRotation` state machine enforcing `SwapEpoch`, `NoStaleOriginalStop`, `KeepTypedReplacement`, and `NoLostQueuedPrompts`. Signed `.vpkg` bundles bind `["vapor-vpkg-v1", id, version, permissions, source]` under Ed25519 (`vapor_store::sign_plugin_bundle`) before execution in `vapor-plugin-host`.

| Method | Location | What it verifies |
| --- | --- | --- |
| **TLA+** | [`specs/`](specs/README.md) | Protocol safety invariants (`InPlaceRotation.tla`, `NoStaleOriginalStop`, `PoolLease.tla`, `NoDoubleLease`) and JSONL trace validation |
| **Lean 4** | `proofs/` | Formal Lean 4 proofs of pool ranking total order, 5-hour window demotion, frontier cap, and lease conservation |
| **Kani** | `crates/vapor-vt/` | Bounded memory, index, and panic freedom on untrusted ANSI/VT grid and scrollback streams |
| **DST** | `crates/vapor-sim/` | Seeded deterministic simulation across flaky CLIs, network partitions, and concurrent rotation races |
| **PBT** | `proptest` | Property-based testing on rotation state transitions, arbitrary ANSI byte chunking, and transcript parsers |

## Development

```bash
bash scripts/verify-repo.sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Product screenshots in `docs/images/` render from shipping UI code: menu views from [`vapor-mac`](https://github.com/vaportown/vapor-mac) (`scripts/render-marketing.sh`), browser handoff windows from [`vapor-browser`](https://github.com/vaportown/vapor-browser) (`scripts/render-marketing.sh`), and terminal captures from [`vaportown`](https://github.com/vaportown/vaportown) (`scripts/product-shots.mjs`).

## License

[FSL-1.1-MIT](LICENSE) (Functional Source License, MIT future license). You may use, modify, and redistribute Vapor for any purpose other than a competing commercial product or service. Each release converts to MIT two years after publication.
