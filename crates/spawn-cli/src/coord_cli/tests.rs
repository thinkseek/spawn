//! Context plane CLI contract matrix: CAS, `show`, contract inputs, protected lists,
//! decisions, feature-map contract derivation, and bare-main / objective hydration.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::json;
use spawn_core::coord::{
    Acceptance, Canonical, DecisionRecord, FileLockLease, Invariant, LeaseMode, LeasePath,
    RepoPath, Sha256, Subject, Supersedes, TaskContract, Text,
};
use spawn_postgres::ContextRecord;

use super::decide::{decision, subject, supersedes};
use super::input::{Binding, ContractInput};
use super::revision::ContractFile;
use super::show::{Found, find};
use crate::Flags;
use crate::coord_store::cas::{ContextCas, digest_of};
use crate::coord_store::protected::ProtectedList;

const CONTRACT: &[u8] = include_bytes!("../../../spawn-core/testdata/context-v1/task-contract.ctx");
const DECISION: &[u8] = include_bytes!("../../../spawn-core/testdata/context-v1/decision.ctx");
const PROTECTED: &[u8] = include_bytes!("../../../../rsi/scenarios/protected");

struct Scratch(crate::test_scratch::TestScratch);
impl Scratch {
    fn new(name: &str) -> Self {
        Self(crate::test_scratch::TestScratch::new("coord-cli", name))
    }
    fn store(&self) -> ContextCas {
        ContextCas::new(spawn_cas::Store::open(self.0.join("cas")).expect("cas"))
    }
}

#[test]
fn context_cas_show_contract_protected_and_decision_matrix() {
    // 1. CAS put/get/damage-preserved/open-missing + task pin/unpin.
    let sc = Scratch::new("cas-pins-show");
    let cas = sc.store();
    let golden = TaskContract::decode(CONTRACT).expect("contract");
    let cdig = cas.put(&golden).expect("put");
    assert_eq!(
        (
            cdig,
            cas.get(&cdig).expect("g"),
            cas.get(&Sha256::of(b"none")).expect("n")
        ),
        (golden.digest().expect("d"), Some(CONTRACT.to_vec()), None)
    );
    let raw = spawn_cas::Store::open(sc.0.join("cas")).expect("raw");
    let obj = raw.object_path(&digest_of(&cdig));
    std::fs::set_permissions(&obj, std::fs::Permissions::from_mode(0o644)).expect("rw");
    std::fs::write(&obj, b"spawn-context-v1\n{}").expect("dmg");
    assert!(matches!(cas.get(&cdig), Err(e) if e.contains("damaged")));
    assert_eq!(std::fs::read(&obj).expect("r"), b"spawn-context-v1\n{}");
    assert!(ContextCas::open(&sc.0.join("nowhere")).is_err());

    let (one, two) = (
        cas.put_bytes(b"one").expect("1"),
        cas.put_bytes(b"two").expect("2"),
    );
    cas.pin_task(612, &[one]).expect("p1");
    cas.pin_task(612, &[two, one]).expect("p2");
    assert_eq!(
        cas.pinned(612).expect("r"),
        [digest_of(&one), digest_of(&two)].into_iter().collect()
    );
    assert_eq!(
        cas.pinned_tasks()
            .expect("pt")
            .iter()
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        [612]
    );
    cas.unpin_task(612).expect("unpin");
    assert!(cas.pinned(612).expect("r").is_empty() && cas.pinned_tasks().expect("pt").is_empty());

    // 2. `context show` fallback to log + writeback + digest mismatch / missing error.
    let dec = DecisionRecord::decode(DECISION).expect("dec");
    let ddig = dec.digest().expect("dd");
    let log = || Ok(Some(ContextRecord::Decision(dec.clone())));
    assert_eq!(
        find(&ddig, Some(&cas), log).expect("log"),
        (DECISION.to_vec(), Found::Log { written_back: true })
    );
    assert_eq!(
        find(&ddig, Some(&cas), || panic!("hit")).expect("hit"),
        (DECISION.to_vec(), Found::Store)
    );
    assert_eq!(
        find(&ddig, None, log).expect("nostore").1,
        Found::Log {
            written_back: false
        }
    );
    let other = Sha256::of(b"other");
    assert!(
        find(&other, Some(&cas), log).is_err() && find(&other, Some(&cas), || Ok(None)).is_err()
    );
}

