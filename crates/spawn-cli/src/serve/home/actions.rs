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
pub(in crate::serve) const SUPERVISOR_ESCALATION_WINDOW_MS: i64 = 4 * 60 * 60_000;
pub(in crate::serve) const SUPERVISOR_HOST_FAULT_STREAK_CAP: i64 = 10;
const TERMINAL_TASK_STATES: [&str; 3] = ["cancelled", "accepted", "landed"];

pub(super) const OUTAGE_ALERT_KINDS: [&str; 5] = [
    "deploy_failed",
    "integrator_down",
    "judge_down",
    "postgres_crash",
    "rewrite_refused",
];
const INFO_ONLY_ALERT_KINDS: [&str; 3] = ["mission_idle", "admission_wait", "unverified_landings"];
const AUTO_HANDLED_EXTRA_OPS_KINDS: [&str; 7] = [
    "disk_low",
    "source_away",
    "backup_stale",
    "message_not_taken",
    "guardrail_out_of_range",
    "core_lines_stale",
    "agy_version_untested",
];
const OPS_RESIDENT_ALERT_KINDS: [&str; 12] = [
    "graft_unhealthy",
    "disk_low",
    "memory_low",
    "tmpfs_high",
    "load_high",
    "backup_stale",
    "archive_failed",
    "drill_failed",
    "database_size",
    "gate_toolchain_unhealthy",
    "node_lost",
    "agy_version_untested",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum OpsHandler {
    Supervisor,
    OpsResident,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AlertDisposition {
    Ignore {},
    Outage {},
    AutoHandling { handler: OpsHandler },
    EscalateToHealth {},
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

fn is_executable_decision(capability: &ActionCapability) -> bool {
    match capability {
        ActionCapability::Choices { options, .. } => options.len() >= 2,
        ActionCapability::InlineText { .. } | ActionCapability::ResumeMission { .. } => true,
        ActionCapability::ReadOnly { .. } | ActionCapability::InfoOnly {} => false,
    }
}

impl HomeActionItem {
    fn active(
        key: String,
        since_ms: Option<i64>,
        session_id: Option<String>,
        agent_id: Option<String>,
        subject: ActionSubject,
        capability: ActionCapability,
    ) -> Self {
        Self {
            key,
            tone: if is_executable_decision(&capability) {
                ActionTone::Act
            } else {
                ActionTone::Know
            },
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

fn escalation_is_duplicate(escalation: &Value, sources: &Sources) -> bool {
    use crate::dispatch::{Why, heading};

    let tag = text(escalation, "tag").unwrap_or_default();
    // Host digests are work for the supervisor, including their recovery messages.
    let why = text(escalation, "why").unwrap_or_default();
    [
        Why::OperationalAlert,
        Why::Disk,
        Why::DiskRecovered,
        Why::GateRoom,
        Why::GateHostFault,
        Why::GateBaseDisagrees,
        Why::MainRed,
        Why::MainGreen,
        Why::SourceAway,
        Why::SourceBack,
        Why::DrainExpired,
    ]
    .into_iter()
    .any(|w| heading(w) == why)
        || tag.split_whitespace().any(|p| p.starts_with("op-alert-"))
        || stall_prefix_id(tag, "stall-mission-")
            .and_then(|id| board_mission(sources.board, id))
            .is_some()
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

fn moot(alert: &Value, board: Option<&Value>) -> bool {
    let kind = text(alert, "kind");
    let subject = text(alert, "subject").unwrap_or_default();
    if matches!(
        kind,
        Some("agent_stuck" | "task_stalled" | "task_revise_stalled" | "task_gate_wait_stalled")
    ) {
        return true;
    }
    if kind == Some("mission_halted")
        && alert_mission_id(alert, subject)
            .and_then(|id| board_mission(board, id))
            .is_some()
    {
        // The board owns the halt (including a subsequent pause or close).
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

pub(super) fn live_alerts<'a>(sources: &'a Sources) -> impl Iterator<Item = &'a Value> {
    sources
        .alerts
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(move |alert| text(alert, "state") == Some("open") && !moot(alert, sources.board))
}

fn inline_text(session: &str) -> ActionCapability {
    ActionCapability::InlineText {
        session_id: session.to_string(),
        command: None,
    }
}

fn live_row<'a>(rows: &'a [Value], session: &str) -> Option<&'a Value> {
    row_of(rows, session).filter(|r| r["live"] == true)
}

fn question(sources: &Sources) -> Option<HomeActionItem> {
    let supervisor = &sources.attention?["supervisor"];
    let question = &supervisor["question"];
    if !question.is_object() {
        return None;
    }
    let session = text(supervisor, "session_id")?;
    let execution = text(supervisor, "execution_id")?;
    let watched = live_row(sources.rows, session)
        .is_some_and(|row| row["watched"] == true && text(row, "execution_id") == Some(execution));
    if !watched {
        return None;
    }
    Some(HomeActionItem::active(
        "question".to_string(),
        int(question, "asked_at_ms"),
        Some(session.to_string()),
        str_opt(supervisor, "agent_id"),
        ActionSubject::SupervisorQuestion {
            text: question_words(question),
        },
        inline_text(session),
    ))
}

fn supervisor_internal(why: &str) -> bool {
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
        Why::Charter,
        Why::BackgroundJob,
        Why::ObjectiveYielded,
        Why::ObjectiveSolved,
        Why::MainAdvanced,
        Why::FollowUp,
        Why::Drift,
    ];
    let normalized = why.trim();
    SUPERVISOR_INTERNAL_WHYS
        .iter()
        .any(|w| heading(*w).eq_ignore_ascii_case(normalized))
}

fn escalations(sources: &Sources) -> Vec<HomeActionItem> {
    let Some(attention) = sources.attention else {
        return Vec::new();
    };
    [("pending", true), ("told", false)]
        .into_iter()
        .flat_map(|(field, is_pending)| {
            items(attention, field)
                .filter(|esc| !escalation_is_duplicate(esc, sources))
                .map(move |esc| {
                    let why = str_or(esc, "why");
                    let session_id = text(esc, "session_id").unwrap_or_default();
                    let agent = text(esc, "agent_id");
                    let session = agent.and(text(esc, "session_id"));
                    let cap = session
                        .filter(|id| {
                            is_pending
                                && !supervisor_internal(&why)
                                && live_row(sources.rows, id).is_some()
                        })
                        .map_or(ActionCapability::InfoOnly {}, inline_text);
                    HomeActionItem::active(
                        format!(
                            "attention:{}:{session_id}",
                            text(esc, "tag").unwrap_or_default()
                        ),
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
        .filter(|mission| super::can_decide_halt(mission))
        .filter_map(|mission| {
            let reason = text(mission, "halted")?;
            let id = int(mission, "id")?;
            let halt = &mission["halt"];
            Some(HomeActionItem::active(
                format!("halted:{id}"),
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
            let (phase_kind, reason, next_retry_at_ms, command) = match &view.phase {
                RecoveryPhase::ScheduledRetry {
                    next_retry_at_ms,
                    reason,
                    ..
                } => (
                    "scheduled_retry",
                    reason.clone(),
                    Some(*next_retry_at_ms),
                    None,
                ),
                RecoveryPhase::Escalated { reason, .. } => (
                    "escalated",
                    reason.clone(),
                    None,
                    Some(format!(
                        "spawn task restart --id {task_id} --reason 'escalated recovery'"
                    )),
                ),
                RecoveryPhase::ReauthRequired { reason, .. } => {
                    ("reauth_required", reason.clone(), None, None)
                }
                RecoveryPhase::NeedsVerification { reason, .. } => (
                    "needs_verification",
                    reason.clone(),
                    None,
                    Some(format!(
                        "spawn task restart --id {task_id} --reason 'verified side effects'"
                    )),
                ),
                RecoveryPhase::Clear {} if view.billing_reconciliation.is_some() => (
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

fn is_auto_ops_kind(kind: &str) -> bool {
    crate::dispatch::digest::SUPERVISOR_FIRST_ALERT_KINDS.contains(&kind)
        || AUTO_HANDLED_EXTRA_OPS_KINDS.contains(&kind)
}

fn session_healthy_for_ops(rows: &[Value], session_id: &str) -> bool {
    row_of(rows, session_id).is_some_and(|row| {
        row["live"] == true
            && !matches!(text(&row["status"], "kind"), Some("ended" | "unreachable"))
    })
}

fn automation_can_handle_alert(
    alert: &Value,
    sources: &Sources,
    escalated_ids: &BTreeSet<i64>,
) -> Option<OpsHandler> {
    let kind = text(alert, "kind")?;
    if !is_auto_ops_kind(kind) {
        return None;
    }
    if int(alert, "fired_event_id").is_some_and(|id| escalated_ids.contains(&id)) {
        return None;
    }
    if !session_healthy_for_ops(sources.rows, crate::supervise::SUPERVISOR_SESSION) {
        return None;
    }
    if live_alerts(sources).any(|open| text(open, "kind") == Some("judge_down")) {
        return None;
    }
    let fired_at_ms = int(alert, "fired_at_ms")?;
    if sources.now.saturating_sub(fired_at_ms) >= SUPERVISOR_ESCALATION_WINDOW_MS {
        return None;
    }
    if kind == "host_fault_streak" {
        let streak = int(&alert["evidence"], "count")
            .or_else(|| int(&alert["evidence"], "streak"))
            .unwrap_or(0);
        if streak >= SUPERVISOR_HOST_FAULT_STREAK_CAP {
            return None;
        }
    }
    let handler = if OPS_RESIDENT_ALERT_KINDS.contains(&kind)
        && session_healthy_for_ops(sources.rows, "session_resident_ops")
    {
        OpsHandler::OpsResident
    } else {
        OpsHandler::Supervisor
    };
    Some(handler)
}

pub(super) fn classify_alert(
    alert: &Value,
    sources: &Sources,
    escalated_ids: &BTreeSet<i64>,
) -> AlertDisposition {
    let Some(kind) = text(alert, "kind") else {
        return AlertDisposition::EscalateToHealth {};
    };
    if INFO_ONLY_ALERT_KINDS.contains(&kind) {
        return AlertDisposition::Ignore {};
    }
    if OUTAGE_ALERT_KINDS.contains(&kind) {
        return AlertDisposition::Outage {};
    }
    if let Some(handler) = automation_can_handle_alert(alert, sources, escalated_ids) {
        return AlertDisposition::AutoHandling { handler };
    }
    AlertDisposition::EscalateToHealth {}
}

// A session named by an alert is the affected resource, never authority to ask
// the owner. Bind a supervisor decision to one still-open firing and execution.
fn ops_decision_entries(sources: &Sources) -> Vec<(i64, HomeActionItem)> {
    use crate::supervise::SUPERVISOR_SESSION;
    let Some(sup) = sources.attention.map(|a| &a["supervisor"]) else {
        return Vec::new();
    };
    let Some(row) = live_row(sources.rows, SUPERVISOR_SESSION) else {
        return Vec::new();
    };
    if text(sup, "session_id") != Some(SUPERVISOR_SESSION)
        || row["watched"] != true
        || text(row, "execution_id").is_none()
        || row["execution_id"] != sup["execution_id"]
    {
        return Vec::new();
    }
    let mut seen = BTreeSet::new();
    items(sup, "for_owner")
        .filter(|note| note["current"] == true && note["settled"] == false)
        .filter_map(|note| {
            let (id, decision) = text(note, "text")?.strip_prefix("[ops:")?.split_once(']')?;
            let id = id.parse::<i64>().ok().filter(|id| *id > 0)?;
            let at = int(note, "at_ms")?;
            let alert = live_alerts(sources).find(|a| int(a, "fired_event_id") == Some(id))?;
            let decision = decision.trim();
            if decision.is_empty() || at < int(alert, "fired_at_ms")? || !seen.insert(id) {
                return None;
            }
            Some((
                id,
                HomeActionItem::active(
                    format!("ops-decision:{id}"),
                    Some(at),
                    Some(SUPERVISOR_SESSION.to_string()),
                    str_opt(row, "agent_id"),
                    ActionSubject::Alert {
                        alert_key: str_or(alert, "key"),
                        alert_kind: str_or(alert, "kind"),
                        subject: str_or(alert, "subject"),
                        text: decision.to_string(),
                        verdict: crate::serve::trimmed(&alert["verdict"]).map(str::to_string),
                    },
                    inline_text(SUPERVISOR_SESSION),
                ),
            ))
        })
        .collect()
}

pub(super) fn escalated_ops_event_ids(sources: &Sources) -> BTreeSet<i64> {
    ops_decision_entries(sources)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn ops_decisions(sources: &Sources) -> Vec<HomeActionItem> {
    ops_decision_entries(sources)
        .into_iter()
        .map(|(_, item)| item)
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
            inline_text(session),
        ),
        (_, Some(session)) => (
            ActionSubject::Prompt {
                approval_kind: kind.to_string(),
                label,
                summary,
                excerpt: str_or(item, "excerpt"),
            },
            {
                let options = options(item);
                if options.len() < 2 {
                    inline_text(session)
                } else {
                    ActionCapability::Choices {
                        approval_id: id.to_string(),
                        session_id: session.to_string(),
                        options,
                    }
                }
            },
        ),
        _ => return None,
    };
    Some(HomeActionItem::active(
        format!("approval:{id}"),
        int(item, "detected_at_ms"),
        session.map(str::to_string),
        str_opt(item, "agent_id"),
        subject,
        capability,
    ))
}

fn merge(needs: Vec<HomeActionItem>, approvals: Vec<HomeActionItem>) -> Vec<HomeActionItem> {
    let need_sessions: BTreeSet<String> = needs
        .iter()
        .filter(|need| need.tone == ActionTone::Act)
        .filter_map(|need| need.session_id.clone())
        .collect();
    let prompts: BTreeSet<String> = approvals
        .iter()
        .filter(|item| matches!(item.capability, ActionCapability::Choices { .. }))
        .filter_map(|item| item.session_id.clone())
        .collect();
    let approvals = approvals.into_iter().filter(|item| match &item.capability {
        ActionCapability::InlineText { session_id, .. } => !need_sessions.contains(session_id),
        _ => true,
    });
    let needs = needs.into_iter().filter(|need| {
        need.session_id
            .as_ref()
            .is_none_or(|session| !prompts.contains(session))
    });
    approvals.chain(needs).collect()
}

pub(in crate::serve) fn action_required(sources: &Sources) -> ActionRequiredSummary {
    let mut needs: Vec<HomeActionItem> = question(sources).into_iter().collect();
    needs.extend(escalations(sources));
    needs.extend(halted(sources));
    needs.extend(holds(sources));
    let (recovery_items, covered) = task_recoveries(sources);
    needs.extend(recovery_items);
    needs.extend(ops_decisions(sources));
    needs.extend(stalled_tasks(sources, &covered));
    let approvals: Vec<HomeActionItem> = sources
        .approvals
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        // Home and approvals share the same board. Only use the approvals
        // fallback if Home failed to load the board and approvals retried it.
        .filter(|item| sources.board.is_none() || item["kind"] != "mission_halted")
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
