//! Objective missions: backlog (`rsi/backlog/*.json` or mirror) turned into tasks,
//! slot yielding, budget overrun continuations, ordering, and feature contract derivation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::coord::{
    Acceptance, BaseRef, Canonical, ContextRef, FileLockLease, IntentSpec, Sibling, TaskContract,
    Text, WitnessOracle, leases_conflict,
};
use spawn_core::event::ModelProfile;
use spawn_core::feature_coverage::FeatureRegistry;
use spawn_core::grading::{DifficultyClassification, RoutingDecision, TaskDifficulty};
use spawn_core::id::CommitId;
use spawn_postgres::{ObjectiveAssignment, PostgresStore};

use crate::coord_cli::revision::acceptance_from_feature_check;
use crate::coord_store::cas::ContextCas;
use crate::integrate::Mission;

pub(crate) mod frontier;
pub(crate) mod gaps;
pub(crate) mod project;

const HISTORY: i64 = 6;
const PRIOR_WORK: i64 = 3;
const REPORT_CHARS: usize = 3000;
const REASON_CHARS: usize = 300;
pub(crate) const ACTIVE_MEASURE: &str = "active";
pub(crate) const FEATURE_BACKLOGS: &str = "docs/feature-map/backlog";
pub(crate) const RETIRE_USAGE: &str = "usage: spawn objective retire --mission <m> --objective <n> \
    --kind on-main|renumbered|obsolete --by <name> --reason <text>";

