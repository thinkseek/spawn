#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use super::agy_rig::{
    AGY_HOME, FakeView, agy_config, agy_idle, agy_natives, agy_reading, agy_transcript,
    submit_agy_start, submit_agy_start_on,
};
use super::hosts::Witnessed;
use super::rig::{command_outcome, drive_work};
use super::{Bridge, EngineViewPolicy, rfc3339_ms};
use crate::command::{CommandAction, Outcome, Submission};
use crate::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
};
use crate::memory::MemoryStore;
use crate::port::CommandQueue;
use crate::time::{ManualClock, Timestamp};

/// A prompt line of agy's full transcript written at `created_at`.
fn agy_user_line_at(text: &str, created_at: &str) -> String {
    format!(
        "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":{},\"content\":{}}}\n",
        serde_json::to_string(created_at).expect("json"),
        serde_json::to_string(&format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>")).expect("json")
    )
}

/// The store's clock at 2026-11-26T10:00:00Z, so a transcript's
/// `created_at` can be older than an execution's start.
fn d1_clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(Timestamp(
        rfc3339_ms("2026-11-26T10:00:00Z").expect("time"),
    )))
}

fn d1_bridge(clock: &Arc<ManualClock>, store: &Arc<MemoryStore>, host: &Arc<Witnessed>) -> Bridge {
    Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        agy_config(Some("gemini-3.8-flash-low")),
    )
    .with_clock(clock.clone())
}

fn d1_polls(clock: &ManualClock, bridge: &mut Bridge) {
    for _ in 0..4 {
        clock.advance(Duration::from_secs(3));
        bridge.poll().expect("poll");
    }
}

fn submit_agy_start_in(store: &Arc<MemoryStore>, session: &str) -> CommandId {
    let id = store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: AgentId::new("agent_agy").expect("agent"),
                session_id: SessionId::new(session).expect("session"),
                idempotency_key: IdempotencyKey::new(format!("start-{session}")).expect("key"),
                action: CommandAction::Start {
                    engine: "agy".to_string(),
                    prompt: "hello".to_string(),
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter: None,
                    model_label: None,
                },
            },
        )
        .expect("submit");
    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(id)),
        &agy_idle(),
    );
    id
}

/// D1 (O55 C3): a conversation in agy's shared brain from another store
/// or an older run may quote this execution's `[spawn message #N]`
/// (only a store-local id). Its prompt, older than the execution's
/// `execution.started`, never binds: not by the Bridge that started it,
/// nor after a restart (which has no list of what was there before the
/// start). A conversation whose prompt was written since does.
#[test]
fn agy_stale_brain_conversation_with_a_colliding_marker_never_binds() {
    let clock = d1_clock();
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let id = submit_agy_start(&store, "hello");
    let mut bridge = d1_bridge(&clock, &store, &host);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    let brain = format!("{AGY_HOME}/brain");
    let stale = "cccccccc-0000-4000-8000-000000000001";
    store.append_file(
        &agy_transcript(stale),
        &agy_user_line_at(
            &crate::message::marked("old", id, true),
            "2026-11-26T09:00:00Z",
        ),
    );
    // Just past the skew tolerance, with an offset.
    let skewed = "cccccccc-0000-4000-8000-000000000002";
    store.append_file(
        &agy_transcript(skewed),
        &agy_user_line_at(
            &crate::message::marked("old", id, true),
            "2026-11-26T11:59:54.999+02:00",
        ),
    );
    // No time at all: fails closed.
    let timeless = "cccccccc-0000-4000-8000-000000000003";
    store.append_file(
        &agy_transcript(timeless),
        &format!(
            "{{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":{}}}\n",
            serde_json::to_string(&crate::message::marked("old", id, true)).expect("json")
        ),
    );
    host.set_dirs(&brain, &[stale, skewed, timeless]);
    d1_polls(&clock, &mut bridge);
    assert!(
        agy_natives(&store).is_empty(),
        "a stale conversation binds nothing"
    );

    // Restarted: what was there before the start is not known, and the
    // stale conversation still binds nothing.
    let mut bridge = d1_bridge(&clock, &store, &host);
    bridge.recover().expect("recover");
    d1_polls(&clock, &mut bridge);
    assert!(agy_natives(&store).is_empty(), "nor after a restart");

    // Written since the start (within the skew, in another offset).
    let fresh = "cccccccc-0000-4000-8000-000000000004";
    store.append_file(
        &agy_transcript(fresh),
        &agy_user_line_at(
            &crate::message::marked("hello", id, true),
            "2026-11-26T04:59:57-05:00",
        ),
    );
    host.set_dirs(&brain, &[stale, skewed, timeless, fresh]);
    d1_polls(&clock, &mut bridge);
    assert_eq!(
        agy_natives(&store),
        vec![(
            "agy".to_string(),
            fresh.to_string(),
            Some(agy_transcript(fresh))
        )]
    );
}

