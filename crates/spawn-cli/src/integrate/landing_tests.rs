#![cfg(test)]

use super::{change_trailers, foreign, main_holds, with_change_trailers};
use crate::sources::test_git as git;
use spawn_cas::{Digest, GitOid};
use spawn_host::{
    D6RefKind, D6StoreError, InMemoryRefLedger, LedgerRef, LedgerSnapshot, RefLedger,
};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Decision D1: a landing whose branch brings in a checkpoint ends with
/// one `Spawn-Change` line, its task's `edit` Change in the domain of
/// the source the mirror was cloned from, after the integrator's other
/// trailers, which still read as before. A branch with no checkpoint, a
/// message with no `Spawn-Task` or a mirror with no origin adds none.
#[test]
fn a_landing_ends_with_the_spawn_change_of_its_tasks_checkpoints() {
    let base = std::env::temp_dir().join(format!("spawn-change-trailer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("file"), "m0\n").expect("write");
    super::super::tests::commit_in(&seed_path, "m0");
    let main = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("main");
    std::fs::write(seed.join("file"), "w\n").expect("write");
    super::super::tests::commit_in(&seed_path, "work");
    let plain = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("plain");
    std::fs::write(seed.join("file"), "c\n").expect("write");
    super::super::tests::commit_in(&seed_path, "spawn checkpoint exec_1");
    let checkpoint = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("checkpoint");
    let source = base.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_path, &source]).expect("source");
    let mirror = base.join("mirror.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", "--", &source, &mirror]).expect("mirror");

    let message = "Title (task 7)\n\nThe task's report is empty.\n\nSpawn-Task: 7\nSpawn-Head: h\n";
    let changes = change_trailers(&mirror, &main, &checkpoint, message);
    assert_eq!(changes, vec![crate::provenance::source_change(&source, 7)]);
    let full = with_change_trailers(message, &changes);
    assert_eq!(
        full,
        format!(
            "Title (task 7)\n\nThe task's report is empty.\n\nSpawn-Task: 7\nSpawn-Head: \
             h\nSpawn-Change: {}\n",
            changes[0]
        )
    );
    assert_eq!(crate::provenance::index::trailers(&full).task, Some(7));
    assert_eq!(crate::provenance::spawn_changes(&full), changes);
    assert_eq!(with_change_trailers(message, &[]), message);

    assert!(
        change_trailers(&mirror, &main, &plain, message).is_empty(),
        "no checkpoint"
    );
    assert!(
        change_trailers(&mirror, &main, &checkpoint, "Title\n\nno trailers\n").is_empty(),
        "no Spawn-Task"
    );
    let unnamed = format!("{seed_path}/.git");
    assert!(
        change_trailers(&unnamed, &main, &checkpoint, message).is_empty(),
        "no origin"
    );
    let _ = std::fs::remove_dir_all(&base);
}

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

/// [`InMemoryRefLedger`] counting the snapshot reads a walk makes.
struct CountingReads {
    inner: InMemoryRefLedger,
    reads: AtomicUsize,
}

impl RefLedger for CountingReads {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        self.inner
            .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.get_snapshot(id)
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.inner.get_snapshot_by_oid(git_oid)
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        self.inner
            .cas_ref(project, name, kind, expected, new_snapshot, reason)
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        self.inner
            .land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.inner.list_refs(project)
    }
}

fn snap(n: u64) -> Digest {
    Digest::parse(&format!("sha256:{n:064x}")).expect("digest")
}