const STANDING_RULES: &str = "\nWork only inside this workspace. Follow the delivery footer for \
     committing your work: remote agents commit their branch and `.spawn/handoff.json` \
     (`git add -f .spawn/handoff.json`) before returning; never push, never rewrite shared \
     history, and never commit `.spawn/context/`. Do not edit `rsi/`, `scripts/rsi/`, \
     `scripts/blackbox/` or `scripts/e2e.sh`: the gate refuses any change there. \
     In Rust workspaces, a crate new in your tree must carry `[lints]` with `workspace = true` (and \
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
     For any bug fix, structural refactor, or optimization, add and keep focused unit or \
     regression tests in the crate covering the changed behavior and edge cases (remove only \
     temporary scratch scripts outside the crate test suite). \
     The gate builds your tree, runs this objective's scenario (it must fail on the \
     current main and pass on yours) and every other check (clippy, the tests, the \
     e2e, the black-box scenarios, the web build). If it rejects your work, you get \
     the task back with its output.\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Lower,
    Higher,
}
impl Direction {
    pub(crate) const fn word(self) -> &'static str {
        match self {
            Self::Lower => "lower",
            Self::Higher => "higher",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ObjectiveKind {
    OneShot,
    Recurring {
        metric: String,
        target: f64,
        dir: Direction,
    },
}

impl ObjectiveKind {
    fn parse(value: &Value, at: &str) -> Result<Self, String> {
        let named = match value.get("kind") {
            None | Some(Value::Null) => None,
            Some(k) => match k.as_str() {
                Some("one_shot" | "one-shot" | "oneshot") => Some(false),
                Some("recurring") => Some(true),
                _ => return Err(format!("{at}: `kind` is one_shot or recurring, not {k}")),
            },
        };
        let flagged = match value.get("recurring") {
            None | Some(Value::Null) => None,
            Some(f) => Some(
                f.as_bool()
                    .ok_or_else(|| format!("{at}: `recurring` is not true or false"))?,
            ),
        };
        let recurring = match (named, flagged) {
            (Some(a), Some(b)) if a != b => {
                return Err(format!("{at}: `kind` and `recurring` disagree"));
            }
            (Some(r), _) | (None, Some(r)) => r,
            (None, None) => false,
        };
        if !recurring {
            return Ok(Self::OneShot);
        }
        let (Some(metric), Some(target)) = (
            value.get("metric").and_then(Value::as_str),
            value.get("target").and_then(Value::as_f64),
        ) else {
            return Err(format!("{at} is recurring but has no metric and target"));
        };
        let dir = if value.get("direction").and_then(Value::as_str) == Some("higher") {
            Direction::Higher
        } else {
            Direction::Lower
        };
        Ok(Self::Recurring {
            metric: metric.to_string(),
            target,
            dir,
        })
    }
    pub(crate) fn metric(&self) -> Option<&str> {
        match self {
            Self::OneShot => None,
            Self::Recurring { metric, .. } => Some(metric.as_str()),
        }
    }
    pub(crate) const fn target(&self) -> Option<f64> {
        match self {
            Self::OneShot => None,
            Self::Recurring { target, .. } => Some(*target),
        }
    }
    pub(crate) const fn direction(&self) -> Option<Direction> {
        match self {
            Self::OneShot => None,
            Self::Recurring { dir, .. } => Some(*dir),
        }
    }
    pub(crate) const fn is_recurring(&self) -> bool {
        matches!(self, Self::Recurring { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AdtContract {
    pub(crate) summary: String,
    #[serde(default)]
    pub(crate) types: Vec<String>,
    #[serde(default)]
    pub(crate) invariants: Vec<String>,
}

impl AdtContract {
    fn parse(value: &Value, at: &str) -> Result<Option<Self>, String> {
        if value.is_null() {
            return Ok(None);
        }
        let mut c: Self = serde_json::from_value(value.clone())
            .map_err(|e| format!("{at}: malformed `adt_contract`: {e}"))?;
        c.summary = c.summary.trim().to_string();
        if c.summary.is_empty() {
            return Err(format!("{at}: `adt_contract.summary` is empty"));
        }
        for (name, items) in [("types", &mut c.types), ("invariants", &mut c.invariants)] {
            for s in items.iter_mut() {
                *s = s.trim().to_string();
            }
            if items.iter().any(String::is_empty) {
                return Err(format!("{at}: `adt_contract.{name}` has an empty entry"));
            }
        }
        Ok(Some(c))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Task {
    pub(crate) id: u32,
    pub(crate) title: String,
    pub(crate) prompt: String,
    pub(crate) kind: ObjectiveKind,
    pub(crate) unit: String,
    pub(crate) after: Vec<u32>,
    pub(crate) owner_judged: bool,
    pub(crate) model: Option<ModelProfile>,
    pub(crate) feature: Option<String>,
    pub(crate) files: Vec<String>,
    pub(crate) adt_contract: Option<AdtContract>,
    pub(crate) intent: Option<IntentSpec>,
}

impl Task {
    pub(crate) fn meets(&self, value: f64) -> bool {
        match &self.kind {
            ObjectiveKind::OneShot => false,
            ObjectiveKind::Recurring { target, dir, .. } => match dir {
                Direction::Lower => value <= *target,
                Direction::Higher => value >= *target,
            },
        }
    }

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
            files: Vec::new(),
            adt_contract: None,
            intent: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Metric {
    pub(crate) name: String,
    pub(crate) baseline: Option<f64>,
    pub(crate) candidate: Option<f64>,
}

pub(crate) fn metric_lines(text: &str) -> Vec<Metric> {
    let mut metrics: Vec<Metric> = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim_start_matches('|').trim().strip_prefix("METRIC ") else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let Some(name) = words.next() else {
            continue;
        };
        let mut m = Metric {
            name: name.to_string(),
            baseline: None,
            candidate: None,
        };
        for w in words {
            match w.split_once('=') {
                Some(("baseline", v)) => m.baseline = v.parse().ok(),
                Some(("candidate", v)) => m.candidate = v.parse().ok(),
                _ => {}
            }
        }
        metrics.retain(|k| k.name != m.name);
        metrics.push(m);
    }
    metrics
}

pub(crate) fn candidate_value(line: &str, name: &str) -> Option<f64> {
    metric_lines(line)
        .into_iter()
        .find(|m| m.name == name)?
        .candidate
}

pub(crate) fn load_backlog(directory: &Path) -> Result<Vec<Task>, String> {
    let mut tasks = Vec::new();
    for entry in
        std::fs::read_dir(directory).map_err(|e| format!("read {}: {e}", directory.display()))?
    {
        let path = entry
            .map_err(|e| format!("read {}: {e}", directory.display()))?
            .path();
        if path.extension().and_then(|t| t.to_str()) != Some("json") {
            continue;
        }
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        tasks.push(task_of(&text, &path.display().to_string())?);
    }
    tasks.sort_by_key(|t| t.id);
    Ok(tasks)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BacklogAt {
    Disk(PathBuf),
    Mirror { mirror: PathBuf, directory: String },
}

impl BacklogAt {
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
        let root = root.map(Path::to_path_buf).or_else(crate::config::workspace_root_dir)
            .ok_or_else(|| format!("backlog {directory} is read from the source's mirror, and no workspace root says where the mirrors are"))?;
        let mirror = crate::sources::mirror_path(&root, Some(source)).map_err(|e| e.to_string())?;
        Ok(Self::Mirror { mirror, directory })
    }

    pub(crate) fn load(&self) -> Result<Vec<Task>, String> {
        match self {
            Self::Disk(dir) => load_backlog(dir),
            Self::Mirror { mirror, directory } => {
                let mut tasks = crate::sources::main_blobs(mirror, directory, ".json")?
                    .into_iter()
                    .map(|(p, t)| task_of(&t, &format!("main:{p}")))
                    .collect::<Result<Vec<_>, _>>()?;
                tasks.sort_by_key(|t| t.id);
                Ok(tasks)
            }
        }
    }
}

pub(crate) fn tasks_from_snapshot(
    snapshot: &Value,
    backlog: &str,
) -> Option<Result<Vec<Task>, String>> {
    let dir = mirror_directory(backlog).ok()?;
    if snapshot["path"].as_str() != Some(dir.as_str()) {
        return None;
    }
    let res = snapshot["files"]
        .as_array()?
        .iter()
        .map(|f| {
            let p = f["path"].as_str().unwrap_or_default();
            let t = f["text"]
                .as_str()
                .ok_or_else(|| format!("main:{p} has no text"))?;
            task_of(t, &format!("main:{p}"))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|mut ts| {
            ts.sort_by_key(|t| t.id);
            ts
        });
    Some(res)
}

pub(crate) fn mirror_directory(backlog: &str) -> Result<String, String> {
    let t = backlog.trim_end_matches('/');
    let ok = !t.is_empty()
        && !t.starts_with('-')
        && t.split('/').all(|s| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        });
    if ok {
        Ok(t.to_string())
    } else {
        Err(format!(
            "backlog {backlog:?} is an absolute path or a directory of the source (letters, digits, `.`, `_` and `-` between slashes, no `..`)"
        ))
    }
}

fn intent_self_acceptance(spec: &IntentSpec) -> Vec<Acceptance> {
    let mut acc: Vec<Acceptance> = spec
        .witnesses
        .iter()
        .filter_map(|w| match w.oracle() {
            Some(WitnessOracle::Check { name }) => Some(Acceptance::Check { name: name.clone() }),
            Some(WitnessOracle::Test { name }) => Some(Acceptance::Test { name: name.clone() }),
            Some(WitnessOracle::Scenario { name }) => {
                Some(Acceptance::Scenario { name: name.clone() })
            }
            _ => None,
        })
        .collect();
    if acc.is_empty() {
        acc.push(Acceptance::Check {
            name: Text::new("intent").expect("static name"),
        });
    }
    acc
}

fn task_of(text: &str, at: &str) -> Result<Task, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("parse {at}: {e}"))?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let id = v
        .get("id")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| format!("{at} has no id"))?;
    let prompt = s("prompt").ok_or_else(|| format!("{at} has no prompt"))?;
    let task = Task {
        id,
        title: s("title").unwrap_or_else(|| format!("Task {id}")),
        prompt,
        kind: ObjectiveKind::parse(&v, at)?,
        unit: s("unit").unwrap_or_default(),
        owner_judged: match v.get("owner_judged") {
            None => false,
            Some(f) => f
                .as_bool()
                .ok_or_else(|| format!("{at}: `owner_judged` is not true or false"))?,
        },
        model: match v.get("model") {
            None | Some(Value::Null) => None,
            Some(raw) => {
                let model_name = raw
                    .as_str()
                    .ok_or_else(|| format!("{at}: `model` must be default or cheap"))?;
                Some(ModelProfile::parse(model_name).ok_or_else(|| {
                    format!("{at}: `model` must be default or cheap, not {model_name}")
                })?)
            }
        },
        after: match v.get("after") {
            None | Some(Value::Null) => Vec::new(),
            Some(a) => a
                .as_array()
                .and_then(|ids| {
                    ids.iter()
                        .map(|i| i.as_u64().and_then(|n| u32::try_from(n).ok()))
                        .collect()
                })
                .ok_or_else(|| format!("{at}: `after` is not a list of objective ids"))?,
        },
        feature: match v.get("feature") {
            None | Some(Value::Null) => None,
            Some(f) => Some(
                f.as_str()
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| format!("{at}: `feature` is a feature id"))?
                    .to_string(),
            ),
        },
        files: match v.get("files") {
            None | Some(Value::Null) => Vec::new(),
            Some(raw) => raw
                .as_array()
                .and_then(|items| {
                    items
                        .iter()
                        .map(|i| {
                            i.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .collect()
                })
                .ok_or_else(|| format!("{at}: `files` must be a list of non-empty paths"))?,
        },
        adt_contract: match v.get("adt_contract") {
            None | Some(Value::Null) => None,
            Some(c) => AdtContract::parse(c, at)?,
        },
        intent: match v.get("intent") {
            None | Some(Value::Null) => None,
            Some(raw) => {
                let spec: IntentSpec = serde_json::from_value(raw.clone())
                    .map_err(|e| format!("{at}: malformed `intent`: {e}"))?;
                crate::coord_cli::intent_cmd::validate_intent_spec(
                    &spec,
                    &intent_self_acceptance(&spec),
                )
                .map_err(|e| format!("{at}: {e}"))?;
                Some(spec)
            }
        },
    };
    if task.intent.is_some() && task.feature.is_none() {
        return Err(format!(
            "{at}: `intent` requires `feature` so a contract can enforce it"
        ));
    }
    Ok(task)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Landing {
    pub(crate) objective: u32,
    pub(crate) metric: Option<String>,
    pub(crate) retired: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct GateRecord {
    pub(crate) task: i64,
    pub(crate) verdict: String,
    pub(crate) reason: Option<String>,
    pub(crate) metric: Option<String>,
    pub(crate) stage_progress: Option<spawn_core::stage_progress::GateStageProgress>,
    pub(crate) progress_delta: Option<spawn_core::stage_progress::ProgressDelta>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PriorWork {
    pub(crate) task: i64,
    pub(crate) commit: Option<String>,
    pub(crate) outcome: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) report: Option<String>,
}

fn cut(text: &str, chars: usize) -> String {
    let t = text.trim();
    match t.char_indices().nth(chars) {
        Some((end, _)) => format!("{}… (cut)", &t[..end]),
        None => t.to_string(),
    }
}

pub(crate) fn landed_value(task: &Task, landings: &[Landing]) -> Option<f64> {
    let name = task.kind.metric()?;
    landings
        .iter()
        .filter(|l| l.objective == task.id)
        .find_map(|l| candidate_value(l.metric.as_deref()?, name))
}

pub(crate) fn is_open(task: &Task, landings: &[Landing]) -> bool {
    if landings.iter().any(|l| l.retired && l.objective == task.id) {
        false
    } else if task.kind.is_recurring() {
        !landed_value(task, landings).is_some_and(|v| task.meets(v))
    } else {
        !landings.iter().any(|l| l.objective == task.id)
    }
}

pub(crate) fn recurring(root: Option<&Path>, mission: &Mission, objective: u32) -> bool {
    backlog_of(mission, root)
        .and_then(Result::ok)
        .and_then(|b| b.load().ok())
        .and_then(|ts| ts.into_iter().find(|t| t.id == objective))
        .is_some_and(|t| t.kind.is_recurring())
}

/// Attach `progress_delta` to a rejection record when a prior round has stage progress.
/// Reuses the objective-history query (no new SQL).
pub(crate) fn attach_progress_delta(
    extra: &mut Value,
    store: &PostgresStore,
    mission: i64,
    objective: Option<u32>,
    current: spawn_core::stage_progress::GateStageProgress,
) {
    let Some(id) = objective.and_then(|o| i32::try_from(o).ok()) else {
        return;
    };
    let Ok(value) = store.objective_history(mission, id, HISTORY) else {
        return;
    };
    let Ok(history) = serde_json::from_value::<Vec<GateRecord>>(value) else {
        return;
    };
    if let Some(prev) = history.into_iter().find_map(|r| r.stage_progress) {
        extra["progress_delta"] = json!(current.compare(prev));
    }
}

pub(crate) fn backlog_of(
    mission: &Mission,
    root: Option<&Path>,
) -> Option<Result<BacklogAt, String>> {
    let b = mission.objectives.as_ref()?.get("backlog")?.as_str()?;
    Some(BacklogAt::of(b, mission.source.as_deref(), root))
}

fn assignable(task: &Task, landings: &[Landing]) -> bool {
    is_open(task, landings) && !task.owner_judged
}

#[cfg(test)]
pub(crate) fn next_open<'a>(backlog: &'a [Task], landings: &[Landing]) -> Option<&'a Task> {
    backlog.iter().find(|t| assignable(t, landings))
}

fn ordered(task: &Task, backlog: &[Task], landings: &[Landing]) -> bool {
    task.after.iter().all(|before| {
        backlog.iter().find(|o| o.id == *before).map_or_else(
            || landings.iter().any(|l| l.objective == *before),
            |o| !is_open(o, landings),
        )
    })
}

pub(crate) fn order_problems(backlog: &[Task]) -> Vec<String> {
    let index: BTreeMap<u32, usize> = backlog.iter().enumerate().map(|(i, t)| (t.id, i)).collect();
    let mut problems = Vec::new();
    for t in backlog {
        for b in &t.after {
            if !index.contains_key(b) {
                problems.push(format!("objective {} comes after {b}, which the backlog does not hold: it waits until {b} lands", t.id));
            }
        }
    }
    let edges: Vec<Vec<usize>> = backlog
        .iter()
        .map(|t| {
            t.after
                .iter()
                .filter_map(|id| index.get(id).copied())
                .collect()
        })
        .collect();
    let mut cycles: Vec<Vec<u32>> = components(&edges)
        .into_iter()
        .filter(|c| c.len() > 1 || edges[c[0]].contains(&c[0]))
        .map(|c| {
            let mut ids: Vec<u32> = c.iter().map(|&i| backlog[i].id).collect();
            ids.sort_unstable();
            ids
        })
        .collect();
    cycles.sort();
    for ids in cycles {
        problems.push(match ids.as_slice() {
            [id] => format!("objective {id} comes after itself: it is never assigned"),
            _ => format!(
                "objectives {} come after each other: none of them is ever assigned",
                ids.iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        });
    }
    problems
}

pub(crate) fn backlog_problems(
    tree: &Path,
    registry: &FeatureRegistry,
    gate: Option<&Path>,
) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(tree.join(FEATURE_BACKLOGS)) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|d| d.is_dir())
        .collect();
    dirs.sort();
    let mut problems = Vec::new();
    for dir in dirs {
        let at = dir.strip_prefix(tree).unwrap_or(&dir).display().to_string();
        let loaded = load_backlog(&dir);
        problems.extend(loaded.as_ref().err().cloned());
        let backlog = loaded.unwrap_or_default();
        problems.extend(
            order_problems(&backlog)
                .into_iter()
                .map(|p| format!("{at}: {p}")),
        );
        for task in backlog.iter().filter(|t| !t.owner_judged) {
            let spec = task
                .feature
                .as_deref()
                .ok_or_else(|| "it names no feature".to_string())
                .and_then(|id| derive_feature_contract_spec(id, registry, "registry", &task.files));
            let problem = match spec {
                Ok(s) => {
                    if let (Some(feature), Some(intent)) =
                        (task.feature.as_deref(), task.intent.as_ref())
                        && let Err(e) = validate_objective_intent(
                            task.id.cast_signed(),
                            feature,
                            intent,
                            &s.acceptance,
                        )
                    {
                        problems.push(format!("{at}: {e}"));
                    }
                    if s.leases
                        .iter()
                        .any(|l| tree.join(l.path.root().as_str()).is_file())
                    {
                        match gaps::problem(task, registry, gate) {
                            Some(p) => p,
                            None => continue,
                        }
                    } else {
                        "its feature has no production file in the tree".to_string()
                    }
                }
                Err(e) => e,
            };
            problems.push(format!("{at}: objective {}: {problem}", task.id));
        }
    }
    problems
}

fn components(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    const UNSEEN: usize = usize::MAX;
    let (mut order, mut low, mut on_stack) = (
        vec![UNSEEN; edges.len()],
        vec![0; edges.len()],
        vec![false; edges.len()],
    );
    let (mut stack, mut found, mut next) = (Vec::new(), Vec::new(), 0);
    for root in 0..edges.len() {
        if order[root] != UNSEEN {
            continue;
        }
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
                let mut comp = Vec::new();
                while let Some(m) = stack.pop() {
                    on_stack[m] = false;
                    comp.push(m);
                    if m == node {
                        break;
                    }
                }
                found.push(comp);
            }
        }
    }
    found
}

#[cfg(test)]
pub(crate) fn choose<'a>(
    backlog: &'a [Task],
    landings: &[Landing],
    in_flight: &BTreeSet<u32>,
    attempts: &BTreeMap<u32, Attempts>,
    held: &BTreeSet<u32>,
    free: usize,
) -> Vec<&'a Task> {
    choose_prioritized(
        backlog,
        landings,
        in_flight,
        attempts,
        held,
        &std::collections::HashMap::new(),
        free,
    )
}

/// Optional A3 priority context (feature scores, queue wait times, and effort estimates).
#[derive(Default)]
pub(crate) struct PriorityContext<'a> {
    pub(crate) scores: Option<&'a std::collections::HashMap<String, u32>>,
    pub(crate) wait_ms: Option<&'a std::collections::HashMap<u32, i64>>,
    pub(crate) est_effort_min: Option<&'a std::collections::HashMap<u32, u32>>,
}

