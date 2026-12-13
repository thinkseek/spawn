//! Home's fleet parts: the cluster's nodes, the supervisor, the always-on
//! agents and every agent by its status ([`super`]'s module docs).

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Value, json};
use spawn_core::follow_up::OpenFollowUp;

use super::missions::{Task, mission_name};
use super::{CONTROL_PLANE, HealthReason, SupervisorDownCause, int, items, text};
use crate::nodes::availability::NodeAvailability;
use crate::supervise::{Placement, SUPERVISOR_SESSION};

// ---------------------------------------------------------------------------
// The missions' view of the fleet

/// A resident of the mission board that is not retired.
struct Resident {
    name: String,
    agent_id: Option<String>,
    session_id: Option<String>,
    /// Approved: expected to run.
    approved: bool,
    /// An open mission names it its resident with `objectives.placement`
    /// `remote` ([`Placement::Remote`]): no terminal here is expected.
    remote: bool,
}

/// An open task of a mission that names a resident (`objectives.resident`),
/// as the board holds it: what the resident waits on when another worker
/// holds it.
struct MissionTask {
    resident: String,
    task: i64,
    session_id: Option<String>,
    agent_id: Option<String>,
}

/// A task an agent holds, as a row names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeTaskRef {
    pub(in crate::serve) mission_id: Option<i64>,
    pub(in crate::serve) mission_name: String,
    pub(in crate::serve) task_id: Option<i64>,
    pub(in crate::serve) title: Option<String>,
    /// The task's state in an observer's words (`in work`, `gating`, ...).
    pub(in crate::serve) state_label: String,
    /// The store's state.
    #[serde(skip)]
    state: String,
    #[serde(skip)]
    at_ms: i64,
}

/// What the mission board says of the fleet: the residents and the open
/// task each session (and agent) holds.
pub(in crate::serve) struct Context {
    residents: Vec<Resident>,
    open_tasks: BTreeMap<String, HomeTaskRef>,
    /// The open tasks of the missions that name a resident.
    mission_tasks: Vec<MissionTask>,
    /// How many tasks on the board are open; none when the board was not
    /// read (then the fleet is never taken for idle).
    open: Option<usize>,
}

/// What the store says of the **whole** mission board, beyond the page the
/// board read answers (`/api/missions?summary=1` answers its newest
/// missions only, so a long board hides older ones):
/// `PostgresStore::home_mission_facts`.
#[derive(Debug, Clone, Copy)]
pub(in crate::serve) enum Facts<'a> {
    /// Not read: the page of the board is all that is known.
    Unread,
    /// Read: `{open_tasks, remote_residents}`.
    Known(&'a Value),
    /// The read failed: nothing of the whole board is known, so the fleet
    /// is never taken for idle.
    Failed,
}

impl Context {
    /// From `/api/missions?summary=1` and the whole board's `facts`: the
    /// facts outrank the page, which holds the newest missions only. A
    /// task open on a mission the page does not hold keeps the fleet off
    /// idle, and a resident an open mission off the page runs remotely is
    /// still remote (no terminal here is expected of it).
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

    /// From `/api/missions?summary=1`, or nothing known without it.
    pub(in crate::serve) fn new(board: Option<&Value>) -> Self {
        let mut residents = Vec::new();
        let mut open_tasks: BTreeMap<String, HomeTaskRef> = BTreeMap::new();
        let mut mission_tasks = Vec::new();
        let Some(board) = board else {
            return Self {
                residents,
                open_tasks,
                mission_tasks,
                open: None,
            };
        };
        let remote = remote_residents(board);
        for resident in items(board, "residents") {
            let state = text(resident, "state").unwrap_or_default();
            if state == "retired" {
                continue;
            }
            let agent_id = text(resident, "agent_id").map(str::to_string);
            let session_id = text(resident, "session_id").map(str::to_string);
            let name = text(resident, "name")
                .map(str::to_string)
                .or_else(|| agent_id.clone())
                .or_else(|| session_id.clone())
                .unwrap_or_else(|| "resident".to_string());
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
                    mission_tasks.push(MissionTask {
                        resident: resident.to_string(),
                        task: id,
                        session_id: text(raw, "session_id").map(str::to_string),
                        agent_id: text(raw, "agent_id").map(str::to_string),
                    });
                }
                let held = HomeTaskRef {
                    mission_id: int(mission, "id"),
                    mission_name: name.clone(),
                    task_id: int(raw, "id"),
                    title: text(raw, "task_title").map(str::to_string),
                    state_label: task.state_label(),
                    state: task.state().to_string(),
                    at_ms: task.latest_record().unwrap_or(0),
                };
                for key in [text(raw, "session_id"), text(raw, "agent_id")]
                    .into_iter()
                    .flatten()
                {
                    let better = open_tasks
                        .get(key)
                        .is_none_or(|kept| holds_before(&held, kept));
                    if better {
                        open_tasks.insert(key.to_string(), held.clone());
                    }
                }
            }
        }
        Self {
            residents,
            open_tasks,
            mission_tasks,
            open: Some(open),
        }
    }

    /// Whether the board was read and holds no open task: the fleet is
    /// idle, and has no work a lost node could be holding.
    pub(in crate::serve) fn idle(&self) -> bool {
        self.open == Some(0)
    }

    /// Where `resident` runs: remotely when an open mission says so, else
    /// a terminal here, in its session (`id` when the board names none).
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

    /// What `resident` is doing. A resident placed here is down when its
    /// best `row` does not run ([`missing_reason`]); one placed remotely is
    /// never down for want of a terminal here. Otherwise it works on the
    /// open task it holds, waits on the open tasks other workers hold in
    /// the missions it is the resident of, or is idle.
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
            .and_then(|session| self.open_tasks.get(session))
            .or_else(|| {
                resident
                    .agent_id
                    .as_deref()
                    .and_then(|agent| self.open_tasks.get(agent))
            })
            .and_then(|task| task.task_id);
        if let Some(task) = held {
            return ResidentState::Working { task };
        }
        let children: Vec<i64> = self
            .mission_tasks
            .iter()
            .filter(|open| {
                open.resident == resident.name
                    && !mine(open.session_id.as_ref(), open.agent_id.as_ref())
            })
            .map(|open| open.task)
            .collect();
        if children.is_empty() {
            ResidentState::Idle {}
        } else {
            ResidentState::Waiting { children }
        }
    }

    fn resident_of(&self, row: &Value) -> Option<&Resident> {
        let session = text(row, "session_id");
        let agent = text(row, "agent_id");
        self.residents.iter().find(|resident| {
            (session.is_some() && resident.session_id.as_deref() == session)
                || (agent.is_some() && resident.agent_id.as_deref() == agent)
        })
    }

    fn held_task(&self, row: &Value) -> Option<&HomeTaskRef> {
        text(row, "session_id")
            .and_then(|session| self.open_tasks.get(session))
            .or_else(|| text(row, "agent_id").and_then(|agent| self.open_tasks.get(agent)))
    }
}

