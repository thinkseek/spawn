use super::*;
use serde_json::json;
use spawn_core::event::{Appended, EventRecord, GlobalPosition};
use spawn_core::observe::{JudgeError, Judgement};
use spawn_core::port::StoreError;
use spawn_core::time::Timestamp;
use std::sync::{Arc, Mutex};

struct StubJudge {
    calls: Arc<Mutex<Vec<JudgeInput>>>,
    timeouts: Arc<Mutex<Vec<std::time::Duration>>>,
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

    fn judge_within(
        &self,
        input: &JudgeInput,
        timeout: std::time::Duration,
    ) -> Result<Judgement, JudgeError> {
        self.timeouts.lock().unwrap().push(timeout);
        self.judge(input)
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
        timeouts: Arc::new(Mutex::new(Vec::new())),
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
        node_preview("n4", now, "idle", Some(&["API Error: 429"])),
        node_preview("n5", now, "idle", Some(&["API Error: 429"])),
    ];
    let err = gj.tick_nodes(&nodes, &log, &judge, now).unwrap_err();
    assert!(err.contains("n1"));
    // n0 cleared from hydrated state, spoof skipped, n1 failed append, n2..n4 succeeded, n5 deferred by cap=4.
    assert_eq!(calls.lock().unwrap().len(), 4);
    let sids: Vec<String> = log
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|e| e.session_id.as_str().to_string())
        .collect();
    assert_eq!(
        sids,
        vec![
            "session_guardian_n0",
            "session_guardian_n2",
            "session_guardian_n3",
            "session_guardian_n4"
        ]
    );
    // Next tick rotates cursor and evaluates n5 (plus retries n1).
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
            .any(|e| e.session_id.as_str() == "session_guardian_n5")
    );
}

#[test]
fn cursor_does_not_starve_when_first_nodes_fail() {
    let now = 1_800_000_000_000;
    let log = MemLog::default();
    let (calls, judge) = blocked_judge();
    *judge.result.lock().unwrap() = Some(Err("timeout".into()));
    let mut gj = GuardianJudge::default();
    let nodes = [
        node_preview("n0", now, "idle", Some(&["API Error: 429"])),
        node_preview("n1", now, "idle", Some(&["API Error: 429"])),
        node_preview("n2", now, "idle", Some(&["API Error: 429"])),
        node_preview("n3", now, "idle", Some(&["API Error: 429"])),
        node_preview("n4", now, "idle", Some(&["API Error: 429"])),
        node_preview("n5", now, "idle", Some(&["API Error: 429"])),
    ];
    assert_eq!(gj.tick_nodes(&nodes, &log, &judge, now).unwrap(), 0);
    assert_eq!(
        gj.tick_nodes(&nodes, &log, &judge, now + GUARDIAN_JUDGE_INTERVAL_MS)
            .unwrap(),
        0
    );
    let tried: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.session_id.clone())
        .collect();
    assert_eq!(
        tried,
        vec![
            "session_guardian_n0",
            "session_guardian_n1",
            "session_guardian_n2",
            "session_guardian_n3",
            "session_guardian_n4",
            "session_guardian_n5",
            "session_guardian_n0",
            "session_guardian_n1",
        ]
    );
    assert!(
        judge
            .timeouts
            .lock()
            .unwrap()
            .iter()
            .all(|d| *d <= std::time::Duration::from_millis(MAX_TICK_BUDGET_MS))
    );
}

