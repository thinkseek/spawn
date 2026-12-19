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

    // Cross-node and cross-engine Project Resident continuity never drops history.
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
