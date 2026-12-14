//! The facts a mission has established, by digest: what a

use std::collections::{BTreeMap, BTreeSet};

use super::digest::Sha256;
use super::handoff::{Evidence, Fact};
use super::path::RepoPath;

/// The digests of `facts`, as a bundle names them.
pub fn fact_digests(facts: &BTreeMap<Sha256, Fact>) -> BTreeSet<Sha256> {
    facts.keys().copied().collect()
}

/// The facts of `facts` whose evidence is a file, each with that file: the
pub fn cited(facts: &BTreeMap<Sha256, Fact>) -> BTreeMap<Sha256, RepoPath> {
    facts
        .iter()
        .filter_map(|(digest, fact)| match &fact.evidence {
            Evidence::Blob { path, .. } => Some((*digest, path.clone())),
            Evidence::Test { .. } | Evidence::Check { .. } => None,
        })
        .collect()
}
