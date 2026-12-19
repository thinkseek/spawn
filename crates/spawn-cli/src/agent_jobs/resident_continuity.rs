//! Cross-node portable session continuity for per-mission Project Residents.
//!
//! A Project Resident (`agent_resident_<name>` / `session_resident_<name>`) owns
//! one continuous logical session across a Mission's lifetime. When the resident
//! stays on the same node, engine, and model, `spawn-node` can perform fast
//! native-session replay (`NativeSameNode`). Whenever the fleet schedules the
//! resident onto a different compute node (e.g. to leverage available token
//! subscriptions, network routes, or capacity) or switches engine/model,
//! continuity degrades gracefully into `PortableCrossNode` instead of dropping
//! session history.

use serde::Serialize;
use serde_json::Value;

use super::Remote;

/// Closed ADT describing how a Project Resident's session history continues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum ResidentContinuity {
    /// Same node, same engine/model: fast native transcript replay on-node.
    NativeSameNode {
        scope: String,
        resident_session_id: String,
        native_session_id: String,
        source_node_id: String,
    },
    /// Different node, multi-node pool, or engine/model switch: portable
    /// context-pack + continuity brief carries memory and history across nodes.
    PortableCrossNode {
        scope: String,
        resident_session_id: String,
        previous_node_id: Option<String>,
        previous_engine: Option<String>,
        previous_model: Option<String>,
        reason: PortableReason,
    },
    /// First turn of a resident with no prior completed remote job yet.
    Fresh {
        scope: String,
        resident_session_id: String,
    },
}

/// Why a resident turn uses portable cross-node continuity instead of native replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PortableReason {
    MultiNodePool {},
    NodeChanged {},
    EngineOrModelChanged {},
    MissingNativeSnapshot {},
}

