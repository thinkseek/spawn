//! Drift, the coordinator view's inputs, the replay checkpoint and the
//! workspace router on a real PostgreSQL (`SPAWN_TEST_DATABASE_URL`):
//!
//! - `spawn_task_drifted` writes a drift only when its cause is recorded
//!   (docs/design.md §14): a `main_moved` drift naming no recorded landing
//!   (an integrator stopped between its push and `task.landed`) is
//!   refused, and so is one under an older contract or of a closed task;
//! - an automatic extension (a revision that only adds shared leases)
//!   answers no drift: the drifts under the revision it extends stay
//!   pending and a drift naming that revision is still taken, until a
//!   substantive revision retires them; a refold rebuilds the same
//!   `valid_digests`, and a row an older binary folded with none holds its
//!   own digest;
//! - its keys (`drift-<task>-main-<to>`, `drift-<task>-sib-<event>`) make
//!   the same drift one record, on another connection too (a restart);
//! - pending drifts answer to a merge of main and to a new revision;
//! - the replay resumed from a checkpoint and its tail equals the full
//!   replay, and a missing or damaged checkpoint, or one whose cursor
//!   record the log no longer holds (restored or recreated), falls back to
//!   it;
//! - the workspace router orders an agent's tasks by when they came to it,
//!   so a stolen older task never moves its taker's repository.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

use serde_json::json;
use spawn_core::control::{ControlRecord, TaskDriftedRecord};
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::coord::{Canonical, DriftAction, DriftCause, NonEmpty, RepoPath, Sha256};
use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId};
use spawn_core::port::EventLog;
use spawn_postgres::{PostgresStore, ReplayCache, ReplayPath};

mod common;
use common::coord::{contract, lease, sealed};
use common::{admin, store};

const SOURCE: &str = "/tmp/spawn-drift-repo";

fn commit(c: char) -> String {
    c.to_string().repeat(40)
}

fn mission(store: &PostgresStore, source: &str) -> i64 {
    store
        .mission_add("drift", &json!([source]), "human")
        .expect("a mission")
}

fn task(store: &PostgresStore, mission: i64, worker: &str) -> i64 {
    store
        .task_assign(mission, "ephemeral", worker, worker, "default")
        .expect("a task")
}

fn ids(schema: &str, task: i64) -> (String, String) {
    let row = admin(schema)
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&task],
        )
        .expect("the task");
    (row.get(0), row.get(1))
}

/// A checkpoint `commit` of the session `ids` names; its event id.
fn checkpoint(
    store: &PostgresStore,
    ids: &(String, String),
    c: char,
    why: CheckpointReason,
) -> i64 {
    let appended = store
        .append(NewEvent {
            agent_id: AgentId::new(ids.0.clone()).expect("an agent"),
            session_id: SessionId::new(ids.1.clone()).expect("a session"),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("commit:{}", commit(c))),
            kind: EventKind::ArtifactCommitted {
                reason: why,
                artifact: ArtifactRef {
                    project: "missions".to_string(),
                    branch: BranchName::new(ids.0.clone()).expect("a branch"),
                    commit: CommitId::new(commit(c)).expect("a commit"),
                },
                files: Vec::new(),
            },
        })
        .expect("a checkpoint");
    i64::try_from(appended.record.position.0).expect("an event id")
}

/// The event id of the latest `source.moved` record.
fn moved_event(schema: &str) -> i64 {
    admin(schema)
        .query_one(
            "select max(id) from spawn_events where session_id = 'session_control'
               and kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'",
            &[],
        )
        .expect("the move")
        .get(0)
}

fn rebase(paths: &[&str]) -> DriftAction {
    DriftAction::Rebase {
        paths: NonEmpty::new(
            paths
                .iter()
                .map(|path| RepoPath::new(*path).expect("a path"))
                .collect(),
        )
        .expect("paths"),
    }
}

fn drift(task: i64, contract: Sha256, cause: DriftCause, action: DriftAction) -> TaskDriftedRecord {
    TaskDriftedRecord {
        id: task,
        contract,
        cause,
        action,
        extra: BTreeMap::new(),
    }
}

fn main_moved(from: char, to: char, event: i64) -> DriftCause {
    DriftCause::MainMoved {
        from: CommitId::new(commit(from)).expect("a commit"),
        to: CommitId::new(commit(to)).expect("a commit"),
        event,
    }
}

fn said(error: &spawn_core::port::StoreError) -> String {
    error.to_string()
}

