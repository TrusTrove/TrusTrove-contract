//! Pool contract data types.
//!
//! # Basis points (bps)
//!
//! Ratios in this module use basis-point (bps) scaling, where `10_000` bps
//! equals `100%` and `1` bp equals `0.01%`. For example, a
//! `utilization_rate_bps` value of `7500` represents a utilization of `75%`.

use soroban_sdk::{contracttype, Address, BytesN, Vec};

/// Aggregate, pool-wide accounting snapshot returned by `get_pool_stats`.
#[contracttype]
#[derive(Clone, Debug)]
pub struct PoolStats {
    /// Total USDC principal currently held by the pool, in stroops
    /// (1 USDC = 10_000_000 stroops). Grows when LPs deposit or when yield
    /// is distributed back into the pool, and shrinks on LP withdrawals and
    /// invoice funding.
    pub total_deposits: u128,
    /// Total USDC (in stroops) currently deployed to fund outstanding
    /// invoices. Increases on `fund_invoice` and decreases on repayment.
    pub total_funded: u128,
    /// USDC (in stroops) available for new invoice funding or LP
    /// withdrawals. Equal to `total_deposits - total_funded`.
    pub available_liquidity: u128,
    /// Current pool utilization, expressed in basis points
    /// (`0` = 0%, `10_000` = 100%). Computed as
    /// `total_funded * 10_000 / total_deposits`.
    pub utilization_rate_bps: u32,
    /// Cumulative USDC (in stroops) of yield that has been distributed to
    /// the pool from repaid invoices over the pool's lifetime.
    pub total_yield_distributed: u128,
    /// Cumulative USDC principal (in stroops) written off when funded
    /// invoices default. This is lifetime accounting and is not reduced by
    /// later deposits.
    pub total_loss_realised: u128,
    /// Number of invoices currently funded and awaiting repayment.
    pub active_invoice_count: u32,
    /// Total supply of LP shares outstanding. Individual LP ownership of
    /// the pool is `lp_shares / total_shares`.
    pub total_shares: u128,
    /// Maximum utilization the pool will allow before rejecting new
    /// invoice funding, in basis points (see module docs).
    pub max_utilization_bps: u32,
}

/// Per-LP position snapshot returned by `get_lp_position`.
#[contracttype]
#[derive(Clone, Debug)]
pub struct LPPosition {
    /// LP share balance owned by this liquidity provider. Ownership of the
    /// pool is `shares / PoolStats::total_shares`.
    pub shares: u128,
    /// Current redemption value of `shares` in USDC stroops, computed as
    /// `shares * total_deposits / total_shares` at query time. Includes
    /// principal plus the LP's proportional share of undistributed yield.
    pub usdc_value: u128,
    /// Cumulative USDC yield (in stroops) realised by this LP across all
    /// prior withdrawals and deposit cycles. Only updated on withdraw, when
    /// the redeemed amount exceeds the LP's tracked principal portion;
    /// unrealised yield still sitting in `usdc_value` is not counted here.
    /// Unlike `deposit_count`, this is not reset on full withdrawal (#977).
    pub yield_earned: u128,
    /// Number of successful deposits in the LP's *current* cycle. Reset to
    /// `0` (key removed) on full withdrawal, so the first deposit of a new
    /// cycle reports `1` rather than a lifetime total (#977).
    pub deposit_count: u32,
}

/// Breakdown of a hypothetical LP withdrawal returned by
/// `preview_withdraw_breakdown` (issue #1185).
///
/// The amounts use the same integer rounding and eligibility checks as
/// `withdraw`: `usdc_amount` equals `(shares * total_deposits) / total_shares`
/// truncated toward zero, `principal_amount` equals
/// `(shares * lp_initial_deposit) / lp_shares` truncated toward zero, and
/// `yield_amount` is `usdc_amount - principal_amount` (saturating at zero).
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WithdrawalPreview {
    /// Total funding-asset amount the LP would receive for `shares`.
    pub usdc_amount: u128,
    /// Portion of `usdc_amount` that returns the LP's tracked principal.
    pub principal_amount: u128,
    /// Portion of `usdc_amount` attributed to yield.
    pub yield_amount: u128,
}

