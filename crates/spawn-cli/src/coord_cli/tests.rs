//! The context plane's commands without a database: the `context` store
//! (put, get, verify, pin), `context show`'s fallback to the log, contract
//! files, protected lists and decisions.

use std::os::unix::fs::PermissionsExt;

use spawn_core::coord::{
    Acceptance, Canonical, DecisionRecord, Invariant, Sha256, Subject, Supersedes, TaskContract,
};
use spawn_postgres::ContextRecord;

use super::decide::{decision, subject, supersedes};
use super::input::{Binding, ContractInput};
use super::show::{Found, find};
use crate::Flags;
use crate::coord_store::cas::{ContextCas, digest_of};
use crate::coord_store::protected::ProtectedList;

const CONTRACT: &[u8] = include_bytes!("../../../spawn-core/testdata/context-v1/task-contract.ctx");
const DECISION: &[u8] = include_bytes!("../../../spawn-core/testdata/context-v1/decision.ctx");
const PROTECTED: &[u8] = include_bytes!("../../../../rsi/scenarios/protected");

/// A directory under the system's temporary one, removed when dropped.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("spawn-coord-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }

    fn store(&self) -> ContextCas {
        ContextCas::new(spawn_cas::Store::open(self.0.join("cas")).expect("a store"))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn contract() -> TaskContract {
    TaskContract::decode(CONTRACT).expect("the golden contract")
}

#[test]
fn a_record_put_in_the_context_store_comes_back_verified_and_damage_is_an_error_left_alone() {
    let scratch = Scratch::new("cas");
    let cas = scratch.store();
    let digest = cas.put(&contract()).expect("put");
    assert_eq!(digest, contract().digest().expect("a digest"));
    assert_eq!(cas.get(&digest).expect("read"), Some(CONTRACT.to_vec()));
    assert_eq!(cas.get(&Sha256::of(b"never put")).expect("read"), None);
    let raw = spawn_cas::Store::open(scratch.0.join("cas")).expect("the same store");
    let object = raw.object_path(&digest_of(&digest));
    std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    std::fs::write(&object, b"spawn-context-v1\n{}").expect("damage it");
    let damaged = cas.get(&digest);
    assert!(
        matches!(&damaged, Err(why) if why.contains("damaged")),
        "damaged bytes are an error, never a record: {damaged:?}"
    );
    assert_eq!(
        std::fs::read(&object).expect("still there"),
        b"spawn-context-v1\n{}",
        "and left as they are, even held by the context namespace alone"
    );
    assert!(
        ContextCas::open(&scratch.0.join("nowhere")).is_err(),
        "never made"
    );
}

#[test]
fn a_tasks_pin_gathers_its_records_and_goes_when_unpinned() {
    let scratch = Scratch::new("pins");
    let cas = scratch.store();
    let one = cas.put_bytes(b"one").expect("put");
    let two = cas.put_bytes(b"two").expect("put");
    cas.pin_task(612, &[one]).expect("pinned");
    cas.pin_task(612, &[two, one]).expect("pinned again");
    let pinned = cas.pinned(612).expect("read");
    assert_eq!(
        pinned,
        [digest_of(&one), digest_of(&two)].into_iter().collect()
    );
    assert_eq!(
        cas.pinned_tasks()
            .expect("pins")
            .iter()
            .map(|(task, _)| *task)
            .collect::<Vec<_>>(),
        [612]
    );
    cas.unpin_task(612).expect("unpinned");
    assert!(cas.pinned(612).expect("read").is_empty());
    assert!(cas.pinned_tasks().expect("pins").is_empty());
}

#[test]
fn context_show_reads_the_store_first_and_falls_back_to_the_log_writing_it_back() {
    let scratch = Scratch::new("show");
    let cas = scratch.store();
    let decision = DecisionRecord::decode(DECISION).expect("the golden decision");
    let digest = decision.digest().expect("a digest");
    let from_log = || Ok(Some(ContextRecord::Decision(decision.clone())));
    let (bytes, found) = find(&digest, Some(&cas), from_log).expect("rebuilt");
    assert_eq!(
        (bytes.as_slice(), found),
        (DECISION, Found::Log { written_back: true })
    );
    let (bytes, found) =
        find(&digest, Some(&cas), || panic!("a hit never asks the log")).expect("found");
    assert_eq!((bytes.as_slice(), found), (DECISION, Found::Store));
    let (_, found) = find(&digest, None, from_log).expect("no store here");
    assert_eq!(
        found,
        Found::Log {
            written_back: false
        }
    );
    let other = Sha256::of(b"another record");
    let wrong = || Ok(Some(ContextRecord::Decision(decision.clone())));
    assert!(
        find(&other, Some(&cas), wrong).is_err(),
        "bytes of another digest are refused"
    );
    assert!(
        find(&other, Some(&cas), || Ok(None)).is_err(),
        "nothing holds it"
    );
}

#[test]
fn a_contract_file_takes_only_what_its_author_knows() {
    let input = ContractInput::parse(br#"{"goal": "Shrink the prompt"}"#).expect("a file");
    let golden = contract();
    let binding = Binding {
        task: 9,
        revision: 1,
        mission: 7,
        source: golden.source.clone(),
        base: golden.base.clone(),
        context: golden.context.clone(),
    };
    let built = input
        .contract(binding, input.invariants(None))
        .expect("a contract");
    assert_eq!(
        built.acceptance.as_slice(),
        [Acceptance::Review {}],
        "a review when none"
    );
    assert!(built.leases.is_empty() && built.invariants.is_empty());
    assert_eq!(
        TaskContract::decode(&built.encode().expect("bytes")).expect("decodes"),
        built
    );
    assert!(
        ContractInput::parse(br#"{"goal": "x", "task": 9}"#).is_err(),
        "no task field"
    );
    assert!(
        ContractInput::parse(br#"{"goal": ""}"#).is_err(),
        "an empty goal"
    );
    assert!(ContractInput::parse(&vec![b' '; spawn_core::coord::RECORD_CAP + 1]).is_err());
}

#[test]
fn a_contract_files_protected_list_is_named_by_the_digest_of_its_bytes() {
    let scratch = Scratch::new("protected");
    std::fs::write(scratch.0.join("protected"), PROTECTED).expect("the list");
    let input = ContractInput::parse(
        br#"{"goal": "x", "protected": "protected", "invariants": [{"type": "leases_respected"}]}"#,
    )
    .expect("a file");
    let list = input
        .protected_bytes(&scratch.0)
        .expect("read")
        .expect("named");
    assert_eq!(list.digest, Sha256::of(PROTECTED));
    let invariants = input.invariants(Some(&list));
    assert!(invariants.contains(&Invariant::ProtectedPathsUntouched { list: list.digest }));
    assert!(invariants.contains(&Invariant::LeasesRespected {}));
    std::fs::write(scratch.0.join("protected"), [0xff, 0xfe]).expect("not UTF-8");
    assert!(input.protected_bytes(&scratch.0).is_err());
}

#[test]
fn a_protected_list_reads_as_the_gate_reads_it() {
    let list = ProtectedList::parse(PROTECTED).expect("the gate's list");
    for path in [
        "web/public/sw.js",
        "rsi/scenarios/protected",
        "scripts/rsi/gate.sh",
        ".cargo/config.toml",
    ] {
        assert!(list.protects(path), "{path}");
    }
    for path in [
        "web/src/main.js",
        "web/test/a.test.js",
        "crates/spawn-cli/src/main.rs",
    ] {
        assert!(!list.protects(path), "{path}");
    }
    let bare = ProtectedList::parse(b"# a comment\n\nweb/\n!\n").expect("a list");
    assert!(bare.protects("web/x"), "a bare `!` excepts nothing");
    assert!(ProtectedList::parse(&[0xff]).is_err());
}

#[test]
fn a_decision_names_its_subject_its_text_and_what_it_supersedes() {
    assert_eq!(subject("fleet"), Ok(Subject::Fleet {}));
    assert_eq!(subject("mission:7"), Ok(Subject::Mission { id: 7 }));
    assert_eq!(subject("task:612"), Ok(Subject::Task { id: 612 }));
    for wrong in ["fleet:1", "mission:x", "objective:3", ""] {
        assert!(subject(wrong).is_err(), "{wrong}");
    }
    assert_eq!(supersedes(None), Ok(Supersedes::Nothing {}));
    let digest = Sha256::of(b"a decision");
    assert_eq!(
        supersedes(Some(&digest.to_string())),
        Ok(Supersedes::Decision { digest })
    );
    assert!(supersedes(Some("sha256:XYZ")).is_err());
    let words = |list: &[&str]| {
        list.iter()
            .map(|word| (*word).to_string())
            .collect::<Vec<_>>()
    };
    let flags = Flags::parse(&words(&["--about", "mission:7", "--text", "-"])).expect("flags");
    let made = decision(&flags, &mut "Keep the quote.\n".as_bytes()).expect("a decision");
    assert_eq!(made.text.as_str(), "Keep the quote.");
    assert_eq!(made.about, Subject::Mission { id: 7 });
    let long = "x".repeat(spawn_core::coord::DECISION_CAP + 1);
    let flags = Flags::parse(&words(&["--about", "fleet", "--text", &long])).expect("flags");
    assert!(
        decision(&flags, &mut std::io::empty()).is_err(),
        "over 2 KiB"
    );
}

#[test]
fn feature_contract_derives_all_frontier_nodes_and_lease_modes() {
    use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath, Text};

    let registry_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/feature-map/registry.json");
    let reg_str = registry_path.to_str().expect("utf8 registry path");

    let toolchain =
        super::revision::ContractFile::from_feature("cap-workspace-toolchain", Some(reg_str))
            .expect("cap-workspace-toolchain derives contract");
    assert_eq!(
        toolchain.feature.as_deref(),
        Some("cap-workspace-toolchain")
    );
    assert!(
        toolchain
            .input
            .invariants
            .contains(&Invariant::LeasesRespected {})
    );
    assert!(
        toolchain
            .input
            .invariants
            .contains(&Invariant::NoBuildTimeCode {})
    );
    assert!(toolchain.input.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("Cargo.toml").expect("Cargo.toml")),
        mode: LeaseMode::Shared,
    }));
    assert!(toolchain.input.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("clippy.toml").expect("clippy.toml")),
        mode: LeaseMode::Exclusive,
    }));

    let expected_acceptance = [
        (
            "cap-workspace-toolchain",
            Acceptance::Check {
                name: Text::new("clippy").expect("clippy"),
            },
        ),
        (
            "cap-project-documentation",
            Acceptance::Test {
                name: Text::new("python3 scripts/check-docs.py").expect("docs"),
            },
        ),
        (
            "cap-bridge-events",
            Acceptance::Test {
                name: Text::new("cargo test -p spawn-core").expect("spawn-core"),
            },
        ),
        (
            "cap-resource-envelopes",
            Acceptance::Scenario {
                name: Text::new("nightly/029").expect("029"),
            },
        ),
        (
            "cap-deploy-and-systemd",
            Acceptance::Scenario {
                name: Text::new("check-sync-units").expect("sync"),
            },
        ),
        (
            "cap-web-shell-design-system",
            Acceptance::Scenario {
                name: Text::new("check-web").expect("web"),
            },
        ),
        (
            "cap-feature-dependency-truth",
            Acceptance::Test {
                name: Text::new(
                    "cargo test -p spawn-cli --test features_sync --test features_graph",
                )
                .expect("features"),
            },
        ),
        (
            "cap-dual-arch-release-pipeline",
            Acceptance::Test {
                name: Text::new(
                    "bash scripts/test-release-spawn.sh && bash scripts/test-fleet-build-manifest.sh",
                )
                .expect("release"),
            },
        ),
    ];
    for (id, expected) in expected_acceptance {
        let cf = super::revision::ContractFile::from_feature(id, Some(reg_str))
            .unwrap_or_else(|e| panic!("{id}: {e}"));
        assert_eq!(cf.input.acceptance, vec![expected], "{id}");
        assert!(!cf.input.leases.is_empty(), "{id} empty leases");
    }
}

