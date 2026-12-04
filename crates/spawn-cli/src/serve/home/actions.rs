//! Home's one action queue ([`super`]'s module docs): what waits for the
//! owner, each thing once, each with the one way it is acted on.
//!
//! The items, from their sources:
//!
//! - the supervisor's question (`/api/attention` `supervisor.question`),
//!   while a Bridge watches the execution that asked it: act, typed to it;
//! - the dispatcher's escalations: not told yet, act (typed to the agent
//!   when there is one); told and unresolved, know (the supervisor has it);
//! - each halted mission: act, resumed from the page when its halt event
//!   is known, else by its command;
//! - each held source with a task waiting behind it, or whose hold expires
//!   within [`HOLD_SOON_MS`]: act, by its command;
//! - each open alert that still applies (not about an ended session, not a
//!   stuck score nothing has confirmed since), of a kind worth acting on
//!   ([`CRITICAL_ALERT_KINDS`]) or naming its command, and never a low-signal
//!   kind ([`NOISY_ALERT_KINDS`]); a kind [`ALL_ALERT_KINDS`] does not list
//!   (one a newer server raises) is shown fail-open: act, never hidden;
//! - each approval of a live pane (`/api/approvals`): a prompt's answers,
//!   a waiting agent's typed reply, or a halted mission's resume.
//!
//! Folded so each thing shows once: a halted mission is its mission row's
//! (the approvals' item for it goes, as does its `mission_halted` alert); a
//! session that shows a prompt is the prompt's (another item about it
//! goes); an approval that only says a session waits goes when another
//! item already names that session.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;

use super::missions::{is_active_mission, mission_name};
use super::{int, items, text};

/// A held source asks for the owner this long before its hold expires.
pub(in crate::serve) const HOLD_SOON_MS: i64 = 30 * 60_000;

/// Alert kinds worth the owner's action on Home even when the alert names
/// no command: outages, stuck or undelivered work, a halted mission, an
/// owner verdict wait, a failed restore drill and a recorded server error.
///
/// `task_revise_stalled` and `task_gate_wait_stalled` (watchdog-1204) join
/// this family: they are owner-actionable factory stalls of a live task in
/// the same class as `task_stalled` — the worker is stuck in revision or a
/// reported task has no gate verdict past the wall-clock budget — and both
/// carry the `spawn task restart --id` command evidence. They are not noisy
/// log-only signals: the measurement on the 2026-12-04 factory run showed
/// real tasks pinned for hours (revise median 23,692 s; gate-wait
/// 108,108 s total), so hiding them would repeat the blind spot the
/// watchdog was built to close.
///
/// `source_main_red` and `host_fault_streak` (red-main blind-spot closure,
/// 2026-12-04) join it for the same reason at the factory level: a source
/// main red on a gate scenario means every candidate verdict is a
/// `host_fault` that is "not a verdict on the work" (69.5 h, 19 consecutive
/// verdicts in the incident), and the streak is the backstop that fires
/// once per mission run at the fixed threshold 5. Neither names a command
/// that clears itself; only an owner (fix the red main / move it green, or
/// investigate the host fault) ends the stall.
pub(in crate::serve) const CRITICAL_ALERT_KINDS: [&str; 17] = [
    "owner_request_waiting",
    "deploy_failed",
    "integrator_down",
    "judge_down",
    "mission_halted",
    "node_lost",
    "agent_stuck",
    "task_stalled",
    "task_revise_stalled",
    "task_gate_wait_stalled",
    "task_undelivered",
    "controller_behind",
    "task_parked",
    // A restore drill that failed: the backups may not restore. No command
    // acts on it; the owner has to look (ADR-003 review port).
    "drill_failed",
    // #448: a redacted server-error/panic episode is an infrastructure
    // failure the owner must see even though it names no command.
    "server_error",
    // Red source main on a gate scenario (mission_source_reds ledger): the
    // factory runs but no candidate can be judged. Fires at the first red
    // reading; clears when main goes green or moves off the red commit.
    "source_main_red",
    // A mission's trailing run of consecutive host_fault verdicts past the
    // fixed threshold (default 5): the uncounted main_red path that hid the
    // 19-verdict / 69.5 h stall. One alert per mission run.
    "host_fault_streak",
];

