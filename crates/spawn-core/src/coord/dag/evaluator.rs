//! Pure JSON entry points of one coordination DAG.
//!
//! Callers hand in a plan, or a plan with its event log, as one JSON string
//! and take one JSON string back. A plan this module can read but must refuse
//! comes back as `{"ok": false, ...}`; a string that is not the schema at all
//! is an error. Nothing here reads a filesystem, a clock, an environment
//! variable, a network, or another spawn crate.

#![warn(missing_docs)]

use super::ledger_fold::{FoldSummary, fold_dag_events};
use super::types::{DAG_SCHEMA_VERSION, DagError, DagPlan, WaveSchedule};
use super::wave_planner::plan_waves;
use super::wire_schema::{
    DagErrorResponse, DagVerifyOkResponse, DagVerifyRequest, WavePlanOkResponse,
};

/// Fold `input` into waves, or say why the plan was refused.
///
/// `input` is one [`DagPlan`]. A plan that parses but fails its own checks
/// comes back as `Ok` carrying a [`DagErrorResponse`]. A string that is not a
/// [`DagPlan`] at all, including one with a field this schema does not name,
/// is `Err`.
///
/// # Errors
///
/// [`Err`] when `input` is not a [`DagPlan`], or when the response cannot be
/// written as JSON.
pub fn plan_waves_json(input: &str) -> Result<String, String> {
    let plan = serde_json::from_str::<DagPlan>(input)
        .map_err(|err| format!("invalid DagPlan JSON: {err}"))?;
    match plan_waves(&plan) {
        Ok(schedule) => wave_ok(schedule),
        Err(err) => error_json(&err),
    }
}

/// Fold `input`'s event log onto its plan, or say why the fold was refused.
///
/// `input` is one [`DagVerifyRequest`]. A request whose schema version is not
/// [`DAG_SCHEMA_VERSION`], and a fold the ledger refuses, come back as `Ok`
/// carrying a [`DagErrorResponse`]. A string that is not a
/// [`DagVerifyRequest`] at all is `Err`.
///
/// # Errors
///
/// [`Err`] when `input` is not a [`DagVerifyRequest`], or when the response
/// cannot be written as JSON.
pub fn evaluate_dag_json(input: &str) -> Result<String, String> {
    let request = serde_json::from_str::<DagVerifyRequest>(input)
        .map_err(|err| format!("invalid DagVerifyRequest JSON: {err}"))?;
    if request.schema_version != DAG_SCHEMA_VERSION {
        return schema_mismatch(&request.schema_version);
    }
    match fold_dag_events(request.plan, &request.events) {
        Ok(summary) => verify_ok(&summary),
        Err(err) => error_json(&err),
    }
}

/// A [`DagErrorResponse`] for a request whose schema version is `got`.
fn schema_mismatch(got: &str) -> Result<String, String> {
    let error = DagError::InvalidInput {
        what: "schema_version",
        reason: format!("expected {DAG_SCHEMA_VERSION}, got {got}"),
    };
    error_json(&error)
}

/// A passing wave-plan response for `schedule`.
fn wave_ok(schedule: WaveSchedule) -> Result<String, String> {
    json_string(&WavePlanOkResponse::from_schedule(schedule))
}

/// A passing verify response for one folded `summary`.
fn verify_ok(summary: &FoldSummary) -> Result<String, String> {
    let response = DagVerifyOkResponse::from_outcomes(
        &summary.ledger.plan().plan_id,
        summary.processed_events,
        summary.rollup_digest,
        summary.ledger.outcomes(),
    );
    json_string(&response)
}

/// A [`DagErrorResponse`] for `err`.
fn error_json(err: &DagError) -> Result<String, String> {
    json_string(&DagErrorResponse::from_error(err))
}

