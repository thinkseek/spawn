//! Objective missions (docs/fleet-architecture.md §10.4): the controller's
//! backlog (`rsi/backlog/*.json`, in its checkout) turned into tasks.
//!
//! The integrator keeps up to N of the mission's tasks in flight, N being its
//! worker limit (`objectives ->> 'workers'`, 1 to 128, default 1). A task is
//! in flight from `task.assigned` until it lands or is cancelled. Each pass
//! fills the free slots with the open objectives that have no task in flight
//! (an objective never has two), fewest attempts first: those that yielded
//! fewest times, then those with fewest failed attempts since their last
//! yield, then the lowest id. With no failures this is the lowest open id.
//!
//! No objective holds a slot for ever. A failed attempt is an outcome that
//! is evidence against the work, and only that ([`Outcome::failure`]):
//!
//! - A gate's `rejected`: the scenario or a check failed on the work. It
//!   counts, even when the cause was the host's (a contended test server,
//!   a flaky self-test): the gate cannot tell, and the supervisor reads
//!   the yield's reasons. `incompatible` counts the same way: the work, as
//!   delivered, fails once merged with main.
//! - A gate's `conflict` never counts. It says main moved under the task
//!   (another landing, an owner batch), not that the work failed: the
//!   worker gets the conflict to resolve, and one that cannot resolve it
//!   shows up as `rejected` or as an overrun over its budget, which the
//!   supervisor reads. Mission 4's objectives 023 and 025 yielded at
//!   2026-11-08 04:47 on conflicts from an owner batch, with work that had
//!   passed review.
//! - An overrun over budget is not one either: the work is kept and
//!   continued ([`Overrun`]), and the next task of the objective takes it
//!   on. Its record names the budget that made it (`measure: "active"`,
//!   with the elapsed time and tool calls it measured, [`crate::integrate`]'s
//!   `enforce_budget`), so a reader of the record sees what ended the task.
//!   A record from before an overrun was its own record (`task.aborted`)
//!   counts only with that measure; one without it is an older abort (the
//!   wall-clock budget's, which aborted tasks that a restart had kept
//!   waiting, the thing the owner said must never happen again) or the
//!   store's (a landing gone stale after its mission was done): neither
//!   judged the work.
//! - The host's outcomes (`no_room`, `host_fault`, `stale`, a gate
//!   `aborted`) are not the work's and count for nothing, as for the halt
//!   rules.
//!
//! Once an
//! objective has `SPAWN_OBJECTIVE_ATTEMPTS` (3) failed attempts since its
//! last yield (an accepted verdict also ends the count), its task yields
//! the slot once it is being worked again (assigned, delivered or sent back;
//! a reported task waits for its gate): its worker is stopped and it is
//! recorded `task.cancelled` with `yielded` (its work set aside as any
//! cancel's; no halt counts it), and the supervisor is told once. The
//! objective goes to the back of the queue: it is tried again after the
//! others had their turn. A task whose gate runs now, or that this pass
//! aborted, does not yield, and a slot an abort frees is filled from the
//! next pass on, fewest attempts first, so the aborted objective is not
//! re-issued at once (task 113 aborted at 23:05:46, task 160 for the same
//! objective 023 five seconds later). All of it is read from the control
//! stream ([`attempts`]), never from the integrator's memory. Before this
//! (2026-11-07), three objectives whose tasks kept failing held mission 4's
//! three slots for a day and ten objectives were never assigned.
//!
//! **A task over its budget keeps its work** (docs/fleet-architecture.md
//! §10.4). The integrator stops it and records `task.over_budget`, which
//! counts toward no halt; this module assigns the objective's next task
//! once that work has reached the source's `spawn/<agent>` (the overrun's
//! record names the branch, the commit and its `git diff --stat main`), its
//! `task.assigned` names `continues` (the overrun task) and its brief names
//! that task, the branch, the commit and the diff stat, so the work is
//! continued, not redone. A second overrun of a task that continues one is
//! not followed by a third task: the supervisor is told once (the
//! dispatcher's digest, tag `host over-budget-<record>`) and the objective
//! is held — no task for it — until the mission is configured again (a
//! `mission.configured` record newer than the overrun's), while the
//! mission's other objectives take the freed slot. A third overrun after
//! such a configure is treated as a first.
//!
//! An objective assigned again after earlier tasks of it ended without
//! landing (cancelled, aborted, yielded) gets their work in its brief: each
//! one's id, last checkpoint, last verdict or reason, and report, with the
//! instruction to use the reports and not redo what they established
//! ([`PriorWork`], read from the records at assignment). A worker has no
//! `.git` and cannot read another branch: an ephemeral task's workspace is
//! forked from the newest such work instead, and its first prompt says so
//! (`main_merge::fork_from_prior`). Task 161 rebuilt 2264 lines that task
//! 155 had mostly written.
//!
//! **Order.** A backlog objective may name the objectives it comes after
//! (`"after": [28, 29]`): it is not assigned while one of them is open (a
//! named objective the backlog does not hold must have landed). Order is
//! kept only where it is named; otherwise fewest attempts first decides.
//! An order that cannot be met (an id the backlog does not hold and that
//! has not landed, or objectives that come after each other) would hold
//! them back for ever without a word, so the dispatcher checks each open
//! mission's backlog ([`order_problems`]) and tells the supervisor once per
//! content of the problems (`missions objective-order-<mission>-<digest>`).
//!
//! An objective whose check its gate lacks is held ([`gaps`]).
//!
//! The mission's resident takes a task
//! whenever it has none open in the mission; every other task goes to a new
//! per-task worker (`agent_worker_objective_<task>`, ephemeral: no approval,
//! a fresh workspace from the source's main, stopped once its task lands).
//! `spawn_objective_assign` checks both limits again under the append lock.
//! With N = 1 this is one task at a time on the resident.
//!
//! Agent grading (docs/agent-grading.md) places every objective task as an
//! unflagged `spawn task assign` places an ephemeral one
//! (`crate::missions::route_unflagged`): its difficulty classified from the
//! objective's own title and prompt ([`grading_text`]), routed through the
//! grading catalog with the anti-starvation re-probe, and on the default
//! model profile at `l2`, as before, when the catalog is empty or covers
//! neither. A routed task's gate rejection steps its rework up as any
//! routed task's does (`crate::integrate::record_gated`).
//!
//! A one-shot objective is solved once a task for it lands, or once its
//! scenario passes at a base commit main already holds (`objective.solved`,
//! read as a landing: the work could change nothing); a recurring one
//! stays open until the metric of its latest landing meets its target. The
//! metric is the gate's verdict line, never scenario output, which candidate
//! code controls.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use spawn_postgres::PostgresStore;

use serde_json::json;
use spawn_core::coord::{
    Acceptance, BaseRef, Canonical, ContextRef, FileLockLease, Invariant, LeaseMode, LeasePath,
    NonEmpty, RepoPath, TaskContract, Text,
};
use spawn_core::event::ModelProfile;
use spawn_core::feature_coverage::{FeatureCheck, FeatureRegistry, FeatureVerificationSpec};
use spawn_core::grading::{DifficultyClassification, RoutingDecision, TaskDifficulty};
use spawn_core::id::CommitId;
use spawn_core::path_role::classify_path;

use crate::coord_store::cas::ContextCas;
use crate::integrate::Mission;

pub(crate) mod frontier;
pub(crate) mod gaps;
pub(crate) mod project;

/// Gate verdicts quoted in an objective task's brief.
const HISTORY: i64 = 6;

/// Earlier tasks whose work an objective task's brief carries.
const PRIOR_WORK: i64 = 3;

/// Characters of an earlier task's report, and of its reason, a brief
/// quotes; the rest is cut, marked.
const REPORT_CHARS: usize = 3000;
const REASON_CHARS: usize = 300;

/// Which way a recurring objective's metric gets better.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    /// A lower value is better (the default: times, bytes, counts).
    Lower,
    /// A higher value is better (`"direction": "higher"`).
    Higher,
}

impl Direction {
    /// The backlog's word for it.
    pub(crate) const fn word(self) -> &'static str {
        match self {
            Self::Lower => "lower",
            Self::Higher => "higher",
        }
    }
}

/// What solves an objective: one landing, or a metric that meets its
/// target. A recurring objective always has both a metric and a target
/// (without them it could never be met), so neither is optional here.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ObjectiveKind {
    /// Solved once a task for it lands (or its scenario passes on the base).
    OneShot,
    /// Open until the metric of its latest landing meets `target`.
    Recurring {
        metric: String,
        target: f64,
        dir: Direction,
    },
}

impl ObjectiveKind {
    /// The kind a backlog file names. `"kind": "one_shot" | "recurring"`, or
    /// the older `"recurring": true | false` every backlog before it uses
    /// (both may be given only when they agree); a recurring one takes its
    /// `metric`, `target` and `direction` (`lower` unless `higher`) from the
    /// same object. A one-shot objective's metric fields are not read.
    fn parse(value: &serde_json::Value, at: &str) -> Result<Self, String> {
        let named = match value.get("kind") {
            None | Some(serde_json::Value::Null) => None,
            Some(kind) => match kind.as_str() {
                Some("one_shot" | "one-shot" | "oneshot") => Some(false),
                Some("recurring") => Some(true),
                _ => return Err(format!("{at}: `kind` is one_shot or recurring, not {kind}")),
            },
        };
        let flagged = match value.get("recurring") {
            None | Some(serde_json::Value::Null) => None,
            Some(flag) => Some(
                flag.as_bool()
                    .ok_or_else(|| format!("{at}: `recurring` is not true or false"))?,
            ),
        };
        let recurring = match (named, flagged) {
            (Some(named), Some(flagged)) if named != flagged => {
                return Err(format!("{at}: `kind` and `recurring` disagree"));
            }
            (Some(recurring), _) | (None, Some(recurring)) => recurring,
            (None, None) => false,
        };
        if !recurring {
            return Ok(Self::OneShot);
        }
        let metric = value.get("metric").and_then(serde_json::Value::as_str);
        let target = value.get("target").and_then(serde_json::Value::as_f64);
        // Without both, a recurring objective could never be met.
        let (Some(metric), Some(target)) = (metric, target) else {
            return Err(format!("{at} is recurring but has no metric and target"));
        };
        let dir = match value.get("direction").and_then(serde_json::Value::as_str) {
            Some("higher") => Direction::Higher,
            _ => Direction::Lower,
        };
        Ok(Self::Recurring {
            metric: metric.to_string(),
            target,
            dir,
        })
    }

    /// The metric a recurring objective is measured by.
    pub(crate) fn metric(&self) -> Option<&str> {
        match self {
            Self::OneShot => None,
            Self::Recurring { metric, .. } => Some(metric.as_str()),
        }
    }

    /// The target a recurring objective's metric must meet.
    pub(crate) const fn target(&self) -> Option<f64> {
        match self {
            Self::OneShot => None,
            Self::Recurring { target, .. } => Some(*target),
        }
    }

    /// Which way a recurring objective's metric gets better.
    pub(crate) const fn direction(&self) -> Option<Direction> {
        match self {
            Self::OneShot => None,
            Self::Recurring { dir, .. } => Some(*dir),
        }
    }

    /// Whether it stays open until a metric meets a target.
    pub(crate) const fn is_recurring(&self) -> bool {
        matches!(self, Self::Recurring { .. })
    }
}

/// One backlog task.
///
/// A recurring task is an objective: landing once does not solve it. It stays
/// open until the metric its scenario prints reaches its target
/// ([`ObjectiveKind::Recurring`]).
#[derive(Debug, Clone)]
pub(crate) struct Task {
    pub(crate) id: u32,
    pub(crate) title: String,
    pub(crate) prompt: String,
    pub(crate) kind: ObjectiveKind,
    /// The unit a recurring objective's metric is shown in.
    pub(crate) unit: String,
    /// The objectives it comes after (`"after": [..]`): it is not assigned
    /// while one of them is open ([`choose`]).
    pub(crate) after: Vec<u32>,
    /// The owner judges it, outside the gate (`"owner_judged": true`): it is
    /// never assigned to the fleet ([`choose`], [`next_open`]), and the
    /// fleet's board shows it as the owner's. It still counts as open for
    /// [`ordered`]: a dependent objective waits until it is solved, since
    /// the owner's work is what its dependents build on. It stays open
    /// here until it lands in this mission (a landing is the only thing
    /// this backlog's openness reads).
    pub(crate) owner_judged: bool,
    /// Optional explicit model profile override (`"default"` or `"cheap"`) set
    /// in the objective backlog JSON to bypass catalog routing.
    pub(crate) model: Option<ModelProfile>,
    /// The FeatureMap capability it advances (`"feature": "<id>"`), when the
    /// backlog was planned from the project's feature registry
    /// (`spawn project up`): none for a backlog written by hand.
    pub(crate) feature: Option<String>,
}

impl Task {
    /// Whether `value` meets the target; a one-shot objective has none.
    pub(crate) fn meets(&self, value: f64) -> bool {
        match &self.kind {
            ObjectiveKind::OneShot => false,
            ObjectiveKind::Recurring { target, dir, .. } => match dir {
                Direction::Lower => value <= *target,
                Direction::Higher => value >= *target,
            },
        }
    }

    /// A backlog task as a test writes it: one-shot, or recurring on
    /// `ingest_total_ns` (lower is better) with target 1100.
    #[cfg(test)]
    pub(crate) fn for_test(id: u32, recurring: bool) -> Self {
        Self {
            id,
            title: format!("objective {id}"),
            prompt: "do it".to_string(),
            kind: if recurring {
                ObjectiveKind::Recurring {
                    metric: "ingest_total_ns".to_string(),
                    target: 1100.0,
                    dir: Direction::Lower,
                }
            } else {
                ObjectiveKind::OneShot
            },
            unit: "ns".to_string(),
            after: Vec::new(),
            owner_judged: false,
            model: None,
            feature: None,
        }
    }
}

/// One `METRIC <name> baseline=<n> candidate=<n>` line of a gate log.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Metric {
    pub(crate) name: String,
    pub(crate) baseline: Option<f64>,
    pub(crate) candidate: Option<f64>,
}

/// The `METRIC <name> baseline=<n> candidate=<n>` lines of a text (a
/// verdict's metric line), the last line of each name winning.
pub(crate) fn metric_lines(text: &str) -> Vec<Metric> {
    let mut metrics: Vec<Metric> = Vec::new();
    for line in text.lines() {
        let line = line.trim_start_matches('|').trim();
        let Some(rest) = line.strip_prefix("METRIC ") else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let Some(name) = words.next() else {
            continue;
        };
        let mut metric = Metric {
            name: name.to_string(),
            baseline: None,
            candidate: None,
        };
        for word in words {
            match word.split_once('=') {
                Some(("baseline", value)) => metric.baseline = value.parse().ok(),
                Some(("candidate", value)) => metric.candidate = value.parse().ok(),
                _ => {}
            }
        }
        metrics.retain(|known| known.name != metric.name);
        metrics.push(metric);
    }
    metrics
}

/// The candidate value of metric `name` in one verdict metric line.
pub(crate) fn candidate_value(line: &str, name: &str) -> Option<f64> {
    metric_lines(line)
        .into_iter()
        .find(|metric| metric.name == name)?
        .candidate
}

/// Every task in the controller's backlog directory, by id. A directory that
/// does not exist is an error, not an empty backlog: a moved or renamed
/// backlog is what `backlog_error` names, instead of the page showing four
/// empty columns as "no capabilities".
pub(crate) fn load_backlog(directory: &Path) -> Result<Vec<Task>, String> {
    let entries = std::fs::read_dir(directory)
        .map_err(|error| format!("read {}: {error}", directory.display()))?;
    let mut tasks = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| format!("read {}: {error}", directory.display()))?
            .path();
        if path.extension().and_then(|text| text.to_str()) != Some("json") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        tasks.push(task_of(&text, &path.display().to_string())?);
    }
    tasks.sort_by_key(|task| task.id);
    Ok(tasks)
}

/// Where a mission's backlog is read (`objectives.backlog`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BacklogAt {
    /// An absolute path: a directory on the controller, as every mission
    /// before the mirror-backed backlog names it (and every test).
    Disk(PathBuf),
    /// A relative path: a directory of the mission's source at `main`,
    /// read from the source's mirror through the controller's git
    /// ([`crate::sources::main_blobs`]), never from a checkout on this
    /// host. `directory` has no `.` or `..` segment and no slash at either
    /// end.
    Mirror { mirror: PathBuf, directory: String },
}

impl BacklogAt {
    /// Where `backlog` (as a mission's `objectives.backlog` names it) is:
    /// an absolute path on the controller, else a directory of `source`'s
    /// main in its mirror under `root` (the workspace root,
    /// `SPAWN_WORKSPACE_ROOT` when none is given).
    pub(crate) fn of(
        backlog: &str,
        source: Option<&str>,
        root: Option<&Path>,
    ) -> Result<Self, String> {
        if Path::new(backlog).is_absolute() {
            return Ok(Self::Disk(PathBuf::from(backlog)));
        }
        let directory = mirror_directory(backlog)?;
        let source = source.ok_or_else(|| {
            format!(
                "backlog {directory} is read from the source's main, and the mission names none"
            )
        })?;
        let root = root
            .map(Path::to_path_buf)
            .or_else(crate::config::workspace_root_dir)
            .ok_or_else(|| {
                format!(
                    "backlog {directory} is read from the source's mirror, and no workspace \
                     root says where the mirrors are"
                )
            })?;
        let mirror =
            crate::sources::mirror_path(&root, Some(source)).map_err(|error| error.to_string())?;
        Ok(Self::Mirror { mirror, directory })
    }

    /// Its tasks, by id. A directory on the controller that does not exist
    /// is an error ([`load_backlog`]); a directory main does not hold yet is
    /// an empty backlog: a project's planner has not landed it
    /// (`spawn project up`), and nothing on this host could make it appear.
    pub(crate) fn load(&self) -> Result<Vec<Task>, String> {
        match self {
            Self::Disk(directory) => load_backlog(directory),
            Self::Mirror { mirror, directory } => {
                let mut tasks = Vec::new();
                for (path, text) in crate::sources::main_blobs(mirror, directory, ".json")? {
                    tasks.push(task_of(&text, &format!("main:{path}"))?);
                }
                tasks.sort_by_key(|task| task.id);
                Ok(tasks)
            }
        }
    }
}

