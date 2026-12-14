//! The primary remote gate (spawn-node v1 PR S5, design §12.2 S5, §12.4
//! M3a/M3b, §6.1, §6.2): a task's candidate gate queued as a `gate` job,
//! waited for, and a node's verdict believed or judged again here, against
//! a real ledger (`SPAWN_TEST_DATABASE_URL`, a schema of each test's own)
//! with nodes simulated as the gateway would drive them.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};

use std::sync::Arc;

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use spawn_core::node_proto::result::{ResultMeta, Signal};

use spawn_postgres::{PostgresStore, RemoteJobKind, RemoteJobState};

use super::Integrator;

use super::remote::tests::{self as fixtures, Ledger, Scratch};

use super::remote::{self, Primary, PrimaryOutcome, PrimaryRequest, PrimarySettings};

/// The boot id the ledger fixture enrolls its nodes with.
const BOOT: &str = "00000000000000018796a5b4c3d2e1f0";

/// A node as the gateway drives it on the ledger: its beats (each with the
/// next sequence number) and its results.
struct NodeSim {
    store: Arc<PostgresStore>,
    node: String,
    seq: i64,
}

impl NodeSim {
    /// One beat, holding nothing: the grants it got.
    fn beat(&mut self) -> Vec<Value> {
        self.seq += 1;
        let body = json!({"v": 1, "cell_id": "c0", "state": "idle",
                          "spec_sha256": fixtures::SPEC_SHA,
                          "capacities": {"gate_sandbox": {"free": 4, "total": 4}},
                          "tmpfs_budget_mb": {"free": 262_144, "total": 262_144},
                          "leases": [], "lease_results_pending": [],
                          "warm_bases": [], "edge": "timer"});
        let answer = self
            .store
            .node_gw_beat(&self.node, BOOT, self.seq, &body, |_| true)
            .expect("a beat")
            .answer;
        answer["grants"].as_array().cloned().unwrap_or_default()
    }

    /// Beat until a grant comes, for up to `within`.
    fn lease(&mut self, within: Duration) -> Option<Value> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Some(grant) = self.beat().into_iter().next() {
                return Some(grant);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// The node's result for `grant`: the gate's `exit` and verdict file,
    /// its stdout, judged on the grant's own inputs, changed by `tweak`;
    /// stored and completed as the gateway does it.
    fn finish(
        &self,
        results: &Path,
        grant: &Value,
        exit: Option<i64>,
        verdict: Option<&str>,
        stdout: &str,
        tweak: impl FnOnce(&mut ResultMeta),
    ) {
        let job = grant["job_id"].as_str().expect("a job id");
        let epoch = grant["lease_epoch"].as_i64().expect("an epoch");
        let given = granted_inputs(grant);
        let (mut meta, log) =
            fixtures::meta(job, epoch, exit, verdict, stdout, "warn\n", Some(&given));
        tweak(&mut meta);
        fixtures::store_result(results, &meta, &log);
        let line = meta.to_bytes();
        let mut result = serde_json::to_value(&meta).expect("the result");
        result["result_sha256"] = json!(spawn_core::node_proto::codec::sha256_hex(&line));
        result["log_bytes"] = json!(meta.log_bytes.to_string());
        let done = self
            .store
            .node_gw_result(&self.node, job, epoch, &result, |_| true)
            .expect("a result");
        assert!(done.answer, "{job} completes");
    }
}

/// The five inputs a grant carries (its `repo` left out).
fn granted_inputs(grant: &Value) -> Value {
    let mut given = grant["spec"]["inputs"].clone();
    if let Some(object) = given.as_object_mut() {
        object.remove("repo");
    }
    given
}

/// A verdict file on the grant's own commits.
fn verdict_for(word: &str, grant: &Value) -> String {
    let given = granted_inputs(grant);
    fixtures::verdict_on(
        word,
        given["base"].as_str().unwrap_or_default(),
        given["candidate"].as_str().unwrap_or_default(),
    )
}

/// A cargo home with a registry in it.
fn cargo_home(dir: &Path) -> PathBuf {
    let home = dir.join("cargo");
    std::fs::create_dir_all(home.join("registry/index/x")).expect("a registry");
    std::fs::write(home.join("registry/index/x/crate"), "crate\n").expect("a crate");
    home
}

/// The primary path's settings for a test: artifacts, results and cargo
/// home under `dir`, a lease awaited `wait`, looked at every 20 ms.
fn settings(dir: &Path, believe_reject: bool, wait: Duration) -> PrimarySettings {
    PrimarySettings {
        fallback: remote::Fallback::FallbackLocal,
        believe_reject,
        spool: remote::Spool::Shared {
            artifacts: dir.join("artifacts"),
            results: dir.join("results"),
        },
        cargo_home: cargo_home(dir),
        queue_wait: wait,
        every: Duration::from_millis(20),
        limit: Duration::from_mins(2),
    }
}

/// The two directories of a shared [`remote::Spool`]: artifacts, results.
fn shared(settings: &PrimarySettings) -> (PathBuf, PathBuf) {
    match &settings.spool {
        remote::Spool::Shared { artifacts, results } => (artifacts.clone(), results.clone()),
        remote::Spool::Bridge(bridge) => panic!("not shared: {bridge:?}"),
    }
}

/// What a node must hold for a gate of `controller` with the registry of
/// `cargo`: what the primary path requires. The `os`/`arch` keys match the
/// synthetic header-valid `bin/spawn-gate` slot that
/// `fixtures::plant_synthetic_gate_slot` plants into every fixture controller
/// (PR #559 fails closed on a gate-less pack, and the slot aggregates to
/// linux/x86_64 exactly as a real N252 controller's legacy slot does).
fn holds(controller: &Path, cargo: &Path) -> Value {
    json!({
        "registry": remote::registry_sha256(cargo).expect("the registry's digest"),
        "pg": remote::PG_MAJOR,
        "web_lock": remote::web_lock(controller).expect("read").expect("a web lock"),
        "toolchain": remote::toolchain_channel(controller).expect("read").expect("a toolchain"),
        "os": "linux",
        "arch": "x86_64",
    })
}

/// A ledger, a repository with a base and a candidate, a controller and
/// the primary path.
struct Fixture {
    ledger: Ledger,
    dir: Scratch,
    repo: PathBuf,
    base: String,
    candidate: String,
    controller: PathBuf,
    scenarios: PathBuf,
    primary: Primary,
    seed: std::cell::Cell<u8>,
    /// The request's [`PrimaryRequest::test_database`] (false unless set).
    test_database: bool,
}

impl Fixture {
    fn new(case: &str, believe_reject: bool, wait: Duration) -> Self {
        let ledger = Ledger::new(&format!("primary_{case}"));
        let dir = Scratch::new(&format!("primary-{}", case.replace('_', "-")));
        let (repo, base, candidate) = fixtures::repository(&dir.0);
        let controller = fixtures::controller(&dir.0);
        // PR #559: the pack fails closed without a gate slot; plant the same
        // synthetic header-valid x86_64 slot the broad remote tests use.
        fixtures::plant_synthetic_gate_slot(&controller);
        let primary = Primary::new(settings(&dir.0, believe_reject, wait), dir.0.join("work"));
        let scenarios = controller.join("rsi/scenarios");
        Self {
            ledger,
            dir,
            repo,
            base,
            candidate,
            controller,
            scenarios,
            primary,
            seed: std::cell::Cell::new(10),
            test_database: false,
        }
    }

