//! Home's fleet parts: cluster nodes, supervisor, always-on agents, and live buckets.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::Serialize;
use serde_json::{Value, json};
use spawn_core::follow_up::OpenFollowUp;

use super::missions::{Task, mission_name};
use super::{CONTROL_PLANE, HealthReason, SupervisorDownCause, int, items, str_opt, str_or, text};
use crate::nodes::availability::NodeAvailability;
use crate::supervise::{Placement, SUPERVISOR_SESSION};

struct Resident {
    name: String,
    agent_id: Option<String>,
    session_id: Option<String>,
    approved: bool,
    remote: bool,
}

struct MissionTask {
    task: i64,
    session_id: Option<String>,
    agent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeTaskRef {
    pub(in crate::serve) mission_id: Option<i64>,
    pub(in crate::serve) mission_name: String,
    pub(in crate::serve) task_id: Option<i64>,
    pub(in crate::serve) title: Option<String>,
    pub(in crate::serve) state_label: String,
    #[serde(skip)]
    state: String,
    #[serde(skip)]
    at_ms: i64,
}

pub(in crate::serve) struct Context {
    residents: Vec<Resident>,
    resident_by_session: HashMap<String, usize>,
    resident_by_agent: HashMap<String, usize>,
    open_tasks: BTreeMap<String, HomeTaskRef>,
    mission_tasks_by_resident: HashMap<String, Vec<MissionTask>>,
    /// Resident names bound to at least one open/active mission.
    active_mission_residents: BTreeSet<String>,
    /// Resident names bound to any mission (including terminal done/dropped).
    any_mission_residents: BTreeSet<String>,
    open: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
pub(in crate::serve) enum Facts<'a> {
    Unread,
    Known(&'a Value),
    Failed,
}

impl Context {
    pub(in crate::serve) fn new_with_facts(board: Option<&Value>, facts: Facts<'_>) -> Self {
        let mut context = Self::new(board);
        match facts {
            Facts::Unread => {}
            Facts::Failed => context.open = None,
            Facts::Known(facts) => {
                context.open = facts["open_tasks"]
                    .as_i64()
                    .and_then(|open| usize::try_from(open).ok());
                let remote: BTreeSet<&str> = items(facts, "remote_residents")
                    .filter_map(Value::as_str)
                    .collect();
                for resident in &mut context.residents {
                    resident.remote = resident.remote || remote.contains(resident.name.as_str());
                }
            }
        }
        context
    }

    pub(in crate::serve) fn new(board: Option<&Value>) -> Self {
        let mut residents = Vec::new();
        let mut resident_by_session = HashMap::new();
        let mut resident_by_agent = HashMap::new();
        let mut open_tasks: BTreeMap<String, HomeTaskRef> = BTreeMap::new();
        let mut mission_tasks_by_resident: HashMap<String, Vec<MissionTask>> = HashMap::new();
        let Some(board) = board else {
            return Self {
                residents,
                resident_by_session,
                resident_by_agent,
                open_tasks,
                mission_tasks_by_resident,
                active_mission_residents: BTreeSet::new(),
                any_mission_residents: BTreeSet::new(),
                open: None,
            };
        };
        let (active_mission_residents, any_mission_residents) = mission_resident_sets(board);
        let remote = remote_residents(board);
        for resident in items(board, "residents") {
            let state = text(resident, "state").unwrap_or_default();
            if state == "retired" {
                continue;
            }
            let agent_id = str_opt(resident, "agent_id");
            let session_id = str_opt(resident, "session_id");
            let name = str_opt(resident, "name")
                .or_else(|| agent_id.clone())
                .or_else(|| session_id.clone())
                .unwrap_or_else(|| "resident".to_string());
            let idx = residents.len();
            if let Some(ref sid) = session_id {
                resident_by_session.entry(sid.clone()).or_insert(idx);
            }
            if let Some(ref aid) = agent_id {
                resident_by_agent.entry(aid.clone()).or_insert(idx);
            }
            residents.push(Resident {
                remote: remote.contains(name.as_str()),
                name,
                agent_id,
                session_id,
                approved: state == "approved",
            });
        }
        let mut open = 0;
        for mission in items(board, "missions") {
            let name = mission_name(mission);
            let resident = mission
                .pointer("/objectives/resident")
                .and_then(Value::as_str);
            for raw in items(mission, "tasks") {
                let task = Task::new(raw, mission);
                if !task.is_open() {
                    continue;
                }
                open += 1;
                if let (Some(resident), Some(id)) = (resident, int(raw, "id")) {
                    mission_tasks_by_resident
                        .entry(resident.to_string())
                        .or_default()
                        .push(MissionTask {
                            task: id,
                            session_id: str_opt(raw, "session_id"),
                            agent_id: str_opt(raw, "agent_id"),
                        });
                }
                let held = HomeTaskRef {
                    mission_id: int(mission, "id"),
                    mission_name: name.clone(),
                    task_id: int(raw, "id"),
                    title: str_opt(raw, "task_title"),
                    state_label: task.state_label(),
                    state: task.state().to_string(),
                    at_ms: task.latest_record().unwrap_or(0),
                };
                for key in [text(raw, "session_id"), text(raw, "agent_id")]
                    .into_iter()
                    .flatten()
                {
                    if open_tasks
                        .get(key)
                        .is_none_or(|kept| holds_before(&held, kept))
                    {
                        open_tasks.insert(key.to_string(), held.clone());
                    }
                }
            }
        }
        Self {
            residents,
            resident_by_session,
            resident_by_agent,
            open_tasks,
            mission_tasks_by_resident,
            active_mission_residents,
            any_mission_residents,
            open: Some(open),
        }
    }

    pub(in crate::serve) fn idle(&self) -> bool {
        self.open == Some(0)
    }

    fn placement(resident: &Resident, id: &str) -> Placement {
        if resident.remote {
            Placement::Remote
        } else {
            Placement::Local {
                session: resident
                    .session_id
                    .clone()
                    .unwrap_or_else(|| id.to_string()),
            }
        }
    }

    fn resident_state(
        &self,
        resident: &Resident,
        row: Option<&Value>,
        placement: &Placement,
    ) -> ResidentState {
        if let Placement::Local { .. } = placement
            && let Some(reason) = missing_reason(row)
        {
            return ResidentState::Down { reason };
        }
        let mine = |session: Option<&String>, agent: Option<&String>| {
            (session.is_some() && session == resident.session_id.as_ref())
                || (agent.is_some() && agent == resident.agent_id.as_ref())
        };
        let held = resident
            .session_id
            .as_deref()
            .and_then(|s| self.open_tasks.get(s))
            .or_else(|| {
                resident
                    .agent_id
                    .as_deref()
                    .and_then(|a| self.open_tasks.get(a))
            })
            .and_then(|task| task.task_id);
        if let Some(task) = held {
            return ResidentState::Working { task };
        }
        let children: Vec<i64> = self
            .mission_tasks_by_resident
            .get(&resident.name)
            .into_iter()
            .flatten()
            .filter(|open| !mine(open.session_id.as_ref(), open.agent_id.as_ref()))
            .map(|open| open.task)
            .collect();
        if children.is_empty() {
            ResidentState::Idle {}
        } else {
            ResidentState::Waiting { children }
        }
    }

    fn resident_idx_of(&self, row: &Value) -> Option<usize> {
        let s_idx = text(row, "session_id").and_then(|s| self.resident_by_session.get(s).copied());
        let a_idx = text(row, "agent_id").and_then(|a| self.resident_by_agent.get(a).copied());
        match (s_idx, a_idx) {
            (Some(si), Some(ai)) => Some(si.min(ai)),
            (Some(i), None) | (None, Some(i)) => Some(i),
            (None, None) => None,
        }
    }

    fn resident_of(&self, row: &Value) -> Option<&Resident> {
        self.resident_idx_of(row).map(|idx| &self.residents[idx])
    }

