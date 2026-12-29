# Storage Schema

> **Updated:** 2025-07-25
> **Applies to:** All four Soroban smart contracts

This document describes the on-chain storage layout for every contract in the
TrusTrove protocol. Integrators, indexer operators, and contributors should
refer to this when designing off-chain read paths or auditing storage usage.

---

## Table of Contents

- [Storage Overview](#storage-overview)
- [TTL Management](#ttl-management)
- [Contract: registry\_contract](#contract-registry_contract)
- [Contract: invoice\_contract](#contract-invoice_contract)
- [Contract: escrow\_contract](#contract-escrow_contract)
- [Contract: pool\_contract](#contract-pool_contract)

---

## Storage Overview

Soroban storage is key-value, typed, and partitioned into two
`Env::storage()` namespaces:

| Namespace | Use | TTL | Used For |
|-----------|-----|-----|----------|
| `instance()` | Singleton keys | Extended on every state-changing call | Admin addresses, contract references, configuration values |
| `persistent()` | Keyed entries | Extended per-entry on write | Profiles, invoices, escrow records, LP positions |

All amount fields (`u128`) are denominated in **USDC stroops**
(1 USDC = 10,000,000 stroops, 7 decimals).

All timestamps (`u64`) are **Unix time** (seconds since epoch).

---

## TTL Management

All contracts follow a consistent TTL extension pattern:

| Storage Type | `live_until_ledger` | `seq` (TTL entries) |
|-------------|---------------------|---------------------|
| Instance (every state-changing call) | 100 | 2,000,000 |
| Persistent (after every `set()`) | 100 | 2,000,000 |

> **Important:** Every call to `persistent().set()` in the codebase is
> immediately followed by `persistent().extend_ttl()`. The `extend_instance_ttl()`
> helper is called at the end of every public state-changing function.

---

## Contract: registry_contract

### Instance Storage

| DataKey | Type | Description | Set During |
|---------|------|-------------|------------|
| `Admin` | `Address` | Contract admin address | set in constructor |
| `Verifier` | `Address` | Optional verifier role | `set_verifier()` |
| `Guardian` | `Address` | Optional emergency guardian (#1125) | `set_guardian()` |
| `AdminFrozen` | `bool` | `true` while the guardian has frozen admin-only writes | `freeze_admin()` / `unfreeze_admin()` |
| `PendingAdmin` | `PendingAdminTransfer { new_admin: Address, activates_at: u64 }` | Pending delayed admin transfer (#1124); removed on accept, cancel or any immediate transfer | `propose_admin()` |
| `MetadataKeyPolicy` | `MetadataKeyPolicy` | Active metadata key policy (#1120); absent = `Unrestricted` | `set_metadata_key_policy()` |

### Persistent Storage

#### Profile Entry

| DataKey | Type | Description |
|---------|------|-------------|
| `Profile(Address)` | `Profile` | Profile record keyed by Stellar address |

#### Profile Update Sequence Number (#1128)

| DataKey | Type | Description |
|---------|------|-------------|
| `ProfileVersion(Address)` | `u64` | Per-profile update counter, read with `get_profile_version(address)` |

- Stored beside `Profile(Address)`, not inside it, so existing `Profile`
  entries decode unchanged after the upgrade.
- Set to `1` on registration and incremented only when a write changes the
  stored profile. Profiles registered before #1128 have no entry and report
  `0` until their first change.

#### Profile Schema Version Marker (#1121)

| DataKey | Type | Description |
|---------|------|-------------|
| `ProfileSchemaVersion(Address)` | `u32` | Profile record layout version, read with `get_profile_schema_version(address)` |

- Stored beside `Profile(Address)`, not inside it, so existing `Profile`
  entries decode unchanged after the upgrade.
- Set to `1` (`PROFILE_SCHEMA_VERSION_V1`) on every registration path and
  removed by `withdraw_registration`. Profiles registered before #1121 have
  no entry and read back as `1`.
- Reading an unregistered address panics with `NotFound`; a read does not
  write a marker for legacy records.

#### Verification Expiry and Verifier Permits (#1260, #1259)

| DataKey | Type | Description |
|---------|------|-------------|
| `VerificationValidUntil(Address)` | `u64` | Ledger timestamp from which `is_verified` returns `false`; absent means no expiry |
| `VerifierPermit(Address)` | `u64` | Ledger timestamp from which the holder's temporary verify permit is unusable; absent means no permit |

- Both are separate persistent keys, so existing `Profile` entries decode
  unchanged and existing verifications do not expire.
- Both bounds are exclusive: the verification or permit is valid while the
  ledger timestamp is below the stored value.

#### Profile Enumeration Index

| DataKey | Type | Description |
|---------|------|-------------|
| `ProfileIndex(Role, u32)` | `Address` | The `index`-th registered address for `Role::Issuer` / `Role::Buyer`, in registration order until a withdrawal reorders it |
| `ProfileCount(Role)` | `u32` | Number of populated `ProfileIndex` slots for that role |

Both keys are written by **every** registration path (`register_issuer`,
`register_buyer`, `batch_register_issuers`, `batch_register_buyers`) and are
TTL-extended with the same threshold/target as a profile entry
(`persistent().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO)`), on write and on read.
Entries skipped as already-registered are never indexed twice, so
`ProfileCount(role)` always equals the number of addresses reachable through
`list_profiles(role, …)`.

#### Profile Structure

```
Profile {
    address:      Address,          // Stellar address (also the key)
    packed_flags: u32,              // Packed bit-field: see "Profile Flags" below
    registered_at: u64,             // Unix timestamp of registration
    metadata:     Map<String, String>, // Arbitrary key-value metadata
}
```

#### Batch issuer registration

`batch_register_issuers` accepts a `Vec<(Address, Map<String, String>)>` of
issuer addresses and metadata maps. The stored admin must authorize the call.
Each batch may contain at most 50 entries; an empty batch is valid. All
metadata maps are validated before registration: each may contain at most 20
entries, with nonempty keys and values, keys no longer than 64 characters, and
values no longer than 512 characters. Each validated metadata map is stored on
its newly created issuer profile.

Addresses already registered are skipped. If an address is repeated within a
batch, its first occurrence registers it and subsequent occurrences are
skipped. The returned `Vec<Address>` contains skipped addresses in the same
order they were encountered in the input. For example, given an existing
address followed by a new address twice, the result is `[existing, new]`:

```rust,ignore
let entries = vec![
  &env,
  (existing.clone(), map![&env]),
  (new_issuer.clone(), map![&env]),
  (new_issuer.clone(), map![&env]),
];
let skipped: Vec<Address> = client.batch_register_issuers(&entries);
assert_eq!(skipped, vec![&env, existing, new_issuer]);
```

The exact skipped-vector behavior, including an address already stored and a
duplicate within the batch, is covered by
`test_batch_register_issuers_duplicate_accounting_and_event_counts`.

#### Batch metadata key lookup (#1127)

`batch_get_metadata_key(addresses, metadata_key)` is a bounded read-only view
that returns one `(Address, Option<String>)` pair per input address, in
input order, so a consumer needing one field (e.g. `name`) across many
profiles does not fetch every full `Profile`. Semantics:

- `Some(value)` — the profile exists and stores `metadata_key`.
- `None` — explicit missing value, either because no profile is registered
  for the address or because the profile does not store the key. Duplicate
  addresses are looked up independently, so the result always has exactly
  `addresses.len()` entries and repeating a call is idempotent.
- At most 50 addresses per call (the same cap as batch registration and
  `list_profiles`); more panics with `BatchSizeExceeded`. An empty vector
  returns an empty result. An empty key or a key longer than 64 characters
  panics with `InvalidMetadata`.
- No authorization is required, no event is emitted, and no new storage keys
  are introduced: the view reads the existing `Profile(Address)` entries
  (extending their TTL when present), so existing stored profiles keep
  decoding unchanged.

#### Single metadata field lookup (#1256)

`get_metadata(address, key) -> Option<String>` exposes one metadata entry for
a single profile without decoding the full map off-chain:

- Returns `Some(value)` if the profile exists and stores `key`, or `None` if
  the profile exists without `key`.
- Panics with `RegistryError::NotFound` (`#3`) if no profile exists for
  `address`, `RegistryError::InvalidMetadata` (`#6`) if `key` is empty or
  longer than 64 characters, and `RegistryError::NotInitialized` (`#4`) if
  uninitialized.
- Extends both `Profile(address)` TTL and instance TTL on a successful profile
  lookup; rejected calls leave storage and TTLs untouched.

#### Batch verification status view (#1122)

`get_verification_status_batch(addresses) -> Vec<VerificationStatus>` is a
bounded read-only view that returns one status per input address in input
order, so a dashboard can inspect up to 50 counterparties in one call. Each
value uses the same semantics as `get_verification_status`: `Unregistered` for
an address with no stored profile, `Pending` for a registered but unverified
profile, `Verified` for a verified profile (including an expired one, because
this is the audit view), and `Revoked` for a revoked profile.

- Missing profiles are reported as `Unregistered` without failing the batch;
  duplicate addresses produce duplicate results.
- At most 50 addresses per call (the same cap as the other batch views); more
  panics with `BatchSizeExceeded`. An empty vector returns an empty result.
- No authorization is required, no event is emitted, and no storage key or
  `Profile` encoding changes: the view reads existing `Profile(Address)`
  entries, extending their TTL when present. Missing addresses create no
  storage, and the call does not change profile versions or verification
  timestamps.

#### Batch revocation (#1254) and batch verification (#1257)

- `batch_revoke(addresses) -> Vec<Address>` is an admin-only, bounded (≤ 50)
  atomic batch revocation. It pre-checks that every address is registered
  (panicking with `NotFound` before any write if any is missing), transitions
  `Verified` and `Pending` profiles to `Revoked` (emitting one
  `address_revoked` event and one `profile_version` bump per actual change),
  and returns already-revoked addresses in encounter order.
- `batch_verify_profiles(addresses) -> Vec<BatchVerifyOutcome>` is an
  admin-only, bounded (≤ 50) batch approval for cohorts. It rejects duplicate
  addresses up front with `DuplicateAddress` (`#18`), verifies `Pending`
  profiles using the same state/event path as `verify_profile(..., true)`,
  leaves `AlreadyVerified`, `Revoked`, and `NotFound` addresses untouched, and
  returns per-address `BatchVerifyOutcome { address, status }` entries in input
  order.

`reinstate(address)` transition rule (#982): only a `Revoked` profile may be
reinstated (to `Verified`). Calling it on a `Pending` or already `Verified`
profile panics with `InvalidStateTransition` (`#17`) instead of silently
approving a never-verified profile; use `verify_profile` to verify a
`Pending` profile.
#### Profile Flags

`packed_flags` is a `u32` bitmask that encodes three boolean values. The bit
layout is an internal implementation detail and is NOT a stable external
contract; it may change without a corresponding change to this doc. Off-chain
consumers must not decode it directly — use the decoded contract views
`get_role`, `is_verified` and `get_verification_status` instead.

| Bit | Value | Meaning |
|-----|-------|---------|
| 0   | 0     | `Role::Issuer` |
| 0   | 1     | `Role::Buyer` |
| 1   | 0     | Not verified (`verified == false`) |
| 1   | 1     | Verified (`verified == true`) |
| 2   | 0     | Not revoked (`revoked == false`) |
| 2   | 1     | Revoked (`revoked == true`) |
| 3–31| —     | Reserved (always 0 in current code) |

##### Valid Flag Combinations

The three meaningful bits yield eight theoretical combinations, but only three
are valid in the protocol's state machine. The role bit (bit 0) is immutable
after registration; the verified and revoked bits are mutually exclusive — a
profile cannot be both verified and revoked simultaneously.

| packed_flags (binary) | Role    | Verified | Revoked | `VerificationStatus` | Description |
|-----------------------|---------|----------|---------|---------------------|-------------|
| `0b000` (0)           | Issuer  | false    | false   | `Pending`           | Registered, awaiting admin verification |
| `0b010` (2)           | Issuer  | true     | false   | `Verified`          | Active, eligible for invoice creation |
| `0b100` (4)           | Issuer  | false    | true    | `Revoked`           | Revoked, cannot originate new invoices |
| `0b001` (1)           | Buyer   | false    | false   | `Pending`           | Registered, awaiting admin verification |
| `0b011` (3)           | Buyer   | true     | false   | `Verified`          | Active, eligible as invoice counterparty |
| `0b101` (5)           | Buyer   | false    | true    | `Revoked`           | Revoked, cannot be counterparty on new invoices |

All other bit patterns (e.g. `0b110`, `0b111`) are invalid and never produced by
the contract. The `get_verification_status` view encodes this invariant:
- `Unregistered` — no `Profile` entry exists
- `Pending` — entry exists, `verified == false`, `revoked == false`
- `Verified` — entry exists, `verified == true`
- `Revoked` — entry exists, `revoked == true`

##### Decoding Example (matches `Profile` accessors)

```rust
// Equivalent to Profile::role()
let role = if (packed_flags & 1) != 0 { Role::Buyer } else { Role::Issuer };

// Equivalent to Profile::verified()
let verified = (packed_flags & 2) != 0;

// Equivalent to Profile::revoked()
let revoked = (packed_flags & 4) != 0;

// Equivalent to Profile::get_verification_status()
let status = if !profile_exists {
    VerificationStatus::Unregistered
} else if verified {
    VerificationStatus::Verified
} else if revoked {
    VerificationStatus::Revoked
} else {
    VerificationStatus::Pending
};
```

#### Indexing Notes

- Profiles are looked up by `is_verified(address)` and
  `is_verified_for_role(address, role)` (#1255, which checks
  `verified() && !revoked() && role() == role` against `packed_flags` and
  returns `false` for missing, pending, revoked, or role-mismatched profiles);
  the per-role `ProfileIndex` / `ProfileCount` keys back the enumeration views
  `get_profile_count(role)` and `list_profiles(role, start, limit)`.
- `list_profiles` returns pages of at most 50 addresses (the same cap as the
  batch registration entry points) and panics with `PageSizeExceeded` (`#8`)
  above it, so a single call can never walk the whole index. Pages are
  contiguous and non-overlapping: page `n` is
  `list_profiles(role, n * limit, limit)`.
- `withdraw_registration(address, index)` (#1263) is the only path that frees
  a slot, and only for `Pending` profiles. It moves the role's last address
  into slot `index` and decrements `ProfileCount(role)`, so the index stays
  contiguous. `revoke` only flips the profile's verification flags, so revoked
  profiles stay enumerated.
- `get_profile(address)` returns the full `Profile` struct or panics with
  `NotFound` if absent.
- `get_role(address)` returns the decoded `Issuer` or `Buyer` role, or panics
  with `NotFound` if no profile exists. It reads the stored profile directly
  and does not require authorization.
- `get_verification_status(address)` returns the recorded state
  (`Unregistered`, `Pending`, `Verified`, `Revoked`).
  `get_verification_status_batch(addresses)` returns up to 50 of these results
  in input order, reporting missing entries as `Unregistered`.

### Storage Key Count

**Approximately 4 keys per registered address** — one `Profile` record, one
`ProfileIndex(role, n)` slot, one `ProfileVersion(address)` counter and one
`ProfileSchemaVersion(address)` marker —
**plus 2 constant `ProfileCount(role)` keys**
(one per role) that exist once the first profile of that role is registered.

---

## Contract: invoice_contract

### Instance Storage

| DataKey | Type | Description | Set During |
|---------|------|-------------|------------|
| `Admin` | `Address` | Contract admin | `initialize()` |
| `RegistryContract` | `Address` | Registry contract address | set in constructor |
| `PoolContract` | `Address` | Pool contract address | `set_pool_contract()` |
| `Counter` | `u64` | Monotonically increasing invoice counter | set in constructor, incremented on `create()` |
| `ExpiryWindow` | `u64` | Listing expiry window in seconds (default `604800` = `DEFAULT_LISTING_EXPIRY_WINDOW_SECONDS`) | `set_expiry_window()` |
| `BuyerAcknowledgementRequired` | `bool` | Whether new listings require buyer acknowledgement (default `false`) | `set_buyer_acknowledgement()` |
| `MaxListingRiskScore` | `u32` | Maximum attestation risk score (in basis points, `0..=10_000`) allowed by `list_for_financing()` (default `10_000`, issue #1265) | `set_max_listing_risk_score()` |
| `MaxDueDateExtension` | `u64` | Maximum cumulative due-date extension window in seconds for `extend_due_date()` (default `7_776_000` = 90 days, capped at 365 days, issue #1266) | `set_max_due_date_extension()` |
| `SupportedAssetCount` | `u32` | Number of supported funding assets | `add_supported_asset()` |
| `SupportedAsset(Address)` | `bool` | True if the asset is allowed for new invoices. *Note: Under the `pool_factory` model, an asset listed here should also be registered via `pool_factory::register_asset` to ensure `fund_invoice` is reachable.* | `add_supported_asset()` |

### Persistent Storage

#### Primary Invoice Entry

| DataKey | Type | Description |
|---------|------|-------------|
| `Invoice(BytesN<32>)` | `Invoice` | Full invoice record keyed by SHA-256 invoice ID |
| `StatusRevision(BytesN<32>)` | `u64` | Per-invoice lifecycle revision; absent values read as `0` | Each successful status transition |
| `BuyerListingAcknowledgement(BytesN<32>)` | `bool` | Buyer acknowledgement marker for pre-listing consent | `acknowledge_listing()` |
| `IssuerConfirmedAt(BytesN<32>)` | `u64` | Ledger timestamp of the issuer's delivery confirmation; read with `get_issuer_confirmed_at` | First issuer `confirm_delivery()` |
| `BuyerConfirmedAt(BytesN<32>)` | `u64` | Ledger timestamp of the buyer's delivery confirmation; read with `get_buyer_confirmed_at` (#1136) | First buyer `confirm_delivery()` |
| `IssuerMemoHash(BytesN<32>)` | `BytesN<32>` | Optional issuer memo hash supplied at creation; absent for `None` or the all-zero hash and read with `get_memo_hash` (#1141) | `create()` / `create_with_memo()` |
| `DeliveryEvidence(BytesN<32>)` | `BytesN<32>` | Legacy single-slot proof-of-delivery evidence hash. Still readable through `get_delivery_evidence`, `get_delivery_evidence_record`, and `get_delivery_evidence_for_party` as the issuer's/first entry; new writes use the per-party key below (issue #1433) | Pre-#1433 `record_delivery_evidence()` |
| `DeliveryEvidenceByParty(BytesN<32>, RegistryRole)` | `BytesN<32>` | Per-party write-once proof-of-delivery evidence hash (`Role::Issuer` or `Role::Buyer`), read with `get_delivery_evidence_record` / `get_delivery_evidence_for_party` (issue #1433) | `record_delivery_evidence()` |
| `OriginalDueDate(BytesN<32>)` | `u64` | Original pre-extension `due_date` recorded once on an invoice's first `extend_due_date()` call so cumulative extensions remain bounded against `MaxDueDateExtension` without altering `Invoice` serialization (#1266) | First `extend_due_date()` |

Proof-of-delivery evidence is stored per party since issue #1433: the issuer
and buyer each have one write-once slot under
`DeliveryEvidenceByParty(invoice_id, role)`, so one party recording no longer
blocks the other. The old single-slot `DeliveryEvidence(invoice_id)` key is
still read as the issuer's/first entry and remains visible through
`get_delivery_evidence` and `get_delivery_evidence_record`.

Status revision, acknowledgement, memo, original due-date, and confirmation
metadata are stored separately from `Invoice`, so adding them does not alter
the serialized invoice layout or prevent older invoice records from decoding.
New keys are appended to `DataKey` so existing discriminants stay stable.
`create()` validates both `is_verified(addr)` and `get_role(addr)` against the
registry (`Role::Issuer` for `issuer`, `Role::Buyer` for `buyer`), rejecting
mismatched or swapped roles with `InvalidPartyRole` (#1264). The
acknowledgement gate is disabled by default; disabling it permits all
otherwise-valid created invoices to be listed, including invoices created
before the setting was introduced. The listing risk score cap defaults to
`10_000` bps when unset, preserving existing listing behavior until tightened
by the admin (#1265).

#### Supported Asset Allow-List

| DataKey | Type | Description | TTL extended |
|---------|------|-------------|--------------|
| `SupportedAsset(Address)` | `bool` | Funding-asset allow-list marker | On write (`add_supported_asset`, including idempotent re-adds) and on use (`is_supported_asset`, `create`'s `SupportedAsset` check), issue #863 |

The marker is persistent storage while `SupportedAssetCount` (above,
instance storage) is re-bumped by every admin write. Without the write and
use-time extensions the marker could lapse underneath a still-in-use
asset; `remove_supported_asset` early-returns on a missing marker, so the
lapse would leave `SupportedAssetCount` permanently out of sync with
membership (issue #863). Keep-alive strategy: bump-on-write plus
bump-on-use, the same policy as the index keys (#832) and `StatusCount`
(#830).

#### Invoice Structure

```
Invoice {
    id:               BytesN<32>,       // SHA-256 hash of (issuer, buyer,
                                        //   face_value, due_date, counter, asset)
    issuer:           Address,          // Invoice creator
    buyer:            Address,          // Obligated repayer
    face_value:       u128,             // Full invoice value (stroops)
    discount_bps:     u32,              // Discount in basis points (max 5000)
    funded_amount:    u128,             // Amount actually funded (≤ face_value)
    due_date:         u64,              // Maturity timestamp
    status:           InvoiceStatus,    // Current lifecycle state
    created_at:       u64,
    listed_at:        Option<u64>,
    funded_at:        Option<u64>,
    shipped_at:       Option<u64>,
    issuer_confirmed: bool,
    buyer_confirmed:  bool,
    repaid_at:        Option<u64>,
    funding_asset:    Address,          // Token contract address
    funding_pool:     Option<Address>,  // Pool that funded this invoice
}
```

#### InvoiceStatus Enum (u32 repr)

```rust
Created   = 0   // initial state
Listed    = 1   // ready for funding
Funded    = 2   // escrow lock placed
Active    = 3   // goods shipped
Confirmed = 4   // dual delivery confirmation
Repaid    = 5   // buyer has repaid
Defaulted = 6   // past due without repayment
Expired   = 7   // listing expired before funding
Cancelled = 8   // issuer cancelled before listing
```

#### Index Entries

| DataKey | Type | Description | TTL extended |
|---------|------|-------------|--------------|
| `IssuerIndexCount(Address)` | `u32` | Number of invoices for this issuer | On write (`extend_issuer_index`) and on read (`get_by_issuer`, `get_issuer_invoice_ids`) |
| `IssuerIndexEntry(Address, u32)` | `BytesN<32>` | Invoice ID by issuer + index | On write (`extend_issuer_index`) and on read (`get_by_issuer`, `get_issuer_invoice_ids`) |
| `BuyerIndexCount(Address)` | `u32` | Number of invoices for this buyer | On write (`extend_buyer_index`) and on read (`get_by_buyer`, `get_buyer_invoice_ids`) |
| `BuyerIndexEntry(Address, u32)` | `BytesN<32>` | Invoice ID by buyer + index | On write (`extend_buyer_index`) and on read (`get_by_buyer`, `get_buyer_invoice_ids`) |
| `StatusIndexCount(u32)` | `u32` | Number of invoices in this status | On write (`extend_status_index` / `remove_from_status_index`) and on read (`get_by_status`, `get_invoice_ids_by_status`) |
| `StatusIndexEntry(u32, u32)` | `BytesN<32>` | Invoice ID by status + index | On write (`extend_status_index` / `remove_from_status_index`) and on read (`get_by_status`, `get_invoice_ids_by_status`) |
| `StatusCount(u32)` | `u64` | Count of invoices in each status | On write (`increment_status_count` / `decrement_status_count`, issue #830) |
| `IssuerMembershipFull(Address, BytesN<32>)` | `bool` | Full-id issuer index membership marker (issue #1434) | On write (`extend_issuer_index`) |
| `BuyerMembershipFull(Address, BytesN<32>)` | `bool` | Full-id buyer index membership marker (issue #1434) | On write (`extend_buyer_index`) |
| `StatusMembershipFull(InvoiceStatus, BytesN<32>)` | `u32` | Full-id status membership marker storing the row position in the status index (issue #1434) | On status enter/leave (`extend_status_index` / `move_status_index`) |
| `IssuerMembership(Address, u64)` | `bool` | Legacy short-id issuer membership marker; read-only fallback for pre-#1434 invoices | Pre-#1434 writes |
| `BuyerMembership(Address, u64)` | `bool` | Legacy short-id buyer membership marker; read-only fallback for pre-#1434 invoices | Pre-#1434 writes |
| `StatusMembership(InvoiceStatus, u64)` | `u32` | Legacy short-id status membership marker; read-only fallback for pre-#1434 invoices | Pre-#1434 writes |

#### Full-ID Membership Migration (issue #1434)

Membership markers used to key on the first 8 bytes of the invoice id
(`IssuerMembership(Address, u64)`, `BuyerMembership(Address, u64)`,
`StatusMembership(InvoiceStatus, u64)`). Because invoice ids are partly
issuer-controlled, two invoices with the same 8-byte prefix could alias and
share one marker, silently dropping the second invoice from its index and
corrupting status counts. New writes use the full 32-byte invoice id in
`IssuerMembershipFull`, `BuyerMembershipFull`, and `StatusMembershipFull`.

The legacy short-id keys stay readable as a fallback for invoices and markers
written before this change:

- Reads (`has_status_membership`, duplicate checks, status-row validation)
  check the full-id key first, then the legacy short-id key.
- Extending an issuer/buyer index or writing a status marker migrates the
  entry to the full-id key and removes the superseded legacy key.
- Removing/moving a status reads the stored position from either key and
  clears both, so legacy invoices keep their membership and transition
  cleanly.
- No bulk migration is required: existing markers are migrated lazily on the
  next index write or status transition.

#### Indexing Notes

- Three index families (`IssuerIndex`, `BuyerIndex`, `StatusIndex`) each
  maintain a count key and an ordered list of entries.
- Index entries are appended — no compaction on status transitions (entries
  are added to the new status but not removed from the old).
- `get_invoice_ids_by_status()` walks one status index backwards from its
  end, `page_size` rows per call (`1..=MAX_PAGE_SIZE`), returning IDs plus a
  `next` cursor. It checks each row against its `StatusMembership` marker
  instead of decoding the `Invoice`, falling back to the invoice record only
  for rows without a matching marker (pre-#831 data). The backward walk
  keeps it from skipping invoices when `remove_from_status_index` swaps the
  last row into a removed slot between calls (#1152).
- `get_by_status()`, `get_by_issuer()`, and `get_by_buyer()` are paginated
  (`page`, `page_size`, capped at `MAX_PAGE_SIZE`). Each call reads at most
  `page_size` index entries, so cost is bounded regardless of index size.
- `get_issuer_invoice_ids()` uses the same `page`/`page_size` paging over
  the issuer index (`page_size` in `1..=MAX_PAGE_SIZE`) but returns only the
  `IssuerIndexEntry` IDs. It never reads `Invoice` records, so its cost does
  not depend on invoice size either (#1150).
- `get_by_status()` still filters each page to entries whose current
  `invoice.status` matches (to handle stale index entries), so a page may
  contain fewer than `page_size` results.
- `get_buyer_invoice_ids()` uses the same `page`/`page_size` paging over the
  buyer index (`page_size` in `1..=MAX_PAGE_SIZE`) but returns only the
  `BuyerIndexEntry` IDs. It never reads `Invoice` records, so its cost does
  not depend on invoice size either (#1151).

### Storage Key Count

**Approximately 5 + (7 × number_of_invoices)** keys per active invoice:
- 5 instance keys
- 1 invoice entry
- 1 issuer index entry (+1 for count if first)
- 1 buyer index entry (+1 for count if first)
- 1 status index entry (+1 for each status transition)

---

## Contract: escrow_contract

### Instance Storage

| DataKey | Type | Description | Set During |
|---------|------|-------------|------------|
| `Admin` | `Address` | Contract admin | `initialize()` |
| `PoolContract` | `Address` | Authorised pool contract | set in constructor |
| `InvoiceContract` | `Address` | Invoice contract address | set in constructor |
| `UsdcAsset` | `Address` | USDC token contract address | set in constructor |
| `Paused` | `bool` | Emergency circuit-breaker flag, via `trusttrove_pause::PauseState::Paused` (issue #716). Absent means not paused. | `pause()` / `unpause()` |
| `TimeoutWindow` | `u64` | Seconds after `locked_at` before `release_after_timeout` may permissionlessly return a lock to the pool. Absent means the 30-day default; capped at 365 days. | `set_timeout_window()` |
| `MinLockAmount` | `u128` | Minimum amount accepted by future `lock` calls (#1297). Absent means `0`, preserving the previous any-non-zero-amount behaviour. Applies only to new locks; existing locks stay releasable. | `set_min_lock_amount()` |

### Persistent Storage

#### Escrow Lock Entry

| DataKey | Type | Description |
|---------|------|-------------|
| `Locked(BytesN<32>)` | `EscrowRecord` | Lock record keyed by invoice ID. Created by `lock()` and removed by `release_to_pool()` (full release), `handle_default()`, or when the residual is fully repaid. |
| `LockedLedger(BytesN<32>)` | `u64` | Ledger sequence in which the lock was created (#1196). Written by `lock()` and removed when the `Locked` record is removed. Absent for locks created before ledger tracking existed; `get_locked_ledger()` returns `0` for those records. A partial `release_to_pool` preserves it. |
| `IssuerReleased(BytesN<32>)` | `u128` | Durable payout evidence written by `release_to_issuer` when it consumes the `Locked` record (issue #819); consumed by exactly one `release_to_pool` and read by `was_released_to_issuer` for `pool.handle_default`. Written when the `Locked` record is removed during `release_to_issuer`. |
| `LastReleaseRecipient(BytesN<32>)` | `Address` | Recipient of the most recent successful release/default for the invoice (#1296). Written after the token transfer succeeds by `release_to_issuer` (issuer), `release_to_pool`, `handle_default`, and `release_after_timeout` (pool). A failed transfer reverts before the write, so it never overwrites the previous recipient. Read with `get_last_release_recipient()`. |

```
EscrowRecord {
    invoice_id: BytesN<32>,
    amount:     u128,      // USDC stroops
    locked_at:  u64,       // Unix timestamp
    issuer:     Address,   // Issuer authorized to receive released funds
}
```

The creation ledger is deliberately stored in the separate `LockedLedger`
key rather than as a new field on `EscrowRecord`, so records written by older
contract versions continue to decode without migration. `get_locked_ledger()`
returns `0` when the key is absent, which means "unknown" (a legacy lock).

The read-only `get_lock_record(invoice_id)` view returns the active
`EscrowRecord` in one call, or `None` when the `Locked` entry is absent. It
reads the existing record directly and does not create storage on a missing
read; existing `get_locked()` and `get_locked_at()` views remain available for
backward compatibility.

#### History Entry

| DataKey | Type | Description |
|---------|------|-------------|
| `History(BytesN<32>)` | `Vec<EscrowEvent>` | Append-only event log keyed by invoice ID. Every state transition (`lock`, `release_to_issuer`, `release_to_pool`, `handle_default`, `release_after_timeout`) appends an `EscrowEvent`. The vector grows as payments are made and is TTL-extended on every write. |

```
EscrowEvent {
    invoice_id: BytesN<32>,
    action:     EscrowAction,   // Locked | ReleasedToIssuer | ReleasedToPool | DefaultHandled | TimeoutReleased
    amount:     u128,
    timestamp:  u64,
    caller:     Option<Address>, // Set for `DefaultHandled` events
}
```

The read-only `get_history_count(invoice_id)` view returns the number of history events recorded for an invoice (or `0` when absent), enabling callers to plan paginated reads via `get_history_page` without loading the full event vector into memory. History events and their count remain accessible even after the invoice's active lock is removed.

#### Last Release Recipient

The read-only `get_last_release_recipient(invoice_id)` view returns the address
that received the most recent successful release or default for the invoice, or
`None` when no release has succeeded yet (#1296). It is recorded for
`release_to_issuer`, `release_to_pool`, `handle_default`, and
`release_after_timeout`, and only after the token transfer succeeds. It lives
in its own key (`LastReleaseRecipient`) rather than on `EscrowRecord`, so
existing deployed lock records keep decoding unchanged and a new lock does not
inherit a stale recipient from a previous lock on the same invoice.

#### Custody Coverage Preflight

The read-only `get_custody_coverage(invoice_id)` view (#1298) returns a
`CustodyCoverage { tracked_amount, token_balance, can_release }`:

* `tracked_amount` is the invoice's active `Locked.amount` (or `0`).
* `token_balance` is the escrow contract's actual balance of the configured
  asset, including unsolicited transfers and residual dust.
* `can_release` is `true` only when a lock exists, its amount is representable
  as a token amount, and `token_balance >= tracked_amount`.

The view performs no transfer, writes no storage, and does not extend TTL, so
it is safe to call as a preflight (including while paused) before submitting a
release that might otherwise fail for insufficient custody.

#### Partial Release and Residual Lock

The escrow supports partial `release_to_pool` calls. The behavior is:

1. On each `release_to_pool(invoice_id, repayment_amount)` call, if a live `Locked` record exists with `amount > repayment_amount`:
   - The `released_to_pool` event is emitted with the `repayment_amount`.
   - The `Locked` record's `amount` field is reduced by `repayment_amount` (in-place update).
   - The original `locked_at` timestamp and `LockedLedger` sequence are preserved.
   - `get_locked()` now returns the reduced residual amount.
2. If `repayment_amount >= record.amount`:
   - The full remaining lock is repaid.
   - The `Locked` record and its `LockedLedger` key are removed (consumed).
   - If an `IssuerReleased` marker was present (funding path already paid issuer), it is also removed.
   - A second `release_to_pool` call on the same invoice (with no live lock and no marker) reverts with `NotFound` — the `NotFound` guard (#2) ensures idempotent settlement at most once per funded invoice.
3. The `History` vector appends a `ReleasedToPool` event on each call, enabling indexers to track cumulative repayment progress and the residual lock state over time.

#### Final-Release Removal Rule

The `Locked` record (and optionally the `IssuerReleased` marker) is removed under exactly one of these conditions:

- **Full repayment**: `release_to_pool` is called with `repayment_amount >= record.amount`, consuming the entire lock.
- **Default handling**: `handle_default` is called and a live `Locked` record exists (not yet paired with an issuer release). The record is removed and funds returned to the pool.
- **Timeout release**: `release_after_timeout` is called after `now >= locked_at + timeout_window`. The record is removed and funds returned to the pool.
- **Second call guard**: A second `release_to_pool` call on an invoice that has already had its lock fully consumed and marker consumed reverts with `NotFound`, preventing double-release.

In every case where the `Locked` record is removed, the matching `LockedLedger`
key is removed too.

The `History` vector entries are never removed — they form an append-only log of all escrow actions for the invoice. Indexers can reconstruct the residual lock state by summing `ReleasedToPool` amounts and comparing against the original `Locked.amount`. `get_total_returned_to_pool()` performs that sum on-chain with checked `u128` arithmetic, counting `ReleasedToPool` and `DefaultHandled` only; issuer and timeout releases are excluded because they are not repayments.

### Storage Key Count

**Approximately 4 keys per funded invoice** — a transient `Locked` record (removed on full release/default/timeout), its `LockedLedger` sequence key, an
`IssuerReleased` marker (live between funding and repayment, consumed on repayment), and one
`History` vector (append-only, grows with each escrow action, shares TTL with the lock).

---

## Contract: pool_contract

### Instance Storage

| DataKey | Type | Description | Set During |
|---------|------|-------------|------------|
| `Admin` | `Address` | Contract admin | set in constructor |
| `InvoiceContract` | `Address` | Invoice contract address | set in constructor |
| `EscrowContract` | `Address` | Escrow contract address | set in constructor |
| `FundingAsset` | `Address` | Asset this pool instance funds invoices with | set in constructor |
| `TotalShares` | `u128` | Total LP shares outstanding | `initialize() = 0` |
| `TotalDeposits` | `u128` | Total USDC principal deposited | `initialize() = 0` |
| `TotalFunded` | `u128` | Total USDC deployed to invoices | `initialize() = 0` |
| `TotalYieldDistributed` | `u128` | Cumulative yield distributed | `initialize() = 0` |
| `ActiveInvoiceCount` | `u32` | Currently funded invoices | `initialize() = 0` |
| `MaxUtilizationBps` | `u32` | Max utilization cap (bps) | `initialize() = 8500` |
| `ProtocolFeeBps` | `u32` | Protocol fee in basis points (max 2000 bps = 20%) | `initialize() = 0` |
| `TreasuryAddress` | `Address` | Protocol treasury destination for fee cuts | `initialize() = treasury (may equal admin)` |
| `MinInitialDeposit` | `u128` | Minimum first deposit an empty pool accepts, in `FundingAsset` stroops | set in constructor |
| `ShareName` | `String` | SEP-41 `name()` of this pool's LP share token | set in constructor |
| `ShareSymbol` | `String` | SEP-41 `symbol()` of this pool's LP share token | set in constructor |
| `ShareDecimals` | `u32` | SEP-41 `decimals()` of this pool's LP share token (falls back to 7 when unset) | set in constructor |
| `MinDiscountBps` | `u32` | Admin-settable minimum invoice discount (yield floor, in bps) enforced by `fund_invoice`; max 5000 bps, `0` disables the check (issue #829) | `initialize() = 0` |
| `MaxTimeToMaturity` | `u64` | Admin-settable maximum remaining time to maturity (`due_date - now`, seconds) accepted by `fund_invoice` for newly funded invoices; `0` means unrestricted (issue #1184) | not set (reads as `0`) |
| `MaxInvoiceExposureBps` | `u32` | Admin-settable maximum percentage of `TotalDeposits` (in bps, max 10000) that a single newly funded invoice may consume; `0` means unrestricted (issue #1180) | not set (reads as `0`) |
| `MinFundPrincipal` | `u128` | Admin-settable minimum discounted principal, in `FundingAsset` base units, that `fund_invoice` and `batch_fund_invoice` will advance; `0` means no floor (issue #1293) | not set (reads as `0`) |
| `MaxLossThresholdBps` | `Option<u32>` | Optional maximum realised-loss threshold in basis points (loss / cumulative funded volume) that gates new funding; `None` disables the check (issue #1289) | `initialize() = None` |
| `CumulativeFunded` | `u128` | Lifetime funded principal; repayment and default do not reduce it (issue #1175) | `initialize() = 0` |
| `MinRetainedLiquidity` | `u128` | Admin-set minimum liquidity remaining after new funding; zero disables the floor (issue #1177) | not set (reads as `0`) |
| `LpDepositCap` | `u128` | Admin-set maximum LP position value plus an incoming deposit; zero means unlimited (issue #1178) | not set (reads as `0`) |

### Persistent Storage

#### Lifetime Volume Keys

| DataKey | Type | Description |
|---------|------|-------------|
| `LifetimeDepositedVolume` | `u128` | Lifetime gross `FundingAsset` base units deposited by LPs; only `deposit` increments it and withdrawals never reduce it (issue #1172) |
| `LifetimeWithdrawnVolume` | `u128` | Lifetime gross `FundingAsset` base units returned by LP withdrawals; failed calls and internal funding transfers do not increment it (issue #1173) |
| `LifetimeRepaidVolume` | `u128` | Lifetime gross `FundingAsset` base units received from successful buyer repayments, including early repayments and before any refund (issue #1174) |
| `LifetimeRefundVolume` | `u128` | Lifetime funding-asset units successfully refunded to buyers; ordinary repayments do not increment it (issue #1176) |

Each counter is created on its first successful operation and reads as `0`
before that. They are persistent rather than instance keys so adding them does
not grow the instance entry that every pool call reads.

The fixed storage-budget workload includes early repayments with refunds. The
refund counter deliberately introduces one persistent contract-data entry when
first used. The measured workload grows from 201 to 202 ledger entries and
35,224 to 35,340 serialized bytes (contract data: 200 to 201 entries,
54,664 to 54,864 bytes). The baseline fixture records these measured values,
without changing the workload or its exact comparison.

#### LP Position Keys

| DataKey | Type | Description |
|---------|------|-------------|
| `LPShares(Address)` | `u128` | Share balance per LP address |
| `LPDepositCount(Address)` | `u32` | Number of deposits in the LP's current cycle (see lifecycle below) |
| `LPYieldEarned(Address)` | `u128` | Cumulative realised yield across all withdrawals and cycles |
| `LPInitialDeposit(Address)` | `u128` | Principal still tracked for the LP's current cycle (tracked for yield calculation) |

##### LP principal, deposit count and realised yield lifecycles (#977)

The three keys above have deliberately different lifecycles. They are
written by `deposit` and `withdraw` only — share transfers
(`transfer` / `transfer_from` / `transfer_shares`) move `LPShares` alone and
never adjust any of them, so a recipient of transferred shares keeps its own
principal/count/yield records (all absent, hence `0`, for a first-time
recipient). All amounts are in funding-asset base units (stroops for USDC).

* **`LPInitialDeposit`** — the LP's tracked principal *for the current
  cycle*: the sum of every `deposit` amount since the cycle started, minus
  the principal portion attributed to each withdrawal in the cycle. It is a
  single aggregate, not per-deposit lots: a withdrawal of `shares` out of
  `lp_shares` attributes
  `principal_portion = (shares * LPInitialDeposit) / lp_shares`
  (truncating `u128` division) to that withdrawal, which can differ from
  FIFO/HIFO lot accounting when deposits were made at different share
  prices. The remainder (including any truncation remainder) stays in the
  key while shares remain.
* **`LPDepositCount`** — the number of successful `deposit` calls in the
  current cycle. It increments by one per deposit and resets on full
  withdrawal; it does not count withdrawals.
* **`LPYieldEarned`** — cumulative *realised* yield over the LP's whole
  lifetime in this pool. Each withdrawal adds
  `yield_portion = usdc_returned.saturating_sub(principal_portion)`
  (so `0` when the redemption is at or under the principal portion). It is
  never decremented and — unlike the other two keys — it is **not** removed
  on full withdrawal, so it carries across cycles. Unrealised yield still
  inside the share price is not counted here until it is redeemed.

| Event | `LPInitialDeposit` | `LPDepositCount` | `LPYieldEarned` |
|-------|--------------------|------------------|-----------------|
| Deposit | `existing (or 0) + usdc_amount`, created if absent | `existing (or 0) + 1`, created if absent | Untouched (absent until first withdrawal) |
| Partial withdrawal (shares remain) | `existing - principal_portion`; rewritten if `> 0`, **removed** if it reaches `0` | Untouched | `existing (or 0) + yield_portion`; created on the first withdrawal even when `yield_portion` is `0` |
| Full withdrawal (remaining shares `= 0`) | **Removed** (`principal_portion` equals the whole tracked principal) | **Removed**, so the next deposit reports count `1`, not a lifetime total | `existing (or 0) + yield_portion`; **kept**, still present afterwards |
| Re-deposit after full withdrawal | Fresh cycle: `0 + usdc_amount` | Fresh cycle: `1` | Untouched — the lifetime total from earlier cycles is preserved and later withdrawals add to it |

Cross-check against `get_lp_position`: the view returns
`LPPosition { shares, usdc_value, yield_earned, deposit_count }` where
`shares` reads `LPShares`, `yield_earned` reads `LPYieldEarned` and
`deposit_count` reads `LPDepositCount`, each defaulting to `0` when the key
is absent (so a fully withdrawn LP reports `shares = 0` and
`deposit_count = 0` but its historical `yield_earned`, and a never-served LP
reports all zeroes). `usdc_value` is not stored: it is computed at read time
as `lp_shares * TotalDeposits / TotalShares`. `LPInitialDeposit` has **no**
field on `LPPosition`; principal is only observable indirectly, through the
principal/yield split of `withdraw` and `preview_withdraw_breakdown`. The
read still TTL-extends every surviving LP key it touches, including
`LPInitialDeposit`. The lifecycle above is pinned end-to-end by
`test_lp_storage_lifecycle_across_partial_full_and_redeposit` (deposit →
partial withdrawal → full withdrawal → re-deposit, asserting all three raw
keys and the `get_lp_position` view at each step), alongside
`test_withdraw_all_shares_to_zero_then_redeposit`,
`test_full_withdraw_resets_lp_state` and
`test_full_withdraw_then_deposit_yield_accounting`.

#### SEP-41 Share Transfers

LP shares move between addresses through two public entry points that share
one balance-movement path (`move_shares`) and emit the same standard
`transfer(from, to, amount)` event:

- `transfer(from, to, amount)` — the standard SEP-41 entry point. Generic
  `soroban_sdk::token::Client` consumers call this directly against the pool
  address.
- `transfer_from(spender, from, to, amount)` — moves shares against an
  `approve` grant, debiting the allowance.
- `transfer_shares(from, to, amount)` — **non-standard** legacy alias of
  `transfer`, kept for integrators that predate the SEP-41 surface. New code
  must use `transfer`.

Transfers only move balances: `TotalShares`, `TotalDeposits`, `TotalFunded`,
yield accounting, and share price are untouched. Self-transfers are no-ops.
The recipient's `LPShares` entry is created on first credit, exactly as a
deposit would create it.

#### SEP-41 Allowance Keys

| DataKey | Type | Description |
|---------|------|-------------|
| `Allowance(Address, Address)` | `ShareAllowance { amount: i128, expiration_ledger: u32 }` | Shares `from` let `spender` move, until `expiration_ledger`. Removed when fully spent or revoked with `approve(..., amount = 0)`; read back as `0` once expired. |

#### Funded Invoice

| DataKey | Type | Description |
|---------|------|-------------|
| `FundedInvoice(BytesN<32>)` | `u128` | Funded amount keyed by invoice ID |
| `FundedInvoiceBuyer(BytesN<32>)` | `Address` | Buyer snapshotted from the invoice contract at funding time (issue #969). `receive_repayment_with_refund` rejects a refund destination that differs from it. Removed together with `FundedInvoice` on settlement. |

### Protocol Fee & Yield Distribution Math

When repayments occur via `receive_repayment` or `receive_repayment_with_refund`, gross yield is computed as:
$$\text{yield\_amount} = \text{amount} - \text{funded\_amount} - \text{refund}$$

With a configured protocol fee (`fee_bps > 0`):
$$\text{protocol\_cut} = \frac{\text{yield\_amount} \times \text{fee\_bps}}{10\,000}$$
$$\text{lp\_yield} = \text{yield\_amount} - \text{protocol\_cut}$$

- **Treasury Transfer:** If `protocol_cut > 0`, the pool transfers `protocol_cut` USDC directly to `TreasuryAddress`. At the default `fee_bps == 0`, no transfer is made.
- **LP Accounting:** Only `lp_yield` (not the full gross yield) is added to `TotalDeposits` and `TotalYieldDistributed`.
- **Admin Configuration:** The fee defaults to 0 bps at initialization and can be modified up to 2000 bps (20%) along with the treasury address by the contract admin via `set_protocol_fee(fee_bps, treasury)`.

### Storage Key Count

**Approximately 8 instance + 3 lifetime counters + (5 × number_of_LPs) + (2 × number_of_funded_invoices).**

In practice most pools will have:
- 8 instance keys (constant)
- up to 3 persistent lifetime counters (created lazily on first use)
- 5 keys per active LP
- 2 keys per funded invoice (removed on repayment/default)

---

## Contract: pool_factory

### Instance Storage

| DataKey | Type | Description | Set During |
|---------|------|-------------|------------|
| `Admin` | `Address` | Contract admin | `initialize()` |
| `AssetCount` | `u32` | Number of registered assets | `register_asset()` / `register_existing_pool()` |
| `AssetIndex(u32)` | `Address` | Ordered index of registered assets | `register_asset()` / `register_existing_pool()` |
| `PoolForAsset(Address)` | `Address` | The pool contract deployed/tracked for an asset | `register_asset()` / `register_existing_pool()` |

### Storage Key Count

**Approximately 2 + (2 × number_of_assets).**

Each registered asset requires two keys: one for its position in the list (`AssetIndex`) and one mapping its address to a pool (`PoolForAsset`).


## Gas / Budget Estimates

> **Note:** These are approximate and will vary with network conditions.
> Update after mainnet deployment.

| Operation | Read Entries | Write Entries | Relative Cost |
|-----------|-------------|---------------|---------------|
| `registry::register_issuer` | 1 | 2 (+ TTL) | Low |
| `invoice::create` | 5+ | 6+ (+ TTL entries) | Medium |
| `invoice::repay` | 3 | 3 (+ TTL + token transfer) | Medium-High |
| `pool::deposit` | 5 | 5 (+ TTL + token transfer) | Medium |
| `pool::fund_invoice` | 6+ | 5 (+ TTL + cross-contract calls) | High |
| `escrow::lock` | 2 | 2 (+ TTL + token transfer) | Medium |

See [LIMITATIONS.md](./LIMITATIONS.md) for current testnet budget constraints.

---

## Upgrade Path

The invoice, escrow, pool, and registry contracts expose an admin-gated
`upgrade(new_wasm_hash: BytesN<32>)` entry point backed by Soroban's
`env.deployer().update_current_contract_wasm`. First install the new Wasm on the
network, then call `upgrade` with its hash from the contract's stored admin
address. The contract is updated in place, so its address and storage remain
unchanged, and an `upgraded` event carrying the new Wasm hash is emitted. Calls
from any address other than the stored admin fail authorization. Protect the admin
with a multisig as described in [DEPLOYMENT.md](../DEPLOYMENT.md). See that
document for the redeployment rollback procedure.

### Storage compatibility check (issue #1207)

Before every upgrade, prove that state written by the Wasm currently on-chain
still decodes under the new Wasm. `scripts/migration_fixture.sh` builds the
baseline and candidate contracts, writes representative registry, invoice,
escrow and pool state through the baseline, upgrades each contract with
`upgrade`, and asserts that every read returns the same decoded value and that
the upgraded contracts still accept writes. See "Pre-upgrade storage migration
check" in [DEPLOYMENT.md](../DEPLOYMENT.md).

### Escrow token recovery (issue #1201)

`recover_token(token, to, amount)` lets the admin move a token that was sent to
the escrow by mistake. It reads only the `Admin` and `UsdcAsset` instance keys
and never reads or writes `Locked`, `LockedLedger`, `History` or
`IssuerReleased` entries. The funding asset (`UsdcAsset`) is rejected with
`InvalidToken`, because every active lock is collateral in that asset. No new
storage key was added, so existing entries decode unchanged.

### Construction vs. upgrade (issue #827)

Initialization and upgrades are now distinct mechanisms:

* **Fresh deploys.** Each contract's configuration keys (`Admin`, the wired
  contract references, and the asset/metadata entries) are seeded exactly once
  by a protocol `__constructor`, which runs automatically inside the deploy
  transaction (`CreateContractV2` with `CreateContractArgsV2`). Deploy and
  initialization are atomic: a contract address that exists on-chain is always fully constructed
  and admin-authenticated, and there is no window in which a deployed contract
  is uninitialized and exploitable. The former `initialize()` entry points no
  longer exist; the `AlreadyInitialized` error codes remain defined but are
  unreachable, retained only as reserved discriminants.
* **Upgrades.** `upgrade` swaps the Wasm in place and does **not** re-run the
  constructor — constructor arguments are part of neither the contract address
  nor the stored configuration after deployment. Any storage migration a new
  Wasm version requires must therefore be done explicitly (e.g. an admin-gated
  migration entry point) rather than by re-initializing.

### Upgrading a pool with in-flight funded invoices (issue #969)

`FundedInvoiceBuyer` is written by `fund_invoice`, so invoices funded before
this key existed have a live `FundedInvoice` entry but no buyer snapshot.
`receive_repayment_with_refund` rejects a missing snapshot with
`PoolError::BuyerMismatch`, because the destination cannot be verified.

Upgrade procedure:

1. Swap the pool Wasm with `upgrade(new_wasm_hash)` as usual.
2. For every invoice that was already funded before the upgrade, call
   `pool.backfill_funded_invoice_buyer(invoice_id)`. The entry point is
   permissionless and moves no funds: it reads the canonical buyer from the
   configured invoice contract (`get_buyer`) and writes only the missing
   snapshot. It returns `false` and overwrites nothing when a snapshot already
   exists, so repeating the call (or calling it for post-upgrade invoices) is
   safe. It panics with `InvoiceNotFound` when the invoice has no live funded
   entry.

Until step 2 runs, an affected invoice's refundable repayment still reverts
fail-closed; the invoice itself is otherwise unaffected and can be backfilled
at any later point.
