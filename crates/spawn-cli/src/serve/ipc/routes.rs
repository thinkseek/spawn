//! Static route table and `/ipc/v1/hello` + `/api/*` handlers for `spawn-ipc-v1`.

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_core::id::SessionId;

use super::IpcState;
use super::events::{latest_cursor, serve_api_sse, serve_ndjson_events};
use super::http::{IpcRequest, IpcResponse, write_response};
use super::node::handle_node_route;
use crate::serve::auth_token::{AuthPrincipal, current_epoch_ms};
use crate::serve::{self, BAD_REQUEST, answers, approvals, route};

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

macro_rules! ipc_route {
    (method: $method:literal, pattern: $pattern:literal, $pool:ident, $role:ident, $idem:literal $(,)?) => {
        IpcRoute {
            method: $method,
            pattern: $pattern,
            #[cfg(test)]
            pool: PoolKind::$pool,
            #[cfg(test)]
            role: PgRole::$role,
            #[cfg(test)]
            idempotency_required: $idem,
        }
    };
}

pub(super) const STATIC_IPC_ROUTES: &[IpcRoute] = &[
    ipc_route! {
        method: "GET",
        pattern: "/ipc/v1/hello",
        Reads, Reader, false
    },
    ipc_route! {
        method: "GET",
        pattern: "/ipc/v1/events",
        Events, Reader, false
    },
    ipc_route! {
        method: "POST",
        pattern: "/ipc/v1/node/key",
        Node, NodeGateway, true
    },
    ipc_route! {
        method: "POST",
        pattern: "/ipc/v1/node/enroll",
        Node, NodeGateway, true
    },
    ipc_route! {
        method: "POST",
        pattern: "/ipc/v1/node/beat",
        Node, NodeGateway, true
    },
    ipc_route! {
        method: "POST",
        pattern: "/ipc/v1/node/spec",
        Node, NodeGateway, true
    },
    ipc_route! {
        method: "POST",
        pattern: "/ipc/v1/node/result",
        Node, NodeGateway, true
    },
    ipc_route! {
        method: "POST",
        pattern: "/ipc/v1/node/agent-events",
        Node, NodeGateway, true
    },
    ipc_route! {
        method: "POST",
        pattern: "/ipc/v1/node/usage",
        Node, NodeGateway, true
    },
    ipc_route! {
        method: "POST",
        pattern: "/ipc/v1/node/cas",
        Node, None, true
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
                "/api/features/scan"
                    | "/api/features/associate"
                    | "/api/sessions/<id>/side-chat"
                    | "/api/nodes/<name>/guardian/ensure"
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
    if matches!(req.path.as_str(), "/ipc/v1/events" | "/api/stream") {
        if req.method != "GET" {
            write_response(stream, &ipc_405("GET").with_close(true))?;
            return Ok(false);
        }
        let Ok(principal) = ipc_agent_principal(req) else {
            write_response(stream, &ipc_unauthorized().with_close(true))?;
            return Ok(false);
        };
        let deadline = principal.stream_deadline(std::time::Instant::now());
        let Ok(cloned) = stream.try_clone() else {
            return Ok(false);
        };
        if req.path == "/ipc/v1/events" {
            serve_ndjson_events(cloned, &req.query, state, shutdown, deadline);
        } else {
            serve_api_sse(
                cloned,
                &req.query,
                req.header("last-event-id"),
                state,
                shutdown,
                deadline,
            );
        }
        return Ok(false);
    }

    let resp = dispatch_buffered(req, state);
    let close = req.close || shutdown.load(Ordering::Acquire);
    write_response(stream, &resp.with_close(close))?;
    Ok(!close)
}

fn ipc_405(allow: &str) -> IpcResponse {
    IpcResponse::json(405, &json!({ "error": "method not allowed" })).with_header("Allow", allow)
}

fn ipc_unauthorized() -> IpcResponse {
    IpcResponse::json(401, &json!({ "error": "unauthorized" }))
        .with_header("WWW-Authenticate", "Bearer")
}

fn dispatch_buffered(req: &IpcRequest, state: &IpcState) -> IpcResponse {
    let Ok(access) = ipc_agent_principal(req) else {
        return ipc_unauthorized();
    };
    if !access.can_mutate()
        && !matches!(req.method.as_str(), "GET" | "HEAD")
        && req.path.starts_with("/api/")
        && req.path != "/api/auth/logout"
    {
        return IpcResponse::json(
            403,
            &json!({ "error": serve::auth_token::READONLY_MUTATION_ERROR }),
        );
    }
    if req.path == "/ipc/v1/hello" {
        return if req.method == "GET" {
            handle_hello(state)
        } else {
            ipc_405("GET")
        };
    }

    if let Some(static_route) = STATIC_IPC_ROUTES
        .iter()
        .find(|r| r.pattern == req.path && r.pattern.starts_with("/ipc/v1/node/"))
    {
        return if req.method == static_route.method {
            handle_node_route(static_route.pattern, req, state)
        } else {
            ipc_405(static_route.method)
        };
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
            return ipc_not_allowed("GET");
        }
        return handle_api_get("/api/hardware", req, state);
    }

    if req.path == "/api/scorecard/delivery" {
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return ipc_not_allowed("GET");
        }
        return handle_api_get("/api/scorecard/delivery", req, state);
    }

    if req.path == "/api/graft/monitor" {
        if !matches!(req.method.as_str(), "GET" | "HEAD") {
            return ipc_not_allowed("GET");
        }
        return handle_api_get("/api/graft/monitor", req, state);
    }

    if let Some(agent_route) = serve::parse_agent_route(&req.path) {
        return handle_agent_ipc_route(agent_route, req, state, &access);
    }

    let Some((expected_method, pattern, values)) = route(&req.path) else {
        return IpcResponse::json(404, &json!({ "error": "not found", "code": "not_found" }));
    };
    if req.method != expected_method && !(expected_method == "GET" && req.method == "HEAD") {
        return ipc_not_allowed(expected_method);
    }
    let id = values.first().copied().unwrap_or_default();
    if expected_method == "POST" {
        return handle_api_post(pattern, id, req, state);
    }
    handle_api_get(pattern, req, state)
}

