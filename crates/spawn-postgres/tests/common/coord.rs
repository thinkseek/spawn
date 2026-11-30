//! Coordination records for the database tests, built from the golden
//! `spawn-context-v1` vectors (`crates/spawn-core/testdata/context-v1/`)
//! and rebound to a case's own tasks and missions.

use postgres::Client;
use spawn_core::coord::{
    Canonical, FileLockLease, HandoffPacket, LeaseMode, LeasePath, RepoPath, TaskContract, Text,
};
use spawn_postgres::PostgresStore;

const CONTRACT: &[u8] = include_bytes!("../../../spawn-core/testdata/context-v1/task-contract.ctx");

/// The golden handoff packet (task 612).
pub const PACKET: &[u8] =
    include_bytes!("../../../spawn-core/testdata/context-v1/handoff-packet.ctx");

/// A lease of `path` held `mode`: a directory when `path` ends in `/`,
/// else a file.
pub fn lease(path: &str, mode: LeaseMode) -> FileLockLease {
    let (root, dir) = path
        .strip_suffix('/')
        .map_or((path, false), |root| (root, true));
    let root = RepoPath::new(root).expect("a lease path");
    FileLockLease {
        path: if dir {
            LeasePath::Dir(root)
        } else {
            LeasePath::File(root)
        },
        mode,
    }
}

/// The golden contract, rebound: revision `revision` of `task`'s contract
/// in `mission`, on `source`, holding `leases`.
pub fn contract(
    task: i64,
    mission: i64,
    source: &str,
    revision: u32,
    leases: &[FileLockLease],
) -> TaskContract {
    let mut contract = TaskContract::decode(CONTRACT).expect("the golden contract");
    contract.task = task;
    contract.mission = mission;
    contract.revision = revision;
    contract.source = Text::new(source).expect("a source");
    contract.leases = leases.iter().cloned().collect();
    contract
}

/// The golden packet, rebound: task `task`'s handoff sealed under `under`.
pub fn sealed(task: i64, under: &TaskContract) -> HandoffPacket {
    let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
    packet.task = task;
    packet.contract = under.digest().expect("a digest");
    packet
}

/// Report the delivered `task` as its worker's turn would: a handoff
/// sealed under its latest contract, or prose when it has none (a task
/// with a contract is never reported by prose). Whether it was taken.
pub fn report(store: &PostgresStore, task: i64) -> bool {
    match store.task_contract_held(task).expect("its contract") {
        Some(held) => store
            .task_reported_handoff(&sealed(task, &held.contract))
            .expect("a sealed report"),
        None => store.task_reported(task, "done").expect("a report"),
    }
}

/// `record`'s canonical text, as the SQL writers take it.
pub fn text<R: Canonical>(record: &R) -> String {
    String::from_utf8(record.encode().expect("encodes")).expect("UTF-8")
}

/// `spawn_task_contract` on `client`, past the store's checks.
pub fn contract_on(client: &mut Client, contract: &TaskContract) -> Result<i64, postgres::Error> {
    client
        .query_one("select spawn_task_contract($1)", &[&text(contract)])
        .map(|row| row.get(0))
}

/// A refusal's SQLSTATE and message.
pub fn refusal(error: &postgres::Error) -> (String, String) {
    let db = error.as_db_error().expect("a refusal of the database");
    (db.code().code().to_string(), db.message().to_string())
}