/// Resolve the resident continuity mode across single- or multi-node fleets.
pub(crate) fn resolve_continuity(
    mission: i64,
    agent_id: &str,
    resident_session_id: &str,
    remote: &Remote,
    nodes: &Value,
    native_resume: Option<&Value>,
    previous: Option<&Value>,
) -> Option<ResidentContinuity> {
    if !agent_id.starts_with("agent_resident_") {
        return None;
    }
    let scope = format!("mission:{mission}/res:{agent_id}");
    if let Some(native) = native_resume
        && let Some(sid) = native.get("session_id").and_then(Value::as_str)
    {
        let source_node = previous
            .and_then(|p| p.get("node_id").and_then(Value::as_str))
            .unwrap_or("same-node")
            .to_string();
        return Some(ResidentContinuity::NativeSameNode {
            scope,
            resident_session_id: resident_session_id.to_string(),
            native_session_id: sid.to_string(),
            source_node_id: source_node,
        });
    }
    let Some(prev) = previous else {
        return Some(ResidentContinuity::Fresh {
            scope,
            resident_session_id: resident_session_id.to_string(),
        });
    };
    let prev_node = prev
        .get("node_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let prev_engine = prev
        .pointer("/inputs/engine")
        .and_then(Value::as_str)
        .map(str::to_string);
    let prev_model = prev
        .pointer("/inputs/model")
        .and_then(Value::as_str)
        .map(str::to_string);
    let node_list = nodes.as_array();
    let reason = if prev_engine.as_deref() != Some(remote.engine.as_str())
        || prev_model.as_deref() != remote.model.as_deref()
    {
        PortableReason::EngineOrModelChanged {}
    } else if node_list.is_some_and(|list| list.len() > 1) {
        PortableReason::MultiNodePool {}
    } else if node_list.is_some_and(|list| {
        list.first()
            .and_then(|n| n.get("node_id").and_then(Value::as_str))
            != prev_node.as_deref()
    }) {
        PortableReason::NodeChanged {}
    } else {
        PortableReason::MissingNativeSnapshot {}
    };
    Some(ResidentContinuity::PortableCrossNode {
        scope,
        resident_session_id: resident_session_id.to_string(),
        previous_node_id: prev_node,
        previous_engine: prev_engine,
        previous_model: prev_model,
        reason,
    })
}

/// Format a compact continuity preamble for the resident's portable brief.
pub(crate) fn format_continuity_note(continuity: &ResidentContinuity) -> Option<String> {
    match continuity {
        ResidentContinuity::Fresh { .. } => None,
        ResidentContinuity::NativeSameNode {
            scope,
            resident_session_id,
            native_session_id,
            source_node_id,
        } => Some(format!(
            "Resident Session Continuity (same-node native resume)\n\
             - logical_session: {resident_session_id}\n\
             - scope: {scope}\n\
             - native_session_id: {native_session_id} (node {source_node_id})"
        )),
        ResidentContinuity::PortableCrossNode {
            scope,
            resident_session_id,
            previous_node_id,
            previous_engine,
            previous_model,
            reason,
        } => {
            let prev_node = previous_node_id.as_deref().unwrap_or("unknown");
            let prev_engine = previous_engine.as_deref().unwrap_or("unknown");
            let prev_model = previous_model.as_deref().unwrap_or("default");
            let reason_tag = match reason {
                PortableReason::MultiNodePool {} => "multi_node_pool",
                PortableReason::NodeChanged {} => "node_changed",
                PortableReason::EngineOrModelChanged {} => "engine_or_model_changed",
                PortableReason::MissingNativeSnapshot {} => "missing_native_snapshot",
            };
            Some(format!(
                "Resident Session Continuity (portable cross-node resume)\n\
                 - logical_session: {resident_session_id}\n\
                 - scope: {scope}\n\
                 - previous_run: node={prev_node} engine={prev_engine} model={prev_model} reason={reason_tag}\n\
                 - memory_source: continue seamlessly from `.spawn/context/` memory, prior accepted reports, and repository HEAD."
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn test_remote(engine: &str, model: Option<&str>) -> Remote {
        Remote {
            task: 42,
            engine: engine.to_string(),
            model: model.map(str::to_string),
            execution_profile: None,
            attended_on: None,
            timeout_s: 3600,
        }
    }

    #[test]
    fn resolves_native_same_node_vs_portable_cross_node_and_cross_engine() {
        let r_claude = test_remote("claude", Some("seed-dev"));
        let prev = json!({
            "node_id": "node-n252",
            "inputs": { "engine": "claude", "model": "seed-dev" }
        });

        // Non-resident workers get None.
        assert!(
            resolve_continuity(
                7,
                "agent_worker_objective_1",
                "session_w",
                &r_claude,
                &json!([]),
                None,
                Some(&prev)
            )
            .is_none()
        );

        // Fresh resident with no prior job.
        assert_eq!(
            resolve_continuity(
                7,
                "agent_resident_pa",
                "session_resident_pa",
                &r_claude,
                &json!([]),
                None,
                None
            ),
            Some(ResidentContinuity::Fresh {
                scope: "mission:7/res:agent_resident_pa".into(),
                resident_session_id: "session_resident_pa".into(),
            })
        );

        // Same-node native resume when native_resume carries session_id.
        let native = json!({ "scope": "mission:7/res:agent_resident_pa", "session_id": "sid-1" });
        let same = resolve_continuity(
            7,
            "agent_resident_pa",
            "session_resident_pa",
            &r_claude,
            &json!([{"node_id": "node-n252", "capable": true}]),
            Some(&native),
            Some(&prev),
        )
        .expect("same-node continuity");
        assert!(matches!(same, ResidentContinuity::NativeSameNode { .. }));
        assert!(format_continuity_note(&same).unwrap().contains("sid-1"));

        // Multi-node pool preserves portable cross-node continuity instead of dropping history.
        let multi = resolve_continuity(
            7,
            "agent_resident_pa",
            "session_resident_pa",
            &r_claude,
            &json!([{"node_id": "node-n252", "capable": true}, {"node_id": "node-n199", "capable": true}]),
            None,
            Some(&prev),
        )
        .expect("multi-node portable continuity");
        assert_eq!(
            multi,
            ResidentContinuity::PortableCrossNode {
                scope: "mission:7/res:agent_resident_pa".into(),
                resident_session_id: "session_resident_pa".into(),
                previous_node_id: Some("node-n252".into()),
                previous_engine: Some("claude".into()),
                previous_model: Some("seed-dev".into()),
                reason: PortableReason::MultiNodePool {},
            }
        );
        let note = format_continuity_note(&multi).expect("portable note");
        assert!(note.contains("session_resident_pa"));
        assert!(note.contains("multi_node_pool"));

        // Cross-engine handoff (claude -> agy) preserves portable continuity.
        let r_agy = test_remote("agy", Some("gemini-pro-orchestrator-neon"));
        let cross = resolve_continuity(
            7,
            "agent_resident_pa",
            "session_resident_pa",
            &r_agy,
            &json!([{"node_id": "node-n199", "capable": true}]),
            None,
            Some(&prev),
        )
        .expect("cross-engine continuity");
        assert!(matches!(
            cross,
            ResidentContinuity::PortableCrossNode {
                reason: PortableReason::EngineOrModelChanged {},
                ..
            }
        ));
    }
}
