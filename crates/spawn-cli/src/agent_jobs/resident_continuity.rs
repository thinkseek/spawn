//! Cross-node portable session continuity for per-mission Project Residents.

use serde::Serialize;
use serde_json::Value;

use super::Remote;

/// Closed ADT describing how a Project Resident's logical session continues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum ResidentContinuity {
    NativeSameNode {
        scope: String,
        resident_session_id: String,
        native_session_id: String,
        source_node_id: String,
    },
    PortableCrossNode {
        scope: String,
        resident_session_id: String,
        previous_node_id: Option<String>,
        previous_engine: Option<String>,
        previous_model: Option<String>,
        reason: PortableReason,
    },
    Fresh {
        scope: String,
        resident_session_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PortableReason {
    MultiNodePool {},
    NodeChanged {},
    EngineOrModelChanged {},
    MissingNativeSnapshot {},
}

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
    if let Some(sid) = native_resume.and_then(|n| n.get("session_id").and_then(Value::as_str)) {
        let source_node_id = previous
            .and_then(|p| p.get("node_id").and_then(Value::as_str))
            .unwrap_or("same-node")
            .to_string();
        return Some(ResidentContinuity::NativeSameNode {
            scope,
            resident_session_id: resident_session_id.to_string(),
            native_session_id: sid.to_string(),
            source_node_id,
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
    let list = nodes.as_array();
    let reason = if prev_engine.as_deref() != Some(remote.engine.as_str())
        || prev_model.as_deref() != remote.model.as_deref()
    {
        PortableReason::EngineOrModelChanged {}
    } else if list.is_some_and(|n| n.len() > 1) {
        PortableReason::MultiNodePool {}
    } else if list.is_some_and(|n| {
        n.first()
            .and_then(|x| x.get("node_id").and_then(Value::as_str))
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
             - logical_session: {resident_session_id}\n- scope: {scope}\n\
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
            let reason_tag = match reason {
                PortableReason::MultiNodePool {} => "multi_node_pool",
                PortableReason::NodeChanged {} => "node_changed",
                PortableReason::EngineOrModelChanged {} => "engine_or_model_changed",
                PortableReason::MissingNativeSnapshot {} => "missing_native_snapshot",
            };
            Some(format!(
                "Resident Session Continuity (portable cross-node resume)\n\
                 - logical_session: {resident_session_id}\n- scope: {scope}\n\
                 - previous_run: node={} engine={} model={} reason={reason_tag}\n\
                 - memory_source: continue from `.spawn/context/` memory, prior accepted reports, and HEAD.",
                previous_node_id.as_deref().unwrap_or("unknown"),
                previous_engine.as_deref().unwrap_or("unknown"),
                previous_model.as_deref().unwrap_or("default"),
            ))
        }
    }
}
