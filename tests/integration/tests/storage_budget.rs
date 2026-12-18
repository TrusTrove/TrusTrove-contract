//! Fixed-workload storage budget report (#1303).
//!
//! Drives a deterministic set of registry profiles, LP deposits, invoices, and
//! escrow actions through the real contracts, then reports ledger entry count
//! and serialized XDR bytes. Run through `scripts/storage_budget_report.sh`,
//! which compares the report with `scripts/fixtures/storage_budget_baseline.json`.
//!
//! Set `STORAGE_BUDGET_OUT=/path/report.json` to write the machine-readable
//! report to a file (the script does this).

extern crate std;

use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::Address as _,
    testutils::Ledger as _,
    xdr::{LedgerEntryData, Limits, ToXdr, WriteXdr},
    Address, BytesN, Env, Map, String, Symbol,
};

use trusttrove_escrow::EscrowContract;
use trusttrove_invoice::{
    Agent, AttestationPayload, InvoiceContract, InvoiceContractClient, ATTESTATION_DOMAIN_SEPARATOR,
};
use trusttrove_pool::{
    PoolContract, PoolContractClient, DEFAULT_MIN_INITIAL_DEPOSIT, DEFAULT_SHARE_DECIMALS,
};
use trusttrove_registry::{RegistryContract, RegistryContractClient};

const PROFILE_COUNT: u32 = 6;
const LP_COUNT: u32 = 2;
const INVOICE_COUNT: u32 = 5;
const ESCROW_ACTION_COUNT: u32 = 11;

// --------------- Mock USDC Token ---------------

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

// --------------- Mock Agent Registry ---------------

#[contract]
pub struct MockAgentRegistry;

#[contractimpl]
impl MockAgentRegistry {
    pub fn get_agent(env: Env, agent_id: Symbol) -> Option<Agent> {
        env.storage().persistent().get(&AgentKey(agent_id))
    }