/// D1: a conversation that was below agy's brain before a fresh start
/// launched the engine is none of this execution's: the scan never binds
/// it, even with this execution's marker in a prompt written since.
#[test]
fn agy_brain_conversation_there_before_the_start_never_binds() {
    let clock = d1_clock();
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let brain = format!("{AGY_HOME}/brain");
    let before = "dddddddd-0000-4000-8000-000000000001";
    host.set_dirs(&brain, &[before]);
    let id = submit_agy_start(&store, "hello");
    let mut bridge = d1_bridge(&clock, &store, &host);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    store.append_file(
        &agy_transcript(before),
        &agy_user_line_at(
            &crate::message::marked("hello", id, true),
            "2026-11-26T10:00:10Z",
        ),
    );
    d1_polls(&clock, &mut bridge);
    assert!(
        agy_natives(&store).is_empty(),
        "a conversation there before the start binds nothing"
    );
    let ours = "dddddddd-0000-4000-8000-000000000002";
    store.append_file(
        &agy_transcript(ours),
        &agy_user_line_at(
            &crate::message::marked("hello", id, true),
            "2026-11-26T10:00:20Z",
        ),
    );
    host.set_dirs(&brain, &[ours, before]);
    d1_polls(&clock, &mut bridge);
    assert_eq!(
        agy_natives(&store),
        vec![(
            "agy".to_string(),
            ours.to_string(),
            Some(agy_transcript(ours))
        )]
    );
}

/// D1: a native session one session of the store is bound to is never
/// bound by another, though its transcript quotes the other's marker
/// (command ids collide across stores) and the host reports it for the
/// other's pane.
#[test]
fn agy_native_session_bound_by_another_session_never_binds_again() {
    let clock = d1_clock();
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let brain = format!("{AGY_HOME}/brain");
    let first = submit_agy_start_in(&store, "session_agy_a");
    let mut bridge = d1_bridge(&clock, &store, &host);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, first).is_some()
    });
    assert_eq!(command_outcome(&store, first), Some(Outcome::Succeeded));
    let taken = "eeeeeeee-0000-4000-8000-000000000001";
    store.append_file(
        &agy_transcript(taken),
        &agy_user_line_at(
            &crate::message::marked("hello", first, true),
            "2026-11-26T10:00:05Z",
        ),
    );
    host.set_dirs(&brain, &[taken]);
    d1_polls(&clock, &mut bridge);
    assert_eq!(agy_natives(&store).len(), 1, "the first session binds");

    // The second session starts with nothing listed before its start.
    host.set_dirs(&brain, &[]);
    let second = submit_agy_start_in(&store, "session_agy_b");
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, second).is_some()
    });
    assert_eq!(command_outcome(&store, second), Some(Outcome::Succeeded));
    store.append_file(
        &agy_transcript(taken),
        &agy_user_line_at(
            &crate::message::marked("hello", second, true),
            "2026-11-26T10:01:00Z",
        ),
    );
    host.set_dirs(&brain, &[taken]);
    let mut reported = agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 2);
    reported.session = Some(taken.to_string());
    host.set(reported);
    d1_polls(&clock, &mut bridge);
    // And after a restart.
    let mut bridge = d1_bridge(&clock, &store, &host);
    bridge.recover().expect("recover");
    d1_polls(&clock, &mut bridge);
    let natives: Vec<String> = agy_natives(&store)
        .into_iter()
        .map(|(_, native, _)| native)
        .collect();
    assert_eq!(natives, vec![taken.to_string()], "bound once only");

    let ours = "eeeeeeee-0000-4000-8000-000000000002";
    store.append_file(
        &agy_transcript(ours),
        &agy_user_line_at(
            &crate::message::marked("hello", second, true),
            "2026-11-26T10:01:10Z",
        ),
    );
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 3));
    host.set_dirs(&brain, &[ours, taken]);
    d1_polls(&clock, &mut bridge);
    let natives: Vec<String> = agy_natives(&store)
        .into_iter()
        .map(|(_, native, _)| native)
        .collect();
    assert_eq!(natives, vec![taken.to_string(), ours.to_string()]);
}

