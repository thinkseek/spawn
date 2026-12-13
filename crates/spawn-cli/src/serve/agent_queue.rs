//! Shared global agent persistent queue bus and observation ledger ingest
//! orchestration used identically by HTTP (`serve.rs`), UDS IPC
//! (`serve/ipc/routes.rs`), and CLI (`agent_cmd.rs`).

use std::path::Path;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use spawn_core::agent_events::DEFAULT_FUSED_EVENT_LIMIT;
use spawn_core::agent_queue::{
    AgentEventsSyncRequest, AgentLedgerSyncSummary, AgentQueueDispatchOutcome,
    AgentQueueDispatchRequest, AgentQueueDrainOutcome, AgentQueueDrainRequest,
    AgentQueueEditRequest, AgentQueueItem, AgentQueueList, AgentQueueMode,
    AgentQueuePromoteRequest, AgentQueueReorderRequest, AgentQueueStatus, DEFAULT_QUEUE_LIST_LIMIT,
    MAX_LEDGER_BATCH_EVENTS, MAX_QUEUE_LIST_LIMIT, build_ledger_batch, queue_body_sha256,
    resolve_terminal_ledger_identity, validate_dispatch_request, validate_queue_key,
};
use spawn_core::port::{AgentStatus, StoreError};
use spawn_core::redact::redact;
use spawn_core::tui::{
    ScreenGuard, SendPolicy, TerminalAddress, TerminalLiveState, TuiAction, TuiActionOutcome,
    TuiSnapshot,
};
use spawn_host::HerdrDiscoveryEnv;
use spawn_host::herdr_global::{
    DiscoveryScope, GlobalErrorKind, GlobalHerdrError, HerdrGlobalClient, SocketScope,
};
use spawn_postgres::{AgentQueueEnqueueParams, AgentQueueError, PostgresStore};

use super::BAD_REQUEST;
use super::answers::{self, Answer};
use super::ipc::{PoolError, RoleConnPool};

/// Target terminal address and Herdr socket discovery context shared by CLI, HTTP, and IPC.
#[derive(Clone, Copy)]
pub(crate) struct QueueHerdrTarget<'a> {
    pub(crate) address: &'a TerminalAddress,
    pub(crate) agent_socket: Option<&'a Path>,
    pub(crate) discovery_env: &'a HerdrDiscoveryEnv,
    pub(crate) gateway_bridge: Option<&'a super::attach::GatewayBridgeClient>,
}

/// Pool pair (`reads` + `writes`) shared by HTTP `serve.rs` and UDS `ipc/routes.rs`.
#[derive(Clone, Copy)]
pub(crate) struct QueuePools<'a> {
    pub(crate) reader: &'a Arc<RoleConnPool>,
    pub(crate) human: &'a Arc<RoleConnPool>,
}

/// Short-lived store access handle ensuring pools are never nested or held across Herdr RPCs.
#[derive(Clone, Copy)]
pub(crate) enum QueueStoreAccess<'a> {
    Direct(&'a PostgresStore),
    Pooled(QueuePools<'a>),
    WritePool(&'a Arc<RoleConnPool>),
}

impl QueueStoreAccess<'_> {
    pub(super) fn read<T>(
        self,
        op: impl FnOnce(&PostgresStore) -> Result<T, (u16, String)>,
    ) -> Result<T, (u16, String)> {
        match self {
            Self::Direct(store) => op(store),
            Self::Pooled(pools) => with_pool(pools.reader, op),
            Self::WritePool(_) => Err((500, "internal: reader pool required".to_string())),
        }
    }

    pub(super) fn write<T>(
        self,
        op: impl FnOnce(&PostgresStore) -> Result<T, (u16, String)>,
    ) -> Result<T, (u16, String)> {
        match self {
            Self::Direct(store) => op(store),
            Self::Pooled(pools) => with_pool(pools.human, op),
            Self::WritePool(pool) => with_pool(pool, op),
        }
    }
}

pub(super) const fn agent_error_status(kind: GlobalErrorKind) -> u16 {
    match kind {
        GlobalErrorKind::InvalidParams => 400,
        GlobalErrorKind::ForbiddenExternal => 403,
        GlobalErrorKind::NotFound => 404,
        GlobalErrorKind::GuardMismatch
        | GlobalErrorKind::UnobservableSelection
        | GlobalErrorKind::StateConflict
        | GlobalErrorKind::AmbiguousAddress => 409,
        GlobalErrorKind::Unavailable => 503,
        GlobalErrorKind::Internal => 500,
    }
}

pub(super) fn agent_error_tuple(err: GlobalHerdrError) -> (u16, String) {
    (agent_error_status(err.kind), err.message)
}

pub(super) fn store_error_tuple(err: &StoreError) -> (u16, String) {
    match err {
        StoreError::LeaseLost { .. } => (409, err.to_string()),
        StoreError::Rejected(msg) => (403, msg.clone()),
        StoreError::Unreachable(msg) => (503, msg.clone()),
        StoreError::Corrupt(msg) | StoreError::Backend(msg) => (500, msg.clone()),
    }
}

pub(super) fn queue_error_tuple(err: AgentQueueError) -> (u16, String) {
    match err {
        AgentQueueError::InvalidInput(msg) => (400, format!("{BAD_REQUEST}{msg}")),
        AgentQueueError::NotFound(msg) => (404, msg),
        AgentQueueError::Conflict(msg) => (409, msg),
        AgentQueueError::Store(err) => store_error_tuple(&err),
    }
}

pub(super) fn with_pool<T>(
    pool: &Arc<RoleConnPool>,
    op: impl FnOnce(&PostgresStore) -> Result<T, (u16, String)>,
) -> Result<T, (u16, String)> {
    let conn = pool
        .checkout_verified()
        .map_err(PoolError::status_and_message)?;
    op(&conn).inspect_err(|(status, _)| {
        if *status == 500 {
            conn.mark_broken();
        }
    })
}

pub(super) fn parse_queue_list_query(query: &str) -> Result<(bool, usize), String> {
    let all = super::parse_agents_all_query(query)?;
    let limit = match super::query_param(query, "limit") {
        None => DEFAULT_QUEUE_LIST_LIMIT,
        Some(raw) => {
            let n = raw
                .parse::<usize>()
                .map_err(|_| format!("{BAD_REQUEST}invalid limit query parameter {raw:?}"))?;
            if !(1..=MAX_QUEUE_LIST_LIMIT).contains(&n) {
                return Err(format!(
                    "{BAD_REQUEST}limit must be between 1 and {MAX_QUEUE_LIST_LIMIT}"
                ));
            }
            n
        }
    };
    Ok((all, limit))
}

fn global_error_from_http(status: u16, message: String) -> GlobalHerdrError {
    let kind = match status {
        400 => GlobalErrorKind::InvalidParams,
        403 => GlobalErrorKind::ForbiddenExternal,
        404 => GlobalErrorKind::NotFound,
        409 if message.contains("guard_mismatch") => GlobalErrorKind::GuardMismatch,
        409 if message.contains("unobservable_selection") => GlobalErrorKind::UnobservableSelection,
        409 => GlobalErrorKind::StateConflict,
        503 => GlobalErrorKind::Unavailable,
        _ => GlobalErrorKind::Internal,
    };
    GlobalHerdrError::new(kind, message)
}

enum QueueTargetClient<'a> {
    Local(HerdrGlobalClient),
    Remote {
        bridge: &'a super::attach::GatewayBridgeClient,
        node: &'a str,
        local: &'a str,
    },
}

