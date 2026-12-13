#![cfg(test)]

use std::path::Path;

use serde_json::{Value, json};

use super::super::chain_proof::{SingleTruthContext, VerifiedTaskProof};
use super::{
    Declared, Native, build, build_with_fallback, mission, parse_mapping, parse_mapping_declared,
    read_mapping, specs_for_with_fallback,
};

/// A `schema_version: 1` registry: nodes carry `provenance`, a parent and
/// its child may share an objective, and every provenance list becomes a
/// source (native when it names this mission's record, a link otherwise).
#[test]
#[allow(clippy::too_many_lines)] // one registry, then each refusal
fn a_registry_maps_provenance_into_sources_and_shares_objectives() {
    let registry = json!({
        "schema_version": 1,
        "initiative_id": "t559u",
        "boundary": {"project_name": "Spawn", "exclusions": []},
        "features": [
            {"id": "domain-a", "title": "Domain A", "kind": "domain", "parent": null,
             "summary": "a domain", "files": [],
             "relations": [{"kind": "contains", "target": "cap-a"}],
             "provenance": {"objectives": ["4/001", "4/002"], "tasks": [],
                            "agents": [], "commits": [], "tests": [], "deploys": [],
                            "artifacts": ["docs/a.md"], "discussions": []}},
            {"id": "cap-a", "title": "Cap A", "kind": "capability", "parent": "domain-a",
             "summary": "a capability", "status_note": "half done",
             "files": ["crates/a/src/lib.rs"],
             "relations": [{"kind": "depends_on", "target": "domain-a"}],
             "provenance": {
                "objectives": ["4/001", "4/1", "t559u", "5/003"],
                "tasks": ["488", "slice-a"],
                "agents": ["lead-mac"],
                "commits": ["6544fe424"],
                "tests": ["crates/a/tests/a.rs"],
                "deploys": ["2026-11-22-pr82", "77"],
                "artifacts": ["docs/a.md"],
                "discussions": ["owner-t559u"]}}
        ]
    });
    let specs = parse_mapping(&registry, 4).expect("a registry");
    assert_eq!(specs.len(), 2);
    assert_eq!(specs[0].kind, "domain");
    assert_eq!(specs[0].objectives, vec![1, 2]);
    assert_eq!(specs[1].parent.as_deref(), Some("domain-a"));
    assert_eq!(specs[1].files, vec!["crates/a/src/lib.rs".to_string()]);
    // `4/001` and `4/1` are one objective, shared with the parent.
    assert_eq!(specs[1].objectives, vec![1]);
    let refs: Vec<(&str, &str, bool)> = specs[1]
        .sources
        .iter()
        .map(|source| {
            (
                source.kind.as_str(),
                source.reference.as_str(),
                source.native.is_some(),
            )
        })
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
    // The Inspector receives every provenance link.
    let dir = std::env::temp_dir().join(format!(
        "spawn-reg-sources-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let reg_path = dir.join("registry.json");
    std::fs::write(&reg_path, registry.to_string()).expect("write registry");
    let mut row_mission = mission();
    row_mission["features_file"] = json!(reg_path.display().to_string());
    let answer = build(&[row_mission], &json!([]), &Value::Null, &json!([]), 0);
    let _ = std::fs::remove_dir_all(&dir);
    let row = answer["missions"][0]["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|feature| feature["id"] == "cap-a")
        .expect("cap-a feature row");
    let shown: Vec<&str> = row["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| source["ref"].as_str().unwrap())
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
    // While the mission is unknown (0) any mission's objective is native.
    let unknown = parse_mapping(&registry, 0).expect("mission add's unknown mission");
    assert!(unknown[1].objectives.contains(&3));

    // The legacy format still refuses one objective in two capabilities.
    let shared_legacy = json!({"features": [
        {"id": "a", "title": "A", "sources": [{"kind": "objective", "objective": 1}]},
        {"id": "b", "title": "B", "parent": "a",
         "sources": [{"kind": "objective", "objective": 1}]}
    ]});
    assert!(parse_mapping(&shared_legacy, 4).is_err());

    let node = |extra: serde_json::Value| {
        let mut node = json!({"id": "a", "title": "A"});
        for (key, value) in extra.as_object().unwrap() {
            node[key] = value.clone();
        }
        node
    };
    for bad in [
        // Registry fields without `schema_version` are a legacy typo.
        json!({"features": [node(json!({"provenance": {}}))]}),
        json!({"features": [node(json!({"status_note": "x"}))]}),
        json!({"initiative_id": "t559u", "features": []}),
        // Only version 1 is known.
        json!({"schema_version": 2, "features": []}),
        json!({"schema_version": "1", "features": []}),
        json!({"schema_version": 1, "features": [], "extra": true}),
        json!({"schema_version": 1, "features": [node(json!({"status": "live"}))]}),
        json!({"schema_version": 1, "features": [node(json!({"sources": []}))]}),
        json!({"schema_version": 1, "features": [
            node(json!({"provenance": {"objective": ["4/001"]}}))]}),
        json!({"schema_version": 1, "features": [
            node(json!({"provenance": {"objectives": "4/001"}}))]}),
        json!({"schema_version": 1, "features": [
            node(json!({"provenance": {"commits": [1]}}))]}),
        json!({"schema_version": 1, "features": [
            node(json!({"provenance": {"tests": [" "]}}))]}),
        json!({"schema_version": 1, "features": [node(json!({"status_note": 3}))]}),
    ] {
        assert!(parse_mapping(&bad, 4).is_err(), "refused: {bad}");
    }
}

/// The repository's own curated registry reads directly as mission 4's
/// map: every node, with its hierarchy, files, relations and native
/// objectives, instead of the flat objective fallback.
#[test]
fn the_repository_registry_reads_as_a_feature_map() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/feature-map/registry.json");
    let specs = read_mapping(&path, 4).expect("docs/feature-map/registry.json reads");
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the registry")).expect("JSON");
    let nodes = raw["features"].as_array().expect("features");
    assert_eq!(specs.len(), nodes.len());
    assert!(specs.len() >= 40, "the curated hierarchy, not a stub");
    let mut shared = std::collections::BTreeMap::<u32, usize>::new();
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
            .map(|file| file.as_str().unwrap())
            .collect();
        assert_eq!(spec.files, files, "{}", spec.id);
        let relations: Vec<(&str, &str)> = node["relations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|relation| {
                (
                    relation["kind"].as_str().unwrap(),
                    relation["target"].as_str().unwrap(),
                )
            })
            .collect();
        let parsed: Vec<(&str, &str)> = spec
            .relations
            .iter()
            .map(|relation| (relation.kind.as_str(), relation.target.as_str()))
            .collect();
        assert_eq!(parsed, relations, "{}", spec.id);
        let mut native: Vec<u32> = node["provenance"]["objectives"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry.as_str()?.strip_prefix("4/")?.parse().ok())
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        native.retain(|objective| seen.insert(*objective));
        assert_eq!(spec.objectives, native, "{}", spec.id);
        for objective in &spec.objectives {
            *shared.entry(*objective).or_default() += 1;
        }
        // Every provenance entry is a source; nothing is dropped.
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
        shared.values().any(|count| *count > 1),
        "parent and child nodes share objectives"
    );
    assert!(
        specs
            .iter()
            .flat_map(|spec| &spec.sources)
            .any(|source| source.reference == "external-objective:t559u"),
        "the initiative id is an external link, not a parse failure"
    );
    let summary = super::graph_summary(&specs);
    assert!(
        summary["hierarchy_roots"]
            .as_array()
            .is_some_and(|roots| !roots.is_empty())
    );
}

/// Every backlog objective is a native source of a non-domain capability
/// of the repository registry, nothing names one the backlog lacks, and
/// the owner-judged, unlanded 4/029 has a planned node of its own.
#[test]
fn the_repository_registry_maps_every_backlog_objective() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let specs = read_mapping(&root.join("docs/feature-map/registry.json"), 4)
        .expect("docs/feature-map/registry.json reads");
    let backlog: std::collections::BTreeSet<u32> = std::fs::read_dir(root.join("rsi/backlog"))
        .expect("rsi/backlog")
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            name.strip_suffix(".json")?.parse().ok()
        })
        .collect();
    let capabilities: std::collections::BTreeSet<u32> = specs
        .iter()
        .filter(|spec| spec.kind != "domain")
        .flat_map(|spec| spec.objectives.iter().copied())
        .collect();
    assert_eq!(capabilities, backlog, "every backlog objective is mapped");
    assert!(
        specs
            .iter()
            .flat_map(|spec| spec.objectives.iter())
            .all(|objective| backlog.contains(objective)),
        "no registry objective is missing from rsi/backlog"
    );
    let envelopes: Vec<&str> = specs
        .iter()
        .filter(|spec| spec.objectives.contains(&29))
        .map(|spec| spec.id.as_str())
        .collect();
    assert_eq!(
        envelopes,
        ["cap-resource-envelopes"],
        "4/029 is its own node"
    );
}

