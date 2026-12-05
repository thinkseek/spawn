//! The invariants a contract keeps that can be checked on paths alone,
//! checked on a sealed handoff before any gate runs: a candidate the gate
//! would refuse for one of them is refused at its report, with its worker
//! told why, not after a review and a gate run.
//!
//! - [`Invariant::ProtectedPathsUntouched`]: no touched path is under the
//!   protected list the contract names ([`ProtectedList`], the gate's own
//!   rule). A list that cannot be read is a refusal: nothing is protected
//!   by a list nobody has.
//! - [`Invariant::RegistryCoversFiles`]: every file the task added is in
//!   the feature registry (`docs/feature-map/registry.json`) of the commit,
//!   by `spawn features check`'s own rule ([`scan_coverage`]: a path or a
//!   glob names it, or the registry's boundary excludes it).
//! - [`Invariant::LeasesRespected`]: every touched path is under one of the
//!   task's leases.
//!
//! The other invariants (`BaseTestsKept`, `NoBuildTimeCode`) are the gate's.

use std::collections::BTreeSet;

use spawn_core::coord::{Invariant, RepoPath, Sha256, TaskContract};
use spawn_core::feature_coverage::{FeatureRegistry, InventoryEntry, scan_coverage};

use super::seal::CommitView;
use crate::coord_store::protected::ProtectedList;

/// Where the feature registry is in a source's tree.
pub(crate) const REGISTRY: &str = "docs/feature-map/registry.json";

/// What a commit holds as its feature registry: its bytes, or why they
/// are not there to read. A commit holding none, holding no regular file
/// there, or holding one larger than a seal reads is the worker's own
/// refusal ([`Violation::RegistryUnreadable`]); only the host failing to
/// read at all is an error ([`Sources::registry`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RegistryFile {
    /// The registry's bytes, as the commit holds them.
    Bytes(Vec<u8>),
    /// The commit holds no registry a seal can read: why.
    Unreadable(String),
}

/// Where the checks read what they read.
pub(crate) trait Sources {
    /// The bytes stored as `digest` (a protected list), verified; none when
    /// no store holds them.
    fn object(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String>;

    /// The feature registry in the commit's tree, or why the commit holds
    /// none to read. An error is the host's own (git, the store, a
    /// deadline), never what the commit holds.
    fn registry(&self) -> Result<RegistryFile, String>;
}

/// A broken invariant, with the paths that break it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Violation {
    /// Touched paths under the protected list `list`.
    Protected { list: Sha256, paths: Vec<RepoPath> },
    /// The protected list `list` could not be read.
    ProtectedListUnreadable { list: Sha256, why: String },
    /// Added files the registry does not name.
    Unregistered { paths: Vec<RepoPath> },
    /// The registry could not be read, and files were added.
    RegistryUnreadable { why: String },
    /// Touched paths under none of the task's leases.
    OutsideLeases { paths: Vec<RepoPath> },
}

/// `paths`, comma-separated, each in backquotes.
fn listed(paths: &[RepoPath]) -> String {
    paths
        .iter()
        .map(|path| format!("`{path}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Violation {
    /// What the worker is told.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Protected { list, paths } => format!(
                "it changes protected paths (list {list}): {}",
                listed(paths)
            ),
            Self::ProtectedListUnreadable { list, why } => {
                format!("its protected list {list} cannot be read ({why})")
            }
            Self::Unregistered { paths } => format!(
                "it adds files the feature registry (`{REGISTRY}`) does not name: {}",
                listed(paths)
            ),
            Self::RegistryUnreadable { why } => {
                format!("it adds files, and the feature registry cannot be read ({why})")
            }
            Self::OutsideLeases { paths } => format!(
                "it changes paths outside the task's leases: {}",
                listed(paths)
            ),
        }
    }
}