/// A relative `backlog`'s tasks, by id, from the feature map's snapshot of
/// it (`mission_feature_maps.backlog`, `{path, files: [{path, text}]}`, as
/// `spawn integrate` read main): none unless `snapshot` is of that directory.
pub(crate) fn tasks_from_snapshot(
    snapshot: &serde_json::Value,
    backlog: &str,
) -> Option<Result<Vec<Task>, String>> {
    let directory = mirror_directory(backlog).ok()?;
    if snapshot["path"].as_str() != Some(directory.as_str()) {
        return None;
    }
    let files = snapshot["files"].as_array()?;
    let tasks = files
        .iter()
        .map(|file| {
            let path = file["path"].as_str().unwrap_or_default();
            let text = file["text"]
                .as_str()
                .ok_or_else(|| format!("main:{path} has no text"))?;
            task_of(text, &format!("main:{path}"))
        })
        .collect::<Result<Vec<Task>, String>>();
    Some(tasks.map(|mut tasks| {
        tasks.sort_by_key(|task| task.id);
        tasks
    }))
}

/// A relative path in a source (a backlog directory, a registry file)
/// checked and written without a slash at either end: segments of letters,
/// digits, `.`, `_` and `-`, none of them `.` or `..`, and no `-` first (git
/// would read it as an option).
pub(crate) fn mirror_directory(backlog: &str) -> Result<String, String> {
    let trimmed = backlog.trim_end_matches('/');
    let sound = !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && trimmed.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        });
    if sound {
        Ok(trimmed.to_string())
    } else {
        Err(format!(
            "backlog {backlog:?} is an absolute path or a directory of the source \
             (letters, digits, `.`, `_` and `-` between slashes, no `..`)"
        ))
    }
}

/// One backlog file's task, `at` naming where it was read.
fn task_of(text: &str, at: &str) -> Result<Task, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("parse {at}: {error}"))?;
    let text_field = |name: &str| value.get(name).and_then(|v| v.as_str()).map(str::to_string);
    let id = value
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .and_then(|id| u32::try_from(id).ok())
        .ok_or_else(|| format!("{at} has no id"))?;
    let prompt = text_field("prompt").ok_or_else(|| format!("{at} has no prompt"))?;
    Ok(Task {
        id,
        title: text_field("title").unwrap_or_else(|| format!("Task {id}")),
        prompt,
        kind: ObjectiveKind::parse(&value, at)?,
        unit: text_field("unit").unwrap_or_default(),
        // A boolean and nothing else: an absent field is the fleet's,
        // and `null` is refused like any other non-boolean (a flag that
        // json tools leave unset is not a statement about the owner).
        owner_judged: match value.get("owner_judged") {
            None => false,
            Some(flag) => flag
                .as_bool()
                .ok_or_else(|| format!("{at}: `owner_judged` is not true or false"))?,
        },
        model: match value.get("model") {
            None | Some(serde_json::Value::Null) => None,
            Some(raw) => {
                let text = raw
                    .as_str()
                    .ok_or_else(|| format!("{at}: `model` must be default or cheap"))?;
                Some(
                    ModelProfile::parse(text).ok_or_else(|| {
                        format!("{at}: `model` must be default or cheap, not {text}")
                    })?,
                )
            }
        },
        after: match value.get("after") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(after) => after
                .as_array()
                .and_then(|ids| {
                    ids.iter()
                        .map(|id| id.as_u64().and_then(|id| u32::try_from(id).ok()))
                        .collect::<Option<Vec<u32>>>()
                })
                .ok_or_else(|| format!("{at}: `after` is not a list of objective ids"))?,
        },
        feature: match value.get("feature") {
            None | Some(serde_json::Value::Null) => None,
            Some(feature) => Some(
                feature
                    .as_str()
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| format!("{at}: `feature` is a feature id"))?
                    .to_string(),
            ),
        },
    })
}

/// One landed objective task, newest first in a list, or a record that
/// closes an objective as a landing does: an `objective.solved` (no metric)
/// or an objective retired by hand (`retired`, objective 210).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Landing {
    pub(crate) objective: u32,
    #[serde(default)]
    pub(crate) metric: Option<String>,
    /// The objective was retired by hand (`spawn objective retire`): it is
    /// closed whatever its kind.
    #[serde(default)]
    pub(crate) retired: bool,
}

/// One gate verdict on an objective's task.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GateRecord {
    pub(crate) task: i64,
    pub(crate) verdict: String,
    #[serde(default)]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) metric: Option<String>,
}

/// An earlier task of an objective that ended without landing, and the
/// work it left (`PostgresStore::objective_prior_work`), newest first.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PriorWork {
    pub(crate) task: i64,
    #[serde(default)]
    pub(crate) commit: Option<String>,
    #[serde(default)]
    pub(crate) outcome: Option<String>,
    #[serde(default)]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) report: Option<String>,
}

/// `text` up to `chars` characters, cut marked.
fn cut(text: &str, chars: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(chars) {
        Some((end, _)) => format!("{}… (cut)", &text[..end]),
        None => text.to_string(),
    }
}

/// The latest landed value of a recurring objective's metric.
pub(crate) fn landed_value(task: &Task, landings: &[Landing]) -> Option<f64> {
    let name = task.kind.metric()?;
    landings
        .iter()
        .filter(|landing| landing.objective == task.id)
        .find_map(|landing| candidate_value(landing.metric.as_deref()?, name))
}

/// Whether an objective is open: never once it is retired by hand (objective
/// 210: closed whatever its kind, never by a metric it has no value for);
/// else a one-shot one with no landing (a landing or an `objective.solved`:
/// the objective's scenario passed at a base commit main already holds), or
/// a recurring one whose latest landed metric misses its target.
pub(crate) fn is_open(task: &Task, landings: &[Landing]) -> bool {
    if landings
        .iter()
        .any(|landing| landing.retired && landing.objective == task.id)
    {
        false
    } else if task.kind.is_recurring() {
        !landed_value(task, landings).is_some_and(|value| task.meets(value))
    } else {
        !landings.iter().any(|landing| landing.objective == task.id)
    }
}

/// Whether the backlog positively reads `objective` of `mission` as
/// recurring: the base-solved rule (`crate::integrate`'s `solved_on_base`)
/// ends every other objective on the record, and a recurring one stays open
/// until its metric meets its target (a scenario passing on the base says
/// nothing about the metric the gate would land). False when the mission
/// names no backlog, the backlog cannot be read (a malformed file), or it
/// does not hold the objective (renumbered or removed, objective 210): a
/// worker can never make such an objective's scenario fail on the base, so
/// the old verdict (a rejection, the task sent back) left it unable to land
/// or close.
pub(crate) fn recurring(root: Option<&Path>, mission: &Mission, objective: u32) -> bool {
    backlog_of(mission, root)
        .and_then(Result::ok)
        .and_then(|backlog| backlog.load().ok())
        .and_then(|tasks| tasks.into_iter().find(|task| task.id == objective))
        .is_some_and(|task| task.kind.is_recurring())
}

/// Where `mission`'s backlog is ([`BacklogAt::of`], its mirror under
/// `root`): `None` when its objectives name no backlog.
pub(crate) fn backlog_of(
    mission: &Mission,
    root: Option<&Path>,
) -> Option<Result<BacklogAt, String>> {
    let backlog = mission.objectives.as_ref()?.get("backlog")?.as_str()?;
    Some(BacklogAt::of(backlog, mission.source.as_deref(), root))
}

/// Whether the fleet may be given `task`: open, and not the owner's to
/// judge.
fn assignable(task: &Task, landings: &[Landing]) -> bool {
    is_open(task, landings) && !task.owner_judged
}

/// The lowest open objective the fleet may be given: what one free slot
/// gets with nothing in flight. An owner-judged objective is never it.
#[cfg(test)]
pub(crate) fn next_open<'a>(backlog: &'a [Task], landings: &[Landing]) -> Option<&'a Task> {
    backlog.iter().find(|task| assignable(task, landings))
}

/// Whether every objective `task` comes after is solved: not open in
/// `backlog`, or, when the backlog does not hold it, landed.
fn ordered(task: &Task, backlog: &[Task], landings: &[Landing]) -> bool {
    task.after.iter().all(|before| {
        backlog
            .iter()
            .find(|other| other.id == *before)
            .map_or_else(
                || landings.iter().any(|landing| landing.objective == *before),
                |other| !is_open(other, landings),
            )
    })
}

/// What is wrong with the order `backlog` names: each `after` id the
/// backlog does not hold (its objective waits until that id lands, which
/// no task of this backlog can make happen), and each set of objectives
/// that come after each other (a strongly connected component of more than
/// one, or one that comes after itself: none of them is ever assigned),
/// once each, by id. Linear in the objectives and their `after` ids
/// (Tarjan's components, without recursion): it runs in every dispatcher
/// pass, and a long chain of objectives each after the ones before must
/// cost no more than its length.
pub(crate) fn order_problems(backlog: &[Task]) -> Vec<String> {
    let index: BTreeMap<u32, usize> = backlog
        .iter()
        .enumerate()
        .map(|(at, task)| (task.id, at))
        .collect();
    let mut problems = Vec::new();
    for task in backlog {
        for before in &task.after {
            if !index.contains_key(before) {
                problems.push(format!(
                    "objective {} comes after {before}, which the backlog does not hold: it \
                     waits until {before} lands",
                    task.id
                ));
            }
        }
    }
    let edges: Vec<Vec<usize>> = backlog
        .iter()
        .map(|task| {
            task.after
                .iter()
                .filter_map(|id| index.get(id).copied())
                .collect()
        })
        .collect();
    let mut cycles: Vec<Vec<u32>> = components(&edges)
        .into_iter()
        .filter(|component| component.len() > 1 || edges[component[0]].contains(&component[0]))
        .map(|component| {
            let mut ids: Vec<u32> = component.iter().map(|at| backlog[*at].id).collect();
            ids.sort_unstable();
            ids
        })
        .collect();
    cycles.sort();
    for ids in cycles {
        problems.push(if let [id] = ids.as_slice() {
            format!("objective {id} comes after itself: it is never assigned")
        } else {
            let shown: Vec<String> = ids.iter().map(u32::to_string).collect();
            format!(
                "objectives {} come after each other: none of them is ever assigned",
                shown.join(", ")
            )
        });
    }
    problems
}

/// Where a project's planned backlogs live, one directory per domain.
pub(crate) const FEATURE_BACKLOGS: &str = "docs/feature-map/backlog";

/// What is wrong with the backlogs under `tree`'s [`FEATURE_BACKLOGS`]: an
/// unreadable objective, an order no pass meets, or a feature the integrator
/// could not contract, whose production files `tree` does not hold or whose
/// check `gate` lacks ([`gaps::problem`]; owner-judged objectives: none).
pub(crate) fn backlog_problems(
    tree: &Path,
    registry: &FeatureRegistry,
    gate: Option<&Path>,
) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(tree.join(FEATURE_BACKLOGS)) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries.filter_map(|e| Some(e.ok()?.path())).collect();
    dirs.retain(|dir| dir.is_dir());
    dirs.sort();
    let mut problems = Vec::new();
    for dir in dirs {
        let at = dir.strip_prefix(tree).unwrap_or(&dir).display().to_string();
        let loaded = load_backlog(&dir);
        problems.extend(loaded.as_ref().err().cloned());
        let backlog = loaded.unwrap_or_default();
        let order = order_problems(&backlog).into_iter();
        problems.extend(order.map(|problem| format!("{at}: {problem}")));
        for task in &backlog {
            if task.owner_judged {
                continue;
            }
            let spec = task
                .feature
                .as_deref()
                .ok_or_else(|| "it names no feature".to_string());
            let spec = spec.and_then(|id| derive_feature_contract_spec(id, registry, "registry"));
            let held = |spec: &DerivedFeatureSpec| {
                let mut roots = spec.leases.iter().map(|lease| lease.path.root().as_str());
                roots.any(|path| tree.join(path).is_file())
            };
            let problem = match spec {
                Ok(spec) if !held(&spec) => {
                    "its feature has no production file in the tree".to_string()
                }
                Ok(_) => match gaps::problem(task, registry, gate) {
                    Some(problem) => problem,
                    None => continue,
                },
                Err(error) => error,
            };
            problems.push(format!("{at}: objective {}: {problem}", task.id));
        }
    }
    problems
}

/// The strongly connected components of the graph `edges` (node `n`'s
/// successors are `edges[n]`), by Tarjan's algorithm with an explicit
/// stack: O(nodes + edges).
fn components(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    const UNSEEN: usize = usize::MAX;
    let mut order = vec![UNSEEN; edges.len()];
    let mut low = vec![0; edges.len()];
    let mut on_stack = vec![false; edges.len()];
    let mut stack = Vec::new();
    let mut found = Vec::new();
    let mut next = 0;
    for root in 0..edges.len() {
        if order[root] != UNSEEN {
            continue;
        }
        // Each frame: a node and how many of its edges were followed.
        let mut frames = vec![(root, 0)];
        order[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(&mut (node, ref mut edge)) = frames.last_mut() {
            if let Some(&target) = edges[node].get(*edge) {
                *edge += 1;
                if order[target] == UNSEEN {
                    order[target] = next;
                    low[target] = next;
                    next += 1;
                    stack.push(target);
                    on_stack[target] = true;
                    frames.push((target, 0));
                } else if on_stack[target] {
                    low[node] = low[node].min(order[target]);
                }
                continue;
            }
            frames.pop();
            if let Some(&(parent, _)) = frames.last() {
                low[parent] = low[parent].min(low[node]);
            }
            if low[node] == order[node] {
                let mut component = Vec::new();
                while let Some(member) = stack.pop() {
                    on_stack[member] = false;
                    component.push(member);
                    if member == node {
                        break;
                    }
                }
                found.push(component);
            }
        }
    }
    found
}

/// The objectives that fill `free` slots: the open ones the fleet may be
/// given ([`assignable`]: an owner-judged objective is never one) without a
/// task in flight (`in_flight`) whose `after` objectives are solved, fewest
/// attempts first (yields, then failed attempts since the last yield, then
/// the lowest id), at most `free` of them.
pub(crate) fn choose<'a>(
    backlog: &'a [Task],
    landings: &[Landing],
    in_flight: &BTreeSet<u32>,
    attempts: &BTreeMap<u32, Attempts>,
    held: &BTreeSet<u32>,
    free: usize,
) -> Vec<&'a Task> {
    let mut open: Vec<&Task> = backlog
        .iter()
        .filter(|task| {
            assignable(task, landings)
                && !in_flight.contains(&task.id)
                && !held.contains(&task.id)
                && ordered(task, backlog, landings)
        })
        .collect();
    open.sort_by_key(|task| {
        let tried = attempts.get(&task.id).cloned().unwrap_or_default();
        (tried.yields, tried.failures.len(), task.id)
    });
    open.truncate(free);
    open
}

/// One outcome of an objective mission's task, oldest first
/// (`PostgresStore::objective_outcomes`): a gate verdict, an abort or a
/// yield.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Outcome {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) objective: u32,
    /// The task the outcome is about, and the record's event id and time
    /// (the overrun's, for a continuation and its hold).
    #[serde(default)]
    pub(crate) task: i64,
    #[serde(default)]
    pub(crate) at_ms: Option<i64>,
    /// A `task.over_budget`'s work: the task it continues (a second overrun
    /// in a chain), the branch, its commit and the diff stat against main,
    /// its tool calls, budget and reason.
    #[serde(default)]
    pub(crate) continues: Option<i64>,
    #[serde(default)]
    pub(crate) chain: Option<bool>,
    #[serde(default)]
    pub(crate) branch: Option<String>,
    #[serde(default)]
    pub(crate) commit: Option<String>,
    #[serde(default)]
    pub(crate) diff: Option<String>,
    #[serde(default)]
    pub(crate) tool_calls: Option<i64>,
    #[serde(default)]
    pub(crate) budget: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) verdict: Option<String>,
    /// The budget measure that ended the task: `active` for the
    /// integrator's active-time budget, on its abort record and on the
    /// overrun record that replaced it; absent on older aborts and on the
    /// store's.
    #[serde(default)]
    pub(crate) measure: Option<String>,
    /// The task yielded its objective's slot by this record: a
    /// `task.cancelled` of the integrator's, or a `task.aborted` whose
    /// abort was the objective's last failed attempt before its limit.
    #[serde(default)]
    pub(crate) yielded: Option<bool>,
}

impl Outcome {
    /// The failed attempt this outcome is, if it is one: evidence against
    /// the work (the module comment argues each case). A gate's `rejected`
    /// or `incompatible`, and a task aborted by the active-time budget
    /// (`measure: "active"`; the integrator's overrun record of that budget
    /// is a continuation, not a failed attempt). Never a `conflict` (main
    /// moved), an abort without a measure (the old wall-clock budget's, or
    /// the store's for a stale landing), or the host's verdicts.
    fn failure(&self) -> Option<&str> {
        match (self.kind.as_str(), self.verdict.as_deref()) {
            ("task.aborted", _) if self.measure.as_deref() == Some(ACTIVE_MEASURE) => {
                Some("aborted over budget")
            }
            ("task.gated", Some(verdict @ ("rejected" | "incompatible"))) => Some(verdict),
            _ => None,
        }
    }

    /// A yield: an abort that yields counts as the failure that reached
    /// the limit, then as the yield, which ends the count.
    fn is_yield(&self) -> bool {
        self.kind == "task.cancelled" || (self.kind == "task.aborted" && self.yielded == Some(true))
    }
}