/// The residents an open mission of the board runs remotely
/// (`objectives.placement` `remote`, [`Placement::Remote`]), by name.
fn remote_residents(board: &Value) -> BTreeSet<String> {
    items(board, "missions")
        .filter(|mission| matches!(text(mission, "state"), Some("open" | "active")))
        .filter(|mission| {
            mission
                .pointer("/objectives/placement")
                .and_then(Value::as_str)
                == Some("remote")
        })
        .filter_map(|mission| {
            mission
                .pointer("/objectives/resident")
                .and_then(Value::as_str)
        })
        .map(str::to_string)
        .collect()
}

/// The active remote agent jobs (`PostgresStore::home_remote_agents`, states
/// `leased` and `queued`) merged into `rows`: a worker running on a node has
/// no live local session row, so without them Home and Fleet count no agent
/// for it.
///
/// Identity is the mission task's (`agent_id`/`session_id` in the read),
/// which is why a resident the job serves is named instead of an empty
/// worker. A job whose agent or session a local row already names is that
/// agent: when the local row is not live (its terminal ended or never
/// started while the job runs elsewhere), the remote reality **overlays**
/// the row so it stops reading `ended / never_started`; a live local row
/// stays the local truth. A job with no local row is appended as its own
/// remote work thread. Each row carries the same `remote` descriptor the
/// web draws the node, engine/model, task and job from (#748).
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
            .or_else(|| text(job, "job_id").map(str::to_string));
        let matched = agent
            .as_deref()
            .and_then(|agent| by_agent.get(agent))
            .or_else(|| {
                session
                    .as_deref()
                    .and_then(|session| by_session.get(session))
            })
            .copied();
        match matched {
            Some(idx) if !overlaid.contains(&idx) => {
                // A live local session is the truth; an ended/never-started
                // one is the stale projection the remote job replaces.
                if rows[idx]["live"].as_bool() == Some(true) {
                    continue;
                }
                overlaid.insert(idx);
                overlay_remote_row(&mut rows[idx], &remote, job);
            }
            Some(_) => {} // the matched row already carries an earlier job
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

/// Build the wire `remote` descriptor of one job, with its real mission and
/// task names resolved through the same label rules the board uses.
fn remote_descriptor(job: &Value) -> Value {
    let state = text(job, "state").unwrap_or("leased");
    let leased = int(job, "leased_at_ms");
    let enqueued = int(job, "enqueued_at_ms");
    let since = leased.or(enqueued);
    let mission_id = int(job, "mission_id");
    let task_id = int(job, "task_id");
    let mission_name = remote_mission_name(job, mission_id);
    let task_title = remote_task_title(job);
    json!({
        "job_id": text(job, "job_id"),
        "state": state,
        "node": text(job, "node"),
        "node_id": text(job, "node_id"),
        "engine": text(job, "engine"),
        "model": text(job, "model"),
        "mission_id": mission_id,
        "task_id": task_id,
        "mission_name": mission_name,
        "task_title": task_title,
        "task_state": text(job, "task_state"),
        "task_kind": text(job, "task_kind"),
        "resident_name": text(job, "resident_name"),
        "leased_at_ms": leased,
        "enqueued_at_ms": enqueued,
        "lease_expires_ms": int(job, "lease_expires_ms"),
        "queue_deadline_ms": int(job, "queue_deadline_ms"),
        "since_ms": since,
    })
}

/// The mission's real line name when the read carried its text, else the
/// id fallback Home has always used (`Mission N`).
fn remote_mission_name(job: &Value, mission_id: Option<i64>) -> String {
    if let (Some(id), Some(text)) = (mission_id, text(job, "mission_text"))
        && !text.trim().is_empty()
    {
        let sources: Vec<String> = items(job, "mission_sources")
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let named = super::super::labels::mission_name(id, text, &sources);
        if !named.trim().is_empty() {
            return named;
        }
    }
    mission_id.map_or_else(|| "Mission".to_string(), |id| format!("Mission {id}"))
}

/// The task's real title from its brief (the objective line / `Goal:` / first
/// line), or null when the read carries no brief.
fn remote_task_title(job: &Value) -> Option<String> {
    let brief = text(job, "task_brief")?;
    if brief.trim().is_empty() {
        return None;
    }
    let objective = int(job, "task_objective").and_then(|n| u64::try_from(n).ok());
    let title = super::super::labels::task_title(brief, objective, None);
    (!title.trim().is_empty()).then_some(title)
}

/// A fleet/Home row for a remote job with no local session row.
fn remote_row(session_id: &str, agent_id: Option<&str>, remote: &Value, job: &Value) -> Value {
    let state = text(remote, "state").unwrap_or("leased");
    let since = int(remote, "since_ms");
    let mut row = json!({
        "session_id": session_id,
        "agent_id": agent_id.unwrap_or_default(),
        "role": "worker",
        "live": true,
        "engine": remote["engine"],
        "label": remote_label(job),
        "task_title": remote["task_title"],
        "mission_name": remote["mission_name"],
        "activity": {"last_event_at_ms": since},
        "status": remote_status(state, since),
        "remote": remote,
    });
    if let (Some(mission), Some(task)) = (int(job, "mission_id"), int(job, "task_id")) {
        row["remote_task"] = json!({"mission_id": mission, "task_id": task});
    }
    row
}

/// Replace a stale local row's terminal state with the active remote job's
/// reality, keeping its canonical session id (the deep link the Home card
/// opens must find this same fleet row).
fn overlay_remote_row(row: &mut Value, remote: &Value, job: &Value) {
    let state = text(remote, "state").unwrap_or("leased");
    let since = int(remote, "since_ms");
    let label = match text(remote, "task_title") {
        Some(title) if !title.trim().is_empty() => format!(
            "{} · {title}",
            text(remote, "mission_name").unwrap_or("Mission")
        ),
        _ => remote_label(job),
    };
    if let Some(object) = row.as_object_mut() {
        object.insert("live".to_string(), json!(true));
        object.insert("status".to_string(), remote_status(state, since));
        object.insert("remote".to_string(), remote.clone());
        object.insert("label".to_string(), json!(label));
        object.insert("task_title".to_string(), remote["task_title"].clone());
        object.insert("mission_name".to_string(), remote["mission_name"].clone());
        if object.get("engine").is_none_or(Value::is_null) {
            object.insert("engine".to_string(), remote["engine"].clone());
        }
        if text(remote, "resident_name").is_some() {
            object.insert("resident_name".to_string(), remote["resident_name"].clone());
        }
        // The activity clock drives "last seen"/elapsed words.
        if let Some(activity) = object.get_mut("activity").and_then(Value::as_object_mut) {
            activity.insert("last_event_at_ms".to_string(), json!(since));
        }
        if let (Some(mission), Some(task)) = (int(job, "mission_id"), int(job, "task_id")) {
            object.insert(
                "remote_task".to_string(),
                json!({"mission_id": mission, "task_id": task}),
            );
        }
    }
}

/// The closed status a remote job projects: `working` while leased,
/// `queued` while it waits for a node.
fn remote_status(state: &str, since_ms: Option<i64>) -> Value {
    match state {
        "queued" => json!({"kind": "queued", "since_ms": since_ms}),
        _ => json!({"kind": "working", "since_ms": since_ms}),
    }
}

/// A remote agent's label: the node, then the engine and its model.
fn remote_label(job: &Value) -> String {
    let mut parts: Vec<String> = text(job, "node").map(str::to_string).into_iter().collect();
    let engine = text(job, "engine");
    let model = text(job, "model");
    match (engine, model) {
        (Some(engine), Some(model)) => parts.push(format!("{engine}/{model}")),
        (Some(engine), None) => parts.push(engine.to_string()),
        (None, Some(model)) => parts.push(model.to_string()),
        (None, None) => {}
    }
    if parts.is_empty() {
        return text(job, "job_id").unwrap_or("remote agent").to_string();
    }
    parts.join(" · ")
}

/// The task a remote agent's row names (`remote_task`/`remote`), for a job
/// whose mission the page's board does not hold.
fn remote_task(row: &Value) -> Option<HomeTaskRef> {
    let remote = row.get("remote");
    let task_id = int(&row["remote_task"], "task_id").or_else(|| int(remote?, "task_id"))?;
    let mission_id = int(&row["remote_task"], "mission_id").or_else(|| int(remote?, "mission_id"));
    let mission_name = remote
        .and_then(|remote| text(remote, "mission_name"))
        .map(str::to_string)
        .or_else(|| mission_id.map(|id| format!("Mission {id}")))
        .unwrap_or_else(|| "Mission".to_string());
    let title = remote
        .and_then(|remote| text(remote, "task_title"))
        .map(str::to_string);
    let state = remote
        .and_then(|remote| text(remote, "state"))
        .unwrap_or("leased");
    let state_label = match state {
        "queued" => "queued for a node".to_string(),
        _ => "running on a node".to_string(),
    };
    Some(HomeTaskRef {
        mission_id,
        mission_name,
        task_id: Some(task_id),
        title,
        state_label,
        state: "delivered".to_string(),
        at_ms: int(remote.unwrap_or(&Value::Null), "since_ms").unwrap_or(0),
    })
}

/// Delivered work outranks a task still queued for delivery; then the
/// latest.
fn holds_before(task: &HomeTaskRef, kept: &HomeTaskRef) -> bool {
    let rank = |task: &HomeTaskRef| u8::from(task.state == "assigned");
    (rank(task), std::cmp::Reverse(task.at_ms)) < (rank(kept), std::cmp::Reverse(kept.at_ms))
}

// ---------------------------------------------------------------------------
// Statuses

/// Which of the live buckets an agent's status puts it in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum AgentLiveBucket {
    /// A turn runs, a tool call is open or a job of its own runs.
    Running,
    /// A remote job waits for a node to lease it.
    Queued,
    /// It waits on its owner (a permission, a question, a stalled end).
    WaitingHuman,
    /// Its turn ended and nothing is pending.
    Idle,
    /// Recorded running, but no Bridge vouches for its engine.
    Unreachable,
}

