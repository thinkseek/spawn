use super::*;

/// Only the task scenario's own measured failure, naming no failing test,
/// is a metric non-improvement; a regression, an unstable scenario, a
/// failing test or a scenario that printed no metric never is.
#[test]
fn only_a_measured_task_scenario_failure_is_metric_only() {
    let verdict = |reason: &str, metric: Option<&str>| gate::Verdict {
        accepted: false,
        reason: reason.to_string(),
        metric: metric.map(str::to_string),
        flakes: Vec::new(),
        main_red_scenarios: Vec::new(),
        validator_defects: Vec::new(),
        quarantined: Vec::new(),
        passed: Vec::new(),
        reused: Vec::new(),
        verified_tests: Vec::new(),
        output: String::new(),
        stage_progress: spawn_core::stage_progress::GateStageProgress {
            reached: spawn_core::stage_progress::GateStage::TaskScenario {},
            failed_checks: 1,
        },
        ab_benchmarks: Vec::new(),
    };
    let measured = Some("METRIC modern_share x=0.41");
    assert!(metric_only(&verdict(
        "scenario fails on the candidate",
        measured
    )));
    assert!(!metric_only(&verdict(
        "scenario fails on the candidate",
        None
    )));
    for reason in [
        "regression: 012.sh fails on the candidate",
        "scenario fails on the candidate (failing tests: a::b)",
        "scenario is unstable on the candidate (1 of 3): it must pass 3 of 3 runs",
    ] {
        assert!(!metric_only(&verdict(reason, measured)), "{reason}");
    }
}

fn base_mission_json() -> Value {
    json!({
        "id": 1,
        "gate": "/g",
        "accept": "review",
    })
}

fn parse_mission(patch: &[(&str, Value)]) -> Result<Mission, String> {
    let mut obj = base_mission_json();
    let map = obj.as_object_mut().expect("object");
    for (k, v) in patch {
        map.insert((*k).to_string(), v.clone());
    }
    serde_json::from_value(obj).map_err(|e| e.to_string())
}

#[test]
fn mission_state_and_accept_policy_validate_at_boundary() {
    assert_eq!(
        parse_mission(&[]).expect("default").state,
        MissionState::Open
    );
    for (raw, expected) in [
        ("open", MissionState::Open),
        ("active", MissionState::Active),
        ("done", MissionState::Done),
        ("dropped", MissionState::Dropped),
    ] {
        let m = parse_mission(&[("state", json!(raw))]).expect(raw);
        assert_eq!(m.state, expected);
    }
    for bad in ["", "closed", "Open"] {
        assert!(parse_mission(&[("state", json!(bad))]).is_err(), "{bad}");
    }

    assert_eq!(
        parse_mission(&[("accept", json!("review"))])
            .expect("review")
            .accept_policy(),
        Ok(AcceptPolicy::Review)
    );
    assert_eq!(
        parse_mission(&[("accept", json!("gate"))])
            .expect("gate")
            .accept_policy(),
        Ok(AcceptPolicy::Gate)
    );
    for bad in ["", "auto", "GATE"] {
        assert!(parse_mission(&[("accept", json!(bad))]).is_err(), "{bad}");
    }
}

