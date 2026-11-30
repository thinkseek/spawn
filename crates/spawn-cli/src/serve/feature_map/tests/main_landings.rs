#![cfg(test)]

//! Main's release-built landings (C4 of the 11-30 capability map audit): a
//! capability that names no objective lands by the first-parent commits of
//! main that touched its deliverable files, read from the release's
//! `feature-landings.json`, where the factory ledger and the mission's
//! source repository are absent (the control plane on gcp-edge).

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::config::FeatureCoverageSource;
use crate::feature_landings::{LANDINGS_SCHEMA_VERSION, Landings, MainCommit};

use super::{
    CardCommits, Facts, MainFacts, MainLandings, Spec, derive, facts_of, mission, owner_landing_at,
    read_map, spec,
};

/// PR #304's squash merge on main, 2026-11-29 12:19Z: after the factory's
/// owner-typed deploy record of 11-27 07:16Z (`LIVE_ANCHOR_MS`).
const PR304_SHA: &str = "9e2d4d28121a6dd8a2fa56adce3d8ddaa71de16e";
const PR304_AT_MS: i64 = 1_795_954_742_000;
/// PR #127's squash merge, 2026-11-26 18:33Z: before that deploy record.
const PR127_SHA: &str = "593d419393c2fcca82504aded0aa3da5c247a138";
const PR127_AT_MS: i64 = 1_795_718_028_000;
/// `deploy.finished` 259291 (e0ab5c86, by owner): the live anchor the map
/// stood on during the audit.
const LIVE_ANCHOR_MS: i64 = 1_795_763_773_443;

fn commit(sha: &str, at_ms: i64, pr: u64) -> MainCommit {
    MainCommit {
        sha: sha.to_string(),
        at_ms,
        pr: Some(pr),
    }
}

fn files_only(id: &str, kind: &str, files: &[&str]) -> Spec {
    Spec {
        kind: kind.to_string(),
        files: files.iter().map(|path| (*path).to_string()).collect(),
        ..spec(id, &[])
    }
}

fn anchor() -> Value {
    json!({"event": 259_291, "at_ms": LIVE_ANCHOR_MS, "ok": true,
           "head": "e0ab5c860ff7af1edf005a1cc3783bf3c0c7be09", "by": "owner", "reason": ""})
}

fn with_main<'a>(deployments: &'a [Value], main: &'a BTreeMap<i64, &'a CardCommits>) -> Facts<'a> {
    Facts {
        main_landings: main,
        ..facts_of(&[], &[], deployments, &[])
    }
}

