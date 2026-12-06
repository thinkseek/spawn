//! What this host knows of main's landings ([`MainLandings`]): the
//! release-built `feature-landings.json` ([`crate::feature_landings`])
//! beside the coverage snapshot it serves, and the missions it speaks for
//! ([`MainFacts`]).
//!
//! A release triple — `registry.json`, `feature-coverage.json` and
//! `feature-landings.json` — is bound to one commit and one registry
//! SHA-256. [`MainLandings::of`] verifies that binding before exposing any
//! card commits; a mismatch reads as [`MainLandings::Unreadable`], so the
//! map never inherits main history from artifacts that do not describe the
//! same release.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use rustix::fd::OwnedFd;
use rustix::fs::{CWD, Mode, OFlags};
use rustix::io::Errno;
use serde_json::{Value, json};
use spawn_core::feature_coverage::{FeatureRegistry, SCHEMA_VERSION};

use crate::config::FeatureCoverageSource;
use crate::feature_inventory::ApiCoveragePayload;
use crate::feature_landings::{
    LANDINGS_FILE, Landings, MainCommit, normalized_deliverables, sha256_hex,
    validate_registry_deliverable_paths,
};

use super::spawn_repo::is_spawn_repo_mission_with;

/// Each card's first-parent commits of main, newest first.
pub(super) type CardCommits = BTreeMap<String, Vec<MainCommit>>;

/// The release landings one Spawn-repo mission may inherit: the card
/// commits keyed by card id, and the canonical deliverable sets the release
/// bound each card to. Both come from the same verified [`Landings`].
pub(super) struct MissionMain<'a> {
    pub(super) cards: &'a CardCommits,
    pub(super) deliverables: &'a BTreeMap<String, Vec<String>>,
}

/// Main's landings as this host can know them.
pub(super) enum MainLandings {
    /// The host reads a source tree, not a release snapshot: no
    /// release-built landings exist here.
    NoRelease,
    /// The release beside the coverage snapshot ships no landings file (it
    /// was built before releases carried one).
    NotInRelease {
        path: PathBuf,
    },
    /// The file is there and cannot be read or its release binding does not
    /// hold: the map reads the ledger alone and says why.
    Unreadable {
        path: PathBuf,
        error: String,
    },
    Read {
        path: PathBuf,
        landings: Landings,
    },
}

impl MainLandings {
    /// The landings beside `source`'s coverage snapshot, accepted only when
    /// the coverage snapshot and the sibling registry agree with the
    /// landings' commit and registry digest.
    ///
    /// The release directory is opened ONCE and pinned as a directory
    /// descriptor (the directory open deliberately follows the
    /// `current -> releases/<version>` symlink exactly once, pinning the
    /// resolved inode across an atomic upgrade). All three siblings are then
    /// opened from that single descriptor with `O_NOFOLLOW`, fstat-checked
    /// as regular files and read once, so a swapped symlink or a TOCTOU
    /// replacement cannot redirect any artifact.
    #[allow(clippy::too_many_lines)] // linear fail-closed triple load: one pinned dir fd plus three distinct open/read/bind arms
    pub(super) fn of(source: &FeatureCoverageSource) -> Self {
        let FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } = source else {
            return Self::NoRelease;
        };
        let landings_path = snapshot_path.with_file_name(LANDINGS_FILE);
        let registry_path = snapshot_path.with_file_name("registry.json");

        let Some(coverage_name) = snapshot_path.file_name() else {
            return Self::Unreadable {
                path: snapshot_path.clone(),
                error: format!(
                    "coverage snapshot path {} has no file name",
                    snapshot_path.display()
                ),
            };
        };
        // A snapshot path with no parent component (a bare file name) is
        // resolved against the current working directory.
        let release_dir = snapshot_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        let dir_fd = match rustix::fs::openat(
            CWD,
            release_dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            // No release directory at all: the landings file is absent too,
            // which is the pre-R4 "this release carries no landings" state.
            Err(Errno::NOENT) => {
                return Self::NotInRelease {
                    path: landings_path,
                };
            }
            Err(error) => {
                return Self::Unreadable {
                    path: snapshot_path.clone(),
                    error: format!("open release directory {}: {error}", release_dir.display()),
                };
            }
        };