fn viewer_expiry_ms(header: &str) -> Result<i64, ()> {
    let token = header.split_whitespace().last().ok_or(())?;
    let mut parts = token.split('.');
    let (Some("sv1"), Some(exp), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(());
    };
    if sig.is_empty() || exp.starts_with('0') {
        return Err(());
    }
    let secs = exp.parse::<u64>().map_err(|_| ())?;
    i64::try_from(secs)
        .ok()
        .and_then(|s| s.checked_mul(1000))
        .ok_or(())
}

pub(super) fn ipc_agent_principal(req: &IpcRequest) -> Result<AuthPrincipal, ()> {
    let role = req.header("x-spawn-role").map(str::trim);
    if role.is_some_and(|r| {
        !r.eq_ignore_ascii_case("owner")
            && !r.eq_ignore_ascii_case("admin")
            && !r.eq_ignore_ascii_case("viewer")
    }) {
        return Err(());
    }
    let viewer_flag = req.header("x-spawn-viewer").is_some_and(|v| {
        let v = v.trim();
        !(v.is_empty() || v.eq_ignore_ascii_case("false") || v == "0")
    });
    let auth = req.header("authorization").map(str::trim);
    let token = auth.filter(|v| v.contains("sv1."));
    let owner =
        role.is_none_or(|r| r.eq_ignore_ascii_case("owner") || r.eq_ignore_ascii_case("admin"));
    if owner && !viewer_flag && token.is_none() {
        return Ok(AuthPrincipal::LocalOwner);
    }
    let expires_at_ms = match token {
        Some(header) => viewer_expiry_ms(header)?,
        None => i64::MAX,
    };
    if expires_at_ms != i64::MAX && current_epoch_ms().is_none_or(|now| expires_at_ms <= now) {
        return Err(());
    }
    Ok(AuthPrincipal::ReadOnlyViewer { expires_at_ms })
}

fn answer_response(
    req: &IpcRequest,
    status: u16,
    etag: Option<String>,
    body: impl FnOnce() -> Vec<u8>,
) -> IpcResponse {
    if let Some(etag) = etag.as_deref()
        && answers::not_modified(req.header("if-none-match"), etag)
    {
        return IpcResponse::empty(304)
            .with_header("ETag", etag)
            .with_header("Cache-Control", "no-cache");
    }
    let body = if req.method == "HEAD" {
        Vec::new()
    } else {
        body()
    };
    let mut resp = IpcResponse::text(status, "application/json; charset=utf-8", body)
        .with_header("Cache-Control", "no-cache");
    if let Some(etag) = etag {
        resp = resp.with_header("ETag", etag);
    }
    resp
}

