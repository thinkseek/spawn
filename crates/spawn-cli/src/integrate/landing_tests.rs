#![cfg(test)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use spawn_core::coord::{
    Acceptance, AttestationKind, AttestationStatement, BaseRef, Blocker, Canonical, ContextRef,
    FileLockLease, HandoffPacket, Invariant, LeaseMode, LeasePath, NonEmpty, Outcome, RepoPath,
    ResultMerge, Sha256, TaskContract, Text, TrustPolicy, attestation_statement_bytes,
    merkle_changes_digest,
};
use spawn_core::id::CommitId;
use spawn_core::mission::TaskState;
use spawn_postgres::PostgresStore;

use super::foreign;
use crate::sources::test_git as git;

use crate::test_scratch::TestScratch as TempDir;

#[test]
fn a_landing_candidate_that_does_not_descend_from_its_base_is_named_why() {
    let base = TempDir(std::env::temp_dir().join(format!("spawn-foreign-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&base.0);
    let seed = base.0.join("seed");
    std::fs::create_dir_all(&seed).expect("seed");
    let seed_s = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_s]).expect("init");
    std::fs::write(seed.join("file"), "m0\n").expect("write");
    super::super::tests::commit_in(&seed_s, "m0");
    let m0 = git(&["-C", &seed_s, "rev-parse", "HEAD"]).expect("m0");
    std::fs::write(seed.join("file"), "m1\n").expect("write");
    super::super::tests::commit_in(&seed_s, "m1");
    let m1 = git(&["-C", &seed_s, "rev-parse", "HEAD"]).expect("m1");
    let source = base.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_s, &source]).expect("source");
    let mirror = base.0.join("mirror.git");
    let mirror_s = mirror.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &source, &mirror_s]).expect("mirror");
    let tree = git(&[
        "--git-dir",
        &mirror_s,
        "rev-parse",
        &format!("{m0}^{{tree}}"),
    ])
    .expect("tree");
    let off = git(&[
        "--git-dir",
        &mirror_s,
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

    assert_eq!(foreign(&mirror, &source, &m0, &m1), Ok(None));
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
            "the base {unknown} is an unknown commit (in neither the commit map nor the source)"
        )))
    );
}

struct ContractedHarness {
    _schema: spawn_postgres::testing::TestSchema,
    dir: TempDir,
    store: Arc<PostgresStore>,
    root: PathBuf,
    source: String,
    mirror: PathBuf,
    base_sha: String,
    mission: i64,
    d6_project: String,
    trust: TrustPolicy,
}

const GATE_SEED: [u8; 32] = [41u8; 32];
const VERIFIER: &str = "gate-landing-test";

impl ContractedHarness {
    fn new() -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let schema = spawn_postgres::testing::TestSchema::new("landing_verify_chain");
        let store = Arc::new(schema.store());
        let base_dir = std::env::temp_dir().join(format!(
            "spawn-landing-verify-chain-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base_dir);
        let seed = base_dir.join("seed");
        std::fs::create_dir_all(&seed).expect("seed");
        let seed_s = seed.to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed_s]).expect("init");
        for (name, body) in [
            ("clippy.toml", "msrv = \"1.95\"\n"),
            ("rustfmt.toml", "edition = \"2024\"\n"),
            ("Cargo.lock", "# lock\n"),
            ("outside.rs", "pub fn init() {}\n"),
        ] {
            std::fs::write(seed.join(name), body).expect("write");
        }
        super::super::tests::commit_in(&seed_s, "base");
        let base_sha = git(&["-C", &seed_s, "rev-parse", "HEAD"]).expect("base sha");
        let source = base_dir.join("source.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed_s, &source]).expect("bare source");
        let root = base_dir.join("root");
        std::fs::create_dir_all(root.join(".d6/cas")).expect("cas dir");
        spawn_cas::Store::open(root.join(".d6/cas")).expect("open cas");
        let mirror = root.join("mirror.git");
        git(&[
            "clone",
            "-q",
            "--bare",
            "--",
            &source,
            &mirror.to_string_lossy(),
        ])
        .expect("mirror");
        let ws = crate::sources::open_workspace_store_readonly(&mirror, &root, &store)
            .expect("workspace");
        let d6 = ws.d6_workspace();
        super::Judge::import_bare_d6(d6, &mirror, "seed").expect("import base");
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
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key(
            VERIFIER,
            crate::coord_cli::test_ed25519_public_key(&GATE_SEED),
        );
        trust.insert_gate_verifier_digest(VERIFIER, Sha256::of(b"gate-script-v1"));
        Self {
            _schema: schema,
            dir: TempDir(base_dir),
            store,
            root,
            source,
            mirror,
            base_sha,
            mission,
            d6_project,
            trust,
        }
    }

    fn push_candidate(&self, agent: &str, edited_file: &str, content: &str) -> String {
        let work = self.dir.0.join(format!("work-{agent}"));
        let work_s = work.to_string_lossy().to_string();
        git(&["clone", "-q", &self.source, &work_s]).expect("clone");
        std::fs::write(work.join(edited_file), content).expect("write");
        super::super::tests::commit_in(&work_s, &format!("edit {edited_file}"));
        let cand_sha = git(&["-C", &work_s, "rev-parse", "HEAD"]).expect("cand sha");
        let branch = format!("refs/heads/spawn/{agent}");
        git(&[
            "-C",
            &work_s,
            "push",
            "-q",
            "origin",
            &format!("HEAD:{branch}"),
        ])
        .expect("push");
        git(&[
            "--git-dir",
            &self.mirror.to_string_lossy(),
            "fetch",
            "-q",
            &self.source,
            &format!("{branch}:{branch}"),
        ])
        .expect("fetch");
        cand_sha
    }

    fn sign_and_record_gate(
        &self,
        base_sha: &str,
        d6: &spawn_host::D6Workspace<spawn_host::DynRefLedger>,
        (task_id, producer, tamper_sig): (i64, &str, bool),
        (cand_sha, base_tree, cand_snap): (&str, &str, &spawn_postgres::SnapshotRow),
        (contract_digest, handoff_digest, acceptance): (Sha256, Sha256, NonEmpty<Vec<Acceptance>>),
    ) {
        let merkle = crate::coord_store::keys::compute_d6_merkle_changes(
            d6.store(),
            base_tree,
            &cand_snap.tree,
        )
        .unwrap();
        let verifier_digest = Sha256::of(b"gate-script-v1");
        let mut gated = serde_json::json!({
            "type": "task.gated", "id": task_id, "verdict": "accepted", "revision": 0,
            "base": base_sha, "candidate": cand_sha, "handoff_commit": cand_sha,
            "handoff_digest": handoff_digest.to_string(), "project": self.d6_project,
            "verifier": VERIFIER, "verifier_digest": verifier_digest.to_string(), "log": "ok",
        });
        let ev_digest = spawn_postgres::evidence_record_digest("task.gated", &gated).unwrap();
        let sig = if tamper_sig {
            "S".repeat(86)
        } else {
            let stmt = AttestationStatement {
                contract: contract_digest,
                handoff: handoff_digest,
                producer: Text::new(producer).unwrap(),
                producer_model: None,
                result: BaseRef {
                    commit: CommitId::new(cand_sha).unwrap(),
                    snapshot: cand_snap.id.parse().unwrap(),
                },
                result_merge: ResultMerge::Direct {},
                acceptance,
                merkle_changes_digest: merkle_changes_digest(&merkle),
                signer: Text::new(VERIFIER).unwrap(),
                kind: AttestationKind::Gate {
                    verifier_digest,
                    evidence_digest: ev_digest,
                },
            };
            crate::coord_cli::test_ed25519_sign_b64u(
                &GATE_SEED,
                &attestation_statement_bytes(&stmt).unwrap(),
            )
        };
        gated["attestation_signature"] = serde_json::json!(sig);
        self.store.integrator_record(&gated).unwrap();
    }

    fn landing_task(
        id: i64,
        agent: &str,
        producer: String,
        base_sha: &str,
        cand_sha: String,
    ) -> super::Task {
        super::Task {
            id,
            agent_id: producer,
            session_id: format!("session-{id}"),
            state: TaskState::Landing,
            base: Some(base_sha.to_string()),
            candidate: Some(cand_sha),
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
        }
    }

