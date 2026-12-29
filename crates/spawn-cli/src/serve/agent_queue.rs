//! Shared global agent persistent queue bus and observation ledger ingest orchestration.

use std::path::Path;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use spawn_core::agent_events::DEFAULT_FUSED_EVENT_LIMIT;
use spawn_core::agent_queue::{
    AgentEventsSyncRequest, AgentLedgerSyncSummary, AgentQueueDispatchOutcome,
    AgentQueueDispatchRequest, AgentQueueDrainOutcome, AgentQueueDrainRequest,
    AgentQueueEditRequest, AgentQueueItem, AgentQueueMode, AgentQueuePromoteRequest,
    AgentQueueReorderRequest, AgentQueueStatus, DEFAULT_QUEUE_LIST_LIMIT, MAX_LEDGER_BATCH_EVENTS,
    MAX_QUEUE_LIST_LIMIT, build_ledger_batch, queue_body_sha256, resolve_terminal_ledger_identity,
    validate_dispatch_request, validate_queue_key,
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

#[derive(Clone, Copy)]
pub(crate) struct QueueHerdrTarget<'a> {
    pub(crate) address: &'a TerminalAddress,
    pub(crate) agent_socket: Option<&'a Path>,
    pub(crate) discovery_env: &'a HerdrDiscoveryEnv,
    pub(crate) gateway_bridge: Option<&'a super::attach::GatewayBridgeClient>,
}

#[derive(Clone, Copy)]
pub(crate) struct QueuePools<'a> {
    pub(crate) reader: &'a Arc<RoleConnPool>,
    pub(crate) human: &'a Arc<RoleConnPool>,
}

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
        StoreError::Corrupt(msg)
        | StoreError::Backend(msg)
        | StoreError::BackendRetry { message: msg, .. } => (500, msg.clone()),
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

fn remote_bridge_for(
    target: QueueHerdrTarget<'_>,
    err: GlobalHerdrError,
) -> Result<(&super::attach::GatewayBridgeClient, &str, &str), (u16, String)> {
    if matches!(
        err.kind,
        GlobalErrorKind::NotFound | GlobalErrorKind::Unavailable
    ) && let Some(bridge) = target.gateway_bridge
        && let Some((node, local)) =
            super::attach::GatewayBridgeClient::split_remote_address(target.address.as_str())
    {
        return Ok((bridge, node, local));
    }
    Err(agent_error_tuple(err))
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
        Err(err) => {
            let (bridge, node, local) = remote_bridge_for(target, err)?;
            bridge
                .fetch_raw_snapshot(node, local, visibility)
                .map(|_| ())
        }
    }
}

enum QueueState {
    Structured,
    Screen(Box<TuiSnapshot>),
}

impl QueueState {
    fn live(&self) -> bool {
        match self {
            Self::Structured => true,
            Self::Screen(s) => matches!(s.live_state(), TerminalLiveState::Live { .. }),
        }
    }

    fn pty_busy(&self) -> bool {
        matches!(self, Self::Screen(s) if s.agent_status() != AgentStatus::Idle)
    }
}

fn inspect_live_client(
    target: QueueHerdrTarget<'_>,
) -> Result<
    (
        QueueTargetClient<'_>,
        QueueState,
        spawn_core::tui::TerminalOrigin,
    ),
    (u16, String),