/// Low-signal alert kinds kept to the alerts log, never on Home.
pub(in crate::serve) const NOISY_ALERT_KINDS: [&str; 7] = [
    "mission_idle",
    "admission_wait",
    "backup_stale",
    "validator_defect",
    "message_not_taken",
    "source_away",
    "guardrail_out_of_range",
];

/// Every alert kind the alert loop raises today, plus `node_lost`, whose
/// raiser was retired but whose open rows are still read. This is the Rust
/// side of `web/test/homeAlerts.test.ts`'s drift contract: a kind added to
/// the alert step must be placed here (always-action, noisy, or
/// command-gated in [`alerts`]) and titled in `web/src/home.ts`.
pub(in crate::serve) const ALL_ALERT_KINDS: [&str; 40] = [
    "admission_wait",
    "agent_stuck",
    "archive_failed",
    "backup_budget",
    "backup_stale",
    "command_failed",
    "controller_behind",
    "core_lines_stale",
    "cost_budget",
    "database_size",
    "deploy_failed",
    "disk_low",
    "drill_failed",
    "gate_base_disagrees",
    "guardrail_out_of_range",
    "host_fault_streak",
    "integrator_down",
    "judge_down",
    "memory_low",
    "message_not_taken",
    "mission_halted",
    "mission_idle",
    "mission_state",
    "model_auth",
    "node_lost",
    "owner_request_waiting",
    "postgres_crash",
    "scenario_red",
    "server_error",
    "source_away",
    "source_main_red",
    "task_gate_wait_stalled",
    "task_parked",
    "task_revise_stalled",
    "task_stalled",
    "task_state",
    "task_undelivered",
    "tmpfs_high",
    "unverified_landings",
    "validator_defect",
];

/// Whether the owner acts on an item, or only knows of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum ActionTone {
    Act,
    Know,
}

/// What an item is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum ActionSubject {
    /// The supervisor asks the owner: its `HUMAN:` line, else its reply's
    /// last paragraph.
    SupervisorQuestion { text: Option<String> },
    /// A dispatcher escalation: its digest heading (`stalled`, ...), its
    /// line, and what the agent is doing (serve/labels.rs).
    Escalation {
        why: String,
        line: String,
        label: Option<String>,
    },
    /// A halted mission.
    MissionHalted {
        mission_id: i64,
        mission_name: String,
        reason: String,
        gone: Vec<String>,
    },
    /// An owner's hold on a mission source.
    SourceHeld {
        source: String,
        waiting: usize,
        reason: Option<String>,
        expires_ms: Option<i64>,
    },
    /// An open alert.
    Alert {
        alert_key: String,
        alert_kind: String,
        subject: String,
        text: String,
        /// The owner's verdict when this alert was already judged
        /// (`right`/`false`/`stale`/`duplicate`). Absent (or blank) means
        /// still judgeable. Skipped in the JSON when `None` so the
        /// home-answer parity fixture stays byte-stable (R2 P1-5).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdict: Option<String>,
    },
    /// A prompt on a live pane, with answers.
    Prompt {
        approval_kind: String,
        label: String,
        summary: Option<String>,
        excerpt: String,
    },
    /// An agent waits on its owner with no prompt to press: what for
    /// (`permission`, `question`, `end_stalled`), and its question.
    AgentWaiting {
        ask: Option<String>,
        text: Option<String>,
        label: String,
    },
}

/// One answer of a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct ChoiceOption {
    pub(in crate::serve) id: String,
    pub(in crate::serve) label: String,
    /// `allow`, `allow_always`, `deny` or `keys`.
    pub(in crate::serve) action: String,
    pub(in crate::serve) keys: Vec<String>,
    pub(in crate::serve) danger: bool,
}

