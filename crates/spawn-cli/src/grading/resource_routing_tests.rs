use super::*;
use spawn_core::event::ModelProfile;
use spawn_core::grading::{PresetState, SkillGrade};
use spawn_postgres::{NodeBeatCheck, NodeOutage};

fn test_node(name: &str, engine: &str, models: &Value) -> NodeV1 {
    let caps = json!({ format!("agent_{engine}"): 8 });
    NodeV1 {
        name: name.into(),
        node_id: Some(name.into()),
        cell_id: "c0".into(),
        status: NodeStatus::Active,
        drained: false,
        degraded: false,
        outage: NodeOutage::Clear,
        host_fault_strikes: 0,
        boot_id: None,
        beat_seq: 1,
        last_beat_ms: Some(1_000),
        spec_sha256: None,
        spec: Some(json!({
            "capacities_total": caps,
            "engine_models": { engine: models }
        })),
        warm_bases: Vec::new(),
        power: None,
        build_sha: None,
        node_version: None,
        load1_milli: Some(0),
        cpu_pct_tenths: Some(10),
        mem_available_mb: Some(65_536),
        mem_total_bytes: None,
        mem_avail_bytes: None,
        tmpfs_free_mb: None,
        tmpfs_total_mb: None,
        capacities: Some(caps),
        beat_check: NodeBeatCheck::default(),
        beat_state: Some("idle".into()),
        unready_reasons: Vec::new(),
        scratch_free_mb: None,
        scratch_total_mb: None,
        ephemeral_ram_budget_bytes: None,
        disks: Vec::new(),
        upgrade: None,
        guardian: None,
        gate_toolchain: None,
        local_quotas: Vec::new(),
    }
}

fn test_preset(id: &str, engine: &str, model: &str, grade: SkillGrade) -> GradedPreset {
    GradedPreset {
        preset_id: id.into(),
        engine_label: engine.into(),
        model_label: model.into(),
        model_profile: ModelProfile::Default,
        execution_profile: None,
        cost_rank: 10,
        state: PresetState::Active,
        onboarded_grade: Some(grade),
        calibrated_grade: Some(grade),
        locked_grade: Some(grade),
        window_start_ms: 0,
        cooling_until_ms: None,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_event: 1,
    }
}

#[test]
fn live_node_filter_respects_spec_engine_models() {
    let nodes = vec![
        test_node("n199", "agy", &json!(["ark/kimi-k3.1-pro"])),
        test_node("n252", "agy", &json!(["gemini-helium-high"])),
        test_node("n-bad", "agy", &json!([123])),
    ];
    let catalog = vec![
        test_preset("agy-l1-helium", "agy", "gemini-helium-high", SkillGrade::L1),
        test_preset("n199-l2-kimi", "agy", "ark/kimi-k3.1-pro", SkillGrade::L2),
        test_preset(
            "agy-l3-neon",
            "agy",
            "gemini-pro-orchestrator-neon",
            SkillGrade::L3,
        ),
    ];
    let snap199 = snapshot_from_v1(&nodes[0], 1_000);
    assert_eq!(
        snap199.engine_models.get("agy"),
        Some(&vec!["ark/kimi-k3.1-pro".to_string()])
    );
    let kept: Vec<String> = filter_catalog_by_live_nodes(catalog, &nodes, 1_000)
        .into_iter()
        .map(|p| p.preset_id)
        .collect();
    assert_eq!(kept, vec!["agy-l1-helium", "n199-l2-kimi"]);
}

