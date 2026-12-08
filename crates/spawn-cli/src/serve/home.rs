//! `GET /api/home`: Home's one read model, worked out here so the page
//! only draws it ("thin page, every figure on the server").
//!
//! Before it, the page joined six answers (`/api/fleet`, `/api/attention`,
//! `/api/alerts`, `/api/missions`, `/api/approvals`, `/api/nodes`) in
//! TypeScript to count nodes, always-on agents, agents by status, mission
//! progress and what needs the owner. Each count is now said once, here,
//! from the same reads those routes make:
//!
//! - `system_status`: a `tone` and the `reasons` behind it. Every reason
//!   carries its own tone ([`HealthReason::tone`]); the status's tone is the
//!   worst of them, `healthy` with none, so "Attention" is never shown
//!   without saying why.
//! - `cluster`: the control plane (this host, [`CONTROL_PLANE`] as
//!   `/api/hardware` names it) and every enrolled node of `/api/nodes`
//!   (legacy P1 joins and `spawn-node` v1 alike) as a worker. Its
//!   `topology` is `single_host` only when no worker is enrolled. A worker
//!   is `live` only while it takes grants, the rule the supervisor's
//!   capacity section reads it by: one that beats and is drained,
//!   degraded, draining, unready or owing a new spec is `degraded`, so
//!   `live` is the capacity the cluster has.
//! - `supervisor`: always present, one closed state (`active`, `idle`,
//!   `needs_human`, `unreachable`, `not_started`), with its notes for the
//!   owner.
//! - `always_on`: the supervisor and the residents expected to run;
//!   `running + missing.len() == expected`. A resident placed remotely
//!   (`objectives.placement` `remote`) is never missing for want of a
//!   terminal here; each resident's state (`idle`, `working`, `waiting`,
//!   `down`) is read from its missions' tasks.
//! - Healthy idle: with no open task on the board and a live worker, a lost
//!   worker is history and leaves the status healthy; it is an outage while
//!   work is open or when no worker is live. Open work is counted over the
//!   whole board (`home_mission_facts`), not over the page
//!   `/api/missions?summary=1` answers, which holds its newest missions
//!   only; the same read names the residents every open mission runs
//!   remotely. A board (or those facts) that could not be read is never
//!   taken for idle.
//! - `agents`: every agent that has not ended, in exactly one bucket by its
//!   status (serve/agent_status.rs): `running + idle + waiting_human +
//!   unreachable == total`.
//! - `missions`: each open mission's progress, and the counts by status.
//! - `action_required`: one queue, each thing once: approvals on live
//!   panes, escalations, halted missions, held sources and the alerts worth
//!   acting on, each with the one way it is acted on (`capability`).
//!   `act_count` is the sidebar's badge.
//! - `upgrade`: this control plane's build, each worker's, and the last
//!   self-upgrade by its `update_id` (`upgrade-state.json`, #623); the
//!   page tells a version skew and a rollback from them.
//! - `freshness`: when it was worked out, the ages at which a copy of it is
//!   stale or frozen, and the reads that failed (`incomplete`): a failed
//!   read leaves its part empty and says so, it never fails the answer.
//!
//! The answer is kept for [`CACHE_TTL`] and shared by every reader, so many
//! tabs cost one computation.

mod actions;
mod fleet;
mod missions;
#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod tests;
mod upgrade;

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use actions::ActionRequiredSummary;
use fleet::{AgentsSummary, AlwaysOnSummary, ClusterNodesSummary, SupervisorSummary};
use missions::MissionsSummary;

/// What the control plane is called among the nodes (`/api/hardware`'s
/// card of this host).
pub(super) const CONTROL_PLANE: &str = super::hardware::LOCAL_CONTROL_PLANE_NAME;

/// A copy of the answer older than this is stale (the page says so).
pub(super) const STALE_AFTER_MS: i64 = 3 * 60_000;

/// A copy of the answer older than this is frozen: nothing it says can be
/// acted on before it is read again.
pub(super) const FROZEN_AFTER_MS: i64 = 10 * 60_000;

/// How long one computed answer serves every reader.
const CACHE_TTL: Duration = Duration::from_secs(2);