/// SEP-41 share allowance granted by an LP to a spender.
#[contracttype]
#[derive(Clone, Debug)]
pub struct ShareAllowance {
    /// Number of shares the spender may still move, stored as `i128` because
    /// SEP-41's `approve`/`allowance` interface is signed. Never negative.
    pub amount: i128,
    /// Last ledger sequence at which this grant is still live. Reads at or
    /// above this sequence see `amount`; later sequences see `0`.
    pub expiration_ledger: u32,
}

#[contracttype]
#[derive(Clone, Debug)]
pub enum DataKey {
    Admin,
    InvoiceContract,
    EscrowContract,
    FundingAsset,
    TotalShares,
    TotalDeposits,
    TotalFunded,
    TotalYieldDistributed,
    TotalLossRealised,
    ActiveInvoiceCount,
    LPShares(Address),
    LPDepositCount(Address),
    LPYieldEarned(Address),
    LPInitialDeposit(Address),
    FundedInvoice(BytesN<32>),
    MaxUtilizationBps,
    FeeBps,
    TreasuryAddress,
    // RegistryContract intentionally last to avoid changing enum discriminants
    // for already-deployed contract storage keys. New variants must keep
    // being appended after it, in the same spirit, rather than inserted
    // earlier.
    RegistryContract,
    /// Stored protocol fee basis points (defaults to 0 bps).
    ProtocolFeeBps,
    /// Admin-configured minimum initial deposit floor for this instance, set
    /// at `initialize` time. See `DEFAULT_MIN_INITIAL_DEPOSIT` for the
    /// fallback used by pre-migration instances.
    MinInitialDeposit,
    /// SEP-41 allowance from one LP to a spender, holding a `ShareAllowance`.
    /// Persistent (not instance) storage: an allowance is per-address-pair
    /// state like `LPShares`, not config that belongs on the instance
    /// footprint.
    Allowance(Address, Address),
    /// SEP-41 `name()` of this instance's share token, written at `initialize`.
    ShareName,
    /// SEP-41 `symbol()` of this instance's share token, written at `initialize`.
    ShareSymbol,
    /// SEP-41 `decimals()` of this instance's share token, written at
    /// `initialize`. Per-instance rather than a constant because
    /// `docs/SEP41_DESIGN.md` requires shares to carry the funding asset's
    /// decimals, and under the factory model each instance has its own.
    ShareDecimals,
    /// Admin-configured minimum invoice discount floor (yield floor), in
    /// basis points, enforced by `fund_invoice` (issue #829). Defaults to `0`
    /// — no floor — so behavior is unchanged until an admin opts in.
    /// Appended after `ShareDecimals`, per the comment above
    /// `RegistryContract`: new variants must keep being appended so existing
    /// storage keys are never re-encoded.
    MinDiscountBps,
    /// Canonical buyer of a funded invoice, snapshotted from the invoice
    /// contract's `get_funding_context` at funding time and removed together
    /// with the `FundedInvoice` entry. `receive_repayment_with_refund`
    /// verifies its refund destination against this record (#969): during
    /// settlement the invoice contract is the active caller, so Soroban's
    /// no-re-entry rule forbids reading `get_buyer` at that point.
    /// Appended after `MinDiscountBps` to keep existing discriminants stable.
    FundedInvoiceBuyer(BytesN<32>),
    /// Admin-configured maximum remaining time to maturity, in seconds, that
    /// an invoice may have when `fund_invoice` funds it (issue #1184).
    /// `0` (the default when never set) means unrestricted. Appended after
    /// `FundedInvoiceBuyer` to keep existing discriminants stable.
    MaxTimeToMaturity,
    /// Lifetime principal successfully deployed by this pool. Never decremented
    /// on repayment or default; used as the realized-loss ratio denominator.
    /// Appended to preserve existing key encoding.
    CumulativeFunded,
    /// Lifetime gross USDC (funding-asset base units) deposited by LPs across
    /// all successful `deposit` calls. Never reduced by withdrawals and stored
    /// in persistent storage so the instance footprint stays unchanged (#1172).
    LifetimeDepositedVolume,
    /// Lifetime gross USDC (funding-asset base units) withdrawn by LPs across
    /// all successful `withdraw` calls. Internal funding transfers do not
    /// touch it, and the counter lives in persistent storage (#1173).
    LifetimeWithdrawnVolume,
    /// Lifetime gross USDC (funding-asset base units) repaid by buyers across
    /// all successful `receive_repayment` / `receive_repayment_with_refund`
    /// calls, before any buyer refund is netted out. Stored in persistent
    /// storage (#1174).
    LifetimeRepaidVolume,
    /// Admin-configured maximum percentage of `TotalDeposits` (in basis points,
    /// where `10_000` = 100%) that a single newly funded invoice may consume
    /// (issue #1180). `0` (the default when never set) means unrestricted.
    /// Appended after `LifetimeRepaidVolume` to keep existing discriminants
    /// stable.
    MaxInvoiceExposureBps,
    /// Admin-configured minimum discounted principal, in funding-asset base
    /// units, that `fund_invoice` will advance (issue #1293). Defaults to `0`
    /// (no floor). Appended after `MaxInvoiceExposureBps` so existing storage
    /// key encodings stay stable.
    MinFundPrincipal,
    /// Optional maximum realised-loss threshold in basis points, compared
    /// against cumulative realised loss over cumulative funded volume before
    /// new funding is allowed (issue #1289). Unset means disabled. Appended
    /// after `MinFundPrincipal` to keep existing discriminants stable.
    MaxLossThresholdBps,
    LifetimeRefundVolume,
    MinRetainedLiquidity,
    LpDepositCap,
    /// Admin-configured per-LP deposit lock period in seconds (issue #1283).
    /// Deposits made before this duration elapses cannot be withdrawn.
    DepositLockPeriod,
    /// Timestamp or ledger timestamp when an LP's active deposit unlocks (issue #1283).
    LPUnlockTime(Address),
    /// Admin-configured minimum remaining time to maturity, in seconds, that
    /// an invoice must have when `fund_invoice` funds it (issue #1183).
    /// `0` (the default when never set) means unrestricted. Appended after
    /// the previously added pool policy keys to keep existing discriminants stable.
    MinTimeToMaturity,
    /// Ledger timestamp at which this pool advanced funds to an invoice
    /// (issue #1186). Written together with `FundedInvoice` and removed when
    /// the active funding record is settled or defaulted. Appended after
    /// `MinTimeToMaturity` to keep existing discriminants stable.
    FundedInvoiceAt(BytesN<32>),
    /// Admin-controlled pause of new funding only (issue #1287). While `true`,
    /// `fund_invoice`, `batch_fund_invoice` and `batch_fund_invoice_tolerant`
    /// reject with `FundingPaused`;
    /// repayment, default resolution, LP deposits and withdrawals are not
    /// affected. Absent (every pool deployed before #1287) means not paused.
    /// Appended last to keep existing discriminants stable.
    FundingPaused,
}

