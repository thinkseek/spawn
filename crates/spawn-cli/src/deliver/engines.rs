//! The engines a delivery may run its worker on (design 7.1): what the
//! capability probe found, and the task's preset engine and model label.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::driver::DEFAULT;
use spawn_core::mission::TaskState;

use super::orders::{next_up, reassign_held};
use super::rows::TaskRow;
use super::work::Work;
use crate::dispatch::{Escalation, Facts, Why};

/// What the capability probe (`crate::serve::capabilities`) found of the
/// engines other than Claude Code: what delivery may start them on. Claude
/// Code always runs; a probe failure takes down only the engine it probed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Engines {
    /// Whether a probe has run: before it, a task on another engine waits,
    /// silently.
    pub(crate) probed: bool,
    /// Each engine besides Claude Code this host can start.
    pub(crate) ready: BTreeMap<String, EngineReady>,
    /// Each enabled engine that cannot start here, and why (not installed,
    /// its probe failed).
    pub(crate) down: BTreeMap<String, String>,
    /// Cluster-wide default engine for tasks without a preset/task override
    /// (`SPAWN_DEFAULT_ENGINE`).
    pub(crate) default_engine: Option<String>,
    /// Cluster-wide default model label paired with `default_engine`
    /// (`SPAWN_DEFAULT_MODEL_LABEL`).
    pub(crate) default_model_label: Option<String>,
}

/// One engine the probe found ready.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EngineReady {
    /// The model labels its listing names (`agy models`), or `None` when the
    /// engine provides no model-listing subcommand (`codex`, and `ccr`,
    /// whose Seed Serving labels the relay routes): then any valid model
    /// label ([`spawn_core::command::is_model_label`]) runs on it.
    pub(crate) known: Option<BTreeSet<String>>,
    /// The host's own label for it (`SPAWN_AGY_MODEL`): what a resume and
    /// a start that names none runs.
    pub(crate) default_label: Option<String>,
}

/// What a delivery may run its worker on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Runs {
    /// This engine, on this model label (none for Claude Code, and none
    /// needed to type into an engine that runs).
    On(String, Option<String>),
    /// Not known yet (no probe has run): wait, silently.
    Unknown,
    /// Not on this host, why: no command, an `engine_unavailable`.
    Unavailable(String),
}

impl Engines {
    /// Whether `engine` can run here on `label` (none: the host's label for
    /// it).
    pub(crate) fn runs(&self, engine: &str, label: Option<&str>) -> Runs {
        if engine == DEFAULT {
            return Runs::On(DEFAULT.to_string(), None);
        }
        if !self.probed {
            return Runs::Unknown;
        }
        if let Some(why) = self.down.get(engine) {
            return Runs::Unavailable(format!(
                "engine {engine} is not available on this host: {why}"
            ));
        }
        let Some(ready) = self.ready.get(engine) else {
            return Runs::Unavailable(format!(
                "engine {engine} is not enabled on this host (SPAWN_ENGINES does not name it)"
            ));
        };
        let Some(label) = label.or(ready.default_label.as_deref()) else {
            return Runs::Unavailable(format!(
                "engine {engine} has no model label: none is named for it and SPAWN_{}_MODEL is \
                 unset",
                engine.to_ascii_uppercase()
            ));
        };
        match &ready.known {
            Some(known) if !known.contains(label) => {
                return Runs::Unavailable(format!(
                    "{engine} model label {label} is not one `{engine} models` lists on this host"
                ));
            }
            None if !spawn_core::command::is_model_label(label) => {
                return Runs::Unavailable(format!(
                    "{engine} model label {label:?} is not a valid model label"
                ));
            }
            _ => {}
        }
        // Seed Serving's engine runs Seed Serving's labels only: any other
        // would reach another provider through the model relay.
        if engine == spawn_core::driver::CCR_ID && !spawn_core::driver::is_ccr_model_label(label) {
            return Runs::Unavailable(format!(
                "{engine} model label {label:?} is not a Seed Serving label ({}…)",
                spawn_core::driver::CCR_MODEL_PREFIXES.join("…, ")
            ));
        }
        Runs::On(engine.to_string(), Some(label.to_string()))
    }
}

