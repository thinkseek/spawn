//! PostgreSQL contract tests for persistent device tokens (`spawn_device_tokens`),
//! verifying privilege separation (no restricted login selects raw hashes, on
//! the first apply of the schema or on a later one), verification, the
//! last-seen throttle (one verification after another, and several at once),
//! listing, renaming, and idempotent revocation.

use postgres::error::SqlState;
use spawn_postgres::{
    ConnectOptions, CreateDeviceTokenParams, DeviceTokenError, DeviceTokenRole, PostgresStore,
    role_url_with_passfile,
};

mod common;
use common::{admin, as_login, schema_url, store};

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

    // A management call by `spawn_reader` and a verification by `spawn_supervisor` fail closed.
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

/// The SQLSTATE of reading the hashes as the restricted login `base`.
fn select_hashes_as(schema: &str, base: &str) -> Option<SqlState> {
    as_login(schema, base)
        .query("select token_hash from spawn_device_tokens", &[])
        .err()
        .and_then(|error| error.code().cloned())
}

/// The reader's `grant select on all tables` (schema.sql) runs on every
/// apply. The table is made after it, so a first apply never grants it; a
/// second one would, were it not revoked again each time. Every start
/// applies the schema, so the second apply is the one an install lives in.
#[test]
fn no_login_selects_the_hashes_after_the_schema_is_applied_again() {
    let (owner, schema) = store("device_tokens_reapply");
    let human = login_store(&schema, "spawn_human");
    let hash_hex = "b".repeat(64);
    human
        .human_create_device_token(&CreateDeviceTokenParams {
            id: "dev_00000000000000b1",
            label: "Reapply",
            role: DeviceTokenRole::Viewer,
            token_hash: &hash_hex,
            user_agent: None,
        })
        .expect("create device token");

    for apply in 1..=3 {
        for base in ["spawn_reader", "spawn_supervisor", "spawn_human"] {
            assert_eq!(
                select_hashes_as(&schema, base),
                Some(SqlState::INSUFFICIENT_PRIVILEGE),
                "{base} selects token_hash after apply {apply}"
            );
        }
        let granted: Vec<String> = admin(&schema)
            .query(
                "select a.grantee::regrole::text || ' ' || a.privilege_type
                   from pg_class c cross join lateral aclexplode(c.relacl) a
                  where c.oid = 'spawn_device_tokens'::regclass and a.grantee <> c.relowner",
                &[],
            )
            .expect("the table's grants")
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert!(
            granted.is_empty(),
            "granted on the table after apply {apply}: {granted:?}"
        );
        // The reader still verifies through its function after every apply.
        let reader = login_store(&schema, "spawn_reader");
        assert!(
            reader
                .verify_device_token(&hash_hex)
                .expect("verify")
                .is_some(),
            "the reader verifies after apply {apply}"
        );
        owner.migrate().expect("apply the schema again");
    }
}

/// Verifying writes `last_seen_at_ms` at most once a minute for a device.
#[test]
fn verifying_moves_last_seen_at_most_once_a_minute() {
    let (_owner, schema) = store("device_tokens_last_seen");
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");
    let hash_hex = "c".repeat(64);
    let created = human
        .human_create_device_token(&CreateDeviceTokenParams {
            id: "dev_00000000000000c1",
            label: "Throttle",
            role: DeviceTokenRole::Operator,
            token_hash: &hash_hex,
            user_agent: None,
        })
        .expect("create device token");
    let stored = |schema: &str| -> i64 {
        admin(schema)
            .query_one(
                "select last_seen_at_ms from spawn_device_tokens where id = $1",
                &[&"dev_00000000000000c1"],
            )
            .expect("the row")
            .get(0)
    };

    // Seen less than a minute ago: verified, the row untouched.
    let mut owner = admin(&schema);
    owner
        .execute(
            "update spawn_device_tokens set last_seen_at_ms = last_seen_at_ms - 30000
              where id = $1",
            &[&created.id],
        )
        .expect("age the row under a minute");
    let recent = stored(&schema);
    let verified = reader
        .verify_device_token(&hash_hex)
        .expect("verify")
        .expect("active");
    assert_eq!(verified.last_seen_at_ms, recent);
    assert_eq!(stored(&schema), recent, "no write within the minute");

    // Seen a minute ago or more: the one write, to now.
    owner
        .execute(
            "update spawn_device_tokens set last_seen_at_ms = last_seen_at_ms - 31000
              where id = $1",
            &[&created.id],
        )
        .expect("age the row past a minute");
    let stale = stored(&schema);
    let verified = reader
        .verify_device_token(&hash_hex)
        .expect("verify")
        .expect("active");
    assert!(verified.last_seen_at_ms >= stale + 60_000);
    assert_eq!(stored(&schema), verified.last_seen_at_ms);
}

/// Two verifications of one stale device at the same moment write once. The
/// first holds its write open; the second has read the stale row and waits
/// for that row; when the first commits, the second finds the row fresh and
/// writes nothing. Without the minute in the UPDATE itself it would write
/// again.
#[test]
fn verifications_racing_for_a_stale_device_write_last_seen_once() {
    let (_owner, schema) = store("device_tokens_last_seen_race");
    let human = login_store(&schema, "spawn_human");
    let hash_hex = "d".repeat(64);
    let created = human
        .human_create_device_token(&CreateDeviceTokenParams {
            id: "dev_00000000000000d1",
            label: "Race",
            role: DeviceTokenRole::Operator,
            token_hash: &hash_hex,
            user_agent: None,
        })
        .expect("create device token");
    let mut owner = admin(&schema);
    owner
        .execute(
            "update spawn_device_tokens set last_seen_at_ms = last_seen_at_ms - 120000
              where id = $1",
            &[&created.id],
        )
        .expect("age the row past a minute");
    let verify = "select (spawn_verify_device_token($1) ->> 'last_seen_at_ms')::bigint";

    let mut first = owner
        .transaction()
        .expect("the first verification's transaction");
    let first_seen: i64 = first
        .query_one(verify, &[&hash_hex])
        .expect("the first verification")
        .get(0);

    let mut second = as_login(&schema, "spawn_reader");
    let second_pid: i32 = second
        .query_one("select pg_backend_pid()", &[])
        .expect("the second connection's backend")
        .get(0);
    let second_hash = hash_hex.clone();
    let racing = std::thread::spawn(move || -> i64 {
        second
            .query_one(verify, &[&second_hash])
            .expect("the second verification")
            .get(0)
    });
    let mut watcher = admin(&schema);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let waiting: bool = watcher
            .query_one(
                "select exists (select from pg_locks where pid = $1 and not granted)",
                &[&second_pid],
            )
            .expect("the second verification's locks")
            .get(0);
        if waiting {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the second verification never waited for the first one's row"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    first.commit().expect("the first verification commits");
    let second_seen = racing.join().expect("the second verification's thread");

    let stored: i64 = watcher
        .query_one(
            "select last_seen_at_ms from spawn_device_tokens where id = $1",
            &[&created.id],
        )
        .expect("the row")
        .get(0);
    assert_eq!(stored, first_seen, "the first verification's write stands");
    assert!(
        second_seen <= first_seen,
        "the second verification wrote nothing and reports no later time"
    );
}
