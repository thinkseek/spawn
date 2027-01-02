//! End-to-end speculative disjoint merge-train gate scheduling test.
//!
//! Spawns the real `spawn integrate --gates 4` binary against an isolated
//! PostgreSQL database, real D6 CAS, real Ed25519 signing key & trust anchors,
//! and a barrier gate script with 5 disjoint contracted `reported` tasks on a
//! green main (`SPAWN_GATE_TRAIN_DEPTH=4`). Proves deterministically:
//! 1. Exactly 4 disjoint slots start simultaneously in parallel on ONE mission.
//! 2. All 5 tasks land sequentially with zero re-gating (`accepted` once each).

#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use spawn_cas::{GcFenceBinding, Store};
use spawn_core::coord::{
    Acceptance, BaseRef, Canonical, ContextRef, FileLockLease, HandoffPacket, Invariant, LeaseMode,
    LeasePath, NonEmpty, Outcome, RepoPath, Sha256, TaskContract, Text,
};
use spawn_core::id::CommitId;
use spawn_host::{CasMerkleStore, GitBorderAdapter, bind_store_gc_fence};
use spawn_node_proto::SigningKey;
use spawn_postgres::testing::TestDatabase;
use spawn_postgres::{Assignment, PostgresStore};

mod common;
#[path = "common/pg_ledger.rs"]
mod pg_ledger;

use common::Scratch as ScratchDir;
use pg_ledger::TestPgRefLedger;

const SPAWN_BIN: &str = env!("CARGO_BIN_EXE_spawn");
const VERIFIER: &str = "gate-train-e2e";

