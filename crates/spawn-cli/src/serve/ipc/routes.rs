//! Static route table, PostgreSQL role enforcement, and `/ipc/v1/hello` +
//! `/api/*` handlers for `spawn-ipc-v1` (`docs/spawn-ipc-v1.md` §4).

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_core::id::{IdempotencyKey, SessionId};

use super::IpcState;
use super::PoolError;
use super::events::{latest_cursor, serve_api_sse, serve_ndjson_events};
use super::http::{IpcRequest, IpcResponse, write_response};
use super::node::handle_node_route;
use crate::serve::{self, BAD_REQUEST, MAX_INPUT_TEXT, answers, approvals, route};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PoolKind {
    Reads,
    Writes,
    Node,
    Events,
}

#[cfg(test)]
impl PoolKind {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Reads => "reads",
            Self::Writes => "writes",
            Self::Node => "node",
            Self::Events => "events",
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PgRole {
    Reader,
    Human,
    NodeGateway,
    None,
}

#[cfg(test)]
impl PgRole {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Reader => "spawn_reader",
            Self::Human => "spawn_human",
            Self::NodeGateway => "spawn_node_gateway",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IpcRoute {
    pub(super) method: &'static str,
    pub(super) pattern: &'static str,
    #[cfg(test)]
    pub(super) pool: PoolKind,
    #[cfg(test)]
    pub(super) role: PgRole,
    #[cfg(test)]
    pub(super) idempotency_required: bool,
}

pub(super) const STATIC_IPC_ROUTES: &[IpcRoute] = &[
    IpcRoute {
        method: "GET",
        pattern: "/ipc/v1/hello",
        #[cfg(test)]
        pool: PoolKind::Reads,
        #[cfg(test)]
        role: PgRole::Reader,
        #[cfg(test)]
        idempotency_required: false,
    },
    IpcRoute {
        method: "GET",
        pattern: "/ipc/v1/events",
        #[cfg(test)]
        pool: PoolKind::Events,
        #[cfg(test)]
        role: PgRole::Reader,
        #[cfg(test)]
        idempotency_required: false,
    },
    IpcRoute {
        method: "POST",
        pattern: "/ipc/v1/node/key",
        #[cfg(test)]
        pool: PoolKind::Node,
        #[cfg(test)]
        role: PgRole::NodeGateway,
        #[cfg(test)]
        idempotency_required: true,
    },
    IpcRoute {
        method: "POST",
        pattern: "/ipc/v1/node/enroll",
        #[cfg(test)]
        pool: PoolKind::Node,
        #[cfg(test)]
        role: PgRole::NodeGateway,
        #[cfg(test)]
        idempotency_required: true,
    },
    IpcRoute {
        method: "POST",
        pattern: "/ipc/v1/node/beat",
        #[cfg(test)]
        pool: PoolKind::Node,
        #[cfg(test)]
        role: PgRole::NodeGateway,
        #[cfg(test)]
        idempotency_required: true,
    },
    IpcRoute {
        method: "POST",
        pattern: "/ipc/v1/node/spec",
        #[cfg(test)]
        pool: PoolKind::Node,
        #[cfg(test)]
        role: PgRole::NodeGateway,
        #[cfg(test)]
        idempotency_required: true,
    },
    IpcRoute {
        method: "POST",
        pattern: "/ipc/v1/node/result",
        #[cfg(test)]
        pool: PoolKind::Node,
        #[cfg(test)]
        role: PgRole::NodeGateway,
        #[cfg(test)]
        idempotency_required: true,
    },
    IpcRoute {
        method: "POST",
        pattern: "/ipc/v1/node/agent-events",
        #[cfg(test)]
        pool: PoolKind::Node,
        #[cfg(test)]
        role: PgRole::NodeGateway,
        #[cfg(test)]
        idempotency_required: true,
    },
    IpcRoute {
        method: "POST",
        pattern: "/ipc/v1/node/cas",
        #[cfg(test)]
        pool: PoolKind::Node,
        #[cfg(test)]
        role: PgRole::None,
        #[cfg(test)]
        idempotency_required: true,
    },
];

#[cfg(test)]
pub(super) fn canonical_ipc_routes() -> Vec<IpcRoute> {
    let mut out = STATIC_IPC_ROUTES.to_vec();
    for &(method, pattern) in crate::serve::ROUTES {
        let (pool, role, idempotency_required) = if method == "GET" {
            (PoolKind::Reads, PgRole::Reader, false)
        } else {
            let role = if matches!(
                pattern,
                "/api/features/scan" | "/api/features/associate" | "/api/sessions/<id>/side-chat"
            ) {
                PgRole::None
            } else {
                PgRole::Human
            };
            (PoolKind::Writes, role, true)
        };
        out.push(IpcRoute {
            method,
            pattern,
            pool,
            role,
            idempotency_required,
        });
    }
    out
}

pub(super) fn handle_connection_request(
    req: &IpcRequest,
    stream: &mut UnixStream,
    state: &Arc<IpcState>,
    shutdown: &AtomicBool,
) -> std::io::Result<bool> {
    if req.path == "/ipc/v1/events" {
        if req.method != "GET" {
            let resp = IpcResponse::json(405, &json!({ "error": "method not allowed" }))
                .with_header("Allow", "GET")
                .with_close(true);
            write_response(stream, &resp)?;
            return Ok(false);
        }
        let Ok(cloned) = stream.try_clone() else {
            return Ok(false);
        };
        serve_ndjson_events(cloned, &req.query, state, shutdown);
        return Ok(false);
    }

    if req.path == "/api/stream" {
        if req.method != "GET" {
            let resp = IpcResponse::json(405, &json!({ "error": "method not allowed" }))
                .with_header("Allow", "GET")
                .with_close(true);
            write_response(stream, &resp)?;
            return Ok(false);
        }
        let Ok(cloned) = stream.try_clone() else {
            return Ok(false);
        };
        serve_api_sse(
            cloned,
            &req.query,
            req.header("last-event-id"),
            state,
            shutdown,
        );
        return Ok(false);
    }

    let resp = dispatch_buffered(req, state);
    // Read once the answer is made: a stop asked while it was made closes
    // the connection, and the answer says so.
    let close = req.close || shutdown.load(Ordering::Acquire);
    write_response(stream, &resp.with_close(close))?;
    Ok(!close)
}

fn dispatch_buffered(req: &IpcRequest, state: &IpcState) -> IpcResponse {
    if req.path == "/ipc/v1/hello" {
        if req.method != "GET" {
            return IpcResponse::json(405, &json!({ "error": "method not allowed" }))
                .with_header("Allow", "GET");
        }
        return handle_hello(state);
    }

    if let Some(static_route) = STATIC_IPC_ROUTES
        .iter()
        .find(|r| r.pattern == req.path && r.pattern.starts_with("/ipc/v1/node/"))
    {
        if req.method != static_route.method {
            return IpcResponse::json(405, &json!({ "error": "method not allowed" }))
                .with_header("Allow", static_route.method);
        }
        return handle_node_route(static_route.pattern, req, state);
    }

    if req.path == "/api/features/truth" {
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return IpcResponse::json(
                405,
                &json!({ "error": "method not allowed: this path takes GET only" }),
            )
            .with_header("Allow", "GET");
        }
        return handle_api_get("/api/features/truth", req, state);
    }