pub(crate) fn choose_prioritized<'a>(
    backlog: &'a [Task],
    landings: &[Landing],
    in_flight: &BTreeSet<u32>,
    attempts: &BTreeMap<u32, Attempts>,
    held: &BTreeSet<u32>,
    priority_scores: &std::collections::HashMap<String, u32>,
    free: usize,
) -> Vec<&'a Task> {
    let ctx = PriorityContext {
        scores: Some(priority_scores),
        ..PriorityContext::default()
    };
    choose_prioritized_a3(backlog, landings, in_flight, attempts, held, &ctx, free)
}

fn dag_depth_of(
    id: u32,
    succs: &BTreeMap<u32, Vec<u32>>,
    memo: &mut BTreeMap<u32, u32>,
    visiting: &mut BTreeSet<u32>,
) -> u32 {
    if let Some(&d) = memo.get(&id) {
        return d;
    }
    if !visiting.insert(id) {
        return 1;
    }
    let child_max = succs
        .get(&id)
        .into_iter()
        .flatten()
        .map(|&k| dag_depth_of(k, succs, memo, visiting))
        .max()
        .unwrap_or(0);
    visiting.remove(&id);
    let d = child_max.saturating_add(1);
    memo.insert(id, d);
    d
}

fn dag_critical_depths(backlog: &[Task], landings: &[Landing]) -> BTreeMap<u32, u32> {
    let unlanded: BTreeSet<u32> = backlog
        .iter()
        .filter(|t| is_open(t, landings))
        .map(|t| t.id)
        .collect();
    let mut succs: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for t in backlog {
        if !unlanded.contains(&t.id) {
            continue;
        }
        for &dep in &t.after {
            if unlanded.contains(&dep) {
                succs.entry(dep).or_default().push(t.id);
            }
        }
    }
    let mut memo = BTreeMap::new();
    let mut visiting = BTreeSet::new();
    for &id in &unlanded {
        dag_depth_of(id, &succs, &mut memo, &mut visiting);
    }
    memo
}

fn task_lease_keys(task: &Task) -> impl Iterator<Item = &str> {
    task.files
        .iter()
        .map(String::as_str)
        .chain(task.feature.as_deref())
}

fn lease_contention_map(
    backlog: &[Task],
    open: &[&Task],
    in_flight: &BTreeSet<u32>,
) -> BTreeMap<u32, usize> {
    let mut busy: BTreeMap<&str, usize> = BTreeMap::new();
    for t in backlog {
        if in_flight.contains(&t.id) {
            for k in task_lease_keys(t) {
                *busy.entry(k).or_default() += 1;
            }
        }
    }
    let mut peer: BTreeMap<&str, usize> = BTreeMap::new();
    for t in open {
        for k in task_lease_keys(t) {
            *peer.entry(k).or_default() += 1;
        }
    }
    open.iter()
        .map(|t| {
            let score = task_lease_keys(t)
                .map(|k| {
                    busy.get(k).copied().unwrap_or(0)
                        + peer.get(k).copied().unwrap_or(0).saturating_sub(1)
                })
                .sum();
            (t.id, score)
        })
        .collect()
}

pub(crate) fn choose_prioritized_a3<'a>(
    backlog: &'a [Task],
    landings: &[Landing],
    in_flight: &BTreeSet<u32>,
    attempts: &BTreeMap<u32, Attempts>,
    held: &BTreeSet<u32>,
    ctx: &PriorityContext<'_>,
    free: usize,
) -> Vec<&'a Task> {
    let mut open: Vec<&Task> = backlog
        .iter()
        .filter(|t| {
            assignable(t, landings)
                && !in_flight.contains(&t.id)
                && !held.contains(&t.id)
                && ordered(t, backlog, landings)
        })
        .collect();
    // Evolved zero-oracle DAG + lease-contention tie-breaking: preserves fairness
    // `(yields, failures)` and aged priority bands, then unlocks deeper downstream
    // chains first and prefers lower lease contention on ties.
    let depths = dag_critical_depths(backlog, landings);
    let contention = lease_contention_map(backlog, &open, in_flight);
    open.sort_by_key(|t| {
        let a = attempts.get(&t.id);
        let score = t
            .feature
            .as_deref()
            .and_then(|f| ctx.scores.and_then(|m| m.get(f).copied()))
            .unwrap_or(0);
        let wait_ms = ctx.wait_ms.and_then(|m| m.get(&t.id).copied()).unwrap_or(0);
        let effort = ctx
            .est_effort_min
            .and_then(|m| m.get(&t.id).copied())
            .unwrap_or(1);
        let (aged_rank, inv_wsjf) =
            spawn_core::feature_priority::wsjf_priority_key(score, wait_ms, effort);
        let depth = depths.get(&t.id).copied().unwrap_or(1);
        let lease_pressure = contention.get(&t.id).copied().unwrap_or(0);
        (
            a.map_or(0, |x| x.yields),
            a.map_or(0, |x| x.failures.len()),
            aged_rank,
            std::cmp::Reverse(depth),
            inv_wsjf,
            lease_pressure,
            t.id,
        )
    });
    open.truncate(free);
    open
}

