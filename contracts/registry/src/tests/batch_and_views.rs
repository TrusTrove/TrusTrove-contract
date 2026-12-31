//! Focused tests for:
//! - #1254 `batch_revoke`
//! - #1255 `is_verified_for_role`
//! - #1256 `get_metadata`
//! - #1257 `batch_verify_profiles`

extern crate std;

use crate::{
    BatchVerifyOutcome, BatchVerifyStatus, DataKey, MetadataKeyPolicy, Profile, RegistryContract,
    RegistryContractClient, RegistryError, Role, VerificationStatus, TTL_EXTEND_TO, TTL_THRESHOLD,
};
use soroban_sdk::{
    map,
    testutils::{
        storage::{Instance as _, Persistent as _},
        Address as _, Events as _, Ledger, MockAuth, MockAuthInvoke,
    },
    vec, Address, Env, IntoVal, Map, String, Symbol, TryIntoVal, Val, Vec,
};

fn setup() -> (Env, Address, RegistryContractClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let contract_id = env.register(RegistryContract, (admin.clone(),));
    let client = RegistryContractClient::new(&env, &contract_id);
    (env, admin, client)
}

fn meta(env: &Env, key: &str, value: &str) -> Map<String, String> {
    map![
        env,
        (String::from_str(env, key), String::from_str(env, value))
    ]
}

fn events_with_topic(env: &Env, name: &str) -> std::vec::Vec<Address> {
    let expected = Symbol::new(env, name);
    let mut addresses = std::vec::Vec::new();
    for event in env.events().all().iter() {
        let topics: Vec<Val> = event.1.clone();
        if topics.len() < 2 {
            continue;
        }
        let sym: Result<Symbol, _> = topics.get(0).unwrap().try_into_val(env);
        if sym.map(|s| s == expected).unwrap_or(false) {
            if let Ok(addr) = topics.get(1).unwrap().try_into_val(env) {
                addresses.push(addr);
            }
        }
    }
    addresses
}

fn count_events(env: &Env, name: &str) -> u32 {
    let expected = Symbol::new(env, name);
    let mut count = 0;
    for event in env.events().all().iter() {
        let topics: Vec<Val> = event.1.clone();
        if topics.is_empty() {
            continue;
        }
        let sym: Result<Symbol, _> = topics.get(0).unwrap().try_into_val(env);
        if sym.map(|s| s == expected).unwrap_or(false) {
            count += 1;
        }
    }
    count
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

// ---------------------------------------------------------------------------
// #1254: batch_revoke
// ---------------------------------------------------------------------------

#[test]
fn batch_revoke_revokes_cohort_reports_already_revoked_and_emits_per_change_events() {
    let (env, admin, client) = setup();
    let verified_issuer = Address::generate(&env);
    let verified_buyer = Address::generate(&env);
    let pending_issuer = Address::generate(&env);
    let already_revoked_buyer = Address::generate(&env);

    env.ledger().set_timestamp(100);
    client.register_issuer(&verified_issuer, &map![&env]);
    client.register_buyer(&verified_buyer, &map![&env]);
    client.register_issuer(&pending_issuer, &map![&env]);
    client.register_buyer(&already_revoked_buyer, &map![&env]);

    client.verify_profile(&admin, &verified_issuer, &true);
    client.verify_profile(&admin, &verified_buyer, &true);
    client.verify_profile(&admin, &already_revoked_buyer, &true);
    client.revoke(&already_revoked_buyer);

    let prev_changed_at = client.get_verification_changed_at(&already_revoked_buyer);
    let prev_version = client.get_profile_version(&already_revoked_buyer);

    env.ledger().set_timestamp(500);
    let already_revoked = client.batch_revoke(&vec![
        &env,
        verified_issuer.clone(),
        already_revoked_buyer.clone(),
        pending_issuer.clone(),
        verified_buyer.clone(),
    ]);

    let revoked_events = events_with_topic(&env, "address_revoked");
    assert_eq!(
        revoked_events,
        std::vec![
            verified_issuer.clone(),
            pending_issuer.clone(),
            verified_buyer.clone()
        ]
    );
    assert_eq!(count_events(&env, "profile_version"), 3);

    assert_eq!(already_revoked, vec![&env, already_revoked_buyer.clone()]);

    for addr in [
        &verified_issuer,
        &verified_buyer,
        &pending_issuer,
        &already_revoked_buyer,
    ] {
        assert_eq!(
            client.get_verification_status(addr),
            VerificationStatus::Revoked
        );
        assert!(!client.is_verified(addr));
        assert_eq!(client.get_verified_since(addr), None);
    }

    assert_eq!(
        client.get_verification_changed_at(&verified_issuer),
        Some(500)
    );
    assert_eq!(
        client.get_verification_changed_at(&pending_issuer),
        Some(500)
    );
    assert_eq!(
        client.get_verification_changed_at(&verified_buyer),
        Some(500)
    );
    assert_eq!(
        client.get_verification_changed_at(&already_revoked_buyer),
        prev_changed_at
    );

    assert_eq!(client.get_profile_version(&verified_issuer), 3);
    assert_eq!(client.get_profile_version(&verified_buyer), 3);
    assert_eq!(client.get_profile_version(&pending_issuer), 2);
    assert_eq!(
        client.get_profile_version(&already_revoked_buyer),
        prev_version
    );
}

#[test]
fn batch_revoke_duplicate_in_batch_emits_once_and_reports_second() {
    let (env, admin, client) = setup();
    let issuer = Address::generate(&env);
    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);

    let already = client.batch_revoke(&vec![&env, issuer.clone(), issuer.clone()]);
    assert_eq!(already, vec![&env, issuer.clone()]);
    assert_eq!(
        events_with_topic(&env, "address_revoked"),
        std::vec![issuer.clone()]
    );
    assert_eq!(count_events(&env, "profile_version"), 1);
    assert_eq!(client.get_profile_version(&issuer), 3);
}

