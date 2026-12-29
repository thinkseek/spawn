//! Structured driver traffic shares the authenticated bridge and its bounded ACK waiters.
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::{Condvar, Mutex, PoisonError, Weak, mpsc};
use std::time::Instant;

use super::{
    Arc, BridgeFrame, BridgeInner, BridgeRpcCommand, BridgeRpcError, BridgeRpcResult, Duration,
    ListenerState, NodeLoopState, NodeSession, NodeTerminalSummary, SessionCmd, TerminalBridge,
    WaiterAnswer, lock, rpc_err, thread,
};
use crate::dbpool::PgPool;
use serde_json::{Value, json};
use spawn_core::command::{CommandAction, NamedKey};
use spawn_node_proto::terminal_bridge::{RuntimeFrame, TurnDisposition, encode_bridge_frame};

const SHARD_WORKERS: usize = 4;
const SHARD_QUEUE_CAP: usize = 64;
const DISPATCH_WORKERS: usize = 4;
const DISPATCH_QUEUE_CAP: usize = 64;
const MAX_RETRY_TIMERS: usize = 256;
const LISTENER_STARTUP_WAIT: Duration = Duration::from_secs(10);

enum Submission {
    Input(String),
    Followup(String),
    Interrupt,
}

enum ShardJob {
    Bind {
        session: Arc<NodeSession>,
        local: String,
        binding: Value,
    },
    Item {
        session: Arc<NodeSession>,
        data: Value,
    },
    Request {
        session: Arc<NodeSession>,
        session_id: String,
        call_id: String,
        data: Value,
    },
}

struct DispatchJob {
    sid: String,
    rebind: bool,
}

struct RetryQueue {
    items: BinaryHeap<Reverse<(Instant, String)>>,
    stop: bool,
}

#[derive(Default)]
pub(super) struct ListenerStartup {
    pub(super) generation: u64,
    pub(super) completed: u64,
    pub(super) succeeded: bool,
}

pub(super) struct ListenerStartupGuard<'a> {
    pub(super) startup: Arc<(Mutex<ListenerStartup>, Condvar)>,
    pub(super) listener: &'a Mutex<ListenerState>,
    pub(super) mine: u64,
    pub(super) committed: bool,
}

impl ListenerStartupGuard<'_> {
    fn settle(&mut self, succeeded: bool) {
        let (mu, cv) = &*self.startup;
        let mut wait = lock(mu);
        if !succeeded {
            *lock(self.listener) = ListenerState::None;
        }
        wait.completed = self.mine;
        wait.succeeded = succeeded;
        self.committed = true;
        cv.notify_all();
    }
}

impl Drop for ListenerStartupGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.settle(false);
        }
    }
}

pub(super) fn wait_for_listener_start<'a>(
    mut wait: std::sync::MutexGuard<'a, ListenerStartup>,
    cv: &Condvar,
    target: u64,
    timeout: Duration,
) -> Option<std::sync::MutexGuard<'a, ListenerStartup>> {
    let deadline = Instant::now() + timeout;
    while wait.completed < target {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let (guard, _) = cv
            .wait_timeout(wait, left)
            .unwrap_or_else(PoisonError::into_inner);
        wait = guard;
    }
    Some(wait)
}

pub(super) struct RuntimePool {
    shards: Vec<mpsc::SyncSender<ShardJob>>,
    dispatch: mpsc::SyncSender<DispatchJob>,
    retries: Arc<(Mutex<RetryQueue>, Condvar)>,
    startup: Arc<(Mutex<ListenerStartup>, Condvar)>,
}

