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

#[test]
fn glob_repeated_trailing_double_star_is_iterative_and_bounded() {
    let pattern = format!("x{}", "/**".repeat(100_000));
    let started = std::time::Instant::now();
    assert!(glob_matches(&pattern, "x"));
    assert!(glob_matches(&pattern, "x/a/b/c"));
    assert!(!glob_matches(&pattern, "y"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "elapsed {:?}",
        started.elapsed()
    );
}

#[test]
fn registry_validation_rejects_oversized_exclusion_patterns() {
    let mut registry = registry(vec![node("cap", FeatureKind::Domain, None, &[], vec![])]);
    let long = format!("x{}", "/**".repeat(3000));
    let segments = (0..65).map(|_| "seg").collect::<Vec<_>>().join("/");
    for (id, pattern) in [("too-long", long), ("too-deep", segments)] {
        registry.boundary.exclusions.push(ExclusionRule {
            id: id.to_string(),
            pattern,
            category: "test".to_string(),
            reason: "test".to_string(),
        });
    }
    let compiled = CompiledBoundary::new(&registry.boundary);
    let report = validate_registry_with(&registry, &compiled);
    assert!(
        report
            .invalid_paths
            .iter()
            .any(|entry| entry.contains("boundary exclusion rule \"too-long\"")),
        "{:?}",
        report.invalid_paths
    );
    assert!(
        report
            .invalid_paths
            .iter()
            .any(|entry| entry.contains("boundary exclusion rule \"too-deep\"")),
        "{:?}",
        report.invalid_paths
    );
}

#[test]
fn invalid_boundary_rules_are_not_compiled_into_inventory_scans() {
    let path = "deep/segment.txt";
    let mut parts = vec!["seg"; 65];
    parts.push("segment.txt");
    let pattern = parts.join("/");
    let mut registry = registry(vec![node(
        "cap",
        FeatureKind::Domain,
        None,
        &[path],
        vec![],
    )]);
    registry.boundary.exclusions.push(ExclusionRule {
        id: "invalid-deep".into(),
        pattern,
        category: "test".into(),
        reason: "test".into(),
    });
    let compiled = CompiledBoundary::new(&registry.boundary);
    assert!(compiled.match_exclusion(path).is_none());
    let inventory = vec![InventoryEntry {
        path: path.into(),
        tracked: true,
        size_bytes: 1,
        sha256: None,
    }];
    let report = scan_coverage(&registry, &inventory, 0);
    assert!(
        report.excluded_files.is_empty(),
        "{:?}",
        report.excluded_files
    );
    assert_eq!(report.counts.in_scope, 1);
    assert!(
        report
            .consistency
            .invalid_paths
            .iter()
            .any(|entry| entry.contains("invalid-deep")),
        "{:?}",
        report.consistency.invalid_paths
    );
}

#[test]
fn glob_matches_handles_double_slash_before_trailing_double_star() {
    assert!(glob_matches("a//**", "a"));
    assert!(!glob_matches("a//**", "b"));
}

fn boundary_with(patterns: &[&str]) -> BoundaryPolicy {
    let mut policy = BoundaryPolicy::default_generic_boundary("test");
    policy.exclusions = patterns
        .iter()
        .enumerate()
        .map(|(index, pattern)| ExclusionRule {
            id: format!("rule-{index}"),
            pattern: (*pattern).to_string(),
            category: "test".to_string(),
            reason: "test".to_string(),
        })
        .collect();
    policy
}

#[test]
fn compiled_and_free_boundary_matchers_agree_on_normalized_patterns_and_paths() {
    let patterns = [
        "a//**", "a/**/b", "**/x", "**/x/**", "**/*", "**/?", "a/**", "a/b", "/a/**", "a/",
    ];
    let paths = [
        "a", "a/b", "a/x", "a/x/b", "a//b", "/a/b/", "a/b/c", "x", "**", "a/**", "",
    ];
    for pattern in patterns {
        let policy = boundary_with(&[pattern]);
        let compiled = CompiledBoundary::new(&policy);
        for path in paths {
            assert_eq!(
                compiled.match_exclusion(path).map(|rule| rule.id.as_str()),
                match_exclusion(&policy, path).map(|rule| rule.id.as_str()),
                "pattern {pattern:?} path {path:?}"
            );
        }
    }
}

#[test]
fn boundary_matchers_normalize_slashes_and_reject_empty_segment_rules() {
    let invalid = boundary_with(&["a//**"]);
    let compiled = CompiledBoundary::new(&invalid);
    for path in ["a", "a/x", "/a/x/"] {
        assert!(compiled.match_exclusion(path).is_none());
        assert!(match_exclusion(&invalid, path).is_none());
    }
    assert!(glob_matches("a//**", "a") && glob_matches("a//**", "a/x"));
    assert!(glob_matches("**/*", "a/**"));

    let valid = boundary_with(&["a/**/b", "**/x"]);
    let compiled = CompiledBoundary::new(&valid);
    for path in ["a/b", "a/x/b", "a//x/b", "/a/x/b/", "x", "/x/", "a/x"] {
        let compiled_rule = compiled.match_exclusion(path).expect("compiled match");
        let free_rule = match_exclusion(&valid, path).expect("free match");
        assert_eq!(compiled_rule.id, free_rule.id, "path {path:?}");
    }
    assert!(compiled.match_exclusion("a/y/c").is_none());
    assert!(match_exclusion(&valid, "a/y/c").is_none());
    assert!(compiled.match_exclusion("a/x/c").is_none());
    assert!(match_exclusion(&valid, "a/x/c").is_none());
}

#[test]
fn probe_named_any_segment_dir_rule_does_not_match_every_directory() {
    let policy = boundary_with(&["**/__probe__/**"]);
    let compiled = CompiledBoundary::new(&policy);
    assert!(compiled.match_directory_exclusion("src").is_none());
    assert!(
        compiled
            .match_directory_exclusion("crates/spawn-core")
            .is_none()
    );
    assert!(
        compiled
            .match_directory_exclusion("src/__probe__")
            .is_some()
    );
    assert!(compiled.match_directory_exclusion("__probe__").is_some());
    assert!(compiled.match_exclusion("src/__probe__/a.rs").is_some());
    assert!(compiled.match_exclusion("src/a.rs").is_none());
}
