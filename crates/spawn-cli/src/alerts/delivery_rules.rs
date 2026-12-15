//! Delivery-ledger alert rules (`cost_budget`, `task_gate_wait_stalled`, `unverified_landings`, `owner_request_waiting`, `task_parked`).

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, GateJob, Monitor, Pending};
use super::util::{DAY_MS, idle_words, utc_day};

impl Monitor {
    pub(super) fn read_budgets(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let day_start = now - now.rem_euclid(DAY_MS);
        match store.cost_budgets(day_start, now.saturating_add(1)) {
            Ok(reading) => self.budgets(now, &reading, out),
            Err(error) => lines.push(format!("alerts: the daily budgets: {error}")),
        }
    }

    pub(super) fn budgets(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        let day = utc_day(now);
        let mut over: HashMap<String, (f64, f64)> = HashMap::new();
        let mut read: HashMap<String, (f64, f64)> = HashMap::new();
        for row in reading.as_array().into_iter().flatten() {
            let (Some(mission), Some(budget)) =
                (row["mission"].as_i64(), row["budget_usd"].as_f64())
            else {
                continue;
            };
            let spent = row["spent_usd"].as_f64().unwrap_or_default();
            let subject = format!("mission #{mission}");
            read.insert(subject.clone(), (spent, budget));
            if budget > 0.0 && spent >= budget {
                over.insert(subject.clone(), (spent, budget));
                let key = format!("cost_budget:{mission}:{day}");
                if !self.known.contains_key(&key) {
                    out.push(Event::fire(
                        key,
                        "cost_budget",
                        subject.clone(),
                        json!({
                            "day": day, "spent_usd": spent, "budget_usd": budget, "reading_ms": now,
                        }),
                        format!(
                            "{subject} spent {} today (UTC), over its {} daily budget",
                            crate::cost::dollars(spent),
                            crate::cost::dollars(budget)
                        ),
                    ));
                }
            }
        }
        let open: Vec<(String, String)> = self
            .known
            .iter()
            .filter(|(_, r)| r.open() && r.kind == "cost_budget")
            .map(|(k, r)| (k.clone(), r.subject.clone()))
            .collect();
        for (key, subject) in open {
            let today = key.ends_with(&format!(":{day}"));
            if today && over.contains_key(&subject) {
                continue;
            }
            let evidence = match read.get(&subject) {
                _ if !today => json!({"day": day, "reading_ms": now, "why": "the day ended"}),
                Some((spent, budget)) => json!({
                    "day": day, "spent_usd": spent, "budget_usd": budget, "reading_ms": now,
                    "why": "under the daily budget",
                }),
                None => json!({"day": day, "reading_ms": now, "why": "no daily budget"}),
            };
            out.push(Event::clear(key, evidence));
        }
    }
}

pub(super) const GATE_JOB_WINDOW_MS: i64 = 7 * 86_400_000;

impl Monitor {
    pub(super) fn seed_gate_episodes(&mut self, rows: &Value) {
        for row in rows.as_array().into_iter().flatten() {
            if let Some((task, job, at)) = gate_episode(row) {
                self.remember_gate_episode(task, job, at);
            }
        }
    }

    pub(super) fn read_gates(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        match store.alert_gate_jobs(now.saturating_sub(GATE_JOB_WINDOW_MS)) {
            Ok(jobs) => self.gates(&jobs, now, out),
            Err(error) => lines.push(format!("alerts: the remote gate jobs: {error}")),
        }
    }

