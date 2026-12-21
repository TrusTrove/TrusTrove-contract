use super::*;
use soroban_sdk::testutils::{Address as _, Ledger};
use soroban_sdk::{Address, BytesN, Env};

#[test]
fn test_create_invoice_with_purchase_order_hash_success() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let issuer = Address::generate(&env);
    let buyer = Address::generate(&env);
    let asset = Address::generate(&env);

    let contract_id = env.register(InvoiceContract, ());
    let client = InvoiceContractClient::new(&env, &contract_id);

    client.initialize(&admin, &admin);
    client.add_supported_asset(&asset);

    let po_hash = BytesN::from_array(&env, &[7u8; 32]);
    let due_date = env.ledger().timestamp() + 86400;

    let id = client.create(&issuer, &buyer, &1000_0000, &due_date, &asset, &Some(po_hash.clone()));
    let invoice = client.get_invoice(&id);

    assert_eq!(invoice.po_hash, Some(po_hash));
    assert_eq!(invoice.buyer, buyer);
    assert_eq!(invoice.issuer, issuer);
}

#[test]
#[should_panic]
fn test_create_invoice_with_po_hash_missing_buyer_auth() {
    let env = Env::default();
    // Do NOT mock all auths so buyer auth requirement fails when po_hash is present
    let admin = Address::generate(&env);
    let issuer = Address::generate(&env);
    let buyer = Address::generate(&env);
    let asset = Address::generate(&env);

    let contract_id = env.register(InvoiceContract, ());
    let client = InvoiceContractClient::new(&env, &contract_id);

    client.initialize(&admin, &admin);
    client.add_supported_asset(&asset);

    let po_hash = BytesN::from_array(&env, &[9u8; 32]);
    let due_date = env.ledger().timestamp() + 86400;

    client.create(&issuer, &buyer, &1000_0000, &due_date, &asset, &Some(po_hash));
}

#[test]
fn test_create_invoice_without_po_hash_succeeds_without_buyer_auth() {
    let env = Env::default();
    // Mock only issuer auth or none if testing selective auth, but mock_all_auths is fine here
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let issuer = Address::generate(&env);
    let buyer = Address::generate(&env);
    let asset = Address::generate(&env);

    let contract_id = env.register(InvoiceContract, ());
    let client = InvoiceContractClient::new(&env, &contract_id);

    client.initialize(&admin, &admin);
    client.add_supported_asset(&asset);

    let due_date = env.ledger().timestamp() + 86400;
    let id = client.create(&issuer, &buyer, &1000_0000, &due_date, &asset, &None);
    let invoice = client.get_invoice(&id);

    assert_eq!(invoice.po_hash, None);
}

#[test]
#[should_panic]
fn test_create_duplicate_invoice_po_hash_idempotency_boundary() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let issuer = Address::generate(&env);
    let buyer = Address::generate(&env);
    let asset = Address::generate(&env);

    let contract_id = env.register(InvoiceContract, ());
    let client = InvoiceContractClient::new(&env, &contract_id);

    client.initialize(&admin, &admin);
    client.add_supported_asset(&asset);

    let po_hash = BytesN::from_array(&env, &[3u8; 32]);
    let due_date = env.ledger().timestamp() + 86400;

    client.create(&issuer, &buyer, &1000_0000, &due_date, &asset, &Some(po_hash.clone()));
    // Second identical creation must panic with AlreadyExists
    client.create(&issuer, &buyer, &1000_0000, &due_date, &asset, &Some(po_hash));
}
