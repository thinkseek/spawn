//! Recording: the record each [`Event`] writes, the flush that writes them
//! once each, and what the step knows is open and may clear ([`after`]).

use serde_json::{Value, json};
use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;

use super::scrub::scrub_value;
use super::state::{Event, Monitor, Row};

/// Whether a clear's `evidence` comes after what the alert `row` fired on,
/// read from the alert's own evidence (what the store holds, never the
/// step's memory, which a restart empties): a record-borne clear names a
/// control record or event (`event_id`) later in the log than the one the
/// alert fired on; any other (a reading, `reading_ms`, or else the time it
/// is decided, `now`) is taken at or after the alert's reading, or its
/// firing.
pub(super) fn after(row: &Row, evidence: &Value, now: i64) -> bool {
    // R3 (Codex High CR R1): overlapping controller runs are buffered and
    // flushed out of run order, so an older run's clear can carry a HIGHER
    // control event id than the newer-run failure it would clear. The run
    // start is persisted in both alert evidences (`spawn_alerts.evidence`),
    // so this guard also survives a restart replay. A clear from an older
    // run never admits, even when its event_id is larger; equal/absent runs
    // fall through to the event-id rule below (legacy records have no run).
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

impl Monitor {
    /// The record `event` writes, or none when it writes nothing: a fire
    /// already known, a clear that clears nothing ([`Self::clears`]), an
    /// update of an alert not open.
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

    /// Record `events`, in order, each once: the store refuses a second
    /// `alert.fired` for a key, so two loops at once still fire once.
    pub(super) fn flush(
        &mut self,
        store: &PostgresStore,
        now: i64,
        events: &[Event],
        lines: &mut Vec<String>,
    ) {
        self.flush_with(now, events, lines, |record| store.alert_record(record));
    }

    /// The writer is separate so the state after each store outcome can be
    /// exercised without a database; production always writes through
    /// [`PostgresStore::alert_record`].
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
            match write(&record) {
                Ok(id) => {
                    let kind = record["kind"].as_str().unwrap_or_default().to_string();
                    let subject = record["subject"].as_str().unwrap_or_default().to_string();
                    let fired = record["type"] == "alert.fired";
                    if record["type"] == "alert.updated" {
                        if let Some(row) = self.known.get_mut(&key) {
                            row.evidence = record["evidence"].clone();
                        }
                        lines.push(format!("alerts: updated {key} ({subject})"));
                    } else if fired {
                        self.known.insert(
                            key.clone(),
                            Row {
                                kind,
                                subject: subject.clone(),
                                state: if record["notice"].as_bool() == Some(true) {
                                    "notice".to_string()
                                } else {
                                    "open".to_string()
                                },
                                evidence: record["evidence"].clone(),
                                fired_event_id: id,
                                fired_at_ms: now,
                            },
                        );
                        lines.push(format!("alerts: fired {key} ({subject})"));
                    } else if let Some(row) = self.known.get_mut(&key) {
                        row.state = "cleared".to_string();
                        lines.push(format!("alerts: cleared {key} ({subject})"));
                    }
                    // The store accepted the event: the episode's explicit
                    // sync marker may move to Synced. Transient errors and
                    // rejections leave it Dirty so the next tick retries.
                    if record["kind"].as_str() == Some(super::server_errors::KIND) {
                        self.note_server_event_synced(&key);
                    }
                }
                Err(StoreError::Rejected(why)) => {
                    // Another loop recorded it (or the record was refused):
                    // the store's word stands, and the step goes on.
                    let fired = record["type"] == "alert.fired";
                    if fired {
                        self.known.entry(key.clone()).or_insert_with(|| Row {
                            kind: record["kind"].as_str().unwrap_or_default().to_string(),
                            subject: record["subject"].as_str().unwrap_or_default().to_string(),
                            state: if record["notice"].as_bool() == Some(true) {
                                "notice".to_string()
                            } else {
                                "open".to_string()
                            },
                            evidence: record["evidence"].clone(),
                            fired_event_id: 0,
                            fired_at_ms: 0,
                        });
                    } else if record["type"] == "alert.updated" {
                        // An update the store refused changes nothing here:
                        // the alert stays as the step knows it.
                    } else if let Some(row) = self.known.get_mut(&key) {
                        // A clear the store refused: the alert is not open
                        // there (cleared or judged), so it is not retried.
                        row.state = "cleared".to_string();
                    }
                    lines.push(format!("alerts: {key}: {why}"));
                }
                Err(error) => {
                    // The alert stays open, but its message reading already
                    // moved the watermark past the clearing event. Put that
                    // watermark back and make the next pass read the open
                    // alert again, even after the late-append margin. A
                    // refusal above is different: the store says the alert
                    // is no longer open, so there is nothing to retry.
                    if record["type"] == "alert.cleared" && key.starts_with("message_not_taken:") {
                        self.messages_since = self.messages_previous_since;
                        self.messages_due = Some(now);
                    }
                    lines.push(format!("alerts: {key}: {error}"));
                }
            }
        }
    }

    /// The keys of the open alerts of one kind and subject.
    pub(super) fn open_keys(&self, kind: &str, subject: &str) -> Vec<String> {
        self.known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == kind && row.subject == subject)
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub(super) fn is_open(&self, key: &str) -> bool {
        self.known.get(key).is_some_and(Row::open)
    }

    /// Whether a clear of `key` with `evidence`, decided at `now`, is
    /// recorded: the alert is open in the store, and the evidence comes
    /// after what it fired on ([`after`]). One that does not clears
    /// nothing, and is no error.
    pub(super) fn clears(&self, key: &str, evidence: &Value, now: i64) -> bool {
        self.known
            .get(key)
            .is_some_and(|row| row.open() && row.fired_event_id != 0 && after(row, evidence, now))
    }
}
