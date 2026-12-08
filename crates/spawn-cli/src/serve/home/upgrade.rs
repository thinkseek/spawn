//! `upgrade`: the builds Home's page compares against its own bundle
//! (`versionSkew`, #623), and the last self-upgrade by its `update_id`.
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

/// A worker's build, as `/api/nodes` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct NodeBuild {
    pub(in crate::serve) name: String,
    pub(in crate::serve) build_sha: String,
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
            let sha = text(node, "build_sha")
                .or_else(|| text(&node["heartbeat"], "build_sha"))
                .map(str::trim)
                .filter(|sha| !sha.is_empty())?;
            Some(NodeBuild {
                name: text(node, "name")?.to_string(),
                build_sha: sha.to_string(),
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
                    build_sha: "aaaa".into()
                },
                NodeBuild {
                    name: "orb".into(),
                    build_sha: "bbbb".into()
                },
            ]
        );
        assert_eq!(answer.last, None);
        assert_eq!(upgrade(Some(""), None, None).server_build_sha, None);
    }
}
