use soroban_sdk::{contracttype, BytesN};

/// Record of an escrow lock stored for a given invoice.
///
/// # Invariants
///
/// - `amount` must be greater than zero — guaranteed by [`EscrowContract::lock`].
/// - `locked_at` is set to `env.ledger().timestamp()` at lock time and is never
///   updated for the lifetime of the record.
/// - A partial `release_to_pool` repayment reduces `amount` in place while
///   preserving `locked_at`; the record is only removed when the residual is
///   fully repaid (or on a full release / default); after removal
///   `get_locked` / `get_locked_at` return `0`.
#[contracttype]
#[derive(Clone, Debug)]
pub struct EscrowRecord {
    /// 32-byte invoice identifier scoped to this escrow lock.
    /// Used as the key suffix in [`DataKey::Locked`].
    pub invoice_id: BytesN<32>,
    /// Amount of USDC (in stroops, 7 decimals) held in escrow.
    /// Set from the `amount` argument of [`EscrowContract::lock`].
    pub amount: u128,
    /// Unix timestamp (seconds) recorded when the lock was created.
    /// Used to enforce the minimum lock period (grace period) before
    /// a [`default`](EscrowAction::DefaultHandled) can be triggered.
    pub locked_at: u64,
    /// The invoice issuer address that is authorized to receive released funds.
    /// Set from the `issuer` argument of [`EscrowContract::lock`] and validated
    /// in [`EscrowContract::release_to_issuer`].
    pub issuer: soroban_sdk::Address,
}

/// Snapshot of one invoice's lock state returned by
/// [`EscrowContract::get_locked_batch`] (issue #1294).
///
/// `exists` distinguishes a missing lock from a live record whose amount is
/// zero, so callers can batch-read several invoices without losing the
/// presence signal that [`EscrowContract::has_lock`] exposes one invoice at a
/// time. `amount` and `locked_at` are `0` when `exists` is `false`.
#[contracttype]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockState {
    /// Locked amount in USDC stroops, or `0` when no record exists.
    pub amount: u128,
    /// Unix timestamp recorded at lock time, or `0` when no record exists.
    pub locked_at: u64,
    /// Whether a lock record exists for the requested invoice.
    pub exists: bool,
}

/// Actions that can be recorded in the escrow event history.
///
/// Each variant corresponds to a state transition of an escrow lock.
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EscrowAction {
    /// Funds were locked in escrow against an invoice.
    Locked,
    /// Locked funds were released to the invoice issuer.
    ReleasedToIssuer,
    /// Locked funds were returned to the pool (partial or full repayment).
    ReleasedToPool,
    /// Lock was resolved as a default and funds returned to the pool.
    DefaultHandled,
    /// Stale lock returned to the pool via the permissionless `release_after_timeout`.
    TimeoutReleased,
}

/// An entry in the escrow event history for a given invoice.
///
/// History is stored under [`DataKey::History`] as a `Vec<EscrowEvent>`
/// and is append-only — see [`EscrowContract::append_history`]. Legacy entries
/// without a release sequence remain readable and are returned with sequence
/// `0`. The type remains unchanged for wire/ABI and storage compatibility; see
/// [`EscrowEventV2`] for the versioned entry that also exposes the ledger
/// sequence recorded under [`DataKey::HistoryLedgers`].
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EscrowEvent {
    /// 32-byte invoice identifier this event relates to.
    pub invoice_id: BytesN<32>,
    /// The action that produced this event. See [`EscrowAction`].
    pub action: EscrowAction,
    /// Amount of USDC (in stroops) involved in this action.
    pub amount: u128,
    /// Unix timestamp (seconds) when this event was recorded.
    pub timestamp: u64,
    /// The caller address that triggered this event (for DefaultHandled events).
    pub caller: Option<soroban_sdk::Address>,
    /// One-based sequence of this successful release within the current lock.
    /// Lock entries and legacy history entries use `0`.
    pub sequence: u64,
}

/// The pre-#1203 history layout. Kept for decoding entries already persisted
/// by deployed contracts; new history writes use [`EscrowEvent`].
#[contracttype]
#[derive(Clone, Debug)]
pub(crate) struct LegacyEscrowEvent {
    pub invoice_id: BytesN<32>,
    pub action: EscrowAction,
    pub amount: u128,
    pub timestamp: u64,
    pub caller: Option<soroban_sdk::Address>,
}

