#![no_std]
// `create_with_po_hash` takes 8 contract arguments (issue #1142); the
// `#[contractimpl]` expansion re-emits the signature as generated code that
// ignores a fn-level allow, so the suppression lives at the crate root.
#![allow(clippy::too_many_arguments)]

use soroban_sdk::{
    contract, contractimpl, contracttype, panic_with_error, token,
    xdr::{FromXdr, ToXdr},
    Address, Bytes, BytesN, Env, IntoVal, Map, String, Symbol, Vec,
};
use trusttrove_pause::{is_paused, require_not_paused, set_paused};

mod constants;
mod errors;
mod events;
mod test;
mod types;

pub use constants::*;
pub use errors::*;
pub use types::*;

/// Upper bound on `Invoice::face_value`, in USDC stroops.
///
/// Chosen so that `face_value * 10_000` (the scaling factor used by
/// downstream discount/utilization math in the pool contract, e.g.
/// `face_value * (10_000 - discount_bps) / 10_000`) can never overflow
/// `u128`, preventing arithmetic overflow in the pool when it consumes
/// this value.
pub const MAX_FACE_VALUE: u128 = u128::MAX / 10_000;

/// Maximum allowed invoice lifetime in seconds.
///
/// This caps `due_date` to `now + MAX_INVOICE_LIFETIME_SECONDS` to reject
/// far-future due dates that are effectively garbage data (e.g., centuries
/// in the future). The value is ~10 years (10 * 365 * 24 * 60 * 60).
pub const MAX_INVOICE_LIFETIME_SECONDS: u64 = 10 * 365 * 24 * 60 * 60;

/// Maximum number of supported funding assets that may be configured concurrently.
pub const MAX_SUPPORTED_ASSETS: u32 = 50;

/// Maximum token decimals allowed in asset metadata.
pub const MAX_ASSET_DECIMALS: u32 = 18;

/// Maximum length of asset code string in asset metadata.
pub const MAX_ASSET_CODE_LEN: u32 = 32;

/// Default delay after an invoice's due date before it can be defaulted.
pub const DEFAULT_GRACE_SECONDS: u64 = 24 * 60 * 60;

/// Maximum listing discount in basis points (`5_000` bps = 50%).
///
/// The inclusive upper bound enforced by
/// [`InvoiceContract::list_for_financing`], the batch listing path, and
/// [`InvoiceContract::get_funding_eligibility`]. A zero discount is rejected
/// separately with [`InvoiceError::InvalidDiscount`]; values above this cap
/// fail with [`InvoiceError::DiscountTooHigh`].
pub const MAX_LISTING_DISCOUNT_BPS: u32 = 5_000;

/// Default listing expiry window in seconds (7 days).
///
/// Returned by [`InvoiceContract::get_expiry_window`] and used by
/// [`InvoiceContract::get_funding_eligibility`] when `DataKey::ExpiryWindow`
/// has never been configured.
pub const DEFAULT_LISTING_EXPIRY_WINDOW_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Default (and maximum valid) attestation risk score permitted by
/// `list_for_financing`, in basis points (`10_000` = 100%, issue #1265).
pub const DEFAULT_MAX_LISTING_RISK_SCORE: u32 = 10_000;

/// Default maximum cumulative due-date extension permitted by
/// `extend_due_date` (90 days in seconds, issue #1266).
pub const DEFAULT_MAX_DUE_DATE_EXTENSION_SECONDS: u64 = 90 * 24 * 60 * 60;

/// Hard upper bound for the admin-configurable due-date extension cap
/// (365 days in seconds, issue #1266).
pub const MAX_DUE_DATE_EXTENSION_SECONDS: u64 = 365 * 24 * 60 * 60;

/// Fixed 32-byte domain separator that Underwrite agents must include in
/// the [`AttestationPayload`] they sign. Binds a signature to this
/// contract's attestation scheme specifically, so it can't be replayed
/// against an unrelated contract or message format.
///
/// v2 of the layout adds the `contract_address`, `network_id` and
/// `valid_until` payload fields (issues #822 / #823): the separator
/// version is bumped so agents and relayers can tell which layout a
/// payload uses, and v1-signed payloads fail the separator check.
/// Per-deployment and per-network binding is enforced on top of this by
/// comparing those payload fields against `env.current_contract_address()`
/// and `env.ledger().network_id()` in `submit_attestation`.
pub const ATTESTATION_DOMAIN_SEPARATOR: [u8; 32] = *b"TrusTrove.InvoiceAttestation.v2_";

/// Maximum number of invoices a single paginated `get_by_*` query may return.
///
/// Pagination exists to keep each read within the Soroban per-transaction
/// CPU/memory budget (issue #71): without a hard cap a caller could pass a
/// huge `page_size` and hydrate the entire index in one call, defeating the
/// point. `50` mirrors the workspace's existing batch ceiling
/// (`batch_register_issuers` caps at 50 entries per call).
///
/// Requests with `page_size > MAX_PAGE_SIZE` panic with
/// [`InvoiceError::InvalidPageSize`].
pub const MAX_PAGE_SIZE: u32 = 50;

/// Maximum number of entries accepted by `batch_create` and
/// `batch_list_for_financing`.
///
/// Mirrors `RegistryContract::batch_register_issuers`'s 50-entry cap. Each
/// `batch_create` entry performs registry verification cross-contract calls,
/// so an unbounded `Vec` would let one transaction exceed the per-call budget.
/// Requests over the cap panic with [`InvoiceError::BatchSizeExceeded`].
pub const MAX_BATCH_SIZE: u32 = 50;

/// All invoice data `PoolContract::fund_invoice` needs, consolidated into a
/// single read.
///
/// Returned by [`InvoiceContract::get_funding_context`]. Before issue #833
/// the pool fetched these six fields through four separate cross-contract
/// calls (`get_funding_terms`, `get_issuer`, `get_buyer`, `get_funding_asset`),
/// each of which loaded and deserialized the whole [`Invoice`] from persistent
/// storage. One call now serves them all.
///
/// `status` is the numeric discriminant (`InvoiceStatus as u32`), matching the
/// tuple element `get_funding_terms` already exposes, so wire-level consumers
/// see identical encodings.
///
/// Defined in `lib.rs` (next to its only producer) rather than `types.rs` to
/// keep this view's storage-layout surface minimal while the setter/index work
/// of issues #832/#914 is in flight on adjacent branches; move it if a later
/// refactor centralizes all wire types.
#[contracttype]
#[derive(Clone, Debug)]
pub struct FundingContext {
    /// Invoice status as its numeric discriminant (`InvoiceStatus as u32`);
    /// `1` means `Listed`.
    pub status: u32,
    /// Face value in USDC stroops, same as [`Invoice::face_value`].
    pub face_value: u128,
    /// Discount in basis points, same as [`Invoice::discount_bps`].
    pub discount_bps: u32,
    /// Issuer address, same as [`Invoice::issuer`].
    pub issuer: Address,
    /// Buyer address, same as [`Invoice::buyer`].
    pub buyer: Address,
    /// Funding asset address, same as [`Invoice::funding_asset`].
    pub funding_asset: Address,
}

fn settlement_summary_from_invoice(env: &Env, invoice: &Invoice) -> SettlementSummary {
    let discount = invoice.face_value.saturating_sub(invoice.funded_amount);
    let (term, elapsed, earned_by_pool, refund_to_buyer) =
        if let Some(funded_at) = invoice.funded_at {
            let as_of = if invoice.status == InvoiceStatus::Repaid {
                invoice
                    .repaid_at
                    .unwrap_or_else(|| env.ledger().timestamp())
            } else {
                env.ledger().timestamp()
            };
            let term = invoice.due_date.saturating_sub(funded_at);
            let elapsed = as_of.saturating_sub(funded_at);
            let earned = if term == 0 || elapsed >= term {
                discount
            } else {
                discount
                    .checked_mul(elapsed as u128)
                    .unwrap_or_else(|| panic_with_error!(env, InvoiceError::MathOverflow))
                    / (term as u128)
            };
            (
                Some(term),
                Some(elapsed),
                Some(earned),
                Some(discount.saturating_sub(earned)),
            )
        } else {
            (None, None, None, None)
        };

    SettlementSummary {
        status: invoice.status,
        face_value: invoice.face_value,
        funded_amount: invoice.funded_amount,
        discount_bps: invoice.discount_bps,
        discount,
        funded_at: invoice.funded_at,
        due_date: invoice.due_date,
        repaid_at: invoice.repaid_at,
        term,
        elapsed,
        earned_by_pool,
        refund_to_buyer,
        repaid_amount: invoice.repaid_amount,
        remaining_balance: invoice.remaining_balance,
    }
}

fn require_valid_attestation(env: &Env, invoice_id: &BytesN<32>) -> Attestation {
    let attestation: Attestation = env
        .storage()
        .persistent()
        .get(&DataKey::Attestation(invoice_id.clone()))
        .unwrap_or_else(|| panic_with_error!(env, InvoiceError::VerificationRequired));
    if env.ledger().timestamp() > attestation.valid_until {
        panic_with_error!(env, InvoiceError::AttestationExpired);
    }
    attestation
}

fn listing_expiry_preview(env: &Env, invoice: &Invoice) -> ListingExpiryPreview {
    let expiry_window = env
        .storage()
        .instance()
        .get(&DataKey::ExpiryWindow)
        .unwrap_or(DEFAULT_LISTING_EXPIRY_WINDOW_SECONDS);
    let listed_at = invoice.listed_at.unwrap_or(0);
    let expiry_timestamp = listed_at
        .checked_add(expiry_window)
        .unwrap_or_else(|| panic_with_error!(env, InvoiceError::MathOverflow));
    ListingExpiryPreview {
        expiry_timestamp,
        is_expired: env.ledger().timestamp() >= expiry_timestamp,
    }
}

#[contract]
pub struct InvoiceContract;

#[contractimpl]
impl InvoiceContract {
    fn save_invoice(env: &Env, inv_key: DataKey, invoice: &Invoice) {
        env.storage().persistent().set(&inv_key, invoice);
        env.storage()
            .persistent()
            .extend_ttl(&inv_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Constructs the invoice contract with admin and registry references.
    ///
    /// Runs atomically at deploy time (Soroban protocol constructor, #827):
    /// there is no window in which the instance exists without its admin and
    /// registry wiring, so no one can front-run initialization.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `admin` - The admin address for this contract.
    /// * `registry_contract` - The deployed registry contract address.
    ///
    /// # Auth
    /// Requires authorization from `admin`.
    ///
    /// # Panics
    /// * `InvoiceError::InvalidConfiguration` if the registry address equals
    ///   the admin or this invoice contract. A panic here aborts the
    ///   deployment transaction, so no partially wired instance is ever
    ///   created.
    ///   `InvoiceError::AlreadyInitialized` is unreachable from this entry
    ///   point (the protocol invokes the constructor exactly once) and is
    ///   kept only for error-code stability.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    ///
    /// # Example
    /// ```ignore
    /// // Deploy-and-construct in a single operation:
    /// // env.register(InvoiceContract, (admin, registry_address))
    /// ```
    pub fn __constructor(env: Env, admin: Address, registry_contract: Address) {
        require_not_paused(&env);
        admin.require_auth();
        Self::assert_valid_wiring_address(&env, &registry_contract, &admin, None, Vec::new(&env));
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::RegistryContract, &registry_contract);
        env.storage().instance().set(&DataKey::Counter, &0u64);
        Self::extend_instance_ttl(&env);
        events::contract_initialized(&env, &admin, &registry_contract);
    }

    /// Returns the stored admin address, or `None` if not initialized.
    ///
    /// Unlike registry, escrow and pool, this view retains `Option<Address>`
    /// for compatibility with the existing invoice ABI and client bindings.
    /// A successfully constructed invoice contract returns `Some(admin)`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `Option<Address>` - The stored admin address if initialized, or `None`.
    ///
    /// # Example
    /// ```ignore
    /// let admin = client.get_admin();
    /// ```
    pub fn get_admin(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::Admin)
    }

    /// Replaces this contract's Wasm with an installed Wasm using the stored admin.
    pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();