impl QueueTargetClient<'_> {
    fn execute(
        &self,
        address: &str,
        action: &TuiAction,
    ) -> Result<TuiActionOutcome, GlobalHerdrError> {
        match self {
            Self::Local(client) => client.execute(address, action),
            Self::Remote {
                bridge,
                node,
                local,
            } => bridge
                .execute(node, local, action)
                .map_err(|(status, msg)| global_error_from_http(status, msg)),
        }
    }
}

fn ensure_viewer_origin(
    target: QueueHerdrTarget<'_>,
    visibility: DiscoveryScope,
) -> Result<(), (u16, String)> {
    if visibility == DiscoveryScope::All {
        return Ok(());
    }
    let scope = SocketScope::resolve(target.agent_socket, target.discovery_env)
        .map_err(agent_error_tuple)?;
    match HerdrGlobalClient::client_for_address(&scope, target.address.as_str()) {
        Ok(client) => client
            .terminal_origin_scoped(target.address.as_str(), visibility)
            .map(|_| ())
            .map_err(agent_error_tuple),
        Err(err)
            if matches!(
                err.kind,
                GlobalErrorKind::NotFound | GlobalErrorKind::Unavailable
            ) && target.gateway_bridge.is_some() =>
        {
            let Some(bridge) = target.gateway_bridge else {
                return Err(agent_error_tuple(err));
            };
            let Some((node, local)) =
                super::attach::GatewayBridgeClient::split_remote_address(target.address.as_str())
            else {
                return Err(agent_error_tuple(err));
            };
            bridge
                .fetch_raw_snapshot(node, local, visibility)
                .map(|_| ())
        }
        Err(err) => Err(agent_error_tuple(err)),
    }
}

fn inspect_live_client(
    target: QueueHerdrTarget<'_>,
) -> Result<
    (
        QueueTargetClient<'_>,
        TuiSnapshot,
        spawn_core::tui::TerminalOrigin,
    ),
    (u16, String),
> {
    let scope = SocketScope::resolve(target.agent_socket, target.discovery_env)
        .map_err(agent_error_tuple)?;
    let local_err = match HerdrGlobalClient::client_for_address(&scope, target.address.as_str()) {
        Ok(client) => {
            match client.inspect_terminal_scoped(target.address.as_str(), DiscoveryScope::All) {
                Ok((snap, origin)) => return Ok((QueueTargetClient::Local(client), snap, origin)),
                Err(err) => err,
            }
        }
        Err(err) => err,
    };
    if matches!(
        local_err.kind,
        GlobalErrorKind::NotFound | GlobalErrorKind::Unavailable
    ) && let Some(bridge) = target.gateway_bridge
        && let Some((node, local)) =
            super::attach::GatewayBridgeClient::split_remote_address(target.address.as_str())
    {
        if bridge.is_observe_only_remote(node, local) {
            return Err((
                409,
                format!(
                    "observe_only: terminal {} has no controllable input channel",
                    target.address
                ),
            ));
        }
        let raw = bridge.fetch_raw_snapshot(node, local, DiscoveryScope::All)?;
        let origin = raw.origin.clone();
        let snap = super::attach::GatewayBridgeClient::raw_snapshot_to_tui(node, raw);
        return Ok((
            QueueTargetClient::Remote {
                bridge,
                node,
                local,
            },
            snap,
            origin,
        ));
    }
    Err(agent_error_tuple(local_err))
}

