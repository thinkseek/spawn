#![cfg(test)]

use super::super::attempts::delivered;
use super::super::engines::{EngineReady, Engines, Runs, delivery_runs};
use super::super::news::news_items;
use super::super::rows::TaskRow;
use super::super::work::Work;
use super::{orders, sent, task, work, worker};
use crate::dispatch::{Facts, Sent, Why};
use spawn_core::command::CommandAction;
use spawn_core::event::ModelProfile;
use spawn_core::mission::TaskState;

/// A task on an agy preset, and a host whose probe found agy ready
/// with `known` listed.
fn agy_task(id: i64, kind: &str, label: &str) -> TaskRow {
    TaskRow {
        preset_id: Some("agy-flash".to_string()),
        preset_engine: Some("agy".to_string()),
        preset_model_label: Some(label.to_string()),
        ..task(id, TaskState::Assigned, kind)
    }
}

fn agy_ready(known: &[&str]) -> Engines {
    let mut engines = Engines {
        probed: true,
        ..Engines::default()
    };
    engines.ready.insert(
        "agy".to_string(),
        EngineReady {
            known: Some(known.iter().map(|label| (*label).to_string()).collect()),
            default_label: None,
        },
    );
    engines
}

fn unavailable(work: &Work, rows: &[Facts]) -> Vec<String> {
    news_items(work, rows)
        .into_iter()
        .filter(|item| item.why == Why::EngineUnavailable)
        .map(|item| item.line)
        .collect()
}

/// Design 7.1: a worker that never ran starts on its preset's engine,
/// told the preset's model label; a Claude preset (or one whose engine
/// label names no driver) starts Claude Code byte for byte as before.
#[test]
fn a_new_worker_starts_on_its_presets_engine_and_model_label() {
    let planned = Work {
        engines: agy_ready(&["gemini-3.8-flash-low"]),
        ..work(vec![agy_task(4, "ephemeral", "gemini-3.8-flash-low")])
    };
    let plan = orders(&planned, &[]);
    assert_eq!(plan.len(), 1);
    let CommandAction::Start {
        engine,
        model_label,
        ..
    } = &plan[0].action
    else {
        panic!("a start: {:?}", plan[0].action);
    };
    assert_eq!(engine, "agy");
    assert_eq!(model_label.as_deref(), Some("gemini-3.8-flash-low"));
    assert!(unavailable(&planned, &[]).is_empty());
    for label in [None, Some("claude"), Some("opencode")] {
        let mut claude = agy_task(5, "ephemeral", "opus");
        claude.preset_engine = label.map(str::to_string);
        let plan = orders(&work(vec![claude]), &[]);
        let action = serde_json::to_value(&plan[0].action).expect("serializes");
        assert_eq!(action["engine"], "claude", "{label:?}");
        assert!(action.get("model_label").is_none(), "{label:?}: {action}");
    }
    // Cluster default (`SPAWN_DEFAULT_ENGINE`) routes unflagged tasks to agy.
    let mut default_agy = agy_ready(&["gemini-3.8-flash-low"]);
    default_agy.default_engine = Some("agy".to_string());
    default_agy.default_model_label = Some("gemini-3.8-flash-low".to_string());
    let default_task = task(6, TaskState::Assigned, "ephemeral");
    let plan = orders(
        &Work {
            engines: default_agy,
            ..work(vec![default_task])
        },
        &[],
    );
    let action = serde_json::to_value(&plan[0].action).expect("serializes");
    assert_eq!(action["engine"], "agy");
    assert_eq!(action["model_label"], "gemini-3.8-flash-low");
}

