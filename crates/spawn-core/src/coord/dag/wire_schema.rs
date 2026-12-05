//! Strict JSON shapes of one coordination DAG's verify and wave-plan wires.
//!
//! Every input struct refuses unknown fields, so a later schema cannot smuggle
//! state into a record this version already accepted. Nothing here reads a
//! filesystem, a clock, an environment or another crate: callers hand in the
//! plan, the event log and the folded outcomes, and take a response back.

#![warn(missing_docs)]

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::super::digest::Sha256;
use super::types::{
    DAG_SCHEMA_VERSION, DagError, DagEventEnvelope, DagPlan, NodeOutcome, PlannedWave, WaveSchedule,
};

/// A request to fold one plan's event log and check the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DagVerifyRequest {
    /// [`DAG_SCHEMA_VERSION`] for a request this module accepts.
    pub schema_version: String,
    /// The plan the events belong to.
    pub plan: DagPlan,
    /// The event log, in chain order.
    pub events: Vec<DagEventEnvelope>,
}

/// One node's phase as a verify response reports it: a status name and the
/// attempts recorded against it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeStatusView {
    /// [`NodeOutcome::status_name`] of the outcome this view was folded from.
    pub status: String,
    /// [`NodeOutcome::attempts`] of that outcome.
    pub attempts: u32,
}

/// A plan whose event log folded without refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagVerifyOkResponse {
    /// Always `true`: a refusal is a [`DagErrorResponse`], never this struct.
    pub ok: bool,
    /// [`DAG_SCHEMA_VERSION`] of the schema that produced this response.
    pub schema_version: String,
    /// Plan the events were folded against.
    pub plan_id: String,
    /// How many events the fold consumed.
    pub processed_events: usize,
    /// How many nodes stand at [`NodeOutcome::Verified`].
    pub verified_nodes: usize,
    /// Digest of the folded rollup.
    pub rollup_digest: Sha256,
    /// Every node's status, keyed by node id, in identifier order.
    pub nodes: BTreeMap<String, NodeStatusView>,
}

impl DagVerifyOkResponse {
    /// A passing verify response for `plan_id`.
    ///
    /// `verified_nodes` counts outcomes whose status name is `verified`. Each
    /// outcome becomes a [`NodeStatusView`] under its node id.
    pub fn from_outcomes(
        plan_id: &str,
        processed_events: usize,
        rollup_digest: Sha256,
        outcomes: &BTreeMap<String, NodeOutcome>,
    ) -> Self {
        let verified_nodes = outcomes
            .values()
            .filter(|outcome| outcome.status_name() == "verified")
            .count();
        let nodes = outcomes
            .iter()
            .map(|(id, outcome)| {
                (
                    id.clone(),
                    NodeStatusView {
                        status: outcome.status_name().to_string(),
                        attempts: outcome.attempts(),
                    },
                )
            })
            .collect();
        Self {
            ok: true,
            schema_version: DAG_SCHEMA_VERSION.to_string(),
            plan_id: plan_id.to_string(),
            processed_events,
            verified_nodes,
            rollup_digest,
            nodes,
        }
    }
}

/// A plan folded into waves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WavePlanOkResponse {
    /// Always `true`: a refusal is a [`DagErrorResponse`], never this struct.
    pub ok: bool,
    /// [`DAG_SCHEMA_VERSION`] of the schema that produced this response.
    pub schema_version: String,
    /// Plan this schedule was folded from.
    pub plan_id: String,
    /// How many nodes the plan holds.
    pub node_count: usize,
    /// How many waves the fold produced.
    pub wave_count: usize,
    /// Most nodes any one wave holds.
    pub max_wave_width: usize,
    /// Nodes on the longest dependency chain.
    pub critical_path_len: usize,
    /// The waves, in order.
    pub waves: Vec<PlannedWave>,
}

impl WavePlanOkResponse {
    /// A passing wave-plan response. `ok` is set and the schema version is
    /// [`DAG_SCHEMA_VERSION`]; every other field moves out of `schedule`.
    pub fn from_schedule(schedule: WaveSchedule) -> Self {
        Self {
            ok: true,
            schema_version: DAG_SCHEMA_VERSION.to_string(),
            plan_id: schedule.plan_id,
            node_count: schedule.node_count,
            wave_count: schedule.wave_count,
            max_wave_width: schedule.max_wave_width,
            critical_path_len: schedule.critical_path_len,
            waves: schedule.waves,
        }
    }
}

/// A refusal of a verify or wave-plan request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagErrorResponse {
    /// Always `false`: a pass is a [`DagVerifyOkResponse`] or a
    /// [`WavePlanOkResponse`], never this struct.
    pub ok: bool,
    /// [`DagError::wire_code`] of the refusal.
    pub error_code: String,
    /// The refusal's display text.
    pub message: String,
}