> {
    let scope = SocketScope::resolve(target.agent_socket, target.discovery_env)
        .map_err(agent_error_tuple)?;
    let local_err = match HerdrGlobalClient::client_for_address(&scope, target.address.as_str()) {
        Ok(client) => {
            match client.inspect_terminal_scoped(target.address.as_str(), DiscoveryScope::All) {
                Ok((snap, origin)) => {
                    return Ok((
                        QueueTargetClient::Local(client),
                        QueueState::Screen(Box::new(snap)),
                        origin,
                    ));
                }
                Err(err) => err,
            }
        }
        Err(err) => err,
    };
    let (bridge, node, local) = remote_bridge_for(target, local_err)?;
    let client = QueueTargetClient::Remote {
        bridge,
        node,
        local,
    };
    if let Some(t) = bridge
        .list_terminals(true, DiscoveryScope::All)?
        .into_iter()
        .find(|t| t.address == target.address.as_str())
    {
        if t.labels
            .get("spawn.control")
            .is_some_and(|s| s == "observe_only")
        {
            return Err((
                409,
                format!(
                    "observe_only: terminal {} has no controllable input channel",
                    target.address
                ),
            ));
        }
        if t.structured_driver && matches!(t.state, TerminalLiveState::Live { .. }) {
            return Ok((client, QueueState::Structured, t.origin));
        }
    }
    let raw = bridge.fetch_raw_snapshot(node, local, DiscoveryScope::All)?;
    let origin = raw.origin.clone();
    let snap = super::attach::GatewayBridgeClient::raw_snapshot_to_tui(node, raw);
    Ok((client, QueueState::Screen(Box::new(snap)), origin))
}

fn verify_guard(
    state: &QueueState,
    expected_guard: Option<ScreenGuard>,
) -> Result<(), (u16, String)> {
    let Some(want) = expected_guard else {
        return Ok(());
    };
    let QueueState::Screen(snap) = state else {
        return Err((
            409,
            "screen guard unavailable on a structured session".into(),
        ));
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
    let list = with_pool(pool, |store| {
        store
            .list_agent_queue(target.address, include_closed, limit)
            .map_err(|err| store_error_tuple(&err))
    })?;
    let val =
        serde_json::to_value(&list).map_err(|err| (500, format!("encode queue list: {err}")))?;
    Ok(answers::answer("/api/agents/*/queue", Ok(val), BAD_REQUEST))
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
        .filter(|v| !v.is_empty())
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
        if existing.item.terminal_address == target.address.as_str()
            && existing.initial_mode == req.mode
            && existing.initial_body_sha256 == queue_body_sha256(&text)
        {
            return Ok((200, dispatch_outcome(existing.item, true, None, None)));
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
    let is_live = snap.live();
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
        return Ok((200, dispatch_outcome(item, true, None, None)));
    }
    if item.status != AgentQueueStatus::Delivering {
        return Ok((202, dispatch_outcome(item, false, None, None)));
    }
    execute_claimed_dispatch(access, &client, target.address, &snap, item, req, &text)
}

fn dispatch_outcome(
    item: AgentQueueItem,
    replayed: bool,
    delivery: Option<TuiActionOutcome>,
    interrupt: Option<TuiActionOutcome>,
) -> AgentQueueDispatchOutcome {
    let dispatched = if replayed {
        item.status == AgentQueueStatus::Delivered
    } else {
        delivery.is_some() || interrupt.is_some()
    };
    AgentQueueDispatchOutcome {
        item,
        replayed,
        dispatched,
        delivery,
        interrupt,
    }
}

fn should_claim_immediately(
    access: QueueStoreAccess<'_>,
    addr: &TerminalAddress,
    snap: &QueueState,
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
            Ok(open == 0 && (!snap.pty_busy() || req.force || req.expected_guard.is_some()))
        }
    }
}

