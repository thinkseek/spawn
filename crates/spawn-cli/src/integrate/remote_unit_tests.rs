#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;

use spawn_core::node_proto::codec::sha256_hex as core_sha256_hex;
use spawn_core::node_proto::grant::{Grant, JobKind};
use spawn_core::node_proto::json::OrderedMap;
use spawn_core::node_proto::result::ResultInputs;
use spawn_postgres::{FaultStrike, NodeEnroll};

use super::*;

pub(in crate::integrate) const BASE: &str = "1111111111111111111111111111111111111111";
pub(in crate::integrate) const CANDIDATE: &str = "2222222222222222222222222222222222222222";
const CONTROLLER: &str = "3333333333333333333333333333333333333333";
const SCENARIOS: &str = "4444444444444444444444444444444444444444444444444444444444444444";
pub(in crate::integrate) const SPEC_SHA: &str =
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

pub(in crate::integrate) struct Scratch(pub(in crate::integrate) PathBuf);

impl Scratch {
    pub(in crate::integrate) fn new(case: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "spawn-remote-test-{case}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        super::remove_tree(&self.0);
    }
}

pub(in crate::integrate) fn job_inputs() -> Value {
    json!({"base": BASE, "candidate": CANDIDATE, "controller": CONTROLLER,
           "scenarios_sha256": SCENARIOS, "scenario": null})
}

pub(in crate::integrate) fn meta(
    job_id: &str,
    epoch: i64,
    exit: Option<i64>,
    verdict: Option<&str>,
    stdout: &str,
    stderr: &str,
    inputs: Option<&Value>,
) -> (ResultMeta, Vec<u8>) {
    let log = [stdout.as_bytes(), stderr.as_bytes()].concat();
    let meta = ResultMeta {
        v: 1,
        job_id: job_id.to_string(),
        lease_epoch: u64::try_from(epoch).unwrap(),
        exit_code: exit,
        signal: None,
        termination: Termination::Ran,
        seconds: 42,
        verdict_raw: verdict.map(|line| format!("{line}\n")),
        stdout_bytes: stdout.len() as u64,
        log_bytes: log.len() as u64,
        log_sha256: core_sha256_hex(&log),
        truncated: None,
        inputs: inputs.map(|v| serde_json::from_value::<ResultInputs>(v.clone()).unwrap()),
        env: Some(OrderedMap(vec![
            ("host".into(), "n252-host".into()),
            ("toolchain".into(), "rustc 1.95.0 x86_64".into()),
            ("node".into(), "n252".into()),
            ("tier".into(), "tmpfs-bwrap".into()),
        ])),
        wrapper_error: None,
        agent_return: None,
        tmpfs_peak_mb: None,
    };
    (meta, log)
}

fn stored(exit: Option<i64>, verdict: Option<&str>, stdout: &str, stderr: &str) -> Stored {
    let (meta, log) = meta(
        "gate-0123456789ab-k3x9q2ma",
        1,
        exit,
        verdict,
        stdout,
        stderr,
        Some(&job_inputs()),
    );
    Stored { meta, log }
}

pub(in crate::integrate) fn verdict_on(word: &str, base: &str, candidate: &str) -> String {
    format!(
        r#"{{"v":1,"verdict":"{word}","reason":"r","base":"{base}","candidate":"{candidate}"}}"#
    )
}

fn verdict(word: &str) -> String {
    verdict_on(word, BASE, CANDIDATE)
}

fn row(judged: &Judged) -> (&'static str, bool, Option<FaultNext>) {
    (judged.evidence, judged.strike, judged.next)
}

#[test]
fn the_grant_env_is_the_gate_env_without_what_the_node_sets_or_any_database() {
    let mut gate_env: Vec<(String, String)> = gate::GATE_ENV
        .iter()
        .map(|name| ((*name).to_string(), format!("value-of-{name}")))
        .collect();
    gate_env.push((
        "SPAWN_DATABASE_URL".into(),
        ["postgres", "://", "owner@db.example/spawn"].concat(),
    ));
    gate_env.push(("ANTHROPIC_API_KEY".into(), "not-a-real-key".into()));
    gate_env.retain(|(name, _)| name != "SUPPLY_PA_DEPS");
    gate_env.push((
        "SUPPLY_PA_DEPS".into(),
        ["PostgreSQL", "://", "user@db.example/x"].concat(),
    ));
    let env = grant_env(&gate_env);
    for banned in NODE_OWNED_ENV
        .iter()
        .chain(NODE_SIZED_ENV.iter())
        .chain(LOCAL_ONLY_GATE_ENV.iter())
        .chain(&[
            "SPAWN_DATABASE_URL",
            "ANTHROPIC_API_KEY",
            "SUPPLY_PA_DEPS",
            "SPAWN_GATE_BIN",
        ])
    {
        assert!(!env.contains_key(*banned), "{banned} reaches the node");
    }
    assert!(
        env.values()
            .all(|v| !names_a_database(v) && !v.contains("not-a-real-key"))
    );
    assert!(
        env.keys()
            .all(|n| gate::GATE_ENV.contains(&n.as_str()) || GATE_FLAGS.contains(&n.as_str()))
    );
    assert_eq!(
        (env["LANG"].as_str(), env["SPAWN_GATE_MIN_FREE_GB"].as_str()),
        ("value-of-LANG", NODE_MIN_FREE_GB)
    );
    let grant = Grant {
        v: 1,
        job_id: "gate-0123456789ab-k3x9q2ma".into(),
        lease_epoch: 1,
        node_id: "a".repeat(64),
        kind: JobKind::Gate,
        expires_ms: 1,
        attempt: None,
        cost: None,
        timeout_s: None,
        inputs: None,
        env: Some(env.clone().into_iter().collect()),
        requires: None,
        artifact_urls: None,
    };
    grant.validate().unwrap();
    let bare = grant_env(&[]);
    assert_eq!((bare["LANG"].as_str(), bare.len()), ("C.UTF-8", 2));
}

#[test]
fn outcomes_and_exit_2_to_5_matrix() {
    let inputs = job_inputs();
    let judge = |s: &Stored| judge_stored(s, &inputs);
    let accepted = judge(&stored(
        Some(0),
        Some(&verdict("accepted")),
        "| gate ok\n",
        "warn\n",
    ));
    assert_eq!(row(&accepted), ("accepted", false, None));
    let said = accepted.verdict.as_ref().unwrap();
    assert!(said.accepted && said.output.contains("! warn") && said.output.contains("| gate ok"));

    let rejected = judge(&stored(Some(0), Some(&verdict("rejected")), "", ""));
    assert_eq!(row(&rejected), ("rejected", false, None));
    assert!(!rejected.verdict.unwrap().accepted);

    let other = judge(&stored(
        Some(0),
        Some(&verdict_on("accepted", BASE, &"9".repeat(40))),
        "",
        "",
    ));
    assert_eq!(
        row(&other),
        ("unequal_inputs", true, Some(FaultNext::Queued))
    );
    assert!(other.verdict.is_none() && other.stated.as_deref() == Some("accepted"));

    let mut theirs = inputs.clone();
    theirs["scenarios_sha256"] = json!("5".repeat(64));
    let (m, log) = meta(
        "gate-0123456789ab-k3x9q2ma",
        1,
        Some(0),
        Some(&verdict("accepted")),
        "",
        "",
        Some(&theirs),
    );
    let unequal = judge(&Stored { meta: m, log });
    assert_eq!(
        row(&unequal),
        ("unequal_inputs", true, Some(FaultNext::Queued))
    );
    assert!(unequal.reason.contains("scenarios_sha256"));
    let (m, log) = meta(
        "gate-0123456789ab-k3x9q2ma",
        1,
        Some(0),
        Some(&verdict("accepted")),
        "",
        "",
        None,
    );
    assert_eq!(row(&judge(&Stored { meta: m, log })).0, "unequal_inputs");
}