#[test]
fn contract_input_protected_and_decision_contract() {
    let sc = Scratch::new("input-prot-dec");
    let golden = TaskContract::decode(CONTRACT).expect("contract");
    // 3. ContractInput parsing, protected digest binding, ProtectedList matching, and decision flags.
    let inp = ContractInput::parse(br#"{"goal":"Shrink the prompt"}"#).expect("inp");
    let built = inp
        .contract(
            Binding {
                task: 9,
                revision: 1,
                mission: 7,
                source: golden.source,
                base: golden.base,
                context: golden.context,
            },
            inp.invariants(None),
        )
        .expect("c");
    assert_eq!(
        (
            built.acceptance.as_slice(),
            built.leases.is_empty(),
            TaskContract::decode(&built.encode().expect("e")).expect("d")
        ),
        (&[Acceptance::Review {}][..], true, built.clone())
    );
    assert!(
        ContractInput::parse(br#"{"goal":"x","task":9}"#).is_err()
            && ContractInput::parse(br#"{"goal":""}"#).is_err()
            && ContractInput::parse(&vec![b' '; spawn_core::coord::RECORD_CAP + 1]).is_err()
    );

    std::fs::write(sc.0.join("protected"), PROTECTED).expect("w");
    let pinp = ContractInput::parse(
        br#"{"goal":"x","protected":"protected","invariants":[{"type":"leases_respected"}]}"#,
    )
    .expect("p");
    let plist = pinp.protected_bytes(&sc.0).expect("r").expect("s");
    assert_eq!(plist.digest, Sha256::of(PROTECTED));
    let invs = pinp.invariants(Some(&plist));
    assert!(
        invs.contains(&Invariant::ProtectedPathsUntouched { list: plist.digest })
            && invs.contains(&Invariant::LeasesRespected {})
    );
    std::fs::write(sc.0.join("protected"), [0xff, 0xfe]).expect("bad");
    assert!(pinp.protected_bytes(&sc.0).is_err());

    let pl = ProtectedList::parse(PROTECTED).expect("pl");
    for p in [
        "web/public/sw.js",
        "rsi/scenarios/protected",
        "scripts/rsi/gate.sh",
        ".cargo/config.toml",
    ] {
        assert!(pl.protects(p), "{p}");
    }
    for p in [
        "web/src/main.js",
        "web/test/a.test.js",
        "crates/spawn-cli/src/main.rs",
    ] {
        assert!(!pl.protects(p), "{p}");
    }
    assert!(
        ProtectedList::parse(b"# c\nweb/\n!\n")
            .expect("b")
            .protects("web/x")
            && ProtectedList::parse(&[0xff]).is_err()
    );
}

#[test]
fn decision_flags_subject_and_supersedes_contract() {
    assert_eq!(
        (subject("fleet"), subject("mission:7"), subject("task:612")),
        (
            Ok(Subject::Fleet {}),
            Ok(Subject::Mission { id: 7 }),
            Ok(Subject::Task { id: 612 })
        )
    );
    for bad in ["fleet:1", "mission:x", "objective:3", ""] {
        assert!(subject(bad).is_err());
    }
    let sd = Sha256::of(b"a decision");
    assert_eq!(
        (supersedes(None), supersedes(Some(&sd.to_string()))),
        (
            Ok(Supersedes::Nothing {}),
            Ok(Supersedes::Decision { digest: sd })
        )
    );
    assert!(supersedes(Some("sha256:XYZ")).is_err());
    let ws = |l: &[&str]| l.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    let d1 = decision(
        &Flags::parse(&ws(&["--about", "mission:7", "--text", "-"])).expect("f"),
        &mut "Keep the quote.\n".as_bytes(),
    )
    .expect("d");
    assert_eq!(
        (d1.text.as_str(), d1.about),
        ("Keep the quote.", Subject::Mission { id: 7 })
    );
    let oversized = "x".repeat(spawn_core::coord::DECISION_CAP + 1);
    assert!(
        decision(
            &Flags::parse(&ws(&["--about", "fleet", "--text", &oversized])).expect("f"),
            &mut std::io::empty()
        )
        .is_err()
    );
}

#[test]
fn feature_contract_derivation_and_edge_cases_matrix() {
    let reg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/feature-map/registry.json");
    let reg_s = reg.to_str().expect("utf8");
    let tc = ContractFile::from_feature("cap-workspace-toolchain", Some(reg_s)).expect("tc");
    assert!(
        tc.input.invariants.contains(&Invariant::LeasesRespected {})
            && tc.input.invariants.contains(&Invariant::NoBuildTimeCode {})
    );
    assert!(tc.input.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("Cargo.toml").expect("p")),
        mode: LeaseMode::Shared
    }));
    assert!(tc.input.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("clippy.toml").expect("p")),
        mode: LeaseMode::Exclusive
    }));

    for (id, acc) in [
        ("cap-workspace-toolchain", Acceptance::Check { name: Text::new("clippy").expect("t") }),
        ("cap-project-documentation", Acceptance::Test { name: Text::new("python3 scripts/check-docs.py").expect("t") }),
        ("cap-bridge-events", Acceptance::Test { name: Text::new("cargo test -p spawn-core").expect("t") }),
        ("cap-resource-envelopes", Acceptance::Scenario { name: Text::new("nightly/029").expect("t") }),
        ("cap-deploy-and-systemd", Acceptance::Scenario { name: Text::new("check-sync-units").expect("t") }),
        ("cap-web-shell-design-system", Acceptance::Scenario { name: Text::new("check-web").expect("t") }),
        ("cap-feature-dependency-truth", Acceptance::Test { name: Text::new("cargo test -p spawn-cli --test features_sync").expect("t") }),
        ("cap-dual-arch-release-pipeline", Acceptance::Test { name: Text::new("bash scripts/test-release-spawn.sh && bash scripts/test-fleet-build-manifest.sh").expect("t") }),
        ("cap-cli-entrypoint", Acceptance::Test { name: Text::new("cargo test -p spawn-cli --test help --test agent_cli --test config_toml").expect("t") }),
    ] {
        let cf = ContractFile::from_feature(id, Some(reg_s)).unwrap_or_else(|e| panic!("{id}: {e}"));
        assert_eq!((cf.input.acceptance, cf.input.leases.is_empty()), (vec![acc], false), "{id}");
    }
    assert!(
        ContractFile::from_feature("cap-does-not-exist", Some(reg_s))
            .err()
            .expect("e")
            .contains("unknown feature")
    );

    let conflict = Flags::parse(&[
        "--contract-file".into(),
        "a.json".into(),
        "--feature".into(),
        "cap-workspace-toolchain".into(),
    ])
    .expect("f");
    let orphan = Flags::parse(&[
        "--registry".into(),
        reg_s.into(),
        "--mission".into(),
        "1".into(),
    ])
    .expect("f");
    assert!(
        ContractFile::from_assign_flags(&conflict).is_err()
            && ContractFile::from_assign_flags(&orphan).is_err()
    );

    let sc = Scratch::new("feature_custom");
    let custom = sc.0.join("registry.json");
    std::fs::write(&custom, serde_json::to_vec(&json!({
        "schema_version":1,"initiative_id":"demo","boundary":{"project_name":"D","description":"T","included_categories":[],"exclusions":[]},
        "features":[
            {"id":"feat-undef","title":"U","kind":"capability","summary":"U","files":["crates/demo/src/u.rs"]},
            {"id":"feat-test-only","title":"T","kind":"capability","summary":"T","files":["crates/demo/tests/e2e.rs"],"verification":{"check":{"kind":"check","name":"tests"},"invariants":[]}},
            {"id":"feat-mixed","title":"M","kind":"capability","summary":"M","files":["crates/demo/src/lib.rs","crates/demo/tests/u.rs"],"verification":{"check":{"kind":"review"},"invariants":["registry_covers_files"]}},
            {"id":"feat-bad-inv","title":"B","kind":"capability","summary":"B","files":["crates/demo/src/b.rs"],"verification":{"check":{"kind":"check","name":"clippy"},"invariants":["bogus"]}},
            {"id":"feat-prot","title":"P","kind":"capability","summary":"P","files":["crates/demo/src/p.rs"],"verification":{"check":{"kind":"check","name":"clippy"},"invariants":["protected_paths_untouched"]}}
        ]
    })).expect("j")).expect("w");
    let cs = custom.to_str().expect("s");
    for (id, needle) in [
        ("feat-undef", "undefined feature"),
        ("feat-test-only", "no production files"),
        ("feat-bad-inv", "unknown verification invariant"),
        ("feat-prot", "protected_paths_untouched"),
    ] {
        assert!(
            ContractFile::from_feature(id, Some(cs))
                .err()
                .expect(id)
                .contains(needle)
        );
    }
    let mixed = ContractFile::from_feature("feat-mixed", Some(cs)).expect("m");
    assert_eq!(
        (mixed.input.leases.len(), mixed.input.acceptance),
        (3, vec![Acceptance::Review {}])
    );
    assert!(
        mixed
            .input
            .invariants
            .contains(&Invariant::RegistryCoversFiles {})
    );
}

