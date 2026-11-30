//! What this host knows of main's landings ([`MainLandings`]): the
//! release-built `feature-landings.json` ([`crate::feature_landings`])
//! beside the coverage snapshot it serves, and the missions it speaks for
//! ([`MainFacts`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::config::FeatureCoverageSource;
use crate::feature_landings::{LANDINGS_FILE, Landings, MainCommit};

use super::spawn_repo::is_spawn_repo_mission_with;

/// Each card's first-parent commits of main, newest first.
pub(super) type CardCommits = BTreeMap<String, Vec<MainCommit>>;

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
    /// The file is there and cannot be read: the map reads the ledger alone
    /// and says why.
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
    /// The landings beside `source`'s coverage snapshot.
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
        match crate::feature_landings::read(&path) {
            Ok(landings) => Self::Read { path, landings },
            Err(error) => Self::Unreadable { path, error },
        }
    }

    fn cards(&self) -> Option<&CardCommits> {
        match self {
            Self::Read { landings, .. } => Some(&landings.cards),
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

/// Main's landings for one answer: what this host read, and the missions
/// they speak for.
pub(super) struct MainFacts<'a> {
    pub(super) landings: &'a MainLandings,
    pub(super) by_mission: BTreeMap<i64, &'a CardCommits>,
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
        let by_mission = landings
            .cards()
            .map(|cards| {
                missions
                    .iter()
                    .filter(|mission| is_spawn_repo_mission_with(mission, canonical_spawn_repo))
                    .filter_map(|mission| Some((mission["id"].as_i64()?, cards)))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            landings,
            by_mission,
        }
    }
}
