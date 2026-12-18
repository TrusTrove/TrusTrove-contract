#!/usr/bin/env bash
# local_fixture.sh — one-command local Soroban fixture (#1301).
#
# Starts a local Soroban network, builds the workspace, deploys the four core
# contracts (registry, invoice, escrow, pool), configures the references and a
# native funding asset, and prints the non-secret fixture IDs for tests.
#
# Usage:
#   bash scripts/local_fixture.sh
#
# Optional environment:
#   STELLAR_BIN=/path/to/stellar   override the stellar CLI binary
#   STELLAR_LOCAL_RPC_URL=...      local RPC URL (default http://localhost:8000/soroban/rpc)
#   TRUSTTROVE_LOCAL_SKIP_START=1  reuse an already-running local network
#
# Account aliases (non-secret) created/funded on the local network:
#   fixture-admin, fixture-issuer, fixture-buyer, fixture-lp
#
# Output is KEY=VALUE lines on stdout with contract/account addresses only; no
# secret keys are printed. The local network is left running for tests.

set -euo pipefail

case "${1:-}" in
  "")
    ;;
  -h|--help)
    sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  *)
    echo "ERROR: unknown argument: $1 (use --help for usage)" >&2
    exit 2
    ;;
esac

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

LOCAL_RPC_URL="${STELLAR_LOCAL_RPC_URL:-http://localhost:8000/soroban/rpc}"
LOCAL_PASSPHRASE="Standalone Network ; February 2017"
POOL_SALT="${TRUSTTROVE_LOCAL_POOL_SALT:-1111111111111111111111111111111111111111111111111111111111111111}"

die() {
  echo "ERROR: $*" >&2
  exit 1
}

if [ "${TRUSTTROVE_LOCAL_SKIP_START:-0}" != "1" ]; then
  if [ -n "${STELLAR_BIN:-}" ] && [ -x "$STELLAR_BIN" ]; then
    STELLAR="$STELLAR_BIN"
  elif command -v stellar >/dev/null 2>&1; then
    STELLAR="$(command -v stellar)"
  else
    die "stellar CLI not found on PATH; install it or set STELLAR_BIN"
  fi
else
  STELLAR="${STELLAR_BIN:-stellar}"
fi

# 1. Start/configure the local network.
if [ "${TRUSTTROVE_LOCAL_SKIP_START:-0}" != "1" ]; then
  echo "==> Starting local Soroban network..." >&2
  "$STELLAR" container start local --limits unlimited >&2
fi

if ! "$STELLAR" network ls 2>/dev/null | grep -qE '(^|[[:space:]])local([[:space:]]|$)'; then
  echo "==> Configuring local network..." >&2
  "$STELLAR" network add local \
    --rpc-url "$LOCAL_RPC_URL" \
    --network-passphrase "$LOCAL_PASSPHRASE" >&2
fi

# 2. Build contracts.
echo "==> Building contracts..." >&2
"$STELLAR" contract build >&2

WASM_DIR="target/wasm32v1-none/release"
for wasm in trusttrove_registry trusttrove_invoice trusttrove_escrow trusttrove_pool; do
  [ -f "$WASM_DIR/$wasm.wasm" ] || die "missing built WASM: $WASM_DIR/$wasm.wasm"
done

# 3. Create/fund non-secret test accounts.
echo "==> Preparing fixture accounts..." >&2
ensure_account() {
  local name="$1"
  if "$STELLAR" keys ls 2>/dev/null | grep -qx "$name"; then
    "$STELLAR" keys fund "$name" --network local >&2 2>/dev/null || true
  else
    "$STELLAR" keys generate "$name" --network local --fund >&2
  fi
}

ADMIN_KEY="fixture-admin"
ISSUER_KEY="fixture-issuer"
BUYER_KEY="fixture-buyer"
LP_KEY="fixture-lp"
for key in "$ADMIN_KEY" "$ISSUER_KEY" "$BUYER_KEY" "$LP_KEY"; do
  ensure_account "$key"
done

address_of() {
  local key="$1"
  local out addr
  out=$("$STELLAR" keys address "$key" 2>&1)
  addr=$(printf '%s\n' "$out" | grep -oE 'G[A-Z2-7]{55}' | tail -1)
  [ -n "$addr" ] || die "could not resolve address for key '$key': $out"
  printf '%s\n' "$addr"
}

ADMIN_ADDRESS="$(address_of "$ADMIN_KEY")"
ISSUER_ADDRESS="$(address_of "$ISSUER_KEY")"
BUYER_ADDRESS="$(address_of "$BUYER_KEY")"
LP_ADDRESS="$(address_of "$LP_KEY")"

# 4. Deploy the asset (native Stellar Asset Contract) and contracts.
echo "==> Deploying native asset contract..." >&2
ASSET_OUT=$("$STELLAR" contract asset deploy --asset native --source "$ADMIN_KEY" --network local 2>&1)
ASSET_ID=$(printf '%s\n' "$ASSET_OUT" | grep -oE 'C[A-Z2-7]{55}' | tail -1)
[ -n "$ASSET_ID" ] || die "could not parse asset contract id from: $ASSET_OUT"