#[test]
fn feature_contract_rejects_undefined_missing_and_flag_conflicts() {
    use serde_json::json;
    use spawn_core::coord::Text;

    let registry_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/feature-map/registry.json");
    let reg_str = registry_path.to_str().expect("utf8 registry path");

    let scratch = Scratch::new("feature_contract_undef");
    let undef_reg = scratch.0.join("registry.json");
    std::fs::write(
        &undef_reg,
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "initiative_id": "demo",
            "boundary": {
                "project_name": "Demo",
                "description": "Test registry",
                "included_categories": [],
                "exclusions": []
            },
            "features": [
                {
                    "id": "feat-undefined",
                    "title": "Undefined capability",
                    "kind": "capability",
                    "summary": "Lacks verification spec",
                    "files": ["crates/demo/src/undef.rs"]
                }
            ]
        }))
        .expect("json"),
    )
    .expect("write synthetic undefined reg");
    let undef_reg_str = undef_reg.to_str().expect("utf8 synthetic registry path");

    let err_undef =
        super::revision::ContractFile::from_feature("feat-undefined", Some(undef_reg_str))
            .err()
            .expect("undefined feature must fail closed");
    assert!(err_undef.contains("undefined feature"), "{err_undef}");

    let cli = super::revision::ContractFile::from_feature("cap-cli-entrypoint", Some(reg_str))
        .expect("cap-cli-entrypoint now carries a defined verification spec");
    assert_eq!(cli.feature.as_deref(), Some("cap-cli-entrypoint"));
    assert_eq!(
        cli.input.acceptance,
        vec![Acceptance::Test {
            name: Text::new(
                "cargo test -p spawn-cli --test help --test agent_cli --test config_toml"
            )
            .expect("cli test acceptance"),
        }]
    );
    assert!(!cli.input.leases.is_empty());

    let err_missing =
        super::revision::ContractFile::from_feature("cap-does-not-exist", Some(reg_str))
            .err()
            .expect("missing feature must fail closed");
    assert!(err_missing.contains("unknown feature"), "{err_missing}");

    let conflict_flags = Flags::parse(&[
        "--contract-file".to_string(),
        "a.json".to_string(),
        "--feature".to_string(),
        "cap-workspace-toolchain".to_string(),
    ])
    .expect("flags");
    assert!(super::revision::ContractFile::from_assign_flags(&conflict_flags).is_err());

    let orphan_registry_flags = Flags::parse(&[
        "--registry".to_string(),
        reg_str.to_string(),
        "--mission".to_string(),
        "1".to_string(),
    ])
    .expect("flags");
    assert!(super::revision::ContractFile::from_assign_flags(&orphan_registry_flags).is_err());
}

