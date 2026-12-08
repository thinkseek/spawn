//! `upgrade`: the builds Home's page compares against its own bundle
//! (`versionSkew`, #623), and the last self-upgrade by its `update_id`.
//!
//! `server_build_sha` stamps this `thinkseek/spawn` control plane; enrolled
//! workers run `thinkseek/spawn-node` and carry optional `node_version` plus
//! the closed-ADT `rollout` verdict (`nodes/rollout.rs`, #350).
//!
//! `deploy/self-upgrade.sh` records each run in `<rsi>/upgrade-state.json`
//! under one `update_id`: `upgrading` (Pending), `trial_prepared` (the new
//! release linked, its units not yet restarted), then `active` (Committed)
//! or `rolled_back` / `rollback_failed`, the watchdog's rollback keeping
//! the update_id it undoes. A record without an update_id (written before
//! #623), `superseded` by `deploy.sh`, or unreadable says nothing: `last`
//! is null.

use serde::Serialize;
use serde_json::Value;

use super::{Inputs, int, text};

/// One self-upgrade's state, as its state file says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum UpgradeLifecycle {
    /// Accepted; the new release is not linked yet.
    Pending {
        update_id: String,
        from_version: String,
        to_version: String,
    },
    /// The new release is linked; its units restart and are probed.
    TrialPrepared {
        update_id: String,
        from_version: String,
        to_version: String,
    },
    /// Every probe passed: the new release is live.
    Committed {
        update_id: String,
        version: String,
        at_ms: i64,
    },
    /// A probe (or the watchdog) failed it: `restored_version` is live again.
    RolledBack {
        update_id: String,
        restored_version: String,
        failed_version: String,
        reason: String,
        at_ms: i64,
    },
    /// It failed and so did its rollback: the owner must act.
    RollbackFailed {
        update_id: String,
        failed_version: String,
        reason: String,
        at_ms: i64,
    },
}

/// A worker's rollout verdict against the active `spawn_node_release` ledger
/// (`nodes/rollout.rs`, #350), projected for Home's version-skew notice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(in crate::serve) enum NodeRolloutStatus {
    Current { tag: String },
    Upgrading { tag: Option<String> },
    RolledBack { tag: String },
    Behind { tag: String },
}

/// A worker's build, as `/api/nodes` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct NodeBuild {
    pub(in crate::serve) name: String,
    pub(in crate::serve) build_sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::serve) node_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::serve) rollout: Option<NodeRolloutStatus>,
}

/// `upgrade`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeUpgrade {
    /// The build this control plane runs; null when it was not stamped.
    pub(in crate::serve) server_build_sha: Option<String>,
    /// Every enrolled worker that reports its build, by name.
    pub(in crate::serve) nodes: Vec<NodeBuild>,
    pub(in crate::serve) last: Option<UpgradeLifecycle>,
}

/// `upgrade` from Home's reads (`nodes` is the node list read, if it was).
pub(super) fn from_inputs(inputs: &Inputs, nodes: Option<&Value>) -> HomeUpgrade {
    upgrade(
        inputs.server_build_sha.as_deref(),
        nodes,
        inputs.upgrade_state.as_ref(),
    )
}

fn non_empty_text(value: &Value, key: &str) -> Option<String> {
    text(value, key)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn node_rollout(value: &Value) -> Option<NodeRolloutStatus> {
    match text(value, "state")? {
        "current" => Some(NodeRolloutStatus::Current {
            tag: non_empty_text(value, "tag")?,
        }),
        "upgrading" => Some(NodeRolloutStatus::Upgrading {
            tag: non_empty_text(value, "tag"),
        }),
        "rolled_back" => Some(NodeRolloutStatus::RolledBack {
            tag: non_empty_text(value, "tag")?,
        }),
        "behind" => Some(NodeRolloutStatus::Behind {
            tag: non_empty_text(value, "tag")?,
        }),
        _ => None,
    }
}

pub(in crate::serve) fn upgrade(
    server_build_sha: Option<&str>,
    nodes: Option<&Value>,
    state: Option<&Value>,
) -> HomeUpgrade {
    let mut builds: Vec<NodeBuild> = nodes
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|node| text(node, "status") != Some("revoked"))
        .filter_map(|node| {
            let sha = non_empty_text(node, "build_sha")
                .or_else(|| non_empty_text(&node["heartbeat"], "build_sha"))?;
            let node_version = non_empty_text(node, "node_version")
                .or_else(|| non_empty_text(&node["heartbeat"], "version"));
            Some(NodeBuild {
                name: text(node, "name")?.to_string(),
                build_sha: sha,
                node_version,
                rollout: node_rollout(&node["rollout"]),
            })
        })
        .collect();
    builds.sort_by(|left, right| left.name.cmp(&right.name));
    HomeUpgrade {
        server_build_sha: server_build_sha
            .map(str::trim)
            .filter(|sha| !sha.is_empty())
            .map(str::to_string),
        nodes: builds,
        last: state.and_then(lifecycle),
    }
}