/// Most characters of a failed read's error kept in `incomplete`.
const ERROR_CHARS: usize = 200;

/// Every read Home's answer is made of, its one source.
pub(super) struct Inputs {
    /// The database's clock at the read.
    pub(super) now_ms: i64,
    /// Whether this host runs a supervisor (`SPAWN_SUPERVISOR`).
    pub(super) supervised: bool,
    /// The fleet board, labelled, each row with its `status`.
    pub(super) agents: Value,
    /// The day's automatic restarts of always-on agents
    /// (`ladder_24h.liveness`).
    pub(super) restarts_24h: i64,
    /// `health.disk`: each watched place.
    pub(super) disk: Value,
    /// `health.memory`.
    pub(super) memory: Value,
    /// `/api/nodes`' `nodes`.
    pub(super) nodes: Result<Value, String>,
    /// `/api/attention`.
    pub(super) attention: Result<Value, String>,
    /// `/api/missions?summary=1`.
    pub(super) missions: Result<Value, String>,
    /// What the store says of the whole mission board, beyond the page
    /// `missions` answers (`home_mission_facts`: `{open_tasks,
    /// remote_residents}`); `None` when this answer was built without
    /// them.
    pub(super) home_facts: Option<Result<Value, String>>,
    /// `/api/alerts?active=1`.
    pub(super) alerts: Result<Value, String>,
    /// `/api/approvals`' `items`.
    pub(super) approvals: Result<Value, String>,
    /// The build this process runs (`SPAWN_BUILD_SHA`).
    pub(super) server_build_sha: Option<String>,
    /// `upgrade-state.json`; `None` when absent or unreadable.
    pub(super) upgrade_state: Option<Value>,
    /// The owner's triage of the queue (#620); unread, every item is active.
    pub(super) triage: Result<spawn_postgres::TriageMarks, String>,
}

/// The answer ([module docs](self)).
#[derive(Debug, Serialize)]
pub(super) struct Home {
    pub(super) generated_at_ms: i64,
    pub(super) freshness: HomeFreshness,
    pub(super) system_status: HomeSystemStatus,
    pub(super) cluster: ClusterNodesSummary,
    pub(super) supervisor: SupervisorSummary,
    pub(super) always_on: AlwaysOnSummary,
    pub(super) agents: AgentsSummary,
    pub(super) missions: MissionsSummary,
    pub(super) action_required: ActionRequiredSummary,
    pub(super) upgrade: upgrade::HomeUpgrade,
}

/// One of the reads that may fail without failing the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HomeSource {
    Nodes,
    Attention,
    Missions,
    Alerts,
    Approvals,
}

/// A read that failed: its part of the answer is empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Incomplete {
    pub(super) source: HomeSource,
    pub(super) error: String,
}

/// How fresh the answer is.
#[derive(Debug, Serialize)]
pub(super) struct HomeFreshness {
    pub(super) generated_at_ms: i64,
    /// A copy older than this is stale.
    pub(super) stale_after_ms: i64,
    /// A copy older than this is frozen.
    pub(super) frozen_after_ms: i64,
    /// The reads that failed.
    pub(super) incomplete: Vec<Incomplete>,
}

/// The overall state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SystemHealthTone {
    Healthy,
    Attention,
    Degraded,
}

/// A mission a reason names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct MissionRef {
    pub(super) id: i64,
    pub(super) name: String,
}

/// An alert a reason names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct AlertRef {
    pub(super) key: String,
    pub(super) kind: String,
    pub(super) subject: String,
}

/// Why the supervisor is down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SupervisorDownCause {
    /// Recorded running, but no Bridge vouches for its engine.
    Unreachable,
    /// It is expected and has no session.
    NoSession,
    /// Its session ended.
    Ended,
}

