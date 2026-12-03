//! Two real `spawn loop`-shaped processes over one scope (`loop_fence.rs`):
//! A leads and writes through a runtime connection of its own, fenced at
//! its epoch; A's lock session is then terminated while that connection
//! lives on (a lost connection, an administrator's kill); B takes the lock
//! and leads. From B's epoch on, A writes nothing: every write A tries is
//! refused as fenced, and no row of A's lies after B's first record.
//!
//! Each process is this test binary run again with a role
//! (`SPAWN_LOOP_FENCE_ROLE`); they talk through files in a directory of the
//! test's own. A real database is required (`SPAWN_TEST_DATABASE_URL`).

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use postgres::Client;
use spawn_core::port::{BridgeShard, StoreError};
use spawn_postgres::testing::test_connect_options;
use spawn_postgres::{Lead, LoopFence, LoopScope, PostgresStore};

mod common;
use common::{admin, child_var, store, url};

const ROLE: &str = "SPAWN_LOOP_FENCE_ROLE";
const SCHEMA: &str = "SPAWN_LOOP_FENCE_SCHEMA";
const DIR: &str = "SPAWN_LOOP_FENCE_DIR";
const WITHIN: Duration = Duration::from_secs(20);

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn child_store(schema: &str) -> PostgresStore {
    PostgresStore::connect_in_schema_with_options(&url(), schema, &test_connect_options())
        .expect("a store in the test's schema")
}

fn scope(store: &PostgresStore) -> LoopScope {
    store
        .loop_scope(BridgeShard::All)
        .expect("resolve")
        .expect("spawn_events resolves")
}

fn write(store: &PostgresStore, writer: &str) -> Result<i64, StoreError> {
    store.host_record(&serde_json::json!({
        "type": "host.storage",
        "archive_bytes": 0, "archive_files": 0, "projects_bytes": 0, "projects_files": 0,
        "writer": writer,
    }))
}

