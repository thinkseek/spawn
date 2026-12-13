//! Remote agent sessions (AR-5C): the arguments, the prompt and the job a
//! delivery queues; how a node's agent result ends; and, against a real
//! ledger (`SPAWN_TEST_DATABASE_URL`, a schema of each test's own) with a
//! node simulated as the gateway drives it, a delivery and the collection
//! of the work a node returns, through every way it can fail.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use spawn_core::coord::{
    Canonical, ContextBundle, FileLockLease, Invariant, LeaseMode, LeasePath, RepoPath,
    TaskContract, Text,
};
use spawn_core::node_proto::codec::{EMPTY_SHA256, sha256_hex};
use spawn_core::node_proto::grant::{ArtifactRole, Grant};
use spawn_core::node_proto::result::{AGENT_DRAINED, PANE_KILLED, Signal, TMPFS_BUDGET_EXCEEDED};
use spawn_postgres::testing::{TestSchema, test_connect_options};
use spawn_postgres::{FaultOutcome, NodeEnroll, RemoteJobState};

use super::*;

#[path = "handoff_refusals.rs"]
mod handoff_refusals;
#[path = "recovery_tests.rs"]
mod recovery_tests;

const BASE: &str = "1111111111111111111111111111111111111111";
const JOB: &str = "agent-111111111111-k3x9q2ma";
const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BOOT: &str = "00000000000000018796a5b4c3d2e1f0";
const CHEAP: &str = "claude-haiku-5-5";

/// The golden contract (`spawn-context-v1`), rebound per case.
const CONTRACT: &[u8] = include_bytes!("../../../spawn-core/testdata/context-v1/task-contract.ctx");

/// The deployment's settings a test reads: only the cheap profile is set.
fn profiles(name: &str) -> Option<String> {
    (name == "SPAWN_CHEAP_MODEL").then(|| CHEAP.to_string())
}

fn flags(words: &[&str]) -> Flags {
    let words: Vec<String> = words.iter().map(|word| (*word).to_string()).collect();
    Flags::parse(&words).expect("flags")
}

fn remote(attended_on: Option<&str>, model: Option<&str>) -> Remote {
    Remote {
        task: 7,
        engine: DEFAULT_ENGINE.to_string(),
        model: model.map(str::to_string),
        attended_on: attended_on.map(str::to_string),
        timeout_s: DEFAULT_TIMEOUT.as_secs(),
    }
}

fn baseline() -> ArtifactUrl {
    let digest = format!("sha256:{}", "a".repeat(64));
    ArtifactUrl {
        role: ArtifactRole::BaselineBundle,
        url: format!("/node/v1/artifacts/{digest}"),
        digest,
        size: 4096,
    }
}

/// The grant the gateway builds of `spec` (its cost, inputs, env and
/// artifacts), as the node reads it.
fn grant_of(spec: &RemoteJobSpec) -> Grant {
    let grant = json!({
        "v": 1, "job_id": spec.job_id, "lease_epoch": 1, "node_id": "a".repeat(64),
        "kind": "agent", "expires_ms": 1, "cost": spec.cost,
        "timeout_s": spec.spec["timeout_s"], "inputs": spec.spec["inputs"],
        "env": spec.spec["env"], "artifact_urls": spec.spec["artifact_urls"],
    });
    serde_json::from_value(grant).expect("a grant")
}

/// The grant the gateway builds of a queued unattended agent `job`.
fn queued_grant(job: &spawn_postgres::RemoteJob) -> Grant {
    grant_of(&RemoteJobSpec {
        job_id: job.job_id.clone(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: job.spec.clone(),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            ("agent_claude".to_string(), 1),
            (TMPFS_MB.to_string(), UNATTENDED_TMPFS_MB),
        ]),
        base_commit: job.base_commit.clone(),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    })
}

/// An agent's return of `bundle` on `base` at `head`.
fn agent_return(base: &str, head: &str, bundle: &[u8], report: &str) -> AgentReturn {
    AgentReturn {
        base: base.to_string(),
        head: head.to_string(),
        bundle_bytes: bundle.len() as u64,
        bundle_sha256: if bundle.is_empty() {
            EMPTY_SHA256.to_string()
        } else {
            sha256_hex(bundle)
        },
        report: report.to_string(),
    }
}

/// A node's agent result: the session exited 0 with `returned`, and its
/// log.
fn meta(job: &str, epoch: i64, returned: Option<AgentReturn>) -> (ResultMeta, Vec<u8>) {
    let log = b"the session's log\n".to_vec();
    let meta = ResultMeta {
        v: 1,
        job_id: job.to_string(),
        lease_epoch: u64::try_from(epoch).expect("an epoch"),
        exit_code: Some(0),
        signal: None,
        timed_out: false,
        self_fenced: false,
        seconds: 600,
        verdict_raw: None,
        stdout_bytes: log.len() as u64,
        log_bytes: log.len() as u64,
        log_sha256: sha256_hex(&log),
        truncated: None,
        inputs: None,
        env: None,
        wrapper_error: None,
        agent_return: returned,
        tmpfs_peak_mb: None,
    };
    (meta, log)
}

/// The node's result (its metadata and its bundle) changed as `how`: a
/// return of `another_bundle`, on `another_base`, or a `headless_bundle`
/// (none of its refs at the head); `no_return`; or a run that returned no
/// work for `timed_out`, `self_fenced` or the node's wrapper reason `how`.
fn change(how: &str, meta: &mut ResultMeta, bundle: &mut Vec<u8>) {
    match how {
        "another_bundle" => bundle.push(b'!'),
        "another_base" | "headless_bundle" => {
            let returned = meta.agent_return.as_mut().expect("a return");
            if how == "another_base" {
                returned.base = "f".repeat(40);
            } else {
                returned.head = "e".repeat(40);
            }
        }
        "no_return" => meta.agent_return = None,
        _ => {
            meta.exit_code = None;
            meta.agent_return = None;
            match how {
                "timed_out" => meta.timed_out = true,
                "self_fenced" => meta.self_fenced = true,
                wrapper => meta.wrapper_error = Some(wrapper.to_string()),
            }
        }
    }
}

/// Each way a returned job fails (AR-5C §3.5): how its result is changed
/// ([`change`]), the evidence the ledger records, whether the node is
/// struck, and where the job goes. The first seven are read from the
/// result's ending alone.
const FAULTS: [(&str, &str, bool, FaultNext); 10] = [
    (
        TMPFS_BUDGET_EXCEEDED,
        TMPFS_BUDGET_EXCEEDED,
        false,
        FaultNext::Queued,
    ),
    (
        SCRATCH_BUDGET_EXCEEDED,
        SCRATCH_BUDGET_EXCEEDED,
        true,
        FaultNext::Queued,
    ),
    (AGENT_DRAINED, AGENT_DRAINED, false, FaultNext::Queued),
    ("self_fenced", "self_fenced", false, FaultNext::Queued),
    ("timed_out", "timed_out", false, FaultNext::DeadLetter),
    (
        "jail_setup_failed",
        "wrapper_error",
        true,
        FaultNext::Queued,
    ),
    ("no_return", "no_agent_return", true, FaultNext::Queued),
    ("another_bundle", "bundle_mismatch", true, FaultNext::Queued),
    ("another_base", "base_mismatch", true, FaultNext::Queued),
    (
        "headless_bundle",
        "bundle_mismatch",
        true,
        FaultNext::Queued,
    ),
];

#[test]
fn a_models_profile_is_the_deployments_model_and_never_sent_by_its_name() {
    assert_eq!(
        resolve_model("cheap", &profiles),
        Ok(Some(CHEAP.to_string()))
    );
    assert_eq!(
        resolve_model(" claude-opus-5-5 ", &profiles),
        Ok(Some("claude-opus-5-5".to_string()))
    );
    // `default` is the deployment's default, or the engine's own.
    assert_eq!(resolve_model("default", &profiles), Ok(None));
    let deployed = |name: &str| (name == "SPAWN_DEFAULT_MODEL").then(|| "m-1".to_string());
    assert_eq!(
        resolve_model("default", &deployed),
        Ok(Some("m-1".to_string()))
    );
    // A profile whose model is unset is refused, never sent as "small".
    let unset = resolve_model("small", &profiles).expect_err("small is unset");
    assert!(unset.contains("SPAWN_SMALL_MODEL"), "{unset}");
    let long = "m".repeat(129);
    for bad in ["", "  ", "two words", "tab\there", long.as_str()] {
        assert!(resolve_model(bad, &profiles).is_err(), "{bad:?}");
    }
}

#[test]
fn a_brief_past_six_kib_of_prompt_is_refused() {
    let prompt = prompt("Fix the parser.\n\n").expect("a prompt");
    assert_eq!(prompt, format!("Fix the parser.\n\n{PROMPT_FOOTER}"));
    let room = MAX_PROMPT_BYTES - PROMPT_FOOTER.len() - 2;
    let full = super::prompt(&"b".repeat(room)).expect("at the bound");
    assert_eq!(full.len(), MAX_PROMPT_BYTES);
    let refused = super::prompt(&"b".repeat(room + 1)).expect_err("past 6 KiB");
    assert!(refused.contains("6144"), "{refused}");
}

#[test]
fn an_unattended_agent_takes_l0_and_an_attended_one_only_its_engine_slot() {
    let artifacts = [baseline()];
    let labels = ["data:langlogic".to_string()];
    let job = |remote: &Remote| -> RemoteJobSpec {
        job_spec(&Job {
            id: JOB,
            task: 7,
            mission: 3,
            repo: "spawn",
            base: BASE,
            prompt: "Fix the parser.",
            remote,
            artifacts: &artifacts,
            required_labels: &labels,
            native_resume: None,
        })
    };
    let unattended = job(&remote(None, Some(CHEAP)));
    let value = serde_json::to_value(&unattended).expect("json");
    assert_eq!(value["kind"], "agent");
    assert_eq!(
        value["cost"],
        json!({"agent_claude": 1, "tmpfs_mb": 32_768})
    );
    assert_eq!(value["task_id"], 7);
    assert_eq!(value["mission_id"], 3);
    assert_eq!(value["base_commit"], BASE);
    assert_eq!(value["attended_on"], Value::Null);
    assert_eq!(value["required_labels"], json!(["data:langlogic"]));
    let inputs = &value["spec"]["inputs"];
    assert_eq!(inputs["prompt_mode"], "oneshot");
    assert_eq!(inputs["terminal"], JOB);
    assert_eq!(inputs["workspace"], json!({"repo": "spawn", "base": BASE}));
    assert_eq!(inputs["initial_prompt"], "Fix the parser.");
    assert_eq!(inputs["model"], CHEAP);
    assert_eq!(
        value["spec"]["env"],
        json!({"SPAWN_TASK_ID": "7", "SPAWN_MISSION_ID": "3",
               "SPAWN_EXECUTION_ID": format!("exec_{JOB}")})
    );
    assert_eq!(value["spec"]["timeout_s"], 14_400);
    assert_eq!(value["spec"]["artifact_urls"][0]["role"], "baseline_bundle");
    let attended = job(&remote(Some("mac24"), None));
    let value = serde_json::to_value(&attended).expect("json");
    assert_eq!(value["cost"], json!({"agent_claude": 1}));
    assert_eq!(value["attended_on"], "mac24");
    assert_eq!(value["spec"]["inputs"]["prompt_mode"], "interactive");
    assert!(value["spec"]["inputs"].get("model").is_none());
    // Each is a job a node takes: its inputs, and the grant made of it.
    for spec in [&unattended, &attended] {
        check_inputs(spec).expect("inputs a node takes");
        grant_of(spec).validate().expect("a grant a node takes");
    }
    // Not vacuous: an unattended session that charges no tier is refused.
    let mut uncharged = unattended.clone();
    uncharged.cost.remove(TMPFS_MB);
    assert!(grant_of(&uncharged).validate().is_err());
}

#[test]
fn an_unattended_agy_dispatch_is_admitted_and_charges_the_agy_slot() {
    // The CLI's remote parser shares the unattended-engine allowlist with
    // the grant and the SQL admission: `agy` runs unattended (oneshot, L0),
    // with its Gemini orchestrator model passed through as configuration.
    let remote = Remote::parse(
        &flags(&[
            "--id",
            "7",
            "--engine",
            "agy",
            "--model",
            "gemini-pro-orchestrator-neon",
        ]),
        &profiles,
    )
    .expect("agy is an unattended engine");
    assert!(remote.attended_on.is_none());
    assert_eq!(remote.engine, "agy");
    assert_eq!(
        remote.model.as_deref(),
        Some("gemini-pro-orchestrator-neon")
    );

    let artifacts = [baseline()];
    let labels = ["data:langlogic".to_string()];
    let spec = job_spec(&Job {
        id: JOB,
        task: 7,
        mission: 3,
        repo: "spawn",
        base: BASE,
        prompt: "Run the orchestrator task.",
        remote: &remote,
        artifacts: &artifacts,
        required_labels: &labels,
        native_resume: None,
    });
    let value = serde_json::to_value(&spec).expect("json");
    // One `agent_agy` engine slot plus the unattended L0 tier.
    assert_eq!(
        value["cost"],
        json!({"agent_agy": 1, "tmpfs_mb": UNATTENDED_TMPFS_MB})
    );
    assert_eq!(value["attended_on"], Value::Null);
    let inputs = &value["spec"]["inputs"];
    assert_eq!(inputs["engine"], "agy");
    assert_eq!(inputs["prompt_mode"], "oneshot");
    assert_eq!(inputs["model"], "gemini-pro-orchestrator-neon");
    // The job is one the node accepts: inputs validate and the signed grant
    // (with the real cost) passes the runtime-2 unattended-engine rule.
    check_inputs(&spec).expect("agy inputs a node takes");
    grant_of(&spec)
        .validate()
        .expect("an agy grant a node takes");

    // An engine outside the allowlist still cannot be dispatched unattended.
    let refused = Remote::parse(&flags(&["--id", "7", "--engine", "gemini"]), &profiles);
    assert!(refused.is_err(), "gemini stays attended-only: {refused:?}");
}

#[test]
fn the_arguments_refuse_what_no_node_would_run() {
    let parsed = Remote::parse(&flags(&["--id", "7"]), &profiles).expect("parsed");
    assert_eq!(parsed, remote(None, None));
    let full = [
        "--id",
        "7",
        "--engine",
        "codex",
        "--model",
        "cheap",
        "--attended-on",
        "mac24",
        "--timeout-s",
        "600",
    ];
    let parsed = Remote::parse(&flags(&full), &profiles).expect("parsed");
    assert_eq!(parsed.engine, "codex");
    assert_eq!(parsed.model.as_deref(), Some(CHEAP));
    assert_eq!(parsed.attended_on.as_deref(), Some("mac24"));
    assert_eq!(parsed.timeout_s, 600);
    // An engine that needs an operator runs only attended.
    let attended = ["--id", "7", "--engine", "gemini", "--attended-on", "mac24"];
    assert!(Remote::parse(&flags(&attended), &profiles).is_ok());
    let refused: [&[&str]; 9] = [
        &[],
        &["--id", "0"],
        &["--id", "x"],
        &["--id", "7", "--engine", "Claude"],
        &["--id", "7", "--engine", "gemini"],
        &["--id", "7", "--attended-on", " "],
        &["--id", "7", "--model", "small"],
        &["--id", "7", "--timeout-s", "0"],
        &["--id", "7", "--timeout-s", "86401"],
    ];
    for words in refused {
        assert!(
            Remote::parse(&flags(words), &profiles).is_err(),
            "{words:?}"
        );
    }
}

/// A flag `spawn task remote` does not take is refused, never ignored: a
/// misspelt `--attended-on` would send an attended session unattended.
#[test]
fn a_flag_no_remote_delivery_takes_is_refused() {
    let unknown: [&[&str]; 3] = [
        &["--id", "7", "--attended", "mac24"],
        &["--id", "7", "--modle", "cheap"],
        &["--id", "7", "--brief", "x"],
    ];
    for words in unknown {
        let refused = Remote::parse(&flags(words), &profiles).expect_err("an unknown flag");
        assert!(refused.contains(&format!("not {}", words[2])), "{refused}");
    }
    let root = ["--id", "7", "--root", "/srv/spawn"];
    assert!(Remote::parse(&flags(&root), &profiles).is_ok());
}

#[test]
fn every_ending_of_a_run_is_its_return_or_the_nodes_failure() {
    for (how, evidence, strike, next) in &FAULTS[..7] {
        let (mut meta, _) = meta(JOB, 1, Some(agent_return(BASE, BASE, &[], "")));
        change(how, &mut meta, &mut Vec::new());
        meta.validate().expect(how);
        let failure = ending(&meta).expect_err(how);
        assert_eq!(
            (failure.evidence.as_str(), failure.strike, failure.next),
            (*evidence, *strike, *next),
            "{how}"
        );
    }
    // Exit 0 with zero commits returns the return.
    let zero_work = agent_return(BASE, BASE, &[], "done");
    let (mut meta_zero, _) = meta(JOB, 1, Some(zero_work.clone()));
    assert_eq!(ending(&meta_zero), Ok(&zero_work));

    // Failed non-zero exit or signal with zero commits faults and requeues (`agent_failed_no_work`).
    meta_zero.exit_code = Some(1);
    let failed = ending(&meta_zero).expect_err("non-zero exit with zero work faults");
    assert_eq!(
        (failed.evidence.as_str(), failed.strike, failed.next),
        ("agent_failed_no_work", true, FaultNext::Queued)
    );
    meta_zero.exit_code = None;
    meta_zero.signal = Some(Signal::Name("SIGKILL".to_string()));
    let signalled = ending(&meta_zero).expect_err("signal with zero work faults");
    assert_eq!(
        (
            signalled.evidence.as_str(),
            signalled.strike,
            signalled.next
        ),
        ("agent_failed_no_work", true, FaultNext::Queued)
    );

    // Partial work (`head != base` and `bundle_bytes > 0`) stays accepted even on non-zero exit or signal.
    let head = "2".repeat(40);
    let partial = agent_return(BASE, &head, b"# v2 git bundle\n", "partial");
    let (mut meta_partial, _) = meta(JOB, 1, Some(partial.clone()));
    meta_partial.exit_code = Some(1);
    assert_eq!(ending(&meta_partial), Ok(&partial));
    meta_partial.exit_code = None;
    meta_partial.signal = Some(Signal::Number(15));
    assert_eq!(ending(&meta_partial), Ok(&partial));
}

/// A pane ended by an external `terminal.kill` is its own ending
/// (`pane_killed`), distinct from the generic `wrapper_error` a
/// `sandbox_failed` result records, while still counting as the node's fault.
#[test]
fn a_pane_killed_ending_is_its_own_evidence_and_still_strikes() {
    let returned = agent_return(BASE, BASE, &[], "");
    let (mut killed, _) = meta(JOB, 1, Some(returned.clone()));
    change(PANE_KILLED, &mut killed, &mut Vec::new());
    killed.validate().expect("a pane-killed result");
    let killed = ending(&killed).expect_err("the pane was killed");
    assert_eq!(
        (killed.evidence.as_str(), killed.strike, killed.next),
        (PANE_KILLED, true, FaultNext::Queued)
    );

    let (mut sandbox, _) = meta(JOB, 1, Some(returned));
    change("sandbox_failed", &mut sandbox, &mut Vec::new());
    let sandbox = ending(&sandbox).expect_err("sandbox setup failed");
    assert_eq!(
        (sandbox.evidence.as_str(), sandbox.strike, sandbox.next),
        ("wrapper_error", true, FaultNext::Queued)
    );
    assert_ne!(killed.evidence, sandbox.evidence);
}

#[test]
fn a_bundle_is_believed_only_at_its_size_and_digest() {
    let dir = Scratch::new("bundle");
    let bytes = b"# v2 git bundle\n".to_vec();
    let head = "2".repeat(40);
    let returned = agent_return(BASE, &head, &bytes, "");
    let Err(Stop::Fault(missing)) = check_bundle(&dir.0, &returned) else {
        panic!("no bundle file: the node's");
    };
    assert_eq!(
        (missing.evidence.as_str(), missing.strike),
        ("bundle_mismatch", true)
    );
    std::fs::write(dir.0.join(BUNDLE), &bytes).expect("write");
    assert_eq!(check_bundle(&dir.0, &returned), Ok(Some(bytes.clone())));
    for other in [
        b"# v2 git bundle\n!".to_vec(),
        b"# v2 git bundlE\n".to_vec(),
    ] {
        std::fs::write(dir.0.join(BUNDLE), &other).expect("write");
        let Err(Stop::Fault(refused)) = check_bundle(&dir.0, &returned) else {
            panic!("another bundle: the node's");
        };
        assert_eq!(refused.evidence, "bundle_mismatch");
    }
    // No commits, no bundle: whatever lies in the directory is not read.
    let none = agent_return(BASE, BASE, &[], "");
    assert_eq!(check_bundle(&dir.0, &none), Ok(None));
}

// Against a real ledger: a delivery, and the collection of a node's return.

/// A scratch directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(case: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "spawn-agent-jobs-{case}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(arguments: &[&str]) -> String {
    crate::sources::test_git(arguments).expect("git")
}

fn commit_in(directory: &str, message: &str) {
    git(&["-C", directory, "add", "-A"]);
    git(&[
        "-C",
        directory,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "--no-gpg-sign",
        "-qm",
        message,
    ]);
}

/// A mission on a source with one assigned task, the integrator's root, the
/// gateway's shared directories, and one agent node enrolled.
struct World {
    store: PostgresStore,
    dir: Scratch,
    source: String,
    task: i64,
    node: String,
    seq: Cell<i64>,
    clones: Cell<u32>,
    // Dropped after the store.
    schema: TestSchema,
}

impl World {
    fn new(case: &str, brief: &str) -> Self {
        Self::of_kind(case, brief, "ephemeral")
    }

    /// [`Self::new`], its task's worker of `kind` (`ephemeral`,
    /// `resident`).
    fn of_kind(case: &str, brief: &str, kind: &str) -> Self {
        let schema = TestSchema::new(&format!("aj_{case}"));
        let store = PostgresStore::connect_in_schema_with_options(
            schema.url(),
            &schema,
            &test_connect_options(),
        )
        .expect("connect");
        let dir = Scratch::new(&case.replace('_', "-"));
        let seed = dir.0.join("seed").to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed]);
        std::fs::write(dir.0.join("seed/README.md"), "base\n").expect("write");
        commit_in(&seed, "base");
        let source = dir.0.join("source.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed, &source]);
        let mission = store
            .mission_add("remote work", &json!([source]), "human")
            .expect("a mission");
        // A resident's task is assigned only to an approved resident.
        if kind == "resident" {
            store
                .resident_propose("w", "owns the area")
                .expect("proposed");
            store.resident_approve("w").expect("approved");
        }
        let task = store
            .task_assign(mission, kind, "w", brief, "default")
            .expect("a task");
        let node = enroll(&store);
        // The gateway's spool, mounted: its lock in its root.
        let results = dir.0.join("results");
        std::fs::create_dir_all(&results).expect("the results spool");
        std::fs::write(results.join(crate::integrate::REMOTE_SPOOL_LOCK), b"")
            .expect("the spool's lock");
        Self {
            store,
            dir,
            source,
            task,
            node,
            seq: Cell::new(0),
            clones: Cell::new(0),
            schema,
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.0.join("host")
    }

    fn artifacts(&self) -> PathBuf {
        self.dir.0.join("artifacts")
    }

    fn results(&self) -> PathBuf {
        self.dir.0.join("results")
    }

    /// The deployment's settings: the gateway's shared directories, and the
    /// cheap profile.
    fn lookup(&self) -> impl Fn(&str) -> Option<String> {
        let artifacts = self.artifacts().to_string_lossy().to_string();
        let results = self.results().to_string_lossy().to_string();
        move |name: &str| match name {
            "SPAWN_NODE_ARTIFACTS" => Some(artifacts.clone()),
            "SPAWN_NODE_RESULTS" => Some(results.clone()),
            other => profiles(other),
        }
    }

    fn remote(&self) -> Remote {
        Remote {
            task: self.task,
            ..remote(None, None)
        }
    }

    fn dispatch(&self) -> Result<Value, String> {
        dispatch(
            &self.store,
            &self.root(),
            &self.remote(),
            &self.lookup(),
            DispatchMode::Manual,
        )
    }

    /// The automatic re-dispatch path (the `remote_redispatch` caller).
    fn dispatch_auto(&self) -> Result<Value, String> {
        dispatch(
            &self.store,
            &self.root(),
            &self.remote(),
            &self.lookup(),
            DispatchMode::Auto,
        )
    }

    fn facts(&self) -> TaskFacts {
        TaskFacts::read(&self.store, self.task).expect("the task")
    }

    /// The source's mirror under the integrator's root.
    fn mirror(&self) -> PathBuf {
        crate::sources::ensure_mirror(&self.root(), Some(&self.source)).expect("the mirror")
    }

    /// What `name` names in the mirror, if anything.
    fn mirror_ref(&self, name: &str) -> Option<String> {
        let mirror = self.mirror().to_string_lossy().to_string();
        crate::sources::test_git(&["--git-dir", &mirror, "rev-parse", "--verify", name]).ok()
    }

    /// The node's next beat: the one grant it gets, and its cost.
    fn lease(&self) -> (String, i64, Value) {
        self.seq.set(self.seq.get() + 1);
        let answer = self
            .store
            .node_gw_beat(&self.node, BOOT, self.seq.get(), &agent_beat(), |_| true)
            .expect("a beat")
            .answer;
        let grants = answer["grants"].as_array().cloned().unwrap_or_default();
        let [grant] = grants.as_slice() else {
            panic!("one grant: {answer}");
        };
        let job = grant["job_id"].as_str().expect("a job id").to_string();
        let epoch = grant["lease_epoch"].as_i64().expect("an epoch");
        (job, epoch, grant["cost"].clone())
    }

    /// The session's work as the node returns it: a commit on the source's
    /// main (the base), and the bundle of `base..head`.
    fn work(&self) -> (String, String, Vec<u8>) {
        self.work_with(&[("work.txt", "the agent's work\n")])
    }

    /// [`Self::work`] writing `files` (path and text) in its commit.
    fn work_with(&self, files: &[(&str, &str)]) -> (String, String, Vec<u8>) {
        self.clones.set(self.clones.get() + 1);
        let clone = self.dir.0.join(format!("node-work-{}", self.clones.get()));
        let path = clone.to_string_lossy().to_string();
        git(&["clone", "-q", &self.source, &path]);
        let base = git(&["-C", &path, "rev-parse", "HEAD"]);
        git(&["-C", &path, "checkout", "-q", "-b", "work"]);
        for (name, text) in files {
            let file = clone.join(name);
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
            std::fs::write(file, text).expect("write");
        }
        commit_in(&path, "work");
        let head = git(&["-C", &path, "rev-parse", "HEAD"]);
        let bundle = clone.join("work.bundle").to_string_lossy().to_string();
        git(&[
            "-C",
            &path,
            "bundle",
            "create",
            &bundle,
            &format!("{base}..work"),
        ]);
        (base, head, std::fs::read(&bundle).expect("the bundle"))
    }

    /// The node's result stored as the gateway stores it: the files under
    /// `<results>/<job>.<epoch>/`, and the result line the ledger is then
    /// given for it.
    fn stage(&self, meta: &ResultMeta, log: &[u8], bundle: &[u8]) -> Value {
        let dir = self.result_dir(&meta.job_id, meta.lease_epoch);
        std::fs::create_dir_all(&dir).expect("a results directory");
        let mut line = meta.to_bytes();
        line.push(b'\n');
        std::fs::write(dir.join("meta.json"), &line).expect("meta");
        std::fs::write(dir.join("log"), log).expect("log");
        if !bundle.is_empty() {
            std::fs::write(dir.join(BUNDLE), bundle).expect("bundle");
        }
        let mut result = serde_json::to_value(meta).expect("the result");
        result["result_sha256"] = json!(sha256_hex(&meta.to_bytes()));
        result["log_bytes"] = json!(meta.log_bytes.to_string());
        result
    }

    /// The node's durable checkpoint of `job` at `epoch`, committed: what
    /// a recovery of that job carries on from.
    fn checkpointed(&self, job: &str, epoch: i64, tag: &str) {
        let payload = json!({
            "turn_seq": 1,
            "snapshot_digest": format!("sha256:{}", "aa".repeat(32)),
            "tree_digest": format!("sha256:{}", "bb".repeat(32)),
            // The direct checkpoint path requires a 40-hex Git OID.
            "git_oid": "cc".repeat(20),
            "source_event_id": format!("evt-{tag}"),
            "idempotency_key": format!("idem-{tag}"),
            "summary": "a turn to carry on from"
        });
        let committed = self
            .store
            .node_gw_checkpoint(&self.node, BOOT, job, epoch, &payload, |answer| {
                answer["ok"] == true
            })
            .expect("the checkpoint call");
        assert!(committed.committed, "{}", committed.answer);
    }

    /// [`Self::stage`], then the ledger's completion through the gateway.
    fn finish(&self, meta: &ResultMeta, log: &[u8], bundle: &[u8]) {
        let result = self.stage(meta, log, bundle);
        let epoch = i64::try_from(meta.lease_epoch).expect("an epoch");
        let done = self
            .store
            .node_gw_result(&self.node, &meta.job_id, epoch, &result, |_| true)
            .expect("a result");
        assert!(done.answer, "{} completes", meta.job_id);
    }

    fn result_dir(&self, job: &str, epoch: u64) -> PathBuf {
        self.results().join(format!("{job}.{epoch}"))
    }

    /// The spool the deployment's settings configure: the shared
    /// directories.
    fn spool(&self) -> AgentResults {
        let configured = AgentResults::configured(&self.root(), &self.lookup());
        configured.expect("the settings").expect("a spool")
    }

    fn collect(&self) -> Vec<(String, Collected)> {
        collect(&self.store, &self.root(), &self.spool(), &self.lookup())
    }

    /// The task's revision count, as its delivery keys name it.
    fn revisions(&self) -> i32 {
        let row = self.admin().query_one(
            "select revisions from mission_tasks where id = $1",
            &[&self.task],
        );
        row.expect("the task").get(0)
    }

    /// A local delivery of the task submitted as the dispatcher submits
    /// one (`deliver-<task>-<revisions>`, to its worker); its command, if
    /// any was.
    fn submit_local(&self) -> Option<spawn_core::id::CommandId> {
        let facts = self.facts();
        let key = format!("deliver-{}-{}", self.task, self.revisions());
        self.submit_delivery(&key, &facts.agent_id, &facts.session_id)
    }

    /// A delivery command of the task under `key`, to `agent`'s `session`,
    /// as the dispatcher submits one; its command, if any was.
    fn submit_delivery(
        &self,
        key: &str,
        agent: &str,
        session: &str,
    ) -> Option<spawn_core::id::CommandId> {
        use spawn_core::command::{CommandAction, Submission};
        use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
        let submission = Submission {
            agent_id: AgentId::new(agent).expect("an agent"),
            session_id: SessionId::new(session).expect("a session"),
            idempotency_key: IdempotencyKey::new(key).expect("a key"),
            action: CommandAction::Start {
                engine: DEFAULT_ENGINE.to_string(),
                prompt: "Fix the parser.".to_string(),
                parent_session_id: None,
                from: None,
                model: None,
                charter: None,
                model_label: None,
            },
        };
        let principal = Principal::new("spawn-dispatch").expect("a principal");
        let submitted = self
            .store
            .task_delivery_submit(self.task, &principal, &submission);
        submitted.expect("the ledger")
    }

    /// The local delivery commands of the task.
    fn local_deliveries(&self) -> Vec<String> {
        let pattern = format!("deliver-{}-%", self.task);
        self.admin()
            .query(
                "select state from spawn_commands where idempotency_key like $1 order by id",
                &[&pattern],
            )
            .expect("the commands")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    /// Delivered, leased, and the session's work done: the job, its epoch,
    /// and the work.
    fn delivered_and_worked(&self) -> (String, i64, (String, String, Vec<u8>)) {
        self.dispatch().expect("delivered");
        let (job, epoch, _) = self.lease();
        (job, epoch, self.work())
    }

    fn admin(&self) -> postgres::Client {
        let mut client =
            postgres::Client::connect(self.schema.url(), postgres::NoTls).expect("an admin");
        client
            .batch_execute(&format!("set search_path to {}", self.schema))
            .expect("the schema");
        client
    }

    /// The control records of `kind`, in order.
    fn records(&self, kind: &str) -> Vec<Value> {
        self.admin()
            .query(
                "select kind #> '{detail,record}' from spawn_events
                  where kind #>> '{detail,record,type}' = $1 order by id",
                &[&kind],
            )
            .expect("records")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    /// The agents' checkpoints: execution, key and the event's detail.
    fn checkpoints(&self) -> Vec<(Option<String>, Option<String>, Value)> {
        self.admin()
            .query(
                "select execution_id, source_event_id, kind -> 'detail' from spawn_events
                  where kind ->> 'name' = 'artifact.committed' order by id",
                &[],
            )
            .expect("checkpoints")
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    }

    /// The alerts of a dead-lettered job.
    fn dead_alerts(&self, job: &str) -> Vec<Value> {
        let key = format!("remote_agent_dead:{job}");
        self.records("alert.fired")
            .into_iter()
            .filter(|record| record["key"] == key.as_str())
            .collect()
    }

    /// The source's `spawn/<agent>`, if it has one.
    fn agent_branch(&self) -> Option<String> {
        let wanted = format!("refs/heads/spawn/{}", self.facts().agent_id);
        let listed = git(&["ls-remote", "--", &self.source, &wanted]);
        listed.split_whitespace().next().map(str::to_string)
    }

    /// A delivery worked and its result stored, the job completed: the
    /// job, its epoch and the returned head.
    fn complete_delivery(&self) -> (String, i64, String) {
        let (job, epoch, (base, head, bundle)) = self.delivered_and_worked();
        let (meta, log) = meta(
            &job,
            epoch,
            Some(agent_return(&base, &head, &bundle, "done")),
        );
        self.finish(&meta, &log, &bundle);
        (job, epoch, head)
    }

    /// One collection, which leaves `job` for a later pass: still
    /// completed at `epoch`, its node not struck, its result kept. Why.
    fn left_for_later(&self, job: &str, epoch: i64) -> String {
        let collected = self.collect();
        let [(id, Collected::Later(why))] = collected.as_slice() else {
            panic!("{collected:?}");
        };
        assert_eq!(id, job);
        let row = self.job(job);
        assert_eq!(row.state(), RemoteJobState::Completed, "not settled");
        assert_eq!(row.lease_epoch, epoch, "its epoch kept");
        assert!(row.fault_nodes.is_empty(), "the node not struck");
        assert_eq!(self.agent_branch(), None, "nothing pushed");
        why.clone()
    }

    fn job(&self, job: &str) -> spawn_postgres::RemoteJob {
        let found = self.store.remote_job(job).expect("the ledger");
        found.expect("the job")
    }

    /// The host's context store, where its contracts' records are.
    fn cas(&self) -> crate::coord_store::cas::ContextCas {
        let cas_dir = crate::config::D6RuntimeConfig::from_env()
            .expect("the D6 settings")
            .effective_cas_dir(&self.root());
        crate::coord_store::cas::ContextCas::new(
            spawn_cas::Store::open(cas_dir).expect("the host's store"),
        )
    }

    /// A decision of the task's mission, recorded and put in the context
    /// store as `spawn decide` does: its digest.
    fn decide(&self, text: &str) -> spawn_core::coord::Sha256 {
        let decision = spawn_core::coord::DecisionRecord {
            about: spawn_core::coord::Subject::Mission {
                id: self.facts().mission_id,
            },
            text: Text::new(text).expect("a text"),
            supersedes: spawn_core::coord::Supersedes::Nothing {},
        };
        self.store
            .decision_record(&decision)
            .expect("the decision is recorded");
        self.cas().put(&decision).expect("the decision is kept")
    }

    /// [`Self::contract`] whose bundle names `decisions` too.
    fn contract(&self, leases: &[FileLockLease], stored: bool) -> spawn_postgres::HeldContract {
        self.contract_naming(leases, stored, &[], &[Invariant::LeasesRespected {}])
    }

    /// The task contracted on its source (Phase 2A), holding `leases`
    /// and keeping only `LeasesRespected`, its bundle naming `decisions`
    /// and put in the host's context store when `stored`: its held
    /// contract.
    fn contract_naming(
        &self,
        leases: &[FileLockLease],
        stored: bool,
        decisions: &[spawn_core::coord::Sha256],
        invariants: &[Invariant],
    ) -> spawn_postgres::HeldContract {
        let cas = self.cas();
        let mission = self.facts().mission_id;
        let bundle = ContextBundle {
            mission,
            through_event: 0,
            goal: spawn_core::coord::Sha256::of(b"remote"),
            invariants: BTreeSet::new(),
            facts: BTreeSet::new(),
            decisions: decisions.iter().copied().collect(),
            siblings: BTreeSet::new(),
        };
        let mut contract = TaskContract::decode(CONTRACT).expect("the golden contract");
        contract.task = self.task;
        contract.mission = mission;
        contract.source = Text::new(self.source.as_str()).expect("a source");
        // The base a real contract names is the source's own main at the
        // moment the task was contracted, which its mirror holds: a seal
        // measures the turn from there, and refuses to measure at all
        // from a base the mirror has no commit for.
        let main = git(&["--git-dir", &self.source, "rev-parse", "HEAD"]);
        contract.base.commit = CommitId::new(main.as_str()).expect("a commit");
        contract.leases = leases.iter().cloned().collect();
        contract.invariants = invariants.iter().copied().collect();
        contract.context.bundle = if stored {
            cas.put(&bundle).expect("the bundle")
        } else {
            bundle.digest().expect("a digest")
        };
        self.store.task_contract(&contract).expect("contracted");
        self.store
            .task_contract_held(self.task)
            .expect("read")
            .expect("held")
    }

    fn queued_agents(&self) -> Vec<spawn_postgres::RemoteJob> {
        let queued = self.store.remote_jobs_queued(RemoteJobKind::Agent);
        queued.expect("the queue")
    }

    fn completed(&self) -> Vec<RemoteAgentCompleted> {
        let completed = self.store.remote_agent_jobs_completed();
        completed.expect("the completed jobs")
    }
}

/// Enroll the agent node `n252` (spawn-hc, agent runtime 2, the context
/// pack, the jail, namespace-sandboxed); its id.
fn enroll(store: &PostgresStore) -> String {
    let spec = json!({"v": 1, "name": "n252", "cell_id": "c0", "labels": ["sandbox:namespace"],
                      "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
                      "capacities_total": {"gate_sandbox": 12, "agent_claude": 8},
                      "tmpfs_budget_mb": 1_048_576, "holds": {},
                      "versions": {"spawn-hc": "0.4.1", "agent-runtime": "2",
                                   "agent-jail": "bwrap 0.9.0", "context-pack": "1"}});
    let (token, pubkey) = ([36_u8; 32], [136_u8; 32]);
    store
        .node_enroll_token("n252", None, &token, 600_000)
        .expect("a token");
    let enrolled = store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: BOOT,
                spec_sha256: SPEC_SHA,
                spec: &spec,
            },
            |answer| answer["ok"] == true,
        )
        .expect("enroll");
    assert!(enrolled.committed, "{}", enrolled.answer);
    let node = enrolled.answer["node_id"].as_str();
    node.expect("a node id").to_string()
}