#[test]
fn a_drift_names_a_recorded_move_and_its_key_makes_it_one_record() {
    let (store, schema) = store("drift_causal");
    let m = mission(&store, SOURCE);
    let t = task(&store, m, "drifting");
    let under = contract(t, m, SOURCE, 1, &[lease("src/a/", Exclusive)]);
    store.task_contract(&under).expect("contracted");
    let digest = under.digest().expect("a digest");
    // The integrator pushed main a..b and was killed before it recorded the
    // move: there is no landing to name, so no drift is written.
    let unrecorded = drift(
        t,
        digest,
        main_moved('a', 'b', 999_999),
        rebase(&["src/a/x.rs"]),
    );
    let error = store
        .task_drifted(&unrecorded)
        .expect_err("no recorded move");
    assert!(said(&error).contains("records no move of main"), "{error}");
    store
        .source_moved(SOURCE, &commit('a'), &commit('b'))
        .expect("moved");
    let event = moved_event(&schema);
    // A drift naming that record with another `to` is refused too.
    let wrong = drift(
        t,
        digest,
        main_moved('a', 'c', event),
        rebase(&["src/a/x.rs"]),
    );
    assert!(store.task_drifted(&wrong).is_err());
    let recorded = drift(
        t,
        digest,
        main_moved('a', 'b', event),
        rebase(&["src/a/x.rs"]),
    );
    let first = store.task_drifted(&recorded).expect("recorded");
    assert_eq!(store.task_drifted(&recorded).expect("again"), first);
    // A restarted integrator, on a connection of its own, judges the same
    // move again: the key `drift-<task>-main-<to>` makes it the same record.
    let restarted = schema.store();
    assert_eq!(restarted.task_drifted(&recorded).expect("restarted"), first);
    let key: String = admin(&schema)
        .query_one(
            "select source_event_id from spawn_events where id = $1",
            &[&first],
        )
        .expect("the record")
        .get(0);
    assert_eq!(key, format!("drift-{t}-main-{}", commit('b')));
}

#[test]
fn a_drift_under_an_older_revision_or_of_a_closed_task_is_refused() {
    let (store, schema) = store("drift_stale");
    let m = mission(&store, SOURCE);
    let t = task(&store, m, "stale");
    let first = contract(t, m, SOURCE, 1, &[]);
    store.task_contract(&first).expect("revision 1");
    // A substantive revision: an exclusive lease added (an automatic
    // extension adds only shared ones).
    store
        .task_contract(&contract(t, m, SOURCE, 2, &[lease("src/b/", Exclusive)]))
        .expect("revision 2");
    store
        .source_moved(SOURCE, &commit('a'), &commit('b'))
        .expect("moved");
    let event = moved_event(&schema);
    let old = drift(
        t,
        first.digest().expect("a digest"),
        main_moved('a', 'b', event),
        rebase(&["src/b/y.rs"]),
    );
    let error = store.task_drifted(&old).expect_err("an older revision");
    assert!(said(&error).contains("not its latest"), "{error}");
    store.task_cancel(t).expect("cancelled");
    let held = contract(t, m, SOURCE, 2, &[lease("src/b/", Exclusive)]);
    let closed = drift(
        t,
        held.digest().expect("a digest"),
        main_moved('a', 'b', event),
        rebase(&["src/b/y.rs"]),
    );
    let error = store.task_drifted(&closed).expect_err("a closed task");
    assert!(said(&error).contains("is closed"), "{error}");
}

#[test]
fn a_sibling_drift_names_the_siblings_checkpoint() {
    let (store, schema) = store("drift_sibling");
    let m = mission(&store, SOURCE);
    let holder = task(&store, m, "holder");
    let sibling = task(&store, m, "sibling");
    let held = contract(holder, m, SOURCE, 1, &[lease("web/public/", Exclusive)]);
    store.task_contract(&held).expect("contracted");
    let event = checkpoint(
        &store,
        &ids(&schema, sibling),
        's',
        CheckpointReason::TurnStopped,
    );
    let cause = |c: char, event: i64| DriftCause::SiblingTouched {
        task: sibling,
        commit: CommitId::new(commit(c)).expect("a commit"),
        event,
    };
    let digest = held.digest().expect("a digest");
    let wrong = drift(
        holder,
        digest,
        cause('t', event),
        rebase(&["web/public/sw.js"]),
    );
    assert!(store.task_drifted(&wrong).is_err(), "another commit");
    let right = drift(
        holder,
        digest,
        cause('s', event),
        rebase(&["web/public/sw.js"]),
    );
    let first = store.task_drifted(&right).expect("recorded");
    assert_eq!(schema.store().task_drifted(&right).expect("again"), first);
    let key: String = admin(&schema)
        .query_one(
            "select source_event_id from spawn_events where id = $1",
            &[&first],
        )
        .expect("the record")
        .get(0);
    assert_eq!(key, format!("drift-{holder}-sib-{event}"));
}

