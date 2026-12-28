use super::*;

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
        schema_version: SCHEMA_VERSION,
        initiative_id: "test".to_string(),
        boundary: BoundaryPolicy::default_generic_boundary("test"),
        features,
        intent: Vec::new(),
    }
}

#[test]
fn mixed_parent_and_contains_hierarchy_cycles_are_detected() {
    let registry = registry(vec![
        node("A", FeatureKind::Capability, Some("B"), &[], vec![]),
        node("B", FeatureKind::Capability, None, &[], vec![]),
        node(
            "C",
            FeatureKind::Capability,
            Some("A"),
            &[],
            vec![FeatureRelation {
                kind: RelationKind::Contains,
                target: "B".to_string(),
                note: None,
            }],
        ),
    ]);
    let compiled = CompiledBoundary::new(&registry.boundary);
    let report = validate_registry_with(&registry, &compiled);
    assert!(
        report
            .cycle_errors
            .iter()
            .any(|error| error.starts_with("hierarchy cycle:")),
        "{:?}",
        report.cycle_errors
    );
}

#[test]
fn shared_parent_and_contains_link_is_not_a_cycle() {
    let registry = registry(vec![
        node(
            "domain",
            FeatureKind::Domain,
            None,
            &[],
            vec![FeatureRelation {
                kind: RelationKind::Contains,
                target: "cap".to_string(),
                note: None,
            }],
        ),
        node("cap", FeatureKind::Capability, Some("domain"), &[], vec![]),
    ]);
    let compiled = CompiledBoundary::new(&registry.boundary);
    let report = validate_registry_with(&registry, &compiled);
    assert!(report.cycle_errors.is_empty(), "{:?}", report.cycle_errors);
}

#[test]
fn glob_double_star_backtracking_is_bounded() {
    let pattern = format!("{}z", "**/".repeat(20));
    let path = vec!["seg"; 20].join("/");
    let started = std::time::Instant::now();
    assert!(!glob_matches(&pattern, &path));
    assert!(
        started.elapsed() < std::time::Duration::from_millis(50),
        "elapsed {:?}",
        started.elapsed()
    );
    assert!(glob_matches(&pattern, &format!("{path}/z")));
}

#[test]
fn scan_counts_include_duplicates_and_invalid_paths_in_invalid_relations() {
    let registry = registry(vec![
        node("dup", FeatureKind::Domain, None, &["../escape.rs"], vec![]),
        node("dup", FeatureKind::Domain, None, &[], vec![]),
    ]);
    let report = scan_coverage(&registry, &[], 0);
    assert!(report.counts.invalid_relations >= 2);
    assert_eq!(report.consistency.duplicate_feature_ids, vec!["dup"]);
    assert!(!report.consistency.invalid_paths.is_empty());
}
