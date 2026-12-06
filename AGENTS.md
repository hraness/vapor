# Vapor — Agent & Engineering Guidelines

Vapor is a source-available (FSL-1.1-MIT), Linux-first subscription router and in-place terminal session wrapper for **Claude Code**, **Codex**, and **Antigravity (`agy`)**, built to run natively inside **Rex**.

## Core Engineering Principles

1. **Velocity + Rigor, Zero Verification Theater:**
   Use each verification tool strictly where it has the highest bug-catching ROI. Never burden fast-iterating UI or glue code with heavy formal proofs, and never skip formal invariants on load-bearing concurrency or untrusted-input parsers.
2. **Lightning-Fast Inner Loop:**
   - Local `cargo test --workspace` MUST stay **under 5 seconds** (no sleeps, no external network calls, no flaky wall-clock timing).
   - Keep `vapor-proto`, `vapor-core`, and `vapor-vt` **zero-I/O** with near-zero dependencies so incremental checks stay under **1 second**.
   - Heavy formal checks (**TLA+ TLC**, **Lean 4**, **Kani**) run in parallel GitHub Actions Linux CI jobs and must never slow local iteration.
3. **Stable Rust Only:**
   Avoid nightly-only compiler plugins (such as Flux or Verus) so any contributor can run `cargo test` on standard stable Rust. Use Rust newtypes and enums ("parse, don't validate": `BasisPoints`, `LeaseToken`, `SwapEpoch`, `RotationPhase`) to enforce invariants at compile time.
4. **Regression-First Bug Fixes:**
   Every bug fix in `vapor-core`, `vapor-vt`, `vapor-providers`, `vapor-tui`, or `vapord` must add a failing regression test—or a pinned `vapor-sim` DST seed—before applying the fix.
5. **Public Product Hygiene:**
   Keep `vaportown/vapor` 100% general-purpose and free of personal/legacy machine references. Never read or log auth tokens or secrets.

---

## Verification Matrix by Crate

| Crate / Dir | Required Verification | Explicitly Out of Scope |
| :--- | :--- | :--- |
| **`vapor-core`** | Rust newtypes + **`proptest` PBT** + **`vapor-sim` DST** + **TLA+** (when changing `InPlaceRotation` / `PoolLease` protocol) + **Lean 4** (only when changing `usage::rank` or lease conservation laws) | — |
| **`vapor-vt`** | Rust types + **`proptest` PBT** (arbitrary byte-chunk invariance) + **Kani** (bounded memory/index/panic freedom on untrusted terminal bytes) | TLA+, Lean 4 |
| **`vapor-providers`** | Unit fixtures + **`proptest` PBT** on parsers (`agy`, Codex rollout, Claude transcripts) + real-PTY E2E | TLA+, Lean 4, Kani |
| **`vapor-tui`** | Headless `ratatui::TestBackend` snapshots + **`proptest` PBT** (resize/fuzz/key-sequence crash-freedom, Kitty APC chunking, OSC 8 safety) + **DST chaos snapshots** in `vapor-sim` | **No TLA+, Lean 4, or Kani** (high velocity visual surface; CBMC chokes on floats/UI crates) |
| **`vapord`** | Loopback HTTP/WS + Unix-socket integration tests + `PoolLedger::verify_invariants()` | Lean 4, Kani |
| **`vapor`** | CLI parser unit tests + real-PTY end-to-end swap tests (`portable-pty` + mock CLIs) | Lean 4, Kani |
| **`vapor-sim`** | Seeded DST (`FaultConfig::aggressive()`, determinism check, `specs/validate_trace.py` trace validation against TLA+) | — |

---

## Crate Ownership & Parallel Swarm Rules

The workspace is intentionally structured with clean crate boundaries so parallel agents can work simultaneously without merge conflicts:

- Freeze cross-crate contracts in `crates/vapor-proto/src/lib.rs` and `crates/vapor-core/src/contracts.rs` before fanning out parallel workers.
- Give each worker strictly disjoint crate/file ownership.
- Before committing, always run:
  ```bash
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  ```
- When touching `specs/` or `InPlaceRotation` transitions, also run `bash specs/check.sh`.
- When touching `proofs/` or ranking/lease math, also run `cd proofs && lake build` (zero `sorry`).
- When touching `vapor-vt`, also run `cargo kani -p vapor-vt` when `kani` is available.

## Terminal session journey

Replay approved plugin page discovery and removal with the same pinned command and
`ra walk workspace-pages`. Replay mouse selection, the compact back control, contextual actions, and draft paste with `ra walk terminal-pointer`. These headless journeys use synthetic sessions and extension metadata.

Run the pinned `ra map` and `ra walk find-session` from this directory with
`bunx --package https://github.com/vaportown/ra/releases/download/v0.4.1/hraness-ra-0.4.1.tgz ra`.
The headless Rust test uses the normal key handler and renderer. It saves cell-grid SVG
checkpoints for regular, compact, empty-search and recovery states in the walk directory.

Replay terminal voice review and microphone recovery with the same pinned command and
`ra walk dictate-prompt`. The recorder events are synthetic and require no microphone.

Use the pinned `ra walk session-lens` to replay a custom badge, menu action and recovery after disabling the lens.

The workspace palette and font names live in `specs/ui/theme.toml`. Responsive dimensions,
named extension slots and workspace shortcuts live in `specs/ui/workspace.spec.yaml`.
Use Python 3.11+ to run `python3 scripts/generate-surface.py` after a change. The repository
check compares all generated Rust and Swift sources with a fresh compilation. The Apple SDK
release includes `VaporSurfaceTokens.swift` for the native client. Replay the affected
journey when translating a surface change into the native adapters.

The signed ejection regression runs with `cargo test -p vapord --bin vapor-plugin-host ejected::tests`.
It edits a synthetic built-in source, syncs the signed bytes to a second store, approves its scopes there,
and checks the resulting slot. A linked daemon publishes edits to `bonsai-namer/plugin.ts` or
`forum/plugin.ts` on its next sync. The author's signing key stays in the private local state directory.

Replay `ra walk trail-budget` against local debug binaries after running `cargo build -p vapor -p vapord` and `bash scripts/stage-trail.sh target/debug`. The synthetic Codex meter and private temporary daemon require a Unix socket. Each release runs the same journey against the packaged binaries.