/// How an item is acted on from the page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum ActionCapability {
    /// Press one of the prompt's answers (`POST
    /// /api/approvals/<session_id>/act` with `approval_id`).
    Choices {
        approval_id: String,
        session_id: String,
        options: Vec<ChoiceOption>,
    },
    /// Type a reply to the session; `command` acts on it from a shell too.
    InlineText {
        session_id: String,
        command: Option<String>,
    },
    /// Resume the mission from its halt (`POST /api/missions/<id>/resume`).
    ResumeMission { mission: i64, halt: i64 },
    /// Nothing to press here: the command that acts on it.
    ReadOnly { command: String },
    /// Nothing to act on from the page.
    InfoOnly,
}

/// One item of the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeActionItem {
    /// Unique in the queue, stable across reads.
    pub(in crate::serve) key: String,
    pub(in crate::serve) tone: ActionTone,
    pub(in crate::serve) since_ms: Option<i64>,
    /// The session whose page answers it.
    pub(in crate::serve) session_id: Option<String>,
    pub(in crate::serve) agent_id: Option<String>,
    pub(in crate::serve) subject: ActionSubject,
    pub(in crate::serve) capability: ActionCapability,
}

/// `action_required`: acts first, then knows; the oldest first within.
#[derive(Debug, Serialize)]
pub(in crate::serve) struct ActionRequiredSummary {
    pub(in crate::serve) act_count: usize,
    pub(in crate::serve) know_count: usize,
    pub(in crate::serve) items: Vec<HomeActionItem>,
}

/// What the queue is made of (each source null when it was not read).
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

/// An `agent_stuck` alert about a session that ended: nothing is left to
/// act on.
fn moot(alert: &Value, rows: &[Value]) -> bool {
    text(alert, "kind") == Some("agent_stuck")
        && text(alert, "subject")
            .and_then(|session| row_of(rows, session))
            .is_some_and(|row| row["live"] != true)
}

/// An `agent_stuck` alert whose live session was judged again after it
/// fired with no stuck score: nothing has confirmed it since.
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

/// The open alerts that still apply.
pub(in crate::serve) fn live_alerts<'a>(
    alerts: Option<&'a Value>,
    rows: &'a [Value],
) -> impl Iterator<Item = &'a Value> {
    alerts
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(move |alert| text(alert, "state") == Some("open") && !moot(alert, rows))
}

/// The item for a session to act on, else nothing to press here.
fn session_capability(session: Option<&str>, command: Option<String>) -> ActionCapability {
    match (session, command) {
        (Some(session), command) => ActionCapability::InlineText {
            session_id: session.to_string(),
            command,
        },
        (None, Some(command)) => ActionCapability::ReadOnly { command },
        (None, None) => ActionCapability::InfoOnly,
    }
}

/// The supervisor's question, while a Bridge watches the execution that
/// asked it.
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
    let human = question["human"]["text"]
        .as_str()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let reply = text(question, "text").and_then(|reply| {
        reply
            .split("\n\n")
            .map(str::trim)
            .filter(|paragraph| !paragraph.is_empty())
            .last()
    });
    Some(HomeActionItem {
        key: "question".to_string(),
        tone: ActionTone::Act,
        since_ms: int(question, "asked_at_ms"),
        session_id: Some(session.to_string()),
        agent_id: text(supervisor, "agent_id").map(str::to_string),
        subject: ActionSubject::SupervisorQuestion {
            text: human.or(reply).map(str::to_string),
        },
        capability: session_capability(Some(session), None),
    })
}