#[test]
fn feature_contract_leases_cover_tests_registry_and_owned_dirs() {
    let sc = Scratch::new("feature_leases");
    let custom = sc.0.join("registry.json");
    std::fs::write(&custom, serde_json::to_vec(&json!({
        "schema_version":1,"initiative_id":"demo","boundary":{"project_name":"D","description":"T","included_categories":[],"exclusions":[]},
        "features":[
            {"id":"feat-peer","title":"P","kind":"capability","summary":"P","files":["crates/demo/src/p.rs","crates/demo/tests/e.rs"],"verification":{"check":{"kind":"review"},"invariants":[]}},
            {"id":"feat-mixed","title":"M","kind":"capability","summary":"M","files":["crates/demo/src/lib.rs","crates/demo/tests/u.rs"],"verification":{"check":{"kind":"review"},"invariants":["registry_covers_files"]}},
            {"id":"feat-owned-dir","title":"O","kind":"capability","summary":"O","files":["crates/owned/src/lib.rs","crates/owned/src/sub/mod.rs"],"verification":{"check":{"kind":"review"},"invariants":["registry_covers_files"]}},
            {"id":"feat-reg","title":"R","kind":"capability","summary":"R","files":["docs/feature-map/registry.json","docs/feature-map/meta.json"],"verification":{"check":{"kind":"review"},"invariants":["registry_covers_files"]}}
        ]
    })).expect("j")).expect("w");
    let cs = custom.to_str().expect("s");

    let mixed = ContractFile::from_feature("feat-mixed", Some(cs)).expect("m");
    assert!(mixed.input.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("crates/demo/tests/u.rs").expect("p")),
        mode: LeaseMode::Exclusive,
    }));
    assert!(mixed.input.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("docs/feature-map/registry.json").expect("p")),
        mode: LeaseMode::Shared,
    }));
    assert!(!mixed.input.leases.contains(&FileLockLease {
        path: LeasePath::Dir(RepoPath::new("crates/demo/src").expect("p")),
        mode: LeaseMode::Exclusive,
    }));

    let owned = ContractFile::from_feature("feat-owned-dir", Some(cs)).expect("o");
    assert!(owned.input.leases.contains(&FileLockLease {
        path: LeasePath::Dir(RepoPath::new("crates/owned/src").expect("p")),
        mode: LeaseMode::Exclusive,
    }));
    assert!(!owned.input.leases.contains(&FileLockLease {
        path: LeasePath::Dir(RepoPath::new("crates/owned/src/sub").expect("p")),
        mode: LeaseMode::Exclusive,
    }));
    let new_file = RepoPath::new("crates/owned/src/memory.rs").expect("p");
    assert!(owned.input.leases.iter().any(|l| l.path.covers(&new_file)));

    let reg_feat = ContractFile::from_feature("feat-reg", Some(cs)).expect("r");
    assert!(reg_feat.input.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("docs/feature-map/registry.json").expect("p")),
        mode: LeaseMode::Shared,
    }));
    assert!(!reg_feat.input.leases.contains(&FileLockLease {
        path: LeasePath::Dir(RepoPath::new("docs/feature-map").expect("p")),
        mode: LeaseMode::Exclusive,
    }));
    for a in &owned.input.leases {
        for b in mixed
            .input
            .leases
            .iter()
            .chain(reg_feat.input.leases.iter())
        {
            assert!(
                !spawn_core::coord::leases_conflict(a, b),
                "unexpected lease conflict between {a:?} and {b:?}"
            );
        }
    }
}