/// Live-truth scoping (the clean-slate `34/51 Planned` regression): a
/// mission-qualified `"<m>/<n>"` token binds ONLY on mission `m`. The
/// repository registry's archived `4/<n>` tokens therefore stay
/// `external-objective` provenance links when the registry is read for a
/// fresh Mission #1 with no objective declarations (the post-reset control
/// plane), instead of being rebound onto Mission #1's fresh objectives.
/// Bare `"<n>"` entries still bind to the active mission, and a
/// multi-mission registry keeps strict prefix isolation.
#[test]
#[allow(clippy::too_many_lines)] // one scoping contract over the real registry plus synthetic prefix/bare/multi cases
fn mission_qualified_objectives_are_strictly_scoped_and_bare_ones_bind() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let registry_path = root.join("docs/feature-map/registry.json");

    // Mission #4 owns the archived `4/<n>` objectives: cap-cli-entrypoint
    // names exactly `4/001` and binds it natively on mission 4.
    let m4 = read_mapping(&registry_path, 4).expect("docs/feature-map/registry.json reads");
    let cli4 = m4
        .iter()
        .find(|spec| spec.id == "cap-cli-entrypoint")
        .expect("cap-cli-entrypoint");
    assert_eq!(cli4.objectives, vec![1]);
    assert!(
        cli4.sources
            .iter()
            .any(|source| source.reference == "objective:4/001"),
        "{:?}",
        cli4.sources
    );

    // A fresh Mission #1 with Declared::none (clean-slate DB): the
    // single-prefix portable rebind must NOT rewrite the archived Mission #4
    // prefix onto Mission #1. The token stays an external provenance link,
    // the capability names no Mission #1 objective, and no registry source
    // becomes a native Mission #1 objective.
    let m1 = read_mapping(&registry_path, 1).expect("registry reads for mission 1");
    let cli1 = m1
        .iter()
        .find(|spec| spec.id == "cap-cli-entrypoint")
        .expect("cap-cli-entrypoint");
    assert!(cli1.objectives.is_empty(), "{:?}", cli1.objectives);
    assert!(
        cli1.sources
            .iter()
            .any(|source| source.reference == "external-objective:4/001"),
        "the archived token stays provenance metadata: {:?}",
        cli1.sources
    );
    assert!(
        !cli1
            .sources
            .iter()
            .any(|source| source.reference == "objective:1/001"),
        "no rebind onto mission 1: {:?}",
        cli1.sources
    );
    let native_m1: Vec<&str> = m1
        .iter()
        .flat_map(|spec| &spec.sources)
        .filter(|source| matches!(source.native, Some(Native::Objective { mission: 1, .. })))
        .map(|source| source.reference.as_str())
        .collect();
    assert!(
        native_m1.is_empty(),
        "no registry objective binds fresh mission 1: {native_m1:?}"
    );
    // Traceability is preserved across the whole archived prefix.
    assert!(
        m1.iter()
            .flat_map(|spec| &spec.sources)
            .any(|source| source.reference == "external-objective:4/243"),
        "a high-numbered archived token remains an external link"
    );

    // A synthetic single-prefix registry is strict too: `4/001`/`4/002` bind
    // only when read for mission 4.
    let single = json!({
        "schema_version": 1,
        "features": [
            {"id": "cap-a", "title": "A", "provenance": {"objectives": ["4/001", "4/002"]}}
        ]
    });
    let single_m1 = parse_mapping(&single, 1).expect("single-prefix registry on mission 1");
    assert!(single_m1[0].objectives.is_empty());
    assert_eq!(
        single_m1[0]
            .sources
            .iter()
            .map(|source| source.reference.as_str())
            .collect::<Vec<_>>(),
        vec!["external-objective:4/001", "external-objective:4/002"]
    );
    let single_m4 = parse_mapping(&single, 4).expect("single-prefix registry on mission 4");
    assert_eq!(single_m4[0].objectives, vec![1, 2]);

    let bare_registry = json!({
        "schema_version": 1,
        "features": [
            {
                "id": "cap-bare",
                "title": "Bare objective capability",
                "kind": "capability",
                "provenance": {"objectives": ["001", "29", "4/001", "t559u"]}
            }
        ]
    });
    let bare_m1 = parse_mapping(&bare_registry, 1).expect("bare objectives bind to mission 1");
    assert_eq!(bare_m1[0].objectives, vec![1, 29]);
    let refs_m1: Vec<&str> = bare_m1[0]
        .sources
        .iter()
        .map(|source| source.reference.as_str())
        .collect();
    assert_eq!(
        refs_m1,
        vec![
            "objective:1/001",
            "objective:1/029",
            "external-objective:4/001",
            "external-objective:t559u",
        ]
    );
    let bare_m4 = parse_mapping(&bare_registry, 4).expect("bare + 4/001 deduplicate on mission 4");
    assert_eq!(bare_m4[0].objectives, vec![1, 29]);
    assert_eq!(bare_m4[0].sources[0].reference, "objective:4/001");
    let bare_m0 = parse_mapping(&bare_registry, 0).expect("mission 0 keeps bare objectives native");
    assert_eq!(bare_m0[0].objectives, vec![1, 29, 1]);
    assert_eq!(bare_m0[0].sources[0].reference, "objective:001");
    assert_eq!(bare_m0[0].sources[2].reference, "objective:4/001");

    // Multi-mission registry (`4/001` and `5/003`) keeps strict isolation.
    let multi = json!({
        "schema_version": 1,
        "features": [
            {"id": "cap-a", "title": "A", "provenance": {"objectives": ["4/001", "5/003"]}}
        ]
    });
    let multi_m1 = parse_mapping(&multi, 1).expect("multi-mission read on 1");
    assert!(multi_m1[0].objectives.is_empty());
    let multi_m4 = parse_mapping(&multi, 4).expect("multi-mission read on 4");
    assert_eq!(multi_m4[0].objectives, vec![1]);
    assert_eq!(multi_m4[0].sources[1].reference, "external-objective:5/003");
}

