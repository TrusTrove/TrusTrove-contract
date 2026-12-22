// soroban-sdk >= 22 deprecates `Events::publish` in favour of the
// `#[contractevent]` macro. The topic tuples below are the documented
// on-wire event format (see docs/EVENTS.md) and consumers index them
// positionally; migrating them is a schema change, not an SDK repair,
// so it is deliberately out of scope for the #826 upgrade.
#![allow(deprecated)]
use soroban_sdk::{Address, BytesN, Env, String, Symbol};

pub fn invoice_created(
    env: &Env,
    invoice_id: &BytesN<32>,
    issuer: &Address,
    buyer: &Address,
    face_value: u128,
    funding_asset: &Address,
) {
    env.events().publish(
        (
            Symbol::new(env, "invoice_created"),
            invoice_id.clone(),
            issuer.clone(),
            buyer.clone(),
            funding_asset.clone(),
        ),
        face_value,
    );
}

pub fn invoice_listed(env: &Env, invoice_id: &BytesN<32>, discount_bps: u32) {
    env.events().publish(
        (Symbol::new(env, "invoice_listed"), invoice_id.clone()),
        discount_bps,
    );
}

/// Versioned snapshot of the terms accepted at listing (issue #1278), so
/// indexers need no follow-up read. Topics are
/// `(invoice_listing_terms, invoice_id)` and the data is the
/// [`InvoiceListingTerms`](crate::InvoiceListingTerms) struct.
pub fn invoice_listing_terms(env: &Env, terms: &crate::InvoiceListingTerms) {
    env.events().publish(
        (
            Symbol::new(env, "invoice_listing_terms"),
            terms.invoice_id.clone(),
        ),
        terms.clone(),
    );
}

/// Emitted after the buyer acknowledges an invoice before financing listing.
pub fn buyer_listing_acknowledged(env: &Env, invoice_id: &BytesN<32>, buyer: &Address) {
    env.events().publish(
        (
            Symbol::new(env, "buyer_listing_acknowledged"),
            invoice_id.clone(),
            buyer.clone(),
        ),
        (),
    );
}

/// Emitted for each successful lifecycle status transition.
pub fn invoice_status_changed(
    env: &Env,
    invoice_id: &BytesN<32>,
    from: crate::InvoiceStatus,
    to: crate::InvoiceStatus,
    revision: u64,
) {
    env.events().publish(
        (
            Symbol::new(env, "invoice_status_changed"),
            invoice_id.clone(),
        ),
        (from, to, revision),
    );
}

pub fn buyer_acknowledgement_set(env: &Env, required: bool) {
    env.events()
        .publish((Symbol::new(env, "buyer_ack_set"),), required);
}

pub fn invoice_cancelled(env: &Env, invoice_id: &BytesN<32>) {
    env.events().publish(
        (Symbol::new(env, "invoice_cancelled"), invoice_id.clone()),
        (),
    );
}

pub fn upgraded(env: &Env, wasm_hash: &BytesN<32>) {
    env.events()
        .publish((Symbol::new(env, "upgraded"), wasm_hash.clone()), ());
}

pub fn invoice_funded(env: &Env, invoice_id: &BytesN<32>, funded_amount: u128) {
    env.events().publish(
        (Symbol::new(env, "invoice_funded"), invoice_id.clone()),
        funded_amount,
    );
}

pub fn invoice_shipped(env: &Env, invoice_id: &BytesN<32>) {
    env.events().publish(
        (Symbol::new(env, "invoice_shipped"), invoice_id.clone()),
        (),
    );
}

pub fn delivery_confirmed(env: &Env, invoice_id: &BytesN<32>, confirmer: &Address) {
    env.events().publish(
        (
            Symbol::new(env, "delivery_confirmed"),
            invoice_id.clone(),
            confirmer.clone(),
        ),
        (),
    );
}

pub fn both_confirmed(env: &Env, invoice_id: &BytesN<32>) {
    env.events()
        .publish((Symbol::new(env, "both_confirmed"), invoice_id.clone()), ());
}

/// Emitted only when the second valid delivery confirmation closes delivery
/// and advances the invoice to `Confirmed` (issue #1140).
///
/// Topics are `(delivery_confirmation_summary, invoice_id)` and the payload is
/// `(issuer_confirmed, buyer_confirmed, completed_at)`. Both flags are `true`
/// on this event, and `completed_at` is the ledger timestamp of the second
/// confirmation.
pub fn delivery_confirmation_summary(
    env: &Env,
    invoice_id: &BytesN<32>,
    issuer_confirmed: bool,
    buyer_confirmed: bool,
    completed_at: u64,
) {
    env.events().publish(
        (
            Symbol::new(env, "delivery_confirmation_summary"),
            invoice_id.clone(),
        ),
        (issuer_confirmed, buyer_confirmed, completed_at),
    );
}

