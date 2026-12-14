//! `owner_request_waiting` alerts for pending owner landing requests.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor, Pending};
use super::time::idle_words;

impl Monitor {
    pub(super) fn seed_owner_requests(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
    ) -> Result<(), String> {
        let pending = store.source_pushes_pending().map_err(|e| e.to_string())?;
        for req in pending.as_array().into_iter().flatten() {
            if let Some(id) = req["request"].as_i64() {
                self.owner_requests.entry(id).or_insert(Pending {
                    event_id: id,
                    at_ms: req["at_ms"].as_i64().unwrap_or(now),
                    subject: req["source"].as_str().unwrap_or_default().to_string(),
                    evidence: json!({"commit": req["commit"]}),
                });
            }
        }
        let ended: Vec<(String, i64)> = self
            .known
            .iter()
            .filter(|(_, r)| r.open() && r.kind == "owner_request_waiting")
            .filter_map(|(k, r)| Some((k.clone(), r.evidence["request"].as_i64()?)))
            .filter(|(_, req)| !self.owner_requests.contains_key(req))
            .collect();
        for (key, request) in ended {
            if let Some(outcome) = store
                .source_push_outcome(request)
                .map_err(|e| e.to_string())?
            {
                out.push(Event::clear(
                    key,
                    json!({
                        "event_id": outcome["event_id"], "record": outcome["type"],
                        "request": request,
                    }),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn owner_request(&mut self, event_id: i64, at_ms: i64, record: &Value) {
        self.owner_requests.entry(event_id).or_insert(Pending {
            event_id,
            at_ms,
            subject: record["source"].as_str().unwrap_or_default().to_string(),
            evidence: json!({"commit": record["commit"]}),
        });
    }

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
            out.push(Event::clear(
                key,
                json!({"event_id": event_id, "record": record["type"], "request": request}),
            ));
        }
    }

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
            out.push(Event::fire(
                key,
                "owner_request_waiting",
                pending.subject.clone(),
                json!({
                    "request": request, "source": pending.subject, "commit": commit,
                    "requested_ms": pending.at_ms, "waited_ms": waited,
                    "threshold_ms": bound, "event_id": request, "withdraw": withdraw,
                }),
                format!(
                    "the owner's landing request #{request} ({}) on {} has had no outcome for \
                     {}: deploy-on-landing waits for it unless main holds its commit already \
                     (S23). Its verdict ends it, or `{withdraw}`",
                    commit.get(..12).unwrap_or(commit),
                    pending.subject,
                    idle_words(waited)
                ),
            ));
        }
    }
}
