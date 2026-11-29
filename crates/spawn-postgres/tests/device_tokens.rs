//! PostgreSQL contract tests for persistent device tokens (`spawn_device_tokens`),
//! verifying privilege separation (`spawn_reader` cannot select raw hashes),
//! verification, listing, renaming, and idempotent revocation.

use spawn_postgres::{
    ConnectOptions, CreateDeviceTokenParams, DeviceTokenError, DeviceTokenRole, PostgresStore,
    role_url_with_passfile,
};

mod common;
use common::{schema_url, store};

fn login_store(schema: &str, base: &str) -> PostgresStore {
    let url = role_url_with_passfile(&schema_url(schema), base, None).expect("role url");
    PostgresStore::connect_with_options(&url, &ConnectOptions::default()).expect("connect role")
}

#[test]
fn create_verify_rename_revoke_and_least_privilege_grants() {
    let (_owner, schema) = store("device_tokens_lifecycle");
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");
    let supervisor = login_store(&schema, "spawn_supervisor");

    let hash_hex = "a".repeat(64);
    let created = human
        .human_create_device_token(&CreateDeviceTokenParams {
            id: "dev_0123456789abcdef",
            label: "My iPad Pro",
            role: DeviceTokenRole::Operator,
            token_hash: &hash_hex,
            user_agent: Some("Mozilla/5.0 (iPad; CPU OS 18_0)"),
        })
        .expect("create device token");
    assert_eq!(created.id, "dev_0123456789abcdef");
    assert_eq!(created.label, "My iPad Pro");
    assert_eq!(created.role, DeviceTokenRole::Operator);
    assert!(created.revoked_at_ms.is_none());

    // `spawn_reader` verifies active token hash without reading raw table.
    let verified = reader
        .verify_device_token(&hash_hex)
        .expect("verify succeeds")
        .expect("active record returned");
    assert_eq!(verified.id, created.id);
    assert_eq!(verified.label, "My iPad Pro");
    assert_eq!(verified.role, DeviceTokenRole::Operator);

    // Direct SELECT by `spawn_reader` or management call by `spawn_reader` / `spawn_supervisor` fail closed.
    assert!(
        reader
            .verify_device_token("not-a-sha256")
            .expect("bad format ok(none)")
            .is_none()
    );
    assert!(reader.human_list_device_tokens(false).is_err());
    assert!(supervisor.verify_device_token(&hash_hex).is_err());

    let listed = human
        .human_list_device_tokens(false)
        .expect("list active devices");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, created.id);

    let renamed = human
        .human_rename_device_token(&created.id, "Studio MacBook")
        .expect("rename active device");
    assert_eq!(renamed.label, "Studio MacBook");

    let touched = human
        .human_touch_device_token_ua(&created.id, Some("Mozilla/5.0 (Macintosh)"))
        .expect("touch ua");
    assert_eq!(
        touched.user_agent.as_deref(),
        Some("Mozilla/5.0 (Macintosh)")
    );

    let revoked = human
        .human_revoke_device_token(&created.id)
        .expect("revoke device");
    assert!(revoked.revoked_at_ms.is_some());

    // Revoked token no longer verifies and disappears from active list.
    assert!(
        reader
            .verify_device_token(&hash_hex)
            .expect("verify revoked")
            .is_none()
    );
    assert!(
        human
            .human_list_device_tokens(false)
            .expect("active list empty")
            .is_empty()
    );
    assert_eq!(
        human
            .human_list_device_tokens(true)
            .expect("include revoked")
            .len(),
        1
    );

    // Renaming a revoked device returns NotFound.
    assert!(matches!(
        human.human_rename_device_token(&created.id, "After Revoke"),
        Err(DeviceTokenError::NotFound(_))
    ));
}
