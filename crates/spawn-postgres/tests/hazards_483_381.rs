//! PG16 contract tests for the Lane-1 hazard fixes:
//! - #381 `spawn_claim` max-attempts dead-lettering (with the
//!   `:waiting` exemption) and `spawn_lease_renew` fencing;
//! - #483 `spawn_task_delivered_remote`'s `p_auto` mission pause/halt check
//!   under the mission advisory lock.
//!
//! A real PostgreSQL is required (`SPAWN_TEST_DATABASE_URL`); each case runs
//! in a schema of its own via the shared harness, exactly like the rest of
//! the `spawn-postgres` suite.

use std::collections::BTreeMap;

use postgres::Client;
use serde_json::json;
use spawn_postgres::{DeliveryFence, RemoteDeliveryFence, RemoteJobKind, RemoteJobSpec};

mod common;
use common::{admin, store};

fn scalar<T>(client: &mut Client, sql: &str, params: &[&(dyn postgres::types::ToSql + Sync)]) -> T
where
    T: for<'a> postgres::types::FromSql<'a>,
{
    client.query_one(sql, params).expect("scalar query").get(0)
}

fn claim_row(
    client: &mut Client,
    worker: &str,
    ttl_ms: i64,
    max_attempts: i32,
) -> Option<(i64, i32)> {
    let rows = client
        .query(
            "select out_id, out_attempt from spawn_claim($1, $2, $3)",
            &[&worker, &ttl_ms, &max_attempts],
        )
        .expect("spawn_claim");
    rows.first().map(|row| {
        (
            row.get::<_, i64>("out_id"),
            row.get::<_, i32>("out_attempt"),
        )
    })
}

fn expire_lease(client: &mut Client, command: i64) {
    client
        .execute(
            "update spawn_commands set lease_until_ms = spawn_now_ms() where id = $1",
            &[&command],
        )
        .expect("expire lease");
}

fn command_state(client: &mut Client, command: i64) -> (String, i32, Option<String>) {
    let row = client
        .query_one(
            "select state, lease_attempt, error from spawn_commands where id = $1",
            &[&command],
        )
        .expect("command row");
    (
        row.get::<_, String>("state"),
        row.get::<_, i32>("lease_attempt"),
        row.get::<_, Option<String>>("error"),
    )
}

/// #381: a non-waiting command re-claimed past `max_attempts` is
/// dead-lettered to `failed` with a `command.finished` event instead of
/// being claimed forever; `spawn_lease_renew` extends the live attempt and
/// rejects a stale attempt.
#[test]
fn claim_max_attempts_dead_letters_poison_command_and_renews() {
    let (_store, schema) = store("haz_claim_cap");
    let mut client = admin(&schema);

    let cmd_a: i64 = scalar(
        &mut client,
        "select spawn_submit('tester', 'haz-key-a', 'agent-a', 'sess-a', \
         '{\"type\":\"key\",\"key\":\"enter\"}'::jsonb)",
        &[],
    );
    assert_eq!(cmd_a, 1);

    // Three claims, each followed by lease expiry (a worker crash / a
    // handler that never finishes): attempts 1, 2, 3.
    for expected_attempt in 1..=3 {
        let (id, attempt) = claim_row(&mut client, "w-cap", 60_000, 3).expect("claimed");
        assert_eq!(id, cmd_a);
        assert_eq!(attempt, expected_attempt);
        expire_lease(&mut client, cmd_a);
    }
    // The next pass runs the dead-letter sweep first: cmd_a (attempt 3 >=
    // cap 3) is failed and no command is claimable.
    assert!(claim_row(&mut client, "w-cap", 60_000, 3).is_none());
    let (state, attempt, error) = command_state(&mut client, cmd_a);
    assert_eq!(state, "failed");
    assert_eq!(attempt, 3);
    assert!(
        error
            .as_deref()
            .unwrap_or("")
            .contains("claim max attempts (3) exceeded"),
        "{error:?}"
    );
    let finished_events: i64 = scalar(
        &mut client,
        "select count(*) from spawn_events where session_id = 'sess-a' \
         and source_event_id = 'cmd_' || $1 || ':finished'",
        &[&cmd_a.to_string()],
    );
    assert_eq!(
        finished_events, 1,
        "the dead letter records command.finished"
    );

    // Lease renewal fences on the attempt and extends the deadline.
    let cmd_b: i64 = scalar(
        &mut client,
        "select spawn_submit('tester', 'haz-key-b', 'agent-b', 'sess-b', \
         '{\"type\":\"key\",\"key\":\"enter\"}'::jsonb)",
        &[],
    );
    let (id, attempt) = claim_row(&mut client, "w-cap", 60_000, 0).expect("claim b");
    assert_eq!((id, attempt), (cmd_b, 1));
    let renewed: bool = scalar(
        &mut client,
        "select spawn_lease_renew($1, $2, $3)",
        &[&cmd_b, &1_i32, &120_000_i64],
    );
    assert!(renewed, "the current attempt's lease is renewed");
    let wrong_attempt: bool = scalar(
        &mut client,
        "select spawn_lease_renew($1, $2, $3)",
        &[&cmd_b, &99_i32, &120_000_i64],
    );
    assert!(!wrong_attempt, "a stale attempt cannot renew the lease");
}

