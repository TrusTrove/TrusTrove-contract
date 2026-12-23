//! #1393: two factory pools fund, repay and default independently.
//!
//! Registers USDC and XLM through `pool_factory::register_asset`, which deploys
//! a deterministic pool instance per asset. One invoice per asset is funded,
//! the USDC invoice is repaid and the XLM invoice defaults. Every pool, escrow
//! and invoice total is checked, along with per-asset token conservation and
//! `get_aggregate_stats` reporting both pools.
//!
//! The invoice contract still stores one configured pool/escrow pair
//! (#1385/#1387), so the test re-wires that pair to the relevant asset before
//! each funding/repayment action. Repayment and default routing already follow
//! each invoice's recorded `funding_pool`, so the two pools' accounting remains
//! independent.

extern crate std;

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::{Address as _, Ledger as _},
    xdr::ToXdr,
    Address, Bytes, BytesN, Env, Map, String, Symbol,
};

use trusttrove_escrow::{EscrowContract, EscrowContractClient};
use trusttrove_invoice::{
    AttestationPayload, InvoiceContract, InvoiceContractClient, InvoiceStatus,
    ATTESTATION_DOMAIN_SEPARATOR,
};
use trusttrove_pool::PoolContractClient;
use trusttrove_pool_factory::{PoolFactoryContract, PoolFactoryContractClient};
use trusttrove_registry::{RegistryContract, RegistryContractClient};

const FACE_VALUE: u128 = 10_000_000_000;
const DISCOUNT_BPS: u32 = 200;
const FUNDED_AMOUNT: u128 = 9_800_000_000;
const DISCOUNT: u128 = FACE_VALUE - FUNDED_AMOUNT;
const DEPOSIT: u128 = 12_000_000_000;
const INITIAL_BALANCE: i128 = 100_000_000_000_000;

// --------------- Mock token ---------------

#[contract]
pub struct MockToken;

#[contractimpl]
impl MockToken {
    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        let from_key = TKey(from.clone());
        let to_key = TKey(to.clone());
        let from_bal: i128 = env.storage().persistent().get(&from_key).unwrap_or(0);
        let to_bal: i128 = env.storage().persistent().get(&to_key).unwrap_or(0);
        env.storage()
            .persistent()
            .set(&from_key, &(from_bal - amount));
        env.storage().persistent().set(&to_key, &(to_bal + amount));
    }

    pub fn balance(env: Env, addr: Address) -> i128 {
        env.storage().persistent().get(&TKey(addr)).unwrap_or(0)
    }
}

#[contracttype]
pub struct TKey(Address);

// --------------- Mock agent registry ---------------

#[contract]
pub struct MockAgentRegistry;

#[contractimpl]
impl MockAgentRegistry {
    pub fn get_agent(env: Env, agent_id: Symbol) -> Option<trusttrove_invoice::Agent> {
        env.storage().persistent().get(&AgentKey(agent_id))
    }

    pub fn register_agent(env: Env, agent_id: Symbol, agent: trusttrove_invoice::Agent) {
        env.storage().persistent().set(&AgentKey(agent_id), &agent);
    }
}

#[contracttype]
pub struct AgentKey(Symbol);

const TEST_AGENT_SEED: [u8; 32] = [7u8; 32];

fn test_agent_signing_key() -> k256::ecdsa::SigningKey {
    k256::ecdsa::SigningKey::from_slice(&TEST_AGENT_SEED).unwrap()
}

fn test_agent_pubkey(env: &Env) -> BytesN<65> {
    let point = test_agent_signing_key()
        .verifying_key()
        .to_encoded_point(false);
    let mut bytes = [0u8; 65];
    bytes.copy_from_slice(point.as_bytes());
    BytesN::from_array(env, &bytes)
}

fn test_agent_id(env: &Env) -> Symbol {
    Symbol::new(env, "test_agent")
}