#[test]
fn rejudges_frozen_blocked_and_refuses_previewless_activity_downgrade() {
    let now = 1_800_000_000_000;
    let log = MemLog::default();
    let (calls, judge) = blocked_judge();
    let mut gj = GuardianJudge::default();
    let blocked = [node_preview("n252", now, "idle", Some(&["API Error: 429"]))];
    assert_eq!(gj.tick_nodes(&blocked, &log, &judge, now).unwrap(), 1);
    assert_eq!(
        gj.tick_nodes(&blocked, &log, &judge, now + 60_000).unwrap(),
        0
    );
    assert_eq!(
        gj.tick_nodes(&blocked, &log, &judge, now + BLOCKED_REJUDGE_MS)
            .unwrap(),
        1
    );
    assert_eq!(calls.lock().unwrap().len(), 2);

    // Preview-less non-generic activity returning Waiting must NOT clear Blocked.
    *judge.result.lock().unwrap() = Some(Ok(Judgement {
        state: SemanticState::Waiting,
        confidence: Confidence::new(0.9).unwrap(),
        probabilities: None,
        needs_human: None,
    }));
    let trimmed = NodeV1 {
        name: "n252".into(),
        last_beat_ms: Some(now + BLOCKED_REJUDGE_MS + 60_000),
        guardian: Some(json!({
            "enabled": true, "state": "idle", "engine": "claude",
            "activity": "Monitoring n252"
        })),
        ..Default::default()
    };
    assert_eq!(
        gj.tick_nodes(&[trimmed], &log, &judge, now + BLOCKED_REJUDGE_MS + 60_000)
            .unwrap(),
        0
    );
    assert_eq!(log.events.lock().unwrap().len(), 2);
}

