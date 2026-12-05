<p align="center">
  <a href="https://vapor.town">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://vapor.town/brand/vapor-mark-dark.svg" />
      <source media="(prefers-color-scheme: light)" srcset="https://vapor.town/brand/vapor-mark-light.svg" />
      <img alt="Vapor" src="https://vapor.town/brand/vapor-mark-dark.svg" width="80" height="80" />
    </picture>
  </a>
</p>

<h1 align="center">Vapor</h1>

<p align="center">
  The calm, continuous layer for coding agents.
  <br />
  Self-organizing <a href="https://www.superlogical.com/rex">Rex</a> task dispatcher and in-place subscription router for Claude Code, Codex, and Antigravity.
  <br />
  <a href="#about">About</a>
  ·
  <a href="https://vapor.town/download">Download</a>
  ·
  <a href="https://vapor.town/docs/getting-started">Documentation</a>
  ·
  <a href="https://vapor.town/updates">Updates</a>
  ·
  <a href="https://vapor.town/vision">Vision</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/diagrams/architecture-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/diagrams/architecture-light.svg" />
    <img alt="Vapor Architecture" src="docs/diagrams/architecture-dark.svg" width="100%" />
  </picture>
</p>

## About

Vapor pools your local **Claude Code**, **Codex**, and **Antigravity** accounts behind a single terminal wrapper and daemon (`vapor` + `vapord`). When an account hits a 5-hour or weekly quota cap mid-task, Vapor stages your transcript and queued input, verifies the original process has not recovered (`NoStaleOriginalStop`), and swaps the replacement child process inside the exact same pane—keeping your scrollback, split layout, and mobile view intact.