/// An objective's latest overrun (`task.over_budget`), and the work its next
/// task continues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Overrun {
    /// The overrun task.
    pub(crate) task: i64,
    /// The task it continues, for a second overrun of a chain.
    pub(crate) continues: Option<i64>,
    /// Whether it is a second overrun of a chain (no configure between): one
    /// that holds its objective and goes to the supervisor.
    pub(crate) chain: bool,
    pub(crate) reason: String,
    pub(crate) tool_calls: i64,
    /// `spawn/<agent>`: where the work was kept.
    pub(crate) branch: String,
    /// The commit the branch holds, when the push made it there.
    pub(crate) commit: Option<String>,
    /// `git diff --stat main <commit>`, when there is a commit.
    pub(crate) diff: Option<String>,
    pub(crate) budget: Option<serde_json::Value>,
    /// When the record was written: a `mission.configured` newer than it
    /// ends the chain's hold.
    pub(crate) at_ms: i64,
}

/// Every objective's latest overrun, from `outcomes` (oldest first).
pub(crate) fn overruns(outcomes: &[Outcome]) -> BTreeMap<u32, Overrun> {
    let mut overruns: BTreeMap<u32, Overrun> = BTreeMap::new();
    for outcome in outcomes.iter().filter(|o| o.kind == "task.over_budget") {
        overruns.insert(
            outcome.objective,
            Overrun {
                task: outcome.task,
                continues: outcome.continues,
                chain: outcome.chain == Some(true),
                reason: outcome.reason.clone().unwrap_or_default(),
                tool_calls: outcome.tool_calls.unwrap_or_default(),
                branch: outcome.branch.clone().unwrap_or_default(),
                commit: outcome.commit.clone(),
                diff: outcome.diff.clone(),
                budget: outcome.budget.clone(),
                at_ms: outcome.at_ms.unwrap_or_default(),
            },
        );
    }
    overruns
}

/// Whether an overrun holds its objective: it continues an overrun task of
/// the same objective, and the mission was not configured since its record.
pub(crate) fn holds(overrun: &Overrun, configured_ms: Option<i64>) -> bool {
    overrun.chain && configured_ms.is_none_or(|at| at <= overrun.at_ms)
}

/// An objective's attempts, read from its tasks' outcomes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Attempts {
    /// Times one of its tasks yielded the slot.
    pub(crate) yields: u32,
    /// Its failed attempts since its last yield or acceptance, oldest
    /// first.
    pub(crate) failures: Vec<String>,
}

/// Every objective's attempts, from `outcomes` (oldest first). An accepted
/// verdict ends the failures before it: the work made it (a recurring
/// objective whose landing missed its target starts afresh).
pub(crate) fn attempts(outcomes: &[Outcome]) -> BTreeMap<u32, Attempts> {
    let mut attempts: BTreeMap<u32, Attempts> = BTreeMap::new();
    for outcome in outcomes {
        let entry = attempts.entry(outcome.objective).or_default();
        if outcome.is_yield() {
            entry.yields += 1;
            entry.failures.clear();
        } else if outcome.kind == "task.gated" && outcome.verdict.as_deref() == Some("accepted") {
            entry.failures.clear();
        } else if let Some(failure) = outcome.failure() {
            entry.failures.push(failure.to_string());
        }
    }
    attempts
}

/// The `measure` of an abort the active-time budget made: the only abort
/// that counts as a failed attempt.
pub(crate) const ACTIVE_MEASURE: &str = "active";

/// Failed attempts after which an objective's task yields its slot:
/// `SPAWN_OBJECTIVE_ATTEMPTS`, a whole number from 1 up; anything else is 3.
pub(crate) fn attempt_limit(text: Option<&str>) -> usize {
    const DEFAULT: usize = 3;
    text.and_then(|text| text.trim().parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT)
}

/// A task that yields its objective's slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Yield {
    pub(crate) task: i64,
    pub(crate) objective: u32,
    /// The objective's failed attempts since its last yield, oldest first.
    pub(crate) failures: Vec<String>,
    /// The mission's run of gate rejections when every one of them was a
    /// task of this objective and the run reached the halt (the store's
    /// `gate_rejection_objective`): the objective yields instead of the
    /// mission halting. None when the yield is the failed attempts' alone.
    pub(crate) rejections: Option<u32>,
    /// The gate script the objective's check needs and its gate lacks
    /// ([`gate_gap`]): the yield is that, not the attempts.
    pub(crate) gate_missing: Option<String>,
}

impl Yield {
    /// The one line the record and the supervisor get.
    pub(crate) fn reason(&self) -> String {
        if let Some(script) = &self.gate_missing {
            return gaps::reason(self.objective, self.task, script);
        }
        if let Some(rejections) = self.rejections {
            return format!(
                "{rejections} gate rejections in a row, all objective {}'s tasks: task #{} \
                 yields its slot to the next objective instead of halting the mission, its \
                 work set aside",
                self.objective, self.task
            );
        }
        format!(
            "objective {} had {} failed attempts since its last turn ({}); task #{} yields its \
             slot to the next objective, its work set aside",
            self.objective,
            self.failures.len(),
            self.failures.join(", "),
            self.task
        )
    }
}

/// The tasks of `mission` being worked (assigned, delivered, or sent back
/// to revise) whose objective has `limit` failed attempts or more since its
/// last yield, but none in `settled` (aborted this pass, or under a gate
/// now). A reported task waits for its gate, whose verdict settles it: it
/// lands, or goes back to revise and yields then (task 106 of mission 4 had
/// four failures when its fifth verdict was `accepted`).
///
/// A task of the objective that the mission's run of gate rejections names
/// (`gate_rejection_objective`, every rejection of the run that
/// objective's) yields too once the run reaches the halt, whatever `limit`
/// is: three rejections of one objective say the objective is hard, not
/// that the gate rejects everything, so it yields and the mission does not
/// halt ([`crate::integrate::halt_reason`]).
pub(crate) fn yields(
    mission: &Mission,
    attempts: &BTreeMap<u32, Attempts>,
    limit: usize,
    settled: &BTreeSet<i64>,
) -> Vec<Yield> {
    mission
        .tasks
        .iter()
        .filter(|task| gaps::worked(task, settled))
        .filter_map(|task| {
            let objective = task.objective?;
            let failures = attempts
                .get(&objective)
                .map(|tried| tried.failures.clone())
                .unwrap_or_default();
            let rejections = (mission.gate_rejection_objective == Some(objective)
                && mission.gate_rejections >= crate::integrate::HALT_AFTER)
                .then_some(mission.gate_rejections);
            (failures.len() >= limit || rejections.is_some()).then_some(Yield {
                task: task.id,
                objective,
                failures,
                rejections,
                gate_missing: None,
            })
        })
        .collect()
}

/// An objective mission's worker limit: `objectives ->> 'workers'`, 1 when
/// absent (every mission configured before the limit existed).
pub(crate) fn workers(objectives: &serde_json::Value) -> usize {
    objectives
        .get("workers")
        .and_then(serde_json::Value::as_u64)
        .and_then(|workers| usize::try_from(workers).ok())
        .unwrap_or(1)
        .max(1)
}

/// What a continuation is told: the overrun task it continues, the branch,
/// the commit and the diff stat its workspace holds, and its budget.
pub(crate) fn continuation_note(over: &Overrun) -> String {
    let mut note = format!(
        "\nYour task continues task #{} of this objective, which went over its budget: {}. \
         It made {} tool calls. Its work is safe on branch {}",
        over.task,
        cut(&over.reason, REASON_CHARS),
        over.tool_calls,
        over.branch
    );
    match (&over.commit, &over.diff) {
        (Some(commit), diff) => {
            let _ = write!(note, ", at commit {commit}");
            match diff.as_deref().filter(|diff| !diff.trim().is_empty()) {
                Some(diff) => {
                    let _ = writeln!(
                        note,
                        "; against main it holds:\n{}\nThat work is in your workspace: \
                         continue it, do not redo it.",
                        diff.trim_end()
                    );
                }
                None => {
                    let _ = writeln!(
                        note,
                        ".\nThat work is in your workspace: continue it, do not redo it."
                    );
                }
            }
        }
        _ => {
            let _ = writeln!(
                note,
                ", but its push failed: the log says so, and your workspace may not hold all \
                 of it. The report of the task it continues says what it did."
            );
        }
    }
    if let Some(budget) = &over.budget {
        let _ = writeln!(
            note,
            "Your budget is the mission's ({budget}); it may be raised once, for this task \
             only, to at most twice that, by the owner's `spawn mission configure`."
        );
    }
    note
}

/// The working rules every objective brief carries after its objective.
const STANDING_RULES: &str = "\nWork only inside this workspace. Do not run git commands and do not create \
     commits: the host commits your workspace. Do not edit `rsi/`, `scripts/rsi/`, \
     `scripts/blackbox/` or `scripts/e2e.sh`: the gate refuses any change there. \
     A crate new in your tree must carry `[lints]` with `workspace = true` (and \
     nothing else under it) in its Cargo.toml: the gate refuses one without it, and \
     any other change to the lint configuration (`[lints]` tables, clippy.toml, a \
     crate-level `#![allow]`). \
     Keep every test the current main has, under its full name as cargo lists it \
     (`module::path::test_name`): the gate lists the tests cargo runs on main and on \
     your tree, and refuses your tree if it runs fewer, or if one of main's is gone \
     by that name. A test renamed, moved to another module path (its name is its \
     module path), marked `#[ignore]`, deleted or left in a file no `mod` includes \
     is gone; a move that keeps the module path (the same `mod tests` in another \
     file) keeps the name. A test that must go is the objective's to retire \
     (`rsi/scenarios/retired-tests`, which you may not edit): if you believe one \
     must go, leave it in and say which and why in your delivery. \
     The gate builds your tree, runs this objective's scenario (it must fail on the \
     current main and pass on yours) and every other check (clippy, the tests, the \
     e2e, the black-box scenarios, the web build). If it rejects your work, you get \
     the task back with its output.\n";

/// The brief of an objective task: the objective, the working rules, the
/// work earlier tasks of it left without landing, and what the gate said
/// about earlier attempts.
pub(crate) fn brief(
    task: &Task,
    current: Option<f64>,
    prior: &[PriorWork],
    history: &[GateRecord],
    continues: Option<&Overrun>,
) -> String {
    let mut brief = format!("Objective {}: {}\n\n{}\n", task.id, task.title, task.prompt);
    brief.push_str(STANDING_RULES);
    if let ObjectiveKind::Recurring {
        metric,
        target,
        dir,
    } = &task.kind
    {
        let _ = write!(
            brief,
            "\nObjective metric: `{metric}` ({} is better).",
            dir.word()
        );
        if let Some(value) = current {
            let _ = write!(brief, " Current landed value: {value} {}.", task.unit);
        }
        let _ = write!(brief, " Target: {target} {}.", task.unit);
        brief.push('\n');
    }
    if let Some(over) = continues {
        brief.push_str(&continuation_note(over));
    }
    if !prior.is_empty() {
        brief.push_str(
            "\nEarlier tasks on this objective ended without landing, newest first. Their \
             reports below say what each did and found: use them, and do not redo what they \
             established. When your workspace starts from one's work, your first prompt says \
             so.\n",
        );
        for work in prior {
            let _ = write!(
                brief,
                "- task {}: {}",
                work.task,
                work.outcome.as_deref().unwrap_or("cancelled")
            );
            if let Some(reason) = &work.reason {
                let _ = write!(brief, " ({})", cut(reason, REASON_CHARS));
            }
            match &work.commit {
                Some(commit) => {
                    let _ = write!(brief, "; its last checkpoint {commit}");
                }
                None => brief.push_str("; it recorded no checkpoint"),
            }
            brief.push('\n');
            if let Some(report) = work
                .report
                .as_deref()
                .filter(|text| !text.trim().is_empty())
            {
                let _ = writeln!(
                    brief,
                    "  Its report:\n  > {}",
                    cut(report, REPORT_CHARS).replace('\n', "\n  > ")
                );
            }
        }
    }
    if !history.is_empty() {
        brief.push_str("\nEarlier gate verdicts on this objective, newest first:\n");
        for verdict in history {
            let _ = writeln!(
                brief,
                "- task {}: {}{}{}",
                verdict.task,
                if verdict.verdict == "incompatible" {
                    "incompatible (passed the gate alone, failed only merged with main; not a \
                     rejection)"
                } else {
                    &verdict.verdict
                },
                verdict
                    .reason
                    .as_deref()
                    .map_or(String::new(), |reason| format!("; {reason}")),
                verdict
                    .metric
                    .as_deref()
                    .map_or(String::new(), |metric| format!("; {metric}")),
            );
        }
    }
    brief
}

/// Fill an objective mission's free slots: first the tasks of objectives
/// at their limit yield theirs ([`yields`]: worker stopped, `task.cancelled`
/// with `yielded`), then, up to its worker limit, every open task of the
/// mission taking one, the slots go to the open objectives without a task
/// in flight, fewest attempts first ([`choose`]). `settled`: tasks this
/// pass aborted, or under a gate now; they do not yield, and `mission` is
/// the pass's read, so an aborted task's slot frees only from the next
/// pass on. Returns the ids of the tasks assigned. An objective that cannot
/// be assigned (an uncontractable feature, a lease conflict) is passed over
/// for the next open one; its error is logged, or is the error when no
/// objective could be assigned.
pub(crate) fn assign_next(
    store: &PostgresStore,
    root: Option<&Path>,
    mission: &Mission,
    settled: &BTreeSet<i64>,
) -> Result<Vec<i64>, String> {
    let Some(config) = &mission.objectives else {
        return Ok(Vec::new());
    };
    let outcomes: Vec<Outcome> = serde_json::from_value(
        store
            .objective_outcomes(mission.id)
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("objective outcomes: {error}"))?;
    let mut attempts = attempts(&outcomes);
    let overruns = overruns(&outcomes);
    let limit = attempt_limit(crate::config::env_value("SPAWN_OBJECTIVE_ATTEMPTS").as_deref());
    let backlog = backlog_of(mission, root)
        .ok_or_else(|| "objectives have no backlog".to_string())
        .and_then(|at| at?.load());
    let gaps = gaps::of(mission, root, backlog.as_deref().unwrap_or_default());
    let by_attempts = yields(mission, &attempts, limit, settled);
    let slots = gaps::yields(mission, &gaps, settled, by_attempts);
    let mut yielded = BTreeSet::new();
    for slot in slots {
        let Some(task) = mission.tasks.iter().find(|task| task.id == slot.task) else {
            continue;
        };
        // The Stop first, under its fixed key: if the record then fails,
        // the next pass finds the task still in flight and yields again.
        crate::integrate::stop_worker(store, task, "integrate-yield")?;
        let reason = slot.reason();
        crate::integrate::record(
            store,
            &json!({"type": "task.cancelled", "id": slot.task, "yielded": true,
                    "objective": slot.objective, "failures": slot.failures.len(),
                    "limit": limit, "rejections": slot.rejections,
                    "gate_missing": slot.gate_missing, "reason": reason}),
        )?;
        println!("integrate: mission {}: {reason}", mission.id);
        yielded.insert(slot.task);
        let tried = attempts.entry(slot.objective).or_default();
        tried.yields += 1;
        tried.failures.clear();
    }
    let flying: Vec<_> = mission
        .tasks
        .iter()
        .filter(|task| !yielded.contains(&task.id))
        .collect();
    let free = workers(config).saturating_sub(flying.len());
    if free == 0 {
        return Ok(Vec::new());
    }
    let objectives = backlog?;
    let landings: Vec<Landing> = serde_json::from_value(
        store
            .objective_landings(mission.id)
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("objective landings: {error}"))?;
    let in_flight: BTreeSet<u32> = flying.iter().filter_map(|task| task.objective).collect();
    // An overrun chain whose second overrun is not yet answered by a
    // configure holds its objective: no task is issued for it, and the
    // freed slot goes to the next open objective (the dispatcher tells the
    // supervisor once; this only reads the records).
    let mut held: BTreeSet<u32> = overruns
        .iter()
        .filter(|(_, overrun)| holds(overrun, mission.configured_ms))
        .map(|(objective, _)| *objective)
        .collect();
    if !held.is_empty() {
        println!(
            "integrate: mission {}: objectives {:?} held after a second overrun, until the \
             mission is configured again",
            mission.id,
            held.iter().collect::<Vec<_>>()
        );
    }
    gaps::hold(mission, &gaps, &objectives, &landings, &mut held);
    let (mut assigned, mut first, all) = (Vec::new(), None, usize::MAX);
    for task in choose(&objectives, &landings, &in_flight, &attempts, &held, all) {
        if assigned.len() == free {
            break;
        }
        let explicit_model = explicit_model_override(config, task);
        match assign(
            store,
            root,
            mission,
            task,
            &landings,
            overruns.get(&task.id),
            explicit_model,
        ) {
            Ok(id) => assigned.push(id),
            Err(error) => {
                eprintln!(
                    "integrate: mission {} objective {}: {error}",
                    mission.id, task.id
                );
                first.get_or_insert(error);
            }
        }
    }
    match first {
        Some(error) if assigned.is_empty() => Err(error),
        _ => Ok(assigned),
    }
}

/// Returns the explicit model profile override for `task`, checking the
/// objective's own `"model"` field first and then `mission.objectives.model`.
fn explicit_model_override(config: &serde_json::Value, task: &Task) -> Option<ModelProfile> {
    task.model.or_else(|| {
        config
            .get("model")
            .and_then(serde_json::Value::as_str)
            .and_then(ModelProfile::parse)
    })
}

struct DerivedFeatureSpec {
    goal: Text<4096>,
    leases: BTreeSet<FileLockLease>,
    invariants: BTreeSet<Invariant>,
    acceptance: NonEmpty<Vec<Acceptance>>,
}