/// The agent's bucket by its `status`, or none for an ended agent (or a
/// row with no status).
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

/// How well a row says an agent runs: the best row of several stands for it.
fn liveness_rank(row: &Value) -> u8 {
    match bucket(row) {
        Some(AgentLiveBucket::Running) => 0,
        Some(AgentLiveBucket::Queued) => 1,
        Some(AgentLiveBucket::WaitingHuman) => 2,
        Some(AgentLiveBucket::Idle) => 3,
        Some(AgentLiveBucket::Unreachable) => 4,
        None => 5,
    }
}

fn is_supervisor(row: &Value) -> bool {
    text(row, "role") == Some("supervisor") || text(row, "session_id") == Some(SUPERVISOR_SESSION)
}

/// What an agent is doing, beyond its bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum Doing {
    /// It runs a tool call (`Bash`, with what it runs).
    Tool {
        tool: String,
        summary: Option<String>,
    },
    /// It waits on a background job of its own.
    Job { job_kind: String },
    /// Its task moved past its hands (gating, in review, ...).
    TaskStep { state_label: String },
    /// Its bucket says it.
    Status {},
}

fn doing(row: &Value, task: Option<&HomeTaskRef>) -> Doing {
    let working = bucket(row) == Some(AgentLiveBucket::Running);
    let activity = &row["activity"];
    if working {
        if let Some(tool) = text(activity, "current_tool") {
            return Doing::Tool {
                tool: tool.to_string(),
                summary: text(activity, "current_tool_summary").map(str::to_string),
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

/// `Bash · cargo test`, or the job it waits on, in a line.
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

// ---------------------------------------------------------------------------
// Cluster

/// What a node is to the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum NodeKind {
    /// This host: the ledger, the gateway and the UI.
    ControlPlane,
    /// An enrolled node that runs work.
    Worker,
}

/// How a node is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum NodeState {
    /// It beats and takes work.
    Live,
    /// It beats but takes no work now (drained, degraded, or not keyed yet).
    Degraded,
    /// It missed its heartbeats.
    Lost,
}

/// One node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeNodeSummary {
    pub(in crate::serve) name: String,
    pub(in crate::serve) kind: NodeKind,
    pub(in crate::serve) state: NodeState,
    pub(in crate::serve) last_seen_ms: Option<i64>,
    /// Issue #622: whether its loss is an outage
    /// ([`crate::nodes::availability`]); the control plane always is.
    #[serde(rename = "always_on", serialize_with = "serialize_always_on")]
    pub(in crate::serve) availability: NodeAvailability,
}

/// [`HomeNodeSummary::availability`] as the API says it (`always_on`).
#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `serialize_with` passes the field by reference"
)]
fn serialize_always_on<S: serde::Serializer>(
    availability: &NodeAvailability,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(availability.always_on())
}