fn answer_to_ipc_response(req: &IpcRequest, mut answer: answers::Answer) -> IpcResponse {
    let etag = answer.etag.take();
    let body = std::mem::take(&mut answer.body);
    answer_response(req, answer.status, etag, || body.into_bytes())
}

fn cached_answer_to_ipc_response(req: &IpcRequest, answer: &answers::Answer) -> IpcResponse {
    answer_response(req, answer.status, answer.etag.clone(), || {
        answer.body.as_bytes().to_vec()
    })
}

fn ipc_agent_answer_response(
    req: &IpcRequest,
    res: Result<answers::Answer, (u16, String)>,
) -> IpcResponse {
    match res {
        Ok(answer) => answer_to_ipc_response(req, answer),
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

fn run_reader_json(
    state: &IpcState,
    retry: bool,
    op: impl FnMut() -> (u16, Value),
) -> (u16, Value) {
    serve::run_with_reader_pool_status(
        &state.pools.reader,
        retry,
        op,
        |(st, _)| *st == 500,
        |err| {
            let (st, msg) = err.status_and_message();
            (st, json!({ "error": msg }))
        },
    )
}

fn ipc_agent_queue_pools(
    state: &IpcState,
) -> Result<serve::agent_queue::QueuePools<'_>, (u16, String)> {
    state
        .pools
        .human
        .as_ref()
        .map(|human| serve::agent_queue::QueuePools {
            reader: &state.pools.reader,
            human,
        })
        .ok_or_else(|| {
            (
                503,
                "agent queue storage requires human write role pool".to_string(),
            )
        })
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
    access: &serve::auth_token::AuthPrincipal,
) -> IpcResponse {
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
            let e = &discovery_env;
            serve::agent_list_answer_with_bridge(&req.query, access, sock, e, bridge, None)
        }),
        serve::AgentRoute::Snapshot { address } => ipc_agent_get(req, || {
            serve::agent_snapshot_answer_with_bridge(&address, access, sock, &discovery_env, bridge)
        }),
        serve::AgentRoute::Events { address } => ipc_agent_get(req, || {
            serve::agent_events_answer_with_bridge(
                &address,
                &req.query,
                access,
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
                None,
            )
        }),
        serve::AgentRoute::Lease { .. } => IpcResponse::json(
            405,
            &json!({ "error": "control leases require HTTP serve" }),
        ),
        serve::AgentRoute::Queue(queue_route) => {
            handle_agent_ipc_queue_route(queue_route, req, state, access, &discovery_env)
        }
    }
}