/// The lifecycle `upgrade-state.json` records ([module docs](self)).
pub(in crate::serve) fn lifecycle(state: &Value) -> Option<UpgradeLifecycle> {
    let update_id = text(state, "update_id")
        .filter(|id| !id.is_empty())?
        .to_string();
    let field = |key: &str| text(state, key).unwrap_or_default().to_string();
    let at_ms = int(state, "updated_at_epoch")
        .unwrap_or(0)
        .saturating_mul(1000);
    Some(match text(state, "status")? {
        "upgrading" => UpgradeLifecycle::Pending {
            update_id,
            from_version: field("previous_version"),
            to_version: field("current_version"),
        },
        "trial_prepared" => UpgradeLifecycle::TrialPrepared {
            update_id,
            from_version: field("previous_version"),
            to_version: field("current_version"),
        },
        "active" => UpgradeLifecycle::Committed {
            update_id,
            version: field("current_version"),
            at_ms,
        },
        "rolled_back" => UpgradeLifecycle::RolledBack {
            update_id,
            restored_version: field("current_version"),
            failed_version: field("rolled_back_from"),
            reason: field("reason"),
            at_ms,
        },
        "rollback_failed" => UpgradeLifecycle::RollbackFailed {
            update_id,
            failed_version: field("rolled_back_from"),
            reason: field("reason"),
            at_ms,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn state(status: &str) -> Value {
        json!({
            "schema_version": 1, "update_id": "upd-1", "status": status, "role": "unified",
            "current_version": "v1", "previous_version": "v1", "rolled_back_from": "v2",
            "updated_at_epoch": 1_800_000_000, "reason": "health probe failed: serve 503",
            "units": [],
        })
    }

    #[test]
    fn each_recorded_status_is_one_lifecycle_state_by_its_update_id() {
        let mut pending = state("upgrading");
        pending["current_version"] = json!("v2");
        assert_eq!(
            lifecycle(&pending),
            Some(UpgradeLifecycle::Pending {
                update_id: "upd-1".into(),
                from_version: "v1".into(),
                to_version: "v2".into(),
            })
        );
        assert!(matches!(
            lifecycle(&state("trial_prepared")),
            Some(UpgradeLifecycle::TrialPrepared { .. })
        ));
        assert!(matches!(
            lifecycle(&state("active")),
            Some(UpgradeLifecycle::Committed {
                at_ms: 1_800_000_000_000,
                ..
            })
        ));
        assert_eq!(
            lifecycle(&state("rolled_back")),
            Some(UpgradeLifecycle::RolledBack {
                update_id: "upd-1".into(),
                restored_version: "v1".into(),
                failed_version: "v2".into(),
                reason: "health probe failed: serve 503".into(),
                at_ms: 1_800_000_000_000,
            })
        );
        assert!(matches!(
            lifecycle(&state("rollback_failed")),
            Some(UpgradeLifecycle::RollbackFailed { .. })
        ));
        assert_eq!(
            serde_json::to_value(lifecycle(&state("rolled_back"))).unwrap()["kind"],
            "rolled_back"
        );
    }

    #[test]
    fn a_record_without_an_update_id_or_superseded_says_nothing() {
        assert_eq!(lifecycle(&state("superseded")), None);
        let mut legacy = state("rolled_back");
        legacy.as_object_mut().unwrap().remove("update_id");
        assert_eq!(lifecycle(&legacy), None);
        assert_eq!(lifecycle(&json!("garbage")), None);
    }

    #[test]
    fn workers_report_their_builds_by_name_and_a_revoked_one_is_left_out() {
        let nodes = json!([
            {"name": "orb", "proto": "node-v1", "status": "active", "build_sha": "bbbb"},
            {"name": "edge", "state": "live", "heartbeat": {"build_sha": " aaaa "}},
            {"name": "old", "status": "revoked", "build_sha": "cccc"},
            {"name": "mute", "state": "live"},
        ]);
        let answer = upgrade(Some(" 1234 "), Some(&nodes), None);
        assert_eq!(answer.server_build_sha.as_deref(), Some("1234"));
        assert_eq!(
            answer.nodes,
            vec![
                NodeBuild {
                    name: "edge".into(),
                    build_sha: "aaaa".into(),
                    node_version: None,
                    rollout: None,
                },
                NodeBuild {
                    name: "orb".into(),
                    build_sha: "bbbb".into(),
                    node_version: None,
                    rollout: None,
                },
            ]
        );
        let serialized = serde_json::to_value(&answer.nodes[0]).expect("json");
        assert!(serialized.get("node_version").is_none());
        assert!(serialized.get("rollout").is_none());
        assert_eq!(answer.last, None);
        assert_eq!(upgrade(Some(""), None, None).server_build_sha, None);
    }

    #[test]
    fn workers_project_node_version_from_top_level_and_heartbeat() {
        let nodes = json!([
            {
                "name": "n1-top",
                "status": "active",
                "build_sha": "1111111",
                "node_version": " 0.1.21 ",
            },
            {
                "name": "n2-beat",
                "status": "active",
                "build_sha": "2222222",
                "heartbeat": {"version": " 0.1.20 "},
            },
            {
                "name": "n3-blank",
                "status": "active",
                "build_sha": "3333333",
                "node_version": "   ",
            },
        ]);
        let answer = upgrade(Some("f9bf0300"), Some(&nodes), None);
        assert_eq!(
            answer
                .nodes
                .iter()
                .map(|n| (n.name.as_str(), n.node_version.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("n1-top", Some("0.1.21")),
                ("n2-beat", Some("0.1.20")),
                ("n3-blank", None),
            ]
        );
    }

    #[test]
    fn workers_project_closed_rollout_variants() {
        let nodes = json!([
            {"name": "n1-current", "status": "active", "build_sha": "6b698b0be839",
             "rollout": {"state": "current", "tag": "v0.1.21", "text": "current"}},
            {"name": "n2-upgrading-tagged", "status": "active", "build_sha": "1111111",
             "rollout": {"state": "upgrading", "seq": 5, "tag": "v0.1.21", "build_sha": "6b698b0b"}},
            {"name": "n3-upgrading-stale", "status": "active", "build_sha": "2222222",
             "rollout": {"state": "upgrading", "seq": 2, "tag": null, "build_sha": "3333333"}},
            {"name": "n4-rolled-back", "status": "active", "build_sha": "4444444",
             "rollout": {"state": "rolled_back", "seq": 5, "tag": "v0.1.21", "reason": "crash_loop"}},
            {"name": "n5-behind", "status": "active", "build_sha": "5555555",
             "rollout": {"state": "behind", "tag": "v0.1.21"}},
            {"name": "n6-invalid", "status": "active", "build_sha": "6666666",
             "rollout": {"state": "unknown", "tag": "v0.1.21"}},
            {"name": "n7-empty-tag", "status": "active", "build_sha": "7777777",
             "rollout": {"state": "behind", "tag": "  "}},
            {"name": "n8-null", "status": "active", "build_sha": "8888888", "rollout": null},
        ]);
        let answer = upgrade(Some("f9bf0300"), Some(&nodes), None);
        let actual: Vec<(&str, Option<&NodeRolloutStatus>)> = answer
            .nodes
            .iter()
            .map(|n| (n.name.as_str(), n.rollout.as_ref()))
            .collect();
        let current = NodeRolloutStatus::Current {
            tag: "v0.1.21".into(),
        };
        let up_tagged = NodeRolloutStatus::Upgrading {
            tag: Some("v0.1.21".into()),
        };
        let up_stale = NodeRolloutStatus::Upgrading { tag: None };
        let rolled_back = NodeRolloutStatus::RolledBack {
            tag: "v0.1.21".into(),
        };
        let behind = NodeRolloutStatus::Behind {
            tag: "v0.1.21".into(),
        };
        assert_eq!(
            actual,
            vec![
                ("n1-current", Some(&current)),
                ("n2-upgrading-tagged", Some(&up_tagged)),
                ("n3-upgrading-stale", Some(&up_stale)),
                ("n4-rolled-back", Some(&rolled_back)),
                ("n5-behind", Some(&behind)),
                ("n6-invalid", None),
                ("n7-empty-tag", None),
                ("n8-null", None),
            ]
        );
        assert_eq!(
            serde_json::to_value(&answer.nodes[0]).unwrap()["rollout"],
            json!({"state": "current", "tag": "v0.1.21"})
        );
        assert_eq!(
            serde_json::to_value(&answer.nodes[1]).unwrap()["rollout"],
            json!({"state": "upgrading", "tag": "v0.1.21"})
        );
        assert_eq!(
            serde_json::to_value(&answer.nodes[2]).unwrap()["rollout"],
            json!({"state": "upgrading", "tag": null})
        );
        assert_eq!(
            serde_json::to_value(&answer.nodes[3]).unwrap()["rollout"],
            json!({"state": "rolled_back", "tag": "v0.1.21"})
        );
        assert_eq!(
            serde_json::to_value(&answer.nodes[4]).unwrap()["rollout"],
            json!({"state": "behind", "tag": "v0.1.21"})
        );
    }
}