/// The engine and model label `task` runs on: its explicit/preset
/// `engine_label` driver with its `model_label`, else the cluster default
/// (`SPAWN_DEFAULT_ENGINE` / `SPAWN_DEFAULT_MODEL_LABEL`) when configured,
/// else Claude Code with none. Claude Code takes its models from the profile.
fn task_engine<'a>(task: &'a TaskRow, engines: &'a Engines) -> (&'a str, Option<&'a str>) {
    if let Some(label) = task.preset_engine.as_deref() {
        let driver = spawn_core::grading::preset_driver(label).driver;
        if driver == DEFAULT {
            return (DEFAULT, None);
        }
        return (
            driver,
            task.preset_model_label
                .as_deref()
                .filter(|label| !label.is_empty()),
        );
    }
    if let Some(default_engine) = engines
        .default_engine
        .as_deref()
        .and_then(spawn_core::driver::driver)
        .map(spawn_core::driver::AgentDriver::id)
        .filter(|id| *id != DEFAULT)
    {
        let label = task
            .preset_model_label
            .as_deref()
            .filter(|label| !label.is_empty())
            .or_else(|| {
                engines
                    .default_model_label
                    .as_deref()
                    .filter(|label| !label.is_empty())
            });
        return (default_engine, label);
    }
    (DEFAULT, None)
}

/// The engine of the worker's latest execution, when it ran.
fn worker_engine(facts: &Facts) -> Option<&str> {
    facts
        .execution_id
        .is_some()
        .then(|| facts.engine.as_deref().unwrap_or(DEFAULT))
}

/// Whether `task`'s delivery switches its worker's engine: an ephemeral
/// worker that ran on another engine than the task's, or on the task's
/// engine (besides Claude Code) with another model label than the task's
/// preset names, so its preset is never credited with a model it did not
/// run (a resident keeps its one engine and label).
pub(super) fn switches_engine(task: &TaskRow, found: Option<&Facts>, engines: &Engines) -> bool {
    let (engine, label) = task_engine(task, engines);
    task.kind == "ephemeral"
        && found.is_some_and(|facts| {
            worker_engine(facts).is_some_and(|worker| {
                worker != engine
                    || (engine != DEFAULT
                        && label.is_some()
                        && facts.model_label.as_deref() != label)
            })
        })
}

/// What `task`'s delivery to its worker (`found`) runs on: a live worker's
/// own engine for the same engine (nothing to check, it runs), the task's
/// for a worker that never ran or switches, and for a resume the worker's
/// own engine on the label its last execution was launched on (the host's
/// when that recorded none), checked as a start's is.
pub(crate) fn delivery_runs(task: &TaskRow, found: Option<&Facts>, engines: &Engines) -> Runs {
    let (engine, label) = task_engine(task, engines);
    if switches_engine(task, found, engines) {
        return engines.runs(engine, label);
    }
    match found.and_then(|facts| worker_engine(facts).map(|worker| (facts, worker))) {
        Some((facts, worker)) if facts.live => Runs::On(worker.to_string(), None),
        Some((facts, worker)) => engines.runs(worker, facts.model_label.as_deref()),
        None => engines.runs(engine, label),
    }
}

/// One `engine_unavailable` escalation for each task whose turn it is
/// ([`next_up`]) and whose delivery would run on an engine, or a model
/// label, this host cannot run ([`delivery_runs`]): no command is made for
/// it, and it waits. A condition: it holds while the engine stays
/// unavailable, keyed by the task's delivery.
pub(super) fn engine_unavailable(work: &Work, rows: &[Facts]) -> Vec<Escalation> {
    let facts: BTreeMap<&str, &Facts> = rows
        .iter()
        .map(|facts| (facts.session_id.as_str(), facts))
        .collect();
    let next = next_up(work);
    let mut items = Vec::new();
    for task in &work.tasks {
        if !matches!(task.state, TaskState::Assigned | TaskState::Revise)
            || !next.contains(&task.id)
            || reassign_held(task, &facts)
        {
            continue;
        }
        let found = facts.get(task.session_id.as_str()).copied();
        if let Runs::Unavailable(why) = delivery_runs(task, found, &work.engines) {
            let preset = task.preset_id.as_deref().unwrap_or("none");
            items.push(Escalation {
                session_id: task.session_id.clone(),
                id: format!("engine_unavailable-{}-{}", task.id, task.revisions),
                why: Why::EngineUnavailable,
                line: format!(
                    "task #{} (preset {preset}): {why}; no start is made and the task waits \
                     (never on Claude Code instead): enable the engine, or reroute the task",
                    task.id
                ),
                since_ms: None,
            });
        }
    }
    items
}