impl DagErrorResponse {
    /// A failing response. `ok` is `false`, `error_code` is `err`'s wire code
    /// and `message` is its display text.
    pub fn from_error(err: &DagError) -> Self {
        Self {
            ok: false,
            error_code: err.wire_code().to_string(),
            message: err.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::str::FromStr;

    use super::super::super::digest::Sha256;
    use super::super::types::{
        DAG_SCHEMA_VERSION, DagBudget, DagError, DagEventEnvelope, DagEventKind, DagPlan, NodeKind,
        NodeOutcome, NodeSpec, PlannedWave, WaveSchedule,
    };
    use super::{DagErrorResponse, DagVerifyOkResponse, DagVerifyRequest, WavePlanOkResponse};
    use crate::id::CommitId;

    fn digest(byte: u8) -> Sha256 {
        Sha256::from_str(&format!("sha256:{}", hex(byte))).expect("digest")
    }

    fn hex(byte: u8) -> String {
        format!("{byte:02x}").repeat(32)
    }

    fn commit() -> CommitId {
        CommitId::new("a".repeat(40)).expect("commit")
    }

    fn budget() -> DagBudget {
        DagBudget {
            max_depth: 3,
            max_fanout: 8,
            max_nodes: 32,
            max_rework: 4,
        }
    }

    fn node(id: &str) -> NodeSpec {
        NodeSpec {
            id: id.to_owned(),
            parent: None,
            layer: 1,
            kind: NodeKind::ContractRoot,
            depends_on: Vec::new(),
            leases: Vec::new(),
            base_commit: commit(),
        }
    }

    fn plan() -> DagPlan {
        DagPlan {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-1".to_owned(),
            root_base: commit(),
            budget: budget(),
            nodes: vec![node("root")],
        }
    }

    fn envelope() -> DagEventEnvelope {
        DagEventEnvelope {
            seq: 0,
            prev_digest: None,
            event_digest: digest(1),
            kind: DagEventKind::FinalizeRollup {
                expected_verified_count: 1,
            },
        }
    }

    fn request() -> DagVerifyRequest {
        DagVerifyRequest {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan: plan(),
            events: vec![envelope()],
        }
    }

    #[test]
    fn verify_request_round_trips_and_refuses_an_unknown_field() {
        let encoded = serde_json::to_value(&request()).expect("encode");
        assert_eq!(encoded["schema_version"], DAG_SCHEMA_VERSION);
        assert_eq!(encoded["plan"]["plan_id"], "plan-1");
        assert_eq!(encoded["events"][0]["seq"], 0);
        assert!(encoded.get("extra").is_none());
        let decoded: DagVerifyRequest = serde_json::from_value(encoded).expect("decode");
        assert_eq!(decoded, request());

        let mut extra = serde_json::to_value(&request()).expect("encode");
        extra
            .as_object_mut()
            .expect("object")
            .insert("smuggled".to_owned(), serde_json::json!(true));
        let refused = serde_json::from_value::<DagVerifyRequest>(extra);
        assert!(refused.is_err(), "deny_unknown_fields must refuse smuggled");
    }

    #[test]
    fn verify_ok_response_counts_verified_nodes_and_names_each_status() {
        let mut outcomes = BTreeMap::new();
        outcomes.insert("a".to_owned(), NodeOutcome::Pending {});
        outcomes.insert(
            "b".to_owned(),
            NodeOutcome::Verified {
                attempts: 2,
                head_commit: commit(),
                gate_digest: digest(2),
            },
        );
        outcomes.insert(
            "c".to_owned(),
            NodeOutcome::Running {
                attempt: 1,
                worker: "w".to_owned(),
            },
        );
        let response = DagVerifyOkResponse::from_outcomes("plan-1", 4, digest(9), &outcomes);
        assert!(response.ok);
        assert_eq!(response.schema_version, DAG_SCHEMA_VERSION);
        assert_eq!(response.plan_id, "plan-1");
        assert_eq!(response.processed_events, 4);
        assert_eq!(response.verified_nodes, 1);
        assert_eq!(response.rollup_digest, digest(9));
        assert_eq!(response.nodes["a"].status, "pending");
        assert_eq!(response.nodes["a"].attempts, 0);
        assert_eq!(response.nodes["b"].status, "verified");
        assert_eq!(response.nodes["b"].attempts, 2);
        assert_eq!(response.nodes["c"].status, "running");
        assert_eq!(response.nodes["c"].attempts, 1);

        let encoded = serde_json::to_value(&response).expect("encode");
        assert_eq!(encoded["ok"], true);
        assert_eq!(encoded["nodes"]["b"]["status"], "verified");
        assert_eq!(
            encoded["rollup_digest"],
            serde_json::to_value(digest(9)).expect("digest")
        );
    }

    #[test]
    fn wave_plan_response_moves_the_schedule() {
        let schedule = WaveSchedule {
            schema_version: DAG_SCHEMA_VERSION.to_owned(),
            plan_id: "plan-1".to_owned(),
            node_count: 2,
            wave_count: 1,
            max_wave_width: 2,
            critical_path_len: 1,
            waves: vec![PlannedWave {
                wave: 0,
                nodes: vec!["root".to_owned(), "leaf".to_owned()],
            }],
        };
        let response = WavePlanOkResponse::from_schedule(schedule);
        assert!(response.ok);
        assert_eq!(response.schema_version, DAG_SCHEMA_VERSION);
        assert_eq!(response.plan_id, "plan-1");
        assert_eq!(response.node_count, 2);
        assert_eq!(response.wave_count, 1);
        assert_eq!(response.max_wave_width, 2);
        assert_eq!(response.critical_path_len, 1);
        assert_eq!(response.waves.len(), 1);
        assert_eq!(response.waves[0].nodes, ["root", "leaf"]);

        let encoded = serde_json::to_value(&response).expect("encode");
        assert_eq!(encoded["ok"], true);
        assert_eq!(encoded["waves"][0]["wave"], 0);
        assert!(encoded.get("schema_version").is_some());
    }

    #[test]
    fn error_response_carries_the_wire_code_and_says_not_ok() {
        let error = DagError::UnknownNode {
            node_id: "missing".to_owned(),
        };
        let response = DagErrorResponse::from_error(&error);
        assert!(!response.ok);
        assert_eq!(response.error_code, "unknown_node");
        assert_eq!(response.message, error.to_string());

        let encoded = serde_json::to_value(&response).expect("encode");
        assert_eq!(encoded["ok"], false);
        assert_eq!(encoded["error_code"], "unknown_node");
        assert_eq!(encoded["message"], "node missing is not in the plan");
    }
}
