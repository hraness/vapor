<p align="center">
  <a href="https://vapor.town">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://vapor.town/brand/vapor-mark-dark.svg" />
      <source media="(prefers-color-scheme: light)" srcset="https://vapor.town/brand/vapor-mark-light.svg" />
      <img alt="Vapor" src="https://vapor.town/brand/vapor-mark-dark.svg" width="72" height="72" />
    </picture>
  </a>
</p>

<h1 align="center">Vapor</h1>

Subscription router and in-place PTY wrapper for **Claude Code**, **Codex**, and **Antigravity**. When an account hits a usage limit, Vapor verifies quota exhaustion, stages the handoff transcript, and swaps the child PTY in place so your terminal pane and scrollback never jump.

[![CI](https://github.com/hraness/vapor/actions/workflows/ci.yml/badge.svg)](https://github.com/hraness/vapor/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
&nbsp;·&nbsp; [vapor.town](https://vapor.town)
&nbsp;·&nbsp; [vapor-browser](https://github.com/hraness/vapor-browser)
&nbsp;·&nbsp; [vapor-plugin-claude-reset](https://github.com/hraness/vapor-plugin-claude-reset)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/diagrams/architecture-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/diagrams/architecture-light.svg" />
    <img alt="Vapor Architecture" src="docs/diagrams/architecture-dark.svg" width="100%" />
  </picture>
</p>

## Why Vapor

- **In-place PTY rotation:** Run `vapor claude`, `vapor codex`, or `vapor agy` inside any terminal or [Rex](https://superlogical.com) pane. On a rate limit, `vapor-vt` detects the boundary, stages the transcript, verifies the original session has not advanced or renewed quota before stopping it (`NoStaleOriginalStop`), and swaps the replacement child process in place—keeping scrollback, pane geometry, and `OSC 7501` status transitions intact.
- **Native zero-browser quota probing & inline Codex resets:** `vapord` probes live quota windows directly via `claude -p /usage`, `codex app-server`, and `agy usage --json`. When a Codex account has an earned reset available, Vapor redeems it inline via `account/rateLimitResetCredit/consume` (or on demand with `vapor pool claim-reset`) without rotating away.
- **Interactive Kitty Graphics & Unicode TUI:** Run `vapor` (or `vapor tui`) to inspect account readiness, quota windows, active leases, and live probes. Renders high-resolution charts via the Kitty Graphics Protocol in Rex and Ghostty, with automatic Unicode fallback everywhere else (`--graphics` / `--no-graphics`).
- **Multi-machine pooling across macOS & Linux:** Run a single `vapord` coordinator over HTTP, WebSocket (`/v1/events`), or a Unix domain socket. Share account leases, usage telemetry, and fallback routing across machines over `rex forward` or Tailscale.
- **Lifecycle plugin seam:** Drop `plugin.toml` (or `plugin.json`) manifests into `~/.config/vapor/plugins/<name>/` to react to pool events (`session_started`, `session_ended`, `limit_hit`, `handoff_committed`, `reset_eligible`) or provide capabilities like `claim_reset:<provider>`.
- **Formally verified core:** Pool ranking, lease conservation, rotation safety, and VT grid bounds are checked with Lean 4, TLA+, Kani, deterministic simulation testing, and property-based tests.

## Install

### One-line installer (macOS ARM64, Linux x86_64 & ARM64)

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