    if req.path == "/api/episodes" {
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return IpcResponse::json(
                405,
                &json!({ "error": "method not allowed: this path takes GET only" }),
            )
            .with_header("Allow", "GET");
        }
        return handle_api_get("/api/episodes", req, state);
    }

    if req.path == "/api/hardware" {
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return IpcResponse::json(
                405,
                &json!({ "error": "method not allowed: this path takes GET only" }),
            )
            .with_header("Allow", "GET");
        }
        return handle_api_get("/api/hardware", req, state);
    }

    if let Some(agent_route) = serve::parse_agent_route(&req.path) {
        return handle_agent_ipc_route(agent_route, req, state);
    }

    let Some((expected_method, pattern, values)) = route(&req.path) else {
        return IpcResponse::json(404, &json!({ "error": "not found", "code": "not_found" }));
    };
    if req.method != expected_method && !(expected_method == "GET" && req.method == "HEAD") {
        return IpcResponse::json(
            405,
            &json!({ "error": format!("method not allowed: this path takes {expected_method} only") }),
        )
        .with_header("Allow", expected_method);
    }
    let id = values.first().copied().unwrap_or_default();
    if expected_method == "POST" {
        return handle_api_post(pattern, id, req, state);
    }
    handle_api_get(pattern, req, state)
}

fn ipc_agent_principal(req: &IpcRequest) -> serve::auth_token::AuthPrincipal {
    if let Some(role) = req.header("x-spawn-role")
        && !matches!(role.trim().to_ascii_lowercase().as_str(), "owner" | "admin")
    {
        return serve::auth_token::AuthPrincipal::ReadOnlyViewer {
            expires_at_ms: i64::MAX,
        };
    }
    if req
        .header("x-spawn-viewer")
        .is_some_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "false" | "0"))
        || req
            .header("authorization")
            .is_some_and(|v| v.contains("sv1."))
    {
        return serve::auth_token::AuthPrincipal::ReadOnlyViewer {
            expires_at_ms: i64::MAX,
        };
    }
    serve::auth_token::AuthPrincipal::LocalOwner
}

