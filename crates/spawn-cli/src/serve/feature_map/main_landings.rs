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
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use spawn_core::feature_coverage::{FeatureRegistry, SCHEMA_VERSION};

use crate::config::FeatureCoverageSource;
use crate::feature_landings::{
    LANDINGS_FILE, Landings, MainCommit, normalized_deliverables, sha256_hex,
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
    pub(super) fn of(source: &FeatureCoverageSource) -> Self {
        let FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } = source else {
            return Self::NoRelease;
        };
        let path = snapshot_path.with_file_name(LANDINGS_FILE);
        if std::fs::symlink_metadata(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Self::NotInRelease { path };
        }
        let landings = match crate::feature_landings::read(&path) {
            Ok(landings) => landings,
            Err(error) => return Self::Unreadable { path, error },
        };
        if let Err(error) = verify_release_binding(snapshot_path, &landings) {
            return Self::Unreadable { path, error };
        }
        Self::Read { path, landings }
    }

    fn read_landings(&self) -> Option<&Landings> {
        match self {
            Self::Read { landings, .. } => Some(landings),
            Self::NoRelease | Self::NotInRelease { .. } | Self::Unreadable { .. } => None,
        }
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

/// Verify the release triple — `registry.json`, `feature-coverage.json` and
/// `feature-landings.json` — describe one release, fail closed on any gap:
///
/// * the coverage snapshot's `snapshot_head` equals the landings' `head`;
/// * the coverage snapshot's `registry_sha256` equals the landings'
///   `registry_sha256`;
/// * the sibling `registry.json` EXISTS as a regular, non-symlink file (a
///   missing file, a dangling symlink, a directory or an unreadable file is
///   `Unreadable`, never an optional artifact); its bytes are read ONCE and
///   that same read is hashed, parsed as [`FeatureRegistry`] and cross-checked
///   (no TOCTOU double read);
/// * the registry, coverage features, landings cards and landings
///   deliverables share one feature id set;
/// * for every registry feature, its canonical normalized deliverable set
///   equals the list bound in the landings file.
///
/// The coverage snapshot is parsed with the same strict loader the serve
/// layer uses, so a malformed binding field fails closed here too.
fn verify_release_binding(snapshot_path: &Path, landings: &Landings) -> Result<(), String> {
    let coverage = crate::feature_inventory::load_coverage_snapshot(snapshot_path)
        .map_err(|error| format!("release binding: coverage snapshot unreadable: {error}"))?;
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

    let registry_path = snapshot_path.with_file_name("registry.json");
    // Lstat the final component: a missing sibling and a symlink — including
    // a dangling one — are both broken release triples. The release packager
    // stages registry.json as a regular 0644 file, so refusing symlinks here
    // is the fail-closed choice and closes a swap race.
    let registry_meta = std::fs::symlink_metadata(&registry_path).map_err(|error| {
        format!(
            "release binding: sibling registry.json {} is required as a regular file: {error}",
            registry_path.display()
        )
    })?;
    if !registry_meta.file_type().is_file() {
        return Err(format!(
            "release binding: sibling registry.json {} is not a regular file (symlinks, \
             directories and other non-regular entries are refused)",
            registry_path.display()
        ));
    }
    // One read for every downstream use: the digest binds these exact bytes,
    // the registry parse and the per-card cross-checks all derive from them.
    let reg_bytes = std::fs::read(&registry_path).map_err(|error| {
        format!(
            "release binding: read sibling registry.json {}: {error}",
            registry_path.display()
        )
    })?;
    let registry_sha = sha256_hex(&reg_bytes);
    if registry_sha != landings.registry_sha256 {
        return Err(format!(
            "release binding: sibling registry.json sha256 {registry_sha} does not match \
             feature-landings.json registry_sha256 {}",
            landings.registry_sha256
        ));
    }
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
