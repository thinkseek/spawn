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
    assert_eq!(subject("fleet"), Ok(Subject::Fleet));
    assert_eq!(subject("mission:7"), Ok(Subject::Mission { id: 7 }));
    assert_eq!(subject("task:612"), Ok(Subject::Task { id: 612 }));
    for wrong in ["fleet:1", "mission:x", "objective:3", ""] {
        assert!(subject(wrong).is_err(), "{wrong}");
    }
    assert_eq!(supersedes(None), Ok(Supersedes::Nothing));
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
            "t565u-wild-file-scan",
            Acceptance::Scenario {
                name: Text::new("check-features").expect("features"),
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
