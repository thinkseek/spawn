//! Remote `JobKind::Agent`: the control plane's contract tests (AR-5B
//! stage 1, AR-5C; `docs/ar-5b-remote-agent-contract.md`).
//!
//! The pure seam is `spawn_core::node_proto::agent`: who may run an agent
//! job (`agent::eligible`, owner decision 5A, which the ledger's
//! `spawn_node_place` decides alike), the grant (`agent::agent_grant`) and
//! what a session's model calls cost (`agent::usage_of`). It lives in
//! `spawn-core` because both of its callers share it: the gateway, which
//! signs grants and ingests `/node/v1/agent-events`, and the integrator,
//! which places jobs. Nothing in this binary dispatches an agent job yet
//! (AR-5C PR-3), so this module holds tests only. They pin the contract
//! against the Go node's own bytes and against the live SQL: the byte
//! fixtures below are the ones spawn-node's golden tests pin too.
//!
//! Where stage 2 plugs in (the joints the Wave 2 splits cut along):
//!
//! - `integrate/remote.rs`: the placement. A thin control plane runs with
//!   `SPAWN_GATE_REMOTE=node-required` (`Fallback::RemoteRequired`, owner
//!   decision 3A) and compiles nothing. An agent job is queued with
//!   `PostgresStore::task_delivered_remote` as `RemoteJobKind::Agent`, and
//!   its result collected from `remote_agent_jobs_completed`.
//! - `serve.rs`: reads only. `/api/cost` folds the `model.usage` events the
//!   ledger records under the job's execution (`exec_<job_id>`).
//! - `bridge.rs`: untouched. A remote session's transcript never reaches
//!   this host; its events arrive already fused through `agent-events`.

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use spawn_core::node_proto::agent::{
        self, AGENT_JAIL, AGENT_RUNTIME, AGENT_RUNTIME_VERSION, Attendance, HERDR_VERSION,
        Ineligible, SANDBOX_LABEL, SANDBOX_POOL,
    };
    use spawn_core::node_proto::agent_events::{NodeAgentEventsPush, ledger_payload};
    use spawn_core::node_proto::grant::{
        AgentInputs, AgentWorkspace, Grant, GrantInputs, JobKind, PromptMode,
    };
    use spawn_core::node_proto::json::OrderedMap;
    use spawn_core::node_proto::result::{AgentReturn, ResultMeta, RunOutcome, split_body};
    use spawn_core::node_proto::spec::{Holds, NodeSpec};
    use spawn_postgres::{NodeEnroll, PostgresStore, RemoteJobKind, RemoteJobSpec};

    /// `proto.AgentEventsPush.Marshal()` of `spawn-node@94e5bc16`, verbatim:
    /// a tool call and one model call's usage, from terminal `t7`.
    const GO_PUSH: &str = r#"{"v":1,"cell_id":"c0","terminal":"t7","fidelity":"session_enriched","latest_key":"k-2","events":[{"source_event_id":"n252:t7:k-1","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["herdr_pty","native_session"],"event_kind":"tool_started","summary":"Bash: cargo test","observed_at_ms":1764400000000,"metadata":{"tool_name":"Bash"}}}},{"source_event_id":"n252:t7:k-2","kind":{"name":"agent.observed","detail":{"terminal_address":"t7","engine":"claude","native_session_id":"nat-1","fidelity":"session_enriched","origins":["native_session"],"event_kind":"model_usage","observed_at_ms":1764400000000,"metadata":{"message_id":"msg_01","model":"claude-opus-5-5","input_tokens":1200,"output_tokens":340,"cache_write_tokens":5000,"cache_read_tokens":80000}}}}]}"#;

    /// The unattended agent grant of agent runtime 2 (AR-5C, decision D3),
    /// byte for byte spawn-node's `testdata/ar5c/agent_grant_v2.json`: the
    /// terminal is the job (its execution), the workspace a repo and a
    /// base, the cost one engine slot and its L0 tmpfs. The gateway's
    /// `build_grant` writes the same bytes without the empty `requires` and
    /// `artifact_urls`, which a node reads alike.
    const AGENT_GRANT_V2: &str = r#"{"v":1,"job_id":"agent-0123456789abcdef","lease_epoch":1,"node_id":"3f6c1b2e9d8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e","kind":"agent","expires_ms":1793771200000,"attempt":1,"cost":{"agent_claude":1,"tmpfs_mb":32768},"timeout_s":14400,"inputs":{"engine":"claude","terminal":"agent-0123456789abcdef","workspace":{"repo":"spawn","base":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c"},"prompt_mode":"oneshot","initial_prompt":"Fix the flaky test.\n\nCommit your work; write .spawn/report.md.","model":"claude-opus-5-5"},"env":{"SPAWN_EXECUTION_ID":"agent-0123456789abcdef","SPAWN_MISSION_ID":"7","SPAWN_TASK_ID":"42"},"requires":{},"artifact_urls":[]}"#;

    /// `result.Meta.Marshal()` of an agent job that committed its work,
    /// byte for byte spawn-node's `testdata/ar5c/go_result_meta_agent.json`:
    /// the metadata line whose body goes on with [`AGENT_LOG`], then the
    /// 1234-byte bundle (the fixture pins only its length and digest).
    const GO_RESULT_META_AGENT: &str = r#"{"v":1,"job_id":"agent-0123456789abcdef","lease_epoch":1,"exit_code":0,"signal":null,"timed_out":false,"self_fenced":false,"seconds":812,"verdict_raw":null,"stdout_bytes":5,"log_bytes":5,"log_sha256":"d117fa006ba9208500b2930ce69cbde436c647afa917cb7396a9bc9111a46dd2","env":{"host":"n252","toolchain":"","node":"n252","tier":"tmpfs-bwrap"},"agent_return":{"base":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c","head":"9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e0d","bundle_bytes":1234,"bundle_sha256":"1e6ed65d77d6364eeaed5a745ba5c4985ae2b700dd85d7cf7f027bdf294a33fc","report":"Fixed the flaky test.\n"}}"#;

    /// The log of [`GO_RESULT_META_AGENT`].
    const AGENT_LOG: &[u8] = b"done\n";

    /// `proto.Heartbeat.Marshal()` of N252 holding one agent lease, byte for
    /// byte spawn-node's `testdata/ar5c/go_beat_tiers.json`, with the §1.4
    /// telemetry: memory, the L0 (`tmpfs_budget_mb`) and L1
    /// (`scratch_budget_mb`) budgets, the load and the disks. Its
    /// `spec_sha256` is zeros; a ledger test beats it under its own spec.
    const GO_BEAT_TIERS: &str = r#"{"v":1,"cell_id":"c0","state":"active","spec_sha256":"0000000000000000000000000000000000000000000000000000000000000000","capacities":{"gate_sandbox":{"free":11,"total":12},"agent_claude":{"free":7,"total":8}},"tmpfs_budget_mb":{"free":983040,"total":1048576},"scratch_budget_mb":{"free":2097152,"total":4194304},"leases":[{"job_id":"agent-0123456789abcdef","lease_epoch":1,"phase":"running","elapsed_s":12}],"lease_results_pending":[],"warm_bases":["5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c"],"load1_milli":5120,"edge":"timer","mem_total_bytes":2199023255552,"mem_avail_bytes":2188285837312,"ephemeral_ram_budget_bytes":1638530023424,"disks":[{"mount_point":"/","fs_type":"ext4","role":"root","total_bytes":106300440576,"avail_bytes":64424509440,"used_pct":40},{"mount_point":"/data01","fs_type":"xfs","role":"data","total_bytes":3840774504448,"avail_bytes":3329673396224,"used_pct":12}]}"#;

    const BOOT: &str = "00000000000000018796a5b4c3d2e1f0";
    const SPEC_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const JOB: &str = "agent-0123456789abcdef";
    const BASE: &str = "5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c";

    /// The versions of a node whose agent probes all passed.
    const PROBED: [(&str, &str); 4] = [
        ("spawn-node", "ar5c"),
        (HERDR_VERSION, "0.4.1"),
        (AGENT_RUNTIME, AGENT_RUNTIME_VERSION),
        (AGENT_JAIL, "bwrap 0.9.0"),
    ];

    /// A spec as spawn-node posts it after its probes: `versions`, the
    /// gates' and the engine's pools.
    fn spec_of(
        name: &str,
        sandbox_slots: u64,
        engine_slots: u64,
        labels: &[&str],
        versions: &[(&str, &str)],
    ) -> NodeSpec {
        let versions: serde_json::Map<String, Value> = versions
            .iter()
            .map(|(key, value)| ((*key).to_string(), json!(value)))
            .collect();
        let body = json!({
            "v": 1, "name": name, "cell_id": "c0", "labels": labels,
            "resources_total": {"cores": 192, "mem_mb": 2_062_000, "disk_mb": 3_600_000},
            "capacities_total": {SANDBOX_POOL: sandbox_slots, "agent_claude": engine_slots},
            "tmpfs_budget_mb": 1_048_576, "holds": {},
            "versions": versions
        });
        NodeSpec::parse(body.to_string().as_bytes()).expect("a node spec")
    }

    /// Owner decision 5A at the control plane: Mac24 (no jail: it is not
    /// Linux, so it never advertises `agent-jail`, and the Go node zeroes
    /// `gate_sandbox`) runs only attended sessions its own operator
    /// watches. N252 runs unattended ones too.
    #[test]
    fn mac24_is_excluded_from_unattended_agents_and_n252_is_not() {
        let mac24 = spec_of("mac24", 0, 1, &["os:darwin"], &PROBED[..3]);
        let n252 = spec_of("n252", 12, 8, &[SANDBOX_LABEL, "os:linux"], &PROBED);
        assert_eq!(
            agent::eligible(&mac24, "claude", Attendance::Unattended),
            Err(Ineligible::Unisolated)
        );
        assert_eq!(
            agent::eligible(&mac24, "claude", Attendance::Attended { node: "mac24" }),
            Ok(())
        );
        assert_eq!(
            agent::eligible(&n252, "claude", Attendance::Unattended),
            Ok(())
        );
        assert_eq!(
            agent::eligible(&n252, "claude", Attendance::Attended { node: "mac24" }),
            Err(Ineligible::AttendedElsewhere("mac24".into()))
        );
    }

    /// The grant of agent runtime 2, byte for byte: read back as a node
    /// reads it, it is this very grant, and it names a workspace, not the
    /// stage-1 snapshot.
    #[test]
    fn the_v2_agent_grant_is_byte_for_byte_the_wire() {
        let grant = Grant {
            v: 1,
            job_id: JOB.into(),
            lease_epoch: 1,
            node_id: "3f6c1b2e9d8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e".into(),
            kind: JobKind::Agent,
            expires_ms: 1_793_771_200_000,
            attempt: Some(1),
            cost: Some(OrderedMap(vec![
                ("agent_claude".into(), 1),
                ("tmpfs_mb".into(), 32_768),
            ])),
            timeout_s: Some(14_400),
            inputs: Some(GrantInputs::Agent(AgentInputs {
                engine: "claude".into(),
                terminal: Some(JOB.into()),
                workspace: Some(AgentWorkspace {
                    repo: "spawn".into(),
                    base: BASE.into(),
                }),
                working_dir: None,
                prompt_mode: Some(PromptMode::Oneshot),
                initial_prompt: Some(
                    "Fix the flaky test.\n\nCommit your work; write .spawn/report.md.".into(),
                ),
                resume_native_session_id: None,
                model: Some("claude-opus-5-5".into()),
                turn_timeout_s: None,
                herdr_session: None,
            })),
            env: Some(OrderedMap(vec![
                ("SPAWN_EXECUTION_ID".into(), JOB.into()),
                ("SPAWN_MISSION_ID".into(), "7".into()),
                ("SPAWN_TASK_ID".into(), "42".into()),
            ])),
            requires: Some(Holds::default()),
            artifact_urls: Some(Vec::new()),
        };
        assert_eq!(String::from_utf8(grant.to_bytes()).unwrap(), AGENT_GRANT_V2);
        assert_eq!(agent::read_grant(AGENT_GRANT_V2.as_bytes()), Ok(grant));
        assert!(!AGENT_GRANT_V2.contains("snapshot_digest"));
        // A workspace that is not a repo slug and a full commit is refused.
        for (from, to) in [
            (r#""repo":"spawn""#, r#""repo":"../spawn""#),
            (r#""repo":"spawn""#, r#""repo":"spawn..git""#),
            (r#""repo":"spawn""#, r#""repo":"spawn..""#),
            (
                format!(r#""base":"{BASE}""#).as_str(),
                r#""base":"5f0c2a9""#,
            ),
            // Runtime 2 as Go admits it: a workspace or a working_dir, one
            // tier charged, and an unattended (oneshot) session charges one
            // and runs an engine that needs no operator.
            (r#""prompt_mode""#, r#""working_dir":"spawn","prompt_mode""#),
            (r#""tmpfs_mb":32768"#, r#""scratch_mb":1,"tmpfs_mb":32768"#),
            (r#","tmpfs_mb":32768"#, ""),
            (r#""engine":"claude""#, r#""engine":"gemini""#),
        ] {
            let bytes = AGENT_GRANT_V2.replace(from, to);
            assert_ne!(bytes, AGENT_GRANT_V2);
            assert!(
                matches!(
                    agent::read_grant(bytes.as_bytes()),
                    Err(spawn_core::node_proto::Error::Grant(_))
                ),
                "{to}"
            );
        }
        // An attended session charges no tier.
        let attended = AGENT_GRANT_V2
            .replace(r#","tmpfs_mb":32768"#, "")
            .replace(r#""oneshot""#, r#""interactive""#);
        assert!(agent::read_grant(attended.as_bytes()).is_ok());
    }

    /// An agent's result: the metadata line, its log, then its bundle; the
    /// line round-trips byte for byte, the log and the bundle check
    /// against it, and the outcome reads as the session's own exit.
    #[test]
    fn the_go_agent_result_carries_its_work_after_its_log() {
        let meta = ResultMeta::parse(GO_RESULT_META_AGENT.as_bytes()).expect("the agent's line");
        assert_eq!(
            String::from_utf8(meta.to_bytes()).unwrap(),
            GO_RESULT_META_AGENT
        );
        assert_eq!(
            meta.outcome(),
            Ok(RunOutcome::Exited {
                code: 0,
                verdict: None
            })
        );
        let agent_return = meta.agent_return.clone().expect("an agent's return");
        assert_eq!(
            (agent_return.base.as_str(), agent_return.report.as_str()),
            (BASE, "Fixed the flaky test.\n")
        );
        // The fixture's bundle is only a length and a digest: a stand-in of
        // that length splits off alike and fails the digest.
        let stand_in = vec![b'#'; usize::try_from(agent_return.bundle_bytes).unwrap()];
        let body = [GO_RESULT_META_AGENT.as_bytes(), b"\n", AGENT_LOG, &stand_in].concat();
        let (line, rest) = split_body(&body).expect("a result body");
        assert_eq!(line, GO_RESULT_META_AGENT.as_bytes());
        assert_eq!(rest.len() as u64, meta.log_bytes + meta.bundle_bytes());
        let (log, bundle) = rest.split_at(usize::try_from(meta.log_bytes).unwrap());
        assert_eq!(meta.check_log(log), Ok(()));
        assert_eq!(bundle, stand_in.as_slice());
        assert_eq!(
            agent_return.check_bundle(bundle),
            Err(spawn_core::node_proto::Error::DigestMismatch)
        );
        assert!(agent_return.check_bundle(AGENT_LOG).is_err());
        // The same return over a bundle that matches it checks.
        let matching = AgentReturn {
            bundle_bytes: AGENT_LOG.len() as u64,
            bundle_sha256: meta.log_sha256.clone(),
            ..agent_return.clone()
        };
        assert_eq!(matching.check_bundle(AGENT_LOG), Ok(()));

        // A return of another shape, or an unknown member in it, is refused.
        for (from, to) in [
            (r#""bundle_bytes":1234"#, r#""bundle_bytes":0"#),
            (r#""bundle_bytes":1234"#, r#""bundle_bytes":67108865"#),
            (
                r#""head":"9e8d7c6b"#,
                r#""head":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c","x":"9e8d7c6b"#,
            ),
            (r#""report":"#, r#""usd":3,"report":"#),
        ] {
            let line = GO_RESULT_META_AGENT.replace(from, to);
            assert_ne!(line, GO_RESULT_META_AGENT);
            assert!(ResultMeta::parse(line.as_bytes()).is_err(), "{to}");
        }
    }

    /// N252's beat with its tiers, byte for byte: it round-trips, and the
    /// fields the ledger places by are where `spawn_node_avail` reads them.
    #[test]
    fn the_go_beat_with_its_tiers_round_trips() {
        use spawn_node_proto::heartbeat::{Beat, MountRole};
        let beat = Beat::parse(GO_BEAT_TIERS.as_bytes()).expect("N252's beat");
        assert_eq!(beat.to_bytes().unwrap(), GO_BEAT_TIERS.as_bytes());
        assert_eq!(
            (
                beat.tmpfs_budget_mb.free,
                beat.scratch_budget_mb.map(|scratch| scratch.free)
            ),
            (983_040, Some(2_097_152))
        );
        assert_eq!(
            beat.disks.iter().map(|disk| disk.role).collect::<Vec<_>>(),
            [MountRole::Root, MountRole::Data]
        );
        assert!(beat.unready_reasons.is_empty());
    }

    /// A ledger in a schema of its own.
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

        /// An admin connection to the ledger's schema.
        fn admin(&self) -> postgres::Client {
            let mut client = postgres::Client::connect(self.schema.url(), postgres::NoTls)
                .expect("an admin connection");
            client
                .batch_execute(&format!("set search_path to {}", self.schema))
                .unwrap();
            client
        }

        /// Enroll node `name` with `spec` and beat it once, as the gateway
        /// does; its id.
        fn node_with(&self, name: &str, seed: u8, spec: &Value) -> String {
            let token = [seed; 32];
            let pubkey = [seed.wrapping_add(100); 32];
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
                        spec,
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

        /// Enroll and beat node `name` with a stage-1 spec; its id.
        fn node(&self, name: &str) -> String {
            self.node_with(name, 7, &json!({"v": 1, "name": name, "holds": {}}))
        }

        /// The `agent.observed` rows of session `session`, in order.
        fn observed(&self, session: &str) -> Vec<Value> {
            self.admin()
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

    /// An agent job `job_id` of task 42 for `engine`: unattended (one
    /// engine slot and 32 GiB of L0) or attended on `attended_on` (its
    /// operator's own disk: no tmpfs).
    fn agent_job(job_id: &str, attended_on: Option<&str>) -> RemoteJobSpec {
        let mut cost = std::collections::BTreeMap::from([("agent_claude".to_string(), 1)]);
        // Unattended exactly when oneshot, charging its L0.
        let mode = if attended_on.is_none() {
            cost.insert("tmpfs_mb".to_string(), 32_768);
            "oneshot"
        } else {
            "interactive"
        };
        RemoteJobSpec {
            job_id: job_id.to_string(),
            kind: RemoteJobKind::Agent,
            cell_id: None,
            priority: None,
            judging_id: None,
            mission_id: Some(7),
            task_id: Some(42),
            spec: json!({"timeout_s": 14_400,
                         "inputs": {"engine": "claude", "terminal": job_id,
                                    "workspace": {"repo": "spawn", "base": BASE},
                                    "prompt_mode": mode,
                                    "initial_prompt": "Fix the failing test"}}),
            requires: std::collections::BTreeMap::new(),
            cost,
            base_commit: Some(BASE.to_string()),
            max_attempts: None,
            queue_wait_ms: None,
            attended_on: attended_on.map(str::to_string),
        }
    }

    /// The Go node's push, read and redacted as the gateway reads it, lands
    /// in `spawn_events` under the node's own name (`n252/t7`), once. A
    /// second push of the same entries is deduplicated. Its usage entry
    /// names no job (terminal `t7` is none), so it is dropped, counted.
    #[test]
    fn a_go_nodes_agent_events_land_in_spawn_events_once() {
        let ledger = Ledger::new("remote_agent_events");
        let node = ledger.node("n252");
        let push = NodeAgentEventsPush::parse(GO_PUSH.as_bytes()).expect("the Go node's push");
        let payload = ledger_payload(&push.events).expect("a ledger payload");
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
        assert_eq!(
            (
                &first.answer["execution_id"],
                &first.answer["usage_inserted"],
                &first.answer["usage_dropped"]
            ),
            (&Value::Null, &json!(0), &json!(1))
        );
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

    /// The Rust and the SQL placement agree, row by row: `agent::eligible`
    /// is `Ok` exactly when `spawn_node_place` gives a cost, for an
    /// unattended job and for jobs attended on a node, with room to spare.
    #[test]
    fn agent_eligible_and_spawn_node_place_agree() {
        let ledger = Ledger::new("remote_agent_parity");
        let jobs = [
            ("agent-unattended-0001", None),
            ("agent-on-mac24-00001", Some("mac24")),
            ("agent-on-n252-000001", Some("n252")),
        ];
        for (job_id, attended_on) in jobs {
            ledger
                .store
                .remote_job_enqueue(&agent_job(job_id, attended_on))
                .expect("enqueue an agent job");
        }
        let linux = [SANDBOX_LABEL, "os:linux"];
        let rows: Vec<(&str, NodeSpec)> = vec![
            ("probed", spec_of("n252", 12, 8, &linux, &PROBED)),
            (
                "mac24",
                spec_of("mac24", 0, 1, &["os:darwin"], &PROBED[..3]),
            ),
            ("gates off", spec_of("n252", 0, 8, &linux, &PROBED)),
            ("no label", spec_of("n252", 12, 8, &["os:linux"], &PROBED)),
            ("no jail", spec_of("n252", 12, 8, &linux, &PROBED[..3])),
            ("empty jail", {
                let mut versions = PROBED;
                versions[3].1 = "";
                spec_of("n252", 12, 8, &linux, &versions)
            }),
            (
                "stage 1",
                spec_of("n252", 12, 8, &linux, &[PROBED[0], PROBED[1], PROBED[3]]),
            ),
            ("runtime 1", {
                let mut versions = PROBED;
                versions[2].1 = "1";
                spec_of("n252", 12, 8, &linux, &versions)
            }),
            (
                "no spawn-hc",
                spec_of("n252", 12, 8, &linux, &[PROBED[0], PROBED[2], PROBED[3]]),
            ),
            ("no engine", spec_of("n252", 12, 0, &linux, &PROBED)),
            ("no versions", spec_of("n252", 12, 8, &linux, &[])),
        ];
        let avail = json!({"agent_claude": 8, "gate_sandbox": 12,
                           "tmpfs_mb": 1_048_576, "scratch_mb": 0});
        let mut admin = ledger.admin();
        let mut checked = 0;
        for (row, spec) in &rows {
            let spec_json = serde_json::to_value(spec).unwrap();
            for (job_id, attended_on) in jobs {
                let attendance = attended_on
                    .map_or(Attendance::Unattended, |node| Attendance::Attended { node });
                let rust = agent::eligible(spec, "claude", attendance);
                // The placement, and the 5A filter the beat's scan applies
                // before its limit.
                let answer = admin
                    .query_one(
                        "select p.o_cost is not null, spawn_node_admits($1, $2, j)
                           from spawn_remote_jobs j
                          cross join lateral spawn_node_place($1, $2, $3, '{}'::text[], 0, j) p
                          where j.job_id = $4",
                        &[&spec.name, &spec_json, &avail, &job_id],
                    )
                    .expect("spawn_node_place");
                let (placed, admitted): (bool, bool) = (answer.get(0), answer.get(1));
                assert_eq!(placed, rust.is_ok(), "{row}, {job_id}: Rust says {rust:?}");
                assert_eq!(admitted, rust.is_ok(), "{row}, {job_id}: admits");
                checked += 1;
            }
        }
        assert_eq!(checked, rows.len() * jobs.len());
        // Not vacuous: both answers occur.
        let probed = &rows[0].1;
        assert_eq!(
            agent::eligible(probed, "claude", Attendance::Unattended),
            Ok(())
        );
        assert_eq!(
            agent::eligible(&rows[1].1, "claude", Attendance::Unattended),
            Err(Ineligible::Unisolated)
        );
    }

    /// N252's beat places an unattended agent job on L0 while its RAM tier
    /// has room, and spills the next to L1 (`scratch_mb`) when it has none:
    /// the grant carries the chosen cost, the row keeps its own.
    #[test]
    fn the_go_beat_places_an_agent_on_l0_then_spills_it_to_l1() {
        let ledger = Ledger::new("remote_agent_tiers");
        let spec = serde_json::to_value(spec_of(
            "n252",
            12,
            8,
            &[SANDBOX_LABEL, "os:linux"],
            &PROBED,
        ))
        .unwrap();
        let node = ledger.node_with("n252", 11, &spec);
        for job_id in [JOB, "agent-0123456789ab-second01"] {
            ledger
                .store
                .remote_job_enqueue(&agent_job(job_id, None))
                .expect("enqueue");
        }
        // The fixture beats under a zero spec digest; this node's is SPEC_SHA.
        let mut tiers: Value = serde_json::from_str(GO_BEAT_TIERS).unwrap();
        tiers["spec_sha256"] = json!(SPEC_SHA);
        let grants = |answer: &Value| -> Vec<(String, Value)> {
            answer["grants"]
                .as_array()
                .expect("grants")
                .iter()
                .map(|grant| {
                    (
                        grant["job_id"].as_str().unwrap().to_string(),
                        grant["cost"].clone(),
                    )
                })
                .collect()
        };
        let first = ledger
            .store
            .node_gw_beat(&node, BOOT, 2, &tiers, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(first["ok"], true, "{first}");
        // Two grants an answer at most: both fit L0 here.
        assert_eq!(
            grants(&first),
            [
                (
                    JOB.to_string(),
                    json!({"agent_claude": 1, "tmpfs_mb": 32_768})
                ),
                (
                    "agent-0123456789ab-second01".to_string(),
                    json!({"agent_claude": 1, "tmpfs_mb": 32_768})
                ),
            ]
        );

        ledger
            .store
            .remote_job_enqueue(&agent_job("agent-0123456789ab-third001", None))
            .expect("enqueue");
        let mut full = tiers.clone();
        full["tmpfs_budget_mb"]["free"] = json!(0);
        full["leases"] = json!([{"job_id": JOB, "lease_epoch": 1},
                                {"job_id": "agent-0123456789ab-second01", "lease_epoch": 1}]);
        let second = ledger
            .store
            .node_gw_beat(&node, BOOT, 3, &full, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(
            grants(&second),
            [(
                "agent-0123456789ab-third001".to_string(),
                json!({"agent_claude": 1, "scratch_mb": 32_768})
            )]
        );
        let row = ledger
            .store
            .remote_job("agent-0123456789ab-third001")
            .unwrap()
            .unwrap();
        assert_eq!(row.cost, json!({"agent_claude": 1, "tmpfs_mb": 32_768}));

        // No L0 and no L1 left: nothing.
        ledger
            .store
            .remote_job_enqueue(&agent_job("agent-0123456789ab-fourth01", None))
            .expect("enqueue");
        let mut exhausted = full;
        exhausted["scratch_budget_mb"]["free"] = json!(0);
        exhausted["leases"]
            .as_array_mut()
            .unwrap()
            .push(json!({"job_id": "agent-0123456789ab-third001", "lease_epoch": 1}));
        let third = ledger
            .store
            .node_gw_beat(&node, BOOT, 4, &exhausted, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(grants(&third), []);
    }

    /// A terminal named after an agent job the node holds is that job's
    /// execution: its events carry `execution_id = exec_<job_id>`, its
    /// usage is recorded once under it (its message the job's own), and
    /// the cost fold gives the job's task.
    #[test]
    fn an_agent_jobs_usage_reaches_the_cost_fold_under_its_task() {
        let ledger = Ledger::new("remote_agent_cost");
        let spec = serde_json::to_value(spec_of(
            "n252",
            12,
            8,
            &[SANDBOX_LABEL, "os:linux"],
            &PROBED,
        ))
        .unwrap();
        let node = ledger.node_with("n252", 13, &spec);
        ledger
            .store
            .remote_job_enqueue(&agent_job(JOB, None))
            .expect("enqueue");
        // The fixture beats under a zero spec digest; this node's is SPEC_SHA.
        let mut tiers: Value = serde_json::from_str(GO_BEAT_TIERS).unwrap();
        tiers["spec_sha256"] = json!(SPEC_SHA);
        let leased = ledger
            .store
            .node_gw_beat(&node, BOOT, 2, &tiers, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(leased["grants"][0]["job_id"], JOB, "{leased}");

        let push = GO_PUSH.replace(r#""terminal":"t7""#, &format!(r#""terminal":"{JOB}""#));
        let push = NodeAgentEventsPush::parse(push.as_bytes()).expect("a push");
        let payload = ledger_payload(&push.events).expect("a ledger payload");
        for round in 0..2 {
            let answer = ledger
                .store
                .node_gw_agent_events(&node, BOOT, &push.terminal, &payload, |answer| {
                    answer["ok"] == true
                })
                .expect("ingest")
                .answer;
            assert_eq!(answer["execution_id"], format!("exec_{JOB}"), "{answer}");
            assert_eq!(
                (&answer["usage_inserted"], &answer["usage_dropped"]),
                (&json!(1 - round), &json!(0)),
                "{answer}"
            );
        }
        let mut admin = ledger.admin();
        let rows: Vec<(String, Option<String>)> = admin
            .query(
                "select event_name, execution_id from spawn_events
                  where session_id like 'session_term_%' order by id",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let job = Some(format!("exec_{JOB}"));
        assert_eq!(
            rows,
            [
                ("agent.observed".to_string(), job.clone()),
                ("agent.observed".to_string(), job.clone()),
                ("model.usage".to_string(), job),
            ]
        );
        // Priced: 1200 in, 340 out, 5000 cache written, 80000 cache read
        // at 15 / 75 / 18.75 / 1.5 USD a million tokens is 257 250 µUSD.
        let prices = json!({"claude-opus-5-5": {"input": 15, "output": 75,
                                                "cache_write": 18.75, "cache_read": 1.5}});
        ledger.store.cost_record(&prices).expect("the cost fold");
        let folded: Vec<(String, Option<i64>, String, Option<i64>)> = admin
            .query(
                "select message_id, task_id, execution_id, (usd * 1000000)::bigint
                   from spawn_cost_messages",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect();
        assert_eq!(
            folded,
            [(
                format!("remote:{JOB}:msg_01"),
                Some(42),
                format!("exec_{JOB}"),
                Some(257_250)
            )]
        );

        // A malformed usage entry is refused whole, before anything is written.
        let mut bad = payload;
        bad["usage"][0]["kind"]["detail"]["input_tokens"] = json!("1200");
        let refused = ledger
            .store
            .node_gw_agent_events(&node, BOOT, &push.terminal, &bad, |_| true)
            .expect("answered")
            .answer;
        assert_eq!(refused["error"], "bad_request", "{refused}");
    }

    /// Enroll N252, queue the agent jobs `jobs` (each with its task), lease
    /// them in one beat and push the Go node's events (one model call,
    /// `msg_01`) from each job's terminal.
    fn lease_and_push(ledger: &Ledger, jobs: &[(&str, i64)]) {
        let spec = serde_json::to_value(spec_of(
            "n252",
            12,
            8,
            &[SANDBOX_LABEL, "os:linux"],
            &PROBED,
        ))
        .unwrap();
        let node = ledger.node_with("n252", 14, &spec);
        for (job, task) in jobs {
            let mut queued = agent_job(job, None);
            queued.task_id = Some(*task);
            ledger.store.remote_job_enqueue(&queued).expect("enqueue");
        }
        let mut tiers: Value = serde_json::from_str(GO_BEAT_TIERS).unwrap();
        tiers["spec_sha256"] = json!(SPEC_SHA);
        let leased = ledger
            .store
            .node_gw_beat(&node, BOOT, 2, &tiers, |_| true)
            .expect("a beat")
            .answer;
        assert_eq!(
            leased["grants"].as_array().map(Vec::len),
            Some(jobs.len()),
            "{leased}"
        );
        for (job, _) in jobs {
            let push = GO_PUSH.replace(r#""terminal":"t7""#, &format!(r#""terminal":"{job}""#));
            let push = NodeAgentEventsPush::parse(push.as_bytes()).expect("a push");
            let payload = ledger_payload(&push.events).expect("a ledger payload");
            let answer = ledger
                .store
                .node_gw_agent_events(&node, BOOT, job, &payload, |answer| answer["ok"] == true)
                .expect("ingest")
                .answer;
            assert_eq!(answer["usage_inserted"], 1, "{answer}");
        }
    }

    /// Two remote jobs, and a local session, whose engines name the same
    /// message: three calls in the cost fold, each under its own task.
    /// The remote events read back through the typed log as every reader
    /// of it reads them (an execution id, source `usage`).
    #[test]
    fn remote_calls_fold_apart_and_read_back_typed() {
        use spawn_core::event::{EventKind, GlobalPosition, Source};
        use spawn_core::port::EventLog as _;

        const OTHER: &str = "agent-0123456789abcdee";
        let ledger = Ledger::new("remote_agent_apart");
        lease_and_push(&ledger, &[(JOB, 42), (OTHER, 43)]);
        let mut admin = ledger.admin();
        admin
            .query(
                "select * from spawn_append_trusted('agent_local', 'session_local',
                     'exec_local-1', 'claude', 'local-1', $1)",
                &[&json!({"name": "model.usage", "detail": {
                    "message_id": "msg_01", "model": "claude-opus-5-5", "at_ms": 1,
                    "input_tokens": 1, "output_tokens": 1, "cache_write_tokens": 0,
                    "cache_read_tokens": 0}})],
            )
            .expect("a local call");
        ledger.store.cost_record(&json!({})).expect("the cost fold");
        let folded: Vec<(String, Option<i64>, String)> = admin
            .query(
                "select message_id, task_id, execution_id from spawn_cost_messages
                  order by message_id",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        let call =
            |message: String, task: Option<i64>, execution: String| (message, task, execution);
        assert_eq!(
            folded,
            [
                call("msg_01".into(), None, "exec_local-1".into()),
                call(
                    format!("remote:{OTHER}:msg_01"),
                    Some(43),
                    format!("exec_{OTHER}")
                ),
                call(
                    format!("remote:{JOB}:msg_01"),
                    Some(42),
                    format!("exec_{JOB}")
                ),
            ]
        );

        let records = ledger
            .store
            .read_global(GlobalPosition(0), 1000)
            .expect("the log reads back typed");
        let usage: Vec<(String, String)> = records
            .iter()
            .filter(|record| record.event.source == Source::Usage)
            .map(|record| {
                let EventKind::ModelUsage { message_id, .. } = &record.event.kind else {
                    panic!("usage is model.usage: {record:?}");
                };
                let execution = record.event.execution_id.as_ref().expect("an execution");
                (execution.as_str().to_string(), message_id.clone())
            })
            .collect();
        assert_eq!(
            usage,
            [
                (format!("exec_{JOB}"), format!("remote:{JOB}:msg_01")),
                (format!("exec_{OTHER}"), format!("remote:{OTHER}:msg_01")),
            ]
        );
    }
}
