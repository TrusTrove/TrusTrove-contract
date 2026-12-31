#![no_std]
// `PoolContract::__constructor` takes 10 contract arguments (issue #826 SDK
// upgrade): under soroban-sdk 23 the `#[contractimpl]`/`contractargs`
// expansion re-emits that signature as generated code that inherits neither a
// fn-level nor an impl-level `#[allow(clippy::too_many_arguments)]` (both were
// verified ineffective with the workspace's clippy), so the suppression has to
// live at the crate root.
#![allow(clippy::too_many_arguments)]

use soroban_sdk::xdr::ToXdr;
use soroban_sdk::{
    contract, contractimpl, contracttype, panic_with_error, token, Address, BytesN, Env, IntoVal,
    String, Symbol, Vec,
};
use trusttrove_pause::{is_paused, require_not_paused, set_paused};

mod bench;
mod constants;
mod errors;
mod events;
mod test;
mod types;

pub use constants::*;

pub use errors::*;
pub use types::*;

/// Default maximum utilization cap (in basis points) written at
/// construction (`__constructor`) time. 8500 bps = 85%. This is the single source of truth for
/// the default: `totals()`'s fallback reads the same constant, so the two call
/// sites can never silently desync if the default is ever changed.
pub const DEFAULT_MAX_UTILIZATION_BPS: u32 = 8500;
/// Maximum utilization cap accepted by `set_max_utilization` (100%).
pub const MAX_UTILIZATION_BPS: u32 = 10_000;
/// Maximum per-invoice exposure limit accepted by `set_max_invoice_exposure`
/// (100% of `TotalDeposits`, issue #1180). `0` disables the limit (unrestricted).
pub const MAX_INVOICE_EXPOSURE_BPS: u32 = 10_000;

/// Upper bound for the admin-settable minimum discount floor enforced by
/// `set_min_discount` (`DataKey::MinDiscountBps`, issue #829). 5000 bps = 50%
/// matches the hard discount cap that `invoice::list_for_financing` enforces
/// (see `SUGGESTED_DISCOUNT_CEILING_BPS`, deliberately equal to the same
/// 5000), so the floor can never exceed a discount an invoice could legally
/// carry. The default floor is 0 (disabled) — choosing a non-zero value is an
/// admin/policy decision, this bound only bounds the mechanism.
pub const MAX_MIN_DISCOUNT_BPS: u32 = 5_000;

/// Mirror of `InvoiceContract::FundingContext` (issue #833).
///
/// `fund_invoice` previously read `(status, face_value, discount_bps)`,
/// `issuer`, `buyer` and `funding_asset` through four separate cross-contract
/// calls into the invoice contract, each re-loading and deserializing the
/// whole `Invoice`. The invoice now exposes the single
/// `get_funding_context(invoice_id) -> FundingContext` view and this pool
/// consumes it with one call.
///
/// The pool never imports the invoice crate in production code (WASM size
/// budget, refs issue #309), so this is a wire-compatible mirror: identical
/// struct name and field names/types, which is all the symbolic
/// `#[contracttype]` map representation depends on. Keep it in sync with
/// `contracts/invoice/src/lib.rs`.
#[contracttype]
#[derive(Clone, Debug)]
pub struct FundingContext {
    /// Invoice status discriminant; `1` means `Listed`.
    pub status: u32,
    /// Face value in USDC stroops.
    pub face_value: u128,
    /// Discount in basis points (1 bp = 0.01%).
    pub discount_bps: u32,
    /// Issuer address (paid the discounted proceeds by `escrow.lock`).
    pub issuer: Address,
    /// Buyer address (repayment obligor).
    pub buyer: Address,
    /// Funding asset address, checked against the pool's `funding_asset`.
    pub funding_asset: Address,
}

#[contract]
pub struct PoolContract;

#[derive(Clone, Copy)]
struct PoolTotals {
    shares: u128,
    deposits: u128,
    funded: u128,
    cumulative_funded: u128,
    yield_distributed: u128,
    loss_realised: u128,
    active_invoices: u32,
    max_utilization_bps: u32,
}

#[contractimpl]
impl PoolContract {
    /// Constructs the pool contract with admin and external contract references.
    ///
    /// Runs atomically at deploy time (Soroban protocol constructor, #827):
    /// there is no window in which the instance exists without its wiring, so
    /// no one can front-run initialization.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `admin` - The admin address for this contract.
    /// * `invoice_contract` - The invoice contract address.
    /// * `escrow_contract` - The escrow contract address.
    /// * `funding_asset` - The asset this pool instance funds invoices with.
    /// * `registry_contract` - The registry contract address, consulted by
    ///   `fund_invoice` to re-verify the issuer and buyer are still verified
    ///   before pool capital is committed.
    /// * `treasury` - The treasury address receiving protocol fee cuts (may equal admin initially).
    /// * `min_initial_deposit` - The minimum first deposit an empty pool will
    ///   accept, in `funding_asset` stroops. Callers funding an asset with
    ///   different decimals than the original USDC-only pool must scale this
    ///   accordingly rather than reuse `DEFAULT_MIN_INITIAL_DEPOSIT`.
    /// * `share_name` - SEP-41 `name()` of this pool's LP share token, e.g.
    ///   `"TrusTrove USDC Pool Shares"`. Must be non-empty.
    /// * `share_symbol` - SEP-41 `symbol()` of this pool's LP share token, e.g.
    ///   `"TT-USDC"`. Must be non-empty.
    /// * `share_decimals` - SEP-41 `decimals()` of this pool's LP share token.
    ///   Per `docs/SEP41_DESIGN.md` this must match `funding_asset`'s own
    ///   decimals, since shares are issued in the funding asset's base units.
    ///
    /// Share metadata is configured per instance, alongside `min_initial_deposit`
    /// and for the same reason: under the `pool_factory` model each pool funds a
    /// different asset, so a deploy for an asset with other than 7 decimals
    /// supplies its own name, symbol and precision. Fixing it at
    /// construction (`__constructor`) also means a wallet never sees an LP's share balance
    /// silently re-labelled under a different symbol.
    ///
    /// Protocol fee storage (`DataKey::ProtocolFeeBps`) is explicitly initialized to 0 bps
    /// and `DataKey::TreasuryAddress` is initialized to the provided `treasury` address.
    ///
    /// # Auth
    /// Requires authorization from `admin`.
    ///
    /// # Wiring order
    /// `escrow_contract` must already be constructed before this deployment,
    /// since the constructor cross-checks `escrow_contract.get_usdc_asset()`
    /// against its own `funding_asset` to catch a misconfigured deploy where
    /// escrow was wired up with a different token.
    ///
    /// # Panics
    /// * `InvalidConfiguration` if core contract addresses collide, if
    ///   `treasury` equals the pool itself or any settlement contract address,
    ///   or if `share_name`/`share_symbol` is empty (a wallet that cannot
    ///   render the share token is treated as a misconfigured deploy).
    /// * `EscrowAssetMismatch` if `escrow_contract`'s configured USDC asset
    ///   does not match `funding_asset`.
    ///   A panic here aborts the deployment transaction, so no misconfigured
    ///   instance is ever created. `AlreadyInitialized` is unreachable from
    ///   this entry point (the protocol invokes the constructor exactly once)
    ///   and is kept only for error-code stability.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    ///
    /// # Example
    /// ```ignore
    /// // escrow first, then the pool, each constructed at deploy time:
    /// // env.register_at(EscrowContract, (admin, pool_addr, usdc), pool_addr)
    /// // env.register(PoolContract, (admin, invoice, escrow, usdc, registry,
    /// //     treasury, min_deposit, share_name, share_symbol, share_decimals))
    /// ```
    // One-shot wiring for a pool instance: six contract/admin references, the
    // treasury, the deposit floor and the three SEP-41 share-metadata values.
    // Bundling the metadata into a struct would clear the argument-count lint
    // but would make the constructor's wiring less explicit at call sites.
    #[allow(clippy::too_many_arguments)]
    pub fn __constructor(
        env: Env,
        admin: Address,
        invoice_contract: Address,
        escrow_contract: Address,
        funding_asset: Address,
        registry_contract: Address,
        treasury: Address,
        min_initial_deposit: u128,
        share_name: String,
        share_symbol: String,
        share_decimals: u32,
    ) {
        require_not_paused(&env);
        if admin == invoice_contract
            || admin == escrow_contract
            || admin == funding_asset
            || admin == registry_contract
            || invoice_contract == escrow_contract
            || invoice_contract == funding_asset
            || invoice_contract == registry_contract
            || escrow_contract == funding_asset
            || escrow_contract == registry_contract
            || funding_asset == registry_contract
        {
            panic_with_error!(&env, PoolError::InvalidConfiguration);
        }
        if share_name.is_empty() || share_symbol.is_empty() {
            panic_with_error!(&env, PoolError::InvalidConfiguration);
        }
        Self::assert_valid_treasury(
            &env,
            &treasury,
            &invoice_contract,
            &escrow_contract,
            &funding_asset,
            &registry_contract,
        );

        // Cross-check that the escrow contract being wired in was itself
        // initialized with the same funding_asset. A mismatch here would only
        // otherwise surface later as a failed token transfer inside
        // fund_invoice's escrow.lock call, since escrow.lock pulls funds
        // using escrow's own configured token client. This requires
        // escrow_contract to already be constructed at the time the pool's
        // __constructor runs.
        let args = Vec::new(&env);
        let escrow_funding_asset: Address =
            env.invoke_contract(&escrow_contract, &Symbol::new(&env, "get_usdc_asset"), args);
        if escrow_funding_asset != funding_asset {
            panic_with_error!(&env, PoolError::EscrowAssetMismatch);
        }

        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::InvoiceContract, &invoice_contract);
        env.storage()
            .instance()
            .set(&DataKey::EscrowContract, &escrow_contract);
        env.storage()
            .instance()
            .set(&DataKey::FundingAsset, &funding_asset);
        env.storage()
            .instance()
            .set(&DataKey::RegistryContract, &registry_contract);
        env.storage().instance().set(&DataKey::TotalShares, &0u128);
        env.storage()
            .instance()
            .set(&DataKey::TotalDeposits, &0u128);
        env.storage().instance().set(&DataKey::TotalFunded, &0u128);
        env.storage()
            .instance()
            .set(&DataKey::CumulativeFunded, &0u128);
        env.storage()
            .instance()
            .set(&DataKey::TotalYieldDistributed, &0u128);
        env.storage()
            .instance()
            .set(&DataKey::ActiveInvoiceCount, &0u32);
        env.storage()
            .instance()
            .set(&DataKey::MaxUtilizationBps, &DEFAULT_MAX_UTILIZATION_BPS);
        env.storage().instance().set(&DataKey::FeeBps, &0u32); // Default to 0% fee
        env.storage()
            .instance()
            .set(&DataKey::TotalLossRealised, &0u128);
        // Explicitly set DataKey::ProtocolFeeBps to 0 and DataKey::TreasuryAddress to treasury
        env.storage()
            .instance()
            .set(&DataKey::ProtocolFeeBps, &0u32);
        env.storage()
            .instance()
            .set(&DataKey::TreasuryAddress, &treasury);
        env.storage()
            .instance()
            .set(&DataKey::MinInitialDeposit, &min_initial_deposit);
        env.storage()
            .instance()
            .set(&DataKey::ShareName, &share_name);
        env.storage()
            .instance()
            .set(&DataKey::ShareSymbol, &share_symbol);
        env.storage()
            .instance()
            .set(&DataKey::ShareDecimals, &share_decimals);
        // Explicitly set DataKey::MinDiscountBps to 0 (no yield floor), the
        // same convention as ProtocolFeeBps above. Instances predating the
        // floor keep reading 0 through the `unwrap_or(0)` fallbacks (#829).
        env.storage()
            .instance()
            .set(&DataKey::MinDiscountBps, &0u32);
        // No maximum realised-loss threshold at construction (issue #1289);
        // instances predating the key read the same `None` fallback.
        env.storage()
            .instance()
            .set(&DataKey::MaxLossThresholdBps, &Option::<u32>::None);
        env.storage()
            .instance()
            .set(&DataKey::DepositLockPeriod, &0u64);
        Self::extend_instance_ttl(&env);

