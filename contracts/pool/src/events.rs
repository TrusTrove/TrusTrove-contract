// soroban-sdk >= 22 deprecates `Events::publish` in favour of the
// `#[contractevent]` macro. The topic tuples below are the documented
// on-wire event format (see docs/EVENTS.md) and consumers index them
// positionally; migrating them is a schema change, not an SDK repair,
// so it is deliberately out of scope for the #826 upgrade.
#![allow(deprecated)]
use soroban_sdk::{Address, BytesN, Env, Symbol};

/// Emitted by `upgrade` when the pool contract WASM bytecode is updated.
pub fn upgraded(env: &Env, wasm_hash: &BytesN<32>) {
    env.events()
        .publish((Symbol::new(env, "upgraded"), wasm_hash.clone()), ());
}

/// Emitted by `__constructor` when the pool contract is deployed and initialized.
pub fn pool_initialized(
    env: &Env,
    admin: &Address,
    invoice_contract: &Address,
    escrow_contract: &Address,
    usdc_asset: &Address,
) {
    env.events().publish(
        (
            Symbol::new(env, "pool_initialized"),
            admin.clone(),
            invoice_contract.clone(),
            escrow_contract.clone(),
            usdc_asset.clone(),
        ),
        (),
    );
}

/// Emitted by `deposit` when an LP deposits USDC and receives pool shares.
pub fn lp_deposited(env: &Env, lp: &Address, usdc_amount: u128, shares_issued: u128) {
    env.events().publish(
        (Symbol::new(env, "lp_deposited"), lp.clone()),
        (usdc_amount, shares_issued),
    );
}

/// Emitted by `deposit_for`, identifying both the `payer` whose tokens were
/// taken and the `lp` that received the shares (#1281). Emitted alongside
/// `lp_deposited`, not instead of it.
pub fn lp_deposited_for(
    env: &Env,
    payer: &Address,
    lp: &Address,
    usdc_amount: u128,
    shares_issued: u128,
) {
    env.events().publish(
        (
            Symbol::new(env, "lp_deposited_for"),
            payer.clone(),
            lp.clone(),
        ),
        (usdc_amount, shares_issued),
    );
}

/// Emitted by `deposit`, `deposit_for` and `withdraw` after a successful LP action, carrying
/// the LP's post-operation share balance, tracked principal and ledger time so
/// indexers have an authoritative position checkpoint (issue #1292). Failed
/// calls revert and therefore emit nothing.
pub fn lp_position_checkpoint(
    env: &Env,
    lp: &Address,
    resulting_shares: u128,
    principal: u128,
    ledger_time: u64,
) {
    env.events().publish(
        (Symbol::new(env, "lp_position_checkpoint"), lp.clone()),
        (resulting_shares, principal, ledger_time),
    );
}

/// Emitted by `withdraw` when an LP redeems pool shares for USDC.
pub fn lp_withdrawn(env: &Env, lp: &Address, usdc_amount: u128, shares_burned: u128) {
    env.events().publish(
        (Symbol::new(env, "lp_withdrawn"), lp.clone()),
        (usdc_amount, shares_burned),
    );
}

/// Emitted by both SEP-41 share-movement entry points — `transfer` and
/// `transfer_from` — using the standard `transfer(from, to, amount)` data
/// shape, so generic token indexers can watch share movements the same way
/// they watch any SEP-41 token.
pub fn shares_transferred(env: &Env, from: &Address, to: &Address, amount: i128) {
    env.events().publish(
        (Symbol::new(env, "transfer"), from.clone()),
        (to.clone(), amount),
    );
}

/// Emitted by `fund_invoice` when the pool funds an invoice.
pub fn invoice_funded(env: &Env, invoice_id: &BytesN<32>, funded_amount: u128) {
    env.events().publish(
        (Symbol::new(env, "invoice_funded"), invoice_id.clone()),
        funded_amount,
    );
}