#[test]
fn outcomes_aborted_exit_2_to_5_and_no_room_matrix() {
    let inputs = job_inputs();
    let judge = |s: &Stored| judge_stored(s, &inputs);
    let none = judge(&stored(Some(0), None, "", ""));
    assert_eq!(row(&none), ("aborted", true, Some(FaultNext::Queued)));
    assert!(matches!(none.failure, Some(GateFailure::Aborted { .. })));
    let two = format!("{}\n{}", verdict("accepted"), verdict("rejected"));
    let slot =
        r#"{"v":1,"no_room":true,"check":"host scenario slot","waited_ms":5000,"budget":32}"#;
    for (exit, v, out, err, expected) in [
        (
            Some(0),
            Some(two.as_str()),
            "",
            "",
            ("aborted", true, Some(FaultNext::Queued)),
        ),
        (
            Some(2),
            None,
            "",
            "boom\n",
            ("aborted", true, Some(FaultNext::Queued)),
        ),
        (
            Some(3),
            None,
            "",
            "no bwrap\n",
            ("aborted", true, Some(FaultNext::Queued)),
        ),
        (
            Some(4),
            None,
            "| nothing\n",
            "",
            ("aborted", true, Some(FaultNext::Queued)),
        ),
        (
            Some(5),
            Some(slot),
            "",
            "",
            ("no_room_slot", false, Some(FaultNext::Queued)),
        ),
    ] {
        assert_eq!(row(&judge(&stored(exit, v, out, err))), expected);
    }

    let pair = "| check-x.sh exited 1, then 0 on the base: a harness error, not a verdict; \
                the gate aborts\n| stage gate aborted 12ms base: check-x.sh again \
                (unsolved needs two runs that agree)\n";
    let disagrees = judge(&stored(Some(4), None, pair, ""));
    assert_eq!(
        row(&disagrees),
        ("base_disagrees", true, Some(FaultNext::Queued))
    );
    assert!(matches!(
        disagrees.failure,
        Some(GateFailure::BaseDisagrees { .. })
    ));

    let disk = judge(&stored(
        Some(5),
        Some(
            r#"{"v":1,"no_room":true,"free_kb":10,"min_gb":8,"tmpdir":"/data01/spawn-node/w/0/t"}"#,
        ),
        "",
        "",
    ));
    assert_eq!(row(&disk), ("no_room", true, Some(FaultNext::Queued)));
    assert!(matches!(
        &disk.failure,
        Some(GateFailure::NoRoom { short: Shortfall::Disk { tmpdir, free_kb, .. }, .. })
            if tmpdir == "/data01/spawn-node/w/0/t" && *free_kb == 10
    ));
}

pub(in crate::integrate) fn store_result(results: &Path, meta: &ResultMeta, log: &[u8]) {
    let dir = results.join(format!("{}.{}", meta.job_id, meta.lease_epoch));
    std::fs::create_dir_all(&dir).unwrap();
    let mut line = meta.to_bytes();
    line.push(b'\n');
    std::fs::write(dir.join("meta.json"), line).unwrap();
    std::fs::write(dir.join("log"), log).unwrap();
}

pub(in crate::integrate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = spawn_host::test_git_command()
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub(in crate::integrate) fn repository(dir: &Path) -> (PathBuf, String, String) {
    let seed = dir.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q", "--initial-branch=main"]);
    std::fs::write(seed.join("a"), "base\n").unwrap();
    git(&seed, &["add", "a"]);
    git(&seed, &["commit", "-q", "-m", "base"]);
    let base = git(&seed, &["rev-parse", "HEAD"]);
    std::fs::write(seed.join("b"), "candidate\n").unwrap();
    git(&seed, &["add", "b"]);
    git(&seed, &["commit", "-q", "-m", "candidate"]);
    let candidate = git(&seed, &["rev-parse", "HEAD"]);
    let repo = dir.join("source.git");
    let out = spawn_host::test_git_command()
        .args(["clone", "-q", "--bare"])
        .arg(&seed)
        .arg(&repo)
        .output()
        .unwrap();
    assert!(out.status.success());
    (repo, base, candidate)
}

pub(in crate::integrate) fn controller(dir: &Path) -> PathBuf {
    let ctl = dir.join("ctl");
    for sub in ["scripts/rsi", "rsi/scenarios/sub", "web"] {
        std::fs::create_dir_all(ctl.join(sub)).unwrap();
    }
    for (rel, body) in [
        ("scripts/rsi/gate.sh", "#!/bin/sh\nexit 0\n".to_string()),
        ("rsi/scenarios/check-ok.sh", "exit 0\n".into()),
        ("rsi/scenarios/sub/001.sh", "exit 0\n".into()),
        ("web/package-lock.json", "{\"lockfileVersion\":3}\n".into()),
        ("web/package.json", "{}\n".into()),
        (
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.95.0\"\n".into(),
        ),
        (".controller", format!("{CONTROLLER}\n")),
    ] {
        std::fs::write(ctl.join(rel), body).unwrap();
    }
    ctl
}

pub(in crate::integrate) fn plant_synthetic_gate_slot(ctl: &Path) {
    let bin = ctl.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let mut bytes = elf_header(EM_X86_64, ELFCLASS64, ELFDATA2LSB);
    bytes.extend_from_slice(b"-a4-synthetic-legacy-gate-slot\n");
    let path = bin.join("spawn-gate");
    std::fs::write(&path, bytes).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn keyed_pack(artifacts: &Artifacts, ctl: &Path, at: &Path) -> (String, Published) {
    let scenarios = ctl.join("rsi/scenarios");
    let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
    let key = controller_pack_key(ctl, CONTROLLER, &scenarios, at, &digest).unwrap();
    let published = artifacts
        .controller_pack(ctl, &scenarios, at, Some(&key), &|| false)
        .unwrap()
        .published;
    (key, published)
}

#[test]
fn a_controller_entry_that_is_a_symlink_is_refused_never_followed() {
    let dir = Scratch::new("ctl-links");
    let outside = dir.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let secret = b"{\"outside\":true}\n";
    std::fs::write(outside.join("package-lock.json"), secret).unwrap();
    std::fs::write(
        outside.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"9.9.9\"\n",
    )
    .unwrap();
    let (outside_hex, _) = hash_reader(&mut &secret[..]).unwrap();
    let outside_digest = Digest::parse(&format!("sha256:{outside_hex}")).unwrap();
    let artifacts = Artifacts::new(dir.0.join("artifacts"));
    let at = Path::new("rsi/scenarios");
    let refused = |ctl: &Path, what: &str| {
        let scenarios = ctl.join("rsi/scenarios");
        assert!(web_lock(ctl).expect_err(what).contains("symbolic link"));
        assert!(open_web_lock(ctl).is_err());
        assert!(open_regular_within(ctl, &WEB_LOCKS[0].1).is_err());
        assert!(controller_pack_key(ctl, CONTROLLER, &scenarios, at, "d").is_err());
        assert!(
            artifacts
                .controller_pack(ctl, &scenarios, at, None, &|| false)
                .is_err()
        );
    };
    let ctl = controller(&dir.0.join("lockfile"));
    std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
    std::os::unix::fs::symlink(
        outside.join("package-lock.json"),
        ctl.join("web/package-lock.json"),
    )
    .unwrap();
    refused(&ctl, "symlinked lockfile");

    let ctl = controller(&dir.0.join("web-dir"));
    std::fs::remove_dir_all(ctl.join("web")).unwrap();
    std::os::unix::fs::symlink(&outside, ctl.join("web")).unwrap();
    refused(&ctl, "symlinked web/");

    let ctl = controller(&dir.0.join("toolchain"));
    std::fs::remove_file(ctl.join("rust-toolchain.toml")).unwrap();
    std::os::unix::fs::symlink(
        outside.join("rust-toolchain.toml"),
        ctl.join("rust-toolchain.toml"),
    )
    .unwrap();
    assert!(
        toolchain_channel(&ctl)
            .unwrap_err()
            .contains("symbolic link")
    );

    let ctl = controller(&dir.0.join("scripts"));
    std::fs::remove_dir_all(ctl.join("scripts")).unwrap();
    std::os::unix::fs::symlink(&outside, ctl.join("scripts")).unwrap();
    let scenarios = ctl.join("rsi/scenarios");
    assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, "d").is_err());
    assert!(
        artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .is_err()
    );

    let ctl = controller(&dir.0.join("lock-dir"));
    std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
    std::fs::create_dir(ctl.join("web/package-lock.json")).unwrap();
    assert!(
        open_regular_within(&ctl, &WEB_LOCKS[0].1).is_err_and(|e| e.contains("not a regular file"))
    );
    assert!(
        open_web_lock(&ctl)
            .unwrap_err()
            .contains("not a regular file")
    );
    assert!(!artifacts.path_of(&outside_digest).exists());
}