impl RuntimePool {
    fn start(weak: Weak<BridgeInner>) -> Self {
        let mut shards = Vec::with_capacity(SHARD_WORKERS);
        for idx in 0..SHARD_WORKERS {
            let (tx, rx) = mpsc::sync_channel::<ShardJob>(SHARD_QUEUE_CAP);
            let inner_weak = Weak::clone(&weak);
            let _ = thread::Builder::new()
                .name(format!("bridge-rt-{idx}"))
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        let Some(inner) = inner_weak.upgrade() else {
                            break;
                        };
                        run_shard_job(&inner, job);
                    }
                });
            shards.push(tx);
        }

        let (dispatch_tx, dispatch_rx) = mpsc::sync_channel::<DispatchJob>(DISPATCH_QUEUE_CAP);
        let dispatch_rx = Arc::new(Mutex::new(dispatch_rx));
        for idx in 0..DISPATCH_WORKERS {
            let rx = Arc::clone(&dispatch_rx);
            let inner_weak = Weak::clone(&weak);
            let _ = thread::Builder::new()
                .name(format!("bridge-disp-{idx}"))
                .spawn(move || {
                    loop {
                        let job = {
                            let guard = lock(&rx);
                            guard.recv()
                        };
                        let Ok(job) = job else {
                            break;
                        };
                        let Some(inner) = inner_weak.upgrade() else {
                            break;
                        };
                        TerminalBridge { inner }.run_dispatch_pending(&job.sid, job.rebind);
                    }
                });
        }

        let retries = Arc::new((
            Mutex::new(RetryQueue {
                items: BinaryHeap::new(),
                stop: false,
            }),
            Condvar::new(),
        ));
        let timer_state = Arc::clone(&retries);
        let timer_weak = weak;
        let _ = thread::Builder::new()
            .name("bridge-rt-timer".into())
            .spawn(move || {
                let (mu, cv) = &*timer_state;
                let mut q = lock(mu);
                loop {
                    if q.stop {
                        break;
                    }
                    let Some(&Reverse((due, _))) = q.items.peek() else {
                        q = cv
                            .wait(q)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        continue;
                    };
                    let now = Instant::now();
                    if due <= now {
                        let Some(Reverse((_, sid))) = q.items.pop() else {
                            continue;
                        };
                        drop(q);
                        if let Some(inner) = timer_weak.upgrade() {
                            inner.enqueue_dispatch(sid, false);
                        } else {
                            break;
                        }
                        q = lock(mu);
                    } else {
                        let (guard, _) = cv
                            .wait_timeout(q, due.saturating_duration_since(now))
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        q = guard;
                    }
                }
            });

        Self {
            shards,
            dispatch: dispatch_tx,
            retries,
            startup: Arc::new((Mutex::new(ListenerStartup::default()), Condvar::new())),
        }
    }

    fn send_shard(
        &self,
        session_id: u64,
        job: ShardJob,
    ) -> Result<(), mpsc::TrySendError<ShardJob>> {
        let idx = usize::try_from(session_id % (self.shards.len() as u64)).unwrap_or(0);
        self.shards[idx].try_send(job)
    }

    fn send_dispatch(&self, sid: String, rebind: bool) {
        let _ = self.dispatch.try_send(DispatchJob { sid, rebind });
    }

    fn schedule_retry(&self, delay: Duration, sid: String) {
        let (mu, cv) = &*self.retries;
        let mut q = lock(mu);
        if !q.stop && q.items.len() < MAX_RETRY_TIMERS {
            q.items.push(Reverse((Instant::now() + delay, sid)));
            cv.notify_one();
        }
    }
}

impl Drop for RuntimePool {
    fn drop(&mut self) {
        let (mu, cv) = &*self.retries;
        let mut q = lock(mu);
        q.stop = true;
        q.items.clear();
        cv.notify_all();
    }
}

fn run_shard_job(inner: &Arc<BridgeInner>, job: ShardJob) {
    match job {
        ShardJob::Bind {
            session,
            local,
            binding: bind_val,
        } => {
            if inner.listen().is_none() {
                return;
            }
            let Ok(reply) = inner.ledger(&session, &bind_val) else {
                return;
            };
            let Some(sid) = reply["session_id"].as_str() else {
                return;
            };
            let updated = {
                let mut reg = lock(&inner.registry);
                let is_current = reg
                    .sessions_by_name
                    .get(&session.node_name)
                    .is_some_and(|c| c.session_id == session.session_id);
                if is_current
                    && let Some(inv) = reg.inventories.get_mut(&session.node_name)
                    && inv.session_id == session.session_id
                    && let Some(term) = inv
                        .terminals
                        .iter_mut()
                        .find(|t| t.local == local && t.structured_driver && binding(t) == bind_val)
                {
                    term.labels.insert("spawn_session_id".into(), sid.into());
                    true
                } else {
                    false
                }
            };
            if updated {
                inner.enqueue_dispatch(sid.to_string(), true);
            }
        }
        ShardJob::Item { session, data } => {
            if inner.ledger(&session, &data).is_err() {
                session.send_cmd(SessionCmd::Shutdown);
            }
        }
        ShardJob::Request {
            session,
            session_id,
            call_id,
            data,
        } => {
            let (result, error) = match inner.ledger(&session, &data) {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e.message)),
            };
            session.send_cmd(SessionCmd::SendFrame(BridgeFrame::Runtime(
                RuntimeFrame::Response {
                    session_id,
                    call_id,
                    ok: error.is_none(),
                    result,
                    error,
                },
            )));
        }
    }
}

