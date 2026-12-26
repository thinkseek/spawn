//! Typed `/ipc/v1/node/*` bridges backing Go `spawn-node-gw` over UDS.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use spawn_cas::{Digest, Store, is_valid_name};
use spawn_core::node_proto::Limit;
use spawn_core::node_proto::agent_events::{
    NodeAgentEventEntry, ledger_payload, validate_node_local_terminal,
};
use spawn_core::node_proto::codec::{is_lower_hex, unhex};
use spawn_node_proto::usage_buckets::{NodeUsageBucket, NodeUsagePush};
use spawn_postgres::NodeEnroll;

use super::http::{IpcRequest, IpcResponse};
use super::{IpcState, PoolError, with_read, with_write};

static PIN_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeKeyReq {
    node_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeEnrollReq {
    token_sha256_hex: String,
    pubkey_b64: String,
    boot_id: String,
    spec_sha256: String,
    spec: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeBeatReq {
    node_id: String,
    boot_id: String,
    seq: i64,
    beat: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeSpecReq {
    node_id: String,
    boot_id: String,
    spec_sha256: String,
    spec: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeResultReq {
    node_id: String,
    job_id: String,
    lease_epoch: i64,
    result: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeAgentEventsReq {
    node_id: String,
    boot_id: String,
    terminal: String,
    events: Vec<NodeAgentEventEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeUsageReq {
    node_id: String,
    boot_id: String,
    buckets: Vec<NodeUsageBucket>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeCasReq {
    action: String,
    digest: String,
    #[serde(default = "default_cas_namespace")]
    namespace: String,
    #[serde(default = "default_pin_owner")]
    owner: String,
    #[serde(default, rename = "ref")]
    pin_ref: Option<String>,
}

fn default_cas_namespace() -> String {
    "artifacts".to_string()
}

fn default_pin_owner() -> String {
    "node-gw".to_string()
}

fn err_json(status: u16, code: &str, msg: impl Into<String>) -> IpcResponse {
    IpcResponse::json(status, &json!({ "error": msg.into(), "code": code }))
}

fn status_err_json((status, msg): (u16, String)) -> IpcResponse {
    err_json(status, if status == 503 { "busy" } else { "internal" }, msg)
}

fn bad_req(msg: impl Into<String>) -> IpcResponse {
    err_json(400, "bad_request", msg)
}

fn internal_err(msg: impl Into<String>) -> IpcResponse {
    err_json(500, "internal", msg)
}

fn parse_body<T: DeserializeOwned>(body: &[u8], route: &str) -> Result<T, IpcResponse> {
    serde_json::from_slice(body).map_err(|e| bad_req(format!("bad {route} body: {e}")))
}

fn decode_hex32(text: &str, field: &str) -> Result<[u8; 32], IpcResponse> {
    let bytes =
        unhex(text, 64).ok_or_else(|| bad_req(format!("{field} must be 64 lowercase hex")))?;
    bytes
        .try_into()
        .map_err(|_| bad_req(format!("{field} length mismatch")))
}

fn decode_pubkey32(text: &str) -> Result<[u8; 32], IpcResponse> {
    let trimmed = text.trim();
    let decoded = STANDARD
        .decode(trimmed)
        .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed))
        .map_err(|_| bad_req("pubkey_b64 is invalid base64"))?;
    decoded
        .try_into()
        .map_err(|_| bad_req("pubkey_b64 must decode to 32 bytes"))
}

pub(super) fn handle_node_route(pattern: &str, req: &IpcRequest, state: &IpcState) -> IpcResponse {
    match pattern {
        "/ipc/v1/node/key" => handle_node_key(&req.body, state),
        "/ipc/v1/node/enroll" => handle_node_enroll(&req.body, state),
        "/ipc/v1/node/beat" => handle_node_beat(&req.body, state),
        "/ipc/v1/node/spec" => handle_node_spec(&req.body, state),
        "/ipc/v1/node/result" => handle_node_result(&req.body, state),
        "/ipc/v1/node/agent-events" => handle_node_agent_events(&req.body, state),
        "/ipc/v1/node/usage" => handle_node_usage(&req.body, state),
        "/ipc/v1/node/cas" => state
            .pools
            .node_pool()
            .acquire()
            .map_err(|e| status_err_json(PoolError::status_and_message(e)))
            .and_then(|_slot| handle_node_cas(&req.body, &state.cas_root)),
        _ => Err(err_json(404, "not_found", "unknown node IPC route")),
    }
    .unwrap_or_else(|r| r)
}

fn handle_node_key(body: &[u8], state: &IpcState) -> Result<IpcResponse, IpcResponse> {
    let parsed: NodeKeyReq = parse_body(body, "node/key")?;
    if !is_lower_hex(&parsed.node_id, 64) {
        return Err(bad_req("node_id must be 64 lowercase hex"));
    }
    let probed = with_read(state.pools.node_pool(), |gw_conn| {
        let mut out: Option<Value> = None;
        gw_conn.node_gw_spec(
            &parsed.node_id,
            "00000000000000000000000000000000",
            "probe-only",
            &json!({}),
            |ans| {
                out = Some(ans.clone());
                false
            },
        )?;
        Ok(out)
    })
    .map_err(status_err_json)?;
    let ans = probed
        .filter(|a| a["error"] != "unknown_node")
        .ok_or_else(|| err_json(404, "unknown_node", "unknown node"))?;
    let pubkey_b64 = ans["pubkey"]
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| err_json(404, "unknown_node", "node has no enrolled public key"))?;
    let boot_id = with_read(&state.pools.reader, spawn_postgres::PostgresStore::nodes_v1)
        .ok()
        .and_then(|nodes| {
            nodes
                .into_iter()
                .find(|n| n.node_id.as_deref() == Some(&parsed.node_id))
                .and_then(|n| n.boot_id)
        });
    Ok(IpcResponse::json(
        200,
        &json!({
            "node_id": parsed.node_id,
            "pubkey_b64": pubkey_b64,
            "boot_id": boot_id,
            "revoked": ans["error"] == "revoked",
        }),
    ))
}

fn valid_node_boot(node_id: &str, boot_id: &str) -> bool {
    is_lower_hex(node_id, 64) && is_lower_hex(boot_id, 32)
}

fn handle_node_enroll(body: &[u8], state: &IpcState) -> Result<IpcResponse, IpcResponse> {
    let parsed: NodeEnrollReq = parse_body(body, "node/enroll")?;
    let token_sha256 = decode_hex32(&parsed.token_sha256_hex, "token_sha256_hex")?;
    let pubkey = decode_pubkey32(&parsed.pubkey_b64)?;
    if !is_lower_hex(&parsed.boot_id, 32) || !is_lower_hex(&parsed.spec_sha256, 64) {
        return Err(bad_req("invalid boot_id or spec_sha256"));
    }
    let call = NodeEnroll {
        token_sha256: &token_sha256,
        pubkey: &pubkey,
        boot_id: &parsed.boot_id,
        spec_sha256: &parsed.spec_sha256,
        spec: &parsed.spec,
    };
    let committed = with_write(state.pools.node_pool(), |gw| {
        gw.node_gw_enroll(&call, |ans| ans["ok"] == true)
    })
    .map_err(status_err_json)?;
    Ok(IpcResponse::json(200, &committed.answer))
}

fn handle_node_beat(body: &[u8], state: &IpcState) -> Result<IpcResponse, IpcResponse> {
    let parsed: NodeBeatReq = parse_body(body, "node/beat")?;
    if !valid_node_boot(&parsed.node_id, &parsed.boot_id) || parsed.seq < 1 {
        return Err(bad_req("invalid node_id, boot_id, or seq"));
    }
    let committed = with_write(state.pools.node_pool(), |gw| {
        gw.node_gw_beat(
            &parsed.node_id,
            &parsed.boot_id,
            parsed.seq,
            &parsed.beat,
            |ans| ans["ok"] == true,
        )
    })
    .map_err(status_err_json)?;
    if committed.committed
        && committed.answer["ok"] == true
        && let Some(name) = committed.answer["name"].as_str()
    {
        let at_ms = committed.answer["server_time_ms"]
            .as_i64()
            .unwrap_or_else(crate::verify::now_ms);
        crate::serve::hardware::record_v1_beat(name, &parsed.beat, at_ms);
    }
    Ok(IpcResponse::json(200, &committed.answer))
}

fn handle_node_spec(body: &[u8], state: &IpcState) -> Result<IpcResponse, IpcResponse> {
    let parsed: NodeSpecReq = parse_body(body, "node/spec")?;
    if !valid_node_boot(&parsed.node_id, &parsed.boot_id) || !is_lower_hex(&parsed.spec_sha256, 64)
    {
        return Err(bad_req("invalid node_id, boot_id, or spec_sha256"));
    }
    let committed = with_write(state.pools.node_pool(), |gw| {
        gw.node_gw_spec(
            &parsed.node_id,
            &parsed.boot_id,
            &parsed.spec_sha256,
            &parsed.spec,
            |ans| ans["ok"] == true,
        )
    })
    .map_err(status_err_json)?;
    Ok(IpcResponse::json(200, &committed.answer))
}

fn handle_node_result(body: &[u8], state: &IpcState) -> Result<IpcResponse, IpcResponse> {
    let parsed: NodeResultReq = parse_body(body, "node/result")?;
    if !is_lower_hex(&parsed.node_id, 64) || parsed.job_id.is_empty() || parsed.lease_epoch < 1 {
        return Err(bad_req("invalid node_id, job_id, or lease_epoch"));
    }
    let c = with_write(state.pools.node_pool(), |gw| {
        gw.node_gw_result(
            &parsed.node_id,
            &parsed.job_id,
            parsed.lease_epoch,
            &parsed.result,
            |done| *done,
        )
    })
    .map_err(status_err_json)?;
    Ok(IpcResponse::json(
        200,
        &json!({ "ok": c.answer, "committed": c.committed, "lease_fenced": !c.answer }),
    ))
}

fn handle_node_agent_events(body: &[u8], state: &IpcState) -> Result<IpcResponse, IpcResponse> {
    let limit = Limit::AgentEvents.bytes();
    if body.len() > limit {
        return Err(err_json(
            413,
            "payload_too_large",
            format!("node/agent-events body exceeds {limit} bytes"),
        ));
    }
    let parsed: NodeAgentEventsReq = parse_body(body, "node/agent-events")?;
    if !valid_node_boot(&parsed.node_id, &parsed.boot_id)
        || validate_node_local_terminal(&parsed.terminal).is_err()
    {
        return Err(bad_req("invalid node_id, boot_id, or local terminal"));
    }
    let payload =
        ledger_payload(&parsed.events).map_err(|e| bad_req(format!("node/agent-events: {e}")))?;
    let committed = with_write(state.pools.node_pool(), |gw| {
        gw.node_gw_agent_events(
            &parsed.node_id,
            &parsed.boot_id,
            &parsed.terminal,
            &payload,
            |ans| ans["ok"] == true,
        )
    })
    .map_err(status_err_json)?;
    Ok(IpcResponse::json(200, &committed.answer))
}

fn handle_node_usage(body: &[u8], state: &IpcState) -> Result<IpcResponse, IpcResponse> {
    let limit = Limit::AgentEvents.bytes();
    if body.len() > limit {
        return Err(err_json(
            413,
            "payload_too_large",
            format!("node/usage body exceeds {limit} bytes"),
        ));
    }
    let parsed: NodeUsageReq = parse_body(body, "node/usage")?;
    if !valid_node_boot(&parsed.node_id, &parsed.boot_id) {
        return Err(bad_req("invalid node_id or boot_id"));
    }
    NodeUsagePush::validate_buckets(&parsed.buckets)
        .map_err(|e| bad_req(format!("node/usage: {e}")))?;
    let rows = serde_json::to_value(&parsed.buckets)
        .map_err(|e| bad_req(format!("node/usage encode: {e}")))?;
    let prices = json!({});
    let committed = with_write(state.pools.node_pool(), |gw| {
        gw.node_gw_usage(&parsed.node_id, &parsed.boot_id, &rows, &prices, |ans| {
            ans["ok"] == true
        })
    })
    .map_err(status_err_json)?;
    Ok(IpcResponse::json(200, &committed.answer))
}

enum CasLock {
    Shared { _lock: spawn_cas::GcSharedLock },
    Exclusive { _lock: spawn_cas::GcLock },
}

fn handle_node_cas(body: &[u8], cas_root: &Path) -> Result<IpcResponse, IpcResponse> {
    let parsed: NodeCasReq = parse_body(body, "node/cas")?;
    let action = parsed.action.as_str();
    if !matches!(action, "stat" | "pin" | "register") {
        return Err(bad_req("action must be stat, pin, or register"));
    }
    let digest = Digest::parse(&parsed.digest).map_err(|e| bad_req(e.to_string()))?;
    if !is_valid_name(&parsed.namespace) || !is_valid_name(&parsed.owner) {
        return Err(bad_req("invalid CAS namespace or owner"));
    }
    if parsed.pin_ref.as_deref().is_some_and(|n| !is_valid_name(n)) {
        return Err(bad_req("invalid pin ref name"));
    }
    let store = Store::open(cas_root).map_err(|e| internal_err(format!("open CAS store: {e}")))?;
    let _guard = if action == "stat" {
        store.lock_gc_shared().map(|l| CasLock::Shared { _lock: l })
    } else {
        store.lock_gc().map(|l| CasLock::Exclusive { _lock: l })
    }
    .map_err(|_| internal_err("failed to acquire CAS lock"))?;
    let size_bytes = match store.open_object(&digest) {
        Ok(file) => file
            .metadata()
            .map_err(|e| internal_err(format!("stat CAS object: {e}")))?
            .len(),
        Err(err) if err.is_not_found() => {
            return Ok(IpcResponse::json(
                200,
                &json!({ "status": "missing", "digest": digest.to_string() }),
            ));
        }
        Err(e) => return Err(bad_req(format!("invalid CAS object: {e}"))),
    };
    if action != "stat" {
        store
            .touch(&parsed.namespace, &digest)
            .map_err(|e| internal_err(format!("touch CAS object: {e}")))?;
        if let Some(pin_name) = parsed.pin_ref.as_deref() {
            write_pin_locked(cas_root, &parsed.owner, pin_name, &digest)
                .map_err(|e| internal_err(format!("pin CAS object: {e}")))?;
        }
    }
    Ok(IpcResponse::json(
        200,
        &json!({ "status": "ok", "digest": digest.to_string(), "size_bytes": size_bytes }),
    ))
}

fn write_pin_locked(
    cas_root: &Path,
    owner: &str,
    name: &str,
    digest: &Digest,
) -> std::io::Result<()> {
    let dir = cas_root.join("pins").join(owner);
    fs::create_dir_all(&dir)?;
    let seq = PIN_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".pin-{}-{seq}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let res = file
        .write_all(format!("{digest}\n").as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, dir.join(name))
}