#[test]
fn semantic_axis_classifier_parses_json_and_falls_back_to_rules() {
    use super::super::semantic_classifier::{
        ClassifierSource, classify_task_axes, parse_axis_json,
    };

    assert_eq!(
        parse_axis_json(r#"{"difficulty":"l3","urgency":"interactive"}"#),
        Some((TaskDifficulty::L3, TaskUrgency::Interactive))
    );
    assert_eq!(
        parse_axis_json("Thinking...\n```json\n{\"difficulty\":\"l1\",\"urgency\":\"async\"}\n```"),
        Some((TaskDifficulty::L1, TaskUrgency::Async))
    );
    assert_eq!(
        parse_axis_json(r#"{"difficulty":" L2 ","urgency":"Async"}"#),
        Some((TaskDifficulty::L2, TaskUrgency::Async))
    );
    assert_eq!(parse_axis_json("not valid json"), None);

    // Without SPAWN_AXIS_CLASSIFIER_* env and force_llm=false, deterministically uses rule-two-axis
    let cls = classify_task_axes("修复 bwrap 沙箱软链逃逸，今晚后台跑完就行", false);
    assert_eq!(cls.difficulty, TaskDifficulty::L3);
    assert_eq!(cls.urgency, TaskUrgency::Async);
    assert_eq!(cls.source, ClassifierSource::RuleTwoAxis {});
}

struct MockResp(u16, Option<(&'static str, &'static str)>, String);

fn serve_responses(responses: Vec<MockResp>) -> (String, std::thread::JoinHandle<usize>) {
    let server = tiny_http::Server::http("127.0.0.1:0").expect("bind test server");
    let url = format!("http://{}", server.server_addr());
    let handle = std::thread::spawn(move || {
        let mut handled = 0usize;
        for MockResp(status, hdr, body) in responses {
            let Ok(req) = server.recv() else { break };
            handled += 1;
            let mut resp = tiny_http::Response::from_string(body).with_status_code(status);
            if let Some((k, v)) = hdr {
                resp = resp.with_header(
                    tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("header"),
                );
            }
            req.respond(resp).expect("respond");
        }
        handled
    });
    (url, handle)
}

#[test]
fn semantic_classifier_classifies_outputs_and_bounds_retries() {
    use super::super::semantic_classifier::{AttemptOutcome, classify_curl_output, run_with_retry};
    use std::time::Duration;

    let ok_body = format!(
        "{}\n200",
        json!({"content":[{"type":"text","text":"{\"difficulty\":\"L3\",\"urgency\":\"Async\"}"}]})
    );
    assert_eq!(
        classify_curl_output(Some(0), ok_body.as_bytes()),
        AttemptOutcome::Parsed(TaskDifficulty::L3, TaskUrgency::Async)
    );
    assert_eq!(
        classify_curl_output(Some(0), b"{bad json\n200"),
        AttemptOutcome::NonRetryable
    );
    assert_eq!(
        classify_curl_output(Some(0), b"\xff\xfe bad proxy body\n502"),
        AttemptOutcome::Retryable
    );
    assert!(super::super::semantic_classifier::PROMPT_TEXT.contains("ORTHOGONAL"));
    assert!(!super::super::semantic_classifier::PROMPT_TEXT.contains("Raft Fig.8"));
    assert!(!super::super::semantic_classifier::PROMPT_TEXT.contains("Cairn spec"));
    for status in [408, 429, 503] {
        let payload = format!("{{\"error\":\"tmp\"}}\n{status}");
        assert_eq!(
            classify_curl_output(Some(0), payload.as_bytes()),
            AttemptOutcome::Retryable
        );
    }
    for status in [401, 402, 403, 404] {
        let payload = format!("{{\"error\":\"hard\"}}\n{status}");
        assert_eq!(
            classify_curl_output(Some(0), payload.as_bytes()),
            AttemptOutcome::HardUnavailable
        );
    }
    assert_eq!(
        classify_curl_output(Some(0), b"{\"error\":\"bad\"}\n400"),
        AttemptOutcome::NonRetryable
    );
    for code in [28, 56] {
        assert_eq!(
            classify_curl_output(Some(code), b""),
            AttemptOutcome::Retryable
        );
    }
    for code in [6, 7, 60] {
        assert_eq!(
            classify_curl_output(Some(code), b""),
            AttemptOutcome::HardUnavailable
        );
    }

    let mut calls = 0usize;
    let res = run_with_retry(
        Duration::from_secs(8),
        &[Duration::from_millis(1); 2],
        |_| {
            calls += 1;
            if calls < 3 {
                AttemptOutcome::Retryable
            } else {
                AttemptOutcome::Parsed(TaskDifficulty::L2, TaskUrgency::Interactive)
            }
        },
    );
    assert_eq!(
        res,
        AttemptOutcome::Parsed(TaskDifficulty::L2, TaskUrgency::Interactive)
    );
    assert_eq!(calls, 3);

    for (budget, delay, sent, exp) in [
        (
            8,
            1,
            AttemptOutcome::HardUnavailable,
            AttemptOutcome::HardUnavailable,
        ),
        (
            8,
            1,
            AttemptOutcome::NonRetryable,
            AttemptOutcome::NonRetryable,
        ),
        (
            2,
            1_100,
            AttemptOutcome::Retryable,
            AttemptOutcome::NonRetryable,
        ),
    ] {
        calls = 0;
        let out = run_with_retry(
            Duration::from_secs(budget),
            &[Duration::from_millis(delay)],
            |_| {
                calls += 1;
                sent
            },
        );
        assert_eq!((out, calls), (exp, 1));
    }
}

fn call_ep_for_test(
    base_url: &str,
    model: &str,
    token: &str,
    brief: &str,
    max_budget: std::time::Duration,
    backoffs: &[std::time::Duration],
) -> Option<(TaskDifficulty, TaskUrgency)> {
    use super::super::semantic_classifier::{
        AttemptOutcome, EndpointConfig, call_llm_classifier_with_policy,
    };
    let ep = EndpointConfig {
        base_url: base_url.trim_end_matches('/').into(),
        model: model.into(),
        token: zeroize::Zeroizing::new(token.into()),
    };
    match call_llm_classifier_with_policy(&ep, brief, max_budget, backoffs) {
        AttemptOutcome::Parsed(d, u) => Some((d, u)),
        _ => None,
    }
}

#[test]
fn semantic_classifier_retries_429_and_5xx_via_http() {
    use std::time::Duration;

    let ok_json =
        json!({"content":[{"type":"text","text":"{\"difficulty\":\"L3\",\"urgency\":\"Async\"}"}]})
            .to_string();
    let (url_a, th_a) = serve_responses(vec![
        MockResp(429, Some(("Retry-After", "1")), "rate limited".into()),
        MockResp(503, None, "unavailable".into()),
        MockResp(200, None, ok_json),
    ]);
    let got = call_ep_for_test(
        &url_a,
        "test-model",
        "test-token",
        "fix raft bug",
        Duration::from_secs(8),
        &[Duration::from_millis(10), Duration::from_millis(10)],
    );
    assert_eq!(got, Some((TaskDifficulty::L3, TaskUrgency::Async)));
    assert_eq!(th_a.join().expect("server a"), 3);

    let (url_b, th_b) = serve_responses(vec![MockResp(401, None, "unauthorized".into())]);
    assert_eq!(
        call_ep_for_test(
            &url_b,
            "test-model",
            "test-token",
            "fix typo",
            Duration::from_secs(8),
            &[Duration::from_millis(10)],
        ),
        None
    );
    assert_eq!(th_b.join().expect("server b"), 1);
}

#[test]
fn semantic_classifier_auto_degrades_for_one_hour_and_falls_back_in_order() {
    use super::super::semantic_classifier::{
        CooldownTracker, EndpointConfig, call_llm_classifier_with_policy, run_endpoint_chain,
    };
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let mk = |u: &str, m: &str, t: &str| EndpointConfig {
        base_url: u.trim_end_matches('/').into(),
        model: m.into(),
        token: zeroize::Zeroizing::new(t.into()),
    };
    let run_http =
        |eps: &[EndpointConfig], tr: &std::sync::Mutex<CooldownTracker>, now: u64, brief: &str| {
            let backoffs = [Duration::from_millis(10)];
            run_endpoint_chain(eps, tr, now, |ep, b| {
                call_llm_classifier_with_policy(ep, brief, b, &backoffs)
            })
        };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let state_path =
        std::env::temp_dir().join(format!("spawn-axis-cd-{}-{nanos}.json", std::process::id()));
    let _guard = Cleanup(state_path.clone());

    let fb_ok =
        json!({"content":[{"type":"text","text":"{\"difficulty\":\"L3\",\"urgency\":\"Async\"}"}]})
            .to_string();
    let pri_ok = json!({"content":[{"type":"text","text":"{\"difficulty\":\"L2\",\"urgency\":\"Interactive\"}"}]}).to_string();
    let (pri_url, pri_th) = serve_responses(vec![
        MockResp(402, None, r#"{"error":{"type":"billing_error"}}"#.into()),
        MockResp(200, None, pri_ok.clone()),
        MockResp(200, None, pri_ok),
    ]);
    let (fb_url, fb_th) = serve_responses(vec![
        MockResp(200, None, fb_ok.clone()),
        MockResp(200, None, fb_ok.clone()),
        MockResp(200, None, fb_ok),
    ]);
    let pri_secret = "secret-primary-tok-0123456789";
    let fb_secret = "secret-fallback-tok-0123456789";
    let eps = [
        mk(&pri_url, "model_pri", pri_secret),
        mk(&fb_url, "model_fb1", fb_secret),
    ];

    let tracker = std::sync::Mutex::new(CooldownTracker::new(Some(state_path.clone()), 3_600));
    // 1. Primary 402 -> zero retry, trips 3600s, falls back immediately to fb1.
    assert_eq!(
        run_http(&eps, &tracker, 10_000, "brief 1"),
        Some((TaskDifficulty::L3, TaskUrgency::Async, "model_fb1".into()))
    );
    let persisted = std::fs::read_to_string(&state_path).expect("state file written");
    assert!(!persisted.contains(pri_secret));
    assert!(!persisted.contains(fb_secret));
    assert_eq!(
        std::fs::metadata(&state_path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // 2. 60s later: Primary skipped (0 requests), hits fb1 directly.
    assert_eq!(
        run_http(&eps, &tracker, 10_060, "brief 2"),
        Some((TaskDifficulty::L3, TaskUrgency::Async, "model_fb1".into()))
    );

    // 3. t=13_599 on brand-new tracker (sibling process/restart): still skipped.
    let tracker2 = std::sync::Mutex::new(CooldownTracker::new(Some(state_path.clone()), 3_600));
    assert_eq!(
        run_http(&eps, &tracker2, 13_599, "brief 3"),
        Some((TaskDifficulty::L3, TaskUrgency::Async, "model_fb1".into()))
    );

    // 4. t=13_600 (exactly 1h later): single half-open probe recovers Primary.
    assert_eq!(
        run_http(&eps, &tracker2, 13_600, "brief 4"),
        Some((
            TaskDifficulty::L2,
            TaskUrgency::Interactive,
            "model_pri".into()
        ))
    );

    // 5. t=13_605: recovered Primary serves directly.
    assert_eq!(
        run_http(&eps, &tracker, 13_605, "brief 5"),
        Some((
            TaskDifficulty::L2,
            TaskUrgency::Interactive,
            "model_pri".into()
        ))
    );
    assert_eq!(pri_th.join().expect("pri server"), 3);
    assert_eq!(fb_th.join().expect("fb server"), 3);
}

#[test]
fn semantic_classifier_cooldown_retrips_and_counts_soft_streak() {
    use super::super::semantic_classifier::{
        AttemptOutcome, CooldownTracker, EndpointConfig, run_endpoint_chain,
    };
    let mk = |u: &str, m: &str, t: &str| EndpointConfig {
        base_url: u.trim_end_matches('/').into(),
        model: m.into(),
        token: zeroize::Zeroizing::new(t.into()),
    };
    let run_mock = |eps: &[EndpointConfig],
                    tr: &std::sync::Mutex<CooldownTracker>,
                    now: u64,
                    f: &mut dyn FnMut(&str) -> AttemptOutcome| {
        run_endpoint_chain(eps, tr, now, |ep, _| f(&ep.model))
    };
    // Half-open still 402 re-trips for another full 3600s; all degraded => None with 0 calls.
    let mem = std::sync::Mutex::new(CooldownTracker::new(None, 3_600));
    let unit_eps = [
        mk("http://127.0.0.1:1", "m1", "t"),
        mk("http://127.0.0.1:2", "m2", "t"),
    ];
    let mut hits = Vec::new();
    let _ = run_mock(&unit_eps, &mem, 1_000, &mut |m| {
        hits.push(m.to_string());
        AttemptOutcome::HardUnavailable
    });
    assert_eq!(hits, vec!["m1", "m2"]);
    hits.clear();
    assert!(
        run_mock(&unit_eps, &mem, 2_000, &mut |m| {
            hits.push(m.to_string());
            AttemptOutcome::HardUnavailable
        })
        .is_none()
    );
    assert!(hits.is_empty());
    let _ = run_mock(&unit_eps[..1], &mem, 4_600, &mut |m| {
        hits.push(m.to_string());
        AttemptOutcome::HardUnavailable
    });
    assert_eq!(hits, vec!["m1"]);
    hits.clear();
    assert!(
        run_mock(&unit_eps[..1], &mem, 8_199, &mut |m| {
            hits.push(m.to_string());
            AttemptOutcome::Parsed(TaskDifficulty::L1, TaskUrgency::Async)
        })
        .is_none()
    );
    assert!(hits.is_empty());

    // Single isolated NonRetryable does NOT trip 1h cooldown; 2 consecutive DO trip it.
    let tr = std::sync::Mutex::new(CooldownTracker::new(None, 3_600));
    let one = [mk("http://127.0.0.1:3", "mt", "t")];
    hits.clear();
    for t in [100, 101] {
        let _ = run_mock(&one, &tr, t, &mut |m| {
            hits.push(m.to_string());
            AttemptOutcome::NonRetryable
        });
    }
    let _ = run_mock(&one, &tr, 102, &mut |m| {
        hits.push(m.to_string());
        AttemptOutcome::Parsed(TaskDifficulty::L1, TaskUrgency::Async)
    });
    assert_eq!(hits, vec!["mt", "mt"]);
}

#[test]
fn semantic_classifier_endpoint_key_strips_secrets_and_handles_edge_cases() {
    use super::super::semantic_classifier::{AttemptOutcome, CooldownTracker, endpoint_key};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    assert_eq!(
        endpoint_key(
            "https://user:secret@api.deepseek.com/anthropic?api_key=leak#frag",
            "m"
        ),
        "https://api.deepseek.com/anthropic|m"
    );
    assert_eq!(
        endpoint_key("https://api.example.com?email=a@b.com", "m"),
        "https://api.example.com|m"
    );
    assert_eq!(
        endpoint_key("user:secret@proxy.internal:8080/v1?k=v", "m"),
        "proxy.internal:8080/v1|m"
    );
    assert_eq!(
        endpoint_key("user:secret@proxy.internal:8080/v1", "m"),
        endpoint_key("proxy.internal:8080/v1", "m")
    );

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "spawn-axis-del-{}-{nanos}.json",
        std::process::id()
    ));
    let _guard = Cleanup(path.clone());
    let key = endpoint_key("https://api.example.com", "m");
    let mut tr = CooldownTracker::new(Some(path.clone()), 3_600);

    // Trip at t=1_000 -> until 4_600; half-open at 4_600 holds 30s lease so 4_605 skips.
    tr.record(&key, false, AttemptOutcome::HardUnavailable, 1_000);
    assert_eq!(tr.begin_probe(&key, 4_600), Some(true));
    assert_eq!(tr.begin_probe(&key, 4_605), None);

    // Single NonRetryable on a half-open probe immediately re-trips for another 3600s.
    tr.record(&key, true, AttemptOutcome::NonRetryable, 4_600);
    assert_eq!(tr.begin_probe(&key, 8_199), None);

    // Deleting the persisted state file clears in-memory degraded state on next probe.
    std::fs::remove_file(&path).expect("remove state file");
    assert_eq!(tr.begin_probe(&key, 8_199), Some(false));
}

#[test]
fn semantic_classifier_token_file_enforces_mode_path_and_single_line() {
    use super::super::semantic_classifier::resolve_endpoint_token;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct Cleanup(Vec<PathBuf>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let base = std::env::temp_dir();
    let valid = base.join(format!("spawn-tok-valid-{}-{nanos}", std::process::id()));
    let open = base.join(format!("spawn-tok-0644-{}-{nanos}", std::process::id()));
    let multiline = base.join(format!("spawn-tok-nl-{}-{nanos}", std::process::id()));
    let link = base.join(format!("spawn-tok-link-{}-{nanos}", std::process::id()));
    let _guard = Cleanup(vec![
        valid.clone(),
        open.clone(),
        multiline.clone(),
        link.clone(),
    ]);

    std::fs::write(&valid, "tok_valid_0123456789abcdef\n").expect("write valid");
    std::fs::set_permissions(&valid, std::fs::Permissions::from_mode(0o600)).expect("chmod valid");

    std::fs::write(&open, "tok_valid_0123456789abcdef\n").expect("write open");
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).expect("chmod open");

    std::fs::write(&multiline, "tok_line1_01234567\ntok_line2_89abcdef\n")
        .expect("write multiline");
    std::fs::set_permissions(&multiline, std::fs::Permissions::from_mode(0o600))
        .expect("chmod multiline");

    symlink(&valid, &link).expect("symlink");

    let valid_s = valid.to_str().expect("utf8 path");
    assert_eq!(
        resolve_endpoint_token(None, Some(valid_s))
            .as_deref()
            .map(String::as_str),
        Some("tok_valid_0123456789abcdef")
    );
    assert_eq!(
        resolve_endpoint_token(Some("env_tok_0123456789".into()), Some(valid_s))
            .as_deref()
            .map(String::as_str),
        Some("env_tok_0123456789")
    );
    assert!(resolve_endpoint_token(Some("env_bad\ntok".into()), Some(valid_s)).is_none());
    assert!(resolve_endpoint_token(Some("env_bad\rtok".into()), Some(valid_s)).is_none());
    assert!(resolve_endpoint_token(None, Some("relative/token.key")).is_none());
    assert!(resolve_endpoint_token(None, open.to_str()).is_none());
    assert!(resolve_endpoint_token(None, multiline.to_str()).is_none());
    assert!(resolve_endpoint_token(None, link.to_str()).is_none());
    assert!(
        call_ep_for_test(
            "http://127.0.0.1:9",
            "m",
            "bad\nurl=http://evil",
            "brief",
            Duration::from_secs(1),
            &[],
        )
        .is_none()
    );
}

#[test]
fn evaluator_report_ranks_model_harness_and_maps_six_scenarios() {
    use super::super::evaluator_report::api_evaluation;
    use spawn_core::control::TaskEpisode;
    use spawn_core::grading::FrictionSummary;

    let catalog = vec![
        test_preset(
            "fast-cc",
            "claude",
            "passthrough/deepseek-v4-1-flash-261214",
            SkillGrade::L2,
        ),
        test_preset(
            "slow-pi",
            "pi",
            "passthrough/deepseek-v4-1-flash-261214",
            SkillGrade::L2,
        ),
        test_preset(
            "l3-agy",
            "agy",
            "gemini-pro-orchestrator-neon",
            SkillGrade::L3,
        ),
    ];
    let mk_ep = |id: i64,
                 first: &str,
                 final_p: &str,
                 outcome: &str,
                 rework: u32,
                 secs: i64|
     -> TaskEpisode {
        serde_json::from_value(json!({
            "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
            "session_id": format!("s{id}"), "brief": "task", "model": "default",
            "difficulty": "l2", "preset_id": final_p, "first_preset_id": first,
            "pinned": false, "state": "landed", "outcome": outcome,
            "rework": rework, "quality_rejections": rework, "reroutes": u32::from(first != final_p),
            "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
            "review_sync_points": [], "gate_verdicts": [],
            "assigned_seq": id, "assigned_at_ms": 1_000, "delivered_at_ms": 1_000,
            "closed_at_ms": 1_000 + secs * 1_000, "updated_at_ms": 1_000 + secs * 1_000,
            "stages": []
        }))
        .expect("valid test episode")
    };
    let episodes = vec![
        mk_ep(1, "fast-cc", "fast-cc", "landed", 0, 60),
        mk_ep(2, "fast-cc", "fast-cc", "landed", 0, 70),
        mk_ep(3, "fast-cc", "fast-cc", "landed", 0, 80),
        mk_ep(4, "fast-cc", "fast-cc", "landed", 0, 75),
        mk_ep(5, "fast-cc", "fast-cc", "landed", 0, 65),
        mk_ep(6, "slow-pi", "slow-pi", "over_budget", 0, 500),
        mk_ep(7, "slow-pi", "slow-pi", "over_budget", 0, 520),
        mk_ep(8, "slow-pi", "slow-pi", "over_budget", 0, 510),
        mk_ep(9, "slow-pi", "slow-pi", "landed", 0, 400),
        mk_ep(10, "slow-pi", "slow-pi", "landed", 0, 410),
        // Two step-up reroutes caused by router misclassification (not model blame)
        mk_ep(11, "l1-tiny", "l3-agy", "landed", 1, 140),
        mk_ep(12, "l1-tiny", "l3-agy", "landed", 1, 150),
    ];
    let report = api_evaluation(
        &catalog,
        &[],
        &episodes,
        &Prices::built_in(),
        &FrictionSummary::default(),
        10_000,
    );
    let board = report["model_harness_leaderboard"].as_array().unwrap();
    assert_eq!(board[0]["preset_id"], "fast-cc");
    assert_eq!(board[0]["harness"], "claude");
    assert_eq!(board[0]["clean_pass_bps"], 10_000);
    assert_eq!(board[0]["recommended_fit"], "interactive_fast");

    let slow = board.iter().find(|r| r["preset_id"] == "slow-pi").unwrap();
    assert_eq!(slow["timeout_samples"], 3);
    assert_eq!(slow["clean_pass_bps"], 4_000);
    assert_eq!(slow["recommended_fit"], "degraded_review");

    let attr = &report["loss_attribution"];
    assert_eq!(attr["router_misclassification"], 2);
    assert_eq!(attr["model_capability_or_speed"], 3);
    assert_eq!(attr["primary_bottleneck"], "model_capability_or_speed");

    let diags = report["rsi_diagnostics"].as_array().unwrap();
    assert!(diags.iter().any(|d| d["id"] == "model-health:slow-pi"
        && d["blame_bucket"] == "model_capability_or_speed"
        && d["expected_score_gain"] == 12));
    assert!(diags.iter().any(|d| d["id"] == "router:misclassification"
        && d["blame_bucket"] == "router_misclassification"));
    assert_eq!(report["scenario_matrix"].as_array().unwrap().len(), 6);
    assert_eq!(report["system_score"]["pool_readiness_score"], 100);
}

fn timed_episode(
    id: i64,
    p: &str,
    diff: &str,
    outcome: &str,
    secs: i64,
    closed: i64,
) -> spawn_core::control::TaskEpisode {
    serde_json::from_value(json!({
        "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": format!("s{id}"), "brief": "task", "model": "default",
        "difficulty": diff, "preset_id": p, "first_preset_id": p,
        "pinned": false, "state": "landed", "outcome": outcome,
        "rework": 0, "quality_rejections": 0, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": id, "assigned_at_ms": closed - secs * 1_000,
        "delivered_at_ms": closed - secs * 1_000,
        "closed_at_ms": closed, "updated_at_ms": closed, "stages": []
    }))
    .expect("valid test episode")
}

#[test]
fn drift_guard_disjoint_windows_mix_shift_live_downweight_and_harness_matrix() {
    use super::super::drift_matrix::{
        DAY_MS, append_drift_and_harness_diagnostics, build_model_harness_matrix,
        detect_preset_drift,
    };
    use super::super::evaluator_report::api_evaluation;
    use spawn_core::grading::FrictionSummary;

    let now = 40 * DAY_MS;
    let catalog = vec![
        test_preset("drifted-cc", "claude", "model-x", SkillGrade::L2),
        test_preset("steady-cc", "claude", "model-shared", SkillGrade::L2),
        test_preset("slow-pi", "pi", "model-shared", SkillGrade::L2),
        test_preset("tiny-cc", "claude", "model-tiny", SkillGrade::L2),
        test_preset("mix-cc", "claude", "model-mix", SkillGrade::L2),
    ];
    let mut eps = Vec::new();
    let mut id = 1;
    let mut add = |p: &str, diff: &str, out: &str, secs: i64, days: std::ops::Range<i64>| {
        for d in days {
            eps.push(timed_episode(id, p, diff, out, secs, now - d * DAY_MS));
            id += 1;
        }
    };
    add("drifted-cc", "l2", "landed", 60, 10..15);
    add("drifted-cc", "l2", "over_budget", 400, 1..4);
    add("drifted-cc", "l2", "landed", 90, 4..6);
    add("steady-cc", "l2", "landed", 60, 10..15);
    add("steady-cc", "l2", "landed", 65, 1..6);
    add("slow-pi", "l2", "landed", 200, 1..6);
    add("tiny-cc", "l2", "landed", 60, 10..15);
    add("tiny-cc", "l2", "over_budget", 500, 1..3);
    add("mix-cc", "l1", "landed", 100, 10..15);
    add("mix-cc", "l3", "landed", 150, 1..6);

    let (drift, drifted_ids) = detect_preset_drift(&catalog, &eps, now);
    assert!(drifted_ids.contains("drifted-cc"));
    assert!(!drifted_ids.contains("steady-cc"));
    assert!(!drifted_ids.contains("tiny-cc"));
    assert!(!drifted_ids.contains("mix-cc"));
    let find = |pid: &str| drift.iter().find(|r| r["preset_id"] == pid).unwrap();
    assert_eq!(find("drifted-cc")["drift_status"], "degraded");
    assert_eq!(find("tiny-cc")["drift_status"], "insufficient_data");
    assert_eq!(find("mix-cc")["drift_status"], "stable");
    assert_eq!(find("mix-cc")["mix_shifted"], true);

    // Live routing sheds drifted-cc's stale pre-drift baseline so its CleanPass drops to 40%.
    let (cands, _) = build_live_candidates(
        &catalog,
        &[],
        &eps,
        &Prices::built_in(),
        TaskDifficulty::L2,
        now,
    );
    let drifted_cand = cands
        .iter()
        .find(|c| c.preset.preset_id == "drifted-cc")
        .unwrap();
    assert_eq!(drifted_cand.peer_evidence.judged_samples, 5);
    assert_eq!(drifted_cand.peer_evidence.clean_pass_bps(), Some(4_000));

    // Model x Harness 2D matrix groups model-shared across claude vs pi and emits harness-gap.
    let report = api_evaluation(
        &catalog,
        &[],
        &eps,
        &Prices::built_in(),
        &FrictionSummary::default(),
        now,
    );
    let mh = build_model_harness_matrix(report["model_harness_leaderboard"].as_array().unwrap());
    let shared = mh.iter().find(|m| m["model"] == "model-shared").unwrap();
    assert_eq!(shared["best_harness"], "claude");
    assert_eq!(shared["harness_count"], 2);
    assert!(
        shared["comparison_note"]
            .as_str()
            .unwrap()
            .contains("vs pi")
    );

    let mut diags = Vec::new();
    append_drift_and_harness_diagnostics(&mut diags, &drift, &mh);
    assert!(diags.iter().any(|d| d["id"] == "model-drift:drifted-cc"));
    assert!(
        diags
            .iter()
            .any(|d| d["id"] == "harness-gap:model-shared" && d["target"] == "slow-pi")
    );
}

#[test]
fn detect_preset_drift_ignores_episodes_before_window_start_ms() {
    use super::super::drift_matrix::{DAY_MS, detect_preset_drift};

    let now = 40 * DAY_MS;
    let mut preset = test_preset("reset-cc", "claude", "model-x", SkillGrade::L2);
    preset.window_start_ms = now - 8 * DAY_MS;
    let catalog = vec![preset];
    let mut eps = Vec::new();
    for i in 0..5 {
        eps.push(timed_episode(
            i + 1,
            "reset-cc",
            "l2",
            "landed",
            60,
            now - 12 * DAY_MS + i * 1_000,
        ));
    }
    for i in 0..5 {
        eps.push(timed_episode(
            i + 10,
            "reset-cc",
            "l2",
            "over_budget",
            300,
            now - 2 * DAY_MS + i * 1_000,
        ));
    }

    let (drift, drifted_ids) = detect_preset_drift(&catalog, &eps, now);
    assert!(!drifted_ids.contains("reset-cc"));
    let row = drift.iter().find(|r| r["preset_id"] == "reset-cc").unwrap();
    assert_eq!(row["baseline_samples"], 0);
    assert_eq!(row["recent_samples"], 5);
    assert_eq!(row["drift_status"], "insufficient_data");
}

#[test]
fn model_harness_matrix_deduplicates_same_harness_presets() {
    use super::super::drift_matrix::{
        DAY_MS, append_drift_and_harness_diagnostics, build_model_harness_matrix,
    };
    use super::super::evaluator_report::api_evaluation;
    use spawn_core::grading::FrictionSummary;

    let now = 40 * DAY_MS;
    let catalog = vec![
        test_preset(
            "agy-helium-xhigh",
            "agy",
            "gemini-helium-xhigh",
            SkillGrade::L3,
        ),
        test_preset(
            "agy-helium-xhigh-acc2",
            "agy",
            "gemini-helium-xhigh",
            SkillGrade::L2,
        ),
    ];
    let mut eps = Vec::new();
    for i in 0..5 {
        eps.push(timed_episode(
            i + 1,
            "agy-helium-xhigh",
            "l3",
            "landed",
            120,
            now - 2 * DAY_MS + i * 1_000,
        ));
        let mut slow = timed_episode(
            i + 10,
            "agy-helium-xhigh-acc2",
            "l2",
            "landed",
            300,
            now - 2 * DAY_MS + i * 1_000,
        );
        slow.quality_rejections = 2;
        eps.push(slow);
    }

    let report = api_evaluation(
        &catalog,
        &[],
        &eps,
        &Prices::built_in(),
        &FrictionSummary::default(),
        now,
    );
    let mh = build_model_harness_matrix(report["model_harness_leaderboard"].as_array().unwrap());
    let entry = mh
        .iter()
        .find(|m| m["model"] == "gemini-helium-xhigh")
        .unwrap();
    assert_eq!(entry["harness_count"], 1);
    assert_eq!(entry["harnesses"].as_array().unwrap().len(), 1);
    assert_eq!(entry["best_preset_id"], "agy-helium-xhigh");
    assert_eq!(entry["comparison_note"], "");

    let mut diags = Vec::new();
    append_drift_and_harness_diagnostics(&mut diags, &[], &mh);
    assert!(
        !diags
            .iter()
            .any(|d| d["id"] == "harness-gap:gemini-helium-xhigh")
    );
}

fn friction_view_fixture(
    now: i64,
    since: i64,
) -> (
    Vec<GradedPreset>,
    Vec<TaskEpisode>,
    Vec<spawn_postgres::TaskFriction>,
) {
    use spawn_core::grading::{FrictionBucket, FrictionIncident};
    use spawn_postgres::TaskFriction;

    let mut p1 = test_preset("fast-l1", "agy", "gemini-helium-low", SkillGrade::L1);
    let mut p2 = test_preset("steady-l2", "claude", "model-l2", SkillGrade::L2);
    p1.window_start_ms = since;
    p2.window_start_ms = since;
    let eps: Vec<_> = (0..10)
        .map(|i| {
            let mut ep = timed_episode(
                i + 1,
                "steady-l2",
                "l2",
                "landed",
                200,
                now - 2 * 86_400_000 + i * 1_000,
            );
            ep.quality_rejections = 1;
            ep
        })
        .collect();
    let mk = |days_ago: i64, wasted_secs: u64, sample: &str| TaskFriction {
        task_id: 501,
        mission_id: Some(1),
        recorded_at_ms: now - days_ago * 86_400_000,
        incident: FrictionIncident {
            bucket: FrictionBucket::ControllerHostFault {},
            wasted_secs,
        },
        sample: Some(sample.into()),
        judged: true,
    };
    (
        vec![p1, p2],
        eps,
        vec![
            mk(4, 60, "oldest fault"),
            mk(3, 120, "older fault"),
            mk(2, 180, "latest host fault"),
        ],
    )
}

#[test]
fn timed_friction_view_exposes_24h_recency_samples_and_task_primary_bottleneck() {
    use super::super::SystemFrictionView;
    use super::super::drift_matrix::DAY_MS;
    use super::super::evaluator_report::api_evaluation_live;
    use spawn_core::grading::FrictionBucket;

    let (now, since) = (40 * DAY_MS, 30 * DAY_MS);
    let (catalog, eps, rows) = friction_view_fixture(now, since);
    let view = SystemFrictionView::from_rows(&rows, 10, since, now);
    assert_eq!(
        (
            view.incidents_24h,
            view.incidents_7d,
            view.affected_tasks_24h
        ),
        (Some(0), Some(3), Some(0))
    );
    assert_eq!(
        view.by_bucket[&FrictionBucket::ControllerHostFault {}]
            .latest_sample
            .as_deref(),
        Some("latest host fault")
    );
    let cls = json!({"mode": "auto", "effective_method": "llm-two-axis", "configured_endpoints": 2, "cooling_endpoints": 1, "primary_model": "model_api/test"});
    let rep = api_evaluation_live(
        &catalog,
        &[],
        &eps,
        &Prices::built_in(),
        &view,
        now,
        Some(cls.clone()),
        Some(3600),
    );
    assert_eq!(rep["reprobe_interval_secs"], 3600);
    assert_eq!(rep["classifier_status"], cls);
    let attr = &rep["loss_attribution"];
    assert_eq!(attr["system_friction"], 3);
    assert_eq!(attr["system_friction_tasks"], 1);
    assert_eq!(attr["system_friction_24h"], 0);
    assert_eq!(attr["system_friction_tasks_24h"], 0);
    assert_eq!(attr["window_since_ms"], since);
    assert_eq!(attr["primary_bottleneck"], "model_capability_or_speed");
    let row = rep["model_harness_leaderboard"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["preset_id"] == "steady-l2")
        .unwrap();
    assert_eq!(row["median_exec_secs"], 200);
    assert_eq!(row["median_queue_secs"], 0);
    assert_eq!(row["median_verify_secs"], 30);
    assert_eq!(row["infra_fault_samples"], 0);
    let fr = rep["rsi_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == "friction:controller_host_fault")
        .unwrap();
    assert_eq!(fr["severity"], "info");
    assert!(fr["finding"].as_str().unwrap().contains("0 in 24h"));
}

#[test]
fn latency_only_drift_reports_before_after_and_medium_severity() {
    use super::super::drift_matrix::append_drift_and_harness_diagnostics;

    let mut drift_diags = Vec::new();
    append_drift_and_harness_diagnostics(
        &mut drift_diags,
        &[json!({
            "preset_id": "steady-l2",
            "drift_status": "degraded",
            "quality_drift": false,
            "latency_drift": true,
            "baseline_clean_pass_bps": 4000,
            "recent_clean_pass_bps": 8077,
            "baseline_samples": 5,
            "recent_samples": 52,
            "baseline_p80_secs": 1646,
            "recent_p80_secs": 2500,
            "p80_ratio_bps": 15188,
        })],
        &[],
    );
    assert_eq!(drift_diags[0]["severity"], "medium");
    assert_eq!(drift_diags[0]["rsi_command"], "spawn grade diagnose --json");
    assert!(
        drift_diags[0]["finding"]
            .as_str()
            .unwrap()
            .contains("40.0%->80.7% (n=5->52)")
    );
}

#[test]
fn live_replay_respects_preset_window_start_ms() {
    use super::super::drift_matrix::DAY_MS;
    use spawn_core::grading::resource_router::RoutingPolicy;

    let now = 40 * DAY_MS;
    let mut preset = test_preset("reset-l2", "claude", "model-l2", SkillGrade::L2);
    preset.window_start_ms = now - 5 * DAY_MS;
    let catalog = vec![preset];
    let eps = vec![
        timed_episode(1, "reset-l2", "l2", "landed", 100, now - 10 * DAY_MS),
        timed_episode(2, "reset-l2", "l2", "landed", 120, now - DAY_MS),
    ];
    let reports = evaluate_live_replays(
        &catalog,
        &[],
        &eps,
        &Prices::built_in(),
        &[RoutingPolicy::Auto],
    );
    assert_eq!(reports[0].sample_coverage.total_records, 1);
}

#[test]
fn production_audit_fixes_scenario_evidence_recovery_diag_and_llm_missing_fail_closed() {
    use super::super::drift_matrix::DAY_MS;
    use super::super::eval_router::build_gate_report;
    use super::super::evaluator_report::api_evaluation;
    use spawn_core::grading::FrictionSummary;
    use spawn_core::grading::resource_router::RoutingPolicy;

    let now = 40 * DAY_MS;
    let catalog = vec![
        test_preset(
            "recovered-cc",
            "claude",
            "passthrough/deepseek-v4-1-flash-261214",
            SkillGrade::L2,
        ),
        test_preset(
            "broken-l3",
            "agy",
            "gemini-pro-orchestrator-neon",
            SkillGrade::L3,
        ),
        test_preset("cold-l3", "agy", "gemini-helium-xhigh", SkillGrade::L3),
    ];
    let mut eps = Vec::new();
    let mut id = 1;
    let mut push_ep = |p: &str, diff: &str, out: &str, rw: u32, qr: u32, days: &[i64]| {
        for d in days {
            let mut ep = timed_episode(id, p, diff, out, 120, now - d * DAY_MS);
            ep.rework = rw;
            ep.quality_rejections = qr;
            eps.push(ep);
            id += 1;
        }
    };
    push_ep("recovered-cc", "l2", "landed", 0, 0, &[10, 11, 12, 13]);
    push_ep(
        "recovered-cc",
        "l2",
        "landed",
        1,
        1,
        &[14, 15, 16, 17, 18, 19],
    );
    push_ep(
        "recovered-cc",
        "l2",
        "landed",
        0,
        0,
        &[1, 2, 2, 3, 3, 4, 4, 5, 5],
    );
    push_ep("recovered-cc", "l2", "landed", 1, 1, &[6]);
    push_ep("broken-l3", "l3", "landed", 0, 0, &[1, 2, 3]);
    push_ep("broken-l3", "l3", "landed", 1, 1, &[1, 2, 3, 4, 5, 5, 6]);

    let rep = api_evaluation(
        &catalog,
        &[],
        &eps,
        &Prices::built_in(),
        &FrictionSummary::default(),
        now,
    );
    let diags = rep["rsi_diagnostics"].as_array().unwrap();
    assert!(!diags.iter().any(|d| d["id"] == "model-health:recovered-cc"));
    assert!(diags.iter().any(|d| d["id"] == "model-health:broken-l3"));

    let l3_cell = rep["scenario_matrix"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["difficulty"] == "l3" && c["urgency"] == "interactive")
        .unwrap();
    assert_eq!(l3_cell["selected_preset_id"], "cold-l3");
    assert_eq!(l3_cell["evidence_mode"], "cold_start");

    let missing_llm = json!({
        "method": "rule-two-axis",
        "requested_llm": true,
        "llm_cases": 0,
        "difficulty_acc_bps": 5000,
        "urgency_acc_bps": 9666,
        "fatal_l3_to_l1_misses": 0,
    });
    let gate = build_gate_report(&missing_llm, None, RoutingPolicy::Auto);
    assert_eq!(gate["verdict"], "reject_regression");
    assert_eq!(gate["difficulty_floor_bps"], 8_500);
    assert_eq!(gate["urgency_floor_bps"], 9_000);
    assert!(
        gate["reason"]
            .as_str()
            .unwrap()
            .contains("0 cases used llm-two-axis")
    );
}

#[test]
fn eval_router_checks_adversarial_60_and_quarantines_cold_start_priors() {
    use super::super::eval_router::{build_gate_report, eval_classifier_json};
    use spawn_core::grading::resource_replay::{
        ObservedTaskOutcome, ReplayVerdict, SanitizedReplayRecord,
    };
    use spawn_core::grading::resource_router::{
        BillingSpec, DataScope, ModelCapabilities, NodeHealthState, NodeIsolation,
        NodeResourceSnapshot, PeerOutcome, PeerTaskObservation, ResourceCandidate,
        ResourceRoutingRequest, RoutingPolicy, WarmBaseState, aggregate_peer_evidence,
    };

    let cases = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../evals/routing/adversarial_60.json"
    ))
    .unwrap();
    let cls = eval_classifier_json(&cases, false).unwrap();
    assert_eq!(cls["total"], 60);
    assert_eq!(cls["fatal_l3_to_l1_misses"], 0);
    assert_eq!(
        build_gate_report(&cls, None, RoutingPolicy::Auto)["verdict"],
        "promote"
    );

    let mk_cand = |id: &str, model: &str, obs: Vec<PeerTaskObservation>| ResourceCandidate {
        candidate_id: format!("{id}@n252"),
        preset: test_preset(id, "claude", model, SkillGrade::L2),
        permission: PermissionState::Authorized {},
        capabilities: ModelCapabilities {
            tags: vec!["tool_use".into()],
            max_context_tokens: 200_000,
        },
        allowed_data_scopes: vec![DataScope::Public, DataScope::Internal],
        billing: BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(50_000),
        },
        node: NodeResourceSnapshot {
            node_id: "n252".into(),
            node_name: "n252".into(),
            health: NodeHealthState::Ready {},
            isolation: NodeIsolation::Namespace {},
            supported_engines: vec!["claude".into()],
            engine_models: BTreeMap::new(),
            labels: Vec::new(),
            capacity_slots: 8,
            free_slots: 8,
            active_queue_depth: 0,
            estimated_queue_wait_secs: 0,
            load1_milli: 0,
            mem_available_mb: 65_536,
            warm_base: WarmBaseState::Warm {},
        },
        peer_evidence: aggregate_peer_evidence(&obs)
            .into_values()
            .next()
            .unwrap_or_default(),
    };
    let good_obs: Vec<_> = (0..6)
        .map(|_| PeerTaskObservation {
            preset_id: "emp-good".into(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::FirstPass {},
            queue_secs: 0,
            prep_secs: 10,
            exec_secs: 60,
            verify_secs: 20,
        })
        .collect();
    let mk_rec = |alt: ResourceCandidate| SanitizedReplayRecord {
        task_key: "t".into(),
        dispatched_at_ms: 1_000,
        baseline_preset_id: "base".into(),
        baseline_node_name: Some("n252".into()),
        observed: ObservedTaskOutcome {
            verdict: ReplayVerdict::Timeout {},
            delivery_secs: Some(480),
            incremental_cash_micro_usd: Some(50_000),
        },
        request: ResourceRoutingRequest {
            difficulty: TaskDifficulty::L2,
            policy: RoutingPolicy::Auto,
            ..Default::default()
        },
        candidates: vec![mk_cand("base", "m-base", Vec::new()), alt],
        pools: Vec::new(),
    };
    let prior_recs = vec![mk_rec(mk_cand("cold", "m-cold", Vec::new()))];
    assert_eq!(
        build_gate_report(&cls, Some(&prior_recs), RoutingPolicy::Auto)["verdict"],
        "hold_insufficient_empirical"
    );
    let emp_recs: Vec<_> = (0..5)
        .map(|_| mk_rec(mk_cand("emp-good", "m-good", good_obs.clone())))
        .collect();
    assert_eq!(
        build_gate_report(&cls, Some(&emp_recs), RoutingPolicy::Auto)["verdict"],
        "promote"
    );
}

fn mk_eval_cand(id: &str, obs: &[PeerTaskObservation]) -> ResourceCandidate {
    ResourceCandidate {
        candidate_id: format!("{id}@n252"),
        preset: test_preset(id, "claude", id, SkillGrade::L2),
        permission: PermissionState::Authorized {},
        capabilities: ModelCapabilities {
            tags: vec!["tool_use".into()],
            max_context_tokens: 200_000,
        },
        allowed_data_scopes: vec![DataScope::Public, DataScope::Internal],
        billing: BillingSpec::PayPerUse {
            per_pass_cash_micro_usd: Some(50_000),
        },
        node: NodeResourceSnapshot {
            node_id: "n252".into(),
            node_name: "n252".into(),
            health: NodeHealthState::Ready {},
            isolation: NodeIsolation::Namespace {},
            supported_engines: vec!["claude".into()],
            engine_models: BTreeMap::new(),
            labels: Vec::new(),
            capacity_slots: 8,
            free_slots: 8,
            active_queue_depth: 0,
            estimated_queue_wait_secs: 0,
            load1_milli: 0,
            mem_available_mb: 65_536,
            warm_base: WarmBaseState::Warm {},
        },
        peer_evidence: aggregate_peer_evidence(obs)
            .into_values()
            .next()
            .unwrap_or_default(),
    }
}

fn mk_eval_obs(pid: &str, outcome: PeerOutcome, exec_secs: u64) -> Vec<PeerTaskObservation> {
    (0..6)
        .map(|_| PeerTaskObservation {
            preset_id: pid.into(),
            difficulty: TaskDifficulty::L2,
            outcome,
            queue_secs: 0,
            prep_secs: 10,
            exec_secs,
            verify_secs: 20,
        })
        .collect()
}

#[test]
fn eval_router_fail_closed_hardening_guards() {
    use super::super::eval_router::{build_gate_report, load_replay_records};
    use spawn_core::grading::resource_replay::{
        ObservedTaskOutcome, ReplayVerdict, SanitizedReplayRecord,
    };
    use spawn_core::grading::resource_router::{
        PeerOutcome, ResourceRoutingRequest, RoutingPolicy,
    };

    assert!(load_replay_records(false, None, || Err("no db".into())).is_err());
    assert!(
        load_replay_records(true, None, || Err("unused".into()))
            .unwrap()
            .is_none()
    );
    assert!(load_replay_records(true, Some("r.json"), || Ok(Vec::new())).is_err());

    let llm_low = json!({"method":"llm-two-axis","difficulty_acc_bps":7000,"urgency_acc_bps":9500,"fatal_l3_to_l1_misses":0});
    let llm_ok = json!({"method":"llm-two-axis","difficulty_acc_bps":9000,"urgency_acc_bps":9500,"fatal_l3_to_l1_misses":0});
    let rule_ok = json!({"method":"rule-two-axis","difficulty_acc_bps":5000,"urgency_acc_bps":9000,"fatal_l3_to_l1_misses":0});
    let r_low = build_gate_report(&llm_low, None, RoutingPolicy::Auto);
    assert_eq!(r_low["verdict"], "reject_regression");
    assert_eq!(r_low["difficulty_floor_bps"], 8_500);
    assert_eq!(r_low["replay_gate"]["status"], "skipped_by_flag");
    assert_eq!(
        build_gate_report(&llm_ok, None, RoutingPolicy::Auto)["verdict"],
        "promote"
    );
    assert_eq!(
        build_gate_report(&rule_ok, None, RoutingPolicy::Auto)["verdict"],
        "promote"
    );

    let mk_rec = |verdict: ReplayVerdict, base: ResourceCandidate, alt: ResourceCandidate| {
        SanitizedReplayRecord {
            task_key: "t".into(),
            dispatched_at_ms: 1_000,
            baseline_preset_id: "base".into(),
            baseline_node_name: Some("n252".into()),
            observed: ObservedTaskOutcome {
                verdict,
                delivery_secs: Some(60),
                incremental_cash_micro_usd: Some(50_000),
            },
            request: ResourceRoutingRequest {
                difficulty: TaskDifficulty::L2,
                policy: RoutingPolicy::Auto,
                ..Default::default()
            },
            candidates: vec![base, alt],
            pools: Vec::new(),
        }
    };
    let good = mk_eval_cand(
        "emp-good",
        &mk_eval_obs("emp-good", PeerOutcome::FirstPass {}, 60),
    );
    let infra_recs: Vec<_> = (0..5)
        .map(|_| {
            mk_rec(
                ReplayVerdict::InfraFault {
                    bucket: spawn_core::grading::FrictionBucket::ControllerHostFault {},
                },
                mk_eval_cand("base", &[]),
                good.clone(),
            )
        })
        .collect();
    let infra_rep = build_gate_report(&rule_ok, Some(&infra_recs), RoutingPolicy::Auto);
    assert_eq!(infra_rep["verdict"], "hold_insufficient_empirical");
    assert_eq!(infra_rep["replay_gate"]["empirical_switched_count"], 5);
    assert_eq!(infra_rep["replay_gate"]["baseline_judged_count"], 0);

    let slow_base = mk_eval_cand(
        "base",
        &mk_eval_obs("base", PeerOutcome::Timeout { exec_secs: 600 }, 600),
    );
    let reg_alt = mk_eval_cand(
        "emp-bad",
        &mk_eval_obs("emp-bad", PeerOutcome::Timeout { exec_secs: 60 }, 60),
    );
    let reg_recs: Vec<_> = (0..5)
        .map(|_| {
            mk_rec(
                ReplayVerdict::FirstPass {},
                slow_base.clone(),
                reg_alt.clone(),
            )
        })
        .collect();
    assert_eq!(
        build_gate_report(&rule_ok, Some(&reg_recs), RoutingPolicy::Auto)["verdict"],
        "reject_regression"
    );
}

#[test]
fn calibrate_preset_demotes_on_timeouts_and_p80_tail_breach() {
    use spawn_core::grading::{
        AgentTaskVerdict, CalibrationDecision, TaskOutcomeSample, calibrate_preset,
    };

    let mut p = test_preset("slow-l2", "claude", "slow-model", SkillGrade::L2);
    p.locked_grade = None;
    let timeout_samples: Vec<TaskOutcomeSample> = (1..=5)
        .map(|id| TaskOutcomeSample {
            task_id: id,
            verdict: AgentTaskVerdict::FirstPass {},
            timed_out: id <= 3,
            exec_secs: Some(300),
        })
        .collect();
    assert!(matches!(
        calibrate_preset(&p, &timeout_samples),
        CalibrationDecision::Demote {
            from_grade: SkillGrade::L2,
            to_grade: SkillGrade::L1,
            first_pass: 2,
            total: 5,
        }
    ));

    let slow_tail: Vec<TaskOutcomeSample> = (1..=5)
        .map(|id| TaskOutcomeSample {
            task_id: id,
            verdict: AgentTaskVerdict::FirstPass {},
            timed_out: false,
            exec_secs: Some(600),
        })
        .collect();
    assert!(matches!(
        calibrate_preset(&p, &slow_tail),
        CalibrationDecision::Demote {
            from_grade: SkillGrade::L2,
            to_grade: SkillGrade::L1,
            ..
        }
    ));
}

#[test]
fn router_truth_zero_opp_cross_tier_by_difficulty_and_axis_record() {
    use crate::grading::evaluator_report::api_evaluation;
    use crate::model_prices::Prices;
    use spawn_core::grading::FrictionSummary;

    let ssd = test_preset(
        "seed-serving-dev",
        "claude",
        "model_api/seed-serving-dev-test-20261128",
        SkillGrade::L2,
    );
    match billing_for_preset(&ssd, &Prices::built_in(), &BTreeMap::new()) {
        BillingSpec::Subscription {
            base_opportunity_micro_usd,
            ..
        } => assert_eq!(base_opportunity_micro_usd, 0),
        other => panic!("expected zero-opp Subscription for $0 preset, got {other:?}"),
    }

    let mut obs = Vec::new();
    for _ in 0..5 {
        obs.push(PeerTaskObservation {
            preset_id: "agy-helium-xhigh".into(),
            difficulty: TaskDifficulty::L3,
            outcome: PeerOutcome::FirstPass {},
            queue_secs: 5,
            prep_secs: 15,
            exec_secs: 280,
            verify_secs: 60,
        });
        obs.push(PeerTaskObservation {
            preset_id: "seed-serving-dev".into(),
            difficulty: TaskDifficulty::L2,
            outcome: PeerOutcome::FirstPass {},
            queue_secs: 5,
            prep_secs: 15,
            exec_secs: 220,
            verify_secs: 60,
        });
    }
    let peer_map = aggregate_peer_evidence(&obs);
    assert!(
        resolve_peer_evidence(&peer_map, "agy-helium-xhigh", TaskDifficulty::L2).is_sufficient()
    );
    assert!(
        resolve_peer_evidence(&peer_map, "agy-helium-xhigh", TaskDifficulty::L1).is_sufficient()
    );
    assert!(
        !resolve_peer_evidence(&peer_map, "seed-serving-dev", TaskDifficulty::L3).is_sufficient()
    );

    let mut eps = Vec::new();
    let now = 1_760_000_000_000i64;
    for i in 0..5 {
        eps.push(timed_episode(
            i + 1,
            "agy-helium-xhigh",
            "l1",
            "landed",
            100,
            now - 10_000,
        ));
        let mut l3 = timed_episode(
            i + 10,
            "agy-helium-xhigh",
            "l3",
            "landed",
            300,
            now - 10_000,
        );
        if i == 0 {
            l3.quality_rejections = 1;
        }
        eps.push(l3);
    }
    let p_l3 = test_preset(
        "agy-helium-xhigh",
        "agy",
        "gemini-helium-xhigh",
        SkillGrade::L3,
    );
    let rep = api_evaluation(
        &[p_l3],
        &[],
        &eps,
        &Prices::built_in(),
        &FrictionSummary::default(),
        now,
    );
    let row = rep["model_harness_leaderboard"][0].clone();
    assert_eq!(row["by_difficulty"]["l1"]["judged_samples"], 5);
    assert_eq!(row["by_difficulty"]["l1"]["clean_pass_bps"], 10_000);
    assert_eq!(row["by_difficulty"]["l3"]["judged_samples"], 5);
    assert_eq!(row["by_difficulty"]["l3"]["clean_pass_bps"], 8_000);
}

#[test]
fn classification_record_with_axis_tracks_urgency_and_classifier_source() {
    use crate::grading::classification_record_with_axis;
    use crate::grading::semantic_classifier::{AxisClassification, ClassifierSource};
    use spawn_core::grading::{RoutingDecision, classify_difficulty};

    let cls = classify_difficulty("fix typo in README");
    let dec = RoutingDecision {
        preset_id: "agy-helium-low".into(),
        model_profile: spawn_core::event::ModelProfile::Cheap,
        engine_label: Some("agy".into()),
        model_label: Some("gemini-helium-low".into()),
        difficulty: TaskDifficulty::L1,
        routed_difficulty: TaskDifficulty::L1,
        required_grade: SkillGrade::L1,
        preset_grade: SkillGrade::L1,
        cost_rank: 2,
        explicit: false,
        execution_profile: None,
        reprobe: false,
    };
    let llm_axis = AxisClassification {
        difficulty: TaskDifficulty::L1,
        urgency: TaskUrgency::Async,
        source: ClassifierSource::LlmTwoAxis {
            model: "ds-flash".into(),
        },
    };
    let rec_llm = classification_record_with_axis(&cls, &dec, Some(&llm_axis));
    assert_eq!(rec_llm["rules"], "llm-two-axis");
    assert_eq!(rec_llm["urgency"], "async");
    assert_eq!(rec_llm["classifier"]["method"], "llm-two-axis");

    let rule_axis = AxisClassification {
        difficulty: TaskDifficulty::L1,
        urgency: TaskUrgency::Interactive,
        source: ClassifierSource::RuleTwoAxis {},
    };
    let rec_rule = classification_record_with_axis(&cls, &dec, Some(&rule_axis));
    assert_eq!(rec_rule["rules"], "brief-v3");
    assert_eq!(rec_rule["urgency"], "interactive");
    assert_eq!(rec_rule["classifier"]["method"], "rule-two-axis");
}

#[test]
fn pg_explicit_difficulty_and_urgency_route_through_effect_first_router() {
    use crate::Flags;
    use crate::missions::assign;
    use spawn_postgres::testing::TestSchema;

    let schema = TestSchema::new("cli_grading_diff_router");
    let store = schema.store();
    let mission = store
        .mission_add("DiffRouter", &json!([]), "human")
        .unwrap();
    let m = mission.to_string();
    store
        .grading_record(&json!({
            "type": "preset.registered", "preset_id": "mid-l2", "engine_label": "claude",
            "model_label": "gemini-helium-high", "model_profile": "default", "cost_rank": 1
        }))
        .unwrap();
    store
        .grading_record(&json!({
            "type": "preset.onboarded", "preset_id": "mid-l2", "from_state": "unexamined",
            "to_state": "active", "to_grade": "l2", "passed": 1, "total": 1,
            "failed_cases": [], "suite": "s"
        }))
        .unwrap();
    let f = Flags::parse_with_switches(
        &[
            "--mission",
            &m,
            "--kind",
            "ephemeral",
            "--worker",
            "w1",
            "--brief",
            "fix small parser bug",
            "--difficulty",
            "l2",
        ]
        .map(str::to_string),
        &["again", "pin"],
    )
    .unwrap();
    let answer = assign(&store, &f).unwrap();
    assert_eq!(answer["routing_policy"], json!("auto"));
    assert!(answer["routing_explanation"].is_object());

    let uf = Flags::parse_with_switches(
        &[
            "--mission",
            &m,
            "--kind",
            "ephemeral",
            "--worker",
            "w2",
            "--brief",
            "fix small parser bug",
            "--urgency",
            "async",
        ]
        .map(str::to_string),
        &["again", "pin"],
    )
    .unwrap();
    assert_eq!(assign(&store, &uf).unwrap()["preset_id"], json!("mid-l2"));
}

#[test]
fn evaluator_uses_30d_attribution_and_honest_sla_blame() {
    use super::super::evaluator_report::api_evaluation;

    let day = 86_400_000i64;
    let now = 60 * day;
    let mut old_step = test_ep(1, "p-l2", TaskDifficulty::L2, now - 40 * day);
    old_step.first_preset_id = Some("p-l1".into());
    old_step.preset_id = Some("p-l2".into());
    old_step.rework = 1;
    old_step.quality_rejections = 1;
    old_step.reroutes = 1;
    old_step.outcome = EpisodeOutcome::Landed;
    let mut old_step2 = old_step.clone();
    old_step2.task_id = 2;
    let mut recent_step = old_step.clone();
    recent_step.task_id = 3;
    recent_step.assigned_at_ms = now - 5 * day;
    recent_step.delivered_at_ms = Some(now - 5 * day);
    recent_step.closed_at_ms = Some(now - 5 * day + 60_000);
    recent_step.updated_at_ms = now - 5 * day + 60_000;

    // L3 preset with >=5 samples: fast exec (220s) but long queue+verify (> exec), forcing L1/L2 fallback.
    let mut l3_eps = Vec::new();
    for id in 10..15 {
        let mut ep = test_ep(id, "fast-l3", TaskDifficulty::L3, now - 2 * day);
        ep.delivered_at_ms = Some(now - 2 * day + 400_000);
        ep.closed_at_ms = Some(now - 2 * day + 620_000);
        ep.updated_at_ms = now - 2 * day + 620_000;
        ep.outcome = EpisodeOutcome::Landed;
        ep.stages = vec![
            spawn_core::control::EpisodeStage {
                event_seq: id * 10 + 1,
                at_ms: now - 2 * day + 620_000,
                kind: spawn_core::control::ControlRecordKind::TaskReported,
            },
            spawn_core::control::EpisodeStage {
                event_seq: id * 10 + 2,
                at_ms: now - 2 * day + 920_000,
                kind: spawn_core::control::ControlRecordKind::TaskGated,
            },
        ];
        l3_eps.push(ep);
    }
    let mut episodes = vec![old_step, old_step2, recent_step];
    episodes.extend(l3_eps);
    let catalog = vec![test_preset(
        "fast-l3",
        "agy",
        "gemini-helium-xhigh",
        SkillGrade::L3,
    )];
    let mut node = test_node("n252", "agy", &json!(["gemini-helium-xhigh"]));
    node.last_beat_ms = Some(now);
    let rep = api_evaluation(
        &catalog,
        &[node],
        &episodes,
        &Prices::built_in(),
        &spawn_core::grading::FrictionSummary::default(),
        now,
    );
    // Only the 1 recent step-up counts inside 30d (ancient 2 excluded).
    assert_eq!(
        rep["loss_attribution"]["router_misclassification"],
        json!(1)
    );
    let diags = rep["rsi_diagnostics"].as_array().unwrap();
    let l2_sla = diags
        .iter()
        .find(|d| d["id"] == "sla-breach:l2:interactive")
        .expect("l2 interactive fell back to l3");
    assert_eq!(l2_sla["blame_bucket"], json!("router_misclassification"));
    let l3_sla = diags
        .iter()
        .find(|d| d["id"] == "sla-breach:l3:interactive")
        .expect("l3 queue+verify dominated exec");
    assert_eq!(l3_sla["blame_bucket"], json!("system_friction"));
    let cov = diags
        .iter()
        .find(|d| d["id"] == "cold-start:evidence-coverage");
    assert!(cov.is_none());
}

#[test]
fn evaluator_sla_handles_none_and_empirical_same_tier_peer() {
    use super::super::evaluator_report::api_evaluation;

    let (day, now) = (86_400_000i64, 60 * 86_400_000i64);
    let empty = api_evaluation(
        &[],
        &[],
        &[],
        &Prices::built_in(),
        &spawn_core::grading::FrictionSummary::default(),
        now,
    );
    let l2_none = empty["rsi_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == "sla-breach:l2:interactive")
        .expect("empty catalog must report no eligible candidate");
    let finding = l2_none["finding"].as_str().unwrap();
    assert_eq!(l2_none["blame_bucket"], json!("router_misclassification"));
    assert!(finding.contains("no eligible candidate"));
    assert!(!finding.contains("none (0s"));
    assert!(
        !l2_none["recommended_action"]
            .as_str()
            .unwrap()
            .contains("disable preset")
    );

    let mut episodes = Vec::new();
    for id in 1..=5 {
        let mut ep = test_ep(id, "emp-l2", TaskDifficulty::L2, now - 2 * day);
        ep.quality_rejections = u32::from(id <= 3);
        ep.rework = u32::from(id <= 3);
        episodes.push(ep);
    }
    for id in 10..15 {
        let mut ep = test_ep(id, "slow-l3", TaskDifficulty::L3, now - 2 * day);
        ep.closed_at_ms = Some(now - 2 * day + 500_000);
        ep.updated_at_ms = now - 2 * day + 500_000;
        episodes.push(ep);
    }
    let catalog = vec![
        test_preset("emp-l2", "claude", "m-l2", SkillGrade::L2),
        test_preset("slow-l3", "agy", "gemini-helium-xhigh", SkillGrade::L3),
    ];
    let mut n1 = test_node("n-c", "claude", &json!(["m-l2"]));
    let mut n2 = test_node("n-a", "agy", &json!(["gemini-helium-xhigh"]));
    n1.last_beat_ms = Some(now);
    n2.last_beat_ms = Some(now);
    let rep = api_evaluation(
        &catalog,
        &[n1, n2],
        &episodes,
        &Prices::built_in(),
        &spawn_core::grading::FrictionSummary::default(),
        now,
    );
    let l2 = rep["rsi_diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == "sla-breach:l2:interactive")
        .expect("slow l3 beats weak empirical l2");
    assert_eq!(l2["blame_bucket"], json!("model_capability_or_speed"));
    let l2_finding = l2["finding"].as_str().unwrap();
    assert!(!l2_finding.contains("no empirical"));
    assert!(l2_finding.contains("over l2 peers"));
}

fn test_ep(id: i64, preset: &str, diff: TaskDifficulty, ts: i64) -> TaskEpisode {
    serde_json::from_value(json!({
        "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": format!("s{id}"), "brief": "task", "model": "default",
        "difficulty": diff.as_str(), "preset_id": preset, "first_preset_id": preset,
        "pinned": false, "state": "landed", "outcome": "landed",
        "rework": 0, "quality_rejections": 0, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": id, "assigned_at_ms": ts, "delivered_at_ms": ts,
        "closed_at_ms": ts + 120_000, "updated_at_ms": ts + 120_000,
        "stages": []
    }))
    .expect("valid test episode")
}

#[test]
fn async_canary_respects_all_guardrails_and_hard_eligibility() {
    let (day, iv) = (86_400_000i64, 3_600_000i64);
    let now = 40 * day;
    let canary_ep = |id: i64, preset: &str, ts: i64| -> TaskEpisode {
        serde_json::from_value(json!({
            "task_id": id, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
            "session_id": format!("s{id}"), "brief": "task", "model": "default",
            "difficulty": "l2", "preset_id": preset, "first_preset_id": preset,
            "pinned": false, "state": "landed", "outcome": "landed",
            "rework": 0, "quality_rejections": 0, "reroutes": 0,
            "restarts": 0, "steals": 0, "deliveries": 1, "reports": 1,
            "review_sync_points": [], "gate_verdicts": [],
            "assigned_seq": id, "assigned_at_ms": ts, "delivered_at_ms": ts,
            "closed_at_ms": ts + 120_000, "updated_at_ms": ts + 120_000,
            "stages": []
        }))
        .expect("valid canary test episode")
    };
    let mut cooling = test_preset("locked-l2-cool", "claude", "m-d", SkillGrade::L2);
    cooling.cooling_until_ms = Some(now + 60_000);
    let catalog = vec![
        test_preset("locked-l2-old", "claude", "m-a", SkillGrade::L2),
        test_preset("locked-l2-new", "claude", "m-b", SkillGrade::L2),
        test_preset("locked-l2-busy", "claude", "m-c", SkillGrade::L2),
        cooling,
        test_preset("locked-l2-emp", "claude", "m-e", SkillGrade::L2),
        test_preset("locked-l2-exhausted", "agy", "m-f", SkillGrade::L2),
        test_preset("locked-l3", "agy", "m-g", SkillGrade::L3),
    ];
    let episodes: Vec<_> = (1..=5)
        .map(|id| canary_ep(id, "locked-l2-emp", now - 2 * day))
        .collect();
    let act = |id: &str, ms| PresetActivity {
        preset_id: id.into(),
        difficulty: TaskDifficulty::L2,
        last_assigned_ms: ms,
    };
    let activity = vec![
        act("locked-l2-old", now - 5 * day),
        act("locked-l2-new", now - 30 * 60_000),
        act("locked-l2-exhausted", now - 10 * day),
    ];
    let in_flight = BTreeMap::from([("locked-l2-busy".into(), 1usize)]);
    let eligible = |id: &str| id != "locked-l2-exhausted";
    let inputs = AsyncCanaryInputs {
        catalog: &catalog,
        episodes: &episodes,
        activity: &activity,
        in_flight: &in_flight,
    };
    let pick = |d, u, every| select_async_canary_preset(d, u, &inputs, (now, every), eligible);
    assert!(pick(TaskDifficulty::L2, TaskUrgency::Async, i64::MAX).is_none());
    assert!(pick(TaskDifficulty::L2, TaskUrgency::Interactive, iv).is_none());
    assert!(pick(TaskDifficulty::L3, TaskUrgency::Async, iv).is_none());
    let chosen = pick(TaskDifficulty::L2, TaskUrgency::Async, iv)
        .expect("must pick oldest eligible under-evidenced preset");
    assert_eq!(chosen.preset_id, "locked-l2-old");
    assert!(chosen.reprobe);
}

#[test]
fn multi_delivery_phase_timings_use_first_delivery() {
    let ep: TaskEpisode = serde_json::from_value(json!({
        "task_id": 9001, "mission_id": 1, "kind": "ephemeral", "agent_id": "a1",
        "session_id": "s9001", "brief": "multi", "model": "default",
        "difficulty": "l2", "preset_id": "p1", "first_preset_id": "p1",
        "pinned": false, "state": "landed", "outcome": "landed",
        "rework": 1, "quality_rejections": 0, "reroutes": 0,
        "restarts": 0, "steals": 0, "deliveries": 2, "reports": 2,
        "review_sync_points": [], "gate_verdicts": [],
        "assigned_seq": 1, "assigned_at_ms": 50_000,
        "first_delivered_at_ms": 100_000, "delivered_at_ms": 900_000,
        "closed_at_ms": 1_200_000, "updated_at_ms": 1_200_000,
        "stages": [
            {"event_seq": 2, "at_ms": 100_000, "kind": "TaskDelivered"},
            {"event_seq": 3, "at_ms": 700_000, "kind": "TaskReported"},
            {"event_seq": 4, "at_ms": 750_000, "kind": "TaskReviewed"},
            {"event_seq": 5, "at_ms": 900_000, "kind": "TaskDelivered"},
            {"event_seq": 6, "at_ms": 1_200_000, "kind": "TaskLanded"}
        ]
    }))
    .expect("valid multi-delivery episode");
    let (queue_secs, exec_secs, verify_secs, rework_secs) = phase_timings_secs(&ep);
    assert_eq!(
        (queue_secs, exec_secs, verify_secs, rework_secs),
        (50, 600, 50, 0)
    );
    let mut legacy = serde_json::to_value(&ep).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("first_delivered_at_ms");
    let legacy_ep: TaskEpisode = serde_json::from_value(legacy).unwrap();
    assert_eq!(phase_timings_secs(&legacy_ep).1, 600);
}

#[test]
fn evaluator_and_candidates_respect_preset_window_and_quality_step_up() {
    use super::super::evaluator_report::api_evaluation;

    let day = 86_400_000i64;
    let now = 40 * day;
    let win_start = now - 10 * day;
    let mut preset = test_preset("p-win", "claude", "m-win", SkillGrade::L2);
    preset.window_start_ms = win_start;
    let mut other = test_preset("p-high", "agy", "m-high", SkillGrade::L3);
    other.window_start_ms = win_start;
    let catalog = vec![preset, other];
    let mut n1 = test_node("n-c", "claude", &json!(["m-win"]));
    let mut n2 = test_node("n-a", "agy", &json!(["m-high"]));
    n1.last_beat_ms = Some(now);
    n2.last_beat_ms = Some(now);

    // Pre-window bad samples must not contaminate leaderboard, live candidates, or loss attribution.
    let mut old_bad = Vec::new();
    for id in 1..=6 {
        let mut ep = test_ep(id, "p-win", TaskDifficulty::L2, win_start - 5 * day);
        ep.quality_rejections = 2;
        ep.rework = 2;
        old_bad.push(ep);
    }
    // Failover reroute inside window with 0 quality rejections must not count as router_misclassification.
    let mut failover_ep = test_ep(20, "p-win", TaskDifficulty::L2, win_start + day);
    failover_ep.preset_id = Some("p-high".into());
    failover_ep.reroutes = 1;
    // Genuine post-window clean samples on p-win.
    let mut recent = vec![failover_ep];
    for id in 21..=25 {
        recent.push(test_ep(id, "p-win", TaskDifficulty::L2, win_start + day));
    }
    // One genuine step-up with quality_rejections > 0 inside window.
    let mut step_ep = test_ep(30, "p-win", TaskDifficulty::L2, win_start + 2 * day);
    step_ep.preset_id = Some("p-high".into());
    step_ep.reroutes = 1;
    step_ep.quality_rejections = 1;
    step_ep.rework = 1;
    recent.push(step_ep);

    let mut episodes = old_bad;
    episodes.extend(recent);

    let (cands, _) = build_live_candidates(
        &catalog,
        &[n1.clone(), n2.clone()],
        &episodes,
        &Prices::built_in(),
        TaskDifficulty::L2,
        now,
    );
    let cand = cands
        .iter()
        .find(|c| c.preset.preset_id == "p-win")
        .unwrap();
    assert_eq!(cand.peer_evidence.judged_samples, 7);
    assert_eq!(cand.peer_evidence.first_pass_samples, 6);

    let rep = api_evaluation(
        &catalog,
        &[n1, n2],
        &episodes,
        &Prices::built_in(),
        &spawn_core::grading::FrictionSummary::default(),
        now,
    );
    let row = rep["model_harness_leaderboard"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["preset_id"] == "p-win")
        .unwrap();
    assert_eq!(row["judged_samples"], json!(7));
    assert_eq!(
        rep["loss_attribution"]["router_misclassification"],
        json!(1)
    );
    assert_eq!(
        rep["loss_attribution"]["model_capability_or_speed"],
        json!(0)
    );
}

#[test]
fn evaluate_live_replays_matches_sanitized_replay_across_policies_and_nodes() {
    use spawn_core::control::EpisodeOutcome;
    use spawn_core::grading::resource_replay::evaluate_replay;

    let day = 86_400_000i64;
    let base_ts = 100 * day;
    let catalog = vec![
        test_preset("p-l1", "claude", "m-l1", SkillGrade::L1),
        test_preset("p-l2", "agy", "m-l2", SkillGrade::L2),
        test_preset("p-l3", "codex", "m-l3", SkillGrade::L3),
    ];

    let mut n_active_then_lost = test_node("n-flaky", "claude", &json!(["m-l1"]));
    n_active_then_lost.last_beat_ms = Some(base_ts + 2 * day);
    let mut n_ready = test_node("n-ready", "agy", &json!(["m-l2"]));
    n_ready.last_beat_ms = Some(base_ts + 30 * day);
    let mut n_drained = test_node("n-drained", "codex", &json!(["m-l3"]));
    n_drained.last_beat_ms = Some(base_ts + 30 * day);
    n_drained.drained = true;
    let mut n_degraded = test_node("n-degraded", "claude", &json!(["m-l1"]));
    n_degraded.last_beat_ms = Some(base_ts + 30 * day);
    n_degraded.degraded = true;
    let nodes = [n_active_then_lost, n_ready, n_drained, n_degraded];

    let mut episodes = Vec::new();
    for id in 1..=6 {
        episodes.push(test_ep(
            id,
            "p-l2",
            TaskDifficulty::L2,
            base_ts + id * 60_000,
        ));
    }
    let mut rework = test_ep(7, "p-l1", TaskDifficulty::L1, base_ts + 3 * day);
    rework.quality_rejections = 2;
    rework.rework = 2;
    episodes.push(rework);
    let mut timeout = test_ep(8, "p-l2", TaskDifficulty::L1, base_ts + 4 * day);
    timeout.outcome = EpisodeOutcome::OverBudget;
    episodes.push(timeout);
    let mut infra = test_ep(9, "p-l3", TaskDifficulty::L3, base_ts + 5 * day);
    infra.outcome = EpisodeOutcome::Aborted;
    episodes.push(infra);
    let mut late = test_ep(10, "p-l1", TaskDifficulty::L1, base_ts + 10 * day);
    late.outcome = EpisodeOutcome::Landed;
    episodes.push(late);

    let prices = Prices::built_in();
    for node_slice in [&nodes[..], &[][..]] {
        let records = build_sanitized_replay(&catalog, node_slice, &episodes, &prices);
        let streamed = evaluate_live_replays(
            &catalog,
            node_slice,
            &episodes,
            &prices,
            &RoutingPolicy::ALL,
        );
        assert_eq!(streamed.len(), RoutingPolicy::ALL.len());
        for (policy, got) in RoutingPolicy::ALL.iter().zip(streamed) {
            let expected = evaluate_replay(&records, *policy);
            assert_eq!(got, expected, "policy={policy} nodes={}", node_slice.len());
        }
    }
}