pub fn invoice_repaid(env: &Env, invoice_id: &BytesN<32>, amount: u128) {
    env.events().publish(
        (Symbol::new(env, "invoice_repaid"), invoice_id.clone()),
        amount,
    );
}

pub fn partial_repayment_received(
    env: &Env,
    invoice_id: &BytesN<32>,
    amount: u128,
    remaining_balance: u128,
) {
    env.events().publish(
        (
            Symbol::new(env, "partial_repayment_received"),
            invoice_id.clone(),
        ),
        (amount, remaining_balance),
    );
}

pub fn invoice_defaulted(env: &Env, invoice_id: &BytesN<32>) {
    env.events().publish(
        (Symbol::new(env, "invoice_defaulted"), invoice_id.clone()),
        (),
    );
}

pub fn invoice_expired(env: &Env, invoice_id: &BytesN<32>) {
    env.events().publish(
        (Symbol::new(env, "invoice_expired"), invoice_id.clone()),
        (),
    );
}

pub fn expiry_window_set(env: &Env, window: u64) {
    env.events()
        .publish((Symbol::new(env, "expiry_window_set"),), window);
}

pub fn default_grace_seconds_set(env: &Env, seconds: u64) {
    env.events()
        .publish((Symbol::new(env, "default_grace_seconds_set"),), seconds);
}

/// Emitted once per `batch_create` call, after the per-invoice
/// `invoice_created` events, summarizing the batch outcome. `created` is the
/// number of invoices persisted; `failed` is the number of rejected entries
/// (always `0` today, because `batch_create` is atomic and reverts the whole
/// batch on the first invalid entry — the field exists so indexers can key off
/// a stable batch summary shape if partial-success semantics are added later).
pub fn batch_invoices_created(env: &Env, created: u32, failed: u32) {
    env.events().publish(
        (Symbol::new(env, "batch_invoices_created"),),
        (created, failed),
    );
}

/// Emitted once per `batch_list_for_financing` call, summarizing the outcome
/// as `(listed, failed)` counts. Unlike `batch_create`, listing is
/// per-entry tolerant: entries that fail validation are reported in the
/// returned failed-list rather than reverting the batch, so this event can
/// legitimately report a non-zero `failed`.
pub fn batch_invoices_listed(env: &Env, listed: u32, failed: u32) {
    env.events().publish(
        (Symbol::new(env, "batch_invoices_listed"),),
        (listed, failed),
    );
}

