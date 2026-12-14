#![cfg(test)]

use super::foreign;

use crate::sources::test_git as git;

/// Objective 173: a landing's candidate descends from its base (a merge
/// whose first parent is the base); one off the base's line, as a
/// candidate merged on the history before a rewrite is off its base's
/// new commit, is named why, and so is a base neither the mirror nor the
/// source holds.
#[test]
fn a_landing_candidate_that_does_not_descend_from_its_base_is_named_why() {
    let base = std::env::temp_dir().join(format!("spawn-foreign-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("file"), "m0\n").expect("write");
    super::super::tests::commit_in(&seed_path, "m0");
    let m0 = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("m0");
    std::fs::write(seed.join("file"), "m1\n").expect("write");
    super::super::tests::commit_in(&seed_path, "m1");
    let m1 = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("m1");
    let source = base.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_path, &source]).expect("source");
    let mirror = base.join("mirror.git");
    let mirror_path = mirror.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &source, &mirror_path]).expect("mirror");
    // The candidate: a merge on m0 in the mirror, off m1's line.
    let tree = git(&[
        "--git-dir",
        &mirror_path,
        "rev-parse",
        &format!("{m0}^{{tree}}"),
    ])
    .expect("tree");
    let off = git(&[
        "--git-dir",
        &mirror_path,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit-tree",
        &tree,
        "-p",
        &m0,
        "-m",
        "merged on m0",
    ])
    .expect("candidate");

    assert_eq!(
        foreign(&mirror, &source, &m0, &m1),
        Ok(None),
        "m1 descends from m0"
    );
    assert_eq!(foreign(&mirror, &source, &m0, &off), Ok(None));
    assert_eq!(
        foreign(&mirror, &source, &m1, &off),
        Ok(Some(format!(
            "the candidate {off} does not descend from its base {m1}"
        )))
    );
    let unknown = "f".repeat(40);
    assert_eq!(
        foreign(&mirror, &source, &unknown, &off),
        Ok(Some(format!(
            "the base {unknown} is an unknown commit (in neither the commit map nor the \
             source)"
        )))
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[allow(clippy::too_many_lines)]
#[test]
fn contracted_land_enforces_verify_chain_before_advancing_main() {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use spawn_core::coord::{
        Acceptance, AttestationKind, AttestationStatement, BaseRef, Canonical, ContextRef,
        FileLockLease, HandoffPacket, Invariant, LeaseMode, LeasePath, MerkleFileChange, NonEmpty,
        Outcome, RepoPath, ResultMerge, Sha256, TaskContract, Text, TrustPolicy,
        attestation_statement_bytes, merkle_changes_digest,
    };
    use spawn_core::id::CommitId;
    use spawn_core::mission::TaskState;
    use spawn_postgres::PostgresStore;

    struct LandingGuard(std::path::PathBuf);
    impl Drop for LandingGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let schema = spawn_postgres::testing::TestSchema::new("landing_verify_chain");
    let store = Arc::new(
        PostgresStore::connect_in_schema_with_options(
            schema.url(),
            &schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("connect"),
    );

    let base_dir =
        std::env::temp_dir().join(format!("spawn-landing-verify-chain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).expect("base_dir");
    let _guard = LandingGuard(base_dir.clone());

    let seed = base_dir.join("seed");
    std::fs::create_dir_all(&seed).expect("seed");
    let seed_str = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_str]).expect("init");
    std::fs::write(seed.join("clippy.toml"), "msrv = \"1.95\"\n").expect("clippy");
    std::fs::write(seed.join("rustfmt.toml"), "edition = \"2024\"\n").expect("rustfmt");
    std::fs::write(seed.join("Cargo.lock"), "# lock\n").expect("lock");
    std::fs::write(seed.join("outside.rs"), "pub fn init() {}\n").expect("outside");
    super::super::tests::commit_in(&seed_str, "base");
    let base_sha = git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("base sha");

    let source_dir = base_dir.join("source.git");
    let source = source_dir.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_str, &source]).expect("bare source");

    let root = base_dir.join("root");
    std::fs::create_dir_all(root.join(".d6/cas")).expect("cas dir");
    spawn_cas::Store::open(root.join(".d6/cas")).expect("open cas");
    let mirror = root.join("mirror.git");
    let mirror_str = mirror.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", "--", &source, &mirror_str]).expect("mirror");

    let ws =
        crate::sources::open_workspace_store_readonly(&mirror, &root, &store).expect("workspace");
    let d6 = ws.d6_workspace();
    spawn_host::GitBorderAdapter::new()
        .import_bare_repo(
            d6.store(),
            d6.ledger().as_ref(),
            d6.project_name(),
            &mirror,
            "seed",
        )
        .expect("import base");
    let d6_project = d6.project_name().to_string();

    let mission = store
        .mission_add(
            "contracted-landing-gate",
            &serde_json::json!([source]),
            "human",
        )
        .expect("mission_add");
    let scenarios = base_dir.join("scenarios");
    std::fs::create_dir_all(&scenarios).expect("scenarios");
    store
        .mission_configure(
            mission,
            Some(&scenarios.to_string_lossy()),
            "gate",
            None,
            None,
            &[],
        )
        .expect("configure");

    let gate_seed = [41u8; 32];
    let verifier = "gate-landing-test";
    let verifier_digest = Sha256::of(b"gate-script-v1");
    let mut trust = TrustPolicy::default();
    trust.insert_gate_key(
        verifier,
        crate::coord_cli::test_ed25519_public_key(&gate_seed),
    );
    trust.insert_gate_verifier_digest(verifier, verifier_digest);

    let cas = crate::coord_store::cas::ContextCas::open(&root.join(".d6/cas")).expect("ctx cas");
    let cas_merkle = d6.store();

    let prepare_task =
        |agent: &str, leased_file: &str, edited_file: &str, content: &str, tamper_sig: bool| {
            let work = base_dir.join(format!("work-{agent}"));
            let work_str = work.to_string_lossy().to_string();
            git(&["clone", "-q", &source, &work_str]).expect("clone");
            std::fs::write(work.join(edited_file), content).expect("write");
            super::super::tests::commit_in(&work_str, &format!("edit {edited_file}"));
            let cand_sha = git(&["-C", &work_str, "rev-parse", "HEAD"]).expect("cand sha");
            git(&[
                "-C",
                &work_str,
                "push",
                "-q",
                "origin",
                &format!("HEAD:refs/heads/spawn/{agent}"),
            ])
            .expect("push branch");
            git(&[
                "--git-dir",
                &mirror_str,
                "fetch",
                "-q",
                &source,
                &format!("refs/heads/spawn/{agent}:refs/heads/spawn/{agent}"),
            ])
            .expect("fetch to mirror");
            spawn_host::GitBorderAdapter::new()
                .import_bare_repo(
                    d6.store(),
                    d6.ledger().as_ref(),
                    &d6_project,
                    &mirror,
                    "candidate",
                )
                .expect("import candidate");

            let base_snap = store
                .get_snapshot_by_oid(&base_sha)
                .expect("q")
                .expect("base snap");
            let cand_snap = store
                .get_snapshot_by_oid(&cand_sha)
                .expect("q")
                .expect("cand snap");
            let base_snap_sha: Sha256 = base_snap.id.parse().expect("base sha256");
            let cand_snap_sha: Sha256 = cand_snap.id.parse().expect("cand sha256");

            let leased_path = RepoPath::new(leased_file).expect("leased path");
            let brief = format!("task for {agent}");
            let assignment =
                spawn_postgres::Assignment::new(mission, "ephemeral", agent, &brief, "default");
            let contracted = store
                .task_assign_contracted(&assignment, |task_id| {
                    Ok(TaskContract {
                        task: task_id,
                        revision: 1,
                        mission,
                        source: Text::new(&source).expect("source"),
                        base: BaseRef {
                            commit: CommitId::new(&base_sha).expect("base commit"),
                            snapshot: base_snap_sha,
                        },
                        goal: Text::new(format!("Update {leased_file} ({agent})")).expect("goal"),
                        non_goals: Vec::new(),
                        leases: BTreeSet::from([FileLockLease {
                            path: LeasePath::File(leased_path.clone()),
                            mode: LeaseMode::Exclusive,
                        }]),
                        invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
                        acceptance: NonEmpty::new(vec![Acceptance::Check {
                            name: Text::new("clippy").expect("check"),
                        }])
                        .expect("acceptance"),
                        context: ContextRef {
                            bundle: cas.put_bytes(b"bundle").expect("put bundle"),
                            through_event: 1,
                        },
                        split_from: None,
                    })
                })
                .expect("assign contracted");
            let task_id = contracted.task;
            let contract_digest = contracted.contract.digest().expect("contract digest");
            store.task_delivered(task_id, 1).expect("delivered");

            let handoff = HandoffPacket {
                task: task_id,
                contract: contract_digest,
                commit: CommitId::new(&cand_sha).expect("cand commit"),
                outcome: Outcome::Done {},
                summary: Text::new("sealed edit").expect("summary"),
                facts: Vec::new(),
                artifacts: Vec::new(),
                touched: BTreeSet::from([RepoPath::new(edited_file).expect("touched path")]),
                open: Vec::new(),
            };
            let handoff_digest = handoff.digest().expect("handoff digest");
            assert!(store.task_reported_handoff(&handoff).expect("handoff"));
            let producer = store
                .task_chain_evidences(&[task_id])
                .expect("chain ev")
                .into_iter()
                .next()
                .flatten()
                .expect("evidence")
                .producer;

            let merkle: Vec<MerkleFileChange> =
                crate::coord_store::keys::compute_d6_merkle_changes(
                    cas_merkle,
                    &base_snap.tree,
                    &cand_snap.tree,
                )
                .expect("merkle");
            let pre_sig = serde_json::json!({
                "type": "task.gated",
                "id": task_id,
                "verdict": "accepted",
                "revision": 0,
                "base": base_sha,
                "candidate": cand_sha,
                "handoff_commit": cand_sha,
                "handoff_digest": handoff_digest.to_string(),
                "project": d6_project,
                "verifier": verifier,
                "verifier_digest": verifier_digest.to_string(),
                "log": "ok",
            });
            let ev_digest =
                spawn_postgres::evidence_record_digest("task.gated", &pre_sig).expect("ev digest");
            let sig = if tamper_sig {
                "S".repeat(86)
            } else {
                let stmt = AttestationStatement {
                    contract: contract_digest,
                    handoff: handoff_digest,
                    producer: Text::new(&producer).expect("producer"),
                    result: BaseRef {
                        commit: CommitId::new(&cand_sha).expect("cand commit"),
                        snapshot: cand_snap_sha,
                    },
                    result_merge: ResultMerge::Direct {},
                    acceptance: contracted.contract.acceptance.clone(),
                    merkle_changes_digest: merkle_changes_digest(&merkle),
                    signer: Text::new(verifier).expect("signer"),
                    kind: AttestationKind::Gate {
                        verifier_digest,
                        evidence_digest: ev_digest,
                    },
                };
                crate::coord_cli::test_ed25519_sign_b64u(
                    &gate_seed,
                    &attestation_statement_bytes(&stmt).expect("stmt bytes"),
                )
            };
            let mut gated = pre_sig;
            gated["attestation_signature"] = serde_json::json!(sig);
            store.integrator_record(&gated).expect("gate accepted");

            let task = super::Task {
                id: task_id,
                agent_id: producer,
                session_id: format!("session-{task_id}"),
                state: TaskState::Landing,
                base: Some(base_sha.clone()),
                candidate: Some(cand_sha.clone()),
                scenario: None,
                delivered_at_ms: Some(1),
                objective: None,
                revisions: 0,
                brief: format!("task {agent}"),
                report: Some("sealed edit".to_string()),
                updated_at_ms: 2,
                held_by: None,
                continues: None,
                gate_load_sensitive_pushed: None,
                gate_load_sensitive_scenarios: None,
                gate_parked_pushed: None,
                unsealed: false,
            };
            (cand_sha, task)
        };

    // 1. Tampered signature: land() refuses BEFORE moving source refs/heads/main.
    let (_, bad_sig_task) = prepare_task(
        "w-badsig",
        "rustfmt.toml",
        "rustfmt.toml",
        "edition = \"2024\"\n# sig\n",
        true,
    );
    let bad_sig_err = crate::coord_cli::with_test_trust_policy(&trust, || {
        super::land(&store, &root, &mirror, &source, &bad_sig_task)
    })
    .expect_err("tampered signature must refuse landing");
    assert!(
        bad_sig_err.contains("invalid_attestation_signature"),
        "{bad_sig_err}"
    );
    assert_eq!(
        git(&["--git-dir", &source, "rev-parse", "refs/heads/main"]).expect("main"),
        base_sha
    );

    // 2. Out-of-lease tamper: land() refuses BEFORE moving source refs/heads/main.
    let (_, oob_task) = prepare_task(
        "w-oob",
        "Cargo.lock",
        "outside.rs",
        "pub fn tampered() {}\n",
        false,
    );
    let oob_err = crate::coord_cli::with_test_trust_policy(&trust, || {
        super::land(&store, &root, &mirror, &source, &oob_task)
    })
    .expect_err("out-of-lease tamper must refuse landing");
    assert!(oob_err.contains("touched_outside_scope"), "{oob_err}");
    assert!(
        !oob_err.contains("invalid_attestation_signature"),
        "{oob_err}"
    );
    assert_eq!(
        git(&["--git-dir", &source, "rev-parse", "refs/heads/main"]).expect("main"),
        base_sha
    );

    // 3. Happy path with valid Ed25519 signature + in-lease change advances main.
    let (good_cand, good_task) = prepare_task(
        "w-ok",
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# valid\n",
        false,
    );
    let landed = crate::coord_cli::with_test_trust_policy(&trust, || {
        super::land(&store, &root, &mirror, &source, &good_task)
    })
    .expect("verified contracted landing should succeed");
    assert_eq!(landed, super::Landing::Landed);
    assert_eq!(
        git(&["--git-dir", &source, "rev-parse", "refs/heads/main"]).expect("main"),
        good_cand
    );
    assert!(
        store
            .get_chain_bundle(good_task.id)
            .expect("query persisted chain bundle")
            .is_some(),
        "contracted landing must persist verified ChainBundle in coord_chain_bundles"
    );
}