/// An idle agent node's beat, holding nothing, with room for agents.
fn agent_beat() -> Value {
    json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
           "capacities": {"gate_sandbox": {"free": 12, "total": 12},
                          "agent_claude": {"free": 8, "total": 8}},
           "tmpfs_budget_mb": {"free": 1_000_000, "total": 1_048_576},
           "scratch_budget_mb": {"free": 1_000_000, "total": 1_000_000},
           "mem_total_bytes": 2_162_164_400_128_u64, "mem_avail_bytes": 2_138_391_445_504_u64,
           "ephemeral_ram_budget_bytes": 1_597_850_345_472_u64, "load1_milli": 19_200,
           "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"})
}

#[test]
fn a_remote_delivery_queues_one_job_with_the_task_delivered() {
    let world = World::new("deliver", "Fix the parser.");
    assert_eq!(world.facts().state, "assigned");
    let said = world.dispatch().expect("delivered");
    let main = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"]);
    let job = said["remote_job"].as_str().expect("a job").to_string();
    assert!(job.starts_with(&format!("agent-{}-", &main[..12])), "{job}");
    assert_eq!(said["base"], main.as_str());
    assert_eq!(said["prompt_mode"], "oneshot");
    // The task is delivered, naming the job, in the same transaction.
    let facts = world.facts();
    assert_eq!(facts.state, "delivered");
    assert_eq!(facts.remote_job.as_deref(), Some(job.as_str()));
    let row = world.job(&job);
    assert_eq!(row.kind, RemoteJobKind::Agent);
    assert_eq!(row.state(), RemoteJobState::Queued);
    assert_eq!(row.task_id, Some(world.task));
    assert_eq!(row.mission_id, Some(facts.mission_id));
    assert_eq!(row.base_commit.as_deref(), Some(main.as_str()));
    let inputs = &row.spec["inputs"];
    let prompt = format!("Fix the parser.\n\n{PROMPT_FOOTER}");
    assert_eq!(inputs["initial_prompt"], prompt.as_str());
    assert_eq!(inputs["workspace"]["base"], main.as_str());
    let repo = crate::integrate::mirror_repo(&world.mirror());
    assert_eq!(inputs["workspace"]["repo"], repo.as_str());
    assert_eq!(
        row.spec["env"]["SPAWN_TASK_ID"],
        world.task.to_string().as_str()
    );
    // Its baseline is published where the gateway reads it.
    assert_eq!(row.spec["artifact_urls"][0]["role"], "baseline_bundle");
    let published = std::fs::read_dir(world.artifacts()).map_or(0, Iterator::count);
    assert!(published > 0, "the baseline is published");
    // A node takes it with an engine slot and 32 GiB of L0.
    let (leased, epoch, cost) = world.lease();
    assert_eq!((leased.as_str(), epoch), (job.as_str(), 1));
    assert_eq!(cost, json!({"agent_claude": 1, "tmpfs_mb": 32_768}));
    // Delivered once: a second delivery is refused, and queues nothing.
    let again = world.dispatch().expect_err("delivered already");
    assert!(again.contains("is delivered"), "{again}");
    assert!(world.queued_agents().is_empty());
}

#[test]
fn an_unknown_task_is_refused_and_publishes_nothing() {
    let world = World::new("deliver_refused", "Fix the parser.");
    let unknown = Remote {
        task: world.task + 1000,
        ..world.remote()
    };
    let refused = dispatch(
        &world.store,
        &world.root(),
        &unknown,
        &world.lookup(),
        DispatchMode::Manual,
    );
    let refused = refused.expect_err("no such task");
    assert!(refused.contains("no task"), "{refused}");
    assert!(world.queued_agents().is_empty());
    let published = std::fs::read_dir(world.artifacts()).map_or(0, Iterator::count);
    assert_eq!(published, 0, "nothing is published for a refused task");
}

/// RC6 (production task #10, Spawn's own rsi/backlog Objective 4): a brief
/// whose composed prompt is 6396 bytes — over the 6144-byte inline budget —
/// used to fail every remote-redispatch with "shorten the brief" forever and
/// leave the task `task_undelivered`. The full prompt is now externalized as
/// `.spawn/context/brief.md` in the job's single context pack; the grant
/// carries only a short pointer and stays inside the node protocol's 8 KiB
/// Grant cap, so old spawn-node v0.1.11 nodes (which enforce the cap and
/// already unpack context packs) accept it unchanged.
#[test]
#[allow(clippy::too_many_lines)]
fn rc6_a_6396_byte_backlog_prompt_is_externalized_and_the_grant_stays_small() {
    // Reproduce the production composition exactly: brief + "\n\n" + footer.
    let brief_len = 6396usize - 2 - PROMPT_FOOTER.len();
    let brief = "o".repeat(brief_len);
    let expected_full = format!("{brief}\n\n{PROMPT_FOOTER}");
    assert_eq!(expected_full.len(), 6396, "the production overflow shape");
    let cap_error = prompt_with(&brief, Footer::Report).expect_err("the inline cap still binds");
    assert!(cap_error.contains("shorten the brief"), "{cap_error}");

    let world = World::new("rc6_6396", &brief);
    let said = world
        .dispatch()
        .expect("the over-cap backlog task delivers via the externalized brief");
    let job = said["remote_job"].as_str().expect("a job").to_string();
    let row = world.job(&job);

    // The inline grant prompt is the short pointer, never the 6396-byte brief.
    let prompt = row.spec["inputs"]["initial_prompt"]
        .as_str()
        .expect("initial prompt");
    assert_eq!(prompt, external_brief_prompt());
    assert!(
        prompt.len() < 300,
        "the pointer is short: {} bytes",
        prompt.len()
    );

    // The grant a node validates stays within the 32 KiB protocol cap (and even
    // under the 8 KiB legacy cap for older spawn-node v0.1.11 nodes).
    let grant = queued_grant(&row);
    grant
        .validate()
        .expect("the grant passes the node validator");
    let grant_bytes = serde_json::to_vec(&grant).expect("grant json");
    assert!(
        grant_bytes.len() <= 8 * 1024,
        "the serialized grant is {} bytes, over the 8 KiB legacy compat cap (protocol Limit::Grant is 32 KiB)",
        grant_bytes.len()
    );

    // Exactly one ContextPack artifact, its digest naming the published archive.
    let artifacts = row.spec["artifact_urls"].as_array().expect("artifacts");
    let roles: Vec<&str> = artifacts
        .iter()
        .map(|artifact| artifact["role"].as_str().expect("role"))
        .collect();
    assert_eq!(roles, ["baseline_bundle", "context_pack"]);
    let digest = artifacts[1]["digest"].as_str().expect("pack digest");
    let hex = digest.strip_prefix("sha256:").expect("sha256 prefix");
    let archive = std::fs::read(world.artifacts().join("sha256").join(&hex[..2]).join(hex))
        .expect("pack file");
    assert_eq!(sha256_hex(&archive), hex);
    let artifact_size =
        usize::try_from(artifacts[1]["size"].as_u64().unwrap()).expect("artifact size fits usize");
    assert_eq!(artifact_size, archive.len());

    // The pack unpacks to brief.md carrying the FULL composed prompt verbatim,
    // and its rebuilt manifest names the brief's digest.
    let members = crate::deliver::unpack(&archive).expect("a plain ustar pack");
    let brief_file = members
        .get(crate::deliver::context_pack::BRIEF_FILE)
        .expect("brief.md is a pack member");
    assert_eq!(
        brief_file,
        expected_full.as_bytes(),
        "the full brief ships intact"
    );
    let manifest: Value = serde_json::from_slice(members.get("manifest.json").expect("manifest"))
        .expect("manifest json");
    let manifest_digest = manifest["digests"][crate::deliver::context_pack::BRIEF_FILE]
        .as_str()
        .expect("brief digest in manifest");
    let manifest_hex = manifest_digest
        .strip_prefix("sha256:")
        .unwrap_or(manifest_digest);
    assert_eq!(manifest_hex, sha256_hex(brief_file));
}

/// RC6 merge arm: a CONTRACTED task with an over-long brief keeps its
/// contract/bundle/records pack and gains `brief.md` in the same single
/// context-pack artifact (the grant still carries exactly one ContextPack).
#[test]
#[allow(clippy::too_many_lines)]
fn rc6_long_brief_merges_into_the_contract_context_pack() {
    // Long enough to overflow the inline budget even with the long handoff
    // footer (6000 + separator + HANDOFF_FOOTER > 6144).
    let brief = "q".repeat(6_000);
    let world = World::new("rc6_contract", &brief);
    let contract = world.contract(&[dir_lease("src")], true);
    let said = world.dispatch().expect("contracted long-brief delivery");
    let digest = said["context_digest"].as_str().expect("digest");
    let job = said["remote_job"].as_str().expect("job");
    let row = world.job(job);
    let artifacts = row.spec["artifact_urls"].as_array().expect("artifacts");
    let roles: Vec<&str> = artifacts
        .iter()
        .map(|artifact| artifact["role"].as_str().expect("role"))
        .collect();
    assert_eq!(roles, ["baseline_bundle", "context_pack"]);
    let hex = digest.strip_prefix("sha256:").expect("hex");
    let archive =
        std::fs::read(world.artifacts().join("sha256").join(&hex[..2]).join(hex)).expect("pack");
    let members = crate::deliver::unpack(&archive).expect("ustar");
    assert_eq!(
        members["contract.json"],
        contract.contract.encode().expect("canonical contract")
    );
    let brief_file = members
        .get(crate::deliver::context_pack::BRIEF_FILE)
        .expect("brief.md merged");
    let expected = format!("{brief}\n\n{HANDOFF_FOOTER}");
    assert_eq!(brief_file, expected.as_bytes());
    queued_grant(&row)
        .validate()
        .expect("the merged-pack grant validates");
}

/// RC7 + RC10 chain against a real ledger and PG: a dead-lettered remote task
/// is restarted through the same descriptor the CLI uses,
/// `redispatch_dead_restart` queues a fresh job preserving the run shape, and
/// the old job's open dead-letter alert is then reconciled/cleared because
/// the task's canonical job moved to the new delivery.
#[test]
#[allow(clippy::too_many_lines)]
fn rc7_dead_restart_redelivers_and_rc10_reconciles_the_alert() {
    let world = World::new("rc7chain", "Fix the parser.");
    let said = world.dispatch().expect("first delivery");
    let job1 = said["remote_job"].as_str().expect("job").to_string();

    // Drive job1 through grant + result + a dead-letter fault (the state the
    // collector reaches for an unrecoverable failure).
    let (leased, epoch, _cost) = world.lease();
    assert_eq!(leased, job1);
    let result_body = json!({"v": 1, "exit_code": 6, "seconds": 3,
                             "result_sha256": "d".repeat(64),
                             "log_sha256": "e".repeat(64), "log_bytes": "18"});
    let done = world
        .store
        .node_gw_result(&world.node, &job1, epoch, &result_body, |done| *done)
        .expect("result stored");
    assert!(done.answer, "result accepted");
    let fault = world
        .store
        .remote_job_fault(&job1, epoch, "wrapper_error", true, FaultNext::DeadLetter)
        .expect("dead-letter fault");
    assert!(
        matches!(
            fault,
            FaultOutcome::Applied {
                next: FaultNext::DeadLetter,
                ..
            }
        ),
        "{fault:?}"
    );
    assert_eq!(world.job(&job1).state(), RemoteJobState::DeadLetter);
    alert_dead_letter(&world.store, &job1, Some(world.task), "three strikes");

    // While the task still names the dead job, the alert is live and kept.
    assert!(
        world
            .store
            .stale_dead_letter_alerts()
            .expect("query")
            .is_empty()
    );

    // RC7: the SQL restart resets the task and returns the redispatch descriptor.
    let restarted = world
        .store
        .task_restart(world.task, Some("stalled"))
        .expect("dead remote task restart");
    assert_eq!(restarted["redispatch"], true, "{restarted}");
    assert_eq!(restarted["old_remote_job"], job1);
    assert_eq!(restarted["reset_state"], "assigned");

    // The CLI arm calls the fenced dispatch with the descriptor.
    let redelivered =
        redispatch_dead_restart(&world.store, &world.root(), &restarted, &world.lookup())
            .expect("the fresh redispatch queues a new job");
    let job2 = redelivered["remote_job"]
        .as_str()
        .expect("new job")
        .to_string();
    assert_ne!(job2, job1);
    assert_eq!(world.facts().remote_job.as_deref(), Some(job2.as_str()));
    // The replacement preserves the prior run's engine/timeout shape.
    let row2 = world.job(&job2);
    assert_eq!(row2.spec["inputs"]["engine"], "claude");
    assert_eq!(row2.spec["timeout_s"], 14_400);
    queued_grant(&row2)
        .validate()
        .expect("the replacement grant is valid");

    // RC10: the superseded alert is selected and the reconciliation clears it
    // exactly once; a second pass has nothing to do.
    let stale = world.store.stale_dead_letter_alerts().expect("stale query");
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(stale[0].key, format!("remote_agent_dead:{job1}"));
    assert_eq!(reconcile_dead_letter_alerts(&world.store), 1);
    assert!(
        world
            .store
            .stale_dead_letter_alerts()
            .expect("query")
            .is_empty()
    );
    assert_eq!(reconcile_dead_letter_alerts(&world.store), 0);
    // The old alert record is folded cleared (the fired alert remains in the log).
    assert_eq!(
        world.dead_alerts(&job1).len(),
        1,
        "the fired event stays in the log"
    );
}

/// RC10 cancellation arm at the Rust reconciliation layer: cancelling the task
/// makes its open dead-letter alert stale and the pass clears it.
#[test]
fn rc10_cancelled_task_alert_is_reconciled() {
    let world = World::new("rc10cancel", "Fix the parser.");
    let said = world.dispatch().expect("delivery");
    let job = said["remote_job"].as_str().expect("job").to_string();
    alert_dead_letter(&world.store, &job, Some(world.task), "dead");
    assert!(
        world
            .store
            .stale_dead_letter_alerts()
            .expect("query")
            .is_empty()
    );
    world
        .store
        .task_cancel(world.task)
        .expect("cancel the task");
    let stale = world.store.stale_dead_letter_alerts().expect("stale query");
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].key, format!("remote_agent_dead:{job}"));
    assert_eq!(reconcile_dead_letter_alerts(&world.store), 1);
    assert!(
        world
            .store
            .stale_dead_letter_alerts()
            .expect("query")
            .is_empty()
    );
}

/// R2 P1-3 CLI half: the automatic re-dispatch path repeats the
/// mission-liveness predicate immediately before the fenced delivery. A
/// mission paused after the waiting query's read (here: paused before the
/// Auto dispatch) is refused after the base publication but before any
/// `task.delivered` record or queued agent job; clearing the pause lets the
/// same Auto path deliver.
#[test]
fn an_auto_dispatch_skips_a_paused_mission_without_delivery_or_job() {
    let world = World::new("auto_pause", "Fix the parser.");
    let mission = world.facts().mission_id;
    world
        .admin()
        .execute(
            "update mission_missions set pause_event = spawn_now_ms() where id = $1",
            &[&mission],
        )
        .expect("pause the mission");
    let error = world
        .dispatch_auto()
        .expect_err("a paused mission is skipped by Auto dispatch");
    assert!(
        error.contains("paused") || error.contains("halted"),
        "the error names the pause/halt: {error}"
    );
    assert_eq!(world.facts().state, "assigned", "the task is not delivered");
    assert!(
        world.records("task.delivered").is_empty(),
        "no delivery record is written"
    );
    assert!(world.queued_agents().is_empty(), "no agent job is queued");

    // With the pause cleared the Auto path runs the full delivery.
    world
        .admin()
        .execute(
            "update mission_missions set pause_event = null where id = $1",
            &[&mission],
        )
        .expect("unpause the mission");
    let said = world.dispatch_auto().expect("Auto dispatch delivers live");
    assert_eq!(said["delivered"], true);
    assert_eq!(world.records("task.delivered").len(), 1);
    assert_eq!(world.queued_agents().len(), 1);
}

/// A resident whose workspace is bound to another source than the task's
/// mission (its first task was on a mission without one: a scratch
/// workspace) is never delivered to a node: the node's return would be
/// published to a repository its workspace never reads. Nothing is
/// published or queued.
#[test]
fn a_remote_delivery_refuses_an_agent_bound_to_another_source() {
    let world = World::new("deliver_other_source", "Fix the parser.");
    world
        .store
        .resident_propose("core", "Owns it")
        .expect("propose");
    world.store.resident_approve("core").expect("approve");
    let scratch = world
        .store
        .mission_add("scratch work", &json!([]), "human")
        .expect("a mission");
    world
        .store
        .task_assign(scratch, "resident", "core", "first", "default")
        .expect("its first task");
    let mission = world.facts().mission_id;
    let task = world
        .store
        .task_assign(scratch, "resident", "core", "Fix the parser.", "default")
        .expect("second task");
    // Reproduce a pre-isolation row. New cross-mission assignments are refused.
    world
        .admin()
        .execute(
            "update mission_tasks set mission_id = $1 where id = $2",
            &[&mission, &task],
        )
        .expect("legacy task");
    let remote = Remote {
        task,
        ..world.remote()
    };
    let refused = dispatch(
        &world.store,
        &world.root(),
        &remote,
        &world.lookup(),
        DispatchMode::Manual,
    )
    .expect_err("bound to a scratch workspace");
    assert!(refused.contains("not on its mission's source"), "{refused}");
    assert!(world.queued_agents().is_empty());
    let published = std::fs::read_dir(world.artifacts()).map_or(0, Iterator::count);
    assert_eq!(published, 0, "nothing is published for a task refused");
}

/// A resident that ran before its first mission task works on the default
/// repository (`agent_source` is `None`): it is never delivered to a node
/// either. Nothing is published or queued.
#[test]
fn a_remote_delivery_refuses_a_resident_on_the_default_repository() {
    use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, Source};
    use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId};
    use spawn_core::port::EventLog;
    let world = World::new("deliver_default_repo", "Fix the parser.");
    world
        .store
        .resident_propose("early", "Owns it")
        .expect("propose");
    world.store.resident_approve("early").expect("approve");
    world
        .store
        .append(NewEvent {
            agent_id: AgentId::new("agent_resident_early").expect("an agent"),
            session_id: SessionId::new("session_resident_early").expect("a session"),
            execution_id: Some(ExecutionId::new("exec_resident_early_1").expect("an execution")),
            source: Source::Bridge,
            source_event_id: Some("early-start".to_string()),
            kind: EventKind::ExecutionStarted {
                engine: ENGINE.to_string(),
                workspace: spawn_core::id::WorkspaceId::new("1:/workspaces/early")
                    .expect("a workspace"),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        })
        .expect("started before its first task");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let mission = world.facts().mission_id;
    let task = world
        .store
        .task_assign(mission, "resident", "early", "Fix the parser.", "default")
        .expect("its first task");
    let agent = TaskFacts::read(&world.store, task)
        .expect("the task")
        .agent_id;
    assert_eq!(agent, "agent_resident_early");
    assert_eq!(
        world.store.agent_source(&agent).expect("read"),
        None,
        "bound to the default repository"
    );
    let remote = Remote {
        task,
        ..world.remote()
    };
    let refused = dispatch(
        &world.store,
        &world.root(),
        &remote,
        &world.lookup(),
        DispatchMode::Manual,
    )
    .expect_err("bound to the default repository");
    assert!(refused.contains("the default repository"), "{refused}");
    assert!(world.queued_agents().is_empty());
    let published = std::fs::read_dir(world.artifacts()).map_or(0, Iterator::count);
    assert_eq!(published, 0, "nothing is published for a task refused");
}

/// A task sent back whose agent's `spawn/<agent>` on the source no longer
/// holds the work returned from a node (made again at main, or removed so
/// a new task's base would be main) is refused before its base is
/// published or a job queued: the job would start behind that work. Once
/// the branch holds it again, the task is delivered on it.
#[test]
fn a_delivery_whose_base_lost_the_returned_work_is_refused() {
    let world = World::new("revise_lost", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let collected = world.collect();
    assert!(
        matches!(collected.as_slice(), [(_, Collected::Reported { .. })]),
        "{collected:?}"
    );
    world
        .store
        .task_review(world.task, false, "the parser still fails on tabs", None)
        .expect("sent back");
    let agent = world.facts().agent_id;
    let returned = world.store.agent_remote_return_head(&agent).expect("read");
    assert_eq!(returned.map(|(_, commit)| commit), Some(head.clone()));
    let spawn_ref = format!("refs/heads/spawn/{agent}");
    let main = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"]);

    git(&["--git-dir", &world.source, "update-ref", &spawn_ref, &main]);
    let refused = world.dispatch().expect_err("made again at main");
    assert!(
        refused.contains("lacks its work returned from a node"),
        "{refused}"
    );
    assert_eq!(world.facts().state, "revise", "not delivered");
    assert!(world.queued_agents().is_empty(), "nothing queued");

    git(&["--git-dir", &world.source, "update-ref", "-d", &spawn_ref]);
    let lookup = world.lookup();
    let fresh = crate::integrate::publish_agent_base(
        &world.root(),
        &world.source,
        &agent,
        false,
        Some(&head),
        &lookup,
    );
    let Err(refused) = fresh else {
        panic!("a new task's base, main, lacks the returned work");
    };
    assert!(
        refused.contains("lacks its work returned from a node"),
        "{refused}"
    );

    git(&["--git-dir", &world.source, "update-ref", &spawn_ref, &head]);
    let said = world.dispatch().expect("delivered on the branch again");
    assert_eq!(said["base"], head.as_str());
}

#[test]
fn a_returned_head_is_pushed_recorded_and_reported_then_judged_valid() {
    let world = World::new("collect", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    // Nothing is collected before the gateway stores the result.
    assert_eq!(world.collect(), []);
    let returned = agent_return(&base, &head, &bundle, "Fixed the parser; tests pass.");
    let (meta, log) = meta(&job, epoch, Some(returned));
    world.finish(&meta, &log, &bundle);
    let reported = Collected::Reported {
        task: world.task,
        head: head.clone(),
    };
    assert_eq!(world.collect(), [(job.clone(), reported)]);
    // Pushed without force to the agent's branch, the scratch ref gone.
    assert_eq!(world.agent_branch().as_deref(), Some(head.as_str()));
    assert_eq!(world.mirror_ref(&format!("{RETURNS_REF}/{job}")), None);
    // The agent's checkpoint, under the job's execution, keyed once.
    let facts = world.facts();
    let checkpoints = world.checkpoints();
    let [(execution, key, detail)] = checkpoints.as_slice() else {
        panic!("one checkpoint: {checkpoints:?}");
    };
    let exec = format!("exec_{job}");
    assert_eq!(execution.as_deref(), Some(exec.as_str()));
    let keyed = format!("node-return:{job}:{epoch}");
    assert_eq!(key.as_deref(), Some(keyed.as_str()));
    assert_eq!(detail["reason"], "node_returned");
    assert_eq!(detail["artifact"]["commit"], head.as_str());
    assert_eq!(detail["artifact"]["branch"], facts.agent_id.as_str());
    let project = detail["artifact"]["project"].as_str().expect("a project");
    let artifact = ArtifactRef {
        project: project.to_string(),
        branch: BranchName::new(facts.agent_id.as_str()).expect("a branch"),
        commit: CommitId::new(head.as_str()).expect("a commit"),
    };
    let again = world
        .store
        .node_return_record(&facts.agent_id, &facts.session_id, &job, epoch, artifact)
        .expect("recorded");
    assert!(!again, "a collection run again records the return once");
    // The log reads it back whole, a typed event of the job's execution.
    let read = spawn_core::port::EventLog::read_global(
        &world.store,
        spawn_core::event::GlobalPosition::default(),
        100_000,
    )
    .expect("every event decodes");
    let returned: Vec<_> = read
        .iter()
        .filter(|record| {
            matches!(
                record.event.kind,
                spawn_core::event::EventKind::ArtifactCommitted { .. }
            )
        })
        .collect();
    let [returned] = returned.as_slice() else {
        panic!("one checkpoint read: {returned:?}");
    };
    let execution = returned.event.execution_id.as_ref();
    let execution = execution.map(spawn_core::id::ExecutionId::as_str);
    assert_eq!(execution, Some(exec.as_str()));
    // The task reported with the head, and the run judged valid.
    assert_eq!(facts.state, "reported");
    let reports = world.records("task.reported");
    let [report] = reports.as_slice() else {
        panic!("one report: {reports:?}");
    };
    assert_eq!(report["report"], "Fixed the parser; tests pass.");
    assert_eq!(report["commit"], head.as_str());
    assert!(
        !world.result_dir(&job, 1).exists(),
        "the results are removed"
    );
    assert_eq!(world.completed(), []);
    assert_eq!(world.collect(), []);
    assert!(world.dead_alerts(&job).is_empty());
}

#[test]
fn a_return_with_no_commits_reports_its_base() {
    let world = World::new("collect_empty", "Look, change nothing.");
    world.dispatch().expect("delivered");
    let (job, epoch, _) = world.lease();
    let base = world.job(&job).base_commit.expect("a base");
    let (meta, log) = meta(&job, epoch, Some(agent_return(&base, &base, &[], "")));
    world.finish(&meta, &log, &[]);
    let reported = Collected::Reported {
        task: world.task,
        head: base.clone(),
    };
    assert_eq!(world.collect(), [(job.clone(), reported)]);
    assert_eq!(world.agent_branch().as_deref(), Some(base.as_str()));
    let reports = world.records("task.reported");
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0]["report"], "(the remote agent wrote no report)");
    assert_eq!(reports[0]["commit"], base.as_str());
    assert_eq!(world.checkpoints().len(), 1);
    assert!(!world.result_dir(&job, 1).exists());
}

