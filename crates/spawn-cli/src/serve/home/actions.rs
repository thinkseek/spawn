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
//! - each open task whose remote job cannot move it, read from the ledger
//!   (`/api/missions` task `remote`, `spawn_remote_jobs` through
//!   `spawn_task_remote_job`): the canonical agent job is a dead letter with
//!   no successor, its lease or retry deadline passed undecided, or the
//!   task's gate job died — act, by `spawn task restart`;
//! - each approval of a live pane (`/api/approvals`): a prompt's answers,
//!   a waiting agent's typed reply, or a halted mission's resume.
//!
//! A live supervisor keeps [`SUPERVISOR_FIRST_ALERT_KINDS`] off Home (it is
//! working them), but never a task stall: being online is not evidence the
//! work moves (#729), so those alerts and the ledger's own stalls stay.
//!
//! Folded so each thing shows once: a halted mission is its mission row's
//! (the approvals' item for it goes, as does its `mission_halted` alert); a
//! session that shows a prompt is the prompt's (another item about it
//! goes); an approval that only says a session waits goes when another
//! item already names that session; and one task's stalled work is one
//! action, whether the alert fold, the ledger or both say it.

use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;
use spawn_core::task_recovery::{HandlerKind, RecoveryPhase, TaskRecoveryView};
use spawn_postgres::{TriageMark, TriageMarks};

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
pub(in crate::serve) const CRITICAL_ALERT_KINDS: [&str; 18] = [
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
    // The loop host's 15-minute load over its share of the cores: on
    // 2026-12-10 it sat at 96% for 23 hours and nothing on Home said so.
    // The ops resident is woken on the alert; this is the owner's own view.
    "load_high",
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
pub(in crate::serve) const ALL_ALERT_KINDS: [&str; 47] = [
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
    "feature_map_sync_stuck",
    "frontier_planner_stuck",
    "gate_base_disagrees",
    "guardrail_out_of_range",
    "host_fault_streak",
    "integrator_down",
    "judge_down",
    "load_high",
    "memory_low",
    "message_not_taken",
    "mission_halted",
    "mission_idle",
    "mission_state",
    "model_auth",
    "node_lost",
    "owner_request_waiting",
    "postgres_crash",
    "remote_agent_dead_letter",
    "remote_agent_unreported",
    "remote_queue_admission_blocked",
    "rewrite_refused",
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

/// Operational alert kinds routed to `agent_supervisor` first while the
/// supervisor and JEV are healthy and within the escalation window/cap.
pub(in crate::serve) const SUPERVISOR_FIRST_ALERT_KINDS: [&str; 11] =
    crate::dispatch::digest::SUPERVISOR_FIRST_ALERT_KINDS;

/// Maximum duration (4 h) an operational alert stays with `agent_supervisor`
/// before escalating back to Home.
pub(in crate::serve) const SUPERVISOR_ESCALATION_WINDOW_MS: i64 = 4 * 60 * 60_000;

/// Host-fault streak count at or above which `host_fault_streak` escalates
/// back to Home even inside [`SUPERVISOR_ESCALATION_WINDOW_MS`].
pub(in crate::serve) const SUPERVISOR_HOST_FAULT_STREAK_CAP: i64 = 10;

/// Task stalls that stay on Home even while the supervisor is online. A live
/// supervisor may be working one of them, but "someone is online" is not
/// evidence the work moves (#729): a task whose job is dead-lettered, whose
/// rework or gate wait ran out, or which nobody ever delivered still needs
/// the owner's decision visible with its recovery command. The rest of
/// [`SUPERVISOR_FIRST_ALERT_KINDS`] (a red main, a host-fault streak, a
/// landing behind a deploy) is the supervisor's to work without the owner.
const SUPERVISOR_NEVER_MASKS_ALERT_KINDS: [&str; 6] = [
    "task_stalled",
    "task_revise_stalled",
    "task_gate_wait_stalled",
    "task_undelivered",
    "remote_agent_dead_letter",
    "remote_agent_unreported",
];

/// Alerts about one task's stalled work: folded to one Home item per task,
/// so a task's dead letter and its refused report do not count twice.
const TASK_STALL_ALERT_KINDS: [&str; 7] = [
    "task_stalled",
    "task_revise_stalled",
    "task_gate_wait_stalled",
    "task_undelivered",
    "remote_agent_dead_letter",
    "remote_agent_unreported",
    "remote_queue_admission_blocked",
];

/// JEV `stuck` probability at or above which `session_supervisor` is treated
/// as stuck (matches `alerts::stuck::LIKELY` and `observe::classify::LIKELY`).
const SUPERVISOR_STUCK_LIKELY: f64 = 0.5;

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
    /// A task whose remote job will not move it: the ledger says its
    /// canonical agent job is dead-lettered with no successor, its lease or
    /// retry deadline passed undecided, or its gate job died. Read from the
    /// job and task state, never from the presence of an alert, so a task
    /// whose alert was routed to the supervisor (or cleared when a later
    /// attempt was expected) still shows here with its recovery command.
    TaskStall {
        task: i64,
        task_state: String,
        job: String,
        job_state: String,
        reason: String,
        /// The node that held the job, when the ledger names one: who was
        /// working on it when it stopped.
        node: Option<String>,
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
    /// Automatic recovery / failover / escalation / billing reconciliation
    /// state for a task (#735): makes clear on Home who handles it next, when
    /// it retries, and which cases need a human decision.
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
    InfoOnly {},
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
    /// Its bucket by the owner's triage ([`apply_triage`]).
    pub(in crate::serve) attention: AttentionBucket,
}

/// An item's attention bucket (#620), the server's one verdict: no page
/// derives it from its own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum AttentionBucket {
    /// In the queue.
    Active {},
    /// Snoozed by the owner until `wake_at_ms` (the database's clock).
    Snoozed { wake_at_ms: i64 },
    /// Settled by the owner at `settled_at_ms`.
    Settled { settled_at_ms: i64 },
}

/// The bucket of an item whose source event is from `since_ms` under the
/// owner's `mark`, at `now_ms`: active when unmarked, when its event is
/// newer than the mark (a new approval, failure or message wakes it), or
/// when its snooze has passed; else settled or snoozed as marked.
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

/// Put each item of `summary` in its bucket by `marks`, and count only the
/// active ones: a settled or snoozed item asks nothing of the owner.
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

/// Find a task `id` across every mission of the board page
/// (`/api/missions?summary=1` answers the newest missions with their tasks).
fn board_task(board: Option<&Value>, task_id: i64) -> Option<&Value> {
    items(board?, "missions")
        .find_map(|mission| items(mission, "tasks").find(|task| int(task, "id") == Some(task_id)))
}

/// Terminal task states after which a stall escalation about the task is a
/// stale duplicate of the board's own outcome.
const TERMINAL_TASK_STATES: [&str; 3] = ["cancelled", "accepted", "landed"];

/// Extract the mission id from a mission-stall tag
/// (`stall-mission-<id>-halted-<record>`), accepting both the bare escalation
/// id the dispatcher builds and the attention wire tag `"<session> <id>"`
/// (production serializes `tag = "{session_id} {id}"`, e.g.
/// `"missions stall-mission-3-halted-500"`).
fn stall_mission_id(tag: &str) -> Option<i64> {
    let token = tag
        .split_whitespace()
        .find(|part| part.starts_with("stall-mission-"))?;
    let rest = token.strip_prefix("stall-mission-")?;
    rest.split('-').next()?.parse::<i64>().ok()
}

/// Extract the task id from a task-stall tag `stall-<task>-<step>-<n>`
/// (bare or `"<session> <id>"` wire form). A mission stall
/// (`stall-mission-…`) yields `None`: the segment after `stall-` is not
/// digits.
fn stall_task_id(tag: &str) -> Option<i64> {
    let token = tag
        .split_whitespace()
        .find(|part| part.starts_with("stall-"))?;
    let rest = token.strip_prefix("stall-")?;
    rest.split('-').next()?.parse::<i64>().ok()
}

/// Whether a task-stall escalation is stale: the board already places the
/// task in a terminal state (`cancelled`/`accepted`/`landed`) and its worker
/// session is no longer watched/live on the fleet board (or has no row at
/// all). A terminal task whose worker still has a live, Bridge-watched
/// session is kept: the stall may still describe that session's work.
fn task_stall_is_settled(sources: &Sources, tag: &str, escalation_session: Option<&str>) -> bool {
    let Some(task_id) = stall_task_id(tag) else {
        return false;
    };
    let Some(task) = board_task(sources.board, task_id) else {
        return false;
    };
    let state = text(task, "state").unwrap_or_default();
    if !TERMINAL_TASK_STATES.contains(&state) {
        return false;
    }
    let session = text(task, "session_id").or(escalation_session);
    match session {
        Some(session) => match row_of(sources.rows, session) {
            Some(row) => {
                row["watched"] != true
                    || row["live"] != true
                    || row["status"]["kind"].as_str() == Some("ended")
            }
            // The worker has left the fleet board entirely.
            None => true,
        },
        // No worker named anywhere: nothing live can be stalled.
        None => true,
    }
}

/// Whether an escalation duplicates an item already in the act queue:
/// - a `stall-mission-<id>-…` escalation for a halted mission whose own
///   `halted:<id>` act row is present (the halt row carries the resume);
/// - an `op-alert-…` escalation (handled via `alerts()` and supervisor-first
///   routing so it neither leaks mid-turn nor duplicates escalated alerts);
/// - a `stall-<task>-…` escalation whose task reached a terminal state and
///   whose worker session is gone/unwatched.
fn escalation_is_duplicate(
    escalation: &Value,
    sources: &Sources,
    halted_mission_ids: &BTreeSet<i64>,
) -> bool {
    let tag = text(escalation, "tag").unwrap_or_default();
    if tag
        .split_whitespace()
        .any(|part| part.starts_with("op-alert-"))
    {
        return true;
    }
    if stall_mission_id(tag).is_some_and(|mission_id| halted_mission_ids.contains(&mission_id)) {
        return true;
    }
    let session = text(escalation, "session_id");
    task_stall_is_settled(sources, tag, session)
}

/// Parse the numeric id after `marker` (e.g. `task #<N>` or `mission #<N>`).
fn parse_hash_id(text: &str, marker: &str) -> Option<i64> {
    let at = text.find(marker)? + marker.len();
    let digits: String = text[at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse::<i64>().ok()
}

/// The task id a task-scoped alert names: `evidence.task` (the alert loop
/// writes the numeric id) or `task #<N>` in its subject/key.
fn alert_task_id(alert: &Value, subject: &str) -> Option<i64> {
    if let Some(id) = alert["evidence"].get("task").and_then(Value::as_i64) {
        return Some(id);
    }
    parse_hash_id(subject, "task #")
        .or_else(|| parse_hash_id(text(alert, "key").unwrap_or_default(), "task #"))
}

/// The remote job an alert names: its `evidence.job_id`, else the job in
/// its key (`remote_agent_dead:<job>`, `remote_agent_unreported:<job>`,
/// `remote_queue_blocked:<job>:...`).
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

/// Whether a remote job row is being worked on now: it is leased, its lease
/// (renewed by every node beat) has not expired, and it is inside the wall
/// clock its spec set. The same reading the alert fold's gate watch uses
/// (#742), from the same ledger row: a lease that stopped beating is not
/// progress.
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

/// The tasks a live gate job serves now, from each board task's
/// `remote.gate`: leased, its lease still beating, inside its spec's wall
/// clock. The alert fold already clears a live gate's own alert (#746); this
/// keeps a stale row from being shown as a stall in the same snapshot, and a
/// lease that stopped beating is not "running".
fn running_gate_tasks(sources: &Sources) -> BTreeSet<i64> {
    let Some(board) = sources.board else {
        return BTreeSet::new();
    };
    items(board, "missions")
        .flat_map(|mission| items(mission, "tasks"))
        .filter_map(|task| {
            let id = int(task, "id")?;
            let gate = task.get("remote")?.get("gate")?.as_object()?;
            remote_running(&Value::Object(gate.clone()), sources.now).then_some(id)
        })
        .collect()
}

/// Why a remote job will not move its task (`gate: false`, the agent's turn)
/// or answer its gate (`gate: true`), when it will not: the wording the two
/// roles name the same four stalled states with.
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

/// The moment a stalled job stopped moving: the ledger's last time for it.
fn stall_since(job: &Value) -> Option<i64> {
    match text(job, "state") {
        Some("dead_letter") => int(job, "finished_at_ms").or_else(|| int(job, "enqueued_at_ms")),
        Some("leased") => int(job, "lease_expires_ms"),
        Some("result_pending") => int(job, "grace_until_ms"),
        Some("queued") => int(job, "queue_deadline_ms"),
        _ => None,
    }
}

/// Find a mission `id` on `board`.
fn board_mission(board: Option<&Value>, mission_id: i64) -> Option<&Value> {
    items(board?, "missions").find(|mission| int(mission, "id") == Some(mission_id))
}

/// The mission a board task belongs to.
fn board_task_mission(board: Option<&Value>, task_id: i64) -> Option<i64> {
    items(board?, "missions").find_map(|mission| {
        items(mission, "tasks")
            .any(|task| int(task, "id") == Some(task_id))
            .then(|| int(mission, "id"))
            .flatten()
    })
}

/// The missions whose own row already says their work waits: halted (its
/// `halted:<id>` item carries the resume) or paused (its pause item).
fn waiting_missions(board: Option<&Value>) -> BTreeSet<i64> {
    let mut missions = BTreeSet::new();
    let Some(board) = board else {
        return missions;
    };
    for mission in items(board, "missions").filter(|mission| is_active_mission(mission)) {
        let waiting =
            text(mission, "halted").is_some() || int(&mission["paused"], "event_id").is_some();
        if let (true, Some(id)) = (waiting, int(mission, "id")) {
            missions.insert(id);
        }
    }
    missions
}

/// The missions whose open `controller_behind` alert already says their
/// gate waits: a `task_gate_wait_stalled` about one of their tasks is that
/// alert again, for one task.
fn controller_behind_missions(sources: &Sources) -> BTreeSet<i64> {
    live_alerts_on(sources.alerts, sources.rows, sources.board)
        .filter(|alert| text(alert, "kind") == Some("controller_behind"))
        .filter_map(|alert| alert_mission_id(alert, text(alert, "subject").unwrap_or_default()))
        .collect()
}

/// The mission id a mission-scoped alert names: `evidence.mission`,
/// `mission #<N>` in subject, or `mission_halted:<id>:...` in key.
fn alert_mission_id(alert: &Value, subject: &str) -> Option<i64> {
    if let Some(id) = alert["evidence"].get("mission").and_then(Value::as_i64) {
        return Some(id);
    }
    parse_hash_id(subject, "mission #").or_else(|| {
        text(alert, "key")
            .and_then(|key| key.strip_prefix("mission_halted:"))
            .and_then(|rest| rest.split(':').next())
            .and_then(|id| id.parse::<i64>().ok())
    })
}

fn mission_matches_source(mission: &Value, source: &str) -> bool {
    items(mission, "sources").any(|entry| entry.as_str() == Some(source))
        || text(mission, "source") == Some(source)
}

fn commits_match(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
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

/// Whether an open alert no longer applies:
/// - an `agent_stuck` alert about a session that ended;
/// - any task-scoped alert whose task on `board` reached a terminal state;
/// - a `remote_agent_unreported` or `remote_agent_dead_letter` alert whose task
///   on `board` is no longer `delivered`;
/// - a `mission_halted` alert whose mission on `board` is inactive or un-halted;
/// - a `source_main_red` alert whose active mission(s) on that source moved off
///   the alert's `evidence.main` commit.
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
            .filter(|mission| {
                is_active_mission(mission) && mission_matches_source(mission, alert_source)
            })
            .filter_map(|mission| {
                text(mission, "baseline")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .collect();
        if !baselines.is_empty()
            && baselines
                .iter()
                .all(|baseline| !commits_match(baseline, alert_main))
        {
            return true;
        }
    }
    if let Some(task) = alert_task_id(alert, subject).and_then(|task_id| board_task(board, task_id))
    {
        let state = text(task, "state").unwrap_or_default();
        if TERMINAL_TASK_STATES.contains(&state) {
            return true;
        }
        if matches!(
            kind,
            Some(
                "remote_agent_unreported"
                    | "remote_agent_dead_letter"
                    | "remote_queue_admission_blocked"
            )
        ) && state != "delivered"
        {
            return true;
        }
        // A new attempt took the task over: the alert names a job the
        // delivery's canonical chain has moved past, so it is history. The
        // ledger's `remote.agent.job` walks recovery successors
        // (`spawn_task_remote_job`), so the latest attempt is what remains.
        if matches!(
            kind,
            Some(
                "remote_agent_unreported"
                    | "remote_agent_dead_letter"
                    | "remote_queue_admission_blocked"
            )
        ) && let Some(current) = text(&task["remote"]["agent"], "job")
            && alert_remote_job(alert).is_some_and(|job| job != current)
        {
            return true;
        }
    }
    false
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

/// The open alerts that still apply (without board-task filtering).
pub(in crate::serve) fn live_alerts<'a>(
    alerts: Option<&'a Value>,
    rows: &'a [Value],
) -> impl Iterator<Item = &'a Value> {
    live_alerts_on(alerts, rows, None)
}

/// The open alerts that still apply against `rows` and optional `board`.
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

/// The item for a session to act on, else nothing to press here.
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
        attention: AttentionBucket::Active {},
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
/// Stale duplicates are folded out: a mission-stall escalation for a halted
/// mission already represented by its `halted:<id>` act row, and a task-stall
/// escalation whose task reached a terminal state with its worker gone.
fn escalations(sources: &Sources, halted_mission_ids: &BTreeSet<i64>) -> Vec<HomeActionItem> {
    let Some(attention) = sources.attention else {
        return Vec::new();
    };
    let item = |escalation: &Value, tone: ActionTone| {
        let session_id = text(escalation, "session_id").unwrap_or_default();
        let agent = text(escalation, "agent_id");
        // `host` and `missions` name no agent's session.
        let session = agent.map(|_| session_id);
        HomeActionItem {
            attention: AttentionBucket::Active {},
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
                ActionTone::Know => ActionCapability::InfoOnly {},
            },
        }
    };
    items(attention, "pending")
        .filter(|escalation| !escalation_is_duplicate(escalation, sources, halted_mission_ids))
        .map(|escalation| item(escalation, ActionTone::Act))
        .chain(
            items(attention, "told")
                .filter(|escalation| {
                    !escalation_is_duplicate(escalation, sources, halted_mission_ids)
                })
                .map(|escalation| item(escalation, ActionTone::Know)),
        )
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
                attention: AttentionBucket::Active {},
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
                attention: AttentionBucket::Active {},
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

/// Whether JEV's current judgement marks `session_supervisor` stuck.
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

/// Whether an operational alert stays with `agent_supervisor` instead of
/// surfacing on Home. Returns `true` ONLY when:
/// 1. `kind` is in [`SUPERVISOR_FIRST_ALERT_KINDS`];
/// 2. `session_supervisor` is live (neither `ended` nor `unreachable`);
/// 3. JEV has not judged `session_supervisor` stuck, and there is no open
///    non-stale `agent_stuck` alert for `session_supervisor`;
/// 4. JEV itself is healthy (no open `judge_down` alert);
/// 5. the alert is under [`SUPERVISOR_ESCALATION_WINDOW_MS`] (4 h) and, for
///    `host_fault_streak`, strictly below [`SUPERVISOR_HOST_FAULT_STREAK_CAP`]
///    (10).
fn supervisor_handling_alert(alert: &Value, sources: &Sources) -> bool {
    let Some(kind) = text(alert, "kind") else {
        return false;
    };
    // #729: a live supervisor does not make a task stall go away. These
    // kinds stay on Home while it is online; keeping them off made the page
    // read healthy and 0 actions while a rework task's last job was a dead
    // letter.
    if SUPERVISOR_NEVER_MASKS_ALERT_KINDS.contains(&kind) {
        return false;
    }
    if !SUPERVISOR_FIRST_ALERT_KINDS.contains(&kind) {
        return false;
    }
    let Some(sup) = row_of(sources.rows, "session_supervisor") else {
        return false;
    };
    if sup["live"] != true || matches!(text(&sup["status"], "kind"), Some("ended" | "unreachable"))
    {
        return false;
    }
    if supervisor_judged_stuck(sup) {
        return false;
    }
    let mut sup_stuck_alert = false;
    let mut judge_down = false;
    for open in live_alerts_on(sources.alerts, sources.rows, sources.board) {
        match text(open, "kind") {
            Some("agent_stuck")
                if text(open, "subject") == Some("session_supervisor")
                    && !stale(open, sources.rows) =>
            {
                sup_stuck_alert = true;
            }
            Some("judge_down") => judge_down = true,
            _ => {}
        }
    }
    if sup_stuck_alert || judge_down {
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

/// Tasks whose durable recovery state already surfaces a dedicated
/// [`ActionSubject::TaskRecovery`] item on Home (suppressing redundant raw
/// `remote_agent_dead_letter` / `model_auth` duplicates for those tasks).
fn task_recoveries(sources: &Sources) -> (Vec<HomeActionItem>, BTreeSet<i64>) {
    let mut out = Vec::new();
    let mut covered_tasks = BTreeSet::new();
    let Some(board) = sources.board else {
        return (out, covered_tasks);
    };
    for mission in items(board, "missions").filter(|mission| is_active_mission(mission)) {
        let m_name = mission_name(mission);
        for task in items(mission, "tasks") {
            let Some(task_id) = int(task, "id") else {
                continue;
            };
            let state = text(task, "state").unwrap_or_default();
            let Some(raw_rec) = task.get("recovery") else {
                continue;
            };
            let Ok(view) = serde_json::from_value::<TaskRecoveryView>(raw_rec.clone()) else {
                continue;
            };
            let terminal = TERMINAL_TASK_STATES.contains(&state);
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
                } if !terminal => (
                    ActionTone::Know,
                    "scheduled_retry",
                    reason.clone(),
                    Some(*next_retry_at_ms),
                    None,
                ),
                RecoveryPhase::Escalated { reason, .. } if !terminal => (
                    ActionTone::Act,
                    "escalated",
                    reason.clone(),
                    None,
                    Some(format!(
                        "spawn task restart --id {task_id} --reason 'escalated recovery'"
                    )),
                ),
                RecoveryPhase::ReauthRequired { reason, .. } if !terminal => (
                    ActionTone::Act,
                    "reauth_required",
                    reason.clone(),
                    None,
                    None,
                ),
                RecoveryPhase::NeedsVerification { reason, .. } if !terminal => (
                    ActionTone::Act,
                    "needs_verification",
                    reason.clone(),
                    None,
                    Some(format!(
                        "spawn task restart --id {task_id} --reason 'verified side effects'"
                    )),
                ),
                RecoveryPhase::Clear {} if !terminal && view.billing_reconciliation.is_some() => (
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
            out.push(HomeActionItem {
                attention: AttentionBucket::Active {},
                key: format!("task_recovery:{task_id}:{phase_kind}"),
                tone,
                since_ms: view.updated_at_ms.or_else(|| int(task, "updated_at_ms")),
                session_id: None,
                agent_id: text(task, "agent_id").map(str::to_string),
                subject: ActionSubject::TaskRecovery {
                    task_id,
                    mission_name: m_name.clone(),
                    handler: view.handler,
                    phase_kind: phase_kind.to_string(),
                    reason,
                    next_retry_at_ms,
                    bill_count,
                    total_usd,
                },
                capability: command.map_or(ActionCapability::InfoOnly {}, |cmd| {
                    ActionCapability::ReadOnly { command: cmd }
                }),
            });
        }
    }
    (out, covered_tasks)
}

/// The open alerts worth acting on.
fn alerts(
    sources: &Sources,
    halted_missions: &BTreeSet<String>,
    recovery_covered_tasks: &BTreeSet<i64>,
) -> Vec<HomeActionItem> {
    // A halted or paused mission's task stalls are its own state's (the
    // queue already carries the resume); a mission's `controller_behind`
    // says why its gate waits, so each task's `task_gate_wait_stalled` is
    // that alert again, not a new one.
    let waiting = waiting_missions(sources.board);
    let behind = controller_behind_missions(sources);
    let gated_now = running_gate_tasks(sources);
    live_alerts_on(sources.alerts, sources.rows, sources.board)
        .filter_map(|alert| {
            let kind = text(alert, "kind")?;
            let subject = text(alert, "subject").unwrap_or_default();
            if NOISY_ALERT_KINDS.contains(&kind)
                || stale(alert, sources.rows)
                || (kind == "mission_halted" && halted_missions.contains(subject))
                || supervisor_handling_alert(alert, sources)
            {
                return None;
            }
            if matches!(kind, "remote_agent_dead_letter" | "model_auth")
                && alert_task_id(alert, subject)
                    .is_some_and(|tid| recovery_covered_tasks.contains(&tid))
            {
                return None;
            }
            if matches!(kind, "task_revise_stalled" | "task_gate_wait_stalled") {
                let task = alert_task_id(alert, subject);
                let mission = task.and_then(|task| board_task_mission(sources.board, task));
                let muted = mission.is_some_and(|mission| waiting.contains(&mission))
                    || (kind == "task_gate_wait_stalled"
                        && (mission.is_some_and(|mission| behind.contains(&mission))
                            || task.is_some_and(|task| gated_now.contains(&task))));
                if muted {
                    return None;
                }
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
            // A task-scoped alert (`task #N` subject or `evidence.task`)
            // names no session: resolve its worker from the mission board only
            // when that worker still has a live fleet row (`row["live"] == true`)
            // so ended/remote workers never render a broken `Open agent` link
            // (deep-linking `Open T#` comes from `subject` on the web side).
            // This fills navigation context ONLY: an InlineText reply exists
            // only when the alert subject itself names a live fleet-row
            // session; a board-resolved task with a CLI command stays
            // `ReadOnly { command }`.
            let subject_row = row_of(sources.rows, subject).filter(|row| row["live"] == true);
            let task = alert_task_id(alert, subject)
                .and_then(|task_id| board_task(sources.board, task_id));
            let task_row = task
                .and_then(|task| text(task, "session_id"))
                .and_then(|session| row_of(sources.rows, session))
                .filter(|row| row["live"] == true);
            let nav_row = subject_row.or(task_row);
            let nav_session = nav_row
                .and_then(|row| text(row, "session_id"))
                .map(str::to_string);
            let nav_agent = nav_row
                .and_then(|row| text(row, "agent_id"))
                .or_else(|| task_row.and(task).and_then(|task| text(task, "agent_id")))
                .map(str::to_string);
            let capability_session = subject_row.map(|_| subject);
            Some(HomeActionItem {
                attention: AttentionBucket::Active {},
                key: format!("alert:{}", text(alert, "key").unwrap_or_default()),
                tone: ActionTone::Act,
                since_ms: int(alert, "fired_at_ms"),
                session_id: nav_session,
                agent_id: nav_agent,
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
                capability: session_capability(capability_session, command),
            })
        })
        .collect()
}

/// The task id a task-stall alert item names, from its `task #<N>` subject.
fn stall_item_task(item: &HomeActionItem) -> Option<i64> {
    match &item.subject {
        ActionSubject::Alert {
            alert_kind,
            subject,
            ..
        } if TASK_STALL_ALERT_KINDS.contains(&alert_kind.as_str()) => {
            parse_hash_id(subject, "task #")
        }
        ActionSubject::TaskStall { task, .. } => Some(*task),
        _ => None,
    }
}

/// Fold the stall-family alerts about one task to one item: a dead letter
/// and a refused report (or a retry alert) are one task's one decision, and
/// `act_count` must count the task once (#729). The first in the read's
/// order stays; every item keeps its own alert elsewhere (`/api/alerts`).
fn dedupe_task_stalls(items: Vec<HomeActionItem>) -> Vec<HomeActionItem> {
    let mut seen = BTreeSet::new();
    items
        .into_iter()
        .filter(|item| {
            let Some(task) = stall_item_task(item) else {
                return true;
            };
            seen.insert(task)
        })
        .collect()
}

/// The tasks the ledger says nobody will move: the canonical agent job of a
/// delivered or rework task is a dead letter with no successor, its lease or
/// retry deadline passed undecided; or a reported task's gate job died.
/// Read from the task's `remote` facts and its state, never from an alert, so
/// routing an alert to the supervisor cannot hide a real stall.
///
/// A paused, halted or closed mission's task is not a stall: the owner
/// stopped it, or its halt row is the one item. A task another visible
/// alert already covers (`covered`) is not repeated.
fn stalled_tasks(sources: &Sources, covered: &BTreeSet<i64>) -> Vec<HomeActionItem> {
    let Some(board) = sources.board else {
        return Vec::new();
    };
    let mut stalls = Vec::new();
    for mission in items(board, "missions").filter(|mission| is_active_mission(mission)) {
        if text(mission, "halted").is_some() || int(&mission["paused"], "event_id").is_some() {
            continue;
        }
        for task in items(mission, "tasks") {
            let Some(id) = int(task, "id") else {
                continue;
            };
            if covered.contains(&id) {
                continue;
            }
            let state = text(task, "state").unwrap_or_default();
            if matches!(state, "landed" | "cancelled") {
                continue;
            }
            let remote = &task["remote"];
            let agent = remote.get("agent").filter(|job| job.is_object());
            let gate = remote.get("gate").filter(|job| job.is_object());
            let agent_stall = agent
                .filter(|_| matches!(state, "delivered" | "revise"))
                .and_then(|job| job_stall(job, sources.now, false).map(|reason| (job, reason)));
            let gate_stall = gate
                .filter(|_| matches!(state, "reported" | "accepted"))
                .and_then(|job| job_stall(job, sources.now, true).map(|reason| (job, reason)));
            let Some((job, reason)) = agent_stall.or(gate_stall) else {
                continue;
            };
            let job_state = text(job, "state").unwrap_or_default().to_string();
            stalls.push(HomeActionItem {
                attention: AttentionBucket::Active {},
                key: format!("task_stall:{id}"),
                tone: ActionTone::Act,
                since_ms: stall_since(job),
                session_id: None,
                agent_id: text(task, "agent_id").map(str::to_string),
                subject: ActionSubject::TaskStall {
                    task: id,
                    task_state: state.to_string(),
                    job: text(job, "job").unwrap_or_default().to_string(),
                    job_state,
                    reason,
                    node: text(job, "node").map(str::to_string),
                },
                capability: ActionCapability::ReadOnly {
                    command: format!("spawn task restart --id {id}"),
                },
            });
        }
    }
    stalls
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
        attention: AttentionBucket::Active {},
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
    // Halted missions first: their ids fold the matching mission-stall
    // escalations out of the queue (the halt row is the one act for it).
    let halted_items = halted(sources);
    let halted_ids: BTreeSet<i64> = halted_items.iter().filter_map(resumes).collect();
    needs.extend(escalations(sources, &halted_ids));
    let halted_subjects: BTreeSet<String> = halted_ids
        .iter()
        .map(|id| format!("mission #{id}"))
        .collect();
    needs.extend(halted_items);
    needs.extend(holds(sources));
    // One decision per task: durable recovery/billing items first, then the
    // alert fold's stall alerts (folding out tasks already covered by recovery),
    // then any stalled task the ledger reports that neither already covers.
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
