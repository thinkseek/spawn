#![cfg(test)]
use super::super::cli::judge_each;
use super::super::{Event, Monitor, Settings};
use super::{commit, decided, fires, monitor};
use serde_json::{Value, json};
use spawn_core::command::Outcome;
use spawn_core::event::{ENGINE, EndCause, EventKind, ModelProfile, NewEvent, SessionSeq, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
use spawn_core::observation::{Confidence, Observation, SemanticState};
use spawn_core::port::EventLog;
use spawn_postgres::PostgresStore;

/// Run `case` on a migrated schema of its own, dropped afterwards.
fn in_schema(name: &str, case: impl FnOnce(&PostgresStore)) {
    in_schema_with_client(name, |store, _| case(store));
}

/// [`in_schema`], with an owner connection for a case that must put a
/// record at an exact time rather than wait for the database's clock.
fn in_schema_with_client(name: &str, case: impl FnOnce(&PostgresStore, &mut postgres::Client)) {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new(name);
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("a schema of its own, migrated");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let mut client =
        postgres::Client::connect(&owner, postgres::NoTls).expect("the owner connects");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        case(&store, &mut client);
    }));
    drop(client);
    drop(store);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// Issue #71 (A): `spawn alert judge k1 k2 k3 stale` judges each key
/// through the store, in order, each its own `alert.judged` and its
/// own line; a key the store refuses (none has it, or judged
/// already) is said, the keys after it are still judged, and the
/// status is 1. All judged: 0.
#[test]
fn several_keys_are_each_judged_and_a_refused_one_does_not_stop_the_rest() {
    in_schema("alerts_judge_many", |store| {
        for key in ["scenario_red:5:008.sh:9", "scenario_red:5:009.sh:9"] {
            store
                .alert_record(&json!({
                    "type": "alert.fired", "key": key, "kind": "memory_low",
                    "subject": "host", "evidence": {}, "text": "t", "notice": false,
                }))
                .expect("fired");
        }
        let keys =
            |list: &[&str]| -> Vec<String> { list.iter().map(ToString::to_string).collect() };
        let mut said = Vec::new();
        let status = judge_each(
            store,
            &keys(&[
                "scenario_red:5:008.sh:9",
                "no:such:key",
                "scenario_red:5:009.sh:9",
            ]),
            "stale",
            &mut |line| said.push(line),
        );
        assert_eq!(status, 1, "{said:?}");
        assert_eq!(said.len(), 3, "{said:?}");
        assert!(
            matches!(&said[0], Ok(line) if line.starts_with("judged scenario_red:5:008.sh:9 stale (event ")),
            "{said:?}"
        );
        assert!(
            matches!(&said[1], Err(line) if line.starts_with("no:such:key was not judged: ")),
            "{said:?}"
        );
        assert!(
            matches!(&said[2], Ok(line) if line.starts_with("judged scenario_red:5:009.sh:9 stale (event ")),
            "{said:?}"
        );
        let rows = store.alert_rows().expect("the rows");
        let judged: Vec<(&str, &str)> = rows["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| {
                (
                    row["key"].as_str().unwrap_or_default(),
                    row["state"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            judged,
            [
                ("scenario_red:5:008.sh:9", "cleared"),
                ("scenario_red:5:009.sh:9", "cleared")
            ]
        );
        // Judged already: refused again, status 1; nothing new judged.
        let mut again = Vec::new();
        assert_eq!(
            judge_each(
                store,
                &keys(&["scenario_red:5:009.sh:9"]),
                "false",
                &mut |line| again.push(line)
            ),
            1
        );
        assert!(matches!(&again[..], [Err(_)]), "{again:?}");
        // A fresh one alone: 0, as one key always was.
        store
            .alert_record(&json!({
                "type": "alert.fired", "key": "k:1", "kind": "memory_low",
                "subject": "host", "evidence": {}, "text": "t", "notice": false,
            }))
            .expect("fired");
        let mut one = Vec::new();
        assert_eq!(
            judge_each(store, &keys(&["k:1"]), "right", &mut |line| one.push(line)),
            0
        );
        assert!(matches!(&one[..], [Ok(_)]), "{one:?}");
    });
}

/// One worker session's records, appended in order; each start
/// begins an execution of its own (`exec_<name>_<n>`), as the
/// Bridge's do.
struct Session {
    name: &'static str,
    next: u64,
    execution: u32,
}

impl Session {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            next: 0,
            execution: 0,
        }
    }

    fn append(&mut self, store: &PostgresStore, source: Source, kind: EventKind) -> i64 {
        let execution = self.execution;
        self.append_to(store, execution, source, kind)
    }

    /// A record of execution `n` of this session.
    fn append_to(&mut self, store: &PostgresStore, n: u32, source: Source, kind: EventKind) -> i64 {
        self.next += 1;
        let execution = ExecutionId::new(format!("exec_{}_{n}", self.name)).expect("valid");
        let appended = store
            .append(NewEvent {
                agent_id: AgentId::new(format!("agent_{}", self.name)).expect("valid"),
                session_id: SessionId::new(format!("session_{}", self.name)).expect("valid"),
                execution_id: Some(execution),
                source,
                source_event_id: Some(format!("{}:{}", self.name, self.next)),
                kind,
            })
            .expect("append succeeds");
        i64::try_from(appended.record.position.0).expect("an id")
    }

    fn started(&mut self, store: &PostgresStore) -> i64 {
        self.execution += 1;
        self.append(
            store,
            Source::Bridge,
            EventKind::ExecutionStarted {
                engine: ENGINE.to_string(),
                workspace: WorkspaceId::new("1:/workspaces/1").expect("valid"),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        )
    }

    fn ended(&mut self, store: &PostgresStore, cause: EndCause) -> i64 {
        self.append(
            store,
            Source::Bridge,
            EventKind::ExecutionEnded {
                cause,
                exit_code: None,
                signal: None,
                evidence: None,
            },
        )
    }

    /// A judgement: the model judge's with a `stuck` score, or the
    /// rules' (no `stuck`), as the Observer records after an end.
    fn judged(&mut self, store: &PostgresStore, stuck: Option<f64>) -> i64 {
        let mut observation = Observation::basic(
            if stuck.is_some() {
                SemanticState::Unknown
            } else {
                SemanticState::Completed
            },
            None,
            SessionSeq(self.next),
            Confidence::new(1.0).expect("valid confidence"),
            if stuck.is_some() { "jev" } else { "rules" },
        );
        observation.stuck = stuck;
        self.append(
            store,
            Source::Observer,
            EventKind::ObservationRecorded { observation },
        )
    }
}

fn observe(monitor: &mut Monitor, store: &PostgresStore) -> Vec<Event> {
    let observations: Value = store.alert_observations().expect("the judgements");
    let mut out = Vec::new();
    monitor.observe(&observations, &mut out);
    decided(monitor, out)
}

fn cleared_by(events: &[Event]) -> Vec<(String, Value)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Clear { key, evidence } => Some((key.clone(), evidence.clone())),
            Event::Fire { .. } | Event::Update { .. } => None,
        })
        .collect()
}

/// 106's shape on the live log: stuck, stopped, then the rules'
/// COMPLETED judgement with no `stuck` after the end. The end is the
/// session's current state, so it clears, with the end's id; and a
/// lost execution clears the same way, its cause named.
#[test]
fn a_stuck_alert_clears_at_its_executions_end_whatever_judgement_follows() {
    in_schema("stuck_end", |store| {
        let mut monitor = monitor();
        let mut stopped = Session::new("worker_stop");
        let mut lost = Session::new("worker_lost");
        stopped.started(store);
        lost.started(store);
        let stuck = stopped.judged(store, Some(0.64));
        let stuck_lost = lost.judged(store, Some(0.7));
        let fired = observe(&mut monitor, store);
        assert_eq!(
            fires(&fired),
            [
                format!("agent_stuck:session_worker_lost:{stuck_lost}"),
                format!("agent_stuck:session_worker_stop:{stuck}"),
            ]
        );
        commit(&mut monitor, &fired);

        let end = stopped.ended(store, EndCause::Stopped);
        let end_lost = lost.ended(store, EndCause::Lost);
        stopped.judged(store, None);
        lost.judged(store, None);
        let cleared = observe(&mut monitor, store);
        assert_eq!(
            cleared_by(&cleared),
            [
                (
                    format!("agent_stuck:session_worker_lost:{stuck_lost}"),
                    json!({"event_id": end_lost, "cause": "lost"})
                ),
                (
                    format!("agent_stuck:session_worker_stop:{stuck}"),
                    json!({"event_id": end, "cause": "stopped"})
                ),
            ]
        );
        commit(&mut monitor, &cleared);
        assert!(observe(&mut monitor, store).is_empty(), "cleared once");
    });
}

/// An end and then a start (a resume, as the supervisor's lost
/// execution and the next): the end is not current, so a stuck
/// alert of the new execution stays open, and an unscored judgement
/// changes nothing.
#[test]
fn an_end_followed_by_a_start_clears_nothing() {
    in_schema("stuck_resume", |store| {
        let mut monitor = monitor();
        let mut session = Session::new("supervisor");
        session.started(store);
        session.ended(store, EndCause::Lost);
        session.started(store);
        let stuck = session.judged(store, Some(0.52));
        let fired = observe(&mut monitor, store);
        assert_eq!(
            fires(&fired),
            [format!("agent_stuck:session_supervisor:{stuck}")]
        );
        commit(&mut monitor, &fired);
        session.judged(store, None);
        assert!(observe(&mut monitor, store).is_empty(), "nothing clears");
    });
}

/// A runner's late report of the older execution's end, recorded
/// after the resume's start (only old logs hold one: bridge.rs), is
/// no end: the store counts the Bridge's alone (schema.sql's "a
/// runner's exit report is no end"). The live execution's stuck
/// judgement fires, and nothing clears it. rev-f's probe on
/// 4897d444, which read that report as the current end.
#[test]
fn a_runners_late_end_report_of_an_older_execution_is_no_end() {
    in_schema("stuck_late_report", |store| {
        let mut monitor = monitor();
        let mut session = Session::new("late");
        session.started(store);
        session.ended(store, EndCause::Lost);
        session.started(store);
        session.append_to(
            store,
            1,
            Source::Claude,
            EventKind::ExecutionEnded {
                cause: EndCause::Exited,
                exit_code: Some(0),
                signal: None,
                evidence: None,
            },
        );
        let stuck = session.judged(store, Some(0.8));
        let fired = observe(&mut monitor, store);
        assert_eq!(fires(&fired), [format!("agent_stuck:session_late:{stuck}")]);
        commit(&mut monitor, &fired);
        session.judged(store, None);
        assert!(observe(&mut monitor, store).is_empty(), "nothing clears it");
    });
}