fn ipc_agent_answer_response(
    req: &IpcRequest,
    res: Result<answers::Answer, (u16, String)>,
) -> IpcResponse {
    match res {
        Ok(answer) => {
            if let Some(etag) = answer.etag.as_deref()
                && answers::not_modified(req.header("if-none-match"), etag)
            {
                return IpcResponse::empty(304)
                    .with_header("ETag", etag)
                    .with_header("Cache-Control", "no-cache");
            }
            let body = if req.method == "HEAD" {
                Vec::new()
            } else {
                answer.body.into_bytes()
            };
            let mut resp =
                IpcResponse::text(answer.status, "application/json; charset=utf-8", body)
                    .with_header("Cache-Control", "no-cache");
            if let Some(etag) = answer.etag {
                resp = resp.with_header("ETag", etag);
            }
            resp
        }
        Err((status, message)) => {
            let mut resp = IpcResponse::json(status, &json!({ "error": message }));
            if req.method == "HEAD" {
                resp.body.clear();
            }
            resp
        }
    }
}

fn ipc_not_allowed(allow: &str) -> IpcResponse {
    IpcResponse::json(
        405,
        &json!({ "error": format!("method not allowed: this path takes {allow} only") }),
    )
    .with_header("Allow", allow)
}

fn ipc_result_json(res: Result<(u16, Value), (u16, String)>) -> IpcResponse {
    match res {
        Ok((status, body)) => IpcResponse::json(status, &body),
        Err((status, message)) => IpcResponse::json(status, &json!({ "error": message })),
    }
}

fn ipc_agent_queue_pools(
    state: &IpcState,
) -> Result<serve::agent_queue::QueuePools<'_>, (u16, String)> {
    match state.pools.human.as_ref() {
        Some(human) => Ok(serve::agent_queue::QueuePools {
            reader: &state.pools.reader,
            human,
        }),
        None => Err((
            503,
            "agent queue storage requires human write role pool".to_string(),
        )),
    }
}

fn ipc_queue_target<'a>(
    address: &'a spawn_core::tui::TerminalAddress,
    state: &'a IpcState,
    discovery_env: &'a spawn_host::HerdrDiscoveryEnv,
) -> serve::agent_queue::QueueHerdrTarget<'a> {
    serve::agent_queue::QueueHerdrTarget {
        address,
        agent_socket: state.agent_socket.as_deref(),
        discovery_env,
        gateway_bridge: state.gateway_bridge.as_ref(),
    }
}

fn ipc_agent_get(
    req: &IpcRequest,
    op: impl FnOnce() -> Result<serve::answers::Answer, (u16, String)>,
) -> IpcResponse {
    if !matches!(req.method.as_str(), "GET" | "HEAD") {
        return ipc_not_allowed("GET");
    }
    ipc_agent_answer_response(req, op())
}

fn ipc_agent_post(
    req: &IpcRequest,
    op: impl FnOnce() -> Result<(u16, Value), (u16, String)>,
) -> IpcResponse {
    if req.method != "POST" {
        return ipc_not_allowed("POST");
    }
    if req.body.len() > 16 * 1024 {
        return IpcResponse::json(413, &json!({ "error": "body exceeds 16384 bytes" }));
    }
    ipc_result_json(op())
}

fn handle_agent_ipc_route(
    agent_route: serve::AgentRoute,
    req: &IpcRequest,
    state: &IpcState,
) -> IpcResponse {
    let access = ipc_agent_principal(req);
    if !access.can_mutate() && !matches!(req.method.as_str(), "GET" | "HEAD") {
        return IpcResponse::json(
            403,
            &json!({ "error": serve::auth_token::READONLY_MUTATION_ERROR }),
        );
    }
    let discovery_env = crate::config::herdr_discovery_env();
    let sock = state.agent_socket.as_deref();
    let bridge = state.gateway_bridge.as_ref();
    match agent_route {
        serve::AgentRoute::InvalidAddress => IpcResponse::json(
            400,
            &json!({ "error": format!("{BAD_REQUEST}invalid agent terminal address") }),
        ),
        serve::AgentRoute::InvalidQueueId => IpcResponse::json(
            400,
            &json!({ "error": format!("{BAD_REQUEST}invalid queue item id") }),
        ),
        serve::AgentRoute::List => ipc_agent_get(req, || {
            serve::agent_list_answer_with_bridge(&req.query, &access, sock, &discovery_env, bridge)
        }),
        serve::AgentRoute::Snapshot { address } => ipc_agent_get(req, || {
            serve::agent_snapshot_answer_with_bridge(
                &address,
                &access,
                sock,
                &discovery_env,
                bridge,
            )
        }),
        serve::AgentRoute::Events { address } => ipc_agent_get(req, || {
            serve::agent_events_answer_with_bridge(
                &address,
                &req.query,
                &access,
                sock,
                &discovery_env,
                bridge,
            )
        }),
        serve::AgentRoute::EventsSync { address } => ipc_agent_post(req, || {
            ipc_agent_queue_pools(state).and_then(|pools| {
                serve::agent_queue::sync_events_bytes(
                    pools.human,
                    ipc_queue_target(&address, state, &discovery_env),
                    &req.body,
                )
            })
        }),
        serve::AgentRoute::Action { address } => ipc_agent_post(req, || {
            serve::agent_action_checked_bytes_with_bridge(
                &req.body,
                &address,
                sock,
                &discovery_env,
                bridge,
            )
        }),
        serve::AgentRoute::Queue(queue_route) => {
            handle_agent_ipc_queue_route(queue_route, req, state, &access, &discovery_env)
        }
    }
}