fn verify_guard(
    snap: &TuiSnapshot,
    expected_guard: Option<ScreenGuard>,
) -> Result<(), (u16, String)> {
    let Some(want) = expected_guard else {
        return Ok(());
    };
    if !snap.selection_observable() {
        return Err((
            409,
            "guard requires styled VT fidelity (PlainTextOnly cannot verify selection/screen)"
                .to_string(),
        ));
    }
    if snap.guard() != want {
        return Err((
            409,
            format!(
                "screen guard mismatch: expected {want}, got {}",
                snap.guard()
            ),
        ));
    }
    Ok(())
}

pub(super) fn list_queue_answer(
    pool: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    query: &str,
    visibility: DiscoveryScope,
) -> Result<Answer, (u16, String)> {
    let (include_closed, limit) = parse_queue_list_query(query).map_err(|err| (400, err))?;
    ensure_viewer_origin(target, visibility)?;
    let list = list_queue_from_pool(pool, target.address, include_closed, limit)?;
    let val =
        serde_json::to_value(&list).map_err(|err| (500, format!("encode queue list: {err}")))?;
    Ok(answers::answer("/api/agents/*/queue", Ok(val), BAD_REQUEST))
}

pub(super) fn list_queue_from_pool(
    pool: &Arc<RoleConnPool>,
    addr: &TerminalAddress,
    include_closed: bool,
    limit: usize,
) -> Result<AgentQueueList, (u16, String)> {
    with_pool(pool, |store| {
        store
            .list_agent_queue(addr, include_closed, limit)
            .map_err(|err| store_error_tuple(&err))
    })
}

pub(super) fn get_queue_item_answer(
    pool: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
    visibility: DiscoveryScope,
) -> Result<Answer, (u16, String)> {
    ensure_viewer_origin(target, visibility)?;
    let item = with_pool(pool, |store| {
        store
            .get_agent_queue_item(target.address, id)
            .map_err(|err| store_error_tuple(&err))?
            .ok_or_else(|| {
                (
                    404,
                    format!("queue item {id} not found on terminal {}", target.address),
                )
            })
    })?;
    let val =
        serde_json::to_value(&item).map_err(|err| (500, format!("encode queue item: {err}")))?;
    Ok(answers::answer(
        "/api/agents/*/queue/*",
        Ok(val),
        BAD_REQUEST,
    ))
}

pub(crate) fn dispatch_queue(
    access: QueueStoreAccess<'_>,
    target: QueueHerdrTarget<'_>,
    req: &AgentQueueDispatchRequest,
    key: &str,
    principal: &str,
) -> Result<(u16, AgentQueueDispatchOutcome), (u16, String)> {
    dispatch_queue_with_target(access, target, req, key, principal, None)
}

fn verify_expected_target_session(
    address: &TerminalAddress,
    origin: &spawn_core::tui::TerminalOrigin,
    expected_owner_session: Option<&str>,
) -> Result<(), (u16, String)> {
    let Some(expected) = expected_owner_session
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    match origin {
        spawn_core::tui::TerminalOrigin::SpawnManaged { owner_session, .. }
            if owner_session == expected =>
        {
            Ok(())
        }
        spawn_core::tui::TerminalOrigin::SpawnManaged { owner_session, .. } => Err((
            409,
            format!(
                "target_changed: terminal {address} now belongs to session {owner_session}, \
                 expected {expected}"
            ),
        )),
        spawn_core::tui::TerminalOrigin::External {} => Err((
            409,
            format!(
                "target_changed: terminal {address} is now external, expected session {expected}"
            ),
        )),
    }
}

fn dispatch_queue_with_target(
    access: QueueStoreAccess<'_>,
    target: QueueHerdrTarget<'_>,
    req: &AgentQueueDispatchRequest,
    key: &str,
    principal: &str,
    expected_owner_session: Option<&str>,
) -> Result<(u16, AgentQueueDispatchOutcome), (u16, String)> {
    let text = validate_dispatch_request(req).map_err(|e| (400, format!("{BAD_REQUEST}{e}")))?;
    validate_queue_key(key).map_err(|e| (400, format!("{BAD_REQUEST}{e}")))?;

    if let Some(existing) = access.read(|s| {
        s.find_agent_queue_by_key(principal, key)
            .map_err(|e| store_error_tuple(&e))
    })? {
        let body_sha = queue_body_sha256(&text);
        if existing.item.terminal_address == target.address.as_str()
            && existing.initial_mode == req.mode
            && existing.initial_body_sha256 == body_sha
        {
            return Ok((200, replayed_outcome(existing.item)));
        }
        return Err((
            409,
            format!(
                "idempotency key {key:?} already used for item {} on terminal {} (mode {})",
                existing.item.id, existing.item.terminal_address, existing.initial_mode
            ),
        ));
    }

    let (client, snap, origin) = inspect_live_client(target)?;
    verify_expected_target_session(target.address, &origin, expected_owner_session)?;
    let is_live = matches!(snap.live_state(), TerminalLiveState::Live { .. });
    if is_live {
        verify_guard(&snap, req.expected_guard)?;
    }
    let identity = resolve_terminal_ledger_identity(target.address, &origin);
    let claim_now = should_claim_immediately(access, target.address, &snap, req)?;
    let (item, replayed) = access.write(|s| {
        s.agent_queue_enqueue(&AgentQueueEnqueueParams {
            terminal: target.address,
            identity: &identity,
            key,
            mode: req.mode,
            text: &text,
            claim_now,
            is_live,
            lease_ms: None,
        })
        .map_err(queue_error_tuple)
    })?;

    if replayed {
        return Ok((200, replayed_outcome(item)));
    }
    if item.status != AgentQueueStatus::Delivering {
        return Ok((202, queued_outcome(item)));
    }
    execute_claimed_dispatch(
        access,
        &ClaimedTarget {
            client: &client,
            addr: target.address,
            snap: &snap,
        },
        item,
        req,
        &text,
    )
}