pub(in crate::integrate) struct Ledger {
    pub(in crate::integrate) store: std::sync::Arc<PostgresStore>,
    seqs: RefCell<HashMap<String, i64>>,
    schema: spawn_postgres::testing::TestSchema,
}

impl Ledger {
    pub(in crate::integrate) fn new(case: &str) -> Self {
        let schema = spawn_postgres::testing::TestSchema::new(case);
        let store = schema.store();
        Self {
            store: std::sync::Arc::new(store),
            seqs: RefCell::new(HashMap::new()),
            schema,
        }
    }

    fn boot() -> &'static str {
        "00000000000000018796a5b4c3d2e1f0"
    }

    pub(in crate::integrate) fn enroll(&self, name: &str, seed: u8, holds: &Value) -> String {
        let spec = json!({"v": 1, "name": name, "holds": holds});
        let (token, pubkey) = ([seed; 32], [seed.wrapping_add(100); 32]);
        self.store
            .node_enroll_token(name, None, &token, 600_000)
            .unwrap();
        let enrolled = self
            .store
            .node_gw_enroll(
                &NodeEnroll {
                    token_sha256: &token,
                    pubkey: &pubkey,
                    boot_id: Self::boot(),
                    spec_sha256: SPEC_SHA,
                    spec: &spec,
                },
                |ans| ans["ok"] == true,
            )
            .unwrap();
        assert!(enrolled.committed, "{}", enrolled.answer);
        enrolled.answer["node_id"].as_str().unwrap().to_string()
    }

    pub(in crate::integrate) fn beat(&self, node: &str) -> Vec<(String, i64)> {
        let seq = {
            let mut seqs = self.seqs.borrow_mut();
            let s = seqs.entry(node.to_string()).or_insert(0);
            *s += 1;
            *s
        };
        let body = json!({
            "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
            "capacities": {"gate_sandbox": {"free": 4, "total": 4}},
            "tmpfs_budget_mb": {"free": 262_144, "total": 262_144},
            "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer",
        });
        self.store
            .node_gw_beat(node, Self::boot(), seq, &body, |_| true)
            .unwrap()
            .answer["grants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| {
                (
                    g["job_id"].as_str().unwrap().to_string(),
                    g["lease_epoch"].as_i64().unwrap(),
                )
            })
            .collect()
    }

    pub(in crate::integrate) fn complete(
        &self,
        results: &Path,
        node: &str,
        meta: &ResultMeta,
        log: &[u8],
    ) {
        store_result(results, meta, log);
        let line = meta.to_bytes();
        let mut result = serde_json::to_value(meta).unwrap();
        result["result_sha256"] = json!(core_sha256_hex(&line));
        result["log_bytes"] = json!(meta.log_bytes.to_string());
        let done = self
            .store
            .node_gw_result(
                node,
                &meta.job_id,
                i64::try_from(meta.lease_epoch).unwrap(),
                &result,
                |_| true,
            )
            .unwrap();
        assert!(done.answer, "{} completes", meta.job_id);
    }

    pub(in crate::integrate) fn strikes(&self, name: &str) -> (i32, bool) {
        let node = self.store.node_v1(name).unwrap().unwrap();
        (node.host_fault_strikes, node.degraded)
    }

    pub(in crate::integrate) fn admin(&self) -> postgres::Client {
        let mut client = postgres::Client::connect(self.schema.url(), postgres::NoTls).unwrap();
        client
            .batch_execute(&format!("set search_path to {}", self.schema))
            .unwrap();
        client
    }

    pub(in crate::integrate) fn records(&self, kind: &str) -> Vec<Value> {
        self.admin()
            .query(
                "select kind #> '{detail,record}' from spawn_events
                 where kind #>> '{detail,record,type}' = $1 order by id",
                &[&kind],
            )
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }
}

const JUDGING: &str = "0123456789ab0123456789abcdef";

fn gate_job(judging: &str) -> GateJob {
    GateJob {
        kind: RemoteJobKind::Gate,
        job_id: job_id("gate", CANDIDATE),
        judging_id: Some(judging.to_string()),
        task_id: Some(7),
        priority: None,
        repo: "spawn".into(),
        inputs: job_inputs(),
        env: grant_env(&[]),
        artifacts: Vec::new(),
        requires: BTreeMap::from([("pg".to_string(), "16".to_string())]),
        required_labels: Vec::new(),
    }
}

fn run_on(
    ledger: &Ledger,
    results: &Path,
    node: &str,
    job: &str,
    exit: Option<i64>,
    verdict: Option<&str>,
) -> (Judged, Option<FaultOutcome>) {
    let epoch = ledger
        .beat(node)
        .into_iter()
        .find(|(id, _)| id == job)
        .unwrap()
        .1;
    assert_eq!(
        step(&ledger.store, job, Instant::now(), DEFAULT_QUEUE_WAIT).unwrap(),
        Waited::Leased(epoch)
    );
    let (m, log) = meta(
        job,
        epoch,
        exit,
        verdict,
        "| out\n",
        "err\n",
        Some(&job_inputs()),
    );
    ledger.complete(results, node, &m, &log);
    let Waited::Completed(row) =
        step(&ledger.store, job, Instant::now(), DEFAULT_QUEUE_WAIT).unwrap()
    else {
        panic!("{job} not completed");
    };
    let stored = read_stored(results, job, row.lease_epoch).unwrap();
    let judged = judge_stored(&stored, &job_inputs());
    let outcome = settle(&ledger.store, &row, &judged).unwrap().fault();
    (judged, outcome)
}

