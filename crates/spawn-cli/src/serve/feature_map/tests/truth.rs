#![cfg(test)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{
    TruthCache, compute_or_get_truth_answer, resolve_truth_target, with_test_default_project,
};
use crate::config::FeatureCoverageSource;
use crate::serve::answers;
use crate::serve::feature_map::truth_target::mission_truth_target;

struct TempRepo(PathBuf);

impl TempRepo {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("spawn-truth-api-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(root: &std::path::Path, args: &[&str]) -> String {
    let root_str = root.to_string_lossy().to_string();
    let mut full = vec!["-C", &root_str];
    full.extend_from_slice(args);
    crate::sources::test_git(&full).unwrap()
}

fn write_fixture_repo(root: &std::path::Path, declare_dep: bool, add_domain_file: bool) {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("docs/feature-map")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub mod a;\npub mod b;\n").unwrap();
    std::fs::write(
        root.join("src/a.rs"),
        "use crate::b::val;\npub fn f() -> u32 { val() }\n",
    )
    .unwrap();
    std::fs::write(root.join("src/b.rs"), "pub fn val() -> u32 { 7 }\n").unwrap();

    let relations = if declare_dep {
        json!([{"kind": "depends_on", "target": "cap-b"}])
    } else {
        json!([])
    };
    let domain_files = if add_domain_file {
        json!(["src/lib.rs"])
    } else {
        json!([])
    };
    let registry = json!({
        "schema_version": 1,
        "initiative_id": "fx",
        "boundary": {
            "project_name": "TruthSample",
            "description": "Fixture for /api/features/truth",
            "included_categories": ["tracked-source"],
            "exclusions": []
        },
        "features": [
            {
                "id": "dom-root",
                "title": "Root Domain",
                "kind": "domain",
                "summary": "Domain root",
                "files": domain_files,
                "relations": [],
                "provenance": {}
            },
            {
                "id": "cap-a",
                "title": "Feature A",
                "kind": "capability",
                "parent": "dom-root",
                "summary": "Depends on B in code",
                "files": ["src/a.rs"],
                "relations": relations,
                "provenance": {}
            },
            {
                "id": "cap-b",
                "title": "Feature B",
                "kind": "capability",
                "parent": "dom-root",
                "summary": "Library base",
                "files": ["Cargo.toml", "src/b.rs", "src/lib.rs"],
                "relations": [],
                "provenance": {}
            }
        ]
    });
    std::fs::write(
        root.join("docs/feature-map/registry.json"),
        format!("{}\n", serde_json::to_string_pretty(&registry).unwrap()),
    )
    .unwrap();
}

fn init_git_commit(root: &std::path::Path, msg: &str) {
    if !root.join(".git").exists() {
        crate::sources::test_git(&[
            "init",
            "-q",
            "--initial-branch=main",
            &root.to_string_lossy(),
        ])
        .unwrap();
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", msg]);
}

fn snapshot_mtimes(root: &std::path::Path) -> BTreeMap<PathBuf, (u64, u128)> {
    let mut out = BTreeMap::new();
    for rel in [
        "Cargo.toml",
        "src/a.rs",
        "src/b.rs",
        "docs/feature-map/registry.json",
    ] {
        let p = root.join(rel);
        let meta = std::fs::metadata(&p).unwrap();
        let nanos = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        out.insert(p, (meta.len(), nanos));
    }
    out
}

#[test]
fn truth_payload_etag_cache_hit_and_invalidation_on_registry_and_head() {
    let repo = TempRepo::new("cache-invalidation");
    write_fixture_repo(&repo.0, false, true);
    init_git_commit(&repo.0, "initial");
    let reg_path = repo.0.join("docs/feature-map/registry.json");
    let before = snapshot_mtimes(&repo.0);

    let mut cache = TruthCache::new(16);
    let (first, hit1) = compute_or_get_truth_answer(&repo.0, &reg_path, "2026-11-26", &mut cache);
    assert!(!hit1);
    assert_eq!(first.status, 200);
    let etag1 = first.etag.as_deref().expect("weak etag").to_string();
    assert!(etag1.starts_with("W/\""));
    assert!(answers::not_modified(Some(&etag1), &etag1));

    // Strictly read-only: zero files on disk were modified.
    assert_eq!(snapshot_mtimes(&repo.0), before);

    let payload1: Value = serde_json::from_str(&first.body).unwrap();
    assert_eq!(payload1["project"], "TruthSample");
    assert_eq!(payload1["counts"]["under_declared"], 1);
    assert_eq!(payload1["counts"]["enforced_violations"], 1);
    assert_eq!(payload1["purity"]["clean"], false);
    assert_eq!(payload1["purity"]["counts"]["error"], 1);
    let head1 = payload1["git_head"].as_str().unwrap().to_string();

    // Repeated request hits cache and keeps exact weak ETag.
    let (second, hit2) = compute_or_get_truth_answer(&repo.0, &reg_path, "2026-11-26", &mut cache);
    assert!(hit2);
    assert_eq!(second.etag.as_deref(), Some(etag1.as_str()));

    // Editing registry.json changes mtime/size and invalidates the cache.
    write_fixture_repo(&repo.0, true, false);
    let (third, hit3) = compute_or_get_truth_answer(&repo.0, &reg_path, "2026-11-26", &mut cache);
    assert!(!hit3);
    let etag3 = third.etag.as_deref().expect("updated etag");
    assert_ne!(etag3, etag1);
    let payload3: Value = serde_json::from_str(&third.body).unwrap();
    assert_eq!(payload3["counts"]["under_declared"], 0);
    assert_eq!(payload3["counts"]["enforced_violations"], 0);
    assert_eq!(payload3["purity"]["clean"], true);

    // Committing to git changes HEAD and invalidates the cache even with identical registry bytes.
    init_git_commit(&repo.0, "declare dependency and clean domain");
    let (fourth, hit4) = compute_or_get_truth_answer(&repo.0, &reg_path, "2026-11-26", &mut cache);
    assert!(!hit4);
    let payload4: Value = serde_json::from_str(&fourth.body).unwrap();
    let head4 = payload4["git_head"].as_str().unwrap().to_string();
    assert_ne!(head4, head1);
    assert_ne!(fourth.etag.as_deref(), Some(etag3));
}

#[test]
fn truth_cache_evicts_oldest_entries_beyond_bound() {
    let mut cache = TruthCache::new(2);
    let ans = std::sync::Arc::new(answers::Answer::new(
        200,
        "{}".to_string(),
        Some("W/\"1\"".to_string()),
    ));
    for idx in 0..4 {
        let key = super::TruthCacheKey {
            canonical_root: PathBuf::from(format!("/repo-{idx}")),
            canonical_registry: PathBuf::from(format!(
                "/repo-{idx}/docs/feature-map/registry.json"
            )),
            registry_mtime_nanos: 1,
            registry_size: 2,
            git_head: None,
            today: "2026-11-26".to_string(),
        };
        cache.insert(key, std::sync::Arc::clone(&ans));
    }
    assert_eq!(cache.entries.len(), 2);
    assert_eq!(cache.entries[0].0.canonical_root, PathBuf::from("/repo-2"));
    assert_eq!(cache.entries[1].0.canonical_root, PathBuf::from("/repo-3"));
}

#[test]
fn query_project_and_mission_resolution_enforces_boundaries() {
    let repo = TempRepo::new("query-resolve");
    write_fixture_repo(&repo.0, true, false);
    let reg_path = repo.0.join("docs/feature-map/registry.json");

    with_test_default_project(&repo.0, &reg_path, || {
        assert!(resolve_truth_target("").is_ok());
        assert!(resolve_truth_target("project=TruthSample").is_ok());
        assert!(resolve_truth_target("project=truthsample").is_ok());
        assert!(resolve_truth_target("project=default").is_ok());

        let (empty_st, empty_body) = resolve_truth_target("project=").unwrap_err();
        assert_eq!(empty_st, 400);
        assert_eq!(empty_body["code"], "bad_project");

        let (bare_st, bare_body) = resolve_truth_target("project").unwrap_err();
        assert_eq!(bare_st, 400);
        assert_eq!(bare_body["code"], "bad_project");

        let (missing_st, missing_body) =
            resolve_truth_target("project=../../etc/passwd").unwrap_err();
        assert_eq!(missing_st, 404);
        assert_eq!(missing_body["code"], "project_not_found");

        let (bad_mission_st, bad_mission_body) = resolve_truth_target("mission=abc").unwrap_err();
        assert_eq!(bad_mission_st, 400);
        assert_eq!(bad_mission_body["code"], "bad_mission");
    });

    let missing_default_reg = repo.0.join("docs/feature-map/missing.json");
    with_test_default_project(&repo.0, &missing_default_reg, || {
        let (st, body) = resolve_truth_target("project=default").unwrap_err();
        assert_eq!(st, 404);
        assert_eq!(body["code"], "project_not_found");
    });
}

/// A mission's truth target is read only: a live repository in place, and
/// on a deployment that serves a precomputed snapshot (no source tree) the
/// deployment's own project, which the unscoped route reads too.
#[test]
fn a_mission_truth_target_is_resolved_read_only() {
    let repo = TempRepo::new("mission-target");
    write_fixture_repo(&repo.0, true, false);
    let reg_path = repo.0.join("docs/feature-map/registry.json");
    with_test_default_project(&repo.0, &reg_path, || {
        let live = FeatureCoverageSource::LiveRepo {
            root: PathBuf::from("/srv/mission"),
            registry: PathBuf::from("/srv/mission/docs/feature-map/registry.json"),
        };
        assert_eq!(
            mission_truth_target(live).expect("a live repository"),
            (
                PathBuf::from("/srv/mission"),
                PathBuf::from("/srv/mission/docs/feature-map/registry.json")
            )
        );
        let snapshot = FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: PathBuf::from("/srv/current/feature-coverage.json"),
        };
        assert_eq!(
            mission_truth_target(snapshot.clone()).expect("the deployment's project"),
            resolve_truth_target("").expect("the unscoped target")
        );
        let missing = repo.0.join("docs/feature-map/missing.json");
        with_test_default_project(&repo.0, &missing, || {
            let (status, body) = mission_truth_target(snapshot).unwrap_err();
            assert_eq!(status, 404);
            assert_eq!(body["code"], "registry_not_found");
        });
    });
}

/// A deterministic 40-hex release head for snapshot-truth fixtures.
const SNAP_TRUTH_HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Materialize a pinned release directory containing the sibling
/// `registry.json` (exact fixture bytes), a bound `feature-coverage.json`
/// and the exact `feature-truth.json` payload the `spawn features truth`
/// CLI writes (the route payload plus `snapshot_head`/`registry_sha256`).
/// Returns the coverage snapshot path the handler resolves.
fn write_truth_release(release: &Path, repo_root: &Path, registry: &Path) -> PathBuf {
    std::fs::create_dir_all(release).unwrap();
    let registry_bytes = std::fs::read(registry).unwrap();
    let release_registry = release.join("registry.json");
    std::fs::write(&release_registry, &registry_bytes).unwrap();
    let registry_sha = crate::feature_landings::sha256_hex(&registry_bytes);
    let mut coverage = crate::feature_inventory::api_coverage_snapshot_payload(repo_root, registry)
        .expect("the coverage payload builds");
    coverage.snapshot_head = Some(SNAP_TRUTH_HEAD.to_string());
    coverage.registry_sha256 = Some(registry_sha.clone());
    let coverage_path = release.join("feature-coverage.json");
    std::fs::write(
        &coverage_path,
        serde_json::to_string_pretty(&coverage).expect("coverage json"),
    )
    .unwrap();
    let mut truth = crate::serve::feature_map::build_truth_payload(
        repo_root,
        registry,
        Some(SNAP_TRUTH_HEAD),
        "2026-12-06",
    )
    .expect("the truth payload builds");
    let object = truth.as_object_mut().expect("truth is an object");
    object.insert("snapshot_head".to_string(), json!(SNAP_TRUTH_HEAD));
    object.insert("registry_sha256".to_string(), json!(registry_sha));
    std::fs::write(
        release.join("feature-truth.json"),
        serde_json::to_vec_pretty(&truth).expect("truth json"),
    )
    .unwrap();
    coverage_path
}

/// A precomputed snapshot host serves the verified sibling
/// `feature-truth.json` as the exact truth payload (with its ETag), bound to
/// the coverage snapshot and the pinned registry bytes.
#[test]
fn a_precomputed_snapshot_serves_the_verified_sibling_truth() {
    let repo = TempRepo::new("snapshot-truth-ok");
    write_fixture_repo(&repo.0, true, false);
    let reg_path = repo.0.join("docs/feature-map/registry.json");
    let release = repo.0.join("release");
    let coverage = write_truth_release(&release, &repo.0, &reg_path);
    crate::serve::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: coverage,
        },
        || {
            let answer = super::super::feature_truth_answer("");
            assert_eq!(answer.status, 200, "{}", answer.body);
            let body: Value = serde_json::from_str(&answer.body).expect("json");
            assert_eq!(body["project"], "TruthSample");
            assert_eq!(body["snapshot_head"], SNAP_TRUTH_HEAD);
            let registry_sha = crate::feature_landings::sha256_hex(
                &std::fs::read(release.join("registry.json")).unwrap(),
            );
            assert_eq!(body["registry_sha256"], registry_sha);
            assert!(
                answer
                    .etag
                    .as_deref()
                    .is_some_and(|etag| etag.starts_with("W/\""))
            );
        },
    );
}