/// #381: a command the Bridge actively parks with a `cmd_<id>:waiting`
/// step (an input waiting for its turn / a kill to drain) is a legitimate
/// repeated claim and is exempt from the max-attempts dead-letter sweep.
#[test]
fn claim_cap_exempts_waiting_commands() {
    let (_store, schema) = store("haz_claim_waiting");
    let mut client = admin(&schema);

    let cmd: i64 = scalar(
        &mut client,
        "select spawn_submit('tester', 'haz-key-w', 'agent-w', 'sess-w', \
         '{\"type\":\"input\",\"text\":\"later\"}'::jsonb)",
        &[],
    );
    client
        .execute(
            "select spawn_append($1, $2, null, 'bridge', $3, '{}'::jsonb)",
            &[&"agent-w", &"sess-w", &format!("cmd_{cmd}:waiting")],
        )
        .expect("record the waiting step");

    for expected_attempt in 1..=4 {
        let (id, attempt) =
            claim_row(&mut client, "w-wait", 60_000, 3).expect("waiting command re-claimed");
        assert_eq!(id, cmd);
        assert_eq!(
            attempt, expected_attempt,
            "waiting claims keep incrementing"
        );
        expire_lease(&mut client, cmd);
    }
    let (state, attempt, _error) = command_state(&mut client, cmd);
    assert_ne!(
        state, "failed",
        "a parked waiting command is never dead-lettered"
    );
    assert_eq!(attempt, 4);
}

/// A valid unattended runtime-2 agent job for `task`/`mission`, shaped like
/// the remote-jobs suite's canonical `agent_job`.
fn hazard_job(job_id: &str, task: i64, mission: i64) -> RemoteJobSpec {
    let mut cost = BTreeMap::from([("agent_claude".to_string(), 1)]);
    cost.insert("tmpfs_mb".to_string(), 32_768);
    RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: Some(mission),
        task_id: Some(task),
        spec: json!({"timeout_s": 14_400,
                     "inputs": {"engine": "claude", "terminal": job_id,
                                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                                "prompt_mode": "oneshot"}}),
        requires: BTreeMap::new(),
        cost,
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    }
}

fn worker_facts(client: &mut Client, task: i64) -> (i32, String, String) {
    let row = client
        .query_one(
            "select revisions, agent_id, session_id from mission_tasks where id = $1",
            &[&task],
        )
        .expect("task worker facts");
    (
        row.get::<_, i32>("revisions"),
        row.get::<_, String>("agent_id"),
        row.get::<_, String>("session_id"),
    )
}

fn job_count(client: &mut Client, job_id: &str) -> i64 {
    scalar(
        client,
        "select count(*) from spawn_remote_jobs where job_id = $1",
        &[&job_id],
    )
}

fn set_mission_paused(client: &mut Client, mission: i64, paused: bool) {
    if paused {
        client
            .execute(
                "update mission_missions set pause_event = 1 where id = $1",
                &[&mission],
            )
            .expect("pause mission");
    } else {
        client
            .execute(
                "update mission_missions set pause_event = null, halted = null where id = $1",
                &[&mission],
            )
            .expect("unpause mission");
    }
}

fn set_mission_halted(client: &mut Client, mission: i64, halted: bool) {
    client
        .execute(
            "update mission_missions set halted = case when $2 then 'auto test halt' else null end \
             where id = $1",
            &[&mission, &halted],
        )
        .expect("halt mission");
}

