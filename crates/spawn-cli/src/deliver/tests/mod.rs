#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::REPORT;
use super::cancel::Cancelled;
use super::mounts::Mounts;
use super::reports::{collect_reports, mark_delivery};
use super::rows::{Moved, TaskPlacement, TaskRow};
use super::waits::Waits;
use super::work::Work;
use crate::dispatch::{Facts, Order, Sent};
use serde_json::json;
use spawn_core::command::CommandAction;
use spawn_core::event::{ModelProfile, SessionSeq};
use spawn_core::mission::TaskState;
use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};

mod cancel;
mod context_files;
mod context_pack;
mod contracted_reports;
mod d6_tree;
mod digest;
mod engines;
mod hook_revivals;
mod invariants;
mod l1_mounts;
mod news_packet;
mod not_ready;
mod pause;
mod prompts;
mod reissue;
mod report_files;
mod report_turn;
mod restart;
mod retries;
mod rows;
mod seal;
mod seal_git;
mod start;
mod start_hook;
mod stops;
mod stub;
mod turn_end;
mod unfinished;

pub(super) fn task(id: i64, state: TaskState, kind: &str) -> TaskRow {
    TaskRow {
        id,
        mission_id: 1,
        kind: kind.to_string(),
        agent_id: "agent_resident_core".to_string(),
        session_id: "session_resident_core".to_string(),
        brief: format!("brief {id}"),
        state,
        revisions: 0,
        review_note: Some("tests fail".to_string()),
        mission_text: "Make ingest robust".to_string(),
        charter: Some("Owns spawn-core".to_string()),
        resident: Some("core".to_string()),
        gated: false,
        mission_state: "open".to_string(),
        mission_halted: false,
        model: ModelProfile::Default,
        reissue_of: None,
        reissued_attempts: None,
        reassign_of: None,
        reassign_from_session: None,
        reassigned_as: None,
        reassigned_to_session: None,
        restart: None,
        pin: crate::deliver::rows::TaskPin::Unpinned,
        preset_id: None,
        preset_engine: None,
        preset_model_label: None,
        contract: None,
        remote_job: None,
        reassign_from_job: None,
        placement: TaskPlacement::Local,
    }
}

pub(super) fn worker(live: bool, idle: bool) -> Facts {
    let mut observation = Observation::basic(
        if idle {
            SemanticState::Waiting
        } else {
            SemanticState::Working
        },
        None,
        SessionSeq(5),
        Confidence::new(0.9).expect("valid"),
        "jev",
    );
    if idle {
        observation.ambiguity = Some(Ambiguity::TurnStoppedIdle);
    }
    Facts {
        session_id: "session_resident_core".to_string(),
        agent_id: "agent_resident_core".to_string(),
        live,
        execution_id: Some("exec_3".to_string()),
        watch: crate::dispatch::BridgeWatch::Watched,
        end_cause: None,
        observation: Some(observation),
        observation_event_id: Some(9),
        observation_at_ms: Some(0),
        evidence_seq: Some(5),
        episode: Some(1),
        stops: Vec::new(),
        command_state: crate::dispatch::DispatchCommandState::Idle,
        dispatched: Vec::new(),
        told: std::collections::BTreeSet::new(),
        last_delivery: None,
        model: ModelProfile::Default,
        resumed_young: 0,
        failed_resume: None,
        turn_ended: idle,
        turn_seq: None,
        checkpoint: None,
        charter: None,
        jobs: Vec::new(),
        recovered: None,
        engine: None,
        model_label: None,
        last_liveness_recovery_ms: None,
    }
}

/// The orders of a pass at a time no retry is due yet.
pub(super) fn orders(work: &Work, rows: &[Facts]) -> Vec<Order> {
    crate::deliver::orders(work, rows, 0)
}

/// The dispatcher's command `key` into the worker, finished at
/// `finished`: succeeded, or failed with `error`.
pub(super) fn sent(id: i64, key: &str, finished: i64, error: Option<&str>) -> Sent {
    Sent {
        id: Some(id),
        key: key.to_string(),
        created_at_ms: finished - 1,
        finished_at_ms: Some(finished),
        succeeded: Some(error.is_none()),
        error: error.map(str::to_string),
    }
}

pub(super) fn work(tasks: Vec<TaskRow>) -> Work {
    Work {
        tasks,
        ..Work::default()
    }
}