fn write_custom_feature_registry(dir: &std::path::Path) -> std::path::PathBuf {
    use serde_json::json;

    let custom_reg = dir.join("registry.json");
    std::fs::write(
        &custom_reg,
        serde_json::to_vec(&json!({
            "schema_version": 1,
            "initiative_id": "demo",
            "boundary": {
                "project_name": "Demo",
                "description": "Test registry",
                "included_categories": [],
                "exclusions": []
            },
            "features": [
                {
                    "id": "feat-test-only",
                    "title": "Test only",
                    "kind": "capability",
                    "summary": "Only tests",
                    "files": ["crates/demo/tests/e2e.rs"],
                    "verification": {
                        "check": { "kind": "check", "name": "tests" },
                        "invariants": []
                    }
                },
                {
                    "id": "feat-mixed",
                    "title": "Mixed",
                    "kind": "capability",
                    "summary": "Prod and test",
                    "files": ["crates/demo/src/lib.rs", "crates/demo/tests/unit.rs"],
                    "verification": {
                        "check": { "kind": "review" },
                        "invariants": ["registry_covers_files"]
                    }
                },
                {
                    "id": "feat-bad-inv",
                    "title": "Bad inv",
                    "kind": "capability",
                    "summary": "Unknown invariant",
                    "files": ["crates/demo/src/bad.rs"],
                    "verification": {
                        "check": { "kind": "check", "name": "clippy" },
                        "invariants": ["not_a_real_invariant"]
                    }
                },
                {
                    "id": "feat-protected",
                    "title": "Protected inv",
                    "kind": "capability",
                    "summary": "Needs protected list",
                    "files": ["crates/demo/src/prot.rs"],
                    "verification": {
                        "check": { "kind": "check", "name": "clippy" },
                        "invariants": ["protected_paths_untouched"]
                    }
                }
            ]
        }))
        .expect("json"),
    )
    .expect("write custom reg");
    custom_reg
}

