#![cfg(test)]

use super::*;
use soroban_sdk::testutils::{Addressable, MockAuth, MockAuthInvoke};
use soroban_sdk::{Address, BytesN, Env, IntoVal};

#[test]
fn test_escrow_admin_entry_points_reject_non_admin_mock_auth() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let non_admin = Address::generate(&env);
    let token = Address::generate(&env);
    let registry = Address::generate(&env);

    let escrow_id = env.register(
        EscrowContract,
        (
            admin.clone(),
            token.clone(),
            registry.clone(),
            100_u32,
            1000_i128,
        ),
    );
    let client = EscrowContractClient::new(&env, &escrow_id);

    // Capture storage/state or just verify each fails and does not change state or panic incorrectly
    let new_invoice = Address::generate(&env);
    let new_wasm = BytesN::from_array(&env, &[1u8; 32]);

    let entry_points: &[(&str, soroban_sdk::EnvVal)] = &[
        ("set_invoice_contract", (new_invoice.clone(),).into_val(&env)),
        ("set_timeout_window", (200_u32,).into_val(&env)),
        ("set_min_lock_amount", (2000_i128,).into_val(&env)),
        ("recover_token", (token.clone(), admin.clone(), 100_i128).into_val(&env)),
        ("pause", ().into_val(&env)),
        ("unpause", ().into_val(&env)),
        ("upgrade", (new_wasm,).into_val(&env)),
    ];

    for (fn_name, args) in entry_points {
        let res = client.try_with_auths(&[MockAuth {
            address: &non_admin,
            invoke: &MockAuthInvoke {
                contract: &escrow_id,
                fn_name,
                args: args.clone(),
                sub_invokes: &[],
            },
        }])
        .dispatch(&Symbol::new(&env, fn_name));

        assert!(res.is_err(), "Expected failure for unauthorized call to {}", fn_name);
    }
}
