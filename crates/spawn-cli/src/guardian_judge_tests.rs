use super::*;
use serde_json::json;
use spawn_core::event::{Appended, EventRecord, GlobalPosition};
use spawn_core::observe::{JudgeError, Judgement};
use spawn_core::port::StoreError;
use spawn_core::time::Timestamp;
use std::sync::{Arc, Mutex};

struct StubJudge {
    calls: Arc<Mutex<Vec<JudgeInput>>>,
    result: Mutex<Option<Result<Judgement, String>>>,
}

impl StateJudge for StubJudge {
    fn name(&self) -> &'static str {
        "jev"
    }

    fn judge(&self, input: &JudgeInput) -> Result<Judgement, JudgeError> {
        self.calls.lock().unwrap().push(input.clone());
        match self.result.lock().unwrap().as_ref() {
            Some(Ok(j)) => Ok(*j),
            Some(Err(e)) => Err(JudgeError::Unavailable(e.clone())),
            None => Err(JudgeError::Unavailable("unset".into())),
        }
    }
}

#[derive(Default)]
struct MemLog {
    events: Mutex<Vec<NewEvent>>,
    fail_session: Option<String>,
}

impl EventLog for MemLog {
    fn append(&self, event: NewEvent) -> Result<Appended, StoreError> {
        if self.fail_session.as_deref() == Some(event.session_id.as_str()) {
            return Err(StoreError::Backend("append boom".into()));
        }
        let mut list = self.events.lock().unwrap();
        let position = GlobalPosition(list.len() as u64 + 1);
        let record = EventRecord {
            position,
            session_seq: SessionSeq(list.len() as u64 + 1),
            recorded_at: Timestamp(1_000),
            event: event.clone(),
        };
        list.push(event);
        Ok(Appended {
            record,
            inserted: true,
        })
    }

    fn read_global(
        &self,
        _after: GlobalPosition,
        _limit: usize,
    ) -> Result<Vec<EventRecord>, StoreError> {
        Ok(Vec::new())
    }
}

fn blocked_judge() -> (Arc<Mutex<Vec<JudgeInput>>>, StubJudge) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let judge = StubJudge {
        calls: Arc::clone(&calls),
        result: Mutex::new(Some(Ok(Judgement {
            state: SemanticState::Blocked,
            confidence: Confidence::new(0.95).unwrap(),
            probabilities: None,
            needs_human: Some(0.9),
        }))),
    };
    (calls, judge)
}

fn node_preview(name: &str, beat_ms: i64, state: &str, preview: Option<&[&str]>) -> NodeV1 {
    let mut g = json!({
        "enabled": true,
        "state": state,
        "engine": "claude",
        "agent_id": format!("agent_guardian_{name}"),
        "session_id": format!("session_guardian_{name}"),
        "activity": "待命",
    });
    if let Some(lines) = preview {
        g["screen_preview"] = json!(lines);
    }
    NodeV1 {
        name: name.into(),
        last_beat_ms: Some(beat_ms),
        guardian: Some(g),
        ..Default::default()
    }
}

#[test]
fn judges_changed_screens_skips_unchanged_and_fails_open() {
    let now = 1_800_000_000_000;
    let nodes = [
        node_preview(
            "n252",
            now,
            "idle",
            Some(&[":: API Error: Request rejected (429)"]),
        ),
        node_preview("orb", now - 10 * 60_000, "idle", Some(&["stale node"])),
    ];
    let log = MemLog::default();
    let (calls, judge) = blocked_judge();
    let mut gj = GuardianJudge::default();
    assert_eq!(gj.tick_nodes(&nodes, &log, &judge, now).unwrap(), 1);
    assert_eq!(
        calls.lock().unwrap()[0].ambiguity,
        Some(Ambiguity::EngineError)
    );
    assert_eq!(
        gj.tick_nodes(&nodes, &log, &judge, now + GUARDIAN_JUDGE_INTERVAL_MS)
            .unwrap(),
        0
    );
    assert_eq!(calls.lock().unwrap().len(), 1);

    let changed = [node_preview(
        "n252",
        now + 2 * GUARDIAN_JUDGE_INTERVAL_MS,
        "idle",
        Some(&["Syntax theme: Monokai Extended"]),
    )];
    *judge.result.lock().unwrap() = Some(Err("relay 503".into()));
    assert_eq!(
        gj.tick_nodes(&changed, &log, &judge, now + 2 * GUARDIAN_JUDGE_INTERVAL_MS)
            .unwrap(),
        0
    );
    *judge.result.lock().unwrap() = Some(Ok(Judgement {
        state: SemanticState::Blocked,
        confidence: Confidence::new(0.88).unwrap(),
        probabilities: None,
        needs_human: Some(0.8),
    }));
    assert_eq!(
        gj.tick_nodes(&changed, &log, &judge, now + 3 * GUARDIAN_JUDGE_INTERVAL_MS)
            .unwrap(),
        1
    );
    assert_eq!(log.events.lock().unwrap().len(), 2);
}