fn append(path: &Path, line: &str) {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open the log");
    writeln!(file, "{line}").expect("write the log");
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WITHIN;
    while !ready() {
        assert!(Instant::now() < deadline, "{what} within {WITHIN:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The child half: `a` leads, then writes through its fenced runtime
/// connection every 20 ms, logging each outcome, until told to stop; `b`
/// leads once A's lock session is gone, records one marker on its own lock
/// session, says its epoch and the marker's id, and waits to be stopped.
/// Normal test runs have no role and do nothing.
#[test]
fn loop_fence_child() {
    let Some(role) = child_var(ROLE) else {
        return;
    };
    let schema = child_var(SCHEMA).expect("the schema");
    let dir = PathBuf::from(child_var(DIR).expect("the directory"));
    let lock = child_store(&schema);
    let scope = scope(&lock);
    let deadline = Instant::now() + WITHIN;
    let fence = loop {
        if let Lead::Leader(fence) = lock.loop_lead(&scope).expect("the try") {
            break fence;
        }
        assert!(Instant::now() < deadline, "{role} leads within {WITHIN:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let stop = dir.join("stop");
    if role == "a" {
        let runtime = child_store(&schema)
            .fenced(&fence)
            .expect("fence the runtime connection");
        append(&dir.join("a.lead"), &fence.epoch().to_string());
        let log = dir.join("a.log");
        while !stop.exists() {
            let line = match write(&runtime, "A") {
                Ok(id) => format!("ok {id}"),
                Err(StoreError::Fenced(_)) => "fenced".to_string(),
                Err(error) => format!("error {error}"),
            };
            append(&log, &line);
            std::thread::sleep(Duration::from_millis(20));
        }
    } else {
        let marker = write(&lock, "B").expect("the new leader records");
        append(&dir.join("b.lead"), &format!("{} {marker}", fence.epoch()));
        while !stop.exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn spawn_child(role: &str, schema: &str, dir: &Path) -> KillOnDrop {
    KillOnDrop(
        Command::new(std::env::current_exe().expect("the test executable"))
            .args(["loop_fence_child", "--exact", "--nocapture"])
            .env(ROLE, role)
            .env(SCHEMA, schema)
            .env(DIR, dir)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn the child loop"),
    )
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn lock_holder(client: &mut Client, scope: &LoopScope) -> Option<i32> {
    client
        .query_opt(
            "select l.pid from pg_locks l
              where l.locktype = 'advisory' and l.granted
                and l.database = (select oid from pg_database where datname = current_database())
                and l.classid = 1399957339::oid and l.objid = hashtext($1)::oid
                and l.objsubid = 2",
            &[&scope.key()],
        )
        .expect("the lock's holder")
        .map(|row| row.get(0))
}

#[test]
fn a_loop_whose_lock_session_died_writes_nothing_once_its_successor_leads() {
    let (parent, schema) = store("loop_fence_two");
    let scope = scope(&parent);
    let dir = std::env::temp_dir().join(format!("spawn-loop-fence-{}", schema.name()));
    std::fs::create_dir_all(&dir).expect("the test's directory");
    let mut client = admin(&schema);
    let mut a = spawn_child("a", &schema, &dir);
    let log = dir.join("a.log");
    wait_for("A writes as the leader", || {
        read(&log)
            .lines()
            .filter(|line| line.starts_with("ok "))
            .count()
            >= 3
    });
    let a_epoch: i64 = read(&dir.join("a.lead")).trim().parse().expect("A's epoch");
    // A's lock session dies; its runtime connection lives on.
    let pid = lock_holder(&mut client, &scope).expect("A holds the lock");
    client
        .execute("select pg_terminate_backend($1)", &[&pid])
        .expect("terminate A's lock session");
    wait_for("A's lock session to leave the server", || {
        client
            .query_opt("select 1 from pg_stat_activity where pid = $1", &[&pid])
            .expect("pg_stat_activity")
            .is_none()
    });
    let mut b = spawn_child("b", &schema, &dir);
    wait_for("B leads", || !read(&dir.join("b.lead")).is_empty());
    let b_lead = read(&dir.join("b.lead"));
    let (b_epoch, marker) = b_lead.trim().split_once(' ').expect("B's epoch and marker");
    let (b_epoch, marker): (i64, i64) = (
        b_epoch.parse().expect("B's epoch"),
        marker.parse().expect("B's marker"),
    );
    assert_eq!(b_epoch, a_epoch + 1, "B's lead moved the epoch past A's");
    let fenced_before = read(&log).lines().filter(|line| *line == "fenced").count();
    wait_for("A to try and be refused a few times after B led", || {
        read(&log).lines().filter(|line| *line == "fenced").count() >= fenced_before + 5
    });
    std::fs::write(dir.join("stop"), "").expect("stop the children");
    for (name, child) in [("A", &mut a), ("B", &mut b)] {
        let status = child.0.wait().expect("the child ends");
        assert!(status.success(), "{name} ended well: {status}");
    }
    let lines: Vec<String> = read(&log).lines().map(str::to_string).collect();
    let errors: Vec<&String> = lines
        .iter()
        .filter(|line| line.starts_with("error"))
        .collect();
    assert!(
        errors.is_empty(),
        "only refusals, never another error: {errors:?}"
    );
    let ok_ids: Vec<i64> = lines
        .iter()
        .filter_map(|line| line.strip_prefix("ok "))
        .map(|id| id.parse().expect("an id"))
        .collect();
    let first_fenced = lines.iter().position(|line| line == "fenced");
    let last_ok = lines.iter().rposition(|line| line.starts_with("ok "));
    assert!(
        first_fenced.is_some_and(|fenced| last_ok.is_none_or(|ok| ok < fenced)),
        "once refused, A never wrote again: {lines:?}"
    );
    let a_rows: Vec<i64> = client
        .query(
            "select id from spawn_events
              where kind -> 'detail' -> 'record' ->> 'writer' = 'A' order by id",
            &[],
        )
        .expect("A's rows")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        a_rows, ok_ids,
        "every row of A's is one it was told it wrote"
    );
    assert!(
        a_rows.iter().all(|id| *id < marker),
        "no row of A's after B's first record ({marker}): {a_rows:?}"
    );
    drop((a, b));
    std::fs::remove_dir_all(&dir).expect("remove the test's directory");
}

/// A stale explicit transaction holding `FOR SHARE` on the fence row (a
/// retired term whose stop timed out) must not hang a promotion forever:
/// the claim hits the bounded `lock_timeout` (SQLSTATE 55P03) after ~2 s,
/// rolls back, releases the session-scoped advisory lock its try took, and
/// a fresh claim succeeds once the stale transaction finishes.
#[test]
fn a_claim_behind_a_stale_for_share_tx_times_out_unlocks_and_reclaims() {
    let (_base, schema) = store("loop_fence_claim_timeout");
    // The contender is a second migrating store: connecting through
    // `connect_in_schema_with_options` takes the database-wide migration
    // lock. Build it BEFORE opening the stale `FOR SHARE` transaction below.
    // Under parallel test load the old order could form a circular wait: a
    // sibling case's `CREATE INDEX CONCURRENTLY` migration waited on this
    // stale transaction's virtualxid while this contender queued for that
    // migration's lock (only the 10-minute lock timeout broke it). Migrating
    // the contender first leaves no migration pending while the stale tx is
    // held, so the bounded 2 s claim timeout runs as designed.
    let contender = child_store(&schema);
    let scope = scope(&contender);
    let key = scope.key();

    let mut observer = admin(&schema);
    observer
        .execute(
            &format!(
                "insert into \"{}\".spawn_loop_fences (scope, epoch) values ($1, 1) \
                 on conflict (scope) do nothing",
                schema.name()
            ),
            &[&key],
        )
        .expect("seed the fence row at epoch 1");

    // The stale writer's open transaction: it holds a row share lock but no
    // advisory leader lock.
    let mut blocker = admin(&schema);
    let mut stale_tx = blocker.transaction().expect("open the stale transaction");
    stale_tx
        .execute(
            &format!(
                "select epoch from \"{}\".spawn_loop_fences where scope = $1 for share",
                schema.name()
            ),
            &[&key],
        )
        .expect("the stale transaction holds FOR SHARE");

    let started = Instant::now();
    let result = contender.loop_lead(&scope);
    let elapsed = started.elapsed();
    let error = result.expect_err("the claim times out behind the stale row lock");
    let rendered = error.to_string();
    assert!(
        rendered.contains("55P03"),
        "the lock timeout reaches the caller typed with its SQLSTATE: {rendered}"
    );
    assert!(
        elapsed >= Duration::from_millis(1900),
        "the claim waited for the 2000 ms lock_timeout, got {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "the bounded claim returned promptly instead of hanging: {elapsed:?}"
    );
    assert!(
        lock_holder(&mut observer, &scope).is_none(),
        "the failed try released its session advisory lock after rollback"
    );

    // The retired transaction finishes; the same contender claims and moves
    // the seeded epoch 1 to 2.
    stale_tx.rollback().expect("the stale transaction ends");
    let fence = match contender
        .loop_lead(&scope)
        .expect("the reclaim succeeds once the row lock is gone")
    {
        Lead::Leader(fence) => fence,
        Lead::Standby => panic!("the reclaim acquires the leader lock"),
    };
    assert_eq!(fence.scope(), key);
    assert_eq!(fence.epoch(), 2, "the upsert bumps the seeded epoch");
    assert!(
        lock_holder(&mut observer, &scope).is_some(),
        "the reclaimed leader holds the advisory lock"
    );
}

/// A fenced store that reconnects puts its term fence back on the fresh
/// session, so the trigger guard is neither lost nor stale: writes at the
/// remembered epoch pass, and a successor's epoch move is still refused.
#[test]
fn reconnecting_a_fenced_store_reapplies_its_fence() {
    let (store, schema) = store("loop_fence_reconnect");
    let scope = scope(&store);
    let key = scope.key();
    let fence = LoopFence::new(key.clone(), 42);

    let mut admin_client = admin(&schema);
    admin_client
        .execute(
            &format!(
                "insert into \"{}\".spawn_loop_fences (scope, epoch) values ($1, 42)",
                schema.name()
            ),
            &[&key],
        )
        .expect("seed the fence row at the term's epoch");

    let fenced = store
        .fenced(&fence)
        .expect("the store carries the term fence");
    assert_eq!(
        fenced
            .carried_fence()
            .expect("read the carried fence")
            .as_deref(),
        Some(fence.to_string().as_str())
    );
    write(&fenced, "before-reconnect").expect("the matching fence writes");

    fenced.reconnect().expect("reconnect the fenced store");
    assert_eq!(
        fenced
            .carried_fence()
            .expect("read the fence after reconnect")
            .as_deref(),
        Some(fence.to_string().as_str()),
        "the fresh session re-applies the remembered fence"
    );
    write(&fenced, "after-reconnect").expect("the re-applied fence still matches the row epoch");

    // A successor moves the epoch; the reconnected session's old fence must
    // still be enforced by the trigger through the re-applied GUC.
    admin_client
        .execute(
            &format!(
                "update \"{}\".spawn_loop_fences set epoch = 43 where scope = $1",
                schema.name()
            ),
            &[&key],
        )
        .expect("a successor moves the epoch");
    match write(&fenced, "stale-after-reconnect") {
        Err(StoreError::Fenced(_)) => {}
        other => panic!("the reconnected stale fence is refused as fenced: {other:?}"),
    }
}