/// One reason the system is not healthy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum HealthReason {
    /// Open infrastructure alerts (a deploy failed, the integrator or the
    /// model judge is down).
    OutageAlert { alerts: Vec<AlertRef> },
    /// Enrolled worker nodes that do not answer.
    NodeOffline { nodes: Vec<String> },
    /// Missions halted, waiting for a person.
    MissionHalted { missions: Vec<MissionRef> },
    /// The supervisor is expected and does not run.
    SupervisorDown { cause: SupervisorDownCause },
    /// A place's free space is under the floor: no execution starts.
    DiskFull {
        label: String,
        free_bytes: u64,
        floor_bytes: u64,
    },
    /// Residents expected to run that do not.
    ResidentMissing { residents: Vec<String> },
    /// Enrolled worker nodes drained, degraded or not yet keyed.
    NodeDegraded { nodes: Vec<String> },
    /// Workers recorded running that no Bridge vouches for.
    AgentsUnreachable { count: usize },
    /// Things that wait for the owner to act (`action_required.act_count`).
    HumanActionNeeded { count: usize },
    /// The control plane's available memory is under its warning.
    LowMemory {
        available_bytes: u64,
        warn_bytes: u64,
    },
    /// A place's free space is under its warning.
    LowDisk {
        label: String,
        free_bytes: u64,
        warn_bytes: u64,
    },
    /// Reads that failed: their parts of Home are not known now.
    FreshnessStale { sources: Vec<HomeSource> },
}

impl HealthReason {
    /// How bad the reason is on its own.
    pub(super) fn tone(&self) -> SystemHealthTone {
        match self {
            Self::OutageAlert { .. }
            | Self::NodeOffline { .. }
            | Self::MissionHalted { .. }
            | Self::SupervisorDown { .. }
            | Self::DiskFull { .. } => SystemHealthTone::Degraded,
            Self::ResidentMissing { .. }
            | Self::NodeDegraded { .. }
            | Self::AgentsUnreachable { .. }
            | Self::HumanActionNeeded { .. }
            | Self::LowMemory { .. }
            | Self::LowDisk { .. }
            | Self::FreshnessStale { .. } => SystemHealthTone::Attention,
        }
    }
}

/// A resource of the control plane: what is available, of how much.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Capacity {
    pub(super) available_bytes: u64,
    pub(super) total_bytes: u64,
    /// Under its warning.
    pub(super) low: bool,
}

/// The control plane's memory and its tightest disk place; each null when
/// it cannot be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct HostResources {
    pub(super) memory: Option<Capacity>,
    pub(super) disk: Option<DiskCapacity>,
}

/// The watched disk place with the least free space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct DiskCapacity {
    pub(super) label: String,
    pub(super) available_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) low: bool,
}

/// `system_status`.
#[derive(Debug, Serialize)]
pub(super) struct HomeSystemStatus {
    pub(super) tone: SystemHealthTone,
    pub(super) reasons: Vec<HealthReason>,
    pub(super) host_resources: HostResources,
}

struct HomeFlightReset;
impl Drop for HomeFlightReset {
    fn drop(&mut self) {
        *HOME_FLIGHT.0.lock().unwrap_or_else(PoisonError::into_inner) = false;
        HOME_FLIGHT.1.notify_all();
    }
}

static HOME_FLIGHT: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// `GET /api/home` ([module docs](self)).
pub(super) fn home(freshness: super::Freshness) -> Result<Value, String> {
    if cfg!(test) {
        return compute(freshness);
    }
    if let Some(answer) = CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(Instant::now())
    {
        return Ok(answer);
    }
    // Singleflight misses without holding a lock across DB reads so concurrent
    // tabs wait on the leader instead of stampeding /api/home.
    {
        let mut active = HOME_FLIGHT.0.lock().unwrap_or_else(PoisonError::into_inner);
        while *active {
            active = HOME_FLIGHT
                .1
                .wait(active)
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(answer) = CACHE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(Instant::now())
            {
                return Ok(answer);
            }
        }
        *active = true;
    }
    let _guard = HomeFlightReset;
    let answer = compute(freshness)?;
    CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .put(Instant::now(), answer.clone());
    Ok(answer)
}

/// Forget the kept answer, so the next read sees a write just made (the
/// owner's triage, #620) instead of one up to [`CACHE_TTL`] old.
pub(super) fn forget() {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner).kept = None;
    *ANSWER_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

fn cached_answer() -> Option<Arc<super::answers::Answer>> {
    let guard = ANSWER_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    guard
        .as_ref()
        .filter(|(at, _)| at.elapsed() < CACHE_TTL)
        .map(|(_, answer)| Arc::clone(answer))
}

