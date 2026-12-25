//! Terminal-event classification, safe card payloads and fan-out enqueue.
//! The sender/transport and poller are added by `push_transport`.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

const BATCH: i64 = 50;

/// Closed terminal decision vocabulary for a task/mission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalKind {
    Delivered {},
    Failed {},
    NeedsDecision {},
}

impl TerminalKind {
    pub(crate) const fn status(self) -> &'static str {
        match self {
            Self::Delivered {} => "delivered",
            Self::Failed {} => "failed",
            Self::NeedsDecision {} => "needs_decision",
        }
    }
}

/// Classify a control record or decision observation into a terminal kind.
pub(crate) fn classify(event_name: &str, session_id: &str, record: &Value) -> Option<TerminalKind> {
    if event_name == "observation.recorded" {
        let attention = record
            .get("attention")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reason = record
            .get("attention_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let question = record.get("human_question").is_some_and(|v| !v.is_null());
        if attention
            && (matches!(reason, "permission" | "needs_human" | "human_question") || question)
            && !session_id.is_empty()
        {
            return Some(TerminalKind::NeedsDecision {});
        }
        return None;
    }
    let kind = record.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "task.landed" | "task.reported" => Some(TerminalKind::Delivered {}),
        "task.cancelled" | "task.aborted" | "task.over_budget" | "task.fork_failed" => {
            Some(TerminalKind::Failed {})
        }
        "mission.halted" => Some(TerminalKind::NeedsDecision {}),
        "mission.closed" => Some(
            if record.get("state").and_then(Value::as_str) == Some("done") {
                TerminalKind::Delivered {}
            } else {
                TerminalKind::Failed {}
            },
        ),
        "alert.fired" => {
            let alert_kind = record.get("kind").and_then(Value::as_str).unwrap_or("");
            match crate::dispatch::digest::AlertCategory::of(alert_kind) {
                crate::dispatch::digest::AlertCategory::OwnerBoundary {} => {
                    Some(TerminalKind::NeedsDecision {})
                }
                crate::dispatch::digest::AlertCategory::Outage {} => Some(TerminalKind::Failed {}),
                _ => None,
            }
        }
        _ => None,
    }
}

fn clip(value: &str, max: usize) -> String {
    let clean: String = value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out = clean.trim().to_owned();
    if out.chars().count() > max {
        out = out.chars().take(max).collect();
    }
    out
}

fn urlencode(raw: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn task_link(task_id: i64, mission_id: Option<i64>) -> String {
    match mission_id {
        Some(m) => format!("/#/missions?mission={m}&task={task_id}"),
        None => format!("/#/missions?task={task_id}"),
    }
}

/// Build `(title, link, task_id, mission_id, session_id, dedupe_key)`.
pub(crate) fn card_context(
    event_id: i64,
    event_name: &str,
    session_id: &str,
    record: &Value,
    resolved_mission: Option<i64>,
) -> (
    String,
    String,
    Option<i64>,
    Option<i64>,
    Option<String>,
    String,
) {
    let id = record.get("id").and_then(Value::as_i64);
    let sid = (!session_id.is_empty()).then(|| session_id.to_owned());
    let (title, link, task, mission, dedupe) = match event_name {
        "observation.recorded" => {
            let fallback = event_id.to_string();
            let fingerprint = record
                .get("fingerprint")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback.as_str());
            (
                "Spawn needs your decision".to_owned(),
                format!("/#/inbox?session={}", urlencode(session_id)),
                None,
                None,
                format!("obs:{session_id}:{fingerprint}"),
            )
        }
        _ => match record.get("type").and_then(Value::as_str).unwrap_or("") {
            "task.landed" => (
                format!("Task #{} landed", id.unwrap_or_default()),
                String::new(),
                id,
                resolved_mission,
                format!("evt:{event_id}"),
            ),
            "task.reported" => (
                format!("Task #{} reported", id.unwrap_or_default()),
                String::new(),
                id,
                resolved_mission,
                format!("evt:{event_id}"),
            ),
            "task.cancelled" | "task.aborted" | "task.over_budget" | "task.fork_failed" => (
                format!("Task #{} failed", id.unwrap_or_default()),
                String::new(),
                id,
                resolved_mission,
                format!("evt:{event_id}"),
            ),
            "mission.halted" => {
                let m = id.unwrap_or_default();
                (
                    format!("Mission #{m} needs a decision"),
                    format!("/#/inbox/halted:{m}"),
                    None,
                    id,
                    format!("evt:{event_id}"),
                )
            }
            "mission.closed" => {
                let m = id.unwrap_or_default();
                let done = record.get("state").and_then(Value::as_str) == Some("done");
                (
                    if done {
                        format!("Mission #{m} delivered")
                    } else {
                        format!("Mission #{m} closed")
                    },
                    format!("/#/missions?mission={m}"),
                    None,
                    id,
                    format!("evt:{event_id}"),
                )
            }
            "alert.fired" => {
                let kind_name = record
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("alert");
                let subject = record.get("subject").and_then(Value::as_str).unwrap_or("");
                let title = if subject.is_empty() {
                    format!("Spawn needs attention: {kind_name}")
                } else {
                    format!("Spawn needs attention: {}", clip(subject, 60))
                };
                (
                    title,
                    "/#/inbox".to_owned(),
                    None,
                    None,
                    format!("evt:{event_id}"),
                )
            }
            _ => (
                "Spawn terminal update".to_owned(),
                "/#/missions".to_owned(),
                None,
                None,
                format!("evt:{event_id}"),
            ),
        },
    };
    let link = if link.is_empty() {
        task_link(task.unwrap_or_default(), mission)
    } else {
        link
    };
    (title, link, task, mission, sid, dedupe)
}