    pub(super) fn gates(&mut self, jobs: &Value, now: i64, out: &mut Vec<Event>) {
        self.gate_jobs.clear();
        for row in jobs.as_array().into_iter().flatten() {
            if let (Some(task), Some(job)) = (row["task"].as_i64(), GateJob::from_value(row)) {
                self.gate_jobs.entry(task).or_default().push(job);
            }
        }
        for (task, jobs) in &self.gate_jobs {
            let Some(running) = jobs
                .iter()
                .filter(|j| j.running(now))
                .max_by_key(|j| j.leased_at_ms)
            else {
                continue;
            };
            self.clear_open(
                "task_gate_wait_stalled",
                &format!("task #{task}"),
                &json!({
                    "task": task, "kind": "task_gate_wait_stalled",
                    "gate_job": running.job, "gate_state": running.state,
                    "node_id": running.node_id, "leased_at_ms": running.leased_at_ms,
                    "lease_expires_ms": running.lease_expires_ms,
                    "timeout_ms": running.timeout_ms, "reading_ms": now,
                    "reason": "a remote gate holds the task and is still judging it",
                }),
                out,
            );
        }
    }
}

fn gate_episode(row: &Value) -> Option<(i64, String, i64)> {
    if row["kind"].as_str() != Some("task_gate_wait_stalled") {
        return None;
    }
    let mut parts = row["key"].as_str()?.split(':');
    parts.next()?;
    let task: i64 = parts.next()?.parse().ok()?;
    parts.next()?;
    let key_job = parts.next();
    let cleared_job = row["cleared_evidence"]["gate_job"].as_str();
    let evidence_job = row["evidence"]["gate_job"].as_str();
    let cleared = row["state"].as_str() != Some("open");
    let job = if cleared {
        cleared_job.or(key_job).or(evidence_job)
    } else {
        key_job.or(cleared_job).or(evidence_job)
    }?
    .to_string();
    let fired_at = row["fired_at_ms"].as_i64().unwrap_or(0);
    let at = if cleared {
        row["cleared_at_ms"].as_i64().unwrap_or(0).max(fired_at)
    } else {
        fired_at
    };
    Some((task, job, at))
}

impl Monitor {
    pub(super) fn read_unverified(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let Some(old_at) = self.unverified_old_at(now) else {
            return;
        };
        match store.unverified_landings(crate::verify::LISTED_SINCE_MS, old_at) {
            Ok(reading) => self.unverified(now, &reading, out),
            Err(error) => lines.push(format!("alerts: the unverified landings: {error}")),
        }
    }

    pub(super) fn unverified_old_at(&self, now: i64) -> Option<i64> {
        (self.settings.unverified_ms != 0).then(|| now.saturating_sub(self.settings.unverified_ms))
    }

    pub(super) fn unverified(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        const KIND: &str = "unverified_landings";
        const SUBJECT: &str = "objectives";
        let old = reading["old"].as_i64().unwrap_or_default();
        let unverified = reading["unverified"].as_i64().unwrap_or_default();
        let open = self.open_keys(KIND, SUBJECT);
        if old == 0 {
            Self::clear_keys(
                open,
                &json!({"old": 0, "unverified": unverified, "reading_ms": now}),
                out,
            );
            return;
        }
        let newest = reading["newest_old_ms"].as_i64().unwrap_or_default();
        let bound = self.settings.unverified_ms;
        let span = if bound == DAY_MS {
            "a day".to_string()
        } else {
            idle_words(bound)
        };
        let (objectives, them) = if old == 1 {
            ("objective", "it")
        } else {
            ("objectives", "them")
        };
        let text = format!(
            "{old} landed {objectives} unverified for over {span}: spawn verify list names {them}"
        );
        let evidence = json!({
            "old": old, "unverified": unverified, "unverified_ms": bound,
            "newest_landed_ms": newest, "listed_since_ms": crate::verify::LISTED_SINCE_MS,
            "reading_ms": now,
        });
        if !open.is_empty() {
            for key in open {
                let Some(row) = self.known.get(&key) else {
                    continue;
                };
                if row.evidence["old"].as_i64() == Some(old)
                    && row.evidence["newest_landed_ms"].as_i64() == Some(newest)
                {
                    continue;
                }
                let mut updated = evidence.clone();
                updated["fired_old"] = json!(
                    row.evidence["fired_old"]
                        .as_i64()
                        .or_else(|| row.evidence["old"].as_i64())
                );
                out.push(Event::update(key, updated, text.clone()));
            }
            return;
        }
        out.push(Event::fire(
            format!("{KIND}:{newest}:{now}"),
            KIND,
            SUBJECT,
            evidence,
            text,
        ));
    }
}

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

