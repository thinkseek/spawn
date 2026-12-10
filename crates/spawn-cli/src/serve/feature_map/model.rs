//! The records a map is built from: a capability as the mapping names it
//! ([`Spec`]) and its provenance sources ([`Source`]).

use spawn_core::feature_coverage::FeatureVerificationSpec;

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
    pub(super) verification: Option<FeatureVerificationSpec>,
    /// Root intent clause ids this capability derives from (Rule ①).
    pub(super) derives_from: Vec<String>,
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
/// identity and a link, never a status.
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