#[test]
fn remote_outcomes_on_the_ledger_strike_exclude_and_degrade() {
    let ledger = Ledger::new("remote_strikes");
    let results = Scratch::new("strikes-results");
    let node = ledger.enroll("n252", 1, &json!({"pg": "16"}));

    let room = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
    let (judged, outcome) = run_on(&ledger, &results.0, &node, &room, Some(5), None);
    assert_eq!(row(&judged), ("aborted", true, Some(FaultNext::Queued)));
    assert!(matches!(judged.failure, Some(GateFailure::Aborted { .. })));
    assert_eq!(outcome.unwrap().strike(), FaultStrike::new(1));
    assert_eq!(
        ledger.store.remote_job(&room).unwrap().unwrap().state(),
        RemoteJobState::Queued
    );

    let two = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
    let (_, outcome) = run_on(&ledger, &results.0, &node, &two, Some(2), None);
    assert_eq!(outcome.unwrap().strike(), FaultStrike::new(2));
    let job = ledger.store.remote_job(&two).unwrap().unwrap();
    assert_eq!(
        (job.state(), job.excluded_nodes),
        (RemoteJobState::Queued, vec![node.clone()])
    );
    let three = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
    let (_, outcome) = run_on(&ledger, &results.0, &node, &three, Some(3), None);
    assert_eq!(
        outcome.unwrap(),
        FaultOutcome::Applied {
            next: FaultNext::Queued,
            poison: false,
            strike: FaultStrike::new(3),
        }
    );
    assert_eq!(ledger.strikes("n252"), (3, true));
    enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
    assert!(ledger.beat(&node).is_empty());
    assert!(
        ledger
            .store
            .node_admin("n252", spawn_postgres::NodeAction::Undrain)
            .unwrap()
    );
    assert_eq!(ledger.strikes("n252"), (0, false));

    let faults = ledger.records("remote_job.host_fault");
    assert_eq!(faults.len(), 3);
    for rec in faults.iter().chain(&ledger.records("remote_job.completed")) {
        assert!(rec.get("judging").is_none() && rec["proto"] == "node-v1");
    }
    for kind in ["task.gated", "task.halted", "task.shadow_gated"] {
        assert!(ledger.records(kind).is_empty(), "{kind}");
    }
}

#[test]
fn a_job_no_node_leases_in_time_is_taken_back_by_the_primary() {
    let ledger = Ledger::new("remote_take_local");
    let job = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
    assert_eq!(
        step(&ledger.store, &job, Instant::now(), Duration::from_secs(30)).unwrap(),
        Waited::Queued
    );
    assert_eq!(
        wait_for_lease(
            &ledger.store,
            &job,
            Duration::from_millis(300),
            Duration::from_millis(50)
        )
        .unwrap(),
        Waited::TakenLocal
    );
    assert_eq!(
        ledger.store.remote_job(&job).unwrap().unwrap().state(),
        RemoteJobState::FallbackLocal
    );
    assert_eq!(
        step(&ledger.store, &job, Instant::now(), Duration::ZERO).unwrap(),
        Waited::Ended(Some(RemoteJobState::FallbackLocal))
    );
    let node = ledger.enroll("n1", 3, &json!({"pg": "16"}));
    let leased = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
    let grants = ledger.beat(&node);
    assert_eq!(grants.len(), 1);
    assert_eq!(
        wait_for_lease(&ledger.store, &leased, Duration::ZERO, Duration::ZERO).unwrap(),
        Waited::Leased(grants[0].1)
    );
    assert_eq!(
        step(
            &ledger.store,
            "no-such-job-0000",
            Instant::now(),
            Duration::ZERO
        )
        .unwrap(),
        Waited::Ended(None)
    );
    assert_eq!(sweep(&ledger.store).unwrap().fenced, 0);
}

#[test]
fn a_remote_required_judging_no_node_takes_is_refused_never_local() {
    let ledger = Ledger::new("remote_required");
    let dir = Scratch::new("remote-required");
    let primary = |fallback: Fallback| {
        Primary::new(
            PrimarySettings {
                fallback,
                believe_reject: false,
                spool: Spool::Shared {
                    artifacts: dir.0.join("artifacts"),
                    results: dir.0.join("results"),
                },
                cargo_home: dir.0.join("cargo"),
                queue_wait: Duration::from_millis(200),
                every: Duration::from_millis(20),
                limit: Duration::from_mins(1),
            },
            dir.0.join("work"),
        )
    };
    let scenarios = dir.0.join("scenarios");
    std::fs::create_dir_all(&scenarios).unwrap();
    let request = PrimaryRequest {
        task: Some(7),
        whose: "task 7".to_string(),
        priority: None,
        prefix: "gate",
        judging_id: Some(JUDGING.to_string()),
        repo: &dir.0,
        base: BASE,
        candidate: CANDIDATE,
        scenarios: &scenarios,
        scenario: None,
        gate_env: &[],
        test_database: false,
        d6_border: None,
        required_labels: &[],
    };
    let never = || false;
    assert!(matches!(
        primary(Fallback::RemoteRequired).judge(&ledger.store, &request, &never),
        PrimaryOutcome::Refused {
            why,
            gate_ms: 0,
            class: RefusalClass::ControllerPack {},
            ..
        } if why.contains("not queued")
    ));
    assert!(matches!(
        primary(Fallback::FallbackLocal).judge(&ledger.store, &request, &never),
        PrimaryOutcome::Local { gate_ms: 0, .. }
    ));
    let remote_required = primary(Fallback::RemoteRequired);
    let job = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
    let followed =
        remote_required.follow(&ledger.store, "task 7", &job, &job_inputs(), false, &never);
    assert!(matches!(
        remote_required.settings.fallback.apply(followed),
        PrimaryOutcome::Refused {
            why,
            gate_ms: 0,
            class: RefusalClass::Transient {},
            ..
        } if why.contains("taken back")
    ));
    assert_eq!(
        ledger.store.remote_job(&job).unwrap().unwrap().state(),
        RemoteJobState::FallbackLocal
    );
}

#[test]
fn controller_pack_refusal_class_contracts() {
    let pack_failure = refusal_failure(
        "not queued for a node: controller pack for /c carries no gate binary",
        String::new(),
        RefusalClass::ControllerPack {},
    );
    assert!(
        matches!(
            &pack_failure,
            GateFailure::CannotJudge {
                scenario,
                log,
                load_sensitive,
            } if scenario == CONTROLLER_PACK_SCENARIO
                && log.contains("carries no gate binary")
                && load_sensitive.is_empty()
        ),
        "{pack_failure:?}"
    );
    let transient = refusal_failure(
        "no node leased gate-1 within 30 s: taken back",
        "tail".to_string(),
        RefusalClass::Transient {},
    );
    assert!(
        matches!(
            &transient,
            GateFailure::Aborted { reason, log }
                if reason.contains("taken back") && log == "tail"
        ),
        "{transient:?}"
    );
}

#[test]
fn remote_attempt_gate_ms_contracts() {
    let make_row = |leased_at_ms: Option<i64>, finished_at_ms: i64| RemoteJob {
        job_id: "gate-1".to_string(),
        cell_id: "default".to_string(),
        kind: RemoteJobKind::Gate,
        priority: 0,
        judging_id: None,
        mission_id: None,
        task_id: Some(1),
        spec: json!({}),
        requires: json!({}),
        cost: json!({}),
        base_commit: None,
        attended_on: None,
        excluded_nodes: Vec::new(),
        fault_nodes: Vec::new(),
        lease_epoch: 1,
        attempts: 1,
        max_attempts: 3,
        enqueued_at_ms: 1000,
        progress: RemoteJobProgress::Completed {
            node_id: "node-1".to_string(),
            leased_at_ms,
            completion: spawn_postgres::RemoteJobResult {
                finished_at_ms,
                exit_code: Some(6),
                result: json!({}),
                result_sha256: "0".repeat(64),
                log_sha256: "0".repeat(64),
                log_bytes: 0,
            },
        },
    };
    let make_stored = |seconds: u64| Stored {
        meta: ResultMeta {
            v: 1,
            job_id: "gate-1".to_string(),
            lease_epoch: 1,
            exit_code: Some(6),
            signal: None,
            termination: Termination::Ran,
            seconds,
            verdict_raw: None,
            stdout_bytes: 0,
            log_bytes: 0,
            log_sha256: spawn_core::node_proto::codec::EMPTY_SHA256.to_string(),
            truncated: None,
            inputs: None,
            env: None,
            wrapper_error: None,
            agent_return: None,
            tmpfs_peak_mb: None,
        },
        log: Vec::new(),
    };
    // Row lease-to-finish ms takes precedence when > 0.
    assert_eq!(
        remote_attempt_gate_ms(&make_row(Some(10_000), 614_321), Some(&make_stored(604))),
        604_321
    );
    // Falls back to meta.seconds * 1000 when leased_at_ms is absent or instant.
    assert_eq!(
        remote_attempt_gate_ms(&make_row(None, 614_321), Some(&make_stored(971))),
        971_000
    );
    assert_eq!(
        remote_attempt_gate_ms(&make_row(Some(5000), 5000), Some(&make_stored(42))),
        42_000
    );
    // Still returns row ms when stored result could not be read.
    assert_eq!(
        remote_attempt_gate_ms(&make_row(Some(10_000), 25_500), None),
        15_500
    );
    // Returns 0 when neither source has elapsed time.
    assert_eq!(remote_attempt_gate_ms(&make_row(None, 10_000), None), 0);
}