#[test]
fn feature_contract_handles_mixed_prod_test_review_and_invalid_invariants() {
    use spawn_core::coord::{FileLockLease, LeaseMode, LeasePath, RepoPath};

    let scratch = Scratch::new("feature_contract_edges");
    let custom_reg = write_custom_feature_registry(&scratch.0);
    let custom_str = custom_reg.to_str().expect("utf8");
    assert!(
        super::revision::ContractFile::from_feature("feat-test-only", Some(custom_str))
            .err()
            .expect("test-only rejected")
            .contains("no production files")
    );
    let mixed =
        super::revision::ContractFile::from_feature("feat-mixed", Some(custom_str)).expect("mixed");
    assert_eq!(mixed.input.leases.len(), 1);
    assert!(mixed.input.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("crates/demo/src/lib.rs").expect("path")),
        mode: LeaseMode::Exclusive,
    }));
    assert_eq!(mixed.input.acceptance, vec![Acceptance::Review {}]);
    assert!(
        mixed
            .input
            .invariants
            .contains(&Invariant::LeasesRespected {})
    );
    assert!(
        mixed
            .input
            .invariants
            .contains(&Invariant::RegistryCoversFiles {})
    );

    assert!(
        super::revision::ContractFile::from_feature("feat-bad-inv", Some(custom_str))
            .err()
            .expect("unknown invariant rejected")
            .contains("unknown verification invariant")
    );
    assert!(
        super::revision::ContractFile::from_feature("feat-protected", Some(custom_str))
            .err()
            .expect("protected invariant rejected")
            .contains("protected_paths_untouched")
    );
}

