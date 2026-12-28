//! Delivery orders, supervisor news digest, stall status, contract bindings, and Bridge start hook.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use spawn_core::command::{Claimed, CommandAction};
use spawn_core::coord::{Blocker, Failure, FileLockLease, Outcome, Sha256, leases_conflict};
use spawn_core::id::CommandId;
use spawn_core::mission::TaskState;
use spawn_core::observation::Ambiguity;
use spawn_core::port::StartWorkspaceHook;
use spawn_postgres::{HeldContract, PostgresStore};

use super::prompts::{
    CONTRACT_FILE, Delivery, HANDOFF, binding, claimed_binding, contracted, one_line,
    restart_prompt, resume_prompt, task_prompt, typed,
};
use super::reports::{materialize_held, notes, verify_records_present};
use super::state::{
    Attempt, Attempts, Engines, NOT_READY_FREE, Predecessor, Restart, Runs, TaskPlacement, TaskRow,
    Work, attempt_records, attempts, cancel_order, delivery_attempts, delivery_of, delivery_runs,
    duplicate_in_flight, engine_unavailable, moved_attempt, not_ready_streak_diagnostic,
    pause_orders, reassign_stop_key, reissue_due, restart_key, restart_stop_key, retry_wait_ms,
    switches_engine, waiting_attempts,
};
use super::{Mount, REPORT};
use crate::coord_store::cas::ContextCas;
use crate::dispatch::{Escalation, Facts, Order, Why};

// --- Delivery Orders ---

struct Turns<'a> {
    revisions: BTreeSet<&'a str>,
    taken: BTreeSet<&'a str>,
}

impl<'a> Turns<'a> {
    fn new(work: &'a Work) -> Self {
        let revisions = work.sessions_in(&[TaskState::Revise]);
        Self {
            taken: revisions.clone(),
            revisions,
        }
    }

    fn take(&mut self, task: &'a TaskRow) -> bool {
        let session = task.session_id.as_str();
        if task.is_revision() {
            self.revisions.remove(session)
        } else {
            self.taken.insert(session)
        }
    }
}

pub(super) fn last_delivery_closed(work: &Work, facts: &Facts) -> bool {
    facts
        .last_delivery
        .as_deref()
        .and_then(|key| key.split('-').nth(1)?.parse::<i64>().ok())
        .is_some_and(|id| !work.tasks.iter().any(|t| t.id == id && !t.is_finished()))
}

fn delivery(
    task: &TaskRow,
    found: Option<&Facts>,
    settled: bool,
    key: String,
    engines: &Engines,
) -> Option<Order> {
    let model = Some(task.model);
    let Runs::On(engine, model_label) = delivery_runs(task, found, engines) else {
        return None;
    };
    match found {
        Some(f) if f.has_open_command() || f.stopping() => None,
        Some(f) if f.live => {
            let ready = if task.is_revision() {
                f.turn_stopped_idle()
            } else {
                f.idle_at_prompt() || (settled && f.turn_stopped_idle())
            };
            if !ready {
                return None;
            }
            if f.model != task.model {
                return Some(task.command(
                    format!("switch-model-{}-{}", task.id, task.revisions),
                    CommandAction::Stop {},
                ));
            }
            if switches_engine(task, found, engines) {
                return Some(task.command(
                    format!("switch-engine-{}-{}", task.id, task.revisions),
                    CommandAction::Stop {},
                ));
            }
            Some(task.delivery(
                key,
                CommandAction::Input {
                    text: typed(task),
                    tags: Vec::new(),
                },
            ))
        }
        Some(f) if f.execution_id.is_some() && !switches_engine(task, found, engines) => {
            Some(task.delivery(
                key,
                CommandAction::Resume {
                    prompt: Some(resume_prompt(task)),
                    model,
                },
            ))
        }
        _ => Some(task.delivery(
            key,
            CommandAction::Start {
                engine,
                prompt: task_prompt(task),
                parent_session_id: None,
                from: None,
                model,
                charter: None,
                model_label,
            },
        )),
    }
}

