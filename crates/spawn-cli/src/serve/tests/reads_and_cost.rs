/// Objective 82, through the real store: the health's `backups` is
/// null for each kind before any upload, then the newest record of each
/// kind as `{at_ms, key, bytes}`, whatever other records lie between.
#[test]
fn the_health_carries_the_newest_dump_and_bundle() {
    in_test_schema(|owner, store| {
        let backups = || {
            serde_json::Value::clone(
                &super::with_reader_url(owner, || backups(super::Freshness::Now))
                    .expect("backups"),
            )
        };
        assert_eq!(
            backups(),
            json!({"dump": null, "bundle": null}),
            "no upload yet"
        );
        let mut client =
            postgres::Client::connect(owner, postgres::NoTls).expect("the owner connects");
        let mut upload = |kind: &str, key: &str, bytes: i64, at_ms: i64| {
            let id = store
                .backup_record(&json!({"type": kind, "keys": [key, "other"], "bytes": bytes}))
                .expect("a backup record");
            client
                .execute(
                    "update spawn_events set recorded_at_ms = $1 where id = $2",
                    &[&at_ms, &id],
                )
                .expect("placed");
        };
        upload("backup.dumped", "postgres/hourly/a.dump.gpg", 900, 1_000);
        assert_eq!(
            backups(),
            json!({"dump": {"at_ms": 1_000, "key": "postgres/hourly/a.dump.gpg", "bytes": 900},
                   "bundle": null}),
            "a dump and no bundle"
        );
        upload("backup.bundled", "bundles/full/b.tar.zst.gpg", 50, 2_000);
        upload("backup.dumped", "postgres/hourly/c.dump.gpg", 940, 3_000);
        store
            .backup_record(&json!({"type": "backup.verified", "ok": true}))
            .expect("a drill record");
        assert_eq!(
            backups(),
            json!({"dump": {"at_ms": 3_000, "key": "postgres/hourly/c.dump.gpg", "bytes": 940},
                   "bundle": {"at_ms": 2_000, "key": "bundles/full/b.tar.zst.gpg", "bytes": 50}}),
            "the newest of each kind"
        );
    });
}

/// PR #313 round 3, over TCP: a page's timed poll (`max-age=1`) takes
/// the kept newest backups; a read that says `no-cache` (the live
/// stream's, after a `backup.*` record) reads the store and keeps what it
/// read; and `Cache-Control` sent on two lines is read whole, so
/// `max-age=1` then `no-cache` is a fresh read. Each read has a query of
/// its own (`tcp-<n>`: whole answers are shared by path and query in the
/// process, answers.rs), so only a kept input could make it stale. The
/// kept inputs' times to live are pinned.
#[test]
fn a_timed_poll_takes_the_kept_backups_and_a_no_cache_read_the_stores_over_tcp() {
    use std::time::Duration;
    assert_eq!(
        (
            super::BACKUPS_TTL,
            super::HOST_DISK_TTL,
            super::LABEL_FACTS_TTL
        ),
        (
            Duration::from_secs(30),
            Duration::from_secs(5),
            Duration::from_secs(3)
        )
    );
    in_test_schema(|owner, store| {
        let read = |probe: u32, cache_control: &str| {
            let answer = exchange(
                None,
                "",
                Some(owner.to_string()),
                &format!(
                    "GET /api/fleet?probe=tcp-{probe} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     {cache_control}Connection: close\r\n\r\n"
                ),
            );
            assert_eq!(answer.status, 200, "{answer:?}");
            answer.body["health"]["backups"]["dump"]["key"].clone()
        };
        let timed = "Cache-Control: max-age=1\r\n";
        assert_eq!(read(1, timed), json!(null), "no copy yet, and that is kept");
        store
            .backup_record(&json!({"type": "backup.dumped",
                                   "keys": ["postgres/hourly/route.dump.gpg"], "bytes": 7}))
            .expect("a database copy");
        assert_eq!(
            read(2, timed),
            json!(null),
            "a timed poll takes the kept input"
        );
        assert_eq!(
            read(3, "Cache-Control: max-age=1\r\nCache-Control: no-cache\r\n"),
            json!("postgres/hourly/route.dump.gpg"),
            "no-cache on a second line makes the read fresh"
        );
        assert_eq!(
            read(4, timed),
            json!("postgres/hourly/route.dump.gpg"),
            "and the timed polls after it take what it read"
        );
        store
            .backup_record(&json!({"type": "backup.dumped",
                                   "keys": ["postgres/hourly/later.dump.gpg"], "bytes": 8}))
            .expect("a later copy");
        assert_eq!(
            read(5, "Cache-Control: no-cache\r\n"),
            json!("postgres/hourly/later.dump.gpg"),
            "the live stream's read is never the kept one"
        );
    });
}

/// PR #313 ADR-003 Fix 1, over TCP: a burst of concurrent identical
/// same-query timed reads (`Cache-Control: max-age=1`) coalesces onto
/// ONE whole-response computation in the process-global `ANSWERS`
/// slot. Every connection gets the same 200 body and the slot takes
/// exactly one lead; the other requests wait on the leader's flight or
/// take the young kept answer (and hold no reader lease while they
/// wait — the lease is acquired inside the leader's lock-free compute).
/// The generation-ordering half of the contract is pinned at the engine
/// level in answers.rs (`a_late_older_generation_never_republishes_a_newer_answer`);
/// this is the transport wiring teeth.
/// #748 end-to-end over TCP: an active remote agent job (queued here;
/// the leased overlay is pinned in `serve::home::tests`) merges into both
/// `/api/fleet` and `/api/home` with its real agent id and remote block.
#[test]
fn active_remote_jobs_merge_into_fleet_and_home() {
    in_test_schema(|owner, store| {
        let mut client = postgres::Client::connect(owner, postgres::NoTls).expect("owner");
        client
            .execute(
                "insert into mission_missions (id, text, origin, sources, state,
                                               created_at_ms, updated_at_ms)
                 values (1, 'Green: reflink batch', 'test', '[]'::jsonb, 'active', 1, 2)",
                &[],
            )
            .expect("mission");
        client
            .execute(
                "insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief,
                                            state, created_by, created_at_ms, updated_at_ms)
                 values (95, 1, 'ephemeral', 'agent_worker_http_95', 'agent_worker_http_95',
                         'Goal: green reflink worker', 'assigned', 'human', 1, 2)",
                &[],
            )
            .expect("task");
        let base = "c".repeat(40);
        let spec = spawn_postgres::RemoteJobSpec {
            job_id: "agent-748-http-worker".to_string(),
            kind: spawn_postgres::RemoteJobKind::Agent,
            cell_id: None,
            priority: None,
            judging_id: None,
            mission_id: Some(1),
            task_id: Some(95),
            spec: json!({"timeout_s": 60,
                         "inputs": {"engine": "claude", "model": "claude-opus-5-5",
                                    "terminal": "agent-748-http-worker",
                                    "workspace": {"repo": "spawn", "base": base},
                                    "prompt_mode": "oneshot"}}),
            requires: std::collections::BTreeMap::new(),
            cost: std::collections::BTreeMap::from([
                ("agent_claude".to_string(), 1),
                ("tmpfs_mb".to_string(), 32_768),
            ]),
            base_commit: Some(base),
            max_attempts: None,
            queue_wait_ms: None,
            attended_on: None,
            required_labels: Vec::new(),
        };
        store
            .remote_job_enqueue(&spec)
            .expect("enqueue the remote worker");
        let probe = format!("748http{}", std::process::id());
        let get = |path: &str, tag: &str| {
            exchange(
                None,
                "",
                Some(owner.to_string()),
                &format!(
                    "GET {path}?probe={probe}-{tag} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     Connection: close\r\n\r\n"
                ),
            )
        };
        let fleet = get("/api/fleet", "fleet");
        assert_eq!(fleet.status, 200, "{fleet:?}");
        let workers = fleet.body["agents"]
            .as_array()
            .expect("fleet agents")
            .iter()
            .filter(|agent| agent["agent_id"] == json!("agent_worker_http_95"))
            .collect::<Vec<_>>();
        assert_eq!(workers.len(), 1, "one merged remote worker: {fleet:?}");
        let worker = workers[0];
        assert_eq!(worker["status"]["kind"], json!("queued"));
        assert_eq!(worker["live"], json!(true), "an active work thread is live");
        assert_eq!(worker["remote"]["state"], json!("queued"));
        assert_eq!(worker["remote"]["task_id"], json!(95));
        assert_eq!(worker["remote"]["engine"], json!("claude"));
        assert_eq!(worker["remote"]["job_id"], json!("agent-748-http-worker"));
        assert_eq!(worker["task_title"], json!("Green reflink worker"));

        let home = get("/api/home", "home");
        assert_eq!(home.status, 200, "{home:?}");
        assert_eq!(home.body["agents"]["queued"], json!(1), "{home:?}");
        let item = home.body["agents"]["items"]
            .as_array()
            .expect("home items")
            .iter()
            .find(|item| item["agent_id"] == json!("agent_worker_http_95"))
            .expect("the remote worker on Home");
        assert_eq!(item["bucket"], json!("queued"));
        assert_eq!(item["task"]["title"], json!("Green reflink worker"));
        assert_eq!(item["remote"]["job_id"], json!("agent-748-http-worker"));
        assert!(item["agent_id"].as_str().is_some_and(|id| !id.is_empty()));
    });
}