/// Versioned escrow history entry that includes the ledger sequence at which
/// the action was recorded (#1295).
///
/// Returned by [`crate::EscrowContract::get_history_v2`] and
/// [`crate::EscrowContract::get_history_page_v2`]. Multiple escrow actions executed
/// within the same ledger or across ledgers with identical timestamps can be
/// ordered deterministically by combining append position with
/// `ledger_sequence`.
///
/// Legacy history entries written before [`DataKey::HistoryLedgers`] existed
/// continue to decode cleanly with `ledger_sequence == 0`.
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EscrowEventV2 {
    /// 32-byte invoice identifier this event relates to.
    pub invoice_id: BytesN<32>,
    /// The action that produced this event. See [`EscrowAction`].
    pub action: EscrowAction,
    /// Amount of USDC (in stroops) involved in this action.
    pub amount: u128,
    /// Unix timestamp (seconds) when this event was recorded.
    pub timestamp: u64,
    /// Ledger sequence (`env.ledger().sequence()`) when this event was
    /// recorded, or `0` for legacy entries created before #1295.
    pub ledger_sequence: u32,
    /// The caller address that triggered this event (for DefaultHandled events).
    pub caller: Option<soroban_sdk::Address>,
}

/// Storage keys used by the escrow contract.
///
/// Instance keys (no parameter) are stored with
/// [`env.storage().instance().set()`](soroban_sdk::storage::InstanceAccessor::set)
/// and are managed under the instance TTL. Persistent keys (`Locked`, `History`)
/// are stored with
/// [`env.storage().persistent().set()`](soroban_sdk::storage::PersistentAccessor::set)
/// and their TTL is explicitly extended on every write.
#[contracttype]
#[derive(Clone, Debug)]
pub enum DataKey {
    /// Admin address authorised to trigger default resolution.
    Admin,
    /// Address of the pool contract that can lock / release / default escrow.
    PoolContract,
    /// Address of the USDC token contract held in escrow.
    UsdcAsset,
    /// Active escrow lock for a given invoice. The inner `BytesN<32>` is the
    /// invoice ID. Value type: [`EscrowRecord`].
    Locked(BytesN<32>),
    /// Event history for a given invoice. The inner `BytesN<32>` is the
    /// invoice ID. Value type: `Vec<EscrowEvent>`.
    History(BytesN<32>),
    /// Seconds after `locked_at` before `release_after_timeout` may return a
    /// still-locked record to the pool. Instance key; value type: `u64`.
    TimeoutWindow,
    /// Evidence that the locked principal for a given invoice was released to
    /// the issuer at funding time (issue #819). The inner `BytesN<32>` is the
    /// invoice ID. Value type: `u128` (the amount released to the issuer).
    ///
    /// Written by [`EscrowContract::release_to_issuer`] when it removes the
    /// [`DataKey::Locked`] record, and consumed by exactly one subsequent
    /// [`EscrowContract::release_to_pool`] (repayment) call. The pool reads it
    /// via [`EscrowContract::was_released_to_issuer`] in
    /// `PoolContract::handle_default` to tell "principal already paid to the
    /// issuer at funding" (normal) apart from an out-of-band lock removal
    /// (#21 guard).
    ///
    /// **Storage-key layout:** this enum is unnumbered, so each variant's
    /// discriminant is its positional index and that index *is* the on-chain
    /// storage-key encoding. New variants must therefore be **appended at the
    /// end** (this one takes index 6) — inserting one mid-enum would silently
    /// renumber every later variant and orphan the keys already written by
    /// deployed ledgers.
    IssuerReleased(BytesN<32>),
    /// Invoice contract reference pinned by the admin as defense-in-depth for
    /// `release_to_pool` (#997) and recipient validation in `release_to_issuer`.
    /// Instance key; value type: `Address`.
    ///
    /// Written by [`EscrowContract::set_invoice_contract`] (admin-authenticated)
    /// as the required post-construction configuration step or migration path. `release_to_pool` still resolves the invoice contract
    /// it authorizes from the pool's `get_invoice_contract` view (#820), but when a pin
    /// is stored here that resolved address must equal the pin or the call is
    /// rejected with [`EscrowError::InvalidConfig`](crate::EscrowError::InvalidConfig) —
    /// so a pool whose invoice-contract configuration drifted from the
    /// escrow admin's pin cannot silently redirect repayments.
    ///
    /// **Storage-key layout:** appended at the end of the unnumbered enum
    /// (index 7) — see the note on [`DataKey::IssuerReleased`].
    InvoiceContract,
    /// Ledger sequence in which the lock for a given invoice was created.
    /// The inner `BytesN<32>` is the invoice ID. Value type: `u64`.
    ///
    /// Written by [`EscrowContract::lock`] and removed when the lock record is
    /// removed. Records created before this key existed have no entry, so
    /// [`EscrowContract::get_locked_ledger`] returns `0` to mean "unknown".
    /// A partial `release_to_pool` preserves both the lock and this key.
    ///
    /// **Storage-key layout:** appended at the end of the unnumbered enum
    /// (index 8) — see the note on [`DataKey::IssuerReleased`].
    LockedLedger(BytesN<32>),
    /// Minimum seconds before default handling. Instance key with a u64 value
    /// (index 9).
    MinLockSeconds,
    /// One-based successful-release counter for the current/most recent lock.
    /// The invoice ID is the suffix. Value type: `u64` (index 10). This key is
    /// intentionally appended to preserve the positional encoding of existing
    /// `DataKey` variants.
    ReleaseSequence(BytesN<32>),
    /// Minimum amount accepted by future `lock` calls (#1297). Instance key;
    /// value type: `u128` (index 11). Absent means `0`. This key is
    /// intentionally appended to preserve the positional encoding of existing
    /// `DataKey` variants.
    MinLockAmount,
    /// Recipient of the most recent successful release/default for an invoice
    /// (#1296). The invoice ID is the suffix. Value type: `Address` (index 12).
    /// This key is intentionally appended to preserve the positional encoding
    /// of existing `DataKey` variants.
    LastReleaseRecipient(BytesN<32>),
    /// Ledger sequence recorded for each entry in [`DataKey::History`] (#1295).
    /// The inner `BytesN<32>` is the invoice ID. Value type: `Vec<u32>`.
    ///
    /// Stored alongside [`DataKey::History`] rather than adding a field to
    /// [`EscrowEvent`] so deployed `Vec<EscrowEvent>` entries remain decodable
    /// without migration and existing `get_history` / `get_history_page`
    /// consumers keep their wire layout.
    ///
    /// Index `i` holds the `env.ledger().sequence()` (`u32`) at which
    /// `History[i]` was appended. Entries written before this key existed have
    /// no sequence and report `0` ("unknown") through
    /// [`crate::EscrowContract::get_history_v2`] and
    /// [`crate::EscrowContract::get_history_page_v2`]. When a new entry is appended to
    /// an invoice with legacy history, missing prefix slots are padded with `0`
    /// before pushing the new ledger sequence so indices remain aligned.
    ///
    /// **Storage-key layout:** appended at the end of the unnumbered enum
    /// (index 13) — see the note on [`DataKey::IssuerReleased`].
    HistoryLedgers(BytesN<32>),
}

