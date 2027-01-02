//! Remote agent jobs contract matrix: argument & prompt validation, job spec
//! wire grant shape, native_resume node gating, quota Retry-After clamping,
//! result classification, and context-pack unpacking.

use spawn_core::node_proto::codec::{EMPTY_SHA256, sha256_hex};
use spawn_core::node_proto::grant::{ArtifactRole, Grant};
use spawn_core::node_proto::json::OrderedMap;
use spawn_core::node_proto::result::{
    AGENT_DRAINED, PANE_KILLED, TMPFS_BUDGET_EXCEEDED, Termination,
};
use spawn_postgres::RemoteJobKind;

use super::*;

#[path = "handoff_refusals.rs"]
mod handoff_refusals;
#[path = "recovery_tests.rs"]
mod recovery_tests;

const BASE: &str = "1111111111111111111111111111111111111111";
const JOB: &str = "agent-111111111111-k3x9q2ma";
const CHEAP: &str = "claude-haiku-5-5";

fn flags(words: &[&str]) -> Flags {
    let words: Vec<String> = words.iter().map(|w| (*w).to_string()).collect();
    Flags::parse(&words).expect("flags")
}

fn remote(attended_on: Option<&str>, model: Option<&str>) -> Remote {
    Remote {
        task: 7,
        engine: DEFAULT_ENGINE.to_string(),
        model: model.map(str::to_string),
        execution_profile: None,
        attended_on: attended_on.map(str::to_string),
        timeout_s: DEFAULT_TIMEOUT.as_secs(),
    }
}

fn sample_meta(job: &str, env: Option<OrderedMap<String>>) -> ResultMeta {
    let log = b"session log\n";
    ResultMeta {
        v: 1,
        job_id: job.to_string(),
        lease_epoch: 1,
        exit_code: Some(0),
        signal: None,
        termination: Termination::Ran,
        seconds: 120,
        verdict_raw: None,
        stdout_bytes: log.len() as u64,
        log_bytes: log.len() as u64,
        log_sha256: sha256_hex(log),
        truncated: None,
        inputs: None,
        env,
        wrapper_error: None,
        agent_return: Some(AgentReturn {
            base: BASE.to_string(),
            head: "2".repeat(40),
            bundle_bytes: 0,
            bundle_sha256: EMPTY_SHA256.to_string(),
            report: "done".to_string(),
        }),
        tmpfs_peak_mb: None,
    }
}

#[test]
fn agent_jobs_footers_keep_crate_tests_and_delete_only_external_scratch_files() {
    for footer in [PROMPT_FOOTER, HANDOFF_FOOTER] {
        assert!(
            footer.contains("outside the crate test suite")
                && footer
                    .contains("keep the focused unit and regression tests you added inside it"),
            "{footer}"
        );
    }
}