fn prioritized_mission_candidates<'a>(
    (mission, root): (&Mission, Option<&Path>),
    objectives: &'a [Task],
    (landings, in_flight, att, held): (
        &[Landing],
        &BTreeSet<u32>,
        &BTreeMap<u32, Attempts>,
        &BTreeSet<u32>,
    ),
    outcomes: &[Outcome],
) -> Vec<&'a Task> {
    let scores = priority_score_map(mission.source.as_deref(), root);
    let waits = mission
        .now_ms
        .map(|now| objective_wait_ms(outcomes, now))
        .unwrap_or_default();
    let ctx = PriorityContext {
        scores: Some(&scores),
        wait_ms: Some(&waits),
        est_effort_min: None,
    };
    choose_prioritized_a3(objectives, landings, in_flight, att, held, &ctx, usize::MAX)
}

/// Compute per-objective queue wait duration (`ms`) since the latest recorded outcome.
pub(crate) fn objective_wait_ms(
    outcomes: &[Outcome],
    now_ms: i64,
) -> std::collections::HashMap<u32, i64> {
    let mut latest: std::collections::HashMap<u32, i64> = std::collections::HashMap::new();
    for o in outcomes {
        if let Some(at) = o.at_ms {
            latest
                .entry(o.objective)
                .and_modify(|prev| *prev = (*prev).max(at))
                .or_insert(at);
        }
    }
    latest
        .into_iter()
        .map(|(obj, at)| (obj, now_ms.saturating_sub(at).max(0)))
        .collect()
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Outcome {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) objective: u32,
    pub(crate) task: i64,
    pub(crate) at_ms: Option<i64>,
    pub(crate) continues: Option<i64>,
    pub(crate) chain: Option<bool>,
    pub(crate) branch: Option<String>,
    pub(crate) commit: Option<String>,
    pub(crate) diff: Option<String>,
    pub(crate) tool_calls: Option<i64>,
    pub(crate) budget: Option<Value>,
    pub(crate) reason: Option<String>,
    pub(crate) verdict: Option<String>,
    pub(crate) measure: Option<String>,
    pub(crate) yielded: Option<bool>,
}