/// One row of [`FAULTS`] from a fresh delivery: judged the node's fault as
/// the row says, its results removed, the task untouched, the job where the
/// ledger sent it, and an alert exactly when it is dead-lettered.
fn assert_fault(n: usize, (how, evidence, strike, want): (&str, &str, bool, FaultNext)) {
    let world = World::new(&format!("fault_{n}"), "Fix the parser.");
    let (job, epoch, (base, head, mut bundle)) = world.delivered_and_worked();
    let returned = agent_return(&base, &head, &bundle, "done");
    let (mut meta, log) = meta(&job, epoch, Some(returned));
    change(how, &mut meta, &mut bundle);
    if meta.agent_return.is_none() {
        bundle.clear();
    }
    world.finish(&meta, &log, &bundle);
    let collected = world.collect();
    let [(id, Collected::Faulted { failure, next })] = collected.as_slice() else {
        panic!("{how}: {collected:?}");
    };
    assert_eq!(
        (
            id.as_str(),
            failure.evidence.as_str(),
            failure.strike,
            *next
        ),
        (job.as_str(), evidence, strike, Some(want)),
        "{how}"
    );
    assert!(
        !world.result_dir(&job, 1).exists(),
        "{how}: results removed"
    );
    // Never the task's: still delivered on this job, nothing reported.
    let facts = world.facts();
    assert_eq!(facts.state, "delivered", "{how}");
    assert_eq!(facts.remote_job.as_deref(), Some(job.as_str()), "{how}");
    assert!(world.records("task.reported").is_empty(), "{how}");
    assert!(world.checkpoints().is_empty(), "{how}");
    assert_eq!(world.agent_branch(), None, "{how}");
    let job_row = world.job(&job);
    let dead_lettered = want == FaultNext::DeadLetter;
    let state = if dead_lettered {
        RemoteJobState::DeadLetter
    } else {
        RemoteJobState::Queued
    };
    assert_eq!(job_row.state(), state, "{how}");
    assert_eq!(
        world.dead_alerts(&job).len(),
        usize::from(dead_lettered),
        "{how}"
    );
    // Only the job's own L0 spills, to the same node's L1. A graceful drain
    // (RC1 self-heal) likewise keeps the draining node eligible: it returns
    // after its upgrade and must take the job again, so it is not excluded.
    let spilled = evidence == TMPFS_BUDGET_EXCEEDED;
    let drained = evidence == AGENT_DRAINED;
    if !dead_lettered {
        let excluded = job_row.excluded_nodes.contains(&world.node);
        assert_eq!(
            excluded,
            !spilled && !drained,
            "{how}: {:?}",
            job_row.excluded_nodes
        );
        assert_eq!(job_row.cost.get("scratch_mb").is_some(), spilled, "{how}");
        assert_eq!(job_row.cost.get("tmpfs_mb").is_some(), !spilled, "{how}");
    }
    assert_eq!(world.collect(), [], "{how}: judged once");
}

#[test]
fn every_failure_of_a_returned_job_is_the_nodes_and_never_the_tasks() {
    for (n, row) in FAULTS.into_iter().enumerate() {
        assert_fault(n, row);
    }
}

#[test]
fn a_return_the_agents_branch_refuses_is_dead_lettered_and_kept() {
    let world = World::new("non_ff", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    // Meanwhile someone else's commit lands on the agent's branch.
    let other = world.dir.0.join("other");
    let other_path = other.to_string_lossy().to_string();
    git(&["clone", "-q", &world.source, &other_path]);
    std::fs::write(other.join("other.txt"), "other\n").expect("write");
    commit_in(&other_path, "other");
    let moved = git(&["-C", &other_path, "rev-parse", "HEAD"]);
    let refspec = format!("HEAD:refs/heads/spawn/{}", world.facts().agent_id);
    git(&["-C", &other_path, "push", "-q", "origin", &refspec]);
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let collected = world.collect();
    let [(_, Collected::Faulted { failure, next })] = collected.as_slice() else {
        panic!("{collected:?}");
    };
    assert_eq!(failure.evidence, "non_fast_forward");
    assert_eq!(
        (failure.strike, *next),
        (false, Some(FaultNext::DeadLetter))
    );
    // The branch is not forced; the work stays in the mirror for a person.
    assert_eq!(world.agent_branch().as_deref(), Some(moved.as_str()));
    let scratch = format!("{RETURNS_REF}/{job}");
    assert_eq!(world.mirror_ref(&scratch).as_deref(), Some(head.as_str()));
    assert!(failure.reason.contains(&scratch), "{}", failure.reason);
    // Dead-lettered with one alert; the task waits for a person.
    assert_eq!(world.job(&job).state(), RemoteJobState::DeadLetter);
    let alerts = world.dead_alerts(&job);
    let [alert] = alerts.as_slice() else {
        panic!("one alert: {alerts:?}");
    };
    assert_eq!(alert["kind"], "remote_agent_dead_letter");
    assert_eq!(alert["subject"], format!("task #{}", world.task).as_str());
    alert_dead_letter(&world.store, &job, Some(world.task), "again");
    assert_eq!(world.dead_alerts(&job).len(), 1, "one alert per job");
    assert_eq!(world.facts().state, "delivered");
    assert!(world.checkpoints().is_empty());
    assert!(world.records("task.reported").is_empty());
}

#[test]
fn a_task_sent_back_is_delivered_again_on_its_agents_branch() {
    let world = World::new("revise", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let collected = world.collect();
    assert!(
        matches!(collected.as_slice(), [(_, Collected::Reported { .. })]),
        "{collected:?}"
    );
    world
        .store
        .task_review(world.task, false, "the parser still fails on tabs", None)
        .expect("sent back");
    assert_eq!(world.facts().state, "revise");
    let said = world.dispatch().expect("delivered again");
    let again = said["remote_job"].as_str().expect("a job");
    assert_ne!(again, job);
    assert_eq!(said["base"], head.as_str());
    assert_eq!(world.job(again).base_commit.as_deref(), Some(head.as_str()));
    assert_eq!(world.facts().remote_job.as_deref(), Some(again));
    // Its prompt carries the review that sent it back.
    let prompt = world.job(again).spec["inputs"]["initial_prompt"].clone();
    let prompt = prompt.as_str().expect("a prompt").to_string();
    assert!(
        prompt.contains("the parser still fails on tabs"),
        "{prompt}"
    );
    assert!(
        prompt.contains("was sent back by the supervisor"),
        "{prompt}"
    );
    assert!(prompt.starts_with("Fix the parser."), "{prompt}");
}

/// The marker-pollution guard end to end: a first round leaves the agent's
/// `spawn/<agent>` at tip `T`; main then advances with a competing change
/// to the same file, so the revise dispatch's main fold is a conflicted
/// merge `M` (trailer, markers committed) published at
/// `refs/spawn-remote-base/<agent>` and used as the job's base. When the
/// node returns `M` unchanged (`head == base`, no bundle), collection must
/// not push `M` to the agent's branch: the report and the reservation are
/// recorded against `M^1 = T`, the branch stays at `T`, the guarded note is
/// the task's latest report, and the return lock is settled.
#[test]
fn an_unresolved_conflicted_merge_return_is_recorded_against_the_tip() {
    let world = World::new("marker_guard", "Fix the parser.");
    // Round one: the agent works on main and its returned head becomes the
    // source's refs/heads/spawn/<agent> tip T.
    let (job1, epoch1, (base0, tip, bundle1)) = world.delivered_and_worked();
    let (meta1, log1) = meta(
        &job1,
        epoch1,
        Some(agent_return(&base0, &tip, &bundle1, "first round done")),
    );
    world.finish(&meta1, &log1, &bundle1);
    let first = world.collect();
    assert!(
        matches!(first.as_slice(), [(_, Collected::Reported { head, .. })] if head == &tip),
        "{first:?}"
    );

    // Main advances on the source with a competing addition of the same
    // path the agent's tip added (work.txt): an add/add conflict when the
    // revise base folds main into T.
    push_competing_main_commit(&world);

    // The judge sends the task back; the revise dispatch builds the
    // conflicted merge base through the real publish path.
    world
        .store
        .task_review(
            world.task,
            false,
            "work.txt conflicts with current main: resolve the markers",
            None,
        )
        .expect("sent back");
    let said = world
        .dispatch()
        .expect("the revise dispatch records the conflicted sync");
    assert_eq!(said["main_sync"], "conflicted", "{said}");
    let merge = said["base"].as_str().expect("merge base sha").to_string();
    let job2 = said["remote_job"].as_str().expect("job id").to_string();
    assert_ne!(job2, job1);
    let prompt = world.job(&job2).spec["inputs"]["initial_prompt"]
        .as_str()
        .expect("prompt")
        .to_string();
    assert!(prompt.contains("conflict markers"), "{prompt}");
    assert!(prompt.contains("work.txt"), "{prompt}");
    assert_eq!(
        world.job(&job2).base_commit.as_deref(),
        Some(merge.as_str())
    );

    // The node leases the job and returns the conflicted merge unchanged:
    // no resolution commit, no bundle (head == base).
    let (leased, epoch2, _) = world.lease();
    assert_eq!(leased, job2);
    let returned = agent_return(&merge, &merge, &[], "the agent returned the marked merge");
    let (meta2, log2) = meta(&job2, epoch2, Some(returned));
    world.finish(&meta2, &log2, &[]);

    let collected = world.collect();
    let [(id, outcome)] = collected.as_slice() else {
        panic!("one collected job: {collected:?}");
    };
    assert_eq!(id, &job2);
    match outcome {
        Collected::Reported { task, head } => {
            assert_eq!(*task, world.task);
            assert_eq!(
                head, &tip,
                "recorded against T = M^1, never the marker merge M"
            );
        }
        other => panic!("expected Reported against the safe tip, got {other:?}"),
    }

    assert_marker_guard_settled(&world, &merge, &tip);
}

/// Clone the harness source into a scratch dir, add a competing `work.txt`
/// on main and push it, recreating the add/add conflict with the agent tip
/// (the agent's round-one work added the same path from the old main).
fn push_competing_main_commit(world: &World) {
    let advance = world.dir.0.join("main-advance");
    let advance_s = advance.to_string_lossy().to_string();
    git(&["clone", "-q", "--", &world.source, &advance_s]);
    std::fs::write(
        advance.join("work.txt"),
        "main's competing work on work.txt\n",
    )
    .expect("write competing main file");
    commit_in(&advance_s, "main adds competing work.txt");
    git(&["-C", &advance_s, "push", "-q", "origin", "main"]);
}

/// Assert the marker-guard outcome after an unchanged conflicted return:
/// `refs/heads/spawn/<agent>` stays at the safe tip `tip` (`M^1`), the
/// immutable SHA-named base ref `refs/spawn-remote-base/<M>` holds the
/// marker merge `merge` in mirror and source, the latest `task.reported`
/// names `tip` and carries the guard note with `merge`'s short SHA, no
/// alert fired, and the return lock is deleted.
fn assert_marker_guard_settled(world: &World, merge: &str, tip: &str) {
    assert_eq!(
        world.agent_branch().as_deref(),
        Some(tip),
        "refs/heads/spawn/<agent> stays at the revision tip"
    );
    let base_ref = crate::remote_main_sync::remote_base_ref_for(merge);
    assert_eq!(
        world.mirror_ref(&base_ref).as_deref(),
        Some(merge),
        "the mirror's {base_ref} is M"
    );
    let listed = git(&["ls-remote", "--", &world.source, &base_ref]);
    let source_sha = listed.split_whitespace().next().expect("source base ref");
    assert_eq!(source_sha, merge, "the source's {base_ref} is M");
    let reports = world.records("task.reported");
    let latest = reports
        .last()
        .expect("two task reports (round one and guarded round two)");
    assert_eq!(
        latest["commit"].as_str(),
        Some(tip),
        "the report's commit is the safe tip"
    );
    let report_text = latest["report"].as_str().expect("report text");
    assert!(
        report_text.contains("returned the conflicted merge base"),
        "{report_text}"
    );
    assert!(
        report_text.contains(&merge[..12]),
        "the note names the conflict base short sha: {report_text}"
    );
    assert!(
        world.records("alert.fired").is_empty(),
        "no unreported alert"
    );
    let locks = world
        .admin()
        .query(
            "select count(*) from spawn_remote_return_locks where task_id = $1",
            &[&world.task],
        )
        .expect("lock count");
    assert_eq!(
        locks[0].get::<_, i64>(0),
        0,
        "the return lock was settled and deleted"
    );
}

/// A handoff draft under `contract`, summed up as `summary`, citing
/// `src/fix.rs` as its artifact and its one fact's evidence.
fn handoff_draft(contract: &spawn_postgres::HeldContract, summary: &str) -> String {
    json!({
        "contract": contract.digest.to_string(),
        "outcome": {"type": "done"},
        "summary": summary,
        "facts": [{"claim": "The fix is in.",
                   "evidence": {"type": "blob", "path": "src/fix.rs"}}],
        "artifacts": ["src/fix.rs"],
        "open": [],
    })
    .to_string()
}

/// A lease of the directory `path`, held exclusively.
fn dir_lease(path: &str) -> FileLockLease {
    FileLockLease {
        path: LeasePath::Dir(RepoPath::new(path).expect("a path")),
        mode: LeaseMode::Exclusive,
    }
}

/// A contracted task whose context store lacks a record its contract names
/// is refused before anything is published or queued: no node is sent a
/// contract it cannot read. The ledger refuses a contracted task's job that
/// names no context pack too (22023).
#[test]
fn a_contracted_task_missing_its_records_is_refused_with_nothing_published_or_queued() {
    let world = World::new("contracted", "Fix the parser.");
    let mission = world.facts().mission_id;
    world.contract(&[dir_lease("src")], false);
    assert!(world.facts().contracted);
    let refused = world.dispatch().expect_err("a record missing");
    assert!(refused.contains("does not hold"), "{refused}");
    let facts = world.facts();
    assert_eq!((facts.state.as_str(), facts.remote_job), ("assigned", None));
    assert!(world.queued_agents().is_empty());
    let published = std::fs::read_dir(world.artifacts()).map_or(0, Iterator::count);
    assert_eq!(published, 0, "nothing is published for it");
    let artifacts = [baseline()];
    let spec = job_spec(&Job {
        id: JOB,
        task: world.task,
        mission,
        repo: "spawn",
        base: BASE,
        prompt: "Fix the parser.",
        remote: &world.remote(),
        artifacts: &artifacts,
        required_labels: &[],
        native_resume: None,
    });
    let facts = world.facts();
    let refused = world
        .store
        .task_delivered_remote(world.task, &facts.fence(), &spec);
    let refused = refused.expect_err("the ledger refuses it").to_string();
    assert!(refused.contains("has a contract"), "{refused}");
    assert!(refused.contains("context pack"), "{refused}");
    assert!(world.queued_agents().is_empty());
}

/// Phase 2A: a contracted task goes to a node with its context pack (the
/// grant's `context_pack`, its digest the inputs' `context_digest`, the
/// archive published beside the base and holding the contract and its
/// records), its prompt saying where the context is, never what it holds;
/// the `.spawn/handoff.json` its agent commits is sealed from the returned
/// head and recorded as its report, its summary the report.
#[test]
fn a_contracted_task_goes_with_its_context_pack_and_reports_its_sealed_handoff() {
    let world = World::new("contracted_pack", "Fix the parser.");
    let contract = world.contract(&[dir_lease("src")], true);
    let said = world.dispatch().expect("delivered with its context");
    let digest = said["context_digest"]
        .as_str()
        .expect("its context digest")
        .to_string();
    let queued = world.queued_agents();
    let [job] = queued.as_slice() else {
        panic!("one job queued: {queued:?}");
    };
    assert_eq!(job.spec["inputs"]["context_digest"], digest.as_str());
    let artifacts = job.spec["artifact_urls"].as_array().expect("its artifacts");
    let roles: Vec<&str> = artifacts
        .iter()
        .map(|artifact| artifact["role"].as_str().expect("a role"))
        .collect();
    assert_eq!(roles, ["baseline_bundle", "context_pack"]);
    assert_eq!(artifacts[1]["digest"], digest.as_str());
    // The archive published is the pack its digest names.
    let hex = digest.strip_prefix("sha256:").expect("a sha256");
    let archive = std::fs::read(world.artifacts().join("sha256").join(&hex[..2]).join(hex))
        .expect("the archive published");
    assert_eq!(sha256_hex(&archive), hex);
    assert_eq!(artifacts[1]["size"], archive.len());
    let members = crate::deliver::unpack(&archive).expect("a plain ustar");
    assert_eq!(
        members["contract.json"],
        contract.contract.encode().expect("canonical")
    );
    for name in ["bundle.json", "manifest.json"] {
        assert!(members.contains_key(name), "{name}: {:?}", members.keys());
    }
    // Its prompt says where the context is, and how the handoff comes back.
    let prompt = job.spec["inputs"]["initial_prompt"]
        .as_str()
        .expect("a prompt");
    assert!(prompt.starts_with("Fix the parser."), "{prompt}");
    assert!(prompt.ends_with(HANDOFF_FOOTER), "{prompt}");
    assert!(
        !prompt.contains(contract.contract.goal.as_str()),
        "{prompt}"
    );
    // A node takes the grant made of it.
    queued_grant(job).validate().expect("a grant a node takes");
    // The node's work: the fix, and the handoff its agent committed.
    let (job_id, epoch, _) = world.lease();
    let draft = handoff_draft(&contract, "Fixed the parser.");
    let (base, head, bundle) = world.work_with(&[
        ("src/fix.rs", "pub fn fixed() {}\n"),
        (".spawn/handoff.json", draft.as_str()),
    ]);
    let (meta, log) = meta(
        &job_id,
        epoch,
        Some(agent_return(
            &base,
            &head,
            &bundle,
            "prose the contract never takes",
        )),
    );
    world.finish(&meta, &log, &bundle);
    let reported = Collected::Reported {
        task: world.task,
        head: head.clone(),
    };
    assert_eq!(world.collect(), [(job_id, reported)]);
    let records = world.records("task.reported");
    let record = records.last().expect("the report");
    assert_eq!(record["report"], "Fixed the parser.");
    assert_eq!(record["commit"], head.as_str());
    let handoff = &record["handoff"];
    assert_eq!(handoff["contract"], contract.digest.to_string());
    assert_eq!(handoff["commit"], head.as_str());
    assert_eq!(handoff["touched"], json!(["src/fix.rs"]), "never .spawn/");
    assert_eq!(
        handoff["artifacts"][0]["blob"],
        spawn_core::coord::Sha256::of(b"pub fn fixed() {}\n").to_string()
    );
    let facts = world.facts();
    assert_eq!(facts.state, "reported");
    assert_eq!(world.agent_branch().as_deref(), Some(head.as_str()));
    assert!(
        world
            .store
            .get_snapshot_by_oid(&head)
            .expect("snapshot query")
            .is_some(),
        "sealed return's commit is hydrated into D6"
    );
}

/// A contracted task's return with no handoff in its commit is never taken
/// as prose: for an unattended task under the auto-revision cap, collection
/// bounces the task to `revise` (with the refusal note) for automatic
/// re-dispatch without firing `remote_agent_unreported`, keeping the work on
/// the agent's branch. Its work kept its contract, so only its draft is at
/// fault: the bounce counts a revision but no quality rejection, and the
/// re-dispatch asks for the handoff alone.
#[test]
fn a_contracted_return_without_a_handoff_is_raised_never_taken_as_prose() {
    let world = World::new("contracted_unsealed", "Fix the parser.");
    world.contract(&[dir_lease("src")], true);
    world.dispatch().expect("delivered with its context");
    let (job, epoch, _) = world.lease();
    let (base, head, bundle) = world.work_with(&[("src/fix.rs", "pub fn fixed() {}\n")]);
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let collected = world.collect();
    let [(id, Collected::Unclaimed(why))] = collected.as_slice() else {
        panic!("unclaimed: {collected:?}");
    };
    assert_eq!(id, &job);
    assert!(why.contains("its handoff was not sealed"), "{why}");
    assert!(why.contains(".spawn/handoff.json"), "{why}");
    let key = format!("remote_agent_unreported:{job}");
    let alerts: Vec<Value> = world
        .records("alert.fired")
        .into_iter()
        .filter(|record| record["key"] == key.as_str())
        .collect();
    assert!(
        alerts.is_empty(),
        "unattended below-cap refusal auto-bounces without firing remote_agent_unreported: {alerts:?}"
    );
    let facts = world.facts();
    assert_eq!(facts.state, "revise");
    assert_eq!(facts.revisions, 1);
    assert!(facts.draft_only, "sent back for its draft alone");
    assert!(
        facts
            .review_note
            .as_deref()
            .is_some_and(|n| n.contains("its handoff was not sealed")),
        "{:?}",
        facts.review_note
    );
    let reviewed = world.records("task.reviewed");
    assert_eq!(reviewed.last().expect("the bounce")["quality"], false);
    let routed = world.store.routed_task(world.task).expect("ledger");
    let routed = routed.expect("the task");
    assert_eq!((routed.revisions, routed.quality_rejections), (1, 0));
    let waiting = world
        .store
        .remote_agent_revisions_waiting()
        .expect("waiting revisions");
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].task_id, world.task);
    assert!(world.records("task.reported").is_empty(), "no prose taken");
    assert_eq!(world.agent_branch().as_deref(), Some(head.as_str()));
    assert!(world.completed().is_empty(), "judged valid at {epoch}");
    assert!(
        world
            .store
            .get_snapshot_by_oid(&head)
            .expect("snapshot query")
            .is_some(),
        "refused return's commit is still hydrated into D6"
    );
    // Re-dispatched on its returned work: the handoff alone is asked for.
    let said = world.dispatch_auto().expect("re-dispatched");
    assert_eq!(said["base"], head.as_str(), "{said}");
    let row = world.job(said["remote_job"].as_str().expect("a job"));
    let prompt = row.spec["inputs"]["initial_prompt"]
        .as_str()
        .expect("a prompt");
    assert!(prompt.starts_with("Task #"), "{prompt}");
    assert!(prompt.contains("Do NOT redo the work"), "{prompt}");
    assert!(prompt.ends_with(HANDOFF_FOOTER), "{prompt}");
}

/// `files` (path and text) committed on the source's main, as a person's
/// push would.
fn main_with(world: &World, files: &[(&str, &str)]) {
    let seed = world.dir.0.join("seed");
    for (name, text) in files {
        let file = seed.join(name);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
        std::fs::write(file, text).expect("write");
    }
    let seed = seed.to_string_lossy().to_string();
    commit_in(&seed, "main moves");
    git(&[
        "-C",
        &seed,
        "push",
        "-q",
        &world.source,
        "HEAD:refs/heads/main",
    ]);
}

/// A contracted task's handoff is one its agent wrote for this delivery:
/// a `.spawn/handoff.json` its delivery's base already held (an earlier
/// turn's) is refused and a person told, never sealed, whether its return
/// is published or a crashed publication of it is settled from the agent's
/// branch (the base read from the ledger then).
#[test]
fn an_inherited_handoff_is_refused_never_sealed() {
    for lost in [false, true] {
        let world = World::new(
            if lost { "inherited_lost" } else { "inherited" },
            "Fix the parser.",
        );
        let contract = world.contract(&[dir_lease("src")], true);
        let earlier = handoff_draft(&contract, "An earlier turn.");
        main_with(&world, &[(".spawn/handoff.json", earlier.as_str())]);
        world.dispatch().expect("delivered with its context");
        let (job, epoch, _) = world.lease();
        let (base, head, bundle) = world.work_with(&[("src/fix.rs", "pub fn fixed() {}\n")]);
        let (meta, log) = meta(
            &job,
            epoch,
            Some(agent_return(&base, &head, &bundle, "done")),
        );
        world.finish(&meta, &log, &bundle);
        if lost {
            let reserved = world
                .store
                .remote_return_reserve(world.task, &job, epoch, &head, &crashed_writer())
                .expect("reserved");
            assert_eq!(reserved, Reservation::Reserved(ReturnState::Publishing));
            let work = world
                .dir
                .0
                .join(format!("node-work-{}", world.clones.get()));
            let work = work.to_string_lossy().to_string();
            let branch = format!("{head}:refs/heads/spawn/{}", world.facts().agent_id);
            git(&["-C", &work, "push", "-q", &world.source, &branch]);
            std::fs::remove_dir_all(world.result_dir(&job, meta.lease_epoch)).expect("lost");
            expire_publication(&world);
        }
        let collected = world.collect();
        let [(id, Collected::Unclaimed(why))] = collected.as_slice() else {
            panic!("unclaimed: {collected:?}");
        };
        assert_eq!(id, &job);
        assert!(why.contains("afresh"), "{why}");
        assert!(world.records("task.reported").is_empty(), "never sealed");
        assert!(world.records("alert.fired").is_empty(), "auto-bounced");
        assert_eq!(world.facts().state, "revise");
        assert_eq!(world.facts().revisions, 1);
    }
}

/// A return on its delivery's base is no handoff of this delivery, and
/// with no base known a contracted task's seal waits (an error, a later
/// pass); a task with no contract reports in prose whatever its base.
#[test]
fn a_return_on_its_base_or_with_no_base_known_is_never_sealed() {
    let world = World::new("contracted_on_base", "Fix the parser.");
    let mirror = world.mirror();
    let main = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"]);
    let report = |base: Option<&str>| {
        let deadline = Instant::now() + Duration::from_secs(30);
        crate::deliver::remote_report(
            &world.store,
            &world.root(),
            &mirror,
            world.task,
            base,
            &main,
            deadline,
        )
    };
    assert_eq!(report(None), Ok(RemoteReport::Prose), "no contract: prose");
    world.contract(&[dir_lease("src")], true);
    let on_base = report(Some(main.as_str()));
    assert!(
        matches!(&on_base, Ok(RemoteReport::Refused(RemoteRefusal::WorkInvalid { detail })) if detail.contains("its delivery's base")),
        "{on_base:?}"
    );
    let unknown = report(None);
    assert!(
        matches!(&unknown, Err(why) if why.contains("base is not known")),
        "{unknown:?}"
    );
}

/// A return that does not descend from the base it was delivered on is
/// never sealed. The controller's marker-pollution guard hands back a
/// conflicted merge's first parent as the head when its agent returned the
/// merge unchanged, and that parent's `.spawn/handoff.json` is an earlier
/// turn's however its blob differs from the merge's. The normal collection
/// and a recovery through `settle_reserved` both report through this one
/// seal, so the refusal holds whichever hands the return over.
#[test]
fn a_return_behind_its_delivery_base_is_refused_and_never_sealed() {
    let world = World::new("contracted_behind_base", "Fix the parser.");
    let contract = world.contract(&[dir_lease("src")], true);
    let mirror = world.mirror();
    // The revision tip its branch already holds, and the controller's
    // merge over it: each commits a handoff of its own, so the two blobs
    // differ and only the history tells them apart.
    let clone = world.dir.0.join("conflicted-work");
    let path = clone.to_string_lossy().to_string();
    git(&["clone", "-q", &world.source, &path]);
    git(&["-C", &path, "checkout", "-q", "-b", "conflicted"]);
    let wrote = |name: &str, text: &str| {
        let file = clone.join(name);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
        std::fs::write(file, text).expect("write");
    };
    // The one file a contracted task's agent is told to commit.
    let handoff = ".spawn/handoff.json";
    wrote("src/fix.rs", "pub fn fixed() {}\n");
    wrote(
        handoff,
        &handoff_draft(&contract, "The turn before this one."),
    );
    commit_in(&path, "the revision tip");
    let tip = git(&["-C", &path, "rev-parse", "HEAD"]);
    wrote(
        handoff,
        &handoff_draft(&contract, "The controller's own merge."),
    );
    commit_in(&path, "the conflicted merge");
    let merge = git(&["-C", &path, "rev-parse", "HEAD"]);
    git(&["-C", &path, "push", "-q", &world.source, "conflicted"]);
    let mirror_path = mirror.to_string_lossy().to_string();
    git(&[
        "--git-dir",
        &mirror_path,
        "fetch",
        "-q",
        &world.source,
        "+refs/heads/conflicted:refs/heads/conflicted",
    ]);
    let report = |base: &str, head: &str| {
        let deadline = Instant::now() + Duration::from_secs(30);
        crate::deliver::remote_report(
            &world.store,
            &world.root(),
            &mirror,
            world.task,
            Some(base),
            head,
            deadline,
        )
    };
    let behind = report(&merge, &tip);
    assert!(
        matches!(&behind, Ok(RemoteReport::Refused(RemoteRefusal::WorkInvalid { detail })) if detail.contains("does not descend")),
        "{behind:?}"
    );
    assert!(world.records("task.reported").is_empty(), "never sealed");
    // Not vacuous: the same two commits the right way round are read on.
    let ahead = report(&tip, &merge);
    assert!(
        !matches!(&ahead, Ok(RemoteReport::Refused(why)) if why.detail().contains("does not descend")),
        "{ahead:?}"
    );
}

/// A registry the returned commit holds as no file a seal can read — a
/// symlink, or one larger than a seal reads — refuses the return and
/// tells its worker. Only git itself failing is the host's own error, so
/// a commit like this is never retried forever against the same mirror.
#[test]
fn a_registry_that_is_no_readable_file_refuses_the_return() {
    for link in [true, false] {
        let world = World::new(
            if link {
                "registry_link"
            } else {
                "registry_big"
            },
            "Fix the parser.",
        );
        let contract = world.contract_naming(
            &[dir_lease("src")],
            true,
            &[],
            &[Invariant::RegistryCoversFiles {}],
        );
        let mirror = world.mirror();
        let mirror_path = mirror.to_string_lossy().to_string();
        let main = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"]);
        let clone = world.dir.0.join("registry-work");
        let path = clone.to_string_lossy().to_string();
        git(&["clone", "-q", &world.source, &path]);
        git(&["-C", &path, "checkout", "-q", "-b", "registry"]);
        let wrote = |name: &str, bytes: &[u8]| {
            let file = clone.join(name);
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
            std::fs::write(file, bytes).expect("write");
        };
        // A file it added, so the registry is read at all, and the
        // handoff it wrote for this delivery.
        wrote("src/fix.rs", b"pub fn fixed() {}\n");
        wrote(
            ".spawn/handoff.json",
            handoff_draft(&contract, "Fixed the parser.").as_bytes(),
        );
        let registry = clone.join("docs/feature-map/registry.json");
        std::fs::create_dir_all(registry.parent().expect("a parent")).expect("dirs");
        if link {
            std::os::unix::fs::symlink("../../src/fix.rs", &registry).expect("a symlink");
        } else {
            // Over `MAX_SEAL_BLOB_BYTES`, what a seal reads of any one
            // file (`deliver::seal`).
            std::fs::write(&registry, vec![b'x'; 4 * 1024 * 1024 + 1]).expect("write");
        }
        commit_in(&path, "the worker's turn");
        let head = git(&["-C", &path, "rev-parse", "HEAD"]);
        git(&["-C", &path, "push", "-q", &world.source, "registry"]);
        git(&[
            "--git-dir",
            &mirror_path,
            "fetch",
            "-q",
            &world.source,
            "+refs/heads/registry:refs/heads/registry",
        ]);
        let deadline = Instant::now() + Duration::from_mins(1);
        let report = crate::deliver::remote_report(
            &world.store,
            &world.root(),
            &mirror,
            world.task,
            Some(main.as_str()),
            &head,
            deadline,
        );
        assert!(
            matches!(&report, Ok(RemoteReport::Refused(RemoteRefusal::WorkInvalid { detail })) if detail.contains("feature registry")),
            "{link}: {report:?}"
        );
        assert!(world.records("task.reported").is_empty(), "never sealed");
    }
}