/// Mission #1's OWN fresh objectives still drive the strict
/// planned -> implemented -> verified -> live chain: a Mission #1 objective
/// that declares a capability binds it through [`Declared`], and the cap is
/// `planned` until a landing record exists. The archived `4/*` registry
/// tokens stay foreign links and never hold the new mission's caps at
/// planned by proxy.
#[test]
fn mission_ones_own_declared_objectives_still_hold_their_capabilities_planned() {
    let registry = json!({
        "schema_version": 1,
        "features": [
            {"id": "cap-m1-work", "title": "Mission 1 work", "kind": "capability",
             "summary": "fresh mission work",
             "provenance": {"objectives": ["4/001"]}}
        ]
    });
    let objectives = json!([
        {"id": 1, "title": "Fresh Mission #1 objective", "status": "open",
         "landings": [], "solved_on_base": null, "feature": "cap-m1-work"}
    ]);
    let declared = Declared::of(&objectives);
    let specs = parse_mapping_declared(&registry, 1, &declared).expect("a declared registry reads");
    assert_eq!(specs[0].objectives, vec![1]);
    let native: Vec<&str> = specs[0]
        .sources
        .iter()
        .filter(|source| source.kind == "objective")
        .map(|source| source.reference.as_str())
        .collect();
    assert_eq!(native, ["objective:1/001"], "{:?}", specs[0].sources);
    assert!(
        specs[0]
            .sources
            .iter()
            .any(|source| source.reference == "external-objective:4/001"),
        "the archived token remains a link beside the new declaration"
    );
    let dir = std::env::temp_dir().join(format!(
        "spawn-reg-m1-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let reg_path = dir.join("registry.json");
    std::fs::write(&reg_path, registry.to_string()).expect("write registry");
    let mut owner = mission();
    owner["id"] = json!(1);
    owner["objectives"] = objectives;
    owner["features_file"] = json!(reg_path.display().to_string());
    let answer = build(&[owner], &json!([]), &Value::Null, &json!([]), 0);
    let _ = std::fs::remove_dir_all(&dir);
    let row = &answer["missions"][0]["features"][0];
    assert_eq!(row["objectives"], json!([1]), "{row}");
    assert_eq!(row["single_truth"]["kind"], "undefined", "{row}");
}

/// Phase 3: a backlog objective names the capability it advances
/// (`feature`), so a capability the registry gives no numeric provenance
/// is still bound to it, with the objective's title, and that objective's
/// records decide the capability's state.
#[test]
fn an_objective_that_names_its_capability_binds_it_and_decides_its_state() {
    let registry = json!({
        "schema_version": 1,
        "features": [
            {"id": "cap-engine", "title": "Engine", "kind": "capability",
             "summary": "runs the work", "provenance": {"commits": ["a".repeat(40)]},
             "verification": {"check": {"kind": "check", "name": "tests"}}}
        ]
    });
    let unmapped =
        parse_mapping_declared(&registry, 4, &Declared::none()).expect("a registry reads");
    assert!(
        unmapped[0].objectives.is_empty(),
        "nothing binds it without an objective naming it"
    );
    let objectives = json!([
        {"id": 7, "title": "Make the engine run", "status": "open", "landings": [],
         "solved_on_base": null, "feature": "cap-engine"}
    ]);
    let declared = Declared::of(&objectives);
    let specs = parse_mapping_declared(&registry, 4, &declared).expect("a registry reads");
    assert_eq!(specs[0].objectives, vec![7]);
    let native: Vec<(&str, Option<&str>)> = specs[0]
        .sources
        .iter()
        .filter(|source| source.kind == "objective")
        .map(|source| (source.reference.as_str(), source.title.as_deref()))
        .collect();
    assert_eq!(
        native,
        [("objective:4/007", Some("Make the engine run"))],
        "{:?}",
        specs[0].sources
    );
    // Its Single Truth state follows bound objective's verified proofs.
    let dir = std::env::temp_dir().join(format!(
        "spawn-reg-obj-bind-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let reg_path = dir.join("registry.json");
    std::fs::write(&reg_path, registry.to_string()).expect("write registry");
    let mut owner = mission();
    owner["objectives"] = objectives;
    owner["features_file"] = json!(reg_path.display().to_string());
    let unverified = build(&[owner.clone()], &json!([]), &Value::Null, &json!([]), 0);
    assert_eq!(
        unverified["missions"][0]["features"][0]["single_truth"]["kind"], "unproven",
        "{unverified}"
    );
    let ctx = SingleTruthContext {
        verified_tasks: vec![VerifiedTaskProof {
            task_id: 70,
            objective: Some(7),
            changed_files_set: std::collections::BTreeSet::new(),
            commit: "b".repeat(40),
            proof_hash: "c".repeat(64),
        }],
        ..Default::default()
    };
    let single_truth_by_mission = std::collections::BTreeMap::from([(4, ctx)]);
    let verified = build_with_fallback(
        &[owner],
        &json!([]),
        &Value::Null,
        &json!([]),
        None,
        None,
        &single_truth_by_mission,
        0,
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        verified["missions"][0]["features"][0]["single_truth"]["kind"], "verified",
        "{verified}"
    );
}

/// Phase 3: while a mission's objectives name their capabilities, the
/// registry's numeric provenance is read strictly. A historical
/// `"<mission>/<n>"` of another mission stays an `external-objective`
/// link instead of being rebound onto this mission, and a claim on an
/// objective that names another capability counts for nothing.
#[test]
fn a_declared_objective_stops_a_historical_prefix_from_being_rebound() {
    let registry = json!({
        "schema_version": 1,
        "features": [
            {"id": "cap-engine", "title": "Engine", "kind": "capability",
             "provenance": {"objectives": ["4/1"]}},
            {"id": "cap-store", "title": "Store", "kind": "capability"}
        ]
    });
    // With nothing declared, the mission-qualified `4/1` token is still
    // strictly scoped to Mission 4: read for Mission 12 it stays an external
    // link and names no objective of Mission 12 (the live-truth scoping
    // rule collapses the old single-prefix Rebound rewrite to Exact).
    let strict =
        parse_mapping_declared(&registry, 12, &Declared::none()).expect("a registry reads");
    assert!(
        strict[0].objectives.is_empty(),
        "{:?}",
        strict[0].objectives
    );
    assert_eq!(strict[0].sources[0].reference, "external-objective:4/1");
    // Mission 12's objective 1 names another capability: the historical
    // reference is a link, and claims nothing of this mission.
    let declared = Declared::of(&json!([
        {"id": 1, "title": "Keep the store", "feature": "cap-store"}
    ]));
    let specs = parse_mapping_declared(&registry, 12, &declared).expect("a registry reads");
    assert!(specs[0].objectives.is_empty(), "{:?}", specs[0].sources);
    assert_eq!(specs[0].sources[0].reference, "external-objective:4/1");
    assert_eq!(specs[1].objectives, vec![1]);
    assert_eq!(specs[1].sources[0].reference, "objective:12/001");
    // A bare claim on an objective that names another capability is none.
    let bare = json!({
        "schema_version": 1,
        "features": [
            {"id": "cap-engine", "title": "Engine", "kind": "capability",
             "provenance": {"objectives": ["001"]}},
            {"id": "cap-store", "title": "Store", "kind": "capability"}
        ]
    });
    let specs = parse_mapping_declared(&bare, 12, &declared).expect("a registry reads");
    assert!(specs[0].objectives.is_empty(), "{:?}", specs[0].sources);
    assert!(specs[0].sources.is_empty(), "{:?}", specs[0].sources);
    assert_eq!(specs[1].objectives, vec![1]);
}

fn resolve_repo_scenario_file(repo_root: &Path, raw: &str) -> Result<std::path::PathBuf, String> {
    let trimmed = raw.trim();
    let without_prefix = trimmed.strip_prefix("rsi/scenarios/").unwrap_or(trimmed);
    let rel = without_prefix.strip_suffix(".sh").unwrap_or(without_prefix);
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\\')
        || !Path::new(rel)
            .components()
            .all(|comp| matches!(comp, std::path::Component::Normal(_)))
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

/// Permanent Single Truth projection ratchet over `docs/feature-map/registry.json`:
/// `specs_for_with_fallback` parses all non-domain `verification` specs, every
/// `Scenario` resolves to a regular `.sh` file under `rsi/scenarios/`, and running
/// `build` yields `single_truth_counts.undefined == 0` across all 52 nodes
/// (including all 8 `domain` parent rollups) after the Wave 1B meta-node fold.
#[test]
fn the_repository_registry_has_complete_verification_and_zero_undefined_single_truth() {
    use spawn_core::feature_coverage::FeatureCheck;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let reg_path = repo_root.join("docs/feature-map/registry.json");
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
            resolve_repo_scenario_file(&repo_root, name)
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