/// The model judge's `down` record (crate judge_watch.rs), read back
/// through the store's history as a restarted loop reads it: no
/// alert before SPAWN_ALERT_JUDGE_DOWN_SECS after its first failed
/// call (30 s before the record), `judge_down` at it, once, and its
/// `up` record, read as the next pass reads the control stream,
/// clears it with `failed_calls`. A loop whose history no longer
/// holds the `down` (restarted a week into the outage) clears the
/// open alert at the `up` all the same.
#[test]
fn a_judge_down_for_its_bound_fires_once_and_its_up_clears_it() {
    in_schema("judge_down", |store| {
        let mut monitor = monitor();
        let first = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(0))
            - 30_000;
        let down = store
            .host_record(&json!({"type": "host.judge", "judge": "jev",
                                 "state": "down", "error": "judge unavailable: 502",
                                 "first_failed_ms": first}))
            .expect("record down");
        let history = store.alert_history(0, 100).expect("history");
        let mut fed = Vec::new();
        for entry in history.as_array().into_iter().flatten() {
            monitor.feed(
                entry["event_id"].as_i64().unwrap_or_default(),
                entry["at_ms"].as_i64().unwrap_or_default(),
                &entry["record"],
                &mut fed,
            );
        }
        assert!(fed.is_empty(), "a down is not yet an alert");
        assert!(history[0]["at_ms"].as_i64().is_some_and(|at| at > first));
        let at = first;
        let mut early = Vec::new();
        monitor.bounds(at + 899_999, &mut early);
        assert!(early.is_empty(), "never before its bound");
        let mut due = Vec::new();
        monitor.bounds(at + 900_000, &mut due);
        let key = format!("judge_down:{down}");
        assert_eq!(fires(&due), [key.as_str()]);
        let Event::Fire {
            subject,
            evidence,
            text,
            ..
        } = &due[0]
        else {
            panic!("a fire");
        };
        assert_eq!(subject, "jev");
        assert_eq!(evidence["down_ms"], 900_000);
        assert_eq!(evidence["error"], "judge unavailable: 502");
        assert!(
            text.contains("failed two calls in a row, the first 900 s ago"),
            "{text}"
        );
        let recorded = decided(&monitor, due);
        commit(&mut monitor, &recorded);
        let mut restarted = super::monitor();
        commit(&mut restarted, &recorded);
        let mut again = Vec::new();
        monitor.bounds(at + 1_800_000, &mut again);
        assert!(decided(&monitor, again).is_empty(), "once per occurrence");

        let up = store
            .host_record(&json!({"type": "host.judge", "judge": "jev",
                                 "state": "up", "failed_calls": 41}))
            .expect("record up");
        let batch = store.alert_control(down, 100).expect("the control stream");
        let mut cleared = Vec::new();
        for entry in batch["records"].as_array().into_iter().flatten() {
            monitor.feed(
                entry["event_id"].as_i64().unwrap_or_default(),
                entry["at_ms"].as_i64().unwrap_or_default(),
                &entry["record"],
                &mut cleared,
            );
        }
        let cleared = cleared_by(&decided(&monitor, cleared));
        assert_eq!(cleared.len(), 1, "{cleared:?}");
        assert_eq!(cleared[0].0, key);
        assert_eq!(cleared[0].1["event_id"], up);
        assert_eq!(cleared[0].1["failed_calls"], 41);
        assert!(
            cleared[0].1["down_ms"]
                .as_i64()
                .is_some_and(|ms| ms >= 30_000)
        );

        let mut orphan = Vec::new();
        for entry in batch["records"].as_array().into_iter().flatten() {
            restarted.feed(
                entry["event_id"].as_i64().unwrap_or_default(),
                entry["at_ms"].as_i64().unwrap_or_default(),
                &entry["record"],
                &mut orphan,
            );
        }
        let orphan = cleared_by(&decided(&restarted, orphan));
        assert_eq!(orphan.len(), 1, "the up with no down known: {orphan:?}");
        assert_eq!(orphan[0].0, key);
        assert_eq!(orphan[0].1["event_id"], up);
    });
}

/// cc-astra A80: the archive's events are read at the first check
/// even on a log that does not move, so a failure recorded before
/// the step started fires then; one recorded after a read that
/// succeeded fires at the next check, the log having moved; and its
/// resume clears it.
#[test]
fn a_step_started_on_a_quiet_log_reads_the_archive_events_once() {
    in_schema("archive_failed", |store| {
        let mut worker = Session::new("archivist");
        worker.started(store);
        let failure = worker.append(
            store,
            Source::Bridge,
            EventKind::ArchiveFailed {
                native: "native_one".to_string(),
                reason: "the credential mask: /cred/spawn.env is unreadable".to_string(),
            },
        );
        let archive_alerts = |state: &str| -> Vec<Value> {
            store
                .alerts(0)
                .expect("the alerts")
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["kind"] == "archive_failed" && row["state"] == state)
                .cloned()
                .collect()
        };
        let mut monitor = monitor();
        monitor.check(store).expect("the step checks");
        let open = archive_alerts("open");
        assert_eq!(open.len(), 1, "fired at the first check: {open:?}");
        assert_eq!(
            open[0]["key"],
            format!("archive_failed:agent_archivist:native_one:{failure}")
        );
        assert_eq!(open[0]["subject"], "agent_archivist");
        assert!(
            open[0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("/cred/spawn.env")
                    && text.contains("at risk from Claude Code's cleanup")),
            "{open:?}"
        );
        assert!(!monitor.archives_due, "read once");
        monitor.check(store).expect("the step checks");
        assert_eq!(archive_alerts("open").len(), 1);
        let second = worker.append(
            store,
            Source::Bridge,
            EventKind::ArchiveFailed {
                native: "native_two".to_string(),
                reason: "the archive is held".to_string(),
            },
        );
        monitor.check(store).expect("the step checks");
        let open = archive_alerts("open");
        assert_eq!(open.len(), 2, "fired at the next check: {open:?}");
        assert!(
            open.iter()
                .any(|row| row["key"]
                    == format!("archive_failed:agent_archivist:native_two:{second}"))
        );
        let resumed = worker.append(
            store,
            Source::Bridge,
            EventKind::ArchiveResumed {
                native: "native_one".to_string(),
                copied: 120,
            },
        );
        monitor.check(store).expect("the step checks");
        let cleared = archive_alerts("cleared");
        assert_eq!(cleared.len(), 1, "{cleared:?}");
        assert_eq!(cleared[0]["cleared_evidence"]["event_id"], resumed);
        assert_eq!(archive_alerts("open").len(), 1);
        // A restarted step rebuilds both: nothing fires again.
        let mut restarted = super::monitor();
        restarted.check(store).expect("the step checks");
        assert_eq!(archive_alerts("open").len(), 1);
        assert_eq!(archive_alerts("cleared").len(), 1);
    });
}

fn tx_row_xid(tx: &mut postgres::Transaction<'_>, event_id: i64) -> u64 {
    tx.query_one(
        "select commit_xid::text from spawn_events where id = $1",
        &[&event_id],
    )
    .expect("commit_xid")
    .get::<_, String>(0)
    .parse()
    .expect("parse commit_xid")
}

fn tx_append_note(tx: &mut postgres::Transaction<'_>, agent: &str, session: &str) -> i64 {
    tx.query_one(
        "select out_id from spawn_append_trusted($1, $2, null, 'bridge', null, $3)",
        &[
            &agent,
            &session,
            &json!({"name": "session.noted", "detail": {"text": "xid"}}),
        ],
    )
    .expect("append note")
    .get(0)
}

fn tx_append_archive(
    tx: &mut postgres::Transaction<'_>,
    agent: &str,
    session: &str,
    name: &str,
    detail: &serde_json::Value,
) -> i64 {
    tx.query_one(
        "select out_id from spawn_append_trusted($1, $2, null, 'bridge', null, $3)",
        &[&agent, &session, &json!({"name": name, "detail": detail})],
    )
    .expect("arch")
    .get(0)
}

fn schema_conn(store: &PostgresStore, url: &str) -> postgres::Client {
    let ident = store
        .schema_scope()
        .schema_name()
        .expect("isolated")
        .quote_ident();
    let mut conn = postgres::Client::connect(url, postgres::NoTls).expect("conn");
    conn.batch_execute(&format!("set search_path to {ident}"))
        .expect("search_path");
    conn
}

#[test]
fn monitor_check_and_archives_recover_lower_ids_committed_under_later_xid() {
    in_schema("alerts_cli_rev_xid", |store| {
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect("SPAWN_TEST_DATABASE_URL");
        let mut setup = schema_conn(store, &url);
        setup
            .query_one(
                "select spawn_control_record($1)",
                &[&json!({"type": "mission.added", "id": 901, "text": "m1", "origin": "human"})],
            )
            .expect("add 901");
        setup
            .batch_execute("select spawn_control_refold()")
            .expect("refold");

        let mut monitor = super::monitor();
        monitor.check(store).expect("initial start");

        let (mut conn_b, mut conn_c, mut conn_a) = (
            schema_conn(store, &url),
            schema_conn(store, &url),
            schema_conn(store, &url),
        );
        let mut tx_b = conn_b.transaction().expect("tx_b");
        let id_b0 = tx_append_note(&mut tx_b, "agent_b0", "sess_cli_b0");
        let x_b = tx_row_xid(&mut tx_b, id_b0);
        let mut tx_c = conn_c.transaction().expect("tx_c");
        let id_c = tx_append_note(&mut tx_c, "agent_c", "sess_cli_c");
        let x_c = tx_row_xid(&mut tx_c, id_c);
        let mut tx_a = conn_a.transaction().expect("tx_a");
        let id_ctrl_a: i64 = tx_a
            .query_one(
                "select spawn_control_record($1)",
                &[&json!({"type": "mission.halted", "id": 901, "reason": "rev_a"})],
            )
            .expect("ctrl a")
            .get(0);
        let x_a = tx_row_xid(&mut tx_a, id_ctrl_a);
        assert!(x_b < x_c && x_c < x_a);
        let id_arch_a = tx_append_archive(
            &mut tx_a,
            "agent_a",
            "sess_cli_rev_a",
            "archive.failed",
            &json!({"native": "native_cli_a", "reason": "reversed xid"}),
        );
        let id_arch_b = tx_append_archive(
            &mut tx_b,
            "agent_b",
            "sess_cli_rev_b",
            "archive.resumed",
            &json!({"native": "native_cli_b", "copied": 1}),
        );
        assert!(id_ctrl_a < id_arch_a && id_arch_a < id_arch_b);
        tx_b.commit().expect("commit tx_b");

        monitor.check(store).expect("check step 1");
        assert_eq!(
            monitor.watermark_pos(),
            spawn_postgres::CommittedWatermark::new(x_b, id_arch_b)
        );
        assert_eq!(
            monitor.control_after,
            spawn_postgres::CommittedWatermark::new(x_b, id_arch_b)
        );
        assert_eq!(monitor.archives_after, id_arch_b);

        tx_c.commit().expect("commit tx_c");
        tx_a.commit().expect("commit tx_a");

        monitor.check(store).expect("check step 2");
        assert_eq!(
            monitor.watermark_pos(),
            spawn_postgres::CommittedWatermark::new(x_a, id_arch_a)
        );
        assert_eq!(monitor.archives_after, id_arch_a);

        let all_alerts = store.alerts(0).expect("alerts");
        let rows = all_alerts.as_array().expect("array");
        let keys: Vec<&str> = rows.iter().filter_map(|row| row["key"].as_str()).collect();
        assert!(
            keys.contains(&format!("mission_halted:901:{id_ctrl_a}").as_str()),
            "{keys:?}"
        );
        assert!(
            keys.contains(&format!("archive_failed:agent_a:native_cli_a:{id_arch_a}").as_str()),
            "{keys:?}"
        );

        monitor.check(store).expect("check step 3");
        assert_eq!(
            store
                .alerts(0)
                .expect("alerts")
                .as_array()
                .expect("arr")
                .len(),
            rows.len()
        );
    });
}

