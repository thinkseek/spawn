//! Stalls: escalate any open task or halted mission whose step exceeds its bound.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use spawn_core::mission::TaskState;

use super::{Escalation, Facts, Why, min_due};
use crate::deliver::{self, Work, one_line};
use crate::supervise::SUPERVISOR_SESSION;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bounds {
    pub(crate) delivery: i64,
    pub(crate) activity: i64,
    pub(crate) review: i64,
    pub(crate) gate: i64,
    pub(crate) landing: i64,
    pub(crate) stop: i64,
    pub(crate) halted: i64,
    pub(crate) job: i64,
}

const VARIABLES: [(&str, u64); 8] = [
    ("SPAWN_STALL_DELIVERY_SECS", 600),
    ("SPAWN_STALL_ACTIVITY_SECS", 900),
    ("SPAWN_STALL_REVIEW_SECS", 1800),
    ("SPAWN_STALL_GATE_SECS", 3600),
    ("SPAWN_STALL_LANDING_SECS", 600),
    ("SPAWN_STALL_STOP_SECS", 300),
    ("SPAWN_STALL_HALTED_SECS", 0),
    ("SPAWN_STALL_JOB_SECS", 7200),
];

impl Default for Bounds {
    fn default() -> Self {
        Self::read(|_| None).0
    }
}

impl Bounds {
    pub(crate) fn from_env() -> (Self, Vec<String>) {
        Self::read(crate::config::env_value)
    }

    pub(super) fn read(lookup: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let mut values = [0_i64; VARIABLES.len()];
        for ((name, fallback), value) in VARIABLES.iter().zip(values.iter_mut()) {
            let secs = match lookup(name) {
                None => *fallback,
                Some(text) => text.trim().parse::<u64>().unwrap_or_else(|_| {
                    warnings.push(format!(
                        "{name}={text:?} is not a whole number of seconds; using {fallback}"
                    ));
                    *fallback
                }),
            };
            *value = i64::try_from(secs)
                .unwrap_or(i64::MAX / 1000)
                .saturating_mul(1000);
        }
        let [delivery, activity, review, gate, landing, stop, halted, job] = values;
        (
            Self {
                delivery,
                activity,
                review,
                gate,
                landing,
                stop,
                halted,
                job,
            },
            warnings,
        )
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) id: i64,
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) at_ms: i64,
    #[serde(default)]
    pub(crate) remote_job: Option<String>,
    #[serde(default)]
    pub(crate) remote_state: Option<String>,
}

