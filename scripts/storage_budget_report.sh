#!/usr/bin/env bash
# storage_budget_report.sh — fixed-workload storage budget report (#1303).
#
# Runs tests/integration/tests/storage_budget.rs against a fixed workload of
# profiles, LP deposits, invoices, and escrow actions, then reports ledger entry
# count and serialized XDR bytes compared with
# scripts/fixtures/storage_budget_baseline.json.
#
# Usage:
#   bash scripts/storage_budget_report.sh                 # print report + deltas
#   bash scripts/storage_budget_report.sh --check         # fail on baseline drift
#   bash scripts/storage_budget_report.sh --update-baseline
#
# Requires cargo and the workspace Rust toolchain.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MODE_ARGS=()

while [ "$#" -gt 0 ]; do
  case "$1" in
    --check) MODE_ARGS+=(--check); shift ;;
    --update-baseline) MODE_ARGS+=(--update-baseline); shift ;;
    -h|--help)
      sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1 (use --help for usage)" >&2
      exit 2
      ;;
  esac
done

OUT="${STORAGE_BUDGET_OUT:-$ROOT/target/storage-budget-report.json}"
rm -f "$OUT"
mkdir -p "$(dirname "$OUT")"

echo "==> Running fixed-workload storage budget test..." >&2
(
  cd "$ROOT"
  STORAGE_BUDGET_OUT="$OUT" cargo test \
    -p trusttrove-integration-tests \
    --test storage_budget \
    -- --nocapture
) >&2

if [ ! -f "$OUT" ]; then
  echo "ERROR: storage budget test did not write $OUT" >&2
  exit 1
fi

python3 "$ROOT/scripts/storage_budget_report.py" \
  --current "$OUT" \
  --baseline "$ROOT/scripts/fixtures/storage_budget_baseline.json" \
  "${MODE_ARGS[@]}"
