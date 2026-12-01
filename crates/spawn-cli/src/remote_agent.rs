//! Remote `JobKind::Agent`: the control plane's contract tests (AR-5B
//! stage 1; `docs/ar-5b-remote-agent-contract.md`).
//!
//! The pure seam is `spawn_core::node_proto::agent`: who may run an agent
//! job (`agent::eligible`, owner decision 5A), the grant
//! (`agent::agent_grant`) and what a session's model calls cost
//! (`agent::usage_of`). It lives in `spawn-core` because both of its
//! callers share it: the gateway, which signs grants and ingests
//! `/node/v1/agent-events`, and the integrator, which places jobs. Nothing in
//! this binary dispatches an agent job yet. The ledger's `kind` check admits
//! `agent` only from AR-5C on, so this module holds tests only. They pin the
//! contract against the Go node's own bytes (`spawn-node@94e5bc16`) and
//! against the live SQL ingestion.
//!
//! Where stage 2 plugs in (the joints the Wave 2 splits cut along):
//!
//! - `integrate/remote.rs`: the placement. A thin control plane runs with
//!   `SPAWN_GATE_REMOTE=node-required` (`Fallback::RemoteRequired`, owner
//!   decision 3A) and compiles nothing. An agent job is enqueued as
//!   `RemoteJobKind::Agent` beside `gate`.
//! - `serve.rs`: reads only. `/api/cost` folds the `model.usage` events that
//!   `agent::usage_of` derives once the ledger attaches them to the job's
//!   execution.
//! - `bridge.rs`: untouched. A remote session's transcript never reaches
//!   this host; its events arrive already fused through `agent-events`.

use std::collections::BTreeMap;

use serde_json::json;
use spawn_core::node_proto::agent::{Attendance, agent_grant};
use spawn_core::node_proto::grant::AgentInputs;
use spawn_core::node_proto::is_job_id;
use spawn_core::node_proto::json::OrderedMap;
use spawn_postgres::{PostgresStore, RemoteJobKind, RemoteJobSpec};

/// Input specification for enqueueing a remote agent job (`kind = 'agent'`).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct RemoteAgentJobSpec {
    pub(crate) job_id: String,
    pub(crate) cell_id: Option<String>,
    pub(crate) priority: Option<i32>,
    pub(crate) mission_id: Option<i64>,
    pub(crate) task_id: Option<i64>,
    pub(crate) agent_id: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) attendance: Attendance,
    pub(crate) timeout_s: u64,
    pub(crate) inputs: AgentInputs,
    pub(crate) env: OrderedMap<String>,
    pub(crate) requires: BTreeMap<String, String>,
    pub(crate) max_attempts: Option<i32>,
    pub(crate) queue_wait_ms: Option<i64>,
}