/// No silent fall back: an engine this host cannot run, or a label its
/// listing does not name, makes no command, and one `engine_unavailable`
/// names the engine or the label. Before any probe the task waits
/// silently.
#[test]
fn an_unavailable_engine_or_unlisted_label_makes_no_start_and_is_escalated() {
    let task = agy_task(4, "ephemeral", "gemini-3.8-flash-low");
    let cases = [
        (Engines::default(), None),
        (
            Engines {
                probed: true,
                ..Engines::default()
            },
            Some("engine agy is not enabled"),
        ),
        (
            {
                let mut down = Engines {
                    probed: true,
                    ..Engines::default()
                };
                down.down
                    .insert("agy".to_string(), "agy --version failed".to_string());
                down
            },
            Some("engine agy is not available on this host: agy --version failed"),
        ),
        (
            agy_ready(&["gemini-3.8-pro"]),
            Some("agy model label gemini-3.8-flash-low is not one `agy models` lists"),
        ),
    ];
    for (engines, said) in cases {
        let planned = Work {
            engines,
            ..work(vec![task.clone()])
        };
        assert!(orders(&planned, &[]).is_empty(), "{said:?}: no command");
        let lines = unavailable(&planned, &[]);
        match said {
            None => assert!(lines.is_empty(), "{lines:?}"),
            Some(said) => {
                assert_eq!(lines.len(), 1, "{lines:?}");
                assert!(lines[0].contains(said), "{}", lines[0]);
                assert!(lines[0].contains("never on Claude Code"), "{}", lines[0]);
            }
        }
    }
    let item = news_items(
        &Work {
            engines: agy_ready(&[]),
            ..work(vec![task])
        },
        &[],
    )
    .into_iter()
    .find(|item| item.why == Why::EngineUnavailable)
    .expect("escalated");
    assert_eq!(item.id, "engine_unavailable-4-0");
    assert!(!Why::EngineUnavailable.is_news(), "a condition");
}

/// An ephemeral worker that ran on another engine is stopped, then
/// started afresh (never resumed) on its task's; a resident keeps the
/// engine it ran on.
#[test]
fn an_ephemeral_worker_switches_engine_by_stop_then_start_and_a_resident_keeps_its_own() {
    let engines = agy_ready(&["gemini-3.8-flash-low"]);
    let planned = Work {
        engines: engines.clone(),
        ..work(vec![agy_task(4, "ephemeral", "gemini-3.8-flash-low")])
    };
    let plan = orders(&planned, &[worker(true, true)]);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].action, CommandAction::Stop);
    assert_eq!(plan[0].key, "switch-engine-4-0");
    assert_eq!(plan[0].task, None, "a stop delivers nothing");
    let plan = orders(&planned, &[worker(false, false)]);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].key, "deliver-4-0");
    assert!(
        matches!(&plan[0].action, CommandAction::Start { engine, .. } if engine == "agy"),
        "{:?}",
        plan[0].action
    );
    // Already on agy, on its preset's label: resumed on it, with
    // SPAWN_AGY_MODEL unset (review 589, must-fix 1 (b)).
    let on_agy = Facts {
        engine: Some("agy".to_string()),
        model_label: Some("gemini-3.8-flash-low".to_string()),
        ..worker(false, false)
    };
    let plan = orders(&planned, std::slice::from_ref(&on_agy));
    assert!(
        matches!(plan[0].action, CommandAction::Resume { .. }),
        "{:?}",
        plan[0].action
    );
    assert!(unavailable(&planned, std::slice::from_ref(&on_agy)).is_empty());
    // A label the listing no longer names is no resume: escalated.
    let gone = Work {
        engines: agy_ready(&["gemini-3.8-pro"]),
        ..work(vec![agy_task(4, "ephemeral", "gemini-3.8-flash-low")])
    };
    assert!(orders(&gone, std::slice::from_ref(&on_agy)).is_empty());
    assert_eq!(unavailable(&gone, std::slice::from_ref(&on_agy)).len(), 1);
    // Ran on agy on another label (or on the host's, recorded none): an
    // ephemeral worker is stopped and started afresh on its preset's,
    // never resumed on a model its preset did not name.
    for recorded in [Some("gemini-3.8-pro"), None] {
        let other = Facts {
            engine: Some("agy".to_string()),
            model_label: recorded.map(str::to_string),
            ..worker(true, true)
        };
        let plan = orders(&planned, std::slice::from_ref(&other));
        assert_eq!(plan[0].key, "switch-engine-4-0", "{recorded:?}");
        assert_eq!(plan[0].action, CommandAction::Stop);
        let stopped = Facts {
            live: false,
            ..other
        };
        let plan = orders(&planned, &[stopped]);
        let CommandAction::Start { model_label, .. } = &plan[0].action else {
            panic!("{recorded:?}: a start, not {:?}", plan[0].action);
        };
        assert_eq!(model_label.as_deref(), Some("gemini-3.8-flash-low"));
    }
    // A resident on Claude Code keeps it: the task is typed in.
    let resident = Work {
        engines,
        ..work(vec![agy_task(4, "resident", "gemini-3.8-flash-low")])
    };
    let plan = orders(&resident, &[worker(true, true)]);
    assert!(
        matches!(plan[0].action, CommandAction::Input { .. }),
        "{:?}",
        plan[0].action
    );
    assert!(unavailable(&resident, &[worker(true, true)]).is_empty());
}

