//! `archive_failed` alerts from Bridge `archive.failed` and `archive.resumed` events.

use serde_json::{Value, json};

use super::{Event, Monitor, scrub, time_text};

pub(super) const KIND: &str = "archive_failed";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Occurrence {
    pub(super) key: String,
    pub(super) reason: String,
}

impl Monitor {
    pub(super) fn read_archives(
        &mut self,
        store: &spawn_postgres::PostgresStore,
        now: i64,
        moved: bool,
        lines: &mut Vec<String>,
    ) {
        if !moved && !self.archives_due {
            return;
        }
        let read = store
            .alert_archives(self.archives_after)
            .map_err(|e| e.to_string());
        self.archives_read(read, lines, |monitor, events, lines| {
            monitor.flush(store, now, &events, lines);
        });
    }

    pub(super) fn archives_read(
        &mut self,
        read: Result<Value, String>,
        lines: &mut Vec<String>,
        mut record: impl FnMut(&mut Self, Vec<Event>, &mut Vec<String>),
    ) {
        let rows = match read {
            Ok(rows) => rows,
            Err(error) => {
                lines.push(format!(
                    "alerts: read the transcript archive's events: {error}"
                ));
                self.archives_due = true;
                return;
            }
        };
        self.archives_due = false;
        for row in rows.as_array().into_iter().flatten() {
            let mut out = Vec::new();
            self.archive_event(row, &mut out);
            if let Some(id) = row["event_id"].as_i64() {
                self.archives_after = id;
            }
            if !out.is_empty() {
                record(self, out, lines);
            }
        }
    }

    fn archive_event(&mut self, row: &Value, out: &mut Vec<Event>) {
        let (Some(id), Some(agent), Some(native)) = (
            row["event_id"].as_i64(),
            row["agent_id"].as_str(),
            row["native"].as_str(),
        ) else {
            return;
        };
        let transcript = (agent.to_string(), native.to_string());
        let session = row["session_id"].as_str().unwrap_or_default();
        match row["name"].as_str().unwrap_or_default() {
            "archive.failed" => {
                let reason = scrub(row["reason"].as_str().unwrap_or_default());
                if let Some(occ) = self.archive_occurrences.get_mut(&transcript) {
                    occ.reason = reason;
                    return;
                }
                let key = format!("{KIND}:{agent}:{native}:{id}");
                let since = row["at_ms"].as_i64().unwrap_or_default();
                out.push(Event::fire(
                    key.clone(),
                    KIND,
                    agent,
                    json!({
                        "agent_id": agent, "session_id": session, "native": native,
                        "reason": reason, "since_ms": since, "event_id": id,
                    }),
                    format!(
                        "the transcript archive of {agent} (session {session}, native session \
                         {native}) copies nothing: {reason}; unarchived since {} UTC; at risk \
                         from Claude Code's cleanup",
                        time_text(since)
                    ),
                ));
                self.archive_occurrences
                    .insert(transcript, Occurrence { key, reason });
            }
            "archive.resumed" => {
                self.archive_occurrences.remove(&transcript);
                Self::clear_keys(
                    self.open_archive_alerts(agent, native, id),
                    &json!({
                        "agent_id": agent, "session_id": session,
                        "native": native, "event_id": id,
                    }),
                    out,
                );
            }
            _ => {}
        }
    }

    fn open_archive_alerts(&self, agent: &str, native: &str, before: i64) -> Vec<String> {
        self.known
            .iter()
            .filter(|(_, r)| {
                r.open()
                    && r.kind == KIND
                    && r.evidence["agent_id"].as_str() == Some(agent)
                    && r.evidence["native"].as_str() == Some(native)
                    && r.evidence["event_id"].as_i64().is_some_and(|f| f < before)
            })
            .map(|(k, _)| k.clone())
            .collect()
    }
}