deploy_contract() {
  local label="$1"
  local wasm="$2"
  shift 2
  local -a cmd=("$STELLAR" contract deploy
    --wasm "$wasm"
    --source "$ADMIN_KEY"
    --network local)
  if [ "$#" -gt 0 ]; then
    cmd+=(-- "$@")
  fi
  local out id
  if ! out=$("${cmd[@]}" 2>&1); then
    die "deploy failed for $label: $out"
  fi
  id=$(printf '%s\n' "$out" | grep -oE 'C[A-Z2-7]{55}' | tail -1)
  [ -n "$id" ] || die "could not parse contract id for $label from: $out"
  printf '%s\n' "$id"
}

echo "==> Deploying registry..." >&2
REGISTRY_ID=$(deploy_contract registry "$WASM_DIR/trusttrove_registry.wasm" \
  --admin "$ADMIN_ADDRESS")

echo "==> Deploying invoice..." >&2
INVOICE_ID=$(deploy_contract invoice "$WASM_DIR/trusttrove_invoice.wasm" \
  --admin "$ADMIN_ADDRESS" \
  --registry_contract "$REGISTRY_ID")

echo "==> Predicting and deploying pool/escrow pair..." >&2
POOL_ID_OUT=$("$STELLAR" contract id wasm \
  --salt "$POOL_SALT" \
  --source-account "$ADMIN_ADDRESS" \
  --network local 2>&1)
PREDICTED_POOL_ID=$(printf '%s\n' "$POOL_ID_OUT" | grep -oE 'C[A-Z2-7]{55}' | tail -1)
[ -n "$PREDICTED_POOL_ID" ] || die "could not predict pool contract id from: $POOL_ID_OUT"

ESCROW_ID=$(deploy_contract escrow "$WASM_DIR/trusttrove_escrow.wasm" \
  --admin "$ADMIN_ADDRESS" \
  --pool_contract "$PREDICTED_POOL_ID" \
  --usdc_asset "$ASSET_ID")

POOL_DEPLOY_OUT=$("$STELLAR" contract deploy \
  --wasm "$WASM_DIR/trusttrove_pool.wasm" \
  --source "$ADMIN_KEY" \
  --network local \
  --salt "$POOL_SALT" \
  -- \
  --admin "$ADMIN_ADDRESS" \
  --invoice_contract "$INVOICE_ID" \
  --escrow_contract "$ESCROW_ID" \
  --funding_asset "$ASSET_ID" \
  --registry_contract "$REGISTRY_ID" \
  --treasury "$ADMIN_ADDRESS" \
  --min_initial_deposit 10000000 \
  --share_name '"TrusTrove Local Pool Shares"' \
  --share_symbol '"TT-LOCAL"' \
  --share_decimals 7 2>&1) || die "deploy failed for pool: $POOL_DEPLOY_OUT"
POOL_ID=$(printf '%s\n' "$POOL_DEPLOY_OUT" | grep -oE 'C[A-Z2-7]{55}' | tail -1)
[ -n "$POOL_ID" ] || die "could not parse contract id for pool from: $POOL_DEPLOY_OUT"
[ "$POOL_ID" = "$PREDICTED_POOL_ID" ] || die "pool id mismatch: deployed $POOL_ID != predicted $PREDICTED_POOL_ID"

# 5. Wire references and supported asset.
echo "==> Wiring contract references and asset..." >&2
invoke() {
  local id="$1"
  shift
  "$STELLAR" contract invoke \
    --id "$id" \
    --source "$ADMIN_KEY" \
    --network local \
    -- "$@" >&2
}

invoke "$INVOICE_ID" set_pool_contract --pool_contract "$POOL_ID"
invoke "$INVOICE_ID" set_escrow_contract --escrow_contract "$ESCROW_ID"
invoke "$INVOICE_ID" add_supported_asset --asset "$ASSET_ID"
invoke "$ESCROW_ID" set_invoice_contract --invoice_contract "$INVOICE_ID"

# 6. Print deterministic, non-secret IDs for tests.
cat <<EOF
FIXTURE_NETWORK=local
FIXTURE_RPC_URL=$LOCAL_RPC_URL
FIXTURE_NETWORK_PASSPHRASE=$LOCAL_PASSPHRASE
FIXTURE_ADMIN_ACCOUNT=$ADMIN_KEY
FIXTURE_ISSUER_ACCOUNT=$ISSUER_KEY
FIXTURE_BUYER_ACCOUNT=$BUYER_KEY
FIXTURE_LP_ACCOUNT=$LP_KEY
FIXTURE_ADMIN_ADDRESS=$ADMIN_ADDRESS
FIXTURE_ISSUER_ADDRESS=$ISSUER_ADDRESS
FIXTURE_BUYER_ADDRESS=$BUYER_ADDRESS
FIXTURE_LP_ADDRESS=$LP_ADDRESS
FIXTURE_ASSET_CONTRACT_ID=$ASSET_ID
FIXTURE_REGISTRY_CONTRACT_ID=$REGISTRY_ID
FIXTURE_INVOICE_CONTRACT_ID=$INVOICE_ID
FIXTURE_ESCROW_CONTRACT_ID=$ESCROW_ID
FIXTURE_POOL_CONTRACT_ID=$POOL_ID
EOF