fn replayed_outcome(item: AgentQueueItem) -> AgentQueueDispatchOutcome {
    AgentQueueDispatchOutcome {
        dispatched: item.status == AgentQueueStatus::Delivered,
        item,
        replayed: true,
        delivery: None,
        interrupt: None,
    }
}

fn queued_outcome(item: AgentQueueItem) -> AgentQueueDispatchOutcome {
    AgentQueueDispatchOutcome {
        item,
        replayed: false,
        dispatched: false,
        delivery: None,
        interrupt: None,
    }
}

fn should_claim_immediately(
    access: QueueStoreAccess<'_>,
    addr: &TerminalAddress,
    snap: &TuiSnapshot,
    req: &AgentQueueDispatchRequest,
) -> Result<bool, (u16, String)> {
    match req.mode {
        AgentQueueMode::Queue => Ok(false),
        AgentQueueMode::Steer | AgentQueueMode::Interrupt => Ok(true),
        AgentQueueMode::Auto => {
            let open = access.read(|s| {
                s.count_open_agent_queue(addr)
                    .map_err(|e| store_error_tuple(&e))
            })?;
            Ok(open == 0
                && (snap.agent_status() == AgentStatus::Idle
                    || req.force
                    || req.expected_guard.is_some()))
        }
    }
}

struct ClaimedTarget<'a> {
    client: &'a QueueTargetClient<'a>,
    addr: &'a TerminalAddress,
    snap: &'a TuiSnapshot,
}

fn fail_delivery(
    access: QueueStoreAccess<'_>,
    addr: &TerminalAddress,
    item_id: i64,
    err: GlobalHerdrError,
) -> (u16, String) {
    if let Err((_, db_err)) = access.write(|s| {
        s.agent_queue_complete(addr, item_id, false, Some("failed"), Some(&err.message))
            .map_err(queue_error_tuple)
    }) {
        let clean_db_err = redact(&db_err);
        eprintln!("warn: failed to mark queue item {item_id} on {addr} failed: {clean_db_err}");
        let (status, mut msg) = agent_error_tuple(err);
        msg.push_str("; queue state update failed: ");
        msg.push_str(&clean_db_err);
        return (status, msg);
    }
    agent_error_tuple(err)
}

fn execute_claimed_dispatch(
    access: QueueStoreAccess<'_>,
    target: &ClaimedTarget<'_>,
    item: AgentQueueItem,
    req: &AgentQueueDispatchRequest,
    text: &str,
) -> Result<(u16, AgentQueueDispatchOutcome), (u16, String)> {
    match item.mode {
        AgentQueueMode::Queue => Ok((202, queued_outcome(item))),
        AgentQueueMode::Auto => {
            execute_auto_claimed(access, target.client, target.addr, &item, req, text)
        }
        AgentQueueMode::Steer => {
            let was_idle = target.snap.agent_status() == AgentStatus::Idle;
            let (done, delivery, interrupt) = execute_steer_delivery(
                access,
                target.client,
                &SteerDelivery {
                    addr: target.addr,
                    was_idle,
                    expected_guard: req.expected_guard,
                    force: req.force,
                    item_id: item.id,
                    text,
                },
            )?;
            Ok((
                200,
                AgentQueueDispatchOutcome {
                    item: done,
                    replayed: false,
                    dispatched: true,
                    delivery: Some(delivery),
                    interrupt,
                },
            ))
        }
        AgentQueueMode::Interrupt => {
            execute_interrupt_claimed(access, target.client, target.addr, &item, req.force, text)
        }
    }
}

fn send_policy(expected_guard: Option<ScreenGuard>, force: bool, idle_only: bool) -> SendPolicy {
    match (expected_guard, force, idle_only) {
        (Some(expected_guard), _, _) => SendPolicy::OnlyIf {
            expected_guard,
            status: None,
        },
        (None, true, _) => SendPolicy::ForceEvenIfBlocked {},
        (None, false, true) => SendPolicy::OnlyIfIdle {},
        (None, false, false) => SendPolicy::WhenUnblocked {},
    }
}