/// Missing `feature-truth.json` on a snapshot host is a structured 503
/// `snapshot_truth_unavailable` — never a crawl of the default/RSI root.
#[test]
fn a_precomputed_snapshot_without_truth_fails_closed_503() {
    let repo = TempRepo::new("snapshot-truth-missing");
    write_fixture_repo(&repo.0, true, false);
    let reg_path = repo.0.join("docs/feature-map/registry.json");
    let release = repo.0.join("release");
    std::fs::create_dir_all(&release).unwrap();
    let registry_bytes = std::fs::read(&reg_path).unwrap();
    std::fs::write(release.join("registry.json"), &registry_bytes).unwrap();
    let registry_sha = crate::feature_landings::sha256_hex(&registry_bytes);
    let mut coverage =
        crate::feature_inventory::api_coverage_snapshot_payload(&repo.0, &reg_path).unwrap();
    coverage.snapshot_head = Some(SNAP_TRUTH_HEAD.to_string());
    coverage.registry_sha256 = Some(registry_sha);
    let coverage_path = release.join("feature-coverage.json");
    std::fs::write(&coverage_path, serde_json::to_string(&coverage).unwrap()).unwrap();
    crate::serve::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: coverage_path,
        },
        || {
            let answer = super::super::feature_truth_answer("");
            assert_eq!(answer.status, 503, "{}", answer.body);
            let body: Value = serde_json::from_str(&answer.body).expect("json");
            assert_eq!(body["code"], "snapshot_truth_unavailable");
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("feature-truth.json"),
                "{}",
                body["error"]
            );
            assert_eq!(answer.etag, None);
        },
    );
}

