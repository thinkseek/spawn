//! Operational alerts: admission waits, model judge, backups, restore drills, deploys, and model auth.

use serde_json::{Value, json};

use super::state::{Backup, Event, Monitor, Pending};
use super::util::scrub;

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

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum DrillScope {
    Verified,
    Flat(String),
    ControllersRun,
    Controller(String),
}

impl DrillScope {
    fn from_record(resource: &str, record: &Value) -> Self {
        if resource == "backup.drilled.controllers" {
            match record["controller"].as_str().filter(|n| !n.is_empty()) {
                Some(name) => Self::Controller(name.to_string()),
                None => Self::ControllersRun,
            }
        } else {
            Self::Flat(resource.to_string())
        }
    }

    fn matches_row(&self, row: &super::state::Row) -> bool {
        if row.kind != "drill_failed" || !row.open() {
            return false;
        }
        let ev = &row.evidence;
        match self {
            Self::Verified => row.subject == "drill" && ev["drill"].is_null(),
            Self::Flat(resource) => {
                ev["drill"].as_str() == Some(resource.as_str())
                    && ev["controller"].as_str().is_none_or(str::is_empty)
            }
            Self::ControllersRun => {
                ev["drill"].as_str() == Some("backup.drilled.controllers")
                    && ev["controller"].as_str().is_none_or(str::is_empty)
            }
            Self::Controller(name) => {
                ev["drill"].as_str() == Some("backup.drilled.controllers")
                    && ev["controller"].as_str() == Some(name.as_str())
            }
        }
    }
}