/// Read-only snapshot of a pool's contract references and funding policy,
/// returned by `get_pool_config` (issue #1188).
///
/// Every value is read from the existing instance-storage keys; nothing about
/// the storage layout changes. Policy values that an older instance may not
/// have stored are reported with the same fallback the write paths apply, so
/// the snapshot always describes the configuration actually in force.
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolConfig {
    /// Admin address authorised for upgrades, pausing and policy changes.
    pub admin: Address,
    /// Token contract this pool accepts as LP deposits and uses to fund
    /// invoices (same value as `get_funding_asset`).
    pub funding_asset: Address,
    /// Invoice contract the pool funds and receives repayments from.
    pub invoice_contract: Address,
    /// Escrow contract the pool locks and releases funded principal through.
    pub escrow_contract: Address,
    /// Registry contract `fund_invoice` re-verifies issuers and buyers against.
    pub registry_contract: Address,
    /// Address that receives the protocol fee cut on repayment, or `None` when
    /// no treasury is stored, in which case no fee is transferred out.
    pub treasury: Option<Address>,
    /// Utilization cap in basis points above which `fund_invoice` rejects new
    /// funding. Falls back to `DEFAULT_MAX_UTILIZATION_BPS` when unset.
    pub max_utilization_bps: u32,
    /// Protocol fee taken from repayment yield, in basis points. Falls back to
    /// `0` when unset.
    pub protocol_fee_bps: u32,
    /// Minimum invoice discount (yield floor) `fund_invoice` enforces, in
    /// basis points. Falls back to `0` (no floor) when unset.
    pub min_discount_bps: u32,
    /// Smallest first deposit accepted into an empty pool, in funding-asset
    /// base units. Falls back to `DEFAULT_MIN_INITIAL_DEPOSIT` when unset.
    pub min_initial_deposit: u128,
    /// Maximum number of invoices accepted by one `batch_fund_invoice` call
    /// (`MAX_BATCH_SIZE`).
    pub max_batch_size: u32,
    /// Maximum realised-loss threshold in basis points enforced before new
    /// funding, or `None` when unset (no threshold, issue #1289).
    pub max_loss_threshold_bps: Option<u32>,
}