/// `GET /api/home` as a shared, pre-serialized and pre-ETagged HTTP answer.
pub(super) fn home_answer(freshness: super::Freshness) -> Arc<super::answers::Answer> {
    if cfg!(test) {
        return Arc::new(super::answers::answer(
            "/api/home",
            compute(freshness),
            super::BAD_REQUEST,
        ));
    }
    if let Some(answer) = cached_answer() {
        return answer;
    }
    {
        let mut active = HOME_FLIGHT.0.lock().unwrap_or_else(PoisonError::into_inner);
        while *active {
            active = HOME_FLIGHT
                .1
                .wait(active)
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(answer) = cached_answer() {
                return answer;
            }
        }
        *active = true;
    }
    let _guard = HomeFlightReset;
    let built = super::answers::answer("/api/home", compute(freshness), super::BAD_REQUEST);
    let answer = Arc::new(built);
    if answer.status == 200 {
        *ANSWER_CACHE.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((Instant::now(), Arc::clone(&answer)));
    }
    answer
}

fn compute(freshness: super::Freshness) -> Result<Value, String> {
    let inputs = read(freshness)?;
    serde_json::to_value(build(&inputs)).map_err(super::err)
}

/// One computed answer and when.
pub(super) struct TtlCache {
    ttl: Duration,
    kept: Option<(Instant, Value)>,
}

impl TtlCache {
    pub(super) const fn new(ttl: Duration) -> Self {
        Self { ttl, kept: None }
    }

    /// The kept answer while it is younger than the TTL at `now`.
    pub(super) fn get(&self, now: Instant) -> Option<Value> {
        self.kept
            .as_ref()
            .filter(|(at, _)| now.saturating_duration_since(*at) < self.ttl)
            .map(|(_, answer)| answer.clone())
    }

    pub(super) fn put(&mut self, now: Instant, answer: Value) {
        self.kept = Some((now, answer));
    }
}

static CACHE: Mutex<TtlCache> = Mutex::new(TtlCache::new(CACHE_TTL));
static ANSWER_CACHE: Mutex<Option<(Instant, Arc<super::answers::Answer>)>> = Mutex::new(None);

/// Every read, in turn: each opens the reader's one connection again (the
/// pooled slot is parked between them), so no two are held at once.
fn read(freshness: super::Freshness) -> Result<Inputs, String> {
    // Load the kept inputs (whose cold misses open and release their own
    // reader lease) BEFORE taking this read's store.
    let label_ctx = super::label_context(freshness)?;
    let disk_raw = super::host_disk(freshness)?;
    let disk = crate::disk::report(&disk_raw);
    let (agents, restarts_24h, now_ms, (home_facts, triage)) = {
        let store = super::open_store()?;
        let mut agents = store.fleet_board().map_err(super::err)?;
        super::labels::label_fleet(&mut agents, &label_ctx);
        super::agent_status::with_status(&mut agents);
        // Same ghost projection filter as `/api/fleet`: Home's agent buckets,
        // supervisor/always-on summaries and action queue must not count
        // `agent_term_*` rows that never started.
        super::agent_status::filter_synthetic_ghosts(&mut agents);
        let health = store.fleet_health().map_err(super::err)?;
        let facts = store.home_mission_facts().map_err(super::err);
        let now = health["generated_at_ms"]
            .as_i64()
            .unwrap_or_else(super::now_ms);
        let restarts = health["ladder_24h"]["liveness"].as_i64().unwrap_or(0);
        let triage = store.attention_triage().map_err(super::err);
        (agents, restarts, now, (facts, triage))
    };
    let missions = super::missions("summary=1");
    let approvals = super::approvals::approvals_with(Some(&agents), missions.as_ref().ok())
        .map(|mut answer| answer["items"].take());
    Ok(Inputs {
        now_ms,
        supervised: crate::config::supervised(),
        agents,
        restarts_24h,
        disk,
        memory: crate::memory::report(),
        nodes: super::nodes().map(|mut answer| answer["nodes"].take()),
        attention: super::attention::attention(freshness),
        missions,
        home_facts: Some(home_facts),
        alerts: super::alerts("active=1"),
        approvals,
        server_build_sha: spawn_core::server_error::build_sha(),
        upgrade_state: crate::config::upgrade_state_path()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|raw| serde_json::from_slice(&raw).ok()),
        triage,
    })
}