impl Monitor {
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
                        .map_or_else(|| "a gate".to_string(), |t| format!("task #{t}"))
                };
                self.admitted.insert(
                    matched,
                    Pending {
                        event_id,
                        at_ms,
                        subject,
                        evidence: json!({
                            "kind": kind, "envelope_bytes": record["envelope_bytes"],
                            "measure": record["measure"], "measured_bytes": record["measured_bytes"],
                            "threshold_bytes": record["threshold_bytes"], "event_id": event_id,
                        }),
                    },
                );
            }
            "admission.admitted" => {
                if let Some(pending) = self.admitted.remove(&matched) {
                    out.push(Event::clear(
                        format!("admission_wait:{}", pending.event_id),
                        json!({"waited_ms": record["waited_ms"], "event_id": event_id}),
                    ));
                }
            }
            _ => {}
        }
    }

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
                    out.push(Event::clear(
                        format!("judge_down:{}", pending.event_id),
                        json!({
                            "event_id": event_id, "failed_calls": record["failed_calls"],
                            "down_ms": at_ms.saturating_sub(pending.at_ms),
                        }),
                    ));
                } else {
                    self.clear_open(
                        "judge_down",
                        &judge,
                        &json!({"event_id": event_id, "failed_calls": record["failed_calls"]}),
                        out,
                    );
                }
            }
            _ => {}
        }
    }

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
        self.clear_open(
            "backup_stale",
            subject,
            &json!({"key": key, "event_id": event_id}),
            out,
        );
        let held_bytes = record["held_bytes"].as_u64().unwrap_or_default();
        let written_bytes = record["written_bytes"].as_u64().unwrap_or_default();
        let total_bytes = held_bytes.saturating_add(written_bytes);
        let alert_bytes = record["alert_bytes"].as_u64().unwrap_or_default();
        match record["over_alert"].as_bool() {
            Some(true) if self.open_keys("backup_budget", "r2").is_empty() => {
                out.push(Event::fire(
                    format!("backup_budget:{event_id}"),
                    "backup_budget",
                    "r2",
                    json!({
                        "held_bytes": record["held_bytes"],
                        "written_bytes": record["written_bytes"],
                        "total_bytes": total_bytes,
                        "alert_bytes": record["alert_bytes"],
                        "limit_bytes": record["limit_bytes"],
                        "skipped": record["skipped"], "event_id": event_id,
                    }),
                    format!(
                        "R2 holds {total_bytes} bytes, over its alert threshold of {alert_bytes} (031)"
                    ),
                ));
            }
            Some(false) => self.clear_open(
                "backup_budget",
                "r2",
                &json!({
                    "held_bytes": record["held_bytes"],
                    "written_bytes": record["written_bytes"],
                    "total_bytes": total_bytes,
                    "event_id": event_id,
                }),
                out,
            ),
            _ => {}
        }
    }

    pub(super) fn verified_record(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        if record["ok"].as_bool() == Some(false) {
            out.push(Event::fire(
                format!("drill_failed:{event_id}"),
                "drill_failed",
                "drill",
                json!({
                    "key": record["key"], "reason": record["reason"],
                    "events": record["events"], "max_event_id": record["max_event_id"],
                    "expected": record["expected"], "event_id": event_id,
                }),
                format!(
                    "the restore drill failed: {}",
                    record["reason"].as_str().unwrap_or("no reason given")
                ),
            ));
        } else {
            Self::clear_keys(
                self.open_drill_keys(&DrillScope::Verified),
                &json!({"key": record["key"], "event_id": event_id}),
                out,
            );
        }
    }

    pub(super) fn open_drill_keys(&self, scope: &DrillScope) -> Vec<String> {
        self.known
            .iter()
            .filter(|(_, row)| scope.matches_row(row))
            .map(|(k, _)| k.clone())
            .collect()
    }

    fn record_drill_pass(
        &mut self,
        scope: &DrillScope,
        run: Option<i64>,
        event_id: i64,
        raw_run: &Value,
        out: &mut Vec<Event>,
    ) {
        if let Some(run) = run {
            self.drilled_pass_run
                .entry(scope.clone())
                .and_modify(|passed| *passed = (*passed).max(run))
                .or_insert(run);
        }
        Self::clear_keys(
            self.open_drill_keys(scope),
            &json!({"event_id": event_id, "ok": true, "run": raw_run}),
            out,
        );
    }

    pub(super) fn drilled_record(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        let resource = record["type"].as_str().unwrap_or("");
        let scope = DrillScope::from_record(resource, record);
        let subject = Self::drill_subject(resource, record);
        let run = record["run"].as_i64();
        if record["ok"].as_bool() == Some(false) {
            let stale = run.is_some_and(|r| {
                self.drilled_pass_run
                    .get(&scope)
                    .is_some_and(|&passed| passed > r)
            });
            if !stale {
                let text = Self::drill_alert_text(resource, &subject, record);
                out.push(Event::fire(
                    format!("drill_failed:{event_id}"),
                    "drill_failed",
                    subject,
                    json!({
                        "drill": resource, "controller": record["controller"],
                        "failure_category": record["failure_category"],
                        "reason": record["reason"], "mismatches": record["mismatches"],
                        "bundle": record["bundle"], "bundle_event_id": record["bundle_event_id"],
                        "run": record["run"], "event_id": event_id,
                    }),
                    text,
                ));
            }
        } else {
            self.record_drill_pass(&scope, run, event_id, &record["run"], out);
        }
        if matches!(scope, DrillScope::Controller(_)) {
            self.record_drill_pass(
                &DrillScope::ControllersRun,
                run,
                event_id,
                &record["run"],
                out,
            );
        }
    }

    fn drill_subject(resource: &str, record: &Value) -> String {
        if resource == "backup.drilled.controllers" {
            return record["controller"]
                .as_str()
                .filter(|n| !n.is_empty())
                .map_or_else(|| "controllers".to_string(), str::to_string);
        }
        resource
            .strip_prefix("backup.drilled.")
            .filter(|s| !s.is_empty())
            .map_or_else(|| "drill".to_string(), str::to_string)
    }

    fn drill_alert_text(resource: &str, subject: &str, record: &Value) -> String {
        let category = record["failure_category"]
            .as_str()
            .filter(|c| !c.is_empty())
            .unwrap_or("unclassified");
        let reason = record["reason"].as_str().unwrap_or("").trim();
        let reason: String = reason
            .strip_prefix(&format!("{subject}: "))
            .unwrap_or(reason)
            .chars()
            .take(300)
            .collect();
        if resource == "backup.drilled.controllers" {
            if record["controller"].as_str().is_some_and(|n| !n.is_empty()) {
                format!("restore drill controller '{subject}' failed ({category}): {reason}")
            } else {
                format!("restore drill controllers run failed ({category}): {reason}")
            }
        } else {
            format!("restore drill {subject} failed ({category}): {reason}")
        }
    }

    pub(super) fn deploy_record(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        let open = self.open_keys("deploy_failed", "deploy");
        match record["ok"].as_bool() {
            Some(false) if open.is_empty() => {
                let head = record["head"].as_str().unwrap_or_default();
                out.push(Event::fire(
                    format!("deploy_failed:{event_id}"),
                    "deploy_failed",
                    "deploy",
                    json!({
                        "head": record["head"], "by": record["by"],
                        "reason": record["reason"], "event_id": event_id,
                    }),
                    format!(
                        "{} deploy of {} failed: {}",
                        if record["by"] == "landing" {
                            "the landing's"
                        } else {
                            "the owner's"
                        },
                        head.get(..12).unwrap_or(head),
                        record["reason"]
                            .as_str()
                            .filter(|r| !r.is_empty())
                            .unwrap_or("no reason given")
                    ),
                ));
            }
            Some(true) => Self::clear_keys(
                open,
                &json!({"head": record["head"], "by": record["by"], "event_id": event_id}),
                out,
            ),
            _ => {}
        }
    }

    pub(super) fn auth_record(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        let execution = record["execution_id"].as_str().unwrap_or_default();
        match record["type"].as_str().unwrap_or_default() {
            "execution.interrupted" if record["cause"].as_str() == Some("model_auth") => {
                let key = format!("model_auth:{event_id}");
                self.auth.insert(execution.to_string(), key.clone());
                out.push(Event::fire(
                    key,
                    "model_auth",
                    record["session_id"].as_str().unwrap_or("an execution"),
                    json!({
                        "agent_id": record["agent_id"], "execution_id": record["execution_id"],
                        "evidence": record["evidence"], "event_id": event_id,
                    }),
                    "the model login expired: a person must log the engine in again".to_string(),
                ));
            }
            "execution.cleared" => {
                if let Some(key) = self.auth.remove(execution) {
                    out.push(Event::clear(
                        key,
                        json!({"waited_ms": record["waited_ms"], "event_id": event_id}),
                    ));
                }
            }
            _ => {}
        }
    }

    pub(super) fn judge_bounds(&self, now: i64, out: &mut Vec<Event>) {
        for pending in self.judge_down.values() {
            let key = format!("judge_down:{}", pending.event_id);
            if now < pending.at_ms.saturating_add(self.settings.judge_down_ms)
                || self.known.contains_key(&key)
            {
                continue;
            }
            let error = pending.evidence["error"].as_str().unwrap_or_default();
            let down_ms = now.saturating_sub(pending.at_ms);
            out.push(Event::fire(
                key,
                "judge_down",
                pending.subject.clone(),
                json!({
                    "judge": pending.subject, "error": error, "down_ms": down_ms,
                    "threshold_ms": self.settings.judge_down_ms, "event_id": pending.event_id,
                }),
                format!(
                    "the model judge {} failed two calls in a row, the first {} s ago, \
                     and has answered none since: {error}",
                    pending.subject,
                    down_ms / 1000
                ),
            ));
        }
    }
}