#[test]
fn recovery_skips_restarting_and_trimmed_but_clears_standby_and_empty_idle() {
    let now = 1_800_000_000_000;
    let log = MemLog::default();
    let (calls, judge) = blocked_judge();
    let mut gj = GuardianJudge::default();
    let blocked = [node_preview("n252", now, "idle", Some(&["API Error: 429"]))];
    assert_eq!(gj.tick_nodes(&blocked, &log, &judge, now).unwrap(), 1);

    // Restarting and omitted/trimmed screen_preview must NOT clear Blocked.
    let t1 = now + GUARDIAN_JUDGE_INTERVAL_MS;
    assert_eq!(
        gj.tick_nodes(
            &[node_preview("n252", t1, "restarting", None)],
            &log,
            &judge,
            t1
        )
        .unwrap(),
        0
    );
    assert_eq!(
        gj.tick_nodes(&[node_preview("n252", t1, "idle", None)], &log, &judge, t1)
            .unwrap(),
        0
    );
    assert_eq!(log.events.lock().unwrap().len(), 1);

    // Standby clears Blocked and drops fingerprint so returning error is re-judged.
    let t2 = now + 2 * GUARDIAN_JUDGE_INTERVAL_MS;
    assert_eq!(
        gj.tick_nodes(
            &[node_preview("n252", t2, "standby", None)],
            &log,
            &judge,
            t2
        )
        .unwrap(),
        1
    );
    assert_eq!(calls.lock().unwrap().len(), 1);
    {
        let events = log.events.lock().unwrap();
        let EventKind::ObservationRecorded { observation } = &events[1].kind else {
            panic!("expected ObservationRecorded");
        };
        assert_eq!(observation.state, SemanticState::Waiting);
        assert!(!observation.attention);
        assert_eq!(observation.needs_human, None);
    }

    let t3 = now + 3 * GUARDIAN_JUDGE_INTERVAL_MS;
    assert_eq!(
        gj.tick_nodes(
            &[node_preview("n252", t3, "idle", Some(&["API Error: 429"]))],
            &log,
            &judge,
            t3
        )
        .unwrap(),
        1
    );
    assert_eq!(calls.lock().unwrap().len(), 2);

    // Explicit empty preview array on idle also clears Blocked.
    let t4 = now + 4 * GUARDIAN_JUDGE_INTERVAL_MS;
    assert_eq!(
        gj.tick_nodes(
            &[node_preview("n252", t4, "idle", Some(&[]))],
            &log,
            &judge,
            t4
        )
        .unwrap(),
        1
    );
    assert_eq!(log.events.lock().unwrap().len(), 4);
}

#[test]
fn hydrates_persisted_blocked_rejects_spoofed_id_isolates_errors_and_caps_ticks() {
    let now = 1_800_000_000_000;
    let log = MemLog {
        events: Mutex::new(Vec::new()),
        fail_session: Some("session_guardian_n1".into()),
    };
    let (calls, judge) = blocked_judge();
    let mut gj = GuardianJudge::default();
    gj.hydrate_states(&[SessionState {
        session_id: SessionId::new("session_guardian_n0").unwrap(),
        agent_id: AgentId::new("agent_guardian_n0").unwrap(),
        observation: Observation::basic(
            SemanticState::Blocked,
            None,
            SessionSeq(1),
            Confidence::new(0.9).unwrap(),
            "jev",
        ),
        session_seq: SessionSeq(1),
        event_id: GlobalPosition(1),
        recorded_at: Timestamp(now - 60_000),
    }]);
    let spoofed = NodeV1 {
        name: "spoof".into(),
        last_beat_ms: Some(now),
        guardian: Some(json!({
            "enabled": true, "state": "idle", "agent_id": "agent_guardian_other",
            "session_id": "session_guardian_other", "screen_preview": ["API Error: 429"]
        })),
        ..Default::default()
    };
    let nodes = [
        node_preview("n0", now, "standby", None),
        spoofed,
        node_preview("n1", now, "idle", Some(&["API Error: 429"])),
        node_preview("n2", now, "idle", Some(&["API Error: 429"])),
        node_preview("n3", now, "idle", Some(&["API Error: 429"])),
    ];
    let err = gj.tick_nodes(&nodes, &log, &judge, now).unwrap_err();
    assert!(err.contains("n1"));
    // n0 cleared from hydrated state, spoof skipped, n1 failed append, n2 succeeded, n3 deferred by cap=2.
    assert_eq!(calls.lock().unwrap().len(), 2);
    let sids: Vec<String> = log
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|e| e.session_id.as_str().to_string())
        .collect();
    assert_eq!(sids, vec!["session_guardian_n0", "session_guardian_n2"]);
    // Next tick rotates cursor and evaluates n3.
    let t1 = now + GUARDIAN_JUDGE_INTERVAL_MS;
    assert!(
        gj.tick_nodes(&nodes, &log, &judge, t1)
            .unwrap_err()
            .contains("n1")
    );
    assert!(
        log.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.session_id.as_str() == "session_guardian_n3")
    );
}