pub(crate) fn next_due(work: &Work, rows: &[Facts], now_ms: i64) -> Option<i64> {
    let facts: BTreeMap<&str, &Facts> = rows.iter().map(|f| (f.session_id.as_str(), f)).collect();
    let mut due: Option<i64> = None;
    let mut soon = |at: i64| {
        if at > now_ms {
            due = Some(due.map_or(at, |k| k.min(at)));
        }
    };
    let next = next_up(work);
    for task in &work.tasks {
        if !matches!(task.state, TaskState::Assigned | TaskState::Revise)
            || !next.contains(&task.id)
            || duplicate_in_flight(work, task).is_some()
        {
            continue;
        }
        if let Some(found) = facts.get(task.session_id.as_str()).copied()
            && let Attempts::Retry { due_ms, .. } = attempts(&work.waits, task, found)
        {
            soon(due_ms);
        }
    }
    for cancelled in work.cancelled.iter().filter(|c| !c.told) {
        let Some(found) = facts.get(cancelled.session_id.as_str()).copied() else {
            continue;
        };
        if found.has_open_command() || found.stopping() || found.live {
            continue;
        }
        let prefix = cancelled.notice_prefix();
        let tries: Vec<_> = found
            .dispatched
            .iter()
            .filter(|s| s.key.starts_with(&prefix))
            .collect();
        if let Some(last) = tries.last()
            && last.succeeded == Some(false)
        {
            let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
            soon(finished.saturating_add(retry_wait_ms(tries.len())));
        }
    }
    for found in rows {
        for tries in notes(&found.dispatched).into_values() {
            let Some(last) = tries.last() else {
                continue;
            };
            if crate::dispatch::reached_with(last.succeeded, last.error.as_deref())
                || tries.len() > NOT_READY_FREE
            {
                continue;
            }
            let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
            soon(finished.saturating_add(work.waits.not_ready_wait_ms(tries.len())));
        }
    }
    due
}

pub(crate) fn next_up(work: &Work) -> BTreeSet<i64> {
    let blocked = work.blocked();
    let mut turns = Turns::new(work);
    let mut eligible: BTreeSet<i64> = work
        .tasks
        .iter()
        .filter(|t| matches!(t.state, TaskState::Assigned | TaskState::Revise))
        .filter(|t| t.placement == TaskPlacement::Local)
        .filter(|t| !(t.state == TaskState::Revise && t.remote_job.is_some()))
        .filter(|t| turns.take(t) && !blocked.contains(t.session_id.as_str()))
        .filter(|t| !work.paused(t.mission_id))
        .map(|t| t.id)
        .collect();
    filter_contracted_wave_frontier(work, &mut eligible);
    eligible
}

fn leases_overlap(left: &[FileLockLease], right: &[FileLockLease]) -> bool {
    left.iter()
        .any(|l| right.iter().any(|r| leases_conflict(l, r)))
}

#[derive(Default)]
struct SourceWave {
    active: Vec<Vec<FileLockLease>>,
    waiting: Vec<(i64, Vec<FileLockLease>)>,
}

fn filter_contracted_wave_frontier(work: &Work, eligible: &mut BTreeSet<i64>) {
    let mut by_source: BTreeMap<&str, SourceWave> = BTreeMap::new();
    let mut has_assigned_candidate = false;
    for task in &work.tasks {
        let Some(held) = &task.contract else {
            continue;
        };
        if task.is_finished() {
            continue;
        }
        let leases: Vec<FileLockLease> = held.contract.leases.iter().cloned().collect();
        let entry = by_source.entry(held.contract.source.as_str()).or_default();
        if task.state != TaskState::Assigned {
            entry.active.push(leases);
        } else if eligible.contains(&task.id) {
            has_assigned_candidate = true;
            entry.waiting.push((task.id, leases));
        }
    }
    if !has_assigned_candidate {
        return;
    }
    for mut wave in by_source.into_values() {
        wave.waiting.sort_by_key(|(id, _)| *id);
        wave.waiting.dedup_by_key(|(id, _)| *id);
        let mut chosen: Vec<&[FileLockLease]> = Vec::new();
        for (id, leases) in &wave.waiting {
            let blocked = wave.active.iter().any(|a| leases_overlap(leases, a))
                || chosen.iter().any(|c| leases_overlap(leases, c));
            if blocked {
                eligible.remove(id);
            } else {
                chosen.push(leases.as_slice());
            }
        }
    }
}