#[test]
fn room_run_enforces_coupled_invariants() {
    assert_eq!(
        parse_mission(&[]).expect("idle").room_run(),
        Ok(RoomRun::Idle)
    );
    let active = parse_mission(&[
        ("gate_room_task", json!(7)),
        ("gate_room_since_ms", json!(1000)),
        ("gate_room_last_ms", json!(1000)),
        ("gate_room_waits", json!(1)),
        ("gate_room_escalated", json!(false)),
    ])
    .expect("active same ts");
    assert_eq!(
        active.room_run(),
        Ok(RoomRun::Active {
            task: 7,
            since_ms: 1000,
            last_ms: 1000,
            waits: NonZeroU32::new(1).expect("nz"),
            escalated: false,
        })
    );
    assert!(parse_mission(&[("gate_room_waits", json!(1))]).is_err());
    assert!(parse_mission(&[("gate_room_escalated", json!(true))]).is_err());
    assert!(parse_mission(&[("gate_room_task", json!(7))]).is_err());
    assert!(
        parse_mission(&[
            ("gate_room_task", json!(7)),
            ("gate_room_since_ms", json!(1000)),
            ("gate_room_last_ms", json!(1200)),
            ("gate_room_waits", json!(0)),
        ])
        .is_err()
    );
    let backward = parse_mission(&[
        ("gate_room_task", json!(7)),
        ("gate_room_since_ms", json!(2000)),
        ("gate_room_last_ms", json!(1000)),
        ("gate_room_waits", json!(1)),
    ])
    .expect("non-monotonic wall clock last_ms < since_ms is accepted");
    assert_eq!(
        backward.room_run(),
        Ok(RoomRun::Active {
            task: 7,
            since_ms: 2000,
            last_ms: 1000,
            waits: NonZeroU32::new(1).expect("nz"),
            escalated: false,
        })
    );
}

#[test]
fn host_fault_run_enforces_wire_and_store_boundaries() {
    let valid_active = parse_mission(&[
        ("now_ms", json!(5000)),
        ("gate_host_faults", json!(2)),
        ("gate_host_task", json!(4)),
        ("gate_host_due_ms", json!(8000)),
        ("gate_base_disagrees", json!(1)),
    ])
    .expect("active host fault");
    assert_eq!(
        valid_active.host_fault_run(),
        Ok(HostFaultRun::Active {
            faults: NonZeroU32::new(2).expect("nz"),
            task: 4,
            due_ms: Some(8000),
            base_disagrees: 1,
        })
    );
    assert!(parse_mission(&[("gate_base_disagrees", json!(1))]).is_err());
    assert!(parse_mission(&[("gate_host_due_ms", json!(8000))]).is_err());

    // DB boundary rejects partial host fault runs and missing now_ms.
    let mut store_row = base_mission_json();
    assert!(parse_gated_missions(json!([store_row])).is_err());
    store_row["now_ms"] = json!(5000);
    assert!(parse_gated_missions(json!([store_row.clone()])).is_ok());
    store_row["gate_host_task"] = json!(4);
    assert!(parse_gated_missions(json!([store_row.clone()])).is_err());
    store_row["gate_host_faults"] = json!(1);
    store_row["gate_host_task"] = Value::Null;
    assert!(parse_gated_missions(json!([store_row])).is_err());
}

#[test]
fn rejection_run_and_scenario_floor_enforce_invariants() {
    assert_eq!(
        parse_mission(&[]).expect("idle").rejection_run(),
        Ok(RejectionRun::Idle)
    );
    assert!(parse_mission(&[("gate_rejection_objective", json!(19))]).is_err());

    let scoped = parse_mission(&[
        ("gate_rejections", json!(3)),
        ("gate_rejection_objective", json!(19)),
        ("objectives", json!({"backlog": "/b", "resident": "r"})),
    ])
    .expect("scoped");
    assert_eq!(
        scoped.rejection_run(),
        Ok(RejectionRun::SingleObjective {
            count: NonZeroU32::new(3).expect("nz"),
            objective: 19,
        })
    );
    assert_eq!(halt_reason(&scoped, 0), None, "rejections halt nothing");

    let mixed = parse_mission(&[
        ("gate_rejections", json!(3)),
        ("objectives", json!({"backlog": "/b", "resident": "r"})),
    ])
    .expect("mixed");
    assert_eq!(
        mixed.rejection_run(),
        Ok(RejectionRun::MixedOrUnscoped {
            count: NonZeroU32::new(3).expect("nz"),
        })
    );
    assert_eq!(halt_reason(&mixed, 0), None, "a mixed run halts nothing");

    assert!(parse_mission(&[("scenario_names", json!(["a.sh"]))]).is_err());
    let floor = parse_mission(&[("scenario_floor", json!(2))]).expect("legacy floor");
    assert_eq!(
        floor.scenario_floor_state(),
        Ok(ScenarioFloor::Set {
            count: NonZeroU32::new(2).expect("nz"),
            names: None,
        })
    );
}