/// How the control plane and its workers are laid out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum ClusterTopology {
    /// No worker node is enrolled: the control plane runs everything.
    SingleHost {},
    /// Worker nodes are enrolled.
    Cluster {
        control_plane_online: bool,
        workers_online: usize,
        workers_degraded: usize,
        workers_offline: usize,
        /// The control plane and every worker.
        total_nodes: usize,
    },
    /// The node list could not be read.
    Unknown {},
}

/// `cluster`.
#[derive(Debug, Serialize)]
pub(in crate::serve) struct ClusterNodesSummary {
    pub(in crate::serve) topology: ClusterTopology,
    /// The control plane first, then the workers by name.
    pub(in crate::serve) nodes: Vec<HomeNodeSummary>,
}

/// Whether a v1 node of `/api/nodes` takes grants: the rule the
/// supervisor's capacity section reads it by (`crate::supervise`'s
/// `NodeHealth::Active`), so Home's `live` and the supervisor's `active`
/// are one count. Beating is not enough: a node drained (by its owner or
/// by its low battery), degraded, whose own beat says `draining`, that
/// gives an unready reason, or that owes a new spec, is granted nothing.
fn v1_takes_grants(node: &Value, soft_drained: bool) -> bool {
    node["drained"] != true
        && node["degraded"] != true
        && !soft_drained
        && text(node, "beat_state").is_some_and(|state| state != "draining")
        && items(node, "unready_reasons").next().is_none()
        && node["spec_matched"] == true
}

