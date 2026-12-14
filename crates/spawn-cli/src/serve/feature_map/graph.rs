//! Cross-feature graph summary and cycle/reference validation.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::model::Spec;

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
                        .map(|o| Value::String(o.to_string()))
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

pub(super) fn validate_graph(specs: &[Spec], ids: &BTreeSet<String>) -> Result<(), String> {
    type EdgeMap<'a> = BTreeMap<&'a str, Vec<&'a str>>;
    let (mut parent_edges, mut depends_edges, mut contains_edges): (
        EdgeMap<'_>,
        EdgeMap<'_>,
        EdgeMap<'_>,
    ) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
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
        for rel in &spec.relations {
            if rel.target == spec.id {
                return Err(format!(
                    "feature `{}` cannot link `{}` to itself",
                    spec.id, rel.kind
                ));
            }
            if !ids.contains(&rel.target) {
                return Err(format!(
                    "feature `{}` relation `{}` names unknown target `{}`",
                    spec.id, rel.kind, rel.target
                ));
            }
            let edges = match rel.kind.as_str() {
                "depends_on" => Some(&mut depends_edges),
                "contains" => Some(&mut contains_edges),
                _ => None,
            };
            if let Some(map) = edges {
                map.entry(spec.id.as_str())
                    .or_default()
                    .push(rel.target.as_str());
            }
        }
    }
    detect_cycle(&parent_edges, "parent")?;
    detect_cycle(&depends_edges, "depends_on")?;
    detect_cycle(&contains_edges, "contains")
}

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
        for &next in edges.get(node).into_iter().flatten() {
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
        marks.insert(node, Mark::Visited);
        Ok(())
    }
    let mut marks = BTreeMap::new();
    for &node in edges.keys() {
        if !marks.contains_key(node) {
            visit(node, edges, &mut marks, edge_kind)?;
        }
    }
    Ok(())
}
