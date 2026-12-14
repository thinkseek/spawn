//! Host adapters: embedded `herdr-core` (`spawn-hc`) terminals, the pure D6 CAS
//! workspace store ([`LocalWorkspaceStore`] wrapping [`D6Workspace`]),
//! descriptor-safe reflink primitives, the local transcript archive, and the
//! filesystem view (`bwrap`) an engine without deny rules runs in.
//!
//! The Herdr and git adapters wrap external binaries (`spawn-hc`, `git`) and
//! apply uniform locale and error handling (`git` runs in the C locale via
//! [`git_command`]).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use spawn_core::id::{TerminalName, WorkspaceId};
use spawn_core::port::{KeyGuard, KeySendError, TerminalError};

pub mod agent_files;
pub mod archive_mask;
pub mod beneath;
pub mod cas_merkle;
pub mod checkpoint_policy;
pub mod container;
pub mod d6_bundle;
pub mod d6_layer0;
pub mod d6_workspace;
pub mod engine_view;
pub mod env_file;
pub mod git_border;
pub mod git_process;
pub mod herdr_core;
pub mod herdr_global;
pub mod herdr_witness;
pub mod home;
pub mod merkle_merge;
pub mod process;
pub mod reflink;
pub mod root;
#[cfg(any(test, feature = "testing"))]
pub mod scratch;
pub(crate) mod session_discovery;
pub mod systemd;
mod terminal_support;
pub mod transcripts;
pub mod tree_path;
pub mod watch;
pub mod workspace;
pub mod workspace_rules;

pub use archive_mask::CollectorMaskConfig;
pub use cas_merkle::{
    CasMerkleStore, D6RefKind, D6StoreError, GcFenceStatus, InMemoryRefLedger, LedgerRef,
    LedgerSnapshot, PublishRequest, PublishedSnapshot, ReconcileReport, RefLedger, RefsJournalLock,
    SnapshotRecord, TrackedSetPolicy, VerifiedCasObjects, bind_store_gc_fence, check_gc_fence,
    format_commit_body, reconcile_refs_journal, run_persistent_gc_for_ledger,
};
pub use checkpoint_policy::{
    CHECKPOINT_BUILD_CACHE_DIRS, CaptureCheckpointRequest, CapturedVerifiableCheckpoint,
    CheckpointCandidate, CheckpointDrillReport, CheckpointExclusionReason, CheckpointForkOutcome,
    CheckpointIntegrity, CheckpointRollbackOutcome, CheckpointSelection, CheckpointTaskContext,
    CheckpointVerification, DamagedCheckpoint, ExcludedCheckpointEntry, IncludedUntrackedFile,
    MaterializedVerification, TrackedDiffKind, TrackedFileDiff, VerifiableCheckpointManifest,
    VerificationProgressItem, VerificationStepStatus, capture_verifiable_checkpoint,
    classify_build_or_cache_path, contains_credential_material, fork_branch_from_checkpoint,
    is_cachedir_tagged, is_credential_path, rollback_branch_non_destructive,
    run_checkpoint_restore_drill, select_valid_checkpoint, verify_checkpoint_migration_ready,
    verify_materialized_workspace,
};
pub use container::{BwrapCapability, ContainerEnv, detect_container, probe_bwrap};
pub use d6_bundle::{BundleDrillReport, LocalOnlyLargeFile, verify_bundle_snapshot_roundtrip};
pub use d6_layer0::{
    ExistingDestPolicy, Layer0Options, audit_export_attributes, materialize_layer0,
    materialize_workspace_from_tree,
};
pub use d6_workspace::D6Workspace;
pub use engine_view::{
    BwrapView, ContainerView, ExtraMount, HomeIsolation, HostInheritMode, ViewConfig,
};
pub use git_border::{BorderRefTarget, GitBorderAdapter};
pub use git_process::git_command;
#[cfg(any(test, feature = "testing"))]
pub use git_process::test_git_command;
pub use herdr_core::{DEFAULT_SESSION, HerdrCoreHost, HerdrPool, MAX_SHARDS};
pub use herdr_global::{HerdrDiscoveryEnv, HerdrGlobalClient};
pub use merkle_merge::{
    ConflictKind, ConflictLabels, MergeBaseError, MergeDriver, MergeOptions, MergeShadowOutcome,
    MergeSnapshotSpec, ShadowOracleSummary, build_merge_snapshot, classify_shadow_merge,
    merge_snapshots, merge_text_3way, merge_trees, predict_conflicts, validate_single_merge_base,
};
pub use process::{current_uid, open_lock_nofollow, undumpable};
pub use reflink::{CloneKind, clone_or_copy, reflink_file, reflink_supported};
pub use root::canonical_root;
#[cfg(any(test, feature = "testing"))]
pub use scratch::Scratch;
pub use terminal_support::TerminalHostEnv;
pub use transcripts::{LocalTranscriptArchive, TRANSCRIPT_DIRECTORY};
pub use watch::InotifyWatch;
pub use workspace::{
    BACKEND_MARKER, BackendNameError, D6StoreOptions, DynRefLedger, LocalWorkspaceStore,
    RETIRED_BACKEND_NAMES, WorkspaceBackend, claim_root, root_backend,
};
pub use workspace_rules::{
    DEFAULT_MAX_FILE_BYTES, ENGINE_RUNTIME_FILES, MAIN_COPIES, SET_ASIDE_FILES, SET_ASIDE_WAITS,
    has_conflict_block, has_conflict_block_sized, names_files_outside_git,
};