fn handle_agent_ipc_queue_route(
    route: serve::AgentQueueRoute,
    req: &IpcRequest,
    state: &IpcState,
    access: &serve::auth_token::AuthPrincipal,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
) -> IpcResponse {
    if !matches!(req.method.as_str(), "GET" | "HEAD") && req.body.len() > 16 * 1024 {
        return IpcResponse::json(413, &json!({ "error": "body exceeds 16384 bytes" }));
    }
    match route {
        serve::AgentQueueRoute::Collection { address } => match req.method.as_str() {
            "GET" | "HEAD" => ipc_agent_answer_response(
                req,
                serve::agent_queue::list_queue_answer(
                    &state.pools.reader,
                    ipc_queue_target(&address, state, discovery_env),
                    &req.query,
                    serve::agent_visibility(access),
                ),
            ),
            "POST" => ipc_result_json(ipc_agent_queue_pools(state).and_then(|pools| {
                serve::agent_queue::post_queue_bytes(
                    pools,
                    ipc_queue_target(&address, state, discovery_env),
                    &req.body,
                    req.idempotency_key.clone(),
                    None,
                )
            })),
            _ => ipc_not_allowed("GET, HEAD, POST"),
        },
        serve::AgentQueueRoute::Drain { address } => {
            if req.method != "POST" {
                return ipc_not_allowed("POST");
            }
            ipc_result_json(ipc_agent_queue_pools(state).and_then(|pools| {
                serve::agent_queue::drain_queue_bytes(
                    pools,
                    ipc_queue_target(&address, state, discovery_env),
                    &req.body,
                )
            }))
        }
        serve::AgentQueueRoute::Item { address, id } => {
            handle_agent_ipc_queue_item(&address, id, req, state, access, discovery_env)
        }
        serve::AgentQueueRoute::ItemPost {
            address,
            id,
            action,
        } => handle_agent_ipc_queue_item_post(&address, id, action, req, state, discovery_env),
    }
}

fn handle_agent_ipc_queue_item(
    address: &spawn_core::tui::TerminalAddress,
    id: i64,
    req: &IpcRequest,
    state: &IpcState,
    access: &serve::auth_token::AuthPrincipal,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
) -> IpcResponse {
    let target = ipc_queue_target(address, state, discovery_env);
    match req.method.as_str() {
        "GET" | "HEAD" => ipc_agent_answer_response(
            req,
            serve::agent_queue::get_queue_item_answer(
                &state.pools.reader,
                target,
                id,
                serve::agent_visibility(access),
            ),
        ),
        "PATCH" => ipc_result_json(ipc_agent_queue_pools(state).and_then(|pools| {
            serve::agent_queue::edit_queue_item_bytes(pools.human, target, id, &req.body)
        })),
        "DELETE" => ipc_result_json(ipc_agent_queue_pools(state).and_then(|pools| {
            serve::agent_queue::cancel_queue_item_bytes(pools.human, target, id)
        })),
        _ => ipc_not_allowed("GET, HEAD, PATCH, DELETE"),
    }
}

fn handle_agent_ipc_queue_item_post(
    address: &spawn_core::tui::TerminalAddress,
    id: i64,
    action: serve::AgentQueueItemPostAction,
    req: &IpcRequest,
    state: &IpcState,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
) -> IpcResponse {
    if req.method != "POST" {
        return ipc_not_allowed("POST");
    }
    let target = ipc_queue_target(address, state, discovery_env);
    ipc_result_json(ipc_agent_queue_pools(state).and_then(|pools| match action {
        serve::AgentQueueItemPostAction::Reorder => {
            serve::agent_queue::reorder_queue_item_bytes(pools.human, target, id, &req.body)
        }
        serve::AgentQueueItemPostAction::Promote => {
            serve::agent_queue::promote_queue_item_bytes(pools.human, target, id, &req.body)
        }
        serve::AgentQueueItemPostAction::Requeue => {
            serve::agent_queue::requeue_queue_item_bytes(pools.human, target, id)
        }
    }))
}