/// The dispatcher's escalations: pending ones to act on, told ones to know.
fn escalations(sources: &Sources) -> Vec<HomeActionItem> {
    let Some(attention) = sources.attention else {
        return Vec::new();
    };
    let item = |escalation: &Value, tone: ActionTone| {
        let session_id = text(escalation, "session_id").unwrap_or_default();
        let agent = text(escalation, "agent_id");
        // `host` and `missions` name no agent's session.
        let session = agent.map(|_| session_id);
        HomeActionItem {
            key: format!(
                "attention:{}:{session_id}",
                text(escalation, "tag").unwrap_or_default()
            ),
            tone,
            since_ms: int(escalation, "since_ms").or_else(|| int(escalation, "told_at_ms")),
            session_id: session.map(str::to_string),
            agent_id: agent.map(str::to_string),
            subject: ActionSubject::Escalation {
                why: text(escalation, "why").unwrap_or_default().to_string(),
                line: text(escalation, "line").unwrap_or_default().to_string(),
                label: text(escalation, "label").map(str::to_string),
            },
            capability: match tone {
                ActionTone::Act => session_capability(session, None),
                ActionTone::Know => ActionCapability::InfoOnly,
            },
        }
    };
    items(attention, "pending")
        .map(|escalation| item(escalation, ActionTone::Act))
        .chain(items(attention, "told").map(|escalation| item(escalation, ActionTone::Know)))
        .collect()
}

/// Each halted mission of the board.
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
            let event = int(halt, "event");
            Some(HomeActionItem {
                key: format!("halted:{id}"),
                tone: ActionTone::Act,
                since_ms: int(halt, "at_ms").or_else(|| int(mission, "updated_at_ms")),
                session_id: None,
                agent_id: None,
                subject: ActionSubject::MissionHalted {
                    mission_id: id,
                    mission_name: mission_name(mission),
                    reason: reason.to_string(),
                    gone: items(halt, "gone")
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                },
                capability: event.map_or_else(
                    || ActionCapability::ReadOnly {
                        command: format!("spawn mission resume --id {id}"),
                    },
                    |halt| ActionCapability::ResumeMission { mission: id, halt },
                ),
            })
        })
        .collect()
}

/// Each held source with work waiting behind it, or about to expire.
fn holds(sources: &Sources) -> Vec<HomeActionItem> {
    let holds = sources
        .board
        .filter(|board| board["holds"].is_array())
        .or(sources.attention)
        .map(|source| items(source, "holds").collect::<Vec<_>>())
        .unwrap_or_default();
    holds
        .into_iter()
        .filter_map(|hold| {
            let waiting = items(hold, "waiting").count();
            let expires_ms = int(hold, "expires_ms");
            let soon = expires_ms.is_some_and(|at| at - sources.now <= HOLD_SOON_MS);
            if !soon && waiting == 0 {
                return None;
            }
            let source = text(hold, "source")?;
            Some(HomeActionItem {
                key: format!("hold:{}", hold["hold"]),
                tone: ActionTone::Act,
                since_ms: int(hold, "held_at_ms"),
                session_id: None,
                agent_id: None,
                subject: ActionSubject::SourceHeld {
                    source: source.to_string(),
                    waiting,
                    reason: text(hold, "reason").map(str::to_string),
                    expires_ms,
                },
                capability: ActionCapability::ReadOnly {
                    command: format!("spawn mission release --source {source}"),
                },
            })
        })
        .collect()
}

/// The open alerts worth acting on.
fn alerts(sources: &Sources, halted_missions: &BTreeSet<String>) -> Vec<HomeActionItem> {
    live_alerts(sources.alerts, sources.rows)
        .filter_map(|alert| {
            let kind = text(alert, "kind")?;
            let subject = text(alert, "subject").unwrap_or_default();
            if NOISY_ALERT_KINDS.contains(&kind)
                || stale(alert, sources.rows)
                || (kind == "mission_halted" && halted_missions.contains(subject))
            {
                return None;
            }
            let evidence = &alert["evidence"];
            let command = if kind == "owner_request_waiting" {
                text(evidence, "withdraw")
            } else {
                text(evidence, "command")
            }
            .map(str::to_string);
            // Always-action kinds need no command. Every other KNOWN kind
            // reaches Home only when it names the command that acts on it
            // (the command-gated placement). A kind outside
            // [`ALL_ALERT_KINDS`] is one a newer server raises: show it
            // fail-open as an action item instead of hiding an alert the
            // owner may need (the web contract pins the known universe;
            // the web title map falls back to the humanized kind).
            let known_kind = ALL_ALERT_KINDS.contains(&kind);
            if !CRITICAL_ALERT_KINDS.contains(&kind) && command.is_none() && known_kind {
                return None;
            }
            let row = row_of(sources.rows, subject);
            let session = row.map(|_| subject);
            Some(HomeActionItem {
                key: format!("alert:{}", text(alert, "key").unwrap_or_default()),
                tone: ActionTone::Act,
                since_ms: int(alert, "fired_at_ms"),
                session_id: session.map(str::to_string),
                agent_id: row
                    .and_then(|row| text(row, "agent_id"))
                    .map(str::to_string),
                subject: ActionSubject::Alert {
                    alert_key: text(alert, "key").unwrap_or_default().to_string(),
                    alert_kind: kind.to_string(),
                    subject: subject.to_string(),
                    text: text(alert, "text").unwrap_or_default().to_string(),
                    // R2 P1-5: carry the owner's verdict to the web triage
                    // layer; a whitespace-only value is no verdict.
                    verdict: text(alert, "verdict")
                        .filter(|value| !value.trim().is_empty())
                        .map(str::to_string),
                },
                capability: session_capability(session, command),
            })
        })
        .collect()
}