fn ack_key(session: &str, msg: &str) -> String {
    format!("turn:{session}\0{msg}")
}

fn runtime_ledger_unavailable_err() -> BridgeRpcError {
    rpc_err(503, "runtime_unavailable", "runtime ledger unavailable")
}

fn runtime_refused_err() -> BridgeRpcError {
    rpc_err(
        403,
        "runtime_refused",
        "invalid runtime operation or stale lease",
    )
}

impl BridgeInner {
    fn ledger(&self, node: &NodeSession, frame: &Value) -> Result<Value, BridgeRpcError> {
        let mut db = self
            .runtime
            .as_ref()
            .ok_or_else(runtime_ledger_unavailable_err)?
            .acquire()
            .map_err(|_| runtime_ledger_unavailable_err())?;
        db.get()
            .node_gw_runtime(&node.node_id, &node.boot_id, frame)
            .map_err(|_| {
                db.discard();
                runtime_refused_err()
            })
    }

    pub(super) fn listener_alive(&self) -> bool {
        let state = lock(&self.listener);
        matches!(&*state, ListenerState::Running(t) if !t.is_finished())
    }

    fn enqueue_shard(
        &self,
        session_id: u64,
        job: ShardJob,
    ) -> Result<(), mpsc::TrySendError<ShardJob>> {
        let guard = lock(&self.runtime_pool);
        match guard.as_ref() {
            Some(pool) => pool.send_shard(session_id, job),
            None => Err(mpsc::TrySendError::Disconnected(job)),
        }
    }

    fn enqueue_dispatch(&self, sid: String, rebind: bool) {
        if let Some(pool) = lock(&self.runtime_pool).as_ref() {
            pool.send_dispatch(sid, rebind);
        }
    }

    fn schedule_retry(&self, delay: Duration, sid: String) {
        if let Some(pool) = lock(&self.runtime_pool).as_ref() {
            pool.schedule_retry(delay, sid);
        }
    }

    pub(super) fn listen(self: &Arc<Self>) -> Option<bool> {
        let pool = self.runtime.as_ref()?;
        let startup = lock(&self.runtime_pool)
            .as_ref()
            .map(|pool| Arc::clone(&pool.startup))?;
        let (mu, cv) = &*startup;
        let mut wait = lock(mu);
        loop {
            let mine = {
                let mut state = lock(&self.listener);
                match &*state {
                    ListenerState::Running(t) if !t.is_finished() => return Some(false),
                    ListenerState::Starting => None,
                    ListenerState::Running(_) | ListenerState::None => {
                        *state = ListenerState::Starting;
                        wait.generation = wait.generation.wrapping_add(1);
                        Some(wait.generation)
                    }
                }
            };
            let Some(mine) = mine else {
                let target = wait.generation;
                wait = wait_for_listener_start(wait, cv, target, LISTENER_STARTUP_WAIT)?;
                if wait.completed == target {
                    return wait.succeeded.then_some(false);
                }
                continue;
            };
            let mut guard = ListenerStartupGuard {
                startup: Arc::clone(&startup),
                listener: &self.listener,
                mine,
                committed: false,
            };
            drop(wait);
            let spawned = pool
                .acquire()
                .ok()
                .and_then(|db| db.get().listen_runtime().ok())
                .map(|mut events| {
                    let weak = Arc::downgrade(self);
                    thread::Builder::new()
                        .name("bridge-rt-listen".into())
                        .spawn(move || {
                            while weak.strong_count() > 0 {
                                let Ok(notice) = events.next_session(Duration::from_secs(2)) else {
                                    break;
                                };
                                let (Some(sid), Some(inner)) = (notice, weak.upgrade()) else {
                                    continue;
                                };
                                inner.enqueue_dispatch(sid, false);
                            }
                        })
                });
            let ok = match spawned {
                Some(Ok(handle)) => {
                    *lock(&self.listener) = ListenerState::Running(handle);
                    true
                }
                Some(Err(_)) | None => false,
            };
            guard.settle(ok);
            return ok.then_some(true);
        }
    }
}

