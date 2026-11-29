//! [`predict_conflicts`]: the conflicts a three-way merge would report,
//! found without writing anything. Drift classification probes each open
//! task this way whenever main moves, so the probe must not grow the
//! persistent CAS, which [`merge_trees`] writes every merged tree and blob
//! into. It runs that same engine with its output kept in memory
//! ([`MergeOutput::Memory`]), so the prediction and the merge cannot
//! disagree.
//!
//! [`merge_trees`]: super::merge_trees

use std::collections::HashMap;

use spawn_cas::Digest;

use super::{MergeConflict, MergeOptions, MergeOutput, merge_three_way, trivial_merge};
use crate::cas_merkle::{CasMerkleStore, D6StoreError};

/// The conflicts [`merge_trees`](super::merge_trees) reports for the same
/// arguments, kinds and details included, found without writing to the
/// store: every tree and blob the merge makes is hashed in memory and
/// dropped with the call. Subtrees two sides agree on are never read, and a
/// path two of whose three entries are equal is settled without reading a
/// blob, so only the paths both sides changed are read and merged in memory
/// ([`merge_text_3way`](super::merge_text_3way)). When pass 1 meets a
/// deleted or colliding path, the exact-rename pass lists the trees whole,
/// as the merge does.
pub fn predict_conflicts(
    store: &CasMerkleStore,
    base_tree: &Digest,
    main_tree: &Digest,
    branch_tree: &Digest,
    options: &MergeOptions,
) -> Result<Vec<MergeConflict>, D6StoreError> {
    if trivial_merge(base_tree, main_tree, branch_tree).is_some() {
        return Ok(Vec::new());
    }
    let merged = merge_three_way(
        store,
        base_tree,
        main_tree,
        branch_tree,
        options,
        MergeOutput::Memory(HashMap::new()),
    )?;
    Ok(merged.conflicts)
}

#[cfg(test)]
mod tests;