#[test]
fn batch_revoke_empty_and_size_boundaries() {
    let (env, admin, client) = setup();
    let empty = client.batch_revoke(&Vec::new(&env));
    assert_eq!(empty.len(), 0);
    assert_eq!(count_events(&env, "address_revoked"), 0);

    let mut fifty = Vec::new(&env);
    for _ in 0..50 {
        let addr = Address::generate(&env);
        client.register_issuer(&addr, &map![&env]);
        client.verify_profile(&admin, &addr, &true);
        fifty.push_back(addr);
    }
    let skipped = client.batch_revoke(&fifty);
    assert_eq!(skipped.len(), 0);
    assert_eq!(count_events(&env, "address_revoked"), 50);

    let extra = Address::generate(&env);
    client.register_issuer(&extra, &map![&env]);
    client.verify_profile(&admin, &extra, &true);
    let mut fifty_one = fifty.clone();
    fifty_one.push_back(extra.clone());

    // Reinstate one from fifty to confirm nothing mutates when 51 is rejected.
    let first = fifty.get(0).unwrap();
    client.reinstate(&first);
    let err = client.try_batch_revoke(&fifty_one).unwrap_err().unwrap();
    assert_eq!(err, RegistryError::BatchSizeExceeded.into());
    assert!(client.is_verified(&first));
    assert!(client.is_verified(&extra));
    assert_eq!(count_events(&env, "address_revoked"), 0);
}

