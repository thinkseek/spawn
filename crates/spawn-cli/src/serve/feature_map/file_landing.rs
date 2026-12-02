//! The landing of a capability that names no objective ([`FileLanding`]):
//! the newest change to its deliverable files, through the gate or on main
//! ([`file_landing_of`]).

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::feature_landings::{MainCommit, deliverable_files, normalized_deliverables};

use super::model::{Facts, Spec};
use super::owner_landings::GatedFileLanding;
use super::source_rows::push_source;
use super::values::{cut, first_line, short, text};

/// Where Spawn's own commits and pull requests are read.
const SPAWN_GITHUB: &str = "https://github.com/thinkseek/spawn";

/// The newest landing of a capability's deliverable files.
#[derive(Debug, Clone, Copy)]
pub(super) enum FileLanding<'a> {
    /// A gated owner landing (`spawn mission push`) whose window touched one
    /// of them: the factory's record.
    Gated(&'a GatedFileLanding),
    /// The newest first-parent commit of main that touched one of them, and
    /// how many did: the release-built `feature-landings.json`.
    Main {
        newest: &'a MainCommit,
        commits: usize,
    },
}

impl FileLanding<'_> {
    /// When it landed on main.
    pub(super) fn at_ms(self) -> i64 {
        match self {
            Self::Gated(landing) => landing.at_ms,
            Self::Main { newest, .. } => newest.at_ms,
        }
    }

    /// The landing as a sentence names it.
    fn name(self) -> String {
        match self {
            Self::Gated(landing) => {
                format!("gated owner landing {}", short(&json!(landing.commit)))
            }
            Self::Main { newest, .. } => {
                let pr = newest
                    .pr
                    .map_or_else(String::new, |pr| format!(" (PR #{pr})"));
                format!("commit {}{pr} on main", short(&json!(newest.sha)))
            }
        }
    }

    /// The honest gap of a capability its files landed: they reached main,
    /// and no objective's verification says anybody checked them.
    pub(super) fn unverified_gap(self) -> Value {
        let request = match self {
            Self::Gated(landing) => landing
                .request
                .map_or_else(String::new, |request| format!(" (request {request})")),
            Self::Main { .. } => String::new(),
        };
        json!({
            "kind": "unverified",
            "objectives": [],
            "detail": format!(
                "last changed by {}{request}; no objective verification is recorded for it",
                self.name()
            ),
        })
    }

    /// The gap of a landing no successful deploy came after.
    pub(super) fn not_deployed_gap(self) -> Value {
        json!({
            "kind": "not_deployed",
            "objectives": [],
            "detail": format!("{} landed after the newest successful deploy", self.name()),
        })
    }

    /// Add the landing's evidence and provenance: the landing beside the
    /// objective landings, its time as the newest, and its records as
    /// linked sources.
    pub(super) fn add_to(self, sources: &mut Vec<Value>, evidence: &mut Value) {
        let mut seen: BTreeSet<String> = sources
            .iter()
            .map(|source| text(&source["ref"]).to_string())
            .collect();
        let landing = match self {
            Self::Gated(landing) => {
                let commit = short(&json!(landing.commit));
                push_source(
                    sources,
                    &mut seen,
                    json!({
                        "kind": "owner-landing",
                        "ref": format!("owner-landing:{}", landing.event),
                        "url": Value::Null,
                        "title": landing.reason.as_deref().map_or_else(
                            || format!("gated owner landing {commit}"),
                            |reason| format!("gated owner landing {commit}: {}", first_line(reason)),
                        ),
                        "native": true,
                        "linked": true,
                    }),
                );
                push_source(
                    sources,
                    &mut seen,
                    json!({
                        "kind": "commit",
                        "ref": format!("commit:{}", landing.commit),
                        "url": Value::Null,
                        "title": format!("landed by gated owner landing (event {})", landing.event),
                        "native": false,
                        "linked": true,
                    }),
                );
                json!({
                    "kind": "owner_landing",
                    "objective": Value::Null,
                    "task": Value::Null,
                    "event": landing.event,
                    "at_ms": landing.at_ms,
                    "commit": landing.commit,
                    "base": Value::Null,
                    "request": landing.request,
                    "reason": landing.reason.as_deref().map_or(Value::Null, |reason| cut(&json!(reason))),
                })
            }
            Self::Main { newest, commits } => {
                push_source(
                    sources,
                    &mut seen,
                    json!({
                        "kind": "commit",
                        "ref": format!("commit:{}", newest.sha),
                        "url": format!("{SPAWN_GITHUB}/commit/{}", newest.sha),
                        "title": format!(
                            "the newest of {commits} commits on main to change its files"
                        ),
                        "native": false,
                        "linked": true,
                    }),
                );
                if let Some(pr) = newest.pr {
                    push_source(
                        sources,
                        &mut seen,
                        json!({
                            "kind": "pr",
                            "ref": format!("pr:{pr}"),
                            "url": format!("{SPAWN_GITHUB}/pull/{pr}"),
                            "title": "merged on main",
                            "native": false,
                            "linked": true,
                        }),
                    );
                }
                json!({
                    "kind": "main_commit",
                    "objective": Value::Null,
                    "task": Value::Null,
                    "event": Value::Null,
                    "at_ms": newest.at_ms,
                    "commit": newest.sha,
                    "base": Value::Null,
                    "pr": newest.pr,
                    "commits": commits,
                })
            }
        };
        if let Some(fields) = evidence.as_object_mut() {
            if let Some(landings) = fields.get_mut("landings").and_then(Value::as_array_mut) {
                landings.push(landing);
            }
            fields.insert("newest_landing_at_ms".to_string(), json!(self.at_ms()));
        }
    }
}