impl Outcome {
    fn failure(&self) -> Option<&str> {
        match (self.kind.as_str(), self.verdict.as_deref()) {
            ("task.aborted", _) if self.measure.as_deref() == Some(ACTIVE_MEASURE) => {
                Some("aborted over budget")
            }
            ("task.gated", Some(v @ ("rejected" | "incompatible"))) => Some(v),
            _ => None,
        }
    }
    fn is_yield(&self) -> bool {
        self.kind == "task.cancelled" || (self.kind == "task.aborted" && self.yielded == Some(true))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Overrun {
    pub(crate) task: i64,
    pub(crate) continues: Option<i64>,
    pub(crate) chain: bool,
    pub(crate) reason: String,
    pub(crate) tool_calls: i64,
    pub(crate) branch: String,
    pub(crate) commit: Option<String>,
    pub(crate) diff: Option<String>,
    pub(crate) budget: Option<Value>,
    pub(crate) at_ms: i64,
}

pub(crate) fn overruns(outcomes: &[Outcome]) -> BTreeMap<u32, Overrun> {
    outcomes
        .iter()
        .filter(|o| o.kind == "task.over_budget")
        .map(|o| {
            (
                o.objective,
                Overrun {
                    task: o.task,
                    continues: o.continues,
                    chain: o.chain == Some(true),
                    reason: o.reason.clone().unwrap_or_default(),
                    tool_calls: o.tool_calls.unwrap_or_default(),
                    branch: o.branch.clone().unwrap_or_default(),
                    commit: o.commit.clone(),
                    diff: o.diff.clone(),
                    budget: o.budget.clone(),
                    at_ms: o.at_ms.unwrap_or_default(),
                },
            )
        })
        .collect()
}

pub(crate) fn holds(overrun: &Overrun, configured_ms: Option<i64>) -> bool {
    overrun.chain && configured_ms.is_none_or(|at| at <= overrun.at_ms)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Attempts {
    pub(crate) yields: u32,
    pub(crate) failures: Vec<String>,
}

pub(crate) fn attempts(outcomes: &[Outcome]) -> BTreeMap<u32, Attempts> {
    let mut map: BTreeMap<u32, Attempts> = BTreeMap::new();
    for o in outcomes {
        let e = map.entry(o.objective).or_default();
        if o.is_yield() {
            e.yields += 1;
            e.failures.clear();
        } else if o.kind == "task.gated" && o.verdict.as_deref() == Some("accepted") {
            e.failures.clear();
        } else if let Some(f) = o.failure() {
            e.failures.push(f.to_string());
        }
    }
    map
}

pub(crate) fn attempt_limit(text: Option<&str>) -> usize {
    text.and_then(|t| t.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(3)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Yield {
    pub(crate) task: i64,
    pub(crate) objective: u32,
    pub(crate) failures: Vec<String>,
    pub(crate) rejections: Option<u32>,
    pub(crate) gate_missing: Option<String>,
}

impl Yield {
    pub(crate) fn reason(&self) -> String {
        if let Some(script) = &self.gate_missing {
            return gaps::reason(self.objective, self.task, script);
        }
        if let Some(rej) = self.rejections {
            return format!(
                "{rej} gate rejections in a row, all objective {}'s tasks: task #{} yields its slot to the next objective instead of halting the mission, its work set aside",
                self.objective, self.task
            );
        }
        format!(
            "objective {} had {} failed attempts since its last turn ({}); task #{} yields its slot to the next objective, its work set aside",
            self.objective,
            self.failures.len(),
            self.failures.join(", "),
            self.task
        )
    }
}

pub(crate) fn yields(
    mission: &Mission,
    attempts: &BTreeMap<u32, Attempts>,
    limit: usize,
    settled: &BTreeSet<i64>,
) -> Vec<Yield> {
    mission
        .tasks
        .iter()
        .filter(|t| gaps::worked(t, settled))
        .filter_map(|t| {
            let obj = t.objective?;
            let failures = attempts
                .get(&obj)
                .map(|a| a.failures.clone())
                .unwrap_or_default();
            let rejections = (mission.gate_rejection_objective == Some(obj)
                && mission.gate_rejections >= crate::integrate::HALT_AFTER)
                .then_some(mission.gate_rejections);
            (failures.len() >= limit || rejections.is_some()).then_some(Yield {
                task: t.id,
                objective: obj,
                failures,
                rejections,
                gate_missing: None,
            })
        })
        .collect()
}

pub(crate) fn workers(objectives: &Value) -> usize {
    objectives
        .get("workers")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(1)
        .max(1)
}

pub(crate) fn continuation_note(over: &Overrun) -> String {
    let mut note = format!(
        "\nYour task continues task #{} of this objective, which went over its budget: {}. It made {} tool calls. Its work is safe on branch {}",
        over.task,
        cut(&over.reason, REASON_CHARS),
        over.tool_calls,
        over.branch
    );
    match (
        &over.commit,
        over.diff.as_deref().filter(|d| !d.trim().is_empty()),
    ) {
        (Some(c), Some(d)) => {
            let _ = writeln!(
                note,
                ", at commit {c}; against main it holds:\n{}\nThat work is in your workspace: continue it, do not redo it.",
                d.trim_end()
            );
        }
        (Some(c), None) => {
            let _ = writeln!(
                note,
                ", at commit {c}.\nThat work is in your workspace: continue it, do not redo it."
            );
        }
        (None, _) => {
            let _ = writeln!(
                note,
                ", but its push failed: the log says so, and your workspace may not hold all of it. The report of the task it continues says what it did."
            );
        }
    }
    if let Some(b) = &over.budget {
        let _ = writeln!(
            note,
            "Your budget is the mission's ({b}); it may be raised once, for this task only, to at most twice that, by the owner's `spawn mission configure`."
        );
    }
    note
}

/// Exact worker-facing Verification Policy sentence for a classified policy.
pub(crate) fn verification_policy_line(
    policy: spawn_core::stage_progress::AbPolicy,
) -> &'static str {
    use spawn_core::stage_progress::AbPolicy::{DirectVerify, MetaAbLocked, PairedAbRequired};
    match policy {
        DirectVerify {} => {
            "Verification policy: direct_verify (deterministic tests/contracts; no A/B benchmark required)."
        }
        PairedAbRequired { .. } => {
            "Verification policy: paired_ab_required (must provide paired Base A vs Candidate B evidence: >=1.05x improved or >=0.95x neutral plateau)."
        }
        MetaAbLocked { .. } => {
            "Verification policy: meta_ab_locked (frozen calibration 100% recall/precision + Meta-A/B and semi-auto PR only (never self-merge); never edit calibration fixtures)."
        }
    }
}

fn verification_policy_note(task: &Task) -> String {
    let policy = spawn_core::stage_progress::classify_objective_policy(
        task.kind.is_recurring(),
        &task.title,
    );
    format!(
        "{}\nVerification: run the repo's own targeted tests for the files you changed first; when `spawn-gate` + `gate.toml` (or `spawn`) are available in the sandbox, run `spawn-gate verify --manifest gate.toml --profile pr --git-base origin/main` and `spawn context preflight --repo-root .`.\n",
        verification_policy_line(policy)
    )
}

pub(crate) fn brief(
    task: &Task,
    current: Option<f64>,
    prior: &[PriorWork],
    history: &[GateRecord],
    continues: Option<&Overrun>,
) -> String {
    let mut out = format!("Objective {}: {}\n\n{}\n", task.id, task.title, task.prompt);
    if let Some(c) = &task.adt_contract {
        let _ = writeln!(out, "\nADT contract: {}", c.summary);
        for (hdr, list) in [("Types", &c.types), ("Invariants", &c.invariants)] {
            if !list.is_empty() {
                let _ = writeln!(out, "{hdr}:");
                for item in list {
                    let _ = writeln!(out, "- {item}");
                }
            }
        }
    }
    if let Some(intent) = &task.intent {
        let _ = writeln!(
            out,
            "\n{}",
            spawn_core::coord::render_worker_intent_brief(intent, 400)
        );
    }
    out.push_str(STANDING_RULES);
    out.push_str(&verification_policy_note(task));
    if let ObjectiveKind::Recurring {
        metric,
        target,
        dir,
    } = &task.kind
    {
        let _ = write!(
            out,
            "\nObjective metric: `{metric}` ({} is better).",
            dir.word()
        );
        if let Some(v) = current {
            let _ = write!(out, " Current landed value: {v} {}.", task.unit);
        }
        let _ = writeln!(out, " Target: {target} {}.", task.unit);
    }
    if let Some(over) = continues {
        out.push_str(&continuation_note(over));
    }
    if !prior.is_empty() {
        out.push_str("\nEarlier tasks on this objective ended without landing, newest first. Their reports below say what each did and found: use them, and do not redo what they established. When your workspace starts from one's work, your first prompt says so.\n");
        for w in prior {
            let _ = write!(
                out,
                "- task {}: {}",
                w.task,
                w.outcome.as_deref().unwrap_or("cancelled")
            );
            if let Some(r) = &w.reason {
                let _ = write!(out, " ({})", cut(r, REASON_CHARS));
            }
            match &w.commit {
                Some(c) => {
                    let _ = writeln!(out, "; its last checkpoint {c}");
                }
                None => out.push_str("; it recorded no checkpoint\n"),
            }
            if let Some(rep) = w.report.as_deref().filter(|t| !t.trim().is_empty()) {
                let _ = writeln!(
                    out,
                    "  Its report:\n  > {}",
                    cut(rep, REPORT_CHARS).replace('\n', "\n  > ")
                );
            }
        }
    }
    push_gate_history(&mut out, history);
    out
}

/// Newest-first gate verdict history with stage gradient + repeated-stall stop-loss.
fn push_gate_history(out: &mut String, history: &[GateRecord]) {
    if history.is_empty() {
        return;
    }
    out.push_str("\nEarlier gate verdicts on this objective, newest first:\n");
    for v in history {
        let verdict = if v.verdict == "incompatible" {
            "incompatible (passed the gate alone, failed only merged with main; not a rejection)"
        } else {
            &v.verdict
        };
        let r = v
            .reason
            .as_deref()
            .map_or(String::new(), |x| format!("; {x}"));
        let m = v
            .metric
            .as_deref()
            .map_or(String::new(), |x| format!("; {x}"));
        let g = match (&v.stage_progress, v.progress_delta) {
            (Some(sp), Some(d)) => format!(
                " [stage={}, failed={}, delta={}]",
                sp.reached.as_wire(),
                sp.failed_checks,
                d.as_wire()
            ),
            (Some(sp), None) => format!(
                " [stage={}, failed={}]",
                sp.reached.as_wire(),
                sp.failed_checks
            ),
            (None, Some(d)) => format!(" [delta={}]", d.as_wire()),
            (None, None) => String::new(),
        };
        let _ = writeln!(out, "- task {}: {verdict}{r}{m}{g}", v.task);
    }
    let stalled = |d: Option<spawn_core::stage_progress::ProgressDelta>| {
        matches!(
            d,
            Some(
                spawn_core::stage_progress::ProgressDelta::Stalled {}
                    | spawn_core::stage_progress::ProgressDelta::Regressed {}
            )
        )
    };
    if history.len() >= 2 && history.iter().take(2).all(|v| stalled(v.progress_delta)) {
        let _ = writeln!(
            out,
            "Stop-loss: Previous attempts stalled/regressed — change strategy instead of repeating the same edit."
        );
    }
}

fn apply_yields(
    store: &PostgresStore,
    mission: &Mission,
    slots: Vec<Yield>,
    limit: usize,
    att: &mut BTreeMap<u32, Attempts>,
) -> Result<BTreeSet<i64>, String> {
    let mut yielded = BTreeSet::new();
    for slot in slots {
        let Some(task) = mission.tasks.iter().find(|t| t.id == slot.task) else {
            continue;
        };
        crate::integrate::stop_worker(store, task, "integrate-yield")?;
        let reason = slot.reason();
        crate::integrate::record(
            store,
            &json!({
                "type": "task.cancelled", "id": slot.task, "yielded": true, "objective": slot.objective,
                "failures": slot.failures.len(), "limit": limit, "rejections": slot.rejections,
                "gate_missing": slot.gate_missing, "reason": reason,
            }),
        )?;
        println!("integrate: mission {}: {reason}", mission.id);
        yielded.insert(slot.task);
        let e = att.entry(slot.objective).or_default();
        e.yields += 1;
        e.failures.clear();
    }
    Ok(yielded)
}

fn objective_from_brief(brief: &str) -> Option<u32> {
    const KEY: &str = "Objective";
    let first = brief.lines().find(|l| !l.trim().is_empty())?.trim();
    first.match_indices(KEY).find_map(|(idx, _)| {
        if idx > 0
            && !first[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace() || c == '#')
        {
            return None;
        }
        let after = &first[idx + KEY.len()..];
        if !after.chars().next().is_some_and(char::is_whitespace) {
            return None;
        }
        let rest = after.trim_start();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !rest[digits.len()..]
            .chars()
            .next()
            .is_none_or(|c| c == ':' || c == '-' || c == '—' || c.is_whitespace())
        {
            return None;
        }
        digits.parse().ok().filter(|id| *id > 0)
    })
}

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
            .map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("objective outcomes: {e}"))?;
    let (mut att, overs) = (attempts(&outcomes), overruns(&outcomes));
    let limit = attempt_limit(crate::config::env_value("SPAWN_OBJECTIVE_ATTEMPTS").as_deref());
    let backlog = backlog_of(mission, root)
        .ok_or_else(|| "objectives have no backlog".to_string())
        .and_then(|at| at?.load());
    let gaps = gaps::of(mission, root, backlog.as_deref().unwrap_or_default());
    let slots = gaps::yields(
        mission,
        &gaps,
        settled,
        yields(mission, &att, limit, settled),
    );
    let yielded = apply_yields(store, mission, slots, limit, &mut att)?;
    let flying: Vec<_> = mission
        .tasks
        .iter()
        .filter(|t| !yielded.contains(&t.id))
        .collect();
    let free = workers(config).saturating_sub(flying.len());
    if free == 0 {
        return Ok(Vec::new());
    }
    let objectives = backlog?;
    let landings: Vec<Landing> = serde_json::from_value(
        store
            .objective_landings(mission.id)
            .map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("objective landings: {e}"))?;
    let in_flight: BTreeSet<u32> = flying
        .iter()
        .filter_map(|t| t.objective.or_else(|| objective_from_brief(&t.brief)))
        .collect();
    let mut held: BTreeSet<u32> = overs
        .iter()
        .filter(|(_, o)| holds(o, mission.configured_ms))
        .map(|(&id, _)| id)
        .collect();
    if !held.is_empty() {
        println!(
            "integrate: mission {}: objectives {:?} held after a second overrun, until the mission is configured again",
            mission.id,
            held.iter().collect::<Vec<_>>()
        );
    }
    gaps::hold(mission, &gaps, &objectives, &landings, &mut held);
    let candidates = prioritized_mission_candidates(
        (mission, root),
        &objectives,
        (&landings, &in_flight, &att, &held),
        &outcomes,
    );
    let default_model = config
        .get("model")
        .and_then(Value::as_str)
        .and_then(ModelProfile::parse);
    let lease_prefilter = MissionLeasePrefilter::for_mission(store, root, mission.id, &objectives);
    assign_mission_candidates(
        store,
        root,
        mission,
        candidates,
        &landings,
        &overs,
        (free, default_model, lease_prefilter),
    )
}

fn assign_mission_candidates(
    store: &PostgresStore,
    root: Option<&Path>,
    mission: &Mission,
    candidates: Vec<&Task>,
    landings: &[Landing],
    overs: &BTreeMap<u32, Overrun>,
    budget: (usize, Option<ModelProfile>, Option<MissionLeasePrefilter>),
) -> Result<Vec<i64>, String> {
    let (free, default_model, mut lease_prefilter) = budget;
    let (mut assigned, mut first) = (Vec::new(), None);
    for task in candidates {
        if assigned.len() == free {
            break;
        }
        let wanted = match lease_prefilter.as_ref().map(|pf| pf.check(task)) {
            Some(LeasePrecheck::Conflicts) => continue,
            Some(LeasePrecheck::Clear(leases)) => Some(leases),
            Some(LeasePrecheck::Unchecked) | None => None,
        };
        match assign(
            store,
            root,
            mission,
            task,
            landings,
            overs.get(&task.id),
            task.model.or(default_model),
        ) {
            Ok(AssignOutcome::Assigned { task }) => {
                assigned.push(task);
                if let (Some(pf), Some(leases)) = (lease_prefilter.as_mut(), wanted) {
                    pf.record_assigned(task, leases);
                }
            }
            Ok(AssignOutcome::DeferredLeaseConflict { .. }) => {}
            Err(e) => {
                eprintln!(
                    "integrate: mission {} objective {}: {e}",
                    mission.id, task.id
                );
                first.get_or_insert(e);
            }
        }
    }
    match first {
        Some(e) if assigned.is_empty() => Err(e),
        _ => Ok(assigned),
    }
}

struct ObjectiveContractParams<'a> {
    store: &'a PostgresStore,
    root: Option<&'a Path>,
    feature_id: Option<&'a str>,
    extra_files: &'a [String],
    intent: Option<&'a IntentSpec>,
    assignment: ObjectiveAssignment<'a>,
}

pub(crate) fn load_feature_registry_bytes(
    source: &str,
    root: Option<&Path>,
) -> Result<(Vec<u8>, String), String> {
    let rel = crate::feature_inventory::DEFAULT_REGISTRY_REL;
    let read_file = |p: &Path| {
        std::fs::read(p)
            .map(|b| (b, p.display().to_string()))
            .map_err(|e| format!("read feature registry {}: {e}", p.display()))
    };
    let src = Path::new(source);
    let direct = src.join(rel);
    if direct.is_file() {
        return read_file(&direct);
    }
    if src.is_dir()
        && let Ok(Some(t)) = crate::sources::main_blob(src, rel)
    {
        return Ok((t.into_bytes(), format!("{source}:{rel}")));
    }
    if let Some(ws) = root
        .map(Path::to_path_buf)
        .or_else(crate::config::workspace_root_dir)
        && let Ok(mirror) = crate::sources::mirror_path(&ws, Some(source))
        && mirror.is_dir()
        && let Ok(Some(t)) = crate::sources::main_blob(&mirror, rel)
    {
        return Ok((t.into_bytes(), format!("{}:{rel}", mirror.display())));
    }
    if let Some(p) = crate::config::feature_registry_override() {
        return read_file(&p);
    }
    if let Some(r) = crate::config::feature_root_override() {
        return read_file(&r.join(rel));
    }
    Err(format!("cannot locate {rel} for source {source}"))
}

type ChurnCache = std::sync::Mutex<
    std::collections::HashMap<(PathBuf, String, u32), spawn_core::feature_priority::GitChurn>,
>;

pub(crate) fn git_churn_snapshot(repo: &Path, days: u32) -> spawn_core::feature_priority::GitChurn {
    let Ok(out) = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "log",
            &format!("--since={days} days ago"),
            "--name-only",
            "--pretty=format:COMMIT:%H",
        ])
        .output()
    else {
        return spawn_core::feature_priority::GitChurn::default();
    };
    if !out.status.success() {
        return spawn_core::feature_priority::GitChurn::default();
    }
    spawn_core::feature_priority::GitChurn::from_git_log_output(&String::from_utf8_lossy(
        &out.stdout,
    ))
}