/// Emitted by `settle_repayment` during repayment processing (`receive_repayment`
/// and `receive_repayment_with_refund`). Topics index the event name and the
/// repaid `invoice_id`. Data payload is a 3-tuple `(amount, lp_yield, protocol_cut)`:
/// - `amount`: Total repaid face value / payment amount in USDC stroops.
/// - `lp_yield`: Yield distributed to liquidity providers (`TotalDeposits` and `TotalYieldDistributed`).
/// - `protocol_cut`: Treasury cut routed to the protocol fee recipient (0 if fee is disabled).
///
/// Note: Defaults do NOT emit this event; `handle_default` emits `invoice_defaulted` instead.
pub fn repayment_received(
    env: &Env,
    invoice_id: &BytesN<32>,
    amount: u128,
    lp_yield: u128,
    protocol_cut: u128,
) {
    env.events().publish(
        (Symbol::new(env, "repayment_received"), invoice_id.clone()),
        (amount, lp_yield, protocol_cut),
    );
}

/// Emitted by `settle_repayment` when realised yield changes the LP share
/// price (issue #1171). Topics index the event name and repaid `invoice_id`;
/// the data payload is `(old_price, new_price)`, both scaled by
/// `SHARE_PRICE_SCALE` (1e18) so 1.0 is `1_000_000_000_000_000_000`.
///
/// Emitted only on a successful repayment whose LP yield slice is non-zero:
/// failed settlements revert entirely, and exact-funded/fully-refunded
/// repayments leave the share price unchanged and emit nothing.
pub fn share_price_updated(env: &Env, invoice_id: &BytesN<32>, old_price: u128, new_price: u128) {
    env.events().publish(
        (Symbol::new(env, "share_price_updated"), invoice_id.clone()),
        (old_price, new_price),
    );
}

/// Emitted by `handle_default` when an invoice defaults. Topics index the event name
/// and the defaulted `invoice_id`. Data payload is `loss_amount`: the defaulted
/// funded principal in USDC stroops.
///
/// Note that this payload represents the invoice's defaulted funded principal and
/// is not necessarily an LP capital loss:
/// - **Unrecoverable Loss Path (`escrow_released == false`):** When the principal
///   had already been released to the issuer at funding time, escrow recovers nothing
///   on default. `TotalDeposits` shrinks by `loss_amount` so LPs absorb the loss as a
///   lower share price.
/// - **Recovered Principal Path (`escrow_released == true`):** When escrow still held
///   and returned the principal (e.g. pre-#819 locks or unreleased escrow), `TotalDeposits`
///   is deliberately left unchanged to preserve LP capital and share value (issue #439),
///   while the event still emits the defaulted funded principal.
pub fn invoice_defaulted(env: &Env, invoice_id: &BytesN<32>, loss_amount: u128) {
    env.events().publish(
        (Symbol::new(env, "invoice_defaulted"), invoice_id.clone()),
        loss_amount,
    );
}

/// Emitted by `set_max_utilization` when the admin updates the pool utilization cap.
///
/// Topic: `max_utilization_updated`; data: `(old_cap_bps, new_cap_bps)`.
/// Emitted whenever a successful pool operation changes utilization
/// (deposit, withdrawal, funding, repayment, or default). Topics index the
/// event name; the data payload is `(old_bps, new_bps)` so an indexer can
/// follow utilization without recomputing it from other events (issue #1290).
///
/// Only emitted when the value actually changes; rejected calls revert
/// entirely and emit nothing.
pub fn utilization_updated(env: &Env, old_bps: u32, new_bps: u32) {
    env.events().publish(
        (Symbol::new(env, "utilization_updated"),),
        (old_bps, new_bps),
    );
}

/// Emitted by `set_min_fund_principal` when the minimum funding policy
/// changes (issue #1293). Data payload is `(old_min, new_min)` in
/// funding-asset base units.
pub fn min_fund_principal_updated(env: &Env, old_min: u128, new_min: u128) {
    env.events().publish(
        (Symbol::new(env, "min_fund_principal_updated"),),
        (old_min, new_min),
    );
}

pub fn max_utilization_updated(env: &Env, old_cap_bps: u32, new_cap_bps: u32) {
    env.events().publish(
        (Symbol::new(env, "max_utilization_updated"),),
        (old_cap_bps, new_cap_bps),
    );
}

/// Emitted by `transfer_ownership` when the pool admin role is transferred.
pub fn ownership_transferred(env: &Env, old_admin: &Address, new_admin: &Address) {
    env.events().publish(
        (Symbol::new(env, "ownership_transferred"), old_admin.clone()),
        new_admin.clone(),
    );
}

/// Emitted by `pause` when the emergency circuit breaker is engaged. `admin` is
/// the address that authorized the pause, indexed so indexers can track who
/// flipped the breaker.
pub fn paused(env: &Env, admin: &Address) {
    env.events()
        .publish((Symbol::new(env, "paused"), admin.clone()), ());
}

