//! The records a map is built from: a capability as the mapping names it
//! ([`Spec`]), its provenance sources ([`Source`]), an objective's landing
//! ([`Landing`]) and the facts read from the store ([`Facts`]).

use std::collections::BTreeMap;

use serde_json::Value;
use spawn_core::feature_coverage::FeatureVerificationSpec;

use super::main_landings::MissionMain;
use super::owner_landings::GatedFileLanding;

/// One capability as the mapping (or the backlog fallback) names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Spec {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) summary: Option<String>,
    /// Optional parent feature id defining explicit hierarchy.
    pub(super) parent: Option<String>,
    /// Capability classification (`domain`, `capability`, `initiative`,
    /// `slice`, `research-initiative`, `subsystem`).
    pub(super) kind: String,
    /// Optional lowercase tags for grouping and discovery.
    pub(super) tags: Vec<String>,
    /// Repo-relative normalized POSIX file paths (many-to-many across features).
    pub(super) files: Vec<String>,
    /// Typed feature-to-feature relations.
    pub(super) relations: Vec<Relation>,
    /// The native objectives whose records decide the capability's state.
    pub(super) objectives: Vec<u32>,
    /// Every provenance source the mapping names, native or external.
    pub(super) sources: Vec<Source>,
    /// Optional atomic verification specification declared on a registry node.
    #[allow(dead_code)]
    pub(super) verification: Option<FeatureVerificationSpec>,
}

/// One typed link from a capability to another capability in the same mission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Relation {
    pub(super) kind: String,
    pub(super) target: String,
    pub(super) label: Option<String>,
}

/// One place the work came from: a native record Spawn holds (an objective,
/// a mission, a task, a verification, a deploy) or an external reference (an
/// issue, a pull request, a person's request, a document). A source is an
/// identity and a link, never a status: the state still comes from the
/// records the native kinds point at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Source {
    pub(super) kind: String,
    /// The stable reference, canonical per kind: `objective:4/488`,
    /// `mission:7`, `task:544`, `verification:4/488`, `deploy:1234`, or
    /// `<kind>:<ref>` for an external source.
    pub(super) reference: String,
    pub(super) url: Option<String>,
    pub(super) title: Option<String>,
    /// The native record this source names, when its kind is one.
    pub(super) native: Option<Native>,
}

/// The native record behind a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Native {
    Objective { mission: i64, objective: u32 },
    Mission(i64),
    Task(i64),
    Verification { mission: i64, objective: u32 },
    Deploy(i64),
}

/// One objective's newest landing evidence.
pub(super) struct Landing {
    pub(super) objective: u32,
    pub(super) task: Option<i64>,
    pub(super) at_ms: i64,
    pub(super) kind: &'static str,
    pub(super) event: Option<i64>,
    pub(super) commit: Option<String>,
    pub(super) base: Option<String>,
}

/// The records a map is derived from.
pub(super) struct Facts<'a> {
    pub(super) landings: &'a [Value],
    pub(super) verifications: &'a [Value],
    /// The newest deploys of any outcome, in the display window.
    pub(super) deployments: &'a [Value],
    /// The newest successful deploy in the whole log, if any: the live
    /// anchor, which the display window does not bound.
    pub(super) anchor: Option<&'a Value>,
    pub(super) blockers: &'a [Value],
    /// Each mission's newest gated owner landing per repo file
    /// ([`owner_file_landings_of`](super::owner_landings::owner_file_landings_of)), keyed by mission id: what a capability
    /// that names no objective has landed.
    pub(super) owner_file_landings: &'a BTreeMap<i64, BTreeMap<String, GatedFileLanding>>,
    /// Each mission's release main-landing binding: the card commits and
    /// the canonical deliverable sets from the verified
    /// `feature-landings.json`, for the missions it speaks for
    /// ([`MainFacts`](super::main_landings::MainFacts)), keyed by mission
    /// id. A capability inherits a card's main history only when its active
    /// normalized files equal the card's bound deliverables; this is the
    /// other way a capability that names no objective lands.
    pub(super) main_landings: &'a BTreeMap<i64, MissionMain<'a>>,
}
