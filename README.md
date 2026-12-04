# Vapor

Open-source, Linux-first subscription router and terminal session wrapper for AI coding agents (**Claude Code**, **Codex**, and **Antigravity**), designed to run natively inside [**Rex**](https://superlogical.com).

## What Vapor Does

- **In-place account rotation:** Run `vapor claude`, `vapor codex`, or `vapor agy` inside any Rex pane. When an account hits a usage limit, Vapor verifies quota exhaustion, stages the transcript/handoff bundle, boots a replacement on the best available account, checks `NoStaleOriginalStop`, and swaps the child PTY **in-place**—your Rex pane, scrollback, and mobile view never jump.
- **Multi-machine pooling via Rex:** Run one `vapord` pool coordinator on your Rex home server (`rex home`). Remote machines connect via `rex forward` or Tailscale to share account leases, usage telemetry, and fallback routing.
- **Native Rex & Mobile Status (`OSC 7501`):** Vapor emits Program Status Protocol (`OSC 7501`) transitions (`working`, `idle`, `blocked`, `done`, `error`) so Rex desktop, Rex iOS, and third-party clients like Moshi show live agent status automatically.
- **Formally verified core:**
  - **TLA+** (`specs/`): Protocol safety invariants (`InPlaceRotation.tla`, `PoolLease.tla`) + Rust trace validation.
  - **Lean 4** (`proofs/`): Machine-checked proofs of pool ranking total order, 5h-window demotion, frontier cap, and lease conservation.
  - **Kani** (`crates/vapor-vt/`): Bounded memory & index safety on the VT grid and scrollback.
  - **DST** (`crates/vapor-sim/`): Seeded deterministic simulation testing across simulated networks, flaky CLIs, and race conditions.
  - **PBT** (`proptest`): Property-based testing on state transitions, ANSI byte chunking, and transcript parsers.

## Quick Start

```bash
cargo test --workspace
```

## License

MIT — see [LICENSE](LICENSE).
