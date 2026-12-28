//! End-to-end CLI and isolated PostgreSQL integration tests for:
//! - `spawn context intent check|adversarial-brief|witness-from-delivery`
//! - `spawn context preflight --intent` and `--contract` intent validation
//! - `spawn task contract` source-gate refusal of invalid `IntentSpec`

mod common;
#[path = "common/pg_schema.rs"]
mod pg_schema;

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use common::Scratch;
use pg_schema::schema_url;
use postgres::{Client, NoTls};
use serde_json::{Value, json};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::coord::{IntentSpec, Sha256};
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::port::CommandQueue;
use spawn_postgres::{Assignment, PostgresStore, testing::TestSchema};

const BIN: &str = env!("CARGO_BIN_EXE_spawn");
const BASE_SHA: &str = "0000000000000000000000000000000000000000";

struct ScratchDir(Scratch);
impl ScratchDir {
    fn new(tag: &str) -> Self {
        Self(Scratch::new("intent-cli", tag))
    }
    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.0.join(rel);
        if let Some(par) = p.parent() {
            std::fs::create_dir_all(par).unwrap();
        }
        std::fs::write(&p, bytes).unwrap();
        p
    }
}

fn run_spawn(args: &[&str], stdin: Option<&[u8]>, env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.env_clear().envs(env.iter().copied()).args(args);
    if let Some(b) = stdin {
        let mut ch = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        ch.stdin.take().unwrap().write_all(b).unwrap();
        ch.wait_with_output().unwrap()
    } else {
        cmd.output().unwrap()
    }
}

