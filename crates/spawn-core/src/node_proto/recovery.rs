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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_proto::agent::{
        AGENT_JAIL, AGENT_RUNTIME, AGENT_RUNTIME_VERSION, HERDR_VERSION, SANDBOX_LABEL,
        SANDBOX_POOL,
    };
    use crate::node_proto::json::OrderedMap;
    use crate::node_proto::spec::{Holds, Resources};

    fn hex64(byte: u8) -> String {
        format!("sha256:{}", format!("{byte:02x}").repeat(32))
    }

    fn make_node(
        id: &str,
        name: &str,
        sandboxed: bool,
        pools: &[(&str, u64)],
        free_engine_slots: u64,
        warm_bases: &[&str],
        load_and_mem: (u64, u64),
    ) -> NodeCandidate {
        let (load1_milli, mem_available_mb) = load_and_mem;
        let mut caps = OrderedMap::default();
        if sandboxed {
            caps.0.push((SANDBOX_POOL.to_string(), 4));
        }
        for (k, v) in pools {
            caps.0.push(((*k).to_string(), *v));
        }
        let mut versions = OrderedMap::default();
        versions
            .0
            .push((HERDR_VERSION.to_string(), "0.5.0".to_string()));
        // AR-5C runtime-2 is the common gate for every agent placement; the
        // namespace jail version is advertised only by sandboxed Linux nodes.
        versions
            .0
            .push((AGENT_RUNTIME.to_string(), AGENT_RUNTIME_VERSION.to_string()));
        if sandboxed {
            versions
                .0
                .push((AGENT_JAIL.to_string(), "bwrap 0.9.0".to_string()));
        }
        let labels = if sandboxed {
            vec!["os:linux".to_string(), SANDBOX_LABEL.to_string()]
        } else {
            vec!["os:darwin".to_string()]
        };
        NodeCandidate {
            node_id: id.to_string(),
            name: name.to_string(),
            eligibility: NodeEligibility::Ready,
            spec: NodeSpec {
                v: 1,
                name: name.to_string(),
                cell_id: "c0".to_string(),
                labels,
                resources_total: Resources {
                    cores: 32,
                    mem_mb: 128_000,
                    disk_mb: 1_000_000,
                },
                capacities_total: caps,
                tmpfs_budget_mb: 65_536,
                holds: Holds::default(),
                versions: Some(versions),
            },
            warm_bases: warm_bases.iter().map(|s| (*s).to_string()).collect(),
            free_engine_slots,
            load1_milli,
            mem_available_mb,
        }
    }

    fn fleet_profiles(warm_base: &str) -> Vec<NodeCandidate> {
        vec![
            make_node(
                "id-n252",
                "n252",
                true,
                &[("agent_claude", 4), ("agent_codex", 4)],
                4,
                &[],
                (500, 1_500_000),
            ),
            make_node(
                "id-n199",
                "n199",
                true,
                &[("agent_claude", 4), ("agent_seed", 2)],
                2,
                &[warm_base],
                (1_200, 400_000),
            ),
            make_node(
                "id-x",
                "x",
                true,
                &[("agent_claude", 2)],
                2,
                &[],
                (200, 96_000),
            ),
            make_node(
                "id-desktop",
                "desktop",
                true,
                &[("agent_claude", 2), ("agent_gemini", 1)],
                1,
                &[],
                (800, 48_000),
            ),
            make_node(
                "id-mac24",
                "mac24",
                false,
                &[("agent_claude", 2)],
                2,
                &[warm_base],
                (100, 16_000),
            ),
        ]
    }

    fn sample_checkpoint(native_session_id: Option<&str>) -> RemoteCheckpointState {
        RemoteCheckpointState {
            job_id: "agent-01".into(),
            lease_epoch: 1,
            turn_seq: 3,
            node_id: "id-n252".into(),
            snapshot_digest: hex64(0xaa),
            tree_digest: hex64(0xbb),
            context_bundle_digest: Some(hex64(0xcc)),
            transcript_tail_digest: Some(hex64(0xdd)),
            native_session_id: native_session_id.map(str::to_string),
            summary: Some("edited 2 files".into()),
            recorded_at_ms: 1_764_400_000_000,
        }
    }

    #[test]
    fn ranking_covers_five_fleet_profiles_warm_bases_and_attendance_gates() {
        let warm = "a".repeat(40);
        let fleet = fleet_profiles(&warm);

        // Unattended excludes mac24 and prefers n199 due to warm_base affinity.
        let unattended =
            rank_nodes_for_agent(&fleet, "claude", Attendance::Unattended, Some(&warm), None);
        let names: Vec<&str> = unattended.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["n199", "n252", "x", "desktop"]);
        assert!(unattended[0].warm_hit);
        assert!(!unattended[1].warm_hit);

        // AR-5C pins an attended session to its operator's named node: the
        // unisolated Mac (mac24, no jail/label) is admitted for an attended
        // job watched by mac24 itself, and no other name is.
        let attended = rank_nodes_for_agent(
            &fleet,
            "claude",
            Attendance::Attended { node: "mac24" },
            Some(&warm),
            None,
        );
        let attended_names: Vec<&str> = attended.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(attended_names, vec!["mac24"]);
        let attended_n252 = rank_nodes_for_agent(
            &fleet,
            "claude",
            Attendance::Attended { node: "n252" },
            Some(&warm),
            None,
        );
        assert_eq!(
            attended_n252
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            vec!["n252"]
        );

        // Arbitrary configured engines (`seed`, `gemini`) route only to configured nodes.
        let seed = rank_nodes_for_agent(&fleet, "seed", Attendance::Unattended, None, None);
        assert_eq!(seed.len(), 1);
        assert_eq!(seed[0].name, "n199");
        let gemini = rank_nodes_for_agent(&fleet, "gemini", Attendance::Unattended, None, None);
        assert_eq!(gemini.len(), 1);
        assert_eq!(gemini[0].name, "desktop");
    }

    /// 2026-12-05 fleet expansion (task node-balance-hc-isolation): the real
    /// 64-core n199 node used to advertise only `capacities_total.gate_sandbox=4`,
    /// so placement excluded it from every `claude` job and all agent work
    /// piled onto n252. Adding `agent_claude=8` (with `holds.pg="16"`, the
    /// `sandbox:namespace`/`tier:tmpfs-bwrap` labels and
    /// `versions["agent-runtime"]="2"` plus the probed herdr/jail versions)
    /// makes n199 eligible; ranking then packs by free slots and sheds to
    /// the idle node under load.
    #[test]
    fn ranking_admits_expanded_n199_and_balances_by_slots_then_load() {
        // Pre-expansion n199 shape: a gate-sandbox pool only, no agent_claude.
        let legacy_n199 = make_node(
            "id-n199-old",
            "n199-legacy",
            true,
            &[],
            4,
            &[],
            (1_400, 400_000),
        );
        let legacy = rank_nodes_for_agent(
            std::slice::from_ref(&legacy_n199),
            "claude",
            Attendance::Unattended,
            None,
            None,
        );
        assert!(
            legacy.is_empty(),
            "a gate_sandbox-only spec has no agent_claude pool and must be excluded"
        );
        assert!(matches!(
            crate::node_proto::agent::eligible(&legacy_n199.spec, "claude", Attendance::Unattended),
            Err(crate::node_proto::agent::Ineligible::NoEngine(_))
        ));

        // Expanded live shapes: n252 (192 cores, agent_claude=24) and
        // n199 (64 cores, agent_claude=8), both fully free.
        let n252 = make_node(
            "id-n252",
            "n252",
            true,
            &[("agent_claude", 24)],
            24,
            &[],
            (20_000, 1_900_000),
        );
        let n199 = make_node(
            "id-n199",
            "n199",
            true,
            &[("agent_claude", 8)],
            8,
            &[],
            (140, 480_000),
        );
        let ranked = rank_nodes_for_agent(
            &[n252.clone(), n199.clone()],
            "claude",
            Attendance::Unattended,
            None,
            None,
        );
        let names: Vec<&str> = ranked.iter().map(|t| t.name.as_str()).collect();
        // Both eligible; with every slot free the larger free pool sorts
        // first (capacity-proportional packing): n252 (24) before n199 (8).
        assert_eq!(names, vec!["n252", "n199"]);

        // Equal free slots: the load tiebreak sends the next job to the
        // idle n199 (load1m milli 140) instead of the busy n252 (20 000).
        let n252_equal = make_node(
            "id-n252",
            "n252",
            true,
            &[("agent_claude", 24)],
            8,
            &[],
            (20_000, 1_900_000),
        );
        let n199_equal = make_node(
            "id-n199",
            "n199",
            true,
            &[("agent_claude", 8)],
            8,
            &[],
            (140, 480_000),
        );
        let balanced = rank_nodes_for_agent(
            &[n252_equal, n199_equal],
            "claude",
            Attendance::Unattended,
            None,
            None,
        );
        assert_eq!(
            balanced[0].name, "n199",
            "lower load wins at equal free slots"
        );

        // n252 exhausted (0 free slots) -> n199 takes the placement.
        let n252_full = make_node(
            "id-n252",
            "n252",
            true,
            &[("agent_claude", 24)],
            0,
            &[],
            (20_000, 1_900_000),
        );
        let failover = rank_nodes_for_agent(
            &[n252_full, n199],
            "claude",
            Attendance::Unattended,
            None,
            None,
        );
        assert_eq!(
            failover.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["n199"]
        );
    }

    #[test]
    fn plan_recovery_covers_all_four_adt_branches_fail_closed() {
        let warm = "a".repeat(40);
        let fleet = fleet_profiles(&warm);
        let ckpt = sample_checkpoint(Some("claude-native-7"));

        assert!(matches!(
            plan_recovery(
                "id-n252",
                HostHealth::Online {
                    terminal_alive: true
                },
                Some(&ckpt),
                &fleet,
                "claude",
                Attendance::Unattended,
                Some(&warm)
            ),
            RemoteRecoveryPlan::SameHostHotAdopt {
                lease_epoch: 1,
                turn_seq: 3,
                ..
            }
        ));

        // R4-2: SameHostNativeResume is an ATTENDED-only arm: the resume
        // successor carries prompt_mode="resume" + a native session id,
        // which the runtime-2 SQL gate forbids for unattended jobs. The
        // attended operator node is `n252` (the checkpoint origin id
        // `id-n252`), healthy and runtime-2 eligible.
        assert!(matches!(
            plan_recovery(
                "id-n252",
                HostHealth::Online {
                    terminal_alive: false
                },
                Some(&ckpt),
                &fleet,
                "claude",
                Attendance::Attended { node: "n252" },
                Some(&warm)
            ),
            RemoteRecoveryPlan::SameHostNativeResume {
                ref node_id,
                ref resume_native_session_id,
                turn_seq: 3,
                ..
            } if node_id == "id-n252" && resume_native_session_id == "claude-native-7"
        ));

        // R4-2 regression: the SAME Online{terminal_alive:false} origin with
        // a native session id under UNATTENDED attendance must NOT plan
        // SameHostNativeResume. It falls through to rank_nodes_for_agent with
        // no origin exclusion (Online), and the warm n199 wins the
        // deterministic ranking -> CrossHostCheckpointFailover (a fresh
        // oneshot successor).
        let unattended = plan_recovery(
            "id-n252",
            HostHealth::Online {
                terminal_alive: false,
            },
            Some(&ckpt),
            &fleet,
            "claude",
            Attendance::Unattended,
            Some(&warm),
        );
        match unattended {
            RemoteRecoveryPlan::CrossHostCheckpointFailover {
                target, turn_seq, ..
            } => {
                assert_eq!(target.node_id, "id-n199");
                assert_eq!(target.name, "n199");
                assert!(target.warm_hit);
                assert_eq!(turn_seq, 3);
            }
            other => panic!(
                "unattended Online{{terminal_alive:false}} with a native session must \
                 fail over cross-host (oneshot), got {other:?}"
            ),
        }

        let failover = plan_recovery(
            "id-n252",
            HostHealth::LostOrRevoked,
            Some(&ckpt),
            &fleet,
            "claude",
            Attendance::Unattended,
            Some(&warm),
        );
        match failover {
            RemoteRecoveryPlan::CrossHostCheckpointFailover {
                target,
                turn_seq,
                context_bundle_digest,
                ..
            } => {
                assert_eq!(target.name, "n199");
                assert_eq!(turn_seq, 3);
                assert!(context_bundle_digest.is_some());
            }
            other => panic!("expected cross-host failover, got {other:?}"),
        }
    }

    #[test]
    fn plan_recovery_fails_closed_on_missing_checkpoint_bad_snapshot_or_no_node() {
        let warm = "a".repeat(40);
        let fleet = fleet_profiles(&warm);
        let ckpt = sample_checkpoint(Some("claude-native-7"));

        assert_eq!(
            plan_recovery(
                "id-n252",
                HostHealth::LostOrRevoked,
                None,
                &fleet,
                "claude",
                Attendance::Unattended,
                None
            ),
            RemoteRecoveryPlan::Unrecoverable {
                reason: RecoveryBlockReason::NoDurableCheckpoint
            }
        );

        let mut bad_ckpt = ckpt.clone();
        bad_ckpt.snapshot_digest = "not-a-digest".into();
        assert_eq!(
            plan_recovery(
                "id-n252",
                HostHealth::Fenced,
                Some(&bad_ckpt),
                &fleet,
                "claude",
                Attendance::Unattended,
                None
            ),
            RemoteRecoveryPlan::Unrecoverable {
                reason: RecoveryBlockReason::MissingSnapshot
            }
        );

        let only_mac = vec![make_node(
            "id-mac24",
            "mac24",
            false,
            &[("agent_claude", 1)],
            1,
            &[],
            (50, 16_000),
        )];
        assert_eq!(
            plan_recovery(
                "id-n252",
                HostHealth::Drained,
                Some(&ckpt),
                &only_mac,
                "claude",
                Attendance::Unattended,
                None
            ),
            RemoteRecoveryPlan::Unrecoverable {
                reason: RecoveryBlockReason::NoEligibleNode
            }
        );
    }

    /// R4-2 pin: an unattended recovery with a live-but-not-terminal origin
    /// and a checkpoint native session id always takes the cross-host
    /// oneshot failover arm; the identical inputs under attended attendance
    /// take `SameHostNativeResume`. This is the planner half of the SQL
    /// `spawn_remote_agent_job_problem` clause that rejects `resume` mode
    /// for unattended jobs (`schema.sql` prompt_mode/attendance parity).
    #[test]
    fn r4_2_unattended_online_terminal_dead_never_native_resumes() {
        let warm = "b".repeat(40);
        let fleet = fleet_profiles(&warm);
        let ckpt = sample_checkpoint(Some("claude-native-r42"));

        let unattended = plan_recovery(
            "id-n252",
            HostHealth::Online {
                terminal_alive: false,
            },
            Some(&ckpt),
            &fleet,
            "claude",
            Attendance::Unattended,
            Some(&warm),
        );
        assert!(
            matches!(
                unattended,
                RemoteRecoveryPlan::CrossHostCheckpointFailover { .. }
            ),
            "unattended must cross-host fail over, got {unattended:?}"
        );
        assert!(
            !matches!(unattended, RemoteRecoveryPlan::SameHostNativeResume { .. }),
            "unattended must never plan SameHostNativeResume"
        );

        let attended = plan_recovery(
            "id-n252",
            HostHealth::Online {
                terminal_alive: false,
            },
            Some(&ckpt),
            &fleet,
            "claude",
            Attendance::Attended { node: "n252" },
            Some(&warm),
        );
        assert!(
            matches!(
                attended,
                RemoteRecoveryPlan::SameHostNativeResume {
                    ref node_id,
                    ref resume_native_session_id,
                    ..
                } if node_id == "id-n252"
                    && resume_native_session_id == "claude-native-r42"
            ),
            "attended operator must native-resume on its own node, got {attended:?}"
        );

        // Without a native session id even the attended arm falls through to
        // cross-host failover (there is nothing to resume).
        let ckpt_no_native = sample_checkpoint(None);
        let attended_no_native = plan_recovery(
            "id-n252",
            HostHealth::Online {
                terminal_alive: false,
            },
            Some(&ckpt_no_native),
            &fleet,
            "claude",
            Attendance::Attended { node: "n252" },
            Some(&warm),
        );
        assert!(
            matches!(
                attended_no_native,
                RemoteRecoveryPlan::CrossHostCheckpointFailover { .. }
            ),
            "no native session means cross-host even for attended, got {attended_no_native:?}"
        );
    }
}