    fn held_task(&self, row: &Value) -> Option<&HomeTaskRef> {
        text(row, "session_id")
            .and_then(|s| self.open_tasks.get(s))
            .or_else(|| text(row, "agent_id").and_then(|a| self.open_tasks.get(a)))
    }
}

fn remote_residents(board: &Value) -> BTreeSet<String> {
    items(board, "missions")
        .filter(|m| {
            matches!(text(m, "state"), Some("open" | "active"))
                && m.pointer("/objectives/placement").and_then(Value::as_str) == Some("remote")
        })
        .filter_map(|m| m.pointer("/objectives/resident").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// Resident names bound to active missions vs. any mission (including terminal done/dropped).
fn mission_resident_sets(board: &Value) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut active = BTreeSet::new();
    let mut any = BTreeSet::new();
    for mission in items(board, "missions") {
        let Some(name) = mission
            .pointer("/objectives/resident")
            .and_then(Value::as_str)
        else {
            continue;
        };
        any.insert(name.to_string());
        if super::missions::is_active_mission(mission) {
            active.insert(name.to_string());
        }
    }
    (active, any)
}

pub(in crate::serve) fn merge_remote_agents(rows: &mut Vec<Value>, jobs: &Value) {
    let mut by_agent: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_session: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, row) in rows.iter().enumerate() {
        if let Some(agent) = text(row, "agent_id").filter(|id| !id.is_empty()) {
            by_agent.insert(agent.to_string(), idx);
        }
        if let Some(session) = text(row, "session_id").filter(|id| !id.is_empty()) {
            by_session.insert(session.to_string(), idx);
        }
    }
    let mut overlaid: BTreeSet<usize> = BTreeSet::new();
    for job in jobs.as_array().into_iter().flatten() {
        let remote = remote_descriptor(job);
        let agent = text(job, "agent_id")
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let session = text(job, "session_id")
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| str_opt(job, "job_id"));
        let matched = agent
            .as_deref()
            .and_then(|a| by_agent.get(a))
            .or_else(|| session.as_deref().and_then(|s| by_session.get(s)))
            .copied();
        match matched {
            Some(idx) if !overlaid.contains(&idx) => {
                if rows[idx]["live"] == true
                    && (rows[idx]["remote_job_id"].is_null()
                        || rows[idx]["remote_job_id"] != job["job_id"])
                {
                    continue;
                }
                overlaid.insert(idx);
                overlay_remote_row(&mut rows[idx], &remote, job);
            }
            Some(_) => {}
            None => {
                let session_id = session
                    .unwrap_or_else(|| text(job, "job_id").unwrap_or("remote-agent").to_string());
                rows.push(remote_row(&session_id, agent.as_deref(), &remote, job));
                if let Some(agent) = &agent {
                    by_agent.insert(agent.clone(), rows.len() - 1);
                }
                by_session.insert(session_id, rows.len() - 1);
            }
        }
    }
}

fn remote_descriptor(job: &Value) -> Value {
    let (leased, enqueued, mission_id) = (
        int(job, "leased_at_ms"),
        int(job, "enqueued_at_ms"),
        int(job, "mission_id"),
    );
    json!({
        "job_id": text(job, "job_id"), "state": text(job, "state").unwrap_or("leased"),
        "node": text(job, "node"), "node_id": text(job, "node_id"),
        "engine": text(job, "engine"), "model": text(job, "model"),
        "mission_id": mission_id, "task_id": int(job, "task_id"),
        "mission_name": remote_mission_name(job, mission_id), "task_title": remote_task_title(job),
        "task_state": text(job, "task_state"), "task_kind": text(job, "task_kind"),
        "resident_name": text(job, "resident_name"), "leased_at_ms": leased,
        "enqueued_at_ms": enqueued, "lease_expires_ms": int(job, "lease_expires_ms"),
        "queue_deadline_ms": int(job, "queue_deadline_ms"), "since_ms": leased.or(enqueued),
    })
}

fn remote_mission_name(job: &Value, mission_id: Option<i64>) -> String {
    if let (Some(id), Some(body)) = (mission_id, text(job, "mission_text"))
        && !body.trim().is_empty()
    {
        let sources: Vec<String> = items(job, "mission_sources")
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let named = super::super::labels::mission_name(id, body, &sources);
        if !named.trim().is_empty() {
            return named;
        }
    }
    mission_id.map_or_else(|| "Mission".to_string(), |id| format!("Mission {id}"))
}

fn remote_task_title(job: &Value) -> Option<String> {
    let brief = text(job, "task_brief").filter(|s| !s.trim().is_empty())?;
    let objective = int(job, "task_objective").and_then(|n| u64::try_from(n).ok());
    let title = super::super::labels::task_title(brief, objective, None);
    (!title.trim().is_empty()).then_some(title)
}

fn remote_row(session_id: &str, agent_id: Option<&str>, remote: &Value, job: &Value) -> Value {
    let mut row = json!({
        "session_id": session_id,
        "agent_id": agent_id.unwrap_or_default(),
        "role": "worker",
        "activity": {},
    });
    overlay_remote_row(&mut row, remote, job);
    row["label"] = json!(remote_label(job));
    row
}

fn overlay_remote_row(row: &mut Value, remote: &Value, job: &Value) {
    let since = int(remote, "since_ms");
    if row["live"] != true {
        row["engine"] = remote["engine"].clone();
        row["activity"]["last_event_at_ms"] = json!(since);
        row["live"] = json!(true);
        if remote["state"] == "queued" {
            row["status"] = json!({"kind":"queued", "since_ms":since});
        } else {
            row["execution_id"] =
                json!(format!("exec_{}", text(job, "job_id").unwrap_or_default()));
            row["started_at_ms"] = json!(since);
            row["ended_at_ms"] = Value::Null;
            row["judgement"] = Value::Null;
            row["activity"] =
                json!({"turn_open":true, "turn_at_ms":since, "last_event_at_ms":since});
            if let Some(vouch) = job.get("vouch") {
                row["vouch"] = vouch.clone();
                row["authority"] = vouch["authority"].clone();
                row["authority"]["driver"] = vouch["driver"].clone();
                row["as_of_ms"] = job["as_of_ms"].clone();
            } else {
                row["watched"] = json!(true);
            }
            super::super::agent_status::apply_status(row);
        }
    }
    let label = match text(remote, "task_title") {
        Some(title) if !title.trim().is_empty() => format!(
            "{} · {title}",
            text(remote, "mission_name").unwrap_or("Mission")
        ),
        _ => remote_label(job),
    };
    if row.is_object() {
        row["remote"] = remote.clone();
        row["label"] = json!(label);
        row["task_title"] = remote["task_title"].clone();
        row["mission_name"] = remote["mission_name"].clone();
        if text(remote, "resident_name").is_some() {
            row["resident_name"] = remote["resident_name"].clone();
        }
        if let (Some(mission), Some(task)) = (int(job, "mission_id"), int(job, "task_id")) {
            row["remote_task"] = json!({"mission_id": mission, "task_id": task});
        }
    }
}

fn remote_label(job: &Value) -> String {
    let mut parts: Vec<String> = str_opt(job, "node").into_iter().collect();
    match (text(job, "engine"), text(job, "model")) {
        (Some(engine), Some(model)) => parts.push(format!("{engine}/{model}")),
        (Some(v), None) | (None, Some(v)) => parts.push(v.to_string()),
        (None, None) => {}
    }
    if parts.is_empty() {
        return text(job, "job_id").unwrap_or("remote agent").to_string();
    }
    parts.join(" · ")
}

fn remote_task(row: &Value) -> Option<HomeTaskRef> {
    let remote = row.get("remote");
    let task_id = int(&row["remote_task"], "task_id").or_else(|| int(remote?, "task_id"))?;
    let mission_id = int(&row["remote_task"], "mission_id").or_else(|| int(remote?, "mission_id"));
    let mission_name = remote
        .and_then(|r| str_opt(r, "mission_name"))
        .or_else(|| mission_id.map(|id| format!("Mission {id}")))
        .unwrap_or_else(|| "Mission".to_string());
    let state_label = match remote.and_then(|r| text(r, "state")).unwrap_or("leased") {
        "queued" => "queued for a node",
        _ => "running on a node",
    }
    .to_string();
    Some(HomeTaskRef {
        mission_id,
        mission_name,
        task_id: Some(task_id),
        title: remote.and_then(|r| str_opt(r, "task_title")),
        state_label,
        state: "delivered".to_string(),
        at_ms: int(remote.unwrap_or(&Value::Null), "since_ms").unwrap_or(0),
    })
}

fn holds_before(task: &HomeTaskRef, kept: &HomeTaskRef) -> bool {
    let rank = |task: &HomeTaskRef| u8::from(task.state == "assigned");
    (rank(task), std::cmp::Reverse(task.at_ms)) < (rank(kept), std::cmp::Reverse(kept.at_ms))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum AgentLiveBucket {
    Running,
    Queued,
    WaitingHuman,
    Idle,
    Unreachable,
}

fn bucket(row: &Value) -> Option<AgentLiveBucket> {
    match text(&row["status"], "kind")? {
        "working" => Some(AgentLiveBucket::Running),
        "queued" => Some(AgentLiveBucket::Queued),
        "needs_owner" => Some(AgentLiveBucket::WaitingHuman),
        "idle" => Some(AgentLiveBucket::Idle),
        "unreachable" => Some(AgentLiveBucket::Unreachable),
        _ => None,
    }
}

fn liveness_rank(row: &Value) -> u8 {
    bucket(row).map_or(5, |b| b as u8)
}

fn is_supervisor(row: &Value) -> bool {
    text(row, "role") == Some("supervisor") || text(row, "session_id") == Some(SUPERVISOR_SESSION)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum Doing {
    Tool {
        tool: String,
        summary: Option<String>,
    },
    Job {
        job_kind: String,
    },
    TaskStep {
        state_label: String,
    },
    Status {},
}

fn doing(row: &Value, task: Option<&HomeTaskRef>) -> Doing {
    let working = bucket(row) == Some(AgentLiveBucket::Running);
    let activity = &row["activity"];
    if working {
        if let Some(tool) = text(activity, "current_tool") {
            return Doing::Tool {
                tool: tool.to_string(),
                summary: str_opt(activity, "current_tool_summary"),
            };
        }
        if let Some(job) = items(activity, "jobs").next() {
            return Doing::Job {
                job_kind: text(job, "kind").unwrap_or("background").to_string(),
            };
        }
    }
    match task {
        Some(task) if !working && task.state != "assigned" && task.state != "delivered" => {
            Doing::TaskStep {
                state_label: task.state_label.clone(),
            }
        }
        _ => Doing::Status {},
    }
}

fn doing_line(doing: &Doing) -> Option<String> {
    match doing {
        Doing::Tool {
            tool,
            summary: Some(summary),
        } => Some(format!("{tool} · {summary}")),
        Doing::Tool {
            tool,
            summary: None,
        } => Some(tool.clone()),
        Doing::Job { job_kind } => Some(format!("waiting on its background {job_kind} job")),
        Doing::TaskStep { state_label } => Some(state_label.clone()),
        Doing::Status {} => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum NodeKind {
    ControlPlane,
    Worker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum NodeState {
    Live,
    Degraded,
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeNodeSummary {
    pub(in crate::serve) name: String,
    pub(in crate::serve) kind: NodeKind,
    pub(in crate::serve) state: NodeState,
    pub(in crate::serve) last_seen_ms: Option<i64>,
    #[serde(rename = "always_on", serialize_with = "super::serialize_always_on")]
    pub(in crate::serve) availability: NodeAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::serve) slots: Option<super::NodeSlotUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum ClusterTopology {
    SingleHost {},
    Cluster {
        control_plane_online: bool,
        workers_online: usize,
        workers_degraded: usize,
        workers_offline: usize,
        total_nodes: usize,
    },
    Unknown {},
}

#[derive(Debug, Serialize)]
pub(in crate::serve) struct ClusterNodesSummary {
    pub(in crate::serve) topology: ClusterTopology,
    pub(in crate::serve) nodes: Vec<HomeNodeSummary>,
}

fn v1_takes_grants(node: &Value, soft_drained: bool) -> bool {
    node["drained"] != true
        && node["degraded"] != true
        && !soft_drained
        && text(node, "beat_state").is_some_and(|state| state != "draining")
        && items(node, "unready_reasons").next().is_none()
        && node["spec_matched"] == true
}

fn is_cold_standby(node: &Value) -> bool {
    node["standby"] == true || (node["drained"] == true && node["lost"] == true)
}

fn worker(node: &Value) -> Option<HomeNodeSummary> {
    if text(node, "status") == Some("revoked") || text(node, "state") == Some("revoked") {
        return None;
    }
    let soft_drained = node["effective_drained"] == true;
    let (state, last_seen_ms) = if text(node, "proto") == Some("node-v1") {
        let state = match text(node, "status") {
            Some("active") if is_cold_standby(node) => return None,
            _ if node["lost"] == true => NodeState::Lost,
            Some("active") if v1_takes_grants(node, soft_drained) => NodeState::Live,
            _ => NodeState::Degraded,
        };
        (state, int(node, "last_beat_ms"))
    } else {
        let state = match text(node, "state") {
            Some("live") if !soft_drained => NodeState::Live,
            Some("lost") => NodeState::Lost,
            _ => NodeState::Degraded,
        };
        (state, int(&node["heartbeat"], "at_ms"))
    };
    let slots = (state != NodeState::Lost)
        .then(|| super::node_slots(node))
        .flatten();
    Some(HomeNodeSummary {
        name: str_or(node, "name"),
        kind: NodeKind::Worker,
        state,
        last_seen_ms,
        availability: NodeAvailability::of_node(node),
        slots,
    })
}

pub(in crate::serve) fn cluster(nodes: Option<&Value>, now: i64) -> ClusterNodesSummary {
    let control = HomeNodeSummary {
        name: CONTROL_PLANE.to_string(),
        kind: NodeKind::ControlPlane,
        state: NodeState::Live,
        last_seen_ms: Some(now),
        availability: NodeAvailability::AlwaysOn,
        slots: None,
    };
    let Some(nodes) = nodes else {
        return ClusterNodesSummary {
            topology: ClusterTopology::Unknown {},
            nodes: vec![control],
        };
    };
    let mut workers: Vec<HomeNodeSummary> = nodes
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(worker)
        .collect();
    workers.sort_by(|left, right| left.name.cmp(&right.name));
    let count = |state: NodeState| workers.iter().filter(|n| n.state == state).count();
    let topology = if workers.is_empty() {
        ClusterTopology::SingleHost {}
    } else {
        ClusterTopology::Cluster {
            control_plane_online: control.state == NodeState::Live,
            workers_online: count(NodeState::Live),
            workers_degraded: count(NodeState::Degraded),
            workers_offline: count(NodeState::Lost),
            total_nodes: workers.len() + 1,
        }
    };
    let mut all = vec![control];
    all.extend(workers);
    ClusterNodesSummary {
        topology,
        nodes: all,
    }
}

pub(in crate::serve) fn node_reasons(
    cluster: &ClusterNodesSummary,
    idle: bool,
) -> Vec<HealthReason> {
    let workers = || cluster.nodes.iter().filter(|n| n.kind == NodeKind::Worker);
    let named = |state: NodeState| -> Vec<String> {
        workers()
            .filter(|n| n.state == state)
            .map(|n| n.name.clone())
            .collect()
    };
    let always_on_live = workers()
        .any(|n| n.state == NodeState::Live && n.availability == NodeAvailability::AlwaysOn);
    let mut reasons = Vec::new();
    let lost: Vec<String> = workers()
        .filter(|n| {
            n.state == NodeState::Lost
                && (!always_on_live || n.availability == NodeAvailability::AlwaysOn)
        })
        .map(|n| n.name.clone())
        .collect();
    let history = idle && !named(NodeState::Live).is_empty();
    if !lost.is_empty() && !history {
        reasons.push(HealthReason::NodeOffline { nodes: lost });
    }
    let degraded = named(NodeState::Degraded);
    if !degraded.is_empty() {
        reasons.push(HealthReason::NodeDegraded { nodes: degraded });
    }
    reasons
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum AskCode {
    Permission,
    Question,
    EndStalled,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum UnreachableReason {
    NotWatched,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum NotStartedReason {
    NotConfigured {},
    NoSession {},
    Ended { how: String, at_ms: Option<i64> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct SupervisorCommon {
    pub(in crate::serve) session_id: String,
    pub(in crate::serve) agent_id: String,
    pub(in crate::serve) host: String,
    pub(in crate::serve) last_seen_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum SupervisorState {
    Active {
        #[serde(flatten)]
        common: SupervisorCommon,
        since_ms: Option<i64>,
        task_label: Option<String>,
        summary: Option<String>,
    },
    Idle {
        #[serde(flatten)]
        common: SupervisorCommon,
        since_ms: Option<i64>,
        summary: Option<String>,
    },
    NeedsHuman {
        #[serde(flatten)]
        common: SupervisorCommon,
        since_ms: Option<i64>,
        reason_code: AskCode,
        question: Option<String>,
        summary: Option<String>,
    },
    Unreachable {
        #[serde(flatten)]
        common: SupervisorCommon,
        reason: UnreachableReason,
    },
    NotStarted {
        reason: NotStartedReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum NoteStanding {
    Current,
    Earlier,
    Settled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct NoteTask {
    pub(in crate::serve) id: i64,
    pub(in crate::serve) state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct SupervisorNote {
    pub(in crate::serve) text: String,
    pub(in crate::serve) at_ms: Option<i64>,
    pub(in crate::serve) standing: NoteStanding,
    pub(in crate::serve) tasks: Vec<NoteTask>,
}

#[derive(Debug, Serialize)]
pub(in crate::serve) struct SupervisorSummary {
    pub(in crate::serve) state: SupervisorState,
    pub(in crate::serve) latest_notes: Vec<SupervisorNote>,
    pub(in crate::serve) all_notes: Vec<SupervisorNote>,
    pub(in crate::serve) all_notes_count: usize,
}

pub(in crate::serve) const NOTE_FRESH_MS: i64 = 6 * 3_600_000;
pub(in crate::serve) const NOTES_SHOWN: usize = 2;

fn supervisor_row(rows: &[Value]) -> Option<&Value> {
    rows.iter()
        .filter(|row| is_supervisor(row))
        .min_by_key(|row| liveness_rank(row))
}

pub(super) fn question_words(question: &Value) -> Option<String> {
    if let Some(human) = crate::serve::trimmed(&question["human"]["text"]) {
        return Some(human.to_string());
    }
    text(question, "text")?
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .last()
        .map(str::to_string)
}

fn ask_of(status: &Value, attention: Option<&Value>) -> (AskCode, Option<String>) {
    let ask = &status["ask"];
    match text(ask, "what") {
        Some("permission") => (AskCode::Permission, None),
        Some("end_stalled") => (AskCode::EndStalled, None),
        Some("blocked") => (
            AskCode::Blocked,
            text(ask, "reason")
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .map(str::to_string),
        ),
        _ => {
            let asked = text(ask, "text")
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    attention
                        .map(|view| &view["supervisor"]["question"])
                        .and_then(question_words)
                });
            (AskCode::Question, asked)
        }
    }
}

fn supervisor_state(
    row: Option<&Value>,
    attention: Option<&Value>,
    supervised: bool,
) -> SupervisorState {
    let Some(row) = row else {
        return SupervisorState::NotStarted {
            reason: if supervised {
                NotStartedReason::NoSession {}
            } else {
                NotStartedReason::NotConfigured {}
            },
        };
    };
    let common = SupervisorCommon {
        session_id: text(row, "session_id")
            .unwrap_or(SUPERVISOR_SESSION)
            .to_string(),
        agent_id: str_or(row, "agent_id"),
        host: CONTROL_PLANE.to_string(),
        last_seen_ms: int(&row["activity"], "last_event_at_ms"),
    };
    let status = &row["status"];
    let since_ms = int(status, "since_ms");
    let label = str_opt(row, "label");
    let summary = doing_line(&doing(row, None));
    match bucket(row) {
        Some(AgentLiveBucket::Running | AgentLiveBucket::Queued) => SupervisorState::Active {
            common,
            since_ms,
            task_label: label,
            summary,
        },
        Some(AgentLiveBucket::Idle) => SupervisorState::Idle {
            common,
            since_ms,
            summary: label,
        },
        Some(AgentLiveBucket::WaitingHuman) => {
            let (reason_code, question) = ask_of(status, attention);
            SupervisorState::NeedsHuman {
                common,
                since_ms,
                reason_code,
                question,
                summary: label,
            }
        }
        Some(AgentLiveBucket::Unreachable) => SupervisorState::Unreachable {
            common,
            reason: UnreachableReason::NotWatched,
        },
        None => SupervisorState::NotStarted {
            reason: NotStartedReason::Ended {
                how: text(&status["end"], "how")
                    .unwrap_or("never_started")
                    .to_string(),
                at_ms: int(status, "at_ms").or_else(|| int(row, "ended_at_ms")),
            },
        },
    }
}

fn notes(attention: Option<&Value>, follow_ups: &[OpenFollowUp]) -> Vec<SupervisorNote> {
    let mut notes: Vec<SupervisorNote> = attention
        .into_iter()
        .flat_map(|view| items(&view["supervisor"], "for_owner"))
        .filter_map(|note| {
            let standing = if note["settled"] == true {
                NoteStanding::Settled
            } else if note["current"] == false {
                NoteStanding::Earlier
            } else {
                NoteStanding::Current
            };
            Some(SupervisorNote {
                text: text(note, "text")?.to_string(),
                at_ms: int(note, "at_ms"),
                standing,
                tasks: items(note, "tasks")
                    .filter_map(|task| {
                        Some(NoteTask {
                            id: int(task, "id")?,
                            state: text(task, "state").unwrap_or("unknown").to_string(),
                        })
                    })
                    .collect(),
            })
        })
        .collect();
    for follow_up in follow_ups
        .iter()
        .filter(|f| f.session_id().as_str() == SUPERVISOR_SESSION)
    {
        let body = follow_up.note().as_str();
        if body.trim().is_empty() || notes.iter().any(|note| note.text == body) {
            continue;
        }
        notes.push(SupervisorNote {
            text: body.to_string(),
            at_ms: Some(follow_up.due_at().0),
            standing: NoteStanding::Current,
            tasks: Vec::new(),
        });
    }
    notes.sort_by_key(|note| std::cmp::Reverse(note.at_ms.unwrap_or(0)));
    notes
}

pub(in crate::serve) fn supervisor(
    rows: &[Value],
    attention: Option<&Value>,
    supervised: bool,
    now: i64,
    follow_ups: &[OpenFollowUp],
) -> SupervisorSummary {
    let state = supervisor_state(supervisor_row(rows), attention, supervised);
    let all_notes = notes(attention, follow_ups);
    let latest_notes = all_notes
        .iter()
        .filter(|n| {
            n.standing == NoteStanding::Current
                && n.at_ms.is_some_and(|at| now - at < NOTE_FRESH_MS)
        })
        .take(NOTES_SHOWN)
        .cloned()
        .collect();
    SupervisorSummary {
        state,
        latest_notes,
        all_notes_count: all_notes.len(),
        all_notes,
    }
}

pub(in crate::serve) fn supervisor_reason(
    state: &SupervisorState,
    supervised: bool,
) -> Option<HealthReason> {
    let cause = match state {
        SupervisorState::Unreachable { .. } => SupervisorDownCause::Unreachable,
        SupervisorState::NotStarted {
            reason: NotStartedReason::NoSession {},
        } => SupervisorDownCause::NoSession,
        SupervisorState::NotStarted {
            reason: NotStartedReason::Ended { .. },
        } if supervised => SupervisorDownCause::Ended,
        _ => return None,
    };
    Some(HealthReason::SupervisorDown { cause })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum AlwaysOnRole {
    Supervisor,
    Resident,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum MissingReason {
    NoSession,
    Ended,
    Unreachable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum ResidentState {
    Idle {},
    Working { task: i64 },
    Waiting { children: Vec<i64> },
    Down { reason: MissingReason },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct AlwaysOnResident {
    pub(in crate::serve) name: String,
    pub(in crate::serve) remote: bool,
    pub(in crate::serve) state: ResidentState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct MissingAlwaysOn {
    pub(in crate::serve) id: String,
    pub(in crate::serve) role: AlwaysOnRole,
    pub(in crate::serve) name: String,
    pub(in crate::serve) reason: MissingReason,
}

#[derive(Debug, Serialize)]
pub(in crate::serve) struct AlwaysOnSummary {
    pub(in crate::serve) running: usize,
    pub(in crate::serve) expected: usize,
    pub(in crate::serve) restarts_24h: i64,
    pub(in crate::serve) missing: Vec<MissingAlwaysOn>,
    pub(in crate::serve) residents: Vec<AlwaysOnResident>,
}

impl AlwaysOnSummary {
    pub(in crate::serve) fn resident_reason(&self) -> Option<HealthReason> {
        let residents: Vec<String> = self
            .missing
            .iter()
            .filter(|m| m.role == AlwaysOnRole::Resident)
            .map(|m| m.name.clone())
            .collect();
        (!residents.is_empty()).then_some(HealthReason::ResidentMissing { residents })
    }
}

fn missing_reason(row: Option<&Value>) -> Option<MissingReason> {
    match row.map(bucket) {
        None => Some(MissingReason::NoSession),
        Some(None) => Some(MissingReason::Ended),
        Some(Some(AgentLiveBucket::Unreachable)) => Some(MissingReason::Unreachable),
        Some(Some(_)) => None,
    }
}

pub(in crate::serve) fn always_on(
    rows: &[Value],
    context: &Context,
    supervised: bool,
    restarts_24h: i64,
) -> AlwaysOnSummary {
    let (mut expected, mut missing, mut residents) = (0usize, Vec::new(), Vec::new());
    let mut record = |id: String, role: AlwaysOnRole, name: String, down: Option<MissingReason>| {
        expected += 1;
        if let Some(reason) = down {
            missing.push(MissingAlwaysOn {
                id,
                role,
                name,
                reason,
            });
        }
    };
    let supervisor = supervisor_row(rows);
    if supervised || supervisor.is_some() {
        record(
            supervisor
                .and_then(|row| text(row, "session_id"))
                .unwrap_or(SUPERVISOR_SESSION)
                .to_string(),
            AlwaysOnRole::Supervisor,
            "supervisor".to_string(),
            missing_reason(supervisor),
        );
    }
    let mut best_row: Vec<Option<(u8, &Value)>> = vec![None; context.residents.len()];
    for row in rows {
        if let Some(idx) = context.resident_idx_of(row) {
            let rank = liveness_rank(row);
            if best_row[idx].is_none_or(|(best_rank, _)| rank < best_rank) {
                best_row[idx] = Some((rank, row));
            }
        }
    }
    for (idx, resident) in context.residents.iter().enumerate() {
        let row = best_row[idx].map(|(_, r)| r);
        // A resident bound only to terminal (done/dropped) missions is no longer always-on:
        // it must not stay flagged ResidentMissing after its mission closed, even when a
        // historical ended session row remains in PG. Standalone residents (ops/rsi) are in
        // neither mission set and remain expected.
        if row.is_none_or(|r| bucket(r).is_none())
            && context.any_mission_residents.contains(&resident.name)
            && !context.active_mission_residents.contains(&resident.name)
        {
            continue;
        }
        if !resident.approved && row.is_none() {
            continue;
        }
        let id = resident
            .session_id
            .clone()
            .or_else(|| resident.agent_id.clone())
            .unwrap_or_else(|| resident.name.clone());
        let placement = Context::placement(resident, &id);
        let state = context.resident_state(resident, row, &placement);
        let down = match &state {
            ResidentState::Down { reason } => Some(*reason),
            _ => None,
        };
        residents.push(AlwaysOnResident {
            name: resident.name.clone(),
            remote: placement == Placement::Remote,
            state,
        });
        record(id, AlwaysOnRole::Resident, resident.name.clone(), down);
    }
    AlwaysOnSummary {
        running: expected - missing.len(),
        expected,
        restarts_24h,
        missing,
        residents,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum AgentRole {
    Supervisor {},
    Resident { name: String },
    Worker {},
}

impl AgentRole {
    fn rank(&self) -> u8 {
        match self {
            Self::Supervisor {} => 0,
            Self::Resident { .. } => 1,
            Self::Worker {} => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeRemote {
    pub(in crate::serve) job_id: Option<String>,
    pub(in crate::serve) state: String,
    pub(in crate::serve) node: Option<String>,
    pub(in crate::serve) engine: Option<String>,
    pub(in crate::serve) model: Option<String>,
    pub(in crate::serve) task_id: Option<i64>,
    pub(in crate::serve) mission_id: Option<i64>,
    pub(in crate::serve) resident_name: Option<String>,
    pub(in crate::serve) since_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeAgentSummary {
    pub(in crate::serve) session_id: String,
    pub(in crate::serve) agent_id: String,
    pub(in crate::serve) role: AgentRole,
    pub(in crate::serve) bucket: AgentLiveBucket,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::serve) authority: Option<Value>,
    pub(in crate::serve) since_ms: Option<i64>,
    pub(in crate::serve) task: Option<HomeTaskRef>,
    pub(in crate::serve) doing: Doing,
    pub(in crate::serve) label: Option<String>,
    pub(in crate::serve) remote: Option<HomeRemote>,
}

#[derive(Debug, Serialize)]
pub(in crate::serve) struct AgentsSummary {
    pub(in crate::serve) running: usize,
    pub(in crate::serve) queued: usize,
    pub(in crate::serve) idle: usize,
    pub(in crate::serve) waiting_human: usize,
    pub(in crate::serve) unreachable: usize,
    pub(in crate::serve) total: usize,
    pub(in crate::serve) items: Vec<HomeAgentSummary>,
}

impl AgentsSummary {
    pub(in crate::serve) fn unreachable_reason(&self) -> Option<HealthReason> {
        let count = self
            .items
            .iter()
            .filter(|a| a.bucket == AgentLiveBucket::Unreachable && a.role == AgentRole::Worker {})
            .count();
        (count > 0).then_some(HealthReason::AgentsUnreachable { count })
    }
}

pub(in crate::serve) fn agents(rows: &[Value], context: &Context) -> AgentsSummary {
    let mut items: Vec<HomeAgentSummary> = rows
        .iter()
        .filter_map(|row| {
            let bucket = bucket(row)?;
            let remote = home_remote(row);
            let role = if is_supervisor(row) {
                AgentRole::Supervisor {}
            } else if let Some(resident) = context.resident_of(row) {
                AgentRole::Resident {
                    name: resident.name.clone(),
                }
            } else if let Some(name) = remote
                .as_ref()
                .and_then(|r| r.resident_name.as_deref())
                .or_else(|| text(row, "resident_name"))
            {
                AgentRole::Resident {
                    name: name.to_string(),
                }
            } else {
                AgentRole::Worker {}
            };
            let task = context.held_task(row).cloned().or_else(|| remote_task(row));
            Some(HomeAgentSummary {
                session_id: str_or(row, "session_id"),
                agent_id: str_or(row, "agent_id"),
                doing: doing(row, task.as_ref()),
                role,
                bucket,
                authority: row.get("authority").filter(|v| v.is_object()).cloned(),
                since_ms: int(&row["status"], "since_ms"),
                task,
                label: str_opt(row, "label"),
                remote,
            })
        })
        .collect();
    items.sort_by(|left, right| {
        left.bucket
            .cmp(&right.bucket)
            .then_with(|| left.role.rank().cmp(&right.role.rank()))
            .then_with(|| {
                left.task
                    .as_ref()
                    .map(|t| (t.mission_name.as_str(), t.task_id))
                    .cmp(
                        &right
                            .task
                            .as_ref()
                            .map(|t| (t.mission_name.as_str(), t.task_id)),
                    )
            })
            .then_with(|| left.session_id.as_str().cmp(right.session_id.as_str()))
    });
    let count = |b: AgentLiveBucket| items.iter().filter(|a| a.bucket == b).count();
    AgentsSummary {
        running: count(AgentLiveBucket::Running),
        queued: count(AgentLiveBucket::Queued),
        idle: count(AgentLiveBucket::Idle),
        waiting_human: count(AgentLiveBucket::WaitingHuman),
        unreachable: count(AgentLiveBucket::Unreachable),
        total: items.len(),
        items,
    }
}

fn home_remote(row: &Value) -> Option<HomeRemote> {
    let remote = row.get("remote").filter(|r| r.is_object())?;
    Some(HomeRemote {
        job_id: str_opt(remote, "job_id"),
        state: text(remote, "state").unwrap_or("leased").to_string(),
        node: str_opt(remote, "node"),
        engine: str_opt(remote, "engine"),
        model: str_opt(remote, "model"),
        task_id: int(remote, "task_id"),
        mission_id: int(remote, "mission_id"),
        resident_name: str_opt(remote, "resident_name"),
        since_ms: int(remote, "since_ms"),
    })
}

fn pane_local(pane: &spawn_core::tui::DiscoveredTerminal) -> &str {
    pane.address
        .split_once('/')
        .map_or(pane.address.as_str(), |(_, local)| local)
}

fn pane_activity_line(pane: &spawn_core::tui::DiscoveredTerminal) -> Option<String> {
    use super::super::agent_status::sanitize_activity_line;
    pane.current_activity
        .as_deref()
        .and_then(sanitize_activity_line)
        .or_else(|| {
            pane.telemetry
                .as_ref()
                .and_then(|t| t.active_command.as_deref())
                .and_then(sanitize_activity_line)
        })
        .or_else(|| sanitize_activity_line(&pane.title))
}

fn pane_screen_preview(pane: &spawn_core::tui::DiscoveredTerminal) -> Option<Vec<String>> {
    pane.screen_preview
        .as_deref()
        .and_then(spawn_core::tui::sanitize_screen_preview)
}

fn pane_session_id(pane: &spawn_core::tui::DiscoveredTerminal) -> Option<&str> {
    pane.labels
        .get("spawn_session_id")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .or(match &pane.origin {
            spawn_core::tui::TerminalOrigin::SpawnManaged { owner_session, .. }
                if !owner_session.is_empty() =>
            {
                Some(owner_session.as_str())
            }
            _ => None,
        })
}

fn orb_resident_ops_guardian(
    agents: &Value,
    live_terminals: &[spawn_core::tui::DiscoveredTerminal],
) -> Option<Value> {
    let ops = agents.as_array()?.iter().find(|r| {
        r["live"] == true
            && (text(r, "agent_id") == Some("agent_resident_ops")
                || text(r, "session_id") == Some("session_resident_ops"))
    })?;
    let session = text(ops, "session_id").unwrap_or("session_resident_ops");
    let raw_term = text(ops, "terminal").filter(|s| !s.is_empty());
    let is_orb_pane =
        |t: &spawn_core::tui::DiscoveredTerminal| match guardian_pane_node(t).as_deref() {
            Some(n) => n == "orb" || n == CONTROL_PLANE,
            None => !t.address.contains('/'),
        };
    let matched_pane = live_terminals.iter().find(|t| {
        matches!(t.state, spawn_core::tui::TerminalLiveState::Live { .. })
            && is_orb_pane(t)
            && (pane_session_id(t) == Some(session)
                || raw_term.is_some_and(|rt| {
                    t.address == rt
                        || pane_local(t) == rt
                        || matches!(&t.origin, spawn_core::tui::TerminalOrigin::SpawnManaged { terminal_name, .. } if terminal_name == rt)
                }))
    });
    let terminal = matched_pane
        .and_then(|p| {
            let local = pane_local(p);
            (!local.is_empty()).then(|| {
                let node = guardian_pane_node(p).unwrap_or_else(|| "orb".to_string());
                format!("{node}/{local}")
            })
        })
        .or_else(|| {
            raw_term.and_then(|rt| match rt.split_once('/') {
                Some((n, local))
                    if (n == "orb" || n == CONTROL_PLANE)
                        && !local.is_empty()
                        && !local.contains('/') =>
                {
                    Some(format!("{n}/{local}"))
                }
                Some(_) => None,
                None => Some(format!("orb/{rt}")),
            })
        });
    let terminal_local = terminal
        .as_deref()
        .map(|t| t.split_once('/').map_or(t, |(_, l)| l).to_string());
    let state = match text(&ops["status"], "kind") {
        Some("working") => "working",
        Some("needs_owner") => "blocked",
        Some("idle") => "idle",
        _ => "running",
    };
    let activity = matched_pane
        .and_then(pane_activity_line)
        .or_else(|| super::super::agent_status::board_activity_line(ops));
    let updated_at_ms =
        int(&ops["activity"], "last_event_at_ms").or_else(|| int(ops, "started_at_ms"));
    let last_error = if text(&ops["status"], "kind") == Some("needs_owner") {
        text(&ops["status"]["ask"], "reason")
            .or_else(|| text(&ops["status"]["ask"], "text"))
            .and_then(super::super::agent_status::sanitize_activity_line)
            .map_or(Value::Null, |s| json!(s))
    } else {
        Value::Null
    };
    Some(json!({
        "enabled": true,
        "state": state,
        "live": true,
        "agent_id": text(ops, "agent_id").unwrap_or("agent_resident_ops"),
        "session_id": session,
        "terminal": terminal,
        "terminal_local": terminal_local,
        "engine": ops.get("engine").cloned().unwrap_or(Value::Null),
        "model": ops.get("model").cloned().unwrap_or(Value::Null),
        "pid": matched_pane.and_then(spawn_core::tui::DiscoveredTerminal::pid),
        "restarts": 0,
        "last_error": last_error,
        "activity": activity,
        "screen_preview": matched_pane.and_then(pane_screen_preview),
        "updated_at_ms": updated_at_ms,
        "source": "resident_ops",
    }))
}

fn guardian_runtime_meta(
    pane: Option<&spawn_core::tui::DiscoveredTerminal>,
    beat_g: Option<&Value>,
) -> (Option<String>, Option<String>, bool, Option<String>) {
    let label = |k: &str| {
        pane.and_then(|p| p.labels.get(k))
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    };
    let beat_str = |k: &str| beat_g.and_then(|g| text(g, k)).filter(|s| !s.is_empty());
    let engine = label("spawn_engine")
        .or_else(|| beat_str("engine"))
        .or_else(|| pane.and_then(|p| p.agent.as_deref()))
        .map(str::to_string);
    let model = label("spawn_model")
        .or_else(|| beat_str("model"))
        .map(str::to_string);
    let fallback = label("spawn_guardian_fallback").map_or_else(
        || beat_g.is_some_and(|g| g["fallback"] == true),
        |v| v == "true",
    );
    let reason = label("spawn_guardian_reason")
        .or_else(|| beat_str("fallback_reason"))
        .map(str::to_string);
    (engine, model, fallback, reason)
}

fn merged_guardian_json(
    node_name: &str,
    node: &Value,
    beat_g: Option<&Value>,
    pane: Option<&spawn_core::tui::DiscoveredTerminal>,
) -> Value {
    use spawn_core::port::AgentStatus as WireAgentStatus;
    let node_lost = node["lost"] == true || text(node, "state") == Some("lost");
    let beat_state = beat_g.and_then(|g| text(g, "state"));
    let state = if node_lost && pane.is_none() {
        "offline"
    } else if let Some(s @ ("degraded" | "restarting")) = beat_state {
        s
    } else if let Some(p) = pane {
        match p.agent_status {
            WireAgentStatus::Working => "working",
            WireAgentStatus::Blocked => "blocked",
            WireAgentStatus::Idle => "idle",
            WireAgentStatus::Unknown => beat_state
                .filter(|s| !matches!(*s, "stopped" | "offline" | "disabled" | "error"))
                .unwrap_or("running"),
        }
    } else {
        beat_state.unwrap_or("stopped")
    };
    let terminal_local = pane
        .map(pane_local)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            beat_g
                .and_then(|g| text(g, "terminal_local"))
                .map(|s| s.rsplit_once('/').map_or(s, |(_, l)| l))
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string);
    let terminal = terminal_local.as_ref().map(|l| format!("{node_name}/{l}"));
    let agent_id = pane
        .and_then(|p| p.labels.get("spawn_agent_id").map(String::as_str))
        .filter(|s| !s.is_empty())
        .or_else(|| beat_g.and_then(|g| text(g, "agent_id")))
        .map_or_else(|| format!("agent_guardian_{node_name}"), str::to_string);
    let session_id = pane
        .and_then(pane_session_id)
        .or_else(|| beat_g.and_then(|g| text(g, "session_id")))
        .map_or_else(|| format!("session_guardian_{node_name}"), str::to_string);
    let (engine, model, fallback, fallback_reason) = guardian_runtime_meta(pane, beat_g);
    let pid = pane
        .and_then(spawn_core::tui::DiscoveredTerminal::pid)
        .map(i64::from)
        .or_else(|| beat_g.and_then(|g| int(g, "pid")));
    let activity = pane.and_then(pane_activity_line).or_else(|| {
        beat_g
            .and_then(|g| text(g, "activity"))
            .and_then(super::super::agent_status::sanitize_activity_line)
    });
    let live = !matches!(state, "degraded" | "restarting")
        && (pane.is_some()
            || (!node_lost && matches!(state, "live" | "running" | "working" | "idle" | "ready")));
    let enabled = pane.is_some() || beat_g.is_some_and(|g| g["enabled"] == true);
    json!({
        "enabled": enabled,
        "state": state,
        "mode": beat_g.and_then(|g| text(g, "mode")),
        "live": live,
        "agent_id": agent_id,
        "session_id": session_id,
        "terminal": terminal,
        "terminal_local": terminal_local,
        "engine": engine,
        "model": model,
        "primary_engine": beat_g.and_then(|g| text(g, "primary_engine")),
        "primary_model": beat_g.and_then(|g| text(g, "primary_model")),
        "fallback": fallback,
        "fallback_reason": fallback_reason,
        "switches": beat_g.and_then(|g| g["switches"].as_u64()).unwrap_or(0),
        "pool_size": beat_g.and_then(|g| g["pool_size"].as_u64()),
        "healthy_candidates": beat_g.and_then(|g| g["healthy_candidates"].as_u64()),
        "candidates": beat_g.and_then(|g| g["candidates"].as_array()).cloned(),
        "pid": pid,
        "restarts": beat_g.and_then(|g| g["restarts"].as_u64()).unwrap_or(0),
        "last_error": beat_g
            .and_then(|g| text(g, "last_error"))
            .and_then(super::super::agent_status::sanitize_activity_line),
        "activity": activity,
        "screen_preview": pane.and_then(pane_screen_preview).or_else(|| {
            let lines: Vec<String> = beat_g?
                .get("screen_preview")?
                .as_array()?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            spawn_core::tui::sanitize_screen_preview(&lines)
        }),
        "updated_at_ms": beat_g.and_then(|g| int(g, "updated_at_ms")).or_else(|| int(node, "last_beat_ms")),
    })
}

fn guardian_roster_status(
    pane: &spawn_core::tui::DiscoveredTerminal,
    beat_g: Option<&Value>,
    updated_at_ms: Option<i64>,
    jev_blocked: Option<&str>,
) -> Value {
    use spawn_core::port::AgentStatus as WireAgentStatus;
    if matches!(
        beat_g.and_then(|g| text(g, "state")),
        Some("degraded" | "restarting")
    ) {
        return json!({
            "kind": "needs_owner",
            "since_ms": updated_at_ms,
            "ask": {"what": "question", "text": beat_g.and_then(|g| text(g, "last_error")).and_then(super::super::agent_status::sanitize_activity_line)}
        });
    }
    if let Some(reason) = jev_blocked
        && pane.agent_status != WireAgentStatus::Working
    {
        return json!({
            "kind": "needs_owner",
            "since_ms": updated_at_ms,
            "ask": {"what": "blocked", "reason": reason}
        });
    }
    match pane.agent_status {
        WireAgentStatus::Working => json!({"kind": "working", "since_ms": updated_at_ms}),
        WireAgentStatus::Blocked => json!({
            "kind": "needs_owner",
            "since_ms": updated_at_ms,
            "ask": {"what": "question", "text": Value::Null}
        }),
        WireAgentStatus::Idle => json!({"kind": "idle", "since_ms": updated_at_ms}),
        WireAgentStatus::Unknown => {
            if beat_g.and_then(|g| text(g, "state")) == Some("working") {
                json!({"kind": "working", "since_ms": updated_at_ms})
            } else {
                json!({"kind": "idle", "since_ms": updated_at_ms})
            }
        }
    }
}

#[path = "guardian_jev.rs"]
mod guardian_jev;
use guardian_jev::{
    GuardianJevBlocked, guardian_jev_blocked_map, guardian_pane_node, guardian_row_node,
    is_excluded_guardian_lifecycle, is_guardian_row, lookup_guardian_jev_blocked,
};

fn surface_live_guardians_in_roster(
    agents: &mut Value,
    guardian_panes: &BTreeMap<String, &spawn_core::tui::DiscoveredTerminal>,
    beat_by_node: &BTreeMap<String, Value>,
    node_beat_ms: &BTreeMap<String, i64>,
    jev_blocked: &BTreeMap<String, GuardianJevBlocked>,
) {
    let Some(rows) = agents.as_array_mut() else {
        return;
    };
    for (node_name, pane) in guardian_panes {
        let beat_g = beat_by_node.get(node_name);
        let terminal = format!("{node_name}/{}", pane_local(pane));
        let agent_id = format!("agent_guardian_{node_name}");
        let session_id = format!("session_guardian_{node_name}");
        let rep_agent = pane
            .labels
            .get("spawn_agent_id")
            .filter(|s| !s.is_empty())
            .map(String::as_str)
            .or_else(|| beat_g.and_then(|g| text(g, "agent_id")));
        let rep_session =
            pane_session_id(pane).or_else(|| beat_g.and_then(|g| text(g, "session_id")));
        let updated_at_ms = beat_g
            .and_then(|g| int(g, "updated_at_ms"))
            .or_else(|| node_beat_ms.get(node_name).copied());
        let blocked_reason = lookup_guardian_jev_blocked(
            node_name,
            beat_g,
            None,
            rep_session,
            rep_agent,
            updated_at_ms,
            jev_blocked,
        )
        .map(|b| b.reason.as_str());
        let status = guardian_roster_status(pane, beat_g, updated_at_ms, blocked_reason);
        let activity = pane_activity_line(pane).or_else(|| {
            beat_g
                .and_then(|g| text(g, "activity"))
                .and_then(super::super::agent_status::sanitize_activity_line)
        });
        let (engine, model, fallback, fallback_reason) = guardian_runtime_meta(Some(pane), beat_g);
        let preview = pane_screen_preview(pane);
        let row = if let Some(existing) = rows.iter_mut().find(|r| {
            guardian_row_node(r).is_none_or(|n| n == node_name)
                && text(r, "session_id").is_none_or(|s| s == session_id)
                && text(r, "agent_id").is_none_or(|a| a == agent_id)
                && (text(r, "session_id") == Some(session_id.as_str())
                    || text(r, "agent_id") == Some(agent_id.as_str())
                    || text(r, "terminal") == Some(terminal.as_str()))
        }) {
            let ek = text(&existing["status"], "kind");
            let stale_jev = is_excluded_guardian_lifecycle(beat_g)
                && ek == Some("needs_owner")
                && text(&existing["status"]["ask"], "what") == Some("blocked");
            if matches!(ek, None | Some("ended" | "unreachable"))
                || (blocked_reason.is_some() && ek == Some("idle"))
                || stale_jev
            {
                existing["status"] = status;
            }
            existing
        } else {
            let working = text(&status, "kind") == Some("working");
            rows.push(json!({
                "session_id": session_id, "agent_id": agent_id,
                "engine": Value::Null, "model": Value::Null, "fallback_reason": Value::Null,
                "current_activity": Value::Null, "screen_preview": Value::Null,
                "label": format!("guardian · {node_name}"), "status": status,
                "activity": {
                    "current_tool": Value::Null, "current_tool_summary": activity,
                    "jobs": [], "last_event_at_ms": updated_at_ms, "turn_open": working,
                },
            }));
            rows.last_mut().expect("just pushed")
        };
        row["role"] = json!("node_guardian");
        row["node"] = json!(node_name);
        row["live"] = json!(true);
        row["watched"] = json!(true);
        row["terminal"] = json!(terminal);
        row["fallback"] = json!(fallback);
        for (k, v) in [
            ("model", &model),
            ("fallback_reason", &fallback_reason),
            ("current_activity", &activity),
        ] {
            if let Some(s) = v {
                row[k] = json!(s);
            }
        }
        if let Some(ref lines) = preview {
            row["screen_preview"] = json!(lines);
        }
        if row["engine"].is_null()
            && let Some(ref eng) = engine
        {
            row["engine"] = json!(eng);
        }
    }
}

struct LiveTerminalIndex<'a> {
    address: HashMap<&'a str, &'a spawn_core::tui::DiscoveredTerminal>,
    local: HashMap<&'a str, &'a spawn_core::tui::DiscoveredTerminal>,
    terminal_name: HashMap<&'a str, &'a spawn_core::tui::DiscoveredTerminal>,
    session: HashMap<&'a str, &'a spawn_core::tui::DiscoveredTerminal>,
    agent: HashMap<&'a str, &'a spawn_core::tui::DiscoveredTerminal>,
    node_local: HashMap<(String, &'a str), &'a spawn_core::tui::DiscoveredTerminal>,
}

impl<'a> LiveTerminalIndex<'a> {
    fn build(live_terminals: &'a [spawn_core::tui::DiscoveredTerminal]) -> Self {
        let mut idx = Self {
            address: HashMap::new(),
            local: HashMap::new(),
            terminal_name: HashMap::new(),
            session: HashMap::new(),
            agent: HashMap::new(),
            node_local: HashMap::new(),
        };
        for t in live_terminals {
            if !matches!(t.state, spawn_core::tui::TerminalLiveState::Live { .. }) {
                continue;
            }
            let pane_node = guardian_pane_node(t);
            if t.labels.get("spawn_role").map(String::as_str) == Some("node_guardian")
                && pane_node.is_none()
            {
                continue;
            }
            idx.address.entry(t.address.as_str()).or_insert(t);
            let local = pane_local(t);
            idx.local.entry(local).or_insert(t);
            if let spawn_core::tui::TerminalOrigin::SpawnManaged { terminal_name, .. } = &t.origin {
                idx.terminal_name.entry(terminal_name.as_str()).or_insert(t);
            }
            if let Some(sid) = pane_session_id(t)
                && sid
                    .strip_prefix("session_guardian_")
                    .is_none_or(|n| pane_node.as_deref() == Some(n))
            {
                idx.session.entry(sid).or_insert(t);
            }
            if let Some(aid) = t.labels.get("spawn_agent_id").map(String::as_str)
                && aid
                    .strip_prefix("agent_guardian_")
                    .is_none_or(|n| pane_node.as_deref() == Some(n))
            {
                idx.agent.entry(aid).or_insert(t);
            }
            if let Some(node) = pane_node {
                if let spawn_core::tui::TerminalOrigin::SpawnManaged { terminal_name, .. } =
                    &t.origin
                {
                    idx.node_local
                        .entry((node.clone(), terminal_name.as_str()))
                        .or_insert(t);
                }
                idx.node_local.entry((node, local)).or_insert(t);
            }
        }
        idx
    }

    fn find_for_roster(
        &self,
        term: Option<&str>,
        session: Option<&str>,
        agent_id: Option<&str>,
    ) -> Option<&'a spawn_core::tui::DiscoveredTerminal> {
        term.and_then(|addr| {
            self.address
                .get(addr)
                .or_else(|| self.local.get(addr))
                .or_else(|| self.terminal_name.get(addr))
                .copied()
        })
        .or_else(|| session.and_then(|s| self.session.get(s).copied()))
        .or_else(|| agent_id.and_then(|a| self.agent.get(a).copied()))
    }

    fn find_for_guardian(
        &self,
        node: &str,
        term: Option<&str>,
    ) -> Option<&'a spawn_core::tui::DiscoveredTerminal> {
        let canonical_session = format!("session_guardian_{node}");
        let canonical_agent = format!("agent_guardian_{node}");
        term.and_then(|addr| match addr.split_once('/') {
            Some((n, local)) if n == node => self.find_by_node_local(node, local),
            Some(_) => None,
            None => self.find_by_node_local(node, addr),
        })
        .or_else(|| self.session.get(canonical_session.as_str()).copied())
        .or_else(|| self.agent.get(canonical_agent.as_str()).copied())
        .filter(|t| guardian_pane_node(t).as_deref() == Some(node))
    }

    fn find_by_node_local(
        &self,
        node: &str,
        local: &str,
    ) -> Option<&'a spawn_core::tui::DiscoveredTerminal> {
        self.node_local.get(&(node.to_string(), local)).copied()
    }
}

fn attach_live_previews_to_roster(agents: &mut Value, index: &LiveTerminalIndex<'_>) {
    let Some(rows) = agents.as_array_mut() else {
        return;
    };
    for row in rows {
        if row
            .get("screen_preview")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            continue;
        }
        let matched = if is_guardian_row(row) {
            guardian_row_node(row)
                .and_then(|node| index.find_for_guardian(node, text(row, "terminal")))
        } else {
            index.find_for_roster(
                text(row, "terminal"),
                text(row, "session_id"),
                text(row, "agent_id"),
            )
        };
        if let Some(preview) = matched.and_then(pane_screen_preview) {
            row["screen_preview"] = json!(preview);
        }
    }
}

/// Merge per-node `beat["guardian"]` telemetry and live `spawn_role=node_guardian`
/// terminal panes onto `/api/fleet`'s `nodes[i].guardian` and unified `agents` roster.
pub(in crate::serve) fn project_node_guardians(
    nodes: &mut Value,
    agents: &mut Value,
    live_terminals: &[spawn_core::tui::DiscoveredTerminal],
) {
    let terminal_index = LiveTerminalIndex::build(live_terminals);
    let mut guardian_panes: BTreeMap<String, &spawn_core::tui::DiscoveredTerminal> =
        BTreeMap::new();
    for t in live_terminals {
        if !matches!(t.state, spawn_core::tui::TerminalLiveState::Live { .. })
            || t.labels.get("spawn_role").map(String::as_str) != Some("node_guardian")
        {
            continue;
        }
        let Some(node) = guardian_pane_node(t) else {
            continue;
        };
        let replace = guardian_panes.get(&node).is_none_or(|prev| {
            prev.labels.get("spawn.control").map(String::as_str) == Some("observe_only")
                && t.labels.get("spawn.control").map(String::as_str) != Some("observe_only")
        });
        if replace {
            guardian_panes.insert(node, t);
        }
    }

    let jev_blocked = guardian_jev_blocked_map(agents);
    let mut beat_by_node: BTreeMap<String, Value> = BTreeMap::new();
    let mut node_beat_ms: BTreeMap<String, i64> = BTreeMap::new();
    for node in nodes.as_array_mut().into_iter().flatten() {
        let Some(name) = text(node, "name").map(str::to_string) else {
            continue;
        };
        if let Some(ms) = int(node, "last_beat_ms") {
            node_beat_ms.insert(name.clone(), ms);
        }
        let beat_g = node.get("guardian").filter(|v| v.is_object()).cloned();
        if let Some(ref bg) = beat_g {
            beat_by_node.insert(name.clone(), bg.clone());
        }
        let pane = guardian_panes.get(&name).copied().or_else(|| {
            let local = beat_g
                .as_ref()
                .and_then(|g| text(g, "terminal_local"))
                .filter(|s| !s.is_empty())?;
            terminal_index.find_by_node_local(&name, local)
        });
        if pane.is_none() && (text(node, "status") == Some("revoked") || is_cold_standby(node)) {
            node["guardian"] = Value::Null;
            continue;
        }
        let is_orb = name == "orb" || name == CONTROL_PLANE;
        let beat_missing_or_off = beat_g
            .as_ref()
            .is_none_or(|g| g["enabled"] != true && text(g, "terminal_local").is_none());
        if is_orb
            && pane.is_none()
            && beat_missing_or_off
            && let Some(fallback) = orb_resident_ops_guardian(agents, live_terminals)
        {
            node["guardian"] = fallback;
            continue;
        }
        if pane.is_some() || beat_g.is_some() {
            let mut merged = merged_guardian_json(&name, node, beat_g.as_ref(), pane);
            if merged["live"] == true
                && let Some(blocked) = lookup_guardian_jev_blocked(
                    &name,
                    beat_g.as_ref(),
                    text(&merged, "state"),
                    text(&merged, "session_id"),
                    text(&merged, "agent_id"),
                    int(&merged, "updated_at_ms"),
                    &jev_blocked,
                )
            {
                merged["state"] = json!("blocked");
                if merged["last_error"].is_null() {
                    merged["last_error"] = json!(
                        super::super::agent_status::sanitize_activity_line(&blocked.reason)
                    );
                }
            }
            let (canonical_session, canonical_agent) = (
                format!("session_guardian_{name}"),
                format!("agent_guardian_{name}"),
            );
            if text(&merged, "session_id").is_some_and(|s| s != canonical_session) {
                merged["session_id"] = json!(canonical_session);
            }
            if text(&merged, "agent_id").is_some_and(|s| s != canonical_agent) {
                merged["agent_id"] = json!(canonical_agent);
            }
            node["guardian"] = merged;
        }
    }

    surface_live_guardians_in_roster(
        agents,
        &guardian_panes,
        &beat_by_node,
        &node_beat_ms,
        &jev_blocked,
    );
    attach_live_previews_to_roster(agents, &terminal_index);
}

#[cfg(test)]
#[path = "fleet_tests.rs"]
mod guardian_tests;