/// Emitted by `unpause` when the emergency circuit breaker is disengaged.
pub fn unpaused(env: &Env, admin: &Address) {
    env.events()
        .publish((Symbol::new(env, "unpaused"), admin.clone()), ());
}

/// Emitted by `set_protocol_fee` when the admin updates the protocol fee rate or treasury.
pub fn protocol_fee_updated(env: &Env, old_fee_bps: u32, new_fee_bps: u32, treasury: &Address) {
    env.events().publish(
        (Symbol::new(env, "protocol_fee_updated"),),
        (old_fee_bps, new_fee_bps, treasury.clone()),
    );
}

/// Emitted by `approve` whenever an LP's spending grant changes, so a spender
/// (and any indexer watching LP positions) can observe pre-authorized share
/// movement without polling `allowance`. `amount` is the new total grant, not a
/// delta, matching SEP-41's `approve` semantics.
pub fn allowance_approved(
    env: &Env,
    from: &Address,
    spender: &Address,
    amount: i128,
    expiration_ledger: u32,
) {
    env.events().publish(
        (Symbol::new(env, "allowance_approved"), from.clone()),
        (spender.clone(), amount, expiration_ledger),
    );
}

/// Emitted by `set_min_discount` when the admin changes the pool's minimum
/// discount floor (issue #829), mirroring `protocol_fee_updated`: the old
/// value is included so an indexer can report what changed rather than only
/// what it changed to. A rejected change emits nothing.
pub fn min_discount_updated(env: &Env, old_min_bps: u32, new_min_bps: u32) {
    env.events().publish(
        (Symbol::new(env, "min_discount_updated"),),
        (old_min_bps, new_min_bps),
    );
}

/// Emitted by `set_max_loss_threshold` when the admin changes the optional
/// realised-loss threshold that gates new funding (issue #1289). `None`
/// disables the check; a rejected change emits nothing.
pub fn max_loss_threshold_updated(
    env: &Env,
    old_threshold_bps: Option<u32>,
    new_threshold_bps: Option<u32>,
) {
    env.events().publish(
        (Symbol::new(env, "max_loss_threshold_updated"),),
        (old_threshold_bps, new_threshold_bps),
    );
}

/// Emitted by `reconcile_donation` when unsolicited funding-asset tokens held
/// by the pool are recognised as a donation to existing LPs (issue #1291).
/// `donated` is the surplus reconciled and `total_deposits` is the resulting
/// recorded deposit total. No shares are minted.
pub fn donation_reconciled(env: &Env, donated: u128, total_deposits: u128) {
    env.events().publish(
        (Symbol::new(env, "donation_reconciled"),),
        (donated, total_deposits),
    );
}

/// Emitted by `set_max_time_to_maturity` when the admin changes the maximum
/// remaining time to maturity accepted for newly funded invoices (issue
/// #1184). Like `min_discount_updated`, it carries the old value as well as
/// the new one; `0` means unrestricted. A rejected change emits nothing.
pub fn max_maturity_updated(env: &Env, old_max_seconds: u64, new_max_seconds: u64) {
    env.events().publish(
        (Symbol::new(env, "max_maturity_updated"),),
        (old_max_seconds, new_max_seconds),
    );
}

/// Emitted by `set_min_time_to_maturity` when the admin changes the minimum
/// remaining time to maturity accepted for newly funded invoices (issue
/// #1183). Carries both the old and new values; `0` means unrestricted. A
/// rejected change emits nothing.
pub fn min_maturity_updated(env: &Env, old_min_seconds: u64, new_min_seconds: u64) {
    env.events().publish(
        (Symbol::new(env, "min_maturity_updated"),),
        (old_min_seconds, new_min_seconds),
    );
}

/// Emitted by `set_max_invoice_exposure` when the admin changes the maximum
/// percentage of pool deposits (in basis points) a single newly funded invoice
/// may consume (issue #1180). Carries both the old and new values; `0` means
/// unrestricted. A rejected change emits nothing.
pub fn max_invoice_exposure_updated(env: &Env, old_max_bps: u32, new_max_bps: u32) {
    env.events().publish(
        (Symbol::new(env, "max_invoice_exposure_updated"),),
        (old_max_bps, new_max_bps),
    );
}
