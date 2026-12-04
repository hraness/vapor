# Vapor Formal Specifications (`specs/`)

This directory contains TLA+ formal specifications and a zero-dependency trace validator for Vapor's core safety-critical protocols.

## Specifications

### 1. `InPlaceRotation.tla` (`InPlaceRotation.cfg`)
Models Vapor's in-place PTY swap state machine (`RotationPhase`, `RotationInput`, `RotationEffect`, and `TraceEvent` in `crates/vapor-core/src/contracts.rs`).

- **Phases**: `running`, `looking_for_account`, `staging_replacement`, `awaiting_admission`, `confirming_original`, `swapping_in_place`, `withdrawing`.
- **Safety Invariants**:
  - `TypeOK` — all state variables stay within their typed domains.
  - `NoStaleOriginalStop` — the original child is **never** stopped if `transcript_advanced \/ quota_renewed \/ ~still_limited`.
  - `KeepTypedReplacement` — if the user typed into the replacement before commit or withdraw, the replacement is released as an independent session and never retired/killed.
  - `NoLostQueuedPrompts` — queued prompts are never dropped on commit or withdraw (`all_queued_ever = queued_prompts \cup delivered_prompts`).
  - `MonotonicSwapEpoch` / `MonotonicSwapEpochStep` — `swap_epoch` never decreases and increments by 1 only on swap commit.

### 2. `PoolLease.tla` (`PoolLease.cfg`)
Models multi-machine `vapord` lease coordination (`Lease`, `LeaseToken`, `AccountRecord`, `AccountReadiness`, and `ModelTier` in `crates/vapor-proto/src/lib.rs`) with monotonic fencing tokens, TTL expiry, and active session counters.

- **Safety Invariants**:
  - `TypeOK` — all state variables and lease records stay within their typed domains.
  - `NoDoubleLease` — no two active leases share a fencing token or a session.
  - `FencingMonotonic` / `FencingMonotonicStep` — fencing tokens strictly increase and stale tokens cannot mutate state.
  - `ActiveCountMatchesLeases` — `active_sessions` and `active_frontier_sessions` always match the live lease set per account.
  - `NonNegativeCounts` — counters are never negative and `active_frontier_sessions <= active_sessions`.

## Running Locally

### Trace Validator
Run the built-in self-test suite (zero external dependencies, Python 3 only):
```bash
python3 specs/validate_trace.py --self-test
```

Validate a JSONL trace emitted by `vapor-core` or `vapor-sim`:
```bash
python3 specs/validate_trace.py path/to/trace.jsonl
```

### Combined Check Script (Trace Validator + TLC)
```bash
bash specs/check.sh
```

To run TLC locally, install a Java runtime and place `tla2tools.jar` in `~/.local/share/tla2tools.jar` (or pass `TLA2TOOLS_JAR=/path/to/tla2tools.jar`):
```bash
mkdir -p ~/.local/share
curl -fsSL -o ~/.local/share/tla2tools.jar \
  https://github.com/tlaplus/tlaplus/releases/latest/download/tla2tools.jar
bash specs/check.sh
```

## Running in CI

When `CI=true` and `java` is installed in the CI runner, `specs/check.sh` automatically downloads `tla2tools.jar` to `/tmp/tla2tools.jar`, runs `validate_trace.py --self-test`, and model-checks both `InPlaceRotation.cfg` and `PoolLease.cfg` with TLC.