    fn request(&self) -> PrimaryRequest<'_> {
        PrimaryRequest {
            task: Some(7),
            whose: "task 7".to_string(),
            priority: None,
            prefix: "gate",
            judging_id: Some("0123456789ab0123456789abcdef".to_string()),
            repo: &self.repo,
            base: &self.base,
            candidate: &self.candidate,
            scenarios: &self.scenarios,
            scenario: None,
            gate_env: &[],
            test_database: self.test_database,
            d6_border: None,
            required_labels: &[],
        }
    }

    fn results(&self) -> PathBuf {
        shared(&self.primary.settings).1
    }

    /// A node enrolled holding what the gate requires.
    fn node(&self, name: &str) -> NodeSim {
        let seed = self.seed.get();
        self.seed.set(seed + 1);
        let node = self.ledger.enroll(
            name,
            seed,
            &holds(&self.controller, &self.primary.settings.cargo_home),
        );
        NodeSim {
            store: Arc::clone(&self.ledger.store),
            node,
            seq: 0,
        }
    }

    /// The one `gate` job of the ledger.
    fn job(&self) -> spawn_postgres::RemoteJob {
        let id: String = self
            .ledger
            .admin()
            .query_one(
                "select job_id from spawn_remote_jobs where kind = 'gate' order by job_id",
                &[],
            )
            .expect("a gate job")
            .get(0);
        self.ledger
            .store
            .remote_job(&id)
            .expect("read")
            .expect("the job")
    }

    /// No task record of any kind came of the remote runs.
    fn no_task_record(&self) {
        for kind in [
            "task.gated",
            "task.halted",
            "task.aborted",
            "task.shadow_gated",
            "mission.halted",
        ] {
            assert!(self.ledger.records(kind).is_empty(), "{kind}");
        }
    }
}

/// The node's verdict the primary path believed.
fn believed(outcome: PrimaryOutcome) -> remote::Believed {
    match outcome {
        PrimaryOutcome::Believed(believed) => *believed,
        other => panic!("not believed: {other:?}"),
    }
}

fn local_why(outcome: &PrimaryOutcome) -> &str {
    match outcome {
        PrimaryOutcome::Local { why } => why,
        other => panic!("not judged locally: {other:?}"),
    }
}

/// Inert by default: unset, empty and `local` are this host's gate; an
/// unknown value is refused (and the integrator judges locally); `node`
/// needs its directories; M3b is off unless set to 1.
#[test]
fn the_primary_path_is_off_unless_node_and_refuses_what_it_does_not_know() {
    let env = |pairs: &[(&str, &str)]| {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    };
    assert_eq!(remote::primary_settings(env(&[])), Ok(None));
    assert_eq!(
        remote::primary_settings(env(&[("SPAWN_GATE_REMOTE", "")])),
        Ok(None)
    );
    assert_eq!(
        remote::primary_settings(env(&[
            ("SPAWN_GATE_REMOTE", " local "),
            ("SPAWN_GATE_REMOTE_BELIEVE_REJECT", "1"),
            ("SPAWN_NODE_ARTIFACTS", "/a"),
            ("SPAWN_NODE_RESULTS", "/r"),
        ])),
        Ok(None),
        "M3b alone switches nothing on"
    );
    for unknown in ["nodes", "remote", "1", "NODE"] {
        let refused = remote::primary_settings(env(&[
            ("SPAWN_GATE_REMOTE", unknown),
            ("SPAWN_NODE_ARTIFACTS", "/a"),
            ("SPAWN_NODE_RESULTS", "/r"),
            ("CARGO_HOME", "/c"),
        ]))
        .expect_err(unknown);
        assert!(refused.contains("SPAWN_GATE_REMOTE"), "{refused}");
    }
}