/// Executes a claimed `auto` delivery or requeues when the terminal turns busy.
///
/// Delivery semantics are **at-least-once**: if `client.execute` delivers the
/// message and the subsequent `agent_queue_complete` DB write fails or times out,
/// the item remains `delivering` until lease expiry or manual `requeue`, so a
/// later delivery attempt may send it again.
fn execute_auto_claimed(
    access: QueueStoreAccess<'_>,
    client: &QueueTargetClient<'_>,
    addr: &TerminalAddress,
    item: &AgentQueueItem,
    req: &AgentQueueDispatchRequest,
    text: &str,
) -> Result<(u16, AgentQueueDispatchOutcome), (u16, String)> {
    let action = TuiAction::SendText {
        text: text.to_string(),
        policy: send_policy(req.expected_guard, req.force, true),
        wait_timeout_ms: None,
    };
    match client.execute(addr.as_str(), &action) {
        Ok(delivery) => {
            let done = access.write(|s| {
                s.agent_queue_complete(addr, item.id, true, Some("delivered"), None)
                    .map_err(queue_error_tuple)
            })?;
            Ok((
                200,
                AgentQueueDispatchOutcome {
                    item: done,
                    replayed: false,
                    dispatched: true,
                    delivery: Some(delivery),
                    interrupt: None,
                },
            ))
        }
        Err(err)
            if err.kind == GlobalErrorKind::StateConflict
                && req.expected_guard.is_none()
                && !req.force =>
        {
            let requeued = access.write(|s| {
                s.agent_queue_requeue(addr, item.id)
                    .map_err(queue_error_tuple)
            })?;
            Ok((202, queued_outcome(requeued)))
        }
        Err(err) => Err(fail_delivery(access, addr, item.id, err)),
    }
}

struct SteerDelivery<'a> {
    addr: &'a TerminalAddress,
    was_idle: bool,
    expected_guard: Option<ScreenGuard>,
    force: bool,
    item_id: i64,
    text: &'a str,
}

fn execute_steer_delivery(
    access: QueueStoreAccess<'_>,
    client: &QueueTargetClient<'_>,
    steer: &SteerDelivery<'_>,
) -> Result<(AgentQueueItem, TuiActionOutcome, Option<TuiActionOutcome>), (u16, String)> {
    let interrupt = if steer.was_idle {
        None
    } else {
        let int_action = TuiAction::Interrupt {
            timeout_ms: Some(5_000),
        };
        match client.execute(steer.addr.as_str(), &int_action) {
            Ok(out) => Some(out),
            Err(err) => return Err(fail_delivery(access, steer.addr, steer.item_id, err)),
        }
    };
    let guard_after = interrupt
        .is_none()
        .then_some(steer.expected_guard)
        .flatten();
    let action = TuiAction::SendText {
        text: steer.text.to_string(),
        policy: send_policy(guard_after, steer.force, false),
        wait_timeout_ms: None,
    };
    match client.execute(steer.addr.as_str(), &action) {
        Ok(delivery) => {
            let done = access.write(|s| {
                s.agent_queue_complete(steer.addr, steer.item_id, true, Some("steered"), None)
                    .map_err(queue_error_tuple)
            })?;
            Ok((done, delivery, interrupt))
        }
        Err(err) => Err(fail_delivery(access, steer.addr, steer.item_id, err)),
    }
}

fn execute_interrupt_claimed(
    access: QueueStoreAccess<'_>,
    client: &QueueTargetClient<'_>,
    addr: &TerminalAddress,
    item: &AgentQueueItem,
    force: bool,
    text: &str,
) -> Result<(u16, AgentQueueDispatchOutcome), (u16, String)> {
    let int_out = match client.execute(
        addr.as_str(),
        &TuiAction::Interrupt {
            timeout_ms: Some(5_000),
        },
    ) {
        Ok(out) => out,
        Err(err) => return Err(fail_delivery(access, addr, item.id, err)),
    };
    let delivery = if text.is_empty() {
        None
    } else {
        let action = TuiAction::SendText {
            text: text.to_string(),
            policy: send_policy(None, force, false),
            wait_timeout_ms: None,
        };
        match client.execute(addr.as_str(), &action) {
            Ok(out) => Some(out),
            Err(err) => return Err(fail_delivery(access, addr, item.id, err)),
        }
    };
    let done = access.write(|s| {
        s.agent_queue_complete(addr, item.id, true, Some("interrupted"), None)
            .map_err(queue_error_tuple)
    })?;
    Ok((
        200,
        AgentQueueDispatchOutcome {
            item: done,
            replayed: false,
            dispatched: true,
            delivery,
            interrupt: Some(int_out),
        },
    ))
}

pub(crate) fn promote_queue_item(
    access: QueueStoreAccess<'_>,
    target: QueueHerdrTarget<'_>,
    id: i64,
    req: &AgentQueuePromoteRequest,
) -> Result<AgentQueueDispatchOutcome, (u16, String)> {
    if req.expected_guard.is_some() && req.force {
        return Err((
            400,
            format!("{BAD_REQUEST}cannot combine expected_guard with force=true"),
        ));
    }
    let (client, snap, _) = inspect_live_client(target)?;
    if !matches!(snap.live_state(), TerminalLiveState::Live { .. }) {
        return Err((409, format!("terminal {} is not live", target.address)));
    }
    verify_guard(&snap, req.expected_guard)?;
    let item = access.write(|s| {
        s.agent_queue_promote(target.address, id)
            .map_err(queue_error_tuple)
    })?;
    let was_idle = snap.agent_status() == AgentStatus::Idle;
    let (done, delivery, interrupt) = execute_steer_delivery(
        access,
        &client,
        &SteerDelivery {
            addr: target.address,
            was_idle,
            expected_guard: req.expected_guard,
            force: req.force,
            item_id: item.id,
            text: &item.text,
        },
    )?;
    Ok(AgentQueueDispatchOutcome {
        item: done,
        replayed: false,
        dispatched: true,
        delivery: Some(delivery),
        interrupt,
    })
}

