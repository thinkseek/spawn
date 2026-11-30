//! Home's one action list from "Needs you" and the approvals queue (the
//! page's `actionableHomeNeeds`, `mergeActions` and `actionCount`, before
//! issue #338), and its answer.
//!
//! - Actionable: an alert to act on whose kind is critical, or that names
//!   its own command, and is not one of the quiet kinds; every halted
//!   mission; an escalation not yet told; short disks and memory; anything
//!   else to act on (the question, a hold).
//! - Each thing said once: a halted mission is the need's (its reason and
//!   resume), so the queue's `mission_halted` item for it goes; a session
//!   waiting for a person with no prompt to press is the need's too; a
//!   session showing a prompt with answers is the queue's, so a need about
//!   it waits behind that prompt (`behind`, the prompts' ids: the page shows
//!   it while it hides each of those as answered, and only then).
//! - Counted: every approval kept and every need to act on (the badge and
//!   the card's header), the needs to act on before the fold and the
//!   outages among them (the Overview's system status).

use serde_json::{Value, json};

use super::boards::Approval;
use super::js::{number, opt_number};
use super::needs::{Need, Source, Tone};

/// Alert kinds kept on Home when open and not stale.
const CRITICAL: [&str; 11] = [
    "owner_request_waiting",
    "deploy_failed",
    "integrator_down",
    "judge_down",
    "mission_halted",
    "node_lost",
    "agent_stuck",
    "task_stalled",
    "task_undelivered",
    "controller_behind",
    "task_parked",
];

/// Infrastructure outages: they make the Overview's status degraded.
const OUTAGES: [&str; 4] = [
    "deploy_failed",
    "integrator_down",
    "judge_down",
    "node_lost",
];

/// Low-signal kinds, kept to the alerts log rather than Home.
const QUIET: [&str; 7] = [
    "mission_idle",
    "admission_wait",
    "backup_stale",
    "validator_defect",
    "message_not_taken",
    "source_away",
    "guardrail_out_of_range",
];

/// Whether a need belongs on Home: genuine action or blocking items.
pub(super) fn actionable(need: &Need) -> bool {
    let act = need.tone == Tone::Act;
    match &need.source {
        Source::Alert { kind, .. } => {
            act && !QUIET.contains(&kind.as_str())
                && (CRITICAL.contains(&kind.as_str())
                    || need
                        .command
                        .as_deref()
                        .is_some_and(|command| !command.is_empty()))
        }
        Source::Halted { .. } | Source::Disk | Source::Memory => true,
        Source::Question
        | Source::Escalation
        | Source::Hold
        | Source::Liveness
        | Source::Warning => act,
    }
}

fn outage(need: &Need) -> bool {
    need.tone == Tone::Act
        && matches!(&need.source, Source::Alert { kind, .. } if OUTAGES.contains(&kind.as_str()))
}

/// A need's session, when it has one that is not empty.
fn session(need: &Need) -> Option<&str> {
    need.session
        .as_deref()
        .filter(|session| !session.is_empty())
}

fn resume_of(need: &Need) -> Option<f64> {
    match &need.source {
        Source::Halted { resume } => resume.map(|resume| resume.mission),
        _ => None,
    }
}

/// The fold: every need in its order with the prompts it waits behind
/// (none: it is shown), and the approvals kept.
pub(super) struct Folded<'a> {
    pub(super) needs: Vec<(&'a Need, Vec<&'a str>)>,
    pub(super) approvals: Vec<&'a Approval>,
}

impl<'a> Folded<'a> {
    /// The needs shown: those no prompt answers.
    pub(super) fn shown(&self) -> impl Iterator<Item = &'a Need> {
        self.needs
            .iter()
            .filter(|(_, behind)| behind.is_empty())
            .map(|(need, _)| *need)
    }

    /// How many ask the owner to act: every approval kept, and each need
    /// shown to act on (the badge and the card's header).
    pub(super) fn act(&self) -> usize {
        self.approvals.len() + self.shown().filter(|need| need.tone == Tone::Act).count()
    }
}

/// Home's one list, each thing said once.
pub(super) fn fold<'a>(needs: &'a [Need], approvals: &'a [Approval]) -> Folded<'a> {
    let prompt = |item: &Approval| item.session_id.is_some() && item.options > 0 && !item.halted;
    let kept = approvals
        .iter()
        .filter(|item| match (item.resume, item.session_id.as_deref()) {
            (Some(mission), _) => !needs.iter().any(|need| resume_of(need) == Some(mission)),
            (None, Some(id)) if item.options == 0 => {
                !needs.iter().any(|need| session(need) == Some(id))
            }
            _ => true,
        })
        .collect();
    let mut folded = Folded {
        needs: Vec::new(),
        approvals: kept,
    };
    for need in needs {
        let prompts: Vec<&str> = match (resume_of(need), session(need)) {
            (None, Some(id)) => approvals
                .iter()
                .filter(|item| prompt(item) && item.session_id.as_deref() == Some(id))
                .map(|item| item.id.as_str())
                .collect(),
            _ => Vec::new(),
        };
        folded.needs.push((need, prompts));
    }
    folded
}

/// One need as the answer says it.
pub(super) fn need_json(need: &Need) -> Value {
    let (kind, subject, judge, resume) = match &need.source {
        Source::Alert {
            kind,
            subject,
            judge,
        } => (Some(kind), Some(subject), judge.as_ref(), None),
        Source::Halted { resume } => (None, None, None, resume.as_ref()),
        _ => (None, None, None, None),
    };
    let tone = match need.tone {
        Tone::Act => "act",
        Tone::Know => "know",
    };
    let resume = resume
        .map(|resume| json!({ "mission": number(resume.mission), "halt": number(resume.halt) }));
    json!({
        "key": need.key,
        "tone": tone,
        "kind": kind,
        "title": need.title,
        "subject": subject,
        "detail": need.detail,
        "full": need.full,
        "since_ms": opt_number(need.since_ms),
        "command": need.command,
        "resume": resume,
        "session": need.session,
        "judge": judge,
    })
}

/// The answer's lists and counts, from "Needs you" and the queue.
pub(super) fn answer(all: &[Need], approvals: &[Approval]) -> Value {
    let needs: Vec<Need> = all
        .iter()
        .filter(|need| actionable(need))
        .cloned()
        .collect();
    let folded = fold(&needs, approvals);
    let act = folded.act();
    let total = folded.approvals.len() + folded.shown().count();
    let listed: Vec<Value> = folded
        .needs
        .iter()
        .map(|(need, behind)| {
            let mut value = need_json(need);
            value["behind"] = json!(behind);
            value
        })
        .collect();
    let items: Vec<Value> = folded
        .approvals
        .iter()
        .map(|item| item.raw.clone())
        .collect();
    json!({
        "needs": listed,
        "approvals": items,
        "counts": {
            "act": act,
            "know": total - act,
            "needs_act": needs.iter().filter(|need| need.tone == Tone::Act).count(),
            "outages": needs.iter().filter(|need| outage(need)).count(),
        },
    })
}