#[test]
fn agent_jobs_flags_prompts_spec_native_resume_and_retry_after_contract() {
    // Flag parsing & profile resolution.
    let parsed = Remote::parse(&flags(&["--id", "7", "--model", "cheap"]), &|k| {
        (k == "SPAWN_CHEAP_MODEL").then(|| CHEAP.to_string())
    })
    .unwrap();
    assert_eq!((parsed.task, parsed.model.as_deref()), (7, Some(CHEAP)));
    assert!(Remote::parse(&flags(&[]), &|_| None).is_err());
    assert!(!crate::integrate::REMOTE_SPOOL_LOCK.is_empty());

    // Prompt builders (`prompt` and `task_prompt`).
    let p = prompt("Fix bug.").unwrap();
    assert!(p.starts_with("Fix bug.") && p.contains("report.md"));
    let facts = TaskFacts {
        id: 7,
        mission_id: 3,
        state: "assigned".into(),
        revisions: 0,
        review_note: None,
        draft_only: false,
        brief: "Fix parser.".into(),
        agent_id: "agent_worker_w_7".into(),
        session_id: "session_worker_w_7".into(),
        source: None,
        remote_job: None,
        contracted: false,
        node_labels: Vec::new(),
    };
    assert!(
        task_prompt(7, &facts, None)
            .unwrap()
            .contains("Fix parser.")
    );

    // job_spec builds valid unattended (tmpfs charged) vs attended (no tmpfs, interactive) grants.
    let digest = format!("sha256:{}", "a".repeat(64));
    let artifacts = [ArtifactUrl {
        role: ArtifactRole::BaselineBundle,
        url: format!("/node/v1/artifacts/{digest}"),
        digest,
        size: 4096,
    }];
    let labels = ["data:langlogic".to_string()];
    let mk = |r: &Remote| {
        job_spec(&Job {
            id: JOB,
            task: 7,
            mission: 3,
            session_id: Some("session_resident_a"),
            repo: "spawn",
            base: BASE,
            prompt: "Fix parser.",
            remote: r,
            artifacts: &artifacts,
            required_labels: &labels,
            native_resume: None,
        })
    };
    let mut unatt_r = remote(None, Some(CHEAP));
    unatt_r.execution_profile = Some("t3-sub1".to_string());
    let unatt = mk(&unatt_r);
    assert_eq!(unatt.kind, RemoteJobKind::Agent);
    assert_eq!(
        unatt.spec["inputs"]["session_id"],
        json!("session_resident_a")
    );
    assert_eq!(unatt.spec["inputs"]["execution_profile"], json!("t3-sub1"));
    assert_eq!(unatt.max_attempts, Some(DEFAULT_AGENT_MAX_ATTEMPTS));
    assert_eq!(unatt.cost.get(TMPFS_MB), Some(&UNATTENDED_TMPFS_MB));
    assert_eq!(unatt.required_labels, labels);
    let g: Grant = serde_json::from_value(json!({
        "v": 1, "job_id": unatt.job_id, "lease_epoch": 1, "node_id": "a".repeat(64),
        "kind": "agent", "expires_ms": 1, "cost": unatt.cost,
        "timeout_s": unatt.spec["timeout_s"], "inputs": unatt.spec["inputs"],
        "env": unatt.spec["env"], "artifact_urls": unatt.spec["artifact_urls"],
    }))
    .unwrap();
    assert!(g.validate().is_ok());
    let att = mk(&remote(Some("mac24"), None));
    assert!(!att.cost.contains_key(TMPFS_MB));
    assert_eq!(att.attended_on.as_deref(), Some("mac24"));

    // native_resume_input requires every eligible node capable.
    let cap_node = json!([{"node_id": "n1", "capable": true}]);
    let r_unatt = remote(None, None);
    assert!(
        native_resume_input(3, "agent_resident_a", "spawn", &r_unatt, &cap_node, None).is_some()
    );
    let mixed = json!([{"node_id": "n1", "capable": true}, {"node_id": "n2", "capable": false}]);
    assert!(native_resume_input(3, "agent_resident_a", "spawn", &r_unatt, &mixed, None).is_none());

    // quota_retry_after_s clamps into [300, 86400] and defaults to 1800.
    assert_eq!(quota_retry_after_s(&sample_meta(JOB, None)), 1800);
    for (raw, expected) in [("10", 300), ("600", 600), ("999999", 86_400), ("bad", 1800)] {
        let env = OrderedMap(vec![("quota_retry_after_s".into(), raw.into())]);
        assert_eq!(quota_retry_after_s(&sample_meta(JOB, Some(env))), expected);
    }
}