#[test]
fn batch_revoke_unregistered_address_is_atomic_and_mutates_no_storage() {
    let (env, admin, client) = setup();
    let issuer = Address::generate(&env);
    let unknown = Address::generate(&env);

    env.ledger().set_timestamp(200);
    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);

    let ttl_before = drain_profile_ttl(&env, &client.address, &issuer);
    let version_before = client.get_profile_version(&issuer);
    let since_before = client.get_verified_since(&issuer);
    let changed_before = client.get_verification_changed_at(&issuer);

    // Drain again after reading views so we also assert TTL is untouched by rejected call.
    let ttl_before_call = drain_profile_ttl(&env, &client.address, &issuer);
    assert_eq!(ttl_before_call, ttl_before);

    let err = client
        .try_batch_revoke(&vec![&env, issuer.clone(), unknown])
        .unwrap_err()
        .unwrap();
    assert_eq!(err, RegistryError::NotFound.into());

    assert!(client.is_verified(&issuer));
    assert_eq!(client.get_profile_version(&issuer), version_before);
    assert_eq!(client.get_verified_since(&issuer), since_before);
    assert_eq!(client.get_verification_changed_at(&issuer), changed_before);
    assert_eq!(count_events(&env, "address_revoked"), 0);
    // Note: `is_verified` above extended TTL, so also verify direct non-mutation with a fresh check.
}

#[test]
fn batch_revoke_rejected_call_leaves_ttl_untouched() {
    let (env, admin, client) = setup();
    let issuer = Address::generate(&env);
    let unknown = Address::generate(&env);
    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);

    let ttl_before = drain_profile_ttl(&env, &client.address, &issuer);
    let err = client
        .try_batch_revoke(&vec![&env, issuer.clone(), unknown])
        .unwrap_err()
        .unwrap();
    assert_eq!(err, RegistryError::NotFound.into());

    let ttl_after: u32 = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Profile(issuer))
    });
    assert_eq!(ttl_after, ttl_before);
}

#[test]
#[should_panic]
fn batch_revoke_rejects_non_admin_auth() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let contract_id = env.register(RegistryContract, (&admin,));
    let client = RegistryContractClient::new(&env, &contract_id);

    let issuer = Address::generate(&env);
    env.mock_all_auths();
    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);

    let non_admin = Address::generate(&env);
    let batch = vec![&env, issuer.clone()];
    env.mock_auths(&[MockAuth {
        address: &non_admin,
        invoke: &MockAuthInvoke {
            contract: &contract_id,
            fn_name: "batch_revoke",
            args: (batch.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.batch_revoke(&batch);
}

#[test]
fn batch_revoke_rejects_paused_and_frozen_without_mutating_storage() {
    let (env, admin, client) = setup();
    let guardian = Address::generate(&env);
    client.set_guardian(&guardian);

    let issuer = Address::generate(&env);
    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);

    client.pause();
    assert!(client
        .try_batch_revoke(&vec![&env, issuer.clone()])
        .is_err());
    assert!(client.is_verified(&issuer));
    client.unpause();

    client.freeze_admin();
    assert_eq!(
        client.try_batch_revoke(&vec![&env, issuer.clone()]),
        Err(Ok(RegistryError::AdminFrozen.into()))
    );
    assert!(client.is_verified(&issuer));
    assert_eq!(count_events(&env, "address_revoked"), 0);
}

#[test]
fn batch_revoke_extends_ttl_for_already_revoked_and_newly_revoked() {
    let (env, admin, client) = setup();
    let a = Address::generate(&env);
    let b = Address::generate(&env);
    client.register_issuer(&a, &map![&env]);
    client.register_buyer(&b, &map![&env]);
    client.verify_profile(&admin, &a, &true);
    client.verify_profile(&admin, &b, &true);
    client.revoke(&a);

    let ttl_a_before = drain_profile_ttl(&env, &client.address, &a);
    let ttl_b_before: u32 = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Profile(b.clone()))
    });
    assert!(ttl_b_before < TTL_THRESHOLD);

    let already = client.batch_revoke(&vec![&env, a.clone(), b.clone()]);
    assert_eq!(already, vec![&env, a.clone()]);

    let (ttl_a_after, ttl_b_after) = env.as_contract(&client.address, || {
        (
            env.storage().persistent().get_ttl(&DataKey::Profile(a)),
            env.storage().persistent().get_ttl(&DataKey::Profile(b)),
        )
    });
    assert!(ttl_a_after > ttl_a_before && ttl_a_after >= TTL_EXTEND_TO - 1000);
    assert!(ttl_b_after > ttl_b_before && ttl_b_after >= TTL_EXTEND_TO - 1000);
}