fn attest_invoice(env: &Env, invoice_client: &InvoiceContractClient, invoice_id: &BytesN<32>) {
    let payload = AttestationPayload {
        domain_separator: BytesN::from_array(env, &ATTESTATION_DOMAIN_SEPARATOR),
        invoice_id: invoice_id.clone(),
        contract_address: invoice_client.address.clone(),
        network_id: env.ledger().network_id(),
        risk_score: 5000,
        evidence_hash: BytesN::from_array(env, &[9u8; 32]),
        agent_id: test_agent_id(env),
        nonce: 1,
        valid_until: u64::MAX,
    };
    let payload_bytes = payload.to_xdr(env);
    let digest = env.crypto().keccak256(&payload_bytes).to_array();
    let (sig, recid) = test_agent_signing_key()
        .sign_prehash_recoverable(&digest)
        .unwrap();
    let mut sig_bytes = [0u8; 65];
    sig_bytes[..64].copy_from_slice(&sig.to_bytes());
    sig_bytes[64] = recid.to_byte();
    let signature = BytesN::from_array(env, &sig_bytes);
    invoice_client.submit_attestation(invoice_id, &payload_bytes, &signature);
}

// --------------- Pool WASM fixture (same strategy as pool_factory tests) ---------------

fn pool_wasm() -> &'static [u8] {
    static WASM: OnceLock<std::vec::Vec<u8>> = OnceLock::new();
    WASM.get_or_init(|| {
        const WASM_FILE: &str = "trusttrove_pool.wasm";
        let manifest_dir =
            PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
        let workspace_dir = manifest_dir
            .parent()
            .and_then(std::path::Path::parent)
            .expect("workspace root");
        let release_artifact = workspace_dir
            .join("target/wasm32v1-none/release")
            .join(WASM_FILE);
        let path = if release_artifact.exists() {
            release_artifact
        } else {
            let fixture_dir = workspace_dir.join("target/pool-factory-test-fixtures");
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
            let status = Command::new(cargo)
                .current_dir(workspace_dir)
                .args([
                    "build",
                    "--package",
                    "trusttrove-pool",
                    "--release",
                    "--target",
                    "wasm32v1-none",
                    "--target-dir",
                ])
                .arg(&fixture_dir)
                .env_remove("RUSTFLAGS")
                .env_remove("CARGO_ENCODED_RUSTFLAGS")
                .env_remove("RUSTDOCFLAGS")
                .status()
                .expect("failed to run cargo to build the trusttrove-pool Wasm");
            assert!(
                status.success(),
                "building the trusttrove-pool Wasm failed ({status}); the wasm32v1-none target is required"
            );
            fixture_dir.join("wasm32v1-none/release").join(WASM_FILE)
        };
        std::fs::read(&path).unwrap_or_else(|e| panic!("reading pool Wasm {}: {e}", path.display()))
    })
}

// --------------- Stats snapshot ---------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stats {
    total_deposits: u128,
    total_funded: u128,
    available_liquidity: u128,
    utilization_rate_bps: u32,
    total_yield_distributed: u128,
    total_loss_realised: u128,
    active_invoice_count: u32,
    total_shares: u128,
    max_utilization_bps: u32,
}

impl Stats {
    fn from_pool(s: &trusttrove_pool::PoolStats) -> Self {
        Self {
            total_deposits: s.total_deposits,
            total_funded: s.total_funded,
            available_liquidity: s.available_liquidity,
            utilization_rate_bps: s.utilization_rate_bps,
            total_yield_distributed: s.total_yield_distributed,
            total_loss_realised: s.total_loss_realised,
            active_invoice_count: s.active_invoice_count,
            total_shares: s.total_shares,
            max_utilization_bps: s.max_utilization_bps,
        }
    }

