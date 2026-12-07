//! Cross-feature structure ([`validate_graph`]): no self-links, no dangling
//! targets, no cycles.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::model::Spec;

/// Mission-level graph summary over the capabilities' hierarchy, typed links,
/// and indexed repo files (highlighting files shared by more than one feature).
pub(super) fn graph_summary(specs: &[Spec]) -> Value {
    let mut relations_total: usize = 0;
    let mut file_owners: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut hierarchy_roots: Vec<&str> = Vec::new();
    for spec in specs {
        relations_total += spec.relations.len();
        if spec.parent.is_none() {
            hierarchy_roots.push(&spec.id);
        }
        for file in &spec.files {
            file_owners.entry(file.as_str()).or_default().push(&spec.id);
        }
    }
    let files_indexed = file_owners.len();
    let mut shared_files = Map::new();
    for (file, mut owners) in file_owners {
        if owners.len() > 1 {
            owners.sort_unstable();
            owners.dedup();
            shared_files.insert(
                file.to_string(),
                Value::Array(
                    owners
                        .into_iter()
                        .map(|owner| Value::String(owner.to_string()))
                        .collect(),
                ),
            );
        }
    }
    json!({
        "relations_total": relations_total,
        "files_indexed": files_indexed,
        "shared_files": shared_files,
        "hierarchy_roots": hierarchy_roots,
    })
}

/// Cross-feature structural validation:
/// - Refuse self-links (`parent == id` or `relation.target == id`).
/// - Refuse dangling `parent` and `relation.target` references.
/// - Refuse cycles in `parent`, `depends_on`, and `contains` edges.
pub(super) fn validate_graph(specs: &[Spec], ids: &BTreeSet<String>) -> Result<(), String> {
    let mut parent_edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut depends_edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut contains_edges: BTreeMap<&str, Vec<&str>> = BTreeMap::new();

    for spec in specs {
        if let Some(parent) = &spec.parent {
            if parent == &spec.id {
                return Err(format!("feature `{}` cannot be its own parent", spec.id));
            }
            if !ids.contains(parent) {
                return Err(format!(
                    "feature `{}` names unknown parent `{parent}`",
                    spec.id
                ));
            }
            parent_edges
                .entry(spec.id.as_str())
                .or_default()
                .push(parent.as_str());
        }
        for relation in &spec.relations {
            if relation.target == spec.id {
                return Err(format!(
                    "feature `{}` cannot link `{}` to itself",
                    spec.id, relation.kind
                ));
            }
            if !ids.contains(&relation.target) {
                return Err(format!(
                    "feature `{}` relation `{}` names unknown target `{}`",
                    spec.id, relation.kind, relation.target
                ));
            }
            match relation.kind.as_str() {
                "depends_on" => depends_edges
                    .entry(spec.id.as_str())
                    .or_default()
                    .push(relation.target.as_str()),
                "contains" => contains_edges
                    .entry(spec.id.as_str())
                    .or_default()
                    .push(relation.target.as_str()),
                _ => {}
            }
        }
    }

    detect_cycle(&parent_edges, "parent")?;
    detect_cycle(&depends_edges, "depends_on")?;
    detect_cycle(&contains_edges, "contains")?;
    Ok(())
}

/// Three-color DFS cycle detector over directed feature edges.
fn detect_cycle(edges: &BTreeMap<&str, Vec<&str>>, edge_kind: &str) -> Result<(), String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        Visiting,
        Visited,
    }

    fn visit<'a>(
        node: &'a str,
        edges: &BTreeMap<&'a str, Vec<&'a str>>,
        marks: &mut BTreeMap<&'a str, Mark>,
        edge_kind: &str,
    ) -> Result<(), String> {
        marks.insert(node, Mark::Visiting);
        if let Some(neighbors) = edges.get(node) {
            for &next in neighbors {
                match marks.get(next) {
                    Some(Mark::Visiting) => {
                        return Err(format!(
                            "`{edge_kind}` cycle detected between `{node}` and `{next}`"
                        ));
                    }
                    Some(Mark::Visited) => {}
                    None => visit(next, edges, marks, edge_kind)?,
                }
            }
        }
        marks.insert(node, Mark::Visited);
        Ok(())
    }

    let mut marks: BTreeMap<&str, Mark> = BTreeMap::new();
    for &node in edges.keys() {
        if !marks.contains_key(node) {
            visit(node, edges, &mut marks, edge_kind)?;
        }
    }
    Ok(())
}