pub(crate) fn orders(work: &Work, rows: &[Facts], now_ms: i64) -> Vec<Order> {
    let facts: BTreeMap<&str, &Facts> = rows.iter().map(|f| (f.session_id.as_str(), f)).collect();
    let next = next_up(work);
    let mut orders = Vec::new();
    for task in &work.tasks {
        let found = facts.get(task.session_id.as_str()).copied();
        match task.state {
            TaskState::Assigned | TaskState::Revise => {
                if !next.contains(&task.id)
                    || reassign_held(task, &facts)
                    || duplicate_in_flight(work, task).is_some()
                {
                    continue;
                }
                let att = found.map_or(Attempts::None, |f| attempts(&work.waits, task, f));
                let key = match att {
                    Attempts::None => task.delivery_key(),
                    Attempts::Retry { number, due_ms } if now_ms >= due_ms => {
                        format!("{}-retry-{number}", task.delivery_key())
                    }
                    Attempts::Failed {
                        spent: true,
                        last_ms,
                        ..
                    } if !reissue_due(work, task, att, now_ms) => {
                        let Some(key) = found.and_then(|f| moved_attempt(work, task, f, last_ms))
                        else {
                            continue;
                        };
                        key
                    }
                    _ => continue,
                };
                let settled = found.is_some_and(|f| last_delivery_closed(work, f));
                orders.extend(delivery(task, found, settled, key, &work.engines));
            }
            TaskState::Delivered => {
                if let (Some(restart), Some(f)) = (&task.restart, found)
                    && !work.paused(task.mission_id)
                {
                    orders.extend(restart_order(task, restart, f));
                }
            }
            _ if task.retires_its_worker_here()
                && found.is_some_and(|f| f.live_and_free() && !f.stopping()) =>
            {
                let key = if task.reassigned_as.is_some() {
                    reassign_stop_key(task.id)
                } else {
                    format!("retire-task-{}", task.id)
                };
                orders.push(task.command(key, CommandAction::Stop {}));
            }
            _ => {}
        }
    }
    for cancelled in work.cancelled.iter().filter(|c| !c.told) {
        if let Some(f) = facts.get(cancelled.session_id.as_str()) {
            orders.extend(cancel_order(cancelled, f, now_ms).filter(|o| {
                !work.paused(cancelled.mission_id) || o.action == CommandAction::Stop {}
            }));
        }
    }
    for (agent, session) in &work.retired {
        if let Some(f) = facts.get(session.as_str())
            && f.live_and_free()
            && !f.stopping()
        {
            orders.push(Order {
                agent_id: agent.clone(),
                session_id: session.clone(),
                key: format!(
                    "retire-{session}-{}",
                    f.execution_id.as_deref().unwrap_or("none")
                ),
                action: CommandAction::Stop {},
                task: None,
            });
        }
    }
    let ordered: BTreeSet<String> = orders.iter().map(|o| o.session_id.clone()).collect();
    orders.extend(
        pause_orders(work, &facts)
            .into_iter()
            .filter(|o| !ordered.contains(&o.session_id)),
    );
    orders
}

pub(super) fn reassign_held(task: &TaskRow, facts: &BTreeMap<&str, &Facts>) -> bool {
    if task.reassign_from_job.is_some() {
        return false;
    }
    let Ok(Some(Predecessor::Reassign {
        from_session: Some(old),
        ..
    })) = task.predecessor()
    else {
        return false;
    };
    facts
        .get(old)
        .is_some_and(|old| old.live && !crate::dispatch::stop_spent(old))
}

fn restart_order(task: &TaskRow, restart: &Restart, facts: &Facts) -> Option<Order> {
    let resume = restart_key(task.id, restart.n);
    if task.is_a_nodes_work() || facts.sent(&resume).is_some() || facts.has_open_command() {
        return None;
    }
    if facts.live {
        let stop = restart_stop_key(task.id, restart.n);
        if facts.stopping() || facts.sent(&stop).is_some() {
            return None;
        }
        restart.execution_id.as_ref()?;
        return Some(task.command(stop, CommandAction::Stop {}));
    }
    if restart.execution_id.is_some()
        && restart.execution_id == facts.execution_id
        && facts.recovered.is_none()
    {
        return None;
    }
    facts.execution_id.as_ref()?;
    Some(task.command(
        resume,
        CommandAction::Resume {
            prompt: Some(restart_prompt(task, restart)),
            model: Some(task.model),
        },
    ))
}