/// A context store this host could not open is the host's own failure,
/// however it failed: a contract whose protected list is read through it
/// leaves the return for a later pass — the mount gone, a dangling
/// symlink where it was, a file in its place — and is never refused for a
/// list nobody could have read. With the store open and holding no such
/// list, the worker is told; with the store back and holding it, the very
/// same return seals.
#[test]
fn a_context_store_that_cannot_be_opened_leaves_the_return_for_a_later_pass() {
    let world = World::new("store_unopenable", "Fix the parser.");
    // A list protecting `docs/`, which this return touches nothing of.
    let protects = b"docs/\n";
    let list = spawn_core::coord::Sha256::of(protects);
    let contract = world.contract_naming(
        &[dir_lease("src")],
        true,
        &[],
        &[Invariant::ProtectedPathsUntouched { list }],
    );
    let mirror = world.mirror();
    let mirror_path = mirror.to_string_lossy().to_string();
    let main = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"]);
    let clone = world.dir.0.join("protected-work");
    let path = clone.to_string_lossy().to_string();
    git(&["clone", "-q", &world.source, &path]);
    git(&["-C", &path, "checkout", "-q", "-b", "protected"]);
    let wrote = |name: &str, bytes: &[u8]| {
        let file = clone.join(name);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
        std::fs::write(file, bytes).expect("write");
    };
    wrote("src/fix.rs", b"pub fn fixed() {}\n");
    wrote(
        ".spawn/handoff.json",
        handoff_draft(&contract, "Fixed the parser.").as_bytes(),
    );
    commit_in(&path, "the worker's turn");
    let head = git(&["-C", &path, "rev-parse", "HEAD"]);
    git(&["-C", &path, "push", "-q", &world.source, "protected"]);
    git(&[
        "--git-dir",
        &mirror_path,
        "fetch",
        "-q",
        &world.source,
        "+refs/heads/protected:refs/heads/protected",
    ]);
    let report = || {
        let deadline = Instant::now() + Duration::from_mins(1);
        crate::deliver::remote_report(
            &world.store,
            &world.root(),
            &mirror,
            world.task,
            Some(main.as_str()),
            &head,
            deadline,
        )
    };
    // The store is open and holds no such list: the worker is told.
    let told = report();
    assert!(
        matches!(&told, Ok(RemoteReport::Refused(RemoteRefusal::WorkInvalid { detail })) if detail.contains("protected list")),
        "{told:?}"
    );
    // Every way the host can lose its store: none of them is an answer
    // about the return, and none refuses it.
    let dir = crate::config::D6RuntimeConfig::from_env()
        .expect("the D6 settings")
        .effective_cas_dir(&world.root());
    let nowhere = world.root().join(".d6").join("nowhere");
    std::fs::remove_dir_all(&dir).expect("the store goes");
    let gone = report();
    assert!(
        matches!(&gone, Err(why) if why.contains("context store")),
        "the mount gone: {gone:?}"
    );
    std::os::unix::fs::symlink(&nowhere, &dir).expect("a dangling symlink");
    let dangling = report();
    assert!(
        matches!(&dangling, Err(why) if why.contains("context store")),
        "a dangling symlink: {dangling:?}"
    );
    std::fs::remove_file(&dir).expect("the symlink goes");
    std::fs::write(&dir, b"not a store\n").expect("a file in its place");
    let unopened = report();
    assert!(
        matches!(&unopened, Err(why) if why.contains("context store")),
        "a file in its place: {unopened:?}"
    );
    assert!(world.records("task.reported").is_empty(), "never sealed");
    // The store back where it belongs, holding the list: the very same
    // return seals.
    std::fs::remove_file(&dir).expect("the file goes");
    assert_eq!(
        world.cas().put_bytes(protects).expect("the list is kept"),
        list
    );
    let sealed = report();
    assert!(matches!(&sealed, Ok(RemoteReport::Sealed(_))), "{sealed:?}");
}

/// A sealed handoff holding credential-shaped text is refused before
/// anything is kept: a person is told, and the context store holds none of
/// what it cites.
#[test]
fn a_handoff_with_credential_shaped_text_is_refused_and_keeps_nothing() {
    let world = World::new("contracted_credential", "Fix the parser.");
    let contract = world.contract(&[dir_lease("src")], true);
    world.dispatch().expect("delivered with its context");
    let (job, epoch, _) = world.lease();
    let leaky = handoff_draft(&contract, "Fixed it with PGPASSWORD=s3cretvalue psql.");
    let fix = "pub fn fixed_with_a_secret() {}\n";
    let (base, head, bundle) =
        world.work_with(&[("src/fix.rs", fix), (".spawn/handoff.json", leaky.as_str())]);
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let collected = world.collect();
    let [(_, Collected::Unclaimed(why))] = collected.as_slice() else {
        panic!("unclaimed: {collected:?}");
    };
    assert!(why.contains("credential-shaped"), "{why}");
    assert!(world.records("task.reported").is_empty());
    let cas = crate::deliver::context_store(&world.root()).expect("the host's store");
    let cited = spawn_core::coord::Sha256::of(fix.as_bytes());
    assert_eq!(
        cas.get(&cited).expect("read"),
        None,
        "nothing it cites kept"
    );
}

/// Phase 2A: a recovery is the same delivery, so the collection reads the
/// task's remote job as the END of its recovery chain. A contracted task
/// delivered as J0 is checkpointed and recovered onto its node as J1 while
/// J0 still holds the lease; J0's own work reaches the gateway's spool all
/// the same, and the ledger's fence refuses the late result. Its ledger
/// row is then put by hand into the one shape that leaves both returns
/// for a single pass to judge, so nothing but the chain tells them apart:
/// J1's sealed return reports the task, and J0's is judged valid and
/// claimed by nothing. Read from the delivery record alone the pass would
/// seal the predecessor's work and leave the running job's return
/// unclaimed forever.
#[test]
fn a_recovered_contracted_delivery_is_reported_from_its_successors_return() {
    let world = World::new("recovered_report", "Fix the parser.");
    let contract = world.contract(&[dir_lease("src")], true);
    world.dispatch().expect("delivered with its context");
    let (j0, epoch, _) = world.lease();
    world.checkpointed(&j0, epoch, "recovered");
    // Recovered onto the same node (so no origin is excluded) while J0 is
    // still leased: the successor is the one job this delivery is now.
    let j1 = "agent-recovered-0001";
    let recovered = world
        .store
        .remote_job_recover(&j0, j1, Some(world.node.as_str()), &json!({}))
        .expect("the recovery answers");
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(
        world.facts().remote_job.as_deref(),
        Some(j1),
        "the delivery is its successor's"
    );
    // J0's own work reaches the spool all the same — the node was lost,
    // not what it had written — and the ledger's fence refuses it.
    let half = handoff_draft(&contract, "Half the parser.");
    let (base, half_head, half_bundle) = world.work_with(&[
        ("src/fix.rs", "pub fn half() {}\n"),
        (".spawn/handoff.json", half.as_str()),
    ]);
    let (half_meta, half_log) = meta(
        &j0,
        epoch,
        Some(agent_return(&base, &half_head, &half_bundle, "half")),
    );
    let late = world.stage(&half_meta, &half_log, &half_bundle);
    let fenced = world
        .store
        .node_gw_result(&world.node, &j0, epoch, &late, |_| true)
        .expect("the gateway answers");
    assert!(!fenced.answer, "a fenced job's result is not taken");
    // The predecessor's row is then put by hand into the one shape that
    // makes the collection judge both returns in a single pass: its
    // result stored and completed at the epoch it ran on, in every column
    // a completed job is read from (`decode_completed_progress`: what it
    // finished with and what it wrote, and no lease timer still running).
    // Nothing but the chain can tell the two apart from here.
    world
        .admin()
        .execute(
            "update spawn_remote_jobs
                set state = 'completed',
                    finished_at_ms = coalesce(finished_at_ms, spawn_now_ms()),
                    exit_code = ($3::jsonb ->> 'exit_code')::integer,
                    lease_epoch = $2::bigint,
                    node_id = $4,
                    result = $3::jsonb || jsonb_build_object('lease_epoch', $2::bigint),
                    result_sha256 = $3::jsonb ->> 'result_sha256',
                    log_sha256 = $3::jsonb ->> 'log_sha256',
                    log_bytes = ($3::jsonb ->> 'log_bytes')::bigint,
                    lease_expires_ms = null,
                    grace_until_ms = null
              where job_id = $1",
            &[&j0, &epoch, &late, &world.node],
        )
        .expect("the late return in the ledger");
    // The successor's own turn, leased, worked and completed as any is.
    let (leased, next_epoch, _) = world.lease();
    assert_eq!(leased, j1, "the node takes the successor");
    let draft = handoff_draft(&contract, "Fixed the parser.");
    let (_, head, bundle) = world.work_with(&[
        ("src/fix.rs", "pub fn fixed() {}\n"),
        (".spawn/handoff.json", draft.as_str()),
    ]);
    let (done_meta, done_log) = meta(
        j1,
        next_epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&done_meta, &done_log, &bundle);
    // One pass collects both returns.
    let collected = world.collect();
    assert_eq!(collected.len(), 2, "{collected:?}");
    let outcome = |job: &str| -> Collected {
        let found = collected.iter().find(|(id, _)| id.as_str() == job);
        let Some((_, came)) = found else {
            panic!("{job} collected: {collected:?}");
        };
        came.clone()
    };
    let left = outcome(&j0);
    assert!(
        matches!(&left, Collected::Unclaimed(why) if why.contains("no longer waits")),
        "the predecessor's return is claimed by nothing: {left:?}"
    );
    let done = outcome(j1);
    let Collected::Reported { task, head: sealed } = &done else {
        panic!("the successor's return reports the task: {done:?}");
    };
    assert_eq!(*task, world.task);
    assert_ne!(sealed, &half_head, "never the predecessor's own work");
    assert_eq!(world.facts().state, "reported");
    let reports = world.records("task.reported");
    let [record] = reports.as_slice() else {
        panic!("one report: {reports:?}");
    };
    assert_eq!(record["commit"], sealed.as_str(), "{record}");
    assert_eq!(record["report"], "Fixed the parser.", "{record}");
}

/// The world's task contracted on `src/`, delivered with its context pack,
/// and its node's work (the fix and a handoff) collected and sealed: its
/// contract.
fn sealed_round(world: &World) -> spawn_postgres::HeldContract {
    let contract = world.contract(&[dir_lease("src")], true);
    world.dispatch().expect("delivered with its context");
    let (job, epoch, _) = world.lease();
    let draft = handoff_draft(&contract, "Fixed the parser.");
    let (base, head, bundle) = world.work_with(&[
        ("src/fix.rs", "pub fn fixed() {}\n"),
        (".spawn/handoff.json", draft.as_str()),
    ]);
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let collected = world.collect();
    assert!(
        matches!(collected.as_slice(), [(_, Collected::Reported { .. })]),
        "{collected:?}"
    );
    contract
}

/// The roles of `job`'s artifacts and the archive of its context pack,
/// read from the gateway's artifacts as published.
fn packed(world: &World, job: &spawn_postgres::RemoteJob) -> (Vec<String>, Vec<u8>) {
    let artifacts = job.spec["artifact_urls"].as_array().expect("its artifacts");
    let roles = artifacts
        .iter()
        .map(|artifact| artifact["role"].as_str().expect("a role").to_string())
        .collect();
    let digest = job.spec["inputs"]["context_digest"]
        .as_str()
        .expect("its context digest");
    let hex = digest.strip_prefix("sha256:").expect("a sha256");
    let archive = std::fs::read(world.artifacts().join("sha256").join(&hex[..2]).join(hex))
        .expect("the archive published");
    (roles, archive)
}

/// Phase 2A: a contracted task sent back from a node's work is
/// re-dispatched automatically as it is delivered by hand: the waiting
/// revision it is read as goes through `dispatch_revision` with its
/// baseline and its context pack (`context_digest`, the handoff footer),
/// fenced on the contract it packed. A revision read stale (another round,
/// another mission) or a task no longer sent back is refused with nothing
/// published, queued or recorded.
#[test]
fn a_contracted_revision_is_redispatched_with_its_context_pack() {
    let world = World::new("contracted_redispatch", "Fix the parser.");
    let contract = sealed_round(&world);
    world
        .store
        .task_review(world.task, false, "the parser still fails on tabs", None)
        .expect("sent back");
    let waiting = world.store.remote_agent_revisions_waiting().expect("read");
    let [row] = waiting.as_slice() else {
        panic!("one revision waiting: {waiting:?}");
    };
    assert_eq!(row.task_id, world.task, "a contracted revision waits too");
    let read = Revision {
        mission: row.mission_id,
        revisions: row.revisions,
    };
    let redispatch = |revision: Revision| {
        dispatch_revision(
            &world.store,
            &world.root(),
            &world.remote(),
            &world.lookup(),
            revision,
        )
    };
    let stale = [
        Revision {
            revisions: read.revisions + 1,
            ..read
        },
        Revision {
            mission: read.mission + 1,
            ..read
        },
    ];
    for revision in stale {
        let refused = redispatch(revision).expect_err("a stale read");
        assert!(
            refused.contains("refusing stale") || refused.contains("submitted mission"),
            "{refused}"
        );
    }
    assert!(world.queued_agents().is_empty(), "nothing queued");
    assert_eq!(world.records("task.delivered").len(), 1, "nothing recorded");
    let said = redispatch(read).expect("re-dispatched with its context");
    let queued = world.queued_agents();
    let [job] = queued.as_slice() else {
        panic!("one job queued: {queued:?}");
    };
    assert_eq!(said["remote_job"], job.job_id.as_str());
    assert_eq!(said["context_digest"], job.spec["inputs"]["context_digest"]);
    let (roles, archive) = packed(&world, job);
    assert_eq!(roles, ["baseline_bundle", "context_pack"]);
    let members = crate::deliver::unpack(&archive).expect("a plain ustar");
    assert_eq!(
        members["contract.json"],
        contract.contract.encode().expect("canonical")
    );
    let prompt = job.spec["inputs"]["initial_prompt"]
        .as_str()
        .expect("a prompt");
    assert!(
        prompt.contains("was sent back by the supervisor"),
        "{prompt}"
    );
    assert!(prompt.ends_with(HANDOFF_FOOTER), "{prompt}");
    assert_eq!(world.facts().state, "delivered");
    assert_eq!(world.records("task.delivered").len(), 2);
    let moved = redispatch(read).expect_err("delivered now");
    assert!(moved.contains("only a sent-back task"), "{moved}");
}

/// A decision its bundle names, evicted from the context store since the
/// contract was written, is written again from the control log and pinned
/// under the task: the pack is assembled all the same, here and for a
/// node, and a store to read it from is what makes the difference. It is
/// read back before it is written back, so a pack the cap refuses leaves
/// the store exactly as it was.
#[test]
fn a_decision_evicted_since_the_contract_is_restored_from_the_log() {
    let world = World::new("decision_restored", "Fix the parser.");
    let decision = world.decide("Seal every remote handoff.");
    let contract = world.contract_naming(
        &[dir_lease("src")],
        true,
        &[decision],
        &[Invariant::LeasesRespected {}],
    );
    let entry = format!("records/{}.json", {
        let text = decision.to_string();
        text.strip_prefix("sha256:").expect("a sha256").to_string()
    });
    // Evicted: the context namespace no longer records a use of it, so
    // the store answers for it with nothing.
    let cas_dir = crate::config::D6RuntimeConfig::from_env()
        .expect("the D6 settings")
        .effective_cas_dir(&world.root());
    let raw = spawn_cas::Store::open(&cas_dir).expect("the same store");
    let held = spawn_cas::Digest::parse(&decision.to_string()).expect("a digest");
    let use_record = raw.access_path(spawn_cas::NS_CONTEXT, &held);
    std::fs::remove_file(&use_record).expect("evicted");
    let cas = world.cas();
    assert_eq!(
        cas.get(&decision).expect("read"),
        None,
        "gone from the store"
    );
    // Without a store to read the log, the pack is refused as any record
    // missing is.
    let refused = crate::deliver::ContextPack::contracted(world.task, &contract, &cas, None)
        .expect_err("no store to restore it from");
    assert!(refused.contains("does not hold"), "{refused}");
    // With one, it is read back from the log and nothing is written for
    // it yet: a pack with no room for the whole of it is refused with the
    // store and its pins exactly as they were.
    let pins = cas.pinned(world.task).expect("its pin");
    let read_back = crate::deliver::ContextPack::contracted_within(
        world.task,
        &contract,
        &cas,
        Some(&world.store),
        usize::MAX,
    )
    .expect("read back");
    assert_eq!(
        cas.get(&decision).expect("read"),
        None,
        "read back from the log, and nothing of it written"
    );
    let exact = read_back.within(usize::MAX).expect("counted");
    let over = crate::deliver::ContextPack::contracted_within(
        world.task,
        &contract,
        &cas,
        Some(&world.store),
        exact - 1,
    )
    .expect_err("one byte over");
    assert!(over.contains("over the"), "{over}");
    assert_eq!(
        cas.get(&decision).expect("read"),
        None,
        "nothing written for a pack refused"
    );
    assert_eq!(
        cas.pinned(world.task).expect("its pin"),
        pins,
        "and nothing pinned for one"
    );
    // With room for it, it is written again, pinned under the task, and in
    // the pack the worker reads here.
    let pack =
        crate::deliver::ContextPack::contracted(world.task, &contract, &cas, Some(&world.store))
            .expect("restored");
    let bytes = cas.get(&decision).expect("read").expect("kept again");
    assert_eq!(pack.entries()[&entry], bytes);
    assert!(
        cas.pinned(world.task).expect("its pin").contains(&held),
        "pinned under the task"
    );
    // And the same pack goes to a node: its archive carries the decision.
    std::fs::remove_file(&use_record).expect("evicted again");
    let said = world.dispatch().expect("delivered with its context");
    let job = world.job(said["remote_job"].as_str().expect("a job"));
    let (_, archive) = packed(&world, &job);
    let members = crate::deliver::unpack(&archive).expect("a plain ustar");
    assert_eq!(members[&entry], bytes);
}

/// A resident's next task, with no contract, goes to a node with its
/// memory: the handoffs sealed for its earlier tasks, as `memory.json` and
/// their records, its prompt a prose report's with the memory's note.
#[test]
fn a_residents_next_task_goes_with_its_memory_of_sealed_handoffs() {
    let world = World::of_kind("resident_memory", "Fix the parser.", "resident");
    sealed_round(&world);
    let records = world.records("task.reported");
    let sealed = records.last().expect("the sealed report")["handoff_digest"]
        .as_str()
        .expect("its handoff's digest")
        .strip_prefix("sha256:")
        .expect("a sha256")
        .to_string();
    let mission = world.facts().mission_id;
    let next = world
        .store
        .task_assign(mission, "resident", "w", "Then the lexer.", "default")
        .expect("its next task");
    let remote = Remote {
        task: next,
        ..world.remote()
    };
    let said = dispatch(
        &world.store,
        &world.root(),
        &remote,
        &world.lookup(),
        DispatchMode::Manual,
    )
    .expect("delivered with its memory");
    let job = world.job(said["remote_job"].as_str().expect("a job"));
    let (roles, archive) = packed(&world, &job);
    assert_eq!(roles, ["baseline_bundle", "context_pack"]);
    let members = crate::deliver::unpack(&archive).expect("a plain ustar");
    assert!(members.contains_key("memory.json"), "{:?}", members.keys());
    assert!(!members.contains_key("contract.json"), "no contract");
    let record = format!("records/{sealed}.json");
    assert!(
        members.contains_key(&record),
        "{record}: {:?}",
        members.keys()
    );
    let prompt = job.spec["inputs"]["initial_prompt"]
        .as_str()
        .expect("a prompt");
    assert!(prompt.starts_with("Then the lexer."), "{prompt}");
    assert!(prompt.ends_with(MEMORY_NOTE), "{prompt}");
}

/// The prompt names the context by what its job carries, within the same
/// bound: none, a resident's memory (prose still), or a contract (the
/// handoff); and a job's `context_pack` is named as its `context_digest`.
#[test]
fn the_prompt_and_the_job_name_the_context_by_what_it_carries() {
    assert_eq!(Footer::of(None), Footer::Report);
    assert_eq!(prompt_with("Fix it.", Footer::Report), prompt("Fix it."));
    let memory = prompt_with("Fix it.", Footer::Memory).expect("a prompt");
    assert!(memory.contains(PROMPT_FOOTER) && memory.ends_with(MEMORY_NOTE));
    let handoff = prompt_with("Fix it.", Footer::Handoff).expect("a prompt");
    assert!(handoff.ends_with(HANDOFF_FOOTER) && !handoff.contains(PROMPT_FOOTER));
    let room = MAX_PROMPT_BYTES - HANDOFF_FOOTER.len() - 2;
    assert_eq!(
        prompt_with(&"b".repeat(room), Footer::Handoff)
            .expect("at the bound")
            .len(),
        MAX_PROMPT_BYTES
    );
    assert!(prompt_with(&"b".repeat(room + 1), Footer::Handoff).is_err());
    let pack_digest = format!("sha256:{}", "c".repeat(64));
    let pack = ArtifactUrl {
        role: ArtifactRole::ContextPack,
        url: format!("/node/v1/artifacts/{pack_digest}"),
        digest: pack_digest.clone(),
        size: 2048,
    };
    let artifacts = [baseline(), pack];
    let remote = remote(None, None);
    let job = |artifacts: &[ArtifactUrl]| {
        job_spec(&Job {
            id: JOB,
            task: 7,
            mission: 3,
            repo: "spawn",
            base: BASE,
            prompt: "Fix it.",
            remote: &remote,
            artifacts,
            required_labels: &[],
            native_resume: None,
        })
    };
    let spec = job(&artifacts);
    assert_eq!(spec.spec["inputs"]["context_digest"], pack_digest.as_str());
    check_inputs(&spec).expect("inputs a node takes");
    grant_of(&spec).validate().expect("a grant a node takes");
    let bare = job(&artifacts[..1]);
    assert!(bare.spec["inputs"].get("context_digest").is_none());
    grant_of(&bare).validate().expect("as before");
}

/// One delivery wins, under the mission's lock: a local delivery's command
/// in flight refuses a delivery to a node (nothing queued), and a task
/// delivered to a node takes no local delivery's command. A local command
/// cancelled no longer holds the task.
#[test]
fn a_local_and_a_remote_delivery_never_both_take_a_task() {
    let local_first = World::new("local_first", "Fix the parser.");
    assert!(
        local_first.submit_local().is_some(),
        "the local delivery sent"
    );
    let refused = local_first
        .dispatch()
        .expect_err("a local delivery is under way");
    assert!(refused.contains("under way"), "{refused}");
    assert!(local_first.queued_agents().is_empty(), "nothing queued");
    assert_eq!(local_first.facts().remote_job, None);
    local_first
        .admin()
        .execute(
            "update spawn_commands set state = 'cancelled' where idempotency_key like $1",
            &[&format!("deliver-{}-%", local_first.task)],
        )
        .expect("cancelled");
    let said = local_first
        .dispatch()
        .expect("delivered once the local one is cancelled");
    assert_eq!(said["delivered"], true);

    let remote_first = World::new("remote_first", "Fix the parser.");
    remote_first.dispatch().expect("delivered to a node");
    assert_eq!(remote_first.submit_local(), None, "no local delivery sent");
    assert!(remote_first.local_deliveries().is_empty(), "no command");
    assert_eq!(remote_first.queued_agents().len(), 1);
}

/// A returned head that is no commit (an annotated tag at the work) or is
/// not work on the job's base (an unrelated history) is the node's fault:
/// struck, the job queued again, nothing pushed, recorded or reported.
#[test]
fn a_head_that_is_no_commit_or_not_on_its_base_is_the_nodes_fault() {
    for (case, evidence) in [
        ("not_a_commit", "not_a_commit"),
        ("unrelated", "unrelated_head"),
    ] {
        let world = World::new(case, "Fix the parser.");
        let (job, epoch, (base, _, _)) = world.delivered_and_worked();
        let clone = world.dir.0.join("node-work-1");
        let path = clone.to_string_lossy().to_string();
        let file = clone.join("odd.bundle").to_string_lossy().to_string();
        let head = if case == "not_a_commit" {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
            let tag = ["tag", "-a", "-m", "a tag", "t", "work"];
            git(&[["-C", path.as_str()].as_slice(), &identity, &tag].concat());
            git(&[
                "-C",
                &path,
                "bundle",
                "create",
                &file,
                "refs/tags/t",
                &format!("^{base}"),
            ]);
            git(&["-C", &path, "rev-parse", "refs/tags/t"])
        } else {
            git(&["-C", &path, "checkout", "-q", "--orphan", "lone"]);
            std::fs::write(clone.join("lone.txt"), "lone\n").expect("write");
            commit_in(&path, "lone");
            git(&["-C", &path, "bundle", "create", &file, "lone"]);
            git(&["-C", &path, "rev-parse", "lone"])
        };
        let bundle = std::fs::read(&file).expect("the bundle");
        let returned = agent_return(&base, &head, &bundle, "done");
        let (meta, log) = meta(&job, epoch, Some(returned));
        world.finish(&meta, &log, &bundle);
        let collected = world.collect();
        let [(_, Collected::Faulted { failure, next })] = collected.as_slice() else {
            panic!("{case}: {collected:?}");
        };
        assert_eq!(failure.evidence, evidence, "{case}: {}", failure.reason);
        assert_eq!(
            (failure.strike, *next),
            (true, Some(FaultNext::Queued)),
            "{case}"
        );
        assert_eq!(world.agent_branch(), None, "{case}: nothing pushed");
        assert_eq!(
            world.mirror_ref(&format!("{RETURNS_REF}/{job}")),
            None,
            "{case}"
        );
        assert!(world.checkpoints().is_empty(), "{case}");
        assert!(world.records("task.reported").is_empty(), "{case}");
        assert_eq!(world.facts().state, "delivered", "{case}");
        assert_eq!(world.job(&job).state(), RemoteJobState::Queued, "{case}");
    }
}

