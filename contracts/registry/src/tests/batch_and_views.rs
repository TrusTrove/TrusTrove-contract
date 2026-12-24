use super::*;
soroban_sdk::contractimport!(
    file = "../../target/wasm32-unknown-unknown/release/trusttrove_registry.wasm"
);
use soroban_sdk::{testutils::Address as _, Address, Env, Map, Symbol};

#[test]
fn test_list_profiles_paging_boundaries() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let contract_id = env.register(RegistryContract, (&admin,));
    let client = RegistryContractClient::new(&env, &contract_id);

    // Register 15 buyers and 3 issuers to test role separation and paging over N profiles in pages of 7
    let mut buyer_addrs = soroban_sdk::Vec::new(&env);
    for i in 0..15 {
        let b = Address::generate(&env);
        let mut meta = Map::new(&env);
        meta.set(
            Symbol::new(
                &env,
                &soroban_sdk::String::from_str(&env, "name"),
            ),
            soroban_sdk::String::from_str(&env, &format!("Buyer {}", i)),
        );
        client.register_buyer(&b, &meta);
        buyer_addrs.push_back(b);
    }

    let mut issuer_addrs = soroban_sdk::Vec::new(&env);
    for i in 0..3 {
        let iss = Address::generate(&env);
        let mut meta = Map::new(&env);
        meta.set(
            Symbol::new(
                &env,
                &soroban_sdk::String::from_str(&env, "name"),
            ),
            soroban_sdk::String::from_str(&env, &format!("Issuer {}", i)),
        );
        client.register_issuer(&iss, &meta);
        issuer_addrs.push_back(iss);
    }

    // Test limit = 0
    let page_zero = client.list_profiles(&Role::Buyer, &0, &0);
    assert_eq!(page_zero.len(), 0);

    // Test limit > MAX_LIST_LIMIT (e.g. 100)
    let page_large = client.list_profiles(&Role::Buyer, &0, &100);
    assert_eq!(page_large.len(), 15);

    // Test start equal to count (15)
    let page_start_eq = client.list_profiles(&Role::Buyer, &15, &10);
    assert_eq!(page_start_eq.len(), 0);

    // Test start past count (20)
    let page_start_past = client.list_profiles(&Role::Buyer, &20, &10);
    assert_eq!(page_start_past.len(), 0);

    // Paging over 15 profiles in pages of 7: returns each address exactly once, in registration order
    let mut collected = soroban_sdk::Vec::new(&env);
    let mut start = 0u32;
    let limit = 7u32;
    loop {
        let page = client.list_profiles(&Role::Buyer, &start, &limit);
        if page.is_empty() {
            break;
        }
        for addr in page.iter() {
            collected.push_back(addr);
        }
        start += page.len();
    }
    assert_eq!(collected.len(), 15);
    for (i, addr) in collected.iter().enumerate() {
        assert_eq!(addr, buyer_addrs.get(i as u32).unwrap());
    }

    // Test role separation: issuers never appear in buyer list
    let all_buyers = client.list_profiles(&Role::Buyer, &0, &50);
    for iss in issuer_addrs.iter() {
        assert!(!all_buyers.contains(iss));
    }
}

#[test]
fn test_metadata_key_policy_views_and_enforcement() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let contract_id = env.register(RegistryContract, (&admin,));
    let client = RegistryContractClient::new(&env, &contract_id);

    // Default policy before any set should be Open (or equivalent default)
    let _default_policy = client.get_metadata_key_policy();
    let allowed_keys = client.get_allowed_metadata_keys();
    assert_eq!(allowed_keys.len(), 0);

    // Set metadata key policy to AllowList with specific keys
    let mut keys = soroban_sdk::Vec::new(&env);
    let allowed_key = Symbol::new(
        &env,
        &soroban_sdk::String::from_str(&env, "name"),
    );
    let disallowed_key = Symbol::new(
        &env,
        &soroban_sdk::String::from_str(&env, "age"),
    );
    keys.push_back(allowed_key.clone());
    client.set_metadata_key_policy(&MetadataKeyPolicy::AllowList, &keys);

    assert_eq!(
        client.get_metadata_key_policy(),
        MetadataKeyPolicy::AllowList
    );
    assert_eq!(client.get_allowed_metadata_keys().len(), 1);

    // Write paths reject disallowed key under allow-list
    let buyer = Address::generate(&env);
    let mut bad_meta = Map::new(&env);
    bad_meta.set(
        disallowed_key.clone(),
        soroban_sdk::String::from_str(&env, "25"),
    );
    let res_reg = client.try_register_buyer(&buyer, &bad_meta);
    assert!(res_reg.is_err());

    let mut good_meta = Map::new(&env);
    good_meta.set(
        allowed_key.clone(),
        soroban_sdk::String::from_str(&env, "Alice"),
    );
    client.register_buyer(&buyer, &good_meta);

    // update_profile rejects disallowed key
    let mut bad_update_meta = Map::new(&env);
    bad_update_meta.set(
        disallowed_key.clone(),
        soroban_sdk::String::from_str(&env, "30"),
    );
    let res_upd = client.try_update_profile(&buyer, &Role::Buyer, &bad_update_meta);
    assert!(res_upd.is_err());

    // update_metadata rejects disallowed key
    let res_meta = client.try_update_metadata(
        &buyer,
        &disallowed_key,
        &soroban_sdk::Val::from(10u32),
    );
    assert!(res_meta.is_err());

    // Switch from allow-list back to open
    client.set_metadata_key_policy(
        &MetadataKeyPolicy::Open,
        &soroban_sdk::Vec::new(&env),
    );
    assert_eq!(
        client.get_metadata_key_policy(),
        MetadataKeyPolicy::Open
    );

    // Now disallowed key is accepted
    client.update_metadata(&buyer, &disallowed_key, &soroban_sdk::Val::from(10u32));

    // Frozen admin rule for set_metadata_key_policy
    client.freeze_admin();
    let res_policy_frozen = client
        .try_set_metadata_key_policy(&MetadataKeyPolicy::AllowList, &keys);
    assert!(res_policy_frozen.is_err());
}