#[test]
fn concurrent_same_query_tcp_reads_coalesce_to_one_answer() {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicU64, Ordering};
    const N: usize = 8;
    static PROBE: AtomicU64 = AtomicU64::new(0);
    in_test_schema(|owner, _store| {
        let probe = format!(
            "coalesce-tcp-{}-{}",
            std::process::id(),
            PROBE.fetch_add(1, Ordering::SeqCst)
        );
        let query = format!("probe={probe}");
        let key = super::answers::key("/api/fleet", &query);
        let raw = format!(
            "GET /api/fleet?{query} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
             Cache-Control: max-age=1\r\nConnection: close\r\n\r\n"
        );
        let barrier = std::sync::Arc::new(Barrier::new(N));
        let mut handles = Vec::new();
        for _ in 0..N {
            let owner = owner.to_string();
            let raw = raw.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                exchange(None, "", Some(owner), &raw)
            }));
        }
        let answers: Vec<Answer> = handles
            .into_iter()
            .map(|handle| handle.join().expect("a TCP reader thread"))
            .collect();
        for answer in &answers {
            assert_eq!(answer.status, 200, "{answer:?}");
            assert!(
                answer.body.get("health").is_some(),
                "a fleet answer carries its health: {answer:?}"
            );
        }
        let first = &answers[0].body;
        for answer in &answers[1..] {
            assert_eq!(
                &answer.body, first,
                "coalesced same-query TCP reads receive one answer"
            );
        }
        assert_eq!(
            super::answers::ANSWERS.lead_count(&key),
            1,
            "eight same-query TCP reads lead exactly one whole-response computation"
        );
    });
}

/// Kept inputs are kept per database: the reads of one reader's
/// database never take another's, and outside a request there is none.
#[test]
fn each_readers_database_keeps_its_own_inputs() {
    let target = |url: &str| super::with_reader_url(url, super::reader_target);
    let one = target("postgres://spawn_reader@db:5432/one");
    assert_ne!(one, target("postgres://spawn_reader@db:5432/two"));
    assert_eq!(one, target("postgres://spawn_reader@db:5432/one"));
    assert_eq!(super::reader_target(), 0, "no reader outside a request");
}