pub(crate) fn drain_queue(
    access: QueueStoreAccess<'_>,
    target: QueueHerdrTarget<'_>,
    req: &AgentQueueDrainRequest,
) -> Result<AgentQueueDrainOutcome, (u16, String)> {
    if req.expected_guard.is_some() && req.force {
        return Err((
            400,
            format!("{BAD_REQUEST}cannot combine expected_guard with force=true"),
        ));
    }
    let (client, snap, _origin) = inspect_live_client(target)?;
    if !matches!(snap.live_state(), TerminalLiveState::Live { .. }) {
        return Err((409, format!("terminal {} is not live", target.address)));
    }
    if snap.agent_status() != AgentStatus::Idle && !req.force {
        return Ok(empty_drain("agent_busy"));
    }
    verify_guard(&snap, req.expected_guard)?;
    if access.read(|s| {
        s.count_open_agent_queue(target.address)
            .map_err(|e| store_error_tuple(&e))
    })? == 0
    {
        return Ok(empty_drain("queue_empty"));
    }
    let Some(claimed) = access.write(|s| {
        s.agent_queue_claim_head(target.address)
            .map_err(queue_error_tuple)
    })?
    else {
        return Ok(empty_drain("queue_empty"));
    };
    execute_drained_item(access, &client, target.address, &claimed, req)
}

fn empty_drain(reason: &str) -> AgentQueueDrainOutcome {
    AgentQueueDrainOutcome {
        drained: false,
        reason: Some(reason.to_string()),
        item: None,
        delivery: None,
    }
}

fn execute_drained_item(
    access: QueueStoreAccess<'_>,
    client: &QueueTargetClient<'_>,
    addr: &TerminalAddress,
    claimed: &AgentQueueItem,
    req: &AgentQueueDrainRequest,
) -> Result<AgentQueueDrainOutcome, (u16, String)> {
    let action = if claimed.mode == AgentQueueMode::Interrupt && claimed.text.is_empty() {
        TuiAction::Interrupt {
            timeout_ms: Some(5_000),
        }
    } else {
        TuiAction::SendText {
            text: claimed.text.clone(),
            policy: send_policy(req.expected_guard, req.force, true),
            wait_timeout_ms: None,
        }
    };
    match client.execute(addr.as_str(), &action) {
        Ok(delivery) => {
            let done = access.write(|s| {
                s.agent_queue_complete(addr, claimed.id, true, Some("delivered"), None)
                    .map_err(queue_error_tuple)
            })?;
            Ok(AgentQueueDrainOutcome {
                drained: true,
                reason: None,
                item: Some(done),
                delivery: Some(delivery),
            })
        }
        Err(err)
            if err.kind == GlobalErrorKind::StateConflict
                && req.expected_guard.is_none()
                && !req.force =>
        {
            let requeued = access.write(|s| {
                s.agent_queue_requeue(addr, claimed.id)
                    .map_err(queue_error_tuple)
            })?;
            Ok(AgentQueueDrainOutcome {
                drained: false,
                reason: Some("agent_busy".to_string()),
                item: Some(requeued),
                delivery: None,
            })
        }
        Err(err) => Err(fail_delivery(access, addr, claimed.id, err)),
    }
}

pub(crate) fn sync_agent_events(
    access: QueueStoreAccess<'_>,
    target: QueueHerdrTarget<'_>,
    req: &AgentEventsSyncRequest,
) -> Result<AgentLedgerSyncSummary, (u16, String)> {
    let limit = req.limit.unwrap_or(DEFAULT_FUSED_EVENT_LIMIT);
    if !(1..=MAX_LEDGER_BATCH_EVENTS).contains(&limit) {
        return Err((
            400,
            format!("{BAD_REQUEST}limit must be between 1 and {MAX_LEDGER_BATCH_EVENTS}"),
        ));
    }
    if let Some(after) = req.after_key.as_deref()
        && (after.is_empty() || after.len() > 256 || after.chars().any(char::is_control))
    {
        return Err((400, format!("{BAD_REQUEST}invalid after_key")));
    }
    let scope = SocketScope::resolve(target.agent_socket, target.discovery_env)
        .map_err(agent_error_tuple)?;
    let (origin, report) =
        match HerdrGlobalClient::client_for_address(&scope, target.address.as_str()) {
            Ok(client) => {
                let origin = client
                    .terminal_origin_scoped(target.address.as_str(), DiscoveryScope::All)
                    .map_err(agent_error_tuple)?;
                let report = client
                    .events_scoped_since(
                        target.address.as_str(),
                        DiscoveryScope::All,
                        limit,
                        req.after_key.as_deref(),
                    )
                    .map_err(agent_error_tuple)?;
                (origin, report)
            }
            Err(err)
                if matches!(
                    err.kind,
                    GlobalErrorKind::NotFound | GlobalErrorKind::Unavailable
                ) && target.gateway_bridge.is_some() =>
            {
                let Some(bridge) = target.gateway_bridge else {
                    return Err(agent_error_tuple(err));
                };
                let Some((node, local)) = super::attach::GatewayBridgeClient::split_remote_address(
                    target.address.as_str(),
                ) else {
                    return Err(agent_error_tuple(err));
                };
                bridge.events_with_origin(
                    node,
                    local,
                    DiscoveryScope::All,
                    limit,
                    req.after_key.as_deref(),
                )?
            }
            Err(err) => return Err(agent_error_tuple(err)),
        };
    let identity = resolve_terminal_ledger_identity(target.address, &origin);
    let batch = build_ledger_batch(&report, target.address, limit);
    access.write(|s| {
        s.agent_events_ingest(
            target.address,
            &identity,
            report.fidelity,
            report.latest_key,
            &batch,
        )
        .map_err(queue_error_tuple)
    })
}