/// Which escrow write entry points an address may call under the current
/// configuration, returned by
/// [`EscrowContract::get_release_authorization`](crate::EscrowContract::get_release_authorization)
/// (issue #1198).
///
/// Each action flag is `true` only when the address passes that entry
/// point's caller rule **and** the contract is not paused. Conditions that
/// depend on a particular invoice rather than on the caller are not
/// evaluated: whether a lock or issuer-release marker exists, the recorded
/// issuer, the default grace period and the timeout deadline.
///
/// This is a preview only. It never replaces authorization: every write still
/// runs its own `require_auth` and checks, whatever this struct reported.
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAuthorization {
    /// `true` while the emergency pause is engaged. Every action below then
    /// reverts with `ContractPaused`, so all action flags are `false`.
    pub paused: bool,
    /// `lock`: the configured pool contract.
    pub lock: bool,
    /// `release_to_issuer`: the configured pool contract.
    pub release_to_issuer: bool,
    /// `release_to_pool`: the invoice contract reported by the pool's
    /// `get_invoice_contract`, which must also equal the reference pinned with
    /// `set_invoice_contract` when one is set.
    pub release_to_pool: bool,
    /// `handle_default`: the stored admin or the configured pool contract.
    pub handle_default: bool,
    /// `release_after_timeout`: permissionless, so any address.
    pub release_after_timeout: bool,
}

/// Read-only custody coverage preview for one invoice, returned by
/// [`EscrowContract::get_custody_coverage`](crate::EscrowContract::get_custody_coverage)
/// (issue #1298).
///
/// The view compares the amount the contract tracks as locked against the
/// tokens it actually holds, letting an operator decide whether a proposed
/// release can succeed before submitting a transaction. It transfers nothing
/// and writes no storage, so it can be called while the contract is paused.
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustodyCoverage {
    /// Amount tracked in the invoice's active [`DataKey::Locked`] record, or
    /// `0` when no lock exists.
    pub tracked_amount: u128,
    /// Actual balance of the configured asset held by the escrow contract, in
    /// stroops. Includes unsolicited transfers and residual dust, so it may
    /// exceed the sum of tracked locks.
    pub token_balance: i128,
    /// `true` when an active lock exists and `token_balance` covers
    /// `tracked_amount`; `false` otherwise (including when there is no lock).
    pub can_release: bool,
}