/// The per-part timing, through the real store: a reading says how
/// long each of its parts took, and the parts do not overlap (rev-e F1:
/// every read inside it is in one part). The archive and the cost are the kept
/// performance values' (another test may have computed them within the
/// minute), so they are both timed or both not, never one alone.
#[test]
fn a_reading_times_each_of_its_parts() {
    in_test_schema(|_owner, store| {
        let dir = std::env::temp_dir().join(format!(
            "spawn-core-lines-parts-{}-{}",
            std::process::id(),
            super::now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("a directory");
        let mut parts = super::core_lines::Parts::default();
        let begun = std::time::Instant::now();
        super::core_lines::core_lines_timed(
            store,
            Some(&dir.join("core-lines.json")),
            Some(&dir.join("nightly")),
            &mut parts,
        )
        .expect("the answer");
        let whole = begun.elapsed();
        assert!(
            [
                parts.open,
                parts.trends,
                parts.facts,
                parts.storage,
                parts.health
            ]
            .iter()
            .all(Option::is_some),
            "{parts:?}"
        );
        assert_eq!(parts.archive.is_some(), parts.cost.is_some(), "{parts:?}");
        // Disjoint parts: their sum is never more than the whole.
        assert!(parts.sum() <= whole, "{parts:?} over {whole:?}");
        std::fs::remove_dir_all(&dir).expect("clean up");
    });
}

/// The warm-up at serve's start, through the real store: it runs a
/// reading (its parts say whether it measured or took the kept
/// figures), and the reading after it, the first person's, takes the
/// kept performance figures and reads no archive file at all.
#[test]
fn a_reading_after_the_warm_up_is_kept_and_reads_no_archive() {
    in_test_schema(|_owner, store| {
        let dir = std::env::temp_dir().join(format!(
            "spawn-core-lines-warm-{}-{}",
            std::process::id(),
            super::now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("a directory");
        let file = dir.join("core-lines.json");
        let nightly = dir.join("nightly");
        let warmed =
            super::core_lines::warm_at(store, Some(&file), Some(&nightly)).expect("warmed");
        assert!(
            warmed.performance.is_some() && warmed.storage.is_some(),
            "the warm-up ran a reading: {warmed:?}"
        );
        let mut parts = super::core_lines::Parts::default();
        super::core_lines::core_lines_timed(store, Some(&file), Some(&nightly), &mut parts)
            .expect("the answer");
        assert_eq!(parts.performance, Some("kept"), "{parts:?}");
        assert_eq!(parts.archive, None, "no archive read: {parts:?}");
        assert_eq!(parts.cost, None, "{parts:?}");
        std::fs::remove_dir_all(&dir).expect("clean up");
    });
}

/// Objective 084, through the real store: `/api/core-lines`' answer
/// with no ranges file, a broken one and one with ranges, read at each
/// request.
#[test]
fn the_core_lines_answer_reads_its_ranges_file_at_each_request() {
    use serde_json::Value;
    in_test_schema(|_owner, store| {
        let dir = std::env::temp_dir().join(format!(
            "spawn-core-lines-serve-{}-{}",
            std::process::id(),
            super::now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("a directory");
        let file = dir.join("core-lines.json");
        let nightly = dir.join("nightly");
        let read = || {
            super::core_lines::core_lines_at(store, Some(&file), Some(&nightly))
                .expect("the answer")
        };
        let figure = |view: &Value, key: &str| {
            view["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|line| {
                    std::iter::once(line["north_star"].clone())
                        .chain(line["guardrails"].as_array().cloned().unwrap_or_default())
                })
                // The owner's set (objective 176): the alert figures and
                // the diagnostics are figures too.
                .chain(view["alert_figures"].as_array().cloned().unwrap_or_default())
                .chain(view["diagnostics"].as_array().cloned().unwrap_or_default())
                .find(|figure| figure["key"] == key)
                .unwrap_or_else(|| panic!("no {key}: {view}"))
        };
        // No file: no ranges, no error.
        let none = read();
        assert_eq!(none["ranges_file"], json!(file.display().to_string()));
        assert_eq!(none["ranges_error"], Value::Null);
        assert_eq!(none["ignored_ranges"], json!([]));
        assert_eq!(figure(&none, "storage.free_bytes")["range"], Value::Null);
        assert_eq!(
            figure(&none, "performance.report_to_live")["state"],
            json!("not_collected")
        );
        // Objective 087: no backup record and no nightly directory, no
        // recoverability figure.
        for key in [
            "recoverability.cloud_dump_age",
            "recoverability.cloud_bundle_age",
            "recoverability.nightly_age",
            "recoverability.nightly_red",
        ] {
            assert_eq!(figure(&none, key)["value"], Value::Null, "{key}");
        }
        // A file: its ranges, and the entries it cannot use listed.
        std::fs::write(
            &file,
            r#"{"ranges": {"storage.leaked_test_schemas": {"min": 0, "max": 1000000000000},
                "storage.free_bites": {"min": 1},
                "recoverability.restores_passed": {"min": 6},
                "storage.free_bytes": {"max": "many"},
                "storage.database_ratio": {"max": 10}}}"#,
        )
        .expect("the file");
        let ranged = read();
        assert_eq!(ranged["ranges_error"], Value::Null);
        assert_eq!(
            ranged["ignored_ranges"],
            json!([{"key": "storage.database_ratio",
                    "reason": super::core_lines::RETIRED_REASON},
                   {"key": "storage.free_bites", "reason": "unknown figure"},
                   // Free disk takes no range at all (objective 182).
                   {"key": "storage.free_bytes",
                    "reason": "an alert of its own (disk_low, objective 204)"}])
        );
        let ratio = figure(&ranged, "storage.leaked_test_schemas");
        assert_eq!(
            ratio["range"],
            json!({"min": 0, "max": 1_000_000_000_000_i64})
        );
        // The test servers' schemas are counted; with none read, none.
        let expected = if ratio["value"].is_null() {
            "not_collected"
        } else {
            "in"
        };
        assert_eq!(ratio["state"], json!(expected), "{ratio}");
        let restores = figure(&ranged, "recoverability.restores_passed");
        assert_eq!(restores["range"], json!({"min": 6}));
        assert_eq!(restores["state"], json!("not_collected"));
        // A broken file: no ranges, and why.
        std::fs::write(&file, "{\"ranges\": ").expect("the file");
        let broken = read();
        assert!(
            broken["ranges_error"]
                .as_str()
                .is_some_and(|why| !why.is_empty())
        );
        assert_eq!(broken["ignored_ranges"], json!([]));
        assert_eq!(
            figure(&broken, "storage.leaked_test_schemas")["range"],
            Value::Null
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// Task 545 (reviews 532/533 of 515): a reading through the real store
/// in a test (the serve and Core lines readings reach
/// [`super::storage::report`], as does the alerts monitor's guardrail
/// reading) looks for build directories under the tests' path, never
/// under the host's `/tmp` or `SPAWN_ALERT_TMPFS_PATH`. A look there
/// stops the test itself (`storage::tmpfs_build_targets`); this one
/// fails when a reading's look holds a watched host path.
#[test]
fn a_reading_in_a_test_never_looks_at_the_hosts_tmpfs() {
    in_test_schema(|_owner, store| {
        let storage = super::storage::report(store, super::now_ms()).expect("the figures");
        let looked = storage["tmpfs_build_targets"]["root"]
            .as_str()
            .map(std::path::PathBuf::from)
            .expect("the tmpfs looked under");
        assert_eq!(looked, std::path::Path::new(super::storage::TESTS_TMPFS));
        for watched in super::storage::watched_host_paths() {
            assert!(
                !watched.starts_with(&looked),
                "a test's reading looked under {}, which holds the host's {}",
                looked.display(),
                watched.display()
            );
        }
        assert_eq!(
            storage["tmpfs_build_targets"]["targets"],
            serde_json::json!([])
        );
    });
}

/// Objective 064, through the real store: each line for the owner
/// carries the tasks it names with their states now, and only a review
/// ask whose tasks have all ended is settled.
#[test]
fn the_owners_lines_carry_their_tasks_states_and_whether_they_are_settled() {
    in_test_schema(|owner, store| {
        let mission = store
            .mission_add("064 owner work", &json!([]), "human")
            .expect("a mission");
        let task = |brief: &str| {
            store
                .task_assign(mission, "ephemeral", "w1", brief, "default")
                .expect("a task")
        };
        let (a, b, c, d) = (task("a"), task("b"), task("c"), task("d"));
        let mut client =
            postgres::Client::connect(owner, postgres::NoTls).expect("the owner connects");
        let mut record = |value: serde_json::Value| {
            client
                .query_one("select spawn_control_record($1)", &[&value])
                .expect("a record");
        };
        for id in [a, b, d] {
            record(json!({"type": "task.reported", "id": id, "commit": "c"}));
        }
        for id in [a, b] {
            record(json!({"type": "task.reviewed", "id": id, "accepted": true}));
        }
        store.task_cancel(c).expect("cancelled");
        let lines: Vec<(String, Option<i64>)> = [
            format!("reports {a}, {b} and {c} are still waiting for your review."),
            format!("task #{d} waits for your review."),
            format!("task {a} landed; deploying it needs spawn init-db."),
            format!("mission #{mission} has no backlog yet; task 999999 neither."),
        ]
        .into_iter()
        .map(|text| (text, Some(5)))
        .collect();
        let mut warnings = Vec::new();
        let notes = super::attention::owner_notes(store, &lines, 2, &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        let shape = |index: usize| json!({"tasks": notes[index]["tasks"], "settled": notes[index]["settled"]});
        assert_eq!(
            shape(0),
            json!({"tasks": [{"id": a, "state": "accepted"}, {"id": b, "state": "accepted"},
                             {"id": c, "state": "cancelled"}],
                   "settled": true})
        );
        assert_eq!(
            shape(1),
            json!({"tasks": [{"id": d, "state": "reported"}], "settled": false})
        );
        assert_eq!(
            shape(2),
            json!({"tasks": [{"id": a, "state": "accepted"}], "settled": false}),
            "an ask other than a review stands"
        );
        assert_eq!(shape(3), json!({"tasks": [], "settled": false}));
        assert_eq!(notes[0]["text"], json!(lines[0].0));
        assert_eq!(notes[0]["at_ms"], json!(5));
        let current: Vec<&serde_json::Value> =
            (0..4).map(|index| &notes[index]["current"]).collect();
        assert_eq!(
            current,
            [&json!(true), &json!(true), &json!(false), &json!(false)]
        );
    });
}

#[test]
fn a_cost_task_row_carries_its_label_as_the_missions_board_gives_it() {
    in_test_schema(|_owner, store| {
        let supply = store
            .mission_add(
                "Supply PA: give every provider an AI business agent.",
                &json!(["/x/supply.git"]),
                "human",
            )
            .expect("a mission");
        let other = store
            .mission_add("Work on the docs", &json!([]), "human")
            .expect("a mission");
        let extras = store
            .task_assign(
                supply,
                "ephemeral",
                "w1",
                "Implement extras in Supply PA: docs/protocol.md, sections Extras",
                "default",
            )
            .expect("a task");
        let docs = store
            .task_assign(
                other,
                "ephemeral",
                "w2",
                "Goal: rewrite the guide.",
                "default",
            )
            .expect("a task");
        let mut board = store.mission_board(50).expect("the board");
        super::labels::label_board(&mut board);
        let board_label = |id: i64| {
            board["missions"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|mission| mission["tasks"].as_array().into_iter().flatten())
                .find(|task| task["id"] == id)
                .map_or_else(
                    || panic!("no task {id} on the board: {board}"),
                    |task| task["label"].clone(),
                )
        };
        let mut answer = json!({"tasks": [
            {"task": extras, "usd": 1.0},
            {"task": docs, "usd": 0.5},
            {"task": 999_999, "usd": 0.1},
        ]});
        super::label_cost_tasks(store, &mut answer).expect("labelled");
        let label = |index: usize| answer["tasks"][index]["label"].clone();
        assert!(label(0).is_string(), "{answer}");
        assert_eq!(label(0), board_label(extras), "{answer}");
        assert_eq!(label(1), board_label(docs), "{answer}");
        assert_eq!(label(2), serde_json::Value::Null, "not in the record");
        // No tasks: nothing to label, and no error.
        let mut empty = json!({"tasks": []});
        super::label_cost_tasks(store, &mut empty).expect("labelled");
        assert_eq!(empty, json!({"tasks": []}));
    });
}

/// One model call of `worker`'s execution 1, timed `at_ms`, of `input`
/// tokens on `model-x` (the test's price: $3 a million input tokens).
fn spend(
    store: &spawn_postgres::PostgresStore,
    agent: &str,
    session: &str,
    id: &str,
    at_ms: i64,
    input: u64,
) {
    use spawn_core::event::{EventKind, NewEvent, Source};
    use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId};
    use spawn_core::port::EventLog;
    store
        .append(NewEvent {
            agent_id: AgentId::new(agent).expect("valid agent"),
            session_id: SessionId::new(session).expect("valid session"),
            execution_id: Some(ExecutionId::for_command(CommandId(1))),
            source: Source::Claude,
            source_event_id: Some(format!("usage:{id}")),
            kind: EventKind::ModelUsage {
                message_id: id.to_string(),
                model: "model-x".to_string(),
                at_ms,
                input_tokens: input,
                output_tokens: 0,
                cache_write_tokens: 0,
                cache_read_tokens: 0,
            },
        })
        .expect("append");
}

/// A worker's task of `mission` and its execution 1 started: the
/// worker's agent and session.
fn started_worker(store: &spawn_postgres::PostgresStore, mission: i64) -> (String, String) {
    use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, Source};
    use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
    use spawn_core::port::EventLog;
    let task = store
        .task_assign(mission, "ephemeral", "w1", "brief", "default")
        .expect("a task");
    let (agent, session) = (
        format!("agent_worker_w1_{task}"),
        format!("session_worker_w1_{task}"),
    );
    store
        .append(NewEvent {
            agent_id: AgentId::new(&agent).expect("valid agent"),
            session_id: SessionId::new(&session).expect("valid session"),
            execution_id: Some(ExecutionId::for_command(CommandId(1))),
            source: Source::Claude,
            source_event_id: Some("start-1".to_string()),
            kind: EventKind::ExecutionStarted {
                engine: ENGINE.to_string(),
                workspace: WorkspaceId::new("1:/workspaces/1").expect("valid"),
                command_id: CommandId(1),
                fork: None,
                model: ModelProfile::Default,
                transcript_from: None,
                launch: None,
            },
        })
        .expect("started");
    (agent, session)
}

/// GitHub #64, through the real store: `/api/cost`'s window also says
/// the window of equal length before it, its trend by the hour (24h) or
/// the day (7d), and each budgeted mission's spend of the UTC day.
#[test]
fn a_cost_window_says_the_window_before_its_trend_and_the_budgets() {
    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 24 * HOUR;
    in_test_schema(|_owner, store| {
        let mission = store
            .mission_add("Budgeted work", &json!([]), "human")
            .expect("a mission");
        store
            .mission_configure(
                mission,
                None,
                "review",
                Some(&json!({"daily_usd": 2.5})),
                None,
                &[],
            )
            .expect("a daily budget");
        let (agent, session) = started_worker(store, mission);
        let now = store.database_now_ms().expect("now");
        // Today (UTC) $3.00; last night, just before the UTC day and
        // inside the last 24 h, $0.60 (not today's budget); 30 h ago
        // $1.50 (the 24h window's previous one); 10 days ago $0.30 (the
        // week's previous window).
        let day_start = now - now.rem_euclid(DAY);
        let calls = [
            ("today", (now - 1000).max(day_start), 1_000_000, 3.0),
            ("last_night", day_start - 1, 200_000, 0.6),
            ("yesterday", now - 30 * HOUR, 500_000, 1.5),
            ("ancient", now - 10 * DAY, 100_000, 0.3),
        ];
        for (id, at_ms, input, _usd) in calls {
            spend(store, &agent, &session, id, at_ms, input);
        }
        let prices = json!({"model-x": {"input": 3, "output": 15, "cache_write": 3.75, "cache_read": 0.3}});
        assert_eq!(store.cost_record(&prices).expect("record"), 4);
        let usd = |value: &serde_json::Value| value.as_f64().unwrap_or(f64::NAN);
        let near = |value: &serde_json::Value, expected: f64, what: &str| {
            assert!(
                (usd(value) - expected).abs() < 1e-9,
                "{what}: {value}, expected {expected}"
            );
        };
        for (name, length_ms, steps, step_ms, before) in
            [("24h", DAY, 24, HOUR, 1.5), ("7d", 7 * DAY, 7, DAY, 0.3)]
        {
            let q = spawn_postgres::ReconciliationQuery::default();
            let answer = crate::cost::window(store, name, length_ms, &q).expect("the window");
            let since = answer["since_ms"].as_i64().expect("since");
            let previous = &answer["previous"];
            assert_eq!(
                previous["since_ms"],
                json!(since - length_ms),
                "{name}: {answer}"
            );
            assert_eq!(previous["until_ms"], json!(since), "{name}: {answer}");
            near(
                &previous["total"]["usd"],
                before,
                &format!("{name}: the window before"),
            );
            assert_eq!(previous["landed"], json!(0), "{name}: {answer}");
            assert_eq!(answer["trend_step_ms"], json!(step_ms), "{name}: {answer}");
            let trend = answer["trend"].as_array().expect("a trend");
            assert_eq!(trend.len(), steps, "{name}: {answer}");
            for (index, step) in (0_i64..).zip(trend) {
                assert_eq!(
                    step["since_ms"],
                    json!(since + index * step_ms),
                    "{name}: {answer}"
                );
            }
            // Each call in the step its time falls in, nothing elsewhere.
            let until = answer["until_ms"].as_i64().expect("until");
            let mut expected = vec![0.0; steps];
            for (_id, at_ms, _input, usd) in calls {
                if at_ms >= since && at_ms < until {
                    expected
                        [usize::try_from((at_ms - since) / step_ms).expect("in the window")] +=
                        usd;
                }
            }
            for (index, (step, usd)) in trend.iter().zip(expected).enumerate() {
                near(&step["usd"], usd, &format!("{name}: step {index}"));
            }
            let budgets = answer["budgets"].as_array().expect("budgets");
            assert_eq!(budgets.len(), 1, "{name}: {answer}");
            assert_eq!(budgets[0]["mission"], json!(mission), "{name}: {answer}");
            near(
                &budgets[0]["budget_usd"],
                2.5,
                &format!("{name}: the budget"),
            );
            near(
                &budgets[0]["spent_usd"],
                3.0,
                &format!("{name}: today's spend alone, from the UTC day's start"),
            );
            // The other sessions' part: there, apart, and empty here.
            assert_eq!(answer["sessions"]["rows"], json!([]), "{name}: {answer}");
            near(
                &answer["sessions"]["total"]["usd"],
                0.0,
                &format!("{name}: sessions"),
            );
        }
    });
}

#[test]
fn a_cost_mission_row_carries_its_name_as_the_missions_board_gives_it() {
    in_test_schema(|_owner, store| {
        let supply = store
            .mission_add(
                "Owner work on Supply PA: changes the owner reviews.",
                &json!(["/x/supply.git"]),
                "human",
            )
            .expect("a mission");
        let docs = store
            .mission_add("Docs: rewrite the guide.", &json!([]), "human")
            .expect("a mission");
        // A task of the first mission alone: the second is named all
        // the same, with none of its tasks in the answer.
        let task = store
            .task_assign(supply, "ephemeral", "w1", "Goal: one change.", "default")
            .expect("a task");
        let mut board = store.mission_board(50).expect("the board");
        super::labels::label_board(&mut board);
        let board_name = |id: i64| {
            board["missions"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|mission| mission["id"] == id)
                .map_or_else(
                    || panic!("no mission {id} on the board: {board}"),
                    |mission| mission["mission_name"].clone(),
                )
        };
        let mut answer = json!({
            "missions": [
                {"mission": supply, "usd": 1.0},
                {"mission": docs, "usd": 0.5},
                {"mission": 999_999, "usd": 0.1},
            ],
            "tasks": [{"task": task, "mission": supply, "usd": 1.0}],
        });
        super::label_cost_tasks(store, &mut answer).expect("labelled");
        let name = |index: usize| answer["missions"][index]["name"].clone();
        assert_eq!(name(0), json!("Supply PA · owner work"), "{answer}");
        assert_eq!(name(0), board_name(supply), "{answer}");
        assert_eq!(name(1), board_name(docs), "{answer}");
        assert!(name(1).is_string(), "{answer}");
        assert_eq!(name(2), serde_json::Value::Null, "not in the record");
        assert!(answer["tasks"][0]["label"].is_string(), "{answer}");
    });
}

/// GitHub #728, through the HTTP handler: `/api/cost` carries the
/// per-execution usage coverage the Cost page shows, joining a remote
/// agent job to the same cost record by execution id. The existing
/// window figures are unchanged beside it.
#[test]
fn the_cost_answer_carries_per_execution_usage_coverage() {
    in_test_schema(|owner, store| {
        let now = store.database_now_ms().expect("now");
        let mut db = postgres::Client::connect(owner, postgres::NoTls).expect("the owner");
        db.execute(
            "insert into spawn_node_state (name, node_id, pubkey, status, beat)
             values ('n252', repeat('a', 64), decode(repeat('ab', 32), 'hex'), 'active',
                     '{\"node_version\":\"0.1.25\"}'::jsonb)",
            &[],
        )
        .expect("a node");
        db.execute(
            "insert into spawn_remote_jobs
                 (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms,
                  finished_at_ms, exit_code, attempts, node_id)
             values ('agent-728-api-0001', 'agent', 'completed', 1, 42,
                     '{\"inputs\":{\"engine\":\"claude\",\"model\":\"claude-opus-5-5\"}}'::jsonb,
                     $1, $2, 0, 1, repeat('a', 64))",
            &[&(now - 3_600_000), &(now - 60_000)],
        )
        .expect("a remote agent job");
        db.execute(
            "insert into spawn_cost_messages
                 (message_id, execution_id, agent_id, session_id, task_id, mission_id,
                  model, at_ms, input_tokens, output_tokens, cache_write_tokens,
                  cache_read_tokens, usd, rates, event_id, event_at_ms, recorded_at_ms)
             values ('msg-api-1', 'exec_agent-728-api-0001', 'agent_term_api',
                     'session_term_api', 42, 1, 'claude-sonnet-4-5', $1,
                     1000000, 0, 0, 0, 3,
                     '{\"input\":3,\"output\":15,\"cache_write\":3.75,\"cache_read\":0.3}'::jsonb,
                     1, $1, $1)",
            &[&(now - 120_000)],
        )
        .expect("the message");
        let answer = super::with_reader_url(owner, || super::cost("window=24h"))
            .expect("the cost answer");
        let coverage = &answer["coverage"];
        assert_eq!(coverage["total"], json!(1), "{answer}");
        assert_eq!(coverage["with_usage"], json!(1), "{answer}");
        assert_eq!(coverage["collected"], json!(1), "{answer}");
        assert_eq!(coverage["missing"], json!(0), "{answer}");
        let row = &coverage["executions"][0];
        assert_eq!(row["job"], json!("agent-728-api-0001"), "{answer}");
        assert_eq!(
            row["execution"],
            json!("exec_agent-728-api-0001"),
            "{answer}"
        );
        assert_eq!(row["coverage"], json!("collected"), "{answer}");
        assert_eq!(row["requested_model"], json!("claude-opus-5-5"), "{answer}");
        assert_eq!(
            row["reported_models"],
            json!(["claude-sonnet-4-5"]),
            "{answer}"
        );
        assert_eq!(row["model_mismatch"], json!(true), "{answer}");
        assert!(
            answer["total"]["usd"].as_f64().unwrap_or_default() >= 3.0,
            "the window's figures are unchanged: {answer}"
        );
    });
}


fn objective(id: u32, recurring: bool) -> Task {
    Task::for_test(id, recurring)
}

fn task(
    id: i64,
    objective: u32,
    state: &str,
    at: i64,
    metric: Option<&str>,
) -> serde_json::Value {
    json!({"id": id, "objective": objective, "state": state, "updated_at_ms": at,
           "metric": metric, "revisions": 0, "gates": []})
}

#[test]
fn objectives_read_their_status_from_landed_tasks() {
    let tasks = [
        task(13, 2, "revise", 40, None),
        task(
            12,
            2,
            "landed",
            30,
            Some("METRIC ingest_total_ns baseline=1200 candidate=1021"),
        ),
        task(
            11,
            2,
            "landed",
            20,
            Some("METRIC ingest_total_ns baseline=1573 candidate=1200"),
        ),
        task(10, 1, "landed", 10, None),
    ];
    let one_shot = objective_json(&objective(1, false), &tasks, None);
    assert_eq!(one_shot["status"], "solved");
    let recurring = objective_json(&objective(2, true), &tasks, None);
    assert_eq!(recurring["status"], "met");
    assert_eq!(recurring["current"], 1021.0);
    assert_eq!(recurring["tasks"], json!([13, 12, 11]));
    let landings = recurring["landings"].as_array().expect("landings");
    assert_eq!(landings.len(), 2);
    // Oldest first: the chart reads them in order.
    assert_eq!(landings[0]["task"], 11);
    assert_eq!(landings[0]["baseline"], 1573.0);
    assert_eq!(landings[1]["candidate"], 1021.0);
    let untouched = objective_json(&objective(3, false), &tasks, None);
    assert_eq!(untouched["status"], "open");
    assert_eq!(untouched["landings"], json!([]));
    assert!(untouched["adt_contract"].is_null());
    let mut contracted = objective(4, false);
    contracted.adt_contract = Some(AdtContract {
        summary: "one closed enum".to_string(),
        types: vec!["enum Kind".to_string()],
        invariants: vec!["no duplicate rows".to_string()],
    });
    let row = objective_json(&contracted, &tasks, None);
    assert_eq!(
        row["adt_contract"],
        json!({"summary": "one closed enum", "types": ["enum Kind"],
               "invariants": ["no duplicate rows"]})
    );
}

/// An owner-judged objective is shown as the owner's, and is never what
/// the mission assigns next.
#[test]
fn an_owner_judged_objective_is_the_owners_on_the_board() {
    let mut owner = objective(1, false);
    owner.owner_judged = true;
    // The rows as the board builds them, and then through a real
    // backlog directory below.
    let owner_row = objective_json(&owner, &[], None);
    let fleet_row = objective_json(&objective(2, false), &[], None);
    assert_eq!(
        objective_json(&objective(1, false), &[], None)["status"],
        "open"
    );
    assert_eq!(owner_row["status"], "owner");
    assert_eq!(owner_row["owner_judged"], true);
    assert_eq!(fleet_row["status"], "open");
    assert_eq!(fleet_row["owner_judged"], false);
    // `next_objective` is the first "open" row: the owner's is not it.
    let rows = [owner_row, fleet_row];
    let next = rows
        .iter()
        .find(|row| row["status"] == "open")
        .map(|row| row["id"].clone());
    assert_eq!(next, Some(json!(2)));
    // Through the mission's own backlog: the owner's objective is shown
    // as the owner's and is not what the mission assigns next.
    let dir = std::env::temp_dir().join(format!("spawn-board-owner-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(
        dir.join("029.json"),
        r#"{"id": 29, "title": "the owner's", "prompt": "p", "owner_judged": true}"#,
    )
    .expect("write");
    std::fs::write(
        dir.join("030.json"),
        r#"{"id": 30, "title": "the fleet's", "prompt": "p"}"#,
    )
    .expect("write");
    let board = with_objectives(json!({
        "id": 4,
        "objectives": {"backlog": dir.to_str()},
        "tasks": [],
    }));
    assert_eq!(board["backlog_error"], json!(null));
    assert_eq!(board["next_objective"], json!(30), "not the owner's");
    let rows = board["objectives"].as_array().expect("rows");
    assert_eq!(rows[0]["id"], json!(29));
    assert_eq!(rows[0]["status"], "owner");
    assert_eq!(rows[0]["owner_judged"], json!(true));
    assert_eq!(rows[1]["status"], "open");
    assert_eq!(rows[1]["owner_judged"], json!(false));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A control plane with no mirror of the source (`gcp-edge`) reads a
/// relative backlog from the integrator's snapshot
/// (`feature_map_live.backlog`): on the board, in an objective's prompt,
/// and with no lock file made beside the absent mirror.
#[test]
fn a_relative_backlog_without_a_mirror_is_read_from_its_snapshot() {
    let root = std::env::temp_dir().join(format!(
        "spawn-board-snapshot-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a workspace root without mirrors");
    let snapshot = json!({"path": "rsi/backlog", "files": [
        {"path": "rsi/backlog/002.json", "text": r#"{"id": 2, "title": "Two", "prompt": "b"}"#},
        {"path": "rsi/backlog/001.json", "text": r#"{"id": 1, "title": "One", "prompt": "a"}"#},
    ]});
    let mission = json!({"id": 7, "sources": ["/srv/acme.git"], "tasks": [],
                         "objectives": {"backlog": "rsi/backlog/"},
                         "feature_map_live": {"backlog": snapshot}});

    let tasks = load_mission_backlog(&mission, &snapshot, "rsi/backlog/", Some(&root))
        .expect("read from the snapshot");
    let ids: Vec<u32> = tasks.iter().map(|task| task.id).collect();
    assert_eq!(ids, [1, 2], "by id");
    let made: Vec<_> = std::fs::read_dir(&root).expect("the root").collect();
    assert!(
        made.is_empty(),
        "no .sources-*.lock or mirror made: {made:?}"
    );
    // A snapshot of another directory is none: the mirror is read.
    let other = json!({"path": "rsi/other", "files": []});
    assert!(load_mission_backlog(&mission, &other, "rsi/backlog", Some(&root)).is_err());

    let board = with_objectives(mission.clone());
    assert_eq!(board["backlog_error"], json!(null), "{board}");
    assert_eq!(board["objectives"][0]["title"], "One");
    assert_eq!(board["objectives"][1]["title"], "Two");
    let live = json!({"7": {"backlog": snapshot}});
    let answer = objective_prompt(&json!([mission]), &live, 7, 2).expect("the objective");
    assert_eq!(
        (answer["title"].as_str(), answer["prompt"].as_str()),
        (Some("Two"), Some("b"))
    );
    assert!(objective_prompt(&json!([]), &live, 7, 2).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

/// A backlog directory that has been moved or deleted is named, not
/// silently read as an empty backlog: the feature map must not render
/// four empty columns as "no capabilities" without saying why.
#[test]
fn a_backlog_directory_that_is_gone_is_named_on_the_board() {
    let missing = std::env::temp_dir().join(format!(
        "spawn-board-gone-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&missing);
    let board = with_objectives(json!({
        "id": 4,
        "gate": "/g",
        "objectives": {"backlog": missing.display().to_string()},
        "tasks": [],
    }));
    let error = board["backlog_error"].as_str().expect("named");
    assert!(
        error.starts_with(&format!("read {}: ", missing.display())),
        "{error}"
    );
    assert_eq!(board["objectives"], json!([]));
}

#[test]
fn migrated_spawn_mission_resolves_local_backlog_fallback() {
    let dir = backlog_dir("board-migrated-fallback", &[1], &[]);
    let missing = "/home/old-host/.local/share/spawn-rsi/controllers/spawn/rsi/backlog";
    let mission = json!({
        "id": 4,
        "sources": ["https://github.com/thinkseek/spawn.git"],
    });
    let (objectives, backlog, error, used_fallback, configured) =
        super::resolve_mission_backlog_with(&mission, missing, None, Some(dir.clone()));
    assert_eq!(objectives.len(), 1);
    assert_eq!(backlog.as_deref(), Some(dir.to_str().unwrap()));
    assert_eq!(error, None);
    assert!(used_fallback);
    assert_eq!(configured.as_deref(), Some(missing));

    let external = json!({
        "id": 9,
        "sources": ["https://github.com/other/project.git"],
    });
    let (ext_obj, ext_backlog, ext_err, ext_fb, _) =
        super::resolve_mission_backlog_with(&external, missing, None, Some(dir.clone()));
    assert!(ext_obj.is_empty());
    assert_eq!(ext_backlog.as_deref(), Some(missing));
    assert!(ext_err.is_some());
    assert!(!ext_fb);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_recurring_objective_above_its_target_stays_open() {
    let tasks = [task(
        11,
        2,
        "landed",
        20,
        Some("METRIC ingest_total_ns baseline=1573 candidate=1200"),
    )];
    let recurring = objective_json(&objective(2, true), &tasks, None);
    assert_eq!(recurring["status"], "open");
    assert_eq!(recurring["current"], 1200.0);
}

/// A backlog of `ids` in a fresh directory, each objective's JSON
/// extended by `extra` (its id's entry).
fn backlog_dir(name: &str, ids: &[u32], extra: &[(u32, &str)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("spawn-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    for id in ids {
        let more = extra
            .iter()
            .find(|(of, _)| of == id)
            .map_or("", |(_, more)| *more);
        std::fs::write(
            dir.join(format!("{id:03}.json")),
            format!(r#"{{"id": {id}, "title": "o{id}", "prompt": "p"{more}}}"#),
        )
        .expect("write");
    }
    dir
}

/// An objective the integrator recorded solved on the base reads as
/// solved and names its record; `next_objective` is the integrator's
/// own choice: not solved, not in flight, yields behind the others.
#[test]
fn an_objective_solved_on_the_base_is_solved_and_next_is_the_integrators_choice() {
    let dir = backlog_dir("board-solved", &[1, 2, 3, 4, 5], &[]);
    let board = with_objectives(json!({
        "id": 1,
        "gate": "/g",
        "objectives": {"backlog": dir.to_str()},
        "tasks": [
            task(4, 4, "cancelled", 40, None),
            task(3, 3, "reported", 30, None),
            task(2, 2, "cancelled", 20, None),
            task(1, 1, "landed", 10, None),
        ],
        "solved_on_base": [{"event": 77, "objective": 2, "task": 2, "base": "b0", "at_ms": 5}],
        "outcomes": [
            {"type": "task.gated", "task": 4, "objective": 4, "verdict": "rejected"},
            {"type": "task.gated", "task": 4, "objective": 4, "verdict": "rejected"},
            {"type": "task.gated", "task": 4, "objective": 4, "verdict": "rejected"},
            {"type": "task.cancelled", "task": 4, "objective": 4, "yielded": true},
        ],
    }));
    let rows = board["objectives"].as_array().expect("rows");
    let statuses: Vec<&serde_json::Value> = rows.iter().map(|row| &row["status"]).collect();
    assert_eq!(statuses, ["solved", "solved", "open", "open", "open"]);
    assert_eq!(
        rows[1]["solved_on_base"],
        json!({"event": 77, "task": 2, "base": "b0", "at_ms": 5})
    );
    for at in [0, 2, 3, 4] {
        assert_eq!(
            rows[at]["solved_on_base"],
            serde_json::Value::Null,
            "row {at}"
        );
    }
    // Its landings are a landing's only; the record is not one.
    assert_eq!(rows[1]["landings"], json!([]));
    assert_eq!(board["next_objective"], json!(5));
    // The inputs are taken out of the row.
    assert!(board.get("outcomes").is_none());
    assert!(board.get("solved_on_base").is_none());
    let summary = rsi_summary(&board);
    assert_eq!(summary["objectives"]["open"], 3);
    assert_eq!(summary["objectives"]["solved"], 2);
    assert_eq!(summary["next_objective"], 5);

    // Without objective 5, the yielded 4 is next; with 4 in flight too,
    // nothing is.
    let dir4 = backlog_dir("board-solved-4", &[1, 2, 3, 4], &[]);
    let mut mission = json!({
        "id": 1, "gate": "/g", "objectives": {"backlog": dir4.to_str()},
        "tasks": [task(1, 1, "landed", 10, None)],
        "solved_on_base": [{"event": 77, "objective": 2, "task": 2, "base": "b0"}],
    });
    mission["tasks"]
        .as_array_mut()
        .expect("tasks")
        .push(task(3, 3, "delivered", 30, None));
    assert_eq!(with_objectives(mission.clone())["next_objective"], json!(4));
    mission["tasks"]
        .as_array_mut()
        .expect("tasks")
        .push(task(5, 4, "accepted", 50, None));
    assert_eq!(
        with_objectives(mission)["next_objective"],
        serde_json::Value::Null
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir4);
}

/// The row's `solved_on_base` carries `at_ms`, the time of the
/// integrator's `objective.solved` record, which the RSI page's
/// Landings card places the objective at (web/src/rsiProgress.ts).
#[test]
fn solved_on_base_carries_the_records_time() {
    let dir = backlog_dir("board-solved-at", &[1, 2], &[]);
    let board = with_objectives(json!({
        "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()},
        "tasks": [task(1, 1, "landed", 10, None)],
        "solved_on_base": [{"event": 9, "objective": 2, "task": 7, "base": "b",
                            "at_ms": 1_793_724_858_211_i64}],
    }));
    let row = &board["objectives"][1];
    assert_eq!(row["status"], "solved");
    assert_eq!(row["solved_on_base"]["at_ms"], json!(1_793_724_858_211_i64));
    assert_eq!(row["solved_on_base"]["task"], json!(7));
    assert_eq!(
        board["objectives"][0]["solved_on_base"],
        serde_json::Value::Null
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `after` is obeyed against records solved on the base; a held
/// objective is not next until the mission is configured again.
#[test]
fn next_objective_obeys_order_holds_and_only_its_own_records() {
    let dir = backlog_dir("board-order", &[1, 2, 3], &[(1, r#", "after": [2]"#)]);
    // Objective 2 open: 1 waits for it, so 2 is next.
    let open = with_objectives(json!({
        "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()}, "tasks": [],
    }));
    assert_eq!(open["next_objective"], json!(2));
    // Objective 2 solved on the base: 1 may go.
    let solved = with_objectives(json!({
        "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()}, "tasks": [],
        "solved_on_base": [{"event": 9, "objective": 2, "task": 7, "base": "b"}],
    }));
    assert_eq!(solved["objectives"][1]["status"], "solved");
    assert_eq!(solved["next_objective"], json!(1));
    // Objective 1 held after a second overrun, not configured since:
    // 3 is next; a newer configure ends the hold.
    let held = json!({
        "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()}, "tasks": [],
        "configured_ms": 100,
        "solved_on_base": [{"event": 9, "objective": 2, "task": 7, "base": "b"}],
        "outcomes": [{"type": "task.over_budget", "task": 8, "objective": 1,
                      "chain": true, "at_ms": 200}],
    });
    assert_eq!(with_objectives(held.clone())["next_objective"], json!(3));
    let mut configured = held;
    configured["configured_ms"] = json!(300);
    assert_eq!(with_objectives(configured)["next_objective"], json!(1));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Objective 210: an objective retired by hand reads as `retired`
/// whatever its kind (a recurring one with no value too), its row
/// carries the mission's `retired` row of it, every other row carries
/// null, and `next_objective` never names it.
#[test]
fn a_retired_objective_is_retired_and_never_next() {
    let dir = backlog_dir(
        "board-retired",
        &[1, 2, 3],
        &[(
            2,
            r#", "recurring": true, "metric": "m_ms", "target": 1, "direction": "lower""#,
        )],
    );
    let retired = json!([
        {"objective": 1, "by": "lead", "reason": "renumbered", "caller": "owner", "at_ms": 5},
        {"objective": 2, "by": "lead", "reason": "parked", "caller": "spawn_supervisor",
         "at_ms": 6},
        {"objective": 9, "by": "lead", "reason": "gone", "caller": "owner", "at_ms": 7},
    ]);
    let board = with_objectives(json!({
        "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()}, "tasks": [],
        "retired": retired,
    }));
    assert_eq!(board["objectives"][0]["status"], "retired");
    assert_eq!(board["objectives"][0]["retired"], retired[0]);
    assert_eq!(board["objectives"][1]["status"], "retired", "recurring");
    assert_eq!(
        board["objectives"][1]["retired"]["caller"],
        "spawn_supervisor"
    );
    assert_eq!(board["objectives"][2]["status"], "open");
    assert!(board["objectives"][2]["retired"].is_null());
    assert_eq!(board["retired"], retired, "the mission keeps its list");
    assert_eq!(board["next_objective"], json!(3));
    // With 3 in flight, nothing is next.
    let busy = with_objectives(json!({
        "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()},
        "tasks": [task(4, 3, "delivered", 10, None)], "retired": retired,
    }));
    assert_eq!(busy["next_objective"], serde_json::Value::Null);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_board_gets_each_tasks_last_gate_and_keeps_its_stages() {
    let stages = json!([{"stage": "assigned", "at_ms": 1},
                        {"stage": "delivered", "at_ms": 3_385_001, "took_ms": 3_385_000}]);
    let mut board = json!({"missions": [{"tasks": [{"id": 7, "stages": stages}, {"id": 8}]}]});
    with_last_gates(&mut board, &json!({"7": {"verdict": "accepted"}}));
    assert_eq!(
        board["missions"][0]["tasks"][0]["last_gate"]["verdict"],
        "accepted"
    );
    assert_eq!(board["missions"][0]["tasks"][0]["stages"], stages);
    assert!(board["missions"][0]["tasks"][1]["last_gate"].is_null());
}

/// Objective 211: a delivered task carries its activity; every other
/// task, and a delivered one the read has none for, carries null.
#[test]
fn a_delivered_task_carries_its_activity_and_every_other_null() {
    let mut board = json!({"missions": [{"tasks": [
        {"id": 1, "state": "delivered"},
        {"id": 2, "state": "reported"},
        {"id": 3, "state": "delivered"},
    ]}]});
    let found = json!({"since_ms": 10, "at_ms": 20, "event": "tool.completed",
                       "tool_calls": 2});
    with_activity(
        &mut board,
        &json!({"1": found, "2": {"since_ms": 1, "at_ms": null, "event": null,
                                  "tool_calls": 0}}),
    );
    let tasks = &board["missions"][0]["tasks"];
    assert_eq!(tasks[0]["activity"], found);
    assert!(tasks[1]["activity"].is_null(), "not delivered: null");
    assert!(tasks[2]["activity"].is_null(), "no activity read: null");
    assert!(
        tasks[2]
            .as_object()
            .expect("a task")
            .contains_key("activity"),
        "the key is always there"
    );
}

/// #729: a task carries the canonical agent job and the latest gate job
/// the ledger named, under its own `{agent, gate}`; every other task has
/// `remote` null and the key is always there.
#[test]
fn a_task_carries_its_canonical_agent_job_and_latest_gate() {
    let mut board = json!({"missions": [{"tasks": [
        {"id": 1, "state": "delivered"},
        {"id": 2, "state": "reported"},
        {"id": 3, "state": "assigned"},
    ]}]});
    let rows = json!([
        {"task": 1, "mission": 9, "mission_state": "active", "mission_halted": false,
         "mission_paused": false, "task_state": "delivered", "kind": "agent",
         "job": "job_a", "state": "dead_letter", "attempts": 1, "max_attempts": 2,
         "node": "n252", "enqueued_at_ms": 1, "leased_at_ms": 2,
         "lease_expires_ms": null, "grace_until_ms": null, "queue_deadline_ms": null,
         "finished_at_ms": 3, "timeout_ms": 1_000},
        {"task": 1, "mission": 9, "mission_state": "active", "mission_halted": false,
         "mission_paused": false, "task_state": "delivered", "kind": "gate",
         "job": "job_g", "state": "leased", "attempts": 1, "max_attempts": 1,
         "node": "n253", "enqueued_at_ms": 4, "leased_at_ms": 5,
         "lease_expires_ms": 9, "grace_until_ms": null, "queue_deadline_ms": null,
         "finished_at_ms": null, "timeout_ms": 2_000},
        {"task": 2, "mission": 9, "mission_state": "active", "mission_halted": false,
         "mission_paused": false, "task_state": "reported", "kind": "gate",
         "job": "job_g2", "state": "queued", "attempts": 0, "max_attempts": 1,
         "node": null, "enqueued_at_ms": 6, "leased_at_ms": null,
         "lease_expires_ms": null, "grace_until_ms": null, "queue_deadline_ms": 8,
         "finished_at_ms": null, "timeout_ms": 2_000},
    ]);
    with_task_jobs(&mut board, &rows);
    let tasks = &board["missions"][0]["tasks"];
    assert_eq!(tasks[0]["remote"]["agent"]["job"], "job_a");
    assert_eq!(tasks[0]["remote"]["agent"]["state"], "dead_letter");
    assert_eq!(tasks[0]["remote"]["agent"]["finished_at_ms"], 3);
    assert_eq!(tasks[0]["remote"]["gate"]["node"], "n253");
    assert_eq!(tasks[1]["remote"]["agent"], json!(null));
    assert_eq!(tasks[1]["remote"]["gate"]["state"], "queued");
    assert!(tasks[2]["remote"].is_null(), "no job read: null");
    assert!(
        tasks[2].as_object().expect("a task").contains_key("remote"),
        "the key is always there"
    );
}

#[test]
fn task_liveness_sets_generated_at_ms_and_distinguishes_task_states() {
    let now = 2_000_000_000;
    let min = 60_000;
    let mut board = json!({
        "missions": [
            {
                "id": 1,
                "gate": "/repo/rsi/scenarios",
                "tasks": [
                    {
                        "id": 10,
                        "state": "delivered",
                        "updated_at_ms": now - 3 * min,
                        "activity": { "since_ms": now - 5 * min, "at_ms": now - 3 * min, "tool_calls": 4 }
                    },
                    {
                        "id": 11,
                        "state": "delivered",
                        "updated_at_ms": now - 2 * min,
                        "activity": { "since_ms": now - 2 * min, "at_ms": null, "tool_calls": 0 }
                    },
                    {
                        "id": 12,
                        "state": "delivered",
                        "updated_at_ms": now - 12 * min,
                        "activity": { "since_ms": now - 18 * min, "at_ms": now - 12 * min, "tool_calls": 7 }
                    },
                    {
                        "id": 13,
                        "state": "delivered",
                        "updated_at_ms": now - 22 * min,
                        "activity": { "since_ms": now - 25 * min, "at_ms": now - 22 * min, "tool_calls": 1 }
                    },
                    {
                        "id": 14,
                        "state": "reported",
                        "stages": [{ "stage": "reported", "at_ms": now - min }]
                    },
                    {
                        "id": 15,
                        "state": "accepted",
                        "updated_at_ms": now - min
                    },
                    {
                        "id": 16,
                        "state": "landed",
                        "updated_at_ms": now - min
                    }
                ]
            },
            {
                "id": 2,
                "gate": null,
                "tasks": [
                    {
                        "id": 20,
                        "state": "accepted",
                        "updated_at_ms": now - min
                    }
                ]
            }
        ]
    });

    with_task_liveness(&mut board, now);
    assert_eq!(board["generated_at_ms"], now);

    let gated = &board["missions"][0]["tasks"];
    assert_eq!(gated[0]["liveness_state"], "active_working");
    assert_eq!(gated[0]["last_event_at_ms"], now - 3 * min);
    assert_eq!(gated[0]["silence_ms"], 3 * min);

    assert_eq!(gated[1]["liveness_state"], "briefed_quiet");
    assert_eq!(gated[1]["last_event_at_ms"], now - 2 * min);
    assert_eq!(gated[1]["silence_ms"], 2 * min);

    assert_eq!(gated[2]["liveness_state"], "briefed_quiet");
    assert_eq!(gated[2]["silence_ms"], 12 * min);

    assert_eq!(gated[3]["liveness_state"], "stalled");
    assert_eq!(gated[3]["silence_ms"], 22 * min);

    assert_eq!(gated[4]["liveness_state"], "waiting_review");
    assert_eq!(gated[4]["last_event_at_ms"], now - min);
    assert!(gated[4]["silence_ms"].is_null());

    assert_eq!(gated[5]["liveness_state"], "waiting_review");
    assert_eq!(gated[6]["liveness_state"], "terminal");

    let ungated = &board["missions"][1]["tasks"];
    assert_eq!(ungated[0]["liveness_state"], "terminal");
}
