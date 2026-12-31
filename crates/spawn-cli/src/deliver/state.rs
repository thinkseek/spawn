//! Delivery domain state: task rows, work bundle, retry waits, attempts, engines, pauses, cancels.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use spawn_core::bridge::{MAY_HAVE_TYPED, PANE_NOT_READY};
use spawn_core::command::CommandAction;
use spawn_core::driver::DEFAULT;
use spawn_core::event::ModelProfile;
use spawn_core::mission::TaskState;
use spawn_postgres::PostgresStore;

use super::REPORT;
use super::orders::{News, next_up, reassign_held};
use super::prompts::one_line;
use crate::dispatch::{Escalation, Facts, Order, Sent, Why};

// --- Task Rows & Lineage ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) struct Moved {
    pub(crate) id: i64,
    pub(crate) at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Attempt {
    #[serde(default)]
    pub(crate) command: Option<i64>,
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reissue {
    pub(crate) task: i64,
    pub(crate) attempts: Vec<Attempt>,
}

fn open_state() -> String {
    "open".to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TaskPin {
    #[default]
    Unpinned,
    Pinned,
}

fn deserialize_task_pin<'de, D: serde::Deserializer<'de>>(d: D) -> Result<TaskPin, D::Error> {
    Ok(if bool::deserialize(d)? {
        TaskPin::Pinned
    } else {
        TaskPin::Unpinned
    })
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TaskRow {
    pub(crate) id: i64,
    pub(crate) mission_id: i64,
    pub(crate) kind: String,
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    pub(crate) brief: String,
    pub(crate) state: TaskState,
    #[serde(default)]
    pub(crate) revisions: i32,
    #[serde(default)]
    pub(crate) review_note: Option<String>,
    #[serde(default)]
    pub(crate) mission_text: String,
    #[serde(default)]
    pub(crate) charter: Option<String>,
    #[serde(default)]
    pub(crate) resident: Option<String>,
    #[serde(default)]
    pub(crate) gated: bool,
    #[serde(default = "open_state")]
    pub(crate) mission_state: String,
    #[serde(default)]
    pub(crate) mission_halted: bool,
    #[serde(default)]
    pub(crate) model: ModelProfile,
    #[serde(default)]
    pub(crate) reissue_of: Option<i64>,
    #[serde(default)]
    pub(crate) reissued_attempts: Option<Vec<Attempt>>,
    #[serde(default)]
    pub(crate) reassign_of: Option<i64>,
    #[serde(default)]
    pub(crate) reassign_from_session: Option<String>,
    #[serde(default)]
    pub(crate) reassigned_as: Option<i64>,
    #[serde(default)]
    pub(crate) reassigned_to_session: Option<String>,
    #[serde(default)]
    pub(crate) restart: Option<Restart>,
    #[serde(default, rename = "pinned", deserialize_with = "deserialize_task_pin")]
    pub(crate) pin: TaskPin,
    #[serde(default)]
    pub(crate) preset_id: Option<String>,
    #[serde(default)]
    pub(crate) preset_engine: Option<String>,
    #[serde(default)]
    pub(crate) preset_model_label: Option<String>,
    #[serde(default)]
    pub(crate) contract: Option<spawn_postgres::HeldContract>,
    #[serde(default)]
    pub(crate) remote_job: Option<String>,
    #[serde(default)]
    pub(crate) reassign_from_job: Option<String>,
    #[serde(default)]
    pub(crate) placement: TaskPlacement,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskPlacement {
    #[default]
    Local,
    Remote,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Resident {
    pub(crate) name: String,
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) pool: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Restart {
    pub(crate) n: i64,
    #[serde(default)]
    pub(crate) execution_id: Option<String>,
    #[serde(default)]
    pub(crate) by: Option<String>,
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

pub(crate) fn restart_stop_key(task: i64, n: i64) -> String {
    format!("restart-{task}-{n}-stop")
}

pub(crate) fn restart_key(task: i64, n: i64) -> String {
    format!("restart-{task}-{n}")
}

pub(crate) fn reassign_stop_key(task: i64) -> String {
    format!("reassign-{task}-stop")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Predecessor<'a> {
    Reissue {
        of: i64,
        attempts: &'a [Attempt],
    },
    Reassign {
        of: i64,
        from_session: Option<&'a str>,
    },
}

impl TaskRow {
    pub(crate) fn predecessor(&self) -> Result<Option<Predecessor<'_>>, String> {
        let attempts = self.reissued_attempts.as_deref();
        let from_session = self.reassign_from_session.as_deref();
        match (self.reissue_of, self.reassign_of) {
            (Some(_), Some(_)) => Err(format!(
                "task {}: `reissue_of` and `reassign_of` name two earlier tasks",
                self.id
            )),
            (Some(of), None) if from_session.is_none() => Ok(Some(Predecessor::Reissue {
                of,
                attempts: attempts.unwrap_or_default(),
            })),
            (None, Some(of)) if attempts.is_none() => {
                Ok(Some(Predecessor::Reassign { of, from_session }))
            }
            (None, None) if attempts.is_none() && from_session.is_none() => Ok(None),
            _ => Err(format!(
                "task {}: `reissued_attempts` belongs to a re-issue and \
                 `reassign_from_session` to a reassign",
                self.id
            )),
        }
    }

    pub(super) fn is_revision(&self) -> bool {
        self.state == TaskState::Revise
    }

    pub(super) fn is_finished(&self) -> bool {
        matches!(self.state, TaskState::Cancelled | TaskState::Landed)
            || (self.state == TaskState::Accepted && !self.gated)
    }

    pub(crate) fn is_a_nodes_work(&self) -> bool {
        self.placement == TaskPlacement::Remote || self.remote_job.is_some()
    }

    pub(super) fn retires_its_worker_here(&self) -> bool {
        self.is_finished() && self.kind == "ephemeral" && !self.is_a_nodes_work()
    }

    pub(super) fn reissuable(&self) -> bool {
        self.state == TaskState::Assigned
            && self.placement == TaskPlacement::Local
            && self.revisions == 0
            && matches!(
                self.predecessor(),
                Ok(None | Some(Predecessor::Reassign { .. }))
            )
    }

    pub(crate) fn delivery_key(&self) -> String {
        format!("deliver-{}-{}", self.id, self.revisions)
    }

    pub(super) fn delivery(&self, key: String, action: CommandAction) -> Order {
        Order {
            task: Some(self.id),
            ..self.command(key, action)
        }
    }

    pub(super) fn command(&self, key: String, action: CommandAction) -> Order {
        Order {
            agent_id: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            key,
            action,
            task: None,
        }
    }
}

// --- Work Bundle ---

#[derive(Debug, Clone, Default)]
pub(crate) struct Work {
    pub(crate) tasks: Vec<TaskRow>,
    pub(crate) news: News,
    pub(crate) retired: Vec<(String, String)>,
    pub(crate) residents: Vec<Resident>,
    pub(crate) cancelled: Vec<Cancelled>,
    pub(crate) moved: Option<Moved>,
    pub(crate) pauses: Vec<PausedMission>,
    pub(crate) waits: Waits,
    pub(crate) engines: Engines,
}

enum LoadFailure {
    Rejected(String),
    Fatal(String),
}

fn decode_field<T: serde::de::DeserializeOwned>(
    bundle: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    what: &str,
) -> Result<T, LoadFailure> {
    let value = bundle
        .remove(key)
        .ok_or_else(|| LoadFailure::Fatal(format!("{what}: missing `{key}` in work bundle")))?;
    serde_json::from_value(value).map_err(|e| LoadFailure::Fatal(format!("{what}: {e}")))
}

pub(super) fn check_rows(tasks: &[TaskRow], cancelled: &[Cancelled]) -> Result<(), String> {
    let check_pair = |what: &str, id: i64, task: Option<i64>, session: Option<&str>| {
        if task.is_some() == session.is_some() {
            Ok(())
        } else {
            Err(format!(
                "{what}: task {id}: `reassigned_as` and `reassigned_to_session` name one \
                 reassign, both or neither"
            ))
        }
    };
    for task in tasks {
        task.predecessor()
            .map_err(|e| format!("delivery rows: {e}"))?;
        check_pair(
            "delivery rows",
            task.id,
            task.reassigned_as,
            task.reassigned_to_session.as_deref(),
        )?;
    }
    for row in cancelled {
        check_pair(
            "cancelled deliveries",
            row.id,
            row.reassigned_as,
            row.reassigned_to_session.as_deref(),
        )?;
    }
    Ok(())
}

impl Work {
    pub(crate) fn load(store: &PostgresStore) -> Result<Self, String> {
        Self::load_with_access(store).map_err(|e| match e {
            LoadFailure::Rejected(m) | LoadFailure::Fatal(m) => m,
        })
    }

    pub(crate) fn load_if_permitted(store: &PostgresStore) -> Result<Option<Self>, String> {
        match Self::load_with_access(store) {
            Ok(work) => Ok(Some(work)),
            Err(LoadFailure::Rejected(_)) => Ok(None),
            Err(LoadFailure::Fatal(error)) => Err(error),
        }
    }

    fn load_with_access(store: &PostgresStore) -> Result<Self, LoadFailure> {
        let raw = store.work_bundle().map_err(|error| match error {
            spawn_core::port::StoreError::Rejected(_) => LoadFailure::Rejected(error.to_string()),
            other => LoadFailure::Fatal(other.to_string()),
        })?;
        let serde_json::Value::Object(mut bundle) = raw else {
            return Err(LoadFailure::Fatal(
                "work bundle: expected JSON object".into(),
            ));
        };
        let residents: Vec<Resident> = decode_field(&mut bundle, "residents", "resident roster")?;
        let retired = residents
            .iter()
            .filter(|r| r.state == "retired")
            .map(|r| (r.agent_id.clone(), r.session_id.clone()))
            .collect();
        let tasks: Vec<TaskRow> = decode_field(&mut bundle, "tasks", "delivery rows")?;
        let cancelled: Vec<Cancelled> =
            decode_field(&mut bundle, "cancelled", "cancelled deliveries")?;
        check_rows(&tasks, &cancelled).map_err(LoadFailure::Fatal)?;
        Ok(Self {
            tasks,
            news: decode_field(&mut bundle, "news", "mission news")?,
            retired,
            residents,
            cancelled,
            moved: decode_field(&mut bundle, "moved", "latest source.moved")?,
            pauses: decode_field(&mut bundle, "pauses", "mission pauses")?,
            waits: Waits::default(),
            engines: Engines::default(),
        })
    }

    pub(crate) fn paused(&self, mission: i64) -> bool {
        self.pauses
            .iter()
            .any(|p| p.id == mission && p.pause_event.is_some())
    }

    pub(super) fn sessions_in(&self, states: &[TaskState]) -> BTreeSet<&str> {
        self.tasks
            .iter()
            .filter(|t| states.contains(&t.state))
            .map(|t| t.session_id.as_str())
            .collect()
    }

    pub(crate) fn blocked(&self) -> BTreeSet<&str> {
        let mut blocked = self.sessions_in(&[
            TaskState::Delivered,
            TaskState::Reported,
            TaskState::Landing,
        ]);
        blocked.extend(
            self.tasks
                .iter()
                .filter(|t| t.state == TaskState::Accepted && t.gated)
                .map(|t| t.session_id.as_str()),
        );
        blocked.extend(
            self.cancelled
                .iter()
                .filter(|c| !c.told)
                .map(|c| c.session_id.as_str()),
        );
        blocked
    }

    pub(crate) fn in_flight(&self) -> BTreeSet<&str> {
        self.tasks
            .iter()
            .filter(|t| t.state == TaskState::Delivered && !t.is_a_nodes_work())
            .map(|t| t.session_id.as_str())
            .collect()
    }

    pub(crate) fn serves_a_node(&self, session: &str) -> bool {
        self.tasks.iter().any(|t| {
            t.session_id == session && t.state == TaskState::Delivered && t.is_a_nodes_work()
        })
    }

    pub(crate) fn managed(&self, session: &str) -> bool {
        session.starts_with("session_resident_")
            || self.tasks.iter().any(|t| t.session_id == session)
    }
}

fn normalize_brief(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn duplicate_in_flight<'a>(work: &'a Work, task: &TaskRow) -> Option<&'a TaskRow> {
    if task.state != TaskState::Assigned
        || task.is_revision()
        || task.contract.is_some()
        || !matches!(task.predecessor(), Ok(None))
    {
        return None;
    }
    let wanted = normalize_brief(&task.brief);
    if wanted.is_empty() {
        return None;
    }
    work.tasks.iter().find(|other| {
        other.id != task.id
            && other.mission_id == task.mission_id
            && other.state == TaskState::Delivered
            && other.reassigned_as != Some(task.id)
            && normalize_brief(&other.brief) == wanted
    })
}

// --- Waits & Backoff ---

pub(crate) const DELIVERY_RETRIES: usize = 3;
const RETRY_MS: i64 = 60_000;
const REISSUE_AFTER_MS: i64 = 5 * 60_000;
pub(super) const NOT_READY_RETRY_MS: i64 = 5_000;
const NOT_READY_MIN_MS: i64 = 100;
pub(super) const NOT_READY_FREE: usize = 10;
pub(crate) const NOT_READY_WARN_THRESHOLD: usize = 5;
pub(super) const RETRY_MAX_MS: i64 = 30 * 60_000;

fn backoff(base_ms: i64, failures: usize) -> i64 {
    let doublings = u32::try_from(failures.saturating_sub(1))
        .unwrap_or(u32::MAX)
        .min(20);
    base_ms.saturating_mul(1_i64 << doublings).min(RETRY_MAX_MS)
}

pub(crate) fn retry_wait_ms(failures: usize) -> i64 {
    backoff(RETRY_MS, failures)
}

pub(super) fn parse_not_ready_ms(raw: Option<&str>) -> (i64, Option<String>) {
    let Some(text) = raw else {
        return (NOT_READY_RETRY_MS, None);
    };
    match text.trim().parse::<i64>() {
        Ok(ms) if ms >= NOT_READY_MIN_MS => (ms, None),
        _ => (
            NOT_READY_RETRY_MS,
            Some(format!(
                "SPAWN_DELIVERY_NOT_READY_MS={text:?} is not a whole number of \
                 milliseconds from {NOT_READY_MIN_MS}; using {NOT_READY_RETRY_MS}"
            )),
        ),
    }
}

pub(crate) fn env_not_ready_ms() -> i64 {
    parse_not_ready_ms(crate::config::env_value("SPAWN_DELIVERY_NOT_READY_MS").as_deref()).0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotReadyStreak<'a> {
    pub(crate) consecutive: usize,
    pub(crate) same_cause: usize,
    pub(crate) last_finished_ms: i64,
    pub(crate) last_command_id: Option<i64>,
    pub(crate) last_key: &'a str,
    pub(crate) last_error: &'a str,
    pub(crate) ready_pane_stall: bool,
}

pub(crate) fn trailing_not_ready_streak<'a>(
    sent: impl DoubleEndedIterator<Item = &'a Sent>,
) -> Option<NotReadyStreak<'a>> {
    let (mut consecutive, mut same_cause, mut same_cause_open) = (0_usize, 0_usize, true);
    let mut latest: Option<(i64, Option<i64>, &'a str, &'a str)> = None;
    for item in sent.rev() {
        let Some(error) = item
            .error
            .as_deref()
            .filter(|err| item.succeeded == Some(false) && err.contains(PANE_NOT_READY))
        else {
            break;
        };
        consecutive += 1;
        match latest {
            None => {
                latest = Some((
                    item.finished_at_ms.unwrap_or(item.created_at_ms),
                    item.id,
                    item.key.as_str(),
                    error,
                ));
                same_cause = 1;
            }
            Some((_, _, _, first_error)) => {
                if same_cause_open && error.trim() == first_error.trim() {
                    same_cause += 1;
                } else {
                    same_cause_open = false;
                }
            }
        }
    }
    let (last_finished_ms, last_command_id, last_key, last_error) = latest?;
    Some(NotReadyStreak {
        consecutive,
        same_cause,
        last_finished_ms,
        last_command_id,
        last_key,
        last_error,
        ready_pane_stall: last_error.contains("pane state Ready"),
    })
}

pub(crate) fn not_ready_streak_diagnostic(session_id: &str, sent: &[&Sent]) -> Option<String> {
    let streak = trailing_not_ready_streak(sent.iter().copied())?;
    (streak.consecutive >= NOT_READY_WARN_THRESHOLD).then(|| {
        format!(
            "warning=pane_not_ready_streak session={session_id} consecutive={} same_cause={} \
             ready_pane_stall={} cause=\"{}\"",
            streak.consecutive,
            streak.same_cause,
            streak.ready_pane_stall,
            one_line(streak.last_error, 200)
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_field_names)]
pub(crate) struct Waits {
    pub(crate) retry_ms: i64,
    pub(crate) reissue_after_ms: i64,
    pub(crate) not_ready_ms: i64,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            retry_ms: RETRY_MS,
            reissue_after_ms: REISSUE_AFTER_MS,
            not_ready_ms: NOT_READY_RETRY_MS,
        }
    }
}

impl Waits {
    pub(crate) fn from_env() -> (Self, Vec<String>) {
        Self::read(crate::config::env_value)
    }

    pub(super) fn read(lookup: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let mut millis = |name: &str, fallback_ms: i64| match lookup(name) {
            None => fallback_ms,
            Some(text) => {
                if let Ok(secs) = text.trim().parse::<u64>() {
                    i64::try_from(secs)
                        .unwrap_or(i64::MAX)
                        .min(i64::MAX / 1000)
                        .saturating_mul(1000)
                } else {
                    warnings.push(format!(
                        "{name}={text:?} is not a whole number of seconds; using {}",
                        fallback_ms / 1000
                    ));
                    fallback_ms
                }
            }
        };
        let retry_ms = millis("SPAWN_DELIVERY_RETRY_SECS", RETRY_MS);
        let reissue_after_ms = millis("SPAWN_REISSUE_AFTER_SECS", REISSUE_AFTER_MS);
        let (not_ready_ms, warning) =
            parse_not_ready_ms(lookup("SPAWN_DELIVERY_NOT_READY_MS").as_deref());
        warnings.extend(warning);
        (
            Self {
                retry_ms,
                reissue_after_ms,
                not_ready_ms,
            },
            warnings,
        )
    }

    pub(super) fn retry_wait_ms(&self, failures: usize) -> i64 {
        backoff(self.retry_ms, failures)
    }

    pub(crate) fn not_ready_wait_ms(&self, refusals: usize) -> i64 {
        let cap = self.not_ready_ms.max(60_000);
        let doublings = u32::try_from(refusals.saturating_sub(1))
            .unwrap_or(u32::MAX)
            .min(10);
        self.not_ready_ms
            .saturating_mul(1_i64 << doublings)
            .min(cap)
    }
}

// --- Attempts, Retries, Reissues ---

pub(super) fn delivery_attempts<'a>(task: &TaskRow, facts: &'a Facts) -> Vec<&'a Sent> {
    let key = task.delivery_key();
    let (retry, moved) = (format!("{key}-retry-"), format!("{key}-moved-"));
    facts
        .dispatched
        .iter()
        .filter(|s| s.key == key || s.key.starts_with(&retry) || s.key.starts_with(&moved))
        .collect()
}

