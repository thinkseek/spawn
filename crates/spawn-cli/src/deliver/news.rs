//! What the supervisor hears besides worker states: missions, reports,
//! approvals, human commands, and deliveries that failed ([`news_items`]).

use serde::Deserialize;
use spawn_core::coord::{Blocker, Failure, Outcome, Sha256};
use spawn_core::mission::TaskState;

use super::attempts::{Attempts, attempt_records, waiting_attempts};
use super::engines::engine_unavailable;
use super::prompts::one_line;
use super::rows::{Attempt, Predecessor, TaskRow};
use super::work::{Work, duplicate_in_flight};
use crate::dispatch::{Escalation, Facts, Why};

/// An open mission, for the supervisor's inbox.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct MissionNote {
    pub(crate) id: i64,
    pub(crate) text: String,
    pub(crate) origin: String,
}

/// A task waiting for review.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ReportNote {
    pub(crate) id: i64,
    pub(crate) mission_id: i64,
    pub(crate) kind: String,
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) revisions: i32,
    pub(crate) report: String,
    /// The sealed handoff the report summarizes, if any.
    #[serde(default)]
    pub(crate) handoff: Option<HandoffNote>,
}

/// A sealed handoff, as a digest item cites it: its digest and outcome.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct HandoffNote {
    pub(crate) digest: Sha256,
    pub(crate) outcome: Outcome,
}

/// What a report is, as its digest item reads it (the reading of
/// `spawn_core::control::ReportBody`): prose, or a sealed handoff's
/// summary.
enum Body<'a> {
    Prose,
    Packet {
        digest: Sha256,
        outcome: &'a Outcome,
    },
}

impl ReportNote {
    fn body(&self) -> Body<'_> {
        self.handoff
            .as_ref()
            .map_or(Body::Prose, |handoff| Body::Packet {
                digest: handoff.digest,
                outcome: &handoff.outcome,
            })
    }
}

/// A handoff's outcome in a few words.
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

/// The digest item of a report waiting for review. The review names the
/// revision read here: one that arrives after the task moved on is refused,
/// not applied to a newer report. A sealed handoff is cited by its
/// structured outcome and its digest, never quoted: its summary, facts and
/// artifacts are one `spawn context show <digest>` away, and the digest is
/// what the supervisor's coordinator view lists. A prose report (a
/// brief-only task's, which still reports in prose) is the worker's text,
/// not the dispatcher's: framed as a quote, so an instruction in it reads
/// as the worker's.
pub(crate) fn report_line(report: &ReportNote) -> String {
    let review = format!(
        "task #{id} revision {revision} ({}, mission #{}): `task accept --id {id} --revision \
         {revision}` or `task reject --id {id} --revision {revision} --note ...`",
        report.kind,
        report.mission_id,
        id = report.id,
        revision = report.revisions,
    );
    match report.body() {
        Body::Prose => format!(
            "{review}; the worker's report, quoted: «{}»",
            one_line(&report.report, 400)
        ),
        Body::Packet { digest, outcome } => format!(
            "{review}; outcome {}; handoff {digest} (`spawn context show {digest}` for its \
             summary, facts and artifacts)",
            outcome_line(outcome)
        ),
    }
}

/// A resident a human approved.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ApprovedNote {
    pub(crate) name: String,
}

/// A command a human sent to a worker, once it finished.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct HumanNote {
    pub(crate) command_id: i64,
    pub(crate) session_id: String,
    /// The command's type (`input`, `stop`, ...).
    #[serde(default)]
    pub(crate) action: String,
    #[serde(default)]
    pub(crate) text: String,
    /// What it did: a failed one told the worker nothing.
    #[serde(default)]
    pub(crate) succeeded: Option<bool>,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

