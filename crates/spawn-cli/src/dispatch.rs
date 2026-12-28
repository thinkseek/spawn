//! Dispatcher: deterministic policy for workers, mission deliveries, stalls, and supervisor digests.

mod charter;
mod context_view;
pub(crate) mod digest;
#[cfg(test)]
mod digest_tests;
mod drift;
mod jobs;
#[cfg(test)]
mod resume_replay;
mod stall;
mod steal;
mod stops;
mod worker;

pub(crate) use digest::{OPENING as DIGEST_OPENING, heading};
#[cfg(test)]
pub(crate) use jobs::items as job_items;
pub(crate) use stall::Bounds;
pub(crate) use stops::spent as stop_spent;
pub(crate) use worker::reached_with;

use std::collections::{BTreeSet, HashSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde::Deserialize;
use serde_json::Value;
use spawn_core::command::{CommandAction, Submission};
use spawn_core::event::ModelProfile;
use spawn_core::follow_up;
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::observation::{Ambiguity, Observation, SemanticState};
use spawn_core::port::StoreError;
use spawn_core::time::Timestamp;
use spawn_postgres::PostgresStore;

use crate::deliver::{self, Work};
use crate::supervise::{Charter, SUPERVISOR_SESSION};

trait StrErr<T> {
    fn se(self) -> Result<T, String>;
}
impl<T, E: Display> StrErr<T> for Result<T, E> {
    fn se(self) -> Result<T, String> {
        self.map_err(|e| e.to_string())
    }
}

pub(super) fn min_due(due: &mut Option<i64>, at: i64) {
    *due = Some(due.map_or(at, |known| known.min(at)));
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(crate) struct Sent {
    #[serde(default)]
    pub(crate) id: Option<i64>,
    pub(crate) key: String,
    pub(crate) created_at_ms: i64,
    #[serde(default)]
    pub(crate) finished_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) succeeded: Option<bool>,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(crate) struct StopSent {
    pub(crate) id: i64,
    pub(crate) key: String,
    pub(crate) principal: String,
    pub(crate) action: String,
    pub(crate) created_at_ms: i64,
    #[serde(default)]
    pub(crate) finished_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) succeeded: Option<bool>,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) event_id: i64,
    pub(crate) started_at_ms: i64,
    pub(crate) age_ms: i64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(crate) struct FailedResume {
    pub(crate) execution_id: String,
    #[serde(default)]
    pub(crate) command_id: Option<i64>,
    #[serde(default)]
    pub(crate) ended_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) evidence: Option<String>,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

impl FailedResume {
    pub(crate) fn why(&self) -> &str {
        self.evidence
            .as_deref()
            .or(self.error.as_deref())
            .unwrap_or("no evidence recorded")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum BridgeWatch {
    #[default]
    Unwatched,
    Watched,
}

fn deserialize_bridge_watch<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BridgeWatch, D::Error> {
    Ok(if bool::deserialize(d)? {
        BridgeWatch::Watched
    } else {
        BridgeWatch::Unwatched
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DispatchCommandState {
    #[default]
    Idle,
    Open,
}

fn deserialize_dispatch_command_state<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<DispatchCommandState, D::Error> {
    Ok(if bool::deserialize(d)? {
        DispatchCommandState::Open
    } else {
        DispatchCommandState::Idle
    })
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Facts {
    pub(crate) session_id: String,
    pub(crate) agent_id: String,
    #[serde(default)]
    pub(crate) live: bool,
    #[serde(default)]
    pub(crate) execution_id: Option<String>,
    #[serde(
        default,
        rename = "watched",
        deserialize_with = "deserialize_bridge_watch"
    )]
    pub(crate) watch: BridgeWatch,
    #[serde(default)]
    pub(crate) end_cause: Option<String>,
    #[serde(default)]
    pub(crate) observation: Option<Observation>,
    #[serde(default)]
    pub(crate) observation_event_id: Option<i64>,
    #[serde(default)]
    pub(crate) observation_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) evidence_seq: Option<u64>,
    #[serde(default)]
    pub(crate) turn_ended: bool,
    #[serde(default)]
    pub(crate) turn_seq: Option<u64>,
    #[serde(default)]
    pub(crate) checkpoint: Option<String>,
    #[serde(default)]
    pub(crate) episode: Option<i64>,
    #[serde(
        default,
        rename = "open_command",
        deserialize_with = "deserialize_dispatch_command_state"
    )]
    pub(crate) command_state: DispatchCommandState,
    #[serde(default)]
    pub(crate) dispatched: Vec<Sent>,
    #[serde(default)]
    pub(crate) told: BTreeSet<String>,
    #[serde(default)]
    pub(crate) last_delivery: Option<String>,
    #[serde(default)]
    pub(crate) model: ModelProfile,
    #[serde(default)]
    pub(crate) engine: Option<String>,
    #[serde(default)]
    pub(crate) model_label: Option<String>,
    #[serde(default)]
    pub(crate) resumed_young: u32,
    #[serde(default)]
    pub(crate) failed_resume: Option<FailedResume>,
    #[serde(default)]
    pub(crate) recovered: Option<i64>,
    #[serde(default)]
    pub(crate) stops: Vec<StopSent>,
    #[serde(default)]
    pub(crate) charter: Option<charter::Records>,
    #[serde(default)]
    pub(crate) jobs: Vec<Job>,
    #[serde(default)]
    pub(crate) last_liveness_recovery_ms: Option<i64>,
}

fn stopped_at_prompt(observation: &Observation) -> bool {
    observation.ambiguity == Some(Ambiguity::TurnStoppedIdle) || observation.waits_on_own_job()
}

impl Facts {
    pub(crate) const fn has_open_command(&self) -> bool {
        matches!(self.command_state, DispatchCommandState::Open)
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        let checks = [
            (
                self.turn_ended && self.turn_seq.is_none(),
                "`turn_ended` without the `turn_seq` of its end",
            ),
            (
                self.live && self.execution_id.is_none(),
                "live without an `execution_id`",
            ),
            (
                !self.live && (!self.stops.is_empty() || !self.jobs.is_empty()),
                "`stops` and `jobs` belong to a live execution",
            ),
            (
                self.execution_id.is_none()
                    && (self.turn_seq.is_some() || self.recovered.is_some()),
                "`turn_seq` and `recovered` belong to an execution",
            ),
            (
                self.model_label.is_some() && self.engine.as_deref().is_none_or(|e| e == "claude"),
                "`model_label` belongs to an engine besides claude",
            ),
            (
                self.charter.is_some() != (self.session_id == SUPERVISOR_SESSION),
                "`charter` is the supervisor's, and only the supervisor's",
            ),
            (
                self.observation_event_id.is_some() != self.observation_at_ms.is_some()
                    || (self.observation.is_some() && self.observation_event_id.is_none()),
                "a judgement's event id and time are one event's",
            ),
        ];
        for (bad, why) in checks {
            if bad {
                return Err(format!("{}: {why}", self.session_id));
            }
        }
        Ok(())
    }

    pub(crate) fn sent(&self, key: &str) -> Option<&Sent> {
        self.dispatched.iter().find(|sent| sent.key == key)
    }

    pub(crate) fn current_observation(&self) -> Option<&Observation> {
        self.observation.as_ref().filter(|obs| {
            self.evidence_seq
                .is_none_or(|latest| obs.based_on_seq.0 >= latest)
        })
    }

    pub(crate) fn stopping(&self) -> bool {
        self.live && !self.stops.is_empty()
    }

    pub(crate) fn live_and_free(&self) -> bool {
        self.live && self.command_state == DispatchCommandState::Idle
    }

    pub(crate) fn turn_stopped_idle(&self) -> bool {
        self.live_and_free() && self.current_observation().is_some_and(stopped_at_prompt)
    }

    pub(crate) fn waits_on_own_job(&self) -> bool {
        self.live
            && self
                .current_observation()
                .is_some_and(Observation::waits_on_own_job)
    }

    pub(crate) fn report_blocker(&self) -> Option<&'static str> {
        if !self.live {
            return Some("worker not live");
        }
        if self.command_state == DispatchCommandState::Open {
            return Some("command in flight");
        }
        if !self.turn_ended {
            return Some("turn has not ended in the transcript");
        }
        let Some(latest) = self.observation.as_ref() else {
            return Some("no observation");
        };
        match self.current_observation() {
            Some(current) if stopped_at_prompt(current) => None,
            None if latest.fingerprint.is_some() => Some("observation is stale and model-judged"),
            None if stopped_at_prompt(latest) => None,
            Some(_) | None => Some("latest observation is not stopped at a prompt"),
        }
    }

    pub(crate) fn report_due(&self) -> bool {
        self.report_blocker().is_none()
    }

    pub(crate) fn idle_at_prompt(&self) -> bool {
        self.live_and_free()
            && self.current_observation().is_some_and(|obs| {
                obs.ambiguity == Some(Ambiguity::TurnStoppedIdle)
                    && matches!(obs.state, SemanticState::Waiting | SemanticState::Completed)
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    Attention,
    NudgeFailed,
    ResumeFailed,
    Completed,
    Idle,
    Mission,
    Report,
    Approved,
    Human,
    DeliveryFailed,
    StopFailed,
    Disk,
    DiskRecovered,
    GateRoom,
    GateHostFault,
    GateBaseDisagrees,
    MainRed,
    MainGreen,
    SourceAway,
    SourceBack,
    Stalled,
    Charter,
    BackgroundJob,
    HoldExpired,
    ObjectiveYielded,
    ObjectiveSolved,
    OverBudget,
    ObjectiveOrder,
    DrainExpired,
    ModelFinal,
    EngineUnavailable,
    MainAdvanced,
    Drift,
    FollowUp,
    OperationalAlert,
}

impl Why {
    pub(crate) fn is_news(self) -> bool {
        matches!(
            self,
            Self::DiskRecovered
                | Self::Approved
                | Self::Human
                | Self::GateHostFault
                | Self::GateBaseDisagrees
                | Self::MainRed
                | Self::MainGreen
                | Self::SourceAway
                | Self::SourceBack
                | Self::HoldExpired
                | Self::ObjectiveSolved
                | Self::DrainExpired
                | Self::ModelFinal
                | Self::MainAdvanced
                | Self::FollowUp
                | Self::OperationalAlert
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Escalation {
    pub(crate) session_id: String,
    pub(crate) id: String,
    pub(crate) why: Why,
    pub(crate) line: String,
    pub(crate) since_ms: Option<i64>,
}

impl Escalation {
    pub(super) fn new(
        session_id: impl Into<String>,
        id: String,
        why: Why,
        line: String,
        since_ms: Option<i64>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            id,
            why,
            line: digest::wrap_untrusted_worker_output(line),
            since_ms,
        }
    }

    pub(crate) fn about(facts: &Facts, id: String, why: Why, line: String) -> Self {
        Self::new(
            facts.session_id.clone(),
            id,
            why,
            line,
            facts.observation_at_ms,
        )
    }

    pub(crate) fn tag(&self) -> String {
        format!("{} {}", self.session_id, self.id)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Order {
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    pub(crate) key: String,
    pub(crate) action: CommandAction,
    pub(crate) task: Option<i64>,
}

impl Order {
    pub(crate) fn to(facts: &Facts, key: String, action: CommandAction) -> Self {
        Self {
            agent_id: facts.agent_id.clone(),
            session_id: facts.session_id.clone(),
            key,
            action,
            task: None,
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Plan {
    pub(crate) delivered: Vec<(i64, i64)>,
    pub(crate) reissues: Vec<deliver::Reissue>,
    pub(crate) orders: Vec<Order>,
    pub(crate) pending: Vec<Escalation>,
    pub(crate) told: Vec<Escalation>,
}

pub(crate) const DISPATCHER: &str = "spawn-dispatch";

fn is_worker(facts: &Facts) -> bool {
    facts.agent_id.starts_with("agent_worker_") || facts.agent_id.starts_with("agent_resident_")
}

#[cfg(test)]
pub(crate) fn decide(rows: &[Facts], supervised: bool, now_ms: i64, spawn: &str) -> Plan {
    decide_with(rows, &Work::default(), &[], supervised, now_ms, spawn)
}

#[cfg(test)]
pub(crate) fn decide_with(
    rows: &[Facts],
    work: &Work,
    host: &[Escalation],
    supervised: bool,
    now_ms: i64,
    spawn: &str,
) -> Plan {
    decide_with_deferred(
        rows,
        work,
        host,
        supervised,
        now_ms,
        spawn,
        &BTreeSet::new(),
    )
}

pub(crate) fn decide_with_deferred(
    rows: &[Facts],
    work: &Work,
    host: &[Escalation],
    supervised: bool,
    now_ms: i64,
    spawn: &str,
    deferred_sessions: &BTreeSet<String>,
) -> Plan {
    let supervisor = rows.iter().find(|f| f.session_id == SUPERVISOR_SESSION);
    let told = digest::told(supervisor);
    let mut plan = Plan {
        delivered: deliver::delivered(work, rows),
        reissues: deliver::reissues(work, rows, now_ms),
        orders: deliver::orders(work, rows, now_ms),
        ..Plan::default()
    };
    let in_flight = work.in_flight();
    for facts in rows.iter().filter(|f| is_worker(f)) {
        let decision = if facts.stopping() {
            stops::pursue(facts, now_ms)
        } else if work.managed(&facts.session_id) && !in_flight.contains(facts.session_id.as_str())
        {
            continue;
        } else {
            worker::decide_worker(facts, now_ms)
        };
        match decision {
            worker::Decision::Nothing => {}
            worker::Decision::Act(order) => plan.orders.push(order),
            worker::Decision::Escalate(esc) => plan.pending.push(esc),
        }
    }
    plan.pending.extend(deliver::news_items(work, rows));
    plan.pending
        .extend(supervisor.and_then(charter::escalation));
    plan.pending.extend_from_slice(host);
    (plan.told, plan.pending) = std::mem::take(&mut plan.pending)
        .into_iter()
        .partition(|item| told.contains(&item.tag()));
    plan.told.retain(|item| !item.why.is_news());
    if let Some(supervisor) = supervisor.filter(|_| supervised) {
        plan.orders
            .extend(digest::order_at(supervisor, &plan.pending, spawn, now_ms));
        if plan.pending.is_empty() {
            let signals = idle_drain_signals(&plan, rows, work, deferred_sessions);
            plan.orders.extend(digest::idle_drain_order_at(
                supervisor, &signals, spawn, now_ms,
            ));
        }
    }
    plan
}

fn deferred_follow_up_sessions(
    open: &[follow_up::OpenFollowUp],
    db_now: Timestamp,
) -> BTreeSet<String> {
    open.iter()
        .filter(|row| row.due_at() > db_now)
        .map(|row| row.session_id().as_str().to_string())
        .collect()
}

fn idle_drain_signals(
    plan: &Plan,
    rows: &[Facts],
    work: &Work,
    deferred_sessions: &BTreeSet<String>,
) -> Vec<digest::DrainSignal> {
    if deferred_sessions.contains(SUPERVISOR_SESSION) {
        return Vec::new();
    }
    let mut signals: Vec<_> = plan
        .told
        .iter()
        .filter(|item| !deferred_sessions.contains(item.session_id.as_str()))
        .map(|item| digest::DrainSignal::ToldItem {
            since_ms: item.since_ms,
        })
        .collect();
    let told_sessions: BTreeSet<&str> = plan.told.iter().map(|i| i.session_id.as_str()).collect();
    for facts in rows {
        if !deferred_sessions.contains(facts.session_id.as_str())
            && !told_sessions.contains(facts.session_id.as_str())
            && dangling_ephemeral(facts, work)
        {
            signals.push(digest::DrainSignal::DanglingWorker {
                session_id: facts.session_id.clone(),
                since_ms: facts.observation_at_ms,
            });
        }
    }
    signals
}

fn idle_drain_wake_ms(
    plan: &Plan,
    rows: &[Facts],
    work: &Work,
    deferred_sessions: &BTreeSet<String>,
    supervised: bool,
    spawn: &str,
    now_ms: i64,
) -> Option<i64> {
    if !supervised {
        return None;
    }
    let supervisor = rows.iter().find(|f| f.session_id == SUPERVISOR_SESSION)?;
    let signals = idle_drain_signals(plan, rows, work, deferred_sessions);
    digest::idle_drain_wake_at(supervisor, &signals, spawn, now_ms)
}

fn dangling_ephemeral(facts: &Facts, work: &Work) -> bool {
    if !facts.live
        || !facts.agent_id.starts_with("agent_worker_")
        || facts.command_state == DispatchCommandState::Open
        || facts.stopping()
    {
        return false;
    }
    let mut has_task = false;
    for task in work
        .tasks
        .iter()
        .filter(|t| t.session_id == facts.session_id)
    {
        has_task = true;
        if !matches!(
            task.state,
            TaskState::Accepted | TaskState::Landed | TaskState::Cancelled
        ) {
            return false;
        }
    }
    has_task
        && facts.current_observation().is_some_and(|obs| {
            obs.state == SemanticState::Completed
                || (obs.ambiguity == Some(Ambiguity::TurnStoppedIdle)
                    && obs.state == SemanticState::Waiting)
        })
}

fn parse_facts(raw: Value) -> Result<Vec<Facts>, String> {
    let rows: Vec<Facts> =
        serde_json::from_value(raw).map_err(|e| format!("dispatch facts: {e}"))?;
    for row in &rows {
        row.check().map_err(|e| format!("dispatch facts: {e}"))?;
    }
    Ok(rows)
}

pub(crate) fn load(
    store: &PostgresStore,
    waits: deliver::Waits,
) -> Result<(Vec<Facts>, Work), String> {
    load_with_work(store, waits, None)
}

pub(crate) fn load_with_work(
    store: &PostgresStore,
    waits: deliver::Waits,
    prefetched_work: Option<Work>,
) -> Result<(Vec<Facts>, Work), String> {
    let rows = parse_facts(store.dispatch_facts().se()?)?;
    let mut work = match prefetched_work {
        Some(work) => work,
        None => Work::load(store)?,
    };
    work.waits = waits;
    work.engines = crate::serve::capabilities::current_engines();
    Ok((rows, work))
}

pub(crate) fn load_if_permitted(
    store: &PostgresStore,
    waits: deliver::Waits,
) -> Result<Option<(Vec<Facts>, Work)>, String> {
    let raw = match store.dispatch_facts() {
        Ok(raw) => raw,
        Err(StoreError::Rejected(_)) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let rows = parse_facts(raw)?;
    let Some(mut work) = Work::load_if_permitted(store)? else {
        return Ok(None);
    };
    work.waits = waits;
    work.engines = crate::serve::capabilities::current_engines();
    Ok(Some((rows, work)))
}

fn record_list<'a>(bundle: &'a Value, key: &str) -> Result<&'a [Value], String> {
    bundle
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("dispatch records: missing array `{key}`"))
}

fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

fn submit(
    store: &PostgresStore,
    principal: &Principal,
    order: Order,
    expected_remote_gen: Option<i64>,
) -> Result<bool, String> {
    let task = deliver::delivered_task(&order.key);
    let submission = Submission {
        agent_id: AgentId::new(order.agent_id).se()?,
        session_id: SessionId::new(order.session_id).se()?,
        idempotency_key: IdempotencyKey::new(order.key).se()?,
        action: order.action,
    };
    let submitted = match task {
        None => store.session_local_submit(principal, &submission).se()?,
        Some(task) => store
            .task_delivery_submit_fenced(task, principal, &submission, expected_remote_gen)
            .se()?,
    };
    Ok(submitted.is_some())
}

pub(crate) struct Reading {
    pub(crate) rows: Vec<Facts>,
    pub(crate) work: Work,
    pub(crate) plan: Plan,
    pub(crate) lines: Vec<String>,
    pub(crate) due_ms: Option<i64>,
    pub(crate) drifts: Vec<spawn_postgres::PendingDrift>,
}

static ORDER_LOGGED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

type RecordExtractor = (&'static str, fn(&[Value]) -> Vec<Escalation>);

fn record_items(
    store: &PostgresStore,
    work: &Work,
) -> Result<(Vec<Escalation>, Result<stall::Stalls, String>), String> {
    let (bundle, notices, operational, stalls) = if let Ok([bundle, notices, operational, stalls]) =
        store.dispatch_alert_inputs(&digest::MAIN_NOTICE_KINDS)
    {
        (
            bundle,
            serde_json::from_value(notices).map_err(|e| format!("alert rows: {e}"))?,
            serde_json::from_value(operational)
                .map_err(|e| format!("open operational alert rows: {e}"))?,
            Ok(stalls),
        )
    } else {
        let bundle = store
            .dispatch_records()
            .map_err(|e| format!("dispatch records: {e}"))?;
        let read_alerts = |res: Result<Vec<Value>, StoreError>, label: &str| match res {
            Ok(rows) => Ok(rows),
            Err(StoreError::Rejected(_)) => Ok(Vec::new()),
            Err(e) => Err(format!("{label}: {e}")),
        };
        let notices = read_alerts(
            store.alert_rows_of(&digest::MAIN_NOTICE_KINDS),
            "alert rows",
        )?;
        let operational = match store.open_alert_rows() {
            Ok(mut v) => serde_json::from_value(
                v.get_mut("rows")
                    .map_or_else(|| Value::Array(Vec::new()), Value::take),
            )
            .map_err(|e| format!("open operational alert rows: {e}"))?,
            Err(StoreError::Rejected(_)) => Vec::new(),
            Err(e) => return Err(format!("open operational alert rows: {e}")),
        };
        (bundle, notices, operational, store.stall_facts())
    };
    let extractors: [RecordExtractor; 12] = [
        ("gate_room_escalations", crate::disk::gate_room_escalations),
        (
            "gate_host_fault_escalations",
            digest::host_fault_escalations,
        ),
        ("gate_base_disagrees_alerts", digest::base_disagrees_alerts),
        ("main_red_news", digest::main_red_news),
        ("source_away_news", digest::source_away_news),
        ("over_budget_escalations", digest::over_budget_escalations),
        ("objective_yields", digest::objective_yields),
        ("objective_solved_news", digest::objective_solved),
        ("objective_backlogs", digest::objective_order),
        ("hold_expiries", digest::hold_expiries),
        ("drain_expiries", digest::drain_expiries),
        ("model_finals", digest::model_finals),
    ];
    let mut host = Vec::new();
    for (key, f) in extractors {
        host.extend(f(record_list(&bundle, key)?));
    }
    host.extend(digest::main_advanced_news(&notices, |mid| work.paused(mid)));
    host.extend(digest::supervisor_operational_alerts(&operational, &host));
    let stalls = stalls
        .se()
        .and_then(|v| serde_json::from_value(v).map_err(|e| format!("stall facts: {e}")));
    Ok((host, stalls))
}

type PrefetchedFollowUps = (i64, Timestamp, Vec<follow_up::OpenFollowUp>);

struct ReadPlanOpts<'a> {
    bounds: &'a Bounds,
    supervised: bool,
    spawn: &'a str,
    deployed: Option<&'a Charter>,
    prefetched_follow_ups: Option<PrefetchedFollowUps>,
}

pub(crate) fn read_plan(
    store: &PostgresStore,
    loaded: (Vec<Facts>, Work),
    disk: impl FnOnce(i64) -> Vec<Escalation>,
    bounds: &Bounds,
    supervised: bool,
    spawn: &str,
    deployed: Option<&Charter>,
) -> Result<Reading, String> {
    read_plan_with_follow_ups(
        store,
        loaded,
        disk,
        ReadPlanOpts {
            bounds,
            supervised,
            spawn,
            deployed,
            prefetched_follow_ups: None,
        },
    )
}

fn read_plan_with_follow_ups(
    store: &PostgresStore,
    loaded: (Vec<Facts>, Work),
    disk: impl FnOnce(i64) -> Vec<Escalation>,
    opts: ReadPlanOpts<'_>,
) -> Result<Reading, String> {
    let (rows, work) = loaded;
    let mut lines = Vec::new();
    let now = now_ms();
    let mut host = disk(now);
    let (records, stalls) = record_items(store, &work)?;
    host.extend(records);
    let mut due = collect_plan_timers(&work, &rows, opts.supervised, now);
    let mut soon = |at: i64| {
        if at > now {
            min_due(&mut due, at);
        }
    };
    match stalls {
        Ok(stalls) => {
            host.extend(stall::items(&rows, &work, &stalls, opts.bounds));
            let on_host = |at: i64| now.saturating_add(at.saturating_sub(stalls.now_ms));
            if let Some(at) = stall::next_due(&rows, &work, &stalls, opts.bounds) {
                soon(on_host(at));
            }
            if let Some(at) = jobs::next_due(&rows, opts.bounds.job) {
                soon(on_host(at));
            }
        }
        Err(error) => lines.push(format!("dispatch: stalls: {error}")),
    }
    host.extend(jobs::items(&rows, opts.bounds.job));
    let drifts = match store.pending_drifts() {
        Ok(drifts) => drifts,
        Err(StoreError::Rejected(_)) => Vec::new(),
        Err(error) => {
            lines.push(format!("dispatch: drifts: {error}"));
            Vec::new()
        }
    };
    host.extend(drift::escalations(&drifts));
    let deferred_sessions = read_follow_ups(
        store,
        &mut host,
        &mut lines,
        &mut soon,
        opts.prefetched_follow_ups,
    );
    let mut plan = decide_with_deferred(
        &rows,
        &work,
        &host,
        opts.supervised,
        now,
        opts.spawn,
        &deferred_sessions,
    );
    if let Ok(mut logged) = ORDER_LOGGED.lock() {
        lines.extend(
            plan.pending
                .iter()
                .filter(|i| i.why == Why::ObjectiveOrder && logged.insert(i.tag()))
                .map(|i| format!("dispatch: {}", i.line)),
        );
    }
    if let Some(at) = idle_drain_wake_ms(
        &plan,
        &rows,
        &work,
        &deferred_sessions,
        opts.supervised,
        opts.spawn,
        now,
    ) {
        soon(at);
    }
    if let Some(deployed) = opts.deployed.filter(|_| opts.supervised) {
        charter::give(&mut plan, &rows, deployed);
        lines.extend(context_view::give(&mut plan, &rows, || {
            crate::coord_view::CoordinatorView::read(store)
        }));
    }
    Ok(Reading {
        rows,
        work,
        plan,
        lines,
        due_ms: due,
        drifts,
    })
}

fn collect_plan_timers(work: &Work, rows: &[Facts], supervised: bool, now: i64) -> Option<i64> {
    let mut due = None;
    let mut soon = |at: i64| {
        if at > now {
            min_due(&mut due, at);
        }
    };
    if let Some(at) = deliver::next_due(work, rows, now) {
        soon(at);
    }
    for facts in rows.iter().filter(|f| is_worker(f)) {
        if let Some(at) = stops::next_due(facts) {
            soon(at);
        }
        if let Some(left) = worker::due_in(facts, now) {
            soon(now.saturating_add(left));
        }
    }
    if supervised
        && let Some(sup) = rows.iter().find(|f| f.session_id == SUPERVISOR_SESSION)
        && let Some(left) = digest::due_in(sup, now)
    {
        soon(now.saturating_add(left));
    }
    due
}

fn read_follow_ups(
    store: &PostgresStore,
    host: &mut Vec<Escalation>,
    lines: &mut Vec<String>,
    soon: &mut impl FnMut(i64),
    prefetched: Option<PrefetchedFollowUps>,
) -> BTreeSet<String> {
    let fetched = if let Some(cached) = prefetched {
        Ok(cached)
    } else {
        let host_now = now_ms();
        store
            .open_follow_ups()
            .map(|(db_now, open)| (host_now, db_now, open))
    };
    match fetched {
        Ok((host_now, db_now, open)) => {
            for row in follow_up::due(&open, db_now) {
                host.push(Escalation::new(
                    row.session_id().as_str(),
                    row.id().escalation_id(),
                    Why::FollowUp,
                    row.note().as_str().to_string(),
                    Some(row.due_at().0),
                ));
            }
            if let Some(at) = follow_up::next_due(&open, db_now) {
                soon(host_now.saturating_add(at.0.saturating_sub(db_now.0)));
            }
            deferred_follow_up_sessions(&open, db_now)
        }
        Err(StoreError::Rejected(_)) => BTreeSet::new(),
        Err(error) => {
            lines.push(format!("dispatch: follow-ups: {error}"));
            BTreeSet::new()
        }
    }
}

fn steal_first(
    store: &PostgresStore,
    waits: deliver::Waits,
    read: (Vec<Facts>, Work),
    lines: &mut Vec<String>,
) -> Result<(Vec<Facts>, Work), String> {
    if steal::enabled(crate::config::env_value(steal::ENV).as_deref())
        && steal::run(store, &read.1, lines)
    {
        return load(store, waits);
    }
    Ok(read)
}

fn cancel_stale_continue_nudges(
    store: &PostgresStore,
    work: &Work,
    rows: &[Facts],
    now: i64,
    lines: &mut Vec<String>,
) -> bool {
    let mut targets = Vec::new();
    for facts in rows
        .iter()
        .filter(|f| f.command_state == DispatchCommandState::Open && is_worker(f))
    {
        let cooldown = facts
            .last_liveness_recovery_ms
            .is_some_and(|at| now.saturating_sub(at) < worker::RECOVERY_COOLDOWN_MS);
        let left_delivered = work
            .tasks
            .iter()
            .filter(|t| t.session_id == facts.session_id)
            .max_by_key(|t| t.id)
            .is_some_and(|t| t.state != TaskState::Delivered);
        let reason = if cooldown {
            "suppressed during liveness recovery cooldown"
        } else if left_delivered {
            "task left delivered state"
        } else {
            continue;
        };
        targets.push((facts.session_id.as_str(), reason));
    }
    if targets.is_empty() {
        return false;
    }
    let sessions: Vec<_> = targets.iter().map(|(id, _)| *id).collect();
    let mut grouped = store.dispatch_continues(&sessions).ok();
    let mut cancelled_any = false;
    for (session, reason) in targets {
        let ids = match &mut grouped {
            Some(rows) => rows.remove(session).unwrap_or_default(),
            None => match store.open_continue_commands(session) {
                Ok(ids) => ids,
                Err(err) => {
                    lines.push(format!("dispatch: open continues on {session}: {err}"));
                    continue;
                }
            },
        };
        for id in ids {
            match store.cancel_open_command(id, reason) {
                Ok(true) => {
                    cancelled_any = true;
                    lines.push(format!(
                        "dispatch: cancelled continue #{id} on {session}: {reason}"
                    ));
                }
                Ok(false) => {}
                Err(err) => lines.push(format!("dispatch: cancel continue #{id}: {err}")),
            }
        }
    }
    cancelled_any
}

fn apply_delivered_and_reissues(
    store: &PostgresStore,
    delivered: Vec<(i64, i64)>,
    reissues: Vec<deliver::Reissue>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    for (task, command) in delivered {
        store.task_delivered(task, command).se()?;
        lines.push(format!(
            "dispatch: task #{task} delivered (command {command})"
        ));
    }
    for reissue in reissues {
        let attempts = serde_json::to_value(&reissue.attempts).se()?;
        lines.push(match store.task_reissue(reissue.task, &attempts) {
            Ok(new) => format!(
                "dispatch: task #{} re-issued as task #{new}: its delivery never reached its \
                 worker ({} attempts, nothing typed)",
                reissue.task,
                reissue.attempts.len()
            ),
            Err(error) => format!("dispatch: re-issue of task #{}: {error}", reissue.task),
        });
    }
    Ok(())
}

fn reconcile_told_follow_ups(
    store: &PostgresStore,
    rows: &[Facts],
    lines: &mut Vec<String>,
) -> Option<PrefetchedFollowUps> {
    let supervisor = rows.iter().find(|f| f.session_id == SUPERVISOR_SESSION)?;
    let told_tags = digest::told(Some(supervisor));
    if !told_tags.iter().any(|tag| is_follow_up_told_tag(tag)) {
        return None;
    }
    let host_now = now_ms();
    let (db_now, open) = match store.open_follow_ups() {
        Ok(fetched) => fetched,
        Err(StoreError::Rejected(_)) => return None,
        Err(error) => {
            lines.push(format!("dispatch: follow-ups: {error}"));
            return None;
        }
    };
    let matched: Vec<_> = open
        .iter()
        .filter_map(|row| {
            let tag = format!("{} {}", row.session_id().as_str(), row.id().escalation_id());
            told_tags.contains(&tag).then_some((tag, row.id()))
        })
        .collect();
    if matched.is_empty() {
        return Some((host_now, db_now, open));
    }
    let tags: Vec<String> = matched.iter().map(|(tag, _)| tag.clone()).collect();
    let commands = match store.delivered_dispatch_commands(SUPERVISOR_SESSION, &tags) {
        Ok(commands) => commands,
        Err(error) => {
            lines.push(format!("dispatch: follow-up delivered commands: {error}"));
            return Some((host_now, db_now, open));
        }
    };
    let mut reconciled_any = false;
    for (tag, id) in matched {
        let Some(command_id) = commands.get(&tag).copied() else {
            continue;
        };
        match store.follow_up_told(id, command_id) {
            Ok(()) => {
                reconciled_any = true;
                lines.push(format!(
                    "dispatch: follow-up #{} marked told (command {})",
                    id.as_i64(),
                    command_id.0
                ));
            }
            Err(error) => lines.push(format!(
                "dispatch: follow-up #{} told mark: {error}",
                id.as_i64()
            )),
        }
    }
    (!reconciled_any).then_some((host_now, db_now, open))
}

fn is_follow_up_told_tag(tag: &str) -> bool {
    tag.rsplit_once(" follow-up-")
        .is_some_and(|(_, id)| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
pub(crate) fn step(
    store: &Arc<PostgresStore>,
    supervised: bool,
    spawn: &str,
    root: Option<&Path>,
    disk: &crate::disk::Monitor,
    bounds: &Bounds,
    waits: deliver::Waits,
) -> Result<(Vec<String>, Option<i64>), String> {
    let env = DispatchEnv {
        supervised,
        spawn,
        root,
        disk,
        bounds,
        waits,
    };
    step_with_options(store, &env, None, true)
}

/// The loop-stable inputs of one dispatch pass.
pub(crate) struct DispatchEnv<'a> {
    pub(crate) supervised: bool,
    pub(crate) spawn: &'a str,
    pub(crate) root: Option<&'a Path>,
    pub(crate) disk: &'a crate::disk::Monitor,
    pub(crate) bounds: &'a Bounds,
    pub(crate) waits: deliver::Waits,
}

pub(crate) fn step_with_options(
    store: &Arc<PostgresStore>,
    env: &DispatchEnv<'_>,
    prefetched_work: Option<Work>,
    run_main_sync: bool,
) -> Result<(Vec<String>, Option<i64>), String> {
    let (mut rows, mut work) = load_with_work(store, env.waits, prefetched_work)?;
    let mounts = env.root.map(deliver::Mounts::of_host);
    let mut lines = mounts.as_ref().map_or_else(Vec::new, |m| {
        deliver::collect_reports(store, &work, &rows, m, now_ms())
    });
    if !lines.is_empty() {
        (rows, work) = load(store, env.waits)?;
    }
    (rows, work) = steal_first(store, env.waits, (rows, work), &mut lines)?;
    if let Some(m) = &mounts {
        lines.extend(deliver::materialize_contexts(
            Some(store.as_ref()),
            &work,
            m,
        ));
    }
    lines.extend(crate::ack::answers(store, &rows, env.root, now_ms()));
    if cancel_stale_continue_nudges(store, &work, &rows, now_ms(), &mut lines) {
        (rows, work) = load(store, env.waits)?;
    }
    if run_main_sync {
        digest::sync_external_main(store, "dispatch", &mut lines);
    }
    if env.root.is_some() && work.tasks.iter().any(|t| t.contract.is_some()) {
        let judged = crate::drift::checkpoints(store);
        lines.extend(judged.lines);
        if judged.extended {
            (rows, work) = load(store, env.waits)?;
            if let Some(m) = &mounts {
                lines.extend(deliver::materialize_contexts(
                    Some(store.as_ref()),
                    &work,
                    m,
                ));
            }
        }
    }
    let mut prefetched_follow_ups = reconcile_told_follow_ups(store, &rows, &mut lines);
    if let Some(m) = &mounts {
        let collected = crate::follow_up_files::collect(store, &rows, m);
        if !collected.is_empty() {
            prefetched_follow_ups = None;
        }
        lines.extend(collected);
    }
    let Reading {
        rows,
        work,
        mut plan,
        lines: read,
        mut due_ms,
        drifts,
    } = read_plan_with_follow_ups(
        store,
        (rows, work),
        |now| env.disk.escalations(now),
        ReadPlanOpts {
            bounds: env.bounds,
            supervised: env.supervised,
            spawn: env.spawn,
            deployed: Some(&Charter::deployed(env.spawn)),
            prefetched_follow_ups,
        },
    )?;
    lines.extend(read);
    if env.disk.below_floor() {
        let held = crate::disk::hold_new_executions(&mut plan.orders);
        if held > 0 {
            lines.push(format!(
                "dispatch: held {held} new execution(s): free disk is under SPAWN_DISK_FLOOR_GB"
            ));
        }
    }
    apply_delivered_and_reissues(store, plan.delivered, plan.reissues, &mut lines)?;
    let principal = Principal::new(DISPATCHER).se()?;
    persist_accepted_worker_commits(store, env.root, &work, &mut lines);
    run_orders(
        store,
        &principal,
        mounts.as_ref(),
        &work,
        plan.orders,
        &mut lines,
    )?;
    drift::react(store, env.root, &rows, &drifts, &principal, &mut lines);
    let at = now_ms();
    if let Some(left) = env.disk.due_in(at)
        && left > 0
    {
        min_due(&mut due_ms, at.saturating_add(left));
    }
    Ok((lines, due_ms))
}

fn run_orders(
    store: &Arc<PostgresStore>,
    principal: &Principal,
    mounts: Option<&deliver::Mounts>,
    work: &Work,
    orders: Vec<Order>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let root = mounts.map(deliver::Mounts::root);
    for mut order in orders {
        let own_text = deliver::text_len(&order.action);
        if let Some(task) = deliver::notice_task(&order.key) {
            match set_aside_before(store, root, work, task, &mut order) {
                Ok(line) => lines.extend(line),
                Err(error) => {
                    lines.push(format!("deliver: {error}"));
                    continue;
                }
            }
        }
        let mut expected_remote_gen = None;
        if let Some(root) = root {
            match fork_before(store, root, &mut order) {
                Ok(line) => lines.extend(line),
                Err(error) => {
                    lines.push(format!("deliver: {error}; tried again next pass"));
                    continue;
                }
            }
            match reconcile_before(store, root, &order) {
                Ok((line, expected)) => {
                    lines.extend(line);
                    expected_remote_gen = expected;
                }
                Err(held) => {
                    lines.push(held);
                    continue;
                }
            }
            match merge_main_before(store, root, &mut order) {
                Ok(line) => lines.extend(line),
                Err(held) => {
                    lines.push(held);
                    continue;
                }
            }
        }
        if !prepare_context(store, work, mounts, &mut order, own_text, lines) {
            continue;
        }
        let line = format!("dispatch: {} -> {}", order.key, order.session_id);
        let delivers = deliver::delivered_task(&order.key).is_some();
        let admitted = match crate::admission::admit_local_order(store, work, &order) {
            Ok(admitted) => admitted,
            Err(blocked) => {
                lines.push(format!("{line}: {blocked}"));
                continue;
            }
        };
        if let Some(m) = mounts
            && let Err(error) = deliver::mark_delivery(m, &order)
        {
            lines.push(format!("deliver: {error}"));
        }
        let key_for_receipt = order.key.clone();
        let submitted = if let Some(adm) = &admitted {
            match crate::admission::execute_outbound_guarded(store, adm, |_| {
                let sent = submit(store, principal, order, expected_remote_gen)?;
                Ok(crate::admission::OutboundOutcome::fence_completed(
                    sent,
                    sent,
                    &key_for_receipt,
                ))
            }) {
                Ok(sent) => sent,
                Err(blocked) => {
                    lines.push(format!("{line}: {blocked}"));
                    continue;
                }
            }
        } else {
            submit(store, principal, order, expected_remote_gen)?
        };
        if submitted {
            lines.push(line);
        } else if delivers {
            lines.push(format!(
                "{line}: not sent, the task no longer waits for a delivery here"
            ));
        } else {
            lines.push(format!(
                "{line}: not sent, the session holds a task delivered to a node"
            ));
        }
    }
    Ok(())
}

fn prepare_context(
    store: &PostgresStore,
    work: &Work,
    mounts: Option<&deliver::Mounts>,
    order: &mut Order,
    own_text: usize,
    lines: &mut Vec<String>,
) -> bool {
    let mount = mounts.map_or(deliver::Mount::Unknown, |m| m.mount(&order.agent_id));
    let context = || {
        mounts.map_or_else(
            || Err("no workspace root".to_string()),
            |m| deliver::context_store(m.root()),
        )
    };
    match deliver::prepare(
        Some(store),
        work,
        order.task,
        &mut order.action,
        own_text,
        &mount,
        context,
    ) {
        Ok(line) => {
            lines.extend(line);
            true
        }
        Err(error) => {
            lines.push(format!(
                "deliver: {} waits: its task's context is not written ({error}); tried again next pass",
                order.key
            ));
            false
        }
    }
}

type PinnedTaskKey = (Option<PathBuf>, PathBuf, i64);
type PinnedTaskCache = Mutex<HashSet<PinnedTaskKey>>;

fn pinned_accepted_tasks_cache() -> &'static PinnedTaskCache {
    static CACHE: OnceLock<PinnedTaskCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn mark_pinned_accepted_task(cache: &PinnedTaskCache, key: PinnedTaskKey) {
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.len() >= 4096 {
        guard.clear();
    }
    guard.insert(key);
}

fn persist_accepted_worker_commits(
    store: &PostgresStore,
    root: Option<&Path>,
    work: &Work,
    lines: &mut Vec<String>,
) {
    let Some(root) = root else {
        return;
    };
    let default_repo = crate::config::env_value("SPAWN_GIT_REPO").map(PathBuf::from);
    let cache = pinned_accepted_tasks_cache();
    for task in work.tasks.iter().filter(|t| t.state == TaskState::Accepted) {
        let key = (default_repo.clone(), root.to_path_buf(), task.id);
        if cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&key)
        {
            continue;
        }
        if crate::sources::task_worker_head_pinned(
            store,
            default_repo.as_deref(),
            root,
            &task.agent_id,
            task.id,
            "accepted",
        ) {
            mark_pinned_accepted_task(cache, key);
            continue;
        }
        match crate::sources::persist_task_worker_commits(
            store,
            default_repo.as_deref(),
            root,
            &task.agent_id,
            task.id,
            "accepted",
        ) {
            Ok(Some(sha)) => {
                mark_pinned_accepted_task(cache, key);
                lines.push(format!(
                    "dispatch: task #{} preserved accepted worker HEAD {sha}",
                    task.id
                ));
            }
            Ok(None) => {}
            Err(error) => lines.push(format!(
                "dispatch: task #{} worker HEAD preserve: {error}",
                task.id
            )),
        }
    }
}

pub(crate) fn set_aside_before(
    store: &Arc<PostgresStore>,
    root: Option<&Path>,
    work: &Work,
    task: i64,
    order: &mut Order,
) -> Result<Option<String>, String> {
    let Some(cancelled) = work.cancelled.iter().find(|c| c.id == task) else {
        return Err(format!(
            "task #{task}'s cancel notice: the task is not a cancelled delivery"
        ));
    };
    let typed = matches!(order.action, CommandAction::Input { .. });
    let session = order.session_id.clone();
    let ready = || {
        if typed {
            crate::main_merge::ready_to_merge(store, &session)
        } else {
            Ok(())
        }
    };
    let Some(root) = root else {
        ready().map_err(|why| crate::set_aside::waits(task, &why))?;
        return Ok(None);
    };
    let done = crate::set_aside::set_aside_when(store, root, cancelled, &ready)?;
    let note = crate::set_aside::note(task, &done);
    if let CommandAction::Resume {
        prompt: Some(text), ..
    }
    | CommandAction::Input { text, .. } = &mut order.action
        && !note.is_empty()
    {
        text.push_str("\n\n");
        text.push_str(&note);
    }
    Ok(match done {
        crate::set_aside::Done::SetAside { commit, kept } if cancelled.set_aside.is_none() => {
            Some(format!(
                "deliver: task #{task} cancelled: its work set aside in {kept}, the branch at {commit}"
            ))
        }
        _ => None,
    })
}

pub(crate) fn fork_give_up_ms(text: Option<&str>) -> i64 {
    const DEFAULT: i64 = 300;
    text.and_then(|t| t.trim().parse::<i64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT)
        .saturating_mul(1_000)
}

pub(crate) fn fork_before(
    store: &Arc<PostgresStore>,
    root: &Path,
    order: &mut Order,
) -> Result<Option<String>, String> {
    let give_up = fork_give_up_ms(crate::config::env_value("SPAWN_FORK_GIVE_UP_SECS").as_deref());
    fork_before_within(store, root, order, give_up)
}

pub(crate) fn fork_before_within(
    store: &Arc<PostgresStore>,
    root: &Path,
    order: &mut Order,
    give_up_ms: i64,
) -> Result<Option<String>, String> {
    use crate::main_merge::{Fork, PriorWork};
    use std::fmt::Write as _;
    let CommandAction::Start { prompt, from, .. } = &mut order.action else {
        return Ok(None);
    };
    let Some(task) = order.task else {
        return Ok(None);
    };
    let prior: Option<PriorWork> = serde_json::from_value(
        store
            .objective_fork(task)
            .map_err(|e| format!("task #{task}'s earlier work: {e}"))?,
    )
    .map_err(|e| format!("task #{task}'s earlier work: {e}"))?;
    let Some(prior) = prior else {
        return Ok(None);
    };
    match crate::main_merge::fork_from_prior(
        store,
        root,
        &order.agent_id,
        &order.session_id,
        &prior,
    ) {
        Ok(Fork::Forked(merge)) => {
            let _ = write!(
                prompt,
                "\n\n{}",
                crate::main_merge::fork_note(&prior, &merge)
            );
            Ok(Some(format!(
                "deliver: task #{task} starts from task #{}'s work {}: main {merge:?}",
                prior.task, prior.commit
            )))
        }
        Ok(Fork::NoWork) => {
            let _ = write!(
                prompt,
                "\n\nTask #{}'s last checkpoint (commit {}) holds nothing the source's main lacks: \
                 its work is already in main, and your workspace starts from main.",
                prior.task, prior.commit
            );
            Ok(Some(format!(
                "deliver: task #{task}: task #{}'s checkpoint {} holds nothing main lacks; it starts from main",
                prior.task, prior.commit
            )))
        }
        Ok(Fork::NoSource) if prior.reassign => {
            *from = Some(prior.commit.clone());
            let _ = write!(prompt, "\n\n{}", crate::main_merge::reassign_note(&prior));
            Ok(Some(format!(
                "deliver: task #{task} starts from task #{}'s last checkpoint {}",
                prior.task, prior.commit
            )))
        }
        Ok(Fork::NoSource) => Ok(None),
        Ok(Fork::Refused(reason)) => {
            crate::rewrite_guard::refused(store, "fork", task, &prior.commit, &reason)?;
            let _ = write!(
                prompt,
                "\n\nTask #{}'s last checkpoint (commit {}) is not continued: {reason}. Your workspace starts from main.",
                prior.task, prior.commit
            );
            Ok(Some(format!(
                "deliver: task #{task}: task #{}'s checkpoint {} is refused ({reason}); it starts from main",
                prior.task, prior.commit
            )))
        }
        Err(error) => {
            let age = store
                .task_fork_failed(task, prior.task, &prior.commit, &error)
                .map_err(|f| format!("{error}; and its record: {f}"))?;
            if let Some(age) = age
                && age >= give_up_ms
            {
                let head = crate::main_merge::branch_head(store, root, &order.agent_id);
                let _ = write!(
                    prompt,
                    "\n\n{}",
                    crate::main_merge::fork_failed_note(&prior, &error, head.as_deref())
                );
                Ok(Some(format!(
                    "deliver: task #{task} starts without task #{}'s work after its fork failed for {} s: {error}",
                    prior.task,
                    age / 1_000
                )))
            } else {
                Err(format!(
                    "task #{task}'s Start waits: its fork from task #{}'s work failed: {error}",
                    prior.task
                ))
            }
        }
    }
}

type Reconciled = (Option<String>, Option<i64>);

fn reconcile_before(
    store: &Arc<PostgresStore>,
    root: &Path,
    order: &Order,
) -> Result<Reconciled, String> {
    let Some(task) = deliver::delivered_task(&order.key) else {
        return Ok((None, None));
    };
    let agent = order.agent_id.as_str();
    let held = |why: &str| format!("deliver: task #{task} waits: {why}; tried again next pass");
    let returned = store
        .agent_remote_return_head(agent)
        .map_err(|e| held(&format!("{agent}'s work returned from a node: {e}")))?;
    let observed = returned.as_ref().map_or(0, |(generation, _)| *generation);
    let ran = returned.is_some()
        || store
            .agent_ran_remote_work(agent)
            .map_err(|e| held(&format!("whether {agent} ran work on a node: {e}")))?;
    if !ran {
        return Ok((None, Some(observed)));
    }
    let commit = returned.as_ref().map(|(_, c)| c.as_str());
    match crate::main_merge::reconcile_remote_work(store, root, agent, &order.session_id, commit) {
        Ok(true) => Ok((
            Some(format!(
                "deliver: task #{task}: {agent}'s branch here takes its work collected from a node"
            )),
            Some(observed),
        )),
        Ok(false) => Ok((None, Some(observed))),
        Err(error) => Err(held(&error)),
    }
}

pub(crate) fn merge_main_before(
    store: &Arc<PostgresStore>,
    root: &Path,
    order: &mut Order,
) -> Result<Option<String>, String> {
    let CommandAction::Input { text, .. } = &mut order.action else {
        return Ok(None);
    };
    let Some(task) = order.task else {
        return Ok(None);
    };
    let merge = crate::main_merge::merge_main(store, root, &order.agent_id, &order.session_id);
    if let crate::main_merge::Merge::Busy(why) = &merge {
        return Err(format!(
            "deliver: task #{task} waits: main is not merged into its workspace while {why}; \
             tried again next pass"
        ));
    }
    let untold = store
        .untold_merges(&order.session_id)
        .map_err(|e| eprintln!("deliver: untold merges of {}: {e}", order.session_id))
        .unwrap_or_default();
    if let Some(note) = crate::main_merge::delivery_note(&merge, &untold) {
        text.push_str("\n\n");
        text.push_str(&note);
    }
    Ok(match merge {
        crate::main_merge::Merge::Current | crate::main_merge::Merge::NotMounted => None,
        other => Some(format!(
            "deliver: task #{task}: main into its workspace: {other:?}"
        )),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{
        BridgeWatch, Facts, Sent, decide, decide_with, decide_with_deferred,
        deferred_follow_up_sessions, idle_drain_wake_ms, job_items, step,
    };
    use crate::deliver::{PausedMission, Work};
    use spawn_core::command::CommandAction;
    use spawn_core::event::SessionSeq;
    use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
    use spawn_core::time::Timestamp;
    use std::collections::BTreeSet;

    const NOW: i64 = 10_000_000;

    fn judged(state: SemanticState, confidence: f64) -> Observation {
        let mut obs = Observation::basic(
            state,
            None,
            SessionSeq(9),
            Confidence::new(confidence).unwrap(),
            "jev",
        );
        obs.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        obs.needs_human = Some(0.05);
        obs
    }

    fn worker(obs: Observation) -> Facts {
        Facts {
            session_id: "session_worker_a".into(),
            agent_id: "agent_worker_a".into(),
            live: true,
            execution_id: Some("exec_5".into()),
            watch: BridgeWatch::Watched,
            observation: Some(obs),
            observation_event_id: Some(100),
            observation_at_ms: Some(NOW - 1_000),
            evidence_seq: Some(9),
            episode: Some(7),
            turn_ended: true,
            ..Facts::default()
        }
    }

    #[test]
    fn dispatch_delivery_retry_idempotence_and_worker_state_contract() {
        let mut res = worker(judged(SemanticState::Blocked, 0.9));
        res.session_id = "session_resident_core".into();
        res.agent_id = "agent_resident_core".into();
        res.dispatched = vec![
            Sent {
                id: Some(30),
                key: "deliver-24-0".into(),
                created_at_ms: NOW - 600_001,
                finished_at_ms: Some(NOW - 600_000),
                succeeded: Some(true),
                error: None,
            },
            Sent {
                id: Some(31),
                key: "deliver-25-0".into(),
                created_at_ms: NOW - 10_001,
                finished_at_ms: Some(NOW - 10_000),
                succeeded: Some(false),
                error: Some("pane state Busy does not accept input".into()),
            },
        ];
        res.last_delivery = Some("deliver-24-0".into());
        let mk_row = |id: i64, st: &str| {
            serde_json::json!({
                "id": id, "mission_id": 1, "kind": "resident", "agent_id": "agent_resident_core",
                "session_id": "session_resident_core", "brief": format!("b {id}"), "state": st,
                "revisions": 0, "mission_text": "m", "resident": "core", "charter": "c",
            })
        };
        let work = Work {
            tasks: serde_json::from_value(serde_json::json!([
                mk_row(24, "accepted"),
                mk_row(25, "assigned")
            ]))
            .unwrap(),
            pauses: Vec::<PausedMission>::new(),
            ..Work::default()
        };
        let p1 = decide_with(&[res.clone()], &work, &[], false, NOW, "spawn");
        let p2 = decide_with(&[res], &work, &[], false, NOW, "spawn");
        assert_eq!(p1, p2);
        assert_eq!(
            (
                p1.orders.len(),
                p1.orders[0].key.as_str(),
                p1.orders[0].task
            ),
            (1, "deliver-25-0-retry-1", Some(25))
        );
        assert!(matches!(p1.orders[0].action, CommandAction::Input { .. }));
        assert!(p1.pending.is_empty());

        let blocked = worker(judged(SemanticState::Blocked, 0.9));
        assert!(blocked.turn_stopped_idle() && !blocked.idle_at_prompt());
        let mut running = judged(SemanticState::Working, 0.9);
        running.ambiguity = None;
        assert!(!worker(running).turn_stopped_idle());

        let empty = decide(std::slice::from_ref(&blocked), false, NOW, "spawn");
        assert!(empty.orders.is_empty());
        assert!(deferred_follow_up_sessions(&[], Timestamp(NOW)).is_empty());
        let def_plan = decide_with_deferred(
            std::slice::from_ref(&blocked),
            &Work::default(),
            &[],
            false,
            NOW,
            "spawn",
            &BTreeSet::new(),
        );
        assert!(job_items(&[blocked], 60_000).is_empty());
        let _ = idle_drain_wake_ms(
            &def_plan,
            &[],
            &Work::default(),
            &BTreeSet::new(),
            false,
            "spawn",
            NOW,
        );
    }

    #[test]
    fn dispatch_step_batched_sql_runs_cleanly_against_postgres() {
        let schema = spawn_postgres::testing::TestSchema::new("dispatch_step_s2a");
        let store = std::sync::Arc::new(schema.store());
        let disk = crate::disk::Monitor::new(None);
        let (bounds, _) = super::Bounds::from_env();
        let (waits, _) = crate::deliver::Waits::from_env();
        let (lines, _due) = step(&store, false, "spawn", None, &disk, &bounds, waits).unwrap();
        assert!(lines.is_empty());
    }

    #[test]
    fn dangling_ephemeral_ignores_dead_terminal_workers_and_supervisor_idle_skips_stopping() {
        let terminal_work = Work {
            tasks: serde_json::from_value(serde_json::json!([
                {
                    "id": 91, "mission_id": 1, "kind": "ephemeral",
                    "agent_id": "agent_worker_a", "session_id": "session_worker_a",
                    "brief": "done", "state": "landed", "revisions": 0,
                    "mission_text": "m", "resident": null, "charter": null,
                }
            ]))
            .unwrap(),
            pauses: Vec::<PausedMission>::new(),
            ..Work::default()
        };
        let mut dead = worker(judged(SemanticState::Completed, 0.95));
        dead.live = false;
        dead.execution_id = None;
        dead.jobs.clear();
        assert!(!super::dangling_ephemeral(&dead, &terminal_work));

        let live_idle = worker(judged(SemanticState::Completed, 0.95));
        assert!(super::dangling_ephemeral(&live_idle, &terminal_work));

        let mut sup = worker(judged(SemanticState::Waiting, 0.95));
        sup.session_id = "session_supervisor".into();
        sup.agent_id = "agent_supervisor".into();
        assert!(super::digest::supervisor_idle(&sup));
        sup.stops = vec![super::StopSent {
            id: 9,
            key: "recover-exec_5-1-stop".into(),
            principal: "spawn-liveness".into(),
            action: "stop".into(),
            created_at_ms: NOW - 100,
            finished_at_ms: None,
            succeeded: None,
            error: None,
        }];
        assert!(!super::digest::supervisor_idle(&sup));
    }
}