#[test]
fn pending_drifts_answer_to_a_merge_and_to_a_new_revision() {
    let (store, schema) = store("drift_pending");
    let m = mission(&store, SOURCE);
    let t = task(&store, m, "pending");
    let under = contract(t, m, SOURCE, 1, &[lease("src/a/", Exclusive)]);
    store.task_contract(&under).expect("contracted");
    store
        .source_moved(SOURCE, &commit('a'), &commit('b'))
        .expect("moved");
    let event = moved_event(&schema);
    let recorded = drift(
        t,
        under.digest().expect("a digest"),
        main_moved('a', 'b', event),
        rebase(&["src/a/x.rs"]),
    );
    let drift_event = store.task_drifted(&recorded).expect("recorded");
    let pending = store.pending_drifts().expect("read");
    assert_eq!(pending.len(), 1);
    assert_eq!((pending[0].task, pending[0].event), (t, drift_event));
    assert_eq!(pending[0].action, rebase(&["src/a/x.rs"]));
    assert!(!pending[0].merged);
    checkpoint(&store, &ids(&schema, t), 'm', CheckpointReason::BaseMerged);
    assert!(
        store.pending_drifts().expect("read")[0].merged,
        "the rebase is done"
    );
    store
        .task_contract(&contract(t, m, SOURCE, 2, &[lease("src/a/", Exclusive)]))
        .expect("revision 2");
    assert!(
        store.pending_drifts().expect("read").is_empty(),
        "a new revision answers the drift"
    );
}

/// Each revision of task `task`'s contract with its `valid_digests`.
fn valid_digests(schema: &str, task: i64) -> Vec<(i32, Vec<String>)> {
    admin(schema)
        .query(
            "select revision, valid_digests from coord_contracts where task = $1
              order by revision",
            &[&task],
        )
        .expect("the revisions")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

/// The SQLSTATE `spawn_task_drifted` refuses `drift` with, called past the
/// store's checks on an owner connection.
fn refused_code(schema: &str, drift: &TaskDriftedRecord) -> String {
    let record = serde_json::to_value(ControlRecord::TaskDrifted(Box::new(drift.clone())))
        .expect("a record");
    let error = admin(schema)
        .query_one("select spawn_task_drifted($1)", &[&record])
        .expect_err("refused");
    error
        .as_db_error()
        .map(|db| db.code().code().to_string())
        .unwrap_or_default()
}

/// The event ids of the pending drifts, oldest first.
fn pending_events(store: &PostgresStore) -> Vec<i64> {
    store
        .pending_drifts()
        .expect("read")
        .iter()
        .map(|drift| drift.event)
        .collect()
}

/// Move `SOURCE`'s main `from`..`to` as the owner does; the cause a drift
/// of it names.
fn move_main(store: &PostgresStore, schema: &str, from: char, to: char) -> DriftCause {
    store
        .source_moved(SOURCE, &commit(from), &commit(to))
        .expect("moved");
    main_moved(from, to, moved_event(schema))
}

#[test]
fn an_automatic_extension_keeps_drifts_pending_until_a_substantive_revision() {
    let (store, schema) = store("drift_extension");
    let m = mission(&store, SOURCE);
    let t = task(&store, m, "extended");
    let registry = "docs/feature-map/registry.json";
    let first = contract(t, m, SOURCE, 1, &[lease("src/a/", Exclusive)]);
    store.task_contract(&first).expect("revision 1");
    let one = first.digest().expect("a digest");
    let cause = move_main(&store, &schema, 'a', 'b');
    let rebased = store
        .task_drifted(&drift(t, one, cause, rebase(&["src/a/x.rs"])))
        .expect("a drift under revision 1");
    // The dispatcher's automatic extension: revision 2 only adds a shared
    // lease on a path the worker touched.
    let leases = [lease("src/a/", Exclusive), lease(registry, Shared)];
    let second = contract(t, m, SOURCE, 2, &leases);
    store.task_contract(&second).expect("revision 2");
    let two = second.digest().expect("a digest");
    assert_eq!(
        pending_events(&store),
        [rebased],
        "an extension answers no drift"
    );
    // The integrator judged under revision 1 while the extension was being
    // written: its drift is taken, not lost to a 22023.
    let cause = move_main(&store, &schema, 'b', 'c');
    let raced = store
        .task_drifted(&drift(t, one, cause, rebase(&["src/a/y.rs"])))
        .expect("a drift naming the extended revision");
    assert_eq!(pending_events(&store), [rebased, raced]);
    let view = store.coordinator_view_inputs().expect("read");
    assert_eq!(view["tasks"][0]["drift"]["action"], json!("rebase"));
    let chain = |digests: &[Sha256]| digests.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        valid_digests(&schema, t),
        [(1, chain(&[one])), (2, chain(&[one, two]))]
    );
    // A substantive revision (an exclusive lease added) answers them all,
    // and revision 1 no longer holds a drift.
    let leases = [
        leases[0].clone(),
        lease("src/b/", Exclusive),
        leases[1].clone(),
    ];
    let third = contract(t, m, SOURCE, 3, &leases);
    store.task_contract(&third).expect("revision 3");
    let three = third.digest().expect("a digest");
    assert!(pending_events(&store).is_empty());
    assert!(store.coordinator_view_inputs().expect("read")["tasks"][0]["drift"].is_null());
    let cause = move_main(&store, &schema, 'c', 'd');
    let stale = drift(t, one, cause.clone(), rebase(&["src/a/z.rs"]));
    assert_eq!(refused_code(&schema, &stale), "22023");
    let error = store.task_drifted(&stale).expect_err("revision 1 retired");
    assert!(said(&error).contains("not its latest"), "{error}");
    store
        .task_drifted(&drift(t, three, cause, rebase(&["src/a/z.rs"])))
        .expect("a drift under revision 3");
    // A refold rebuilds the same chain from the log.
    let before = valid_digests(&schema, t);
    assert_eq!(before[2], (3, chain(&[three])));
    admin(&schema)
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
    assert_eq!(valid_digests(&schema, t), before);
}