fn handle_hello(state: &IpcState) -> IpcResponse {
    let (latest_id, _) = match super::with_read(&state.pools.reader, latest_cursor) {
        Ok(cur) => cur,
        Err((status, msg)) => return IpcResponse::json(status, &json!({ "error": msg })),
    };
    IpcResponse::json(
        200,
        &json!({
            "proto": "spawn-ipc-v1",
            "build": spawn_core::server_error::compiled_build_version_or(env!("CARGO_PKG_VERSION")),
            "schema": 1,
            "epoch": state.epoch,
            "latest_id": latest_id,
        }),
    )
    .with_header("Cache-Control", "no-store")
}

fn handle_api_get(_pattern: &str, req: &IpcRequest, state: &IpcState) -> IpcResponse {
    let cache_control = req.header("cache-control").map(str::to_string);
    let if_none_match = req.header("if-none-match").map(str::to_string);

    if req.path == "/api/features/coverage" && serve::mission_query(&req.query).is_some() {
        let (status, value) = serve::run_with_reader_pool_status(
            &state.pools.reader,
            true,
            || serve::feature_coverage_for_query(&req.query),
            |(st, _)| *st == 500,
            |err| {
                let (st, msg) = err.status_and_message();
                (st, json!({ "error": msg }))
            },
        );
        let mut resp = IpcResponse::json(status, &value).with_header("Cache-Control", "no-cache");
        if req.method == "HEAD" {
            resp.body.clear();
        }
        return resp;
    }

    let accepted = answers::accepted_age(cache_control.as_deref());

    // Shared whole-response boards coalesce same-query loads in
    // `ANSWERS` (generation-ordered publication, see answers.rs); the
    // non-shared routes keep the upfront reader lease. Both paths are
    // extracted so this handler stays a thin response/ETag adapter.
    let answer = if answers::shared(&req.path) {
        shared_api_answer(req, state, accepted)
    } else {
        direct_api_answer(req, state, accepted)
    };

    if let Some(etag) = answer.etag.as_deref()
        && answers::not_modified(if_none_match.as_deref(), etag)
    {
        return IpcResponse::empty(304)
            .with_header("ETag", etag)
            .with_header("Cache-Control", "no-cache");
    }

    let body = if req.method == "HEAD" {
        Vec::new()
    } else {
        answer.body.into_bytes()
    };
    let mut resp = IpcResponse::text(answer.status, "application/json; charset=utf-8", body)
        .with_header("Cache-Control", "no-cache");
    if let Some(etag) = answer.etag {
        resp = resp.with_header("ETag", etag);
    }
    resp
}

/// A shared whole-response board over IPC ([`serve::shared_answer`]):
/// same-query loads coalesce in `ANSWERS` with monotonic generation
/// publication and watermark revalidation (see answers.rs), and the reader
/// lease is acquired INSIDE the leader's computation, exactly as the TCP
/// path does. Requests parked waiting for a coalesced answer hold no
/// reader-pool slot, so a burst of same-key IPC reads cannot exhaust the
/// reader pool while one load runs.
fn shared_api_answer(
    req: &IpcRequest,
    state: &IpcState,
    accepted: std::time::Duration,
) -> answers::Answer {
    serve::shared_answer(
        &req.path,
        &req.query,
        accepted,
        Some(&state.pools.reader),
        None,
    )
    .as_ref()
    .clone()
}

/// A non-shared IPC GET route: the reader lease is taken up front (the
/// historical pooling behavior for per-request endpoints such as truth,
/// episodes and hardware).
fn direct_api_answer(
    req: &IpcRequest,
    state: &IpcState,
    accepted: std::time::Duration,
) -> answers::Answer {
    serve::run_with_reader_pool_status(
        &state.pools.reader,
        true,
        || {
            if req.path == "/api/features/truth" {
                serve::feature_map::feature_truth_answer(&req.query)
            } else if req.path == "/api/episodes" {
                serve::episodes_answer(&req.query)
            } else if req.path == "/api/hardware" {
                serve::hardware::hardware_answer(&req.query)
            } else {
                let freshness = serve::Freshness::of(accepted);
                let Some(read) = serve::reader(&req.path, &req.query, freshness) else {
                    return answers::Answer::new(
                        404,
                        json!({ "error": "not found" }).to_string(),
                        None,
                    );
                };
                let compute = || answers::answer(&req.path, read(), BAD_REQUEST);
                std::sync::Arc::new(compute()).as_ref().clone()
            }
        },
        |ans| ans.status == 500,
        |err| {
            let (status, msg) = err.status_and_message();
            answers::Answer::new(status, json!({ "error": msg }).to_string(), None)
        },
    )
}