/// A push the source refuses is no refusal when the agent's branch holds
/// the returned head already (a pass that pushed it and stopped before its
/// judgement): the work is reported, never dead-lettered. A judged result
/// left in the spool is swept on the next pass.
#[test]
fn a_head_the_agents_branch_holds_already_is_reported_and_its_result_swept() {
    let world = World::new("pushed_before", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    // The head on the agent's branch, and a commit past it.
    let clone = world.dir.0.join("node-work-1");
    let path = clone.to_string_lossy().to_string();
    std::fs::write(clone.join("more.txt"), "more\n").expect("write");
    commit_in(&path, "more");
    let refspec = format!("HEAD:refs/heads/spawn/{}", world.facts().agent_id);
    git(&["-C", &path, "push", "-q", &world.source, &refspec]);
    let past = git(&["-C", &path, "rev-parse", "HEAD"]);
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let reported = Collected::Reported {
        task: world.task,
        head: head.clone(),
    };
    assert_eq!(world.collect(), [(job.clone(), reported)]);
    assert_eq!(
        world.agent_branch().as_deref(),
        Some(past.as_str()),
        "never forced"
    );
    assert_eq!(world.mirror_ref(&format!("{RETURNS_REF}/{job}.tip")), None);
    assert!(world.dead_alerts(&job).is_empty());
    assert_eq!(world.checkpoints().len(), 1);
    // A pass that judged it and stopped before the removal left it.
    let epoch = u64::try_from(epoch).expect("an epoch");
    let left = world.result_dir(&job, epoch);
    std::fs::create_dir_all(&left).expect("left behind");
    std::fs::write(left.join("log"), b"left\n").expect("write");
    assert_eq!(world.collect(), []);
    assert!(!left.exists(), "swept");
}

/// The task's report is fenced to the job it is delivered as: a report of
/// another job (one the task no longer waits for) is refused and moves
/// nothing.
#[test]
fn a_report_of_a_job_the_task_is_not_delivered_as_is_refused() {
    let world = World::new("fenced_report", "Fix the parser.");
    let said = world.dispatch().expect("delivered");
    let job = said["remote_job"].as_str().expect("a job");
    let main = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"]);
    let other = "agent-000000000000-zzzzzzzz";
    let taken = world
        .store
        .task_reported_remote(world.task, other, "r", &main);
    assert!(!taken.expect("the ledger"), "another job's report");
    assert_eq!(world.facts().state, "delivered");
    assert!(world.records("task.reported").is_empty());
    let taken = world
        .store
        .task_reported_remote(world.task, job, "r", &main);
    assert!(taken.expect("the ledger"), "its own job's report");
    assert_eq!(world.facts().state, "reported");
}

/// A task delivered to a node takes no report from this host: a prose
/// report (with a commit or without) is refused and moves nothing, and the
/// collection's report of its own job still closes it.
#[test]
fn a_local_report_never_closes_a_task_delivered_to_a_node() {
    let world = World::new("local_report", "Fix the parser.");
    let said = world.dispatch().expect("delivered");
    let job = said["remote_job"].as_str().expect("a job");
    let main = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"]);
    let local = world.store.task_reported(world.task, "done here");
    assert!(!local.expect("the ledger"), "a report without a commit");
    let local = world
        .store
        .task_reported_with(world.task, "done here", Some(main.as_str()));
    assert!(!local.expect("the ledger"), "a report with a commit");
    assert_eq!(world.facts().state, "delivered");
    assert!(world.records("task.reported").is_empty());
    let remote = world
        .store
        .task_reported_remote(world.task, job, "r", &main);
    assert!(remote.expect("the ledger"), "its job's report");
    assert_eq!(world.facts().state, "reported");
}

/// A local delivery that failed saying it may have typed the brief all
/// the same still holds the task: no delivery to a node is queued. Only
/// a failure that typed nothing lets the task go to a node.
#[test]
fn a_local_delivery_that_may_have_typed_still_holds_the_task() {
    let world = World::new("may_have_typed", "Fix the parser.");
    assert!(world.submit_local().is_some(), "the local delivery sent");
    let failed = |error: &str| {
        world
            .admin()
            .execute(
                "update spawn_commands set state = 'failed', succeeded = false, error = $2
                  where idempotency_key like $1",
                &[&format!("deliver-{}-%", world.task), &error],
            )
            .expect("failed");
    };
    let typed = format!("the delivery {}", spawn_core::bridge::MAY_HAVE_TYPED);
    failed(&typed);
    let refused = world.dispatch().expect_err("it may have typed");
    assert!(refused.contains("under way"), "{refused}");
    assert!(world.queued_agents().is_empty(), "nothing queued");
    failed("the pane was not ready: nothing typed");
    world.dispatch().expect("delivered once nothing was typed");
}

/// A delivery planned before the task moved on is never sent: one keyed
/// for another revision, or to a worker the task no longer has, submits
/// nothing; its own key to its own worker does.
#[test]
fn a_stale_or_misdirected_local_delivery_is_never_sent() {
    let world = World::new("stale_delivery", "Fix the parser.");
    let facts = world.facts();
    let (agent, session) = (facts.agent_id.as_str(), facts.session_id.as_str());
    let revision = world.revisions();
    let task = world.task;
    let stale = format!("deliver-{task}-{}", revision + 1);
    assert_eq!(
        world.submit_delivery(&stale, agent, session),
        None,
        "another revision"
    );
    let own = format!("deliver-{task}-{revision}");
    let other = "agent_worker_other_1";
    assert_eq!(
        world.submit_delivery(&own, other, session),
        None,
        "another worker"
    );
    let elsewhere = "session_worker_other_1";
    assert_eq!(
        world.submit_delivery(&own, agent, elsewhere),
        None,
        "another session"
    );
    let foreign = format!("deliver-{}-{revision}", task + 1);
    assert_eq!(
        world.submit_delivery(&foreign, agent, session),
        None,
        "another task"
    );
    assert!(world.local_deliveries().is_empty(), "no command");
    let retry = format!("{own}-retry-1");
    assert!(
        world.submit_delivery(&retry, agent, session).is_some(),
        "a retry"
    );
    assert_eq!(world.local_deliveries().len(), 1);
}

/// An attended job runs on its operator's node alone: a run that ends the
/// node's way with a real host fault and would queue the job again leaves it
/// nowhere to go (the attended node is excluded), so it is dead-lettered at
/// once, with its alert. A *graceful drain* is different (see
/// `an_attended_graceful_drain_is_refunded_and_requeued`): the node is
/// planned maintenance and returns.
#[test]
fn an_attended_job_that_would_be_queued_again_is_dead_lettered() {
    let world = World::new("attended_fault", "Fix the parser.");
    let attended = Remote {
        attended_on: Some("n252".to_string()),
        ..world.remote()
    };
    dispatch(
        &world.store,
        &world.root(),
        &attended,
        &world.lookup(),
        DispatchMode::Manual,
    )
    .expect("delivered");
    let (job, epoch, _) = world.lease();
    let (mut meta, log) = meta(&job, epoch, None);
    // A non-drain node failure: the collector records a wrapper fault that the
    // ledger judges with the attended/pinned dead-letter shortcut.
    change("host_crash", &mut meta, &mut Vec::new());
    world.finish(&meta, &log, &[]);
    let collected = world.collect();
    let [(_, Collected::Faulted { failure, next })] = collected.as_slice() else {
        panic!("{collected:?}");
    };
    assert_eq!(failure.evidence, "wrapper_error");
    assert_eq!((failure.strike, *next), (true, Some(FaultNext::DeadLetter)));
    assert_eq!(world.job(&job).state(), RemoteJobState::DeadLetter);
    assert_eq!(world.dead_alerts(&job).len(), 1);
    assert_eq!(world.facts().state, "delivered");
}

/// RC1 for an attended job: a graceful `agent_drained` end refunds the claim
/// attempt and requeues the job WITHOUT excluding the operator's node, so
/// when the drained node returns it takes the job again instead of the task
/// being permanently dead-lettered (production task #8 class of outage).
#[test]
fn an_attended_graceful_drain_is_refunded_and_requeued() {
    let world = World::new("attended_drain", "Fix the parser.");
    let attended = Remote {
        attended_on: Some("n252".to_string()),
        ..world.remote()
    };
    dispatch(
        &world.store,
        &world.root(),
        &attended,
        &world.lookup(),
        DispatchMode::Manual,
    )
    .expect("delivered");
    let (job, epoch, _) = world.lease();
    let (mut meta, log) = meta(&job, epoch, None);
    change(AGENT_DRAINED, &mut meta, &mut Vec::new());
    world.finish(&meta, &log, &[]);
    let collected = world.collect();
    let [(_, Collected::Faulted { failure, next })] = collected.as_slice() else {
        panic!("{collected:?}");
    };
    assert_eq!(failure.evidence, AGENT_DRAINED);
    assert_eq!((failure.strike, *next), (false, Some(FaultNext::Queued)));
    let row = world.job(&job);
    assert_eq!(row.state(), RemoteJobState::Queued);
    assert!(
        !row.excluded_nodes.contains(&world.node),
        "a graceful drain never excludes the attended node: {:?}",
        row.excluded_nodes
    );
    // The refund gave the claim's attempt back; the job is grantable again.
    assert_eq!(row.attempts, 0, "the drain refunded the claim attempt");
    let (released, next_epoch, _) = world.lease();
    assert_eq!(released, job, "the same node takes the requeued job again");
    assert_eq!(
        next_epoch,
        epoch + 2,
        "the fault bumped the lease epoch once"
    );
}

/// A completed job whose stored result is gone (the gateway stores it
/// before the ledger completes the job, so it was lost) is the node's
/// fault at once, never waited for on every pass.
#[test]
fn a_completed_job_whose_result_is_gone_is_the_nodes_fault() {
    let world = World::new("result_gone", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let stored = world.result_dir(&job, meta.lease_epoch);
    std::fs::remove_dir_all(&stored).expect("lost");
    let collected = world.collect();
    let [(_, Collected::Faulted { failure, next })] = collected.as_slice() else {
        panic!("{collected:?}");
    };
    assert_eq!(failure.evidence, "unreadable_result");
    assert_eq!((failure.strike, *next), (true, Some(FaultNext::Queued)));
    assert_eq!(world.job(&job).state(), RemoteJobState::Queued);
    assert_eq!(world.collect(), [], "judged once");
}

/// A collector that reserved a publication and stopped: another process
/// than this one ([`return_writer`]), held the ledger's least.
fn crashed_writer() -> ReturnWriter {
    ReturnWriter {
        writer: "spawn-integrate pid 1".to_string(),
        fence: "fence-of-a-crashed-collector".to_string(),
        hold: Duration::from_secs(90),
    }
}

/// The world's task's publication hold run past its deadline.
fn expire_publication(world: &World) {
    world
        .admin()
        .execute(
            "update spawn_remote_return_locks set deadline_ms = spawn_now_ms() - 1
              where task_id = $1",
            &[&world.task],
        )
        .expect("expired");
}

/// The world's task's publication reservations.
fn reservations(world: &World) -> i64 {
    world
        .admin()
        .query_one("select count(*) from spawn_remote_return_locks", &[])
        .expect("the reservations")
        .get(0)
}

/// A completed job whose result went missing after a crashed pass pushed
/// its head is settled by the branch before it is judged: while the crashed
/// collector's hold is live it waits; past it, the branch holding the head
/// records the return (its report lost with the result) and the run is
/// judged valid, never the node's fault. A branch without the head
/// releases the reservation, and the run is the node's fault as before.
#[test]
fn a_missing_result_whose_push_landed_is_recorded_not_faulted() {
    for landed in [true, false] {
        let world = World::new(
            if landed {
                "lost_landed"
            } else {
                "lost_unlanded"
            },
            "Fix the parser.",
        );
        let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
        let (meta, log) = meta(
            &job,
            epoch,
            Some(agent_return(&base, &head, &bundle, "done")),
        );
        world.finish(&meta, &log, &bundle);
        assert_eq!(
            world
                .store
                .remote_return_reserve(world.task, &job, epoch, &head, &crashed_writer())
                .expect("reserved"),
            Reservation::Reserved(ReturnState::Publishing)
        );
        if landed {
            let work = world
                .dir
                .0
                .join(format!("node-work-{}", world.clones.get()));
            let work = work.to_string_lossy().to_string();
            let branch = format!("{head}:refs/heads/spawn/{}", world.facts().agent_id);
            git(&["-C", &work, "push", "-q", &world.source, &branch]);
        }
        std::fs::remove_dir_all(world.result_dir(&job, meta.lease_epoch)).expect("lost");
        let collected = world.collect();
        let [(_, Collected::Later(why))] = collected.as_slice() else {
            panic!("{collected:?}");
        };
        assert!(why.contains("another collector"), "{why}");
        assert_eq!(
            world.job(&job).state(),
            RemoteJobState::Completed,
            "not judged"
        );
        expire_publication(&world);
        let collected = world.collect();
        if landed {
            assert_eq!(
                collected,
                [(
                    job.clone(),
                    Collected::Reported {
                        task: world.task,
                        head: head.clone()
                    }
                )]
            );
            assert_eq!(world.records("task.reported").len(), 1);
            assert_eq!(world.checkpoints().len(), 1);
        } else {
            let [(_, Collected::Faulted { failure, .. })] = collected.as_slice() else {
                panic!("{collected:?}");
            };
            assert_eq!(failure.evidence, "unreadable_result");
            assert!(world.records("task.reported").is_empty());
        }
        assert_eq!(reservations(&world), 0, "settled");
    }
}

/// A reservation left for a task that moved on meanwhile (a refold, a
/// writer that never asked) holds the job's judgement off while its
/// collector's hold is live; past it, the reservation is dropped and the
/// run judged valid with nothing reported.
#[test]
fn a_reservation_of_a_task_moved_on_is_dropped_once_its_hold_ends() {
    let world = World::new("moved_on_reserved", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    assert_eq!(
        world
            .store
            .remote_return_reserve(world.task, &job, epoch, &head, &crashed_writer())
            .expect("reserved"),
        Reservation::Reserved(ReturnState::Publishing)
    );
    world
        .admin()
        .execute(
            "update mission_tasks set state = 'cancelled' where id = $1",
            &[&world.task],
        )
        .expect("moved on");
    let collected = world.collect();
    let [(_, Collected::Later(why))] = collected.as_slice() else {
        panic!("{collected:?}");
    };
    assert!(why.contains("another collector"), "{why}");
    assert_eq!(reservations(&world), 1, "kept while held");
    expire_publication(&world);
    let collected = world.collect();
    let [(_, Collected::Unclaimed(why))] = collected.as_slice() else {
        panic!("{collected:?}");
    };
    assert!(why.contains("no longer waits"), "{why}");
    assert_eq!(reservations(&world), 0, "dropped");
    assert!(world.records("task.reported").is_empty());
}

/// A publication marked uncertain (a push of its head to a source
/// elsewhere was started, `spawn_task_remote_return_uncertain`) whose
/// result went missing is never released on a branch read without the
/// head: past the crashed collector's hold, with no head in the mirror to
/// push again, every pass leaves it reserved and the job unjudged. Once the
/// mirror holds the head, a pass pushes it again: it lands, and the return
/// is recorded and the run judged valid.
#[test]
fn an_uncertain_push_stays_reserved_though_its_result_is_lost() {
    let world = World::new("uncertain_lost", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let crashed = crashed_writer();
    assert_eq!(
        world
            .store
            .remote_return_reserve(world.task, &job, epoch, &head, &crashed)
            .expect("reserved"),
        Reservation::Reserved(ReturnState::Publishing)
    );
    assert!(
        world
            .store
            .remote_return_uncertain(world.task, &job, epoch, &crashed)
            .expect("marked")
    );
    std::fs::remove_dir_all(world.result_dir(&job, meta.lease_epoch)).expect("lost");
    expire_publication(&world);
    for pass in 0..2 {
        let collected = world.collect();
        let [(_, Collected::Later(why))] = collected.as_slice() else {
            panic!("pass {pass}: {collected:?}");
        };
        assert!(why.contains("uncertain push"), "pass {pass}: {why}");
        assert_eq!(reservations(&world), 1, "pass {pass}: kept");
        assert_eq!(
            world.job(&job).state(),
            RemoteJobState::Completed,
            "unjudged"
        );
        assert_ne!(
            world.agent_branch().as_deref(),
            Some(head.as_str()),
            "nothing pushed"
        );
    }
    let work = world
        .dir
        .0
        .join(format!("node-work-{}", world.clones.get()));
    let work = work.to_string_lossy().to_string();
    let mirror = world.mirror().to_string_lossy().to_string();
    git(&[
        "-C",
        &work,
        "push",
        "-q",
        &mirror,
        &format!("{head}:refs/heads/held-for-test"),
    ]);
    let collected = world.collect();
    assert_eq!(
        collected,
        [(
            job.clone(),
            Collected::Reported {
                task: world.task,
                head: head.clone()
            }
        )]
    );
    assert_eq!(world.agent_branch().as_deref(), Some(head.as_str()));
    assert_eq!(reservations(&world), 0, "settled");
}

/// A replacement collector's fresh mirror that lacks a head never pushed
/// reads the source's `spawn/<agent>` whole and finds the head not on it
/// (`check_remote_branch`), never an unread branch (git's exit 128 for an object
/// it does not have); a shallow mirror proves nothing, an error.
#[test]
fn a_fresh_mirror_without_an_unpushed_head_finds_it_not_on_the_branch() {
    let dir = Scratch::new("branch-absent");
    let seed = dir.0.join("seed").to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed]);
    std::fs::write(dir.0.join("seed/README.md"), "base\n").expect("write");
    commit_in(&seed, "base");
    let source = dir.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed, &source]);
    git(&[
        "-C",
        &seed,
        "push",
        "-q",
        &source,
        "HEAD:refs/heads/spawn/agent_a",
    ]);
    std::fs::write(dir.0.join("seed/work.txt"), "never pushed\n").expect("write");
    commit_in(&seed, "work");
    let head = git(&["-C", &seed, "rev-parse", "HEAD"]);
    let mirror = dir.0.join("mirror.git");
    let mirror_path = mirror.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &source, &mirror_path]);
    let checked = check_remote_branch(&mirror, &source, "agent_a", JOB, None, &head);
    assert!(
        matches!(checked, Ok(BranchRelation::SameHistoryDiverged { .. })),
        "readable, and the head is not on it: {checked:?}"
    );
    let shallow = dir.0.join("shallow.git");
    let shallow_path = shallow.to_string_lossy().to_string();
    let url = format!("file://{source}");
    git(&["clone", "-q", "--bare", "--depth", "1", &url, &shallow_path]);
    assert!(
        check_remote_branch(&shallow, &source, "agent_a", JOB, None, &head).is_err(),
        "a shallow mirror proves nothing"
    );
}

/// What a publication whose push did not land comes to by the branch: a
/// branch holding the head records it; one without it releases the
/// reservation only when nothing may land it any more (the first push,
/// refused by the receiving side), and keeps it when a push may still land
/// (an earlier one, or a push that failed or timed out with no answer); an
/// unread branch keeps it.
#[test]
fn a_timed_out_push_elsewhere_stays_unresolved_until_its_branch_tells() {
    let unread = Err("unreachable".to_string());
    for (release_if_absent, holds, then) in [
        (false, Ok(true), Afterwards::Record),
        (true, Ok(true), Afterwards::Record),
        (true, Ok(false), Afterwards::Release),
        (false, Ok(false), Afterwards::Keep),
        (false, unread.clone(), Afterwards::Keep),
        (true, unread, Afterwards::Keep),
    ] {
        assert_eq!(
            afterwards(release_if_absent, &holds),
            then,
            "{release_if_absent} {holds:?}"
        );
    }
}

/// Write `body` as the world's source's `pre-receive` hook.
fn pre_receive(world: &World, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hook = Path::new(&world.source).join("hooks").join("pre-receive");
    std::fs::write(&hook, format!("#!/bin/sh\n{body}\n")).expect("a hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// A publication marks its reservation `uncertain` before its first push
/// starts, to a local source as to any: while the source's `pre-receive`
/// hook runs (the push under way, its objects received), a reader sees
/// `uncertain`, so a collector that crashes there leaves no reservation a
/// takeover would release as never pushed.
#[test]
fn a_local_push_is_marked_uncertain_before_it_reaches_the_source() {
    let world = World::new("uncertain_first", "Fix the parser.");
    let (job, _, head) = world.complete_delivery();
    let started = world.dir.0.join("hook-started");
    let go = world.dir.0.join("hook-go");
    pre_receive(
        &world,
        &format!(
            "touch '{}'\ni=0\n\
             while [ ! -e '{}' ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i + 1)); done",
            started.display(),
            go.display()
        ),
    );
    let url = world.schema.url().to_string();
    let schema = world.schema.to_string();
    let task = world.task;
    let reader = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !started.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let seen = started.exists().then(|| {
            let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("a reader");
            client
                .batch_execute(&format!("set search_path to {schema}"))
                .expect("the schema");
            let row = client
                .query_opt(
                    "select state from spawn_remote_return_locks where task_id = $1",
                    &[&task],
                )
                .expect("the reservation");
            row.map(|found| found.get::<_, String>(0))
        });
        std::fs::write(&go, b"").expect("go");
        seen
    });
    let collected = world.collect();
    let seen = reader.join().expect("the reader");
    assert_eq!(
        seen,
        Some(Some("uncertain".to_string())),
        "marked before the source's receive-pack ran its hook"
    );
    assert_eq!(
        collected,
        [(
            job,
            Collected::Reported {
                task: world.task,
                head: head.clone()
            }
        )]
    );
    assert_eq!(world.agent_branch().as_deref(), Some(head.as_str()));
    assert_eq!(reservations(&world), 0, "settled");
}

/// A first push the source's receiving side refuses (`[remote rejected]`:
/// its hook declined it) lands nothing later: the branch read without the
/// head, the reservation is released and the task may be cancelled. Once
/// an earlier collector's push may have been started (its expired
/// `uncertain` reservation taken over), the same refusal keeps the
/// reservation, for that push may still land, and a cancel waits (55000).
#[test]
fn a_push_the_source_refuses_releases_only_a_first_attempt() {
    let world = World::new("refused_first", "Fix the parser.");
    let (job, epoch, _) = world.complete_delivery();
    pre_receive(&world, "echo declined >&2\nexit 1");
    let why = world.left_for_later(&job, epoch);
    assert!(why.contains("[remote rejected]"), "{why}");
    assert_eq!(reservations(&world), 0, "released");
    world
        .store
        .task_cancel(world.task)
        .expect("nothing holds a cancel");

    let world = World::new("refused_again", "Fix the parser.");
    let (job, epoch, head) = world.complete_delivery();
    let crashed = crashed_writer();
    let reserved = world
        .store
        .remote_return_reserve(world.task, &job, epoch, &head, &crashed);
    assert_eq!(
        reserved.expect("reserved"),
        Reservation::Reserved(ReturnState::Publishing)
    );
    assert!(
        world
            .store
            .remote_return_uncertain(world.task, &job, epoch, &crashed)
            .expect("marked")
    );
    expire_publication(&world);
    pre_receive(&world, "echo declined >&2\nexit 1");
    let why = world.left_for_later(&job, epoch);
    assert!(why.contains("[remote rejected]"), "{why}");
    assert!(why.contains("may still land"), "{why}");
    assert_eq!(reservations(&world), 1, "kept: the earlier push may land");
    let waits = world
        .store
        .task_cancel(world.task)
        .expect_err("a cancel waits");
    assert!(waits.to_string().contains("(55000)"), "{waits}");
}

/// A shallow mirror proves nothing of the agent's branch even when it
/// holds the head (through another ref, here `main`): its grafts cut the
/// branch's ancestry short, so whether the branch holds the head is an
/// error, never judged; a whole mirror reads it.
#[test]
fn a_shallow_mirror_holding_the_head_proves_nothing_of_its_branch() {
    let dir = Scratch::new("branch-shallow");
    let seed = dir.0.join("seed").to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed]);
    std::fs::write(dir.0.join("seed/README.md"), "base\n").expect("write");
    commit_in(&seed, "base");
    std::fs::write(dir.0.join("seed/head.txt"), "the head\n").expect("write");
    commit_in(&seed, "head");
    let head = git(&["-C", &seed, "rev-parse", "HEAD"]);
    git(&["-C", &seed, "checkout", "-q", "-b", "spawn/agent_a"]);
    std::fs::write(dir.0.join("seed/work.txt"), "past the head\n").expect("write");
    commit_in(&seed, "work");
    let source = dir.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed, &source]);
    let whole = dir.0.join("whole.git");
    let whole_path = whole.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &source, &whole_path]);
    let checked = check_remote_branch(&whole, &source, "agent_a", JOB, None, &head);
    assert!(
        matches!(checked, Ok(BranchRelation::ContainsTarget { .. })),
        "a whole mirror reads it: {checked:?}"
    );
    let shallow = dir.0.join("shallow.git");
    let shallow_path = shallow.to_string_lossy().to_string();
    let url = format!("file://{source}");
    git(&[
        "clone",
        "-q",
        "--bare",
        "--depth",
        "1",
        "--no-single-branch",
        &url,
        &shallow_path,
    ]);
    assert_eq!(
        mirror_holds(&shallow_path, &head),
        Ok(true),
        "the shallow mirror holds the head, by main"
    );
    let judged = check_remote_branch(&shallow, &source, "agent_a", JOB, None, &head);
    assert!(
        matches!(&judged, Err(why) if why.contains("shallow")),
        "{judged:?}"
    );
}

/// Someone else's commit pushed to the world's agent's branch meanwhile:
/// the branch's new tip.
fn move_agent_branch(world: &World) -> String {
    let other = world.dir.0.join("other");
    let other_path = other.to_string_lossy().to_string();
    git(&["clone", "-q", &world.source, &other_path]);
    std::fs::write(other.join("other.txt"), "other\n").expect("write");
    commit_in(&other_path, "other");
    let refspec = format!("HEAD:refs/heads/spawn/{}", world.facts().agent_id);
    git(&["-C", &other_path, "push", "-q", "origin", &refspec]);
    git(&["-C", &other_path, "rev-parse", "HEAD"])
}

/// A first push refused as no fast-forward while the branch lacks the head
/// settles the publication: released, the job dead-lettered
/// `non_fast_forward`. After an earlier push (an expired `uncertain`
/// reservation taken over) the same refusal settles nothing: that push,
/// never fenced, may still land once the ref is reset or made again, so the
/// reservation stays, the job unjudged, and a cancel waits (55000).
#[test]
fn a_refusal_after_an_uncertain_push_keeps_the_reservation() {
    let world = World::new("diverged_first", "Fix the parser.");
    let (job, _, _) = world.complete_delivery();
    let moved = move_agent_branch(&world);
    let collected = world.collect();
    let [(_, Collected::Faulted { failure, .. })] = collected.as_slice() else {
        panic!("{collected:?}");
    };
    assert_eq!(failure.evidence, "non_fast_forward");
    assert_eq!(world.job(&job).state(), RemoteJobState::DeadLetter);
    assert_eq!(reservations(&world), 0, "released");
    assert_eq!(world.agent_branch().as_deref(), Some(moved.as_str()));

    let world = World::new("diverged_again", "Fix the parser.");
    let (job, epoch, head) = world.complete_delivery();
    let crashed = crashed_writer();
    let reserved = world
        .store
        .remote_return_reserve(world.task, &job, epoch, &head, &crashed);
    assert_eq!(
        reserved.expect("reserved"),
        Reservation::Reserved(ReturnState::Publishing)
    );
    assert!(
        world
            .store
            .remote_return_uncertain(world.task, &job, epoch, &crashed)
            .expect("marked")
    );
    expire_publication(&world);
    let moved = move_agent_branch(&world);
    for pass in 0..2 {
        let collected = world.collect();
        let [(id, Collected::Later(why))] = collected.as_slice() else {
            panic!("pass {pass}: {collected:?}");
        };
        assert_eq!(id, &job);
        assert!(why.contains("an earlier push is uncertain"), "{why}");
        assert_eq!(reservations(&world), 1, "pass {pass}: kept");
        let row = world.job(&job);
        assert_eq!(row.state(), RemoteJobState::Completed, "unjudged");
        assert_eq!(row.lease_epoch, epoch);
        assert_eq!(world.agent_branch().as_deref(), Some(moved.as_str()));
    }
    let waits = world
        .store
        .task_cancel(world.task)
        .expect_err("a cancel waits");
    assert!(waits.to_string().contains("(55000)"), "{waits}");
}

/// Make `mirror` read `source` through a script that stands in for the
/// source's transport and never answers: the mirror's own configuration
/// rewrites the source's path to an `ssh://` URL (`url.*.insteadOf`) and
/// runs the script as its ssh (`core.sshCommand`, `ssh.variant=simple`, so
/// git asks it nothing else), as plain git 2.39 showed it does for `fetch`
/// and for `ls-remote --git-dir` alike (`remote.<path>.uploadpack` is
/// ignored for a path); a push still goes to the source itself
/// (`pushInsteadOf`, to its own path). Each run appends a line to `log`; with
/// `first_refused` the first run ends at once with a failure (a read
/// answered with an error), every other run marks `landed` past its first
/// five seconds unless it was killed first.
fn silent_source(
    mirror: &str,
    source: &str,
    script: &Path,
    log: &Path,
    landed: &Path,
    first_refused: bool,
) {
    use std::os::unix::fs::PermissionsExt;
    let refuse = if first_refused {
        format!("[ \"$(wc -l < '{}')\" -eq 1 ] && exit 1\n", log.display())
    } else {
        String::new()
    };
    std::fs::write(
        script,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n{refuse}sleep 5\ntouch '{}'\nsleep 60\n",
            log.display(),
            landed.display()
        ),
    )
    .expect("a script");
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let rewrite = "url.ssh://spawn-test.invalid/source.git.insteadOf";
    git(&["--git-dir", mirror, "config", rewrite, source]);
    // A push still reaches the source itself: a push rewrite, to itself,
    // takes precedence over the read's.
    let push_as_is = format!("url.{source}.pushInsteadOf");
    git(&["--git-dir", mirror, "config", &push_as_is, source]);
    let command = script.to_string_lossy().to_string();
    git(&["--git-dir", mirror, "config", "core.sshCommand", &command]);
    git(&["--git-dir", mirror, "config", "ssh.variant", "simple"]);
}

/// The runs of a [`silent_source`] script so far.
fn runs(log: &Path) -> usize {
    std::fs::read_to_string(log).map_or(0, |text| text.lines().count())
}

/// A source that does not answer is an unread branch within the bound,
/// never a stalled collection: `check_remote_branch_within` ends promptly with an
/// error, everything its git started killed with it. A fetch that timed
/// out is not followed by an `ls-remote` (one run, one bound); a fetch
/// answered with a failure is, through the mirror as the fetch read, and
/// an `ls-remote` that does not answer is bounded too (two runs). A
/// collection whose push was refused and whose branch then does not answer
/// keeps the reservation for a later pass, within its hold.
#[test]
fn a_source_that_does_not_answer_is_an_unread_branch_within_the_bound() {
    let dir = Scratch::new("branch-silent");
    let seed = dir.0.join("seed").to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed]);
    std::fs::write(dir.0.join("seed/README.md"), "base\n").expect("write");
    commit_in(&seed, "base");
    let head = git(&["-C", &seed, "rev-parse", "HEAD"]);
    let source = dir.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed, &source]);
    for (case, first_refused, asked) in [("timed-out", false, 1), ("listed", true, 2)] {
        let mirror = dir.0.join(format!("mirror-{case}.git"));
        let mirror_path = mirror.to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &source, &mirror_path]);
        let log = dir.0.join(format!("{case}.log"));
        let landed = dir.0.join(format!("{case}.landed"));
        let script = dir.0.join(format!("{case}-ssh"));
        silent_source(&mirror_path, &source, &script, &log, &landed, first_refused);
        let began = std::time::Instant::now();
        let read = check_remote_branch_within(
            &mirror,
            &source,
            "agent_a",
            JOB,
            None,
            &head,
            Duration::from_secs(1),
        );
        let took = began.elapsed();
        assert!(
            matches!(&read, Err(why) if why.contains("timed out")),
            "{case}: {read:?}"
        );
        assert_eq!(runs(&log), asked, "{case}: the source was asked so often");
        assert!(
            took < Duration::from_millis(4500),
            "{case}: ended in its bound: {took:?}"
        );
        std::thread::sleep(Duration::from_secs(7).saturating_sub(began.elapsed()));
        assert!(!landed.exists(), "{case}: killed with its git");
    }

    let world = World::new("branch_silent", "Fix the parser.");
    let (job, epoch, _) = world.complete_delivery();
    pre_receive(&world, "exit 1");
    let mirror = world.mirror().to_string_lossy().to_string();
    let log = world.dir.0.join("silent.log");
    let landed = world.dir.0.join("silent.landed");
    let script = world.dir.0.join("silent-ssh");
    silent_source(&mirror, &world.source, &script, &log, &landed, false);
    let began = std::time::Instant::now();
    let why = world.left_for_later(&job, epoch);
    assert!(why.contains("unread"), "{why}");
    assert!(why.contains("timed out"), "{why}");
    assert_eq!(runs(&log), 1, "one read of the branch, one bound");
    assert!(
        began.elapsed() < crate::push::REMOTE_RETURN_HOLD,
        "within the reservation's hold: {:?}",
        began.elapsed()
    );
    assert_eq!(reservations(&world), 1, "kept for a later pass");
}

/// Whether the agent's branch holds a returned head: a branch the source
/// does not have holds nothing; one at or past the head holds it; a source
/// that cannot be read is an error (the push tried again on a later pass),
/// never a refusal.
#[test]
fn a_branch_that_cannot_be_read_is_never_judged_refused() {
    let dir = Scratch::new("branch-holds");
    let seed = dir.0.join("seed").to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed]);
    std::fs::write(dir.0.join("seed/README.md"), "base\n").expect("write");
    commit_in(&seed, "base");
    let head = git(&["-C", &seed, "rev-parse", "HEAD"]);
    let source = dir.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed, &source]);
    let mirror = dir.0.join("mirror.git");
    let mirror_path = mirror.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &source, &mirror_path]);
    let holds = |source: &str| check_remote_branch(&mirror, source, "agent_a", JOB, None, &head);
    assert_eq!(
        holds(source.as_str()),
        Ok(BranchRelation::Missing {}),
        "no spawn/agent_a"
    );
    git(&[
        "-C",
        &seed,
        "push",
        "-q",
        &source,
        "HEAD:refs/heads/spawn/agent_a",
    ]);
    assert_eq!(
        holds(source.as_str()),
        Ok(BranchRelation::ContainsTarget { tip: head.clone() }),
        "at the head"
    );
    let gone = dir.0.join("gone.git").to_string_lossy().to_string();
    assert!(
        holds(gone.as_str()).is_err(),
        "an unreadable source is no refusal"
    );
    assert_eq!(
        crate::sources::test_git(&[
            "--git-dir",
            &mirror_path,
            "rev-parse",
            "--verify",
            &format!("{RETURNS_REF}/{JOB}.tip")
        ])
        .ok(),
        None,
        "no scratch ref left"
    );
}

/// A remote delivery is recorded only while the task is still the one it
/// read: one fenced on another revision, or another worker, queues nothing
/// and records nothing; its own fence delivers it.
#[test]
fn a_remote_delivery_read_before_the_task_moved_on_is_never_queued() {
    let world = World::new("stale_remote", "Fix the parser.");
    let facts = world.facts();
    let artifacts = [baseline()];
    let main = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"]);
    let remote = world.remote();
    let spec = job_spec(&Job {
        id: JOB,
        task: world.task,
        mission: facts.mission_id,
        repo: "spawn",
        base: &main,
        prompt: "Fix the parser.",
        remote: &remote,
        artifacts: &artifacts,
        required_labels: &[],
        native_resume: None,
    });
    let own = facts.fence();
    let stale = [
        DeliveryFence {
            revisions: own.revisions + 1,
            ..own
        },
        DeliveryFence {
            agent_id: "agent_worker_other_1",
            ..own
        },
        DeliveryFence {
            session_id: "session_worker_other_1",
            ..own
        },
    ];
    for fence in &stale {
        let delivered = world.store.task_delivered_remote(world.task, fence, &spec);
        assert!(!delivered.expect("the ledger"), "{fence:?}");
        assert!(
            world.queued_agents().is_empty(),
            "{fence:?}: nothing queued"
        );
        assert_eq!(world.facts().state, "assigned", "{fence:?}");
        assert!(world.records("task.delivered").is_empty(), "{fence:?}");
    }
    let delivered = world.store.task_delivered_remote(world.task, &own, &spec);
    assert!(delivered.expect("the ledger"), "its own fence");
    assert_eq!(world.queued_agents().len(), 1);
}

/// A sent-back task's remote prompt names the review that sent it back,
/// and a brief that leaves no room for it is refused before anything is
/// published.
#[test]
fn a_revisions_prompt_carries_its_review_within_the_bound() {
    let facts = |brief: &str, note: Option<&str>| TaskFacts {
        id: 7,
        mission_id: 3,
        state: "revise".to_string(),
        revisions: 1,
        review_note: note.map(str::to_string),
        draft_only: false,
        brief: brief.to_string(),
        agent_id: "agent_worker_w_7".to_string(),
        session_id: "session_worker_w_7".to_string(),
        source: None,
        remote_job: None,
        contracted: false,
        node_labels: Vec::new(),
    };
    let revised =
        task_prompt(7, &facts("Fix the parser.", Some("tabs still fail")), None).expect("a prompt");
    assert!(
        revised.starts_with("Fix the parser.\n\nTask #7 was sent back"),
        "{revised}"
    );
    assert!(revised.contains("tabs still fail"), "{revised}");
    assert!(revised.ends_with(PROMPT_FOOTER), "{revised}");
    let unnoted = task_prompt(7, &facts("Fix the parser.", None), None).expect("a prompt");
    assert!(unnoted.contains("see the review"), "{unnoted}");
    let assigned = TaskFacts {
        state: "assigned".to_string(),
        ..facts("Fix the parser.", Some("ignored"))
    };
    assert_eq!(task_prompt(7, &assigned, None), prompt("Fix the parser."));
    let full = "b".repeat(MAX_PROMPT_BYTES - PROMPT_FOOTER.len() - 2);
    assert!(prompt(&full).is_ok(), "the brief alone fits");
    let refused = task_prompt(7, &facts(&full, Some("tabs")), None).expect_err("past 6 KiB");
    assert!(refused.contains("6144"), "{refused}");
}