pub(crate) fn cached_git_churn(
    repo: &Path,
    head: Option<&str>,
    days: u32,
) -> spawn_core::feature_priority::GitChurn {
    static CACHE: std::sync::OnceLock<ChurnCache> = std::sync::OnceLock::new();
    let key = (repo.to_path_buf(), head.unwrap_or("HEAD").to_string(), days);
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(hit) = guard.get(&key)
    {
        return hit.clone();
    }
    let computed = git_churn_snapshot(repo, days);
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 32 {
            guard.clear();
        }
        guard.insert(key, computed.clone());
    }
    computed
}

pub(crate) fn priority_scores_for_source(
    source: Option<&str>,
    root: Option<&Path>,
) -> std::collections::HashMap<String, spawn_core::feature_priority::CapabilityPriority> {
    let Some(src) = source.filter(|s| !s.is_empty()) else {
        return std::collections::HashMap::new();
    };
    let Ok((bytes, _)) = load_feature_registry_bytes(src, root) else {
        return std::collections::HashMap::new();
    };
    let Ok(registry) = serde_json::from_slice::<Value>(&bytes) else {
        return std::collections::HashMap::new();
    };
    let git_repo = Path::new(src)
        .is_dir()
        .then(|| PathBuf::from(src))
        .or_else(|| {
            root.map(Path::to_path_buf)
                .or_else(crate::config::workspace_root_dir)
                .and_then(|ws| crate::sources::mirror_path(&ws, Some(src)).ok())
                .filter(|m| m.is_dir())
        });
    let churn = git_repo
        .as_deref()
        .map_or_else(spawn_core::feature_priority::GitChurn::default, |r| {
            cached_git_churn(r, None, 30)
        });
    spawn_core::feature_priority::compute_priority(
        &registry,
        &churn,
        &spawn_core::feature_priority::LiveSignals::default(),
    )
    .capabilities
    .into_iter()
    .map(|c| (c.id.clone(), c))
    .collect()
}

pub(crate) fn priority_score_map(
    source: Option<&str>,
    root: Option<&Path>,
) -> std::collections::HashMap<String, u32> {
    priority_scores_for_source(source, root)
        .into_iter()
        .map(|(k, v)| (k, v.priority_score))
        .collect()
}

fn derive_feature_contract_spec(
    feature_id: &str,
    registry: &FeatureRegistry,
    source_label: &str,
    extra_files: &[String],
) -> Result<crate::coord_cli::revision::DerivedFeatureSpec, String> {
    crate::coord_cli::revision::derive_objective_feature_contract_spec(
        feature_id,
        registry,
        source_label,
        extra_files,
    )
}

pub(crate) fn resolve_objective_base(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    source: &str,
) -> Result<BaseRef, String> {
    let (_, main) = crate::sources::source_head(source)?;
    let snap = crate::sources::hydrate_source_main_snapshot(store, cas_dir, source, &main)?
        .ok_or_else(|| format!("{source}'s main {main} has no D6 snapshot: register its snapshot before assigning a contracted feature objective"))?;
    Ok(BaseRef {
        commit: CommitId::new(main).map_err(|e| e.to_string())?,
        snapshot: snap.id.parse().map_err(|e| format!("{e}"))?,
    })
}

fn resolve_objective_cas(root: Option<&Path>) -> Result<Option<ContextCas>, String> {
    let try_open = |p: &Path| {
        p.join(spawn_cas::CAS_MARKER)
            .is_file()
            .then(|| ContextCas::open(p))
            .transpose()
    };
    if let Some(ws) = root
        && let Some(c) = try_open(&ws.join(".d6/cas"))?
    {
        return Ok(Some(c));
    }
    let d6 = crate::config::D6RuntimeConfig::from_env()?;
    if let Some(dir) = d6.cas_dir.as_deref()
        && let Some(c) = try_open(dir)?
    {
        return Ok(Some(c));
    }
    if root.is_none()
        && let Some(ws) = crate::config::workspace_root_dir()
    {
        return try_open(&d6.effective_cas_dir(&ws));
    }
    Ok(None)
}

/// Result of one objective assignment attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssignOutcome {
    /// The objective became task `task`.
    Assigned { task: i64 },
    /// A lease already held by a sibling task overlaps the wanted leases; skip
    /// this candidate without touching Postgres.
    DeferredLeaseConflict { sibling_task: i64 },
}

