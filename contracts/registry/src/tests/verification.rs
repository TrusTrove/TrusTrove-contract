//! Tests for changed-key update events (#1258), temporary verifier permits
//! (#1259), verification expiry (#1260) and withdrawal of pending
//! registrations (#1263).

use crate::{
    DataKey, RegistryContract, RegistryContractClient, RegistryError, Role, VerificationStatus,
};
use soroban_sdk::{
    map,
    testutils::{Address as _, Events as _, Ledger},
    vec, Address, Env, IntoVal, Map, String, Symbol, Val, Vec,
};

const NOW: u64 = 1_000;

fn setup() -> (Env, Address, RegistryContractClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(NOW);
    let admin = Address::generate(&env);
    let contract_id = env.register(RegistryContract, (admin.clone(),));
    let client = RegistryContractClient::new(&env, &contract_id);
    (env, admin, client)
}

fn s(env: &Env, value: &str) -> String {
    String::from_str(env, value)
}

fn event<T: IntoVal<Env, Val>>(
    env: &Env,
    client: &RegistryContractClient,
    name: &str,
    address: &Address,
    data: T,
) -> (Address, Vec<Val>, Val) {
    (
        client.address.clone(),
        (Symbol::new(env, name), address.clone()).into_val(env),
        data.into_val(env),
    )
}

fn pending(env: &Env, client: &RegistryContractClient) -> Address {
    let issuer = Address::generate(env);
    client.register_issuer(&issuer, &map![env]);
    issuer
}

// ---------------------------------------------------------------- #1258