const WATCHDOG_STALE_MS: i64 = 900_000;
const GRAFT_MONITOR_ALERT_KINDS: &[&str] = &["graft_watchdog_stale", "graft_host_alert"];
const GRAFT_HOST_ALERT_KIND: &str = "graft_host_alert";
const GRAFT_PATROL_ALERT_KIND: &str = "graft_unhealthy";
/// Watchdog alert code for unhealthy graftd peers; the one condition shared
/// between the monitor host alerts and the ops patrol probe.
pub(crate) const GRAFT_UNHEALTHY_PEERS_CODE: &str = "graft_unhealthy_peers";
const GRAFT_HOST_ALERT_TEXT_PREFIX: &str = "graft host alert: ";

fn env_nonempty(k: &str) -> Option<String> {
    crate::config::env_value(k).filter(|v| !v.trim().is_empty())
}

pub(crate) fn graft_monitor_dir() -> std::path::PathBuf {
    if let Some(d) = env_nonempty("SPAWN_GRAFT_MONITOR_DIR") {
        return std::path::PathBuf::from(d);
    }
    let base = env_nonempty("SPAWN_STATE_DIR")
        .or_else(|| env_nonempty("XDG_STATE_HOME").map(|p| format!("{p}/spawn")))
        .or_else(|| env_nonempty("HOME").map(|h| format!("{h}/.local/state/spawn")))
        .unwrap_or_else(|| "/tmp/spawn-state".into());
    std::path::PathBuf::from(base).join("graft-monitor")
}

fn expected_graft_monitor_hosts() -> Vec<String> {
    env_nonempty("SPAWN_GRAFT_MONITOR_HOSTS")
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Extract the comma-separated watchdog codes from a `graft host alert: ...` text.
fn graft_host_alert_codes(text: &str) -> Vec<&str> {
    // Older/hand-written rows may carry only the code list without the prefix.
    let codes = text
        .strip_prefix(GRAFT_HOST_ALERT_TEXT_PREFIX)
        .unwrap_or(text);
    codes
        .split(',')
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .collect()
}

/// Whether alert `evidence` structurally names the peers code or a non-empty
/// unhealthy-peer list (future-proofing; current rows carry the code in text).
fn evidence_reports_unhealthy_peers(evidence: &Value) -> bool {
    let code_list = ["codes", "alerts"].iter().any(|key| {
        evidence
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|code| code == GRAFT_UNHEALTHY_PEERS_CODE)
            })
    });
    let peer_list = evidence
        .get("unhealthy_peers")
        .and_then(Value::as_array)
        .is_some_and(|peers| {
            peers
                .iter()
                .any(|peer| peer.as_str().is_some_and(|name| !name.is_empty()))
        });
    code_list || peer_list
}

