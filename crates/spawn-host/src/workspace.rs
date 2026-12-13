//! The pure D6 workspace store of the machine Spawn runs on ([`D6Workspace`]).
//!
//! Every workspace root runs the single supported backend ([`WorkspaceBackend::D6`]),
//! claimed once via [`claim_root`]. Legacy Git, `cow`, `overlay`, and `d6-shadow`
//! markers or directories fail closed in [`root_backend`] / [`claim_root`].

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
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("D6StoreOptions")
            .field("cas_root", &self.cas.cas().root())
            .field("l1_policy", &self.l1_policy)
            .field("max_file_bytes", &self.max_file_bytes)
            .finish_non_exhaustive()
    }
}

/// The file under a workspace root that names the one backend its
/// workspaces run on ([`claim_root`]).
pub const BACKEND_MARKER: &str = ".spawn-workspace-backend";

/// Legacy workspace backend names retired by ADR-008 (`Purge-1`).
pub const RETIRED_BACKEND_NAMES: &[&str] =
    &["git", "auto", "cow", "overlay", "d6-shadow", "d6_shadow"];

/// Why a candidate workspace backend name failed strict validation in [`WorkspaceBackend::parse_strict`].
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

    /// Parse a configured or marker backend string after ASCII/Unicode edge trimming,
    /// distinguishing retired names ([`BackendNameError::Retired`]) from unknown values
    /// ([`BackendNameError::Unsupported`]).
    pub fn parse_strict(raw: &str) -> Result<Self, BackendNameError<'_>> {
        let trimmed = raw.trim();
        if let Some(backend) = Self::parse(trimmed) {
            return Ok(backend);
        }
        if Self::is_retired_name(trimmed) {
            return Err(BackendNameError::Retired(trimmed));
        }
        Err(BackendNameError::Unsupported(trimmed))
    }
}

impl serde::Serialize for WorkspaceBackend {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl<'de> serde::Deserialize<'de> for WorkspaceBackend {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        match Self::parse_strict(&name) {
            Ok(backend) => Ok(backend),
            Err(BackendNameError::Retired(retired)) => Err(serde::de::Error::custom(format!(
                "storage.workspace_backend={retired:?} names a retired workspace backend: only \"d6\" is supported"
            ))),
            Err(BackendNameError::Unsupported(unknown)) => Err(serde::de::Error::custom(format!(
                "storage.workspace_backend={unknown:?} is unsupported: only \"d6\" is supported"
            ))),
        }
    }
}

/// Whether `requested` may safely share a root already initialized by `existing`.
pub(crate) const fn backends_compatible(
    existing: WorkspaceBackend,
    requested: WorkspaceBackend,
) -> bool {
    matches!(
        (existing, requested),
        (WorkspaceBackend::D6, WorkspaceBackend::D6)
    )
}

const RETIRED_BACKEND_DIRS: &[(&str, &str)] = &[
    (".cow", "cow"),
    (".overlay", "overlay"),
    (".d6-shadow", "d6-shadow"),
];

fn retired_backend_dir_error(root: &Path, entry_path: &Path, backend: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "workspace root {} contains retired {backend} backend directory {} \
             (use a clean D6 SPAWN_WORKSPACE_ROOT or follow the two-step bridge via 5fc1aeaa — see docs/upgrading.md)",
            root.display(),
            entry_path.display()
        ),
    )
}

