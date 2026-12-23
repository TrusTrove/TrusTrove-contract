#![cfg(test)]

use super::*;
use soroban_sdk::testutils::{Addressable, MockAuth, MockAuthInvoke};
use soroban_sdk::{Address, BytesN, Env, IntoVal};

fn create_token<'a>(env: &Env, admin: &Address) -> soroban_sdk::token::Client<'a> {
    let contract_address = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    soroban_sdk::token::Client::new(env, &contract_address)
}

#[test]
fn test_register_asset_rejects_non_admin_mock_auth() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let non_admin = Address::generate(&env);
    let factory_id = env.register(PoolFactoryContract, (&admin,));
    let client = PoolFactoryContractClient::new(&env, &factory_id);

    let asset = Address::generate(&env);
    let pool_wasm = BytesN::from_array(&env, &[0u8; 32]);
    let invoice = Address::generate(&env);
    let escrow = Address::generate(&env);

    let assets_before = client.list_assets();

    let res = client
        .mock_auths(&[MockAuth {
            address: &non_admin,
            invoke: &MockAuthInvoke {
                contract: &factory_id,
                fn_name: "register_asset",
                args: (
                    asset.clone(),
                    pool_wasm.clone(),
                    invoice.clone(),
                    escrow.clone(),
                )
                    .into_val(&env),
                sub_invokes: &[],
            },
        }])
        .try_register_asset(&asset, &pool_wasm, &invoice, &escrow);

    assert!(res.is_err());
    assert_eq!(client.list_assets(), assets_before);
}

#[test]
fn test_register_existing_pool_rejects_non_admin_mock_auth() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let non_admin = Address::generate(&env);
    let factory_id = env.register(PoolFactoryContract, (&admin,));
    let client = PoolFactoryContractClient::new(&env, &factory_id);

    let asset = Address::generate(&env);
    let pool_address = Address::generate(&env);

    let assets_before = client.list_assets();

    let res = client
        .mock_auths(&[MockAuth {
            address: &non_admin,
            invoke: &MockAuthInvoke {
                contract: &factory_id,
                fn_name: "register_existing_pool",
                args: (asset.clone(), pool_address.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }])
        .try_register_existing_pool(&asset, &pool_address);

    assert!(res.is_err());
    assert_eq!(client.list_assets(), assets_before);
}

#[test]
fn test_register_asset_rejects_admin_scoped_to_different_function() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let factory_id = env.register(PoolFactoryContract, (&admin,));
    let client = PoolFactoryContractClient::new(&env, &factory_id);

    let asset = Address::generate(&env);
    let pool_wasm = BytesN::from_array(&env, &[0u8; 32]);
    let invoice = Address::generate(&env);
    let escrow = Address::generate(&env);

    let assets_before = client.list_assets();

    // Admin signs a MockAuth for list_assets (or some other function) instead of register_asset
    let res = client
        .mock_auths(&[MockAuth {
            address: &admin,
            invoke: &MockAuthInvoke {
                contract: &factory_id,
                fn_name: "list_assets",
                args: ().into_val(&env),
                sub_invokes: &[],
            },
        }])
        .try_register_asset(&asset, &pool_wasm, &invoice, &escrow);

    assert!(res.is_err());
    assert_eq!(client.list_assets(), assets_before);
}