fn seed_bare_main_and_ff_commit(
    root: &std::path::Path,
) -> (String, String, String, std::path::PathBuf) {
    use crate::sources::test_git;

    let seed = root.join("seed");
    let source = root.join("source.git");
    std::fs::create_dir_all(&seed).expect("seed dir");
    let seed_str = seed.to_string_lossy().to_string();
    let source_str = source.to_string_lossy().to_string();

    test_git(&["init", "-q", "-b", "main", &seed_str]).expect("init seed");
    std::fs::write(seed.join("README.md"), "v1\n").expect("write v1");
    test_git(&["-C", &seed_str, "add", "-A"]).expect("add v1");
    test_git(&["-C", &seed_str, "commit", "-q", "-m", "v1"]).expect("commit v1");
    let c1 = test_git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("rev-parse c1");

    test_git(&["clone", "-q", "--bare", &seed_str, &source_str]).expect("clone bare");

    std::fs::write(seed.join("README.md"), "v2\n").expect("write v2");
    test_git(&["-C", &seed_str, "add", "-A"]).expect("add v2");
    test_git(&["-C", &seed_str, "commit", "-q", "-m", "v2"]).expect("commit v2");
    let c2 = test_git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("rev-parse c2");

    (source_str, c1, c2, seed)
}

#[test]
fn main_base_hydrates_externally_fast_forwarded_bare_main_and_is_idempotent() {
    use crate::sources::{BorrowedPgRefLedger, mirror_path, test_git};
    use spawn_cas::Digest;
    use spawn_host::{CasMerkleStore, GitBorderAdapter};
    use spawn_postgres::testing::TestSchema;

    let scratch = Scratch::new("hydrate_ff");
    let schema = TestSchema::new("coord_hydrate_ff");
    let store = schema.store();
    let ws_root = scratch.0.join("ws");
    let cas_dir = ws_root.join(".d6/cas");
    std::fs::create_dir_all(&cas_dir).expect("cas dir");
    let (source_str, c1, c2, seed) = seed_bare_main_and_ff_commit(&scratch.0);
    let seed_str = seed.to_string_lossy().to_string();

    let cas = CasMerkleStore::open(&cas_dir).expect("open cas");
    crate::storage::ensure_store_gc_fence_bound(&cas, &store).expect("bind gc fence");
    let expected_project = mirror_path(&ws_root, Some(&source_str))
        .expect("mirror path")
        .to_string_lossy()
        .into_owned();
    GitBorderAdapter::new()
        .import_bare_repo(
            &cas,
            &BorrowedPgRefLedger::new(&store),
            &expected_project,
            std::path::Path::new(&source_str),
            "seed c1",
        )
        .expect("import c1");

    test_git(&[
        "-C",
        &seed_str,
        "push",
        "-q",
        &source_str,
        "HEAD:refs/heads/main",
    ])
    .expect("external ff push c2");
    assert!(
        store.get_snapshot_by_oid(&c2).expect("query c2").is_none(),
        "c2 must start un-imported"
    );

    let snap_1 = store
        .get_snapshot_by_oid(&c1)
        .expect("query c1")
        .expect("c1 snapshot");
    let base_first =
        super::revision::main_base(&store, Some(&cas_dir), &source_str).expect("hydrate c2");
    assert_eq!(base_first.commit.as_str(), c2);

    let snap_2 = store
        .get_snapshot_by_oid(&c2)
        .expect("query c2 after hydrate")
        .expect("c2 snapshot must exist");
    assert_eq!(base_first.snapshot.to_string(), snap_2.id);
    assert_eq!(snap_2.parents, vec![snap_1.id.clone()]);
    assert_eq!(snap_2.project, expected_project);
    let tree_digest = Digest::parse(&snap_2.tree).expect("tree digest");
    assert!(cas.cas().has(&tree_digest), "CAS must hold hydrated tree");

    let refs = store.list_refs(Some(&expected_project)).expect("list refs");
    let main_ref = refs
        .iter()
        .find(|r| r.name == "main" && r.kind == spawn_postgres::RefKind::Main)
        .expect("existing main ref");
    assert_eq!(
        main_ref.snapshot, snap_1.id,
        "existing D6 gate-owned main ref must not be overwritten"
    );

    let base_second =
        super::revision::main_base(&store, Some(&cas_dir), &source_str).expect("idempotent base");
    assert_eq!(base_second, base_first);
    let refs_after = store.list_refs(Some(&expected_project)).expect("list refs");
    assert_eq!(refs_after.len(), refs.len());
}

