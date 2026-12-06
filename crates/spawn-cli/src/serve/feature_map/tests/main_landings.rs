#![cfg(test)]

//! Main's release-built landings (C4 of the 11-30 capability map audit): a
//! capability that names no objective lands by the first-parent commits of
//! main that touched its deliverable files, read from the release's
//! `feature-landings.json`, where the factory ledger and the mission's
//! source repository are absent (the control plane on gcp-edge).
//!
//! R2 binds the three release artifacts — `registry.json`,
//! `feature-coverage.json` and `feature-landings.json` — to one commit and
//! one registry SHA-256, and binds each card to its canonical deliverable
//! set before any main history is inherited. These tests pin both gates.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use spawn_core::feature_coverage::{
    BoundaryPolicy, FeatureKind, FeatureNode, FeatureProvenance, FeatureRegistry, SCHEMA_VERSION,
};

use crate::config::FeatureCoverageSource;
use crate::feature_landings::{
    LANDINGS_SCHEMA_VERSION, Landings, MainCommit, normalized_deliverables, sha256_hex,
};

use super::super::main_landings::{CardCommits, MissionMain};
use super::{
    Facts, MainFacts, MainLandings, Spec, derive, facts_of, mission, owner_landing_at, read_map,
    spec,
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

/// A valid 40-hex release head for deterministic fixtures.
const LANDINGS_HEAD: &str = "b82fe1a9d0ef3c7c6a9cd5b6bd0b3d1d2e0f4a5b";

/// The canonical Spawn mission repository the mission-filter tests use.
const CANONICAL_SPAWN_REPO: &str = "/home/ckl/.local/share/spawn-rsi/missions/spawn.git";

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

/// Canonical deliverable map for fixture card declarations.
fn deliverables_map(specs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
    specs
        .iter()
        .map(|(id, files)| {
            let owned = files
                .iter()
                .copied()
                .map(str::to_string)
                .collect::<Vec<_>>();
            (id.to_string(), normalized_deliverables(&owned))
        })
        .collect()
}

/// The mission-4 binding map the production `MainFacts::of` builds.
fn mission_main_map<'a>(
    cards: &'a CardCommits,
    deliverables: &'a BTreeMap<String, Vec<String>>,
) -> BTreeMap<i64, MissionMain<'a>> {
    BTreeMap::from([(
        4,
        MissionMain {
            cards,
            deliverables,
        },
    )])
}

fn with_main<'a>(deployments: &'a [Value], main: &'a BTreeMap<i64, MissionMain<'a>>) -> Facts<'a> {
    Facts {
        main_landings: main,
        ..facts_of(&[], &[], deployments, &[])
    }
}

fn spawn_missions() -> [Value; 1] {
    [json!({"id": 4, "sources": [CANONICAL_SPAWN_REPO]})]
}

fn gap_kinds(feature: &Value) -> Vec<&str> {
    feature["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|gap| gap["kind"].as_str().unwrap())
        .collect()
}

fn temp_release_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "spawn-pr354-r2-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a release dir");
    dir
}

fn patch_json(path: &Path, file: &str, mutate: impl FnOnce(&mut Value)) {
    let full = path.join(file);
    let mut value: Value =
        serde_json::from_str(&std::fs::read_to_string(&full).expect("read fixture json"))
            .expect("parse fixture json");
    mutate(&mut value);
    std::fs::write(&full, value.to_string()).expect("rewrite fixture json");
}

/// Recompute the SHA-256 of the fixture's rewritten `registry.json` and patch
/// that digest into both binding artifacts (`feature-landings.json` and
/// `feature-coverage.json`), so a registry-content mutation reaches the
/// registry grammar/id checks rather than the digest mismatch arm.
fn rebind_registry_digest(dir: &Path) -> String {
    let registry_bytes = std::fs::read(dir.join("registry.json")).expect("registry bytes");
    let sha = sha256_hex(&registry_bytes);
    patch_json(dir, "feature-landings.json", |value| {
        value["registry_sha256"] = json!(sha);
    });
    patch_json(dir, "feature-coverage.json", |value| {
        value["registry_sha256"] = json!(sha);
    });
    sha
}

/// Assert `MainLandings::of(source)` is `Unreadable` and return its error.
fn expect_unreadable(main: &MainLandings, label: &str) -> String {
    match main {
        MainLandings::Unreadable { error, .. } => error.clone(),
        other => panic!(
            "{label}: expected Unreadable, got state {}",
            other.json()["state"]
        ),
    }
}

/// A materialized consistent release triple and the paths the gate reads.
struct ReleaseTriple {
    source: FeatureCoverageSource,
    landings_path: PathBuf,
    head: String,
}