/// The whole dispatcher pass for `work` and the resident's `facts`,
/// with an idle supervisor, at `now`.
pub(super) fn pass(work: &Work, facts: &Facts, now: i64) -> crate::dispatch::Plan {
    let mut supervisor = worker(true, true);
    supervisor.session_id = "session_supervisor".to_string();
    supervisor.agent_id = "agent_supervisor".to_string();
    crate::dispatch::decide_with(&[facts.clone(), supervisor], work, &[], true, now, "spawn")
}

/// The switch Stop `key` of the live worker, as `dispatch_facts` lists
/// it, failed at `finished`.
pub(super) fn failed_switch(key: &str, finished: i64) -> crate::dispatch::StopSent {
    crate::dispatch::StopSent {
        id: 10,
        key: key.to_string(),
        principal: "spawn-dispatch".to_string(),
        action: "stop".to_string(),
        created_at_ms: finished - 100,
        finished_at_ms: Some(finished),
        succeeded: Some(false),
        error: Some("terminate spawn-exec_3: kill-session refused".to_string()),
    }
}

/// A root with one worker's workspace in it, its report written, and
/// the delivery `deliver-4-0` to that worker marked.
pub(super) fn marked_workspace(name: &str) -> (std::path::PathBuf, std::path::PathBuf, Order) {
    let root = std::env::temp_dir().join(format!("spawn-report-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("agent_resident_core");
    std::fs::create_dir_all(workspace.join(".spawn")).expect("workspace");
    let order = Order {
        agent_id: "agent_resident_core".to_string(),
        session_id: "session_resident_core".to_string(),
        key: "deliver-4-0".to_string(),
        action: CommandAction::Stop {},
        task: Some(4),
    };
    mark_delivery(&bare(&root), &order).expect("marked");
    std::fs::write(workspace.join(REPORT), "## Outcome\ndone").expect("report");
    (root, workspace, order)
}

/// Resident `core`'s latest delivered task, 7, is cancelled.
pub(super) fn cancelled(told: bool) -> Cancelled {
    Cancelled {
        id: 7,
        mission_id: 1,
        agent_id: "agent_resident_core".to_string(),
        session_id: "session_resident_core".to_string(),
        start: Some("abc123".to_string()),
        set_aside: None,
        told,
        closed_by: Some("task.cancelled".to_string()),
        reason: None,
        yielded: false,
        yield_reason: None,
        reassigned_as: None,
        reassigned_to_session: None,
    }
}

/// A note about an unfinished report, attempt `key`, finished at
/// `finished`: typed, or refused with `error`.
pub(super) fn note_sent(key: &str, finished: i64, error: Option<&str>) -> Sent {
    sent(50, key, finished, error)
}

/// A schema of its own in the test database, dropped afterwards.
pub(super) struct Db {
    pub(super) store: std::sync::Arc<spawn_postgres::PostgresStore>,
    pub(super) url: String,
    pub(super) schema: spawn_postgres::testing::TestSchema,
}

impl Db {
    pub(super) fn new(case: &str) -> Self {
        // Dropped after the store (declared after it), when the test passes (P19).
        let schema = spawn_postgres::testing::TestSchema::new(case);
        let url = schema.url().to_string();
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        Self { store, url, schema }
    }

    pub(super) fn client(&self) -> postgres::Client {
        let mut client = postgres::Client::connect(&self.url, postgres::NoTls).expect("connection");
        client
            .batch_execute(&format!("set search_path to {}", self.schema))
            .expect("schema");
        client
    }

    /// The task's state and report.
    pub(super) fn task(&self, task: i64) -> (String, Option<String>) {
        let row = self
            .client()
            .query_one(
                "select state, report from mission_tasks where id = $1",
                &[&task],
            )
            .expect("the task");
        (row.get(0), row.get(1))
    }

    /// The dispatcher's notes into `session`: (id, key, text), oldest
    /// first.
    pub(super) fn notes(&self, session: &str) -> Vec<(i64, String, String)> {
        self.client()
            .query(
                "select id, idempotency_key, action ->> 'text' from spawn_commands
                      where session_id = $1 and principal = 'spawn-dispatch'
                        and action ->> 'type' = 'input' order by id",
                &[&session],
            )
            .expect("the notes")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    }

    /// The task's control records of `kind`, oldest first.
    pub(super) fn records(&self, task: i64, kind: &str) -> Vec<serde_json::Value> {
        self.client()
            .query(
                "select kind -> 'detail' -> 'record' from spawn_events
                      where session_id = 'session_control' and event_name = 'control.recorded'
                        and kind -> 'detail' -> 'record' ->> 'id' = $1::text
                        and kind -> 'detail' -> 'record' ->> 'type' = $2
                      order by session_seq",
                &[&task.to_string(), &kind],
            )
            .expect("the records")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }
}

/// The time of the passes below.
pub(super) const NOW: i64 = 10_000_000;

/// Create a minimal bare git repository with an initial commit on
/// `main` under `root` so delivery/report tests never depend on a
/// pre-existing `/tmp/source.git` on the host.
pub(super) fn temp_bare_source(root: &std::path::Path) -> std::path::PathBuf {
    let seed = root.join("seed");
    let source = root.join("source.git");
    let _ = std::fs::remove_dir_all(&seed);
    let _ = std::fs::remove_dir_all(&source);
    std::fs::create_dir_all(&seed).expect("seed dir");
    let seed_str = seed.to_string_lossy().to_string();
    let source_str = source.to_string_lossy().to_string();
    crate::sources::test_git(&["init", "-q", "--initial-branch=main", &seed_str])
        .expect("git init");
    std::fs::write(seed.join("README.md"), "fixture\n").expect("write fixture file");
    crate::sources::test_git(&["-C", &seed_str, "add", "."]).expect("git add");
    crate::sources::test_git(&[
        "-C",
        &seed_str,
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@localhost",
        "commit",
        "-q",
        "-m",
        "initial",
    ])
    .expect("git commit");
    crate::sources::test_git(&["clone", "-q", "--bare", &seed_str, &source_str])
        .expect("git clone bare");
    let _ = std::fs::remove_dir_all(&seed);
    source
}

/// A task of `db` delivered to an ephemeral worker whose turn ended at
/// its prompt (its report is due), with checkpoint `c1`: the task's row,
/// the worker's facts, and the root its workspace is under, with
/// `.spawn/` and no report yet.
pub(super) fn delivered_task(db: &Db, label: &str) -> (TaskRow, Facts, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "spawn-unfinished-{label}-{}-{}",
        std::process::id(),
        db.schema
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");
    let source = temp_bare_source(&root);
    let mission = db
        .store
        .mission_add("Payouts", &json!([source.to_string_lossy()]), "human")
        .expect("mission");
    let id = db
        .store
        .task_assign(mission, "ephemeral", label, "brief", "default")
        .expect("task");
    db.store.task_delivered(id, 1).expect("delivered");
    let row = db
        .client()
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&id],
        )
        .expect("the task");
    let mut row_task = task(id, TaskState::Delivered, "ephemeral");
    row_task.mission_id = mission;
    row_task.agent_id = row.get(0);
    row_task.session_id = row.get(1);
    row_task.resident = None;
    row_task.charter = None;
    let mut facts = worker(true, true);
    facts.agent_id.clone_from(&row_task.agent_id);
    facts.session_id.clone_from(&row_task.session_id);
    facts.checkpoint = Some("c1".to_string());
    assert!(facts.report_due(), "the report is due");
    std::fs::create_dir_all(root.join(&row_task.agent_id).join(".spawn")).expect("workspace");
    (row_task, facts, root)
}

