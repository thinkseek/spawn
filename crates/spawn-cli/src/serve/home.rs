//! `GET /api/home`: unified server-side Home read model.

mod actions;
mod fleet;
mod missions;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
pub(super) mod test_fixtures;
#[cfg(test)]
mod tests;
mod upgrade;

pub(in crate::serve) use fleet::{merge_remote_agents, project_node_guardians};

use serde::Serialize;
use serde_json::Value;

use actions::ActionRequiredSummary;
use fleet::{AgentsSummary, AlwaysOnSummary, ClusterNodesSummary, SupervisorSummary};
use missions::MissionsSummary;

pub(super) const CONTROL_PLANE: &str = super::hardware::LOCAL_CONTROL_PLANE_NAME;
pub(super) const STALE_AFTER_MS: i64 = 3 * 60_000;
pub(super) const FROZEN_AFTER_MS: i64 = 10 * 60_000;
const ERROR_CHARS: usize = 200;

pub(super) struct Inputs {
    pub(super) now_ms: i64,
    pub(super) supervised: bool,
    pub(super) agents: Value,
    pub(super) remote_agents: Value,
    pub(super) follow_ups: Result<Vec<spawn_core::follow_up::OpenFollowUp>, String>,
    pub(super) restarts_24h: i64,
    pub(super) disk: Value,
    pub(super) memory: Value,
    pub(super) nodes: Result<Value, String>,
    pub(super) attention: Result<Value, String>,
    pub(super) missions: Result<Value, String>,
    pub(super) home_facts: Option<Result<Value, String>>,
    pub(super) alerts: Result<Value, String>,
    pub(super) approvals: Result<Value, String>,
    pub(super) server_build_sha: Option<String>,
    pub(super) upgrade_state: Option<Value>,
    pub(super) triage: Result<spawn_postgres::TriageMarks, String>,
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HomeSource {
    Nodes,
    Attention,
    Missions,
    Alerts,
    Approvals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Incomplete {
    pub(super) source: HomeSource,
    pub(super) error: String,
}

#[derive(Debug, Serialize)]
pub(super) struct HomeFreshness {
    pub(super) generated_at_ms: i64,
    pub(super) stale_after_ms: i64,
    pub(super) frozen_after_ms: i64,
    pub(super) incomplete: Vec<Incomplete>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SystemHealthTone {
    Healthy,
    Recovering,
    Attention,
    Degraded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct MissionRef {
    pub(super) id: i64,
    pub(super) name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct AlertRef {
    pub(super) key: String,
    pub(super) kind: String,
    pub(super) subject: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SupervisorDownCause {
    Unreachable,
    NoSession,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum HealthReason {
    OutageAlert {
        alerts: Vec<AlertRef>,
    },
    OpsAlert {
        alerts: Vec<AlertRef>,
    },
    NodeOffline {
        nodes: Vec<String>,
    },
    MissionHalted {
        missions: Vec<MissionRef>,
    },
    SupervisorDown {
        cause: SupervisorDownCause,
    },
    DiskFull {
        label: String,
        free_bytes: u64,
        floor_bytes: u64,
    },
    ResidentMissing {
        residents: Vec<String>,
    },
    NodeDegraded {
        nodes: Vec<String>,
    },
    AgentsUnreachable {
        count: usize,
    },
    HumanActionNeeded {
        count: usize,
    },
    LowMemory {
        available_bytes: u64,
        warn_bytes: u64,
    },
    LowDisk {
        label: String,
        free_bytes: u64,
        warn_bytes: u64,
    },
    FreshnessStale {
        sources: Vec<HomeSource>,
    },
}

impl HealthReason {
    pub(super) fn tone(&self) -> SystemHealthTone {
        match self {
            Self::OutageAlert { .. }
            | Self::NodeOffline { .. }
            | Self::MissionHalted { .. }
            | Self::SupervisorDown { .. }
            | Self::DiskFull { .. } => SystemHealthTone::Degraded,
            Self::OpsAlert { .. }
            | Self::ResidentMissing { .. }
            | Self::NodeDegraded { .. }
            | Self::AgentsUnreachable { .. }
            | Self::HumanActionNeeded { .. }
            | Self::LowMemory { .. }
            | Self::LowDisk { .. }
            | Self::FreshnessStale { .. } => SystemHealthTone::Attention,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Capacity {
    pub(super) available_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) low: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct HostResources {
    pub(super) memory: Option<Capacity>,
    pub(super) disk: Option<DiskCapacity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct DiskCapacity {
    pub(super) label: String,
    pub(super) available_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) low: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct AutoHandledAlert {
    pub(super) key: String,
    pub(super) kind: String,
    pub(super) subject: String,
    pub(super) text: String,
    pub(super) handler: actions::OpsHandler,
    pub(super) fired_at_ms: Option<i64>,
}

#[derive(Debug, Serialize)]
pub(super) struct HomeSystemStatus {
    pub(super) tone: SystemHealthTone,
    pub(super) reasons: Vec<HealthReason>,
    pub(super) ops_handling: Vec<AutoHandledAlert>,
    pub(super) host_resources: HostResources,
}

pub(super) fn home(freshness: super::Freshness) -> Result<Value, String> {
    serde_json::to_value(build(read(freshness)?)).map_err(super::err)
}

pub(super) fn forget() {
    super::answers::ANSWERS.forget("/api/home");
}

struct CoreReads {
    agents: Value,
    remote_agents: Value,
    follow_ups: Result<Vec<spawn_core::follow_up::OpenFollowUp>, String>,
    restarts_24h: i64,
    now_ms: i64,
    home_facts: Result<Value, String>,
    triage: Result<spawn_postgres::TriageMarks, String>,
    nodes: Result<Value, String>,
    alerts: Result<Value, String>,
}

fn read_core(label_ctx: &super::labels::Context) -> Result<CoreReads, String> {
    let store = super::open_store()?;
    let mut agents = store.fleet_board().map_err(super::err)?;
    super::labels::label_fleet(&mut agents, label_ctx);
    super::agent_status::with_status(&mut agents);
    super::agent_status::filter_synthetic_ghosts(&mut agents);
    let remote_agents = store.home_remote_agents().map_err(super::err)?;
    let follow_ups = store
        .open_follow_ups()
        .map(|(_, open)| open)
        .map_err(super::err);
    let (now_ms, restarts_24h) = store.home_liveness_24h().map_err(super::err)?;
    let home_facts = store.home_mission_facts().map_err(super::err);
    let triage = store.attention_triage().map_err(super::err);
    let nodes = super::merged_nodes(&store);
    let alerts = crate::alerts::active_window(&store, None).map(|mut rows| {
        super::retain_active_alerts(&mut rows);
        rows
    });
    Ok(CoreReads {
        agents,
        remote_agents,
        follow_ups,
        restarts_24h,
        now_ms,
        home_facts,
        triage,
        nodes,
        alerts,
    })
}

fn read(freshness: super::Freshness) -> Result<Inputs, String> {
    let label_ctx = super::label_context(freshness)?;
    let disk_raw = super::host_disk(freshness)?;
    let disk = crate::disk::report(&disk_raw);
    let (core, missions, attention) =
        if let Some(pool) = super::clone_reader_pool().filter(|pool| pool.capacity() >= 3) {
            std::thread::scope(|scope| {
                let missions = scope
                    .spawn(|| super::with_scoped_reader(&pool, || super::missions("summary=1")));
                let attention = scope.spawn(|| {
                    super::with_scoped_reader(&pool, || {
                        super::attention::attention_with(&disk_raw, Ok(&label_ctx))
                    })
                });
                let core = read_core(&label_ctx);
                let missions = missions
                    .join()
                    .unwrap_or_else(|_| Err("home: missions reader panicked".to_string()));
                let attention = attention
                    .join()
                    .unwrap_or_else(|_| Err("home: attention reader panicked".to_string()));
                (core, missions, attention)
            })
        } else {
            (
                read_core(&label_ctx),
                super::missions("summary=1"),
                super::attention::attention_with(&disk_raw, Ok(&label_ctx)),
            )
        };
    let core = core?;
    let approvals = super::approvals::approvals_with(
        Some(&core.agents),
        missions.as_ref().ok(),
        Some(core.now_ms),
    )
    .map(|mut answer| answer["items"].take());
    Ok(Inputs {
        now_ms: core.now_ms,
        supervised: crate::config::supervised(),
        agents: core.agents,
        remote_agents: core.remote_agents,
        follow_ups: core.follow_ups,
        restarts_24h: core.restarts_24h,
        disk,
        memory: crate::memory::report(),
        nodes: core.nodes,
        attention,
        missions,
        home_facts: Some(core.home_facts),
        alerts: core.alerts,
        approvals,
        server_build_sha: spawn_core::server_error::build_sha(),
        upgrade_state: crate::config::upgrade_state_path()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|raw| serde_json::from_slice(&raw).ok()),
        triage: core.triage,
    })
}

fn push_incomplete(incomplete: &mut Vec<Incomplete>, source: HomeSource, error: &str) {
    incomplete.push(Incomplete {
        source,
        error: error.chars().take(ERROR_CHARS).collect(),
    });
}

fn take_source(
    incomplete: &mut Vec<Incomplete>,
    source: HomeSource,
    result: Result<Value, String>,
) -> Option<Value> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            push_incomplete(incomplete, source, &error);
            None
        }
    }
}

pub(super) fn build(inputs: Inputs) -> Home {
    let now = inputs.now_ms;
    let mut incomplete = Vec::new();
    let nodes = take_source(&mut incomplete, HomeSource::Nodes, inputs.nodes);
    let attention = take_source(&mut incomplete, HomeSource::Attention, inputs.attention);
    let missions_ok = inputs.missions.is_ok();
    let board = take_source(&mut incomplete, HomeSource::Missions, inputs.missions);
    let alerts = take_source(&mut incomplete, HomeSource::Alerts, inputs.alerts);
    let approvals = take_source(&mut incomplete, HomeSource::Approvals, inputs.approvals);
    let facts = match &inputs.home_facts {
        None => fleet::Facts::Unread,
        Some(Ok(facts)) => fleet::Facts::Known(facts),
        Some(Err(error)) => {
            if missions_ok {
                push_incomplete(&mut incomplete, HomeSource::Missions, error);
            }
            fleet::Facts::Failed
        }
    };
    let context = fleet::Context::new_with_facts(board.as_ref(), facts);
    let mut rows = match inputs.agents {
        Value::Array(arr) => arr,
        _ => Vec::new(),
    };
    fleet::merge_remote_agents(&mut rows, &inputs.remote_agents);
    let follow_ups = match &inputs.follow_ups {
        Ok(open) => open.as_slice(),
        Err(error) => {
            push_incomplete(&mut incomplete, HomeSource::Attention, error);
            &[]
        }
    };
    let cluster = fleet::cluster(nodes.as_ref(), now);
    let supervisor = fleet::supervisor(
        &rows,
        attention.as_ref(),
        inputs.supervised,
        now,
        follow_ups,
    );
    let always_on = fleet::always_on(&rows, &context, inputs.supervised, inputs.restarts_24h);
    let agents = fleet::agents(&rows, &context);
    let missions = missions::missions(board.as_ref(), now);
    let sources = actions::Sources {
        rows: &rows,
        attention: attention.as_ref(),
        board: board.as_ref(),
        alerts: alerts.as_ref(),
        approvals: approvals.as_ref(),
        now,
    };
    let mut action_required = actions::action_required(&sources);
    match &inputs.triage {
        Ok(marks) => actions::apply_triage(&mut action_required, marks),
        Err(error) => push_incomplete(&mut incomplete, HomeSource::Attention, error),
    }
    let system_status = collect_system_status(
        inputs.supervised,
        &inputs.disk,
        &inputs.memory,
        &sources,
        &StatusSummary {
            cluster: &cluster,
            idle: context.idle(),
            missions: &missions,
            supervisor_state: &supervisor.state,
            always_on: &always_on,
            agents: &agents,
            act_count: action_required.act_count,
            incomplete: &incomplete,
        },
    );
    Home {
        generated_at_ms: now,
        freshness: HomeFreshness {
            generated_at_ms: now,
            stale_after_ms: STALE_AFTER_MS,
            frozen_after_ms: FROZEN_AFTER_MS,
            incomplete,
        },
        system_status,
        cluster,
        supervisor,
        always_on,
        agents,
        missions,
        action_required,
        upgrade: upgrade::upgrade(
            inputs.server_build_sha.as_deref(),
            nodes.as_ref(),
            inputs.upgrade_state.as_ref(),
        ),
    }
}

struct StatusSummary<'a> {
    cluster: &'a ClusterNodesSummary,
    idle: bool,
    missions: &'a MissionsSummary,
    supervisor_state: &'a fleet::SupervisorState,
    always_on: &'a AlwaysOnSummary,
    agents: &'a AgentsSummary,
    act_count: usize,
    incomplete: &'a [Incomplete],
}

fn collect_system_status(
    supervised: bool,
    disk: &Value,
    memory: &Value,
    sources: &actions::Sources,
    summary: &StatusSummary<'_>,
) -> HomeSystemStatus {
    let mut reasons = Vec::new();
    let escalated_ids = actions::escalated_ops_event_ids(sources);
    let mut outage_rows = Vec::new();
    let mut ops_visible_rows = Vec::new();
    let mut ops_handling = Vec::new();
    for alert in actions::live_alerts(sources) {
        match actions::classify_alert(alert, sources, &escalated_ids) {
            actions::AlertDisposition::Ignore {} => {}
            actions::AlertDisposition::Outage {} => outage_rows.push(alert),
            actions::AlertDisposition::AutoHandling { handler } => {
                ops_handling.push(AutoHandledAlert {
                    key: str_or(alert, "key"),
                    kind: str_or(alert, "kind"),
                    subject: str_or(alert, "subject"),
                    text: str_or(alert, "text"),
                    handler,
                    fired_at_ms: int(alert, "fired_at_ms"),
                });
            }
            actions::AlertDisposition::EscalateToHealth {} => ops_visible_rows.push(alert),
        }
    }
    let outages = dedup_alerts(outage_rows);
    let ops_visible = dedup_alerts(ops_visible_rows);
    if !outages.is_empty() {
        reasons.push(HealthReason::OutageAlert { alerts: outages });
    }
    if !ops_visible.is_empty() {
        reasons.push(HealthReason::OpsAlert {
            alerts: ops_visible,
        });
    }
    reasons.extend(fleet::node_reasons(summary.cluster, summary.idle));
    if let Some(halted) = summary.missions.halted_refs() {
        reasons.push(HealthReason::MissionHalted { missions: halted });
    }
    reasons.extend(fleet::supervisor_reason(
        summary.supervisor_state,
        supervised,
    ));
    reasons.extend(disk_reasons(disk));
    reasons.extend(summary.always_on.resident_reason());
    reasons.extend(summary.agents.unreachable_reason());
    if summary.act_count > 0 {
        reasons.push(HealthReason::HumanActionNeeded {
            count: summary.act_count,
        });
    }
    reasons.extend(memory_reason(memory));
    if !summary.incomplete.is_empty() {
        reasons.push(HealthReason::FreshnessStale {
            sources: summary.incomplete.iter().map(|f| f.source).collect(),
        });
    }
    reasons.sort_by_key(|reason| std::cmp::Reverse(reason.tone()));
    let tone = reasons
        .iter()
        .map(HealthReason::tone)
        .max()
        .unwrap_or(if ops_handling.is_empty() {
            SystemHealthTone::Healthy
        } else {
            SystemHealthTone::Recovering
        });
    HomeSystemStatus {
        tone,
        reasons,
        ops_handling,
        host_resources: host_resources(memory, disk),
    }
}

pub(super) fn can_decide_halt(mission: &Value) -> bool {
    matches!(text(mission, "state"), Some("open" | "active"))
        && mission["paused"]["event_id"].is_null()
}

fn dedup_alerts(alerts: Vec<&Value>) -> Vec<AlertRef> {
    let mut kept: Vec<(String, String, Option<i64>, AlertRef)> = Vec::new();
    for alert in alerts {
        let (kind, subject) = (str_or(alert, "kind"), str_or(alert, "subject"));
        let fired = int(alert, "fired_at_ms");
        match kept
            .iter_mut()
            .find(|(k, s, _, _)| *k == kind && *s == subject)
        {
            Some(existing) => {
                if fired.is_some_and(|at| existing.2.is_none_or(|cur| at >= cur)) {
                    existing.2 = fired;
                    existing.3 = alert_ref(alert);
                }
            }
            None => kept.push((kind, subject, fired, alert_ref(alert))),
        }
    }
    kept.into_iter().map(|(_, _, _, alert)| alert).collect()
}

fn alert_ref(alert: &Value) -> AlertRef {
    AlertRef {
        key: str_or(alert, "key"),
        kind: str_or(alert, "kind"),
        subject: str_or(alert, "subject"),
    }
}

const TMPDIR_LABEL: &str = "tmpdir";

fn select_host_disk(disk: &Value) -> Option<DiskCapacity> {
    places(disk)
        .filter_map(|place| {
            let free = bytes(place, "free_bytes")?;
            Some(DiskCapacity {
                label: str_or(place, "label"),
                available_bytes: free,
                total_bytes: bytes(place, "total_bytes").unwrap_or(0),
                low: bytes(place, "warn_bytes").is_some_and(|warn| free < warn),
            })
        })
        .min_by_key(|place| {
            (
                !place.low,
                !place.low && place.label == TMPDIR_LABEL,
                place.available_bytes,
            )
        })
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
    HostResources {
        memory,
        disk: select_host_disk(disk),
    }
}

fn places(disk: &Value) -> impl Iterator<Item = &Value> {
    disk.as_array().into_iter().flatten()
}

fn disk_reasons(disk: &Value) -> Vec<HealthReason> {
    places(disk)
        .filter_map(|place| {
            let free = bytes(place, "free_bytes")?;
            let label = str_or(place, "label");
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

pub(super) fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub(super) fn str_opt(value: &Value, key: &str) -> Option<String> {
    text(value, key).map(str::to_string)
}

pub(super) fn str_or(value: &Value, key: &str) -> String {
    text(value, key).unwrap_or_default().to_string()
}

pub(super) fn int(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

pub(super) fn bytes(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

pub(super) fn items<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct NodeSlotUsage {
    pub(in crate::serve) agent_used: u64,
    pub(in crate::serve) agent_total: u64,
    pub(in crate::serve) gate_used: u64,
    pub(in crate::serve) gate_total: u64,
}

fn pool_used_total(pool: &Value) -> Option<(u64, u64)> {
    let total = pool.get("total").and_then(Value::as_u64)?;
    let free = pool.get("free").and_then(Value::as_u64).unwrap_or(total);
    Some((total.saturating_sub(free), total))
}

pub(super) fn node_slots(node: &Value) -> Option<NodeSlotUsage> {
    let caps = node
        .pointer("/heartbeat/capacities")
        .and_then(Value::as_object)?;
    let (gate_used, gate_total) = caps
        .get("gate_sandbox")
        .and_then(pool_used_total)
        .unwrap_or((0, 0));
    let (mut agent_used, mut agent_total) = caps
        .iter()
        .filter(|(k, _)| k.starts_with("agent_") && k.as_str() != "agent_session")
        .filter_map(|(_, v)| pool_used_total(v))
        .fold((0u64, 0u64), |(u, t), (du, dt)| {
            (u.saturating_add(du), t.saturating_add(dt))
        });
    if agent_total == 0
        && let Some((u, t)) = caps.get("agent_session").and_then(pool_used_total)
    {
        (agent_used, agent_total) = (u, t);
    }
    (agent_total > 0 || gate_total > 0).then_some(NodeSlotUsage {
        agent_used,
        agent_total,
        gate_used,
        gate_total,
    })
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `serialize_with` passes the field by reference"
)]
pub(super) fn serialize_always_on<S: serde::Serializer>(
    availability: &crate::nodes::availability::NodeAvailability,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(availability.always_on())
}