#[test]
fn a_contract_row_with_no_valid_digests_holds_its_own_digest() {
    let (store, schema) = store("drift_no_valid");
    let m = mission(&store, SOURCE);
    let t = task(&store, m, "older");
    let held = contract(t, m, SOURCE, 1, &[lease("src/a/", Exclusive)]);
    store.task_contract(&held).expect("revision 1");
    let one = held.digest().expect("a digest");
    // A row as an older binary's fold writes it: the column left empty.
    admin(&schema)
        .execute(
            "update coord_contracts set valid_digests = '{}' where task = $1",
            &[&t],
        )
        .expect("an older row");
    assert_eq!(valid_digests(&schema, t), [(1, Vec::<String>::new())]);
    let cause = move_main(&store, &schema, 'a', 'b');
    let drifted = store
        .task_drifted(&drift(t, one, cause, rebase(&["src/a/x.rs"])))
        .expect("a drift under its own digest");
    assert_eq!(pending_events(&store), [drifted]);
    let view = store.coordinator_view_inputs().expect("read");
    assert_eq!(view["tasks"][0]["drift"]["action"], json!("rebase"));
    // An extension of it carries its digest forward.
    let leases = [
        lease("src/a/", Exclusive),
        lease("docs/feature-map/registry.json", Shared),
    ];
    let next = contract(t, m, SOURCE, 2, &leases);
    store.task_contract(&next).expect("revision 2");
    let two = next.digest().expect("a digest");
    assert_eq!(pending_events(&store), [drifted]);
    let chain = vec![one.to_string(), two.to_string()];
    assert_eq!(valid_digests(&schema, t)[1], (2, chain.clone()));
    // A refold rebuilds the rows from the log: none is empty after it.
    admin(&schema)
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
    assert_eq!(
        valid_digests(&schema, t),
        [(1, vec![one.to_string()]), (2, chain)]
    );
}