impl TerminalBridge {
    pub(crate) fn with_runtime(mut self, pool: Arc<PgPool>) -> Self {
        Arc::get_mut(&mut self.inner).expect("new bridge").runtime = Some(pool);
        let rt_pool = RuntimePool::start(Arc::downgrade(&self.inner));
        *lock(&self.inner.runtime_pool) = Some(rt_pool);
        self
    }

    fn run_dispatch_pending(&self, sid: &str, rebind: bool) {
        let node = {
            let reg = lock(&self.inner.registry);
            reg.inventories.iter().find_map(|(name, inv)| {
                inv.terminals.iter().find(|t| {
                    t.structured_driver
                        && t.labels.get("spawn_session_id").is_some_and(|s| s == sid)
                        && reg.fresh_terminal(name, &t.local).is_some()
                })?;
                reg.sessions_by_name.get(name).cloned()
            })
        };
        let Some(node) = node else {
            return;
        };
        let Ok(cmd) = self
            .inner
            .ledger(&node, &json!({"type":"claim","session_id":sid}))
        else {
            return;
        };
        // A gateway restart can leave an in-flight lease. Arm once at its
        // expiry, without scanning the queue or racing an outstanding ACK.
        if rebind && let Some(ms) = cmd["retry_ms"].as_u64() {
            self.inner
                .schedule_retry(Duration::from_millis(ms), sid.to_owned());
        }
        let Some(id) = cmd["id"].as_i64() else {
            return;
        };
        let action = serde_json::from_value::<CommandAction>(cmd["action"].clone());
        let submission = match action {
            Ok(CommandAction::Input { text, tags }) => {
                Ok(if tags.iter().any(|s| s == "followup") {
                    Submission::Followup(text)
                } else {
                    Submission::Input(text)
                })
            }
            Ok(
                CommandAction::Stop {}
                | CommandAction::Key {
                    key: NamedKey::Escape,
                },
            ) => Ok(Submission::Interrupt),
            _ => Err(rpc_err(
                400,
                "invalid_params",
                "unsupported runtime command",
            )),
        };
        let response = submission.and_then(|input| {
            self.turn(
                &node,
                sid,
                cmd["turn_id"].as_str(),
                format!("cmd_{id}"),
                input,
                Duration::from_secs(10),
            )
        });
        let _ = self.inner.ledger(
            &node,
            &json!({"type":"finish","session_id":sid,"id":id,
            "attempt":cmd["attempt"],"error":response.err().map(|e|e.message)}),
        );
    }

    fn turn(
        &self,
        node: &Arc<NodeSession>,
        session: &str,
        turn: Option<&str>,
        msg_id: String,
        input: Submission,
        timeout: Duration,
    ) -> Result<TurnDisposition, BridgeRpcError> {
        let session_id = session.to_owned();
        let interrupt = matches!(input, Submission::Interrupt);
        let key = ack_key(
            session,
            if interrupt {
                turn.unwrap_or_default()
            } else {
                &msg_id
            },
        );
        let frame = BridgeFrame::Runtime(match (turn, input) {
            (Some(turn), Submission::Input(text)) => RuntimeFrame::Steer {
                session_id,
                turn_id: turn.into(),
                msg_id,
                text,
            },
            (_, Submission::Input(text) | Submission::Followup(text)) => RuntimeFrame::Followup {
                session_id,
                msg_id,
                text,
            },
            (Some(turn), Submission::Interrupt) => RuntimeFrame::Interrupt {
                session_id,
                turn_id: turn.into(),
                reason: "interrupt".into(),
            },
            (None, Submission::Interrupt) => return Err(rpc_err(409, "no_turn", "no active turn")),
        });
        encode_bridge_frame(&frame)
            .map_err(|_| rpc_err(400, "invalid_params", "invalid runtime command"))?;
        match self.dispatch_to_session(node, &key, frame, timeout)? {
            WaiterAnswer::Turn(TurnDisposition::Rejected, why) => Err(rpc_err(
                409,
                "rejected",
                why.as_deref()
                    .map_or_else(|| "driver refused".into(), spawn_core::redact::redact),
            )),
            WaiterAnswer::Turn(d, _) if (d == TurnDisposition::Interrupted) == interrupt => Ok(d),
            WaiterAnswer::Err(e) => Err(e),
            _ => Err(rpc_err(502, "internal", "unexpected turn receipt")),
        }
    }