/// The backend `root` runs on, read and never written: `"d6"` from [`BACKEND_MARKER`]
/// or `.d6/`, `None` for a non-existent/empty root. Any retired backend marker
/// ([`RETIRED_BACKEND_NAMES`]), unknown marker, retired backend directory
/// (`.cow/`, `.overlay/`, `.d6-shadow/`), or unmarked legacy Git worktree directory
/// (containing `.git`) without `.d6/` fails closed.
pub fn root_backend(root: &Path) -> std::io::Result<Option<WorkspaceBackend>> {
    match std::fs::read_to_string(root.join(BACKEND_MARKER)) {
        Ok(text) => {
            return match WorkspaceBackend::parse_strict(&text) {
                Ok(backend) => Ok(Some(backend)),
                Err(BackendNameError::Retired(retired)) => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{} names retired workspace backend {retired:?} \
                         (use a clean D6 SPAWN_WORKSPACE_ROOT or follow the two-step bridge via 5fc1aeaa — see docs/upgrading.md)",
                        root.join(BACKEND_MARKER).display(),
                    ),
                )),
                Err(BackendNameError::Unsupported(unknown)) => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{} names no workspace backend: {unknown:?}",
                        root.join(BACKEND_MARKER).display(),
                    ),
                )),
            };
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut has_d6 = false;
    let mut legacy_ws_entry = None;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name_str) = name.to_str() {
            if let Some((_, retired)) = RETIRED_BACKEND_DIRS
                .iter()
                .find(|(dir_name, _)| *dir_name == name_str)
            {
                return Err(retired_backend_dir_error(root, &entry.path(), retired));
            }
            if name_str == ".d6" {
                has_d6 = true;
                continue;
            }
        }
        if !name.as_encoded_bytes().starts_with(b".")
            && entry.file_type()?.is_dir()
            && entry.path().join(".git").symlink_metadata().is_ok()
            && legacy_ws_entry.is_none()
        {
            legacy_ws_entry = Some(entry.path());
        }
    }
    if has_d6 {
        Ok(Some(WorkspaceBackend::D6))
    } else if let Some(entry_path) = legacy_ws_entry {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "workspace root {} contains non-D6 workspace directory {} without .d6/ \
                 (refusing unmarked legacy root; use a clean D6 SPAWN_WORKSPACE_ROOT or follow the two-step bridge via 5fc1aeaa — see docs/upgrading.md)",
                root.display(),
                entry_path.display()
            ),
        ))
    } else {
        Ok(None)
    }
}

/// Claim `root` for `backend`: atomically writes [`BACKEND_MARKER`] via hard-link so
/// concurrent processes see one winner. Refuses, with nothing written, when `root`
/// holds a retired backend marker/directory or unmarked non-D6 workspaces ([`root_backend`]).
pub fn claim_root(root: &Path, backend: WorkspaceBackend) -> Result<(), String> {
    let marker = root.join(BACKEND_MARKER);
    let read = |root: &Path| root_backend(root).map_err(|error| error.to_string());
    let existing = match read(root)? {
        Some(_) if marker.is_file() => return Ok(()),
        other => other,
    };
    let marker_backend = existing.unwrap_or(backend);
    std::fs::create_dir_all(root).map_err(|error| format!("create {}: {error}", root.display()))?;
    let staged = root.join(format!(
        "{BACKEND_MARKER}.{}",
        crate::reflink::unique_suffix()
    ));
    std::fs::write(&staged, format!("{}\n", marker_backend.name()))
        .and_then(|()| std::fs::File::open(&staged)?.sync_all())
        .map_err(|error| format!("write {}: {error}", staged.display()))?;
    let linked = std::fs::hard_link(&staged, &marker);
    let _ = std::fs::remove_file(&staged);
    match linked {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => match read(root)? {
            Some(there) if backends_compatible(there, backend) => Ok(()),
            Some(there) => Err(format!(
                "workspace root {} has incompatible backend {}",
                root.display(),
                there.name()
            )),
            None => Err(format!("{} vanished while claimed", marker.display())),
        },
        Err(error) => Err(format!("claim {}: {error}", marker.display())),
    }
}

/// The pure D6 workspace store of this machine ([`D6Workspace`]).
#[derive(Debug)]
pub struct LocalWorkspaceStore(D6Workspace<DynRefLedger>);

impl LocalWorkspaceStore {
    /// Pure-Rust CAS Merkle + ledger workspace store (`D6Workspace`) for `project`
    /// with workspaces under `root`.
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

    /// The resolved root workspaces live under.
    pub fn root(&self) -> &Path {
        self.0.root()
    }

    /// Checkpoint the mounted `workspace` directory cleanly under `WorkspaceStore::commit`.
    pub fn checkpoint(
        &self,
        workspace: &WorkspaceId,
        message: &str,
    ) -> Result<Commit, WorkspaceError> {
        self.0.commit(workspace, message)
    }

    /// Discard the mounted `workspace` directory cleanly (and any L1 state).
    pub fn discard(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        self.0.discard(workspace)
    }