/// Review 589, must-fix 1 (a): a revision of an agy task whose preset
/// label differs from SPAWN_AGY_MODEL resumes on the preset's label
/// (the one its worker was launched on), even where the host's own
/// label is not one `agy models` lists.
#[test]
fn a_revision_of_an_agy_task_resumes_on_its_presets_label_not_the_hosts() {
    let mut engines = agy_ready(&["gemini-3.8-pro"]);
    engines.ready.get_mut("agy").expect("agy").default_label =
        Some("gemini-3.8-flash-low".to_string());
    let revise = TaskRow {
        state: TaskState::Revise,
        revisions: 1,
        ..agy_task(4, "ephemeral", "gemini-3.8-pro")
    };
    let planned = Work {
        engines,
        ..work(vec![revise])
    };
    let ran = Facts {
        engine: Some("agy".to_string()),
        model_label: Some("gemini-3.8-pro".to_string()),
        ..worker(false, false)
    };
    let plan = orders(&planned, std::slice::from_ref(&ran));
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].key, "deliver-4-1");
    assert!(
        matches!(plan[0].action, CommandAction::Resume { .. }),
        "{:?}",
        plan[0].action
    );
    assert!(unavailable(&planned, &[ran]).is_empty());
    assert_eq!(
        delivery_runs(
            &planned.tasks[0],
            Some(&Facts {
                engine: Some("agy".to_string()),
                model_label: Some("gemini-3.8-pro".to_string()),
                ..worker(false, false)
            }),
            &planned.engines
        ),
        Runs::On("agy".to_string(), Some("gemini-3.8-pro".to_string()))
    );
}

#[test]
fn a_model_switch_stops_the_worker_then_resumes_it_with_the_task() {
    let cheap = TaskRow {
        model: ModelProfile::Cheap,
        ..task(4, TaskState::Assigned, "resident")
    };
    let mut work = work(vec![cheap]);

    // Idle on the other profile: the stop, which carries no task.
    let plan = orders(&work, &[worker(true, true)]);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].action, CommandAction::Stop);
    assert_eq!(plan[0].task, None, "a stop delivers nothing");
    let mut idle = worker(true, true);
    idle.dispatched
        .push(sent(10, "switch-model-4-0", 100, None));
    assert!(delivered(&work, &[idle]).is_empty(), "still waiting");

    // The stop runs: nothing else goes to the session meanwhile.
    let stopping = Facts {
        open_command: true,
        recovered: None,
        ..worker(true, true)
    };
    assert!(orders(&work, &[stopping]).is_empty());

    // The stop finished: the resume on the task's profile delivers it.
    let stopped = worker(false, false);
    let plan = orders(&work, std::slice::from_ref(&stopped));
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].task, Some(4));
    assert_eq!(plan[0].key, "deliver-4-0");
    assert!(matches!(
        plan[0].action,
        CommandAction::Resume {
            model: Some(ModelProfile::Cheap),
            ..
        }
    ));
    // Submitted: nothing more while it runs, and the task still waits.
    let mut resuming = Facts {
        open_command: true,
        recovered: None,
        ..stopped
    };
    resuming.dispatched.push(Sent {
        finished_at_ms: None,
        succeeded: None,
        ..sent(11, "deliver-4-0", 200, None)
    });
    assert!(orders(&work, std::slice::from_ref(&resuming)).is_empty());
    assert!(delivered(&work, std::slice::from_ref(&resuming)).is_empty());
    // It succeeded: the task is delivered, by that command, once.
    let mut resumed = worker(true, false);
    resumed.dispatched.push(sent(11, "deliver-4-0", 200, None));
    assert_eq!(
        delivered(&work, std::slice::from_ref(&resumed)),
        vec![(4, 11)]
    );
    assert!(orders(&work, &[resumed]).is_empty(), "delivered once");
    work.tasks[0].state = TaskState::Delivered;
    assert!(orders(&work, &[worker(false, false)]).is_empty());
}

