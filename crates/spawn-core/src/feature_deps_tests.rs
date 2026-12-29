use super::*;
use crate::feature_coverage::{
    BoundaryPolicy, FeatureKind, FeatureNode, FeatureProvenance, FeatureRegistry, FeatureRelation,
    RelationKind,
};

fn node(
    id: &str,
    kind: FeatureKind,
    parent: Option<&str>,
    files: &[&str],
    relations: Vec<FeatureRelation>,
) -> FeatureNode {
    FeatureNode {
        id: id.to_string(),
        title: id.to_string(),
        kind,
        parent: parent.map(str::to_string),
        summary: id.to_string(),
        status_note: None,
        files: files.iter().map(|file| (*file).to_string()).collect(),
        relations,
        provenance: FeatureProvenance::default(),
    }
}

fn registry(features: Vec<FeatureNode>) -> FeatureRegistry {
    FeatureRegistry {
        schema_version: crate::feature_coverage::SCHEMA_VERSION,
        initiative_id: "test".to_string(),
        boundary: BoundaryPolicy::default_generic_boundary("test"),
        features,
        intent: Vec::new(),
    }
}

#[test]
fn undeclarable_considers_target_ancestor_declarations() {
    let registry = registry(vec![
        node("A", FeatureKind::Domain, None, &[], vec![]),
        node(
            "C",
            FeatureKind::Domain,
            None,
            &[],
            vec![FeatureRelation {
                kind: RelationKind::DependsOn,
                target: "A".to_string(),
                note: None,
            }],
        ),
        node("B", FeatureKind::Capability, Some("C"), &[], vec![]),
    ]);
    let index = FeatureIndex::new(&registry);
    let graph = CodeGraph {
        units: Vec::new(),
        edges: Vec::new(),
        files: BTreeMap::new(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    let projected = project_with(&graph, &index);
    let cycles = StaticCycles::new(&projected, &index);
    assert_eq!(
        undeclarable(&["A".to_string()], &["B".to_string()], &index, &cycles),
        Some(SuppressionReason::ClosesDeclaredCycle)
    );
}

#[test]
fn owned_self_edge_counts_as_internal_not_unowned() {
    let registry = registry(vec![node(
        "A",
        FeatureKind::Domain,
        None,
        &["a.rs"],
        vec![],
    )]);
    let index = FeatureIndex::new(&registry);
    let graph = CodeGraph {
        units: Vec::new(),
        edges: vec![FileEdge {
            from: "a.rs".to_string(),
            to: "a.rs".to_string(),
            kind: EdgeKind::Use,
            scope: Scope::Prod,
            line: 1,
            via: None,
            precision: Precision::Item,
        }],
        files: BTreeMap::new(),
        diagnostics: Vec::new(),
        external_imports: 0,
    };
    let projected = project_with(&graph, &index);
    assert_eq!(projected.summary.internal, 1);
    assert_eq!(projected.summary.unowned, 0);
    assert!(projected.edges.is_empty());
}

#[test]
fn tarjan_handles_deep_chain_iteratively() {
    let n = 5_000usize;
    let mut links: BTreeMap<String, BTreeMap<String, FileEdge>> = BTreeMap::new();
    for i in 0..n {
        let next = (i + 1) % n;
        let edge = FileEdge {
            from: format!("f{i}.rs"),
            to: format!("f{next}.rs"),
            kind: EdgeKind::Use,
            scope: Scope::Prod,
            line: 1,
            via: None,
            precision: Precision::Item,
        };
        links.insert(
            format!("f{i}"),
            BTreeMap::from([(format!("f{next}"), edge)]),
        );
    }
    let components = tarjan(&links);
    assert_eq!(components.len(), 1);
    assert_eq!(components[0].len(), n);
    assert_eq!(components[0][0], "f0");
}
