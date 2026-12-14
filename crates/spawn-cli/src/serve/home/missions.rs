//! Home's missions summary from `/api/missions?summary=1`.

use serde::Serialize;
use serde_json::Value;
use spawn_core::task_recovery::{HandlerKind, RecoveryPhase, TaskRecoveryView};

use super::{MissionRef, int, items, str_opt, text};

pub(in crate::serve) const TODAY_MS: i64 = 86_400_000;
const SEND_BACK: [&str; 3] = ["rejected", "conflict", "incompatible"];

pub(in crate::serve) fn mission_name(mission: &Value) -> String {
    text(mission, "mission_name").map_or_else(
        || int(mission, "id").map_or_else(|| "Mission".to_string(), |id| format!("Mission {id}")),
        str::to_string,
    )
}

pub(in crate::serve) struct Task<'a> {
    raw: &'a Value,
    gated: bool,
    accept_gate: bool,
}

impl<'a> Task<'a> {
    pub(in crate::serve) fn new(raw: &'a Value, mission: &Value) -> Self {
        Self {
            raw,
            gated: text(mission, "gate").is_some(),
            accept_gate: text(mission, "accept") == Some("gate"),
        }
    }

    pub(in crate::serve) fn state(&self) -> &'a str {
        text(self.raw, "state").unwrap_or("unknown")
    }

    fn stages(&self) -> impl Iterator<Item = &'a Value> {
        items(self.raw, "stages")
    }

    pub(in crate::serve) fn is_open(&self) -> bool {
        match self.state() {
            "landed" | "cancelled" => false,
            "accepted" => self.gated,
            _ => true,
        }
    }

    fn is_completed(&self) -> bool {
        self.state() == "landed" || (!self.gated && self.state() == "accepted")
    }

    fn is_blocked(&self) -> bool {
        self.state() == "revise"
            || text(&self.raw["parked"], "pushed").is_some()
            || int(self.raw, "held_by").is_some()
    }

    pub(in crate::serve) fn state_label(&self) -> String {
        match self.state() {
            "reported" if self.gated && self.accept_gate => "gating",
            "reported" => "in review",
            "accepted" if self.gated => "gating",
            "revise" => "sent back",
            "cancelled" if self.stages().any(|s| text(s, "stage") == Some("aborted")) => {
                "aborted at budget"
            }
            "assigned" => "waiting for its worker",
            "delivered" => "in work",
            other => other,
        }
        .to_string()
    }

    pub(in crate::serve) fn latest_record(&self) -> Option<i64> {
        let own = int(self.raw, "updated_at_ms").or_else(|| int(self.raw, "created_at_ms"));
        self.stages()
            .filter_map(|stage| int(stage, "at_ms"))
            .chain(own)
            .max()
    }

    fn landed_at(&self) -> Option<i64> {
        if !self.is_completed() {
            return None;
        }
        let stages: Vec<&Value> = self.stages().collect();
        stages
            .iter()
            .rev()
            .find(|s| {
                let name = text(s, "stage");
                name == Some("landed")
                    || (name == Some("reviewed") && text(s, "verdict") == Some("accepted"))
            })
            .and_then(|s| int(s, "at_ms"))
            .or_else(|| self.latest_record())
    }

    fn send_backs(&self) -> impl Iterator<Item = (&'a str, i64)> {
        self.stages().filter_map(|s| {
            if !matches!(text(s, "stage")?, "gated" | "reviewed") {
                return None;
            }
            let verdict = text(s, "verdict")?;
            SEND_BACK
                .contains(&verdict)
                .then_some((verdict, int(s, "at_ms")?))
        })
    }

    fn conflicts(&self) -> usize {
        self.stages()
            .filter(|s| text(s, "stage") == Some("gated") && text(s, "verdict") == Some("conflict"))
            .count()
    }

    fn assigned(&self) -> (i64, i64) {
        (
            int(self.raw, "created_at_ms").unwrap_or(i64::MIN),
            int(self.raw, "id").unwrap_or(0),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct InFlightTask {
    pub(in crate::serve) task_id: Option<i64>,
    pub(in crate::serve) title: Option<String>,
    pub(in crate::serve) state_label: String,
    pub(in crate::serve) since_ms: Option<i64>,
    pub(in crate::serve) conflicts: usize,
    pub(in crate::serve) earlier_conflicts: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::serve) handler: Option<HandlerKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::serve) next_retry_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct Rejection {
    pub(in crate::serve) task_id: Option<i64>,
    pub(in crate::serve) verdict: String,
    pub(in crate::serve) reason: Option<String>,
    pub(in crate::serve) at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::serve) enum MissionStatus {
    Halted {
        reason: String,
        at_ms: Option<i64>,
        halt_event: Option<i64>,
        gone: Vec<String>,
    },
    Active {},
    Paused {
        reason: Option<String>,
    },
    Idle {},
}

impl MissionStatus {
    fn rank(&self) -> u8 {
        match self {
            Self::Halted { .. } => 0,
            Self::Active {} => 1,
            Self::Paused { .. } => 2,
            Self::Idle {} => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct HomeMissionProgress {
    pub(in crate::serve) id: Option<i64>,
    pub(in crate::serve) name: String,
    pub(in crate::serve) status: MissionStatus,
    pub(in crate::serve) total_tasks: usize,
    pub(in crate::serve) completed_tasks: usize,
    pub(in crate::serve) in_flight_tasks: usize,
    pub(in crate::serve) blocked_tasks: usize,
    pub(in crate::serve) completion_pct: Option<u8>,
    pub(in crate::serve) landed_today: usize,
    pub(in crate::serve) in_flight: Vec<InFlightTask>,
    pub(in crate::serve) last_rejection: Option<Rejection>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(in crate::serve) struct TaskTotals {
    pub(in crate::serve) total: usize,
    pub(in crate::serve) completed: usize,
    pub(in crate::serve) in_flight: usize,
    pub(in crate::serve) blocked: usize,
    pub(in crate::serve) landed_today: usize,
    pub(in crate::serve) completion_pct: Option<u8>,
}

#[derive(Debug, Default, Serialize)]
pub(in crate::serve) struct MissionsSummary {
    pub(in crate::serve) active: usize,
    pub(in crate::serve) halted: usize,
    pub(in crate::serve) paused: usize,
    pub(in crate::serve) idle: usize,
    pub(in crate::serve) completed: usize,
    pub(in crate::serve) total: usize,
    pub(in crate::serve) tasks: TaskTotals,
    pub(in crate::serve) items: Vec<HomeMissionProgress>,
}

impl MissionsSummary {
    pub(in crate::serve) fn halted_refs(&self) -> Option<Vec<MissionRef>> {
        let halted: Vec<MissionRef> = self
            .items
            .iter()
            .filter(|m| matches!(m.status, MissionStatus::Halted { .. }))
            .map(|m| MissionRef {
                id: m.id.unwrap_or(0),
                name: m.name.clone(),
            })
            .collect();
        (!halted.is_empty()).then_some(halted)
    }
}

fn percent(part: usize, whole: usize) -> Option<u8> {
    if whole == 0 {
        return None;
    }
    let pct = (part.saturating_mul(200) + whole) / whole.saturating_mul(2);
    u8::try_from(pct.min(100)).ok()
}

pub(in crate::serve) fn is_active_mission(mission: &Value) -> bool {
    text(mission, "halted").is_some()
        || matches!(text(mission, "state"), None | Some("active" | "open"))
}

fn status(mission: &Value, in_flight: usize) -> MissionStatus {
    if let Some(reason) = text(mission, "halted") {
        let halt = &mission["halt"];
        return MissionStatus::Halted {
            reason: reason.to_string(),
            at_ms: int(halt, "at_ms"),
            halt_event: int(halt, "event"),
            gone: items(halt, "gone")
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        };
    }
    if int(&mission["paused"], "event_id").is_some() {
        return MissionStatus::Paused {
            reason: str_opt(&mission["paused"], "reason"),
        };
    }
    if in_flight > 0 {
        MissionStatus::Active {}
    } else {
        MissionStatus::Idle {}
    }
}

fn progress(mission: &Value, since: i64) -> (HomeMissionProgress, i64) {
    let tasks: Vec<(Task, &Value)> = items(mission, "tasks")
        .map(|raw| (Task::new(raw, mission), raw))
        .collect();
    let countable: Vec<&Task> = tasks
        .iter()
        .map(|(t, _)| t)
        .filter(|t| t.state() != "cancelled")
        .collect();
    let completed = countable.iter().filter(|t| t.is_completed()).count();
    let blocked = countable.iter().filter(|t| t.is_blocked()).count();
    let mut in_flight: Vec<InFlightTask> = tasks
        .iter()
        .filter(|(t, _)| t.is_open())
        .map(|(task, raw)| {
            let recovery = raw
                .get("recovery")
                .and_then(|v| serde_json::from_value::<TaskRecoveryView>(v.clone()).ok());
            let next_retry_at_ms = recovery.as_ref().and_then(|r| match r.phase {
                RecoveryPhase::ScheduledRetry {
                    next_retry_at_ms, ..
                } => Some(next_retry_at_ms),
                _ => None,
            });
            InFlightTask {
                task_id: int(raw, "id"),
                title: str_opt(raw, "task_title"),
                state_label: task.state_label(),
                since_ms: task.latest_record(),
                conflicts: task.conflicts(),
                earlier_conflicts: earlier_conflicts(task, raw, &tasks),
                handler: recovery.map(|r| r.handler),
                next_retry_at_ms,
            }
        })
        .collect();
    in_flight.sort_by_key(|task| task.task_id.unwrap_or(0));
    let mut moved = int(mission, "updated_at_ms").unwrap_or(0);
    let mut landed_today = 0;
    let mut last_rejection: Option<Rejection> = None;
    for (task, raw) in &tasks {
        if task.landed_at().is_some_and(|at| at >= since) {
            landed_today += 1;
        }
        moved = moved.max(task.latest_record().unwrap_or(0));
        for (verdict, at_ms) in task.send_backs() {
            if at_ms < since || last_rejection.as_ref().is_some_and(|k| k.at_ms >= at_ms) {
                continue;
            }
            let gate = &raw["last_gate"];
            last_rejection = Some(Rejection {
                task_id: int(raw, "id"),
                verdict: verdict.to_string(),
                reason: (text(gate, "verdict") == Some(verdict))
                    .then(|| str_opt(gate, "reason"))
                    .flatten(),
                at_ms,
            });
        }
    }
    let row = HomeMissionProgress {
        id: int(mission, "id"),
        name: mission_name(mission),
        status: status(mission, in_flight.len()),
        total_tasks: countable.len(),
        completed_tasks: completed,
        in_flight_tasks: in_flight.len(),
        blocked_tasks: blocked,
        completion_pct: percent(completed, countable.len()),
        landed_today,
        in_flight,
        last_rejection,
    };
    (row, moved)
}

fn earlier_conflicts(task: &Task, raw: &Value, tasks: &[(Task, &Value)]) -> usize {
    let Some(objective) = int(raw, "objective") else {
        return 0;
    };
    tasks
        .iter()
        .filter(|(other, other_raw)| {
            !std::ptr::eq(*other_raw, raw)
                && int(other_raw, "objective") == Some(objective)
                && other.assigned() < task.assigned()
        })
        .map(|(other, _)| other.conflicts())
        .sum()
}

pub(in crate::serve) fn missions(board: Option<&Value>, now: i64) -> MissionsSummary {
    let Some(board) = board else {
        return MissionsSummary::default();
    };
    let since = now - TODAY_MS;
    let mut summary = MissionsSummary::default();
    let mut rows: Vec<(HomeMissionProgress, i64)> = Vec::new();
    for mission in items(board, "missions") {
        summary.total += 1;
        if !is_active_mission(mission) {
            summary.completed += 1;
            continue;
        }
        rows.push(progress(mission, since));
    }
    rows.sort_by_key(|(row, moved)| (row.status.rank(), std::cmp::Reverse(*moved)));
    for (row, _) in &rows {
        match row.status {
            MissionStatus::Halted { .. } => summary.halted += 1,
            MissionStatus::Active {} => summary.active += 1,
            MissionStatus::Paused { .. } => summary.paused += 1,
            MissionStatus::Idle {} => summary.idle += 1,
        }
        let totals = &mut summary.tasks;
        totals.total += row.total_tasks;
        totals.completed += row.completed_tasks;
        totals.in_flight += row.in_flight_tasks;
        totals.blocked += row.blocked_tasks;
        totals.landed_today += row.landed_today;
    }
    summary.tasks.completion_pct = percent(summary.tasks.completed, summary.tasks.total);
    summary.items = rows.into_iter().map(|(row, _)| row).collect();
    summary
}
