# Vapor

Open-source, Linux-first subscription router and terminal session wrapper for AI coding agents (**Claude Code**, **Codex**, and **Antigravity**), designed to run natively inside [**Rex**](https://superlogical.com).

## What Vapor Does

- **In-place account rotation:** Run `vapor claude`, `vapor codex`, or `vapor agy` inside any Rex pane. When an account hits a usage limit, Vapor verifies quota exhaustion, stages the transcript/handoff bundle, boots a replacement on the best available account, checks `NoStaleOriginalStop`, and swaps the child PTY **in-place**—your Rex pane, scrollback, and mobile view never jump.
- **Native usage probing & Codex auto-reset claiming:** `vapord` probes live quota windows natively via Claude `/usage`, Codex `app-server`, and Antigravity `agy usage --json`. When a Codex account has an earned reset available, Vapor can redeem it inline during a session or on demand via `vapor pool claim-reset <account-id>` without rotating away.
- **Lifecycle plugin seam:** Drop `plugin.toml` (or `plugin.json`) manifests into `~/.config/vapor/plugins/<name>/` to subscribe to pool and session lifecycle events (`session_started`, `session_ended`, `limit_hit`, `handoff_committed`, `reset_eligible`) or provide custom capabilities like `claim_reset`. Inspect and test plugins with `vapor plugin ls` and `vapor plugin test <name>`.
- **Interactive Pool TUI:** Run bare `vapor` (or `vapor tui`) to inspect account readiness, quota windows, active leases, and live probes. Renders high-resolution charts via the Kitty Graphics Protocol in Rex and Ghostty, with automatic Unicode fallback everywhere else (`--no-graphics` / `--graphics`).
- **Multi-machine pooling via Rex:** Run one `vapord` pool coordinator on your Rex home server (`rex home`). Remote machines connect via `rex forward` or Tailscale to share account leases, usage telemetry, and fallback routing.
- **Native Rex & Mobile Status (`OSC 7501`):** Vapor emits Program Status Protocol (`OSC 7501`) transitions (`working`, `idle`, `blocked`, `done`, `error`) so Rex desktop, Rex iOS, and third-party clients like Moshi show live agent status automatically.
- **Formally verified core:**
  - **TLA+** (`specs/`): Protocol safety invariants (`InPlaceRotation.tla`, `PoolLease.tla`) + Rust trace validation.
  - **Lean 4** (`proofs/`): Machine-checked proofs of pool ranking total order, 5h-window demotion, frontier cap, and lease conservation.
  - **Kani** (`crates/vapor-vt/`): Bounded memory & index safety on the VT grid and scrollback.
  - **DST** (`crates/vapor-sim/`): Seeded deterministic simulation testing across simulated networks, flaky CLIs, and race conditions.
  - **PBT** (`proptest`): Property-based testing on state transitions, ANSI byte chunking, and transcript parsers.

## Installation

### One-line install (macOS ARM64, Linux x86_64 & ARM64)

```bash
curl -fsSL https://raw.githubusercontent.com/hraness/vapor/main/scripts/install.sh | sh
```

Installs `vapor` and `vapord` into `~/.local/bin` (override with `VAPOR_INSTALL_DIR`).

### From source with Cargo

```bash
cargo install --git https://github.com/hraness/vapor.git vapor vapord
```

## Quick Start

1. **Import your existing local sign-ins** (`~/.claude`, `~/.codex`, `~/.gemini/antigravity-cli`, plus any `$CLAUDE_CONFIG_DIR` / `$CODEX_HOME` or `~/.config/vapor/profiles/*`):

   ```bash
   vapor pool import
   vapor pool ls
   ```

2. **Open the live TUI** (Kitty Graphics Protocol in Rex/Ghostty, Unicode fallback elsewhere):

   ```bash
   vapor
   # Force Unicode-only or Kitty Graphics mode:
   vapor tui --no-graphics
   vapor tui --graphics
   ```

3. **Launch an agent with automatic in-place account rotation:**

   ```bash
   vapor claude
   vapor codex
   vapor agy
   ```

4. **Check pool & Rex status:**

   ```bash
   vapor pool status
   vapor rex status
   ```

5. **Optional — run the shared pool daemon (`vapord`):**

   ```bash
   vapord
   # Clients default to http://127.0.0.1:7845 (override with VAPOR_DAEMON_URL)
   ```

6. **Claim earned resets & manage lifecycle plugins:**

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

## Development & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

MIT — see [LICENSE](LICENSE).