struct ObjectiveContractParams<'a> {
    store: &'a PostgresStore,
    root: Option<&'a Path>,
    mission_id: i64,
    objective: i32,
    feature_id: Option<&'a str>,
    scenario: Option<&'a str>,
    brief: &'a str,
    continues: Option<i64>,
    model: &'a str,
    difficulty: i32,
    preset: Option<&'a str>,
    classification: Option<&'a serde_json::Value>,
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn acceptance_from_feature_check(check: &FeatureCheck) -> Result<Acceptance, String> {
    match check {
        FeatureCheck::Scenario { name } => Ok(Acceptance::Scenario {
            name: Text::new(name)
                .map_err(|error| format!("verification check scenario: {error}"))?,
        }),
        FeatureCheck::Check { name } => Ok(Acceptance::Check {
            name: Text::new(name).map_err(|error| format!("verification check name: {error}"))?,
        }),
        FeatureCheck::Test { command } => Ok(Acceptance::Test {
            name: Text::new(command)
                .map_err(|error| format!("verification check test: {error}"))?,
        }),
        FeatureCheck::Review {} => Ok(Acceptance::Review {}),
    }
}

fn invariants_from_verification(
    spec: &FeatureVerificationSpec,
) -> Result<BTreeSet<Invariant>, String> {
    let mut out = BTreeSet::new();
    for raw in &spec.invariants {
        let invariant = match raw.trim() {
            "leases_respected" => Invariant::LeasesRespected {},
            "registry_covers_files" => Invariant::RegistryCoversFiles {},
            "base_tests_kept" => Invariant::BaseTestsKept {},
            "no_build_time_code" => Invariant::NoBuildTimeCode {},
            "protected_paths_untouched" => {
                return Err(
                    "invariant `protected_paths_untouched` requires a digest-bound protected list file"
                        .to_string(),
                );
            }
            other => return Err(format!("unknown verification invariant {other:?}")),
        };
        out.insert(invariant);
    }
    Ok(out)
}

fn load_feature_registry_bytes(
    source: &str,
    root: Option<&Path>,
) -> Result<(Vec<u8>, String), String> {
    let rel = crate::feature_inventory::DEFAULT_REGISTRY_REL;
    let src_path = Path::new(source);
    let direct = src_path.join(rel);
    if direct.is_file() {
        let bytes = std::fs::read(&direct)
            .map_err(|error| format!("read feature registry {}: {error}", direct.display()))?;
        return Ok((bytes, direct.display().to_string()));
    }
    if src_path.is_dir()
        && let Ok(Some(text)) = crate::sources::main_blob(src_path, rel)
    {
        return Ok((text.into_bytes(), format!("{source}:{rel}")));
    }
    if let Some(ws_root) = root
        .map(Path::to_path_buf)
        .or_else(crate::config::workspace_root_dir)
        && let Ok(mirror) = crate::sources::mirror_path(&ws_root, Some(source))
        && mirror.is_dir()
        && let Ok(Some(text)) = crate::sources::main_blob(&mirror, rel)
    {
        return Ok((text.into_bytes(), format!("{}:{rel}", mirror.display())));
    }
    if let Some(env_reg) = crate::config::feature_registry_override() {
        let bytes = std::fs::read(&env_reg)
            .map_err(|error| format!("read feature registry {}: {error}", env_reg.display()))?;
        return Ok((bytes, env_reg.display().to_string()));
    }
    if let Some(env_root) = crate::config::feature_root_override() {
        let path = env_root.join(rel);
        let bytes = std::fs::read(&path)
            .map_err(|error| format!("read feature registry {}: {error}", path.display()))?;
        return Ok((bytes, path.display().to_string()));
    }
    Err(format!("cannot locate {rel} for source {source}"))
}

fn derive_feature_contract_spec(
    feature_id: &str,
    registry: &FeatureRegistry,
    source_label: &str,
) -> Result<DerivedFeatureSpec, String> {
    let feature_id = feature_id.trim();
    if feature_id.is_empty() {
        return Err("objective feature id must be non-empty".to_string());
    }
    let node = registry
        .features
        .iter()
        .find(|feat| feat.id == feature_id)
        .ok_or_else(|| format!("unknown feature `{feature_id}` in {source_label}"))?;
    let verification = node.verification().ok_or_else(|| {
        format!("undefined feature `{feature_id}`: no verification spec in {source_label}")
    })?;

    let mut owner_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for feat in &registry.features {
        let unique_paths: BTreeSet<&str> = feat
            .files
            .iter()
            .map(|raw| raw.trim().trim_start_matches("./"))
            .collect();
        for path in unique_paths {
            *owner_counts.entry(path).or_default() += 1;
        }
    }

    let mut leases = BTreeSet::new();
    for raw_path in &node.files {
        let norm = raw_path.trim().trim_start_matches("./");
        if classify_path(norm).is_excluded_from_prod_dep_graph() {
            continue;
        }
        if norm.contains('*') || norm.contains('?') {
            return Err(format!(
                "feature `{feature_id}` lists glob path {raw_path:?}, which cannot be leased as a concrete production file"
            ));
        }
        if norm.ends_with('/') {
            return Err(format!(
                "feature `{feature_id}` lists directory path {raw_path:?}, which cannot be leased as a file"
            ));
        }
        let repo_path = RepoPath::new(norm).map_err(|error| {
            format!("feature `{feature_id}` invalid file path {raw_path:?}: {error}")
        })?;
        let mode = if owner_counts.get(norm).copied().unwrap_or(1) <= 1 {
            LeaseMode::Exclusive
        } else {
            LeaseMode::Shared
        };
        leases.insert(FileLockLease {
            path: LeasePath::File(repo_path),
            mode,
        });
    }
    if leases.is_empty() {
        return Err(format!(
            "feature `{feature_id}` has no production files to lease"
        ));
    }

    let mut invariants = invariants_from_verification(verification)?;
    invariants.insert(Invariant::LeasesRespected {});
    let acceptance = NonEmpty::new(vec![acceptance_from_feature_check(&verification.check)?])
        .map_err(|error| error.to_string())?;
    let raw_goal = format!(
        "Deliver verified feature `{feature_id}`: {}",
        node.title.trim()
    );
    let goal = Text::new(truncate_utf8_bytes(&raw_goal, 4096))
        .map_err(|error| format!("feature `{feature_id}` goal: {error}"))?;

    Ok(DerivedFeatureSpec {
        goal,
        leases,
        invariants,
        acceptance,
    })
}

pub(crate) fn resolve_objective_base(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    source: &str,
) -> Result<BaseRef, String> {
    let (_, main) = crate::sources::source_head(source)?;
    let snapshot = crate::sources::hydrate_source_main_snapshot(store, cas_dir, source, &main)?
        .ok_or_else(|| {
            format!(
                "{source}'s main {main} has no D6 snapshot: register its snapshot before assigning a contracted feature objective"
            )
        })?;
    Ok(BaseRef {
        commit: CommitId::new(main).map_err(|error| error.to_string())?,
        snapshot: snapshot.id.parse().map_err(|error| format!("{error}"))?,
    })
}

fn resolve_objective_cas(root: Option<&Path>) -> Result<Option<ContextCas>, String> {
    if let Some(ws_root) = root {
        let local = ws_root.join(".d6").join("cas");
        if local.join(spawn_cas::CAS_MARKER).is_file() {
            return ContextCas::open(&local).map(Some);
        }
    }
    let d6 = crate::config::D6RuntimeConfig::from_env()?;
    if let Some(dir) = d6.cas_dir.as_deref()
        && dir.join(spawn_cas::CAS_MARKER).is_file()
    {
        return ContextCas::open(dir).map(Some);
    }
    if root.is_none()
        && let Some(ws_root) = crate::config::workspace_root_dir()
    {
        let local = d6.effective_cas_dir(&ws_root);
        if local.join(spawn_cas::CAS_MARKER).is_file() {
            return ContextCas::open(&local).map(Some);
        }
    }
    Ok(None)
}

fn fold_objective_bundle(
    store: &PostgresStore,
    mission_id: i64,
    invariants: BTreeSet<Invariant>,
) -> Result<(crate::coord_store::bundle::Folded, ContextRef), String> {
    let folded = crate::coord_store::bundle::fold(store, mission_id, 0, invariants)?;
    if folded.omitted.any() {
        eprintln!(
            "context: mission {mission_id}'s bundle names {} fact(s), {} sibling lease(s) and {} \
             decision(s); {} (at most {} facts, and the record cap)",
            folded.facts.len(),
            folded.bundle.siblings.len(),
            folded.bundle.decisions.len(),
            folded.omitted.line(),
            crate::coord_store::bundle::MAX_BUNDLE_FACTS
        );
    }
    let bundle = folded.bundle.digest().map_err(|error| error.to_string())?;
    let context = ContextRef {
        bundle,
        through_event: folded.bundle.through_event,
    };
    Ok((folded, context))
}

fn assign_contracted_objective(
    params: &ObjectiveContractParams<'_>,
    feature_id: &str,
) -> Result<i64, String> {
    let source_str = params
        .store
        .mission_source(params.mission_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "mission {} has no source: cannot derive contract for feature `{feature_id}`",
                params.mission_id
            )
        })?;
    let source = Text::<200>::new(source_str.clone()).map_err(|error| {
        format!(
            "mission {}'s source cannot be a contract's ({error})",
            params.mission_id
        )
    })?;
    let (bytes, label) = load_feature_registry_bytes(&source_str, params.root)?;
    let registry: FeatureRegistry = serde_json::from_slice(&bytes)
        .map_err(|error| format!("parse feature registry {label}: {error}"))?;
    let spec = derive_feature_contract_spec(feature_id, &registry, &label)?;
    let cas = resolve_objective_cas(params.root)?;
    let base = resolve_objective_base(
        params.store,
        cas.as_ref().map(ContextCas::root),
        &source_str,
    )?;
    let (folded, context) =
        fold_objective_bundle(params.store, params.mission_id, spec.invariants.clone())?;
    let build_contract = |task: i64| TaskContract {
        task,
        revision: 1,
        mission: params.mission_id,
        source: source.clone(),
        base: base.clone(),
        goal: spec.goal.clone(),
        non_goals: Vec::new(),
        leases: spec.leases.clone(),
        invariants: spec.invariants.clone(),
        acceptance: spec.acceptance.clone(),
        context: context.clone(),
        split_from: None,
    };
    spawn_postgres::credential_free("contract", &build_contract(1))
        .map_err(|error| error.to_string())?;

    let kept = match &cas {
        Some(cas) => crate::coord_store::bundle::keep(cas, &folded)?,
        None => Vec::new(),
    };
    let contracted = params
        .store
        .objective_assign_contracted(
            params.mission_id,
            params.objective,
            params.scenario,
            params.brief,
            params.continues,
            params.model,
            params.difficulty,
            params.preset,
            params.classification,
            |task| Ok(build_contract(task)),
        )
        .map_err(|error| {
            let msg = error.to_string();
            if msg.contains(" collide with those task ") {
                format!("no task assigned: lease conflict (23P01): {msg}")
            } else {
                msg
            }
        })?;

    if let Some(cas) = cas
        && let Err(error) = cas.put(&contracted.contract).and_then(|digest| {
            let mut pinned = kept;
            pinned.push(digest);
            cas.pin_task(contracted.task, &pinned)
        })
    {
        eprintln!(
            "integrate: mission {} objective {} task {}: context store publish warning ({error})",
            params.mission_id, params.objective, contracted.task
        );
    }
    Ok(contracted.task)
}

fn dispatch_objective_assignment(params: &ObjectiveContractParams<'_>) -> Result<i64, String> {
    if let Some(feature_id) = params.feature_id {
        assign_contracted_objective(params, feature_id)
    } else {
        params
            .store
            .objective_assign_classified(
                params.mission_id,
                params.objective,
                params.scenario,
                params.brief,
                params.continues,
                params.model,
                params.difficulty,
                params.preset,
                params.classification,
            )
            .map_err(|error| error.to_string())
    }
}

/// Assign one objective of `mission`; the task's id.
fn assign(
    store: &PostgresStore,
    root: Option<&Path>,
    mission: &Mission,
    task: &Task,
    landings: &[Landing],
    continues: Option<&Overrun>,
    explicit_model: Option<ModelProfile>,
) -> Result<i64, String> {
    let id = i32::try_from(task.id).map_err(|_| format!("objective {} is too large", task.id))?;
    let history: Vec<GateRecord> = serde_json::from_value(
        store
            .objective_history(mission.id, id, HISTORY)
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("objective history: {error}"))?;
    let prior: Vec<PriorWork> = serde_json::from_value(
        store
            .objective_prior_work(mission.id, id, PRIOR_WORK)
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("objective prior work: {error}"))?;
    let scenario = Path::new(&mission.gate).join(format!("{:03}.sh", task.id));
    let scenario = scenario.is_file().then(|| scenario.display().to_string());
    let text = brief(
        task,
        landed_value(task, landings),
        &prior,
        &history,
        continues,
    );
    let (route, fallback_model) = resolve_assignment_route(store, task, continues, explicit_model);
    let (model, difficulty, preset, classification) = match &route {
        Some((decision, classified)) => (
            decision.model_profile.as_str(),
            i32::from(decision.difficulty.rank()),
            Some(decision.preset_id.as_str()),
            classified
                .as_ref()
                .map(|classified| crate::grading::classification_record(classified, decision)),
        ),
        None => (
            fallback_model,
            i32::from(TaskDifficulty::default().rank()),
            None,
            None,
        ),
    };
    let assigned = dispatch_objective_assignment(&ObjectiveContractParams {
        store,
        root,
        mission_id: mission.id,
        objective: id,
        feature_id: task.feature.as_deref(),
        scenario: scenario.as_deref(),
        brief: &text,
        continues: continues.map(|overrun| overrun.task),
        model,
        difficulty,
        preset,
        classification: classification.as_ref(),
    })?;
    if let Some((decision, classified)) = &route {
        say_route(
            mission.id,
            task.id,
            assigned,
            decision,
            classified.as_ref(),
            continues,
        );
    } else if let Some(profile) = explicit_model {
        println!(
            "integrate: mission {} objective {} -> task {assigned}: explicit --model {} override \
             bypassed agent grading",
            mission.id,
            task.id,
            profile.as_str(),
        );
    }
    match continues {
        Some(overrun) => println!(
            "integrate: mission {} objective {} -> task {assigned}, continuing task #{} on {} \
             at {}",
            mission.id,
            task.id,
            overrun.task,
            overrun.branch,
            overrun
                .commit
                .as_deref()
                .unwrap_or("no commit (the push failed)")
        ),
        None => println!(
            "integrate: mission {} objective {} -> task {assigned}",
            mission.id, task.id
        ),
    }
    Ok(assigned)
}

/// Resolves the catalog route and fallback model profile for an objective task.
fn resolve_assignment_route(
    store: &PostgresStore,
    task: &Task,
    continues: Option<&Overrun>,
    explicit_model: Option<ModelProfile>,
) -> (
    Option<(RoutingDecision, Option<DifficultyClassification>)>,
    &'static str,
) {
    match continues {
        Some(overrun) => match continued_route(store, task, overrun.task) {
            Carried::Route(decision) if explicit_model.is_none() => {
                (Some((decision, None)), "default")
            }
            Carried::Route(_) | Carried::Unrouted => {
                (None, explicit_model.map_or("default", ModelProfile::as_str))
            }
            Carried::Afresh => match explicit_model {
                Some(profile) => (None, profile.as_str()),
                None => (
                    grading_route(store, task).map(|(d, c)| (d, Some(c))),
                    "default",
                ),
            },
        },
        None => match explicit_model {
            Some(profile) => (None, profile.as_str()),
            None => (
                grading_route(store, task).map(|(d, c)| (d, Some(c))),
                "default",
            ),
        },
    }
}

/// The text agent grading classifies an objective's difficulty from: its
/// own specification, its title and prompt, and nothing the brief adds
/// around them (the standing rules, earlier tasks' reports, gate history,
/// a continuation note), whose words would move the classifier whatever
/// the objective asks.
pub(crate) fn grading_text(task: &Task) -> String {
    format!("{}\n\n{}", task.title, task.prompt)
}

/// Say where agent grading put objective `objective`'s task `assigned`:
/// its preset, difficulty and model, and whether it is a re-probe or a
/// continuation's carried grading (stdout), with the classifier's and the
/// re-probe's notes (stderr).
fn say_route(
    mission: i64,
    objective: u32,
    assigned: i64,
    decision: &RoutingDecision,
    classified: Option<&DifficultyClassification>,
    continues: Option<&Overrun>,
) {
    let role = spawn_core::grading::tier_role(Some(decision.preset_grade)).unwrap_or("-");
    println!(
        "integrate: mission {} objective {} -> task {assigned}: agent grading routed it to \
         preset {} ({role}) at {} ({}){}",
        mission,
        objective,
        decision.preset_id,
        decision.difficulty,
        decision.model_profile.as_str(),
        match (classified, continues) {
            (None, Some(overrun)) => format!(
                ", the grading of task #{} carried (routed at {})",
                overrun.task, decision.routed_difficulty
            ),
            _ if decision.reprobe => ", a re-probe".to_string(),
            _ => String::new(),
        }
    );
    for note in crate::missions::route_notes(&format!("task {assigned}"), decision, classified) {
        eprintln!("integrate: agent grading: {note}");
    }
}

/// How a budget overrun's continuation is graded ([`continued_route`]).
enum Carried {
    /// On the continued task's grading: this preset, which takes its
    /// stepped-up rework (`spawn_objective_assign` carries its difficulty,
    /// first preset and quality rejections).
    Route(RoutingDecision),
    /// The continued task was routed, but no preset takes its rework now:
    /// assigned without the catalog, as before agent grading.
    Unrouted,
    /// The continued task was not routed: classified and routed afresh.
    Afresh,
}

/// The grading of objective `task`'s continuation of the overrun task
/// `continued` (docs/agent-grading.md): a routed task's continuation keeps
/// its stepped-up grading ([`crate::missions::continuation_route`]),
/// never routed afresh onto a weaker preset; anything that fails is said
/// and the continuation assigned without the catalog.
fn continued_route(store: &PostgresStore, task: &Task, continued: i64) -> Carried {
    match crate::missions::continuation_route(store, continued) {
        Ok(None) => Carried::Afresh,
        Ok(Some(Ok(decision))) => Carried::Route(decision),
        Ok(Some(Err(error))) => {
            eprintln!(
                "integrate: objective {}: agent grading: the continuation of task {continued} \
                 keeps no preset ({error}): assigned on the default model profile, as without \
                 the catalog",
                task.id
            );
            Carried::Unrouted
        }
        Err(error) => {
            eprintln!(
                "integrate: objective {}: agent grading not used for the continuation of task \
                 {continued} ({error}): assigned on the default model profile, as without the \
                 catalog",
                task.id
            );
            Carried::Unrouted
        }
    }
}

