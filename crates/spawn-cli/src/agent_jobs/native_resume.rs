//! `native_resume` payload for unattended resident remote deliveries.

use serde_json::{Value, json};
use spawn_core::node_proto::grant::{NATIVE_RESUME_CLAUDE, NATIVE_RESUME_VERSION};
use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;

use super::{DEFAULT_ENGINE, Remote};

const DEFAULT_CELL: &str = "c0";

pub(crate) fn resident_native_resume(
    store: &PostgresStore,
    task: i64,
    mission: i64,
    agent: &str,
    repo: &str,
    remote: &Remote,
    labels: &[String],
) -> Result<Option<Value>, StoreError> {
    if !eligible(agent, remote) {
        return Ok(None);
    }
    let nodes = store.native_resume_nodes(
        DEFAULT_CELL,
        &spawn_core::node_proto::agent::engine_pool(&remote.engine),
        labels,
        NATIVE_RESUME_CLAUDE,
        NATIVE_RESUME_VERSION,
    )?;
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

fn eligible(agent: &str, remote: &Remote) -> bool {
    remote.attended_on.is_none()
        && remote.engine == DEFAULT_ENGINE
        && agent.starts_with("agent_resident_")
}

pub(crate) fn native_resume_input(
    mission: i64,
    agent: &str,
    repo: &str,
    remote: &Remote,
    nodes: &Value,
    previous: Option<&Value>,
) -> Option<Value> {
    if !eligible(agent, remote) {
        return None;
    }
    let nodes = nodes.as_array()?;
    if nodes.is_empty() || nodes.iter().any(|n| n["capable"] != json!(true)) {
        return None;
    }
    let scope = format!("mission:{mission}/res:{agent}");
    if scope.len() > 128
        || !scope
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:/-".contains(c))
    {
        return None;
    }
    let mut input = json!({ "scope": scope });
    if nodes.len() != 1 {
        return Some(input);
    }
    if let Some(binding) = previous
        .filter(|p| p["node_id"] == nodes[0]["node_id"])
        .and_then(|p| resume_binding(p, &scope, repo, remote))
    {
        input = binding;
        input["scope"] = json!(scope);
    }
    Some(input)
}

fn resume_binding(previous: &Value, scope: &str, repo: &str, remote: &Remote) -> Option<Value> {
    let r = &previous["result"];
    let clean = r["exit_code"] == json!(0)
        && r["timed_out"] == json!(false)
        && r["signal"].is_null()
        && r["self_fenced"] != json!(true)
        && matches!(&r["wrapper_error"], Value::Null | Value::String(_) if r["wrapper_error"].as_str().is_none_or(str::is_empty));
    if !clean {
        return None;
    }
    let s = &r["native_session"];
    let model = remote.model.as_deref();
    if s["engine"] != json!("claude")
        || s["scope"].as_str() != Some(scope)
        || s["model"].as_str() != model
        || previous["inputs"]["model"].as_str() != model
        || previous["inputs"]["workspace"]["repo"].as_str() != Some(repo)
    {
        return None;
    }
    let session_id = s["session_id"].as_str().filter(|id| {
        id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id.len() <= 128
            && !id.contains("..")
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    })?;
    let digest = s["content_sha256"].as_str().filter(|d| {
        d.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    })?;
    Some(json!({
        "session_id": session_id,
        "content_sha256": digest,
        "source_job_id": s["job_id"].as_str()?,
        "source_lease_epoch": s["lease_epoch"].as_u64()?,
    }))
}