        env.deployer()
            .update_current_contract_wasm(new_wasm_hash.clone());
        Self::extend_instance_ttl(&env);
        events::upgraded(&env, &new_wasm_hash);
    }

    /// Returns the stored registry contract address, or `None` if not initialized.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `Option<Address>` - The registry contract address if initialized, or `None`.
    ///
    /// # Example
    /// ```ignore
    /// let registry = client.get_registry_contract();
    /// ```
    pub fn get_registry_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::RegistryContract)
    }

    /// Sets the pool contract address used by this invoice contract.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `pool_contract` - The pool contract address.
    ///
    /// # Auth
    /// Requires authorization from the stored admin address.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the admin is not initialized.
    /// * `InvoiceError::InvalidConfiguration` if the pool address aliases the
    ///   admin, this invoice contract, registry, escrow, or agent registry.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    ///
    /// # Example
    /// ```ignore
    /// client.set_pool_contract(&pool_address);
    /// ```
    pub fn set_pool_contract(env: Env, pool_contract: Address) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();
        let registry: Option<Address> = env.storage().instance().get(&DataKey::RegistryContract);
        let mut other_wired_contracts = Vec::new(&env);
        if let Some(escrow) = env.storage().instance().get(&DataKey::EscrowContract) {
            other_wired_contracts.push_back(escrow);
        }
        if let Some(agent_registry) = env
            .storage()
            .instance()
            .get(&DataKey::AgentRegistryContract)
        {
            other_wired_contracts.push_back(agent_registry);
        }
        Self::assert_valid_wiring_address(
            &env,
            &pool_contract,
            &admin,
            registry,
            other_wired_contracts,
        );
        let old_pool: Option<Address> = env.storage().instance().get(&DataKey::PoolContract);
        env.storage()
            .instance()
            .set(&DataKey::PoolContract, &pool_contract);
        Self::extend_instance_ttl(&env);
        if let Some(old) = old_pool {
            events::pool_contract_updated(&env, &old, &pool_contract);
        } else {
            events::pool_contract_updated(&env, &pool_contract, &pool_contract);
        }
    }

    /// Returns the stored pool contract address, or `None` if not configured.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `Option<Address>` - The pool contract address if configured, or `None`.
    ///
    /// # Example
    /// ```ignore
    /// let pool = client.get_pool_contract();
    /// ```
    pub fn get_pool_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::PoolContract)
    }

    /// Sets the agent-registry contract address used by `submit_attestation`
    /// to look up an attesting agent's signing key.
    ///
    /// The agent-registry contract is deployed from the separate
    /// `underwrite-contract` repo; its address is passed in here once it's
    /// available (see `AGENT_REGISTRY_CONTRACT` in `.env.example`).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `agent_registry_contract` - The deployed agent-registry contract address.
    ///
    /// # Auth
    /// Requires authorization from the stored admin address.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the admin is not initialized.
    /// * `InvoiceError::InvalidConfiguration` if the agent-registry address
    ///   aliases the admin, this invoice contract, registry, pool, or escrow.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    ///
    /// # Example
    /// ```ignore
    /// client.set_agent_registry_contract(&agent_registry_address);
    /// ```
    pub fn set_agent_registry_contract(env: Env, agent_registry_contract: Address) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();
        let registry: Option<Address> = env.storage().instance().get(&DataKey::RegistryContract);
        let mut other_wired_contracts = Vec::new(&env);
        if let Some(pool) = env.storage().instance().get(&DataKey::PoolContract) {
            other_wired_contracts.push_back(pool);
        }
        if let Some(escrow) = env.storage().instance().get(&DataKey::EscrowContract) {
            other_wired_contracts.push_back(escrow);
        }
        Self::assert_valid_wiring_address(
            &env,
            &agent_registry_contract,
            &admin,
            registry,
            other_wired_contracts,
        );
        let old: Option<Address> = env
            .storage()
            .instance()
            .get(&DataKey::AgentRegistryContract);
        env.storage()
            .instance()
            .set(&DataKey::AgentRegistryContract, &agent_registry_contract);
        Self::extend_instance_ttl(&env);
        if let Some(old) = old {
            events::agent_registry_contract_updated(&env, &old, &agent_registry_contract);
        } else {
            events::agent_registry_contract_updated(
                &env,
                &agent_registry_contract,
                &agent_registry_contract,
            );
        }
    }

    /// Returns the stored agent-registry contract address, or `None` if not configured.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `Option<Address>` - The agent-registry contract address if configured, or `None`.
    ///
    /// # Example
    /// ```ignore
    /// let agent_registry = client.get_agent_registry_contract();
    /// ```
    pub fn get_agent_registry_contract(env: Env) -> Option<Address> {
        env.storage()
            .instance()
            .get(&DataKey::AgentRegistryContract)
    }

    /// Sets the escrow contract address used by this invoice contract.
    ///
    /// The escrow address is required so that `repay` and `repay_early` can
    /// route buyer funds through escrow (buyer → escrow → pool) instead of
    /// transferring directly to the pool, which would bypass escrow security.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `escrow_contract` - The escrow contract address.
    ///
    /// # Auth
    /// Requires authorization from the stored admin address.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the admin is not initialized.
    /// * `InvoiceError::InvalidConfiguration` if the escrow address aliases
    ///   the admin, this invoice contract, registry, pool, or agent registry.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    pub fn set_escrow_contract(env: Env, escrow_contract: Address) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();

        let registry: Option<Address> = env.storage().instance().get(&DataKey::RegistryContract);
        let mut other_wired_contracts = Vec::new(&env);
        if let Some(pool) = env.storage().instance().get(&DataKey::PoolContract) {
            other_wired_contracts.push_back(pool);
        }
        if let Some(agent_registry) = env
            .storage()
            .instance()
            .get(&DataKey::AgentRegistryContract)
        {
            other_wired_contracts.push_back(agent_registry);
        }
        Self::assert_valid_wiring_address(
            &env,
            &escrow_contract,
            &admin,
            registry,
            other_wired_contracts,
        );

        let old_escrow: Option<Address> = env.storage().instance().get(&DataKey::EscrowContract);
        // Event topics cannot represent an absent address. For the first
        // assignment, publish the configured address in both address slots.
        let event_old_escrow = old_escrow.as_ref().unwrap_or(&escrow_contract);
        env.storage()
            .instance()
            .set(&DataKey::EscrowContract, &escrow_contract);
        Self::extend_instance_ttl(&env);
        events::escrow_contract_updated(&env, event_old_escrow, &escrow_contract);
    }

    /// Returns the stored escrow contract address, or `None` if not configured.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `Option<Address>` - The escrow contract address if configured, or `None`.
    ///
    /// # Example
    /// ```ignore
    /// let escrow = client.get_escrow_contract();
    /// ```
    pub fn get_escrow_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::EscrowContract)
    }

    /// Adds an asset to the list of supported funding assets.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `asset` - The address of the asset to support.
    ///
    /// # Auth
    /// Requires authorization from the stored admin address.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the admin cannot be found.
    /// Returns the attestation for a given invoice, if one exists.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `Option<Attestation>` - The attestation if one exists, or `None`.
    ///
    /// # Example
    /// ```ignore
    /// let attestation = client.get_attestation(&invoice_id);
    /// ```
    pub fn get_attestation(env: Env, invoice_id: BytesN<32>) -> Option<Attestation> {
        let key = DataKey::Attestation(invoice_id);
        let attestation: Option<Attestation> = env.storage().persistent().get(&key);
        if attestation.is_some() {
            bump_persistent(&env, &key);
        }
        attestation
    }

    /// Returns the age of an invoice's attestation (issue #1158).
    ///
    /// Reports when the attestation was submitted and how much ledger time
    /// has elapsed since then, so funding and risk clients can weigh how
    /// stale an underwriting assessment is without decoding the whole
    /// [`Attestation`].
    ///
    /// This is a pure read: it performs no storage writes, no TTL bumps and
    /// does not change listing eligibility. [`Self::list_for_financing`]
    /// keeps gating on attestation presence and `valid_until` alone — the
    /// age reported here is advisory and never consulted by the contract.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `Some(AttestationAge)` containing `submitted_at` (the ledger
    ///   timestamp recorded by `submit_attestation`) and `age_seconds`, the
    ///   current ledger timestamp minus `submitted_at` (saturating at `0`).
    /// * `None` when the invoice has no attestation. An unknown invoice ID
    ///   therefore also yields `None` rather than an error.
    ///
    /// # Example
    /// ```ignore
    /// if let Some(age) = client.get_attestation_age(&invoice_id) {
    ///     // Reject funding terms backed by a stale assessment client-side.
    ///     if age.age_seconds > 30 * 24 * 60 * 60 { /* ... */ }
    /// }
    /// ```
    pub fn get_attestation_age(env: Env, invoice_id: BytesN<32>) -> Option<AttestationAge> {
        let attestation: Option<Attestation> = env
            .storage()
            .persistent()
            .get(&DataKey::Attestation(invoice_id));
        attestation.map(|stored| AttestationAge {
            submitted_at: stored.submitted_at,
            age_seconds: env.ledger().timestamp().saturating_sub(stored.submitted_at),
        })
    }

    /// Returns the evidence hash for an invoice's attestation, if present.
    ///
    /// Uses the same attestation TTL bump policy as `get_attestation`.
    /// The hash is returned without changing its bytes or interpreting its
    /// off-chain content.
    pub fn get_attestation_evidence_hash(env: Env, invoice_id: BytesN<32>) -> Option<BytesN<32>> {
        Self::get_attestation(env, invoice_id).map(|attestation| attestation.evidence_hash)
    }

    /// Adds an asset to the allow-list of funding assets that `create`
    /// accepts. Adding an already-supported asset is a no-op.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `asset` - The token contract address to allow-list.
    ///
    /// # Auth
    /// Requires authorization from the stored admin address.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the admin has not been initialized.
    /// * `InvoiceError::MathOverflow` if the supported-asset counter is already
    ///   at `u32::MAX`. The asset is not written in that case.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    ///
    /// # Pool Factory Integration
    /// Note that under the `pool_factory` model, a supported asset listed here
    /// should also be registered via `pool_factory::register_asset` (or
    /// `register_existing_pool`). If an invoice is listed in an asset that has
    /// no corresponding pool instance, `fund_invoice` will not be reachable
    /// end-to-end for that invoice.
    ///
    /// # Example
    /// ```ignore
    /// client.add_supported_asset(&usdc);
    /// ```
    pub fn add_supported_asset(env: Env, asset: Address) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();

        let key = DataKey::SupportedAsset(asset.clone());
        if env.storage().persistent().has(&key) {
            // Issue #863: re-adding an already-supported asset re-bumps the
            // marker's liveness, so the admin's repeated write keeps the
            // entry (and thus the `SupportedAssetCount` it backs) alive.
            env.storage()
                .persistent()
                .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
            Self::extend_instance_ttl(&env);
            return;
        }

        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::SupportedAssetCount)
            .unwrap_or(0);
        let next_count = count
            .checked_add(1)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::MathOverflow));
        if next_count > MAX_SUPPORTED_ASSETS {
            panic_with_error!(&env, InvoiceError::InvalidConfiguration);
        }

        let mut list: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::SupportedAssetList)
            .unwrap_or_else(|| Vec::new(&env));
        list.push_back(asset.clone());
        env.storage()
            .instance()
            .set(&DataKey::SupportedAssetList, &list);

        env.storage()
            .instance()
            .set(&DataKey::SupportedAssetCount, &next_count);
        env.storage().persistent().set(&key, &true);
        // Issue #863: without this the marker was left at the default
        // persistence bump, could lapse while `SupportedAssetCount` (an
        // instance entry re-extended by `extend_instance_ttl`) stayed high,
        // and `remove_supported_asset`'s `has()` guard then early-returned
        // forever — leaving the count permanently stale. Mirror the
        // write-time extension used by the #830/#832 paths.
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::extend_instance_ttl(&env);
        events::supported_asset_added(&env, &asset);
    }

    /// Removes an asset from the allow-list of funding assets.
    ///
    /// Removing an asset that is not currently supported is a no-op. Once
    /// removed, new invoices can no longer be created with it, though any
    /// already-funded invoices using it continue unaffected.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `asset` - The token contract address to remove from the allow-list.
    ///
    /// # Auth
    /// Requires authorization from the stored admin address.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the admin has not been initialized.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    ///
    /// # Example
    /// ```ignore
    /// client.remove_supported_asset(&usdc);
    /// ```
    pub fn remove_supported_asset(env: Env, asset: Address) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();

        let key = DataKey::SupportedAsset(asset.clone());
        if !env.storage().persistent().has(&key) {
            return;
        }

        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::SupportedAssetCount)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::SupportedAssetCount, &(count.saturating_sub(1)));
        env.storage().persistent().remove(&key);
        env.storage()
            .persistent()
            .remove(&DataKey::AssetMetadata(asset.clone()));

        if let Some(list) = env
            .storage()
            .instance()
            .get::<_, Vec<Address>>(&DataKey::SupportedAssetList)
        {
            let mut updated_list = Vec::new(&env);
            for a in list.iter() {
                if a != asset {
                    updated_list.push_back(a);
                }
            }
            env.storage()
                .instance()
                .set(&DataKey::SupportedAssetList, &updated_list);
        }

        Self::extend_instance_ttl(&env);
        events::supported_asset_removed(&env, &asset);
    }

    /// Checks whether an asset is currently on the funding allow-list.
    /// Successful reads renew the asset entry's TTL using the shared policy.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `asset` - The token contract address to check.
    ///
    /// # Auth
    /// None — this is a public read.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `bool` - `true` if the asset is allow-listed, `false` otherwise.
    ///
    /// # Example
    /// ```ignore
    /// let supported = client.is_supported_asset(&usdc);
    /// ```
    pub fn is_supported_asset(env: Env, asset: Address) -> bool {
        let key = DataKey::SupportedAsset(asset);
        let supported = env.storage().persistent().has(&key);
        if supported {
            // Issue #863 keep-alive: querying membership re-bumps the
            // marker, matching the read-path bump introduced for the
            // index keys in #832.
            bump_persistent(&env, &key);
        }
        supported
    }

    /// Returns the number of assets currently on the funding allow-list.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// None — this is a public read.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `u32` - The count of supported assets. `0` if none have ever been
    ///   added.
    ///
    /// # Example
    /// ```ignore
    /// let count = client.get_supported_asset_count();
    /// ```
    pub fn get_supported_asset_count(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::SupportedAssetCount)
            .unwrap_or(0)
    }

    /// Returns all supported asset addresses as a bounded list.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// None — public read.
    pub fn get_supported_assets(env: Env) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&DataKey::SupportedAssetList)
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Exposes supported asset IDs as a bounded list. Alias for [`Self::get_supported_assets`].
    pub fn get_supported_asset_ids(env: Env) -> Vec<Address> {
        Self::get_supported_assets(env)
    }

    /// Returns a paginated slice of supported funding asset addresses.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `page` - Zero-based page number.
    /// * `page_size` - Maximum items per page (must be <= [`MAX_PAGE_SIZE`]).
    ///
    /// # Panics
    /// * `InvoiceError::InvalidPageSize` if `page_size > MAX_PAGE_SIZE`.
    pub fn get_supported_assets_page(env: Env, page: u32, page_size: u32) -> Vec<Address> {
        let assets = Self::get_supported_assets(env.clone());
        let (start, end) = page_range(&env, assets.len(), page, page_size);
        assets.slice(start..end)
    }

    /// Sets optional code and decimals metadata for a supported funding asset.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `asset` - The supported asset address.
    /// * `code` - Optional token symbol or ticker (1 to 32 characters).
    /// * `decimals` - Optional token decimals (up to 18).
    ///
    /// # Auth
    /// Requires authorization from the contract admin.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract is not initialized.
    /// * `InvoiceError::UnsupportedAsset` if the asset is not currently supported.
    /// * `InvoiceError::InvalidConfiguration` if `code` is empty or exceeds 32 characters, or if `decimals` exceeds 18.
    pub fn set_asset_metadata(
        env: Env,
        asset: Address,
        code: Option<String>,
        decimals: Option<u32>,
    ) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();

        if !Self::is_supported_asset(env.clone(), asset.clone()) {
            panic_with_error!(&env, InvoiceError::UnsupportedAsset);
        }

        if let Some(ref c) = code {
            if c.is_empty() || c.len() > MAX_ASSET_CODE_LEN {
                panic_with_error!(&env, InvoiceError::InvalidConfiguration);
            }
        }
        if let Some(d) = decimals {
            if d > MAX_ASSET_DECIMALS {
                panic_with_error!(&env, InvoiceError::InvalidConfiguration);
            }
        }

        let metadata = AssetMetadata {
            code: code.clone(),
            decimals,
        };
        let key = DataKey::AssetMetadata(asset.clone());
        env.storage().persistent().set(&key, &metadata);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::extend_instance_ttl(&env);
        events::asset_metadata_set(&env, &asset, &code, &decimals);
    }

    /// Returns the optional code and decimals metadata configured for a funding asset.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `asset` - The asset address to query.
    pub fn get_asset_metadata(env: Env, asset: Address) -> Option<AssetMetadata> {
        let key = DataKey::AssetMetadata(asset);
        let metadata = env.storage().persistent().get(&key);
        if metadata.is_some() {
            bump_persistent(&env, &key);
        }
        metadata
    }

    /// Creates a new invoice with the given issuer, buyer, and terms.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `issuer` - The issuer address creating the invoice.
    /// * `buyer` - The buyer address receiving the invoice.
    /// * `face_value` - The full invoice value.
    /// * `due_date` - The invoice due date timestamp.
    /// * `funding_asset` - The asset to be used for financing.
    /// * `memo_hash` - Optional 32-byte hash linking to an off-chain invoice
    ///   record (issue #1141). `None` or the all-zero hash means absent. Only
    ///   the hash is stored; document contents are never revealed on-chain.
    ///
    /// # Auth
    /// Requires authorization from `issuer`.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the contract has not been initialized.
    /// * `InvoiceError::IssuerNotVerified` if the issuer is not verified in the registry.
    /// * `InvoiceError::BuyerNotVerified` if the buyer is not verified in the registry.
    /// * `InvoiceError::InvalidPartyRole` if `issuer` is not registered with
    ///   `Role::Issuer` or `buyer` is not registered with `Role::Buyer` in the
    ///   registry (issue #1264).
    /// * `InvoiceError::InvalidFaceValue` if `face_value` is less than
    ///   [`MIN_FACE_VALUE`] (zero included): dust face values can never be
    ///   funded because the pool's `funded_amount` rounds to zero at high
    ///   discounts, yet each created invoice still writes the issuer/buyer/
    ///   status indexes (issue #824).
    /// * `InvoiceError::InvalidAmount` if `face_value` exceeds [`MAX_FACE_VALUE`].
    /// * `InvoiceError::InvalidDueDate` if `due_date` is not strictly in the
    ///   future. Requires `due_date > now`; the boundary comparator is `<=`,
    ///   so `due_date == now` is rejected. Pinning tests:
    ///   `test_create_fails_when_due_date_equals_now` and
    ///   `test_create_succeeds_when_due_date_one_second_in_future`.
    /// * `InvoiceError::InvalidDueDate` if `due_date` exceeds
    ///   `now + MAX_INVOICE_LIFETIME_SECONDS` (~10 years).
    /// * `InvoiceError::CounterOverflow` if the internal invoice counter overflows.
    /// * `InvoiceError::InvalidParticipants` if `issuer` and `buyer` are the same address.
    ///
    /// # Returns
    /// * `BytesN<32>` - The generated invoice ID.
    ///
    /// # Example
    /// ```ignore
    /// let invoice_id = client.create(&issuer, &buyer, 1_000, 1_000_000, &asset, &None);
    /// ```
    pub fn create(
        env: Env,
        issuer: Address,
        buyer: Address,
        face_value: u128,
        due_date: u64,
        funding_asset: Address,
        memo_hash: Option<BytesN<32>>,
    ) -> BytesN<32> {
        require_not_paused(&env);
        issuer.require_auth();
        Self::create_inner(
            &env,
            issuer,
            buyer,
            face_value,
            due_date,
            funding_asset,
            memo_hash,
            None,
        )
    }

    pub fn create_with_po_hash(
        env: Env,
        issuer: Address,
        buyer: Address,
        face_value: u128,
        due_date: u64,
        funding_asset: Address,
        memo_hash: Option<BytesN<32>>,
        po_hash: BytesN<32>,
    ) -> BytesN<32> {
        require_not_paused(&env);
        issuer.require_auth();
        buyer.require_auth();
        let is_zero = po_hash.to_array().iter().all(|byte| *byte == 0);
        if is_zero {
            panic_with_error!(&env, InvoiceError::InvalidConfiguration);
        }
        Self::create_inner(
            &env,
            issuer,
            buyer,
            face_value,
            due_date,
            funding_asset,
            memo_hash,
            Some(po_hash),
        )
    }

    /// Alias for [`Self::create`] that makes the optional issuer memo hash
    /// explicit at the call site (issue #1141). Behaves identically to
    /// `create`, including validation, authorization and invoice ID derivation.
    pub fn create_with_memo(
        env: Env,
        issuer: Address,
        buyer: Address,
        face_value: u128,
        due_date: u64,
        funding_asset: Address,
        memo_hash: Option<BytesN<32>>,
    ) -> BytesN<32> {
        require_not_paused(&env);
        issuer.require_auth();
        Self::create_inner(
            &env,
            issuer,
            buyer,
            face_value,
            due_date,
            funding_asset,
            memo_hash,
            None,
        )
    }

    /// Auth-free body of [`Self::create`], shared with [`Self::batch_create`].
    ///
    /// The caller owns `require_not_paused` and the issuer's `require_auth()`.
    /// The split matters for the batch path: Soroban rejects a repeated
    /// `require_auth()` for the same address inside one invocation frame with
    /// `Error(Auth, ExistingValue)`, so a batch cannot re-enter the
    /// auth-performing `create` once per entry.
    fn create_inner(
        env: &Env,
        issuer: Address,
        buyer: Address,
        face_value: u128,
        due_date: u64,
        funding_asset: Address,
        memo_hash: Option<BytesN<32>>,
        po_hash: Option<BytesN<32>>,
    ) -> BytesN<32> {
        if issuer == buyer {
            panic_with_error!(env, InvoiceError::InvalidParticipants);
        }

        let registry_id: Address = env
            .storage()
            .instance()
            .get(&DataKey::RegistryContract)
            .unwrap_or_else(|| panic_with_error!(env, InvoiceError::NotFound));

        require_verified_role(
            env,
            &registry_id,
            &issuer,
            RegistryRole::Issuer,
            InvoiceError::IssuerNotVerified,
        );
        require_verified_role(
            env,
            &registry_id,
            &buyer,
            RegistryRole::Buyer,
            InvoiceError::BuyerNotVerified,
        );

        let asset_key = DataKey::SupportedAsset(funding_asset.clone());
        if !env.storage().persistent().has(&asset_key) {
            panic_with_error!(env, InvoiceError::UnsupportedAsset);
        }
        // Issue #863 keep-alive (bump-on-use): every invoice actually
        // created against an asset re-extends that asset's allow-list
        // marker, so a marker cannot lapse underneath a still-in-use asset
        // and strand `SupportedAssetCount` out of sync with membership.
        bump_persistent(env, &asset_key);

        if face_value < MIN_FACE_VALUE {
            panic_with_error!(env, InvoiceError::InvalidFaceValue);
        }
        if face_value > MAX_FACE_VALUE {
            panic_with_error!(env, InvoiceError::InvalidAmount);
        }
        let now = env.ledger().timestamp();
        if due_date <= now {
            panic_with_error!(env, InvoiceError::InvalidDueDate);
        }
        let max_lifetime = Self::get_max_invoice_lifetime(env.clone());
        let max_due_date = now
            .checked_add(max_lifetime)
            .unwrap_or_else(|| panic_with_error!(env, InvoiceError::MathOverflow));
        if due_date > max_due_date {
            panic_with_error!(env, InvoiceError::InvalidDueDate);
        }

        let counter: u64 = env
            .storage()
            .instance()
            .get(&DataKey::Counter)
            .unwrap_or_else(|| panic_with_error!(env, InvoiceError::NotFound));
        let next_counter = counter
            .checked_add(1)
            .unwrap_or_else(|| panic_with_error!(env, InvoiceError::CounterOverflow));
        env.storage()
            .instance()
            .set(&DataKey::Counter, &next_counter);

        let mut hash_input = Bytes::new(env);
        let issuer_xdr = issuer.clone().to_xdr(env);
        let buyer_xdr = buyer.clone().to_xdr(env);

        // Issue #834: build the preimage with bulk appends instead of one
        // `push_back` host call per byte. Component order is unchanged from
        // the previous byte-at-a-time loops:
        // issuer_xdr || buyer_xdr || face_value_be || due_date_be ||
        // counter_be || asset_xdr, so invoice ids are byte-for-byte stable
        // (asserted by `test_create_invoice_id_matches_pre_refactor_preimage`).
        hash_input.append(&issuer_xdr);
        hash_input.append(&buyer_xdr);
        hash_input.extend_from_array(&face_value.to_be_bytes());
        hash_input.extend_from_array(&due_date.to_be_bytes());
        hash_input.extend_from_array(&counter.to_be_bytes());
        let asset_xdr = funding_asset.clone().to_xdr(env);
        hash_input.append(&asset_xdr);
        let invoice_id: BytesN<32> = env.crypto().sha256(&hash_input).into();

        let invoice = Invoice {
            id: invoice_id.clone(),
            issuer: issuer.clone(),
            buyer: buyer.clone(),
            face_value,
            discount_bps: 0,
            funded_amount: 0,
            due_date,
            status: InvoiceStatus::Created,
            created_at: now,
            listed_at: None,
            funded_at: None,
            shipped_at: None,
            issuer_confirmed: false,
            buyer_confirmed: false,
            repaid_at: None,
            funding_asset: funding_asset.clone(),
            funding_pool: None,
            repaid_amount: 0,
            remaining_balance: face_value,
        };

        let inv_key = DataKey::Invoice(invoice_id.clone());
        Self::save_invoice(env, inv_key, &invoice);

        // Issue #1141: store the optional issuer memo hash beside the invoice
        // record so existing serialized `Invoice` entries keep decoding. A
        // zero hash is treated exactly like `None` (absent).
        if let Some(memo) = memo_hash {
            let is_zero = memo.to_array().iter().all(|byte| *byte == 0);
            if !is_zero {
                let memo_key = DataKey::IssuerMemoHash(invoice_id.clone());
                env.storage().persistent().set(&memo_key, &memo);
                env.storage()
                    .persistent()
                    .extend_ttl(&memo_key, TTL_THRESHOLD, TTL_EXTEND_TO);
            }
        }

        if let Some(po) = &po_hash {
            let is_zero = po.to_array().iter().all(|byte| *byte == 0);
            if !is_zero {
                let po_key = DataKey::PurchaseOrderHash(invoice_id.clone());
                env.storage().persistent().set(&po_key, po);
                env.storage()
                    .persistent()
                    .extend_ttl(&po_key, TTL_THRESHOLD, TTL_EXTEND_TO);
            }
        }

        let entry_key = DataKey::CreatedAtIndexEntry(counter as u32);
        env.storage()
            .persistent()
            .set(&entry_key, &(now, invoice_id.clone()));
        env.storage()
            .persistent()
            .extend_ttl(&entry_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        self::extend_issuer_index(env, &issuer, &invoice_id);
        self::extend_buyer_index(env, &buyer, &invoice_id);
        self::extend_status_index(env, InvoiceStatus::Created, &invoice_id);
        increment_status_count(env, InvoiceStatus::Created);
        Self::extend_instance_ttl(env);

        // The creation event keeps its original shape so indexers decode it
        // unchanged; a purchase-order hash is read via `get_purchase_order_hash`.
        events::invoice_created(
            env,
            &invoice_id,
            &invoice.issuer,
            &invoice.buyer,
            face_value,
            &funding_asset,
        );
        invoice_id
    }

    /// Creates several invoices in one call, applying `create`'s validation to
    /// every entry.
    ///
    /// Each entry is `(buyer, face_value, due_date, funding_asset)`. Every
    /// entry is validated and persisted with the exact same checks as
    /// [`Self::create`] — verified issuer and buyer, distinct participants,
    /// a face value of at least [`MIN_FACE_VALUE`] and at most
    /// [`MAX_FACE_VALUE`], a due date strictly in the
    /// future and no more than [`MAX_INVOICE_LIFETIME_SECONDS`] ahead, and a
    /// supported funding asset — by delegating to `create_inner` per entry, so
    /// the two entry points cannot drift apart.
    ///
    /// # Partial-success behavior (atomic)
    ///
    /// `batch_create` is **all-or-nothing**: the first entry that fails
    /// validation reverts the entire call, including invoices already created
    /// by earlier entries in the same batch. This is deliberate and differs
    /// from `RegistryContract::batch_register_issuers`, which pre-validates
    /// only *metadata* and then skips *duplicates*. The reason is that invoice
    /// creation consumes the shared `Counter`: a partial success would burn
    /// counter values and persist a prefix of the batch, leaving the caller
    /// unable to tell which invoices exist without re-reading every invoice it
    /// submitted. A reverted batch leaves no invoices and no counter movement,
    /// so the caller can fix the bad entry and resubmit the whole batch.
    ///
    /// Callers needing tolerant behavior should pre-validate with the views
    /// (`is_supported_asset`, `get_buyer`, `get_status`) or call
    /// [`Self::create`] per invoice. [`Self::batch_list_for_financing`] is the
    /// tolerant counterpart for the listing step.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `issuer` - The issuer creating every invoice in the batch.
    /// * `entries` - `(buyer, face_value, due_date, funding_asset)` per invoice.
    ///
    /// # Auth
    /// Requires authorization from `issuer` **once for the entire batch**, not
    /// once per entry: Soroban rejects a repeated `require_auth()` for the same
    /// address inside one invocation frame with `Error(Auth, ExistingValue)`,
    /// so a single signature covers every invoice created by this call.
    ///
    /// # Panics
    /// * `InvoiceError::BatchSizeExceeded` if `entries.len() > MAX_BATCH_SIZE`.
    /// * Every panic documented for [`Self::create`], for whichever entry
    ///   fails first.
    ///
    /// # Returns
    /// * `Vec<BytesN<32>>` - The generated invoice IDs, in entry order.
    ///
    /// # Example
    /// ```ignore
    /// client.batch_create(&issuer, &vec![&env, (buyer, 1_000, due, &asset)]);
    /// ```
    pub fn batch_create(
        env: Env,
        issuer: Address,
        entries: Vec<(Address, u128, u64, Address)>,
    ) -> Vec<BytesN<32>> {
        require_not_paused(&env);
        if entries.len() > MAX_BATCH_SIZE {
            panic_with_error!(&env, InvoiceError::BatchSizeExceeded);
        }
        // Auth once for the whole batch; see `create_inner`.
        issuer.require_auth();

        let mut created: Vec<BytesN<32>> = Vec::new(&env);
        for (buyer, face_value, due_date, funding_asset) in entries.iter() {
            // Delegating to `create_inner` keeps validation identical by
            // construction.
            let invoice_id = Self::create_inner(
                &env,
                issuer.clone(),
                buyer.clone(),
                face_value,
                due_date,
                funding_asset.clone(),
                None,
                None,
            );
            created.push_back(invoice_id);
        }

        events::batch_invoices_created(&env, created.len(), 0);
        Self::extend_instance_ttl(&env);
        created
    }

    /// Lists a created invoice for financing with a discount.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to list.
    /// * `discount_bps` - The discount rate in basis points.
    ///
    /// # Auth
    /// Requires authorization from the invoice's issuer.
    ///
    /// # Registry re-verification
    /// Registry verification is re-checked here in addition to `create()`.
    /// This is the last point before pool capital can be committed to the
    /// invoice, so a revocation that happened after `create()` but before
    /// listing must still block it. Verification is deliberately **not**
    /// re-checked at any later lifecycle step (`mark_shipped`,
    /// `confirm_delivery`, `repay`, `repay_early`, `trigger_default`):
    /// once an invoice is funded, pool liquidity is already committed and
    /// repayment terms are already fixed, so a later revocation does not
    /// retroactively unwind or default an in-flight invoice. See
    /// `PoolContract::fund_invoice` for the other re-check point.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice does not exist.
    /// * `InvoiceError::VerificationRequired` if no Underwrite agent attestation has
    ///   been submitted for this invoice (see `submit_attestation`).
    /// * `InvoiceError::AttestationExpired` if the submitted attestation's
    ///   `valid_until` has passed, i.e. `env.ledger().timestamp() >
    ///   valid_until`; equality on the boundary second is still valid
    ///   (issue #823).
    /// * `InvoiceError::InvalidStatusTransition` if invoice status is not `Created`.
    /// * `InvoiceError::RiskScoreTooHigh` if the attestation's `risk_score`
    ///   exceeds the admin-configured maximum listing risk score
    ///   (`get_max_listing_risk_score`, defaulting to `10_000`, issue #1265).
    /// * `InvoiceError::IssuerNotVerified` if the issuer's registry verification
    ///   has since been revoked.
    /// * `InvoiceError::BuyerNotVerified` if the buyer's registry verification
    ///   has since been revoked.
    /// * `InvoiceError::InvalidDiscount` if `discount_bps` is 0.
    /// * `InvoiceError::DiscountTooHigh` if `discount_bps` exceeds
    ///   [`MAX_LISTING_DISCOUNT_BPS`].
    ///
    /// # Returns
    /// * `bool` - `true` when listing succeeds.
    ///
    /// # Example
    /// ```ignore
    /// client.list_for_financing(&invoice_id, 250);
    /// ```
    pub fn list_for_financing(env: Env, invoice_id: BytesN<32>, discount_bps: u32) -> bool {
        require_not_paused(&env);
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        let attestation = require_valid_attestation(&env, &invoice_id);
        invoice.issuer.require_auth();
        if invoice.status != InvoiceStatus::Created {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }
        if attestation.risk_score > Self::get_max_listing_risk_score(env.clone()) {
            panic_with_error!(&env, InvoiceError::RiskScoreTooHigh);
        }
        if Self::get_buyer_acknowledgement(env.clone())
            && !Self::has_buyer_listing_acknowledged(&env, &invoice_id)
        {
            panic_with_error!(&env, InvoiceError::BuyerAcknowledgementRequired);
        }

        let registry_id: Address = env
            .storage()
            .instance()
            .get(&DataKey::RegistryContract)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        require_verified(
            &env,
            &registry_id,
            &invoice.issuer,
            InvoiceError::IssuerNotVerified,
        );
        require_verified(
            &env,
            &registry_id,
            &invoice.buyer,
            InvoiceError::BuyerNotVerified,
        );
        if discount_bps == 0 {
            panic_with_error!(&env, InvoiceError::InvalidDiscount);
        }
        if discount_bps > MAX_LISTING_DISCOUNT_BPS {
            panic_with_error!(&env, InvoiceError::DiscountTooHigh);
        }
        invoice.status = InvoiceStatus::Listed;
        invoice.discount_bps = discount_bps;
        invoice.listed_at = Some(env.ledger().timestamp());
        Self::save_invoice(&env, inv_key, &invoice);
        Self::extend_instance_ttl(&env);

        move_status_index(
            &env,
            &invoice_id,
            InvoiceStatus::Created,
            InvoiceStatus::Listed,
        );
        events::invoice_listed(&env, &invoice_id, discount_bps);
        true
    }

    /// Revises the discount of a `Listed` invoice before it is funded (#1144),
    /// so an issuer can reprice a listing without creating a new invoice.
    ///
    /// The new discount must satisfy the same range as `list_for_financing`
    /// (`1..=5000` bps), and the invoice's attestation must still be valid:
    /// revised terms are only offered while the risk assessment that unlocked
    /// the listing stands. The status, status index and status revision do not
    /// change, and neither does `listed_at`, so repricing never extends the
    /// listing-expiry window. The pool reads `discount_bps` when it funds, so
    /// the terms in force at funding time are the latest ones.
    ///
    /// Setting the discount it already has is a no-op: nothing is written, no
    /// event is emitted, and `false` is returned.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The listed invoice to reprice.
    /// * `discount_bps` - The new discount rate in basis points.
    ///
    /// # Auth
    /// Requires authorization from the invoice's issuer.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice does not exist.
    /// * `InvoiceError::InvalidStatusTransition` if the invoice is not `Listed`.
    /// * `InvoiceError::VerificationRequired` if the invoice has no attestation.
    /// * `InvoiceError::AttestationExpired` if the attestation's `valid_until`
    ///   has passed; equality on the boundary second is still valid.
    /// * `InvoiceError::InvalidDiscount` if `discount_bps` is 0.
    /// * `InvoiceError::DiscountTooHigh` if `discount_bps` is greater than 5000.
    ///
    /// # Returns
    /// * `bool` - `true` when the terms changed, `false` when `discount_bps`
    ///   equals the current discount.
    ///
    /// # Events
    /// Emits `listing_terms_updated` with `(old_discount_bps, new_discount_bps)`
    /// when the terms change.
    ///
    /// # Example
    /// ```ignore
    /// client.update_listing_terms(&invoice_id, &300);
    /// ```
    pub fn update_listing_terms(env: Env, invoice_id: BytesN<32>, discount_bps: u32) -> bool {
        require_not_paused(&env);
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        invoice.issuer.require_auth();
        if invoice.status != InvoiceStatus::Listed {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }
        require_valid_attestation(&env, &invoice_id);
        if discount_bps == 0 {
            panic_with_error!(&env, InvoiceError::InvalidDiscount);
        }
        if discount_bps > MAX_LISTING_DISCOUNT_BPS {
            panic_with_error!(&env, InvoiceError::DiscountTooHigh);
        }

        let old_discount_bps = invoice.discount_bps;
        if old_discount_bps == discount_bps {
            return false;
        }
        invoice.discount_bps = discount_bps;
        Self::save_invoice(&env, inv_key, &invoice);
        Self::extend_instance_ttl(&env);
        events::listing_terms_updated(&env, &invoice_id, old_discount_bps, discount_bps);
        true
    }

    /// Lists several created invoices for financing in one call, applying
    /// `list_for_financing`'s checks to each entry.
    ///
    /// Each entry is `(invoice_id, discount_bps)`. An entry is listed when it
    /// has a submitted attestation, is in `Created` status, has both its issuer
    /// and buyer still verified in the registry, and has
    /// `discount_bps <= MAX_LISTING_DISCOUNT_BPS` — the same checks
    /// [`Self::list_for_financing`] applies.
    ///
    /// # Failure behavior (per-entry tolerant)
    ///
    /// Unlike [`Self::batch_create`], this entry point is **tolerant**: an entry
    /// that fails any check is collected into the returned failed-list and the
    /// batch continues with the next entry. The call is only rejected by errors
    /// that make the batch itself meaningless: exceeding [`MAX_BATCH_SIZE`], a
    /// missing registry reference, or a missing issuer authorization.
    ///
    /// Tolerant behavior is right here because the interesting failures are
    /// per-invoice state an issuer listing a backlog cannot avoid (already
    /// listed, revoked verification, missing attestation, a discount outside
    /// `1..=MAX_LISTING_DISCOUNT_BPS`). Reverting the whole
    /// batch would force the caller to bisect by trial and error, and would also
    /// discard the successful listings that already emitted events.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `entries` - `(invoice_id, discount_bps)` per invoice.
    ///
    /// # Auth
    /// Requires authorization from each listed invoice's own issuer, but only
    /// **once per distinct issuer** for the whole batch. Soroban rejects a
    /// repeated `require_auth()` for the same address inside one invocation
    /// frame, so a batch cannot re-require per entry; an issuer listing several
    /// of their own invoices signs once and covers them all.
    ///
    /// # Panics
    /// * `InvoiceError::BatchSizeExceeded` if `entries.len() > MAX_BATCH_SIZE`.
    /// * `InvoiceError::NotFound` if the contract is uninitialized or the
    ///   registry reference is missing.
    /// * An auth failure if a listed invoice's issuer has not authorized this
    ///   call.
    ///
    /// # Returns
    /// * `Vec<BytesN<32>>` - The invoice IDs that failed validation, in entry
    ///   order. An empty result means every entry was listed.
    ///
    /// # Example
    /// ```ignore
    /// let failed = client.batch_list_for_financing(
    ///     &vec![&env, (invoice_id, 250)],
    /// );
    /// ```
    pub fn batch_list_for_financing(env: Env, entries: Vec<(BytesN<32>, u32)>) -> Vec<BytesN<32>> {
        require_not_paused(&env);
        if entries.len() > MAX_BATCH_SIZE {
            panic_with_error!(&env, InvoiceError::BatchSizeExceeded);
        }

        let registry_id: Address = env
            .storage()
            .instance()
            .get(&DataKey::RegistryContract)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));

        let mut failed: Vec<BytesN<32>> = Vec::new(&env);
        let mut listed: u32 = 0;
        let mut authorized: Vec<Address> = Vec::new(&env);
        for (invoice_id, discount_bps) in entries.iter() {
            match Self::list_entry(
                &env,
                &registry_id,
                &invoice_id,
                discount_bps,
                &mut authorized,
            ) {
                true => listed += 1,
                false => failed.push_back(invoice_id.clone()),
            }
        }

        events::batch_invoices_listed(&env, listed, failed.len());
        Self::extend_instance_ttl(&env);
        failed
    }

    /// Per-entry body of [`Self::batch_list_for_financing`].
    ///
    /// Returns `true` when the invoice was listed and `false` when it failed a
    /// validation check. Every failure is a *return*, never a panic, so one bad
    /// entry cannot abort the batch.
    ///
    /// `authorized` accumulates the issuers whose signature was already
    /// required in this frame, because a second `require_auth()` for the same
    /// address is rejected by Soroban with `Error(Auth, ExistingValue)`.
    fn list_entry(
        env: &Env,
        registry_id: &Address,
        invoice_id: &BytesN<32>,
        discount_bps: u32,
        authorized: &mut Vec<Address>,
    ) -> bool {
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let Some(mut invoice) = env.storage().persistent().get::<_, Invoice>(&inv_key) else {
            return false;
        };
        let attestation: Option<Attestation> = env
            .storage()
            .persistent()
            .get(&DataKey::Attestation(invoice_id.clone()));
        let attestation = match attestation {
            // Missing attestation, or one past `valid_until` (issue #823):
            // a failed entry, not a panic, so the batch keeps going.
            None => return false,
            Some(a) if env.ledger().timestamp() > a.valid_until => return false,
            Some(a) => a,
        };
        if !authorized.contains(&invoice.issuer) {
            invoice.issuer.require_auth();
            authorized.push_back(invoice.issuer.clone());
        }
        if invoice.status != InvoiceStatus::Created {
            return false;
        }
        if attestation.risk_score > Self::get_max_listing_risk_score(env.clone()) {
            return false;
        }
        if Self::get_buyer_acknowledgement(env.clone())
            && !Self::has_buyer_listing_acknowledged(env, invoice_id)
        {
            return false;
        }
        if !Self::is_verified_in(env, registry_id, &invoice.issuer)
            || !Self::is_verified_in(env, registry_id, &invoice.buyer)
        {
            return false;
        }
        // Same range as `list_for_financing`: 1..=MAX_LISTING_DISCOUNT_BPS bps.
        if discount_bps == 0 || discount_bps > MAX_LISTING_DISCOUNT_BPS {
            return false;
        }
        invoice.status = InvoiceStatus::Listed;
        invoice.discount_bps = discount_bps;
        invoice.listed_at = Some(env.ledger().timestamp());
        Self::save_invoice(env, inv_key, &invoice);

        move_status_index(
            env,
            invoice_id,
            InvoiceStatus::Created,
            InvoiceStatus::Listed,
        );
        events::invoice_listed(env, invoice_id, discount_bps);
        true
    }

    /// Non-panicking registry verification probe, used by the tolerant
    /// per-entry listing path where a revoked verification must be reported as a
    /// failed entry rather than revert the whole batch.
    fn is_verified_in(env: &Env, registry_id: &Address, address: &Address) -> bool {
        let mut args = Vec::new(env);
        args.push_back(address.clone().into_val(env));
        let verified: bool =
            env.invoke_contract(registry_id, &Symbol::new(env, "is_verified"), args);
        verified
    }

    /// Cancels an invoice while it is still in `Created` status.
    pub fn cancel(env: Env, invoice_id: BytesN<32>) -> bool {
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        invoice.issuer.require_auth();
        if invoice.status != InvoiceStatus::Created {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }

        invoice.status = InvoiceStatus::Cancelled;
        Self::save_invoice(&env, inv_key, &invoice);
        Self::extend_instance_ttl(&env);
        move_status_index(
            &env,
            &invoice_id,
            InvoiceStatus::Created,
            InvoiceStatus::Cancelled,
        );
        events::invoice_cancelled(&env, &invoice_id);
        true
    }

    /// Submits a signed risk attestation from a registered Underwrite agent
    /// against an invoice, unlocking it for `list_for_financing`.
    ///
    /// This is the hook by which TrusTrove calls into Underwrite's
    /// agent-registry contract (a separate product, built in the
    /// `underwrite-contract` repo) — this contract only verifies the
    /// signature and checks the signer against that registry; it does not
    /// implement any agent logic itself.
    ///
    /// The full interface the agent-registry must implement (`get_agent`
    /// signature, `Agent` shape), plus the payload encoding, domain separator
    /// and signature scheme verified here, is specified in
    /// [`docs/AGENT_REGISTRY_INTERFACE.md`](https://github.com/TrusTrove/TrusTrove-contract/blob/main/docs/AGENT_REGISTRY_INTERFACE.md).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice being attested.
    /// * `payload` - XDR-encoded [`AttestationPayload`] (v2 layout):
    ///   `domain_separator`, `invoice_id`, `contract_address`, `network_id`,
    ///   `risk_score`, `evidence_hash`, `agent_id`, `nonce`, `valid_until`.
    ///   This is exactly the byte string the agent signed.
    /// * `signature` - A 65-byte recoverable secp256k1 signature over
    ///   `keccak256(payload)`: 64 bytes of `r || s` followed by a 1-byte
    ///   recovery id.
    ///
    /// # Auth
    /// None from the caller — submission is deliberately permissionless.
    /// Trust comes entirely from the signature recovering to an active
    /// agent's registered pubkey, not from who relays the transaction.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice does not exist, or if the
    ///   agent-registry contract has not been configured via
    ///   `set_agent_registry_contract`.
    /// * `InvoiceError::InvalidAmount` if `payload` fails to decode as an
    ///   `AttestationPayload`, if its `domain_separator` doesn't match this
    ///   contract's, or if its `invoice_id` doesn't match the `invoice_id`
    ///   argument.
    /// * `InvoiceError::PayloadBindingMismatch` if the payload's
    ///   `contract_address` is not this contract instance or its
    ///   `network_id` is not `env.ledger().network_id()` — the guard
    ///   against signatures replaying across deployments or networks
    ///   (issue #822).
    /// * `InvoiceError::AttestationExpired` if the ledger timestamp is
    ///   already past the payload's `valid_until` (issue #823); equality
    ///   on the boundary second is accepted.
    /// * `InvoiceError::InvalidRiskScore` if the payload's `risk_score` is
    ///   greater than 10,000.
    /// * `InvoiceError::UntrustedSigner` if the recovered signer is not an
    ///   active agent in the agent-registry, or its registered pubkey
    ///   doesn't match the recovered key.
    /// * `InvoiceError::AlreadyAttested` if an attestation already exists
    ///   for this invoice (replay guard — one attestation per invoice).
    ///
    /// # Returns
    /// * `()` - No value is returned.
    ///
    /// # Example
    /// ```ignore
    /// client.submit_attestation(&invoice_id, &payload, &signature);
    /// ```
    pub fn submit_attestation(
        env: Env,
        invoice_id: BytesN<32>,
        payload: Bytes,
        signature: BytesN<65>,
    ) {
        require_not_paused(&env);
        // NO require_auth on the caller — submission is permissionless by
        // design. Security comes entirely from the signature check below,
        // not from who calls this.
        Self::get_invoice(&env, invoice_id.clone());

        let attestation_key = DataKey::Attestation(invoice_id.clone());
        if env.storage().persistent().has(&attestation_key) {
            panic_with_error!(&env, InvoiceError::AlreadyAttested);
        }

        let decoded: AttestationPayload = AttestationPayload::from_xdr(&env, &payload)
            .unwrap_or_else(|_| panic_with_error!(&env, InvoiceError::InvalidAmount));
        if decoded.risk_score > 10_000 {
            panic_with_error!(&env, InvoiceError::InvalidRiskScore);
        }
        if decoded.domain_separator != BytesN::from_array(&env, &ATTESTATION_DOMAIN_SEPARATOR) {
            panic_with_error!(&env, InvoiceError::InvalidAmount);
        }
        if decoded.invoice_id != invoice_id {
            panic_with_error!(&env, InvoiceError::InvalidAmount);
        }
        // Cross-deployment / cross-network replay guard (issue #822): the
        // payload must name *this* contract instance on *this* network.
        // `invoice_id` alone is not enough — it is a deterministic hash of
        // (issuer, buyer, face_value, due_date, counter, asset) and the
        // counter restarts at 0 on every fresh deployment, so identical
        // inputs give identical ids on testnet vs mainnet and on redeploys.
        if decoded.contract_address != env.current_contract_address()
            || decoded.network_id != env.ledger().network_id()
        {
            panic_with_error!(&env, InvoiceError::PayloadBindingMismatch);
        }
        // Staleness guard (issue #823): refuse to record an attestation
        // whose risk assessment is already past its validity window. The
        // same check runs again against the stored record at listing time,
        // because submission and listing happen at different timestamps.
        if env.ledger().timestamp() > decoded.valid_until {
            panic_with_error!(&env, InvoiceError::AttestationExpired);
        }

        // Split the 65-byte recoverable signature into its 64-byte r||s
        // component and 1-byte recovery id for `secp256k1_recover`.
        let sig_bytes = signature.to_array();
        let mut rs = [0u8; 64];
        rs.copy_from_slice(&sig_bytes[0..64]);
        let recovery_id = sig_bytes[64] as u32;
        // Soroban's secp256k1_recover accepts recovery ids in the range 0..=3.
        // Reject malformed signatures before invoking host crypto.
        if recovery_id > 3 {
            panic_with_error!(&env, InvoiceError::InvalidRecoveryId);
        }
        let sig_rs = BytesN::from_array(&env, &rs);

        let hash = env.crypto().keccak256(&payload);
        let recovered_pubkey = env.crypto().secp256k1_recover(&hash, &sig_rs, recovery_id);

        let registry: Address = env
            .storage()
            .instance()
            .get(&DataKey::AgentRegistryContract)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        let mut args = Vec::new(&env);
        args.push_back(decoded.agent_id.clone().into_val(&env));
        let agent: Option<Agent> =
            env.invoke_contract(&registry, &Symbol::new(&env, "get_agent"), args);
        match agent {
            Some(agent) if agent.active && agent.pubkey == recovered_pubkey => {}
            _ => panic_with_error!(&env, InvoiceError::UntrustedSigner),
        }

        let attestation = Attestation {
            agent_id: decoded.agent_id.clone(),
            risk_score: decoded.risk_score,
            evidence_hash: decoded.evidence_hash,
            submitted_at: env.ledger().timestamp(),
            valid_until: decoded.valid_until,
        };
        env.storage()
            .persistent()
            .set(&attestation_key, &attestation);
        env.storage()
            .persistent()
            .extend_ttl(&attestation_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::extend_instance_ttl(&env);

        events::attestation_submitted(&env, &invoice_id, &decoded.agent_id, decoded.risk_score);
    }

    /// Marks a listed invoice as funded by a pool.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice being funded.
    /// * `pool_address` - The pool address authorizing funding.
    /// * `asset_address` - The asset used to fund the invoice.
    /// * `funded_amount` - The amount funded.
    ///
    /// # Auth
    /// Requires authorization from `pool_address`.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found, or if the
    ///   pool contract has not been configured via `set_pool_contract`.
    /// * `InvoiceError::NotAuthorized` if `pool_address` does not match the
    ///   pool contract configured via `set_pool_contract`. The configured
    ///   pool is the only address allowed to fund — without this check any
    ///   address that can self-authorize could hijack an invoice's
    ///   `funding_pool` (issue #553).
    /// * `InvoiceError::InvalidStatusTransition` if invoice status is not `Listed`.
    /// * `InvoiceError::ListingExpired` at or after the listing deadline.
    /// * `InvoiceError::VerificationRequired` if the attestation is missing.
    /// * `InvoiceError::AttestationExpired` after its inclusive valid-until timestamp.
    /// * `InvoiceError::UnsupportedAsset` if the asset does not match the invoice funding asset.
    /// * `InvoiceError::InvalidAmount` if `funded_amount` is zero or exceeds
    ///   the invoice's `face_value` (issue #554).
    ///
    /// # Returns
    /// * `bool` - `true` when funding is recorded.
    ///
    /// # Example
    /// ```ignore
    /// client.mark_funded(&invoice_id, &pool, &asset, 950);
    /// ```
    pub fn mark_funded(
        env: Env,
        invoice_id: BytesN<32>,
        pool_address: Address,
        asset_address: Address,
        funded_amount: u128,
    ) -> bool {
        require_not_paused(&env);
        let configured_pool: Address = env
            .storage()
            .instance()
            .get(&DataKey::PoolContract)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        if pool_address != configured_pool {
            panic_with_error!(&env, InvoiceError::NotAuthorized);
        }
        pool_address.require_auth();

        if funded_amount == 0 {
            panic_with_error!(&env, InvoiceError::InvalidAmount);
        }

        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        if invoice.status != InvoiceStatus::Listed {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }
        if funded_amount > invoice.face_value {
            panic_with_error!(&env, InvoiceError::InvalidAmount);
        }
        if asset_address != invoice.funding_asset {
            panic_with_error!(&env, InvoiceError::UnsupportedAsset);
        }

        if listing_expiry_preview(&env, &invoice).is_expired {
            panic_with_error!(&env, InvoiceError::ListingExpired);
        }
        require_valid_attestation(&env, &invoice_id);

        invoice.status = InvoiceStatus::Funded;
        invoice.funded_amount = funded_amount;
        invoice.funded_at = Some(env.ledger().timestamp());
        invoice.funding_pool = Some(pool_address);
        Self::save_invoice(&env, inv_key, &invoice);
        Self::extend_instance_ttl(&env);

        move_status_index(
            &env,
            &invoice_id,
            InvoiceStatus::Listed,
            InvoiceStatus::Funded,
        );
        events::invoice_funded(&env, &invoice_id, funded_amount);
        true
    }

    /// Marks a funded invoice as shipped.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to mark as shipped.
    ///
    /// # Auth
    /// Requires authorization from the invoice's issuer.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    /// * `InvoiceError::InvalidStatusTransition` if invoice status is not `Funded`.
    ///
    /// # Returns
    /// * `bool` - `true` when shipment is recorded.
    ///
    /// # Example
    /// ```ignore
    /// client.mark_shipped(&invoice_id);
    /// ```
    pub fn mark_shipped(env: Env, invoice_id: BytesN<32>) -> bool {
        require_not_paused(&env);
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        invoice.issuer.require_auth();
        if invoice.status != InvoiceStatus::Funded {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }
        invoice.status = InvoiceStatus::Active;
        invoice.shipped_at = Some(env.ledger().timestamp());
        Self::save_invoice(&env, inv_key, &invoice);
        Self::extend_instance_ttl(&env);

        move_status_index(
            &env,
            &invoice_id,
            InvoiceStatus::Funded,
            InvoiceStatus::Active,
        );
        events::invoice_shipped(&env, &invoice_id);
        true
    }

    /// Confirms delivery for an active invoice by issuer or buyer.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice being confirmed.
    /// * `confirmer` - The address confirming delivery.
    ///
    /// # Auth
    /// Requires authorization from `confirmer`.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    /// * `InvoiceError::InvalidStatusTransition` if invoice status is not `Active`.
    /// * `InvoiceError::NotAuthorized` if the confirmer is neither issuer nor buyer.
    /// * `InvoiceError::AlreadyConfirmed` if the confirmer already confirmed.
    ///
    /// # Returns
    /// * `bool` - `true` when confirmation is processed.
    ///
    /// # Events
    /// All events are published after the invoice record is persisted and its
    /// TTL extended, so any event observer that reacts to an event is
    /// guaranteed to see the fully-updated invoice if it reads storage in
    /// response. When both parties have confirmed, `both_confirmed` is
    /// published first, followed by `delivery_confirmation_summary` and then
    /// `delivery_confirmed`; otherwise only `delivery_confirmed` is published.
    /// `delivery_confirmation_summary` carries the invoice ID, both
    /// confirmation flags, and the completion timestamp, and is never emitted
    /// for a single confirmation (issue #1140).
    ///
    /// # Example
    /// ```ignore
    /// client.confirm_delivery(&invoice_id, &buyer);
    /// ```
    pub fn confirm_delivery(env: Env, invoice_id: BytesN<32>, confirmer: Address) -> bool {
        require_not_paused(&env);
        confirmer.require_auth();

        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        if invoice.status != InvoiceStatus::Active {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }
        if confirmer != invoice.issuer && confirmer != invoice.buyer {
            panic_with_error!(&env, InvoiceError::NotAuthorized);
        }

        let now = env.ledger().timestamp();
        if confirmer == invoice.issuer {
            if invoice.issuer_confirmed {
                panic_with_error!(&env, InvoiceError::AlreadyConfirmed);
            }
            invoice.issuer_confirmed = true;
            // Issue #1160: record when this party's confirmation landed so
            // `get_lifecycle_timestamps` can report both confirmation times.
            // The `AlreadyConfirmed` guard above makes this write happen at
            // most once per party.
            let confirmed_at_key = DataKey::IssuerConfirmedAt(invoice_id.clone());
            env.storage().persistent().set(&confirmed_at_key, &now);
            env.storage()
                .persistent()
                .extend_ttl(&confirmed_at_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        }
        if confirmer == invoice.buyer {
            if invoice.buyer_confirmed {
                panic_with_error!(&env, InvoiceError::AlreadyConfirmed);
            }
            invoice.buyer_confirmed = true;
            // Issue #1160: mirror the issuer's confirmation timestamp.
            let confirmed_at_key = DataKey::BuyerConfirmedAt(invoice_id.clone());
            env.storage().persistent().set(&confirmed_at_key, &now);
            env.storage()
                .persistent()
                .extend_ttl(&confirmed_at_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        }

        let both_confirmed = invoice.issuer_confirmed && invoice.buyer_confirmed;
        if both_confirmed {
            invoice.status = InvoiceStatus::Confirmed;
            move_status_index(
                &env,
                &invoice_id,
                InvoiceStatus::Active,
                InvoiceStatus::Confirmed,
            );
        }

        Self::save_invoice(&env, inv_key, &invoice);
        Self::extend_instance_ttl(&env);

        // Emit events only after all state (invoice record, status index,
        // TTLs) has been persisted, so event ordering never depends on which
        // branch was taken above.
        if both_confirmed {
            events::both_confirmed(&env, &invoice_id);
            events::delivery_confirmation_summary(
                &env,
                &invoice_id,
                invoice.issuer_confirmed,
                invoice.buyer_confirmed,
                now,
            );
        }
        events::delivery_confirmed(&env, &invoice_id, &confirmer);
        true
    }

    /// Returns the ledger timestamp at which the issuer confirmed delivery.
    ///
    /// Set by [`Self::confirm_delivery`] when the issuer confirms, and never
    /// cleared or overwritten afterwards. Confirmations by the buyer do not
    /// affect it (issue #1137).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `Option<u64>` - The issuer's confirmation timestamp, or `None` until
    ///   the issuer has confirmed.
    ///
    /// # Example
    /// ```ignore
    /// let confirmed_at = client.get_issuer_confirmed_at(&invoice_id);
    /// ```
    pub fn get_issuer_confirmed_at(env: Env, invoice_id: BytesN<32>) -> Option<u64> {
        // Panics with NotFound for unknown invoice ids, like the other
        // per-invoice views.
        Self::get_invoice(&env, invoice_id.clone());
        env.storage()
            .persistent()
            .get(&DataKey::IssuerConfirmedAt(invoice_id))
    }

    /// Returns the ledger timestamp at which the buyer confirmed delivery
    /// (issue #1136).
    ///
    /// Set by [`Self::confirm_delivery`] when the buyer confirms, and never
    /// cleared or overwritten afterwards. Repeated buyer confirmation is
    /// rejected with [`InvoiceError::AlreadyConfirmed`] before any storage
    /// write, so the first timestamp cannot be rewritten. Confirmations by the
    /// issuer do not affect it.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `Option<u64>` - The buyer's confirmation timestamp, or `None` until
    ///   the buyer has confirmed.
    ///
    /// # Example
    /// ```ignore
    /// let confirmed_at = client.get_buyer_confirmed_at(&invoice_id);
    /// ```
    pub fn get_buyer_confirmed_at(env: Env, invoice_id: BytesN<32>) -> Option<u64> {
        Self::get_invoice(&env, invoice_id.clone());
        env.storage()
            .persistent()
            .get(&DataKey::BuyerConfirmedAt(invoice_id))
    }

    /// Returns the optional 32-byte issuer memo hash recorded at creation
    /// (issue #1141).
    ///
    /// `None` means the issuer passed `None` or the all-zero hash, or the
    /// invoice predates memo hash storage. Only the hash is returned; the
    /// off-chain document it points to is never stored on-chain.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `Option<BytesN<32>>` - The issuer memo hash, or `None` when absent.
    ///
    /// # Example
    /// ```ignore
    /// let memo_hash = client.get_memo_hash(&invoice_id);
    /// ```
    pub fn get_memo_hash(env: Env, invoice_id: BytesN<32>) -> Option<BytesN<32>> {
        Self::get_invoice(&env, invoice_id.clone());
        env.storage()
            .persistent()
            .get(&DataKey::IssuerMemoHash(invoice_id))
    }

    /// Returns the purchase-order hash recorded when the invoice was created
    /// with [`Self::create_with_po_hash`], or `None` when none was supplied
    /// (issue #1142).
    ///
    /// # Errors
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    pub fn get_purchase_order_hash(env: Env, invoice_id: BytesN<32>) -> Option<BytesN<32>> {
        Self::get_invoice(&env, invoice_id.clone());
        env.storage()
            .persistent()
            .get(&DataKey::PurchaseOrderHash(invoice_id))
    }

    /// Alias for [`Self::get_memo_hash`] (issue #1141).
    pub fn get_issuer_memo_hash(env: Env, invoice_id: BytesN<32>) -> Option<BytesN<32>> {
        Self::get_memo_hash(env, invoice_id)
    }

    /// Returns whether the invoice could be defaulted right now, and why not
    /// when it could not.
    ///
    /// The eligibility rule is exactly the one [`Self::trigger_default`]
    /// enforces: the status must be `Funded`, `Active`, or `Confirmed`, and
    /// the ledger timestamp must be strictly greater than
    /// `due_date + default_grace_seconds`. This is a read-only view; it never
    /// fails on an ineligible invoice, it reports the reason instead
    /// (issue #1149).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    /// * `InvoiceError::MathOverflow` if adding the configured grace period to
    ///   the due date overflows, matching `trigger_default`.
    ///
    /// # Returns
    /// * [`DefaultEligibility`] - `eligible` plus the blocking
    ///   [`DefaultEligibilityReason`] when it is `false`.
    ///
    /// # Example
    /// ```ignore
    /// let eligibility = client.get_default_eligibility(&invoice_id);
    /// if eligibility.eligible { client.trigger_default(&invoice_id); }
    /// ```
    pub fn get_default_eligibility(env: Env, invoice_id: BytesN<32>) -> DefaultEligibility {
        let invoice = Self::get_invoice(&env, invoice_id);

        let defaultable_status = invoice.status == InvoiceStatus::Funded
            || invoice.status == InvoiceStatus::Active
            || invoice.status == InvoiceStatus::Confirmed;
        if !defaultable_status {
            return DefaultEligibility {
                eligible: false,
                reason: DefaultEligibilityReason::InvalidStatus,
            };
        }

        let grace_seconds: u64 = env
            .storage()
            .instance()
            .get(&DataKey::DefaultGraceSeconds)
            .unwrap_or(DEFAULT_GRACE_SECONDS);
        let default_after = invoice
            .due_date
            .checked_add(grace_seconds)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::MathOverflow));
        if env.ledger().timestamp() <= default_after {
            return DefaultEligibility {
                eligible: false,
                reason: DefaultEligibilityReason::DueDateNotPassed,
            };
        }

        DefaultEligibility {
            eligible: true,
            reason: DefaultEligibilityReason::Eligible,
        }
    }

    /// Attaches a 32-byte proof-of-delivery evidence hash to a shipped
    /// invoice.
    ///
    /// Only the hash is recorded on-chain — the delivery documents themselves
    /// stay off-chain, so participants get a tamper-evident commitment to
    /// their evidence without exposing its contents (issue #1162).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The shipped invoice the evidence belongs to.
    /// * `actor` - The buyer or issuer attaching the hash.
    /// * `evidence_hash` - 32-byte hash of the delivery evidence. The all-zero
    ///   hash is rejected as a placeholder.
    ///
    /// # Auth
    /// Requires authorization from `actor`, which must be the invoice's buyer
    /// or issuer.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    /// * `InvoiceError::NotAuthorized` if `actor` is neither issuer nor buyer.
    /// * `InvoiceError::InvalidStatusTransition` if the invoice has not been
    ///   shipped (or is no longer `Active`/`Confirmed`).
    /// * `InvoiceError::InvalidEvidenceHash` if `evidence_hash` is all zeros.
    /// * `InvoiceError::EvidenceAlreadyRecorded` if this party already
    ///   recorded evidence for this invoice. Each party has its own write-once
    ///   slot (issue #1433); the issuer's slot also covers a legacy single-slot
    ///   entry written before per-party slots existed.
    ///
    /// # Returns
    /// * `bool` - `true` when the hash is recorded.
    ///
    /// # Events
    /// Emits `delivery_evidence_recorded` with topics
    /// `(invoice_id, actor)` and the hash as data. `actor` identifies the
    /// recording party (issuer or buyer).
    ///
    /// # Example
    /// ```ignore
    /// client.record_delivery_evidence(&invoice_id, &buyer, &evidence_hash);
    /// ```
    pub fn record_delivery_evidence(
        env: Env,
        invoice_id: BytesN<32>,
        actor: Address,
        evidence_hash: BytesN<32>,
    ) -> bool {
        require_not_paused(&env);
        actor.require_auth();

        let invoice = Self::get_invoice(&env, invoice_id.clone());
        let party = if actor == invoice.issuer {
            RegistryRole::Issuer
        } else if actor == invoice.buyer {
            RegistryRole::Buyer
        } else {
            panic_with_error!(&env, InvoiceError::NotAuthorized);
        };
        // Evidence can only be attached after shipment, i.e. while the
        // invoice is Active or Confirmed.
        if invoice.shipped_at.is_none()
            || (invoice.status != InvoiceStatus::Active
                && invoice.status != InvoiceStatus::Confirmed)
        {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }
        if evidence_hash == BytesN::from_array(&env, &[0u8; 32]) {
            panic_with_error!(&env, InvoiceError::InvalidEvidenceHash);
        }

        let party_key = DataKey::DeliveryEvidenceByParty(invoice_id.clone(), party);
        let legacy_key = DataKey::DeliveryEvidence(invoice_id.clone());
        // Each party may record only once. A legacy single-slot entry is
        // treated as the issuer's/first entry, so the issuer cannot overwrite
        // it while the buyer can still add their own slot.
        let already_recorded = env.storage().persistent().has(&party_key)
            || (party == RegistryRole::Issuer && env.storage().persistent().has(&legacy_key));
        if already_recorded {
            panic_with_error!(&env, InvoiceError::EvidenceAlreadyRecorded);
        }
        env.storage().persistent().set(&party_key, &evidence_hash);
        bump_persistent(&env, &party_key);
        Self::extend_instance_ttl(&env);

        events::delivery_evidence_recorded(&env, &invoice_id, &actor, &evidence_hash);
        true
    }

    /// Returns the proof-of-delivery evidence hash attached to an invoice.
    ///
    /// Legacy-compatible single-value view (issue #1162). New records are
    /// stored per party (issue #1433); this view returns the issuer's entry
    /// when present, otherwise a legacy single-slot entry, otherwise the
    /// buyer's entry. Use [`Self::get_delivery_evidence_record`] to read both
    /// parties in one call.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `Option<BytesN<32>>` - The evidence hash, or `None` until one is
    ///   attached with [`Self::record_delivery_evidence`].
    ///
    /// # Example
    /// ```ignore
    /// let evidence = client.get_delivery_evidence(&invoice_id);
    /// ```
    pub fn get_delivery_evidence(env: Env, invoice_id: BytesN<32>) -> Option<BytesN<32>> {
        Self::get_invoice(&env, invoice_id.clone());
        let record = Self::get_delivery_evidence_record(env, invoice_id);
        record.issuer.or(record.buyer)
    }

    /// Returns both parties' proof-of-delivery evidence hashes for an invoice
    /// (issue #1433).
    ///
    /// A legacy single-slot entry written before per-party slots existed is
    /// reported in `issuer` (the issuer's/first entry).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * [`DeliveryEvidenceRecord`] - `issuer` and `buyer` slots, each
    ///   `None` until that party records evidence.
    pub fn get_delivery_evidence_record(
        env: Env,
        invoice_id: BytesN<32>,
    ) -> DeliveryEvidenceRecord {
        Self::get_invoice(&env, invoice_id.clone());
        let legacy: Option<BytesN<32>> = env
            .storage()
            .persistent()
            .get(&DataKey::DeliveryEvidence(invoice_id.clone()));
        let issuer_slot: Option<BytesN<32>> =
            env.storage()
                .persistent()
                .get(&DataKey::DeliveryEvidenceByParty(
                    invoice_id.clone(),
                    RegistryRole::Issuer,
                ));
        let buyer_slot: Option<BytesN<32>> =
            env.storage()
                .persistent()
                .get(&DataKey::DeliveryEvidenceByParty(
                    invoice_id,
                    RegistryRole::Buyer,
                ));
        DeliveryEvidenceRecord {
            issuer: issuer_slot.or(legacy),
            buyer: buyer_slot,
        }
    }

    /// Returns one party's proof-of-delivery evidence hash for an invoice
    /// (issue #1433).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    /// * `party` - [`RegistryRole::Issuer`] or [`RegistryRole::Buyer`].
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `Option<BytesN<32>>` - That party's evidence hash, or `None` until
    ///   they record it. The issuer's slot falls back to a legacy single-slot
    ///   entry.
    pub fn get_delivery_evidence_for_party(
        env: Env,
        invoice_id: BytesN<32>,
        party: RegistryRole,
    ) -> Option<BytesN<32>> {
        let record = Self::get_delivery_evidence_record(env, invoice_id);
        match party {
            RegistryRole::Issuer => record.issuer,
            RegistryRole::Buyer => record.buyer,
        }
    }

    /// Repays an invoice in partial installments or in full.
    ///
    /// Transfers `amount` from the buyer into escrow. If the cumulative
    /// repayment is less than `face_value`, the invoice keeps its current
    /// status: `repaid_amount` and `remaining_balance` are updated and
    /// `partial_repayment_received` is emitted. Once the cumulative repayment
    /// reaches `face_value`, escrow releases the funds to the pool, the pool's
    /// repayment accounting is updated, the invoice transitions to `Repaid`,
    /// and `invoice_repaid` plus `repayment_receipt` are emitted (issue #1267).
    ///
    /// Yield accrues linearly from `funded_at` to `due_date`, capped at the
    /// full discount (`face_value - funded_amount`). At or after maturity
    /// (including a zero-length term), the pool earns exactly that discount
    /// and the buyer receives no refund; late repayment adds no extra yield.
    /// Before maturity, the unearned discount is refunded to the buyer.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice being repaid.
    /// * `amount` - The installment to pay. Must be greater than zero and no
    ///   greater than the invoice's `remaining_balance`.
    ///
    /// # Auth
    /// Requires authorization from the invoice's buyer.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found, or if the
    ///   invoice has no recorded escrow, funding pool, or funding timestamp.
    /// * `InvoiceError::InvalidStatusTransition` if invoice status is not
    ///   `Funded`, `Active`, or `Confirmed`.
    /// * `InvoiceError::InvalidAmount` if `amount` is zero.
    /// * `InvoiceError::RepaymentExceedsBalance` if `amount` exceeds the
    ///   invoice's `remaining_balance`.
    /// * `InvoiceError::CrossContractCallFailed` if token transfer, escrow, or
    ///   pool repayment accounting fails.
    /// * `InvoiceError::MathOverflow` if the running totals would overflow.
    ///
    /// # Returns
    /// * `bool` - `true` when the installment was recorded and, if it cleared
    ///   the balance, the invoice was settled.
    ///
    /// # Example
    /// ```ignore
    /// client.repay_partial(&invoice_id, &500_000_000);
    /// ```
    pub fn repay_partial(env: Env, invoice_id: BytesN<32>, amount: u128) -> bool {
        require_not_paused(&env);
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        invoice.buyer.require_auth();
        if invoice.status != InvoiceStatus::Funded
            && invoice.status != InvoiceStatus::Active
            && invoice.status != InvoiceStatus::Confirmed
        {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }

        if amount == 0 {
            panic_with_error!(&env, InvoiceError::InvalidAmount);
        }

        if amount > invoice.remaining_balance {
            panic_with_error!(&env, InvoiceError::RepaymentExceedsBalance);
        }

        let escrow: Address = env
            .storage()
            .instance()
            .get(&DataKey::EscrowContract)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));

        let token = token::Client::new(&env, &invoice.funding_asset);
        // Step 1: buyer transfers amount into escrow
        if !matches!(
            token.try_transfer(&invoice.buyer, &escrow, &(amount as i128)),
            Ok(Ok(()))
        ) {
            panic_with_error!(&env, InvoiceError::CrossContractCallFailed);
        }

        let new_repaid_amount = invoice
            .repaid_amount
            .checked_add(amount)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::MathOverflow));
        let new_remaining = invoice
            .remaining_balance
            .checked_sub(amount)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::MathOverflow));

        if new_remaining > 0 {
            let mut updated = invoice;
            updated.repaid_amount = new_repaid_amount;
            updated.remaining_balance = new_remaining;
            Self::save_invoice(&env, inv_key, &updated);
            Self::extend_instance_ttl(&env);

            events::partial_repayment_received(&env, &invoice_id, amount, new_remaining);
            true
        } else {
            let pool: Address = invoice
                .funding_pool
                .clone()
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
            let face_value = invoice.face_value;
            let funded_amount = invoice.funded_amount;

            let now = env.ledger().timestamp();
            let funded_at = invoice
                .funded_at
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
            let discount = face_value.saturating_sub(funded_amount);
            let term = invoice.due_date.saturating_sub(funded_at);
            let elapsed = now.saturating_sub(funded_at);
            // Stop accrual at maturity before multiplying: late repayment
            // cannot earn more than the discount or overflow on elapsed time.
            let earned_by_pool = if term == 0 || elapsed >= term {
                discount
            } else {
                discount
                    .checked_mul(elapsed as u128)
                    .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::MathOverflow))
                    / (term as u128)
            };
            let refund_to_buyer = discount - earned_by_pool;

            // Step 2: escrow releases full face_value back to pool
            let mut escrow_args = Vec::new(&env);
            escrow_args.push_back(invoice_id.clone().into_val(&env));
            escrow_args.push_back(face_value.into_val(&env));
            let escrow_released: bool =
                env.invoke_contract(&escrow, &Symbol::new(&env, "release_to_pool"), escrow_args);
            if !escrow_released {
                panic_with_error!(&env, InvoiceError::CrossContractCallFailed);
            }

            // Step 3: notify pool to update its internal accounting
            let mut args = Vec::new(&env);
            args.push_back(invoice_id.clone().into_val(&env));
            args.push_back(face_value.into_val(&env));
            args.push_back(refund_to_buyer.into_val(&env));
            args.push_back(invoice.buyer.into_val(&env));
            let repayment_recorded: bool = env.invoke_contract(
                &pool,
                &Symbol::new(&env, "receive_repayment_with_refund"),
                args,
            );
            if !repayment_recorded {
                panic_with_error!(&env, InvoiceError::CrossContractCallFailed);
            }

            let prev_status = invoice.status;
            let mut updated = invoice;
            updated.status = InvoiceStatus::Repaid;
            updated.repaid_at = Some(now);
            updated.repaid_amount = new_repaid_amount;
            updated.remaining_balance = 0;
            Self::save_invoice(&env, inv_key, &updated);
            Self::extend_instance_ttl(&env);

            let net_pool_receipt = face_value.saturating_sub(refund_to_buyer);
            let funding_asset = updated.funding_asset.clone();
            move_status_index(&env, &invoice_id, prev_status, InvoiceStatus::Repaid);
            events::invoice_repaid(&env, &invoice_id, updated.face_value);
            events::repayment_receipt(
                &env,
                &invoice_id,
                face_value,
                refund_to_buyer,
                net_pool_receipt,
                &funding_asset,
                now,
            );
            true
        }
    }

    /// Repays a confirmed invoice, transferring funds to the pool.
    ///
    /// Settles the invoice's outstanding balance in a single call by
    /// delegating to [`Self::repay_partial`] with the invoice's full
    /// `remaining_balance`. An invoice that already received partial
    /// repayments therefore only pulls the remainder from the buyer.
    /// Yield is capped at the full discount at `due_date`, as documented in
    /// [`Self::repay_partial`]; later settlement does not increase it.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice being repaid.
    ///
    /// # Auth
    /// Requires authorization from the invoice's buyer.
    ///
    /// # Panics
    /// See [`Self::repay_partial`]; this function adds no checks of its own.
    ///
    /// # Returns
    /// * `bool` - `true` when repayment is completed.
    ///
    /// # Example
    /// ```ignore
    /// client.repay(&invoice_id);
    /// ```
    pub fn repay(env: Env, invoice_id: BytesN<32>) -> bool {
        require_not_paused(&env);
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        Self::repay_partial(env, invoice_id, invoice.remaining_balance)
    }

    /// Repays a confirmed invoice before its due date, returning the
    /// pro-rated discount to the buyer.
    ///
    /// Early repayment settles the invoice in full (via escrow → pool, the
    /// same fund route as [`Self::repay`]) before maturity. Instead of the
    /// buyer owning the full unbilled discount, the pool only earns the
    /// discount for the portion of the term that has already elapsed; the
    /// remaining discount is refunded back to the buyer. On success, emits
    /// both `invoice_repaid` and `repayment_receipt` with gross payment,
    /// buyer refund, net pool receipt, funding asset, and ledger timestamp
    /// (issue #1267). This function must be called before `due_date` — once
    /// the invoice is due, use [`Self::repay`] instead.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice being repaid early.
    ///
    /// # Auth
    /// Requires authorization from the invoice's buyer.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found, or if the
    ///   invoice has no recorded funding pool or funding timestamp.
    /// * `InvoiceError::InvalidStatusTransition` if invoice status is not
    ///   `Confirmed`, or if `now >= due_date` (an early repayment must happen
    ///   strictly before the due date).
    /// * `InvoiceError::CrossContractCallFailed` if token transfer, escrow, or pool
    ///   repayment accounting fails.
    ///
    /// # Returns
    /// * `bool` - `true` when early repayment is completed.
    ///
    /// # Example
    /// ```ignore
    /// client.repay_early(&invoice_id);
    /// ```
    pub fn repay_early(env: Env, invoice_id: BytesN<32>) -> bool {
        require_not_paused(&env);
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        invoice.buyer.require_auth();
        let _prev_status = invoice.status;
        if invoice.status != InvoiceStatus::Confirmed {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }

        let pool: Address = invoice
            .funding_pool
            .clone()
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));

        let face_value = invoice.face_value;
        let funded_amount = invoice.funded_amount;
        let discount = face_value.saturating_sub(funded_amount);

        let funded_at = invoice
            .funded_at
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        let now = env.ledger().timestamp();
        if now >= invoice.due_date {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }

        let _prev_status = invoice.status;
        let term = invoice.due_date.saturating_sub(funded_at);
        let elapsed = now.saturating_sub(funded_at);

        let earned_by_pool = if term == 0 {
            discount
        } else {
            discount
                .checked_mul(elapsed as u128)
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::MathOverflow))
                / (term as u128)
        };
        let refund_to_buyer = discount.saturating_sub(earned_by_pool);

        let buyer = invoice.buyer.clone();
        let funding_asset = invoice.funding_asset.clone();

        // Route repayment through escrow so escrow remains the secure
        // intermediary for all fund movements (fixes issue #59).
        // Flow: buyer → escrow → pool (via escrow::release_to_pool)
        let escrow: Address = env
            .storage()
            .instance()
            .get(&DataKey::EscrowContract)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));

        let token = token::Client::new(&env, &funding_asset);
        // Step 1: buyer transfers face_value into escrow
        if !matches!(
            token.try_transfer(&buyer, &escrow, &(face_value as i128)),
            Ok(Ok(()))
        ) {
            panic_with_error!(&env, InvoiceError::CrossContractCallFailed);
        }

        // Step 2: escrow releases face_value back to pool
        let mut escrow_args = Vec::new(&env);
        escrow_args.push_back(invoice_id.clone().into_val(&env));
        escrow_args.push_back(face_value.into_val(&env));
        let escrow_released: bool =
            env.invoke_contract(&escrow, &Symbol::new(&env, "release_to_pool"), escrow_args);
        if !escrow_released {
            panic_with_error!(&env, InvoiceError::CrossContractCallFailed);
        }

        // Step 3: notify pool to update its internal accounting
        let mut args = Vec::new(&env);
        args.push_back(invoice_id.clone().into_val(&env));
        args.push_back(face_value.into_val(&env));
        args.push_back(refund_to_buyer.into_val(&env));
        args.push_back(buyer.into_val(&env));
        let repayment_recorded: bool = env.invoke_contract(
            &pool,
            &Symbol::new(&env, "receive_repayment_with_refund"),
            args,
        );
        if !repayment_recorded {
            panic_with_error!(&env, InvoiceError::CrossContractCallFailed);
        }

        let mut updated = invoice;
        updated.status = InvoiceStatus::Repaid;
        updated.repaid_at = Some(now);
        updated.repaid_amount = face_value;
        updated.remaining_balance = 0;
        Self::save_invoice(&env, inv_key, &updated);
        Self::extend_instance_ttl(&env);

        let net_pool_receipt = face_value.saturating_sub(refund_to_buyer);
        move_status_index(
            &env,
            &invoice_id,
            InvoiceStatus::Confirmed,
            InvoiceStatus::Repaid,
        );
        events::invoice_repaid(&env, &invoice_id, updated.face_value);
        events::repayment_receipt(
            &env,
            &invoice_id,
            face_value,
            refund_to_buyer,
            net_pool_receipt,
            &funding_asset,
            now,
        );
        true
    }

    /// Triggers default after an invoice's due date and grace period have passed.
    ///
    /// Default is permitted only when `now > due_date + default_grace_seconds`.
    /// The grace period defaults to [`DEFAULT_GRACE_SECONDS`] and can be
    /// changed by the contract admin with `set_default_grace_seconds`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to default.
    ///
    /// # Auth
    /// No authorization is required. Anyone may trigger a default once the due
    /// date and configured grace period have passed. This removes the
    /// single-point-of-failure risk of an admin-only gate and ensures LP loss
    /// recognition is timely.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice or funding pool cannot be found.
    /// * `InvoiceError::InvalidStatusTransition` if invoice is not `Funded`, `Active`, or `Confirmed`.
    /// * `InvoiceError::DueDateNotPassed` if `now <= due_date + default_grace_seconds`.
    /// * `InvoiceError::MathOverflow` if adding the grace period to the due date overflows.
    /// * `InvoiceError::CrossContractCallFailed` if the pool returns `false` from
    ///   `handle_default`.
    ///
    /// # Returns
    /// * `bool` - `true` when default processing succeeds.
    ///
    /// # Example
    /// ```ignore
    /// client.trigger_default(&invoice_id);
    /// ```
    pub fn trigger_default(env: Env, invoice_id: BytesN<32>) -> bool {
        require_not_paused(&env);
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));

        let valid_transition = invoice.status == InvoiceStatus::Funded
            || invoice.status == InvoiceStatus::Active
            || invoice.status == InvoiceStatus::Confirmed;
        if !valid_transition {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }
        let grace_seconds: u64 = env
            .storage()
            .instance()
            .get(&DataKey::DefaultGraceSeconds)
            .unwrap_or(DEFAULT_GRACE_SECONDS);
        let default_after = invoice
            .due_date
            .checked_add(grace_seconds)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::MathOverflow));
        if env.ledger().timestamp() <= default_after {
            panic_with_error!(&env, InvoiceError::DueDateNotPassed);
        }

        let prev_status = invoice.status;

        let pool: Address = invoice
            .funding_pool
            .clone()
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        let mut args = Vec::new(&env);
        args.push_back(invoice_id.clone().into_val(&env));
        let default_handled: bool =
            env.invoke_contract(&pool, &Symbol::new(&env, "handle_default"), args);
        if !default_handled {
            panic_with_error!(&env, InvoiceError::CrossContractCallFailed);
        }

        let current: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        if current.status == prev_status {
            invoice.status = InvoiceStatus::Defaulted;
            Self::save_invoice(&env, inv_key, &invoice);
            Self::extend_instance_ttl(&env);
            move_status_index(&env, &invoice_id, prev_status, InvoiceStatus::Defaulted);
            events::invoice_defaulted(&env, &invoice_id);
        }
        true
    }

    /// Sets the delay after an invoice's due date before it may be defaulted.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `seconds` - The grace period in seconds.
    ///
    /// # Auth
    /// Requires authorization from the contract admin.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract admin is unavailable.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    pub fn set_default_grace_seconds(env: Env, seconds: u64) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::DefaultGraceSeconds, &seconds);
        events::default_grace_seconds_set(&env, seconds);
        Self::extend_instance_ttl(&env);
    }

    /// Returns the configured delay after an invoice's due date before it may be defaulted.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `u64` - The grace period in seconds, or [`DEFAULT_GRACE_SECONDS`] if unset.
    pub fn get_default_grace_seconds(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::DefaultGraceSeconds)
            .unwrap_or(DEFAULT_GRACE_SECONDS)
    }

    /// Marks an invoice as defaulted, called by the pool contract during
    /// default processing.
    ///
    /// This function is invoked as a cross-contract call from
    /// `pool.handle_default()` and is responsible for persisting the
    /// `Defaulted` status on the invoice record, updating the status index,
    /// and emitting the `invoice_defaulted` event.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to mark as defaulted.
    ///
    /// # Auth
    /// Requires authorization from the invoice's funding pool contract
    /// (retrieved from the invoice record's `funding_pool` field).
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found or has no
    ///   recorded funding pool.
    /// * `InvoiceError::InvalidStatusTransition` if the invoice status is not
    ///   `Funded`, `Active`, or `Confirmed` (or already `Defaulted`, which is
    ///   accepted as a no-op for idempotency).
    ///
    /// # Returns
    /// * `bool` - `true` when the invoice is marked as defaulted.
    ///
    /// # Example
    /// ```ignore
    /// client.mark_defaulted(&invoice_id);
    /// ```
    pub fn mark_defaulted(env: Env, invoice_id: BytesN<32>) -> bool {
        require_not_paused(&env);
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));

        let pool: Address = invoice
            .funding_pool
            .clone()
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        pool.require_auth();

        // Allow transition from Funded, Active, or Confirmed to Defaulted.
        // If already Defaulted, treat as a no-op for idempotency (e.g., when
        // trigger_default already performed the transition before calling
        // pool.handle_default).
        let valid_transition = invoice.status == InvoiceStatus::Funded
            || invoice.status == InvoiceStatus::Active
            || invoice.status == InvoiceStatus::Confirmed;
        if !valid_transition {
            if invoice.status == InvoiceStatus::Defaulted {
                return true;
            }
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }

        let prev_status = invoice.status;
        invoice.status = InvoiceStatus::Defaulted;
        Self::save_invoice(&env, inv_key, &invoice);
        Self::extend_instance_ttl(&env);

        move_status_index(&env, &invoice_id, prev_status, InvoiceStatus::Defaulted);
        events::invoice_defaulted(&env, &invoice_id);
        true
    }

    pub fn set_expiry_window(env: Env, window: u64) {
        require_not_paused(&env);
        if window > 31_536_000u64 {
            panic_with_error!(&env, InvoiceError::InvalidExpiryWindow);
        }
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::ExpiryWindow, &window);
        events::expiry_window_set(&env, window);
        Self::extend_instance_ttl(&env);
    }

    /// Enables or disables the optional buyer acknowledgement gate for future listings.
    ///
    /// Acknowledgement is disabled by default for backwards compatibility.
    /// Disabling the gate never changes invoices already listed.
    pub fn set_buyer_acknowledgement(env: Env, required: bool) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::BuyerAcknowledgementRequired, &required);
        events::buyer_acknowledgement_set(&env, required);
        Self::extend_instance_ttl(&env);
    }

    /// Returns whether buyer acknowledgement is required before listing.
    /// Defaults to `false` so existing contracts and workflows remain valid.
    pub fn get_buyer_acknowledgement(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::BuyerAcknowledgementRequired)
            .unwrap_or(false)
    }

    /// Records the invoice buyer's acknowledgement before financing listing.
    ///
    /// The buyer is derived from the invoice and must authorize this call.
    /// Repeating an acknowledgement while the invoice is still `Created` is
    /// idempotent and emits no additional event.
    pub fn acknowledge_listing(env: Env, invoice_id: BytesN<32>) -> bool {
        require_not_paused(&env);
        let invoice = Self::get_invoice(&env, invoice_id.clone());
        if invoice.status != InvoiceStatus::Created {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }
        invoice.buyer.require_auth();
        let key = DataKey::BuyerListingAcknowledgement(invoice_id.clone());
        if env
            .storage()
            .persistent()
            .get::<_, bool>(&key)
            .unwrap_or(false)
        {
            return true;
        }
        env.storage().persistent().set(&key, &true);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        events::buyer_listing_acknowledged(&env, &invoice_id, &invoice.buyer);
        Self::extend_instance_ttl(&env);
        true
    }

    fn has_buyer_listing_acknowledged(env: &Env, invoice_id: &BytesN<32>) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::BuyerListingAcknowledgement(invoice_id.clone()))
            .unwrap_or(false)
    }

    /// Returns the current listing expiry window in seconds.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `u64` - The expiry window in seconds. Defaults to 7 days
    ///   ([`DEFAULT_LISTING_EXPIRY_WINDOW_SECONDS`]) if unset.
    ///
    /// # Example
    /// ```ignore
    /// let window = client.get_expiry_window();
    /// ```
    pub fn get_expiry_window(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::ExpiryWindow)
            .unwrap_or(DEFAULT_LISTING_EXPIRY_WINDOW_SECONDS)
    }

    /// Sets the maximum invoice lifetime (in seconds) enforced at creation time.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `lifetime` - Maximum duration between invoice creation and due date, in seconds.
    ///
    /// # Auth
    /// Requires authorization from the contract admin.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract is not initialized.
    /// * `InvoiceError::InvalidConfiguration` if `lifetime == 0` or exceeds [`MAX_INVOICE_LIFETIME_SECONDS`].
    pub fn set_max_invoice_lifetime(env: Env, lifetime: u64) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();

        if lifetime == 0 || lifetime > MAX_INVOICE_LIFETIME_SECONDS {
            panic_with_error!(&env, InvoiceError::InvalidConfiguration);
        }

        env.storage()
            .instance()
            .set(&DataKey::MaxInvoiceLifetime, &lifetime);
        events::max_invoice_lifetime_set(&env, lifetime);
        Self::extend_instance_ttl(&env);
    }

    /// Returns the currently enforced maximum invoice lifetime in seconds.
    ///
    /// Defaults to [`MAX_INVOICE_LIFETIME_SECONDS`] (~10 years) if not explicitly set.
    /// Unit: seconds.
    pub fn get_max_invoice_lifetime(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::MaxInvoiceLifetime)
            .unwrap_or(MAX_INVOICE_LIFETIME_SECONDS)
    }

    /// Sets the maximum permitted attestation risk score (in basis points,
    /// `0..=10_000`) for future `list_for_financing` calls (issue #1265).
    ///
    /// Already-listed invoices are unaffected when the cap is lowered.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `max_risk_score` - Maximum risk score in basis points (`0..=10_000`).
    ///
    /// # Auth
    /// Requires authorization from the contract admin.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract admin is not set.
    /// * `InvoiceError::InvalidRiskScore` if `max_risk_score > 10_000`.
    pub fn set_max_listing_risk_score(env: Env, max_risk_score: u32) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();

        if max_risk_score > DEFAULT_MAX_LISTING_RISK_SCORE {
            panic_with_error!(&env, InvoiceError::InvalidRiskScore);
        }

        env.storage()
            .instance()
            .set(&DataKey::MaxListingRiskScore, &max_risk_score);
        events::max_listing_risk_score_set(&env, max_risk_score);
        Self::extend_instance_ttl(&env);
    }

    /// Returns the maximum permitted attestation risk score (in basis points)
    /// for `list_for_financing` (issue #1265).
    ///
    /// Defaults to [`DEFAULT_MAX_LISTING_RISK_SCORE`] (`10_000`) when unset.
    pub fn get_max_listing_risk_score(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::MaxListingRiskScore)
            .unwrap_or(DEFAULT_MAX_LISTING_RISK_SCORE)
    }

    /// Sets the maximum cumulative due-date extension window (in seconds)
    /// permitted by [`Self::extend_due_date`] (issue #1266).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `max_extension` - Maximum cumulative extension in seconds
    ///   (`1..=MAX_DUE_DATE_EXTENSION_SECONDS`).
    ///
    /// # Auth
    /// Requires authorization from the contract admin.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract admin is not set.
    /// * `InvoiceError::InvalidConfiguration` if `max_extension == 0` or
    ///   exceeds [`MAX_DUE_DATE_EXTENSION_SECONDS`].
    pub fn set_max_due_date_extension(env: Env, max_extension: u64) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();

        if max_extension == 0 || max_extension > MAX_DUE_DATE_EXTENSION_SECONDS {
            panic_with_error!(&env, InvoiceError::InvalidConfiguration);
        }

        env.storage()
            .instance()
            .set(&DataKey::MaxDueDateExtension, &max_extension);
        events::max_due_date_extension_set(&env, max_extension);
        Self::extend_instance_ttl(&env);
    }

    /// Returns the maximum cumulative due-date extension window in seconds
    /// enforced by [`Self::extend_due_date`] (issue #1266).
    ///
    /// Defaults to [`DEFAULT_MAX_DUE_DATE_EXTENSION_SECONDS`] (90 days) if
    /// unset.
    pub fn get_max_due_date_extension(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::MaxDueDateExtension)
            .unwrap_or(DEFAULT_MAX_DUE_DATE_EXTENSION_SECONDS)
    }

    /// Extends an invoice's `due_date` with mutual issuer and buyer approval
    /// before repayment or default (issue #1266).
    ///
    /// Only `due_date` changes; `face_value`, `discount_bps`, `funded_amount`,
    /// `remaining_balance`, and `status` remain unchanged. To prevent unbounded
    /// repeated extensions, the invoice's original pre-extension due date is
    /// recorded in `DataKey::OriginalDueDate(invoice_id)` on the first
    /// extension, and every `new_due_date` must satisfy
    /// `new_due_date <= original_due_date + get_max_due_date_extension()`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice whose due date is being extended.
    /// * `new_due_date` - The proposed Unix timestamp (seconds), strictly
    ///   greater than both the current `due_date` and the ledger timestamp.
    ///
    /// # Auth
    /// Requires authorization from both the invoice's `issuer` and `buyer`.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice does not exist.
    /// * `InvoiceError::InvalidStatusTransition` if the invoice is already in
    ///   a terminal state (`Repaid`, `Defaulted`, `Expired`, or `Cancelled`).
    /// * `InvoiceError::InvalidDueDate` if `new_due_date <= invoice.due_date`
    ///   or `new_due_date <= env.ledger().timestamp()`.
    /// * `InvoiceError::DueDateExtensionExceeded` if `new_due_date` exceeds
    ///   `original_due_date + get_max_due_date_extension()`.
    /// * `InvoiceError::MathOverflow` if `original_due_date + max_extension`
    ///   overflows `u64`.
    ///
    /// # Events
    /// Emits `due_date_extended` with topics `(due_date_extended, invoice_id)`
    /// and payload `(old_due_date, new_due_date)`.
    ///
    /// # Returns
    /// * `bool` - `true` when the due date is updated.
    pub fn extend_due_date(env: Env, invoice_id: BytesN<32>, new_due_date: u64) -> bool {
        require_not_paused(&env);
        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));

        invoice.issuer.require_auth();
        invoice.buyer.require_auth();

        let extendable_status = matches!(
            invoice.status,
            InvoiceStatus::Created
                | InvoiceStatus::Listed
                | InvoiceStatus::Funded
                | InvoiceStatus::Active
                | InvoiceStatus::Confirmed
        );
        if !extendable_status {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }

        let now = env.ledger().timestamp();
        if new_due_date <= invoice.due_date || new_due_date <= now {
            panic_with_error!(&env, InvoiceError::InvalidDueDate);
        }

        let orig_key = DataKey::OriginalDueDate(invoice_id.clone());
        let stored_original: Option<u64> = env.storage().persistent().get(&orig_key);
        let original_due_date = stored_original.unwrap_or(invoice.due_date);
        let max_extension = Self::get_max_due_date_extension(env.clone());
        let max_allowed_due_date = original_due_date
            .checked_add(max_extension)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::MathOverflow));
        if new_due_date > max_allowed_due_date {
            panic_with_error!(&env, InvoiceError::DueDateExtensionExceeded);
        }

        if stored_original.is_none() {
            env.storage()
                .persistent()
                .set(&orig_key, &original_due_date);
        }
        env.storage()
            .persistent()
            .extend_ttl(&orig_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        let old_due_date = invoice.due_date;
        invoice.due_date = new_due_date;
        Self::save_invoice(&env, inv_key, &invoice);
        Self::extend_instance_ttl(&env);

        events::due_date_extended(&env, &invoice_id, old_due_date, new_due_date);
        true
    }

    /// Expires a listing whose expiry window has passed.
    ///
    /// Callable by the invoice's stored issuer or the contract admin — the
    /// same dual-caller pattern as `confirm_delivery` and escrow's
    /// `handle_default`: `caller` must explicitly authorize, and is then
    /// verified against the stored issuer and admin. The previous
    /// `try_invoke_contract`-based issuer probe (a private `check_auth`
    /// self-call) violated Soroban's no-re-entry rule under real signatures,
    /// so the issuer path could never authenticate outside mocked tests.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice whose listing should be expired.
    /// * `caller` - The address authorizing the expiry (issuer or admin).
    ///
    /// # Auth
    /// Requires authorization from `caller`, who must be the invoice's stored
    /// issuer or the stored admin address.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice or admin cannot be found.
    /// * `InvoiceError::InvalidStatusTransition` if invoice status is not `Listed`.
    /// * `InvoiceError::NotAuthorized` if `caller` is neither the issuer nor the admin.
    /// * `InvoiceError::ListingNotExpired` if `now < listed_at + expiry_window`.
    /// * `InvoiceError::MathOverflow` if `listed_at + expiry_window` overflows.
    ///
    /// # Returns
    /// * `bool` - `true` when the listing is expired.
    ///
    /// # Example
    /// ```ignore
    /// client.expire_listing(&invoice_id, &issuer);
    /// ```
    pub fn expire_listing(env: Env, invoice_id: BytesN<32>, caller: Address) -> bool {
        require_not_paused(&env);
        caller.require_auth();

        let inv_key = DataKey::Invoice(invoice_id.clone());
        let mut invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));

        if invoice.status != InvoiceStatus::Listed {
            panic_with_error!(&env, InvoiceError::InvalidStatusTransition);
        }

        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));

        if caller != invoice.issuer && caller != admin {
            panic_with_error!(&env, InvoiceError::NotAuthorized);
        }

        if !listing_expiry_preview(&env, &invoice).is_expired {
            panic_with_error!(&env, InvoiceError::ListingNotExpired);
        }

        let prev_status = invoice.status;
        invoice.status = InvoiceStatus::Expired;
        Self::save_invoice(&env, inv_key, &invoice);
        Self::extend_instance_ttl(&env);

        move_status_index(&env, &invoice_id, prev_status, InvoiceStatus::Expired);
        events::invoice_expired(&env, &invoice_id);
        true
    }

    /// Returns the status code of an invoice.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `u32` - The invoice status as a numeric code.
    ///
    /// # Example
    /// ```ignore
    /// let status = client.get_status(&invoice_id);
    /// ```
    pub fn get_status(env: Env, invoice_id: BytesN<32>) -> u32 {
        Self::get_invoice(&env, invoice_id).status as u32
    }

    /// Returns `true` when `invoice_id` is currently a member of `status`'s
    /// index.
    ///
    /// Backed by [`DataKey::StatusMembership`], so the check is O(1): a single
    /// persistent-storage read whose cost does not grow with the number of
    /// invoices sharing that status. The marker is written when an invoice
    /// enters a status (`create` / [`Self::list_for_financing`] and every
    /// status transition routed through `move_status_index`) and removed when
    /// it leaves, so a `false` result means the invoice is not — or is no
    /// longer — in that status.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `status` - The status to check membership against.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic. An unknown `invoice_id` simply returns `false`.
    ///
    /// # Returns
    /// * `bool` - `true` if the invoice currently belongs to `status`.
    ///
    /// # Example
    /// ```ignore
    /// let listed = client.has_status_membership(&InvoiceStatus::Listed, &invoice_id);
    /// ```
    pub fn has_status_membership(env: Env, status: InvoiceStatus, invoice_id: BytesN<32>) -> bool {
        read_status_membership(&env, status, &invoice_id)
    }

    /// Returns the face value of an invoice.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `u128` - The invoice face value.
    ///
    /// # Example
    /// ```ignore
    /// let face_value = client.get_face_value(&invoice_id);
    /// ```
    pub fn get_face_value(env: Env, invoice_id: BytesN<32>) -> u128 {
        Self::get_invoice(&env, invoice_id).face_value
    }

    /// Returns the remaining balance to be repaid on an invoice.
    pub fn get_remaining_balance(env: Env, invoice_id: BytesN<32>) -> u128 {
        Self::get_invoice(&env, invoice_id).remaining_balance
    }

    /// Returns the cumulative amount repaid on an invoice.
    pub fn get_repaid_amount(env: Env, invoice_id: BytesN<32>) -> u128 {
        Self::get_invoice(&env, invoice_id).repaid_amount
    }

    /// Returns the amount the buyer still owes on an invoice right now, in the
    /// funding asset's base units (issue #1134).
    ///
    /// Unlike [`Self::get_remaining_balance`], which is the raw stored field
    /// and starts at `face_value` the moment an invoice is created, this view
    /// answers "what is outstanding" for every status, so clients do not have
    /// to reimplement the repayment accounting:
    ///
    /// | Status | Amount due |
    /// | --- | --- |
    /// | `Created`, `Listed` (never funded) | `0` — nothing has been advanced |
    /// | `Expired`, `Cancelled` (never funded) | `0` |
    /// | `Funded`, `Active`, `Confirmed` | `remaining_balance`: `face_value` less every [`Self::repay_partial`] installment |
    /// | `Repaid` | `0` |
    /// | `Defaulted` | `remaining_balance`: the unpaid obligation at default, which no longer accepts repayment through this contract |
    ///
    /// The value never exceeds `face_value`, and while the invoice is
    /// repayable it equals the largest `amount` [`Self::repay_partial`]
    /// accepts.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `u128` - The outstanding amount, or `0` when nothing is owed.
    ///
    /// # Example
    /// ```ignore
    /// let due = client.get_amount_due(&invoice_id);
    /// ```
    pub fn get_amount_due(env: Env, invoice_id: BytesN<32>) -> u128 {
        let invoice = Self::get_invoice(&env, invoice_id);
        match invoice.status {
            InvoiceStatus::Funded
            | InvoiceStatus::Active
            | InvoiceStatus::Confirmed
            | InvoiceStatus::Defaulted => invoice.remaining_balance,
            InvoiceStatus::Created
            | InvoiceStatus::Listed
            | InvoiceStatus::Expired
            | InvoiceStatus::Cancelled
            | InvoiceStatus::Repaid => 0,
        }
    }

    /// Returns the discount basis points for an invoice.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `u32` - The discount rate in basis points.
    ///
    /// # Example
    /// ```ignore
    /// let discount = client.get_discount_bps(&invoice_id);
    /// ```
    pub fn get_discount_bps(env: Env, invoice_id: BytesN<32>) -> u32 {
        Self::get_invoice(&env, invoice_id).discount_bps
    }

    /// Returns (status, face_value, discount_bps) in a single cross-contract call.
    ///
    /// Kept for compatibility with existing off-chain and third-party
    /// consumers. `PoolContract::fund_invoice` no longer uses it: since issue
    /// #833 it reads [`Self::get_funding_context`] instead, which returns
    /// these three fields plus `issuer`, `buyer` and `funding_asset` in one
    /// load.
    ///
    /// # Arguments
    /// - `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// - None.
    ///
    /// # Panics
    /// - If the invoice does not exist (`InvoiceError::NotFound`).
    ///
    /// # Returns
    /// A tuple of `(invoice_status as u32, face_value, discount_bps)`.
    pub fn get_funding_terms(env: Env, invoice_id: BytesN<32>) -> (u32, u128, u32) {
        let invoice: Invoice = env
            .storage()
            .persistent()
            .get(&DataKey::Invoice(invoice_id))
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        (
            invoice.status as u32,
            invoice.face_value,
            invoice.discount_bps,
        )
    }

    /// Returns every invoice field the pool needs to fund, in one call.
    ///
    /// Consolidates the four separate cross-contract reads `fund_invoice`
    /// previously made (`get_funding_terms`, `get_issuer`, `get_buyer`,
    /// `get_funding_asset`) into a single invoice load, cutting the pool's
    /// invoice read calls from four to one (issue #833). Field values are
    /// exactly what the four individual views return for the same invoice;
    /// the view is read-only and performs no storage writes or TTL bumps,
    /// matching the four views it replaces.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found — the same
    ///   error (and same first-failure position) as `get_funding_terms`, the
    ///   first of the four calls this view replaces.
    ///
    /// # Returns
    /// * [`FundingContext`] - `(status, face_value, discount_bps, issuer,
    ///   buyer, funding_asset)` for the invoice.
    ///
    /// # Example
    /// ```ignore
    /// let ctx = client.get_funding_context(&invoice_id);
    /// ```
    pub fn get_funding_context(env: Env, invoice_id: BytesN<32>) -> FundingContext {
        let invoice: Invoice = env
            .storage()
            .persistent()
            .get(&DataKey::Invoice(invoice_id))
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        FundingContext {
            status: invoice.status as u32,
            face_value: invoice.face_value,
            discount_bps: invoice.discount_bps,
            issuer: invoice.issuer,
            buyer: invoice.buyer,
            funding_asset: invoice.funding_asset,
        }
    }

    /// Returns the financing terms of an invoice in one compact typed view
    /// (issue #1138).
    ///
    /// Collects the face value, discount, funding asset, due date, issuer,
    /// buyer and current status into a single storage read, for pool and
    /// wallet clients that would otherwise call `get_face_value`,
    /// `get_discount_bps`, `get_funding_asset`, `get_due_date`,
    /// `get_issuer`, `get_buyer` and `get_status` separately.
    ///
    /// Complements, and does not replace, the existing single-field views and
    /// the legacy `get_funding_terms` tuple. Read-only: performs no storage
    /// writes and no TTL bumps, and never mutates the invoice record.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * [`FinancingTerms`] - `(face_value, discount_bps, funding_asset,
    ///   due_date, issuer, buyer, status)` for the invoice.
    ///
    /// # Example
    /// ```ignore
    /// let terms = client.get_financing_terms(&invoice_id);
    /// if terms.status == InvoiceStatus::Listed { /* evaluate */ }
    /// ```
    pub fn get_financing_terms(env: Env, invoice_id: BytesN<32>) -> FinancingTerms {
        let invoice: Invoice = env
            .storage()
            .persistent()
            .get(&DataKey::Invoice(invoice_id))
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        FinancingTerms {
            face_value: invoice.face_value,
            discount_bps: invoice.discount_bps,
            funding_asset: invoice.funding_asset,
            due_date: invoice.due_date,
            issuer: invoice.issuer,
            buyer: invoice.buyer,
            status: invoice.status,
        }
    }

    /// Returns every lifecycle timestamp recorded for an invoice in one typed
    /// view (issue #1160).
    ///
    /// Read-only: performs no storage writes and no TTL bumps.
    ///
    /// # What `None` means
    /// Each field is `None` until the contract has recorded the corresponding
    /// transition:
    /// * `created_at` — `Some` for every stored invoice, because creation
    ///   always records a timestamp. Optional only so clients can treat all
    ///   seven fields uniformly.
    /// * `listed_at` — `None` until [`Self::list_for_financing`] succeeds.
    /// * `funded_at` — `None` until [`Self::mark_funded`] succeeds.
    /// * `shipped_at` — `None` until [`Self::mark_shipped`] succeeds.
    /// * `repaid_at` — `None` until repayment settles the invoice through
    ///   [`Self::repay`], [`Self::repay_partial`] or [`Self::repay_early`].
    ///   Remains `None` for invoices that became `Defaulted`, `Cancelled` or
    ///   `Expired` instead of being repaid.
    /// * `first_confirmation_at` — the earlier of the issuer's and the
    ///   buyer's delivery-confirmation timestamps; `None` until at least one
    ///   party confirms. Invoices confirmed before confirmation timestamps
    ///   were tracked (issue #1160) only carry the boolean flags and so also
    ///   report `None`.
    /// * `second_confirmation_at` — the later of the two confirmation
    ///   timestamps; `None` until both parties have confirmed. Equals
    ///   `first_confirmation_at` when both confirmations landed in the same
    ///   ledger.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * [`LifecycleTimestamps`] - the seven optional timestamps above.
    ///
    /// # Example
    /// ```ignore
    /// let lifecycle = client.get_lifecycle_timestamps(&invoice_id);
    /// if let (Some(funded), Some(repaid)) = (lifecycle.funded_at, lifecycle.repaid_at) {
    ///     // fraction of the term the invoice was outstanding
    /// }
    /// ```
    pub fn get_lifecycle_timestamps(env: Env, invoice_id: BytesN<32>) -> LifecycleTimestamps {
        let invoice: Invoice = env
            .storage()
            .persistent()
            .get(&DataKey::Invoice(invoice_id.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        let issuer_confirmed_at: Option<u64> = env
            .storage()
            .persistent()
            .get(&DataKey::IssuerConfirmedAt(invoice_id.clone()));
        let buyer_confirmed_at: Option<u64> = env
            .storage()
            .persistent()
            .get(&DataKey::BuyerConfirmedAt(invoice_id.clone()));

        // Order the two recorded confirmations by time, not by role: the
        // first confirmation is whichever party confirmed first.
        let (first_confirmation_at, second_confirmation_at) =
            match (issuer_confirmed_at, buyer_confirmed_at) {
                (Some(issuer), Some(buyer)) if issuer <= buyer => (Some(issuer), Some(buyer)),
                (Some(issuer), Some(buyer)) => (Some(buyer), Some(issuer)),
                (Some(only), None) | (None, Some(only)) => (Some(only), None),
                (None, None) => (None, None),
            };

        LifecycleTimestamps {
            created_at: Some(invoice.created_at),
            listed_at: invoice.listed_at,
            funded_at: invoice.funded_at,
            shipped_at: invoice.shipped_at,
            repaid_at: invoice.repaid_at,
            first_confirmation_at,
            second_confirmation_at,
        }
    }

    /// Returns the signed number of seconds from the current ledger timestamp
    /// to an invoice's due date (issue #1135).
    ///
    /// The result is signed so callers never have to special-case maturity:
    /// * positive — `due_date` is still ahead; that many seconds remain,
    /// * zero — the ledger timestamp is exactly `due_date`,
    /// * negative — the due date has passed; the magnitude is how many seconds
    ///   overdue the invoice is.
    ///
    /// Whole days are `seconds / 86_400`, truncated toward zero. The
    /// subtraction is performed in `i128`, which represents every `u64`
    /// value losslessly, so it can neither overflow nor wrap at the `u64`
    /// bounds. Read-only: no storage writes and no TTL bumps.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `i128` - `due_date - now`, in seconds, at the current ledger
    ///   timestamp.
    ///
    /// # Example
    /// ```ignore
    /// let seconds = client.get_seconds_to_maturity(&invoice_id);
    /// if seconds < 0 { /* overdue */ }
    /// ```
    pub fn get_seconds_to_maturity(env: Env, invoice_id: BytesN<32>) -> i128 {
        let invoice: Invoice = env
            .storage()
            .persistent()
            .get(&DataKey::Invoice(invoice_id))
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        // `u64 as i128` is lossless, so this difference cannot overflow.
        invoice.due_date as i128 - env.ledger().timestamp() as i128
    }

    /// Returns a settlement summary for reconciling invoice economics.
    ///
    /// For unsettled invoices, earned/refund fields are projected using the
    /// current ledger timestamp; for repaid invoices, `repaid_at` is used.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    pub fn get_settlement_summary(env: Env, invoice_id: BytesN<32>) -> SettlementSummary {
        let invoice = Self::get_invoice(&env, invoice_id);
        settlement_summary_from_invoice(&env, &invoice)
    }

    /// Reports whether a listed invoice passes its invoice-level funding checks.
    ///
    /// Checks listing status and expiry, attestation presence and validity,
    /// current registry verification for both parties, supported-asset
    /// membership, and the allowed discount range. It performs no token calls
    /// and does not change invoice or allow-list storage.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice does not exist or the
    ///   configured registry reference is missing.
    /// * `InvoiceError::MathOverflow` if the listing expiry timestamp overflows.
    pub fn get_funding_eligibility(env: Env, invoice_id: BytesN<32>) -> InvoiceFundingEligibility {
        let invoice = Self::get_invoice(&env, invoice_id.clone());
        let mut rejection_reasons = Vec::new(&env);
        let listing_expiry_timestamp = if invoice.status == InvoiceStatus::Listed {
            let preview = listing_expiry_preview(&env, &invoice);
            if preview.is_expired {
                rejection_reasons.push_back(InvoiceFundingRejectionReason::ListingExpired);
            }
            Some(preview.expiry_timestamp)
        } else {
            rejection_reasons.push_back(InvoiceFundingRejectionReason::InvoiceNotListed);
            None
        };

        let attestation: Option<Attestation> = env
            .storage()
            .persistent()
            .get(&DataKey::Attestation(invoice_id));
        let now = env.ledger().timestamp();
        let attestation_valid_until = attestation.as_ref().map(|value| value.valid_until);
        match attestation.as_ref() {
            None => rejection_reasons.push_back(InvoiceFundingRejectionReason::AttestationMissing),
            Some(value) if now > value.valid_until => {
                rejection_reasons.push_back(InvoiceFundingRejectionReason::AttestationExpired);
            }
            Some(_) => {}
        }

        let registry_id: Address = env
            .storage()
            .instance()
            .get(&DataKey::RegistryContract)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
        let issuer_verified = Self::is_verified_in(&env, &registry_id, &invoice.issuer);
        if !issuer_verified {
            rejection_reasons.push_back(InvoiceFundingRejectionReason::IssuerNotVerified);
        }
        let buyer_verified = Self::is_verified_in(&env, &registry_id, &invoice.buyer);
        if !buyer_verified {
            rejection_reasons.push_back(InvoiceFundingRejectionReason::BuyerNotVerified);
        }

        let asset_supported = env
            .storage()
            .persistent()
            .has(&DataKey::SupportedAsset(invoice.funding_asset));
        if !asset_supported {
            rejection_reasons.push_back(InvoiceFundingRejectionReason::UnsupportedAsset);
        }

        let discount_bps_valid = (1..=MAX_LISTING_DISCOUNT_BPS).contains(&invoice.discount_bps);
        if !discount_bps_valid {
            rejection_reasons.push_back(InvoiceFundingRejectionReason::InvalidDiscount);
        }

        InvoiceFundingEligibility {
            invoice_status: invoice.status,
            listing_expiry_timestamp,
            attestation_valid_until,
            issuer_verified,
            buyer_verified,
            asset_supported,
            discount_bps_valid,
            is_eligible: rejection_reasons.is_empty(),
            rejection_reasons,
        }
    }

    /// Reports whether `caller` can currently invoke `repay` for an invoice.
    ///
    /// The view reports the full remaining balance and does not require caller
    /// authorization; `caller` must still sign the actual repayment
    /// transaction. It performs no token calls.
    ///
    /// # Panics
    /// * `InvoiceError::NotFound` if the invoice does not exist.
    pub fn get_repayment_eligibility(
        env: Env,
        invoice_id: BytesN<32>,
        caller: Address,
    ) -> RepaymentEligibility {
        let invoice = Self::get_invoice(&env, invoice_id);
        let mut rejection_reasons = Vec::new(&env);
        if is_paused(&env) {
            rejection_reasons.push_back(RepaymentRejectionReason::ContractPaused);
        }
        if caller != invoice.buyer {
            rejection_reasons.push_back(RepaymentRejectionReason::CallerNotBuyer);
        }
        if !matches!(
            invoice.status,
            InvoiceStatus::Funded | InvoiceStatus::Active | InvoiceStatus::Confirmed
        ) {
            rejection_reasons.push_back(RepaymentRejectionReason::InvalidStatus);
        }
        if invoice.remaining_balance == 0 {
            rejection_reasons.push_back(RepaymentRejectionReason::NoAmountDue);
        }
        if env
            .storage()
            .instance()
            .get::<_, Address>(&DataKey::EscrowContract)
            .is_none()
            || invoice.funding_pool.is_none()
            || invoice.funded_at.is_none()
        {
            rejection_reasons.push_back(RepaymentRejectionReason::SettlementNotConfigured);
        }

        let is_eligible = rejection_reasons.is_empty();
        RepaymentEligibility {
            amount_due: invoice.remaining_balance,
            action: if is_eligible {
                RepaymentAction::Repay
            } else {
                RepaymentAction::Unavailable
            },
            is_eligible,
            rejection_reasons,
        }
    }

    /// Returns the funding asset for an invoice.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `Address` - The funding asset address.
    ///
    /// # Example
    /// ```ignore
    /// let asset = client.get_funding_asset(&invoice_id);
    /// ```
    pub fn get_funding_asset(env: Env, invoice_id: BytesN<32>) -> Address {
        Self::get_invoice(&env, invoice_id).funding_asset
    }

    /// Returns the funded amount of an invoice.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `u128` - The amount funded against this invoice.
    ///
    /// # Example
    /// ```ignore
    /// let funded = client.get_funded_amount(&invoice_id);
    /// ```
    pub fn get_funded_amount(env: Env, invoice_id: BytesN<32>) -> u128 {
        Self::get_invoice(&env, invoice_id).funded_amount
    }

    /// Retrieves the full invoice record by ID.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to retrieve.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `Invoice` - The full invoice object.
    ///
    /// # Example
    /// ```ignore
    /// let invoice = client.get(&invoice_id);
    /// ```
    pub fn get(env: Env, invoice_id: BytesN<32>) -> Invoice {
        Self::get_invoice(&env, invoice_id)
    }

    /// Returns the lifecycle revision for an invoice (zero before its first
    /// status transition, including legacy invoices without revision data).
    pub fn get_status_revision(env: Env, invoice_id: BytesN<32>) -> u64 {
        Self::get_invoice(&env, invoice_id.clone());
        env.storage()
            .persistent()
            .get(&DataKey::StatusRevision(invoice_id))
            .unwrap_or(0)
    }

    /// Returns whether the buyer has acknowledged this invoice before listing.
    pub fn get_buyer_listing_acknowledged(env: Env, invoice_id: BytesN<32>) -> bool {
        Self::get_invoice(&env, invoice_id.clone());
        Self::has_buyer_listing_acknowledged(&env, &invoice_id)
    }

    /// Lists a page of invoices for a given status.
    ///
    /// The status index is append-only (entries are not reclaimed when an
    /// invoice moves to another status), so results are filtered to invoices
    /// whose *current* status matches and a page can therefore be shorter than
    /// `page_size`. Pagination bounds the number of invoices hydrated per call,
    /// keeping the read within the Soroban CPU/memory budget (issue #71).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `status` - The invoice status filter.
    /// * `page` - Zero-based page index. Pages starting past the end of the
    ///   index return an empty `Vec`.
    /// * `page_size` - Maximum invoices to return for this page. Must be
    ///   `<= MAX_PAGE_SIZE`.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::InvalidPageSize` if `page_size > MAX_PAGE_SIZE`.
    ///
    /// # Returns
    /// * `Vec<Invoice>` - The invoices matching the status on the requested page.
    ///
    /// # Example
    /// ```ignore
    /// let invoices = client.get_by_status(&InvoiceStatus::Created, 0, 20);
    /// ```
    pub fn get_by_status(
        env: Env,
        status: InvoiceStatus,
        page: u32,
        page_size: u32,
    ) -> Vec<Invoice> {
        let count_key = DataKey::StatusIndexCount(status as u32);
        let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        // Issue #832: re-bump the count key on every read so it cannot outlive
        // the entries it bounds (or be archived itself) between pushes.
        bump_persistent(&env, &count_key);
        let (start, end) = page_range(&env, count, page, page_size);
        let mut ids: Vec<BytesN<32>> = Vec::new(&env);
        for i in start..end {
            let entry_key = DataKey::StatusIndexEntry(status as u32, i);
            let id: BytesN<32> = env
                .storage()
                .persistent()
                .get(&entry_key)
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
            // Issue #832: index entries were only TTL-extended at write time,
            // so entries older than TTL_EXTEND_TO could be archived while the
            // count stayed alive and this read would hit a missing entry.
            bump_persistent(&env, &entry_key);
            ids.push_back(id);
        }
        let invoices = hydrate_ids(&env, ids);
        let mut result: Vec<Invoice> = Vec::new(&env);
        for i in 0..invoices.len() {
            let invoice = invoices
                .get(i)
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
            if invoice.status == status {
                result.push_back(invoice);
            }
        }
        result
    }

    /// Lists one page of invoice **IDs** for a given status, plus a cursor to
    /// the next page (issue #1152).
    ///
    /// ID-only, cursor-driven counterpart of `get_by_status` for indexers.
    /// It reads `StatusIndexCount` plus at most `page_size` `StatusIndexEntry`
    /// rows and their `StatusMembership` markers. It never decodes an
    /// [`Invoice`] record for rows written by the current contract, so the
    /// cost of a call is bounded by `page_size`.
    ///
    /// # Iteration and ordering
    /// Start with `cursor = None` and pass each returned `next` back as
    /// `cursor` until `next` is `None`. The walk runs from the end of the
    /// status index towards its start: each page returns the rows at index
    /// positions `[start, end)` in descending position order, where
    /// `end = min(cursor, count)` (`count` for `None`) and
    /// `start = end.saturating_sub(page_size)`. `next` is `Some(start)`, or
    /// `None` once `start` reaches `0`. An exactly full last page therefore
    /// also returns `None`.
    ///
    /// Index position roughly follows the order in which invoices entered
    /// the status, newest at the end. It is not strictly that order, because
    /// removing an invoice moves the last row into its slot (swap-and-pop).
    ///
    /// # Out-of-range cursors
    /// A cursor above the current count is clamped to the count. The index
    /// can shrink between pages as invoices leave the status, so a cursor
    /// issued earlier is never treated as an error. `Some(0)` returns an
    /// empty page with `next: None`, as does any cursor on a status with no
    /// invoices.
    ///
    /// # Consistency while invoices change status
    /// The status index has no stable order, so no cursor over it can be
    /// exact while transitions happen between calls. Walking backwards gives
    /// these guarantees for one iteration (first call to `next == None`):
    /// * Each page is a consistent snapshot. Every returned ID exists and has
    ///   `status` at the time of that call, and a page never repeats an ID.
    /// * **No skips:** every invoice that has `status` for the whole
    ///   iteration is returned at least once. A removal only ever moves the
    ///   last row of the index, and walking backwards means rows not yet read
    ///   can never move into the range already read.
    /// * **Possible duplicates:** an invoice can be returned twice when,
    ///   between two calls, an invoice at a position not yet read leaves the
    ///   status while the last row was already returned. Swap-and-pop moves
    ///   that already-returned row into the range still to be read. Callers
    ///   should de-duplicate by ID.
    /// * An invoice that leaves the status before its position is read is
    ///   not returned. An invoice that enters the status during the
    ///   iteration is appended to the end of the index and may or may not be
    ///   returned.
    /// * With no transitions on this status during the iteration, every ID
    ///   is returned exactly once.
    ///
    /// Forward offsets were rejected: there, a removal behind the cursor
    /// swaps a not-yet-read row behind the cursor, silently skipping an
    /// invoice that never left the status.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `status` - The invoice status to list.
    /// * `cursor` - `None` for the first page, then the previous page's
    ///   `next`.
    /// * `page_size` - Maximum rows to read for this page. Must be in
    ///   `1..=MAX_PAGE_SIZE` (50).
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::InvalidPageSize` if `page_size == 0` or
    ///   `page_size > MAX_PAGE_SIZE`.
    /// * `InvoiceError::NotFound` if an index entry inside the status count
    ///   is missing (a broken storage invariant, as in `get_by_status`).
    ///
    /// # Returns
    /// * `InvoiceIdPage` - The IDs on this page and the cursor to the next.
    ///
    /// # Example
    /// ```ignore
    /// let mut cursor = None;
    /// loop {
    ///     let page = client.get_invoice_ids_by_status(&InvoiceStatus::Listed, &cursor, &50);
    ///     // ... index page.ids, de-duplicating by ID ...
    ///     match page.next {
    ///         Some(next) => cursor = Some(next),
    ///         None => break,
    ///     }
    /// }
    /// ```
    pub fn get_invoice_ids_by_status(
        env: Env,
        status: InvoiceStatus,
        cursor: Option<u32>,
        page_size: u32,
    ) -> InvoiceIdPage {
        if page_size == 0 || page_size > MAX_PAGE_SIZE {
            panic_with_error!(&env, InvoiceError::InvalidPageSize);
        }
        let status_u32 = status as u32;
        let count_key = DataKey::StatusIndexCount(status_u32);
        let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        // Issue #832: read-time TTL bump, see `get_by_status`.
        bump_persistent(&env, &count_key);
        // Clamp: the index may have shrunk since `cursor` was issued.
        let end = match cursor {
            Some(cursor) => core::cmp::min(cursor, count),
            None => count,
        };
        let start = end.saturating_sub(page_size);
        let mut ids: Vec<BytesN<32>> = Vec::new(&env);
        let mut i = end;
        while i > start {
            i -= 1;
            let entry_key = DataKey::StatusIndexEntry(status_u32, i);
            let id: BytesN<32> = env
                .storage()
                .persistent()
                .get(&entry_key)
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
            bump_persistent(&env, &entry_key);
            if is_current_status_row(&env, status, &id, i) {
                ids.push_back(id);
            }
        }
        InvoiceIdPage {
            ids,
            next: if start == 0 { None } else { Some(start) },
        }
    }

    /// Returns a paginated view of invoice IDs created within the given timestamp range [start_time, end_time],
    /// ordered chronologically with deterministic tie-breaking based on creation sequence.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `start_time` - Inclusive start timestamp (seconds since Unix epoch).
    /// * `end_time` - Inclusive end timestamp (seconds since Unix epoch).
    /// * `cursor` - Optional zero-based counter index to resume scanning from.
    /// * `page_size` - Maximum number of invoice IDs to return on this page (1..=MAX_PAGE_SIZE).
    ///
    /// # Panics
    /// * `InvoiceError::InvalidPageSize` if `page_size == 0` or `page_size > MAX_PAGE_SIZE`.
    /// * `InvoiceError::InvalidConfiguration` if `start_time > end_time`.
    pub fn get_ids_by_created_at_range(
        env: Env,
        start_time: u64,
        end_time: u64,
        cursor: Option<u32>,
        page_size: u32,
    ) -> InvoiceIdPage {
        if page_size == 0 || page_size > MAX_PAGE_SIZE {
            panic_with_error!(&env, InvoiceError::InvalidPageSize);
        }
        if start_time > end_time {
            panic_with_error!(&env, InvoiceError::InvalidConfiguration);
        }

        let total_count: u64 = env.storage().instance().get(&DataKey::Counter).unwrap_or(0);
        let max_idx = total_count as u32;

        let start_idx = cursor.unwrap_or(0);
        let mut ids: Vec<BytesN<32>> = Vec::new(&env);
        let mut next_cursor: Option<u32> = None;

        for i in start_idx..max_idx {
            let entry_key = DataKey::CreatedAtIndexEntry(i);
            if let Some((created_at, invoice_id)) = env
                .storage()
                .persistent()
                .get::<_, (u64, BytesN<32>)>(&entry_key)
            {
                bump_persistent(&env, &entry_key);
                if created_at >= start_time && created_at <= end_time {
                    ids.push_back(invoice_id);
                    if ids.len() == page_size {
                        let next_i = i + 1;
                        if next_i < max_idx {
                            next_cursor = Some(next_i);
                        }
                        break;
                    }
                }
            }
        }

        InvoiceIdPage {
            ids,
            next: next_cursor,
        }
    }

    /// Alias for [`Self::get_ids_by_created_at_range`].
    pub fn get_created_at_range(
        env: Env,
        start_time: u64,
        end_time: u64,
        cursor: Option<u32>,
        page_size: u32,
    ) -> InvoiceIdPage {
        Self::get_ids_by_created_at_range(env, start_time, end_time, cursor, page_size)
    }

    /// Lists a page of invoices created by a given issuer.
    ///
    /// Pagination bounds the number of invoices hydrated per call, keeping the
    /// read within the Soroban CPU/memory budget (issue #71).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `address` - The issuer address.
    /// * `page` - Zero-based page index. Pages starting past the end of the
    ///   index return an empty `Vec`.
    /// * `page_size` - Maximum invoices to return for this page. Must be
    ///   `<= MAX_PAGE_SIZE`.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::InvalidPageSize` if `page_size > MAX_PAGE_SIZE`.
    ///
    /// # Returns
    /// * `Vec<Invoice>` - The invoices for the issuer on the requested page.
    ///
    /// # Example
    /// ```ignore
    /// let invoices = client.get_by_issuer(&issuer, 0, 20);
    /// ```
    pub fn get_by_issuer(env: Env, address: Address, page: u32, page_size: u32) -> Vec<Invoice> {
        let count_key = DataKey::IssuerIndexCount(address.clone());
        let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        bump_persistent(&env, &count_key);
        let (start, end) = page_range(&env, count, page, page_size);
        let mut ids: Vec<BytesN<32>> = Vec::new(&env);
        for i in start..end {
            let entry_key = DataKey::IssuerIndexEntry(address.clone(), i);
            let id: BytesN<32> = env
                .storage()
                .persistent()
                .get(&entry_key)
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
            // Issue #832: read-time TTL bump, see `get_by_status`.
            bump_persistent(&env, &entry_key);
            ids.push_back(id);
        }
        hydrate_ids(&env, ids)
    }

    /// Lists a page of invoice **IDs** created by a given issuer.
    ///
    /// ID-only counterpart of `get_by_issuer` for
    /// issuers with many invoices (issue #1150). It reads only the issuer
    /// index (`IssuerIndexCount` plus at most `page_size` `IssuerIndexEntry`
    /// rows) and never loads or decodes an [`Invoice`] record, so the cost of a
    /// call is bounded by `page_size` and does not depend on how many invoices
    /// the issuer has or how large they are.
    ///
    /// # Ordering and paging
    /// IDs are returned in issuer-index order, which is creation order. The
    /// index is append-only: a new invoice always gets the next position, and
    /// no entry is ever removed or reordered. Page `p` therefore covers index
    /// positions `p * page_size .. (p + 1) * page_size` and returns the same
    /// IDs on every call. New invoices only show up on later pages. Walking
    /// `page = 0, 1, 2, ...` with a fixed `page_size` until a page comes back
    /// shorter than `page_size` returns every ID exactly once. For the same
    /// `page`/`page_size`, the result is exactly the `id`s of
    /// `get_by_issuer`.
    ///
    /// # Existence
    /// Every returned ID refers to an existing invoice owned by `address`: an
    /// ID is appended to the index only by `create`, after the invoice record
    /// is stored, and no code path removes invoice records or issuer index
    /// entries. Invoices that reach a terminal status (`Repaid`, `Cancelled`,
    /// `Defaulted`, `Expired`) are still returned. Filter them with
    /// `get_status` if needed.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `address` - The issuer address.
    /// * `page` - Zero-based page index. A page that starts at or past the end
    ///   of the index (including an overflowing `page * page_size`) returns an
    ///   empty `Vec`.
    /// * `page_size` - Maximum IDs to return for this page. Must be in
    ///   `1..=MAX_PAGE_SIZE` (50).
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::InvalidPageSize` if `page_size == 0` or
    ///   `page_size > MAX_PAGE_SIZE`.
    /// * `InvoiceError::NotFound` if an index entry inside the issuer's count
    ///   is missing (a broken storage invariant, as in `get_by_issuer`).
    ///
    /// # Returns
    /// * `Vec<BytesN<32>>` - Up to `page_size` invoice IDs for the issuer, in
    ///   creation order. Empty if the issuer has no invoices or the page is
    ///   out of range.
    ///
    /// # Example
    /// ```ignore
    /// let mut page = 0;
    /// loop {
    ///     let ids = client.get_issuer_invoice_ids(&issuer, &page, &MAX_PAGE_SIZE);
    ///     // ... process ids ...
    ///     if ids.len() < MAX_PAGE_SIZE {
    ///         break;
    ///     }
    ///     page += 1;
    /// }
    /// ```
    pub fn get_issuer_invoice_ids(
        env: Env,
        address: Address,
        page: u32,
        page_size: u32,
    ) -> Vec<BytesN<32>> {
        // A zero-sized page could never make progress, so it is rejected
        // instead of silently returning an empty page. `page_range` rejects
        // the upper bound.
        if page_size == 0 {
            panic_with_error!(&env, InvoiceError::InvalidPageSize);
        }
        let count_key = DataKey::IssuerIndexCount(address.clone());
        let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        // Issue #832: read-time TTL bump, see `get_by_status`.
        bump_persistent(&env, &count_key);
        let (start, end) = page_range(&env, count, page, page_size);
        let mut ids: Vec<BytesN<32>> = Vec::new(&env);
        for i in start..end {
            let entry_key = DataKey::IssuerIndexEntry(address.clone(), i);
            let id: BytesN<32> = env
                .storage()
                .persistent()
                .get(&entry_key)
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
            bump_persistent(&env, &entry_key);
            ids.push_back(id);
        }
        ids
    }

    /// Lists a page of invoices associated with a given buyer.
    ///
    /// Pagination bounds the number of invoices hydrated per call, keeping the
    /// read within the Soroban CPU/memory budget (issue #71).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `address` - The buyer address.
    /// * `page` - Zero-based page index. Pages starting past the end of the
    ///   index return an empty `Vec`.
    /// * `page_size` - Maximum invoices to return for this page. Must be
    ///   `<= MAX_PAGE_SIZE`.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::InvalidPageSize` if `page_size > MAX_PAGE_SIZE`.
    ///
    /// # Returns
    /// * `Vec<Invoice>` - The invoices for the buyer on the requested page.
    ///
    /// # Example
    /// ```ignore
    /// let invoices = client.get_by_buyer(&buyer, 0, 20);
    /// ```
    pub fn get_by_buyer(env: Env, address: Address, page: u32, page_size: u32) -> Vec<Invoice> {
        let count_key = DataKey::BuyerIndexCount(address.clone());
        let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        bump_persistent(&env, &count_key);
        let (start, end) = page_range(&env, count, page, page_size);
        let mut ids: Vec<BytesN<32>> = Vec::new(&env);
        for i in start..end {
            let entry_key = DataKey::BuyerIndexEntry(address.clone(), i);
            let id: BytesN<32> = env
                .storage()
                .persistent()
                .get(&entry_key)
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
            // Issue #832: read-time TTL bump, see `get_by_status`.
            bump_persistent(&env, &entry_key);
            ids.push_back(id);
        }
        hydrate_ids(&env, ids)
    }

    /// Lists a page of invoice **IDs** associated with a given buyer.
    ///
    /// ID-only counterpart of `get_by_buyer` (issue #1151). It reads only the
    /// buyer index (`BuyerIndexCount` plus at most `page_size`
    /// `BuyerIndexEntry` rows) and never loads or decodes an [`Invoice`]
    /// record. The cost of a call is therefore bounded by `page_size`, no
    /// matter how many invoices the buyer has or how large they are.
    ///
    /// # Ordering and paging
    /// IDs are returned in buyer-index order, which is creation order. The
    /// index is append-only: a new invoice always gets the next position, and
    /// no entry is ever removed or reordered. Page `p` therefore covers index
    /// positions `p * page_size .. (p + 1) * page_size` and returns the same
    /// IDs on every call. New invoices only show up on later pages. Walking
    /// `page = 0, 1, 2, ...` with a fixed `page_size` until a page comes back
    /// shorter than `page_size` returns every ID exactly once. For the same
    /// `page`/`page_size`, the result is exactly the `id`s of `get_by_buyer`.
    ///
    /// # Existence
    /// Every returned ID refers to an existing invoice whose `buyer` is
    /// `address`. An ID is appended to the buyer index only by `create`,
    /// after the invoice record is stored. An invoice's buyer is fixed at
    /// creation and never reassigned, and no code path removes invoice
    /// records or buyer index entries. Invoices where `address` is only the
    /// issuer are never included. Invoices that reach a terminal status
    /// (`Repaid`, `Cancelled`, `Defaulted`, `Expired`) are still returned;
    /// filter them with `get_status` if needed.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `address` - The buyer address.
    /// * `page` - Zero-based page index. A page that starts at or past the end
    ///   of the index (including an overflowing `page * page_size`) returns an
    ///   empty `Vec`.
    /// * `page_size` - Maximum IDs to return for this page. Must be in
    ///   `1..=MAX_PAGE_SIZE` (50).
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::InvalidPageSize` if `page_size == 0` or
    ///   `page_size > MAX_PAGE_SIZE`.
    /// * `InvoiceError::NotFound` if an index entry inside the buyer's count
    ///   is missing (a broken storage invariant, as in `get_by_buyer`).
    ///
    /// # Returns
    /// * `Vec<BytesN<32>>` - Up to `page_size` invoice IDs for the buyer, in
    ///   creation order. Empty if the buyer has no invoices or the page is
    ///   out of range.
    ///
    /// # Example
    /// ```ignore
    /// let mut page = 0;
    /// loop {
    ///     let ids = client.get_buyer_invoice_ids(&buyer, &page, &MAX_PAGE_SIZE);
    ///     // ... process ids ...
    ///     if ids.len() < MAX_PAGE_SIZE {
    ///         break;
    ///     }
    ///     page += 1;
    /// }
    /// ```
    pub fn get_buyer_invoice_ids(
        env: Env,
        address: Address,
        page: u32,
        page_size: u32,
    ) -> Vec<BytesN<32>> {
        // A zero-sized page could never make progress, so it is rejected
        // instead of silently returning an empty page. `page_range` rejects
        // the upper bound.
        if page_size == 0 {
            panic_with_error!(&env, InvoiceError::InvalidPageSize);
        }
        let count_key = DataKey::BuyerIndexCount(address.clone());
        let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        // Issue #832: read-time TTL bump, see `get_by_status`.
        bump_persistent(&env, &count_key);
        let (start, end) = page_range(&env, count, page, page_size);
        let mut ids: Vec<BytesN<32>> = Vec::new(&env);
        for i in start..end {
            let entry_key = DataKey::BuyerIndexEntry(address.clone(), i);
            let id: BytesN<32> = env
                .storage()
                .persistent()
                .get(&entry_key)
                .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotFound));
            bump_persistent(&env, &entry_key);
            ids.push_back(id);
        }
        ids
    }

    /// Returns the number of invoices created by a given issuer.
    ///
    /// Reads only the issuer index counter, so it is much cheaper than
    /// [`get_by_issuer`](Self::get_by_issuer), which hydrates every record.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `address` - The issuer address.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `u32` - The number of invoices issued by `address`, or `0` if the
    ///   address has never issued an invoice.
    ///
    /// # Example
    /// ```ignore
    /// let count = client.get_invoice_count_by_issuer(&issuer);
    /// ```
    pub fn get_invoice_count_by_issuer(env: Env, address: Address) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::IssuerIndexCount(address))
            .unwrap_or(0)
    }

    /// Returns the number of invoices associated with a given buyer.
    ///
    /// Reads only the buyer index counter, so it is much cheaper than
    /// [`get_by_buyer`](Self::get_by_buyer), which hydrates every record.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `address` - The buyer address.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `u32` - The number of invoices bought by `address`, or `0` if the
    ///   address has never bought an invoice.
    ///
    /// # Example
    /// ```ignore
    /// let count = client.get_invoice_count_by_buyer(&buyer);
    /// ```
    pub fn get_invoice_count_by_buyer(env: Env, address: Address) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::BuyerIndexCount(address))
            .unwrap_or(0)
    }

    /// Returns a map of invoice counts keyed by status name.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Does not panic.
    ///
    /// # Returns
    /// * `Map<String, u64>` - Counts for each `InvoiceStatus` variant.
    ///
    /// # Example
    /// ```ignore
    /// let counts = client.get_counts();
    /// ```
    pub fn get_counts(env: Env) -> Map<String, u64> {
        let mut counts: Map<String, u64> = Map::new(&env);
        let statuses = [
            InvoiceStatus::Created,
            InvoiceStatus::Listed,
            InvoiceStatus::Funded,
            InvoiceStatus::Active,
            InvoiceStatus::Confirmed,
            InvoiceStatus::Repaid,
            InvoiceStatus::Defaulted,
            InvoiceStatus::Expired,
            InvoiceStatus::Cancelled,
        ];
        for status in statuses {
            let key = String::from_str(&env, status.as_str());
            let value = read_status_count(&env, status);
            counts.set(key, value);
        }
        counts
    }

    /// Returns the issuer address for an invoice.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `Address` - The issuer address.
    ///
    /// # Example
    /// ```ignore
    /// let issuer = client.get_issuer(&invoice_id);
    /// ```
    pub fn get_issuer(env: Env, invoice_id: BytesN<32>) -> Address {
        Self::get_invoice(&env, invoice_id).issuer
    }

    /// Returns the buyer address for an invoice.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `Address` - The buyer address.
    ///
    /// # Example
    /// ```ignore
    /// let buyer = client.get_buyer(&invoice_id);
    /// ```
    pub fn get_buyer(env: Env, invoice_id: BytesN<32>) -> Address {
        Self::get_invoice(&env, invoice_id).buyer
    }

    /// Returns the due date of an invoice.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `InvoiceError::NotInitialized` if the contract has not been initialized.
    /// * `InvoiceError::NotFound` if the invoice cannot be found.
    ///
    /// # Returns
    /// * `u64` - The invoice due date as a Unix timestamp.
    ///
    /// # Example
    /// ```ignore
    /// let due = client.get_due_date(&invoice_id);
    /// ```
    pub fn get_due_date(env: Env, invoice_id: BytesN<32>) -> u64 {
        Self::get_invoice(&env, invoice_id).due_date
    }

    /// Transfers invoice-contract admin ownership to `new_admin`.
    ///
    /// Uses the same dual-authorization pattern as `RegistryContract` and
    /// `PoolContract`: both the current admin and `new_admin` must sign, so
    /// ownership cannot be handed to an address that has not consented and a
    /// compromised admin cannot unilaterally install a key it controls.
    /// Emits `ownership_transferred`.
    ///
    /// # Auth
    /// Requires authorization from both the current admin and `new_admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the contract has not been initialized.
    /// * `ContractPaused` (via `trusttrove_pause::require_not_paused`) while
    ///   the circuit breaker is engaged.
    pub fn transfer_ownership(env: Env, new_admin: Address) {
        require_not_paused(&env);
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();
        new_admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &new_admin);
        events::ownership_transferred(&env, &admin, &new_admin);
        Self::extend_instance_ttl(&env);
    }

    /// Engages the emergency circuit breaker.
    ///
    /// While paused every state-changing entry point reverts with
    /// `ContractPaused`, while read-only views (`get`, `get_status`,
    /// `get_counts`, ...) stay callable. Only the stored admin may pause, and
    /// [`Self::unpause`] is intentionally never guarded so a paused contract
    /// can always be resumed. Emits `paused`.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the contract has not been initialized.
    ///
    /// # Example
    /// ```ignore
    /// client.pause();
    /// ```
    pub fn pause(env: Env) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();
        set_paused(&env, true);
        events::paused(&env, &admin);
        Self::extend_instance_ttl(&env);
    }

    /// Disengages the emergency circuit breaker, restoring state-changing calls.
    ///
    /// Deliberately *not* guarded by `require_not_paused`: otherwise a paused
    /// contract could never be resumed. Emits `unpaused`.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the contract has not been initialized.
    ///
    /// # Example
    /// ```ignore
    /// client.unpause();
    /// ```
    pub fn unpause(env: Env) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(&env, InvoiceError::NotInitialized));
        admin.require_auth();
        set_paused(&env, false);
        events::unpaused(&env, &admin);
        Self::extend_instance_ttl(&env);
    }

    /// Rejects wiring an address that aliases a reserved or already-configured
    /// contract role. `other_wired_contracts` excludes the slot being updated.
    fn assert_valid_wiring_address(
        env: &Env,
        candidate: &Address,
        admin: &Address,
        registry_contract: Option<Address>,
        other_wired_contracts: Vec<Address>,
    ) {
        if candidate == admin
            || candidate == &env.current_contract_address()
            || registry_contract.as_ref() == Some(candidate)
        {
            panic_with_error!(env, InvoiceError::InvalidConfiguration);
        }
        for configured in other_wired_contracts {
            if &configured == candidate {
                panic_with_error!(env, InvoiceError::InvalidConfiguration);
            }
        }
    }

    fn require_initialized(env: &Env) {
        if !env.storage().instance().has(&DataKey::Admin) {
            panic_with_error!(env, InvoiceError::NotInitialized);
        }
    }

    fn get_invoice(env: &Env, invoice_id: BytesN<32>) -> Invoice {
        Self::require_initialized(env);
        env.storage()
            .persistent()
            .get(&DataKey::Invoice(invoice_id))
            .unwrap_or_else(|| panic_with_error!(env, InvoiceError::NotFound))
    }

    fn extend_instance_ttl(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
    }
}