    pub(super) fn structured_rpc(
        &self,
        name: &str,
        local: &str,
        command: &BridgeRpcCommand,
        timeout: Duration,
    ) -> Option<Result<BridgeRpcResult, BridgeRpcError>> {
        let input = match command {
            BridgeRpcCommand::Send { text, .. } => Submission::Input(text.clone()),
            BridgeRpcCommand::Interrupt { .. } => Submission::Interrupt,
            _ => return None,
        };
        let (node, t) = {
            let reg = lock(&self.inner.registry);
            let t = reg
                .fresh_terminal(name, local)
                .filter(|t| t.structured_driver)?;
            (reg.sessions_by_name.get(name)?.clone(), t.clone())
        };
        Some((|| {
            let info = self.inner.ledger(&node, &binding(&t))?;
            let sid = info["session_id"]
                .as_str()
                .ok_or_else(|| rpc_err(403, "unbound", "unbound session"))?;
            let disposition = self.turn(
                &node,
                sid,
                info["turn_id"].as_str(),
                self.inner.next_ident("rpc_turn_"),
                input,
                timeout,
            )?;
            if disposition == TurnDisposition::Queued
                && matches!(info["phase"].as_str(), Some("blocked" | "waiting"))
            {
                self.inner
                    .ledger(&node, &json!({"type":"resume","session_id":sid}))?;
            }
            Ok(match disposition {
                TurnDisposition::Interrupted => BridgeRpcResult::Interrupt {
                    outcome: "stopped".into(),
                    key: None,
                },
                _ => BridgeRpcResult::Send {
                    status: Some(
                        if disposition == TurnDisposition::Steered {
                            "steered"
                        } else {
                            "queued"
                        }
                        .into(),
                    ),
                    turn: t.turn,
                    started: None,
                },
            })
        })())
    }
}

fn binding(t: &NodeTerminalSummary) -> Value {
    json!({"type":"bind","job_id":t.labels.get("spawn_job_id").unwrap_or(&t.local),"epoch":t.labels.get("spawn_job_epoch")})
}

impl NodeLoopState {
    // Recover pending commands once on attach or listener restart. Ordinary
    // inventory refreshes preserve cached bindings without hitting PG.
    pub(super) fn prepare_runtime_bindings(
        &self,
        terminals: &mut [NodeTerminalSummary],
    ) -> Vec<(String, Value)> {
        if self.inner.runtime.is_none() {
            return Vec::new();
        }
        let listener_alive = self.inner.listener_alive();
        let reg = lock(&self.inner.registry);
        let mut to_bind = Vec::new();
        for t in terminals {
            if !t.structured_driver {
                continue;
            }
            t.labels.remove("spawn_session_id");
            let bind_val = binding(t);
            if listener_alive
                && let Some(old) = reg.fresh_terminal(&self.session.node_name, &t.local)
                && old.structured_driver
                && binding(old) == bind_val
                && let Some(sid) = old.labels.get("spawn_session_id")
            {
                t.labels.insert("spawn_session_id".into(), sid.clone());
                continue;
            }
            to_bind.push((t.local.clone(), bind_val));
        }
        to_bind
    }

    pub(super) fn enqueue_runtime_bindings(&self, to_bind: Vec<(String, Value)>) {
        for (local, bind_val) in to_bind {
            let _ = self.inner.enqueue_shard(
                self.session.session_id,
                ShardJob::Bind {
                    session: Arc::clone(&self.session),
                    local,
                    binding: bind_val,
                },
            );
        }
    }