fn complete_item(
    access: QueueStoreAccess<'_>,
    addr: &TerminalAddress,
    item_id: i64,
    label: &str,
) -> Result<AgentQueueItem, (u16, String)> {
    access.write(|s| {
        s.agent_queue_complete(addr, item_id, true, Some(label), None)
            .map_err(queue_error_tuple)
    })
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
    client: &QueueTargetClient<'_>,
    addr: &TerminalAddress,
    snap: &QueueState,
    item: AgentQueueItem,
    req: &AgentQueueDispatchRequest,
    text: &str,
) -> Result<(u16, AgentQueueDispatchOutcome), (u16, String)> {
    match item.mode {
        AgentQueueMode::Queue => Ok((202, dispatch_outcome(item, false, None, None))),
        AgentQueueMode::Auto => {
            let action = send_text_action(text, send_policy(req.expected_guard, req.force, true));
            match execute_or_requeue_if_busy(
                access,
                client,
                addr,
                item.id,
                &action,
                matches!(snap, QueueState::Screen(_)) && req.expected_guard.is_none() && !req.force,
            )? {
                Ok((done, delivery)) => {
                    Ok((200, dispatch_outcome(done, false, Some(delivery), None)))
                }
                Err(requeued) => Ok((202, dispatch_outcome(requeued, false, None, None))),
            }
        }
        AgentQueueMode::Steer | AgentQueueMode::Interrupt => {
            let is_steer = item.mode == AgentQueueMode::Steer;
            Ok((
                200,
                execute_interrupt_and_send(
                    access,
                    client,
                    &InterruptSend {
                        addr,
                        item_id: item.id,
                        plan: send_plan(
                            !is_steer || snap.pty_busy(),
                            is_steer.then_some(req.expected_guard).flatten(),
                            req.force,
                        ),
                        text,
                        label: if is_steer { "steered" } else { "interrupted" },
                    },
                )?,
            ))
        }
    }
}