fn parse_required_json<T: DeserializeOwned>(raw: &[u8], what: &str) -> Result<T, (u16, String)> {
    serde_json::from_slice(raw).map_err(|err| (400, format!("{BAD_REQUEST}invalid {what}: {err}")))
}

fn parse_optional_json<T: DeserializeOwned + Default>(
    raw: &[u8],
    what: &str,
) -> Result<T, (u16, String)> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    parse_required_json(raw, what)
}

fn serialize_json<T: serde::Serialize>(
    status: u16,
    value: T,
    label: &str,
) -> Result<(u16, Value), (u16, String)> {
    serde_json::to_value(value)
        .map(|val| (status, val))
        .map_err(|err| (500, format!("encode {label}: {err}")))
}

pub(super) fn post_queue_bytes(
    pools: QueuePools<'_>,
    target: QueueHerdrTarget<'_>,
    raw_body: &[u8],
    header_key: Option<String>,
    expected_owner_session: Option<&str>,
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentQueueDispatchRequest = parse_required_json(raw_body, "agent queue dispatch")?;
    let key = super::idempotency(req.key.clone(), header_key, "a queue message")?;
    let (status, outcome) = dispatch_queue_with_target(
        QueueStoreAccess::Pooled(pools),
        target,
        &req,
        key.as_str(),
        "human",
        expected_owner_session,
    )?;
    serialize_json(status, outcome, "AgentQueueDispatchOutcome")
}

pub(super) fn edit_queue_item_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
    raw_body: &[u8],
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentQueueEditRequest = parse_required_json(raw_body, "agent queue edit")?;
    let item = with_pool(human, |store| {
        store
            .agent_queue_edit(target.address, id, &req.text)
            .map_err(queue_error_tuple)
    })?;
    serialize_json(200, json!({ "item": item }), "edited queue item")
}

pub(super) fn reorder_queue_item_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
    raw_body: &[u8],
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentQueueReorderRequest = parse_required_json(raw_body, "agent queue reorder")?;
    let (item, items) = with_pool(human, |store| {
        store
            .agent_queue_reorder(target.address, id, req.before_id)
            .map_err(queue_error_tuple)
    })?;
    serialize_json(
        200,
        json!({ "item": item, "items": items }),
        "reordered queue",
    )
}

pub(super) fn promote_queue_item_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
    raw_body: &[u8],
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentQueuePromoteRequest = parse_optional_json(raw_body, "agent queue promote")?;
    let outcome = promote_queue_item(QueueStoreAccess::WritePool(human), target, id, &req)?;
    serialize_json(200, outcome, "promoted queue item")
}

pub(super) fn cancel_queue_item_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
) -> Result<(u16, Value), (u16, String)> {
    let item = with_pool(human, |store| {
        store
            .agent_queue_cancel(target.address, id)
            .map_err(queue_error_tuple)
    })?;
    serialize_json(200, json!({ "item": item }), "cancelled queue item")
}

/// Requeues a `delivering` or `failed` item back to `queued`.
///
/// Requeue preserves **at-least-once** delivery semantics: both recovering a
/// `delivering` item whose transport send succeeded before a `complete` DB error
/// and manually requeueing an in-lease `delivering` item allow re-delivery.
pub(super) fn requeue_queue_item_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
) -> Result<(u16, Value), (u16, String)> {
    let item = with_pool(human, |store| {
        store
            .agent_queue_requeue(target.address, id)
            .map_err(queue_error_tuple)
    })?;
    serialize_json(200, json!({ "item": item }), "requeued queue item")
}

pub(super) fn drain_queue_bytes(
    pools: QueuePools<'_>,
    target: QueueHerdrTarget<'_>,
    raw_body: &[u8],
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentQueueDrainRequest = parse_optional_json(raw_body, "agent queue drain")?;
    let outcome = drain_queue(QueueStoreAccess::Pooled(pools), target, &req)?;
    serialize_json(200, outcome, "queue drain outcome")
}