fn handle_api_post(pattern: &str, id: &str, req: &IpcRequest, state: &IpcState) -> IpcResponse {
    if pattern == "/api/features/scan" {
        let (status, value) = serve::run_with_reader_pool_status(
            &state.pools.reader,
            false,
            || serve::feature_scan_for_query(&req.query),
            |(st, _)| *st == 500,
            |err| {
                let (st, msg) = err.status_and_message();
                (st, json!({ "error": msg }))
            },
        );
        return IpcResponse::json(status, &value);
    }
    if pattern == "/api/features/associate" {
        let (status, value) = serve::run_with_reader_pool_status(
            &state.pools.reader,
            false,
            || serve::feature_associate_for_query(&req.query, &req.body),
            |(st, _)| *st == 500,
            |err| {
                let (st, msg) = err.status_and_message();
                (st, json!({ "error": msg }))
            },
        );
        return IpcResponse::json(status, &value);
    }

    let human = state.pools.human_pool();
    let header_key = req.idempotency_key.clone();
    let result = match pattern {
        "/api/sessions/<id>/input" => {
            serve::apply_input_body(&req.body, id, header_key, true, human)
        }
        "/api/sessions/<id>/key" => serve::apply_key_body(&req.body, id, header_key, human),
        "/api/sessions/<id>/restart" => {
            serve::apply_move_body(&req.body, id, "restart", header_key, human)
        }
        "/api/sessions/<id>/reassign" => {
            serve::apply_move_body(&req.body, id, "reassign", header_key, human)
        }
        "/api/missions/<id>/resume" => {
            serve::apply_resume_body(&req.body, id, header_key, true, human)
        }
        "/api/missions/<id>/pause" => {
            serve::apply_pause_body_checked(&req.body, id, header_key.as_deref(), Ok(human))
        }
        "/api/master/message" => serve::apply_master_body(&req.body, header_key, true, human),
        "/api/approvals/<session_id>/act" => apply_approval_act(&req.body, id, header_key, state),
        "/api/automations/act" => serve::automations::apply_act_body(&req.body, human),
        "/api/tasks/<n>/checkpoints/action" => Ok(serve::checkpoints::apply_action_body(
            &req.body,
            id,
            header_key.as_deref(),
            &state.pools.reader,
            human,
        )),
        _ => Err((404, "not found".to_string())),
    };
    match result {
        Ok((status, body)) => IpcResponse::json(status, &body),
        Err((status, msg)) => IpcResponse::json(status, &json!({ "error": msg })),
    }
}

#[derive(Debug, Deserialize)]
struct IpcPromptOption {
    id: String,
    action: approvals::ChoiceAction,
    #[serde(default)]
    keys: Vec<String>,
}

impl IpcPromptOption {
    fn into_choice(self) -> Result<approvals::Choice, (u16, String)> {
        Ok(approvals::Choice {
            id: self.id,
            label: String::new(),
            keys: approvals::parse_option_keys(&self.keys)?,
            danger: false,
            action: self.action,
        })
    }
}

fn apply_approval_act(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    state: &IpcState,
) -> Result<(u16, Value), (u16, String)> {
    let req = approvals::ActRequest::parse(raw_body)?;
    let session = serve::session_id(id).map_err(|error| (400, error))?;
    let (body_key, act) = match req {
        approvals::ActRequest::Probe => {
            if header_key.is_some() {
                return Err((
                    400,
                    format!("{BAD_REQUEST}{}", approvals::PROBE_EXTRA_FIELDS),
                ));
            }
            let _ = state
                .pools
                .human_pool()
                .checkout_verified()
                .map_err(PoolError::status_and_message)?;
            return Ok((200, approvals::probe_response(&session, MAX_INPUT_TEXT)));
        }
        approvals::ActRequest::Perform { key, act } => (key, act),
    };
    let key = serve::idempotency(body_key, header_key, "an act")?;
    if key.as_str().len() > spawn_postgres::MAX_MASTER_KEY_BYTES {
        return Err((
            400,
            format!(
                "{BAD_REQUEST}an act's idempotency key is at most {} bytes",
                spawn_postgres::MAX_MASTER_KEY_BYTES
            ),
        ));
    }
    let action = act.action_name();
    let sending = resolve_ipc_act(act, &session, state)?;
    submit_approval_sending(&session, action, &key, sending, state)
}