fn send_text_action(text: &str, policy: SendPolicy) -> TuiAction {
    TuiAction::SendText {
        text: text.to_string(),
        policy,
        wait_timeout_ms: None,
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

fn execute_or_requeue_if_busy(
    access: QueueStoreAccess<'_>,
    client: &QueueTargetClient<'_>,
    addr: &TerminalAddress,
    item_id: i64,
    action: &TuiAction,
    requeue_on_conflict: bool,
) -> Result<Result<(AgentQueueItem, TuiActionOutcome), AgentQueueItem>, (u16, String)> {
    match client.execute(addr.as_str(), action) {
        Ok(delivery) => Ok(Ok((
            complete_item(access, addr, item_id, "delivered")?,
            delivery,
        ))),
        Err(err) if err.kind == GlobalErrorKind::StateConflict && requeue_on_conflict => {
            let requeued = access.write(|s| {
                s.agent_queue_requeue(addr, item_id)
                    .map_err(queue_error_tuple)
            })?;
            Ok(Err(requeued))
        }
        Err(err) => Err(fail_delivery(access, addr, item_id, err)),
    }
}

enum SendPlan {
    Direct { policy: SendPolicy },
    InterruptFirst { force: bool },
}

fn send_plan(interrupt: bool, guard: Option<ScreenGuard>, force: bool) -> SendPlan {
    if interrupt {
        SendPlan::InterruptFirst { force }
    } else {
        SendPlan::Direct {
            policy: send_policy(guard, force, false),
        }
    }
}

struct InterruptSend<'a> {
    addr: &'a TerminalAddress,
    item_id: i64,
    plan: SendPlan,
    text: &'a str,
    label: &'a str,
}

fn execute_interrupt_and_send(
    access: QueueStoreAccess<'_>,
    client: &QueueTargetClient<'_>,
    spec: &InterruptSend<'_>,
) -> Result<AgentQueueDispatchOutcome, (u16, String)> {
    let run = |action: &TuiAction| {
        client
            .execute(spec.addr.as_str(), action)
            .map_err(|err| fail_delivery(access, spec.addr, spec.item_id, err))
    };
    let (interrupt, policy) = match spec.plan {
        SendPlan::Direct { policy } => (None, policy),
        SendPlan::InterruptFirst { force } => (
            Some(run(&TuiAction::Interrupt {
                timeout_ms: Some(5_000),
            })?),
            send_policy(None, force, false),
        ),
    };
    let delivery = if spec.label == "interrupted" && spec.text.is_empty() {
        None
    } else {
        Some(run(&send_text_action(spec.text, policy))?)
    };
    let done = complete_item(access, spec.addr, spec.item_id, spec.label)?;
    Ok(dispatch_outcome(done, false, delivery, interrupt))
}

fn check_live_target(
    target: QueueHerdrTarget<'_>,
    expected_guard: Option<ScreenGuard>,
    force: bool,
) -> Result<(QueueTargetClient<'_>, QueueState), (u16, String)> {
    if expected_guard.is_some() && force {
        return Err((
            400,
            format!("{BAD_REQUEST}cannot combine expected_guard with force=true"),
        ));
    }
    let (client, snap, _) = inspect_live_client(target)?;
    if !snap.live() {
        return Err((409, format!("terminal {} is not live", target.address)));
    }
    Ok((client, snap))
}

pub(crate) fn promote_queue_item(
    access: QueueStoreAccess<'_>,
    target: QueueHerdrTarget<'_>,
    id: i64,
    req: &AgentQueuePromoteRequest,
) -> Result<AgentQueueDispatchOutcome, (u16, String)> {
    let (client, snap) = check_live_target(target, req.expected_guard, req.force)?;
    verify_guard(&snap, req.expected_guard)?;
    let item = access.write(|s| {
        s.agent_queue_promote(target.address, id)
            .map_err(queue_error_tuple)
    })?;
    execute_interrupt_and_send(
        access,
        &client,
        &InterruptSend {
            addr: target.address,
            item_id: item.id,
            plan: send_plan(snap.pty_busy(), req.expected_guard, req.force),
            text: &item.text,
            label: "steered",
        },
    )
}

pub(crate) fn drain_queue(
    access: QueueStoreAccess<'_>,
    target: QueueHerdrTarget<'_>,
    req: &AgentQueueDrainRequest,
) -> Result<AgentQueueDrainOutcome, (u16, String)> {
    let (client, snap) = check_live_target(target, req.expected_guard, req.force)?;
    if snap.pty_busy() && !req.force {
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
    let action = if claimed.mode == AgentQueueMode::Interrupt && claimed.text.is_empty() {
        TuiAction::Interrupt {
            timeout_ms: Some(5_000),
        }
    } else {
        send_text_action(
            &claimed.text,
            send_policy(req.expected_guard, req.force, true),
        )
    };
    match execute_or_requeue_if_busy(
        access,
        &client,
        target.address,
        claimed.id,
        &action,
        matches!(snap, QueueState::Screen(_)) && req.expected_guard.is_none() && !req.force,
    )? {
        Ok((done, delivery)) => Ok(AgentQueueDrainOutcome {
            drained: true,
            reason: None,
            item: Some(done),
            delivery: Some(delivery),
        }),
        Err(requeued) => Ok(AgentQueueDrainOutcome {
            drained: false,
            reason: Some("agent_busy".to_string()),
            item: Some(requeued),
            delivery: None,
        }),
    }
}

fn empty_drain(reason: &str) -> AgentQueueDrainOutcome {
    AgentQueueDrainOutcome {
        drained: false,
        reason: Some(reason.to_string()),
        item: None,
        delivery: None,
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
            Err(err) => {
                let (bridge, node, local) = remote_bridge_for(target, err)?;
                bridge.events_with_origin(
                    node,
                    local,
                    DiscoveryScope::All,
                    limit,
                    req.after_key.as_deref(),
                )?
            }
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

fn queue_item_op_bytes(
    human: &Arc<RoleConnPool>,
    label: &str,
    op: impl FnOnce(&PostgresStore) -> Result<AgentQueueItem, AgentQueueError>,
) -> Result<(u16, Value), (u16, String)> {
    let item = with_pool(human, |s| op(s).map_err(queue_error_tuple))?;
    serialize_json(200, json!({ "item": item }), label)
}

pub(super) fn edit_queue_item_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
    raw_body: &[u8],
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentQueueEditRequest = parse_required_json(raw_body, "agent queue edit")?;
    queue_item_op_bytes(human, "edited queue item", |s| {
        s.agent_queue_edit(target.address, id, &req.text)
    })
}

pub(super) fn reorder_queue_item_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
    raw_body: &[u8],
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentQueueReorderRequest = parse_required_json(raw_body, "agent queue reorder")?;
    let (item, items) = with_pool(human, |s| {
        s.agent_queue_reorder(target.address, id, req.before_id)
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
    serialize_json(
        200,
        promote_queue_item(QueueStoreAccess::WritePool(human), target, id, &req)?,
        "promoted queue item",
    )
}

pub(super) fn cancel_queue_item_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
) -> Result<(u16, Value), (u16, String)> {
    queue_item_op_bytes(human, "cancelled queue item", |s| {
        s.agent_queue_cancel(target.address, id)
    })
}

pub(super) fn requeue_queue_item_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    id: i64,
) -> Result<(u16, Value), (u16, String)> {
    queue_item_op_bytes(human, "requeued queue item", |s| {
        s.agent_queue_requeue(target.address, id)
    })
}

pub(super) fn drain_queue_bytes(
    pools: QueuePools<'_>,
    target: QueueHerdrTarget<'_>,
    raw_body: &[u8],
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentQueueDrainRequest = parse_optional_json(raw_body, "agent queue drain")?;
    serialize_json(
        200,
        drain_queue(QueueStoreAccess::Pooled(pools), target, &req)?,
        "queue drain outcome",
    )
}

pub(super) fn sync_events_bytes(
    human: &Arc<RoleConnPool>,
    target: QueueHerdrTarget<'_>,
    raw_body: &[u8],
) -> Result<(u16, Value), (u16, String)> {
    let req: AgentEventsSyncRequest = parse_optional_json(raw_body, "agent events sync")?;
    serialize_json(
        200,
        sync_agent_events(QueueStoreAccess::WritePool(human), target, &req)?,
        "AgentLedgerSyncSummary",
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::serve::auth_token;
    use crate::serve::tests::{
        MockAgentServerState, execution_starts, in_test_schema, raw_method, short_uds_sock_dir,
        spawn_mock_agent_uds, stop_mock_agent_uds, with_live_viewer_server_with_agent_socket,
    };

    #[test]
    fn structured_queue_uses_inventory_without_a_screen_or_preemptive_interrupt() {
        use super::{
            QueueHerdrTarget, QueueState, ScreenGuard, TerminalAddress, inspect_live_client,
            verify_guard,
        };
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bridge = crate::serve::attach::GatewayBridgeClient::from_config(
            crate::config::GatewayAdminBridgeConfig {
                url: format!("http://{}", listener.local_addr().unwrap()),
                token: crate::config::SecretString::new("test-queue"),
            },
        )
        .unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 4096];
            let n = stream.read(&mut buf).unwrap();
            assert!(buf[..n].starts_with(b"GET /internal/v1/terminals?"));
            let body = json!({"terminals":[{"address":"orb/t1","origin":{"kind":"external"},
                "state":{"state":"live","pid":7},"cwd":"","title":"","argv":[],"labels":{},
                "cols":80,"rows":24,"agent_status":"working","turn":1,"keep":true,"structured_driver":true}]}).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let (_, state, _) = inspect_live_client(QueueHerdrTarget {
            address: &TerminalAddress::parse("orb/t1").unwrap(),
            agent_socket: Some(std::path::Path::new("/no-spawn-socket/absent.sock")),
            discovery_env: &spawn_host::HerdrDiscoveryEnv::default(),
            gateway_bridge: Some(&bridge),
        })
        .unwrap();
        server.join().unwrap();
        assert!(matches!(state, QueueState::Structured) && state.live() && !state.pty_busy());
        assert_eq!(
            verify_guard(&state, Some(ScreenGuard::from_raw(1)))
                .unwrap_err()
                .0,
            409
        );
    }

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