fn elf_header(machine: u16, class: u8, data: u8) -> Vec<u8> {
    let mut h = vec![0u8; GATE_HEADER_PROBE];
    h[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    h[4] = class;
    h[5] = data;
    h[18..20].copy_from_slice(&machine.to_le_bytes());
    h
}

fn plant_v4_gate_set(ctl: &Path) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    std::fs::create_dir_all(ctl.join("bin")).unwrap();
    std::fs::create_dir_all(ctl.join("deploy/gate")).unwrap();
    let make = |mach: u16, tag: &[u8]| [elf_header(mach, 2, 1), tag.to_vec()].concat();
    let legacy = make(62, b"-cr2-key-v4-legacy-slot-7f3a9c\n");
    let x86 = make(62, b"-cr2-key-v4-x86_64-slot-8b2d1e\n");
    let arm = make(183, b"-cr2-key-v4-aarch64-slot-9c4f07\n");
    let (x86_sha, x86_size) = hash_reader(&mut &x86[..]).unwrap();
    let (arm_sha, arm_size) = hash_reader(&mut &arm[..]).unwrap();
    let manifest_bytes = cr2_pin_manifest(&x86_sha, x86_size, &arm_sha, arm_size);
    for (rel, bytes, mode) in [
        ("bin/spawn-gate", &legacy[..], 0o755),
        ("bin/spawn-gate-linux-x86_64", &x86[..], 0o755),
        ("bin/spawn-gate-linux-aarch64", &arm[..], 0o755),
        ("deploy/gate/pin-manifest.json", &manifest_bytes[..], 0o644),
    ] {
        let p = ctl.join(rel);
        std::fs::write(&p, bytes).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    (legacy, x86, arm, manifest_bytes)
}

fn assert_pack_entries(pack_path: &Path, expected: &[(&str, &str, &[u8])]) {
    let out = Command::new("tar")
        .args(["--numeric-owner", "-tvf"])
        .arg(pack_path)
        .output()
        .unwrap();
    assert!(out.status.success());
    let listing: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    for &(member, mode_prefix, bytes) in expected {
        let line = listing
            .iter()
            .find(|l| l.split_whitespace().last() == Some(member))
            .unwrap();
        assert!(line.starts_with(mode_prefix), "{member}: {line}");
        let ext = Command::new("tar")
            .args(["-xOf"])
            .arg(pack_path)
            .arg(member)
            .output()
            .unwrap();
        assert!(ext.status.success() && ext.stdout == bytes, "{member}");
    }
}

#[test]
fn controller_pack_key_v4_covers_all_three_gate_slots_and_manifest() {
    let dir = Scratch::new("gate-slots-key-v4");
    let ctl = controller(&dir.0);
    let artifacts = Artifacts::new(dir.0.join("artifacts"));
    let (at, scenarios) = (Path::new("rsi/scenarios"), ctl.join("rsi/scenarios"));
    let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
    let key_of = || controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest).unwrap();

    let key_absent = key_of();
    assert_eq!(key_absent.len(), 64);
    let bare_err = artifacts
        .controller_pack(&ctl, &scenarios, at, None, &|| false)
        .unwrap_err();
    assert!(bare_err.contains("carries no gate binary"));
    for slot in [
        "bin/spawn-gate",
        "bin/spawn-gate-linux-x86_64",
        "bin/spawn-gate-linux-aarch64",
    ] {
        assert!(bare_err.contains(slot), "{slot}: {bare_err}");
    }

    let (legacy_bytes, x86_bytes, arm_bytes, manifest_bytes) = plant_v4_gate_set(&ctl);
    let key_all = key_of();
    assert_ne!(key_all, key_absent);
    assert_ne!(
        key_all,
        controller_pack_key_legacy_v3(&ctl, CONTROLLER, &scenarios, at, &digest).unwrap()
    );
    let (key_packed, published) = keyed_pack(&artifacts, &ctl, at);
    assert_eq!(key_packed, key_all);
    assert_pack_entries(
        &artifacts.path_of(&published.digest),
        &[
            ("bin/spawn-gate", "-rwxr-xr-x", &legacy_bytes),
            ("bin/spawn-gate-linux-x86_64", "-rwxr-xr-x", &x86_bytes),
            ("bin/spawn-gate-linux-aarch64", "-rwxr-xr-x", &arm_bytes),
            (
                "deploy/gate/pin-manifest.json",
                "-rw-r--r--",
                &manifest_bytes,
            ),
        ],
    );

    let (bin, manifest) = (ctl.join("bin"), ctl.join("deploy/gate/pin-manifest.json"));
    for (path, mutated, orig) in [
        (
            bin.join("spawn-gate"),
            &b"#!/bin/sh\necho legacy-changed\n"[..],
            &legacy_bytes[..],
        ),
        (
            bin.join("spawn-gate-linux-aarch64"),
            b"#!/bin/sh\necho arm-changed\n",
            &arm_bytes[..],
        ),
        (
            manifest.clone(),
            br#"{"schema":1,"version":"v0.2.0"}"#,
            &manifest_bytes[..],
        ),
    ] {
        std::fs::write(&path, mutated).unwrap();
        assert_ne!(key_of(), key_all);
        std::fs::write(&path, orig).unwrap();
        assert_eq!(key_of(), key_all);
    }
    let x86_path = bin.join("spawn-gate-linux-x86_64");
    std::fs::set_permissions(&x86_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_ne!(key_of(), key_all);
    std::fs::set_permissions(&x86_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(key_of(), key_all);

    let arm_path = bin.join("spawn-gate-linux-aarch64");
    std::fs::remove_file(&arm_path).unwrap();
    assert_ne!(key_of(), key_all);
    std::fs::write(&arm_path, &arm_bytes).unwrap();
    std::fs::set_permissions(&arm_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(key_of(), key_all);

    for rel in [
        "bin/spawn-gate",
        "bin/spawn-gate-linux-x86_64",
        "bin/spawn-gate-linux-aarch64",
        "deploy/gate/pin-manifest.json",
    ] {
        std::fs::remove_file(ctl.join(rel)).unwrap();
    }
    assert_eq!(key_of(), key_absent);

    for (target, link) in [
        (dir.0.join("outside-gate-arm"), arm_path),
        (dir.0.join("outside-manifest"), manifest),
    ] {
        std::os::unix::fs::symlink(target, &link).unwrap();
        assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest).is_err());
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, None, &|| false)
                .is_err()
        );
        std::fs::remove_file(&link).unwrap();
    }
}