    /// [`WorkspaceStore::set_aside`], only while `ready` says the agent is
    /// idle, asked under the branch's lock before anything is written.
    pub fn set_aside_when(
        &self,
        branch: &BranchName,
        start: Option<&str>,
        message: &str,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<SetAside, WorkspaceError> {
        self.0.set_aside_when(branch, start, message, ready)
    }

    /// Commit the workspace, asking `take_back` first, under the branch's
    /// lock, when its branch is gone.
    pub fn commit_or_take_back(
        &self,
        workspace: &WorkspaceId,
        message: &str,
        take_back: &dyn Fn() -> Result<(), WorkspaceError>,
    ) -> Result<Commit, WorkspaceError> {
        self.0.commit_or_take_back(workspace, message, take_back)
    }

    /// Persists worker workspace changes/HEAD into `refs/spawn/workers/<branch>/head`
    /// and `target_refs`.
    pub fn pin_worker_head(
        &self,
        branch: &str,
        directory: Option<&Path>,
        target_refs: &[&str],
    ) -> Result<Option<CommitId>, WorkspaceError> {
        self.0.pin_worker_head(branch, directory, target_refs)
    }

    /// Files `commit` changes against `base` that hold an unresolved conflict marker block.
    pub fn conflict_markers(
        &self,
        base: &str,
        commit: &str,
    ) -> Result<Vec<String>, WorkspaceError> {
        self.0.conflict_markers(base, commit)
    }

    /// Non-marker conflict `main` copies recorded for `branch`, if any.
    pub fn main_copies(&self, branch: &str) -> Option<(String, Vec<String>)> {
        self.0.main_copies(branch)
    }

    /// Whether a merge of `main` into `branch` is waiting on conflict marker resolution.
    pub fn has_pending_merge(&self, branch: &str) -> bool {
        self.0.has_pending_merge(branch)
    }
}

impl WorkspaceStore for LocalWorkspaceStore {
    fn project(&self) -> &str {
        self.0.project()
    }

    fn ensure_branch(
        &self,
        branch: &BranchName,
        from: Option<&str>,
    ) -> Result<Branch, WorkspaceError> {
        self.0.ensure_branch(branch, from)
    }

    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError> {
        self.0.mount(branch)
    }

    fn mount_when(
        &self,
        branch: &BranchName,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        self.0.mount_when(branch, ready)
    }

    fn canonical(&self, workspace: &WorkspaceId) -> WorkspaceId {
        self.0.canonical(workspace)
    }

    fn commit(&self, workspace: &WorkspaceId, message: &str) -> Result<Commit, WorkspaceError> {
        self.0.commit(workspace, message)
    }

    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        self.0.unmount(workspace)
    }

    fn unmount_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), WorkspaceError>,
    ) -> Result<(), WorkspaceError> {
        self.0.unmount_when(workspace, ready)
    }

    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        self.0.is_mounted(workspace)
    }

    fn merge_main_clean(&self, branch: &BranchName) -> Result<BaseMerge, WorkspaceError> {
        self.0.merge_main_clean(branch)
    }

    fn merge_base(&self, workspace: &WorkspaceId) -> Result<BaseMerge, WorkspaceError> {
        self.0.merge_base(workspace)
    }

    fn merge_base_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<BaseMerge, WorkspaceError> {
        self.0.merge_base_when(workspace, ready)
    }

    fn hold(&self, workspace: &WorkspaceId) -> Option<Hold> {
        self.0.hold(workspace)
    }

    fn set_aside(
        &self,
        branch: &BranchName,
        start: Option<&str>,
        message: &str,
    ) -> Result<SetAside, WorkspaceError> {
        self.0.set_aside(branch, start, message)
    }

    fn notices(&self, workspace: &WorkspaceId) -> Vec<String> {
        self.0.notices(workspace)
    }

    fn notices_told(&self, workspace: &WorkspaceId, notices: &[String]) {
        self.0.notices_told(workspace, notices);
    }

    fn branch_head(&self, branch: &BranchName) -> Result<Option<CommitId>, WorkspaceError> {
        self.0.branch_head(branch)
    }
}

