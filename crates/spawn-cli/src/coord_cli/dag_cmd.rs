//! `spawn context plan-waves <file|->` and `spawn context verify-dag <file|->`.

use serde::Serialize;
use serde_json::Value;
use spawn_core::coord::dag::{
    DAG_SCHEMA_VERSION, DagError, DagErrorResponse, DagPlan, DagVerifyOkResponse, DagVerifyRequest,
    WavePlanOkResponse, fold_dag_events, plan_waves,
};

use super::{print_json, read_source_capped};

const MAX_DAG_INPUT_BYTES: usize = 16 * 1024 * 1024;

pub(crate) const PLAN_WAVES_USAGE: &str = "usage: spawn context plan-waves <file|->
      (folds a dag plan JSON into waves; prints {ok, schema_version, plan_id,
       node_count, wave_count, max_wave_width, critical_path_len, waves} and exits 0
       when the plan folds, or {ok:false, error_code, message} and exits 1 when refused)";

pub(crate) const VERIFY_DAG_USAGE: &str = "usage: spawn context verify-dag <file|->
      (folds a dag verify request JSON — schema_version, plan, events — against its
       event log; prints {ok, schema_version, plan_id, processed_events, verified_nodes,
       rollup_digest, nodes} and exits 0 when the log folds, or {ok:false, error_code,
       message} and exits 1 when refused)";

fn dag_response<T: Serialize>(code: i32, resp: &T) -> Result<(i32, Value), String> {
    Ok((code, serde_json::to_value(resp).map_err(|e| e.to_string())?))
}

fn parse_dag_json<T: serde::de::DeserializeOwned>(bytes: &[u8], what: &str) -> Result<T, String> {
    if bytes.len() > MAX_DAG_INPUT_BYTES {
        return Err(format!(
            "a {what} is at most {MAX_DAG_INPUT_BYTES} bytes, not {}",
            bytes.len()
        ));
    }
    serde_json::from_slice(bytes).map_err(|error| format!("{what} JSON refused: {error}"))
}

pub(crate) fn plan_waves_bytes(bytes: &[u8]) -> Result<(i32, Value), String> {
    let plan: DagPlan = parse_dag_json(bytes, "dag plan")?;
    match plan_waves(&plan) {
        Ok(schedule) => dag_response(0, &WavePlanOkResponse::from_schedule(schedule)),
        Err(err) => dag_response(1, &DagErrorResponse::from_error(&err)),
    }
}

pub(crate) fn verify_dag_bytes(bytes: &[u8]) -> Result<(i32, Value), String> {
    let request: DagVerifyRequest = parse_dag_json(bytes, "dag verify request")?;
    if request.schema_version != DAG_SCHEMA_VERSION {
        let err = DagError::InvalidInput {
            what: "schema_version",
            reason: format!(
                "expected {DAG_SCHEMA_VERSION}, got {}",
                request.schema_version
            ),
        };
        return dag_response(1, &DagErrorResponse::from_error(&err));
    }
    match fold_dag_events(request.plan, &request.events) {
        Ok(summary) => dag_response(
            0,
            &DagVerifyOkResponse::from_outcomes(
                &summary.ledger.plan().plan_id,
                summary.processed_events,
                summary.rollup_digest,
                summary.ledger.outcomes(),
            ),
        ),
        Err(err) => dag_response(1, &DagErrorResponse::from_error(&err)),
    }
}

type DagEval = fn(&[u8]) -> Result<(i32, Value), String>;

fn run_dag_cmd(rest: &[String], usage: &str, what: &str, eval: DagEval) -> Result<i32, String> {
    let [source] = rest else {
        return Err(usage.to_string());
    };
    let bytes = read_source_capped(source, MAX_DAG_INPUT_BYTES, what)?;
    let (code, answer) = eval(&bytes)?;
    print_json(&answer);
    Ok(code)
}

pub(crate) fn plan_waves_command(rest: &[String]) -> Result<i32, String> {
    run_dag_cmd(rest, PLAN_WAVES_USAGE, "a dag plan", plan_waves_bytes)
}