    fn prepare_task(
        &self,
        (base_sha, agent): (&str, &str),
        leased_file: &str,
        edited_file: &str,
        content: &str,
        tamper_sig: bool,
        outcome: Outcome,
    ) -> (String, super::Task) {
        let cand_sha = self.push_candidate(agent, edited_file, content);
        let ws =
            crate::sources::open_workspace_store_readonly(&self.mirror, &self.root, &self.store)
                .expect("workspace");
        let d6 = ws.d6_workspace();
        super::Judge::import_bare_d6(d6, &self.mirror, "candidate").expect("import candidate");
        let base_snap = self.store.get_snapshot_by_oid(base_sha).unwrap().unwrap();
        let cand_snap = self.store.get_snapshot_by_oid(&cand_sha).unwrap().unwrap();
        let cas = crate::coord_store::cas::ContextCas::open(&self.root.join(".d6/cas")).unwrap();
        let brief = format!("task for {agent}");
        let assignment =
            spawn_postgres::Assignment::new(self.mission, "ephemeral", agent, &brief, "default");
        let contracted = self
            .store
            .task_assign_contracted(&assignment, |task_id| {
                Ok(TaskContract {
                    task: task_id,
                    revision: 1,
                    mission: self.mission,
                    source: Text::new(&self.source).unwrap(),
                    base: BaseRef {
                        commit: CommitId::new(base_sha).unwrap(),
                        snapshot: base_snap.id.parse().unwrap(),
                    },
                    goal: Text::new(format!("Update {leased_file} ({agent})")).unwrap(),
                    non_goals: Vec::new(),
                    leases: BTreeSet::from([FileLockLease {
                        path: LeasePath::File(RepoPath::new(leased_file).unwrap()),
                        mode: LeaseMode::Exclusive,
                    }]),
                    invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
                    acceptance: NonEmpty::new(vec![Acceptance::Check {
                        name: Text::new("clippy").unwrap(),
                    }])
                    .unwrap(),
                    context: ContextRef {
                        bundle: cas.put_bytes(b"bundle").unwrap(),
                        through_event: 1,
                    },
                    split_from: None,
                    intent: None,
                })
            })
            .expect("assign contracted");
        let (task_id, contract_digest) = (contracted.task, contracted.contract.digest().unwrap());
        self.store.task_delivered(task_id, 1).unwrap();
        let handoff = HandoffPacket {
            task: task_id,
            contract: contract_digest,
            commit: CommitId::new(&cand_sha).unwrap(),
            outcome,
            summary: Text::new("sealed edit").unwrap(),
            facts: Vec::new(),
            artifacts: Vec::new(),
            touched: BTreeSet::from([RepoPath::new(edited_file).unwrap()]),
            open: Vec::new(),
        };
        let handoff_digest = handoff.digest().unwrap();
        assert!(self.store.task_reported_handoff(&handoff).unwrap());
        let producer = self
            .store
            .task_chain_evidences(&[task_id])
            .unwrap()
            .into_iter()
            .next()
            .flatten()
            .unwrap()
            .producer;
        self.sign_and_record_gate(
            base_sha,
            d6,
            (task_id, &producer, tamper_sig),
            (&cand_sha, &base_snap.tree, &cand_snap),
            (
                contract_digest,
                handoff_digest,
                contracted.contract.acceptance,
            ),
        );
        let task = Self::landing_task(task_id, agent, producer, base_sha, cand_sha.clone());
        (cand_sha, task)
    }

    fn land(&self, task: &super::Task) -> Result<super::Landing, String> {
        crate::coord_cli::with_test_trust_policy(&self.trust, || {
            super::land(&self.store, &self.root, &self.mirror, &self.source, task)
        })
        .map_err(|e| e.to_string())
    }

    fn source_main(&self) -> String {
        git(&["--git-dir", &self.source, "rev-parse", "refs/heads/main"]).expect("main")
    }

    fn d6_main_oid(&self) -> String {
        let ws =
            crate::sources::open_workspace_store_readonly(&self.mirror, &self.root, &self.store)
                .expect("workspace");
        ws.d6_workspace()
            .main_snapshot()
            .expect("main snapshot")
            .expect("D6 main ref")
            .git_oid
            .to_hex()
    }

    fn archive_refs(&self) -> Vec<String> {
        git(&[
            "--git-dir",
            &self.mirror.to_string_lossy(),
            "for-each-ref",
            "--format=%(refname)",
            "refs/spawn-archive",
        ])
        .expect("for-each-ref archive")
        .lines()
        .map(str::to_string)
        .collect()
    }
}