fn submit_approval_sending(
    session: &SessionId,
    action: &'static str,
    key: &IdempotencyKey,
    sending: approvals::Send,
    state: &IpcState,
) -> Result<(u16, Value), (u16, String)> {
    let no_agent = || {
        (
            404,
            format!(
                "no agent has used {}: there is nothing to answer",
                session.as_str()
            ),
        )
    };
    let ids = match &sending {
        approvals::Send::Keys(keys) => {
            let human_conn = state
                .pools
                .human_pool()
                .checkout_verified()
                .map_err(PoolError::status_and_message)?;
            let mut ids = Vec::new();
            for (at, name) in keys.iter().enumerate() {
                let derived = IdempotencyKey::new(format!("{}:{}", key.as_str(), at + 1))
                    .map_err(|error| (400, format!("{BAD_REQUEST}the key: {error}")))?;
                match human_conn.submit_human_key(session, &derived, *name) {
                    Ok(spawn_postgres::HumanKey::Submitted(cmd)) => ids.push(cmd.0),
                    Ok(spawn_postgres::HumanKey::NoAgent) => return Err(no_agent()),
                    Ok(
                        spawn_postgres::HumanKey::NotRunning(why)
                        | spawn_postgres::HumanKey::KeyUsed(why),
                    ) => return Err((409, why)),
                    Err(error) => {
                        human_conn.mark_broken();
                        return Err((500, error.to_string()));
                    }
                }
            }
            ids
        }
        approvals::Send::Text(text) => {
            let outcome = super::with_write(state.pools.human_pool(), |human_conn| {
                human_conn.submit_human_input(session, key, text)
            })?;
            match outcome {
                spawn_postgres::HumanInput::Submitted(cmd) => vec![cmd.0],
                spawn_postgres::HumanInput::NoAgent => return Err(no_agent()),
                spawn_postgres::HumanInput::NotRunning(why)
                | spawn_postgres::HumanInput::KeyUsed(why) => return Err((409, why)),
            }
        }
    };
    let (keys_json, text_json) = match sending {
        approvals::Send::Keys(keys) => (
            json!(keys.iter().map(|k| k.name()).collect::<Vec<_>>()),
            Value::Null,
        ),
        approvals::Send::Text(text) => (json!([]), json!(text)),
    };
    Ok((
        202,
        json!({
            "session_id": session.as_str(),
            "action": action,
            "command_ids": ids,
            "keys": keys_json,
            "text": text_json,
            "principal": "human",
        }),
    ))
}

fn load_ipc_prompt_choices(
    session: &SessionId,
    wanted: &str,
    doing: &str,
    state: &IpcState,
) -> Result<Vec<approvals::Choice>, (u16, String)> {
    let payload = serve::run_with_reader_pool_status(
        &state.pools.reader,
        false,
        || approvals::approvals().map_err(|e| (500, e)),
        |res| matches!(res, Err((500, _))),
        |err| Err(err.status_and_message()),
    )?;
    let item = payload["items"]
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|it| it["session_id"].as_str() == Some(session.as_str()))
        })
        .ok_or_else(|| {
            (
                409,
                format!(
                    "no approval prompt shows on {} now: nothing to {doing}",
                    session.as_str()
                ),
            )
        })?;
    let shown_id = item["id"].as_str().unwrap_or_default();
    if shown_id != wanted {
        return Err((
            409,
            format!(
                "the prompt on {} is not approval {wanted} any more (now {shown_id}): nothing pressed; read GET /api/approvals again",
                session.as_str()
            ),
        ));
    }
    item["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|opt| serde_json::from_value::<IpcPromptOption>(opt.clone()).ok())
        .map(IpcPromptOption::into_choice)
        .collect()
}

fn resolve_ipc_act(
    act: approvals::Act,
    session: &SessionId,
    state: &IpcState,
) -> Result<approvals::Send, (u16, String)> {
    let answer_prompt = |action: approvals::ChoiceAction, answer: approvals::Answer| {
        let choices =
            load_ipc_prompt_choices(session, &answer.approval_id, action.as_str(), state)?;
        approvals::answer_keys(&choices, session, action, answer.choice_id.as_deref())
            .map(approvals::Send::Keys)
    };
    match act {
        approvals::Act::Allow(answer) => answer_prompt(approvals::ChoiceAction::Allow, answer),
        approvals::Act::AllowAlways(answer) => {
            answer_prompt(approvals::ChoiceAction::AllowAlways, answer)
        }
        approvals::Act::Deny(answer) => answer_prompt(approvals::ChoiceAction::Deny, answer),
        approvals::Act::Keys(keys) => match keys {
            approvals::KeysAct::Bare { keys } => Ok(approvals::Send::Keys(keys)),
            approvals::KeysAct::ForApproval { approval_id, keys } => {
                let _ = load_ipc_prompt_choices(session, &approval_id, "press", state)?;
                Ok(approvals::Send::Keys(keys))
            }
            approvals::KeysAct::ForChoice {
                approval_id,
                choice_id,
                expected_keys,
            } => {
                let choices = load_ipc_prompt_choices(session, &approval_id, "press", state)?;
                approvals::choice_keys_checked(
                    &choices,
                    session,
                    &choice_id,
                    expected_keys.as_deref(),
                )
                .map(approvals::Send::Keys)
            }
        },
        text_act @ approvals::Act::Text { .. } => {
            approvals::what_to_send(text_act, session, &|_| Ok(None))
        }
    }
}