pub(super) fn sync_events_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    raw_body: &[u8],
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentEventsSyncRequest = parse_optional_json(raw_body, "agent events sync")?;
    let summary = sync_agent_events(QueueStoreAccess::WritePool(human), target, &req)?;
    serialize_json(200, summary, "AgentLedgerSyncSummary")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::serve::auth_token;
    use crate::serve::tests::{
        MockAgentServerState, execution_starts, in_test_schema, raw_method, short_uds_sock_dir,
        spawn_mock_agent_uds, stop_mock_agent_uds, with_live_viewer_server_with_agent_socket,
    };

    fn assert_issue_739_guards(
        port: u16,
        admin_json_hdr: &str,
        viewer_json_hdr: &str,
        srv_state: &MockAgentServerState,
    ) -> usize {
        let before = srv_state
            .mutations
            .load(std::sync::atomic::Ordering::SeqCst);
        let wrong_p =
            format!("{admin_json_hdr}X-Spawn-Expected-Principal: device_operator:dev_other\r\n");
        for (path, body) in [
            (
                "/api/agents/t1/queue",
                r#"{"mode":"auto","text":"blocked by auth","key":"k739-auth-1"}"#,
            ),
            (
                "/api/master/message",
                r#"{"mode":"auto","text":"blocked master","key":"k739-master-auth"}"#,
            ),
        ] {
            let res = raw_method(port, "POST", path, &wrong_p, body);
            assert_eq!(res.status, 403, "{path}: {res:?}");
            assert!(
                res.body["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("auth_changed")),
                "{path}: {res:?}"
            );
        }
        assert_eq!(
            raw_method(
                port,
                "POST",
                "/api/agents/t1/queue",
                viewer_json_hdr,
                r#"{"mode":"auto","text":"viewer","key":"k739-viewer"}"#,
            )
            .status,
            403
        );
        for (path, expected, body) in [
            (
                "/api/agents/t1/queue",
                "session-other",
                r#"{"mode":"auto","text":"wrong session","key":"k739-target-1"}"#,
            ),
            (
                "/api/agents/t2/queue",
                "loop-a",
                r#"{"mode":"auto","text":"external","key":"k739-target-2"}"#,
            ),
        ] {
            let hdr = format!("{admin_json_hdr}X-Spawn-Expected-Target-Session: {expected}\r\n");
            let res = raw_method(port, "POST", path, &hdr, body);
            assert_eq!(res.status, 409, "{path}: {res:?}");
            assert!(
                res.body["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("target_changed")),
                "{path}: {res:?}"
            );
        }
        assert_eq!(
            srv_state
                .mutations
                .load(std::sync::atomic::Ordering::SeqCst),
            before
        );
        before
    }

    #[test]
    fn agent_queue_and_master_auth_target_guard_and_overnight_replay() {
        let sock_dir = short_uds_sock_dir("agent-queue-739");
        let mock_sock = sock_dir.join("hc.sock");
        let (srv_handle, srv_state) = spawn_mock_agent_uds(&mock_sock);

        in_test_schema(|owner, store| {
            execution_starts(store);
            let master = "issue-739-master-token";
            let now = auth_token::current_epoch_secs().expect("clock");
            let (viewer, _) =
                auth_token::mint_viewer_token(master, now, 3_600).expect("mint viewer");
            let admin_json =
                format!("Authorization: Bearer {master}\r\nContent-Type: application/json\r\n");
            let viewer_json =
                format!("Authorization: Bearer {viewer}\r\nContent-Type: application/json\r\n");

            with_live_viewer_server_with_agent_socket(
                owner,
                master,
                Some(mock_sock.clone()),
                |port, _pools| {
                    let before =
                        assert_issue_739_guards(port, &admin_json, &viewer_json, &srv_state);
                    let pinned = format!(
                        "{admin_json}X-Spawn-Expected-Principal: admin_token\r\n\
                         X-Spawn-Expected-Target-Session: loop-a\r\n"
                    );
                    let body =
                        r#"{"mode":"auto","text":"overnight task","key":"k739-overnight-1"}"#;
                    let first = raw_method(port, "POST", "/api/agents/t1/queue", &pinned, body);
                    assert_eq!(
                        (
                            first.status,
                            &first.body["replayed"],
                            &first.body["dispatched"]
                        ),
                        (200, &json!(false), &json!(true))
                    );
                    assert_eq!(first.body["item"]["status"], "delivered");
                    let first_id = first.body["item"]["id"].as_i64().expect("item id");
                    for _ in 0..2 {
                        let rep = raw_method(port, "POST", "/api/agents/t1/queue", &pinned, body);
                        assert_eq!(
                            (
                                rep.status,
                                &rep.body["replayed"],
                                rep.body["item"]["id"].as_i64()
                            ),
                            (200, &json!(true), Some(first_id))
                        );
                    }
                    assert_eq!(
                        srv_state
                            .mutations
                            .load(std::sync::atomic::Ordering::SeqCst),
                        before + 1
                    );

                    let m_hdr = format!("{admin_json}X-Spawn-Expected-Principal: admin_token\r\n");
                    let m_body = r#"{"mode":"auto","text":"overnight master","key":"k739-m1"}"#;
                    let m1 = raw_method(port, "POST", "/api/master/message", &m_hdr, m_body);
                    let m2 = raw_method(port, "POST", "/api/master/message", &m_hdr, m_body);
                    assert_eq!((m1.status, &m1.body["replayed"]), (202, &json!(false)));
                    assert_eq!(
                        (m2.status, &m2.body["replayed"], &m2.body["command_id"]),
                        (202, &json!(true), &m1.body["command_id"])
                    );
                },
            );
        });

        stop_mock_agent_uds(&mock_sock);
        srv_handle.join().expect("mock agent srv join");
    }
}