#[test]
fn agy_canonical_workspace_passes_worker_id_exit_file_and_trusted_workspace() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let id = submit_agy_start_on(&store, "hello", Some("gemini-3.8-pro"));
    let view = Arc::new(FakeView {
        canonical_workspace: Some(std::path::PathBuf::from("/workspace")),
        ..FakeView::default()
    });
    let mut config = agy_config(None);
    config.engine_view = EngineViewPolicy::Required(Ok(view.clone()));
    let mut bridge =
        Bridge::new(store.clone(), store.clone(), store.clone(), host, config).with_clock(clock);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));
    let launch = store.launches().pop().expect("launched");
    assert_ne!(launch.cwd, "/workspace", "host pane cwd stays physical");
    assert_eq!(
        launch.arguments[..4],
        ["--unshare-pid", "--chdir", "/workspace", "--"]
    );
    let settings = launch.arguments.last().expect("settings json");
    assert!(
        settings.contains("\"/workspace\""),
        "agy trustedWorkspaces must trust canonical /workspace: {settings}"
    );
    assert!(
        !settings.contains(&launch.cwd),
        "agy trustedWorkspaces should use canonical target, not host cwd: {settings}"
    );
    let extras = view.extras.lock().expect("extras").clone();
    assert_eq!(extras.len(), 1);
    assert_eq!(extras[0].0.as_deref(), Some("agent_agy"));
    let exit = extras[0].1.as_deref().expect("exit_file");
    assert!(
        exit.starts_with(&format!("{}/.spawn/exit-", launch.cwd)),
        "{exit}"
    );
}

fn d1_bridge_with_engine(
    clock: &Arc<ManualClock>,
    store: &Arc<MemoryStore>,
    host: &Arc<Witnessed>,
    data_dir: Option<&str>,
    isolate_brain: bool,
) -> Bridge {
    let mut config = agy_config(Some("gemini-3.8-flash-low"));
    config.engines[0].1.data_dir = data_dir.map(str::to_string);
    config.engines[0].1.isolate_brain = isolate_brain;
    Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        config,
    )
    .with_clock(clock.clone())
}

fn submit_agy_start_for(store: &Arc<MemoryStore>, agent: &str, session: &str) -> CommandId {
    let id = store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: AgentId::new(agent).expect("agent"),
                session_id: SessionId::new(session).expect("session"),
                idempotency_key: IdempotencyKey::new(format!("start-{agent}-{session}"))
                    .expect("key"),
                action: CommandAction::Start {
                    engine: "agy".to_string(),
                    prompt: "hello".to_string(),
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter: None,
                    model_label: None,
                },
            },
        )
        .expect("submit");
    store.set_pane(
        &TerminalName::for_execution(&ExecutionId::for_command(id)),
        &agy_idle(),
    );
    id
}

