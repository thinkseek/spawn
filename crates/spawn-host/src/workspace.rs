//! Pure D6 workspace store wrapper ([`LocalWorkspaceStore`] -> [`D6Workspace`])
//! and fail-closed backend root marker enforcement ([`claim_root`], [`root_backend`]).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::Path;
use std::sync::Arc;

use spawn_core::id::{BranchName, CommitId, WorkspaceId};
use spawn_core::port::{BaseMerge, Branch, Commit, Hold, SetAside, WorkspaceError, WorkspaceStore};

use crate::cas_merkle::{CasMerkleStore, RefLedger};
use crate::d6_workspace::{D6Workspace, L1TmpfsPolicy};

/// Type-erased thread-safe D6 ledger handle stored inside [`LocalWorkspaceStore`].
pub type DynRefLedger = Arc<dyn RefLedger + Send + Sync>;

/// Construction options for [`LocalWorkspaceStore::d6`].
#[derive(Clone)]
pub struct D6StoreOptions {
    /// Content-addressed Merkle object store and journal root.
    pub cas: Arc<CasMerkleStore>,
    /// Transactional ref and snapshot ledger (`spawn_refs` / `spawn_snapshots`).
    pub ledger: DynRefLedger,
    /// Optional bounded L1 `tmpfs` upperdir policy.
    pub l1_policy: Option<L1TmpfsPolicy>,
    /// Per-file checkpoint byte limit.
    pub max_file_bytes: u64,
}

impl D6StoreOptions {
    /// Create D6 store options with CAS, ledger, and checkpoint file cap (`l1_policy = None`).
    pub fn new(cas: Arc<CasMerkleStore>, ledger: DynRefLedger, max_file_bytes: u64) -> Self {
        Self {
            cas,
            ledger,
            l1_policy: None,
            max_file_bytes,
        }
    }

    /// Enable a bounded L1 `tmpfs` upperdir policy.
    #[must_use]
    pub fn with_l1_policy(mut self, policy: L1TmpfsPolicy) -> Self {
        self.l1_policy = Some(policy);
        self
    }
}

impl std::fmt::Debug for D6StoreOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D6StoreOptions")
            .field("cas_root", &self.cas.cas().root())
            .field("l1_policy", &self.l1_policy)
            .field("max_file_bytes", &self.max_file_bytes)
            .finish_non_exhaustive()
    }
}

/// Marker file under a workspace root naming its backend ([`claim_root`]).
pub const BACKEND_MARKER: &str = ".spawn-workspace-backend";
/// Legacy workspace backend names retired by ADR-008 (`Purge-1`).
pub const RETIRED_BACKEND_NAMES: &[&str] =
    &["git", "auto", "cow", "overlay", "d6-shadow", "d6_shadow"];

const RETIRED_BACKEND_DIRS: &[(&str, &str)] = &[
    (".cow", "cow"),
    (".overlay", "overlay"),
    (".d6-shadow", "d6-shadow"),
];

/// Why a candidate workspace backend name failed strict validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendNameError<'a> {
    /// Name belongs to [`RETIRED_BACKEND_NAMES`].
    Retired(&'a str),
    /// Name is unknown / unsupported.
    Unsupported(&'a str),
}

/// The workspace backend supported by [`LocalWorkspaceStore`]: pure-Rust `d6`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum WorkspaceBackend {
    /// Pure-Rust CAS Merkle + transactional ledger workspace store ([`D6Workspace`]).
    #[default]
    D6,
}

impl WorkspaceBackend {
    /// Canonical lowercase identifier (`"d6"`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::D6 => "d6",
        }
    }

    /// Parse a concrete backend name (`"d6"` only).
    pub fn parse(name: &str) -> Option<Self> {
        (name == "d6").then_some(Self::D6)
    }

    /// Whether `name` matches one of [`RETIRED_BACKEND_NAMES`].
    pub fn is_retired_name(name: &str) -> bool {
        RETIRED_BACKEND_NAMES.contains(&name)
    }

    /// Parse a backend string, distinguishing retired names from unknown values.
    pub fn parse_strict(raw: &str) -> Result<Self, BackendNameError<'_>> {
        let trimmed = raw.trim();
        if let Some(b) = Self::parse(trimmed) {
            Ok(b)
        } else if Self::is_retired_name(trimmed) {
            Err(BackendNameError::Retired(trimmed))
        } else {
            Err(BackendNameError::Unsupported(trimmed))
        }
    }
}

impl serde::Serialize for WorkspaceBackend {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.name())
    }
}

impl<'de> serde::Deserialize<'de> for WorkspaceBackend {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        match Self::parse_strict(&name) {
            Ok(b) => Ok(b),
            Err(BackendNameError::Retired(r)) => Err(serde::de::Error::custom(format!(
                "storage.workspace_backend={r:?} names a retired workspace backend: only \"d6\" is supported"
            ))),
            Err(BackendNameError::Unsupported(u)) => Err(serde::de::Error::custom(format!(
                "storage.workspace_backend={u:?} is unsupported: only \"d6\" is supported"
            ))),
        }
    }
}