/// The answer from what was read.
#[allow(clippy::too_many_lines)] // one read of each source, then each reason
pub(super) fn build(inputs: &Inputs) -> Home {
    let mut incomplete = Vec::new();
    let mut take = |source: HomeSource, result: &Result<Value, String>| -> Option<Value> {
        match result {
            Ok(value) => Some(value.clone()),
            Err(error) => {
                incomplete.push(Incomplete {
                    source,
                    error: error.chars().take(ERROR_CHARS).collect(),
                });
                None
            }
        }
    };
    let nodes = take(HomeSource::Nodes, &inputs.nodes);
    let attention = take(HomeSource::Attention, &inputs.attention);
    let board = take(HomeSource::Missions, &inputs.missions);
    let alerts = take(HomeSource::Alerts, &inputs.alerts);
    let approvals = take(HomeSource::Approvals, &inputs.approvals);
    let now = inputs.now_ms;
    let facts = match &inputs.home_facts {
        None => fleet::Facts::Unread,
        Some(Ok(facts)) => fleet::Facts::Known(facts),
        Some(Err(error)) => {
            // The board is incomplete, whichever of the two reads of it
            // failed; it is one source, so it is named once.
            if inputs.missions.is_ok() {
                incomplete.push(Incomplete {
                    source: HomeSource::Missions,
                    error: error.chars().take(ERROR_CHARS).collect(),
                });
            }
            fleet::Facts::Failed
        }
    };
    let context = fleet::Context::new_with_facts(board.as_ref(), facts);
    let rows = inputs.agents.as_array().map_or(&[][..], Vec::as_slice);
    let cluster = fleet::cluster(nodes.as_ref(), now);
    let supervisor = fleet::supervisor(rows, attention.as_ref(), inputs.supervised, now);
    let always_on = fleet::always_on(rows, &context, inputs.supervised, inputs.restarts_24h);
    let agents = fleet::agents(rows, &context);
    let missions = missions::missions(board.as_ref(), now);
    let mut action_required = actions::action_required(&actions::Sources {
        rows,
        attention: attention.as_ref(),
        board: board.as_ref(),
        alerts: alerts.as_ref(),
        approvals: approvals.as_ref(),
        now,
    });
    triaged(&mut action_required, &inputs.triage, &mut incomplete);
    let host_resources = host_resources(&inputs.memory, &inputs.disk);
    let mut reasons = Vec::new();
    reasons.extend(outage_reason(alerts.as_ref(), rows));
    reasons.extend(fleet::node_reasons(&cluster, context.idle()));
    if let Some(halted) = missions.halted_refs() {
        reasons.push(HealthReason::MissionHalted { missions: halted });
    }
    reasons.extend(fleet::supervisor_reason(
        &supervisor.state,
        inputs.supervised,
    ));
    reasons.extend(disk_reasons(&inputs.disk));
    reasons.extend(always_on.resident_reason());
    reasons.extend(agents.unreachable_reason());
    if action_required.act_count > 0 {
        reasons.push(HealthReason::HumanActionNeeded {
            count: action_required.act_count,
        });
    }
    reasons.extend(memory_reason(&inputs.memory));
    if !incomplete.is_empty() {
        reasons.push(HealthReason::FreshnessStale {
            sources: incomplete.iter().map(|failed| failed.source).collect(),
        });
    }
    // Worst first; the order above within one tone.
    reasons.sort_by_key(|reason| std::cmp::Reverse(reason.tone()));
    let tone = reasons
        .iter()
        .map(HealthReason::tone)
        .max()
        .unwrap_or(SystemHealthTone::Healthy);
    Home {
        generated_at_ms: now,
        freshness: HomeFreshness {
            generated_at_ms: now,
            stale_after_ms: STALE_AFTER_MS,
            frozen_after_ms: FROZEN_AFTER_MS,
            incomplete,
        },
        system_status: HomeSystemStatus {
            tone,
            reasons,
            host_resources,
        },
        cluster,
        supervisor,
        always_on,
        agents,
        missions,
        action_required,
        upgrade: upgrade::from_inputs(inputs, nodes.as_ref()),
    }
}

