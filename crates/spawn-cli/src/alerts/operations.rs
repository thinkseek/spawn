//! The operational records: an admission's wait, the model judge, backups
//! and restore drills, deploys and model logins.

use serde_json::{Value, json};

use super::scrub::scrub;
use super::state::{Backup, Event, Monitor, Pending};

/// The last `deploy.finished` record the store's `deploy_failed` alerts
/// (`rows`, as [`spawn_postgres`]'s alert rows) account for: the newest
/// failure one fired on, success one was cleared by, or, for one the owner's
/// judgement cleared, that judgement (a failure before it fired nothing
/// while the alert was open, and is no new occurrence after it). A restarted
/// step replays the deploys' records after it; 0 when there is no such
/// alert.
pub(super) fn deploy_cursor(rows: &Value) -> i64 {
    rows.as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["kind"] == "deploy_failed")
        .flat_map(|row| {
            [
                row["evidence"]["event_id"].as_i64(),
                row["cleared_evidence"]["event_id"]
                    .as_i64()
                    .or_else(|| row["cleared_event_id"].as_i64()),
            ]
        })
        .flatten()
        .max()
        .unwrap_or(0)
}

impl Monitor {
    /// An admission's wait and its clear.
    pub(super) fn admission_record(
        &mut self,
        event_id: i64,
        at_ms: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let kind = record["kind"].as_str().unwrap_or("execution");
        let matched = if kind == "execution" {
            format!(
                "execution:{}",
                record["agent_id"].as_str().unwrap_or_default()
            )
        } else {
            format!("gate:{}", record["task"].as_i64().unwrap_or_default())
        };
        match record["type"].as_str().unwrap_or_default() {
            "admission.waiting" => {
                let subject = if kind == "execution" {
                    record["agent_id"]
                        .as_str()
                        .unwrap_or("an execution")
                        .to_string()
                } else {
                    record["task"]
                        .as_i64()
                        .map_or_else(|| "a gate".to_string(), |task| format!("task #{task}"))
                };
                self.admitted.insert(
                    matched,
                    Pending {
                        event_id,
                        at_ms,
                        subject,
                        evidence: json!({
                            "kind": kind, "envelope_bytes": record["envelope_bytes"],
                            "measure": record["measure"],
                            "measured_bytes": record["measured_bytes"],
                            "threshold_bytes": record["threshold_bytes"],
                            "event_id": event_id,
                        }),
                    },
                );
            }
            "admission.admitted" => {
                if let Some(pending) = self.admitted.remove(&matched) {
                    out.push(Event::Clear {
                        key: format!("admission_wait:{}", pending.event_id),
                        evidence: json!({
                            "waited_ms": record["waited_ms"], "event_id": event_id,
                        }),
                    });
                }
            }
            _ => {}
        }
    }