/// Where agent grading routes objective `task` (docs/agent-grading.md):
/// [`crate::missions::route_unflagged`] on [`grading_text`], the rule an
/// unflagged `spawn task assign` follows, re-probe included. None (the
/// task is assigned as before agent grading: the default model profile,
/// `l2`, no preset) when the catalog is empty, covers neither its
/// classified difficulty nor `l2`, or cannot be read or routed: the
/// objective is assigned all the same, and anything but an empty catalog
/// is said.
fn grading_route(
    store: &PostgresStore,
    task: &Task,
) -> Option<(RoutingDecision, DifficultyClassification)> {
    match crate::missions::route_unflagged(store, &grading_text(task), "the default model profile")
    {
        Ok(crate::missions::CatalogRoute::Routed(decision, classified)) => {
            Some((decision, classified))
        }
        Ok(crate::missions::CatalogRoute::Unrouted { fallback }) => {
            if let Some(why) = fallback {
                println!("integrate: objective {}: agent grading: {why}", task.id);
            }
            None
        }
        Err(error) => {
            eprintln!(
                "integrate: objective {}: agent grading not used ({error}): assigned on the \
                 default model profile, as without the catalog",
                task.id
            );
            None
        }
    }
}

/// The usage of `spawn objective`, the only copy (main's help reads it).
pub(crate) const RETIRE_USAGE: &str = "usage: spawn objective retire --mission <m> --objective <n> \
                            --kind on-main|renumbered|obsolete --by <name> --reason <text>";

/// `spawn objective retire --mission <m> --objective <n> --kind
/// on-main|renumbered|obsolete --by <name> --reason <text>` (objective
/// 210): close by hand an objective that can never land (its work already
/// on main, renumbered, obsolete), naming its kind (objective 223), who and
/// why. The store refuses a kind not of the three, and an on-main one no
/// accepted gate of a landed task of the mission shows passing (with no
/// gate since finding it red on main). One `objective.retired` through the store's
/// `spawn_objective_retire`, which sets `caller` from the login (the
/// owner's or the supervisor's) and refuses, recording nothing, a blank
/// `by` or `reason`, a mission that does not exist or has no backlog, an
/// objective with a task in flight, and one already closed (landed,
/// solved on the base or retired). The objective need not be in the
/// backlog. Prints `{event, objective: "<m>/<NNN>"}`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    match rest.first().map(String::as_str) {
        Some("retire") => {}
        Some(other) => return Err(format!("unknown objective command {other}\n{RETIRE_USAGE}")),
        None => return Err(RETIRE_USAGE.to_string()),
    }
    let record = retire_record(&crate::Flags::parse(&rest[1..])?)?;
    let store = crate::open_store()?;
    let event = store
        .objective_retire(&record)
        .map_err(|error| error.to_string())?;
    let answer = json!({"event": event, "objective": crate::verify::name(
        record["id"].as_i64().unwrap_or_default(),
        record["objective"].as_i64().unwrap_or_default())});
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).unwrap_or_else(|_| "{}".to_string())
    );
    Ok(0)
}

/// The `objective.retired` record `spawn objective retire <flags>` asks
/// for: `--mission` and `--objective` whole numbers from 1, `--kind`,
/// `--by` and `--reason`, and no other flag. The kind's value, the lengths
/// and blankness are the store's to check, so one rule refuses them.
fn retire_record(flags: &crate::Flags) -> Result<serde_json::Value, String> {
    if let Some(other) = flags
        .names()
        .find(|flag| !["mission", "objective", "kind", "by", "reason"].contains(flag))
    {
        return Err(format!("unknown flag --{other}\n{RETIRE_USAGE}"));
    }
    let required = |flag: &str| {
        flags
            .get(flag)
            .ok_or_else(|| format!("--{flag} is required\n{RETIRE_USAGE}"))
    };
    let number = |flag: &str, most: i64| -> Result<i64, String> {
        let text = required(flag)?;
        text.parse::<i64>()
            .ok()
            .filter(|number| {
                (1..=most).contains(number) && text.bytes().all(|b| b.is_ascii_digit())
            })
            .ok_or_else(|| format!("--{flag} is a whole number from 1, not '{text}'"))
    };
    let mission = number("mission", i64::MAX)?;
    let objective = number("objective", i64::from(i32::MAX))?;
    Ok(
        json!({"type": "objective.retired", "id": mission, "objective": objective,
              "kind": required("kind")?, "by": required("by")?, "reason": required("reason")?}),
    )
}

#[cfg(test)]
pub(crate) type TestMission = Mission;

#[cfg(test)]
pub(crate) fn test_sample_feature_registry() -> serde_json::Value {
    tests::sample_feature_registry()
}

#[cfg(test)]
mod tests {
    use super::{
        ACTIVE_MEASURE, Attempts, Landing, Outcome, PriorWork, Task, attempt_limit, attempts,
        brief, choose, grading_text, holds, is_open, load_backlog, metric_lines, next_open,
        order_problems, overruns, recurring, workers, yields,
    };
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    /// Agent grading classifies an objective by its own title and prompt
    /// alone: the standing rules and an earlier task's report, which the
    /// brief carries, would move the classifier whatever the objective
    /// asks (a typo fix read as `l3` for a report's word about a migration).
    #[test]
    fn grading_classifies_the_objectives_own_text_not_its_brief() {
        use spawn_core::grading::{TaskDifficulty, classify_difficulty};
        let mut typo = objective(7, false);
        typo.title = "Typo".to_string();
        typo.prompt = "Fix the typo in README.md".to_string();
        assert_eq!(grading_text(&typo), "Typo\n\nFix the typo in README.md");
        assert_eq!(
            classify_difficulty(&grading_text(&typo)).difficulty,
            TaskDifficulty::L1
        );
        let prior = [PriorWork {
            task: 3,
            outcome: Some("rejected".to_string()),
            reason: Some("the schema migration failed: ALTER TABLE on schema.sql".to_string()),
            commit: None,
            report: Some("Tried the SQL injection fix in the authentication path".to_string()),
        }];
        let whole = brief(&typo, None, &prior, &[], None);
        assert!(whole.contains("ALTER TABLE"), "{whole}");
        assert_ne!(
            classify_difficulty(&whole).difficulty,
            TaskDifficulty::L1,
            "the whole brief would not read as the typo fix it is"
        );
        let mut hard = objective(8, false);
        hard.prompt = "Harden authentication: stop the SQL injection".to_string();
        assert_eq!(
            classify_difficulty(&grading_text(&hard)).difficulty,
            TaskDifficulty::L3
        );
    }

    fn untried() -> BTreeMap<u32, Attempts> {
        BTreeMap::new()
    }

    fn objective(id: u32, recurring: bool) -> Task {
        Task::for_test(id, recurring)
    }

    fn landing(objective: u32, metric: Option<&str>) -> Landing {
        Landing {
            objective,
            metric: metric.map(str::to_string),
            retired: false,
        }
    }

    #[test]
    fn the_lowest_open_objective_is_next() {
        let backlog = [objective(1, false), objective(2, true), objective(3, false)];
        assert_eq!(next_open(&backlog, &[]).map(|task| task.id), Some(1));
        let solved_one = [landing(1, None)];
        assert_eq!(
            next_open(&backlog, &solved_one).map(|task| task.id),
            Some(2)
        );
        let missed = [
            landing(
                2,
                Some("METRIC ingest_total_ns baseline=1500 candidate=1200"),
            ),
            landing(1, None),
        ];
        assert_eq!(next_open(&backlog, &missed).map(|task| task.id), Some(2));
        // Newest first: the latest landing decides.
        let met = [
            landing(
                2,
                Some("METRIC ingest_total_ns baseline=1200 candidate=1021"),
            ),
            landing(
                2,
                Some("METRIC ingest_total_ns baseline=1500 candidate=1200"),
            ),
            landing(1, None),
        ];
        assert_eq!(next_open(&backlog, &met).map(|task| task.id), Some(3));
        let all = [landing(3, None), met[0].clone(), landing(1, None)];
        assert!(next_open(&backlog, &all).is_none());
    }

    fn ids(tasks: &[&Task]) -> Vec<u32> {
        tasks.iter().map(|task| task.id).collect()
    }

    /// An overrun outcome: `task.over_budget` with the work it kept.
    fn overrun_outcome(
        task: i64,
        objective: u32,
        continues: Option<i64>,
        commit: Option<&str>,
        diff: Option<&str>,
    ) -> Outcome {
        Outcome {
            kind: "task.over_budget".to_string(),
            objective,
            task,
            at_ms: Some(1_000),
            continues,
            chain: continues.map(|_| true),
            branch: Some(format!("spawn/agent_worker_objective_{task}")),
            commit: commit.map(str::to_string),
            diff: diff.map(str::to_string),
            tool_calls: Some(6),
            budget: Some(json!({"tool_calls": 5})),
            reason: Some("the task made more than 5 tool calls".to_string()),
            verdict: None,
            measure: None,
            yielded: None,
        }
    }

    /// The next task of an objective is told what it continues: the task,
    /// the branch, the commit and that commit's diff stat, and that the work
    /// is in its workspace to continue.
    #[test]
    fn a_continuation_is_told_the_task_the_branch_the_commit_and_its_diff() {
        let outcome = overrun_outcome(
            84,
            17,
            None,
            Some("d44c6011aa22bb33cc44dd55ee66ff7700112233"),
            Some(" big.txt | 120 ++++++\n 1 file changed, 120 insertions(+)"),
        );
        let overrun = overruns(&[outcome]).remove(&17).expect("the overrun");
        let text = brief(&objective(17, false), None, &[], &[], Some(&overrun));
        assert!(text.contains("continues task #84"), "{text}");
        assert!(
            text.contains("spawn/agent_worker_objective_84"),
            "the branch: {text}"
        );
        assert!(
            text.contains("d44c6011aa22bb33cc44dd55ee66ff7700112233"),
            "the commit: {text}"
        );
        assert!(text.contains("big.txt"), "the diff: {text}");
        assert!(text.contains("1 file changed, 120 insertions(+)"), "{text}");
        assert!(text.contains("continue it, do not redo it"), "{text}");
        assert!(text.contains("6 tool calls"), "{text}");
        assert!(text.contains("{\"tool_calls\":5}"), "the budget: {text}");
        // A push that failed is said so, and the branch is still named.
        let lost = Outcome {
            commit: None,
            diff: None,
            ..overrun_outcome(84, 17, None, None, None)
        };
        let lost = overruns(&[lost]).remove(&17).expect("the overrun");
        let text = brief(&objective(17, false), None, &[], &[], Some(&lost));
        assert!(text.contains("its push failed"), "{text}");
        assert!(text.contains("spawn/agent_worker_objective_84"), "{text}");
    }

    /// A second overrun in a chain holds its objective until the mission is
    /// configured again; a first overrun holds nothing.
    #[test]
    fn a_second_overrun_holds_its_objective_until_a_configure() {
        let first = overrun_outcome(84, 17, None, Some("aa11bb22"), None);
        let second = overrun_outcome(87, 17, Some(84), Some("aa11bb22"), None);
        let outcomes = [first.clone(), second.clone()];
        let latest = overruns(&outcomes);
        let chain = latest.get(&17).expect("the latest overrun");
        assert_eq!(chain.task, 87, "the latest overrun is the continuation's");
        assert!(
            holds(chain, None),
            "a second overrun holds without a configure"
        );
        assert!(
            holds(chain, Some(1_000)),
            "a configure at the record's own time does not release it"
        );
        assert!(!holds(chain, Some(1_001)), "a newer configure releases it");
        let first = overruns(&[first]).remove(&17).expect("the first overrun");
        assert!(!holds(&first, None), "a first overrun holds nothing");
    }

    /// The first overrun of an objective is continued (not held); the
    /// mission's next open objective takes the freed slot of a held one.
    #[test]
    fn the_next_open_objective_takes_the_slot_of_a_held_one() {
        let backlog = [objective(17, false), objective(18, false)];
        let first = overruns(&[overrun_outcome(84, 17, None, Some("aa11bb22"), None)]);
        let held: BTreeSet<u32> = first
            .iter()
            .filter(|(_, overrun)| holds(overrun, None))
            .map(|(id, _)| *id)
            .collect();
        assert!(held.is_empty(), "the first overrun is continued");
        let chained = overruns(&[overrun_outcome(87, 17, Some(84), Some("aa11bb22"), None)]);
        let held: BTreeSet<u32> = chained
            .iter()
            .filter(|(_, overrun)| holds(overrun, None))
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(held, BTreeSet::from([17]));
        assert_eq!(
            ids(&choose(
                &backlog,
                &[],
                &BTreeSet::new(),
                &untried(),
                &held,
                2
            )),
            vec![18],
            "the freed slot goes to the next open objective"
        );
        assert_eq!(
            ids(&choose(
                &backlog,
                &[],
                &BTreeSet::new(),
                &untried(),
                &BTreeSet::new(),
                2
            )),
            vec![17, 18],
            "without the hold, both are open"
        );
    }

    #[test]
    fn free_slots_get_the_lowest_open_objectives_not_in_flight() {
        let backlog = [
            objective(1, false),
            objective(2, false),
            objective(3, false),
            objective(4, false),
        ];
        let none = BTreeSet::new();
        assert_eq!(
            ids(&choose(
                &backlog,
                &[],
                &none,
                &untried(),
                &BTreeSet::new(),
                3
            )),
            vec![1, 2, 3],
            "lowest first"
        );
        // Solved objectives and those in flight are skipped.
        let solved = [landing(1, None)];
        let flying = BTreeSet::from([2]);
        assert_eq!(
            ids(&choose(
                &backlog,
                &solved,
                &flying,
                &untried(),
                &BTreeSet::new(),
                3
            )),
            vec![3, 4]
        );
        // No free slot, nothing.
        assert!(choose(&backlog, &[], &none, &untried(), &BTreeSet::new(), 0).is_empty());
        // Fewer open objectives than slots: only those.
        let three_solved = [landing(1, None), landing(2, None), landing(3, None)];
        assert_eq!(
            ids(&choose(
                &backlog,
                &three_solved,
                &none,
                &untried(),
                &BTreeSet::new(),
                3
            )),
            vec![4]
        );
    }

    #[test]
    fn a_recurring_objective_in_flight_is_not_chosen_twice() {
        let backlog = [objective(1, true), objective(2, false)];
        // Recurring and not met: open after every landing, but one task at a time.
        let missed = [landing(
            1,
            Some("METRIC ingest_total_ns baseline=1500 candidate=1200"),
        )];
        let none = BTreeSet::new();
        assert_eq!(
            ids(&choose(
                &backlog,
                &missed,
                &none,
                &untried(),
                &BTreeSet::new(),
                2
            )),
            vec![1, 2]
        );
        let flying = BTreeSet::from([1]);
        assert_eq!(
            ids(&choose(
                &backlog,
                &missed,
                &flying,
                &untried(),
                &BTreeSet::new(),
                2
            )),
            vec![2]
        );
    }

    #[test]
    fn the_worker_limit_defaults_to_one() {
        assert_eq!(workers(&json!({"backlog": "/b", "resident": "r"})), 1);
        assert_eq!(
            workers(&json!({"backlog": "/b", "resident": "r", "workers": 3})),
            3
        );
        assert_eq!(workers(&json!({"workers": 0})), 1, "never below one");
    }