#[test]
fn monitor_start_with_open_worker_keeps_clock_and_control_cursors_distinct() {
    in_schema("alerts_cli_open_worker", |store| {
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect("SPAWN_TEST_DATABASE_URL");
        let mut conn_w = schema_conn(store, &url);
        let mut conn_ctrl = schema_conn(store, &url);

        conn_ctrl
            .query_one(
                "select spawn_control_record($1)",
                &[&json!({"type": "mission.added", "id": 950, "text": "m", "origin": "human"})],
            )
            .expect("add 950");
        conn_ctrl
            .batch_execute("select spawn_control_refold()")
            .expect("refold");

        // Hold open an uncommitted worker transaction allocating an earlier XID via append.
        let mut tx_w = conn_w.transaction().expect("tx_w");
        let id_w: i64 = tx_w
            .query_one(
                "select out_id from spawn_append_trusted('agent_w', 'sess_cli_w', null, 'bridge', null, $1)",
                &[&json!({"name": "archive.failed", "detail": {"native": "nat_w", "reason": "open"}})],
            )
            .expect("arch w")
            .get(0);

        // Commit a control event after tx_w started (MIRROR snapshot captures it while safe_xid stays below tx_w).
        let id_ctrl: i64 = conn_ctrl
            .query_one(
                "select spawn_control_record($1)",
                &[&json!({"type": "mission.halted", "id": 950, "reason": "while worker open"})],
            )
            .expect("halted")
            .get(0);

        // Start monitor while tx_w is still open.
        let mut monitor = super::monitor();
        monitor.check(store).expect("start check while worker open");
        assert_eq!(monitor.control_after, monitor.watermark_pos());
        assert!(
            monitor.control_after.event_id < id_w && monitor.control_after.event_id < id_ctrl,
            "cursors {:?} must remain below open worker ({id_w}) and concurrent ctrl ({id_ctrl})",
            monitor.control_after
        );
        assert!(
            monitor.mirror_snapshot.is_some(),
            "mirror_snapshot must guard against re-folding {id_ctrl}"
        );

        // Commit tx_w: next check must see clock advance past tx_w and read archive_failed,
        // without replaying id_ctrl.
        tx_w.commit().expect("commit tx_w");
        monitor.check(store).expect("check after worker commit");

        let rows = store.alerts(0).expect("alerts");
        let keys: Vec<&str> = rows
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|row| row["key"].as_str())
            .collect();
        assert_eq!(
            keys.iter()
                .filter(|k| **k == format!("mission_halted:950:{id_ctrl}"))
                .count(),
            1,
            "{keys:?}"
        );
        assert!(
            keys.contains(&format!("archive_failed:agent_w:nat_w:{id_w}").as_str()),
            "{keys:?}"
        );
    });
}

#[test]
fn monitor_start_and_check_deliver_early_xid_for_update_control_writer_without_double_fold() {
    in_schema("alerts_cli_early_xid", |store| {
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect("SPAWN_TEST_DATABASE_URL");
        let (mut setup, mut conn_w, mut conn_r, mut conn_s) = (
            schema_conn(store, &url),
            schema_conn(store, &url),
            schema_conn(store, &url),
            schema_conn(store, &url),
        );
        for id in [960, 961] {
            setup
                .query_one(
                    "select spawn_control_record($1)",
                    &[&json!({"type": "mission.added", "id": id, "text": format!("m{id}"), "origin": "human"})],
                )
                .expect("seed mission");
        }
        setup
            .batch_execute("select spawn_control_refold()")
            .expect("refold");

        let mut tx_w = conn_w.transaction().expect("tx_w");
        let _id_w = tx_append_note(&mut tx_w, "agent_w", "sess_cli_early_w");

        let mut tx_r = conn_r.transaction().expect("tx_r");
        let _: i64 = tx_r
            .query_one(
                "select id from mission_missions where id = 960 for update",
                &[],
            )
            .expect("for update 960")
            .get(0);

        let id_s: i64 = conn_s
            .query_one(
                "select spawn_control_record($1)",
                &[&json!({"type": "mission.halted", "id": 961, "reason": "s_before_start"})],
            )
            .expect("halted s")
            .get(0);

        let mut monitor = super::monitor();
        monitor.check(store).expect("start while w and r open");

        let id_r: i64 = tx_r
            .query_one(
                "select spawn_control_record($1)",
                &[&json!({"type": "mission.halted", "id": 960, "reason": "r_early_xid"})],
            )
            .expect("halted r")
            .get(0);
        tx_r.commit().expect("commit tx_r");
        assert!(id_s < id_r, "expected id_s ({id_s}) < id_r ({id_r})");

        monitor.check(store).expect("check while w still open");
        tx_w.commit().expect("commit tx_w");
        monitor.check(store).expect("check after commits");

        let keys: Vec<String> = store
            .alerts(0)
            .expect("alerts")
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|row| row["key"].as_str().map(str::to_string))
            .collect();
        assert_eq!(
            keys.iter()
                .filter(|k| **k == format!("mission_halted:960:{id_r}"))
                .count(),
            1,
            "early-XID control record R must be delivered once: {keys:?}"
        );
        assert_eq!(
            keys.iter()
                .filter(|k| **k == format!("mission_halted:961:{id_s}"))
                .count(),
            1,
            "mirror-folded control record S must not fold twice: {keys:?}"
        );
    });
}

