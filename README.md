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

Your credentials never leave their native local directories (`~/.claude`, `~/.codex`, `~/.gemini/antigravity-cli`, or `~/.config/vapor/profiles/*`). Vapor is free, MIT-licensed, requires no account, and collects zero telemetry.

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

### 4. Run the shared pool daemon (optional)

```bash
vapord
```

Clients connect to `http://127.0.0.1:7845` by default. Point remote machines to a shared coordinator via `VAPOR_DAEMON_URL` (supports `http://...` or `unix:///path/to/vapord.sock`).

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

MIT — see [LICENSE](LICENSE).