#[test]
fn objective_derivation_accepts_examples_and_tests_only_feature() {
    use spawn_core::feature_coverage::FeatureRegistry;

    // RSI repair regression: a feature owning only `examples/` and `tests/`
    // paths (excluded from the production dep graph) used to fail derivation
    // with "has no production files to lease", so an objective bound to it
    // could never be assigned. The manual `--feature` path stays strict.
    let registry: FeatureRegistry = serde_json::from_value(json!({
        "schema_version": 1, "initiative_id": "demo",
        "boundary": {"project_name": "D", "description": "T", "included_categories": [], "exclusions": []},
        "features": [
            {"id": "cap-cairn-pa-examples", "title": "Cairn PA examples", "kind": "capability", "summary": "S",
             "files": ["examples/pa/basic.rs", "examples/pa/advanced.rs", "tests/ffi_golden.rs"],
             "verification": {"check": {"kind": "check", "name": "check-cairn"}, "invariants": []}}
        ]
    }))
    .expect("registry");

    let strict = super::revision::derive_feature_contract_spec(
        "cap-cairn-pa-examples",
        &registry,
        "registry.json",
        "empty feature id",
    );
    assert!(
        strict
            .err()
            .expect("manual --feature derivation must reject non-production-only features")
            .contains("has no production files to lease"),
        "manual --feature derivation must keep rejecting non-production-only features"
    );

    let spec = super::revision::derive_objective_feature_contract_spec(
        "cap-cairn-pa-examples",
        &registry,
        "registry.json",
        &[],
    )
    .expect("objective derivation must accept an examples/tests-only feature");

    for path in [
        "examples/pa/basic.rs",
        "examples/pa/advanced.rs",
        "tests/ffi_golden.rs",
    ] {
        assert!(
            spec.leases.contains(&FileLockLease {
                path: LeasePath::File(RepoPath::new(path).expect("p")),
                mode: LeaseMode::Exclusive,
            }),
            "missing exclusive lease for {path}; leases={:?}",
            spec.leases
        );
    }
    assert!(spec.leases.contains(&FileLockLease {
        path: LeasePath::File(RepoPath::new("docs/feature-map/registry.json").expect("p")),
        mode: LeaseMode::Shared,
    }));
    assert!(spec.leases.contains(&FileLockLease {
        path: LeasePath::Dir(RepoPath::new("examples/pa").expect("p")),
        mode: LeaseMode::Exclusive,
    }));
    assert_eq!(
        spec.acceptance.as_slice(),
        [Acceptance::Check {
            name: Text::new("check-cairn").expect("t")
        }]
    );
    assert!(spec.invariants.contains(&Invariant::LeasesRespected {}));
}

