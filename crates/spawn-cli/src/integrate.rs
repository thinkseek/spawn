//! `spawn integrate`: single landing path — holds, owner landings, budget enforcement,
//! gate judging (local and remote-primary), compare-and-swap main advancement, and warm-up.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::Error as _;
use serde_json::{Value, json};
use spawn_cas::{Digest, GitOid};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::CommandQueue;
use spawn_core::verified::mission_halt_fence::{
    SpawnMissionHaltFenceAutoResumeVerdict as AutoResumeVerdict,
    SpawnMissionHaltFenceSettlementKind as SettlementKind,
    spawn_mission_halt_fence_auto_resume_allowed, spawn_mission_halt_fence_halt_strike_increments,
    spawn_mission_halt_fence_saturating_elapsed_ms, spawn_mission_halt_fence_settlement_strikes,
};
use spawn_host::d6_workspace::D6Workspace;
use spawn_host::{LocalWorkspaceStore, RefLedger};
use spawn_postgres::{ActivityEvent, PostgresStore};

use crate::commit_now::{CommitNow, commit_now};
use crate::config::{loop_interval, workspace_root};
use crate::gate::{self, GateFailure, RoomFailure};
use crate::{Flags, env_or, open_store};
use crate::{main_merge, objectives, objectives::frontier::MapReader, sources};
use sources::{StrErr as _, lock_unpoison};

mod failure_digest;
#[rustfmt::skip]
mod gate_pregate_scheduler_verified;
mod host;
mod inputs;
pub(crate) mod judging;
mod landing;
pub(crate) mod owner;
mod pregate;
mod reads;
pub(crate) mod remote;
mod retained;
mod upstream;
mod verdicts;
mod warm;

pub(crate) use remote::{is_result_name, publish_context_pack};
#[cfg(test)]
pub(crate) const REMOTE_SPOOL_LOCK: &str = remote::SPOOL_LOCK;

use gate_pregate_scheduler_verified::SpawnGatePregateSchedulerPregateVerdict as PregateVerdict;
use landing::{
    LANDING_IDENTITY, LandError, Landing, Reading, TITLE_CHARS, cut, land, landing_candidate,
    landing_elsewhere, main_moved, materialize_candidate, merged_tree, read_main, short_commit,
    solved_on_base, stale_on_main_move, unlandable,
};
pub(crate) use landing::{SOLVED_ON_BASE, commit_landing, landing_message, resync_source_main};

#[cfg(test)]
use verdicts::{CANNOT_JUDGE, before_the_candidate, cannot_judge_cause};
use verdicts::{
    LOAD_SENSITIVE, Rejection, aborted, base_disagrees_fields, base_only_fault,
    cannot_judge_fields, capped_host_fault, gate_host_fault_fields, host_fault_fields,
    load_sensitive_parked_fields, main_red_fields, markers_note, on_the_head, over_budget,
    red_as_host_fault, red_believed, rejected_fields, rejection, short_of_room,
};

pub(crate) const HALT_AFTER: u32 = 3;
const ROOM_BACKOFF: Duration = Duration::from_mins(5);
const ROOM_BACKOFF_MAX: Duration = Duration::from_mins(40);
const ROOM_ESCALATE_AFTER: Duration = Duration::from_hours(2);
const HOST_FAULT_BACKOFF: Duration = Duration::from_mins(5);
const HOST_FAULT_BACKOFF_MAX: Duration = Duration::from_hours(1);
const HOST_FAULT_ESCALATE_AT: u32 = 2;
const BASE_DISAGREES_ALERT_AT: u32 = 3;
const TEST_DATABASE_LOG: &str = "SPAWN_TEST_DATABASE_LOG";
const BUDGET_GAP: Duration = Duration::from_mins(5);
const PROGRESS: [&str; 6] = [
    "tool.started",
    "tool.completed",
    "tool.failed",
    "job.started",
    "job.ended",
    "turn.stopped",
];
const MAX_PATCH_BYTES: usize = 64 << 20;
const MIN_PATCH_BYTES: usize = 1 << 20;
const PATCH_BYTES_CEILING: usize = 256 << 20;
const NOTE_LOG_CHARS: usize = 4000;
const PUSH_WAIT: Duration = Duration::from_secs(12);
const PUSH_POLL: Duration = Duration::from_millis(500);
const PRINCIPAL: &str = "spawn-integrate";
pub(crate) const USAGE: &str =
    "usage: spawn integrate [--once | --drain] [--root <dir>] [--gates <n>]";
pub(crate) const DEFAULT_GATES: usize = 1;
pub(crate) const PER_GATE_SERVER: &str = "SPAWN_TEST_DATABASE_PER_GATE";
pub(crate) const GATE_NO_DB: &str = "SPAWN_GATE_NO_DB";
pub(crate) const MAX_GATES: usize = 64;
const GATE_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;
const ABORT_BACKOFF_DEFAULT_SECS: [u64; 3] = [15, 60, 180];
pub(crate) const SCENARIO_OWNERS: &str = "scenario-owners";

pub(super) use sources::{git_has_commit, git_in, git_is_ancestor};

pub(super) fn push_lease(
    mirror: &str,
    source: &str,
    branch: &str,
    old: &str,
    new: &str,
) -> Result<String, String> {
    crate::sources::reject_local_push_hooks(source)?;
    git_in(
        mirror,
        &[
            "push",
            "--quiet",
            &format!("--force-with-lease={branch}:{old}"),
            "--",
            source,
            &format!("{new}:{branch}"),
        ],
    )
}

pub(super) fn extend_json(dst: &mut Value, extra: &Value) {
    if let (Some(target), Some(extra)) = (dst.as_object_mut(), extra.as_object()) {
        target.extend(extra.clone());
    }
}

