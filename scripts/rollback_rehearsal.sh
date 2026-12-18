#!/usr/bin/env bash
# Release rollback rehearsal (#1302).
#
# Builds the deployed baseline Wasm and the candidate Wasm, deploys the old
# code, upgrades to the new code, exercises a representative operation, rolls the
# code back to the baseline Wasm, and verifies state stays readable. Also checks
# that a non-admin or unknown-hash rollback is rejected without mutating state.
#
# Usage: bash scripts/rollback_rehearsal.sh [--base-ref REF]
#   --base-ref REF   git commit, tag or branch deployed on-chain (default: HEAD~1)
#
# Requires: git, cargo, and the wasm32v1-none Rust target.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
exec bash "$ROOT/scripts/migration_fixture.sh" --filter rollback_rehearsal "$@"