        // Landings first: ENOENT is the optional-artifact arm; every other
        // open failure (ELOOP on a symlink, EACCES, …) fails closed.
        let landings_file = match open_release_file(&dir_fd, LANDINGS_FILE) {
            Ok(file) => file,
            Err(Errno::NOENT) => {
                return Self::NotInRelease {
                    path: landings_path,
                };
            }
            Err(error) => {
                let landings_display = landings_path.display().to_string();
                return Self::Unreadable {
                    path: landings_path,
                    error: format!(
                        "open release file {landings_display} through the pinned directory with \
                         O_NOFOLLOW: {error}; symlinks and non-regular entries are refused"
                    ),
                };
            }
        };
        let landings = match crate::feature_landings::read_from_file(landings_file, &landings_path)
        {
            Ok(landings) => landings,
            Err(error) => {
                return Self::Unreadable {
                    path: landings_path,
                    error,
                };
            }
        };

        // The coverage snapshot is a required triple member: any open failure
        // — including ENOENT or ELOOP — is Unreadable.
        let coverage_file = match open_release_file(&dir_fd, coverage_name) {
            Ok(file) => file,
            Err(error) => {
                return Self::Unreadable {
                    path: snapshot_path.clone(),
                    error: format!(
                        "release binding: coverage snapshot {} cannot be opened through the \
                         pinned release directory with O_NOFOLLOW: {error}",
                        snapshot_path.display()
                    ),
                };
            }
        };
        let coverage = match crate::feature_inventory::load_coverage_snapshot_from_file(
            coverage_file,
            snapshot_path,
        ) {
            Ok(coverage) => coverage,
            Err(error) => {
                return Self::Unreadable {
                    path: snapshot_path.clone(),
                    error: format!("release binding: coverage snapshot unreadable: {error}"),
                };
            }
        };

        // The sibling registry is required as a regular non-symlink file;
        // its bytes are read once and that same read is hashed and parsed.
        let registry_file = match open_release_file(&dir_fd, "registry.json") {
            Ok(file) => file,
            Err(error) => {
                return Self::Unreadable {
                    path: registry_path.clone(),
                    error: format!(
                        "release binding: sibling registry.json {} is required as a regular \
                         file opened with O_NOFOLLOW through the pinned release directory: \
                         {error}; a symlink (including a dangling one) is refused",
                        registry_path.display()
                    ),
                };
            }
        };
        let (registry, registry_sha) = match read_registry_binding(registry_file, &registry_path) {
            Ok(binding) => binding,
            Err(error) => {
                return Self::Unreadable {
                    path: registry_path,
                    error,
                };
            }
        };

        if let Err(error) = verify_release_binding(&landings, &coverage, &registry, &registry_sha) {
            return Self::Unreadable {
                path: landings_path,
                error,
            };
        }
        Self::Read {
            path: landings_path,
            landings,
        }
    }

    fn read_landings(&self) -> Option<&Landings> {
        match self {
            Self::Read { landings, .. } => Some(landings),
            Self::NoRelease | Self::NotInRelease { .. } | Self::Unreadable { .. } => None,
        }
    }

    /// The release commit the verified landings triple is bound to, when this
    /// host read a `Read` release. This is the authoritative server build
    /// head the `/api/features` payload exposes so the PWA can compare its
    /// cached bundle against the backend it talks to.
    pub(super) fn build_head(&self) -> Option<&str> {
        self.read_landings().map(|landings| landings.head.as_str())
    }

    /// What the answer says the map stands on: `state` and only the fields
    /// that state has.
    pub(super) fn json(&self) -> Value {
        match self {
            Self::NoRelease => json!({"state": "no_release"}),
            Self::NotInRelease { path } => {
                json!({"state": "not_in_release", "path": path.display().to_string()})
            }
            Self::Unreadable { path, error } => json!({
                "state": "unreadable",
                "path": path.display().to_string(),
                "error": error,
            }),
            Self::Read { path, landings } => json!({
                "state": "read",
                "path": path.display().to_string(),
                "head": landings.head,
                "cards": landings.cards.len(),
            }),
        }
    }
}