    pub(super) fn runtime_frame(&mut self, frame: RuntimeFrame) -> bool {
        match &frame {
            RuntimeFrame::Ack {
                session_id,
                msg_id,
                disposition,
                reason,
            } => {
                self.send_waiter(
                    &ack_key(session_id, msg_id),
                    WaiterAnswer::Turn(*disposition, reason.clone()),
                );
            }
            RuntimeFrame::Item { .. } | RuntimeFrame::Request { .. } => {
                let Ok(mut data) = serde_json::to_value(&frame) else {
                    return false;
                };
                if let Some(body) = data.get_mut("item") {
                    spawn_core::redact::redact_strings(body);
                }
                if let Some(body) = data.get_mut("arguments") {
                    spawn_core::redact::redact_strings(body);
                }
                match frame {
                    RuntimeFrame::Item { .. } => {
                        return self
                            .inner
                            .enqueue_shard(
                                self.session.session_id,
                                ShardJob::Item {
                                    session: Arc::clone(&self.session),
                                    data,
                                },
                            )
                            .is_ok();
                    }
                    RuntimeFrame::Request {
                        session_id,
                        call_id,
                        ..
                    } => {
                        if let Err(err) = self.inner.enqueue_shard(
                            self.session.session_id,
                            ShardJob::Request {
                                session: Arc::clone(&self.session),
                                session_id: session_id.clone(),
                                call_id: call_id.clone(),
                                data,
                            },
                        ) {
                            let msg = match err {
                                mpsc::TrySendError::Full(_) => "runtime worker queue busy",
                                mpsc::TrySendError::Disconnected(_) => "runtime ledger unavailable",
                            };
                            self.enqueue_bridge_json(&BridgeFrame::Runtime(
                                RuntimeFrame::Response {
                                    session_id,
                                    call_id,
                                    ok: false,
                                    result: None,
                                    error: Some(msg.to_string()),
                                },
                            ));
                        }
                    }
                    _ => unreachable!(),
                }
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use spawn_node_proto::terminal_bridge::McpToolName;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn runtime_ledger_unavailable_triple_is_pinned() {
        let err = runtime_ledger_unavailable_err();
        assert_eq!(err.status, 503);
        assert_eq!(err.kind, "runtime_unavailable");
        assert_eq!(err.message, "runtime ledger unavailable");
    }

    #[test]
    fn runtime_refused_triple_is_pinned() {
        // Produced by the `ledger()` SQL-failure arm; extracted into a helper
        // mirroring `runtime_ledger_unavailable_err()` so the triple is
        // observable without a live PostgreSQL pool.
        let err = runtime_refused_err();
        assert_eq!(err.status, 403);
        assert_eq!(err.kind, "runtime_refused");
        assert_eq!(err.message, "invalid runtime operation or stale lease");
    }

    #[test]
    fn runtime_mcp_failure_frame_serializes_as_plain_response() {
        for message in ["runtime worker queue busy", "runtime ledger unavailable"] {
            let frame = RuntimeFrame::Response {
                session_id: "session-1".into(),
                call_id: "call-1".into(),
                ok: false,
                result: None,
                error: Some(message.into()),
            };
            let bytes = encode_bridge_frame(&BridgeFrame::Runtime(frame)).unwrap();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["type"], "mcp.response");
            assert_eq!(value["session_id"], "session-1");
            assert_eq!(value["call_id"], "call-1");
            assert_eq!(value["ok"], false);
            assert!(value["result"].is_null());
            assert_eq!(value["error"], message);
            // The `Runtime` bridge variant is untagged: no outer `kind` tag.
            assert!(value.get("kind").is_none());
            assert_eq!(
                String::from_utf8(bytes).unwrap(),
                format!(
                    r#"{{"type":"mcp.response","session_id":"session-1","call_id":"call-1","ok":false,"result":null,"error":"{message}"}}"#
                )
            );
        }
    }

    fn test_node_session() -> Arc<NodeSession> {
        let (wake_tx, _wake_rx) = UnixStream::pair().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        Arc::new(NodeSession {
            session_id: 7,
            node_id: "a".repeat(64),
            boot_id: "b".repeat(32),
            node_name: "node1".into(),
            cmd_tx,
            wake_tx: Mutex::new(wake_tx),
            write_mu: Mutex::new(()),
            stop: AtomicBool::new(false),
        })
    }

    fn test_loop_state(inner: Arc<BridgeInner>, session: Arc<NodeSession>) -> NodeLoopState {
        let (socket, _peer) = UnixStream::pair().unwrap();
        NodeLoopState {
            inner,
            session,
            ws_sock: Box::new(socket),
            ws_rx: super::super::WsDecoder::new(Vec::new()),
            ws_out: super::super::WsOutbox::new(),
            streams: std::collections::HashMap::new(),
            pending_streams: std::collections::HashMap::new(),
            dirty_tx_streams: Vec::new(),
            last_rx: Instant::now(),
            last_ping: Instant::now(),
        }
    }

    fn request_job(session: &Arc<NodeSession>) -> ShardJob {
        ShardJob::Request {
            session: Arc::clone(session),
            session_id: "session-1".into(),
            call_id: "fill".into(),
            data: json!({"type": "mcp.request"}),
        }
    }

    /// A pool whose shard channels have receivers but no worker threads, so
    /// `try_send` deterministically reports `Full` once the cap is reached.
    /// The receivers are returned to keep the channels connected for the test.
    fn parked_runtime_pool() -> (RuntimePool, Vec<mpsc::Receiver<ShardJob>>) {
        let mut shards = Vec::with_capacity(SHARD_WORKERS);
        let mut receivers = Vec::with_capacity(SHARD_WORKERS);
        for _ in 0..SHARD_WORKERS {
            let (tx, rx) = mpsc::sync_channel::<ShardJob>(SHARD_QUEUE_CAP);
            shards.push(tx);
            receivers.push(rx);
        }
        let (dispatch, _dispatch_rx) = mpsc::sync_channel::<DispatchJob>(DISPATCH_QUEUE_CAP);
        let retries = Arc::new((
            Mutex::new(RetryQueue {
                items: BinaryHeap::new(),
                stop: false,
            }),
            Condvar::new(),
        ));
        (
            RuntimePool {
                shards,
                dispatch,
                retries,
                startup: Arc::new((Mutex::new(ListenerStartup::default()), Condvar::new())),
            },
            receivers,
        )
    }

    fn decode_first_text_frame(state: &NodeLoopState) -> Value {
        let frame = state
            .ws_out
            .frames
            .front()
            .expect("one queued websocket frame");
        assert_eq!(frame[0] & 0x0f, 1, "server frame must be text opcode");
        assert_eq!(frame[1] & 0x80, 0, "server frames are unmasked");
        let (length, offset) = match frame[1] & 0x7f {
            n @ 0..=125 => (n as usize, 2),
            126 => (u16::from_be_bytes([frame[2], frame[3]]) as usize, 4),
            127 => {
                let mut wide = [0u8; 8];
                wide.copy_from_slice(&frame[2..10]);
                (usize::try_from(u64::from_be_bytes(wide)).unwrap(), 10)
            }
            n => panic!("unexpected websocket length encoding {n}"),
        };
        serde_json::from_slice(&frame[offset..offset + length]).unwrap()
    }

    fn assert_mcp_failure(value: &Value, session_id: &str, call_id: &str, error: &str) {
        assert_eq!(value["type"], "mcp.response");
        assert_eq!(value["session_id"], session_id);
        assert_eq!(value["call_id"], call_id);
        assert_eq!(value["ok"], false);
        assert!(value["result"].is_null());
        assert_eq!(value["error"], error);
        assert!(
            value.get("kind").is_none(),
            "runtime response frames carry no outer kind tag: {value}"
        );
    }

    #[test]
    fn runtime_frame_shard_send_failures_emit_the_documented_error_strings() {
        // Disconnected: no runtime pool wired, so `enqueue_shard` returns
        // `TrySendError::Disconnected`.
        let bridge = TerminalBridge::new();
        let inner = Arc::clone(&bridge.inner);
        let session = test_node_session();
        let mut state = test_loop_state(Arc::clone(&inner), Arc::clone(&session));
        assert!(state.runtime_frame(RuntimeFrame::Request {
            session_id: "session-1".into(),
            call_id: "call-disconnected".into(),
            tool: McpToolName::SpawnReadThread,
            arguments: serde_json::Map::new(),
        }));
        let value = decode_first_text_frame(&state);
        assert_mcp_failure(
            &value,
            "session-1",
            "call-disconnected",
            "runtime ledger unavailable",
        );

        // Full: fill the shard selected by the session id (7 % 4) to capacity;
        // the next request must take the `Full` arm.
        let bridge = TerminalBridge::new();
        let inner = Arc::clone(&bridge.inner);
        let (pool, _shard_receivers) = parked_runtime_pool();
        *lock(&inner.runtime_pool) = Some(pool);
        let session = test_node_session();
        let mut queued = 0;
        while let Ok(()) = inner.enqueue_shard(session.session_id, request_job(&session)) {
            queued += 1;
        }
        assert_eq!(queued, SHARD_QUEUE_CAP);

        let mut state = test_loop_state(Arc::clone(&inner), Arc::clone(&session));
        assert!(state.runtime_frame(RuntimeFrame::Request {
            session_id: "session-2".into(),
            call_id: "call-busy".into(),
            tool: McpToolName::SpawnReport,
            arguments: serde_json::Map::new(),
        }));
        let value = decode_first_text_frame(&state);
        assert_mcp_failure(
            &value,
            "session-2",
            "call-busy",
            "runtime worker queue busy",
        );
    }
}
