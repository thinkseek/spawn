//! Coordination records of every shape through the SQL boundary, on a real
//! PostgreSQL (`SPAWN_TEST_DATABASE_URL`): a contract, decisions and sealed
//! handoffs holding every escape serde writes, characters past ASCII, sets
//! to sort and every enum variant are each taken by SQL's canonical rebuild
//! exactly as `Canonical` encodes them (the digests SQL records are
//! `Canonical`'s), and read back through the strict
//! `control_record_stream(true)` as the records written.

use std::collections::BTreeSet;

use serde_json::json;
use spawn_core::control::{ControlRecord, ReportBody};
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::coord::{
    Blocker, Canonical, DecisionRecord, Failure, HandoffPacket, Invariant, NonEmpty, Outcome,
    RepoPath, Sha256, Subject, Supersedes, TaskContract, Text,
};
use spawn_postgres::PostgresStore;

mod common;
use common::coord::{PACKET, contract, lease};
use common::{admin, store};

/// Prose with every escape serde writes (a quote, a backslash, a newline, a
/// tab) and characters of two, three and four bytes.
const PROSE: &str = "Say \"hi\" \\ then\n\ttab: é, 中文, 🚀";

fn path(path: &str) -> RepoPath {
    RepoPath::new(path).expect("a path")
}

fn text<const N: usize>(text: &str) -> Text<N> {
    Text::new(text).expect("a text")
}

/// One blocker of every kind, the lease's paths given unsorted.
fn blockers() -> Vec<Blocker> {
    let paths: BTreeSet<RepoPath> = ["src/é.rs", "Z/a", "src/a.rs"].map(path).into();
    vec![
        Blocker::Decision {
            question: text(PROSE),
        },
        Blocker::Lease {
            paths: NonEmpty::new(paths).expect("paths"),
        },
        Blocker::Dependency { task: 611 },
        Blocker::Environment {
            what: text("no GPU"),
        },
    ]
}

/// A contract with every invariant (two protected lists to sort), every
/// acceptance, leases to sort (a path leased both ways) and prose to escape.
fn write_contract(store: &PostgresStore, mission: i64, task: i64) -> TaskContract {
    let leases = [
        lease("src/é/", Exclusive),
        lease("src/a.rs", Shared),
        lease("src/a.rs", Exclusive),
        lease("Z/", Shared),
        lease("a b.rs", Exclusive),
    ];
    let mut written = contract(task, mission, "/tmp/spawn-coord-repo", 1, &leases);
    written.goal = text(PROSE);
    written.non_goals.push(text("no \"schema\" change: ü"));
    written
        .invariants
        .insert(Invariant::ProtectedPathsUntouched {
            list: Sha256::of(b"another list"),
        });
    assert_eq!(written.invariants.len(), 6, "every invariant, one twice");
    assert_eq!(written.acceptance.len(), 4, "every acceptance");
    store.task_contract(&written).expect("the contract");
    written
}

/// Decisions about each subject, superseding nothing and one decision.
fn write_decisions(store: &PostgresStore, mission: i64, task: i64) -> Vec<DecisionRecord> {
    let about_mission = DecisionRecord {
        about: Subject::Mission { id: mission },
        text: text(PROSE),
        supersedes: Supersedes::Nothing {},
    };
    let about_task = DecisionRecord {
        about: Subject::Task { id: task },
        text: text("Drop it: 中文"),
        supersedes: Supersedes::Decision {
            digest: about_mission.digest().expect("a digest"),
        },
    };
    let about_fleet = DecisionRecord {
        about: Subject::Fleet {},
        text: text("One host.\tTab."),
        supersedes: Supersedes::Nothing {},
    };
    let written = vec![about_mission, about_task, about_fleet];
    for decision in &written {
        store.decision_record(decision).expect("a decision");
    }
    written
}

/// A sealed report of each task, ending each way a turn ends, with prose
/// to escape, paths to sort and every blocker left open; the task of
/// `contracted` sealed under it, as `spawn_task_reported` requires.
fn write_reports(
    store: &PostgresStore,
    tasks: &[i64],
    contracted: &TaskContract,
) -> Vec<HandoffPacket> {
    let outcomes = [
        Outcome::Done {},
        Outcome::Blocked {
            on: NonEmpty::new(blockers()).expect("blockers"),
        },
        Outcome::Failed {
            failure: Failure::Infeasible { why: text(PROSE) },
        },
        Outcome::Failed {
            failure: Failure::Budget {},
        },
        Outcome::Failed {
            failure: Failure::Engine {
                error: text("exit 101"),
            },
        },
    ];
    assert_eq!(outcomes.len(), tasks.len());
    let written: Vec<HandoffPacket> = tasks
        .iter()
        .zip(outcomes)
        .map(|(task, outcome)| {
            let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
            packet.task = *task;
            packet.outcome = outcome;
            packet.summary = text(&format!("{PROSE} ({task})"));
            packet
                .touched
                .extend(["src/é/x.rs", "Z/b", "a b/c"].map(path));
            packet.open = blockers();
            if *task == contracted.task {
                packet.contract = contracted.digest().expect("a digest");
            }
            packet
        })
        .collect();
    for packet in &written {
        store.task_delivered(packet.task, 1).expect("deliver");
        assert!(
            store
                .task_reported_handoff(packet)
                .expect("a sealed report")
        );
    }
    written
}

#[test]
fn records_of_every_shape_pass_sql_and_the_strict_stream_alike() {
    let (store, schema) = store("coord_golden");
    let m = store
        .mission_add("golden", &json!(["/tmp/spawn-coord-repo"]), "human")
        .expect("a mission");
    let tasks: Vec<i64> = (0..5)
        .map(|n| {
            store
                .task_assign(m, "ephemeral", "w", &format!("t{n}"), "default")
                .expect("a task")
        })
        .collect();
    let contract = write_contract(&store, m, tasks[0]);
    let decisions = write_decisions(&store, m, tasks[0]);
    let packets = write_reports(&store, &tasks, &contract);

    let mut client = admin(&schema);
    let digest: String = client
        .query_one(
            "select digest from coord_contracts where task = $1",
            &[&tasks[0]],
        )
        .expect("the contract")
        .get(0);
    assert_eq!(digest, contract.digest().expect("a digest").to_string());
    let recorded: Vec<String> = client
        .query("select digest from coord_decisions order by event", &[])
        .expect("the decisions")
        .iter()
        .map(|row| row.get(0))
        .collect();
    let computed: Vec<String> = decisions
        .iter()
        .map(|decision| decision.digest().expect("a digest").to_string())
        .collect();
    assert_eq!(recorded, computed);

    let (records, meta) = store.control_record_stream(true).expect("a strict stream");
    assert_eq!(meta["warnings"], json!(0));
    let (mut contracts, mut read_decisions, mut handoffs) = (Vec::new(), Vec::new(), Vec::new());
    for (_, _, record) in &records {
        match record {
            ControlRecord::TaskContracted(read) => contracts.push(read.contract.clone()),
            ControlRecord::DecisionRecorded(read) => read_decisions.push(read.decision.clone()),
            ControlRecord::TaskReported(read) => match read.body().expect("a body") {
                ReportBody::Packet { handoff, .. } => handoffs.push(handoff.clone()),
                ReportBody::Prose => panic!("a prose report: {read:?}"),
            },
            _ => {}
        }
    }
    assert_eq!(contracts, [contract]);
    assert_eq!(read_decisions, decisions);
    assert_eq!(handoffs, packets);
}