/// M3a: exit 0 `accepted` on the job's own five inputs is believed: its
/// verdict, what the node judged and where. The job published its
/// artifacts (delta, baseline, controller pack) and the registry's
/// manifest, and requires what the node holds; no strike, and nothing of
/// it is recorded for the task by this path.
#[test]
fn m3a_an_acceptance_on_the_jobs_own_inputs_is_believed() {
    let world = Fixture::new("m3a_accepts", false, Duration::from_secs(30));
    let mut node = world.node("n1");
    let results = world.results();
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_secs(30)).expect("a grant");
        let verdict = verdict_for("accepted", &grant);
        node.finish(
            &results,
            &grant,
            Some(0),
            Some(&verdict),
            "| base cache: toolchain rustc 1.95.0\n",
            |_| {},
        );
        grant
    });
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| false);
    let grant = ran.join().expect("the node");
    let remote::Believed {
        verdict,
        given,
        env,
        belief,
        job_id,
        ..
    } = believed(outcome);
    assert!(verdict.accepted);
    assert_eq!(belief, "M3a");
    assert_eq!(job_id, grant["job_id"]);
    assert_eq!(given, granted_inputs(&grant));
    assert_eq!(given["base"], world.base.as_str());
    assert_eq!(given["candidate"], world.candidate.as_str());
    assert_eq!(given["controller"], "3".repeat(40));
    assert_eq!(
        given["scenarios_sha256"].as_str(),
        super::inputs::scenarios_sha256(&world.scenarios).as_deref()
    );
    assert_eq!(env["runner"], "node:n1");
    assert_eq!(env["host"], "n252-host");
    assert_eq!(world.ledger.strikes("n1"), (0, false));
    let row = world.job();
    assert_eq!(row.kind, RemoteJobKind::Gate);
    assert_eq!(row.state(), RemoteJobState::Completed);
    assert_eq!(row.task_id, Some(7));
    assert_eq!(
        row.judging_id.as_deref(),
        Some("0123456789ab0123456789abcdef")
    );
    assert_eq!(
        row.requires,
        holds(&world.controller, &world.primary.settings.cargo_home)
    );
    // Every artifact the grant names is published, whole.
    let roles: Vec<&str> = grant["spec"]["artifact_urls"]
        .as_array()
        .expect("artifacts")
        .iter()
        .map(|url| url["role"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        roles,
        ["delta_bundle", "baseline_bundle", "controller_pack"]
    );
    let artifacts = remote::Artifacts::new(shared(&world.primary.settings).0);
    for url in grant["spec"]["artifact_urls"].as_array().expect("urls") {
        let digest = spawn_cas::Digest::parse(url["digest"].as_str().unwrap()).expect("a digest");
        let bytes = std::fs::read(artifacts.path_of(&digest)).expect("published");
        spawn_cas::verify_reader(&mut bytes.as_slice(), &digest).expect("whole");
    }
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(
            shared(&world.primary.settings)
                .0
                .join(remote::REGISTRY_MANIFEST),
        )
        .expect("the registry's manifest"),
    )
    .expect("json");
    assert_eq!(manifest["registry"], row.requires["registry"]);
    // The grant's environment names no database.
    assert!(!grant["spec"]["env"].to_string().contains("postgres"));
    world.no_task_record();
    assert!(world.ledger.records("remote_job.host_fault").is_empty());
}

