//! Alert event recording, idempotent flush, and open-alert helpers.

use serde_json::{Value, json};
use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor, Row};
use super::util::scrub_value;

pub(super) fn after(row: &Row, evidence: &Value, now: i64) -> bool {
    if let (Some(by_run), Some(on_run)) = (evidence["run"].as_i64(), row.evidence["run"].as_i64())
        && by_run < on_run
    {
        return false;
    }
    if let (Some(by), Some(on)) = (
        evidence["event_id"].as_i64(),
        row.evidence["event_id"].as_i64(),
    ) {
        return by > on;
    }
    let read = evidence["reading_ms"].as_i64().unwrap_or(now);
    let fired = row.evidence["reading_ms"]
        .as_i64()
        .unwrap_or(row.fired_at_ms);
    read >= fired
}

pub(super) fn row_from_fired(record: &Value, fired_event_id: i64, fired_at_ms: i64) -> Row {
    Row {
        kind: record["kind"].as_str().unwrap_or_default().to_string(),
        subject: record["subject"].as_str().unwrap_or_default().to_string(),
        state: if record["notice"].as_bool() == Some(true) {
            "notice"
        } else {
            "open"
        }
        .to_string(),
        evidence: record["evidence"].clone(),
        fired_event_id,
        fired_at_ms,
    }
}

impl Monitor {
    fn record_of(&self, event: &Event, now: i64) -> Option<Value> {
        let key = event.key().to_string();
        Some(match event {
            Event::Fire {
                kind,
                subject,
                evidence,
                text,
                notice,
                ..
            } => {
                if self.known.contains_key(&key) {
                    return None;
                }
                json!({
                    "type": "alert.fired", "key": key, "kind": kind,
                    "subject": subject, "evidence": scrub_value(evidence),
                    "text": text, "notice": notice,
                })
            }
            Event::Clear { evidence, .. } => {
                if !self.clears(&key, evidence, now) {
                    return None;
                }
                let row = self.known.get(&key)?;
                json!({
                    "type": "alert.cleared", "key": key, "kind": row.kind,
                    "subject": row.subject, "evidence": scrub_value(evidence),
                })
            }
            Event::Update { evidence, text, .. } => {
                let row = self.known.get(&key).filter(|row| row.open())?;
                json!({
                    "type": "alert.updated", "key": key, "kind": row.kind,
                    "subject": row.subject, "text": text,
                    "evidence": scrub_value(evidence),
                })
            }
        })
    }

    pub(super) fn flush(
        &mut self,
        store: &PostgresStore,
        now: i64,
        events: &[Event],
        lines: &mut Vec<String>,
    ) {
        self.flush_with(now, events, lines, |record| store.alert_record(record));
    }

    pub(super) fn flush_with(
        &mut self,
        now: i64,
        events: &[Event],
        lines: &mut Vec<String>,
        mut write: impl FnMut(&Value) -> Result<i64, StoreError>,
    ) {
        for event in events {
            let key = event.key().to_string();
            let Some(record) = self.record_of(event, now) else {
                continue;
            };
            let kind = record["type"].as_str().unwrap_or_default();
            match write(&record) {
                Ok(id) => {
                    let subject = record["subject"].as_str().unwrap_or_default();
                    match kind {
                        "alert.updated" => {
                            if let Some(row) = self.known.get_mut(&key) {
                                row.evidence = record["evidence"].clone();
                            }
                            lines.push(format!("alerts: updated {key} ({subject})"));
                        }
                        "alert.fired" => {
                            self.known
                                .insert(key.clone(), row_from_fired(&record, id, now));
                            lines.push(format!("alerts: fired {key} ({subject})"));
                        }
                        _ => {
                            if let Some(row) = self.known.get_mut(&key) {
                                row.state = "cleared".to_string();
                                lines.push(format!("alerts: cleared {key} ({subject})"));
                            }
                        }
                    }
                    if record["kind"].as_str() == Some(super::server_errors::KIND) {
                        self.note_server_event_synced(&key);
                    }
                }
                Err(StoreError::Rejected(why)) => {
                    match kind {
                        "alert.fired" => {
                            self.known
                                .entry(key.clone())
                                .or_insert_with(|| row_from_fired(&record, 0, 0));
                        }
                        "alert.updated" => {
                            if why.contains("is not open")
                                && let Some(row) = self.known.get_mut(&key)
                            {
                                row.state = "cleared".to_string();
                            }
                        }
                        _ => {
                            if let Some(row) = self.known.get_mut(&key) {
                                row.state = "cleared".to_string();
                            }
                        }
                    }
                    lines.push(format!("alerts: {key}: {why}"));
                }
                Err(error) => {
                    if matches!(kind, "alert.cleared" | "alert.updated")
                        && error.to_string().contains("is not open")
                        && let Some(row) = self.known.get_mut(&key)
                    {
                        row.state = "cleared".to_string();
                    }
                    if kind == "alert.cleared" && key.starts_with("message_not_taken:") {
                        self.messages_since = self.messages_previous_since;
                        self.messages_due = Some(now);
                    }
                    lines.push(format!("alerts: {key}: {error}"));
                }
            }
        }
    }

    pub(super) fn open_keys(&self, kind: &str, subject: &str) -> Vec<String> {
        self.known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == kind && row.subject == subject)
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub(super) fn clear_open(
        &self,
        kind: &str,
        subject: &str,
        evidence: &Value,
        out: &mut Vec<Event>,
    ) {
        Self::clear_keys(self.open_keys(kind, subject), evidence, out);
    }

    pub(super) fn clear_keys(
        keys: impl IntoIterator<Item = String>,
        evidence: &Value,
        out: &mut Vec<Event>,
    ) {
        for key in keys {
            out.push(Event::clear(key, evidence.clone()));
        }
    }

    pub(super) fn push_fire_or_update(
        &self,
        fire: Event,
        same: impl FnOnce(&Value, &Value) -> bool,
        out: &mut Vec<Event>,
    ) {
        if let Event::Fire {
            key,
            evidence,
            text,
            ..
        } = &fire
            && let Some(row) = self.known.get(key)
        {
            if row.open() && !same(&row.evidence, evidence) {
                out.push(Event::update(key.clone(), evidence.clone(), text.clone()));
            }
            return;
        }
        out.push(fire);
    }

    pub(super) fn is_open(&self, key: &str) -> bool {
        self.known.get(key).is_some_and(Row::open)
    }

    pub(super) fn clears(&self, key: &str, evidence: &Value, now: i64) -> bool {
        self.known
            .get(key)
            .is_some_and(|row| row.open() && row.fired_event_id != 0 && after(row, evidence, now))
    }
}
