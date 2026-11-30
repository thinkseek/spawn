//! Where a worker's workspace is mounted on this host ([`Mounts`]): under
//! the workspace root, or, admitted to D6's L1 tier, under its `tmpfs`
//! root, the directory the Bridge mounted it at (as `main_merge` finds
//! it). Everything the dispatcher reads or writes in a worker's workspace
//! (its context, its report and handoff, its delivery's mark) is found
//! through it, so none of it misses a worker mounted in L1.

use std::path::{Path, PathBuf};

/// Where the workspaces of this host's workers are mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mounts {
    root: PathBuf,
    l1: Option<PathBuf>,
}

/// Where the workspace an order goes into is, as the dispatcher sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mount {
    /// This dispatcher knows no workspace root: nothing is written or
    /// checked in a workspace.
    Unknown,
    /// Mounted at this directory.
    At(PathBuf),
    /// Not mounted.
    Absent,
}

impl Mounts {
    /// The workspaces under `root`, and under `l1` (a canonical `tmpfs`
    /// root) for those admitted to L1.
    pub(crate) const fn new(root: PathBuf, l1: Option<PathBuf>) -> Self {
        Self { root, l1 }
    }

    /// The workspaces of the host under `root`, with the L1 `tmpfs` root
    /// its D6 configuration names, if any.
    pub(crate) fn of_host(root: &Path) -> Self {
        let l1 = crate::config::D6RuntimeConfig::from_env()
            .ok()
            .and_then(|config| config.l1_policy())
            .map(|policy| spawn_host::canonical_root(&policy.tmpfs_root));
        Self::new(root.to_path_buf(), l1)
    }

    /// The workspace root.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The directory `agent`'s workspace is mounted at, if it is: under
    /// the root first, else in L1.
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

    /// [`Self::dir`] as an order sees it.
    pub(crate) fn mount(&self, agent: &str) -> Mount {
        self.dir(agent).map_or(Mount::Absent, Mount::At)
    }
}