pub(crate) fn verify_dag_command(rest: &[String]) -> Result<i32, String> {
    run_dag_cmd(
        rest,
        VERIFY_DAG_USAGE,
        "a dag verify request",
        verify_dag_bytes,
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use spawn_core::coord::dag::{
        DAG_SCHEMA_VERSION, DagBudget, DagEventEnvelope, DagEventKind, DagLeaseKind, DagLeaseSpec,
        DagPlan, DagVerifyRequest, GateEvidence, NodeKind, NodeSpec,
    };
    use spawn_core::coord::{LeaseMode, Sha256};
    use spawn_core::id::CommitId;

    use super::{
        MAX_DAG_INPUT_BYTES, PLAN_WAVES_USAGE, VERIFY_DAG_USAGE, plan_waves_bytes,
        plan_waves_command, verify_dag_bytes, verify_dag_command,
    };

    fn plan() -> DagPlan {
        let base = CommitId::new("a".repeat(40)).expect("commit");
        DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-1".to_owned(),
            root_base: base.clone(),
            budget: DagBudget {
                max_depth: 7,
                max_fanout: 64,
                max_nodes: 256,
                max_rework: 8,
            },
            nodes: vec![NodeSpec {
                id: "root".to_owned(),
                parent: None,
                layer: 0,
                kind: NodeKind::ContractRoot,
                depends_on: Vec::new(),
                leases: vec![DagLeaseSpec {
                    path: "crates/root".to_owned(),
                    kind: DagLeaseKind::Dir,
                    mode: LeaseMode::Exclusive,
                }],
                base_commit: base,
            }],
        }
    }

    fn request() -> DagVerifyRequest {
        let c = CommitId::new("a".repeat(40)).expect("commit");
        let e1 = DagEventEnvelope::sealed(
            1,
            None,
            DagEventKind::StartNode {
                node_id: "root".into(),
                worker: "worker".into(),
            },
        );
        let e2 = DagEventEnvelope::sealed(
            2,
            Some(e1.event_digest),
            DagEventKind::RecordGate {
                node_id: "root".into(),
                worker: "worker".into(),
                head_commit: c,
                touched_paths: vec!["crates/root/a.rs".into()],
                gate: GateEvidence::BoundaryGuard {
                    violations: 0,
                    diagnostic_digest: Sha256::of(b"gate"),
                    reason: None,
                },
            },
        );
        let e3 = DagEventEnvelope::sealed(
            3,
            Some(e2.event_digest),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".into()],
            },
        );
        let e4 = DagEventEnvelope::sealed(
            4,
            Some(e3.event_digest),
            DagEventKind::FinalizeRollup {
                expected_verified_count: 1,
            },
        );
        DagVerifyRequest {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan: plan(),
            events: vec![e1, e2, e3, e4],
        }
    }

    #[test]
    fn dag_plan_and_verify_commands_contract_matrix() {
        let ok_plan = serde_json::to_vec(&plan()).expect("json");
        let (code, ans) = plan_waves_bytes(&ok_plan).expect("ok");
        assert_eq!(
            (
                code,
                &ans["ok"],
                &ans["plan_id"],
                &ans["wave_count"],
                &ans["schema_version"]
            ),
            (
                0,
                &serde_json::json!(true),
                &serde_json::json!("plan-1"),
                &serde_json::json!(1),
                &serde_json::json!(DAG_SCHEMA_VERSION)
            )
        );

        let mut bad_plan = plan();
        bad_plan.nodes[0].id = " padded ".into();
        let (code, ans) =
            plan_waves_bytes(&serde_json::to_vec(&bad_plan).expect("j")).expect("ans");
        assert_eq!(
            (code, &ans["ok"], &ans["error_code"]),
            (
                1,
                &serde_json::json!(false),
                &serde_json::json!("invalid_input")
            )
        );
        let over = vec![b'{'; MAX_DAG_INPUT_BYTES + 1];
        assert!(
            plan_waves_bytes(&over)
                .expect_err("cap")
                .contains("at most")
        );
        assert!(
            plan_waves_bytes(b"not json")
                .expect_err("json")
                .starts_with("dag plan JSON refused:")
        );
        assert_eq!(plan_waves_command(&[]).expect_err("0"), PLAN_WAVES_USAGE);
        let dir = std::env::temp_dir().join(format!("dag-cmd-plan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("plan.json");
        std::fs::File::create(&path)
            .expect("c")
            .write_all(&ok_plan)
            .expect("w");
        assert_eq!(
            plan_waves_command(&[path.display().to_string()]).expect("cmd"),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dag_verify_command_contract() {
        let over = vec![b'{'; MAX_DAG_INPUT_BYTES + 1];
        let (code, ans) =
            verify_dag_bytes(&serde_json::to_vec(&request()).expect("j")).expect("ok");
        assert_eq!(
            (
                code,
                &ans["ok"],
                &ans["processed_events"],
                &ans["verified_nodes"],
                &ans["nodes"]["root"]["status"]
            ),
            (
                0,
                &serde_json::json!(true),
                &serde_json::json!(4),
                &serde_json::json!(1),
                &serde_json::json!("verified")
            )
        );

        let mut wrong_ver = request();
        wrong_ver.schema_version = "dag-schema-v0".into();
        let (code, ans) =
            verify_dag_bytes(&serde_json::to_vec(&wrong_ver).expect("j")).expect("ans");
        assert_eq!(
            (code, &ans["ok"], &ans["error_code"]),
            (
                1,
                &serde_json::json!(false),
                &serde_json::json!("invalid_input")
            )
        );
        assert!(
            ans["message"]
                .as_str()
                .expect("m")
                .contains(DAG_SCHEMA_VERSION)
        );

        let mut empty_ev = request();
        empty_ev.events.clear();
        let (code, ans) =
            verify_dag_bytes(&serde_json::to_vec(&empty_ev).expect("j")).expect("ans");
        assert_eq!((code, &ans["ok"]), (1, &serde_json::json!(false)));
        assert!(
            verify_dag_bytes(&over)
                .expect_err("cap")
                .contains("at most")
        );
        assert!(
            verify_dag_bytes(b"not json")
                .expect_err("json")
                .starts_with("dag verify request JSON refused:")
        );
        assert_eq!(
            verify_dag_command(&["a".into(), "b".into()]).expect_err("2"),
            VERIFY_DAG_USAGE
        );
    }
}