    /// The model judge's crossing: a `down` waits for its bound, an `up`
    /// clears it (or forgets the `down` before it fired).
    pub(super) fn judge_record(
        &mut self,
        event_id: i64,
        at_ms: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let judge = record["judge"].as_str().unwrap_or("judge").to_string();
        match record["state"].as_str() {
            Some("down") => {
                // A second `down` with no `up` between keeps the first: the
                // judge has answered nothing since it.
                // The bound runs from the first failed call, when known.
                let first = record["first_failed_ms"]
                    .as_i64()
                    .unwrap_or(at_ms)
                    .min(at_ms);
                self.judge_down.entry(judge.clone()).or_insert(Pending {
                    event_id,
                    at_ms: first,
                    subject: judge,
                    evidence: json!({"error": scrub(record["error"].as_str().unwrap_or_default())}),
                });
            }
            Some("up") => {
                if let Some(pending) = self.judge_down.remove(&judge) {
                    out.push(Event::Clear {
                        key: format!("judge_down:{}", pending.event_id),
                        evidence: json!({
                            "event_id": event_id,
                            "failed_calls": record["failed_calls"],
                            "down_ms": at_ms.saturating_sub(pending.at_ms),
                        }),
                    });
                } else {
                    // Its `down` fell out of the history: the open alert
                    // still clears, without a span.
                    for key in self.open_keys("judge_down", &judge) {
                        out.push(Event::Clear {
                            key,
                            evidence: json!({
                                "event_id": event_id,
                                "failed_calls": record["failed_calls"],
                            }),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    /// A backup record: the stale one it clears, and 031's over-alert budget.
    pub(super) fn backup_record(
        &mut self,
        event_id: i64,
        at_ms: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let subject = if record["type"] == "backup.dumped" {
            "dump"
        } else {
            "bundle"
        };
        let key = record["keys"]
            .as_array()
            .and_then(|keys| keys.first())
            .and_then(Value::as_str)
            .map(str::to_string);
        self.backups.insert(
            subject,
            Backup {
                event_id,
                at_ms,
                key: key.clone(),
            },
        );
        for open in self.open_keys("backup_stale", subject) {
            out.push(Event::Clear {
                key: open,
                evidence: json!({"key": key, "event_id": event_id}),
            });
        }
        match record["over_alert"].as_bool() {
            Some(true) if self.open_keys("backup_budget", "r2").is_empty() => {
                out.push(Event::Fire {
                    key: format!("backup_budget:{event_id}"),
                    kind: "backup_budget",
                    subject: "r2".to_string(),
                    evidence: json!({
                        "held_bytes": record["held_bytes"],
                        "written_bytes": record["written_bytes"],
                        "alert_bytes": record["alert_bytes"],
                        "limit_bytes": record["limit_bytes"],
                        "skipped": record["skipped"], "event_id": event_id,
                    }),
                    text: format!(
                        "R2 holds {} bytes, over its alert threshold of {} (031)",
                        record["held_bytes"].as_i64().unwrap_or_default(),
                        record["alert_bytes"].as_i64().unwrap_or_default()
                    ),
                    notice: false,
                });
            }
            Some(false) => {
                for open in self.open_keys("backup_budget", "r2") {
                    out.push(Event::Clear {
                        key: open,
                        evidence: json!({
                            "held_bytes": record["held_bytes"], "event_id": event_id,
                        }),
                    });
                }
            }
            _ => {}
        }
    }

    /// A restore drill's verdict.
    pub(super) fn verified_record(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        if record["ok"].as_bool() == Some(false) {
            out.push(Event::Fire {
                key: format!("drill_failed:{event_id}"),
                kind: "drill_failed",
                subject: "drill".to_string(),
                evidence: json!({
                    "key": record["key"], "reason": record["reason"],
                    "events": record["events"], "max_event_id": record["max_event_id"],
                    "expected": record["expected"], "event_id": event_id,
                }),
                text: format!(
                    "the restore drill failed: {}",
                    record["reason"].as_str().unwrap_or("no reason given")
                ),
                notice: false,
            });
        } else {
            for open in self.open_keys("drill_failed", "drill") {
                out.push(Event::Clear {
                    key: open,
                    evidence: json!({"key": record["key"], "event_id": event_id}),
                });
            }
        }
    }

    /// A `backup.drilled.*` verdict (the controllers drill's per-controller
    /// records and the flat missions/transcripts/sync drills). It reuses the
    /// `drill_failed` kind and the per-occurrence key
    /// `drill_failed:<event_id>` that [`Self::verified_record`] established,
    /// so the Home critical action, the web titles and the kind drift
    /// contract need no new kind. The subject is the controller name for a
    /// compared controller, the resource suffix for a flat drill, and
    /// `controllers` for the one controller-less record a run writes when
    /// the backup itself cannot be restored. A passing record clears the
    /// open occurrence of its subject; any record that names a controller
    /// also closes a run-level unrestorable failure, because reaching the
    /// per-controller loop means the run restored its bundle.
    pub(super) fn drilled_record(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        let resource = record["type"].as_str().unwrap_or("");
        let subject = Self::drill_subject(resource, record);
        if record["ok"].as_bool() == Some(false) {
            let text = Self::drill_alert_text(resource, &subject, record);
            out.push(Event::Fire {
                key: format!("drill_failed:{event_id}"),
                kind: "drill_failed",
                subject,
                evidence: json!({
                    "drill": resource,
                    "controller": record["controller"],
                    "failure_category": record["failure_category"],
                    "reason": record["reason"],
                    "mismatches": record["mismatches"],
                    "bundle": record["bundle"],
                    "bundle_event_id": record["bundle_event_id"],
                    "run": record["run"],
                    "event_id": event_id,
                }),
                text,
                notice: false,
            });
        } else {
            for open in self.open_keys("drill_failed", &subject) {
                out.push(Event::Clear {
                    key: open,
                    evidence: json!({"event_id": event_id, "ok": true}),
                });
            }
        }
        if resource == "backup.drilled.controllers"
            && record["controller"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
        {
            for open in self.open_keys("drill_failed", "controllers") {
                out.push(Event::Clear {
                    key: open,
                    evidence: json!({"event_id": event_id, "ok": true}),
                });
            }
        }
    }

    /// The alert subject of a `backup.drilled.*` record.
    fn drill_subject(resource: &str, record: &Value) -> String {
        if resource == "backup.drilled.controllers" {
            return record["controller"]
                .as_str()
                .filter(|name| !name.is_empty())
                .map_or_else(|| "controllers".to_string(), str::to_string);
        }
        resource
            .strip_prefix("backup.drilled.")
            .filter(|suffix| !suffix.is_empty())
            .map_or_else(|| "drill".to_string(), str::to_string)
    }

    /// The one-line alert text for a drilled failure: the resource and
    /// controller, the machine category the drill writer classified the
    /// failure with (`unclassified` for records written before the field
    /// existed, which restart replay still reads), and the reason summary
    /// capped for the alert line. The `"<controller>: "` prefix the
    /// controllers writer adds to its reason is stripped so the name is
    /// not printed twice.
    fn drill_alert_text(resource: &str, subject: &str, record: &Value) -> String {
        let category = record["failure_category"]
            .as_str()
            .filter(|category| !category.is_empty())
            .unwrap_or("unclassified");
        let reason = record["reason"].as_str().unwrap_or("").trim();
        let reason = reason
            .strip_prefix(&format!("{subject}: "))
            .unwrap_or(reason);
        let reason: String = reason.chars().take(300).collect();
        if resource == "backup.drilled.controllers" {
            if record["controller"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
            {
                format!("restore drill controller '{subject}' failed ({category}): {reason}")
            } else {
                format!("restore drill controllers run failed ({category}): {reason}")
            }
        } else {
            format!("restore drill {subject} failed ({category}): {reason}")
        }
    }

    /// How a deploy of the live system ended (#54, deploy/deploy.sh): a
    /// failure fires `deploy_failed` while none is open (deploy-on-landing
    /// tries a failed main again after a while, and its failure then is the
    /// same occurrence), and a success, from any deploy, clears it.
    pub(super) fn deploy_record(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        let open = self.open_keys("deploy_failed", "deploy");
        if record["ok"].as_bool() == Some(false) {
            if open.is_empty() {
                let head = record["head"].as_str().unwrap_or_default();
                out.push(Event::Fire {
                    key: format!("deploy_failed:{event_id}"),
                    kind: "deploy_failed",
                    subject: "deploy".to_string(),
                    evidence: json!({"head": record["head"], "by": record["by"],
                                     "reason": record["reason"], "event_id": event_id}),
                    text: format!(
                        "{} deploy of {} failed: {}",
                        if record["by"] == "landing" {
                            "the landing's"
                        } else {
                            "the owner's"
                        },
                        head.get(..12).unwrap_or(head),
                        record["reason"]
                            .as_str()
                            .filter(|reason| !reason.is_empty())
                            .unwrap_or("no reason given")
                    ),
                    notice: false,
                });
            }
        } else if record["ok"].as_bool() == Some(true) {
            for key in open {
                out.push(Event::Clear {
                    key,
                    evidence: json!({"head": record["head"], "by": record["by"],
                                     "event_id": event_id}),
                });
            }
        }
    }

    /// A model login that expired, and the clear that a person fixed it.
    pub(super) fn auth_record(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        let execution = record["execution_id"].as_str().unwrap_or_default();
        match record["type"].as_str().unwrap_or_default() {
            "execution.interrupted" if record["cause"].as_str() == Some("model_auth") => {
                let key = format!("model_auth:{event_id}");
                self.auth.insert(execution.to_string(), key.clone());
                out.push(Event::Fire {
                    key,
                    kind: "model_auth",
                    subject: record["session_id"]
                        .as_str()
                        .unwrap_or("an execution")
                        .to_string(),
                    evidence: json!({
                        "agent_id": record["agent_id"], "execution_id": record["execution_id"],
                        "evidence": record["evidence"], "event_id": event_id,
                    }),
                    text: "the model login expired: a person must log the engine in again"
                        .to_string(),
                    notice: false,
                });
            }
            "execution.cleared" => {
                if let Some(key) = self.auth.remove(execution) {
                    out.push(Event::Clear {
                        key,
                        evidence: json!({
                            "waited_ms": record["waited_ms"], "event_id": event_id,
                        }),
                    });
                }
                if let Some(session) = record["session_id"].as_str() {
                    for key in self.open_keys("agent_stuck", session) {
                        out.push(Event::Clear {
                            key,
                            evidence: json!({
                                "execution_cleared": execution,
                                "session_id": session,
                                "waited_ms": record["waited_ms"],
                                "event_id": event_id,
                            }),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    /// The model judge's `down` records that reached their bound
    /// (`judge_down`), once each.
    pub(super) fn judge_bounds(&self, now: i64, out: &mut Vec<Event>) {
        for pending in self.judge_down.values() {
            let due = pending.at_ms.saturating_add(self.settings.judge_down_ms);
            let key = format!("judge_down:{}", pending.event_id);
            if now < due || self.known.contains_key(&key) {
                continue;
            }
            let error = pending.evidence["error"].as_str().unwrap_or_default();
            out.push(Event::Fire {
                key,
                kind: "judge_down",
                subject: pending.subject.clone(),
                evidence: json!({
                    "judge": pending.subject, "error": error,
                    "down_ms": now.saturating_sub(pending.at_ms),
                    "threshold_ms": self.settings.judge_down_ms,
                    "event_id": pending.event_id,
                }),
                text: format!(
                    "the model judge {} failed two calls in a row, the first {} s ago, \
                     and has answered none since: {error}",
                    pending.subject,
                    now.saturating_sub(pending.at_ms) / 1000
                ),
                notice: false,
            });
        }
    }
}
