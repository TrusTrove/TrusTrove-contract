# Changelog

All notable changes to this project will be documented in this file.


The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- `invoice`: an optional cap on nonterminal invoices per issuer, set with
  `set_issuer_invoice_cap` (`0`, the default, means unlimited) and checked by
  `create`, `create_with_memo` and `batch_create` (`IssuerInvoiceCapReached`,
  #39). `Repaid`, `Defaulted`, `Expired` and `Cancelled` release capacity.
  Invoices created before this change are not counted. New views
  `get_issuer_invoice_cap` and `get_issuer_active_invoice_count` (#1276)
- `invoice`: the same optional cap per buyer, across all issuers
  (`set_buyer_invoice_cap`, `BuyerInvoiceCapReached`, #40). Only new invoices
  are rejected; existing ones can still be funded and repaid. New views
  `get_buyer_invoice_cap` and `get_buyer_active_invoice_count` (#1277)
- `invoice`: listing now also publishes `invoice_listing_terms`, a versioned
  snapshot (`InvoiceListingTerms`, version `1`) of the invoice ID, face value,
  asset, buyer, issuer, due date, discount and listing time. `invoice_listed`
  is unchanged (#1278)
- `pool`: `deposit_for(payer, lp, usdc_amount) -> u128` lets one address fund a
  deposit for another. Only `payer` authorizes; `payer`'s tokens are taken and
  the shares, principal and deposit count are credited to `lp`. Emits the new
  `lp_deposited_for` event naming both, alongside `lp_deposited`. No storage
  change (#1281)
- `registry`: `withdraw_registration(address, index)` lets an owner remove
  their own `Pending` registration and register again. `index` is the
  address's position in `list_profiles`; the role's last address moves into
  the freed slot. Emits `registration_withdrawn` (#1263)
- `registry`: `renew_verification(address, valid_until)` and
  `get_verification_valid_until`. `is_verified` returns `false` once the
  optional expiry is reached while the recorded status stays `Verified`.
  Existing profiles have no expiry. Emits `verification_renewed` (#1260)
- `registry`: `issue_verifier_permit`, `revoke_verifier_permit` and
  `get_verifier_permit` for time-bounded verification authority. A permit
  cannot revoke profiles, undo a revocation or use admin functions (#1259)
- `invoice`: `get_amount_due(invoice_id) -> u128`, the amount the buyer owes
  now for every status: `0` for invoices that were never funded (`Created`,
  `Listed`, `Expired`, `Cancelled`) and once `Repaid`; `remaining_balance`
  while `Funded`, `Active` or `Confirmed`, including after partial
  repayments; and the unpaid `remaining_balance` after `Defaulted`. Unlike
  `get_remaining_balance`, it does not report the face value before funding.
  Read-only, no authorization, no storage change (#1134)

### Changed

- `registry`: **event schema change** — `profile_updated` data is now
  `Vec<String>`, the names of the changed metadata keys, instead of `()`.
  Updates that change nothing no longer emit it (#1258)
- `escrow`: `default_resolved` audit event data payload updated to `(u128, u64)`
  representing `(amount, lock_age)` to record elapsed lock seconds alongside
  the invoice ID, pool, caller, and resolved amount. Failed default attempts
  produce no event (#1193)
- `pool`: `get_share_price` now documents its rounding. The 1e18 fixed-point
  price is `TotalDeposits * SHARE_PRICE_SCALE / TotalShares` truncated toward
  zero, so it is deterministic and never overstates a share. Tests pin the
  value for an empty pool (`0`), after the first deposit (exactly 1.0), after
  yield (`1_006_666_666_666_666_666` for 30.2e9 over 30e9) and after a default
  (`673_333_333_333_333_333`), the truncation against round-to-nearest, that
  the view needs no authorization, and the `Overflow` boundary (#1166)
- `invoice`: `list_for_financing` and `batch_list_for_financing` now require
  `discount_bps` in `1..=5000`. A zero discount is rejected with
  `InvoiceError::InvalidDiscount` (the batch path reports it as a failed
  entry), and values above 5000 keep failing with `DiscountTooHigh`. Adds a
  proptest over the rejected range (`0` and `5001..=u32::MAX`) that checks the
  exact error and that the invoice and `get_counts()` are unchanged, plus
  pinned boundary cases for 1, 5000 and 5001 (#849)

### Fixed

- Pool eligibility now reports minimum principal and invoice exposure
  violations. Funding capacity respects both limits (#1441).
- Funding rejects listings at their deadline and attestations after their
  last valid second, even before a listing is explicitly expired (#1442).
- Both batch registration paths check initialization and use the shared
  registry batch limit (#1443).

- `invoice`: cap repayment yield at the full discount at maturity, including
  late settlement through `repay` or `repay_partial`, without multiplying by
  elapsed time after maturity (#948)

### Added

- `escrow`: `get_last_release_recipient(invoice_id)` view returning the address
  that received the most recent successful release or default for an invoice,
  recorded only after the token transfer succeeds. Failed transfers never
  update it, and the recipient lives in a new appended storage key so existing
  records still decode (#1296)
- `escrow`: admin-settable minimum lock amount via `set_min_lock_amount` and
  `get_min_lock_amount`, with a `min_lock_amount_set` event. The default `0`
  preserves the previous any-non-zero-amount behaviour, future locks below the
  minimum fail with `AmountBelowMinimum`, and existing locks remain releasable
  (#1297)
- `escrow`: `get_custody_coverage(invoice_id)` preflight view returning
  `CustodyCoverage { tracked_amount, token_balance, can_release }` without
  transferring funds or changing storage (#1298)
- `tooling`: `scripts/check_deployed_hashes.py`, run by both deploy scripts
  before the first reference-setting call. It compares each deployed
  contract's on-chain code hash with the intended release manifest (or the
  locally built WASM) and aborts wiring on any mismatch (#1299)
- `escrow`: `get_history_count(invoice_id)` view, returning the number of
  history events recorded for an invoice (`u32`) or `0` when absent. Preserves
  access after active lock removal and enables planning paginated reads
  without loading full history vectors into memory (#1195)
- `escrow`: admin-only `recover_token(token, to, amount)` for tokens sent to
  the escrow by mistake. The configured funding asset is rejected with the new
  `EscrowError::InvalidToken` (code 13), so active lock collateral is never
  touched; zero or oversized amounts, the escrow as recipient, a non-admin
  signer and the emergency pause are also rejected. Each recovery emits a
  `token_recovered` audit event with the admin, token, recipient and amount
  (#1201)
- `tooling`: storage migration fixture (`tests/migration`,
  `scripts/migration_fixture.sh`, CI job `storage migration fixture`). It
  deploys the baseline Wasm, writes registry, invoice, escrow and pool state,
  upgrades every contract to the candidate Wasm, and verifies the reads still
  decode and stay writable, plus non-admin and unknown-hash rejection and
  upgrade idempotency. Procedure documented in `DEPLOYMENT.md` (#1207)
- `escrow`: `get_release_authorization(caller)` view, returning a
  `ReleaseAuthorization` that reports which escrow write entry points
  (`lock`, `release_to_issuer`, `release_to_pool`, `handle_default`,
  `release_after_timeout`) the address may call under the current
  configuration, including the pinned invoice reference and the pause state.
  Read-only, needs no auth, and never replaces the write paths' own
  `require_auth` checks (#1198)
- `invoice`: `get_issuer_invoice_ids(address, page, page_size)` view returning
  a bounded page of one issuer's invoice IDs in creation order without loading
  any `Invoice` record. `page_size` must be in `1..=MAX_PAGE_SIZE` (50),
  otherwise it panics with `InvalidPageSize`. Out-of-range pages return empty.
  `get_by_issuer` and the storage layout are unchanged (#1150)
- `pool`: `share_price_updated` event emitted on successful yield-bearing
  repayments with the invoice ID and the old/new 18-decimal fixed-point share
  prices, plus the `get_share_price()` view using the same encoding. Failed and
  zero-yield repayments emit nothing (#1171)
- `pool`: `get_lifetime_deposited_volume()` view backed by a cumulative counter
  incremented by every successful `deposit`. Withdrawals never reduce it, and
  older instances read `0` until their first deposit (#1172)
- `invoice`: `get_invoice_ids_by_status(status, cursor, page_size)` view and
  `InvoiceIdPage { ids, next }` type for indexers. It returns up to
  `page_size` (`1..=MAX_PAGE_SIZE`, else `InvalidPageSize`) invoice IDs for
  one status without decoding invoices, plus a `next` cursor that is `None`
  when the walk is complete. It walks the status index backwards, so
  invoices that stay in the status are never skipped while others change
  status, though one may be returned twice. `get_by_status` and the storage
  layout are unchanged (#1152)
- `pool`: `get_lifetime_withdrawn_volume()` view backed by a cumulative counter
  incremented only by successful LP `withdraw` amounts. Failed calls and
  internal funding transfers leave it unchanged (#1173)
- `invoice`: `exists(invoice_id) -> bool` view, so callers can check an ID
  without trapping `NotFound` from `get`. It is a pure presence check on the
  invoice record: checking a missing ID creates no storage, and checking an
  existing one does not extend its TTL. Invoices in every status, including
  cancelled and repaid ones, exist (#1153)
- `pool`: `get_lifetime_repaid_volume()` view backed by a cumulative counter of
  the full amount received by successful `receive_repayment` /
  `receive_repayment_with_refund` calls, including early repayments. Replayed
  settlements are rejected with `InvoiceNotFound` before they can double count
  (#1174)
- `pool`: `get_pool_config()` view, returning a `PoolConfig` snapshot of the
  pool's references (admin, funding asset, invoice, escrow and registry
  contracts, treasury) and funding policy (utilization cap, protocol fee,
  minimum discount, minimum initial deposit, batch size cap) in one read-only
  call. Unset policy keys report the same defaults the write paths use, and
  storage is unchanged (#1188)
- `pool`: admin-settable per-invoice exposure limit for newly funded invoices.
  `set_max_invoice_exposure(max_bps)` (stored admin only, max `10_000` bps,
  emits `max_invoice_exposure_updated(old, new)`) and
  `get_max_invoice_exposure_bps()`, stored as `DataKey::MaxInvoiceExposureBps`.
  `fund_invoice` and `batch_fund_invoice` reject an invoice whose
  `funded_amount` exceeds `total_deposits * max_bps / 10_000` with the new
  `PoolError::InvoiceExposureLimitExceeded` (#31); an invoice exactly at the
  limit is accepted. The default `0` means unrestricted, and already-funded
  invoices remain valid (#1180)
- `pool`: admin-settable maximum time to maturity for newly funded invoices.
  `set_max_time_to_maturity(max_seconds)` (stored admin only, emits
  `max_maturity_updated(old, new)`) and `get_max_time_to_maturity()`, stored
  as `DataKey::MaxTimeToMaturity`. `fund_invoice` and `batch_fund_invoice`
  reject an invoice whose `due_date - now` exceeds the maximum with the new
  `PoolError::MaturityTooLong` (#30); an invoice exactly at the maximum is
  accepted. The default `0` means unrestricted and skips the extra
  `get_due_date` read, and already-funded invoices are never re-checked (#1184)
- `pool`: `lp_position_checkpoint` event emitted after a successful `deposit`
  or `withdraw`, carrying the LP's resulting shares and USDC value so indexers
  can track positions without replaying every transfer (#1292)
- `pool`: `get_asset_balance_reconciliation()` view returning the recorded
  available liquidity (`TotalDeposits - TotalFunded`), the live funding-asset
  balance, and their signed difference, so callers can detect unsolicited
  transfers or accounting drift without moving funds (#1288)
- `pool`: permissionless `reconcile_donation()` that measures unsolicited
  funding-asset tokens held by the pool and credits them to `TotalDeposits`
  without minting shares, accruing the donation to existing LPs through the
  share price. Rejects a zero surplus with `NoDonationToReconcile` (#1291)
- `pool`: optional maximum realised-loss threshold for new funding. The
  admin-only `set_max_loss_threshold(Option<u32>)` (max `10_000` bps, emits
  `max_loss_threshold_updated(old, new)`) and `get_max_loss_threshold()`,
  stored as `DataKey::MaxLossThresholdBps`; `fund_invoice` and
  `batch_fund_invoice` reject funding above it with the new
  `PoolError::MaxLossExceeded` (#32). `None` means disabled, and settlement
  paths remain available (#1289)
- `registry`: `get_profile_count(role)` view, returning how many profiles are
  registered for `Role::Issuer` / `Role::Buyer` in O(1) from a single stored
  counter (#841)
- `registry`: `list_profiles(role, start, limit)` view, returning a page of
  registered addresses for a role in registration order, so indexers and admin
  dashboards no longer have to replay `issuer_registered` / `buyer_registered`
  events from genesis. `limit` is capped at 50 (mirroring the batch cap) and a
  larger page panics with the new `RegistryError::PageSizeExceeded` (#8) (#841)
- `registry`: per-role enumeration index, written by every registration path
  (`register_issuer`, `register_buyer`, `batch_register_issuers`,
  `batch_register_buyers`) as `DataKey::ProfileIndex(Role, u32)` plus
  `DataKey::ProfileCount(Role)`, TTL-extended like a profile entry. Skipped
  (already-registered) batch entries are never indexed twice (#841)
- `pool`: SEP-41 `approve`, `allowance` and `transfer_from`, so third
  parties can move a share holder's allowance under the spender's own
  auth (#756)
- `pool`: SEP-41 metadata `decimals`, `name` and `symbol`, all three supplied
  to the constructor (`__constructor` since #827, formerly `initialize`) and
  stored per instance, so a pool funding an asset with
  other than 7 decimals reports the precision its shares actually have
  (#757)
- `pool`: `allowance_approved` event emitted on every successful
  `approve` (#756)
- `pool`: `get_funded_amount(invoice_id)` read-only view returning
  `Option<u128>` for the pool's active funding of an invoice: `Some(amount)`
  while funded, `None` before funding and after repayment/default (#839)
- `pool`: `protocol_fee_updated` event assertion coverage for
  `set_protocol_fee` (#767)
- Deployment scripts now pass the full `pool` constructor argument list
  (`__constructor` since #827, formerly `initialize`: `funding_asset`,
  `registry_contract`, `treasury`, `min_initial_deposit`,
  `share_name`, `share_symbol`, `share_decimals`)
- `invoice`: `get_buyer_invoice_ids(address, page, page_size)` view returning
  a bounded page of one buyer's invoice IDs in creation order without loading
  any `Invoice` record. `page_size` must be in `1..=MAX_PAGE_SIZE` (50),
  otherwise it panics with `InvalidPageSize`. Out-of-range pages return empty.
  `get_by_buyer` and the storage layout are unchanged (#1151)

### Changed

- `registry`, `invoice`, `escrow`, `pool` and `pool_factory`: the `initialize`
  entry point is replaced by a protocol `__constructor`, so deployment and
  initialization are now a single atomic transaction (issue #827). There is
  no longer a window in which a deployed contract exists but is uninitialized,
  the `AlreadyInitialized` error codes are unreachable (kept as reserved
  discriminants), and `scripts/deploy.sh` / `scripts/deploy.ps1` deploy each
  contract with its constructor arguments — pre-computing the pool's
  salt-derived address so escrow can be constructed against it in one step.
  In-place `upgrade` calls never re-run the constructor; storage migrations
  need an explicit entry point (see `docs/STORAGE.md`, Upgrade Path).
- `pool`'s constructor (`__constructor` since #827, formerly `initialize`)
  accepts three new arguments: `share_name`, `share_symbol`
  and `share_decimals`
- `invoice`: **breaking, attestation wire format (v2).** `AttestationPayload`
  gains `contract_address`, `network_id` and `valid_until`, and
  `ATTESTATION_DOMAIN_SEPARATOR` is bumped from `…v1_` to `…v2_`. Agents in
  the `underwrite-contract` repo must emit the new layout in lockstep;
  v1-signed payloads no longer decode (#822, #823). See
  `docs/AGENT_REGISTRY_INTERFACE.md` for the normative spec
- `invoice`: `create` now rejects any `face_value < MIN_FACE_VALUE`
  (100 000 stroops = 0.01 USDC) with `InvalidFaceValue`, instead of only
  rejecting zero (#824)
- `scripts/deploy.sh` / `scripts/verify.sh`: after every `initialize` the
  deployer's own address is read back from the chain via `get_admin` and a
  mismatch aborts the deployment; `verify.sh` now compares `get_admin`
  against the deployer for registry, invoice, both pools and both escrows
  instead of just printing it (#825)

### Security

- `invoice`: attestation signatures are now bound to the verifying contract
  instance and network id, closing cross-deployment/cross-network replay of
  attestations (`PayloadBindingMismatch`, new error #29) (#822)
- `invoice`: attestations expire. `valid_until` (seconds, ledger timestamp)
  is enforced at `submit_attestation` and again at
  `list_for_financing`/`batch_list_for_financing` with the new
  `AttestationExpired` error (#30) (#823)
- `invoice`: dust face values that can never be funded (pool's
  `funded_amount` rounds them to zero) can no longer be created to bloat
  the issuer/buyer/status indexes (#824)
- `scripts`: front-run initialization of freshly deployed contracts is
  detected post-`initialize` by asserting on-chain `get_admin` equals the
  deployer, with an explicit redeploy procedure on mismatch (#825)

### Testing

- `invoice`: cover attestation persistence and missing entries, all nine
  lifecycle status counts against their indexes, and the issuer view's
  stored address and typed missing-invoice error (#945, #946, #947)
- `invoice`: verify repayment balances before, at, and after maturity through
  the real pool and escrow, including installments and large-value overflow
  regression coverage (#948)

- `pool`: cover the refund-transfer failure path of
  `receive_repayment_with_refund` with a token stub that fails *after*
  applying its balance moves, proving the settlement accounting
  (`TotalDeposits`, `TotalFunded`, `ActiveInvoiceCount`, the `FundedInvoice`
  entry) and the buyer's balance are rolled back together with the failed
  transfer, so a failed refund cannot leave a partially settled invoice (#968)

- `pool`: cover the `get_lp_position` share-price overflow at the public view
  boundary with a seeded overflowing state (total shares, total deposits and
  LP shares), asserting the typed `PoolError::Overflow` (#13) and that the
  failed read leaves the pool state untouched (#972)

- `pool.deposit` gained regression coverage pinning the behaviour the
  internal `mint` helper refactor relies on: the `lp_deposited` event
  payload is unchanged and `TotalShares` stays in step with LP balances
  (#758)

## [0.1.0] - 2025-01-01

### Added

- Registry contract for verified issuer/buyer management
- Invoice contract with full lifecycle state machine
- Escrow contract for USDC custody during funding
- Pool contract with share-based LP accounting
- Deployment scripts (`setup-testnet.sh`, `deploy.sh`, `verify.sh`)
- CI workflow with formatting, clippy, build, and test checks
- Security policy (SECURITY.md)
- Code of Conduct (CODE_OF_CONDUCT.md)
- Contributing guidelines (CONTRIBUTING.md)

### Changed

- `pool.fund_invoice` is now permissionless (previously
  required admin auth)

### Known Issues

- Issuer release not wired into `fund_invoice` (Issue #56)
- No emergency pause mechanism
- Admin key is a single signer (multi-sig planned)

## Security Researchers

We thank the following researchers for responsibly disclosing
vulnerabilities:

_(No disclosures yet)_