fn seed_bare_ff(root: &Path) -> (String, String, String, PathBuf) {
    use crate::sources::test_git;
    let (seed, src) = (root.join("seed"), root.join("source.git"));
    std::fs::create_dir_all(&seed).expect("mk");
    let (ss, sr) = (
        seed.to_string_lossy().into_owned(),
        src.to_string_lossy().into_owned(),
    );
    test_git(&["init", "-q", "-b", "main", &ss]).expect("init");
    std::fs::write(seed.join("README.md"), "v1\n").expect("w");
    test_git(&["-C", &ss, "add", "-A"]).expect("a");
    test_git(&["-C", &ss, "commit", "-q", "-m", "v1"]).expect("c1");
    let c1 = test_git(&["-C", &ss, "rev-parse", "HEAD"]).expect("h1");
    test_git(&["clone", "-q", "--bare", &ss, &sr]).expect("clone");
    std::fs::write(seed.join("README.md"), "v2\n").expect("w2");
    test_git(&["-C", &ss, "add", "-A"]).expect("a2");
    test_git(&["-C", &ss, "commit", "-q", "-m", "v2"]).expect("c2");
    let c2 = test_git(&["-C", &ss, "rev-parse", "HEAD"]).expect("h2");
    test_git(&["-C", &ss, "push", "-q", &sr, "HEAD:refs/heads/main"]).expect("push");
    (sr, c1, c2, seed)
}

#[test]
fn main_base_and_objective_hydration_e2e_matrix() {
    use crate::sources::{BorrowedPgRefLedger, mirror_path, test_git};
    use spawn_cas::Digest;
    use spawn_host::{CasMerkleStore, GitBorderAdapter};
    use spawn_postgres::testing::TestSchema;

    // 1. Existing D6 project: externally FF main hydrates idempotently without moving gate-owned main ref.
    let sc1 = Scratch::new("hydrate_ff");
    let schema1 = TestSchema::new("coord_hydrate_ff");
    let st1 = schema1.store();
    let (ws1, cas_dir1) = (sc1.0.join("ws"), sc1.0.join("ws/.d6/cas"));
    std::fs::create_dir_all(&cas_dir1).expect("mk");
    let (bare1, c1, c2, seed1) = seed_bare_ff(&sc1.0);
    // Reset bare main back to c1 before initial import, then push c2.
    test_git(&["-C", &bare1, "update-ref", "refs/heads/main", &c1]).expect("reset");
    let cas1 = CasMerkleStore::open(&cas_dir1).expect("cas");
    crate::storage::ensure_store_gc_fence_bound(&cas1, &st1).expect("fence");
    let proj1 = mirror_path(&ws1, Some(&bare1))
        .expect("mp")
        .to_string_lossy()
        .into_owned();
    GitBorderAdapter::new()
        .import_bare_repo(
            &cas1,
            &BorrowedPgRefLedger::new(&st1),
            &proj1,
            Path::new(&bare1),
            "seed c1",
        )
        .expect("imp");
    test_git(&[
        "-C",
        &seed1.to_string_lossy(),
        "push",
        "-q",
        &bare1,
        "HEAD:refs/heads/main",
    ])
    .expect("push2");
    let snap1 = st1.get_snapshot_by_oid(&c1).expect("q").expect("s1");
    let b1 = super::revision::main_base(&st1, Some(&cas_dir1), &bare1).expect("hyd");
    let snap2 = st1.get_snapshot_by_oid(&c2).expect("q").expect("s2");
    assert_eq!(
        (
            b1.commit.as_str(),
            b1.snapshot.to_string().as_str(),
            &snap2.parents[..],
            snap2.project.as_str()
        ),
        (
            c2.as_str(),
            snap2.id.as_str(),
            &[snap1.id.clone()][..],
            proj1.as_str()
        )
    );
    assert!(cas1.cas().has(&Digest::parse(&snap2.tree).expect("t")));
    let refs1 = st1.list_refs(Some(&proj1)).expect("refs");
    assert_eq!(
        refs1
            .iter()
            .find(|r| r.name == "main" && r.kind == spawn_postgres::RefKind::Main)
            .expect("m")
            .snapshot,
        snap1.id
    );
    assert_eq!(
        super::revision::main_base(&st1, Some(&cas_dir1), &bare1).expect("idem"),
        b1
    );
}