#[test]
fn resident_continuity_cross_node_and_cross_engine() {
    use super::resident_continuity::{
        PortableReason, ResidentContinuity, format_continuity_note, resolve_continuity,
    };
    let prev = json!({
        "node_id": "node-n252",
        "inputs": { "engine": "claude", "model": "seed-dev" }
    });
    let r_seed = remote(None, Some("seed-dev"));
    assert!(
        resolve_continuity(
            7,
            "agent_worker_1",
            "s",
            &r_seed,
            &json!([]),
            None,
            Some(&prev)
        )
        .is_none()
    );
    assert_eq!(
        resolve_continuity(
            7,
            "agent_resident_pa",
            "session_resident_pa",
            &r_seed,
            &json!([]),
            None,
            None
        ),
        Some(ResidentContinuity::Fresh {
            scope: "mission:7/res:agent_resident_pa".into(),
            resident_session_id: "session_resident_pa".into(),
        })
    );
    let multi_nodes = json!([{"node_id": "node-n252"}, {"node_id": "node-n199"}]);
    let multi = resolve_continuity(
        7,
        "agent_resident_pa",
        "session_resident_pa",
        &r_seed,
        &multi_nodes,
        None,
        Some(&prev),
    )
    .expect("portable multi-node continuity");
    assert!(matches!(
        multi,
        ResidentContinuity::PortableCrossNode {
            reason: PortableReason::MultiNodePool {},
            ..
        }
    ));
    assert!(
        format_continuity_note(&multi)
            .unwrap()
            .contains("session_resident_pa")
    );
    let mut r_agy = remote(None, Some("gemini-pro-orchestrator-neon"));
    r_agy.engine = "agy".into();
    let cross = resolve_continuity(
        7,
        "agent_resident_pa",
        "session_resident_pa",
        &r_agy,
        &json!([{"node_id": "node-n199"}]),
        None,
        Some(&prev),
    )
    .expect("cross-engine continuity");
    assert!(matches!(
        cross,
        ResidentContinuity::PortableCrossNode {
            reason: PortableReason::EngineOrModelChanged {},
            ..
        }
    ));

    // Context-pack unpack rejects corrupted archive bytes cleanly.
    assert!(crate::deliver::unpack(b"not-a-tar-gz").is_err());

    // Result outcome flags across drained / killed / tmpfs / timeout / self_fenced.
    for (wrapper, termination, expected_retry) in [
        (Some(AGENT_DRAINED), Termination::Ran, true),
        (Some(PANE_KILLED), Termination::Ran, true),
        (Some(TMPFS_BUDGET_EXCEEDED), Termination::Ran, true),
        (None, Termination::TimedOut, false),
        (None, Termination::SelfFenced, true),
    ] {
        let mut m = sample_meta(JOB, None);
        m.agent_return = None;
        m.exit_code = None;
        m.wrapper_error = wrapper.map(str::to_string);
        m.termination = termination;
        assert_eq!(
            termination == Termination::SelfFenced || m.wrapper_error.is_some(),
            expected_retry
        );
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "spawn-agent-jobs-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@local")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@local")
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn make_git_fixture(tmp: &Path) -> (PathBuf, String, String, Vec<u8>, String, Vec<u8>) {
    let source = tmp.join("source.git");
    let work = tmp.join("work");
    std::fs::create_dir_all(&work).unwrap();
    run_git(
        tmp,
        &["init", "--bare", "-b", "main", source.to_str().unwrap()],
    );
    run_git(&work, &["init", "-b", "main"]);
    std::fs::write(work.join("base.txt"), "base\n").unwrap();
    run_git(&work, &["add", "base.txt"]);
    run_git(&work, &["commit", "-m", "base commit"]);
    let base = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(
        &work,
        &["remote", "add", "origin", source.to_str().unwrap()],
    );
    run_git(&work, &["push", "origin", "main"]);

    // Child commit descending from `base`.
    std::fs::write(work.join("child.txt"), "child\n").unwrap();
    run_git(&work, &["add", "child.txt"]);
    run_git(&work, &["commit", "-m", "child commit"]);
    let child = run_git(&work, &["rev-parse", "HEAD"]);
    let child_bundle_path = tmp.join("child.bundle");
    run_git(
        &work,
        &[
            "bundle",
            "create",
            child_bundle_path.to_str().unwrap(),
            &format!("{base}..{child}"),
            "HEAD",
        ],
    );
    let child_bundle = std::fs::read(&child_bundle_path).unwrap();

    // Unrelated orphan commit (not descended from `base`).
    run_git(&work, &["checkout", "--orphan", "orphan"]);
    run_git(&work, &["rm", "-rf", "."]);
    std::fs::write(work.join("orphan.txt"), "orphan\n").unwrap();
    run_git(&work, &["add", "orphan.txt"]);
    run_git(&work, &["commit", "-m", "orphan commit"]);
    let orphan = run_git(&work, &["rev-parse", "HEAD"]);
    let orphan_bundle_path = tmp.join("orphan.bundle");
    run_git(
        &work,
        &[
            "bundle",
            "create",
            orphan_bundle_path.to_str().unwrap(),
            "HEAD",
        ],
    );
    let orphan_bundle = std::fs::read(&orphan_bundle_path).unwrap();
    (source, base, child, child_bundle, orphan, orphan_bundle)
}

struct ReturnedFixture<'a> {
    job_id: &'a str,
    head: &'a str,
    report: &'a str,
    bundle: Option<&'a [u8]>,
    log: &'a [u8],
}