/// The terminal host of this machine Spawn runs on: embedded `herdr-core`
/// (`spawn-hc`) single host or sharded pool.
pub enum LocalTerminalHost {
    /// Embedded `herdr-core` daemon host (`spawn-hc`, default).
    HerdrCore(HerdrCoreHost),
    /// Sharded pool of embedded `herdr-core` daemon hosts (`spawn-hc`).
    HerdrPool(HerdrPool),
}

impl LocalTerminalHost {
    /// The same host, reading, restoring and replacing every file below
    /// `projects` through it.
    #[must_use]
    pub fn with_files_beneath(self, projects: beneath::Beneath) -> Self {
        match self {
            Self::HerdrCore(host) => Self::HerdrCore(host.with_files_beneath(projects)),
            Self::HerdrPool(pool) => Self::HerdrPool(pool.with_files_beneath(projects)),
        }
    }

    fn inner(&self) -> &dyn spawn_core::port::TerminalHost {
        match self {
            Self::HerdrCore(host) => host,
            Self::HerdrPool(pool) => pool,
        }
    }
}

impl spawn_core::port::TerminalHost for LocalTerminalHost {
    fn start(&self, launch: &spawn_core::port::Launch) -> Result<(), TerminalError> {
        self.inner().start(launch)
    }

    fn stage_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        self.inner().stage_text(terminal, workspace, text)
    }

    fn submit_staged(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        self.inner().submit_staged(terminal, workspace)
    }

    fn submit_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        self.inner().submit_text(terminal, workspace, text)
    }

    fn send_keys(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError> {
        self.inner().send_keys(terminal, workspace, keys)
    }

    fn is_alive(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError> {
        self.inner().is_alive(terminal, workspace)
    }

    fn server_alive(&self) -> bool {
        self.inner().server_alive()
    }

    fn server(&self) -> spawn_core::port::ServerSeen {
        self.inner().server()
    }

    fn runner(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<spawn_core::port::Runner, TerminalError> {
        self.inner().runner(terminal, workspace)
    }

    fn runners(
        &self,
        terminals: &[(TerminalName, WorkspaceId)],
    ) -> Result<Vec<(TerminalName, spawn_core::port::Runner)>, TerminalError> {
        self.inner().runners(terminals)
    }

    fn capture_tail(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        self.inner().capture_tail(terminal, workspace, lines)
    }

    fn capture_snapshot(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Option<spawn_core::tui::TuiSnapshot>, TerminalError> {
        self.inner().capture_snapshot(terminal, workspace)
    }

    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &spawn_core::tui::KeyChordSequence,
        expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        self.inner()
            .send_key_chords(terminal, workspace, keys, expected_guard)
    }

    fn read_from(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError> {
        self.inner().read_from(workspace, path, offset)
    }

    fn file_length(
        &self,
        workspace: &WorkspaceId,
        path: &str,
    ) -> Result<Option<u64>, TerminalError> {
        self.inner().file_length(workspace, path)
    }

    fn list_dirs(&self, workspace: &WorkspaceId, dir: &str) -> Result<Vec<String>, TerminalError> {
        self.inner().list_dirs(workspace, dir)
    }

    fn list_dirs_up_to(
        &self,
        workspace: &WorkspaceId,
        dir: &str,
        limit: usize,
    ) -> Result<Vec<String>, TerminalError> {
        self.inner().list_dirs_up_to(workspace, dir, limit)
    }

    fn write_new(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, TerminalError> {
        self.inner().write_new(workspace, path, bytes)
    }

    fn replace_grown(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
        current: &[u8],
    ) -> Result<bool, TerminalError> {
        self.inner().replace_grown(workspace, path, bytes, current)
    }

    fn terminate(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        self.inner().terminate(terminal, workspace)
    }

    fn terminate_waits(&self) -> bool {
        self.inner().terminate_waits()
    }

    fn agent(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Option<spawn_core::port::AgentReading>, TerminalError> {
        self.inner().agent(terminal, workspace)
    }

    fn agent_changes(&self) -> Vec<TerminalName> {
        self.inner().agent_changes()
    }
}
