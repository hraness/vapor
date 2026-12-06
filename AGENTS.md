# Vapor: agent and engineering guidelines

Vapor is a source-available (FSL-1.1-MIT) subscription router, shared client state and plugin runtime (`vapor-app-core`, `vapor-store`, and `vapor-plugin-host`), and in-place terminal session wrapper for **Claude Code**, **Codex**, and **Antigravity (`agy`)** on **macOS** and **Linux**, with optional **Rex** pane dispatch.

## Core engineering principles

1. **Velocity and rigor, zero verification theater:**
   Use each verification tool strictly where it has the highest bug-catching return. Never burden fast-iterating UI or glue code with heavy formal proofs, and never skip formal invariants on load-bearing concurrency or untrusted-input parsers.
2. **Sub-5-second inner loop:**
   - Local `cargo test --workspace` must stay **under 5 seconds** (no sleeps, no external network calls, and no flaky wall-clock timing).
   - Keep `vapor-proto`, `vapor-core`, and `vapor-vt` **zero-I/O** with near-zero dependencies so incremental checks stay under **1 second**.
   - Heavy formal checks (**TLA+ TLC**, **Lean 4**, and **Kani**) run in parallel GitHub Actions Linux CI jobs and must never slow local iteration.
3. **Stable Rust only:**
   Avoid nightly-only compiler plugins (such as Flux or Verus) so any contributor can run `cargo test` on standard stable Rust. Use Rust newtypes and enums ("parse, don't validate": `BasisPoints`, `LeaseToken`, `SwapEpoch`, `RotationPhase`) to enforce invariants at compile time.
4. **Regression-first bug fixes:**
   Every bug fix in `vapor-core`, `vapor-vt`, `vapor-providers`, `vapor-app-core`, `vapor-store`, `vapor-tui`, or `vapord` must add a failing regression test (or a pinned `vapor-sim` DST seed) before applying the fix.
5. **Public product hygiene:**
   Keep `vaportown/vapor` general-purpose and free of personal or private machine references. Never read or log auth tokens or secrets.

---

## Writing and documentation standards (`WRITING.md` & `STYLE.md`)

All coding and writing agents must read and obey synced [`WRITING.md`](WRITING.md) and [`STYLE.md`](STYLE.md) (canonical source in `vaportown/.github`) before touching any copy, `README.md`, `docs/*.md`, CLI help or error strings, or TUI labels:

- **Builder-to-builder register:** Lead with the user's capability in concrete developer English, state the mechanism that makes it true in one sentence, and show an executable command or representative output immediately.
- **Punctuation and casing:** Zero em dashes (`U+2014`) in authored prose, Oxford comma everywhere (`Claude Code, Codex, and Antigravity`), sentence case for headings, UI labels, and table headers, and zero exclamation marks or all-caps emphasis.
- **Banned lexicon:** Never use AI-slop vocabulary (*delve, seamless, robust, powerful, unlock, empower, elevate, landscape, harness* as a verb, *battle-tested, first-class*), filler intensifiers (*simply, just, easily, effortlessly, cleanly, genuinely, really*), self-grading adjectives (*calm, honest, plain, clear, real, checked, lightweight, thoughtful*), or PR-diff markers (*now, no longer, still, existing, formerly, v0.2*) outside changelogs.
- **Backstage vs. frontstage:** Keep internal TLA+, Lean 4, and protocol identifiers (`NoStaleOriginalStop`, `OSC 7501`, `PoolLease`, `SwapEpoch`) inside `## Verification & architecture` or `specs/`, never in README hero openings or top-level feature bullets.
- **Canonical names and URLs:** Write `Vapor` for the product suite (`vaportown` is the GitHub org; `vapor.town` is the domain). Point every repository and raw asset URL to `vaportown/*` (never `hraness/*`).

---

## Verification & architecture