/// Return the task holding the first folded sibling lease conflicting with any
/// of `leases`, or `None` when every wanted lease is compatible.
pub(crate) fn conflicting_sibling_lease(
    leases: &[FileLockLease],
    siblings: &BTreeSet<Sibling>,
) -> Option<i64> {
    for lease in leases {
        if let Some(sibling) = siblings
            .iter()
            .find(|sibling| leases_conflict(lease, &sibling.lease))
        {
            return Some(sibling.task);
        }
    }
    None
}

enum LeasePrecheck {
    Conflicts,
    Clear(Vec<FileLockLease>),
    Unchecked,
}

/// Snapshot of active sibling leases and the mission's feature registry used
/// to skip lease-conflicted backlog candidates before routing or bundle folds.
pub(crate) struct MissionLeasePrefilter {
    registry: FeatureRegistry,
    label: String,
    siblings: BTreeSet<Sibling>,
}

impl MissionLeasePrefilter {
    fn for_mission(
        store: &PostgresStore,
        root: Option<&Path>,
        mission_id: i64,
        objectives: &[Task],
    ) -> Option<Self> {
        if !objectives.iter().any(|t| t.feature.is_some()) {
            return None;
        }
        let src = store.mission_source(mission_id).ok().flatten()?;
        let (bytes, label) = load_feature_registry_bytes(&src, root).ok()?;
        let registry: FeatureRegistry = serde_json::from_slice(&bytes).ok()?;
        let siblings = store.mission_sibling_leases(mission_id).ok()?;
        Some(Self {
            registry,
            label,
            siblings,
        })
    }

    fn check(&self, task: &Task) -> LeasePrecheck {
        match self.wanted_leases(task) {
            Some(leases) if self.conflicts(&leases) => LeasePrecheck::Conflicts,
            Some(leases) => LeasePrecheck::Clear(leases),
            None => LeasePrecheck::Unchecked,
        }
    }

    pub(crate) fn wanted_leases(&self, task: &Task) -> Option<Vec<FileLockLease>> {
        let fid = task.feature.as_deref()?;
        let spec =
            derive_feature_contract_spec(fid, &self.registry, &self.label, &task.files).ok()?;
        Some(spec.leases.iter().cloned().collect())
    }

    pub(crate) fn conflicts(&self, wanted: &[FileLockLease]) -> bool {
        conflicting_sibling_lease(wanted, &self.siblings).is_some()
    }

    pub(crate) fn record_assigned(&mut self, task_id: i64, wanted: Vec<FileLockLease>) {
        for lease in wanted {
            self.siblings.insert(Sibling {
                task: task_id,
                lease,
            });
        }
    }
}

fn validate_objective_intent(
    objective: i32,
    feature_id: &str,
    intent: &IntentSpec,
    acceptance: &[Acceptance],
) -> Result<(), String> {
    crate::coord_cli::intent_cmd::validate_intent_spec(intent, acceptance)
        .map_err(|e| format!("objective {objective} feature `{feature_id}`: {e}"))
}

fn assign_contracted_objective(
    p: &ObjectiveContractParams<'_>,
    feature_id: &str,
) -> Result<AssignOutcome, String> {
    let src_str = p
        .store
        .mission_source(p.assignment.mission)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!(
                "mission {} has no source: cannot derive contract for feature `{feature_id}`",
                p.assignment.mission
            )
        })?;
    let source = Text::<200>::new(src_str.clone()).map_err(|e| {
        format!(
            "mission {}'s source cannot be a contract's ({e})",
            p.assignment.mission
        )
    })?;
    let (bytes, label) = load_feature_registry_bytes(&src_str, p.root)?;
    let registry: FeatureRegistry = serde_json::from_slice(&bytes)
        .map_err(|e| format!("parse feature registry {label}: {e}"))?;
    let spec = derive_feature_contract_spec(feature_id, &registry, &label, p.extra_files)?;
    if let Some(intent) = p.intent {
        validate_objective_intent(p.assignment.objective, feature_id, intent, &spec.acceptance)?;
    }
    let cas = resolve_objective_cas(p.root)?;
    let base = resolve_objective_base(p.store, cas.as_ref().map(ContextCas::root), &src_str)?;
    let folded = crate::coord_store::bundle::fold(
        p.store,
        p.assignment.mission,
        0,
        spec.invariants.clone(),
    )?;
    let wanted_leases: Vec<FileLockLease> = spec.leases.iter().cloned().collect();
    if let Some(sibling_task) = conflicting_sibling_lease(&wanted_leases, &folded.bundle.siblings) {
        return Ok(AssignOutcome::DeferredLeaseConflict { sibling_task });
    }
    if folded.omitted.any() {
        eprintln!(
            "context: mission {}'s bundle names {} fact(s), {} sibling lease(s) and {} decision(s); {} (at most {} facts, and the record cap)",
            p.assignment.mission,
            folded.facts.len(),
            folded.bundle.siblings.len(),
            folded.bundle.decisions.len(),
            folded.omitted.line(),
            crate::coord_store::bundle::MAX_BUNDLE_FACTS
        );
    }
    let context = ContextRef {
        bundle: folded.bundle.digest().map_err(|e| e.to_string())?,
        through_event: folded.bundle.through_event,
    };
    let build = |task: i64| TaskContract {
        task,
        revision: 1,
        mission: p.assignment.mission,
        source: source.clone(),
        base: base.clone(),
        goal: spec.goal.clone(),
        non_goals: Vec::new(),
        leases: spec.leases.clone(),
        invariants: spec.invariants.clone(),
        acceptance: spec.acceptance.clone(),
        context: context.clone(),
        split_from: None,
        intent: p.intent.cloned(),
    };
    spawn_postgres::credential_free("contract", &build(1)).map_err(|e| e.to_string())?;
    let kept = match &cas {
        Some(c) => crate::coord_store::bundle::keep(c, &folded)?,
        None => Vec::new(),
    };
    let contracted = p
        .store
        .objective_assign_contracted(&p.assignment, |t| Ok(build(t)))
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains(" collide with those task ") {
                format!("no task assigned: lease conflict (23P01): {msg}")
            } else {
                msg
            }
        })?;
    if let Some(cas) = cas
        && let Err(e) = cas.put(&contracted.contract).and_then(|d| {
            let mut pin = kept;
            pin.push(d);
            cas.pin_task(contracted.task, &pin)
        })
    {
        eprintln!(
            "integrate: mission {} objective {} task {}: context store publish warning ({e})",
            p.assignment.mission, p.assignment.objective, contracted.task
        );
    }
    Ok(AssignOutcome::Assigned {
        task: contracted.task,
    })
}

type ObjectiveRoute = (
    RoutingDecision,
    Option<DifficultyClassification>,
    Option<crate::grading::semantic_classifier::AxisClassification>,
);

fn log_assignment(
    mission_id: i64,
    task_id: u32,
    assigned: i64,
    route: Option<&ObjectiveRoute>,
    explicit_model: Option<ModelProfile>,
    continues: Option<&Overrun>,
) {
    if let Some((dec, cls, _)) = route {
        let role = spawn_core::grading::tier_role(Some(dec.preset_grade)).unwrap_or("-");
        let suffix = match (cls, continues) {
            (None, Some(o)) => format!(
                ", the grading of task #{} carried (routed at {})",
                o.task, dec.routed_difficulty
            ),
            _ if dec.reprobe => ", a re-probe".to_string(),
            _ => String::new(),
        };
        println!(
            "integrate: mission {mission_id} objective {task_id} -> task {assigned}: agent grading routed it to preset {} ({role}) at {} ({}){suffix}",
            dec.preset_id,
            dec.difficulty,
            dec.model_profile.as_str()
        );
        for note in crate::missions::route_notes(&format!("task {assigned}"), dec, cls.as_ref()) {
            eprintln!("integrate: agent grading: {note}");
        }
    } else if let Some(p) = explicit_model {
        println!(
            "integrate: mission {mission_id} objective {task_id} -> task {assigned}: explicit --model {} override bypassed agent grading",
            p.as_str()
        );
    }
    match continues {
        Some(o) => println!(
            "integrate: mission {mission_id} objective {task_id} -> task {assigned}, continuing task #{} on {} at {}",
            o.task,
            o.branch,
            o.commit.as_deref().unwrap_or("no commit (the push failed)")
        ),
        None => println!("integrate: mission {mission_id} objective {task_id} -> task {assigned}"),
    }
}

