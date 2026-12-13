//! HTTP `/api/cost` reconciliation & task-filter tests (GitHub #733).

#![cfg(test)]

use serde_json::json;

use super::tests::in_test_schema;

/// GitHub #733 through `/api/cost` on `spawn_reader`: `task`, `allocation`
/// (`estimated_usd` vs `none`), bill reconciliation, and model identity.
#[test]
fn the_cost_answer_carries_reconciliation_and_task_filter() {
    in_test_schema(|owner, store| {
        let now = store.database_now_ms().expect("now");
        let m = store
            .mission_add("Recon", &json!(["/x/repo.git"]), "human")
            .expect("m");
        let task = store
            .task_assign(m, "ephemeral", "w1", "brief", "default")
            .expect("t");
        let mut db = postgres::Client::connect(owner, postgres::NoTls).expect("owner");
        db.execute(
            "insert into spawn_cost_messages (usage_source, message_id, execution_id, agent_id,
                session_id, task_id, mission_id, model, at_ms, input_tokens, output_tokens,
                cache_write_tokens, cache_read_tokens, usd, rates, event_id, event_at_ms,
                recorded_at_ms, requested_model, first_event_id)
             values ('claude', 'm-api-733', 'exec_api_733', 'agent_w1', 'session_w1', $1, $2,
                'claude-sonnet-4-5', $3, 1000000, 0, 0, 0, 3,
                '{\"input\":3,\"output\":15,\"cache_write\":3.75,\"cache_read\":0.3}'::jsonb,
                1, $3, $3, 'claude-opus-5-5', 1)",
            &[&task, &m, &(now - 60_000)],
        )
        .expect("msg");
        let bill = spawn_core::cost_reconcile::parse_bill_csv(
            &format!(
                "source,document_id,currency,period_start_ms,period_end_ms,amount\napi,inv-http-1,USD,{},{},3.50\n",
                now - 120_000,
                now + 60_000
            ),
            now,
        )
        .expect("bill");
        store.cost_bill_import(&bill).expect("import");
        let alloc = super::with_reader_url(owner, || {
            super::cost(&format!("window=24h&task={task}&allocation=estimated_usd"))
        })
        .expect("alloc");
        assert_eq!(
            alloc["reconciliation"]["summary"]["status"],
            json!("reconciled")
        );
        let row = &alloc["reconciliation"]["executions"][0];
        assert_eq!(
            (
                &row["requested_model"],
                &row["reported_model"],
                &row["attested_model"],
                &row["model_mismatch"]
            ),
            (
                &json!("claude-opus-5-5"),
                &json!("claude-sonnet-4-5"),
                &serde_json::Value::Null,
                &json!(true)
            )
        );
        assert!((row["allocated_actual_usd"].as_f64().unwrap_or_default() - 3.5).abs() < 1e-9);
        let rev = super::with_reader_url(owner, || {
            super::cost(&format!("window=24h&task={task}&allocation=none"))
        })
        .expect("rev");
        assert_eq!(
            rev["reconciliation"]["executions"][0]["allocated_actual_usd"],
            serde_json::Value::Null
        );
    });
}

/// Optional `?mission=<positive_i64>` filters `/api/cost` ledger, rows,
/// summary, budgets, coverage, and reconciliation strictly to that mission.
#[test]
fn the_cost_answer_filters_by_mission_and_rejects_non_positive_ids() {
    for bad in ["mission=0", "mission=-5", "mission=nope"] {
        let err = super::cost(&format!("window=24h&{bad}")).expect_err(bad);
        assert!(err.starts_with(super::BAD_REQUEST), "{bad}: {err}");
    }
    in_test_schema(|owner, store| {
        let now = store.database_now_ms().expect("now");
        let m1 = store
            .mission_add("Alpha Mission", &json!(["/x/alpha.git"]), "human")
            .expect("m1");
        let m2 = store
            .mission_add("Beta Mission", &json!(["/x/beta.git"]), "human")
            .expect("m2");
        store
            .mission_configure(
                m1,
                None,
                "review",
                Some(&json!({"daily_usd": 10.0})),
                None,
                &[],
            )
            .expect("b1");
        store
            .mission_configure(
                m2,
                None,
                "review",
                Some(&json!({"daily_usd": 20.0})),
                None,
                &[],
            )
            .expect("b2");
        let t1 = store
            .task_assign(m1, "ephemeral", "w1", "alpha task", "default")
            .expect("t1");
        let t2 = store
            .task_assign(m2, "ephemeral", "w2", "beta task", "default")
            .expect("t2");
        let mut db = postgres::Client::connect(owner, postgres::NoTls).expect("owner");
        db.execute(
            "insert into spawn_cost_messages (usage_source, message_id, execution_id, agent_id,
                session_id, task_id, mission_id, model, at_ms, input_tokens, output_tokens,
                cache_write_tokens, cache_read_tokens, usd, rates, event_id, event_at_ms,
                recorded_at_ms, first_event_id)
             values
               ('claude', 'm-alpha', 'exec_alpha', 'agent_alpha', 'session_alpha', $1, $2,
                'claude-sonnet-4-5', $5, 1000000, 0, 0, 0, 3,
                '{\"input\":3,\"output\":15,\"cache_write\":3.75,\"cache_read\":0.3}'::jsonb,
                1, $5, $5, 1),
               ('claude', 'm-beta', 'exec_beta', 'agent_beta', 'session_beta', $3, $4,
                'claude-sonnet-4-5', $5, 2000000, 0, 0, 0, 6,
                '{\"input\":3,\"output\":15,\"cache_write\":3.75,\"cache_read\":0.3}'::jsonb,
                2, $5, $5, 2)",
            &[&t1, &m1, &t2, &m2, &(now - 60_000)],
        )
        .expect("msgs");
        let all = super::with_reader_url(owner, || super::cost("window=24h")).expect("all");
        assert!((all["total"]["usd"].as_f64().unwrap_or_default() - 9.0).abs() < 1e-9);
        assert_eq!(all["missions"].as_array().map(Vec::len), Some(2));

        let filtered =
            super::with_reader_url(owner, || super::cost(&format!("window=24h&mission={m1}")))
                .expect("filtered");
        assert_eq!(filtered["mission"], json!(m1));
        assert!((filtered["total"]["usd"].as_f64().unwrap_or_default() - 3.0).abs() < 1e-9);
        assert_eq!(filtered["missions"].as_array().map(Vec::len), Some(1));
        assert_eq!(filtered["missions"][0]["mission"], json!(m1));
        assert_eq!(filtered["tasks"].as_array().map(Vec::len), Some(1));
        assert_eq!(filtered["tasks"][0]["task"], json!(t1));
        assert_eq!(filtered["agents"].as_array().map(Vec::len), Some(1));
        assert_eq!(filtered["agents"][0]["agent"], json!("agent_alpha"));
        assert_eq!(filtered["budgets"].as_array().map(Vec::len), Some(1));
        assert_eq!(filtered["budgets"][0]["mission"], json!(m1));
        assert_eq!(
            filtered["reconciliation"]["executions"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(
            filtered["reconciliation"]["executions"][0]["mission_id"],
            json!(m1)
        );
    });
}
