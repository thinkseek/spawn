//! `command_failed` notices and `message_not_taken` alerts.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::scrub::scrub;
use super::state::{Event, Monitor};

pub(super) const MESSAGES_MARGIN_MS: i64 = 60_000;

impl Monitor {
    pub(super) fn commands(&mut self, commands: &Value, out: &mut Vec<Event>) {
        for cmd in commands.as_array().into_iter().flatten() {
            let id = cmd["command"].as_i64().unwrap_or_default();
            let key = cmd["key"].as_str().unwrap_or_default();
            let principal = cmd["principal"].as_str().unwrap_or_default();
            let raw_error = cmd["error"].as_str().unwrap_or_default();
            if key.starts_with("owner-note-")
                || self.known.contains_key(&format!("command_failed:{id}"))
                || (spawn_core::bridge::LOOP_PRINCIPALS.contains(&principal)
                    && raw_error.contains(spawn_core::bridge::PANE_NOT_READY))
            {
                continue;
            }
            let error = scrub(raw_error);
            out.push(Event::notice(
                format!("command_failed:{id}"),
                "command_failed",
                format!("command #{id}"),
                json!({
                    "command": id, "agent_id": cmd["agent_id"], "session_id": cmd["session_id"],
                    "principal": cmd["principal"], "action": cmd["action"],
                    "key": cmd["key"], "error": error,
                }),
                format!("command #{id} failed: {error}"),
            ));
        }
    }

    pub(super) fn open_messages(&self) -> Vec<i64> {
        self.known
            .iter()
            .filter(|(_, r)| r.open() && r.kind == "message_not_taken")
            .filter_map(|(k, _)| k.strip_prefix("message_not_taken:")?.parse().ok())
            .collect()
    }

    pub(super) fn read_messages(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let due: Vec<i64> = self
            .pending
            .iter()
            .filter(|(_, due)| **due <= now)
            .map(|(id, _)| *id)
            .collect();
        match store.alert_messages_since(
            self.settings.message_taken_ms,
            self.messages_after,
            &due,
            &self.open_messages(),
            self.messages_since,
        ) {
            Ok(messages) => self.messages(&messages, out),
            Err(error) => lines.push(format!("alerts: messages: {error}")),
        }
    }

    pub(super) fn messages(&mut self, messages: &Value, out: &mut Vec<Event>) {
        self.messages_previous_since = self.messages_since;
        for msg in messages["messages"].as_array().into_iter().flatten() {
            let Some(id) = msg["command_id"].as_i64() else {
                continue;
            };
            let key = format!("message_not_taken:{id}");
            let taken = msg["taken"].as_i64().unwrap_or_default();
            let ended = msg["ended"].as_bool() != Some(false);
            let typed = msg["typed"].as_bool() == Some(true);
            let read = msg["read_since_typed"].as_i64();
            let transcript_moved = typed && read.is_some_and(|n| n > 0);
            let later_taken = msg["later_taken"].as_i64();
            if self.known.contains_key(&key) {
                self.pending.remove(&id);
                if !self.is_open(&key) {
                    continue;
                }
                let evidence = if taken > 0 {
                    json!({"taken": taken, "taken_at_ms": msg["taken_at_ms"]})
                } else if let Some(later) = later_taken {
                    json!({"later_taken": later, "taken_at_ms": msg["later_taken_at_ms"]})
                } else if ended {
                    json!({"ended": true, "state": msg["state"]})
                } else if transcript_moved {
                    json!({"read_since_typed": read})
                } else {
                    continue;
                };
                out.push(Event::clear(key, evidence));
                continue;
            }
            if msg["tracked"].as_bool() != Some(true)
                || taken > 0
                || later_taken.is_some()
                || ended
                || transcript_moved
            {
                self.pending.remove(&id);
                continue;
            }
            let now = messages["now_ms"].as_i64().unwrap_or_default();
            let due = msg["due_ms"].as_i64().unwrap_or(now);
            if msg["not_taken"].as_bool() != Some(true) {
                self.pending.insert(id, due);
                continue;
            }
            self.pending.insert(id, now);
            let agent = msg["agent_id"].as_str().unwrap_or_default();
            let action = msg["action"].as_str().unwrap_or("input");
            let secs = self.settings.message_taken_ms / 1000;
            let text = if typed && read == Some(0) {
                format!(
                    "message #{id} to {agent} (its {action}) was typed, and {secs} s after \
                     it could be typed Spawn has read no line of {agent}'s transcript since the \
                     typing: whether {agent} took it is unknown. Either Spawn is not reading \
                     that transcript (the Bridge follows it), or the engine has written \
                     nothing since"
                )
            } else if typed {
                let count = match read {
                    Some(100) => "100 or more".to_string(),
                    Some(n) => n.to_string(),
                    None => "a number not read".to_string(),
                };
                format!(
                    "{agent} has not taken message #{id} (its {action}): typed, and the \
                     transcript lines Spawn has read since ({count}) hold no marker of it {secs} s \
                     after it could be typed"
                )
            } else {
                format!(
                    "{agent} has not taken message #{id} (its {action}): never typed \
                     {secs} s after it could be typed (sent to a ready session, or the turn \
                     it waited behind ended)"
                )
            };
            out.push(Event::fire(
                key,
                "message_not_taken",
                msg["session_id"].as_str().unwrap_or_default(),
                json!({
                    "command": id, "agent_id": agent, "session_id": msg["session_id"],
                    "action": action, "typed": typed, "recorded_at_ms": msg["created_at_ms"],
                    "bound_ms": self.settings.message_taken_ms, "read_since_typed": read,
                }),
                text,
            ));
        }
        if let Some(max) = messages["max_id"].as_i64() {
            self.messages_after = self.messages_after.max(max);
        }
        if let Some(now) = messages["now_ms"].as_i64() {
            self.messages_since = now.saturating_sub(MESSAGES_MARGIN_MS);
        }
        self.messages_due = self.pending.values().copied().min();
    }
}
