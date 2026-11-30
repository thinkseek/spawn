//! The facts a mission has established, by digest: what a
//! [`ContextBundle`](super::ContextBundle) names ([`fact_digests`]), and the
//! files those facts cite, which drift classification reads as `cited`
//! ([`cited`]).
//!
//! Only a sealed [`HandoffPacket`](super::HandoffPacket) holds facts: its
//! evidence was read from the commit its turn ended on, never taken on the
//! worker's word. A fact is a record of its own (its digest is over its
//! canonical bytes), so the same claim with the same evidence in two
//! packets is one fact. Which of a mission's facts a bundle names, and in
//! what order they are kept under its cap, is the CLI's
//! (`coord_cli::bundle::ranked_facts`).

use std::collections::{BTreeMap, BTreeSet};

use super::digest::Sha256;
use super::handoff::{Evidence, Fact};
use super::path::RepoPath;

/// The digests of `facts`, as a bundle names them.
pub fn fact_digests(facts: &BTreeMap<Sha256, Fact>) -> BTreeSet<Sha256> {
    facts.keys().copied().collect()
}

/// The facts of `facts` whose evidence is a file, each with that file: the
/// `cited` input of [`classify`](super::classify()). A move of main that
/// changes one of these files makes the fact stale, whatever its claim.
pub fn cited(facts: &BTreeMap<Sha256, Fact>) -> BTreeMap<Sha256, RepoPath> {
    facts
        .iter()
        .filter_map(|(digest, fact)| match &fact.evidence {
            Evidence::Blob { path, .. } => Some((*digest, path.clone())),
            Evidence::Test { .. } | Evidence::Check { .. } => None,
        })
        .collect()
}