/// A long review (a gate's traceback) never keeps a task sent back from a
/// node: the brief whole, the note cut in its middle on character
/// boundaries to the prompt's bound, its first diagnosis and its last
/// summary kept around the cut's marker. A brief too long by itself still
/// fails.
#[test]
fn a_long_review_is_cut_in_its_middle_to_the_prompts_bound() {
    let facts = |brief: &str, note: &str| TaskFacts {
        id: 7,
        mission_id: 3,
        state: "revise".to_string(),
        revisions: 1,
        review_note: Some(note.to_string()),
        draft_only: false,
        brief: brief.to_string(),
        agent_id: "agent_worker_w_7".to_string(),
        session_id: "session_worker_w_7".to_string(),
        source: None,
        remote_job: None,
        contracted: false,
        node_labels: Vec::new(),
    };
    let brief = "b".repeat(2500);
    let note = format!(
        "first diagnosis: parser rejects tabs\n{}\nsummary: 3 failed, 41 passed",
        "\u{20ac}\u{e9}".repeat(1000)
    );
    assert!(note.len() > 5000, "{}", note.len());
    let composed = task_prompt(7, &facts(&brief, &note), None).expect("within the bound");
    assert!(composed.len() <= MAX_PROMPT_BYTES, "{}", composed.len());
    assert!(std::str::from_utf8(composed.as_bytes()).is_ok());
    assert!(composed.starts_with(&brief), "the brief whole");
    assert!(composed.contains("first diagnosis: parser rejects tabs"));
    assert!(composed.contains(NOTE_CUT));
    assert!(composed.contains("summary: 3 failed, 41 passed"));
    assert!(composed.ends_with(PROMPT_FOOTER));
    for room in (NOTE_CUT.len()..NOTE_CUT.len() + 12).chain([0, 1, 4999]) {
        let cut = bounded_note(&note, room);
        assert!(cut.len() <= room, "{room}: {}", cut.len());
    }
    let refused = task_prompt(7, &facts(&"b".repeat(MAX_PROMPT_BYTES), &note), None)
        .expect_err("a brief past the bound");
    assert!(refused.contains("shorten the brief"), "{refused}");
}

/// A revise prompt carrying a main-sync block stays within the inline cap:
/// the block is part of the skeleton the review note's room is measured
/// against, so even a long review is cut enough to leave the final prompt
/// at or under [`MAX_PROMPT_BYTES`], and the sync wording is present.
#[test]
fn a_revisions_prompt_with_a_sync_block_stays_within_the_bound() {
    let facts = |brief: &str, note: &str| TaskFacts {
        id: 7,
        mission_id: 3,
        state: "revise".to_string(),
        revisions: 2,
        review_note: Some(note.to_string()),
        draft_only: false,
        brief: brief.to_string(),
        agent_id: "agent_worker_w_7".to_string(),
        session_id: "session_worker_w_7".to_string(),
        source: None,
        remote_job: None,
        contracted: false,
        node_labels: Vec::new(),
    };
    let sync = crate::remote_main_sync::MainSync::Conflicted {
        main: "0123456789abcdef0123456789abcdef01234567".to_string(),
        files: vec!["src/parser.rs".to_string(), "src/lexer.rs".to_string()],
    };
    let note = format!("gate traceback: {}\nfinal: 3 failed", "x".repeat(5_000));
    let composed = task_prompt(7, &facts("Fix the parser.", &note), Some(&sync))
        .expect("the sync block plus a cut note fits");
    assert!(composed.len() <= MAX_PROMPT_BYTES, "{}", composed.len());
    assert!(composed.contains("main (0123456789ab)"), "{composed}");
    assert!(composed.contains("src/parser.rs"), "{composed}");
    assert!(
        composed.contains("Resolve every marked region"),
        "{composed}"
    );
    assert!(composed.ends_with(PROMPT_FOOTER), "{composed}");
    // The same sync block with a short note keeps the note whole.
    let short = task_prompt(7, &facts("Fix the parser.", "tabs still fail"), Some(&sync))
        .expect("short note fits");
    assert!(short.contains("tabs still fail"), "{short}");
    assert!(short.len() <= MAX_PROMPT_BYTES);
    // UpToDate renders no block and is byte-identical to the None path.
    let up_to_date = crate::remote_main_sync::MainSync::UpToDate;
    let with_none = task_prompt(7, &facts("Fix the parser.", "tabs"), None).unwrap();
    let with_up = task_prompt(7, &facts("Fix the parser.", "tabs"), Some(&up_to_date)).unwrap();
    assert_eq!(with_none, with_up);
}

/// R2 P1-5: when the brief already sits near the 6 KiB inline cap and the
/// sync outcome names thousands of files, the `Some(sync)` prompt must
/// still be Ok and within [`MAX_PROMPT_BYTES`] whenever the `None`
/// validation prompt is Ok. The merge/resolution core and the file count
/// survive; only the filename enumeration is reduced; the review note is
/// cut to the remaining room.
#[test]
fn a_near_cap_brief_with_a_huge_sync_block_still_fits_the_bound() {
    let sync = crate::remote_main_sync::MainSync::Conflicted {
        main: "0123456789abcdef0123456789abcdef01234567".to_string(),
        files: (0..5_000).map(|i| format!("src/module_{i}.rs")).collect(),
    };
    let facts = |brief: &str, note: &str| TaskFacts {
        id: 7,
        mission_id: 3,
        state: "revise".to_string(),
        revisions: 2,
        review_note: Some(note.to_string()),
        draft_only: false,
        brief: brief.to_string(),
        agent_id: "agent_worker_w_7".to_string(),
        session_id: "session_worker_w_7".to_string(),
        source: None,
        remote_job: None,
        contracted: false,
        node_labels: Vec::new(),
    };

    // Brief 5300: the empty-note/no-sync skeleton is 5625 bytes, leaving
    // ~519 bytes of slack; the conflict core alone is ~425 bytes, so the
    // list gets a tight greedy suffix and the note nearly no room.
    let brief = "b".repeat(5_300);
    let long_note = "a long gate traceback ".repeat(100);
    let bare = task_prompt(7, &facts(&brief, &long_note), None)
        .expect("the bare revise prompt fits at brief 5300");
    assert!(bare.len() <= MAX_PROMPT_BYTES, "{}", bare.len());
    let crowded_note = format!("review: {}", "z".repeat(2_000));
    let crowded = task_prompt(7, &facts(&brief, &crowded_note), Some(&sync))
        .expect("the crowded sync prompt still fits");
    assert!(
        crowded.len() <= MAX_PROMPT_BYTES,
        "crowded prompt is {} bytes",
        crowded.len()
    );
    assert!(crowded.is_char_boundary(crowded.len()));
    assert!(crowded.ends_with(PROMPT_FOOTER), "{crowded}");
    assert!(
        crowded.contains("Resolve every marked region"),
        "the resolution core is kept: {crowded}"
    );
    assert!(
        crowded.contains("5000 file(s)"),
        "the count is kept: {crowded}"
    );
    assert!(
        crowded.contains("<<<<<<<"),
        "the marker wording is kept: {crowded}"
    );
    assert!(
        crowded.contains("… (+") || crowded.contains(": 5000 files"),
        "the filename list is reduced, not silently dropped: {crowded}"
    );

    // Extreme edge: a brief whose empty skeleton is exactly the cap leaves
    // zero room for the block; both calls must still be Ok at the cap.
    let empty_skeleton_len = task_prompt(7, &facts("", "x"), None)
        .expect("empty brief fits")
        .len()
        - 1;
    let edge_brief = "b".repeat(MAX_PROMPT_BYTES - empty_skeleton_len);
    let edge_none = task_prompt(7, &facts(&edge_brief, "see the review"), None)
        .expect("the edge bare prompt fits exactly");
    assert!(edge_none.len() <= MAX_PROMPT_BYTES, "{}", edge_none.len());
    let edge_some = task_prompt(7, &facts(&edge_brief, "see the review"), Some(&sync))
        .expect("the edge sync prompt fits with the block omitted");
    assert!(
        edge_some.len() <= MAX_PROMPT_BYTES,
        "edge sync prompt is {} bytes",
        edge_some.len()
    );
    assert!(edge_some.ends_with(PROMPT_FOOTER));
}

/// A shared results spool that cannot be read (its mount gone) holds up
/// collection: the completed job is read again on a later pass, never the
/// node's fault, and nothing is settled.
#[test]
fn an_unavailable_shared_spool_leaves_completed_jobs_for_a_later_pass() {
    let world = World::new("spool_gone", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta, &log, &bundle);
    let gone = world.dir.0.join("results-unmounted");
    std::fs::rename(world.results(), &gone).expect("the spool goes");
    let collected = world.collect();
    let [(id, Collected::Later(why))] = collected.as_slice() else {
        panic!("{collected:?}");
    };
    assert_eq!(id, &job);
    assert!(why.contains("results"), "{why}");
    let row = world.job(&job);
    assert_eq!(row.state(), RemoteJobState::Completed, "not settled");
    assert_eq!(row.lease_epoch, epoch, "its epoch kept");
    assert!(row.fault_nodes.is_empty(), "the node not struck");
    std::fs::rename(&gone, world.results()).expect("the spool comes back");
    let reported = Collected::Reported {
        task: world.task,
        head,
    };
    assert_eq!(world.collect(), [(job, reported)]);
}

/// A shared spool whose mount dropped leaves its mount point behind, an
/// empty directory without the gateway's lock: every completed job is left
/// for a later pass (never its result judged lost, its node never struck,
/// its epoch kept), and collected once the spool is mounted again.
#[test]
fn an_empty_mount_point_without_the_spool_lock_leaves_jobs_for_a_later_pass() {
    let world = World::new("mount_dropped", "Fix the parser.");
    let (job, epoch, head) = world.complete_delivery();
    let mounted = world.dir.0.join("results-mounted");
    std::fs::rename(world.results(), &mounted).expect("the mount drops");
    std::fs::create_dir(world.results()).expect("its empty mount point");
    let why = world.left_for_later(&job, epoch);
    assert!(why.contains(".spool.lock"), "{why}");
    assert!(mounted.join(format!("{job}.{epoch}")).exists(), "kept");
    std::fs::remove_dir(world.results()).expect("the mount point");
    std::fs::rename(&mounted, world.results()).expect("mounted again");
    let reported = Collected::Reported {
        task: world.task,
        head,
    };
    assert_eq!(world.collect(), [(job, reported)]);
}

/// A stored file missing is evidence against the result (the node's); one
/// that cannot be read for another reason (a degraded share's I/O error,
/// here a directory in its place) is the reader's trouble, a later pass.
#[test]
fn a_stored_file_missing_is_the_nodes_and_one_unreadable_a_later_pass() {
    let dir = Scratch::new("read-stored");
    let path = dir.0.join("log");
    let missing = read_stored(&path, "unreadable_result");
    assert!(
        matches!(&missing, Err(Stop::Fault(failure))
            if failure.evidence == "unreadable_result" && failure.strike),
        "{missing:?}"
    );
    std::fs::create_dir(&path).expect("no file to read");
    let unread = read_stored(&path, "unreadable_result");
    assert!(matches!(unread, Err(Stop::Later(_))), "{unread:?}");
    std::fs::remove_dir(&path).expect("gone");
    std::fs::write(&path, b"a log").expect("a log");
    assert_eq!(
        read_stored(&path, "unreadable_result"),
        Ok(b"a log".to_vec())
    );

    // Through a collection: the job waits, its node not struck.
    let world = World::new("log_unread", "Fix the parser.");
    let (job, epoch, head) = world.complete_delivery();
    let stored = world.result_dir(&job, u64::try_from(epoch).expect("an epoch"));
    let log = std::fs::read(stored.join("log")).expect("the log");
    std::fs::remove_file(stored.join("log")).expect("the log goes");
    std::fs::create_dir(stored.join("log")).expect("a directory in its place");
    let why = world.left_for_later(&job, epoch);
    assert!(why.contains("log"), "{why}");
    std::fs::remove_dir(stored.join("log")).expect("the directory goes");
    std::fs::write(stored.join("log"), &log).expect("the log again");
    let reported = Collected::Reported {
        task: world.task,
        head,
    };
    assert_eq!(world.collect(), [(job, reported)]);
}

/// A mirror git cannot read (no repository there) is the integrator's
/// trouble: a returned head's type or ancestry unread is a later pass,
/// never the node's `not_a_commit` or `unrelated_head`.
#[test]
fn a_head_a_broken_mirror_cannot_read_is_a_later_pass_never_the_nodes() {
    let dir = Scratch::new("mirror-unread");
    let mirror = dir.0.join("no-mirror.git").to_string_lossy().to_string();
    let head = "2".repeat(40);
    let checked = check_head(&mirror, BASE, &head);
    assert!(matches!(checked, Err(Stop::Later(_))), "{checked:?}");
}

/// The collector's reads of a source's mirror (`check_remote_branch_within`,
/// `check_head`, `ensure_base`) run only under a hold of a mirror of its
/// own: while a publication holds its lock, each waits within its bound and
/// then leaves the read to a later pass; a mirror substituted by a link to
/// a whole copy (one that holds the head) is refused before git runs,
/// though the copy would answer every read.
#[test]
fn the_collectors_mirror_reads_wait_within_their_bound_and_refuse_a_linked_mirror() {
    let dir = Scratch::new("held-mirror-reads");
    let seed = dir.0.join("seed").to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed]);
    std::fs::write(dir.0.join("seed/README.md"), "base\n").expect("write");
    commit_in(&seed, "base");
    let head = git(&["-C", &seed, "rev-parse", "HEAD"]);
    let source = dir.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed, &source]);
    let root = dir.0.join("root");
    let mirror = crate::sources::ensure_mirror(&root, Some(&source)).expect("the mirror");
    let path = mirror.to_string_lossy().to_string();
    assert!(
        check_head(&path, &head, &head).is_ok(),
        "a mirror of its own"
    );
    assert!(ensure_base(&path, &source, "agent_a", &head));

    let lock_path = crate::sources::mirror_lock_for(&mirror).expect("a .sources mirror");
    let lock = spawn_host::open_lock_nofollow(&lock_path).expect("the mirror's lock");
    lock.lock().expect("held, as a publication holds it");
    let began = Instant::now();
    let read = check_remote_branch_within(
        &mirror,
        &source,
        "agent_a",
        JOB,
        None,
        &head,
        Duration::from_secs(1),
    );
    assert!(
        matches!(&read, Err(why) if why.contains("timed out")),
        "{read:?}"
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    let began = Instant::now();
    let (checked, based) = std::thread::scope(|scope| {
        let checked = scope.spawn(|| check_head(&path, &head, &head));
        let based = scope.spawn(|| ensure_base(&path, &source, "agent_a", &head));
        (
            checked.join().expect("check_head"),
            based.join().expect("ensure_base"),
        )
    });
    let took = began.elapsed();
    assert!(matches!(checked, Err(Stop::Later(_))), "{checked:?}");
    assert!(!based, "no base while the lock is held");
    assert!(
        took < crate::push::REMOTE_RETURN_PROBE_TIMEOUT + Duration::from_secs(10),
        "ended within the bound: {took:?}"
    );
    drop(lock);

    let elsewhere = dir.0.join("elsewhere.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", "--no-local", &source, &elsewhere]);
    std::fs::remove_dir_all(&mirror).expect("the mirror goes");
    std::os::unix::fs::symlink(&elsewhere, &mirror).expect("a linked mirror");
    let read = check_remote_branch_within(
        &mirror,
        &source,
        "agent_a",
        JOB,
        None,
        &head,
        Duration::from_secs(30),
    );
    assert!(
        matches!(&read, Err(why) if why.contains("not a mirror of its own")),
        "{read:?}"
    );
    let checked = check_head(&path, &head, &head);
    assert!(matches!(checked, Err(Stop::Later(_))), "{checked:?}");
    assert!(!ensure_base(&path, &source, "agent_a", &head));
}

/// A bundle the mirror cannot take (here a ref lock left in the mirror,
/// where the fetch writes the job's scratch ref) after the bundle itself
/// verified is the mirror's trouble: the job waits, its result kept and
/// its node not struck, and is collected once the mirror takes it. A
/// bundle that does not verify (a prerequisite the mirror lacks) is the
/// node's.
#[test]
fn a_mirror_that_cannot_take_a_good_bundle_leaves_the_job_for_a_later_pass() {
    let world = World::new("mirror_locked", "Fix the parser.");
    let (job, epoch, head) = world.complete_delivery();
    let lock = world.mirror().join(RETURNS_REF).join(format!("{job}.lock"));
    std::fs::create_dir_all(lock.parent().expect("its directory")).expect("the refs");
    std::fs::write(&lock, b"").expect("a ref lock left behind");
    let why = world.left_for_later(&job, epoch);
    assert!(why.contains("fetch the bundle"), "{why}");
    let stored = world.result_dir(&job, u64::try_from(epoch).expect("an epoch"));
    assert!(stored.join(BUNDLE).exists(), "the result kept");
    std::fs::remove_file(&lock).expect("the lock goes");
    let reported = Collected::Reported {
        task: world.task,
        head: head.clone(),
    };
    assert_eq!(world.collect(), [(job, reported)]);

    // A bundle needing a commit the mirror lacks: the node's.
    let other = World::new("bundle_unverified", "Fix the parser.");
    let (_, _, (other_base, other_head, bundle)) = other.delivered_and_worked();
    let file = other.dir.0.join("odd.bundle");
    std::fs::write(&file, &bundle).expect("the bundle");
    let empty = other.dir.0.join("empty.git").to_string_lossy().to_string();
    git(&["init", "-q", "--bare", &empty]);
    let fetch = Fetch {
        mirror: &empty,
        bundle: &file,
        job: "agent-x",
        head: &other_head,
        base: &other_base,
    };
    let fetched = fetch_bundle(&fetch, &other.dir.0.join("probe"));
    assert!(
        matches!(&fetched, Err(Stop::Fault(failure)) if failure.evidence == "bundle_unreadable"),
        "{fetched:?}"
    );
}

/// A pack of no objects, as git writes one: its header (`PACK`, version 2,
/// no object) and the SHA-1 of it.
const EMPTY_PACK: [u8; 32] = [
    0x50, 0x41, 0x43, 0x4b, 0, 0, 0, 2, 0, 0, 0, 0, 0x02, 0x9d, 0x08, 0x82, 0x3b, 0xd8, 0xa8, 0xea,
    0xb5, 0x10, 0xad, 0x6a, 0xc7, 0x5c, 0x82, 0x3c, 0xfd, 0x3e, 0xd3, 0x1e,
];

/// Git reads a returned bundle from the integrator's own staged copy,
/// never the gateway's spool: once staged, the spool going away changes
/// nothing, and the copy goes when it is dropped.
#[test]
fn a_staged_bundle_is_what_git_reads_after_the_spool_goes() {
    let world = World::new("bundle_staged", "Fix the parser.");
    let (job, epoch, head) = world.complete_delivery();
    let completed = world.completed().into_iter().next().expect("the job");
    let stored = world.result_dir(&job, u64::try_from(epoch).expect("an epoch"));
    let bytes = std::fs::read(stored.join(BUNDLE)).expect("the bundle");
    let staged = StagedBundle::write(&world.root(), &completed, &bytes).expect("staged");
    std::fs::rename(world.results(), world.dir.0.join("results-unmounted"))
        .expect("the spool goes");
    let mirror = world.mirror().to_string_lossy().to_string();
    let base = git(&["--git-dir", &world.source, "rev-parse", "main"]);
    let fetch = Fetch {
        mirror: &mirror,
        bundle: staged.path(),
        job: &job,
        head: &head,
        base: &base,
    };
    let scratch = fetch_bundle(&fetch, &world.root().join(".remote-agent").join("probe"))
        .expect("fetched from the staged copy");
    assert_eq!(world.mirror_ref(&scratch).as_deref(), Some(head.as_str()));
    let path = staged.path().to_path_buf();
    drop(staged);
    assert!(!path.exists(), "the staged copy goes with it");
}

/// A spool gone after its result was found but before its bundle was read
/// (the bundle and the spool's lock gone with the mount) leaves the job
/// for a later pass: never the node's fault, its epoch kept.
#[test]
fn a_spool_gone_before_its_bundle_is_read_leaves_the_job_for_a_later_pass() {
    let world = World::new("bundle_dropped", "Fix the parser.");
    let (job, epoch, _) = world.complete_delivery();
    let completed = world.completed().into_iter().next().expect("the job");
    let stored = world.result_dir(&job, u64::try_from(epoch).expect("an epoch"));
    std::fs::remove_file(stored.join(BUNDLE)).expect("the bundle goes");
    std::fs::remove_file(world.results().join(crate::integrate::REMOTE_SPOOL_LOCK))
        .expect("the spool's lock goes");
    let collected = collect_one(
        &world.store,
        &world.root(),
        &world.spool(),
        &completed,
        &stored,
        &|_| None,
    );
    assert!(matches!(collected, Collected::Later(_)), "{collected:?}");
    let row = world.job(&job);
    assert_eq!(row.state(), RemoteJobState::Completed, "not settled");
    assert_eq!(row.lease_epoch, epoch, "its epoch kept");
    assert!(row.fault_nodes.is_empty(), "the node not struck");
}

/// A bundle whose header lists and verifies (its prerequisite held, its
/// head named) but whose pack is truncated, or is a whole pack without the
/// head it names, is the node's (`bundle_unreadable`): a probe repository
/// refuses it too, so it is never left for a later pass forever.
#[test]
fn a_bundle_whose_pack_is_truncated_or_lacks_its_head_is_the_nodes() {
    for case in ["pack_truncated", "pack_headless"] {
        let world = World::new(case, "Fix the parser.");
        let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
        let end = bundle
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .expect("the header's end")
            + 2;
        let (header, pack) = bundle.split_at(end);
        let odd = if case == "pack_truncated" {
            [header, &pack[..pack.len() / 2]].concat()
        } else {
            [header, EMPTY_PACK.as_slice()].concat()
        };
        let (meta, log) = meta(&job, epoch, Some(agent_return(&base, &head, &odd, "done")));
        world.finish(&meta, &log, &odd);
        let collected = world.collect();
        let [(_, Collected::Faulted { failure, next })] = collected.as_slice() else {
            panic!("{case}: {collected:?}");
        };
        assert_eq!(
            failure.evidence, "bundle_unreadable",
            "{case}: {}",
            failure.reason
        );
        assert_eq!(
            (failure.strike, *next),
            (true, Some(FaultNext::Queued)),
            "{case}"
        );
        assert_eq!(
            world.mirror_ref(&format!("{RETURNS_REF}/{job}")),
            None,
            "{case}"
        );
        let probes = world.root().join(".remote-agent").join("probe");
        let left = std::fs::read_dir(&probes).map_or(0, Iterator::count);
        assert_eq!(left, 0, "{case}: no probe left behind");
    }
}

/// Only git's words about the bundle's own data make a refusal the node's
/// ([`is_bundle_defect`]): its header (git 2.39's words and 2.52's), a
/// prerequisite, its pack. A bundle that cannot be opened, a hook, a lock,
/// a full, read-only or refused disk are this host's, whatever else git
/// says with them, and so is an index-pack that only died.
#[test]
fn only_words_about_the_bundles_data_are_a_bundle_defect() {
    for defect in [
        "git --git-dir: error: '/r/b.bundle' does not look like a v2 or v3 bundle file",
        "git --git-dir: error: Repository lacks these prerequisite commits:\nerror: 1b75",
        "git --git-dir: fatal: early EOF\nerror: index-pack died",
        "git --git-dir: fatal: bad object 0c18\nerror: /r/b.bundle did not send all necessary objects",
        "git --git-dir: error: Unknown Capability 'object-format=sha512'",
        "git --git-dir: error: unrecognized bundle hash algorithm: sha512",
        "git --git-dir: fatal: pack version 3 unsupported\nerror: index-pack died",
    ] {
        assert!(is_bundle_defect(defect), "{defect}");
    }
    for host in [
        "git --git-dir: error: could not open '/r/b.bundle'",
        "git --git-dir: fatal: ref updates aborted by hook",
        "git --git-dir: error: cannot lock ref 'refs/x': Unable to create '/m/refs/x.lock': File exists.",
        "git --git-dir: fatal: write error: No space left on device",
        "git --git-dir: fatal: unable to create temporary file: Permission denied",
        "git --git-dir: fatal: unable to write file: Read-only file system",
        "git --git-dir: fatal: write error: No space left on device\nerror: index-pack died",
        "git --git-dir: fatal: early EOF\nfatal: Too many open files",
        "git --git-dir: fatal: index-pack failed",
        "git --git-dir: error: invalid key: pack version.invalid\nfatal: unable to parse command-line config",
        "git --git-dir: fatal: bad config: pack version unsupported\nerror: invalid key: x",
        "",
    ] {
        assert!(!is_bundle_defect(host), "{host}");
    }
}

/// A bundle this host cannot open (its staged copy unreadable), or a fetch
/// a hook of the mirror refuses (the probe runs no hook and takes it), is
/// this host's trouble, a later pass that moves nothing; a bundle whose
/// header is no bundle's is the node's (`bundle_unreadable`).
#[test]
fn an_unopenable_bundle_or_a_hook_is_a_later_pass_and_a_bad_header_the_nodes() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new("bundle_host", "Fix the parser.");
    let (job, _, (base, head, bundle)) = world.delivered_and_worked();
    let mirror = world.mirror().to_string_lossy().to_string();
    let probes = world.dir.0.join("probe");
    let fetched = |file: &Path| {
        let fetch = Fetch {
            mirror: &mirror,
            bundle: file,
            job: &job,
            head: &head,
            base: &base,
        };
        fetch_bundle(&fetch, &probes)
    };
    let scratch = format!("{RETURNS_REF}/{job}");

    let locked = world.dir.0.join("locked.bundle");
    std::fs::write(&locked, &bundle).expect("a copy");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    // A root run reads it anyway: nothing to judge then.
    if std::fs::read(&locked).is_err() {
        let unopened = fetched(&locked);
        assert!(matches!(&unopened, Err(Stop::Later(_))), "{unopened:?}");
    }

    let hook = world.mirror().join("hooks").join("reference-transaction");
    std::fs::create_dir_all(hook.parent().expect("hooks")).expect("the hooks");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("a hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let good = world.dir.0.join("good.bundle");
    std::fs::write(&good, &bundle).expect("a copy");
    let hooked = fetched(&good);
    assert!(
        matches!(&hooked, Err(Stop::Later(why)) if why.contains("a probe repository took the bundle")),
        "{hooked:?}"
    );
    assert_eq!(world.mirror_ref(&scratch), None, "nothing fetched");
    std::fs::remove_file(&hook).expect("the hook goes");
    assert_eq!(fetched(&good).as_deref(), Ok(scratch.as_str()));

    let garbage = world.dir.0.join("garbage.bundle");
    std::fs::write(&garbage, b"hello world\n").expect("no bundle");
    let unreadable = fetched(&garbage);
    assert!(
        matches!(&unreadable, Err(Stop::Fault(failure)) if failure.evidence == "bundle_unreadable"),
        "{unreadable:?}"
    );
}

/// A new task's base on its agent's branch (`publish_agent_base`): the
/// source's main while `spawn/<agent>` is absent or merged into main; the
/// branch's head while it holds work main does not (ahead of main, or
/// apart from it after main moved on), so the work returned on that base
/// fast-forwards the branch.
#[test]
fn a_new_tasks_base_is_its_agents_unmerged_branch_or_main() {
    let world = World::new("base_reused", "Fix the parser.");
    let seed = world.dir.0.join("seed").to_string_lossy().to_string();
    let agent = "agent_resident_core";
    let branch = format!("refs/heads/spawn/{agent}");
    let push = |refspec: &str| git(&["-C", &seed, "push", "-q", "--force", &world.source, refspec]);
    let head = |name: &str| git(&["-C", &seed, "rev-parse", name]);
    let lookup = world.lookup();
    let base = || {
        crate::integrate::publish_agent_base(
            &world.root(),
            &world.source,
            agent,
            false,
            None,
            &lookup,
        )
        .expect("a base")
        .base
    };
    let main = head("main");
    assert_eq!(base(), main, "no branch: main");
    push(&format!("main:{branch}"));
    assert_eq!(base(), main, "merged: main");
    std::fs::write(world.dir.0.join("seed/work.txt"), "work\n").expect("write");
    commit_in(&seed, "work main lacks");
    let unmerged = head("HEAD");
    push(&format!("HEAD:{branch}"));
    assert_eq!(base(), unmerged, "ahead of main: the branch");
    git(&["-C", &seed, "checkout", "-q", "-b", "moved", &main]);
    std::fs::write(world.dir.0.join("seed/other.txt"), "other\n").expect("write");
    commit_in(&seed, "main moves on");
    push("HEAD:refs/heads/main");
    assert_eq!(base(), unmerged, "apart from main: the branch");
    git(&[
        "-C",
        &seed,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "merge",
        "-q",
        "--no-edit",
        "--no-gpg-sign",
        &unmerged,
    ]);
    push("HEAD:refs/heads/main");
    assert_eq!(base(), head("HEAD"), "merged at last: main");
}

/// A pass that reserved a publication and stopped once its push landed (a
/// crash, another process) is finished by a later one: a cancel waits
/// meanwhile (55000), and so does this collector while the crashed one's
/// hold is live; past it, the publication is taken over, and a push that
/// fails then (here from a mirror without the head) is judged by the
/// branch, which holds the head: the return and its report are recorded
/// and the reservation released, so the task may be cancelled again.
#[test]
fn a_publication_whose_push_landed_before_a_crash_is_recorded_on_the_next_pass() {
    let world = World::new("publish_crash", "Fix the parser.");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    let returned = agent_return(&base, &head, &bundle, "done");
    let (meta, log) = meta(&job, epoch, Some(returned.clone()));
    world.finish(&meta, &log, &bundle);
    let completed = world.completed().into_iter().next().expect("the job");
    let facts = world.facts();
    assert_eq!(
        world
            .store
            .remote_return_reserve(world.task, &job, epoch, &head, &crashed_writer())
            .expect("reserved"),
        Reservation::Reserved(ReturnState::Publishing)
    );
    let work = world
        .dir
        .0
        .join(format!("node-work-{}", world.clones.get()));
    let work = work.to_string_lossy().to_string();
    let branch = format!("{head}:refs/heads/spawn/{}", facts.agent_id);
    git(&["-C", &work, "push", "-q", &world.source, &branch]);
    let waits = world
        .store
        .task_cancel(world.task)
        .expect_err("a cancel waits");
    assert!(waits.to_string().contains("(55000)"), "{waits}");

    let empty = world.dir.0.join("empty.git");
    let empty_dir = empty.to_string_lossy().to_string();
    git(&["init", "-q", "--bare", &empty_dir]);
    let root = world.root();
    let publish_now = || {
        let at = Collecting {
            store: &world.store,
            root: &root,
            mirror: &empty,
        };
        publish(at, &world.source, &completed, &facts, &returned, None, None)
    };
    let waiting = publish_now();
    assert!(
        matches!(&waiting, Err(Stop::Later(why)) if why.contains("another collector")),
        "{waiting:?}"
    );
    expire_publication(&world);
    let published = publish_now();
    assert!(
        matches!(
            published,
            Ok(Some(Reported {
                taken: Ok(true),
                ..
            }))
        ),
        "{published:?}"
    );
    assert_eq!(world.records("task.reported").len(), 1);
    assert_eq!(world.checkpoints().len(), 1);
    assert_eq!(world.agent_branch().as_deref(), Some(head.as_str()));
    world
        .store
        .task_cancel(world.task)
        .expect("released: a cancel goes");
}