const REMOTE_ACTIVE: [&str; 4] = ["queued", "leased", "result_pending", "completed"];

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct Stale {
    #[serde(default)]
    pub(crate) reason: Option<String>,
    pub(crate) at_ms: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SourceHold {
    #[default]
    Free,
    Held,
}

fn deserialize_source_hold<'de, D: serde::Deserializer<'de>>(d: D) -> Result<SourceHold, D::Error> {
    Ok(if bool::deserialize(d)? {
        SourceHold::Held
    } else {
        SourceHold::Free
    })
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OpenTask {
    pub(crate) id: i64,
    pub(crate) mission_id: i64,
    pub(crate) kind: String,
    pub(crate) session_id: String,
    pub(crate) state: TaskState,
    #[serde(default)]
    pub(crate) revisions: i32,
    #[serde(default)]
    pub(crate) gated: bool,
    #[serde(default)]
    pub(crate) accept: String,
    #[serde(default)]
    pub(crate) halted: bool,
    #[serde(default)]
    pub(crate) record: Option<Record>,
    #[serde(default)]
    pub(crate) stale: Option<Stale>,
    #[serde(default, rename = "held", deserialize_with = "deserialize_source_hold")]
    pub(crate) source_hold: SourceHold,
    #[serde(default)]
    pub(crate) hold_end: Option<Record>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Verdict {
    pub(crate) mission_id: i64,
    pub(crate) id: i64,
    #[serde(rename = "verdict")]
    pub(crate) outcome: String,
    #[serde(default)]
    pub(crate) task: Option<String>,
    pub(crate) at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Latest {
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) seq: Option<i64>,
    #[serde(default)]
    pub(crate) event_name: Option<String>,
    #[serde(default)]
    pub(crate) at_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Halt {
    pub(crate) mission_id: i64,
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) record: Option<Record>,
    #[serde(default)]
    pub(crate) tasks: Vec<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Stalls {
    pub(crate) now_ms: i64,
    #[serde(default)]
    pub(crate) tasks: Vec<OpenTask>,
    #[serde(default)]
    pub(crate) verdicts: Vec<Verdict>,
    #[serde(default)]
    pub(crate) sessions: Vec<Latest>,
    #[serde(default)]
    pub(crate) halted: Vec<Halt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Delivery,
    Activity,
    Judgement,
    Landing,
    Stop,
}

impl Step {
    fn word(self) -> &'static str {
        match self {
            Self::Delivery => "delivery",
            Self::Activity => "activity",
            Self::Judgement => "judgement",
            Self::Landing => "landing",
            Self::Stop => "stop",
        }
    }
}

struct Measured {
    step: Step,
    n: i64,
    since_ms: i64,
    bound_ms: i64,
    line: String,
}

pub(super) fn took(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

fn named(record: &Record, now_ms: i64) -> String {
    format!(
        "{} (record {}, {} ago)",
        record.kind,
        record.id,
        took(now_ms - record.at_ms)
    )
}

fn judgement(facts: Option<&Facts>) -> String {
    let Some(facts) = facts else {
        return "no session yet".to_string();
    };
    let Some(obs) = facts.observation.as_ref() else {
        return "no judgement yet".to_string();
    };
    let covers = if facts.current_observation().is_some() {
        "covers the latest fact".to_string()
    } else {
        format!(
            "older than the latest fact (seq {})",
            facts.evidence_seq.unwrap_or(0)
        )
    };
    format!(
        "latest judgement {} by {} ({:.0}%), {covers}",
        obs.state.key(),
        obs.judge,
        obs.confidence.value() * 100.0
    )
}

fn liveness(facts: Option<&Facts>) -> String {
    match facts {
        Some(f) if f.live => format!(
            "its worker runs (execution {})",
            f.execution_id.as_deref().unwrap_or("?")
        ),
        Some(f) => format!(
            "its worker does not run (its last execution ended: {})",
            f.end_cause.as_deref().unwrap_or("unknown")
        ),
        None => "its worker never ran".to_string(),
    }
}

fn fmt_cmd(
    key: &str,
    action: Option<&str>,
    succeeded: Option<bool>,
    error: Option<&str>,
) -> String {
    let label = action.map_or_else(|| format!("`{key}`"), |a| format!("`{key}` ({a})"));
    match succeeded {
        None => format!("{label} in flight"),
        Some(true) => format!("{label} succeeded"),
        Some(false) => format!(
            "{label} failed ({})",
            one_line(error.unwrap_or("no error recorded"), 200)
        ),
    }
}

fn tried_on_worker(facts: Option<&Facts>, told: &BTreeSet<String>, task: &OpenTask) -> String {
    let Some(facts) = facts else {
        return "nothing".to_string();
    };
    let mut tried: Vec<String> = facts
        .dispatched
        .iter()
        .filter(|s| s.key.starts_with("dispatch-nudge-") || s.key.starts_with("dispatch-resume-"))
        .map(|s| fmt_cmd(&s.key, None, s.succeeded, s.error.as_deref()))
        .collect();
    tried.extend(
        facts
            .stops
            .iter()
            .map(|s| fmt_cmd(&s.key, Some(&s.action), s.succeeded, s.error.as_deref())),
    );
    let ep = facts.episode.unwrap_or(0);
    for (id, what) in [
        (format!("idle-{ep}"), "the idle item"),
        (format!("done-{ep}"), "the finished item"),
        (
            format!("report-{}-{}", task.id, task.revisions),
            "the report item",
        ),
    ] {
        if told.contains(&format!("{} {id}", task.session_id)) {
            tried.push(format!("{what} was sent"));
        }
    }
    if tried.is_empty() {
        "nothing".to_string()
    } else {
        tried.join("; ")
    }
}

fn judged_next(stalls: &Stalls) -> BTreeSet<i64> {
    let mut next: BTreeMap<i64, i64> = BTreeMap::new();
    for task in &stalls.tasks {
        if task.gated
            && (task.state == TaskState::Accepted
                || (task.accept == "gate" && task.state == TaskState::Reported))
        {
            next.entry(task.mission_id)
                .and_modify(|id| *id = (*id).min(task.id))
                .or_insert(task.id);
        }
    }
    next.into_values().collect()
}

fn report_gate(facts: Option<&Facts>) -> String {
    let Some(facts) = facts else {
        return "report blocker: no session facts".to_string();
    };
    let coverage = match (facts.observation.as_ref(), facts.current_observation()) {
        (None, _) => "none".to_string(),
        (Some(latest), Some(_)) => format!("current (based on seq {})", latest.based_on_seq.0),
        (Some(latest), None) => format!(
            "stale (based on seq {}, latest fact seq {})",
            latest.based_on_seq.0,
            facts
                .evidence_seq
                .map_or_else(|| "unknown".to_string(), |s| s.to_string())
        ),
    };
    format!(
        "report blocker: {}; turn_ended={}; turn_seq={}; checkpoint={}; observation={}; \
         observation coverage={coverage}",
        facts.report_blocker().unwrap_or("none"),
        facts.turn_ended,
        facts
            .turn_seq
            .map_or_else(|| "none".to_string(), |s| s.to_string()),
        facts.checkpoint.as_deref().unwrap_or("none"),
        facts.observation.as_ref().map_or("none", |o| o.state.key()),
    )
}

fn activity(
    task: &OpenTask,
    record: &Record,
    context: &Context<'_>,
    facts: Option<&Facts>,
    bound_ms: i64,
) -> Option<Measured> {
    if facts.is_some_and(|f| f.live && f.turn_ended && !f.jobs.is_empty()) {
        return None;
    }
    let now = context.stalls.now_ms;
    let fact = context
        .stalls
        .sessions
        .iter()
        .find(|l| l.session_id == task.session_id)
        .and_then(|l| Some((l.seq?, l.event_name.clone()?, l.at_ms?)));
    let fact_line = fact.as_ref().map_or_else(
        || "the session has no fact".to_string(),
        |(seq, name, at)| {
            format!(
                "the session's latest fact: {name} (seq {seq}, {} ago)",
                took(now - at)
            )
        },
    );
    let line = format!(
        "delivered by {}; {fact_line}; {}; {}; {}; tried: {}",
        named(record, now),
        judgement(facts),
        liveness(facts),
        report_gate(facts),
        tried_on_worker(facts, context.told, task)
    );
    let (n, since_ms) = match fact {
        Some((seq, _, at)) if at >= record.at_ms => (seq, at),
        _ => (record.id, record.at_ms),
    };
    Some(Measured {
        step: Step::Activity,
        n,
        since_ms,
        bound_ms,
        line,
    })
}

fn remote(record: &Record, now: i64) -> Option<Measured> {
    let job = record.remote_job.as_deref()?;
    let state = record
        .remote_state
        .as_deref()
        .unwrap_or("gone from the ledger");
    (!REMOTE_ACTIVE.contains(&state)).then(|| Measured {
        step: Step::Activity,
        n: record.id,
        since_ms: record.at_ms,
        bound_ms: 0,
        line: format!(
            "delivered to a node by {} as remote job {job}, which is {state}: Spawn never runs \
             its agent on this host (owner decision 3A); a person decides what the task gets next",
            named(record, now)
        ),
    })
}

fn gate(
    task: &OpenTask,
    record: &Record,
    context: &Context<'_>,
    bound_ms: i64,
) -> Option<Measured> {
    if task.halted || !context.judged_next.contains(&task.id) {
        return None;
    }
    let now = context.stalls.now_ms;
    let verdict = context
        .stalls
        .verdicts
        .iter()
        .find(|v| v.mission_id == task.mission_id);
    let verdict_line = verdict.map_or_else(
        || "no verdict in the mission yet".to_string(),
        |v| {
            format!(
                "the mission's latest verdict: {}{} on task #{} (record {}, {} ago)",
                v.outcome,
                if v.outcome == "host_fault" {
                    " (the host's, not the work's: judged again after its backoff)"
                } else {
                    ""
                },
                v.task.as_deref().unwrap_or("?"),
                v.id,
                took(now - v.at_ms)
            )
        },
    );
    let stale_line = task.stale.as_ref().map_or_else(
        || "no stale verdict on it".to_string(),
        |s| {
            format!(
                "its latest stale verdict ({} ago): {}; the integrator judges it again on its next pass",
                took(now - s.at_ms),
                one_line(s.reason.as_deref().unwrap_or("no reason"), 200)
            )
        },
    );
    let (n, since_ms) = match verdict {
        Some(v) if v.at_ms > record.at_ms => (v.id, v.at_ms),
        _ => (record.id, record.at_ms),
    };
    Some(Measured {
        step: Step::Judgement,
        n,
        since_ms,
        bound_ms,
        line: format!(
            "the gate of mission #{} judges it next; ready since {}; {verdict_line}; {stale_line}",
            task.mission_id,
            named(record, now)
        ),
    })
}

fn landing(task: &OpenTask, record: &Record, now: i64, bound_ms: i64) -> Option<Measured> {
    if task.source_hold == SourceHold::Held {
        return None;
    }
    let accepted = format!("the gate accepted it: {}", named(record, now));
    let (n, since_ms, mid) = match &task.hold_end {
        Some(end) if end.at_ms > record.at_ms => (
            end.id,
            end.at_ms,
            format!(
                "; the owner's hold on its source ended by {}",
                named(end, now)
            ),
        ),
        _ => (record.id, record.at_ms, String::new()),
    };
    Some(Measured {
        step: Step::Landing,
        n,
        since_ms,
        bound_ms,
        line: format!(
            "{accepted}{mid}; the integrator lands it on its next pass of mission #{}",
            task.mission_id
        ),
    })
}

fn measure(
    task: &OpenTask,
    record: &Record,
    context: &Context<'_>,
    bounds: &Bounds,
) -> Option<Measured> {
    let now = context.stalls.now_ms;
    let facts = context.facts.get(task.session_id.as_str()).copied();
    let since_record = |step: Step, bound_ms: i64, line: String| Measured {
        step,
        n: record.id,
        since_ms: record.at_ms,
        bound_ms,
        line,
    };
    if context.work.paused(task.mission_id)
        && matches!(
            task.state,
            TaskState::Assigned | TaskState::Revise | TaskState::Delivered
        )
    {
        return None;
    }
    match task.state {
        TaskState::Assigned | TaskState::Revise => {
            if !context.next_up.contains(&task.id) {
                return None;
            }
            let row = context.work.tasks.iter().find(|r| r.id == task.id)?;
            let status = deliver::delivery_status(context.work, row, facts, now);
            (!status.given_up).then(|| {
                since_record(
                    Step::Delivery,
                    bounds.delivery,
                    format!(
                        "waits since {}; {}; {}; {}",
                        named(record, now),
                        liveness(facts),
                        judgement(facts),
                        status.line
                    ),
                )
            })
        }
        TaskState::Delivered if record.remote_job.is_some() => remote(record, now),
        TaskState::Delivered => activity(task, record, context, facts, bounds.activity),
        TaskState::Reported if !(task.gated && task.accept == "gate") => {
            let told = context.told.contains(&format!(
                "{} report-{}-{}",
                task.session_id, task.id, task.revisions
            ));
            Some(since_record(
                Step::Judgement,
                bounds.review,
                format!(
                    "its report (revision {}) waits for the supervisor's review since {}; the \
                     report item {}",
                    task.revisions,
                    named(record, now),
                    if told { "was sent" } else { "is not sent yet" }
                ),
            ))
        }
        TaskState::Reported | TaskState::Accepted if task.gated => {
            gate(task, record, context, bounds.gate)
        }
        TaskState::Landing if !task.halted => landing(task, record, now, bounds.landing),
        TaskState::Accepted | TaskState::Landed | TaskState::Cancelled
            if task.kind == "ephemeral" && facts.is_some_and(|f| f.live) =>
        {
            // A remote agent job is never stopped by a local `retire-task-N` command
            // (deliver sends none for remote deliveries): the control plane fences its
            // lease epoch and the node's next heartbeat returns `fenced: not_held`, which
            // kills the remote worker. Report that wait instead of a missing local retire.
            if let Some(job) = record.remote_job.as_deref() {
                let state = record.remote_state.as_deref().unwrap_or("active");
                return Some(since_record(
                    Step::Stop,
                    bounds.stop,
                    format!(
                        "closed by {}; {}; its remote agent job {job} is {state} and its \
                         lease is waiting to be fenced: the control plane revokes the lease \
                         epoch and the node's next heartbeat gets `fenced: not_held`, stopping \
                         the worker (no local `retire-task-{}` is sent for a remote job); {}",
                        named(record, now),
                        liveness(facts),
                        task.id,
                        tried_on_worker(facts, context.told, task)
                    ),
                ));
            }
            let retire = format!("retire-task-{}", task.id);
            let sent = facts.and_then(|f| f.sent(&retire)).map_or_else(
                || format!("`{retire}` not sent"),
                |s| fmt_cmd(&s.key, None, s.succeeded, s.error.as_deref()),
            );
            Some(since_record(
                Step::Stop,
                bounds.stop,
                format!(
                    "closed by {}, and {}; tried: {sent}; {}",
                    named(record, now),
                    liveness(facts),
                    tried_on_worker(facts, context.told, task)
                ),
            ))
        }
        _ => None,
    }
}

struct Context<'a> {
    stalls: &'a Stalls,
    work: &'a Work,
    facts: BTreeMap<&'a str, &'a Facts>,
    told: &'a BTreeSet<String>,
    next_up: BTreeSet<i64>,
    judged_next: BTreeSet<i64>,
}

pub(crate) fn items(
    rows: &[Facts],
    work: &Work,
    stalls: &Stalls,
    bounds: &Bounds,
) -> Vec<Escalation> {
    walk(rows, work, stalls, bounds).0
}

pub(crate) fn next_due(
    rows: &[Facts],
    work: &Work,
    stalls: &Stalls,
    bounds: &Bounds,
) -> Option<i64> {
    walk(rows, work, stalls, bounds).1
}

fn walk(
    rows: &[Facts],
    work: &Work,
    stalls: &Stalls,
    bounds: &Bounds,
) -> (Vec<Escalation>, Option<i64>) {
    let empty = BTreeSet::new();
    let told = rows
        .iter()
        .find(|f| f.session_id == SUPERVISOR_SESSION)
        .map_or(&empty, |f| &f.told);
    let context = Context {
        stalls,
        work,
        facts: rows.iter().map(|f| (f.session_id.as_str(), f)).collect(),
        told,
        next_up: deliver::next_up(work),
        judged_next: judged_next(stalls),
    };
    let now = stalls.now_ms;
    let mut items = Vec::new();
    let mut due = None;
    let mut deadline = |session: &str, id: &str, at: i64| {
        if !context.told.contains(&format!("{session} {id}")) {
            min_due(&mut due, at);
        }
    };
    for task in &stalls.tasks {
        let Some(record) = &task.record else {
            continue;
        };
        let Some(m) = measure(task, record, &context, bounds) else {
            continue;
        };
        let step = m.step.word();
        let id = format!("stall-{}-{step}-{}", task.id, m.n);
        deadline(&task.session_id, &id, m.since_ms.saturating_add(m.bound_ms));
        let still = now - m.since_ms;
        if still >= m.bound_ms {
            items.push(Escalation::new(
                task.session_id.clone(),
                id,
                Why::Stalled,
                one_line(
                    &format!(
                        "task #{} (mission #{}) has not moved from step {step} for {} (bound {}): {}",
                        task.id,
                        task.mission_id,
                        took(still),
                        took(m.bound_ms),
                        m.line
                    ),
                    3000,
                ),
                Some(m.since_ms),
            ));
        }
    }
    for halt in &stalls.halted {
        let Some(record) = &halt.record else {
            continue;
        };
        let id = format!("stall-mission-{}-halted-{}", halt.mission_id, record.id);
        deadline("missions", &id, record.at_ms.saturating_add(bounds.halted));
        let still = now - record.at_ms;
        if still >= bounds.halted {
            let tasks: Vec<String> = halt.tasks.iter().map(|id| format!("#{id}")).collect();
            items.push(Escalation::new(
                "missions",
                id,
                Why::Stalled,
                one_line(
                    &format!(
                        "mission #{} has been halted for {} ({}): {}; its open tasks {} wait; \
                         only a human resumes it (`spawn mission resume --id {}`)",
                        halt.mission_id,
                        took(still),
                        named(record, now),
                        halt.reason,
                        tasks.join(", "),
                        halt.mission_id
                    ),
                    3000,
                ),
                Some(record.at_ms),
            ));
        }
    }
    (items, due)
}

#[cfg(test)]
mod tests;