/// Objective 166: the window both `--once --json` and /api/alerts
/// answer folds the notices (every row kept, each but a subject's
/// newest superseded by its next one), and `--once` in text shows
/// each subject's newest with how many came before.
#[test]
fn the_window_folds_notices_and_the_text_shows_each_subjects_newest() {
    in_schema("window_fold", |store| {
        let fire = |key: &str, kind: &str, subject: &str, text: &str, notice: bool| {
            store
                .alert_record(&json!({
                    "type": "alert.fired", "key": key, "kind": kind,
                    "subject": subject, "evidence": {}, "text": text,
                    "notice": notice,
                }))
                .expect("fire");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        fire(
            "memory_low:1",
            "memory_low",
            "host",
            "MemAvailable is low",
            false,
        );
        for (event, state) in [(10, "assigned"), (12, "reported"), (11, "delivered")] {
            fire(
                &format!("task_state:7:{event}"),
                "task_state",
                "task #7",
                &format!("task #7 {state}"),
                true,
            );
        }
        fire(
            "task_state:8:15",
            "task_state",
            "task #8",
            "task #8 assigned",
            true,
        );
        let window = super::super::window(store, Some("1d")).expect("the window");
        let rows = window.as_array().expect("an array");
        assert_eq!(rows.len(), 5, "every row kept: {window}");
        let mut folded: Vec<(String, Value)> = rows
            .iter()
            .map(|row| {
                (
                    row["key"].as_str().expect("a key").to_string(),
                    row.get("superseded_by").cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        folded.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            folded,
            [
                ("memory_low:1".to_string(), Value::Null),
                ("task_state:7:10".to_string(), json!("task_state:7:11")),
                ("task_state:7:11".to_string(), json!("task_state:7:12")),
                ("task_state:7:12".to_string(), Value::Null),
                ("task_state:8:15".to_string(), Value::Null),
            ]
        );
        let lines = super::super::cli::lines(rows);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].starts_with("open memory_low host "), "{lines:?}");
        assert!(
            lines[1].starts_with("notice task_state task #7 ")
                && lines[1].ends_with("task #7 reported · 2 earlier"),
            "{lines:?}"
        );
        assert!(lines[2].ends_with("task #8 assigned"), "{lines:?}");
    });
}

/// An open agent_stuck says when its session was last scored, read
/// with the window: an unscored judgement after it (a judge that is
/// down) leaves that time where it was.
#[test]
fn an_open_stuck_alert_carries_the_time_of_its_sessions_last_score() {
    in_schema("stuck_scored_at", |store| {
        let mut session = Session::new("scored");
        session.started(store);
        let stuck = session.judged(store, Some(0.7));
        let scored_at = store.alert_observations().expect("the judgements")[0]["at_ms"]
            .as_i64()
            .expect("its time");
        store
            .alert_record(&json!({
                "type": "alert.fired", "key": format!("agent_stuck:session_scored:{stuck}"),
                "kind": "agent_stuck", "subject": "session_scored",
                "evidence": {"stuck": 0.7, "event_id": stuck},
                "text": "session_scored is stuck (0.70): UNKNOWN", "notice": false,
            }))
            .expect("fire");
        std::thread::sleep(std::time::Duration::from_millis(5));
        session.judged(store, None);
        let window = store.alerts(0).expect("the window");
        assert_eq!(window[0]["scored_at_ms"], scored_at, "{window}");
        assert!(super::super::cli::line(&window[0]).contains("(last scored "));
    });
}

/// A loop that starts after the session ended, its latest scored
/// judgement stuck: nothing fires. And an alert already open on a
/// judgement made after the end (one fired before this rule) clears
/// at that end.
#[test]
fn an_ended_session_fires_nothing_and_its_open_alert_clears() {
    in_schema("stuck_ended", |store| {
        let mut session = Session::new("worker_done");
        session.started(store);
        let end = session.ended(store, EndCause::Exited);
        let stuck = session.judged(store, Some(0.9));
        let mut fresh = monitor();
        assert!(
            observe(&mut fresh, store).is_empty(),
            "an ended session fires nothing"
        );

        let key = format!("agent_stuck:session_worker_done:{stuck}");
        let mut monitor = monitor();
        commit(
            &mut monitor,
            &[Event::Fire {
                key: key.clone(),
                kind: "agent_stuck",
                subject: "session_worker_done".to_string(),
                evidence: json!({}),
                text: String::new(),
                notice: false,
            }],
        );
        assert_eq!(
            cleared_by(&observe(&mut monitor, store)),
            [(key, json!({"event_id": end, "cause": "exited"}))]
        );
    });
}

/// Issue #80 defect 2 on a store, through the loop's own checks: a
/// stuck alert judged stale through the real writer is the only
/// `agent_stuck` of its session while its stretch lasts, whatever
/// new judgements and restarts of the step follow; a score under
/// 0.5 ends the stretch and the next stuck one fires; judged false,
/// a restart of the execution (no pass between its end and the new
/// start) is a new stretch too.
#[test]
fn a_judged_stuck_alert_fires_no_more_in_its_stretch_across_a_restart() {
    in_schema("stuck_judged_hold", |store| {
        let alerts = || -> Vec<String> {
            let rows = store.alert_rows().expect("the rows");
            rows["rows"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["kind"] == "agent_stuck")
                .filter_map(|row| row["key"].as_str().map(str::to_string))
                .collect()
        };
        let check = |monitor: &mut Monitor| {
            monitor.check(store).expect("the step checks");
        };
        let mut session = Session::new("worker_held");
        session.started(store);
        let first = session.judged(store, Some(0.9));
        let mut step = monitor();
        check(&mut step);
        let key = format!("agent_stuck:session_worker_held:{first}");
        assert_eq!(alerts(), [key.as_str()]);
        store.alert_judge(&key, "stale").expect("judged");
        check(&mut step);
        for _ in 0..3 {
            session.judged(store, Some(0.9));
            check(&mut step);
        }
        assert_eq!(alerts(), [key.as_str()], "held while it runs");

        drop(step);
        let mut step = monitor();
        check(&mut step);
        session.judged(store, Some(0.9));
        check(&mut step);
        assert_eq!(alerts(), [key.as_str()], "held across a restart");

        session.judged(store, Some(0.2));
        check(&mut step);
        let second = session.judged(store, Some(0.9));
        check(&mut step);
        let again = format!("agent_stuck:session_worker_held:{second}");
        assert_eq!(alerts(), [key.clone(), again.clone()], "a new stretch");

        store.alert_judge(&again, "false").expect("judged");
        check(&mut step);
        session.judged(store, Some(0.9));
        check(&mut step);
        assert_eq!(alerts().len(), 2, "held");
        session.ended(store, EndCause::Stopped);
        session.started(store);
        let third = session.judged(store, Some(0.9));
        check(&mut step);
        assert_eq!(
            alerts(),
            [
                key,
                again,
                format!("agent_stuck:session_worker_held:{third}")
            ],
            "a fresh execution is a new stretch"
        );
    });
}

/// Review 519-a F1 on a store: a judged stretch that ended while the
/// loop ran (a score under 0.5, or a rules judgement with no
/// `stuck`, read by the running step) is not held again when the
/// loop restarts from the judged row, so a new stuck stretch begun
/// while the loop was down fires once at the restart. One that
/// ended while the loop was down too, and one still stuck since
/// its alert (a calm before it), are covered as well: the first
/// fires, the second stays held.
#[test]
fn a_stuck_stretch_ended_while_the_loop_ran_is_not_held_again_at_a_restart() {
    in_schema("stuck_judged_ended", |store| {
        let alerts = |session: &str| -> usize {
            let rows = store.alert_rows().expect("the rows");
            rows["rows"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["kind"] == "agent_stuck" && row["subject"] == session)
                .count()
        };
        let check = |monitor: &mut Monitor| {
            monitor.check(store).expect("the step checks");
        };
        // Calm, rules, both seen by the running step; quiet, the
        // calm while the loop is down; held, stuck throughout.
        let mut calm = Session::new("worker_calm");
        let mut rules = Session::new("worker_rules");
        let mut quiet = Session::new("worker_quiet");
        let mut held = Session::new("worker_still");
        let mut step = monitor();
        for session in [&mut calm, &mut rules, &mut quiet, &mut held] {
            session.started(store);
            // A calm before the alert's judgement ends nothing it
            // holds.
            session.judged(store, Some(0.1));
            let first = session.judged(store, Some(0.9));
            check(&mut step);
            let key = format!("agent_stuck:session_{}:{first}", session.name);
            store.alert_judge(&key, "false").expect("judged");
        }
        check(&mut step);
        calm.judged(store, Some(0.1));
        rules.judged(store, None);
        check(&mut step);
        for session in [&calm, &rules, &quiet, &held] {
            assert_eq!(alerts(&format!("session_{}", session.name)), 1);
        }
        drop(step);

        quiet.judged(store, Some(0.1));
        for session in [&mut calm, &mut rules, &mut quiet, &mut held] {
            session.judged(store, Some(0.9));
        }
        let mut step = monitor();
        check(&mut step);
        for _ in 0..3 {
            for session in [&mut calm, &mut rules, &mut quiet, &mut held] {
                session.judged(store, Some(0.9));
            }
            check(&mut step);
        }
        assert_eq!(alerts("session_worker_calm"), 2, "a calm the step read");
        assert_eq!(
            alerts("session_worker_rules"),
            2,
            "a rules judgement it read"
        );
        assert_eq!(
            alerts("session_worker_quiet"),
            2,
            "a calm while it was down"
        );
        assert_eq!(alerts("session_worker_still"), 1, "a stretch with no end");
    });
}

/// One record with the key its producer gives it.
fn keyed(
    store: &PostgresStore,
    session: &str,
    execution: &str,
    source: Source,
    key: &str,
    kind: EventKind,
) -> i64 {
    let appended = store
        .append(NewEvent {
            agent_id: AgentId::new(format!("agent_{session}")).expect("valid"),
            session_id: SessionId::new(format!("session_{session}")).expect("valid"),
            execution_id: Some(ExecutionId::new(execution.to_string()).expect("valid")),
            source,
            source_event_id: Some(key.to_string()),
            kind,
        })
        .expect("append succeeds");
    i64::try_from(appended.record.position.0).expect("an id")
}

/// A person's input into `session` (`key` its idempotency key).
fn input(store: &PostgresStore, session: &str, key: &str, text: &str) -> CommandId {
    use spawn_core::command::{CommandAction, Submission};
    use spawn_core::id::{IdempotencyKey, Principal};
    use spawn_core::port::CommandQueue;
    store
        .submit(
            &Principal::new("human").expect("principal"),
            &Submission {
                agent_id: AgentId::new(format!("agent_{session}")).expect("agent"),
                session_id: SessionId::new(format!("session_{session}")).expect("session"),
                idempotency_key: IdempotencyKey::new(key).expect("key"),
                action: CommandAction::Input {
                    text: text.to_string(),
                    tags: Vec::new(),
                },
            },
        )
        .expect("submit")
}

/// The Bridge's records of typing `command` into `execution`:
/// `message.typed` when the text carried the marker, then `typing`
/// and `typed`.
fn typed(store: &PostgresStore, session: &str, execution: &str, command: CommandId, marked: bool) {
    use spawn_core::event::CommandStep;
    let id = command.0;
    if marked {
        keyed(
            store,
            session,
            execution,
            Source::Bridge,
            &format!("cmd_{id}:message"),
            EventKind::MessageTyped {
                command_id: command,
            },
        );
    }
    for (step, name) in [
        (CommandStep::Typing, "typing"),
        (CommandStep::Typed, "typed"),
    ] {
        keyed(
            store,
            session,
            execution,
            Source::Bridge,
            &format!("cmd_{id}:{name}"),
            EventKind::CommandStepped {
                command_id: command,
                step,
                workspace: None,
            },
        );
    }
}

/// The transcript's line `line` took `command`.
fn taken(store: &PostgresStore, session: &str, execution: &str, line: &str, id: u64) {
    taken_at(store, session, execution, line, id);
}

/// [`taken`], and the time the records hold for it.
fn taken_at(store: &PostgresStore, session: &str, execution: &str, line: &str, id: u64) -> i64 {
    store
        .append(NewEvent {
            agent_id: AgentId::new(format!("agent_{session}")).expect("valid"),
            session_id: SessionId::new(format!("session_{session}")).expect("valid"),
            execution_id: Some(ExecutionId::new(execution.to_string()).expect("valid")),
            source: Source::Claude,
            source_event_id: Some(format!("{line}:taken:{id}")),
            kind: EventKind::MessageTaken {
                command_id: CommandId(id),
            },
        })
        .expect("append succeeds")
        .record
        .recorded_at
        .0
}

/// The clearings among `events`, by key, in key order.
fn clears_of_messages(events: &[Event]) -> Vec<(String, Value)> {
    let mut clears: Vec<(String, Value)> = events
        .iter()
        .filter_map(|event| match event {
            Event::Clear { key, evidence } => Some((key.clone(), evidence.clone())),
            Event::Fire { .. } | Event::Update { .. } => None,
        })
        .collect();
    clears.sort_by(|a, b| a.0.cmp(&b.0));
    clears
}

fn turn_ended(store: &PostgresStore, session: &str, execution: &str, line: &str) -> i64 {
    keyed(
        store,
        session,
        execution,
        Source::Claude,
        line,
        EventKind::TurnStopped {
            input_tokens: None,
            output_tokens: None,
        },
    )
}

/// A monitor whose messages are due at once.
fn prompt_monitor() -> Monitor {
    let mut settings = super::settings();
    settings.message_taken_ms = 0;
    Monitor::with(settings)
}

/// The step's own reading of the messages: the commands after the
/// last it saw, its pending messages and its open alerts'.
fn read(monitor: &mut Monitor, store: &PostgresStore) -> Vec<Event> {
    let mut out = Vec::new();
    let mut lines = Vec::new();
    let now = store.now_ms().expect("the clock");
    monitor.read_messages(store, now, &mut out, &mut lines);
    assert!(lines.is_empty(), "{lines:?}");
    decided(monitor, out)
}

/// The commands of one session, as an older Spawn and this one left
/// them: `old`, typed with no marker before any loop typed markers;
/// `answered`, taken twice and answered after its first taking;
/// `deaf`, typed and never taken; `untyped`, never typed. All four
/// carry the same text.
struct Messages {
    worker: Session,
    old: CommandId,
    answered: CommandId,
    deaf: CommandId,
    untyped: CommandId,
    refused: CommandId,
}

const MSG_EXECUTION: &str = "exec_msg_1";

fn messages_world(store: &PostgresStore) -> Messages {
    let session = "msg";
    let mut worker = Session::new(session);
    let old = input(store, session, "old", "same text");
    worker.started(store);
    typed(store, session, MSG_EXECUTION, old, false);
    store
        .host_record(&json!({"type": "host.messages_marked", "started_at_ms": 1}))
        .expect("the first marking loop");
    finish(store, old, &Outcome::Succeeded);
    // The first message the transcript holds: from then on the
    // session's messages are tracked.
    let answered = input(store, session, "answered", "same text");
    typed(store, session, MSG_EXECUTION, answered, true);
    taken(store, session, MSG_EXECUTION, "u1", answered.0);
    taken(store, session, MSG_EXECUTION, "u1-again", answered.0);
    turn_ended(store, session, MSG_EXECUTION, "t1");
    finish(store, answered, &Outcome::Succeeded);
    // One the Bridge refused before typing it, which a loop sends
    // again as a new command.
    let refused = input(store, session, "refused", "same text");
    finish(
        store,
        refused,
        &Outcome::Failed("pane state Busy does not accept input".to_string()),
    );
    let deaf = input(store, session, "deaf", "same text");
    let untyped = input(store, session, "untyped", "same text");
    typed(store, session, MSG_EXECUTION, deaf, true);
    Messages {
        worker,
        old,
        answered,
        deaf,
        untyped,
        refused,
    }
}

/// Claim `command` (the oldest unfinished one) and finish it.
fn finish(store: &PostgresStore, command: CommandId, outcome: &Outcome) {
    use spawn_core::port::CommandQueue;
    let claimed = store
        .claim("tester", std::time::Duration::from_mins(1))
        .expect("claim")
        .expect("a command");
    assert_eq!(claimed.command_id, command);
    store.finish(&claimed, outcome).expect("finish");
}

/// Each command's message read by its id from the records, by the
/// commands API: answered and taken twice; typed and not taken; never
/// typed and not taken; an older Spawn's, typed and never not taken.
/// The first marking loop's record is written once.
#[test]
fn each_command_reads_its_message_by_its_id() {
    in_schema("messages_read", |store| {
        let world = messages_world(store);
        let again = store
            .host_record(&json!({"type": "host.messages_marked", "started_at_ms": 2}))
            .expect("a later loop");
        let first = store
            .host_record(&json!({"type": "host.messages_marked", "started_at_ms": 3}))
            .expect("and another");
        assert_eq!(first, again, "the first record stands");
        let commands = store
            .commands_json("session_msg", 50, 0)
            .expect("the commands");
        let message = |id: CommandId| {
            commands
                .as_array()
                .expect("an array")
                .iter()
                .find(|command| command["command_id"] == json!(id.0))
                .expect("the command")["message"]
                .clone()
        };
        let answer = message(world.answered);
        assert_eq!(answer["state"], "answered", "{answer}");
        assert_eq!(answer["taken"], 2);
        assert_eq!(answer["not_taken"], false);
        assert!(answer["typed_at_ms"].as_i64() <= answer["taken_at_ms"].as_i64());
        assert!(answer["taken_at_ms"].as_i64() <= answer["answered_at_ms"].as_i64());
        let mut names: Vec<String> = answer
            .as_object()
            .map(|fields| fields.keys().cloned().collect())
            .unwrap_or_default();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "acted",
                "acted_at_ms",
                "answered_at_ms",
                "not_taken",
                "state",
                "taken",
                "taken_at_ms",
                "typed_at_ms"
            ]
        );
        assert_eq!(answer["acted"], Value::Null, "never acked: {answer}");
        let deaf = message(world.deaf);
        assert_eq!(
            (&deaf["state"], &deaf["not_taken"], &deaf["taken"]),
            (&json!("typed"), &json!(true), &json!(0)),
            "{deaf}"
        );
        assert_eq!(deaf["answered_at_ms"], Value::Null);
        let never = message(world.untyped);
        assert_eq!(
            (&never["state"], &never["not_taken"], &never["typed_at_ms"]),
            (&json!("recorded"), &json!(true), &Value::Null),
            "{never}"
        );
        let refused = message(world.refused);
        assert_eq!(
            (&refused["state"], &refused["not_taken"]),
            (&json!("recorded"), &json!(false)),
            "one refused before typing is no message not taken: {refused}"
        );
        let older = message(world.old);
        assert_eq!(
            (&older["state"], &older["not_taken"]),
            (&json!("typed"), &json!(false)),
            "an older Spawn's input is never not taken: {older}"
        );
        // Within its bound, none is not taken yet.
        let patient = store
            .commands_json("session_msg", 50, 3_600_000)
            .expect("the commands");
        assert!(
            patient
                .as_array()
                .into_iter()
                .flatten()
                .all(|command| command["message"]["not_taken"] == false),
            "{patient}"
        );
    });
}