/// A task cancelled or reassigned after its return was read and before it
/// is published takes nothing: the publication's reservation finds it
/// moved on, so `spawn/<agent>` is not pushed, no return is recorded, and
/// the work stays at the job's scratch ref; the collection then judges the
/// run valid with nothing reported.
#[test]
fn a_task_cancelled_or_reassigned_before_its_publication_publishes_nothing() {
    for case in ["cancelled", "reassigned"] {
        let world = World::new(&format!("publish_{case}"), "Fix the parser.");
        let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
        let returned = agent_return(&base, &head, &bundle, "done");
        let (meta, log) = meta(&job, epoch, Some(returned.clone()));
        world.finish(&meta, &log, &bundle);
        let completed = world.completed().into_iter().next().expect("the job");
        let facts = world.facts();
        let source = facts.source.clone().expect("a source");
        if case == "cancelled" {
            world.store.task_cancel(world.task).expect("cancelled");
        } else {
            world
                .store
                .task_reassign(world.task, Some("to a fresh worker"))
                .expect("reassigned");
        }
        let staged = StagedBundle::write(&world.root(), &completed, &bundle).expect("staged");
        let published = deliver_work(
            &world.store,
            &world.root(),
            &completed,
            &facts,
            &source,
            Returned {
                work: &returned,
                empty_exit: None,
            },
            Some(staged.path()),
        );
        assert!(matches!(published, Ok(None)), "{case}: {published:?}");
        assert_eq!(
            world.agent_branch(),
            None,
            "{case}: spawn/<agent> untouched"
        );
        assert!(world.checkpoints().is_empty(), "{case}: no return recorded");
        let scratch = format!("{RETURNS_REF}/{job}");
        assert_eq!(
            world.mirror_ref(&scratch).as_deref(),
            Some(head.as_str()),
            "{case}: the work kept"
        );
        let collected = world.collect();
        let [(_, Collected::Unclaimed(_))] = collected.as_slice() else {
            panic!("{case}: {collected:?}");
        };
        assert!(world.records("task.reported").is_empty(), "{case}");
        assert_eq!(world.agent_branch(), None, "{case}");
        assert_eq!(
            world.mirror_ref(&scratch).as_deref(),
            Some(head.as_str()),
            "{case}"
        );
    }
}

/// Only the Bridge's whole `MAY_HAVE_TYPED` text holds a failed local
/// delivery's task: an error naming a part of it typed nothing, and the
/// task may go to a node.
#[test]
fn a_failure_naming_only_part_of_may_have_typed_does_not_hold_the_task() {
    let world = World::new("typed_prefix", "Fix the parser.");
    assert!(world.submit_local().is_some(), "the local delivery sent");
    let marker = spawn_core::bridge::MAY_HAVE_TYPED;
    let (part, _) = marker.split_once(';').expect("a marker of two clauses");
    world
        .admin()
        .execute(
            "update spawn_commands set state = 'failed', succeeded = false, error = $2
              where idempotency_key like $1",
            &[&format!("deliver-{}-%", world.task), &part],
        )
        .expect("failed");
    world.dispatch().expect("delivered: nothing was typed");
}

/// `ls-remote` lists a ref for a pattern that is only its tail: only a
/// line naming the branch exactly is the branch.
#[test]
fn only_a_ref_named_exactly_is_the_agents_branch() {
    let wanted = "refs/heads/spawn/agent_a";
    let oid = "1".repeat(40);
    let decoy = format!("{oid}\trefs/heads/x/refs/heads/spawn/agent_a\n");
    assert!(!lists_ref(&decoy, wanted));
    assert!(!lists_ref("", wanted));
    assert!(!lists_ref(
        &format!("{oid}\trefs/heads/spawn/agent_ab\n"),
        wanted
    ));
    assert!(lists_ref(&format!("{decoy}{oid}\t{wanted}\n"), wanted));
}

/// A head a whole (not shallow) mirror lacks after the branch is fetched
/// is no commit the branch reaches: `check_remote_branch` finds it not on the
/// branch, never asking git an ancestry it cannot read. That ancestry
/// itself (`is_ancestor` of a commit git does not hold: git ends with 128,
/// not with 1) is an error, never "not an ancestor". A branch the source
/// has only as a longer name holding the same tail is no branch of the
/// agent's.
#[test]
fn an_unreadable_ancestry_or_a_decoy_branch_is_never_judged_refused() {
    let dir = Scratch::new("branch-ancestry");
    let seed = dir.0.join("seed").to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed]);
    std::fs::write(dir.0.join("seed/README.md"), "base\n").expect("write");
    commit_in(&seed, "base");
    let source = dir.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed, &source]);
    let mirror = dir.0.join("mirror.git");
    let mirror_path = mirror.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &source, &mirror_path]);
    let decoy = "HEAD:refs/heads/x/refs/heads/spawn/agent_a";
    git(&["-C", &seed, "push", "-q", &source, decoy]);
    let head = git(&["-C", &seed, "rev-parse", "HEAD"]);
    let holds =
        |head: &str| check_remote_branch(&mirror, source.as_str(), "agent_a", JOB, None, head);
    assert_eq!(
        holds(head.as_str()),
        Ok(BranchRelation::Missing {}),
        "only a decoy of that tail"
    );
    git(&[
        "-C",
        &seed,
        "push",
        "-q",
        &source,
        "HEAD:refs/heads/spawn/agent_a",
    ]);
    assert_eq!(
        holds(head.as_str()),
        Ok(BranchRelation::ContainsTarget { tip: head.clone() })
    );
    let unknown = "e".repeat(40);
    let checked = holds(unknown.as_str());
    assert!(
        matches!(checked, Ok(BranchRelation::SameHistoryDiverged { .. })),
        "not in the non-shallow mirror: {checked:?}"
    );
    assert!(is_ancestor(&mirror_path, &head, &head).expect("read"));
    let unread =
        is_ancestor(&mirror_path, &unknown, &head).expect_err("git cannot read that ancestry");
    assert!(unread.contains("merge-base"), "{unread}");
}

// ── Stream A4 Scenario 6: QueueAdmissionBlocker ADT + silent-queue alert ──

#[test]
fn queue_admission_blocker_tagged_serde_round_trips_every_closed_variant() {
    let cases: Vec<(Value, QueueAdmissionBlocker)> = vec![
        (json!({"kind": "ready"}), QueueAdmissionBlocker::Ready {}),
        (
            json!({"kind": "no_active_nodes"}),
            QueueAdmissionBlocker::NoActiveNodes {},
        ),
        (
            json!({"kind": "host_fault_or_drained"}),
            QueueAdmissionBlocker::HostFaultOrDrained {},
        ),
        (
            json!({"kind": "missing_version_capability",
                   "capability": "context-pack", "required": "1"}),
            QueueAdmissionBlocker::MissingVersionCapability {
                capability: "context-pack".to_string(),
                required: "1".to_string(),
            },
        ),
        (
            json!({"kind": "missing_hold", "key": "registry", "required": "R1"}),
            QueueAdmissionBlocker::MissingHold {
                key: "registry".to_string(),
                required: "R1".to_string(),
            },
        ),
        (
            json!({"kind": "insufficient_capacity", "resource": "agent_claude"}),
            QueueAdmissionBlocker::InsufficientCapacity {
                resource: "agent_claude".to_string(),
            },
        ),
        (
            json!({"kind": "missing_label", "label": "data:langlogic"}),
            QueueAdmissionBlocker::MissingLabel {
                label: "data:langlogic".to_string(),
            },
        ),
    ];
    for (value, expected) in cases {
        let parsed = QueueAdmissionBlocker::from_report_value(&value)
            .expect("the SQL blocker shape parses as the closed ADT");
        assert_eq!(parsed, expected);
        let encoded = serde_json::to_value(&parsed).expect("the ADT serializes");
        assert_eq!(
            encoded, value,
            "the tagged empty-struct shape round-trips: {value}"
        );
    }
}

#[test]
fn queue_admission_blocker_reason_line_names_the_exact_gap() {
    let context = QueueAdmissionBlocker::MissingVersionCapability {
        capability: "context-pack".to_string(),
        required: "1".to_string(),
    };
    let reason = context.reason_line();
    assert!(
        reason.contains("context-pack") && reason.contains("\"1\""),
        "the T10/T14 reason must name context-pack=1: {reason}"
    );
    assert_eq!(
        QueueAdmissionBlocker::NoActiveNodes {}.reason_line(),
        "no active node exists in the job's cell"
    );
    assert!(
        QueueAdmissionBlocker::MissingHold {
            key: "arch".to_string(),
            required: "aarch64".to_string(),
        }
        .reason_line()
        .contains("arch=aarch64")
    );
    assert!(
        QueueAdmissionBlocker::InsufficientCapacity {
            resource: "tmpfs_mb".to_string(),
        }
        .reason_line()
        .contains("tmpfs_mb")
    );
    let label = QueueAdmissionBlocker::MissingLabel {
        label: "data:langlogic".to_string(),
    };
    assert!(label.reason_line().contains("data:langlogic"));
    assert_eq!(label.key_discriminator(), "missing_label:data:langlogic");
    // The alert key discriminator keeps distinct blockers apart.
    let key_ctx = context.key_discriminator();
    let key_runtime = QueueAdmissionBlocker::MissingVersionCapability {
        capability: "agent-runtime".to_string(),
        required: "2".to_string(),
    }
    .key_discriminator();
    assert_ne!(key_ctx, key_runtime);
    assert!(key_ctx.contains("context-pack=1"));
}

/// Against a real ledger: a zero-attempt agent job past its deadline carrying a
/// context pack, with the only active node omitting `context-pack=1`, makes
/// [`queue_admission_watch`] fire exactly one deduped
/// `remote_queue_admission_blocked` alert whose text names the missing
/// capability. A second pass does not duplicate the alert.
#[test]
fn queue_admission_watch_fires_one_deduped_context_pack_alert() {
    let schema = TestSchema::new("aj_a4_queue_block");
    let store = PostgresStore::connect_in_schema_with_options(
        schema.url(),
        &schema,
        &test_connect_options(),
    )
    .expect("connect to the test schema");

    // The live T10/T14 fleet shape: runtime 2 + jail + engine pool, but no
    // context-pack version.
    let spec = json!({
        "v": 1, "name": "a4old", "cell_id": "c0",
        "labels": ["sandbox:namespace"],
        "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
        "capacities_total": {"gate_sandbox": 12, "agent_claude": 8},
        "tmpfs_budget_mb": 1_048_576, "holds": {},
        "versions": {"spawn-hc": "0.4.1", "agent-runtime": "2",
                     "agent-jail": "bwrap 0.9.0"}
    });
    let token = [71_u8; 32];
    let pubkey = [171_u8; 32];
    store
        .node_enroll_token("a4old", None, &token, 600_000)
        .expect("a token");
    let enrolled = store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: BOOT,
                spec_sha256: SPEC_SHA,
                spec: &spec,
            },
            |answer| answer["ok"] == true,
        )
        .expect("enroll the old node");
    assert!(enrolled.committed, "{}", enrolled.answer);

    // queue_wait_ms = 1 makes queue_deadline_ms already past by the time the
    // watch reads the ledger; the job is Queued with attempts = 0. The
    // context_digest pairs with one context_pack artifact as the enqueue
    // validator requires.
    let ctx_digest = format!("sha256:{}", "0".repeat(64));
    let job = RemoteJobSpec {
        job_id: "a4-watch-ctx-001".to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(42),
        spec: json!({
            "timeout_s": 14_400,
            "inputs": {
                "engine": "claude",
                "terminal": "a4-watch-ctx-001",
                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                "prompt_mode": "oneshot",
                "context_digest": ctx_digest,
            },
            "artifact_urls": [{
                "role": "context_pack",
                "digest": ctx_digest,
                "size": 4096,
                "url": "https://example.invalid/a4-context.pack",
            }],
        }),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            ("agent_claude".to_string(), 1),
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: Some(1),
        attended_on: None,
        required_labels: Vec::new(),
    };
    store
        .remote_job_enqueue(&job)
        .expect("enqueue the blocked context job");

    queue_admission_watch(&store);
    let alerts = store
        .alert_rows_of(&["remote_queue_admission_blocked"])
        .expect("the blocker alert row");
    assert_eq!(alerts.len(), 1, "one blocker alert: {alerts:?}");
    let blob = serde_json::to_string(&alerts).expect("alert rows json");
    assert!(
        blob.contains("context-pack") && blob.contains("\"1\""),
        "the alert names context-pack=1: {blob}"
    );
    assert!(blob.contains("a4-watch-ctx-001"));

    // A second pass hits the per-key dedup (`alert was already fired`).
    queue_admission_watch(&store);
    let alerts_again = store
        .alert_rows_of(&["remote_queue_admission_blocked"])
        .expect("the blocker alert row after a second pass");
    assert_eq!(
        alerts_again.len(),
        1,
        "the same blocker alert is not duplicated"
    );
}

/// Enroll an agent node with an arbitrary `spec` and return its node id.
fn enroll_queue_node(store: &PostgresStore, name: &str, seed: u8, spec: &Value) -> String {
    let token = [seed; 32];
    let pubkey = [seed.wrapping_add(100); 32];
    store
        .node_enroll_token(name, None, &token, 600_000)
        .expect("a token");
    store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: BOOT,
                spec_sha256: SPEC_SHA,
                spec,
            },
            |answer| answer["ok"] == true,
        )
        .expect("enroll the node")
        .answer["node_id"]
        .as_str()
        .expect("a node id")
        .to_string()
}

/// A fully placeable expired job reports `ready`; the watch must skip it and
/// never raise a false `remote_queue_admission_blocked` alert.
#[test]
fn queue_admission_watch_skips_ready_blocker_without_alert() {
    let schema = TestSchema::new("aj_a4_queue_ready");
    let store = PostgresStore::connect_in_schema_with_options(
        schema.url(),
        &schema,
        &test_connect_options(),
    )
    .expect("connect to the test schema");
    let node = enroll_named(&store, "rdy", 71);
    let beat = store
        .node_gw_beat(&node, BOOT, 1, &agent_beat(), |_| true)
        .expect("the idle beat");
    assert_eq!(beat.answer["ok"], true);

    let job = RemoteJobSpec {
        job_id: "a4-ready-watch-001".to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(45),
        spec: json!({
            "timeout_s": 14_400,
            "inputs": {
                "engine": "claude",
                "terminal": "a4-ready-watch-001",
                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                "prompt_mode": "oneshot",
            },
        }),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            ("agent_claude".to_string(), 1),
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: Some(1),
        attended_on: None,
        required_labels: Vec::new(),
    };
    store
        .remote_job_enqueue(&job)
        .expect("enqueue the ready job");

    queue_admission_watch(&store);
    let alerts = store
        .alert_rows_of(&["remote_queue_admission_blocked"])
        .expect("the blocker alert query");
    assert!(alerts.is_empty(), "a ready job must not alert: {alerts:?}");
}

/// The excluded serving node is ignored; the eligible node's engine_models
/// mismatch makes the watch fire exactly one `engine_model` blocker alert.
#[test]
fn queue_admission_watch_fires_engine_model_blocker_for_excluded_case() {
    let schema = TestSchema::new("aj_a4_queue_model");
    let store = PostgresStore::connect_in_schema_with_options(
        schema.url(),
        &schema,
        &test_connect_options(),
    )
    .expect("connect to the test schema");

    let serves = json!({
        "v": 1, "name": "emgood", "cell_id": "c0",
        "labels": ["sandbox:namespace"],
        "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
        "capacities_total": {"gate_sandbox": 12, "agent_claude": 8, "agent_agy": 4},
        "tmpfs_budget_mb": 1_048_576, "holds": {},
        "versions": {"spawn-hc": "0.4.1", "agent-runtime": "2",
                     "agent-jail": "bwrap 0.9.0", "context-pack": "1"},
        "engine_models": {"agy": ["agy-model-x"]}
    });
    let good = enroll_queue_node(&store, "emgood", 72, &serves);

    let mut mismatches = serves.clone();
    mismatches["name"] = json!("embad");
    mismatches["engine_models"] = json!({"agy": ["agy-model-other"]});
    enroll_queue_node(&store, "embad", 73, &mismatches);

    let job = RemoteJobSpec {
        job_id: "a4-em-watch-001".to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(46),
        spec: json!({
            "timeout_s": 14_400,
            "inputs": {
                "engine": "agy",
                "model": "agy-model-x",
                "terminal": "a4-em-watch-001",
                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                "prompt_mode": "oneshot",
            },
        }),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            ("agent_agy".to_string(), 1),
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: Some(1),
        attended_on: None,
        required_labels: Vec::new(),
    };
    store
        .remote_job_enqueue(&job)
        .expect("enqueue the agy model job");

    let mut client =
        postgres::Client::connect(schema.url(), postgres::NoTls).expect("an admin client");
    client
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .expect("the test schema");
    client
        .execute(
            "update spawn_remote_jobs \
                set queue_deadline_ms = spawn_now_ms() - 1, \
                    excluded_nodes = array[$1::text] \
              where job_id = $2",
            &[&good, &"a4-em-watch-001"],
        )
        .expect("exclude the serving node and expire");

    queue_admission_watch(&store);
    let alerts = store
        .alert_rows_of(&["remote_queue_admission_blocked"])
        .expect("the blocker alert row");
    assert_eq!(
        alerts.len(),
        1,
        "exactly one engine-model alert: {alerts:?}"
    );
    let blob = serde_json::to_string(&alerts).expect("alert json");
    assert!(blob.contains("a4-em-watch-001"), "{blob}");
    assert!(blob.contains("engine_model"), "{blob}");
    assert!(blob.contains("agy/agy-model-x"), "{blob}");

    // A second pass is deduped and does not add a row.
    queue_admission_watch(&store);
    let again = store
        .alert_rows_of(&["remote_queue_admission_blocked"])
        .expect("alerts after re-pass");
    assert_eq!(again.len(), 1, "the alert is deduped: {again:?}");
}

#[test]
fn queue_blocker_report_handles_null_missing_and_present_detail() {
    let base = json!({
        "job_id": "agent-null-detail-001",
        "task_id": 77,
        "mission_id": 4,
        "cell_id": "c0",
        "attempts": 0,
        "queue_deadline_ms": 12345,
        "now_ms": 12399,
        "active_nodes": 1,
        "runnable_nodes": 0,
        "blocker": {
            "kind": "missing_version_capability",
            "capability": "context-pack",
            "required": "1"
        }
    });

    let mut with_null = base.clone();
    with_null["detail"] = json!(null);
    let parsed_null: QueueBlockerReport =
        serde_json::from_value(with_null).expect("null detail must deserialize");
    assert_eq!(parsed_null.detail, None);
    let blocker =
        QueueAdmissionBlocker::from_report_value(&parsed_null.blocker).expect("blocker parses");
    let text_null = format_queue_blocker_text("task #77", &parsed_null, &blocker);
    assert!(
        text_null.ends_with('.'),
        "null detail must omit trailing space/null: {text_null:?}"
    );

    let parsed_omitted: QueueBlockerReport =
        serde_json::from_value(base.clone()).expect("omitted detail must deserialize");
    assert_eq!(parsed_omitted.detail, None);

    let mut with_detail = base;
    with_detail["detail"] = json!("node n252 lacks context-pack");
    let parsed_detail: QueueBlockerReport =
        serde_json::from_value(with_detail).expect("string detail must deserialize");
    assert_eq!(
        parsed_detail.detail.as_deref(),
        Some("node n252 lacks context-pack")
    );
    let text_detail = format_queue_blocker_text("task #77", &parsed_detail, &blocker);
    assert!(
        text_detail.ends_with(". node n252 lacks context-pack"),
        "present detail must append after period: {text_detail:?}"
    );
}

struct LineageFixture {
    _dir: Scratch,
    seed_s: String,
    source_s: String,
    root: PathBuf,
    artifacts_s: String,
    results_s: String,
    main_sha: String,
    same_sha: String,
    orphan_sha: String,
}

impl LineageFixture {
    fn new() -> Self {
        let dir = Scratch::new("unrelated_lineage");
        let seed = dir.0.join("seed");
        let source = dir.0.join("source.git");
        let root = dir.0.join("host");
        let artifacts = dir.0.join("artifacts");
        let results = dir.0.join("results");
        for p in [&seed, &artifacts, &results] {
            std::fs::create_dir_all(p).expect("dir");
        }
        std::fs::write(results.join(crate::integrate::REMOTE_SPOOL_LOCK), b"").expect("lock");
        let seed_s = seed.to_string_lossy().to_string();
        let source_s = source.to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed_s]);
        std::fs::write(seed.join("README.md"), "clean main\n").expect("write");
        commit_in(&seed_s, "clean main");
        let main_sha = git(&["-C", &seed_s, "rev-parse", "HEAD"]);
        git(&["-C", &seed_s, "checkout", "-q", "-b", "same-hist"]);
        std::fs::write(seed.join("same.txt"), "same\n").expect("write");
        commit_in(&seed_s, "same history");
        let same_sha = git(&["-C", &seed_s, "rev-parse", "HEAD"]);
        git(&[
            "-C",
            &seed_s,
            "checkout",
            "-q",
            "--orphan",
            "pre-clean-slate",
        ]);
        git(&["-C", &seed_s, "rm", "-rf", "--quiet", "."]);
        std::fs::write(seed.join("old.txt"), "old history\n").expect("write");
        commit_in(&seed_s, "orphan");
        let orphan_sha = git(&["-C", &seed_s, "rev-parse", "HEAD"]);
        git(&["init", "-q", "--bare", &source_s]);
        git(&[
            "-C",
            &seed_s,
            "push",
            "-q",
            &source_s,
            &format!("{main_sha}:refs/heads/main"),
        ]);
        Self {
            _dir: dir,
            seed_s,
            source_s,
            root,
            artifacts_s: artifacts.to_string_lossy().to_string(),
            results_s: results.to_string_lossy().to_string(),
            main_sha,
            same_sha,
            orphan_sha,
        }
    }

    fn lookup(&self) -> impl Fn(&str) -> Option<String> + 'static {
        let artifacts = self.artifacts_s.clone();
        let results = self.results_s.clone();
        move |name: &str| match name {
            "SPAWN_NODE_ARTIFACTS" => Some(artifacts.clone()),
            "SPAWN_NODE_RESULTS" => Some(results.clone()),
            _ => None,
        }
    }
}

#[test]
fn publish_agent_base_ignores_unrelated_tip_and_returned_but_refuses_same_history_loss() {
    let fx = LineageFixture::new();
    let lookup = fx.lookup();
    let agent = "w";
    let branch_ref = format!("refs/heads/spawn/{agent}");
    let push_branch = |sha: &str| {
        git(&[
            "-C",
            &fx.seed_s,
            "push",
            "-q",
            "--force",
            &fx.source_s,
            &format!("{sha}:{branch_ref}"),
        ]);
    };

    push_branch(&fx.same_sha);
    let same_base =
        crate::integrate::publish_agent_base(&fx.root, &fx.source_s, agent, false, None, &lookup)
            .expect("same-history unmerged tip");
    assert_eq!(same_base.base, fx.same_sha);

    push_branch(&fx.orphan_sha);
    let mirror = crate::sources::ensure_mirror(&fx.root, Some(&fx.source_s)).expect("mirror");
    let mirror_s = mirror.to_string_lossy().to_string();

    let clean = crate::integrate::publish_agent_base(
        &fx.root,
        &fx.source_s,
        agent,
        false,
        Some(&fx.orphan_sha),
        &lookup,
    )
    .expect("orphan tip and orphan returned must not deadlock main");
    assert_eq!(clean.base, fx.main_sha);

    let absent = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(
        commit_lineage(&mirror_s, &fx.same_sha, &fx.main_sha),
        Ok(CommitLineage::Shared {})
    );
    assert_eq!(
        commit_lineage(&mirror_s, &fx.orphan_sha, &fx.main_sha),
        Ok(CommitLineage::Unrelated {})
    );
    assert_eq!(
        commit_lineage(&mirror_s, absent, &fx.main_sha),
        Ok(CommitLineage::Absent {})
    );
    assert_eq!(
        shares_common_ancestor(&mirror_s, &fx.same_sha, &fx.main_sha),
        Ok(true)
    );
    assert_eq!(
        shares_common_ancestor(&mirror_s, &fx.orphan_sha, &fx.main_sha),
        Ok(false)
    );
    assert_eq!(
        shares_common_ancestor(&mirror_s, absent, &fx.main_sha),
        Ok(false)
    );

    let absent_ok = crate::integrate::publish_agent_base(
        &fx.root,
        &fx.source_s,
        agent,
        false,
        Some(absent),
        &lookup,
    )
    .expect("absent returned commit should not block clean main");
    assert_eq!(absent_ok.base, fx.main_sha);

    git(&["--git-dir", &fx.source_s, "update-ref", "-d", &branch_ref]);
    let Err(refused) = crate::integrate::publish_agent_base(
        &fx.root,
        &fx.source_s,
        agent,
        false,
        Some(&fx.same_sha),
        &lookup,
    ) else {
        panic!("same-history missing return must still refuse");
    };
    assert!(
        refused.contains("lacks its work returned from a node"),
        "{refused}"
    );
}

/// An unrelated pre-clean-slate branch tip is never simply overwritten: the
/// old commit is published to its dedicated archive ref first, and only then
/// does a lease naming that exact tip replace the agent's branch.
#[test]
fn push_head_replaces_unrelated_orphan_after_archiving() {
    let fx = LineageFixture::new();
    let agent = "w";
    let branch = format!("refs/heads/spawn/{agent}");
    git(&[
        "-C",
        &fx.seed_s,
        "push",
        "-q",
        "--force",
        &fx.source_s,
        &format!("{}:{branch}", fx.orphan_sha),
    ]);
    let mirror = crate::sources::ensure_mirror(&fx.root, Some(&fx.source_s)).expect("mirror");
    let mirror_s = mirror.to_string_lossy().to_string();
    let scratch = format!("{RETURNS_REF}/{JOB}");
    git(&[
        "-C",
        &fx.seed_s,
        "push",
        "-q",
        &mirror_s,
        &format!("{}:{scratch}", fx.same_sha),
    ]);

    let pushed = push_head(
        &mirror,
        &fx.source_s,
        JOB,
        agent,
        Some(&fx.main_sha),
        &fx.same_sha,
        Some(&scratch),
    );
    assert_eq!(pushed, Pushing::Landed, "{pushed:?}");
    assert_eq!(
        git(&["--git-dir", &fx.source_s, "rev-parse", &branch]),
        fx.same_sha
    );
    let archive = format!(
        "refs/archive/unrelated-replaced/spawn/{agent}-{}",
        &fx.orphan_sha[..12]
    );
    assert_eq!(
        git(&["--git-dir", &fx.source_s, "rev-parse", &archive]),
        fx.orphan_sha,
        "the replaced history remains reachable"
    );
    assert!(
        crate::sources::test_git(&[
            "--git-dir",
            &mirror_s,
            "rev-parse",
            "--verify",
            &format!("{scratch}.tip"),
        ])
        .is_err(),
        "the branch probe's scratch tip is removed"
    );
}

/// Divergence inside one history is still a person's decision: no archive and
/// no force-with-lease replacement, just the existing dead non-fast-forward.
#[test]
fn push_head_still_refuses_same_history_divergence() {
    let fx = LineageFixture::new();
    let agent = "w";
    let branch = format!("refs/heads/spawn/{agent}");
    git(&[
        "-C",
        &fx.seed_s,
        "push",
        "-q",
        "--force",
        &fx.source_s,
        &format!("{}:{branch}", fx.same_sha),
    ]);
    git(&[
        "-C",
        &fx.seed_s,
        "checkout",
        "-q",
        "-b",
        "returned-divergence",
        &fx.main_sha,
    ]);
    std::fs::write(Path::new(&fx.seed_s).join("returned.txt"), "returned\n").expect("write");
    commit_in(&fx.seed_s, "returned divergence");
    let returned = git(&["-C", &fx.seed_s, "rev-parse", "HEAD"]);
    let mirror = crate::sources::ensure_mirror(&fx.root, Some(&fx.source_s)).expect("mirror");
    let mirror_s = mirror.to_string_lossy().to_string();
    let scratch = format!("{RETURNS_REF}/{JOB}");
    git(&[
        "-C",
        &fx.seed_s,
        "push",
        "-q",
        &mirror_s,
        &format!("{returned}:{scratch}"),
    ]);

    let pushed = push_head(
        &mirror,
        &fx.source_s,
        JOB,
        agent,
        Some(&fx.main_sha),
        &returned,
        Some(&scratch),
    );
    assert!(
        matches!(&pushed, Pushing::Diverged(failure) if failure.evidence == "non_fast_forward"),
        "{pushed:?}"
    );
    assert_eq!(
        git(&["--git-dir", &fx.source_s, "rev-parse", &branch]),
        fx.same_sha,
        "same-history divergence is not replaced"
    );
    assert_eq!(
        git(&[
            "--git-dir",
            &fx.source_s,
            "for-each-ref",
            "--format=%(refname)",
            "refs/archive/unrelated-replaced/spawn/",
        ]),
        "",
        "nothing was archived because no replacement was attempted"
    );
}

#[test]
fn handoff_footer_documents_exact_evidence_schema_parseable_as_draft() {
    use spawn_core::coord::{EvidenceRef, HandoffDraft, Outcome};

    assert!(
        HANDOFF_FOOTER.len() < MAX_PROMPT_BYTES,
        "footer {} >= {MAX_PROMPT_BYTES}",
        HANDOFF_FOOTER.len()
    );
    for expected in [
        "\"type\": \"done\"",
        "\"type\": \"blob\"",
        "\"type\": \"test\"",
        "\"type\": \"check\"",
        "\"artifacts\": [\"<file>\"]",
        "\"open\": []",
        "`digests[\"contract.json\"]`",
        "`sha256:` prefix included (\"sha256:<64 hex>\")",
        "\"summary\" is at most 2048 UTF-8 bytes",
        "each \"claim\" at most 300 UTF-8 bytes",
        "never a string",
        "{\"type\": \"decision\", \"question\": \"...\"}",
        "{\"type\": \"environment\", \"what\": \"...\"}",
        "{\"type\": \"dependency\", \"task\": <id>}",
        "{\"type\": \"lease\", \"paths\": [\"<path>\"]}",
        "{\"type\": \"infeasible\", \"why\": \"...\"}",
    ] {
        assert!(
            HANDOFF_FOOTER.contains(expected),
            "missing {expected} in {HANDOFF_FOOTER}"
        );
    }

    let sample = json!({
        "contract": format!("sha256:{}", "a".repeat(64)),
        "outcome": {"type": "done"},
        "summary": "Updated schema prompts and hydrated returned commits.",
        "facts": [
            {"claim": "source updated", "evidence": {"type": "blob", "path": "src/lib.rs"}},
            {"claim": "unit test passes", "evidence": {"type": "test", "name": "schema_ok", "passed": true}},
            {"claim": "clippy clean", "evidence": {"type": "check", "name": "clippy", "passed": true}}
        ],
        "artifacts": ["src/lib.rs"],
        "open": []
    })
    .to_string();
    let draft: HandoffDraft = serde_json::from_str(&sample).expect("parse HandoffDraft");
    assert_eq!(draft.outcome, Outcome::Done {});
    assert_eq!(draft.facts.len(), 3);
    assert!(matches!(draft.facts[0].evidence, EvidenceRef::Blob { .. }));
    assert!(matches!(
        draft.facts[1].evidence,
        EvidenceRef::Test { passed: true, .. }
    ));
    assert!(matches!(
        draft.facts[2].evidence,
        EvidenceRef::Check { passed: true, .. }
    ));

    let blocked: Outcome = serde_json::from_value(json!({
        "type": "blocked",
        "on": [{"type": "environment", "what": "missing tool"}]
    }))
    .expect("parse blocked outcome");
    assert!(matches!(blocked, Outcome::Blocked { .. }));
    let failed: Outcome = serde_json::from_value(json!({
        "type": "failed",
        "failure": {"type": "budget"}
    }))
    .expect("parse failed outcome");
    assert!(matches!(failed, Outcome::Failed { .. }));
    // The caps the footer states are the draft's: one byte over is refused.
    let mut over = serde_json::from_str::<serde_json::Value>(&sample).expect("json");
    over["summary"] = json!("s".repeat(2049));
    assert!(serde_json::from_value::<HandoffDraft>(over.clone()).is_err());
    over["summary"] = json!("ok");
    over["facts"][0]["claim"] = json!("c".repeat(301));
    assert!(serde_json::from_value::<HandoffDraft>(over.clone()).is_err());
    over["facts"][0]["claim"] = json!("ok");
    over["open"] = json!(["a plain string"]);
    assert!(serde_json::from_value::<HandoffDraft>(over).is_err());
}

