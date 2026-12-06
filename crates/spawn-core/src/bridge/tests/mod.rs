#![cfg(test)]
//! The Bridge's tests: helper files (the world, hosts, stores and agy
//! fixtures) and one file per topic.

use super::archive_state::{ARCHIVE_GONE, ARCHIVE_SLACK_MS};
use super::claude::{CLAUDE_DIR_SENSITIVE, claude_dir_deny, claude_dir_rules};
use super::config::{BridgeConfig, ENGINE_UNAVAILABLE, EngineViewPolicy};
use super::deny::CREDENTIAL_DENY;
use super::input_rules::{GONE_DIALOG, MAY_HAVE_TYPED, RESOLVE_PRINCIPAL, trust_answer_key, waits};
use super::mounts::MOUNT_POLL_RETRY;
use super::pane::{Merged, PANE_TAIL_EXCERPT_MAX_BYTES, format_pane_tail_excerpt, merge_witness};
use super::prompt_state::{MAX_TRUST_GUARD_RETRIES, trust_answer_key_for};
use super::stamps::rfc3339_ms;
use super::state::Bridge;
use super::steps_state::mounted_key;
use super::view::SessionView;
use crate::screen::TAIL_LINES;

mod agy_binding;
mod agy_markers;
mod agy_rig;
mod agy_view;
mod archive;
mod archive_failure;
mod backoff;
mod capture;
mod checkpoints;
mod credentials;
mod db_down;
mod engine_checks;
mod fakes;
mod fold_snapshot;
mod gated;
mod hosts;
mod mount_cancel;
mod mount_release;
mod orphan_sweep;
mod pane_excerpt;
mod readings;
mod replay_dedup;
mod rig;
mod runners;
mod sandbox;
mod shard_runners;
mod shards;
mod starts;
mod tick_report;
mod trust;
mod trust_guard;
mod trust_restart;
mod turn_failed_facts;
mod watch;