| Crate / directory | Required verification | Explicitly out of scope |
| :--- | :--- | :--- |
| **`vapor-core`** | Rust newtypes + **`proptest` PBT** + **`vapor-sim` DST** + **TLA+** (when changing `InPlaceRotation` / `PoolLease` protocol) + **Lean 4** (only when changing `usage::rank` or lease conservation laws) | None |
| **`vapor-vt`** | Rust types + **`proptest` PBT** (arbitrary byte-chunk invariance) + **Kani** (bounded memory, index, and panic freedom on untrusted terminal bytes) | TLA+, Lean 4 |
| **`vapor-app-core`** | Presenter, slot-advice, worktree folding, and QuickJS-NG TypeScript lens tests + UniFFI C-ABI checks | Lean 4, Kani |
| **`vapor-store`** | SQLite WAL, FTS5, vector index, Ed25519 `.vpkg` bundle verification, and outbox/sync unit tests | Lean 4, Kani |
| **`vapor-providers`** | Unit fixtures + **`proptest` PBT** on parsers (`agy`, Codex rollout, and Claude transcripts) + live-PTY E2E | TLA+, Lean 4, Kani |
| **`vapor-tui`** | Headless `ratatui::TestBackend` snapshots + **`proptest` PBT** (resize, fuzz, and key-sequence crash freedom, Kitty APC chunking, OSC 8 safety) + **DST chaos snapshots** in `vapor-sim` | **No TLA+, Lean 4, or Kani** (high-velocity visual UI; CBMC chokes on floats and UI crates) |
| **`vapord`** | Loopback HTTP/WS + Unix-socket integration tests + `PoolLedger::verify_invariants()` + `vapor-plugin-host` tests | Lean 4, Kani |
| **`vapor`** | CLI parser unit tests + live-PTY end-to-end swap tests (`portable-pty` + mock CLIs) | Lean 4, Kani |
| **`vapor-sim`** | Seeded DST (`FaultConfig::aggressive()`, determinism check, and `specs/validate_trace.py` trace validation against TLA+) | None |

---

## Crate ownership and parallel swarm rules

The workspace is structured with explicit crate boundaries so parallel agents can work simultaneously without merge conflicts:

- Freeze cross-crate contracts in `crates/vapor-proto/src/lib.rs` and `crates/vapor-core/src/contracts.rs` before fanning out parallel workers.
- Give each worker strictly disjoint crate and file ownership.
- Before committing, always run:
  ```bash
  bash scripts/verify-repo.sh
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  ```
- When touching `specs/` or `InPlaceRotation` transitions, also run `bash specs/check.sh`.
- When touching `proofs/` or ranking and lease math, also run `cd proofs && lake build` (zero `sorry`).
- When touching `vapor-vt`, also run `cargo kani -p vapor-vt` when `kani` is available.

---

## Terminal session replays and UI token generation

Run the pinned `ra map` and `ra walk find-session` from this directory with:

```bash
bunx --package https://github.com/vaportown/ra/releases/download/v0.4.1/hraness-ra-0.4.1.tgz ra map
bunx --package https://github.com/vaportown/ra/releases/download/v0.4.1/hraness-ra-0.4.1.tgz ra walk find-session
```

The headless Rust test exercises the standard key handler and renderer, saving cell-grid SVG checkpoints for regular, compact, empty-search, and recovery states in the walk directory.

- Replay terminal voice review and microphone recovery with the same pinned command and `ra walk dictate-prompt` (recorder events are synthetic and require no physical microphone).
- Replay custom badge, menu action, and lens-disable recovery with `ra walk session-lens`.
- Replay approved plugin page discovery and removal with `ra walk workspace-pages`, and replay mouse selection, compact back navigation, contextual actions, and draft paste with `ra walk terminal-pointer` (both run headlessly against synthetic sessions and extension metadata).
- Workspace palette and font tokens live in `specs/ui/theme.toml`; responsive dimensions, named extension slots, and workspace shortcuts live in `specs/ui/workspace.spec.yaml`. Run `python3 scripts/generate-surface.py` (Python 3.11+) after editing either file. `scripts/verify-repo.sh` checks that generated Rust and Swift files (`VaporSurfaceTokens.swift`) match a fresh run.
- Run the signed ejection regression with `cargo test -p vapord --bin vapor-plugin-host ejected::tests`, which edits a synthetic built-in plugin source, syncs the signed bytes to a second store, approves its scopes there, and verifies the rendered slot. Linked daemons publish edits to `bonsai-namer/plugin.ts` or `forum/plugin.ts` on the next sync while keeping signing keys in private local state.
- Replay `ra walk onboard-codex-work` after `cargo build -p vapor -p vapord`. The journey needs Python 3, Node, a local Unix socket, and a PTY. It uses disposable provider fixtures.
- Replay `ra walk trail-budget` against local debug binaries after running `cargo build -p vapor -p vapord` and `bash scripts/stage-trail.sh target/debug`. The synthetic Codex meter and private temporary daemon require a Unix socket. Each release runs the same journey against the packaged binaries.
