//! `command_failed` and `message_not_taken`: the commands that finished
//! failed and the messages no session took in time.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::scrub::scrub;
use super::state::{Event, Monitor};

/// How far before the last reading of the messages the next looks for a
/// taking or an end: an append that committed after that reading may carry
/// an earlier time.
pub(super) const MESSAGES_MARGIN_MS: i64 = 60_000;

impl Monitor {
    /// Commands that finished failed, an owner's note excepted.
    pub(super) fn commands(&mut self, commands: &Value, out: &mut Vec<Event>) {
        for command in commands.as_array().into_iter().flatten() {
            let id = command["command"].as_i64().unwrap_or_default();
            let key = command["key"].as_str().unwrap_or_default();
            let principal = command["principal"].as_str().unwrap_or_default();
            let raw_error = command["error"].as_str().unwrap_or_default();
            if key.starts_with("owner-note-")
                || self.known.contains_key(&format!("command_failed:{id}"))
                || (spawn_core::bridge::LOOP_PRINCIPALS.contains(&principal)
                    && raw_error.contains(spawn_core::bridge::PANE_NOT_READY))
            {
                continue;
            }
            let error = scrub(raw_error);
            out.push(Event::Fire {
                key: format!("command_failed:{id}"),
                kind: "command_failed",
                subject: format!("command #{id}"),
                evidence: json!({
                    "command": id, "agent_id": command["agent_id"],
                    "session_id": command["session_id"],
                    "principal": command["principal"],
                    "action": command["action"], "key": command["key"], "error": error,
                }),
                text: format!("command #{id} failed: {error}"),
                notice: true,
            });
        }
    }

    /// The commands of the open `message_not_taken` alerts.
    pub(super) fn open_messages(&self) -> Vec<i64> {
        self.known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == "message_not_taken")
            .filter_map(|(key, _)| key.strip_prefix("message_not_taken:")?.parse().ok())
            .collect()
    }

    /// Read the commands after the last one seen, the pending messages due
    /// at `now`, and the open alerts' that may have cleared
    /// ([`PostgresStore::alert_messages_since`]), and decide. An error is
    /// said and read again at the next pass.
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

    /// `message_not_taken`: a tracked message no `message.taken` names past
    /// its bound, its session not ended with it, no later message of its
    /// session taken and, if typed, no transcript line read since its typing,
    /// fires once. A typed message whose transcript moved is suppressed at its
    /// first reading, before or at its bound, and leaves no pending bound
    /// (issue #66 Part 1). One read before its bound with no transcript line
    /// stays pending until due, then is read again and suppressed if the
    /// transcript moved meanwhile. An open one clears once it is taken, else
    /// once a later message of its session is taken (`later_taken`), else once
    /// its session ended with it untaken, else once its transcript moved after
    /// the typing (`read_since_typed`). The next bound is the earliest pending
    /// one's.
    pub(super) fn messages(&mut self, messages: &Value, out: &mut Vec<Event>) {
        self.messages_previous_since = self.messages_since;
        for message in messages["messages"].as_array().into_iter().flatten() {
            let Some(id) = message["command_id"].as_i64() else {
                continue;
            };
            let key = format!("message_not_taken:{id}");
            let taken = message["taken"].as_i64().unwrap_or_default();
            let ended = message["ended"].as_bool() != Some(false);
            let typed = message["typed"].as_bool() == Some(true);
            let read = message["read_since_typed"].as_i64();
            let transcript_moved = typed && read.is_some_and(|lines| lines > 0);
            // A later message of its session taken (objective 138): the
            // agent went on past it, its marker missed.
            let later_taken = message["later_taken"].as_i64();
            if self.known.contains_key(&key) {
                self.pending.remove(&id);
                if !self.is_open(&key) {
                    continue;
                }
                // Taken; else a later message of its session taken; else
                // its session ended with it; else its transcript moved after
                // the typing (issue #66 Part 1).
                let evidence = if taken > 0 {
                    json!({"taken": taken, "taken_at_ms": message["taken_at_ms"]})
                } else if let Some(later) = later_taken {
                    json!({"later_taken": later, "taken_at_ms": message["later_taken_at_ms"]})
                } else if ended {
                    json!({"ended": true, "state": message["state"]})
                } else if transcript_moved {
                    json!({"read_since_typed": read})
                } else {
                    continue;
                };
                out.push(Event::Clear { key, evidence });
                continue;
            }
            if message["tracked"].as_bool() != Some(true)
                || taken > 0
                || later_taken.is_some()
                || ended
                || transcript_moved
            {
                self.pending.remove(&id);
                continue;
            }
            // Pending until its alert is in the store: a fire the store
            // refused for an error is tried again at the next reading.
            let now = messages["now_ms"].as_i64().unwrap_or_default();
            let due = message["due_ms"].as_i64().unwrap_or(now);
            if message["not_taken"].as_bool() != Some(true) {
                self.pending.insert(id, due);
                continue;
            }
            self.pending.insert(id, now);
            let agent = message["agent_id"].as_str().unwrap_or_default();
            let action = message["action"].as_str().unwrap_or("input");
            let secs = self.settings.message_taken_ms / 1000;
            // The Bridge's own record (S17): the transcript lines it read
            // after the typing. None read: Spawn cannot tell whether the
            // agent took it, so the alert says that and not that it did not.
            // A positive count was suppressed above (issue #66 Part 1).
            out.push(Event::Fire {
                key,
                kind: "message_not_taken",
                subject: message["session_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                evidence: json!({
                    "command": id, "agent_id": agent, "session_id": message["session_id"],
                    "action": action, "typed": typed,
                    "recorded_at_ms": message["created_at_ms"],
                    "bound_ms": self.settings.message_taken_ms,
                    "read_since_typed": read,
                }),
                text: if typed && read == Some(0) {
                    format!(
                        "message #{id} to {agent} (its {action}) was typed, and {secs} s after \
                         it could be typed Spawn has read no line of {agent}'s transcript since the \
                         typing: whether {agent} took it is unknown. Either Spawn is not reading \
                         that transcript (the Bridge follows it), or the engine has written \
                         nothing since"
                    )
                } else if typed {
                    format!(
                        "{agent} has not taken message #{id} (its {action}): typed, and the \
                         transcript lines Spawn has read since ({}) hold no marker of it {secs} s \
                         after it could be typed",
                        match read {
                            Some(100) => "100 or more".to_string(),
                            Some(lines) => lines.to_string(),
                            None => "a number not read".to_string(),
                        }
                    )
                } else {
                    format!(
                        "{agent} has not taken message #{id} (its {action}): never typed \
                         {secs} s after it could be typed (sent to a ready session, or the turn \
                         it waited behind ended)"
                    )
                },
                notice: false,
            });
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