#[test]
fn main_base_fail_closed_and_fresh_bootstrap_e2e() {
    use crate::sources::{hydrate_source_main_snapshot, mirror_path};
    use spawn_host::CasMerkleStore;
    use spawn_postgres::testing::TestSchema;

    // 2. Fail-closed without initialized CAS / unmarked dir / missing repo / bad oid; fresh project bootstraps main ref.
    let sc2 = Scratch::new("hydrate_fc");
    let schema2 = TestSchema::new("coord_hydrate_fc");
    let st2 = schema2.store();
    let (bare2, f_c1, f_c2, _) = seed_bare_ff(&sc2.0);
    let unmarked = sc2.0.join("unmarked");
    std::fs::create_dir_all(&unmarked).expect("mk");
    for d in [None, Some(unmarked.as_path())] {
        assert!(
            super::revision::main_base(&st2, d, &bare2)
                .expect_err("fc")
                .contains("has no D6 snapshot")
        );
    }
    assert!(
        !unmarked.join(spawn_cas::CAS_MARKER).exists()
            && st2.get_snapshot_by_oid(&f_c2).expect("q").is_none()
    );
    let (ws2, cas_dir2) = (sc2.0.join("ws"), sc2.0.join("ws/.d6/cas"));
    let _ = spawn_cas::Store::open(&cas_dir2).expect("cas");
    assert!(
        hydrate_source_main_snapshot(&st2, Some(&cas_dir2), "/no/such.git", &"d".repeat(40))
            .expect("ok")
            .is_none()
    );
    assert!(
        hydrate_source_main_snapshot(&st2, Some(&cas_dir2), &bare2, "not-hex")
            .expect("ok")
            .is_none()
    );
    let bf = super::revision::main_base(&st2, Some(&cas_dir2), &bare2).expect("fresh");
    assert_eq!(bf.commit.as_str(), f_c2);
    assert!(st2.get_snapshot_by_oid(&f_c1).expect("q").is_some());
    let proj2 = mirror_path(&ws2, Some(&bare2))
        .expect("mp")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        st2.list_refs(Some(&proj2))
            .expect("r")
            .iter()
            .find(|r| r.name == "main")
            .expect("m")
            .snapshot,
        bf.snapshot.to_string()
    );
    crate::storage::ensure_store_gc_fence_bound(
        &CasMerkleStore::open(&cas_dir2).expect("cas"),
        &st2,
    )
    .expect("sync");
}