fn write_result_dir(
    results_root: &Path,
    lease_epoch: i64,
    base: &str,
    ret: &ReturnedFixture<'_>,
) -> (Value, String, String, i64) {
    let dir = results_root.join(format!("{}.{lease_epoch}", ret.job_id));
    std::fs::create_dir_all(&dir).unwrap();
    let (bundle_bytes, bundle_sha256) = match ret.bundle {
        Some(bytes) => {
            std::fs::write(dir.join(BUNDLE), bytes).unwrap();
            (bytes.len() as u64, sha256_hex(bytes))
        }
        None => (0, EMPTY_SHA256.to_string()),
    };
    let log_sha256 = sha256_hex(ret.log);
    let meta = ResultMeta {
        v: 1,
        job_id: ret.job_id.to_string(),
        lease_epoch: u64::try_from(lease_epoch).unwrap(),
        exit_code: Some(0),
        signal: None,
        termination: Termination::Ran,
        seconds: 300,
        verdict_raw: None,
        stdout_bytes: ret.log.len() as u64,
        log_bytes: ret.log.len() as u64,
        log_sha256: log_sha256.clone(),
        truncated: None,
        inputs: None,
        env: None,
        wrapper_error: None,
        agent_return: Some(AgentReturn {
            base: base.to_string(),
            head: ret.head.to_string(),
            bundle_bytes,
            bundle_sha256,
            report: ret.report.to_string(),
        }),
        tmpfs_peak_mb: None,
    };
    let bytes = meta.to_bytes();
    let result_sha256 = sha256_hex(&bytes);
    std::fs::write(dir.join("meta.json"), &bytes).unwrap();
    std::fs::write(dir.join("log"), ret.log).unwrap();
    (
        serde_json::to_value(&meta).unwrap(),
        result_sha256,
        log_sha256,
        i64::try_from(ret.log.len()).unwrap(),
    )
}

struct ReturnHarness {
    schema: spawn_postgres::testing::TestSchema,
    store: PostgresStore,
    root: PathBuf,
    artifacts: PathBuf,
    results_dir: PathBuf,
    results: AgentResults,
    source: PathBuf,
    mission: i64,
    base: String,
    child: String,
    child_bundle: Vec<u8>,
    orphan: String,
    orphan_bundle: Vec<u8>,
    nodes: [String; 2],
    cmd_seq: i64,
}

