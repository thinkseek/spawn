#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_core::node_proto::result::{ResultMeta, Signal, Termination};
use spawn_postgres::{PostgresStore, RemoteJobKind, RemoteJobState};

use super::Integrator;
use super::remote::tests::{self as fixtures, Ledger, Scratch};
use super::remote::{self, Primary, PrimaryOutcome, PrimaryRequest, PrimarySettings};
use crate::gate::GateFailure;

const BOOT: &str = "00000000000000018796a5b4c3d2e1f0";
const ADMIN_TOKEN: &str = "admin-bridge-test-token-0123456789";

struct NodeSim {
    store: Arc<PostgresStore>,
    node: String,
    seq: i64,
}

impl NodeSim {
    fn lease(&mut self, within: Duration) -> Option<Value> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            self.seq += 1;
            let body = json!({
                "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": fixtures::SPEC_SHA,
                "capacities": {"gate_sandbox": {"free": 4, "total": 4}},
                "tmpfs_budget_mb": {"free": 262_144, "total": 262_144},
                "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer",
            });
            let ans = self
                .store
                .node_gw_beat(&self.node, BOOT, self.seq, &body, |_| true)
                .expect("beat")
                .answer;
            if let Some(grant) = ans["grants"].as_array().and_then(|g| g.first()).cloned() {
                return Some(grant);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    fn finish(
        &self,
        results: &Path,
        grant: &Value,
        exit: Option<i64>,
        verdict: Option<&str>,
        stdout: &str,
        tweak: impl FnOnce(&mut ResultMeta),
    ) {
        let job = grant["job_id"].as_str().expect("job id");
        let epoch = grant["lease_epoch"].as_i64().expect("epoch");
        let given = granted_inputs(grant);
        let (mut meta, log) =
            fixtures::meta(job, epoch, exit, verdict, stdout, "warn\n", Some(&given));
        tweak(&mut meta);
        fixtures::store_result(results, &meta, &log);
        let line = meta.to_bytes();
        let mut result = serde_json::to_value(&meta).expect("result");
        result["result_sha256"] = json!(spawn_core::node_proto::codec::sha256_hex(&line));
        result["log_bytes"] = json!(meta.log_bytes.to_string());
        assert!(
            self.store
                .node_gw_result(&self.node, job, epoch, &result, |_| true)
                .expect("result")
                .answer
        );
    }
}

fn granted_inputs(grant: &Value) -> Value {
    let mut given = grant["spec"]["inputs"].clone();
    if let Some(obj) = given.as_object_mut() {
        obj.remove("repo");
    }
    given
}

fn verdict_for(word: &str, grant: &Value) -> String {
    let given = granted_inputs(grant);
    fixtures::verdict_on(
        word,
        given["base"].as_str().unwrap_or_default(),
        given["candidate"].as_str().unwrap_or_default(),
    )
}

fn shared_paths(settings: &PrimarySettings) -> (PathBuf, PathBuf) {
    match &settings.spool {
        remote::Spool::Shared { artifacts, results } => (artifacts.clone(), results.clone()),
        remote::Spool::Bridge(b) => panic!("not shared: {b:?}"),
    }
}

fn holds(controller: &Path, cargo: &Path) -> Value {
    json!({
        "registry": remote::registry_sha256(cargo).unwrap(),
        "pg": remote::PG_MAJOR,
        "web_lock": remote::web_lock(controller).unwrap().unwrap(),
        "toolchain": remote::toolchain_channel(controller).unwrap().unwrap(),
        "os": "linux",
        "arch": "x86_64",
    })
}

fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    move |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }
}

fn settings_of(pairs: &[(&str, &str)]) -> Result<Option<PrimarySettings>, String> {
    remote::primary_settings(lookup(pairs))
}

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
}

impl Fixture {
    fn new(case: &str, believe_reject: bool, wait: Duration) -> Self {
        let ledger = Ledger::new(&format!("primary_{case}"));
        let dir = Scratch::new(&format!("primary-{}", case.replace('_', "-")));
        let (repo, base, candidate) = fixtures::repository(&dir.0);
        let controller = fixtures::controller(&dir.0);
        fixtures::plant_synthetic_gate_slot(&controller);
        let cargo_home = dir.0.join("cargo");
        std::fs::create_dir_all(cargo_home.join("registry/index/x")).unwrap();
        std::fs::write(cargo_home.join("registry/index/x/crate"), "crate\n").unwrap();
        let settings = PrimarySettings {
            fallback: remote::Fallback::FallbackLocal,
            believe_reject,
            spool: remote::Spool::Shared {
                artifacts: dir.0.join("artifacts"),
                results: dir.0.join("results"),
            },
            cargo_home,
            queue_wait: wait,
            every: Duration::from_millis(20),
            limit: Duration::from_mins(2),
        };
        let primary = Primary::new(settings, dir.0.join("work"));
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
            test_database: false,
            d6_border: None,
            required_labels: &[],
        }
    }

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

