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
}