/// Section 6.2, row by row, through the primary path on the ledger: where
/// the job goes, the node's strikes, and that the task is judged here and
/// never charged an abort, a host fault or a `no_room` (no task record at
/// all). A job sent to another node with none to take it is taken back
/// once its wait is over (the only node is excluded from it).
#[test]
#[allow(clippy::type_complexity, clippy::too_many_lines)]
fn every_fault_row_is_settled_on_the_ledger_and_judged_here() {
    let world = Fixture::new("fault_rows", false, Duration::from_millis(400));
    let red = r#"{"v":1,"host_fault":true,"on":"main","scenario":"check-tests.sh","runs":"1, 1","failures":[{"test":"a::b","message":"m"}]}"#;
    let cannot = r#"{"v":1,"cannot_judge":true,"scenario":"t029.sh","reason":"no user scopes"}"#;
    let disk =
        r#"{"v":1,"no_room":true,"free_kb":10,"min_gb":8,"tmpdir":"/data01/spawn-node/w/0/t"}"#;
    let base =
        r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"base","runs":"2","reason":"r"}"#;
    let pair = "| check-x.sh exited 1, then 0 on the base: a harness error, not a verdict; \
                the gate aborts\n| stage gate aborted 12ms base: check-x.sh again \
                (unsolved needs two runs that agree)\n";
    // (row, exit, verdict file, stdout, tweak, strikes after, the job's
    // last fault's `next`, its state at the end)
    let rows: Vec<(
        &str,
        Option<i64>,
        Option<&str>,
        &str,
        Box<dyn FnOnce(&mut ResultMeta) + Send>,
        i32,
        Option<&str>,
        RemoteJobState,
    )> = vec![
        (
            "cannot_judge",
            Some(6),
            Some(cannot),
            "",
            Box::new(|_| {}),
            0,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "main_red",
            Some(6),
            Some(red),
            "",
            Box::new(|_| {}),
            0,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "host_fault",
            Some(6),
            Some(base),
            "",
            Box::new(|_| {}),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "aborted",
            Some(2),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "aborted",
            Some(3),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "base_disagrees",
            Some(4),
            None,
            pair,
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "aborted",
            Some(4),
            None,
            "| nothing\n",
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "no_room",
            Some(5),
            Some(disk),
            "",
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        // NB9: exit 5 without its fact, nothing measured here.
        (
            "aborted",
            Some(5),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "aborted",
            Some(6),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "wrapper_error",
            None,
            None,
            "",
            Box::new(|meta| meta.wrapper_error = Some("digest_mismatch".into())),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "signal",
            None,
            None,
            "",
            Box::new(|meta| meta.signal = Some(Signal::Number(9))),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "signal",
            Some(137),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "timed_out",
            None,
            None,
            "",
            Box::new(|meta| meta.timed_out = true),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "unread_version",
            Some(0),
            Some(r#"{"v":2,"verdict":"accepted"}"#),
            "",
            Box::new(|_| {}),
            0,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        // A self-fenced run is judged by nothing: the row stays, no strike.
        (
            "self_fenced",
            Some(0),
            Some("ACCEPTED"),
            "",
            Box::new(|meta| meta.self_fenced = true),
            0,
            None,
            RemoteJobState::Completed,
        ),
    ];
    for (index, (evidence, exit, fact, stdout, tweak, strikes, next, state)) in
        rows.into_iter().enumerate()
    {
        let name = format!("row{index}");
        let mut node = world.node(&name);
        let results = world.results();
        let fact = fact.map(str::to_string);
        let stdout = stdout.to_string();
        let ran = std::thread::spawn(move || {
            let grant = node.lease(Duration::from_secs(30)).expect("a grant");
            let verdict = fact.map(|fact| {
                if fact == "ACCEPTED" {
                    verdict_for("accepted", &grant)
                } else {
                    fact
                }
            });
            node.finish(&results, &grant, exit, verdict.as_deref(), &stdout, tweak);
            grant["job_id"].as_str().unwrap().to_string()
        });
        let outcome = world
            .primary
            .judge(&world.ledger.store, &world.request(), &|| false);
        let job = ran.join().expect("the node");
        let why = local_why(&outcome).to_string();
        let row = world
            .ledger
            .store
            .remote_job(&job)
            .expect("read")
            .expect("the job");
        assert_eq!(row.state(), state, "{name} {evidence}: {why}");
        assert_eq!(
            world.ledger.strikes(&name),
            (strikes, false),
            "{name} {evidence}"
        );
        let faults: Vec<Value> = world
            .ledger
            .records("remote_job.host_fault")
            .into_iter()
            .filter(|fault| fault["job_id"] == job.as_str())
            .collect();
        match next {
            Some(next) => {
                assert_eq!(faults.len(), 1, "{name} {evidence}: {faults:?}");
                assert_eq!(faults[0]["evidence"], evidence, "{name}");
                assert_eq!(faults[0]["next"], next, "{name}");
                assert_eq!(faults[0]["strike"], strikes == 1, "{name}");
                assert!(faults[0].get("judging").is_none(), "F11: {name}");
            }
            None => assert!(faults.is_empty(), "{name} {evidence}: {faults:?}"),
        }
        if evidence == "aborted" && exit == Some(5) {
            assert!(!why.contains("measured"), "NB9: {why}");
        }
    }
    world.no_task_record();
}

/// The checks before a gate with their defaults, on a host with room to
/// spare.
fn room_to_spare() -> crate::gate::Room {
    crate::gate::Room::from_env(|_| None).measured_by(
        |_| Some(u64::MAX),
        || Some(u64::MAX),
        |_| Ok(()),
    )
}

/// An environment of `pairs` only.
fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    move |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }
}

/// AR-5C §3.1 item 2: an owner's landing gate under `node-required` is
/// queued for a node first, ahead of the tasks' gates (`owner-…`, priority
/// 10, no task), and with no node's verdict it ends refused; nothing of it
/// (its web dependencies, the room check, the gate) runs here. A setting
/// refused refuses it at once.
#[test]
fn node_required_queues_an_owners_landing_gate_on_a_node_and_never_here() {
    let world = Fixture::new("owner_required", true, Duration::from_millis(300));
    let marker = world.dir.0.join("owner-gate-ran");
    let gate_script = world.dir.0.join("owner-gate.sh");
    std::fs::write(
        &gate_script,
        format!("#!/bin/sh\necho ran >>\"{}\"\n", marker.display()),
    )
    .expect("a tripwire gate");
    let request: super::owner::Request = serde_json::from_value(json!({
        "request": 4242, "source": "/nowhere/source.git", "commit": world.candidate,
    }))
    .expect("a request");
    let gate = super::owner::OwnerGate {
        mirror: &world.repo,
        main: &world.base,
        candidate: &world.candidate,
        scenarios: &world.scenarios,
        own: true,
        gate_env: &[],
        test_database: false,
        required_labels: &[],
    };
    let integrator = |tag: &str| {
        Integrator::new(
            world.dir.0.join(format!("host-{tag}")),
            gate_script.clone(),
            Vec::new(),
            room_to_spare(),
            super::DEFAULT_GATES,
        )
    };
    let store = &world.ledger.store;
    let mode = [("SPAWN_GATE_REMOTE", "node-required")];
    let refused = integrator("refused").with_remote_primary_from(lookup(&mode));
    match refused.judge.owner_on_node(store, &request, &gate) {
        Some(Err(why)) => assert!(why.contains("SPAWN_"), "{why}"),
        other => panic!("not refused: {other:?}"),
    }
    let work = world.dir.0.join("owner-work");
    match refused
        .judge
        .owner_gate_here(store, &request, &world.controller, &work, &gate)
    {
        Err(Ok(super::owner::Judged::NoVerdict(why))) => {
            assert!(why.contains("remote_required"), "{why}");
        }
        other => panic!("judged here: {other:?}"),
    }
    let required = integrator("required").with_remote_primary(
        PrimarySettings {
            fallback: remote::Fallback::RemoteRequired,
            ..world.primary.settings.clone()
        },
        world.dir.0.join("owner-node"),
    );
    match required.judge.owner_on_node(store, &request, &gate) {
        Some(Err(why)) => assert!(why.contains("no node leased"), "{why}"),
        other => panic!("not refused: {other:?}"),
    }
    let jobs = world
        .ledger
        .admin()
        .query(
            "select job_id, priority, task_id, state from spawn_remote_jobs where kind = 'gate'",
            &[],
        )
        .expect("jobs");
    assert_eq!(jobs.len(), 1, "one owner's gate queued");
    let job_id: String = jobs[0].get(0);
    assert!(job_id.starts_with("owner-"), "{job_id}");
    assert_eq!(jobs[0].get::<_, i32>(1), remote::OWNER_PRIORITY);
    assert_eq!(jobs[0].get::<_, Option<i64>>(2), None);
    assert_eq!(jobs[0].get::<_, String>(3), "fallback_local");
    assert!(!marker.exists(), "no gate on this host");
}

