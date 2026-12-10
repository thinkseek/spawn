#![cfg(test)]

use std::path::Path;

use serde_json::{Value, json};

fn write_cp_fallback_fixture() -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-map-cp-fallback-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let reg_path = dir.join("registry.json");
    std::fs::write(
        &reg_path,
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "initiative_id": "t559u",
            "boundary": {
                "project_name": "Spawn",
                "description": "Spawn",
                "included_categories": [],
                "exclusions": []
            },
            "features": [
                {
                    "id": "dom-core",
                    "title": "Core Domain",
                    "kind": "domain",
                    "summary": "Core",
                    "files": [],
                    "relations": [],
                    "provenance": {}
                },
                {
                    "id": "cap-serve",
                    "title": "Serve API",
                    "kind": "capability",
                    "parent": "dom-core",
                    "summary": "Control plane API",
                    "files": ["crates/spawn-cli/src/serve.rs"],
                    "relations": [],
                    "provenance": {"objectives": ["4/001"]}
                }
            ]
        }))
        .expect("json"),
    )
    .expect("write fallback registry");
    (dir, reg_path)
}

#[test]
fn control_plane_missing_paths_fallback_safely_only_for_spawn_missions() {
    let (dir, reg_path) = write_cp_fallback_fixture();

    let canonical_spawn = Path::new("/home/worker/.local/share/spawn-rsi/missions/spawn.git");
    let cp = super::ControlPlaneFallback {
        registry: &reg_path,
        canonical_spawn_repo: Some(canonical_spawn),
    };
    let spawn_mission = json!({
        "id": 4,
        "text": "Spawn RSI",
        "state": "open",
        "sources": ["/home/worker/.local/share/spawn-rsi/missions/spawn.git"],
        "accept": "review",
        "backlog": "/nonexistent/worker/backlog",
        "backlog_error": "read /nonexistent/worker/backlog: No such file or directory",
        "features_file": "../docs/feature-map/registry.json",
        "objectives": [],
        "shipped_by_deploy": true
    });
    let map = super::build_with_fallback(
        std::slice::from_ref(&spawn_mission),
        &json!([]),
        &Value::Null,
        &json!([]),
        None,
        Some(cp),
        &std::collections::BTreeMap::new(),
        123,
    );
    let row = &map["missions"][0];
    assert_eq!(row["features"].as_array().map(Vec::len), Some(2));
    assert_eq!(row["mapping"]["kind"], "file");
    assert_eq!(row["mapping"]["path"], reg_path.display().to_string());
    assert_eq!(row["mapping"]["error"], Value::Null);
    assert_eq!(row["mapping"]["fallback"], true);
    assert_eq!(
        row["mapping"]["configured_path"],
        "/nonexistent/worker/backlog/../docs/feature-map/registry.json"
    );
    assert_eq!(row["backlog_error"], Value::Null);
    assert_eq!(row["backlog_mode"], "control_plane_registry");
    assert_eq!(
        row["backlog_configured_path"],
        "/nonexistent/worker/backlog"
    );

    // Corrupt backlog errors must STILL surface even when control-plane registry fallback is active.
    let mut corrupt_backlog = spawn_mission.clone();
    corrupt_backlog["backlog_error"] = json!("parse /nonexistent/001.json: expected value");
    let corrupt_map = super::build_with_fallback(
        std::slice::from_ref(&corrupt_backlog),
        &json!([]),
        &Value::Null,
        &json!([]),
        None,
        Some(cp),
        &std::collections::BTreeMap::new(),
        123,
    );
    assert_eq!(
        corrupt_map["missions"][0]["backlog_error"],
        "parse /nonexistent/001.json: expected value"
    );
    assert_eq!(corrupt_map["missions"][0]["backlog_mode"], "error");

    // Spawn mission with features_file unset AND missing backlog still recovers cleanly.
    let mut unset_file = spawn_mission.clone();
    unset_file["features_file"] = Value::Null;
    unset_file["backlog"] = Value::Null;
    let (specs_unset, _, mapping_unset) = super::specs_for_with_fallback(&unset_file, Some(cp));
    assert_eq!(specs_unset.len(), 2);
    assert_eq!(mapping_unset["kind"], "file");
    assert_eq!(mapping_unset["fallback"], true);
    assert_eq!(mapping_unset["error"], Value::Null);

    // Remote GitHub URLs with explicit standard default port or SCP SSH syntax recover Spawn features.
    for accepted_source in [
        "https://github.com:443/thinkseek/spawn.git",
        "https://github.com/thinkseek/spawn",
        "ssh://git@github.com:22/thinkseek/spawn.git",
        "git@github.com:thinkseek/spawn.git",
    ] {
        let mut remote_mission = spawn_mission.clone();
        remote_mission["sources"] = json!([accepted_source]);
        let (specs_remote, _, map_remote) =
            super::specs_for_with_fallback(&remote_mission, Some(cp));
        assert_eq!(specs_remote.len(), 2, "accepted source: {accepted_source}");
        assert_eq!(map_remote["fallback"], true, "{accepted_source}");
        assert_eq!(map_remote["error"], Value::Null, "{accepted_source}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn control_plane_fallback_refuses_external_missions_and_corrupt_files() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-map-cp-neg-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let reg_path = dir.join("registry.json");
    std::fs::write(
        &reg_path,
        r#"{"schema_version":1,"initiative_id":"t","boundary":{"project_name":"Spawn","description":"d","included_categories":[],"exclusions":[]},"features":[{"id":"cap-a","title":"A","kind":"capability","summary":"a","files":[],"relations":[],"provenance":{}}]}"#,
    )
    .expect("write fallback registry");
    let canonical_spawn = Path::new("/home/worker/.local/share/spawn-rsi/missions/spawn.git");
    let cp = super::ControlPlaneFallback {
        registry: &reg_path,
        canonical_spawn_repo: Some(canonical_spawn),
    };

    // Mirrors, non-canonical `/missions/spawn.git` suffixes (even if shipped_by_deploy: true),
    // wrong ports, lookalike hosts, and file:// URLs must NEVER receive Spawn features.
    for (idx, source, shipped_flag) in [
        (
            9,
            "/home/worker/.local/share/spawn-rsi/missions/acme.git",
            false,
        ),
        (
            10,
            "https://mirror.example/github.com/thinkseek/spawn.git",
            false,
        ),
        (11, "/worker/owner-fork/missions/spawn.git", true),
        (12, "https://github.com:8443/thinkseek/spawn.git", false),
        (13, "https://github.com:22/thinkseek/spawn.git", false),
        (14, "https://evil-github.com/thinkseek/spawn.git", false),
        (15, "https://github.com/other/thinkseek/spawn.git", false),
        (16, "https://github.com/thinkseek/spawn.git.bak", false),
        (
            17,
            "git@mirror.example:github.com/thinkseek/spawn.git",
            false,
        ),
        (18, "file:///home/u/github.com/thinkseek/spawn.git", false),
    ] {
        let external_mission = json!({
            "id": idx,
            "sources": [source],
            "backlog": "/nonexistent/acme/backlog",
            "backlog_error": "missing",
            "features_file": "../docs/feature-map/registry.json",
            "objectives": [],
            "shipped_by_deploy": shipped_flag
        });
        let (ext_specs, _, ext_map) = super::specs_for_with_fallback(&external_mission, Some(cp));
        assert!(ext_specs.is_empty(), "must refuse {source}");
        assert_eq!(ext_map["kind"], "objectives", "{source}");
        assert!(ext_map["error"].as_str().is_some(), "{source}");
    }

    let corrupt_local = dir.join("corrupt.json");
    std::fs::write(&corrupt_local, "{not valid json").expect("write corrupt");
    let spawn_corrupt = json!({
        "id": 4,
        "sources": ["/home/worker/.local/share/spawn-rsi/missions/spawn.git"],
        "features_file": corrupt_local.display().to_string(),
        "objectives": [],
        "shipped_by_deploy": true
    });
    let (corrupt_specs, _, corrupt_map) = super::specs_for_with_fallback(&spawn_corrupt, Some(cp));
    assert!(corrupt_specs.is_empty());
    assert_eq!(corrupt_map["kind"], "objectives");
    assert!(corrupt_map["error"].as_str().unwrap().contains("parse "));

    let missing_reg = dir.join("nope.json");
    let missing_cp = super::ControlPlaneFallback {
        registry: &missing_reg,
        canonical_spawn_repo: Some(canonical_spawn),
    };
    let spawn_missing = json!({
        "id": 4,
        "sources": ["/home/worker/.local/share/spawn-rsi/missions/spawn.git"],
        "backlog": "/nonexistent/worker/backlog",
        "features_file": "../docs/feature-map/registry.json",
        "objectives": [],
        "shipped_by_deploy": true
    });
    let (miss_specs, _, miss_map) =
        super::specs_for_with_fallback(&spawn_missing, Some(missing_cp));
    assert!(miss_specs.is_empty());
    assert_eq!(miss_map["kind"], "objectives");
    let err_msg = miss_map["error"].as_str().expect("error");
    assert!(err_msg.contains("fallback registry"), "{err_msg}");

    // Without configured canonical_spawn_repo, local paths do not match while remote GitHub still does.
    let no_local_cp = super::ControlPlaneFallback {
        registry: &reg_path,
        canonical_spawn_repo: None,
    };
    let (nolocal_specs, _, _) = super::specs_for_with_fallback(&spawn_missing, Some(no_local_cp));
    assert!(nolocal_specs.is_empty());
    let mut github_missing = spawn_missing.clone();
    github_missing["sources"] = json!(["https://github.com:443/thinkseek/spawn.git"]);
    let (gh_specs, _, gh_map) = super::specs_for_with_fallback(&github_missing, Some(no_local_cp));
    assert_eq!(gh_specs.len(), 1);
    assert_eq!(gh_map["fallback"], true);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn external_mission_preserves_missing_backlog_error_even_with_cp_fallback() {
    let (dir, reg_path) = write_cp_fallback_fixture();
    let canonical_spawn = Path::new("/home/worker/.local/share/spawn-rsi/missions/spawn.git");
    let cp = super::ControlPlaneFallback {
        registry: &reg_path,
        canonical_spawn_repo: Some(canonical_spawn),
    };
    let external_mission = json!({
        "id": 9,
        "sources": ["https://github.com/other/project.git"],
        "backlog": "/nonexistent/acme/backlog",
        "backlog_error": "missing",
        "features_file": "../docs/feature-map/registry.json",
        "objectives": [],
        "shipped_by_deploy": false
    });
    let answer = super::build_with_fallback(
        std::slice::from_ref(&external_mission),
        &json!([]),
        &Value::Null,
        &json!([]),
        None,
        Some(cp),
        &std::collections::BTreeMap::new(),
        123,
    );
    assert_eq!(answer["missions"][0]["backlog_error"], "missing");
    assert_eq!(answer["missions"][0]["backlog_mode"], "error");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 3: a mission whose backlog is a directory of its source's main
/// (`backlog_mirror`) reads its registry from that mirror at main, never
/// from this host's disk or the control plane's registry; with no registry
/// on main and none named, each objective is its own capability, quietly;
/// a named one main does not hold says so.
#[test]
fn a_mirror_backed_mission_reads_its_registry_at_main() {
    use crate::sources::test_git;
    let (dir, reg_path) = write_cp_fallback_fixture();
    let work = dir.join("acme");
    std::fs::create_dir_all(work.join("docs/feature-map")).expect("the registry's place");
    std::fs::copy(&reg_path, work.join("docs/feature-map/registry.json")).expect("the registry");
    let path = work.display().to_string();
    test_git(&["init", "-q", "-b", "main", &path]).expect("init");
    test_git(&["-C", &path, "add", "-A"]).expect("add");
    test_git(&["-C", &path, "commit", "-q", "-m", "registry"]).expect("commit");
    let mirror = work.join(".git").display().to_string();
    let canonical_spawn = Path::new("/home/worker/.local/share/spawn-rsi/missions/spawn.git");
    let cp = super::ControlPlaneFallback {
        registry: Path::new("/nonexistent/control-plane/registry.json"),
        canonical_spawn_repo: Some(canonical_spawn),
    };
    let mission = json!({
        "id": 9,
        "text": "acme: Core",
        "state": "open",
        "sources": [path],
        "accept": "gate",
        "backlog": "rsi/backlog/core",
        "backlog_mirror": mirror,
        "backlog_error": null,
        "features_file": null,
        "objectives": [{"id": 1, "title": "One"}],
    });
    let (specs, _, mapping) = super::specs_for_with_fallback(&mission, Some(cp));
    assert_eq!(specs.len(), 2, "{mapping}");
    assert_eq!(mapping["kind"], "file");
    assert_eq!(mapping["path"], "main:docs/feature-map/registry.json");
    assert_eq!(mapping["mirror"], true);
    assert_eq!(mapping["error"], Value::Null);

    let mut named = mission.clone();
    named["features_file"] = json!("docs/missing.json");
    let (specs, _, mapping) = super::specs_for_with_fallback(&named, Some(cp));
    assert_eq!(specs.len(), 1, "the objective is its own capability");
    assert_eq!(mapping["kind"], "objectives");
    assert_eq!(
        mapping["error"],
        "main:docs/missing.json is not in the source's main"
    );

    let mut bare = mission.clone();
    bare["backlog_mirror"] = json!(dir.join("empty.git").display().to_string());
    test_git(&[
        "init",
        "-q",
        "--bare",
        "-b",
        "main",
        &dir.join("empty.git").display().to_string(),
    ])
    .expect("an empty mirror");
    let (specs, _, mapping) = super::specs_for_with_fallback(&bare, Some(cp));
    assert_eq!(specs.len(), 1);
    assert_eq!(mapping["kind"], "objectives");
    assert!(mapping["error"].is_string(), "main is unborn: {mapping}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A thin control plane's `backlog_mirror` that is no mirror (no `HEAD`)
/// is named as such, and no `.sources-<name>.lock` is created for it.
#[test]
fn a_mirror_without_head_is_refused_without_locking() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-map-no-mirror-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".sources")).expect("the root's .sources");
    let mission = json!({
        "id": 9,
        "backlog_mirror": dir.join(".sources/absent.git").display().to_string(),
        "features_file": null,
        "objectives": [{"id": 1, "title": "One"}],
    });
    let (specs, _, mapping) = super::specs_for_with_fallback(&mission, None);
    assert_eq!(specs.len(), 1);
    assert_eq!(mapping["kind"], "objectives");
    let error = mapping["error"].as_str().expect("an error");
    assert!(error.contains("not a mirror of its own"), "{error}");
    let locks: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .map(|entry| entry.expect("entry").file_name())
        .filter(|name| name.to_string_lossy().ends_with(".lock"))
        .collect();
    assert!(
        locks.is_empty(),
        "no lock beside the root's .sources: {locks:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
