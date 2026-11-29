#![cfg(test)]
//! Antigravity (agy) fixtures: its config, its readings, its filesystem
//! view and its transcripts.

use std::sync::Arc;

use super::{BridgeConfig, EngineViewPolicy};
use crate::command::{CommandAction, Submission};
use crate::event::{EventKind, GlobalPosition};
use crate::id::{
    AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
};
use crate::memory::MemoryStore;
use crate::port::{CommandQueue, EventLog, ViewedLaunch};

pub(super) const AGY_RULE: &str = "──────────────────────────────";

pub(super) fn agy_idle() -> String {
    format!("Antigravity CLI 1.5.14\n{AGY_RULE}\n>\n{AGY_RULE}\n? for shortcuts\n")
}

pub(super) fn agy_working() -> String {
    format!("⠋ Thinking\n{AGY_RULE}\n>\n{AGY_RULE}\nesc to cancel\n")
}

pub(super) fn agy_reading(
    agent: Option<&str>,
    status: crate::port::AgentStatus,
    seq: u64,
) -> crate::port::AgentReading {
    crate::port::AgentReading {
        agent: agent.map(str::to_string),
        status,
        rule: None,
        blocker_visible: false,
        session: None,
        seq,
        manifest: Some("2026.10.05.1".to_string()),
    }
}

pub(super) const AGY_HOME: &str = "/home/agent/.gemini/antigravity-cli";

pub(super) fn agy_config(model: Option<&str>) -> BridgeConfig {
    let mut config = BridgeConfig::new("tester");
    config.engines = vec![(
        "agy".to_string(),
        crate::driver::EngineHome {
            program: "/opt/agy/bin/agy".to_string(),
            sessions: AGY_HOME.to_string(),
            model: model.map(str::to_string),
            data_dir: None,
            isolate_brain: false,
        },
    )];
    config.engine_view = EngineViewPolicy::Required(Ok(Arc::new(FakeView::default())));
    config
}

/// A filesystem view that wraps every launch in a made-up `bwrap`
/// (or refuses it), and keeps what it was asked.
#[derive(Debug, Default)]
pub(super) struct FakeView {
    pub(super) refuse: Option<String>,
    pub(super) canonical_workspace: Option<std::path::PathBuf>,
    pub(super) asked: std::sync::Mutex<Vec<(String, String, String)>>,
    pub(super) extras: std::sync::Mutex<Vec<(Option<String>, Option<String>)>>,
}

impl crate::port::EngineView for FakeView {
    fn name(&self) -> &'static str {
        "bwrap"
    }

    fn canonical_workspace(&self) -> Option<&std::path::Path> {
        self.canonical_workspace.as_deref()
    }

    fn wrap(&self, launch: &ViewedLaunch<'_>) -> Result<Vec<String>, String> {
        self.asked.lock().expect("asked").push((
            launch.engine.to_string(),
            launch.workspace.to_string(),
            launch.engine_home.to_string(),
        ));
        self.extras.lock().expect("extras").push((
            launch.worker_id.map(str::to_string),
            launch.exit_file.map(str::to_string),
        ));
        if let Some(why) = &self.refuse {
            return Err(why.clone());
        }
        let chdir = self
            .canonical_workspace
            .as_ref()
            .map_or_else(|| launch.workspace.to_string(), |p| p.display().to_string());
        Ok(vec![
            "/usr/bin/bwrap".to_string(),
            "--unshare-pid".to_string(),
            "--chdir".to_string(),
            chdir,
            "--".to_string(),
        ])
    }
}

pub(super) fn submit_agy_start(store: &Arc<MemoryStore>, prompt: &str) -> CommandId {
    submit_agy_start_on(store, prompt, None)
}

pub(super) fn submit_agy_start_on(
    store: &Arc<MemoryStore>,
    prompt: &str,
    model_label: Option<&str>,
) -> CommandId {
    let id = store
        .submit(
            &Principal::new("tester").expect("principal"),
            &Submission {
                agent_id: AgentId::new("agent_agy").expect("agent"),
                session_id: SessionId::new("session_agy").expect("session"),
                idempotency_key: IdempotencyKey::new("start-agy").expect("key"),
                action: CommandAction::Start {
                    engine: "agy".to_string(),
                    prompt: prompt.to_string(),
                    parent_session_id: None,
                    from: None,
                    model: None,
                    charter: None,
                    model_label: model_label.map(str::to_string),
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

pub(super) fn records(store: &Arc<MemoryStore>) -> Vec<crate::event::EventRecord> {
    store.read_global(GlobalPosition(0), 10_000).expect("read")
}

/// One `USER_INPUT` line of agy's full transcript holding `text`.
pub(super) fn agy_user_line(text: &str) -> String {
    format!(
        "{{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-11-25T14:25:59Z\",\"content\":{}}}\n",
        serde_json::to_string(&format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>")).expect("json")
    )
}

pub(super) fn agy_transcript(conversation: &str) -> String {
    format!("{AGY_HOME}/brain/{conversation}/.system_generated/logs/transcript_full.jsonl")
}

pub(super) fn agy_natives(store: &Arc<MemoryStore>) -> Vec<(String, String, Option<String>)> {
    records(store)
        .into_iter()
        .filter_map(|record| match record.event.kind {
            EventKind::NativeSessionStarted {
                engine,
                native_session_id,
                transcript_path,
                ..
            } => Some((engine, native_session_id, transcript_path)),
            _ => None,
        })
        .collect()
}