/// The workspaces under `root` alone, none in L1.
pub(super) fn bare(root: &std::path::Path) -> Mounts {
    Mounts::new(root.to_path_buf(), None)
}

/// One pass of report collection over `task` with `facts`, its worker's
/// workspace under `root`.
pub(super) fn collect(
    db: &Db,
    task: &TaskRow,
    facts: &Facts,
    root: &std::path::Path,
) -> Vec<String> {
    collect_mounted(db, task, facts, &bare(root))
}

/// One pass of report collection over `task` with `facts`, its worker's
/// workspace where `mounts` finds it.
pub(super) fn collect_mounted(
    db: &Db,
    task: &TaskRow,
    facts: &Facts,
    mounts: &Mounts,
) -> Vec<String> {
    collect_reports(
        &db.store,
        &work(vec![task.clone()]),
        std::slice::from_ref(facts),
        mounts,
        NOW,
    )
}

/// The waits a loop with `SPAWN_DELIVERY_RETRY_SECS=2` and
/// `SPAWN_REISSUE_AFTER_SECS=10` reads.
pub(super) fn short_waits() -> Waits {
    Waits {
        retry_ms: 2_000,
        reissue_after_ms: 10_000,
        ..Waits::default()
    }
}

pub(super) fn with(tasks: Vec<TaskRow>, moved: Option<Moved>) -> Work {
    Work {
        tasks,
        moved,
        waits: short_waits(),
        ..Work::default()
    }
}
