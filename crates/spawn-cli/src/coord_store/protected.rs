//! Re-export of [`spawn_core::coord::ProtectedList`] and shared CAS loaders so
//! coordination CLI, delivery checks, integration, and stateless chain verification
//! share one implementation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use spawn_core::coord::{Invariant, Sha256, TaskContract};

pub(crate) use spawn_core::coord::ProtectedList;

use super::cas::ContextCas;

pub(crate) fn contract_protected_digests<'a>(
    contracts: impl IntoIterator<Item = &'a TaskContract>,
) -> BTreeSet<Sha256> {
    contracts
        .into_iter()
        .flat_map(|c| c.invariants.iter())
        .filter_map(|inv| match inv {
            Invariant::ProtectedPathsUntouched { list } => Some(*list),
            _ => None,
        })
        .collect()
}

fn load_from_cas(cas: &ContextCas, digest: &Sha256) -> Result<(ProtectedList, String), String> {
    let bytes = cas
        .get(digest)?
        .ok_or_else(|| format!("protected list {digest} is missing from CAS"))?;
    let actual = Sha256::of(&bytes);
    if actual != *digest {
        return Err(format!(
            "protected list {digest} hashes to {actual} in context CAS"
        ));
    }
    let parsed = ProtectedList::parse(&bytes)
        .map_err(|e| format!("protected list {digest} invalid: {e}"))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("protected list {digest} is not valid UTF-8"))?;
    Ok((parsed, text))
}

pub(crate) fn load_texts_for_contracts<'a>(
    cas: &ContextCas,
    contracts: impl IntoIterator<Item = &'a TaskContract>,
) -> Result<BTreeMap<Sha256, String>, String> {
    let mut out = BTreeMap::new();
    for digest in contract_protected_digests(contracts) {
        let (_, text) = load_from_cas(cas, &digest)?;
        out.insert(digest, text);
    }
    Ok(out)
}

pub(crate) fn load_lists_for_contract(
    cas_root: &Path,
    contract: &TaskContract,
) -> Result<BTreeMap<Sha256, ProtectedList>, String> {
    let needed = contract_protected_digests([contract]);
    let mut loaded = BTreeMap::new();
    if needed.is_empty() {
        return Ok(loaded);
    }
    let cas = ContextCas::open(cas_root)?;
    for digest in needed {
        let (parsed, _) = load_from_cas(&cas, &digest)?;
        loaded.insert(digest, parsed);
    }
    Ok(loaded)
}