/// Open one named entry inside the pinned release directory as a file, never
/// following a symlink at the final component (`O_NOFOLLOW`). `O_NONBLOCK`
/// makes an open of a FIFO/special entry return immediately instead of
/// blocking until a writer appears; the caller's fstat regular-file check
/// then rejects the non-regular descriptor fail-closed (#462). The returned
/// [`std::fs::File`] owns the [`OwnedFd`]; the caller fstat-checks the
/// descriptor before reading. Shared by the release landings triple load and
/// the sibling `feature-truth.json` binding load in [`super::truth`].
pub(super) fn open_release_file(
    dir_fd: &OwnedFd,
    name: impl rustix::path::Arg,
) -> Result<std::fs::File, Errno> {
    let fd = rustix::fs::openat(
        dir_fd,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(std::fs::File::from(fd))
}

/// Fstat the opened registry descriptor (regular file only), read its bytes
/// once, hash them and parse them as a [`FeatureRegistry`] with the supported
/// schema. The digest is the exact byte string the binding compares.
fn read_registry_binding(
    mut file: std::fs::File,
    registry_path: &Path,
) -> Result<(FeatureRegistry, String), String> {
    let metadata = file.metadata().map_err(|error| {
        format!(
            "release binding: sibling registry.json {} stat failed: {error}",
            registry_path.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "release binding: sibling registry.json {} is not a regular file (symlinks, \
             directories and other non-regular entries are refused by O_NOFOLLOW)",
            registry_path.display()
        ));
    }
    let mut reg_bytes = Vec::new();
    file.read_to_end(&mut reg_bytes).map_err(|error| {
        format!(
            "release binding: read sibling registry.json {}: {error}",
            registry_path.display()
        )
    })?;
    let registry_sha = sha256_hex(&reg_bytes);
    let registry: FeatureRegistry = serde_json::from_slice(&reg_bytes).map_err(|error| {
        format!(
            "release binding: parse sibling registry.json {}: {error}",
            registry_path.display()
        )
    })?;
    if registry.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "release binding: sibling registry.json schema_version {} is not {SCHEMA_VERSION}",
            registry.schema_version
        ));
    }
    Ok((registry, registry_sha))
}