/// Checks that an address is verified in the registry, panicking with the
/// provided error if not.
fn require_verified(env: &Env, registry_id: &Address, addr: &Address, err: InvoiceError) {
    let mut args = Vec::new(env);
    args.push_back(addr.clone().into_val(env));
    let verified: bool = env.invoke_contract(registry_id, &Symbol::new(env, "is_verified"), args);
    if !verified {
        panic_with_error!(env, err);
    }
}

/// Checks that an address is both verified in the registry and registered with
/// the expected [`RegistryRole`] (`Issuer` or `Buyer`), panicking with
/// `unverified_err` if not verified or [`InvoiceError::InvalidPartyRole`] if
/// the stored profile role does not match (issue #1264).
fn require_verified_role(
    env: &Env,
    registry_id: &Address,
    addr: &Address,
    expected_role: RegistryRole,
    unverified_err: InvoiceError,
) {
    require_verified(env, registry_id, addr, unverified_err);
    let mut args = Vec::new(env);
    args.push_back(addr.clone().into_val(env));
    let role: RegistryRole = env.invoke_contract(registry_id, &Symbol::new(env, "get_role"), args);
    if role != expected_role {
        panic_with_error!(env, InvoiceError::InvalidPartyRole);
    }
}

/// Adds an invoice ID to the issuer's index if not already present.
///
/// Duplicate detection uses the O(1) [`DataKey::IssuerMembership`] marker
/// instead of scanning every `IssuerIndexEntry` row of this issuer
/// (issue #831).
///
/// # Arguments
/// * `env` - The Soroban environment.
/// * `issuer` - The issuer address.
/// * `invoice_id` - The invoice ID to add.
///
/// # Panics
/// Does not panic.
///
/// # Returns
/// * `()` - No value is returned.
fn extend_issuer_index(env: &Env, issuer: &Address, invoice_id: &BytesN<32>) {
    // O(1) membership check — the previous implementation looped over every
    // `IssuerIndexEntry` of this issuer to find duplicates (issue #831).
    // New markers use the full 32-byte invoice id (issue #1434); the legacy
    // short-id marker is still checked as a fallback and migrated on hit.
    let marker_key = DataKey::IssuerMembershipFull(issuer.clone(), invoice_id.clone());
    if env
        .storage()
        .persistent()
        .get::<_, bool>(&marker_key)
        .unwrap_or(false)
    {
        return; // Already exists, skip duplicate
    }
    let legacy_key = DataKey::IssuerMembership(issuer.clone(), project_short_id(invoice_id));
    if env
        .storage()
        .persistent()
        .get::<_, bool>(&legacy_key)
        .unwrap_or(false)
    {
        env.storage().persistent().set(&marker_key, &true);
        env.storage()
            .persistent()
            .extend_ttl(&marker_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        env.storage().persistent().remove(&legacy_key);
        return; // Already exists, skip duplicate
    }

    let count_key = DataKey::IssuerIndexCount(issuer.clone());
    let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);

    let entry_key = DataKey::IssuerIndexEntry(issuer.clone(), count);
    env.storage().persistent().set(&entry_key, invoice_id);
    env.storage().persistent().set(&count_key, &(count + 1));
    env.storage()
        .persistent()
        .extend_ttl(&entry_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    env.storage()
        .persistent()
        .extend_ttl(&count_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    env.storage().persistent().set(&marker_key, &true);
    env.storage()
        .persistent()
        .extend_ttl(&marker_key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

/// Adds an invoice ID to the buyer's index if not already present.
///
/// Duplicate detection uses the O(1) [`DataKey::BuyerMembership`] marker
/// instead of scanning every `BuyerIndexEntry` row of this buyer
/// (issue #831).
///
/// # Arguments
/// * `env` - The Soroban environment.
/// * `buyer` - The buyer address.
/// * `invoice_id` - The invoice ID to add.
///
/// # Panics
/// Does not panic.
///
/// # Returns
/// * `()` - No value is returned.
fn extend_buyer_index(env: &Env, buyer: &Address, invoice_id: &BytesN<32>) {
    // O(1) membership check — the previous implementation looped over every
    // `BuyerIndexEntry` of this buyer to find duplicates (issue #831).
    // New markers use the full 32-byte invoice id (issue #1434); the legacy
    // short-id marker is still checked as a fallback and migrated on hit.
    let marker_key = DataKey::BuyerMembershipFull(buyer.clone(), invoice_id.clone());
    if env
        .storage()
        .persistent()
        .get::<_, bool>(&marker_key)
        .unwrap_or(false)
    {
        return; // Already exists, skip duplicate
    }
    let legacy_key = DataKey::BuyerMembership(buyer.clone(), project_short_id(invoice_id));
    if env
        .storage()
        .persistent()
        .get::<_, bool>(&legacy_key)
        .unwrap_or(false)
    {
        env.storage().persistent().set(&marker_key, &true);
        env.storage()
            .persistent()
            .extend_ttl(&marker_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        env.storage().persistent().remove(&legacy_key);
        return; // Already exists, skip duplicate
    }

    let count_key = DataKey::BuyerIndexCount(buyer.clone());
    let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);

    let entry_key = DataKey::BuyerIndexEntry(buyer.clone(), count);
    env.storage().persistent().set(&entry_key, invoice_id);
    env.storage().persistent().set(&count_key, &(count + 1));
    env.storage()
        .persistent()
        .extend_ttl(&entry_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    env.storage()
        .persistent()
        .extend_ttl(&count_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    env.storage().persistent().set(&marker_key, &true);
    env.storage()
        .persistent()
        .extend_ttl(&marker_key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

/// Adds an invoice ID to the status index if not already present.
///
/// Duplicate detection uses the O(1) [`DataKey::StatusMembership`] marker
/// instead of scanning every `StatusIndexEntry` row, and the marker is written
/// (with the usual `TTL_THRESHOLD`/`TTL_EXTEND_TO` extension) as soon as the
/// entry is appended.
///
/// # Arguments
/// * `env` - The Soroban environment.
/// * `status` - The invoice status.
/// * `invoice_id` - The invoice ID to add.
///
/// # Panics
/// Does not panic.
///
/// # Returns
/// * `()` - No value is returned.
fn extend_status_index(env: &Env, status: InvoiceStatus, invoice_id: &BytesN<32>) {
    // O(1) membership check — the previous implementation looped over every
    // `StatusIndexEntry` of this status to find duplicates (issue #831).
    if read_status_membership(env, status, invoice_id) {
        return; // Already a member, skip duplicate
    }
    append_status_index(env, status, invoice_id);
}

/// Appends an invoice to `status`'s index and writes its full-id membership
/// marker. Callers must have established that the invoice is not already a
/// member of that status; [`extend_status_index`] performs that check, while
/// [`move_status_index`] already checked the target status before calling
/// here.
fn append_status_index(env: &Env, status: InvoiceStatus, invoice_id: &BytesN<32>) {
    let status_u32 = status as u32;
    let count_key = DataKey::StatusIndexCount(status_u32);
    let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);

    let entry_key = DataKey::StatusIndexEntry(status_u32, count);
    env.storage().persistent().set(&entry_key, invoice_id);
    env.storage().persistent().set(&count_key, &(count + 1));
    env.storage()
        .persistent()
        .extend_ttl(&entry_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    env.storage()
        .persistent()
        .extend_ttl(&count_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    // The marker records the position the entry was appended at, so a later
    // removal finds it in O(1) instead of scanning the array (issue #831).
    write_status_membership(env, status, invoice_id, count);
}

/// Moves an invoice ID from one status index to another, with idempotency for replayed transitions.
///
/// Both sides of the move are driven by the O(1) [`DataKey::StatusMembership`]
/// marker: the target status is checked with a single storage read (the
/// previous implementation scanned every `StatusIndexEntry` row of the target
/// status), `remove_from_status_index` finds the source row through the
/// marker's stored position instead of scanning the array, and
/// `extend_status_index` writes the marker for `to`. A replayed transition
/// therefore returns early without modifying counts or indexes.
///
/// # Arguments
/// * `env` - The Soroban environment.
/// * `invoice_id` - The invoice ID to move.
/// * `from` - The source status.
/// * `to` - The target status.
///
/// # Panics
/// * `InvoiceError::InvalidStatusTransition` if the source status count underflows.
///
/// # Returns
/// * `()` - No value is returned.
fn move_status_index(env: &Env, invoice_id: &BytesN<32>, from: InvoiceStatus, to: InvoiceStatus) {
    // O(1) idempotency check for replayed transitions: membership in the
    // target status means every step below has already been applied.
    if read_status_membership(env, to, invoice_id) {
        return;
    }

    decrement_status_count(env, from);
    increment_status_count(env, to);
    // Also clears the `from` membership marker; a legacy invoice without a
    // marker is a silent no-op, matching the pre-marker behavior.
    remove_from_status_index(env, from, invoice_id);
    append_status_index(env, to, invoice_id);
    let revision_key = DataKey::StatusRevision(invoice_id.clone());
    let revision: u64 = env.storage().persistent().get(&revision_key).unwrap_or(0);
    let next_revision = revision
        .checked_add(1)
        .unwrap_or_else(|| panic_with_error!(env, InvoiceError::MathOverflow));
    env.storage()
        .persistent()
        .set(&revision_key, &next_revision);
    env.storage()
        .persistent()
        .extend_ttl(&revision_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    events::invoice_status_changed(env, invoice_id, from, to, next_revision);
}

/// Removes an invoice from the `StatusIndexEntry` array for `status` using a
/// swap-and-pop strategy: the entry holding `invoice_id` is overwritten with
/// the last entry in the array, and the now-trailing key is deleted from
/// storage. `StatusIndexCount` is decremented accordingly.
///
/// The position of the row to remove is read from the invoice's
/// [`DataKey::StatusMembership`] marker in O(1) — the previous implementation
/// scanned every `StatusIndexEntry` row of the status to find it (issue #831)
/// — and the marker of the entry swapped into that row is updated to its new
/// position. The removed invoice's own marker is cleared as part of the
/// removal.
///
/// This prevents the storage leak previously caused by `move_status_index`
/// only clearing the membership marker and `StatusCount` without touching
/// the underlying index array (issue #435).
///
/// If `invoice_id` has no membership marker (e.g. legacy rows written
/// before markers existed), the function is a silent no-op so that existing
/// transitions don't panic.
fn remove_from_status_index(env: &Env, status: InvoiceStatus, invoice_id: &BytesN<32>) {
    let status_u32 = status as u32;
    let marker_key = status_membership_key(status, invoice_id);
    let legacy_marker_key = legacy_status_membership_key(status, invoice_id);

    // O(1) position lookup. New markers live under the full-id key; the
    // legacy short-id key is accepted as a fallback for existing invoices.
    // No marker -> nothing to compact (legacy row).
    let mut remove_legacy = false;
    let i = match env.storage().persistent().get::<_, u32>(&marker_key) {
        Some(i) => i,
        None => match env.storage().persistent().get::<_, u32>(&legacy_marker_key) {
            Some(i) => {
                remove_legacy = true;
                i
            }
            None => return,
        },
    };

    let count_key = DataKey::StatusIndexCount(status_u32);
    let count: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
    if i >= count {
        // Marker pointing past the end of the array — inconsistent legacy
        // state; clear it and leave the index untouched.
        env.storage().persistent().remove(&marker_key);
        if remove_legacy {
            env.storage().persistent().remove(&legacy_marker_key);
        }
        return;
    }

    let last = count - 1;
    if i != last {
        // Swap the found entry with the last entry.
        let last_id: BytesN<32> = env
            .storage()
            .persistent()
            .get(&DataKey::StatusIndexEntry(status_u32, last))
            .unwrap_or_else(|| panic_with_error!(env, InvoiceError::NotFound));
        let swap_key = DataKey::StatusIndexEntry(status_u32, i);
        env.storage().persistent().set(&swap_key, &last_id);
        env.storage()
            .persistent()
            .extend_ttl(&swap_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        // The swapped entry's marker must follow it into row `i`. Writing
        // through the helper uses the full-id key; clearing its legacy marker
        // covers rows whose original marker was a short-id fallback.
        write_status_membership(env, status, &last_id, i);
        env.storage()
            .persistent()
            .remove(&legacy_status_membership_key(status, &last_id));
    }

    // Remove the trailing entry and update the count.
    env.storage()
        .persistent()
        .remove(&DataKey::StatusIndexEntry(status_u32, last));
    env.storage().persistent().set(&count_key, &last);
    env.storage()
        .persistent()
        .extend_ttl(&count_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    // The invoice leaves this status: drop its membership marker, whether it
    // was stored under the full-id key or the legacy short-id fallback.
    env.storage().persistent().remove(&marker_key);
    if remove_legacy {
        env.storage().persistent().remove(&legacy_marker_key);
    }
}

/// Projects a 32-byte invoice ID onto its first 8 bytes (big-endian).
///
/// Retained only for reading and migrating legacy short-id membership markers
/// written before issue #1434. New markers use the full 32-byte invoice ID and
/// never call this projection.
fn project_short_id(invoice_id: &BytesN<32>) -> u64 {
    let id_bytes = invoice_id.to_array();
    let mut short_id = [0u8; 8];
    short_id.copy_from_slice(&id_bytes[..8]);
    u64::from_be_bytes(short_id)
}

/// Storage key for a current (full-id) status-membership marker (issue #1434).
fn status_membership_key(status: InvoiceStatus, invoice_id: &BytesN<32>) -> DataKey {
    DataKey::StatusMembershipFull(status, invoice_id.clone())
}

/// Storage key for a legacy short-id status-membership marker, read only as a
/// fallback for invoices written before issue #1434.
fn legacy_status_membership_key(status: InvoiceStatus, invoice_id: &BytesN<32>) -> DataKey {
    DataKey::StatusMembership(status, project_short_id(invoice_id))
}

/// O(1) membership probe: one persistent-storage read, independent of how many
/// invoices share `status`. The marker's value is the invoice's row position
/// in the `StatusIndexEntry` array; presence alone is what membership means
/// here. Reads the full-id key first and falls back to the legacy short-id
/// key for existing invoices (issue #1434).
fn read_status_membership(env: &Env, status: InvoiceStatus, invoice_id: &BytesN<32>) -> bool {
    if env
        .storage()
        .persistent()
        .get::<_, u32>(&status_membership_key(status, invoice_id))
        .is_some()
    {
        return true;
    }
    env.storage()
        .persistent()
        .get::<_, u32>(&legacy_status_membership_key(status, invoice_id))
        .is_some()
}

/// Returns whether the `StatusIndexEntry` row at `position`, holding
/// `invoice_id`, is a live member of `status` (issue #1152).
///
/// Fast path: rows written since issue #831 carry a `StatusMembership`
/// marker that stores the row's position, so `marker == position` proves
/// membership with one small read and no `Invoice` decode. New rows use the
/// full-id marker key and pre-#1434 rows use the legacy short-id key as a
/// fallback. Any other case falls back to the invoice record's current
/// `status`: rows written before markers existed (which may be stale, since
/// the index used to be append-only).
fn is_current_status_row(
    env: &Env,
    status: InvoiceStatus,
    invoice_id: &BytesN<32>,
    position: u32,
) -> bool {
    let marker_key = status_membership_key(status, invoice_id);
    if env.storage().persistent().get::<_, u32>(&marker_key) == Some(position) {
        env.storage()
            .persistent()
            .extend_ttl(&marker_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        return true;
    }
    let legacy_key = legacy_status_membership_key(status, invoice_id);
    if env.storage().persistent().get::<_, u32>(&legacy_key) == Some(position) {
        env.storage()
            .persistent()
            .extend_ttl(&legacy_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        return true;
    }
    env.storage()
        .persistent()
        .get::<_, Invoice>(&DataKey::Invoice(invoice_id.clone()))
        .is_some_and(|invoice| invoice.status == status)
}

/// Marks `invoice_id` as a member of `status` at row `position` of the status
/// index, extending the entry's TTL with the same threshold/extension policy
/// as the rest of invoice storage. Writes the full-id key (issue #1434) and
/// clears any superseded legacy short-id marker.
fn write_status_membership(
    env: &Env,
    status: InvoiceStatus,
    invoice_id: &BytesN<32>,
    position: u32,
) {
    let key = status_membership_key(status, invoice_id);
    env.storage().persistent().set(&key, &position);
    env.storage()
        .persistent()
        .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn increment_status_count(env: &Env, status: InvoiceStatus) {
    let key = DataKey::StatusCount(status as u32);
    let current: u64 = env.storage().persistent().get(&key).unwrap_or(0u64);
    env.storage().persistent().set(&key, &(current + 1));
    // Issue #830: bump the counter with the same TTL policy as every other
    // persistent invoice entry, otherwise it archives and every later
    // `create` / transition that touches it fails.
    env.storage()
        .persistent()
        .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn decrement_status_count(env: &Env, status: InvoiceStatus) {
    let key = DataKey::StatusCount(status as u32);
    let current: u64 = env.storage().persistent().get(&key).unwrap_or(0u64);
    let next = current
        .checked_sub(1)
        .unwrap_or_else(|| panic_with_error!(env, InvoiceError::InvalidStatusTransition));
    env.storage().persistent().set(&key, &next);
    // Issue #830: see `increment_status_count` — the counter must stay live
    // for `read_status_count`/`get_counts` and for later transitions.
    env.storage()
        .persistent()
        .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
}

fn read_status_count(env: &Env, status: InvoiceStatus) -> u64 {
    let key = DataKey::StatusCount(status as u32);
    bump_persistent(env, &key);
    env.storage().persistent().get(&key).unwrap_or(0u64)
}

/// Computes the half-open `[start, end)` index range for one page of an index
/// that currently holds `count` entries.
///
/// Returns `(0, 0)` for any request that starts at or past the end of the
/// index (including an overflowing `page * page_size`), so callers naturally
/// yield an empty `Vec` instead of panicking on out-of-range pages.
///
/// # Panics
/// * [`InvoiceError::InvalidPageSize`] if `page_size > MAX_PAGE_SIZE`.
fn page_range(env: &Env, count: u32, page: u32, page_size: u32) -> (u32, u32) {
    if page_size > MAX_PAGE_SIZE {
        panic_with_error!(env, InvoiceError::InvalidPageSize);
    }
    let start = match page.checked_mul(page_size) {
        Some(start) => start,
        // An overflowing offset is necessarily past the end of any index.
        None => return (0, 0),
    };
    if start >= count {
        return (0, 0);
    }
    let end = core::cmp::min(start.saturating_add(page_size), count);
    (start, end)
}

/// Re-bumps the TTL of a persistent-storage entry that has just been read,
/// using the shared `TTL_THRESHOLD`/`TTL_EXTEND_TO` policy.
///
/// Secondary index entries (`IssuerIndexEntry`, `BuyerIndexEntry`,
/// `StatusIndexEntry`), their `*IndexCount` keys and `Invoice` records of
/// terminal invoices were previously only extended at write time. Reads
/// through `get_by_issuer`/`get_by_buyer`/`get_by_status` therefore did not
/// affect liveness, and entries could be archived between queries (issue #832).
/// Bumping on the read path keeps every entry that is still actually being
/// queried alive. Extending an entry that is not (or no longer) in storage
/// would fail with `MissingValue`, so the bump is guarded by a presence check.
fn bump_persistent(env: &Env, key: &DataKey) {
    let store = env.storage().persistent();
    if store.has(key) {
        store.extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }
}

fn hydrate_ids(env: &Env, ids: Vec<BytesN<32>>) -> Vec<Invoice> {
    let mut result: Vec<Invoice> = Vec::new(env);
    for i in 0..ids.len() {
        let id = ids
            .get(i)
            .unwrap_or_else(|| panic_with_error!(env, InvoiceError::NotFound));
        let inv_key = DataKey::Invoice(id);
        let invoice: Invoice = env
            .storage()
            .persistent()
            .get(&inv_key)
            .unwrap_or_else(|| panic_with_error!(env, InvoiceError::NotFound));
        // Issue #832: terminal invoices (Repaid/Cancelled/Defaulted/Expired)
        // receive no further state transitions, so without this read-time bump
        // their records could archive while the index still references them.
        bump_persistent(env, &inv_key);
        result.push_back(invoice);
    }
    result
}
