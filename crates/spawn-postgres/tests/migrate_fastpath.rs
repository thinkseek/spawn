//! Integration tests for the lock-free schema fingerprint migration fast-path.
//!
//! Proves against live PostgreSQL that:
//! 1. First `migrate()` runs DDL and records `spawn_schema_state`.
//! 2. Second `migrate()` on a fresh connection takes the fast-path with ZERO L0
//!    advisory lock (`1399957400`) and ZERO `AccessExclusiveLock` on hot tables
//!    (`spawn_events`, `spawn_session_state`), succeeding in <100ms even while
//!    another session holds `AccessShareLock` + shared L0 lock.
//! 3. Mutating the stored fingerprint (simulating an upgrade) forces the full
//!    migration slow-path to run and restores the current fingerprint.
//! 4. Dropping a concurrent index fails closed off the fast-path and rebuilds it.

use std::time::{Duration, Instant};

use postgres::{Client, NoTls};
use spawn_postgres::testing::TestDatabase;
use spawn_postgres::{ConnectOptions, PostgresStore};

fn assert_upgrade_and_index_repair(url: &str, admin: &mut Client, original_fp: &str) {
    admin
        .batch_execute(
            "update spawn_schema_state set fingerprint = 'stale-old-version', applied_at_ms = 1 where id = 1; \
             alter table spawn_session_state drop column executions;",
        )
        .expect("simulate stale fingerprint and older table shape");

    PostgresStore::connect_with_options(url, &ConnectOptions::default())
        .expect("upgrade connect")
        .migrate()
        .expect("slow-path upgrade migrate");

    let upgraded = admin
        .query_one(
            "select fingerprint, applied_at_ms from spawn_schema_state where id = 1",
            &[],
        )
        .expect("read upgraded fingerprint");
    let upgraded_fp: String = upgraded.get(0);
    let upgraded_at: i64 = upgraded.get(1);
    assert_eq!(
        upgraded_fp.split_once(":login:").map(|(sql, _)| sql),
        original_fp.split_once(":login:").map(|(sql, _)| sql),
        "SQL fingerprint prefix restored after upgrade"
    );
    assert!(upgraded_at > 1);
    // Subsequent migrate hits the fast-path again without rewriting applied_at_ms.
    PostgresStore::connect_with_options(url, &ConnectOptions::default())
        .expect("post-upgrade connect")
        .migrate()
        .expect("post-upgrade fast-path migrate");
    let post_upgrade_at: i64 = admin
        .query_one(
            "select applied_at_ms from spawn_schema_state where id = 1",
            &[],
        )
        .expect("read post-upgrade timestamp")
        .get(0);
    assert_eq!(post_upgrade_at, upgraded_at);
    let has_executions: bool = admin
        .query_one(
            "select exists (select 1 from information_schema.columns \
              where table_schema = current_schema() \
                and table_name = 'spawn_session_state' \
                and column_name = 'executions')",
            &[],
        )
        .expect("check restored column")
        .get(0);
    assert!(has_executions, "slow-path DDL restored dropped column");

    admin
        .batch_execute("drop index spawn_events_node;")
        .expect("drop concurrent index");
    PostgresStore::connect_with_options(url, &ConnectOptions::default())
        .expect("rebuild index connect")
        .migrate()
        .expect("migrate rebuilds missing concurrent index");
    let index_valid: bool = admin
        .query_one(
            "select coalesce((select i.indisvalid from pg_index i \
               join pg_class c on c.oid = i.indexrelid \
               join pg_namespace n on n.oid = c.relnamespace \
              where n.nspname = current_schema() and c.relname = 'spawn_events_node'), false)",
            &[],
        )
        .expect("check rebuilt index")
        .get(0);
    assert!(index_valid, "missing concurrent index must be rebuilt");
}

#[test]
fn migrate_fastpath_skips_l0_lock_and_ddl_and_reruns_on_fingerprint_drift() {
    let db = TestDatabase::new("migrate_fp");
    let url = db.url();

    // 1. First `migrate()` runs full DDL and records `spawn_schema_state`.
    PostgresStore::connect_with_options(url, &ConnectOptions::default())
        .expect("first connect")
        .migrate()
        .expect("first migrate");

    let mut admin = Client::connect(url, NoTls).expect("admin connect");
    let row = admin
        .query_one(
            "select fingerprint, applied_at_ms from spawn_schema_state where id = 1",
            &[],
        )
        .expect("spawn_schema_state row recorded by first migrate");
    let original_fp: String = row.get(0);
    let original_at: i64 = row.get(1);
    assert!(original_fp.contains(":login:"), "got {original_fp}");
    assert!(original_at > 0);

    // 2. Hold `AccessShareLock` on hot tables + shared L0 migration lock
    //    (`1399957400`) + database migration lock (`1399957406`) on another
    //    connection. Previously `migrate()` would block/deadlock or fail
    //    `lock_timeout`; with the fast-path it must succeed in <100ms.
    let mut blocker = Client::connect(url, NoTls).expect("blocker connect");
    let mut tx = blocker.transaction().expect("begin blocker tx");
    tx.batch_execute(
        "select spawn_lock_migrate_shared(); \
         select pg_advisory_xact_lock(1399957406); \
         select count(*) from spawn_events; \
         select count(*) from spawn_session_state;",
    )
    .expect("acquire shared L0 + DB advisory lock + hot-table AccessShareLock");

    let fresh = PostgresStore::connect_with_options(url, &ConnectOptions::default())
        .expect("fresh connect");
    let started = Instant::now();
    fresh
        .migrate()
        .expect("fast-path migrate must succeed while shared L0 and hot-table locks are held");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "fast-path migrate took {elapsed:?} (expected <100ms)"
    );
    tx.rollback().expect("release blocker locks");

    let after_fast_at: i64 = admin
        .query_one(
            "select applied_at_ms from spawn_schema_state where id = 1",
            &[],
        )
        .expect("read timestamp after fast-path")
        .get(0);
    assert_eq!(after_fast_at, original_at);

    // 3 & 4. Stale fingerprint upgrade + missing concurrent index repair.
    assert_upgrade_and_index_repair(url, &mut admin, &original_fp);
}

#[test]
fn concurrent_cold_migrates_deduplicate_via_double_checked_locking() {
    let db = TestDatabase::new("migrate_fp_burst");
    let url = db.url().to_string();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let url = url.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                let store = PostgresStore::connect_with_options(&url, &ConnectOptions::default())
                    .expect("burst connect");
                barrier.wait();
                store.migrate().expect("burst migrate");
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("burst thread");
    }
    let mut admin = Client::connect(&url, NoTls).expect("admin");
    let count: i64 = admin
        .query_one("select count(*) from spawn_schema_state", &[])
        .expect("count rows")
        .get(0);
    assert_eq!(count, 1);
}