/// One enrolled node of `/api/nodes`, or none for a revoked one. A node
/// that beats but takes no work (drained by its owner or by its low
/// battery, degraded, draining, unready, or owing a new spec) is degraded,
/// never live: live is the capacity the cluster has
/// ([`v1_takes_grants`]).
fn worker(node: &Value) -> Option<HomeNodeSummary> {
    let name = text(node, "name").unwrap_or_default().to_string();
    let soft_drained = node["effective_drained"] == true;
    let (state, last_seen_ms) = if text(node, "proto") == Some("node-v1") {
        let state = match text(node, "status") {
            Some("revoked") => return None,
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
    Some(HomeNodeSummary {
        name,
        kind: NodeKind::Worker,
        state,
        last_seen_ms,
        availability: NodeAvailability::of_node(node),
    })
}

/// The cluster from `/api/nodes`' `nodes` (none when it could not be read).
pub(in crate::serve) fn cluster(nodes: Option<&Value>, now: i64) -> ClusterNodesSummary {
    let control = HomeNodeSummary {
        name: CONTROL_PLANE.to_string(),
        kind: NodeKind::ControlPlane,
        // It answers this read.
        state: NodeState::Live,
        last_seen_ms: Some(now),
        availability: NodeAvailability::AlwaysOn,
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
    let count = |state: NodeState| workers.iter().filter(|node| node.state == state).count();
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

/// The nodes' reasons: the lost workers, then the degraded ones.
///
/// Healthy idle (owner acceptance standard #1): while the fleet is `idle`
/// (the board was read and holds no open task) and at least one worker is
/// live, a lost worker is history, not an outage: nothing waits on it and
/// the cluster has capacity, so it pins no `degraded`. A lost worker still
/// says so whenever work is open (it may be what the work waits on) or no
/// worker is live (the cluster has lost its capacity).
///
/// Intermittent nodes (issue #622): a lost intermittent worker (a laptop
/// asleep) is no outage while an always-on worker is live, work open or
/// not; its own card still says it is lost. With no always-on worker live
/// it counts like any other.
pub(in crate::serve) fn node_reasons(
    cluster: &ClusterNodesSummary,
    idle: bool,
) -> Vec<HealthReason> {
    let workers = || {
        cluster
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Worker)
    };
    let named = |state: NodeState| -> Vec<String> {
        workers()
            .filter(|node| node.state == state)
            .map(|node| node.name.clone())
            .collect()
    };
    let always_on_live = workers().any(|node| {
        node.state == NodeState::Live && node.availability == NodeAvailability::AlwaysOn
    });
    let mut reasons = Vec::new();
    let lost: Vec<String> = workers()
        .filter(|node| node.state == NodeState::Lost)
        .filter(|node| !always_on_live || node.availability == NodeAvailability::AlwaysOn)
        .map(|node| node.name.clone())
        .collect();
    // Idle with a live worker: a lost one is history (nothing waits on it).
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

// ---------------------------------------------------------------------------
// Supervisor

/// What the supervisor waits on its owner for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum AskCode {
    Permission,
    Question,
    EndStalled,
}

/// Why the supervisor is unreachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum UnreachableReason {
    /// No Bridge vouches for its engine now (agent_status.rs).
    NotWatched,
}

/// Why the supervisor does not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum NotStartedReason {
    /// This host runs no supervisor (`SPAWN_SUPERVISOR` unset).
    NotConfigured {},
    /// It is expected and has never had a session.
    NoSession {},
    /// Its session ended: how (`exited`, `killed`, `stopped`, `lost`,
    /// `never_started`) and when.
    Ended { how: String, at_ms: Option<i64> },
}

/// The supervisor's one state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum SupervisorState {
    Active {
        session_id: String,
        agent_id: String,
        host: String,
        last_seen_ms: Option<i64>,
        since_ms: Option<i64>,
        /// What its latest input asks of it (serve/labels.rs).
        task_label: Option<String>,
        /// What it runs now.
        summary: Option<String>,
    },
    Idle {
        session_id: String,
        agent_id: String,
        host: String,
        last_seen_ms: Option<i64>,
        since_ms: Option<i64>,
        summary: Option<String>,
    },
    NeedsHuman {
        session_id: String,
        agent_id: String,
        host: String,
        last_seen_ms: Option<i64>,
        since_ms: Option<i64>,
        reason_code: AskCode,
        /// The question it asked, in its own words, when they were kept
        /// (a question only); the page words `reason_code` otherwise.
        question: Option<String>,
        summary: Option<String>,
    },
    Unreachable {
        session_id: String,
        agent_id: String,
        host: String,
        last_seen_ms: Option<i64>,
        reason: UnreachableReason,
    },
    NotStarted {
        reason: NotStartedReason,
    },
}