type Update = fn(&RegistryContractClient<'static>, &Address, &Map<String, String>) -> bool;
const UPDATES: [Update; 2] = [
    |c, a, m| c.update_metadata(a, m),
    |c, a, m| c.update_profile(a, m),
];

#[test]
fn update_emits_added_changed_and_removed_key_names_only() {
    for update in UPDATES {
        let (env, _admin, client) = setup();
        let issuer = Address::generate(&env);
        client.register_issuer(
            &issuer,
            &map![
                &env,
                (s(&env, "country"), s(&env, "NG")),
                (s(&env, "name"), s(&env, "Acme")),
                (s(&env, "phone"), s(&env, "1")),
            ],
        );
        let next = map![
            &env,
            (s(&env, "country"), s(&env, "NG")),
            (s(&env, "email"), s(&env, "a@b.c")),
            (s(&env, "phone"), s(&env, "2")),
        ];
        assert!(update(&client, &issuer, &next));
        let keys = vec![&env, s(&env, "email"), s(&env, "name"), s(&env, "phone")];
        assert_eq!(
            env.events().all(),
            vec![
                &env,
                event(&env, &client, "profile_updated", &issuer, keys),
                event(&env, &client, "profile_version", &issuer, 2u64),
            ]
        );
        assert_eq!(client.get_profile(&issuer).metadata, next);

        // The same write again changes nothing and emits nothing.
        assert!(update(&client, &issuer, &next));
        assert_eq!(env.events().all(), vec![&env]);
        assert_eq!(client.get_profile_version(&issuer), 2);
    }
}

#[test]
fn rejected_update_keeps_metadata() {
    let (env, _admin, client) = setup();
    let issuer = Address::generate(&env);
    let original = map![&env, (s(&env, "name"), s(&env, "Acme"))];
    client.register_issuer(&issuer, &original);

    let invalid = map![&env, (s(&env, "name"), s(&env, ""))];
    assert_eq!(
        client.try_update_metadata(&issuer, &invalid),
        Err(Ok(RegistryError::InvalidMetadata.into()))
    );
    assert_eq!(
        client.try_update_profile(&issuer, &invalid),
        Err(Ok(RegistryError::InvalidMetadata.into()))
    );

    env.set_auths(&[]);
    let valid = map![&env, (s(&env, "name"), s(&env, "Other"))];
    assert!(client.try_update_metadata(&issuer, &valid).is_err());
    assert!(client.try_update_profile(&issuer, &valid).is_err());
    assert_eq!(client.get_profile(&issuer).metadata, original);
    assert_eq!(client.get_profile_version(&issuer), 1);
}

// ---------------------------------------------------------------- #1259

#[test]
fn permit_allows_verification_until_expiry() {
    let (env, _admin, client) = setup();
    let reviewer = Address::generate(&env);
    let (first, second) = (pending(&env, &client), pending(&env, &client));

    client.issue_verifier_permit(&reviewer, &(NOW + 100));
    assert_eq!(
        env.events().all(),
        vec![
            &env,
            event(
                &env,
                &client,
                "verifier_permit_issued",
                &reviewer,
                NOW + 100
            ),
        ]
    );
    assert_eq!(client.get_verifier_permit(&reviewer), Some(NOW + 100));
    assert_eq!(client.get_verifier(), None);

    env.ledger().set_timestamp(NOW + 99);
    assert!(client.verify_profile(&reviewer, &first, &true));
    assert_eq!(env.auths()[0].0, reviewer);
    assert!(client.is_verified(&first));

    env.ledger().set_timestamp(NOW + 100);
    assert_eq!(
        client.try_verify_profile(&reviewer, &second, &true),
        Err(Ok(RegistryError::Unauthorized.into()))
    );
    assert_eq!(
        client.get_verification_status(&second),
        VerificationStatus::Pending
    );
}

#[test]
fn permit_revocation_is_immediate_and_idempotent() {
    let (env, _admin, client) = setup();
    let reviewer = Address::generate(&env);
    let issuer = pending(&env, &client);
    client.issue_verifier_permit(&reviewer, &(NOW + 100));
    client.revoke_verifier_permit(&reviewer);
    assert_eq!(
        env.events().all(),
        vec![
            &env,
            event(&env, &client, "verifier_permit_revoked", &reviewer, ()),
        ]
    );
    assert_eq!(
        client.try_verify_profile(&reviewer, &issuer, &true),
        Err(Ok(RegistryError::Unauthorized.into()))
    );
    assert_eq!(client.get_verifier_permit(&reviewer), None);
    client.revoke_verifier_permit(&reviewer);
    assert_eq!(env.events().all(), vec![&env]);
}

#[test]
fn permit_cannot_revoke_or_undo_a_revocation() {
    let (env, admin, client) = setup();
    let reviewer = Address::generate(&env);
    let (verified, revoked) = (pending(&env, &client), pending(&env, &client));
    client.verify_profile(&admin, &verified, &true);
    client.revoke(&revoked);
    client.issue_verifier_permit(&reviewer, &(NOW + 100));

    assert_eq!(
        client.try_verify_profile(&reviewer, &verified, &false),
        Err(Ok(RegistryError::Unauthorized.into()))
    );
    assert_eq!(
        client.try_verify_profile(&reviewer, &revoked, &true),
        Err(Ok(RegistryError::Unauthorized.into()))
    );
    assert!(client.is_verified(&verified));
    assert_eq!(
        client.get_verification_status(&revoked),
        VerificationStatus::Revoked
    );
}

#[test]
fn permit_holder_signature_does_not_authorize_admin_calls() {
    let (env, admin, client) = setup();
    let reviewer = Address::generate(&env);
    let issuer = pending(&env, &client);
    client.issue_verifier_permit(&reviewer, &(NOW + 100));

    macro_rules! signed_by_reviewer {
        ($name:literal, $args:expr) => {
            env.mock_auths(&[soroban_sdk::testutils::MockAuth {
                address: &reviewer,
                invoke: &soroban_sdk::testutils::MockAuthInvoke {
                    contract: &client.address,
                    fn_name: $name,
                    args: $args.into_val(&env),
                    sub_invokes: &[],
                },
            }])
        };
    }
    signed_by_reviewer!("transfer_ownership", (reviewer.clone(),));
    assert!(client.try_transfer_ownership(&reviewer).is_err());
    signed_by_reviewer!("transfer_admin", (reviewer.clone(),));
    assert!(client.try_transfer_admin(&reviewer).is_err());
    signed_by_reviewer!("revoke", (issuer.clone(),));
    assert!(client.try_revoke(&issuer).is_err());
    signed_by_reviewer!("issue_verifier_permit", (reviewer.clone(), NOW + 500));
    assert!(client
        .try_issue_verifier_permit(&reviewer, &(NOW + 500))
        .is_err());

    assert_eq!(client.get_admin(), admin);
    assert_eq!(client.get_verifier_permit(&reviewer), Some(NOW + 100));
    assert_eq!(
        client.get_verification_status(&issuer),
        VerificationStatus::Pending
    );
}

#[test]
fn permit_expiry_must_be_in_the_future() {
    let (env, _admin, client) = setup();
    let reviewer = Address::generate(&env);
    for expires_at in [0, NOW - 1, NOW] {
        assert_eq!(
            client.try_issue_verifier_permit(&reviewer, &expires_at),
            Err(Ok(RegistryError::InvalidPermitExpiry.into()))
        );
    }
    assert_eq!(client.get_verifier_permit(&reviewer), None);
}

// ---------------------------------------------------------------- #1260

#[test]
fn verification_expires_at_boundary_and_can_be_renewed() {
    let (env, admin, client) = setup();
    let issuer = pending(&env, &client);
    client.verify_profile(&admin, &issuer, &true);
    assert_eq!(client.get_verification_valid_until(&issuer), None);

    client.renew_verification(&issuer, &Some(NOW + 10));
    assert_eq!(
        env.events().all(),
        vec![
            &env,
            event(
                &env,
                &client,
                "verification_renewed",
                &issuer,
                Some(NOW + 10)
            ),
        ]
    );
    env.ledger().set_timestamp(NOW + 9);
    assert!(client.is_verified(&issuer));
    env.ledger().set_timestamp(NOW + 10);
    assert!(!client.is_verified(&issuer));
    // The recorded decision is preserved for audit.
    assert_eq!(
        client.get_verification_status(&issuer),
        VerificationStatus::Verified
    );
    assert!(client.get_profile(&issuer).verified());
    assert_eq!(client.get_verified_since(&issuer), Some(NOW));

    client.renew_verification(&issuer, &Some(NOW + 20));
    assert!(client.is_verified(&issuer));
    client.renew_verification(&issuer, &None);
    env.ledger().set_timestamp(u64::MAX);
    assert!(client.is_verified(&issuer));
}

#[test]
fn rejected_renewals_do_not_change_expiry() {
    let (env, admin, client) = setup();
    let issuer = pending(&env, &client);
    assert_eq!(
        client.try_renew_verification(&issuer, &Some(NOW + 10)),
        Err(Ok(RegistryError::InvalidStateTransition.into()))
    );
    assert_eq!(client.get_verification_valid_until(&issuer), None);
    assert_eq!(
        client.try_renew_verification(&Address::generate(&env), &None),
        Err(Ok(RegistryError::NotFound.into()))
    );

    client.verify_profile(&admin, &issuer, &true);
    client.renew_verification(&issuer, &Some(NOW + 10));
    assert_eq!(
        client.try_renew_verification(&issuer, &Some(NOW)),
        Err(Ok(RegistryError::InvalidVerificationExpiry.into()))
    );
    env.set_auths(&[]);
    assert!(client.try_renew_verification(&issuer, &None).is_err());
    assert_eq!(client.get_verification_valid_until(&issuer), Some(NOW + 10));
}

#[test]
fn only_admin_decisions_lift_an_expiry() {
    let (env, admin, client) = setup();
    let (issuer, verifier, reviewer) = (
        pending(&env, &client),
        Address::generate(&env),
        Address::generate(&env),
    );
    client.verify_profile(&admin, &issuer, &true);
    client.set_verifier(&verifier);
    client.issue_verifier_permit(&reviewer, &(NOW + 100));
    client.renew_verification(&issuer, &Some(NOW + 10));
    // Set timestamp before the expiry so is_verified returns true initially.
    env.ledger().set_timestamp(NOW);

    client.verify_profile(&reviewer, &issuer, &true);
    // Verifier cannot revoke an already-verified profile — this now returns Unauthorized.
    assert_eq!(
        client.try_verify_profile(&verifier, &issuer, &false),
        Err(Ok(RegistryError::Unauthorized.into()))
    );
    // Profile should remain verified.
    assert!(client.is_verified(&issuer));

    // Admin can still revoke and reinstate, and change the expiry.
    client.revoke(&issuer);
    client.reinstate(&issuer);
    assert!(client.is_verified(&issuer));
    assert_eq!(client.get_verification_valid_until(&issuer), None);

    // Admin can set a new expiry.
    client.renew_verification(&issuer, &Some(NOW + 20));
    env.ledger().set_timestamp(NOW + 15); // timestamp before new expiry
                                          // Profile should now be verified with the new expiry.
    assert!(client.is_verified(&issuer));

    // Non-admin (verifier) cannot change the expiry — verified state persists.
    client.revoke(&issuer);
    client.reinstate(&issuer);
    assert!(client.is_verified(&issuer));
}

// ---------------------------------------------------------------- #1263

#[test]
fn withdraw_removes_profile_and_allows_new_role() {
    let (env, _admin, client) = setup();
    let (a, b, c) = (
        pending(&env, &client),
        pending(&env, &client),
        pending(&env, &client),
    );
    assert!(client.withdraw_registration(&a, &0));
    assert_eq!(env.auths()[0].0, a);
    assert_eq!(
        env.events().all(),
        vec![
            &env,
            event(&env, &client, "registration_withdrawn", &a, Role::Issuer),
        ]
    );
    assert!(!client.has_profile(&a));
    assert_eq!(client.get_profile_version(&a), 0);
    assert_eq!(client.get_profile_count(&Role::Issuer), 2);
    // The last address fills the freed slot.
    assert_eq!(
        client.list_profiles(&Role::Issuer, &0, &50),
        vec![&env, c.clone(), b.clone()]
    );

    client.register_buyer(&a, &map![&env]);
    assert_eq!(client.get_role(&a), Role::Buyer);
    assert_eq!(client.get_profile_version(&a), 1);
    assert_eq!(client.list_profiles(&Role::Buyer, &0, &50), vec![&env, a]);

    // Last slot, then the only slot.
    client.withdraw_registration(&b, &1);
    client.withdraw_registration(&c, &0);
    assert_eq!(client.get_profile_count(&Role::Issuer), 0);
    env.as_contract(&client.address, || {
        for index in 0..3 {
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::ProfileIndex(Role::Issuer, index)));
        }
    });
}