fn ipc_queue_write(
    state: &IpcState,
    op: impl FnOnce(serve::agent_queue::QueuePools<'_>) -> Result<(u16, Value), (u16, String)>,
) -> IpcResponse {
    ipc_result_json(ipc_agent_queue_pools(state).and_then(op))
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
    let vis = serve::agent_visibility(access);
    match route {
        serve::AgentQueueRoute::Collection { address } => {
            let target = ipc_queue_target(&address, state, discovery_env);
            match req.method.as_str() {
                "GET" | "HEAD" => ipc_agent_answer_response(
                    req,
                    serve::agent_queue::list_queue_answer(
                        &state.pools.reader,
                        target,
                        &req.query,
                        vis,
                    ),
                ),
                "POST" => ipc_queue_write(state, |pools| {
                    serve::agent_queue::post_queue_bytes(
                        pools,
                        target,
                        &req.body,
                        req.idempotency_key.clone(),
                        None,
                    )
                }),
                _ => ipc_not_allowed("GET, HEAD, POST"),
            }
        }
        serve::AgentQueueRoute::Drain { address } if req.method == "POST" => {
            ipc_queue_write(state, |pools| {
                serve::agent_queue::drain_queue_bytes(
                    pools,
                    ipc_queue_target(&address, state, discovery_env),
                    &req.body,
                )
            })
        }
        serve::AgentQueueRoute::Item { address, id } => {
            let target = ipc_queue_target(&address, state, discovery_env);
            match req.method.as_str() {
                "GET" | "HEAD" => ipc_agent_answer_response(
                    req,
                    serve::agent_queue::get_queue_item_answer(&state.pools.reader, target, id, vis),
                ),
                "PATCH" => ipc_queue_write(state, |p| {
                    serve::agent_queue::edit_queue_item_bytes(p.human, target, id, &req.body)
                }),
                "DELETE" => ipc_queue_write(state, |p| {
                    serve::agent_queue::cancel_queue_item_bytes(p.human, target, id)
                }),
                _ => ipc_not_allowed("GET, HEAD, PATCH, DELETE"),
            }
        }
        serve::AgentQueueRoute::ItemPost {
            address,
            id,
            action,
        } if req.method == "POST" => {
            let target = ipc_queue_target(&address, state, discovery_env);
            ipc_queue_write(state, |p| match action {
                serve::AgentQueueItemPostAction::Reorder => {
                    serve::agent_queue::reorder_queue_item_bytes(p.human, target, id, &req.body)
                }
                serve::AgentQueueItemPostAction::Promote => {
                    serve::agent_queue::promote_queue_item_bytes(p.human, target, id, &req.body)
                }
                serve::AgentQueueItemPostAction::Requeue => {
                    serve::agent_queue::requeue_queue_item_bytes(p.human, target, id)
                }
            })
        }
        serve::AgentQueueRoute::Drain { .. } | serve::AgentQueueRoute::ItemPost { .. } => {
            ipc_not_allowed("POST")
        }
    }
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
    if req.path == "/api/features/coverage" && serve::mission_query(&req.query).is_some() {
        let (status, value) = run_reader_json(state, true, || {
            serve::feature_coverage_for_query(&req.query)
        });
        let mut resp = IpcResponse::json(status, &value).with_header("Cache-Control", "no-cache");
        if req.method == "HEAD" {
            resp.body.clear();
        }
        return resp;
    }

    let accepted = answers::shared_cache_age(&req.path, req.header("cache-control"));
    if answers::shared(&req.path) {
        let answer = serve::shared_answer(
            &req.path,
            &req.query,
            accepted,
            Some(&state.pools.reader),
            state.gateway_bridge.as_ref(),
        );
        return cached_answer_to_ipc_response(req, &answer);
    }
    if req.path == "/api/graft/monitor" {
        let mon_accepted = serve::graft_monitor::monitor_cache_age(req.header("cache-control"));
        let answer = serve::graft_monitor::cached_monitor_answer(
            &req.query,
            mon_accepted,
            Some(&state.pools.reader),
        );
        return cached_answer_to_ipc_response(req, &answer);
    }
    let answer = serve::run_with_reader_pool_status(
        &state.pools.reader,
        true,
        || match req.path.as_str() {
            "/api/features/truth" => serve::feature_map::feature_truth_answer(&req.query),
            "/api/episodes" => serve::episodes_answer(&req.query),
            "/api/hardware" => serve::hardware::hardware_answer(&req.query),
            "/api/scorecard/delivery" => serve::delivery_outcome_answer(&req.query),
            _ => {
                let Some(read) =
                    serve::reader(&req.path, &req.query, serve::Freshness::of(accepted))
                else {
                    return answers::Answer::new(
                        404,
                        json!({ "error": "not found" }).to_string(),
                        None,
                    );
                };
                answers::answer(&req.path, read(), BAD_REQUEST)
            }
        },
        |ans| ans.status == 500,
        |err| {
            let (status, msg) = err.status_and_message();
            answers::Answer::new(status, json!({ "error": msg }).to_string(), None)
        },
    );
    answer_to_ipc_response(req, answer)
}

fn handle_api_post(pattern: &str, id: &str, req: &IpcRequest, state: &IpcState) -> IpcResponse {
    match pattern {
        "/api/features/scan" => {
            let (status, value) =
                run_reader_json(state, false, || serve::feature_scan_for_query(&req.query));
            return IpcResponse::json(status, &value);
        }
        "/api/features/associate" => {
            let (status, value) = run_reader_json(state, false, || {
                serve::feature_associate_for_query(&req.query, &req.body)
            });
            return IpcResponse::json(status, &value);
        }
        "/api/nodes/<name>/guardian/ensure" => {
            return ipc_result_json(serve::node_guardian_ensure(
                id,
                state.gateway_bridge.as_ref(),
            ));
        }
        _ => {}
    }

    let human = state.pools.human_pool();
    let header_key = req.idempotency_key.clone();
    let result = match pattern {
        "/api/sessions/<id>/input" => {
            serve::apply_input_body(&req.body, id, header_key, true, Ok(human))
        }
        "/api/sessions/<id>/key" => serve::apply_key_body(&req.body, id, header_key, Ok(human)),
        "/api/sessions/<id>/restart" => {
            serve::apply_move_body(&req.body, id, "restart", header_key, Ok(human))
        }
        "/api/sessions/<id>/reassign" => {
            serve::apply_move_body(&req.body, id, "reassign", header_key, Ok(human))
        }
        "/api/missions/<id>/resume" => {
            serve::apply_resume_body(&req.body, id, header_key, true, Ok(human))
        }
        "/api/missions/<id>/pause" => {
            serve::apply_pause_body(&req.body, id, header_key.as_deref(), Ok(human))
        }
        "/api/master/message" => serve::apply_master_body(&req.body, header_key, true, Ok(human)),
        "/api/approvals/<session_id>/act" => approvals::apply_act_with_pool(
            &req.body,
            id,
            header_key,
            Ok(human),
            &|session, wanted, doing| load_ipc_prompt_choices(session, wanted, doing, state),
        ),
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
    ipc_result_json(result)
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
    (
        resp.status,
        serde_json::from_slice(&resp.body).unwrap_or(Value::Null),
    )
}

#[cfg(test)]
mod truth_tests {
    use super::*;
    use crate::serve::feature_map::with_test_default_project;
    use crate::serve::ipc::RoleUrls;
    use crate::serve::ipc::http::IpcRequest;
    use crate::serve::tests::short_uds_sock_dir;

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
        let dir = short_uds_sock_dir("ipc-r-matrix");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("docs/feature-map")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
        let reg = json!({
            "schema_version": 1, "initiative_id": "fx",
            "boundary": {"project_name": "fx", "description": "t", "included_categories": ["tracked-source"], "exclusions": []},
            "features": [{"id": "cap-a", "title": "A", "kind": "capability", "summary": "A", "files": ["Cargo.toml", "src/lib.rs"], "relations": [], "provenance": {}}]
        });
        let reg_file = dir.join("docs/feature-map/registry.json");
        std::fs::write(&reg_file, serde_json::to_string_pretty(&reg).unwrap()).unwrap();

        let state = IpcState::with_test_wait_timeout(
            RoleUrls::from_explicit(
                "postgres://spawn_reader@127.0.0.1:1/spawn".into(),
                "postgres://spawn_human@127.0.0.1:1/spawn".into(),
                "postgres://spawn_node_gateway@127.0.0.1:1/spawn".into(),
            ),
            dir.join("cas"),
            None,
            std::time::Duration::ZERO,
        );

        crate::serve::with_test_feature_coverage_source(
            crate::config::FeatureCoverageSource::LiveRepo {
                root: dir.to_path_buf(),
                registry: reg_file.clone(),
            },
            || {
                with_test_default_project(&dir, &reg_file, || {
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

        let _state_with_sock = state.with_test_agent_socket(dir.join("hc.sock"));
    }

    #[test]
    fn ipc_routes_node_guardian_ensure_rbac_and_validation() {
        let dir = short_uds_sock_dir("ipc-r-guardian");
        std::fs::create_dir_all(dir.join("docs/feature-map")).unwrap();
        let state = IpcState::with_test_wait_timeout(
            RoleUrls::from_explicit(
                "postgres://spawn_reader@127.0.0.1:1/spawn".into(),
                "postgres://spawn_human@127.0.0.1:1/spawn".into(),
                "postgres://spawn_node_gateway@127.0.0.1:1/spawn".into(),
            ),
            dir.join("cas"),
            None,
            std::time::Duration::ZERO,
        );
        assert_eq!(
            dispatch_buffered(
                &ipc_req(
                    "POST",
                    "/api/nodes/n252/guardian/ensure",
                    "",
                    vec![("x-spawn-role", "viewer")],
                ),
                &state,
            )
            .status,
            403
        );
        assert_eq!(
            dispatch_buffered(
                &ipc_req("POST", "/api/nodes/..bad/guardian/ensure", "", vec![]),
                &state,
            )
            .status,
            400
        );
        assert_eq!(
            dispatch_buffered(
                &ipc_req("POST", "/api/nodes/n252/guardian/ensure", "", vec![]),
                &state,
            )
            .status,
            503
        );
        assert_eq!(
            dispatch_buffered(
                &ipc_req("GET", "/api/nodes/n252/guardian/ensure", "", vec![]),
                &state,
            )
            .status,
            405
        );
    }
}