/// Where a supervisor's note stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum NoteStanding {
    /// Of its newest `For the owner:` block.
    Current,
    /// Of an earlier turn: it restates what it still asks in its newest.
    Earlier,
    /// A review ask whose tasks have all ended.
    Settled,
}

/// A task a note names, with its state now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct NoteTask {
    pub(in crate::serve) id: i64,
    pub(in crate::serve) state: String,
}

/// One `For the owner:` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct SupervisorNote {
    pub(in crate::serve) text: String,
    pub(in crate::serve) at_ms: Option<i64>,
    pub(in crate::serve) standing: NoteStanding,
    pub(in crate::serve) tasks: Vec<NoteTask>,
}

/// `supervisor`.
#[derive(Debug, Serialize)]
pub(in crate::serve) struct SupervisorSummary {
    pub(in crate::serve) state: SupervisorState,
    /// The newest current notes written in the last [`NOTE_FRESH_MS`], at
    /// most [`NOTES_SHOWN`].
    pub(in crate::serve) latest_notes: Vec<SupervisorNote>,
    /// Every note, newest first.
    pub(in crate::serve) all_notes: Vec<SupervisorNote>,
    pub(in crate::serve) all_notes_count: usize,
}

/// A note is shown on Home while younger than this.
pub(in crate::serve) const NOTE_FRESH_MS: i64 = 6 * 3_600_000;

/// Most notes shown on Home.
pub(in crate::serve) const NOTES_SHOWN: usize = 2;

/// The supervisor's row: the live one when there are several.
fn supervisor_row(rows: &[Value]) -> Option<&Value> {
    rows.iter()
        .filter(|row| is_supervisor(row))
        .min_by_key(|row| liveness_rank(row))
}

/// The supervisor's question, in words: its `HUMAN:` line, else its reply's
/// last paragraph.
fn question_words(question: &Value) -> Option<String> {
    let human = question["human"]["text"].as_str().map(str::trim);
    if let Some(human) = human.filter(|line| !line.is_empty()) {
        return Some(human.to_string());
    }
    let reply = text(question, "text")?;
    reply
        .split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty())
        .last()
        .map(str::to_string)
}

