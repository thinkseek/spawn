//! Host adapters: embedded `herdr-core` (`spawn-hc`) terminals, the pure D6 CAS
//! workspace store ([`LocalWorkspaceStore`] wrapping [`D6Workspace`]),
//! descriptor-safe reflink primitives, the local transcript archive, and the
//! filesystem view (`bwrap`) an engine without deny rules runs in.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use spawn_core::id::{TerminalName, WorkspaceId};
use spawn_core::port::TerminalError;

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
pub mod reload;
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
    check_gc_fence_with, format_commit_body, reconcile_refs_journal, run_persistent_gc_for_ledger,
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
pub use d6_layer0::{ExistingDestPolicy, Layer0Options, materialize_layer0};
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
    ConflictKind, ConflictLabels, MergeBaseError, MergeDriver, MergeOptions, merge_snapshots,
    merge_text_3way, merge_trees, predict_conflicts,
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
    /// The same host, reading, restoring and replacing every file below `projects` through it.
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
    terminal_support::delegate_terminal_host_terminal_ops!(|self, _t| self.inner());
    terminal_support::delegate_terminal_host_file_ops!(|self| self.inner());

    fn server_alive(&self) -> bool {
        self.inner().server_alive()
    }

    fn server(&self) -> spawn_core::port::ServerSeen {
        self.inner().server()
    }

    fn runners(
        &self,
        terminals: &[(TerminalName, WorkspaceId)],
    ) -> Result<Vec<(TerminalName, spawn_core::port::Runner)>, TerminalError> {
        self.inner().runners(terminals)
    }

    fn terminate_waits(&self) -> bool {
        self.inner().terminate_waits()
    }

    fn agent_changes(&self) -> Vec<TerminalName> {
        self.inner().agent_changes()
    }
}