pub(super) fn attempt_records(task: &TaskRow, facts: &Facts) -> Vec<Attempt> {
    delivery_attempts(task, facts)
        .into_iter()
        .map(|s| Attempt {
            command: s.id,
            key: s.key.clone(),
            error: s.error.clone(),
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Attempts {
    None,
    Open,
    Delivered(i64),
    Retry {
        number: usize,
        due_ms: i64,
    },
    Failed {
        why: &'static str,
        spent: bool,
        last_ms: i64,
    },
}

pub(super) fn attempts(waits: &Waits, task: &TaskRow, facts: &Facts) -> Attempts {
    judge_attempts(waits, &delivery_attempts(task, facts))
}

pub(crate) fn delivery_spent(sent: &[&Sent]) -> bool {
    matches!(
        judge_attempts(&Waits::default(), sent),
        Attempts::Failed { spent: true, .. }
    )
}

pub(crate) fn delivery_of(key: &str) -> Option<(i64, &str)> {
    let (delivery, retry) = match key.split_once("-retry-") {
        Some((d, n)) => (d, Some(n)),
        None => (key, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if retry.is_some_and(|n| !digits(n)) {
        return None;
    }
    let (task, revision) = delivery.strip_prefix("deliver-")?.split_once('-')?;
    (digits(task) && digits(revision))
        .then(|| task.parse().ok().map(|t| (t, delivery)))
        .flatten()
}

pub(super) fn judge_attempts(waits: &Waits, sent: &[&Sent]) -> Attempts {
    let Some(latest) = sent.last() else {
        return Attempts::None;
    };
    match latest.succeeded {
        None => return Attempts::Open,
        Some(true) => return latest.id.map_or(Attempts::Open, Attempts::Delivered),
        Some(false) => {}
    }
    let last_ms = latest.finished_at_ms.unwrap_or(latest.created_at_ms);
    if sent.iter().any(|s| {
        s.error
            .as_deref()
            .is_some_and(|e| e.contains(MAY_HAVE_TYPED))
    }) {
        return Attempts::Failed {
            why: "may or may not have reached its worker; ask the worker before assigning it again",
            spent: false,
            last_ms,
        };
    }
    let sent: Vec<&Sent> = sent
        .iter()
        .copied()
        .filter(|s| !s.key.contains("-moved-"))
        .collect();
    let Some(last) = sent.last() else {
        return Attempts::None;
    };
    let not_ready = |s: &&Sent| {
        s.succeeded == Some(false)
            && s.error
                .as_deref()
                .is_some_and(|e| e.contains(PANE_NOT_READY))
    };
    let refusals = sent.iter().filter(|s| not_ready(s)).count();
    let failures = sent.len() - refusals.min(NOT_READY_FREE);
    let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
    if not_ready(last) && refusals <= NOT_READY_FREE {
        return Attempts::Retry {
            number: sent.len(),
            due_ms: finished.saturating_add(waits.not_ready_wait_ms(refusals)),
        };
    }
    if failures > DELIVERY_RETRIES {
        return Attempts::Failed {
            why: "never reached its worker; cancel it and assign it again",
            spent: true,
            last_ms,
        };
    }
    Attempts::Retry {
        number: sent.len(),
        due_ms: finished.saturating_add(waits.retry_wait_ms(failures)),
    }
}

pub(super) fn reissue_due(work: &Work, task: &TaskRow, attempts: Attempts, now_ms: i64) -> bool {
    matches!(attempts, Attempts::Failed { spent: true, last_ms, .. }
        if task.reissuable() && now_ms >= last_ms.saturating_add(work.waits.reissue_after_ms))
}

pub(super) fn moved_attempt(
    work: &Work,
    task: &TaskRow,
    facts: &Facts,
    last_ms: i64,
) -> Option<String> {
    let moved = work.moved?;
    if moved.at_ms < last_ms {
        return None;
    }
    let key = format!("{}-moved-{}", task.delivery_key(), moved.id);
    (!facts.dispatched.iter().any(|s| s.key == key)).then_some(key)
}

pub(super) fn waiting_attempts<'a, 'r>(
    work: &'a Work,
    rows: &'r [Facts],
) -> Vec<(&'a TaskRow, &'r Facts, Attempts)> {
    work.tasks
        .iter()
        .filter(|t| matches!(t.state, TaskState::Assigned | TaskState::Revise))
        .filter_map(|t| {
            let f = rows.iter().find(|f| f.session_id == t.session_id)?;
            Some((t, f, attempts(&work.waits, t, f)))
        })
        .collect()
}

pub(crate) fn delivered(work: &Work, rows: &[Facts]) -> Vec<(i64, i64)> {
    waiting_attempts(work, rows)
        .into_iter()
        .filter_map(|(task, _, att)| match att {
            Attempts::Delivered(cmd) => Some((task.id, cmd)),
            _ => None,
        })
        .collect()
}

pub(crate) fn reissues(work: &Work, rows: &[Facts], now_ms: i64) -> Vec<Reissue> {
    waiting_attempts(work, rows)
        .into_iter()
        .filter(|(task, _, att)| reissue_due(work, task, *att, now_ms))
        .map(|(task, facts, _)| Reissue {
            task: task.id,
            attempts: attempt_records(task, facts),
        })
        .collect()
}

// --- Engines ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Engines {
    pub(crate) probed: bool,
    pub(crate) ready: BTreeMap<String, EngineReady>,
    pub(crate) down: BTreeMap<String, String>,
    pub(crate) default_engine: Option<String>,
    pub(crate) default_model_label: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EngineReady {
    pub(crate) known: Option<BTreeSet<String>>,
    pub(crate) default_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Runs {
    On(String, Option<String>),
    Unknown,
    Unavailable(String),
}

impl Engines {
    pub(crate) fn runs(&self, engine: &str, label: Option<&str>) -> Runs {
        if engine == DEFAULT {
            let valid = label
                .map(str::trim)
                .filter(|l| !l.is_empty() && spawn_core::command::is_model_label(l))
                .map(str::to_string);
            return Runs::On(DEFAULT.to_string(), valid);
        }
        if !self.probed {
            return Runs::Unknown;
        }
        if let Some(why) = self.down.get(engine) {
            return Runs::Unavailable(format!(
                "engine {engine} is not available on this host: {why}"
            ));
        }
        let Some(ready) = self.ready.get(engine) else {
            return Runs::Unavailable(format!(
                "engine {engine} is not enabled on this host (SPAWN_ENGINES does not name it)"
            ));
        };
        let Some(label) = label.or(ready.default_label.as_deref()) else {
            return Runs::Unavailable(format!(
                "engine {engine} has no model label: none is named for it and SPAWN_{}_MODEL is \
                 unset",
                engine.to_ascii_uppercase()
            ));
        };
        match &ready.known {
            Some(known) if !known.contains(label) => Runs::Unavailable(format!(
                "{engine} model label {label} is not one `{engine} models` lists on this host"
            )),
            None if !spawn_core::command::is_model_label(label) => Runs::Unavailable(format!(
                "{engine} model label {label:?} is not a valid model label"
            )),
            _ => Runs::On(engine.to_string(), Some(label.to_string())),
        }
    }
}

fn task_engine<'a>(task: &'a TaskRow, engines: &'a Engines) -> (&'a str, Option<&'a str>) {
    if let Some(label) = task.preset_engine.as_deref() {
        let driver = spawn_core::grading::preset_driver(label).driver;
        return (
            driver,
            task.preset_model_label.as_deref().filter(|l| !l.is_empty()),
        );
    }
    if let Some(default_engine) = engines
        .default_engine
        .as_deref()
        .and_then(spawn_core::driver::driver)
        .map(spawn_core::driver::AgentDriver::id)
        .filter(|id| *id != DEFAULT)
    {
        let label = task
            .preset_model_label
            .as_deref()
            .filter(|l| !l.is_empty())
            .or_else(|| {
                engines
                    .default_model_label
                    .as_deref()
                    .filter(|l| !l.is_empty())
            });
        return (default_engine, label);
    }
    (DEFAULT, None)
}

fn worker_engine(facts: &Facts) -> Option<&str> {
    facts
        .execution_id
        .is_some()
        .then(|| facts.engine.as_deref().unwrap_or(DEFAULT))
}

pub(super) fn switches_engine(task: &TaskRow, found: Option<&Facts>, engines: &Engines) -> bool {
    let (engine, label) = task_engine(task, engines);
    task.kind == "ephemeral"
        && found.is_some_and(|f| {
            worker_engine(f).is_some_and(|w| {
                w != engine || (label.is_some() && f.model_label.as_deref() != label)
            })
        })
}

pub(crate) fn delivery_runs(task: &TaskRow, found: Option<&Facts>, engines: &Engines) -> Runs {
    let (engine, label) = task_engine(task, engines);
    if switches_engine(task, found, engines) {
        return engines.runs(engine, label);
    }
    match found.and_then(|f| worker_engine(f).map(|w| (f, w))) {
        Some((f, w)) if f.live => Runs::On(w.to_string(), None),
        Some((f, w)) => engines.runs(w, f.model_label.as_deref()),
        None => engines.runs(engine, label),
    }
}

pub(super) fn engine_unavailable(work: &Work, rows: &[Facts]) -> Vec<Escalation> {
    let facts: BTreeMap<&str, &Facts> = rows.iter().map(|f| (f.session_id.as_str(), f)).collect();
    let next = next_up(work);
    let mut items = Vec::new();
    for task in &work.tasks {
        if !matches!(task.state, TaskState::Assigned | TaskState::Revise)
            || !next.contains(&task.id)
            || reassign_held(task, &facts)
        {
            continue;
        }
        let found = facts.get(task.session_id.as_str()).copied();
        if let Runs::Unavailable(why) = delivery_runs(task, found, &work.engines) {
            let preset = task.preset_id.as_deref().unwrap_or("none");
            items.push(Escalation {
                session_id: task.session_id.clone(),
                id: format!("engine_unavailable-{}-{}", task.id, task.revisions),
                why: Why::EngineUnavailable,
                line: format!(
                    "task #{} (preset {preset}): {why}; no start is made and the task waits \
                     (never on Claude Code instead): enable the engine, or reroute the task",
                    task.id
                ),
                since_ms: None,
            });
        }
    }
    items
}

// --- Mission Pauses ---

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PausedMission {
    pub(crate) id: i64,
    #[serde(default)]
    pub(crate) pause_event: Option<i64>,
    #[serde(default)]
    pub(crate) unpause_event: Option<i64>,
    #[serde(default)]
    pub(crate) unpause_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) sessions: Vec<PausedWorker>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PausedWorker {
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) started_at_ms: Option<i64>,
    #[serde(default, rename = "final")]
    pub(crate) ended_final: bool,
    #[serde(default)]
    pub(crate) resumed: bool,
}

pub(crate) fn pause_stop_key(mission: i64, pause: i64, execution: &str) -> String {
    format!("pause-{mission}-{pause}-{execution}")
}

pub(crate) fn unpause_key(mission: i64, unpause: i64, session: &str) -> String {
    format!("unpause-{mission}-{unpause}-{session}")
}

pub(super) fn pause_orders(work: &Work, facts: &BTreeMap<&str, &Facts>, now_ms: i64) -> Vec<Order> {
    let mut orders = Vec::new();
    let retired: BTreeSet<&str> = work.retired.iter().map(|(_, s)| s.as_str()).collect();
    for pause in &work.pauses {
        for worker in &pause.sessions {
            let Some(facts) = facts.get(worker.session_id.as_str()) else {
                continue;
            };
            if work.serves_a_node(&worker.session_id) {
                continue;
            }
            if let Some(event) = pause.pause_event {
                if facts.live_and_free() && !facts.stopping() {
                    let exec = facts.execution_id.as_deref().unwrap_or("none");
                    orders.push(Order {
                        agent_id: worker.agent_id.clone(),
                        session_id: worker.session_id.clone(),
                        key: pause_stop_key(pause.id, event, exec),
                        action: CommandAction::Stop {},
                        task: None,
                    });
                }
                continue;
            }
            let (Some(unpause), Some(unpaused_at)) = (pause.unpause_event, pause.unpause_at_ms)
            else {
                continue;
            };
            let key = unpause_key(pause.id, unpause, &worker.session_id);
            let retry = format!("{key}-retry-");
            let attempts: Vec<&Sent> = facts
                .dispatched
                .iter()
                .filter(|s| s.key == key || s.key.starts_with(&retry))
                .collect();
            let stopped_by_pause =
                worker.ended_final && worker.started_at_ms.is_some_and(|s| s < unpaused_at);
            if facts.live
                || facts.has_open_command()
                || facts.execution_id.is_none()
                || !stopped_by_pause
                || worker.resumed
                || retired.contains(worker.session_id.as_str())
                || attempts
                    .iter()
                    .any(|s| crate::dispatch::reached_with(s.succeeded, s.error.as_deref()))
            {
                continue;
            }
            let next_key = match attempts.last() {
                None => key,
                Some(last) => {
                    let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
                    if now_ms < finished.saturating_add(work.waits.retry_wait_ms(attempts.len())) {
                        continue;
                    }
                    format!("{retry}{}", attempts.len())
                }
            };
            let task = work.tasks.iter().find(|t| {
                t.session_id == worker.session_id
                    && t.state == TaskState::Delivered
                    && !t.is_a_nodes_work()
            });
            orders.push(Order {
                agent_id: worker.agent_id.clone(),
                session_id: worker.session_id.clone(),
                key: next_key,
                action: CommandAction::Resume {
                    prompt: Some(unpause_prompt(pause.id, task)),
                    model: task.map(|t| t.model),
                },
                task: None,
            });
        }
    }
    orders
}

pub(crate) fn unpause_prompt(mission: i64, task: Option<&TaskRow>) -> String {
    let next = task.map_or_else(
        || "You have no task in work: wait for your next task.".to_string(),
        |t| {
            format!(
                "Continue task #{} where you left it; when it is done, write `{REPORT}` as the task asked, once.",
                t.id
            )
        },
    );
    format!(
        "[Mission #{mission} resumed by the owner]\nThe owner paused mission #{mission}, and Spawn stopped your engine with a final checkpoint of your work. The mission is resumed now: this is your same conversation, and your workspace was made again from your branch (only what the checkpoint kept is there; check with `git status` and `git log`). {next}"
    )
}

// --- Cancelled Resident Deliveries ---

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Cancelled {
    pub(crate) id: i64,
    pub(crate) mission_id: i64,
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) start: Option<String>,
    #[serde(default)]
    pub(crate) set_aside: Option<String>,
    #[serde(default)]
    pub(crate) told: bool,
    #[serde(default)]
    pub(crate) closed_by: Option<String>,
    #[serde(default)]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) yielded: bool,
    #[serde(default)]
    pub(crate) yield_reason: Option<String>,
    #[serde(default)]
    pub(crate) reassigned_as: Option<i64>,
    #[serde(default)]
    pub(crate) reassigned_to_session: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelledBy<'a> {
    Abort {
        reason: Option<&'a str>,
        yield_reason: Option<&'a str>,
    },
    Yield {
        reason: &'a str,
    },
    Other {
        reassigned_as: Option<i64>,
    },
}

impl Cancelled {
    pub(crate) fn cancelled_by(&self) -> CancelledBy<'_> {
        match (self.closed_by.as_deref(), self.reason.as_deref()) {
            (Some("task.aborted"), reason) => CancelledBy::Abort {
                reason,
                yield_reason: self.yield_reason.as_deref().filter(|_| self.yielded),
            },
            (Some("task.cancelled"), Some(reason)) if self.yielded => CancelledBy::Yield { reason },
            _ => CancelledBy::Other {
                reassigned_as: self.reassigned_as,
            },
        }
    }

    pub(super) fn notice_prefix(&self) -> String {
        format!("cancel-notice-{}-", self.id)
    }

    fn command(&self, key: String, action: CommandAction) -> Order {
        Order {
            agent_id: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            key,
            action,
            task: None,
        }
    }
}

pub(crate) fn notice_task(key: &str) -> Option<i64> {
    key.strip_prefix("cancel-notice-")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

pub(crate) fn cancel_notice(cancelled: &Cancelled) -> String {
    let by = match cancelled.cancelled_by() {
        CancelledBy::Abort {
            reason,
            yield_reason,
        } => {
            let why = reason.map_or_else(String::new, |r| format!(" ({})", one_line(r, 300)));
            let also = yield_reason.map_or_else(String::new, |w| {
                format!(
                    "; it also yields its objective's slot ({})",
                    one_line(w, 400)
                )
            });
            format!(" by the integrator{why}{also}")
        }
        CancelledBy::Yield { reason } => format!(
            " by the integrator, to yield its objective's slot ({})",
            one_line(reason, 400)
        ),
        CancelledBy::Other {
            reassigned_as: Some(new),
        } => format!(", and reassigned to a fresh worker as task #{new}"),
        CancelledBy::Other {
            reassigned_as: None,
        } => String::new(),
    };
    format!(
        "[Task #{id} was cancelled — this is not a new task]\nTask #{id} of mission #{mission} \
was cancelled{by}. Stop working on it: do not continue it and do not write a report for it; \
nothing written for it is collected. Wait for your next task.",
        id = cancelled.id,
        mission = cancelled.mission_id,
    )
}

pub(super) fn cancel_order(cancelled: &Cancelled, facts: &Facts, now_ms: i64) -> Option<Order> {
    if facts.has_open_command() || facts.stopping() {
        return None;
    }
    let prefix = cancelled.notice_prefix();
    let attempts: Vec<&Sent> = facts
        .dispatched
        .iter()
        .filter(|s| s.key.starts_with(&prefix))
        .collect();
    let due = match attempts.last() {
        None => true,
        Some(last) if last.succeeded != Some(false) => return None,
        Some(last) => {
            let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
            now_ms >= finished.saturating_add(retry_wait_ms(attempts.len()))
        }
    };
    let next = attempts
        .iter()
        .filter_map(|s| s.key.strip_prefix(&prefix)?.parse::<usize>().ok())
        .max()
        .map_or(0, |last| last.saturating_add(1))
        .max(attempts.len());
    if facts.live {
        let stop_prefix = format!("cancel-stop-{}-", cancelled.id);
        let reassign_stop = reassign_stop_key(cancelled.id);
        let stopped_for_task = facts.dispatched.iter().any(|s| {
            (s.key.starts_with(&stop_prefix)
                || s.key == reassign_stop
                || retried_cancel_stop(&s.key, &stop_prefix, facts))
                && s.succeeded != Some(false)
        });
        if stopped_for_task {
            if !due || !facts.turn_stopped_idle() {
                return None;
            }
            return Some(cancelled.command(
                format!("{prefix}{next}"),
                CommandAction::Input {
                    text: cancel_notice(cancelled),
                    tags: Vec::new(),
                },
            ));
        }
        let execution = facts.execution_id.as_deref().unwrap_or("none");
        let key = match cancelled.reassigned_as {
            Some(_) if facts.sent(&reassign_stop).is_none() => reassign_stop,
            _ => format!("{stop_prefix}{execution}"),
        };
        return Some(cancelled.command(key, CommandAction::Stop {}));
    }
    if !due {
        return None;
    }
    facts.execution_id.as_ref()?;
    Some(cancelled.command(
        format!("{prefix}{next}"),
        CommandAction::Resume {
            prompt: Some(cancel_notice(cancelled)),
            model: None,
        },
    ))
}

fn retried_cancel_stop(key: &str, stop_prefix: &str, facts: &Facts) -> bool {
    let Some((execution, number)) = key
        .strip_prefix("stop-")
        .and_then(|rest| rest.rsplit_once("-retry-"))
    else {
        return false;
    };
    !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
        && facts
            .dispatched
            .iter()
            .any(|s| s.key.strip_prefix(stop_prefix) == Some(execution))
}
