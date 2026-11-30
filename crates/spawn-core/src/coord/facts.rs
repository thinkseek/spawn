//! The facts a mission has established, folded from its sealed handoffs:
//! what a [`ContextBundle`](super::ContextBundle) names by digest, and the
//! files those facts cite, which drift classification reads as `cited`.
//!
//! Only a sealed [`HandoffPacket`] holds facts: its evidence was read from
//! the commit its turn ended on, never taken on the worker's word, so every
//! fact folded here is verified. A fact is a record of its own (its digest
//! is over its canonical bytes), so the same claim with the same evidence
//! in two packets is one fact, and a set holds it once.

use std::collections::{BTreeMap, BTreeSet};

use super::digest::Sha256;
use super::error::CoordError;
use super::handoff::{Evidence, Fact, HandoffPacket};
use super::path::RepoPath;
use super::wire::Canonical;

/// Every fact of `packets`, by digest, each once.
pub fn fold_facts(packets: &[HandoffPacket]) -> Result<BTreeMap<Sha256, Fact>, CoordError> {
    let mut facts = BTreeMap::new();
    for fact in packets.iter().flat_map(|packet| &packet.facts) {
        facts.insert(fact.digest()?, fact.clone());
    }
    Ok(facts)
}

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