// ---------------------------------------------------------------------------
// #1255: is_verified_for_role
// ---------------------------------------------------------------------------

#[test]
fn is_verified_for_role_handles_both_roles_and_every_lifecycle_state() {
    let (env, admin, client) = setup();
    let issuer = Address::generate(&env);
    let buyer = Address::generate(&env);
    let missing = Address::generate(&env);

    // Unregistered
    assert!(!client.is_verified(&missing));
    assert!(!client.is_verified_for_role(&missing, &Role::Issuer));
    assert!(!client.is_verified_for_role(&missing, &Role::Buyer));

    // Pending
    client.register_issuer(&issuer, &map![&env]);
    client.register_buyer(&buyer, &map![&env]);
    assert!(!client.is_verified(&issuer));
    assert!(!client.is_verified_for_role(&issuer, &Role::Issuer));
    assert!(!client.is_verified_for_role(&issuer, &Role::Buyer));
    assert!(!client.is_verified(&buyer));
    assert!(!client.is_verified_for_role(&buyer, &Role::Buyer));
    assert!(!client.is_verified_for_role(&buyer, &Role::Issuer));

    // Verified
    client.verify_profile(&admin, &issuer, &true);
    client.verify_profile(&admin, &buyer, &true);
    assert!(client.is_verified(&issuer));
    assert!(client.is_verified_for_role(&issuer, &Role::Issuer));
    assert!(!client.is_verified_for_role(&issuer, &Role::Buyer));
    assert!(client.is_verified(&buyer));
    assert!(client.is_verified_for_role(&buyer, &Role::Buyer));
    assert!(!client.is_verified_for_role(&buyer, &Role::Issuer));

    // Revoked
    client.revoke(&issuer);
    client.revoke(&buyer);
    assert!(!client.is_verified(&issuer));
    assert!(!client.is_verified_for_role(&issuer, &Role::Issuer));
    assert!(!client.is_verified_for_role(&issuer, &Role::Buyer));
    assert!(!client.is_verified(&buyer));
    assert!(!client.is_verified_for_role(&buyer, &Role::Buyer));
    assert!(!client.is_verified_for_role(&buyer, &Role::Issuer));

    // Reinstated
    client.reinstate(&issuer);
    client.reinstate(&buyer);
    assert!(client.is_verified_for_role(&issuer, &Role::Issuer));
    assert!(!client.is_verified_for_role(&issuer, &Role::Buyer));
    assert!(client.is_verified_for_role(&buyer, &Role::Buyer));
    assert!(!client.is_verified_for_role(&buyer, &Role::Issuer));
}

#[test]
fn is_verified_for_role_requires_no_auth_works_when_paused_and_guards_revoked_bit() {
    let (env, admin, client) = setup();
    let issuer = Address::generate(&env);
    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);
    client.pause();

    env.set_auths(&[]);
    assert!(client.is_verified_for_role(&issuer, &Role::Issuer));
    assert!(!client.is_verified_for_role(&issuer, &Role::Buyer));

    // Even if a profile had both verified and revoked bits set, revoked wins.
    env.as_contract(&client.address, || {
        let key = DataKey::Profile(issuer.clone());
        let mut p: Profile = env.storage().persistent().get(&key).unwrap();
        p.packed_flags |= 4; // set revoked bit while verified bit stays set
        env.storage().persistent().set(&key, &p);
    });
    assert!(!client.is_verified_for_role(&issuer, &Role::Issuer));
}

#[test]
fn is_verified_for_role_missing_does_not_create_storage_and_existing_extends_ttl() {
    let (env, admin, client) = setup();
    let missing = Address::generate(&env);
    assert!(!client.is_verified_for_role(&missing, &Role::Issuer));
    env.as_contract(&client.address, || {
        assert!(!env
            .storage()
            .persistent()
            .has(&DataKey::Profile(missing.clone())));
    });

    let issuer = Address::generate(&env);
    client.register_issuer(&issuer, &map![&env]);
    client.verify_profile(&admin, &issuer, &true);
    let ttl_before = drain_profile_ttl(&env, &client.address, &issuer);

    assert!(client.is_verified_for_role(&issuer, &Role::Issuer));
    let ttl_after: u32 = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Profile(issuer.clone()))
    });
    assert!(ttl_after > ttl_before && ttl_after >= TTL_EXTEND_TO - 1000);
    assert_eq!(client.get_profile_version(&issuer), 2);
}