fn ask_of(status: &Value, attention: Option<&Value>) -> (AskCode, Option<String>) {
    let ask = &status["ask"];
    match text(ask, "what") {
        Some("permission") => (AskCode::Permission, None),
        Some("end_stalled") => (AskCode::EndStalled, None),
        _ => {
            let asked = text(ask, "text")
                .map(str::trim)
                .filter(|words| !words.is_empty())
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
    let session_id = text(row, "session_id")
        .unwrap_or(SUPERVISOR_SESSION)
        .to_string();
    let agent_id = text(row, "agent_id").unwrap_or_default().to_string();
    let host = CONTROL_PLANE.to_string();
    let last_seen_ms = int(&row["activity"], "last_event_at_ms");
    let status = &row["status"];
    let since_ms = int(status, "since_ms");
    let label = text(row, "label").map(str::to_string);
    let summary = doing_line(&doing(row, None));
    match bucket(row) {
        Some(AgentLiveBucket::Running | AgentLiveBucket::Queued) => SupervisorState::Active {
            session_id,
            agent_id,
            host,
            last_seen_ms,
            since_ms,
            task_label: label,
            summary,
        },
        Some(AgentLiveBucket::Idle) => SupervisorState::Idle {
            session_id,
            agent_id,
            host,
            last_seen_ms,
            since_ms,
            summary: label,
        },
        Some(AgentLiveBucket::WaitingHuman) => {
            let (reason_code, question) = ask_of(status, attention);
            SupervisorState::NeedsHuman {
                session_id,
                agent_id,
                host,
                last_seen_ms,
                since_ms,
                reason_code,
                question,
                summary: label,
            }
        }
        Some(AgentLiveBucket::Unreachable) => SupervisorState::Unreachable {
            session_id,
            agent_id,
            host,
            last_seen_ms,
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

/// The supervisor's notes: its `For the owner:` lines (attention) and its
/// own open reminders (`spawn_follow_ups` for `session_supervisor`), each
/// reminder a current note naming its due instant, once (a reminder whose
/// words its notes already say is not repeated). A supervisor tracking work
/// across turns then reads as tracking it on Home, not as no notes.
fn notes(attention: Option<&Value>, follow_ups: &[OpenFollowUp]) -> Vec<SupervisorNote> {
    let mut notes: Vec<SupervisorNote> = attention
        .map(|view| items(&view["supervisor"], "for_owner").collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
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
        .filter(|follow_up| follow_up.session_id().as_str() == SUPERVISOR_SESSION)
    {
        let text = follow_up.note().as_str();
        if text.trim().is_empty() || notes.iter().any(|note| note.text == text) {
            continue;
        }
        notes.push(SupervisorNote {
            text: text.to_string(),
            at_ms: Some(follow_up.due_at().0),
            standing: NoteStanding::Current,
            tasks: Vec::new(),
        });
    }
    notes.sort_by_key(|note| std::cmp::Reverse(note.at_ms.unwrap_or(0)));
    notes
}

/// `supervisor`: its state from its fleet row (and the attention view's
/// question), and its notes.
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
        .filter(|note| note.standing == NoteStanding::Current)
        .filter(|note| note.at_ms.is_some_and(|at| now - at < NOTE_FRESH_MS))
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

/// The supervisor's reason, when it is expected and does not run.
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

// ---------------------------------------------------------------------------
// Always on

/// Which always-on agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum AlwaysOnRole {
    Supervisor,
    Resident,
}

/// Why an always-on agent does not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::serve) enum MissingReason {
    /// It has no session.
    NoSession,
    /// Its session ended.
    Ended,
    /// Recorded running, but no Bridge vouches for its engine.
    Unreachable,
}

/// What a resident is doing ([`Context::resident_state`]), tagged by
/// `kind` on the wire as Home's other closed states are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum ResidentState {
    /// It holds no open task and none of its missions' tasks is open.
    Idle {},
    /// It holds open task `task`.
    Working { task: i64 },
    /// Other workers hold these open tasks of the missions it is the
    /// resident of.
    Waiting { children: Vec<i64> },
    /// Placed here, and its terminal does not run.
    Down { reason: MissingReason },
}

/// One resident of `always_on`: where it runs and what it is doing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct AlwaysOnResident {
    pub(in crate::serve) name: String,
    /// Placed remotely ([`Placement::Remote`]): no terminal here.
    pub(in crate::serve) remote: bool,
    pub(in crate::serve) state: ResidentState,
}

/// An always-on agent expected to run that does not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct MissingAlwaysOn {
    /// Its session id, else its agent id.
    pub(in crate::serve) id: String,
    pub(in crate::serve) role: AlwaysOnRole,
    pub(in crate::serve) name: String,
    pub(in crate::serve) reason: MissingReason,
}

/// `always_on`: `running + missing.len() == expected`.
#[derive(Debug, Serialize)]
pub(in crate::serve) struct AlwaysOnSummary {
    pub(in crate::serve) running: usize,
    pub(in crate::serve) expected: usize,
    /// Automatic restarts of always-on agents in the last 24 h.
    pub(in crate::serve) restarts_24h: i64,
    pub(in crate::serve) missing: Vec<MissingAlwaysOn>,
    /// Every expected resident, by the board's order.
    pub(in crate::serve) residents: Vec<AlwaysOnResident>,
}

impl AlwaysOnSummary {
    /// The residents' reason, when some do not run (the supervisor's is
    /// its own, [`supervisor_reason`]).
    pub(in crate::serve) fn resident_reason(&self) -> Option<HealthReason> {
        let residents: Vec<String> = self
            .missing
            .iter()
            .filter(|missing| missing.role == AlwaysOnRole::Resident)
            .map(|missing| missing.name.clone())
            .collect();
        (!residents.is_empty()).then_some(HealthReason::ResidentMissing { residents })
    }
}

/// One always-on agent expected, and why it does not run, if it does not.
struct Expected {
    id: String,
    role: AlwaysOnRole,
    name: String,
    down: Option<MissingReason>,
}

/// Why an agent whose best row is `row` does not run: no row, an ended
/// one, or one no Bridge vouches for; none when it is live and watched.
fn missing_reason(row: Option<&Value>) -> Option<MissingReason> {
    match row.map(bucket) {
        None => Some(MissingReason::NoSession),
        Some(None) => Some(MissingReason::Ended),
        Some(Some(AgentLiveBucket::Unreachable)) => Some(MissingReason::Unreachable),
        Some(Some(_)) => None,
    }
}

/// `always_on`: the supervisor (when this host runs one, or a supervisor
/// session is on the board) and every approved resident, or one not retired
/// that has a session. The supervisor and a resident placed here run when
/// their best row is live and watched; a resident placed remotely
/// ([`Placement::Remote`]) runs where the dispatch puts its work, so it is
/// never missing for want of a terminal here (its state is read from its
/// missions' tasks).
pub(in crate::serve) fn always_on(
    rows: &[Value],
    context: &Context,
    supervised: bool,
    restarts_24h: i64,
) -> AlwaysOnSummary {
    let mut expected = Vec::new();
    let mut residents = Vec::new();
    let supervisor = supervisor_row(rows);
    if supervised || supervisor.is_some() {
        expected.push(Expected {
            id: supervisor
                .and_then(|row| text(row, "session_id"))
                .unwrap_or(SUPERVISOR_SESSION)
                .to_string(),
            role: AlwaysOnRole::Supervisor,
            name: "supervisor".to_string(),
            down: missing_reason(supervisor),
        });
    }
    for resident in &context.residents {
        let row = rows
            .iter()
            .filter(|row| {
                context
                    .resident_of(row)
                    .is_some_and(|found| std::ptr::eq(found, resident))
            })
            .min_by_key(|row| liveness_rank(row));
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
            ResidentState::Idle {}
            | ResidentState::Working { .. }
            | ResidentState::Waiting { .. } => None,
        };
        residents.push(AlwaysOnResident {
            name: resident.name.clone(),
            remote: placement == Placement::Remote,
            state,
        });
        expected.push(Expected {
            id,
            role: AlwaysOnRole::Resident,
            name: resident.name.clone(),
            down,
        });
    }
    let missing: Vec<MissingAlwaysOn> = expected
        .iter()
        .filter_map(|agent| {
            agent.down.map(|reason| MissingAlwaysOn {
                id: agent.id.clone(),
                role: agent.role,
                name: agent.name.clone(),
                reason,
            })
        })
        .collect();
    AlwaysOnSummary {
        running: expected.len() - missing.len(),
        expected: expected.len(),
        restarts_24h,
        missing,
        residents,
    }
}