/// Whether an open `graft_host_alert` row reports the unhealthy-peers condition.
pub(crate) fn graft_host_row_reports_unhealthy_peers(row: &Value) -> bool {
    if row["kind"].as_str() != Some(GRAFT_HOST_ALERT_KIND) {
        return false;
    }
    let text = row["text"].as_str().unwrap_or("");
    graft_host_alert_codes(text).contains(&GRAFT_UNHEALTHY_PEERS_CODE)
        || evidence_reports_unhealthy_peers(&row["evidence"])
}

/// Classify a patrol probe reason as the unhealthy-peers condition. The current
/// wording is `unhealthy graft peers: ...`; the older unit-test fixture phrasing
/// `graft peer sync unhealthy: ...` is accepted as well.
pub(crate) fn graft_reason_reports_unhealthy_peers(reason: &str) -> bool {
    reason.contains("unhealthy graft peers") || reason.contains("graft peer sync unhealthy")
}

/// Whether an open ops-patrol `graft_unhealthy` row is the unhealthy-peers failure
/// rather than a health-check/metrics/config failure.
pub(crate) fn graft_patrol_row_reports_unhealthy_peers(row: &Value) -> bool {
    if row["kind"].as_str() != Some(GRAFT_PATROL_ALERT_KIND) {
        return false;
    }
    let text = row["text"].as_str().unwrap_or("");
    graft_reason_reports_unhealthy_peers(text)
        || row["evidence"].get("condition").and_then(Value::as_str) == Some("unhealthy_peers")
        || evidence_reports_unhealthy_peers(&row["evidence"])
}

/// Any open graft-monitor host alert reporting unhealthy peers.
pub(crate) fn open_graft_host_peers_alert(store: &spawn_postgres::PostgresStore) -> bool {
    store
        .open_alert_rows_of(&[GRAFT_HOST_ALERT_KIND])
        .unwrap_or_default()
        .iter()
        .any(graft_host_row_reports_unhealthy_peers)
}

/// Any open ops-patrol unhealthy-peers alert.
pub(crate) fn open_graft_patrol_peers_alert(store: &spawn_postgres::PostgresStore) -> bool {
    store
        .open_alert_rows_of(&[GRAFT_PATROL_ALERT_KIND])
        .unwrap_or_default()
        .iter()
        .any(graft_patrol_row_reports_unhealthy_peers)
}