// ---------------------------------------------------------------------------
// #1256: get_metadata
// ---------------------------------------------------------------------------

#[test]
fn get_metadata_returns_value_and_none_for_missing_key() {
    let (env, _admin, client) = setup();
    let issuer = Address::generate(&env);
    client.register_issuer(
        &issuer,
        &map![
            &env,
            (
                String::from_str(&env, "name"),
                String::from_str(&env, "Acme Corp")
            ),
            (
                String::from_str(&env, "country"),
                String::from_str(&env, "NG")
            ),
        ],
    );

    assert_eq!(
        client.get_metadata(&issuer, &String::from_str(&env, "name")),
        Some(String::from_str(&env, "Acme Corp"))
    );
    assert_eq!(
        client.get_metadata(&issuer, &String::from_str(&env, "country")),
        Some(String::from_str(&env, "NG"))
    );
    assert_eq!(
        client.get_metadata(&issuer, &String::from_str(&env, "missing_key")),
        None
    );

    // Works under AllowlistV1 policy too for already-stored keys.
    client.set_metadata_key_policy(&MetadataKeyPolicy::AllowlistV1);
    assert_eq!(
        client.get_metadata(&issuer, &String::from_str(&env, "name")),
        Some(String::from_str(&env, "Acme Corp"))
    );
    assert_eq!(
        client.get_metadata(&issuer, &String::from_str(&env, "custom_absent")),
        None
    );
}

#[test]
fn get_metadata_large_profile_map() {
    let (env, _admin, client) = setup();
    let buyer = Address::generate(&env);
    let mut large_map: Map<String, String> = Map::new(&env);
    for i in 0..20u32 {
        let k = std::format!("key_{i:02}");
        let v = std::format!("val_{i:02}_payload");
        large_map.set(String::from_str(&env, &k), String::from_str(&env, &v));
    }
    client.register_buyer(&buyer, &large_map);
    assert_eq!(client.get_metadata_key_count(&buyer), 20);

    assert_eq!(
        client.get_metadata(&buyer, &String::from_str(&env, "key_00")),
        Some(String::from_str(&env, "val_00_payload"))
    );
    assert_eq!(
        client.get_metadata(&buyer, &String::from_str(&env, "key_10")),
        Some(String::from_str(&env, "val_10_payload"))
    );
    assert_eq!(
        client.get_metadata(&buyer, &String::from_str(&env, "key_19")),
        Some(String::from_str(&env, "val_19_payload"))
    );
    assert_eq!(
        client.get_metadata(&buyer, &String::from_str(&env, "key_20")),
        None
    );
}

#[test]
fn get_metadata_missing_profile_and_invalid_key_do_not_mutate_storage_or_ttl() {
    let (env, _admin, client) = setup();
    let unknown = Address::generate(&env);
    let issuer = Address::generate(&env);
    client.register_issuer(&issuer, &meta(&env, "name", "Acme"));

    let profile_ttl_before = drain_profile_ttl(&env, &client.address, &issuer);
    let instance_ttl_before: u32 =
        env.as_contract(&client.address, || env.storage().instance().get_ttl());

    // Missing profile -> typed RegistryError::NotFound
    let err = client
        .try_get_metadata(&unknown, &String::from_str(&env, "name"))
        .unwrap_err()
        .unwrap();
    assert_eq!(err, RegistryError::NotFound.into());

    // Empty key -> typed RegistryError::InvalidMetadata
    let err = client
        .try_get_metadata(&issuer, &String::from_str(&env, ""))
        .unwrap_err()
        .unwrap();
    assert_eq!(err, RegistryError::InvalidMetadata.into());

    // Oversized key (65 bytes) -> typed RegistryError::InvalidMetadata
    let oversized = String::from_str(&env, &"k".repeat(65));
    let err = client
        .try_get_metadata(&issuer, &oversized)
        .unwrap_err()
        .unwrap();
    assert_eq!(err, RegistryError::InvalidMetadata.into());

    let (profile_ttl_after, instance_ttl_after, unknown_exists) =
        env.as_contract(&client.address, || {
            (
                env.storage()
                    .persistent()
                    .get_ttl(&DataKey::Profile(issuer.clone())),
                env.storage().instance().get_ttl(),
                env.storage()
                    .persistent()
                    .has(&DataKey::Profile(unknown.clone())),
            )
        });
    assert_eq!(profile_ttl_after, profile_ttl_before);
    assert_eq!(instance_ttl_after, instance_ttl_before);
    assert!(!unknown_exists);
}