/// The bridge token the tests use.
const ADMIN_TOKEN: &str = "admin-bridge-test-token-0123456789";

/// A token file (0600) holding `token`.
fn token_file(dir: &Path, token: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join(format!("admin-{}.token", token.len()));
    std::fs::write(&path, format!("{token}\n")).expect("a token file");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("0600");
    path
}

/// `SPAWN_GATE_REMOTE=node(-required)` reaches a gateway on another host
/// through its admin bridge (`SPAWN_NODE_GATEWAY_ADMIN_URL` and its token
/// file) instead of shared directories: loopback only, both or neither,
/// never beside the directories, the token never shown.
#[test]
#[allow(clippy::too_many_lines)]
fn the_primary_path_reaches_a_remote_gateway_through_its_admin_bridge_only_whole() {
    let dir = Scratch::new("admin-settings");
    // Paths as the environment holds them (kept for the test's life).
    let text = |path: PathBuf| -> &'static str {
        Box::leak(path.to_string_lossy().to_string().into_boxed_str())
    };
    let token = text(token_file(&dir.0, ADMIN_TOKEN));
    let bridge = |url: &'static str| -> Vec<(&'static str, &'static str)> {
        vec![
            ("SPAWN_GATE_REMOTE", "node-required"),
            (remote::ADMIN_URL_ENV, url),
            (remote::ADMIN_TOKEN_FILE_ENV, token),
            ("CARGO_HOME", "/c"),
        ]
    };
    for url in [
        "http://127.0.0.1:18097",
        "http://127.0.0.1:18097/",
        " http://127.0.0.2:9 ",
        "http://[::1]:18097",
    ] {
        let on = remote::primary_settings(lookup(&bridge(url)))
            .unwrap_or_else(|error| panic!("{url}: {error}"))
            .expect("on");
        assert!(matches!(on.spool, remote::Spool::Bridge(_)), "{url}");
        assert_eq!(on.fallback, remote::Fallback::RemoteRequired);
        assert!(
            !format!("{on:?}").contains(ADMIN_TOKEN),
            "the token is never shown"
        );
    }

    let short = text(token_file(&dir.0, "short-token"));
    let open = dir.0.join("open.token");
    std::fs::write(&open, format!("{ADMIN_TOKEN}\n")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let open = text(open);
    let missing = text(dir.0.join("missing.token"));
    // Owner-executable, a link to a good token, one byte over the most.
    let exec = dir.0.join("exec.token");
    std::fs::write(&exec, format!("{ADMIN_TOKEN}\n")).unwrap();
    let link = dir.0.join("link.token");
    std::os::unix::fs::symlink(token, &link).unwrap();
    let huge = dir.0.join("huge.token");
    std::fs::write(&huge, "x".repeat(4097)).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&huge, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let (exec, link, huge) = (text(exec), text(link), text(huge));
    let mut refused: Vec<Vec<(&'static str, &'static str)>> = Vec::new();
    for url in [
        "http://0.0.0.0:18097",
        "http://10.0.0.5:18097",
        "http://35.215.71.93:18097",
        "https://127.0.0.1:18097",
        "http://localhost:18097",
        "http://127.0.0.1:18097/internal",
        "http://127.0.0.1",
        "http://127.0.0.1:0",
        "127.0.0.1:18097",
    ] {
        refused.push(bridge(url));
    }
    let url = "http://127.0.0.1:18097";
    // Half the bridge.
    refused.push(vec![
        ("SPAWN_GATE_REMOTE", "node"),
        (remote::ADMIN_URL_ENV, url),
        ("CARGO_HOME", "/c"),
    ]);
    refused.push(vec![
        ("SPAWN_GATE_REMOTE", "node"),
        (remote::ADMIN_TOKEN_FILE_ENV, token),
        ("CARGO_HOME", "/c"),
    ]);
    // Both ways at once, whole or half.
    refused.push(
        [
            bridge(url),
            vec![(remote::ARTIFACTS_ENV, "/a"), (remote::RESULTS_ENV, "/r")],
        ]
        .concat(),
    );
    refused.push([bridge(url), vec![(remote::RESULTS_ENV, "/r")]].concat());
    // A token file that is not one.
    for file in ["relative.token", short, open, missing, exec, link, huge] {
        refused.push(vec![
            ("SPAWN_GATE_REMOTE", "node"),
            (remote::ADMIN_URL_ENV, url),
            (remote::ADMIN_TOKEN_FILE_ENV, file),
            ("CARGO_HOME", "/c"),
        ]);
    }
    for pairs in &refused {
        let error = remote::primary_settings(lookup(pairs))
            .err()
            .unwrap_or_else(|| panic!("{pairs:?} is taken"));
        assert!(error.contains("SPAWN_"), "{pairs:?}: {error}");
        assert!(
            !error.contains(ADMIN_TOKEN),
            "{pairs:?}: the token is never shown"
        );
    }

    // The shared directories alone are as before.
    let shared = remote::primary_settings(lookup(&[
        ("SPAWN_GATE_REMOTE", "node"),
        (remote::ARTIFACTS_ENV, "/a"),
        (remote::RESULTS_ENV, "/r"),
        ("CARGO_HOME", "/c"),
    ]))
    .unwrap()
    .expect("on");
    assert_eq!(
        shared.spool,
        remote::Spool::Shared {
            artifacts: PathBuf::from("/a"),
            results: PathBuf::from("/r"),
        }
    );
}