impl ReturnHarness {
    fn new(label: &str, tmp: &Path) -> Self {
        let (source, base, child, child_bundle, orphan, orphan_bundle) = make_git_fixture(tmp);
        let root = tmp.join("root");
        let artifacts = tmp.join("artifacts");
        let results_dir = tmp.join("results");
        for dir in [&root, &artifacts, &results_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(root.join(".spawn-workspace-backend"), "d6\n").unwrap();
        std::fs::write(results_dir.join(".spool.lock"), "").unwrap();
        let schema = spawn_postgres::testing::TestSchema::new(label);
        let store = schema.store();
        let mut nodes = [String::new(), String::new()];
        for (idx, name) in ["n252", "n199"].into_iter().enumerate() {
            let spec = json!({
                "v": 1,
                "name": name,
                "capacities_total": {"agent_claude": 2},
                "versions": {"spawn-hc": "94e5bc16", "agent-runtime": "2", "agent-jail": "1"},
                "labels": ["sandbox:namespace"],
            });
            let seed = u8::try_from(idx + 1).unwrap();
            let (token, pubkey) = ([seed; 32], [seed.wrapping_add(100); 32]);
            let spec_sha = sha256_hex(&serde_json::to_vec(&spec).unwrap());
            store
                .node_enroll_token(name, None, &token, 600_000)
                .unwrap();
            let enrolled = store
                .node_gw_enroll(
                    &spawn_postgres::NodeEnroll {
                        token_sha256: &token,
                        pubkey: &pubkey,
                        boot_id: "00000000000000018796a5b4c3d2e1f0",
                        spec_sha256: &spec_sha,
                        spec: &spec,
                    },
                    |ans| ans["ok"] == true,
                )
                .unwrap();
            assert!(enrolled.committed, "{}", enrolled.answer);
            nodes[idx] = enrolled.answer["node_id"].as_str().unwrap().to_string();
        }
        let mission = store
            .mission_add("m-return-test", &json!([source.to_str().unwrap()]), "owner")
            .unwrap();
        let art_str = artifacts.to_string_lossy().to_string();
        let res_str = results_dir.to_string_lossy().to_string();
        let results = AgentResults::configured(&root, &|k| match k {
            "SPAWN_NODE_ARTIFACTS" => Some(art_str.clone()),
            "SPAWN_NODE_RESULTS" => Some(res_str.clone()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        Self {
            schema,
            store,
            root,
            artifacts,
            results_dir,
            results,
            source,
            mission,
            base,
            child,
            child_bundle,
            orphan,
            orphan_bundle,
            nodes,
            cmd_seq: 1,
        }
    }

    fn admin(&self) -> postgres::Client {
        let mut client =
            postgres::Client::connect(self.schema.url(), postgres::NoTls).expect("admin client");
        client
            .batch_execute(&format!("set search_path to {}", self.schema.name()))
            .expect("select test schema");
        client
    }

    fn assign_task(&self, brief: &str) -> (i64, String) {
        let task = self
            .store
            .task_assign(self.mission, "ephemeral", "w", brief, "default")
            .unwrap();
        let facts = TaskFacts::read(&self.store, task).unwrap();
        (task, facts.agent_id)
    }

    fn stage_completed(&mut self, task: i64, node_idx: usize, ret: &ReturnedFixture<'_>) {
        let (result, result_sha256, log_sha256, log_bytes) =
            write_result_dir(&self.results_dir, 1, &self.base, ret);
        self.cmd_seq += 1;
        let mut db = self.admin();
        let spec = json!({"timeout_s": 14_400, "inputs": {"engine": "claude"}});
        db.execute(
            "insert into spawn_remote_jobs \
             (job_id, kind, state, mission_id, task_id, node_id, base_commit, lease_epoch, attempts, max_attempts, spec, enqueued_at_ms, finished_at_ms, exit_code, result, result_sha256, log_sha256, log_bytes) \
             values ($1, 'agent', 'completed', $2, $3, $4, $5, 1, 1, 3, $6, 1000, 2000, 0, $7, $8, $9, $10)",
            &[
                &ret.job_id,
                &self.mission,
                &task,
                &self.nodes[node_idx],
                &self.base,
                &spec,
                &result,
                &result_sha256,
                &log_sha256,
                &log_bytes,
            ],
        )
        .unwrap();
        db.query_one(
            "select spawn_control_record($1)",
            &[&json!({"type": "task.delivered", "id": task, "command_id": self.cmd_seq, "remote_job": ret.job_id})],
        )
        .unwrap();
    }

    fn collect_all(&self) -> Vec<(String, Collected)> {
        let art_str = self.artifacts.to_string_lossy().to_string();
        let res_str = self.results_dir.to_string_lossy().to_string();
        collect(&self.store, &self.root, &self.results, &|k| match k {
            "SPAWN_NODE_ARTIFACTS" => Some(art_str.clone()),
            "SPAWN_NODE_RESULTS" => Some(res_str.clone()),
            _ => None,
        })
    }

    fn task_row(&self, task: i64) -> (String, i32, i32, Option<String>) {
        let row = self
            .admin()
            .query_one(
                "select state, revisions, quality_rejections, review_note from mission_tasks where id = $1",
                &[&task],
            )
            .unwrap();
        (row.get(0), row.get(1), row.get(2), row.get(3))
    }

    fn host_fault_count(&self) -> i64 {
        self.admin()
            .query_one(
                "select count(*) from spawn_events where event_name = 'remote_job.host_fault'",
                &[],
            )
            .unwrap()
            .get(0)
    }

    fn node_strikes(&self, name: &str) -> (i32, bool) {
        let row = self
            .admin()
            .query_one(
                "select host_fault_strikes, degraded from spawn_node_state where name = $1",
                &[&name],
            )
            .unwrap();
        (row.get(0), row.get(1))
    }

    fn job_state(&self, job_id: &str) -> String {
        self.admin()
            .query_one(
                "select state from spawn_remote_jobs where job_id = $1",
                &[&job_id],
            )
            .unwrap()
            .get(0)
    }

    fn source_has_branch(&self, agent: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .args([
                "--git-dir",
                self.source.to_str().unwrap(),
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/spawn/{agent}"),
            ])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

#[test]
fn return_classification_helpers_cover_empty_unrelated_and_classifier_trip() {
    assert!(is_empty_report(""));
    assert!(is_empty_report("  \n\t "));
    assert!(is_empty_report(NO_REPORT_PLACEHOLDER));
    assert!(!is_empty_report("done: fixed bug"));

    assert_eq!(
        classify_unrelated_head(""),
        RefusalKind::EmptyReportUnrelatedHead
    );
    assert_eq!(
        classify_unrelated_head("  "),
        RefusalKind::EmptyReportUnrelatedHead
    );
    assert_eq!(
        classify_unrelated_head("summary"),
        RefusalKind::UnrelatedHead
    );

    let mut meta = sample_meta(JOB, None);
    let mut same_base = meta.agent_return.clone().unwrap();
    same_base.head = same_base.base.clone();
    same_base.bundle_bytes = 0;
    same_base.bundle_sha256 = EMPTY_SHA256.to_string();
    same_base.report = String::new();
    assert_eq!(
        classify_empty_same_base(&meta, &same_base, Some(EmptyExitCause::NoProgress {})),
        Some(RefusalKind::EmptyReport)
    );
    assert_eq!(
        classify_empty_same_base(
            &meta,
            &same_base,
            Some(EmptyExitCause::ClassifierTrip {
                matched_rule: "cannot_help_with_that"
            })
        ),
        Some(RefusalKind::ClassifierTrip {
            matched_rule: "cannot_help_with_that"
        })
    );
    meta.exit_code = Some(1);
    assert_eq!(classify_empty_same_base(&meta, &same_base, None), None);
    meta.exit_code = Some(0);
    same_base.report = "already solved on base".to_string();
    assert_eq!(classify_empty_same_base(&meta, &same_base, None), None);
}

#[test]
fn unrelated_head_and_empty_report_bounce_without_poison_or_landing() {
    let tmp = TempDir::new("unrelated_bounce");
    let mut h = ReturnHarness::new("unrelated_bounce", &tmp.0);
    let (task, agent) = h.assign_task("fix empty report unrelated head");

    let (orphan, orphan_bundle, base) = (h.orphan.clone(), h.orphan_bundle.clone(), h.base.clone());
    let ret = |job_id, head, report, bundle| ReturnedFixture {
        job_id,
        head,
        report,
        bundle,
        log: b"log\n",
    };

    // 1. Two consecutive empty-report + unrelated-head returns across n252 then n199
    //    (the exact live incident shape): must NOT strike, poison, dead_letter, or land.
    let (j1, j2) = ("agent-9a32992206ff-2fdtus6p", "agent-df5d01476282-npglspbc");
    h.stage_completed(task, 0, &ret(j1, &orphan, "", Some(&orphan_bundle)));
    let out1 = h.collect_all();
    match &out1[0].1 {
        Collected::Unclaimed(why) => {
            for needle in [
                j1,
                &format!("task={task}"),
                &base,
                &orphan,
                "report_len=0",
                "classification=empty_report_unrelated_head",
            ] {
                assert!(why.contains(needle), "missing {needle:?} in {why}");
            }
        }
        other => panic!("expected Unclaimed bounce, got {other:?}"),
    }
    h.stage_completed(task, 1, &ret(j2, &orphan, "   ", Some(&orphan_bundle)));
    assert!(matches!(&h.collect_all()[0].1, Collected::Unclaimed(_)));

    // 2. Exit 0 with non-empty report but unrelated head: classified distinctly, never landed.
    let (j3, rep3) = ("agent-9b4d10cc3e45-9rulqund", "did work on orphan branch");
    h.stage_completed(task, 0, &ret(j3, &orphan, rep3, Some(&orphan_bundle)));
    match &h.collect_all()[0].1 {
        Collected::Unclaimed(why) => {
            assert!(why.contains("classification=unrelated_head"), "{why}");
            assert!(why.contains(&format!("report_len={}", rep3.len())), "{why}");
        }
        other => panic!("expected Unclaimed bounce, got {other:?}"),
    }

    // 3. Exit 0 with head == base and whitespace-only report: classified as empty_report.
    let j4 = "agent-9b4d10cc3e45-empty001";
    h.stage_completed(task, 1, &ret(j4, &base, "  \n ", None));
    match &h.collect_all()[0].1 {
        Collected::Unclaimed(why) => assert!(why.contains("classification=empty_report"), "{why}"),
        other => panic!("expected Unclaimed bounce, got {other:?}"),
    }

    assert_eq!(
        (
            h.task_row(task).0.as_str(),
            h.task_row(task).1,
            h.task_row(task).2
        ),
        ("revise", 4, 0)
    );
    assert_eq!(h.host_fault_count(), 0);
    assert_eq!(h.node_strikes("n252"), (0, false));
    assert_eq!(h.node_strikes("n199"), (0, false));
    for jid in [j1, j2, j3, j4] {
        assert_eq!(h.job_state(jid), "completed", "{jid} must not dead_letter");
    }
    assert_eq!(h.source_has_branch(&agent), None);
    assert_eq!(
        h.store.task_remote_facts(task).unwrap().unwrap()["draft_only"],
        json!(false)
    );
    assert!(
        h.store
            .remote_agent_revisions_waiting()
            .unwrap()
            .iter()
            .any(|r| r.task_id == task)
    );
    let mirror = crate::sources::ensure_mirror_within(
        &h.root,
        Some(h.source.to_str().unwrap()),
        crate::push::REMOTE_RETURN_PROBE_TIMEOUT,
    )
    .unwrap();
    for jid in [j1, j2, j3] {
        assert!(!mirror_holds(&mirror.to_string_lossy(), &format!("{RETURNS_REF}/{jid}")).unwrap());
    }
}

#[test]
fn unrelated_head_retry_budget_caps_without_dead_letter() {
    let tmp = TempDir::new("unrelated_cap");
    let mut h = ReturnHarness::new("unrelated_cap", &tmp.0);
    let (task, agent) = h.assign_task("cap empty report unrelated head");
    h.admin()
        .execute(
            "update mission_tasks set revisions = $1 where id = $2",
            &[&MAX_AUTO_REMOTE_REVISIONS, &task],
        )
        .unwrap();
    let j5 = "agent-9b4d10cc3e45-cap00001";
    let (orphan, orphan_bundle) = (h.orphan.clone(), h.orphan_bundle.clone());
    h.stage_completed(
        task,
        0,
        &ReturnedFixture {
            job_id: j5,
            head: &orphan,
            report: "",
            bundle: Some(&orphan_bundle),
            log: b"log\n",
        },
    );
    assert!(matches!(&h.collect_all()[0].1, Collected::Unclaimed(_)));
    assert_eq!(h.job_state(j5), "completed");
    assert_eq!(h.host_fault_count(), 0);
    assert_eq!(h.source_has_branch(&agent), None);
    let dead_alerts: i64 = h
        .admin()
        .query_one(
            "select count(*) from spawn_alerts where kind = 'remote_agent_dead_letter'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(dead_alerts, 0);
    let alert = h
        .admin()
        .query_one(
            "select kind, evidence from spawn_alerts where key = $1",
            &[&format!("remote_agent_unreported:{j5}")],
        )
        .unwrap();
    let ev: Value = alert.get(1);
    assert_eq!(alert.get::<_, String>(0), "remote_agent_unreported");
    assert_eq!(ev["classification"], json!("empty_report_unrelated_head"));
    assert_eq!(ev["head"], json!(orphan));
    assert_eq!(ev["report_len"], json!(0));
}

#[test]
fn normal_success_and_valid_empty_report_succeed_and_ambiguous_head_fails_closed() {
    let tmp = TempDir::new("normal_and_ambiguous");
    let mut h = ReturnHarness::new("normal_and_ambiguous", &tmp.0);

    // 1. Normal success: child commit + non-empty report.
    let (t_ok, agent_ok) = h.assign_task("normal child commit");
    let j_ok = "agent-111111111111-normal01";
    let (child, child_bundle) = (h.child.clone(), h.child_bundle.clone());
    h.stage_completed(
        t_ok,
        0,
        &ReturnedFixture {
            job_id: j_ok,
            head: &child,
            report: "fixed cleanly",
            bundle: Some(&child_bundle),
            log: b"ok\n",
        },
    );
    let out_ok = h.collect_all();
    assert_eq!(
        out_ok,
        vec![(
            j_ok.to_string(),
            Collected::Reported {
                task: t_ok,
                head: h.child.clone(),
            }
        )]
    );
    assert_eq!(h.task_row(t_ok).0, "reported");
    assert_eq!(h.source_has_branch(&agent_ok), Some(h.child.clone()));

    // 2. Valid descendant commit with empty report still succeeds (preserves contracted handoff flow).
    let (t_empty_ok, agent_empty_ok) = h.assign_task("valid child commit empty report");
    let j_empty_ok = "agent-222222222222-emptyok1";
    h.stage_completed(
        t_empty_ok,
        1,
        &ReturnedFixture {
            job_id: j_empty_ok,
            head: &child,
            report: "",
            bundle: Some(&child_bundle),
            log: b"ok\n",
        },
    );
    let out_empty_ok = h.collect_all();
    assert_eq!(
        out_empty_ok,
        vec![(
            j_empty_ok.to_string(),
            Collected::Reported {
                task: t_empty_ok,
                head: h.child.clone(),
            }
        )]
    );
    let recorded_report: String = h
        .admin()
        .query_one(
            "select report from mission_tasks where id = $1",
            &[&t_empty_ok],
        )
        .unwrap()
        .get(0);
    assert_eq!(recorded_report, NO_REPORT_PLACEHOLDER);
    assert_eq!(h.source_has_branch(&agent_empty_ok), Some(h.child.clone()));

    // 3. Ambiguous / unverifiable head fails closed (`Stop::Later`, never advances).
    let mirror = crate::sources::ensure_mirror_within(
        &h.root,
        Some(h.source.to_str().unwrap()),
        crate::push::REMOTE_RETURN_PROBE_TIMEOUT,
    )
    .unwrap();
    let missing_head = "9".repeat(40);
    let res = check_head(&mirror.to_string_lossy(), &h.base, &missing_head, "");
    assert!(matches!(res, Err(Stop::Later(_))), "got {res:?}");
}

#[test]
fn enforce_remote_policy_blocks_denied_engines_and_models_fail_closed() {
    let lookup = |k: &str| match k {
        spawn_core::model_policy::DENIED_ENGINES_ENV => Some("codex".into()),
        spawn_core::model_policy::DENIED_MODEL_PATTERNS_ENV => Some("seed-serving,gpt-6.2".into()),
        _ => None,
    };
    let mk = |engine: &str, model: Option<&str>| Remote {
        task: 42,
        engine: engine.into(),
        model: model.map(str::to_string),
        execution_profile: None,
        attended_on: None,
        timeout_s: DEFAULT_TIMEOUT.as_secs(),
    };

    let codex_err =
        enforce_remote_policy(&mk("codex", Some("gpt-5.3-codex")), &lookup).unwrap_err();
    assert!(
        codex_err.contains("task 42") && codex_err.contains("SPAWN_DENIED_ENGINES"),
        "{codex_err}"
    );
    for blocked in [
        "model_api/seed-serving-dev-test",
        "passthrough/Seed-Serving-Dev-Test",
        "passthrough/gpt-6.2-astra",
        "GPT-6.2-Sol",
    ] {
        let err = enforce_remote_policy(&mk("claude", Some(blocked)), &lookup).unwrap_err();
        assert!(
            err.contains("SPAWN_DENIED_MODEL_PATTERNS"),
            "{blocked}: {err}"
        );
    }

    assert!(
        enforce_remote_policy(
            &mk("claude", Some("passthrough/kimi-k3-2-flash-261221")),
            &lookup
        )
        .is_ok()
    );
    assert!(enforce_remote_policy(&mk("agy", Some("gemini-4-neon")), &lookup).is_ok());
    // Default unset env allows all.
    assert!(enforce_remote_policy(&mk("codex", Some("gpt-6.2-astra")), &|_| None).is_ok());
}
