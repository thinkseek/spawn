//! Fold control records, commands, and transcript messages into [`History`].

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Deserialize;
use serde_json::Value;
use spawn_core::grading::{AttemptFailureKind, FrictionBucket, FrictionIncident};
use spawn_core::stage_progress::AbGainRecord;

use super::ab::{AbExperimentEntry, extract_feature_from_goal, push_gated, short_title};
use super::transcripts::Message;
use crate::deliver::{delivery_of, delivery_spent};
use crate::dispatch::Sent;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    Rejected,
    Conflict,
    Incompatible,
    Reviewed,
    Command,
    Retry,
    Resume,
    OwnerTask,
    CancelReassign,
    OwnerDecision,
    Steering,
    FailedCommand,
    SpentDelivery,
    Stall,
    GateInfrastructure,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mark {
    pub(crate) at: i64,
    pub(crate) mission: Option<i64>,
    pub(crate) kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LandingQuality {
    CleanFirstPass {},
    FirstPassWithFriction {},
    Reworked {},
}

impl LandingQuality {
    pub(crate) fn is_first_pass(self) -> bool {
        matches!(
            self,
            Self::CleanFirstPass {} | Self::FirstPassWithFriction {}
        )
    }

    pub(crate) fn is_clean_first_pass(self) -> bool {
        matches!(self, Self::CleanFirstPass {})
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Landing {
    pub(crate) at: i64,
    pub(crate) mission: i64,
    pub(crate) task: i64,
    pub(crate) lead_ms: i64,
    pub(crate) quality: LandingQuality,
    pub(crate) report_to_live_ms: Option<i64>,
    pub(crate) reported_at: Option<i64>,
    pub(crate) live_when_landed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Verification {
    pub(crate) at: i64,
    pub(crate) ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateRun {
    pub(crate) at: i64,
    pub(crate) mission: Option<i64>,
    pub(crate) ms: i64,
    pub(crate) owner: bool,
    pub(crate) undecided: bool,
}

pub(crate) const UNDECIDED: [&str; 4] = ["aborted", "no_room", "host_fault", "stale"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tokens {
    pub(crate) at: i64,
    pub(crate) missions: Vec<i64>,
    pub(crate) model: String,
    pub(crate) count: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct Task {
    pub(crate) id: i64,
    pub(crate) mission: i64,
    pub(crate) agent: String,
    pub(crate) session: String,
    pub(crate) objective: Option<i64>,
    pub(crate) brief: Option<String>,
    pub(crate) title: String,
    pub(crate) feature_id: Option<String>,
    pub(crate) assigned_at: i64,
    pub(crate) delivered_at: Option<i64>,
    pub(crate) last_review_anchor_ms: Option<i64>,
    pub(crate) closed_at: Option<i64>,
    pub(crate) cancelled_at: Option<i64>,
    pub(crate) sent_back: bool,
    pub(crate) reported_at: Option<i64>,
    pub(crate) quality_rejections: u32,
    pub(crate) frictions: Vec<FrictionIncident>,
    pub(crate) landed: bool,
}

impl Task {
    fn open_at(&self, at: i64) -> bool {
        self.assigned_at <= at && self.closed_at.is_none_or(|c| at < c)
    }

    fn record_failure(&mut self, failure: Option<AttemptFailureKind>, wasted_secs: u64) {
        match failure {
            Some(AttemptFailureKind::AgentQuality {}) => {
                self.quality_rejections = self.quality_rejections.saturating_add(1);
            }
            Some(AttemptFailureKind::SystemFriction { bucket }) => {
                self.frictions.push(FrictionIncident {
                    bucket,
                    wasted_secs,
                });
            }
            None => {}
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct History {
    pub(crate) missions: BTreeSet<i64>,
    pub(crate) tasks: BTreeMap<i64, Task>,
    pub(crate) landings: Vec<Landing>,
    pub(crate) marks: Vec<Mark>,
    pub(crate) gate_runs: Vec<GateRun>,
    pub(crate) tokens: Vec<Tokens>,
    pub(crate) deploys: Vec<i64>,
    pub(crate) verifications: Vec<Verification>,
    pub(crate) live_from: Option<i64>,
    pub(crate) queue: bool,
    /// Cumulative A/B gain records from accepted gate events as
    /// `(event_at_ms, mission_id, record)`.
    pub(crate) ab_gains: Vec<(i64, Option<i64>, AbGainRecord)>,
    /// Full chronological A/B experiment trail (accepted + rejected) per scope.
    pub(crate) ab_experiments: Vec<AbExperimentEntry>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Record {
    pub(crate) seq: i64,
    pub(crate) at: i64,
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) id: Value,
    pub(crate) mission_id: Value,
    pub(crate) agent_id: Value,
    pub(crate) session_id: Value,
    pub(crate) created_by: Value,
    pub(crate) objective: Value,
    pub(crate) brief: Value,
    pub(crate) brief_head: Value,
    pub(crate) candidate: Value,
    pub(crate) metric: Value,
    pub(crate) contract_goal: Value,
    pub(crate) verdict: Value,
    pub(crate) accepted: Value,
    pub(crate) quality: Value,
    pub(crate) refusal_kind: Value,
    pub(crate) drift_action: Value,
    pub(crate) reason: Value,
    pub(crate) note: Value,
    pub(crate) ok: Value,
    pub(crate) by: Value,
    pub(crate) gate: Value,
    pub(crate) accept: Value,
    pub(crate) gate_ms: Value,
    pub(crate) mission: Value,
    pub(crate) stage_ms: Value,
    pub(crate) review_job_ms: Value,
    pub(crate) table: Value,
    pub(crate) state: Value,
    pub(crate) created_at_ms: Value,
    pub(crate) updated_at_ms: Value,
    pub(crate) delivered_at_ms: Value,
    pub(crate) ab_benchmarks: Value,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Command {
    pub(crate) id: i64,
    pub(crate) principal: String,
    pub(crate) key: String,
    pub(crate) session_id: String,
    pub(crate) action: Option<String>,
    pub(crate) created_at_ms: i64,
    pub(crate) finished_at_ms: Option<i64>,
    pub(crate) succeeded: Option<bool>,
    pub(crate) error: Option<String>,
    pub(crate) stalls: Vec<String>,
    pub(crate) intent: Option<i64>,
    pub(crate) intent_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Facts {
    pub(crate) control: Vec<Record>,
    pub(crate) commands: Vec<Command>,
    pub(crate) owner_runs_from_ms: Option<i64>,
    pub(crate) live_from_ms: Option<i64>,
    pub(crate) undeployed_missions: Option<BTreeSet<i64>>,
}

fn int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.as_str() {
            "true" | "t" => Some(true),
            "false" | "f" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
struct Mission {
    gated: bool,
    review: bool,
}

impl Default for Mission {
    fn default() -> Self {
        Self {
            gated: false,
            review: true,
        }
    }
}

pub(crate) fn stall_of(tag: &str) -> Option<(&str, i64)> {
    let stall = tag.rsplit(' ').next()?;
    let mut parts = stall.strip_prefix("stall-")?.splitn(3, '-');
    let (task, step, n) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(task)
        || !digits(n)
        || step.is_empty()
        || !step.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    {
        return None;
    }
    Some((stall, task.parse().ok()?))
}

#[derive(Default)]
struct Fold {
    history: History,
    settings: BTreeMap<i64, Mission>,
    cancelled: Vec<(i64, Option<i64>, Option<String>)>,
    objective_landings: BTreeMap<(i64, i64), Vec<i64>>,
    objective_tasks: BTreeMap<(i64, i64), Vec<i64>>,
}

impl Fold {
    fn mission(&self, id: i64) -> Mission {
        self.settings.get(&id).copied().unwrap_or_default()
    }

    fn mark(&mut self, at: i64, mission: Option<i64>, kind: Kind) {
        self.history.marks.push(Mark { at, mission, kind });
    }

    fn task_mission(&self, task: Option<i64>) -> Option<i64> {
        self.history.tasks.get(&task?).map(|t| t.mission)
    }

    fn configure_mission(&mut self, record: &Record) {
        if let Some(id) = int(&record.id) {
            self.history.missions.insert(id);
            self.settings.insert(
                id,
                Mission {
                    gated: !record.gate.is_null(),
                    review: record.accept.as_str().is_none_or(|a| a == "review"),
                },
            );
        }
    }

    fn apply(&mut self, record: &Record) {
        let id = int(&record.id);
        match record.kind.as_str() {
            "mission.added" => {
                if let Some(id) = id {
                    self.history.missions.insert(id);
                    self.settings.insert(id, Mission::default());
                }
            }
            "mission.configured" => self.configure_mission(record),
            "mission.resumed" => {
                if let Some(id) = id
                    && matches!(record.by.as_str(), Some("human" | "owner"))
                {
                    self.mark(record.at, Some(id), Kind::Resume);
                }
            }
            "source.moved" | "source.push_refused" => {
                if let Some(ms) = int(&record.gate_ms) {
                    self.history.gate_runs.push(GateRun {
                        at: record.at,
                        mission: int(&record.mission),
                        ms,
                        owner: true,
                        undecided: false,
                    });
                }
            }
            "task.assigned" => self.assigned(record, record.at),
            "task.contracted" => {
                if let Some(goal) = record.contract_goal.as_str()
                    && let Some(fid) = extract_feature_from_goal(goal)
                    && let Some(t) = id.and_then(|id| self.history.tasks.get_mut(&id))
                {
                    t.feature_id = Some(fid);
                }
            }
            "legacy.imported" => self.legacy(record),
            "task.reported" => {
                if let Some(t) = id.and_then(|id| self.history.tasks.get_mut(&id)) {
                    t.reported_at = Some(record.at);
                    t.last_review_anchor_ms = Some(record.at);
                }
            }
            "deploy.finished" => {
                let from = self.history.live_from.get_or_insert(record.at);
                *from = (*from).min(record.at);
                if boolean(&record.ok) == Some(true) {
                    self.history.deploys.push(record.at);
                }
            }
            "backup.verified"
            | "backup.drilled.transcripts"
            | "backup.drilled.missions"
            | "backup.drilled.controllers"
            | "backup.drilled.sync" => {
                if let Some(ok) = boolean(&record.ok) {
                    self.history
                        .verifications
                        .push(Verification { at: record.at, ok });
                }
            }
            "task.delivered" => {
                if let Some(t) = id.and_then(|id| self.history.tasks.get_mut(&id)) {
                    t.delivered_at.get_or_insert(record.at);
                    t.last_review_anchor_ms = Some(record.at);
                }
            }
            "task.drifted" if record.drift_action.as_str() != Some("refresh_facts") => {
                if let Some(t) = id.and_then(|id| self.history.tasks.get_mut(&id)) {
                    let kind = AttemptFailureKind::SystemFriction {
                        bucket: FrictionBucket::DriftAndStall {},
                    };
                    t.record_failure(Some(kind), 0);
                }
            }
            "task.gated" => self.gated(record, id),
            "task.reviewed" => self.reviewed(record, id),
            "task.landed" => {
                if let Some(task) = id {
                    self.landed(task, record.at);
                }
            }
            "task.cancelled" | "task.aborted" | "task.over_budget" => {
                let Some(t) = id.and_then(|id| self.history.tasks.get_mut(&id)) else {
                    return;
                };
                if t.closed_at.is_some() {
                    return;
                }
                t.closed_at = Some(record.at);
                t.cancelled_at = Some(record.at);
                if record.kind == "task.cancelled"
                    && record.by.as_str().is_none_or(|b| b == "human")
                {
                    self.cancelled
                        .push((t.mission, t.objective, t.brief.clone()));
                }
            }
            _ => {}
        }
    }

    fn assigned(&mut self, record: &Record, at: i64) {
        let (Some(id), Some(mission)) = (int(&record.id), int(&record.mission_id)) else {
            return;
        };
        self.history.missions.insert(mission);
        let task = Task {
            id,
            mission,
            agent: record.agent_id.as_str().unwrap_or_default().to_string(),
            session: record.session_id.as_str().unwrap_or_default().to_string(),
            objective: int(&record.objective),
            brief: record.brief.as_str().map(str::to_string),
            title: short_title(record.brief_head.as_str().unwrap_or_default()),
            feature_id: None,
            assigned_at: at,
            delivered_at: None,
            last_review_anchor_ms: None,
            closed_at: None,
            cancelled_at: None,
            sent_back: false,
            reported_at: None,
            quality_rejections: 0,
            frictions: Vec::new(),
            landed: false,
        };
        if record.kind == "task.assigned" {
            if record.created_by.as_str() == Some("human") && self.mission(mission).review {
                self.mark(at, Some(mission), Kind::OwnerTask);
            }
            let before = self.cancelled.len();
            self.cancelled.retain(|(of, obj, brief)| {
                !(*of == mission
                    && match obj {
                        Some(o) => task.objective == Some(*o),
                        None => brief.is_some() && *brief == task.brief,
                    })
            });
            for _ in self.cancelled.len()..before {
                self.mark(at, Some(mission), Kind::CancelReassign);
            }
        }
        if let Some(obj) = task.objective {
            self.objective_tasks
                .entry((mission, obj))
                .or_default()
                .push(id);
        }
        self.history.tasks.insert(id, task);
    }

    fn legacy(&mut self, record: &Record) {
        match record.table.as_str() {
            Some("mission_missions") => self.configure_mission(record),
            Some("mission_tasks") => {
                self.assigned(record, int(&record.created_at_ms).unwrap_or(record.at));
                let Some(id) = int(&record.id) else { return };
                let gated = self
                    .task_mission(Some(id))
                    .is_some_and(|m| self.mission(m).gated);
                let state = record.state.as_str().unwrap_or_default();
                let closed =
                    matches!(state, "cancelled" | "landed") || (state == "accepted" && !gated);
                if let Some(t) = self.history.tasks.get_mut(&id) {
                    t.delivered_at = int(&record.delivered_at_ms);
                    if closed {
                        let at = int(&record.updated_at_ms).unwrap_or(record.at);
                        t.closed_at = Some(at);
                        if state == "cancelled" {
                            t.cancelled_at = Some(at);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn reviewed(&mut self, record: &Record, id: Option<i64>) {
        let Some(task) = id else { return };
        match boolean(&record.accepted) {
            Some(false) => {
                let mission = self.task_mission(Some(task));
                self.mark(record.at, mission, Kind::Reviewed);
                let failure = AttemptFailureKind::of_review_by(
                    false,
                    boolean(&record.quality),
                    record.refusal_kind.as_str(),
                    record.by.as_str(),
                );
                if let Some(t) = self.history.tasks.get_mut(&task) {
                    let wasted_ms = int(&record.review_job_ms).map_or_else(
                        || {
                            let anchor = t.last_review_anchor_ms.unwrap_or(t.assigned_at);
                            record.at.saturating_sub(anchor).clamp(0, 86_400_000)
                        },
                        |ms| ms.max(0),
                    );
                    let wasted_secs = u64::try_from(wasted_ms / 1000).unwrap_or(0);
                    t.sent_back = true;
                    t.record_failure(failure, wasted_secs);
                    t.last_review_anchor_ms = Some(record.at);
                }
            }
            Some(true) => {
                if let Some(t) = self.history.tasks.get_mut(&task) {
                    t.last_review_anchor_ms = Some(record.at);
                }
                if let Some(m) = self.task_mission(Some(task))
                    && !self.mission(m).gated
                {
                    self.landed(task, record.at);
                }
            }
            None => {}
        }
    }

    fn gated(&mut self, record: &Record, id: Option<i64>) {
        let mission = self.task_mission(id);
        let verdict = record.verdict.as_str().unwrap_or_default();
        let failure = AttemptFailureKind::of_gate_event_with_note(
            verdict,
            record.refusal_kind.as_str(),
            record.reason.as_str(),
            record.note.as_str(),
        );
        let task = id.and_then(|tid| self.history.tasks.get(&tid));
        push_gated(
            record,
            mission,
            task,
            &mut self.history.ab_gains,
            &mut self.history.ab_experiments,
        );
        let kind = match verdict {
            "rejected" if matches!(failure, Some(AttemptFailureKind::AgentQuality {})) => {
                Some(Kind::Rejected)
            }
            "rejected" | "aborted" | "no_room" | "host_fault" => Some(Kind::GateInfrastructure),
            "conflict" => Some(Kind::Conflict),
            "incompatible" => Some(Kind::Incompatible),
            _ => None,
        };
        if let Some(kind) = kind {
            self.mark(record.at, mission, kind);
            if kind != Kind::GateInfrastructure
                && let Some(t) = id.and_then(|id| self.history.tasks.get_mut(&id))
            {
                t.sent_back = true;
            }
        }
        let gate_ms = int(&record.gate_ms).or_else(|| int(&record.stage_ms));
        if let Some(ms) = gate_ms {
            self.history.gate_runs.push(GateRun {
                at: record.at,
                mission,
                ms,
                owner: false,
                undecided: UNDECIDED.contains(&verdict),
            });
        }
        if let Some(t) = id.and_then(|id| self.history.tasks.get_mut(&id)) {
            let wasted = u64::try_from(gate_ms.unwrap_or(0).div_euclid(1000)).unwrap_or(0);
            t.record_failure(failure, wasted);
        }
    }

    fn landed(&mut self, id: i64, at: i64) {
        let Some(t) = self.history.tasks.get(&id) else {
            return;
        };
        if t.closed_at.is_some() {
            return;
        }
        let quality = match (!t.sent_back, t.frictions.is_empty()) {
            (true, true) => LandingQuality::CleanFirstPass {},
            (true, false) => LandingQuality::FirstPassWithFriction {},
            (false, _) => LandingQuality::Reworked {},
        };
        let landing = Landing {
            at,
            mission: t.mission,
            task: id,
            lead_ms: at.saturating_sub(self.lead_start(t)).max(0),
            quality,
            report_to_live_ms: None,
            reported_at: t.reported_at,
            live_when_landed: false,
        };
        if let Some(obj) = t.objective {
            self.objective_landings
                .entry((t.mission, obj))
                .or_default()
                .push(at);
        }
        if let Some(t) = self.history.tasks.get_mut(&id) {
            t.closed_at = Some(at);
            t.landed = true;
        }
        self.history.landings.push(landing);
    }

    fn lead_start(&self, task: &Task) -> i64 {
        let Some(obj) = task.objective else {
            return task.assigned_at;
        };
        let round = self
            .objective_landings
            .get(&(task.mission, obj))
            .and_then(|ls| ls.iter().copied().filter(|&l| l <= task.assigned_at).max())
            .unwrap_or(i64::MIN);
        self.objective_tasks
            .get(&(task.mission, obj))
            .into_iter()
            .flatten()
            .filter_map(|id| self.history.tasks.get(id))
            .filter(|o| {
                o.assigned_at >= round && o.cancelled_at.is_some_and(|c| c <= task.assigned_at)
            })
            .map(|o| o.assigned_at)
            .fold(task.assigned_at, i64::min)
    }
}

impl History {
    pub(crate) fn from_record(facts: &Facts, messages: &[Message]) -> Self {
        let mut fold = Fold::default();
        let mut control: Vec<&Record> = facts.control.iter().collect();
        control.sort_by_key(|r| r.seq);
        for record in control {
            fold.apply(record);
        }
        let mut history = fold.history;
        history.live_from = match (history.live_from, facts.live_from_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        history.live(facts.undeployed_missions.as_ref());
        history.commands(&facts.commands);
        history.messages(messages);
        history
    }

    pub(crate) fn command_mission(
        &self,
        cmd: &Command,
        by_session: &HashMap<&str, Vec<&Task>>,
    ) -> Option<i64> {
        if let Some((task, _)) = delivery_of(&cmd.key)
            && let Some(t) = self.tasks.get(&task)
        {
            return Some(t.mission);
        }
        by_session
            .get(cmd.session_id.as_str())?
            .iter()
            .filter(|t| t.open_at(cmd.created_at_ms))
            .min_by_key(|t| (t.assigned_at, t.id))
            .map(|t| t.mission)
    }

    fn commands(&mut self, commands: &[Command]) {
        let mut sorted: Vec<&Command> = commands.iter().collect();
        sorted.sort_by_key(|c| c.id);
        let mut by_session: HashMap<&str, Vec<&Task>> = HashMap::new();
        for t in self.tasks.values() {
            by_session.entry(t.session.as_str()).or_default().push(t);
        }
        let mut marks = Vec::new();
        let mut deliveries: BTreeMap<&str, (i64, Vec<Sent>)> = BTreeMap::new();
        let mut stalls = BTreeSet::new();
        for cmd in sorted {
            let mission = self.command_mission(cmd, &by_session);
            let at = cmd.created_at_ms;
            if matches!(cmd.principal.as_str(), "human" | "spawn") {
                let first = cmd.intent.is_none_or(|i| i == cmd.id);
                marks.push(Mark {
                    at: if first {
                        at
                    } else {
                        cmd.intent_at_ms.unwrap_or(at)
                    },
                    mission,
                    kind: if first { Kind::Command } else { Kind::Retry },
                });
            }
            if cmd.succeeded == Some(false) {
                marks.push(Mark {
                    at: cmd.finished_at_ms.unwrap_or(at),
                    mission,
                    kind: Kind::FailedCommand,
                });
            }
            if cmd.principal == "spawn-dispatch" {
                if let Some((task, delivery)) = delivery_of(&cmd.key) {
                    deliveries
                        .entry(delivery)
                        .or_insert_with(|| (task, Vec::new()))
                        .1
                        .push(Sent {
                            id: Some(cmd.id),
                            key: cmd.key.clone(),
                            created_at_ms: cmd.created_at_ms,
                            finished_at_ms: cmd.finished_at_ms,
                            succeeded: cmd.succeeded,
                            error: cmd.error.clone(),
                        });
                }
                if cmd.action.as_deref() == Some("input") {
                    for tag in &cmd.stalls {
                        if let Some((stall, task)) = stall_of(tag)
                            && stalls.insert(stall.to_string())
                        {
                            marks.push(Mark {
                                at,
                                mission: self.tasks.get(&task).map(|t| t.mission),
                                kind: Kind::Stall,
                            });
                        }
                    }
                }
            }
        }
        for (task, attempts) in deliveries.values() {
            let sent: Vec<&Sent> = attempts.iter().collect();
            if delivery_spent(&sent) {
                let last = sent.last().expect("a delivery has an attempt");
                marks.push(Mark {
                    at: last.finished_at_ms.unwrap_or(last.created_at_ms),
                    mission: self.tasks.get(task).map(|t| t.mission),
                    kind: Kind::SpentDelivery,
                });
            }
        }
        self.marks.extend(marks);
    }

    fn messages(&mut self, messages: &[Message]) {
        let mut by_agent: HashMap<&str, Vec<&Task>> = HashMap::new();
        for t in self.tasks.values() {
            by_agent.entry(t.agent.as_str()).or_default().push(t);
        }
        self.tokens = messages
            .iter()
            .map(|msg| {
                let missions: BTreeSet<i64> = by_agent
                    .get(msg.agent.as_str())
                    .into_iter()
                    .flatten()
                    .filter(|t| {
                        t.delivered_at.is_some_and(|d| d <= msg.at_ms)
                            && t.closed_at.is_none_or(|c| msg.at_ms < c)
                    })
                    .map(|t| t.mission)
                    .collect();
                Tokens {
                    at: msg.at_ms,
                    missions: missions.into_iter().collect(),
                    model: msg.model.clone(),
                    count: msg.tokens,
                }
            })
            .collect();
    }

    fn live(&mut self, undeployed: Option<&BTreeSet<i64>>) {
        let mut deploys = self.deploys.clone();
        deploys.sort_unstable();
        for l in &mut self.landings {
            let Some(reported) = l.reported_at else {
                continue;
            };
            if undeployed.is_some_and(|ms| ms.contains(&l.mission)) {
                l.report_to_live_ms = Some(l.at.saturating_sub(reported).max(0));
                l.live_when_landed = true;
                continue;
            }
            let first = deploys.partition_point(|&at| at < l.at);
            l.report_to_live_ms = deploys
                .get(first)
                .map(|d| d.saturating_sub(reported).max(0));
        }
    }

    pub(crate) fn queue_posts(&mut self, items: &[Value]) {
        self.queue = true;
        for item in items {
            let kind = match item["kind"].as_str() {
                Some("owner_decision") => Kind::OwnerDecision,
                Some("steering") => Kind::Steering,
                _ => continue,
            };
            if let Some(at) = item["at_ms"].as_i64() {
                self.marks.push(Mark {
                    at,
                    mission: None,
                    kind,
                });
            }
        }
    }

    pub(crate) fn clip(&mut self, since: i64, until: i64) {
        let inside = |at: i64| since <= at && at < until;
        self.landings.retain(|l| inside(l.at));
        self.marks.retain(|m| inside(m.at));
        self.gate_runs.retain(|r| inside(r.at));
        self.tokens.retain(|t| inside(t.at));
        self.ab_gains.retain(|(at, _, _)| inside(*at));
        self.ab_experiments.retain(|e| inside(e.at_ms));
        let v_since = since.saturating_sub(7 * super::time::DAY_MS);
        self.verifications
            .retain(|v| v_since <= v.at && v.at < until);
        self.tasks
            .retain(|_, t| t.assigned_at < until && t.closed_at.is_none_or(|c| c > since));
    }

    #[cfg(test)]
    pub(crate) fn open_intervals(&self, mission: Option<i64>) -> Vec<(i64, Option<i64>)> {
        self.tasks
            .values()
            .filter(|t| mission.is_none_or(|m| t.mission == m))
            .map(|t| (t.assigned_at, t.closed_at))
            .collect()
    }
}
