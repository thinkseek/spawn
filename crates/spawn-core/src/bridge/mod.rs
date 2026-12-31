//! Agent Bridge: turns commands into executions and persists what happens.

mod abandoned;
mod active;
mod advancing;
mod archive;
mod archive_end;
mod archive_state;
mod checkpoints;
mod claude;
mod config;
mod construct;
mod deny;
mod ending;
mod files;
mod fold_snapshot;
mod folding;
mod follow;
mod handling;
mod input;
mod input_rules;
mod killing;
mod launching;
mod mounting;
mod mounts;
mod native;
mod output;
mod pane;
mod prefetch;
mod pressing;
mod prompt_state;
mod prompting;
mod recovery;
mod report;
mod screens;
mod session;
mod session_setup;
mod stamps;
mod starting;
mod state;
mod steps;
mod steps_state;
mod stop;
mod tick;
mod trust;
mod view;

#[cfg(test)]
mod tests;

pub use crate::port::{BridgeShard, ShardCoverage, ShardCoveragePolicy, ShardPartition};
pub use archive_state::{ARCHIVE_GONE, ARCHIVE_SLACK_MS, PROGRESS_REFRESH_MS};
pub use claude::{
    CLAUDE_DIR_SENSITIVE, CROSS_SESSION_INBOUND, MODEL_SLOTS, claude_arguments, claude_dir_deny,
    claude_dir_rules, claude_session_id, claude_settings, claude_settings_in,
    claude_settings_with_model,
};
pub use config::{
    BACKSTOPS_PER_PASS, BridgeConfig, ClaudeView, END_ATTEMPTS, END_RETRY_MS, ENGINE_UNAVAILABLE,
    EngineViewPolicy, LaunchEnvironment, LeaseRecovery, ModelRelay, TrustDialog,
    resolve_host_addresses,
};
pub use deny::CREDENTIAL_DENY;
pub use files::transcript_path;
pub use input_rules::{
    GONE_DIALOG, LOOP_PRINCIPALS, MAY_HAVE_TYPED, PANE_NOT_READY, RESOLVE_PRINCIPAL, TRUST_OFF,
    trust_answer_key, waits,
};
pub use report::{TickReport, failure_key};
pub use state::Bridge;
