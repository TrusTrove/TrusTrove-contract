//! Tests for the bounded batch verification status view (#1122).

extern crate std;

use crate::{
    DataKey, RegistryContract, RegistryContractClient, RegistryError, VerificationStatus,
    TTL_EXTEND_TO, TTL_THRESHOLD,
};
use soroban_sdk::{
    map,
    testutils::{storage::Persistent as _, Address as _, Events as _, Ledger},
    vec, Address, Env, Vec,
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

fn drain_profile_ttl(env: &Env, contract_id: &Address, address: &Address) -> u32 {
    let key = DataKey::Profile(address.clone());
    let ttl_before_drain: u32 =
        env.as_contract(contract_id, || env.storage().persistent().get_ttl(&key));
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + ttl_before_drain - 50);
    let ttl_drained: u32 =
        env.as_contract(contract_id, || env.storage().persistent().get_ttl(&key));
    assert!(
        ttl_drained < TTL_THRESHOLD,
        "expected drained TTL < {TTL_THRESHOLD}, got {ttl_drained}"
    );
    ttl_drained
}

#[test]
fn batch_status_preserves_order_and_reports_missing_with_single_view_semantics() {
    let (env, admin, client) = setup();

    let pending = Address::generate(&env);
    let verified = Address::generate(&env);
    let revoked = Address::generate(&env);
    let expired = Address::generate(&env);
    let missing = Address::generate(&env);

    client.register_issuer(&pending, &map![&env]);
    client.register_buyer(&verified, &map![&env]);
    client.verify_profile(&admin, &verified, &true);

    client.register_issuer(&revoked, &map![&env]);
    client.verify_profile(&admin, &revoked, &true);
    client.revoke(&revoked);

    client.register_issuer(&expired, &map![&env]);
    client.verify_profile(&admin, &expired, &true);
    client.renew_verification(&expired, &Some(NOW + 10));
    env.ledger().set_timestamp(NOW + 10);
    assert!(!client.is_verified(&expired));

    let addresses = vec![
        &env,
        missing.clone(),
        revoked.clone(),
        verified.clone(),
        pending.clone(),
        missing.clone(),
        expired.clone(),
        verified.clone(),
    ];
    let expected = vec![
        &env,
        VerificationStatus::Unregistered,
        VerificationStatus::Revoked,
        VerificationStatus::Verified,
        VerificationStatus::Pending,
        VerificationStatus::Unregistered,
        VerificationStatus::Verified,
        VerificationStatus::Verified,
    ];

    // The batch result matches the single-address audit view for every entry,
    // including an expired verification, which still reports `Verified`.
    assert_eq!(client.get_verification_status_batch(&addresses), expected);
    for (address, status) in addresses.iter().zip(expected.iter()) {
        assert_eq!(client.get_verification_status(&address), status);
    }

    // Missing addresses do not create storage.
    env.as_contract(&client.address, || {
        assert!(!env
            .storage()
            .persistent()
            .has(&DataKey::Profile(missing.clone())));
    });

    // Existing profiles have their TTL extended by the batch read.
    let drained = drain_profile_ttl(&env, &client.address, &verified);
    let statuses = client.get_verification_status_batch(&addresses);
    assert_eq!(statuses, expected);
    let ttl_after: u32 = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Profile(verified.clone()))
    });
    assert!(ttl_after > drained && ttl_after >= TTL_EXTEND_TO - 1000);
}

#[test]
fn batch_status_needs_no_auth_and_works_while_paused() {
    let (env, admin, client) = setup();
    let issuer = Address::generate(&env);
    let missing = Address::generate(&env);

    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);
    client.pause();

    env.set_auths(&[]);
    assert_eq!(
        client.get_verification_status_batch(&vec![&env, issuer, missing]),
        vec![
            &env,
            VerificationStatus::Verified,
            VerificationStatus::Unregistered,
        ]
    );
    assert!(env.auths().is_empty());
}

#[test]
fn batch_status_accepts_empty_and_maximum_size_in_order() {
    let (env, admin, client) = setup();
    let verified = Address::generate(&env);
    let pending = Address::generate(&env);
    let missing = Address::generate(&env);

    client.register_issuer(&verified, &map![&env]);
    client.verify_profile(&admin, &verified, &true);
    client.register_issuer(&pending, &map![&env]);

    assert_eq!(
        client.get_verification_status_batch(&Vec::new(&env)),
        Vec::<VerificationStatus>::new(&env)
    );

    let mut addresses = Vec::new(&env);
    addresses.push_back(verified.clone());
    for _ in 0..48 {
        addresses.push_back(missing.clone());
    }
    addresses.push_back(pending.clone());
    assert_eq!(addresses.len(), 50);

    let statuses = client.get_verification_status_batch(&addresses);
    assert_eq!(statuses.len(), 50);
    assert_eq!(statuses.get(0), Some(VerificationStatus::Verified));
    assert_eq!(statuses.get(1), Some(VerificationStatus::Unregistered));
    assert_eq!(statuses.get(48), Some(VerificationStatus::Unregistered));
    assert_eq!(statuses.get(49), Some(VerificationStatus::Pending));
}

#[test]
fn batch_status_rejects_oversized_input_without_reading_or_mutating() {
    let (env, admin, client) = setup();
    let issuer = Address::generate(&env);
    let missing = Address::generate(&env);

    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);
    let version_before = client.get_profile_version(&issuer);
    let ttl_before = drain_profile_ttl(&env, &client.address, &issuer);
    let events_before = env.events().all();

    let mut addresses = Vec::new(&env);
    addresses.push_back(issuer.clone());
    for _ in 0..50 {
        addresses.push_back(missing.clone());
    }
    assert_eq!(addresses.len(), 51);

    assert_eq!(
        client.try_get_verification_status_batch(&addresses),
        Err(Ok(RegistryError::BatchSizeExceeded.into()))
    );

    let ttl_after: u32 = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Profile(issuer.clone()))
    });
    assert_eq!(ttl_after, ttl_before);
    assert_eq!(env.events().all(), events_before);
    assert_eq!(client.get_profile_version(&issuer), version_before);
    env.as_contract(&client.address, || {
        assert!(!env
            .storage()
            .persistent()
            .has(&DataKey::Profile(missing.clone())));
    });
}

#[test]
fn batch_status_is_repeatable_and_does_not_mutate_profiles() {
    let (env, admin, client) = setup();
    let issuer = Address::generate(&env);
    let missing = Address::generate(&env);

    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);

    let addresses = vec![&env, issuer.clone(), missing.clone(), issuer.clone()];
    let expected = vec![
        &env,
        VerificationStatus::Verified,
        VerificationStatus::Unregistered,
        VerificationStatus::Verified,
    ];
    let profile_before = client.get_profile(&issuer);
    let version_before = client.get_profile_version(&issuer);
    let changed_at_before = client.get_verification_changed_at(&issuer);
    let events_before = env.events().all();

    for _ in 0..3 {
        assert_eq!(client.get_verification_status_batch(&addresses), expected);
    }

    let profile_after = client.get_profile(&issuer);
    assert_eq!(profile_after.packed_flags, profile_before.packed_flags);
    assert_eq!(profile_after.registered_at, profile_before.registered_at);
    assert_eq!(profile_after.metadata, profile_before.metadata);
    assert_eq!(client.get_profile_version(&issuer), version_before);
    assert_eq!(
        client.get_verification_changed_at(&issuer),
        changed_at_before
    );
    assert_eq!(env.events().all(), events_before);
}