// ---------------------------------------------------------------------------
// Agents

/// Who an agent is.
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

/// Where a remote work thread runs and what its job carries (#748), the
/// Home projection of the fleet row's `remote` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeRemote {
    pub(in crate::serve) job_id: Option<String>,
    /// `leased` (on a node) or `queued` (waiting for one).
    pub(in crate::serve) state: String,
    pub(in crate::serve) node: Option<String>,
    pub(in crate::serve) engine: Option<String>,
    pub(in crate::serve) model: Option<String>,
    pub(in crate::serve) task_id: Option<i64>,
    pub(in crate::serve) mission_id: Option<i64>,
    pub(in crate::serve) resident_name: Option<String>,
    pub(in crate::serve) since_ms: Option<i64>,
}

/// One agent that has not ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeAgentSummary {
    pub(in crate::serve) session_id: String,
    pub(in crate::serve) agent_id: String,
    pub(in crate::serve) role: AgentRole,
    pub(in crate::serve) bucket: AgentLiveBucket,
    /// Since when it is in its bucket.
    pub(in crate::serve) since_ms: Option<i64>,
    /// The open task it holds.
    pub(in crate::serve) task: Option<HomeTaskRef>,
    pub(in crate::serve) doing: Doing,
    /// What it is doing in a phrase (serve/labels.rs).
    pub(in crate::serve) label: Option<String>,
    /// The active remote job backing it, when it runs or queues on a node.
    pub(in crate::serve) remote: Option<HomeRemote>,
}

/// `agents`: `running + queued + idle + waiting_human + unreachable == total`.
#[derive(Debug, Serialize)]
pub(in crate::serve) struct AgentsSummary {
    pub(in crate::serve) running: usize,
    pub(in crate::serve) queued: usize,
    pub(in crate::serve) idle: usize,
    pub(in crate::serve) waiting_human: usize,
    pub(in crate::serve) unreachable: usize,
    pub(in crate::serve) total: usize,
    /// By bucket (running, queued, waiting, idle, unreachable), then the
    /// supervisor, the residents and the workers, then by task.
    pub(in crate::serve) items: Vec<HomeAgentSummary>,
}

impl AgentsSummary {
    /// The workers' reason, when some are unreachable (an always-on agent's
    /// is its own).
    pub(in crate::serve) fn unreachable_reason(&self) -> Option<HealthReason> {
        let count = self
            .items
            .iter()
            .filter(|agent| {
                agent.bucket == AgentLiveBucket::Unreachable && agent.role == AgentRole::Worker {}
            })
            .count();
        (count > 0).then_some(HealthReason::AgentsUnreachable { count })
    }
}

/// `agents`: every row with a live bucket, each in exactly one.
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
                .and_then(|remote| remote.resident_name.as_deref())
                .or_else(|| text(row, "resident_name"))
            {
                // The whole-board page can omit the mission naming this
                // resident; the remote job's join still names it (#748).
                AgentRole::Resident {
                    name: name.to_string(),
                }
            } else {
                AgentRole::Worker {}
            };
            let task = context.held_task(row).cloned().or_else(|| remote_task(row));
            Some(HomeAgentSummary {
                session_id: text(row, "session_id").unwrap_or_default().to_string(),
                agent_id: text(row, "agent_id").unwrap_or_default().to_string(),
                doing: doing(row, task.as_ref()),
                role,
                bucket,
                since_ms: int(&row["status"], "since_ms"),
                task,
                label: text(row, "label").map(str::to_string),
                remote,
            })
        })
        .collect();
    items.sort_by(|left, right| {
        let key = |agent: &HomeAgentSummary| {
            (
                agent.bucket,
                agent.role.rank(),
                agent
                    .task
                    .as_ref()
                    .map(|task| (task.mission_name.clone(), task.task_id)),
                agent.session_id.clone(),
            )
        };
        key(left).cmp(&key(right))
    });
    let count =
        |bucket: AgentLiveBucket| items.iter().filter(|agent| agent.bucket == bucket).count();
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

/// The row's `remote` block as Home's typed projection, when present.
fn home_remote(row: &Value) -> Option<HomeRemote> {
    let remote = row.get("remote")?;
    if !remote.is_object() {
        return None;
    }
    Some(HomeRemote {
        job_id: text(remote, "job_id").map(str::to_string),
        state: text(remote, "state").unwrap_or("leased").to_string(),
        node: text(remote, "node").map(str::to_string),
        engine: text(remote, "engine").map(str::to_string),
        model: text(remote, "model").map(str::to_string),
        task_id: int(remote, "task_id"),
        mission_id: int(remote, "mission_id"),
        resident_name: text(remote, "resident_name").map(str::to_string),
        since_ms: int(remote, "since_ms"),
    })
}
