#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::REPORT;
use super::cancel::Cancelled;
use super::mounts::Mounts;
use super::reports::{collect_reports, mark_delivery};
use super::rows::{Moved, TaskPlacement, TaskRow};
use super::waits::Waits;
use super::work::Work;
use crate::coord_store::cas::ContextCas;
use crate::dispatch::{Facts, Order, Sent};
use serde_json::json;
use spawn_core::command::CommandAction;
use spawn_core::coord::{Canonical, ContextBundle, Invariant, Sha256, TaskContract};
use spawn_core::event::{ModelProfile, SessionSeq};
use spawn_core::mission::TaskState;
use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
use spawn_postgres::HeldContract;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

mod context;
mod fencing;
mod lifecycle;
mod reports;
mod sealing;

pub(super) const NOW: i64 = 10_000_000;
pub(super) const GOLDEN_CONTRACT: &[u8] =
    include_bytes!("../../../../spawn-core/testdata/context-v1/task-contract.ctx");
pub(super) const GOLDEN_DRAFT: &[u8] =
    include_bytes!("../../../../spawn-core/testdata/context-v1/handoff-draft.ctx");

pub(super) struct Scratch(pub(super) PathBuf);
impl Scratch {
    pub(super) fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "spawn-deliver-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |t| t.subsec_nanos())
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn cas_store(s: &Scratch) -> ContextCas {
    ContextCas::new(spawn_cas::Store::open(s.0.join("cas")).unwrap())
}

pub(super) fn held(task: i64, prior: Option<Sha256>) -> HeldContract {
    let mut contract = TaskContract::decode(GOLDEN_CONTRACT).unwrap();
    contract.task = task;
    HeldContract {
        revision: contract.revision,
        digest: contract.digest().unwrap(),
        contract,
        prior_bundle: prior,
    }
}

pub(super) fn bundle(mission: i64, tag: &str) -> ContextBundle {
    ContextBundle {
        mission,
        through_event: 0,
        goal: Sha256::of(tag.as_bytes()),
        invariants: BTreeSet::new(),
        facts: BTreeSet::new(),
        decisions: BTreeSet::new(),
        siblings: BTreeSet::new(),
    }
}

pub(super) fn stored(cas: &ContextCas, task: i64, tag: &str) -> HeldContract {
    let mut h = held(task, None);
    h.contract.context.bundle = cas.put(&bundle(h.contract.mission, tag)).unwrap();
    let list = cas
        .put_bytes(format!("# {tag}\nweb/public/\n").as_bytes())
        .unwrap();
    h.contract
        .invariants
        .retain(|i| !matches!(i, Invariant::ProtectedPathsUntouched { .. }));
    h.contract
        .invariants
        .insert(Invariant::ProtectedPathsUntouched { list });
    h.digest = h.contract.digest().unwrap();
    h
}

pub(super) fn contracted(id: i64, state: TaskState, h: HeldContract) -> TaskRow {
    let mut row = task(id, state, "resident");
    row.contract = Some(h);
    row
}

pub(super) fn contract_in(workspace: &Path) -> Sha256 {
    Sha256::of(&std::fs::read(workspace.join(super::stub::CONTRACT_FILE)).unwrap())
}

pub(super) fn start_action(brief: &str) -> CommandAction {
    CommandAction::Start {
        engine: "claude".into(),
        prompt: brief.into(),
        parent_session_id: None,
        from: None,
        model: None,
        charter: None,
        model_label: None,
    }
}

pub(super) fn task(id: i64, state: TaskState, kind: &str) -> TaskRow {
    TaskRow {
        id,
        mission_id: 1,
        kind: kind.into(),
        agent_id: "agent_resident_core".into(),
        session_id: "session_resident_core".into(),
        brief: format!("brief {id}"),
        state,
        revisions: 0,
        review_note: Some("tests fail".into()),
        mission_text: "Make ingest robust".into(),
        charter: Some("Owns spawn-core".into()),
        resident: Some("core".into()),
        gated: false,
        mission_state: "open".into(),
        mission_halted: false,
        model: ModelProfile::Default,
        reissue_of: None,
        reissued_attempts: None,
        reassign_of: None,
        reassign_from_session: None,
        reassigned_as: None,
        reassigned_to_session: None,
        restart: None,
        pin: super::rows::TaskPin::Unpinned,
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
    let mut obs = Observation::basic(
        if idle {
            SemanticState::Waiting
        } else {
            SemanticState::Working
        },
        None,
        SessionSeq(5),
        Confidence::new(0.9).unwrap(),
        "jev",
    );
    if idle {
        obs.ambiguity = Some(Ambiguity::TurnStoppedIdle);
    }
    Facts {
        session_id: "session_resident_core".into(),
        agent_id: "agent_resident_core".into(),
        live,
        execution_id: Some("exec_3".into()),
        watch: crate::dispatch::BridgeWatch::Watched,
        end_cause: None,
        observation: Some(obs),
        observation_event_id: Some(9),
        observation_at_ms: Some(0),
        evidence_seq: Some(5),
        episode: Some(1),
        stops: Vec::new(),
        command_state: crate::dispatch::DispatchCommandState::Idle,
        dispatched: Vec::new(),
        told: BTreeSet::new(),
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

pub(super) fn orders(work: &Work, rows: &[Facts]) -> Vec<Order> {
    crate::deliver::orders(work, rows, 0)
}

pub(super) fn sent(id: i64, key: &str, finished: i64, error: Option<&str>) -> Sent {
    Sent {
        id: Some(id),
        key: key.into(),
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

pub(super) fn pass(work: &Work, facts: &Facts, now: i64) -> crate::dispatch::Plan {
    let mut sup = worker(true, true);
    sup.session_id = "session_supervisor".into();
    sup.agent_id = "agent_supervisor".into();
    crate::dispatch::decide_with(&[facts.clone(), sup], work, &[], true, now, "spawn")
}

pub(super) fn failed_switch(key: &str, finished: i64) -> crate::dispatch::StopSent {
    crate::dispatch::StopSent {
        id: 10,
        key: key.into(),
        principal: "spawn-dispatch".into(),
        action: "stop".into(),
        created_at_ms: finished - 100,
        finished_at_ms: Some(finished),
        succeeded: Some(false),
        error: Some("terminate spawn-exec_3: kill-session refused".into()),
    }
}

pub(super) fn marked_workspace(name: &str) -> (PathBuf, PathBuf, Order) {
    let root = std::env::temp_dir().join(format!("spawn-report-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let ws = root.join("agent_resident_core");
    std::fs::create_dir_all(ws.join(".spawn")).unwrap();
    let order = Order {
        agent_id: "agent_resident_core".into(),
        session_id: "session_resident_core".into(),
        key: "deliver-4-0".into(),
        action: CommandAction::Stop {},
        task: Some(4),
    };
    mark_delivery(&bare(&root), &order).unwrap();
    std::fs::write(ws.join(REPORT), "## Outcome\ndone").unwrap();
    (root, ws, order)
}

pub(super) fn cancelled(told: bool) -> Cancelled {
    Cancelled {
        id: 7,
        mission_id: 1,
        agent_id: "agent_resident_core".into(),
        session_id: "session_resident_core".into(),
        start: Some("abc123".into()),
        set_aside: None,
        told,
        closed_by: Some("task.cancelled".into()),
        reason: None,
        yielded: false,
        yield_reason: None,
        reassigned_as: None,
        reassigned_to_session: None,
    }
}

pub(super) fn note_sent(key: &str, finished: i64, error: Option<&str>) -> Sent {
    sent(50, key, finished, error)
}

pub(super) struct Db {
    pub(super) store: std::sync::Arc<spawn_postgres::PostgresStore>,
    pub(super) url: String,
    pub(super) schema: spawn_postgres::testing::TestSchema,
}
impl Db {
    pub(super) fn new(case: &str) -> Self {
        let schema = spawn_postgres::testing::TestSchema::new(case);
        let url = schema.url().to_string();
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .unwrap(),
        );
        Self { store, url, schema }
    }
    pub(super) fn client(&self) -> postgres::Client {
        let mut c = postgres::Client::connect(&self.url, postgres::NoTls).unwrap();
        c.batch_execute(&format!("set search_path to {}", self.schema))
            .unwrap();
        c
    }
    pub(super) fn task(&self, task: i64) -> (String, Option<String>) {
        let row = self
            .client()
            .query_one(
                "select state, report from mission_tasks where id = $1",
                &[&task],
            )
            .unwrap();
        (row.get(0), row.get(1))
    }
    pub(super) fn notes(&self, session: &str) -> Vec<(i64, String, String)> {
        self.client()
            .query("select id, idempotency_key, action ->> 'text' from spawn_commands where session_id = $1 and principal = 'spawn-dispatch' and action ->> 'type' = 'input' order by id", &[&session])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect()
    }
    pub(super) fn records(&self, task: i64, kind: &str) -> Vec<serde_json::Value> {
        self.client()
            .query("select kind -> 'detail' -> 'record' from spawn_events where session_id = 'session_control' and event_name = 'control.recorded' and kind -> 'detail' -> 'record' ->> 'id' = $1::text and kind -> 'detail' -> 'record' ->> 'type' = $2 order by session_seq", &[&task.to_string(), &kind])
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }
}

pub(super) fn temp_bare_source(root: &Path) -> PathBuf {
    let (seed, source) = (root.join("seed"), root.join("source.git"));
    let _ = std::fs::remove_dir_all(&seed);
    let _ = std::fs::remove_dir_all(&source);
    std::fs::create_dir_all(&seed).unwrap();
    let (ss, sr) = (
        seed.to_string_lossy().to_string(),
        source.to_string_lossy().to_string(),
    );
    crate::sources::test_git(&["init", "-q", "--initial-branch=main", &ss]).unwrap();
    std::fs::write(seed.join("README.md"), "fixture\n").unwrap();
    crate::sources::test_git(&["-C", &ss, "add", "."]).unwrap();
    crate::sources::test_git(&[
        "-C",
        &ss,
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@localhost",
        "commit",
        "-q",
        "-m",
        "initial",
    ])
    .unwrap();
    crate::sources::test_git(&["clone", "-q", "--bare", &ss, &sr]).unwrap();
    let _ = std::fs::remove_dir_all(&seed);
    source
}

pub(super) fn delivered_task(db: &Db, label: &str) -> (TaskRow, Facts, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "spawn-unfinished-{label}-{}-{}",
        std::process::id(),
        db.schema
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let source = temp_bare_source(&root);
    let mission = db
        .store
        .mission_add("Payouts", &json!([source.to_string_lossy()]), "human")
        .unwrap();
    let id = db
        .store
        .task_assign(mission, "ephemeral", label, "brief", "default")
        .unwrap();
    db.store.task_delivered(id, 1).unwrap();
    let row = db
        .client()
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&id],
        )
        .unwrap();
    let mut rt = task(id, TaskState::Delivered, "ephemeral");
    rt.mission_id = mission;
    rt.agent_id = row.get(0);
    rt.session_id = row.get(1);
    rt.resident = None;
    rt.charter = None;
    let mut f = worker(true, true);
    f.agent_id.clone_from(&rt.agent_id);
    f.session_id.clone_from(&rt.session_id);
    f.checkpoint = Some("c1".into());
    std::fs::create_dir_all(root.join(&rt.agent_id).join(".spawn")).unwrap();
    (rt, f, root)
}

pub(super) fn bare(root: &Path) -> Mounts {
    Mounts::new(root.to_path_buf(), None)
}

pub(super) fn collect(db: &Db, task: &TaskRow, facts: &Facts, root: &Path) -> Vec<String> {
    collect_mounted(db, task, facts, &bare(root))
}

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