impl HumanNote {
    /// The digest line: what the human told the worker, or what failed.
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

/// What the supervisor should hear about besides worker states.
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

/// Digest items from the mission layer: new missions, reports (once per
/// revision), approved residents, human messages, and deliveries whose
/// command failed, which leave a task delivered to nobody.
pub(crate) fn news_items(work: &Work, rows: &[Facts]) -> Vec<Escalation> {
    let news = &work.news;
    let mut items = Vec::new();
    for mission in &news.missions {
        items.push(Escalation {
            session_id: "missions".to_string(),
            id: format!("mission-{}", mission.id),
            why: Why::Mission,
            line: format!(
                "#{} from {}: {}",
                mission.id,
                mission.origin,
                one_line(&mission.text, 300)
            ),
            since_ms: None,
        });
    }
    for report in &news.reports {
        items.push(Escalation {
            session_id: report.session_id.clone(),
            id: format!("report-{}-{}", report.id, report.revisions),
            why: Why::Report,
            line: report_line(report),
            since_ms: None,
        });
    }
    for resident in &news.approved {
        let name = &resident.name;
        items.push(Escalation {
            session_id: format!("session_resident_{name}"),
            id: format!("approved-{name}"),
            why: Why::Approved,
            line: format!(
                "a human approved resident `{name}`; assign it tasks with --kind resident --worker {name}"
            ),
            since_ms: None,
        });
    }
    for message in &news.human {
        items.push(Escalation {
            session_id: message.session_id.clone(),
            id: format!("human-{}", message.command_id),
            why: Why::Human,
            line: message.line(),
            since_ms: None,
        });
    }
    items.extend(engine_unavailable(work, rows));
    for task in &work.tasks {
        if task.state == TaskState::Assigned
            && !work.paused(task.mission_id)
            && let Some(existing) = duplicate_in_flight(work, task)
        {
            items.push(Escalation {
                session_id: task.session_id.clone(),
                id: format!("duplicate-brief-{}-{}", task.id, existing.id),
                why: Why::DeliveryFailed,
                line: format!(
                    "task #{} (mission #{}) held: duplicate brief is already delivered and in \
                     flight on task #{} ({}); inspect task #{} or cancel the duplicate",
                    task.id, task.mission_id, existing.id, existing.session_id, existing.id
                ),
                since_ms: None,
            });
        }
    }
    for (task, facts, attempts) in waiting_attempts(work, rows) {
        let Attempts::Failed { why, spent, .. } = attempts else {
            continue;
        };
        // A first delivery spent without typing is re-issued instead.
        if spent && task.reissuable() {
            continue;
        }
        let line = match task.predecessor() {
            Ok(Some(Predecessor::Reissue { of, attempts })) if spent => {
                reissue_spent(task, facts, of, attempts)
            }
            _ => format!("task #{} {why}", task.id),
        };
        items.push(Escalation {
            session_id: task.session_id.clone(),
            id: task.delivery_key(),
            why: Why::DeliveryFailed,
            line,
            since_ms: None,
        });
    }
    items
}

/// The escalation of a re-issue whose delivery is spent too: it names the
/// task and the task it re-issued, and the attempts of both.
fn reissue_spent(task: &TaskRow, facts: &Facts, old: i64, before: &[Attempt]) -> String {
    let own = attempt_records(task, facts);
    format!(
        "task #{id} (a re-issue of task #{old}) never reached its worker; nor did task #{old} \
         before it, so nothing was typed and the host likely refuses it. Task #{id}'s attempts: \
         {}; task #{old}'s: {}. Fix the host: a deploy (`spawn mission moved`) tries it once \
         more; or cancel it",
        attempts_line(&own),
        attempts_line(before),
        id = task.id,
    )
}

/// `attempts` in one line: each run of attempts that failed with the same
/// error, with its first and last key, how many, and the error.
fn attempts_line(attempts: &[Attempt]) -> String {
    if attempts.is_empty() {
        return "none recorded".to_string();
    }
    let mut runs: Vec<(&Attempt, &Attempt, usize)> = Vec::new();
    for attempt in attempts {
        match runs.last_mut() {
            Some((_, last, count)) if last.error == attempt.error => {
                *last = attempt;
                *count += 1;
            }
            _ => runs.push((attempt, attempt, 1)),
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