fn options(item: &Value) -> Vec<ChoiceOption> {
    items(item, "options")
        .filter_map(|option| {
            Some(ChoiceOption {
                id: text(option, "id")?.to_string(),
                label: text(option, "label").unwrap_or_default().to_string(),
                action: text(option, "action").unwrap_or("keys").to_string(),
                keys: items(option, "keys")
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                danger: option["danger"] == true,
            })
        })
        .collect()
}

/// One approval as an item.
fn approval(item: &Value) -> Option<HomeActionItem> {
    let id = text(item, "id")?;
    let kind = text(item, "kind").unwrap_or_default();
    let session = text(item, "session_id");
    let label = text(item, "label").unwrap_or_default().to_string();
    let summary = text(item, "summary").map(str::to_string);
    let (subject, capability) = match (kind, session) {
        ("mission_halted", _) => {
            let mission = item["resume"]["endpoint"]
                .as_str()
                .and_then(|endpoint| endpoint.split('/').nth(3))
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
                ask: text(&item["ask"], "what").map(str::to_string),
                text: text(&item["ask"], "text").map(str::to_string),
                label,
            },
            session_capability(Some(session), None),
        ),
        (_, Some(session)) => (
            ActionSubject::Prompt {
                approval_kind: kind.to_string(),
                label,
                summary,
                excerpt: text(item, "excerpt").unwrap_or_default().to_string(),
            },
            ActionCapability::Choices {
                approval_id: id.to_string(),
                session_id: session.to_string(),
                options: options(item),
            },
        ),
        _ => return None,
    };
    Some(HomeActionItem {
        key: format!("approval:{id}"),
        tone: ActionTone::Act,
        since_ms: int(item, "detected_at_ms"),
        session_id: session.map(str::to_string),
        agent_id: text(item, "agent_id").map(str::to_string),
        subject,
        capability,
    })
}

/// The mission an item resumes, if it does.
fn resumes(item: &HomeActionItem) -> Option<i64> {
    match (&item.subject, &item.capability) {
        (ActionSubject::MissionHalted { mission_id, .. }, _) => Some(*mission_id),
        (_, ActionCapability::ResumeMission { mission, .. }) => Some(*mission),
        _ => None,
    }
}

/// The approvals folded into the needs ([module docs](self)).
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

/// `action_required`.
pub(in crate::serve) fn action_required(sources: &Sources) -> ActionRequiredSummary {
    let mut needs: Vec<HomeActionItem> = question(sources).into_iter().collect();
    needs.extend(escalations(sources));
    let halted_items = halted(sources);
    let halted_subjects: BTreeSet<String> = halted_items
        .iter()
        .filter_map(resumes)
        .map(|id| format!("mission #{id}"))
        .collect();
    needs.extend(halted_items);
    needs.extend(holds(sources));
    needs.extend(alerts(sources, &halted_subjects));
    let approvals: Vec<HomeActionItem> = sources
        .approvals
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(approval)
        .collect();
    let mut items = merge(needs, approvals);
    // Acts first, then the oldest first; the order above for the rest.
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
