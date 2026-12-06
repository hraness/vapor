#!/usr/bin/env bash
# Code-enforced test-time and critical hot-path performance budget gate for vaportown/vapor.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Keep rustdoc validation outside the warm-runtime metric: --no-run does not
# precompile doc tests, so timing default `cargo test` includes compiler work.
# Documentation examples retain their own mandatory gate.
cargo test --manifest-path "$ROOT_DIR/Cargo.toml" --workspace --doc --quiet
cargo test --manifest-path "$ROOT_DIR/Cargo.toml" --workspace --all-targets --no-run --quiet

START_MS="$(python3 -c 'import time; print(int(time.time()*1000))')"
cargo test --manifest-path "$ROOT_DIR/Cargo.toml" --workspace --all-targets --quiet
END_MS="$(python3 -c 'import time; print(int(time.time()*1000))')"
ELAPSED_MS=$((END_MS - START_MS))

PERF_OUT="$(cargo test --manifest-path "$ROOT_DIR/Cargo.toml" -p vapor-sim --release --test perf_budgets -- --nocapture)"
printf '%s\n' "$PERF_OUT"

cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --release --bins --quiet
python3 "$ROOT_DIR/scripts/test-surface-session.py" "$ROOT_DIR/target/release"
python3 "$ROOT_DIR/scripts/test-managed-codex.py" --vapor "$ROOT_DIR/target/release/vapor"
python3 "$ROOT_DIR/scripts/test-account-onboarding.py" "$ROOT_DIR/target/release"
VAPOR_BIN_MB="$(python3 -c "import os,sys; print(round(os.path.getsize(sys.argv[1])/(1024*1024), 2))" "$ROOT_DIR/target/release/vapor")"
VAPORD_BIN_MB="$(python3 -c "import os,sys; print(round(os.path.getsize(sys.argv[1])/(1024*1024), 2))" "$ROOT_DIR/target/release/vapord")"
PERF_OUT="$(printf '%s\nPERF_METRIC vapor_bin_mb=%s\nPERF_METRIC vapord_bin_mb=%s\n' "$PERF_OUT" "$VAPOR_BIN_MB" "$VAPORD_BIN_MB")"

python3 - "$ROOT_DIR/budgets.json" "$ELAPSED_MS" "$PERF_OUT" <<'PY'
import json, os, re, sys

cfg_path, elapsed_ms, perf_out = sys.argv[1], int(sys.argv[2]), sys.argv[3]
cfg = json.load(open(cfg_path))
budgets = cfg["budgets"]
ratchet_ratio = cfg.get("ratchetHeadroomRatio", 0.2)

measured = {"workspace_test_ms": float(elapsed_ms)}
for m in re.finditer(r"PERF_METRIC\s+([a-z0-9_]+)=([0-9.]+)", perf_out):
    measured[m.group(1)] = float(m.group(2))

rows = []
failures = []
ratchets = []

for key, spec in budgets.items():
    if key not in measured:
        failures.append(f"missing metric {key}")
        continue
    actual = measured[key]
    unit = spec["unit"]
    goal = spec["goal"]

    if "max" in spec:
        limit = spec["max"]
        ok = actual <= limit
        headroom = (limit - actual) / limit
        limit_str = f"<= {limit} {unit}"
        goal_str = f"<= {goal} {unit}"
        suggested = round(actual * 1.25, 1)
    else:
        limit = spec["min"]
        ok = actual >= limit
        headroom = (actual - limit) / max(actual, 1e-6)
        limit_str = f">= {limit} {unit}"
        goal_str = f">= {goal} {unit}"
        suggested = round(actual * 0.8, 1)

    status = "FAIL" if not ok else ("RATCHET" if headroom >= ratchet_ratio else "OK")
    if not ok:
        failures.append(f"{key}: {actual} {unit} violates {limit_str}")
    elif headroom >= ratchet_ratio:
        ratchets.append(f"{key}: {actual} {unit} ({int(headroom * 100)}% headroom — consider ratcheting to {suggested} {unit})")

    rows.append(f"| `{key}` | **{actual} {unit}** | {limit_str} | {goal_str} | {status} |")

lines = [
    "### Performance & Build Budgets (`vapor`)",
    "",
    "| Metric | Actual | Budget | Burn-Down Goal | Status |",
    "| :--- | ---: | ---: | ---: | :---: |",
    *rows,
    "",
]
if ratchets:
    lines.append("**Ratchet opportunities (>20% headroom):**")
    lines.extend(f"- {r}" for r in ratchets)
    lines.append("")

out = "\n".join(lines)
print(out)
summary = os.environ.get("GITHUB_STEP_SUMMARY")
if summary:
    with open(summary, "a", encoding="utf-8") as f:
        f.write(out + "\n")

if failures:
    print("BUDGET CHECK FAILED:", "; ".join(failures), file=sys.stderr)
    sys.exit(1)
PY