/// The newest landing of a capability that names no objective, over its
/// deliverable files ([`deliverable_files`]): its mission's gated owner
/// landings and main's first-parent commits, whichever is newer (the gate's
/// record when both are one moment). A capability that names objectives
/// lands by them; a domain (rolled up from its children,
/// [`roll_up_domains`](super::rollup::roll_up_domains)) and a research
/// initiative (research, not a deliverable) have none.
pub(super) fn file_landing_of<'a>(
    spec: &Spec,
    mission_id: i64,
    facts: &Facts<'a>,
) -> Option<FileLanding<'a>> {
    if !spec.objectives.is_empty() || spec.kind == "domain" || spec.kind == "research-initiative" {
        return None;
    }
    let gated = facts
        .owner_file_landings
        .get(&mission_id)
        .and_then(|landings| {
            deliverable_files(&spec.files)
                .into_iter()
                .filter_map(|path| landings.get(path))
                .max_by_key(|landing| (landing.at_ms, landing.event))
        })
        .map(FileLanding::Gated);
    // The local mission card's active deliverables, canonicalized with the
    // same rule the release builder used for the registry card. A card
    // with no files has no provable deliverable set and never inherits
    // main history.
    let active_deliverables = normalized_deliverables(&spec.files);
    let main = if active_deliverables.is_empty() {
        None
    } else {
        facts
            .main_landings
            .get(&mission_id)
            .and_then(|mission_main| {
                // The reused card id must be bound to exactly these
                // deliverables: a release card id reused by a local mission with
                // different files is a different capability and must not inherit
                // the release's main commits. The deliverable check precedes the
                // commit lookup.
                if mission_main.deliverables.get(&spec.id) != Some(&active_deliverables) {
                    return None;
                }
                let commits = mission_main.cards.get(&spec.id)?;
                Some(FileLanding::Main {
                    newest: commits.first()?,
                    commits: commits.len(),
                })
            })
    };
    match (gated, main) {
        (Some(gated), Some(main)) if main.at_ms() > gated.at_ms() => Some(main),
        (Some(gated), _) => Some(gated),
        (None, main) => main,
    }
}