/// A landing asks whether D6 main already holds its candidate. A
/// candidate a few commits ahead of main is answered by walking back
/// from the candidate, never by reading main's whole history row by row
/// (2026-12-01: ~5,600 reads over the remote database at every landing);
/// a candidate main holds, main itself and a candidate off a side branch
/// keep their answers.
#[test]
fn a_candidate_ahead_of_main_is_answered_without_reading_mains_history() {
    let ledger = CountingReads {
        inner: InMemoryRefLedger::new(),
        reads: AtomicUsize::new(0),
    };
    let tree = snap(u64::MAX);
    for n in 1..=2_000_u64 {
        let parents = if n == 1 {
            Vec::new()
        } else {
            vec![snap(n - 1)]
        };
        let oid = GitOid::parse_hex(&format!("{n:040x}")).expect("oid");
        ledger
            .record_snapshot(&snap(n), &oid, &tree, &parents, "p", 0)
            .expect("record");
    }
    let side_oid = GitOid::parse_hex(&format!("{:040x}", 9_999_u64)).expect("oid");
    ledger
        .record_snapshot(&snap(9_999), &side_oid, &tree, &[snap(100)], "p", 0)
        .expect("record side");
    let main = snap(1_990);

    ledger.reads.store(0, Ordering::Relaxed);
    assert!(!main_holds(&ledger, &snap(1_995), &main).expect("ahead"));
    let reads = ledger.reads.load(Ordering::Relaxed);
    assert!(reads <= 10, "a candidate 5 commits ahead read {reads} rows");

    assert!(main_holds(&ledger, &snap(1_000), &main).expect("held"));
    assert!(main_holds(&ledger, &main, &main).expect("main itself"));
    assert!(!main_holds(&ledger, &snap(9_999), &main).expect("side branch"));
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

#[derive(Debug)]
struct ScratchCleanup(std::path::PathBuf);

impl Drop for ScratchCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn d6_put_file(
    cas: &spawn_host::CasMerkleStore,
    path: &str,
    text: &str,
) -> spawn_cas::TreeMutation {
    let (digest, size) = cas.put_bytes_blob(text.as_bytes()).expect("put blob");
    spawn_cas::TreeMutation::Upsert {
        path: path
            .split('/')
            .map(|part| part.as_bytes().to_vec())
            .collect(),
        kind: spawn_cas::TreeEntryKind::File,
        id: digest.as_bytes(),
        size,
    }
}

fn d6_record_commit(
    cas: &spawn_host::CasMerkleStore,
    ledger: &dyn RefLedger,
    project: &str,
    tree: &Digest,
    parents: &[LedgerSnapshot],
    message: &str,
) -> LedgerSnapshot {
    let parent_digests: Vec<Digest> = parents.iter().map(|snap| snap.id.clone()).collect();
    let parent_commits: Vec<GitOid> = parents.iter().map(|snap| snap.git_oid).collect();
    let body = spawn_host::format_commit_body("w <w@w> 1000 +0000", "w <w@w> 1000 +0000", message);
    let snapshot = spawn_cas::Snapshot {
        tree: tree.clone(),
        parents: parent_digests.clone(),
        commit_body: body,
    };
    let snap_id = cas
        .cas()
        .put_merkle_snapshot(&snapshot)
        .expect("put snapshot");
    let git_oid = cas
        .project_snapshot_oid(&snapshot, &parent_commits)
        .expect("project snapshot oid");
    ledger
        .record_snapshot(
            &snap_id,
            &git_oid,
            tree,
            &parent_digests,
            project,
            1_000_000,
        )
        .expect("record snapshot");
    ledger
        .get_snapshot(&snap_id)
        .expect("get snapshot")
        .expect("snapshot present")
}

fn d6_merkle_paths(
    cas: &spawn_host::CasMerkleStore,
    base_tree: &Digest,
    result_tree: &Digest,
) -> std::collections::BTreeSet<String> {
    crate::coord_store::keys::compute_d6_merkle_changes(
        cas,
        &base_tree.to_string(),
        &result_tree.to_string(),
    )
    .expect("compute merkle")
    .into_iter()
    .map(|change| change.path().as_str().to_string())
    .collect()
}

fn d6_land_snapshot(
    d6: &spawn_host::d6_workspace::D6Workspace<spawn_host::DynRefLedger>,
    ledger: &dyn RefLedger,
    main_oid: &str,
    branch_oid: &str,
    message: &str,
) -> LedgerSnapshot {
    let oid = super::super::Judge::d6_landing_candidate(d6, main_oid, branch_oid, message)
        .expect("d6 landing candidate")
        .expect("expected clean merge");
    ledger
        .get_snapshot_by_oid(&GitOid::parse_hex(&oid).expect("candidate hex"))
        .expect("lookup candidate")
        .expect("candidate recorded")
}

#[allow(clippy::too_many_lines)]
#[test]
fn d6_landing_candidate_strips_handoff_preserves_siblings_and_lands_parallel_children() {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use spawn_cas::empty_tree_digest;
    use spawn_host::{
        CasMerkleStore, LocalWorkspaceStore, PublishRequest, WorkspaceBackend, claim_root,
    };

    let base_dir = std::env::temp_dir().join(format!(
        "spawn-d6-strip-handoff-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&base_dir);
    let _cleanup = ScratchCleanup(base_dir.clone());
    let root = base_dir.join("d6-root");
    claim_root(&root, WorkspaceBackend::D6).expect("claim d6");

    let cas = Arc::new(CasMerkleStore::open(root.join(".d6/cas")).expect("cas"));
    let ledger = Arc::new(InMemoryRefLedger::new());
    let opts = spawn_host::workspace::D6StoreOptions::new(
        Arc::clone(&cas),
        ledger,
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    );
    let local = LocalWorkspaceStore::d6("d6-strip-proj", &root, opts);
    let d6 = local.d6_workspace();
    let d6_ledger = d6.ledger();

    let main0_tree = cas
        .apply_mutations(
            &empty_tree_digest(),
            &[
                d6_put_file(&cas, "docs/api.md", "api v0\n"),
                d6_put_file(&cas, "docs/architecture.md", "arch v0\n"),
            ],
        )
        .expect("main0 tree");
    let body0 =
        spawn_host::format_commit_body("m <m@m> 1000 +0000", "m <m@m> 1000 +0000", "main0\n");
    let main0_pub = cas
        .publish_snapshot(
            d6_ledger.as_ref().as_ref(),
            &PublishRequest {
                project: "d6-strip-proj",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: None,
                tree: &main0_tree,
                parents: &[],
                commit_body: &body0,
                created_at_ms: 1_000_000,
                reason: "test:main0",
                landing_task_id: None,
            },
        )
        .expect("publish main0");
    let main0_snap = d6_ledger
        .get_snapshot(&main0_pub.snapshot)
        .expect("get main0")
        .expect("main0 present");
    let main0_oid = main0_pub.git_oid.to_hex();

    // Two parallel children forked from main0, both writing `.spawn/handoff.json`.
    let child1_tree = cas
        .apply_mutations(
            &main0_tree,
            &[
                d6_put_file(&cas, "docs/api.md", "api v1\n"),
                d6_put_file(
                    &cas,
                    spawn_core::coord::handoff::HANDOFF_PATH,
                    "{\"task\":1}\n",
                ),
            ],
        )
        .expect("child1 tree");
    let child1_snap = d6_record_commit(
        &cas,
        d6_ledger.as_ref().as_ref(),
        "d6-strip-proj",
        &child1_tree,
        std::slice::from_ref(&main0_snap),
        "child 1\n",
    );

    let child2_tree = cas
        .apply_mutations(
            &main0_tree,
            &[
                d6_put_file(&cas, "docs/architecture.md", "arch v1\n"),
                d6_put_file(
                    &cas,
                    spawn_core::coord::handoff::HANDOFF_PATH,
                    "{\"task\":2}\n",
                ),
            ],
        )
        .expect("child2 tree");
    let child2_snap = d6_record_commit(
        &cas,
        d6_ledger.as_ref().as_ref(),
        "d6-strip-proj",
        &child2_tree,
        std::slice::from_ref(&main0_snap),
        "child 2\n",
    );

    let c1_snap = d6_land_snapshot(
        d6,
        d6_ledger.as_ref().as_ref(),
        &main0_oid,
        &child1_snap.git_oid.to_hex(),
        "Land child 1\n\nSpawn-Task: 1\n",
    );
    let c1_root = cas.read_tree_cached(&c1_snap.tree).expect("read c1 root");
    assert!(
        !c1_root.entries.iter().any(|entry| entry.name == b".spawn"),
        "empty .spawn directory must be removed after stripping handoff.json"
    );
    assert_eq!(
        d6_merkle_paths(&cas, &main0_tree, &c1_snap.tree),
        BTreeSet::from(["docs/api.md".to_string()])
    );

    let c1_oid = c1_snap.git_oid.to_hex();
    let c2_snap = d6_land_snapshot(
        d6,
        d6_ledger.as_ref().as_ref(),
        &c1_oid,
        &child2_snap.git_oid.to_hex(),
        "Land child 2\n\nSpawn-Task: 2\n",
    );
    let c2_root = cas.read_tree_cached(&c2_snap.tree).expect("read c2 root");
    assert!(
        !c2_root.entries.iter().any(|entry| entry.name == b".spawn"),
        "empty .spawn directory must stay absent after child2 lands"
    );
    assert_eq!(
        d6_merkle_paths(&cas, &c1_snap.tree, &c2_snap.tree),
        BTreeSet::from(["docs/architecture.md".to_string()])
    );

    // Sibling `.spawn/other.txt` is preserved when `.spawn/handoff.json` is stripped.
    let child3_tree = cas
        .apply_mutations(
            &c2_snap.tree,
            &[
                d6_put_file(&cas, ".spawn/other.txt", "keep me\n"),
                d6_put_file(
                    &cas,
                    spawn_core::coord::handoff::HANDOFF_PATH,
                    "{\"task\":3}\n",
                ),
            ],
        )
        .expect("child3 tree");
    let child3_snap = d6_record_commit(
        &cas,
        d6_ledger.as_ref().as_ref(),
        "d6-strip-proj",
        &child3_tree,
        std::slice::from_ref(&c2_snap),
        "child 3\n",
    );
    let c2_oid = c2_snap.git_oid.to_hex();
    let c3_snap = d6_land_snapshot(
        d6,
        d6_ledger.as_ref().as_ref(),
        &c2_oid,
        &child3_snap.git_oid.to_hex(),
        "Land child 3\n\nSpawn-Task: 3\n",
    );
    assert_eq!(
        d6_merkle_paths(&cas, &c2_snap.tree, &c3_snap.tree),
        BTreeSet::from([".spawn/other.txt".to_string()])
    );

    // If main already held `.spawn/handoff.json`, stripping restores main's entry verbatim.
    let seeded_main = cas
        .apply_mutations(
            &main0_tree,
            &[d6_put_file(
                &cas,
                spawn_core::coord::handoff::HANDOFF_PATH,
                "main-handoff\n",
            )],
        )
        .expect("seeded main");
    let mutated_cand = cas
        .apply_mutations(
            &seeded_main,
            &[d6_put_file(
                &cas,
                spawn_core::coord::handoff::HANDOFF_PATH,
                "worker-handoff\n",
            )],
        )
        .expect("mutated cand");
    let restored =
        super::strip_handoff_from_d6_tree(&cas, &seeded_main, &mutated_cand).expect("restore");
    assert_eq!(restored, seeded_main);
}

#[test]
fn git_landing_candidate_strips_handoff_and_preserves_siblings_in_bare_mirror() {
    let base_dir = std::env::temp_dir().join(format!(
        "spawn-git-strip-handoff-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&base_dir);
    let _cleanup = ScratchCleanup(base_dir.clone());

    let seed = base_dir.join("seed");
    std::fs::create_dir_all(&seed).expect("seed");
    let seed_str = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_str]).expect("init");
    std::fs::create_dir_all(seed.join("docs")).expect("docs");
    std::fs::write(seed.join("docs/api.md"), "api v0\n").expect("api");
    std::fs::write(seed.join("docs/architecture.md"), "arch v0\n").expect("arch");
    super::super::tests::commit_in(&seed_str, "m0");
    let main0 = git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("main0");

    let source = base_dir.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_str, &source]).expect("bare source");

    // Child 1 and Child 2 fork from main0, each committing `.spawn/handoff.json`.
    git(&["-C", &seed_str, "checkout", "-q", "-b", "child1", &main0]).expect("b1");
    std::fs::write(seed.join("docs/api.md"), "api v1\n").expect("api v1");
    std::fs::create_dir_all(seed.join(".spawn")).expect(".spawn");
    std::fs::write(
        seed.join(spawn_core::coord::handoff::HANDOFF_PATH),
        "{\"task\":1}\n",
    )
    .expect("h1");
    super::super::tests::commit_in(&seed_str, "child 1");
    let child1 = git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("child1");
    git(&[
        "-C",
        &seed_str,
        "push",
        "-q",
        &source,
        "HEAD:refs/heads/spawn/c1",
    ])
    .expect("push c1");

    git(&["-C", &seed_str, "checkout", "-q", "-b", "child2", &main0]).expect("b2");
    std::fs::write(seed.join("docs/architecture.md"), "arch v1\n").expect("arch v1");
    std::fs::create_dir_all(seed.join(".spawn")).expect(".spawn");
    std::fs::write(
        seed.join(spawn_core::coord::handoff::HANDOFF_PATH),
        "{\"task\":2}\n",
    )
    .expect("h2");
    super::super::tests::commit_in(&seed_str, "child 2");
    let child2 = git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("child2");
    git(&[
        "-C",
        &seed_str,
        "push",
        "-q",
        &source,
        "HEAD:refs/heads/spawn/c2",
    ])
    .expect("push c2");

    let mirror = base_dir.join("mirror.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", "--", &source, &mirror]).expect("bare mirror");
    git(&[
        "--git-dir",
        &mirror,
        "fetch",
        "-q",
        &source,
        "refs/heads/spawn/*:refs/heads/spawn/*",
    ])
    .expect("fetch spawn branches");

    let c1 = super::landing_candidate(&mirror, &main0, &child1, "Land child 1\n\nSpawn-Task: 1\n")
        .expect("land c1")
        .expect("clean c1");
    assert_eq!(
        git(&["--git-dir", &mirror, "ls-tree", "-r", "--name-only", &c1]).expect("c1 tree"),
        "docs/api.md\ndocs/architecture.md"
    );

    let c2 = super::landing_candidate(&mirror, &c1, &child2, "Land child 2\n\nSpawn-Task: 2\n")
        .expect("land c2")
        .expect("parallel child2 must merge cleanly after handoff stripping");
    assert_eq!(
        git(&["--git-dir", &mirror, "ls-tree", "-r", "--name-only", &c2]).expect("c2 tree"),
        "docs/api.md\ndocs/architecture.md"
    );

    // Sibling `.spawn/other.txt` is preserved when `.spawn/handoff.json` is stripped.
    git(&["-C", &seed_str, "checkout", "-q", "-b", "child3", &main0]).expect("b3");
    std::fs::create_dir_all(seed.join(".spawn")).expect(".spawn");
    std::fs::write(seed.join(".spawn/other.txt"), "keep me\n").expect("other");
    std::fs::write(
        seed.join(spawn_core::coord::handoff::HANDOFF_PATH),
        "{\"task\":3}\n",
    )
    .expect("h3");
    super::super::tests::commit_in(&seed_str, "child 3");
    let child3 = git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("child3");
    git(&[
        "--git-dir",
        &mirror,
        "fetch",
        "-q",
        &seed_str,
        "refs/heads/child3:refs/heads/spawn/c3",
    ])
    .expect("fetch c3");
    let c3 = super::landing_candidate(&mirror, &c2, &child3, "Land child 3\n\nSpawn-Task: 3\n")
        .expect("land c3")
        .expect("clean c3");
    assert_eq!(
        git(&["--git-dir", &mirror, "ls-tree", "-r", "--name-only", &c3]).expect("c3 tree"),
        ".spawn/other.txt\ndocs/api.md\ndocs/architecture.md"
    );

    // If main already held `.spawn/handoff.json`, stripping restores main's entry verbatim.
    git(&["-C", &seed_str, "checkout", "-q", "-b", "seeded", &main0]).expect("b4");
    std::fs::create_dir_all(seed.join(".spawn")).expect(".spawn");
    std::fs::write(
        seed.join(spawn_core::coord::handoff::HANDOFF_PATH),
        "main-handoff\n",
    )
    .expect("h main");
    super::super::tests::commit_in(&seed_str, "seeded main");
    let seeded_main = git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("seeded_main");
    std::fs::write(
        seed.join(spawn_core::coord::handoff::HANDOFF_PATH),
        "worker-handoff\n",
    )
    .expect("h worker");
    super::super::tests::commit_in(&seed_str, "worker commit");
    let worker_commit = git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("worker_commit");
    git(&[
        "--git-dir",
        &mirror,
        "fetch",
        "-q",
        &seed_str,
        "refs/heads/seeded:refs/heads/spawn/seeded",
    ])
    .expect("fetch seeded");
    let c4 = super::landing_candidate(
        &mirror,
        &seeded_main,
        &worker_commit,
        "Land seeded\n\nSpawn-Task: 4\n",
    )
    .expect("land c4")
    .expect("clean c4");
    assert_eq!(
        git(&[
            "--git-dir",
            &mirror,
            "show",
            &format!("{c4}:{}", spawn_core::coord::handoff::HANDOFF_PATH)
        ])
        .expect("show handoff"),
        "main-handoff"
    );
}