#[test]
fn the_primary_path_is_off_unless_node_and_refuses_what_it_does_not_know() {
    for pairs in [
        &[][..],
        &[("SPAWN_GATE_REMOTE", "")],
        &[
            ("SPAWN_GATE_REMOTE", " local "),
            ("SPAWN_GATE_REMOTE_BELIEVE_REJECT", "1"),
            ("SPAWN_NODE_ARTIFACTS", "/a"),
            ("SPAWN_NODE_RESULTS", "/r"),
        ],
    ] {
        assert_eq!(settings_of(pairs), Ok(None));
    }
    for unknown in ["nodes", "remote", "1", "NODE"] {
        let refused = settings_of(&[
            ("SPAWN_GATE_REMOTE", unknown),
            ("SPAWN_NODE_ARTIFACTS", "/a"),
            ("SPAWN_NODE_RESULTS", "/r"),
            ("CARGO_HOME", "/c"),
        ])
        .expect_err(unknown);
        assert!(refused.contains("SPAWN_GATE_REMOTE"), "{refused}");
    }
}

#[test]
fn m3a_an_acceptance_on_the_jobs_own_inputs_is_believed() {
    let world = Fixture::new("m3a_accepts", false, Duration::from_secs(30));
    let mut node = world.node("n1");
    let (artifacts_dir, results) = shared_paths(&world.primary.settings);
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_secs(30)).expect("grant");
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
    let grant = ran.join().unwrap();
    let PrimaryOutcome::Believed(b) = outcome else {
        panic!("not believed: {outcome:?}");
    };
    assert!(b.verdict.accepted && b.belief == "M3a" && b.job_id == grant["job_id"]);
    assert_eq!(b.given, granted_inputs(&grant));
    assert_eq!(
        (
            &b.given["base"],
            &b.given["candidate"],
            &b.given["controller"]
        ),
        (
            &json!(world.base),
            &json!(world.candidate),
            &json!("3".repeat(40))
        )
    );
    assert_eq!(
        b.given["scenarios_sha256"].as_str(),
        super::inputs::scenarios_sha256(&world.scenarios).as_deref()
    );
    assert_eq!(
        (&b.env["runner"], &b.env["host"]),
        (&json!("node:n1"), &json!("n252-host"))
    );
    assert_eq!(world.ledger.strikes("n1"), (0, false));
    let row = world.ledger.store.remote_job(&b.job_id).unwrap().unwrap();
    assert_eq!(
        (
            row.kind,
            row.state(),
            row.task_id,
            row.judging_id.as_deref()
        ),
        (
            RemoteJobKind::Gate,
            RemoteJobState::Completed,
            Some(7),
            Some("0123456789ab0123456789abcdef")
        )
    );
    assert_eq!(
        row.requires,
        holds(&world.controller, &world.primary.settings.cargo_home)
    );
    let urls = grant["spec"]["artifact_urls"].as_array().unwrap();
    let roles: Vec<&str> = urls
        .iter()
        .map(|u| u["role"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        roles,
        ["delta_bundle", "baseline_bundle", "controller_pack"]
    );
    let artifacts = remote::Artifacts::new(artifacts_dir.clone());
    for url in urls {
        let digest = spawn_cas::Digest::parse(url["digest"].as_str().unwrap()).unwrap();
        let bytes = std::fs::read(artifacts.path_of(&digest)).unwrap();
        spawn_cas::verify_reader(&mut bytes.as_slice(), &digest).unwrap();
    }
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(artifacts_dir.join(remote::REGISTRY_MANIFEST)).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["registry"], row.requires["registry"]);
    assert!(!grant["spec"]["env"].to_string().contains("postgres"));
    world.no_task_record();
    assert!(world.ledger.records("remote_job.host_fault").is_empty());
}

#[derive(Clone, Copy)]
enum Tweak {
    None,
    WrapperErr(&'static str),
    Signal(u64),
    TimedOut,
    SelfFenced,
}

impl Tweak {
    fn apply(self, meta: &mut ResultMeta) {
        match self {
            Self::None => {}
            Self::WrapperErr(e) => meta.wrapper_error = Some(e.into()),
            Self::Signal(s) => meta.signal = Some(Signal::Number(s)),
            Self::TimedOut => meta.termination = Termination::TimedOut,
            Self::SelfFenced => meta.termination = Termination::SelfFenced,
        }
    }
}

struct FaultRow {
    evidence: &'static str,
    exit: Option<i64>,
    fact: Option<&'static str>,
    stdout: &'static str,
    tweak: Tweak,
    strikes: i32,
    next: Option<&'static str>,
    state: RemoteJobState,
}

impl FaultRow {
    const fn new(
        evidence: &'static str,
        exit: Option<i64>,
        fact: Option<&'static str>,
        strikes: i32,
        next: Option<&'static str>,
    ) -> Self {
        Self {
            evidence,
            exit,
            fact,
            stdout: "",
            tweak: Tweak::None,
            strikes,
            next,
            state: RemoteJobState::FallbackLocal,
        }
    }

    const fn stdout(mut self, stdout: &'static str) -> Self {
        self.stdout = stdout;
        self
    }

    const fn tweak(mut self, tweak: Tweak) -> Self {
        self.tweak = tweak;
        self
    }