#[test]
fn get_metadata_extends_ttl_and_requires_no_auth() {
    let (env, _admin, client) = setup();
    let issuer = Address::generate(&env);
    client.register_issuer(&issuer, &meta(&env, "name", "Acme"));

    let profile_ttl_before = drain_profile_ttl(&env, &client.address, &issuer);
    let instance_ttl_before: u32 =
        env.as_contract(&client.address, || env.storage().instance().get_ttl());
    assert!(instance_ttl_before < TTL_THRESHOLD);

    env.set_auths(&[]);
    let val = client.get_metadata(&issuer, &String::from_str(&env, "missing"));
    assert_eq!(val, None);

    let (profile_ttl_after, instance_ttl_after) = env.as_contract(&client.address, || {
        (
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Profile(issuer.clone())),
            env.storage().instance().get_ttl(),
        )
    });
    assert!(profile_ttl_after > profile_ttl_before && profile_ttl_after >= TTL_EXTEND_TO - 1000);
    assert!(instance_ttl_after > instance_ttl_before && instance_ttl_after >= TTL_EXTEND_TO - 1000);
    assert_eq!(client.get_profile_version(&issuer), 1);
}

// ---------------------------------------------------------------------------
// #1257: batch_verify_profiles
// ---------------------------------------------------------------------------

#[test]
fn batch_verify_profiles_returns_outcomes_and_emits_single_verify_events() {
    let (env, admin, client) = setup();
    let pending_issuer = Address::generate(&env);
    let pending_buyer = Address::generate(&env);
    let already_verified = Address::generate(&env);
    let revoked_buyer = Address::generate(&env);
    let unknown = Address::generate(&env);

    env.ledger().set_timestamp(100);
    client.register_issuer(&pending_issuer, &map![&env]);
    client.register_buyer(&pending_buyer, &map![&env]);
    client.register_issuer(&already_verified, &map![&env]);
    client.register_buyer(&revoked_buyer, &map![&env]);

    client.verify_profile(&admin, &already_verified, &true);
    client.verify_profile(&admin, &revoked_buyer, &true);
    client.revoke(&revoked_buyer);

    let already_version_before = client.get_profile_version(&already_verified);
    let revoked_version_before = client.get_profile_version(&revoked_buyer);

    env.ledger().set_timestamp(777);
    let outcomes = client.batch_verify_profiles(&vec![
        &env,
        pending_issuer.clone(),
        already_verified.clone(),
        revoked_buyer.clone(),
        unknown.clone(),
        pending_buyer.clone(),
    ]);

    // Emitted events match single verification (only for the 2 transitioned profiles).
    let verified_events = events_with_topic(&env, "profile_verified");
    assert_eq!(
        verified_events,
        std::vec![pending_issuer.clone(), pending_buyer.clone()]
    );
    for event in env.events().all().iter() {
        let topics: Vec<Val> = event.1.clone();
        let sym: Result<Symbol, _> = topics.get(0).unwrap().try_into_val(&env);
        if sym == Ok(Symbol::new(&env, "profile_verified")) {
            let verified_flag: bool = event.2.try_into_val(&env).unwrap();
            assert!(verified_flag);
        }
    }
    assert_eq!(count_events(&env, "profile_version"), 2);

    assert_eq!(
        outcomes,
        vec![
            &env,
            BatchVerifyOutcome {
                address: pending_issuer.clone(),
                status: BatchVerifyStatus::Verified,
            },
            BatchVerifyOutcome {
                address: already_verified.clone(),
                status: BatchVerifyStatus::AlreadyVerified,
            },
            BatchVerifyOutcome {
                address: revoked_buyer.clone(),
                status: BatchVerifyStatus::Revoked,
            },
            BatchVerifyOutcome {
                address: unknown.clone(),
                status: BatchVerifyStatus::NotFound,
            },
            BatchVerifyOutcome {
                address: pending_buyer.clone(),
                status: BatchVerifyStatus::Verified,
            },
        ]
    );

    // Pending profiles became Verified with single-verification timestamps & versions.
    for addr in [&pending_issuer, &pending_buyer] {
        assert!(client.is_verified(addr));
        assert_eq!(client.get_verified_since(addr), Some(777));
        assert_eq!(client.get_verification_changed_at(addr), Some(777));
        assert_eq!(client.get_profile_version(addr), 2);
    }
    assert!(client.is_verified_for_role(&pending_issuer, &Role::Issuer));
    assert!(client.is_verified_for_role(&pending_buyer, &Role::Buyer));

    // AlreadyVerified and Revoked profiles were left untouched.
    assert!(client.is_verified(&already_verified));
    assert_eq!(client.get_verified_since(&already_verified), Some(100));
    assert_eq!(
        client.get_profile_version(&already_verified),
        already_version_before
    );
    assert_eq!(
        client.get_verification_status(&revoked_buyer),
        VerificationStatus::Revoked
    );
    assert_eq!(
        client.get_profile_version(&revoked_buyer),
        revoked_version_before
    );
    assert!(!client.has_profile(&unknown));
}