#[test]
fn hydrated_stale_blocked_rejudges_immediately() {
    let now = 1_800_000_000_000;
    let log = MemLog::default();
    let (calls, judge) = blocked_judge();
    let mut gj = GuardianJudge::default();
    let nodes = [node_preview("n0", now, "idle", Some(&["API Error: 429"]))];
    let fp = match classify_node(&nodes[0], now) {
        NodeSample::Judge(s) => format!("{:016x}", s.fingerprint),
        _ => panic!("expected Judge sample"),
    };
    let mut obs = Observation::basic(
        SemanticState::Blocked,
        None,
        SessionSeq(1),
        Confidence::new(0.9).unwrap(),
        "jev",
    );
    obs.fingerprint = Some(fp);
    gj.hydrate_states(&[SessionState {
        session_id: SessionId::new("session_guardian_n0").unwrap(),
        agent_id: AgentId::new("agent_guardian_n0").unwrap(),
        observation: obs,
        session_seq: SessionSeq(1),
        event_id: GlobalPosition(1),
        recorded_at: Timestamp(now - 4 * 60_000),
    }]);
    assert_eq!(gj.tick_nodes(&nodes, &log, &judge, now).unwrap(), 1);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[test]
fn urgent_blocked_preempts_churn_and_prose_429_is_not_engine_error() {
    let now = 1_800_000_000_000;
    let log = MemLog::default();
    let (calls, judge) = blocked_judge();
    let mut gj = GuardianJudge::default();
    let blk = node_preview("nb", now, "idle", Some(&["API Error: 429"]));
    let fp = match classify_node(&blk, now) {
        NodeSample::Judge(s) => format!("{:016x}", s.fingerprint),
        _ => panic!("expected Judge sample"),
    };
    let mut obs = Observation::basic(
        SemanticState::Blocked,
        None,
        SessionSeq(1),
        Confidence::new(0.9).unwrap(),
        "jev",
    );
    obs.fingerprint = Some(fp);
    gj.hydrate_states(&[SessionState {
        session_id: SessionId::new("session_guardian_nb").unwrap(),
        agent_id: AgentId::new("agent_guardian_nb").unwrap(),
        observation: obs,
        session_seq: SessionSeq(1),
        event_id: GlobalPosition(1),
        recorded_at: Timestamp(now - 4 * 60_000),
    }]);
    let nodes = [
        node_preview("c0", now, "idle", Some(&["working 0"])),
        node_preview("c1", now, "idle", Some(&["working 1"])),
        node_preview("c2", now, "idle", Some(&["working 2"])),
        node_preview("c3", now, "idle", Some(&["working 3"])),
        blk,
    ];
    assert_eq!(gj.tick_nodes(&nodes, &log, &judge, now).unwrap(), 4);
    assert_eq!(calls.lock().unwrap()[0].session_id, "session_guardian_nb");

    for prose in [
        "Issue #1429 documents the upstream account quota usage limit",
        "Issue #1429 Too many retries when displaying the quota usage limit",
        "issue_429 Too many retries when displaying the quota usage limit",
    ] {
        assert!(!has_error_cue(prose), "false positive on {prose}");
    }
    assert!(has_error_cue(
        "Request rejected (429) · upstream account quota usage limit"
    ));
    assert!(has_error_cue("429 Too Many Requests: quota usage limit"));
}

#[test]
fn failing_urgent_blocked_nodes_do_not_starve_changed_nodes() {
    struct FailUrgentJudge(Arc<Mutex<Vec<String>>>);
    impl StateJudge for FailUrgentJudge {
        fn name(&self) -> &'static str {
            "jev"
        }
        fn judge(&self, input: &JudgeInput) -> Result<Judgement, JudgeError> {
            self.0.lock().unwrap().push(input.session_id.clone());
            if input.session_id.starts_with("session_guardian_u") {
                Err(JudgeError::Unavailable("transient".into()))
            } else {
                Ok(Judgement {
                    state: SemanticState::Waiting,
                    confidence: Confidence::new(0.9).unwrap(),
                    probabilities: None,
                    needs_human: None,
                })
            }
        }
    }
    let now = 1_800_000_000_000;
    let log = MemLog::default();
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let judge = FailUrgentJudge(Arc::clone(&calls));
    let mut gj = GuardianJudge::default();
    let mut nodes = Vec::new();
    let mut states = Vec::new();
    for i in 0..4 {
        let name = format!("u{i}");
        let n = node_preview(&name, now, "idle", Some(&["API Error: 429"]));
        let fp = match classify_node(&n, now) {
            NodeSample::Judge(s) => format!("{:016x}", s.fingerprint),
            _ => panic!("expected Judge"),
        };
        let mut obs = Observation::basic(
            SemanticState::Blocked,
            None,
            SessionSeq(1),
            Confidence::new(0.9).unwrap(),
            "jev",
        );
        obs.fingerprint = Some(fp);
        states.push(SessionState {
            session_id: SessionId::new(format!("session_guardian_{name}")).unwrap(),
            agent_id: AgentId::new(format!("agent_guardian_{name}")).unwrap(),
            observation: obs,
            session_seq: SessionSeq(1),
            event_id: GlobalPosition(i + 1),
            recorded_at: Timestamp(now - 4 * 60_000),
        });
        nodes.push(n);
    }
    nodes.push(node_preview("c0", now, "idle", Some(&["fresh 0"])));
    nodes.push(node_preview("c1", now, "idle", Some(&["fresh 1"])));
    gj.hydrate_states(&states);

    let _ = gj.tick_nodes(&nodes, &log, &judge, now).unwrap();
    let _ = gj.tick_nodes(&nodes, &log, &judge, now + 60_000).unwrap();
    let seen = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 8);
    assert!(seen.contains(&"session_guardian_c0".into()));
    assert!(seen.contains(&"session_guardian_c1".into()));
    assert!(seen.contains(&"session_guardian_u3".into()));
}

