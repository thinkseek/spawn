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

    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn commit() -> CommitId {
        CommitId::new(BASE).expect("commit")
    }

    fn plan() -> DagPlan {
        DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-1".to_owned(),
            root_base: commit(),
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
                base_commit: commit(),
            }],
        }
    }

    fn envelope(seq: u64, prev: Option<Sha256>, kind: DagEventKind) -> DagEventEnvelope {
        DagEventEnvelope {
            seq,
            prev_digest: prev,
            event_digest: Sha256::of(&[u8::try_from(seq).unwrap_or(u8::MAX)]),
            kind,
        }
    }

    fn request() -> DagVerifyRequest {
        let start = envelope(
            1,
            None,
            DagEventKind::StartNode {
                node_id: "root".to_owned(),
                worker: "worker".to_owned(),
            },
        );
        let record = envelope(
            2,
            Some(start.event_digest),
            DagEventKind::RecordGate {
                node_id: "root".to_owned(),
                worker: "worker".to_owned(),
                head_commit: commit(),
                touched_paths: vec!["crates/root/a.rs".to_owned()],
                gate: GateEvidence::BoundaryGuard {
                    violations: 0,
                    diagnostic_digest: Sha256::of(b"gate"),
                    reason: None,
                },
            },
        );
        let wave = envelope(
            3,
            Some(record.event_digest),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".to_owned()],
            },
        );
        let rollup = envelope(
            4,
            Some(wave.event_digest),
            DagEventKind::FinalizeRollup {
                expected_verified_count: 1,
            },
        );
        DagVerifyRequest {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan: plan(),
            events: vec![start, record, wave, rollup],
        }
    }

    #[test]
    fn plan_waves_bytes_folds_a_one_node_plan() {
        let bytes = serde_json::to_vec(&plan()).expect("plan json");
        let (code, answer) = plan_waves_bytes(&bytes).expect("accepted");
        assert_eq!(code, 0);
        assert_eq!(answer["ok"], true);
        assert_eq!(answer["plan_id"], "plan-1");
        assert_eq!(answer["wave_count"], 1);
        assert_eq!(answer["schema_version"], DAG_SCHEMA_VERSION);
    }

    #[test]
    fn plan_waves_bytes_reports_a_fold_refusal() {
        let mut broken = plan();
        broken.nodes[0].id = " padded ".to_owned();
        let bytes = serde_json::to_vec(&broken).expect("plan json");
        let (code, answer) = plan_waves_bytes(&bytes).expect("answered");
        assert_eq!(code, 1);
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["error_code"], "invalid_input");
        assert!(answer["message"].is_string());
    }

    #[test]
    fn plan_waves_bytes_refuses_an_oversized_input() {
        let bytes = vec![b'{'; MAX_DAG_INPUT_BYTES + 1];
        let error = plan_waves_bytes(&bytes).expect_err("over cap");
        assert!(error.contains("at most"), "{error}");
    }

    #[test]
    fn plan_waves_bytes_refuses_bad_json() {
        let error = plan_waves_bytes(b"not json").expect_err("bad json");
        assert!(error.starts_with("dag plan JSON refused:"), "{error}");
    }

    #[test]
    fn verify_dag_bytes_folds_a_closed_chain() {
        let bytes = serde_json::to_vec(&request()).expect("request json");
        let (code, answer) = verify_dag_bytes(&bytes).expect("accepted");
        assert_eq!(code, 0);
        assert_eq!(answer["ok"], true);
        assert_eq!(answer["plan_id"], "plan-1");
        assert_eq!(answer["processed_events"], 4);
        assert_eq!(answer["verified_nodes"], 1);
        assert_eq!(answer["nodes"]["root"]["status"], "verified");
    }

    #[test]
    fn verify_dag_bytes_reports_a_wrong_schema_version() {
        let mut request = request();
        request.schema_version = "dag-schema-v0".to_owned();
        let bytes = serde_json::to_vec(&request).expect("request json");
        let (code, answer) = verify_dag_bytes(&bytes).expect("answered");
        assert_eq!(code, 1);
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["error_code"], "invalid_input");
        let message = answer["message"].as_str().expect("message");
        assert!(message.contains(DAG_SCHEMA_VERSION), "{message}");
        assert!(message.contains("dag-schema-v0"), "{message}");
    }

    #[test]
    fn verify_dag_bytes_reports_a_fold_refusal() {
        let mut request = request();
        request.events.clear();
        let bytes = serde_json::to_vec(&request).expect("request json");
        let (code, answer) = verify_dag_bytes(&bytes).expect("answered");
        assert_eq!(code, 1);
        assert_eq!(answer["ok"], false);
        assert!(answer["error_code"].is_string());
    }

    #[test]
    fn verify_dag_bytes_refuses_an_oversized_input() {
        let bytes = vec![b'{'; MAX_DAG_INPUT_BYTES + 1];
        let error = verify_dag_bytes(&bytes).expect_err("over cap");
        assert!(error.contains("at most"), "{error}");
    }

    #[test]
    fn verify_dag_bytes_refuses_bad_json() {
        let error = verify_dag_bytes(b"not json").expect_err("bad json");
        assert!(
            error.starts_with("dag verify request JSON refused:"),
            "{error}"
        );
    }

    #[test]
    fn commands_need_exactly_one_source() {
        let plan_error = plan_waves_command(&[]).expect_err("no source");
        assert_eq!(plan_error, PLAN_WAVES_USAGE);
        let verify_error = verify_dag_command(&["a".to_owned(), "b".to_owned()]).expect_err("two");
        assert_eq!(verify_error, VERIFY_DAG_USAGE);
    }

    #[test]
    fn plan_waves_command_reads_a_file() {
        let dir = std::env::temp_dir().join(format!("dag-cmd-plan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("plan.json");
        let mut file = std::fs::File::create(&path).expect("create");
        file.write_all(&serde_json::to_vec(&plan()).expect("json"))
            .expect("write");
        drop(file);
        let shown = path.display().to_string();
        let code = plan_waves_command(&[shown]).expect("command");
        assert_eq!(code, 0);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