fn gap_kinds(feature: &Value) -> Vec<&str> {
    feature["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|gap| gap["kind"].as_str().unwrap())
        .collect()
}

/// A capability that names no objective and was planned (the 16 under-claims
/// of the audit: shipped, shown planned) is implemented by the newest commit
/// of main that touched its files: unverified, with the commit and its pull
/// request as evidence and linked sources, never `no_objective` or
/// `no_task`. Landed after the newest successful deploy, it is not live.
#[test]
fn a_files_only_capability_is_implemented_by_its_newest_commit_on_main() {
    let card = files_only(
        "cap-workspace-storage",
        "capability",
        &["crates/spawn-host/src/workspace_store.rs", "docs/d6.md"],
    );
    let deploys = [anchor()];
    let before = derive(&card, &mission(), &facts_of(&[], &[], &deploys, &[]));
    assert_eq!(before["state"], "planned", "{before}");
    assert_eq!(gap_kinds(&before), vec!["no_objective", "no_task"]);

    let cards: CardCommits = BTreeMap::from([(
        "cap-workspace-storage".to_string(),
        vec![
            commit(PR304_SHA, PR304_AT_MS, 304),
            commit(PR127_SHA, PR127_AT_MS, 127),
        ],
    )]);
    let main = BTreeMap::from([(4, &cards)]);
    let after = derive(&card, &mission(), &with_main(&deploys, &main));
    assert_eq!(after["state"], "implemented", "{after}");
    assert_eq!(after["implemented"], true);
    assert_eq!(after["planned"], false);
    assert_eq!(after["verified"], false);
    assert_eq!(after["live"], false);
    assert_eq!(after["complete"], false);
    assert_eq!(gap_kinds(&after), vec!["unverified", "not_deployed"]);
    assert_eq!(
        after["gaps"][0]["detail"],
        "last changed by commit 9e2d4d28121a (PR #304) on main; \
         no objective verification is recorded for it"
    );
    assert_eq!(
        after["gaps"][1]["detail"],
        "commit 9e2d4d28121a (PR #304) on main landed after the newest successful deploy"
    );
    assert_eq!(
        after["evidence"]["landings"],
        json!([{"kind": "main_commit", "objective": null, "task": null, "event": null,
                "at_ms": PR304_AT_MS, "commit": PR304_SHA, "base": null, "pr": 304,
                "commits": 2}])
    );
    assert_eq!(after["evidence"]["newest_landing_at_ms"], PR304_AT_MS);
    let sources = after["sources"].as_array().unwrap();
    let commit_source = sources
        .iter()
        .find(|source| source["ref"] == format!("commit:{PR304_SHA}"))
        .expect("the commit is a source");
    assert_eq!(
        commit_source["url"],
        format!("https://github.com/thinkseek/spawn/commit/{PR304_SHA}")
    );
    assert_eq!(commit_source["linked"], true);
    let pr_source = sources
        .iter()
        .find(|source| source["ref"] == "pr:304")
        .expect("the pull request is a source");
    assert_eq!(
        pr_source["url"],
        "https://github.com/thinkseek/spawn/pull/304"
    );
}

/// The live rule is the map's own and unchanged: a capability whose newest
/// commit on main is older than the newest successful deploy is live (still
/// unverified, never complete); a mission no deploy ships never is.
#[test]
fn a_commit_on_main_before_the_newest_deploy_is_live_by_the_maps_rule() {
    let card = files_only(
        "cap-web-session-trace-views",
        "capability",
        &["web/src/trace.ts"],
    );
    let cards: CardCommits = BTreeMap::from([(
        "cap-web-session-trace-views".to_string(),
        vec![commit(PR127_SHA, PR127_AT_MS, 127)],
    )]);
    let main = BTreeMap::from([(4, &cards)]);
    let deploys = [anchor()];
    let live = derive(&card, &mission(), &with_main(&deploys, &main));
    assert_eq!(live["state"], "live", "{live}");
    assert_eq!(live["verified"], false);
    assert_eq!(live["complete"], false);
    assert_eq!(gap_kinds(&live), vec!["unverified"]);
    assert_eq!(live["evidence"]["deploy"]["event"], 259_291);

    let mut unshipped = mission();
    unshipped["shipped_by_deploy"] = json!(false);
    let elsewhere = derive(&card, &unshipped, &with_main(&deploys, &main));
    assert_eq!(elsewhere["state"], "implemented", "{elsewhere}");
    assert!(gap_kinds(&elsewhere).contains(&"live_not_observable"));
}

/// Commits on main never land a capability that names objectives (its
/// objectives decide, as `cap-resource-envelopes`' never-landed 4/029
/// does), a domain (rolled up from its children) or a research initiative
/// (research, not a deliverable); nor a card the landings do not list, nor
/// a card of another mission.
#[test]
fn commits_on_main_land_only_files_only_deliverables_of_their_mission() {
    let ids = [
        "cap-resource-envelopes",
        "domain-x",
        "t567u-research",
        "cap-files",
    ];
    let cards: CardCommits = ids
        .iter()
        .map(|id| ((*id).to_string(), vec![commit(PR127_SHA, PR127_AT_MS, 127)]))
        .collect();
    let main = BTreeMap::from([(4, &cards)]);
    let deploys = [anchor()];
    let facts = with_main(&deploys, &main);
    let objective_card = Spec {
        files: vec!["rsi/scenarios/nightly/029.sh".to_string()],
        ..spec("cap-resource-envelopes", &[1])
    };
    let feature = derive(&objective_card, &mission(), &facts);
    assert_eq!(feature["state"], "planned", "{feature}");
    assert!(gap_kinds(&feature).contains(&"not_landed"));
    for card in [
        files_only("domain-x", "domain", &["crates/x/src/lib.rs"]),
        files_only(
            "t567u-research",
            "research-initiative",
            &["crates/x/src/lib.rs"],
        ),
        files_only("cap-unlisted", "capability", &["crates/x/src/lib.rs"]),
    ] {
        let feature = derive(&card, &mission(), &facts);
        assert_eq!(feature["state"], "planned", "{feature}");
        assert_eq!(feature["evidence"]["landings"], json!([]), "{feature}");
    }
    let mut other = mission();
    other["id"] = json!(6);
    let feature = derive(
        &files_only("cap-files", "capability", &["crates/x/src/lib.rs"]),
        &other,
        &facts,
    );
    assert_eq!(feature["state"], "planned", "{feature}");
}

/// A gated owner landing and a commit on main: the newer one is the
/// landing (the gate's record when both are one moment).
#[test]
fn the_newer_of_a_gated_landing_and_a_commit_on_main_is_the_landing() {
    let path = "crates/spawn-cli/src/serve/feature_map.rs";
    let card = files_only("cap-owner-landed", "capability", &[path]);
    let owner = owner_landing_at(path);
    let gated_at = owner[&4][path].at_ms;
    for (at_ms, kind) in [
        (gated_at + 1, "main_commit"),
        (gated_at, "owner_landing"),
        (gated_at - 1, "owner_landing"),
    ] {
        let cards: CardCommits = BTreeMap::from([(
            "cap-owner-landed".to_string(),
            vec![commit(PR304_SHA, at_ms, 304)],
        )]);
        let main = BTreeMap::from([(4, &cards)]);
        let facts = Facts {
            owner_file_landings: &owner,
            main_landings: &main,
            ..facts_of(&[], &[], &[], &[])
        };
        let feature = derive(&card, &mission(), &facts);
        assert_eq!(feature["state"], "implemented", "{feature}");
        assert_eq!(
            feature["evidence"]["landings"][0]["kind"], kind,
            "{feature}"
        );
        assert_eq!(
            feature["evidence"]["landings"].as_array().map(Vec::len),
            Some(1)
        );
    }
}

fn landings(cards: &[(&str, Vec<MainCommit>)]) -> Landings {
    Landings {
        schema_version: LANDINGS_SCHEMA_VERSION,
        head: "b82fe1a9d0ef3c7c6a9cd5b6bd0b3d1d2e0f4a5b".to_string(),
        cards: cards
            .iter()
            .map(|(id, commits)| ((*id).to_string(), commits.clone()))
            .collect(),
    }
}

/// The landings speak only for missions that track Spawn's own repository
/// (by its GitHub remote or the canonical local bare repository): another
/// project's mission never takes Spawn's commits.
#[test]
fn the_release_landings_speak_for_spawns_own_missions_only() {
    let read = MainLandings::Read {
        path: "/r/current/feature-landings.json".into(),
        landings: landings(&[("cap-files", vec![commit(PR304_SHA, PR304_AT_MS, 304)])]),
    };
    let missions = [
        json!({"id": 4, "sources": ["/home/ckl/.local/share/spawn-rsi/missions/spawn.git"]}),
        json!({"id": 5, "sources": ["https://github.com/thinkseek/spawn.git"]}),
        json!({"id": 6, "sources": ["/home/ckl/.local/share/spawn-rsi/missions/supply-pa.git"]}),
        json!({"id": 9, "sources": ["https://github.com/acme/flake-doctor.git"]}),
    ];
    let canonical = std::path::Path::new("/home/ckl/.local/share/spawn-rsi/missions/spawn.git");
    let facts = MainFacts::of(&missions, &read, Some(canonical));
    assert_eq!(
        facts.by_mission.keys().copied().collect::<Vec<_>>(),
        vec![4, 5]
    );
    assert!(facts.by_mission[&4].contains_key("cap-files"));
    // Nothing read, nothing spoken for.
    let none = MainFacts::of(&missions, &MainLandings::NoRelease, Some(canonical));
    assert!(none.by_mission.is_empty());
}

/// The landings are read beside the coverage snapshot the host serves, and
/// the answer says what it stands on: no release (a live source tree), a
/// release without the file, a file that cannot be read, or the file read
/// (its head and card count).
#[test]
fn the_landings_beside_the_coverage_snapshot_say_what_they_are() {
    let live = FeatureCoverageSource::LiveRepo {
        root: "/src".into(),
        registry: "/src/docs/feature-map/registry.json".into(),
    };
    assert_eq!(
        MainLandings::of(&live).json(),
        json!({"state": "no_release"})
    );

    let dir = std::env::temp_dir().join(format!(
        "spawn-main-landings-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a release dir");
    let snapshot = FeatureCoverageSource::PrecomputedSnapshot {
        snapshot_path: dir.join("feature-coverage.json"),
    };
    let path = dir.join("feature-landings.json");
    assert_eq!(
        MainLandings::of(&snapshot).json(),
        json!({"state": "not_in_release", "path": path.display().to_string()})
    );
    std::fs::write(&path, "{\"schema_version\": 2}").expect("a bad file");
    let unreadable = MainLandings::of(&snapshot).json();
    assert_eq!(unreadable["state"], "unreadable", "{unreadable}");
    assert!(unreadable["error"].as_str().is_some(), "{unreadable}");
    let file = landings(&[
        ("cap-files", vec![commit(PR304_SHA, PR304_AT_MS, 304)]),
        ("cap-none", Vec::new()),
    ]);
    std::fs::write(&path, serde_json::to_string(&file).expect("json")).expect("the file");
    assert_eq!(
        MainLandings::of(&snapshot).json(),
        json!({"state": "read", "path": path.display().to_string(), "head": file.head,
               "cards": 2})
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Through the real store and `read_map` (the route's own read): on a host
/// that serves a release snapshot, a files-only capability of Spawn's
/// mission (its source the canonical bare repository this host derives,
/// as `read_map` does) is implemented by the release's landings, and the
/// answer names the file it read.
#[test]
fn the_map_reads_the_release_landings_beside_the_coverage_snapshot() {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new("feature_map_main_landings");
    let store = spawn_postgres::PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("a schema of its own, migrated");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let mut client =
        postgres::Client::connect(&owner, postgres::NoTls).expect("the owner connects");
    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-main-landings-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let backlog = dir.join("backlog");
    let release = dir.join("release");
    std::fs::create_dir_all(&backlog).expect("a backlog");
    std::fs::create_dir_all(&release).expect("a release");
    let mapping = dir.join("features.json");
    std::fs::write(
        &mapping,
        json!({"features": [
            {"id": "cap-files", "title": "Files only", "kind": "capability",
             "files": ["crates/x/src/lib.rs"]},
            {"id": "cap-quiet", "title": "Never changed", "kind": "capability",
             "files": ["crates/y/src/lib.rs"]}
        ]})
        .to_string(),
    )
    .expect("a mapping");
    // An objective mission's gate lands on a directory of this host, so its
    // source is a path: Spawn's own, the canonical repository `read_map`
    // derives from this environment.
    let spawn_repo = crate::config::canonical_spawn_mission_repo()
        .expect("HOME or a SPAWN_* path names Spawn's own mission repository");
    client
        .query_one(
            "select spawn_control_record($1)",
            &[
                &json!({"type": "mission.added", "id": 4, "text": "Spawn RSI",
                      "origin": "human", "sources": [spawn_repo.display().to_string()]}),
            ],
        )
        .expect("a mission");
    client
        .query_one(
            "select spawn_mission_configure($1, $2, $3, $4, $5)",
            &[
                &4_i64,
                &"/g",
                &"gate",
                &None::<Value>,
                &json!({"backlog": backlog.display().to_string(), "resident": "rsi",
                        "features": mapping.display().to_string()}),
            ],
        )
        .expect("configured");
    let file = landings(&[
        ("cap-files", vec![commit(PR304_SHA, PR304_AT_MS, 304)]),
        ("cap-quiet", Vec::new()),
    ]);
    std::fs::write(
        release.join("feature-landings.json"),
        serde_json::to_string(&file).expect("json"),
    )
    .expect("the landings");
    let map = crate::serve::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: release.join("feature-coverage.json"),
        },
        || read_map(&store, Some(4), 50).expect("the map"),
    );
    assert_eq!(map["main_landings"]["state"], "read", "{map}");
    assert_eq!(map["main_landings"]["head"], file.head);
    let feature = |id: &str| {
        map["missions"][0]["features"]
            .as_array()
            .unwrap()
            .iter()
            .find(|feature| feature["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} in {map}"))
    };
    assert_eq!(feature("cap-files")["state"], "implemented");
    assert_eq!(
        feature("cap-files")["evidence"]["landings"][0]["commit"],
        PR304_SHA
    );
    assert_eq!(feature("cap-quiet")["state"], "planned");

    // The same store without a release: the ledger alone, as before.
    let without = read_map(&store, Some(4), 50).expect("the map");
    assert_ne!(without["main_landings"]["state"], "read", "{without}");
    let _ = std::fs::remove_dir_all(&dir);
}