    fn from_factory(s: &trusttrove_pool_factory::PoolStats) -> Self {
        Self {
            total_deposits: s.total_deposits,
            total_funded: s.total_funded,
            available_liquidity: s.available_liquidity,
            utilization_rate_bps: s.utilization_rate_bps,
            total_yield_distributed: s.total_yield_distributed,
            total_loss_realised: s.total_loss_realised,
            active_invoice_count: s.active_invoice_count,
            total_shares: s.total_shares,
            max_utilization_bps: s.max_utilization_bps,
        }
    }
}

// --------------- Fixture ---------------

struct Fixture {
    env: Env,
    admin: Address,
    issuer: Address,
    buyer: Address,
    lp: Address,
    usdc_id: Address,
    xlm_id: Address,
    factory: PoolFactoryContractClient<'static>,
    invoice: InvoiceContractClient<'static>,
    usdc_pool_id: Address,
    usdc_pool: PoolContractClient<'static>,
    usdc_escrow_id: Address,
    usdc_escrow: EscrowContractClient<'static>,
    xlm_pool_id: Address,
    xlm_pool: PoolContractClient<'static>,
    xlm_escrow_id: Address,
    xlm_escrow: EscrowContractClient<'static>,
}

fn seed_balance(env: &Env, token_id: &Address, address: &Address, amount: i128) {
    env.as_contract(token_id, || {
        env.storage()
            .persistent()
            .set(&TKey(address.clone()), &amount);
    });
}

fn asset_salt(env: &Env, asset: &Address) -> BytesN<32> {
    let digest = env.crypto().sha256(&asset.clone().to_xdr(env));
    BytesN::from_array(env, &digest.to_array())
}

fn setup() -> Fixture {
    let env = Env::default();
    env.mock_all_auths_allowing_non_root_auth();
    env.cost_estimate().budget().reset_unlimited();

    let admin = Address::generate(&env);
    let issuer = Address::generate(&env);
    let buyer = Address::generate(&env);
    let lp = Address::generate(&env);

    let usdc_id = env.register(MockToken, ());
    let xlm_id = env.register(MockToken, ());
    for token in [&usdc_id, &xlm_id] {
        seed_balance(&env, token, &lp, INITIAL_BALANCE);
        seed_balance(&env, token, &buyer, INITIAL_BALANCE);
    }

    let registry_id = env.register(RegistryContract, (admin.clone(),));
    let registry = RegistryContractClient::new(&env, &registry_id);
    let metadata: Map<String, String> = Map::new(&env);
    registry.register_issuer(&issuer, &metadata);
    registry.register_buyer(&buyer, &metadata);
    registry.verify_profile(&admin, &issuer, &true);
    registry.verify_profile(&admin, &buyer, &true);

    let invoice_id = env.register(InvoiceContract, (admin.clone(), registry_id.clone()));
    let invoice = InvoiceContractClient::new(&env, &invoice_id);
    invoice.add_supported_asset(&usdc_id);
    invoice.add_supported_asset(&xlm_id);

    let agent_reg_id = env.register(MockAgentRegistry, ());
    MockAgentRegistryClient::new(&env, &agent_reg_id).register_agent(
        &test_agent_id(&env),
        &trusttrove_invoice::Agent {
            active: true,
            pubkey: test_agent_pubkey(&env),
        },
    );
    invoice.set_agent_registry_contract(&agent_reg_id);

    let factory_id = env.register(PoolFactoryContract, (admin.clone(),));
    let factory = PoolFactoryContractClient::new(&env, &factory_id);
    let pool_wasm_hash = env
        .deployer()
        .upload_contract_wasm(Bytes::from_slice(&env, pool_wasm()));

    let usdc_predicted = env
        .deployer()
        .with_address(factory_id.clone(), asset_salt(&env, &usdc_id))
        .deployed_address();
    let xlm_predicted = env
        .deployer()
        .with_address(factory_id.clone(), asset_salt(&env, &xlm_id))
        .deployed_address();
    assert_ne!(usdc_predicted, xlm_predicted);

    let usdc_escrow_id = env.register(
        EscrowContract,
        (admin.clone(), usdc_predicted.clone(), usdc_id.clone()),
    );
    let xlm_escrow_id = env.register(
        EscrowContract,
        (admin.clone(), xlm_predicted.clone(), xlm_id.clone()),
    );
    let usdc_escrow = EscrowContractClient::new(&env, &usdc_escrow_id);
    let xlm_escrow = EscrowContractClient::new(&env, &xlm_escrow_id);
    usdc_escrow.set_invoice_contract(&invoice_id);
    xlm_escrow.set_invoice_contract(&invoice_id);

    let usdc_pool_id =
        factory.register_asset(&usdc_id, &pool_wasm_hash, &invoice_id, &usdc_escrow_id);
    let xlm_pool_id = factory.register_asset(&xlm_id, &pool_wasm_hash, &invoice_id, &xlm_escrow_id);
    assert_eq!(usdc_pool_id, usdc_predicted);
    assert_eq!(xlm_pool_id, xlm_predicted);
    assert_eq!(
        factory.get_pool_for_asset(&usdc_id),
        Some(usdc_pool_id.clone())
    );
    assert_eq!(
        factory.get_pool_for_asset(&xlm_id),
        Some(xlm_pool_id.clone())
    );

    let usdc_pool = PoolContractClient::new(&env, &usdc_pool_id);
    let xlm_pool = PoolContractClient::new(&env, &xlm_pool_id);
    usdc_pool.set_max_utilization(&admin, &10_000);
    xlm_pool.set_max_utilization(&admin, &10_000);
    usdc_pool.deposit(&lp, &DEPOSIT);
    xlm_pool.deposit(&lp, &DEPOSIT);

    Fixture {
        env,
        admin,
        issuer,
        buyer,
        lp,
        usdc_id,
        xlm_id,
        factory,
        invoice,
        usdc_pool_id,
        usdc_pool,
        usdc_escrow_id,
        usdc_escrow,
        xlm_pool_id,
        xlm_pool,
        xlm_escrow_id,
        xlm_escrow,
    }
}