Paired with [Rex](https://www.superlogical.com/rex), `vapor dispatch` routes prompts into the right repository, window bucket (`ci`, `ui`, `auth`, `main`), and calm 2-pane splits while publishing live `OSC 7501` status. Subscription routing stays completely loosely coupled so `vapor claude`, `vapor codex`, `vapor agy`, the Pool TUI (`vapor`), and [`Vapor.app`](https://github.com/hraness/vapor-mac) work in Ghostty, Kitty, iTerm2, or any POSIX terminal.

Your provider credentials stay in their native local directories (`~/.claude`, `~/.codex`, `~/.gemini/antigravity-cli`, or `~/.config/vapor/profiles/*`). Local Vapor is free, source-available under FSL-1.1-MIT, requires no account, and collects zero telemetry. Optional Vapor Pro adds authenticated Cloud Relay access for $10/month.

## Why Vapor

- **Self-organizing Rex task dispatch (v0.2):** Run `vapor dispatch @project "fix flaky CI"` and Vapor's deterministic router (`route_dispatch`) resolves the project & working directory, classifies the window bucket (`ci`, `ui`, `auth`, `main`), respects a calm `max_panes_per_window = 2` split cap, spawns `vapor claude|codex|agy --task <id>` inside [Rex](https://superlogical.com), and tracks live state (`launching` → `working` → `waiting` → `idle` → `exited`) via `vapor tasks` and `/v1/tasks`.
- **Built for Rex, loosely coupled as a standalone router:** Vapor pairs natively with Rex (sessions, split panes, `rex forward`, and desktop/iOS status via `OSC 7501`), while keeping subscription routing completely independent—run `vapor claude`, `vapor codex`, `vapor agy`, the Pool TUI (`vapor`), and [`Vapor.app`](https://github.com/hraness/vapor-mac) in Ghostty, Kitty, iTerm2, or any POSIX terminal without Rex.
- **In-place PTY rotation:** On a 5-hour or weekly rate limit, `vapor-vt` detects the boundary, stages the transcript and queued prompts, verifies the original session has not advanced or renewed quota (`NoStaleOriginalStop`), and swaps the replacement child process in place—keeping scrollback and pane geometry intact.
- **Native zero-browser quota probing & inline Codex resets:** `vapord` probes live quota windows directly via `claude -p /usage`, `codex app-server`, and `agy usage --json`, redeeming earned Codex resets inline before rotating away.
- **macOS menu bar companion (`vapor-mac`) & Pool TUI:** Watch live quota bars, reset countdowns, and handoff notifications from the macOS menu bar with [`Vapor.app`](https://github.com/hraness/vapor-mac), or run bare `vapor` for high-resolution Kitty Graphics / Unicode pool telemetry.
- **Programmable routing:** Customize Rex placement with ordered `routing.toml` / `routing.json` rules and custom buckets; add bounded `route_dispatch` or `select_account` hooks for your workflow. Plugin failures keep the deterministic defaults, and subscription suggestions preserve every eligibility check. [Policy syntax and hook contracts](docs/programmable-routing.md).
- **Multi-machine pooling & lifecycle plugins:** Share one `vapord` coordinator across machines over HTTP, WebSocket (`/v1/events`), or Unix socket, and extend lifecycle events via `~/.config/vapor/plugins/<name>/plugin.toml`.
- **Formally verified core:** Pool ranking, lease conservation, rotation safety, and VT grid bounds are checked with Lean 4, TLA+, Kani, deterministic simulation testing, and property-based tests.

## Install

### macOS 14+ (`Vapor.app` menu bar companion + CLI)

```bash
curl -fsSL https://raw.githubusercontent.com/hraness/vapor-mac/main/scripts/install.sh | sh -s -- --with-vapor
```

### CLI & daemon only (macOS ARM64, Linux x86_64 & ARM64)

```bash
curl -fsSL https://raw.githubusercontent.com/hraness/vapor/main/scripts/install.sh | sh
```

Installs `vapor` and `vapord` into `~/.local/bin` (override with `VAPOR_INSTALL_DIR`).

### From source with Cargo

```bash
cargo install --git https://github.com/hraness/vapor.git vapor vapord
```

## Quick Start

### 1. Import existing local sign-ins

Discovers `~/.claude`, `~/.codex`, `~/.gemini/antigravity-cli`, `$CLAUDE_CONFIG_DIR`, `$CODEX_HOME`, and `~/.config/vapor/profiles/<claude|codex>/*`:

```bash
vapor pool import
vapor pool ls
vapor pool status
```

You can also enroll an account explicitly:

```bash
vapor pool add --id claude:work --provider claude --label work --config-dir ~/.claude-work
```

### 2. Open the live pool TUI

```bash
vapor
# Override graphics detection if needed:
vapor tui --graphics
vapor tui --no-graphics
```

### 3. Launch an agent with automatic in-place rotation

```bash
vapor claude
vapor codex
vapor agy
```

Pass any provider CLI arguments directly after the subcommand (e.g. `vapor claude --resume`). Check Rex environment detection with `vapor rex status`.

A wrapped session is supervised so it keeps moving without you, and says so when it cannot:

- **Launch question.** When the client asks whether to work in the folder the session was started in, Vapor answers it: one key at a time, Enter only while the pointer is drawn on the accepting choice. It never answers for another folder, never approves anything wider (bypassing permissions, MCP servers, managed settings), and stops for good once you type. After an account switch the new client's question is answered the same way, before your keys reach it. For Codex, which saves its answer for the whole repository, the repository root counts as the session's folder unless that is your home folder. `--no-auto-approve` or `VAPOR_AUTO_APPROVE=0` switches it off.
- **Interrupted turns.** When a turn dies of a transient failure (an overloaded or unreachable API), Vapor waits 15 seconds, doubling up to 30 minutes, and asks the agent to continue from the last confirmed result. Each failure is retried once, at most 12 times in six hours, only at an empty prompt, only when the conversation file can be nobody else's, and never after you typed. Usage limits are handled by account rotation instead. `--no-auto-continue` or `VAPOR_AUTO_CONTINUE=0` switches it off. Claude Code and Codex only.
- **Needs you.** The client's own `OSC 7501` status reports (permission, question, sign-in) are the authority for whether a session waits on a person; Vapor answers the protocol's capability query itself outside Rex, so this works in any terminal. `vapord` shows such a session as `waiting` with the request's kind and text (`attention` on `/v1/tasks`), which [`Vapor.app`](https://github.com/hraness/vapor-mac) turns into its menu bar count. Sessions started by hand (`vapor claude` without `--task`) are listed too, and forgotten when they end. A session that ends without a word (its terminal was closed, the machine restarted) is cleared within seconds when it ran on the daemon's own machine; one that ran on another machine stays listed until it is dismissed.
- **Terminal.** The host terminal is put in raw mode for the session and restored on exit, and the client's PTY follows the real window size, so the client's own interface behaves as it does unwrapped.

### 4. Run the shared pool daemon (optional)

```bash
vapord
```

Clients connect to `http://127.0.0.1:7845` by default. `VAPOR_DAEMON_URL` supports HTTP, HTTPS, and Unix sockets. Set `VAPOR_AUTH_TOKEN` to match the daemon's bearer token when using an authenticated coordinator.

### 5. Claim earned resets & manage lifecycle plugins

```bash
vapor pool claim-reset codex:work
vapor plugin ls
vapor plugin test tokscale
```

Example `~/.config/vapor/plugins/tokscale/plugin.toml`:

```toml
name = "tokscale"
mode = "hook"
events = ["session_ended", "handoff_committed"]
command = ["tokscale", "sync"]
```

### 6. Link a Mac or Linux host to Cloud Relay (Vapor Pro)

```bash
vapor login
vapor cloud status
```

Approve the displayed code at `vapor.town/device`. Login saves a host-bound device credential with owner-only permissions at `~/.config/vapor/cloud.json`; provider OAuth credentials and configuration directory bindings stay on the host. Activate Vapor Pro at [vapor.town/pricing](https://vapor.town/pricing).

On macOS, enable relay in the LaunchAgent and restart it:

```bash
vapor daemon install
vapor daemon restart
```

On Linux, run `vapord --relay --state ~/.config/vapor/pool.json` under your service manager. Each host connects outbound over WSS; no inbound port or Tailscale setup is needed. The daemon restores live leases and durable fencing tokens on restart. `vapor logout` revokes the linked device and removes the local cloud credential. Restart or stop the daemon after logout.

Sign in to the Apple companion to view hosts, tasks, projects, and pool state, and dispatch to a selected host. The CLI can also use the relay:

```bash
VAPOR_DAEMON_URL=https://vapor.town/api/relay vapor tasks
VAPOR_DAEMON_URL=https://vapor.town/api/relay vapor dispatch --host HOST_ID --project PROJECT "run tests"
```

Saved credentials are automatically attached only to their configured HTTPS origin. Relay sends task/project and quota metadata through the per-user service; terminal output remains in Rex. Host RPCs allow dispatch, pool actions, and task controls while excluding local credential enrollment and plugin execution.

Cloud Relay aggregates host state and routes commands to the host that owns the selected project or task. **Lease admission and provider quotas remain local to each host.** It does not coordinate a shared provider account's concurrency across Macs; global account arbitration requires a separate identity and lease protocol. Ambiguous targets must specify a host rather than silently picking a Mac. Configure accounts and their local sign-ins on each host independently.

## Ecosystem

| Project | Role |
| --- | --- |
| [vapor.town](https://vapor.town) | Project home, documentation, and architecture notes |
| [vapor](https://github.com/hraness/vapor) | Core CLI (`vapor`), pool coordinator (`vapord`), VT runtime, and formal proofs |
| [vapor-browser](https://github.com/hraness/vapor-browser) | Standalone macOS `WKWebView` browser daemon and MCP server with persistent isolated profiles |
| [vapor-plugin-claude-reset](https://github.com/hraness/vapor-plugin-claude-reset) | Lifecycle plugin that claims earned Claude weekly usage resets via `claim_reset:claude` |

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

To regenerate the dark/light architecture SVGs after editing [`docs/diagrams/generate.py`](docs/diagrams/generate.py):

```bash
python3 docs/diagrams/generate.py
```

## License

[FSL-1.1-MIT](LICENSE) (Functional Source License, MIT future license). You may use, modify, and redistribute Vapor for any purpose other than a competing commercial product or service. Each release becomes available under MIT two years after it ships.