#[test]
fn agy_isolated_worker_brain_binds_only_worker_dir_and_preserves_d1_guards() {
    let clock = d1_clock();
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let first = submit_agy_start_for(&store, "agent_w1", "session_w1");
    let second = submit_agy_start_for(&store, "agent_w2", "session_w2");
    let mut bridge = d1_bridge_with_engine(&clock, &store, &host, Some("/data01/agy"), true);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, first).is_some() && command_outcome(&store, second).is_some()
    });
    assert_eq!(command_outcome(&store, first), Some(Outcome::Succeeded));
    assert_eq!(command_outcome(&store, second), Some(Outcome::Succeeded));

    let shared_noise = "11111111-0000-4000-8000-000000000001";
    store.append_file(
        &format!("/data01/agy/brain/{shared_noise}/.system_generated/logs/transcript_full.jsonl"),
        &agy_user_line_at(
            &crate::message::marked("hello", first, true),
            "2026-11-26T10:00:05Z",
        ),
    );
    host.set_dirs("/data01/agy/brain", &[shared_noise]);
    store.append_file(
        &agy_transcript(shared_noise),
        &agy_user_line_at(
            &crate::message::marked("hello", first, true),
            "2026-11-26T10:00:05Z",
        ),
    );
    host.set_dirs(&format!("{AGY_HOME}/brain"), &[shared_noise]);

    // Isolated w1 scans only `/data01/agy/workers/agent_w1/home/brain`.
    d1_polls(&clock, &mut bridge);
    assert!(
        agy_natives(&store).is_empty(),
        "must ignore legacy home and shared brain/ when isolate_brain=true"
    );

    let w1_conv = "22222222-0000-4000-8000-000000000001";
    let w2_conv = "33333333-0000-4000-8000-000000000002";
    let w1_brain = "/data01/agy/workers/agent_w1/home/brain";
    let w2_brain = "/data01/agy/workers/agent_w2/home/brain";
    store.append_file(
        &format!("{w1_brain}/{w1_conv}/.system_generated/logs/transcript_full.jsonl"),
        &agy_user_line_at(
            &crate::message::marked("hello", first, true),
            "2026-11-26T10:00:10Z",
        ),
    );
    host.set_dirs(w1_brain, &[w1_conv]);
    d1_polls(&clock, &mut bridge);
    assert_eq!(
        agy_natives(&store),
        vec![(
            "agy".to_string(),
            w1_conv.to_string(),
            Some(format!(
                "{w1_brain}/{w1_conv}/.system_generated/logs/transcript_full.jsonl"
            )),
        )]
    );

    // Even if the same `w1_conv` ID appears inside w2's brain dir with
    // `second`'s marker, D1 refuses double-binding and binds w2's own `w2_conv`.
    store.append_file(
        &format!("{w2_brain}/{w1_conv}/.system_generated/logs/transcript_full.jsonl"),
        &agy_user_line_at(
            &crate::message::marked("hello", second, true),
            "2026-11-26T10:00:20Z",
        ),
    );
    store.append_file(
        &format!("{w2_brain}/{w2_conv}/.system_generated/logs/transcript_full.jsonl"),
        &agy_user_line_at(
            &crate::message::marked("hello", second, true),
            "2026-11-26T10:00:25Z",
        ),
    );
    host.set_dirs(w2_brain, &[w1_conv, w2_conv]);
    d1_polls(&clock, &mut bridge);
    let natives = agy_natives(&store);
    assert_eq!(natives.len(), 2, "{natives:?}");
    assert!(
        natives.iter().any(|(engine, native, path)| {
            engine == "agy"
                && native == w2_conv
                && path.as_deref()
                    == Some(
                        format!(
                            "{w2_brain}/{w2_conv}/.system_generated/logs/transcript_full.jsonl"
                        )
                        .as_str(),
                    )
        }),
        "{natives:?}"
    );
}

#[test]
fn agy_shared_data_dir_brain_falls_back_to_list_dirs_scan() {
    let clock = d1_clock();
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let shared_brain = "/data01/agy/brain";
    let old_conv = "44444444-0000-4000-8000-000000000001";
    host.set_dirs(shared_brain, &[old_conv]);
    let cmd = submit_agy_start_for(&store, "agent_shared", "session_shared");
    let mut bridge = d1_bridge_with_engine(&clock, &store, &host, Some("/data01/agy"), false);
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, cmd).is_some()
    });
    assert_eq!(command_outcome(&store, cmd), Some(Outcome::Succeeded));

    let fresh_conv = "55555555-0000-4000-8000-000000000002";
    store.append_file(
        &format!("{shared_brain}/{fresh_conv}/.system_generated/logs/transcript_full.jsonl"),
        &agy_user_line_at(
            &crate::message::marked("hello", cmd, true),
            "2026-11-26T10:00:05Z",
        ),
    );
    host.set_dirs(shared_brain, &[fresh_conv, old_conv]);
    d1_polls(&clock, &mut bridge);
    assert_eq!(
        agy_natives(&store),
        vec![(
            "agy".to_string(),
            fresh_conv.to_string(),
            Some(format!(
                "{shared_brain}/{fresh_conv}/.system_generated/logs/transcript_full.jsonl"
            )),
        )]
    );
}