fn create_listed_invoice(f: &Fixture, asset: &Address) -> (BytesN<32>, u64) {
    let due_date = f.env.ledger().timestamp() + 30 * 86_400;
    let invoice_id = f
        .invoice
        .create(&f.issuer, &f.buyer, &FACE_VALUE, &due_date, asset, &None);
    attest_invoice(&f.env, &f.invoice, &invoice_id);
    f.invoice.list_for_financing(&invoice_id, &DISCOUNT_BPS);
    (invoice_id, due_date)
}

fn token_sum(env: &Env, token_id: &Address, addresses: &[&Address]) -> i128 {
    let token = MockTokenClient::new(env, token_id);
    addresses.iter().map(|address| token.balance(address)).sum()
}

fn assert_aggregate(f: &Fixture, usdc: Stats, xlm: Stats) {
    let assets = f.factory.list_assets();
    assert_eq!(assets.len(), 2);
    assert_eq!(assets.get(0), Some(f.usdc_id.clone()));
    assert_eq!(assets.get(1), Some(f.xlm_id.clone()));

    let aggregate = f.factory.get_aggregate_stats();
    assert_eq!(aggregate.len(), 2);
    let (usdc_addr, usdc_stats) = aggregate.get(0).unwrap();
    let (xlm_addr, xlm_stats) = aggregate.get(1).unwrap();
    assert_eq!(usdc_addr, f.usdc_pool_id);
    assert_eq!(xlm_addr, f.xlm_pool_id);
    assert_eq!(Stats::from_factory(&usdc_stats), usdc);
    assert_eq!(Stats::from_factory(&xlm_stats), xlm);
}