/// Verify the release triple — `registry.json`, `feature-coverage.json` and
/// `feature-landings.json` — describe one release, fail closed on any gap:
///
/// * the coverage snapshot's `snapshot_head` equals the landings' `head`;
/// * the coverage snapshot's `registry_sha256` equals the landings'
///   `registry_sha256`, and the digest of the registry bytes read through the
///   pinned descriptor equals both;
/// * every registry feature id is unique and every raw `files` path satisfies
///   the strict canonical grammar (no `./`, `//`, control characters, `.`/`..`
///   segments, drive prefix or backslash); every coverage feature id is unique;
/// * the registry, coverage features, landings cards and landings
///   deliverables share one feature id set;
/// * for every registry feature, its canonical normalized deliverable set
///   equals the list bound in the landings file.
///
/// Trust boundary: runtime/prebuilt mode has no git repository to re-derive
/// per-card commit-to-path provenance from. The map therefore trusts only the
/// checksummed build-time triple the release packager produced — the
/// SHA-256SUMS/digest chain (`registry_sha256` and the snapshot's
/// `snapshot_head`), the shared card id set and the canonical deliverable
/// lists — and the pinned `O_NOFOLLOW` opens make that triple the exact
/// bytes this process read. Any inconsistency reads as [`MainLandings::Unreadable`].
fn verify_release_binding(
    landings: &Landings,
    coverage: &ApiCoveragePayload,
    registry: &FeatureRegistry,
    registry_sha: &str,
) -> Result<(), String> {
    if coverage.snapshot_head.as_deref() != Some(landings.head.as_str()) {
        return Err(format!(
            "release binding: feature-coverage.json snapshot_head {} does not match \
             feature-landings.json head {}",
            coverage.snapshot_head.as_deref().unwrap_or("<absent>"),
            landings.head
        ));
    }
    if coverage.registry_sha256.as_deref() != Some(landings.registry_sha256.as_str()) {
        return Err(format!(
            "release binding: feature-coverage.json registry_sha256 {} does not match \
             feature-landings.json registry_sha256 {}",
            coverage.registry_sha256.as_deref().unwrap_or("<absent>"),
            landings.registry_sha256
        ));
    }
    if registry_sha != landings.registry_sha256 {
        return Err(format!(
            "release binding: sibling registry.json sha256 {registry_sha} does not match \
             feature-landings.json registry_sha256 {}",
            landings.registry_sha256
        ));
    }

    // Strict raw-path grammar and unique registry ids (Fix A/C): a malformed
    // or duplicated registry is an unreadable release, never a canonicalized
    // best effort.
    validate_registry_deliverable_paths(registry)
        .map_err(|error| format!("release binding: {error}"))?;

    // Duplicate coverage ids would survive a set equality and corrupt the
    // per-card join, so reject the multiplicity explicitly.
    let mut coverage_ids_seen = BTreeSet::new();
    for feature in &coverage.features {
        if !coverage_ids_seen.insert(feature.id.as_str()) {
            return Err(format!(
                "release binding: feature-coverage.json has duplicate feature id {:?}; \
                 feature ids must be unique",
                feature.id
            ));
        }
    }

    let registry_ids: BTreeSet<&str> = registry.features.iter().map(|f| f.id.as_str()).collect();
    let coverage_ids: BTreeSet<&str> = coverage.features.iter().map(|f| f.id.as_str()).collect();
    let card_ids: BTreeSet<&str> = landings.cards.keys().map(String::as_str).collect();
    let deliverable_ids: BTreeSet<&str> =
        landings.deliverables.keys().map(String::as_str).collect();
    if registry_ids != coverage_ids || registry_ids != card_ids || registry_ids != deliverable_ids {
        let describe = |ids: &BTreeSet<&str>| ids.iter().copied().collect::<Vec<_>>().join(", ");
        return Err(format!(
            "release binding: feature id sets differ across registry.json [{}], \
             feature-coverage.json [{}], feature-landings.json cards [{}] and \
             deliverables [{}]",
            describe(&registry_ids),
            describe(&coverage_ids),
            describe(&card_ids),
            describe(&deliverable_ids)
        ));
    }

    for feature in &registry.features {
        let expected = normalized_deliverables(&feature.files);
        let Some(actual) = landings.deliverables.get(&feature.id) else {
            // Unreachable after the key-set equality above, but fail closed.
            return Err(format!(
                "release binding: feature-landings.json has no deliverables entry for \
                 registry card {}",
                feature.id
            ));
        };
        if expected != *actual {
            return Err(format!(
                "release binding: card {} deliverables {actual:?} do not equal the canonical \
                 normalized set {expected:?} of its registry files",
                feature.id
            ));
        }
    }
    Ok(())
}

/// Main's landings for one answer: what this host read, and the missions
/// they speak for.
pub(super) struct MainFacts<'a> {
    pub(super) landings: &'a MainLandings,
    pub(super) by_mission: BTreeMap<i64, MissionMain<'a>>,
}

impl<'a> MainFacts<'a> {
    /// `landings` for `missions`: they speak for the missions tracking
    /// Spawn's own repository, whose registry the release built them from
    /// ([`is_spawn_repo_mission_with`]). Another project's mission never
    /// takes Spawn's commits.
    pub(super) fn of(
        missions: &[Value],
        landings: &'a MainLandings,
        canonical_spawn_repo: Option<&Path>,
    ) -> Self {
        let by_mission = match landings.read_landings() {
            Some(landings) => missions
                .iter()
                .filter(|mission| is_spawn_repo_mission_with(mission, canonical_spawn_repo))
                .filter_map(|mission| {
                    Some((
                        mission["id"].as_i64()?,
                        MissionMain {
                            cards: &landings.cards,
                            deliverables: &landings.deliverables,
                        },
                    ))
                })
                .collect(),
            None => BTreeMap::new(),
        };
        Self {
            landings,
            by_mission,
        }
    }
}
