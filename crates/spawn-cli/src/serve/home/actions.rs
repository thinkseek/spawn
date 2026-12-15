//! Home's unified action queue.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;
use spawn_core::task_recovery::{HandlerKind, RecoveryPhase, TaskRecoveryView};
use spawn_postgres::{TriageMark, TriageMarks};

use super::fleet::question_words;
use super::missions::{is_active_mission, mission_name};
use super::{int, items, str_opt, str_or, text};

pub(in crate::serve) const HOLD_SOON_MS: i64 = 30 * 60_000;
pub(in crate::serve) const SUPERVISOR_FIRST_ALERT_KINDS: [&str; 11] =
    crate::dispatch::digest::SUPERVISOR_FIRST_ALERT_KINDS;
pub(in crate::serve) const SUPERVISOR_ESCALATION_WINDOW_MS: i64 = 4 * 60 * 60_000;
pub(in crate::serve) const SUPERVISOR_HOST_FAULT_STREAK_CAP: i64 = 10;

const SUPERVISOR_STUCK_LIKELY: f64 = 0.5;
const TERMINAL_TASK_STATES: [&str; 3] = ["cancelled", "accepted", "landed"];

const NOISY_ALERTS: &[&str] = &[
    "mission_idle",
    "admission_wait",
    "backup_stale",
    "validator_defect",
    "message_not_taken",
    "source_away",
    "guardrail_out_of_range",
];
const NON_CRITICAL_KNOWN_ALERTS: &[&str] = &[
    "archive_failed",
    "backup_budget",
    "command_failed",
    "core_lines_stale",
    "cost_budget",
    "database_size",
    "disk_low",
    "feature_map_sync_stuck",
    "frontier_planner_stuck",
    "gate_base_disagrees",
    "memory_low",
    "mission_state",
    "model_auth",
    "postgres_crash",
    "remote_agent_dead_letter",
    "remote_agent_unreported",
    "remote_queue_admission_blocked",
    "rewrite_refused",
    "scenario_red",
    "task_state",
    "tmpfs_high",
    "unverified_landings",
];
const SUPERVISOR_NEVER_MASKED: &[&str] = &[
    "task_stalled",
    "task_revise_stalled",
    "task_gate_wait_stalled",
    "task_undelivered",
    "remote_agent_dead_letter",
    "remote_agent_unreported",
];