/// Write a matching `registry.json` + `feature-coverage.json` +
/// `feature-landings.json` triple for the two fixture cards
/// (`cap-files` with one PR304 commit, `cap-quiet` with none), all bound to
/// the registry's exact bytes and [`LANDINGS_HEAD`].
fn write_consistent_triple(dir: &Path) -> ReleaseTriple {
    let registry_path = dir.join("registry.json");
    let registry = FeatureRegistry {
        schema_version: SCHEMA_VERSION,
        initiative_id: "spawn".to_string(),
        boundary: BoundaryPolicy::default_spawn_boundary(),
        features: vec![
            FeatureNode {
                id: "cap-files".to_string(),
                title: "Files only".to_string(),
                kind: FeatureKind::Capability,
                parent: None,
                summary: String::new(),
                status_note: None,
                files: vec!["crates/x/src/lib.rs".to_string()],
                relations: Vec::new(),
                provenance: FeatureProvenance::default(),
            },
            FeatureNode {
                id: "cap-quiet".to_string(),
                title: "Never changed".to_string(),
                kind: FeatureKind::Capability,
                parent: None,
                summary: String::new(),
                status_note: None,
                files: vec!["crates/y/src/lib.rs".to_string()],
                relations: Vec::new(),
                provenance: FeatureProvenance::default(),
            },
        ],
    };
    crate::feature_inventory::save_registry_atomic(&registry_path, &registry)
        .expect("save registry");
    let registry_sha = sha256_hex(&std::fs::read(&registry_path).expect("registry bytes"));

    // The real snapshot builder gives a schema-valid payload and the exact
    // registry digest; this scratch dir is not a git worktree, so pin the
    // snapshot head to the deterministic fixture head (the PG e2e test
    // exercises the real git-head computation).
    let mut coverage = crate::feature_inventory::api_coverage_snapshot_payload(dir, &registry_path)
        .expect("coverage payload");
    coverage.snapshot_head = Some(LANDINGS_HEAD.to_string());
    coverage.registry_sha256 = Some(registry_sha.clone());
    let coverage_path = dir.join("feature-coverage.json");
    std::fs::write(
        &coverage_path,
        serde_json::to_string_pretty(&coverage).expect("coverage json"),
    )
    .expect("write coverage");

    let mut landings = landings_bound(
        &[
            ("cap-files", vec![commit(PR304_SHA, PR304_AT_MS, 304)]),
            ("cap-quiet", Vec::new()),
        ],
        &[
            ("cap-files", &["crates/x/src/lib.rs"]),
            ("cap-quiet", &["crates/y/src/lib.rs"]),
        ],
    );
    landings.head = LANDINGS_HEAD.to_string();
    landings.registry_sha256 = registry_sha.clone();
    let landings_path = dir.join("feature-landings.json");
    std::fs::write(
        &landings_path,
        serde_json::to_string(&landings).expect("landings json"),
    )
    .expect("write landings");

    ReleaseTriple {
        source: FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: coverage_path,
        },
        landings_path,
        head: LANDINGS_HEAD.to_string(),
    }
}