/// Claude Code on Seed Serving (`ccr`): it lists no models, so any model
/// label runs on it (a `model_api/…` or `ark/…` one), and a task on a ccr
/// preset starts ccr told its label.
#[test]
fn a_ccr_preset_starts_ccr_on_any_seed_serving_label() {
    const SEED: &str = "model_api/seed-serving-dev-test-20261128";
    let mut engines = Engines {
        probed: true,
        ..Engines::default()
    };
    engines.ready.insert(
        "ccr".to_string(),
        EngineReady {
            known: None,
            default_label: None,
        },
    );
    assert_eq!(
        engines.runs("ccr", Some(SEED)),
        Runs::On("ccr".to_string(), Some(SEED.to_string()))
    );
    assert_eq!(
        engines.runs("ccr", Some("ark/doubao-seed-2")),
        Runs::On("ccr".to_string(), Some("ark/doubao-seed-2".to_string()))
    );
    assert!(matches!(
        engines.runs("ccr", None),
        Runs::Unavailable(why) if why.contains("SPAWN_CCR_MODEL")
    ));
    assert!(matches!(
        engines.runs("ccr", Some("-x")),
        Runs::Unavailable(_)
    ));
    // Only Seed Serving labels: another provider's never runs on ccr.
    for label in ["claude-opus-5-5", "deepseek-flash", "model_api/"] {
        assert!(
            matches!(
                engines.runs("ccr", Some(label)),
                Runs::Unavailable(why) if why.contains("not a Seed Serving label")
            ),
            "{label}"
        );
    }

    let seed_task = TaskRow {
        preset_id: Some("seed-serving".to_string()),
        preset_engine: Some("ccr".to_string()),
        preset_model_label: Some(SEED.to_string()),
        ..task(4, TaskState::Assigned, "ephemeral")
    };
    let planned = Work {
        engines,
        ..work(vec![seed_task.clone()])
    };
    assert_eq!(
        delivery_runs(&seed_task, None, &planned.engines),
        Runs::On("ccr".to_string(), Some(SEED.to_string()))
    );
    let plan = orders(&planned, &[]);
    assert_eq!(plan.len(), 1);
    let CommandAction::Start {
        engine,
        model_label,
        ..
    } = &plan[0].action
    else {
        panic!("a start: {:?}", plan[0].action);
    };
    assert_eq!(engine, "ccr");
    assert_eq!(model_label.as_deref(), Some(SEED));
    assert!(unavailable(&planned, &[]).is_empty());

    // A host whose probe found ccr down makes no start and says why.
    let mut down = Engines {
        probed: true,
        ..Engines::default()
    };
    down.down.insert(
        "ccr".to_string(),
        "ccr runs only through the model relay, and none is configured (SPAWN_MODEL_RELAY)"
            .to_string(),
    );
    let waiting = Work {
        engines: down,
        ..work(vec![seed_task])
    };
    assert!(orders(&waiting, &[]).is_empty());
    let said = unavailable(&waiting, &[]);
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("SPAWN_MODEL_RELAY"), "{}", said[0]);
}