#[test]
fn hydrate_mirror_commit_snapshot_imports_commit_without_touching_main() {
    let world = World::new("hydrate_mirror_d6", "Fix the parser.");
    let mirror = world.mirror();
    let mirror_s = mirror.to_string_lossy().to_string();
    let (_base, head, _bundle) = world.work_with(&[("src/hydrated.rs", "pub fn ok() {}\n")]);
    let clone = world
        .dir
        .0
        .join("node-work-1")
        .to_string_lossy()
        .to_string();
    let reaching_ref = "refs/heads/spawn/w";
    git(&[
        "-C",
        &clone,
        "push",
        "-q",
        &mirror_s,
        &format!("{head}:{reaching_ref}"),
    ]);

    crate::sources::hydrate_mirror_commit_snapshot(
        &world.store,
        &world.root(),
        &mirror,
        &head,
        reaching_ref,
        probe_deadline(),
    )
    .expect("no-op without .spawn-cas marker");
    assert!(
        world
            .store
            .get_snapshot_by_oid(&head)
            .expect("query")
            .is_none(),
        "no snapshot written without initialized CAS"
    );
    let cas_dir = crate::config::D6RuntimeConfig::from_env()
        .expect("D6 config")
        .effective_cas_dir(&world.root());
    assert!(
        !cas_dir.join(spawn_cas::CAS_MARKER).exists(),
        "no-op never creates .spawn-cas"
    );

    let _ = spawn_cas::Store::open(&cas_dir).expect("init cas");
    crate::sources::hydrate_mirror_commit_snapshot(
        &world.store,
        &world.root(),
        &mirror,
        &head,
        reaching_ref,
        probe_deadline(),
    )
    .expect("hydrate commit into D6");

    let snap1 = world
        .store
        .get_snapshot_by_oid(&head)
        .expect("query")
        .expect("hydrated snapshot row");
    let cas = spawn_host::CasMerkleStore::open(&cas_dir).expect("open cas");
    let tree =
        crate::deliver::D6Tree::of_commit(&cas, &world.store, &head).expect("D6Tree::of_commit");
    assert_eq!(tree.root().to_string(), snap1.tree);
    assert!(cas.read_tree_cached(tree.root()).is_ok());

    assert!(
        world
            .store
            .list_refs(Some(&mirror_s))
            .expect("list refs")
            .is_empty(),
        "refs/heads/main D6 ref stays absent/untouched"
    );

    crate::sources::hydrate_mirror_commit_snapshot(
        &world.store,
        &world.root(),
        &mirror,
        &head,
        reaching_ref,
        probe_deadline(),
    )
    .expect("idempotent repeat call");
    let snap2 = world
        .store
        .get_snapshot_by_oid(&head)
        .expect("query")
        .expect("hydrated snapshot row");
    assert_eq!(snap2.id, snap1.id);
    assert!(
        world
            .store
            .list_refs(Some(&mirror_s))
            .expect("list refs")
            .is_empty()
    );
}

fn enroll_named(store: &PostgresStore, name: &str, seed: u8) -> String {
    let spec = json!({"v": 1, "name": name, "cell_id": "c0", "labels": ["sandbox:namespace"],
                      "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
                      "capacities_total": {"gate_sandbox": 12, "agent_claude": 8},
                      "tmpfs_budget_mb": 1_048_576, "holds": {},
                      "versions": {"spawn-hc": "0.4.1", "agent-runtime": "2",
                                   "agent-jail": "bwrap 0.9.0", "context-pack": "1"}});
    let (token, pubkey) = ([seed; 32], [seed.wrapping_add(100); 32]);
    store
        .node_enroll_token(name, None, &token, 600_000)
        .expect("token");
    store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: BOOT,
                spec_sha256: SPEC_SHA,
                spec: &spec,
            },
            |answer| answer["ok"] == true,
        )
        .expect("enroll")
        .answer["node_id"]
        .as_str()
        .expect("node_id")
        .to_string()
}

/// Failed zero-work runs fault and requeue on another node, then escalate via
/// two-node poison detection to `dead_letter` with a runnable restart command.
#[test]
fn failed_zero_work_runs_requeue_then_poison_dead_letter_with_restart_command() {
    let world = World::new("zero_work_poison", "Fix the parser.");
    let node2 = enroll_named(&world.store, "n253", 37);
    let said = world.dispatch().expect("dispatched");
    let job = said["remote_job"].as_str().expect("job").to_string();
    let base = said["base"].as_str().expect("base").to_string();

    let (leased1, epoch1, _) = world.lease();
    assert_eq!(leased1, job);
    let (mut meta1, log1) = meta(&job, epoch1, Some(agent_return(&base, &base, &[], "")));
    meta1.exit_code = Some(1);
    world.finish(&meta1, &log1, &[]);
    let first = world.collect();
    assert!(matches!(
        first.as_slice(),
        [(id, Collected::Faulted { failure, next: Some(FaultNext::Queued) })]
            if id == &job && failure.evidence == "agent_failed_no_work"
    ));

    let answer2 = world
        .store
        .node_gw_beat(&node2, BOOT, 1, &agent_beat(), |_| true)
        .expect("beat 2")
        .answer;
    let epoch2 = answer2["grants"][0]["lease_epoch"]
        .as_i64()
        .expect("epoch2");
    let (mut meta2, log2) = meta(&job, epoch2, Some(agent_return(&base, &base, &[], "")));
    meta2.exit_code = Some(1);
    let result2 = world.stage(&meta2, &log2, &[]);
    world
        .store
        .node_gw_result(&node2, &job, epoch2, &result2, |_| true)
        .expect("result 2");
    let second = world.collect();
    assert!(matches!(
        second.as_slice(),
        [(id, Collected::Faulted { next: Some(FaultNext::DeadLetter), .. })] if id == &job
    ));
    let alerts = world.dead_alerts(&job);
    assert_eq!(alerts.len(), 1);
    assert_eq!(
        alerts[0]["evidence"]["command"],
        json!(format!(
            "spawn task restart --id {} --reason 'remote agent dead-lettered'",
            world.task
        ))
    );
}

/// Attended refusal fires `remote_agent_unreported` with restart command, and
/// `task_restart` + `reconcile_dead_letter_alerts` auto-clear it cleanly; also
/// verifies cap-exhausted bounce fallback and cancelled-task no-op behavior.
#[test]
fn refused_report_attended_cap_and_terminal_paths_and_reconcile() {
    let world = World::new("refused_attended", "Fix the parser.");
    world.contract(&[dir_lease("src")], true);
    let attended = Remote {
        attended_on: Some("n252".to_string()),
        ..world.remote()
    };
    let said = dispatch(
        &world.store,
        &world.root(),
        &attended,
        &world.lookup(),
        DispatchMode::Manual,
    )
    .expect("attended dispatch");
    let job = said["remote_job"].as_str().expect("job").to_string();
    let (leased, epoch, _) = world.lease();
    assert_eq!(leased, job);
    let (base, head, bundle) = world.work();
    let (meta1, log1) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, "done")),
    );
    world.finish(&meta1, &log1, &bundle);
    let res = world.collect();
    assert!(matches!(res.as_slice(), [(id, Collected::Unclaimed(_))] if id == &job));
    assert_eq!(world.facts().state, "delivered");
    let key = format!("remote_agent_unreported:{job}");
    let fired = world
        .records("alert.fired")
        .into_iter()
        .find(|r| r["key"] == key.as_str())
        .expect("alert fired");
    assert_eq!(
        fired["evidence"]["command"],
        json!(format!(
            "spawn task restart --id {} --reason 'remote report refused'",
            world.task
        ))
    );
    assert_eq!(reconcile_dead_letter_alerts(&world.store), 0);
    let restarted = world
        .store
        .task_restart(world.task, Some("remote report refused"))
        .expect("completed remote job restarts");
    assert_eq!(restarted["redispatch"], true);
    assert_eq!(reconcile_dead_letter_alerts(&world.store), 1);

    // At auto-revision cap, unattended refusal fires alert instead of bouncing.
    let cap_world = World::new("refused_at_cap", "Fix the parser.");
    cap_world.contract(&[dir_lease("src")], true);
    cap_world
        .admin()
        .execute(
            "update mission_tasks set revisions = $1 where id = $2",
            &[&MAX_AUTO_REMOTE_REVISIONS, &cap_world.task],
        )
        .expect("set revisions at cap");
    let (cap_job, _, _) = cap_world.complete_delivery();
    let _ = cap_world.collect();
    assert_eq!(cap_world.facts().state, "delivered");
    assert_eq!(cap_world.facts().revisions, MAX_AUTO_REMOTE_REVISIONS);
    assert!(
        cap_world
            .records("alert.fired")
            .iter()
            .any(|r| r["key"] == format!("remote_agent_unreported:{cap_job}"))
    );

    // Terminal task never bounces and fires zero unreported alerts.
    let term = World::new("refused_terminal", "Fix the parser.");
    term.store.task_cancel(term.task).expect("cancel");
    let outcome = term
        .store
        .task_remote_report_refused(
            term.task,
            "agent-none",
            "late",
            MAX_AUTO_REMOTE_REVISIONS,
            true,
            "draft_only",
        )
        .expect("outcome");
    assert_eq!(
        outcome,
        RemoteReportRefusedOutcome::Terminal {
            state: "cancelled".to_string()
        }
    );
    assert!(term.records("alert.fired").is_empty());
}

/// `reconcile_dead_letter_alerts` auto-clears stale
/// `remote_queue_admission_blocked` alerts once the blocker clears or job moves.
#[test]
fn queue_admission_blocked_alert_reconciles_when_blocker_resolves() {
    let schema = TestSchema::new("aj_reconcile_qblock");
    let store = PostgresStore::connect_in_schema_with_options(
        schema.url(),
        &schema,
        &test_connect_options(),
    )
    .expect("connect");
    let spec = json!({"v": 1, "name": "nold", "cell_id": "c0", "labels": ["sandbox:namespace"],
                      "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
                      "capacities_total": {"gate_sandbox": 12, "agent_claude": 8},
                      "tmpfs_budget_mb": 1_048_576, "holds": {},
                      "versions": {"spawn-hc": "0.4.1", "agent-runtime": "2",
                                   "agent-jail": "bwrap 0.9.0"}});
    let (token, pubkey) = ([72_u8; 32], [172_u8; 32]);
    store
        .node_enroll_token("nold", None, &token, 600_000)
        .expect("token");
    store
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: BOOT,
                spec_sha256: SPEC_SHA,
                spec: &spec,
            },
            |a| a["ok"] == true,
        )
        .expect("enroll");
    let ctx_digest = format!("sha256:{}", "0".repeat(64));
    let job = RemoteJobSpec {
        job_id: "a4-reconcile-ctx-001".to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"timeout_s": 14_400, "inputs": {"engine": "claude",
                     "terminal": "a4-reconcile-ctx-001",
                     "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                     "prompt_mode": "oneshot", "context_digest": ctx_digest},
                     "artifact_urls": [{"role": "context_pack", "digest": ctx_digest,
                     "size": 4096, "url": "https://example.invalid/ctx.pack"}]}),
        requires: BTreeMap::new(),
        cost: BTreeMap::from([
            ("agent_claude".to_string(), 1),
            ("tmpfs_mb".to_string(), 32_768),
        ]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: Some(1),
        attended_on: None,
        required_labels: Vec::new(),
    };
    store.remote_job_enqueue(&job).expect("enqueue");
    assert_eq!(reconcile_dead_letter_alerts(&store), 0);
    assert_eq!(
        store
            .alert_rows_of(&["remote_queue_admission_blocked"])
            .expect("rows")
            .len(),
        1
    );
    // Once a capable node joins and beats ready, the job is leased and reconciliation clears the alert.
    let node2 = enroll_named(&store, "nnew", 73);
    store
        .node_gw_beat(&node2, BOOT, 1, &agent_beat(), |_| true)
        .expect("beat");
    assert_eq!(reconcile_dead_letter_alerts(&store), 1);
    assert_eq!(reconcile_dead_letter_alerts(&store), 0);
    let open = store
        .alert_rows_of(&["remote_queue_admission_blocked"])
        .expect("rows")
        .into_iter()
        .filter(|row| row["state"] == "open")
        .count();
    assert_eq!(open, 0);
}

/// Register and onboard a preset as a person and the onboarding suite do.
fn preset(store: &PostgresStore, id: &str, engine: &str, model: &str, rank: u32) {
    store
        .grading_record(&json!({
            "type": "preset.registered", "preset_id": id, "engine_label": engine,
            "model_label": model, "model_profile": "default", "cost_rank": rank}))
        .expect("register");
    store
        .grading_record(&json!({
            "type": "preset.onboarded", "preset_id": id, "from_state": "unexamined",
            "to_state": "active", "to_grade": "l3", "passed": 3, "total": 3,
            "failed_cases": [], "suite": "evals/onboarding"}))
        .expect("onboard");
}

/// The task's routed columns as a degradation leaves them: `(preset,
/// engine, model label, model profile, state)`.
fn routed_row(world: &World, task: i64) -> (String, String, String, String, String) {
    let row = world
        .admin()
        .query_one(
            "select preset_id, engine, model_label, model, state
               from mission_tasks where id = $1",
            &[&task],
        )
        .expect("the task");
    (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4))
}

/// `preset`'s cooldown end, if it is cooling.
fn cooling(world: &World, preset: &str) -> Option<i64> {
    world
        .admin()
        .query_one(
            "select cooling_until_ms from grading_presets where preset_id = $1",
            &[&preset],
        )
        .expect("the preset")
        .get(0)
}

/// The enrolled node's host-fault strikes.
fn strikes(world: &World) -> i32 {
    world
        .admin()
        .query_one(
            "select host_fault_strikes from spawn_node_state where node_id = $1",
            &[&world.node],
        )
        .expect("the node")
        .get(0)
}

fn alerts(world: &World) -> i64 {
    world
        .admin()
        .query_one("select count(*) from spawn_alerts", &[])
        .expect("the alerts")
        .get(0)
}

/// A fresh mission of the world's source with one task routed at `l3` onto
/// `preset`, dispatched remotely, then completed at epoch 1 with a
/// `quota_exhausted` result carrying `retry_s`: `(task, job)`.
fn quota_job(world: &World, case: &str, preset: &str, retry_s: &str) -> (i64, String) {
    use spawn_core::grading::TaskDifficulty;
    use spawn_core::node_proto::json::OrderedMap;
    let mission = world
        .store
        .mission_add(case, &json!([world.source]), "human")
        .expect("a mission");
    let task = world
        .store
        .task_assign_routed(
            mission,
            "ephemeral",
            "q",
            "quota work",
            "default",
            false,
            false,
            TaskDifficulty::L3,
            Some(preset),
        )
        .expect("a routed task");
    let remote = Remote {
        task,
        engine: "agy".to_string(),
        model: Some("gemini-pro-orchestrator-neon".to_string()),
        attended_on: None,
        timeout_s: 600,
    };
    let said = dispatch(
        &world.store,
        &world.root(),
        &remote,
        &world.lookup(),
        DispatchMode::Manual,
    )
    .expect("delivered");
    let job = said["remote_job"].as_str().expect("a job").to_string();
    world
        .admin()
        .execute(
            "update spawn_remote_jobs
                set state = 'completed', lease_epoch = 1, node_id = $2,
                    result = jsonb_build_object('lease_epoch', 1)
              where job_id = $1",
            &[&job, &world.node],
        )
        .expect("completed");
    let (mut meta, log) = meta(&job, 1, None);
    meta.exit_code = None;
    meta.wrapper_error = Some(QUOTA_EXHAUSTED.to_string());
    meta.env = Some(OrderedMap(vec![(
        "quota_retry_after_s".to_string(),
        retry_s.to_string(),
    )]));
    world.stage(&meta, &log, &[]);
    (task, job)
}

#[test]
fn a_quota_exhausted_run_never_strikes_the_node() {
    let (mut meta, _) = meta(JOB, 1, None);
    change(QUOTA_EXHAUSTED, &mut meta, &mut Vec::new());
    meta.validate().expect("a result");
    let failure = ending(&meta).expect_err(QUOTA_EXHAUSTED);
    assert_eq!(
        (failure.evidence.as_str(), failure.strike, failure.next),
        (QUOTA_EXHAUSTED, false, FaultNext::DeadLetter),
        "the account's state, not the node's"
    );
}

#[test]
fn the_quota_retry_hint_is_the_engines_defaulted_and_bounded() {
    let hinted = |raw: &str| {
        let (mut meta, _) = meta(JOB, 1, None);
        meta.env = Some(spawn_core::node_proto::json::OrderedMap(vec![(
            "quota_retry_after_s".to_string(),
            raw.to_string(),
        )]));
        quota_retry_after_s(&meta)
    };
    let (defaulted, _) = meta(JOB, 1, None);
    assert_eq!(quota_retry_after_s(&defaulted), 1800);
    assert_eq!(hinted("600"), 600);
    assert_eq!(hinted("10"), 300, "never less than five minutes");
    assert_eq!(hinted("1000000"), 86_400, "never more than a day");
    assert_eq!(hinted("soon"), 1800, "a hint that is no number");
}

/// A quota-exhausted run cools its preset and degrades the task onto the
/// next sufficient one, in the same pass: the task moves to the fallback
/// preset's engine and model, a fresh remote job is queued, the node is not
/// struck and no dead-letter alert is raised.
#[test]
fn a_quota_exhausted_task_degrades_onto_the_next_sufficient_preset() {
    let world = World::new("quota_degrade", "Fix the parser.");
    preset(
        &world.store,
        "agy-l3-neon",
        "agy",
        "gemini-pro-orchestrator-neon",
        1,
    );
    preset(
        &world.store,
        "frontier-opus-5-5",
        "claude",
        "claude-opus-5-5",
        5,
    );
    let (task, job) = quota_job(&world, "quota fallback", "agy-l3-neon", "600");
    let now = crate::grading::now_ms();
    let collected = world.collect();
    let (_, outcome) = collected
        .iter()
        .find(|(id, _)| id == &job)
        .expect("the quota result is collected");
    let Collected::Faulted { failure, next } = outcome else {
        panic!("a fault: {outcome:?}");
    };
    assert_eq!(
        (failure.evidence.as_str(), failure.strike),
        (QUOTA_EXHAUSTED, false)
    );
    assert_eq!(*next, Some(FaultNext::DeadLetter), "the failed job");
    assert!(
        failure.reason.contains("frontier-opus-5-5"),
        "{}",
        failure.reason
    );
    // The task runs on the fallback preset, dispatched afresh.
    assert_eq!(
        routed_row(&world, task),
        (
            "frontier-opus-5-5".to_string(),
            "claude".to_string(),
            "claude-opus-5-5".to_string(),
            "default".to_string(),
            "delivered".to_string(),
        )
    );
    // The failing preset is cooling for the engine's hint, and the fresh job
    // runs on the fallback.
    let until = cooling(&world, "agy-l3-neon").expect("cooled");
    assert!(
        (now + 600_000..=crate::grading::now_ms() + 600_000).contains(&until),
        "{until}"
    );
    let queued = world.queued_agents();
    let [fresh] = queued.as_slice() else {
        panic!("one fresh job: {queued:?}");
    };
    assert_eq!(fresh.task_id, Some(task));
    assert_eq!(fresh.spec["inputs"]["engine"], "claude");
    assert_eq!(fresh.spec["inputs"]["model"], "claude-opus-5-5");
    // The failed job is settled, the node untouched by this account state.
    assert_eq!(
        world
            .store
            .remote_job(&job)
            .expect("the job")
            .expect("it")
            .state(),
        RemoteJobState::DeadLetter
    );
    assert_eq!(strikes(&world), 0);
    assert_eq!(alerts(&world), 0, "a task that moved on needs no alert");
    // A second pass collects nothing more: no loop.
    assert!(world.collect().is_empty());
}

/// With no other preset graded for the task, a quota-exhausted run cools
/// the failing preset and dead-letters with the quota alert, unstruck and
/// without looping on the same preset.
#[test]
fn a_quota_exhausted_task_with_no_fallback_dead_letters_once() {
    let world = World::new("quota_dead_letter", "Fix the parser.");
    preset(
        &world.store,
        "agy-l3-neon",
        "agy",
        "gemini-pro-orchestrator-neon",
        1,
    );
    let (task, job) = quota_job(&world, "quota alone", "agy-l3-neon", "300");
    let collected = world.collect();
    let (_, outcome) = collected
        .iter()
        .find(|(id, _)| id == &job)
        .expect("the quota result is collected");
    let Collected::Faulted { failure, next } = outcome else {
        panic!("a fault: {outcome:?}");
    };
    assert!(!failure.strike);
    assert_eq!(*next, Some(FaultNext::DeadLetter));
    // The task still waits, on the preset whose account ran out, which is
    // cooling now.
    assert_eq!(
        world
            .store
            .task_remote_facts(task)
            .expect("facts")
            .expect("it")["state"],
        "delivered"
    );
    assert!(cooling(&world, "agy-l3-neon").is_some());
    let alert = world
        .admin()
        .query_one(
            "select kind, evidence from spawn_alerts where key = $1",
            &[&format!("remote_agent_dead:{job}")],
        )
        .expect("the quota alert");
    assert_eq!(alert.get::<_, String>(0), "remote_agent_dead_letter");
    let evidence: Value = alert.get(1);
    assert!(
        evidence["reason"]
            .as_str()
            .expect("a reason")
            .contains("quota"),
        "{evidence}"
    );
    assert!(world.queued_agents().is_empty(), "no fresh job");
    assert_eq!(strikes(&world), 0);
    // Again: nothing new is queued, no second alert, no loop.
    assert!(world.collect().is_empty());
    assert_eq!(alerts(&world), 1);
    assert!(world.queued_agents().is_empty());
}

#[test]
fn resident_prose_reaches_only_the_next_resident_context() {
    let world = World::of_kind("resident_prose", "Check the parser.", "resident");
    let (job, epoch, (base, head, bundle)) = world.delivered_and_worked();
    let marker = "parser-canary-48e1";
    let (meta, log) = meta(
        &job,
        epoch,
        Some(agent_return(&base, &head, &bundle, marker)),
    );
    world.finish(&meta, &log, &bundle);
    assert!(matches!(
        world.collect().as_slice(),
        [(_, Collected::Reported { .. })]
    ));
    world
        .store
        .task_review(world.task, true, "verified", None)
        .expect("accept");
    for kind in ["resident", "ephemeral"] {
        let task = world
            .store
            .task_assign(
                world.facts().mission_id,
                kind,
                "w",
                "Recall the parser detail.",
                "default",
            )
            .expect("assign");
        let remote = Remote {
            task,
            ..world.remote()
        };
        let said = dispatch(
            &world.store,
            &world.root(),
            &remote,
            &world.lookup(),
            DispatchMode::Manual,
        )
        .expect("dispatch");
        let job = world.job(said["remote_job"].as_str().expect("job"));
        assert_eq!(job.spec["inputs"]["prompt_mode"], "oneshot");
        assert!(!job.spec.to_string().contains(marker));
        if kind == "resident" {
            let (_, archive) = packed(&world, &job);
            let members = crate::deliver::unpack(&archive).expect("pack");
            let brief = std::str::from_utf8(&members["brief.md"]).expect("brief");
            assert!(brief.contains(marker));
        } else {
            assert!(job.spec["inputs"]["context_digest"].is_null());
        }
    }
}

// ── Native session resume (`native-resume-claude`) ──────────────────────

const RESIDENT: &str = "agent_resident_langlogic";

/// A `native_resume_nodes` answer: `(node_id, capable)` pairs.
fn resume_nodes(nodes: &[(&str, bool)]) -> Value {
    Value::Array(
        nodes
            .iter()
            .map(|(node_id, capable)| json!({"node_id": node_id, "capable": capable}))
            .collect(),
    )
}

/// A `resident_native_job` answer: the job on `node`, its inputs and result.
fn resume_job(node: &str, model: Option<&str>, repo: &str, result: &Value) -> Value {
    json!({
        "node_id": node,
        "inputs": {"workspace": {"repo": repo}, "model": model},
        "result": result,
    })
}

/// A clean result whose candidate belongs to `scope` on `model`.
fn resume_result(scope: &str, model: &str) -> Value {
    json!({
        "exit_code": 0, "timed_out": false, "signal": null,
        "native_session": {
            "session_id": "0f6f0f7e-session",
            "content_sha256": format!("sha256:{}", "a".repeat(64)),
            "bytes": 4096, "engine": "claude", "model": model, "scope": scope,
            "job_id": "agent-111111111111-k3x9q2ma", "lease_epoch": 3,
        },
    })
}

#[test]
fn native_resume_rides_only_a_job_every_possible_node_advertises() {
    let remote = remote(None, Some(CHEAP));
    let scope = "mission:3/res:agent_resident_langlogic";
    let one = resume_nodes(&[("n1", true)]);
    assert_eq!(
        native_resume_input(3, RESIDENT, "spawn", &remote, &one, None),
        Some(json!({"scope": scope})),
        "one capable node: the scope alone starts a fresh session"
    );
    let both = resume_nodes(&[("n1", true), ("n2", true)]);
    assert_eq!(
        native_resume_input(3, RESIDENT, "spawn", &remote, &both, None),
        Some(json!({"scope": scope})),
        "every possible node is capable"
    );
    for (what, nodes) in [
        ("no possible node", resume_nodes(&[])),
        (
            "a possible node without the capability",
            resume_nodes(&[("n1", true), ("n2", false)]),
        ),
        (
            "the only possible node without it",
            resume_nodes(&[("n1", false)]),
        ),
    ] {
        assert_eq!(
            native_resume_input(3, RESIDENT, "spawn", &remote, &nodes, None),
            None,
            "{what}: nothing new is sent"
        );
    }
}

#[test]
fn only_an_unattended_claude_resident_carries_native_resume() {
    let nodes = resume_nodes(&[("n1", true)]);
    assert_eq!(
        native_resume_input(
            3,
            "agent_worker_main_1",
            "spawn",
            &remote(None, None),
            &nodes,
            None
        ),
        None,
        "a temp agent has no history to keep"
    );
    assert_eq!(
        native_resume_input(
            3,
            RESIDENT,
            "spawn",
            &remote(Some("mac24"), None),
            &nodes,
            None
        ),
        None,
        "an attended session resumes by its operator, not by scope"
    );
    let mut codex = remote(None, None);
    codex.engine = "codex".to_string();
    assert_eq!(
        native_resume_input(3, RESIDENT, "spawn", &codex, &nodes, None),
        None,
        "another engine has no such cache"
    );
}

#[test]
fn a_resident_resumes_the_previous_clean_session_of_its_one_node() {
    let remote = remote(None, Some(CHEAP));
    let scope = "mission:3/res:agent_resident_langlogic";
    let nodes = resume_nodes(&[("n1", true)]);
    let previous = resume_job("n1", Some(CHEAP), "spawn", &resume_result(scope, CHEAP));
    assert_eq!(
        native_resume_input(3, RESIDENT, "spawn", &remote, &nodes, Some(&previous)),
        Some(json!({
            "scope": scope,
            "session_id": "0f6f0f7e-session",
            "content_sha256": format!("sha256:{}", "a".repeat(64)),
            "source_job_id": "agent-111111111111-k3x9q2ma",
            "source_lease_epoch": 3,
        }))
    );
}

#[test]
fn a_changed_node_model_repo_or_scope_keeps_the_scope_alone() {
    let remote = remote(None, Some(CHEAP));
    let scope = "mission:3/res:agent_resident_langlogic";
    let nodes = resume_nodes(&[("n1", true)]);
    let cases = [
        (
            "another node",
            resume_job("n2", Some(CHEAP), "spawn", &resume_result(scope, CHEAP)),
        ),
        (
            "another model",
            resume_job(
                "n1",
                Some("claude-fable-5-2"),
                "spawn",
                &resume_result(scope, CHEAP),
            ),
        ),
        (
            "another repo",
            resume_job(
                "n1",
                Some(CHEAP),
                "spawn-node",
                &resume_result(scope, CHEAP),
            ),
        ),
        (
            "another scope",
            resume_job(
                "n1",
                Some(CHEAP),
                "spawn",
                &resume_result("mission:4/res:agent_resident_langlogic", CHEAP),
            ),
        ),
    ];
    for (what, previous) in cases {
        assert_eq!(
            native_resume_input(3, RESIDENT, "spawn", &remote, &nodes, Some(&previous)),
            Some(json!({"scope": scope})),
            "{what}: a fresh session, never the old ones"
        );
    }
}

#[test]
fn a_timed_out_or_abnormal_job_yields_no_session() {
    let remote = remote(None, Some(CHEAP));
    let scope = "mission:3/res:agent_resident_langlogic";
    let nodes = resume_nodes(&[("n1", true)]);
    let mut cases = Vec::new();
    let mut timed_out = resume_result(scope, CHEAP);
    timed_out["timed_out"] = json!(true);
    cases.push(("timed out", timed_out));
    let mut signalled = resume_result(scope, CHEAP);
    signalled["exit_code"] = Value::Null;
    signalled["signal"] = json!(15);
    cases.push(("killed by a signal", signalled));
    let mut failed = resume_result(scope, CHEAP);
    failed["exit_code"] = json!(1);
    cases.push(("a non-zero exit", failed));
    let mut wrapped = resume_result(scope, CHEAP);
    wrapped["wrapper_error"] = json!("sandbox_failed");
    cases.push(("a wrapper error", wrapped));
    let mut fenced = resume_result(scope, CHEAP);
    fenced["self_fenced"] = json!(true);
    cases.push(("a self-fenced run", fenced));
    for (what, result) in cases {
        let previous = resume_job("n1", Some(CHEAP), "spawn", &result);
        assert_eq!(
            native_resume_input(3, RESIDENT, "spawn", &remote, &nodes, Some(&previous)),
            Some(json!({"scope": scope})),
            "{what}: only a clean end is believed"
        );
    }
}

#[test]
fn a_candidate_the_node_rules_refuse_keeps_the_scope_alone() {
    let remote = remote(None, Some(CHEAP));
    let scope = "mission:3/res:agent_resident_langlogic";
    let nodes = resume_nodes(&[("n1", true)]);
    let candidate = |id: &str, digest: String| {
        let mut result = resume_result(scope, CHEAP);
        result["native_session"]["session_id"] = json!(id);
        result["native_session"]["content_sha256"] = json!(digest);
        result
    };
    let cases = [
        (".hidden", format!("sha256:{}", "a".repeat(64))),
        ("-x", format!("sha256:{}", "a".repeat(64))),
        ("_y", format!("sha256:{}", "a".repeat(64))),
        ("ok-1", format!("sha256:{}", "A".repeat(64))),
        ("ok-2", format!("sha256:{}", "g".repeat(64))),
        ("ok-3", format!("sha256:{}", "a".repeat(63))),
    ];
    for (id, digest) in cases {
        let previous = resume_job("n1", Some(CHEAP), "spawn", &candidate(id, digest));
        assert_eq!(
            native_resume_input(3, RESIDENT, "spawn", &remote, &nodes, Some(&previous)),
            Some(json!({"scope": scope})),
            "session_id {id:?}: a fresh session, never a refused delivery"
        );
    }
}

#[test]
fn a_delivery_carries_native_resume_into_the_job_inputs() {
    let artifacts = [baseline()];
    let labels = ["data:langlogic".to_string()];
    let native = json!({"scope": "mission:3/res:agent_resident_langlogic"});
    let job = job_spec(&Job {
        id: JOB,
        task: 7,
        mission: 3,
        repo: "spawn",
        base: BASE,
        prompt: "Fix the parser.",
        remote: &remote(None, Some(CHEAP)),
        artifacts: &artifacts,
        required_labels: &labels,
        native_resume: Some(native.clone()),
    });
    assert_eq!(job.spec["inputs"]["native_resume"], native);
    check_inputs(&job).expect("inputs a node takes");
    grant_of(&job).validate().expect("a grant a node takes");
    // A session without its transcript digest is no node's input.
    let mut broken = job.clone();
    broken.spec["inputs"]["native_resume"] = json!({"scope": "mission:3", "session_id": "s-1"});
    let refused = check_inputs(&broken).expect_err("a session is paired with its digest");
    assert!(refused.contains("native_resume"), "{refused}");
}