/// Evaluate disk-persisted `graft-monitor/*.jsonl` samples into desired open
/// PG alert keys `(key, kind, subject, text)`.
pub(crate) fn desired_graft_monitor_alerts(
    dir: &std::path::Path,
    at_ms: i64,
    expected_hosts: &[String],
) -> Vec<(String, &'static str, String, String)> {
    let mut out = Vec::new();
    let mut seen_hosts = std::collections::BTreeSet::new();
    let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|s| s == "jsonl"))
        .collect();
    paths.sort();
    paths.truncate(16);
    for path in paths {
        let Some(latest) = std::fs::read_to_string(&path).ok().and_then(|raw| {
            raw.lines()
                .rev()
                .find_map(|l| serde_json::from_str::<Value>(l).ok())
        }) else {
            continue;
        };
        let host = latest["host"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if host.is_empty() {
            continue;
        }
        seen_hosts.insert(host.clone());
        let sample_at = latest["at_ms"].as_i64().unwrap_or(0);
        let age_ms = at_ms.saturating_sub(sample_at);
        if age_ms > WATCHDOG_STALE_MS {
            let ts = latest["ts"].as_str().unwrap_or("");
            out.push((
                format!("graft_watchdog_stale:{host}"),
                "graft_watchdog_stale",
                host.clone(),
                format!(
                    "graft watchdog on {host} stale for {}m (last sample {ts})",
                    age_ms / 60_000,
                ),
            ));
        }
        let alerts: Vec<&str> = latest["alerts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let active = latest["active"].as_bool().unwrap_or(false);
        let health_ok = latest["health_ok"].as_bool().unwrap_or(false);
        if !alerts.is_empty() || !health_ok || !active {
            let codes = if alerts.is_empty() {
                "graftd_unhealthy".to_string()
            } else {
                alerts.join(",")
            };
            out.push((
                format!("graft_host_alert:{host}"),
                "graft_host_alert",
                host,
                format!("{GRAFT_HOST_ALERT_TEXT_PREFIX}{codes}"),
            ));
        }
    }
    for host in expected_hosts {
        if !seen_hosts.contains(host) {
            out.push((
                format!("graft_watchdog_stale:{host}"),
                "graft_watchdog_stale",
                host.clone(),
                format!("graft watchdog on expected host {host} has never reported"),
            ));
        }
    }
    out
}

pub(crate) fn sync_graft_monitor_alerts_in(
    store: &spawn_postgres::PostgresStore,
    dir: &std::path::Path,
    at_ms: i64,
    expected_hosts: &[String],
) {
    let desired = desired_graft_monitor_alerts(dir, at_ms, expected_hosts);
    let open = store
        .open_alert_rows_of(GRAFT_MONITOR_ALERT_KINDS)
        .unwrap_or_default();
    // Group open rows by (kind, subject) so both legacy static keys (`graft_host_alert:desktop`)
    // and timestamped episode keys (`graft_host_alert:desktop:<at_ms>`) deduplicate and clear
    // cleanly, while future episodes can re-fire without violating unique `spawn_alerts.key`.
    let mut open_by_scope: std::collections::BTreeMap<(String, String), Vec<String>> =
        std::collections::BTreeMap::new();
    for r in &open {
        if let (Some(key), Some(kind), Some(subject)) =
            (r["key"].as_str(), r["kind"].as_str(), r["subject"].as_str())
        {
            open_by_scope
                .entry((kind.to_string(), subject.to_string()))
                .or_default()
                .push(key.to_string());
        }
    }
    // The ops patrol probes the same local graftd and owns the `graft_unhealthy`
    // alert family. When its unhealthy-peers alert is already open, do not emit
    // a second host alert for that same condition; the peers code is dropped
    // from a mixed host sample so co-reported codes (e.g. `graft_rss_warn`)
    // still alert independently.
    let patrol_peers_open = open_graft_patrol_peers_alert(store);
    let stamp = at_ms.max(0);
    let mut want_scopes = std::collections::BTreeSet::new();
    for (prefix, kind, subject, text) in desired {
        let scope = (kind.to_string(), subject.clone());
        let effective_text = if kind == GRAFT_HOST_ALERT_KIND
            && patrol_peers_open
            && graft_host_alert_codes(&text).contains(&GRAFT_UNHEALTHY_PEERS_CODE)
        {
            let remaining: Vec<&str> = graft_host_alert_codes(&text)
                .into_iter()
                .filter(|code| *code != GRAFT_UNHEALTHY_PEERS_CODE)
                .collect();
            if remaining.is_empty() {
                // The peers condition is owned by the open patrol alert; leave
                // the scope undesired so any stale host row is cleared below.
                continue;
            }
            format!("{GRAFT_HOST_ALERT_TEXT_PREFIX}{}", remaining.join(","))
        } else {
            text
        };
        want_scopes.insert(scope.clone());
        if !open_by_scope.contains_key(&scope) {
            let key = format!("{prefix}:{stamp}");
            let rec = json!({
                "type": "alert.fired", "key": key, "kind": kind, "subject": subject,
                "evidence": {"source": "graft_monitor"},
                "text": spawn_core::redact::redact(&effective_text), "notice": false,
            });
            if let Err(error) = store.alert_record(&rec) {
                eprintln!("spawn alerts: graft_monitor rejected alert.fired {key}: {error}");
            }
        }
    }
    for ((kind, subject), keys) in open_by_scope {
        if !want_scopes.contains(&(kind.clone(), subject.clone())) {
            for key in keys {
                let rec = json!({
                    "type": "alert.cleared", "key": key, "kind": kind, "subject": subject,
                    "evidence": {"source": "graft_monitor"},
                });
                if let Err(error) = store.alert_record(&rec) {
                    eprintln!("spawn alerts: graft_monitor rejected alert.cleared {key}: {error}");
                }
            }
        }
    }
}

pub(super) fn sync_graft_monitor_alerts(store: &spawn_postgres::PostgresStore, at_ms: i64) {
    let dir = graft_monitor_dir();
    let expected = expected_graft_monitor_hosts();
    if dir.is_dir() || !expected.is_empty() {
        sync_graft_monitor_alerts_in(store, &dir, at_ms, &expected);
    }
}
