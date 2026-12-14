//! Closed-ADT recovery planner and deterministic fleet placement ranking
//! (`RemoteRecoveryPlan`, `rank_nodes_for_agent`, `plan_recovery`).

use std::cmp::Reverse;

use serde::{Deserialize, Serialize};

use super::agent::{self, Attendance};
use super::cas_sync;
use super::grant;
use super::spec::NodeSpec;

/// Latest durable checkpoint state projected from `spawn_remote_checkpoints`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCheckpointState {
    /// Job identifier that emitted this checkpoint.
    pub job_id: String,
    /// Lease epoch active when the checkpoint was recorded.
    pub lease_epoch: u64,
    /// Monotonic turn sequence within `(job_id, lease_epoch)`.
    pub turn_seq: u64,
    /// Originating node identifier (`SHA-256` hex).
    pub node_id: String,
    /// Durable root `spawn-snapshot-v1` digest (`sha256:<64hex>`).
    pub snapshot_digest: String,
    /// Verified root `spawn-tree-v1` digest (`sha256:<64hex>`).
    pub tree_digest: String,
    /// Optional CAS digest carrying serialized recovery context bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_bundle_digest: Option<String>,
    /// Optional CAS digest carrying redacted transcript tail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_tail_digest: Option<String>,
    /// Optional engine-native session id for same-host resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// Optional short progress summary from the checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Gateway Unix millisecond timestamp when the checkpoint committed.
    pub recorded_at_ms: i64,
}

/// Closed health classification of the origin node holding or having held a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostHealth {
    /// Host is active and beating; `terminal_alive` distinguishes hot cgroup re-adoption
    /// from same-host process restart.
    Online {
        /// True if `spawn-hc` still holds the live PTY child in its cgroup.
        terminal_alive: bool,
    },
    /// Host is administrator-drained (refuses new leases).
    Drained,
    /// Host went silent (`node.lost`), revoked, or otherwise unavailable.
    LostOrRevoked,
    /// Original lease was fenced after grace/expiry.
    Fenced,
}

/// Closed scheduling eligibility status of a candidate node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeEligibility {
    /// Active, not drained, and not fault-degraded: eligible for placement.
    Ready,
    /// Not active (pending, revoked, or marked lost).
    Inactive,
    /// Operator-drained (refuses new leases).
    Drained,
    /// Fault-degraded (3 host faults).
    Degraded,
}

impl NodeEligibility {
    /// Projects raw ledger flags into a closed scheduling eligibility state.
    #[must_use]
    pub const fn from_flags(status_active: bool, drained: bool, degraded: bool) -> Self {
        if !status_active {
            Self::Inactive
        } else if drained {
            Self::Drained
        } else if degraded {
            Self::Degraded
        } else {
            Self::Ready
        }
    }
}

/// Snapshot of a candidate node evaluated for remote agent dispatch or recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeCandidate {
    /// Hex Ed25519 node identifier.
    pub node_id: String,
    /// Human-readable unique node name.
    pub name: String,
    /// Scheduling eligibility derived from node status, drain, and fault state.
    pub eligibility: NodeEligibility,
    /// Node advertised static spec.
    pub spec: NodeSpec,
    /// 40-hex base commits warm in the node's local cache.
    pub warm_bases: Vec<String>,
    /// Reported free slots in `agent_<engine>`.
    pub free_engine_slots: u64,
    /// 1-minute load average * 1000 (`u64::MAX` when unreported).
    pub load1_milli: u64,
    /// Available host memory in MiB.
    pub mem_available_mb: u64,
}

/// Deterministic placement target chosen by [`rank_nodes_for_agent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryTarget {
    /// Hex node identifier of the selected node.
    pub node_id: String,
    /// Human-readable node name (`n252`, `n199`, `x`, `desktop`, `mac24`, ...).
    pub name: String,
    /// True if the node already advertises `base_commit` warm locally.
    pub warm_hit: bool,
}

/// Closed reason explaining why a task cannot currently be recovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryBlockReason {
    /// No durable checkpoint exists in `spawn_remote_checkpoints`.
    NoDurableCheckpoint,
    /// No fleet node satisfies capability, isolation, health, and free-slot requirements.
    NoEligibleNode,
    /// Checkpoint lacks a syntactically valid `sha256:` snapshot digest.
    MissingSnapshot,
}

/// Closed algebraic decision returned by [`plan_recovery`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteRecoveryPlan {
    /// Re-attach lease and `agentobs` cursor to surviving `spawn-hc` PTY on same node.
    SameHostHotAdopt {
        /// Originating node identifier.
        node_id: String,
        /// Existing job identifier.
        job_id: String,
        /// Lease epoch being re-adopted.
        lease_epoch: u64,
        /// Last durable turn sequence.
        turn_seq: u64,
        /// Native engine session id if known.
        native_session_id: Option<String>,
    },
    /// Restart engine on the same node using preserved native session state and snapshot.
    SameHostNativeResume {
        /// Same-host node identifier.
        node_id: String,
        /// Engine-native session identifier to pass via `PromptMode::Resume`.
        resume_native_session_id: String,
        /// Last durable CAS snapshot digest to ensure workspace parity.
        snapshot_digest: String,
        /// Turn sequence being resumed from.
        turn_seq: u64,
    },
    /// Relocate execution to another healthy eligible node using durable D6 CAS checkpoint.
    CrossHostCheckpointFailover {
        /// Selected healthy destination node.
        target: RecoveryTarget,
        /// Root `spawn-snapshot-v1` digest to pull incrementally via `/node/v1/cas/have`.
        snapshot_digest: String,
        /// Verified root `spawn-tree-v1` digest.
        tree_digest: String,
        /// Optional CAS recovery context bundle digest.
        context_bundle_digest: Option<String>,
        /// Optional CAS redacted transcript tail digest.
        transcript_tail_digest: Option<String>,
        /// Durable turn sequence captured by this checkpoint.
        turn_seq: u64,
        /// Optional checkpoint summary text.
        summary: Option<String>,
    },
    /// Recovery cannot proceed automatically.
    Unrecoverable {
        /// Explicit closed failure reason.
        reason: RecoveryBlockReason,
    },
}