/// Build a [`Landings`] with explicit per-card canonical deliverables.
fn landings_bound(
    cards: &[(&str, Vec<MainCommit>)],
    deliverable_files: &[(&str, &[&str])],
) -> Landings {
    Landings {
        schema_version: LANDINGS_SCHEMA_VERSION,
        head: LANDINGS_HEAD.to_string(),
        registry_sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            .to_string(),
        deliverables: deliverables_map(deliverable_files),
        cards: cards
            .iter()
            .map(|(id, commits)| ((*id).to_string(), commits.clone()))
            .collect(),
    }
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
    let deliverables = deliverables_map(&[(
        "cap-workspace-storage",
        &["crates/spawn-host/src/workspace_store.rs", "docs/d6.md"],
    )]);
    let main = mission_main_map(&cards, &deliverables);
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
    let deliverables = deliverables_map(&[("cap-web-session-trace-views", &["web/src/trace.ts"])]);
    let main = mission_main_map(&cards, &deliverables);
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
    let deliverables = deliverables_map(&[
        ("cap-resource-envelopes", &["rsi/scenarios/nightly/029.sh"]),
        ("domain-x", &["crates/x/src/lib.rs"]),
        ("t567u-research", &["crates/x/src/lib.rs"]),
        ("cap-files", &["crates/x/src/lib.rs"]),
    ]);
    let main = mission_main_map(&cards, &deliverables);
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
    let deliverables = deliverables_map(&[("cap-owner-landed", &[path])]);
    for (at_ms, kind) in [
        (gated_at + 1, "main_commit"),
        (gated_at, "owner_landing"),
        (gated_at - 1, "owner_landing"),
    ] {
        let cards: CardCommits = BTreeMap::from([(
            "cap-owner-landed".to_string(),
            vec![commit(PR304_SHA, at_ms, 304)],
        )]);
        let main = mission_main_map(&cards, &deliverables);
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

/// Minimal landings value for the mission-filter unit test: the binding
/// fields are structurally present but never read from disk.
fn landings(cards: &[(&str, Vec<MainCommit>)]) -> Landings {
    let empty: Vec<(&str, &[&str])> = cards.iter().map(|(id, _)| (*id, &[] as &[&str])).collect();
    landings_bound(cards, &empty)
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
    let canonical = std::path::Path::new(CANONICAL_SPAWN_REPO);
    let facts = MainFacts::of(&missions, &read, Some(canonical));
    assert_eq!(
        facts.by_mission.keys().copied().collect::<Vec<_>>(),
        vec![4, 5]
    );
    assert!(facts.by_mission[&4].cards.contains_key("cap-files"));
    // Nothing read, nothing spoken for.
    let none = MainFacts::of(&missions, &MainLandings::NoRelease, Some(canonical));
    assert!(none.by_mission.is_empty());
}

/// The landings are read beside the coverage snapshot the host serves, and
/// the answer says what it stands on: no release (a live source tree), a
/// release without the file, a file that cannot be read, or a consistent
/// triple read (its head and card count).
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

    let dir = temp_release_dir("beside");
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

    // The matching triple passes every binding check and reports read.
    let triple = write_consistent_triple(&dir);
    let read_json = MainLandings::of(&snapshot).json();
    assert_eq!(
        read_json,
        json!({"state": "read", "path": path.display().to_string(),
               "head": triple.head, "cards": 2}),
        "{read_json}"
    );
    assert_eq!(triple.landings_path, path);
    std::fs::remove_dir_all(&dir).ok();
}

/// A consistent triple is accepted and its matching deliverable binding
/// lets the cap-files card inherit PR304 through the real `derive` path;
/// the file-less-commit cap-quiet card stays planned.
#[test]
fn a_consistent_release_triple_binds_matching_deliverables_to_main_history() {
    let dir = temp_release_dir("consistent");
    let triple = write_consistent_triple(&dir);
    let main = MainLandings::of(&triple.source);
    assert_eq!(main.json()["state"], "read", "{}", main.json());

    let missions = spawn_missions();
    let canonical = Path::new(CANONICAL_SPAWN_REPO);
    let facts = MainFacts::of(&missions, &main, Some(canonical));
    assert_eq!(facts.by_mission.len(), 1);
    let deploys = [anchor()];
    let derived = Facts {
        main_landings: &facts.by_mission,
        ..facts_of(&[], &[], &deploys, &[])
    };

    let card = files_only("cap-files", "capability", &["crates/x/src/lib.rs"]);
    let feature = derive(&card, &mission(), &derived);
    assert_eq!(feature["state"], "implemented", "{feature}");
    assert_eq!(
        feature["evidence"]["landings"][0]["commit"], PR304_SHA,
        "{feature}"
    );

    let quiet = files_only("cap-quiet", "capability", &["crates/y/src/lib.rs"]);
    let quiet_feature = derive(&quiet, &mission(), &derived);
    assert_eq!(quiet_feature["state"], "planned", "{quiet_feature}");
    assert_eq!(quiet_feature["evidence"]["landings"], json!([]));

    std::fs::remove_dir_all(&dir).ok();
}

/// A release card id reused by a local mission with DIFFERENT files is a
/// different capability for landing purposes: it gets no main history, while
/// the same id with the bound files does.
#[test]
fn a_reused_card_id_with_different_files_gets_no_main_history() {
    let card = files_only("cap-reused", "capability", &["crates/local/src/lib.rs"]);
    let cards: CardCommits = BTreeMap::from([(
        "cap-reused".to_string(),
        vec![commit(PR304_SHA, PR304_AT_MS, 304)],
    )]);
    let deliverables = deliverables_map(&[("cap-reused", &["crates/release/src/lib.rs"])]);
    let main = mission_main_map(&cards, &deliverables);
    let deploys = [anchor()];
    let facts = with_main(&deploys, &main);

    let feature = derive(&card, &mission(), &facts);
    assert_eq!(feature["state"], "planned", "{feature}");
    assert_eq!(feature["evidence"]["landings"], json!([]), "{feature}");

    // Control: the identical bound file set inherits the release commits.
    let matching = files_only("cap-reused", "capability", &["crates/release/src/lib.rs"]);
    let ok = derive(&matching, &mission(), &facts);
    assert_eq!(ok["state"], "implemented", "{ok}");
    assert_eq!(ok["evidence"]["landings"][0]["commit"], PR304_SHA, "{ok}");
}

/// A local card that declares no files has no active deliverable set and
/// never inherits main history, even when the same release card id has
/// commits and a non-empty binding.
#[test]
fn a_reused_card_id_with_zero_files_gets_no_main_history() {
    let card = files_only("cap-reused", "capability", &[]);
    let cards: CardCommits = BTreeMap::from([(
        "cap-reused".to_string(),
        vec![commit(PR304_SHA, PR304_AT_MS, 304)],
    )]);
    let deliverables = deliverables_map(&[("cap-reused", &["crates/release/src/lib.rs"])]);
    let main = mission_main_map(&cards, &deliverables);
    let deploys = [anchor()];
    let facts = with_main(&deploys, &main);

    let feature = derive(&card, &mission(), &facts);
    assert_eq!(feature["state"], "planned", "{feature}");
    assert_eq!(feature["evidence"]["landings"], json!([]), "{feature}");
}

/// R3 P1#1 (Codex High CR R2): a landings file whose head/sha bindings
/// still parse but whose `deliverables` were tampered while its commits were
/// kept must NOT stay `read`. The reader recomputes each card's canonical
/// set from the sibling `registry.json` and requires exact equality, so the
/// tampered triple is `Unreadable`, binds no mission and supplies zero main
/// evidence through `derive`.
#[test]
fn a_triple_with_tampered_deliverables_is_unreadable_with_zero_main_evidence() {
    let dir = temp_release_dir("tampered-deliv");
    write_consistent_triple(&dir);
    patch_json(&dir, "feature-landings.json", |value| {
        value["deliverables"]["cap-files"] = json!(["crates/tampered.rs"]);
    });
    let source = FeatureCoverageSource::PrecomputedSnapshot {
        snapshot_path: dir.join("feature-coverage.json"),
    };
    let main = MainLandings::of(&source);
    let error = match &main {
        MainLandings::Unreadable { error, .. } => error.clone(),
        other => panic!(
            "tampered deliverables must be Unreadable, got state {}",
            other.json()["state"]
        ),
    };
    assert!(
        error.contains("do not equal the canonical normalized set"),
        "{error}"
    );

    let missions = spawn_missions();
    let facts = MainFacts::of(&missions, &main, Some(Path::new(CANONICAL_SPAWN_REPO)));
    assert!(
        facts.by_mission.is_empty(),
        "no mission may bind an unreadable triple"
    );
    let deploys = [anchor()];
    let derived = Facts {
        main_landings: &facts.by_mission,
        ..facts_of(&[], &[], &deploys, &[])
    };
    let card = files_only("cap-files", "capability", &["crates/x/src/lib.rs"]);
    let feature = derive(&card, &mission(), &derived);
    assert_eq!(feature["state"], "planned", "{feature}");
    assert_eq!(feature["evidence"]["landings"], json!([]), "{feature}");

    std::fs::remove_dir_all(&dir).ok();
}

/// R3 P1#1: the sibling `registry.json` is a REQUIRED member of the release
/// triple. A consistent triple whose registry is deleted is `Unreadable`
/// (the old `NotFound` arm silently accepted the missing binding), binds no
/// mission and yields zero main-commit evidence.
#[test]
fn a_triple_without_sibling_registry_is_unreadable_with_zero_main_evidence() {
    let dir = temp_release_dir("missing-registry");
    let triple = write_consistent_triple(&dir);
    std::fs::remove_file(dir.join("registry.json")).expect("remove the sibling registry");
    let main = MainLandings::of(&triple.source);
    let error = match &main {
        MainLandings::Unreadable { error, .. } => error.clone(),
        other => panic!(
            "missing sibling registry must be Unreadable, got state {}",
            other.json()["state"]
        ),
    };
    assert!(error.contains("registry.json"), "{error}");
    assert!(error.contains("required as a regular file"), "{error}");

    let missions = spawn_missions();
    let facts = MainFacts::of(&missions, &main, Some(Path::new(CANONICAL_SPAWN_REPO)));
    assert!(
        facts.by_mission.is_empty(),
        "no mission may bind a triple without registry"
    );
    let deploys = [anchor()];
    let derived = Facts {
        main_landings: &facts.by_mission,
        ..facts_of(&[], &[], &deploys, &[])
    };
    let card = files_only("cap-files", "capability", &["crates/x/src/lib.rs"]);
    let feature = derive(&card, &mission(), &derived);
    assert_eq!(feature["state"], "planned", "{feature}");
    assert_eq!(feature["evidence"]["landings"], json!([]), "{feature}");

    std::fs::remove_dir_all(&dir).ok();
}

/// A dangling symlink at the sibling `registry.json` path is a broken
/// release triple: the R4 `O_NOFOLLOW` open of the final component fails
/// with ELOOP (the link itself is never followed), so the gate fails closed
/// into `Unreadable` instead of treating the absent target as "no registry
/// binding".
#[cfg(unix)]
#[test]
fn a_dangling_symlink_sibling_registry_is_unreadable() {
    use std::os::unix::fs::symlink;
    let dir = temp_release_dir("dangling-registry");
    let triple = write_consistent_triple(&dir);
    std::fs::remove_file(dir.join("registry.json")).expect("remove the real registry");
    symlink(
        dir.join("does-not-exist-registry.json"),
        dir.join("registry.json"),
    )
    .expect("create a dangling registry symlink");
    let main = MainLandings::of(&triple.source);
    assert_eq!(main.json()["state"], "unreadable", "{}", main.json());
    let error = match &main {
        MainLandings::Unreadable { error, .. } => error.clone(),
        other => panic!(
            "dangling symlink registry must be Unreadable, got state {}",
            other.json()["state"]
        ),
    };
    assert!(error.contains("registry.json"), "{error}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Even a symlink to an existing regular registry file is refused: the
/// release contract stages `registry.json` as a regular 0644 file and the
/// R4 opener opens every sibling through the pinned release directory with
/// `O_NOFOLLOW`, so a swapped symlink cannot redirect the bound bytes (the
/// open fails with ELOOP before any read).
#[cfg(unix)]
#[test]
fn a_symlinked_sibling_registry_is_unreadable_even_when_target_exists() {
    use std::os::unix::fs::symlink;
    let dir = temp_release_dir("symlink-registry");
    let triple = write_consistent_triple(&dir);
    std::fs::rename(dir.join("registry.json"), dir.join("registry-real.json"))
        .expect("move the registry aside");
    symlink(dir.join("registry-real.json"), dir.join("registry.json"))
        .expect("create a registry symlink");
    let main = MainLandings::of(&triple.source);
    assert_eq!(main.json()["state"], "unreadable", "{}", main.json());
    let error = match &main {
        MainLandings::Unreadable { error, .. } => error.clone(),
        other => panic!(
            "symlinked registry must be Unreadable, got state {}",
            other.json()["state"]
        ),
    };
    assert!(error.contains("registry.json"), "{error}");
    assert!(error.contains("O_NOFOLLOW"), "{error}");
    std::fs::remove_dir_all(&dir).ok();
}

/// R4 Fix C: duplicate feature ids in `registry.json` are rejected even when
/// the duplicated cards carry identical deliverables and every digest is
/// rebound to the rewritten registry bytes.
#[test]
fn duplicate_registry_feature_ids_are_unreadable() {
    let dir = temp_release_dir("r4-dup-registry");
    let triple = write_consistent_triple(&dir);
    patch_json(&dir, "registry.json", |value| {
        let duplicate = value["features"][0].clone();
        value["features"]
            .as_array_mut()
            .expect("features array")
            .push(duplicate);
    });
    rebind_registry_digest(&dir);
    let main = MainLandings::of(&triple.source);
    let error = expect_unreadable(&main, "duplicate registry ids");
    assert!(error.contains("duplicate feature id"), "{error}");
    std::fs::remove_dir_all(&dir).ok();
}

/// R4 Fix C: duplicate feature ids in `feature-coverage.json` are rejected by
/// the explicit multiplicity check — a set equality alone would collapse the
/// duplicates and accept the malformed snapshot.
#[test]
fn duplicate_coverage_feature_ids_are_unreadable() {
    let dir = temp_release_dir("r4-dup-coverage");
    let triple = write_consistent_triple(&dir);
    patch_json(&dir, "feature-coverage.json", |value| {
        let duplicate = value["features"][0].clone();
        value["features"]
            .as_array_mut()
            .expect("features array")
            .push(duplicate);
    });
    let main = MainLandings::of(&triple.source);
    let error = expect_unreadable(&main, "duplicate coverage ids");
    assert!(error.contains("duplicate feature id"), "{error}");
    std::fs::remove_dir_all(&dir).ok();
}

/// R4 Fix A/C: a raw non-canonical path (`docs/sub//note.json`, an empty
/// segment) on a MIXED card (code beside the bad doc path) fails the runtime
/// registry validation closed into `Unreadable`; no `//` or `./`
/// canonicalization is applied on the runtime read path.
#[test]
fn invalid_canonical_path_in_mixed_registry_card_is_unreadable() {
    let dir = temp_release_dir("r4-bad-path");
    let triple = write_consistent_triple(&dir);
    patch_json(&dir, "registry.json", |value| {
        value["features"][0]["files"] = json!(["crates/x/src/lib.rs", "docs/sub//note.json"]);
    });
    rebind_registry_digest(&dir);
    let main = MainLandings::of(&triple.source);
    let error = expect_unreadable(&main, "invalid registry path");
    assert!(error.contains("canonical"), "{error}");
    assert!(error.contains("docs/sub//note.json"), "{error}");
    std::fs::remove_dir_all(&dir).ok();
}

/// R4 Fix D: a symlinked `feature-coverage.json` inside the pinned release
/// directory is refused by `O_NOFOLLOW` (ELOOP) → `Unreadable`, even though
/// the link target is a fully valid snapshot.
#[cfg(unix)]
#[test]
fn symlinked_coverage_snapshot_is_unreadable() {
    use std::os::unix::fs::symlink;
    let dir = temp_release_dir("r4-symlink-coverage");
    let triple = write_consistent_triple(&dir);
    std::fs::rename(
        dir.join("feature-coverage.json"),
        dir.join("feature-coverage-real.json"),
    )
    .expect("move the coverage snapshot aside");
    symlink(
        dir.join("feature-coverage-real.json"),
        dir.join("feature-coverage.json"),
    )
    .expect("create a coverage symlink");
    let main = MainLandings::of(&triple.source);
    assert_eq!(main.json()["state"], "unreadable", "{}", main.json());
    let error = expect_unreadable(&main, "symlinked coverage");
    assert!(error.contains("feature-coverage.json"), "{error}");
    assert!(error.contains("O_NOFOLLOW"), "{error}");
    std::fs::remove_dir_all(&dir).ok();
}

/// R4 Fix D: a symlinked `feature-landings.json` is refused by `O_NOFOLLOW`
/// at the first sibling open → `Unreadable`; the `NotInRelease` arm matches
/// only `ENOENT`, never `ELOOP`.
#[cfg(unix)]
#[test]
fn symlinked_landings_file_is_unreadable() {
    use std::os::unix::fs::symlink;
    let dir = temp_release_dir("r4-symlink-landings");
    let triple = write_consistent_triple(&dir);
    std::fs::rename(
        dir.join("feature-landings.json"),
        dir.join("feature-landings-real.json"),
    )
    .expect("move the landings file aside");
    symlink(
        dir.join("feature-landings-real.json"),
        dir.join("feature-landings.json"),
    )
    .expect("create a landings symlink");
    let main = MainLandings::of(&triple.source);
    assert_eq!(main.json()["state"], "unreadable", "{}", main.json());
    let error = expect_unreadable(&main, "symlinked landings");
    assert!(error.contains("feature-landings.json"), "{error}");
    assert!(error.contains("O_NOFOLLOW"), "{error}");
    std::fs::remove_dir_all(&dir).ok();
}

/// R4 Fix D: the release DIRECTORY itself may be a symlink — the atomic
/// upgrade layout `current -> releases/v1`. The directory open follows that
/// link exactly once and pins the resolved directory inode; the three regular
/// siblings then open through the pinned descriptor with `O_NOFOLLOW` and the
/// consistent triple is accepted as `read`.
#[cfg(unix)]
#[test]
fn symlinked_release_directory_is_read_through_the_pinned_inode() {
    use std::os::unix::fs::symlink;
    let root = temp_release_dir("r4-symlink-dir");
    let real = root.join("release-v1");
    std::fs::create_dir_all(&real).expect("a real release directory");
    let triple = write_consistent_triple(&real);
    let current = root.join("current");
    symlink(&real, &current).expect("current -> release-v1");
    let source = FeatureCoverageSource::PrecomputedSnapshot {
        snapshot_path: current.join("feature-coverage.json"),
    };
    let main = MainLandings::of(&source);
    assert_eq!(main.json()["state"], "read", "{}", main.json());
    assert_eq!(main.json()["head"], triple.head);
    std::fs::remove_dir_all(&root).ok();
}

/// The binding-mismatch mutations applied to an otherwise consistent
/// triple.
#[derive(Clone, Copy)]
enum BindingMutation {
    CoverageHead,
    CoverageSha,
    CoverageBadHead,
    CoverageFeatureIds,
    LandingsHead,
    LandingsSha,
    RegistryBytes,
}

fn apply_binding_mutation(dir: &Path, mutation: BindingMutation) {
    match mutation {
        BindingMutation::CoverageHead => patch_json(dir, "feature-coverage.json", |value| {
            value["snapshot_head"] = json!("f".repeat(40));
        }),
        BindingMutation::CoverageSha => patch_json(dir, "feature-coverage.json", |value| {
            value["registry_sha256"] = json!("1".repeat(64));
        }),
        BindingMutation::CoverageBadHead => patch_json(dir, "feature-coverage.json", |value| {
            value["snapshot_head"] = json!("not-a-commit");
        }),
        BindingMutation::CoverageFeatureIds => patch_json(dir, "feature-coverage.json", |value| {
            // R3 P1#1: the coverage feature id set must equal the registry's;
            // rename one coverage id without touching the registry or digests.
            value["features"][1]["id"] = json!("cap-renamed");
        }),
        BindingMutation::LandingsHead => patch_json(dir, "feature-landings.json", |value| {
            value["head"] = json!("f".repeat(40));
        }),
        BindingMutation::LandingsSha => patch_json(dir, "feature-landings.json", |value| {
            value["registry_sha256"] = json!("0".repeat(64));
        }),
        BindingMutation::RegistryBytes => {
            let registry = dir.join("registry.json");
            let mut bytes = std::fs::read(&registry).expect("registry bytes");
            bytes.push(b' ');
            std::fs::write(&registry, bytes).expect("tamper registry bytes");
        }
    }
}

/// Every head/sha mismatch across the three artifacts makes
/// [`MainLandings::of`] report `Unreadable`, binds no mission, and yields
/// zero main-commit evidence through `derive`.
#[test]
fn any_binding_mismatch_is_unreadable_with_zero_main_evidence() {
    let cases: &[(BindingMutation, &str, &str)] = &[
        (
            BindingMutation::CoverageHead,
            "coverage head differs",
            "snapshot_head",
        ),
        (
            BindingMutation::CoverageSha,
            "coverage sha differs",
            "registry_sha256",
        ),
        (
            BindingMutation::CoverageBadHead,
            "coverage head malformed",
            "invalid snapshot_head",
        ),
        (
            BindingMutation::CoverageFeatureIds,
            "coverage feature ids differ from registry",
            "feature id sets differ",
        ),
        (
            BindingMutation::LandingsHead,
            "landings head differs",
            "snapshot_head",
        ),
        (
            BindingMutation::LandingsSha,
            "landings sha differs",
            "registry_sha256",
        ),
        (
            BindingMutation::RegistryBytes,
            "sibling registry bytes tampered",
            "sibling registry.json sha256",
        ),
    ];
    let missions = spawn_missions();
    let canonical = Path::new(CANONICAL_SPAWN_REPO);
    let deploys = [anchor()];
    let card = files_only("cap-files", "capability", &["crates/x/src/lib.rs"]);

    for (mutation, label, expected_error) in cases {
        let dir = temp_release_dir(&format!("mismatch-{}", label.replace(' ', "-")));
        write_consistent_triple(&dir);
        apply_binding_mutation(&dir, *mutation);
        let source = FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: dir.join("feature-coverage.json"),
        };
        let main = MainLandings::of(&source);
        let error = match &main {
            MainLandings::Unreadable { error, .. } => error.clone(),
            other => panic!(
                "{label}: expected Unreadable, got state {}",
                other.json()["state"]
            ),
        };
        assert!(
            error.contains(expected_error),
            "{label}: error {error:?} does not contain {expected_error:?}"
        );

        let facts = MainFacts::of(&missions, &main, Some(canonical));
        assert!(facts.by_mission.is_empty(), "{label}: no mission may bind");
        let derived = Facts {
            main_landings: &facts.by_mission,
            ..facts_of(&[], &[], &deploys, &[])
        };
        let feature = derive(&card, &mission(), &derived);
        assert_eq!(feature["state"], "planned", "{label}: {feature}");
        assert_eq!(
            feature["evidence"]["landings"],
            json!([]),
            "{label}: zero main evidence"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Through the real store and `read_map` (the route's own read): on a host
/// that serves a release snapshot built in a real git root with the three
/// artifacts bound to one HEAD and one registry digest, a files-only
/// capability of Spawn's mission (its source the canonical bare repository
/// this host derives, as `read_map` does) is implemented by the release's
/// landings, and the answer names the file it read.
#[test]
#[allow(clippy::too_many_lines)] // full PG read_map e2e: schema, git triple, missions, assertions, cleanup
fn the_map_reads_the_release_landings_beside_the_coverage_snapshot() {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new("feature_map_main_landings_r2");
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
    let dir = temp_release_dir("pg-e2e");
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

    // The release registry, written before the git commit so the snapshot's
    // real `snapshot_head` is the commit that contains these exact bytes.
    let registry_path = release.join("registry.json");
    let registry = FeatureRegistry {
        schema_version: SCHEMA_VERSION,
        initiative_id: "spawn".to_string(),
        boundary: BoundaryPolicy::default_spawn_boundary(),
        features: vec![
            FeatureNode {
                id: "cap-files".to_string(),
                title: "Files only".to_string(),
                kind: FeatureKind::Capability,
                parent: None,
                summary: String::new(),
                status_note: None,
                files: vec!["crates/x/src/lib.rs".to_string()],
                relations: Vec::new(),
                provenance: FeatureProvenance::default(),
            },
            FeatureNode {
                id: "cap-quiet".to_string(),
                title: "Never changed".to_string(),
                kind: FeatureKind::Capability,
                parent: None,
                summary: String::new(),
                status_note: None,
                files: vec!["crates/y/src/lib.rs".to_string()],
                relations: Vec::new(),
                provenance: FeatureProvenance::default(),
            },
        ],
    };
    crate::feature_inventory::save_registry_atomic(&registry_path, &registry)
        .expect("save the release registry");

    let git = |args: &[&str]| {
        let output = spawn_host::test_git_command()
            .arg("-c")
            .arg("user.name=cklxx")
            .arg("-c")
            .arg("user.email=cklxx@users.noreply.github.com")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "release fixture"]);

    let coverage_payload =
        crate::feature_inventory::api_coverage_snapshot_payload(&dir, &registry_path)
            .expect("the bound coverage payload");
    let head = coverage_payload
        .snapshot_head
        .clone()
        .expect("a git root yields snapshot_head");
    let registry_sha = coverage_payload
        .registry_sha256
        .clone()
        .expect("a snapshot always carries registry_sha256");
    std::fs::write(
        release.join("feature-coverage.json"),
        serde_json::to_string_pretty(&coverage_payload).expect("coverage json"),
    )
    .expect("the coverage snapshot");

    let file = Landings {
        schema_version: LANDINGS_SCHEMA_VERSION,
        head: head.clone(),
        registry_sha256: registry_sha.clone(),
        deliverables: BTreeMap::from([
            (
                "cap-files".to_string(),
                vec!["crates/x/src/lib.rs".to_string()],
            ),
            (
                "cap-quiet".to_string(),
                vec!["crates/y/src/lib.rs".to_string()],
            ),
        ]),
        cards: BTreeMap::from([
            (
                "cap-files".to_string(),
                vec![commit(PR304_SHA, PR304_AT_MS, 304)],
            ),
            ("cap-quiet".to_string(), Vec::new()),
        ]),
    };
    std::fs::write(
        release.join("feature-landings.json"),
        serde_json::to_string(&file).expect("landings json"),
    )
    .expect("the landings");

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
    let map = crate::serve::with_test_feature_coverage_source(
        FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: release.join("feature-coverage.json"),
        },
        || read_map(&store, Some(4), 50).expect("the map"),
    );
    assert_eq!(map["main_landings"]["state"], "read", "{map}");
    assert_eq!(map["main_landings"]["head"], head);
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
    std::fs::remove_dir_all(&dir).ok();
}

/// Gap 2(c) of the live-truth fix, through the real store and `read_map`:
/// a capability that names no objective and is bound to a release card's
/// deliverables is `implemented` by the release main commit; once a
/// `deploy.finished` with `ok: true` is recorded AFTER that landing (the
/// self-upgrade hook records exactly this), the capability reports `live`
/// while keeping the honest `unverified` gap — no objective verification is
/// faked in the fresh database.
#[test]
#[allow(clippy::too_many_lines)] // full PG read_map e2e: triple, mission, deploy record, live + unverified-gap assertions
fn a_file_landed_capability_goes_live_after_deploy_with_an_unverified_gap() {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new("feature_map_file_live_gap");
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

    let dir = temp_release_dir("pg-file-live-gap");
    let backlog = dir.join("backlog");
    let release = dir.join("release");
    std::fs::create_dir_all(&backlog).expect("a backlog");
    // The consistent triple binds cap-files to one old main commit
    // (PR304_AT_MS, 2026-11-29) and cap-quiet to no commits.
    let triple = write_consistent_triple(&release);
    assert_eq!(triple.head, LANDINGS_HEAD);

    // A plain mapping whose files-only cap shares the card's exact
    // canonical deliverable set, so file_landing_of joins the release card.
    let mapping = dir.join("features.json");
    std::fs::write(
        &mapping,
        json!({"features": [
            {"id": "cap-files", "title": "Files only", "kind": "capability",
             "files": ["crates/x/src/lib.rs"]}
        ]})
        .to_string(),
    )
    .expect("a mapping");

    // Mission 4 tracks Spawn's own canonical bare repository: the same
    // source `read_map` derives for MainFacts and the UNDEPLOYED_MISSIONS
    // suffix predicate (`/missions/spawn.git`).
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

    // Before any deploy: the file landing makes the cap implemented but not
    // live (no anchor).
    let before = crate::serve::with_test_feature_coverage_source(triple.source.clone(), || {
        read_map(&store, Some(4), 50).expect("the map before deploy")
    });
    assert_eq!(before["main_landings"]["state"], "read", "{before}");
    let before_cap = before["missions"][0]["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|feature| feature["id"] == "cap-files")
        .cloned()
        .expect("cap-files in the map");
    assert_eq!(before_cap["state"], "implemented", "{before_cap}");
    assert_eq!(before_cap["live"], false);

    // The self-upgrade hook's record: one successful deploy.finished for the
    // release head, recorded now — strictly after the old card landing.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let event = store
        .deploy_record(&json!({"type": "deploy.finished", "ok": true,
                               "head": PR304_SHA, "by": "owner",
                               "reason": "self-upgrade v-test"}))
        .expect("the deploy.finished record");
    assert!(event > 0);

    let map = crate::serve::with_test_feature_coverage_source(triple.source, || {
        read_map(&store, Some(4), 50).expect("the map after deploy")
    });
    assert_eq!(map["main_landings"]["state"], "read", "{map}");
    let mission_row = &map["missions"][0];
    assert_eq!(mission_row["shipped_by_deploy"], true, "{mission_row}");
    let cap = mission_row["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|feature| feature["id"] == "cap-files")
        .cloned()
        .unwrap_or_else(|| panic!("cap-files in {map}"));
    assert_eq!(cap["state"], "live", "{cap}");
    assert_eq!(cap["live"], true);
    assert_eq!(cap["implemented"], true);
    // No objective verification exists in the fresh schema: the cap is live
    // but never faked as verified.
    assert_eq!(cap["verified"], false);
    assert_eq!(cap["complete"], false);
    let gap_kinds: Vec<&str> = cap["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|gap| gap["kind"].as_str().unwrap())
        .collect();
    assert_eq!(gap_kinds, vec!["unverified"], "{cap}");
    let unverified = cap["gaps"][0].clone();
    assert_eq!(unverified["objectives"], json!([]));
    assert!(
        unverified["detail"]
            .as_str()
            .unwrap()
            .contains("9e2d4d28121a"),
        "the gap names the main commit: {unverified}"
    );
    assert!(
        cap["evidence"]["landings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|landing| landing["kind"] == "main_commit" && landing["commit"] == PR304_SHA),
        "the main commit landing is evidence: {cap}"
    );
    assert_eq!(map["live_anchor"]["ok"], true);
    std::fs::remove_dir_all(&dir).ok();
}

/// #462: `open_release_file` must pass `O_NONBLOCK` so opening a release
/// triple entry that is a FIFO/special file returns immediately instead of
/// blocking for a writer; the caller's fstat regular-file gate then rejects
/// it fail-closed. A normal regular file still opens and reads through the
/// same pinned descriptor.
#[cfg(target_os = "linux")]
#[test]
fn open_release_file_is_nonblocking_on_a_fifo_and_reads_regular_files() {
    use std::io::Read;
    use std::os::unix::fs::FileTypeExt;
    use std::time::{Duration, Instant};

    use rustix::fs::{FileType, Mode, OFlags};

    let dir = std::env::temp_dir().join(format!(
        "iss462-release-fifo-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create release dir");

    let dir_fd = rustix::fs::open(
        &dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .expect("open pinned release directory fd");

    // The regular-file happy path through the same helper.
    let regular_name = "registry.json";
    std::fs::write(dir.join(regular_name), b"{\"schema_version\":1}")
        .expect("write regular triple");
    let mut regular = super::super::main_landings::open_release_file(&dir_fd, regular_name)
        .expect("regular release file opens with O_NOFOLLOW|O_NONBLOCK");
    let mut bytes = Vec::new();
    regular
        .read_to_end(&mut bytes)
        .expect("read regular triple");
    assert_eq!(bytes, b"{\"schema_version\":1}");
    drop(regular);
    std::fs::remove_file(dir.join(regular_name)).expect("remove regular fixture");

    // Replace the triple name with a FIFO that has NO writer. Without
    // O_NONBLOCK the RDONLY open would block forever in openat(2).
    rustix::fs::mknodat(
        &dir_fd,
        regular_name,
        FileType::Fifo,
        Mode::from_raw_mode(0o600),
        0,
    )
    .expect("create FIFO triple entry");

    let (tx, rx) = std::sync::mpsc::channel::<Result<std::fs::File, rustix::io::Errno>>();
    let worker = std::thread::spawn(move || {
        let opened = super::super::main_landings::open_release_file(&dir_fd, regular_name);
        let _ = tx.send(opened);
    });

    let started = Instant::now();
    let opened = rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|error| {
            panic!(
                "open_release_file blocked on a FIFO with no writer after {:?} ({error})",
                started.elapsed()
            )
        })
        .expect("O_NONBLOCK open of a writerless FIFO returns at once");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "FIFO open must not block: {:?}",
        started.elapsed()
    );
    let meta = opened.metadata().expect("fstat the opened descriptor");
    assert!(
        meta.file_type().is_fifo(),
        "the descriptor is the FIFO; the caller's regular-only fstat gate rejects it"
    );
    drop(opened);
    worker.join().expect("FIFO open worker finished");

    let _ = std::fs::remove_dir_all(&dir);
}
