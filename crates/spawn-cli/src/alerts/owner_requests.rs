//! `owner_request_waiting`: the owner's landing requests that have had no
//! outcome for too long.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor, Pending};
use super::time::idle_words;

impl Monitor {
    /// The owner's landing requests with no outcome, as the store has them
    /// on start (`source_pushes_pending`, the integrator's queue); an open
    /// `owner_request_waiting` whose request ended while the loop was down
    /// clears, naming that outcome.
    pub(super) fn seed_owner_requests(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
    ) -> Result<(), String> {
        let pending = store
            .source_pushes_pending()
            .map_err(|error| error.to_string())?;
        for request in pending.as_array().into_iter().flatten() {
            let Some(id) = request["request"].as_i64() else {
                continue;
            };
            self.owner_requests.entry(id).or_insert(Pending {
                event_id: id,
                at_ms: request["at_ms"].as_i64().unwrap_or(now),
                subject: request["source"].as_str().unwrap_or_default().to_string(),
                evidence: json!({"commit": request["commit"]}),
            });
        }
        let ended: Vec<(String, i64)> = self
            .known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == "owner_request_waiting")
            .filter_map(|(key, row)| Some((key.clone(), row.evidence["request"].as_i64()?)))
            .filter(|(_, request)| !self.owner_requests.contains_key(request))
            .collect();
        for (key, request) in ended {
            let outcome = store
                .source_push_outcome(request)
                .map_err(|error| error.to_string())?;
            if let Some(outcome) = outcome {
                out.push(Event::Clear {
                    key,
                    evidence: json!({"event_id": outcome["event_id"], "record": outcome["type"],
                                     "request": request}),
                });
            }
        }
        Ok(())
    }

    /// A `source.push_requested`: the owner's landing request, pending
    /// until its outcome (`owner_request_waiting`).
    pub(super) fn owner_request(&mut self, event_id: i64, at_ms: i64, record: &Value) {
        self.owner_requests.entry(event_id).or_insert(Pending {
            event_id,
            at_ms,
            subject: record["source"].as_str().unwrap_or_default().to_string(),
            evidence: json!({"commit": record["commit"]}),
        });
    }

    /// A `source.moved` or `source.push_refused` that names a request: its
    /// outcome. The request is no longer pending, and its alert clears.
    pub(super) fn owner_request_ended(
        &mut self,
        event_id: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let Some(request) = record["request"].as_i64() else {
            return;
        };
        self.owner_requests.remove(&request);
        let key = format!("owner_request_waiting:{request}");
        if self.is_open(&key) {
            out.push(Event::Clear {
                key,
                evidence: json!({"event_id": event_id, "record": record["type"],
                                 "request": request}),
            });
        }
    }

    /// The owner's landing requests that have had no outcome for
    /// `SPAWN_ALERT_OWNER_REQUEST_SECS` (`owner_request_waiting`), once each.
    pub(super) fn owner_request_bounds(&self, now: i64, out: &mut Vec<Event>) {
        let bound = self.settings.owner_request_ms;
        if bound <= 0 {
            return;
        }
        for (request, pending) in &self.owner_requests {
            let key = format!("owner_request_waiting:{request}");
            if now < pending.at_ms.saturating_add(bound) || self.known.contains_key(&key) {
                continue;
            }
            let waited = now.saturating_sub(pending.at_ms);
            let commit = pending.evidence["commit"].as_str().unwrap_or_default();
            let withdraw = format!("spawn mission push --withdraw {request}");
            out.push(Event::Fire {
                key,
                kind: "owner_request_waiting",
                subject: pending.subject.clone(),
                evidence: json!({
                    "request": request, "source": pending.subject, "commit": commit,
                    "requested_ms": pending.at_ms, "waited_ms": waited,
                    "threshold_ms": bound, "event_id": request, "withdraw": withdraw,
                }),
                text: format!(
                    "the owner's landing request #{request} ({}) on {} has had no outcome for \
                     {}: deploy-on-landing waits for it unless main holds its commit already \
                     (S23). Its verdict ends it, or `{withdraw}`",
                    commit.get(..12).unwrap_or(commit),
                    pending.subject,
                    idle_words(waited)
                ),
                notice: false,
            });
        }
    }
}
