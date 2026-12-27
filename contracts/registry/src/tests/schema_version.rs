//! Tests for the profile schema version marker (#1121).

extern crate std;

use crate::{
    DataKey, Profile, RegistryContract, RegistryContractClient, RegistryError, Role,
    PROFILE_SCHEMA_VERSION_V1, TTL_EXTEND_TO, TTL_THRESHOLD,
};
use soroban_sdk::{
    map,
    testutils::{
        storage::Persistent as _,
        Address as _, Ledger,
    },
    vec, Address, Env, Map, String,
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

// ------------------------------------------------------------ successful path

#[test]
fn registration_paths_stamp_schema_version_v1() {
    let (env, _admin, client) = setup();

    let issuer = Address::generate(&env);
    let buyer = Address::generate(&env);
    let batch_issuer = Address::generate(&env);
    let batch_buyer = Address::generate(&env);

    client.register_issuer(&issuer, &meta(&env, "name", "Issuer"));
    client.register_buyer(&buyer, &meta(&env, "name", "Buyer"));
    client.batch_register_issuers(&vec![&env, (batch_issuer.clone(), map![&env])]);
    client.batch_register_buyers(&vec![&env, (batch_buyer.clone(), map![&env])]);

    for address in [&issuer, &buyer, &batch_issuer, &batch_buyer] {
        assert_eq!(
            client.get_profile_schema_version(address),
            PROFILE_SCHEMA_VERSION_V1
        );
        env.as_contract(&client.address, || {
            assert_eq!(
                env.storage()
                    .persistent()
                    .get::<_, u32>(&DataKey::ProfileSchemaVersion(address.clone())),
                Some(PROFILE_SCHEMA_VERSION_V1)
            );
        });
    }
}

#[test]
fn schema_version_is_stable_across_reads_and_metadata_updates() {
    let (env, _admin, client) = setup();
    let issuer = Address::generate(&env);

    client.register_issuer(&issuer, &meta(&env, "name", "Before"));
    assert_eq!(
        client.get_profile_schema_version(&issuer),
        PROFILE_SCHEMA_VERSION_V1
    );

    // Re-reading is idempotent and returns the same version.
    assert_eq!(
        client.get_profile_schema_version(&issuer),
        PROFILE_SCHEMA_VERSION_V1
    );

    // Updating metadata keeps the profile on schema v1.
    client.update_profile(&issuer, &meta(&env, "name", "After"));
    assert_eq!(
        client.get_profile_schema_version(&issuer),
        PROFILE_SCHEMA_VERSION_V1
    );
}

// ------------------------------------------------------ mixed-version reads

#[test]
fn legacy_record_without_marker_defaults_to_v1() {
    let (env, _admin, client) = setup();
    let legacy = Address::generate(&env);

    // Simulate a record written before the marker existed: a Profile entry
    // with no ProfileSchemaVersion entry.
    env.as_contract(&client.address, || {
        let key = DataKey::Profile(legacy.clone());
        let profile = Profile::new(Role::Issuer, false, 1_000, meta(&env, "name", "Legacy"));
        env.storage().persistent().set(&key, &profile);
        env.storage()
            .persistent()
            .extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
        assert!(!env
            .storage()
            .persistent()
            .has(&DataKey::ProfileSchemaVersion(legacy.clone())));
    });

    assert_eq!(client.get_profile_schema_version(&legacy), 1);
    assert_eq!(client.get_role(&legacy), Role::Issuer);
    // Read does not write a marker for the legacy record.
    env.as_contract(&client.address, || {
        assert!(!env
            .storage()
            .persistent()
            .has(&DataKey::ProfileSchemaVersion(legacy.clone())));
    });
}

#[test]
fn mixed_version_records_read_back_independently() {
    let (env, _admin, client) = setup();
    let legacy = Address::generate(&env);
    let current = Address::generate(&env);
    let future = Address::generate(&env);

    client.register_issuer(&current, &map![&env]);

    env.as_contract(&client.address, || {
        let legacy_key = DataKey::Profile(legacy.clone());
        let legacy_profile = Profile::new(Role::Issuer, false, 1_000, map![&env]);
        env.storage().persistent().set(&legacy_key, &legacy_profile);
        env.storage()
            .persistent()
            .extend_ttl(&legacy_key, TTL_THRESHOLD, TTL_EXTEND_TO);

        // A profile written by a hypothetical newer schema (v2) carries an
        // explicit marker; readers must return it verbatim.
        let future_key = DataKey::Profile(future.clone());
        let future_profile = Profile::new(Role::Buyer, false, 2_000, map![&env]);
        env.storage().persistent().set(&future_key, &future_profile);
        env.storage()
            .persistent()
            .extend_ttl(&future_key, TTL_THRESHOLD, TTL_EXTEND_TO);
        let marker_key = DataKey::ProfileSchemaVersion(future.clone());
        env.storage().persistent().set(&marker_key, &2u32);
        env.storage()
            .persistent()
            .extend_ttl(&marker_key, TTL_THRESHOLD, TTL_EXTEND_TO);
    });

    // Mixed reads in a single registry: v1 default, stored v1, stored v2.
    let versions = vec![
        &env,
        (legacy.clone(), client.get_profile_schema_version(&legacy)),
        (current.clone(), client.get_profile_schema_version(&current)),
        (future.clone(), client.get_profile_schema_version(&future)),
    ];
    assert_eq!(versions.get(0).unwrap().1, 1);
    assert_eq!(versions.get(1).unwrap().1, 1);
    assert_eq!(versions.get(2).unwrap().1, 2);

    // Stored profile decoding is unchanged for every version.
    assert_eq!(client.get_role(&legacy), Role::Issuer);
    assert_eq!(client.get_role(&current), Role::Issuer);
    assert_eq!(client.get_role(&future), Role::Buyer);
}

// ------------------------------------------------------- rejection / boundary

#[test]
fn schema_version_rejects_unregistered_address() {
    let (env, _admin, client) = setup();
    let unknown = Address::generate(&env);
    assert_eq!(
        client.try_get_profile_schema_version(&unknown),
        Err(Ok(RegistryError::NotFound.into()))
    );
}

#[test]
fn schema_version_rejects_uninitialized_contract() {
    let (env, _admin, client) = setup();
    let issuer = Address::generate(&env);
    client.register_issuer(&issuer, &map![&env]);
    // Drop the stored admin to simulate an uninitialized contract state.
    env.as_contract(&client.address, || {
        env.storage().instance().remove(&DataKey::Admin);
    });
    assert_eq!(
        client.try_get_profile_schema_version(&issuer),
        Err(Ok(RegistryError::NotInitialized.into()))
    );
}

#[test]
fn withdraw_removes_marker_and_reregistration_stamps_v1() {
    let (env, _admin, client) = setup();
    let issuer = Address::generate(&env);

    client.register_issuer(&issuer, &map![&env]);
    assert_eq!(client.get_profile_schema_version(&issuer), 1);

    client.withdraw_registration(&issuer, &0);
    env.as_contract(&client.address, || {
        assert!(!env
            .storage()
            .persistent()
            .has(&DataKey::ProfileSchemaVersion(issuer.clone())));
    });

    // Registering again writes a fresh v1 marker.
    client.register_buyer(&issuer, &map![&env]);
    assert_eq!(
        client.get_profile_schema_version(&issuer),
        PROFILE_SCHEMA_VERSION_V1
    );
    assert_eq!(client.get_profile_version(&issuer), 1);
}

#[test]
fn schema_version_read_extends_profile_and_marker_ttl() {
    let (env, _admin, client) = setup();
    let issuer = Address::generate(&env);
    client.register_issuer(&issuer, &map![&env]);

    // Advance the ledger so the stored TTLs drop below the threshold.
    env.ledger().set_sequence_number(1);
    let profile_key = DataKey::Profile(issuer.clone());
    let marker_key = DataKey::ProfileSchemaVersion(issuer.clone());
    let ttl_before = env.as_contract(&client.address, || {
        let profile_ttl = env.storage().persistent().get_ttl(&profile_key);
        let marker_ttl = env.storage().persistent().get_ttl(&marker_key);
        (profile_ttl, marker_ttl)
    });
    assert!(ttl_before.0 > 0);
    assert!(ttl_before.1 > 0);

    assert_eq!(client.get_profile_schema_version(&issuer), 1);

    let ttl_after = env.as_contract(&client.address, || {
        (
            env.storage().persistent().get_ttl(&profile_key),
            env.storage().persistent().get_ttl(&marker_key),
        )
    });
    assert!(ttl_after.0 >= ttl_before.0);
    assert!(ttl_after.1 >= ttl_before.1);
    assert!(ttl_after.0 >= TTL_EXTEND_TO - 10);
    assert!(ttl_after.1 >= TTL_EXTEND_TO - 10);
}
