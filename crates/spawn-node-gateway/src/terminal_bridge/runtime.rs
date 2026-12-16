//! Structured driver traffic shares the authenticated bridge and its bounded ACK waiters.
use super::{
    Arc, BridgeFrame, BridgeInner, BridgeRpcCommand, BridgeRpcError, BridgeRpcResult, Duration,
    NodeLoopState, NodeSession, NodeTerminalSummary, TerminalBridge, WaiterAnswer, lock, rpc_err,
    thread,
};
use crate::dbpool::PgPool;
use serde_json::{Value, json};
use spawn_core::command::{CommandAction, NamedKey};
use spawn_node_proto::terminal_bridge::{RuntimeFrame, TurnDisposition, encode_bridge_frame};

enum Submission {
    Input(String),
    Followup(String),
    Interrupt,
}

fn ack_key(session: &str, msg: &str) -> String {
    format!("turn:{session}\0{msg}")
}

impl BridgeInner {
    fn ledger(&self, node: &NodeSession, frame: &Value) -> Result<Value, BridgeRpcError> {
        let unavailable = || rpc_err(503, "runtime_unavailable", "runtime ledger unavailable");
        let mut db = self
            .runtime
            .as_ref()
            .ok_or_else(unavailable)?
            .acquire()
            .map_err(|_| unavailable())?;
        db.get()
            .node_gw_runtime(&node.node_id, &node.boot_id, frame)
            .map_err(|_| {
                db.discard();
                rpc_err(
                    403,
                    "runtime_refused",
                    "invalid runtime operation or stale lease",
                )
            })
    }

    fn listen(self: &Arc<Self>) -> Option<bool> {
        let mut thread = lock(&self.listener);
        if thread.as_ref().is_some_and(|t| !t.is_finished()) {
            return Some(false);
        }
        let pool = self.runtime.as_ref()?;
        let Ok(mut events) = pool
            .acquire()
            .and_then(|db| db.get().listen_runtime().map_err(|e| e.to_string()))
        else {
            return None;
        };
        let weak = Arc::downgrade(self);
        *thread = Some(thread::spawn(move || {
            while weak.strong_count() > 0 {
                let Ok(notice) = events.next_session(Duration::from_secs(2)) else {
                    break;
                };
                let (Some(sid), Some(inner)) = (notice, weak.upgrade()) else {
                    continue;
                };
                let bridge = TerminalBridge { inner };
                bridge.dispatch_pending(&sid, false);
            }
        }));
        Some(true)
    }
}

impl TerminalBridge {
    pub(crate) fn with_runtime(mut self, pool: Arc<PgPool>) -> Self {
        Arc::get_mut(&mut self.inner).expect("new bridge").runtime = Some(pool);
        self
    }

    pub(super) fn dispatch_pending(&self, sid: &str, rebind: bool) {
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
            let weak = Arc::downgrade(&self.inner);
            let sid = sid.to_owned();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(ms));
                if let Some(inner) = weak.upgrade() {
                    TerminalBridge { inner }.dispatch_pending(&sid, false);
                }
            });
        }
        let Some(id) = cmd["id"].as_i64() else {
            return;
        };
        let bridge = Self {
            inner: Arc::clone(&self.inner),
        };
        let sid = sid.to_owned();
        thread::spawn(move || {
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
                bridge.turn(
                    &node,
                    &sid,
                    cmd["turn_id"].as_str(),
                    format!("cmd_{id}"),
                    input,
                    Duration::from_secs(10),
                )
            });
            let _ = bridge.inner.ledger(
                &node,
                &json!({"type":"finish","session_id":sid,"id":id,
                "attempt":cmd["attempt"],"error":response.err().map(|e|e.message)}),
            );
        });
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
    // inventory refreshes never query the queue or the mailbox.
    pub(super) fn bind_runtime(&self, t: &mut NodeTerminalSummary) -> Option<String> {
        t.labels.remove("spawn_session_id");
        let restarted = self.inner.listen()?;
        if !restarted
            && let Some(old) =
                lock(&self.inner.registry).fresh_terminal(&self.session.node_name, &t.local)
            && old.structured_driver
            && binding(old) == binding(t)
            && let Some(sid) = old.labels.get("spawn_session_id")
        {
            t.labels.insert("spawn_session_id".into(), sid.clone());
            return None;
        }
        let reply = self.inner.ledger(&self.session, &binding(t)).ok()?;
        let id = reply["session_id"].as_str()?;
        t.labels.insert("spawn_session_id".into(), id.into());
        Some(id.to_string())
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
                let answer = self.inner.ledger(&self.session, &data);
                let RuntimeFrame::Request {
                    session_id,
                    call_id,
                    ..
                } = frame
                else {
                    return answer.is_ok();
                };
                let (result, error) = match answer {
                    Ok(v) => (Some(v), None),
                    Err(e) => (None, Some(e.message)),
                };
                self.enqueue_bridge_json(&BridgeFrame::Runtime(RuntimeFrame::Response {
                    session_id,
                    call_id,
                    ok: error.is_none(),
                    result,
                    error,
                }));
            }
            _ => return false,
        }
        true
    }
}