#[test]
fn main_base_fails_closed_without_initialized_cas_or_importable_source() {
    use crate::sources::test_git;
    use spawn_postgres::testing::TestSchema;

    let scratch = Scratch::new("hydrate_fail_closed");
    let schema = TestSchema::new("coord_hydrate_fail_closed");
    let store = schema.store();
    let (source_str, _c1, c2, seed) = seed_bare_main_and_ff_commit(&scratch.0);
    let seed_str = seed.to_string_lossy().to_string();
    test_git(&[
        "-C",
        &seed_str,
        "push",
        "-q",
        &source_str,
        "HEAD:refs/heads/main",
    ])
    .expect("push c2");

    let err_none = super::revision::main_base(&store, None, &source_str)
        .expect_err("cas_dir = None must fail closed");
    assert!(err_none.contains("has no D6 snapshot"), "{err_none}");
    assert!(
        store.get_snapshot_by_oid(&c2).expect("q").is_none(),
        "must not synthesize snapshot"
    );

    let unmarked_dir = scratch.0.join("unmarked");
    std::fs::create_dir_all(&unmarked_dir).expect("unmarked dir");
    let err_unmarked = super::revision::main_base(&store, Some(&unmarked_dir), &source_str)
        .expect_err("unmarked cas_dir must fail closed");
    assert!(
        err_unmarked.contains("has no D6 snapshot"),
        "{err_unmarked}"
    );
    assert!(
        !unmarked_dir.join(spawn_cas::CAS_MARKER).exists(),
        "must never initialize unmarked directory"
    );
    assert!(store.get_snapshot_by_oid(&c2).expect("q").is_none());

    let cas_dir = scratch.0.join("ws/.d6/cas");
    let _ = spawn_cas::Store::open(&cas_dir).expect("init cas");
    assert!(
        crate::sources::hydrate_source_main_snapshot(
            &store,
            Some(&cas_dir),
            "/nonexistent/spawn-repo.git",
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        )
        .expect("nonexistent repo returns Ok(None)")
        .is_none()
    );
    assert!(
        crate::sources::hydrate_source_main_snapshot(
            &store,
            Some(&cas_dir),
            &source_str,
            "not-a-hex-oid",
        )
        .expect("bogus oid returns Ok(None)")
        .is_none()
    );
}

#[test]
fn main_base_hydrates_fresh_project_and_bootstraps_main_ref() {
    use crate::sources::{mirror_path, test_git};
    use spawn_host::CasMerkleStore;
    use spawn_postgres::testing::TestSchema;

    let scratch = Scratch::new("hydrate_fresh");
    let schema = TestSchema::new("coord_hydrate_fresh");
    let store = schema.store();
    let ws_root = scratch.0.join("ws");
    let cas_dir = ws_root.join(".d6/cas");
    let _ = spawn_cas::Store::open(&cas_dir).expect("init cas");
    let (source_str, c1, c2, seed) = seed_bare_main_and_ff_commit(&scratch.0);
    let seed_str = seed.to_string_lossy().to_string();
    test_git(&[
        "-C",
        &seed_str,
        "push",
        "-q",
        &source_str,
        "HEAD:refs/heads/main",
    ])
    .expect("push c2");

    let base =
        super::revision::main_base(&store, Some(&cas_dir), &source_str).expect("fresh hydrate");
    assert_eq!(base.commit.as_str(), c2);
    assert!(store.get_snapshot_by_oid(&c1).expect("q c1").is_some());
    assert!(store.get_snapshot_by_oid(&c2).expect("q c2").is_some());

    let expected_project = mirror_path(&ws_root, Some(&source_str))
        .expect("mirror path")
        .to_string_lossy()
        .into_owned();
    let refs = store.list_refs(Some(&expected_project)).expect("list refs");
    let main_ref = refs
        .iter()
        .find(|r| r.name == "main" && r.kind == spawn_postgres::RefKind::Main)
        .expect("bootstrapped main ref");
    assert_eq!(main_ref.snapshot, base.snapshot.to_string());

    let cas = CasMerkleStore::open(&cas_dir).expect("reopen cas");
    crate::storage::ensure_store_gc_fence_bound(&cas, &store)
        .expect("refs.journal and spawn_ref_log must stay in sync");
}

