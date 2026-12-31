use super::{Assignment, Client, TaskDifficulty, admin, json, record_control_at, store};

fn seed_funnel_jobs(client: &mut Client, m: i64, t0: i64, t_remote: i64, t_unleased: i64) {
    for (id, st, tid, enq, lea, fin) in [
        (
            "gate-funnel-01",
            "completed",
            t_remote,
            62_000,
            Some(70_000),
            89_000,
        ),
        (
            "gate-funnel-02",
            "completed",
            t_remote,
            7_325_000,
            Some(7_335_000),
            7_395_000,
        ),
        (
            "gate-funnel-03",
            "fallback_local",
            t_unleased,
            102_000,
            None,
            120_000,
        ),
    ] {
        let lea_ms = lea.map(|d| t0 + d);
        client
            .execute(
                "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms, leased_at_ms, finished_at_ms) \
                 values ($1, 'gate', $2, $3, $4, '{}'::jsonb, $5, $6, $7)",
                &[&id, &st, &m, &tid, &(t0 + enq), &lea_ms, &(t0 + fin)],
            )
            .unwrap();
    }
    client
        .batch_execute(
            "update mission_task_stage_facts f set recorded_at_ms = e.recorded_at_ms \
             from spawn_events e where e.session_id = 'session_control' and e.session_seq = f.session_seq",
        )
        .unwrap();
}

#[test]
fn eval_funnel_uses_matched_gate_enqueued_ms_and_keeps_fallback() {
    let (store, schema) = store("grading_eval_funnel_wait");
    let mut client = admin(&schema);
    let t0 = 1_798_000_000_000_i64;
    let m = store
        .mission_add("FunnelWait", &json!(["/tmp/repo.git"]), "human")
        .unwrap();
    let mut assign = |brief: &str| {
        let tid = store
            .task_assign_as(&Assignment {
                difficulty: i32::from(TaskDifficulty::L2.rank()),
                ..Assignment::new(m, "ephemeral", "w", brief, "default")
            })
            .unwrap();
        client
            .execute(
                "update mission_tasks set created_at_ms = $1 where id = $2",
                &[&t0, &tid],
            )
            .unwrap();
        tid
    };
    let (t_remote, t_local, t_unleased) = (assign("remote"), assign("local"), assign("unleased"));
    // Task 1: round-1 reported at +60s, 2h revision, round-2 gate enqueued +7325s, leased +7335s.
    // Task 2: local gate fallback (gate_ms stays ms, not /1000).
    // Task 3: unleased remote job (leased_at_ms null) must not pair enqueued_at_ms with local gate.
    for (rec, dt) in [
        (
            json!({"type": "task.reported", "id": t_remote, "report": "r1"}),
            60_000,
        ),
        (
            json!({"type": "task.gated", "id": t_remote, "verdict": "rejected", "gate_ms": 10_000}),
            90_000,
        ),
        (
            json!({"type": "task.reported", "id": t_remote, "report": "r2"}),
            7_320_000,
        ),
        (
            json!({"type": "task.gated", "id": t_remote, "verdict": "accepted", "gate_ms": 60_000}),
            7_395_000,
        ),
        (json!({"type": "task.landed", "id": t_remote}), 7_400_000),
        (
            json!({"type": "task.reported", "id": t_local, "report": "r1"}),
            100_000,
        ),
        (
            json!({"type": "task.gated", "id": t_local, "verdict": "accepted", "gate_ms": 30_000}),
            145_000,
        ),
        (json!({"type": "task.landed", "id": t_local}), 150_000),
        (
            json!({"type": "task.reported", "id": t_unleased, "report": "r1"}),
            100_000,
        ),
        (
            json!({"type": "task.gated", "id": t_unleased, "verdict": "accepted", "gate_ms": 20_000}),
            135_000,
        ),
        (json!({"type": "task.landed", "id": t_unleased}), 140_000),
    ] {
        record_control_at(&mut client, &rec, t0 + dt);
    }
    seed_funnel_jobs(&mut client, m, t0, t_remote, t_unleased);
    client
        .execute(
            "update mission_tasks set state = 'landed' where id = any($1)",
            &[&vec![t_remote, t_local, t_unleased]],
        )
        .unwrap();
    let telem = store.grading_eval_telemetry(t0 - 1_000, 100).unwrap();
    let get = |tid: i64| telem.funnel.iter().find(|s| s.task_id == tid).unwrap();
    let (s1, s2, s3) = (get(t_remote), get(t_local), get(t_unleased));
    assert_eq!(s1.reported_at_ms, Some(t0 + 60_000));
    assert_eq!(
        (
            s1.gate_enqueued_at_ms,
            s1.gate_start_at_ms,
            s1.gate_wait_ms()
        ),
        (Some(t0 + 7_325_000), Some(t0 + 7_335_000), Some(10_000))
    );
    assert_eq!(
        (
            s2.gate_enqueued_at_ms,
            s2.gate_start_at_ms,
            s2.gate_wait_ms()
        ),
        (None, Some(t0 + 115_000), Some(15_000))
    );
    assert_eq!(
        (
            s3.gate_enqueued_at_ms,
            s3.gate_start_at_ms,
            s3.gate_wait_ms()
        ),
        (None, Some(t0 + 115_000), Some(15_000))
    );
}