/// `queue` in the owner's triage's buckets (#620). An unread triage fails
/// open: every item stays active, and the answer says why.
fn triaged(
    queue: &mut actions::ActionRequiredSummary,
    triage: &Result<spawn_postgres::TriageMarks, String>,
    incomplete: &mut Vec<Incomplete>,
) {
    match triage {
        Ok(marks) => actions::apply_triage(queue, marks),
        Err(error) => incomplete.push(Incomplete {
            source: HomeSource::Attention,
            error: error.chars().take(ERROR_CHARS).collect(),
        }),
    }
}

/// Alert kinds that say a part of the infrastructure is out. A lost node is
/// the node list's to say ([`HealthReason::NodeOffline`]), once.
const OUTAGE_ALERT_KINDS: [&str; 3] = ["deploy_failed", "integrator_down", "judge_down"];

fn outage_reason(alerts: Option<&Value>, rows: &[Value]) -> Option<HealthReason> {
    let alerts: Vec<AlertRef> = actions::live_alerts(alerts, rows)
        .filter(|alert| OUTAGE_ALERT_KINDS.contains(&text(alert, "kind").unwrap_or_default()))
        .map(|alert| AlertRef {
            key: text(alert, "key").unwrap_or_default().to_string(),
            kind: text(alert, "kind").unwrap_or_default().to_string(),
            subject: text(alert, "subject").unwrap_or_default().to_string(),
        })
        .collect();
    (!alerts.is_empty()).then_some(HealthReason::OutageAlert { alerts })
}

fn host_resources(memory: &Value, disk: &Value) -> HostResources {
    let memory = match (
        bytes(memory, "available_bytes"),
        bytes(memory, "total_bytes"),
    ) {
        (Some(available), Some(total)) => Some(Capacity {
            available_bytes: available,
            total_bytes: total,
            low: bytes(memory, "warn_bytes").is_some_and(|warn| available < warn),
        }),
        _ => None,
    };
    let disk = places(disk)
        .filter_map(|place| {
            let free = bytes(place, "free_bytes")?;
            Some(DiskCapacity {
                label: text(place, "label").unwrap_or_default().to_string(),
                available_bytes: free,
                total_bytes: bytes(place, "total_bytes").unwrap_or(0),
                low: bytes(place, "warn_bytes").is_some_and(|warn| free < warn),
            })
        })
        .min_by_key(|place| place.available_bytes);
    HostResources { memory, disk }
}

fn places(disk: &Value) -> impl Iterator<Item = &Value> {
    disk.as_array().into_iter().flatten()
}

fn disk_reasons(disk: &Value) -> Vec<HealthReason> {
    places(disk)
        .filter_map(|place| {
            let free = bytes(place, "free_bytes")?;
            let label = text(place, "label").unwrap_or_default().to_string();
            let floor = bytes(place, "floor_bytes").unwrap_or(0);
            let warn = bytes(place, "warn_bytes").unwrap_or(0);
            if free < floor {
                Some(HealthReason::DiskFull {
                    label,
                    free_bytes: free,
                    floor_bytes: floor,
                })
            } else if free < warn {
                Some(HealthReason::LowDisk {
                    label,
                    free_bytes: free,
                    warn_bytes: warn,
                })
            } else {
                None
            }
        })
        .collect()
}

fn memory_reason(memory: &Value) -> Option<HealthReason> {
    let available = bytes(memory, "available_bytes")?;
    let warn = bytes(memory, "warn_bytes")?;
    (available < warn).then_some(HealthReason::LowMemory {
        available_bytes: available,
        warn_bytes: warn,
    })
}

/// `value[key]` as text.
pub(super) fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// `value[key]` as a whole number.
pub(super) fn int(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

/// `value[key]` as a count of bytes.
pub(super) fn bytes(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

/// `value[key]`'s items.
pub(super) fn items<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}