impl Monitor {
    pub(super) fn seed_parked(&mut self) {
        for (key, row) in &self.known {
            if row.open()
                && row.kind == "task_parked"
                && let Some(task) = row.evidence["task"].as_i64()
            {
                self.parked.insert(task, key.clone());
            }
        }
    }

    pub(super) fn start_parked(&mut self, mirror: &Value, now: i64, out: &mut Vec<Event>) {
        let parked: BTreeMap<i64, (i64, &Value)> = mirror["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let by = &t["parked"];
                Some((t["id"].as_i64()?, (by["event_id"].as_i64()?, &by["record"])))
            })
            .collect();
        for (task, key) in std::mem::take(&mut self.parked) {
            match parked.get(&task) {
                Some((ev, _)) if key == format!("task_parked:{task}:{ev}") => {
                    self.parked.insert(task, key);
                }
                _ => out.push(Event::clear(
                    key,
                    json!({"cause": "not_parked", "reading_ms": now}),
                )),
            }
        }
        for (task, (ev, record)) in parked {
            let key = format!("task_parked:{task}:{ev}");
            if !self.parked.contains_key(&task) && !self.known.contains_key(&key) {
                self.fire_parked(ev, task, record, out);
            }
        }
    }

    pub(super) fn parked_record(
        &mut self,
        event_id: i64,
        task: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let kind = record["type"].as_str().unwrap_or_default();
        let verdict = record["verdict"].as_str();
        let parks = kind == "task.gated"
            && verdict == Some("host_fault")
            && record["evidence"].as_str() == Some("load_sensitive_parked");
        let clears = match kind {
            "task.released" | "task.landed" | "task.cancelled" | "task.aborted"
            | "task.over_budget" => true,
            "task.gated" => !parks && !matches!(verdict, Some("no_room" | "stale")),
            _ => false,
        };
        if clears && let Some(key) = self.parked.remove(&task) {
            let mut evidence = json!({"event_id": event_id, "record": kind});
            if kind == "task.released" {
                evidence["by"] = record["by"].clone();
                evidence["reason"] = record["reason"].clone();
            } else if kind == "task.gated" {
                evidence["verdict"] = json!(verdict);
            }
            out.push(Event::clear(key, evidence));
        }
        if parks && !self.parked.contains_key(&task) {
            self.fire_parked(event_id, task, record, out);
        }
    }

    fn fire_parked(&mut self, event_id: i64, task: i64, record: &Value, out: &mut Vec<Event>) {
        let key = format!("task_parked:{task}:{event_id}");
        let mission = self.tasks.get(&task).map(|t| t.mission);
        let pushed = record["pushed"].as_str().unwrap_or("?");
        let owners = record["owners"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                let scenario = entry["scenario"].as_str().unwrap_or("a scenario");
                match entry["owner"].as_str() {
                    Some(owner) => format!("{scenario} (root fix: {owner})"),
                    None => format!("{scenario} (no root-fix owner named in scenario-owners)"),
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let command = format!("spawn task release --id {task} --reason <why>");
        self.parked.insert(task, key.clone());
        out.push(Event::fire(
            key,
            "task_parked",
            format!("task #{task}"),
            json!({
                "task": task, "mission": mission, "pushed": pushed,
                "scenarios": record["sensitive"], "owners": record["owners"],
                "event_id": event_id, "command": command,
            }),
            format!(
                "task #{task}{}: its pushed commit {} was load-sensitive twice: {owners}. It is \
                 not judged again until a new commit is pushed or a person releases it \
                 ({command}); the mission's other tasks go on",
                mission.map_or_else(String::new, |m| format!(" (mission #{m})")),
                pushed.get(..12).unwrap_or(pushed)
            ),
        ));
    }
}