#[cfg(test)]
pub(in crate::serve) fn dispatch_ipc_with_pools_for_test(
    pools: Arc<super::ServePools>,
    method: &str,
    path: &str,
    query: &str,
    body: Vec<u8>,
) -> (u16, Value) {
    let state = IpcState {
        pools,
        cas_root: std::env::temp_dir(),
        epoch: "test-epoch".to_string(),
        agent_socket: None,
        gateway_bridge: None,
        admissions: Arc::new(super::admit::Admissions::default()),
    };
    let req = IpcRequest {
        method: method.to_string(),
        path: path.to_string(),
        query: query.to_string(),
        headers: std::collections::BTreeMap::new(),
        idempotency_key: None,
        body,
        close: false,
    };
    let resp = dispatch_buffered(&req, &state);
    let parsed = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    (resp.status, parsed)
}

#[cfg(test)]
mod truth_tests {
    use super::*;
    use crate::serve::feature_map::with_test_default_project;
    use crate::serve::ipc::RoleUrls;
    use crate::serve::ipc::http::IpcRequest;
    use std::path::PathBuf;

    struct ScratchDir(PathBuf);
    impl ScratchDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("spawn-ipc-r-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ipc_req(method: &str, path: &str, query: &str, headers: Vec<(&str, &str)>) -> IpcRequest {
        IpcRequest {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers: headers
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.into()))
                .collect(),
            idempotency_key: None,
            body: Vec::new(),
            close: false,
        }
    }

    #[test]
    fn ipc_routes_truth_episodes_snapshot_and_agent_rbac_matrix() {
        let dir = ScratchDir::new("matrix");
        std::fs::create_dir_all(dir.0.join("src")).unwrap();
        std::fs::create_dir_all(dir.0.join("docs/feature-map")).unwrap();
        std::fs::write(
            dir.0.join("Cargo.toml"),
            "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(dir.0.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
        let reg = json!({
            "schema_version": 1, "initiative_id": "fx",
            "boundary": {"project_name": "fx", "description": "t", "included_categories": ["tracked-source"], "exclusions": []},
            "features": [{"id": "cap-a", "title": "A", "kind": "capability", "summary": "A", "files": ["Cargo.toml", "src/lib.rs"], "relations": [], "provenance": {}}]
        });
        let reg_file = dir.0.join("docs/feature-map/registry.json");
        std::fs::write(&reg_file, serde_json::to_string_pretty(&reg).unwrap()).unwrap();

        let state = IpcState::with_test_wait_timeout(
            RoleUrls::from_explicit(
                "postgres://spawn_reader@127.0.0.1:1/spawn".into(),
                "postgres://spawn_human@127.0.0.1:1/spawn".into(),
                "postgres://spawn_node_gateway@127.0.0.1:1/spawn".into(),
            ),
            dir.0.join("cas"),
            None,
            std::time::Duration::ZERO,
        );

        crate::serve::with_test_feature_coverage_source(
            crate::config::FeatureCoverageSource::LiveRepo {
                root: dir.0.clone(),
                registry: reg_file.clone(),
            },
            || {
                with_test_default_project(&dir.0, &reg_file, || {
                    let get_r = dispatch_buffered(
                        &ipc_req("GET", "/api/features/truth", "", vec![]),
                        &state,
                    );
                    assert_eq!(get_r.status, 200);
                    let etag = get_r
                        .headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("etag"))
                        .map(|(_, v)| v.clone())
                        .unwrap();
                    let r304 = dispatch_buffered(
                        &ipc_req(
                            "GET",
                            "/api/features/truth",
                            "",
                            vec![("if-none-match", &etag)],
                        ),
                        &state,
                    );
                    assert_eq!(r304.status, 304);
                    let head = dispatch_buffered(
                        &ipc_req("HEAD", "/api/features/truth", "", vec![]),
                        &state,
                    );
                    assert_eq!(head.status, 200);
                    assert_eq!(
                        dispatch_buffered(
                            &ipc_req("POST", "/api/features/truth", "", vec![]),
                            &state
                        )
                        .status,
                        405
                    );
                });
            },
        );

        assert_eq!(
            dispatch_buffered(&ipc_req("POST", "/api/episodes", "", vec![]), &state).status,
            405
        );
        assert_eq!(
            dispatch_buffered(
                &ipc_req("GET", "/api/episodes", "limit=abc", vec![]),
                &state
            )
            .status,
            400
        );

        let mut act = ipc_req(
            "POST",
            "/api/agents/t1/action",
            "",
            vec![("x-spawn-role", "viewer")],
        );
        act.body = br#"{"kind":"interrupt"}"#.to_vec();
        assert_eq!(dispatch_buffered(&act, &state).status, 403);

        let _state_with_sock = state.with_test_agent_socket(dir.0.join("hc.sock"));
    }
}