#[test]
fn objective_assign_next_auto_hydration_e2e() {
    use crate::sources::{BorrowedPgRefLedger, mirror_path, test_git};
    use spawn_host::{CasMerkleStore, GitBorderAdapter};
    use spawn_postgres::testing::TestSchema;

    // 3. Objective `assign_next` auto-hydrates externally advanced bare main and fails closed without CAS.
    let sc3 = Scratch::new("obj_hydrate");
    let schema3 = TestSchema::new("obj_hydrate_main");
    let st3 = schema3.store();
    let (seed3, bare3, backlog, gate, ws3) = (
        sc3.0.join("seed"),
        sc3.0.join("source.git"),
        sc3.0.join("backlog"),
        sc3.0.join("gate"),
        sc3.0.join("ws"),
    );
    let cas_dir3 = ws3.join(".d6/cas");
    for d in [
        seed3.join("docs/feature-map"),
        seed3.join("crates/demo/src"),
        backlog.clone(),
        gate.clone(),
        cas_dir3.clone(),
    ] {
        std::fs::create_dir_all(d).expect("mk");
    }
    for ck in ["check-clippy.sh", "check-tests.sh"] {
        std::fs::write(gate.join(ck), "#!/bin/sh\n").expect("w");
    }
    for (f, b) in [
        ("a.rs", "pub fn a() {}\n"),
        ("b.rs", "pub fn b() {}\n"),
        ("shared.rs", "pub fn shared() {}\n"),
    ] {
        std::fs::write(seed3.join("crates/demo/src").join(f), b).expect("w");
    }
    std::fs::write(
        seed3.join("docs/feature-map/registry.json"),
        serde_json::to_vec(&crate::objectives::test_sample_feature_registry()).expect("j"),
    )
    .expect("w");
    let (s3s, r3s) = (seed3.display().to_string(), bare3.display().to_string());
    test_git(&["init", "-q", "-b", "main", &s3s]).expect("init");
    test_git(&["-C", &s3s, "add", "-A"]).expect("add");
    test_git(&["-C", &s3s, "commit", "-q", "-m", "v1"]).expect("c1");
    test_git(&["clone", "-q", "--bare", &s3s, &r3s]).expect("clone");
    let cas3 = CasMerkleStore::open(&cas_dir3).expect("cas");
    crate::storage::ensure_store_gc_fence_bound(&cas3, &st3).expect("fence");
    let proj3 = mirror_path(&ws3, Some(&r3s))
        .expect("mp")
        .to_string_lossy()
        .into_owned();
    GitBorderAdapter::new()
        .import_bare_repo(&cas3, &BorrowedPgRefLedger::new(&st3), &proj3, &bare3, "v1")
        .expect("imp");
    st3.resident_propose_in("rsi", "Obj", Some("workers"))
        .expect("p");
    st3.resident_approve("rsi").expect("a");
    let mid = st3
        .mission_add("hydrate-obj", &json!([r3s]), "human")
        .expect("m");
    st3.mission_configure(
        mid,
        Some(&gate.display().to_string()),
        "gate",
        None,
        Some(&json!({"backlog":backlog.display().to_string(),"resident":"rsi","workers":4})),
        &[],
    )
    .expect("cfg");
    std::fs::write(
        seed3.join("crates/demo/src/b.rs"),
        "pub fn b() -> i32 { 2 }\n",
    )
    .expect("w2");
    test_git(&["-C", &s3s, "add", "-A"]).expect("a2");
    test_git(&["-C", &s3s, "commit", "-q", "-m", "v2"]).expect("c2");
    let oc2 = test_git(&["-C", &s3s, "rev-parse", "HEAD"]).expect("h2");
    test_git(&["-C", &s3s, "push", "-q", &r3s, "HEAD:refs/heads/main"]).expect("push");
    assert!(
        crate::objectives::resolve_objective_base(&st3, None, &r3s)
            .expect_err("fc")
            .contains("has no D6 snapshot")
    );
    let snap_m = || {
        serde_json::from_value::<Vec<crate::objectives::TestMission>>(
            st3.gated_missions().expect("g"),
        )
        .expect("j")
        .into_iter()
        .find(|m| m.id == mid)
        .expect("m")
    };
    verify_objective_assign_hydration(&st3, &ws3, &backlog, &snap_m(), &oc2);
}

fn verify_objective_assign_hydration(
    st3: &spawn_postgres::PostgresStore,
    ws3: &Path,
    backlog: &Path,
    mission: &crate::objectives::TestMission,
    oc2: &str,
) {
    std::fs::write(
        backlog.join("001.json"),
        serde_json::to_vec(&json!({"id":1,"title":"D1","prompt":"P1","feature":"cap-defined"}))
            .expect("j"),
    )
    .expect("w");
    let t1 = crate::objectives::assign_next(st3, Some(ws3), mission, &BTreeSet::new()).expect("a1");
    let h1 = st3.task_contract_held(t1[0]).expect("h").expect("h");
    assert_eq!(
        (
            h1.contract.base.commit.as_str(),
            h1.contract.base.snapshot.to_string().as_str()
        ),
        (
            oc2,
            st3.get_snapshot_by_oid(oc2)
                .expect("q")
                .expect("s")
                .id
                .as_str()
        )
    );
    std::fs::write(
        backlog.join("002.json"),
        serde_json::to_vec(&json!({"id":2,"title":"D2","prompt":"P2","feature":"cap-sibling"}))
            .expect("j"),
    )
    .expect("w");
    let t2 = crate::objectives::assign_next(st3, Some(ws3), mission, &BTreeSet::new()).expect("a2");
    assert_eq!(
        st3.task_contract_held(t2[0])
            .expect("h")
            .expect("h")
            .contract
            .base,
        h1.contract.base
    );
}