pub(super) fn git_merge_tree(dir: &str, main: &str, other: &str) -> Result<Option<String>, String> {
    let output = sources::controller_git()
        .args([
            "--git-dir",
            dir,
            &format!("--attr-source={main}"),
            "merge-tree",
            "--write-tree",
            main,
            other,
        ])
        .output()
        .ctx("run git merge-tree")?;
    merged_tree(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

pub(super) fn gate_failure_log(failure: &GateFailure) -> Option<&str> {
    match failure {
        GateFailure::Aborted { log, .. }
        | GateFailure::NoRoom { log, .. }
        | GateFailure::HostFault { log, .. }
        | GateFailure::MemoryLimit { log, .. }
        | GateFailure::ValidatorDefect { log, .. }
        | GateFailure::MainRed { log, .. }
        | GateFailure::CannotJudge { log, .. }
        | GateFailure::BaseDisagrees { log, .. } => Some(log),
        GateFailure::Timeout
        | GateFailure::Reaped
        | GateFailure::Failed(_)
        | GateFailure::Parameter(_) => None,
    }
}

fn parse_pos_u64(text: Option<&str>, default: u64) -> u64 {
    text.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

pub(super) fn deadline_after(from: Instant, wait: Duration) -> Instant {
    const CAP: Duration = Duration::from_hours(1);
    from.checked_add(wait)
        .or_else(|| from.checked_add(CAP))
        .unwrap_or(from)
}

fn env_secs_ms(var: &str, default_secs: u64) -> i64 {
    let secs = crate::config::env_value(var)
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(default_secs);
    i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000)
}

/// Auto-undegrade cooled-off nodes, returning `(name, reason)` for each recovered node.
pub(crate) fn auto_undegrade_nodes(store: &PostgresStore) -> Result<Vec<(String, String)>, String> {
    let value = store
        .node_auto_undegrade(env_secs_ms("SPAWN_NODE_DEGRADED_COOLDOWN_SECS", 15 * 60))
        .map_err(|e| e.to_string())?;
    Ok(value
        .get("recovered")
        .and_then(Value::as_array)
        .map(|nodes| {
            nodes
                .iter()
                .map(|node| {
                    (
                        node.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("?")
                            .to_string(),
                        node.get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("?")
                            .to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default())
}

fn gate_wall_clock() -> Duration {
    Duration::from_mins(parse_pos_u64(
        crate::config::env_value("SPAWN_GATE_WALL_CLOCK_MINUTES").as_deref(),
        120,
    ))
}

pub(crate) fn budget_gap(text: Option<&str>) -> Duration {
    Duration::from_secs(parse_pos_u64(text, BUDGET_GAP.as_secs()))
}

pub(crate) fn active_ms(
    delivered_at_ms: i64,
    now_ms: i64,
    events: &[ActivityEvent],
    gap_ms: i64,
    mut fleet_alive: impl FnMut(i64, i64) -> Result<i64, String>,
) -> Result<i64, String> {
    let capped = |from: i64, to: i64| (to - from).clamp(0, gap_ms);
    let (Some(first), Some(last)) = (events.first(), events.last()) else {
        return Ok(capped(delivered_at_ms, now_ms));
    };
    let mut covered = vec![0i64; events.len()];
    let mut open: HashMap<&str, usize> = HashMap::new();
    for (index, event) in events.iter().enumerate() {
        let Some(key) = event.key.as_deref() else {
            continue;
        };
        match event.name.as_str() {
            "tool.started" | "job.started" => {
                open.insert(key, index);
            }
            "tool.completed" | "tool.failed" | "job.ended" => {
                if let Some(start) = open.remove(key) {
                    covered[start] += 1;
                    covered[index] -= 1;
                }
            }
            _ => {}
        }
    }
    let progress = |e: &ActivityEvent| PROGRESS.contains(&e.name.as_str());
    let mut total = if progress(first) {
        capped(delivered_at_ms, first.at_ms)
    } else {
        0
    } + capped(last.at_ms, now_ms);
    let mut inside = 0;
    for (index, pair) in events.windows(2).enumerate() {
        inside += covered[index];
        let gap = (pair[1].at_ms - pair[0].at_ms).max(0);
        total += if inside > 0 && gap > gap_ms {
            fleet_alive(pair[0].id, pair[1].id)?.clamp(gap_ms, gap)
        } else if inside > 0 || progress(&pair[1]) {
            gap.min(gap_ms)
        } else {
            0
        };
    }
    Ok(total)
}

fn patch_bytes(text: Option<&str>) -> usize {
    text.and_then(|t| t.trim().parse::<usize>().ok())
        .map_or(MAX_PATCH_BYTES, |b| {
            b.clamp(MIN_PATCH_BYTES, PATCH_BYTES_CEILING)
        })
}

fn max_patch_bytes() -> usize {
    patch_bytes(crate::config::env_value("SPAWN_MAX_PATCH_BYTES").as_deref())
}

fn patch_bytes_words(bytes: usize) -> String {
    if bytes.is_multiple_of(1 << 20) {
        format!("{} MiB", bytes >> 20)
    } else {
        format!("{bytes} bytes")
    }
}

#[cfg(test)]
pub(crate) fn gate_slots(
    flag: Option<String>,
    env: Option<String>,
    per_gate: Option<&str>,
) -> Result<usize, String> {
    gate_slots_with(flag, env, per_gate, None, false)
}

pub(crate) fn gate_slots_with(
    flag: Option<String>,
    env: Option<String>,
    per_gate: Option<&str>,
    no_db: Option<&str>,
    remote_required: bool,
) -> Result<usize, String> {
    let Some((name, text)) = flag
        .map(|t| ("--gates", t))
        .or_else(|| env.map(|t| ("SPAWN_INTEGRATE_GATES", t)))
    else {
        return Ok(DEFAULT_GATES);
    };
    let concurrent_safe = remote_required
        || per_gate.map(str::trim) == Some("1")
        || no_db.map(str::trim) == Some("1");
    match text.trim().parse::<usize>() {
        Ok(1) => Ok(1),
        Ok(slots) if (2..=MAX_GATES).contains(&slots) => {
            if concurrent_safe {
                Ok(slots)
            } else {
                Err(format!(
                    "{name}={slots}: more than one gate at once is unsafe while the gates share \
                     one test database server (its gate login is a superuser); set \
                     {PER_GATE_SERVER}=1 only once each gate has a server of its own, or \
                     {GATE_NO_DB}=1 when gates need no test database"
                ))
            }
        }
        _ => Err(format!(
            "{name} is a whole number from 1 to {MAX_GATES}, not '{text}'"
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MissionState {
    #[default]
    Open,
    Active,
    Done,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcceptPolicy {
    Review,
    Gate,
}

impl AcceptPolicy {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "review" => Ok(Self::Review),
            "gate" => Ok(Self::Gate),
            other => Err(format!(
                "invalid mission accept policy {other:?}: expected \"review\" or \"gate\""
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoomRun {
    Idle,
    Active {
        task: i64,
        since_ms: i64,
        last_ms: i64,
        waits: NonZeroU32,
        escalated: bool,
    },
}

impl RoomRun {
    fn try_from_fields(
        task: Option<i64>,
        since_ms: Option<i64>,
        last_ms: Option<i64>,
        waits: u32,
        escalated: bool,
    ) -> Result<Self, String> {
        match (task, since_ms, last_ms, NonZeroU32::new(waits), escalated) {
            (None, None, None, None, false) => Ok(Self::Idle),
            (Some(task), Some(since_ms), Some(last_ms), Some(waits), escalated) => {
                Ok(Self::Active {
                    task,
                    since_ms,
                    last_ms,
                    waits,
                    escalated,
                })
            }
            _ => Err(format!(
                "inconsistent gate room run fields: task={task:?}, since_ms={since_ms:?}, \
                 last_ms={last_ms:?}, waits={waits}, escalated={escalated}"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostFaultRun {
    Idle,
    Active {
        faults: NonZeroU32,
        task: i64,
        due_ms: Option<i64>,
        base_disagrees: u32,
    },
}

impl HostFaultRun {
    fn try_from_fields(
        faults: u32,
        task: Option<i64>,
        due_ms: Option<i64>,
        base_disagrees: u32,
    ) -> Result<Self, String> {
        if base_disagrees > faults {
            return Err(format!(
                "invalid host fault run: gate_base_disagrees ({base_disagrees}) > \
                 gate_host_faults ({faults})"
            ));
        }
        match (NonZeroU32::new(faults), task, due_ms) {
            (None, None, None) => Ok(Self::Idle),
            (Some(faults), Some(task), due_ms) => Ok(Self::Active {
                faults,
                task,
                due_ms,
                base_disagrees,
            }),
            _ => Err(format!(
                "inconsistent host fault run fields: faults={faults}, task={task:?}, \
                 due_ms={due_ms:?}, base_disagrees={base_disagrees}"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RejectionRun {
    Idle,
    SingleObjective { count: NonZeroU32, objective: u32 },
    MixedOrUnscoped { count: NonZeroU32 },
}

impl RejectionRun {
    fn try_from_fields(rejections: u32, objective: Option<u32>) -> Result<Self, String> {
        match (NonZeroU32::new(rejections), objective) {
            (None, None) => Ok(Self::Idle),
            (None, Some(obj)) => Err(format!(
                "inconsistent rejection run: gate_rejection_objective ({obj}) set with \
                 gate_rejections == 0"
            )),
            (Some(count), Some(objective)) => Ok(Self::SingleObjective { count, objective }),
            (Some(count), None) => Ok(Self::MixedOrUnscoped { count }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScenarioFloor<'a> {
    Unset,
    Set {
        count: NonZeroU32,
        names: Option<&'a [String]>,
    },
}

impl<'a> ScenarioFloor<'a> {
    fn try_from_fields(floor: u32, names: Option<&'a [String]>) -> Result<Self, String> {
        match (NonZeroU32::new(floor), names) {
            (None, None) => Ok(Self::Unset),
            (None, Some(_)) => Err(
                "inconsistent scenario floor: scenario_names present when scenario_floor == 0"
                    .to_string(),
            ),
            (Some(count), names) => Ok(Self::Set { count, names }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LoadSensitiveState<'a> {
    Clear,
    Observed {
        pushed: &'a str,
        scenarios: &'a [String],
    },
    Parked {
        pushed: &'a str,
        scenarios: &'a [String],
    },
}

impl<'a> LoadSensitiveState<'a> {
    fn try_from_fields(
        pushed: Option<&'a str>,
        scenarios: Option<&'a [String]>,
        parked: Option<&'a str>,
    ) -> Result<Self, String> {
        match (pushed, scenarios, parked) {
            (None, None, None) => Ok(Self::Clear),
            (Some(pushed), sc, None) => Ok(Self::Observed {
                pushed,
                scenarios: sc.unwrap_or(&[]),
            }),
            (Some(pushed), sc, Some(parked)) if pushed == parked => Ok(Self::Parked {
                pushed: parked,
                scenarios: sc.unwrap_or(&[]),
            }),
            (Some(p), _, Some(pk)) => Err(format!(
                "inconsistent load-sensitive state: gate_parked_pushed ({pk:?}) != \
                 gate_load_sensitive_pushed ({p:?})"
            )),
            (None, sc, pk) => Err(format!(
                "inconsistent load-sensitive state: gate_load_sensitive_pushed is None with \
                 scenarios_present={}, parked={pk:?}",
                sc.is_some()
            )),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(remote = "Self")]
pub(crate) struct Mission {
    pub(crate) id: i64,
    #[serde(default)]
    pub(crate) state: MissionState,
    pub(crate) gate: String,
    pub(crate) accept: String,
    #[serde(default)]
    pub(crate) budget: Option<Value>,
    #[serde(default)]
    pub(crate) baseline: Option<String>,
    #[serde(default)]
    pub(crate) halted: Option<String>,
    #[serde(default)]
    pub(crate) halt_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) paused: bool,
    #[serde(default)]
    pub(crate) scenario_floor: u32,
    #[serde(default)]
    pub(crate) scenario_names: Option<Vec<String>>,
    #[serde(skip)]
    pub(crate) scenarios_now: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) gate_rejections: u32,
    #[serde(default)]
    pub(crate) gate_rejection_objective: Option<u32>,
    #[serde(default)]
    pub(crate) gate_aborts: u32,
    #[serde(default)]
    pub(crate) gate_abort_due_ms: Option<i64>,
    #[serde(default)]
    pub(crate) auto_resume_count: u32,
    #[serde(default)]
    pub(crate) last_auto_resume_ms: Option<i64>,
    #[serde(default)]
    pub(crate) gate_room_task: Option<i64>,
    #[serde(default)]
    pub(crate) gate_room_since_ms: Option<i64>,
    #[serde(default)]
    pub(crate) gate_room_last_ms: Option<i64>,
    #[serde(default)]
    pub(crate) gate_room_waits: u32,
    #[serde(default)]
    pub(crate) gate_room_escalated: bool,
    #[serde(default)]
    pub(crate) red: Option<Red>,
    #[serde(default)]
    pub(crate) now_ms: Option<i64>,
    #[serde(default)]
    pub(crate) gate_host_faults: u32,
    #[serde(default)]
    pub(crate) gate_host_task: Option<i64>,
    #[serde(default)]
    pub(crate) gate_host_due_ms: Option<i64>,
    #[serde(default)]
    pub(crate) gate_base_disagrees: u32,
    #[serde(default)]
    pub(crate) objectives: Option<Value>,
    #[serde(default)]
    pub(crate) node_labels: Vec<String>,
    #[serde(default)]
    pub(crate) configured_ms: Option<i64>,
    #[serde(default)]
    pub(crate) source: Option<String>,
    #[serde(default)]
    pub(crate) hold: Option<i64>,
    #[serde(default)]
    pub(crate) tasks: Vec<Task>,
}

impl<'de> Deserialize<'de> for Mission {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mission = Self::deserialize(deserializer)?;
        mission.validate_wire().map_err(D::Error::custom)?;
        Ok(mission)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(remote = "Self")]
pub(crate) struct Red {
    pub(crate) main: String,
    pub(crate) scenario: String,
    pub(crate) since_ms: i64,
    pub(crate) latest_ms: i64,
    #[serde(default)]
    pub(crate) probed_ms: Option<i64>,
    #[serde(default)]
    pub(crate) probed_candidates: Vec<String>,
}

impl<'de> Deserialize<'de> for Red {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let red = Self::deserialize(deserializer)?;
        if red.main.trim().is_empty() {
            return Err(D::Error::custom("red.main must not be empty"));
        }
        if red.scenario.trim().is_empty() {
            return Err(D::Error::custom("red.scenario must not be empty"));
        }
        Ok(red)
    }
}

#[derive(Debug, Deserialize)]
struct SourceRedEpisode {
    scenario: String,
    main: String,
    #[serde(default)]
    since_ms: i64,
    #[serde(default)]
    red_ms: i64,
}

fn base_check_target_for_judging(
    store: &PostgresStore,
    mission: &Mission,
    source: &str,
    main: &str,
    scenarios: &Path,
    probe: bool,
) -> Option<String> {
    if probe || mission.red.is_some() {
        return mission.red.as_ref().map(|r| r.scenario.clone());
    }
    let reds_value = match store.source_reds_for_source(source) {
        Ok(v) => v,
        Err(error) => {
            eprintln!(
                "integrate: mission {}: read source reds for {source} base check: {error}",
                mission.id
            );
            return None;
        }
    };
    let mut episodes: Vec<SourceRedEpisode> = match serde_json::from_value(reds_value) {
        Ok(eps) => eps,
        Err(error) => {
            eprintln!(
                "integrate: mission {}: parse source reds for {source} base check: {error}",
                mission.id
            );
            return None;
        }
    };
    episodes.retain(|ep| {
        ep.main != main
            && gate::is_check_name(&ep.scenario)
            && scenarios.join(&ep.scenario).is_file()
    });
    episodes.sort_by(|a, b| {
        (
            std::cmp::Reverse(a.red_ms),
            std::cmp::Reverse(a.since_ms),
            a.scenario.as_str(),
        )
            .cmp(&(
                std::cmp::Reverse(b.red_ms),
                std::cmp::Reverse(b.since_ms),
                b.scenario.as_str(),
            ))
    });
    episodes.into_iter().next().map(|ep| ep.scenario)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(remote = "Self")]
pub(crate) struct Task {
    pub(crate) id: i64,
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    pub(crate) state: TaskState,
    #[serde(default)]
    pub(crate) base: Option<String>,
    #[serde(default)]
    pub(crate) candidate: Option<String>,
    #[serde(default)]
    pub(crate) scenario: Option<String>,
    #[serde(default)]
    pub(crate) delivered_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) objective: Option<u32>,
    #[serde(default)]
    pub(crate) revisions: i32,
    #[serde(default)]
    pub(crate) brief: String,
    #[serde(default)]
    pub(crate) report: Option<String>,
    #[serde(default)]
    pub(crate) updated_at_ms: i64,
    #[serde(default)]
    pub(crate) held_by: Option<i64>,
    #[serde(default)]
    pub(crate) continues: Option<i64>,
    #[serde(default)]
    pub(crate) gate_load_sensitive_pushed: Option<String>,
    #[serde(default)]
    pub(crate) gate_load_sensitive_scenarios: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) gate_parked_pushed: Option<String>,
    #[serde(default)]
    pub(crate) unsealed: bool,
}

impl<'de> Deserialize<'de> for Task {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let task = Self::deserialize(deserializer)?;
        task.load_sensitive_state().map_err(D::Error::custom)?;
        Ok(task)
    }
}

impl Task {
    fn load_sensitive_state(&self) -> Result<LoadSensitiveState<'_>, String> {
        LoadSensitiveState::try_from_fields(
            self.gate_load_sensitive_pushed.as_deref(),
            self.gate_load_sensitive_scenarios.as_deref(),
            self.gate_parked_pushed.as_deref(),
        )
    }

    pub(crate) fn is_main_green_repair(&self) -> bool {
        self.agent_id.contains("main_green")
            || self.brief.trim_start().starts_with("# Make main green")
            || self.brief.trim_start().starts_with("Make main green")
    }

    fn is_parked(&self) -> bool {
        matches!(
            self.load_sensitive_state(),
            Ok(LoadSensitiveState::Parked { .. })
        )
    }
}

impl Mission {
    fn accept_policy(&self) -> Result<AcceptPolicy, String> {
        AcceptPolicy::parse(&self.accept)
    }

    fn room_run(&self) -> Result<RoomRun, String> {
        RoomRun::try_from_fields(
            self.gate_room_task,
            self.gate_room_since_ms,
            self.gate_room_last_ms,
            self.gate_room_waits,
            self.gate_room_escalated,
        )
    }

    fn host_fault_run(&self) -> Result<HostFaultRun, String> {
        HostFaultRun::try_from_fields(
            self.gate_host_faults,
            self.gate_host_task,
            self.gate_host_due_ms,
            self.gate_base_disagrees,
        )
    }

    fn rejection_run(&self) -> Result<RejectionRun, String> {
        RejectionRun::try_from_fields(self.gate_rejections, self.gate_rejection_objective)
    }

    fn scenario_floor_state(&self) -> Result<ScenarioFloor<'_>, String> {
        ScenarioFloor::try_from_fields(self.scenario_floor, self.scenario_names.as_deref())
    }

    fn validate_wire(&self) -> Result<(), String> {
        self.accept_policy()?;
        self.room_run()?;
        self.rejection_run()?;
        self.scenario_floor_state()?;
        if self.gate_base_disagrees > self.gate_host_faults {
            return Err(format!(
                "invalid host fault run: gate_base_disagrees ({}) > gate_host_faults ({})",
                self.gate_base_disagrees, self.gate_host_faults
            ));
        }
        if self.gate_host_due_ms.is_some() && self.gate_host_task.is_none() {
            return Err(
                "inconsistent host fault run: gate_host_due_ms set without gate_host_task"
                    .to_string(),
            );
        }
        if self.source.is_none() && (self.hold.is_some() || self.red.is_some()) {
            return Err(
                "inconsistent source state: hold/red present without mission source".to_string(),
            );
        }
        Ok(())
    }

    fn validate_store_row(&self) -> Result<(), String> {
        self.validate_wire()?;
        if self.now_ms.is_none() {
            return Err("missing now_ms from gated_missions query".to_string());
        }
        self.host_fault_run()?;
        for task in &self.tasks {
            task.load_sensitive_state()
                .ctx(format_args!("task {}", task.id))?;
        }
        Ok(())
    }

    fn can_judge(&self, task: &Task) -> bool {
        !task.unsealed
            && (task.state == TaskState::Accepted
                || (self.accept == "gate" && task.state == TaskState::Reported))
    }

    fn ready_tasks(&self) -> impl Iterator<Item = &Task> {
        self.tasks
            .iter()
            .filter(|t| !t.is_parked() && self.can_judge(t))
    }

    fn ready_in_fairness_order_with_priorities(
        &self,
        task_bands: &HashMap<i64, spawn_core::feature_priority::PriorityBand>,
    ) -> Vec<&Task> {
        let mut ready: Vec<&Task> = self.ready_tasks().collect();
        let red_active = self.red.is_some();
        let now_ms = self.now_ms;
        ready.sort_by_key(|t| {
            let repair = u8::from(!(red_active && t.is_main_green_repair()));
            let wait_ms = now_ms.map_or(0, |now| now.saturating_sub(t.updated_at_ms).max(0));
            let band = task_bands
                .get(&t.id)
                .copied()
                .unwrap_or(spawn_core::feature_priority::PriorityBand::P2)
                .aged(wait_ms)
                .queue_rank();
            (repair, band, t.updated_at_ms, t.id)
        });
        ready
    }

    #[cfg(test)]
    fn ready(&self) -> Option<&Task> {
        self.ready_tasks().next()
    }

    fn parked(&self) -> impl Iterator<Item = &Task> {
        self.tasks
            .iter()
            .filter(|t| t.is_parked() && self.can_judge(t))
    }

    fn landing(&self) -> Option<&Task> {
        self.tasks.iter().find(|t| t.state == TaskState::Landing)
    }

    fn in_flight(&self) -> Option<&Task> {
        self.tasks.iter().find(|t| {
            t.state == TaskState::Landing && !(t.held_by.is_some() && t.held_by == self.hold)
        })
    }
}

fn parse_gated_missions(value: Value) -> Result<Vec<Mission>, String> {
    let missions: Vec<Mission> =
        serde_json::from_value(value).map_err(|e| format!("gated missions: {e}"))?;
    for mission in &missions {
        mission
            .validate_store_row()
            .map_err(|e| format!("gated missions: mission {}: {e}", mission.id))?;
    }
    Ok(missions)
}

fn metric_only(verdict: &gate::Verdict) -> bool {
    verdict.metric.is_some() && verdict.reason.trim() == "scenario fails on the candidate"
}

pub(crate) fn halt_reason(mission: &Mission, scenarios: u32) -> Option<String> {
    if mission.gate_aborts >= HALT_AFTER {
        return Some(format!("{} gate aborts in a row", mission.gate_aborts));
    }
    floor_reason(mission, scenarios)
}

#[cfg(test)]
use pregate::parse_gate_suite_env;
use pregate::{active_gate_suite_from_env, floor_gone_for_suite, floor_reason_for_suite};

fn floor_reason(mission: &Mission, scenarios: u32) -> Option<String> {
    floor_reason_for_suite(mission, scenarios, active_gate_suite_from_env())
}

pub(crate) fn floor_gone(mission: &Mission, now: &[String]) -> Option<Vec<String>> {
    floor_gone_for_suite(mission, now, active_gate_suite_from_env())
}

fn exp_backoff(base: Duration, max: Duration, count: u32) -> Duration {
    if count == 0 {
        return Duration::ZERO;
    }
    base.saturating_mul(2u32.saturating_pow(count - 1)).min(max)
}

pub(crate) fn room_backoff(waits: u32) -> Duration {
    exp_backoff(ROOM_BACKOFF, ROOM_BACKOFF_MAX, waits)
}

fn remaining_ms(due_ms: i64, now_ms: i64) -> Option<Duration> {
    let left = due_ms.saturating_sub(now_ms);
    (left > 0).then(|| Duration::from_millis(left.unsigned_abs()))
}

pub(crate) fn room_wait(mission: &Mission, now_ms: i64) -> Option<Duration> {
    let Ok(RoomRun::Active { last_ms, waits, .. }) = mission.room_run() else {
        return None;
    };
    let backoff = i64::try_from(room_backoff(waits.get()).as_millis()).ok()?;
    remaining_ms(last_ms.saturating_add(backoff), now_ms)
}

pub(crate) fn host_fault_backoff(base: Duration, faults: u32) -> Duration {
    exp_backoff(base, HOST_FAULT_BACKOFF_MAX, faults)
}

pub(crate) fn host_fault_base(text: Option<&str>) -> Duration {
    Duration::from_secs(parse_pos_u64(text, HOST_FAULT_BACKOFF.as_secs()))
}

pub(crate) fn host_wait(mission: &Mission, now_ms: i64) -> Option<Duration> {
    let Ok(HostFaultRun::Active {
        due_ms: Some(due_ms),
        ..
    }) = mission.host_fault_run()
    else {
        return None;
    };
    remaining_ms(due_ms, now_ms)
}

pub(crate) fn abort_backoff_sequence(text: Option<&str>) -> Vec<u64> {
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .and_then(|t| {
            t.split(',')
                .map(|p| p.trim().parse::<u64>().ok())
                .collect::<Option<Vec<_>>>()
        })
        .filter(|seq| !seq.is_empty())
        .unwrap_or_else(|| ABORT_BACKOFF_DEFAULT_SECS.to_vec())
}

pub(crate) fn abort_backoff_ms(streak: u32, text: Option<&str>) -> i64 {
    let seq = abort_backoff_sequence(text);
    let secs = seq
        .get(streak.saturating_sub(1) as usize)
        .copied()
        .unwrap_or_else(|| *seq.last().unwrap_or(&ABORT_BACKOFF_DEFAULT_SECS[2]));
    i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000)
}

pub(crate) fn abort_wait(mission: &Mission, now_ms: i64) -> Option<Duration> {
    remaining_ms(mission.gate_abort_due_ms?, now_ms)
}

pub(crate) fn scenario_owners(root: &Path, scenarios: &[String]) -> Vec<(String, Option<String>)> {
    let text = std::fs::read_to_string(root.join(SCENARIO_OWNERS)).unwrap_or_default();
    let named: Vec<(&str, &str)> = text
        .lines()
        .map(|l| l.split('#').next().unwrap_or_default().trim())
        .filter_map(|l| {
            let (s, o) = l.split_once(char::is_whitespace)?;
            let o = o.trim();
            (!o.is_empty()).then_some((s, o))
        })
        .collect();
    scenarios
        .iter()
        .map(|s| {
            let owner = named
                .iter()
                .find(|(name, _)| name == s)
                .map(|(_, o)| (*o).to_string());
            (s.clone(), owner)
        })
        .collect()
}

fn spoken(wait: Duration) -> String {
    let seconds = wait.as_secs();
    if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Freshness {
    Fresh(String),
    Stale(String),
    Nothing,
}

fn check_checkpoint_fresh(
    label: &str,
    checkpoint: &str,
    pushed: Option<&str>,
    contains: &impl Fn(&str, &str) -> bool,
) -> Option<Freshness> {
    match pushed {
        None => Some(Freshness::Stale(format!(
            "the source has no spawn/<agent> yet, and the {label} checkpoint is {checkpoint}"
        ))),
        Some(p) if p == checkpoint || contains(checkpoint, p) => None,
        Some(p) if contains(p, checkpoint) => Some(Freshness::Stale(format!(
            "the pushed branch ({p}) is behind the {label} checkpoint ({checkpoint})"
        ))),
        Some(p) => Some(Freshness::Stale(format!(
            "the pushed branch ({p}) does not contain the {label} checkpoint ({checkpoint})"
        ))),
    }
}

pub(crate) fn freshness(
    checkpoint: Option<&str>,
    pushed: Option<&str>,
    contains: impl Fn(&str, &str) -> bool,
) -> Freshness {
    match (checkpoint, pushed) {
        (None, None) => Freshness::Nothing,
        (None, Some(p)) => Freshness::Fresh(p.to_string()),
        (Some(c), p) => check_checkpoint_fresh("latest", c, p, &contains)
            .unwrap_or_else(|| Freshness::Fresh(p.unwrap_or_default().to_string())),
    }
}

pub(crate) fn report_freshness(
    reported: Option<&str>,
    checkpoint: Option<&str>,
    pushed: Option<&str>,
    contains: impl Fn(&str, &str) -> bool,
) -> Freshness {
    if let Some(reported) = reported
        && let Some(stale) = check_checkpoint_fresh("report's", reported, pushed, &contains)
    {
        return stale;
    }
    freshness(checkpoint, pushed, contains)
}

pub(crate) fn name_unknown(
    verdict: Freshness,
    reported: Option<&str>,
    checkpoint: Option<&str>,
    known: impl Fn(&str) -> bool,
) -> Freshness {
    if !matches!(verdict, Freshness::Stale(_)) {
        return verdict;
    }
    [("report's", reported), ("latest", checkpoint)]
        .into_iter()
        .find_map(|(which, commit)| commit.filter(|c| !known(c)).map(|c| (which, c)))
        .map_or(verdict, |(which, commit)| {
            Freshness::Stale(format!(
                "the {which} checkpoint {commit} is an unknown commit (in neither the commit map \
                 nor the source)"
            ))
        })
}

fn name_old(
    verdict: Freshness,
    reported: Option<&str>,
    checkpoint: Option<&str>,
    why_old: impl Fn(&str) -> Option<String>,
) -> Freshness {
    if !matches!(verdict, Freshness::Stale(_)) {
        return verdict;
    }
    [("report's", reported), ("latest", checkpoint)]
        .into_iter()
        .find_map(|(which, commit)| {
            commit
                .and_then(&why_old)
                .filter(|r| !r.contains("is an unknown commit"))
                .map(|r| (which, r))
        })
        .map_or(verdict, |(which, reason)| {
            Freshness::Stale(format!(
                "the {which} checkpoint is from before the rewrite: {reason}"
            ))
        })
}

fn first_stale(task: i64, revision: i32, reason: &str) -> bool {
    static SAID: std::sync::OnceLock<Mutex<HashSet<(i64, i32, String)>>> =
        std::sync::OnceLock::new();
    lock_unpoison(SAID.get_or_init(Default::default)).insert((task, revision, reason.to_string()))
}

fn validate_pushed_freshness(
    store: &PostgresStore,
    mirror: &Path,
    task: &Task,
    pushed: Option<&str>,
) -> Result<Freshness, String> {
    let checkpoint = store.latest_checkpoint(&task.agent_id).se()?;
    let reported = store.reported_commit(task.id).se()?;
    let mp = mirror.to_string_lossy();
    let verdict = report_freshness(
        reported.as_deref(),
        checkpoint.as_deref(),
        pushed,
        |a, c| git_is_ancestor(&mp, a, c),
    );
    let named = name_unknown(
        verdict.clone(),
        reported.as_deref(),
        checkpoint.as_deref(),
        |c| git_has_commit(&mp, c),
    );
    if named != verdict {
        return Ok(named);
    }
    Ok(name_old(
        verdict,
        reported.as_deref(),
        checkpoint.as_deref(),
        |commit| {
            crate::rewrite_guard::why_old(store, &mp, commit).unwrap_or_else(|e| {
                eprintln!("integrate: task {}: {e}", task.id);
                None
            })
        },
    ))
}

fn record_stale_push(
    store: &PostgresStore,
    main: &str,
    task: &Task,
    reason: &str,
) -> Result<(), String> {
    if reason.contains("checkpoint is from before the rewrite: ")
        && !first_stale(task.id, task.revisions, reason)
    {
        return Ok(());
    }
    record(
        store,
        &json!({
            "type": "task.gated", "id": task.id, "verdict": "stale",
            "revision": task.revisions, "reason": reason,
            "inputs": inputs::known(Some(main), None), "env": null,
        }),
    )?;
    println!("integrate: task {} stale: {reason}", task.id);
    Ok(())
}

fn stale_recovery_decision(
    store: &PostgresStore,
    main: &str,
    task: &Task,
    mission_id: i64,
    initial_reason: &str,
    recovery: Result<Freshness, String>,
) -> Result<String, ()> {
    let record_or_log = |reason: &str| {
        if let Err(error) = record_stale_push(store, main, task, reason) {
            eprintln!(
                "integrate: mission {mission_id}: record task {} stale push: {error}",
                task.id
            );
        }
    };
    match recovery {
        Ok(Freshness::Fresh(validated)) => Ok(validated),
        Ok(Freshness::Stale(reason)) => {
            record_or_log(&reason);
            Err(())
        }
        Ok(Freshness::Nothing) => {
            record_or_log(initial_reason);
            Err(())
        }
        Err(error) => {
            eprintln!(
                "integrate: mission {mission_id}: recover task {} stale push: {error}",
                task.id
            );
            record_or_log(initial_reason);
            Err(())
        }
    }
}

fn push_again(store: &PostgresStore, mirror: &Path, source: &str, task: &Task, checkpoint: &str) {
    match crate::rewrite_guard::why_old(store, &mirror.to_string_lossy(), checkpoint) {
        Ok(None) => {}
        Ok(Some(reason)) => {
            println!(
                "integrate: task {}: {checkpoint} is not pushed again: {reason}",
                task.id
            );
            if let Err(error) =
                crate::rewrite_guard::refused(store, "push-again", task.id, checkpoint, &reason)
            {
                eprintln!("integrate: task {}: {error}", task.id);
            }
            return;
        }
        Err(error) => {
            eprintln!(
                "integrate: task {}: {checkpoint} is not pushed again: {error}",
                task.id
            );
            return;
        }
    }
    if let Some(again) = sources::push_recorded(mirror, source, &task.agent_id, checkpoint) {
        println!(
            "integrate: task {}: {checkpoint} pushed again: {again:?}",
            task.id
        );
    }
}

fn recover_stale_candidate(
    store: &PostgresStore,
    mirror: &Path,
    source: &str,
    task: &Task,
) -> Result<Freshness, String> {
    let agent = task.agent_id.as_str();
    if let Some(checkpoint) = store.latest_checkpoint(agent).se()? {
        push_again(store, mirror, source, task, &checkpoint);
    }
    let pushed = sources::fetch_pushed_into(mirror, source, agent, &integrator_ref(agent)).se()?;
    validate_pushed_freshness(store, mirror, task, pushed.as_deref())
}

fn integrator_ref(agent: &str) -> String {
    format!("refs/spawn-integrate/{agent}")
}

pub(crate) struct AgentBase {
    pub(crate) repo: String,
    pub(crate) base: String,
    pub(crate) baseline: spawn_core::node_proto::grant::ArtifactUrl,
    pub(crate) main_sync: crate::remote_main_sync::MainSync,
}

pub(crate) fn mirror_repo(mirror: &Path) -> String {
    remote::repo_slug(mirror)
}

pub(crate) fn agent_job_id(base: &str) -> String {
    remote::job_id("agent", base)
}

pub(crate) fn should_align_with_main(
    agent: &str,
    revise: bool,
    relation: &crate::agent_jobs::BranchRelation,
) -> bool {
    revise
        || (agent.starts_with("agent_resident_")
            && matches!(
                relation,
                crate::agent_jobs::BranchRelation::SameHistoryDiverged { .. }
            ))
}

pub(crate) fn publish_agent_base(
    root: &Path,
    source: &str,
    agent: &str,
    revise: bool,
    returned: Option<&str>,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<AgentBase, String> {
    let spool = remote::spool_from(lookup)?;
    let probe_timeout = crate::push::REMOTE_RETURN_PROBE_TIMEOUT;
    let mirror = sources::ensure_mirror_within(root, Some(source), probe_timeout).se()?;
    sources::refresh_bounded(&mirror, source, probe_timeout).map_err(String::from)?;
    let path = mirror.to_string_lossy().into_owned();
    let tip = sources::fetch_pushed_into_bounded(
        &mirror,
        source,
        agent,
        &integrator_ref(agent),
        probe_timeout,
    )
    .se()?;
    let hold = sources::hold_safe_mirror(&mirror).se()?;
    let main = git_in(&path, &["rev-parse", "refs/heads/main"])?
        .trim()
        .to_string();
    let (base, main_sync) = if revise {
        let tip = tip.ok_or_else(|| format!("{source} has no spawn/{agent} to revise"))?;
        crate::remote_main_sync::prepare_revision_base(root, &mirror, source, agent, &tip, &main)?
    } else {
        let relation = crate::agent_jobs::classify_branch_tip(&path, tip.as_deref(), &main)?;
        if should_align_with_main(agent, false, &relation)
            && let crate::agent_jobs::BranchRelation::SameHistoryDiverged { tip } = relation
        {
            crate::remote_main_sync::prepare_revision_base(
                root, &mirror, source, agent, &tip, &main,
            )?
        } else {
            let base = match relation {
                crate::agent_jobs::BranchRelation::ContainsTarget { tip }
                | crate::agent_jobs::BranchRelation::SameHistoryDiverged { tip } => tip,
                crate::agent_jobs::BranchRelation::Missing {}
                | crate::agent_jobs::BranchRelation::FastForwardable { .. }
                | crate::agent_jobs::BranchRelation::UnrelatedOrphan { .. } => main.clone(),
            };
            (base, crate::remote_main_sync::MainSync::UpToDate)
        }
    };
    gate::validate_revision("base", &base)?;
    if let Some(commit) = returned
        && base != commit
        && crate::agent_jobs::shares_common_ancestor(&path, commit, &main)?
        && !crate::agent_jobs::is_ancestor(&path, commit, &base).unwrap_or(false)
    {
        return Err(format!(
            "the base {base} of {agent}'s job on {source} lacks its work returned from a node \
             ({commit}): spawn/{agent} there was removed or made again without it"
        ));
    }
    drop(hold);
    let artifacts = match spool {
        remote::Spool::Shared { artifacts, .. } => remote::Artifacts::new(artifacts),
        remote::Spool::Bridge(bridge) => {
            remote::Artifacts::bridged(root.join(".remote-agent"), bridge)
        }
    };
    let published = artifacts.baseline_bundle(&mirror, &base, &|| false)?;
    Ok(AgentBase {
        repo: remote::repo_slug(&mirror),
        base,
        baseline: published.url(spawn_core::node_proto::grant::ArtifactRole::BaselineBundle),
        main_sync,
    })
}

pub(crate) struct AgentResults {
    spool: remote::Spool,
    staging: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AgentResultUnread {
    Unreadable(String),
    Unreached(String),
}

pub(crate) struct AgentResultDir {
    path: PathBuf,
    copied: bool,
}

impl AgentResultDir {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AgentResultDir {
    fn drop(&mut self) {
        if self.copied {
            remote::remove_tree(&self.path);
        }
    }
}

impl AgentResults {
    pub(crate) fn configured(
        root: &Path,
        lookup: &impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let names = [
            remote::ARTIFACTS_ENV,
            remote::RESULTS_ENV,
            remote::ADMIN_URL_ENV,
            remote::ADMIN_TOKEN_FILE_ENV,
        ];
        if !names
            .iter()
            .any(|n| lookup(n).is_some_and(|v| !v.trim().is_empty()))
        {
            return Ok(None);
        }
        Ok(Some(Self {
            spool: remote::spool_from(lookup)?,
            staging: root.join(".remote-agent").join("results"),
        }))
    }

    pub(crate) fn read(
        &self,
        job_id: &str,
        lease_epoch: i64,
    ) -> Result<AgentResultDir, AgentResultUnread> {
        let copied = matches!(self.spool, remote::Spool::Bridge(_));
        let staging = self.staging.join(format!("{job_id}.{lease_epoch}"));
        remote::remove_tree(&staging);
        let read = self.spool.agent_result(job_id, lease_epoch, &staging);
        if copied && read.is_err() {
            remote::remove_tree(&staging);
        }
        match read {
            Ok(path) => Ok(AgentResultDir { path, copied }),
            Err(remote::Unread::Unreadable(why)) => Err(AgentResultUnread::Unreadable(why)),
            Err(remote::Unread::Unreached(why)) => Err(AgentResultUnread::Unreached(why)),
            Err(remote::Unread::Stopped) => Err(AgentResultUnread::Unreached("stopped".into())),
        }
    }

    pub(crate) fn live(&self) -> Result<(), String> {
        self.spool.live()
    }

    pub(crate) fn remove(&self, job_id: &str, lease_epoch: i64) -> bool {
        self.spool.remove_agent_result(job_id, lease_epoch)
    }

    pub(crate) fn left_page(&self, after: Option<&str>) -> Result<remote::ResultsPage, String> {
        self.spool.agent_results_page(after)
    }
}

pub(crate) use sources::source_head;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    Loop,
    Once,
    Drain,
}

impl RunMode {
    fn parse(rest: &[String]) -> Result<(Self, Vec<String>), String> {
        let mode = match (
            rest.iter().any(|w| w == "--once"),
            rest.iter().any(|w| w == "--drain"),
        ) {
            (true, true) => return Err(format!("--once and --drain do not go together\n{USAGE}")),
            (true, false) => Self::Once,
            (false, true) => Self::Drain,
            (false, false) => Self::Loop,
        };
        let valued = rest
            .iter()
            .filter(|w| *w != "--once" && *w != "--drain")
            .cloned()
            .collect();
        Ok((mode, valued))
    }
}

fn activate_integrate_envelope(
    settings: crate::envelope::EnvelopeSettings,
) -> crate::envelope::ActiveEnvelope {
    let active = crate::envelope::ActiveEnvelope::activate(settings);
    if let crate::envelope::ActiveEnvelope::Unavailable { ref error } = active {
        eprintln!("integrate: resource envelopes unavailable ({error}); gates run without scopes");
    }
    active
}

pub(crate) fn integrate(rest: &[String], read_map: MapReader) -> Result<i32, String> {
    let (mode, valued) = RunMode::parse(rest)?;
    let flags = Flags::parse(&valued).map_err(|e| format!("{e}\n{USAGE}"))?;
    let root = workspace_root(&flags)
        .map(PathBuf::from)
        .ok_or_else(|| format!("--root or SPAWN_WORKSPACE_ROOT is required\n{USAGE}"))?;
    if mode == RunMode::Drain {
        return request_drain(&root);
    }
    let once = mode == RunMode::Once;
    let drain_bound = drain_secs(crate::config::env_value(DRAIN_ENV).as_deref())?;
    let envelope_settings =
        crate::envelope::EnvelopeSettings::from_lookup(&crate::config::env_value)?;
    let drain_asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGUSR1, Arc::clone(&drain_asked))
        .ctx("cannot take drain requests (SIGUSR1)")?;
    let gate = gate_script()?;
    crate::config::require_git()?;
    let lock = take_lock_at_start(&open_store, LOCK_WAIT)?;
    record_start(&lock.0, &gate, &root, once);
    let gate_env = gate::gate_env(|name| crate::config::process_var(name).ok());
    if crate::config::has_env_var("SPAWN_TEST_DATABASE_URL")
        && !gate_env
            .iter()
            .any(|(name, _)| name == "SPAWN_TEST_DATABASE_URL")
    {
        eprintln!(
            "integrate: SPAWN_TEST_DATABASE_URL names this integrator's own database; \
             the gate does not get it"
        );
    }
    let remote_required =
        remote::gate_remote(crate::config::env_value) == Ok(Some(remote::Fallback::RemoteRequired));
    let gates = gate_slots_with(
        flags.get("gates"),
        crate::config::env_value("SPAWN_INTEGRATE_GATES"),
        crate::config::env_value(PER_GATE_SERVER).as_deref(),
        crate::config::env_value(GATE_NO_DB).as_deref(),
        remote_required,
    )
    .map_err(|e| format!("{e}\n{USAGE}"))?;
    let host_room = gate::Room::from_env(|name| crate::config::process_var(name).ok());
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let cpu = gate::Cpu::from_env(|name| crate::config::process_var(name).ok(), cores)
        .map_err(|e| format!("{e}\n{USAGE}"))?;
    let units = gate::units_available();
    if units {
        println!("integrate: {UNITS_LINE}");
    } else {
        println!(
            "integrate: no systemd user manager answers: gates run as this process's children, \
             and a restart stops them"
        );
    }
    let mut integrator = Integrator::new(root, gate, gate_env, host_room, gates).with_units(units);
    integrator.judge.active_envelope = activate_integrate_envelope(envelope_settings);
    integrator.judge.owner_database_url = crate::config::process_var("SPAWN_DATABASE_URL").ok();
    integrator.judge.pg_passfile = crate::config::pg_passfile();
    integrator.judge.host_load_env = crate::config::gate_load_env();
    integrator.cpu = Some(cpu);
    *integrator.held.borrow_mut() = Some(lock.0);
    integrator.lock_pid.set(Some(lock.1));
    integrator.feature_sync = (crate::config::env_value("SPAWN_FEATURE_SYNC").as_deref()
        != Some("0"))
    .then_some(read_map);
    integrator = integrator.with_remote_primary_from(crate::config::env_value);
    give_deploy_gate_env(
        &integrator,
        crate::config::env_value(gate::GATE_ENV_FILE).as_deref(),
        std::process::id(),
    );
    match warm_dir(crate::config::env_value(WARM_ENV).as_deref()) {
        Ok(Some(dir)) => {
            let mut warms = warm::Warms::new(
                integrator.judge.gate.clone(),
                integrator.judge.gate_env.clone(),
                dir,
            );
            warms.take_over();
            if integrator.judge.remote.judges_here() {
                *integrator.warms.borrow_mut() = Some(warms);
            } else {
                println!("integrate: no gate is judged on this host: no base warm after a landing");
            }
        }
        Ok(None) => println!("integrate: {WARM_ENV}=0: no base warm after a landing"),
        Err(e) => eprintln!("integrate: {e}; no base warm after a landing"),
    }
    if integrator.judge.host.server_log.is_none() {
        no_server_log(&format!("{TEST_DATABASE_LOG} is unset"));
    }
    if once {
        let pass = integrator.pass();
        integrator.settle();
        pass.map(|()| 0)
            .inspect_err(|e| eprintln!("integrate: {e}"))
    } else {
        write_pid_file(&integrator.judge.root);
        run_passes(&integrator, &drain_asked, drain_bound)
    }
}

fn give_deploy_gate_env(integrator: &Integrator, path: Option<&str>, pid: u32) -> bool {
    let Some(path) = path else {
        return false;
    };
    if !integrator.judge.remote.judges_here() {
        println!(
            "integrate: {} not written: no gate is judged on this host, so a deploy warms none",
            gate::GATE_ENV_FILE
        );
        return false;
    }
    match gate::write_gate_env(Path::new(path), pid, &integrator.judge.gate_env) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "integrate: {}: {e}; a deploy does not warm the gate's base cache",
                gate::GATE_ENV_FILE
            );
            false
        }
    }
}

type Connect = dyn Fn() -> Result<PostgresStore, String>;
const LOCK_WAIT: Duration = Duration::from_secs(15);
const LOCK_ASK: Duration = Duration::from_millis(500);
const MAX_ANCESTORS: usize = 16;
const DRAIN_ENV: &str = "SPAWN_INTEGRATE_DRAIN_SECS";
const DRAIN_DEFAULT_SECS: u64 = 7200;
const DRAIN_MAX_SECS: u64 = 86_400;
/// `deploy/deploy.sh` checks for this exact string (`units_supported`).
const UNITS_LINE: &str =
    "gates run in systemd user units (spawn-gate-*): a restart does not stop them";
const PID_FILE: &str = "integrate.pid";
const WARM_ENV: &str = "SPAWN_INTEGRATE_WARM";
const MAIN_RED_PROBE_MS: i64 = 3_600_000;
const HOST_FAULT_CAP: u32 = 3;
pub(crate) const NO_TEST_DATABASE: &str = "no-test-database";

fn lock_name() -> String {
    format!("spawn integrate pid={}", std::process::id())
}

pub(crate) fn holder_text(holder: &Value) -> String {
    let name = holder["name"]
        .as_str()
        .filter(|n| !n.is_empty())
        .map_or_else(
            || format!("an unnamed connection, server pid {}", holder["pid"]),
            str::to_string,
        );
    match holder["connected_ms"].as_i64() {
        Some(ms) => format!("{name}, connected at {} UTC", crate::alerts::time_text(ms)),
        None => name,
    }
}

fn gate_script() -> Result<PathBuf, String> {
    let gate = std::path::absolute(env_or("SPAWN_GATE", "scripts/rsi/gate.sh"))
        .map_err(|e| format!("SPAWN_GATE: {e}"))?;
    let from_env = crate::config::env_value("SPAWN_GATE").is_some();
    let cwd = std::env::current_dir().unwrap_or_default();
    match gate_refusal(&gate, from_env, &cwd) {
        Some(refusal) => Err(refusal),
        None => Ok(gate),
    }
}

pub(crate) fn gate_refusal(gate: &Path, from_env: bool, cwd: &Path) -> Option<String> {
    let what = match std::fs::metadata(gate) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "does not exist",
        Ok(meta) if meta.is_file() && std::fs::File::open(gate).is_ok() => return None,
        _ => "is not a readable file",
    };
    let named = if from_env {
        "(from SPAWN_GATE)".to_string()
    } else {
        format!(
            "(SPAWN_GATE is unset: its default scripts/rsi/gate.sh is read from the working \
             directory {})",
            cwd.display()
        )
    };
    Some(format!(
        "integrate: the gate script {} {what} {named}; this integrator does not start",
        gate.display()
    ))
}

fn record_start(store: &PostgresStore, gate: &Path, root: &Path, once: bool) {
    let started = started_record(
        Path::new("/proc"),
        std::process::id(),
        std::os::unix::process::parent_id(),
        std::env::current_dir().ok().as_deref(),
        &Start {
            gate,
            gate_from_env: crate::config::env_value("SPAWN_GATE").is_some(),
            root: &std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf()),
            once,
        },
    );
    println!("{}", started_line(&started));
    if let Err(e) = store.integrator_record(&started) {
        eprintln!("integrate: cannot record integrator.started: {e}");
    }
}

pub(crate) struct Start<'a> {
    pub(crate) gate: &'a Path,
    pub(crate) gate_from_env: bool,
    pub(crate) root: &'a Path,
    pub(crate) once: bool,
}

fn proc_read(proc: &Path, pid: u32, file: &str) -> Option<String> {
    std::fs::read_to_string(proc.join(pid.to_string()).join(file)).ok()
}

fn proc_comm(proc: &Path, pid: u32) -> Option<String> {
    let text = proc_read(proc, pid, "comm")?;
    Some(text.strip_suffix('\n').unwrap_or(&text).to_string())
}

fn proc_ppid(proc: &Path, pid: u32) -> Option<u32> {
    proc_read(proc, pid, "stat")?
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn proc_cgroup(proc: &Path, pid: u32) -> Option<String> {
    proc_read(proc, pid, "cgroup")?
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .filter(|p| !p.is_empty())
        .map(str::to_string)
}

pub(crate) fn started_record(
    proc: &Path,
    pid: u32,
    parent_id: u32,
    cwd: Option<&Path>,
    start: &Start,
) -> Value {
    let parent = proc_ppid(proc, pid).unwrap_or(parent_id);
    let mut ancestors = Vec::new();
    let mut at = parent;
    while at != 0 && ancestors.len() < MAX_ANCESTORS {
        let Some(comm) = proc_comm(proc, at) else {
            break;
        };
        ancestors.push(json!({"pid": at, "comm": comm}));
        if at == 1 {
            break;
        }
        match proc_ppid(proc, at) {
            Some(next) => at = next,
            None => break,
        }
    }
    json!({
        "type": "integrator.started",
        "pid": pid,
        "ppid": parent,
        "parent_comm": proc_comm(proc, parent),
        "ancestors": ancestors,
        "cwd": cwd.map(|p| p.display().to_string()),
        "cgroup": proc_cgroup(proc, pid),
        "gate": start.gate.display().to_string(),
        "gate_from_env": start.gate_from_env,
        "root": start.root.display().to_string(),
        "once": start.once,
    })
}

pub(crate) fn started_line(record: &Value) -> String {
    let said = |field: &str| match &record[field] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => "unknown".to_string(),
    };
    let from = if record["gate_from_env"] == Value::Bool(true) {
        "from SPAWN_GATE"
    } else {
        "SPAWN_GATE unset: the default, read from the working directory"
    };
    format!(
        "integrate: started as pid {} by {} (pid {}) in {}, cgroup {}; gate {} ({from})",
        said("pid"),
        said("parent_comm"),
        said("ppid"),
        said("cwd"),
        said("cgroup"),
        said("gate"),
    )
}

fn take_lock_at_start(
    connect: &dyn Fn() -> Result<PostgresStore, String>,
    wait: Duration,
) -> Result<(Arc<PostgresStore>, i32), String> {
    let store = connect()?;
    let name = lock_name();
    let deadline = Instant::now() + wait;
    let mut said = false;
    loop {
        if store.integrator_lock(&name).se()? {
            let pid = store.backend_pid().se()?;
            return Ok((Arc::new(store), pid));
        }
        let holder = store.integrator_lock_holder().se()?;
        let named = holder
            .as_ref()
            .map_or_else(|| "it was let go as it was read".to_string(), holder_text);
        if Instant::now() >= deadline {
            return Err(format!(
                "integrate: another integrator holds this database's lock ({named}); this one \
                 does not start. Stop that one first, or drain it with `spawn integrate --drain \
                 --root <its root>`."
            ));
        }
        if !said {
            println!(
                "integrate: another integrator holds this database's lock ({named}); waiting up \
                 to {} s for it to end",
                wait.as_secs()
            );
            said = true;
        }
        std::thread::sleep(LOCK_ASK);
    }
}

/// Whether a pass error is a deadlock/serialization race that the store layer
/// already retried for idempotent reads and autocommit statements. The pass is
/// re-runnable from its first step, so this only changes how the failure is
/// logged: it must never set the integrator's stopped state or be treated as a
/// drain failure — drain waits for a later successful pass.
fn pass_error_is_transient(error: &str) -> bool {
    spawn_postgres::concurrency_failure_text(error)
}

fn run_passes(
    integrator: &Integrator,
    drain_asked: &std::sync::atomic::AtomicBool,
    drain_bound: u64,
) -> Result<i32, String> {
    let asked = || drain_asked.load(std::sync::atomic::Ordering::SeqCst);
    let interval = loop_interval().max(Duration::from_secs(5));
    let mut listener = None;
    loop {
        if listener.is_none()
            && let Some(store) = integrator.held.borrow().as_ref()
        {
            listener = store
                .listen()
                .map_err(|e| eprintln!("integrate: listen: {e}"))
                .ok();
        }
        if asked() && !integrator.draining() {
            integrator.begin_drain(integrator.own_store().as_deref(), drain_bound);
        }
        let pass = integrator.pass();
        if let Some(stopped) = integrator.stopped.borrow_mut().take() {
            return Err(stopped);
        }
        if let Err(e) = &pass {
            if pass_error_is_transient(e) {
                eprintln!(
                    "integrate: transient database lock race in this pass; \
                     the next pass retries it from the start: {e}"
                );
            } else {
                eprintln!("integrate: {e}");
            }
        }
        if integrator.draining()
            && integrator.drained(integrator.own_store().as_deref(), pass.is_ok())
        {
            return Ok(0);
        }
        let next = Instant::now() + interval;
        loop {
            let now = Instant::now();
            if integrator.drain_expired(now) {
                integrator.expire_drain(integrator.own_store().as_deref());
                return Ok(0);
            }
            if now >= next || (asked() && !integrator.draining()) {
                break;
            }
            let wait = (next - now).min(Duration::from_millis(200));
            if let Some(open) = &mut listener {
                match open.hear(wait, "") {
                    Ok(heard) if heard.event_wake => break,
                    Ok(_) => continue,
                    Err(e) => {
                        eprintln!("integrate: listen: {e}");
                        listener = None;
                    }
                }
            }
            std::thread::sleep(wait);
        }
    }
}

pub(crate) fn drain_secs(text: Option<&str>) -> Result<u64, String> {
    let Some(text) = text else {
        return Ok(DRAIN_DEFAULT_SECS);
    };
    let trimmed = text.trim();
    trimmed
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| trimmed.parse::<u64>().ok())
        .flatten()
        .filter(|s| (1..=DRAIN_MAX_SECS).contains(s))
        .ok_or_else(|| {
            format!(
                "{DRAIN_ENV} is a whole number of seconds from 1 to {DRAIN_MAX_SECS}, not \
                 '{text}'; the integrator does not start"
            )
        })
}

fn write_pid_file(root: &Path) {
    let pid = std::process::id();
    let written = warm::start_ticks(pid)
        .ok_or_else(|| "cannot read this process's start time".to_string())
        .and_then(|ticks| {
            std::fs::create_dir_all(root).se()?;
            let fresh = root.join(format!("{PID_FILE}.{pid}"));
            std::fs::write(&fresh, format!("{pid} {ticks}\n")).se()?;
            std::fs::rename(&fresh, root.join(PID_FILE)).se()
        });
    if let Err(e) = written {
        eprintln!(
            "integrate: {}: {e}; `spawn integrate --drain` cannot find this integrator \
             (SIGUSR1 still drains it)",
            root.join(PID_FILE).display()
        );
    }
}

pub(crate) fn read_pid_file(text: &str) -> Option<(u32, u64)> {
    let mut words = text.split_whitespace();
    let (pid, ticks) = (words.next()?.parse().ok()?, words.next()?.parse().ok()?);
    words.next().is_none().then_some((pid, ticks))
}

pub(crate) fn still_runs(pid: u32, ticks: u64) -> bool {
    warm::start_ticks(pid) == Some(ticks) && !warm::exited_unreaped(pid)
}

fn request_drain(root: &Path) -> Result<i32, String> {
    let path = root.join(PID_FILE);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("no integrator runs under {}: {e}", root.display()))?;
    let (pid, ticks) = read_pid_file(&text)
        .ok_or_else(|| format!("{} is not an integrator's pid file", path.display()))?;
    if !still_runs(pid, ticks) {
        return Err(format!(
            "no integrator runs under {}: process {pid} ({}) is gone",
            root.display(),
            path.display()
        ));
    }
    let sent = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| "not a process id".to_string())
        .and_then(|p| {
            rustix::process::kill_process(p, rustix::process::Signal::USR1)
                .map_err(|e| e.to_string())
        });
    if let Err(e) = sent
        && still_runs(pid, ticks)
    {
        return Err(format!("kill -USR1 {pid}: {e}"));
    }
    println!("integrate: asked the integrator (pid {pid}) to drain; waiting until it is gone");
    while still_runs(pid, ticks) {
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("integrate: the integrator (pid {pid}) is gone");
    Ok(0)
}

/// `cp -R from to` for a fresh `to`: directories (mode kept), files with their
/// mode bits, symlinks as symlinks (never followed); other kinds are skipped.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
    } else if meta.is_dir() {
        std::fs::create_dir(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        std::fs::set_permissions(to, meta.permissions())
    } else if meta.is_file() {
        std::fs::copy(from, to).map(drop)
    } else {
        Ok(())
    }
}

/// `chmod -R u+rwX` that never follows (or changes) a symlink.
fn chmod_u_rwx(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_symlink() {
        return;
    }
    let mode = meta.permissions().mode();
    let bits = if meta.is_dir() || mode & 0o111 != 0 {
        0o700
    } else {
        0o600
    };
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | bits));
    if meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        for entry in entries.flatten() {
            chmod_u_rwx(&entry.path());
        }
    }
}

fn warm_dir(setting: Option<&str>) -> Result<Option<PathBuf>, String> {
    match setting.map(str::trim) {
        None | Some("" | "1") => {}
        Some("0") => return Ok(None),
        Some(other) => return Err(format!("{WARM_ENV} is 0 or 1, not {other:?}")),
    }
    let cache = crate::config::env_value("XDG_CACHE_HOME")
        .filter(|p| Path::new(p).is_absolute())
        .map(PathBuf::from)
        .or_else(|| crate::config::env_value("HOME").map(|h| Path::new(&h).join(".cache")))
        .ok_or_else(|| "neither XDG_CACHE_HOME nor HOME is set".to_string())?;
    Ok(Some(cache.join("spawn").join("gate-warm")))
}

/// Minimum interval between repeated logs of the same stuck landing task's error.
const LANDING_ERROR_LOG_COOLDOWN: Duration = Duration::from_mins(1);

struct Integrator {
    judge: Judge,
    gates: usize,
    cpu: Option<gate::Cpu>,
    running: RefCell<Vec<Running>>,
    held: RefCell<Option<Arc<PostgresStore>>>,
    lock_pid: Cell<Option<i32>>,
    stopped: RefCell<Option<String>>,
    connect: Box<Connect>,
    waiting: RefCell<HashSet<(i64, Wait)>>,
    owner: RefCell<owner::Kept>,
    last_judged: RefCell<HashMap<i64, i64>>,
    warms: RefCell<Option<warm::Warms>>,
    red_probe_ms: i64,
    drain: RefCell<Option<(Instant, u64)>>,
    unlanded: Cell<bool>,
    remote_reclaimed: Cell<bool>,
    redispatch: RefCell<crate::remote_redispatch::RedispatchState>,
    silent_repeats: Arc<SilentRepeatTracker>,
    feature_sync: Option<MapReader>,
    reads: RefCell<reads::PassReads>,
    upstream: RefCell<upstream::UpstreamState>,
    /// Per-task throttle for unrecoverable `landing::land` errors so a hot retry logs once/minute.
    landing_backoff: RefCell<HashMap<i64, Instant>>,
    /// Per-mission deduplication of `abort-halt auto-resume budget exhausted` stderr notices by `halt_at_ms`.
    exhausted_halt_logged: RefCell<HashMap<i64, i64>>,
}

fn red_for(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    if minutes >= 60 {
        format!("{} h {} min", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}

fn main_red_probe_ms(text: Option<&str>) -> i64 {
    i64::try_from(parse_pos_u64(text, MAIN_RED_PROBE_MS as u64)).unwrap_or(MAIN_RED_PROBE_MS)
}

#[derive(Clone)]
struct Judge {
    root: PathBuf,
    gate: PathBuf,
    gate_env: Vec<(String, String)>,
    host: HostSettings,
    room: gate::Room,
    landed: Arc<Mutex<Vec<warm::Want>>>,
    stop: Option<Arc<Stop>>,
    units: bool,
    adopted: Option<Adopted>,
    remote: remote::Route,
    owner_database_url: Option<String>,
    pg_passfile: Option<PathBuf>,
    host_load_env: crate::config::GateLoadEnv,
    active_envelope: crate::envelope::ActiveEnvelope,
}

struct RemoteJudged {
    judged: Result<gate::Verdict, GateFailure>,
    given: Value,
    env: Value,
    base_check: Option<String>,
    gate_ms: i64,
}

struct HeadNodeRun {
    result: Result<(gate::Verdict, Value), GateFailure>,
    gate_ms: i64,
}

fn node_unjudged(task: i64, unjudged: remote::Unjudged) -> RemoteJudged {
    let remote::Unjudged {
        given,
        env,
        why,
        failure,
        base_check,
        log,
        gate_ms,
    } = unjudged;
    println!("integrate: task {task}: not judged (remote_required): {why}");
    RemoteJudged {
        judged: Err(match failure {
            Some(
                f @ (GateFailure::MainRed { .. }
                | GateFailure::ValidatorDefect { .. }
                | GateFailure::HostFault { .. }),
            ) => f,
            _ => remote::remote_required_with_log(&why, log),
        }),
        given,
        env,
        base_check,
        gate_ms,
    }
}

#[derive(Clone, Debug)]
struct Adopted {
    candidate: String,
    branch: String,
    started_ms: i64,
}

struct Adoption {
    mission: Mission,
    task: Task,
    source: String,
    main: String,
    count: u32,
    shares_server: bool,
    jobs: Option<usize>,
    gate: PathBuf,
    adopted: Adopted,
}

#[derive(Default)]
struct Stop {
    flag: Arc<std::sync::atomic::AtomicBool>,
    by: Mutex<Option<(i64, Option<String>)>>,
}

impl Stop {
    fn stop(&self, request: i64, reason: Option<String>) -> bool {
        let mut by = lock_unpoison(&self.by);
        if by.is_some() {
            return false;
        }
        *by = Some((request, reason));
        self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
        true
    }

    fn by(&self) -> Option<(i64, Option<String>)> {
        lock_unpoison(&self.by).clone()
    }
}

#[derive(Clone, Debug)]
struct HostSettings {
    server_log: Option<PathBuf>,
    backoff: Duration,
    cap: u32,
}

impl HostSettings {
    fn from_env() -> Self {
        Self {
            server_log: crate::config::env_value(TEST_DATABASE_LOG).map(PathBuf::from),
            backoff: host_fault_base(
                crate::config::env_value("SPAWN_GATE_HOST_FAULT_BACKOFF_SECS").as_deref(),
            ),
            cap: host_fault_cap(crate::config::env_value("SPAWN_GATE_HOST_FAULT_CAP").as_deref()),
        }
    }
}

pub(crate) fn host_fault_cap(text: Option<&str>) -> u32 {
    u32::try_from(parse_pos_u64(text, u64::from(HOST_FAULT_CAP))).unwrap_or(HOST_FAULT_CAP)
}

static SAID_NO_SERVER_LOG: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn no_server_log(why: &str) {
    if !SAID_NO_SERVER_LOG.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "integrate: {why}: no log evidence of a test database crash; a gate failure is read \
             as the host's only when every failure is a connection error"
        );
    }
}

struct Ready {
    mission: i64,
    source: String,
    mirror: PathBuf,
    main: String,
    gated: Mission,
    count: u32,
    task: Task,
    priority_band: spawn_core::feature_priority::PriorityBand,
    probe: Option<String>,
    candidate: Option<String>,
}

fn remote_gate_priority(mission: &Mission, task: &Task, root: &Path) -> i32 {
    let band = mission_task_bands(mission, Some(root))
        .get(&task.id)
        .copied()
        .unwrap_or(spawn_core::feature_priority::PriorityBand::P2);
    let wait_ms = mission
        .now_ms
        .map_or(0, |now| now.saturating_sub(task.updated_at_ms).max(0));
    band.aged_gate_job_priority(task.is_main_green_repair(), wait_ms)
}

fn mission_task_bands(
    mission: &Mission,
    root: Option<&Path>,
) -> HashMap<i64, spawn_core::feature_priority::PriorityBand> {
    let priorities = objectives::priority_scores_for_source(mission.source.as_deref(), root);
    if priorities.is_empty() {
        return HashMap::new();
    }
    let obj_features: HashMap<u32, String> = objectives::backlog_of(mission, root)
        .and_then(Result::ok)
        .and_then(|at| at.load().ok())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|o| o.feature.map(|f| (o.id, f)))
        .collect();
    mission
        .tasks
        .iter()
        .map(|t| {
            let band = spawn_core::feature_priority::task_priority_band(
                t.objective,
                &t.brief,
                &obj_features,
                &priorities,
            );
            (t.id, band)
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RedHold {
    No,
    Probe { scenario: String },
    Held,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunningKind {
    Task(i64),
    Owner(i64),
}

impl RunningKind {
    fn task(self) -> Option<i64> {
        match self {
            Self::Task(task) => Some(task),
            Self::Owner(_) => None,
        }
    }

    #[cfg(test)]
    fn owner(self) -> Option<i64> {
        match self {
            Self::Owner(req) => Some(req),
            Self::Task(_) => None,
        }
    }
}

struct Running {
    mission: i64,
    source: String,
    task: i64,
    shares_server: bool,
    jobs: usize,
    owner: Option<i64>,
    stop: Arc<Stop>,
    halt: Arc<gate::Halt>,
    judging: String,
    handle: std::thread::JoinHandle<()>,
}

impl Running {
    fn kind(&self) -> RunningKind {
        match self.owner {
            Some(req) => RunningKind::Owner(req),
            None => RunningKind::Task(self.task),
        }
    }
}

fn withheld_without_test_database(name: &str) -> bool {
    matches!(
        name,
        "SPAWN_TEST_DATABASE_URL" | "SPAWN_GATE_PG_IMAGE" | "SPAWN_GATE_PG_BIN"
    )
}

fn waits_for_gate(shares_server: bool, shared_running: usize, cap: usize) -> bool {
    shares_server && shared_running >= cap
}

pub(crate) fn needs_test_database(scenarios: &Path) -> bool {
    let global_no_db = crate::config::env_value(GATE_NO_DB).is_some_and(|v| v.trim() == "1");
    needs_test_database_with(scenarios, global_no_db)
}

pub(crate) fn needs_test_database_with(scenarios: &Path, global_no_db: bool) -> bool {
    !global_no_db && !scenarios.join(NO_TEST_DATABASE).exists()
}

pub(crate) fn gates_at_once(sources: impl Iterator<Item = (String, bool)>, gates: usize) -> usize {
    let mut kinds: HashMap<String, bool> = HashMap::new();
    for (source, shares) in sources {
        *kinds.entry(source).or_default() |= shares;
    }
    let shared = kinds.values().filter(|s| **s).count();
    (shared.min(gates) + (kinds.len() - shared)).max(1)
}

struct SpawnMeta {
    mission: i64,
    source: String,
    task: i64,
    owner: Option<i64>,
    shares_server: bool,
    jobs: Option<usize>,
    judging_id: String,
    thread_name: String,
    error_context: String,
}

impl Integrator {
    fn new(
        root: PathBuf,
        gate: PathBuf,
        gate_env: Vec<(String, String)>,
        host_room: gate::Room,
        gates: usize,
    ) -> Self {
        Self {
            judge: Judge {
                root,
                gate,
                gate_env,
                host: HostSettings::from_env(),
                room: host_room,
                landed: Arc::new(Mutex::new(Vec::new())),
                stop: None,
                units: false,
                adopted: None,
                remote: remote::Route::Here,
                owner_database_url: None,
                pg_passfile: None,
                host_load_env: crate::config::GateLoadEnv::default(),
                active_envelope: crate::envelope::ActiveEnvelope::Off,
            },
            gates,
            cpu: None,
            running: RefCell::new(Vec::new()),
            held: RefCell::new(None),
            lock_pid: Cell::new(None),
            stopped: RefCell::new(None),
            connect: Box::new(open_store),
            waiting: RefCell::new(HashSet::new()),
            owner: RefCell::new(owner::Kept::default()),
            last_judged: RefCell::new(HashMap::new()),
            warms: RefCell::new(None),
            red_probe_ms: main_red_probe_ms(
                crate::config::env_value("SPAWN_GATE_MAIN_RED_PROBE_MS").as_deref(),
            ),
            drain: RefCell::new(None),
            unlanded: Cell::new(false),
            remote_reclaimed: Cell::new(false),
            redispatch: RefCell::new(crate::remote_redispatch::RedispatchState::default()),
            silent_repeats: SilentRepeatTracker::new(),
            feature_sync: None,
            reads: RefCell::new(reads::PassReads::default()),
            upstream: RefCell::new(upstream::UpstreamState::default()),
            landing_backoff: RefCell::new(HashMap::new()),
            exhausted_halt_logged: RefCell::new(HashMap::new()),
        }
    }

    fn with_units(mut self, units: bool) -> Self {
        self.judge.units = units;
        self
    }

    fn with_remote_primary_from(mut self, lookup: impl Fn(&str) -> Option<String>) -> Self {
        match remote::primary_settings(&lookup) {
            Ok(Some(settings)) => {
                println!(
                    "integrate: the candidates' gates are judged on spawn-node v1 first ({}), \
                     a lease awaited {} s; {}",
                    if settings.believe_reject {
                        "M3b: a node's acceptance or rejection is believed"
                    } else {
                        "M3a: a node's acceptance is believed"
                    },
                    settings.queue_wait.as_secs(),
                    match settings.fallback {
                        remote::Fallback::FallbackLocal => "what no node judges is judged here",
                        remote::Fallback::RemoteRequired => {
                            "what no node judges is refused (node-required)"
                        }
                    }
                );
                let work = self.judge.root.join(".remote-node");
                self.with_remote_primary(settings, work)
            }
            Ok(None) => self,
            Err(e) => {
                if let Ok(Some(remote::Fallback::FallbackLocal)) = remote::gate_remote(&lookup) {
                    eprintln!("integrate: {e}; every gate is judged on this host");
                } else {
                    eprintln!(
                        "integrate: {e}; no gate is judged on this host, every judging is refused"
                    );
                    self.judge.remote = remote::Route::Refused(e);
                }
                self
            }
        }
    }

    fn with_remote_primary(mut self, settings: remote::PrimarySettings, work: PathBuf) -> Self {
        remote::remove_tree(&work);
        self.judge.remote = remote::Route::Nodes(Arc::new(remote::Primary::new(settings, work)));
        self
    }

    fn lock_store(&self) -> Result<Option<Arc<PostgresStore>>, String> {
        if let Some(store) = self.held.borrow().clone() {
            return Ok(Some(store));
        }
        let store = (self.connect)()?;
        if store.integrator_lock(&lock_name()).se()? {
            let pid = store.backend_pid().se()?;
            let store = Arc::new(store);
            *self.held.borrow_mut() = Some(Arc::clone(&store));
            self.lock_pid.set(Some(pid));
            return Ok(Some(store));
        }
        let Some(old) = self.lock_pid.get() else {
            return Ok(None);
        };
        let holder = store.integrator_lock_holder().se()?;
        match holder {
            None => Ok(None),
            Some(h) if h["pid"].as_i64() == Some(i64::from(old)) => Ok(None),
            Some(h) => {
                let why = format!(
                    "integrate: this integrator's connection to the database ended and another \
                     integrator holds the lock now ({}); this one stops",
                    holder_text(&h)
                );
                *self.stopped.borrow_mut() = Some(why.clone());
                Err(why)
            }
        }
    }

    fn draining(&self) -> bool {
        self.drain.borrow().is_some()
    }

    fn shared_running(&self) -> usize {
        self.running
            .borrow()
            .iter()
            .filter(|g| g.shares_server)
            .count()
    }

    fn gate_tasks(&self) -> Vec<i64> {
        let mut tasks: Vec<i64> = self
            .running
            .borrow()
            .iter()
            .filter(|g| g.owner.is_none())
            .map(|g| g.task)
            .collect();
        tasks.sort_unstable();
        tasks.dedup();
        tasks
    }

    fn own_store(&self) -> Option<Arc<PostgresStore>> {
        self.held.borrow().clone().or_else(|| {
            open_store()
                .map(Arc::new)
                .map_err(|e| eprintln!("integrate: no store for the integrator's own records: {e}"))
                .ok()
        })
    }

    fn record_own(store: Option<&PostgresStore>, record: &Value) -> bool {
        match store
            .ok_or_else(|| "no store".to_string())
            .and_then(|s| s.integrator_record(record).se())
        {
            Ok(_) => true,
            Err(e) => {
                eprintln!("integrate: cannot record {record}: {e}");
                false
            }
        }
    }

    fn begin_drain(&self, store: Option<&PostgresStore>, bound_s: u64) {
        if self.draining() {
            return;
        }
        self.reap();
        let gates = self.gate_tasks();
        let owners = self
            .running
            .borrow()
            .iter()
            .filter(|g| g.owner.is_some())
            .count();
        Self::record_own(
            store,
            &json!({"type": "integrator.draining", "gates": gates, "bound_s": bound_s}),
        );
        *self.drain.borrow_mut() = Some((Instant::now(), bound_s));
        println!(
            "integrate: draining: no gate starts any more; {} task gate{} and {owners} owner \
             judging{} run to their records and landings, then the integrator exits (at most \
             {bound_s} s)",
            gates.len(),
            if gates.len() == 1 { "" } else { "s" },
            if owners == 1 { "" } else { "s" },
        );
    }

    fn drained(&self, store: Option<&PostgresStore>, pass_ok: bool) -> bool {
        if !self.draining() || !pass_ok || self.unlanded.get() {
            return false;
        }
        self.reap();
        if !self.running.borrow().is_empty() {
            return false;
        }
        let bound_s = self.drain.borrow().map_or(0, |(_, b)| b);
        if !Self::record_own(
            store,
            &json!({"type": "integrator.drained", "bound_s": bound_s}),
        ) {
            return false;
        }
        println!("integrate: drained: every gate it ran recorded and landed; exiting");
        true
    }

    fn drain_expired(&self, now: Instant) -> bool {
        self.drain.borrow().is_some_and(|(since, bound_s)| {
            now.saturating_duration_since(since) >= Duration::from_secs(bound_s)
        })
    }

    fn expire_drain(&self, store: Option<&PostgresStore>) {
        self.reap();
        let gates = self.gate_tasks();
        for gate in self.running.borrow().iter() {
            gate.halt.halt();
        }
        let bound_s = self.drain.borrow().map_or(0, |(_, b)| b);
        let mut expired = json!({
            "type": "integrator.drain_expired", "gates": gates, "bound_s": bound_s,
        });
        if self.judge.units {
            expired["left_running"] = json!(true);
        }
        Self::record_own(store, &expired);
        println!(
            "integrate: the drain reached its bound of {bound_s} s: the gates of {} {}; exiting",
            if gates.is_empty() {
                "no task".to_string()
            } else {
                gates
                    .iter()
                    .map(|t| format!("task {t}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
            if self.judge.units {
                "keep running in their units, for the integrator that starts next to adopt"
            } else {
                "stopped, nothing recorded for them"
            }
        );
    }

    fn wait_once(&self, task: i64, kind: Wait, line: impl FnOnce() -> String) {
        if self.waiting.borrow_mut().insert((task, kind)) {
            println!("{}", line());
        }
    }

    fn controller_behind(
        &self,
        store: &PostgresStore,
        mission: &Mission,
        task: &Task,
        source: &str,
        mirror: &Path,
        scenarios: &Path,
    ) -> Result<bool, String> {
        if controller_commit(scenarios).is_none() {
            return Ok(false);
        }
        let Some(landed) = store.source_owner_landed(source).se()? else {
            return Ok(false);
        };
        match controller_behind(mirror, scenarios, &landed, |commit| {
            commit_now(store, mirror, commit).se()
        })? {
            ControllerLag::No => Ok(false),
            ControllerLag::Unknown(why) => {
                self.wait_once(task.id, Wait::ControllerUnknown, || {
                    format!(
                        "integrate: mission {}: task {}: {why}: it is not compared with the \
                         owner's landing {} on {source}, and is judged",
                        mission.id,
                        task.id,
                        short_commit(&landed)
                    )
                });
                Ok(false)
            }
            ControllerLag::Behind(controller) => {
                self.wait_once(task.id, Wait::Controller, || {
                    format!(
                        "integrate: mission {}: task {} waits: the owner's landing {} on {source} is \
                         newer than the controller its scenarios come from ({}): it waits for the \
                         deploy that switches the controller",
                        mission.id,
                        task.id,
                        short_commit(&landed),
                        short_commit(&controller)
                    )
                });
                Ok(true)
            }
        }
    }

    fn nightly_holds(&self, mission: &Mission, task: &Task, source: &str) -> bool {
        let Some(red) = nightly_red(&self.judge.root, source) else {
            return false;
        };
        self.wait_once(task.id, Wait::NightlyRed, || {
            format!(
                "integrate: mission {}: task {} held: main of {source} is red since {} on the \
                 nightly ({}): task landings wait for a green or flaky nightly; the owner's \
                 pushes still land",
                mission.id,
                task.id,
                short_commit(&red.since),
                if red.failed.is_empty() {
                    "no scenario named".to_string()
                } else {
                    red.failed.join(", ")
                }
            )
        });
        true
    }

    fn parked(
        &self,
        store: &PostgresStore,
        mission: &Mission,
        source: &str,
        mirror: &Path,
    ) -> Result<(), String> {
        for task in mission.parked() {
            let LoadSensitiveState::Parked {
                pushed: parked,
                scenarios,
            } = task
                .load_sensitive_state()
                .ctx(format_args!("task {}", task.id))?
            else {
                continue;
            };
            let pushed = sources::fetch_pushed_into(
                mirror,
                source,
                &task.agent_id,
                &integrator_ref(&task.agent_id),
            )
            .se()?;
            if let Some(pushed) = pushed.as_deref().filter(|p| *p != parked) {
                record(
                    store,
                    &json!({
                        "type": "task.released",
                        "id": task.id,
                        "by": "spawn-integrate",
                        "reason": format!("a new commit {pushed} was pushed (parked pushed commit: {parked})")
                    }),
                )?;
                println!(
                    "integrate: mission {}: task {} released: a new commit {} was pushed \
                     (parked pushed commit: {})",
                    mission.id,
                    task.id,
                    short_commit(pushed),
                    short_commit(parked)
                );
                self.wait_over(task.id);
            } else {
                self.wait_once(task.id, Wait::Parked, || {
                    format!(
                        "integrate: mission {}: task {} parked: its pushed commit {} was load-sensitive \
                         twice ({}); it is judged again on a new commit or a person's release (spawn \
                         task release --id {}); the mission's other tasks go on",
                        mission.id,
                        task.id,
                        short_commit(parked),
                        scenarios.join(", "),
                        task.id
                    )
                });
            }
        }
        Ok(())
    }

    fn backs_off(&self, mission: &Mission, task: &Task) -> Option<Said> {
        let (kind, line) = gate_wait(mission, task)?;
        Some(if self.waiting.borrow_mut().insert((task.id, kind)) {
            println!("{line}");
            Said::Now
        } else {
            Said::Before
        })
    }

    fn wait_over(&self, task: i64) {
        self.waiting.borrow_mut().retain(|(t, _)| *t != task);
    }

    fn red_holds(
        &self,
        mission: &Mission,
        source: &str,
        main: &str,
        task: &Task,
        candidate: Option<&str>,
    ) -> RedHold {
        let (Some(red), Some(now)) = (
            mission.red.as_ref().filter(|r| r.main == main),
            mission.now_ms,
        ) else {
            return RedHold::No;
        };
        let fresh_candidate =
            candidate.is_some_and(|c| !red.probed_candidates.iter().any(|p| p == c));
        let last = red
            .probed_ms
            .map_or(red.latest_ms, |p| p.max(red.latest_ms));
        if fresh_candidate || now.saturating_sub(last) >= self.red_probe_ms {
            return RedHold::Probe {
                scenario: red.scenario.clone(),
            };
        }
        self.wait_once(task.id, Wait::Red, || {
            format!(
                "integrate: mission {}: main of {source} ({}) is red on {} for {}; task {} \
                 waits until main moves (or the next probe){}",
                mission.id,
                short_commit(main),
                red.scenario,
                red_for(now.saturating_sub(red.since_ms)),
                task.id,
                candidate
                    .map(|c| format!(
                        "; candidate {} was already probed on this red main",
                        short_commit(c)
                    ))
                    .unwrap_or_default()
            )
        });
        RedHold::Held
    }

    fn red_probe_decision(
        &self,
        store: &PostgresStore,
        mission: &Mission,
        source: &str,
        main: &str,
        task: &Task,
        mirror: &Path,
    ) -> Result<(Option<String>, Option<String>), ()> {
        let pushed_candidate = if mission.red.as_ref().is_some_and(|r| r.main == main) {
            match sources::fetch_pushed_into(
                mirror,
                source,
                &task.agent_id,
                &integrator_ref(&task.agent_id),
            ) {
                Ok(Some(sha)) => match validate_pushed_freshness(store, mirror, task, Some(&sha)) {
                    Ok(Freshness::Fresh(validated)) => Some(validated),
                    Ok(Freshness::Stale(initial_reason)) => {
                        let recovery = recover_stale_candidate(store, mirror, source, task);
                        match stale_recovery_decision(
                            store,
                            main,
                            task,
                            mission.id,
                            &initial_reason,
                            recovery,
                        ) {
                            Ok(validated) => Some(validated),
                            Err(()) => return Err(()),
                        }
                    }
                    Ok(Freshness::Nothing) => Some(sha),
                    Err(e) => {
                        eprintln!(
                            "integrate: mission {}: validate task {} pushed candidate: {e}",
                            mission.id, task.id
                        );
                        return Err(());
                    }
                },
                Ok(None) => None,
                Err(e) => {
                    eprintln!(
                        "integrate: mission {}: read task {} pushed candidate: {e}",
                        mission.id, task.id
                    );
                    None
                }
            }
        } else {
            None
        };
        let probe = match self.red_holds(mission, source, main, task, pushed_candidate.as_deref()) {
            RedHold::Held => return Err(()),
            RedHold::No => None,
            RedHold::Probe { scenario } => Some(scenario),
        };
        Ok((probe, pushed_candidate))
    }

    fn sweep_nodes(store: &PostgresStore) {
        remote::sync_failover_policy_from_env(store);
        match remote::sweep(store) {
            Ok(s) if s.waiting + s.fenced + s.lost > 0 => println!(
                "integrate: nodes swept: {} lease(s) waiting for a result, {} fenced, {} node(s) lost",
                s.waiting, s.fenced, s.lost
            ),
            Ok(_) => {}
            Err(e) => eprintln!("integrate: the nodes' sweep: {e}"),
        }
    }

    fn want_warm(&self, source: &str, commit: &str, scenarios: &Path) {
        if let Some(warms) = self.warms.borrow_mut().as_mut() {
            warms.want(warm::Want {
                source: source.to_string(),
                commit: commit.to_string(),
                scenarios: scenarios.to_path_buf(),
            });
        }
    }

    fn poll_warm(&self, store: &PostgresStore, stepped: bool) {
        let landed: Vec<warm::Want> = self
            .judge
            .landed
            .lock()
            .map(|mut l| l.drain(..).collect())
            .unwrap_or_default();
        if self.draining() {
            return;
        }
        let mut warms = self.warms.borrow_mut();
        let Some(warms) = warms.as_mut() else {
            return;
        };
        for want in landed {
            warms.want(want);
        }
        if let Some(source) = warms.lost_source().map(str::to_string)
            && stepped
        {
            match store.gated_missions().se().and_then(parse_gated_missions) {
                Ok(missions) => {
                    let live = missions.iter().any(|m| {
                        m.halted.is_none() && m.source.as_deref() == Some(source.as_str())
                    });
                    warms.want_lost(live, &|src: &str| source_head(src).map(|(_, c)| c));
                }
                Err(e) => eprintln!(
                    "integrate: the base warm a previous integrator's restart cut off on {source} \
                     waits: {e}"
                ),
            }
        }
        let root = self.judge.root.clone();
        let busy = |src: &str| self.running.borrow().iter().any(|g| g.source == src);
        warms.poll(&|want: &warm::Want| {
            let mirror = sources::ensure_mirror(&root, Some(&want.source)).ok()?;
            let dir = mirror.to_string_lossy();
            if git_has_commit(&dir, &want.commit) {
                return Some(mirror);
            }
            if busy(&want.source) || sources::refresh(&mirror, &want.source).is_err() {
                return None;
            }
            git_has_commit(&dir, &want.commit).then_some(mirror)
        });
    }

    fn pass(&self) -> Result<(), String> {
        self.unlanded.set(false);
        self.reap();
        let Some(store) = self.lock_store()? else {
            return Ok(());
        };
        let pass = self.pass_on(&store);
        if pass.is_err() && !store.integrator_holds_lock().unwrap_or(false) {
            self.held.borrow_mut().take();
        }
        pass
    }

    fn reap(&self) {
        let finished: Vec<Running> = {
            let mut running = self.running.borrow_mut();
            let (finished, still) = running
                .drain(..)
                .partition(|g: &Running| g.handle.is_finished());
            *running = still;
            finished
        };
        for gate in finished {
            self.join(gate);
        }
    }

    fn settle(&self) {
        let running: Vec<Running> = self.running.borrow_mut().drain(..).collect();
        for gate in running {
            self.join(gate);
        }
    }

    fn join(&self, gate: Running) {
        self.last_judged.borrow_mut().insert(gate.mission, now_ms());
        let kind = gate.kind();
        if gate.handle.join().is_err() {
            match kind {
                RunningKind::Owner(req) => eprintln!(
                    "integrate: the owner judging of request {req} on {} panicked; it is judged again",
                    gate.source
                ),
                RunningKind::Task(task) => eprintln!(
                    "integrate: mission {}: the judging of task {task} panicked; it is judged again",
                    gate.mission
                ),
            }
        }
    }

    fn busy(&self, mission: &Mission) -> bool {
        self.running.borrow().iter().any(|g| {
            g.mission == mission.id || mission.source.as_deref() == Some(g.source.as_str())
        })
    }

    /// Whether a landing error for `task_id` may be logged now. An unrecoverable `landing::land`
    /// error is retried every pass (~11 s); this bounds its log to once per 60 s per task.
    fn landing_log_allowed(&self, task_id: i64) -> bool {
        let mut backoff = self.landing_backoff.borrow_mut();
        let now = Instant::now();
        if backoff
            .get(&task_id)
            .is_some_and(|at| now.duration_since(*at) < LANDING_ERROR_LOG_COOLDOWN)
        {
            return false;
        }
        backoff.insert(task_id, now);
        true
    }

    /// A successful land clears the task's error backoff so the next failure logs immediately.
    fn landing_error_cleared(&self, task_id: i64) {
        self.landing_backoff.borrow_mut().remove(&task_id);
    }

    fn pass_on(&self, store: &Arc<PostgresStore>) -> Result<(), String> {
        self.unlanded.set(false);
        expire_holds(store)?;
        self.stop_withdrawn(store);
        let busy: HashSet<String> = self
            .running
            .borrow()
            .iter()
            .map(|g| g.source.clone())
            .collect();
        upstream::sync_upstream_sources(
            store,
            &self.judge.root,
            &busy,
            &mut self.upstream.borrow_mut(),
        );
        let (mut owner_moved, mut owner_judge, mut urgent) = (Vec::new(), Vec::new(), Vec::new());
        let pending = owner::apply_pending(
            store,
            &mut owner_moved,
            &busy,
            &mut self.owner.borrow_mut(),
            &mut owner_judge,
            &mut urgent,
        )?;
        self.stop_for(&urgent);
        if !matches!(self.judge.remote, remote::Route::Here) && !self.remote_reclaimed.replace(true)
        {
            remote::Primary::reclaim_orphans(store);
        }
        let steps = self.steps(store, &pending, &owner_moved, owner_judge);
        let mut sync_lines = Vec::new();
        self.reads.borrow_mut().sync_main(store, &mut sync_lines);
        for line in sync_lines {
            println!("{line}");
        }
        let upkeep = self.reads.borrow_mut().upkeep_due(store);
        if upkeep && let Some(read_map) = self.feature_sync {
            crate::feature_sync::sync(store);
            crate::objectives::frontier::plan_due(store, None, read_map);
        }
        self.poll_warm(store, steps.is_ok());
        Self::sweep_nodes(store);
        match auto_undegrade_nodes(store) {
            Ok(nodes) => {
                for (name, reason) in nodes {
                    println!(
                        "integrate: node {name} auto-undegraded ({reason}); it is schedulable again"
                    );
                }
            }
            Err(e) => eprintln!("integrate: node auto-undegrade: {e}"),
        }
        if upkeep {
            crate::agent_jobs::collect_from_env(store, &self.judge.root);
            crate::agent_jobs::recovery::step_from_env(store, &self.judge.root);
            crate::remote_redispatch::redispatch_revisions_from_env(
                store,
                &self.judge.root,
                &mut self.redispatch.borrow_mut(),
            );
            crate::agent_jobs::reconcile_dead_letter_alerts(store);
        } else {
            crate::agent_jobs::recovery::step_from_env(store, &self.judge.root);
            crate::agent_jobs::queue_admission_watch(store);
        }
        steps
    }

    fn stop_withdrawn(&self, store: &PostgresStore) {
        for gate in self.running.borrow().iter() {
            let RunningKind::Owner(req) = gate.kind() else {
                continue;
            };
            if !gate.handle.is_finished()
                && owner::ended(store, req).ok().flatten().as_deref() == Some(owner::WITHDRAWN)
                && gate.stop.stop(req, None)
            {
                println!(
                    "integrate: the owner withdrew request {req} on {}: its owner judging is stopped",
                    gate.source
                );
            }
        }
    }

    fn stop_for(&self, urgent: &[owner::Request]) {
        for req in urgent {
            for gate in self.running.borrow().iter() {
                if gate.source == req.source
                    && let RunningKind::Task(task) = gate.kind()
                    && gate.stop.stop(req.id, req.reason.clone())
                {
                    println!(
                        "integrate: the owner's urgent landing of {} on {} (request {}) stops the \
                         judging of task {} (mission {}): discarded, judged again on the new main",
                        req.commit, req.source, req.id, task, gate.mission
                    );
                }
            }
        }
    }

    fn steps(
        &self,
        store: &Arc<PostgresStore>,
        pending: &HashMap<String, i64>,
        owner_moved: &[(String, String)],
        owner_judge: Vec<owner::Request>,
    ) -> Result<(), String> {
        let mut cache = self.reads.borrow_mut();
        let (missions, fresh) = cache.missions(store)?;
        let live_tasks: HashSet<i64> = missions
            .iter()
            .flat_map(|m| m.tasks.iter().map(|t| t.id))
            .collect();
        self.silent_repeats.prune(&live_tasks);
        self.adopt(store, missions);
        for (source, to) in owner_moved {
            if let Some(m) = missions
                .iter()
                .find(|m| m.halted.is_none() && m.source.as_deref() == Some(source.as_str()))
            {
                self.want_warm(source, to, &pinned(Path::new(&m.gate)));
            }
        }
        let mut moved = HashSet::new();
        let mut ready = Vec::new();
        for mission in missions {
            let source = mission.source.clone();
            let landing = mission.halted.is_none() && mission.landing().is_some();
            if source.as_ref().is_some_and(|s| moved.contains(s)) {
                if landing {
                    self.unlanded.set(true);
                }
                continue;
            }
            match self.mission(store, missions, mission, pending, &mut ready, fresh) {
                Ok(true) => {
                    if landing {
                        self.unlanded.set(true);
                    }
                    if let Some(source) = source {
                        moved.insert(source);
                    }
                }
                Ok(false) => {}
                Err(e) => {
                    if landing {
                        self.unlanded.set(true);
                    }
                    // A stuck landing task is retried every pass; throttle its identical error log.
                    let log_due = mission
                        .landing()
                        .is_none_or(|task| self.landing_log_allowed(task.id));
                    if log_due {
                        eprintln!("integrate: mission {}: {e}", mission.id);
                    }
                }
            }
        }
        ready.retain(|c| !moved.contains(&c.source));
        let at_once = gates_at_once(
            missions.iter().filter_map(|m| {
                Some((
                    m.source.clone()?,
                    self.shares_server_here(&pinned(Path::new(&m.gate))),
                ))
            }),
            self.gates,
        );
        if self.draining() {
            return Ok(());
        }
        for req in owner_judge {
            if !moved.contains(&req.source) {
                self.start_owner(store, missions, req, at_once);
            }
        }
        self.start_ready(store, ready, at_once);
        Ok(())
    }

    fn adopt(&self, store: &Arc<PostgresStore>, missions: &[Mission]) {
        let owned: HashSet<String> = self
            .running
            .borrow()
            .iter()
            .map(|g| g.judging.clone())
            .collect();
        for left in judging::left(&self.judge.root, &owned) {
            let id = left.judging.id().to_string();
            if left.gate.is_some() && !self.judge.remote.judges_here() {
                println!(
                    "integrate: judging {id} left by an earlier integrator: no gate is judged on \
                     this host; its gate is stopped"
                );
                left.judging.abandon();
                continue;
            }
            match Self::adoption(missions, &left) {
                Ok(Some(adopted)) => {
                    if self.backs_off(&adopted.mission, &adopted.task).is_some() {
                        println!(
                            "integrate: judging {id} left by an earlier integrator: task {} is \
                             inside its recorded backoff; the leftover gate is stopped and the \
                             task waits for its due time",
                            adopted.task.id
                        );
                        left.judging.abandon();
                        continue;
                    }
                    if let Err(e) = self.start_adopted(store, left, adopted) {
                        eprintln!("integrate: adopt judging {id}: {e}");
                    }
                }
                Ok(None) => left.judging.abandon(),
                Err(why) => {
                    println!("integrate: judging {id} left by an earlier integrator: {why}");
                    left.judging.abandon();
                }
            }
        }
    }

    fn adoption(missions: &[Mission], left: &judging::Left) -> Result<Option<Adoption>, String> {
        let Some(gate) = &left.gate else {
            return Ok(None);
        };
        let described = left
            .described
            .as_ref()
            .ok_or("its judging.json cannot be read; its gate is stopped")?;
        let version = described["version"].as_u64();
        if version != Some(judging::VERSION) {
            return Err(format!(
                "its judging.json is version {version:?}, this integrator reads {}; its gate is stopped",
                judging::VERSION
            ));
        }
        if described["kind"] != "task" {
            return Err(
                "an owner's judging is judged again from its request; its gate is stopped"
                    .to_string(),
            );
        }
        let field = |name: &str| {
            described[name]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("its judging.json names no {name}; its gate is stopped"))
        };
        let number = |name: &str| {
            described[name]
                .as_i64()
                .ok_or_else(|| format!("its judging.json names no {name}; its gate is stopped"))
        };
        let (mission_id, task_id) = (number("mission")?, number("task")?);
        let mission = missions
            .iter()
            .find(|m| m.id == mission_id)
            .ok_or_else(|| format!("mission {mission_id} is gone; its gate is stopped"))?;
        let revision = number("revision")?;
        let task = mission
            .tasks
            .iter()
            .find(|t| t.id == task_id && t.state == TaskState::Reported && i64::from(t.revisions) == revision)
            .ok_or_else(|| {
                format!(
                    "task {task_id} no longer waits for this judging (revision {revision}); its gate is stopped"
                )
            })?;
        let started_ms = gate::UnitRun::read(gate).map_or_else(now_ms, |r| r.started_ms);
        let mut gated = mission.clone();
        gated.gate = field("scenarios")?;
        gated.scenarios_now = serde_json::from_value(described["scenario_names"].clone())
            .ok()
            .flatten();
        Ok(Some(Adoption {
            mission: gated,
            task: task.clone(),
            source: field("source")?,
            main: field("base")?,
            count: u32::try_from(number("count")?).unwrap_or(0),
            shares_server: described["shares_server"].as_bool().unwrap_or(true),
            jobs: described["jobs"]
                .as_u64()
                .and_then(|j| usize::try_from(j).ok()),
            gate: gate.clone(),
            adopted: Adopted {
                candidate: field("candidate")?,
                branch: field("branch")?,
                started_ms,
            },
        }))
    }

    fn spawn_running(
        &self,
        meta: SpawnMeta,
        stop: Arc<Stop>,
        work: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        let halt = Arc::new(gate::Halt::default());
        let (thread_halt, thread_stop) = (Arc::clone(&halt), Arc::clone(&stop.flag));
        let handle = std::thread::Builder::new()
            .name(meta.thread_name)
            .stack_size(GATE_THREAD_STACK_BYTES)
            .spawn(move || {
                gate::halt_with(thread_halt);
                gate::stop_with(thread_stop);
                work();
            })
            .map_err(|e| format!("{}: {e}", meta.error_context))?;
        self.running.borrow_mut().push(Running {
            mission: meta.mission,
            source: meta.source,
            task: meta.task,
            shares_server: meta.shares_server,
            jobs: meta.jobs.unwrap_or(0),
            owner: meta.owner,
            stop,
            halt,
            judging: meta.judging_id,
            handle,
        });
        Ok(())
    }

    fn spawn_task_judging(
        &self,
        store: &Arc<PostgresStore>,
        task_args: (Mission, Task, PathBuf, String, String, u32, Option<usize>),
        shares_server: bool,
        pinned_candidate: Option<String>,
        adopted: Option<Adopted>,
        judging_ctx: (judging::Judging, Option<PathBuf>),
    ) -> Result<String, String> {
        let (mission, task, mirror, source, main, count, jobs) = task_args;
        let (task_id, mission_id) = (task.id, mission.id);
        let mut judge = self.judge.clone();
        let stop = Arc::new(Stop::default());
        judge.stop = Some(Arc::clone(&stop));
        let is_adopted = adopted.is_some();
        judge.adopted = adopted;
        let (judging, adopted_gate) = judging_ctx;
        let judging_id = judging.id().to_string();
        let (store, source_owned, silent) = (
            Arc::clone(store),
            source.clone(),
            Arc::clone(&self.silent_repeats),
        );
        let (backoff_base, host_cap) = (self.judge.host.backoff, self.judge.host.cap);
        let run = move || {
            let env = OutcomeEnv {
                store: &store,
                task: &task,
                main: &main,
                mission: mission.id,
                silent: &silent,
                backoff_base,
                host_cap,
                scenarios: count,
                scenario_names: mission.scenarios_now.as_deref().unwrap_or_default(),
            };
            judged_or_aborted(&env, || {
                judge.judge(
                    &JudgeTask {
                        store: &store,
                        mirror: &mirror,
                        source: &source_owned,
                        main: &main,
                        mission: &mission,
                        count,
                        task: &task,
                        jobs,
                    },
                    pinned_candidate.as_deref(),
                )
            });
        };
        let kind_word = if is_adopted { "adopted " } else { "" };
        self.spawn_running(
            SpawnMeta {
                mission: mission_id,
                source,
                task: task_id,
                owner: None,
                shares_server,
                jobs,
                judging_id: judging_id.clone(),
                thread_name: format!("gate-{task_id}"),
                error_context: format!("start the {kind_word}judging of task {task_id}"),
            },
            stop,
            move || match adopted_gate {
                Some(gate) => judging.run_adopted(gate, run),
                None => judging.run(run),
            },
        )?;
        Ok(judging_id)
    }

    fn start_adopted(
        &self,
        store: &Arc<PostgresStore>,
        left: judging::Left,
        adoption: Adoption,
    ) -> Result<(), String> {
        let Adoption {
            mission,
            task,
            source,
            main,
            count,
            shares_server,
            jobs,
            gate,
            adopted,
        } = adoption;
        let mirror = sources::ensure_mirror(&self.judge.root, Some(&source)).se()?;
        let (task_id, mission_id) = (task.id, mission.id);
        let judging_id = self.spawn_task_judging(
            store,
            (mission, task, mirror, source, main, count, jobs),
            shares_server,
            None,
            Some(adopted),
            (left.judging, Some(gate)),
        )?;
        println!(
            "integrate: mission {mission_id}: adopted the judging of task {task_id} ({judging_id}) \
             an earlier integrator left: its gate is not started again"
        );
        Ok(())
    }

    fn shares_server_here(&self, gate: &Path) -> bool {
        self.judge.remote.judges_here()
            && needs_test_database(gate)
            && gate::on_shared_server(&self.judge.gate_env)
    }

    fn cpu_here(&self) -> Option<&gate::Cpu> {
        self.cpu
            .as_ref()
            .filter(|_| self.judge.remote.judges_here())
    }

    fn check_gate_room(
        &self,
        shares_server: bool,
        running: usize,
        at_once: usize,
    ) -> Result<Option<usize>, (Wait, String)> {
        if waits_for_gate(shares_server, running, self.gates) {
            return Err((
                Wait::Gate,
                format!("a gate ({running} of {} running)", self.gates),
            ));
        }
        let Some(cpu) = self.cpu_here() else {
            return Ok(None);
        };
        let jobs = cpu.jobs_for(shares_server, at_once);
        let busy: usize = self.running.borrow().iter().map(|g| g.jobs).sum();
        if !cpu.fits(busy, jobs) {
            return Err((
                Wait::Cpu,
                format!(
                    "CPU room: its gate's {jobs} jobs, the running gates' {busy} and the {} cores \
                     kept for the workers (SPAWN_GATE_WORKER_CORES) exceed the {} cores",
                    cpu.reserved, cpu.cores
                ),
            ));
        }
        Ok(Some(jobs))
    }

    fn start_owner(
        &self,
        store: &Arc<PostgresStore>,
        missions: &[Mission],
        request: owner::Request,
        at_once: usize,
    ) {
        let said = format!(
            "integrate: the owner's landing of {} on {} (request {})",
            request.commit, request.source, request.id
        );
        if self
            .running
            .borrow()
            .iter()
            .any(|g| g.source == request.source)
        {
            return;
        }
        let Some(mission) = missions
            .iter()
            .find(|m| m.halted.is_none() && m.source.as_deref() == Some(request.source.as_str()))
        else {
            if self.owner.borrow_mut().said.insert(request.id) {
                println!("{said} waits: no mission on its source that is not halted judges it");
            }
            return;
        };
        let mut gated = mission.clone();
        gated.gate = pinned(Path::new(&mission.gate))
            .to_string_lossy()
            .into_owned();
        let shares_server = self.shares_server_here(Path::new(&gated.gate));
        let running = self.shared_running();
        let jobs = match self.check_gate_room(shares_server, running, at_once) {
            Ok(jobs) => jobs,
            Err((_, wait)) => {
                if self.owner.borrow_mut().said.insert(request.id) {
                    println!("{said} waits for {wait}");
                }
                return;
            }
        };
        let mirror = match sources::ensure_mirror(&self.judge.root, Some(&request.source)) {
            Ok(m) => m,
            Err(e) => return eprintln!("{said}: {e}"),
        };
        self.owner.borrow_mut().said.remove(&request.id);
        let (store, source, id, mission_id, reason) = (
            Arc::clone(store),
            request.source.clone(),
            request.id,
            mission.id,
            request.reason.clone(),
        );
        let judging = match judging::Judging::create(
            &self.judge.root,
            &json!({"kind": "owner", "mission": mission_id, "request": id, "source": source,
                    "shares_server": shares_server, "jobs": jobs,
                    "gate": pinned(&resolve_gate_script(&self.judge.gate, Path::new(&gated.gate))),
                    "scenarios": gated.gate}),
            self.judge.units,
        ) {
            Ok(j) => j,
            Err(e) => return eprintln!("integrate: start the owner judging of request {id}: {e}"),
        };
        let judge = self.judge.clone();
        let backoff = Arc::clone(&self.owner.borrow().backoff);
        let judging_id = judging.id().to_string();
        if let Err(e) = self.spawn_running(
            SpawnMeta {
                mission: mission_id,
                source: source.clone(),
                task: 0,
                owner: Some(id),
                shares_server,
                jobs,
                judging_id,
                thread_name: format!("owner-gate-{id}"),
                error_context: format!("start the owner judging of request {id}"),
            },
            Arc::new(Stop::default()),
            move || {
                judging.run(|| {
                    let judged = judge.judge_owner(&store, &mirror, &gated, &request, jobs);
                    owner::judged(&store, id, &said, judged, &backoff, judge.host.backoff);
                });
            },
        ) {
            return eprintln!("integrate: {e}");
        }
        println!(
            "integrate: judging the owner's landing of request {id} on {source} ({} of {} gates){}",
            running + usize::from(shares_server),
            self.gates,
            reason.map(|r| format!(": {r}")).unwrap_or_default()
        );
    }

    fn shared_scenario_dirs(
        store: &PostgresStore,
        missions: &[Mission],
        source: &str,
        mirror: &Path,
        main: &str,
    ) -> Result<Option<Vec<PathBuf>>, String> {
        let mut shared: Vec<&Mission> = missions
            .iter()
            .filter(|m| m.source.as_deref() == Some(source) && m.halted.is_none())
            .collect();
        shared.sort_by_key(|m| m.id);
        let mut dirs = Vec::with_capacity(shared.len());
        for m in shared {
            let dir = pinned(Path::new(&m.gate));
            if gate::scenario_names(&dir)?.is_empty() {
                println!(
                    "integrate: mission {}: red retirement on source {source} skipped: the \
                     scenarios dir {} has no readable scenario files",
                    m.id,
                    dir.display()
                );
                return Ok(None);
            }
            if controller_commit(&dir).is_some() {
                match controller_behind(mirror, &dir, main, |c| commit_now(store, mirror, c).se())?
                {
                    ControllerLag::No => {}
                    ControllerLag::Behind(controller) => {
                        println!(
                            "integrate: mission {}: red retirement on source {source} blocked: \
                             its controller {} in {} is behind the judged main {} (a newer \
                             controller may add the check)",
                            m.id,
                            short_commit(&controller),
                            dir.display(),
                            short_commit(main)
                        );
                        return Ok(None);
                    }
                    ControllerLag::Unknown(why) => {
                        println!(
                            "integrate: mission {}: red retirement on source {source} blocked: \
                             the controller commit in {} cannot be compared with main: {why}",
                            m.id,
                            dir.display()
                        );
                        return Ok(None);
                    }
                }
            }
            dirs.push(dir);
        }
        Ok(Some(dirs))
    }

    fn retire_missing_red_check(
        store: &Arc<PostgresStore>,
        missions: &[Mission],
        current: &Mission,
        source: &str,
        judgeable: Option<&(PathBuf, String)>,
        reds: &[SourceRedEpisode],
    ) -> Result<bool, String> {
        let Some((mirror, main)) = judgeable.filter(|_| !reds.is_empty()) else {
            return Ok(false);
        };
        let Some(dirs) = Self::shared_scenario_dirs(store, missions, source, mirror, main)? else {
            return Ok(false);
        };
        let mut retired_any = false;
        for red in reds {
            let check = red.scenario.as_str();
            if !gate::is_check_name(check) {
                continue;
            }
            let mut present = false;
            for dir in &dirs {
                match std::fs::metadata(dir.join(check)) {
                    Ok(_) => {
                        present = true;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        eprintln!(
                            "integrate: mission {}: stat {} for red check {check} failed: \
                             {e}; not retiring (fail-closed)",
                            current.id,
                            dir.join(check).display()
                        );
                        return Ok(false);
                    }
                }
            }
            if present {
                continue;
            }
            store
                .integrator_record(&json!({
                    "type": "source.main_green",
                    "source": source,
                    "main": red.main,
                    "scenario": check,
                    "mission": current.id,
                    "retired": true,
                    "reason": "scenario_retired",
                }))
                .se()?;
            println!(
                "integrate: mission {}: retired scenario {check} (red main {}) no longer exists \
                 in any shared mission on source {source}: cleared its red (issue #523)",
                current.id,
                short_commit(&red.main)
            );
            retired_any = true;
        }
        Ok(retired_any)
    }

    fn advance_mission_source(
        &self,
        store: &Arc<PostgresStore>,
        missions: &[Mission],
        mission: &Mission,
        source: &str,
        scenarios: &Path,
        pending: &HashMap<String, i64>,
    ) -> Result<SourceStep, String> {
        if self.busy(mission) {
            return Ok(SourceStep::Continue {
                judgeable: None,
                held: false,
            });
        }
        let mirror = sources::ensure_mirror(&self.judge.root, Some(source)).se()?;
        let mut held = false;
        if let Some(task) = mission.landing() {
            match land(store, &self.judge.root, &mirror, source, task) {
                Ok(landed) => {
                    self.landing_error_cleared(task.id);
                    match landed {
                        Landing::Held(_) => held = true,
                        Landing::PendingUpstreamPr { url } => {
                            self.wait_once(task.id, Wait::UpstreamPr, || {
                                format!(
                                    "integrate: mission {}: task {} waits for upstream PR {url}",
                                    mission.id, task.id
                                )
                            });
                            return Ok(SourceStep::Done(false));
                        }
                        Landing::Landed => {
                            self.wait_over(task.id);
                            if let Some(candidate) = task.candidate.as_deref() {
                                self.want_warm(source, candidate, scenarios);
                            }
                            return Ok(SourceStep::Done(true));
                        }
                        Landing::Stale | Landing::Gone => {
                            self.wait_over(task.id);
                            return Ok(SourceStep::Done(true));
                        }
                    }
                }
                Err(LandError::Transient(e)) => return Err(e),
                Err(LandError::Cryptographic(reason)) => {
                    eprintln!(
                        "integrate: mission {}: task {} permanent verify_chain refusal: {reason}; rejecting out of landing",
                        mission.id, task.id
                    );
                    if let Some(_hold) = store.landing_hold(task.id).se()? {
                        record_gated(
                            store,
                            &json!({
                                "type": "task.gated", "id": task.id, "verdict": "rejected",
                                "refusal_kind": "landing_infra", "gate_ms": 0,
                                "revision": task.revisions, "base": task.base, "candidate": task.candidate,
                                "note": reason, "reason": reason, "log": "",
                            }),
                        )?;
                    }
                    self.landing_error_cleared(task.id);
                    self.wait_over(task.id);
                    return Ok(SourceStep::Done(true));
                }
            }
        }
        let judgeable = if let Some((other, task)) = landing_elsewhere(missions, mission) {
            println!(
                "integrate: mission {}: waits for task {task} of mission {other} to land on its source",
                mission.id
            );
            None
        } else {
            match read_main(store, mission, source, &mirror, pending)? {
                Reading::Judge(main) => Some((mirror, main)),
                Reading::Nothing => None,
                Reading::Halted => return Ok(SourceStep::Done(false)),
            }
        };
        Ok(SourceStep::Continue { judgeable, held })
    }

    fn maybe_auto_resume(&self, store: &PostgresStore, mission: &Mission) -> Result<bool, String> {
        maybe_auto_resume_abort_halt(store, mission, &mut self.exhausted_halt_logged.borrow_mut())
    }

    fn mission(
        &self,
        store: &Arc<PostgresStore>,
        missions: &[Mission],
        mission: &Mission,
        pending: &HashMap<String, i64>,
        ready: &mut Vec<Ready>,
        fresh: bool,
    ) -> Result<bool, String> {
        if mission.halted.is_some() {
            return self.maybe_auto_resume(store, mission);
        }
        self.exhausted_halt_logged.borrow_mut().remove(&mission.id);
        let scenarios = pinned(Path::new(&mission.gate));
        let names = gate::scenario_names(&scenarios)?;
        let count = u32::try_from(names.len()).unwrap_or(u32::MAX);
        if let Some(reason) = halt_reason(mission, count) {
            let gone = (floor_reason(mission, count).as_ref() == Some(&reason))
                .then(|| floor_gone(mission, &names))
                .flatten();
            return halt_naming(store, mission, &reason, gone).map(|()| false);
        }
        let aborted = Self::enforce_budget(store, mission)?;
        let Some(source) = mission.source.as_deref() else {
            return Ok(false);
        };
        if let Some(reason) = unlandable(source) {
            return halt_naming(store, mission, &reason, None).map(|()| false);
        }
        let (judgeable, held) = match self
            .advance_mission_source(store, missions, mission, source, &scenarios, pending)?
        {
            SourceStep::Done(moved) => return Ok(moved),
            SourceStep::Continue { judgeable, held } => (judgeable, held),
        };
        let mut settled: BTreeSet<i64> = aborted.into_iter().collect();
        settled.extend(
            self.running
                .borrow()
                .iter()
                .filter(|g| g.mission == mission.id)
                .filter_map(|g| g.kind().task()),
        );
        if fresh
            && mission.state != MissionState::Done
            && !mission.paused
            && let Err(e) =
                objectives::assign_next(store, Some(self.judge.root.as_path()), mission, &settled)
        {
            eprintln!("integrate: mission {}: {e}", mission.id);
        }
        if held {
            return Ok(false);
        }
        let reds: Vec<SourceRedEpisode> =
            serde_json::from_value(store.source_reds_for_source(source).se()?).se()?;
        if Self::retire_missing_red_check(
            store,
            missions,
            mission,
            source,
            judgeable.as_ref(),
            &reds,
        )? {
            return Ok(true);
        }
        let Some((mirror, main)) = judgeable else {
            return Ok(false);
        };
        self.parked(store, mission, source, &mirror)?;
        let task_bands = mission_task_bands(mission, Some(self.judge.root.as_path()));
        for task in mission.ready_in_fairness_order_with_priorities(&task_bands) {
            if self.backs_off(mission, task).is_some() {
                continue;
            }
            let Ok((probe, pushed_candidate)) =
                self.red_probe_decision(store, mission, source, &main, task, &mirror)
            else {
                continue;
            };
            if self.controller_behind(store, mission, task, source, &mirror, &scenarios)?
                || self.nightly_holds(mission, task, source)
            {
                return Ok(false);
            }
            let mut gated = mission.clone();
            gated.gate = scenarios.to_string_lossy().into_owned();
            gated.scenarios_now = Some(names);
            let priority_band = task_bands
                .get(&task.id)
                .copied()
                .unwrap_or(spawn_core::feature_priority::PriorityBand::P2);
            ready.push(Ready {
                mission: mission.id,
                source: source.to_string(),
                mirror,
                main,
                gated,
                count,
                task: task.clone(),
                priority_band,
                probe,
                candidate: pushed_candidate,
            });
            break;
        }
        Ok(false)
    }

    fn admit_pregate(
        &self,
        candidate: &Ready,
        shares_server: bool,
        running: usize,
        remote_nodes: Option<&[pregate::PreGateNode]>,
    ) -> bool {
        let remote_required = remote_nodes.is_some();
        let inflight = if remote_required {
            self.running.borrow().len()
        } else if shares_server {
            running
        } else {
            0
        };
        let base_matches_main = match main_moved(&candidate.source, &candidate.main) {
            Ok(Some(moved_to)) => {
                println!(
                    "integrate: mission {}: task {} waits: base {} is stale (main moved to {})",
                    candidate.mission,
                    candidate.task.id,
                    short_commit(&candidate.main),
                    short_commit(&moved_to)
                );
                false
            }
            Ok(None) | Err(_) => true,
        };
        let require_idle_node =
            remote_required && inflight > 0 && remote_nodes.is_some_and(|n| !n.is_empty());
        let admission = pregate::evaluate_admission(
            inflight,
            self.gates,
            require_idle_node,
            remote_nodes.unwrap_or(&[]),
            base_matches_main,
            true,
        );
        if admission == PregateVerdict::Admit {
            return true;
        }
        if let Some(reason) = pregate::admission_wait_reason(admission, inflight, self.gates) {
            self.wait_once(candidate.task.id, Wait::Gate, || {
                format!(
                    "integrate: mission {}: task {} waits for {reason}",
                    candidate.mission, candidate.task.id
                )
            });
        }
        false
    }

    fn start_ready(&self, store: &Arc<PostgresStore>, mut ready: Vec<Ready>, at_once: usize) {
        let since = |c: &Ready| {
            let ended = self
                .last_judged
                .borrow()
                .get(&c.mission)
                .copied()
                .unwrap_or(0);
            c.task.updated_at_ms.max(ended)
        };
        ready.sort_by_key(|c| {
            let repair = u8::from(!(c.gated.red.is_some() && c.task.is_main_green_repair()));
            let wait_ms = c
                .gated
                .now_ms
                .map_or(0, |now| now.saturating_sub(since(c)).max(0));
            (
                repair,
                c.priority_band.aged(wait_ms).queue_rank(),
                since(c),
                c.task.id,
            )
        });
        let pregate_nodes: Option<Vec<pregate::PreGateNode>> = if matches!(
            &self.judge.remote,
            remote::Route::Nodes(p) if p.settings.fallback == remote::Fallback::RemoteRequired
        ) {
            Some(
                store
                    .nodes_v1()
                    .ok()
                    .map(|rows| rows.iter().map(pregate::node_from_v1).collect())
                    .unwrap_or_default(),
            )
        } else {
            None
        };
        for candidate in ready {
            if self
                .running
                .borrow()
                .iter()
                .any(|g| g.mission == candidate.mission || g.source == candidate.source)
            {
                continue;
            }
            let shares_server = self.shares_server_here(Path::new(&candidate.gated.gate));
            let running = self.shared_running();
            if !self.admit_pregate(&candidate, shares_server, running, pregate_nodes.as_deref()) {
                continue;
            }
            let jobs = match self.check_gate_room(shares_server, running, at_once) {
                Ok(jobs) => jobs,
                Err((wait_kind, reason)) => {
                    self.wait_once(candidate.task.id, wait_kind, || {
                        format!(
                            "integrate: mission {}: task {} waits for {reason}",
                            candidate.mission, candidate.task.id
                        )
                    });
                    continue;
                }
            };
            self.wait_over(candidate.task.id);
            let mission = candidate.mission;
            if let Err(e) = self.start_judging(store, candidate, running, shares_server, jobs) {
                eprintln!("integrate: mission {mission}: {e}");
            }
        }
    }

    fn start_judging(
        &self,
        store: &Arc<PostgresStore>,
        candidate: Ready,
        running: usize,
        shares_server: bool,
        jobs: Option<usize>,
    ) -> Result<(), String> {
        let Ready {
            mission: mission_id,
            source,
            mirror,
            main,
            gated,
            count,
            task,
            priority_band: _,
            probe,
            candidate: pinned_candidate,
        } = candidate;
        if let Some(red) = probe.as_deref() {
            if let Err(e) = store.integrator_record(&json!({
                "type": "source.main_probe", "source": source, "main": main,
                "scenario": red, "task": task.id, "mission": mission_id,
                "probe_ms": self.red_probe_ms, "candidate": pinned_candidate,
            })) {
                println!(
                    "integrate: mission {mission_id}: no probe of {source}'s red main now: {e}"
                );
                return Ok(());
            }
            println!(
                "integrate: mission {mission_id}: main of {source} is red on {red}; task {} is \
                 judged anyway, a probe",
                task.id
            );
        }
        let task_id = task.id;
        let judging = judging::Judging::create(
            &self.judge.root,
            &json!({"kind": "task", "mission": mission_id, "task": task_id,
                    "revision": task.revisions, "source": source, "base": main,
                    "count": count, "shares_server": shares_server, "jobs": jobs,
                    "gate": pinned(&resolve_gate_script(&self.judge.gate, Path::new(&gated.gate))),
                    "scenarios": gated.gate, "scenario_names": gated.scenarios_now,
                    "probe": probe.is_some()}),
            self.judge.units,
        )
        .ctx(format_args!("start the judging of task {task_id}"))?;
        self.spawn_task_judging(
            store,
            (gated, task, mirror, source, main, count, jobs),
            shares_server,
            pinned_candidate,
            None,
            (judging, None),
        )?;
        if shares_server {
            println!(
                "integrate: mission {mission_id}: judging task {task_id} ({} of {} gates)",
                running + 1,
                self.gates
            );
        } else {
            println!(
                "integrate: mission {mission_id}: judging task {task_id} (not on the shared \
                 test server: beside the {running} of {} gates)",
                self.gates
            );
        }
        Ok(())
    }

    fn enforce_budget(store: &PostgresStore, mission: &Mission) -> Result<Vec<i64>, String> {
        let Some(budget) = &mission.budget else {
            return Ok(Vec::new());
        };
        let mut over = Vec::new();
        let now = now_ms();
        let gap_ms = budget_gap(crate::config::env_value("SPAWN_BUDGET_GAP_SECS").as_deref())
            .as_millis()
            .try_into()
            .unwrap_or(i64::MAX);
        for task in &mission.tasks {
            let (TaskState::Delivered, Some(at)) = (task.state, task.delivered_at_ms) else {
                continue;
            };
            let events = store.session_activity(&task.session_id, at).se()?;
            let calls = events
                .iter()
                .filter(|e| e.name == "tool.started")
                .count()
                .try_into()
                .unwrap_or(i64::MAX);
            let active = active_ms(at, now, &events, gap_ms, |from, to| {
                store.fleet_alive_ms(from, to, gap_ms).se()
            })?;
            let Some(reason) = over_budget(budget, active, calls) else {
                continue;
            };
            stop_worker(store, task, "integrate-abort")?;
            let (branch, commit, diff) = match kept_work(store, mission, task)? {
                Kept::Waiting => continue,
                Kept::Work {
                    branch,
                    commit,
                    diff,
                } => (branch, Some(commit), diff),
                Kept::Lost { branch } => (branch, None, String::new()),
            };
            let mut overrun = json!({
                "type": "task.over_budget", "id": task.id, "reason": reason,
                "tool_calls": calls, "elapsed_ms": active, "budget": budget.clone(),
                "measure": objectives::ACTIVE_MEASURE, "branch": branch,
            });
            if let Some(commit) = &commit {
                overrun["commit"] = json!(commit);
            } else {
                overrun["pushed"] = json!(false);
            }
            if !diff.is_empty() {
                overrun["diff"] = json!(diff);
            }
            if let Some(continues) = task.continues {
                overrun["continues"] = json!(continues);
                if store
                    .overrun_at(continues)
                    .se()?
                    .is_some_and(|at| mission.configured_ms.is_none_or(|c| c <= at))
                {
                    overrun["chain"] = json!(true);
                }
            }
            if let Some(objective) = task.objective {
                overrun["objective"] = json!(objective);
            }
            record(store, &overrun)?;
            println!(
                "integrate: task {} over its budget, its work kept on {branch}: {reason}",
                task.id
            );
            if commit.is_none() {
                eprintln!(
                    "integrate: task {}: its work never reached {branch} (the push failed): its \
                     next task is told so",
                    task.id
                );
            }
            over.push(task.id);
        }
        Ok(over)
    }
}

enum SourceStep {
    Done(bool),
    Continue {
        judgeable: Option<(PathBuf, String)>,
        held: bool,
    },
}

enum JudgeBranchPin {
    TrackingRef {
        ref_name: String,
        tip_oid: spawn_cas::GitOid,
    },
    PublicRef {
        ref_name: String,
        tip_oid: spawn_cas::GitOid,
    },
}

pub(super) enum D6SnapshotLookup {
    Found(spawn_host::LedgerSnapshot),
    NotInD6,
}

enum JudgeD6Side {
    FoundComplete(spawn_host::LedgerSnapshot),
    NotInD6,
    MissingCasObject(String),
}

struct JudgeTask<'a> {
    store: &'a Arc<PostgresStore>,
    mirror: &'a Path,
    source: &'a str,
    main: &'a str,
    mission: &'a Mission,
    count: u32,
    task: &'a Task,
    jobs: Option<usize>,
}

struct GateRunSpec<'a> {
    scenarios: &'a Path,
    scenario: Option<&'a Path>,
    gate_env: &'a [(String, String)],
    test_database: bool,
}

#[derive(Default)]
struct VerdictMeta {
    flakes: Vec<String>,
    red_scenarios: Vec<String>,
    quarantined: Vec<String>,
    passed: Vec<String>,
    reused: Vec<String>,
    verified_tests: Vec<String>,
    impacted_crates: Vec<String>,
    changed_paths: Vec<String>,
}

struct VerdictSink<'a> {
    judge: &'a Judge,
    req: &'a JudgeTask<'a>,
    repo: &'a LocalWorkspaceStore,
    probe: bool,
    moved: OnceCell<Result<Option<String>, String>>,
    bound: RefCell<Option<(Value, Value)>>,
    known: RefCell<Value>,
    head_inputs: RefCell<Option<Value>>,
    gate_ms: Cell<Option<i64>>,
    meta: RefCell<VerdictMeta>,
}

impl<'a> VerdictSink<'a> {
    fn new(judge: &'a Judge, req: &'a JudgeTask<'a>, repo: &'a LocalWorkspaceStore) -> Self {
        let probe = req.mission.red.as_ref().is_some_and(|r| r.main == req.main);
        Self {
            judge,
            req,
            repo,
            probe,
            moved: OnceCell::new(),
            bound: RefCell::new(None),
            known: RefCell::new(inputs::known(Some(req.main), None)),
            head_inputs: RefCell::new(None),
            gate_ms: Cell::new(None),
            meta: RefCell::new(VerdictMeta::default()),
        }
    }

    fn add_gate_ms(&self, ms: i64) {
        let clamped = ms.max(0);
        self.gate_ms.set(Some(
            self.gate_ms.get().unwrap_or(0).saturating_add(clamped),
        ));
    }

    fn set_hygiene(&self, impacted: Vec<String>, changed_paths: Vec<String>) {
        let mut meta = self.meta.borrow_mut();
        meta.impacted_crates = impacted;
        meta.changed_paths = changed_paths;
    }

    fn stamp_gate_ms(&self, verdict: &str, rec: &mut Value) {
        if rec.get("gate_ms").is_some() {
            return;
        }
        if let Some(ms) = self.gate_ms.get() {
            if matches!(verdict, "accepted" | "rejected" | "host_fault" | "aborted") {
                rec["gate_ms"] = json!(ms.max(0));
            }
        } else if matches!(verdict, "host_fault" | "aborted") {
            rec["gate_ms"] = json!(0);
        }
    }

    fn main_now(&self) -> Result<Option<String>, String> {
        self.moved
            .get_or_init(|| main_moved(self.req.source, self.req.main))
            .clone()
    }

    fn record_verdict_fields(&self, verdict: &str, rec: &mut Value) {
        self.stamp_gate_ms(verdict, rec);
        let meta = self.meta.borrow();
        for (key, list) in [
            ("flakes", &meta.flakes),
            ("quarantined", &meta.quarantined),
            ("passed", &meta.passed),
            ("reused", &meta.reused),
            ("verified_tests", &meta.verified_tests),
            ("impacted_crates", &meta.impacted_crates),
            ("main_red_scenarios", &meta.red_scenarios),
        ] {
            if !list.is_empty() {
                rec[key] = json!(list);
            }
        }
        if self.probe {
            rec["probe"] = json!(true);
        }
        let (inputs, env) = self
            .bound
            .borrow()
            .clone()
            .unwrap_or_else(|| (self.known.borrow().clone(), Value::Null));
        rec["inputs"] = inputs;
        rec["env"] = env;
        if let Some(head) = self.head_inputs.borrow().clone() {
            rec["head_inputs"] = head;
        }
    }

    fn finish_stale(&self, mut stale: Value, extra: &Value, detail: &str) -> Result<(), String> {
        let (task, mission, count) = (self.req.task, self.req.mission, self.req.count);
        let cand = self.known.borrow()["candidate"]
            .as_str()
            .map(str::to_string);
        extend_json(
            &mut stale,
            &json!({
                "id": task.id, "revision": task.revisions, "scenarios": count,
                "scenario_names": mission.scenarios_now,
                "inputs": inputs::known(Some(self.req.main), cand.as_deref()),
                "env": null,
            }),
        );
        if let Some(log) = extra.get("log") {
            stale["log"] = log.clone();
        }
        record(self.req.store, &stale)?;
        println!("integrate: task {} gated: stale ({detail})", task.id);
        Ok(())
    }

    fn fenced_verdict<'v>(
        &self,
        verdict: &'v str,
        extra: Value,
    ) -> Result<(&'v str, Value, i32), String> {
        let (verdict, extra) = self.check_host_fault_cap(verdict, extra)?;
        let (verdict, next_strikes) = fence_settlement_verdict(self.req.mission, verdict, &extra);
        Ok((verdict, extra, next_strikes))
    }

    fn check_host_fault_cap<'v>(
        &self,
        verdict: &'v str,
        extra: Value,
    ) -> Result<(&'v str, Value), String> {
        if verdict != "host_fault" || base_only_fault(&extra) {
            return Ok((verdict, extra));
        }
        let (task, main) = (self.req.task, self.req.main);
        let faults = self
            .req
            .store
            .task_host_faults(task.id, i64::from(task.revisions), main)
            .se()?;
        if faults >= i64::from(self.judge.host.cap) {
            Ok((
                "aborted",
                capped_host_fault(task, main, faults, self.judge.host.cap, extra),
            ))
        } else {
            Ok((verdict, extra))
        }
    }

    /// Persists the named non-counting infrastructure fault for an accepted
    /// verdict that failed the contract evidence check, with bounded backoff.
    fn record_evidence_gap(&self, accepted: &Value, error: &str) -> Result<(), String> {
        let task = self.req.task;
        let faults = self.req.mission.gate_host_faults.saturating_add(1);
        let backoff = host_fault_backoff(self.judge.host.backoff, faults);
        let fault = gate_evidence_gap_fault(
            task.id,
            task.revisions,
            self.req.main,
            accepted,
            error,
            backoff,
        );
        record_gated(self.req.store, &fault).map(|_| ())
    }

    fn gated(&self, verdict: &str, extra: Value) -> Result<(), String> {
        let (task, main, mission, count) = (
            self.req.task,
            self.req.main,
            self.req.mission,
            self.req.count,
        );
        if verdict != "accepted"
            && let Some((request, reason)) = self.judge.stop.as_ref().and_then(|s| s.by())
        {
            let discarded = json!({
                "type": "task.gated", "verdict": "stale", "found": "discarded",
                "base": main, "request": request,
                "reason": format!(
                    "discarded by the owner's urgent landing (request {request}){}",
                    reason.map(|r| format!(": {r}")).unwrap_or_default()
                )
            });
            return self.finish_stale(
                discarded,
                &extra,
                &format!("discarded by the owner's request {request}"),
            );
        }
        let mut unread = None;
        let reaped =
            verdict == "aborted" && extra["reason"] == aborted(&GateFailure::Reaped)["reason"];
        let now = if verdict == "accepted"
            || reaped
            || extra["evidence"].as_str() == Some("parameter_error")
        {
            None
        } else {
            self.main_now().unwrap_or_else(|e| {
                eprintln!("integrate: task {}: where main is now: {e}", task.id);
                unread = Some(e);
                None
            })
        };
        if let Some(now) = now {
            let stale = stale_on_main_move(
                main,
                &now,
                verdict,
                extra["reason"].as_str().unwrap_or_default(),
            );
            return self.finish_stale(
                stale,
                &extra,
                &format!(
                    "{verdict} on {}, main is {} now",
                    short_commit(main),
                    short_commit(&now)
                ),
            );
        }
        let (verdict, extra, next_strikes) = self.fenced_verdict(verdict, extra)?;
        let mut rec = json!({
            "type": "task.gated", "id": task.id, "verdict": verdict,
            "revision": task.revisions, "base": main, "scenarios": count,
            "scenario_names": mission.scenarios_now,
            "project": self.repo.d6_workspace().project_name(),
        });
        if verdict == "aborted" {
            rec["backoff_ms"] = json!(abort_backoff_for_fenced(mission.gate_aborts, next_strikes));
        }
        extend_json(&mut rec, &extra);
        self.record_verdict_fields(verdict, &mut rec);
        if let Some(err) = unread {
            rec["main_read"] = json!(err);
        }
        if verdict == "accepted" {
            let mut prepared = judging::named(&bound(&rec)).into_owned();
            match attach_gate_attestation(
                self.req.store,
                self.repo.d6_workspace().store().as_ref(),
                task.id,
                &mut prepared,
            ) {
                Ok(()) => {}
                Err(error) if is_gate_evidence_gap_error(&error) => {
                    // Surface the contract mismatch immediately as a named,
                    // non-counting infrastructure fault instead of letting it
                    // silently repeat through full re-gates before the bound.
                    self.record_evidence_gap(&rec, &error)?;
                    println!(
                        "integrate: task {} gated: host_fault ({GATE_EVIDENCE_GAP}: {error})",
                        task.id
                    );
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
            rec = prepared;
        }
        let rerouted = record_gated(self.req.store, &rec)?;
        println!("integrate: task {} gated: {verdict}", task.id);
        if let Some(rerouted) = rerouted {
            println!(
                "integrate: task {} rerouted to preset {} ({}) for its rework",
                task.id, rerouted["preset_id"], rerouted["routed_difficulty"]
            );
        }
        Ok(())
    }

    fn rejected(&self, reason: &str, log: &str) -> Result<(), String> {
        self.gated("rejected", rejected_fields(reason, log))
    }

    fn main_red_extra(
        &self,
        scenario: String,
        runs: String,
        failures: &[(&str, &str)],
        log: String,
        (started, ended, test_database): (i64, i64, bool),
    ) -> Result<Value, String> {
        let (mission, task, main) = (self.req.mission, self.req.task, self.req.main);
        let classes: Vec<host::Class> = failures.iter().map(|(_, m)| host::classify(m)).collect();
        let crash = if test_database {
            self.judge.crash_in(started, ended)
        } else {
            Vec::new()
        };
        if red_believed(&classes) && crash.is_empty() && !matches!(self.main_now(), Ok(Some(_))) {
            let listed: Vec<Value> = failures
                .iter()
                .zip(&classes)
                .map(|((test, msg), c)| {
                    json!({"test": test, "message": crate::text_util::one_line(msg, 200),
                           "class": c.name()})
                })
                .collect();
            self.req
                .store
                .integrator_record(&json!({
                    "type": "source.main_red", "source": self.req.source, "main": main,
                    "scenario": scenario, "runs": runs, "failures": listed,
                    "task": task.id, "mission": mission.id,
                }))
                .se()?;
            let extra = main_red_fields(
                mission,
                self.req.source,
                main,
                &scenario,
                &runs,
                &listed,
                &log,
            );
            Ok(Judge::log_host_fault(task.id, extra))
        } else {
            let failure = red_as_host_fault(scenario, runs, &crash, log);
            Ok(self.judge.gate_host_fault(mission, task.id, &failure))
        }
    }

    fn record_gate_failure(
        &self,
        failure: GateFailure,
        candidate: &str,
        branch: &str,
        window: (i64, i64, bool),
        head_ctx: Option<(&Value, &str)>,
    ) -> Result<(), String> {
        let (mission, task, main) = (self.req.mission, self.req.task, self.req.main);
        let attach = |mut extra: Value, stamp_candidate: bool| -> Value {
            if let Some((head, merged_reason)) = head_ctx {
                on_the_head(extra, head, main, merged_reason)
            } else {
                if stamp_candidate {
                    extra["candidate"] = json!(candidate);
                }
                extra
            }
        };
        let kind = settlement_kind_for_failure(&failure);
        let extra = match failure {
            GateFailure::NoRoom { short, log } => {
                let extra = short_of_room(
                    mission,
                    task.id,
                    &short,
                    &log,
                    self.req.store.database_now_ms().se()?,
                );
                attach(extra, false)
            }
            GateFailure::BaseDisagrees {
                scenario,
                setup_s,
                log,
            } => {
                let (faults, backoff) = self.judge.next_host_fault(mission);
                let disagreements = mission.gate_base_disagrees.saturating_add(1);
                let extra = base_disagrees_fields(
                    &scenario,
                    [1, 0],
                    setup_s,
                    faults,
                    disagreements,
                    backoff,
                    &log,
                );
                let extra = if head_ctx.is_none() {
                    Judge::log_host_fault(task.id, extra)
                } else {
                    extra
                };
                attach(extra, true)
            }
            GateFailure::MainRed {
                scenario,
                runs,
                failures,
                log,
            } => {
                let pairs: Vec<(&str, &str)> = failures
                    .iter()
                    .map(|f| (f.test.as_str(), f.message.as_str()))
                    .collect();
                let extra = self.main_red_extra(scenario, runs, &pairs, log, window)?;
                attach(extra, true)
            }
            failure @ (GateFailure::HostFault { .. }
            | GateFailure::MemoryLimit { .. }
            | GateFailure::ValidatorDefect { .. }) => {
                attach(self.judge.gate_host_fault(mission, task.id, &failure), true)
            }
            GateFailure::CannotJudge {
                scenario,
                log,
                load_sensitive,
            } => {
                let extra = if load_sensitive.is_empty() {
                    self.judge.cannot_judge(mission, task.id, &scenario, &log)
                } else {
                    self.judge.load_sensitive(
                        mission,
                        task,
                        branch,
                        &scenario,
                        &log,
                        &load_sensitive,
                    )
                };
                attach(extra, true)
            }
            failure => aborted(&failure),
        };
        let verdict = if spawn_mission_halt_fence_settlement_strikes(kind) {
            "aborted"
        } else if matches!(kind, SettlementKind::NoRoom) {
            "no_room"
        } else {
            "host_fault"
        };
        self.gated(verdict, extra)
    }
}

pub(crate) fn settlement_kind_for_failure(failure: &GateFailure) -> SettlementKind {
    match failure {
        GateFailure::NoRoom { .. } => SettlementKind::NoRoom,
        GateFailure::MainRed { .. } => SettlementKind::MainRed,
        failure if gate::is_offline_registry_gap_failure(failure) => {
            SettlementKind::OfflineRegistryGap
        }
        GateFailure::BaseDisagrees { .. }
        | GateFailure::HostFault { .. }
        | GateFailure::MemoryLimit { .. }
        | GateFailure::ValidatorDefect { .. }
        | GateFailure::CannotJudge { .. } => SettlementKind::HostFault,
        GateFailure::Timeout
        | GateFailure::Reaped
        | GateFailure::Failed(_)
        | GateFailure::Parameter(_)
        | GateFailure::Aborted { .. } => SettlementKind::CandidateAborted,
    }
}

pub(crate) fn settlement_kind_for_record(verdict: &str, fields: &Value) -> SettlementKind {
    match verdict {
        "aborted" => SettlementKind::CandidateAborted,
        "no_room" => SettlementKind::NoRoom,
        "stale" => SettlementKind::Stale,
        "host_fault" => match fields.get("evidence").and_then(Value::as_str) {
            Some(verdicts::MAIN_RED) => SettlementKind::MainRed,
            _ if fields
                .get("reason")
                .and_then(Value::as_str)
                .is_some_and(gate::is_offline_registry_gap_reason) =>
            {
                SettlementKind::OfflineRegistryGap
            }
            _ => SettlementKind::HostFault,
        },
        _ => SettlementKind::Unknown,
    }
}

pub(crate) fn fence_settlement_verdict<'v>(
    mission: &Mission,
    verdict: &'v str,
    fields: &Value,
) -> (&'v str, i32) {
    let kind = settlement_kind_for_record(verdict, fields);
    let current_strikes = i32::try_from(mission.gate_aborts).unwrap_or(i32::MAX);
    let next_strikes = spawn_mission_halt_fence_halt_strike_increments(current_strikes, kind);
    let fenced_verdict =
        if verdict == "aborted" && !spawn_mission_halt_fence_settlement_strikes(kind) {
            "host_fault"
        } else {
            verdict
        };
    (fenced_verdict, next_strikes)
}

fn is_missing_cas_error(error: &spawn_cas::CasError) -> bool {
    error.is_not_found()
        || error.is_mismatch()
        || matches!(
            error,
            spawn_cas::CasError::TooLarge { .. } | spawn_cas::CasError::BadFormat(_)
        )
}

fn git_rev_parse_quiet(mirror: &Path, spec: &str, ctx: &str) -> Result<Option<String>, String> {
    let out = sources::git_out(mirror, &["rev-parse", "--verify", "--quiet", spec], ctx)?;
    if out.stderr.is_empty() {
        match out.status.code() {
            Some(0) => {
                return Ok(Some(
                    String::from_utf8_lossy(&out.stdout).trim().to_string(),
                ));
            }
            Some(1) => return Ok(None),
            _ => {}
        }
    }
    Err(format!(
        "{ctx} in mirror {} failed with {}: {}",
        mirror.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

impl Judge {
    fn judging_env(&self, scenarios: &Path, jobs: Option<usize>) -> Vec<(String, String)> {
        let owner = self.owner_database_url.as_deref();
        let (mut gate_env, warning) = gate::withhold_owners_cluster(&self.gate_env, owner, |url| {
            spawn_postgres::cluster_identity_with_passfile(url, self.pg_passfile.as_deref()).se()
        });
        if !needs_test_database(scenarios) {
            gate_env.retain(|(name, _)| !withheld_without_test_database(name));
        }
        if let Some(jobs) = jobs {
            gate_env.retain(|(name, _)| name != "SPAWN_GATE_JOBS");
            gate_env.push(("SPAWN_GATE_JOBS".to_string(), jobs.to_string()));
        }
        if let Some(warning) = warning {
            eprintln!("integrate: {warning}");
        }
        gate_env
    }

    fn pushed_candidate(
        store: &PostgresStore,
        mirror: &Path,
        source: &str,
        task: &Task,
    ) -> Result<Freshness, String> {
        let agent = task.agent_id.as_str();
        let deadline = Instant::now() + PUSH_WAIT;
        let mut recovered = false;
        loop {
            let pushed =
                sources::fetch_pushed_into(mirror, source, agent, &integrator_ref(agent)).se()?;
            let verdict = validate_pushed_freshness(store, mirror, task, pushed.as_deref())?;
            if !matches!(verdict, Freshness::Stale(_)) || Instant::now() >= deadline {
                return Ok(verdict);
            }
            if !recovered {
                recovered = true;
                let rechecked = recover_stale_candidate(store, mirror, source, task)?;
                if !matches!(rechecked, Freshness::Stale(_)) {
                    return Ok(rechecked);
                }
            }
            std::thread::sleep(PUSH_POLL);
        }
    }

    fn judge(&self, req: &JudgeTask<'_>, pinned_branch: Option<&str>) -> Result<bool, String> {
        if gate::validate_revision("base", req.main).is_err() {
            return self.judge_pushed(req, None).map(|()| false);
        }
        if let Some(adopted) = &self.adopted {
            return self.judge_pushed(req, Some(&adopted.branch)).map(|()| true);
        }
        let branch = if let Some(pinned) = pinned_branch {
            Some(pinned.to_string())
        } else {
            match Self::pushed_candidate(req.store, req.mirror, req.source, req.task)? {
                Freshness::Fresh(b) => Some(b),
                Freshness::Nothing => None,
                Freshness::Stale(reason) => {
                    record_stale_push(req.store, req.main, req.task, &reason)?;
                    return Ok(false);
                }
            }
        };
        self.judge_pushed(req, branch.as_deref()).map(|()| true)
    }

    pub(super) fn lookup_d6_snapshot<L: RefLedger>(
        d6: &D6Workspace<L>,
        rev: &str,
    ) -> Result<D6SnapshotLookup, String> {
        d6.try_resolve_snapshot(rev)
            .map(|opt| opt.map_or(D6SnapshotLookup::NotInD6, D6SnapshotLookup::Found))
            .se()
    }

    fn has_any_d6_snapshot(repo: &LocalWorkspaceStore, a: &str, b: &str) -> Result<bool, String> {
        Ok(matches!(
            (
                Self::lookup_d6_snapshot(repo.d6_workspace(), a)?,
                Self::lookup_d6_snapshot(repo.d6_workspace(), b)?,
            ),
            (D6SnapshotLookup::Found(_), _) | (_, D6SnapshotLookup::Found(_))
        ))
    }

    fn lookup_judge_d6_side<L: RefLedger>(
        d6: &D6Workspace<L>,
        rev: &str,
        verified_commits: &mut HashSet<Digest>,
        complete_objects: &mut spawn_host::VerifiedCasObjects,
    ) -> Result<JudgeD6Side, String> {
        let Some(snap) = d6.try_resolve_authorized_snapshot(rev).se()? else {
            return Ok(JudgeD6Side::NotInD6);
        };
        let mut scheduled = HashSet::from([snap.id.clone()]);
        let mut visited = HashSet::new();
        let mut queue = VecDeque::from([snap.id.clone()]);
        while let Some(id) = queue.pop_front() {
            if verified_commits.contains(&id) {
                continue;
            }
            let commit = match d6.store().cas().get_commit_object(&id) {
                Ok(c) => c,
                Err(e) if is_missing_cas_error(&e) => {
                    return Ok(JudgeD6Side::MissingCasObject(format!(
                        "snapshot {} for {rev} is missing CAS commit object {id}",
                        snap.id
                    )));
                }
                Err(e) => return Err(e.to_string()),
            };
            visited.insert(id);
            for parent in commit.parents() {
                if !verified_commits.contains(parent) && scheduled.insert(parent.clone()) {
                    queue.push_back(parent.clone());
                }
            }
        }
        match d6
            .store()
            .missing_object(&snap.id, &snap.tree, complete_objects)
        {
            Ok(None) => {
                verified_commits.extend(visited);
                Ok(JudgeD6Side::FoundComplete(snap))
            }
            Ok(Some(missing)) => Ok(JudgeD6Side::MissingCasObject(format!(
                "snapshot {} for {rev} is missing CAS object {missing}",
                snap.id
            ))),
            Err(e) => Err(e.to_string()),
        }
    }

    pub(super) fn resolve_d6_snapshot<L: RefLedger>(
        d6: &D6Workspace<L>,
        rev: &str,
    ) -> Result<spawn_host::LedgerSnapshot, String> {
        d6.resolve_snapshot(rev).se()
    }

    pub(super) fn d6_is_ancestor<L: RefLedger>(
        d6: &D6Workspace<L>,
        ancestor: &Digest,
        desc: &Digest,
    ) -> Result<bool, String> {
        d6.is_ancestor(ancestor, desc).se()
    }

    pub(super) fn d6_landing_candidate<L: RefLedger>(
        d6: &D6Workspace<L>,
        main: &str,
        branch: &str,
        message: &str,
    ) -> Result<Option<String>, String> {
        let (main_snap, branch_snap) = (
            Self::resolve_d6_snapshot(d6, main)?,
            Self::resolve_d6_snapshot(d6, branch)?,
        );
        let merged_tree = if Self::d6_is_ancestor(d6, &main_snap.id, &branch_snap.id)? {
            branch_snap.tree.clone()
        } else {
            match spawn_host::merkle_merge::merge_snapshots(
                d6.store(),
                &main_snap.id,
                &branch_snap.id,
                None,
            ) {
                Ok((_, report)) if report.is_clean() => report.tree,
                Ok(_) | Err(spawn_host::merkle_merge::MergeBaseError::NoCommonAncestor { .. }) => {
                    return Ok(None);
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        let merged_tree =
            landing::strip_handoff_from_d6_tree(d6.store(), &main_snap.tree, &merged_tree)?;
        let (name, email) = LANDING_IDENTITY;
        let secs = now_ms().div_euclid(1000);
        let ident = format!("{name} <{email}> {secs} +0000");
        let parents = vec![main_snap.id.clone(), branch_snap.id.clone()];
        let snapshot = spawn_cas::Snapshot {
            tree: merged_tree.clone(),
            parents: parents.clone(),
            commit_body: spawn_host::format_commit_body(&ident, &ident, message),
        };
        let snap_id = d6.store().cas().put_merkle_snapshot(&snapshot).se()?;
        let git_oid = d6
            .store()
            .project_snapshot_oid(&snapshot, &[main_snap.git_oid, branch_snap.git_oid])
            .se()?;
        d6.store().cas().sync_store().se()?;
        d6.ledger()
            .record_snapshot(
                &snap_id,
                &git_oid,
                &merged_tree,
                &parents,
                d6.project_name(),
                secs.saturating_mul(1000),
            )
            .se()?;
        Ok(Some(git_oid.to_hex()))
    }

    pub(super) fn store_tree_id(
        repo: &LocalWorkspaceStore,
        mirror_path: &str,
        commit: &str,
    ) -> Result<String, String> {
        if let D6SnapshotLookup::Found(snap) =
            Self::lookup_d6_snapshot(repo.d6_workspace(), commit)?
        {
            return Ok(snap.tree.to_string());
        }
        let _hold = sources::hold_safe_mirror(Path::new(mirror_path)).se()?;
        git_in(mirror_path, &["rev-parse", &format!("{commit}^{{tree}}")])
    }

    pub(super) fn store_has_pending_merge(repo: &LocalWorkspaceStore, agent: &str) -> bool {
        repo.has_pending_merge(agent) || repo.root().join(".merge").join(agent).is_file()
    }

    pub(super) fn store_conflict_markers(
        repo: &LocalWorkspaceStore,
        mirror_path: &str,
        base: &str,
        commit: &str,
    ) -> Result<Vec<String>, String> {
        if Self::has_any_d6_snapshot(repo, base, commit)? {
            return repo.conflict_markers(base, commit).se();
        }
        let mirror = Path::new(mirror_path);
        let _hold = sources::hold_safe_mirror(mirror).se()?;
        let stdout = sources::git_bytes(
            mirror,
            &[
                "diff",
                "--name-only",
                "--diff-filter=AM",
                "-z",
                base,
                commit,
            ],
            "git diff",
        )?;
        let mut marked = Vec::new();
        for raw_path in stdout.split(|&b| b == 0).filter(|p| !p.is_empty()) {
            let path = std::str::from_utf8(raw_path).ctx("non-utf8 path in mirror diff")?;
            let blob = sources::git_out(
                mirror,
                &["cat-file", "blob", &format!("{commit}:{path}")],
                "git cat-file",
            )?;
            if blob.status.success() && spawn_host::has_conflict_block(&blob.stdout) {
                marked.push(path.to_string());
            }
        }
        marked.sort();
        Ok(marked)
    }

    fn entry_blob_bytes(
        cas: &spawn_host::CasMerkleStore,
        entry: &spawn_cas::TreeEntry,
    ) -> Result<Vec<u8>, String> {
        entry
            .digest()
            .map_or_else(|| Ok(Vec::new()), |d| cas.cas().read_blob(&d).se())
    }

    fn text_diff_bytes(old: &[u8], new: &[u8]) -> usize {
        if spawn_host::merkle_merge::is_binary_buffer(old)
            || spawn_host::merkle_merge::is_binary_buffer(new)
        {
            return 96;
        }
        let (mut old_lines, mut new_lines): (Vec<&[u8]>, Vec<&[u8]>) = (
            old.split_inclusive(|&b| b == b'\n').collect(),
            new.split_inclusive(|&b| b == b'\n').collect(),
        );
        let prefix = old_lines
            .iter()
            .zip(&new_lines)
            .take_while(|(a, b)| a == b)
            .count();
        old_lines.drain(..prefix);
        new_lines.drain(..prefix);
        while old_lines.last().is_some() && old_lines.last() == new_lines.last() {
            old_lines.pop();
            new_lines.pop();
        }
        if old_lines.is_empty() && new_lines.is_empty() {
            return 0;
        }
        old_lines
            .iter()
            .chain(&new_lines)
            .map(|l| l.len() + 1)
            .sum::<usize>()
            + 32
    }

    pub(super) fn d6_patch_len<L: RefLedger>(
        d6: &D6Workspace<L>,
        base: &str,
        candidate: &str,
        limit: usize,
    ) -> Result<usize, String> {
        let base_tree = Self::resolve_d6_snapshot(d6, base)?.tree;
        let cand_tree = Self::resolve_d6_snapshot(d6, candidate)?.tree;
        let mut total = 0usize;
        for (path, old_e, new_e) in d6.store().diff_tree_entries(&base_tree, &cand_tree).se()? {
            total =
                total.saturating_add(path.as_bytes().len().saturating_mul(2).saturating_add(96));
            match (old_e.as_ref(), new_e.as_ref()) {
                (None, Some(e)) | (Some(e), None) => {
                    let bytes = Self::entry_blob_bytes(d6.store(), e)?;
                    total =
                        total.saturating_add(bytes.len() + bytes.split(|&b| b == b'\n').count());
                }
                (Some(old_e), Some(new_e)) => {
                    let old_b = Self::entry_blob_bytes(d6.store(), old_e)?;
                    let new_b = Self::entry_blob_bytes(d6.store(), new_e)?;
                    total = total.saturating_add(Self::text_diff_bytes(&old_b, &new_b));
                }
                (None, None) => {}
            }
            if total > limit {
                return Ok(total);
            }
        }
        Ok(total)
    }

    pub(super) fn store_patch_len(
        repo: &LocalWorkspaceStore,
        mirror_path: &str,
        base: &str,
        candidate: &str,
        limit: usize,
    ) -> Result<usize, String> {
        if Self::has_any_d6_snapshot(repo, base, candidate)? {
            return Self::d6_patch_len(repo.d6_workspace(), base, candidate, limit);
        }
        let mirror = Path::new(mirror_path);
        let _hold = sources::hold_safe_mirror(mirror).se()?;
        Ok(sources::git_bytes(
            mirror,
            &["diff", "--binary", base, candidate],
            "git diff --binary",
        )?
        .len())
    }

    fn sync_judge_main_into_d6<L: RefLedger>(
        d6: &D6Workspace<L>,
        mirror: &Path,
        main: &str,
        branch: Option<&str>,
        tracking_ref: Option<&str>,
    ) -> Result<(), String> {
        let Some(branch) = branch else {
            return Ok(());
        };
        let mut verified = HashSet::new();
        let mut complete = spawn_host::VerifiedCasObjects::default();
        let main_state = Self::lookup_judge_d6_side(d6, main, &mut verified, &mut complete)?;
        let branch_state = Self::lookup_judge_d6_side(d6, branch, &mut verified, &mut complete)?;
        if matches!(
            (&main_state, &branch_state),
            (JudgeD6Side::NotInD6, JudgeD6Side::NotInD6)
        ) {
            return Ok(());
        }
        let mut need_main = !matches!(&main_state, JudgeD6Side::FoundComplete(_));
        let mut need_branch = !matches!(&branch_state, JudgeD6Side::FoundComplete(_));
        let (mut merge_base_missing, mut merge_base_pair) = (None, None);
        if let (JudgeD6Side::FoundComplete(ms), JudgeD6Side::FoundComplete(bs)) =
            (&main_state, &branch_state)
            && ms.id != bs.id
        {
            merge_base_pair = Some((ms.id.clone(), bs.id.clone()));
            merge_base_missing = Self::missing_judge_merge_base(d6, &ms.id, &bs.id, &mut complete)?;
            if merge_base_missing.is_some() {
                need_main = true;
                need_branch = true;
            }
        }
        if !need_main && !need_branch {
            return Ok(());
        }
        if !mirror.join("HEAD").is_file() {
            if let Some(m) = &merge_base_missing {
                return Err(format!(
                    "judge merge-base content {m} is missing and mirror has no HEAD"
                ));
            }
            for state in [&main_state, &branch_state] {
                if let JudgeD6Side::MissingCasObject(e) = state {
                    return Err(e.clone());
                }
            }
            return Ok(());
        }
        if need_main {
            Self::import_missing_main(d6, mirror, main)?;
        }
        if need_branch {
            Self::import_missing_branch(d6, mirror, branch, tracking_ref)?;
        }
        for (needed, rev) in [(need_main, main), (need_branch, branch)] {
            if needed
                && let JudgeD6Side::MissingCasObject(e) =
                    Self::lookup_judge_d6_side(d6, rev, &mut verified, &mut complete)?
            {
                return Err(e);
            }
        }
        if merge_base_missing.is_some()
            && let Some((mid, bid)) = &merge_base_pair
            && let Some(m) = Self::missing_judge_merge_base(d6, mid, bid, &mut complete)?
        {
            return Err(format!(
                "judge merge-base content {m} is still missing after import"
            ));
        }
        Ok(())
    }

    fn missing_judge_merge_base<L: RefLedger>(
        d6: &D6Workspace<L>,
        main: &Digest,
        branch: &Digest,
        complete: &mut spawn_host::VerifiedCasObjects,
    ) -> Result<Option<String>, String> {
        use spawn_host::merkle_merge::MergeBaseError;

        let base = match spawn_host::merkle_merge::find_single_merge_base(d6.store(), main, branch)
        {
            Ok(b) => b,
            Err(
                MergeBaseError::NoCommonAncestor { .. } | MergeBaseError::MultipleMergeBases { .. },
            ) => {
                return Ok(None);
            }
            Err(MergeBaseError::Store(spawn_host::D6StoreError::Cas(e)))
                if is_missing_cas_error(&e) =>
            {
                return Ok(Some("commit".to_string()));
            }
            Err(e) => return Err(e.to_string()),
        };
        if &base == main || &base == branch {
            return Ok(None);
        }
        let commit = match d6.store().cas().get_commit_object(&base) {
            Ok(c) => c,
            Err(e) if is_missing_cas_error(&e) => return Ok(Some(base.to_string())),
            Err(e) => return Err(e.to_string()),
        };
        d6.store()
            .missing_object(&base, commit.tree(), complete)
            .map(|opt| opt.map(|m| m.to_string()))
            .se()
    }

    pub(super) fn import_bare_d6<L: RefLedger>(
        d6: &D6Workspace<L>,
        mirror: &Path,
        reason: &str,
    ) -> Result<spawn_host::git_border::ImportReport, spawn_host::D6StoreError> {
        spawn_host::GitBorderAdapter::new().import_bare_repo(
            d6.store(),
            d6.ledger().as_ref(),
            d6.project_name(),
            mirror,
            reason,
        )
    }

    fn import_missing_main<L: RefLedger>(
        d6: &D6Workspace<L>,
        mirror: &Path,
        main: &str,
    ) -> Result<(), String> {
        let _hold = sources::hold_safe_mirror(mirror).se()?;
        if git_rev_parse_quiet(
            mirror,
            &format!("{main}^{{commit}}"),
            &format!("resolve judge d6 sync main {main}"),
        )?
        .is_none()
        {
            return Ok(());
        }
        Self::import_bare_d6(d6, mirror, "judge d6 sync")
            .map(|_| ())
            .ctx(format_args!(
                "import judge d6 sync main {main} into D6 project {}",
                d6.project_name()
            ))
    }

    fn import_missing_branch<L: RefLedger>(
        d6: &D6Workspace<L>,
        mirror: &Path,
        branch: &str,
        tracking_ref: Option<&str>,
    ) -> Result<(), String> {
        if GitOid::parse_hex(branch).is_err() {
            return Ok(());
        }
        let _hold = sources::hold_safe_mirror(mirror).se()?;
        if !Self::rev_object_is_commit(mirror, branch)? {
            return Ok(());
        }
        let Some(pinned) = Self::pinned_judge_branch_ref(mirror, branch, tracking_ref)? else {
            return Ok(());
        };
        let import_commit = |tip_oid: GitOid, ref_name: &str| {
            spawn_host::GitBorderAdapter::new()
                .import_bare_commit(
                    d6.store(),
                    d6.ledger().as_ref(),
                    d6.project_name(),
                    mirror,
                    tip_oid,
                    ref_name,
                )
                .map(|_| ())
        };
        let (pin_name, imported) = match pinned {
            JudgeBranchPin::TrackingRef { ref_name, tip_oid } => {
                let res = import_commit(tip_oid, &ref_name);
                (ref_name, res)
            }
            JudgeBranchPin::PublicRef { ref_name, tip_oid } => {
                let res = match Self::import_bare_d6(d6, mirror, "judge d6 sync") {
                    Ok(report)
                        if report
                            .refs
                            .iter()
                            .any(|r| r.git_ref == ref_name && r.git_oid == tip_oid) =>
                    {
                        Ok(())
                    }
                    Ok(_) | Err(spawn_host::D6StoreError::OidMismatch { what: "ref", .. }) => {
                        import_commit(tip_oid, &ref_name)
                    }
                    Err(e) => Err(e),
                };
                (ref_name, res)
            }
        };
        imported.ctx(format_args!(
            "import judge d6 sync branch {branch} from {pin_name} into D6 project {}",
            d6.project_name()
        ))
    }

    fn rev_object_is_commit(mirror: &Path, rev: &str) -> Result<bool, String> {
        let out = sources::git_out(
            mirror,
            &["cat-file", "-t", rev],
            &format!("git cat-file -t {rev}"),
        )?;
        if out.status.success() && out.stderr.is_empty() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim() == "commit");
        }
        if out.status.success() {
            return Err(format!(
                "git cat-file -t {rev} emitted warnings in mirror {}: {}",
                mirror.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        if matches!(
            git_rev_parse_quiet(
                mirror,
                &format!("{rev}^{{commit}}"),
                &format!("resolve judge branch object {rev}")
            ),
            Ok(None)
        ) {
            return Ok(false);
        }
        Err(format!(
            "git cat-file -t {rev} failed in mirror {} with {}: {}",
            mirror.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }

    fn tracking_judge_branch_pin(
        mirror: &Path,
        branch: &str,
        tracking: &str,
    ) -> Result<Option<JudgeBranchPin>, String> {
        let ctx = format!("resolve judge tracking ref {tracking}");
        let (Some(direct_oid), Some(peeled_oid)) = (
            git_rev_parse_quiet(mirror, tracking, &ctx)?,
            git_rev_parse_quiet(mirror, &format!("{tracking}^{{commit}}"), &ctx)?,
        ) else {
            return Ok(None);
        };
        if direct_oid != peeled_oid {
            return Ok(None);
        }
        let Ok(tip_oid) = GitOid::parse_hex(&direct_oid) else {
            return Ok(None);
        };
        let reaches = if direct_oid == branch {
            true
        } else {
            let ctx = format!("check whether {tracking} contains judge branch {branch}");
            let out = sources::git_out(
                mirror,
                &["merge-base", "--is-ancestor", branch, &direct_oid],
                &ctx,
            )?;
            match out.status.code() {
                Some(0) => true,
                Some(1) => false,
                _ => {
                    return Err(format!(
                        "{ctx} failed with {}: {}",
                        out.status,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
            }
        };
        Ok(reaches.then(|| JudgeBranchPin::TrackingRef {
            ref_name: tracking.to_string(),
            tip_oid,
        }))
    }

    fn pinned_judge_branch_ref(
        mirror: &Path,
        branch: &str,
        tracking_ref: Option<&str>,
    ) -> Result<Option<JudgeBranchPin>, String> {
        if let Some(tracking) = tracking_ref
            && let Some(pin) = Self::tracking_judge_branch_pin(mirror, branch, tracking)?
        {
            return Ok(Some(pin));
        }
        let adapter = spawn_host::GitBorderAdapter::new();
        let contains = format!("--contains={branch}");
        let refs = adapter
            .for_each_ref_peeled(
                mirror,
                &[contains.as_str(), "refs/heads", "refs/tags"],
                Some(1),
            )
            .se()?;
        let Some(rec) = refs.into_iter().next() else {
            return Ok(None);
        };
        let Some(tip_oid) = rec.commit_oid(&adapter, mirror, true).se()? else {
            return Ok(None);
        };
        Ok(Some(JudgeBranchPin::PublicRef {
            ref_name: rec.name,
            tip_oid,
        }))
    }

    fn judge_pushed(&self, req: &JudgeTask<'_>, branch: Option<&str>) -> Result<(), String> {
        let repo = sources::open_workspace_store_readonly(req.mirror, &self.root, req.store)?;
        Self::sync_judge_main_into_d6(
            repo.d6_workspace(),
            req.mirror,
            req.main,
            branch,
            Some(&integrator_ref(&req.task.agent_id)),
        )?;
        if matches!(
            Self::lookup_d6_snapshot(repo.d6_workspace(), req.main)?,
            D6SnapshotLookup::Found(_)
        ) {
            return self.judge_pushed_using(req, branch, |_, base, head, message| {
                Self::d6_landing_candidate(repo.d6_workspace(), base, head, message)
            });
        }
        self.judge_pushed_using(req, branch, landing_candidate)
    }

    fn check_local_room(&self, sink: &VerdictSink<'_>, scenarios: &Path) -> Result<bool, String> {
        if !self.remote.judges_here() {
            return Ok(true);
        }
        let room = if needs_test_database(scenarios) {
            self.room.clone()
        } else {
            self.room.without_test_database()
        };
        match room.check(&self.gate_env) {
            Ok(checks) => {
                println!(
                    "integrate: task {}: room to judge: {}",
                    sink.req.task.id,
                    checks.lines().collect::<Vec<_>>().join("; ")
                );
                if !crate::envelope::check_gate_admission(
                    sink.req.store,
                    &self.active_envelope,
                    sink.req.task.id,
                )? {
                    println!(
                        "integrate: task {}: waiting for envelope admission; the gate does not run",
                        sink.req.task.id
                    );
                    return Ok(false);
                }
                Ok(true)
            }
            Err(RoomFailure::Short { short, log }) => {
                println!(
                    "integrate: task {}: no room to judge now ({}); the gate does not run",
                    sink.req.task.id,
                    short.check()
                );
                sink.gated(
                    "no_room",
                    short_of_room(
                        sink.req.mission,
                        sink.req.task.id,
                        &short,
                        &log,
                        sink.req.store.database_now_ms().se()?,
                    ),
                )?;
                Ok(false)
            }
            Err(RoomFailure::Bad(reason)) => {
                sink.gated("aborted", json!({ "reason": reason }))?;
                Ok(false)
            }
        }
    }

    fn prepare_candidate(
        &self,
        sink: &VerdictSink<'_>,
        mirror_path: &str,
        branch: &str,
        scenarios: &Path,
        landing: impl FnOnce(&str, &str, &str, &str) -> Result<Option<String>, String>,
    ) -> Result<Option<String>, String> {
        let (req, repo) = (sink.req, sink.repo);
        if let Some(adopted) = &self.adopted {
            if let Err(e) = gate::validate_revision("candidate", &adopted.candidate) {
                sink.gated("aborted", aborted(&GateFailure::Parameter(e)))?;
                return Ok(None);
            }
            sink.known
                .replace(inputs::known(Some(req.main), Some(&adopted.candidate)));
            return Ok(Some(adopted.candidate.clone()));
        }
        let marked = Self::store_conflict_markers(repo, mirror_path, req.main, branch)?;
        if let Some(note) = markers_note(
            Self::store_has_pending_merge(repo, &req.task.agent_id),
            &marked,
        ) {
            sink.gated("conflict", json!({ "note": note, "merge": "pending" }))?;
            return Ok(None);
        }
        let Some(candidate) = landing(
            mirror_path,
            req.main,
            branch,
            &landing_message(req.task, branch),
        )?
        else {
            let merge = main_merge::merge_main(
                req.store,
                &self.root,
                &req.task.agent_id,
                &req.task.session_id,
            );
            println!(
                "integrate: task {}: main into its workspace: {merge:?}",
                req.task.id
            );
            let is_remote = matches!(
                &self.remote,
                remote::Route::Nodes(p) if p.settings.fallback == remote::Fallback::RemoteRequired
            ) || req
                .store
                .task_remote_facts(req.task.id)
                .se()?
                .is_some_and(|f| {
                    f.get("remote_job")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                        || f.get("placement").and_then(Value::as_str) == Some("remote")
                });
            let note = if is_remote {
                main_merge::conflict_note_remote(req.main, &merge)
            } else {
                main_merge::conflict_note(req.main, &merge)
            };
            sink.gated("conflict", json!({"note": note, "merge": merge.kind()}))?;
            return Ok(None);
        };
        if let Err(e) = gate::validate_revision("candidate", &candidate) {
            sink.gated("aborted", aborted(&GateFailure::Parameter(e)))?;
            return Ok(None);
        }
        sink.known
            .replace(inputs::known(Some(req.main), Some(&candidate)));
        if Self::store_tree_id(repo, mirror_path, &candidate)?
            == Self::store_tree_id(repo, mirror_path, req.main)?
            && (req.task.objective.is_none()
                || task_scenario(scenarios, req.task.scenario.as_deref()).is_none())
        {
            sink.rejected("the work changes nothing on main", "")?;
            return Ok(None);
        }
        let patch_limit = max_patch_bytes();
        if Self::store_patch_len(repo, mirror_path, req.main, &candidate, patch_limit)?
            > patch_limit
        {
            sink.rejected(
                &format!(
                    "the patch is larger than {}",
                    patch_bytes_words(patch_limit)
                ),
                "",
            )?;
            return Ok(None);
        }
        if !self.check_local_room(sink, scenarios)? {
            return Ok(None);
        }
        judging::describe(&json!({"candidate": candidate, "branch": branch}))?;
        Ok(Some(candidate))
    }

    fn build_gate_envs(&self, sink: &VerdictSink<'_>, scenarios: &Path) -> GateEnvs {
        let req = sink.req;
        let mut gate_env = self.judging_env(scenarios, req.jobs);
        let base_check_target = base_check_target_for_judging(
            req.store,
            req.mission,
            req.source,
            req.main,
            scenarios,
            sink.probe,
        );
        gate_env.retain(|(n, _)| n != "SPAWN_GATE_BASE_CHECK" && n != "SPAWN_GATE_RED_UNSOLVED");
        if sink.probe {
            gate_env.push(("SPAWN_GATE_RED_UNSOLVED".to_string(), "1".to_string()));
        } else if let Some(s) = &base_check_target {
            gate_env.push(("SPAWN_GATE_BASE_CHECK".to_string(), s.clone()));
        }
        let mut head_env: Vec<(String, String)> = gate_env
            .iter()
            .filter(|(n, _)| {
                n != "SPAWN_GATE_BASE_CHECK"
                    && n != "SPAWN_GATE_RED_UNSOLVED"
                    && n != GATE_SUITE_ENV
            })
            .cloned()
            .collect();
        head_env.push((GATE_SUITE_ENV.to_string(), GATE_SUITE_FULL.to_string()));
        gate_env.retain(|(n, _)| n != "SPAWN_GATE_IMPACTED_CRATES");
        let (impacted, changed_paths) = {
            let meta = sink.meta.borrow();
            (meta.impacted_crates.clone(), meta.changed_paths.clone())
        };
        if !impacted.is_empty() {
            gate_env.push(("SPAWN_GATE_IMPACTED_CRATES".to_string(), impacted.join(",")));
        }
        apply_gate_suite_env(
            &mut gate_env,
            &changed_paths,
            sink.probe,
            base_check_target.as_deref(),
            req.task.scenario.as_deref(),
        );
        (gate_env, head_env, base_check_target)
    }

    fn run_candidate_gate(
        &self,
        sink: &VerdictSink<'_>,
        candidate: &str,
        spec: &GateRunSpec<'_>,
        gate_path: &Path,
    ) -> Result<(Result<gate::Verdict, GateFailure>, Option<String>), String> {
        let req = sink.req;
        let given = inputs::read(req.main, candidate, spec.scenarios, spec.scenario);
        sink.bound.replace(Some((given.clone(), Value::Null)));
        let d6 = sink.repo.d6_workspace();
        let d6_border = match Self::lookup_d6_snapshot(d6, req.main)? {
            D6SnapshotLookup::Found(_) => {
                Some((Arc::clone(d6.store()), Arc::clone(&**d6.ledger())))
            }
            D6SnapshotLookup::NotInD6 => None,
        };
        let gate_script_sha256 = inputs::gate_script_sha256(gate_path);
        if let Some(mut r) = self.remote_primary(req, candidate, spec, d6_border) {
            inputs::with_gate_script_sha256(&mut r.env, gate_script_sha256.as_deref());
            sink.bound.replace(Some((r.given, r.env)));
            sink.gate_ms.set(Some(r.gate_ms.max(0)));
            return Ok((r.judged, r.base_check));
        }
        let local_started = self.adopted.as_ref().map_or_else(now_ms, |a| a.started_ms);
        let start_n = u64::try_from(req.store.task_gated_count(req.task.id).unwrap_or(0))
            .unwrap_or(0)
            .saturating_add(1);
        let scope = crate::envelope::next_gate_scope(&self.active_envelope, req.task.id, start_n);
        let (judged, base_check) = judging::with_gate_scope(scope, || {
            gate::judge(
                &gate::GateRequest {
                    gate: gate_path,
                    repo: req.mirror,
                    base: req.main,
                    candidate,
                    scenarios: spec.scenarios,
                    scenario: spec.scenario,
                },
                spec.gate_env,
                gate_wall_clock(),
                &self.host_load_env,
            )
        });
        sink.gate_ms
            .set(Some(now_ms().saturating_sub(local_started).max(0)));
        let mut env = inputs::env_here(gate_log(&judged));
        inputs::with_gate_script_sha256(&mut env, gate_script_sha256.as_deref());
        sink.bound.replace(Some((given, env)));
        Ok((judged, base_check))
    }

    fn judge_pushed_using(
        &self,
        req: &JudgeTask<'_>,
        branch: Option<&str>,
        landing: impl FnOnce(&str, &str, &str, &str) -> Result<Option<String>, String>,
    ) -> Result<(), String> {
        let scenarios = Path::new(&req.mission.gate);
        let repo = sources::open_workspace_store_readonly(req.mirror, &self.root, req.store)?;
        let sink = VerdictSink::new(self, req, &repo);
        if let Some(reason) = non_done_handoff_refusal(req.store.as_ref(), req.task.id)? {
            return sink.rejected(&reason, "");
        }
        if let Err(e) = gate::validate_revision("base", req.main) {
            return sink.gated("aborted", aborted(&GateFailure::Parameter(e)));
        }
        if let Some(script) =
            crate::objectives::gaps::contract_gap(req.store, req.task.id, scenarios)?
        {
            return sink.gated(
                "conflict",
                contract_gap_conflict(&req.mission.gate, &script),
            );
        }
        let mirror_path = req.mirror.to_string_lossy().to_string();
        let Some(branch) = branch.map(str::to_string) else {
            return sink.rejected("the worker has no branch to land", "");
        };
        let Some(candidate) =
            self.prepare_candidate(&sink, &mirror_path, &branch, scenarios, landing)?
        else {
            return Ok(());
        };
        match try_pre_gate_contract_hygiene(&PreGateHygieneRequest {
            store: req.store.as_ref(),
            repo: &repo,
            mirror: req.mirror,
            task_id: req.task.id,
            main: req.main,
            candidate: &candidate,
        })? {
            PreGateHygieneOutcome::Pass {
                impacted,
                changed_paths,
            } => sink.set_hygiene(impacted, changed_paths),
            PreGateHygieneOutcome::Rejected(reason) => return sink.rejected(&reason, ""),
        }
        materialize_candidate(req.store, &self.root, req.mirror, &candidate)?;
        let scenario = task_scenario(scenarios, req.task.scenario.as_deref());
        let (gate_env, head_env, base_check_target) = self.build_gate_envs(&sink, scenarios);
        let gate_path = pinned(&resolve_gate_script(&self.gate, scenarios));
        let test_database = needs_test_database(scenarios);
        let started = self.adopted.as_ref().map_or_else(now_ms, |a| a.started_ms);
        let spec = GateRunSpec {
            scenarios,
            scenario: scenario.as_deref(),
            gate_env: &gate_env,
            test_database,
        };
        let (judged, base_check) = self.run_candidate_gate(&sink, &candidate, &spec, &gate_path)?;
        let ended = now_ms();
        if let Err(e) = judging::describe(&json!({"candidate_judged": true})) {
            eprintln!(
                "integrate: task {}: note its candidate judged: {e}",
                req.task.id
            );
        }
        if let Ok(v) = &judged {
            let mut m = sink.meta.borrow_mut();
            m.flakes.clone_from(&v.flakes);
            m.red_scenarios.clone_from(&v.main_red_scenarios);
            m.quarantined.clone_from(&v.quarantined);
            m.passed.clone_from(&v.passed);
            m.reused.clone_from(&v.reused);
            m.verified_tests.clone_from(&v.verified_tests);
        }
        if let (Some(expected), Some(passed)) =
            (base_check_target.as_deref(), base_check.as_deref())
            && passed == expected
        {
            match req.store.integrator_record(&json!({
                "type": "source.main_green", "source": req.source, "main": req.main,
                "scenario": passed, "task": req.task.id, "mission": req.mission.id,
            })) {
                Ok(_) => println!(
                    "integrate: main of {} ({}) passes {passed} again: green",
                    req.source,
                    short_commit(req.main)
                ),
                Err(e) => eprintln!("integrate: main of {} green again: {e}", req.source),
            }
        }
        self.finish_judging(
            &sink,
            judged,
            (&mirror_path, &candidate, &branch),
            &GateRunSpec {
                scenarios,
                scenario: scenario.as_deref(),
                gate_env: &head_env,
                test_database,
            },
            &gate_path,
            (started, ended),
        )
    }

    fn run_head_gate(
        &self,
        sink: &VerdictSink<'_>,
        head_spec: &GateRunSpec<'_>,
        gate_path: &Path,
        base: &str,
        judged: &str,
    ) -> Result<gate::Verdict, GateFailure> {
        let req = sink.req;
        if let Some(refused) = self.remote.refusal("the head's re-judging") {
            return match self.head_on_node(
                req.store,
                req.task,
                &remote::HeadRequest {
                    mirror: req.mirror,
                    base,
                    head: judged,
                    scenarios: head_spec.scenarios,
                    scenario: head_spec.scenario,
                    gate_env: head_spec.gate_env,
                    test_database: head_spec.test_database,
                    required_labels: &req.mission.node_labels,
                },
            ) {
                Some(HeadNodeRun {
                    result: Ok((v, given)),
                    gate_ms,
                }) => {
                    sink.add_gate_ms(gate_ms);
                    sink.head_inputs.replace(Some(given));
                    Ok(v)
                }
                Some(HeadNodeRun {
                    result: Err(f),
                    gate_ms,
                }) => {
                    sink.add_gate_ms(gate_ms);
                    Err(f)
                }
                None => {
                    println!(
                        "integrate: task {}: the head {} alone not judged (remote_required)",
                        req.task.id,
                        short_commit(judged)
                    );
                    Err(refused)
                }
            };
        }
        sink.head_inputs.replace(Some(inputs::read(
            base,
            judged,
            head_spec.scenarios,
            head_spec.scenario,
        )));
        let head_started = now_ms();
        let start_n = u64::try_from(req.store.task_gated_count(req.task.id).unwrap_or(0))
            .unwrap_or(0)
            .saturating_add(1);
        let scope = crate::envelope::next_gate_scope(&self.active_envelope, req.task.id, start_n);
        let res = judging::with_gate_scope(scope, || {
            gate::judge(
                &gate::GateRequest {
                    gate: gate_path,
                    repo: req.mirror,
                    base,
                    candidate: judged,
                    scenarios: head_spec.scenarios,
                    scenario: head_spec.scenario,
                },
                head_spec.gate_env,
                gate_wall_clock(),
                &self.host_load_env,
            )
        })
        .0;
        sink.add_gate_ms(now_ms().saturating_sub(head_started));
        res
    }

    fn record_rejection(
        &self,
        sink: &VerdictSink<'_>,
        said: &str,
        mut extra: Value,
        verdict: &gate::Verdict,
        req: &JudgeTask<'_>,
    ) -> Result<(), String> {
        if said == "rejected" {
            crate::objectives::attach_progress_delta(
                &mut extra,
                req.store,
                req.mission.id,
                req.task.objective,
                verdict.stage_progress,
            );
            if metric_only(verdict)
                && req.task.objective.is_some_and(|obj| {
                    crate::objectives::recurring(Some(self.root.as_path()), req.mission, obj)
                })
            {
                extra["metric_only"] = json!(true);
            }
        }
        if !verdict.ab_benchmarks.is_empty() {
            extra["ab_benchmarks"] = json!(verdict.ab_benchmarks);
        }
        sink.gated(said, extra)
    }

    fn empty_acceptance(
        &self,
        sink: &VerdictSink<'_>,
        mirror_path: &str,
        candidate: &str,
        scenario: Option<&Path>,
        log: &str,
    ) -> Result<bool, String> {
        let req = sink.req;
        if Self::store_tree_id(sink.repo, mirror_path, candidate)?
            != Self::store_tree_id(sink.repo, mirror_path, req.main)?
        {
            return Ok(false);
        }
        if req.task.objective.is_some_and(|obj| {
            !crate::objectives::recurring(Some(self.root.as_path()), req.mission, obj)
        }) && scenario.is_some()
        {
            solved_on_base(req.store, req.mission, req.task, scenario, req.main, log)?;
        } else {
            sink.rejected("the work changes nothing on main", "")?;
        }
        Ok(true)
    }

    fn finish_judging(
        &self,
        sink: &VerdictSink<'_>,
        judged: Result<gate::Verdict, GateFailure>,
        refs: (&str, &str, &str),
        head_spec: &GateRunSpec<'_>,
        gate_path: &Path,
        window: (i64, i64),
    ) -> Result<(), String> {
        let (mirror_path, candidate, branch) = refs;
        let (started, ended) = window;
        let (req, test_database) = (sink.req, head_spec.test_database);
        match judged {
            Ok(verdict) if verdict.accepted => {
                if self.empty_acceptance(
                    sink,
                    mirror_path,
                    candidate,
                    head_spec.scenario,
                    &verdict.output,
                )? {
                    return Ok(());
                }
                let mut accepted_extra = json!({"candidate": candidate, "log": verdict.output, "metric": verdict.metric,
                           "stage_progress": verdict.stage_progress});
                if !verdict.ab_benchmarks.is_empty() {
                    accepted_extra["ab_benchmarks"] = json!(verdict.ab_benchmarks);
                }
                sink.gated("accepted", accepted_extra)?;
                let landing = Task {
                    state: TaskState::Landing,
                    base: Some(req.main.to_string()),
                    candidate: Some(candidate.to_string()),
                    ..req.task.clone()
                };
                if let Landing::Landed =
                    land(req.store, &self.root, req.mirror, req.source, &landing)
                        .map_err(|error| error.to_string())?
                    && let Ok(mut landed) = self.landed.lock()
                {
                    landed.push(warm::Want {
                        source: req.source.to_string(),
                        commit: candidate.to_string(),
                        scenarios: pinned(head_spec.scenarios),
                    });
                }
                Ok(())
            }
            Ok(verdict)
                if verdict.reason.trim() == SOLVED_ON_BASE
                    && req.task.objective.is_some_and(|obj| {
                        !crate::objectives::recurring(Some(self.root.as_path()), req.mission, obj)
                    }) =>
            {
                solved_on_base(
                    req.store,
                    req.mission,
                    req.task,
                    head_spec.scenario,
                    req.main,
                    &verdict.output,
                )
            }
            Ok(verdict)
                if test_database
                    && let Some(fault) =
                        host::host_fault(&verdict.reason, &verdict.output, || {
                            self.crash_in(started, ended)
                        }) =>
            {
                let (faults, backoff) = self.next_host_fault(req.mission);
                let mut extra = host_fault_fields(&fault, faults, backoff, &verdict.output);
                extra["candidate"] = json!(candidate);
                sink.gated("host_fault", Self::log_host_fault(req.task.id, extra))
            }
            Ok(verdict) => {
                let run_head = |base: &str, judged: &str| {
                    self.run_head_gate(sink, head_spec, gate_path, base, judged)
                };
                match rejection(
                    mirror_path,
                    req.main,
                    candidate,
                    branch,
                    &verdict,
                    &run_head,
                )? {
                    Rejection::Record(said, extra) => {
                        self.record_rejection(sink, said, extra, &verdict, req)
                    }
                    Rejection::HeadFailure { failure, head } => sink.record_gate_failure(
                        failure,
                        candidate,
                        branch,
                        (started, ended, test_database),
                        Some((&head, &verdict.reason)),
                    ),
                }
            }
            Err(failure) => sink.record_gate_failure(
                failure,
                candidate,
                branch,
                (started, ended, test_database),
                None,
            ),
        }
    }

    pub(super) fn stop_flag(&self) -> impl Fn() -> bool + '_ {
        move || self.stop.as_ref().is_some_and(|s| s.by().is_some())
    }

    fn next_host_fault(&self, mission: &Mission) -> (u32, Duration) {
        let faults = mission.gate_host_faults.saturating_add(1);
        (faults, host_fault_backoff(self.host.backoff, faults))
    }

    fn remote_primary(
        &self,
        req: &JudgeTask<'_>,
        candidate: &str,
        spec: &GateRunSpec<'_>,
        d6_border: Option<(
            Arc<spawn_host::CasMerkleStore>,
            spawn_host::workspace::DynRefLedger,
        )>,
    ) -> Option<RemoteJudged> {
        let refused = |failure: GateFailure, gate_ms: i64| RemoteJudged {
            judged: Err(failure),
            given: inputs::known(Some(req.main), Some(candidate)),
            env: Value::Null,
            base_check: None,
            gate_ms,
        };
        if self.adopted.is_some() {
            return self
                .remote
                .refusal("an adopted gate")
                .map(|f| refused(f, 0));
        }
        let primary = match &self.remote {
            remote::Route::Here => return None,
            remote::Route::Nodes(primary) => primary,
            remote::Route::Refused(why) => {
                println!(
                    "integrate: task {}: not judged (remote_required): {why}",
                    req.task.id
                );
                return Some(refused(remote::remote_required(why), 0));
            }
        };
        if self.remote.judges_here()
            && let Some((_, check)) = spec
                .gate_env
                .iter()
                .find(|(n, _)| n == "SPAWN_GATE_BASE_CHECK")
        {
            println!(
                "integrate: task {}: judged on this host (fallback_local): main is red on {check}; \
                 the base check runs here",
                req.task.id
            );
            return None;
        }
        let gate_prio = remote_gate_priority(req.mission, req.task, self.root.as_path());
        let request = remote::PrimaryRequest {
            task: Some(req.task.id),
            whose: format!("task {}", req.task.id),
            priority: (gate_prio > 0).then_some(gate_prio),
            prefix: "gate",
            judging_id: judging::current_id(),
            repo: req.mirror,
            base: req.main,
            candidate,
            scenarios: spec.scenarios,
            scenario: spec.scenario,
            gate_env: spec.gate_env,
            test_database: spec.test_database,
            required_labels: &req.mission.node_labels,
            d6_border,
        };
        let outcome = primary.judge(req.store, &request, &self.stop_flag());
        self.finish_remote_primary(req, candidate, spec, outcome)
    }

    fn finish_remote_primary(
        &self,
        req: &JudgeTask<'_>,
        candidate: &str,
        spec: &GateRunSpec<'_>,
        outcome: remote::PrimaryOutcome,
    ) -> Option<RemoteJudged> {
        let refused = |failure: GateFailure, gate_ms: i64| RemoteJudged {
            judged: Err(failure),
            given: inputs::known(Some(req.main), Some(candidate)),
            env: Value::Null,
            base_check: None,
            gate_ms,
        };
        match outcome {
            remote::PrimaryOutcome::Believed(b) => {
                if remote::names_no_work_failure(&b.verdict, spec.test_database) {
                    let what = format!("{}'s rejection naming no failure of the work's", b.job_id);
                    if let Some(refusal) = self.remote.refusal(&what) {
                        println!(
                            "integrate: task {}: {what}: not judged here (remote_required)",
                            req.task.id
                        );
                        return Some(refused(refusal, b.gate_ms));
                    }
                    println!(
                        "integrate: task {}: the node's rejection on {} names no failure of \
                         the work's ({} not applied): judged on this host",
                        req.task.id, b.job_id, b.belief
                    );
                    return None;
                }
                Some(RemoteJudged {
                    judged: Ok(b.verdict),
                    given: b.given,
                    env: b.env,
                    base_check: b.base_check,
                    gate_ms: b.gate_ms,
                })
            }
            remote::PrimaryOutcome::Local { why, .. } => {
                println!(
                    "integrate: task {}: judged on this host (fallback_local): {why}",
                    req.task.id
                );
                None
            }
            remote::PrimaryOutcome::Refused {
                why,
                log,
                gate_ms,
                class,
            } => {
                println!(
                    "integrate: task {}: not judged (remote_required): {why}",
                    req.task.id
                );
                Some(refused(remote::refusal_failure(&why, log, class), gate_ms))
            }
            remote::PrimaryOutcome::Stopped => Some(refused(
                GateFailure::Aborted {
                    reason: gate::STOPPED.to_string(),
                    log: String::new(),
                },
                0,
            )),
            remote::PrimaryOutcome::Unjudged(u) => Some(node_unjudged(req.task.id, *u)),
        }
    }

    fn head_on_node(
        &self,
        store: &PostgresStore,
        task: &Task,
        head: &remote::HeadRequest<'_>,
    ) -> Option<HeadNodeRun> {
        let remote::Route::Nodes(primary) = &self.remote else {
            return None;
        };
        let head_prio = spawn_core::feature_priority::PriorityBand::P2
            .gate_job_priority(task.is_main_green_repair());
        let request = remote::PrimaryRequest {
            task: Some(task.id),
            whose: format!("task {}'s head", task.id),
            priority: (head_prio > 0).then_some(head_prio),
            prefix: "gate",
            judging_id: judging::current_id(),
            repo: head.mirror,
            base: head.base,
            candidate: head.head,
            scenarios: head.scenarios,
            scenario: head.scenario,
            gate_env: head.gate_env,
            test_database: head.test_database,
            required_labels: head.required_labels,
            d6_border: None,
        };
        let refused_head = |why: &str, log: String, gate_ms: i64, class: remote::RefusalClass| {
            println!(
                "integrate: task {}: the head {} alone not judged (remote_required): {why}",
                task.id,
                short_commit(head.head)
            );
            HeadNodeRun {
                result: Err(remote::refusal_failure(why, log, class)),
                gate_ms,
            }
        };
        Some(match primary.judge(store, &request, &self.stop_flag()) {
            remote::PrimaryOutcome::Believed(b) => HeadNodeRun {
                result: Ok((b.verdict, b.given)),
                gate_ms: b.gate_ms,
            },
            remote::PrimaryOutcome::Stopped => HeadNodeRun {
                result: Err(GateFailure::Aborted {
                    reason: gate::STOPPED.to_string(),
                    log: String::new(),
                }),
                gate_ms: 0,
            },
            remote::PrimaryOutcome::Unjudged(u) => {
                let remote::Unjudged {
                    failure,
                    why,
                    log,
                    gate_ms,
                    ..
                } = *u;
                match failure {
                    Some(f) => HeadNodeRun {
                        result: Err(f),
                        gate_ms,
                    },
                    None => refused_head(&why, log, gate_ms, remote::RefusalClass::Transient {}),
                }
            }
            remote::PrimaryOutcome::Refused {
                why,
                log,
                gate_ms,
                class,
            }
            | remote::PrimaryOutcome::Local {
                why,
                log,
                gate_ms,
                class,
            } => refused_head(&why, log, gate_ms, class),
        })
    }

    fn log_host_fault(task: i64, extra: Value) -> Value {
        println!(
            "integrate: task {task}: {}",
            extra["reason"].as_str().unwrap_or_default()
        );
        extra
    }

    fn gate_host_fault(&self, mission: &Mission, task: i64, failure: &GateFailure) -> Value {
        let (faults, backoff) = self.next_host_fault(mission);
        Self::log_host_fault(task, gate_host_fault_fields(failure, faults, backoff))
    }

    fn cannot_judge(&self, mission: &Mission, task: i64, scenario: &str, log: &str) -> Value {
        let (faults, backoff) = self.next_host_fault(mission);
        Self::log_host_fault(task, cannot_judge_fields(scenario, faults, backoff, log))
    }

    fn load_sensitive(
        &self,
        mission: &Mission,
        task: &Task,
        pushed: &str,
        scenario: &str,
        log: &str,
        named: &[String],
    ) -> Value {
        let (again, mut scenarios) = match task.load_sensitive_state() {
            Ok(
                LoadSensitiveState::Observed {
                    pushed: prev,
                    scenarios,
                }
                | LoadSensitiveState::Parked {
                    pushed: prev,
                    scenarios,
                },
            ) if prev == pushed => (true, scenarios.to_vec()),
            _ => (false, Vec::new()),
        };
        for name in named {
            if !scenarios.contains(name) {
                scenarios.push(name.clone());
            }
        }
        if again {
            let owners = scenario_owners(&self.root, &scenarios);
            return Self::log_host_fault(
                task.id,
                load_sensitive_parked_fields(pushed, &scenarios, &owners, log),
            );
        }
        let (faults, backoff) = self.next_host_fault(mission);
        let mut extra = cannot_judge_fields(scenario, faults, backoff, log);
        extend_json(
            &mut extra,
            &json!({
                "evidence": LOAD_SENSITIVE,
                "pushed": pushed,
                "sensitive": scenarios,
                "reason": format!(
                    "host fault: {} load-sensitive on this task's pushed commit (failed at load, passed \
                     alone as the base does); not a verdict on the work, judged again in {}; a second time \
                     on the same pushed commit parks it",
                    scenarios.join(", "),
                    spoken(backoff)
                ),
            }),
        );
        Self::log_host_fault(task.id, extra)
    }

    fn crash_in(&self, started: i64, ended: i64) -> Vec<String> {
        let Some(path) = &self.host.server_log else {
            no_server_log(&format!("{TEST_DATABASE_LOG} is unset"));
            return Vec::new();
        };
        match host::read_log(path) {
            Ok(text) => host::crash_lines(&text, started, ended),
            Err(e) => {
                no_server_log(&format!(
                    "{TEST_DATABASE_LOG} ({}) cannot be read: {e}",
                    path.display()
                ));
                Vec::new()
            }
        }
    }
}

const SILENT_REPEAT_LIMIT: u32 = 3;
const SILENT_REPEAT_SCENARIO: &str = "integrator-silent-repeat";

const DURATION_UNITS: &[&str] = &[
    "milliseconds",
    "millisecond",
    "msecs",
    "msec",
    "seconds",
    "second",
    "secs",
    "sec",
    "minutes",
    "minute",
    "mins",
    "min",
    "hours",
    "hour",
    "hrs",
    "hr",
    "ms",
    "s",
    "m",
    "h",
];

pub(crate) fn silent_repeat_key(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len());
    let mut rest = reason;
    while let Some(ch) = rest.chars().next() {
        if ch.is_whitespace() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            rest = &rest[ch.len_utf8()..];
        } else if let Some(len) = iso_timestamp_bytes(rest) {
            out.push_str("<ts>");
            rest = &rest[len..];
        } else if ch == '/' {
            let end = rest[1..]
                .find(|c: char| !matches!(c, 'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | '-' | '~' | '/'))
                .map_or(rest.len(), |i| i + 1);
            if end > 1 {
                out.push_str("<path>");
                rest = &rest[end..];
            } else {
                out.push(ch);
                rest = &rest[1..];
            }
        } else if ch.is_ascii_hexdigit() {
            if ch.is_ascii_digit()
                && let Some(len) = duration_token_bytes(rest)
            {
                out.push_str("<dur>");
                rest = &rest[len..];
                continue;
            }
            let hex_len = rest
                .find(|c: char| !c.is_ascii_hexdigit())
                .unwrap_or(rest.len());
            if hex_len >= 7 {
                let all_digits = rest.as_bytes()[..hex_len].iter().all(u8::is_ascii_digit);
                out.push_str(if all_digits && hex_len == 13 {
                    "<ms>"
                } else {
                    "<hex>"
                });
                rest = &rest[hex_len..];
            } else {
                out.push(ch);
                rest = &rest[1..];
            }
        } else {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out.trim().to_string()
}

fn iso_timestamp_bytes(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let two = |p: usize| {
        b.get(p..p + 2)
            .is_some_and(|w| w[0].is_ascii_digit() && w[1].is_ascii_digit())
    };
    if !(two(0) && two(2) && b.get(4) == Some(&b'-') && two(5) && b.get(7) == Some(&b'-') && two(8))
    {
        return None;
    }
    let mut pos = 10;
    if matches!(b.get(pos), Some(b'T' | b' '))
        && two(pos + 1)
        && b.get(pos + 3) == Some(&b':')
        && two(pos + 4)
        && b.get(pos + 6) == Some(&b':')
        && two(pos + 7)
    {
        pos += 9;
        if b.get(pos) == Some(&b'.') && b.get(pos + 1).is_some_and(u8::is_ascii_digit) {
            pos += 2;
            while b.get(pos).is_some_and(u8::is_ascii_digit) {
                pos += 1;
            }
        }
        if matches!(b.get(pos), Some(b'Z' | b'z')) {
            pos += 1;
        } else if matches!(b.get(pos), Some(b'+' | b'-')) && two(pos + 1) {
            pos += 3;
            if b.get(pos) == Some(&b':') && two(pos + 1) {
                pos += 3;
            } else if two(pos) {
                pos += 2;
            }
        }
    }
    Some(pos)
}

fn duration_token_bytes(s: &str) -> Option<usize> {
    let mut pos = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    if s.as_bytes().get(pos) == Some(&b'.')
        && s.as_bytes().get(pos + 1).is_some_and(u8::is_ascii_digit)
    {
        pos += 2 + s[pos + 2..]
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(s.len() - pos - 2);
    }
    let rest = &s[pos..];
    let ws = rest.len() - rest.trim_start().len();
    let tail = &rest[ws..];
    DURATION_UNITS.iter().find_map(|unit| {
        let after = tail.strip_prefix(unit)?;
        (!after.starts_with(|c: char| c.is_ascii_alphabetic())).then_some(pos + ws + unit.len())
    })
}

#[derive(Default)]
struct SilentRepeatTracker {
    episodes: Mutex<HashMap<i64, SilentRepeatEpisode>>,
}

#[derive(Default)]
struct SilentRepeatEpisode {
    revision: i32,
    shape: String,
    streak: u32,
    bounds: u32,
}

struct SilentNote {
    streak: u32,
    bounds: u32,
}

impl SilentRepeatTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn note(&self, task: i64, revision: i32, reason: &str) -> SilentNote {
        let shape = silent_repeat_key(reason);
        let mut episodes = lock_unpoison(&self.episodes);
        let ep = episodes.entry(task).or_default();
        if ep.revision == revision && ep.shape == shape {
            ep.streak = ep.streak.saturating_add(1);
        } else {
            *ep = SilentRepeatEpisode {
                revision,
                shape,
                streak: 1,
                bounds: 0,
            };
        }
        SilentNote {
            streak: ep.streak,
            bounds: ep.bounds,
        }
    }

    fn mark_bound(&self, task: i64) {
        if let Some(ep) = lock_unpoison(&self.episodes).get_mut(&task) {
            ep.streak = 0;
            ep.bounds = ep.bounds.saturating_add(1);
        }
    }

    fn reset(&self, task: i64) {
        lock_unpoison(&self.episodes).remove(&task);
    }

    fn prune(&self, live: &HashSet<i64>) {
        lock_unpoison(&self.episodes).retain(|task, _| live.contains(task));
    }
}

struct OutcomeEnv<'a> {
    store: &'a PostgresStore,
    task: &'a Task,
    main: &'a str,
    mission: i64,
    silent: &'a SilentRepeatTracker,
    backoff_base: Duration,
    host_cap: u32,
    scenarios: u32,
    scenario_names: &'a [String],
}

fn live_task_mission<'a>(missions: &'a [Mission], task: &Task) -> Option<&'a Mission> {
    missions.iter().find(|m| {
        m.tasks
            .iter()
            .any(|t| t.id == task.id && t.state == task.state && t.revisions == task.revisions)
    })
}

fn abort_backoff_for(prior_aborts: u32) -> i64 {
    let text = crate::config::env_value("SPAWN_GATE_ABORT_BACKOFF_SECS");
    abort_backoff_ms(prior_aborts.saturating_add(1), text.as_deref())
}

fn abort_backoff_for_fenced(prior_aborts: u32, next_strikes: i32) -> i64 {
    let strike_streak = u32::try_from(next_strikes.max(1)).unwrap_or(HALT_AFTER);
    abort_backoff_for(strike_streak.saturating_sub(1).max(prior_aborts))
}

fn judged_or_aborted(env: &OutcomeEnv<'_>, judging: impl FnOnce() -> Result<bool, String>) {
    let reason = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(judging)) {
        Ok(Ok(_)) => return env.silent.reset(env.task.id),
        Ok(Err(error)) => {
            eprintln!(
                "integrate: mission {}: task {}: {error}",
                env.mission, env.task.id
            );
            if is_gate_evidence_gap_error(&error) {
                // `Judge::gated` already persisted one named, backoff'd
                // `gate_evidence_gap` infrastructure record for this mismatch;
                // do not stack a silent-repeat episode and burn more gates
                // before the contract mismatch is surfaced.
                env.silent.reset(env.task.id);
                return;
            }
            let note = env.silent.note(env.task.id, env.task.revisions, &error);
            if note.streak < SILENT_REPEAT_LIMIT {
                return;
            }
            match bound_silent_repeat(env, &error, note.bounds) {
                Ok(Some(verdict)) => {
                    println!("integrate: task {} gated: {verdict}", env.task.id);
                    if verdict == "host_fault" {
                        env.silent.mark_bound(env.task.id);
                    } else {
                        env.silent.reset(env.task.id);
                    }
                }
                Ok(None) => env.silent.reset(env.task.id),
                Err(e) => eprintln!(
                    "integrate: mission {}: task {}: record the bounded repeat: {e}",
                    env.mission, env.task.id
                ),
            }
            return;
        }
        Err(panic) => format!(
            "the judging panicked: {}",
            panic
                .downcast_ref::<&str>()
                .map(ToString::to_string)
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default()
        ),
    };
    eprintln!(
        "integrate: mission {}: task {}: {reason}",
        env.mission, env.task.id
    );
    match abort_unrecorded(env, &reason) {
        Ok(Some(verdict)) => println!("integrate: task {} gated: {verdict}", env.task.id),
        Ok(None) => {}
        Err(e) => eprintln!(
            "integrate: mission {}: task {}: record the abort: {e}",
            env.mission, env.task.id
        ),
    }
}

fn record_unverdict_outcome(
    env: &OutcomeEnv<'_>,
    mut rec: Value,
    stale_label: &str,
) -> Result<Option<&'static str>, String> {
    let missions = parse_gated_missions(env.store.gated_missions().se()?)?;
    let Some(mission) = live_task_mission(&missions, env.task) else {
        return Ok(None);
    };
    let verdict_raw = rec["verdict"].as_str().unwrap_or_default().to_owned();
    let (fenced_verdict, next_strikes) = fence_settlement_verdict(mission, &verdict_raw, &rec);
    if fenced_verdict != verdict_raw {
        rec["verdict"] = json!(fenced_verdict);
    }
    if fenced_verdict == "aborted" && rec.get("backoff_ms").is_none() {
        rec["backoff_ms"] = json!(abort_backoff_for_fenced(mission.gate_aborts, next_strikes));
    }
    if matches!(rec["verdict"].as_str(), Some("host_fault" | "aborted"))
        && rec.get("gate_ms").is_none()
    {
        rec["gate_ms"] = json!(0);
    }
    match mission.source.as_deref().map(|s| main_moved(s, env.main)) {
        Some(Ok(Some(now))) => {
            let reason = rec["reason"].as_str().unwrap_or_default();
            let mut stale = stale_on_main_move(env.main, &now, stale_label, reason);
            extend_json(
                &mut stale,
                &json!({
                    "id": env.task.id, "revision": env.task.revisions,
                    "scenarios": env.scenarios, "scenario_names": env.scenario_names,
                }),
            );
            record(env.store, &stale)?;
            Ok(Some("stale"))
        }
        other => {
            if let Some(Err(e)) = other {
                eprintln!("integrate: task {}: where main is now: {e}", env.task.id);
                rec["main_read"] = json!(e);
            }
            record(env.store, &rec)?;
            Ok(Some(match rec["verdict"].as_str() {
                Some("aborted") => "aborted",
                Some("host_fault") => "host_fault",
                Some("stale") => "stale",
                _ => "recorded",
            }))
        }
    }
}

fn bound_silent_repeat(
    env: &OutcomeEnv<'_>,
    error: &str,
    prior_bounds: u32,
) -> Result<Option<&'static str>, String> {
    let missions = parse_gated_missions(env.store.gated_missions().se()?)?;
    let faults = missions
        .iter()
        .find(|m| m.id == env.mission)
        .map_or(1, |m| m.gate_host_faults.saturating_add(1));
    let backoff = host_fault_backoff(env.backoff_base, faults);
    let reason = format!(
        "host fault: the same judging failure shape repeated {SILENT_REPEAT_LIMIT} times in a row and \
         the silent re-judge loop was bounded; the last error was: {error}; not a verdict on the \
         work, judged again in {}",
        spoken(backoff)
    );
    let fault = json!({
        "type": "task.gated", "id": env.task.id, "verdict": "host_fault",
        "revision": env.task.revisions, "base": env.main, "reason": reason,
        "evidence": verdicts::CANNOT_JUDGE, "scenario": SILENT_REPEAT_SCENARIO,
        "host_faults": faults,
        "backoff_ms": u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX),
        "escalate": faults == HOST_FAULT_ESCALATE_AT,
    });
    if prior_bounds >= env.host_cap {
        let capped = verdicts::capped_host_fault(
            env.task,
            env.main,
            i64::from(prior_bounds),
            env.host_cap,
            fault,
        );
        let mut aborted = json!({
            "type": "task.gated", "id": env.task.id, "verdict": "aborted",
            "revision": env.task.revisions, "base": env.main,
        });
        extend_json(&mut aborted, &capped);
        return record_unverdict_outcome(env, aborted, "aborted");
    }
    record_unverdict_outcome(env, fault, "host_fault")
}

fn gate_log(judged: &Result<gate::Verdict, GateFailure>) -> Option<&str> {
    match judged {
        Ok(v) => Some(&v.output),
        Err(f) => gate_failure_log(f),
    }
}

fn abort_unrecorded(env: &OutcomeEnv<'_>, reason: &str) -> Result<Option<&'static str>, String> {
    record_unverdict_outcome(
        env,
        json!({
            "type": "task.gated", "id": env.task.id, "verdict": "aborted",
            "revision": env.task.revisions, "base": env.main, "reason": reason,
        }),
        "aborted",
    )
}

use spawn_core::time::now_ms;

fn gate_wait(mission: &Mission, task: &Task) -> Option<(Wait, String)> {
    let now = mission.now_ms?;
    if let Some(wait) = room_wait(mission, now) {
        return Some((
            Wait::Room,
            format!(
                "integrate: mission {}: the gate had no room; task {} is judged again in {}s",
                mission.id,
                task.id,
                wait.as_secs()
            ),
        ));
    }
    if let Some(wait) = host_wait(mission, now) {
        let fault_task = mission.gate_host_task.unwrap_or(task.id);
        return Some((
            Wait::HostFault,
            format!(
                "integrate: mission {}: the gate's last run on task {fault_task} was a host fault \
                 ({} in a row); task {} is judged again in {}s",
                mission.id,
                mission.gate_host_faults,
                task.id,
                wait.as_millis().div_ceil(1000)
            ),
        ));
    }
    abort_wait(mission, now).map(|wait| {
        (
            Wait::Abort,
            format!(
                "integrate: mission {}: the gate's last run on task {} aborted as \
                 infrastructure ({} abort(s) in a row); it is judged again in {}s",
                mission.id,
                task.id,
                mission.gate_aborts,
                wait.as_millis().div_ceil(1000)
            ),
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NightlyRed {
    pub(crate) since: String,
    pub(crate) failed: Vec<String>,
}

pub(crate) fn nightly_red(root: &Path, source: &str) -> Option<NightlyRed> {
    let name = Path::new(source).file_name()?.to_str()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return None;
    }
    let fact: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("nightly").join(format!("{name}.json"))).ok()?,
    )
    .ok()?;
    let since = fact["red_since"].as_str().filter(|s| !s.is_empty())?;
    let failed = fact["failed"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some(NightlyRed {
        since: since.to_string(),
        failed,
    })
}

pub(crate) fn controller_commit(scenarios: &Path) -> Option<String> {
    let physical = std::fs::canonicalize(scenarios).unwrap_or_else(|_| scenarios.to_path_buf());
    let parts: Vec<&std::ffi::OsStr> = physical.iter().collect();
    parts.windows(2).find_map(|pair| {
        if pair[0] != "controllers" {
            return None;
        }
        let (_, commit) = pair[1].to_str()?.rsplit_once('-')?;
        (commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| commit.to_ascii_lowercase())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControllerLag {
    No,
    Behind(String),
    Unknown(String),
}

pub(crate) fn controller_behind(
    repository: &Path,
    scenarios: &Path,
    landed: &str,
    now: impl FnOnce(&str) -> Result<CommitNow, String>,
) -> Result<ControllerLag, String> {
    let Some(recorded) = controller_commit(scenarios) else {
        return Ok(ControllerLag::No);
    };
    let controller = match now(&recorded)?.id_or_why("the controller's commit", &recorded) {
        Ok(c) => c,
        Err(why) => return Ok(ControllerLag::Unknown(why)),
    };
    if landed.eq_ignore_ascii_case(&controller) {
        return Ok(ControllerLag::No);
    }
    let behind = sources::git(&[
        "-C",
        &repository.to_string_lossy(),
        "merge-base",
        "--is-ancestor",
        &controller,
        landed,
    ])
    .is_ok();
    Ok(if behind {
        ControllerLag::Behind(controller)
    } else {
        ControllerLag::No
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Wait {
    Room,
    HostFault,
    Abort,
    Red,
    Gate,
    Cpu,
    Controller,
    ControllerUnknown,
    NightlyRed,
    Parked,
    UpstreamPr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    Now,
    Before,
}

#[derive(Debug, Clone, Deserialize)]
struct SourceHold {
    source: String,
    hold: i64,
    expires_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct SourceHolds {
    now_ms: i64,
    #[serde(default)]
    holds: Vec<SourceHold>,
}

fn expire_holds(store: &PostgresStore) -> Result<(), String> {
    let holds: SourceHolds = serde_json::from_value(store.source_holds().se()?)
        .map_err(|e| format!("source holds: {e}"))?;
    for hold in holds.holds.iter().filter(|h| h.expires_ms <= holds.now_ms) {
        match store.hold_expired(&hold.source, hold.hold) {
            Ok(event) => println!(
                "integrate: the owner's hold {} on {} reached its bound: expired (record {event}); \
                 landings there resume",
                hold.hold, hold.source
            ),
            Err(e) => eprintln!(
                "integrate: the owner's hold {} on {}: {e}",
                hold.hold, hold.source
            ),
        }
    }
    Ok(())
}

pub(crate) fn record(store: &PostgresStore, value: &Value) -> Result<(), String> {
    record_id(store, value).map(|_| ())
}

pub(crate) fn record_id(store: &PostgresStore, value: &Value) -> Result<i64, String> {
    store.integrator_record(&judging::named(&bound(value))).se()
}

fn gate_event_is_quality(value: &Value) -> bool {
    matches!(
        spawn_core::grading::AttemptFailureKind::of_gate_event_with_note(
            value["verdict"].as_str().unwrap_or_default(),
            value["refusal_kind"].as_str(),
            value["reason"].as_str(),
            value["note"].as_str(),
        ),
        Some(spawn_core::grading::AttemptFailureKind::AgentQuality {})
    )
}

pub(crate) fn record_gated(store: &PostgresStore, value: &Value) -> Result<Option<Value>, String> {
    let task = value["id"].as_i64();
    let verdict = value["verdict"].as_str().unwrap_or_default();
    let is_quality = gate_event_is_quality(value);
    let reroute = match task
        .filter(|_| is_quality)
        .map(|t| crate::grading::gate_reroute(store, t, verdict))
    {
        Some(Ok(r)) => r,
        Some(Err(e)) => {
            eprintln!("integrate: task {task:?}: agent grading's step-up not read: {e}");
            None
        }
        None => None,
    };
    let bounded = bound(value);
    let named = judging::named(&bounded);
    let unrouted = match reroute {
        Some(crate::missions::ReworkReroute {
            route: Ok(d),
            revision,
            ..
        }) => match store.integrator_record_rerouted(
            &named,
            &d.preset_id,
            revision,
            d.routed_difficulty,
        ) {
            Ok((_, rerouted)) => return Ok(Some(rerouted)),
            Err(e) => Some(format!(
                "the gate's rework step-up to preset {} was refused ({e}): the verdict is recorded alone",
                d.preset_id
            )),
        },
        Some(crate::missions::ReworkReroute { route: Err(e), .. }) => Some(format!(
            "the gate's rejection steps its rework up, but {e}: it stays on its preset"
        )),
        None => None,
    };
    store.integrator_record(&named).se()?;
    if let Some(why) = unrouted {
        eprintln!("integrate: task {task:?}: {why}");
    }
    Ok(None)
}

pub(crate) fn verdict_class(verdict: &str) -> Option<&'static str> {
    match verdict {
        "accepted" | "rejected" | "conflict" | "incompatible" => Some("code"),
        "aborted" | "host_fault" | "no_room" => Some("infrastructure"),
        "stale" => Some("superseded"),
        _ => None,
    }
}

fn bound(value: &Value) -> Value {
    let mut value = value.clone();
    if value["type"] != "task.gated" {
        return value;
    }
    if let Some(class) = verdict_class(value["verdict"].as_str().unwrap_or_default()) {
        value["class"] = json!(class);
    }
    if value.get("inputs").is_none() {
        value["inputs"] = inputs::known(value["base"].as_str(), value["candidate"].as_str());
    }
    if value.get("env").is_none() {
        value["env"] = Value::Null;
    }
    value
}

fn trimmed_nonempty(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn attach_gate_attestation(
    store: &PostgresStore,
    d6_store: &spawn_host::CasMerkleStore,
    task_id: i64,
    rec: &mut Value,
) -> Result<(), String> {
    let has_contract = store.task_contract_held(task_id).se()?.is_some();
    let Some(ctx) = store.task_signing_context(task_id).se()? else {
        if has_contract {
            return Err(format!(
                "contracted task {task_id} lacks sealed handoff or D6 snapshots for gate attestation"
            ));
        }
        return Ok(());
    };
    let candidate_str = trimmed_nonempty(rec.get("candidate").and_then(Value::as_str))
        .ok_or_else(|| format!("task {task_id} accepted record lacks candidate"))?;
    let verifier = trimmed_nonempty(crate::config::env_value("SPAWN_GATE_VERIFIER").as_deref())
        .or_else(|| trimmed_nonempty(rec["env"]["host"].as_str()))
        .unwrap_or_else(|| "spawn-integrator".to_string());
    let key_path = trimmed_nonempty(
        crate::config::env_value("SPAWN_GATE_SIGNING_KEY_FILE").as_deref(),
    )
    .ok_or_else(|| {
        format!(
            "contracted task {task_id} requires SPAWN_GATE_SIGNING_KEY_FILE for gate attestation"
        )
    })?;
    let verifier_digest = resolve_gate_verifier_digest(&rec["inputs"], &rec["env"])?;
    rec["handoff_digest"] = json!(ctx.handoff_digest.to_string());
    rec["handoff_commit"] = json!(ctx.handoff.commit.as_str());
    rec["verifier"] = json!(verifier);
    rec["verifier_digest"] = json!(verifier_digest.to_string());
    let sig = sign_gate_attestation(
        store,
        d6_store,
        &ctx,
        rec,
        (&candidate_str, &verifier, verifier_digest),
        Path::new(&key_path),
    )?;
    rec["attestation_signature"] = json!(sig);
    Ok(())
}

pub(super) fn resolve_gate_verifier_digest(
    inputs: &Value,
    env: &Value,
) -> Result<spawn_core::coord::Sha256, String> {
    let parse_field =
        |val: &Value, key: &str, scope: &str| -> Result<spawn_core::coord::Sha256, String> {
            let hex = trimmed_nonempty(val.get(key).and_then(Value::as_str))
                .ok_or_else(|| format!("{scope} missing {key} required for verifier_digest"))?;
            format!("sha256:{hex}")
                .parse()
                .map_err(|e| format!("{scope} invalid {key} {hex:?}: {e}"))
        };
    let scenarios_digest = parse_field(inputs, "scenarios_sha256", "gate inputs")?;
    let gate_digest = parse_field(env, "gate_script_sha256", "gate env")?;
    let mut preimage = Vec::from(b"spawn-gate-verifier-v1".as_slice());
    preimage.extend_from_slice(scenarios_digest.as_bytes());
    preimage.extend_from_slice(gate_digest.as_bytes());
    Ok(spawn_core::coord::Sha256::of(&preimage))
}

fn normalize_scenario_token(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    base.strip_suffix(".sh").unwrap_or(base).to_owned()
}

fn collect_norm_set(value: Option<&Value>) -> BTreeSet<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(normalize_scenario_token)
        .filter(|s| !s.is_empty())
        .collect()
}

const CARGO_TARGET_PREFIX: &str = "cargo-target::";

fn matches_test_token(entry: &str, expected: &str) -> bool {
    let (entry, expected) = (entry.trim(), expected.trim());
    !entry.starts_with(CARGO_TARGET_PREFIX)
        && (entry == expected
            || entry
                .strip_prefix(expected)
                .is_some_and(|r| r.starts_with("::"))
            || entry
                .strip_suffix(expected)
                .is_some_and(|p| p.ends_with("::")))
}

fn take_flag_value<'a>(
    tokens: &[&'a str],
    i: &mut usize,
    tok: &'a str,
    prefix: &str,
) -> Option<&'a str> {
    if let Some(val) = tok.strip_prefix(prefix) {
        return (!val.is_empty() && !val.starts_with('-')).then_some(val);
    }
    let next = tokens.get(*i + 1).copied()?;
    if next.is_empty() || next.starts_with('-') {
        return None;
    }
    *i += 1;
    Some(next)
}

struct CargoClause<'a> {
    pkg: &'a str,
    targets: Vec<(&'a str, Option<&'a str>)>,
    filters: Vec<&'a str>,
}

fn parse_cargo_clause(clause: &str) -> Option<CargoClause<'_>> {
    let tokens: Vec<&str> = clause.split_whitespace().collect();
    if tokens.first().copied() != Some("cargo") || tokens.get(1).copied() != Some("test") {
        return None;
    }
    let (mut pkg, mut after_sep) = (None::<&str>, false);
    let (mut targets, mut filters) = (Vec::new(), Vec::new());
    let mut i = 2;
    while i < tokens.len() {
        let tok = tokens[i];
        if after_sep {
            if !tok.starts_with('-') {
                filters.push(tok);
            }
            i += 1;
            continue;
        }
        match tok {
            "--" => after_sep = true,
            "-p" | "--package" => pkg = Some(take_flag_value(&tokens, &mut i, tok, "__none__")?),
            t if t.starts_with("-p=") => pkg = Some(take_flag_value(&tokens, &mut i, t, "-p=")?),
            t if t.starts_with("--package=") => {
                pkg = Some(take_flag_value(&tokens, &mut i, t, "--package=")?);
            }
            "--test" => targets.push((
                "test",
                Some(take_flag_value(&tokens, &mut i, tok, "__none__")?),
            )),
            t if t.starts_with("--test=") => targets.push((
                "test",
                Some(take_flag_value(&tokens, &mut i, t, "--test=")?),
            )),
            "--bin" => targets.push((
                "bin",
                Some(take_flag_value(&tokens, &mut i, tok, "__none__")?),
            )),
            t if t.starts_with("--bin=") => {
                targets.push(("bin", Some(take_flag_value(&tokens, &mut i, t, "--bin=")?)));
            }
            "--lib" => targets.push(("lib", None)),
            "--doc" => targets.push(("doc", None)),
            t if t.starts_with('-') => {}
            other => filters.push(other),
        }
        i += 1;
    }
    Some(CargoClause {
        pkg: pkg.filter(|p| !p.is_empty())?,
        targets,
        filters,
    })
}

fn matches_cargo_clause(verified_tests: &[&str], clause: &str) -> bool {
    let Some(c) = parse_cargo_clause(clause) else {
        return false;
    };
    if c.targets.is_empty() {
        let pkg_prefix = format!("{CARGO_TARGET_PREFIX}{}::", c.pkg);
        if !verified_tests
            .iter()
            .any(|e| e.trim().starts_with(&pkg_prefix))
        {
            return false;
        }
    } else if c.targets.iter().any(|&(kind, name)| {
        let prefix = match name {
            Some(n) => format!("{CARGO_TARGET_PREFIX}{}::{kind}::{n}", c.pkg),
            None => format!("{CARGO_TARGET_PREFIX}{}::{kind}::", c.pkg),
        };
        !verified_tests.iter().any(|e| match name {
            Some(_) => e.trim() == prefix,
            None => e.trim().starts_with(&prefix),
        })
    }) {
        return false;
    }
    c.filters.iter().all(|f| {
        verified_tests.iter().any(|e| {
            let t = e.trim();
            !t.starts_with(CARGO_TARGET_PREFIX) && (matches_test_token(t, f) || t.contains(f))
        })
    })
}

fn verified_test_evidence_matches(verified_tests: &[&str], expected: &str) -> bool {
    let trimmed = expected.trim();
    if verified_tests
        .iter()
        .any(|e| matches_test_token(e, trimmed))
    {
        return true;
    }
    if !trimmed.starts_with("cargo test") {
        return false;
    }
    let mut clauses = trimmed.split("&&").map(str::trim).peekable();
    clauses.peek().is_some() && clauses.all(|c| matches_cargo_clause(verified_tests, c))
}

/// Evidence marker for an accepted gate verdict that the contract evidence
/// check refused because the record lacked the required per-test/check/scenario
/// evidence. It is an infrastructure/contract gap between the gate verdict
/// shape and the integrator's evidence contract — never a verdict on the work
/// and never a host-capacity fault — so it is named in full and counted apart
/// from genuine host faults (see `TASK_HOST_FAULTS` and the
/// `host_fault_streak` alert SQL).
pub(crate) const GATE_EVIDENCE_GAP: &str = "gate_evidence_gap";

/// The exact refusal prefixes emitted by
/// [`verify_gate_acceptance_evidence_with_review`] for missing evidence.
pub(crate) fn is_gate_evidence_gap_error(error: &str) -> bool {
    error.contains("gate verdict lacks verified test evidence for Test(")
        || error.contains("gate verdict lacks passed check evidence for Check(")
        || error.contains("gate verdict lacks executed Scenario(")
}

/// Builds the surfaced infrastructure record for an evidence-contract mismatch.
///
/// The record keeps the accepted verdict's own evidence lists (`passed`,
/// `verified_tests`, …) so an operator can see what the gate actually carried,
/// and names the exact missing evidence in `missing_evidence`/`reason`. It is a
/// `host_fault` verdict so the existing bounded backoff re-judges the task, but
/// its `evidence` marker excludes it from host-fault caps and the
/// `host_fault_streak` alert.
pub(crate) fn gate_evidence_gap_fault(
    task_id: i64,
    revision: i32,
    main: &str,
    accepted: &Value,
    error: &str,
    backoff: Duration,
) -> Value {
    let mut fault = accepted.clone();
    fault["type"] = json!("task.gated");
    fault["id"] = json!(task_id);
    fault["revision"] = json!(revision);
    fault["base"] = json!(main);
    fault["verdict"] = json!("host_fault");
    fault["evidence"] = json!(GATE_EVIDENCE_GAP);
    fault["missing_evidence"] = json!(error);
    fault["evidence_gap"] = json!(true);
    fault["escalate"] = json!(false);
    fault["backoff_ms"] = json!(u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX));
    if fault.get("gate_ms").is_none() {
        fault["gate_ms"] = json!(0);
    }
    fault["reason"] = json!(format!(
        "gate evidence contract mismatch: the node's gate was believed accepted but its verdict \
         record lacks the verified evidence this task's contract requires: {error}; this is a \
         gate/controller evidence-contract gap, not a verdict on the work and not a host fault, \
         so it is counted apart from host-fault streaks and judged again after backoff"
    ));
    // The accepted attestation was never signed; drop any half-populated fields.
    if let Some(obj) = fault.as_object_mut() {
        obj.remove("attestation_signature");
        obj.remove("handoff_digest");
        obj.remove("handoff_commit");
        obj.remove("verifier");
        obj.remove("verifier_digest");
    }
    fault
}

#[cfg(test)]
pub(super) fn verify_gate_acceptance_evidence(
    acceptance: &[spawn_core::coord::Acceptance],
    record_value: &Value,
) -> Result<(), String> {
    verify_gate_acceptance_evidence_with_review(acceptance, record_value, false)
}

pub(super) fn verify_gate_acceptance_evidence_with_review(
    acceptance: &[spawn_core::coord::Acceptance],
    record_value: &Value,
    has_signed_review: bool,
) -> Result<(), String> {
    use spawn_core::coord::Acceptance;

    if record_value.get("verdict").and_then(Value::as_str) != Some("accepted") {
        return Err("cannot sign gate attestation unless verdict is accepted".to_string());
    }
    if record_value.get("probe").and_then(Value::as_bool) == Some(true) {
        return Err("cannot sign full gate acceptance on a red-main probe verdict".to_string());
    }
    let mut excluded = collect_norm_set(record_value.get("quarantined"));
    excluded.extend(collect_norm_set(record_value.get("main_red_scenarios")));
    let passed: BTreeSet<String> = collect_norm_set(record_value.get("passed"))
        .difference(&excluded)
        .cloned()
        .collect();
    let task_scenario = record_value
        .get("inputs")
        .and_then(|i| i.get("scenario"))
        .and_then(Value::as_str)
        .map(normalize_scenario_token)
        .filter(|s| !s.is_empty() && !excluded.contains(s));
    let verified_tests: Vec<&str> = record_value
        .get("verified_tests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for item in acceptance {
        match item {
            Acceptance::Check { name } => {
                let norm = normalize_scenario_token(name.as_str());
                if !passed.contains(&norm) && !passed.contains(&format!("check-{norm}")) {
                    return Err(format!(
                        "gate verdict lacks passed check evidence for Check({})",
                        name.as_str()
                    ));
                }
            }
            Acceptance::Scenario { name } => {
                let norm = normalize_scenario_token(name.as_str());
                if !passed.contains(&norm) && task_scenario.as_deref() != Some(norm.as_str()) {
                    return Err(format!(
                        "gate verdict lacks executed Scenario({}) evidence",
                        name.as_str()
                    ));
                }
            }
            Acceptance::Test { name } => {
                if !passed.contains("check-tests")
                    || !verified_test_evidence_matches(&verified_tests, name.as_str())
                {
                    return Err(format!(
                        "gate verdict lacks verified test evidence for Test({})",
                        name.as_str()
                    ));
                }
            }
            Acceptance::Review {} if !has_signed_review => {
                return Err(
                    "contract requires independent signed Review acceptance before gate landing"
                        .to_string(),
                );
            }
            Acceptance::Review {} => {}
        }
    }
    Ok(())
}

pub(crate) fn verify_d6_handoff_merkle(
    d6_store: &spawn_host::CasMerkleStore,
    task_id: i64,
    label: &str,
    base_tree: &str,
    result_tree: &str,
    expected_touched: &BTreeSet<spawn_core::coord::RepoPath>,
) -> Result<spawn_core::coord::Sha256, String> {
    let changes =
        crate::coord_store::keys::compute_d6_merkle_changes(d6_store, base_tree, result_tree)?;
    let paths: BTreeSet<_> = changes.iter().map(|c| c.path().clone()).collect();
    if &paths != expected_touched {
        return Err(format!(
            "task {task_id} {label} D6 Merkle diff paths do not match sealed handoff.touched"
        ));
    }
    Ok(spawn_core::coord::merkle_changes_digest(&changes))
}

fn resolve_d6_ref(
    store: &PostgresStore,
    task_id: i64,
    label: &str,
    commit_str: &str,
) -> Result<(spawn_core::coord::BaseRef, String, Vec<String>), String> {
    let commit = spawn_core::id::CommitId::new(commit_str)
        .map_err(|e| format!("task {task_id} {label} commit: {e}"))?;
    let snap = store
        .get_snapshot_by_oid(commit_str)
        .se()?
        .ok_or_else(|| format!("task {task_id} {label} {commit_str} has no D6 snapshot"))?;
    let snapshot = snap
        .id
        .parse()
        .map_err(|e| format!("task {task_id} {label} snapshot {}: {e}", snap.id))?;
    Ok((
        spawn_core::coord::BaseRef { commit, snapshot },
        snap.tree,
        snap.parents,
    ))
}

fn describe_handoff_outcome(outcome: &spawn_core::coord::Outcome) -> String {
    use crate::text_util::one_line;
    use spawn_core::coord::{Blocker, Failure, Outcome, RepoPath};
    match outcome {
        Outcome::Done {} => "done".to_string(),
        Outcome::Blocked { on } => {
            let detail = on
                .iter()
                .map(|b| match b {
                    Blocker::Decision { question } => {
                        format!("decision: {}", one_line(question.as_str(), 200))
                    }
                    Blocker::Lease { paths } => format!(
                        "lease held: [{}]",
                        paths
                            .iter()
                            .map(RepoPath::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Blocker::Dependency { task } => format!("dependency on task #{task}"),
                    Blocker::Environment { what } => {
                        format!("environment missing: {}", one_line(what.as_str(), 200))
                    }
                })
                .collect::<Vec<_>>()
                .join("; ");
            format!("blocked ({detail})")
        }
        Outcome::Failed { failure } => match failure {
            Failure::Infeasible { why } => {
                format!("failed infeasible: {}", one_line(why.as_str(), 200))
            }
            Failure::Budget {} => "failed: budget exhausted".to_string(),
            Failure::Engine { error } => {
                format!("failed engine: {}", one_line(error.as_str(), 200))
            }
        },
    }
}

fn non_done_handoff_refusal(store: &PostgresStore, task_id: i64) -> Result<Option<String>, String> {
    let Some(ctx) = store.task_signing_context(task_id).se()? else {
        return Ok(None);
    };
    if matches!(ctx.handoff.outcome, spawn_core::coord::Outcome::Done {}) {
        return Ok(None);
    }
    let outcome = describe_handoff_outcome(&ctx.handoff.outcome);
    Ok(Some(format!(
        "the sealed handoff for task #{task_id} ends as {outcome}; only outcome=done can be gated and landed"
    )))
}

fn contract_gap_conflict(gate: &str, script: &str) -> Value {
    let note = format!(
        "gate {gate} lacks {script}, which this task's contract accepts on: no gate run can accept it until the objective's check is repaired"
    );
    json!({"note": note, "reason": note, "gate_missing": script})
}

fn sign_gate_attestation(
    store: &PostgresStore,
    d6_store: &spawn_host::CasMerkleStore,
    ctx: &spawn_postgres::TaskSigningContext,
    record_value: &Value,
    (candidate_str, verifier, verifier_digest): (&str, &str, spawn_core::coord::Sha256),
    key_path: &Path,
) -> Result<String, String> {
    use spawn_core::coord::{
        Acceptance, AttestationKind, AttestationStatement, MergeCandidateBinding, NonEmpty,
        ResultMerge, Sha256, Text, attestation_statement_bytes,
    };

    let task_id = ctx.held.contract.task;
    if !matches!(ctx.handoff.outcome, spawn_core::coord::Outcome::Done {}) {
        return Err(format!(
            "cannot sign gate attestation for task #{task_id}: sealed handoff outcome is {} \
             (only done can land)",
            describe_handoff_outcome(&ctx.handoff.outcome)
        ));
    }
    if verifier.trim().eq_ignore_ascii_case(ctx.producer.trim()) {
        return Err(format!(
            "self-verification refused: verifier {verifier:?} matches task {task_id} producer {:?}",
            ctx.producer
        ));
    }
    let needs_review = ctx
        .held
        .contract
        .acceptance
        .iter()
        .any(|i| matches!(i, Acceptance::Review {}));
    let has_signed_review = needs_review
        && store
            .has_signed_review_for_handoff(task_id, &ctx.handoff_digest, &ctx.producer)
            .se()?;
    verify_gate_acceptance_evidence_with_review(
        &ctx.held.contract.acceptance,
        record_value,
        has_signed_review,
    )?;
    let key = crate::coord_store::keys::load_signing_key(key_path)?;
    let base_str = trimmed_nonempty(record_value.get("base").and_then(Value::as_str))
        .ok_or_else(|| format!("task {task_id} accepted record lacks base commit"))?;
    let (judged_base, judged_base_tree, _) =
        resolve_d6_ref(store, task_id, "judged base", &base_str)?;
    let (result, result_tree, snap_parents) =
        resolve_d6_ref(store, task_id, "accepted candidate", candidate_str)?;
    let merkle_changes_digest = verify_d6_handoff_merkle(
        d6_store,
        task_id,
        "judged",
        &judged_base_tree,
        &result_tree,
        &ctx.handoff.touched,
    )?;
    let result_merge = if result.commit == ctx.handoff.commit {
        if judged_base == ctx.held.contract.base {
            ResultMerge::Direct {}
        } else {
            ResultMerge::Rebased { judged_base }
        }
    } else {
        let parents = snap_parents
            .iter()
            .map(|p| {
                p.parse::<Sha256>()
                    .map_err(|e| format!("candidate parent {p}: {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        ResultMerge::Merged(MergeCandidateBinding {
            base_snapshot: ctx.held.contract.base.snapshot,
            judged_base,
            handoff_commit: ctx.handoff.commit.clone(),
            handoff_snapshot: ctx.handoff_snapshot,
            result_parents: NonEmpty::new(parents)
                .map_err(|e| format!("task {task_id} merge parents: {e}"))?,
        })
    };
    let evidence_digest =
        spawn_postgres::evidence_record_digest("task.gated", record_value).se()?;
    let producer_model = ctx
        .producer_model
        .as_deref()
        .map(|raw| {
            Text::new(raw).map_err(|e| format!("task {task_id} producer model {raw:?}: {e}"))
        })
        .transpose()?;
    let statement = AttestationStatement {
        contract: ctx.held.digest,
        handoff: ctx.handoff_digest,
        producer: Text::new(&ctx.producer)
            .map_err(|e| format!("task {task_id} producer {:?}: {e}", ctx.producer))?,
        producer_model,
        result,
        result_merge,
        acceptance: ctx.held.contract.acceptance.clone(),
        merkle_changes_digest,
        signer: Text::new(verifier).map_err(|e| format!("verifier identity {verifier:?}: {e}"))?,
        kind: AttestationKind::Gate {
            verifier_digest,
            evidence_digest,
        },
    };
    Ok(key.sign_b64u(&attestation_statement_bytes(&statement).se()?))
}

struct PreGateHygieneRequest<'a> {
    store: &'a PostgresStore,
    repo: &'a LocalWorkspaceStore,
    mirror: &'a Path,
    task_id: i64,
    main: &'a str,
    candidate: &'a str,
}

enum PreGateHygieneOutcome {
    Pass {
        impacted: Vec<String>,
        changed_paths: Vec<String>,
    },
    Rejected(String),
}

pub(super) const GATE_SUITE_ENV: &str = "SPAWN_GATE_SUITE";
pub(super) const GATE_SUITE_FULL: &str = "full";
pub(super) const GATE_SUITE_WEB_DOCS_FAST: &str = "web_docs_fast";

fn has_ext_ci(path: &str, ext: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, e)| !e.contains('/') && e.eq_ignore_ascii_case(ext))
}

fn is_safe_repo_rel(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\\')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Classify candidate-vs-main paths via the Cairn-verified `gate_suite_for` kernel.
/// Fails closed to `GateSuite::Full` for empty, invalid, Rust, SQL, script,
/// protected `web/` config/scripts, SSOT docs pinned by Rust tests, or unknown paths.
pub(super) fn classify_gate_suite(paths: &[String]) -> spawn_core::verified::GateSuite {
    let (mut rust, mut sql, mut script, mut other, mut web, mut docs) =
        (false, false, false, false, false, false);
    for raw in paths {
        let path = raw.as_str();
        if !is_safe_repo_rel(path) {
            other = true;
        } else if path.starts_with("crates/")
            || has_ext_ci(path, "rs")
            || matches!(
                path,
                "Cargo.toml"
                    | "Cargo.lock"
                    | "rust-toolchain"
                    | "rustfmt.toml"
                    | "clippy.toml"
                    | ".clippy.toml"
                    | ".cargo"
            )
            || path.starts_with("rust-toolchain.")
            || path.starts_with(".cargo/")
        {
            rust = true;
        } else if has_ext_ci(path, "sql") {
            sql = true;
        } else if path.starts_with("scripts/")
            || path.starts_with("rsi/")
            || path.starts_with("deploy/")
            || has_ext_ci(path, "sh")
            || has_ext_ci(path, "py")
            || (has_ext_ci(path, "mjs")
                && !path.starts_with("web/src/")
                && !path.starts_with("web/test/"))
        {
            script = true;
        } else if path.starts_with("web/src/")
            || path.starts_with("web/test/")
            || path == "web/index.html"
        {
            web = true;
        } else if path.starts_with("docs/")
            && !matches!(path, "docs/api.md" | "docs/SPAWN-MANUAL.tree.md")
        {
            docs = true;
        } else {
            other = true;
        }
    }
    spawn_core::verified::gate_suite_for(rust, sql, script, other, web, docs)
}

/// Record the Cairn-verified gate suite intent in `gate_env`.
/// Probes, base checks, task-scoped scenarios, owner-candidate runs, and
/// red-unsolved runs always fail closed to `full`.
/// Note: protected `scripts/rsi/gate.sh` currently ignores `SPAWN_GATE_SUITE`
/// and runs the full suite until wired on the protected side.
pub(super) fn apply_gate_suite_env(
    gate_env: &mut Vec<(String, String)>,
    changed_paths: &[String],
    probe: bool,
    base_check_target: Option<&str>,
    task_scenario: Option<&str>,
) -> spawn_core::verified::GateSuite {
    let has_override = gate_env.iter().any(|(n, v)| {
        matches!(
            n.as_str(),
            "SPAWN_GATE_RED_UNSOLVED" | "SPAWN_GATE_BASE_CHECK" | "SPAWN_GATE_OWNER_CANDIDATE"
        ) && !v.is_empty()
    });
    let allowed = !probe && base_check_target.is_none() && task_scenario.is_none() && !has_override;
    let suite = if allowed {
        classify_gate_suite(changed_paths)
    } else {
        spawn_core::verified::GateSuite::Full
    };
    gate_env.retain(|(n, _)| n != GATE_SUITE_ENV);
    let value = match suite {
        spawn_core::verified::GateSuite::Full => GATE_SUITE_FULL,
        spawn_core::verified::GateSuite::WebDocsFastPath => GATE_SUITE_WEB_DOCS_FAST,
    };
    gate_env.push((GATE_SUITE_ENV.to_string(), value.to_string()));
    suite
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PreGateHygieneViolation {
    pub(super) invariant: &'static str,
    pub(super) path: Option<spawn_core::coord::RepoPath>,
    pub(super) detail: String,
}

// Pre-gate secret scan rules. Graft's exact pre-receive rule definitions are
// not stored in this repo (only `privacy_violation / github-pat` is referenced
// in `integrate/upstream.rs`). These rules cover the documented Graft classes
// (`github-pat`, `aws-access-key`, `openai-sk`, `private-key`) plus the
// provider-token shapes from `spawn-postgres::swe_redact` and
// `spawn_core::redact::elided_sk_key_len`. Prose/log rules (`stray-key-row`,
// `bearer-token`, `url-userinfo`, `credential-header`, `json-secret-key`,
// `credential-flag`, `secret-assignment`) are intentionally omitted to avoid
// false positives on source code and redaction tests.
const PRIVACY_RULE_NAMES: [&str; 9] = [
    "private-key",
    "github-pat",
    "aws-access-key",
    "openai-sk",
    "slack-token",
    "gitlab-pat",
    "google-oauth-token",
    "google-api-key",
    "jwt",
];

fn is_secret_boundary(bytes: &[u8], at: usize) -> bool {
    at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'-')
}

fn secret_run_len(bytes: &[u8], pred: impl Fn(u8) -> bool) -> usize {
    bytes.iter().take_while(|&&b| pred(b)).count()
}

fn has_pem_private_key_header(text: &str) -> bool {
    let mut at = 0;
    while let Some(rel) = text[at..].find("-----BEGIN ") {
        let after = &text[at + rel + "-----BEGIN ".len()..];
        at += rel + 1;
        let label_len = after
            .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == ' '))
            .unwrap_or(after.len());
        let name = &after[..label_len];
        if name
            .strip_suffix(" BLOCK")
            .unwrap_or(name)
            .ends_with("PRIVATE KEY")
            && after[label_len..].starts_with("-----")
        {
            return true;
        }
    }
    false
}

fn is_jwt_at(bytes: &[u8]) -> bool {
    let Some(mut rest) = bytes.strip_prefix(b"eyJ") else {
        return false;
    };
    let b64u = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    for idx in 0..3 {
        let len = secret_run_len(rest, b64u);
        if len < 10 {
            return false;
        }
        if idx < 2 {
            if rest.get(len) != Some(&b'.') {
                return false;
            }
            rest = &rest[len + 1..];
        }
    }
    true
}

fn match_secret_rule_at(bytes: &[u8], at: usize) -> Option<usize> {
    let tok = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let tail = &bytes[at..];
    let has_prefixed = |prefixes: &[&str], min_len: usize, pred: &dyn Fn(u8) -> bool| {
        prefixes.iter().any(|p| {
            tail.strip_prefix(p.as_bytes())
                .is_some_and(|rest| secret_run_len(rest, pred) >= min_len)
        })
    };
    match bytes[at] {
        b'g' if has_prefixed(
            &["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"],
            20,
            &tok,
        ) =>
        {
            Some(1)
        }
        b'g' if has_prefixed(&["glpat-"], 20, &tok) => Some(5),
        b'A' if tail.get(..20).is_some_and(|k| {
            (k.starts_with(b"AKIA") || k.starts_with(b"ASIA"))
                && k[4..]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && tail.get(20).is_none_or(|&n| !n.is_ascii_alphanumeric())
        }) =>
        {
            Some(2)
        }
        b'A' if has_prefixed(&["AIza"], 30, &tok) => Some(7),
        b's' if has_prefixed(&["sk-"], 16, &tok)
            || spawn_core::redact::elided_sk_key_len(tail).is_some() =>
        {
            Some(3)
        }
        b'x' if has_prefixed(
            &["xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-"],
            10,
            &|b: u8| b.is_ascii_alphanumeric() || b == b'-',
        ) =>
        {
            Some(4)
        }
        b'y' if has_prefixed(&["ya29."], 20, &|b: u8| tok(b) || b == b'.') => Some(6),
        b'e' if is_jwt_at(tail) => Some(8),
        _ => None,
    }
}

pub(super) fn scan_privacy_secrets(content: &str) -> Vec<&'static str> {
    let mut seen = [false; PRIVACY_RULE_NAMES.len()];
    seen[0] = has_pem_private_key_header(content);
    let bytes = content.as_bytes();
    for (at, &b) in bytes.iter().enumerate() {
        if !matches!(b, b'g' | b'A' | b's' | b'x' | b'y' | b'e') || !is_secret_boundary(bytes, at) {
            continue;
        }
        if let Some(idx) = match_secret_rule_at(bytes, at) {
            seen[idx] = true;
        }
    }
    PRIVACY_RULE_NAMES
        .iter()
        .zip(seen)
        .filter_map(|(&name, hit)| hit.then_some(name))
        .collect()
}

fn collect_privacy_violations(
    sources: &[spawn_core::coord::ProductionSource],
    out: &mut Vec<PreGateHygieneViolation>,
) {
    for src in sources {
        for rule in scan_privacy_secrets(&src.content) {
            out.push(PreGateHygieneViolation {
                invariant: "privacy",
                path: Some(src.path.clone()),
                detail: format!("{rule} in {}", src.path.as_str()),
            });
        }
    }
}

pub(super) fn evaluate_pre_gate_contract_hygiene(
    contract: &spawn_core::coord::TaskContract,
    merkle_changes: &[spawn_core::coord::MerkleFileChange],
    protected_lists: &BTreeMap<spawn_core::coord::Sha256, spawn_core::coord::ProtectedList>,
    production_sources: &[spawn_core::coord::ProductionSource],
    registry_json: Option<&[u8]>,
) -> Vec<PreGateHygieneViolation> {
    use spawn_core::coord::{Invariant, MerkleFileChange, find_test_env_in_production};

    let mut violations = Vec::new();
    for change in merkle_changes {
        let path = change.path();
        if !contract.leases.iter().any(|l| l.path.covers(path)) {
            violations.push(PreGateHygieneViolation {
                invariant: "leases_respected",
                path: Some(path.clone()),
                detail: format!("modified {} outside contract leases", path.as_str()),
            });
        }
    }
    for inv in &contract.invariants {
        let Invariant::ProtectedPathsUntouched { list } = inv else {
            continue;
        };
        let Some(protected) = protected_lists.get(list) else {
            violations.push(PreGateHygieneViolation {
                invariant: "protected_paths_untouched",
                path: None,
                detail: format!("protected list {list} missing from CAS"),
            });
            continue;
        };
        for path in merkle_changes
            .iter()
            .map(spawn_core::coord::MerkleFileChange::path)
            .filter(|p| protected.protects(p.as_str()))
        {
            violations.push(PreGateHygieneViolation {
                invariant: "protected_paths_untouched",
                path: Some(path.clone()),
                detail: format!("touched protected path {}", path.as_str()),
            });
        }
    }
    if contract
        .invariants
        .contains(&Invariant::RegistryCoversFiles {})
    {
        let registry_rel = "docs/feature-map/registry.json";
        let registry_path = spawn_core::coord::RepoPath::new(registry_rel).ok();
        match registry_json {
            None => violations.push(PreGateHygieneViolation {
                invariant: "registry_covers_files",
                path: registry_path,
                detail: format!("contract declares registry_covers_files but {registry_rel} is absent from the candidate tree"),
            }),
            Some(bytes) => match serde_json::from_slice::<spawn_core::feature_coverage::FeatureRegistry>(bytes) {
                Err(error) => violations.push(PreGateHygieneViolation {
                    invariant: "registry_covers_files",
                    path: registry_path,
                    detail: format!("parse {registry_rel}: {error}"),
                }),
                Ok(registry) => {
                    let inventory: Vec<spawn_core::feature_coverage::InventoryEntry> = merkle_changes
                        .iter()
                        .filter(|c| !matches!(c, MerkleFileChange::Deleted { .. }))
                        .map(|c| spawn_core::feature_coverage::InventoryEntry {
                            path: c.path().as_str().to_owned(),
                            tracked: true,
                            size_bytes: 0,
                            sha256: None,
                        })
                        .collect();
                    for finding in
                        spawn_core::feature_coverage::scan_coverage(&registry, &inventory, 0)
                            .unassociated_files
                    {
                        let path = spawn_core::coord::RepoPath::new(&finding.path)
                            .ok()
                            .or_else(|| registry_path.clone());
                        violations.push(PreGateHygieneViolation {
                            invariant: "registry_covers_files",
                            path,
                            detail: finding.reason,
                        });
                    }
                }
            },
        }
    }
    for src in production_sources {
        if let Some(var) = find_test_env_in_production(&src.path, &src.content) {
            violations.push(PreGateHygieneViolation {
                invariant: "no_build_time_code",
                path: Some(src.path.clone()),
                detail: format!(
                    "production source {} references test env {var} (ADR-013)",
                    src.path.as_str()
                ),
            });
        }
    }
    collect_privacy_violations(production_sources, &mut violations);
    violations
}

fn format_hygiene_violations(violations: &[PreGateHygieneViolation]) -> String {
    let (privacy, other): (Vec<_>, Vec<_>) =
        violations.iter().partition(|v| v.invariant == "privacy");
    let shown: Vec<String> = other
        .iter()
        .take(5)
        .map(|v| match &v.path {
            Some(p) => format!("[{}] {}: {}", v.invariant, p.as_str(), v.detail),
            None => format!("[{}] {}", v.invariant, v.detail),
        })
        .collect();
    let header = if other.is_empty() {
        format!(
            "pre-gate contract hygiene violation: {} privacy violation(s):",
            privacy.len()
        )
    } else {
        match other.len().saturating_sub(5) {
            0 => format!("pre-gate contract hygiene violation: {}", shown.join("; ")),
            extra => format!(
                "pre-gate contract hygiene violation: {}; (+{extra} more)",
                shown.join("; ")
            ),
        }
    };
    if privacy.is_empty() {
        return header;
    }
    let lines: Vec<String> = privacy
        .iter()
        .map(|v| format!("privacy: {}", v.detail))
        .collect();
    format!("{header}\n{}", lines.join("\n"))
}

#[cfg(test)]
mod registry_hygiene_tests;

fn compute_impact(
    changes: &[spawn_core::coord::MerkleFileChange],
    read_manifest: impl FnMut(&str) -> Result<Option<String>, String>,
) -> Vec<String> {
    let touched: Vec<_> = changes.iter().map(|c| c.path().clone()).collect();
    if touched.is_empty() {
        return Vec::new();
    }
    match crate::coord_store::dag::compute_workspace_impact_with_reader(read_manifest, &touched) {
        Ok(impact) if !impact.root_wide => impact.impacted_crates,
        _ => Vec::new(),
    }
}

fn read_git_blob_capped(
    mirror: &Path,
    spec: &str,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let size_bytes = sources::git_bytes(
        mirror,
        &["cat-file", "-s", spec],
        &format!("unreadable git object for {label} ({spec})"),
    )?;
    let size: usize = std::str::from_utf8(&size_bytes)
        .unwrap_or_default()
        .trim()
        .parse()
        .map_err(|_| format!("invalid git object size for {label} ({spec})"))?;
    if size > max_bytes {
        return Err(format!(
            "{label} is {size} bytes, exceeding the {max_bytes}-byte hygiene limit"
        ));
    }
    let blob = sources::git_bytes(
        mirror,
        &["cat-file", "blob", spec],
        &format!("failed reading git blob {label} ({spec})"),
    )?;
    if blob.len() > max_bytes {
        return Err(format!("{label} exceeded {max_bytes}-byte hygiene limit"));
    }
    Ok(blob)
}

fn read_git_candidate_manifest(
    mirror: &Path,
    candidate: &str,
    rel: &str,
) -> Result<Option<String>, String> {
    let stdout = sources::git_bytes(
        mirror,
        &["ls-tree", "-z", candidate, "--", rel],
        &format!("git ls-tree failed for {rel}"),
    )?;
    if stdout.is_empty() {
        return Ok(None);
    }
    let rec = stdout
        .split(|&b| b == 0)
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let line = std::str::from_utf8(rec).map_err(|_| format!("{rel} git ls-tree not UTF-8"))?;
    let mut parts = line
        .split('\t')
        .next()
        .unwrap_or_default()
        .split_whitespace();
    let (Some(mode), Some(kind), Some(oid)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("malformed ls-tree entry for {rel}"));
    };
    if kind != "blob" || !matches!(mode, "100644" | "100755") {
        return Err(format!("manifest {rel} has non-regular mode {mode}/{kind}"));
    }
    let bytes = read_git_blob_capped(
        mirror,
        oid,
        crate::coord_store::dag::MAX_MANIFEST_BYTES,
        rel,
    )?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| format!("manifest {rel} is not valid UTF-8"))
}

fn parse_git_file_mode(
    mode: &str,
    path: &spawn_core::coord::RepoPath,
) -> Result<Option<spawn_core::coord::FileMode>, String> {
    use spawn_core::coord::FileMode;
    match mode {
        "000000" => Ok(None),
        "100644" => Ok(Some(FileMode::Regular)),
        "100755" => Ok(Some(FileMode::Executable)),
        other => Err(format!(
            "unsupported non-regular git Merkle entry mode {other} at {path}"
        )),
    }
}

fn parse_git_diff_entry(
    mirror: &Path,
    header: &str,
    path: spawn_core::coord::RepoPath,
) -> Result<
    (
        spawn_core::coord::MerkleFileChange,
        Option<spawn_core::coord::ProductionSource>,
        Option<spawn_core::coord::ProductionSource>,
    ),
    String,
> {
    use spawn_core::coord::{MerkleFileChange, ProductionSource, Sha256, is_documentation_path};

    let parts: Vec<&str> = header
        .strip_prefix(':')
        .ok_or_else(|| format!("unexpected git diff header {header:?}"))?
        .split_whitespace()
        .collect();
    let [old_mode, new_mode, old_oid, new_oid, status] = parts.as_slice() else {
        return Err(format!("malformed git diff header {header:?}"));
    };
    let (base_mode, res_mode) = (
        parse_git_file_mode(old_mode, &path)?,
        parse_git_file_mode(new_mode, &path)?,
    );
    if *status == "D" {
        let _ = base_mode.ok_or_else(|| format!("deleted git path {path} missing old mode"))?;
        return Ok((
            MerkleFileChange::Deleted {
                path,
                base_blob: Sha256::of(old_oid.as_bytes()),
            },
            None,
            None,
        ));
    }
    if !matches!(*status, "A" | "M") {
        return Err(format!("unsupported git diff status {status:?} at {path}"));
    }
    let need_source = !spawn_core::coord::is_pure_binary_asset(&path);
    let doc_path = is_documentation_path(&path);
    let (result_blob, source, doc_source) = if need_source {
        let bytes = read_git_blob_capped(
            mirror,
            new_oid,
            crate::coord_store::keys::MAX_SOURCE_BLOB_BYTES,
            path.as_str(),
        )?;
        let content = String::from_utf8(bytes)
            .map_err(|_| format!("production file {path} is not valid UTF-8"))?;
        let blob = Sha256::of(content.as_bytes());
        if doc_path {
            (
                blob,
                None,
                Some(ProductionSource {
                    path: path.clone(),
                    content,
                }),
            )
        } else {
            (
                blob,
                Some(ProductionSource {
                    path: path.clone(),
                    content,
                }),
                None,
            )
        }
    } else {
        (Sha256::of(new_oid.as_bytes()), None, None)
    };
    let change = if *status == "A" {
        MerkleFileChange::Added { path, result_blob }
    } else if old_oid == new_oid {
        let bm = base_mode.ok_or_else(|| format!("modified path {path} missing base mode"))?;
        let rm = res_mode.ok_or_else(|| format!("modified path {path} missing result mode"))?;
        if bm == rm {
            return Err(format!("git diff reported no-op change at {path}"));
        }
        MerkleFileChange::ModeChanged {
            path,
            blob: result_blob,
            base_mode: bm,
            result_mode: rm,
        }
    } else {
        MerkleFileChange::Modified {
            path,
            base_blob: Sha256::of(old_oid.as_bytes()),
            result_blob,
        }
    };
    Ok((change, source, doc_source))
}

type EnvPairs = Vec<(String, String)>;
type GateEnvs = (EnvPairs, EnvPairs, Option<String>);
type HygieneData = (
    Vec<spawn_core::coord::MerkleFileChange>,
    Vec<spawn_core::coord::ProductionSource>,
    Vec<spawn_core::coord::ProductionSource>,
    Vec<String>,
    Option<Vec<u8>>,
);

fn git_fallback_merkle_and_impact(req: &PreGateHygieneRequest<'_>) -> Result<HygieneData, String> {
    let _hold = sources::hold_safe_mirror(req.mirror).se()?;
    let stdout = sources::git_bytes(
        req.mirror,
        &[
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            req.main,
            req.candidate,
        ],
        "git diff --raw failed",
    )?;
    let (mut changes, mut prod_sources, mut doc_sources) = (Vec::new(), Vec::new(), Vec::new());
    let mut fields = stdout.split(|&b| b == 0);
    while let Some(header_raw) = fields.next() {
        if header_raw.is_empty() {
            continue;
        }
        let header =
            std::str::from_utf8(header_raw).map_err(|_| "git diff header is not valid UTF-8")?;
        let path_str = std::str::from_utf8(fields.next().ok_or("truncated git diff -z output")?)
            .map_err(|_| "git diff path is not valid UTF-8")?;
        let path = spawn_core::coord::RepoPath::new(path_str)
            .ctx(format_args!("invalid repo path {path_str:?}"))?;
        let (change, source, doc_source) = parse_git_diff_entry(req.mirror, header, path)?;
        changes.push(change);
        if let Some(src) = source {
            prod_sources.push(src);
        }
        if let Some(src) = doc_source {
            doc_sources.push(src);
        }
    }
    let impacted = compute_impact(&changes, |rel| {
        read_git_candidate_manifest(req.mirror, req.candidate, rel)
    });
    let registry_json = match read_git_candidate_manifest(
        req.mirror,
        req.candidate,
        "docs/feature-map/registry.json",
    ) {
        Ok(Some(text)) => Some(text.into_bytes()),
        Ok(None) | Err(_) => None,
    };
    Ok((changes, prod_sources, doc_sources, impacted, registry_json))
}

fn read_d6_doc_sources(
    cas: &spawn_host::CasMerkleStore,
    cand_tree: &str,
    text_changes: &[spawn_core::coord::MerkleFileChange],
) -> Vec<spawn_core::coord::ProductionSource> {
    text_changes
        .iter()
        .filter(|c| {
            matches!(
                c,
                spawn_core::coord::MerkleFileChange::Added { .. }
                    | spawn_core::coord::MerkleFileChange::Modified { .. }
            ) && spawn_core::coord::is_documentation_path(c.path())
        })
        .filter_map(|c| {
            crate::coord_store::keys::read_d6_tree_text_file(
                cas,
                cand_tree,
                c.path(),
                crate::coord_store::keys::MAX_SOURCE_BLOB_BYTES,
            )
            .ok()
            .flatten()
            .map(|content| spawn_core::coord::ProductionSource {
                path: c.path().clone(),
                content,
            })
        })
        .collect()
}

fn try_pre_gate_contract_hygiene(
    req: &PreGateHygieneRequest<'_>,
) -> Result<PreGateHygieneOutcome, String> {
    let cas = req.repo.d6_workspace().store().as_ref();
    let reject = |msg: String| {
        PreGateHygieneOutcome::Rejected(format!("pre-gate contract hygiene violation: {msg}"))
    };
    let data = match (
        Judge::lookup_d6_snapshot(req.repo.d6_workspace(), req.main)?,
        Judge::lookup_d6_snapshot(req.repo.d6_workspace(), req.candidate)?,
    ) {
        (D6SnapshotLookup::Found(base_snap), D6SnapshotLookup::Found(cand_snap)) => {
            let cand_tree = cand_snap.tree.to_string();
            let changes = crate::coord_store::keys::compute_d6_merkle_changes(
                cas,
                &base_snap.tree.to_string(),
                &cand_tree,
            )?;
            let impacted = compute_impact(&changes, |rel| {
                let path = spawn_core::coord::RepoPath::new(rel).se()?;
                crate::coord_store::keys::read_d6_tree_text_file(
                    cas,
                    &cand_tree,
                    &path,
                    crate::coord_store::dag::MAX_MANIFEST_BYTES,
                )
            });
            let text_changes: Vec<_> = changes
                .iter()
                .filter(|c| !spawn_core::coord::is_pure_binary_asset(c.path()))
                .cloned()
                .collect();
            let registry_path = spawn_core::coord::RepoPath::new("docs/feature-map/registry.json")
                .expect("static registry path is valid");
            let registry_json = match crate::coord_store::keys::read_d6_tree_text_file(
                cas,
                &cand_tree,
                &registry_path,
                crate::coord_store::dag::MAX_MANIFEST_BYTES,
            ) {
                Ok(Some(text)) => Some(text.into_bytes()),
                Ok(None) | Err(_) => None,
            };
            let doc_sources = read_d6_doc_sources(cas, &cand_tree, &text_changes);
            crate::coord_store::keys::read_d6_production_sources(
                cas,
                req.task_id,
                &cand_tree,
                &text_changes,
            )
            .map(|prod_sources| (changes, prod_sources, doc_sources, impacted, registry_json))
        }
        _ => git_fallback_merkle_and_impact(req),
    };
    let (merkle_changes, prod_sources, doc_sources, impacted, registry_json) = match data {
        Ok(v) => v,
        Err(msg) => return Ok(reject(msg)),
    };
    let changed_paths: Vec<String> = merkle_changes
        .iter()
        .map(|c| c.path().as_str().to_owned())
        .collect();
    let Some(held) = req.store.task_contract_held(req.task_id).se()? else {
        let mut privacy = Vec::new();
        collect_privacy_violations(&prod_sources, &mut privacy);
        collect_privacy_violations(&doc_sources, &mut privacy);
        return Ok(if privacy.is_empty() {
            PreGateHygieneOutcome::Pass {
                impacted,
                changed_paths,
            }
        } else {
            PreGateHygieneOutcome::Rejected(format_hygiene_violations(&privacy))
        });
    };
    let protected_lists = match crate::coord_store::protected::load_lists_for_contract(
        cas.cas().root(),
        &held.contract,
    ) {
        Ok(lists) => lists,
        Err(msg) => return Ok(reject(msg)),
    };
    let mut violations = evaluate_pre_gate_contract_hygiene(
        &held.contract,
        &merkle_changes,
        &protected_lists,
        &prod_sources,
        registry_json.as_deref(),
    );
    collect_privacy_violations(&doc_sources, &mut violations);
    Ok(if violations.is_empty() {
        PreGateHygieneOutcome::Pass {
            impacted,
            changed_paths,
        }
    } else {
        PreGateHygieneOutcome::Rejected(format_hygiene_violations(&violations))
    })
}

fn halt_naming(
    store: &PostgresStore,
    mission: &Mission,
    reason: &str,
    gone: Option<Vec<String>>,
) -> Result<(), String> {
    let mut halted = json!({"type": "mission.halted", "id": mission.id, "reason": reason});
    if let Some(gone) = &gone {
        halted["gone"] = json!(gone);
    }
    record(store, &halted)?;
    match gone {
        Some(gone) if !gone.is_empty() => println!(
            "integrate: mission {} HALTED: {reason} (gone: {})",
            mission.id,
            gone.join(", ")
        ),
        _ => println!("integrate: mission {} HALTED: {reason}", mission.id),
    }
    Ok(())
}

pub(crate) fn abort_halt_streak(reason: &str) -> Option<u32> {
    reason
        .strip_suffix(" gate aborts in a row")?
        .parse::<u32>()
        .ok()
        .filter(|n| *n >= HALT_AFTER)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoResume {
    SourceMoved,
    NodeRecovered,
    CooldownElapsed,
}

pub(crate) fn auto_resume_reason(
    signals: &Value,
    halt_at: i64,
    now: i64,
    cooldown_ms: i64,
) -> Option<AutoResume> {
    let flag = |name: &str| signals.get(name).and_then(Value::as_bool).unwrap_or(false);
    if flag("source_moved") {
        return Some(AutoResume::SourceMoved);
    }
    if flag("node_recovered") {
        return Some(AutoResume::NodeRecovered);
    }
    let runnable = signals
        .get("runnable_nodes")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0;
    let elapsed = spawn_mission_halt_fence_saturating_elapsed_ms(now, halt_at);
    let cooldown_ok =
        spawn_mission_halt_fence_auto_resume_allowed(true, false, 0, 1, elapsed, cooldown_ms)
            == AutoResumeVerdict::Resume;
    (runnable && cooldown_ok).then_some(AutoResume::CooldownElapsed)
}

pub(crate) fn auto_resume_halt_time(
    mission: &Mission,
    now: i64,
    max: u32,
    cooldown_ms: i64,
) -> Option<i64> {
    let halted_streak = mission
        .halted
        .as_deref()
        .and_then(abort_halt_streak)
        .is_some();
    let count = i32::try_from(mission.auto_resume_count).unwrap_or(i32::MAX);
    let max_i32 = i32::try_from(max).unwrap_or(i32::MAX);
    let elapsed_since_last_ms = match mission.last_auto_resume_ms {
        Some(last) => spawn_mission_halt_fence_saturating_elapsed_ms(now, last),
        None => cooldown_ms.max(0),
    };
    if spawn_mission_halt_fence_auto_resume_allowed(
        halted_streak,
        mission.paused,
        count,
        max_i32,
        elapsed_since_last_ms,
        cooldown_ms,
    ) != AutoResumeVerdict::Resume
    {
        return None;
    }
    mission.halt_at_ms
}

pub(crate) fn should_log_abort_halt_exhausted(
    logged: &mut HashMap<i64, i64>,
    mission_id: i64,
    halt_at_ms: i64,
) -> bool {
    if logged.get(&mission_id) == Some(&halt_at_ms) {
        return false;
    }
    logged.insert(mission_id, halt_at_ms);
    true
}

fn maybe_auto_resume_abort_halt(
    store: &PostgresStore,
    mission: &Mission,
    exhausted_logged: &mut HashMap<i64, i64>,
) -> Result<bool, String> {
    if mission
        .halted
        .as_deref()
        .and_then(abort_halt_streak)
        .is_none()
    {
        return Ok(false);
    }
    let max = u32::try_from(parse_pos_u64(
        crate::config::env_value("SPAWN_MISSION_AUTO_RESUME_MAX").as_deref(),
        3,
    ))
    .unwrap_or(3);
    let cooldown_ms = env_secs_ms("SPAWN_MISSION_AUTO_RESUME_COOLDOWN_SECS", 600);
    let now = mission.now_ms.unwrap_or_else(now_ms);
    let Some(halt_at) = auto_resume_halt_time(mission, now, max, cooldown_ms) else {
        if !mission.paused
            && mission.auto_resume_count >= max
            && should_log_abort_halt_exhausted(
                exhausted_logged,
                mission.id,
                mission.halt_at_ms.unwrap_or(0),
            )
        {
            eprintln!(
                "integrate: mission {}: abort-halt auto-resume budget ({max}) exhausted; \
                 the halt stays for a human (`spawn mission resume --id {})",
                mission.id, mission.id
            );
        }
        return Ok(false);
    };
    let signals = store
        .mission_auto_resume_signals(mission.id, halt_at)
        .map_err(|e| format!("mission {}: auto-resume signals: {e}", mission.id))?;
    let Some(reason) = auto_resume_reason(&signals, halt_at, now, cooldown_ms) else {
        return Ok(false);
    };
    record(
        store,
        &json!({
            "type": "mission.resumed", "id": mission.id, "by": "auto-recovery",
            "reason": "abort-streak-infrastructure-recovered",
            "signals": {
                "source_moved": reason == AutoResume::SourceMoved,
                "node_recovered": reason == AutoResume::NodeRecovered,
                "cooldown_elapsed": reason == AutoResume::CooldownElapsed,
            },
            "auto_resume": true,
        }),
    )?;
    println!(
        "integrate: mission {} AUTO-RESUMED after an abort-streak halt \
         (repair signal: {reason:?}; auto-resume {}/{} this episode); \
         the stuck gates and tasks continue",
        mission.id,
        mission.auto_resume_count + 1,
        max
    );
    Ok(true)
}

pub(crate) fn stop_worker(store: &PostgresStore, task: &Task, key: &str) -> Result<(), String> {
    let err = |e: &dyn std::fmt::Display| format!("stop task {}'s worker: {e}", task.id);
    let submission = Submission {
        agent_id: AgentId::new(task.agent_id.clone()).map_err(|e| err(&e))?,
        session_id: SessionId::new(task.session_id.clone()).map_err(|e| err(&e))?,
        idempotency_key: IdempotencyKey::new(format!("{key}-{}", task.id)).map_err(|e| err(&e))?,
        action: CommandAction::Stop {},
    };
    let principal = Principal::new(PRINCIPAL).map_err(|e| err(&e))?;
    store
        .submit(&principal, &submission)
        .map(|_| ())
        .map_err(|e| err(&e))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kept {
    Work {
        branch: String,
        commit: String,
        diff: String,
    },
    Waiting,
    Lost {
        branch: String,
    },
}

fn kept_work(store: &PostgresStore, mission: &Mission, task: &Task) -> Result<Kept, String> {
    let branch = format!("spawn/{}", task.agent_id);
    let Some(source) = mission.source.as_deref() else {
        return Ok(Kept::Lost { branch });
    };
    let wait_ms = i64::try_from(parse_pos_u64(
        crate::config::env_value("SPAWN_KEPT_WAIT_SECS").as_deref(),
        30,
    ))
    .unwrap_or(30)
    .saturating_mul(1_000);
    let Some(checkpoint) = store.checkpoint_at(&task.agent_id).se()? else {
        return Ok(Kept::Lost { branch });
    };
    let commit = checkpoint["commit"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let at_ms = checkpoint["at_ms"].as_i64().unwrap_or_default();
    if commit.is_empty() {
        return Ok(Kept::Lost { branch });
    }
    if sources::git(&[
        "--git-dir",
        source,
        "merge-base",
        "--is-ancestor",
        &commit,
        &format!("refs/heads/spawn/{}", task.agent_id),
    ])
    .is_ok()
    {
        let diff = sources::git(&["--git-dir", source, "diff", "--stat", "main", &commit])
            .map(|t| t.trim_end().to_string())
            .unwrap_or_default();
        return Ok(Kept::Work {
            diff,
            branch,
            commit,
        });
    }
    if now_ms() - at_ms >= wait_ms {
        Ok(Kept::Lost { branch })
    } else {
        Ok(Kept::Waiting)
    }
}

fn pinned(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn resolve_gate_script(default_gate: &Path, scenarios: &Path) -> PathBuf {
    let local = scenarios.join("gate.sh");
    if local.is_file() {
        local
    } else {
        default_gate.to_path_buf()
    }
}

fn task_scenario(scenarios: &Path, recorded: Option<&str>) -> Option<PathBuf> {
    Some(scenarios.join(Path::new(recorded?).file_name()?))
}

#[cfg(test)]
mod tests;

/// Objective 20: a gate failure that is the host's. The failures
/// check-tests.sh printed, in both of its forms; whose each one is; the test
/// database's log over the gate's window; the backoff, the hold and the
/// escalation; and no halt.
#[cfg(test)]
mod main_red_tests;

#[cfg(test)]
mod host_fault_tests;

/// Objective 33: a base that disagrees with itself (a scenario of it exited
/// 1 and then 0, before any candidate code ran) is objective 020's
/// `host_fault` with the evidence `base_disagrees`. Its record, its share of
/// 020's run and backoff, its own count in a row and the alert at three, and
/// no halt.
#[cfg(test)]
mod base_disagrees_tests;

/// A scenario the host cannot judge here (029's systemd user scopes): the
/// record says so, names the scenario, and is a host fault like any other.
#[cfg(test)]
mod cannot_judge_tests;

/// The integrator's passes against the test database
/// (`SPAWN_TEST_DATABASE_URL`; like the spawn-postgres tests, they do not
/// skip), each in a schema of its own, dropped afterwards, with real git
/// sources and a stub gate.
#[cfg(test)]
mod database_tests;

/// spawn-node v1 PR S5: the candidates' gates judged on a node first
/// (`SPAWN_GATE_REMOTE=node`), M3a and M3b, and the outcomes of section 6.2
/// on the ledger alone, against the test database.
#[cfg(test)]
mod remote_primary_tests;

#[cfg(test)]
mod adt_tests;