/// Any binding mismatch — truth head, registry bytes, or a symlinked truth
/// entry refused by O_NOFOLLOW — fails closed with the same 503 code.
#[test]
fn a_tampered_or_symlinked_snapshot_truth_fails_closed_503() {
    // (1) The truth file names a different head than the coverage snapshot.
    let repo = TempRepo::new("snapshot-truth-head-tamper");
    write_fixture_repo(&repo.0, true, false);
    let reg_path = repo.0.join("docs/feature-map/registry.json");
    let release = repo.0.join("release");
    let coverage = write_truth_release(&release, &repo.0, &reg_path);
    let mut truth: Value =
        serde_json::from_slice(&std::fs::read(release.join("feature-truth.json")).unwrap())
            .unwrap();
    truth["snapshot_head"] = json!("b".repeat(40));
    std::fs::write(
        release.join("feature-truth.json"),
        serde_json::to_vec(&truth).unwrap(),
    )
    .unwrap();
    crate::serve::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: coverage.clone(),
        },
        || {
            let answer = super::super::feature_truth_answer("");
            assert_eq!(answer.status, 503);
            assert_eq!(
                serde_json::from_str::<Value>(&answer.body).unwrap()["code"],
                "snapshot_truth_unavailable"
            );
        },
    );

    // (2) The sibling registry bytes no longer hash to the bound digest.
    let repo2 = TempRepo::new("snapshot-truth-reg-tamper");
    write_fixture_repo(&repo2.0, true, false);
    let reg2 = repo2.0.join("docs/feature-map/registry.json");
    let release2 = repo2.0.join("release");
    let coverage2 = write_truth_release(&release2, &repo2.0, &reg2);
    let mut reg_bytes = std::fs::read(release2.join("registry.json")).unwrap();
    reg_bytes.push(b' ');
    std::fs::write(release2.join("registry.json"), reg_bytes).unwrap();
    crate::serve::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: coverage2,
        },
        || {
            let answer = super::super::feature_truth_answer("");
            assert_eq!(answer.status, 503);
            let body: Value = serde_json::from_str(&answer.body).unwrap();
            assert_eq!(body["code"], "snapshot_truth_unavailable");
            assert!(body["error"].as_str().unwrap().contains("registry.json"));
        },
    );

    // (3) feature-truth.json is a symlink: O_NOFOLLOW through the pinned
    // directory refuses it instead of following the redirect.
    let repo3 = TempRepo::new("snapshot-truth-symlink");
    write_fixture_repo(&repo3.0, true, false);
    let reg3 = repo3.0.join("docs/feature-map/registry.json");
    let release3 = repo3.0.join("release");
    let coverage3 = write_truth_release(&release3, &repo3.0, &reg3);
    std::fs::rename(
        release3.join("feature-truth.json"),
        release3.join("feature-truth.real.json"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        release3.join("feature-truth.real.json"),
        release3.join("feature-truth.json"),
    )
    .unwrap();
    crate::serve::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: coverage3,
        },
        || {
            let answer = super::super::feature_truth_answer("");
            assert_eq!(answer.status, 503, "{}", answer.body);
            let body: Value = serde_json::from_str(&answer.body).unwrap();
            assert_eq!(body["code"], "snapshot_truth_unavailable");
        },
    );
}

