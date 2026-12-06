#!/usr/bin/env bash
# Code-enforced repository hygiene & architectural boundary gate for vaportown/vapor.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FAIL=0
python3 "$ROOT_DIR/scripts/generate-surface.py" --check || FAIL=1
python3 -I "$ROOT_DIR/crates/vapord/src/test_agy_login.py" || FAIL=1

# 1. Every GitHub Action in .github/workflows/*.yml must be pinned to a 40-hex commit SHA
#    and every workflow must declare top-level `permissions:`.
for wf in "$ROOT_DIR"/.github/workflows/*.yml "$ROOT_DIR"/.github/workflows/*.yaml; do
  [[ -f "$wf" ]] || continue
  rel="${wf#"$ROOT_DIR/"}"
  if ! grep -q '^permissions:' "$wf"; then
    echo "FAIL: $rel missing top-level 'permissions:' declaration" >&2
    FAIL=1
  fi
  while IFS= read -r line; do
    ref="$(printf '%s\n' "$line" | sed -nE 's/^[[:space:]]*(-[[:space:]]*)?uses:[[:space:]]*([^[:space:]#]+).*/\2/p')"
    [[ -z "$ref" || "$ref" == ./* ]] && continue
    if ! [[ "$ref" =~ ^[^@]+@[0-9a-f]{40}$ ]]; then
      echo "FAIL: $rel uses unpinned action '$ref' (must be 40-hex SHA)" >&2
      FAIL=1
    fi
  done < <(grep -E '^[[:space:]]*(-[[:space:]]*)?uses:' "$wf" || true)
done

# 2. Enforce zero-I/O crate boundary: vapor-proto, vapor-core, and vapor-vt must never depend
#    on async/network/PTY runtimes (tokio, axum, reqwest, portable-pty).
if command -v python3 >/dev/null 2>&1 && command -v cargo >/dev/null 2>&1; then
  cargo metadata --manifest-path "$ROOT_DIR/Cargo.toml" --format-version 1 --no-deps | python3 -c '
import json, sys
data = json.load(sys.stdin)
pure = {"vapor-proto", "vapor-core", "vapor-vt"}
forbidden = {"tokio", "axum", "reqwest", "portable-pty"}
errs = []
for pkg in data["packages"]:
    if pkg["name"] in pure:
        for dep in pkg["dependencies"]:
            if dep["name"] in forbidden and dep.get("kind") is None:
                p_name = pkg["name"]
                d_name = dep["name"]
                errs.append(f"pure crate {p_name} depends on forbidden runtime crate {d_name}")
if errs:
    for e in errs:
        print("FAIL:", e, file=sys.stderr)
    sys.exit(1)
' || FAIL=1
fi

if [[ "$FAIL" -ne 0 ]]; then
  exit 1
fi
echo "verify-repo OK (workflows SHA-pinned with permissions; pure crate boundaries intact)."