const CR2_SYNTH_X86_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CR2_SYNTH_ARM_SHA: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn cr2_pin_manifest(x86_sha: &str, x86_size: u64, arm_sha: &str, arm_size: u64) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "repo": "thinkseek/spawn-gate",
        "version": "v0.3.0",
        "release_url": "https://github.com/thinkseek/spawn-gate/releases/tag/v0.3.0",
        "commit_sha": "ca45fbf026bb5eb2c70bd2e63b9a6fa81bb69ae6",
        "tag_object_sha": "c15794339b58ec0ffa97a5c67b2f13f10743f9ff",
        "linking": "static-musl",
        "assets": {
            "linux-x86_64": {
                "spawn-gate": { "sha256": x86_sha, "size": x86_size },
                "spawn-check": { "sha256": "3fb703e2b8a367d76c70def2d3e792a362c168981981f7d9eaf46f9fd5e736fa", "size": 3_730_648u64 }
            },
            "linux-aarch64": {
                "spawn-gate": { "sha256": arm_sha, "size": arm_size },
                "spawn-check": { "sha256": "4e1c308983c118926585de3409f8ab468b886710d7a1d2a8548fc629c9189b4c", "size": 3_289_072u64 }
            }
        }
    }))
    .unwrap()
}

#[test]
fn gate_targets_pin_manifest_and_rc8_env_compat() {
    for (machine, arch, arch_str) in [
        (EM_X86_64, GateTargetArch::X86_64, "x86_64"),
        (EM_AARCH64, GateTargetArch::Aarch64, "aarch64"),
    ] {
        let t = parse_packed_gate_target(&elf_header(machine, ELFCLASS64, ELFDATA2LSB)).unwrap();
        assert_eq!(
            t,
            PackedGateTarget {
                os: GateTargetOs::Linux,
                arch
            }
        );
        let req = gate_target_requires(t);
        assert_eq!(
            (req["os"].as_str(), req["arch"].as_str()),
            ("linux", arch_str)
        );
    }

    let good = cr2_pin_manifest(
        "aafb3ee2573759f39c0e0364b3b6d3869f7b2cdbdad2e164c73e9a03bc0c7053",
        4_604_368,
        "e4c3de9d8bb6748dcf5c555712ec8e5c0925408e338687c9584ca28223da0425",
        4_105_192,
    );
    let pins = parse_gate_pin_manifest(&good).unwrap();
    let live = parse_gate_pin_manifest(include_bytes!("../../../../deploy/gate/pin-manifest.json"))
        .expect("repo deploy/gate/pin-manifest.json must match remote.rs pin");
    assert_eq!(live.len(), 2);
    let x86 = &pins[&GateTargetArch::X86_64];
    assert_eq!(
        x86.sha256,
        "aafb3ee2573759f39c0e0364b3b6d3869f7b2cdbdad2e164c73e9a03bc0c7053"
    );
    assert_eq!(
        (x86.size, pins[&GateTargetArch::Aarch64].size),
        (4_604_368, 4_105_192)
    );
    for (raw, needle) in [
        (b"not json".to_vec(), "not valid JSON"),
        (
            br#"{"schema":1}"#.to_vec(),
            "top-level keys must be exactly",
        ),
        (
            br#"{"assets":{}}"#.to_vec(),
            "top-level keys must be exactly",
        ),
        (
            cr2_pin_manifest(&"A".repeat(64), 1, CR2_SYNTH_ARM_SHA, 2),
            "64 lowercase hex characters",
        ),
        (
            cr2_pin_manifest("deadbeef", 1, CR2_SYNTH_ARM_SHA, 2),
            "64 lowercase hex characters",
        ),
        (
            cr2_pin_manifest(CR2_SYNTH_X86_SHA, 0, CR2_SYNTH_ARM_SHA, 2),
            "size must be positive",
        ),
    ] {
        assert!(
            parse_gate_pin_manifest(&raw).unwrap_err().contains(needle),
            "{needle}"
        );
    }
}

#[test]
fn gate_rc8_env_compat_and_missing_bin_diagnostic() {
    let sample = vec![
        (
            "SPAWN_GATE_IMPACTED_CRATES".into(),
            "spawn-cli,spawn-postgres".into(),
        ),
        ("LANG".into(), "C.UTF-8".into()),
    ];
    let old = grant_env_compat(&sample, false);
    assert!(!old.contains_key("SPAWN_GATE_IMPACTED_CRATES"));
    assert_eq!(old.get("LANG").map(String::as_str), Some("C.UTF-8"));
    assert!(old.contains_key("SPAWN_GATE_MIN_FREE_GB"));
    assert_eq!(
        grant_env_compat(&sample, true)
            .get("SPAWN_GATE_IMPACTED_CRATES")
            .map(String::as_str),
        Some("spawn-cli,spawn-postgres")
    );
    let enabled = |v: Option<&str>| {
        new_node_gate_env_enabled(move |n| {
            (n == NEW_NODE_GATE_ENV_SWITCH)
                .then(|| v.map(str::to_string))
                .flatten()
        })
    };
    assert!(enabled(Some("1")) && enabled(Some(" 1 ")));
    for off in [Some("0"), Some("yes"), Some(""), None] {
        assert!(!enabled(off));
    }
    let msg = controller_gate_bin_missing_diagnostic(Path::new(
        "/data01/spawn-rsi/controllers/spawn-deadbeef",
    ));
    for needle in [
        "bin/spawn-gate",
        "bin/spawn-gate-linux-x86_64",
        "bin/spawn-gate-linux-aarch64",
        "exit 3",
        "deploy/controller.sh build",
        "gate-fetch.sh",
        "SPAWN_GATE_BIN",
        "spawn-deadbeef",
    ] {
        assert!(msg.contains(needle), "{needle}: {msg}");
    }
}

#[test]
fn adaptive_gate_tmpfs_mb_scales_small_repos_and_preserves_large_headroom() {
    let s = |peak_mb, requested_mb, overflowed| GateTmpfsSample {
        peak_mb,
        requested_mb,
        overflowed,
    };
    assert_eq!(adaptive_gate_tmpfs_mb(&[]), ADAPTIVE_TMPFS_DEFAULT_MB);
    // Small repo (e.g. PA peaking at ~283 MiB) fits inside 4 GiB usable -> 4 GiB grant.
    assert_eq!(
        adaptive_gate_tmpfs_mb(&[s(Some(283), 24_576, false)]),
        4_096
    );
    // Repo peaking at 2023 MiB needs 4779 MiB usable (>4 GiB) -> adds 4 GiB host headroom
    // -> 12 GiB grant (8 GiB mounted usable), never the 8 GiB dead-zone (4 GiB mounted).
    assert_eq!(
        adaptive_gate_tmpfs_mb(&[s(Some(2_023), 8_192, false)]),
        12_288
    );
    // Medium repo (5 GiB peak) needs 9250 MiB usable -> +4 GiB headroom -> 16 GiB grant (12 GiB mounted).
    assert_eq!(
        adaptive_gate_tmpfs_mb(&[s(Some(5_000), 16_384, false)]),
        16_384
    );
    // Large repo (Spawn peaking at 55 GiB) needs 86538 MiB usable -> +4 GiB headroom -> 92 GiB grant.
    assert_eq!(
        adaptive_gate_tmpfs_mb(&[s(Some(55_000), 81_920, false)]),
        94_208
    );
    // Overflow escalates mounted usable MiB by 1.5x (strictly past the 4 GiB == 8 GiB dead-zone).
    assert_eq!(adaptive_gate_tmpfs_mb(&[s(None, 4_096, true)]), 12_288);
    assert_eq!(adaptive_gate_tmpfs_mb(&[s(None, 8_192, true)]), 12_288);
    assert_eq!(adaptive_gate_tmpfs_mb(&[s(None, 12_288, true)]), 16_384);
    assert_eq!(adaptive_gate_tmpfs_mb(&[s(None, 16_384, true)]), 24_576);
    // Fleet-advertised l0_headroom_mb (e.g. 8 GiB) shifts grant without magic constants.
    assert_eq!(
        adaptive_gate_tmpfs_mb_for(&[s(Some(5_000), 16_384, false)], 8_192),
        20_480
    );
    // L1 spill reporting real peak jumps straight to peak-derived grant in 1 step.
    assert_eq!(
        adaptive_gate_tmpfs_mb_for(&[s(Some(22_528), 12_288, true)], 4_096),
        49_152
    );
    // Ceiling clamp holds.
    assert_eq!(
        adaptive_gate_tmpfs_mb(&[s(Some(300_000), 262_144, false)]),
        ADAPTIVE_TMPFS_CEILING_MB
    );

    // GateJob::spec_with_tmpfs_mb must keep SPAWN_GATE_MIN_FREE_GB below tmpfs_mb
    // so small-repo 4 GiB / 8 GiB grants never trigger spawn-node `floor_over_cap`.
    let job = GateJob {
        job_id: "gate-test-0001".to_string(),
        kind: RemoteJobKind::Gate,
        judging_id: None,
        task_id: None,
        priority: None,
        repo: "pa".to_string(),
        inputs: json!({"base": "0".repeat(40)}),
        env: grant_env(&[]),
        artifacts: Vec::new(),
        requires: BTreeMap::new(),
        required_labels: Vec::new(),
    };
    for (tmpfs_mb, want_floor) in [
        (4_096, "2"),
        (8_192, "2"),
        (12_288, "4"),
        (16_384, "6"),
        (20_480, "8"),
        (81_920, "8"),
    ] {
        let spec = job.spec_with_tmpfs_mb(tmpfs_mb);
        assert_eq!(
            spec.spec["env"]["SPAWN_GATE_MIN_FREE_GB"].as_str(),
            Some(want_floor),
            "tmpfs_mb={tmpfs_mb}"
        );
    }
}