/// Filters and deterministically ranks eligible healthy nodes for an agent job
/// or cross-host failover.
pub fn rank_nodes_for_agent(
    nodes: &[NodeCandidate],
    engine: &str,
    attendance: Attendance<'_>,
    base_commit: Option<&str>,
    exclude_node_id: Option<&str>,
) -> Vec<RecoveryTarget> {
    if !grant::is_engine(engine) {
        return Vec::new();
    }
    let mut eligible: Vec<(&NodeCandidate, bool)> = nodes
        .iter()
        .filter(|node| {
            node.eligibility == NodeEligibility::Ready
                && node.free_engine_slots > 0
                && exclude_node_id != Some(node.node_id.as_str())
                && agent::eligible(&node.spec, engine, attendance).is_ok()
        })
        .map(|node| {
            let warm_hit =
                base_commit.is_some_and(|commit| node.warm_bases.iter().any(|b| b == commit));
            (node, warm_hit)
        })
        .collect();

    eligible.sort_by_key(|(node, warm_hit)| {
        (
            Reverse(*warm_hit),
            Reverse(node.free_engine_slots),
            node.load1_milli,
            Reverse(node.mem_available_mb),
            node.name.as_str(),
            node.node_id.as_str(),
        )
    });

    eligible
        .into_iter()
        .map(|(node, warm_hit)| RecoveryTarget {
            node_id: node.node_id.clone(),
            name: node.name.clone(),
            warm_hit,
        })
        .collect()
}

/// Computes the deterministic closed recovery plan from origin host health,
/// latest durable checkpoint, and current fleet candidates.
pub fn plan_recovery(
    origin_node_id: &str,
    origin_health: HostHealth,
    checkpoint: Option<&RemoteCheckpointState>,
    candidates: &[NodeCandidate],
    engine: &str,
    attendance: Attendance<'_>,
    base_commit: Option<&str>,
) -> RemoteRecoveryPlan {
    let Some(ckpt) = checkpoint else {
        return RemoteRecoveryPlan::Unrecoverable {
            reason: RecoveryBlockReason::NoDurableCheckpoint,
        };
    };

    if matches!(
        origin_health,
        HostHealth::Online {
            terminal_alive: true
        }
    ) {
        return RemoteRecoveryPlan::SameHostHotAdopt {
            node_id: origin_node_id.to_string(),
            job_id: ckpt.job_id.clone(),
            lease_epoch: ckpt.lease_epoch,
            turn_seq: ckpt.turn_seq,
            native_session_id: ckpt.native_session_id.clone(),
        };
    }

    if cas_sync::check_sha256_digest(&ckpt.snapshot_digest).is_err() {
        return RemoteRecoveryPlan::Unrecoverable {
            reason: RecoveryBlockReason::MissingSnapshot,
        };
    }

    // R4-2: `SameHostNativeResume` carries `prompt_mode = "resume"` plus the
    // engine-native session id. The runtime-2 ledger predicate
    // `spawn_remote_agent_job_problem` (schema.sql) strictly requires every
    // UNATTENDED job to be `prompt_mode = 'oneshot'` with a null
    // `resume_native_session_id`, so an unattended recovery must never take
    // this arm: it falls through to deterministic
    // `CrossHostCheckpointFailover`, which starts a fresh oneshot job from
    // the durable checkpoint. Only an attended job — the operator watches
    // and controls the origin node — may resume its native session in place.
    if matches!(attendance, Attendance::Attended { .. })
        && matches!(
            origin_health,
            HostHealth::Online {
                terminal_alive: false
            }
        )
        && let Some(native_id) = ckpt.native_session_id.as_deref().filter(|s| !s.is_empty())
    {
        let origin_eligible = candidates.iter().any(|n| {
            n.node_id == origin_node_id
                && n.eligibility == NodeEligibility::Ready
                && agent::eligible(&n.spec, engine, attendance).is_ok()
        });
        if origin_eligible {
            return RemoteRecoveryPlan::SameHostNativeResume {
                node_id: origin_node_id.to_string(),
                resume_native_session_id: native_id.to_string(),
                snapshot_digest: ckpt.snapshot_digest.clone(),
                turn_seq: ckpt.turn_seq,
            };
        }
    }

    let exclude = match origin_health {
        HostHealth::Online { .. } => None,
        HostHealth::Drained | HostHealth::LostOrRevoked | HostHealth::Fenced => {
            Some(origin_node_id)
        }
    };
    let ranked = rank_nodes_for_agent(candidates, engine, attendance, base_commit, exclude);
    let Some(target) = ranked.into_iter().next() else {
        return RemoteRecoveryPlan::Unrecoverable {
            reason: RecoveryBlockReason::NoEligibleNode,
        };
    };

    RemoteRecoveryPlan::CrossHostCheckpointFailover {
        target,
        snapshot_digest: ckpt.snapshot_digest.clone(),
        tree_digest: ckpt.tree_digest.clone(),
        context_bundle_digest: ckpt.context_bundle_digest.clone(),
        transcript_tail_digest: ckpt.transcript_tail_digest.clone(),
        turn_seq: ckpt.turn_seq,
        summary: ckpt.summary.clone(),
    }
}