/// The paths of `touched` where `head` holds a leaf and `base` holds none
/// exactly there ([`CommitView::is_leaf`]): the files a task
/// added, a file where the base had a directory, or below what was a
/// symlink, among them. No file's bytes need be read to tell.
pub(crate) fn added(
    touched: &BTreeSet<RepoPath>,
    head: &impl CommitView,
    base: &impl CommitView,
) -> Result<BTreeSet<RepoPath>, String> {
    let mut added = BTreeSet::new();
    for path in touched {
        if head.is_leaf(path)? && !base.is_leaf(path)? {
            added.insert(path.clone());
        }
    }
    Ok(added)
}

/// The path-only invariants of `contract` that `touched` (and `added`, the
/// files among them the task added) break, in the contract's order. An
/// error is the host's own: the store or the mirror could not be read at
/// all, so no answer is given and the pass tries again. A list or a
/// registry read but not understood is a violation its worker is told of,
/// never an error.
pub(crate) fn check(
    contract: &TaskContract,
    touched: &BTreeSet<RepoPath>,
    added: &BTreeSet<RepoPath>,
    sources: &impl Sources,
) -> Result<Vec<Violation>, String> {
    let mut violations = Vec::new();
    for invariant in &contract.invariants {
        let found = match invariant {
            Invariant::ProtectedPathsUntouched { list } => protected(*list, touched, sources)?,
            Invariant::RegistryCoversFiles {} => registered(added, sources)?,
            Invariant::LeasesRespected {} => leased(contract, touched),
            Invariant::BaseTestsKept {} | Invariant::NoBuildTimeCode {} => None,
        };
        violations.extend(found);
    }
    Ok(violations)
}

fn protected(
    list: Sha256,
    touched: &BTreeSet<RepoPath>,
    sources: &impl Sources,
) -> Result<Option<Violation>, String> {
    // Only the read itself is the host's: a store that cannot answer at
    // all leaves the seal for a later pass.
    let Some(bytes) = sources.object(&list)? else {
        return Ok(Some(Violation::ProtectedListUnreadable {
            list,
            why: "no store holds it".to_string(),
        }));
    };
    let parsed = match ProtectedList::parse(&bytes) {
        Ok(parsed) => parsed,
        Err(why) => return Ok(Some(Violation::ProtectedListUnreadable { list, why })),
    };
    let paths: Vec<RepoPath> = touched
        .iter()
        .filter(|path| parsed.protects(path.as_str()))
        .cloned()
        .collect();
    Ok((!paths.is_empty()).then_some(Violation::Protected { list, paths }))
}

fn registered(
    added: &BTreeSet<RepoPath>,
    sources: &impl Sources,
) -> Result<Option<Violation>, String> {
    if added.is_empty() {
        return Ok(None);
    }
    let registry = match sources.registry()? {
        RegistryFile::Bytes(bytes) => serde_json::from_slice::<FeatureRegistry>(&bytes)
            .map_err(|error| format!("`{REGISTRY}` does not parse: {error}")),
        RegistryFile::Unreadable(why) => Err(why),
    };
    let registry = match registry {
        Ok(registry) => registry,
        Err(why) => return Ok(Some(Violation::RegistryUnreadable { why })),
    };
    // The very rule `spawn features check` applies (exact paths, globs and
    // the registry's own boundary), over the added files alone.
    let inventory: Vec<InventoryEntry> = added
        .iter()
        .map(|path| InventoryEntry {
            path: path.as_str().to_string(),
            tracked: true,
            size_bytes: 0,
            sha256: None,
        })
        .collect();
    let paths: Vec<RepoPath> = scan_coverage(&registry, &inventory, 0)
        .unassociated_files
        .iter()
        .filter_map(|wild| RepoPath::new(wild.path.as_str()).ok())
        .collect();
    Ok((!paths.is_empty()).then_some(Violation::Unregistered { paths }))
}

fn leased(contract: &TaskContract, touched: &BTreeSet<RepoPath>) -> Option<Violation> {
    let paths: Vec<RepoPath> = touched
        .iter()
        .filter(|path| !contract.leases.iter().any(|lease| lease.path.covers(path)))
        .cloned()
        .collect();
    (!paths.is_empty()).then_some(Violation::OutsideLeases { paths })
}