impl From<D6Workspace<DynRefLedger>> for LocalWorkspaceStore {
    fn from(store: D6Workspace<DynRefLedger>) -> Self {
        Self(store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spawn-ws-unit-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn backend_parse_and_default_is_d6() {
        assert_eq!(WorkspaceBackend::D6.name(), "d6");
        assert_eq!(WorkspaceBackend::parse("d6"), Some(WorkspaceBackend::D6));
        assert_eq!(WorkspaceBackend::default(), WorkspaceBackend::D6);
        for retired in ["git", "auto", "cow", "overlay", "d6-shadow", "d6_shadow"] {
            assert_eq!(WorkspaceBackend::parse(retired), None, "{retired}");
        }
    }

    #[test]
    fn claim_root_accepts_d6_and_refuses_retired_git_and_legacy_dirs_fail_closed() {
        let base = scratch_dir("claim");

        // 1. Marked D6 root succeeds idempotently.
        let d6_root = base.join("d6");
        claim_root(&d6_root, WorkspaceBackend::D6).expect("claim d6");
        assert_eq!(
            root_backend(&d6_root).expect("read"),
            Some(WorkspaceBackend::D6)
        );
        claim_root(&d6_root, WorkspaceBackend::D6).expect("re-claim d6");

        // 2. Unmarked D6 root holding `.d6/` reads as D6 and claims cleanly.
        let d6_unmarked = base.join("d6-unmarked");
        std::fs::create_dir_all(d6_unmarked.join(".d6")).expect("mkdir .d6");
        assert_eq!(
            root_backend(&d6_unmarked).expect("unmarked d6"),
            Some(WorkspaceBackend::D6)
        );
        claim_root(&d6_unmarked, WorkspaceBackend::D6).expect("claim unmarked d6");
        assert_eq!(
            std::fs::read_to_string(d6_unmarked.join(BACKEND_MARKER)).expect("marker"),
            "d6\n"
        );

        // 3. Unmarked legacy Git worktree directory containing `.git` without `.d6/` fails closed without writing marker.
        let legacy_git = base.join("legacy-git");
        std::fs::create_dir_all(legacy_git.join("agent-1")).expect("agent dir");
        std::fs::write(legacy_git.join("agent-1/.git"), "gitdir: /nowhere\n").expect("gitfile");
        let err = root_backend(&legacy_git)
            .expect_err("unmarked legacy git worktree must fail closed")
            .to_string();
        assert!(err.contains("non-D6"), "{err}");
        assert!(claim_root(&legacy_git, WorkspaceBackend::D6).is_err());
        assert!(!legacy_git.join(BACKEND_MARKER).exists());

        // 3b. Spawn control subdirectories without `.git` (judgings, owner-gates, nightly) are allowed on an unclaimed root.
        let control_root = base.join("control-dirs");
        for subdir in ["judgings", "owner-gates", "nightly"] {
            std::fs::create_dir_all(control_root.join(subdir)).expect("mkdir control subdir");
        }
        assert_eq!(
            root_backend(&control_root).expect("control subdirs allowed"),
            None
        );
        claim_root(&control_root, WorkspaceBackend::D6).expect("claim control root");
        assert_eq!(
            root_backend(&control_root).expect("claimed control root"),
            Some(WorkspaceBackend::D6)
        );

        // 4. Retired and unknown markers fail closed.
        for legacy_marker in ["git", "cow", "overlay", "d6-shadow", "d6_shadow"] {
            std::fs::write(d6_root.join(BACKEND_MARKER), format!("{legacy_marker}\n"))
                .expect("write retired marker");
            let err = root_backend(&d6_root)
                .expect_err("retired marker must fail closed")
                .to_string();
            assert!(
                err.contains("retired") && err.contains(legacy_marker),
                "{err}"
            );
            assert!(claim_root(&d6_root, WorkspaceBackend::D6).is_err());
        }
        std::fs::write(d6_root.join(BACKEND_MARKER), "zfs\n").expect("write unknown marker");
        let unknown_err = root_backend(&d6_root)
            .expect_err("unknown marker must fail closed")
            .to_string();
        assert!(
            unknown_err.contains("names no workspace backend"),
            "{unknown_err}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unmarked_retired_backend_directories_fail_closed() {
        let base = scratch_dir("unmarked-retired");
        for (dir_name, backend_name) in [
            (".cow", "cow"),
            (".overlay", "overlay"),
            (".d6-shadow", "d6-shadow"),
        ] {
            // Alone: fails closed and refuses claim_root without writing marker.
            let alone = base.join(format!("alone-{backend_name}"));
            std::fs::create_dir_all(alone.join(dir_name)).expect("mkdir retired alone");
            let err = root_backend(&alone)
                .expect_err("retired dir alone must fail closed")
                .to_string();
            assert!(
                err.contains("retired") && err.contains(backend_name),
                "{err}"
            );
            assert!(claim_root(&alone, WorkspaceBackend::D6).is_err());
            assert!(!alone.join(BACKEND_MARKER).exists());

            // With sibling `.d6`: must still fail closed rather than falling back to D6.
            let with_d6 = base.join(format!("d6-{backend_name}"));
            std::fs::create_dir_all(with_d6.join(".d6")).expect("mkdir .d6");
            std::fs::create_dir_all(with_d6.join(dir_name)).expect("mkdir retired with .d6");
            let err = root_backend(&with_d6)
                .expect_err("retired dir with .d6 must fail closed")
                .to_string();
            assert!(
                err.contains("retired") && err.contains(backend_name),
                "{err}"
            );
        }
        // `.sources/` mirrors external MissionSources and is still valid without `.d6/`.
        let sources_only = base.join("sources-only");
        std::fs::create_dir_all(sources_only.join(".sources")).expect("mkdir .sources");
        assert_eq!(
            root_backend(&sources_only).expect("sources-only root_backend"),
            None
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