/// `SPAWN_MAX_PATCH_BYTES`: a whole number of bytes clamped to
/// 1 MiB..=256 MiB, the 64 MiB default for anything else.
#[test]
fn the_patch_bound_is_a_clamped_setting() {
    assert_eq!(patch_bytes(None), MAX_PATCH_BYTES);
    assert_eq!(MAX_PATCH_BYTES, 64 << 20);
    assert_eq!(patch_bytes(Some(" 8388608 ")), 8 << 20);
    assert_eq!(patch_bytes(Some("1")), MIN_PATCH_BYTES, "clamped up");
    assert_eq!(
        patch_bytes(Some("9999999999")),
        PATCH_BYTES_CEILING,
        "clamped down"
    );
    assert_eq!(patch_bytes(Some("lots")), MAX_PATCH_BYTES);
    assert_eq!(patch_bytes(Some("-1")), MAX_PATCH_BYTES);
    assert_eq!(patch_bytes_words(64 << 20), "64 MiB");
    assert_eq!(patch_bytes_words(1_500_000), "1500000 bytes");
}

#[test]
fn abort_halt_exhausted_log_deduplicates_per_mission_and_halt_timestamp() {
    let mut seen = HashMap::new();
    assert!(should_log_abort_halt_exhausted(&mut seen, 1, 10_000));
    assert!(!should_log_abort_halt_exhausted(&mut seen, 1, 10_000));
    assert!(should_log_abort_halt_exhausted(&mut seen, 13, 10_000));
    assert!(should_log_abort_halt_exhausted(&mut seen, 1, 20_000));
    seen.remove(&1);
    assert!(should_log_abort_halt_exhausted(&mut seen, 1, 20_000));
}

#[test]
fn run_mode_and_running_kind_are_exhaustive() {
    let args = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        RunMode::parse(&args(&["--root", "/r"])),
        Ok((RunMode::Loop, args(&["--root", "/r"])))
    );
    assert_eq!(
        RunMode::parse(&args(&["--once", "--root", "/r"])),
        Ok((RunMode::Once, args(&["--root", "/r"])))
    );
    assert_eq!(
        RunMode::parse(&args(&["--drain", "--root", "/r"])),
        Ok((RunMode::Drain, args(&["--root", "/r"])))
    );
    assert!(RunMode::parse(&args(&["--once", "--drain"])).is_err());

    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let task_gate = Running {
        mission: 1,
        source: "/s".to_string(),
        task: 42,
        shares_server: false,
        jobs: 1,
        owner: None,
        stop: Arc::new(Stop::default()),
        halt: Arc::new(gate::Halt::default()),
        judging: String::new(),
        handle: std::thread::spawn(move || {
            let _ = rx.recv();
        }),
    };
    assert_eq!(task_gate.kind(), RunningKind::Task(42));
    assert_eq!(task_gate.kind().task(), Some(42));
    assert_eq!(task_gate.kind().owner(), None);
    drop(tx);
    let _ = task_gate.handle.join();

    let owner_gate = Running {
        mission: 1,
        source: "/s".to_string(),
        task: 0,
        shares_server: false,
        jobs: 1,
        owner: Some(99),
        stop: Arc::new(Stop::default()),
        halt: Arc::new(gate::Halt::default()),
        judging: String::new(),
        handle: std::thread::spawn(|| {}),
    };
    assert_eq!(owner_gate.kind(), RunningKind::Owner(99));
    assert_eq!(owner_gate.kind().task(), None);
    assert_eq!(owner_gate.kind().owner(), Some(99));
    let _ = owner_gate.handle.join();
}

#[test]
fn gate_thread_stack_is_at_least_8_mib() {
    const { assert!(GATE_THREAD_STACK_BYTES >= 8 * 1024 * 1024) };
}