    pub fn register_agent(env: Env, agent_id: Symbol, agent: Agent) {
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

fn attest_invoice(env: &Env, invoice: &InvoiceContractClient, invoice_id: &BytesN<32>, nonce: u64) {
    let payload = AttestationPayload {
        domain_separator: BytesN::from_array(env, &ATTESTATION_DOMAIN_SEPARATOR),
        invoice_id: invoice_id.clone(),
        contract_address: invoice.address.clone(),
        network_id: env.ledger().network_id(),
        risk_score: 5000,
        evidence_hash: BytesN::from_array(env, &[9u8; 32]),
        agent_id: test_agent_id(env),
        nonce,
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
    invoice.submit_attestation(invoice_id, &payload_bytes, &signature);
}

struct Fixture {
    env: Env,
    usdc_id: Address,
    registry: RegistryContractClient<'static>,
    invoice: InvoiceContractClient<'static>,
    pool: PoolContractClient<'static>,
    issuers: std::vec::Vec<Address>,
    buyers: std::vec::Vec<Address>,
}

fn setup_fixture() -> Fixture {
    let env = Env::default();
    env.mock_all_auths_allowing_non_root_auth();

    let admin = Address::generate(&env);
    let usdc_id = env.register(MockToken, ());
    let registry_id = env.register(RegistryContract, (admin.clone(),));
    let registry = RegistryContractClient::new(&env, &registry_id);
    let metadata: Map<String, String> = Map::new(&env);

    let mut issuers = std::vec::Vec::new();
    let mut buyers = std::vec::Vec::new();
    for _ in 0..3 {
        let issuer = Address::generate(&env);
        registry.register_issuer(&issuer, &metadata);
        registry.verify_profile(&admin, &issuer, &true);
        issuers.push(issuer);

        let buyer = Address::generate(&env);
        registry.register_buyer(&buyer, &metadata);
        registry.verify_profile(&admin, &buyer, &true);
        buyers.push(buyer);
    }

    let pool_id = Address::generate(&env);
    let invoice_addr = env.register(InvoiceContract, (admin.clone(), registry_id.clone()));
    let escrow_id = env.register(
        EscrowContract,
        (admin.clone(), pool_id.clone(), usdc_id.clone()),
    );
    let invoice = InvoiceContractClient::new(&env, &invoice_addr);
    invoice.add_supported_asset(&usdc_id);
    invoice.set_pool_contract(&pool_id);
    invoice.set_escrow_contract(&escrow_id);

    let agent_reg_id = env.register(MockAgentRegistry, ());
    MockAgentRegistryClient::new(&env, &agent_reg_id).register_agent(
        &test_agent_id(&env),
        &Agent {
            active: true,
            pubkey: test_agent_pubkey(&env),
        },
    );
    invoice.set_agent_registry_contract(&agent_reg_id);

    let pool = PoolContractClient::new(&env, &pool_id);
    env.register_at(
        &pool_id,
        PoolContract,
        (
            admin.clone(),
            invoice_addr.clone(),
            escrow_id.clone(),
            usdc_id.clone(),
            registry_id.clone(),
            admin.clone(),
            DEFAULT_MIN_INITIAL_DEPOSIT,
            String::from_str(&env, "TrusTrove Storage Budget Pool"),
            String::from_str(&env, "TT-BUDGET"),
            DEFAULT_SHARE_DECIMALS,
        ),
    );
    pool.set_max_utilization(&admin, &10000);

    Fixture {
        env,
        usdc_id,
        registry,
        invoice,
        pool,
        issuers,
        buyers,
    }
}

fn create_list(
    f: &Fixture,
    issuer: &Address,
    buyer: &Address,
    face_value: u128,
    nonce: u64,
) -> BytesN<32> {
    let due_date = f.env.ledger().timestamp() + 30 * 86400;
    let invoice_id = f
        .invoice
        .create(issuer, buyer, &face_value, &due_date, &f.usdc_id, &None);
    attest_invoice(&f.env, &f.invoice, &invoice_id, nonce);
    f.invoice.list_for_financing(&invoice_id, &200);
    invoice_id
}

fn ship_confirm(f: &Fixture, invoice_id: &BytesN<32>, issuer: &Address, buyer: &Address) {
    f.invoice.mark_shipped(invoice_id);
    f.invoice.confirm_delivery(invoice_id, issuer);
    f.invoice.confirm_delivery(invoice_id, buyer);
}

#[test]
fn storage_budget_fixed_workload_report() {
    let f = setup_fixture();

    // Two LP positions (deposit volume is fixed).
    let lp1 = Address::generate(&f.env);
    let lp2 = Address::generate(&f.env);
    for lp in [&lp1, &lp2] {
        f.env.as_contract(&f.usdc_id, || {
            f.env
                .storage()
                .persistent()
                .set(&TKey(lp.clone()), &100_000_000_000_000i128);
        });
    }
    f.pool.deposit(&lp1, &50_000_000_000);
    f.pool.deposit(&lp2, &30_000_000_000);

    // 5 invoices covering repaid, active/confirmed, listed, and defaulted states.
    let face = 10_000_000_000u128;

    let repaid_1 = create_list(&f, &f.issuers[0], &f.buyers[0], face, 1);
    f.pool.fund_invoice(&repaid_1);
    ship_confirm(&f, &repaid_1, &f.issuers[0], &f.buyers[0]);
    f.env
        .ledger()
        .set_timestamp(f.env.ledger().timestamp() + 86401);
    f.invoice.repay(&repaid_1);

    let repaid_2 = create_list(&f, &f.issuers[1], &f.buyers[1], face, 2);
    f.pool.fund_invoice(&repaid_2);
    ship_confirm(&f, &repaid_2, &f.issuers[1], &f.buyers[1]);
    f.env
        .ledger()
        .set_timestamp(f.env.ledger().timestamp() + 86401);
    f.invoice.repay(&repaid_2);

    let active = create_list(&f, &f.issuers[2], &f.buyers[2], face, 3);
    f.pool.fund_invoice(&active);
    ship_confirm(&f, &active, &f.issuers[2], &f.buyers[2]);

    let _listed = create_list(&f, &f.issuers[0], &f.buyers[1], face, 4);

    let defaulted = create_list(&f, &f.issuers[1], &f.buyers[2], face, 5);
    f.pool.fund_invoice(&defaulted);
    ship_confirm(&f, &defaulted, &f.issuers[1], &f.buyers[2]);
    // Move past due date + default grace and realise the default.
    f.env
        .ledger()
        .set_timestamp(f.env.ledger().timestamp() + 60 * 86400);
    assert!(f.pool.handle_default(&defaulted));

    // Read-only checks of the fixed workload cardinalities.
    assert_eq!(
        f.registry
            .get_profile_count(&trusttrove_registry::Role::Issuer),
        3
    );
    assert_eq!(
        f.registry
            .get_profile_count(&trusttrove_registry::Role::Buyer),
        3
    );
    assert!(f.pool.get_stats().total_shares > 0);
    let active_status = f.invoice.get_status(&active);
    assert_eq!(active_status, 4); // InvoiceStatus::Confirmed
    let default_status = f.invoice.get_status(&defaulted);
    assert_eq!(default_status, 6); // InvoiceStatus::Defaulted

    let snapshot = f.env.to_ledger_snapshot();
    let mut entry_count = 0u64;
    let mut serialized_bytes = 0u64;
    let mut contract_data_entries = 0u64;
    let mut contract_data_bytes = 0u64;
    for (key, (entry, _ttl)) in snapshot.entries() {
        entry_count += 1;
        let entry_bytes = entry.to_xdr(Limits::none()).unwrap();
        let key_bytes = key.to_xdr(Limits::none()).unwrap();
        serialized_bytes += entry_bytes.len() as u64;
        if matches!(entry.data, LedgerEntryData::ContractData(_)) {
            contract_data_entries += 1;
            contract_data_bytes += (entry_bytes.len() + key_bytes.len()) as u64;
        }
    }

    let json = std::format!(
        concat!(
            "{{",
            "\"schema_version\":1,",
            "\"workload\":{{\"profiles\":{},\"lps\":{},\"invoices\":{},\"escrow_actions\":{}}},",
            "\"entry_count\":{},",
            "\"serialized_bytes\":{},",
            "\"contract_data_entries\":{},",
            "\"contract_data_bytes\":{}",
            "}}"
        ),
        PROFILE_COUNT,
        LP_COUNT,
        INVOICE_COUNT,
        ESCROW_ACTION_COUNT,
        entry_count,
        serialized_bytes,
        contract_data_entries,
        contract_data_bytes,
    );
    std::println!("STORAGE_BUDGET_JSON={json}");

    if let Ok(path) = std::env::var("STORAGE_BUDGET_OUT") {
        if let Some(parent) = std::path::Path::new(&path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&path, format!("{json}\n")).expect("write storage budget report");
    }

    assert!(entry_count > 0);
    assert!(serialized_bytes > 0);
    assert_eq!(PROFILE_COUNT, 6);
}