pub fn ownership_transferred(env: &Env, from: &Address, to: &Address) {
    env.events().publish(
        (
            Symbol::new(env, "ownership_transferred"),
            from.clone(),
            to.clone(),
        ),
        (),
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

pub fn pool_contract_updated(env: &Env, old: &Address, new: &Address) {
    env.events().publish(
        (
            Symbol::new(env, "pool_contract_updated"),
            old.clone(),
            new.clone(),
        ),
        (),
    );
}

pub fn attestation_submitted(
    env: &Env,
    invoice_id: &BytesN<32>,
    agent_id: &Symbol,
    risk_score: u32,
) {
    env.events().publish(
        (
            Symbol::new(env, "attestation_submitted"),
            invoice_id.clone(),
            agent_id.clone(),
        ),
        risk_score,
    );
}

pub fn agent_registry_contract_updated(env: &Env, old: &Address, new: &Address) {
    env.events().publish(
        (
            Symbol::new(env, "agent_registry_contract_updated"),
            old.clone(),
            new.clone(),
        ),
        (),
    );
}

pub fn contract_initialized(env: &Env, admin: &Address, registry_contract: &Address) {
    env.events().publish(
        (
            Symbol::new(env, "contract_initialized"),
            admin.clone(),
            registry_contract.clone(),
        ),
        (),
    );
}

pub fn supported_asset_added(env: &Env, asset: &Address) {
    env.events().publish(
        (Symbol::new(env, "supported_asset_added"), asset.clone()),
        (),
    );
}

pub fn supported_asset_removed(env: &Env, asset: &Address) {
    env.events().publish(
        (Symbol::new(env, "supported_asset_removed"), asset.clone()),
        (),
    );
}

/// Emitted after a successful `set_escrow_contract` update.
///
/// Topics are `(escrow_contract_updated, old_escrow, new_escrow)` and the
/// payload is `()`. On the initial assignment, `old_escrow` is the same as
/// `new_escrow` because event topics cannot encode the absent prior address.
pub fn escrow_contract_updated(env: &Env, old: &Address, new: &Address) {
    env.events().publish(
        (
            Symbol::new(env, "escrow_contract_updated"),
            old.clone(),
            new.clone(),
        ),
        (),
    );
}

pub fn asset_metadata_set(
    env: &Env,
    asset: &Address,
    code: &Option<String>,
    decimals: &Option<u32>,
) {
    env.events().publish(
        (Symbol::new(env, "asset_metadata_set"), asset.clone()),
        (code.clone(), *decimals),
    );
}

/// Emitted when the buyer or issuer attaches a 32-byte proof-of-delivery
/// evidence hash after shipment (issue #1162).
///
/// Topics are `(delivery_evidence_recorded, invoice_id, actor)` and the
/// payload is the evidence hash. Only the hash is published — the underlying
/// delivery documents are never written on-chain.
pub fn delivery_evidence_recorded(
    env: &Env,
    invoice_id: &BytesN<32>,
    actor: &Address,
    evidence_hash: &BytesN<32>,
) {
    env.events().publish(
        (
            Symbol::new(env, "delivery_evidence_recorded"),
            invoice_id.clone(),
            actor.clone(),
        ),
        evidence_hash.clone(),
    );
}

pub fn max_invoice_lifetime_set(env: &Env, lifetime: u64) {
    env.events()
        .publish((Symbol::new(env, "max_invoice_lifetime_set"),), lifetime);
}

/// Emitted when the admin updates the maximum permitted attestation risk score
/// for `list_for_financing` (issue #1265).
pub fn max_listing_risk_score_set(env: &Env, max_risk_score: u32) {
    env.events().publish(
        (Symbol::new(env, "max_listing_risk_score_set"),),
        max_risk_score,
    );
}

/// Emitted when both issuer and buyer mutually extend an invoice's due date
/// (issue #1266).
///
/// Topics are `(due_date_extended, invoice_id)` and the payload is
/// `(old_due_date, new_due_date)`.
pub fn due_date_extended(env: &Env, invoice_id: &BytesN<32>, old_due_date: u64, new_due_date: u64) {
    env.events().publish(
        (Symbol::new(env, "due_date_extended"), invoice_id.clone()),
        (old_due_date, new_due_date),
    );
}

/// Emitted when the admin updates the maximum cumulative due-date extension
/// window (issue #1266).
pub fn max_due_date_extension_set(env: &Env, max_extension: u64) {
    env.events().publish(
        (Symbol::new(env, "max_due_date_extension_set"),),
        max_extension,
    );
}

/// Emitted once after successful full repayment settlement (`repay`, final
/// `repay_partial`, or `repay_early`) so indexers can reconcile gross payment,
/// buyer refund, and net pool receipt from one event (issue #1267).
///
/// Topics are `(repayment_receipt, invoice_id, funding_asset)` and the payload
/// is `(amount_paid, refund_to_buyer, net_pool_receipt, ledger_time)`.
/// Non-final partial installments and failed calls emit nothing.
pub fn repayment_receipt(
    env: &Env,
    invoice_id: &BytesN<32>,
    amount_paid: u128,
    refund_to_buyer: u128,
    net_pool_receipt: u128,
    funding_asset: &Address,
    ledger_time: u64,
) {
    env.events().publish(
        (
            Symbol::new(env, "repayment_receipt"),
            invoice_id.clone(),
            funding_asset.clone(),
        ),
        (amount_paid, refund_to_buyer, net_pool_receipt, ledger_time),
    );
}

/// Emitted when the admin sets the per-issuer cap on nonterminal invoices
/// (issue #1276). `0` means unlimited.
pub fn issuer_invoice_cap_set(env: &Env, cap: u32) {
    env.events()
        .publish((Symbol::new(env, "issuer_invoice_cap_set"),), cap);
}

/// Emitted when the admin sets the per-buyer cap on nonterminal invoices
/// (issue #1277). `0` means unlimited.
pub fn buyer_invoice_cap_set(env: &Env, cap: u32) {
    env.events()
        .publish((Symbol::new(env, "buyer_invoice_cap_set"),), cap);
}