/// What a fake admin bridge holds and was asked.
#[derive(Default)]
struct BridgeState {
    /// `(method, target, authorized)`, in order.
    calls: Vec<(String, String, bool)>,
    artifacts: std::collections::HashMap<String, Vec<u8>>,
    manifest: Option<Vec<u8>>,
    /// The next this many result reads are answered `503` (the gateway
    /// busy, a tunnel's blip).
    busy_reads: usize,
    /// The next this many artifact `PUT`s are answered `400 short_body`
    /// exactly as the real gateway does when the body ends short of
    /// Content-Length (a tunnel truncation/reset or the body deadline):
    /// the gateway stores nothing for them.
    short_body_puts: usize,
    /// Every `DELETE` answered `503`, nothing removed.
    refuse_deletes: bool,
    /// The most names one page of the listing holds (the gateway's 1000
    /// when `None`).
    page_limit: Option<usize>,
    /// Every page of the listing but the first answered `503`.
    refuse_later_pages: bool,
    /// The `next_after` every page of the listing names instead of its
    /// own (a gateway gone wrong).
    forged_next: Option<String>,
}

/// The fake gateway's listing (`GET /internal/v1/results[?<query>]`): the
/// results' directories under `spool`, sorted, a page at a time (those
/// after `after`, `page_limit` at most), as `state` has it answer.
fn listing(
    spool: &Path,
    state: &BridgeState,
    query: &str,
) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let after = query
        .trim_start_matches('?')
        .split('&')
        .find_map(|pair| pair.strip_prefix("after="));
    if after.is_some() && state.refuse_later_pages {
        return tiny_http::Response::from_data(b"{\"error\":\"io\"}".to_vec())
            .with_status_code(503);
    }
    let mut names: Vec<String> = std::fs::read_dir(spool)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names.retain(|name| after.is_none_or(|after| name.as_str() > after));
    let limit = state.page_limit.unwrap_or(1000);
    let mut next = None;
    if names.len() > limit {
        names.truncate(limit);
        next = names.last().cloned();
    }
    if let Some(forged) = &state.forged_next {
        next = Some(forged.clone());
    }
    tiny_http::Response::from_data(
        json!({ "results": names, "next_after": next })
            .to_string()
            .into_bytes(),
    )
    .with_status_code(200)
}

/// A loopback admin bridge answering as the gateway's does (a real HTTP
/// listener on 127.0.0.1, `100 Continue` included), its results a real
/// directory as the gateway's spool is, recording every request.
struct FakeBridge {
    url: String,
    results: PathBuf,
    state: Arc<std::sync::Mutex<BridgeState>>,
    server: Arc<tiny_http::Server>,
    serving: Option<std::thread::JoinHandle<()>>,
}

impl FakeBridge {
    fn start(results: PathBuf) -> Self {
        std::fs::create_dir_all(&results).expect("the results directory");
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").expect("listen"));
        let addr = server.server_addr().to_ip().expect("an IP address");
        let state = Arc::new(std::sync::Mutex::new(BridgeState::default()));
        let (listening, shared, spool) = (Arc::clone(&server), Arc::clone(&state), results.clone());
        let serving = std::thread::spawn(move || {
            for request in listening.incoming_requests() {
                Self::answer(&shared, &spool, request);
            }
        });
        Self {
            url: format!("http://{addr}"),
            results,
            state,
            server,
            serving: Some(serving),
        }
    }

    fn answer(
        state: &std::sync::Mutex<BridgeState>,
        spool: &Path,
        mut request: tiny_http::Request,
    ) {
        use tiny_http::{Header, Response};
        let method = request.method().as_str().to_string();
        let target = request.url().to_string();
        let authorized = request
            .headers()
            .iter()
            .filter(|header| header.field.equiv("Authorization"))
            .map(|header| header.value.as_str().to_string())
            .collect::<Vec<_>>()
            == [format!("Bearer {ADMIN_TOKEN}")];
        let mut body = Vec::new();
        // Says `100 Continue` to a client that expects it.
        let _ = request.as_reader().read_to_end(&mut body);
        let mut state = state.lock().unwrap();
        state
            .calls
            .push((method.clone(), target.clone(), authorized));
        let status = |code: u16| Response::from_data(Vec::new()).with_status_code(code);
        let response = if !authorized {
            status(401)
        } else if let Some(digest) = target.strip_prefix("/internal/v1/artifacts/") {
            match method.as_str() {
                "HEAD" => match state.artifacts.get(digest) {
                    Some(bytes) => status(200).with_header(
                        Header::from_bytes("Spawn-Artifact-Size", bytes.len().to_string()).unwrap(),
                    ),
                    None => status(404),
                },
                "PUT" => {
                    // Scripted short-body verdicts come first: the real
                    // gateway answers this after its body reader ends short
                    // and before any store write, so the digest need not
                    // match the (whole) body this fake read.
                    if state.short_body_puts > 0 {
                        state.short_body_puts -= 1;
                        Response::from_data(b"{\"error\":\"short_body\"}".to_vec())
                            .with_status_code(400)
                    } else if format!("sha256:{}", core_sha256(&body)) == digest {
                        state.artifacts.insert(digest.to_string(), body);
                        Response::from_data(b"{\"ok\":true}".to_vec()).with_status_code(200)
                    } else {
                        status(400)
                    }
                }
                _ => status(400),
            }
        } else if let Some(query) = target
            .strip_prefix("/internal/v1/results")
            .filter(|rest| method == "GET" && (rest.is_empty() || rest.starts_with('?')))
        {
            listing(spool, &state, query)
        } else if target == "/internal/v1/registry-manifest" && method == "PUT" {
            state.manifest = Some(body);
            status(200)
        } else if let Some(rest) = target.strip_prefix("/internal/v1/results/") {
            match (method.as_str(), rest.split_once('/')) {
                ("GET", Some(_)) if state.busy_reads > 0 => {
                    state.busy_reads -= 1;
                    Response::from_data(b"{\"error\":\"io\"}".to_vec()).with_status_code(503)
                }
                ("GET", Some((name, file))) => match std::fs::read(spool.join(name).join(file)) {
                    // Content-Length framed, as the gateway answers.
                    Ok(bytes) => Response::from_data(bytes)
                        .with_status_code(200)
                        .with_chunked_threshold(usize::MAX),
                    Err(_) => status(404),
                },
                ("DELETE", None) if state.refuse_deletes => status(503),
                ("DELETE", None) => match std::fs::remove_dir_all(spool.join(rest)) {
                    Ok(()) => status(200),
                    Err(_) => status(404),
                },
                _ => status(400),
            }
        } else {
            status(404)
        };
        drop(state);
        let _ = request.respond(response);
    }