#[test]
fn batch_verify_profiles_rejects_duplicate_input_without_mutating_storage() {
    let (env, _admin, client) = setup();
    let pending_a = Address::generate(&env);
    let pending_b = Address::generate(&env);
    client.register_issuer(&pending_a, &map![&env]);
    client.register_buyer(&pending_b, &map![&env]);

    let ttl_a_before = drain_profile_ttl(&env, &client.address, &pending_a);

    let err = client
        .try_batch_verify_profiles(&vec![
            &env,
            pending_a.clone(),
            pending_b.clone(),
            pending_a.clone(),
        ])
        .unwrap_err()
        .unwrap();
    assert_eq!(err, RegistryError::DuplicateAddress.into());

    let ttl_a_after: u32 = env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .get_ttl(&DataKey::Profile(pending_a.clone()))
    });
    assert_eq!(ttl_a_after, ttl_a_before);
    assert_eq!(
        client.get_verification_status(&pending_a),
        VerificationStatus::Pending
    );
    assert_eq!(
        client.get_verification_status(&pending_b),
        VerificationStatus::Pending
    );
    assert_eq!(client.get_profile_version(&pending_a), 1);
    assert_eq!(client.get_profile_version(&pending_b), 1);
    assert_eq!(client.get_verified_since(&pending_a), None);
    assert_eq!(count_events(&env, "profile_verified"), 0);
}

#[test]
fn batch_verify_profiles_empty_and_size_boundaries() {
    let (env, _admin, client) = setup();
    let empty = client.batch_verify_profiles(&Vec::new(&env));
    assert_eq!(empty.len(), 0);
    assert_eq!(count_events(&env, "profile_verified"), 0);

    let mut fifty = Vec::new(&env);
    for _ in 0..50 {
        let addr = Address::generate(&env);
        client.register_issuer(&addr, &map![&env]);
        fifty.push_back(addr);
    }
    let outcomes = client.batch_verify_profiles(&fifty);
    assert_eq!(outcomes.len(), 50);
    assert!(outcomes
        .iter()
        .all(|o| o.status == BatchVerifyStatus::Verified));
    assert_eq!(count_events(&env, "profile_verified"), 50);

    let extra = Address::generate(&env);
    client.register_issuer(&extra, &map![&env]);
    let mut fifty_one = fifty.clone();
    fifty_one.push_back(extra.clone());
    let err = client
        .try_batch_verify_profiles(&fifty_one)
        .unwrap_err()
        .unwrap();
    assert_eq!(err, RegistryError::BatchSizeExceeded.into());
    assert!(!client.is_verified(&extra));
    assert_eq!(count_events(&env, "profile_verified"), 0);
}