#[test]
fn contracted_land_enforces_verify_chain_before_advancing_main() {
    let h = ContractedHarness::new();

    let (_, bad_sig) = h.prepare_task(
        (&h.base_sha, "w-badsig"),
        "rustfmt.toml",
        "rustfmt.toml",
        "edition = \"2024\"\n# sig\n",
        true,
        Outcome::Done {},
    );
    let bad_err = h.land(&bad_sig).expect_err("tampered sig must refuse");
    assert!(
        bad_err.contains("invalid_attestation_signature"),
        "{bad_err}"
    );
    assert_eq!(h.source_main(), h.base_sha);

    let (_, oob) = h.prepare_task(
        (&h.base_sha, "w-oob"),
        "Cargo.lock",
        "outside.rs",
        "pub fn tampered() {}\n",
        false,
        Outcome::Done {},
    );
    let oob_err = h.land(&oob).expect_err("out-of-lease must refuse");
    assert!(oob_err.contains("touched_outside_scope"), "{oob_err}");
    assert!(
        !oob_err.contains("invalid_attestation_signature"),
        "{oob_err}"
    );
    assert_eq!(h.source_main(), h.base_sha);

    let (good_cand, good_task) = h.prepare_task(
        (&h.base_sha, "w-ok"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# valid\n",
        false,
        Outcome::Done {},
    );
    assert_eq!(
        h.land(&good_task).expect("verified landing"),
        super::Landing::Landed
    );
    assert_eq!(h.source_main(), good_cand);
    assert!(
        h.store
            .get_chain_bundles(&[good_task.id])
            .unwrap()
            .contains_key(&good_task.id)
    );
}

#[test]
fn read_main_autosyncs_fast_forward_and_halts_on_diverged_main() {
    let h = ContractedHarness::new();
    let (_, seed_task) = h.prepare_task(
        (&h.base_sha, "w-seed"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# seed\n",
        false,
        Outcome::Done {},
    );
    assert_eq!(
        h.land(&seed_task).expect("seed landing sets baseline"),
        super::Landing::Landed
    );
    let landed_base = h.source_main();

    let seed = h.dir.0.join("ff-seed");
    let seed_s = seed.to_string_lossy().to_string();
    git(&["clone", "-q", &h.source, &seed_s]).expect("clone seed");
    std::fs::write(seed.join("wave2.txt"), "ff\n").expect("write ff");
    super::super::tests::commit_in(&seed_s, "wave 2 ff");
    let ff_sha = git(&["-C", &seed_s, "rev-parse", "HEAD"]).expect("ff sha");
    git(&["-C", &seed_s, "push", "-q", "origin", "main"]).expect("push ff");

    let missions =
        super::super::parse_gated_missions(h.store.gated_missions().unwrap()).expect("missions");
    let mission = missions.iter().find(|m| m.id == h.mission).unwrap();
    assert_eq!(mission.baseline.as_deref(), Some(landed_base.as_str()));
    let pending = std::collections::HashMap::new();
    let reading =
        super::read_main(&h.store, mission, &h.source, &h.mirror, &pending).expect("read_main ff");
    assert!(matches!(reading, super::Reading::Judge(ref s) if s == &ff_sha));
    let after_ff =
        super::super::parse_gated_missions(h.store.gated_missions().unwrap()).expect("missions");
    let m_after_ff = after_ff.iter().find(|m| m.id == h.mission).unwrap();
    assert_eq!(m_after_ff.baseline.as_deref(), Some(ff_sha.as_str()));
    assert!(m_after_ff.halted.is_none());

    // Diverged / rewritten main must still halt.
    git(&["-C", &seed_s, "reset", "-q", "--hard", &landed_base]).expect("reset");
    std::fs::write(seed.join("rewrite.txt"), "non-ff\n").expect("write non-ff");
    super::super::tests::commit_in(&seed_s, "non-ff rewrite");
    let diverged_sha = git(&["-C", &seed_s, "rev-parse", "HEAD"]).expect("div sha");
    git(&["-C", &seed_s, "push", "-q", "--force", "origin", "main"]).expect("force push");

    let reading2 =
        super::read_main(&h.store, m_after_ff, &h.source, &h.mirror, &pending).expect("read_main");
    assert!(matches!(reading2, super::Reading::Halted));
    let after_div =
        super::super::parse_gated_missions(h.store.gated_missions().unwrap()).expect("missions");
    let m_after_div = after_div.iter().find(|m| m.id == h.mission).unwrap();
    assert!(m_after_div.halted.is_some());
    assert_ne!(m_after_div.baseline.as_deref(), Some(diverged_sha.as_str()));
}

#[test]
fn should_align_resident_diverged_branch_with_main() {
    use crate::agent_jobs::BranchRelation;
    let diverged = BranchRelation::SameHistoryDiverged {
        tip: "a".repeat(40),
    };
    let contains = BranchRelation::ContainsTarget {
        tip: "b".repeat(40),
    };
    let ff = BranchRelation::FastForwardable {
        tip: "c".repeat(40),
    };
    assert!(super::super::should_align_with_main(
        "agent_resident_cairn",
        false,
        &diverged
    ));
    assert!(!super::super::should_align_with_main(
        "agent_worker_123",
        false,
        &diverged
    ));
    assert!(super::super::should_align_with_main(
        "agent_worker_123",
        true,
        &contains
    ));
    assert!(!super::super::should_align_with_main(
        "agent_resident_cairn",
        false,
        &contains
    ));
    assert!(!super::super::should_align_with_main(
        "agent_resident_cairn",
        false,
        &ff
    ));
}

#[test]
fn describe_handoff_outcome_names_every_closed_variant() {
    use super::super::describe_handoff_outcome;
    use spawn_core::coord::{Failure, Text};

    assert_eq!(describe_handoff_outcome(&Outcome::Done {}), "done");

    let blocked_lease = Outcome::Blocked {
        on: NonEmpty::new(vec![Blocker::Lease {
            paths: NonEmpty::new(BTreeSet::from([RepoPath::new("src/a.rs").unwrap()])).unwrap(),
        }])
        .unwrap(),
    };
    let described = describe_handoff_outcome(&blocked_lease);
    assert!(described.contains("blocked"), "{described}");
    assert!(described.contains("src/a.rs"), "{described}");

    let blocked_decision = Outcome::Blocked {
        on: NonEmpty::new(vec![Blocker::Decision {
            question: Text::new("which key?").unwrap(),
        }])
        .unwrap(),
    };
    assert!(describe_handoff_outcome(&blocked_decision).contains("which key?"));

    let failed = Outcome::Failed {
        failure: Failure::Infeasible {
            why: Text::new("contradictory spec").unwrap(),
        },
    };
    assert!(describe_handoff_outcome(&failed).contains("contradictory spec"));
    assert!(
        describe_handoff_outcome(&Outcome::Failed {
            failure: Failure::Budget {},
        })
        .contains("budget")
    );
    assert!(
        describe_handoff_outcome(&Outcome::Failed {
            failure: Failure::Engine {
                error: Text::new("boom").unwrap(),
            },
        })
        .contains("boom")
    );
}

#[test]
fn land_error_taxonomy_marks_string_errors_transient_and_displays() {
    let transient = super::LandError::from("db reset".to_string());
    assert_eq!(
        transient,
        super::LandError::Transient("db reset".to_string())
    );
    assert_eq!(transient.to_string(), "db reset");
    let crypto = super::LandError::Cryptographic("LinkNotDone".to_string());
    assert_eq!(crypto.to_string(), "LinkNotDone");
    assert_ne!(transient, crypto);
}

fn blocked_lease_outcome() -> Outcome {
    Outcome::Blocked {
        on: NonEmpty::new(vec![Blocker::Lease {
            paths: NonEmpty::new(BTreeSet::from([RepoPath::new("rustfmt.toml").unwrap()])).unwrap(),
        }])
        .unwrap(),
    }
}

/// Reproduces mission #7 / task #1738 (2026-12-21): the worker completed the
/// work inside its lease (`rustfmt.toml` here) but sealed `blocked` on two
/// paths that were neither in the contract leases nor touched by the turn. The
/// independent gate nevertheless accepted the candidate and signed a statement
/// over the exact blocked handoff. The task must land instead of spinning in
/// `landing` on repeated `link_not_done` refusals.
fn incident_unleased_blocked_outcome() -> Outcome {
    let paths = NonEmpty::new(BTreeSet::from([
        RepoPath::new("clients/android/app/src/main/cpp/CMakeLists.txt").unwrap(),
        RepoPath::new("clients/android/app/src/main/cpp/pa_cairn_jni.c").unwrap(),
    ]))
    .unwrap();
    Outcome::Blocked {
        on: NonEmpty::new(vec![Blocker::Lease { paths }]).unwrap(),
    }
}

#[test]
fn gate_accepted_blocked_report_on_unleased_paths_lands_instead_of_looping() {
    let h = ContractedHarness::new();
    // The actual edit stays inside the one leased file; the blocked paths are
    // untouched and outside the lease set, matching the live incident.
    let (cand_sha, task) = h.prepare_task(
        (&h.base_sha, "w-blocked-lands"),
        "rustfmt.toml",
        "rustfmt.toml",
        "edition = \"2024\"\n# conditional wiring only when the files exist\n",
        false,
        incident_unleased_blocked_outcome(),
    );

    // Before the chain relaxation this returned Cryptographic(LinkNotDone) and
    // left the task stuck in landing on every integrator pass.
    assert_eq!(
        h.land(&task)
            .expect("a gate-accepted blocked report must verify and land"),
        super::Landing::Landed
    );
    assert_eq!(
        h.source_main(),
        cand_sha,
        "main advances to the accepted candidate"
    );
    assert!(
        h.store
            .get_chain_bundles(&[task.id])
            .unwrap()
            .contains_key(&task.id)
    );

    // The landing event folded the task out of `landing`. The gated projection
    // the integrator polls must show no landing head and no task still in
    // `landing` (a landed ephemeral task drops out of the gated task set).
    let missions =
        super::super::parse_gated_missions(h.store.gated_missions().unwrap()).expect("missions");
    let m = missions.iter().find(|m| m.id == h.mission).unwrap();
    assert!(
        m.landing().is_none(),
        "no landing head remains queue-blocked"
    );
    assert!(
        !m.tasks
            .iter()
            .any(|t| t.id == task.id && t.state == TaskState::Landing),
        "gate-accepted blocked task must not remain in landing"
    );
    assert!(
        !m.tasks.iter().any(|t| t.state == TaskState::Landing),
        "no task may sit in landing after the accepted blocked report lands"
    );
}

#[test]
fn gate_accepted_blocked_report_advances_through_integrator_queue() {
    let h = ContractedHarness::new();
    let (cand_sha, task) = h.prepare_task(
        (&h.base_sha, "w-blocked-queue"),
        "rustfmt.toml",
        "rustfmt.toml",
        "edition = \"2024\"\n# queue-level blocked seal\n",
        false,
        incident_unleased_blocked_outcome(),
    );

    // Drive the real integrator source step (the loop that emitted the repeated
    // `verify_chain refused ... link_not_done` log in the incident).
    let integrator = test_integrator(&h);
    let missions = super::super::parse_gated_missions(h.store.gated_missions().unwrap()).unwrap();
    let mission = missions.iter().find(|m| m.id == h.mission).unwrap().clone();
    let pending = std::collections::HashMap::new();
    let scenarios = h.dir.0.join("scenarios");
    let step = crate::coord_cli::with_test_trust_policy(&h.trust, || {
        integrator.advance_mission_source(
            &h.store, &missions, &mission, &h.source, &scenarios, &pending,
        )
    })
    .expect("the accepted blocked report must resolve the landing step, not error");
    assert!(
        matches!(step, super::super::SourceStep::Done(true)),
        "a successful landing must complete the source step"
    );
    assert_eq!(h.source_main(), cand_sha);

    // A second poll finds no landing head: the task is out of `landing` and the
    // integrator will not re-emit verify_chain refusals for it.
    let after = super::super::parse_gated_missions(h.store.gated_missions().unwrap()).unwrap();
    let m = after.iter().find(|m| m.id == h.mission).unwrap();
    assert!(m.landing().is_none());
    assert!(
        !m.tasks
            .iter()
            .any(|t| t.id == task.id && t.state == TaskState::Landing)
    );
}

#[test]
fn blocked_handoff_is_rejected_pre_gate_and_refused_by_signer() {
    let h = ContractedHarness::new();
    let (_, task) = h.prepare_task(
        (&h.base_sha, "w-blocked"),
        "rustfmt.toml",
        "rustfmt.toml",
        "edition = \"2024\"\n# blocked\n",
        false,
        blocked_lease_outcome(),
    );

    // Layer 2: the pre-gate short-circuit inspects the sealed outcome and names it.
    let refusal = super::super::non_done_handoff_refusal(&h.store, task.id)
        .unwrap()
        .expect("a non-done outcome yields a refusal");
    assert!(refusal.contains("blocked"), "{refusal}");
    assert!(refusal.contains("only outcome=done"), "{refusal}");
    assert!(refusal.contains("rustfmt.toml"), "{refusal}");

    // Layer 1: the attestation signer refuses the same outcome before signing.
    let ctx = h
        .store
        .task_signing_context(task.id)
        .unwrap()
        .expect("signing context");
    let ws = crate::sources::open_workspace_store_readonly(&h.mirror, &h.root, &h.store).unwrap();
    let d6 = ws.d6_workspace();
    let sign_err = super::super::sign_gate_attestation(
        &h.store,
        d6.store().as_ref(),
        &ctx,
        &serde_json::json!({}),
        ("candidate", "verifier", Sha256::of(b"digest")),
        std::path::Path::new("/nonexistent/spawn-m7-signing-key"),
    )
    .expect_err("a blocked handoff must not be signed");
    assert!(
        sign_err.contains("cannot sign gate attestation for task"),
        "{sign_err}"
    );
    assert!(sign_err.contains("blocked"), "{sign_err}");
    assert!(sign_err.contains("only done can land"), "{sign_err}");
}

#[test]
fn cryptographic_landing_refusal_rejects_out_of_landing_and_unblocks_queue() {
    let h = ContractedHarness::new();
    // A tampered gate signature is a permanent chain/trust refusal: retrying cannot fix it.
    let (cand_sha, task) = h.prepare_task(
        (&h.base_sha, "w-crypto-unblock"),
        "rustfmt.toml",
        "rustfmt.toml",
        "edition = \"2024\"\n# bad sig\n",
        true,
        Outcome::Done {},
    );

    // Direct landing classifies the refusal as Cryptographic.
    let land_err = crate::coord_cli::with_test_trust_policy(&h.trust, || {
        super::land(&h.store, &h.root, &h.mirror, &h.source, &task)
    })
    .expect_err("tampered signature refuses the chain");
    assert!(
        matches!(land_err, super::LandError::Cryptographic(_)),
        "expected Cryptographic, got {land_err:?}"
    );
    assert_eq!(h.source_main(), h.base_sha);

    // Drive the real queue handler: it must record a rejection and return Done so the
    // head-of-line landing task leaves `landing` on this pass.
    let integrator = test_integrator(&h);
    let missions = super::super::parse_gated_missions(h.store.gated_missions().unwrap()).unwrap();
    let mission = missions.iter().find(|m| m.id == h.mission).unwrap().clone();
    let pending = std::collections::HashMap::new();
    let scenarios = h.dir.0.join("scenarios");
    let step = crate::coord_cli::with_test_trust_policy(&h.trust, || {
        integrator.advance_mission_source(
            &h.store, &missions, &mission, &h.source, &scenarios, &pending,
        )
    })
    .expect("crypto branch resolves to a rejection, not a propagated error");
    assert!(
        matches!(step, super::super::SourceStep::Done(true)),
        "queue must advance (Done) after the permanent refusal"
    );

    // The task moved landing -> revise, its candidate was cleared, revision bumped.
    let after = super::super::parse_gated_missions(h.store.gated_missions().unwrap()).unwrap();
    let m = after.iter().find(|m| m.id == h.mission).unwrap();
    let moved = m
        .tasks
        .iter()
        .find(|t| t.id == task.id)
        .expect("task present");
    assert_eq!(moved.state, TaskState::Revise);
    assert_eq!(moved.revisions, 1);
    assert!(moved.candidate.is_none(), "candidate cleared on rejection");
    assert!(
        m.landing().is_none(),
        "no landing task remains head-of-queue"
    );

    // The structured rejection record names the permanent reason (folded into review_note).
    let board = h.store.mission_board(50).unwrap();
    let note = board["missions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == h.mission)
        .and_then(|m| m["tasks"].as_array())
        .and_then(|tasks| tasks.iter().find(|t| t["id"] == task.id))
        .and_then(|t| t["review_note"].as_str())
        .unwrap_or("");
    assert!(
        note.contains("verify_chain") || note.contains("attestation"),
        "{note}"
    );
    assert_eq!(
        h.store
            .routed_task(task.id)
            .unwrap()
            .unwrap()
            .quality_rejections,
        0,
        "cryptographic landing refusal must not pollute quality_rejections"
    );
    assert!(
        h.store.grading_frictions(0).unwrap().iter().any(|r| {
            r.task_id == task.id
                && r.incident.bucket == spawn_core::grading::FrictionBucket::LeaseOrPatchCap {}
                && r.incident.wasted_secs == 0
        }),
        "cryptographic landing refusal must be booked under LeaseOrPatchCap with 0s wasted"
    );
    // Main was never advanced.
    assert_eq!(h.source_main(), h.base_sha);
    assert_ne!(cand_sha, h.source_main());
}

#[test]
fn transient_landing_error_is_classified_and_does_not_move_the_task() {
    let h = ContractedHarness::new();
    let (_, task) = h.prepare_task(
        (&h.base_sha, "w-transient"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# transient\n",
        false,
        Outcome::Done {},
    );
    // No test trust policy and no SPAWN_TRUST_ANCHORS_FILE in the ambient environment:
    // the missing trust configuration is a retryable/transient landing error.
    let err = super::land(&h.store, &h.root, &h.mirror, &h.source, &task)
        .expect_err("unconfigured trust refuses landing");
    assert!(
        matches!(err, super::LandError::Transient(_)),
        "expected Transient, got {err:?}"
    );
    assert!(
        err.to_string().contains("SPAWN_TRUST_ANCHORS_FILE"),
        "{err}"
    );

    // A transient failure records nothing and leaves the task in landing for retry.
    let missions = super::super::parse_gated_missions(h.store.gated_missions().unwrap()).unwrap();
    let m = missions.iter().find(|m| m.id == h.mission).unwrap();
    let still = m.tasks.iter().find(|t| t.id == task.id).unwrap();
    assert_eq!(still.state, TaskState::Landing);
    assert!(
        m.landing().is_some(),
        "transient error keeps the task landing"
    );
}

/// Build a non-fast-forward rewrite of `h.source`'s main off the given base and
/// force-push it. Returns the new main commit.
fn rewrite_source_main_non_ff(h: &ContractedHarness, base: &str, label: &str) -> String {
    let dir = h.dir.0.join(format!("rewrite-{label}"));
    let dir_s = dir.to_string_lossy().to_string();
    let _ = std::fs::remove_dir_all(&dir);
    git(&["clone", "-q", &h.source, &dir_s]).expect("clone rewrite");
    git(&["-C", &dir_s, "reset", "-q", "--hard", base]).expect("rewind to base");
    std::fs::write(dir.join(format!("{label}.txt")), "rewritten line\n").expect("write rewrite");
    super::super::tests::commit_in(&dir_s, &format!("non-ff rewrite {label}"));
    let new_main = git(&["-C", &dir_s, "rev-parse", "HEAD"]).expect("new main");
    git(&["-C", &dir_s, "push", "-q", "--force", "origin", "main"]).expect("force push");
    new_main
}

fn assert_d6_resync_audit(h: &ContractedHarness, old_main: &str, new_main: &str) {
    let reason = super::MAIN_RESYNC_REASON;
    let log = h
        .store
        .list_ref_log_for_project(&h.d6_project, 100)
        .expect("ref log");
    assert!(
        log.iter().any(|r| r.reason == reason && r.name == "main"),
        "expected a {reason} main ref-log row, got reasons {:?}",
        log.iter().map(|r| (&r.name, &r.reason)).collect::<Vec<_>>()
    );
    let archives = h.archive_refs();
    assert!(
        archives.iter().any(|r| r.contains("d6-main-resync")),
        "expected a d6-main-resync archive ref, got {archives:?}"
    );
    // The archived ref must preserve the stranded old main commit.
    let listing = git(&[
        "--git-dir",
        &h.mirror.to_string_lossy(),
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "refs/spawn-archive",
    ])
    .expect("for-each-ref archive oids");
    assert!(
        listing
            .lines()
            .any(|l| l.starts_with(&format!("{old_main} "))),
        "archive should preserve old main {old_main}, got {listing}"
    );
    let _ = new_main;
}

#[test]
fn d6_blocks_resyncs_diverged_main_onto_new_source_line() {
    let h = ContractedHarness::new();
    let (seed_cand, seed_task) = h.prepare_task(
        (&h.base_sha, "w-seed"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# seed\n",
        false,
        Outcome::Done {},
    );
    assert_eq!(
        h.land(&seed_task).expect("seed landing"),
        super::Landing::Landed
    );
    let old_main = h.source_main();
    assert_eq!(old_main, seed_cand);
    assert_eq!(h.d6_main_oid(), old_main);

    // External non-fast-forward move leaves D6's main on the stranded old line.
    let new_main = rewrite_source_main_non_ff(&h, &h.base_sha, "d6blocks");
    assert_ne!(new_main, old_main);

    // An accepted gate on the new line.
    let (new_cand, new_task) = h.prepare_task(
        (&new_main, "w-newline"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# new line\n",
        false,
        Outcome::Done {},
    );

    // Direct unit coverage of d6_blocks with a diverged D6 main: it re-syncs and
    // reports the task as bound (no stale/unbound block).
    let blocked = super::d6_blocks(
        &h.store,
        &h.root,
        &h.mirror,
        &h.source,
        &new_task,
        (&new_main, &new_cand),
    )
    .expect("d6_blocks resyncs instead of erroring");
    assert_eq!(blocked, None, "bound accepted gate must not be blocked");
    assert_eq!(
        h.d6_main_oid(),
        new_main,
        "D6 main must be re-anchored to the source's current main (not the candidate yet)"
    );
    assert_d6_resync_audit(&h, &old_main, &new_main);
}

#[test]
fn non_ff_main_rewrite_then_resume_lands_new_line_candidate() {
    let h = ContractedHarness::new();
    // First landing advances D6 main to the old line's head.
    let (_seed_cand, seed_task) = h.prepare_task(
        (&h.base_sha, "w-seed"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# seed\n",
        false,
        Outcome::Done {},
    );
    assert_eq!(
        h.land(&seed_task).expect("seed landing"),
        super::Landing::Landed
    );
    let old_main = h.source_main();

    // The owner rewrites spawn.git main non-fast-forward and the integrator halts.
    let new_main = rewrite_source_main_non_ff(&h, &h.base_sha, "regression");
    assert_ne!(new_main, old_main);
    h.store
        .integrator_record(&serde_json::json!({
            "type": "mission.halted", "id": h.mission, "cause": "main_moved",
            "reason": "the source's main moved non-fast-forward", "source": h.source,
            "from": old_main, "to": new_main,
        }))
        .unwrap();
    // Human resumes; the next accepted gate records the new main as baseline.
    h.store.mission_resume(h.mission).unwrap();

    let (new_cand, new_task) = h.prepare_task(
        (&new_main, "w-rsi"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# rsi repair\n",
        false,
        Outcome::Done {},
    );

    // Before the fix this returned the permanent "ancestor of neither" error every
    // pass and the task stayed in landing forever. Now the landing resyncs D6 main,
    // pushes the candidate, and advances D6 main to it.
    let landed = h
        .land(&new_task)
        .expect("landing after a non-FF main rewrite");
    assert_eq!(landed, super::Landing::Landed);
    assert_eq!(
        h.source_main(),
        new_cand,
        "the candidate must be pushed to source main"
    );
    assert_eq!(
        h.d6_main_oid(),
        new_cand,
        "D6 main must advance all the way to the landed candidate"
    );
    assert_d6_resync_audit(&h, &old_main, &new_main);

    // A further divergence check is a clean no-op (D6 main already equals the
    // candidate), not the old "ancestor of neither" loop.
    let blocked = super::d6_blocks(
        &h.store,
        &h.root,
        &h.mirror,
        &h.source,
        &new_task,
        (&new_main, &new_cand),
    )
    .expect("post-landing d6_blocks is clean");
    assert_eq!(blocked, None);
    assert_eq!(h.source_main(), new_cand);
    assert_eq!(h.d6_main_oid(), new_cand);
}

#[test]
fn resync_source_main_verb_reanchors_a_diverged_dot_sources_project() {
    let h = ContractedHarness::new();
    // Advance the source and the primary D6 project onto the old line.
    let (seed_cand, seed_task) = h.prepare_task(
        (&h.base_sha, "w-cli-seed"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# cli seed\n",
        false,
        Outcome::Done {},
    );
    assert_eq!(
        h.land(&seed_task).expect("seed landing"),
        super::Landing::Landed
    );
    let old_main = h.source_main();
    assert_eq!(old_main, seed_cand);

    // A second workspace root using the production `.sources/<name>.git` layout.
    let root = h.dir.0.join("cli-root");
    std::fs::create_dir_all(root.join(".d6/cas")).expect("cas dir");
    spawn_cas::Store::open(root.join(".d6/cas")).expect("open cas");
    let mirror = crate::sources::mirror_path(&root, Some(&h.source)).expect("mirror path");
    let mirror_s = mirror.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", "--", &h.source, &mirror_s]).expect("bare mirror");
    let ws = crate::sources::open_workspace_store_readonly(&mirror, &root, &h.store).expect("ws");
    let d6 = ws.d6_workspace();
    super::Judge::import_bare_d6(d6, &mirror, "cli seed").expect("seed import");
    let project = d6.project_name().to_string();
    assert_eq!(
        d6.main_snapshot()
            .expect("snap")
            .expect("main")
            .git_oid
            .to_hex(),
        old_main
    );

    // Non-fast-forward rewrite leaves this project on the stranded line.
    let new_main = rewrite_source_main_non_ff(&h, &h.base_sha, "cli");
    assert_ne!(new_main, old_main);

    let out = super::resync_source_main(&h.store, &root, &h.source).expect("resync verb");
    assert_eq!(out["resynced"], true, "{out}");
    assert_eq!(out["to"], new_main);
    let ws2 = crate::sources::open_workspace_store_readonly(&mirror, &root, &h.store).expect("ws2");
    assert_eq!(
        ws2.d6_workspace()
            .main_snapshot()
            .expect("snap")
            .expect("main")
            .git_oid
            .to_hex(),
        new_main
    );
    let log = h
        .store
        .list_ref_log_for_project(&project, 100)
        .expect("ref log");
    let reason = super::MAIN_RESYNC_REASON;
    assert!(
        log.iter().any(|r| r.reason == reason && r.name == "main"),
        "the CLI resync must leave a {reason} ref-log row"
    );

    // Running it again is an idempotent no-op.
    let again = super::resync_source_main(&h.store, &root, &h.source).expect("idempotent");
    assert_eq!(again["resynced"], false, "{again}");
}

#[test]
fn retired_d6_refs_without_main_cannot_silently_bypass_d6_or_lose_main() {
    let h = ContractedHarness::new();
    let (_seed_cand, seed_task) = h.prepare_task(
        (&h.base_sha, "w-retire-seed"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# retire seed\n",
        false,
        Outcome::Done {},
    );
    assert_eq!(
        h.land(&seed_task).expect("seed landing"),
        super::Landing::Landed
    );

    // Simulate a non-FF source rewrite + partial resync where `retire_project_refs`
    // committed and the follow-up import failed, leaving `spawn_refs` with no `main`
    // while `spawn_ref_log` still records that this project uses D6.
    let new_main = rewrite_source_main_non_ff(&h, &h.base_sha, "partial-resync");
    let (new_cand, new_task) = h.prepare_task(
        (&new_main, "w-retire-retry"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# after failed resync\n",
        false,
        Outcome::Done {},
    );
    let retired = h
        .store
        .retire_project_refs(&h.d6_project, super::MAIN_RESYNC_REASON)
        .expect("simulate retire before failed import");
    assert!(retired >= 1, "expected at least main ref to be retired");

    // 1. `land_d6_main` must fail closed instead of silently returning Ok(()) when
    //    D6 has prior ref history but no live `main` ref.
    let land_err = super::land_d6_main(&h.store, &h.root, &h.mirror, &new_task, &new_cand)
        .expect_err("land_d6_main must refuse to skip when D6 main was retired");
    assert!(
        land_err.contains("no live main ref") || land_err.contains("spawn_ref_log"),
        "expected fail-closed error, got: {land_err}"
    );

    // 2. `d6_blocks` must fail closed (never Ok(None)) if recovery import fails.
    let broken_source = h.dir.0.join("missing-source.git");
    let blocks_err = super::d6_blocks(
        &h.store,
        &h.root,
        &h.mirror,
        &broken_source.to_string_lossy(),
        &new_task,
        (&new_main, &new_cand),
    )
    .expect_err("d6_blocks must fail closed when recovery import fails");
    assert!(
        !blocks_err.is_empty(),
        "expected recovery failure error, got empty string"
    );

    // 3. Once the source is reachable again, retrying `land` recovers D6 `main`,
    //    validates ancestry + binding, pushes `new_cand`, and advances D6 `main` to `new_cand`.
    let landed = h
        .land(&new_task)
        .expect("retry after transient resync failure must recover D6 main and land");
    assert_eq!(landed, super::Landing::Landed);
    assert_eq!(h.source_main(), new_cand);
    assert_eq!(
        h.d6_main_oid(),
        new_cand,
        "D6 main must be restored and advanced to the landed candidate"
    );

    // 4. Atomic `resync_project_main_ref` rolls back `spawn_ref_retire_project` if the new
    //    `main` snapshot is invalid, so existing live `main` is never left absent.
    let missing_snap = format!("sha256:{}", "0".repeat(64));
    h.store
        .resync_project_main_ref(&h.d6_project, &missing_snap, super::MAIN_RESYNC_REASON)
        .expect_err("bogus target snapshot must fail atomic resync");
    assert_eq!(
        h.d6_main_oid(),
        new_cand,
        "failed atomic resync must roll back retire and preserve live D6 main"
    );
}

#[test]
fn stripping_handoff_removes_non_ascii_tree_paths() {
    let root = TempDir::new("landing-strip", "cafe");
    let work = root.join("work");
    let work_s = work.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &work_s]).unwrap();
    std::fs::write(work.join("a.txt"), "a\n").unwrap();
    std::fs::create_dir_all(work.join(".spawn")).unwrap();
    std::fs::write(work.join(".spawn/handoff.json"), "main\n").unwrap();
    super::super::tests::commit_in(&work_s, "base");
    let base = git(&["-C", &work_s, "rev-parse", "HEAD"]).unwrap();
    std::fs::remove_file(work.join(".spawn/handoff.json")).unwrap();
    std::fs::create_dir_all(work.join(".spawn/handoff.json")).unwrap();
    std::fs::write(work.join(".spawn/handoff.json/café.txt"), "candidate\n").unwrap();
    super::super::tests::commit_in(&work_s, "candidate");
    let cand = git(&["-C", &work_s, "rev-parse", "HEAD"]).unwrap();
    let mirror = work.join(".git").to_string_lossy().to_string();
    let base_tree = git(&[
        "--git-dir",
        &mirror,
        "rev-parse",
        &format!("{base}^{{tree}}"),
    ])
    .unwrap();
    let cand_tree = git(&[
        "--git-dir",
        &mirror,
        "rev-parse",
        &format!("{cand}^{{tree}}"),
    ])
    .unwrap();
    assert_eq!(
        super::strip_handoff_from_git_tree(&mirror, &base, &cand_tree).unwrap(),
        base_tree
    );
}

#[test]
fn retained_dirs_and_logs_refuse_symlinks() {
    use std::os::unix::fs::symlink;
    let root = TempDir::new("landing-retained", "symlink");
    let fresh = root.join("fresh");
    super::super::retained::create_dir_0700(&fresh).unwrap();
    assert!(std::fs::symlink_metadata(&fresh).unwrap().is_dir());

    let parent = root.join("parent");
    super::super::retained::create_dir_0700(&parent).unwrap();
    let link = parent.join("target");
    symlink(root.join("elsewhere"), &link).unwrap();
    assert!(super::super::retained::create_dir_0700(&link).is_err());
    let file = parent.join("file");
    std::fs::write(&file, "x").unwrap();
    assert!(super::super::retained::create_dir_0700(&file).is_err());

    let outside = root.join("victim");
    std::fs::write(&outside, "keep\n").unwrap();
    let logs = root.join(super::super::retained::GATE_LOGS);
    let judging = logs.join("0001");
    super::super::retained::create_dir_0700(&logs).unwrap();
    super::super::retained::create_dir_0700(&judging).unwrap();
    let into = judging.join("gate");
    super::super::retained::create_dir_0700(&into).unwrap();
    symlink(&outside, into.join("stdout")).unwrap();
    let gate = root.join("gate");
    std::fs::create_dir_all(&gate).unwrap();
    std::fs::write(gate.join("stdout"), "new\n").unwrap();
    assert!(super::super::retained::keep_gate(&root, "0001", &gate, 10, u64::MAX).is_err());
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep\n");
}

fn seed_speculative_slot1(
    h: &ContractedHarness,
    c1: &str,
    d6: &spawn_host::D6Workspace<spawn_host::DynRefLedger>,
) -> (String, super::Task) {
    let mirror_s = h.mirror.to_string_lossy().to_string();
    let b2 = h.push_candidate(
        "w-train-2",
        "rustfmt.toml",
        "edition = \"2024\"\n# slot 1\n",
    );
    super::Judge::import_bare_d6(d6, &h.mirror, "b2").unwrap();
    let c2 = super::Judge::d6_landing_candidate(d6, c1, &b2, "spec c2")
        .unwrap()
        .expect("clean merge c2");
    super::materialize_candidate(&h.store, &h.root, &h.mirror, &c2).unwrap();
    git(&[
        "--git-dir",
        &mirror_s,
        "update-ref",
        "refs/spawn-train/test/2",
        &c2,
    ])
    .unwrap();
    let m0_snap = h.store.get_snapshot_by_oid(&h.base_sha).unwrap().unwrap();
    let c1_snap = h.store.get_snapshot_by_oid(c1).unwrap().unwrap();
    let c2_snap = h.store.get_snapshot_by_oid(&c2).unwrap().unwrap();
    let cas = crate::coord_store::cas::ContextCas::open(&h.root.join(".d6/cas")).unwrap();
    let assignment =
        spawn_postgres::Assignment::new(h.mission, "ephemeral", "w-train-2", "slot 1", "default");
    let contracted = h
        .store
        .task_assign_contracted(&assignment, |tid| {
            Ok(TaskContract {
                task: tid,
                revision: 1,
                mission: h.mission,
                source: Text::new(&h.source).unwrap(),
                base: BaseRef {
                    commit: CommitId::new(&h.base_sha).unwrap(),
                    snapshot: m0_snap.id.parse().unwrap(),
                },
                goal: Text::new("Update rustfmt.toml").unwrap(),
                non_goals: Vec::new(),
                leases: BTreeSet::from([FileLockLease {
                    path: LeasePath::File(RepoPath::new("rustfmt.toml").unwrap()),
                    mode: LeaseMode::Exclusive,
                }]),
                invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
                acceptance: NonEmpty::new(vec![Acceptance::Check {
                    name: Text::new("clippy").unwrap(),
                }])
                .unwrap(),
                context: ContextRef {
                    bundle: cas.put_bytes(b"bundle-2").unwrap(),
                    through_event: 1,
                },
                split_from: None,
                intent: None,
            })
        })
        .unwrap();
    let (t2_id, c2_digest) = (contracted.task, contracted.contract.digest().unwrap());
    h.store.task_delivered(t2_id, 1).unwrap();
    let handoff2 = HandoffPacket {
        task: t2_id,
        contract: c2_digest,
        commit: CommitId::new(&b2).unwrap(),
        outcome: Outcome::Done {},
        summary: Text::new("slot 1").unwrap(),
        facts: Vec::new(),
        artifacts: Vec::new(),
        touched: BTreeSet::from([RepoPath::new("rustfmt.toml").unwrap()]),
        open: Vec::new(),
    };
    let h2_digest = handoff2.digest().unwrap();
    assert!(h.store.task_reported_handoff(&handoff2).unwrap());
    let producer2 = h
        .store
        .task_chain_evidences(&[t2_id])
        .unwrap()
        .into_iter()
        .next()
        .flatten()
        .unwrap()
        .producer;
    h.sign_and_record_gate(
        c1,
        d6,
        (t2_id, &producer2, false),
        (&c2, &c1_snap.tree, &c2_snap),
        (c2_digest, h2_digest, contracted.contract.acceptance),
    );
    (
        c2.clone(),
        ContractedHarness::landing_task(t2_id, "w-train-2", producer2, c1, c2),
    )
}

#[test]
fn speculative_train_graft_squashed_base_advances_d6_main_and_rejects_mismatched_tree() {
    let h = ContractedHarness::new();
    let mirror_s = h.mirror.to_string_lossy().to_string();
    let (c1, t1) = h.prepare_task(
        (&h.base_sha, "w-train-1"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# slot 0\n",
        false,
        Outcome::Done {},
    );
    let tree1 = git(&[
        "--git-dir",
        &mirror_s,
        "rev-parse",
        &format!("{c1}^{{tree}}"),
    ])
    .unwrap();
    let l1 =
        super::commit_landing(&mirror_s, &[&tree1, "-p", &h.base_sha, "-m", "squash l1"]).unwrap();
    assert_ne!(c1, l1);
    assert!(super::super::train::trees_equal(&h.mirror, &l1, &c1));
    git(&[
        "--git-dir",
        &h.source,
        "fetch",
        "-q",
        &mirror_s,
        &format!("{l1}:refs/heads/main"),
    ])
    .unwrap();
    crate::sources::refresh(&h.mirror, &h.source).unwrap();
    super::land_d6_main(&h.store, &h.root, &h.mirror, &t1, &l1).expect("L1 lands D6 main");
    assert_eq!(h.d6_main_oid(), l1);

    let ws = crate::sources::open_workspace_store_readonly(&h.mirror, &h.root, &h.store).unwrap();
    let d6 = ws.d6_workspace();
    let (c2, t2) = seed_speculative_slot1(&h, &c1, d6);
    assert_eq!(
        super::d6_blocks(&h.store, &h.root, &h.mirror, &h.source, &t2, (&c1, &c2)).unwrap(),
        None
    );

    let tree2 = git(&[
        "--git-dir",
        &mirror_s,
        "rev-parse",
        &format!("{c2}^{{tree}}"),
    ])
    .unwrap();
    let l2 = super::commit_landing(&mirror_s, &[&tree2, "-p", &l1, "-m", "squash l2"]).unwrap();
    git(&[
        "--git-dir",
        &h.source,
        "fetch",
        "-q",
        &mirror_s,
        &format!("{l2}:refs/heads/main"),
    ])
    .unwrap();
    crate::sources::refresh(&h.mirror, &h.source).unwrap();
    super::land_d6_main(&h.store, &h.root, &h.mirror, &t2, &l2)
        .expect("tree-equivalent squashed L2 advances D6 main via d6:upstream");
    assert_eq!(h.d6_main_oid(), l2);

    let bad_tree = git(&[
        "--git-dir",
        &mirror_s,
        "rev-parse",
        &format!("{}^{{tree}}", h.base_sha),
    ])
    .unwrap();
    let bad_l3 =
        super::commit_landing(&mirror_s, &[&bad_tree, "-p", &l2, "-m", "tampered tree"]).unwrap();
    git(&[
        "--git-dir",
        &mirror_s,
        "update-ref",
        "refs/heads/bad",
        &bad_l3,
    ])
    .unwrap();
    let bad_oid = spawn_cas::GitOid::parse_hex(&bad_l3).unwrap();
    let bad_snap = super::ensure_landed_snapshot(d6, &h.mirror, &bad_oid, "bad", "bad").unwrap();
    let l2_snap = h.store.get_snapshot_by_oid(&l2).unwrap().unwrap();
    let err = d6
        .ledger()
        .land_main_ref(
            d6.project_name(),
            "main",
            Some(&l2_snap.id.parse().unwrap()),
            &bad_snap.id,
            Some(t2.id),
            "d6:upstream",
        )
        .expect_err("spawn_ref_land_main must refuse mismatched tree (L2^{tree} != C1^{tree})");
    assert!(
        err.to_string().contains("does not descend from base"),
        "{err}"
    );
}

#[test]
fn graft_train_landing_heals_journal_ahead_and_records_task_landed() {
    let h = ContractedHarness::new();
    let (_, task) = h.prepare_task(
        (&h.base_sha, "w-train-heal"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# train-heal\n",
        false,
        Outcome::Done {},
    );

    // Simulate a graft-train commit landed on the source and synced to mirror, while
    // `refs.journal` is 1 seq ahead of PG `spawn_ref_log` when the integrator next opens
    // the workspace store during `import_d6` / `finish_landing`.
    let cas = spawn_host::CasMerkleStore::open(h.root.join(".d6/cas")).expect("open cas");
    let pg_seq_before = h.store.latest_ref_log_seq().expect("pg seq before");
    let cand_oid = spawn_cas::GitOid::parse_hex(task.candidate.as_deref().unwrap()).unwrap();
    let ws = crate::sources::open_workspace_store_readonly(&h.mirror, &h.root, &h.store)
        .expect("workspace");
    let d6 = ws.d6_workspace();
    let cand_snap =
        super::ensure_landed_snapshot(d6, &h.mirror, &cand_oid, "train", "train").unwrap();
    let wip_seq = pg_seq_before + 1;
    cas.cas()
        .append_ref_journal(&spawn_cas::JournalEntry {
            seq: wip_seq,
            project: d6.project_name().to_string(),
            name: "wip/train-heal".to_string(),
            kind: "wip".to_string(),
            old_snapshot: None,
            new_snapshot: cand_snap.id.clone(),
            git_oid: cand_oid,
            at_ms: 1,
        })
        .expect("append ahead journal entry");

    // Re-opening workspace store + finish_landing must reconcile PG ref log and land the task
    // without `GC fence check failed` or leaving the task `reported`.
    let ws_reopened = crate::sources::open_workspace_store_readonly(&h.mirror, &h.root, &h.store)
        .expect("reopen workspace store must reconcile journal-ahead-of-PG");
    let _ = ws_reopened;
    let landed = super::finish_landing(
        &h.store,
        &h.root,
        &h.mirror,
        &h.source,
        &task,
        (&h.base_sha, task.candidate.as_deref().unwrap()),
        (true, true),
    )
    .expect("finish_landing must succeed");
    assert_eq!(landed, super::Landing::Landed);
    assert!(
        h.store.latest_ref_log_seq().unwrap() >= cas.cas().latest_seq().unwrap(),
        "PG ref log must be >= refs.journal after landing"
    );
    let missions =
        super::super::parse_gated_missions(h.store.gated_missions().unwrap()).expect("missions");
    let m = missions.iter().find(|m| m.id == h.mission).unwrap();
    assert_eq!(m.baseline.as_deref(), task.candidate.as_deref());
    assert!(
        m.tasks.iter().all(|t| t.id != task.id),
        "landed non-ephemeral task should not remain in active gated_missions tasks"
    );
    let records = h.store.alert_control(0, 100).unwrap();
    let has_task_landed = records["records"].as_array().is_some_and(|arr| {
        arr.iter().any(|e| {
            e["record"]["type"] == "task.landed" && e["record"]["id"].as_i64() == Some(task.id)
        })
    });
    assert!(has_task_landed, "expected task.landed control record");
    assert_eq!(h.store.source_owner_landed(&h.source).unwrap(), None);
}

#[test]
fn self_landed_main_move_does_not_record_owner_source_moved_or_controller_wait() {
    let h = ContractedHarness::new();
    let (_, seed_task) = h.prepare_task(
        (&h.base_sha, "w-seed-own"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# seed-own\n",
        false,
        Outcome::Done {},
    );
    assert_eq!(
        h.land(&seed_task).expect("seed landing"),
        super::Landing::Landed
    );
    let baseline = h.source_main();

    // Stamp a scenarios/.controller pointing at `baseline`.
    let scenarios = h.dir.0.join("scenarios");
    std::fs::write(scenarios.join(".controller"), format!("{baseline}\n")).expect("controller");

    // Prepare a second task and simulate its commit already pushed onto `source`'s main
    // (with `Spawn-Task:` trailer and `record_own_landing`), while `task.landed` bookkeeping
    // has not yet been recorded.
    let (_, t2) = h.prepare_task(
        (&baseline, "w-own-move"),
        "clippy.toml",
        "clippy.toml",
        "msrv = \"1.95\"\n# own-move\n",
        false,
        Outcome::Done {},
    );
    let cand2 = t2.candidate.as_deref().unwrap();
    let mirror_s = h.mirror.to_string_lossy().to_string();
    let msg = super::landing_message(&t2, cand2);
    let tree = git(&[
        "--git-dir",
        &mirror_s,
        "rev-parse",
        &format!("{cand2}^{{tree}}"),
    ])
    .unwrap();
    let own_sha = super::commit_landing(&mirror_s, &[&tree, "-p", &baseline, "-m", &msg]).unwrap();
    git(&[
        "--git-dir",
        &mirror_s,
        "push",
        "-q",
        &h.source,
        &format!("{own_sha}:refs/heads/main"),
    ])
    .expect("push own commit to source");
    super::record_own_landing(&h.source, &own_sha, t2.id);

    // `read_main` must not record `source.moved` for the integrator's own landing, so
    // `source_owner_landed` stays `None` and `controller_behind` does not park the mission.
    let missions =
        super::super::parse_gated_missions(h.store.gated_missions().unwrap()).expect("missions");
    let mission = missions.iter().find(|m| m.id == h.mission).unwrap();
    let pending = std::collections::HashMap::new();
    let reading = super::read_main(&h.store, mission, &h.source, &h.mirror, &pending)
        .expect("read_main on own landing");
    assert!(matches!(reading, super::Reading::Nothing));
    assert_eq!(h.store.source_owner_landed(&h.source).unwrap(), None);
    let lag = super::super::controller_behind(&h.mirror, &scenarios, &baseline, |c| {
        super::super::commit_now(&h.store, &h.mirror, c).map_err(|e| e.to_string())
    })
    .expect("controller_behind");
    assert!(matches!(lag, super::super::ControllerLag::No));
}

fn write_test_trust_anchors(
    path: &std::path::Path,
    verifier: &str,
    pk_b64u: &str,
    digests: &[&str],
) {
    std::fs::write(
        path,
        serde_json::to_vec(&serde_json::json!({
            "gate_keys": { verifier: pk_b64u },
            "gate_verifier_digests": { verifier: digests },
        }))
        .unwrap(),
    )
    .unwrap();
}

fn test_integrator(h: &ContractedHarness) -> super::super::Integrator {
    let room = crate::gate::Room::from_env(|_| None).measured_by(
        |_| Some(u64::MAX),
        || Some(u64::MAX),
        |_| Ok(()),
    );
    super::super::Integrator::new(
        h.root.clone(),
        h.dir.0.join("gate.sh"),
        Vec::new(),
        room,
        super::super::DEFAULT_GATES,
    )
}

fn assert_held_in_landing(h: &ContractedHarness, task_id: i64) -> Vec<super::super::Mission> {
    let held_missions =
        super::super::parse_gated_missions(h.store.gated_missions().unwrap()).unwrap();
    let held_m = held_missions.iter().find(|m| m.id == h.mission).unwrap();
    let held_task = held_m.tasks.iter().find(|t| t.id == task_id).unwrap();
    assert_eq!(held_task.state, TaskState::Landing);
    assert_eq!(held_task.revisions, 0);
    assert!(held_task.candidate.is_some());
    assert!(held_m.landing().is_some());
    assert_eq!(
        h.store
            .routed_task(task_id)
            .unwrap()
            .unwrap()
            .quality_rejections,
        0
    );
    assert_eq!(h.source_main(), h.base_sha);
    held_missions
}

#[test]
fn untrusted_verifier_digest_holds_task_in_landing_until_trust_anchors_updated() {
    let h = ContractedHarness::new();
    let (cand_sha, task) = h.prepare_task(
        (&h.base_sha, "w-untrusted-digest"),
        "rustfmt.toml",
        "rustfmt.toml",
        "edition = \"2024\"\n# wait for trust anchor update\n",
        false,
        Outcome::Done {},
    );

    let pk_b64u = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        crate::coord_cli::test_ed25519_public_key(&GATE_SEED),
    );
    let expected_digest = Sha256::of(b"gate-script-v1").to_string();
    let stale_digest = Sha256::of(b"stale-gate-script-v0").to_string();
    let anchors_path = h.dir.0.join("trust-anchors.json");
    let anchors_s = anchors_path.to_string_lossy().to_string();
    write_test_trust_anchors(&anchors_path, VERIFIER, &pk_b64u, &[&stale_digest]);

    let land_err = crate::coord_cli::with_test_trust_anchors_env(Some(&anchors_s), || {
        super::land(&h.store, &h.root, &h.mirror, &h.source, &task)
    })
    .expect_err("untrusted verifier digest must refuse landing");
    assert!(
        matches!(
            land_err,
            super::LandError::UntrustedVerifierDigest {
                ref verifier,
                ref verifier_digest,
                ..
            } if verifier == VERIFIER && verifier_digest == &expected_digest
        ),
        "expected UntrustedVerifierDigest, got {land_err:?}"
    );
    assert_eq!(h.source_main(), h.base_sha);

    let integrator = test_integrator(&h);
    let missions = super::super::parse_gated_missions(h.store.gated_missions().unwrap()).unwrap();
    let mission = missions.iter().find(|m| m.id == h.mission).unwrap().clone();
    let pending = std::collections::HashMap::new();
    let scenarios = h.dir.0.join("scenarios");

    let step1 = crate::coord_cli::with_test_trust_anchors_env(Some(&anchors_s), || {
        integrator.advance_mission_source(
            &h.store, &missions, &mission, &h.source, &scenarios, &pending,
        )
    })
    .expect("untrusted verifier digest wait resolves cleanly");
    assert!(matches!(step1, super::super::SourceStep::Done(false)));
    assert!(
        integrator
            .waiting
            .borrow()
            .contains(&(task.id, super::super::Wait::UntrustedVerifierDigest))
    );

    let held_missions = assert_held_in_landing(&h, task.id);
    let held_m = held_missions.iter().find(|m| m.id == h.mission).unwrap();

    write_test_trust_anchors(
        &anchors_path,
        VERIFIER,
        &pk_b64u,
        &[&stale_digest, &expected_digest],
    );
    let step2 = crate::coord_cli::with_test_trust_anchors_env(Some(&anchors_s), || {
        integrator.advance_mission_source(
            &h.store,
            &held_missions,
            held_m,
            &h.source,
            &scenarios,
            &pending,
        )
    })
    .expect("updated trust anchors must allow landing");
    assert!(matches!(step2, super::super::SourceStep::Done(true)));
    assert_eq!(h.source_main(), cand_sha);
    assert!(
        !integrator
            .waiting
            .borrow()
            .iter()
            .any(|(id, _)| *id == task.id)
    );
    let after_land = super::super::parse_gated_missions(h.store.gated_missions().unwrap()).unwrap();
    assert!(
        after_land
            .iter()
            .find(|m| m.id == h.mission)
            .unwrap()
            .landing()
            .is_none()
    );
}