/// Scan new events and enqueue one delivery per enabled subscription.
/// Returns the number of terminal events processed; advances `cursor`.
pub(crate) fn enqueue_new_events(
    reader: &PostgresStore,
    writer: &PostgresStore,
    cursor: &mut i64,
) -> usize {
    let Ok(events) = reader.push_terminal_events_after(*cursor, BATCH) else {
        return 0;
    };
    let mut processed = 0;
    for event in events {
        *cursor = event.id;
        let Some(kind) = classify(&event.event_name, &event.session_id, &event.record) else {
            continue;
        };
        let task_id = event.record.get("id").and_then(Value::as_i64);
        let mut resolved_mission = None;
        let mut resolved_session = None;
        if event.event_name == "control.recorded"
            && matches!(
                event.record.get("type").and_then(Value::as_str),
                Some(
                    "task.landed"
                        | "task.reported"
                        | "task.cancelled"
                        | "task.aborted"
                        | "task.over_budget"
                        | "task.fork_failed"
                )
            )
            && let Some(tid) = task_id
            && let Ok((mid, sid)) = reader.push_task_identity(tid)
        {
            resolved_mission = mid;
            resolved_session = sid;
        }
        let session_for_card = resolved_session
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(event.session_id.as_str());
        let (title, link, _task, mission_id, session_id, dedupe_key) = card_context(
            event.id,
            &event.event_name,
            session_for_card,
            &event.record,
            resolved_mission,
        );
        let cost = if task_id.is_some() || mission_id.is_some() {
            reader.push_cost_micro(task_id, mission_id).ok().flatten()
        } else {
            None
        };
        let payload = json!({
            "title": clip(&title, 120),
            "status": kind.status(),
            "cost_micro_usd": cost,
            "link": link,
            "session_id": session_id,
        });
        if writer
            .push_enqueue_event(event.id, &event.event_name, &dedupe_key, &payload)
            .is_ok()
        {
            processed += 1;
        }
    }
    processed
}

/// Background event scanner: terminal events are classified and fanned out
/// into the durable outbox. The sender/dispatch loop is added separately.
pub(crate) fn start_enqueue_loop(pools: Option<std::sync::Arc<super::ipc::ServePools>>) {
    use std::sync::Arc;
    let Some(pools) = pools else { return };
    let Some(human) = pools.human.clone() else {
        eprintln!("serve: web push enqueue disabled (no writes pool)");
        return;
    };
    let reader = Arc::clone(&pools.reader);
    std::thread::Builder::new()
        .name("serve-push-enqueue".to_owned())
        .spawn(move || {
            let mut cursor = reader
                .checkout_verified()
                .ok()
                .and_then(|conn| conn.push_max_event_id().ok())
                .unwrap_or(0);
            loop {
                if let (Ok(reader_conn), Ok(human_conn)) =
                    (reader.checkout_verified(), human.checkout_verified())
                {
                    enqueue_new_events(&reader_conn, &human_conn, &mut cursor);
                }
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
        })
        .ok();
}
