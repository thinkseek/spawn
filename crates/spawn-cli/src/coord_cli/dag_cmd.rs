//! `spawn context plan-waves <file|->` and `spawn context verify-dag <file|->`:
//! stateless folds of a serialized [`DagPlan`] and its event log.
//!
//! Both read at most [`MAX_DAG_INPUT_BYTES`], call the frozen Layer 2 fold
//! (`plan_waves`, `fold_dag_events`), and print a JSON response. A plan the
//! fold accepts exits 0; a plan the fold refuses exits 1 with its
//! [`DagErrorResponse`]. A byte cap or unreadable JSON is an error string,
//! not a response.

use serde_json::Value;
use spawn_core::coord::dag::{
    DAG_SCHEMA_VERSION, DagError, DagErrorResponse, DagPlan, DagVerifyOkResponse, DagVerifyRequest,
    WavePlanOkResponse, fold_dag_events, plan_waves,
};

use super::input::read_capped;

/// Maximum serialized plan or verify request accepted on the CLI (16 MiB).
const MAX_DAG_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// Usage text for `spawn context plan-waves`.
pub(crate) const PLAN_WAVES_USAGE: &str = "usage: spawn context plan-waves <file|->
      (folds a dag plan JSON into waves; prints {ok, schema_version, plan_id,
       node_count, wave_count, max_wave_width, critical_path_len, waves} and exits 0
       when the plan folds, or {ok:false, error_code, message} and exits 1 when refused)";

/// Usage text for `spawn context verify-dag`.
pub(crate) const VERIFY_DAG_USAGE: &str = "usage: spawn context verify-dag <file|->
      (folds a dag verify request JSON — schema_version, plan, events — against its
       event log; prints {ok, schema_version, plan_id, processed_events, verified_nodes,
       rollup_digest, nodes} and exits 0 when the log folds, or {ok:false, error_code,
       message} and exits 1 when refused)";

/// Parse a JSON [`DagPlan`] and fold it into waves without touching disk, DB, or env.
pub(crate) fn plan_waves_bytes(bytes: &[u8]) -> Result<(i32, Value), String> {
    if bytes.len() > MAX_DAG_INPUT_BYTES {
        return Err(format!(
            "a dag plan is at most {MAX_DAG_INPUT_BYTES} bytes, not {}",
            bytes.len()
        ));
    }
    let plan: DagPlan =
        serde_json::from_slice(bytes).map_err(|error| format!("dag plan JSON refused: {error}"))?;
    match plan_waves(&plan) {
        Ok(schedule) => {
            let response = WavePlanOkResponse::from_schedule(schedule);
            let value = serde_json::to_value(response).map_err(|error| error.to_string())?;
            Ok((0, value))
        }
        Err(err) => {
            let response = DagErrorResponse::from_error(&err);
            let value = serde_json::to_value(response).map_err(|error| error.to_string())?;
            Ok((1, value))
        }
    }
}

/// Parse a JSON [`DagVerifyRequest`] and fold its event log.
pub(crate) fn verify_dag_bytes(bytes: &[u8]) -> Result<(i32, Value), String> {
    if bytes.len() > MAX_DAG_INPUT_BYTES {
        return Err(format!(
            "a dag verify request is at most {MAX_DAG_INPUT_BYTES} bytes, not {}",
            bytes.len()
        ));
    }
    let request: DagVerifyRequest = serde_json::from_slice(bytes)
        .map_err(|error| format!("dag verify request JSON refused: {error}"))?;
    if request.schema_version != DAG_SCHEMA_VERSION {
        let err = DagError::InvalidInput {
            what: "schema_version",
            reason: format!(
                "expected {DAG_SCHEMA_VERSION}, got {}",
                request.schema_version
            ),
        };
        let response = DagErrorResponse::from_error(&err);
        let value = serde_json::to_value(response).map_err(|error| error.to_string())?;
        return Ok((1, value));
    }
    match fold_dag_events(request.plan, &request.events) {
        Ok(summary) => {
            let response = DagVerifyOkResponse::from_outcomes(
                &summary.ledger.plan().plan_id,
                summary.processed_events,
                summary.rollup_digest,
                summary.ledger.outcomes(),
            );
            let value = serde_json::to_value(response).map_err(|error| error.to_string())?;
            Ok((0, value))
        }
        Err(err) => {
            let response = DagErrorResponse::from_error(&err);
            let value = serde_json::to_value(response).map_err(|error| error.to_string())?;
            Ok((1, value))
        }
    }
}

/// Execute `spawn context plan-waves <file|->`.
pub(crate) fn plan_waves_command(rest: &[String]) -> Result<i32, String> {
    let [source] = rest else {
        return Err(PLAN_WAVES_USAGE.to_string());
    };
    let bytes = read_source(source, "a dag plan")?;
    let (code, answer) = plan_waves_bytes(&bytes)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).unwrap_or_default()
    );
    Ok(code)
}

/// Execute `spawn context verify-dag <file|->`.
pub(crate) fn verify_dag_command(rest: &[String]) -> Result<i32, String> {
    let [source] = rest else {
        return Err(VERIFY_DAG_USAGE.to_string());
    };
    let bytes = read_source(source, "a dag verify request")?;
    let (code, answer) = verify_dag_bytes(&bytes)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).unwrap_or_default()
    );
    Ok(code)
}

/// The bytes of `source`: stdin when it is `-`, else the file it names.
fn read_source(source: &str, what: &str) -> Result<Vec<u8>, String> {
    if source == "-" {
        read_capped(std::io::stdin().lock(), MAX_DAG_INPUT_BYTES, what)
    } else {
        let file =
            std::fs::File::open(source).map_err(|error| format!("read {source}: {error}"))?;
        read_capped(file, MAX_DAG_INPUT_BYTES, what)
    }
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
