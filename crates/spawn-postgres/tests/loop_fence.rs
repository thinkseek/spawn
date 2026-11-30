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
use spawn_postgres::{Lead, LoopScope, PostgresStore};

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
            .fenced(fence.clone())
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