fn complete_gate_job(
    ledger: &Ledger,
    results: &std::path::Path,
    node: &str,
    seed: u8,
    exit: Option<i64>,
    verdict: Option<&str>,
) -> (String, String) {
    let node = ledger.enroll(node, seed, &json!({"pg": "16"}));
    let job = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
    let epoch = ledger
        .beat(&node)
        .into_iter()
        .find(|(id, _)| *id == job)
        .expect("grant")
        .1;
    let (m, log) = meta(
        &job,
        epoch,
        exit,
        verdict,
        "| out\n",
        "err\n",
        Some(&job_inputs()),
    );
    ledger.complete(results, &node, &m, &log);
    let db_node: Option<String> = ledger
        .admin()
        .query_one(
            "select node_id from spawn_remote_jobs where job_id = $1",
            &[&job],
        )
        .unwrap()
        .get(0);
    (job, db_node.expect("node id"))
}

fn primary_for(results: &std::path::Path, dir: &Scratch) -> Primary {
    Primary::new(
        PrimarySettings {
            fallback: Fallback::RemoteRequired,
            believe_reject: true,
            spool: Spool::Shared {
                artifacts: dir.0.join("artifacts"),
                results: results.to_path_buf(),
            },
            cargo_home: dir.0.join("cargo"),
            queue_wait: Duration::from_secs(1),
            every: Duration::from_millis(5),
            limit: Duration::from_secs(5),
        },
        dir.0.join("work"),
    )
}

#[test]
fn remote_settlement_not_applied_is_never_believed() {
    {
        let ledger = Ledger::new("remote_settle_valid_unapplied");
        let results = Scratch::new("settle-valid-results");
        let (job, node_id) = complete_gate_job(
            &ledger,
            &results.0,
            "n1",
            1,
            Some(0),
            Some(&verdict("accepted")),
        );
        ledger
            .admin()
            .execute(
                "update spawn_remote_jobs set excluded_nodes = array[$2] where job_id = $1",
                &[&job, &node_id],
            )
            .unwrap();
        let dir = Scratch::new("settle-valid-primary");
        let primary = primary_for(&results.0, &dir);
        let outcome = primary.follow(&ledger.store, "task 7", &job, &job_inputs(), false, &|| {
            false
        });
        assert!(
            matches!(outcome, PrimaryOutcome::Local { ref why, .. } if why.contains("not believed")),
            "{outcome:?}"
        );
        assert!(!matches!(outcome, PrimaryOutcome::Believed(_)));
    }
    {
        let ledger = Ledger::new("remote_settle_fault_not_applied");
        let results = Scratch::new("settle-fault-results");
        let fault = json!({
            "v": 1, "host_fault": true, "scenario": "056.sh", "on": "base",
            "runs": "2", "reason": "056.sh exited 2 on the base",
            "base": BASE, "candidate": CANDIDATE,
        })
        .to_string();
        let (job, node_id) = complete_gate_job(&ledger, &results.0, "n1", 2, Some(6), Some(&fault));
        ledger
            .admin()
            .execute(
                "update spawn_remote_jobs set excluded_nodes = array[$2] where job_id = $1",
                &[&job, &node_id],
            )
            .unwrap();
        let dir = Scratch::new("settle-fault-primary");
        let primary = primary_for(&results.0, &dir);
        let outcome = primary.follow(&ledger.store, "task 7", &job, &job_inputs(), false, &|| {
            false
        });
        assert!(
            matches!(outcome, PrimaryOutcome::Local { ref why, .. } if why.contains("not believed")),
            "{outcome:?}"
        );
        assert!(!matches!(outcome, PrimaryOutcome::Unjudged(_)));
    }
    let err = settlement_refusal(&Err("db down".to_string())).unwrap();
    assert!(err.contains("db down"), "{err}");
    assert!(settlement_refusal(&Ok(Settlement::Valid { applied: true })).is_none());
    assert!(settlement_refusal(&Ok(Settlement::Valid { applied: false })).is_some());
    assert!(settlement_refusal(&Ok(Settlement::Fault(FaultOutcome::NotApplied))).is_some());
}

#[test]
fn chunked_body_and_remote_wait_bounds_reject_overflow() {
    assert!(decode_chunked_body(b"ffffffffffffffff\r\n").is_err());
    assert!(decode_chunked_body(b"ffffffffffffffff\r\nx").is_err());
    assert!(decode_chunked_body(b"2\r\nhiXX").is_err());
    assert_eq!(decode_chunked_body(b"2\r\nhi\r\n0\r\n").unwrap(), b"hi");
    assert_eq!(
        decode_chunked_body(b"2\r\nhi\r\n").unwrap_err(),
        "unterminated chunked body"
    );
    let huge = u64::MAX.to_string();
    assert_eq!(
        queue_wait_or(Some(&huge), Duration::from_secs(30)),
        Duration::from_secs(MAX_QUEUE_WAIT_SECS)
    );
    let settings = primary_settings(|name| match name {
        "SPAWN_GATE_REMOTE" => Some("node-required".into()),
        "SPAWN_NODE_ARTIFACTS" => Some("/a".into()),
        "SPAWN_NODE_RESULTS" => Some("/r".into()),
        "CARGO_HOME" => Some("/c".into()),
        "SPAWN_REMOTE_QUEUE_WAIT_SECS" => Some(huge.clone()),
        _ => None,
    })
    .unwrap()
    .unwrap();
    assert_eq!(
        settings.queue_wait,
        Duration::from_secs(MAX_QUEUE_WAIT_SECS)
    );
    let now = Instant::now();
    assert!(super::super::deadline_after(now, Duration::MAX) >= now);
    assert!(
        super::super::deadline_after(now, Duration::from_secs(10)) >= now + Duration::from_secs(10)
    );
}

