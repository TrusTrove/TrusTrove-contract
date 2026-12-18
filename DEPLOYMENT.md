# Deployment Guide

This document covers prerequisites, deployment flow, contract
wiring order, verification, and rollback for the TrusTrove
smart contracts on Stellar.

## Prerequisites

| Tool | Version | Install |
|------|---------|---------|
| Rust | 1.85.0 | `rustup toolchain install 1.85.0` |
| wasm32v1-none target | — | `rustup target add wasm32v1-none --toolchain 1.85.0` |
| Soroban SDK | 23.5.3 (protocol 23) | Pinned in `Cargo.toml`; nothing to install |
| Stellar CLI | v23 or newer (protocol 23 support) | See [Stellar CLI docs](https://github.com/stellar/stellar-cli) |
| jq | latest | Required by `scripts/maintainer/update-readme-addresses.sh`, run automatically at the end of `deploy.sh`. See [jq docs](https://jqlang.github.io/jq/download/) |

The repo ships `rust-toolchain.toml` pinning channel `1.85.0` and
target `wasm32v1-none`. `rustup` picks it up automatically.

### Environment Variables

Copy `.env.example` to `.env` and fill in:

| Variable | Description |
|----------|-------------|
| `DEPLOYER_ACCOUNT` | Key alias for the deployer (default: `deployer`) |
| `USDC_ISSUER` | Stellar address of the USDC issuer on testnet |
| `XLM_ASSET` | XLM asset contract address (or native) - EXPERIMENTAL/INCOMPLETE |

## Testnet Deployment

### 1. Create and Fund Deployer

```bash
bash scripts/setup-testnet.sh
```

This creates a key named `deployer` and funds it via Friendbot.
Wait ~10 seconds after running before proceeding.

### 2. Deploy Contracts

```bash
bash scripts/deploy.sh
```

The script is **idempotent** — re-running skips already-deployed
contracts. Deployed addresses are saved to `.deployed-addresses`.

#### Flags

| Flag | Behavior |
|------|----------|
| *(none)* | Resume mode — skips already-deployed contracts |
| `--fresh` | Ignore saved addresses and redeploy everything |
| `--resume` | Explicit resume (same as default) |
| `--dry-run` | Print what would be deployed without executing |
| `--only <contract>` | Redeploy a single contract (hotfix mode) |
| `--help` | Show usage |

Successful deployments write `deployments.json` with the contract IDs, testnet
passphrase, source commit, and SHA-256 hashes of the four local release WASMs.
Both scripts require Python 3 to write the manifest. To verify release files
from the repository root, run:

```sh
python3 scripts/deployment_manifest.py verify deployments.json
```

This verifies the local build files. A resumed deployment may reuse existing
network addresses, so this check does not establish their on-chain code hashes.

Run `bash scripts/deploy.sh --dry-run` or `pwsh -File scripts/deploy.ps1 -DryRun`
to inspect the planned deployment and wiring. Preview needs no Stellar CLI.
It leaves `.deployed-addresses`, `.env.deployed`, and `deployments.json` intact.
With fresh mode, it plans against an empty address list without clearing it.

#### Single-Contract Hotfix Redeploys

To hotfix a single contract without rerunning the full pipeline, pass
`--only <contract>` where `<contract>` is one of:
`registry`, `invoice`, `escrow_usdc`, `pool_usdc`, `usdc_pair`,
`escrow_xlm`, `pool_xlm`, `xlm_pair`.

Because escrow and pool each receive the OTHER's address in their
constructor (issue #827), they are constructor-linked: `--only escrow_usdc`
and `--only pool_usdc` are automatically promoted to `usdc_pair` (the XLM
equivalents to `xlm_pair`) so both halves of a pair are always consistent.

```bash
# Redeploy only the invoice contract, keeping all other addresses intact:
bash scripts/deploy.sh --only invoice
```

When `--only` is passed, the script:
1. Clears the saved address(es) for the targeted step — for a pool/escrow
   target, the whole pair, its persisted deploy salt, and the invoice
   wiring markers that point at the replaced pair.
2. Loads all other saved addresses from `.deployed-addresses` for cross-contract references.
3. Runs `deploy_contract` (which atomically runs the contract's
   `__constructor`) only for the targeted step(s), plus any wiring calls
   that must be re-applied.
4. Generates `deployments.json` and updates `README.md` at the end (same as a full deploy).

### 3. Post-Deploy Wiring

After `deploy.sh` completes, copy the generated contract IDs
into the TrusTrove frontend:

```bash
cat .env.deployed
```

Paste the values into `trusttrove-app/.env.local`.

## Contract Wiring Order

Since issue #827 each contract's configuration is seeded by its protocol
`__constructor`, which runs inside the deploy transaction itself — there is
no separate `initialize` step. The deploy script still runs in a specific
order because each constructor references other contracts. Below is the
full wiring table.

### Wiring Table

| Step | Constructor / Setter | Auth | Constructor Args / Destination | Required Order |
|------|----------------------|------|-------------------------------|----------------|
| 1 | `registry.__constructor()` (deploy) | Deployer admin | — | First — no dependencies |
| 2 | `invoice.__constructor()` (deploy) | Deployer admin | Registry contract | After registry is deployed |
| 3 | `escrow_usdc.__constructor()` (deploy) | Deployer admin | Pool contract (pre-computed address, see note), USDC asset | Before pool_usdc — it is constructed against the pool's *predicted* address |
| 4 | `pool_usdc.__constructor()` (deploy) | Deployer admin | Invoice contract, Escrow contract, USDC asset, registry, treasury, share metadata | After escrow is deployed; deployed at the salt-derived address escrow was constructed against |
| 5 | `escrow_usdc.set_invoice_contract()` (optional, #997) | Escrow admin | — | After escrow + pool are live (defense-in-depth pin) |
| 6 | `invoice.set_pool_contract()` | Invoice admin | Pool contract | After pool is deployed |
| 7 | `invoice.set_escrow_contract()` | Invoice admin | Escrow contract | After escrow is deployed (prevents `InvoiceError::NotFound`) |
| 8 | `invoice.add_supported_asset(usdc)` | Invoice admin | — | After escrow is wired (otherwise `create` rejects with `UnsupportedAsset`) |
| 9 | `invoice.add_supported_asset(xlm)` (optional) | Invoice admin | — | After escrow is wired (EXPERIMENTAL) |
| 10 | `invoice.set_agent_registry_contract()` (optional) | Invoice admin | Agent registry contract | Only when `AGENT_REGISTRY_CONTRACT` is set (see AGENT_REGISTRY_WIRING) |

Steps 3–4 resolve the escrow↔pool circular constructor dependency without a
separate init transaction: the deploy script persists a random 32-byte salt
(`pool_usdc_salt` / `pool_xlm_salt` in `.deployed-addresses`), computes the
pool's future address from it (`stellar contract id wasm --salt … --source-account …`),
constructs the escrow against that prediction, then deploys the pool *at the
same salt* — so the pool lands exactly on the address the escrow was
constructed with. The derivation is exact because the stellar CLI computes a
constructor-deploy's contract id from (deployer, salt) only; constructor
arguments do not enter the address preimage. A resumed run reloads the
persisted salt and reconstructs the identical prediction; the script verifies
the deployed pool address matches the prediction and aborts otherwise.

The registry must be deployed first because the invoice constructor wires it
and pool flows call `is_verified()` on it, so the deploy script passes its
address as a constructor argument.

### Cross-Network Target Validation (`#1300`)

`deploy.sh` and `deploy.ps1` select the network from `.env` (`STELLAR_NETWORK`,
`STELLAR_NETWORK_PASSPHRASE`, `STELLAR_RPC_URL`; default `testnet`). Before
any address/config file is touched they call `scripts/validate_deploy_target.py`
to check that the configured passphrase and RPC URL match the selected network.
Before the first wiring call or configuration write they call it again with
every referenced contract ID (registry, invoice, escrow/pool pairs, optional
agent registry, and contract assets) and query each one through Soroban RPC.
A syntactically valid contract ID from another network is not readable on the
selected network, so the script aborts without wiring or writing `.env.deployed`
or `deployments.json`.

```bash
# Standalone, read-only check
python3 scripts/validate_deploy_target.py \
  --network testnet \
  --passphrase "Test SDF Network ; September 2015" \
  --contract registry=$REGISTRY_ID \
  --contract invoice=$INVOICE_ID
```

Exit `0` means passphrase, URL, and all contracts are valid on-network; exit
`1` means a mismatch, invalid ID, or unreadable contract; exit `2` means an
unsupported network or invalid CLI arguments.

### Local Soroban Fixture (`#1301`)

Contributors can start a reproducible local stack with one command:

```bash
bash scripts/local_fixture.sh
```

The script starts the local network container (`stellar container start local
--limits unlimited`), configures the `local` network if needed, builds the
workspace, funds the non-secret fixture accounts (`fixture-admin`,
`fixture-issuer`, `fixture-buyer`, `fixture-lp`), deploys the native asset plus
the registry, invoice, escrow, and pool contracts, and wires the references and
supported asset. It then prints `FIXTURE_*` `KEY=VALUE` lines with addresses
and contract IDs only — no secret keys. The local network is left running for
tests. Set `TRUSTTROVE_LOCAL_SKIP_START=1` to reuse an already-running local
network, or override the CLI with `STELLAR_BIN`.

### Storage Budget Report (`#1303`)

Storage growth from profiles, indexes, histories, and LP records is measured
against a fixed workload (6 profiles, 2 LPs, 5 invoices covering repaid,
active, listed, and defaulted states, and 11 escrow actions):

```bash
# Print entry count, serialized XDR bytes, and deltas against the baseline
bash scripts/storage_budget_report.sh

# Fail if the report drifted from the committed baseline artifact
bash scripts/storage_budget_report.sh --check

# Intentionally record a new baseline in scripts/fixtures/storage_budget_baseline.json
bash scripts/storage_budget_report.sh --update-baseline
```

The workload test is `tests/integration/tests/storage_budget.rs`. It reports
total `entry_count`/`serialized_bytes` and contract-data
`contract_data_entries`/`contract_data_bytes`, and preserves the comparable
baseline artifact under `scripts/fixtures/`.

### Deployed Code Hash Preflight (`#1299`)

Before the first reference-setting call, `deploy.sh` / `deploy.ps1` run
`scripts/check_deployed_hashes.py` against every contract ID they are about to
wire. The checker reads each contract's on-chain WASM through Soroban RPC and
compares its SHA-256 with the intended release, failing without making a single
wiring call on any mismatch. The intended release is:

* the `wasm_hashes` map of `$RELEASE_MANIFEST` when that environment variable
  points at a manifest from `verify_release.py --generate-manifest`, or
* the freshly built `target/wasm32v1-none/release/*.wasm` artifacts otherwise.

```bash
# Optional: pin the preflight to an audited release manifest
RELEASE_MANIFEST=release-manifest.json ./scripts/deploy.sh

# Standalone, read-only check
python3 scripts/check_deployed_hashes.py \
  --manifest release-manifest.json \
  --network testnet \
  --contract registry=$REGISTRY_ID \
  --contract invoice=$INVOICE_ID \
  --contract escrow_usdc=$ESCROW_USDC_ID \
  --contract pool_usdc=$POOL_USDC_ID
```

### Post-Deploy Verification

After `deploy.sh` completes, verify all stored references are correctly
wired with the following read-only calls:

```bash
# Verify registry is deployed (constructed) and responsive
stellar contract invoke --id $REGISTRY_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_admin

# Verify invoice contract references
stellar contract invoke --id $INVOICE_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_escrow_contract
stellar contract invoke --id $INVOICE_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_agent_registry_contract
stellar contract invoke --id $INVOICE_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- is_supported_asset $USDC_ISSUER

# Verify pool contract references
stellar contract invoke --id $POOL_USDC_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_invoice_contract
stellar contract invoke --id $POOL_USDC_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_escrow_contract
stellar contract invoke --id $POOL_USDC_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_funding_asset

# Verify escrow contract references
stellar contract invoke --id $ESCROW_USDC_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_pool_contract
stellar contract invoke --id $ESCROW_USDC_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_usdc_asset
stellar contract invoke --id $ESCROW_USDC_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_invoice_contract

# Verify timeout window is set (or defaults to 30 days)
stellar contract invoke --id $ESCROW_USDC_ID \
  --source $DEPLOYER_ACCOUNT --network testnet \
  -- get_timeout_window

# Check .env.deployed was generated correctly
cat .env.deployed
```

The built-in verification script also checks these references:
```bash
bash scripts/verify.sh
```

Or on Windows (PowerShell):
```powershell
powershell ./scripts/verify.ps1
```

This checks each contract responds to a read-only query
(`get_admin`, `get_counts`, `get_stats`, `get_locked`) and that the
invoice contract's post-deploy wiring is in place
(`get_escrow_contract`, `get_agent_registry_contract`,
`is_supported_asset`).

### Release Checklist, Bindings, and ABI Verification

Before announcing a release or rotating testnet/mainnet addresses, run the
read-only tooling checks documented in [docs/TOOLING.md](./docs/TOOLING.md):

1. **Verify TypeScript client bindings match compiled WASM specs (`#1205`):**
   ```bash
   python3 scripts/generate_ts_bindings.py --check
   ```
2. **Run ABI compatibility check against deployed testnet contracts (`#1206`):**
   ```bash
   python3 scripts/check_abi_compat.py --network testnet --mode rpc
   ```
3. **Validate release manifest, WASM SHA-256 hashes, target network, and contract references (`#1212`):**
   ```bash
   python3 scripts/verify_release.py \
     --manifest release-manifest.json \
     --network testnet \
     --env-file .env \
     --env-deployed .env.deployed \
     --deployments-json deployments.json \
     --check-onchain
   ```

### Contract Address Lifecycle & Rotation Policy

(...) (rest of the existing section unchanged)

## Multi-sig Admin

Each protocol contract with an `admin` parameter accepts a Stellar account
address as its admin. A classic Stellar account can require multiple signers
for authorization by configuring its signer weights and thresholds; Soroban
then checks the account's configured threshold when the admin authorizes a
contract call. Configure this before
deploying contracts and pass the multisig account's `G...` address as `admin`
to each contract's `__constructor` (i.e. as the deploy-time constructor
argument). Keep the individual signer secret keys separate.
The bundled deployment scripts currently set admin to the deployer's address;
for a multisig deployment, construct each contract with the multisig address.
Because deploy and initialization are now one atomic transaction (issue
#827), that single transaction must carry BOTH the deployer signature and
the admin authorization satisfying the multisig threshold — assemble it with
`--build-only` and collect the additional signatures (e.g. via Stellar
Laboratory) before submitting.

### Testnet Example: 3-of-5

Create and fund five testnet signer accounts, then use Stellar Laboratory's
Testnet transaction builder to submit `Set Options` operations from the admin
account with these settings:

| Signer | Weight |
|--------|--------|
| Signer 1 | 1 |
| Signer 2 | 1 |
| Signer 3 | 1 |
| Signer 4 | 1 |
| Signer 5 | 1 |

Set the low, medium, and high thresholds to `3`. Each `Set Options` transaction
must be authorized by the account's current threshold. Set the account's master
signer weight to `0` so its own key does not count as one of the five signers.
The initial signer/threshold update must still be authorized using the
account's current settings. After setup,
record the admin account's `G...` address and use it as the admin for each
contract's constructor. When invoking manually or adapting deployment
automation, pass this address as `--admin` instead of the deployer address and
submit each deploy transaction with the configured threshold. Subsequent
admin-only invocations, including contract upgrades, must likewise carry
authorization satisfying the 3-of-5 threshold.

## Agent Registry Wiring

`AGENT_REGISTRY_CONTRACT` in `.env.example` refers to the agent-registry
contract from the separate `underwrite-contract` repo. `deploy.sh` and
`deploy.ps1` wire it automatically **when** `AGENT_REGISTRY_CONTRACT` is
set in `.env`; otherwise the step is skipped with a clear warning.

To wire it manually (or re-wire it after rotating the agent registry):

1. Deploy the agent-registry contract from the `underwrite-contract` repo.
2. Set `AGENT_REGISTRY_CONTRACT` in your `.env` to its address.
3. Call `invoice.set_agent_registry_contract` with that address:

   ```bash
   stellar contract invoke \
     --id "$INVOICE_CONTRACT_ID" \
     --source "$DEPLOYER_ACCOUNT" \
     --network "$STELLAR_NETWORK" \
     -- set_agent_registry_contract \
        --agent_registry_contract "$AGENT_REGISTRY_CONTRACT"
   ```

This step is only required if agent-attested invoice submission is used;
skip it otherwise.

## Mainnet Deployment

Mainnet deployment is not yet supported. Before mainnet:

- [ ] Admin configured as a multi-sig account (see [Multi-sig Admin](#multi-sig-admin))
- [ ] Emergency pause mechanism implemented
- [ ] Security audit completed
- [ ] Issuer release wiring (Issue #56) resolved

When mainnet support is added, the same `deploy.sh` script
will work with `--network public` by updating `.env`.

## Event Schema Fixture (Issue #1211)

Indexers decode events positionally, so topic or data changes must be
reviewed. `scripts/fixtures/event_schemas.json` captures, for every emitter in
each contract's `events.rs`, its typed parameters and the normalized
`publish(topics, data)` call.

```bash
python3 scripts/check_event_schema.py --check   # fail on unreviewed differences
python3 scripts/check_event_schema.py --write   # regenerate after an intended change
python3 scripts/test_check_event_schema.py      # tooling unit tests
```

Release procedure: if `--check` fails, confirm the change is intended, update
`docs/EVENTS.md`, notify indexer owners, run `--write` and commit the fixture
diff in the same pull request. Run `--check` in CI next to
`generate_contract_api.py --check`. The registry tests
`test_event_schema_fixture_*` additionally pin the emitted topics/data on a
successful path, a rejected call and an idempotent repeat.

## Contract Verification

After deployment, verify all contracts are live:

```bash
bash scripts/verify.sh
```

Or on Windows (PowerShell):

```powershell
powershell ./scripts/verify.ps1
```

This checks every initialized contract's on-chain `get_admin` equals the
deployer address (see [Front-run Initialization
Detection](#front-run-initialization-detection-issue-825) below) and that
each contract responds to a read-only query
(`get_admin`, `get_counts`, `get_stats`, `get_locked`), and that the
invoice contract's post-deploy wiring is in place
(`get_escrow_contract`, `get_agent_registry_contract`,
`is_supported_asset`).

## Front-run Initialization Detection (Issue #825)

Issue #825 found that `initialize` only required auth from the `admin` address
passed as an argument, so between the *deploy* transaction and the *initialize*
transaction anyone could initialize a freshly deployed, not-yet-initialized
contract with **their own** admin. Our initialize would then fail with
`AlreadyInitialized` — and the attacker would own the admin slot.

Issue #827 closed that window: configuration now seeds from a protocol
`__constructor` that runs inside the deploy transaction, so deploy and
initialization are atomic and no uninitialized-but-addressable contract
exists. `AlreadyInitialized` is therefore unreachable in a normal run.

`verify_admin` is kept as defense in depth rather than as the primary control:
it is cheap, and it catches the cases the constructor cannot — a resumed
deployment against addresses written by an older script version, or a
`--only <contract>` rerun that reuses a stale `.deployed-addresses` entry.
`deploy.sh` therefore still:

1. Uses `invoke_init` only for the invoice wiring calls (`set_pool_contract`,
   `set_escrow_contract`, `add_supported_asset`,
   `set_agent_registry_contract`); its failure handler still distinguishes an
   `AlreadyInitialized`-style error from a transient one.
2. After every deploy, runs `verify_admin`, which reads `get_admin` back from
   the contract and **aborts the deployment** unless it equals the deployer
   address resolved from `DEPLOYER_ACCOUNT`. `scripts/verify.sh` performs
   the same comparison for the registry, invoice, both pools, and both
   escrows (`verify_admin_match`), so a resumed or previously-deployed
   setup can be re-audited at any time.

If you see `POSSIBLE FRONT-RUN INITIALIZATION`:

1. Do **not** use those addresses — the admin (and every later admin-gated
   operation: wiring, upgrades, pausing) belongs to whoever constructed the
   contract first.
2. Redeploy the affected contracts from a clean state:
   `./scripts/deploy.sh --fresh` (or `--only <contract>` per contract).
   `--fresh` wipes `.deployed-addresses`, so the contracts are constructed
   again against new instances; the post-deploy `get_admin` assertion
   runs again automatically.
3. Re-run `bash scripts/verify.sh` and confirm every
   `[PASS] <contract> admin is the deployer` line before wiring anything
   downstream.

You can also verify on [Stellar Expert Testnet](https://stellar.expert/explorer/testnet).

## Contract Address Lifecycle & Rotation Policy

Testnet contract addresses are ephemeral and may be rotated at any time during development. When rotated, old addresses will drift silently and are no longer maintained.

Every push, pull request, and nightly schedule runs the CI `readme-addresses`
job, which executes `scripts/maintainer/check-readme-addresses.sh` to
structurally validate the deployed-addresses table in `README.md`: marker
integrity, the expected `Contract | Address` header, the four contract rows
(`registry_contract`, `invoice_contract`, `escrow_contract`, `pool_contract`)
each present exactly once, and Stellar contract-ID format for every address.
Note this check is **structural only**: it does NOT verify that the recorded
addresses are live or correct on-chain, because no committed source of truth
exists to compare against (`.deployed-addresses` and `deployments.json` are
gitignored).

### Rotation Conditions

Deployed addresses are saved in `.deployed-addresses`:

```
registry=<CONTRACT_ID>
invoice=<CONTRACT_ID>
escrow_usdc=<CONTRACT_ID>
pool_usdc=<CONTRACT_ID>
escrow_xlm=<CONTRACT_ID> (EXPERIMENTAL)
pool_xlm=<CONTRACT_ID> (EXPERIMENTAL)
```

- **Default mode** (resume): Reuses addresses found in `.deployed-addresses` and skips already-deployed contracts.
- **Fresh mode** (`--fresh`): Removes `.deployed-addresses` and starts clean, forcing a complete rotation of all contract addresses on-chain.

### Integrator Expectations

The automated update of `README.md` with live testnet addresses only occurs when the full `deploy.sh` pipeline is run to completion by an operator with valid deployer credentials and an active Stellar CLI session. It relies on the local, gitignored `deployments.json` and does not run automatically on every address change or in CI.

> [!NOTE]
> **Single-Contract Hotfix Redeploys:** Use `bash scripts/deploy.sh --only <contract>` (e.g. `--only invoice`) to redeploy a single contract without re-running the full pipeline. The script will automatically update `deployments.json` and `README.md` with the new address. See the [Single-Contract Hotfix](#single-contract-hotfix-redeploys) section under **Flags** above for full details.

Integrators and contributors should:
1. Treat testnet addresses as volatile.
2. Regularly pull the latest changes from the `main` branch to synchronize with the current testnet environment.
3. Check `README.md` for the current canonical testnet addresses rather than hardcoding them in local environments.

## Pre-upgrade storage migration check

Before calling `upgrade` on a live registry, invoice, escrow or pool, run the
storage migration fixture (#1207). It deploys the **baseline** Wasm, writes
representative state through it, upgrades every contract to the **candidate**
Wasm, and checks that registry profiles, invoices and their indexes, escrow
locks and history, and pool LP positions all decode to the same values and stay
writable.

```bash
# Baseline = the commit or tag that is deployed on-chain right now.
bash scripts/migration_fixture.sh --base-ref <deployed-commit-or-tag>
```

The script needs the `wasm32v1-none` Rust target. It builds the baseline in a
temporary git worktree, builds the candidate from the current checkout, and
runs `tests/migration` with `TRUSTTROVE_REQUIRE_MIGRATION=1` so missing inputs
fail instead of skipping. CI runs the same script on every pull request against
the pull request's base commit.

What it covers, and what it does not:

* It covers persistent and instance entries written through the baseline's
  public entry points, plus authorization (a non-admin upgrade is rejected),
  invalid input (an unknown Wasm hash is rejected) and idempotency (upgrading
  twice with the same Wasm changes nothing).
* It writes through entry points whose signatures are unchanged between
  baseline and candidate. If a change alters one of them, update
  `tests/migration/tests/storage_migration.rs` in the same pull request.
* It does not replace reading the diff for new `DataKey` variants: variants
  must be appended at the end of the enum, never inserted, or deployed keys are
  orphaned.

Record the baseline reference you tested against in the upgrade ticket.

## Rollback

Each contract has an admin-only `upgrade(new_wasm_hash)` entry point, so a code
rollback keeps the same contract addresses and all stored state. Rehearse the
rollback **before** upgrading a live network (#1302): deploy the baseline Wasm,
upgrade to the candidate Wasm, exercise a representative operation, then roll
the code back to the baseline Wasm and verify state is still readable.

```bash
# Builds the deployed baseline and the candidate, then runs the rollback tests.
bash scripts/rollback_rehearsal.sh --base-ref <deployed-commit-or-tag>
```

The rehearsal is deterministic and runs the same fixture as
`scripts/migration_fixture.sh`, filtered to the `rollback_rehearsal` tests. It
covers:

* the successful path: baseline Wasm -> candidate Wasm -> representative
  writes (registry profile, invoice, pool deposit) -> baseline Wasm, with every
  state read identical before and after the rollback;
* authorization and invalid-input failures: a non-admin signer or an unknown
  Wasm hash is rejected for every contract, and rejected calls mutate neither
  storage nor pool balances.

CI runs these tests in the `migration-fixture` job on every pull request.
To perform the rollback on a live network, upload the old Wasm artifact if it is
no longer available and call each contract's admin `upgrade(old_wasm_hash)`
(for example with the Stellar CLI). Record both the candidate and the rollback
Wasm hashes in the upgrade ticket.

If a full redeploy is required instead, use fresh addresses:

```bash
bash scripts/deploy.sh --fresh
```

This ignores all saved addresses and deploys fresh contracts.
The old contract addresses will still exist on-chain but are
no longer referenced by the application.

To manually invalidate old deployments:
1. Revoke all verified issuers/buyers from the old registry
2. Pause LP deposits on old pool contracts (when pause is implemented)
3. Deploy new contracts with `--fresh`
4. Update `trustrove-app/.env.local` with new addresses
5. Notify LPs to withdraw from old pools and deposit into new ones

## Troubleshooting

| Problem | Solution |
|---------|----------|
| `stellar CLI not found` | Install Stellar CLI or add to PATH |
| `DEPLOYER_ACCOUNT not set` | Copy `.env.example` to `.env` and fill in values |
| Deploy hangs waiting for contract | Check network connection; testnet may be slow |
| `400` from Friendbot | Account likely already funded — this is normal |
| Contract not found on verify | Wait longer after deploy; re-run `verify.sh` |

## Storage TTL and Index Maintenance

All invoice storage follows the workspace TTL policy
(`trusttrove-ttl`: `THRESHOLD = 500_000`, `EXTEND_TO = 2_000_000` ledgers,
roughly 115 days). Since issue #832 the paginated views
`get_by_issuer`, `get_by_buyer` and `get_by_status` re-bump every persistent
entry they read — the `*IndexCount` keys, the `IssuerIndexEntry` /
`BuyerIndexEntry` / `StatusIndexEntry` rows and the hydrated `Invoice`
records — so any index that is still actively queried keeps itself alive,
including invoices in terminal statuses (`Repaid`, `Cancelled`, `Defaulted`,
`Expired`) that never receive another state transition.

Entries that are *never* read still expire at their write-time TTL and get
archived; a subsequent read then fails (the transaction aborts on the real
network). Two keeper options prevent or recover from that:

1. **Poll-based keep-alive (recommended, no privileged access):** a keeper
   periodically calls `get_by_issuer` / `get_by_buyer` / `get_by_status` for
   the indexes it cares about, paging within `MAX_PAGE_SIZE`. Every read
   re-bumps the touched entries.
2. **Restore after archival:** fetch the archived entries' footprints from
   history and restore them before the next read:

   ```bash
   stellar contract restore \
     --contract <CONTRACT_ID> \
     --restore-footprint <FOOTPRINT_LEDGER_KEY_FILE> \
     --source <KEEPER_ACCOUNT> --network <NETWORK>
   ```

   `stellar ledger-entry read <ledger-key-key>` (or an RPC
   `getLedgerEntries` call) can be used to confirm an entry is missing
   before restoring.
