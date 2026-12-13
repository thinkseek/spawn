//! The `native_resume` an unattended resident's remote delivery carries
//! (spawn-node `NativeResumeSpec`, capability `native-resume-claude`): the
//! stable scope of its mission, and the previous clean session when the one
//! node that could take the job is the node that captured it.
//!
//! A delivery is queued before any node takes it (`spawn_node_gw_beat`
//! places it), so the control plane reads the nodes that *could* take it and
//! sends nothing at all unless every one of them declares the capability: a
//! node refuses inputs it does not know. A binding is sent only when exactly
//! one such node exists — then every placement candidate lands where the
//! node's own session cache is.

use serde_json::{Value, json};
use spawn_core::node_proto::grant::{NATIVE_RESUME_CLAUDE, NATIVE_RESUME_VERSION};
use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;

use super::{DEFAULT_ENGINE, Remote};

/// The cell a task's remote delivery queues in: `job_spec` names none, and
/// the ledger's default cell is `c0`.
const DEFAULT_CELL: &str = "c0";

/// The `native_resume` task `task`'s unattended resident delivery carries, if
/// any: read from the nodes that could take the job and the resident's
/// previous job ([`native_resume_input`]).
pub(crate) fn resident_native_resume(
    store: &PostgresStore,
    task: i64,
    mission: i64,
    agent: &str,
    repo: &str,
    remote: &Remote,
    labels: &[String],
) -> Result<Option<Value>, StoreError> {
    if !native_resume_eligible(agent, remote) {
        return Ok(None);
    }
    let nodes = store.native_resume_nodes(
        DEFAULT_CELL,
        &spawn_core::node_proto::agent::engine_pool(&remote.engine),
        labels,
        NATIVE_RESUME_CLAUDE,
        NATIVE_RESUME_VERSION,
    )?;
    // Only one possible node can prove the job lands where the session is.
    let previous = match nodes.as_array().map(Vec::len) {
        Some(1) => store.resident_native_job(task, agent)?,
        _ => None,
    };
    Ok(native_resume_input(
        mission,
        agent,
        repo,
        remote,
        &nodes,
        previous.as_ref(),
    ))
}

/// Whether a delivery may carry `native_resume` at all: an unattended
/// `claude` job of a resident agent (a temp agent has no history to keep).
fn native_resume_eligible(agent: &str, remote: &Remote) -> bool {
    remote.attended_on.is_none()
        && remote.engine == DEFAULT_ENGINE
        && agent.starts_with("agent_resident_")
}

/// The stable topic a resident's sessions belong to: its mission's, per
/// resident, in the node's scope grammar (`^[A-Za-z0-9._:/-]{1,128}$`).
fn native_resume_scope(mission: i64, agent: &str) -> Option<String> {
    let scope = format!("mission:{mission}/res:{agent}");
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._:/-".contains(c);
    (scope.len() <= 128 && scope.chars().all(allowed)).then_some(scope)
}

/// The `native_resume` `remote`'s delivery carries, given the nodes that
/// could take the job (`[{node_id, capable}]`) and the resident's previous
/// job: `scope` alone, or with the previous session's binding when the
/// session came from the one node that can take the job again and the
/// candidate matches it. None when no possible node declares the
/// capability (a node refuses the inputs it does not know) or the job is
/// not one this applies to.
pub(crate) fn native_resume_input(
    mission: i64,
    agent: &str,
    repo: &str,
    remote: &Remote,
    nodes: &Value,
    previous: Option<&Value>,
) -> Option<Value> {
    if !native_resume_eligible(agent, remote) {
        return None;
    }
    let nodes = nodes.as_array()?;
    if nodes.is_empty() || nodes.iter().any(|node| node["capable"] != json!(true)) {
        return None;
    }
    let scope = native_resume_scope(mission, agent)?;
    let mut input = json!({ "scope": scope });
    if nodes.len() != 1 {
        return Some(input);
    }
    let Some(previous) = previous else {
        return Some(input);
    };
    if previous["node_id"] != nodes[0]["node_id"] {
        return Some(input);
    }
    if let Some(binding) = resume_binding(previous, &scope, repo, remote) {
        input = binding;
        input["scope"] = json!(scope);
    }
    Some(input)
}

/// The binding that restores the session `previous`'s job captured: its
/// node's candidate, when that job ended cleanly and the candidate is this
/// resident's, on this repository, model and scope. A candidate the node's
/// own `NativeResumeSpec` rules would refuse is no candidate: the delivery
/// falls back to the scope alone instead of failing to queue.
fn resume_binding(previous: &Value, scope: &str, repo: &str, remote: &Remote) -> Option<Value> {
    let result = &previous["result"];
    let clean = result["exit_code"] == json!(0)
        && result["timed_out"] == json!(false)
        && result["signal"].is_null()
        && result["self_fenced"] != json!(true)
        && match &result["wrapper_error"] {
            Value::Null => true,
            Value::String(error) => error.is_empty(),
            _ => false,
        };
    if !clean {
        return None;
    }
    let session = &result["native_session"];
    let model = remote.model.as_deref();
    if session["engine"] != json!("claude")
        || session["scope"].as_str() != Some(scope)
        || session["model"].as_str() != model
        || previous["inputs"]["model"].as_str() != model
        || previous["inputs"]["workspace"]["repo"].as_str() != Some(repo)
    {
        return None;
    }
    let session_id = session["session_id"].as_str().filter(|id| {
        id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id.len() <= 128
            && !id.contains("..")
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    })?;
    let digest = session["content_sha256"].as_str().filter(|digest| {
        digest.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        })
    })?;
    Some(json!({
        "session_id": session_id,
        "content_sha256": digest,
        "source_job_id": session["job_id"].as_str()?,
        "source_lease_epoch": session["lease_epoch"].as_u64()?,
    }))
}
