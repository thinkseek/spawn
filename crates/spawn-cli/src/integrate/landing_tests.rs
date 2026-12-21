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
        d6: &spawn_host::D6Workspace<spawn_host::DynRefLedger>,
        task_id: i64,
        producer: &str,
        (cand_sha, base_tree, cand_snap): (&str, &str, &spawn_postgres::SnapshotRow),
        (contract_digest, handoff_digest, acceptance): (Sha256, Sha256, NonEmpty<Vec<Acceptance>>),
        tamper_sig: bool,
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
            "base": self.base_sha, "candidate": cand_sha, "handoff_commit": cand_sha,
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
        &self,
        id: i64,
        agent: &str,
        producer: String,
        cand_sha: String,
    ) -> super::Task {
        super::Task {
            id,
            agent_id: producer,
            session_id: format!("session-{id}"),
            state: TaskState::Landing,
            base: Some(self.base_sha.clone()),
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
        agent: &str,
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
        let base_snap = self
            .store
            .get_snapshot_by_oid(&self.base_sha)
            .unwrap()
            .unwrap();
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
                        commit: CommitId::new(&self.base_sha).unwrap(),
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
            d6,
            task_id,
            &producer,
            (&cand_sha, &base_snap.tree, &cand_snap),
            (
                contract_digest,
                handoff_digest,
                contracted.contract.acceptance,
            ),
            tamper_sig,
        );
        let task = self.landing_task(task_id, agent, producer, cand_sha.clone());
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
}

#[test]
fn contracted_land_enforces_verify_chain_before_advancing_main() {
    let h = ContractedHarness::new();

    let (_, bad_sig) = h.prepare_task(
        "w-badsig",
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
        "w-oob",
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
        "w-ok",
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
    assert!(h.store.get_chain_bundle(good_task.id).unwrap().is_some());
}

#[test]
fn read_main_autosyncs_fast_forward_and_halts_on_diverged_main() {
    let h = ContractedHarness::new();
    let (_, seed_task) = h.prepare_task(
        "w-seed",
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

#[test]
fn blocked_handoff_is_rejected_pre_gate_and_refused_by_signer() {
    let h = ContractedHarness::new();
    let (_, task) = h.prepare_task(
        "w-blocked",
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
    assert!(refusal.contains("only a handoff whose"), "{refusal}");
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
        "w-crypto-unblock",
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
    let room = crate::gate::Room::from_env(|_| None).measured_by(
        |_| Some(u64::MAX),
        || Some(u64::MAX),
        |_| Ok(()),
    );
    let integrator = super::super::Integrator::new(
        h.root.clone(),
        h.dir.0.join("gate.sh"),
        Vec::new(),
        room,
        super::super::DEFAULT_GATES,
    );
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
    // Main was never advanced.
    assert_eq!(h.source_main(), h.base_sha);
    assert_ne!(cand_sha, h.source_main());
}

#[test]
fn transient_landing_error_is_classified_and_does_not_move_the_task() {
    let h = ContractedHarness::new();
    let (_, task) = h.prepare_task(
        "w-transient",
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