// --- Supervisor News ---

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct MissionNote {
    pub(crate) id: i64,
    pub(crate) text: String,
    pub(crate) origin: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ReportNote {
    pub(crate) id: i64,
    pub(crate) mission_id: i64,
    pub(crate) kind: String,
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) revisions: i32,
    pub(crate) report: String,
    #[serde(default)]
    pub(crate) handoff: Option<HandoffNote>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct HandoffNote {
    pub(crate) digest: Sha256,
    pub(crate) outcome: Outcome,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ApprovedNote {
    pub(crate) name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct HumanNote {
    pub(crate) command_id: i64,
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) action: String,
    #[serde(default)]
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) succeeded: Option<bool>,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct News {
    #[serde(default)]
    pub(crate) missions: Vec<MissionNote>,
    #[serde(default)]
    pub(crate) reports: Vec<ReportNote>,
    #[serde(default)]
    pub(crate) approved: Vec<ApprovedNote>,
    #[serde(default)]
    pub(crate) human: Vec<HumanNote>,
}

fn outcome_line(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Done {} => "done".to_string(),
        Outcome::Blocked { on } => {
            let first = match on.first() {
                Some(Blocker::Decision { question }) => {
                    format!("a decision: {}", one_line(question.as_str(), 160))
                }
                Some(Blocker::Lease { paths }) => format!("{} leased path(s)", paths.len()),
                Some(Blocker::Dependency { task }) => format!("task #{task}"),
                Some(Blocker::Environment { what }) => {
                    format!("the environment: {}", one_line(what.as_str(), 160))
                }
                None => "nothing named".to_string(),
            };
            format!("blocked ({} blocker(s), first {first})", on.len())
        }
        Outcome::Failed { failure } => match failure {
            Failure::Infeasible { why } => {
                format!("failed, infeasible: {}", one_line(why.as_str(), 200))
            }
            Failure::Budget {} => "failed, out of budget".to_string(),
            Failure::Engine { error } => {
                format!("failed, engine: {}", one_line(error.as_str(), 160))
            }
        },
    }
}

pub(crate) fn report_line(report: &ReportNote) -> String {
    let review = format!(
        "task #{id} revision {rev} ({}, mission #{}): `task accept --id {id} --revision \
         {rev}` or `task reject --id {id} --revision {rev} --note ...`",
        report.kind,
        report.mission_id,
        id = report.id,
        rev = report.revisions,
    );
    match &report.handoff {
        None => format!(
            "{review}; the worker's report, quoted: «{}»",
            one_line(&report.report, 400)
        ),
        Some(h) => {
            let adv = if matches!(h.outcome, Outcome::Done {}) {
                format!(
                    "; `spawn context intent adversarial-brief --task {}`",
                    report.id
                )
            } else {
                String::new()
            };
            format!(
                "{review}; outcome {}; handoff {} (`spawn context show {}` for its \
                 summary, facts and artifacts{adv})",
                outcome_line(&h.outcome),
                h.digest,
                h.digest,
            )
        }
    }
}

impl HumanNote {
    fn line(&self) -> String {
        let text = one_line(&self.text, 200);
        if self.succeeded == Some(true) {
            return format!("a human told it: {text}");
        }
        let error = one_line(self.error.as_deref().unwrap_or("no error recorded"), 200);
        if self.action == "input" {
            format!("a human's message could not be delivered ({error}): {text}")
        } else {
            format!("a human's `{}` failed ({error})", self.action)
        }
    }
}

pub(crate) fn news_items(work: &Work, rows: &[Facts]) -> Vec<Escalation> {
    let news = &work.news;
    let esc = |session_id: String, id: String, why: Why, line: String| Escalation {
        session_id,
        id,
        why,
        line: if matches!(&why, Why::Mission | Why::Human | Why::Approved) {
            line
        } else {
            crate::dispatch::digest::wrap_untrusted_worker_output(&line)
        },
        since_ms: None,
    };
    let mut items = Vec::new();
    for m in &news.missions {
        items.push(esc(
            "missions".to_string(),
            format!("mission-{}", m.id),
            Why::Mission,
            format!("#{} from {}: {}", m.id, m.origin, one_line(&m.text, 300)),
        ));
    }
    for r in &news.reports {
        items.push(esc(
            r.session_id.clone(),
            format!("report-{}-{}", r.id, r.revisions),
            Why::Report,
            report_line(r),
        ));
    }
    for r in &news.approved {
        items.push(esc(
            format!("session_resident_{}", r.name),
            format!("approved-{}", r.name),
            Why::Approved,
            format!(
                "a human approved resident `{}`; assign it tasks with --kind resident --worker {}",
                r.name, r.name
            ),
        ));
    }
    for h in &news.human {
        items.push(esc(
            h.session_id.clone(),
            format!("human-{}", h.command_id),
            Why::Human,
            h.line(),
        ));
    }
    items.extend(engine_unavailable(work, rows));
    for task in &work.tasks {
        if task.state == TaskState::Assigned
            && !work.paused(task.mission_id)
            && let Some(ex) = duplicate_in_flight(work, task)
        {
            items.push(esc(
                task.session_id.clone(),
                format!("duplicate-brief-{}-{}", task.id, ex.id),
                Why::DeliveryFailed,
                format!(
                    "task #{} (mission #{}) held: duplicate brief is already delivered and in \
                     flight on task #{} ({}); inspect task #{} or cancel the duplicate",
                    task.id, task.mission_id, ex.id, ex.session_id, ex.id
                ),
            ));
        }
    }
    for (task, facts, att) in waiting_attempts(work, rows) {
        let Attempts::Failed { why, spent, .. } = att else {
            continue;
        };
        if spent && task.reissuable() {
            continue;
        }
        let line = match task.predecessor() {
            Ok(Some(Predecessor::Reissue {
                of,
                attempts: before,
            })) if spent => {
                let own = attempt_records(task, facts);
                format!(
                    "task #{id} (a re-issue of task #{of}) never reached its worker; nor did task #{of} \
                     before it, so nothing was typed and the host likely refuses it. Task #{id}'s attempts: \
                     {}; task #{of}'s: {}. Fix the host: a deploy (`spawn mission moved`) tries it once \
                     more; or cancel it",
                    attempts_line(&own),
                    attempts_line(before),
                    id = task.id,
                )
            }
            _ => format!("task #{} {why}", task.id),
        };
        items.push(esc(
            task.session_id.clone(),
            task.delivery_key(),
            Why::DeliveryFailed,
            line,
        ));
    }
    items
}

fn attempts_line(attempts: &[Attempt]) -> String {
    if attempts.is_empty() {
        return "none recorded".to_string();
    }
    let mut runs: Vec<(&Attempt, &Attempt, usize)> = Vec::new();
    for att in attempts {
        match runs.last_mut() {
            Some((_, last, count)) if last.error == att.error => {
                *last = att;
                *count += 1;
            }
            _ => runs.push((att, att, 1)),
        }
    }
    runs.iter()
        .map(|(first, last, count)| {
            let error = one_line(first.error.as_deref().unwrap_or("no error recorded"), 160);
            if *count == 1 {
                format!("`{}` failed ({error})", first.key)
            } else {
                format!(
                    "`{}` to `{}` ({count} attempts) failed ({error})",
                    first.key, last.key
                )
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// --- Delivery Status ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveryStatus {
    pub(crate) given_up: bool,
    pub(crate) line: String,
}

fn held_reason(task: &TaskRow, found: Option<&Facts>, settled: bool) -> Option<String> {
    let facts = found?;
    if facts.has_open_command() {
        return Some("a command is in flight in its session".to_string());
    }
    if facts.stopping() {
        return Some("its worker's stop is under way".to_string());
    }
    if !facts.live {
        return None;
    }
    let ready = if task.is_revision() {
        facts.turn_stopped_idle()
    } else {
        facts.idle_at_prompt() || (settled && facts.turn_stopped_idle())
    };
    if ready {
        return None;
    }
    Some(match (facts.current_observation(), facts.observation.as_ref()) {
        (None, Some(latest)) => format!(
            "its worker has no judgement covering its latest fact (the latest, {}, is older)",
            latest.state.key()
        ),
        (None, None) => "its worker has no judgement yet".to_string(),
        (Some(cur), _) if cur.waits_on_own_job() => {
            "its worker waits on a background job of its own and the task it last got is still open"
                .to_string()
        }
        (Some(cur), _) if cur.ambiguity != Some(Ambiguity::TurnStoppedIdle) => {
            format!("its worker is not idle at its prompt (judged {})", cur.state.key())
        }
        (Some(cur), _) => format!(
            "its worker stopped at its prompt judged {} and the task it last got is still open",
            cur.state.key()
        ),
    })
}

pub(crate) fn delivery_status(
    work: &Work,
    task: &TaskRow,
    found: Option<&Facts>,
    now_ms: i64,
) -> DeliveryStatus {
    let sent = found
        .map(|f| delivery_attempts(task, f))
        .unwrap_or_default();
    let (mut parts, mut last_error) = (Vec::new(), None::<&str>);
    for att in &sent {
        parts.push(match att.succeeded {
            None => format!("`{}` in flight", att.key),
            Some(true) => format!("`{}` succeeded", att.key),
            Some(false) => {
                let err = att.error.as_deref().unwrap_or("no error recorded");
                let said = if last_error == Some(err) {
                    "the same error".to_string()
                } else {
                    one_line(err, 200)
                };
                last_error = Some(err);
                format!("`{}` failed ({said})", att.key)
            }
        });
    }
    let tried = if parts.is_empty() {
        "nothing sent yet".to_string()
    } else {
        format!("attempts: {}", parts.join("; "))
    };
    if let Some(ex) = duplicate_in_flight(work, task) {
        return DeliveryStatus {
            given_up: true,
            line: format!(
                "{tried}; held: duplicate brief already delivered and in flight on task #{} ({})",
                ex.id, ex.session_id
            ),
        };
    }
    let settled = found.is_some_and(|f| last_delivery_closed(work, f));
    let mut given_up = false;
    let next = match found.map_or(Attempts::None, |f| attempts(&work.waits, task, f)) {
        Attempts::None => held_reason(task, found, settled).map_or_else(
            || "its first attempt goes on the next pass".to_string(),
            |why| format!("its first attempt is held: {why}"),
        ),
        Attempts::Open => "an attempt is in flight".to_string(),
        Attempts::Delivered(_) => {
            "the last attempt succeeded; the task is marked delivered on the next pass".to_string()
        }
        Attempts::Retry { number, due_ms } => {
            let key = format!("{}-retry-{number}", task.delivery_key());
            if now_ms < due_ms {
                format!(
                    "retry `{key}` due in {}s",
                    (due_ms - now_ms).saturating_add(999) / 1000
                )
            } else {
                held_reason(task, found, settled).map_or_else(
                    || format!("retry `{key}` due now"),
                    |why| format!("retry `{key}` due and held: {why}"),
                )
            }
        }
        Attempts::Failed {
            spent: true,
            last_ms,
            ..
        } if task.reissuable() => {
            given_up = true;
            let due = last_ms.saturating_add(work.waits.reissue_after_ms);
            let when = if now_ms < due {
                format!("in {}s", (due - now_ms).saturating_add(999) / 1000)
            } else {
                "now".to_string()
            };
            format!(
                "not tried again: its retries are spent and nothing was typed; it is re-issued \
                 (cancelled and assigned again) {when}"
            )
        }
        Attempts::Failed { why, spent, .. } => {
            given_up = spent;
            format!("not tried again: it {why} (escalated as delivery failed)")
        }
    };
    let mut line = format!("{tried}; {next}");
    if !given_up && let Some(diag) = not_ready_streak_diagnostic(&task.session_id, &sent) {
        line.push_str("; ");
        line.push_str(&diag);
    }
    DeliveryStatus { given_up, line }
}

// --- Contract Bindings, Before-Send & Bridge Start Hook ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Launched {
    Task(i64),
    Session,
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn delivered_task(key: &str) -> Option<i64> {
    let delivery = match key.rsplit_once("-moved-") {
        Some((d, ev)) if digits(ev) => d,
        Some(_) => return None,
        None => key,
    };
    delivery_of(delivery).map(|(task, _)| task)
}

pub(crate) fn launched(key: &str) -> Launched {
    delivered_task(key)
        .or_else(|| {
            let (task, n) = key.strip_prefix("restart-")?.split_once('-')?;
            (digits(task) && digits(n))
                .then(|| task.parse().ok())
                .flatten()
        })
        .map_or(Launched::Session, Launched::Task)
}

pub(crate) fn check(
    command: CommandId,
    text: Option<&str>,
    task: i64,
    held: &HeldContract,
) -> Result<(), String> {
    let line = binding(task, held.contract.mission, held);
    if text.and_then(claimed_binding) == Some(line.as_str()) {
        return Ok(());
    }
    Err(format!(
        "command {command} was rendered under another contract than task #{task}'s latest \
         (revision {}, {}), or none: nothing is written, and it is not sent on",
        held.revision, held.digest
    ))
}

pub(crate) fn revival_header(task: i64, held: &HeldContract) -> String {
    format!(
        "{}\nYour context was written again before this engine started: read `{CONTRACT_FILE}` \
         before you go on (its sha256 is that digest); it is the task. When it is done, hand off \
         through `{HANDOFF}` as it says, never `{REPORT}`.",
        binding(task, held.contract.mission, held)
    )
}

pub(crate) fn under_held_contract(
    store: &PostgresStore,
    session: &str,
    action: CommandAction,
) -> Result<CommandAction, String> {
    if !matches!(
        action,
        CommandAction::Start { .. } | CommandAction::Resume { .. }
    ) {
        return Ok(action);
    }
    let tasks = store
        .contracted_tasks_held(session)
        .map_err(|e| format!("the tasks {session} holds: {e}"))?;
    let [task] = tasks.as_slice() else {
        return Ok(action);
    };
    let Some(held) = store
        .task_contract_held(*task)
        .map_err(|e| format!("task #{task}'s contract: {e}"))?
    else {
        return Ok(action);
    };
    Ok(opened(action, &revival_header(*task, &held)))
}

pub(crate) fn opened(mut action: CommandAction, header: &str) -> CommandAction {
    match &mut action {
        CommandAction::Start { prompt, .. } if claimed_binding(prompt).is_none() => {
            *prompt = format!("{header}\n\n{prompt}");
        }
        CommandAction::Resume { prompt, .. }
            if prompt.as_deref().and_then(claimed_binding).is_none() =>
        {
            let rest = prompt
                .take()
                .map_or_else(String::new, |t| format!("\n\n{t}"));
            *prompt = Some(format!("{header}{rest}"));
        }
        _ => {}
    }
    action
}

pub(super) fn text_of(action: &CommandAction) -> Option<&str> {
    match action {
        CommandAction::Start { prompt, .. } => Some(prompt.as_str()),
        CommandAction::Resume { prompt, .. } => prompt.as_deref(),
        CommandAction::Input { text, .. } => Some(text.as_str()),
        _ => None,
    }
}

pub(crate) fn text_len(action: &CommandAction) -> usize {
    text_of(action).map_or(0, str::len)
}

pub(crate) fn prepare(
    store: Option<&PostgresStore>,
    work: &Work,
    task: Option<i64>,
    action: &mut CommandAction,
    appended_from: usize,
    mount: &Mount,
    cas: impl FnOnce() -> Result<ContextCas, String>,
) -> Result<Option<String>, String> {
    let Some(task) = task.and_then(|id| work.tasks.iter().find(|t| t.id == id)) else {
        return Ok(None);
    };
    let Some(held) = &task.contract else {
        return Ok(None);
    };
    let delivery = match action {
        CommandAction::Start { .. } => Delivery::Start,
        CommandAction::Resume { .. } => Delivery::Resume,
        CommandAction::Input { .. } => Delivery::Typed,
        _ => return Ok(None),
    };
    let written = match (mount, delivery) {
        (Mount::At(workspace), _) => {
            materialize_held(workspace, task.id, held, &cas()?, store)?;
            true
        }
        (Mount::Absent, Delivery::Typed) => {
            return Err(format!(
                "{}'s workspace is mounted nowhere on this host: task #{} is typed into it only \
                 once its context can be written there",
                task.agent_id, task.id
            ));
        }
        (Mount::Absent, Delivery::Start | Delivery::Resume) => {
            verify_records_present(task.id, held, &cas()?, store)?;
            false
        }
        (Mount::Unknown, _) => false,
    };
    let appended = text_of(action)
        .and_then(|t| t.get(appended_from..))
        .unwrap_or_default()
        .trim()
        .to_string();
    let notes: Vec<&str> = (!appended.is_empty())
        .then_some(appended.as_str())
        .into_iter()
        .collect();
    let rendered = contracted(task, held, delivery, &notes);
    match action {
        CommandAction::Start { prompt, .. } => *prompt = rendered,
        CommandAction::Resume { prompt, .. } => *prompt = Some(rendered),
        CommandAction::Input { text, .. } => *text = rendered,
        _ => {}
    }
    Ok(written.then(|| format!("deliver: task #{} context written", task.id)))
}

pub(crate) struct ContextStartHook {
    store: Arc<PostgresStore>,
    cas_dir: PathBuf,
    trusted: &'static [&'static str],
}

pub(crate) const fn context_start_hook(
    store: Arc<PostgresStore>,
    cas_dir: PathBuf,
    trusted: &'static [&'static str],
) -> ContextStartHook {
    ContextStartHook {
        store,
        cas_dir,
        trusted,
    }
}

impl ContextStartHook {
    fn held(&self, task: i64) -> Result<Option<HeldContract>, String> {
        self.store
            .task_contract_held(task)
            .map_err(|e| format!("task #{task}'s contract: {e}"))
    }

    fn launched(&self, claimed: &Claimed) -> Result<Launched, String> {
        let key = self
            .store
            .command_idempotency_key(claimed.command_id)
            .map_err(|e| format!("the key of command {}: {e}", claimed.command_id))?;
        Ok(key.as_deref().map_or(Launched::Session, launched))
    }

    fn started(
        &self,
        claimed: &Claimed,
        text: Option<&str>,
    ) -> Result<Option<(i64, HeldContract)>, String> {
        match self.launched(claimed)? {
            Launched::Task(task) => {
                let Some(held) = self.held(task)? else {
                    return Ok(None);
                };
                check(claimed.command_id, text, task, &held)?;
                Ok(Some((task, held)))
            }
            Launched::Session => {
                let session = claimed.session_id.as_str();
                let tasks = self
                    .store
                    .contracted_tasks_held(session)
                    .map_err(|e| format!("the tasks {session} holds: {e}"))?;
                let task = match tasks.as_slice() {
                    [] => return Ok(None),
                    [task] => *task,
                    many => {
                        return Err(format!(
                            "{session} holds contracted tasks {many:?}: no context is written, \
                             and it does not start"
                        ));
                    }
                };
                let Some(held) = self.held(task)? else {
                    return Ok(None);
                };
                if text.and_then(claimed_binding).is_some() {
                    check(claimed.command_id, text, task, &held)?;
                }
                Ok(Some((task, held)))
            }
        }
    }

    fn write(&self, workspace: &Path, task: i64, held: &HeldContract) -> Result<(), String> {
        let cas = ContextCas::open(&self.cas_dir)
            .map_err(|e| format!("task #{task}'s context store: {e}"))?;
        materialize_held(workspace, task, held, &cas, Some(self.store.as_ref()))
            .map_err(|e| format!("task #{task}'s context is not written: {e}"))
    }
}

fn claimed_text(claimed: &Claimed) -> Result<Option<String>, String> {
    let action: CommandAction = claimed
        .action()
        .map_err(|e| format!("command {}'s action: {e}", claimed.command_id))?;
    Ok(text_of(&action).map(str::to_string))
}

impl StartWorkspaceHook for ContextStartHook {
    fn before_launch(&self, claimed: &Claimed, workspace: &Path) -> Result<(), String> {
        if !self.trusted.contains(&claimed.principal.as_str()) {
            return Ok(());
        }
        let text = claimed_text(claimed)?;
        if let Some((task, held)) = self.started(claimed, text.as_deref())? {
            self.write(workspace, task, &held)?;
        }
        Ok(())
    }

    fn before_input(&self, claimed: &Claimed, workspace: &Path) -> Result<(), String> {
        if !self.trusted.contains(&claimed.principal.as_str()) {
            return Ok(());
        }
        let Launched::Task(task) = self.launched(claimed)? else {
            return Ok(());
        };
        let Some(held) = self.held(task)? else {
            return Ok(());
        };
        check(
            claimed.command_id,
            claimed_text(claimed)?.as_deref(),
            task,
            &held,
        )?;
        self.write(workspace, task, &held)
    }
}