        events::pool_initialized(
            &env,
            &admin,
            &invoice_contract,
            &escrow_contract,
            &funding_asset,
        );
    }

    /// Sets the admin-configurable per-LP deposit lock period in seconds (issue #1283).
    /// Defaults to 0 (no lock).
    ///
    /// # Auth
    /// Requires authorization from `admin`.
    pub fn set_deposit_lock_period(env: Env, lock_period_secs: u64) {
        require_not_paused(&env);
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::DepositLockPeriod, &lock_period_secs);
        Self::extend_instance_ttl(&env);
    }

    /// Returns the admin-configured deposit lock period in seconds (issue #1283).
    pub fn get_deposit_lock_period(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::DepositLockPeriod)
            .unwrap_or(0)
    }

    /// Returns the funding asset used by the pool.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `PoolError::NotInitialized` if the contract has not been initialized
    ///   (missing `FundingAsset`).
    ///
    /// # Returns
    /// * `Address` - The funding asset address.
    ///
    /// # Example
    /// ```ignore
    /// let asset = client.get_funding_asset();
    /// ```
    pub fn get_funding_asset(env: Env) -> Address {
        Self::funding_asset(&env)
    }

    /// Deprecated alias for [`Self::get_funding_asset`], kept so integrators
    /// built against the pre-factory USDC-only naming keep working. New
    /// callers should use `get_funding_asset` instead.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `PoolError::NotInitialized` if the contract has not been initialized
    ///   (missing `FundingAsset`), matching [`Self::get_funding_asset`].
    ///
    /// # Returns
    /// * `Address` - The funding asset address.
    ///
    /// # Example
    /// ```ignore
    /// let asset = client.get_usdc_asset();
    /// ```
    pub fn get_usdc_asset(env: Env) -> Address {
        Self::funding_asset(&env)
    }

    /// Returns the decimal precision of the pool's funding asset (issue #1187).
    ///
    /// Generic consumers need this to format funding-asset amounts: the pool
    /// stores every amount (deposits, funded principal, repayments) in the
    /// asset's base units, and only the token contract knows how many of those
    /// units make one whole unit. The value is read live from the configured
    /// funding asset's SEP-41 `decimals()` view; nothing is cached, so a token
    /// upgrade that changes its precision is reflected immediately.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has no configured funding asset.
    /// * `InvalidAssetDecimals` if the token call fails or returns a value
    ///   above `MAX_FUNDING_ASSET_DECIMALS`, so a malformed token response is
    ///   never reported as a usable precision.
    ///
    /// # Returns
    /// * `u32` - The funding asset's decimal precision.
    ///
    /// # Example
    /// ```ignore
    /// // 1 whole USDC is 10^7 base units.
    /// let decimals = client.get_funding_asset_decimals();
    /// ```
    pub fn get_funding_asset_decimals(env: Env) -> u32 {
        let asset = Self::funding_asset(&env);
        let decimals = env.try_invoke_contract::<u32, soroban_sdk::Error>(
            &asset,
            &Symbol::new(&env, "decimals"),
            Vec::new(&env),
        );
        let Ok(Ok(decimals)) = decimals else {
            panic_with_error!(&env, PoolError::InvalidAssetDecimals);
        };
        if decimals > MAX_FUNDING_ASSET_DECIMALS {
            panic_with_error!(&env, PoolError::InvalidAssetDecimals);
        }
        decimals
    }

    /// Returns the decimal precision wallets use to render LP share balances
    /// (SEP-41 `decimals`).
    ///
    /// Shares are issued in the funding asset's base units, so
    /// `docs/SEP41_DESIGN.md` requires this to match the funding asset's own
    /// decimals; the `__constructor` therefore takes a `share_decimals` per instance.
    /// The `DEFAULT_SHARE_DECIMALS` fallback covers instances that predate it,
    /// which were all USDC pools.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Returns
    /// * `u32` - This instance's share decimals, or 7 if never configured.
    ///
    /// # Example
    /// ```ignore
    /// let decimals = client.decimals();
    /// ```
    pub fn decimals(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::ShareDecimals)
            .unwrap_or(DEFAULT_SHARE_DECIMALS)
    }

    /// Returns this pool's LP share token name (SEP-41 `name`), as configured
    /// by the `__constructor`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `NotInitialized` if the `__constructor` has not stored the name yet.
    ///
    /// # Returns
    /// * `String` - The share token name.
    ///
    /// # Example
    /// ```ignore
    /// let name = client.name();
    /// ```
    pub fn name(env: Env) -> String {
        env.storage()
            .instance()
            .get(&DataKey::ShareName)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized))
    }

    /// Returns this pool's LP share token symbol (SEP-41 `symbol`), as
    /// configured by the `__constructor`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `NotInitialized` if the `__constructor` has not stored the symbol yet.
    ///
    /// # Returns
    /// * `String` - The share token symbol.
    ///
    /// # Example
    /// ```ignore
    /// let symbol = client.symbol();
    /// ```
    pub fn symbol(env: Env) -> String {
        env.storage()
            .instance()
            .get(&DataKey::ShareSymbol)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized))
    }

    /// Returns the admin address for the pool.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `PoolError::NotInitialized` if the contract has not been initialized
    ///   (missing `Admin`).
    ///
    /// # Returns
    /// * `Address` - The admin address.
    ///
    /// # Example
    /// ```ignore
    /// let admin = client.get_admin();
    /// ```
    pub fn get_admin(env: Env) -> Address {
        Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized))
    }

    /// Replaces this contract's Wasm with an installed Wasm using the stored admin.
    ///
    /// The contract address and storage are preserved. Emits an `upgraded`
    /// event carrying the new Wasm hash.
    ///
    /// # Panics
    /// * `PoolError::NotInitialized` if no admin is stored.
    pub fn upgrade(env: Env, new_wasm_hash: BytesN<32>) {
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();

        env.deployer()
            .update_current_contract_wasm(new_wasm_hash.clone());
        Self::extend_instance_ttl(&env);
        events::upgraded(&env, &new_wasm_hash);
    }

    /// Transfers pool admin ownership to `new_admin`.
    ///
    /// Uses the dual-authorization pattern shared with `RegistryContract` and
    /// `InvoiceContract`: both the current admin and the incoming `new_admin`
    /// must sign. This stops ownership from being handed to an address that has
    /// not consented (e.g. a mistyped address) and stops a compromised current
    /// admin from unilaterally installing a key it controls. Emits
    /// `ownership_transferred`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `new_admin` - The address that will become the pool admin.
    ///
    /// # Auth
    /// Requires authorization from both the current admin and `new_admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has not been initialized.
    /// * `ContractPaused` (via `trusttrove_pause::require_not_paused`) if the
    ///   pool is paused.
    ///
    /// # Example
    /// ```ignore
    /// client.transfer_ownership(&new_admin);
    /// ```
    pub fn transfer_ownership(env: Env, new_admin: Address) {
        require_not_paused(&env);
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        new_admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &new_admin);
        events::ownership_transferred(&env, &admin, &new_admin);
        Self::extend_instance_ttl(&env);
    }

    /// Engages the emergency circuit breaker.
    ///
    /// While paused every state-changing entry point reverts with
    /// `ContractPaused`, while read-only views (`get_stats`, `balance`,
    /// `get_lp_position`, ...) stay callable. Only the stored admin may pause,
    /// and [`Self::unpause`] is intentionally never guarded so a paused pool can
    /// always be resumed. Emits `paused`.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has not been initialized.
    ///
    /// # Example
    /// ```ignore
    /// client.pause();
    /// ```
    pub fn pause(env: Env) {
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        set_paused(&env, true);
        events::paused(&env, &admin);
        Self::extend_instance_ttl(&env);
    }

    /// Disengages the emergency circuit breaker, restoring state-changing calls.
    ///
    /// Deliberately *not* guarded by `require_not_paused`: otherwise a paused
    /// pool could never be resumed. Emits `unpaused`.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has not been initialized.
    ///
    /// # Example
    /// ```ignore
    /// client.unpause();
    /// ```
    pub fn unpause(env: Env) {
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        set_paused(&env, false);
        events::unpaused(&env, &admin);
        Self::extend_instance_ttl(&env);
    }

    /// Pauses new invoice funding only (issue #1287).
    ///
    /// For an incident that calls for stopping new advances while money keeps
    /// flowing out of and back into the pool: while funding is paused,
    /// `fund_invoice`, `batch_fund_invoice` and `batch_fund_invoice_tolerant`
    /// revert with `FundingPaused`,
    /// `get_max_fundable_amount` reports `0` and `get_funding_eligibility`
    /// lists `FundingRejectionReason::FundingPaused`. Repayment
    /// (`receive_repayment`, `receive_repayment_with_refund`), default
    /// resolution (`handle_default`), LP `deposit` and `withdraw` continue
    /// under their existing rules. This is separate from [`Self::pause`], the
    /// full circuit breaker. Pausing again while already paused is harmless.
    /// Emits `funding_paused`.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has not been initialized.
    ///
    /// # Example
    /// ```ignore
    /// client.pause_funding();
    /// ```
    pub fn pause_funding(env: Env) {
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        env.storage().instance().set(&DataKey::FundingPaused, &true);
        events::funding_paused(&env, &admin);
        Self::extend_instance_ttl(&env);
    }

    /// Resumes new invoice funding after [`Self::pause_funding`] (issue #1287).
    ///
    /// Not guarded by the full circuit breaker, like [`Self::unpause`], so the
    /// funding pause can always be lifted. Emits `funding_unpaused`.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has not been initialized.
    ///
    /// # Example
    /// ```ignore
    /// client.unpause_funding();
    /// ```
    pub fn unpause_funding(env: Env) {
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        env.storage().instance().remove(&DataKey::FundingPaused);
        events::funding_unpaused(&env, &admin);
        Self::extend_instance_ttl(&env);
    }

    /// Returns whether new invoice funding is paused (issue #1287). `false`
    /// for pools that never paused funding.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Returns
    /// * `bool` - `true` while `pause_funding` is in effect.
    pub fn is_funding_paused(env: Env) -> bool {
        Self::funding_paused(&env)
    }

    fn funding_paused(env: &Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::FundingPaused)
            .unwrap_or(false)
    }

    fn require_funding_not_paused(env: &Env) {
        if Self::funding_paused(env) {
            panic_with_error!(env, PoolError::FundingPaused);
        }
    }

    /// Returns the live protocol fee in basis points, as charged on settlement.
    /// This is a compatibility alias for `get_protocol_fee_bps`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `PoolError::NotInitialized` if the contract has not been initialized
    ///   (missing `Admin`).
    ///
    /// # Returns
    /// * `u32` - The protocol fee in basis points.
    ///
    /// # Example
    /// ```ignore
    /// let fee_bps = client.get_fee_bps();
    /// ```
    pub fn get_fee_bps(env: Env) -> u32 {
        if Self::admin(&env).is_none() {
            panic_with_error!(&env, PoolError::NotInitialized);
        }
        Self::get_protocol_fee_bps(env)
    }

    /// Deprecated compatibility alias for `get_treasury`.
    /// Prefer `get_treasury` for new integrations.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `PoolError::NotInitialized` if the contract has not been initialized
    ///   (neither a treasury nor an admin is stored).
    ///
    /// # Returns
    /// * `Address` - The treasury address.
    ///
    /// # Example
    /// ```ignore
    /// let treasury = client.get_treasury_address();
    /// ```
    pub fn get_treasury_address(env: Env) -> Address {
        Self::get_treasury(env)
    }

    /// Returns the invoice contract address configured for the pool.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `PoolError::NotInitialized` if the contract has not been initialized
    ///   (missing `InvoiceContract`).
    ///
    /// # Returns
    /// * `Address` - The invoice contract address.
    ///
    /// # Example
    /// ```ignore
    /// let invoice = client.get_invoice_contract();
    /// ```
    pub fn get_invoice_contract(env: Env) -> Address {
        Self::invoice_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized))
    }

    /// Returns the escrow contract address configured for the pool.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `PoolError::NotInitialized` if the contract has not been initialized
    ///   (missing `EscrowContract`).
    ///
    /// # Returns
    /// * `Address` - The escrow contract address.
    ///
    /// # Example
    /// ```ignore
    /// let escrow = client.get_escrow_contract();
    /// ```
    pub fn get_escrow_contract(env: Env) -> Address {
        Self::escrow_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized))
    }

    /// Deposits USDC from an LP and issues pool shares.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `lp` - The liquidity provider address.
    /// * `usdc_amount` - The amount of USDC to deposit.
    ///
    /// # Auth
    /// Requires self-authorization from `lp` (via `lp.require_auth()`).
    ///
    /// # Panics
    /// * `InvalidAmount` if `usdc_amount` is zero, exceeds `i128::MAX` (not representable as a token amount, issue #1018), or if initial deposit is below this instance's configured minimum (see the `__constructor`'s `min_initial_deposit`).
    /// * `MinimumDeposit` if the deposit is too small to mint at least 1 share
    ///   at the current share price (prevents 0-share dust deposits).
    /// * `Overflow` if `usdc_amount * total_shares` would overflow `u128`
    ///   while computing the proportional share price.
    ///
    /// Successful deposits also increment the lifetime deposited-volume
    /// counter exposed by [`Self::get_lifetime_deposited_volume`]; withdrawals
    /// never reduce it (#1172).
    ///
    /// # Returns
    /// * `u128` - The number of shares issued.
    ///
    /// # Example
    /// ```ignore
    /// let shares = client.deposit(&lp, 10_000_000);
    /// ```
    pub fn deposit(env: Env, lp: Address, usdc_amount: u128) -> u128 {
        require_not_paused(&env);
        Self::require_initialized(&env);
        lp.require_auth();
        let shares_to_issue = Self::shares_for_deposit(&env, usdc_amount);
        let cap = Self::get_lp_deposit_cap(env.clone());
        if cap != 0 {
            let current = Self::get_lp_position(env.clone(), lp.clone()).usdc_value;
            if usdc_amount > cap.saturating_sub(current) {
                panic_with_error!(&env, PoolError::InvalidAmount);
            }
        }
        let totals = Self::totals(&env);
        let total_deposits = totals.deposits;
        let utilization_before =
            Self::utilization_bps_or_panic(&env, totals.funded, total_deposits);

        let usdc_id = Self::funding_asset(&env);
        let usdc = token::Client::new(&env, &usdc_id);
        usdc.transfer(&lp, env.current_contract_address(), &(usdc_amount as i128));

        let resulting_shares = Self::_mint(&env, &lp, shares_to_issue);
        let new_total_deposits = total_deposits + usdc_amount;
        env.storage()
            .instance()
            .set(&DataKey::TotalDeposits, &new_total_deposits);
        Self::bump_lifetime_volume(&env, &DataKey::LifetimeDepositedVolume, usdc_amount);

        let utilization_after =
            Self::utilization_bps_or_panic(&env, totals.funded, new_total_deposits);
        if utilization_before != utilization_after {
            events::utilization_updated(&env, utilization_before, utilization_after);
        }

        let lp_deposit_count_key = DataKey::LPDepositCount(lp.clone());
        let count: u32 = env
            .storage()
            .persistent()
            .get(&lp_deposit_count_key)
            .unwrap_or(0);
        env.storage()
            .persistent()
            .set(&lp_deposit_count_key, &(count + 1));
        env.storage()
            .persistent()
            .extend_ttl(&lp_deposit_count_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        let lp_init_key = DataKey::LPInitialDeposit(lp.clone());
        let init_dep: u128 = env.storage().persistent().get(&lp_init_key).unwrap_or(0);
        let resulting_principal = init_dep + usdc_amount;
        env.storage()
            .persistent()
            .set(&lp_init_key, &resulting_principal);
        env.storage()
            .persistent()
            .extend_ttl(&lp_init_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        let lock_period: u64 = env
            .storage()
            .instance()
            .get(&DataKey::DepositLockPeriod)
            .unwrap_or(0);
        let unlock_time = env.ledger().timestamp() + lock_period;
        let unlock_key = DataKey::LPUnlockTime(lp.clone());
        let existing_unlock: u64 = env.storage().persistent().get(&unlock_key).unwrap_or(0);
        let final_unlock = if unlock_time > existing_unlock {
            unlock_time
        } else {
            existing_unlock
        };
        env.storage().persistent().set(&unlock_key, &final_unlock);
        env.storage()
            .persistent()
            .extend_ttl(&unlock_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        // Emit the checkpoint before the long-standing `lp_deposited` event so
        // existing consumers that read the last pool event keep seeing the
        // same event they did before #1292.
        events::lp_position_checkpoint(
            &env,
            &lp,
            resulting_shares,
            resulting_principal,
            env.ledger().timestamp(),
        );
        events::lp_deposited(&env, &lp, usdc_amount, shares_to_issue);
        // #865: deposit is the most frequent LP write path; like every other
        // state-changing entrypoint it must refresh the instance TTL (the
        // regression of #281 was introduced when the bump was lost in the
        // _mint/_burn refactor), so a pool with only LP activity never
        // expires its instance entry.
        Self::extend_instance_ttl(&env);
        shares_to_issue
    }

    /// Previews the number of pool shares a deposit would mint.
    ///
    /// Uses the same proportional calculation and rounding as `deposit`, and
    /// only reads pool state. No authorization is required.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `usdc_amount` - The amount of USDC to deposit.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `InvalidAmount` if `usdc_amount` is zero or is below the configured
    ///   minimum for an initial deposit.
    /// * `MinimumDeposit` if the amount rounds down to zero shares.
    /// * `Overflow` if `usdc_amount * total_shares` overflows `u128`.
    ///
    /// # Returns
    /// * `u128` - The number of shares `deposit` would issue.
    ///
    /// # Example
    /// ```ignore
    /// let shares = client.preview_deposit(10_000_000);
    /// ```
    pub fn preview_deposit(env: Env, usdc_amount: u128) -> u128 {
        Self::require_initialized(&env);
        Self::shares_for_deposit(&env, usdc_amount)
    }

    /// Previews the USDC redemption amount for `shares` without requiring
    /// authorization or changing contract state.
    ///
    /// The calculation and liquidity check match `withdraw`; this method does
    /// not check an LP balance because it accepts no LP address.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `shares` - The number of pool shares to redeem.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has not been initialized.
    /// * `InvalidAmount` if `shares` is zero or the pool has no shares.
    /// * `MinimumDeposit` if the redemption rounds down to zero.
    /// * `InsufficientLiquidity` if available USDC is below the redemption
    ///   amount.
    /// * `Overflow` if `shares * total_deposits` overflows `u128`.
    ///
    /// # Returns
    /// * `u128` - The USDC amount that `withdraw` would transfer for these
    ///   shares, assuming the caller owns them.
    ///
    /// # Example
    /// ```ignore
    /// let usdc = client.preview_withdraw(500);
    /// ```
    pub fn preview_withdraw(env: Env, shares: u128) -> u128 {
        Self::require_initialized(&env);
        Self::preview_withdraw_amount(&env, shares)
    }

    /// Previews the USDC amount, principal portion, and yield portion for an
    /// LP redeeming `shares` without requiring authorization or changing
    /// contract state (issue #1185).
    ///
    /// This view uses the exact rounding and validation rules of `withdraw`:
    /// `usdc_amount = (shares * total_deposits) / total_shares` and
    /// `principal_amount = (shares * lp_initial_deposit) / lp_shares`, both
    /// truncated toward zero, with `yield_amount = usdc_amount -
    /// principal_amount` saturating at zero. It applies the same LP share,
    /// minimum-amount, liquidity, and overflow checks as `withdraw`, but does
    /// not submit a transfer or mutate any state.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `lp` - The liquidity provider address whose principal is inspected.
    /// * `shares` - The number of pool shares to redeem.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `InvalidAmount` if `shares` is zero or the pool has no shares.
    /// * `NoShares` if the LP has no recorded share balance.
    /// * `InsufficientShares` if `shares` exceeds the LP's share balance.
    /// * `MinimumDeposit` if the redemption rounds down to zero.
    /// * `InsufficientLiquidity` if available USDC is below the redemption
    ///   amount.
    /// * `Overflow` if `shares * total_deposits` or
    ///   `shares * lp_initial_deposit` overflows `u128`.
    ///
    /// # Returns
    /// * `WithdrawalPreview` - `usdc_amount`, `principal_amount`, and
    ///   `yield_amount` for the requested shares.
    ///
    /// # Example
    /// ```ignore
    /// let preview = client.preview_withdraw_breakdown(&lp, &500);
    /// ```
    pub fn preview_withdraw_breakdown(env: Env, lp: Address, shares: u128) -> WithdrawalPreview {
        Self::require_initialized(&env);
        if shares == 0 {
            panic_with_error!(&env, PoolError::InvalidAmount);
        }
        let lp_shares: u128 = env
            .storage()
            .persistent()
            .get(&DataKey::LPShares(lp.clone()))
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NoShares));
        if shares > lp_shares {
            panic_with_error!(&env, PoolError::InsufficientShares);
        }
        let usdc_amount = Self::preview_withdraw_amount(&env, shares);
        let (principal_amount, yield_amount) =
            Self::withdraw_position_breakdown(&env, &lp, lp_shares, shares, usdc_amount);
        WithdrawalPreview {
            usdc_amount,
            principal_amount,
            yield_amount,
        }
    }
    /// Withdraws shares from the pool and transfers funding assets to the LP,
    /// reverting if the proceeds are below the caller-supplied minimum.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `lp` - The liquidity provider address.
    /// * `shares` - The number of shares to withdraw.
    /// * `min_amount` - The minimum amount of funding asset expected.
    ///
    /// # Auth
    /// Requires self-authorization from `lp` (via `lp.require_auth()`).
    ///
    /// # Panics
    /// * `MinimumProceedsNotMet` if the computed proceeds are below `min_amount`.
    /// * Plus all panics from `withdraw`.
    pub fn withdraw_with_min_amount(env: Env, lp: Address, shares: u128, min_amount: u128) -> u128 {
        let usdc_to_return = Self::preview_withdraw(env.clone(), shares);
        if usdc_to_return < min_amount {
            panic_with_error!(&env, PoolError::MinimumProceedsNotMet);
        }
        Self::withdraw(env, lp, shares)
    }

    /// Withdraws shares from the pool and transfers USDC to the LP.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `lp` - The liquidity provider address.
    /// * `shares` - The number of shares to withdraw.
    ///
    /// # Auth
    /// Requires self-authorization from `lp` (via `lp.require_auth()`).
    ///
    /// # Panics
    /// * `InvalidAmount` if `shares` is zero.
    /// * `NoShares` if the LP has no shares.
    /// * `InsufficientShares` if the LP does not own enough shares.
    /// * `MinimumDeposit` if the computed USDC redemption rounds down to zero
    ///   (dust-guard: prevents burning shares for nothing when the share price
    ///   is very high relative to the number of shares redeemed).
    /// * `InsufficientLiquidity` if the pool lacks enough available USDC.
    /// * `Overflow` if `shares * total_deposits` (or `shares * lp_initial_deposit`)
    ///   would overflow `u128` while computing the redemption amount.
    ///
    /// # Notes
    /// Principal is tracked as one aggregate amount per LP, not as per-deposit
    /// lots. A withdrawal allocates that principal pro rata across the LP's
    /// shares, so its yield attribution can differ from FIFO or HIFO lot
    /// accounting after deposits at different share prices. On full withdrawal
    /// (remaining shares reach zero), `LPInitialDeposit` and `LPDepositCount`
    /// are removed so a subsequent deposit starts a fresh accounting cycle.
    ///
    /// # Integer Accounting and Rounding Invariants
    /// Both the redemption amount and the principal portion calculation use
    /// integer division which truncates toward zero:
    /// - `usdc_to_return = (shares * total_deposits) / total_shares`
    /// - `principal_portion = (shares * lp_initial_deposit) / lp_shares`
    ///
    /// Across any partial withdrawal:
    /// - `TotalShares` is decremented by exactly `shares`, strictly matching the
    ///   sum of all surviving LP share balances.
    /// - `TotalDeposits` is decremented by `usdc_to_return`. Because integer division
    ///   rounds down, any fractional remainder stays in `TotalDeposits`, preserving
    ///   solvency (`total_deposits >= sum(lp_position.usdc_value)`) and ensuring the
    ///   effective share price for remaining shares never drops due to another LP's
    ///   withdrawal.
    /// - The LP's tracked principal is decremented by `principal_portion` (with any
    ///   rounding remainder staying in `LPInitialDeposit`), and realised yield is
    ///   credited as `usdc_to_return.saturating_sub(principal_portion)`.
    ///
    /// Successful withdrawals increment the lifetime withdrawn-volume counter
    /// exposed by [`Self::get_lifetime_withdrawn_volume`]. Only LP redemptions
    /// through this entry point count: internal funding transfers to escrow
    /// and failed calls leave the counter unchanged (#1173).
    ///
    /// # Returns
    /// * `u128` - The amount of USDC returned.
    ///
    /// # Example
    /// ```ignore
    /// let returned = client.withdraw(&lp, 500);
    /// ```
    pub fn withdraw(env: Env, lp: Address, shares: u128) -> u128 {
        require_not_paused(&env);
        Self::require_initialized(&env);
        lp.require_auth();
        if shares == 0 {
            panic_with_error!(&env, PoolError::InvalidAmount);
        }

        let lp_shares_key = DataKey::LPShares(lp.clone());
        let lp_shares: u128 = env
            .storage()
            .persistent()
            .get(&lp_shares_key)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NoShares));
        if shares > lp_shares {
            panic_with_error!(&env, PoolError::InsufficientShares);
        }

        let unlock_key = DataKey::LPUnlockTime(lp.clone());
        let unlock_time: u64 = env.storage().persistent().get(&unlock_key).unwrap_or(0);
        if env.ledger().timestamp() < unlock_time {
            panic_with_error!(&env, PoolError::DepositLocked);
        }

        let totals = Self::totals(&env);
        let total_deposits = totals.deposits;
        let utilization_before =
            Self::utilization_bps_or_panic(&env, totals.funded, total_deposits);
        let usdc_to_return = Self::preview_withdraw_amount(&env, shares);

        let usdc_id = Self::funding_asset(&env);
        let usdc = token::Client::new(&env, &usdc_id);
        usdc.transfer(
            &env.current_contract_address(),
            &lp,
            &(usdc_to_return as i128),
        );

        let remaining_shares = Self::_burn(&env, &lp, shares);
        let new_total_deposits = total_deposits - usdc_to_return;
        env.storage()
            .instance()
            .set(&DataKey::TotalDeposits, &new_total_deposits);
        Self::bump_lifetime_volume(&env, &DataKey::LifetimeWithdrawnVolume, usdc_to_return);

        let utilization_after =
            Self::utilization_bps_or_panic(&env, totals.funded, new_total_deposits);
        if utilization_before != utilization_after {
            events::utilization_updated(&env, utilization_before, utilization_after);
        }

        if remaining_shares == 0 {
            // Full withdrawal: reset LP-scoped storage to prevent stale state
            // on re-deposit. LPInitialDeposit is zeroed below via the
            // principal_portion calculation; LPDepositCount and LPUnlockTime must be removed too.
            let dep_count_key = DataKey::LPDepositCount(lp.clone());
            env.storage().persistent().remove(&dep_count_key);
            let unlock_key = DataKey::LPUnlockTime(lp.clone());
            env.storage().persistent().remove(&unlock_key);
        }

        let init_dep_key = DataKey::LPInitialDeposit(lp.clone());
        let init_dep: u128 = env.storage().persistent().get(&init_dep_key).unwrap_or(0);
        let (principal_portion, yield_earned) =
            Self::withdraw_position_breakdown(&env, &lp, lp_shares, shares, usdc_to_return);

        let new_init_dep = init_dep.saturating_sub(principal_portion);
        if new_init_dep > 0 {
            env.storage().persistent().set(&init_dep_key, &new_init_dep);
            env.storage()
                .persistent()
                .extend_ttl(&init_dep_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        } else {
            env.storage().persistent().remove(&init_dep_key);
        }

        let yield_key = DataKey::LPYieldEarned(lp.clone());
        let prev_yield: u128 = env.storage().persistent().get(&yield_key).unwrap_or(0);
        env.storage()
            .persistent()
            .set(&yield_key, &(prev_yield + yield_earned));
        env.storage()
            .persistent()
            .extend_ttl(&yield_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        events::lp_position_checkpoint(
            &env,
            &lp,
            remaining_shares,
            new_init_dep,
            env.ledger().timestamp(),
        );
        events::lp_withdrawn(&env, &lp, usdc_to_return, shares);
        // #865: mirror of the deposit fix — the withdrawal success path must
        // bump the instance TTL too, otherwise the LP-facing entrypoints
        // alone cannot keep an active pool's instance alive.
        Self::extend_instance_ttl(&env);
        usdc_to_return
    }

    /// Moves `amount` LP shares from `from` to `to` — the standard SEP-41
    /// `transfer` entry point.
    ///
    /// This is the function generic `soroban_sdk::token::Client` integrations
    /// call. It shares one balance-movement path with `transfer_from`
    /// (`Self::move_shares`), so authorization, balance checks, and the
    /// `shares_transferred` event behave identically on both routes. A
    /// previous attempt introduced two competing `transfer` definitions (the
    /// SEP-41 entry point and `transfer_shares` logic under the same name);
    /// this single entry point plus the shared `move_shares` helper is the
    /// duplicate-free resolution.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `from` - The address transferring shares (must authorize).
    /// * `to` - The address receiving shares.
    /// * `amount` - The number of shares to move.
    ///
    /// # Auth
    /// Requires authorization from `from` (via `from.require_auth()`).
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `InvalidAmount` if `amount` is zero or negative.
    /// * `NoShares` if `from` has no shares.
    /// * `InsufficientBalance` if `from` does not own enough shares.
    ///
    /// # Returns
    /// * `()` - No value is returned. Emits `shares_transferred`.
    ///
    /// # Example
    /// ```ignore
    /// let shares_token = soroban_sdk::token::Client::new(&env, &pool_id);
    /// shares_token.transfer(&lp, &recipient, &5_000_000_000);
    /// ```
    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        require_not_paused(&env);
        Self::require_initialized(&env);
        from.require_auth();
        if amount <= 0 {
            panic_with_error!(&env, PoolError::InvalidAmount);
        }

        Self::move_shares(&env, &from, &to, amount as u128);
        events::shares_transferred(&env, &from, &to, amount);
        Self::extend_instance_ttl(&env);
    }

    /// Transfers LP shares from one address to another.
    ///
    /// # Non-standard
    /// This is a **legacy, non-standard** entry point kept for existing
    /// integrators that predate the SEP-41 share-token surface. It performs
    /// exactly the same checks and movement as the standard
    /// [`Self::transfer`] (same `from.require_auth()`, same `move_shares`
    /// path, same events) but takes `amount: i128` purely for historical
    /// call-signature compatibility. New integrations — especially generic
    /// `soroban_sdk::token::Client` consumers — must use [`Self::transfer`].
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `from` - The address transferring shares (must authorize).
    /// * `to` - The address receiving shares.
    /// * `amount` - The number of shares to transfer.
    ///
    /// # Auth
    /// Requires authorization from `from` (via `from.require_auth()`).
    ///
    /// # Panics
    /// * `InvalidAmount` if `amount` is zero.
    /// * `NoShares` if `from` has no shares.
    /// Transfers shares from one address to another.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `from` - The source address.
    /// * `to` - The destination address.
    /// * `amount` - The amount to transfer (can be negative for reverse accounting in specific contexts).
    ///
    /// # Auth
    /// Requires authorization from `from`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `InvalidAmount` if `amount` is zero or negative.
    /// * `NoShares` if `from` has no shares.
    /// * `InsufficientBalance` if `from` does not own enough shares.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    ///
    /// # Example
    /// ```ignore
    /// client.transfer_shares(&from, &to, 100);
    /// ```
    ///
    /// Note: This function accepts i128 to allow for negative amounts in internal accounting,
    /// but negative amounts are rejected as invalid for standard transfers.
    pub fn transfer_shares(env: Env, from: Address, to: Address, amount: i128) {
        require_not_paused(&env);
        Self::require_initialized(&env);
        from.require_auth();
        if amount <= 0 {
            panic_with_error!(&env, PoolError::InvalidAmount);
        }

        Self::move_shares(&env, &from, &to, amount as u128);
        events::shares_transferred(&env, &from, &to, amount);
        Self::extend_instance_ttl(&env);
    }

    /// Grants `spender` permission to move up to `amount` of `from`'s shares
    /// until ledger sequence `expiration_ledger`.
    ///
    /// Approving again overwrites the previous grant rather than adding to it
    /// (SEP-41 semantics), and `amount = 0` clears it, which is the standard
    /// way to revoke a spend authorization.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `from` - The share owner granting the allowance (must authorize).
    /// * `spender` - The address permitted to move the shares.
    /// * `amount` - The maximum number of shares `spender` may move.
    /// * `expiration_ledger` - Last ledger sequence at which the grant is live.
    ///
    /// # Auth
    /// Requires authorization from `from` (via `from.require_auth()`).
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `InvalidAmount` if `amount` is negative.
    /// * `InvalidExpiration` if `amount` is non-zero and `expiration_ledger` is
    ///   at or before the current ledger sequence (such a grant could never be
    ///   spent, so approving with it is treated as a caller error).
    ///
    /// # Returns
    /// * `()` - No value is returned. Emits `allowance_approved`.
    ///
    /// # Example
    /// ```ignore
    /// // Let a staking contract move up to 5 shares through ledger 1_000.
    /// client.approve(&lp, &staking, &5, &1000);
    /// ```
    pub fn approve(
        env: Env,
        from: Address,
        spender: Address,
        amount: i128,
        expiration_ledger: u32,
    ) {
        require_not_paused(&env);
        Self::require_initialized(&env);
        from.require_auth();
        if amount < 0 {
            panic_with_error!(&env, PoolError::InvalidAmount);
        }
        if amount > 0 && expiration_ledger <= env.ledger().sequence() {
            panic_with_error!(&env, PoolError::InvalidExpiration);
        }

        let key = DataKey::Allowance(from.clone(), spender.clone());
        if amount == 0 {
            // Revoke: drop the entry entirely so its ledger rent is reclaimed.
            env.storage().persistent().remove(&key);
        } else {
            env.storage().persistent().set(
                &key,
                &ShareAllowance {
                    amount,
                    expiration_ledger,
                },
            );
            env.storage()
                .persistent()
                .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        }

        events::allowance_approved(&env, &from, &spender, amount, expiration_ledger);
        Self::extend_instance_ttl(&env);
    }

    /// Returns the number of `from`'s shares `spender` may still move.
    ///
    /// Reads `0` both when no grant exists and when the grant's
    /// `expiration_ledger` has passed, so callers never have to distinguish an
    /// unset allowance from a dead one.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `from` - The share owner.
    /// * `spender` - The address the grant was made to.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Returns
    /// * `i128` - The remaining allowance, or `0`.
    ///
    /// # Example
    /// ```ignore
    /// let remaining = client.allowance(&lp, &staking);
    /// ```
    pub fn allowance(env: Env, from: Address, spender: Address) -> i128 {
        let key = DataKey::Allowance(from.clone(), spender.clone());
        match Self::live_allowance(&env, &from, &spender) {
            Some(record) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
                record.amount
            }
            None => 0,
        }
    }

    /// Moves `amount` of `from`'s shares to `to` using the allowance `from`
    /// granted to `spender`, then decrements that allowance by `amount`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `spender` - The address holding the grant (must authorize).
    /// * `from` - The share owner whose balance is debited.
    /// * `to` - The address receiving the shares.
    /// * `amount` - The number of shares to move.
    ///
    /// # Auth
    /// Requires authorization from `spender` (via `spender.require_auth()`) —
    /// `from` already authorized by calling `approve`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `InvalidAmount` if `amount` is zero or negative.
    /// * `InsufficientAllowance` if the remaining (non-expired) allowance is
    ///   less than `amount`.
    /// * `NoShares` if `from` has no shares.
    /// * `InsufficientBalance` if `from` does not own enough shares.
    ///
    /// # Returns
    /// * `()` - No value is returned.
    ///
    /// # Example
    /// ```ignore
    /// client.approve(&lp, &staking, &5, &1000);
    /// client.transfer_from(&staking, &lp, &treasury, &5);
    /// // allowance(lp, staking) is now 0
    /// ```
    pub fn transfer_from(env: Env, spender: Address, from: Address, to: Address, amount: i128) {
        require_not_paused(&env);
        Self::require_initialized(&env);
        spender.require_auth();
        if amount <= 0 {
            panic_with_error!(&env, PoolError::InvalidAmount);
        }

        let record = Self::live_allowance(&env, &from, &spender)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::InsufficientAllowance));
        if record.amount < amount {
            panic_with_error!(&env, PoolError::InsufficientAllowance);
        }

        let key = DataKey::Allowance(from.clone(), spender.clone());
        let remaining = record.amount - amount;
        if remaining > 0 {
            env.storage().persistent().set(
                &key,
                &ShareAllowance {
                    amount: remaining,
                    expiration_ledger: record.expiration_ledger,
                },
            );
            env.storage()
                .persistent()
                .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        } else {
            env.storage().persistent().remove(&key);
        }

        Self::move_shares(&env, &from, &to, amount as u128);
        events::shares_transferred(&env, &from, &to, amount);
        Self::extend_instance_ttl(&env);
    }

    /// Shared share-movement path for `transfer` and `transfer_from`: debits
    /// `from`'s `LPShares` balance and credits `to`'s.
    ///
    /// The grant bookkeeping and the two `require_auth` sites stay with the
    /// public entry points; this helper owns only balance checks and writes, so
    /// both paths enforce the same `NoShares`/`InsufficientBalance` rules.
    fn move_shares(env: &Env, from: &Address, to: &Address, amount: u128) {
        let from_shares_key = DataKey::LPShares(from.clone());
        let from_shares: u128 = env
            .storage()
            .persistent()
            .get(&from_shares_key)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::NoShares));

        if from_shares < amount {
            panic_with_error!(env, PoolError::InsufficientBalance);
        }

        // No-op if transferring to self
        if from == to {
            return;
        }

        // Decrement from sender
        let remaining_shares = from_shares - amount;
        if remaining_shares > 0 {
            env.storage()
                .persistent()
                .set(&from_shares_key, &remaining_shares);
            env.storage()
                .persistent()
                .extend_ttl(&from_shares_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        } else {
            env.storage().persistent().remove(&from_shares_key);
        }

        // Increment to recipient
        let to_shares_key = DataKey::LPShares(to.clone());
        let to_shares: u128 = env.storage().persistent().get(&to_shares_key).unwrap_or(0);
        env.storage()
            .persistent()
            .set(&to_shares_key, &(to_shares + amount));
        env.storage()
            .persistent()
            .extend_ttl(&to_shares_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Reads an allowance grant, returning `None` when it was never set or has
    /// expired. The expiry check lives here (rather than in the callers) so
    /// every read path agrees on what a dead grant looks like.
    fn live_allowance(env: &Env, from: &Address, spender: &Address) -> Option<ShareAllowance> {
        let record: ShareAllowance = env
            .storage()
            .persistent()
            .get(&DataKey::Allowance(from.clone(), spender.clone()))?;
        if record.expiration_ledger < env.ledger().sequence() {
            return None;
        }
        Some(record)
    }

    /// Funds a listed invoice by moving USDC through escrow and invoice contracts.
    ///
    /// The funded amount travels `pool → escrow.lock → escrow.release_to_issuer`
    /// in this call, so the issuer is paid at funding time (issue #819,
    /// restoring #56) and escrow retains only a release marker for the
    /// repayment/default paths.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to fund.
    ///
    /// # Auth
    /// **Permissionless.** Any caller can trigger funding for an invoice, provided
    /// the invoice passes all on-chain eligibility checks:
    /// 1. Invoice status must be `Listed` (status 1)
    /// 2. Invoice funding asset must match the pool's asset (USDC)
    /// 3. Pool must have sufficient available liquidity
    /// 4. Funding would not cause pool utilization to exceed the `max_utilization_bps` cap
    /// 5. Invoice `discount_bps` must meet the admin-configured minimum
    ///    discount floor (`set_min_discount`, default `0` = disabled, #829)
    ///
    /// See README §"Known Centralization Risks & Roadmap" for the longer-term
    /// governance design that will let LPs signal approval on funding decisions.
    ///
    /// # Registry re-verification
    /// The issuer and buyer's registry verification is re-checked here, in
    /// addition to the checks already performed by `invoice.create()` and
    /// `invoice.list_for_financing()`. This is the point where pool capital
    /// is actually committed, so a revocation that happened after listing
    /// must still block new funding. Once funding succeeds, verification is
    /// **not** re-checked again at any later step (`mark_shipped`,
    /// `confirm_delivery`, `repay`, `trigger_default`) — see
    /// `InvoiceContract::list_for_financing` for the rationale.
    ///
    /// # Panics
    /// * `FundingPaused` if the admin paused new funding with
    ///   [`Self::pause_funding`] (issue #1287). Checked before any invoice
    ///   check.
    /// * `AlreadyFunded` if a `FundedInvoice` entry already exists for this
    ///   invoice id. This is the first per-invoice check, so a replay of an
    ///   already-recorded funding always surfaces `AlreadyFunded` rather than
    ///   a status error.
    /// * `InvoiceNotListed` if the invoice is not in listed status.
    /// * `IssuerNotVerified` if the invoice issuer's registry verification has
    ///   since been revoked.
    /// * `BuyerNotVerified` if the invoice buyer's registry verification has
    ///   since been revoked.
    /// * `AssetMismatch` if the invoice funding asset does not match pool USDC.
    /// * `InvalidAmount` if `discount_bps` exceeds 10,000 or the computed
    ///   funded amount is zero.
    /// * `InsufficientLiquidity` if the pool does not have enough funds.
    /// * `UtilizationCapExceeded` if funding would push utilization above the cap.
    /// * `Overflow` if `face_value * (10000 - discount_bps)` or the resulting
    ///   utilization calculation overflows `u128`.
    /// * `DiscountBelowMinimum` if the invoice's `discount_bps` is below the
    ///   admin-configured floor (`DataKey::MinDiscountBps`, set via
    ///   `set_min_discount`). The floor defaults to 0, where this check is
    ///   unreachable (issue #829).
    /// * `MaturityTooLong` if the invoice's remaining time to maturity
    ///   (`due_date - now`) exceeds the admin-configured maximum
    ///   (`DataKey::MaxTimeToMaturity`, set via `set_max_time_to_maturity`).
    ///   An invoice exactly at the maximum is accepted. The maximum defaults
    ///   to 0 (unrestricted), where the check and its extra invoice read are
    ///   skipped (issue #1184).
    /// * `InvoiceExposureLimitExceeded` if the invoice's `funded_amount`
    ///   exceeds the admin-configured percentage of `TotalDeposits`
    ///   (`DataKey::MaxInvoiceExposureBps`, set via
    ///   `set_max_invoice_exposure`). An invoice exactly at the limit is
    ///   accepted. The limit defaults to 0 (unrestricted) (issue #1180).
    ///
    /// # Returns
    /// * `bool` - `true` when the invoice is funded.
    ///
    /// # Example
    /// ```ignore
    /// client.fund_invoice(&invoice_id);
    /// ```
    pub fn fund_invoice(env: Env, invoice_id: BytesN<32>) -> bool {
        require_not_paused(&env);
        Self::require_initialized(&env);
        Self::require_funding_not_paused(&env);
        // `stop_on_capacity = false`: a single-invoice call always panics on a
        // capacity shortfall, matching the long-standing behavior.
        Self::fund_one(env, invoice_id, false)
    }

    /// Strict wrapper around [`Self::fund_one_mode`] used by
    /// [`Self::fund_invoice`] and [`Self::batch_fund_invoice`].
    ///
    /// When `stop_on_capacity` is `true` (batch mode), a shortfall in available
    /// liquidity or a utilization-cap breach returns `false` instead of
    /// panicking so the caller can stop cleanly. All eligibility failures (not
    /// listed, already funded, unverified issuer/buyer, asset mismatch) panic in
    /// both modes — those are caller errors, not capacity.
    fn fund_one(env: Env, invoice_id: BytesN<32>, stop_on_capacity: bool) -> bool {
        match Self::fund_one_mode(env.clone(), invoice_id, stop_on_capacity, false) {
            Ok(funded) => funded,
            Err(reason) => panic_with_error!(&env, Self::skip_reason_to_pool_error(reason)),
        }
    }

    /// Converts a [`FundingRejectionReason`] back to the typed [`PoolError`]
    /// used by the strict funding paths. Every reason produced by
    /// `fund_one_mode` maps to the same `PoolError` that path previously
    /// panicked with.
    fn skip_reason_to_pool_error(reason: FundingRejectionReason) -> PoolError {
        match reason {
            FundingRejectionReason::ContractPaused => PoolError::InvalidConfiguration,
            FundingRejectionReason::AlreadyFunded => PoolError::AlreadyFunded,
            FundingRejectionReason::InvoiceNotListed => PoolError::InvoiceNotListed,
            FundingRejectionReason::IssuerNotVerified => PoolError::IssuerNotVerified,
            FundingRejectionReason::BuyerNotVerified => PoolError::BuyerNotVerified,
            FundingRejectionReason::AssetMismatch => PoolError::AssetMismatch,
            FundingRejectionReason::InvalidAmount => PoolError::InvalidAmount,
            FundingRejectionReason::DiscountBelowMinimum => PoolError::DiscountBelowMinimum,
            FundingRejectionReason::MaturityTooLong => PoolError::MaturityTooLong,
            FundingRejectionReason::InsufficientLiquidity => PoolError::InsufficientLiquidity,
            FundingRejectionReason::UtilizationCapExceeded => PoolError::UtilizationCapExceeded,
            FundingRejectionReason::MaxLossExceeded => PoolError::MaxLossExceeded,
            FundingRejectionReason::Overflow => PoolError::Overflow,
            FundingRejectionReason::UnderMinimumFunding => PoolError::UnderMinimumFunding,
            FundingRejectionReason::InvoiceExposureLimitExceeded => {
                PoolError::InvoiceExposureLimitExceeded
            }
            FundingRejectionReason::InvoiceNotFound => PoolError::InvoiceNotFound,
            FundingRejectionReason::FundingPaused => PoolError::FundingPaused,
        }
    }

    /// Shared body of [`Self::fund_invoice`], [`Self::batch_fund_invoice`], and
    /// [`Self::batch_fund_invoice_tolerant`].
    ///
    /// Returns `Ok(true)` when the invoice was funded, `Ok(false)` when
    /// `stop_on_capacity` is `true` and the pool lacks capacity, or
    /// `Err(reason)` for an eligibility/capacity rejection. In `tolerant` mode
    /// every pre-check is non-panicking and runs before any pool or escrow
    /// state is written, so a skipped entry leaves no state behind; the
    /// cross-contract invoice reads also use fallible calls so a missing
    /// invoice is skipped rather than reverting the batch.
    fn fund_one_mode(
        env: Env,
        invoice_id: BytesN<32>,
        stop_on_capacity: bool,
        tolerant: bool,
    ) -> Result<bool, FundingRejectionReason> {
        let invoice_contract = Self::invoice_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));

        // The pool's own idempotency guard runs before any cross-contract read
        // (and before the invoice-status gate below) so a replay of an
        // already-recorded funding always surfaces the precise `AlreadyFunded`
        // error instead of a generic `InvoiceNotListed`. The funding entry is
        // the authoritative record that this invoice was already funded here.
        // Refs: issue #444.
        let funded_key = DataKey::FundedInvoice(invoice_id.clone());
        if env.storage().persistent().has(&funded_key) {
            return Err(FundingRejectionReason::AlreadyFunded);
        }

        // Single batched read of every invoice field the funding path needs
        // (status, face_value, discount_bps, issuer, buyer, funding_asset).
        // This replaces four separate cross-contract calls —
        // `get_funding_terms`, `get_issuer`, `get_buyer`, `get_funding_asset` —
        // each of which loaded and deserialized the whole invoice
        // independently (issue #833). The checks below run in exactly the
        // order the four calls did, so error precedence is unchanged:
        // a missing invoice still surfaces the invoice `NotFound` abort
        // first, then `InvoiceNotListed`, `IssuerNotVerified`,
        // `BuyerNotVerified`, `AssetMismatch` in that order.
        let mut args = Vec::new(&env);
        args.push_back(invoice_id.clone().into_val(&env));
        let ctx: FundingContext = if tolerant {
            match env.try_invoke_contract::<FundingContext, soroban_sdk::Error>(
                &invoice_contract,
                &Symbol::new(&env, "get_funding_context"),
                args,
            ) {
                Ok(Ok(ctx)) => ctx,
                _ => return Err(FundingRejectionReason::InvoiceNotFound),
            }
        } else {
            env.invoke_contract(
                &invoice_contract,
                &Symbol::new(&env, "get_funding_context"),
                args,
            )
        };
        if ctx.status != 1 {
            return Err(FundingRejectionReason::InvoiceNotListed);
        }

        // Keep the canonical issuer from the invoice context for both escrow
        // callbacks. Escrow records this value during the pool-authorized lock
        // and validates the release recipient against that record; it must not
        // call back through this active pool frame to resolve the invoice again.
        let canonical_issuer = ctx.issuer;
        let registry_id = Self::registry_contract(&env);
        let mut args = Vec::new(&env);
        args.push_back(canonical_issuer.clone().into_val(&env));
        let issuer_verified: bool =
            env.invoke_contract(&registry_id, &Symbol::new(&env, "is_verified"), args);
        if !issuer_verified {
            return Err(FundingRejectionReason::IssuerNotVerified);
        }

        let buyer = ctx.buyer.clone();
        let mut args = Vec::new(&env);
        args.push_back(buyer.clone().into_val(&env));
        let buyer_verified: bool =
            env.invoke_contract(&registry_id, &Symbol::new(&env, "is_verified"), args);
        if !buyer_verified {
            return Err(FundingRejectionReason::BuyerNotVerified);
        }

        let invoice_asset = ctx.funding_asset.clone();
        let usdc_id = Self::funding_asset(&env);
        if invoice_asset != usdc_id {
            return Err(FundingRejectionReason::AssetMismatch);
        }

        // `face_value` is read from the invoice contract via a cross-contract
        // call and is not bounded by this pool, so the scaling multiplication
        // must be guarded just like the utilization check below (#585).
        let face_value = ctx.face_value;
        let discount_bps = ctx.discount_bps;
        if discount_bps > 10_000 {
            return Err(FundingRejectionReason::InvalidAmount);
        }
        // Admin-set yield floor (issue #829): reject invoices that would
        // deploy LP capital below the configured minimum discount before any
        // amount is computed or committed. Like the other eligibility checks
        // this panics in both single and batch mode (`stop_on_capacity` only
        // softens capacity shortfalls). While the floor is at its default 0
        // the comparison is unreachable, so existing behavior is unchanged.
        let min_discount_bps: u32 = env
            .storage()
            .instance()
            .get(&DataKey::MinDiscountBps)
            .unwrap_or(0u32);
        if discount_bps < min_discount_bps {
            return Err(FundingRejectionReason::DiscountBelowMinimum);
        }
        // Admin-set maximum time to maturity (issue #1184). Like the yield
        // floor it is an eligibility rule, so it panics in single and batch
        // mode alike. It runs only here, when an invoice is newly funded, so
        // invoices funded before the maximum was set or lowered are never
        // re-checked. At the default of 0 (unrestricted) the extra invoice
        // read is skipped, so default funding costs exactly what it did.
        // Admin-set minimum remaining time to maturity (issue #1183). Like
        // the maximum it is an eligibility rule checked only when an invoice
        // is newly funded, so existing positions are never re-checked. Both
        // bounds share one `get_due_date` read: the call and the remaining
        // time are computed once, and at the default of 0 for both the extra
        // invoice read is skipped entirely.
        let max_time_to_maturity: u64 = env
            .storage()
            .instance()
            .get(&DataKey::MaxTimeToMaturity)
            .unwrap_or(0u64);
        let min_time_to_maturity: u64 = env
            .storage()
            .instance()
            .get(&DataKey::MinTimeToMaturity)
            .unwrap_or(0u64);
        if max_time_to_maturity > 0 || min_time_to_maturity > 0 {
            let mut args = Vec::new(&env);
            args.push_back(invoice_id.clone().into_val(&env));
            let due_date: u64 = if tolerant {
                match env.try_invoke_contract::<u64, soroban_sdk::Error>(
                    &invoice_contract,
                    &Symbol::new(&env, "get_due_date"),
                    args,
                ) {
                    Ok(Ok(due_date)) => due_date,
                    _ => return Err(FundingRejectionReason::InvoiceNotFound),
                }
            } else {
                env.invoke_contract(&invoice_contract, &Symbol::new(&env, "get_due_date"), args)
            };
            let remaining = due_date.saturating_sub(env.ledger().timestamp());
            if max_time_to_maturity > 0 && remaining > max_time_to_maturity {
                return Err(FundingRejectionReason::MaturityTooLong);
            }
            if min_time_to_maturity > 0 && remaining < min_time_to_maturity {
                panic_with_error!(&env, PoolError::MaturityTooSoon);
            }
        }
        let funded_amount = face_value
            .checked_mul(10000 - discount_bps as u128)
            .ok_or(FundingRejectionReason::Overflow)?
            / 10000;
        if funded_amount == 0 {
            return Err(FundingRejectionReason::InvalidAmount);
        }

        // Admin-set minimum funding amount (issue #1293). This is an
        // eligibility rule, so it runs before any pool state is committed or
        // any escrow interaction happens, and it panics in both single and
        // batch mode. At the default of 0 the comparison is unreachable, so
        // existing behavior is unchanged.
        if funded_amount < Self::get_min_fund_principal(env.clone()) {
            return Err(FundingRejectionReason::UnderMinimumFunding);
        }

        // Funding does not need share or yield totals. Read loss only when
        // its guard is enabled to offset the invoice validity checks.
        let storage = env.storage().instance();
        let total_deposits: u128 = storage.get(&DataKey::TotalDeposits).unwrap_or(0);
        let total_funded: u128 = storage.get(&DataKey::TotalFunded).unwrap_or(0);
        let utilization_before = Self::utilization_bps_or_panic(&env, total_funded, total_deposits);
        let cumulative_funded: u128 = storage.get(&DataKey::CumulativeFunded).unwrap_or(0);

        // Admin-set maximum realised-loss threshold (issue #1289). It is an
        // eligibility rule, so it panics in single and batch mode alike.
        // Unset means disabled, preserving the behavior of every instance
        // that predates the policy.
        if let Some(threshold_bps) = Self::max_loss_threshold(&env) {
            if Self::loss_threshold_exceeded(
                &env,
                storage.get(&DataKey::TotalLossRealised).unwrap_or(0),
                cumulative_funded,
                threshold_bps,
            ) {
                return Err(FundingRejectionReason::MaxLossExceeded);
            }
        }

        // Admin-set per-invoice exposure limit (issue #1180): cap the share of
        // `TotalDeposits` a single newly funded invoice may consume, even when
        // overall utilization is low. Like the yield floor and max maturity
        // rules, this is a per-invoice eligibility check so it panics in single
        // and batch mode alike; already-funded invoices are never re-checked.
        // Skipped when the limit is 0 (unrestricted) or when the pool has no
        // deposits (so an empty pool still surfaces `InsufficientLiquidity`).
        if funded_amount > Self::invoice_exposure_limit(&env, total_deposits) {
            return Err(FundingRejectionReason::InvoiceExposureLimitExceeded);
        }
        let available = total_deposits - total_funded;
        let reserve = Self::get_min_retained_liquidity(env.clone());
        if funded_amount > available.saturating_sub(reserve) {
            if stop_on_capacity {
                return Ok(false);
            }
            return Err(FundingRejectionReason::InsufficientLiquidity);
        }

        let max_utilization_bps: u32 = storage
            .get(&DataKey::MaxUtilizationBps)
            .unwrap_or(DEFAULT_MAX_UTILIZATION_BPS);
        let new_total_funded = total_funded + funded_amount;
        let new_cumulative_funded = cumulative_funded
            .checked_add(funded_amount)
            .ok_or(FundingRejectionReason::Overflow)?;
        let utilization_after =
            Self::utilization_bps_or_panic(&env, new_total_funded, total_deposits);
        if utilization_after > max_utilization_bps {
            if stop_on_capacity {
                return Ok(false);
            }
            return Err(FundingRejectionReason::UtilizationCapExceeded);
        }

        // --- Checks-effects-interactions: commit pool state BEFORE any
        // cross-contract calls so a reentrant callback into this contract
        // always sees the updated TotalFunded / ActiveInvoiceCount /
        // FundedInvoice, preventing double-funding via stale state.
        env.storage()
            .instance()
            .set(&DataKey::TotalFunded, &(total_funded + funded_amount));
        env.storage()
            .instance()
            .set(&DataKey::CumulativeFunded, &new_cumulative_funded);
        let active_count: u32 = storage.get(&DataKey::ActiveInvoiceCount).unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::ActiveInvoiceCount, &(active_count + 1));

        env.storage().persistent().set(&funded_key, &funded_amount);
        env.storage()
            .persistent()
            .extend_ttl(&funded_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        // Snapshot the canonical buyer alongside the funded entry (#969).
        // The funding-context read above sourced `buyer` straight from the
        // invoice contract while no contract was mid-stack; recording it here
        // gives settlement a trusted reference for the refund destination
        // without re-entering the invoice contract (Soroban forbids invoking
        // a contract that is already on the invocation stack — and during
        // `invoice.repay` the invoice is exactly there).
        let buyer_key = DataKey::FundedInvoiceBuyer(invoice_id.clone());
        env.storage().persistent().set(&buyer_key, &buyer);
        env.storage()
            .persistent()
            .extend_ttl(&buyer_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        // Persist the ledger time at which this pool advanced funds
        // (issue #1186). It shares the funding record's lifecycle: written
        // here with the funded entry, removed by repayment and default
        // settlement alongside it, and readable through
        // `get_funding_timestamp` while the funding is active.
        let funded_at_key = DataKey::FundedInvoiceAt(invoice_id.clone());
        env.storage()
            .persistent()
            .set(&funded_at_key, &env.ledger().timestamp());
        env.storage()
            .persistent()
            .extend_ttl(&funded_at_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        // --- Interactions: cross-contract calls after pool state is committed.
        let escrow_contract = Self::escrow_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));

        let args = soroban_sdk::vec![
            &env,
            invoice_id.into_val(&env),
            funded_amount.into_val(&env),
            canonical_issuer.into_val(&env)
        ];
        let _: bool = env.invoke_contract(&escrow_contract, &Symbol::new(&env, "lock"), args);

        let pool_address = env.current_contract_address();
        let args = soroban_sdk::vec![
            &env,
            invoice_id.into_val(&env),
            pool_address.into_val(&env),
            usdc_id.into_val(&env),
            funded_amount.into_val(&env)
        ];
        let _: bool =
            env.invoke_contract(&invoice_contract, &Symbol::new(&env, "mark_funded"), args);

        // Issue #819 (restores #56 / 5f6dc7c): pay the issuer at funding time.
        // The principal just locked in escrow is released to the invoice's
        // issuer so the SME receives funds when the pool funds the invoice;
        // escrow records the release (DataKey::IssuerReleased) so the
        // repayment path (`release_to_pool`) and the default path
        // (`handle_default` below) can tell this payout apart from an
        // out-of-band lock removal.
        let args = soroban_sdk::vec![
            &env,
            invoice_id.into_val(&env),
            canonical_issuer.into_val(&env)
        ];
        let _: bool = env.invoke_contract(
            &escrow_contract,
            &Symbol::new(&env, "release_to_issuer"),
            args,
        );

        if utilization_before != utilization_after {
            events::utilization_updated(&env, utilization_before, utilization_after);
        }
        events::invoice_funded(&env, &invoice_id, funded_amount);
        Self::extend_instance_ttl(&env);
        Ok(true)
    }

    /// Funds several listed invoices in one call, applying `fund_invoice`'s
    /// checks to each entry and stopping when the pool runs out of capacity.
    ///
    /// Entries are processed in the given order. Each entry that passes every
    /// eligibility check in [`Self::fund_invoice`] is funded exactly as
    /// `fund_invoice` would, including the same cross-contract verification
    /// (listed status, registry verification of issuer and buyer, funding-asset
    /// match) and the same pool-side accounting and `escrow::lock` call.
    ///
    /// # Capacity handling
    ///
    /// When the next entry cannot be funded **because the pool lacks capacity**
    /// — insufficient available liquidity, or a resulting utilization rate above
    /// `max_utilization_bps` — funding **stops** and every remaining entry is
    /// left untouched. This deliberately never partially drains the pool: an
    /// entry that would breach the cap is not funded in part, and no entry after
    /// it is funded either.
    ///
    /// Entries that fail an *eligibility* check (not listed, already funded by
    /// this pool, unverified issuer/buyer, asset mismatch, a discount below
    /// the floor, a maturity beyond the maximum, or a funded amount above the
    /// per-invoice exposure limit) instead revert the
    /// whole call with the same typed error `fund_invoice` would raise. The
    /// distinction matters: a capacity stop is a normal, expected outcome for
    /// an LP filling the pool, whereas an ineligible entry is a caller mistake
    /// that should be fixed rather than silently skipped.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_ids` - The invoices to fund, in priority order.
    ///
    /// # Auth
    /// None — funding is permissionless, exactly like [`Self::fund_invoice`].
    ///
    /// # Panics
    /// * `FundingPaused` if the admin paused new funding with
    ///   [`Self::pause_funding`] (issue #1287); nothing is funded.
    /// * `PoolError::BatchSizeExceeded` if `invoice_ids.len() > MAX_BATCH_SIZE`.
    /// * `PoolError::NotInitialized` if the pool is not initialized.
    /// * Any eligibility error [`Self::fund_invoice`] documents, for the first
    ///   entry that is ineligible.
    ///
    /// # Returns
    /// * `Vec<BytesN<32>>` - The invoice IDs actually funded, in the order they
    ///   were funded. Callers can diff this against the input to see which
    ///   entries were skipped by a capacity stop.
    ///
    /// # Example
    /// ```ignore
    /// let funded = client.batch_fund_invoice(&invoice_ids);
    /// ```
    pub fn batch_fund_invoice(env: Env, invoice_ids: Vec<BytesN<32>>) -> Vec<BytesN<32>> {
        require_not_paused(&env);
        Self::require_initialized(&env);
        Self::require_funding_not_paused(&env);
        if invoice_ids.len() > MAX_BATCH_SIZE {
            panic_with_error!(&env, PoolError::BatchSizeExceeded);
        }

        let mut funded: Vec<BytesN<32>> = Vec::new(&env);
        for invoice_id in invoice_ids.iter() {
            if !Self::fund_one(env.clone(), invoice_id.clone(), true) {
                // Capacity stop: leave this entry and every later one unfunded
                // rather than partially draining the pool.
                break;
            }
            funded.push_back(invoice_id.clone());
        }
        funded
    }

    /// Tolerant variant of [`Self::batch_fund_invoice`] that skips ineligible
    /// invoices and reports why each one was skipped.
    ///
    /// Entries are processed in input order. Every entry that passes the same
    /// eligibility checks as [`Self::fund_invoice`] is funded exactly as that
    /// call funds it. An entry that fails any pre-check — missing invoice, not
    /// listed, already funded, revoked issuer/buyer, asset mismatch, discount
    /// below the floor, maturity too long, exposure/principal/loss limits, or
    /// insufficient liquidity/utilization capacity — is skipped and reported in
    /// the second return value with its [`FundingRejectionReason`].
    ///
    /// Skipped entries produce no pool or escrow state: every check runs before
    /// the checks-effects-interactions commit in the funding path, and the
    /// tolerant path also uses fallible cross-contract reads so an unknown
    /// invoice id is reported as `InvoiceNotFound` rather than reverting.
    /// Unlike [`Self::batch_fund_invoice`], one ineligible entry never stops
    /// the batch; later eligible entries are still attempted.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_ids` - The invoices to fund, in priority order.
    ///
    /// # Auth
    /// None — funding is permissionless, exactly like [`Self::fund_invoice`].
    ///
    /// # Panics
    /// * `PoolError::BatchSizeExceeded` if `invoice_ids.len() > MAX_BATCH_SIZE`.
    /// * `PoolError::NotInitialized` if the pool is not initialized.
    /// * `ContractPaused` if the pool is paused.
    ///
    /// # Returns
    /// * `(Vec<BytesN<32>>, Vec<(BytesN<32>, FundingRejectionReason)>)` — the
    ///   funded invoice IDs and, for each skipped ID, `(invoice_id, reason)`.
    ///
    /// # Example
    /// ```ignore
    /// let (funded, skipped) = client.batch_fund_invoice_tolerant(&invoice_ids);
    /// ```
    pub fn batch_fund_invoice_tolerant(
        env: Env,
        invoice_ids: Vec<BytesN<32>>,
    ) -> (Vec<BytesN<32>>, Vec<(BytesN<32>, FundingRejectionReason)>) {
        require_not_paused(&env);
        Self::require_initialized(&env);
        Self::require_funding_not_paused(&env);
        if invoice_ids.len() > MAX_BATCH_SIZE {
            panic_with_error!(&env, PoolError::BatchSizeExceeded);
        }

        let mut funded: Vec<BytesN<32>> = Vec::new(&env);
        let mut skipped: Vec<(BytesN<32>, FundingRejectionReason)> = Vec::new(&env);
        for invoice_id in invoice_ids.iter() {
            match Self::fund_one_mode(env.clone(), invoice_id.clone(), false, true) {
                Ok(true) => funded.push_back(invoice_id.clone()),
                // `stop_on_capacity` is false in tolerant mode, so a capacity
                // shortfall arrives as `Err` and is reported per entry instead
                // of returning `Ok(false)`.
                Ok(false) => {}
                Err(reason) => skipped.push_back((invoice_id.clone(), reason)),
            }
        }
        (funded, skipped)
    }

    /// Receives invoice repayment, updates pool liquidity metrics, and emits
    /// `repayment_received`. When the repayment credits non-zero LP yield it
    /// also emits `share_price_updated` with the old and new fixed-point share
    /// prices (issue #1171) and adds the full `amount` to the lifetime repaid
    /// volume (#1174).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice being repaid.
    /// * `amount` - The amount repaid.
    ///
    /// # Auth
    /// Requires authorization from the configured `invoice_contract`
    /// (via `invoice_contract.require_auth()`); only the invoice contract may
    /// invoke this entry point.
    ///
    /// # Panics
    /// * `InvoiceNotFound` if the invoice is not funded.
    /// * `InvalidAmount` if the repayment amount is less than the funded amount.
    /// * `ActiveCountUnderflow` if the active-invoice counter would underflow
    ///   (e.g. a mismatched repayment for an invoice that was never funded
    ///   through this pool).
    ///
    /// # Returns
    /// * `bool` - `true` when repayment is processed.
    ///
    /// # Example
    /// ```ignore
    /// client.receive_repayment(&invoice_id, 1_050);
    /// ```
    pub fn receive_repayment(env: Env, invoice_id: BytesN<32>, amount: u128) -> bool {
        require_not_paused(&env);
        let invoice_contract = Self::invoice_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        invoice_contract.require_auth();

        // Shared settlement path; `refund` is 0 so the whole surplus
        // (amount - funded_amount) is credited to LPs as yield. No refund
        // destination is involved, so no buyer verification is needed (#969).
        Self::settle_repayment(&env, &invoice_id, amount, 0, None);

        true
    }

    /// Receives invoice repayment with a partial refund to the buyer, updates
    /// pool liquidity metrics, and emits `repayment_received`. When the net
    /// LP yield slice is non-zero it also emits `share_price_updated` (issue
    /// #1171). The lifetime repaid volume counts the full `amount` received
    /// from the buyer, before the refund is returned (#1174).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice being repaid.
    /// * `amount` - The amount repaid.
    /// * `refund` - The amount to refund to the buyer.
    /// * `buyer` - The buyer receiving the refund.
    ///
    /// # Auth
    /// Requires authorization from the configured `invoice_contract`
    /// (via `invoice_contract.require_auth()`); only the invoice contract may
    /// invoke this entry point.
    ///
    /// # Trust boundary: the discount/refund split is invoice-computed
    /// `invoice.repay()` / `invoice.repay_early()` independently compute
    /// `earned_by_pool` / `refund_to_buyer` from the invoice's discount,
    /// elapsed time, and term, and pass the resulting `refund` here. Pool has
    /// no visibility into `funded_at`, `due_date`, or elapsed/term at all —
    /// it only bounds `refund` to `[0, amount - funded_amount]` (the maximum
    /// possible discount) via `InvalidAmount`. Pool does **not** independently
    /// verify that `refund` is proportional to time elapsed; any `refund`
    /// invoice passes within that bound is accepted unconditionally, and the
    /// remainder is credited to LPs as yield. Correctness of the time-based
    /// split is entirely `invoice_contract`'s responsibility.
    ///
    /// The `buyer` destination is not trusted on its own (#969): the refund
    /// amount may be invoice-computed, but the destination travels as plain
    /// calldata alongside it, so a miswired or compromised caller contract
    /// could redirect the refund. The pool verifies `buyer` against the
    /// canonical buyer snapshotted from the invoice contract at funding time
    /// (`DataKey::FundedInvoiceBuyer`) and panics with `BuyerMismatch` on any
    /// mismatch — before the treasury transfer, the totals update, and the
    /// refund transfer itself. (The snapshot exists because the invoice
    /// contract is the active caller during settlement, so reading
    /// `get_buyer` mid-flight would violate Soroban's no-re-entry rule.)
    ///
    /// # Panics
    /// * `InvoiceNotFound` if the invoice is not funded.
    /// * `InvalidAmount` if the repayment amount is less than the funded amount,
    ///   or if the refund exceeds the maximum allowed.
    /// * `BuyerMismatch` if `buyer` differs from the invoice contract's
    ///   canonical buyer snapshotted at funding time, or if no snapshot
    ///   exists for this funded entry (#969) — the destination is rejected
    ///   fail-closed when it cannot be verified.
    /// * `ActiveCountUnderflow` if the active-invoice counter would underflow
    ///   (e.g. a mismatched repayment for an invoice that was never funded
    ///   through this pool).
    ///
    /// # Returns
    /// * `bool` - `true` when repayment is processed.
    ///
    /// # Example
    /// ```ignore
    /// client.receive_repayment_with_refund(&invoice_id, 1_050, 50, &buyer);
    /// ```
    pub fn receive_repayment_with_refund(
        env: Env,
        invoice_id: BytesN<32>,
        amount: u128,
        refund: u128,
        buyer: Address,
    ) -> bool {
        require_not_paused(&env);
        let invoice_contract = Self::invoice_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        invoice_contract.require_auth();

        // Shared settlement path: `settle_repayment` owns the funded-entry
        // lookup, the `amount >= funded_amount` and refund-bound validation,
        // the refund-destination check against the invoice's canonical buyer
        // (#969), the totals update, the funded-entry removal, the event, and
        // the instance TTL bump. Only the refund's USDC transfer is specific
        // to this entry point and is layered on top here.
        Self::settle_repayment(&env, &invoice_id, amount, refund, Some(&buyer));

        // Transfer the buyer's refund out of the pool's USDC balance. Skipped
        // entirely when the refund is zero.
        let usdc_id = Self::funding_asset(&env);
        let usdc = token::Client::new(&env, &usdc_id);
        if refund > 0 {
            let amount = i128::try_from(refund)
                .unwrap_or_else(|_| panic_with_error!(&env, PoolError::Overflow));
            usdc.transfer(&env.current_contract_address(), &buyer, &amount);
            Self::bump_lifetime_volume(&env, &DataKey::LifetimeRefundVolume, refund);
        }

        true
    }

    /// Snapshots the canonical buyer for a funded invoice that was created
    /// before `DataKey::FundedInvoiceBuyer` existed (#969 upgrade path).
    ///
    /// Invoices funded by this contract version always carry the snapshot, so
    /// their refunds cannot be redirected. A pool upgraded while invoices are
    /// already outstanding has funded entries without that key, and the
    /// original funding call cannot be replayed. This entry point lets anyone
    /// (an operator, keeper, or the LP tooling) fill the missing snapshot by
    /// asking the configured invoice contract for the invoice's buyer. The
    /// buyer is read from the trusted invoice contract rather than supplied as
    /// calldata, so a caller cannot choose the destination; the function moves
    /// no funds and never overwrites an existing snapshot.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - A currently funded invoice whose buyer snapshot is
    ///   missing.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has no configured invoice contract.
    /// * `InvoiceNotFound` if the invoice has no live funded entry.
    /// * `ContractPaused` if the pool is paused.
    ///
    /// # Returns
    /// * `bool` - `true` when the snapshot was written, `false` when the
    ///   invoice already had one.
    ///
    /// # Example
    /// ```ignore
    /// client.backfill_funded_invoice_buyer(&invoice_id);
    /// ```
    pub fn backfill_funded_invoice_buyer(env: Env, invoice_id: BytesN<32>) -> bool {
        require_not_paused(&env);
        let invoice_contract = Self::invoice_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));

        let funded_key = DataKey::FundedInvoice(invoice_id.clone());
        if !env.storage().persistent().has(&funded_key) {
            panic_with_error!(&env, PoolError::InvoiceNotFound);
        }

        let buyer_key = DataKey::FundedInvoiceBuyer(invoice_id.clone());
        if env.storage().persistent().has(&buyer_key) {
            return false;
        }

        // Outside settlement the invoice contract is not on the invocation
        // stack, so reading its canonical buyer is allowed here.
        let mut args = Vec::new(&env);
        args.push_back(invoice_id.clone().into_val(&env));
        let buyer: Address =
            env.invoke_contract(&invoice_contract, &Symbol::new(&env, "get_buyer"), args);

        env.storage().persistent().set(&buyer_key, &buyer);
        env.storage()
            .persistent()
            .extend_ttl(&buyer_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Forwards a defaulted invoice to escrow default handling and updates
    /// the invoice status on the invoice contract.
    ///
    /// Since issue #819 the funding path releases the locked principal to the
    /// issuer at funding time, so escrow normally holds no principal at
    /// default time. This function performs the following cross-contract
    /// sequence:
    /// 1. Calls `escrow.handle_default()`. It returns `true` only when a lock
    ///    record was still live in escrow and its principal came back to the
    ///    pool. When it returns `false`, the pool verifies via
    ///    `escrow.was_released_to_issuer()` that the principal had already
    ///    been paid to the issuer (the standard post-#819 case) and books it
    ///    as an unrecoverable LP capital loss by reducing `TotalDeposits` by
    ///    the funded amount; without that marker the lock vanished out of
    ///    band and `EscrowDefaultNotReleased` trips (#21).
    /// 2. Calls `invoice.mark_defaulted()` to persist the `Defaulted` status
    ///    on the invoice record, update the status index, and emit the
    ///    invoice contract's `invoice_defaulted` event.
    /// 3. Updates the pool's local accounting, removes the funded invoice
    ///    entry, and emits the pool's `invoice_defaulted` event. When escrow returned
    ///    the principal (`true`), only `TotalFunded`, `TotalLossRealised`, and
    ///    `ActiveInvoiceCount` change — `TotalDeposits` is left untouched because
    ///    the recovered principal backs it (issue #439). When the principal was
    ///    already with the issuer, `TotalDeposits` additionally shrinks by the
    ///    funded amount so deposit accounting keeps matching the pool's token
    ///    balance; shares are not burned, the loss surfaces as a lower share
    ///    price.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The defaulted invoice.
    ///
    /// # Auth
    /// Requires authorization from the configured `invoice_contract`
    /// (via `invoice_contract.require_auth()`); only the invoice contract may
    /// invoke this entry point.
    ///
    /// # Panics
    /// * `InvoiceNotFound` if no funded invoice entry exists for `invoice_id`.
    /// * `EscrowDefaultNotReleased` if `escrow.handle_default()` returns
    ///   `false` and escrow carries no issuer-release marker for this invoice
    ///   (the lock was removed out of band, so neither escrow nor the issuer
    ///   can account for the principal). Pool accounting must not proceed to
    ///   record a loss as if funds had been recovered.
    /// * `Overflow` if `TotalDeposits` would underflow while booking a loss
    ///   for principal already paid to the issuer.
    /// * `ActiveCountUnderflow` if the active-invoice counter would underflow
    ///   (e.g. double-default of the same invoice).
    /// * `InvoiceDefaultNotRecorded` if `invoice.mark_defaulted()` reports that
    ///   the `Defaulted` status was not persisted. No pool accounting is
    ///   written in that case, so the pool never books a loss for an invoice
    ///   that is still active (#971).
    ///
    /// # Returns
    /// * `bool` - `true` when default handling completes.
    ///
    /// # Example
    /// ```ignore
    /// client.handle_default(&invoice_id);
    /// ```
    pub fn handle_default(env: Env, invoice_id: BytesN<32>) -> bool {
        require_not_paused(&env);
        let invoice_contract = Self::invoice_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        invoice_contract.require_auth();

        let funded_key = DataKey::FundedInvoice(invoice_id.clone());
        if !env.storage().persistent().has(&funded_key) {
            panic_with_error!(&env, PoolError::InvoiceNotFound);
        }
        let funded_amount: u128 = env
            .storage()
            .persistent()
            .get(&funded_key)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::InvoiceNotFound));

        let escrow_contract = Self::escrow_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        let pool_address = env.current_contract_address();
        let mut args = Vec::new(&env);
        args.push_back(invoice_id.clone().into_val(&env));
        args.push_back(pool_address.into_val(&env));
        let escrow_released: bool =
            env.invoke_contract(&escrow_contract, &Symbol::new(&env, "handle_default"), args);

        // Issue #819: the funding path released the principal to the issuer,
        // so a `false` here is the normal case for every invoice funded by
        // this code — but only if escrow still carries the issuer-release
        // marker. Without the marker the lock vanished out of band and the
        // #21 guard must keep rejecting the default.
        let principal_paid_to_issuer = !escrow_released;
        if principal_paid_to_issuer {
            let mut args = Vec::new(&env);
            args.push_back(invoice_id.clone().into_val(&env));
            let was_paid: bool = env.invoke_contract(
                &escrow_contract,
                &Symbol::new(&env, "was_released_to_issuer"),
                args,
            );
            if !was_paid {
                panic_with_error!(&env, PoolError::EscrowDefaultNotReleased);
            }
        }

        // When escrow still held and returned the principal (pre-#819 locks
        // or out-of-band `lock` calls), LP capital is not lost here: only
        // `TotalFunded` — capital currently out on funded invoices — is
        // decremented and `TotalDeposits` is left unchanged so LP share value
        // is preserved (issue #439). When the principal had already been paid
        // to the issuer at funding time (the standard flow now), it cannot be
        // recovered on default: `TotalDeposits` shrinks by the funded amount
        // so deposit accounting keeps matching the pool's token balance and
        // LPs absorb the loss as a lower share price instead of the pool
        // going insolvent. Previously this also subtracted `funded_amount`
        // from `TotalDeposits` on the recovered path, which double-counted
        // the loss. Refs: issue #439, issue #819.
        let totals = Self::totals(&env);
        let total_funded = totals.funded;
        let total_loss_realised = totals.loss_realised;
        let utilization_before =
            Self::utilization_bps_or_panic(&env, total_funded, totals.deposits);

        // Validate every pool-side arithmetic bound before anything is written
        // and before the invoice is mutated: the funded principal must fit
        // back under `TotalFunded`, the active counter must be positive, and —
        // when the principal is unrecoverable — `TotalDeposits` must be able
        // to absorb the loss. Running these checks first keeps their error
        // precedence: a mismatched default still surfaces
        // ActiveCountUnderflow (#17) rather than an invoice lookup error from
        // mark_defaulted.
        let new_total_funded = total_funded
            .checked_sub(funded_amount)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::Overflow));
        let new_total_deposits = if principal_paid_to_issuer {
            Some(
                totals
                    .deposits
                    .checked_sub(funded_amount)
                    .unwrap_or_else(|| panic_with_error!(&env, PoolError::Overflow)),
            )
        } else {
            None
        };
        let active_count = totals.active_invoices;
        let new_active_count = active_count
            .checked_sub(1)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::ActiveCountUnderflow));

        // Persist the Defaulted status on the invoice contract (step 2 of the
        // documented cross-contract sequence) BEFORE any pool accounting is
        // written (#971). Bookkeeping that reports a realised loss must never
        // exist while the invoice itself is still active, so the pool asks the
        // invoice to commit first and only writes its own totals once that
        // succeeded. A `false` return means the status was not persisted and
        // the default is rejected fail-closed with
        // `InvoiceDefaultNotRecorded`. mark_defaulted is idempotent: when
        // invoice.trigger_default already transitioned the status to Defaulted
        // before invoking this pool entry point, the call returns `true`
        // without changing anything.
        let mut args = Vec::new(&env);
        args.push_back(invoice_id.clone().into_val(&env));
        let marked_defaulted: bool = env.invoke_contract(
            &invoice_contract,
            &Symbol::new(&env, "mark_defaulted"),
            args,
        );
        if !marked_defaulted {
            panic_with_error!(&env, PoolError::InvoiceDefaultNotRecorded);
        }

        env.storage()
            .instance()
            .set(&DataKey::TotalFunded, &new_total_funded);
        env.storage().instance().set(
            &DataKey::TotalLossRealised,
            &(total_loss_realised + funded_amount),
        );
        if let Some(new_total_deposits) = new_total_deposits {
            env.storage()
                .instance()
                .set(&DataKey::TotalDeposits, &new_total_deposits);
        }
        env.storage()
            .instance()
            .set(&DataKey::ActiveInvoiceCount, &new_active_count);

        env.storage().persistent().remove(&funded_key);
        env.storage()
            .persistent()
            .remove(&DataKey::FundedInvoiceAt(invoice_id.clone()));

        let utilization_after = Self::utilization_bps_or_panic(
            &env,
            new_total_funded,
            new_total_deposits.unwrap_or(totals.deposits),
        );
        if utilization_before != utilization_after {
            events::utilization_updated(&env, utilization_before, utilization_after);
        }
        events::invoice_defaulted(&env, &invoice_id, funded_amount);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Returns the LP share balance for a given address (SEP-41 interface).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `id` - The address to query the balance for.
    ///
    /// # Returns
    /// * `i128` - The share balance cast to `i128`.
    pub fn balance(env: Env, id: Address) -> i128 {
        let shares: u128 = env
            .storage()
            .persistent()
            .get(&DataKey::LPShares(id))
            .unwrap_or(0);
        shares as i128
    }

    /// Returns the total supply of LP shares (SEP-41 interface).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// * `i128` - The total supply of shares cast to `i128`.
    pub fn total_supply(env: Env) -> i128 {
        let total: u128 = env
            .storage()
            .instance()
            .get(&DataKey::TotalShares)
            .unwrap_or(0);
        total as i128
    }

    /// Returns current pool statistics and utilization metrics.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool contract has not been initialized.
    /// * `Overflow` if scaling `total_funded` into basis points would overflow,
    ///   or if the invariant `TotalFunded <= TotalDeposits` is violated
    ///   (corrupt storage or logic bug).
    ///
    /// # Returns
    /// * `PoolStats` - The current pool statistics.
    ///
    /// # Example
    /// ```ignore
    /// let stats = client.get_stats();
    /// ```
    pub fn get_stats(env: Env) -> PoolStats {
        if Self::admin(&env).is_none() {
            panic_with_error!(&env, PoolError::NotInitialized);
        }
        let totals = Self::totals(&env);
        let total_deposits = totals.deposits;
        let total_funded = totals.funded;
        // Invariant: total_funded must never exceed total_deposits.
        // If it does (corrupt storage or logic bug), fail with a typed error
        // rather than underflowing on `available = total_deposits - total_funded`
        // in a public read path.
        if total_funded > total_deposits {
            panic_with_error!(&env, PoolError::Overflow);
        }
        let available = total_deposits - total_funded;
        let utilization = Self::utilization_bps_or_panic(&env, total_funded, total_deposits);

        PoolStats {
            total_deposits,
            total_funded,
            available_liquidity: available,
            utilization_rate_bps: utilization,
            total_yield_distributed: totals.yield_distributed,
            total_loss_realised: totals.loss_realised,
            active_invoice_count: totals.active_invoices,
            total_shares: totals.shares,
            max_utilization_bps: totals.max_utilization_bps,
        }
    }

    /// Returns the canonical SHA-256 hash of this pool's aggregate state.
    ///
    /// The digest is computed from the XDR encoding of [`PoolStateSnapshot`],
    /// covering `get_stats`, `get_pool_config`, the maximum time-to-maturity
    /// policy, SEP-41 share metadata, cumulative funded principal, and all
    /// lifetime deposit/withdrawal/repayment counters. The encoding is
    /// deterministic for an unchanged snapshot; changes to accounting
    /// operations (deposit, withdrawal, funding, repayment, or default) or
    /// configuration produce a new digest. Per-LP positions and individual
    /// funded-invoice records are intentionally excluded.
    ///
    /// This is a read-only, permissionless view. It reads legacy and optional
    /// storage using the same fallbacks as existing views and does not add or
    /// reinterpret any storage keys.
    ///
    /// # Panics
    /// * `NotInitialized` if required pool configuration is missing.
    /// * `Overflow` if the underlying aggregate statistics cannot be formed.
    ///
    /// # Returns
    /// * `BytesN<32>` - SHA-256 of the canonical XDR snapshot.
    pub fn get_pool_state_hash(env: Env) -> BytesN<32> {
        let snapshot = PoolStateSnapshot {
            stats: Self::get_stats(env.clone()),
            config: Self::get_pool_config(env.clone()),
            max_time_to_maturity: Self::get_max_time_to_maturity(env.clone()),
            share_name: Self::name(env.clone()),
            share_symbol: Self::symbol(env.clone()),
            share_decimals: Self::decimals(env.clone()),
            cumulative_funded: Self::totals(&env).cumulative_funded,
            lifetime_deposited_volume: Self::read_lifetime_volume(
                &env,
                &DataKey::LifetimeDepositedVolume,
            ),
            lifetime_withdrawn_volume: Self::read_lifetime_volume(
                &env,
                &DataKey::LifetimeWithdrawnVolume,
            ),
            lifetime_repaid_volume: Self::read_lifetime_volume(
                &env,
                &DataKey::LifetimeRepaidVolume,
            ),
        };
        env.crypto().sha256(&snapshot.to_xdr(&env)).into()
    }

    /// Returns cumulative realized principal loss as a percentage of all principal
    /// successfully funded by this pool, expressed in basis points.
    ///
    /// The denominator is lifetime funding and does not decrease when invoices
    /// are repaid or default. A pool with no recorded funding returns zero.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Overflow if cumulative loss exceeds lifetime funded principal, scaling
    /// the cumulative loss by 10,000 overflows, or the result exceeds u32.
    ///
    /// # Returns
    /// u32 - cumulative realized loss in basis points (10,000 = 100%).
    ///
    /// # Example
    /// Call client.get_realized_loss_ratio_bps() for the current ratio.
    pub fn get_realized_loss_ratio_bps(env: Env) -> u32 {
        let totals = Self::totals(&env);
        if totals.cumulative_funded == 0 {
            return 0;
        }
        if totals.loss_realised > totals.cumulative_funded {
            panic_with_error!(&env, PoolError::Overflow);
        }
        let scaled_loss = totals
            .loss_realised
            .checked_mul(10_000)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::Overflow));
        u32::try_from(scaled_loss / totals.cumulative_funded)
            .unwrap_or_else(|_| panic_with_error!(&env, PoolError::Overflow))
    }

    /// Initializes the lifetime funded-principal counter on a pool upgraded from
    /// a version that did not record it.
    ///
    /// The admin must provide the historical sum of successful funding amounts
    /// from the pool's invoice_funded events. This is a one-time migration:
    /// newly constructed pools already have the counter and cannot be changed.
    ///
    /// # Auth
    /// Requires authorization from the stored admin.
    ///
    /// # Panics
    /// NotInitialized if this pool is not initialized. InvalidConfiguration if
    /// the counter is already present or the supplied total is less than the
    /// pool's cumulative realized loss.
    pub fn backfill_cumulative_funded(env: Env, total_funded: u128) {
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        let key = DataKey::CumulativeFunded;
        if env.storage().instance().has(&key) {
            panic_with_error!(&env, PoolError::InvalidConfiguration);
        }
        let total_loss: u128 = env
            .storage()
            .instance()
            .get(&DataKey::TotalLossRealised)
            .unwrap_or(0);
        if total_funded < total_loss {
            panic_with_error!(&env, PoolError::InvalidConfiguration);
        }
        env.storage().instance().set(&key, &total_funded);
        Self::extend_instance_ttl(&env);
    }

    /// Returns the current LP share price as an 18-decimal fixed-point number.
    ///
    /// The price is `TotalDeposits / TotalShares` scaled by
    /// [`SHARE_PRICE_SCALE`] (1e18), the same encoding carried by the
    /// `share_price_updated` event's `old_price` / `new_price` payload (issue
    /// #1171). `1_000_000_000_000_000_000` means one stroop of pool value per
    /// share; a price of `1_050_000_000_000_000_000` means 1.05. An empty
    /// pool with no shares reports `0`, since no price can be formed yet.
    ///
    /// # Rounding
    /// Deterministic: `TotalDeposits * SHARE_PRICE_SCALE / TotalShares` in
    /// integer arithmetic, truncated toward zero. The price is never rounded
    /// up, so it never overstates what a share is worth, and every client
    /// that reads this view gets the same number instead of reimplementing
    /// the division with its own rounding (issue #1166). For example, a pool
    /// holding `30_200_000_000` against `30_000_000_000` shares reports
    /// `1_006_666_666_666_666_666`, not `…667`.
    ///
    /// | Pool state | Price |
    /// | --- | --- |
    /// | Empty (no shares) | `0` |
    /// | After the first deposit | exactly `SHARE_PRICE_SCALE` (1.0) |
    /// | After yield is repaid | above `SHARE_PRICE_SCALE` |
    /// | After a default absorbs a loss | below `SHARE_PRICE_SCALE` |
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `Overflow` if `TotalDeposits * SHARE_PRICE_SCALE` would overflow
    ///   `u128`.
    ///
    /// # Returns
    /// * `u128` - The fixed-point share price, or `0` when no shares exist.
    ///
    /// # Example
    /// ```ignore
    /// let price = client.get_share_price();
    /// ```
    pub fn get_share_price(env: Env) -> u128 {
        Self::share_price(&env)
    }

    /// Returns lifetime gross LP deposit volume, in funding-asset base units.
    ///
    /// This is the sum of every successful [`Self::deposit`] amount over the
    /// pool's lifetime. Unlike `PoolStats::total_deposits`, it is never
    /// reduced by withdrawals, defaults or invoice funding, so it reports
    /// historical inflows rather than current net pool value (issue #1172).
    /// Instances predating this counter read `0` until their first deposit.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Returns
    /// * `u128` - Cumulative deposited amount.
    ///
    /// # Example
    /// ```ignore
    /// let volume = client.get_lifetime_deposited_volume();
    /// ```
    pub fn get_lifetime_deposited_volume(env: Env) -> u128 {
        Self::read_lifetime_volume(&env, &DataKey::LifetimeDepositedVolume)
    }

    /// Returns lifetime gross LP withdrawal volume, in funding-asset base
    /// units.
    ///
    /// This is the sum of the USDC amounts returned by every successful
    /// [`Self::withdraw`] call. Failed calls revert without incrementing it,
    /// and internal funding transfers (`fund_invoice` moving capital into
    /// escrow) are not withdrawals and do not touch it (issue #1173).
    /// Instances predating this counter read `0` until their first withdrawal.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Returns
    /// * `u128` - Cumulative withdrawn amount.
    ///
    /// # Example
    /// ```ignore
    /// let volume = client.get_lifetime_withdrawn_volume();
    /// ```
    pub fn get_lifetime_withdrawn_volume(env: Env) -> u128 {
        Self::read_lifetime_volume(&env, &DataKey::LifetimeWithdrawnVolume)
    }

    /// Returns lifetime gross buyer repayment volume, in funding-asset base
    /// units.
    ///
    /// This is the sum of the full `amount` passed to every successful
    /// [`Self::receive_repayment`] or
    /// [`Self::receive_repayment_with_refund`] call, including early
    /// repayments. A buyer refund is a separate outbound transfer and is not
    /// netted out. Because a successful settlement removes the `FundedInvoice`
    /// entry, replaying a repayment reverts with `InvoiceNotFound` and cannot
    /// count twice (issue #1174). Instances predating this counter read `0`
    /// until their first repayment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Returns
    /// * `u128` - Cumulative repaid amount.
    ///
    /// # Example
    /// ```ignore
    /// let volume = client.get_lifetime_repaid_volume();
    /// ```
    pub fn get_lifetime_repaid_volume(env: Env) -> u128 {
        Self::read_lifetime_volume(&env, &DataKey::LifetimeRepaidVolume)
    }

    /// Total principal advanced, including repaid and defaulted invoices.
    /// Reads the existing loss-ratio denominator, including legacy backfills.
    pub fn get_lifetime_funded_volume(env: Env) -> u128 {
        env.storage()
            .instance()
            .get(&DataKey::CumulativeFunded)
            .unwrap_or(0)
    }

    /// Successful buyer refunds since deployment or upgrade, in token base units.
    pub fn get_lifetime_refund_volume(env: Env) -> u128 {
        Self::read_lifetime_volume(&env, &DataKey::LifetimeRefundVolume)
    }

    /// Minimum available balance after new funding. Zero disables the floor.
    pub fn get_min_retained_liquidity(env: Env) -> u128 {
        env.storage()
            .instance()
            .get(&DataKey::MinRetainedLiquidity)
            .unwrap_or(0)
    }

    /// Admin only. Applies to new single and batch funding, never to settlements.
    pub fn set_min_retained_liquidity(env: Env, amount: u128) {
        Self::get_admin(env.clone()).require_auth();
        env.storage()
            .instance()
            .set(&DataKey::MinRetainedLiquidity, &amount);
        Self::extend_instance_ttl(&env);
    }

    /// Maximum current position value plus incoming deposit per LP, or zero for unlimited.
    pub fn get_lp_deposit_cap(env: Env) -> u128 {
        env.storage()
            .instance()
            .get(&DataKey::LpDepositCap)
            .unwrap_or(0)
    }

    /// Admin only. A lower cap restricts new deposits without seizing existing shares.
    pub fn set_lp_deposit_cap(env: Env, amount: u128) {
        Self::get_admin(env.clone()).require_auth();
        env.storage()
            .instance()
            .set(&DataKey::LpDepositCap, &amount);
        Self::extend_instance_ttl(&env);
    }

    /// Returns the LP's position, including shares, value, yield, and deposits.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `lp` - The liquidity provider address.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `Overflow` if `lp_shares * total_deposits` would overflow `u128`
    ///   while computing the position's USDC value.
    ///
    /// All storage reads default to `0` when the LP has no recorded position,
    /// so an LP without a position simply reports zeros.
    ///
    /// # Overflow behaviour
    /// The share price is computed as `lp_shares * total_deposits /
    /// total_shares` in `u128` arithmetic, and the multiplication is
    /// **checked**: when the product would exceed `u128::MAX` the view fails
    /// with the typed `PoolError::Overflow` (`#13`) instead of returning a
    /// wrapped-around position value. A corrupted pool state therefore fails
    /// loudly rather than reporting a plausible-looking but wrong USDC value
    /// to an integrator reading the position. This mirrors the write paths
    /// (`withdraw` / `preview_withdraw`), which raise the same typed error
    /// for the same product.
    ///
    /// # TTL maintenance
    /// `get_lp_position` is a read that keeps a live position alive: every
    /// surviving LP-scoped persistent entry it reads (`LPShares`,
    /// `LPYieldEarned`, `LPDepositCount`, and `LPInitialDeposit`) has its TTL
    /// extended using the same threshold/target as the deposit/withdraw write
    /// paths. This matters for deposit-and-hold LPs who never call
    /// `deposit`/`withdraw` again — without the read-triggered bump their
    /// entries would lapse and become archival-eligible even though the
    /// position is still economically live (#588). Entries that do not exist
    /// are skipped, so reads for an LP with no position perform no writes.
    ///
    /// # Returns
    /// * `LPPosition` - The LP position details.
    ///
    /// # Example
    /// ```ignore
    /// let position = client.get_lp_position(&lp);
    /// ```
    pub fn get_lp_position(env: Env, lp: Address) -> LPPosition {
        let lp_shares: u128 = env
            .storage()
            .persistent()
            .get(&DataKey::LPShares(lp.clone()))
            .unwrap_or(0);
        let totals = Self::totals(&env);
        let total_shares = totals.shares;
        let total_deposits = totals.deposits;

        let usdc_value = if total_shares > 0 && lp_shares > 0 {
            let scaled = lp_shares
                .checked_mul(total_deposits)
                .unwrap_or_else(|| panic_with_error!(&env, PoolError::Overflow));
            scaled / total_shares
        } else {
            0
        };

        let yield_earned: u128 = env
            .storage()
            .persistent()
            .get(&DataKey::LPYieldEarned(lp.clone()))
            .unwrap_or(0);
        let deposit_count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::LPDepositCount(lp.clone()))
            .unwrap_or(0);

        // Read-triggered TTL bump (#588): deposit/withdraw are the only write
        // paths that extend the LP-scoped persistent entries, so a
        // deposit-and-hold LP's entries would otherwise lapse and become
        // archival-eligible even though their position is still live. Refresh
        // every surviving LP entry here, same raw policy as the write path.
        // LPInitialDeposit has no field on `LPPosition`, but it is part of the
        // same deposit-time write bundle, so it is refreshed too.
        //
        // The `has()` guard keeps reads for an LP with no recorded position
        // (or a fully withdrawn one) from calling `extend_ttl` on keys that do
        // not exist, which would host-panic. Entries whose TTL is already at or
        // beyond the extend target are no-ops on chain, so this is cheap.
        for key in [
            DataKey::LPShares(lp.clone()),
            DataKey::LPYieldEarned(lp.clone()),
            DataKey::LPDepositCount(lp.clone()),
            DataKey::LPInitialDeposit(lp.clone()),
        ] {
            if env.storage().persistent().has(&key) {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
            }
        }

        LPPosition {
            shares: lp_shares,
            usdc_value,
            yield_earned,
            deposit_count,
        }
    }

    /// Returns the pool utilization rate as basis points.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `Overflow` if scaling `total_funded` into basis points would overflow.
    ///
    /// # Returns
    /// * `u32` - The utilization rate in basis points, or `0` when
    ///   `total_deposits` is zero.
    ///
    /// # Example
    /// ```ignore
    /// let utilization = client.get_utilization_rate();
    /// ```
    pub fn get_utilization_rate(env: Env) -> u32 {
        let totals = Self::totals(&env);
        Self::utilization_bps_or_panic(&env, totals.funded, totals.deposits)
    }

    /// Returns the largest additional principal this pool can fund now.
    ///
    /// The result is limited by available liquidity after the retained reserve
    /// and the utilization and per-invoice exposure caps. If the remaining
    /// capacity is below the minimum principal, no invoice can be funded.
    /// Utilization uses the same integer-truncated basis-point
    /// calculation as `fund_invoice`; therefore the returned amount is the
    /// largest amount whose post-funding utilization does not exceed the cap.
    /// An empty pool returns `0`.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has not been initialized.
    /// * `Overflow` if pool totals violate `TotalFunded <= TotalDeposits` or
    ///   the current utilization cannot be represented safely.
    ///
    /// # Example
    /// ```ignore
    /// let amount = client.get_max_fundable_amount();
    /// ```
    pub fn get_max_fundable_amount(env: Env) -> u128 {
        Self::require_initialized(&env);
        if is_paused(&env) || Self::funding_paused(&env) {
            return 0;
        }
        let totals = Self::totals(&env);
        Self::max_fundable_amount(
            &env,
            &totals,
            Self::get_min_fund_principal(env.clone()),
            Self::invoice_exposure_limit(&env, totals.deposits),
        )
    }

    /// Reports whether an invoice can be funded and why it would be rejected.
    ///
    /// This view reads the invoice funding context and registry verification
    /// state, and reports liquidity, utilization, minimum principal and exposure limits.
    /// It does not write pool storage or extend storage TTLs. Missing invoices
    /// retain the invoice contract's `NotFound` error.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool has not been initialized.
    /// * The invoice contract's `NotFound` error if `invoice_id` is unknown.
    /// * `Overflow` if pool accounting or a funding-amount calculation cannot
    ///   be represented safely.
    ///
    /// # Example
    /// ```ignore
    /// let eligibility = client.get_funding_eligibility(&invoice_id);
    /// ```
    pub fn get_funding_eligibility(env: Env, invoice_id: BytesN<32>) -> FundingEligibility {
        Self::require_initialized(&env);
        let totals = Self::totals(&env);
        let minimum = Self::get_min_fund_principal(env.clone());
        let exposure_limit = Self::invoice_exposure_limit(&env, totals.deposits);
        let max_fundable_amount = Self::max_fundable_amount(&env, &totals, minimum, exposure_limit);
        let utilization_rate_bps =
            Self::utilization_bps_or_panic(&env, totals.funded, totals.deposits);
        let available_liquidity = (totals.deposits - totals.funded)
            .saturating_sub(Self::get_min_retained_liquidity(env.clone()));
        let paused = is_paused(&env);
        let funding_paused = Self::funding_paused(&env);
        let max_fundable_amount = if paused || funding_paused {
            0
        } else {
            max_fundable_amount
        };

        let invoice_contract = Self::invoice_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        let mut args = Vec::new(&env);
        args.push_back(invoice_id.clone().into_val(&env));
        let ctx: FundingContext = env.invoke_contract(
            &invoice_contract,
            &Symbol::new(&env, "get_funding_context"),
            args,
        );

        let mut rejection_reasons = Vec::new(&env);
        if paused {
            rejection_reasons.push_back(FundingRejectionReason::ContractPaused);
        }
        if funding_paused {
            rejection_reasons.push_back(FundingRejectionReason::FundingPaused);
        }
        if env
            .storage()
            .persistent()
            .has(&DataKey::FundedInvoice(invoice_id.clone()))
        {
            rejection_reasons.push_back(FundingRejectionReason::AlreadyFunded);
        }
        if ctx.status != 1 {
            rejection_reasons.push_back(FundingRejectionReason::InvoiceNotListed);
        }

        let registry_id = Self::registry_contract(&env);
        let mut args = Vec::new(&env);
        args.push_back(ctx.issuer.clone().into_val(&env));
        let issuer_verified: bool =
            env.invoke_contract(&registry_id, &Symbol::new(&env, "is_verified"), args);
        if !issuer_verified {
            rejection_reasons.push_back(FundingRejectionReason::IssuerNotVerified);
        }
        let mut args = Vec::new(&env);
        args.push_back(ctx.buyer.clone().into_val(&env));
        let buyer_verified: bool =
            env.invoke_contract(&registry_id, &Symbol::new(&env, "is_verified"), args);
        if !buyer_verified {
            rejection_reasons.push_back(FundingRejectionReason::BuyerNotVerified);
        }

        let funding_asset_matches = ctx.funding_asset == Self::funding_asset(&env);
        if !funding_asset_matches {
            rejection_reasons.push_back(FundingRejectionReason::AssetMismatch);
        }

        if ctx.discount_bps > 10_000 {
            rejection_reasons.push_back(FundingRejectionReason::InvalidAmount);
        }
        let min_discount_bps: u32 = env
            .storage()
            .instance()
            .get(&DataKey::MinDiscountBps)
            .unwrap_or(0u32);
        if ctx.discount_bps <= 10_000 && ctx.discount_bps < min_discount_bps {
            rejection_reasons.push_back(FundingRejectionReason::DiscountBelowMinimum);
        }

        let max_time_to_maturity: u64 = env
            .storage()
            .instance()
            .get(&DataKey::MaxTimeToMaturity)
            .unwrap_or(0u64);
        if max_time_to_maturity > 0 {
            let mut args = Vec::new(&env);
            args.push_back(invoice_id.into_val(&env));
            let due_date: u64 =
                env.invoke_contract(&invoice_contract, &Symbol::new(&env, "get_due_date"), args);
            let remaining = due_date.saturating_sub(env.ledger().timestamp());
            if remaining > max_time_to_maturity {
                rejection_reasons.push_back(FundingRejectionReason::MaturityTooLong);
            }
        }

        if let Some(threshold_bps) = Self::max_loss_threshold(&env) {
            if Self::loss_threshold_exceeded(
                &env,
                totals.loss_realised,
                totals.cumulative_funded,
                threshold_bps,
            ) {
                rejection_reasons.push_back(FundingRejectionReason::MaxLossExceeded);
            }
        }

        let funded_amount = if ctx.discount_bps > 10_000 {
            0
        } else {
            match ctx
                .face_value
                .checked_mul(10_000 - ctx.discount_bps as u128)
            {
                Some(scaled) => {
                    let amount = scaled / 10_000;
                    if amount == 0 {
                        rejection_reasons.push_back(FundingRejectionReason::InvalidAmount);
                    }
                    amount
                }
                None => {
                    rejection_reasons.push_back(FundingRejectionReason::Overflow);
                    0
                }
            }
        };

        if funded_amount > 0 && funded_amount < minimum {
            rejection_reasons.push_back(FundingRejectionReason::UnderMinimumFunding);
        }
        if funded_amount > exposure_limit {
            rejection_reasons.push_back(FundingRejectionReason::InvoiceExposureLimitExceeded);
        }
        if funded_amount > available_liquidity {
            rejection_reasons.push_back(FundingRejectionReason::InsufficientLiquidity);
        }
        let max_utilization_fundable = Self::max_fundable_at_utilization(
            totals.deposits,
            totals.funded,
            totals.max_utilization_bps,
        );
        if funded_amount > max_utilization_fundable {
            rejection_reasons.push_back(FundingRejectionReason::UtilizationCapExceeded);
        }

        FundingEligibility {
            invoice_status: ctx.status,
            funding_asset_matches,
            funded_amount,
            available_liquidity,
            max_fundable_amount,
            utilization_rate_bps,
            max_utilization_bps: totals.max_utilization_bps,
            is_eligible: rejection_reasons.is_empty(),
            rejection_reasons,
        }
    }

    /// Suggests a `discount_bps` for an issuer to consider when calling
    /// `invoice::list_for_financing`, interpolated linearly from the pool's
    /// current utilization.
    ///
    /// The curve runs from [`SUGGESTED_DISCOUNT_FLOOR_BPS`] at 0% utilization
    /// (an idle pool prices in almost no risk discount) up to
    /// [`SUGGESTED_DISCOUNT_CEILING_BPS`] at 100% utilization (a fully
    /// deployed pool should only fund invoices that pay close to the invoice
    /// contract's hard 5000 bps discount cap). At utilization `u` the
    /// suggestion is `floor + (ceiling - floor) * u / 10_000`.
    ///
    /// This is advisory only: it is a pure read of the pool's current
    /// `TotalFunded / TotalDeposits` ratio and does not change how
    /// `fund_invoice` prices an invoice — the issuer still chooses
    /// `discount_bps` at listing time and the pool keeps funding whatever it
    /// was told. It exists so frontends and issuers can query an on-chain
    /// utilization signal instead of hardcoding rates (issue #719).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// * `PoolError::Overflow` if `TotalFunded * 10_000` overflows `u128`
    ///   while the utilization rate is computed (unreachable for realistic
    ///   supply values).
    ///
    /// # Returns
    /// * `u32` - The suggested discount in basis points, within
    ///   `[SUGGESTED_DISCOUNT_FLOOR_BPS, SUGGESTED_DISCOUNT_CEILING_BPS]`.
    ///   An empty (or uninitialized) pool reports 0% utilization and therefore
    ///   returns the floor.
    ///
    /// # Example
    /// ```ignore
    /// let suggested_bps = client.get_suggested_discount_bps();
    /// ```
    pub fn get_suggested_discount_bps(env: Env) -> u32 {
        let utilization_bps = Self::get_utilization_rate(env.clone());
        SUGGESTED_DISCOUNT_FLOOR_BPS
            + (SUGGESTED_DISCOUNT_CEILING_BPS - SUGGESTED_DISCOUNT_FLOOR_BPS) * utilization_bps
                / 10_000
    }

    /// Returns the pool's active funded amount for an invoice, if any.
    ///
    /// A pure read of the `DataKey::FundedInvoice(invoice_id)` persistent
    /// entry that `fund_invoice` writes and the repayment and default paths
    /// remove, so the result mirrors the invoice's funding lifecycle exactly:
    /// * `None` before the invoice has ever been funded through this pool.
    /// * `Some(amount)` while the pool holds an active funding for the
    ///   invoice, where `amount` is the USDC amount committed at funding
    ///   (`face_value * (10000 - discount_bps) / 10000`).
    /// * `None` again after repayment (`receive_repayment` /
    ///   `receive_repayment_with_refund`) or default (`handle_default`)
    ///   removes the entry.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query the active funding for.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Never panics; this is a read-only storage lookup. No state is
    /// written and no TTL is extended, so it can be called freely by
    /// indexers and off-chain callers.
    ///
    /// # Returns
    /// * `Option<u128>` - `Some(amount)` while the invoice is actively
    ///   funded by this pool, `None` before funding and after
    ///   repayment/default.
    ///
    /// # Example
    /// ```ignore
    /// let funded = client.get_funded_amount(&invoice_id);
    /// ```
    pub fn get_funded_amount(env: Env, invoice_id: BytesN<32>) -> Option<u128> {
        let key = DataKey::FundedInvoice(invoice_id.clone());
        let buyer_key = DataKey::FundedInvoiceBuyer(invoice_id);
        if env.storage().persistent().has(&buyer_key) {
            env.storage()
                .persistent()
                .extend_ttl(&buyer_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        }
        match env.storage().persistent().get::<_, u128>(&key) {
            Some(amount) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
                Some(amount)
            }
            None => None,
        }
    }

    /// Returns the ledger timestamp at which this pool advanced funds to an
    /// invoice (issue #1186), if that funding is still active.
    ///
    /// A pure read of the `DataKey::FundedInvoiceAt(invoice_id)` persistent
    /// entry, which is written with `DataKey::FundedInvoice` and removed by
    /// the same settlement paths (repayment and default). The lifecycle
    /// therefore matches [`Self::get_funded_amount`] exactly:
    /// * `None` before the invoice has been funded through this pool.
    /// * `Some(timestamp)` while the pool holds an active funding, where
    ///   `timestamp` is `env.ledger().timestamp()` at funding time.
    /// * `None` again after repayment or default clears the funding record.
    ///
    /// The timestamp is kept in its own key rather than added to the value of
    /// `FundedInvoice`, so existing storage written as a bare `u128` keeps
    /// decoding unchanged. Fundings recorded before this key existed read as
    /// `None`, which callers must treat as "unknown" rather than "not
    /// funded" — [`Self::get_funded_amount`] stays the presence check.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `invoice_id` - The invoice to query.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Panics
    /// Never panics; this is a read-only storage lookup. No state is written.
    ///
    /// # Returns
    /// * `Option<u64>` - The funding ledger time while the invoice is actively
    ///   funded, or `None` when no timestamp was recorded.
    ///
    /// # Example
    /// ```ignore
    /// let funded_at = client.get_funding_timestamp(&invoice_id);
    /// ```
    pub fn get_funding_timestamp(env: Env, invoice_id: BytesN<32>) -> Option<u64> {
        let key = DataKey::FundedInvoiceAt(invoice_id);
        match env.storage().persistent().get::<_, u64>(&key) {
            Some(timestamp) => {
                env.storage()
                    .persistent()
                    .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
                Some(timestamp)
            }
            None => None,
        }
    }

    /// Updates the pool's maximum utilization cap.
    ///
    /// The cap bounds the utilization (in basis points) that `fund_invoice`
    /// may drive the pool to: funding is rejected with
    /// `UtilizationCapExceeded` when the post-funding utilization would
    /// exceed it. The current cap is reported in
    /// `PoolStats::max_utilization_bps`.
    ///
    /// Emits a `max_utilization_updated` event carrying the old and new cap
    /// values so off-chain indexers can observe risk-parameter changes
    /// without polling `get_stats()`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `admin` - The admin address for this contract.
    /// * `new_cap_bps` - The new utilization cap, in basis points
    ///   (`10_000` = 100%).
    ///
    /// # Auth
    /// Requires authorization from `admin` (via `admin.require_auth()`).
    ///
    /// # Panics
    /// * `InvalidAmount` if `new_cap_bps` exceeds `10_000`.
    ///
    /// # Returns
    /// * `bool` - `true` when the cap is updated.
    ///
    /// # Example
    /// ```ignore
    /// client.set_max_utilization(&admin, &9000);
    /// ```
    pub fn set_max_utilization(env: Env, admin: Address, new_cap_bps: u32) -> bool {
        require_not_paused(&env);
        admin.require_auth();
        if new_cap_bps > MAX_UTILIZATION_BPS {
            panic_with_error!(&env, PoolError::InvalidAmount);
        }
        let old_cap_bps = Self::totals(&env).max_utilization_bps;
        env.storage()
            .instance()
            .set(&DataKey::MaxUtilizationBps, &new_cap_bps);
        events::max_utilization_updated(&env, old_cap_bps, new_cap_bps);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Sets the protocol fee in basis points and the treasury address.
    ///
    /// Requires authorization from the contract admin. Updates both
    /// `DataKey::ProtocolFeeBps` and `DataKey::TreasuryAddress` in contract storage.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `fee_bps` - The new protocol fee in basis points (max `2000` = 20%).
    /// * `treasury` - The address receiving protocol cuts.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `FeeTooHigh` if `fee_bps` exceeds `MAX_PROTOCOL_FEE_BPS` (2000 bps).
    /// * `InvalidConfiguration` if `treasury` is the pool, invoice, escrow,
    ///   registry, or funding-asset address.
    ///
    /// # Returns
    /// * `bool` - `true` when the fee is updated.
    pub fn set_protocol_fee(env: Env, fee_bps: u32, treasury: Address) -> bool {
        require_not_paused(&env);
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        if fee_bps > MAX_PROTOCOL_FEE_BPS {
            panic_with_error!(&env, PoolError::FeeTooHigh);
        }
        let invoice_contract = Self::invoice_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        let escrow_contract = Self::escrow_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        Self::assert_valid_treasury(
            &env,
            &treasury,
            &invoice_contract,
            &escrow_contract,
            &Self::funding_asset(&env),
            &Self::registry_contract(&env),
        );
        let old_fee_bps = env
            .storage()
            .instance()
            .get(&DataKey::ProtocolFeeBps)
            .unwrap_or(0u32);
        // Explicitly update both DataKey::ProtocolFeeBps and DataKey::TreasuryAddress
        env.storage()
            .instance()
            .set(&DataKey::ProtocolFeeBps, &fee_bps);
        // Explicitly store updated treasury address
        env.storage()
            .instance()
            .set(&DataKey::TreasuryAddress, &treasury);
        events::protocol_fee_updated(&env, old_fee_bps, fee_bps, &treasury);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Returns the current protocol fee in basis points.
    pub fn get_protocol_fee_bps(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::ProtocolFeeBps)
            .unwrap_or(0u32)
    }

    /// Returns the configured treasury address.
    pub fn get_treasury(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::TreasuryAddress)
            .unwrap_or_else(|| {
                Self::admin(&env)
                    .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized))
            })
    }

    /// Sets the maximum remaining time to maturity, in seconds, that an
    /// invoice may have when `fund_invoice` or `batch_fund_invoice` funds it
    /// (issue #1184).
    ///
    /// Authorization mirrors `set_min_discount`: the *stored* admin must sign.
    /// `0` (the default, and the state of every instance predating this
    /// feature) means unrestricted. The rule applies only when an invoice is
    /// newly funded: invoices the pool already funded are never re-checked,
    /// so lowering the maximum cannot block their repayment or default
    /// handling. An invoice whose remaining time equals the maximum is
    /// accepted.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `max_seconds` - The new maximum `due_date - now`, in seconds. `0`
    ///   removes the limit.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    ///
    /// # Returns
    /// * `bool` - `true` when the maximum is updated. Emits
    ///   `max_maturity_updated` with `(old_max_seconds, new_max_seconds)`.
    ///
    /// # Example
    /// ```ignore
    /// // Only fund invoices due within 90 days.
    /// client.set_max_time_to_maturity(&(90 * 24 * 60 * 60));
    /// ```
    pub fn set_max_time_to_maturity(env: Env, max_seconds: u64) -> bool {
        require_not_paused(&env);
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        let old_max_seconds = env
            .storage()
            .instance()
            .get(&DataKey::MaxTimeToMaturity)
            .unwrap_or(0u64);
        env.storage()
            .instance()
            .set(&DataKey::MaxTimeToMaturity, &max_seconds);
        events::max_maturity_updated(&env, old_max_seconds, max_seconds);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Returns the maximum remaining time to maturity, in seconds, accepted
    /// for newly funded invoices. Defaults to `0` (unrestricted) when never
    /// set, so instances predating issue #1184 keep their behavior.
    pub fn get_max_time_to_maturity(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::MaxTimeToMaturity)
            .unwrap_or(0u64)
    }

    /// Sets the minimum remaining time to maturity, in seconds, that an
    /// invoice must have when `fund_invoice` or `batch_fund_invoice` funds it
    /// (issue #1183).
    ///
    /// A pool can use this to reject invoices that mature too soon for
    /// operational settlement. Authorization mirrors `set_max_time_to_maturity`:
    /// the *stored* admin must sign. `0` (the default, and the state of every
    /// instance predating this feature) means unrestricted. The rule applies
    /// only when an invoice is newly funded, so invoices the pool already
    /// funded are never re-checked and their repayment or default handling is
    /// unaffected. An invoice whose remaining time equals the minimum is
    /// accepted; a `due_date` already in the past has `0` remaining seconds and
    /// is therefore rejected whenever the minimum is above zero.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `min_seconds` - The new minimum `due_date - now`, in seconds. `0`
    ///   removes the minimum.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    ///
    /// # Returns
    /// * `bool` - `true` when the minimum is updated. Emits
    ///   `min_maturity_updated` with `(old_min_seconds, new_min_seconds)`.
    ///
    /// # Example
    /// ```ignore
    /// // Only fund invoices that mature at least 24 hours from now.
    /// client.set_min_time_to_maturity(&(24 * 60 * 60));
    /// ```
    pub fn set_min_time_to_maturity(env: Env, min_seconds: u64) -> bool {
        require_not_paused(&env);
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        let old_min_seconds = env
            .storage()
            .instance()
            .get(&DataKey::MinTimeToMaturity)
            .unwrap_or(0u64);
        env.storage()
            .instance()
            .set(&DataKey::MinTimeToMaturity, &min_seconds);
        events::min_maturity_updated(&env, old_min_seconds, min_seconds);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Returns the minimum remaining time to maturity, in seconds, accepted
    /// for newly funded invoices. Defaults to `0` (unrestricted) when never
    /// set, so instances predating issue #1183 keep their behavior.
    pub fn get_min_time_to_maturity(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::MinTimeToMaturity)
            .unwrap_or(0u64)
    }

    /// Sets the maximum percentage of `TotalDeposits`, in basis points, that a
    /// single newly funded invoice may consume (issue #1180).
    ///
    /// Authorization mirrors `set_min_discount` and `set_max_time_to_maturity`:
    /// the *stored* admin must sign. `0` (the default, and the state of every
    /// instance predating this feature) means unrestricted. The rule applies
    /// only when an invoice is newly funded: invoices the pool already funded
    /// are never re-checked, so lowering the limit cannot block their
    /// repayment or default handling. An invoice whose funded amount equals
    /// `total_deposits * max_bps / 10_000` is accepted.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `max_bps` - The new per-invoice exposure limit in basis points
    ///   (`10_000` = 100%). `0` removes the limit.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `InvalidConfiguration` if `max_bps` exceeds `MAX_INVOICE_EXPOSURE_BPS`
    ///   (`10_000`).
    ///
    /// # Returns
    /// * `bool` - `true` when the limit is updated. Emits
    ///   `max_invoice_exposure_updated` with `(old_max_bps, new_max_bps)`.
    ///
    /// # Example
    /// ```ignore
    /// // Cap any single invoice at 25% of pool deposits.
    /// client.set_max_invoice_exposure(&2500);
    /// ```
    pub fn set_max_invoice_exposure(env: Env, max_bps: u32) -> bool {
        require_not_paused(&env);
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        if max_bps > MAX_INVOICE_EXPOSURE_BPS {
            panic_with_error!(&env, PoolError::InvalidConfiguration);
        }
        let old_max_bps = env
            .storage()
            .instance()
            .get(&DataKey::MaxInvoiceExposureBps)
            .unwrap_or(0u32);
        env.storage()
            .instance()
            .set(&DataKey::MaxInvoiceExposureBps, &max_bps);
        events::max_invoice_exposure_updated(&env, old_max_bps, max_bps);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Returns the maximum percentage of `TotalDeposits`, in basis points,
    /// accepted for a single newly funded invoice. Defaults to `0`
    /// (unrestricted) when never set, so instances predating issue #1180 keep
    /// their behavior.
    pub fn get_max_invoice_exposure_bps(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::MaxInvoiceExposureBps)
            .unwrap_or(0u32)
    }

    /// Sets or clears the optional maximum realised-loss threshold enforced by
    /// `fund_invoice` (issue #1289).
    ///
    /// The threshold compares cumulative realised loss with cumulative funded
    /// volume: once `TotalLossRealised / CumulativeFunded` exceeds it, new
    /// funding is rejected with `MaxLossExceeded` until an admin reviews the
    /// pool and raises or clears the limit. Repayments, defaults, withdrawals
    /// and every other settlement path stay available.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `threshold_bps` - The new threshold in basis points (`10_000` =
    ///   100%), or `None` to disable the check. Pass `Some(0)` to stop new
    ///   funding after any realised loss.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `InvalidConfiguration` if the threshold exceeds 10,000 bps.
    ///
    /// # Returns
    /// * `bool` - `true` when the threshold is updated.
    ///
    /// # Example
    /// ```ignore
    /// client.set_max_loss_threshold(&Some(500));
    /// ```
    pub fn set_max_loss_threshold(env: Env, threshold_bps: Option<u32>) -> bool {
        require_not_paused(&env);
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        if let Some(bps) = threshold_bps {
            if bps > MAX_UTILIZATION_BPS {
                panic_with_error!(&env, PoolError::InvalidConfiguration);
            }
        }
        let old_threshold_bps = Self::max_loss_threshold(&env);
        env.storage()
            .instance()
            .set(&DataKey::MaxLossThresholdBps, &threshold_bps);
        events::max_loss_threshold_updated(&env, old_threshold_bps, threshold_bps);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Returns the optional maximum realised-loss threshold in basis points.
    /// `None` (the default, including for instances predating issue #1289)
    /// means new funding is not gated by losses.
    pub fn get_max_loss_threshold(env: Env) -> Option<u32> {
        Self::max_loss_threshold(&env)
    }

    /// Returns the recorded-versus-actual funding-asset balance reconciliation
    /// for this pool (issue #1288).
    ///
    /// `recorded_available_liquidity` is `TotalDeposits - TotalFunded`, the
    /// amount the pool's books say should be held on contract.
    /// `actual_token_balance` is the live balance reported by the funding
    /// asset's SEP-41 `balance`. `signed_difference` is actual minus recorded:
    /// positive for unsolicited transfers (reconcilable via
    /// `reconcile_donation`), negative if accounting or an external transfer
    /// left the pool short.
    ///
    /// # Auth
    /// No authorization is required. Pure read: nothing is written and no TTL
    /// is extended.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `Overflow` if the recorded totals underflow or a balance does not fit
    ///   in the return types.
    ///
    /// # Returns
    /// * `AssetBalanceReconciliation` - The reconciliation snapshot.
    ///
    /// # Example
    /// ```ignore
    /// let view = client.get_asset_balance_reconciliation();
    /// ```
    pub fn get_asset_balance_reconciliation(env: Env) -> AssetBalanceReconciliation {
        Self::require_initialized(&env);
        let totals = Self::totals(&env);
        let recorded_available_liquidity = totals
            .deposits
            .checked_sub(totals.funded)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::Overflow));
        let actual_token_balance = Self::actual_funding_asset_balance(&env);
        let recorded_i128 = i128::try_from(recorded_available_liquidity)
            .unwrap_or_else(|_| panic_with_error!(&env, PoolError::Overflow));
        let actual_i128 = i128::try_from(actual_token_balance)
            .unwrap_or_else(|_| panic_with_error!(&env, PoolError::Overflow));
        let signed_difference = actual_i128
            .checked_sub(recorded_i128)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::Overflow));

        AssetBalanceReconciliation {
            recorded_available_liquidity,
            actual_token_balance,
            signed_difference,
        }
    }

    /// Reconciles unsolicited funding-asset tokens as an explicit donation to
    /// the pool's existing LPs (issue #1291).
    ///
    /// A third party can transfer tokens straight to the pool contract, which
    /// increases the live token balance without increasing `TotalDeposits`.
    /// This permissionless entry point measures the surplus as
    /// `token.balance(pool) - (TotalDeposits - TotalFunded)` and credits it to
    /// `TotalDeposits`, bringing recorded accounting back in line with the
    /// balance. No LP shares are minted: the donation accrues to current LPs
    /// through a higher share price, proportionally to their holdings.
    ///
    /// # Auth
    /// No authorization is required. The amount reconciled is never supplied
    /// by the caller; it is measured from the token balance, so a caller can
    /// only donate what has already been transferred to the pool.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `NoDonationToReconcile` if the actual balance does not exceed recorded
    ///   available liquidity (no surplus to recognise). Nothing is written.
    /// * `Overflow` if recorded totals or the resulting deposit total cannot
    ///   be represented.
    ///
    /// # Returns
    /// * `u128` - The donated amount recognised, in funding-asset base units.
    ///
    /// # Example
    /// ```ignore
    /// let donated = client.reconcile_donation();
    /// ```
    pub fn reconcile_donation(env: Env) -> u128 {
        require_not_paused(&env);
        Self::require_initialized(&env);
        let totals = Self::totals(&env);
        let recorded_available_liquidity = totals
            .deposits
            .checked_sub(totals.funded)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::Overflow));
        let actual_token_balance = Self::actual_funding_asset_balance(&env);
        let donated = actual_token_balance
            .checked_sub(recorded_available_liquidity)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NoDonationToReconcile));
        if donated == 0 {
            panic_with_error!(&env, PoolError::NoDonationToReconcile);
        }
        let new_total_deposits = totals
            .deposits
            .checked_add(donated)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::Overflow));
        env.storage()
            .instance()
            .set(&DataKey::TotalDeposits, &new_total_deposits);
        events::donation_reconciled(&env, donated, new_total_deposits);
        Self::extend_instance_ttl(&env);
        donated
    }

    /// Sets the minimum invoice discount (yield floor) enforced by
    /// `fund_invoice`, in basis points (issue #829).
    ///
    /// Authorization mirrors `set_protocol_fee`: the *stored* admin must sign;
    /// the `bps` argument is the new floor, not an actor, so a caller can
    /// never self-authorize past the check. A floor of `0` (the default, and
    /// the state of every instance predating this feature) disables the check
    /// entirely, leaving funding behavior unchanged until an admin opts in.
    /// The value a sensible floor takes is an admin/policy decision outside
    /// the scope of the mechanism added here.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `bps` - The new floor in basis points. `0` disables the floor; the
    ///   maximum is `MAX_MIN_DISCOUNT_BPS` (5000 bps = 50%), matching the hard
    ///   cap `invoice::list_for_financing` places on any invoice's discount.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    /// * `InvalidConfiguration` if `bps` exceeds `MAX_MIN_DISCOUNT_BPS`.
    ///
    /// # Returns
    /// * `bool` - `true` when the floor is updated.
    ///
    /// # Example
    /// ```ignore
    /// client.set_min_discount(&300);
    /// ```
    pub fn set_min_discount(env: Env, bps: u32) -> bool {
        require_not_paused(&env);
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        if bps > MAX_MIN_DISCOUNT_BPS {
            panic_with_error!(&env, PoolError::InvalidConfiguration);
        }
        let old_bps = env
            .storage()
            .instance()
            .get(&DataKey::MinDiscountBps)
            .unwrap_or(0u32);
        env.storage().instance().set(&DataKey::MinDiscountBps, &bps);
        events::min_discount_updated(&env, old_bps, bps);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Returns the current minimum discount floor in basis points.
    /// Defaults to `0` (no floor) when never set, so instances predating
    /// issue #829 keep their behavior (mirrors `get_protocol_fee_bps`).
    pub fn get_min_discount_bps(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::MinDiscountBps)
            .unwrap_or(0u32)
    }

    /// Sets the minimum discounted principal that `fund_invoice` and
    /// `batch_fund_invoice` will advance, in funding-asset base units
    /// (issue #1293).
    ///
    /// The floor is checked after the invoice's discounted principal is
    /// computed and before any pool state is committed or escrow is called,
    /// so an under-floor invoice costs no storage or event budget. A floor of
    /// `0` (the default, and the state of every instance predating this
    /// feature) accepts any non-zero principal, preserving existing behavior.
    /// The rule applies only when an invoice is newly funded; invoices already
    /// funded are never re-checked.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `min_amount` - The new minimum funded principal. `0` disables the
    ///   floor.
    ///
    /// # Auth
    /// Requires authorization from the stored `admin`.
    ///
    /// # Panics
    /// * `NotInitialized` if the pool is not initialized.
    ///
    /// # Returns
    /// * `bool` - `true` when the floor is updated. Emits
    ///   `min_fund_principal_updated` with `(old_min, new_min)`.
    ///
    /// # Example
    /// ```ignore
    /// client.set_min_fund_principal(&1_000_000); // 0.1 USDC
    /// ```
    pub fn set_min_fund_principal(env: Env, min_amount: u128) -> bool {
        require_not_paused(&env);
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        admin.require_auth();
        let old_min = env
            .storage()
            .instance()
            .get(&DataKey::MinFundPrincipal)
            .unwrap_or(0u128);
        env.storage()
            .instance()
            .set(&DataKey::MinFundPrincipal, &min_amount);
        events::min_fund_principal_updated(&env, old_min, min_amount);
        Self::extend_instance_ttl(&env);
        true
    }

    /// Returns the minimum discounted principal accepted by new funding calls.
    /// Defaults to `0` (no floor) when never set, so instances predating issue
    /// #1293 keep their behavior.
    pub fn get_min_fund_principal(env: Env) -> u128 {
        env.storage()
            .instance()
            .get(&DataKey::MinFundPrincipal)
            .unwrap_or(0u128)
    }

    /// Returns the pool's contract references and funding policy in one
    /// read-only snapshot (issue #1188).
    ///
    /// Covers what a client otherwise reads through `get_admin`,
    /// `get_funding_asset`, `get_invoice_contract`, `get_escrow_contract`,
    /// `get_treasury_address`, `get_protocol_fee_bps`, `get_min_discount_bps`
    /// and `get_stats().max_utilization_bps`, plus the registry reference, the
    /// minimum initial deposit and the batch size cap, which have no getter of
    /// their own.
    ///
    /// Policy values an older instance may not have stored are reported with
    /// the same fallback the write paths apply, so the snapshot is the
    /// configuration actually in force:
    /// * `max_utilization_bps` falls back to `DEFAULT_MAX_UTILIZATION_BPS`.
    /// * `min_initial_deposit` falls back to `DEFAULT_MIN_INITIAL_DEPOSIT`.
    /// * `protocol_fee_bps` and `min_discount_bps` fall back to `0`.
    /// * `treasury` is `None` when no treasury is stored; repayment then keeps
    ///   the protocol cut in the pool instead of transferring it out.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Auth
    /// No authorization is required.
    ///
    /// # Storage
    /// Pure read: nothing is written and no TTL is extended. Every value comes
    /// from the existing instance-storage `DataKey` variants, so the storage
    /// layout and its decoding are unchanged.
    ///
    /// # Panics
    /// * `PoolError::NotInitialized` if a contract reference (admin, funding
    ///   asset, invoice, escrow or registry contract) is missing.
    ///
    /// # Returns
    /// * `PoolConfig` - The configuration snapshot.
    ///
    /// # Example
    /// ```ignore
    /// let config = client.get_pool_config();
    /// ```
    pub fn get_pool_config(env: Env) -> PoolConfig {
        let admin =
            Self::admin(&env).unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        let invoice_contract = Self::invoice_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        let escrow_contract = Self::escrow_contract(&env)
            .unwrap_or_else(|| panic_with_error!(&env, PoolError::NotInitialized));
        let max_utilization_bps = env
            .storage()
            .instance()
            .get(&DataKey::MaxUtilizationBps)
            .unwrap_or(DEFAULT_MAX_UTILIZATION_BPS);

        PoolConfig {
            admin,
            funding_asset: Self::funding_asset(&env),
            invoice_contract,
            escrow_contract,
            registry_contract: Self::registry_contract(&env),
            treasury: Self::treasury_address(&env),
            max_utilization_bps,
            protocol_fee_bps: Self::get_protocol_fee_bps(env.clone()),
            min_discount_bps: Self::get_min_discount_bps(env.clone()),
            min_initial_deposit: Self::min_initial_deposit(&env),
            max_batch_size: MAX_BATCH_SIZE,
            max_loss_threshold_bps: Self::max_loss_threshold(&env),
        }
    }

    /// Fixed-point share price used by both `get_share_price` and the
    /// `share_price_updated` event. `0` shares means no price exists yet.
    fn share_price(env: &Env) -> u128 {
        let totals = Self::totals(env);
        if totals.shares == 0 {
            return 0;
        }
        totals
            .deposits
            .checked_mul(SHARE_PRICE_SCALE)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow))
            / totals.shares
    }

    /// Reads a lifetime volume counter, defaulting to `0` until the first
    /// successful operation writes it (issue #1172/#1173/#1174). The counters
    /// live in persistent storage so they do not enlarge the instance entry
    /// read by every unrelated pool call.
    fn read_lifetime_volume(env: &Env, key: &DataKey) -> u128 {
        env.storage().persistent().get(key).unwrap_or(0)
    }

    /// Increments a lifetime volume counter and refreshes its TTL.
    fn bump_lifetime_volume(env: &Env, key: &DataKey, amount: u128) -> u128 {
        let updated = Self::read_lifetime_volume(env, key)
            .checked_add(amount)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));
        env.storage().persistent().set(key, &updated);
        env.storage()
            .persistent()
            .extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
        updated
    }

    fn utilization_bps_or_panic(env: &Env, total_funded: u128, total_deposits: u128) -> u32 {
        if total_deposits == 0 {
            return 0;
        }

        let scaled_funded = total_funded
            .checked_mul(10_000)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));

        scaled_funded.checked_div(total_deposits).unwrap_or(0) as u32
    }

    // With no deposits, liquidity alone explains why funding is unavailable.
    fn invoice_exposure_limit(env: &Env, deposits: u128) -> u128 {
        let bps = Self::get_max_invoice_exposure_bps(env.clone());
        if bps == 0 || deposits == 0 {
            return u128::MAX;
        }
        deposits
            .checked_mul(u128::from(bps))
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow))
            / 10_000
    }

    fn max_fundable_amount(
        env: &Env,
        totals: &PoolTotals,
        minimum: u128,
        exposure_limit: u128,
    ) -> u128 {
        if totals.funded > totals.deposits {
            panic_with_error!(env, PoolError::Overflow);
        }
        Self::utilization_bps_or_panic(env, totals.funded, totals.deposits);
        let reserve = Self::get_min_retained_liquidity(env.clone());
        let available = (totals.deposits - totals.funded).saturating_sub(reserve);
        let capacity = available
            .min(exposure_limit)
            .min(Self::max_fundable_at_utilization(
                totals.deposits,
                totals.funded,
                totals.max_utilization_bps,
            ));
        if capacity < minimum {
            return 0;
        }
        capacity
    }

    fn max_fundable_at_utilization(
        total_deposits: u128,
        total_funded: u128,
        max_utilization_bps: u32,
    ) -> u128 {
        if total_deposits == 0 || max_utilization_bps >= MAX_UTILIZATION_BPS {
            return total_deposits
                .min(u128::MAX / 10_000)
                .saturating_sub(total_funded);
        }

        // Because funding compares the floored basis-point rate with the cap,
        // the largest valid total is ceil(deposits * (cap + 1) / 10_000) - 1.
        // Split the multiplication to avoid overflowing for large deposits.
        let multiplier = max_utilization_bps as u128 + 1;
        let whole = (total_deposits / 10_000) * multiplier;
        let remainder_product = (total_deposits % 10_000) * multiplier;
        let remainder_ceil =
            remainder_product / 10_000 + u128::from(remainder_product % 10_000 != 0);
        let max_total_funded = (whole + remainder_ceil - 1).min(u128::MAX / 10_000);
        max_total_funded.saturating_sub(total_funded)
    }

    fn require_initialized(env: &Env) {
        if !env.storage().instance().has(&DataKey::Admin) {
            panic_with_error!(env, PoolError::NotInitialized);
        }
    }

    /// Prevents protocol fees from being routed to the pool itself or to one
    /// of the contracts that participate in its settlement wiring.
    fn assert_valid_treasury(
        env: &Env,
        treasury: &Address,
        invoice_contract: &Address,
        escrow_contract: &Address,
        funding_asset: &Address,
        registry_contract: &Address,
    ) {
        if treasury == &env.current_contract_address()
            || treasury == invoice_contract
            || treasury == escrow_contract
            || treasury == funding_asset
            || treasury == registry_contract
        {
            panic_with_error!(env, PoolError::InvalidConfiguration);
        }
    }

    fn admin(env: &Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::Admin)
    }

    fn invoice_contract(env: &Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::InvoiceContract)
    }

    fn escrow_contract(env: &Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::EscrowContract)
    }

    fn funding_asset(env: &Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::FundingAsset)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::NotInitialized))
    }

    fn min_initial_deposit(env: &Env) -> u128 {
        env.storage()
            .instance()
            .get(&DataKey::MinInitialDeposit)
            .unwrap_or(DEFAULT_MIN_INITIAL_DEPOSIT)
    }

    fn shares_for_deposit(env: &Env, usdc_amount: u128) -> u128 {
        if usdc_amount == 0 {
            panic_with_error!(env, PoolError::InvalidAmount);
        }
        // Issue #1018: `deposit` forwards this `u128` to the token contract
        // as `i128`. An amount above `i128::MAX` would wrap to a negative
        // token amount, so reject it with the typed error before any
        // transfer or share accounting happens. `preview_deposit` shares
        // this helper and inherits the same boundary.
        if usdc_amount > i128::MAX as u128 {
            panic_with_error!(env, PoolError::InvalidAmount);
        }

        let totals = Self::totals(env);
        if (totals.shares == 0 || totals.deposits == 0)
            && usdc_amount < Self::min_initial_deposit(env)
        {
            panic_with_error!(env, PoolError::InvalidAmount);
        }

        let shares_to_issue = if totals.shares == 0 || totals.deposits == 0 {
            usdc_amount
        } else {
            let scaled = usdc_amount
                .checked_mul(totals.shares)
                .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));
            scaled / totals.deposits
        };

        if shares_to_issue == 0 {
            panic_with_error!(env, PoolError::MinimumDeposit);
        }

        shares_to_issue
    }

    /// Shared principal/yield split for `withdraw` and
    /// `preview_withdraw_breakdown` (issue #1185), so both paths round
    /// identically.
    fn withdraw_position_breakdown(
        env: &Env,
        lp: &Address,
        lp_shares: u128,
        shares: u128,
        usdc_amount: u128,
    ) -> (u128, u128) {
        let init_dep: u128 = env
            .storage()
            .persistent()
            .get(&DataKey::LPInitialDeposit(lp.clone()))
            .unwrap_or(0);
        let principal_scaled = shares
            .checked_mul(init_dep)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));
        let principal_portion = principal_scaled / lp_shares;
        let yield_earned = usdc_amount.saturating_sub(principal_portion);
        (principal_portion, yield_earned)
    }

    fn preview_withdraw_amount(env: &Env, shares: u128) -> u128 {
        if shares == 0 {
            panic_with_error!(env, PoolError::InvalidAmount);
        }

        let totals = Self::totals(env);
        if totals.shares == 0 {
            panic_with_error!(env, PoolError::InvalidAmount);
        }

        let available = totals.deposits - totals.funded;
        let scaled = shares
            .checked_mul(totals.deposits)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));
        let usdc_to_return = scaled / totals.shares;
        if usdc_to_return == 0 {
            panic_with_error!(env, PoolError::MinimumDeposit);
        }
        if usdc_to_return > available {
            panic_with_error!(env, PoolError::InsufficientLiquidity);
        }
        usdc_to_return
    }
    fn registry_contract(env: &Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::RegistryContract)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::NotInitialized))
    }

    fn treasury_address(env: &Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::TreasuryAddress)
    }

    fn totals(env: &Env) -> PoolTotals {
        PoolTotals {
            shares: env
                .storage()
                .instance()
                .get(&DataKey::TotalShares)
                .unwrap_or(0),
            deposits: env
                .storage()
                .instance()
                .get(&DataKey::TotalDeposits)
                .unwrap_or(0),
            funded: env
                .storage()
                .instance()
                .get(&DataKey::TotalFunded)
                .unwrap_or(0),
            cumulative_funded: env
                .storage()
                .instance()
                .get(&DataKey::CumulativeFunded)
                .unwrap_or(0),
            yield_distributed: env
                .storage()
                .instance()
                .get(&DataKey::TotalYieldDistributed)
                .unwrap_or(0),
            loss_realised: env
                .storage()
                .instance()
                .get(&DataKey::TotalLossRealised)
                .unwrap_or(0),
            active_invoices: env
                .storage()
                .instance()
                .get(&DataKey::ActiveInvoiceCount)
                .unwrap_or(0),
            max_utilization_bps: env
                .storage()
                .instance()
                .get(&DataKey::MaxUtilizationBps)
                .unwrap_or(DEFAULT_MAX_UTILIZATION_BPS),
        }
    }

    /// Reads the optional maximum realised-loss threshold (issue #1289).
    /// Unset keys, including instances that predate the policy, mean disabled.
    fn max_loss_threshold(env: &Env) -> Option<u32> {
        env.storage()
            .instance()
            .get(&DataKey::MaxLossThresholdBps)
            .unwrap_or(None)
    }

    /// Returns true when realised loss exceeds `threshold_bps` of lifetime
    /// funded volume. Cross-multiplied so the comparison is exact: a ratio
    /// exactly at the threshold does not stop funding.
    fn loss_threshold_exceeded(
        env: &Env,
        loss_realised: u128,
        cumulative_funded: u128,
        threshold_bps: u32,
    ) -> bool {
        if cumulative_funded == 0 {
            return false;
        }
        let scaled_loss = loss_realised
            .checked_mul(10_000)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));
        let scaled_threshold = (threshold_bps as u128)
            .checked_mul(cumulative_funded)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));
        scaled_loss > scaled_threshold
    }

    /// Live funding-asset balance held by this contract, converted from the
    /// token's signed SEP-41 `balance` to the pool's unsigned units.
    fn actual_funding_asset_balance(env: &Env) -> u128 {
        let usdc = token::Client::new(env, &Self::funding_asset(env));
        let balance = usdc.balance(&env.current_contract_address());
        u128::try_from(balance).unwrap_or_else(|_| panic_with_error!(env, PoolError::Overflow))
    }

    /// Shared settlement path for invoice repayments, called by both
    /// `receive_repayment` and `receive_repayment_with_refund`.
    ///
    /// Owns every bookkeeping step the two entry points have in common, so a
    /// future fix to the settlement logic only needs to be applied here:
    /// 1. Looks up the `FundedInvoice` entry, panicking with `InvoiceNotFound`
    ///    if the invoice was never funded.
    /// 2. Panics with `InvalidAmount` if `amount` does not cover the funded
    ///    amount, or if `refund` would exceed the repayment surplus
    ///    (`amount - funded_amount`). The refund bound is enforced here rather
    ///    than only in the refund entry point so the helper itself guarantees
    ///    the LP yield slice (`amount - funded_amount - refund`) is never
    ///    negative; `receive_repayment` calls this with `refund = 0`, for which
    ///    the bound is trivially satisfied.
    /// 3. Computes every totals update with checked arithmetic — the yield
    ///    credits to `TotalDeposits` / `TotalYieldDistributed` (#967), the
    ///    funded principal removal from `TotalFunded`, and the
    ///    `ActiveInvoiceCount` decrement — panicking with `Overflow` /
    ///    `ActiveCountUnderflow` before anything moves.
    /// 4. When `refund_buyer` is `Some` (the refund entry point), compares
    ///    the destination against the canonical buyer snapshotted from the
    ///    invoice contract at funding time and panics with `BuyerMismatch` on
    ///    any mismatch or missing snapshot (#969). The check runs after the
    ///    pool-side validations so typed pool errors keep precedence, but
    ///    before the treasury transfer, the totals update, and the
    ///    funded-entry removal: a mismatched destination moves no funds and
    ///    finalizes no accounting.
    /// 5. Pays the protocol cut to the treasury, applies the checked totals,
    ///    increments the lifetime repaid volume by the full `amount` (#1174),
    ///    removes the funded entry, emits `repayment_received`, and extends
    ///    the instance TTL.
    /// 6. When the LP yield slice is non-zero, emits `share_price_updated`
    ///    with the pre-settlement and post-settlement 1e18 fixed-point share
    ///    prices and this invoice ID (issue #1171). Exact-funded and
    ///    fully-refunded repayments emit no price event. The event is published
    ///    before `repayment_received` so that the canonical settlement event
    ///    remains the last pool event of the invocation for existing indexers.
    ///
    /// Refund-specific logic (the USDC transfer back to the buyer) is layered
    /// on top in `receive_repayment_with_refund`.
    fn settle_repayment(
        env: &Env,
        invoice_id: &BytesN<32>,
        amount: u128,
        refund: u128,
        refund_buyer: Option<&Address>,
    ) {
        let funded_key = DataKey::FundedInvoice(invoice_id.clone());
        let funded_amount: u128 = env
            .storage()
            .persistent()
            .get(&funded_key)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::InvoiceNotFound));
        if amount < funded_amount {
            panic_with_error!(env, PoolError::InvalidAmount);
        }
        if refund > amount - funded_amount {
            panic_with_error!(env, PoolError::InvalidAmount);
        }

        let yield_amount = amount - funded_amount - refund;

        // Calculate protocol fee split. `ProtocolFeeBps` is the live slot
        // written by `set_protocol_fee`; the legacy `DataKey::FeeBps` slot is
        // always zero and is no longer consulted here.
        let fee_bps = env
            .storage()
            .instance()
            .get(&DataKey::ProtocolFeeBps)
            .unwrap_or(0u32);
        let protocol_cut = if fee_bps > 0 {
            yield_amount
                .checked_mul(fee_bps as u128)
                .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow))
                / 10_000
        } else {
            0
        };
        let lp_yield = yield_amount - protocol_cut;

        let totals = Self::totals(env);
        let total_deposits = totals.deposits;
        let total_funded = totals.funded;
        let total_yield = totals.yield_distributed;
        let utilization_before = Self::utilization_bps_or_panic(env, total_funded, total_deposits);
        // Price before the yield is credited; a zero-yield repayment leaves
        // the price untouched and must not emit an event (#1171).
        let old_share_price = Self::share_price(env);

        // Validate every pool-side arithmetic bound before anything moves:
        // both yield credits are bounded up front (#967), and the funded
        // principal must fit back under `TotalFunded` while the active
        // counter must be positive, surfaced as the typed `Overflow` /
        // `ActiveCountUnderflow` panics.
        let new_total_deposits = total_deposits
            .checked_add(lp_yield)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));
        let new_total_yield = total_yield
            .checked_add(lp_yield)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));
        let new_total_funded = total_funded
            .checked_sub(funded_amount)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::Overflow));
        let active_count = totals.active_invoices;
        let new_active_count = active_count
            .checked_sub(1)
            .unwrap_or_else(|| panic_with_error!(env, PoolError::ActiveCountUnderflow));

        // #969: the refund destination is only as trustworthy as the caller.
        // `receive_repayment_with_refund` trusts the invoice contract for the
        // discount split, but the `buyer` argument travels as plain calldata
        // alongside it, so a miswired or compromised caller contract could
        // direct the refund to another address. Compare it against the
        // canonical buyer snapshotted from the invoice contract at funding
        // time — before the treasury transfer below, before the totals are
        // written, and before `receive_repayment_with_refund` transfers the
        // refund out. A funded entry without a snapshot cannot attest its
        // destination, so it is rejected fail-closed with the same typed
        // error. `receive_repayment` passes `None`: no refund moves, so
        // there is no destination to verify.
        if let Some(buyer) = refund_buyer {
            let canonical_buyer: Address = env
                .storage()
                .persistent()
                .get(&DataKey::FundedInvoiceBuyer(invoice_id.clone()))
                .unwrap_or_else(|| panic_with_error!(env, PoolError::BuyerMismatch));
            if &canonical_buyer != buyer {
                panic_with_error!(env, PoolError::BuyerMismatch);
            }
        }

        if protocol_cut > 0 {
            if let Some(treasury) = env
                .storage()
                .instance()
                .get::<_, Address>(&DataKey::TreasuryAddress)
            {
                let usdc_id = Self::funding_asset(env);
                let usdc = token::Client::new(env, &usdc_id);
                usdc.transfer(
                    &env.current_contract_address(),
                    &treasury,
                    &(protocol_cut as i128),
                );
            }
        }

        // Add LP yield (not full yield) to TotalDeposits and
        // TotalYieldDistributed; every value written here was checked above.
        env.storage()
            .instance()
            .set(&DataKey::TotalDeposits, &new_total_deposits);
        env.storage()
            .instance()
            .set(&DataKey::TotalYieldDistributed, &new_total_yield);
        env.storage()
            .instance()
            .set(&DataKey::TotalFunded, &new_total_funded);
        env.storage()
            .instance()
            .set(&DataKey::ActiveInvoiceCount, &new_active_count);
        Self::bump_lifetime_volume(env, &DataKey::LifetimeRepaidVolume, amount);

        env.storage().persistent().remove(&funded_key);
        env.storage()
            .persistent()
            .remove(&DataKey::FundedInvoiceBuyer(invoice_id.clone()));
        env.storage()
            .persistent()
            .remove(&DataKey::FundedInvoiceAt(invoice_id.clone()));

        // The share price changed only when LPs actually received yield.
        // Emit ahead of `repayment_received` so indexers that read the last
        // pool event still see the canonical settlement event (issue #1171).
        if lp_yield > 0 {
            let new_share_price = Self::share_price(env);
            events::share_price_updated(env, invoice_id, old_share_price, new_share_price);
        }
        let utilization_after =
            Self::utilization_bps_or_panic(env, new_total_funded, new_total_deposits);
        if utilization_before != utilization_after {
            events::utilization_updated(env, utilization_before, utilization_after);
        }
        // Update event to include protocol cut information
        events::repayment_received(env, invoice_id, amount, lp_yield, protocol_cut);
        Self::extend_instance_ttl(env);
    }

    fn extend_instance_ttl(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Internal helper to mint LP shares (scoped for SEP-41 share issuance).
    fn _mint(env: &Env, to: &Address, amount: u128) -> u128 {
        let total_shares = Self::totals(env).shares;
        env.storage()
            .instance()
            .set(&DataKey::TotalShares, &(total_shares + amount));

        let lp_shares_key = DataKey::LPShares(to.clone());
        let lp_shares: u128 = env.storage().persistent().get(&lp_shares_key).unwrap_or(0);
        let resulting_shares = lp_shares + amount;
        env.storage()
            .persistent()
            .set(&lp_shares_key, &resulting_shares);
        env.storage()
            .persistent()
            .extend_ttl(&lp_shares_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        resulting_shares
    }

    /// Internal helper to burn LP shares (scoped for SEP-41 share redemption).
    fn _burn(env: &Env, from: &Address, amount: u128) -> u128 {
        let total_shares = Self::totals(env).shares;
        env.storage()
            .instance()
            .set(&DataKey::TotalShares, &(total_shares - amount));

        let lp_shares_key = DataKey::LPShares(from.clone());
        let lp_shares: u128 = env.storage().persistent().get(&lp_shares_key).unwrap_or(0);
        let remaining_shares = lp_shares - amount;
        env.storage()
            .persistent()
            .set(&lp_shares_key, &remaining_shares);
        env.storage()
            .persistent()
            .extend_ttl(&lp_shares_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        remaining_shares
    }
}