struct BareObjectiveHydrationFixture {
    store: spawn_postgres::PostgresStore,
    _schema: spawn_postgres::testing::TestSchema,
    dir: std::path::PathBuf,
    seed: std::path::PathBuf,
    source_git: std::path::PathBuf,
    backlog: std::path::PathBuf,
    ws_root: std::path::PathBuf,
    mission_id: i64,
}

impl Drop for BareObjectiveHydrationFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl BareObjectiveHydrationFixture {
    fn new(case: &str) -> Self {
        use crate::objectives::test_sample_feature_registry;
        use crate::sources::{BorrowedPgRefLedger, mirror_path, test_git};
        use serde_json::json;
        use spawn_host::{CasMerkleStore, GitBorderAdapter};

        let dir = std::env::temp_dir().join(format!(
            "spawn-obj-hydrate-{case}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let seed = dir.join("seed");
        let source_git = dir.join("source.git");
        let backlog = dir.join("backlog");
        let gate = dir.join("gate");
        let ws_root = dir.join("ws");
        let cas_dir = ws_root.join(".d6/cas");
        std::fs::create_dir_all(seed.join("docs/feature-map")).expect("reg dir");
        std::fs::create_dir_all(seed.join("crates/demo/src")).expect("src dir");
        std::fs::create_dir_all(&backlog).expect("backlog dir");
        std::fs::create_dir_all(&gate).expect("gate dir");
        for check in ["check-clippy.sh", "check-tests.sh"] {
            std::fs::write(gate.join(check), "#!/bin/sh\n").expect("gate check");
        }
        std::fs::create_dir_all(&cas_dir).expect("cas dir");

        std::fs::write(seed.join("crates/demo/src/a.rs"), "pub fn a() {}\n").expect("a.rs");
        std::fs::write(seed.join("crates/demo/src/b.rs"), "pub fn b() {}\n").expect("b.rs");
        std::fs::write(
            seed.join("crates/demo/src/shared.rs"),
            "pub fn shared() {}\n",
        )
        .expect("shared.rs");
        std::fs::write(
            seed.join("docs/feature-map/registry.json"),
            serde_json::to_vec_pretty(&test_sample_feature_registry()).expect("registry json"),
        )
        .expect("write registry");

        let seed_str = seed.display().to_string();
        let source_str = source_git.display().to_string();
        test_git(&["init", "-q", "-b", "main", &seed_str]).expect("git init");
        test_git(&["-C", &seed_str, "add", "-A"]).expect("git add");
        test_git(&["-C", &seed_str, "commit", "-q", "-m", "v1"]).expect("git commit");
        test_git(&["clone", "-q", "--bare", &seed_str, &source_str]).expect("clone bare");

        let schema = spawn_postgres::testing::TestSchema::new(case);
        let store = schema.store();
        let cas = CasMerkleStore::open(&cas_dir).expect("open cas");
        crate::storage::ensure_store_gc_fence_bound(&cas, &store).expect("bind gc fence");
        let project = mirror_path(&ws_root, Some(&source_str))
            .expect("mirror path")
            .to_string_lossy()
            .into_owned();
        GitBorderAdapter::new()
            .import_bare_repo(
                &cas,
                &BorrowedPgRefLedger::new(&store),
                &project,
                &source_git,
                "seed v1",
            )
            .expect("import v1");

        store
            .resident_propose_in("rsi", "Objective resident", Some("workers"))
            .expect("propose");
        store.resident_approve("rsi").expect("approve");
        let mission_id = store
            .mission_add("hydrate-obj", &json!([source_str]), "human")
            .expect("mission_add");
        store
            .mission_configure(
                mission_id,
                Some(&gate.display().to_string()),
                "gate",
                None,
                Some(&json!({
                    "backlog": backlog.display().to_string(),
                    "resident": "rsi",
                    "workers": 4
                })),
                &[],
            )
            .expect("configure");

        Self {
            store,
            _schema: schema,
            dir,
            seed,
            source_git,
            backlog,
            ws_root,
            mission_id,
        }
    }

    fn mission_snapshot(&self) -> crate::objectives::TestMission {
        let missions: Vec<crate::objectives::TestMission> =
            serde_json::from_value(self.store.gated_missions().expect("gated")).expect("missions");
        missions
            .into_iter()
            .find(|m| m.id == self.mission_id)
            .expect("mission snapshot")
    }

    fn advance_main_v2(&self) -> String {
        use crate::sources::test_git;

        let seed_str = self.seed.display().to_string();
        let source_str = self.source_git.display().to_string();
        std::fs::write(
            self.seed.join("crates/demo/src/b.rs"),
            "pub fn b() -> i32 { 2 }\n",
        )
        .expect("update b.rs");
        test_git(&["-C", &seed_str, "add", "-A"]).expect("add v2");
        test_git(&["-C", &seed_str, "commit", "-q", "-m", "v2"]).expect("commit v2");
        let commit_2 = test_git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("rev-parse v2");
        test_git(&[
            "-C",
            &seed_str,
            "push",
            "-q",
            &source_str,
            "HEAD:refs/heads/main",
        ])
        .expect("external ff push v2");
        commit_2
    }

    fn write_feature_objective(&self, id: u32, file: &str, feature: &str) {
        use serde_json::json;

        std::fs::write(
            self.backlog.join(file),
            serde_json::to_vec_pretty(&json!({
                "id": id,
                "title": format!("Deliver {feature}"),
                "prompt": format!("Implement {feature}."),
                "feature": feature,
            }))
            .expect("objective json"),
        )
        .expect("write objective");
    }
}

#[test]
fn objective_assign_hydrates_externally_advanced_bare_main_and_fails_closed_without_cas() {
    use std::collections::BTreeSet;

    let fix = BareObjectiveHydrationFixture::new("obj_hydrate_main");
    let source_str = fix.source_git.display().to_string();
    let commit_2 = fix.advance_main_v2();
    assert!(
        fix.store
            .get_snapshot_by_oid(&commit_2)
            .expect("q c2")
            .is_none(),
        "commit_2 must not be imported before assign"
    );

    let unmarked_dir = fix.dir.join("unmarked");
    std::fs::create_dir_all(&unmarked_dir).expect("unmarked dir");
    for missing_cas in [None, Some(unmarked_dir.as_path())] {
        let err = crate::objectives::resolve_objective_base(&fix.store, missing_cas, &source_str)
            .expect_err("must fail closed without initialized CAS");
        assert!(err.contains("has no D6 snapshot"), "{err}");
    }
    assert!(
        !unmarked_dir.join(spawn_cas::CAS_MARKER).exists(),
        "unmarked dir must not gain a CAS marker"
    );
    assert!(
        fix.store
            .get_snapshot_by_oid(&commit_2)
            .expect("q")
            .is_none()
    );

    fix.write_feature_objective(1, "001.json", "cap-defined");
    let none = BTreeSet::new();
    let first = crate::objectives::assign_next(
        &fix.store,
        Some(&fix.ws_root),
        &fix.mission_snapshot(),
        &none,
    )
    .expect("assign 001 with auto hydration");
    assert_eq!(first.len(), 1);
    let held_1 = fix
        .store
        .task_contract_held(first[0])
        .expect("q held 1")
        .expect("held 1");
    let snap_2 = fix
        .store
        .get_snapshot_by_oid(&commit_2)
        .expect("q hydrated")
        .expect("hydrated snapshot");
    assert_eq!(held_1.contract.base.commit.as_str(), commit_2);
    assert_eq!(held_1.contract.base.snapshot.to_string(), snap_2.id);

    fix.write_feature_objective(2, "002.json", "cap-sibling");
    let second = crate::objectives::assign_next(
        &fix.store,
        Some(&fix.ws_root),
        &fix.mission_snapshot(),
        &none,
    )
    .expect("assign 002 idempotent fast path");
    assert_eq!(second.len(), 1);
    let held_2 = fix
        .store
        .task_contract_held(second[0])
        .expect("q held 2")
        .expect("held 2");
    assert_eq!(held_2.contract.base, held_1.contract.base);
}
