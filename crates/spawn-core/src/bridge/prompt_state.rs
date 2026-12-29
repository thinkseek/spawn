//! The state of a start between its mount and its prompt

use super::config::ModelRelay;
use super::input_rules::trust_answer_key;
use crate::command::Claimed;
use crate::driver::AgentDriver;
use crate::event::{Fork, LaunchSummary, ModelProfile};
use crate::id::ExecutionId;
use crate::port::{KeyGuard, KeySendError};
use crate::screen::ScreenState;
use crate::tui::TuiSnapshot;

#[derive(Clone)]
pub(super) struct PreparedStart {
    pub(super) driver: &'static dyn AgentDriver,
    pub(super) relay: Option<ModelRelay>,
    pub(super) config_dir: Option<String>,
    pub(super) launch: LaunchSummary,
    pub(super) model: ModelProfile,
    pub(super) model_label: Option<String>,
    pub(super) fork: Option<Fork>,
}

pub(super) const MAX_TRUST_GUARD_RETRIES: usize = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum PromptStage {
    #[default]
    AwaitingStartup,
    TrustAnswered,
    PromptSeen,
}

pub(super) struct PromptProgress {
    pub(super) attempts: usize,
    pub(super) stage: PromptStage,
    pub(super) trust_guard_retries: usize,
    pub(super) dialog: Option<String>,
    pub(super) dialog_guard: Option<KeyGuard>,
    pub(super) last_state: ScreenState,
    pub(super) last_pane: Option<String>,
    pub(super) transient: Option<String>,
}

impl Default for PromptProgress {
    fn default() -> Self {
        Self {
            attempts: 0,
            stage: PromptStage::AwaitingStartup,
            trust_guard_retries: 0,
            dialog: None,
            dialog_guard: None,
            last_state: ScreenState::Unknown,
            last_pane: None,
            transient: None,
        }
    }
}

pub(super) struct CapturedScreen {
    pub(super) pane: String,
    pub(super) snapshot: Option<TuiSnapshot>,
}

impl CapturedScreen {
    pub(super) fn expected_guard(&self) -> Option<KeyGuard> {
        let snap = self
            .snapshot
            .as_ref()
            .filter(|snap| snap.selection_observable())?;
        Some(
            snap.dialog_guard()
                .map_or_else(|| KeyGuard::FullScreen(snap.guard()), KeyGuard::Dialog),
        )
    }
}

pub(super) enum DueAnswer {
    Gone,
    Due(Option<KeyGuard>),
}

pub(super) enum TrustAnswer {
    Sent,
    GuardDrifted {
        error: KeySendError,
        durable_retries_spent: usize,
    },
    Failed(KeySendError),
}

pub(super) enum TrustSlot {
    AlreadySent,
    Exhausted,
    Ready {
        prior_aborts: usize,
        audited: Vec<Claimed>,
    },
}

pub(super) fn trust_answer_key_for(execution: &ExecutionId, step: usize, retry: usize) -> String {
    if retry == 0 {
        trust_answer_key(execution, step)
    } else {
        format!("resolve:{execution}:trust:r{retry}:{step}")
    }
}