    #[test]
    fn a_metric_line_is_read() {
        let metrics = metric_lines("METRIC ingest_total_ns baseline=1573 candidate=1021");
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].name, "ingest_total_ns");
        assert_eq!(metrics[0].baseline, Some(1573.0));
        assert_eq!(metrics[0].candidate, Some(1021.0));
    }

    #[test]
    fn a_recurring_objective_needs_a_metric_and_a_target() {
        let dir = std::env::temp_dir().join(format!("spawn-backlog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let write = |body: &str| std::fs::write(dir.join("001.json"), body).expect("write");
        write(
            r#"{"id": 1, "prompt": "go faster", "recurring": true, "metric": "ns", "target": 900}"#,
        );
        assert_eq!(load_backlog(&dir).expect("valid").len(), 1);
        write(r#"{"id": 1, "prompt": "go faster", "recurring": true, "metric": "ns"}"#);
        assert!(load_backlog(&dir).is_err(), "never met");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory that is gone (moved, renamed, deleted) is an error, not an
    /// empty backlog: the feature map carries it as `backlog_error` instead
    /// of rendering four empty columns as "no capabilities".
    #[test]
    fn a_backlog_directory_that_is_gone_is_an_error() {
        let dir = std::env::temp_dir().join(format!(
            "spawn-backlog-gone-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let error = load_backlog(&dir).expect_err("a moved backlog is not empty");
        assert!(
            error.starts_with(&format!("read {}: ", dir.display())),
            "{error}"
        );
    }

    /// An outcome as the store gives it. A conflict's `merge` (how main went
    /// into the workspace) is in the record but no longer read: no conflict
    /// counts, however it merged.
    fn outcome(kind: &str, objective: u32, verdict: Option<&str>, _merge: Option<&str>) -> Outcome {
        Outcome {
            kind: kind.to_string(),
            objective,
            task: 0,
            at_ms: None,
            continues: None,
            chain: None,
            branch: None,
            commit: None,
            diff: None,
            tool_calls: None,
            budget: None,
            reason: None,
            verdict: verdict.map(str::to_string),
            measure: None,
            yielded: None,
        }
    }

    /// An abort the active-time budget made, as `enforce_budget` records it.
    fn active_abort(objective: u32) -> Outcome {
        let mut abort = outcome("task.aborted", objective, None, None);
        abort.measure = Some(ACTIVE_MEASURE.to_string());
        abort
    }

    fn gated(objective: u32, verdict: &str) -> Outcome {
        outcome("task.gated", objective, Some(verdict), None)
    }

    /// An objective mission with `workers` slots and these tasks in flight:
    /// `(id, objective, state)`.
    fn mission(workers: u32, tasks: &[(i64, u32, &str)]) -> crate::integrate::Mission {
        serde_json::from_value(json!({
            "id": 4, "gate": "/g", "accept": "gate",
            "objectives": {"backlog": "/b", "resident": "rsi", "workers": workers},
            "tasks": tasks.iter().map(|(id, objective, state)| json!({
                "id": id, "agent_id": format!("agent_worker_objective_{id}"),
                "session_id": format!("session_worker_objective_{id}"),
                "state": state, "objective": objective,
            })).collect::<Vec<_>>(),
        }))
        .expect("a mission")
    }

    /// Only evidence against the work counts: a rejection, an
    /// incompatibility, an abort the active-time budget made. Main moving
    /// (a conflict, however it was merged), an abort without a measure (the
    /// old wall-clock budget's, the store's for a stale landing) and the
    /// host's verdicts count for nothing; a yield or an acceptance starts
    /// the count again.
    #[test]
    fn failed_attempts_are_evidence_against_the_work() {
        let outcomes = [
            gated(1, "rejected"),
            gated(1, "incompatible"),
            active_abort(1),
            // Main moved under the task: nothing, whatever the merge.
            outcome("task.gated", 1, Some("conflict"), Some("marked")),
            outcome("task.gated", 1, Some("conflict"), Some("unmarked")),
            outcome("task.gated", 1, Some("conflict"), Some("pending")),
            outcome("task.gated", 1, Some("conflict"), None),
            outcome("task.gated", 1, Some("conflict"), Some("not_mounted")),
            outcome("task.gated", 1, Some("conflict"), Some("busy")),
            outcome("task.gated", 1, Some("conflict"), Some("failed")),
            outcome("task.gated", 1, Some("conflict"), Some("merged")),
            // An abort no active-time measure made: nothing.
            outcome("task.aborted", 1, None, None),
            // The host's: nothing.
            gated(1, "no_room"),
            gated(1, "host_fault"),
            gated(1, "stale"),
            gated(1, "aborted"),
        ];
        let counted = attempts(&outcomes);
        assert_eq!(counted[&1].yields, 0);
        assert_eq!(
            counted[&1].failures,
            ["rejected", "incompatible", "aborted over budget"]
        );
        let after = attempts(&[
            gated(2, "rejected"),
            outcome("task.cancelled", 2, None, None),
            gated(2, "rejected"),
            gated(3, "rejected"),
            gated(3, "rejected"),
            gated(3, "accepted"),
            gated(3, "incompatible"),
        ]);
        assert_eq!(
            after[&2],
            Attempts {
                yields: 1,
                failures: vec!["rejected".to_string()]
            }
        );
        assert_eq!(
            after[&3].failures,
            ["incompatible"],
            "an acceptance ends the count"
        );
    }

    /// Fewest yields first, then fewest failed attempts, then the lowest id.
    #[test]
    fn free_slots_go_to_the_fewest_attempts() {
        let backlog: Vec<Task> = [19, 21, 23, 25, 26].map(|id| objective(id, false)).to_vec();
        let tried = attempts(&[
            gated(19, "rejected"),
            gated(19, "rejected"),
            outcome("task.cancelled", 19, None, None),
            gated(21, "rejected"),
            gated(23, "rejected"),
            gated(23, "rejected"),
        ]);
        let none = BTreeSet::new();
        assert_eq!(
            ids(&choose(&backlog, &[], &none, &tried, &BTreeSet::new(), 5)),
            vec![25, 26, 21, 23, 19]
        );
        assert_eq!(
            ids(&choose(&backlog, &[], &none, &tried, &BTreeSet::new(), 1)),
            vec![25]
        );
    }

    /// Three slots held by three objectives at the limit: the tasks being
    /// worked again yield, and the others get the slots, 025 and 026 first.
    /// A healthy objective (under the limit) and a reported task keep
    /// theirs; a task under a gate or aborted this pass does not yield.
    #[test]
    fn objectives_at_the_limit_yield_their_slots() {
        let three = |objective| {
            [
                gated(objective, "rejected"),
                gated(objective, "incompatible"),
                active_abort(objective),
            ]
        };
        let outcomes: Vec<Outcome> = [three(19), three(21), three(23)].concat();
        let tried = attempts(&outcomes);
        let stuck = mission(
            3,
            &[
                (127, 19, "revise"),
                (106, 21, "delivered"),
                (160, 23, "assigned"),
            ],
        );
        let none = BTreeSet::new();
        let slots = yields(&stuck, &tried, 3, &none);
        assert_eq!(
            slots
                .iter()
                .map(|slot| (slot.task, slot.objective))
                .collect::<Vec<_>>(),
            [(127, 19), (106, 21), (160, 23)]
        );
        assert!(
            slots[0]
                .reason()
                .contains("objective 19 had 3 failed attempts")
        );
        assert!(slots[0].reason().contains("task #127 yields its slot"));
        // After the yields: every slot free, the others first.
        let mut after = tried.clone();
        for slot in &slots {
            let entry = after.entry(slot.objective).or_default();
            entry.yields += 1;
            entry.failures.clear();
        }
        let backlog: Vec<Task> = [19, 21, 23, 25, 26].map(|id| objective(id, false)).to_vec();
        assert_eq!(
            ids(&choose(
                &backlog,
                &[],
                &BTreeSet::new(),
                &after,
                &BTreeSet::new(),
                3
            )),
            vec![25, 26, 19]
        );

        // Under the limit, reported, under a gate, aborted this pass: none yields.
        assert!(yields(&stuck, &tried, 4, &none).is_empty(), "healthy");
        let waiting = mission(
            3,
            &[
                (127, 19, "reported"),
                (106, 21, "landing"),
                (160, 23, "accepted"),
            ],
        );
        assert!(yields(&waiting, &tried, 3, &none).is_empty());
        assert!(yields(&stuck, &tried, 3, &BTreeSet::from([127, 106, 160])).is_empty());
        // An objective with no failures is untouched at any limit.
        let healthy = mission(1, &[(200, 30, "revise")]);
        assert!(yields(&healthy, &tried, 1, &none).is_empty());

        // Three gate rejections in a row, all objective 30's: it yields at
        // any limit, with the run in its record's reason; two do not, nor a
        // run that names another objective, nor its task under a gate.
        let mut rejected = mission(1, &[(200, 30, "revise")]);
        rejected.gate_rejections = 3;
        rejected.gate_rejection_objective = Some(30);
        let slots = yields(&rejected, &tried, 99, &none);
        assert_eq!(slots.len(), 1);
        assert_eq!((slots[0].task, slots[0].rejections), (200, Some(3)));
        assert!(
            slots[0]
                .reason()
                .starts_with("3 gate rejections in a row, all objective 30's tasks: task #200"),
            "{}",
            slots[0].reason()
        );
        assert!(yields(&rejected, &tried, 99, &BTreeSet::from([200])).is_empty());
        rejected.gate_rejections = 2;
        assert!(yields(&rejected, &tried, 99, &none).is_empty(), "two");
        rejected.gate_rejections = 3;
        rejected.gate_rejection_objective = Some(31);
        assert!(
            yields(&rejected, &tried, 99, &none).is_empty(),
            "another's run"
        );
    }

    /// Mission 4 as the live log had it at 2026-11-07 23:05:46, when task
    /// 113 (objective 023) was aborted over budget: every gate verdict,
    /// abort and yield of its objective tasks until then (read-only, the
    /// store's objective outcomes). Then, 127 (019) and 106 (021) were
    /// reported, and the old rule gave the freed slot to 023 again (task
    /// 160, five seconds later). Now neither reported task yields (106 went
    /// on to land, 127 to be accepted), and the slot goes to 025: 023 has a
    /// failed attempt (113's rejection; its conflicts were main moving) and
    /// 025 none.
    #[test]
    fn mission_4_at_23_05_assigns_objective_25() {
        let outcomes: Vec<Outcome> = serde_json::from_str(include_str!(
            "../tests/data/mission-4-outcomes-2026-11-07T23-05-46.json"
        ))
        .expect("the outcomes");
        let tried = attempts(&outcomes);
        assert_eq!(tried[&19].failures, ["incompatible"]);
        assert_eq!(tried[&21].failures, ["rejected"]);
        assert_eq!(tried[&23].failures, ["rejected"]);
        let after_abort = mission(3, &[(127, 19, "reported"), (106, 21, "reported")]);
        let none = BTreeSet::new();
        assert!(yields(&after_abort, &tried, attempt_limit(None), &none).is_empty());
        // The deployed backlog then: open are 019, 021, 023, 025-034.
        let backlog: Vec<Task> = [19, 21, 23, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34]
            .map(|id| objective(id, false))
            .to_vec();
        let flying = BTreeSet::from([19, 21]);
        assert_eq!(
            ids(&choose(&backlog, &[], &flying, &tried, &BTreeSet::new(), 1)),
            vec![25]
        );
        // Had 127 been sent back to revise, it would keep its slot too: one
        // failed attempt (the old rule counted seven and yielded it).
        let sent_back = mission(3, &[(127, 19, "revise"), (106, 21, "reported")]);
        assert!(yields(&sent_back, &tried, attempt_limit(None), &none).is_empty());
        assert_eq!(
            ids(&choose(
                &backlog,
                &[],
                &BTreeSet::from([21]),
                &tried,
                &BTreeSet::new(),
                2
            )),
            vec![25, 26]
        );
    }

    /// Mission 4 as the live log had it at 2026-11-08 04:47:05, right after
    /// the owner batch deployed: every outcome of its objective tasks up to
    /// task 167's conflict (seq 1027), without the yield of 166 (seq 1025)
    /// that the old rule made then (read-only, the store's objective
    /// outcomes). The old rule set aside 166 (objective 025: "aborted over
    /// budget, rejected, conflict") and 167 (023: "conflict, conflict,
    /// conflict, rejected, aborted over budget, aborted over budget,
    /// conflict"), both reviewed and passing. The aborts were the old
    /// budget's (113 by the wall clock at 23:05, 160 and 164 at 300 tool
    /// calls), recorded without a measure, and the conflicts were main
    /// moving. Now each has one failed attempt, its rejection, and neither
    /// yields.
    #[test]
    fn mission_4_at_04_47_sets_aside_neither_166_nor_167() {
        let outcomes: Vec<Outcome> = serde_json::from_str(include_str!(
            "../tests/data/mission-4-outcomes-2026-11-08T04-47-05.json"
        ))
        .expect("the outcomes");
        let tried = attempts(&outcomes);
        assert_eq!(tried[&25].failures, ["rejected"]);
        assert_eq!(tried[&23].failures, ["rejected"]);
        assert_eq!(tried[&25].yields, 0);
        assert_eq!(tried[&23].yields, 0);
        // Both sent back to resolve their conflicts.
        let at_04_47 = mission(3, &[(166, 25, "revise"), (167, 23, "revise")]);
        assert!(
            yields(&at_04_47, &tried, attempt_limit(None), &BTreeSet::new()).is_empty(),
            "neither 166 nor 167 yields"
        );
        // An objective failing for real still yields: three rejections, in
        // the shape of the live records, with conflicts between them that
        // do not change the count.
        let mut failing = outcomes.clone();
        for (seq, verdict, merge) in [
            (2000, "rejected", None),
            (2001, "conflict", Some("marked")),
            (2002, "rejected", None),
            (2003, "rejected", None),
        ] {
            failing.push(
                serde_json::from_value(json!({
                    "seq": seq, "type": "task.gated", "task": 166, "objective": 26,
                    "verdict": verdict, "merge": merge, "measure": null, "yielded": null,
                }))
                .expect("an outcome"),
            );
        }
        let tried = attempts(&failing);
        assert_eq!(tried[&26].failures, ["rejected", "rejected", "rejected"]);
        let stuck = mission(3, &[(166, 25, "revise"), (200, 26, "revise")]);
        let slots = yields(&stuck, &tried, attempt_limit(None), &BTreeSet::new());
        assert_eq!(
            slots
                .iter()
                .map(|slot| (slot.task, slot.objective))
                .collect::<Vec<_>>(),
            [(200, 26)]
        );
        // So does one whose aborts the active-time budget made.
        let mut aborted = outcomes;
        aborted.extend([active_abort(27), gated(27, "rejected"), active_abort(27)]);
        assert_eq!(attempts(&aborted)[&27].failures.len(), 3);
    }

    #[test]
    fn the_attempt_limit_is_a_whole_number_from_one() {
        assert_eq!(attempt_limit(None), 3);
        assert_eq!(attempt_limit(Some(" 5 ")), 5);
        for bad in ["0", "-1", "two", "", "2.5"] {
            assert_eq!(attempt_limit(Some(bad)), 3, "{bad:?}");
        }
    }

    /// A re-assigned objective's brief carries its predecessors' work: id,
    /// outcome and reason, last checkpoint, report, and the instruction to
    /// use the reports; it sends no worker to a branch it cannot read.
    #[test]
    fn a_brief_carries_the_earlier_tasks_work() {
        let prior = [
            PriorWork {
                task: 155,
                commit: Some("c245db93e981880756015f1efac78939fbbfe11c".to_string()),
                outcome: Some("aborted".to_string()),
                reason: Some("the task ran past its 90-minute budget".to_string()),
                report: Some("## Outcome\nmostly done\n\n## Left\nthe tests".to_string()),
            },
            PriorWork {
                task: 150,
                commit: None,
                outcome: Some("yielded".to_string()),
                reason: None,
                report: Some("x".repeat(5000)),
            },
        ];
        let text = brief(&objective(59, false), None, &prior, &[], None);
        assert!(text.contains("Their reports below say what each did and found"));
        assert!(!text.contains("branch"), "{text}");
        assert!(text.contains(
            "- task 155: aborted (the task ran past its 90-minute budget); its last checkpoint \
             c245db93e981880756015f1efac78939fbbfe11c"
        ));
        assert!(text.contains("  > mostly done\n"));
        assert!(text.contains("- task 150: yielded; it recorded no checkpoint"));
        assert!(text.contains("… (cut)"), "a long report is cut");
        assert!(text.len() < 5000);
        let first = brief(&objective(59, false), None, &[], &[], None);
        assert!(!first.contains("Earlier tasks"), "a first task has none");
        assert!(
            first.contains(
                "A crate new in your tree must carry `[lints]` with `workspace = true` (and \
                 nothing else under it) in its Cargo.toml"
            ),
            "every brief carries the lint rule the gate holds a new crate to: {first}"
        );
    }

    /// Every brief says, before a worker renames anything, what the gate's
    /// test listing holds a tree to (scripts/rsi/gate.sh, "The candidate may
    /// not run fewer tests than the base, nor stop running one of the base's
    /// by name"): a renamed or moved test is a dropped one, and a test that
    /// must go is the objective's to retire, never the worker's (T304, T328:
    /// two gates rejected for a rename).
    #[test]
    fn every_brief_says_a_renamed_test_is_a_dropped_one() {
        let text = brief(&objective(59, false), None, &[], &[], None);
        for wanted in [
            "Keep every test the current main has, under its full name as cargo lists it \
             (`module::path::test_name`)",
            "refuses your tree if it runs fewer, or if one of main's is gone by that name",
            "A test renamed, moved to another module path (its name is its module path), \
             marked `#[ignore]`, deleted or left in a file no `mod` includes is gone",
            "a move that keeps the module path (the same `mod tests` in another file) keeps \
             the name",
            "A test that must go is the objective's to retire (`rsi/scenarios/retired-tests`, \
             which you may not edit): if you believe one must go, leave it in and say which \
             and why in your delivery",
        ] {
            assert!(text.contains(wanted), "{wanted:?} in {text}");
        }
    }

    /// A yield ends an objective's count, and its next task starts afresh;
    /// an abort that was recorded as the yield (a task.aborted with
    /// `yielded`, from before an overrun was its own record) counts so.
    /// After that an abort the active-time budget made is one failed
    /// attempt; one without a measure is none.
    #[test]
    fn a_yield_ends_the_count_and_an_abort_counts_by_its_measure() {
        let mut aborted = outcome("task.aborted", 23, None, None);
        aborted.yielded = Some(true);
        let outcomes = [
            gated(23, "rejected"),
            gated(23, "rejected"),
            aborted,
            gated(25, "rejected"),
            outcome("task.cancelled", 25, None, None),
        ];
        let tried = attempts(&outcomes);
        assert_eq!(
            tried[&23],
            Attempts {
                yields: 1,
                failures: Vec::new()
            }
        );
        let backlog: Vec<Task> = [23, 25, 26].map(|id| objective(id, false)).to_vec();
        assert_eq!(
            ids(&choose(
                &backlog,
                &[],
                &BTreeSet::new(),
                &tried,
                &BTreeSet::new(),
                3
            )),
            vec![26, 23, 25],
            "the untried first, then the yielded"
        );
        let next = mission(1, &[(200, 23, "assigned")]);
        assert!(
            yields(&next, &tried, 3, &BTreeSet::new()).is_empty(),
            "its next task does not yield at once"
        );
        // An abort under the limit stays a failure, as before, when the
        // active-time budget made it; one without a measure is none.
        let plain = attempts(&[active_abort(23)]);
        assert_eq!(plain[&23].failures, ["aborted over budget"]);
        assert_eq!(plain[&23].yields, 0);
        let old = attempts(&[outcome("task.aborted", 23, None, None)]);
        assert!(old[&23].failures.is_empty());
    }

    /// An objective that names the objectives it comes after is not chosen
    /// while one of them is open; a named objective the backlog does not
    /// hold must have landed. `after` is read from the backlog's JSON, and
    /// one that is not a list of ids is an error.
    #[test]
    fn an_objective_waits_for_those_it_comes_after() {
        let mut later = objective(30, false);
        later.after = vec![28, 29];
        let mut gone = objective(32, false);
        gone.after = vec![22];
        let backlog = vec![objective(28, false), objective(29, false), later, gone];
        let none = BTreeSet::new();
        assert_eq!(
            ids(&choose(
                &backlog,
                &[],
                &none,
                &untried(),
                &BTreeSet::new(),
                4
            )),
            vec![28, 29]
        );
        let one = [landing(28, None)];
        assert_eq!(
            ids(&choose(
                &backlog,
                &one,
                &none,
                &untried(),
                &BTreeSet::new(),
                4
            )),
            vec![29]
        );
        let both = [landing(29, None), landing(28, None), landing(22, None)];
        assert_eq!(
            ids(&choose(
                &backlog,
                &both,
                &none,
                &untried(),
                &BTreeSet::new(),
                4
            )),
            vec![30, 32]
        );

        let dir = std::env::temp_dir().join(format!("spawn-backlog-after-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("030.json"),
            r#"{"id": 30, "prompt": "p", "after": [28, 29]}"#,
        )
        .expect("write");
        std::fs::write(dir.join("031.json"), r#"{"id": 31, "prompt": "p"}"#).expect("write");
        let read = load_backlog(&dir).expect("valid");
        assert_eq!(read[0].after, [28, 29]);
        assert!(read[1].after.is_empty());
        std::fs::write(
            dir.join("031.json"),
            r#"{"id": 31, "prompt": "p", "after": "028"}"#,
        )
        .expect("write");
        assert!(load_backlog(&dir).is_err(), "not a list of ids");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An owner-judged objective is never assigned: not by `choose` (even
    /// with a free slot and nothing in flight), not as `next_open`; it still
    /// counts as open, so an objective after it waits, and a mission whose
    /// only unsolved objective is the owner's gets no task at all.
    #[test]
    fn an_owner_judged_objective_is_never_assigned() {
        let mut owner = objective(1, false);
        owner.owner_judged = true;
        let backlog = [owner, objective(2, false)];
        assert_eq!(next_open(&backlog, &[]).map(|task| task.id), Some(2));
        assert_eq!(
            ids(&choose(
                &backlog,
                &[],
                &BTreeSet::new(),
                &untried(),
                &BTreeSet::new(),
                5
            )),
            [2],
            "the fleet's slots skip the owner's objective"
        );
        // The mission's only unsolved objective being the owner's assigns
        // nothing, as does one whose dependents all wait on it.
        let owner_only = [backlog[0].clone()];
        assert!(next_open(&owner_only, &[]).is_none());
        assert!(
            choose(
                &owner_only,
                &[],
                &BTreeSet::new(),
                &untried(),
                &BTreeSet::new(),
                5
            )
            .is_empty()
        );
        let mut dependent = objective(3, false);
        dependent.after = vec![1];
        assert!(
            choose(
                &[backlog[0].clone(), dependent.clone()],
                &[],
                &BTreeSet::new(),
                &untried(),
                &BTreeSet::new(),
                5
            )
            .is_empty(),
            "an objective after the owner's waits until it is solved"
        );
        // Solved (landed), the owner's objective no longer holds its
        // dependent.
        let landed = [landing(1, None)];
        assert_eq!(
            ids(&choose(
                &[backlog[0].clone(), dependent],
                &landed,
                &BTreeSet::new(),
                &untried(),
                &BTreeSet::new(),
                5
            )),
            [3]
        );
    }

    /// `owner_judged` is read from the file; anything but a boolean is
    /// refused rather than read as true or false.
    #[test]
    fn the_backlog_reads_owner_judged_and_refuses_another_value() {
        let dir = std::env::temp_dir().join(format!("spawn-backlog-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("029.json"),
            r#"{"id": 29, "prompt": "p", "owner_judged": true}"#,
        )
        .expect("write");
        std::fs::write(dir.join("030.json"), r#"{"id": 30, "prompt": "p"}"#).expect("write");
        let read = load_backlog(&dir).expect("valid");
        assert!(read[0].owner_judged);
        assert!(!read[1].owner_judged, "absent is the fleet's");
        std::fs::write(
            dir.join("030.json"),
            r#"{"id": 30, "prompt": "p", "owner_judged": "yes"}"#,
        )
        .expect("write");
        assert!(load_backlog(&dir).is_err(), "not a boolean");
        std::fs::write(
            dir.join("030.json"),
            r#"{"id": 30, "prompt": "p", "owner_judged": null}"#,
        )
        .expect("write");
        assert!(load_backlog(&dir).is_err(), "null is not a boolean either");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The backlog names the one order its objectives need: 032, the
    /// soak that exercises 028's wait paths, after 028. The owner's order
    /// of 028-033 is a preference the prompts say may be broken (029 "with
    /// or after 028", 033 "with or after 020", 030 "can be solved before
    /// 028, 029, 031 and 033"): no `after` holds them back.
    #[test]
    fn the_backlog_names_its_order() {
        let backlog = load_backlog(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rsi/backlog"),
        )
        .expect("the backlog");
        let after = |id: u32| {
            backlog
                .iter()
                .find(|task| task.id == id)
                .map(|task| task.after.clone())
                .expect("in the backlog")
        };
        assert_eq!(after(32), [28]);
        for free in [29, 30, 31, 33] {
            assert!(after(free).is_empty(), "{free}");
        }
    }

    /// An order no task can meet is found: an `after` id the backlog does
    /// not hold, and every cycle once (two and three objectives), by its
    /// lowest id; a sound order, and the repository's backlog, have none.
    #[test]
    fn an_order_that_cannot_be_met_is_found() {
        let task = |id: u32, after: &[u32]| {
            let mut task = objective(id, false);
            task.after = after.to_vec();
            task
        };
        assert!(order_problems(&[task(28, &[]), task(32, &[28])]).is_empty());
        let problems = order_problems(&[
            task(28, &[30]),
            task(30, &[28]),
            task(31, &[33]),
            task(32, &[31]),
            task(33, &[32, 99]),
        ]);
        assert_eq!(
            problems,
            [
                "objective 33 comes after 99, which the backlog does not hold: it waits until \
                 99 lands",
                "objectives 28, 30 come after each other: none of them is ever assigned",
                "objectives 31, 32, 33 come after each other: none of them is ever assigned",
            ]
        );
        assert_eq!(
            order_problems(&[task(30, &[30])]),
            ["objective 30 comes after itself: it is never assigned"]
        );
        // A dense order with no cycle (each of 200 after every one before
        // it, 19,900 edges) is checked at once: no path is enumerated.
        let dense: Vec<Task> = (1..=200)
            .map(|id| task(id, &(1..id).collect::<Vec<u32>>()))
            .collect();
        let started = std::time::Instant::now();
        assert!(order_problems(&dense).is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
        let mut cyclic = dense.clone();
        cyclic[0].after = vec![200];
        assert_eq!(
            order_problems(&cyclic).len(),
            1,
            "one component of all 200, said once"
        );
        let backlog = load_backlog(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rsi/backlog"),
        )
        .expect("the backlog");
        assert!(order_problems(&backlog).is_empty());
    }

    /// Objective 210: the base-solved rule ends every objective but one the
    /// backlog positively reads as recurring. A mission with no backlog, a
    /// backlog missing, malformed or without the objective all read "not
    /// recurring"; a recurring objective in a readable backlog reads so.
    #[test]
    fn only_a_backlog_that_reads_the_objective_as_recurring_keeps_it_from_the_base_solved_rule() {
        let dir =
            std::env::temp_dir().join(format!("spawn-backlog-recurring-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the backlog");
        let at = |path: &Path| -> crate::integrate::Mission {
            serde_json::from_value(json!({
                "id": 4, "gate": "/g", "accept": "gate",
                "objectives": {"backlog": path.to_string_lossy(), "resident": "rsi", "workers": 1},
            }))
            .expect("a mission")
        };
        let mission = at(&dir);
        std::fs::write(
            dir.join("1.json"),
            r#"{"id": 1, "title": "One", "prompt": "Do it."}"#,
        )
        .expect("one");
        std::fs::write(
            dir.join("2.json"),
            r#"{"id": 2, "title": "Two", "prompt": "Do it.", "recurring": true,
                "metric": "made_up_ms", "target": 100, "direction": "lower"}"#,
        )
        .expect("two");
        assert!(!recurring(None, &mission, 1), "one-shot");
        assert!(recurring(None, &mission, 2), "recurring");
        assert!(!recurring(None, &mission, 3), "not in the backlog");
        // A malformed file: the backlog cannot be read at all.
        std::fs::write(dir.join("x.json"), "{\n").expect("malformed");
        assert!(!recurring(None, &mission, 2), "malformed backlog");
        std::fs::remove_file(dir.join("x.json")).expect("unmalformed");
        assert!(recurring(None, &mission, 2), "readable again");
        // No such directory, and a mission naming no backlog.
        assert!(
            !recurring(None, &at(&dir.join("gone")), 2),
            "missing backlog"
        );
        let none: crate::integrate::Mission =
            serde_json::from_value(json!({"id": 4, "gate": "/g", "accept": "gate"}))
                .expect("a mission");
        assert!(!recurring(None, &none, 2), "no backlog named");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Objective 210: a retired objective is closed whatever its kind, before
    /// the recurring rule, and never assigned: a recurring one with no value
    /// and a one-shot one alike. A retirement of another objective closes
    /// nothing.
    #[test]
    fn a_retired_objective_is_closed_whatever_its_kind() {
        let retired = |objective: u32| Landing {
            objective,
            metric: None,
            retired: true,
        };
        let backlog = [objective(1, false), objective(2, true), objective(3, false)];
        assert!(!is_open(&backlog[0], &[retired(1)]));
        assert!(!is_open(&backlog[1], &[retired(2)]), "recurring, no value");
        assert!(is_open(&backlog[2], &[retired(1), retired(2)]));
        assert!(is_open(&backlog[1], &[retired(1)]));
        let landings = [retired(1), retired(2)];
        assert_eq!(next_open(&backlog, &landings).map(|task| task.id), Some(3));
        let chosen = choose(
            &backlog,
            &landings,
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            3,
        );
        assert_eq!(chosen.iter().map(|task| task.id).collect::<Vec<_>>(), [3]);
    }

    /// Objective 223: a retire names its kind; without `--kind` it is
    /// refused with the usage, and the kind given is passed into the record
    /// as it is (the store judges its value).
    #[test]
    fn a_retire_needs_its_kind() {
        let flags = |kind: Option<&str>| {
            let mut args: Vec<String> = ["--mission", "4", "--objective", "61"]
                .into_iter()
                .map(String::from)
                .collect();
            if let Some(kind) = kind {
                args.extend(["--kind".to_string(), kind.to_string()]);
            }
            args.extend(["--by", "lead", "--reason", "renumbered to 63"].map(String::from));
            crate::Flags::parse(&args).expect("flags")
        };
        let error = super::retire_record(&flags(None)).expect_err("no kind");
        assert!(error.starts_with("--kind is required\n"), "{error}");
        assert!(error.contains(super::RETIRE_USAGE), "{error}");
        for kind in ["renumbered", "on-main", "landed"] {
            assert_eq!(
                super::retire_record(&flags(Some(kind))).expect("a record"),
                json!({"type": "objective.retired", "id": 4, "objective": 61, "kind": kind,
                       "by": "lead", "reason": "renumbered to 63"})
            );
        }
    }

    /// Phase 3: an objective's kind is one sum type. The older backlog
    /// files (`"recurring": true` with `metric`, `target`, `direction`) and
    /// the newer `"kind"` read the same; the two together must agree; a
    /// recurring one without both a metric and a target is refused, and a
    /// one-shot one's metric fields are not read. `feature` names the
    /// capability it advances.
    #[test]
    fn an_objective_kind_reads_old_and_new_backlog_files_alike() {
        use super::{Direction, ObjectiveKind, task_of};
        let kind = |text: &str| task_of(text, "t.json").map(|task| task.kind);
        let ns = ObjectiveKind::Recurring {
            metric: "ns".to_string(),
            target: 900.0,
            dir: Direction::Lower,
        };
        let old = r#"{"id": 1, "prompt": "p", "recurring": true, "metric": "ns", "target": 900}"#;
        let new = r#"{"id": 1, "prompt": "p", "kind": "recurring", "metric": "ns", "target": 900}"#;
        let both = r#"{"id": 1, "prompt": "p", "kind": "recurring", "recurring": true,
                       "metric": "ns", "target": 900, "direction": "lower"}"#;
        for text in [old, new, both] {
            assert_eq!(kind(text), Ok(ns.clone()), "{text}");
        }
        assert_eq!(
            kind(
                r#"{"id": 1, "prompt": "p", "recurring": true, "metric": "rps", "target": 5,
                     "direction": "higher"}"#
            ),
            Ok(ObjectiveKind::Recurring {
                metric: "rps".to_string(),
                target: 5.0,
                dir: Direction::Higher
            })
        );
        for one_shot in [
            r#"{"id": 1, "prompt": "p"}"#,
            r#"{"id": 1, "prompt": "p", "recurring": false, "metric": "ns", "target": 1}"#,
            r#"{"id": 1, "prompt": "p", "kind": "one_shot"}"#,
            r#"{"id": 1, "prompt": "p", "kind": "one-shot", "recurring": null}"#,
        ] {
            assert_eq!(kind(one_shot), Ok(ObjectiveKind::OneShot), "{one_shot}");
        }
        for refused in [
            r#"{"id": 1, "prompt": "p", "kind": "recurring", "metric": "ns"}"#,
            r#"{"id": 1, "prompt": "p", "kind": "recurring", "recurring": false,
                "metric": "ns", "target": 1}"#,
            r#"{"id": 1, "prompt": "p", "kind": "sometimes"}"#,
            r#"{"id": 1, "prompt": "p", "recurring": "yes"}"#,
        ] {
            assert!(kind(refused).is_err(), "{refused}");
        }
        let task = task_of(old, "t.json").expect("a task");
        assert!(task.kind.is_recurring());
        assert!(task.meets(900.0) && task.meets(10.0) && !task.meets(901.0));
        assert_eq!(task.kind.metric(), Some("ns"));
        assert_eq!(task.feature, None);
        let planned = task_of(
            r#"{"id": 2, "prompt": "p", "feature": "cap-engine", "after": [1]}"#,
            "t.json",
        )
        .expect("a planned task");
        assert_eq!(planned.feature.as_deref(), Some("cap-engine"));
        assert_eq!(planned.after, [1]);
        assert!(!planned.meets(0.0), "a one-shot objective has no target");
        assert!(task_of(r#"{"id": 2, "prompt": "p", "feature": 7}"#, "t.json").is_err());
    }

    /// Phase 3: an absolute backlog is a directory on this host; a relative
    /// one is a directory of the source's main in its mirror under the
    /// root, and needs a source and a sound path.
    #[test]
    fn a_relative_backlog_is_read_from_the_sources_mirror() {
        use super::{BacklogAt, mirror_directory};
        let root = Path::new("/srv/spawn-root");
        assert_eq!(
            BacklogAt::of("/srv/acme/rsi/backlog", Some("/srv/acme"), Some(root)),
            Ok(BacklogAt::Disk(
                Path::new("/srv/acme/rsi/backlog").to_path_buf()
            ))
        );
        assert_eq!(
            BacklogAt::of("rsi/backlog/core/", Some("/srv/acme"), Some(root)),
            Ok(BacklogAt::Mirror {
                mirror: crate::sources::mirror_path(root, Some("/srv/acme")).expect("a mirror"),
                directory: "rsi/backlog/core".to_string(),
            })
        );
        assert!(
            BacklogAt::of("rsi/backlog/core", None, Some(root)).is_err(),
            "no source"
        );
        for unsound in ["../x", "rsi/../x", "./rsi", "rsi//x", "-rsi", "rsi/b c", ""] {
            assert!(mirror_directory(unsound).is_err(), "{unsound:?}");
        }
        assert_eq!(
            mirror_directory("rsi/backlog/web-ui/"),
            Ok("rsi/backlog/web-ui".to_string())
        );
    }

    /// A mirror-backed backlog reads every `*.json` directly in its
    /// directory at main, by id, through git (never a checkout): files
    /// elsewhere, other names and directories are not objectives, and a
    /// directory main does not hold yet is an empty backlog. `recurring`
    /// reads the mission's mirror under the integrator's root.
    #[test]
    fn a_mirror_backlog_is_read_at_main() {
        use super::BacklogAt;
        use crate::sources::test_git;
        let dir = std::env::temp_dir().join(format!(
            "spawn-mirror-backlog-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("acme");
        let backlog = work.join("rsi/backlog/core");
        std::fs::create_dir_all(backlog.join("drafts")).expect("the backlog");
        std::fs::write(
            backlog.join("002.json"),
            r#"{"id": 2, "title": "Two", "prompt": "Faster.", "kind": "recurring",
                "metric": "made_up_ms", "target": 100, "feature": "cap-engine"}"#,
        )
        .expect("two");
        std::fs::write(
            backlog.join("001.json"),
            r#"{"id": 1, "title": "One", "prompt": "Do it."}"#,
        )
        .expect("one");
        std::fs::write(backlog.join("notes.txt"), "not an objective").expect("notes");
        std::fs::write(backlog.join("drafts/003.json"), "{").expect("a draft");
        let path = work.display().to_string();
        test_git(&["init", "-q", "-b", "main", &path]).expect("init");
        test_git(&["-C", &path, "add", "-A"]).expect("add");
        test_git(&["-C", &path, "commit", "-q", "-m", "backlog"]).expect("commit");
        // Not committed: main does not hold it.
        std::fs::write(backlog.join("004.json"), "{").expect("uncommitted");
        let root = dir.join("root");
        let mirror =
            crate::sources::mirror_path(&root, Some(path.as_str())).expect("the mirror's path");
        std::fs::create_dir_all(mirror.parent().expect("sources")).expect(".sources");
        test_git(&[
            "clone",
            "-q",
            "--bare",
            &path,
            &mirror.display().to_string(),
        ])
        .expect("a mirror");
        let at = |directory: &str| BacklogAt::Mirror {
            mirror: mirror.clone(),
            directory: directory.to_string(),
        };
        let tasks = at("rsi/backlog/core").load().expect("the backlog");
        let read: Vec<(u32, bool, Option<&str>)> = tasks
            .iter()
            .map(|task| (task.id, task.kind.is_recurring(), task.feature.as_deref()))
            .collect();
        assert_eq!(read, [(1, false, None), (2, true, Some("cap-engine"))]);
        assert!(at("rsi/backlog/web").load().expect("none yet").is_empty());
        let mission: crate::integrate::Mission = serde_json::from_value(json!({
            "id": 4, "gate": "/g", "accept": "gate", "source": path,
            "objectives": {"backlog": "rsi/backlog/core", "resident": "acme_core"},
        }))
        .expect("a mission");
        assert!(!recurring(Some(root.as_path()), &mission, 1), "one-shot");
        assert!(
            recurring(Some(root.as_path()), &mission, 2),
            "recurring, read at main"
        );
        assert!(
            !recurring(Some(dir.join("elsewhere").as_path()), &mission, 2),
            "no mirror there"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) struct ObjectiveFixture {
        pub(super) store: super::PostgresStore,
        pub(super) schema: spawn_postgres::testing::TestSchema,
        pub(super) dir: std::path::PathBuf,
        repo: std::path::PathBuf,
        pub(super) ws_root: std::path::PathBuf,
        cas_dir: std::path::PathBuf,
        pub(super) mission_id: i64,
        main_oid: String,
        snap_id: String,
    }

    impl Drop for ObjectiveFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl ObjectiveFixture {
        pub(super) fn new(case: &str, registry: &serde_json::Value) -> Self {
            use crate::sources::test_git;
            use spawn_core::coord::Sha256;

            let dir = std::env::temp_dir().join(format!(
                "spawn-obj-contracted-{case}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let repo = dir.join("repo");
            let backlog = repo.join("rsi/backlog");
            let reg_dir = repo.join("docs/feature-map");
            let gate = dir.join("gate");
            let ws_root = dir.join("ws");
            let cas_dir = ws_root.join(".d6/cas");
            std::fs::create_dir_all(&backlog).expect("backlog dir");
            std::fs::create_dir_all(&reg_dir).expect("reg dir");
            std::fs::create_dir_all(&gate).expect("gate dir");
            for check in ["check-clippy.sh", "check-tests.sh"] {
                std::fs::write(gate.join(check), "#!/bin/sh\n").expect("gate check");
            }
            std::fs::create_dir_all(&ws_root).expect("ws root");
            let _ = spawn_cas::Store::open(&cas_dir).expect("cas store");

            std::fs::create_dir_all(repo.join("crates/demo/src")).expect("src dir");
            std::fs::write(repo.join("crates/demo/src/a.rs"), "pub fn a() {}\n").expect("a.rs");
            std::fs::write(repo.join("crates/demo/src/b.rs"), "pub fn b() {}\n").expect("b.rs");
            std::fs::write(
                repo.join("crates/demo/src/shared.rs"),
                "pub fn shared() {}\n",
            )
            .expect("shared.rs");
            std::fs::write(
                reg_dir.join("registry.json"),
                serde_json::to_vec_pretty(registry).expect("registry json"),
            )
            .expect("write registry");

            let repo_str = repo.display().to_string();
            test_git(&["init", "-q", "-b", "main", &repo_str]).expect("git init");
            test_git(&["-C", &repo_str, "add", "-A"]).expect("git add");
            test_git(&["-C", &repo_str, "commit", "-q", "-m", "init"]).expect("git commit");
            let main_oid =
                test_git(&["-C", &repo_str, "rev-parse", "refs/heads/main"]).expect("rev-parse");

            let schema = spawn_postgres::testing::TestSchema::new(case);
            let store = schema.store();
            let snap_id = Sha256::of(format!("snap-{main_oid}").as_bytes()).to_string();
            let tree_id = Sha256::of(format!("tree-{main_oid}").as_bytes()).to_string();
            store
                .record_snapshot(&snap_id, &main_oid, &tree_id, &[], &repo_str, 1_000)
                .expect("record base snapshot");
            store
                .resident_propose_in("rsi", "Objective resident", Some("workers"))
                .expect("propose");
            store.resident_approve("rsi").expect("approve");
            let mission_id = store
                .mission_add("contracted-obj", &json!([repo_str]), "human")
                .expect("mission_add");
            store
                .mission_configure(
                    mission_id,
                    Some(&gate.display().to_string()),
                    "gate",
                    None,
                    Some(&json!({
                        "backlog": backlog.display().to_string(),
                        "resident": "rsi",
                        "workers": 4
                    })),
                )
                .expect("configure");

            Self {
                store,
                schema,
                dir,
                repo,
                ws_root,
                cas_dir,
                mission_id,
                main_oid,
                snap_id,
            }
        }

        pub(super) fn write_objective(&self, file: &str, body: &serde_json::Value) {
            std::fs::write(
                self.repo.join("rsi/backlog").join(file),
                serde_json::to_vec_pretty(body).expect("obj json"),
            )
            .expect("write objective");
        }

        pub(super) fn mission_snapshot(&self) -> super::Mission {
            let missions: Vec<super::Mission> =
                serde_json::from_value(self.store.gated_missions().expect("gated"))
                    .expect("missions");
            missions
                .into_iter()
                .find(|m| m.id == self.mission_id)
                .expect("mission snapshot")
        }

        pub(super) fn task_count(&self) -> i64 {
            let mut client = postgres::Client::connect(self.schema.url(), postgres::NoTls)
                .expect("admin connect");
            client
                .batch_execute(&format!("set search_path to {}", self.schema.name()))
                .expect("search_path");
            client
                .query_one(
                    "select count(*) from mission_tasks where mission_id = $1",
                    &[&self.mission_id],
                )
                .expect("task count")
                .get(0)
        }
    }

    pub(super) fn sample_feature_registry() -> serde_json::Value {
        json!({
            "schema_version": 1,
            "initiative_id": "demo",
            "boundary": {
                "project_name": "Demo",
                "description": "Test registry",
                "included_categories": [],
                "exclusions": []
            },
            "features": [
                {
                    "id": "cap-defined",
                    "title": "Defined Feature",
                    "kind": "capability",
                    "summary": "Has verification spec",
                    "files": [
                        "crates/demo/src/a.rs",
                        "crates/demo/src/shared.rs",
                        "crates/demo/tests/unit.rs"
                    ],
                    "verification": {
                        "check": { "kind": "check", "name": "clippy" },
                        "invariants": ["no_build_time_code"]
                    }
                },
                {
                    "id": "cap-sibling",
                    "title": "Sibling Feature",
                    "kind": "capability",
                    "summary": "Shares shared.rs",
                    "files": [
                        "crates/demo/src/b.rs",
                        "crates/demo/src/shared.rs"
                    ],
                    "verification": {
                        "check": { "kind": "test", "command": "cargo test -p demo" },
                        "invariants": []
                    }
                },
                {
                    "id": "cap-undefined",
                    "title": "Undefined Feature",
                    "kind": "capability",
                    "summary": "Missing verification spec",
                    "files": ["crates/demo/src/b.rs"]
                }
            ]
        })
    }

    #[test]
    fn objective_with_defined_feature_assigns_contracted_task_atomically() {
        use crate::coord_store::cas::{ContextCas, digest_of};
        use spawn_core::coord::{
            Acceptance, FileLockLease, Invariant, LeaseMode, LeasePath, RepoPath, Text,
        };

        let fix = ObjectiveFixture::new("obj_feature_ok", &sample_feature_registry());
        fix.write_objective(
            "001.json",
            &json!({
                "id": 1,
                "title": "Deliver cap-defined",
                "prompt": "Implement cap-defined cleanly.",
                "feature": "cap-defined"
            }),
        );
        fix.write_objective(
            "002.json",
            &json!({
                "id": 2,
                "title": "Hand-written objective",
                "prompt": "No feature field here."
            }),
        );

        let none = BTreeSet::new();
        let assigned = super::assign_next(
            &fix.store,
            Some(&fix.ws_root),
            &fix.mission_snapshot(),
            &none,
        )
        .expect("assign contracted and hand-written objectives");
        assert_eq!(assigned.len(), 2);
        let (t1, t2) = (assigned[0], assigned[1]);

        let held = fix
            .store
            .task_contract_held(t1)
            .expect("query held contract")
            .expect("feature objective must carry revision-1 TaskContract");
        assert_eq!(held.revision, 1);
        assert_eq!(held.contract.task, t1);
        assert_eq!(held.contract.mission, fix.mission_id);
        assert_eq!(
            held.contract.source.as_str(),
            fix.repo.display().to_string()
        );
        assert_eq!(held.contract.base.commit.as_str(), fix.main_oid);
        assert_eq!(held.contract.base.snapshot.to_string(), fix.snap_id);
        assert_eq!(
            held.contract.acceptance.as_slice(),
            [Acceptance::Check {
                name: Text::new("clippy").expect("clippy")
            }]
        );
        assert!(
            held.contract
                .invariants
                .contains(&Invariant::LeasesRespected {})
        );
        assert!(
            held.contract
                .invariants
                .contains(&Invariant::NoBuildTimeCode {})
        );
        assert_eq!(held.contract.leases.len(), 2, "test file excluded");
        assert!(held.contract.leases.contains(&FileLockLease {
            path: LeasePath::File(RepoPath::new("crates/demo/src/a.rs").expect("a.rs")),
            mode: LeaseMode::Exclusive,
        }));
        assert!(held.contract.leases.contains(&FileLockLease {
            path: LeasePath::File(RepoPath::new("crates/demo/src/shared.rs").expect("shared.rs")),
            mode: LeaseMode::Shared,
        }));

        let cas = ContextCas::open(&fix.cas_dir).expect("open cas");
        assert!(
            cas.get(&held.digest)
                .expect("read contract bytes")
                .is_some(),
            "contract bytes published to CAS"
        );
        let pinned = cas.pinned(t1).expect("read pins");
        assert!(pinned.contains(&digest_of(&held.digest)));
        assert!(pinned.contains(&digest_of(&held.contract.context.bundle)));

        assert!(
            fix.store
                .task_contract_held(t2)
                .expect("query hand-written")
                .is_none(),
            "hand-written objective without feature remains uncontracted"
        );
    }

    /// An objective the integrator cannot contract is passed over: the next
    /// open one is still assigned, and the pass is no error.
    #[test]
    fn an_uncontractable_objective_is_passed_over_for_the_next() {
        let fix = ObjectiveFixture::new("obj_skip_uncontractable", &sample_feature_registry());
        let objective = |id: u32, feature: &str| json!({"id": id, "title": feature, "prompt": "Do it.", "feature": feature});
        fix.write_objective("001.json", &objective(1, "cap-undefined"));
        fix.write_objective("002.json", &objective(2, "cap-defined"));
        let none = BTreeSet::new();
        let assigned = super::assign_next(
            &fix.store,
            Some(&fix.ws_root),
            &fix.mission_snapshot(),
            &none,
        )
        .expect("the next objective assigned");
        assert_eq!(assigned.len(), 1);
        let held = fix
            .store
            .task_contract_held(assigned[0])
            .expect("q")
            .expect("held");
        assert!(held.contract.goal.as_str().contains("cap-defined"));
    }

    /// The planned backlogs' problems: unreadable files, unknown or
    /// unverified features, features with no production file in the tree,
    /// objectives without a feature, and orders no pass meets.
    #[test]
    fn backlog_problems_name_what_the_integrator_could_not_contract() {
        let dir =
            std::env::temp_dir().join(format!("spawn-backlog-problems-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut registry = sample_feature_registry();
        let review = json!({"id": "cap-review", "title": "R", "kind": "capability",
            "summary": "r", "files": [], "verification": {"check": {"kind": "review"}}});
        registry["features"]
            .as_array_mut()
            .expect("features")
            .push(review);
        let registry: super::FeatureRegistry = serde_json::from_value(registry).expect("registry");
        assert!(
            super::backlog_problems(&dir, &registry, None).is_empty(),
            "no backlog"
        );
        let core = dir.join(super::FEATURE_BACKLOGS).join("core");
        std::fs::create_dir_all(&core).expect("core");
        std::fs::create_dir_all(dir.join(super::FEATURE_BACKLOGS).join("web")).expect("web");
        std::fs::create_dir_all(dir.join("crates/demo/src")).expect("src");
        std::fs::write(dir.join("crates/demo/src/a.rs"), "pub fn a() {}\n").expect("a.rs");
        let objectives = [
            json!({"id": 1, "title": "ok", "prompt": "p", "feature": "cap-defined"}),
            json!({"id": 2, "title": "t", "prompt": "p", "feature": "cap-undefined"}),
            json!({"id": 3, "title": "t", "prompt": "p", "feature": "cap-sibling"}),
            json!({"id": 4, "title": "t", "prompt": "p"}),
            json!({"id": 5, "title": "t", "prompt": "p", "feature": "cap-defined", "after": [6]}),
            json!({"id": 6, "title": "t", "prompt": "p", "feature": "cap-defined", "after": [5]}),
            json!({"id": 7, "title": "t", "prompt": "p", "feature": "cap-review", "owner_judged": true}),
        ];
        for objective in &objectives {
            let file = core.join(format!("{:03}.json", objective["id"]));
            std::fs::write(file, objective.to_string()).expect("objective");
        }
        std::fs::write(dir.join(super::FEATURE_BACKLOGS).join("web/1.json"), "{").expect("bad");
        let problems = super::backlog_problems(&dir, &registry, None).join("\n");
        assert!(!problems.contains("objective 1:"), "{problems}");
        assert!(!problems.contains("objective 7"), "{problems}");
        assert!(
            problems.contains("objective 2: undefined feature"),
            "{problems}"
        );
        assert!(problems.contains("objective 3: its feature has no production file"));
        assert!(
            problems.contains("objective 4: it names no feature"),
            "{problems}"
        );
        assert!(
            problems.contains("objectives 5, 6 come after each other"),
            "{problems}"
        );
        assert!(problems.contains("web/1.json"), "{problems}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn objective_with_undefined_feature_fails_closed_with_zero_tasks() {
        let fix = ObjectiveFixture::new("obj_feature_undef", &sample_feature_registry());
        fix.write_objective(
            "001.json",
            &json!({
                "id": 1,
                "title": "Undefined capability",
                "prompt": "Should fail closed.",
                "feature": "cap-undefined"
            }),
        );

        let none = BTreeSet::new();
        let err = super::assign_next(
            &fix.store,
            Some(&fix.ws_root),
            &fix.mission_snapshot(),
            &none,
        )
        .expect_err("undefined feature must fail closed");
        assert!(
            err.contains("undefined feature") && err.contains("no verification spec"),
            "{err}"
        );
        assert_eq!(
            fix.task_count(),
            0,
            "zero tasks persisted on undefined feature"
        );

        fix.write_objective(
            "001.json",
            &json!({
                "id": 1,
                "title": "Unknown capability",
                "prompt": "Should fail closed.",
                "feature": "cap-does-not-exist"
            }),
        );
        let err_missing = super::assign_next(
            &fix.store,
            Some(&fix.ws_root),
            &fix.mission_snapshot(),
            &none,
        )
        .expect_err("unknown feature must fail closed");
        assert!(err_missing.contains("unknown feature"), "{err_missing}");
        assert_eq!(
            fix.task_count(),
            0,
            "zero tasks persisted on unknown feature"
        );
    }

    #[test]
    fn objective_lease_collision_rolls_back_atomically_with_zero_tasks() {
        use spawn_core::coord::{
            Acceptance, ContextRef, FileLockLease, Invariant, LeaseMode, LeasePath, NonEmpty,
            RepoPath, Sha256, TaskContract, Text,
        };
        use spawn_postgres::Assignment;

        let fix = ObjectiveFixture::new("obj_feature_collision", &sample_feature_registry());
        let holder = fix
            .store
            .task_assign_contracted(
                &Assignment::new(
                    fix.mission_id,
                    "ephemeral",
                    "w-holder",
                    "hold a.rs",
                    "default",
                ),
                |task| {
                    Ok(TaskContract {
                        task,
                        revision: 1,
                        mission: fix.mission_id,
                        source: Text::new(fix.repo.display().to_string()).expect("source"),
                        base: super::BaseRef {
                            commit: super::CommitId::new(fix.main_oid.clone()).expect("commit"),
                            snapshot: fix.snap_id.parse().expect("snap"),
                        },
                        goal: Text::new("Hold a.rs exclusively").expect("goal"),
                        non_goals: Vec::new(),
                        leases: BTreeSet::from([FileLockLease {
                            path: LeasePath::File(
                                RepoPath::new("crates/demo/src/a.rs").expect("a.rs"),
                            ),
                            mode: LeaseMode::Exclusive,
                        }]),
                        invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
                        acceptance: NonEmpty::new(vec![Acceptance::Review {}]).expect("acc"),
                        context: ContextRef {
                            bundle: Sha256::of(b"holder-bundle"),
                            through_event: 1,
                        },
                        split_from: None,
                    })
                },
            )
            .expect("assign holder");
        assert_eq!(fix.task_count(), 1);

        fix.write_objective(
            "001.json",
            &json!({
                "id": 1,
                "title": "Colliding feature",
                "prompt": "Requests exclusive lease on a.rs.",
                "feature": "cap-defined"
            }),
        );
        let none = BTreeSet::new();
        let err = super::assign_next(
            &fix.store,
            Some(&fix.ws_root),
            &fix.mission_snapshot(),
            &none,
        )
        .expect_err("lease collision must roll back");
        assert!(
            err.contains("23P01") && err.contains(&format!("task {}", holder.task)),
            "{err}"
        );
        assert_eq!(
            fix.task_count(),
            1,
            "rolled back objective assignment leaves zero extra tasks"
        );
    }
}
