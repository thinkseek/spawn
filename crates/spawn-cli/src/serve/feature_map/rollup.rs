//! The hierarchy over a mission's capabilities: a domain rolled up from its
//! direct children ([`roll_up_domains`]) and the graph summary
//! ([`graph_summary`]).

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::feature_landings::deliverable_files;

use super::model::Spec;

/// A domain is as far as the least advanced of its direct deliverable
/// children and, when it names objectives, of its own objectives: it is
/// implemented, verified, live and complete only when every one of them is
/// (the minimum, flag by flag). A domain that names no objective has no
/// evidence of its own, so its children alone decide. `features` holds each
/// spec's derived row, in `specs` order; a domain with no deliverable child
/// keeps its own derivation.
pub(super) fn roll_up_domains(specs: &[Spec], features: &mut [Value]) {
    for (index, domain) in specs.iter().enumerate() {
        if domain.kind != "domain" {
            continue;
        }
        let children: Vec<&Value> = specs
            .iter()
            .zip(features.iter())
            .filter(|(child, _)| {
                child.parent.as_deref() == Some(domain.id.as_str()) && deliverable_child(child)
            })
            .map(|(_, row)| row)
            .collect();
        if children.is_empty() {
            continue;
        }
        let names_objectives = !domain.objectives.is_empty();
        let held: Vec<&Value> = children
            .iter()
            .copied()
            .chain(names_objectives.then(|| &features[index]))
            .collect();
        let all = |field: &str| held.iter().all(|row| row[field] == true);
        let (implemented, verified, live, complete) = (
            all("implemented"),
            all("verified"),
            all("live"),
            all("complete"),
        );
        let behind: Vec<Value> = children
            .iter()
            .filter(|row| row["live"] != true || row["verified"] != true)
            .map(|row| json!({"id": row["id"], "state": row["state"]}))
            .collect();
        let newest_landing = held
            .iter()
            .filter_map(|row| row["evidence"]["newest_landing_at_ms"].as_i64())
            .max();
        let state = if live {
            "live"
        } else if verified {
            "verified"
        } else if implemented {
            "implemented"
        } else {
            "planned"
        };
        let ids: Vec<Value> = children.iter().map(|row| row["id"].clone()).collect();
        let row = &mut features[index];
        let mut gaps: Vec<Value> = row["gaps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|gap| gap["kind"] != "no_objective" && gap["kind"] != "no_task")
            .cloned()
            .collect();
        if !behind.is_empty() {
            let detail = format!(
                "{} of its {} direct capabilities are not yet live and verified",
                behind.len(),
                ids.len()
            );
            gaps.push(json!({
                "kind": "children_behind",
                "features": behind,
                "detail": if names_objectives {
                    detail
                } else {
                    format!("the domain names no objective; {detail}")
                },
            }));
        }
        let owned = row["owner"].is_object();
        if let Some(fields) = row.as_object_mut() {
            fields.insert("state".to_string(), json!(state));
            // `!implemented`, as `derive` writes it (spawn-android reads it).
            fields.insert("planned".to_string(), json!(!implemented));
            fields.insert("implemented".to_string(), json!(implemented));
            fields.insert("verified".to_string(), json!(verified));
            fields.insert("live".to_string(), json!(live));
            fields.insert("complete".to_string(), json!(complete));
            fields.insert("unowned".to_string(), json!(state != "live" && !owned));
            if live {
                fields.insert("blocked".to_string(), Value::Null);
            }
            fields.insert("gaps".to_string(), Value::Array(gaps));
            fields.insert(
                "rollup".to_string(),
                json!({
                    "kind": if names_objectives {
                        "objectives_and_direct_children"
                    } else {
                        "direct_children"
                    },
                    "children": ids,
                }),
            );
            if let Some(evidence) = fields.get_mut("evidence").and_then(Value::as_object_mut) {
                evidence.insert("newest_landing_at_ms".to_string(), json!(newest_landing));
            }
        }
    }
}

/// A child a domain rolls up: a non-domain, non-research capability that
/// names an objective or delivers a file ([`deliverable_files`]).
fn deliverable_child(spec: &Spec) -> bool {
    spec.kind != "domain"
        && spec.kind != "research-initiative"
        && (!spec.objectives.is_empty() || !deliverable_files(&spec.files).is_empty())
}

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