#[test]
fn slow_timeout_urgent_blocked_node_does_not_starve_changed_nodes() {
    struct SlowUrgentJudge(Arc<Mutex<Vec<(String, Duration)>>>);
    impl StateJudge for SlowUrgentJudge {
        fn name(&self) -> &'static str {
            "jev"
        }
        fn judge(&self, _input: &JudgeInput) -> Result<Judgement, JudgeError> {
            Err(JudgeError::Unavailable("timeout".into()))
        }
        fn judge_within(
            &self,
            input: &JudgeInput,
            timeout: Duration,
        ) -> Result<Judgement, JudgeError> {
            self.0
                .lock()
                .unwrap()
                .push((input.session_id.clone(), timeout));
            if input.session_id == "session_guardian_u0" {
                std::thread::sleep(timeout);
                Err(JudgeError::Unavailable("timeout".into()))
            } else {
                Ok(Judgement {
                    state: SemanticState::Waiting,
                    confidence: Confidence::new(0.9).unwrap(),
                    probabilities: None,
                    needs_human: None,
                })
            }
        }
    }

    let now = 1_800_000_000_000;
    let budget = Duration::from_millis(200);
    let log = MemLog::default();
    let calls: Arc<Mutex<Vec<(String, Duration)>>> = Arc::default();
    let judge = SlowUrgentJudge(Arc::clone(&calls));
    let mut gj = GuardianJudge::default();

    let u0 = node_preview("u0", now, "idle", Some(&["API Error: 429"]));
    let fp = match classify_node(&u0, now) {
        NodeSample::Judge(s) => format!("{:016x}", s.fingerprint),
        _ => panic!("expected Judge"),
    };
    let mut obs = Observation::basic(
        SemanticState::Blocked,
        None,
        SessionSeq(1),
        Confidence::new(0.9).unwrap(),
        "jev",
    );
    obs.fingerprint = Some(fp);
    gj.hydrate_states(&[SessionState {
        session_id: SessionId::new("session_guardian_u0").unwrap(),
        agent_id: AgentId::new("agent_guardian_u0").unwrap(),
        observation: obs,
        session_seq: SessionSeq(1),
        event_id: GlobalPosition(1),
        recorded_at: Timestamp(now - 4 * 60_000),
    }]);

    let nodes_t1 = vec![
        u0.clone(),
        node_preview("c0", now, "idle", Some(&["fresh 0"])),
    ];
    assert_eq!(
        gj.tick_nodes_with_budget(&nodes_t1, &log, &judge, now, budget)
            .unwrap(),
        1
    );
    let t1 = calls.lock().unwrap().clone();
    assert_eq!(t1[0].0, "session_guardian_u0");
    assert!(t1[0].1 <= budget / 2);
    assert_eq!(t1[1].0, "session_guardian_c0");
    assert!(t1[1].1 > Duration::ZERO);

    calls.lock().unwrap().clear();
    let nodes_t2 = vec![
        node_preview("u0", now + 60_000, "idle", Some(&["API Error: 429"])),
        node_preview("c0", now + 60_000, "idle", Some(&["fresh 0"])),
        node_preview("c1", now + 60_000, "idle", Some(&["fresh 1"])),
    ];
    assert_eq!(
        gj.tick_nodes_with_budget(&nodes_t2, &log, &judge, now + 60_000, budget)
            .unwrap(),
        1
    );
    let t2 = calls.lock().unwrap().clone();
    assert_eq!(t2[0].0, "session_guardian_u0");
    assert!(t2[0].1 <= budget / 2);
    assert_eq!(t2[1].0, "session_guardian_c1");
    assert!(t2[1].1 > Duration::ZERO);
}

#[test]
fn judge_task_prompt_marks_idle_advisory_notes_as_waiting() {
    let now = 1_800_000_000_000;
    let log = MemLog::default();
    let (calls, judge) = blocked_judge();
    let mut gj = GuardianJudge::default();
    let nodes = [node_preview(
        "desktop",
        now,
        "idle",
        Some(&["检查完毕，是否需要提修复单，请你决定。", "❯"]),
    )];
    assert_eq!(gj.tick_nodes(&nodes, &log, &judge, now).unwrap(), 1);
    let captured = calls.lock().unwrap();
    let task = captured[0].task.as_deref().expect("task prompt");
    assert!(task.contains("advisory closing notes"), "{task}");
    assert!(task.contains("WAITING"), "{task}");
    assert!(
        task.contains("only BLOCKED on API/quota/auth error"),
        "{task}"
    );
    assert!(captured[0].perpetual);
}