pub(crate) const fn backends_compatible(
    existing: WorkspaceBackend,
    requested: WorkspaceBackend,
) -> bool {
    matches!(
        (existing, requested),
        (WorkspaceBackend::D6, WorkspaceBackend::D6)
    )
}

fn invalid_data(msg: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}

/// Detect the backend `root` runs on, failing closed on retired markers, retired dirs, or legacy `.git` dirs.
pub fn root_backend(root: &Path) -> std::io::Result<Option<WorkspaceBackend>> {
    let marker = root.join(BACKEND_MARKER);
    match std::fs::read_to_string(&marker) {
        Ok(text) => {
            return match WorkspaceBackend::parse_strict(&text) {
                Ok(b) => Ok(Some(b)),
                Err(BackendNameError::Retired(r)) => Err(invalid_data(format!(
                    "{} names retired workspace backend {r:?} \
                     (use a clean D6 SPAWN_WORKSPACE_ROOT or follow the two-step bridge via 5fc1aeaa — see docs/upgrading.md)",
                    marker.display()
                ))),
                Err(BackendNameError::Unsupported(u)) => Err(invalid_data(format!(
                    "{} names no workspace backend: {u:?}",
                    marker.display()
                ))),
            };
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let (mut has_d6, mut legacy_ws) = (false, None);
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(s) = name.to_str() {
            if let Some((_, retired)) = RETIRED_BACKEND_DIRS.iter().find(|(d, _)| *d == s) {
                return Err(invalid_data(format!(
                    "workspace root {} contains retired {retired} backend directory {} \
                     (use a clean D6 SPAWN_WORKSPACE_ROOT or follow the two-step bridge via 5fc1aeaa — see docs/upgrading.md)",
                    root.display(),
                    entry.path().display()
                )));
            }
            if s == ".d6" {
                has_d6 = true;
                continue;
            }
        }
        if !name.as_encoded_bytes().starts_with(b".")
            && entry.file_type()?.is_dir()
            && entry.path().join(".git").symlink_metadata().is_ok()
            && legacy_ws.is_none()
        {
            legacy_ws = Some(entry.path());
        }
    }
    if has_d6 {
        Ok(Some(WorkspaceBackend::D6))
    } else if let Some(entry_path) = legacy_ws {
        Err(invalid_data(format!(
            "workspace root {} contains non-D6 workspace directory {} without .d6/ \
             (refusing unmarked legacy root; use a clean D6 SPAWN_WORKSPACE_ROOT or follow the two-step bridge via 5fc1aeaa — see docs/upgrading.md)",
            root.display(),
            entry_path.display()
        )))
    } else {
        Ok(None)
    }
}

/// Atomically claim `root` for `backend` via hard-linked [`BACKEND_MARKER`].
pub fn claim_root(root: &Path, backend: WorkspaceBackend) -> Result<(), String> {
    let marker = root.join(BACKEND_MARKER);
    let read = |r: &Path| root_backend(r).map_err(|e| e.to_string());
    let existing = match read(root)? {
        Some(_) if marker.is_file() => return Ok(()),
        other => other,
    };
    std::fs::create_dir_all(root).map_err(|e| format!("create {}: {e}", root.display()))?;
    let staged = root.join(format!(
        "{BACKEND_MARKER}.{}",
        crate::reflink::unique_suffix()
    ));
    std::fs::write(&staged, format!("{}\n", existing.unwrap_or(backend).name()))
        .and_then(|()| std::fs::File::open(&staged)?.sync_all())
        .map_err(|e| format!("write {}: {e}", staged.display()))?;
    let linked = std::fs::hard_link(&staged, &marker);
    let _ = std::fs::remove_file(&staged);
    match linked {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match read(root)? {
            Some(there) if backends_compatible(there, backend) => Ok(()),
            Some(there) => Err(format!(
                "workspace root {} has incompatible backend {}",
                root.display(),
                there.name()
            )),
            None => Err(format!("{} vanished while claimed", marker.display())),
        },
        Err(e) => Err(format!("claim {}: {e}", marker.display())),
    }
}

/// The pure D6 workspace store of this machine ([`D6Workspace`]).
#[derive(Debug)]
pub struct LocalWorkspaceStore(D6Workspace<DynRefLedger>);

macro_rules! forward_self_0 {
    ($( $(#[$meta:meta])* $vis:vis fn $name:ident(&self $(, $arg:ident: $ty:ty)*) -> $ret:ty; )*) => {
        $(
            $(#[$meta])*
            $vis fn $name(&self $(, $arg: $ty)*) -> $ret {
                self.0.$name($($arg),*)
            }
        )*
    };
}

impl LocalWorkspaceStore {
    /// Construct a D6 workspace store for `project` under `root`.
    pub fn d6(project: impl Into<String>, root: impl AsRef<Path>, options: D6StoreOptions) -> Self {
        let mut store = D6Workspace::new(
            project,
            root,
            options.cas,
            Arc::new(options.ledger),
            options.max_file_bytes,
        );
        if let Some(policy) = options.l1_policy {
            store = store.with_l1_policy(policy);
        }
        Self(store)
    }

    /// Checkpoint file size cap in bytes.
    pub const fn max_file_bytes(&self) -> u64 {
        self.0.max_file_bytes()
    }

    /// Which backend this is ([`WorkspaceBackend::D6`]).
    pub const fn backend(&self) -> WorkspaceBackend {
        WorkspaceBackend::D6
    }

    /// Canonical backend name (`"d6"`).
    pub const fn backend_name(&self) -> &'static str {
        self.backend().name()
    }

    /// Reserved L1 `tmpfs` bytes across mounted branches.
    pub fn d6_l1_reserved_bytes(&self) -> u64 {
        self.0.l1_total_reserved_bytes()
    }

    /// Borrow the underlying [`D6Workspace`].
    pub const fn d6_workspace(&self) -> &D6Workspace<DynRefLedger> {
        &self.0
    }

    /// Claim this store's root for [`WorkspaceBackend::D6`] ([`claim_root`]).
    pub fn claim(&self) -> Result<(), String> {
        claim_root(self.root(), self.backend())
    }

    /// Checkpoint the mounted `workspace` directory cleanly under `WorkspaceStore::commit`.
    pub fn checkpoint(
        &self,
        workspace: &WorkspaceId,
        message: &str,
    ) -> Result<Commit, WorkspaceError> {
        self.0.commit(workspace, message)
    }

    forward_self_0! {
        /// The resolved root workspaces live under.
        pub fn root(&self) -> &Path;
        /// Discard the mounted `workspace` directory cleanly (and any L1 state).
        pub fn discard(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError>;
        /// [`WorkspaceStore::set_aside`] guarded by `ready` under the branch lock.
        pub fn set_aside_when(&self, branch: &BranchName, start: Option<&str>, message: &str, ready: &dyn Fn() -> Result<(), String>) -> Result<SetAside, WorkspaceError>;
        /// Commit the workspace, asking `take_back` first when its branch is gone.
        pub fn commit_or_take_back(&self, workspace: &WorkspaceId, message: &str, take_back: &dyn Fn() -> Result<(), WorkspaceError>) -> Result<Commit, WorkspaceError>;
        /// Persist worker workspace changes/HEAD into worker and `target_refs`.
        pub fn pin_worker_head(&self, branch: &str, directory: Option<&Path>, target_refs: &[&str]) -> Result<Option<CommitId>, WorkspaceError>;
        /// Files `commit` changes against `base` holding unresolved conflict markers.
        pub fn conflict_markers(&self, base: &str, commit: &str) -> Result<Vec<String>, WorkspaceError>;
        /// Non-marker conflict `main` copies recorded for `branch`, if any.
        pub fn main_copies(&self, branch: &str) -> Option<(String, Vec<String>)>;
        /// Whether a merge of `main` into `branch` awaits conflict marker resolution.
        pub fn has_pending_merge(&self, branch: &str) -> bool;
    }
}

impl WorkspaceStore for LocalWorkspaceStore {
    forward_self_0! {
        fn project(&self) -> &str;
        fn ensure_branch(&self, branch: &BranchName, from: Option<&str>) -> Result<Branch, WorkspaceError>;
        fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError>;
        fn mount_when(&self, branch: &BranchName, ready: &dyn Fn() -> Result<(), String>) -> Result<WorkspaceId, WorkspaceError>;
        fn canonical(&self, workspace: &WorkspaceId) -> WorkspaceId;
        fn commit(&self, workspace: &WorkspaceId, message: &str) -> Result<Commit, WorkspaceError>;
        fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError>;
        fn unmount_when(&self, workspace: &WorkspaceId, ready: &dyn Fn() -> Result<(), WorkspaceError>) -> Result<(), WorkspaceError>;
        fn is_mounted(&self, workspace: &WorkspaceId) -> bool;
        fn merge_main_clean(&self, branch: &BranchName) -> Result<BaseMerge, WorkspaceError>;
        fn merge_base(&self, workspace: &WorkspaceId) -> Result<BaseMerge, WorkspaceError>;
        fn merge_base_when(&self, workspace: &WorkspaceId, ready: &dyn Fn() -> Result<(), String>) -> Result<BaseMerge, WorkspaceError>;
        fn hold(&self, workspace: &WorkspaceId) -> Option<Hold>;
        fn set_aside(&self, branch: &BranchName, start: Option<&str>, message: &str) -> Result<SetAside, WorkspaceError>;
        fn notices(&self, workspace: &WorkspaceId) -> Vec<String>;
        fn notices_told(&self, workspace: &WorkspaceId, notices: &[String]) -> ();
        fn branch_head(&self, branch: &BranchName) -> Result<Option<CommitId>, WorkspaceError>;
    }
}

impl From<D6Workspace<DynRefLedger>> for LocalWorkspaceStore {
    fn from(store: D6Workspace<DynRefLedger>) -> Self {
        Self(store)
    }
}
