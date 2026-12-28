//! Regression: parallel ephemeral schema migrations and teardown must never
//! raise PostgreSQL catalog `XX000` "could not open relation with OID" errors.
//!
//! `pg_indexes`/`pg_get_indexdef` and unguarded `pg_get_expr` scans used to
//! deparse matching indexes across every schema before filtering to
//! `current_schema()`, racing sibling tests' concurrent `drop schema ... cascade`.
//! Migrators below re-migrate their own schemas while churners continuously
//! create, lock, and drop sibling schemas whose partial indexes reuse the
//! migration's target index names. The catalog bloat schema keeps the planner
//! on the same-named-index scan path that hit the race in CI.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use postgres::{Client, NoTls};
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::test_connect_options;

mod common;
use common::{Schema, schema_url, url};

/// Kept small: each full schema migration holds hundreds of DDL locks, so
/// more concurrent migrators would exhaust `max_locks_per_transaction`.
const MIGRATORS: usize = 4;
const MIGRATOR_CYCLES: usize = 2;
const CHURNERS: usize = 16;
const BLOAT_TABLES: usize = 3000;

fn describe(error: &postgres::Error) -> String {
    error.as_db_error().map_or_else(
        || error.to_string(),
        |db| format!("{}: {}", db.code().code(), db.message()),
    )
}

/// Drops the catalog bloat schema on scope exit (including unwind).
struct Bloat {
    url: String,
    name: String,
}

impl Drop for Bloat {
    fn drop(&mut self) {
        if let Ok(mut client) = Client::connect(&self.url, NoTls) {
            let _ = client.batch_execute(&format!("drop schema if exists {} cascade", self.name));
        }
    }
}

fn create_bloat() -> Bloat {
    let name = format!("spawn_test_oid_bloat_{}", std::process::id());
    let mut client = Client::connect(&url(), NoTls).expect("bloat admin connection");
    client
        .batch_execute(&format!(
            "create schema {name}; \
             do $$ declare i int; begin \
               for i in 1..{BLOAT_TABLES} loop \
                 execute format('create table {name}.t_%s (id int)', i); \
               end loop; \
             end $$;"
        ))
        .expect("create catalog bloat tables");
    let _ = client.batch_execute("analyze pg_catalog.pg_class; analyze pg_catalog.pg_index;");
    Bloat { url: url(), name }
}

#[test]
fn concurrent_schema_migrate_and_drop_cascade_never_raises_oid_errors() {
    let bloat = create_bloat();
    let barrier = Arc::new(Barrier::new(MIGRATORS + CHURNERS));
    let stop = Arc::new(AtomicBool::new(false));
    let remaining = Arc::new(AtomicUsize::new(MIGRATORS));
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut handles = Vec::with_capacity(MIGRATORS + CHURNERS);
    for worker in 0..MIGRATORS {
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        let remaining = Arc::clone(&remaining);
        let failures = Arc::clone(&failures);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for cycle in 0..MIGRATOR_CYCLES {
                let schema = Schema::new(&format!("oid_migrate_{worker}_{cycle}"));
                let migrated = PostgresStore::connect_with_options(
                    &schema_url(&schema),
                    &test_connect_options(),
                )
                .and_then(|store| {
                    // First migration creates the schema; the re-migration
                    // exercises the guarded index/definition checks.
                    store.migrate()?;
                    store.migrate().map(|()| store)
                });
                if let Err(error) = migrated {
                    let detail = format!("migrator {worker} cycle {cycle}: {error}");
                    failures.lock().expect("failures").push(detail);
                }
                drop(schema);
            }
            if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                stop.store(true, Ordering::SeqCst);
            }
        }));
    }
    for worker in 0..CHURNERS {
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        let failures = Arc::clone(&failures);
        handles.push(std::thread::spawn(move || {
            let mut client = Client::connect(&url(), NoTls).expect("churn admin connection");
            barrier.wait();
            let mut cycle = 0usize;
            // Cover the full migration window, with a small floor per churner so
            // the threads overlap even when migrations finish very quickly.
            while cycle < 4 || !stop.load(Ordering::SeqCst) {
                let schema = Schema::new(&format!("oid_churn_{worker}_{cycle}"));
                let setup = format!(
                    "create schema {schema}; \
                     set search_path to {schema}; \
                     create table t1 (id int, s text); \
                     create table t2 (id int, s text); \
                     create unique index spawn_automation_runs_event_dedup \
                         on t1 (id) where s is not null; \
                     create index spawn_events_agent_name \
                         on t1 (id) where s is not null; \
                     create index spawn_commands_open \
                         on t2 (id) where s is not null; \
                     create index spawn_commands_open_shard \
                         on t2 (id) where s is not null and id > 0;"
                );
                if let Err(error) = client.batch_execute(&setup) {
                    let detail = format!("churner {worker} cycle {cycle}: {}", describe(&error));
                    failures.lock().expect("failures").push(detail);
                }
                // Keep the DROP transaction open so its AccessExclusive locks are
                // held while migrations evaluate catalog definitions on sibling
                // schemas. This is the window that raised XX000.
                let teardown =
                    format!("begin; drop schema {schema} cascade; select pg_sleep(0.05); commit;");
                if let Err(error) = client.batch_execute(&teardown) {
                    let detail = format!("churner {worker} cycle {cycle}: {}", describe(&error));
                    failures.lock().expect("failures").push(detail);
                    let _ = client.batch_execute("rollback");
                }
                // Guard `Drop` sees the schema already gone and becomes a no-op.
                drop(schema);
                cycle += 1;
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread");
    }
    let failures = failures.lock().expect("failures").clone();
    assert!(
        failures.is_empty(),
        "parallel schema migrations failed ({}): {}",
        failures.len(),
        failures.join("; ")
    );
    drop(bloat);
}
