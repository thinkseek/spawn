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