    const fn state(mut self, state: RemoteJobState) -> Self {
        self.state = state;
        self
    }
}

const FL: Option<&str> = Some("fallback_local");
const Q: Option<&str> = Some("queued");

const FAULT_ROWS: &[FaultRow] = &[
    FaultRow::new(
        "cannot_judge",
        Some(6),
        Some(r#"{"v":1,"cannot_judge":true,"scenario":"t029.sh","reason":"no user scopes"}"#),
        0,
        FL,
    ),
    FaultRow::new(
        "cannot_judge",
        Some(6),
        Some(
            r#"{"v":1,"cannot_judge":true,"scenario":"dependencies","reason":"offline crate missing"}"#,
        ),
        1,
        Q,
    ),
    // Stale gate cargo registry: the missing-crate case is classified by gate.sh
    // as a base host_fault naming the crate, so it routes host_fault/queued and
    // never lands as an aborted mission halt.
    FaultRow::new(
        "host_fault",
        Some(6),
        Some(
            r#"{"v":1,"host_fault":true,"scenario":"dependencies","on":"base","runs":"1","reason":"the gate cargo registry is missing anstream v1.0.0 required by the locked dependency graph (cargo metadata --offline failed to download it); refresh the gate CARGO_HOME with cargo fetch --locked"}"#,
        ),
        1,
        Q,
    ),
    // The gate revision already deployed on nodes emits only the bare
    // dependencies cannot_judge fact; the offline download signature is in the
    // captured stdout. The control plane reclassifies that shape itself as a
    // base host fault, so the fleet is repaired by the binary rollout without
    // a gate.sh redeploy.
    FaultRow::new(
        "host_fault",
        Some(6),
        Some(r#"{"v":1,"cannot_judge":true,"scenario":"dependencies","runs":"1"}"#),
        1,
        Q,
    )
    .stdout(
        "| metadata: error: failed to download `anstream v1.0.0`\n\
         | metadata: Caused by:\n\
         | metadata:   attempting to make an HTTP request, but --offline was specified\n",
    ),
    FaultRow::new(
        "main_red",
        Some(6),
        Some(
            r#"{"v":1,"host_fault":true,"on":"main","scenario":"check-tests.sh","runs":"1, 1","failures":[{"test":"a::b","message":"m"}]}"#,
        ),
        0,
        FL,
    ),
    FaultRow::new(
        "host_fault",
        Some(6),
        Some(
            r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"base","runs":"2","reason":"r"}"#,
        ),
        1,
        Q,
    ),
    FaultRow::new("aborted", Some(2), None, 1, Q),
    FaultRow::new("aborted", Some(3), None, 1, Q),
    FaultRow::new("base_disagrees", Some(4), None, 1, Q).stdout(
        "| check-x.sh exited 1, then 0 on the base: a harness error, not a verdict; \
         the gate aborts\n| stage gate aborted 12ms base: check-x.sh again \
         (unsolved needs two runs that agree)\n",
    ),
    FaultRow::new("aborted", Some(4), None, 1, Q).stdout("| nothing\n"),
    FaultRow::new(
        "no_room",
        Some(5),
        Some(
            r#"{"v":1,"no_room":true,"free_kb":10,"min_gb":8,"tmpdir":"/data01/spawn-node/w/0/t"}"#,
        ),
        1,
        Q,
    ),
    FaultRow::new("aborted", Some(5), None, 1, Q),
    FaultRow::new("aborted", Some(6), None, 1, Q),
    FaultRow::new("wrapper_error", None, None, 1, Q).tweak(Tweak::WrapperErr("digest_mismatch")),
    FaultRow::new("signal", None, None, 1, Q).tweak(Tweak::Signal(9)),
    FaultRow::new("signal", Some(137), None, 1, Q),
    FaultRow::new("timed_out", None, None, 1, FL).tweak(Tweak::TimedOut),
    FaultRow::new(
        "unread_version",
        Some(0),
        Some(r#"{"v":2,"verdict":"accepted"}"#),
        0,
        FL,
    ),
    FaultRow::new("self_fenced", Some(0), Some("ACCEPTED"), 0, None)
        .tweak(Tweak::SelfFenced)
        .state(RemoteJobState::Completed),
];

#[test]
fn every_fault_row_is_settled_on_the_ledger_and_judged_here() {
    let world = Fixture::new("fault_rows", false, Duration::from_millis(400));
    for (index, c) in FAULT_ROWS.iter().enumerate() {
        let name = format!("row{index}");
        let mut node = world.node(&name);
        let (_, results) = shared_paths(&world.primary.settings);
        let ran = std::thread::spawn(move || {
            let grant = node.lease(Duration::from_secs(30)).expect("grant");
            let verdict = c.fact.map(|f| {
                if f == "ACCEPTED" {
                    verdict_for("accepted", &grant)
                } else {
                    f.to_string()
                }
            });
            node.finish(
                &results,
                &grant,
                c.exit,
                verdict.as_deref(),
                c.stdout,
                |m| {
                    c.tweak.apply(m);
                },
            );
            grant["job_id"].as_str().unwrap().to_string()
        });
        let outcome = world
            .primary
            .judge(&world.ledger.store, &world.request(), &|| false);
        let job = ran.join().unwrap();
        let PrimaryOutcome::Local { why, .. } = outcome else {
            panic!("not judged locally: {outcome:?}");
        };
        let row = world.ledger.store.remote_job(&job).unwrap().unwrap();
        assert_eq!(row.state(), c.state, "{name} {}: {why}", c.evidence);
        assert_eq!(world.ledger.strikes(&name), (c.strikes, false), "{name}");
        let faults: Vec<Value> = world
            .ledger
            .records("remote_job.host_fault")
            .into_iter()
            .filter(|f| f["job_id"] == job.as_str())
            .collect();
        match c.next {
            Some(next) => {
                assert_eq!(faults.len(), 1, "{name}: {faults:?}");
                assert_eq!(
                    (
                        &faults[0]["evidence"],
                        &faults[0]["next"],
                        &faults[0]["strike"]
                    ),
                    (&json!(c.evidence), &json!(next), &json!(c.strikes == 1))
                );
                assert!(faults[0].get("judging").is_none());
            }
            None => assert!(faults.is_empty(), "{name}: {faults:?}"),
        }
        if c.evidence == "aborted" && c.exit == Some(5) {
            assert!(!why.contains("measured"), "NB9: {why}");
        }
    }
    world.no_task_record();
}

#[test]
fn node_required_queues_an_owners_landing_gate_on_a_node_and_never_here() {
    let world = Fixture::new("owner_required", true, Duration::from_millis(300));
    let (marker, gate_script) = (
        world.dir.0.join("owner-gate-ran"),
        world.dir.0.join("owner-gate.sh"),
    );
    std::fs::write(
        &gate_script,
        format!("#!/bin/sh\necho ran >>\"{}\"\n", marker.display()),
    )
    .unwrap();
    let request: super::owner::Request = serde_json::from_value(json!({
        "request": 4242, "source": "/nowhere/source.git", "commit": world.candidate,
    }))
    .unwrap();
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
    let room = crate::gate::Room::from_env(|_| None).measured_by(
        |_| Some(u64::MAX),
        || Some(u64::MAX),
        |_| Ok(()),
    );
    let integrator = |tag: &str| {
        Integrator::new(
            world.dir.0.join(format!("host-{tag}")),
            gate_script.clone(),
            Vec::new(),
            room.clone(),
            super::DEFAULT_GATES,
        )
    };
    let store = &world.ledger.store;
    let refused = integrator("refused")
        .with_remote_primary_from(lookup(&[("SPAWN_GATE_REMOTE", "node-required")]));
    assert!(matches!(
        refused.judge.owner_on_node(store, &request, &gate),
        Some(Err(why)) if why.contains("SPAWN_")
    ));
    let work = world.dir.0.join("owner-work");
    assert!(matches!(
        refused.judge.owner_gate_here(store, &request, &world.controller, &work, &gate),
        Err(Ok(super::owner::Judged::NoVerdict(why))) if why.contains("remote_required")
    ));
    let required = integrator("required").with_remote_primary(
        PrimarySettings {
            fallback: remote::Fallback::RemoteRequired,
            ..world.primary.settings.clone()
        },
        world.dir.0.join("owner-node"),
    );
    assert!(matches!(
        required.judge.owner_on_node(store, &request, &gate),
        Some(Err(why)) if why.contains("no node leased")
    ));
    let jobs = world
        .ledger
        .admin()
        .query(
            "select job_id, priority, task_id, state from spawn_remote_jobs where kind = 'gate'",
            &[],
        )
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].get::<_, String>(0).starts_with("owner-"));
    assert_eq!(
        (
            jobs[0].get::<_, i32>(1),
            jobs[0].get::<_, Option<i64>>(2),
            jobs[0].get::<_, String>(3),
        ),
        (remote::OWNER_PRIORITY, None, "fallback_local".to_string())
    );
    assert!(!marker.exists());
}

fn write_token_file(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

fn default_token_file(dir: &Path, name: &str) -> PathBuf {
    write_token_file(dir, name, &format!("{ADMIN_TOKEN}\n"), 0o600)
}

fn bridge_pairs<'a>(url: &'a str, token: &'a str) -> Vec<(&'static str, &'a str)> {
    vec![
        ("SPAWN_GATE_REMOTE", "node-required"),
        (remote::ADMIN_URL_ENV, url),
        (remote::ADMIN_TOKEN_FILE_ENV, token),
        ("CARGO_HOME", "/c"),
    ]
}

#[test]
fn the_primary_path_reaches_a_remote_gateway_through_its_admin_bridge_only_whole() {
    let dir = Scratch::new("admin-settings");
    let token_path = default_token_file(&dir.0, "admin.token");
    let token = token_path.to_string_lossy().to_string();
    for url in [
        "http://127.0.0.1:18097",
        "http://127.0.0.1:18097/",
        " http://127.0.0.2:9 ",
        "http://[::1]:18097",
    ] {
        let on = settings_of(&bridge_pairs(url, &token)).unwrap().unwrap();
        assert!(matches!(on.spool, remote::Spool::Bridge(_)), "{url}");
        assert_eq!(on.fallback, remote::Fallback::RemoteRequired);
        assert!(!format!("{on:?}").contains(ADMIN_TOKEN));
    }

    let url = "http://127.0.0.1:18097";
    let assert_refused = |pairs: &[(&str, &str)]| {
        let err = settings_of(pairs)
            .err()
            .unwrap_or_else(|| panic!("{pairs:?} is taken"));
        assert!(
            err.contains("SPAWN_") && !err.contains(ADMIN_TOKEN),
            "{pairs:?}: {err}"
        );
    };
    for bad_url in [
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
        assert_refused(&bridge_pairs(bad_url, &token));
    }
    for extra in [
        vec![
            ("SPAWN_GATE_REMOTE", "node"),
            (remote::ADMIN_URL_ENV, url),
            ("CARGO_HOME", "/c"),
        ],
        vec![
            ("SPAWN_GATE_REMOTE", "node"),
            (remote::ADMIN_TOKEN_FILE_ENV, &token),
            ("CARGO_HOME", "/c"),
        ],
        [
            bridge_pairs(url, &token),
            vec![(remote::ARTIFACTS_ENV, "/a"), (remote::RESULTS_ENV, "/r")],
        ]
        .concat(),
        [bridge_pairs(url, &token), vec![(remote::RESULTS_ENV, "/r")]].concat(),
    ] {
        assert_refused(&extra);
    }
    let link = dir.0.join("link.token");
    std::os::unix::fs::symlink(&token_path, &link).unwrap();
    let tok_nl = format!("{ADMIN_TOKEN}\n");
    for file in [
        PathBuf::from("relative.token"),
        write_token_file(&dir.0, "short.token", "short-token\n", 0o600),
        write_token_file(&dir.0, "open.token", &tok_nl, 0o644),
        dir.0.join("missing.token"),
        write_token_file(&dir.0, "exec.token", &tok_nl, 0o700),
        link,
        write_token_file(&dir.0, "huge.token", &"x".repeat(4097), 0o600),
    ] {
        assert_refused(&bridge_pairs(url, &file.to_string_lossy()));
    }
    let shared = settings_of(&[
        ("SPAWN_GATE_REMOTE", "node"),
        (remote::ARTIFACTS_ENV, "/a"),
        (remote::RESULTS_ENV, "/r"),
        ("CARGO_HOME", "/c"),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(
        shared.spool,
        remote::Spool::Shared {
            artifacts: PathBuf::from("/a"),
            results: PathBuf::from("/r"),
        }
    );
}

#[derive(Default)]
struct SweepState {
    calls: Vec<(String, String, bool)>,
    refuse_deletes: bool,
}

struct FakeSweepBridge {
    url: String,
    results: PathBuf,
    state: Arc<Mutex<SweepState>>,
    server: Arc<tiny_http::Server>,
    serving: Option<std::thread::JoinHandle<()>>,
}

impl FakeSweepBridge {
    fn start(results: PathBuf) -> Self {
        use tiny_http::Response;
        std::fs::create_dir_all(&results).unwrap();
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let state = Arc::new(Mutex::new(SweepState::default()));
        let (srv, st, spool) = (Arc::clone(&server), Arc::clone(&state), results.clone());
        let serving = std::thread::spawn(move || {
            for mut req in srv.incoming_requests() {
                let (method, target) = (req.method().as_str().to_string(), req.url().to_string());
                let auth = req
                    .headers()
                    .iter()
                    .filter(|h| h.field.equiv("Authorization"))
                    .map(|h| h.value.as_str().to_string())
                    .collect::<Vec<_>>()
                    == [format!("Bearer {ADMIN_TOKEN}")];
                let _ = req.as_reader().read_to_end(&mut Vec::new());
                let mut s = st.lock().unwrap();
                s.calls.push((method.clone(), target.clone(), auth));
                let status = |c: u16| Response::from_data(Vec::new()).with_status_code(c);
                let resp = if !auth {
                    status(401)
                } else if method == "GET" && target.starts_with("/internal/v1/results") {
                    let mut names: Vec<String> = std::fs::read_dir(&spool)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter(|e| e.file_type().is_ok_and(|k| k.is_dir()))
                        .filter_map(|e| e.file_name().into_string().ok())
                        .collect();
                    names.sort();
                    Response::from_data(
                        json!({"results": names, "next_after": Value::Null})
                            .to_string()
                            .into_bytes(),
                    )
                    .with_status_code(200)
                } else if let Some(rest) = target.strip_prefix("/internal/v1/results/")
                    && method == "DELETE"
                {
                    if s.refuse_deletes {
                        status(503)
                    } else if std::fs::remove_dir_all(spool.join(rest)).is_ok() {
                        status(200)
                    } else {
                        status(404)
                    }
                } else {
                    status(404)
                };
                drop(s);
                let _ = req.respond(resp);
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

    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().calls)
            .into_iter()
            .map(|(m, t, auth)| {
                assert!(auth, "{m} {t} without token");
                format!("{m} {t}")
            })
            .collect()
    }
}

impl Drop for FakeSweepBridge {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(h) = self.serving.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn the_bridge_sweep_removes_settled_agent_results_and_retries_a_refused_delete() {
    let ledger = Ledger::new("agent_sweep_bridge");
    let dir = Scratch::new("agent-sweep-bridge");
    let fake = FakeSweepBridge::start(dir.0.join("gateway-results"));
    let token = default_token_file(&dir.0, "sweep.token")
        .to_string_lossy()
        .to_string();
    let root = dir.0.join("host");
    let results = super::AgentResults::configured(
        &root,
        &lookup(&[
            (remote::ADMIN_URL_ENV, &fake.url),
            (remote::ADMIN_TOKEN_FILE_ENV, &token),
        ]),
    )
    .unwrap()
    .unwrap();
    let job = "agent-0123456789ab-k3x9q2ma";
    let spec = spawn_postgres::RemoteJobSpec {
        job_id: job.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(42),
        spec: json!({
            "timeout_s": 14_400,
            "inputs": {"engine": "claude", "terminal": job,
                       "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                       "prompt_mode": "interactive"}
        }),
        requires: std::collections::BTreeMap::new(),
        cost: std::collections::BTreeMap::from([("agent_claude".to_string(), 1)]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: Some("mac24".to_string()),
        required_labels: Vec::new(),
    };
    ledger.store.remote_job_enqueue(&spec).unwrap();
    ledger
        .admin()
        .execute(
            "update spawn_remote_jobs set lease_epoch = 2, result = null where job_id = $1",
            &[&job],
        )
        .unwrap();
    let gate = "gate-0123456789ab-k3x9q2ma.1";
    for name in [format!("{job}.1"), format!("{job}.2"), gate.to_string()] {
        std::fs::create_dir_all(fake.results.join(&name)).unwrap();
    }
    fake.state.lock().unwrap().refuse_deletes = true;
    assert!(crate::agent_jobs::collect(&ledger.store, &root, &results, &|_| None).is_empty());
    assert!(fake.results.join(format!("{job}.1")).exists());
    let calls = fake.take_calls();
    let delete = format!("DELETE /internal/v1/results/{job}.1");
    assert!(calls.contains(&"GET /internal/v1/results".to_string()) && calls.contains(&delete));
    fake.state.lock().unwrap().refuse_deletes = false;
    assert!(crate::agent_jobs::collect(&ledger.store, &root, &results, &|_| None).is_empty());
    assert!(!fake.results.join(format!("{job}.1")).exists());
    assert!(fake.results.join(format!("{job}.2")).exists() && fake.results.join(gate).exists());
    assert!(fake.take_calls().contains(&delete));
}

struct Scripted {
    url: String,
    seen: Arc<Mutex<Vec<Vec<u8>>>>,
    serving: Option<std::thread::JoinHandle<()>>,
}

impl Scripted {
    fn start(answers: Vec<String>) -> Self {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        let serving = std::thread::spawn(move || {
            for answer in answers {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let _ = stream.write_all(answer.as_bytes());
                stream
                    .set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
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

    fn finish(mut self) -> Vec<Vec<u8>> {
        if let Some(h) = self.serving.take() {
            h.join().unwrap();
        }
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

fn scripted_answer(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Whatever\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn the_bridges_answers_are_framed_strictly_and_said_without_their_bodies() {
    let dir = Scratch::new("admin-answers");
    let token = default_token_file(&dir.0, "ans.token");
    let staged = dir.0.join("staged");
    let payload = vec![1_u8; 4 * 1024 * 1024];
    std::fs::write(&staged, &payload).unwrap();
    let published = remote::Published {
        digest: spawn_cas::Digest::parse(&format!(
            "sha256:{}",
            spawn_core::node_proto::codec::sha256_hex(&payload)
        ))
        .unwrap(),
        size: payload.len() as u64,
    };
    let script = Scripted::start(vec![
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        scripted_answer(413, r#"{"error":"too_large"}"#),
    ]);
    let bridge = remote::AdminBridge::new(&script.url, &token).unwrap();
    let started = Instant::now();
    let refused = bridge
        .publish(&staged, &published, &|| false)
        .expect_err("413");
    assert!(refused.contains("413 too_large") && started.elapsed() < Duration::from_secs(3));
    let seen = script.finish();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].is_empty());

    let (job, secret) = ("gate-0123456789ab-k3x9q2ma", "do-not-show-0123456789");
    let check = |answer: String, unreadable: bool, shown: Option<&str>| {
        let script = Scripted::start(vec![answer.clone()]);
        let bridge = remote::AdminBridge::new(&script.url, &token).unwrap();
        let started = Instant::now();
        let unread = bridge.read_stored(job, 1, Instant::now() + Duration::from_mins(1), &|| false);
        let why = match (&unread, unreadable) {
            (Err(remote::Unread::Unreadable(w)), true)
            | (Err(remote::Unread::Unreached(w)), false) => w.clone(),
            other => panic!("{answer:?}: {other:?}"),
        };
        assert!(
            started.elapsed() < Duration::from_secs(10) && !why.contains(secret),
            "{why}"
        );
        if let Some(s) = shown {
            assert!(why.contains(s), "{why}");
        }
        script.finish();
    };
    for raw in [
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n",
        "garbage\r\n\r\n",
        "HTTP/1.1 4040 Not Found\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 404x Not Found\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 404 Not Found\r\nContent-Length : 0\r\n\r\n",
        "HTTP/1.1 404 Not Found\r\n Content-Length: 0\r\n\r\n",
        "HTTP/1.1 404 Not Found\r\n: 0\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 404 Not\0Found\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 404 Not\x7fFound\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 404 Not\x1bFound\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 404 Not Found\r\nX-Note: a\0b\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 404 Not Found\r",
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n",
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r",
        "HTTP/1.1 404 Not Found\nContent-Length: 0\n\n",
    ] {
        check(raw.to_string(), false, None);
    }
    for (code, body, unreadable, shown) in [
        (400, format!(r#"{{"error":"{secret}"}}"#), false, "400"),
        (
            400,
            r#"{"error":"bad_result"}"#.to_string(),
            false,
            "400 bad_result",
        ),
        (401, r#"{"error":"unauthorized"}"#.to_string(), false, "401"),
        (403, r#"{"error":"forbidden"}"#.to_string(), false, "403"),
        (404, r#"{"error":"not_found"}"#.to_string(), true, "404"),
    ] {
        check(scripted_answer(code, &body), unreadable, Some(shown));
    }
}

#[test]
fn host_fault_under_remote_required_retains_bounded_redacted_log_tail() {
    let secret = "postgres://spawn:s3cr3tpass@db.internal:5432/spawn";
    let token = "Bearer sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";
    let head_padding = "A".repeat(remote::REMOTE_LOG_TAIL_BYTES * 2);
    let tail_marker = "FAILED check-tests.sh: Permission denied (os error 13)";
    let huge = format!("{head_padding}\nurl={secret}\nauth: {token}\n{tail_marker}\n");
    let tailed = remote::redacted_log_tail(huge.as_bytes());
    assert!(tailed.len() <= remote::REMOTE_LOG_TAIL_BYTES);
    assert!(tailed.contains(tail_marker), "{tailed}");
    assert!(tailed.contains(spawn_core::redact::REDACTED), "{tailed}");
    assert!(!tailed.contains("s3cr3tpass"), "{tailed}");
    assert!(!tailed.contains("sk-ant-api03-"), "{tailed}");

    for on in ["candidate and base", "base"] {
        let mut world = Fixture::new("host_fault_log", true, Duration::from_secs(5));
        world.primary.settings.fallback = remote::Fallback::RemoteRequired;
        let (_, results) = shared_paths(&world.primary.settings);
        let mut node = world.node("n199");
        let stdout_log = huge.clone();
        let on_owned = on.to_string();
        let ran = std::thread::spawn(move || {
            let grant = node.lease(Duration::from_secs(5)).expect("lease");
            let given = granted_inputs(&grant);
            let verdict = json!({
                "v": 1,
                "host_fault": true,
                "scenario": "check-tests.sh",
                "on": on_owned,
                "runs": "1, then 1 on the candidate; 1, then 1 on the base",
                "reason": "check-tests.sh failed twice: host fault",
                "base": given["base"],
                "candidate": given["candidate"],
            })
            .to_string();
            node.finish(
                &results,
                &grant,
                Some(6),
                Some(&verdict),
                &stdout_log,
                |meta| {
                    meta.seconds = 604;
                },
            );
        });
        let outcome = world
            .primary
            .judge(&world.ledger.store, &world.request(), &|| false);
        ran.join().unwrap();
        let (failure, gate_ms) = match outcome {
            PrimaryOutcome::Unjudged(u) => {
                (remote::remote_required_with_log(&u.why, u.log), u.gate_ms)
            }
            PrimaryOutcome::Refused {
                why, log, gate_ms, ..
            } => (remote::remote_required_with_log(&why, log), gate_ms),
            other => panic!("expected Unjudged or Refused for on={on:?}, got {other:?}"),
        };
        assert!(
            gate_ms > 0,
            "remote host_fault outcome must propagate real gate_ms for on={on}, got {gate_ms}"
        );
        let gated = super::verdicts::aborted(&failure);
        let log = gated["log"].as_str().expect("log string");
        assert!(!log.is_empty(), "on={on}");
        assert!(log.len() <= remote::REMOTE_LOG_TAIL_BYTES, "on={on}");
        assert!(log.contains(tail_marker), "on={on}: {log}");
        assert!(!log.contains("s3cr3tpass"), "on={on}: {log}");
        assert!(!log.contains("sk-ant-api03-"), "on={on}: {log}");
        assert!(gated["reason"].as_str().unwrap().contains("host_fault"));
    }
}

#[test]
fn base_host_fault_and_exit_3_retry_peer_and_poison_refunds_strikes() {
    // 1. Single-node exit 6 (on="base", 056.sh) and single-node exit 3 retry on peer node and succeed.
    for (tag, first_exit, first_fact) in [
        (
            "base_hf_retry",
            Some(6),
            Some(
                r#"{"v":1,"host_fault":true,"scenario":"056.sh","on":"base","runs":"2","reason":"056.sh exited 2 on the base"}"#,
            ),
        ),
        ("exit3_retry", Some(3), None),
    ] {
        let mut world = Fixture::new(tag, true, Duration::from_secs(5));
        world.primary.settings.fallback = remote::Fallback::RemoteRequired;
        let (_, results) = shared_paths(&world.primary.settings);
        let mut sick = world.node("n199");
        let mut healthy = world.node("n252");
        let (sick_done_tx, sick_done_rx) = std::sync::mpsc::channel();
        let res1 = results.clone();
        let t1 = std::thread::spawn(move || {
            let grant = sick.lease(Duration::from_secs(5)).expect("sick lease");
            sick.finish(&res1, &grant, first_exit, first_fact, "bad host\n", |_| {});
            let _ = sick_done_tx.send(());
            grant["job_id"].as_str().unwrap().to_string()
        });
        let res2 = results.clone();
        let t2 = std::thread::spawn(move || {
            sick_done_rx.recv().expect("sick peer finished first");
            let grant = healthy
                .lease(Duration::from_secs(10))
                .expect("healthy peer lease after requeue");
            let v = verdict_for("accepted", &grant);
            healthy.finish(&res2, &grant, Some(0), Some(&v), "ok\n", |_| {});
        });
        let outcome = world
            .primary
            .judge(&world.ledger.store, &world.request(), &|| false);
        let job_id = t1.join().unwrap();
        t2.join().unwrap();
        assert!(
            matches!(outcome, PrimaryOutcome::Believed(ref b) if b.verdict.accepted),
            "{tag}: expected Believed(accepted), got {outcome:?}"
        );
        let row = world.ledger.store.remote_job(&job_id).unwrap().unwrap();
        assert_eq!(row.state(), RemoteJobState::Completed, "{tag}");
        assert_eq!(world.ledger.strikes("n199"), (1, false), "{tag}");
        assert_eq!(world.ledger.strikes("n252"), (0, false), "{tag}");
    }

    // 2. Shared base host_fault across two nodes triggers poison-pill strike refund
    //    and preserves structured HostFault under RemoteRequired.
    let mut world = Fixture::new("base_hf_poison", true, Duration::from_secs(5));
    world.primary.settings.fallback = remote::Fallback::RemoteRequired;
    let (_, results) = shared_paths(&world.primary.settings);
    let n1 = world.node("n199");
    let n2 = world.node("n252");
    let run_fault = |mut node: NodeSim, res: PathBuf| {
        std::thread::spawn(move || {
            let grant = node.lease(Duration::from_secs(10)).expect("lease");
            let given = granted_inputs(&grant);
            let verdict = json!({
                "v": 1,
                "host_fault": true,
                "scenario": "056.sh",
                "on": "base",
                "runs": "2",
                "reason": "056.sh exited 2 on the base",
                "base": given["base"],
                "candidate": given["candidate"],
            })
            .to_string();
            node.finish(
                &res,
                &grant,
                Some(6),
                Some(&verdict),
                "056.sh base harness fault\n",
                |_| {},
            );
            grant["job_id"].as_str().unwrap().to_string()
        })
    };
    let h1 = run_fault(n1, results.clone());
    let h2 = run_fault(n2, results);
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| false);
    let job_id = h1.join().unwrap();
    let job_id2 = h2.join().unwrap();
    assert_eq!(job_id, job_id2);
    assert_eq!(world.ledger.strikes("n199"), (0, false));
    assert_eq!(world.ledger.strikes("n252"), (0, false));
    let PrimaryOutcome::Unjudged(u) = outcome else {
        panic!("expected Unjudged preserving HostFault, got {outcome:?}");
    };
    assert!(
        matches!(
            u.failure,
            Some(GateFailure::HostFault { ref scenario, ref on, .. })
                if scenario == "056.sh" && on == "base"
        ),
        "expected structured HostFault(056.sh, base), got {:?}",
        u.failure
    );
    assert!(u.log.contains("056.sh base harness fault"), "{}", u.log);
}

#[test]
fn cargo_lock_change_invalidates_cached_registry_manifest() {
    let dir = Scratch::new("primary-lock-invalidation");
    let (repo, base, candidate) = fixtures::repository(&dir.0);
    let controller = fixtures::controller(&dir.0);
    fixtures::plant_synthetic_gate_slot(&controller);
    std::fs::create_dir_all(controller.join("src")).unwrap();
    std::fs::write(controller.join("src/lib.rs"), "").unwrap();
    std::fs::write(
        controller.join("Cargo.toml"),
        "[package]\nname = \"dummy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        controller.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"dummy\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let cargo_home = dir.0.join("cargo");
    std::fs::create_dir_all(cargo_home.join("registry/index/x")).unwrap();
    std::fs::write(cargo_home.join("registry/index/x/crate"), "v1\n").unwrap();
    let settings = PrimarySettings {
        fallback: remote::Fallback::FallbackLocal,
        believe_reject: false,
        spool: remote::Spool::Shared {
            artifacts: dir.0.join("artifacts"),
            results: dir.0.join("results"),
        },
        cargo_home: cargo_home.clone(),
        queue_wait: Duration::from_secs(5),
        every: Duration::from_millis(20),
        limit: Duration::from_mins(2),
    };
    let primary = Primary::new(settings, dir.0.join("work"));
    let scenarios = controller.join("rsi/scenarios");
    let req = PrimaryRequest {
        task: Some(7),
        whose: "task 7".to_string(),
        priority: None,
        prefix: "gate",
        judging_id: Some("0123456789ab0123456789abcdef".to_string()),
        repo: &repo,
        base: &base,
        candidate: &candidate,
        scenarios: &scenarios,
        scenario: None,
        gate_env: &[],
        test_database: false,
        d6_border: None,
        required_labels: &[],
    };

    let first = primary.publish(&req, &|| false).expect("first publish");
    let first_reg = first.requires["registry"].clone();
    assert_eq!(first_reg, remote::registry_sha256(&cargo_home).unwrap());

    // Mutate registry without changing Cargo.lock: 1h cache still serves first_reg.
    std::fs::write(cargo_home.join("registry/index/x/crate"), "v2\n").unwrap();
    let cached = primary.publish(&req, &|| false).expect("cached publish");
    assert_eq!(cached.requires["registry"], first_reg);

    // Updating Cargo.lock invalidates the registry cache immediately.
    std::fs::write(
        controller.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"dummy\"\nversion = \"0.1.1\"\n",
    )
    .unwrap();
    std::fs::write(
        controller.join("Cargo.toml"),
        "[package]\nname = \"dummy\"\nversion = \"0.1.1\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let refreshed = primary.publish(&req, &|| false).expect("refreshed publish");
    let expected_v2 = remote::registry_sha256(&cargo_home).unwrap();
    assert_ne!(first_reg, expected_v2);
    assert_eq!(refreshed.requires["registry"], expected_v2);
}