#[test]
#[should_panic]
fn batch_verify_profiles_rejects_verifier_and_non_admin_auth() {
    let env = Env::default();
    let admin = Address::generate(&env);
    let contract_id = env.register(RegistryContract, (&admin,));
    let client = RegistryContractClient::new(&env, &contract_id);

    let verifier = Address::generate(&env);
    let issuer = Address::generate(&env);
    env.mock_all_auths();
    client.set_verifier(&verifier);
    client.register_issuer(&issuer, &map![&env]);

    let batch = vec![&env, issuer.clone()];
    env.mock_auths(&[MockAuth {
        address: &verifier,
        invoke: &MockAuthInvoke {
            contract: &contract_id,
            fn_name: "batch_verify_profiles",
            args: (batch.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.batch_verify_profiles(&batch);
}

#[test]
fn batch_verify_profiles_rejects_paused_and_frozen_without_mutating_storage() {
    let (env, _admin, client) = setup();
    let guardian = Address::generate(&env);
    client.set_guardian(&guardian);

    let issuer = Address::generate(&env);
    client.register_issuer(&issuer, &map![&env]);

    client.pause();
    assert!(client
        .try_batch_verify_profiles(&vec![&env, issuer.clone()])
        .is_err());
    assert!(!client.is_verified(&issuer));
    client.unpause();

    client.freeze_admin();
    assert_eq!(
        client.try_batch_verify_profiles(&vec![&env, issuer.clone()]),
        Err(Ok(RegistryError::AdminFrozen.into()))
    );
    assert!(!client.is_verified(&issuer));
    assert_eq!(count_events(&env, "profile_verified"), 0);
}

#[test]
fn batch_verify_profiles_extends_ttls() {
    let (env, admin, client) = setup();
    let pending = Address::generate(&env);
    let already = Address::generate(&env);
    let revoked = Address::generate(&env);

    client.register_issuer(&pending, &map![&env]);
    client.register_issuer(&already, &map![&env]);
    client.register_buyer(&revoked, &map![&env]);
    client.verify_profile(&admin, &already, &true);
    client.revoke(&revoked);

    let ttl_pending_before = drain_profile_ttl(&env, &client.address, &pending);
    let (ttl_already_before, ttl_revoked_before) = env.as_contract(&client.address, || {
        (
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Profile(already.clone())),
            env.storage()
                .persistent()
                .get_ttl(&DataKey::Profile(revoked.clone())),
        )
    });
    assert!(ttl_already_before < TTL_THRESHOLD);
    assert!(ttl_revoked_before < TTL_THRESHOLD);

    client.batch_verify_profiles(&vec![
        &env,
        pending.clone(),
        already.clone(),
        revoked.clone(),
    ]);

    let (ttl_pending_after, ttl_already_after, ttl_revoked_after) =
        env.as_contract(&client.address, || {
            (
                env.storage()
                    .persistent()
                    .get_ttl(&DataKey::Profile(pending)),
                env.storage()
                    .persistent()
                    .get_ttl(&DataKey::Profile(already)),
                env.storage()
                    .persistent()
                    .get_ttl(&DataKey::Profile(revoked)),
            )
        });
    assert!(ttl_pending_after > ttl_pending_before && ttl_pending_after >= TTL_EXTEND_TO - 1000);
    assert!(ttl_already_after > ttl_already_before && ttl_already_after >= TTL_EXTEND_TO - 1000);
    assert!(ttl_revoked_after > ttl_revoked_before && ttl_revoked_after >= TTL_EXTEND_TO - 1000);
}