#[test]
fn test_two_factory_pools_repay_and_default_independently() {
    let f = setup();
    let usdc_token = MockTokenClient::new(&f.env, &f.usdc_id);
    let xlm_token = MockTokenClient::new(&f.env, &f.xlm_id);
    let usdc_accts = [
        &f.lp,
        &f.buyer,
        &f.issuer,
        &f.usdc_pool_id,
        &f.usdc_escrow_id,
        &f.admin,
    ];
    let xlm_accts = [
        &f.lp,
        &f.buyer,
        &f.issuer,
        &f.xlm_pool_id,
        &f.xlm_escrow_id,
        &f.admin,
    ];
    let usdc_initial = token_sum(&f.env, &f.usdc_id, &usdc_accts);
    let xlm_initial = token_sum(&f.env, &f.xlm_id, &xlm_accts);
    assert_eq!(usdc_initial, INITIAL_BALANCE * 2);
    assert_eq!(xlm_initial, INITIAL_BALANCE * 2);

    // Fund the USDC invoice with the USDC pool (factory-deployed).
    f.invoice.set_pool_contract(&f.usdc_pool_id);
    f.invoice.set_escrow_contract(&f.usdc_escrow_id);
    let (usdc_invoice, usdc_due_date) = create_listed_invoice(&f, &f.usdc_id);
    assert!(f.usdc_pool.fund_invoice(&usdc_invoice));

    // Re-wire for the XLM pair, then fund the XLM invoice with the XLM pool.
    f.invoice.set_pool_contract(&f.xlm_pool_id);
    f.invoice.set_escrow_contract(&f.xlm_escrow_id);
    let (xlm_invoice, xlm_due_date) = create_listed_invoice(&f, &f.xlm_id);
    assert!(f.xlm_pool.fund_invoice(&xlm_invoice));
    assert_ne!(usdc_invoice, xlm_invoice);

    let deposit_shares = f.usdc_pool.get_stats().total_shares;
    assert_eq!(f.xlm_pool.get_stats().total_shares, deposit_shares);

    // Both pools funded their own invoice only.
    let usdc_stats = Stats::from_pool(&f.usdc_pool.get_stats());
    let xlm_stats = Stats::from_pool(&f.xlm_pool.get_stats());
    for stats in [usdc_stats, xlm_stats] {
        assert_eq!(stats.total_deposits, DEPOSIT);
        assert_eq!(stats.total_funded, FUNDED_AMOUNT);
        assert_eq!(stats.available_liquidity, DEPOSIT - FUNDED_AMOUNT);
        assert_eq!(stats.utilization_rate_bps, 8166);
        assert_eq!(stats.total_yield_distributed, 0);
        assert_eq!(stats.total_loss_realised, 0);
        assert_eq!(stats.active_invoice_count, 1);
        assert_eq!(stats.total_shares, deposit_shares);
        assert_eq!(stats.max_utilization_bps, 10_000);
    }
    assert_eq!(
        f.usdc_pool.get_funded_amount(&usdc_invoice),
        Some(FUNDED_AMOUNT)
    );
    assert_eq!(f.usdc_pool.get_funded_amount(&xlm_invoice), None);
    assert_eq!(
        f.xlm_pool.get_funded_amount(&xlm_invoice),
        Some(FUNDED_AMOUNT)
    );
    assert_eq!(f.xlm_pool.get_funded_amount(&usdc_invoice), None);

    let usdc_inv = f.invoice.get(&usdc_invoice);
    assert_eq!(usdc_inv.status, InvoiceStatus::Funded);
    assert_eq!(usdc_inv.funding_asset, f.usdc_id);
    assert_eq!(usdc_inv.funding_pool, Some(f.usdc_pool_id.clone()));
    assert_eq!(usdc_inv.face_value, FACE_VALUE);
    assert_eq!(usdc_inv.funded_amount, FUNDED_AMOUNT);
    assert_eq!(usdc_inv.repaid_amount, 0);
    assert_eq!(usdc_inv.remaining_balance, FACE_VALUE);
    let xlm_inv = f.invoice.get(&xlm_invoice);
    assert_eq!(xlm_inv.status, InvoiceStatus::Funded);
    assert_eq!(xlm_inv.funding_asset, f.xlm_id);
    assert_eq!(xlm_inv.funding_pool, Some(f.xlm_pool_id.clone()));
    assert_eq!(xlm_inv.face_value, FACE_VALUE);
    assert_eq!(xlm_inv.funded_amount, FUNDED_AMOUNT);
    assert_eq!(xlm_inv.repaid_amount, 0);
    assert_eq!(xlm_inv.remaining_balance, FACE_VALUE);

    // Escrows released principal to the issuer and hold nothing.
    assert_eq!(f.usdc_escrow.get_locked(&usdc_invoice), 0);
    assert_eq!(f.xlm_escrow.get_locked(&xlm_invoice), 0);
    assert!(f.usdc_escrow.was_released_to_issuer(&usdc_invoice));
    assert!(!f.usdc_escrow.was_released_to_issuer(&xlm_invoice));
    assert!(f.xlm_escrow.was_released_to_issuer(&xlm_invoice));
    assert!(!f.xlm_escrow.was_released_to_issuer(&usdc_invoice));
    assert_eq!(usdc_token.balance(&f.usdc_escrow_id), 0);
    assert_eq!(xlm_token.balance(&f.xlm_escrow_id), 0);
    assert_eq!(
        usdc_token.balance(&f.usdc_pool_id),
        (DEPOSIT - FUNDED_AMOUNT) as i128
    );
    assert_eq!(
        xlm_token.balance(&f.xlm_pool_id),
        (DEPOSIT - FUNDED_AMOUNT) as i128
    );
    assert_eq!(usdc_token.balance(&f.issuer), FUNDED_AMOUNT as i128);
    assert_eq!(xlm_token.balance(&f.issuer), FUNDED_AMOUNT as i128);
    assert_eq!(token_sum(&f.env, &f.usdc_id, &usdc_accts), usdc_initial);
    assert_eq!(token_sum(&f.env, &f.xlm_id, &xlm_accts), xlm_initial);
    assert_aggregate(&f, usdc_stats, xlm_stats);

    // Repay the USDC invoice. XLM pool accounting and token balances must not move.
    let xlm_token_before_usdc_repay: std::vec::Vec<i128> = xlm_accts
        .iter()
        .map(|address| xlm_token.balance(address))
        .collect();
    f.invoice.set_escrow_contract(&f.usdc_escrow_id);
    f.env.ledger().set_timestamp(usdc_due_date);
    assert!(f.invoice.repay(&usdc_invoice));

    let usdc_repaid_inv = f.invoice.get(&usdc_invoice);
    assert_eq!(usdc_repaid_inv.status, InvoiceStatus::Repaid);
    assert_eq!(usdc_repaid_inv.repaid_amount, FACE_VALUE);
    assert_eq!(usdc_repaid_inv.remaining_balance, 0);
    assert_eq!(usdc_repaid_inv.repaid_at, Some(usdc_due_date));
    assert_eq!(
        f.invoice.get_status(&xlm_invoice),
        InvoiceStatus::Funded as u32
    );
    assert_eq!(f.usdc_escrow.get_locked(&usdc_invoice), 0);
    assert!(!f.usdc_escrow.was_released_to_issuer(&usdc_invoice));
    assert_eq!(usdc_token.balance(&f.usdc_escrow_id), 0);
    assert_eq!(
        usdc_token.balance(&f.usdc_pool_id),
        (DEPOSIT + DISCOUNT) as i128
    );
    assert_eq!(usdc_token.balance(&f.issuer), FUNDED_AMOUNT as i128);
    assert_eq!(
        usdc_token.balance(&f.buyer),
        INITIAL_BALANCE - FACE_VALUE as i128
    );
    assert_eq!(usdc_token.balance(&f.lp), INITIAL_BALANCE - DEPOSIT as i128);

    let usdc_after_repay = Stats::from_pool(&f.usdc_pool.get_stats());
    assert_eq!(usdc_after_repay.total_deposits, DEPOSIT + DISCOUNT);
    assert_eq!(usdc_after_repay.total_funded, 0);
    assert_eq!(usdc_after_repay.available_liquidity, DEPOSIT + DISCOUNT);
    assert_eq!(usdc_after_repay.utilization_rate_bps, 0);
    assert_eq!(usdc_after_repay.total_yield_distributed, DISCOUNT);
    assert_eq!(usdc_after_repay.total_loss_realised, 0);
    assert_eq!(usdc_after_repay.active_invoice_count, 0);
    assert_eq!(usdc_after_repay.total_shares, deposit_shares);
    assert_eq!(Stats::from_pool(&f.xlm_pool.get_stats()), xlm_stats);
    for (address, before) in xlm_accts.iter().zip(xlm_token_before_usdc_repay.iter()) {
        assert_eq!(xlm_token.balance(address), *before);
    }
    assert_eq!(token_sum(&f.env, &f.usdc_id, &usdc_accts), usdc_initial);
    assert_eq!(token_sum(&f.env, &f.xlm_id, &xlm_accts), xlm_initial);
    assert_aggregate(&f, usdc_after_repay, xlm_stats);

    // Default the XLM invoice. USDC pool accounting and token balances must not move.
    let usdc_token_before_default: std::vec::Vec<i128> = usdc_accts
        .iter()
        .map(|address| usdc_token.balance(address))
        .collect();
    f.env
        .ledger()
        .set_timestamp(xlm_due_date + 24 * 60 * 60 + 1);
    assert!(f.xlm_pool.handle_default(&xlm_invoice));

    let xlm_defaulted_inv = f.invoice.get(&xlm_invoice);
    assert_eq!(xlm_defaulted_inv.status, InvoiceStatus::Defaulted);
    assert_eq!(xlm_defaulted_inv.repaid_at, None);
    assert_eq!(xlm_defaulted_inv.funding_pool, Some(f.xlm_pool_id.clone()));
    assert_eq!(xlm_defaulted_inv.funded_amount, FUNDED_AMOUNT);
    assert_eq!(f.xlm_escrow.get_locked(&xlm_invoice), 0);
    assert_eq!(xlm_token.balance(&f.xlm_escrow_id), 0);
    assert_eq!(
        xlm_token.balance(&f.xlm_pool_id),
        (DEPOSIT - FUNDED_AMOUNT) as i128
    );
    assert_eq!(xlm_token.balance(&f.issuer), FUNDED_AMOUNT as i128);

    let xlm_after_default = Stats::from_pool(&f.xlm_pool.get_stats());
    assert_eq!(xlm_after_default.total_deposits, DEPOSIT - FUNDED_AMOUNT);
    assert_eq!(xlm_after_default.total_funded, 0);
    assert_eq!(
        xlm_after_default.available_liquidity,
        DEPOSIT - FUNDED_AMOUNT
    );
    assert_eq!(xlm_after_default.utilization_rate_bps, 0);
    assert_eq!(xlm_after_default.total_yield_distributed, 0);
    assert_eq!(xlm_after_default.total_loss_realised, FUNDED_AMOUNT);
    assert_eq!(xlm_after_default.active_invoice_count, 0);
    assert_eq!(xlm_after_default.total_shares, deposit_shares);
    assert_eq!(
        f.invoice.get_status(&usdc_invoice),
        InvoiceStatus::Repaid as u32
    );
    assert_eq!(Stats::from_pool(&f.usdc_pool.get_stats()), usdc_after_repay);
    for (address, before) in usdc_accts.iter().zip(usdc_token_before_default.iter()) {
        assert_eq!(usdc_token.balance(address), *before);
    }
    assert_eq!(token_sum(&f.env, &f.usdc_id, &usdc_accts), usdc_initial);
    assert_eq!(token_sum(&f.env, &f.xlm_id, &xlm_accts), xlm_initial);
    assert_aggregate(&f, usdc_after_repay, xlm_after_default);
}