#[test]
fn configless_cargo_home_excludes_mirror_config_and_links_registry_and_git() {
    let dir = Scratch::new("configless-cargo-home");
    let cargo_home = dir.0.join("cargo");
    std::fs::create_dir_all(cargo_home.join("registry/cache")).unwrap();
    std::fs::write(
        cargo_home.join("config.toml"),
        "[source.crates-io]\nreplace-with = \"rsproxy-sparse\"\n",
    )
    .unwrap();
    std::fs::write(cargo_home.join("registry/cache/sentinel"), "ok").unwrap();

    let temp_path = {
        let clean = super::ConfiglessCargoHome::for_home(&cargo_home).unwrap();
        assert!(!clean.path().join("config.toml").exists());
        assert!(!clean.path().join("config").exists());
        assert_eq!(
            std::fs::read_to_string(clean.path().join("registry/cache/sentinel")).unwrap(),
            "ok"
        );
        // Writes through the clean view land directly in the backing cargo_home.
        std::fs::write(clean.path().join("git/marker"), "synced").unwrap();
        assert_eq!(
            std::fs::read_to_string(cargo_home.join("git/marker")).unwrap(),
            "synced"
        );
        clean.path().to_path_buf()
    };
    assert!(!temp_path.exists(), "drop must clean up temp cargo home");
}

#[test]
fn cannot_judge_missing_prerequisite_strikes_and_requeues_while_others_fallback() {
    let stored_of = |verdict: &str, stdout: &str| {
        let (m, log) = meta(
            "gate-prereq",
            1,
            Some(6),
            Some(verdict),
            stdout,
            "",
            Some(&job_inputs()),
        );
        Stored { meta: m, log }
    };
    let given = job_inputs();

    // 1. check-web.sh missing controller:web/node_modules/ (real gate.sh shape) -> strike + queued.
    let web_missing = stored_of(
        r#"{"v":1,"cannot_judge":true,"scenario":"check-web.sh","runs":"none: a prerequisite is missing","prerequisite":"controller:web/node_modules/"}"#,
        "| preflight: check-web.sh needs controller:web/node_modules/ (/ctl/web/node_modules/), which the sandbox does not show\n\
         | check-web: cannot judge here: the sandbox does not show controller:web/node_modules/ (/ctl/web/node_modules/)\n\
         | preflight: a prerequisite is missing on this host: no build and no scenario was started; a fact about the host, not a verdict on the candidate\n",
    );
    let j = judge_stored(&web_missing, &given);
    assert_eq!(
        (j.evidence, j.strike, j.next),
        ("cannot_judge", true, Some(FaultNext::Queued)),
        "{j:?}"
    );

    // 2. Any other scenario missing a declared `# needs:` -> strike + queued.
    let other_need = stored_of(
        r#"{"v":1,"cannot_judge":true,"scenario":"check-custom.sh","runs":"none: a prerequisite is missing","prerequisite":"tool:ffmpeg"}"#,
        "",
    );
    let j = judge_stored(&other_need, &given);
    assert_eq!(
        (j.evidence, j.strike, j.next),
        ("cannot_judge", true, Some(FaultNext::Queued)),
        "{j:?}"
    );

    // 3. Preflight log line alone (without JSON prerequisite key) -> strike + queued.
    let log_only = stored_of(
        r#"{"v":1,"cannot_judge":true,"scenario":"check-web.sh","reason":"missing"}"#,
        "| preflight: a prerequisite is missing on this host: no build and no scenario was started\n",
    );
    let j = judge_stored(&log_only, &given);
    assert_eq!(
        (j.evidence, j.strike, j.next),
        ("cannot_judge", true, Some(FaultNext::Queued)),
        "{j:?}"
    );

    // 4. Reason naming missing web/node_modules -> strike + queued.
    let reason_only = stored_of(
        r#"{"v":1,"cannot_judge":true,"scenario":"check-web.sh","reason":"no web/node_modules"}"#,
        "",
    );
    let j = judge_stored(&reason_only, &given);
    assert_eq!(
        (j.evidence, j.strike, j.next),
        ("cannot_judge", true, Some(FaultNext::Queued)),
        "{j:?}"
    );

    // 5. Load-sensitive check-web.sh (not missing dependency) -> unstruck fallback.
    let load_web = stored_of(
        r#"{"v":1,"cannot_judge":true,"scenario":"check-web.sh","runs":"1","load_sensitive":[{"scenario":"check-web.sh"}]}"#,
        "| check-web: no node_modules mentioned here\n",
    );
    let j = judge_stored(&load_web, &given);
    assert_eq!(
        (j.evidence, j.strike, j.next),
        ("cannot_judge", false, Some(FaultNext::FallbackLocal)),
        "{j:?}"
    );

    // 6. Existing dependencies behavior stays strike + queued; t029.sh stays unstruck fallback.
    let deps = stored_of(
        r#"{"v":1,"cannot_judge":true,"scenario":"dependencies","reason":"offline crate missing"}"#,
        "",
    );
    let j = judge_stored(&deps, &given);
    assert_eq!(
        (j.evidence, j.strike, j.next),
        ("cannot_judge", true, Some(FaultNext::Queued)),
        "{j:?}"
    );
    let t029 = stored_of(
        r#"{"v":1,"cannot_judge":true,"scenario":"t029.sh","reason":"no user scopes"}"#,
        "",
    );
    let j = judge_stored(&t029, &given);
    assert_eq!(
        (j.evidence, j.strike, j.next),
        ("cannot_judge", false, Some(FaultNext::FallbackLocal)),
        "{j:?}"
    );
}

#[test]
fn controller_pack_carries_web_node_modules_and_refuses_symlinks() {
    let dir = Scratch::new("pack-web-nm");
    let ctl = controller(&dir.0);
    plant_synthetic_gate_slot(&ctl);
    let artifacts = Artifacts::new(dir.0.join("artifacts"));
    let (at, scenarios) = (Path::new("rsi/scenarios"), ctl.join("rsi/scenarios"));
    let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();

    let key_absent = controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest).unwrap();
    let fp_absent = pack_fingerprint(&ctl, &scenarios, CONTROLLER).unwrap();

    let nm = ctl.join("web/node_modules");
    std::fs::create_dir_all(nm.join(".pnpm")).unwrap();
    std::fs::create_dir_all(nm.join("pkg")).unwrap();
    for (rel, bytes) in [
        (".pnpm/lock.yaml", &b"lockfileVersion: '9.0'\n"[..]),
        ("pkg/index.js", &b"module.exports = 1;\n"[..]),
    ] {
        let p = nm.join(rel);
        std::fs::write(&p, bytes).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::os::unix::fs::symlink("pkg", nm.join("pkg-link")).unwrap();

    let (key_with, published) = keyed_pack(&artifacts, &ctl, at);
    let fp_with = pack_fingerprint(&ctl, &scenarios, CONTROLLER).unwrap();
    assert_ne!(key_with, key_absent);
    assert_ne!(fp_with, fp_absent);

    let pack_path = artifacts.path_of(&published.digest);
    assert_pack_entries(
        &pack_path,
        &[
            (
                "web/node_modules/.pnpm/lock.yaml",
                "-rw-r--r--",
                b"lockfileVersion: '9.0'\n",
            ),
            (
                "web/node_modules/pkg/index.js",
                "-rw-r--r--",
                b"module.exports = 1;\n",
            ),
        ],
    );
    let out = Command::new("tar")
        .args(["--numeric-owner", "-tvf"])
        .arg(&pack_path)
        .output()
        .unwrap();
    assert!(out.status.success());
    let listing = String::from_utf8_lossy(&out.stdout);
    assert!(
        listing.contains("web/node_modules/pkg-link -> pkg"),
        "expected symlink preserved in pack, got:\n{listing}"
    );

    // Content change invalidates controller pack key.
    std::fs::write(nm.join("pkg/index.js"), "module.exports = 2;\n").unwrap();
    let key_mut = controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest).unwrap();
    assert_ne!(key_mut, key_with);

    // Top-level symlinked web/node_modules is refused, never followed.
    std::fs::remove_dir_all(&nm).unwrap();
    let outside = dir.0.join("outside-nm");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, &nm).unwrap();
    assert!(
        controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest)
            .unwrap_err()
            .contains("symbolic link")
    );
    assert!(
        artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap_err()
            .contains("symbolic link")
    );
}