fn json_out(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid json ({e}); stdout={:?}; stderr={:?}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

const VALID_CHAIN_DSL: &str = r"
node root-parent
  must_hold: phase accounting sums to total_ms
  must_hold: SECRET_PARENT_INTENT_DO_NOT_LEAK
  must_not: silently drop anomalies
  positive p_acc oracle=conservation:wall_gap_ms:0: wall gap stays zero
  counterexample c_acc oracle=check:cargo-test: drift fails verification
  positive p_other oracle=check:clippy: sibling check stays green

node child-leaf
  must_hold: phase accounting sums to total_ms
  must_not: silently drop anomalies
  positive p_acc oracle=conservation:wall_gap_ms:0: wall gap stays zero
  counterexample c_acc oracle=check:cargo-test: drift fails verification

node child-other
  must_hold: SECRET_PARENT_INTENT_DO_NOT_LEAK
  must_not: silently drop anomalies
  positive p_other oracle=check:clippy: sibling check stays green
  counterexample c_other oracle=check:cargo-test: sibling regression fails

refine root-parent -> child-leaf, child-other
  cover p_acc -> child-leaf
  cover c_acc -> child-leaf
  cover p_other -> child-other
";

#[test]
fn cli_intent_check_dsl_json_and_violations() {
    let sc = ScratchDir::new("check");
    let dsl_path = sc.write("chain.intent", VALID_CHAIN_DSL.as_bytes());
    let dsl_s = dsl_path.to_str().unwrap();

    let ok_dsl = run_spawn(
        &[
            "context",
            "intent",
            "check",
            "--require-leaf-oracles",
            dsl_s,
        ],
        None,
        &[],
    );
    let ok_body = json_out(&ok_dsl);
    assert_eq!(
        (
            ok_dsl.status.code(),
            &ok_body["ok"],
            &ok_body["receipt"]["node_count"]
        ),
        (Some(0), &json!(true), &json!(3))
    );

    let ok_stdin = run_spawn(
        &[
            "context",
            "intent",
            "check",
            "--require-leaf-oracles",
            "--json",
            "-",
        ],
        Some(VALID_CHAIN_DSL.as_bytes()),
        &[],
    );
    assert_eq!(
        (ok_stdin.status.code(), json_out(&ok_stdin)),
        (Some(0), ok_body)
    );

    let valid_json = serde_json::to_vec(&json!({
        "nodes": [{
            "id": "n1", "must_hold": ["keep invariants"], "must_not": ["skip check"],
            "witnesses": [
                {"polarity": "positive", "id": "p1", "claim": "passes", "oracle": {"kind": "check", "name": "clippy"}},
                {"polarity": "counterexample", "id": "c1", "claim": "fails", "oracle": {"kind": "conservation", "metric": "wall_gap_ms", "max_violation": 0}}
            ]
        }]
    }))
    .unwrap();
    let jp = sc.write("chain.json", &valid_json);
    let ok_json = run_spawn(
        &[
            "context",
            "intent",
            "check",
            "--require-leaf-oracles",
            jp.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert_eq!(
        (ok_json.status.code(), &json_out(&ok_json)["ok"]),
        (Some(0), &json!(true))
    );

    let bad_dsl = "node bad\n  must_hold: x\n  must_not: y\n  positive p1: unanchored\n";
    let bad_out = run_spawn(
        &["context", "intent", "check", "--require-leaf-oracles", "-"],
        Some(bad_dsl.as_bytes()),
        &[],
    );
    let bad_v = json_out(&bad_out);
    let types: Vec<&str> = bad_v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["type"].as_str().unwrap())
        .collect();
    assert_eq!(bad_out.status.code(), Some(1));
    assert!(
        types.contains(&"missing_counterexample_witness") && types.contains(&"unanchored_witness")
    );
}

#[test]
fn cli_intent_adversarial_brief_strips_parent_context() {
    let sc = ScratchDir::new("brief");
    let dsl_path = sc.write("chain.intent", VALID_CHAIN_DSL.as_bytes());
    let dsl_s = dsl_path.to_str().unwrap();

    let brief_out = run_spawn(
        &[
            "context",
            "intent",
            "adversarial-brief",
            "--node",
            "child-leaf",
            dsl_s,
        ],
        None,
        &[],
    );
    let brief_raw = String::from_utf8_lossy(&brief_out.stdout);
    assert_eq!(brief_out.status.code(), Some(0));
    assert!(
        !brief_raw.contains("SECRET_PARENT_INTENT_DO_NOT_LEAK")
            && !brief_raw.contains("root-parent"),
        "adversarial brief leaked parent context: {brief_raw}"
    );
    let brief = json_out(&brief_out);
    assert_eq!(brief["node"]["id"], "child-leaf");
    assert!(
        brief["blind_round_trip_prompt"].is_string()
            && brief["adversarial_spec_gaming_prompt"].is_string()
            && brief["expected_tightness_receipt_schema"]["required"].is_array()
    );

    let missing = run_spawn(
        &[
            "context",
            "intent",
            "adversarial-brief",
            "--node",
            "no-such-node",
            dsl_s,
        ],
        None,
        &[],
    );
    assert_eq!(missing.status.code(), Some(1));
}

#[test]
fn cli_preflight_intent_flag_positive_and_negative() {
    let sc = ScratchDir::new("preflight-flag");
    let dsl_path = sc.write("chain.intent", VALID_CHAIN_DSL.as_bytes());
    let dsl_s = dsl_path.to_str().unwrap();

    let pf_ok = Command::new(BIN)
        .env_clear()
        .current_dir(&sc.0)
        .args(["context", "preflight", "--intent", dsl_s])
        .output()
        .unwrap();
    let pf_ok_j = json_out(&pf_ok);
    assert_eq!(
        (
            pf_ok.status.code(),
            &pf_ok_j["ok"],
            &pf_ok_j["intent"]["node_count"]
        ),
        (Some(0), &json!(true), &json!(3))
    );

    let bad_dsl = "node bad\n  must_hold: x\n  must_not: y\n  positive p1: unanchored\n";
    let pf_bad = run_spawn(
        &["context", "preflight", "--intent", "-"],
        Some(bad_dsl.as_bytes()),
        &[],
    );
    assert_eq!(pf_bad.status.code(), Some(1));
    assert!(
        json_out(&pf_bad)["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["check"] == "intent" && v["code"] == "missing_counterexample_witness")
    );
}

#[test]
fn cli_preflight_contract_intent_and_acceptance_coverage() {
    let sc = ScratchDir::new("preflight-contract");
    sc.write("src/ok.rs", b"pub fn ok() {}\n");
    let root_s = sc.0.to_str().unwrap();
    let good = sc.write(
        "c-good.json",
        serde_json::to_string(&json!({
            "goal": "good intent contract",
            "leases": [{"path": {"file": "src/ok.rs"}, "mode": "exclusive"}],
            "acceptance": [{"type": "check", "name": "clippy"}],
            "intent": {
                "id": "node-ok", "must_hold": ["keep invariants"], "must_not": ["regress"],
                "witnesses": [
                    {"polarity": "positive", "id": "p1", "claim": "clean", "oracle": {"kind": "check", "name": "clippy"}},
                    {"polarity": "counterexample", "id": "c1", "claim": "zero gap", "oracle": {"kind": "conservation", "metric": "wall_gap_ms", "max_violation": 0}}
                ]
            }
        }))
        .unwrap()
        .as_bytes(),
    );
    let ok_res = run_spawn(
        &[
            "context",
            "preflight",
            "--contract",
            good.to_str().unwrap(),
            "--touched",
            "src/ok.rs",
            "--repo-root",
            root_s,
        ],
        None,
        &[],
    );
    assert_eq!(
        (ok_res.status.code(), &json_out(&ok_res)["ok"]),
        (Some(0), &json!(true))
    );

    let bad = sc.write(
        "c-bad-acc.json",
        serde_json::to_string(&json!({
            "goal": "missing acceptance oracle",
            "leases": [{"path": {"file": "src/ok.rs"}, "mode": "exclusive"}],
            "acceptance": [{"type": "review"}],
            "intent": {
                "id": "node-bad", "must_hold": ["keep invariants"], "must_not": ["regress"],
                "witnesses": [{"polarity": "positive", "id": "p1", "claim": "clean", "oracle": {"kind": "check", "name": "clippy"}}]
            }
        }))
        .unwrap()
        .as_bytes(),
    );
    let bad_res = run_spawn(
        &[
            "context",
            "preflight",
            "--contract",
            bad.to_str().unwrap(),
            "--touched",
            "src/ok.rs",
            "--repo-root",
            root_s,
        ],
        None,
        &[],
    );
    assert_eq!(bad_res.status.code(), Some(1));
    let bad_j = json_out(&bad_res);
    let codes: Vec<&str> = bad_j["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["code"].as_str().unwrap())
        .collect();
    assert!(
        codes.contains(&"missing_counterexample_witness")
            && codes.contains(&"witness_acceptance_unmatched")
    );
}

fn seed_ambiguous_and_unclassified(
    store: &PostgresStore,
    admin: &mut Client,
    t1: i64,
    t5: i64,
    t0: i64,
) {
    let row = admin
        .query_one(
            "select agent_id, session_id from mission_tasks where id = $1",
            &[&t1],
        )
        .unwrap();
    let (agent1, sess1): (String, String) = (row.get(0), row.get(1));
    let cmd_id = store
        .submit(
            &Principal::new("spawn").unwrap(),
            &Submission {
                idempotency_key: IdempotencyKey::new("ambig-1").unwrap(),
                agent_id: AgentId::new(agent1).unwrap(),
                session_id: SessionId::new(sess1).unwrap(),
                action: CommandAction::Input {
                    text: "ping".into(),
                    tags: vec![],
                },
            },
        )
        .unwrap();
    admin
        .execute(
            "update spawn_commands set created_at_ms = $1 where id = $2",
            &[&(t0 + 1_500), &i64::try_from(cmd_id.0).unwrap()],
        )
        .unwrap();
    let ev_id: i64 = admin
        .query_one(
            "select spawn_control_record($1)",
            &[&json!({"type": "task.over_budget", "id": t5, "reason": "too big"})],
        )
        .unwrap()
        .get(0);
    admin
        .execute(
            "update spawn_events set recorded_at_ms = $1 where id = $2",
            &[&(t0 + 15_000), &ev_id],
        )
        .unwrap();
    admin
        .execute(
            "update mission_tasks set updated_at_ms = $1 where id = $2",
            &[&(t0 + 15_000), &t5],
        )
        .unwrap();
}

fn seed_leaky_delivery_window(store: &PostgresStore, admin: &mut Client, mission: i64, t0: i64) {
    let mk = |b: &str| {
        store
            .task_assign_as(&Assignment::new(mission, "ephemeral", "w", b, "default"))
            .expect("assign")
    };
    let (t1, t2, t3, t4, t5, t6) = (
        mk("infra 1"),
        mk("infra 2"),
        mk("quality 1"),
        mk("quality 2"),
        mk("over budget"),
        mk("manual"),
    );
    for (tid, at) in [
        (t1, t0 + 1_000),
        (t2, t0 + 2_000),
        (t3, t0 + 3_000),
        (t4, t0 + 4_000),
        (t5, t0 + 5_000),
        (t6, t0 + 6_000),
    ] {
        admin
            .execute(
                "update mission_tasks set created_at_ms = $1 where id = $2",
                &[&at, &tid],
            )
            .unwrap();
        admin
            .execute(
                "update mission_task_stage_facts set recorded_at_ms = $1 where task_id = $2",
                &[&at, &tid],
            )
            .unwrap();
    }
    seed_ambiguous_and_unclassified(store, admin, t1, t5, t0);
    for (i, (tid, verdict)) in [
        (t1, "conflict"),
        (t2, "conflict"),
        (t3, "rejected"),
        (t4, "rejected"),
    ]
    .into_iter()
    .enumerate()
    {
        store
            .task_delivered(tid, 100 + i64::try_from(i).unwrap())
            .unwrap();
        assert!(
            store
                .task_reported_with(tid, "done", Some(BASE_SHA))
                .unwrap()
        );
        let rec = json!({
            "type": "task.gated", "id": tid, "verdict": verdict,
            "revision": 0, "candidate": BASE_SHA, "base": BASE_SHA, "gate_ms": 100
        });
        store.integrator_record(&rec).unwrap();
    }
    for (tid, by, end_ms) in [
        (t1, "spawn-integrate", t0 + 11_000),
        (t2, "spawn-integrate", t0 + 12_000),
        (t3, "spawn-integrate", t0 + 13_000),
        (t4, "spawn-integrate", t0 + 14_000),
        (t6, "human", t0 + 16_000),
    ] {
        let cid: i64 = admin
            .query_one(
                "select spawn_control_record($1)",
                &[&json!({"type": "task.cancelled", "id": tid, "by": by, "reason": "test"})],
            )
            .unwrap()
            .get(0);
        admin
            .execute(
                "update spawn_events set recorded_at_ms = $1 where id = $2",
                &[&end_ms, &cid],
            )
            .unwrap();
        admin
            .execute(
                "update mission_tasks set state = 'cancelled', updated_at_ms = $1 where id = $2",
                &[&end_ms, &tid],
            )
            .unwrap();
    }
    admin
        .execute(
            "delete from mission_task_stage_facts where task_id = $1",
            &[&t1],
        )
        .unwrap();
}

#[test]
fn pg_witness_from_delivery_emits_and_roundtrips_counterexamples() {
    let schema = TestSchema::new("intent_delivery_witness");
    let store = schema.store();
    let db_url = schema_url(&schema);
    let env = [("SPAWN_DATABASE_URL", db_url.as_str())];
    let mut admin = Client::connect(&db_url, NoTls).expect("pg admin");
    let mission = store
        .mission_add("Intent delivery loop", &json!([]), "human")
        .expect("mission");
    seed_leaky_delivery_window(&store, &mut admin, mission, 1_790_812_800_000);

    let ms = mission.to_string();
    let w_json = run_spawn(
        &[
            "context",
            "intent",
            "witness-from-delivery",
            "--since",
            "2026-10-01T00:00:00Z",
            "--until",
            "2026-10-02T00:00:00Z",
            "--mission",
            &ms,
            "--format",
            "json",
        ],
        None,
        &env,
    );
    assert_eq!(
        w_json.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&w_json.stderr)
    );
    let wj = json_out(&w_json);
    assert_eq!(wj["mission_id"], json!(mission));
    let ids: Vec<&str> = wj["witnesses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "wall_gap_zero",
            "zero_unclassified_events",
            "zero_ambiguous_actors",
            "fail_infra_friction",
            "fail_quality_rejected"
        ]
    );

    let w_dsl = run_spawn(
        &[
            "context",
            "intent",
            "witness-from-delivery",
            "--since",
            "2026-10-01T00:00:00Z",
            "--until",
            "2026-10-02T00:00:00Z",
            "--mission",
            &ms,
            "--format",
            "dsl",
        ],
        None,
        &env,
    );
    assert_eq!(w_dsl.status.code(), Some(0));
    let dsl_lines = String::from_utf8_lossy(&w_dsl.stdout);
    for needle in [
        "counterexample wall_gap_zero oracle=conservation:wall_gap_ms:0",
        "counterexample zero_unclassified_events oracle=conservation:unclassified_events:0",
        "counterexample zero_ambiguous_actors oracle=conservation:ambiguous_actors:0",
        "counterexample fail_infra_friction oracle=conservation:failure_infra_friction:0",
        "counterexample fail_quality_rejected oracle=conservation:failure_quality_rejected:0",
    ] {
        assert!(
            dsl_lines.contains(needle),
            "missing '{needle}' in:\n{dsl_lines}"
        );
    }
    let mut roundtrip = String::from(
        "node live-feedback\n  must_hold: delivery conservation holds\n  must_not: ignore delivery gaps\n  positive p_clean oracle=check:scorecard: delivery report passes\n",
    );
    for line in dsl_lines.lines() {
        roundtrip.push_str("  ");
        roundtrip.push_str(line);
        roundtrip.push('\n');
    }
    let checked = run_spawn(
        &["context", "intent", "check", "--require-leaf-oracles", "-"],
        Some(roundtrip.as_bytes()),
        &[],
    );
    assert_eq!(
        (checked.status.code(), &json_out(&checked)["ok"]),
        (Some(0), &json!(true))
    );
}

fn write_pg_contract(sc: &ScratchDir, name: &str, intent: &Value, acc: Option<Value>) -> PathBuf {
    let snap = Sha256::of(b"base-snap").to_string();
    let mut obj = json!({
        "goal": name, "source": "default",
        "base": {"commit": BASE_SHA, "snapshot": snap}, "intent": intent
    });
    if let Some(a) = acc {
        obj["acceptance"] = a;
    }
    sc.write(name, serde_json::to_string(&obj).unwrap().as_bytes())
}

#[test]
fn pg_task_contract_source_gate_rejects_bad_intent_and_persists_valid_intent() {
    let schema = TestSchema::new("intent_task_contract_gate");
    let store = schema.store();
    let db_url = schema_url(&schema);
    let env = [("SPAWN_DATABASE_URL", db_url.as_str())];
    let mission = store
        .mission_add("Contract intent gate", &json!([]), "human")
        .expect("mission");
    let t_open = store
        .task_assign_as(&Assignment::new(
            mission,
            "ephemeral",
            "w",
            "contracted",
            "default",
        ))
        .expect("assign");
    let tid = t_open.to_string();

    let sc = ScratchDir::new("contract-pg");
    let cas_dir = sc.0.join("cas");
    spawn_cas::Store::open(&cas_dir).expect("init d6 cas");
    let cas_s = cas_dir.to_str().unwrap();

    for (name, intent, expected_err) in [
        (
            "bad-no-ce.json",
            json!({"id": "i-bad-ce", "must_hold": ["hold"], "must_not": ["not"], "witnesses": [{"polarity": "positive", "id": "p1", "claim": "ok"}]}),
            "missing_counterexample_witness",
        ),
        (
            "bad-self.json",
            json!({
                "id": "i-bad-self", "must_hold": ["hold"], "must_not": ["not"],
                "witnesses": [{"polarity": "positive", "id": "p1", "claim": "ok"}, {"polarity": "counterexample", "id": "c1", "claim": "bad"}],
                "tightness_checks": [{"kind": {"kind": "adversarial_spec_gaming"}, "author_id": "model-x", "reviewer_id": "model-x"}]
            }),
            "self_reviewed_tightness",
        ),
    ] {
        let p = write_pg_contract(&sc, name, &intent, None);
        let out = run_spawn(
            &[
                "task",
                "contract",
                &tid,
                "--contract-file",
                p.to_str().unwrap(),
                "--cas-dir",
                cas_s,
            ],
            None,
            &env,
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains(expected_err));
        assert!(store.task_contract_held(t_open).unwrap().is_none());
    }

    let valid_intent = json!({
        "id": "i-good", "must_hold": ["hold"], "must_not": ["not"],
        "witnesses": [
            {"polarity": "positive", "id": "p1", "claim": "ok", "oracle": {"kind": "check", "name": "clippy"}},
            {"polarity": "counterexample", "id": "c1", "claim": "bad", "oracle": {"kind": "conservation", "metric": "wall_gap_ms", "max_violation": 0}}
        ],
        "tightness_checks": [{
            "kind": {"kind": "adversarial_spec_gaming"},
            "author_id": "model-family-a",
            "reviewer_id": "model-family-b",
            "surviving_exploits": ["c1"]
        }]
    });
    let good_p = write_pg_contract(
        &sc,
        "good.json",
        &valid_intent,
        Some(json!([{"type": "check", "name": "clippy"}])),
    );
    let ok = run_spawn(
        &[
            "task",
            "contract",
            &tid,
            "--contract-file",
            good_p.to_str().unwrap(),
            "--cas-dir",
            cas_s,
        ],
        None,
        &env,
    );
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let held = store.task_contract_held(t_open).unwrap().expect("held");
    let expected: IntentSpec = serde_json::from_value(valid_intent).unwrap();
    assert_eq!(held.contract.intent, Some(expected));
    assert_adversarial_brief_task(&tid, &env);
}

fn assert_adversarial_brief_task(tid: &str, env: &[(&str, &str)]) {
    let task_brief = run_spawn(
        &["context", "intent", "adversarial-brief", "--task", tid],
        None,
        env,
    );
    assert_eq!(
        task_brief.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&task_brief.stderr)
    );
    let tb = json_out(&task_brief);
    assert_eq!(tb["node"]["id"], json!("i-good"));
    assert!(tb["node"].get("tightness_checks").is_none());
    assert!(
        tb["blind_round_trip_prompt"].is_string()
            && tb["adversarial_spec_gaming_prompt"].is_string()
    );
    let missing_task = run_spawn(
        &["context", "intent", "adversarial-brief", "--task", "999999"],
        None,
        env,
    );
    assert_eq!(missing_task.status.code(), Some(1));
}

#[test]
fn cli_witness_from_delivery_report_and_unknown_task_subcommand_offline() {
    let sc = ScratchDir::new("offline-report-and-task");
    let report = json!({
        "since_ms": 1_700_000_000_000_i64,
        "until_ms": 1_700_086_400_000_i64,
        "mission_id": 42,
        "overall": {
            "wall_gap_ms": 0,
            "events": { "unclassified": { "task.odd": 3 } },
            "actors": { "ambiguous": 0 },
            "failure_reasons": { "infra_friction": 2 }
        },
        "activity_window": { "events": { "unclassified": { "task.odd": 3 } } }
    });
    let report_bytes = serde_json::to_vec(&report).unwrap();
    let report_path = sc.write("delivery.json", &report_bytes);
    let report_s = report_path.to_str().unwrap();

    // File input without SPAWN_DATABASE_URL.
    let dsl_out = run_spawn(
        &[
            "context",
            "intent",
            "witness-from-delivery",
            "--report",
            report_s,
            "--format",
            "dsl",
        ],
        None,
        &[],
    );
    assert_eq!(
        dsl_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&dsl_out.stderr)
    );
    let dsl = String::from_utf8_lossy(&dsl_out.stdout);
    assert!(
        dsl.contains("zero_unclassified_events oracle=conservation:unclassified_events:0: 3 unclassified event(s)")
            && !dsl.contains("6 unclassified")
            && dsl.contains("fail_infra_friction oracle=conservation:failure_infra_friction:0"),
        "{dsl}"
    );

    // Stdin (`-`) input + `--json` without SPAWN_DATABASE_URL.
    let stdin_out = run_spawn(
        &[
            "context",
            "intent",
            "witness-from-delivery",
            "--report",
            "-",
            "--json",
        ],
        Some(&report_bytes),
        &[],
    );
    assert_eq!(
        stdin_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    let body = json_out(&stdin_out);
    assert_eq!(body["mission_id"], json!(42));
    assert_eq!(body["since_ms"], json!(1_700_000_000_000_i64));
    assert_eq!(body["witnesses"].as_array().unwrap().len(), 2);

    // Combining --report with PG window flags is rejected.
    let bad_combo = run_spawn(
        &[
            "context",
            "intent",
            "witness-from-delivery",
            "--report",
            report_s,
            "--since",
            "1h",
        ],
        None,
        &[],
    );
    assert_eq!(bad_combo.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_combo.stderr).contains("cannot combine --report"));

    // Unknown `spawn task <subcommand>` fails before opening PG.
    for bogus in ["split", "bogus"] {
        let out = run_spawn(&["task", bogus], None, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{bogus}: {stderr}");
        assert!(
            stderr.contains(&format!("unknown task subcommand '{bogus}'"))
                && stderr.contains("usage:")
                && !stderr.contains("SPAWN_DATABASE_URL"),
            "{bogus}: {stderr}"
        );
    }
}