    /// The requests since the last look, as `METHOD target`; every one
    /// carried the token.
    fn take_calls(&self) -> Vec<String> {
        let calls = std::mem::take(&mut self.state.lock().unwrap().calls);
        calls
            .into_iter()
            .map(|(method, target, authorized)| {
                assert!(authorized, "{method} {target} without the token");
                format!("{method} {target}")
            })
            .collect()
    }
}

impl Drop for FakeBridge {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(serving) = self.serving.take() {
            let _ = serving.join();
        }
    }
}

fn core_sha256(bytes: &[u8]) -> String {
    spawn_core::node_proto::codec::sha256_hex(bytes)
}

/// A long deadline for a test's read.
fn soon() -> Instant {
    Instant::now() + Duration::from_mins(1)
}

/// The integrator's sweep of the remote agents' results through the admin
/// bridge (AR-5C): it lists what the gateway's spool holds and removes each
/// agent result whose job has moved past its epoch (here with no copy of
/// the result left in the ledger, as after a spill to L1), leaving the
/// current epoch's and every gate's; a removal the gateway refused is
/// tried again on the next pass.
#[test]
fn the_bridge_sweep_removes_settled_agent_results_and_retries_a_refused_delete() {
    let ledger = Ledger::new("agent_sweep_bridge");
    let dir = Scratch::new("agent-sweep-bridge");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let token = token_file(&dir.0, ADMIN_TOKEN)
        .to_string_lossy()
        .to_string();
    let url = fake.url.clone();
    let lookup = move |name: &str| match name {
        remote::ADMIN_URL_ENV => Some(url.clone()),
        remote::ADMIN_TOKEN_FILE_ENV => Some(token.clone()),
        _ => None,
    };
    let root = dir.0.join("host");
    let results = super::AgentResults::configured(&root, &lookup)
        .expect("the settings")
        .expect("a spool");
    let job = "agent-0123456789ab-k3x9q2ma";
    let spec = spawn_postgres::RemoteJobSpec {
        job_id: job.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(42),
        spec: json!({"timeout_s": 14_400,
                     "inputs": {"engine": "claude", "terminal": job,
                                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                                "prompt_mode": "interactive"}}),
        requires: std::collections::BTreeMap::new(),
        cost: std::collections::BTreeMap::from([("agent_claude".to_string(), 1)]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: Some("mac24".to_string()),
        required_labels: Vec::new(),
    };
    ledger.store.remote_job_enqueue(&spec).expect("queued");
    // Its result at epoch 1 was judged and the job moved on to epoch 2,
    // with no copy of that result left in the ledger.
    ledger
        .admin()
        .execute(
            "update spawn_remote_jobs set lease_epoch = 2, result = null where job_id = $1",
            &[&job],
        )
        .expect("moved on");
    let gate = "gate-0123456789ab-k3x9q2ma.1";
    for name in [format!("{job}.1"), format!("{job}.2"), gate.to_string()] {
        std::fs::create_dir_all(fake.results.join(&name)).expect("a stored result");
    }
    fake.state.lock().unwrap().refuse_deletes = true;
    assert!(crate::agent_jobs::collect(&ledger.store, &root, &results, &|_| None).is_empty());
    assert!(
        fake.results.join(format!("{job}.1")).exists(),
        "refused: kept"
    );
    let calls = fake.take_calls();
    assert!(
        calls.contains(&"GET /internal/v1/results".to_string()),
        "{calls:?}"
    );
    let delete = format!("DELETE /internal/v1/results/{job}.1");
    assert!(calls.contains(&delete), "{calls:?}");
    fake.state.lock().unwrap().refuse_deletes = false;
    assert!(crate::agent_jobs::collect(&ledger.store, &root, &results, &|_| None).is_empty());
    assert!(!fake.results.join(format!("{job}.1")).exists(), "swept");
    assert!(
        fake.results.join(format!("{job}.2")).exists(),
        "its current epoch"
    );
    assert!(
        fake.results.join(gate).exists(),
        "a gate's is the gate path's"
    );
    assert!(fake.take_calls().contains(&delete));
}

/// A loopback server answering each connection in turn with the next of
/// its scripted answers as soon as the request's head is in, then keeping
/// what else the client sent (a body sent after a refusal would show).
struct Scripted {
    url: String,
    seen: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    serving: Option<std::thread::JoinHandle<()>>,
}

impl Scripted {
    fn start(answers: Vec<String>) -> Self {
        Self::lingering(answers, Duration::from_millis(500))
    }

    /// As [`Self::start`], keeping each connection open up to `linger`
    /// after its answer (until the client closes it).
    fn lingering(answers: Vec<String>, linger: Duration) -> Self {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept_lines = Arc::clone(&lines);
        let serving = std::thread::spawn(move || {
            for answer in answers {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let request_line = head
                    .split(|b| *b == b'\r')
                    .next()
                    .map(|line| String::from_utf8_lossy(line).into_owned())
                    .unwrap_or_default();
                kept_lines.lock().unwrap().push(request_line);
                let _ = stream.write_all(answer.as_bytes());
                stream.set_read_timeout(Some(linger)).unwrap();
                let mut rest = Vec::new();
                let _ = stream.read_to_end(&mut rest);
                kept.lock().unwrap().push(rest);
            }
        });
        Self {
            url,
            seen,
            serving: Some(serving),
        }
    }

    /// What came after each request's head, once every answer is given.
    fn finish(mut self) -> Vec<Vec<u8>> {
        if let Some(serving) = self.serving.take() {
            serving.join().unwrap();
        }
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

/// An answer of `status` with a JSON body.
fn scripted_answer(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Whatever\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// What the client believes of the bridge's answers: a refusal sent
/// before a `PUT`'s body ends it with no body sent; an answer framed two
/// ways, or by a repeated length, is malformed; only an allowlisted error
/// code of an answer is ever shown. Reading a result, only a `404` is
/// evidence against it (the node's, [`remote::Unread::Unreadable`]): a
/// refusal, an unexpected status or a malformed answer is the bridge's
/// ([`remote::Unread::Unreached`]), and nothing is settled on it.
#[test]
#[allow(clippy::too_many_lines)]
fn the_bridges_answers_are_framed_strictly_and_said_without_their_bodies() {
    let dir = Scratch::new("admin-answers");
    let staged = dir.0.join("staged");
    std::fs::write(&staged, vec![1_u8; 4 * 1024 * 1024]).unwrap();
    let digest = spawn_cas::Digest::parse(&format!(
        "sha256:{}",
        core_sha256(&std::fs::read(&staged).unwrap())
    ))
    .unwrap();
    let published = remote::Published {
        digest,
        size: 4 * 1024 * 1024,
    };

    // HEAD misses; the PUT is refused as soon as its head is in.
    let script = Scripted::start(vec![
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        scripted_answer(413, r#"{"error":"too_large"}"#),
    ]);
    let bridge = remote::AdminBridge::new(&script.url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
    let started = Instant::now();
    let refused = bridge
        .publish(&staged, &published, &|| false)
        .expect_err("413");
    assert!(refused.contains("413 too_large"), "{refused}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "no wait for a body"
    );
    let seen = script.finish();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].is_empty(), "no body byte after the refusal");

    let job = "gate-0123456789ab-k3x9q2ma";
    let secret = "do-not-show-0123456789";
    for (answer, unreadable, shown) in [
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n".to_string(),
            false,
            None,
        ),
        ("garbage\r\n\r\n".to_string(), false, None),
        (
            scripted_answer(400, &format!(r#"{{"error":"{secret}"}}"#)),
            false,
            Some("400"),
        ),
        (
            scripted_answer(400, r#"{"error":"bad_result"}"#),
            false,
            Some("400 bad_result"),
        ),
        (
            scripted_answer(401, r#"{"error":"unauthorized"}"#),
            false,
            Some("401"),
        ),
        (
            scripted_answer(403, r#"{"error":"forbidden"}"#),
            false,
            Some("403"),
        ),
        (
            scripted_answer(404, r#"{"error":"not_found"}"#),
            true,
            Some("404"),
        ),
        // A status of four digits, or one run into its reason: no status.
        (
            "HTTP/1.1 4040 Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404x Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // A header's name with a space before its colon, or around it: no
        // token, so no length (never a 404 read as one).
        (
            "HTTP/1.1 404 Not Found\r\nContent-Length : 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not Found\r\n Content-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not Found\r\n: 0\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // A control byte in the reason: NUL, DEL, another CTL.
        (
            "HTTP/1.1 404 Not\0Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not\x7fFound\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not\x1bFound\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // A control byte in a header's value.
        (
            "HTTP/1.1 404 Not Found\r\nX-Note: a\0b\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // Not the protocol spoken.
        (
            "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // A status line cut off at a lone CR, then the end of the stream;
        // a head that never ends in a blank line; a bare LF.
        ("HTTP/1.1 404 Not Found\r".to_string(), false, None),
        (
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not Found\nContent-Length: 0\n\n".to_string(),
            false,
            None,
        ),
    ] {
        let script = Scripted::start(vec![answer.clone()]);
        let bridge =
            remote::AdminBridge::new(&script.url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
        let started = Instant::now();
        let unread = bridge.read_stored(job, 1, soon(), &|| false);
        let why = match (&unread, unreadable) {
            (Err(remote::Unread::Unreadable(why)), true)
            | (Err(remote::Unread::Unreached(why)), false) => why.clone(),
            other => panic!("{answer:?}: {other:?}"),
        };
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{answer:?}: not tried again"
        );
        assert!(!why.contains(secret), "{why}");
        if let Some(shown) = shown {
            assert!(why.contains(shown), "{why}");
        }
        script.finish();
    }
}