/// #483: an AUTOMATIC re-dispatch (`p_auto = true`) is refused by the
/// lock-held check inside `spawn_task_delivered_remote` while the mission is
/// paused or halted: the function returns false and queues no job. The check
/// runs under the same per-mission advisory lock the pause/halt paths take.
#[test]
fn auto_delivery_is_refused_while_mission_paused_or_halted() {
    let (store, schema) = store("haz_auto_paused");
    let mut client = admin(&schema);
    let mission = store
        .mission_add("Hazard auto paused", &json!([]), "human")
        .expect("mission");
    let task = store
        .task_assign(mission, "ephemeral", "worker-haz", "fix it", "default")
        .expect("task");
    let (revisions, agent, session) = worker_facts(&mut client, task);
    let fence = DeliveryFence {
        revisions,
        agent_id: agent.as_str(),
        session_id: session.as_str(),
    };

    // Paused: the atomic p_auto gate returns false, nothing enqueued.
    set_mission_paused(&mut client, mission, true);
    let job = hazard_job("haz-auto-paused-1", task, mission);
    let delivered = store
        .task_delivered_remote_as_built(
            task,
            &fence,
            &job,
            &RemoteDeliveryFence {
                auto: true,
                ..RemoteDeliveryFence::default()
            },
        )
        .expect("delivery call");
    assert!(
        !delivered,
        "automatic delivery must be refused while paused"
    );
    assert_eq!(job_count(&mut client, "haz-auto-paused-1"), 0);

    // Halted (and still paused): likewise refused.
    set_mission_halted(&mut client, mission, true);
    let job = hazard_job("haz-auto-halted-1", task, mission);
    let delivered = store
        .task_delivered_remote_as_built(
            task,
            &fence,
            &job,
            &RemoteDeliveryFence {
                auto: true,
                ..RemoteDeliveryFence::default()
            },
        )
        .expect("delivery call");
    assert!(
        !delivered,
        "automatic delivery must be refused while halted"
    );
    assert_eq!(job_count(&mut client, "haz-auto-halted-1"), 0);
}

/// #483: the p_auto gate is specific to automatic re-dispatch. A MANUAL
/// operator delivery (`auto = false`) on a paused mission still proceeds
/// (the operator's command surfaces the state), and an automatic delivery
/// on an open, unpaused mission proceeds and queues the job.
#[test]
fn manual_delivery_bypasses_pause_gate_and_auto_proceeds_when_open() {
    // Manual delivery while paused: p_auto=false skips the new predicate.
    let (store, schema) = common::store("haz_manual_paused");
    let mut client = admin(&schema);
    let mission = store
        .mission_add("Hazard manual paused", &json!([]), "human")
        .expect("mission");
    let task = store
        .task_assign(mission, "ephemeral", "worker-manual", "fix it", "default")
        .expect("task");
    let (revisions, agent, session) = worker_facts(&mut client, task);
    let fence = DeliveryFence {
        revisions,
        agent_id: agent.as_str(),
        session_id: session.as_str(),
    };
    set_mission_paused(&mut client, mission, true);
    let job = hazard_job("haz-manual-paused-1", task, mission);
    let delivered = store
        .task_delivered_remote_as_built(task, &fence, &job, &RemoteDeliveryFence::default())
        .expect("manual delivery call");
    assert!(
        delivered,
        "a manual operator delivery is not gated by p_auto"
    );
    assert_eq!(job_count(&mut client, "haz-manual-paused-1"), 1);

    // Automatic delivery on a fresh open mission proceeds.
    let (store2, schema2) = common::store("haz_auto_open");
    let mut client2 = admin(&schema2);
    let mission2 = store2
        .mission_add("Hazard auto open", &json!([]), "human")
        .expect("mission");
    let task2 = store2
        .task_assign(mission2, "ephemeral", "worker-open", "fix it", "default")
        .expect("task");
    let (revisions2, agent2, session2) = worker_facts(&mut client2, task2);
    let fence2 = DeliveryFence {
        revisions: revisions2,
        agent_id: agent2.as_str(),
        session_id: session2.as_str(),
    };
    let job2 = hazard_job("haz-auto-open-1", task2, mission2);
    let delivered = store2
        .task_delivered_remote_as_built(
            task2,
            &fence2,
            &job2,
            &RemoteDeliveryFence {
                auto: true,
                ..RemoteDeliveryFence::default()
            },
        )
        .expect("auto delivery call");
    assert!(delivered, "automatic delivery proceeds on an open mission");
    assert_eq!(job_count(&mut client2, "haz-auto-open-1"), 1);
}