fn is_task_stall_alert(kind: &str) -> bool {
    SUPERVISOR_NEVER_MASKED.contains(&kind) || kind == "remote_queue_admission_blocked"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum ActionTone {
    Act,
    Know,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum ActionSubject {
    SupervisorQuestion {
        text: Option<String>,
    },
    Escalation {
        why: String,
        line: String,
        label: Option<String>,
    },
    MissionHalted {
        mission_id: i64,
        mission_name: String,
        reason: String,
        gone: Vec<String>,
    },
    SourceHeld {
        source: String,
        waiting: usize,
        reason: Option<String>,
        expires_ms: Option<i64>,
    },
    Alert {
        alert_key: String,
        alert_kind: String,
        subject: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdict: Option<String>,
    },
    TaskStall {
        task: i64,
        task_state: String,
        job: String,
        job_state: String,
        reason: String,
        node: Option<String>,
    },
    Prompt {
        approval_kind: String,
        label: String,
        summary: Option<String>,
        excerpt: String,
    },
    AgentWaiting {
        ask: Option<String>,
        text: Option<String>,
        label: String,
    },
    TaskRecovery {
        task_id: i64,
        mission_name: String,
        handler: HandlerKind,
        phase_kind: String,
        reason: String,
        next_retry_at_ms: Option<i64>,
        bill_count: Option<usize>,
        total_usd: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct ChoiceOption {
    pub(in crate::serve) id: String,
    pub(in crate::serve) label: String,
    pub(in crate::serve) action: String,
    pub(in crate::serve) keys: Vec<String>,
    pub(in crate::serve) danger: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum ActionCapability {
    Choices {
        approval_id: String,
        session_id: String,
        options: Vec<ChoiceOption>,
    },
    InlineText {
        session_id: String,
        command: Option<String>,
    },
    ResumeMission {
        mission: i64,
        halt: i64,
    },
    ReadOnly {
        command: String,
    },
    InfoOnly {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeActionItem {
    pub(in crate::serve) key: String,
    pub(in crate::serve) tone: ActionTone,
    pub(in crate::serve) since_ms: Option<i64>,
    pub(in crate::serve) session_id: Option<String>,
    pub(in crate::serve) agent_id: Option<String>,
    pub(in crate::serve) subject: ActionSubject,
    pub(in crate::serve) capability: ActionCapability,
    pub(in crate::serve) attention: AttentionBucket,
}

impl HomeActionItem {
    fn active(
        key: String,
        tone: ActionTone,
        since_ms: Option<i64>,
        session_id: Option<String>,
        agent_id: Option<String>,
        subject: ActionSubject,
        capability: ActionCapability,
    ) -> Self {
        Self {
            key,
            tone,
            since_ms,
            session_id,
            agent_id,
            subject,
            capability,
            attention: AttentionBucket::Active {},
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum AttentionBucket {
    Active {},
    Snoozed { wake_at_ms: i64 },
    Settled { settled_at_ms: i64 },
}

pub(in crate::serve) fn bucket(
    since_ms: Option<i64>,
    mark: Option<&TriageMark>,
    now_ms: i64,
) -> AttentionBucket {
    let Some(&mark) = mark else {
        return AttentionBucket::Active {};
    };
    let (TriageMark::Settled { at_ms } | TriageMark::Snoozed { at_ms, .. }) = mark;
    if since_ms.is_some_and(|since| since > at_ms) {
        return AttentionBucket::Active {};
    }
    match mark {
        TriageMark::Settled { at_ms } => AttentionBucket::Settled {
            settled_at_ms: at_ms,
        },
        TriageMark::Snoozed { until_ms, .. } if now_ms < until_ms => AttentionBucket::Snoozed {
            wake_at_ms: until_ms,
        },
        TriageMark::Snoozed { .. } => AttentionBucket::Active {},
    }
}

pub(in crate::serve) fn apply_triage(summary: &mut ActionRequiredSummary, marks: &TriageMarks) {
    for item in &mut summary.items {
        item.attention = bucket(item.since_ms, marks.marks.get(&item.key), marks.now_ms);
    }
    let active = |tone| {
        summary
            .items
            .iter()
            .filter(|item| item.tone == tone && item.attention == AttentionBucket::Active {})
            .count()
    };
    summary.act_count = active(ActionTone::Act);
    summary.know_count = active(ActionTone::Know);
}

#[derive(Debug, Serialize)]
pub(in crate::serve) struct ActionRequiredSummary {
    pub(in crate::serve) act_count: usize,
    pub(in crate::serve) know_count: usize,
    pub(in crate::serve) items: Vec<HomeActionItem>,
}

pub(in crate::serve) struct Sources<'a> {
    pub(in crate::serve) rows: &'a [Value],
    pub(in crate::serve) attention: Option<&'a Value>,
    pub(in crate::serve) board: Option<&'a Value>,
    pub(in crate::serve) alerts: Option<&'a Value>,
    pub(in crate::serve) approvals: Option<&'a Value>,
    pub(in crate::serve) now: i64,
}

fn row_of<'a>(rows: &'a [Value], session: &str) -> Option<&'a Value> {
    rows.iter()
        .find(|row| text(row, "session_id") == Some(session))
}

fn board_task(board: Option<&Value>, task_id: i64) -> Option<&Value> {
    items(board?, "missions")
        .find_map(|mission| items(mission, "tasks").find(|task| int(task, "id") == Some(task_id)))
}

fn stall_prefix_id(tag: &str, prefix: &str) -> Option<i64> {
    tag.split_whitespace()
        .find(|part| part.starts_with(prefix))?
        .strip_prefix(prefix)?
        .split('-')
        .next()?
        .parse()
        .ok()
}

fn task_stall_is_settled(sources: &Sources, tag: &str, escalation_session: Option<&str>) -> bool {
    let Some(task) = stall_prefix_id(tag, "stall-").and_then(|id| board_task(sources.board, id))
    else {
        return false;
    };
    if !TERMINAL_TASK_STATES.contains(&text(task, "state").unwrap_or_default()) {
        return false;
    }
    text(task, "session_id")
        .or(escalation_session)
        .and_then(|session| row_of(sources.rows, session))
        .is_none_or(|row| {
            row["watched"] != true
                || row["live"] != true
                || row["status"]["kind"].as_str() == Some("ended")
        })
}

fn escalation_is_duplicate(
    escalation: &Value,
    sources: &Sources,
    halted_mission_ids: &BTreeSet<i64>,
) -> bool {
    let tag = text(escalation, "tag").unwrap_or_default();
    tag.split_whitespace().any(|p| p.starts_with("op-alert-"))
        || stall_prefix_id(tag, "stall-mission-").is_some_and(|id| halted_mission_ids.contains(&id))
        || task_stall_is_settled(sources, tag, text(escalation, "session_id"))
}

fn parse_hash_id(text: &str, marker: &str) -> Option<i64> {
    let at = text.find(marker)? + marker.len();
    text[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

fn alert_task_id(alert: &Value, subject: &str) -> Option<i64> {
    int(&alert["evidence"], "task")
        .or_else(|| parse_hash_id(subject, "task #"))
        .or_else(|| parse_hash_id(text(alert, "key").unwrap_or_default(), "task #"))
}

fn alert_remote_job(alert: &Value) -> Option<&str> {
    if let Some(job) = text(&alert["evidence"], "job_id") {
        return Some(job);
    }
    let key = text(alert, "key")?;
    key.strip_prefix("remote_agent_dead:")
        .or_else(|| key.strip_prefix("remote_agent_unreported:"))
        .or_else(|| {
            key.strip_prefix("remote_queue_blocked:")
                .and_then(|rest| rest.split(':').next())
        })
}

fn remote_running(job: &Value, now: i64) -> bool {
    if text(job, "state") != Some("leased")
        || int(job, "lease_expires_ms").is_none_or(|expires| expires <= now)
    {
        return false;
    }
    match (int(job, "leased_at_ms"), int(job, "timeout_ms")) {
        (Some(leased), Some(timeout)) => now < leased.saturating_add(timeout),
        _ => true,
    }
}

fn running_gate_tasks(sources: &Sources) -> BTreeSet<i64> {
    let Some(board) = sources.board else {
        return BTreeSet::new();
    };
    items(board, "missions")
        .flat_map(|mission| items(mission, "tasks"))
        .filter_map(|task| {
            let id = int(task, "id")?;
            let gate = task.get("remote")?.get("gate")?;
            (gate.is_object() && remote_running(gate, sources.now)).then_some(id)
        })
        .collect()
}

fn job_stall(job: &Value, now: i64, gate: bool) -> Option<String> {
    let (dead, leased, pending, queued) = if gate {
        (
            "its gate job is dead-lettered with no verdict",
            "its gate job's lease expired with no verdict",
            "its gate job's result grace passed with no verdict",
            "its gate job passed its queue deadline with no node",
        )
    } else {
        (
            "its remote job is dead-lettered and no successor job is planned",
            "its remote job's lease expired with no result",
            "its remote job's result grace passed with no result",
            "its remote retry passed its queue deadline with no node",
        )
    };
    let why = match text(job, "state")? {
        "dead_letter" => dead,
        "leased" if int(job, "lease_expires_ms").is_some_and(|at| at <= now) => leased,
        "result_pending" if int(job, "grace_until_ms").is_some_and(|at| at <= now) => pending,
        "queued" if int(job, "queue_deadline_ms").is_some_and(|at| at <= now) => queued,
        _ => return None,
    };
    Some(why.to_string())
}

fn stall_since(job: &Value) -> Option<i64> {
    match text(job, "state") {
        Some("dead_letter") => int(job, "finished_at_ms").or_else(|| int(job, "enqueued_at_ms")),
        Some("leased") => int(job, "lease_expires_ms"),
        Some("result_pending") => int(job, "grace_until_ms"),
        Some("queued") => int(job, "queue_deadline_ms"),
        _ => None,
    }
}

fn board_mission(board: Option<&Value>, mission_id: i64) -> Option<&Value> {
    items(board?, "missions").find(|mission| int(mission, "id") == Some(mission_id))
}

fn board_task_mission(board: Option<&Value>, task_id: i64) -> Option<i64> {
    items(board?, "missions").find_map(|mission| {
        items(mission, "tasks")
            .any(|task| int(task, "id") == Some(task_id))
            .then(|| int(mission, "id"))
            .flatten()
    })
}

fn waiting_missions(board: Option<&Value>) -> BTreeSet<i64> {
    let Some(board) = board else {
        return BTreeSet::new();
    };
    items(board, "missions")
        .filter(|m| {
            is_active_mission(m)
                && (text(m, "halted").is_some() || int(&m["paused"], "event_id").is_some())
        })
        .filter_map(|m| int(m, "id"))
        .collect()
}

fn controller_behind_missions(sources: &Sources) -> BTreeSet<i64> {
    live_alerts_on(sources.alerts, sources.rows, sources.board)
        .filter(|alert| text(alert, "kind") == Some("controller_behind"))
        .filter_map(|alert| alert_mission_id(alert, text(alert, "subject").unwrap_or_default()))
        .collect()
}

fn alert_mission_id(alert: &Value, subject: &str) -> Option<i64> {
    int(&alert["evidence"], "mission")
        .or_else(|| parse_hash_id(subject, "mission #"))
        .or_else(|| {
            text(alert, "key")?
                .strip_prefix("mission_halted:")?
                .split(':')
                .next()?
                .parse()
                .ok()
        })
}

fn mission_matches_source(mission: &Value, source: &str) -> bool {
    items(mission, "sources").any(|entry| entry.as_str() == Some(source))
        || text(mission, "source") == Some(source)
}

fn commits_match(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    if a.len().min(b.len()) < 7 || !a.is_ascii() || !b.is_ascii() {
        return false;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    long.get(..short.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(short))
}

fn moot(alert: &Value, rows: &[Value], board: Option<&Value>) -> bool {
    let kind = text(alert, "kind");
    let subject = text(alert, "subject").unwrap_or_default();
    if kind == Some("agent_stuck") && row_of(rows, subject).is_some_and(|row| row["live"] != true) {
        return true;
    }
    if kind == Some("mission_halted")
        && let Some(mission) =
            alert_mission_id(alert, subject).and_then(|id| board_mission(board, id))
        && (!is_active_mission(mission) || text(mission, "halted").is_none())
    {
        return true;
    }
    if kind == Some("source_main_red")
        && let Some(board) = board
        && let Some(alert_source) =
            text(&alert["evidence"], "source").or_else(|| (!subject.is_empty()).then_some(subject))
        && let Some(alert_main) = text(&alert["evidence"], "main")
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let baselines: Vec<&str> = items(board, "missions")
            .filter(|m| is_active_mission(m) && mission_matches_source(m, alert_source))
            .filter_map(|m| text(m, "baseline").map(str::trim).filter(|s| !s.is_empty()))
            .collect();
        if !baselines.is_empty() && baselines.iter().all(|b| !commits_match(b, alert_main)) {
            return true;
        }
    }
    if let Some(task) = alert_task_id(alert, subject).and_then(|id| board_task(board, id)) {
        let state = text(task, "state").unwrap_or_default();
        if TERMINAL_TASK_STATES.contains(&state) {
            return true;
        }
        let remote_alert = matches!(
            kind,
            Some(
                "remote_agent_unreported"
                    | "remote_agent_dead_letter"
                    | "remote_queue_admission_blocked"
            )
        );
        if remote_alert
            && (state != "delivered"
                || text(&task["remote"]["agent"], "job")
                    .is_some_and(|cur| alert_remote_job(alert).is_some_and(|job| job != cur)))
        {
            return true;
        }
    }
    false
}

fn stale(alert: &Value, rows: &[Value]) -> bool {
    if text(alert, "kind") != Some("agent_stuck") {
        return false;
    }
    let Some(row) = text(alert, "subject").and_then(|session| row_of(rows, session)) else {
        return false;
    };
    let fired = int(alert, "fired_at_ms").unwrap_or(i64::MAX);
    row["live"] == true
        && int(row, "judged_at_ms").is_some_and(|judged| judged > fired)
        && row["judgement"].is_object()
        && row["judgement"]["stuck"].is_null()
}

pub(in crate::serve) fn live_alerts<'a>(
    alerts: Option<&'a Value>,
    rows: &'a [Value],
) -> impl Iterator<Item = &'a Value> {
    live_alerts_on(alerts, rows, None)
}

fn live_alerts_on<'a>(
    alerts: Option<&'a Value>,
    rows: &'a [Value],
    board: Option<&'a Value>,
) -> impl Iterator<Item = &'a Value> {
    alerts
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(move |alert| text(alert, "state") == Some("open") && !moot(alert, rows, board))
}

fn session_capability(session: Option<&str>, command: Option<String>) -> ActionCapability {
    match (session, command) {
        (Some(session), command) => ActionCapability::InlineText {
            session_id: session.to_string(),
            command,
        },
        (None, Some(command)) => ActionCapability::ReadOnly { command },
        (None, None) => ActionCapability::InfoOnly {},
    }
}

fn question(sources: &Sources) -> Option<HomeActionItem> {
    let supervisor = &sources.attention?["supervisor"];
    let question = &supervisor["question"];
    if !question.is_object() {
        return None;
    }
    let session = text(supervisor, "session_id")?;
    let execution = text(supervisor, "execution_id")?;
    let watched = row_of(sources.rows, session)
        .is_some_and(|row| row["watched"] == true && text(row, "execution_id") == Some(execution));
    if !watched {
        return None;
    }
    Some(HomeActionItem::active(
        "question".to_string(),
        ActionTone::Act,
        int(question, "asked_at_ms"),
        Some(session.to_string()),
        str_opt(supervisor, "agent_id"),
        ActionSubject::SupervisorQuestion {
            text: question_words(question),
        },
        session_capability(Some(session), None),
    ))
}

fn pending_escalation_tone(why: &str) -> ActionTone {
    use crate::dispatch::{Why, heading};
    const SUPERVISOR_INTERNAL_WHYS: &[Why] = &[
        Why::Human,
        Why::Completed,
        Why::Idle,
        Why::Mission,
        Why::Report,
        Why::Approved,
        Why::DeliveryFailed,
        Why::NudgeFailed,
        Why::ResumeFailed,
        Why::DiskRecovered,
        Why::MainGreen,
        Why::SourceBack,
        Why::Charter,
        Why::BackgroundJob,
        Why::ObjectiveYielded,
        Why::ObjectiveSolved,
        Why::MainAdvanced,
        Why::FollowUp,
        Why::Drift,
        Why::OperationalAlert,
    ];
    let normalized = why.trim();
    if SUPERVISOR_INTERNAL_WHYS
        .iter()
        .any(|w| heading(*w).eq_ignore_ascii_case(normalized))
    {
        ActionTone::Know
    } else {
        ActionTone::Act
    }
}

fn escalations(sources: &Sources, halted_mission_ids: &BTreeSet<i64>) -> Vec<HomeActionItem> {
    let Some(attention) = sources.attention else {
        return Vec::new();
    };
    [("pending", true), ("told", false)]
        .into_iter()
        .flat_map(|(field, is_pending)| {
            items(attention, field)
                .filter(|esc| !escalation_is_duplicate(esc, sources, halted_mission_ids))
                .map(move |esc| {
                    let why = str_or(esc, "why");
                    let tone = if is_pending {
                        pending_escalation_tone(&why)
                    } else {
                        ActionTone::Know
                    };
                    let session_id = text(esc, "session_id").unwrap_or_default();
                    let agent = text(esc, "agent_id");
                    let session = agent.map(|_| session_id);
                    let cap = match tone {
                        ActionTone::Act => session_capability(session, None),
                        ActionTone::Know => ActionCapability::InfoOnly {},
                    };
                    HomeActionItem::active(
                        format!(
                            "attention:{}:{session_id}",
                            text(esc, "tag").unwrap_or_default()
                        ),
                        tone,
                        int(esc, "since_ms").or_else(|| int(esc, "told_at_ms")),
                        session.map(str::to_string),
                        agent.map(str::to_string),
                        ActionSubject::Escalation {
                            why,
                            line: str_or(esc, "line"),
                            label: str_opt(esc, "label"),
                        },
                        cap,
                    )
                })
        })
        .collect()
}

fn halted(sources: &Sources) -> Vec<HomeActionItem> {
    let Some(board) = sources.board else {
        return Vec::new();
    };
    items(board, "missions")
        .filter(|mission| is_active_mission(mission))
        .filter_map(|mission| {
            let reason = text(mission, "halted")?;
            let id = int(mission, "id")?;
            let halt = &mission["halt"];
            Some(HomeActionItem::active(
                format!("halted:{id}"),
                ActionTone::Act,
                int(halt, "at_ms").or_else(|| int(mission, "updated_at_ms")),
                None,
                None,
                ActionSubject::MissionHalted {
                    mission_id: id,
                    mission_name: mission_name(mission),
                    reason: reason.to_string(),
                    gone: items(halt, "gone")
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                },
                int(halt, "event").map_or_else(
                    || ActionCapability::ReadOnly {
                        command: format!("spawn mission resume --id {id}"),
                    },
                    |halt| ActionCapability::ResumeMission { mission: id, halt },
                ),
            ))
        })
        .collect()
}

fn holds(sources: &Sources) -> Vec<HomeActionItem> {
    let source = sources
        .board
        .filter(|board| board["holds"].is_array())
        .or(sources.attention);
    let Some(source) = source else {
        return Vec::new();
    };
    items(source, "holds")
        .filter_map(|hold| {
            let waiting = items(hold, "waiting").count();
            let expires_ms = int(hold, "expires_ms");
            if waiting == 0 && expires_ms.is_none_or(|at| at - sources.now > HOLD_SOON_MS) {
                return None;
            }
            let src = text(hold, "source")?;
            Some(HomeActionItem::active(
                format!("hold:{}", hold["hold"]),
                ActionTone::Act,
                int(hold, "held_at_ms"),
                None,
                None,
                ActionSubject::SourceHeld {
                    source: src.to_string(),
                    waiting,
                    reason: str_opt(hold, "reason"),
                    expires_ms,
                },
                ActionCapability::ReadOnly {
                    command: format!("spawn mission release --source {src}"),
                },
            ))
        })
        .collect()
}

fn supervisor_judged_stuck(sup: &Value) -> bool {
    match &sup["judgement"]["stuck"] {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(num) => num
            .as_f64()
            .is_none_or(|score| score >= SUPERVISOR_STUCK_LIKELY),
        _ => true,
    }
}

fn supervisor_handling_alert(alert: &Value, sources: &Sources) -> bool {
    let Some(kind) = text(alert, "kind") else {
        return false;
    };
    if SUPERVISOR_NEVER_MASKED.contains(&kind) || !SUPERVISOR_FIRST_ALERT_KINDS.contains(&kind) {
        return false;
    }
    let Some(sup) = row_of(sources.rows, "session_supervisor") else {
        return false;
    };
    if sup["live"] != true
        || matches!(text(&sup["status"], "kind"), Some("ended" | "unreachable"))
        || supervisor_judged_stuck(sup)
    {
        return false;
    }
    let blocked =
        live_alerts_on(sources.alerts, sources.rows, sources.board).any(|open| {
            match text(open, "kind") {
                Some("agent_stuck") => {
                    text(open, "subject") == Some("session_supervisor")
                        && !stale(open, sources.rows)
                }
                Some("judge_down") => true,
                _ => false,
            }
        });
    if blocked {
        return false;
    }
    let Some(fired_at_ms) = int(alert, "fired_at_ms") else {
        return false;
    };
    if sources.now.saturating_sub(fired_at_ms) >= SUPERVISOR_ESCALATION_WINDOW_MS {
        return false;
    }
    if kind == "host_fault_streak" {
        let streak = int(&alert["evidence"], "count")
            .or_else(|| int(&alert["evidence"], "streak"))
            .unwrap_or(0);
        if streak >= SUPERVISOR_HOST_FAULT_STREAK_CAP {
            return false;
        }
    }
    true
}

fn task_recoveries(sources: &Sources) -> (Vec<HomeActionItem>, BTreeSet<i64>) {
    let mut out = Vec::new();
    let mut covered_tasks = BTreeSet::new();
    let Some(board) = sources.board else {
        return (out, covered_tasks);
    };
    for mission in items(board, "missions").filter(|m| is_active_mission(m)) {
        let m_name = mission_name(mission);
        for task in items(mission, "tasks") {
            let Some(task_id) = int(task, "id") else {
                continue;
            };
            if TERMINAL_TASK_STATES.contains(&text(task, "state").unwrap_or_default()) {
                continue;
            }
            let Some(view) = task
                .get("recovery")
                .and_then(|v| serde_json::from_value::<TaskRecoveryView>(v.clone()).ok())
            else {
                continue;
            };
            let bill_count = view.billing_reconciliation.as_ref().map(|b| b.bill_count);
            let total_usd = view
                .billing_reconciliation
                .as_ref()
                .map(|b| b.total_usd.clone());
            let (tone, phase_kind, reason, next_retry_at_ms, command) = match &view.phase {
                RecoveryPhase::ScheduledRetry {
                    next_retry_at_ms,
                    reason,
                    ..
                } => (
                    ActionTone::Know,
                    "scheduled_retry",
                    reason.clone(),
                    Some(*next_retry_at_ms),
                    None,
                ),
                RecoveryPhase::Escalated { reason, .. } => (
                    ActionTone::Act,
                    "escalated",
                    reason.clone(),
                    None,
                    Some(format!(
                        "spawn task restart --id {task_id} --reason 'escalated recovery'"
                    )),
                ),
                RecoveryPhase::ReauthRequired { reason, .. } => (
                    ActionTone::Act,
                    "reauth_required",
                    reason.clone(),
                    None,
                    None,
                ),
                RecoveryPhase::NeedsVerification { reason, .. } => (
                    ActionTone::Act,
                    "needs_verification",
                    reason.clone(),
                    None,
                    Some(format!(
                        "spawn task restart --id {task_id} --reason 'verified side effects'"
                    )),
                ),
                RecoveryPhase::Clear {} if view.billing_reconciliation.is_some() => (
                    ActionTone::Know,
                    "reconcile_billing",
                    view.billing_reconciliation
                        .as_ref()
                        .map_or_else(String::new, |b| b.reason.clone()),
                    None,
                    None,
                ),
                _ => continue,
            };
            covered_tasks.insert(task_id);
            out.push(HomeActionItem::active(
                format!("task_recovery:{task_id}:{phase_kind}"),
                tone,
                view.updated_at_ms.or_else(|| int(task, "updated_at_ms")),
                None,
                str_opt(task, "agent_id"),
                ActionSubject::TaskRecovery {
                    task_id,
                    mission_name: m_name.clone(),
                    handler: view.handler,
                    phase_kind: phase_kind.to_string(),
                    reason,
                    next_retry_at_ms,
                    bill_count,
                    total_usd,
                },
                command.map_or(ActionCapability::InfoOnly {}, |command| {
                    ActionCapability::ReadOnly { command }
                }),
            ));
        }
    }
    (out, covered_tasks)
}

fn alerts(
    sources: &Sources,
    halted_missions: &BTreeSet<String>,
    recovery_covered_tasks: &BTreeSet<i64>,
) -> Vec<HomeActionItem> {
    let waiting = waiting_missions(sources.board);
    let behind = controller_behind_missions(sources);
    let gated_now = running_gate_tasks(sources);
    live_alerts_on(sources.alerts, sources.rows, sources.board)
        .filter_map(|alert| {
            let kind = text(alert, "kind")?;
            let subject = text(alert, "subject").unwrap_or_default();
            if NOISY_ALERTS.contains(&kind)
                || stale(alert, sources.rows)
                || (kind == "mission_halted" && halted_missions.contains(subject))
                || supervisor_handling_alert(alert, sources)
            {
                return None;
            }
            if matches!(kind, "remote_agent_dead_letter" | "model_auth")
                && alert_task_id(alert, subject)
                    .is_some_and(|t| recovery_covered_tasks.contains(&t))
            {
                return None;
            }
            if matches!(kind, "task_revise_stalled" | "task_gate_wait_stalled") {
                let task = alert_task_id(alert, subject);
                let mission = task.and_then(|t| board_task_mission(sources.board, t));
                if mission.is_some_and(|m| waiting.contains(&m))
                    || (kind == "task_gate_wait_stalled"
                        && (mission.is_some_and(|m| behind.contains(&m))
                            || task.is_some_and(|t| gated_now.contains(&t))))
                {
                    return None;
                }
            }
            let evidence = &alert["evidence"];
            let command = str_opt(
                evidence,
                if kind == "owner_request_waiting" {
                    "withdraw"
                } else {
                    "command"
                },
            );
            if command.is_none() && NON_CRITICAL_KNOWN_ALERTS.contains(&kind) {
                return None;
            }
            let subject_row = row_of(sources.rows, subject).filter(|row| row["live"] == true);
            let task = alert_task_id(alert, subject).and_then(|id| board_task(sources.board, id));
            let task_row = task
                .and_then(|t| text(t, "session_id"))
                .and_then(|s| row_of(sources.rows, s))
                .filter(|row| row["live"] == true);
            let nav_row = subject_row.or(task_row);
            let nav_agent = nav_row
                .and_then(|r| text(r, "agent_id"))
                .or_else(|| task_row.and(task).and_then(|t| text(t, "agent_id")))
                .map(str::to_string);
            Some(HomeActionItem::active(
                format!("alert:{}", text(alert, "key").unwrap_or_default()),
                ActionTone::Act,
                int(alert, "fired_at_ms"),
                nav_row.and_then(|r| str_opt(r, "session_id")),
                nav_agent,
                ActionSubject::Alert {
                    alert_key: str_or(alert, "key"),
                    alert_kind: kind.to_string(),
                    subject: subject.to_string(),
                    text: str_or(alert, "text"),
                    verdict: crate::serve::trimmed(&alert["verdict"]).map(str::to_string),
                },
                session_capability(subject_row.map(|_| subject), command),
            ))
        })
        .collect()
}

fn stall_item_task(item: &HomeActionItem) -> Option<i64> {
    match &item.subject {
        ActionSubject::Alert {
            alert_kind,
            subject,
            ..
        } if is_task_stall_alert(alert_kind) => parse_hash_id(subject, "task #"),
        ActionSubject::TaskStall { task, .. } => Some(*task),
        _ => None,
    }
}

fn dedupe_task_stalls(items: Vec<HomeActionItem>) -> Vec<HomeActionItem> {
    let mut seen = BTreeSet::new();
    items
        .into_iter()
        .filter(|item| stall_item_task(item).is_none_or(|task| seen.insert(task)))
        .collect()
}

fn stalled_tasks(sources: &Sources, covered: &BTreeSet<i64>) -> Vec<HomeActionItem> {
    let Some(board) = sources.board else {
        return Vec::new();
    };
    let mut stalls = Vec::new();
    for mission in items(board, "missions").filter(|m| {
        is_active_mission(m)
            && text(m, "halted").is_none()
            && int(&m["paused"], "event_id").is_none()
    }) {
        for task in items(mission, "tasks") {
            let Some(id) = int(task, "id") else {
                continue;
            };
            let state = text(task, "state").unwrap_or_default();
            if covered.contains(&id) || matches!(state, "landed" | "cancelled") {
                continue;
            }
            let remote = &task["remote"];
            let agent_stall = remote
                .get("agent")
                .filter(|j| j.is_object() && matches!(state, "delivered" | "revise"))
                .and_then(|j| job_stall(j, sources.now, false).map(|r| (j, r)));
            let gate_stall = remote
                .get("gate")
                .filter(|j| j.is_object() && matches!(state, "reported" | "accepted"))
                .and_then(|j| job_stall(j, sources.now, true).map(|r| (j, r)));
            let Some((job, reason)) = agent_stall.or(gate_stall) else {
                continue;
            };
            stalls.push(HomeActionItem::active(
                format!("task_stall:{id}"),
                ActionTone::Act,
                stall_since(job),
                None,
                str_opt(task, "agent_id"),
                ActionSubject::TaskStall {
                    task: id,
                    task_state: state.to_string(),
                    job: str_or(job, "job"),
                    job_state: str_or(job, "state"),
                    reason,
                    node: str_opt(job, "node"),
                },
                ActionCapability::ReadOnly {
                    command: format!("spawn task restart --id {id}"),
                },
            ));
        }
    }
    stalls
}

fn options(item: &Value) -> Vec<ChoiceOption> {
    items(item, "options")
        .filter_map(|opt| {
            Some(ChoiceOption {
                id: text(opt, "id")?.to_string(),
                label: str_or(opt, "label"),
                action: text(opt, "action").unwrap_or("keys").to_string(),
                keys: items(opt, "keys")
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                danger: opt["danger"] == true,
            })
        })
        .collect()
}

fn approval(item: &Value) -> Option<HomeActionItem> {
    let id = text(item, "id")?;
    let kind = text(item, "kind").unwrap_or_default();
    let session = text(item, "session_id");
    let label = str_or(item, "label");
    let summary = str_opt(item, "summary");
    let (subject, capability) = match (kind, session) {
        ("mission_halted", _) => {
            let mission = item["resume"]["endpoint"]
                .as_str()
                .and_then(|ep| ep.split('/').nth(3))
                .and_then(|id| id.parse::<i64>().ok())?;
            let halt = int(&item["resume"], "halt")?;
            (
                ActionSubject::MissionHalted {
                    mission_id: mission,
                    mission_name: format!("Mission {mission}"),
                    reason: summary.unwrap_or(label),
                    gone: Vec::new(),
                },
                ActionCapability::ResumeMission { mission, halt },
            )
        }
        ("attention", Some(session)) => (
            ActionSubject::AgentWaiting {
                ask: str_opt(&item["ask"], "what"),
                text: str_opt(&item["ask"], "text"),
                label,
            },
            session_capability(Some(session), None),
        ),
        (_, Some(session)) => (
            ActionSubject::Prompt {
                approval_kind: kind.to_string(),
                label,
                summary,
                excerpt: str_or(item, "excerpt"),
            },
            ActionCapability::Choices {
                approval_id: id.to_string(),
                session_id: session.to_string(),
                options: options(item),
            },
        ),
        _ => return None,
    };
    Some(HomeActionItem::active(
        format!("approval:{id}"),
        ActionTone::Act,
        int(item, "detected_at_ms"),
        session.map(str::to_string),
        str_opt(item, "agent_id"),
        subject,
        capability,
    ))
}

fn resumes(item: &HomeActionItem) -> Option<i64> {
    match (&item.subject, &item.capability) {
        (ActionSubject::MissionHalted { mission_id, .. }, _) => Some(*mission_id),
        (_, ActionCapability::ResumeMission { mission, .. }) => Some(*mission),
        _ => None,
    }
}

fn merge(needs: Vec<HomeActionItem>, approvals: Vec<HomeActionItem>) -> Vec<HomeActionItem> {
    let halted: BTreeSet<i64> = needs.iter().filter_map(resumes).collect();
    let need_sessions: BTreeSet<String> = needs
        .iter()
        .filter_map(|need| need.session_id.clone())
        .collect();
    let prompts: BTreeSet<String> = approvals
        .iter()
        .filter(|item| matches!(item.capability, ActionCapability::Choices { .. }))
        .filter_map(|item| item.session_id.clone())
        .collect();
    let approvals = approvals.into_iter().filter(|item| match &item.capability {
        ActionCapability::ResumeMission { mission, .. } => !halted.contains(mission),
        ActionCapability::InlineText { session_id, .. } => !need_sessions.contains(session_id),
        _ => true,
    });
    let needs = needs.into_iter().filter(|need| {
        resumes(need).is_some()
            || need
                .session_id
                .as_ref()
                .is_none_or(|session| !prompts.contains(session))
    });
    approvals.chain(needs).collect()
}

pub(in crate::serve) fn action_required(sources: &Sources) -> ActionRequiredSummary {
    let mut needs: Vec<HomeActionItem> = question(sources).into_iter().collect();
    let halted_items = halted(sources);
    let halted_ids: BTreeSet<i64> = halted_items.iter().filter_map(resumes).collect();
    needs.extend(escalations(sources, &halted_ids));
    let halted_subjects: BTreeSet<String> = halted_ids
        .iter()
        .map(|id| format!("mission #{id}"))
        .collect();
    needs.extend(halted_items);
    needs.extend(holds(sources));
    let (recovery_items, recovery_covered_tasks) = task_recoveries(sources);
    needs.extend(recovery_items);
    let stall_alerts =
        dedupe_task_stalls(alerts(sources, &halted_subjects, &recovery_covered_tasks));
    let mut covered: BTreeSet<i64> = stall_alerts.iter().filter_map(stall_item_task).collect();
    covered.extend(&recovery_covered_tasks);
    needs.extend(stall_alerts);
    needs.extend(stalled_tasks(sources, &covered));
    let approvals: Vec<HomeActionItem> = sources
        .approvals
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(approval)
        .collect();
    let mut items = merge(needs, approvals);
    items.sort_by_key(|item| (item.tone, item.since_ms.is_none(), item.since_ms));
    let act_count = items
        .iter()
        .filter(|item| item.tone == ActionTone::Act)
        .count();
    ActionRequiredSummary {
        act_count,
        know_count: items.len() - act_count,
        items,
    }
}