#[test]
fn drift_targets_handoffs_and_holders_read_back() {
    let (store, schema) = store("drift_reads");
    let m = mission(&store, SOURCE);
    let other = mission(&store, "/tmp/spawn-drift-other");
    let t = task(&store, m, "target");
    let u = task(&store, m, "holder");
    let elsewhere = task(&store, other, "elsewhere");
    let under = contract(t, m, SOURCE, 1, &[lease("src/a/", Exclusive)]);
    store.task_contract(&under).expect("contracted");
    store
        .task_contract(&contract(
            u,
            m,
            SOURCE,
            1,
            &[lease("docs/feature-map/registry.json", Shared)],
        ))
        .expect("contracted");
    store
        .task_contract(&contract(
            elsewhere,
            other,
            "/tmp/spawn-drift-other",
            1,
            &[],
        ))
        .expect("contracted");
    let head = checkpoint(&store, &ids(&schema, t), 'h', CheckpointReason::TurnStopped);
    let targets = store.drift_targets(Some(SOURCE), Some(u)).expect("read");
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].task, t);
    assert_eq!(targets[0].head.as_deref(), Some(commit('h').as_str()));
    assert_eq!(targets[0].head_event, Some(head));
    assert_eq!(targets[0].held.contract, under);
    assert_eq!(store.drift_targets(None, None).expect("read").len(), 3);
    let holders = store.lease_holders(SOURCE, t).expect("read");
    assert_eq!(
        holders,
        vec![(u, lease("docs/feature-map/registry.json", Shared))]
    );
    store.task_delivered(t, 1).expect("delivered");
    let packet = sealed(t, &under);
    assert!(store.task_reported_handoff(&packet).expect("sealed"));
    let handoffs = store.mission_handoffs(m).expect("read");
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0].packet, packet);
    assert!(handoffs[0].event > 0);
    assert!(handoffs[0].open, "a reported task is open");
}

/// A cache in memory, as the CLI's is in the context store.
#[derive(Default)]
struct Memory(RefCell<HashMap<String, Vec<u8>>>);

impl ReplayCache for Memory {
    fn load(&self, stream: &str) -> Option<Vec<u8>> {
        self.0.borrow().get(stream).cloned()
    }

    fn save(&self, stream: &str, bytes: &[u8]) -> Result<(), String> {
        self.0
            .borrow_mut()
            .insert(stream.to_string(), bytes.to_vec());
        Ok(())
    }
}

#[test]
fn a_replay_resumed_from_its_checkpoint_equals_the_full_replay() {
    let (store, _schema) = store("drift_replay");
    let m = mission(&store, SOURCE);
    let first = task(&store, m, "one");
    store.task_delivered(first, 1).expect("delivered");
    let cache = Memory::default();
    for strict in [true, false] {
        let full = store.replay_episodes(None, strict).expect("full");
        let (episodes, summary, path) = store
            .replay_episodes_cached(None, strict, &cache)
            .expect("cached");
        assert_eq!((&episodes, &summary), (&full.0, &full.1));
        assert_eq!(path, ReplayPath::Full(None), "nothing kept yet");
    }
    // More records after the checkpoint: the tail is folded on top.
    let second = task(&store, m, "two");
    store.task_cancel(second).expect("cancelled");
    for strict in [true, false] {
        let full = store.replay_episodes(None, strict).expect("full");
        let (episodes, summary, path) = store
            .replay_episodes_cached(None, strict, &cache)
            .expect("cached");
        assert_eq!((&episodes, &summary), (&full.0, &full.1));
        assert!(
            matches!(path, ReplayPath::Resumed { tail, .. } if tail > 0),
            "{path:?}"
        );
        let mission_only = store
            .replay_episodes_cached(Some(m), strict, &cache)
            .expect("cached");
        assert_eq!(
            mission_only.0,
            store.replay_episodes(Some(m), strict).expect("full").0
        );
    }
    // A damaged checkpoint, or none, is the full replay.
    let full = store.replay_episodes(None, true).expect("full");
    for blob in cache.0.borrow_mut().values_mut() {
        let at = blob.len() / 2;
        blob[at] ^= 0x01;
    }
    let (episodes, summary, path) = store
        .replay_episodes_cached(None, true, &cache)
        .expect("cached");
    assert_eq!((&episodes, &summary), (&full.0, &full.1));
    assert!(matches!(path, ReplayPath::Full(Some(_))), "{path:?}");
    let (episodes, _, path) = store
        .replay_episodes_cached(None, true, &spawn_postgres::NoReplayCache)
        .expect("uncached");
    assert_eq!(episodes, full.0);
    assert_eq!(path, ReplayPath::Full(None));
}

