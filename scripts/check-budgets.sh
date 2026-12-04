#!/usr/bin/env bash
# Code-enforced test-time budget gate for hraness/vapor.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

START_MS="$(python3 -c 'import time; print(int(time.time()*1000))')"
cargo test --manifest-path "$ROOT_DIR/Cargo.toml" --workspace --quiet
END_MS="$(python3 -c 'import time; print(int(time.time()*1000))')"
ELAPSED_MS=$((END_MS - START_MS))

python3 - "$ROOT_DIR/budgets.json" "$ELAPSED_MS" <<'PY'
import json, os, sys

cfg_path, elapsed_ms = sys.argv[1], int(sys.argv[2])
cfg = json.load(open(cfg_path))
spec = cfg["budgets"]["workspace_test_ms"]
ratchet_ratio = cfg.get("ratchetHeadroomRatio", 0.2)

mx = spec["max"]
goal = spec["goal"]
ok = elapsed_ms <= mx
headroom = (mx - elapsed_ms) / mx
status = "FAIL" if not ok else ("RATCHET" if headroom >= ratchet_ratio else "OK")

lines = [
    "### Performance & Build Budgets (`vapor`)",
    "",
    "| Metric | Actual | Max Budget | Burn-Down Goal | Status |",
    "| :--- | ---: | ---: | ---: | :---: |",
    f"| `workspace_test_ms` | **{elapsed_ms} ms** | {mx} ms | {goal} ms | {status} |",
    "",
]
if ok and headroom >= ratchet_ratio:
    suggested = int(elapsed_ms * 1.25)
    lines.append(f"- Ratchet opportunity: `workspace_test_ms` is {elapsed_ms} ms ({int(headroom*100)}% below {mx} ms — consider ratcheting max -> {suggested} ms)")
    lines.append("")

out = "\n".join(lines)
print(out)
summary = os.environ.get("GITHUB_STEP_SUMMARY")
if summary:
    with open(summary, "a", encoding="utf-8") as f:
        f.write(out + "\n")

if not ok:
    print(f"BUDGET CHECK FAILED: workspace_test_ms {elapsed_ms} ms > {mx} ms", file=sys.stderr)
    sys.exit(1)
PY