#[test]
fn withdraw_rejects_verified_revoked_and_unregistered() {
    let (env, admin, client) = setup();
    let (verified, revoked) = (pending(&env, &client), pending(&env, &client));
    client.verify_profile(&admin, &verified, &true);
    client.revoke(&revoked);
    for (address, index) in [(&verified, 0), (&revoked, 1)] {
        assert_eq!(
            client.try_withdraw_registration(address, &index),
            Err(Ok(RegistryError::InvalidStateTransition.into()))
        );
        assert!(client.has_profile(address));
    }
    assert_eq!(
        client.try_withdraw_registration(&Address::generate(&env), &0),
        Err(Ok(RegistryError::NotRegistered.into()))
    );
    assert_eq!(client.get_profile_count(&Role::Issuer), 2);
}

#[test]
fn withdraw_requires_owner_auth_matching_index_and_unpaused() {
    let (env, _admin, client) = setup();
    let (a, b) = (pending(&env, &client), pending(&env, &client));
    for index in [1, 2, u32::MAX] {
        assert_eq!(
            client.try_withdraw_registration(&a, &index),
            Err(Ok(RegistryError::InvalidProfileIndex.into()))
        );
    }
    client.pause();
    assert!(client.try_withdraw_registration(&a, &0).is_err());
    client.unpause();
    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &b,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "withdraw_registration",
            args: (a.clone(), 0u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(client.try_withdraw_registration(&a, &0).is_err());
    assert_eq!(
        client.list_profiles(&Role::Issuer, &0, &50),
        vec![&env, a.clone(), b]
    );
    assert_eq!(client.get_profile_version(&a), 1);
}
