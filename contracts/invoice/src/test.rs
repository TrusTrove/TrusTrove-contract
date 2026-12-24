use super::*;
soroban_sdk::contractimport!(
    file = "../../target/wasm32-unknown-unknown/release/trusttrove_invoice.wasm"
);
use soroban_sdk::{testutils::Address as _, Address, Bytes, Env};

#[test]
fn test_invoice_memo_edge_cases() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let issuer = Address::generate(&env);
    let buyer = Address::generate(&env);

    let contract_id = env.register(InvoiceContract, (&admin,));
    let client = InvoiceContractClient::new(&env, &contract_id);

    // Test unknown invoice id behavior for get_issuer_memo_hash
    let unknown_invoice_id = Bytes::from_array(&env, &[0u8; 32]);
    let unknown_memo_result = client.try_get_issuer_memo_hash(&unknown_invoice_id);
    assert!(unknown_memo_result.is_err());

    // Test zero hash treated as None (no storage entry written / returns None)
    let zero_hash = Bytes::from_array(&env, &[0u8; 32]);
    let invoice_id_1 = Bytes::from_array(&env, &[1u8; 32]);
    client.create_with_memo(
        &invoice_id_1,
        &issuer,
        &buyer,
        &100i128,
        &0u64,
        &zero_hash,
    );
    let memo_res_1 = client.try_get_issuer_memo_hash(&invoice_id_1);
    assert!(memo_res_1.is_err());

    // Test non-zero hash round-trips
    let non_zero_bytes = [1u8; 32];
    let non_zero_hash = Bytes::from_array(&env, &non_zero_bytes);
    let invoice_id_2 = Bytes::from_array(&env, &[2u8; 32]);
    client.create_with_memo(
        &invoice_id_2,
        &issuer,
        &buyer,
        &200i128,
        &0u64,
        &non_zero_hash,
    );
    let fetched_memo = client.get_issuer_memo_hash(&invoice_id_2);
    assert_eq!(fetched_memo, non_zero_hash);

    // Test batch_create always has None memo hash
    let invoice_id_3 = Bytes::from_array(&env, &[3u8; 32]);
    let mut ids = soroban_sdk::Vec::new(&env);
    ids.push_back(invoice_id_3.clone());
    let mut issuers = soroban_sdk::Vec::new(&env);
    issuers.push_back(issuer.clone());
    let mut buyers = soroban_sdk::Vec::new(&env);
    buyers.push_back(buyer.clone());
    let mut amounts = soroban_sdk::Vec::new(&env);
    amounts.push_back(300i128);
    let mut due_dates = soroban_sdk::Vec::new(&env);
    due_dates.push_back(0u64);
    client.batch_create(&ids, &issuers, &buyers, &amounts, &due_dates);
    let batch_memo_res = client.try_get_issuer_memo_hash(&invoice_id_3);
    assert!(batch_memo_res.is_err());
}