fn pstr(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn git_cmd(args: &[&str]) -> String {
    let out = spawn_host::test_git_command()
        .args(args)
        .env("GIT_AUTHOR_NAME", "train-e2e")
        .env("GIT_AUTHOR_EMAIL", "train@example.invalid")
        .env("GIT_COMMITTER_NAME", "train-e2e")
        .env("GIT_COMMITTER_EMAIL", "train@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_all(repo: &Path, msg: &str) -> String {
    let r = pstr(repo);
    git_cmd(&["-C", &r, "add", "-A"]);
    git_cmd(&[
        "-C",
        &r,
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        msg,
    ]);
    git_cmd(&["-C", &r, "rev-parse", "HEAD"])
}

struct KillOnDrop(Option<Child>);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct TrainFixture {
    _db: TestDatabase,
    _scratch: ScratchDir,
    db_url: String,
    store: Arc<PostgresStore>,
    base_dir: PathBuf,
    ws_root: PathBuf,
    cas_dir: PathBuf,
    source: String,
    gate_script: PathBuf,
    started_file: PathBuf,
    release_file: PathBuf,
    key_file: PathBuf,
    anchors_file: PathBuf,
    home: PathBuf,
    xdg: PathBuf,
    mission: i64,
    m0: String,
    m0_snap_id: String,
}

fn write_barrier_gate_and_keys(
    base_dir: &Path,
    scenarios: &Path,
) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let marks = base_dir.join("marks");
    fs::create_dir_all(&marks).unwrap();
    let (started_file, release_file) = (marks.join("started"), marks.join("release"));
    let gate_script = base_dir.join("gate.sh");
    fs::write(
        &gate_script,
        format!(
            "#!/bin/sh\nset -eu\n\
             printf '%s\\n' \"$3\" >> '{}'\n\
             while [ ! -e '{}' ]; do sleep 0.05; done\n\
             printf '%s\\n' '{{\"verdict\":\"accepted\",\"passed\":[\"clippy.sh\"]}}' > \"$SPAWN_GATE_VERDICT\"\n\
             exit 0\n",
            pstr(&started_file),
            pstr(&release_file)
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&gate_script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let signing_key = SigningKey::from_seed(&[0x2fu8; 32]).unwrap();
    let key_file = base_dir.join("gate.key");
    fs::write(&key_file, format!("{}\n", "2f".repeat(32))).unwrap();
    let scen_sha: Sha256 = format!("sha256:{}", spawn_cas::scenarios_sha256(scenarios).unwrap())
        .parse()
        .unwrap();
    let gate_sha = Sha256::of(&fs::read(&gate_script).unwrap());
    let mut preimage = Vec::from(b"spawn-gate-verifier-v1".as_slice());
    preimage.extend_from_slice(scen_sha.as_bytes());
    preimage.extend_from_slice(gate_sha.as_bytes());
    let verifier_digest = Sha256::of(&preimage);
    let anchors_file = base_dir.join("trust-anchors.json");
    fs::write(
        &anchors_file,
        serde_json::to_string(&json!({
            "gate_keys": { VERIFIER: signing_key.public_key().to_b64u() },
            "gate_verifier_digests": { VERIFIER: [verifier_digest.to_string()] },
        }))
        .unwrap(),
    )
    .unwrap();
    (
        gate_script,
        started_file,
        release_file,
        key_file,
        anchors_file,
    )
}

impl TrainFixture {
    fn new() -> Self {
        let db = TestDatabase::new("gate_train_e2e");
        let db_url = db.url().to_string();
        let store = Arc::new(db.store());
        let scratch = ScratchDir::new("gate-train", "e2e");
        let base_dir = scratch.0.clone();

        let seed = base_dir.join("seed");
        fs::create_dir_all(&seed).unwrap();
        git_cmd(&["init", "-q", "--initial-branch=main", &pstr(&seed)]);
        for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
            fs::write(seed.join(name), "v0\n").unwrap();
        }
        let m0 = commit_all(&seed, "m0");
        let source = pstr(&base_dir.join("source.git"));
        git_cmd(&["clone", "-q", "--bare", &pstr(&seed), &source]);

        let ws_root = base_dir.join("ws");
        let cas_dir = ws_root.join(".d6/cas");
        fs::create_dir_all(&cas_dir).unwrap();
        Store::open(&cas_dir).unwrap();
        let cas_merkle = CasMerkleStore::open(&cas_dir).unwrap();
        let db_id = store.database_identity().unwrap();
        bind_store_gc_fence(
            &cas_merkle,
            &GcFenceBinding {
                db_system_id: db_id.db_system_id,
                db_oid: db_id.db_oid,
                schema_name: db_id.schema_name,
            },
        )
        .unwrap();

        let scenarios = base_dir.join("scenarios");
        fs::create_dir_all(&scenarios).unwrap();
        fs::write(scenarios.join("no-test-database"), "").unwrap();
        fs::write(scenarios.join("clippy.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        let (gate_script, started_file, release_file, key_file, anchors_file) =
            write_barrier_gate_and_keys(&base_dir, &scenarios);

        let mission = store
            .mission_add("train-e2e", &json!([source]), "human")
            .unwrap();
        store
            .mission_configure(mission, Some(&pstr(&scenarios)), "gate", None, None, &[])
            .unwrap();
        let (home, xdg) = (base_dir.join("home"), base_dir.join("xdg"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&xdg).unwrap();

        let init_out = Command::new(SPAWN_BIN)
            .args(["integrate", "--once", "--root", &pstr(&ws_root)])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("SPAWN_DATABASE_URL", &db_url)
            .env("SPAWN_WORKSPACE_ROOT", &ws_root)
            .env("SPAWN_D6_CAS_DIR", &cas_dir)
            .env("SPAWN_GATE", &gate_script)
            .env("SPAWN_GATE_NO_DB", "1")
            .env("SPAWN_FEATURE_SYNC", "0")
            .output()
            .expect("bootstrap mirror");
        assert!(
            init_out.status.success(),
            "bootstrap failed: {}",
            String::from_utf8_lossy(&init_out.stderr)
        );
        let mirror = fs::read_dir(ws_root.join(".sources"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("git"))
            .expect("bootstrapped mirror");
        let ledger = TestPgRefLedger(Arc::clone(&store));
        GitBorderAdapter::new()
            .import_bare_repo(&cas_merkle, &ledger, &pstr(&mirror), &mirror, "seed")
            .unwrap();
        let m0_snap_id = store.get_snapshot_by_oid(&m0).unwrap().unwrap().id;
        Self {
            _db: db,
            _scratch: scratch,
            db_url,
            store,
            base_dir,
            ws_root,
            cas_dir,
            source,
            gate_script,
            started_file,
            release_file,
            key_file,
            anchors_file,
            home,
            xdg,
            mission,
            m0,
            m0_snap_id,
        }
    }

    fn seed_task(&self, agent: &str, file_name: &str, content: &str) -> i64 {
        let work = self.base_dir.join(format!("work-{agent}"));
        git_cmd(&["clone", "-q", &self.source, &pstr(&work)]);
        fs::write(work.join(file_name), content).unwrap();
        let commit_sha = commit_all(&work, &format!("edit {file_name}"));
        let cas = Store::open(&self.cas_dir).unwrap();
        let _ = cas.put_bytes("context", b"bundle").unwrap();
        let brief = format!("edit {file_name}");
        let assignment = Assignment::new(self.mission, "ephemeral", agent, &brief, "default");
        let contracted = self
            .store
            .task_assign_contracted(&assignment, |tid| {
                Ok(TaskContract {
                    task: tid,
                    revision: 1,
                    mission: self.mission,
                    source: Text::new(&self.source).unwrap(),
                    base: BaseRef {
                        commit: CommitId::new(&self.m0).unwrap(),
                        snapshot: self.m0_snap_id.parse().unwrap(),
                    },
                    goal: Text::new(format!("Update {file_name}")).unwrap(),
                    non_goals: Vec::new(),
                    leases: BTreeSet::from([FileLockLease {
                        path: LeasePath::File(RepoPath::new(file_name).unwrap()),
                        mode: LeaseMode::Exclusive,
                    }]),
                    invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
                    acceptance: NonEmpty::new(vec![Acceptance::Check {
                        name: Text::new("clippy").unwrap(),
                    }])
                    .unwrap(),
                    context: ContextRef {
                        bundle: Sha256::of(b"bundle"),
                        through_event: 1,
                    },
                    split_from: None,
                    intent: None,
                })
            })
            .expect("assign contracted");
        let (task_id, contract_digest) = (contracted.task, contracted.contract.digest().unwrap());
        let board = self.store.mission_board(50).unwrap();
        let agent_id = board["missions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == self.mission)
            .and_then(|m| m["tasks"].as_array())
            .and_then(|ts| ts.iter().find(|t| t["id"] == task_id))
            .and_then(|t| t["agent_id"].as_str())
            .expect("assigned agent_id")
            .to_string();
        git_cmd(&[
            "-C",
            &pstr(&work),
            "push",
            "-q",
            "origin",
            &format!("HEAD:refs/heads/spawn/{agent_id}"),
        ]);
        self.store.task_delivered(task_id, 1).unwrap();
        let handoff = HandoffPacket {
            task: task_id,
            contract: contract_digest,
            commit: CommitId::new(&commit_sha).unwrap(),
            outcome: Outcome::Done {},
            summary: Text::new(format!("edited {file_name}")).unwrap(),
            facts: Vec::new(),
            artifacts: Vec::new(),
            touched: BTreeSet::from([RepoPath::new(file_name).unwrap()]),
            open: Vec::new(),
        };
        assert!(self.store.task_reported_handoff(&handoff).unwrap());
        task_id
    }

    fn spawn_integrator(&self, log_file: &Path) -> KillOnDrop {
        let out_fd = fs::File::create(log_file).unwrap();
        let err_fd = out_fd.try_clone().unwrap();
        let child = Command::new(SPAWN_BIN)
            .args(["integrate", "--gates", "4", "--root", &pstr(&self.ws_root)])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg)
            .env("SPAWN_DATABASE_URL", &self.db_url)
            .env("SPAWN_WORKSPACE_ROOT", &self.ws_root)
            .env("SPAWN_D6_CAS_DIR", &self.cas_dir)
            .env("SPAWN_GATE", &self.gate_script)
            .env("SPAWN_GATE_NO_DB", "1")
            .env("SPAWN_GATE_TRAIN_DEPTH", "4")
            .env("SPAWN_GATE_WORKER_CORES", "0")
            .env("SPAWN_FEATURE_SYNC", "0")
            .env("SPAWN_GATE_VERIFIER", VERIFIER)
            .env("SPAWN_GATE_SIGNING_KEY_FILE", &self.key_file)
            .env("SPAWN_TRUST_ANCHORS_FILE", &self.anchors_file)
            .stdout(Stdio::from(out_fd))
            .stderr(Stdio::from(err_fd))
            .spawn()
            .expect("spawn integrate");
        KillOnDrop(Some(child))
    }

    fn wait_landed(&self, expected: usize, timeout: Duration) -> Vec<i64> {
        let deadline = Instant::now() + timeout;
        let mut landed = Vec::new();
        while Instant::now() < deadline {
            let board = self.store.mission_board(50).unwrap();
            let tasks = board["missions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == self.mission)
                .and_then(|m| m["tasks"].as_array())
                .cloned()
                .unwrap_or_default();
            landed = tasks
                .iter()
                .filter(|t| t["state"] == "landed")
                .filter_map(|t| t["id"].as_i64())
                .collect();
            if landed.len() >= expected {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        landed
    }
}

#[test]
fn speculative_disjoint_train_runs_four_parallel_gates_and_lands_without_regate() {
    let f = TrainFixture::new();
    let tids = [
        f.seed_task("w1", "a.txt", "v1\n"),
        f.seed_task("w2", "b.txt", "v2\n"),
        f.seed_task("w3", "c.txt", "v3\n"),
        f.seed_task("w4", "d.txt", "v4\n"),
        f.seed_task("w5", "e.txt", "v5\n"),
    ];
    let log_file = f.base_dir.join("integrate.log");
    let _guard = f.spawn_integrator(&log_file);

    // Phase 1: Wait until exactly 4 disjoint gates are simultaneously inside the barrier.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut started_count = 0usize;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(&f.started_file) {
            started_count = text.lines().filter(|l| !l.trim().is_empty()).count();
            if started_count >= 4 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let log_mid = fs::read_to_string(&log_file).unwrap_or_default();
    assert_eq!(
        started_count, 4,
        "expected 4 simultaneous parallel gates before barrier release, got {started_count}.\nLog:\n{log_mid}"
    );
    for slot in 1..=3 {
        assert!(
            log_mid.contains(&format!("[train slot {slot}]")),
            "missing [train slot {slot}] in log:\n{log_mid}"
        );
    }

    // Phase 2: Release barrier and verify all 5 tasks land with zero re-gating.
    fs::write(&f.release_file, "go\n").unwrap();
    let landed = f.wait_landed(5, Duration::from_secs(45));
    let log_final = fs::read_to_string(&log_file).unwrap_or_default();
    for tid in tids {
        assert!(
            landed.contains(&tid),
            "task {tid} did not land ({landed:?}).\nLog:\n{log_final}"
        );
    }
    let mut admin = postgres::Client::connect(&f.db_url, postgres::NoTls).unwrap();
    for tid in tids {
        let rows = admin
            .query(
                "select kind -> 'detail' -> 'record' ->> 'verdict' from spawn_events \
                 where session_id = 'session_control' \
                   and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' \
                   and (kind -> 'detail' -> 'record' ->> 'id')::bigint = $1",
                &[&tid],
            )
            .unwrap();
        let verdicts: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
        assert_eq!(
            verdicts,
            vec!["accepted".to_string()],
            "task {tid} must gate once with zero stale/re-gate: {verdicts:?}.\nLog:\n{log_final}"
        );
    }
    let head = git_cmd(&["--git-dir", &f.source, "rev-parse", "refs/heads/main"]);
    for (file, expected) in [
        ("a.txt", "v1"),
        ("b.txt", "v2"),
        ("c.txt", "v3"),
        ("d.txt", "v4"),
        ("e.txt", "v5"),
    ] {
        assert_eq!(
            git_cmd(&["--git-dir", &f.source, "show", &format!("{head}:{file}")]),
            expected
        );
    }
}

#[test]
fn midflight_incremental_train_attaches_late_arrivals_up_to_depth_and_lands_without_regate() {
    let f = TrainFixture::new();
    // Phase 1: Seed ONLY task w1 so it launches alone as Slot 0 (Head).
    let t1 = f.seed_task("w1", "a.txt", "v1\n");
    let log_file = f.base_dir.join("integrate-midflight.log");
    let _guard = f.spawn_integrator(&log_file);

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut started_count = 0usize;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(&f.started_file) {
            started_count = text.lines().filter(|l| !l.trim().is_empty()).count();
            if started_count >= 1 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(started_count, 1, "expected lone Head task inside barrier");

    // Phase 2: While Head (w1) is STILL running in the barrier, report 4 more disjoint tasks.
    // Exactly 3 must attach mid-flight ([train slot 1..=3]), capping at SPAWN_GATE_TRAIN_DEPTH=4.
    let t2 = f.seed_task("w2", "b.txt", "v2\n");
    let t3 = f.seed_task("w3", "c.txt", "v3\n");
    let t4 = f.seed_task("w4", "d.txt", "v4\n");
    let t5 = f.seed_task("w5", "e.txt", "v5\n");
    let tids = [t1, t2, t3, t4, t5];

    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(&f.started_file) {
            started_count = text.lines().filter(|l| !l.trim().is_empty()).count();
            if started_count >= 4 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(600));
    let started_final = fs::read_to_string(&f.started_file)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count();
    let log_mid = fs::read_to_string(&log_file).unwrap_or_default();
    assert_eq!(
        started_final, 4,
        "expected exactly 4 parallel gates (Head + 3 mid-flight, 5th capped by depth=4), got {started_final}.\nLog:\n{log_mid}"
    );
    for slot in 1..=3 {
        assert!(
            log_mid.contains(&format!("[train slot {slot}]")),
            "missing mid-flight [train slot {slot}] in log:\n{log_mid}"
        );
    }

    // Phase 3: Release barrier and verify all 5 tasks land with zero re-gating.
    fs::write(&f.release_file, "go\n").unwrap();
    let landed = f.wait_landed(5, Duration::from_secs(45));
    let log_final = fs::read_to_string(&log_file).unwrap_or_default();
    for tid in tids {
        assert!(
            landed.contains(&tid),
            "task {tid} did not land ({landed:?}).\nLog:\n{log_final}"
        );
    }
    let mut admin = postgres::Client::connect(&f.db_url, postgres::NoTls).unwrap();
    for tid in tids {
        let rows = admin
            .query(
                "select kind -> 'detail' -> 'record' ->> 'verdict' from spawn_events \
                 where session_id = 'session_control' \
                   and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' \
                   and (kind -> 'detail' -> 'record' ->> 'id')::bigint = $1",
                &[&tid],
            )
            .unwrap();
        let verdicts: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
        assert_eq!(
            verdicts,
            vec!["accepted".to_string()],
            "mid-flight task {tid} must gate once with zero stale/re-gate: {verdicts:?}.\nLog:\n{log_final}"
        );
    }
    let head = git_cmd(&["--git-dir", &f.source, "rev-parse", "refs/heads/main"]);
    for (file, expected) in [
        ("a.txt", "v1"),
        ("b.txt", "v2"),
        ("c.txt", "v3"),
        ("d.txt", "v4"),
        ("e.txt", "v5"),
    ] {
        assert_eq!(
            git_cmd(&["--git-dir", &f.source, "show", &format!("{head}:{file}")]),
            expected
        );
    }
}