/// Validates and enqueues a `kind = 'agent'` job into `spawn_remote_jobs`.
#[allow(dead_code)]
pub(crate) fn enqueue_remote_agent_job(
    store: &PostgresStore,
    spec: &RemoteAgentJobSpec,
) -> Result<String, String> {
    if !is_job_id(&spec.job_id) {
        return Err(format!("invalid remote job id {:?}", spec.job_id));
    }
    if spec.timeout_s == 0 {
        return Err("invalid remote agent timeout_s 0".to_string());
    }
    // Validate grant contract (inputs, AGENT_GRANT_ENV, JSON integer safety, 8 KiB wire cap)
    // before writing anything to PostgreSQL.
    let probe = spawn_core::node_proto::agent::AgentLease {
        job_id: &spec.job_id,
        lease_epoch: 1,
        attempt: 1,
        node_id: "0000000000000000000000000000000000000000000000000000000000000000",
        expires_ms: 1_800_000_000_000,
    };
    agent_grant(probe, spec.inputs.clone(), spec.env.clone(), spec.timeout_s)
        .map_err(|error| error.to_string())?;

    let attendance = match spec.attendance {
        Attendance::Unattended => "unattended",
        Attendance::Attended => "attended",
    };
    let mut payload = json!({
        "timeout_s": spec.timeout_s,
        "attendance": attendance,
        "inputs": spec.inputs,
        "env": spec.env,
        "requires": spec.requires,
    });
    if let (Some(agent_id), Some(session_id)) = (&spec.agent_id, &spec.session_id)
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("agent_id".to_string(), json!(agent_id));
        obj.insert("session_id".to_string(), json!(session_id));
    }

    let cost = BTreeMap::from([(format!("agent_{}", spec.inputs.engine), 1_i64)]);
    let remote_spec = RemoteJobSpec {
        job_id: spec.job_id.clone(),
        kind: RemoteJobKind::Agent,
        cell_id: spec.cell_id.clone(),
        priority: spec.priority,
        judging_id: None,
        mission_id: spec.mission_id,
        task_id: spec.task_id,
        spec: payload,
        requires: spec.requires.clone(),
        cost,
        base_commit: None,
        max_attempts: spec.max_attempts,
        queue_wait_ms: spec.queue_wait_ms,
    };
    store
        .remote_job_enqueue(&remote_spec)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use spawn_core::node_proto::agent::{
        self, Attendance, HERDR_VERSION, Ineligible, SANDBOX_LABEL, SANDBOX_POOL,
    };
    use spawn_core::node_proto::agent_events::NodeAgentEventsPush;
    use spawn_core::node_proto::spec::NodeSpec;
    use spawn_postgres::{NodeEnroll, PostgresStore};

    /// `proto.AgentEventsPush.Marshal()` of `spawn-node@94e5bc16`, verbatim:
    /// a tool call and one model call's usage, from terminal `t7`.
    const GO_PUSH: &str = r#"{"v":1,"cell_id":"c0","terminal":"t7","fidelity":"session_enriched","latest_key":"k-2","events":[{"source_event_id":"n252:t7:k-1","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["herdr_pty","native_session"],"event_kind":"tool_started","summary":"Bash: cargo test","observed_at_ms":1764400000000,"metadata":{"tool_name":"Bash"}}}},{"source_event_id":"n252:t7:k-2","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["native_session"],"event_kind":"model_usage","observed_at_ms":1764400000000,"metadata":{"message_id":"msg_01","model":"claude-opus-5-5","input_tokens":1200,"output_tokens":340,"cache_write_tokens":5000,"cache_read_tokens":80000}}}}]}"#;

    const BOOT: &str = "00000000000000018796a5b4c3d2e1f0";
    const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    /// A spec as `spawn-node@94e5bc16` posts it after its probes.
    fn spec(name: &str, sandbox_slots: u64, labels: &[&str]) -> NodeSpec {
        let body = json!({
            "v": 1, "name": name, "cell_id": "c0", "labels": labels,
            "resources_total": {"cores": 10, "mem_mb": 24_576, "disk_mb": 460_000},
            "capacities_total": {SANDBOX_POOL: sandbox_slots, "agent_claude": 1},
            "tmpfs_budget_mb": 4096, "holds": {},
            "versions": {"spawn-node": "94e5bc16", HERDR_VERSION: "0.4.1"}
        });
        NodeSpec::parse(body.to_string().as_bytes()).expect("a node spec")
    }

    /// Owner decision 5A at the control plane: Mac24 (no Linux namespace
    /// sandbox, so the Go node zeroes `gate_sandbox`) runs attended
    /// sessions only. N252 runs unattended ones too.
    #[test]
    fn mac24_is_excluded_from_unattended_agents_and_n252_is_not() {
        let mac24 = spec("mac24", 0, &["os:darwin"]);
        let n252 = spec("n252", 16, &[SANDBOX_LABEL, "os:linux"]);
        assert_eq!(
            agent::eligible(&mac24, "claude", Attendance::Unattended),
            Err(Ineligible::Unisolated)
        );
        assert_eq!(
            agent::eligible(&mac24, "claude", Attendance::Attended),
            Ok(())
        );
        assert_eq!(
            agent::eligible(&n252, "claude", Attendance::Unattended),
            Ok(())
        );
    }

    /// A ledger in a schema of its own, with one enrolled, beating node.
    struct Ledger {
        store: PostgresStore,
        schema: spawn_postgres::testing::TestSchema,
    }

    impl Ledger {
        fn new(case: &str) -> Self {
            let schema = spawn_postgres::testing::TestSchema::new(case);
            let store = PostgresStore::connect_in_schema_with_options(
                schema.url(),
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect");
            Self { store, schema }
        }

        /// Enroll and beat node `name`, as the gateway does; its id.
        fn node(&self, name: &str) -> String {
            let token = [7u8; 32];
            let pubkey = [107u8; 32];
            self.store
                .node_enroll_token(name, None, &token, 600_000)
                .expect("a token");
            let enrolled = self
                .store
                .node_gw_enroll(
                    &NodeEnroll {
                        token_sha256: &token,
                        pubkey: &pubkey,
                        boot_id: BOOT,
                        spec_sha256: SPEC_SHA,
                        spec: &json!({"v": 1, "name": name, "holds": {}}),
                    },
                    |answer| answer["ok"] == true,
                )
                .expect("enroll");
            assert!(enrolled.committed, "{}", enrolled.answer);
            let node = enrolled.answer["node_id"].as_str().unwrap().to_string();
            let beat = json!({"v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
                              "capacities": {"agent_claude": {"free": 1, "total": 1}},
                              "tmpfs_budget_mb": {"free": 4096, "total": 4096},
                              "leases": [], "lease_results_pending": [],
                              "warm_bases": [], "edge": "timer"});
            let beaten = self
                .store
                .node_gw_beat(&node, BOOT, 1, &beat, |_| true)
                .expect("a beat");
            assert!(beaten.committed, "{}", beaten.answer);
            node
        }

        /// The `agent.observed` rows of session `session`, in order.
        fn observed(&self, session: &str) -> Vec<Value> {
            let mut client = postgres::Client::connect(self.schema.url(), postgres::NoTls)
                .expect("an admin connection");
            client
                .batch_execute(&format!("set search_path to {}", self.schema))
                .unwrap();
            client
                .query(
                    "select kind from spawn_events
                      where session_id = $1 and event_name = 'agent.observed' order by id",
                    &[&session],
                )
                .unwrap()
                .iter()
                .map(|row| row.get(0))
                .collect()
        }
    }

    /// The Go node's push, read and redacted as the gateway reads it, lands
    /// in `spawn_events` under the node's own name (`n252/t7`), once. A
    /// second push of the same entries is deduplicated, and its usage entry
    /// is the `model.usage` the cost step folds.
    #[test]
    fn a_go_nodes_agent_events_land_in_spawn_events_once() {
        let ledger = Ledger::new("remote_agent_events");
        let node = ledger.node("n252");
        let push = NodeAgentEventsPush::parse(GO_PUSH.as_bytes()).expect("the Go node's push");
        let payload = push.sanitized_ledger_payload();
        let first = ledger
            .store
            .node_gw_agent_events(&node, BOOT, &push.terminal, &payload, |answer| {
                answer["ok"] == true
            })
            .expect("ingest");
        assert!(first.committed, "{}", first.answer);
        assert_eq!(first.answer["terminal_address"], "n252/t7");
        assert_eq!(first.answer["received"], 2);
        assert_eq!(first.answer["inserted"], 2);
        let session = first.answer["session_id"].as_str().unwrap().to_string();
        let rows = ledger.observed(&session);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(
            rows.iter()
                .all(|row| row["detail"]["terminal_address"] == "n252/t7"),
            "{rows:?}"
        );
        assert_eq!(rows[1]["detail"]["event_kind"], agent::MODEL_USAGE);

        let again = ledger
            .store
            .node_gw_agent_events(&node, BOOT, &push.terminal, &payload, |answer| {
                answer["ok"] == true
            })
            .expect("ingest again");
        assert_eq!(again.answer["inserted"], 0);
        assert_eq!(again.answer["deduplicated"], 2);
        assert_eq!(ledger.observed(&session).len(), 2);

        let usage = agent::usage_of(&push).expect("well-formed usage");
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].name(), "model.usage");

        // A stale boot is refused before anything is written.
        let stale = ledger
            .store
            .node_gw_agent_events(
                &node,
                "ffffffffffffffffffffffffffffffff",
                &push.terminal,
                &payload,
                |_| true,
            )
            .expect("answered");
        assert_eq!(stale.answer["error"], "stale_boot");
        assert_eq!(ledger.observed(&session).len(), 2);
    }

    fn enroll_agent_node(
        ledger: &Ledger,
        name: &str,
        seed_byte: u8,
        node_spec: &Value,
        free_sandbox: u64,
    ) -> (String, Value) {
        let token = [seed_byte; 32];
        let pubkey = [seed_byte.wrapping_add(100); 32];
        let spec_bytes = serde_json::to_vec(node_spec).unwrap();
        let sha = spawn_core::node_proto::codec::sha256_hex(&spec_bytes);
        ledger
            .store
            .node_enroll_token(name, None, &token, 600_000)
            .expect("enroll token");
        let enrolled = ledger
            .store
            .node_gw_enroll(
                &NodeEnroll {
                    token_sha256: &token,
                    pubkey: &pubkey,
                    boot_id: BOOT,
                    spec_sha256: &sha,
                    spec: node_spec,
                },
                |a| a["ok"] == true,
            )
            .expect("enroll");
        assert!(enrolled.committed, "{}", enrolled.answer);
        let node_id = enrolled.answer["node_id"].as_str().unwrap().to_string();
        let beat_body = json!({
            "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": sha,
            "capacities": {
                spawn_core::node_proto::agent::SANDBOX_POOL: {"free": free_sandbox, "total": free_sandbox},
                "agent_claude": {"free": 2, "total": 2}
            },
            "tmpfs_budget_mb": {"free": 65536, "total": 262_144},
            "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"
        });
        let beaten = ledger
            .store
            .node_gw_beat(&node_id, BOOT, 1, &beat_body, |a| a["ok"] == true)
            .expect("beat");
        assert!(beaten.committed, "{}", beaten.answer);
        (node_id, beaten.answer)
    }

    fn sample_agent_spec(job_id: &str) -> super::RemoteAgentJobSpec {
        use std::collections::BTreeMap;

        use spawn_core::node_proto::agent::Attendance;
        use spawn_core::node_proto::grant::{AgentInputs, PromptMode};

        super::RemoteAgentJobSpec {
            job_id: job_id.to_string(),
            cell_id: None,
            priority: None,
            mission_id: None,
            task_id: None,
            agent_id: None,
            session_id: None,
            attendance: Attendance::Unattended,
            timeout_s: 3600,
            inputs: AgentInputs {
                engine: "claude".into(),
                terminal: Some("t7".into()),
                working_dir: Some("spawn".into()),
                prompt_mode: Some(PromptMode::Oneshot),
                initial_prompt: Some("Solve issue #344".into()),
                resume_native_session_id: None,
                model: Some("claude-opus-5-5".into()),
                turn_timeout_s: Some(900),
                herdr_session: None,
                snapshot_digest: None,
                workspace_ref: None,
            },
            env: [("LANG".to_string(), "C.UTF-8".to_string())]
                .into_iter()
                .collect(),
            requires: BTreeMap::new(),
            max_attempts: None,
            queue_wait_ms: None,
        }
    }

    fn verify_grant_and_cost(ledger: &Ledger, node: &str, beat_ans: &Value, job_id: &str) {
        use spawn_core::node_proto::agent::{agent_grant, read_grant};
        use spawn_core::node_proto::grant::{AgentInputs, JobKind};
        use spawn_core::node_proto::json::OrderedMap;

        let g = &beat_ans["grants"].as_array().expect("grants")[0];
        let bytes = agent_grant(
            spawn_core::node_proto::agent::AgentLease {
                job_id: g["job_id"].as_str().unwrap(),
                lease_epoch: g["lease_epoch"].as_u64().unwrap(),
                attempt: g["attempt"].as_u64().unwrap(),
                node_id: node,
                expires_ms: 1_800_000_000_000,
            },
            serde_json::from_value::<AgentInputs>(g["spec"]["inputs"].clone()).unwrap(),
            serde_json::from_value::<OrderedMap<String>>(g["spec"]["env"].clone()).unwrap(),
            g["spec"]["timeout_s"].as_u64().unwrap(),
        )
        .unwrap()
        .to_bytes();
        assert_eq!(read_grant(&bytes).expect("read_grant").kind, JobKind::Agent);

        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let mut push_val: Value = serde_json::from_str(GO_PUSH).unwrap();
        push_val["events"][0]["kind"]["detail"]["observed_at_ms"] = json!(now);
        push_val["events"][1]["kind"]["detail"]["observed_at_ms"] = json!(now);
        let push = NodeAgentEventsPush::parse(&serde_json::to_vec(&push_val).unwrap()).unwrap();
        let pushed = ledger
            .store
            .node_gw_agent_events(node, BOOT, "t7", &push.sanitized_ledger_payload(), |a| {
                a["ok"] == true
            })
            .expect("events");
        assert!(
            pushed.committed
                && pushed.answer["execution_id"] == format!("exec_{}_e1", job_id.replace('.', "_"))
        );

        let _ = crate::cost::record(&ledger.store, &crate::cost::Prices::built_in())
            .expect("cost record");
        let window = crate::cost::window(&ledger.store, "24h", 86_400_000).expect("cost window");
        assert!(
            window["total"]["usd"].as_f64().unwrap_or(0.0) > 0.0,
            "{window}"
        );
    }

    #[test]
    fn golden_demo_4_remote_agent_eligibility_usage_and_cost_window() {
        use spawn_core::node_proto::agent::{HERDR_VERSION, SANDBOX_LABEL, SANDBOX_POOL};

        let ledger = Ledger::new("golden_demo_4");
        let job_id = "agent-0123456789ab-demo0004";
        assert_eq!(
            super::enqueue_remote_agent_job(&ledger.store, &sample_agent_spec(job_id))
                .expect("enqueue"),
            job_id
        );

        for (name, seed, sandbox, bad_spec) in [
            (
                "old-no-hc",
                11_u8,
                4_u64,
                json!({
                    "v": 1, "name": "old-no-hc", "cell_id": "c0", "labels": [SANDBOX_LABEL],
                    "capacities_total": {SANDBOX_POOL: 4, "agent_claude": 2}, "holds": {}
                }),
            ),
            (
                "unisolated-mac",
                12,
                0,
                json!({
                    "v": 1, "name": "unisolated-mac", "cell_id": "c0", "labels": ["darwin"],
                    "capacities_total": {SANDBOX_POOL: 0, "agent_claude": 2},
                    "versions": {HERDR_VERSION: "0.4.1"}, "holds": {}
                }),
            ),
            (
                "zero-engine",
                13,
                4,
                json!({
                    "v": 1, "name": "zero-engine", "cell_id": "c0", "labels": [SANDBOX_LABEL],
                    "capacities_total": {SANDBOX_POOL: 4, "agent_claude": 0},
                    "versions": {HERDR_VERSION: "0.4.1"}, "holds": {}
                }),
            ),
        ] {
            let (_, ans) = enroll_agent_node(&ledger, name, seed, &bad_spec, sandbox);
            assert_eq!(
                ans["grants"].as_array().map_or(0, Vec::len),
                0,
                "{name}: {ans}"
            );
        }

        let ok_spec = json!({
            "v": 1, "name": "n252-ok", "cell_id": "c0", "labels": ["linux", SANDBOX_LABEL],
            "capacities_total": {SANDBOX_POOL: 4, "agent_claude": 2},
            "versions": {HERDR_VERSION: "0.4.1"}, "holds": {}
        });
        let (node, beat_ans) = enroll_agent_node(&ledger, "n252-ok", 99, &ok_spec, 4);
        assert_eq!(
            beat_ans["grants"].as_array().map_or(0, Vec::len),
            1,
            "{beat_ans}"
        );
        verify_grant_and_cost(&ledger, &node, &beat_ans, job_id);
    }
}