/// R7 of the 11-30 capability map audit, through the real store and the
/// route's own answer: `GET /api/features/truth?mission=4` on a deployment
/// that serves a precomputed coverage snapshot (gcp-edge) answered the
/// association write's 409 `registry_read_only` ("the association was not
/// saved"), and the map page swallowed it. It is a read: Spawn's mission
/// answers the deployment's own project, as the unscoped route does, and
/// another project's mission whose registry is not here answers that.
#[test]
fn a_mission_scoped_truth_read_never_answers_the_write_refusal() {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new("feature_truth_mission");
    let _store = spawn_postgres::PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("a schema of its own, migrated");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let mut client =
        postgres::Client::connect(&owner, postgres::NoTls).expect("the owner connects");
    let repo = TempRepo::new("mission-route");
    write_fixture_repo(&repo.0, true, false);
    let reg_path = repo.0.join("docs/feature-map/registry.json");
    let backlog = repo.0.join("rsi/backlog");
    std::fs::create_dir_all(&backlog).unwrap();
    // Mission 4 tracks Spawn's own repository (the canonical bare
    // repository this host derives, as gcp-edge's mission 4 does); mission 6
    // another project's. Both registries are on the old host's paths,
    // absent here.
    let spawn_repo = crate::config::canonical_spawn_mission_repo()
        .expect("HOME or a SPAWN_* path names Spawn's own mission repository");
    for (id, source, registry) in [
        (
            4_i64,
            spawn_repo.display().to_string(),
            "/srv/old-host/spawn-rsi/controllers/spawn/docs/feature-map/registry.json",
        ),
        (
            6_i64,
            "/srv/old-host/spawn-rsi/missions/supply-pa.git".to_string(),
            "/srv/old-host/spawn-rsi/controllers/supply-pa/docs/feature-map/registry.json",
        ),
    ] {
        client
            .query_one(
                "select spawn_control_record($1)",
                &[
                    &json!({"type": "mission.added", "id": id, "text": format!("mission {id}"),
                          "origin": "human", "sources": [source]}),
                ],
            )
            .expect("a mission");
        client
            .query_one(
                "select spawn_mission_configure($1, $2, $3, $4, $5)",
                &[
                    &id,
                    &"/g",
                    &"gate",
                    &None::<Value>,
                    &json!({"backlog": backlog.display().to_string(),
                            "resident": format!("rsi_{id}"),
                            "features": registry}),
                ],
            )
            .expect("configured");
    }
    // The snapshot deployment ships the full release quartet in `current/`
    // (registry, coverage, landings-adjacent truth): the truth route serves
    // the verified sibling feature-truth.json instead of crawling the
    // default project root.
    let current_dir = repo.0.join("current");
    let snapshot_coverage = write_truth_release(&current_dir, &repo.0, &reg_path);
    let snapshot = FeatureCoverageSource::PrecomputedSnapshot {
        snapshot_path: snapshot_coverage,
    };
    crate::serve::with_reader_url(&owner, || {
        crate::serve::with_test_feature_coverage_source(snapshot, || {
            with_test_default_project(&repo.0, &reg_path, || {
                let scoped = super::super::feature_truth_answer("mission=4");
                assert_eq!(scoped.status, 200, "{}", scoped.body);
                let body: Value = serde_json::from_str(&scoped.body).expect("json");
                assert_eq!(body["registry_path"], reg_path.display().to_string());
                assert_eq!(body["project"], "TruthSample");
                assert_eq!(body["snapshot_head"], SNAP_TRUTH_HEAD);
                let unscoped = super::super::feature_truth_answer("");
                assert_eq!(unscoped.status, 200, "{}", unscoped.body);
                assert_eq!(scoped.body, unscoped.body);
                // Another project's registry this host cannot read is that
                // read's own error, and a mission the store does not hold is
                // a plain 404: never the association write's refusal.
                let other = super::super::feature_truth_answer("mission=6");
                assert_eq!(other.status, 400, "{}", other.body);
                assert!(
                    other.body.contains("not_a_coverage_registry"),
                    "{}",
                    other.body
                );
                let absent = super::super::feature_truth_answer("mission=99");
                assert_eq!(absent.status, 404, "{}", absent.body);
                for refused in [&other.body, &absent.body] {
                    assert!(!refused.contains("registry_read_only"), "{refused}");
                }
            });
        });
    });
}