fn assign(
    store: &PostgresStore,
    root: Option<&Path>,
    mission: &Mission,
    task: &Task,
    landings: &[Landing],
    continues: Option<&Overrun>,
    explicit_model: Option<ModelProfile>,
) -> Result<AssignOutcome, String> {
    crate::admission::admit_automation_assignment(
        store,
        mission.id,
        mission.source.as_deref(),
        spawn_core::driver::DEFAULT,
        explicit_model.map(ModelProfile::as_str),
    )?;
    let id = i32::try_from(task.id).map_err(|_| format!("objective {} is too large", task.id))?;
    let history: Vec<GateRecord> = serde_json::from_value(
        store
            .objective_history(mission.id, id, HISTORY)
            .map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("objective history: {e}"))?;
    let prior: Vec<PriorWork> = serde_json::from_value(
        store
            .objective_prior_work(mission.id, id, PRIOR_WORK)
            .map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("objective prior work: {e}"))?;
    let scen_path = Path::new(&mission.gate).join(format!("{:03}.sh", task.id));
    let scenario = scen_path.is_file().then(|| scen_path.display().to_string());
    let text = brief(
        task,
        landed_value(task, landings),
        &prior,
        &history,
        continues,
    );
    let mission_preset = mission
        .objectives
        .as_ref()
        .and_then(|c| c.get("preset"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (route, fallback) =
        resolve_assignment_route(store, task, continues, explicit_model, mission_preset);
    let (model, difficulty, preset, classification) = match &route {
        Some((dec, cls, axis)) => (
            dec.model_profile.as_str(),
            i32::from(dec.difficulty.rank()),
            Some(dec.preset_id.as_str()),
            cls.as_ref()
                .map(|c| crate::grading::classification_record_with_axis(c, dec, axis.as_ref())),
        ),
        None => (
            fallback,
            i32::from(TaskDifficulty::default().rank()),
            None,
            None,
        ),
    };
    let params = ObjectiveContractParams {
        store,
        root,
        feature_id: task.feature.as_deref(),
        extra_files: &task.files,
        intent: task.intent.as_ref(),
        assignment: ObjectiveAssignment {
            mission: mission.id,
            objective: id,
            scenario: scenario.as_deref(),
            brief: &text,
            continues: continues.map(|o| o.task),
            model,
            difficulty,
            preset,
            classification: classification.as_ref(),
        },
    };
    let outcome = if let Some(fid) = params.feature_id {
        assign_contracted_objective(&params, fid)?
    } else if params.intent.is_some() {
        return Err(format!(
            "objective {} has an intent but no feature contract",
            task.id
        ));
    } else {
        let task_id = store
            .objective_assign_as(&params.assignment)
            .map_err(|e| e.to_string())?;
        AssignOutcome::Assigned { task: task_id }
    };
    if let AssignOutcome::Assigned { task: assigned } = outcome {
        log_assignment(
            mission.id,
            task.id,
            assigned,
            route.as_ref(),
            explicit_model,
            continues,
        );
    }
    Ok(outcome)
}

fn resolve_assignment_route(
    store: &PostgresStore,
    task: &Task,
    continues: Option<&Overrun>,
    explicit_model: Option<ModelProfile>,
    mission_preset: Option<&str>,
) -> (Option<ObjectiveRoute>, &'static str) {
    let fresh = || {
        if let Some(p) = explicit_model {
            (None, p.as_str())
        } else {
            let pinned = mission_preset.and_then(|id| pinned_preset_route(store, task, id));
            (
                pinned
                    .or_else(|| grading_route(store, task).map(|(d, c, a)| (d, Some(c), Some(a)))),
                "default",
            )
        }
    };
    let Some(over) = continues else {
        return fresh();
    };
    match crate::missions::continuation_route(store, over.task) {
        Ok(None) => fresh(),
        Ok(Some(Ok(dec))) if explicit_model.is_none() => (Some((dec, None, None)), "default"),
        Ok(Some(Ok(_))) => (None, explicit_model.map_or("default", ModelProfile::as_str)),
        Ok(Some(Err(e))) => {
            eprintln!(
                "integrate: objective {}: agent grading: the continuation of task {} keeps no preset ({e}): assigned on the default model profile, as without the catalog",
                task.id, over.task
            );
            (None, explicit_model.map_or("default", ModelProfile::as_str))
        }
        Err(e) => {
            eprintln!(
                "integrate: objective {}: agent grading not used for the continuation of task {} ({e}): assigned on the default model profile, as without the catalog",
                task.id, over.task
            );
            (None, explicit_model.map_or("default", ModelProfile::as_str))
        }
    }
}

fn pinned_preset_route(
    store: &PostgresStore,
    task: &Task,
    preset_id: &str,
) -> Option<ObjectiveRoute> {
    let now_ms = crate::grading::now_ms();
    let raw_catalog = match store.grading_catalog() {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "integrate: objective {}: mission preset {preset_id} could not read grading catalog ({e}); falling back to grading catalog",
                task.id
            );
            return None;
        }
    };
    let nodes = store.nodes_v1().unwrap_or_default();
    let catalog =
        crate::grading::resource_routing::filter_catalog_by_live_nodes(raw_catalog, &nodes, now_ms);
    let Some(preset) = catalog.iter().find(|p| p.preset_id == preset_id) else {
        println!(
            "integrate: objective {}: mission preset {preset_id} unavailable on live nodes or unknown in grading catalog; falling back to grading catalog",
            task.id
        );
        return None;
    };
    if !preset.state.is_routable() {
        println!(
            "integrate: objective {}: mission preset {preset_id} is {} (not routable); falling back to grading catalog",
            task.id, preset.state
        );
        return None;
    }
    if preset.is_cooling_at(now_ms) {
        println!(
            "integrate: objective {}: mission preset {preset_id} is cooling; falling back to grading catalog",
            task.id
        );
        return None;
    }
    let text = grading_text(task);
    let axis = crate::grading::semantic_classifier::classify_for_dispatch(&text);
    let mut classified = spawn_core::grading::classify_difficulty(&text);
    classified.difficulty = axis.difficulty;
    let grade = preset
        .routing_grade()
        .unwrap_or(spawn_core::grading::SkillGrade::L2);
    let decision = RoutingDecision {
        preset_id: preset.preset_id.clone(),
        model_profile: preset.model_profile,
        engine_label: (!preset.engine_label.is_empty()).then(|| preset.engine_label.clone()),
        model_label: (!preset.model_label.is_empty()).then(|| preset.model_label.clone()),
        difficulty: classified.difficulty,
        routed_difficulty: classified.difficulty,
        required_grade: classified.difficulty.required_grade(),
        preset_grade: grade,
        cost_rank: preset.cost_rank,
        explicit: true,
        execution_profile: preset.execution_profile.clone(),
        reprobe: false,
    };
    Some((decision, Some(classified), Some(axis)))
}

pub(crate) fn grading_text(task: &Task) -> String {
    format!("{}\n\n{}", task.title, task.prompt)
}

fn grading_route(
    store: &PostgresStore,
    task: &Task,
) -> Option<(
    RoutingDecision,
    DifficultyClassification,
    crate::grading::semantic_classifier::AxisClassification,
)> {
    match crate::missions::route_unflagged(store, &grading_text(task), "the default model profile")
    {
        Ok(crate::missions::CatalogRoute::Routed(d, c, a)) => Some((d, c, a)),
        Ok(crate::missions::CatalogRoute::Unrouted { fallback }) => {
            if let Some(why) = fallback {
                println!("integrate: objective {}: agent grading: {why}", task.id);
            }
            None
        }
        Err(e) => {
            eprintln!(
                "integrate: objective {}: agent grading not used ({e}): assigned on the default model profile, as without the catalog",
                task.id
            );
            None
        }
    }
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    match rest.first().map(String::as_str) {
        Some("retire") => {}
        Some(o) => return Err(format!("unknown objective command {o}\n{RETIRE_USAGE}")),
        None => return Err(RETIRE_USAGE.to_string()),
    }
    let record = retire_record(&crate::Flags::parse(&rest[1..])?)?;
    let event = crate::open_store()?
        .objective_retire(&record)
        .map_err(|e| e.to_string())?;
    let answer = json!({
        "event": event,
        "objective": crate::verify::name(record["id"].as_i64().unwrap_or_default(), record["objective"].as_i64().unwrap_or_default()),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).unwrap_or_else(|_| "{}".to_string())
    );
    Ok(0)
}

fn retire_record(flags: &crate::Flags) -> Result<Value, String> {
    if let Some(o) = flags
        .names()
        .find(|f| !["mission", "objective", "kind", "by", "reason"].contains(f))
    {
        return Err(format!("unknown flag --{o}\n{RETIRE_USAGE}"));
    }
    let req = |f: &str| {
        flags
            .get(f)
            .ok_or_else(|| format!("--{f} is required\n{RETIRE_USAGE}"))
    };
    let num = |f: &str, max: i64| -> Result<i64, String> {
        let t = req(f)?;
        t.parse::<i64>()
            .ok()
            .filter(|n| (1..=max).contains(n) && t.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| format!("--{f} is a whole number from 1, not '{t}'"))
    };
    Ok(json!({
        "type": "objective.retired", "id": num("mission", i64::MAX)?, "objective": num("objective", i64::from(i32::MAX))?,
        "kind": req("kind")?, "by": req("by")?, "reason": req("reason")?,
    }))
}

#[cfg(test)]
pub(crate) type TestMission = Mission;
#[cfg(test)]
pub(crate) fn test_sample_feature_registry() -> Value {
    tests::sample_feature_registry()
}
#[cfg(test)]
#[path = "objectives_tests.rs"]
mod tests;