#[test]
fn a_checkpoint_of_a_log_since_rewound_or_recreated_is_not_resumed() {
    let (store, schema) = store("drift_rewind");
    let m = mission(&store, SOURCE);
    let first = task(&store, m, "one");
    store.task_delivered(first, 1).expect("delivered");
    let second = task(&store, m, "two");
    let cache = Memory::default();
    store
        .replay_episodes_cached(None, true, &cache)
        .expect("a checkpoint");
    let (_, _, path) = store
        .replay_episodes_cached(None, true, &cache)
        .expect("resumed");
    assert!(
        matches!(path, ReplayPath::Resumed { tail: 0, .. }),
        "{path:?}"
    );
    // Restored to an earlier point: the record the checkpoint read last is
    // gone. The checkpoint holds a task the log no longer does; it is set
    // aside and the log replayed whole.
    admin(&schema)
        .execute(
            "delete from spawn_events where session_id = 'session_control'
               and session_seq = (select max(session_seq) from spawn_events
                                   where session_id = 'session_control')",
            &[],
        )
        .expect("rewind the log");
    let full = store.replay_episodes(None, true).expect("full");
    let (episodes, summary, path) = store
        .replay_episodes_cached(None, true, &cache)
        .expect("cached");
    assert_eq!((&episodes, &summary), (&full.0, &full.1));
    assert!(
        matches!(&path, ReplayPath::Full(Some(why)) if why.contains("restored or recreated")),
        "{path:?}"
    );
    assert!(!episodes.iter().any(|episode| episode.task_id == second));
    // Recreated under the same name: rewound once more, then written anew,
    // so a record sits at the cursor's seq again, but another one.
    store
        .replay_episodes_cached(None, true, &cache)
        .expect("a checkpoint of the rewound log");
    admin(&schema)
        .execute(
            "delete from spawn_events where session_id = 'session_control'
               and session_seq = (select max(session_seq) from spawn_events
                                   where session_id = 'session_control')",
            &[],
        )
        .expect("rewind again");
    let third = task(&store, m, "three");
    let (episodes, _, path) = store
        .replay_episodes_cached(None, true, &cache)
        .expect("cached");
    assert_eq!(episodes, store.replay_episodes(None, true).expect("full").0);
    assert!(
        matches!(&path, ReplayPath::Full(Some(why)) if why.contains("restored or recreated")),
        "{path:?}"
    );
    assert!(episodes.iter().any(|episode| episode.task_id == third));
}

#[test]
fn coordinator_view_inputs_read_the_same_on_every_fold() {
    let (store, schema) = store("drift_view");
    let m = mission(&store, SOURCE);
    let t = task(&store, m, "viewed");
    store
        .task_contract(&contract(t, m, SOURCE, 1, &[lease("src/a/", Exclusive)]))
        .expect("contracted");
    let first = store.coordinator_view_inputs().expect("read");
    assert_eq!(first["tasks"][0]["id"], json!(t));
    assert_eq!(first["tasks"][0]["contract"]["revision"], json!(1));
    assert_eq!(first["tasks"][0]["leases"][0]["path"], json!("src/a"));
    assert_eq!(store.coordinator_view_inputs().expect("again"), first);
    assert_eq!(
        schema.store().coordinator_view_inputs().expect("restarted"),
        first
    );
}

#[test]
fn a_stolen_older_task_never_moves_its_takers_repository() {
    let (store, schema) = store("drift_router");
    let older = mission(&store, "/tmp/spawn-router-older");
    let newer = mission(&store, "/tmp/spawn-router-newer");
    let stolen = task(&store, older, "giver");
    let own = task(&store, newer, "taker");
    let (taker_agent, taker_session) = ids(&schema, own);
    assert_eq!(
        store.agent_source(&taker_agent).expect("read"),
        Some(Some("/tmp/spawn-router-newer".to_string()))
    );
    // The steal's fold: the older task's worker is the taker now, since now.
    admin(&schema)
        .execute(
            "update mission_tasks set agent_id = $2, session_id = $3,
                    stolen_at_ms = (extract(epoch from clock_timestamp()) * 1000)::bigint
              where id = $1",
            &[&stolen, &taker_agent, &taker_session],
        )
        .expect("stolen");
    assert_eq!(
        store.agent_source(&taker_agent).expect("read"),
        Some(Some("/tmp/spawn-router-newer".to_string())),
        "the taker's first task is the one that came first, not the lowest id"
    );
}