/// S17 and issue #66 Part 1: a transcript line read after `deaf` was
/// typed suppresses its alert and leaves no pending bound. `silent`,
/// typed after that line, has none read since: it still fires, and its
/// text says whether the agent took it is unknown, and why (Spawn not
/// reading the transcript, or nothing written).
#[test]
fn a_typed_message_not_taken_says_whether_spawn_read_the_transcript_since() {
    in_schema("messages_read_since", |store| {
        let world = messages_world(store);
        let deaf = world.deaf;
        // Recorded after the typing, at a later millisecond.
        std::thread::sleep(std::time::Duration::from_millis(20));
        turn_ended(store, "msg", MSG_EXECUTION, "t-after-deaf");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let silent = input(store, "msg", "silent", "same text");
        typed(store, "msg", MSG_EXECUTION, silent, true);
        let mut monitor = prompt_monitor();
        let fired = read(&mut monitor, store);
        assert!(
            message_alert(&fired, deaf).is_none(),
            "the moved transcript suppresses the false positive: {fired:?}"
        );
        assert!(
            !monitor
                .pending
                .contains_key(&i64::try_from(deaf.0).expect("an id")),
            "the suppressed message is not pending"
        );
        let (unread, unread_text) = fired
            .iter()
            .find_map(|event| match event {
                Event::Fire {
                    key,
                    evidence,
                    text,
                    ..
                } if *key == format!("message_not_taken:{}", silent.0) => {
                    Some((evidence.clone(), text.clone()))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("an alert for {}: {fired:?}", silent.0));
        assert_eq!(unread["read_since_typed"], 0);
        assert!(
            unread_text.contains(
                "Spawn has read no line of agent_msg's transcript since the typing: \
                         whether agent_msg took it is unknown. Either Spawn is not reading that \
                         transcript (the Bridge follows it), or the engine has written nothing since"
            ),
            "{unread_text}"
        );
        assert!(!unread_text.contains("has not taken"), "{unread_text}");
    });
}

/// With the real, non-zero bound, transcript movement before the first
/// reading suppresses a typed message immediately rather than leaving
/// it pending. With no movement at that first pre-due reading it stays
/// pending; movement while pending suppresses it when its bound falls
/// due and it is read again.
#[test]
fn typed_messages_are_suppressed_before_due_or_rechecked_at_their_bound() {
    in_schema_with_client("messages_pre_due", |store, client| {
        let _early_session = marked_session(store, "early");
        let early = input(store, "early", "early-message", "a");
        typed(store, "early", "exec_early_1", early, true);
        turn_ended(store, "early", "exec_early_1", "early-transcript");
        let early_id = i64::try_from(early.0).expect("an id");
        let mut immediate = Monitor::with(super::settings());
        let events = read(&mut immediate, store);
        assert!(message_alert(&events, early).is_none(), "{events:?}");
        assert!(
            !immediate.pending.contains_key(&early_id),
            "already moved before the first pre-due read: {:?}",
            immediate.pending
        );

        let _pending_session = marked_session(store, "pending");
        let pending = input(store, "pending", "pending-message", "b");
        typed(store, "pending", "exec_pending_1", pending, true);
        let pending_id = i64::try_from(pending.0).expect("an id");
        let mut waiting = Monitor::with(super::settings());
        assert!(read(&mut waiting, store).is_empty());
        let due = waiting.pending.get(&pending_id).copied();
        assert!(
            due.is_some_and(|due| due > store.now_ms().expect("the clock")),
            "a real non-zero bound is still pending: {due:?}"
        );

        // The transcript moves only after that zero-count reading.
        turn_ended(store, "pending", "exec_pending_1", "pending-transcript");
        // Age the command past its bound instead of sleeping for it.
        client
            .execute(
                "update spawn_commands set created_at_ms = created_at_ms - $2
                          where id = $1",
                &[&pending_id, &(super::settings().message_taken_ms + 1_000)],
            )
            .expect("put the pending message at its bound");
        // The clock advancing would wake this cached bound too.
        waiting.pending.insert(pending_id, 0);
        waiting.messages_due = Some(0);
        let events = read(&mut waiting, store);
        assert!(message_alert(&events, pending).is_none(), "{events:?}");
        assert!(
            !waiting.pending.contains_key(&pending_id),
            "the due reading sees the transcript movement: {:?}",
            waiting.pending
        );
    });
}

/// Issue #66 Part 1: an open alert fires with no line read since its
/// typing, then an incremental read that has only a new transcript
/// event (no taking or execution end) finds it and clears it with the
/// positive count.
#[test]
fn an_open_message_not_taken_clears_when_only_its_transcript_moves() {
    in_schema("messages_transcript_clear", |store| {
        let _session = marked_session(store, "moved");
        let missed = input(store, "moved", "missed", "a");
        typed(store, "moved", "exec_moved_1", missed, true);
        let id = i64::try_from(missed.0).expect("an id");
        let mut monitor = prompt_monitor();
        let fired = read(&mut monitor, store);
        assert_eq!(fires(&fired), [format!("message_not_taken:{id}")]);
        commit(&mut monitor, &fired);
        assert!(read(&mut monitor, store).is_empty(), "still open");

        // Make the new event's recorded time unambiguously at or after
        // this watermark. Nothing else is appended with it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let since = store.now_ms().expect("the clock");
        std::thread::sleep(std::time::Duration::from_millis(20));
        turn_ended(store, "moved", "exec_moved_1", "transcript-after-alert");
        let incremental = store
            .alert_messages_since(0, monitor.messages_after, &[], &[id], since)
            .expect("the incremental messages");
        let rows = incremental["messages"].as_array().expect("messages");
        assert_eq!(rows.len(), 1, "{incremental}");
        assert_eq!(rows[0]["command_id"], json!(id));
        assert_eq!(rows[0]["read_since_typed"], json!(1));

        let cleared = read(&mut monitor, store);
        assert_eq!(
            clears_of_messages(&cleared),
            [(
                format!("message_not_taken:{id}"),
                json!({"read_since_typed": 1}),
            )],
            "{cleared:?}"
        );
        commit(&mut monitor, &cleared);
        assert!(read(&mut monitor, store).is_empty(), "cleared once");
    });
}

/// The alert fires for the two not taken (whether typed in its
/// evidence), once; the one taken later clears, and so does the deaf
/// one before it (objective 138: a later message of its session was
/// taken, `later_taken`), so the session's end clears nothing; a
/// fresh step then fires nothing. Before 138 the deaf one stayed open
/// until the session's end.
#[test]
fn a_message_not_taken_is_one_alert_until_taken_or_its_session_ends() {
    in_schema("messages_alert", |store| {
        let mut world = messages_world(store);
        let (deaf, untyped) = (world.deaf, world.untyped);
        let mut monitor = prompt_monitor();
        let fired = read(&mut monitor, store);
        assert_eq!(
            fires(&fired),
            [
                format!("message_not_taken:{}", deaf.0),
                format!("message_not_taken:{}", untyped.0)
            ]
        );
        let evidence = |id: CommandId| {
            fired
                .iter()
                .find_map(|event| match event {
                    Event::Fire {
                        key,
                        evidence,
                        subject,
                        ..
                    } if *key == format!("message_not_taken:{}", id.0) => {
                        Some((subject.clone(), evidence.clone()))
                    }
                    _ => None,
                })
                .expect("its alert")
        };
        let (subject, deaf_evidence) = evidence(deaf);
        assert_eq!(subject, "session_msg");
        assert_eq!(deaf_evidence["command"], json!(deaf.0));
        assert_eq!(deaf_evidence["agent_id"], "agent_msg");
        assert_eq!(deaf_evidence["typed"], true);
        assert_eq!(
            deaf_evidence["read_since_typed"], 0,
            "no transcript line recorded since it was typed"
        );
        assert_eq!(evidence(untyped).1["typed"], false);
        assert_eq!(evidence(untyped).1["read_since_typed"], Value::Null);
        commit(&mut monitor, &fired);
        assert!(read(&mut monitor, store).is_empty(), "once");

        // The untyped one is typed and taken: its alert clears, and
        // the deaf one's before it (a later message taken).
        typed(store, "msg", MSG_EXECUTION, untyped, true);
        let at = taken_at(store, "msg", MSG_EXECUTION, "u2", untyped.0);
        let cleared = read(&mut monitor, store);
        assert_eq!(
            clears_of_messages(&cleared),
            [
                (
                    format!("message_not_taken:{}", deaf.0),
                    json!({"later_taken": untyped.0, "taken_at_ms": at})
                ),
                (
                    format!("message_not_taken:{}", untyped.0),
                    json!({"taken": 1, "taken_at_ms": at})
                ),
            ],
            "{cleared:?}"
        );
        commit(&mut monitor, &cleared);

        // The session ends: nothing is left open to clear.
        world.worker.ended(store, EndCause::Stopped);
        let ended = read(&mut monitor, store);
        assert!(ended.is_empty(), "{ended:?}");
        assert!(read(&mut monitor, store).is_empty());
        // A fresh step finds nothing to fire for an ended session.
        assert!(read(&mut prompt_monitor(), store).is_empty());
    });
}

/// A live session `name` (execution `exec_<name>_1`) whose
/// transcript already holds a marker: a first input typed and
/// taken, after the first marking loop started. Its messages from
/// then on are tracked.
fn marked_session(store: &PostgresStore, name: &'static str) -> Session {
    let mut session = Session::new(name);
    session.started(store);
    store
        .host_record(&json!({"type": "host.messages_marked", "started_at_ms": 1}))
        .expect("the first marking loop");
    let execution = format!("exec_{name}_1");
    let first = input(store, name, &format!("{name}-first"), "hello");
    typed(store, name, &execution, first, true);
    taken(store, name, &execution, &format!("{name}-u0"), first.0);
    session
}

/// The alert (fire or clear) of `id` among `events`.
fn message_alert(events: &[Event], id: CommandId) -> Option<&Event> {
    events
        .iter()
        .find(|event| event.key() == format!("message_not_taken:{}", id.0))
}

/// Objective 138: a message whose marker was missed fires; two later
/// ones of its session taken clear it, the evidence naming the first
/// taking (`later_taken`, its time); a message after those, not
/// taken, fires and stays open, nothing later being taken; the
/// session's end clears it.
#[test]
fn a_message_not_taken_clears_when_a_later_one_is_taken() {
    in_schema("messages_later_taken", |store| {
        let mut world = marked_session(store, "later");
        let exec = "exec_later_1";
        let missed = input(store, "later", "missed", "a");
        typed(store, "later", exec, missed, true);
        let mut monitor = prompt_monitor();
        let fired = read(&mut monitor, store);
        assert_eq!(fires(&fired), [format!("message_not_taken:{}", missed.0)]);
        commit(&mut monitor, &fired);
        assert!(read(&mut monitor, store).is_empty(), "once");

        // The agent goes on: two later messages, both taken before
        // the step reads again.
        let next = input(store, "later", "next", "b");
        let after = input(store, "later", "after", "c");
        typed(store, "later", exec, next, true);
        typed(store, "later", exec, after, true);
        let first = taken_at(store, "later", exec, "u-next", next.0);
        std::thread::sleep(std::time::Duration::from_millis(20));
        taken(store, "later", exec, "u-after", after.0);
        let cleared = read(&mut monitor, store);
        assert_eq!(
            clears_of_messages(&cleared),
            [(
                format!("message_not_taken:{}", missed.0),
                json!({"later_taken": next.0, "taken_at_ms": first})
            )],
            "{cleared:?}"
        );
        assert!(fires(&cleared).is_empty(), "{cleared:?}");
        commit(&mut monitor, &cleared);

        // One after those, never taken, nothing later taken: it
        // fires and stays open.
        let last = input(store, "later", "last", "d");
        typed(store, "later", exec, last, true);
        let fired = read(&mut monitor, store);
        assert_eq!(fires(&fired), [format!("message_not_taken:{}", last.0)]);
        commit(&mut monitor, &fired);
        assert!(read(&mut monitor, store).is_empty(), "still open");
        let message = store
            .commands_json("session_later", 10, 0)
            .expect("the commands");
        let row = message
            .as_array()
            .into_iter()
            .flatten()
            .find(|command| command["command_id"] == json!(last.0))
            .expect("the last command");
        assert_eq!(row["message"]["not_taken"], true, "{row}");

        // Its session's end clears it.
        world.ended(store, EndCause::Stopped);
        let ended = read(&mut monitor, store);
        assert!(
            matches!(&ended[..], [Event::Clear { key, evidence }]
                if *key == format!("message_not_taken:{}", last.0)
                    && evidence["ended"] == true),
            "{ended:?}"
        );
    });
}

/// Objective 138: a message whose later one of its session was taken
/// before it fell due never fires, and leaves the pending set.
#[test]
fn a_message_whose_later_one_was_taken_first_never_fires() {
    in_schema("messages_later_first", |store| {
        let _world = marked_session(store, "first");
        let exec = "exec_first_1";
        let missed = input(store, "first", "missed", "a");
        typed(store, "first", exec, missed, true);
        // Read within its bound: pending, nothing fired.
        let mut monitor = Monitor::with(super::settings());
        assert!(read(&mut monitor, store).is_empty());
        assert!(
            monitor
                .pending
                .contains_key(&(i64::try_from(missed.0).expect("an id")))
        );
        let next = input(store, "first", "next", "b");
        typed(store, "first", exec, next, true);
        taken(store, "first", exec, "u-next", next.0);
        // Due at once from here on: still nothing.
        let mut prompt = prompt_monitor();
        let fired = read(&mut prompt, store);
        assert!(message_alert(&fired, missed).is_none(), "{fired:?}");
        assert!(fired.is_empty(), "{fired:?}");
        assert!(prompt.pending.is_empty(), "{:?}", prompt.pending);
        // A restarted step reads it again and fires nothing either.
        assert!(read(&mut prompt_monitor(), store).is_empty());
    });
}

/// Objective 138 (rev-f R1 F1, N1): another session's later taking
/// neither clears an open alert nor keeps one from firing; an untyped
/// message fires though a later message of its session was taken
/// (it is behind nothing the agent took).
#[test]
fn a_later_taking_of_another_session_or_before_the_typing_counts_for_nothing() {
    in_schema("messages_later_other", |store| {
        let _own = marked_session(store, "own");
        let _other = marked_session(store, "other");
        let _behind = marked_session(store, "behind");
        let missed = input(store, "own", "missed", "a");
        typed(store, "own", "exec_own_1", missed, true);
        // Another session takes a later command before the read.
        let elsewhere = input(store, "other", "elsewhere", "b");
        typed(store, "other", "exec_other_1", elsewhere, true);
        taken(store, "other", "exec_other_1", "u-else", elsewhere.0);
        // An untyped message, and a later one of its session typed
        // and taken.
        let untyped = input(store, "behind", "untyped", "c");
        let next = input(store, "behind", "next", "d");
        typed(store, "behind", "exec_behind_1", next, true);
        taken(store, "behind", "exec_behind_1", "u-next", next.0);
        let mut monitor = prompt_monitor();
        let fired = read(&mut monitor, store);
        assert_eq!(
            fires(&fired),
            [
                format!("message_not_taken:{}", missed.0),
                format!("message_not_taken:{}", untyped.0)
            ],
            "{fired:?}"
        );
        commit(&mut monitor, &fired);
        // Another session takes again: the open one stays open.
        let again = input(store, "other", "again", "e");
        typed(store, "other", "exec_other_1", again, true);
        taken(store, "other", "exec_other_1", "u-again", again.0);
        // The untyped one's session takes again: it stays open.
        let more = input(store, "behind", "more", "f");
        typed(store, "behind", "exec_behind_1", more, true);
        taken(store, "behind", "exec_behind_1", "u-more", more.0);
        let read_again = read(&mut monitor, store);
        assert!(read_again.is_empty(), "{read_again:?}");
    });
}

/// The loop's own pass, twice, the second a restarted loop (a
/// session whose transcript held no marker yet tracks nothing): the
/// first records the alert of a message never taken, the restarted
/// one reads it back on start, fires nothing again, and clears it
/// when the message is taken.
#[test]
fn a_restarted_loop_reads_its_message_alert_back_and_clears_it_once() {
    in_schema("messages_restart", |store| {
        let session = "msg_restart";
        let mut worker = Session::new(session);
        worker.started(store);
        let execution = "exec_msg_restart_1";
        store
            .host_record(&json!({"type": "host.messages_marked", "started_at_ms": 1}))
            .expect("the first marking loop");
        // Its task, typed: until the transcript holds a marker, the
        // session's silence says nothing.
        let task = input(store, session, "task", "hello");
        typed(store, session, execution, task, true);
        let silent = store
            .commands_json(&format!("session_{session}"), 10, 0)
            .expect("the commands");
        assert!(
            silent
                .as_array()
                .into_iter()
                .flatten()
                .all(|command| command["message"]["not_taken"] == false),
            "{silent}"
        );
        taken(store, session, execution, "u0", task.0);
        // The next input is tracked, and the engine never takes it.
        let deaf = input(store, session, "deaf", "hello");
        typed(store, session, execution, deaf, true);
        let key = format!("message_not_taken:{}", deaf.0);
        let rows = |store: &PostgresStore| {
            store.alert_rows().expect("the alerts")["rows"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["key"] == json!(key))
                .map(|row| row["state"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
        };

        let mut first = prompt_monitor();
        first.check(store).expect("a pass");
        assert_eq!(rows(store), ["open"]);

        let mut restarted = prompt_monitor();
        restarted.check(store).expect("a restarted pass");
        assert!(restarted.is_open(&key), "read back on start");
        assert_eq!(rows(store), ["open"], "not fired again");

        taken(store, session, execution, "u1", deaf.0);
        restarted.next_reading_ms = 0;
        restarted.check(store).expect("a pass");
        assert_eq!(rows(store), ["cleared"]);
        restarted.next_reading_ms = 0;
        restarted.check(store).expect("a pass");
        assert_eq!(rows(store), ["cleared"], "cleared once");
    });
}

/// The two watchdog-1204 stall alert rows currently in the store.
fn watchdog_stall_rows(store: &PostgresStore) -> Vec<Value> {
    store.alert_rows().expect("the alert rows")["rows"]
        .as_array()
        .expect("rows array")
        .iter()
        .filter(|row| {
            matches!(
                row["kind"].as_str(),
                Some("task_revise_stalled" | "task_gate_wait_stalled")
            )
        })
        .cloned()
        .collect()
}

/// The stored key of one watchdog stall row for `task`.
fn watchdog_stall_key(rows: &[Value], kind: &str, task: i64) -> String {
    rows.iter()
        .find(|row| {
            row["kind"].as_str() == Some(kind) && row["evidence"]["task"].as_i64() == Some(task)
        })
        .map_or_else(
            || panic!("a {kind} row for task {task}"),
            |row| row["key"].as_str().unwrap_or_default().to_string(),
        )
}

/// 1 ms thresholds so any DB-clock advance past the state-entry time is due.
fn tight_stall_settings() -> Settings {
    Settings {
        revise_stall_ms: 1,
        reported_stall_ms: 1,
        ..super::settings()
    }
}

/// Read the `TASK_STALL_SINCE` entry time for one task.
fn stall_since_of(store: &PostgresStore, task: i64) -> i64 {
    let rows = store.alert_task_stall_since().expect("stall since rows");
    rows.as_array()
        .into_iter()
        .flatten()
        .find(|row| row["task_id"].as_i64() == Some(task))
        .and_then(|row| row["since_ms"].as_i64())
        .unwrap_or_else(|| panic!("a reconstructed since for task {task}"))
}

/// Watchdog-1204 item 2, end to end through the store and a real
/// `Monitor::check` step. The mission is gate-configured
/// (`mission_configure(..., Some(gate), "gate", ...)`, exactly as the owner
/// CLI writes it): a task left `reported` with no gate verdict and a task
/// left `revise` by a rejection both raise their stall alerts on the first
/// live pass with 1 ms thresholds.
///
/// Finding 7's restart-test self-comparison hazard is avoided by priming a
/// monitor on the EMPTY schema before any setup: that monitor's first real
/// check folds the scenario records live through `note_stall_entry`, and the
/// test asserts the in-memory fold's `reported_since_ms`/`revise_since_ms`
/// equal the `TASK_STALL_SINCE` SQL values (the SQL now times the run's
/// first record by `event_id`). Only the restarted monitor exercises the SQL
/// reconstruction path; it reads the two open rows back under the same keys
/// and fires neither again nor clears them.
#[test]
#[allow(clippy::too_many_lines)] // one ordered setup/fire/restart scenario; splitting would obscure the phase ordering
fn revise_and_reported_tasks_raise_stall_alerts_through_the_step_and_survive_restart() {
    in_schema("alerts_stalls_w1204", |store| {
        // Prime on the empty schema so the later live check is this monitor's
        // first folding pass over the scenario records (its start seeded
        // nothing and set the control frontier to zero).
        let mut live = Monitor::with(tight_stall_settings());
        live.check(store)
            .expect("priming check on the empty schema");

        let mission = store
            .mission_add(
                "watchdog stall reconstruction",
                &json!(["/data00/watchdog-1204/repo"]),
                "human",
            )
            .expect("mission added");
        // Finding 4: the gate-wait watch requires a gate. `mission_add`
        // leaves `mission_missions.gate` NULL; configure it exactly as
        // `spawn mission configure --gate <dir> --accept gate` does.
        store
            .mission_configure(
                mission,
                Some("/data00/watchdog-1204/gate"),
                "gate",
                None,
                None,
                &[],
            )
            .expect("mission configured with a gate");

        // Task A: assigned -> delivered -> reported, then no gate at all
        // (the loop-1/loop-2 shape: the judging slot burns while the task
        // waits in reported).
        let reported = store
            .task_assign(
                mission,
                "ephemeral",
                "agent_w1204_reported",
                "brief",
                "default",
            )
            .expect("assign reported task");
        store.task_delivered(reported, 1).expect("delivered");
        assert!(store.task_reported(reported, "done").expect("reported"));

        // Task B: the same lifecycle, then a recorded rejection enters
        // revise (the ordinary rework stall).
        let revise = store
            .task_assign(
                mission,
                "ephemeral",
                "agent_w1204_revise",
                "brief",
                "default",
            )
            .expect("assign revise task");
        store.task_delivered(revise, 1).expect("delivered");
        assert!(store.task_reported(revise, "done").expect("reported"));
        store
            .integrator_record(&json!({
                "type": "task.gated", "id": revise, "revision": 0,
                "verdict": "rejected", "reason": "red on the base",
                "base": "abc1234",
            }))
            .expect("the rejection is recorded");

        // The reconstruction read pins the episode times the restart path
        // adopts; the DB clock must advance past the 1 ms thresholds.
        let reported_since = stall_since_of(store, reported);
        let revise_since = stall_since_of(store, revise);
        assert!(reported_since > 0 && revise_since > 0);

        std::thread::sleep(std::time::Duration::from_millis(20));

        // The primed monitor's first real pass folds every setup record
        // live and records both stalls.
        live.check(store)
            .expect("the live check folds the stalls and records them");
        assert_eq!(
            live.tasks[&reported].reported_since_ms,
            Some(reported_since),
            "the live fold's reported entry time equals TASK_STALL_SINCE"
        );
        assert_eq!(
            live.tasks[&revise].revise_since_ms,
            Some(revise_since),
            "the live fold's revise entry time equals TASK_STALL_SINCE"
        );

        let rows = watchdog_stall_rows(store);
        assert_eq!(rows.len(), 2, "exactly the two stall alerts: {rows:?}");
        for row in &rows {
            assert_eq!(row["state"], "open", "stall alerts start open: {row}");
        }
        let revise_key = watchdog_stall_key(&rows, "task_revise_stalled", revise);
        let reported_key = watchdog_stall_key(&rows, "task_gate_wait_stalled", reported);
        assert_eq!(
            revise_key,
            format!("task_revise_stalled:{revise}:{revise_since}"),
            "the key uses the folded/reconstructed revise entry time"
        );
        assert_eq!(
            reported_key,
            format!("task_gate_wait_stalled:{reported}:{reported_since}"),
            "the key uses the folded/reconstructed reported entry time"
        );
        // Both stall alerts carry the restart command evidence that places
        // them in the owner Act queue.
        for row in &rows {
            let task = row["evidence"]["task"].as_i64().expect("task evidence");
            let command = format!("spawn task restart --id {task}");
            assert_eq!(
                row["evidence"]["command"].as_str(),
                Some(command.as_str()),
                "the stall alert carries the restart command: {row}"
            );
        }

        // A second pass on the same loop records nothing new.
        live.next_reading_ms = 0;
        live.check(store).expect("the second live check");
        assert_eq!(watchdog_stall_rows(store).len(), 2, "once per episode");

        // A restarted loop reads the two open rows back and reconstructs
        // the same keys via the SQL path: no duplicate fire, no erroneous
        // clear.
        let mut restarted = Monitor::with(tight_stall_settings());
        restarted.check(store).expect("the restarted check");
        let after_restart = watchdog_stall_rows(store);
        assert_eq!(
            after_restart.len(),
            2,
            "the restart must not add or remove stall rows: {after_restart:?}"
        );
        for row in &after_restart {
            assert_eq!(
                row["state"], "open",
                "an unknown timing must not clear a seeded open stall: {row}"
            );
        }
        let keys: Vec<&str> = after_restart
            .iter()
            .map(|row| row["key"].as_str().unwrap_or_default())
            .collect();
        assert!(keys.contains(&revise_key.as_str()), "{keys:?}");
        assert!(keys.contains(&reported_key.as_str()), "{keys:?}");
    });
}

/// Finding 4's store-backed tooth: a review-accept mission with no gate
/// (`mission_add` only; `mission_missions.gate` stays NULL and the accept
/// column defaults to `review`) raises only `task_revise_stalled` for the
/// rejection-driven task; the reported task's gate-wait watch is suppressed
/// end to end, including after a restarted monitor reconstructs state.
#[test]
#[allow(clippy::too_many_lines)] // ordered setup/fire/restart scenario
fn review_mission_reported_task_raises_only_revise_stall() {
    in_schema("alerts_stalls_review_w1204", |store| {
        let mut live = Monitor::with(tight_stall_settings());
        live.check(store)
            .expect("priming check on the empty schema");

        // No mission_configure: gate NULL, accept the table default 'review'.
        let mission = store
            .mission_add(
                "review-only watchdog mission",
                &json!(["/data00/watchdog-1204/repo-review"]),
                "human",
            )
            .expect("mission added");

        let reported = store
            .task_assign(
                mission,
                "ephemeral",
                "agent_w1204_review_rep",
                "brief",
                "default",
            )
            .expect("assign reported task");
        store.task_delivered(reported, 1).expect("delivered");
        assert!(store.task_reported(reported, "done").expect("reported"));

        let revise = store
            .task_assign(
                mission,
                "ephemeral",
                "agent_w1204_review_rev",
                "brief",
                "default",
            )
            .expect("assign revise task");
        store.task_delivered(revise, 1).expect("delivered");
        assert!(store.task_reported(revise, "done").expect("reported"));
        store
            .integrator_record(&json!({
                "type": "task.gated", "id": revise, "revision": 0,
                "verdict": "rejected", "reason": "red on the base",
                "base": "abc1234",
            }))
            .expect("the rejection is recorded");

        let revise_since = stall_since_of(store, revise);
        assert!(revise_since > 0);
        // The reported task still has a reconstructed episode time: the
        // suppression is the gate predicate, not missing timing.
        assert!(stall_since_of(store, reported) > 0);

        std::thread::sleep(std::time::Duration::from_millis(20));

        live.check(store).expect("the live check");
        let rows = watchdog_stall_rows(store);
        assert_eq!(
            rows.len(),
            1,
            "only the revise stall on a review mission: {rows:?}"
        );
        assert_eq!(rows[0]["kind"], "task_revise_stalled");
        assert_eq!(rows[0]["evidence"]["task"], revise);
        assert_eq!(
            rows[0]["key"],
            format!("task_revise_stalled:{revise}:{revise_since}")
        );

        let mut restarted = Monitor::with(tight_stall_settings());
        restarted.check(store).expect("the restarted check");
        let after = watchdog_stall_rows(store);
        assert_eq!(
            after.len(),
            1,
            "restart keeps exactly the revise row: {after:?}"
        );
        assert_eq!(after[0]["kind"], "task_revise_stalled");
        assert_eq!(after[0]["evidence"]["task"], revise);
    });
}

/// A control record `before_ms` before the database's clock, in the shape a
/// store writer leaves it: returns its event id and `recorded_at_ms`.
fn old_control_record(client: &mut postgres::Client, before_ms: i64, record: &Value) -> (i64, i64) {
    let row = client
        .query_one(
            "insert into spawn_events (agent_id, session_id, execution_id, source,
                                       source_event_id, kind, session_seq, recorded_at_ms)
             select 'agent_control', 'session_control', null, 'control', null,
                    jsonb_build_object('name', 'control.recorded',
                                       'detail', jsonb_build_object('record', $1::jsonb)),
                    coalesce((select max(session_seq) from spawn_events
                               where session_id = 'session_control'), 0) + 1,
                    spawn_now_ms() - $2::bigint
             returning id, recorded_at_ms",
            &[record, &before_ms],
        )
        .expect("an old control record");
    (row.get(0), row.get(1))
}

/// The start's history replay feeds every halt and resume of the past week,
/// often hours or days before the tasks the mirror now holds even existed. A
/// resume older than a task's own state entry must not rewind that task's
/// stall clock: on `orb`, task #90 (reported at 11:10) was rewound to a
/// 06:50 `mission.resumed` and fired a false `task_gate_wait_stalled` on the
/// first pass after the deploy. The replayed hold leaves the reconstructed
/// entry time alone, so no false episode is recorded.
#[test]
fn a_start_replaying_an_older_resume_keeps_a_newer_tasks_stall_clock() {
    in_schema_with_client("alerts_stalls_old_resume", |store, client| {
        let mission = store
            .mission_add(
                "alerts replay an older resume",
                &json!(["/data00/watchdog-1204/repo-old-resume"]),
                "human",
            )
            .expect("mission added");
        store
            .mission_configure(
                mission,
                Some("/data00/watchdog-1204/gate"),
                "gate",
                None,
                None,
                &[],
            )
            .expect("mission configured with a gate");

        let reported = store
            .task_assign(
                mission,
                "ephemeral",
                "agent_w1204_old_resume",
                "brief",
                "default",
            )
            .expect("assign reported task");
        store.task_delivered(reported, 1).expect("delivered");
        assert!(store.task_reported(reported, "done").expect("reported"));
        let reported_since = stall_since_of(store, reported);

        // A halt and its resume closed hours before the task entered
        // `reported`: the records the start's replay folds after the mirror
        // has timed the task with `reported_since`.
        let (_, halted_at) = old_control_record(
            client,
            5 * 3_600_000,
            &json!({"type": "mission.halted", "id": mission, "reason": "released"}),
        );
        let (_, resumed_at) = old_control_record(
            client,
            4 * 3_600_000,
            &json!({"type": "mission.resumed", "id": mission}),
        );
        assert!(halted_at < resumed_at);
        assert!(
            resumed_at + super::settings().reported_stall_ms < reported_since,
            "the replayed episode would have been due before the task entered reported"
        );

        let mut restarted = Monitor::with(super::settings());
        restarted.check(store).expect("the restarted check");
        assert_eq!(
            restarted.tasks[&reported].reported_since_ms,
            Some(reported_since),
            "the replayed older resume must not rewind the task's own entry time"
        );
        let rows = watchdog_stall_rows(store);
        assert!(
            rows.is_empty(),
            "no false gate-wait stall for an entry the task never had: {rows:?}"
        );
    });
}

/// #742 end to end through the store: a remote gate job the ledger holds as
/// judging a reported task clears its `task_gate_wait_stalled` through a
/// real `Monitor::check` (the same reading `/api/alerts`, `spawn alerts
/// --once` and the home page's alert list see), and once that lease is gone
/// the wait alerts again under a key naming the run.
#[test]
fn a_live_remote_gate_clears_the_gate_wait_stall_through_the_store() {
    in_schema_with_client("alerts_gate_wait_live", |store, client| {
        let mut live = Monitor::with(tight_stall_settings());
        live.check(store)
            .expect("priming check on the empty schema");
        let mission = store
            .mission_add(
                "gate wait live",
                &json!(["/data00/gate-wait/repo"]),
                "human",
            )
            .expect("mission added");
        store
            .mission_configure(
                mission,
                Some("/data00/gate-wait/gate"),
                "gate",
                None,
                None,
                &[],
            )
            .expect("mission configured with a gate");
        let task = store
            .task_assign(mission, "ephemeral", "agent_gate_wait", "brief", "default")
            .expect("assign task");
        store.task_delivered(task, 1).expect("delivered");
        assert!(store.task_reported(task, "done").expect("reported"));

        std::thread::sleep(std::time::Duration::from_millis(20));
        live.check(store).expect("the first pass fires the stall");
        let rows = watchdog_stall_rows(store);
        assert_eq!(rows.len(), 1, "one stall alert: {rows:?}");
        let base = watchdog_stall_key(&rows, "task_gate_wait_stalled", task);
        assert_eq!(rows[0]["state"], "open");

        // The integrator queues the task's gate and a node leases it: the
        // card is in the ledger while no `task.gated` record exists.
        let now: i64 = client
            .query_one("select spawn_now_ms()", &[])
            .expect("the clock")
            .get(0);
        client
            .execute(
                "insert into spawn_remote_jobs \
                   (job_id, kind, state, task_id, spec, enqueued_at_ms, leased_at_ms, \
                    lease_expires_ms, node_id, lease_epoch) \
                 values ('gate-0000live', 'gate', 'leased', $1, $2, $3, $3, $4, 'node_live', 1)",
                &[
                    &task,
                    &json!({"timeout_s": 7200, "inputs": {}}),
                    &now,
                    &(now + 3_600_000),
                ],
            )
            .expect("the lease is in the ledger");
        live.next_reading_ms = 0;
        live.check(store)
            .expect("the reading sees the gate judging");
        let rows = watchdog_stall_rows(store);
        assert_eq!(rows.len(), 1, "the episode's row: {rows:?}");
        assert_eq!(rows[0]["state"], "cleared", "a judging gate is no stall");
        assert_eq!(rows[0]["key"], base);
        assert_eq!(rows[0]["cleared_evidence"]["gate_job"], "gate-0000live");

        // The lease lapses with no verdict: the wait is a stall again, under
        // the run's own key (a re-fire of the cleared key is refused).
        client
            .execute(
                "update spawn_remote_jobs set state = 'result_pending' where job_id = 'gate-0000live'",
                &[],
            )
            .expect("the lease lapses");
        std::thread::sleep(std::time::Duration::from_millis(20));
        live.next_reading_ms = 0;
        live.check(store).expect("the reading sees the run end");
        let rows = watchdog_stall_rows(store);
        assert_eq!(rows.len(), 2, "the dead run's own alert: {rows:?}");
        let again = rows
            .iter()
            .find(|row| row["state"] == "open")
            .expect("the open alert");
        assert_eq!(again["key"], format!("{base}:gate-0000live"));
        assert_eq!(again["evidence"]["gate_job"], "gate-0000live");
    });
}

/// Add a gate-configured mission and a task through `reported`; returns it.
fn gate_takeover_reported_task(store: &PostgresStore) -> i64 {
    let mission = store
        .mission_add(
            "gate takeover j1",
            &json!(["/data00/gate-wait/repo-j1"]),
            "human",
        )
        .expect("mission added");
    store
        .mission_configure(
            mission,
            Some("/data00/gate-wait/gate-takeover-j1"),
            "gate",
            None,
            None,
            &[],
        )
        .expect("mission configured with a gate");
    let task = store
        .task_assign(
            mission,
            "ephemeral",
            "agent_gate_takeover",
            "brief",
            "default",
        )
        .expect("assign task");
    store.task_delivered(task, 1).expect("delivered");
    assert!(store.task_reported(task, "done").expect("reported"));
    task
}

fn db_now_ms(client: &mut postgres::Client) -> i64 {
    client
        .query_one("select spawn_now_ms()", &[])
        .expect("the clock")
        .get(0)
}

/// Insert one ledger gate job leased (or left) at `now_ms` with a one-hour
/// lease; `state` is `result_pending` for a dead run and `leased` for a live one.
fn insert_gate_job(
    client: &mut postgres::Client,
    task: i64,
    job: &str,
    state: &str,
    node: &str,
    now_ms: i64,
) {
    let expires = now_ms + 3_600_000;
    let spec = json!({"timeout_s": 7200, "inputs": {}});
    client
        .execute(
            "insert into spawn_remote_jobs \
               (job_id, kind, state, task_id, spec, enqueued_at_ms, leased_at_ms, \
                lease_expires_ms, node_id) \
             values ($1, 'gate', $2, $3, $4, $5, $5, $6, $7)",
            &[&job, &state, &task, &spec, &now_ms, &expires, &node],
        )
        .expect("the gate job is in the ledger");
}

/// Assert the restart opened exactly one open `:J1` row and left `:J0` cleared.
fn assert_j1_takes_over(store: &PostgresStore, task: i64, since: i64) {
    let rows = watchdog_stall_rows(store);
    let j1_key = format!("task_gate_wait_stalled:{task}:{since}:gate-j1new");
    let j1_rows: Vec<&Value> = rows
        .iter()
        .filter(|row| row["key"].as_str() == Some(j1_key.as_str()))
        .collect();
    assert_eq!(j1_rows.len(), 1, "exactly one :J1 row must open: {rows:?}");
    assert_eq!(j1_rows[0]["state"], "open");
    assert_eq!(j1_rows[0]["evidence"]["gate_job"], "gate-j1new");
    let j0_key = format!("task_gate_wait_stalled:{task}:{since}:gate-j0old");
    let j0_after = rows
        .iter()
        .find(|row| row["key"].as_str() == Some(j0_key.as_str()))
        .expect("the J0 row survives");
    assert_eq!(j0_after["state"], "cleared", "J0 stays cleared");
}

/// N252 / #742 blocking restart bug, real PG16 through the store: a
/// suffixed-first alert (`:J0`) is cleared by a newer running gate (`J1`);
/// `J1` then dies without a verdict. A fresh loop's `Monitor::start()` reads
/// the cleared row back (key suffix `J0`, clear evidence naming `J1`) and the
/// ledger still holds dead `J1`. The stale timestamp merge composed the known
/// `:J0` key and suppressed the re-alert; the fixed fold must open `:J1` in
/// `spawn_alerts`. The clear evidence also records the real `node_id`.
#[test]
fn a_takeover_gate_j1_realarms_after_a_store_restart() {
    in_schema_with_client("alerts_gate_takeover_j1", |store, client| {
        let mut live = Monitor::with(tight_stall_settings());
        live.check(store)
            .expect("priming check on the empty schema");
        let task = gate_takeover_reported_task(store);
        let since = stall_since_of(store, task);
        assert!(since > 0, "a reconstructed reported entry");

        // J0 ran and died without a verdict before the first bound, so the
        // first stall alert is suffixed `:J0`.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let now0 = db_now_ms(client);
        insert_gate_job(
            client,
            task,
            "gate-j0old",
            "result_pending",
            "node_j0",
            now0,
        );
        live.next_reading_ms = 0;
        live.check(store)
            .expect("the first pass fires the suffixed J0 stall");
        let rows = watchdog_stall_rows(store);
        assert_eq!(rows.len(), 1, "the J0 stall: {rows:?}");
        let j0_key = format!("task_gate_wait_stalled:{task}:{since}:gate-j0old");
        assert_eq!(rows[0]["key"], j0_key, "the first alert is suffixed by J0");
        assert_eq!(rows[0]["state"], "open");

        // The newer gate J1 is leased and judging; it clears `:J0`, recording
        // its real node.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let now1 = db_now_ms(client);
        insert_gate_job(client, task, "gate-j1new", "leased", "node_j1", now1);
        std::thread::sleep(std::time::Duration::from_millis(20));
        live.next_reading_ms = 0;
        live.check(store).expect("the reading sees J1 judging");
        let rows = watchdog_stall_rows(store);
        let j0_row = rows
            .iter()
            .find(|row| row["key"].as_str() == Some(j0_key.as_str()))
            .expect("the J0 row");
        assert_eq!(
            j0_row["state"], "cleared",
            "J1 clears the J0 alert: {rows:?}"
        );
        assert_eq!(j0_row["cleared_evidence"]["gate_job"], "gate-j1new");
        assert_eq!(
            j0_row["cleared_evidence"]["node_id"], "node_j1",
            "the clear records the real node from GATE_JOBS"
        );

        // J1 expires/dies without a verdict, then a fresh loop restarts from
        // the cleared row while the ledger still holds dead J1.
        client
            .execute(
                "update spawn_remote_jobs set state = 'result_pending' where job_id = 'gate-j1new'",
                &[],
            )
            .expect("J1 dies");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut restarted = Monitor::with(tight_stall_settings());
        let mut lines = Vec::new();
        restarted
            .start(store, &mut lines)
            .expect("the restart reads the alert rows back");
        restarted.next_reading_ms = 0;
        restarted
            .check(store)
            .expect("the restarted pass re-alerts under J1");
        assert_j1_takes_over(store, task, since);
    });
}
