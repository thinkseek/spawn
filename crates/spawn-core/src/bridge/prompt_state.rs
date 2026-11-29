//! The state of a start between its mount and its prompt
//! ([`PreparedStart`], [`PromptProgress`]) and the trust dialog's answers.

use super::config::ModelRelay;
use super::input_rules::trust_answer_key;
use crate::command::Claimed;
use crate::driver::AgentDriver;
use crate::event::{Fork, LaunchSummary, ModelProfile};
use crate::id::ExecutionId;
use crate::port::{KeyGuard, KeySendError};
use crate::screen::ScreenState;
use crate::tui::TuiSnapshot;

/// The start settings chosen before its mount began. They are kept while
/// the command waits so its one `execution.started` has one launch summary.
#[derive(Clone)]
pub(super) struct PreparedStart {
    /// The engine's driver.
    pub(super) driver: &'static dyn AgentDriver,
    /// The model relay the engine goes through: the one that was reachable
    /// when the start was prepared, else none.
    pub(super) relay: Option<ModelRelay>,
    /// The engine's configuration directory ([`Bridge::claude_config_dir`](super::state::Bridge::claude_config_dir)).
    pub(super) config_dir: Option<String>,
    pub(super) launch: LaunchSummary,
    pub(super) model: ModelProfile,
    /// The model label the engine is launched with: the start's
    /// `model_label`, else the host's for that engine; none for Claude Code.
    pub(super) model_label: Option<String>,
    pub(super) fork: Option<Fork>,
}

/// Maximum retries when a startup trust dialog's optimistic [`ScreenGuard`]
/// drifts between capture and confirmation (`guard_mismatch` / `unobservable_selection`).
pub(super) const MAX_TRUST_GUARD_RETRIES: usize = 3;

/// One engine prompt's progress, retained between non-blocking attempts.
pub(super) struct PromptProgress {
    pub(super) attempts: usize,
    pub(super) answered_trust: bool,
    pub(super) trust_guard_retries: usize,
    pub(super) prompt_seen: bool,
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
            answered_trust: false,
            trust_guard_retries: 0,
            prompt_seen: false,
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
