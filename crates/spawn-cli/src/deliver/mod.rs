//! Delivery: the dispatcher's half of the mission layer.

pub(crate) mod context_pack;
mod orders;
mod prompts;
mod reports;
mod scoped_memory;
mod seal;
mod seal_git;
mod state;
mod unfinished;

#[cfg(test)]
mod tests;

#[cfg(test)]
use self as mounts;
#[cfg(test)]
use self::orders as before_send;
#[cfg(test)]
use self::orders as binding;
#[cfg(test)]
use self::orders as news;
#[cfg(test)]
use self::orders as start_hook;
#[cfg(test)]
use self::orders as status;
#[cfg(test)]
use self::prompts as stub;
#[cfg(test)]
use self::reports as context_files;
#[cfg(test)]
use self::reports as unfinished_note;
#[cfg(test)]
use self::seal as invariants;
#[cfg(test)]
use self::seal as seal_d6;
#[cfg(test)]
use self::state as attempts;
#[cfg(test)]
use self::state as cancel;
#[cfg(test)]
use self::state as engines;
#[cfg(test)]
use self::state as pause;
#[cfg(test)]
use self::state as rows;
#[cfg(test)]
use self::state as waits;
#[cfg(test)]
use self::state as work;

use std::path::{Path, PathBuf};

#[cfg(test)]
pub(crate) use self::context_pack::unpack;
pub(crate) use self::context_pack::{
    ContextPack, brief_only_archive, pack_archive_with_brief, pack_cap, remote_context,
};
pub(crate) use self::orders::{
    context_start_hook, delivered_task, delivery_status, news_items, next_due, next_up, orders,
    prepare, text_len, under_held_contract,
};
pub(crate) use self::prompts::{one_line, resident_role, task_prompt_with};
pub(crate) use self::reports::{
    collect_reports, context_store, mark_delivery, materialize_contexts, report_status,
};
pub(crate) use self::scoped_memory::{Owner as MemoryOwner, write_http as write_scoped_memory};
pub(crate) use self::seal::{D6Tree, HANDOFF_USAGE, handoff_command};
pub(crate) use self::seal_git::{RemoteRefusal, RemoteReport, feature_slice_at, remote_report};
pub(crate) use self::state::{
    Cancelled, DELIVERY_RETRIES, EngineReady, Engines, NOT_READY_WARN_THRESHOLD, NotReadyStreak,
    Reissue, Resident, TaskPin, TaskRow, Waits, Work, delivered, delivery_of, delivery_spent,
    env_not_ready_ms, notice_task, reissues, retry_wait_ms, trailing_not_ready_streak,
};
#[cfg(test)]
pub(crate) use self::state::{PausedMission, Restart, Runs, TaskPlacement};

pub(crate) const REPORT: &str = ".spawn/report.md";

/// Where workspaces on this host are mounted (under the workspace root or D6 L1 tmpfs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mounts {
    root: PathBuf,
    l1: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mount {
    Unknown,
    At(PathBuf),
    Absent,
}

impl Mounts {
    pub(crate) const fn new(root: PathBuf, l1: Option<PathBuf>) -> Self {
        Self { root, l1 }
    }

    pub(crate) fn of_host(root: &Path) -> Self {
        let l1 = crate::config::D6RuntimeConfig::from_env()
            .ok()
            .and_then(|config| config.l1_policy())
            .map(|policy| spawn_host::canonical_root(&policy.tmpfs_root));
        Self::new(root.to_path_buf(), l1)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn dir(&self, agent: &str) -> Option<PathBuf> {
        let under_root = self.root.join(agent);
        if under_root.is_dir() {
            return Some(under_root);
        }
        self.l1
            .as_ref()
            .map(|l1| l1.join(agent))
            .filter(|dir| dir.is_dir())
    }

    pub(crate) fn mount(&self, agent: &str) -> Mount {
        self.dir(agent).map_or(Mount::Absent, Mount::At)
    }
}
