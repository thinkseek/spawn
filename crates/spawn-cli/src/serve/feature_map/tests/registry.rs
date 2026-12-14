#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::super::chain_proof::{SingleTruthContext, VerifiedTaskProof};
use super::super::model::Spec;
use super::{
    Declared, MapOptions, Native, build, build_with_fallback, mission, parse_mapping,
    parse_mapping_declared, read_mapping, specs_for_with_fallback,
};
use crate::serve::tests::short_uds_sock_dir;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn with_temp_registry<T>(tag: &str, registry: &Value, f: impl FnOnce(&Path) -> T) -> T {
    let dir = short_uds_sock_dir(tag);
    let reg_path = dir.join("registry.json");
    std::fs::write(&reg_path, registry.to_string()).expect("write registry");
    f(&reg_path)
}

fn build_with_registry(tag: &str, registry: &Value, configure: impl FnOnce(&mut Value)) -> Value {
    with_temp_registry(tag, registry, |reg_path| {
        let mut m = mission();
        configure(&mut m);
        m["features_file"] = json!(reg_path.display().to_string());
        build(&[m], &json!([]), &Value::Null, &json!([]), 0)
    })
}

fn source_refs(spec: &Spec) -> Vec<&str> {
    spec.sources.iter().map(|s| s.reference.as_str()).collect()
}

