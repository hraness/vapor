<p align="center">
  <a href="https://vapor.town">
    <img alt="Vapor" src="https://vapor.town/studio-icons/vapor.svg" width="80" height="80" />
  </a>
</p>

<h1 align="center">Vapor</h1>

<p align="center">
  Send coding agents a task from your menu bar. Keep working when a subscription hits its limit.
  <br />
  A free Mac menu bar app and CLI for Claude Code, Codex and Antigravity, for people with more than one AI subscription.
  <br /><br />
  <a href="#install">Install</a>
  ·
  <a href="#what-it-does">What it does</a>
  ·
  <a href="#the-pieces">The pieces</a>
  ·
  <a href="#the-cli">CLI</a>
  ·
  <a href="https://vapor.town/docs/getting-started">Docs</a>
  ·
  <a href="https://vapor.town/compare">Compare</a>
  ·
  <a href="https://vapor.town">vapor.town</a>
</p>

<p align="center">
  <img alt="The Vapor menu hanging from the Mac menu bar, next to a terminal running Claude Code and Codex in split panes. The menu shows a task being typed, one session that needs a permission, three at work, and four subscriptions with 5-hour and weekly usage." src="docs/images/menu-and-terminal.png" width="100%" />
</p>

## What it does

- **Starts each agent on the subscription with the most room.** Type `vapor claude` where you would type `claude`, or send a task from the menu bar.
- **Carries on at a limit.** When a Claude Code or Codex account hits its 5-hour or weekly limit, the session continues in the same terminal pane on your next account. If every Claude account is spent, it continues on another agent you have signed in, usually Codex, and the other way round.
- **Keeps a session moving.** It answers the agent's "work in this folder?" question, retries a turn that died of an overloaded API, and marks a session that is waiting on you.
- **Uses the free resets you have earned.** Codex resets are claimed automatically. Claude's takes one click.
- **Shows what every subscription has left.** 5-hour and weekly usage, time to reset and running sessions, in the menu bar or full screen in a terminal.
- **Gives your agents one browser to share.** [Vapor Browser](https://github.com/vaportown/vapor-browser), which comes inside the Mac app, keeps a sign-in per site for all of them, apart from your own browser, and hands you the window when a site needs a person.
- **Leaves your sign-ins where they are.** Each account stays signed in through the vendor's own CLI, with credentials wherever that CLI keeps them. No proxy, no stored tokens, no account with us.

Free on one machine, with the source here under FSL-1.1-MIT. [Vapor Pro](https://vapor.town/pricing) is $10 a month and links several machines.

## Install

**Mac menu bar app + CLI** (Apple silicon, macOS 14 or later):

```bash
curl -fsSL https://raw.githubusercontent.com/vaportown/vapor-mac/main/scripts/install.sh | sh -s -- --with-vapor
```

**CLI only** (Apple silicon Macs, Linux x86_64 and ARM64):

```bash
curl -fsSL https://raw.githubusercontent.com/vaportown/vapor/main/scripts/install.sh | sh
```

This puts `vapor` and `vapord` in `~/.local/bin` (change it with `VAPOR_INSTALL_DIR`). From source: `cargo install --git https://github.com/vaportown/vapor.git vapor vapord`.

Then:

```bash
vapor daemon install  # start the local service; on Linux run: vapord --state ~/.config/vapor/pool.json
vapor pool import     # find the accounts you are already signed in to
vapor claude          # or: vapor codex, vapor agy
```

The local service is what measures usage, claims Codex resets and runs plugins. Without it `vapor claude` still starts an agent and still switches at a limit, but it cannot tell which account has the most room. In the Mac app, the same step is the **Start Daemon** button.

## At a limit

<p align="center">
  <img alt="A terminal with two panes. On the left, Claude Code reports that Vapor switched from one Claude account to the next in the same pane, with a handoff of the last 20 turns. On the right, Vapor's account list shows the first account at 100% and the second now active." src="docs/images/limit-switch.png" width="100%" />
</p>

1. Vapor reads what the agent prints. When Claude Code or Codex says its limit is reached, it acts.
2. If that account is a Codex account with a free reset banked, Vapor uses it and nothing else happens.
3. Otherwise it picks the account with the most room, skipping any you paused.
4. A new session starts on that account in the same pane and reads a handoff file: the last 20 turns, plus a copy of the transcript.

It is a new session that has read the old one, not the vendor's own resume, and a reply that was mid-stream stops at the limit. Antigravity does not report a limit, so `vapor agy` chooses an account at the start and stays on it. Vapor does not raise or get around anyone's limits; it moves work between subscriptions you pay for. [More](https://vapor.town/docs/in-place-rotation).

## The pieces

Use one or all of them.

| Piece | What it is | Needs |
| --- | --- | --- |
| **`vapor`** (this repo) | The CLI and its local service: `vapor claude`, account commands, a full-screen view | macOS or Linux, any terminal |
| **[Vapor for Mac](https://github.com/vaportown/vapor-mac)** | The menu bar app: send tasks with `⌘⇧V`, watch subscriptions and tasks | Apple silicon Mac, macOS 14+. Sending tasks needs [Rex](https://www.superlogical.com/rex). |
| **[Vapor Browser](https://github.com/vaportown/vapor-browser)** | A browser your agents share | Apple silicon Mac, macOS 14+. Inside Vapor.app, or installed on its own. |
| **[Claude reset helper](https://github.com/vaportown/vapor-plugin-claude-reset)** | Presses Claude's "Reset for free" for you | Apple silicon Mac, macOS 14+. A separate install. |
| **Plugins** | Your own program, run on a limit or a switch, or asked which account to use | Anything that reads stdin |
| **[Cloud Relay](https://vapor.town/docs/cloud-relay)** (Vapor Pro) | See and reach several machines | A Vapor account, $10 a month |

<table>
  <tr>
    <td width="30%"><img alt="The Vapor menu's Home tab: one session under Needs you asking for a permission, three under Working." src="docs/images/app-tasks.png" /></td>
    <td width="30%"><img alt="The Vapor menu listing four accounts, one line each, with 5-hour and weekly usage meters." src="docs/images/app-accounts.png" /></td>
    <td width="40%"><img alt="A Vapor Browser window on a two-step verification page, with a footer asking for the code and a Return to agent button." src="docs/images/browser-handoff.png" /></td>
  </tr>
  <tr>
    <td>Your tasks and sessions, with the ones waiting on you first.</td>
    <td>Every subscription and what it has left.</td>
    <td>A site needs a code. The agent hands you the window and waits.</td>
  </tr>
</table>

**Rex and other terminals.** Rex is a terminal that other programs can drive, so Vapor can open a pane per task in it. That is the only part that needs Rex: `vapor dispatch` and the menu's Dispatch. Everything else, including switching at a limit, works in Ghostty, iTerm2, tmux, VS Code or an SSH session on a Linux box.

## The CLI

| Command | Does |
| --- | --- |
| `vapor claude` · `vapor codex` · `vapor agy` | Start an agent on the account with the most room. Arguments after the name go to the agent (`vapor claude --resume`). `--no-auto-approve` and `--no-auto-continue` switch off the two kinds of help described under [While a session runs](#while-a-session-runs). |
| `vapor` | A full-screen view of every account, its usage and its sessions. |
| `vapor pool import` | Find the sign-ins on this machine (`~/.claude`, `~/.codex`, `~/.gemini/antigravity-cli`, `$CLAUDE_CONFIG_DIR`, `$CODEX_HOME`, `~/.config/vapor/profiles`). |
| `vapor pool add --id claude:work --provider claude --label work --config-dir <dir>` | Register another sign-in folder. |
| `vapor pool ls` · `vapor pool status` | List accounts and their state. Usage and reset times are in the full-screen view. |
| `vapor pool hold <id>` · `unhold <id>` | Keep Vapor off an account, then let it back on. |
| `vapor pool claim-reset <id>` | Use a free reset. |
| `vapor dispatch [--project <p>] [--cwd <dir>] [--provider <claude\|codex\|agy>] <prompt>` | Send a task into its own Rex pane. Needs Rex. |
| `vapor tasks` | List tasks and their state, including sessions you started by hand. |
| `vapor tasks rename <id> <name>` · `rename <id> --auto` | Give a session a name that sticks, or let its name follow the work again. |
| `vapor trail --help` | Inspect local transcript receipts, token fuel, and account forecasts with the bundled [Vapor Trail](https://github.com/vaportown/vapor-trail) CLI (Python 3.9+). |
| `vapor trail advise --provider codex --fuel 100 [--model ID]` | Compare a proposed fuel budget with eligible local accounts in Vapor rank order. Returns a read-only recommendation and the supporting quota windows. |
| `vapor plugin ls` · `vapor plugin reload` · `vapor plugin test <name>` | See installed plugins and built-ins, reread the plugins folder, and try one. |
| `vapor plugin new <name>` · `vapor plugin eject session-namer` | Start a plugin, or get an editable copy of a built-in. |
| `vapor daemon install\|start\|restart\|stop\|status` | Manage the local service on a Mac. On Linux, run `vapord --state ~/.config/vapor/pool.json` yourself. |
| `vapor login` · `vapor cloud status` | Link this machine to Cloud Relay (Vapor Pro). |
| `vapor doctor [--json]` | Check the service, Rex, Vapor Browser and your sign-ins. |

The CLI talks to `vapord` at `http://127.0.0.1:7845`. Point it elsewhere with `VAPOR_DAEMON_URL` (HTTP, HTTPS or a Unix socket).

On each quota probe, `vapord` writes verified subscription readings to Trail's private local database. Codex reports its account ID. Claude reports a signed-in seat and organization. Antigravity needs a provider account ID and a single local enrollment. The Pool tab and `vapor pool status` show the selected quota window's projected wall-clock runway once recent meter movement supports a range. The read-only budget comparison uses Vapor's standard-tier text routing order and requires current evidence to recommend an account.

For an ordinary wrapped session, Vapor links calls to the billed account only across two matching native account observations on the same lease. It identifies Claude's native session by its generated ID and a local Codex rollout by the child process that holds it open for writing. Calls from shared servers, custom billing routes and ambiguous sources keep their original accounting status. For a Cargo source install, use `bash scripts/stage-trail.sh /path/to/bin` to place the verified companion beside the executables.

### While a session runs

A wrapped session is supervised so it keeps moving without you, and says so when it cannot:

- **Launch question.** When the client asks whether to work in the folder the session was started in, Vapor answers it: one key at a time, Enter only while the pointer is drawn on the accepting choice. It never answers for another folder, never approves anything wider (bypassing permissions, MCP servers, managed settings), and stops for good once you type. After an account switch the new client's question is answered the same way, before your keys reach it. For Codex, which saves its answer for the whole repository, the repository root counts as the session's folder unless that is your home folder. `--no-auto-approve` or `VAPOR_AUTO_APPROVE=0` switches it off.
- **Interrupted turns.** When a turn dies of a transient failure (an overloaded or unreachable API), Vapor waits 15 seconds, doubling up to 30 minutes, and asks the agent to continue from the last confirmed result. Each failure is retried once, at most 12 times in six hours, only at an empty prompt, only when the conversation file can be nobody else's, and never after you typed. Usage limits are handled by account rotation instead. `--no-auto-continue` or `VAPOR_AUTO_CONTINUE=0` switches it off. Claude Code and Codex only.
- **Needs you.** The client's own `OSC 7501` status reports (permission, question, sign-in) are the authority for whether a session waits on a person; Vapor answers the protocol's capability query itself outside Rex, so this works in any terminal. `vapord` shows such a session as `waiting` with the request's kind and text (`attention` on `/v1/tasks`), which [`Vapor.app`](https://github.com/vaportown/vapor-mac) turns into its menu bar count. Sessions started by hand (`vapor claude` without `--task`) are listed too, and forgotten when they end. A session that ends without a word (its terminal was closed, the machine restarted) is cleared within seconds when it ran on the daemon's own machine; one that ran on another machine stays listed until it is dismissed.
- **Terminal.** The host terminal is put in raw mode for the session and restored on exit, and the client's PTY follows the real window size, so the client's own interface behaves as it does unwrapped.

### Resets

<p align="center">
  <img alt="A terminal showing Codex continuing on the same account after Vapor redeemed a banked reset, with the account's 5-hour usage back at 0%." src="docs/images/reset-claim.png" width="100%" />
</p>

Claude and Codex sometimes grant a free reset of your limit. When a Codex account hits its limit with a reset banked, Vapor redeems it and the session stays where it is. Claude's reset is a button on claude.ai, so it needs the [helper](https://github.com/vaportown/vapor-plugin-claude-reset), a separate install, and is claimed when you ask: **Claim Reset** in the menu, or `vapor pool claim-reset claude:work`. [More](https://vapor.town/docs/reset-claiming).

### Sending tasks and routing them

```bash
vapor dispatch --project api "fix the flaky sync test"
vapor dispatch "@api audit the websocket backoff"
vapor tasks
```

Vapor works out the project and puts the task in a Rex tab for its kind of work (`ci`, `ui`, `auth` or `main`). A tab holds four panes, tiled two by two; the fifth task opens the next tab (`main-2`). A tab that has lost a pane is filled again before a new one is opened, and when every tab is full a finished task's pane gives up its place. Change any of that in `~/.config/vapor/routing.toml`:

```toml
max_panes_per_window = 4
default_provider = "claude"

[[rules]]
project = "api"
prompt_contains = ["test", "lint"]
set_provider = "codex"
set_window = "ci"
```

[Rule syntax and routing plugins](docs/programmable-routing.md).

A session's name follows its work: it starts as the first words of the prompt, then takes the title the agent gives its own window. `vapor tasks rename <id> <name>` pins a name of your own.

### Plugins

A plugin is a folder with a manifest and a program, often a short shell script. Vapor runs it when something happens, from its own folder, with the event as JSON on stdin and the useful parts in the environment (`VAPOR_TASK_TITLE`, `VAPOR_TRANSITION` and so on).

```bash
vapor plugin new notify      # writes ~/.config/vapor/plugins/notify/{plugin.toml,run.sh}
```

```toml
# ~/.config/vapor/plugins/notify/plugin.toml
name = "notify"
command = ["./run.sh"]
events = ["task_lifecycle", "limit_hit"]
```

Events include `task_lifecycle` (a task was created, needs you, finished a turn, ended or was renamed), `session_started`, `session_ended`, `limit_hit`, `handoff_committed` and `reset_eligible`. A plugin can also answer a question: `name_task` (what should this session be called), `select_account` (which account should this session get), `route_dispatch` (where should this task go) and `claim_reset:<provider>`. A plugin that is slow or fails is skipped, and `vapor plugin ls` shows its last error. New and edited plugins are picked up without a restart.

Vapor's own session namer is listed there too, as `builtin:session-namer`. `vapor plugin eject session-namer` writes it out as a script you can edit; while your copy exists, Vapor uses it instead. [Extensions guide](docs/extensions.md) · [examples](examples/plugins).

The Sessions view and Forum share a SQLite workspace in `~/.local/share/vapor/vapor.db`.
The daemon imports its earlier `tasks.json` once and keeps that file for recovery. A custom
`vapord --state` path puts the database alongside the pool file. Launch `vapor tui` to
browse sessions and Forum threads. Use `vapor plugin eject bonsai-namer` or
`vapor plugin eject forum` to edit the corresponding `plugin.ts` in your plugins
directory. Changes take effect on the next projection.

On a Mac with the local EmbeddingGemma model installed, use `vapor index-media example.png --project design`
to index a PNG, JPEG or mono 16 kHz PCM WAV. Retrieve it with `vapor search "map of the coast" --project design`.
The local database keeps the display filename and embedding. The original media stays in its source file.

Install a signed TypeScript bundle with `vapor plugin inspect FILE.vpkg PUBLISHER_PUBLIC_KEY`,
then `vapor plugin install FILE.vpkg PUBLISHER_PUBLIC_KEY --approve` after reviewing the
requested permissions. Each bundle includes its ID, version, UTF-8 source, permissions,
and Ed25519 signature. The signing payload is the compact JSON serialization of
`["vapor-vpkg-v1", id, version, permissions, source]` as produced by
`vapor_store::sign_plugin_bundle`. The installer pins the publisher key on first use.
The release archive includes `vapor-plugin-host`, which executes approved scripts
in isolated QuickJS contexts with bounded memory and execution time.

To replicate a linked Pro account's local workspace, start `vapord --sync`. The daemon
pins the account and relay origin before sending rows. It retains pending edits locally
when a request fails or a quota is reached and resumes from its last committed cursor.


### Two machines

To have two machines draw on one list of accounts, forward the service's port and point the second machine at it. Each machine still signs in to its own agents; Vapor shares the list and the counts, never credentials.

```bash
ssh -N -L 17845:127.0.0.1:7845 you@first-machine
export VAPOR_DAEMON_URL=http://127.0.0.1:17845
vapor pool status
```

`vapord` will not listen on a non-loopback address without `--auth-token` (or `VAPOR_AUTH_TOKEN`). For several machines without tunnels, [Cloud Relay](https://vapor.town/docs/cloud-relay) connects each one outward through vapor.town. It carries task prompts, project names, account labels and usage numbers; it does not carry terminal output or any agent sign-in.

## How it is built

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/diagrams/architecture-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/diagrams/architecture-light.svg" />
    <img alt="Vapor architecture: the vapor wrapper around each agent, the vapord service that tracks accounts and usage, the agents' own sign-in folders, and plugins." src="docs/diagrams/architecture-dark.svg" width="100%" />
  </picture>
</p>

`vapor` wraps the agent in a pseudo-terminal and watches its output. `vapord` keeps the list of accounts, asks each agent's own tooling for usage (`claude -p /usage`, `codex app-server`, `agy usage --json`), and hands out leases so two sessions do not pile onto one account. The rules for choosing an account and for switching are pure functions, checked the ways listed below.

## Formal Verification

| Method | Location | What It Verifies |
| --- | --- | --- |
| **TLA+** | `specs/` | Protocol safety invariants (`InPlaceRotation.tla`, `PoolLease.tla`) and Rust trace validation |
| **Lean 4** | `proofs/` | Machine-checked proofs of pool ranking total order, 5h-window demotion, frontier cap, and lease conservation |
| **Kani** | `crates/vapor-vt/` | Bounded memory and index safety on the VT grid and scrollback buffer |
| **DST** | `crates/vapor-sim/` | Seeded deterministic simulation across flaky CLIs, network partitions, and rotation races |
| **PBT** | `proptest` | Property-based testing on state transitions, ANSI byte chunking, and transcript parsers |

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The images in `docs/images` come from the products' own UI code: the menu from [vapor-mac](https://github.com/vaportown/vapor-mac) (`scripts/render-marketing.sh`), the browser window from [vapor-browser](https://github.com/vaportown/vapor-browser) (`scripts/render-marketing.sh`), and the terminal replays from [vaportown](https://github.com/vaportown/vaportown) (`scripts/product-shots.mjs`).

## License

[FSL-1.1-MIT](LICENSE) (Functional Source License, MIT future license). You may use, modify, and redistribute Vapor for any purpose other than a competing commercial product or service. Each release becomes available under MIT two years after it ships.