/// Read-only asset balance reconciliation snapshot returned by
/// `get_asset_balance_reconciliation` (issue #1288).
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetBalanceReconciliation {
    /// Recorded available liquidity (`TotalDeposits - TotalFunded`) in
    /// funding-asset base units.
    pub recorded_available_liquidity: u128,
    /// Actual funding-asset balance held by the pool contract.
    pub actual_token_balance: u128,
    /// `actual_token_balance - recorded_available_liquidity`, negative when
    /// the pool holds less than its books report.
    pub signed_difference: i128,
}

/// Canonical XDR payload hashed by `get_pool_state_hash`.
///
/// The snapshot includes the public aggregate statistics and configuration,
/// plus counters and immutable token metadata not currently represented in
/// those views. Its field order is part of the hash format; append new
/// fields rather than reordering existing ones.
#[contracttype]
#[derive(Clone, Debug)]
pub struct PoolStateSnapshot {
    /// Aggregate pool statistics.
    pub stats: PoolStats,
    /// Contract references and funding policy.
    pub config: PoolConfig,
    /// Maximum remaining invoice maturity accepted for funding.
    pub max_time_to_maturity: u64,
    /// SEP-41 share token name.
    pub share_name: soroban_sdk::String,
    /// SEP-41 share token symbol.
    pub share_symbol: soroban_sdk::String,
    /// SEP-41 share token decimal precision.
    pub share_decimals: u32,
    /// Lifetime principal funded, including principal already repaid/defaulted.
    pub cumulative_funded: u128,
    /// Lifetime gross LP deposits.
    pub lifetime_deposited_volume: u128,
    /// Lifetime gross LP withdrawals.
    pub lifetime_withdrawn_volume: u128,
    /// Lifetime gross repayments.
    pub lifetime_repaid_volume: u128,
}

/// Why a listed invoice would currently be rejected by `fund_invoice`.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FundingRejectionReason {
    ContractPaused,
    AlreadyFunded,
    InvoiceNotListed,
    IssuerNotVerified,
    BuyerNotVerified,
    AssetMismatch,
    InvalidAmount,
    DiscountBelowMinimum,
    MaturityTooLong,
    InsufficientLiquidity,
    UtilizationCapExceeded,
    /// Cumulative realised loss exceeds the admin-configured maximum loss
    /// threshold (issue #1289).
    MaxLossExceeded,
    Overflow,
    UnderMinimumFunding,
    InvoiceExposureLimitExceeded,
    /// The invoice does not exist in the configured invoice contract. Only
    /// returned by `batch_fund_invoice_tolerant`, which skips a missing id
    /// instead of reverting the whole batch.
    InvoiceNotFound,
    /// New funding is paused by the admin (`pause_funding`, issue #1287).
    /// Appended so existing discriminants stay stable.
    FundingPaused,
}

/// Read-only snapshot of an invoice's current funding eligibility.
#[contracttype]
#[derive(Clone, Debug)]
pub struct FundingEligibility {
    /// Invoice status discriminant; `1` means `Listed`.
    pub invoice_status: u32,
    /// Whether the invoice funding asset matches this pool.
    pub funding_asset_matches: bool,
    /// Computed principal in funding-asset base units, or `0` when invalid.
    pub funded_amount: u128,
    /// Pool liquidity currently available for funding.
    pub available_liquidity: u128,
    /// Largest additional principal the pool can fund under current capacity.
    pub max_fundable_amount: u128,
    /// Current utilization in basis points.
    pub utilization_rate_bps: u32,
    /// Configured utilization cap in basis points.
    pub max_utilization_bps: u32,
    /// True when no funding rejection reasons apply.
    pub is_eligible: bool,
    /// Every currently applicable funding rejection reason.
    pub rejection_reasons: Vec<FundingRejectionReason>,
}