fn assert_registry_inspector_and_refusals(registry: &Value) {
    let answer = build_with_registry("reg-sources", registry, |_| {});
    let row = answer["missions"][0]["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == "cap-a")
        .expect("cap-a feature row");
    let shown: Vec<&str> = row["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["ref"].as_str().unwrap())
        .collect();
    for wanted in [
        "objective:4/001",
        "external-objective:t559u",
        "commit:6544fe424",
        "test:crates/a/tests/a.rs",
        "external-deploy:2026-11-22-pr82",
        "artifact:docs/a.md",
        "discussion:owner-t559u",
    ] {
        assert!(shown.contains(&wanted), "{wanted} in {shown:?}");
    }
    assert!(
        parse_mapping(registry, 0).expect("unknown mission")[1]
            .objectives
            .contains(&3)
    );

    let shared_legacy = json!({"features": [
        {"id": "a", "title": "A", "sources": [{"kind": "objective", "objective": 1}]},
        {"id": "b", "title": "B", "parent": "a", "sources": [{"kind": "objective", "objective": 1}]}
    ]});
    assert!(parse_mapping(&shared_legacy, 4).is_err());

    let node = |extra: Value| {
        let mut n = json!({"id": "a", "title": "A"});
        for (k, v) in extra.as_object().unwrap() {
            n[k] = v.clone();
        }
        n
    };
    for bad in [
        json!({"features": [node(json!({"provenance": {}}))]}),
        json!({"features": [node(json!({"status_note": "x"}))]}),
        json!({"initiative_id": "t559u", "features": []}),
        json!({"schema_version": 2, "features": []}),
        json!({"schema_version": "1", "features": []}),
        json!({"schema_version": 1, "features": [], "extra": true}),
        json!({"schema_version": 1, "features": [node(json!({"status": "live"}))]}),
        json!({"schema_version": 1, "features": [node(json!({"sources": []}))]}),
        json!({"schema_version": 1, "features": [node(json!({"provenance": {"objective": ["4/001"]}}))]}),
        json!({"schema_version": 1, "features": [node(json!({"provenance": {"objectives": "4/001"}}))]}),
        json!({"schema_version": 1, "features": [node(json!({"provenance": {"commits": [1]}}))]}),
        json!({"schema_version": 1, "features": [node(json!({"provenance": {"tests": [" "]}}))]}),
        json!({"schema_version": 1, "features": [node(json!({"status_note": 3}))]}),
    ] {
        assert!(parse_mapping(&bad, 4).is_err(), "refused: {bad}");
    }
}

#[test]
fn a_registry_maps_provenance_into_sources_and_shares_objectives() {
    let registry = json!({
        "schema_version": 1, "initiative_id": "t559u",
        "boundary": {"project_name": "Spawn", "exclusions": []},
        "features": [
            {"id": "domain-a", "title": "Domain A", "kind": "domain", "parent": null,
             "summary": "a domain", "files": [],
             "relations": [{"kind": "contains", "target": "cap-a"}],
             "provenance": {"objectives": ["4/001", "4/002"], "tasks": [], "agents": [],
                            "commits": [], "tests": [], "deploys": [],
                            "artifacts": ["docs/a.md"], "discussions": []}},
            {"id": "cap-a", "title": "Cap A", "kind": "capability", "parent": "domain-a",
             "summary": "a capability", "status_note": "half done",
             "files": ["crates/a/src/lib.rs"],
             "relations": [{"kind": "depends_on", "target": "domain-a"}],
             "provenance": {
                "objectives": ["4/001", "4/1", "t559u", "5/003"], "tasks": ["488", "slice-a"],
                "agents": ["lead-mac"], "commits": ["6544fe424"], "tests": ["crates/a/tests/a.rs"],
                "deploys": ["2026-11-22-pr82", "77"], "artifacts": ["docs/a.md"],
                "discussions": ["owner-t559u"]}}
        ]
    });
    let specs = parse_mapping(&registry, 4).expect("a registry");
    assert_eq!(specs.len(), 2);
    assert_eq!(specs[0].kind, "domain");
    assert_eq!(specs[0].objectives, vec![1, 2]);
    assert_eq!(specs[1].parent.as_deref(), Some("domain-a"));
    assert_eq!(specs[1].files, vec!["crates/a/src/lib.rs".to_string()]);
    assert_eq!(specs[1].objectives, vec![1]);
    let refs: Vec<(&str, &str, bool)> = specs[1]
        .sources
        .iter()
        .map(|s| (s.kind.as_str(), s.reference.as_str(), s.native.is_some()))
        .collect();
    assert_eq!(
        refs,
        vec![
            ("objective", "objective:4/001", true),
            ("external-objective", "external-objective:t559u", false),
            ("external-objective", "external-objective:5/003", false),
            ("task", "task:488", true),
            ("external-task", "external-task:slice-a", false),
            ("agent", "agent:lead-mac", false),
            ("commit", "commit:6544fe424", false),
            ("test", "test:crates/a/tests/a.rs", false),
            ("external-deploy", "external-deploy:2026-11-22-pr82", false),
            ("deploy", "deploy:77", true),
            ("artifact", "artifact:docs/a.md", false),
            ("discussion", "discussion:owner-t559u", false),
        ]
    );
    assert_registry_inspector_and_refusals(&registry);
}

#[test]
fn the_repository_registry_reads_as_a_feature_map() {
    let path = repo_root().join("docs/feature-map/registry.json");
    let specs = read_mapping(&path, 4).expect("docs/feature-map/registry.json reads");
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the registry")).expect("JSON");
    let nodes = raw["features"].as_array().expect("features");
    assert_eq!(specs.len(), nodes.len());
    assert!(specs.len() >= 40, "the curated hierarchy, not a stub");
    let mut shared = BTreeMap::<u32, usize>::new();
    for (spec, node) in specs.iter().zip(nodes) {
        assert_eq!(spec.id, node["id"].as_str().unwrap());
        assert_eq!(spec.kind, node["kind"].as_str().unwrap(), "{}", spec.id);
        assert_eq!(
            spec.parent.as_deref(),
            node["parent"].as_str(),
            "{}",
            spec.id
        );
        let files: Vec<&str> = node["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert_eq!(spec.files, files, "{}", spec.id);
        let relations: Vec<(&str, &str)> = node["relations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["kind"].as_str().unwrap(), r["target"].as_str().unwrap()))
            .collect();
        let parsed: Vec<(&str, &str)> = spec
            .relations
            .iter()
            .map(|r| (r.kind.as_str(), r.target.as_str()))
            .collect();
        assert_eq!(parsed, relations, "{}", spec.id);
        let mut seen = BTreeSet::new();
        let native: Vec<u32> = node["provenance"]["objectives"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.as_str()?.strip_prefix("4/")?.parse().ok())
            .filter(|o| seen.insert(*o))
            .collect();
        assert_eq!(spec.objectives, native, "{}", spec.id);
        for objective in &spec.objectives {
            *shared.entry(*objective).or_default() += 1;
        }
        let entries: usize = node["provenance"]
            .as_object()
            .unwrap()
            .values()
            .map(|list| list.as_array().map_or(0, Vec::len))
            .sum();
        assert!(spec.sources.len() <= entries, "{}", spec.id);
        assert_eq!(spec.sources.is_empty(), entries == 0, "{}", spec.id);
    }
    assert!(
        shared.values().any(|&c| c > 1),
        "parent and child nodes share objectives"
    );
    assert!(
        specs
            .iter()
            .flat_map(|s| &s.sources)
            .any(|s| s.reference == "external-objective:t559u"),
        "the initiative id is an external link, not a parse failure"
    );
    let summary = super::graph_summary(&specs);
    assert!(
        summary["hierarchy_roots"]
            .as_array()
            .is_some_and(|roots| !roots.is_empty())
    );
}

#[test]
fn the_repository_registry_maps_every_backlog_objective() {
    let root = repo_root();
    let specs = read_mapping(&root.join("docs/feature-map/registry.json"), 4)
        .expect("docs/feature-map/registry.json reads");
    let backlog: BTreeSet<u32> = std::fs::read_dir(root.join("rsi/backlog"))
        .expect("rsi/backlog")
        .filter_map(|e| {
            e.ok()?
                .file_name()
                .into_string()
                .ok()?
                .strip_suffix(".json")?
                .parse()
                .ok()
        })
        .collect();
    let capabilities: BTreeSet<u32> = specs
        .iter()
        .filter(|s| s.kind != "domain")
        .flat_map(|s| s.objectives.iter().copied())
        .collect();
    assert_eq!(capabilities, backlog, "every backlog objective is mapped");
    assert!(
        specs
            .iter()
            .flat_map(|s| &s.objectives)
            .all(|o| backlog.contains(o)),
        "no registry objective is missing from rsi/backlog"
    );
    let envelopes: Vec<&str> = specs
        .iter()
        .filter(|s| s.objectives.contains(&29))
        .map(|s| s.id.as_str())
        .collect();
    assert_eq!(
        envelopes,
        ["cap-resource-envelopes"],
        "4/029 is its own node"
    );
}

fn assert_synthetic_scoping_cases() {
    let reg = |id: &str, title: &str, objs: &[&str]| {
        json!({"schema_version": 1, "features": [
            {"id": id, "title": title, "kind": "capability", "provenance": {"objectives": objs}}
        ]})
    };
    let single = reg("cap-a", "A", &["4/001", "4/002"]);
    let single_m1 = parse_mapping(&single, 1).expect("single-prefix registry on mission 1");
    assert!(single_m1[0].objectives.is_empty());
    assert_eq!(
        source_refs(&single_m1[0]),
        ["external-objective:4/001", "external-objective:4/002"]
    );
    assert_eq!(
        parse_mapping(&single, 4).expect("mission 4")[0].objectives,
        [1, 2]
    );

    let bare = reg(
        "cap-bare",
        "Bare objective capability",
        &["001", "29", "4/001", "t559u"],
    );
    let bare_m1 = parse_mapping(&bare, 1).expect("bare objectives bind to mission 1");
    assert_eq!(bare_m1[0].objectives, [1, 29]);
    assert_eq!(
        source_refs(&bare_m1[0]),
        [
            "objective:1/001",
            "objective:1/029",
            "external-objective:4/001",
            "external-objective:t559u"
        ]
    );
    let bare_m4 = parse_mapping(&bare, 4).expect("bare + 4/001 deduplicate on mission 4");
    assert_eq!(bare_m4[0].objectives, [1, 29]);
    assert_eq!(bare_m4[0].sources[0].reference, "objective:4/001");
    let bare_m0 = parse_mapping(&bare, 0).expect("mission 0 keeps bare objectives native");
    assert_eq!(bare_m0[0].objectives, [1, 29, 1]);
    assert_eq!(bare_m0[0].sources[0].reference, "objective:001");
    assert_eq!(bare_m0[0].sources[2].reference, "objective:4/001");

    let multi = reg("cap-a", "A", &["4/001", "5/003"]);
    assert!(
        parse_mapping(&multi, 1).expect("multi-mission read on 1")[0]
            .objectives
            .is_empty()
    );
    let multi_m4 = parse_mapping(&multi, 4).expect("multi-mission read on 4");
    assert_eq!(multi_m4[0].objectives, [1]);
    assert_eq!(multi_m4[0].sources[1].reference, "external-objective:5/003");
}

#[test]
fn mission_qualified_objectives_are_strictly_scoped_and_bare_ones_bind() {
    let registry_path = repo_root().join("docs/feature-map/registry.json");

    let m4 = read_mapping(&registry_path, 4).expect("docs/feature-map/registry.json reads");
    let cli4 = m4
        .iter()
        .find(|s| s.id == "cap-cli-entrypoint")
        .expect("cap-cli-entrypoint");
    assert_eq!(cli4.objectives, [1]);
    assert!(
        cli4.sources
            .iter()
            .any(|s| s.reference == "objective:4/001"),
        "{:?}",
        cli4.sources
    );

    let m1 = read_mapping(&registry_path, 1).expect("registry reads for mission 1");
    let cli1 = m1
        .iter()
        .find(|s| s.id == "cap-cli-entrypoint")
        .expect("cap-cli-entrypoint");
    assert!(cli1.objectives.is_empty(), "{:?}", cli1.objectives);
    assert!(
        cli1.sources
            .iter()
            .any(|s| s.reference == "external-objective:4/001"),
        "the archived token stays provenance metadata: {:?}",
        cli1.sources
    );
    assert!(
        !cli1
            .sources
            .iter()
            .any(|s| s.reference == "objective:1/001"),
        "no rebind onto mission 1: {:?}",
        cli1.sources
    );
    let native_m1: Vec<&str> = m1
        .iter()
        .flat_map(|s| &s.sources)
        .filter(|s| matches!(s.native, Some(Native::Objective { mission: 1, .. })))
        .map(|s| s.reference.as_str())
        .collect();
    assert!(
        native_m1.is_empty(),
        "no registry objective binds fresh mission 1: {native_m1:?}"
    );
    assert!(
        m1.iter()
            .flat_map(|s| &s.sources)
            .any(|s| s.reference == "external-objective:4/243"),
        "a high-numbered archived token remains an external link"
    );
    assert_synthetic_scoping_cases();
}

#[test]
fn mission_ones_own_declared_objectives_still_hold_their_capabilities_planned() {
    let registry = json!({
        "schema_version": 1,
        "features": [{"id": "cap-m1-work", "title": "Mission 1 work", "kind": "capability",
                      "summary": "fresh mission work", "provenance": {"objectives": ["4/001"]}}]
    });
    let objectives = json!([
        {"id": 1, "title": "Fresh Mission #1 objective", "status": "open",
         "landings": [], "solved_on_base": null, "feature": "cap-m1-work"}
    ]);
    let specs = parse_mapping_declared(&registry, 1, &Declared::of(&objectives))
        .expect("a declared registry reads");
    assert_eq!(specs[0].objectives, [1]);
    let native: Vec<&str> = specs[0]
        .sources
        .iter()
        .filter(|s| s.kind == "objective")
        .map(|s| s.reference.as_str())
        .collect();
    assert_eq!(native, ["objective:1/001"], "{:?}", specs[0].sources);
    assert!(
        specs[0]
            .sources
            .iter()
            .any(|s| s.reference == "external-objective:4/001"),
        "the archived token remains a link beside the new declaration"
    );
    let answer = build_with_registry("reg-m1", &registry, |owner| {
        owner["id"] = json!(1);
        owner["objectives"] = objectives;
    });
    let row = &answer["missions"][0]["features"][0];
    assert_eq!(row["objectives"], json!([1]), "{row}");
    assert_eq!(row["single_truth"]["kind"], "undefined", "{row}");
}

#[test]
fn an_objective_that_names_its_capability_binds_it_and_decides_its_state() {
    let registry = json!({
        "schema_version": 1,
        "features": [{"id": "cap-engine", "title": "Engine", "kind": "capability",
                      "summary": "runs the work", "provenance": {"commits": ["a".repeat(40)]},
                      "verification": {"check": {"kind": "check", "name": "tests"}}}]
    });
    assert!(
        parse_mapping_declared(&registry, 4, &Declared::none()).expect("a registry reads")[0]
            .objectives
            .is_empty(),
        "nothing binds it without an objective naming it"
    );
    let objectives = json!([
        {"id": 7, "title": "Make the engine run", "status": "open", "landings": [],
         "solved_on_base": null, "feature": "cap-engine"}
    ]);
    let specs =
        parse_mapping_declared(&registry, 4, &Declared::of(&objectives)).expect("a registry reads");
    assert_eq!(specs[0].objectives, [7]);
    let native: Vec<(&str, Option<&str>)> = specs[0]
        .sources
        .iter()
        .filter(|s| s.kind == "objective")
        .map(|s| (s.reference.as_str(), s.title.as_deref()))
        .collect();
    assert_eq!(
        native,
        [("objective:4/007", Some("Make the engine run"))],
        "{:?}",
        specs[0].sources
    );
    with_temp_registry("obj-bind", &registry, |reg_path| {
        let mut owner = mission();
        owner["objectives"] = objectives;
        owner["features_file"] = json!(reg_path.display().to_string());
        let unverified = build(&[owner.clone()], &json!([]), &Value::Null, &json!([]), 0);
        assert_eq!(
            unverified["missions"][0]["features"][0]["single_truth"]["kind"], "unproven",
            "{unverified}"
        );
        let single_truth_by_mission = BTreeMap::from([(
            4,
            SingleTruthContext {
                verified_tasks: vec![VerifiedTaskProof {
                    task_id: 70,
                    objective: Some(7),
                    changed_files_set: BTreeSet::new(),
                    commit: "b".repeat(40),
                    proof_hash: "c".repeat(64),
                }],
                ..Default::default()
            },
        )]);
        let verified = build_with_fallback(
            &[owner],
            &json!([]),
            &Value::Null,
            &json!([]),
            MapOptions {
                release_head: None,
                fallback: None,
                canonical: None,
                single_truth: &single_truth_by_mission,
                now: 0,
            },
        );
        assert_eq!(
            verified["missions"][0]["features"][0]["single_truth"]["kind"], "verified",
            "{verified}"
        );
    });
}

#[test]
fn a_declared_objective_stops_a_historical_prefix_from_being_rebound() {
    let reg = |obj: &str| {
        json!({
            "schema_version": 1,
            "features": [
                {"id": "cap-engine", "title": "Engine", "kind": "capability",
                 "provenance": {"objectives": [obj]}},
                {"id": "cap-store", "title": "Store", "kind": "capability"}
            ]
        })
    };
    let registry = reg("4/1");
    let strict = parse_mapping_declared(&registry, 12, &Declared::none()).expect("registry reads");
    assert!(
        strict[0].objectives.is_empty(),
        "{:?}",
        strict[0].objectives
    );
    assert_eq!(strict[0].sources[0].reference, "external-objective:4/1");
    let declared =
        Declared::of(&json!([{"id": 1, "title": "Keep the store", "feature": "cap-store"}]));
    let specs = parse_mapping_declared(&registry, 12, &declared).expect("registry reads");
    assert!(specs[0].objectives.is_empty(), "{:?}", specs[0].sources);
    assert_eq!(specs[0].sources[0].reference, "external-objective:4/1");
    assert_eq!(specs[1].objectives, [1]);
    assert_eq!(specs[1].sources[0].reference, "objective:12/001");

    let specs = parse_mapping_declared(&reg("001"), 12, &declared).expect("registry reads");
    assert!(specs[0].objectives.is_empty(), "{:?}", specs[0].sources);
    assert!(specs[0].sources.is_empty(), "{:?}", specs[0].sources);
    assert_eq!(specs[1].objectives, [1]);
}

fn resolve_repo_scenario_file(repo_root: &Path, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("rsi/scenarios/").unwrap_or(trimmed);
    let rel = stripped.strip_suffix(".sh").unwrap_or(stripped);
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\\')
        || !Path::new(rel)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err(format!("invalid scenario name {raw:?}"));
    }
    let path = repo_root.join("rsi/scenarios").join(format!("{rel}.sh"));
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|err| format!("missing scenario {}: {err}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("scenario {} is not a regular file", path.display()));
    }
    Ok(path)
}

#[test]
fn the_repository_registry_has_complete_verification_and_zero_undefined_single_truth() {
    use spawn_core::feature_coverage::FeatureCheck;

    let root = repo_root();
    let reg_path = root.join("docs/feature-map/registry.json");
    let mut row_mission = mission();
    row_mission["features_file"] = json!(reg_path.display().to_string());

    let (specs, _, mapping) = specs_for_with_fallback(&row_mission, None);
    assert_eq!(mapping["kind"], "file", "{mapping}");
    assert!(mapping["error"].is_null(), "{mapping}");
    assert!(
        specs.len() >= 52,
        "expected >= 52 specs, got {}",
        specs.len()
    );

    let mut domain_count = 0usize;
    for spec in &specs {
        if spec.kind == "domain" {
            domain_count += 1;
            continue;
        }
        let verif = spec
            .verification
            .as_ref()
            .unwrap_or_else(|| panic!("non-domain `{}` missing verification", spec.id));
        if let FeatureCheck::Scenario { name } = &verif.check {
            resolve_repo_scenario_file(&root, name)
                .unwrap_or_else(|err| panic!("feature `{}`: {err}", spec.id));
        }
        for inv in &verif.invariants {
            assert!(
                matches!(
                    inv.trim(),
                    "leases_respected"
                        | "registry_covers_files"
                        | "base_tests_kept"
                        | "no_build_time_code"
                ),
                "feature `{}` invalid invariant {inv:?}",
                spec.id
            );
        }
    }
    assert!(domain_count >= 8, "expected >= 8 domain rollups");

    let answer = build(&[row_mission], &json!([]), &Value::Null, &json!([]), 0);
    let counts = &answer["missions"][0]["graph"]["single_truth_counts"];
    assert_eq!(
        counts["undefined"], 0,
        "expected 0 undefined single_truth nodes, got {counts}"
    );

    let features = answer["missions"][0]["features"]
        .as_array()
        .expect("features array");
    assert_eq!(features.len(), specs.len());
    for row in features {
        assert_ne!(
            row["single_truth"]["kind"], "undefined",
            "feature `{}` ({}) rolled up as undefined: {row}",
            row["id"], row["kind"]
        );
    }
}