/// `value` as JSON, or the serializer's own text when it cannot be written.
fn json_string(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::super::super::digest::Sha256;
    use super::super::super::lease::LeaseMode;
    use super::super::types::{
        DAG_SCHEMA_VERSION, DagBudget, DagEventEnvelope, DagEventKind, DagLeaseKind, DagLeaseSpec,
        DagPlan, GateEvidence, NodeKind, NodeSpec,
    };
    use super::super::wire_schema::DagVerifyRequest;
    use super::{evaluate_dag_json, plan_waves_json};
    use crate::id::CommitId;

    const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn commit(raw: &str) -> CommitId {
        CommitId::new(raw).expect("commit")
    }

    fn digest(bytes: &[u8]) -> Sha256 {
        Sha256::of(bytes)
    }

    fn budget() -> DagBudget {
        DagBudget {
            max_depth: 7,
            max_fanout: 64,
            max_nodes: 256,
            max_rework: 8,
        }
    }

    fn lease(path: &str) -> DagLeaseSpec {
        DagLeaseSpec {
            path: path.to_owned(),
            kind: DagLeaseKind::Dir,
            mode: LeaseMode::Exclusive,
        }
    }

    fn node(id: &str, parent: Option<&str>, layer: u32, path: &str) -> NodeSpec {
        let kind = if parent.is_none() {
            NodeKind::ContractRoot
        } else {
            NodeKind::LeafUnit
        };
        NodeSpec {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            layer,
            kind,
            depends_on: Vec::new(),
            leases: vec![lease(path)],
            base_commit: commit(BASE),
        }
    }

    fn plan(nodes: Vec<NodeSpec>) -> DagPlan {
        DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-1".to_owned(),
            root_base: commit(BASE),
            budget: budget(),
            nodes,
        }
    }

    fn two_node_plan() -> DagPlan {
        plan(vec![
            node("root", None, 0, "root"),
            node("leaf", Some("root"), 1, "leaf"),
        ])
    }

    fn passed() -> GateEvidence {
        GateEvidence::BoundaryGuard {
            violations: 0,
            diagnostic_digest: digest(b"gate"),
            reason: None,
        }
    }

    fn envelope(seq: u64, prev: Option<Sha256>, kind: DagEventKind) -> DagEventEnvelope {
        DagEventEnvelope {
            seq,
            prev_digest: prev,
            event_digest: digest(&[u8::try_from(seq).unwrap_or(u8::MAX)]),
            kind,
        }
    }

    fn chain(kinds: Vec<DagEventKind>) -> Vec<DagEventEnvelope> {
        let mut events = Vec::new();
        for (index, kind) in kinds.into_iter().enumerate() {
            let seq = u64::try_from(index).unwrap_or(u64::MAX) + 1;
            let prev = events
                .last()
                .map(|event: &DagEventEnvelope| event.event_digest);
            events.push(envelope(seq, prev, kind));
        }
        events
    }

    fn start(node_id: &str) -> DagEventKind {
        DagEventKind::StartNode {
            node_id: node_id.to_owned(),
            worker: "worker".to_owned(),
        }
    }

    fn record(node_id: &str, head: &str, path: &str) -> DagEventKind {
        DagEventKind::RecordGate {
            node_id: node_id.to_owned(),
            worker: "worker".to_owned(),
            head_commit: commit(head),
            touched_paths: vec![format!("{path}/a.rs")],
            gate: passed(),
        }
    }

    fn happy_chain() -> Vec<DagEventEnvelope> {
        chain(vec![
            start("root"),
            record("root", "root-head", "root"),
            start("leaf"),
            record("leaf", "leaf-head", "leaf"),
            DagEventKind::VerifyWave {
                wave: 1,
                node_ids: vec!["root".to_owned(), "leaf".to_owned()],
            },
            DagEventKind::FinalizeRollup {
                expected_verified_count: 2,
            },
        ])
    }

    fn request(schema_version: &str) -> DagVerifyRequest {
        DagVerifyRequest {
            schema_version: schema_version.to_owned(),
            plan: two_node_plan(),
            events: happy_chain(),
        }
    }

    fn json_of(value: &impl serde::Serialize) -> String {
        serde_json::to_string(value).expect("encode")
    }

    #[test]
    fn plan_waves_json_folds_a_valid_plan() {
        let body = plan_waves_json(&json_of(&two_node_plan())).expect("plan");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("response");
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["schema_version"], DAG_SCHEMA_VERSION);
        assert_eq!(parsed["plan_id"], "plan-1");
        assert_eq!(parsed["node_count"], 2);
        assert_eq!(parsed["wave_count"], 2);
        assert_eq!(parsed["waves"][0]["nodes"][0], "root");
        assert_eq!(parsed["waves"][1]["nodes"][0], "leaf");
    }

    #[test]
    fn plan_waves_json_reports_a_domain_refusal() {
        let refused = plan(vec![
            node("root", None, 0, "root"),
            node("root", None, 0, "other"),
        ]);
        let body = plan_waves_json(&json_of(&refused)).expect("refusal is Ok");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("response");
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error_code"], "duplicate_node");
    }

    #[test]
    fn plan_waves_json_rejects_an_unknown_field() {
        let mut extra = serde_json::to_value(two_node_plan()).expect("encode");
        extra
            .as_object_mut()
            .expect("object")
            .insert("smuggled".to_owned(), serde_json::json!(true));
        let error = plan_waves_json(&extra.to_string()).expect_err("unknown field");
        assert!(error.starts_with("invalid DagPlan JSON:"), "{error}");
    }

    #[test]
    fn evaluate_dag_json_folds_a_valid_chain() {
        let body = evaluate_dag_json(&json_of(&request(DAG_SCHEMA_VERSION))).expect("verify");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("response");
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["schema_version"], DAG_SCHEMA_VERSION);
        assert_eq!(parsed["plan_id"], "plan-1");
        assert_eq!(parsed["processed_events"], 6);
        assert_eq!(parsed["verified_nodes"], 2);
        assert_eq!(parsed["nodes"]["leaf"]["status"], "verified");
        assert_eq!(parsed["nodes"]["root"]["status"], "verified");
    }

    #[test]
    fn evaluate_dag_json_reports_a_domain_refusal() {
        let mut broken = request(DAG_SCHEMA_VERSION);
        broken.events[1].prev_digest = Some(digest(b"tampered"));
        let body = evaluate_dag_json(&json_of(&broken)).expect("refusal is Ok");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("response");
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error_code"], "broken_chain");
    }

    #[test]
    fn evaluate_dag_json_reports_a_schema_mismatch() {
        let body = evaluate_dag_json(&json_of(&request("spawn-dag-v0"))).expect("mismatch is Ok");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("response");
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error_code"], "invalid_input");
        let message = parsed["message"].as_str().expect("message");
        assert!(message.contains("spawn-dag-v0"), "{message}");
    }

    #[test]
    fn evaluate_dag_json_rejects_an_unknown_field() {
        let mut extra = serde_json::to_value(request(DAG_SCHEMA_VERSION)).expect("encode");
        extra
            .as_object_mut()
            .expect("object")
            .insert("smuggled".to_owned(), serde_json::json!(true));
        let error = evaluate_dag_json(&extra.to_string()).expect_err("unknown field");
        assert!(
            error.starts_with("invalid DagVerifyRequest JSON:"),
            "{error}"
        );
    }
}