#[test]
fn context_show_writeback_is_best_effort_on_unwritable_cas() {
    let sc = Scratch::new("find_best_effort");
    let cas = sc.store();
    let dec = DecisionRecord::decode(DECISION).expect("dec");
    let ddig = dec.digest().expect("dd");
    let tmp = sc.0.join("cas/tmp");
    std::fs::remove_dir(&tmp).expect("rm tmp dir");
    std::fs::write(&tmp, b"full").expect("sabotage tmp");
    let (bytes, found) = find(&ddig, Some(&cas), || {
        Ok(Some(ContextRecord::Decision(dec.clone())))
    })
    .expect("verified bytes still returned");
    assert_eq!(bytes, DECISION);
    assert_eq!(
        found,
        Found::Log {
            written_back: false
        }
    );
}

#[test]
fn task_contract_repin_pins_bundle_fact_and_decision_digests() {
    let sc = Scratch::new("repin-bundle-refs");
    let cas = sc.store();
    let fact = cas.put_bytes(b"pinned fact bytes").expect("fact");
    let decision = cas.put_bytes(b"pinned decision bytes").expect("decision");
    let bundle = spawn_core::coord::ContextBundle {
        mission: 7,
        through_event: 1,
        goal: Sha256::of(b"goal"),
        invariants: BTreeSet::new(),
        facts: BTreeSet::from([fact]),
        decisions: BTreeSet::from([decision]),
        siblings: BTreeSet::new(),
    };
    let bundle_digest = cas.put(&bundle).expect("bundle");
    let mut contract = TaskContract::decode(CONTRACT).expect("contract");
    contract.task = 77;
    contract.revision = 1;
    contract.context.bundle = bundle_digest;
    super::repin_held_contract(&cas, 77, &contract).expect("repin");
    let pinned = cas.pinned(77).expect("pins");
    for digest in [
        contract.digest().expect("contract digest"),
        bundle_digest,
        fact,
        decision,
    ] {
        assert!(pinned.contains(&digest_of(&digest)), "{digest} not pinned");
    }
}

#[test]
fn preflight_rejects_git_base_injection_and_fails_closed_on_bad_paths() {
    use super::preflight::{discover_changed_paths, parse_args, parse_porcelain_z};
    use std::os::unix::ffi::OsStringExt;

    let injection = vec![
        "--git-base".to_string(),
        "-evil".to_string(),
        "--repo-root".to_string(),
        ".".to_string(),
    ];
    assert!(parse_args(&injection).is_err());
    assert!(discover_changed_paths(Path::new("."), Some("-evil")).is_err());
    assert!(parse_porcelain_z(b"short\0").is_err());
    let non_utf8 = parse_porcelain_z(b"?? bad\xff\0").expect_err("non utf8");
    assert!(non_utf8.contains("UTF-8"), "{non_utf8}");
    assert_eq!(parse_porcelain_z(b"?? ok.rs\0").expect("ok"), vec!["ok.rs"]);

    let non_utf8_repo = Scratch::new("preflight-non-utf8");
    let repo = non_utf8_repo.0.join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    crate::sources::test_git(&["init", "-q", repo.to_str().expect("path")]).expect("init");
    std::fs::write(
        repo.join(std::ffi::OsString::from_vec(b"bad\xff".to_vec())),
        b"x",
    )
    .expect("write");
    let err = discover_changed_paths(&repo, None).expect_err("non-utf8 status fails closed");
    assert!(err.contains("UTF-8"), "{err}");

    let invalid_repo = Scratch::new("preflight-invalid-path");
    let repo = invalid_repo.0.join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    crate::sources::test_git(&["init", "-q", repo.to_str().expect("path")]).expect("init");
    std::fs::write(repo.join("bad\nname"), b"x").expect("write");
    let err = discover_changed_paths(&repo, None).expect_err("invalid RepoPath fails closed");
    assert!(err.contains("changed path"), "{err}");
}
