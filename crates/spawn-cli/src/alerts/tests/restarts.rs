#![cfg(test)]
use super::super::Monitor;
use super::settings;
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

const HOUR: i64 = 3_600_000;

/// Run `case` on a migrated schema of its own, with an owner
/// connection to it; dropped afterwards.
fn in_schema(name: &str, case: impl FnOnce(&PostgresStore, &mut postgres::Client)) {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new(name);
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("a schema of its own, migrated");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let mut client =
        postgres::Client::connect(&owner, postgres::NoTls).expect("the owner connects");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        case(&store, &mut client);
    }));
    drop(client);
    drop(store);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// A control record `hours` before now, as the store holds it; its
/// event id.
fn record(client: &mut postgres::Client, hours: i64, record: &str) -> i64 {
    let record: Value = serde_json::from_str(record).expect("a record");
    client
        .query_one(
            "insert into spawn_events (agent_id, session_id, execution_id, source,
                                               source_event_id, kind, session_seq, recorded_at_ms)
                     select 'agent_control', 'session_control', null, 'control', null,
                            jsonb_build_object('name', 'control.recorded',
                                               'detail', jsonb_build_object('record', $1::jsonb)),
                            coalesce((select max(session_seq) from spawn_events
                                       where session_id = 'session_control'), 0) + 1,
                            spawn_now_ms() - $2::bigint
                     returning id",
            &[&record, &(hours * HOUR)],
        )
        .expect("a control record")
        .get(0)
}

fn refold(client: &mut postgres::Client) {
    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
}

/// The alert `key`'s state and the event its clear named.
fn alert(client: &mut postgres::Client, key: &str) -> (String, Option<i64>) {
    client
        .query_opt(
            "select state, (cleared_evidence ->> 'event_id')::bigint
                       from spawn_alerts where key = $1",
            &[&key],
        )
        .expect("the alert reads")
        .map_or(("none".to_string(), None), |row| (row.get(0), row.get(1)))
}

fn count(client: &mut postgres::Client) -> i64 {
    client
        .query_one(
            "select count(*) from spawn_alerts
                      where kind in ('mission_halted', 'backup_stale', 'drill_failed')",
            &[],
        )
        .expect("count")
        .get(0)
}

/// A loop's step, started fresh, after one check.
fn started(store: &PostgresStore) -> Monitor {
    let mut monitor = Monitor::with(settings());
    monitor.check(store).expect("the step checks");
    monitor
}

/// `owner_request_waiting` on a store, across a restart (S23): two
/// owner requests recorded two hours ago with no outcome fire on the
/// first check (a third, refused, fires nothing); a `source.moved`
/// naming one clears it at the next check; the other's refusal,
/// recorded while the loop is down, clears it when a new step
/// starts, naming the refusal; nothing fires twice. The alert's
/// evidence goes through the store's `spawn_alert_record`.
#[test]
fn an_owner_request_waiting_fires_on_the_store_and_clears_at_its_outcome_across_a_restart() {
    in_schema("alerts_owner_request", |store, client| {
        let source = "/live/missions/spawn.git";
        let ask = |client: &mut postgres::Client, digit: char| {
            let commit = digit.to_string().repeat(40);
            record(
                client,
                2,
                &format!(
                    r#"{{"type":"source.push_requested","source":"{source}",
                                "commit":"{commit}","ref":"refs/spawn-owner/{commit}"}}"#
                ),
            )
        };
        let a = ask(client, 'a');
        let c = ask(client, 'c');
        let refused = ask(client, 'e');
        record(
            client,
            2,
            &format!(r#"{{"type":"source.push_refused","request":{refused},"reason":"r"}}"#),
        );
        let mut monitor = started(store);
        let key_a = format!("owner_request_waiting:{a}");
        let key_c = format!("owner_request_waiting:{c}");
        assert_eq!(alert(client, &key_a).0, "open");
        assert_eq!(alert(client, &key_c).0, "open");
        assert_eq!(
            alert(client, &format!("owner_request_waiting:{refused}")).0,
            "none"
        );

        let moved = record(
            client,
            0,
            &format!(
                r#"{{"type":"source.moved","source":"{source}","from":"{}",
                            "to":"{}","request":{a},"by":"human"}}"#,
                "0".repeat(40),
                "a".repeat(40)
            ),
        );
        monitor.check(store).expect("the step checks");
        assert_eq!(alert(client, &key_a), ("cleared".to_string(), Some(moved)));
        assert_eq!(alert(client, &key_c).0, "open");
        drop(monitor);

        let refusal = record(
            client,
            0,
            &format!(
                r#"{{"type":"source.push_refused","request":{c},"reason":"withdrawn by the owner"}}"#
            ),
        );
        let _restarted = started(store);
        assert_eq!(
            alert(client, &key_c),
            ("cleared".to_string(), Some(refusal))
        );
        let fired: i64 = client
            .query_one(
                "select count(*) from spawn_alerts where kind = 'owner_request_waiting'",
                &[],
            )
            .expect("count")
            .get(0);
        assert_eq!(fired, 2, "once per request, whatever restarts");
    });
}

/// `deploy_failed` across restarts (#498). A deploy restarts the loop
/// and only then records its `deploy.finished` (deploy/deploy.sh),
/// so the record is at or below the new step's watermark: a success
/// recorded before the step starts clears the open alert at that
/// start, naming itself. A success older than the failure clears
/// nothing; a failure recorded while the loop was down fires once;
/// and a failure that fired nothing while one was open is no new
/// occurrence at a later start.
#[test]
fn a_started_step_clears_a_failed_deploy_at_a_success_recorded_before_it_started() {
    in_schema("alerts_deploy_restart", |store, client| {
        let finished = |client: &mut postgres::Client, ok: bool, digit: char| {
            let head = digit.to_string().repeat(40);
            record(
                client,
                0,
                &format!(
                    r#"{{"type":"deploy.finished","ok":{ok},"head":"{head}",
                                "by":"owner","reason":"no web/node_modules"}}"#
                ),
            )
        };
        let deploy_alerts = |client: &mut postgres::Client| -> i64 {
            client
                .query_one(
                    "select count(*) from spawn_alerts where kind = 'deploy_failed'",
                    &[],
                )
                .expect("count")
                .get(0)
        };
        // A success, then a failure the running step fires on: the
        // older success is nothing to it, at a restart too.
        finished(client, true, 'a');
        let mut monitor = started(store);
        let failed = finished(client, false, 'b');
        monitor.check(store).expect("the step checks");
        let key = format!("deploy_failed:{failed}");
        assert_eq!(alert(client, &key), ("open".to_string(), None));
        drop(monitor);
        let _again = started(store);
        assert_eq!(
            alert(client, &key),
            ("open".to_string(), None),
            "a success older than the failure clears nothing"
        );

        // The deploy that succeeds restarts the loop, then records:
        // the record is at or below the new step's watermark.
        let fixed = finished(client, true, 'c');
        let mut monitor = started(store);
        assert!(monitor.watermark >= fixed, "the record is not the checks'");
        assert_eq!(
            alert(client, &key),
            ("cleared".to_string(), Some(fixed)),
            "the start clears it, naming the success"
        );
        assert_eq!(deploy_alerts(client), 1);

        // A failure the step sees fires; one more while it is open
        // fires nothing; the success that clears it and a failure
        // after that are recorded while the loop is down.
        let second = finished(client, false, 'd');
        monitor.check(store).expect("the step checks");
        let second_key = format!("deploy_failed:{second}");
        assert_eq!(alert(client, &second_key).0, "open");
        let unsaid = finished(client, false, 'd');
        monitor.check(store).expect("the step checks");
        assert_eq!(deploy_alerts(client), 2, "one alert while it is open");
        drop(monitor);
        let good = finished(client, true, 'e');
        let down = finished(client, false, 'f');
        let monitor = started(store);
        assert_eq!(
            alert(client, &second_key),
            ("cleared".to_string(), Some(good)),
            "the first success after it"
        );
        let down_key = format!("deploy_failed:{down}");
        assert_eq!(
            alert(client, &down_key),
            ("open".to_string(), None),
            "a failure recorded while the loop was down fires"
        );
        drop(monitor);
        let _last = started(store);
        assert_eq!(alert(client, &down_key).0, "open");
        assert_eq!(
            alert(client, &format!("deploy_failed:{unsaid}")).0,
            "none",
            "the failure that fired nothing while one was open"
        );
        assert_eq!(deploy_alerts(client), 3, "once each, whatever restarts");
    });
}

/// The other side of the watermark, as it was before #498: a success
/// recorded after the step started is the checks' and clears the
/// alert at the next one.
#[test]
fn a_running_step_clears_a_failed_deploy_at_the_next_success() {
    in_schema("alerts_deploy_running", |store, client| {
        let mut monitor = started(store);
        let failed = record(
            client,
            0,
            r#"{"type":"deploy.finished","ok":false,"head":"b","by":"owner","reason":"r"}"#,
        );
        monitor.check(store).expect("the step checks");
        let key = format!("deploy_failed:{failed}");
        assert_eq!(alert(client, &key).0, "open");
        let fixed = record(
            client,
            0,
            r#"{"type":"deploy.finished","ok":true,"head":"c","by":"owner","reason":""}"#,
        );
        assert!(monitor.watermark < fixed, "the record is the checks'");
        monitor.check(store).expect("the step checks");
        assert_eq!(alert(client, &key), ("cleared".to_string(), Some(fixed)));
    });
}

/// A `deploy.finished` record `hours` before now (#498, #500).
fn finished(client: &mut postgres::Client, hours: i64, ok: bool) -> i64 {
    record(
        client,
        hours,
        &format!(r#"{{"type":"deploy.finished","ok":{ok},"head":"b","by":"owner","reason":"r"}}"#),
    )
}

fn deploy_alerts(client: &mut postgres::Client) -> i64 {
    client
        .query_one(
            "select count(*) from spawn_alerts where kind = 'deploy_failed'",
            &[],
        )
        .expect("count")
        .get(0)
}

/// No phantom at a restart with every `deploy_failed` alert cleared
/// (#500, rev-k P1): a failure that fired nothing while the first
/// was open is no new occurrence when the replay, which starts at
/// the success that cleared the first, meets nothing open. A replay
/// of the last 7 days from nothing would fire it, and clear it at
/// the success, at every start.
#[test]
fn a_restart_with_every_deploy_alert_cleared_fires_no_phantom() {
    in_schema("alerts_deploy_all_cleared", |store, client| {
        let mut monitor = started(store);
        let first = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let unsaid = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let good = finished(client, 0, true);
        monitor.check(store).expect("the step checks");
        assert_eq!(
            alert(client, &format!("deploy_failed:{first}")),
            ("cleared".to_string(), Some(good))
        );
        assert_eq!(deploy_alerts(client), 1);
        drop(monitor);
        let again = started(store);
        assert_eq!(
            alert(client, &format!("deploy_failed:{unsaid}")).0,
            "none",
            "no phantom at a restart"
        );
        assert_eq!(deploy_alerts(client), 1, "one alert after a restart");
        drop(again);
        let _third = started(store);
        assert_eq!(deploy_alerts(client), 1, "one alert after two restarts");
    });
}

/// No phantom after the owner's judgement (#500, rev-k P2 and
/// rev-j): the open alert judged false through the real writer is
/// cleared at the judgement, so a failure before it that fired
/// nothing is no alert at a restart; a success and a failure
/// recorded after it while the loop is down: the failure fires
/// once, whatever restarts follow.
#[test]
fn a_restart_after_a_judged_deploy_alert_fires_no_phantom() {
    in_schema("alerts_deploy_judged", |store, client| {
        let mut monitor = started(store);
        let first = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let key = format!("deploy_failed:{first}");
        assert_eq!(alert(client, &key).0, "open");
        let unsaid = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        assert_eq!(deploy_alerts(client), 1);
        store.alert_judge(&key, "false").expect("judged");
        assert_eq!(alert(client, &key).0, "cleared");
        monitor.check(store).expect("the step checks");
        drop(monitor);
        let again = started(store);
        assert_eq!(
            alert(client, &format!("deploy_failed:{unsaid}")).0,
            "none",
            "no phantom after a judgement"
        );
        assert_eq!(deploy_alerts(client), 1, "one alert");
        drop(again);
        let _success = finished(client, 0, true);
        let down = finished(client, 0, false);
        let third = started(store);
        assert_eq!(
            alert(client, &format!("deploy_failed:{down}")),
            ("open".to_string(), None),
            "the failure recorded while the loop was down fires"
        );
        assert_eq!(deploy_alerts(client), 2, "two alerts");
        drop(third);
        let _fourth = started(store);
        assert_eq!(deploy_alerts(client), 2, "two alerts after another restart");
    });
}

/// An open alert judged `right` stays open and clears at a success
/// recorded before the next start, naming it (#500, rev-j).
#[test]
fn a_deploy_alert_judged_right_clears_at_a_start() {
    in_schema("alerts_deploy_right", |store, client| {
        let mut monitor = started(store);
        let failed = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let key = format!("deploy_failed:{failed}");
        store.alert_judge(&key, "right").expect("judged");
        assert_eq!(alert(client, &key), ("open".to_string(), None));
        drop(monitor);
        let fixed = finished(client, 0, true);
        let _monitor = started(store);
        assert_eq!(alert(client, &key), ("cleared".to_string(), Some(fixed)));
    });
}

/// With a cursor the replay has no age bound (#500, rev-j): a
/// success whose time is 8 days old, its id later than the
/// failure's, still clears the open alert at a start.
#[test]
fn with_a_deploy_cursor_a_success_of_any_age_clears() {
    in_schema("alerts_deploy_old", |store, client| {
        let mut monitor = started(store);
        let failed = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let key = format!("deploy_failed:{failed}");
        drop(monitor);
        let fixed = finished(client, 8 * 24, true);
        let _monitor = started(store);
        assert_eq!(alert(client, &key), ("cleared".to_string(), Some(fixed)));
    });
}

/// With no `deploy_failed` alert yet, a start reads the last 7 days
/// (#500, rev-j): a failure 8 days old fires nothing, one a day old
/// fires once, and a second start adds none.
#[test]
fn with_no_deploy_alert_a_start_reads_seven_days() {
    in_schema("alerts_deploy_fresh", |store, client| {
        let _old = finished(client, 8 * 24, false);
        let monitor = started(store);
        assert_eq!(deploy_alerts(client), 0, "older than 7 days");
        drop(monitor);
        let recent = finished(client, 24, false);
        let monitor = started(store);
        assert_eq!(
            alert(client, &format!("deploy_failed:{recent}")),
            ("open".to_string(), None)
        );
        assert_eq!(deploy_alerts(client), 1);
        drop(monitor);
        let _again = started(store);
        assert_eq!(deploy_alerts(client), 1);
    });
}

/// A failure below the watermark fires at the start's replay, and a
/// success above it is the checks' and clears it, once (#500,
/// rev-j): the replay stops at the watermark.
#[test]
fn a_failed_deploy_below_the_watermark_clears_at_a_success_above_it() {
    in_schema("alerts_deploy_split", |store, client| {
        let failed = finished(client, 0, false);
        let mut monitor = started(store);
        let key = format!("deploy_failed:{failed}");
        assert_eq!(
            alert(client, &key).0,
            "open",
            "a failure below the watermark fires"
        );
        let fixed = finished(client, 0, true);
        assert!(monitor.watermark < fixed, "the record is the checks'");
        monitor.check(store).expect("the step checks");
        assert_eq!(alert(client, &key), ("cleared".to_string(), Some(fixed)));
        assert_eq!(deploy_alerts(client), 1);
    });
}

/// The deploy cursor on each row shape the store writes (#500), read
/// back through `alert_rows` as a start reads it: an open alert, its
/// failure; one a success cleared, the success (not the later
/// `alert.cleared` event); one judged `right` while open, still its
/// failure; one cleared by a success and judged after, still the
/// success; one judged `false` while open, the judgement.
#[test]
fn the_deploy_cursor_on_each_row_shape_the_store_writes() {
    in_schema("alerts_deploy_shapes", |store, client| {
        let cursor = |store: &PostgresStore| {
            let rows = store.alert_rows().expect("the rows read");
            super::super::operations::deploy_cursor(&rows["rows"])
        };
        let cleared_event = |client: &mut postgres::Client, key: &str| -> Option<i64> {
            client
                .query_one(
                    "select cleared_event_id from spawn_alerts where key = $1",
                    &[&key],
                )
                .expect("the row reads")
                .get(0)
        };
        let mut monitor = started(store);
        assert_eq!(cursor(store), 0, "no deploy_failed alert");

        let f1 = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        assert_eq!(cursor(store), f1, "open: its failure");
        let s1 = finished(client, 0, true);
        monitor.check(store).expect("the step checks");
        let k1 = format!("deploy_failed:{f1}");
        assert_eq!(alert(client, &k1), ("cleared".to_string(), Some(s1)));
        assert!(cleared_event(client, &k1) > Some(s1));
        assert_eq!(cursor(store), s1, "cleared by a success: the success");

        let f2 = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let k2 = format!("deploy_failed:{f2}");
        store.alert_judge(&k2, "right").expect("judged");
        assert_eq!(alert(client, &k2).0, "open");
        assert_eq!(cursor(store), f2, "judged right while open: its failure");
        let s2 = finished(client, 0, true);
        monitor.check(store).expect("the step checks");
        assert_eq!(alert(client, &k2), ("cleared".to_string(), Some(s2)));
        assert_eq!(cursor(store), s2, "judged right, then cleared: the success");

        let f3 = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let s3 = finished(client, 0, true);
        monitor.check(store).expect("the step checks");
        let k3 = format!("deploy_failed:{f3}");
        store.alert_judge(&k3, "false").expect("judged");
        assert_eq!(alert(client, &k3), ("cleared".to_string(), Some(s3)));
        assert!(cleared_event(client, &k3) > Some(s3));
        assert_eq!(cursor(store), s3, "cleared, then judged: still the success");

        let f4 = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let unsaid = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let k4 = format!("deploy_failed:{f4}");
        store.alert_judge(&k4, "false").expect("judged");
        assert_eq!(alert(client, &k4), ("cleared".to_string(), None));
        let judgement = cleared_event(client, &k4).expect("the judgement");
        assert!(judgement > unsaid);
        assert_eq!(
            cursor(store),
            judgement,
            "judged false while open: the judgement"
        );
        assert_eq!(deploy_alerts(client), 4);
    });
}

/// The ids of a read of `alert_deploys`, in its order.
fn deploy_ids(deploys: &Value) -> Vec<i64> {
    deploys
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| entry["event_id"].as_i64().expect("an event id"))
        .collect()
}

/// The store's read of the deploys' records (#504, rev-500-b F1 and
/// F2): after `after`, up to and including `upto`, `deploy.finished`
/// records only, oldest first. A `backup.verified` carries an `ok`
/// too, and is no deploy.
#[test]
fn the_deploys_read_is_bounded_and_reads_deploys_only() {
    in_schema("alerts_deploys_read", |store, client| {
        let d1 = finished(client, 0, false);
        let verified = record(
            client,
            0,
            r#"{"type":"backup.verified","ok":false,"key":"v1","reason":"bad"}"#,
        );
        let d2 = finished(client, 0, true);
        let d3 = finished(client, 0, false);
        assert!(d1 < verified && verified < d2 && d2 < d3);
        let read = |after: i64, upto: i64| {
            deploy_ids(
                &store
                    .alert_deploys(after, upto, 0, 100)
                    .expect("the deploys read"),
            )
        };
        assert_eq!(read(0, d3), vec![d1, d2, d3], "deploy.finished only");
        assert_eq!(read(0, d2), vec![d1, d2], "up to and including upto");
        assert_eq!(read(d1, d2), vec![d2], "after `after`");
        assert_eq!(read(0, verified), vec![d1]);
        assert_eq!(read(d3, i64::MAX), Vec::<i64>::new());
    });
}

/// A start replays no deploy record past its own watermark (#504,
/// rev-500-b F1): one committed after the mirror read, while the
/// start runs, is the checks', and fed by the start too it would
/// fold twice. Here the start's history replay fires a
/// `drill_failed`, and a trigger of this test's schema appends a
/// failure F1, a failure F2 and a success S in the same statement,
/// so they are committed before the start reads the deploys. The
/// start fires nothing for them; the next check fires F1 once, F2
/// fires nothing while F1 is open, and S clears F1. Fed by the start
/// as well, the check would find F1 cleared and fire F2, a phantom.
#[test]
fn a_start_replays_no_deploy_record_past_its_watermark() {
    in_schema("alerts_deploy_watermark", |store, client| {
        client
            .batch_execute(
                r"
create function alerts_test_deploys_mid_start() returns trigger
language plpgsql security definer set search_path from current as $$
declare
    v_ok boolean;
begin
    foreach v_ok in array array[false, false, true] loop
        insert into spawn_events (agent_id, session_id, execution_id, source,
                                  source_event_id, kind, session_seq, recorded_at_ms)
        select 'agent_control', 'session_control', null, 'control', null,
               jsonb_build_object('name', 'control.recorded',
                 'detail', jsonb_build_object('record', jsonb_build_object(
                   'type', 'deploy.finished', 'ok', v_ok, 'head', 'b',
                   'by', 'owner', 'reason', 'r'))),
               coalesce((select max(session_seq) from spawn_events
                          where session_id = 'session_control'), 0) + 1,
               spawn_now_ms();
    end loop;
    return null;
end $$;
create trigger alerts_test_deploys_mid_start after insert on spawn_events
for each row
when (new.event_name = 'control.recorded'
      and new.kind -> 'detail' -> 'record' ->> 'type' = 'alert.fired'
      and new.kind -> 'detail' -> 'record' ->> 'kind' = 'drill_failed')
execute function alerts_test_deploys_mid_start();
",
            )
            .expect("the test's trigger");
        let verified = record(
            client,
            1,
            r#"{"type":"backup.verified","ok":false,"key":"v1","reason":"bad"}"#,
        );
        let mut monitor = Monitor::with(settings());
        let mut lines = Vec::new();
        monitor.start(store, &mut lines).expect("the step starts");
        assert_eq!(
            alert(client, &format!("drill_failed:{verified}")).0,
            "open",
            "the history replay fired, so the trigger ran"
        );
        let deploys = deploy_ids(
            &store
                .alert_deploys(0, i64::MAX, 0, 100)
                .expect("the deploys read"),
        );
        let [f1, f2, s] = deploys[..] else {
            panic!("three deploy records: {deploys:?}");
        };
        assert!(
            monitor.watermark < f1,
            "committed after the mirror read, before the deploys read"
        );
        assert_eq!(
            deploy_alerts(client),
            0,
            "the start feeds nothing past its watermark"
        );
        monitor.check(store).expect("the step checks");
        assert_eq!(
            alert(client, &format!("deploy_failed:{f1}")),
            ("cleared".to_string(), Some(s))
        );
        assert_eq!(
            alert(client, &format!("deploy_failed:{f2}")).0,
            "none",
            "no phantom: F2 came while F1 was open"
        );
        assert_eq!(deploy_alerts(client), 1);
    });
}

/// A start replays deploy records only (#504, rev-500-b F2): a
/// `backup.verified` carries an `ok` too. One failed before a first
/// start fires no `deploy_failed`; a good one recorded while the
/// loop is down clears no open `deploy_failed` at the next start,
/// and the deploy's own success still does.
#[test]
fn a_start_replays_no_other_record_as_a_deploy() {
    in_schema("alerts_deploy_only", |store, client| {
        record(
            client,
            1,
            r#"{"type":"backup.verified","ok":false,"key":"v1","reason":"bad"}"#,
        );
        let mut monitor = started(store);
        assert_eq!(deploy_alerts(client), 0, "a failed drill is no deploy");
        let failed = finished(client, 0, false);
        monitor.check(store).expect("the step checks");
        let key = format!("deploy_failed:{failed}");
        assert_eq!(alert(client, &key), ("open".to_string(), None));
        drop(monitor);
        record(
            client,
            0,
            r#"{"type":"backup.verified","ok":true,"key":"v2"}"#,
        );
        let monitor = started(store);
        assert_eq!(
            alert(client, &key),
            ("open".to_string(), None),
            "a good drill is no deploy"
        );
        drop(monitor);
        let fixed = finished(client, 0, true);
        let _monitor = started(store);
        assert_eq!(alert(client, &key), ("cleared".to_string(), Some(fixed)));
        assert_eq!(deploy_alerts(client), 1);
    });
}

/// A restart replays `backup.drilled.controllers` history into the shared
/// `drill_failed` alert (PR #523): the 2026-12-03 controllers-drill reds
/// sat inside the 7-day history but the HISTORY type filter and the feed
/// match both omitted `backup.drilled.*`, so a restarted loop never saw
/// them. A failed per-controller record fires its occurrence key with the
/// controller subject and category evidence; a later green record clears
/// it on the next start's replay.
#[test]
fn a_restart_replays_failed_drilled_controllers_into_drill_failed() {
    // Short case label: TestSchema builds `spawn_test_<pid>_<subsec>_<n>_<case>`
    // and PostgreSQL caps identifiers at 63 bytes; the long descriptive label
    // exceeded it on the n252 gate host (R2 fix for PR #525).
    in_schema("alerts_drill_rep", |store, client| {
        let failed = record(
            client,
            2,
            r#"{"type":"backup.drilled.controllers","ok":false,
                "reason":"spawn: current bca3fafc00000000000000000000000000000000: source_missing_commit: fatal: not a tree object",
                "bundle":"b1","bundle_event_id":15556,"mismatches":0,"duration_ms":108388,
                "run":1796336592879,"controller":"spawn","missions":[3077],
                "source":"/data01/spawn/missions/spawn.git",
                "failure_category":"source_missing_commit",
                "current":{"commit":"bca3fafc00000000000000000000000000000000",
                           "category":"source_missing_commit","error":"fatal: not a tree object",
                           "live":{"ok":false,"files":0,"differing":[]},
                           "held":null,"held_error":"fatal: bad object"},
                "prev":null,"left_out":[".controller"]}"#,
        );
        let mut monitor = Monitor::with(settings());
        let mut lines = Vec::new();
        monitor.start(store, &mut lines).expect("the step starts");
        let key = format!("drill_failed:{failed}");
        assert_eq!(
            alert(client, &key),
            ("open".to_string(), None),
            "the replayed controllers failure must fire: {lines:?}"
        );
        let row: (String, Value) = client
            .query_one(
                "select subject, evidence from spawn_alerts where key = $1",
                &[&key],
            )
            .map(|row| (row.get(0), row.get(1)))
            .expect("the alert row");
        assert_eq!(
            row.0, "spawn",
            "the alert is subject-scoped to the controller"
        );
        assert_eq!(row.1["failure_category"], "source_missing_commit");
        assert_eq!(row.1["controller"], "spawn");
        assert_eq!(row.1["drill"], "backup.drilled.controllers");

        // A later green record (the next daily run after remediation) is
        // replayed by a fresh start and clears the occurrence.
        let passed = record(
            client,
            0,
            r#"{"type":"backup.drilled.controllers","ok":true,"reason":"",
                "bundle":"b2","bundle_event_id":16000,"mismatches":0,"duration_ms":42000,
                "run":1796422192879,"controller":"spawn","missions":[3077],
                "source":"/data01/spawn/missions/spawn.git",
                "current":{"commit":"cccccccccccccccccccccccccccccccccccccccc",
                           "category":null,"error":null,
                           "live":{"ok":true,"files":10,"differing":[]},
                           "held":{"commit":"cccccccccccccccccccccccccccccccccccccccc",
                                   "lag_commits":0,"lag_hours":0,"ok":true,
                                   "files":10,"differing":[]},"held_error":null},
                "prev":null,"left_out":[".controller"]}"#,
        );
        drop(monitor);
        let mut monitor = Monitor::with(settings());
        monitor
            .start(store, &mut lines)
            .expect("the second start replays the green record");
        assert_eq!(
            alert(client, &key),
            ("cleared".to_string(), Some(passed)),
            "the green controllers record clears the open occurrence"
        );
    });
}

/// R3 (PR #525) overlap tests: a `backup.drilled.controllers` verdict as
/// the raw wire JSON the history replay reads. The restart harness inserts
/// the event envelope directly, so no SQL writer validation runs here.
fn overlap_controller_record(controller: Option<&str>, ok: bool, run: i64, bundle: &str) -> Value {
    let mut record = json!({
        "type": "backup.drilled.controllers",
        "ok": ok,
        "reason": if ok { "" } else { "alpha: one compared path differs under the overlap" },
        "bundle": bundle,
        "bundle_event_id": 2,
        "mismatches": 1,
        "duration_ms": 100,
        "run": run,
        "failure_category": if ok { Value::Null } else { json!("tree_mismatch") },
        "current": {
            "commit": "2222222222222222222222222222222222222222",
            "live": {"ok": ok, "files": 2, "differing": []}
        },
        "prev": Value::Null,
        "left_out": []
    });
    if ok {
        record["mismatches"] = json!(0);
    }
    if let Some(name) = controller {
        record["controller"] = json!(name);
        record["missions"] = json!([1]);
        record["source"] = json!("/data01/tmp/drill-alert-r3/alpha.git");
    }
    record
}

/// R3 Fix 2, restart half of the controller overlap ordering: the newer
/// run's failure (`run` 2000) fires and is persisted with its run; the
/// older run's buffered pass (`run` 1000) is appended LATER with the higher
/// control event id and, on a fresh restart, its clear is rejected by the
/// `after` run guard reading the fire row's stored `evidence.run`; the
/// newest pass (`run` 3000) then clears the occurrence, naming its own
/// event id.
#[test]
fn a_restart_replays_overlapping_controller_runs_with_run_ordering() {
    // Short case label (schema identifier cap 63 bytes); `drill_r3_order`
    // is 14 chars.
    in_schema("drill_r3_order", |store, client| {
        // Phase 1: the newer run's failure is the only history so far.
        let failed = record(
            client,
            2,
            &overlap_controller_record(Some("alpha"), false, 2_000, "b-r3-newer-fail").to_string(),
        );
        let key = format!("drill_failed:{failed}");
        let mut lines = Vec::new();
        let mut monitor = Monitor::with(settings());
        monitor
            .start(store, &mut lines)
            .expect("the first start replays the newer failure");
        assert_eq!(
            alert(client, &key),
            ("open".to_string(), None),
            "the run-2000 alpha failure fires: {lines:?}"
        );
        let row: (String, Value) = client
            .query_one(
                "select subject, evidence from spawn_alerts where key = $1",
                &[&key],
            )
            .map(|row| (row.get(0), row.get(1)))
            .expect("the alert row");
        assert_eq!(row.0, "alpha");
        assert_eq!(
            row.1["run"], 2_000,
            "the fire evidence persists the run the restart guard compares"
        );

        // Phase 2: the OLDER run's buffered pass lands later in the event
        // log (higher id) but names run 1000. A fresh restart replays both;
        // the run guard must refuse its clear against the run-2000 row.
        let older_pass = record(
            client,
            0,
            &overlap_controller_record(Some("alpha"), true, 1_000, "b-r3-older-pass").to_string(),
        );
        assert!(
            older_pass > failed,
            "insertion order gives the buffered older pass the higher event id"
        );
        drop(monitor);
        let mut monitor = Monitor::with(settings());
        monitor
            .start(store, &mut lines)
            .expect("the second start replays the stale older pass");
        assert_eq!(
            alert(client, &key),
            ("open".to_string(), None),
            "the older-run clear with the higher event id is rejected by the run guard"
        );

        // Phase 3: the newest run's pass (run 3000) clears the occurrence.
        let newest_pass = record(
            client,
            0,
            &overlap_controller_record(Some("alpha"), true, 3_000, "b-r3-newest-pass").to_string(),
        );
        drop(monitor);
        let mut monitor = Monitor::with(settings());
        monitor
            .start(store, &mut lines)
            .expect("the third start replays the newest pass");
        assert_eq!(
            alert(client, &key),
            ("cleared".to_string(), Some(newest_pass)),
            "the run-3000 pass clears the run-2000 failure"
        );
    });
}

/// R3 Fix 2 for the cross-scope clear, across a restart: the
/// controller-less unrestorable run record carries `run` 2000 and fires
/// the subject-`controllers` run-level alert; an older named-controller
/// pass (`run` 1000, higher event id) emits the unconditional
/// ControllersRun clear but the persisted run guard rejects it; a newer
/// alpha pass (`run` 3000) closes the run-level alert.
#[test]
fn a_restart_run_guard_orders_the_controllerless_unrestorable_run() {
    in_schema("drill_r3_runlvl", |store, client| {
        let run_failure = json!({
            "type": "backup.drilled.controllers",
            "ok": false,
            "reason": "the backup cannot be restored: no bundle of the chain holds it",
            "bundle": "b-r3-run",
            "bundle_event_id": 1,
            "mismatches": 0,
            "duration_ms": 100,
            "run": 2_000,
            "failure_category": "backup_restore_unavailable",
        });
        let failed = record(client, 2, &run_failure.to_string());
        let key = format!("drill_failed:{failed}");
        let mut lines = Vec::new();
        let mut monitor = Monitor::with(settings());
        monitor
            .start(store, &mut lines)
            .expect("the first start replays the controller-less run failure");
        assert_eq!(
            alert(client, &key),
            ("open".to_string(), None),
            "the run-level unrestorable failure fires: {lines:?}"
        );
        let row: (String, Value) = client
            .query_one(
                "select subject, evidence from spawn_alerts where key = $1",
                &[&key],
            )
            .map(|row| (row.get(0), row.get(1)))
            .expect("the alert row");
        assert_eq!(row.0, "controllers");
        assert_eq!(row.1["drill"], "backup.drilled.controllers");
        assert!(
            row.1["controller"].is_null(),
            "the run row has no controller name"
        );
        assert_eq!(row.1["run"], 2_000);

        let older_alpha = record(
            client,
            0,
            &overlap_controller_record(Some("alpha"), true, 1_000, "b-r3-run-older").to_string(),
        );
        drop(monitor);
        let mut monitor = Monitor::with(settings());
        monitor
            .start(store, &mut lines)
            .expect("the second start replays the older alpha pass");
        assert_eq!(
            alert(client, &key),
            ("open".to_string(), None),
            "the older controller pass's run-level clear is run-guarded away"
        );

        let newer_alpha = record(
            client,
            0,
            &overlap_controller_record(Some("alpha"), true, 3_000, "b-r3-run-newer").to_string(),
        );
        assert!(
            older_alpha < newer_alpha,
            "the newest pass has the highest event id"
        );
        drop(monitor);
        let mut monitor = Monitor::with(settings());
        monitor
            .start(store, &mut lines)
            .expect("the third start replays the newer alpha pass");
        assert_eq!(
            alert(client, &key),
            ("cleared".to_string(), Some(newer_alpha)),
            "the newer alpha pass closes the controller-less run alert"
        );
        // The rejected older clear never wrote a cleared evidence naming it.
        let cleared_event: Option<i64> = client
            .query_one(
                "select (cleared_evidence ->> 'event_id')::bigint \
                 from spawn_alerts where key = $1",
                &[&key],
            )
            .map(|row| row.get(0))
            .expect("the cleared row");
        assert_eq!(cleared_event, Some(newer_alpha));
    });
}

/// R3 Fix 2 reverse overlap on restart replay: the newer run's pass
/// (`run` 2000) is the lower event id and replays first; the older run's
/// buffered failure (`run` 1000, higher event id) replays second and the
/// fold's pass watermark suppresses its Fire, so no alert row is ever
/// written.
#[test]
fn a_restart_replay_suppresses_a_stale_older_failure_after_a_newer_pass() {
    in_schema("drill_r3_rev", |store, client| {
        let newer_pass = record(
            client,
            2,
            &overlap_controller_record(Some("alpha"), true, 2_000, "b-r3-rev-pass").to_string(),
        );
        let older_failure = record(
            client,
            0,
            &overlap_controller_record(Some("alpha"), false, 1_000, "b-r3-rev-fail").to_string(),
        );
        assert!(older_failure > newer_pass);
        let mut lines = Vec::new();
        let mut monitor = Monitor::with(settings());
        monitor
            .start(store, &mut lines)
            .expect("the restart replays pass then stale failure");
        assert_eq!(
            alert(client, &format!("drill_failed:{older_failure}")),
            ("none".to_string(), None),
            "the stale older failure never fires after the newer pass: {lines:?}"
        );
        assert_eq!(
            count(client),
            0,
            "no drill/mission/stale alert row may exist: {lines:?}"
        );
    });
}

/// A rejection and an abort the store's missions and tasks already
/// hold fold once (objective 106): the step goes on from the
/// watermark its mirror read in the same statement, so its first
/// check feeds none of the records the mirror holds again, and a
/// record after the start is fed by the checks.
#[test]
fn a_rejection_and_an_abort_the_mirror_holds_fold_once() {
    in_schema("alerts_mirror_once", |store, client| {
        record(
            client,
            1,
            r#"{"type":"mission.added","id":4,"text":"m","origin":"human"}"#,
        );
        record(
            client,
            1,
            r#"{"type":"mission.configured","id":4,"accept":"gate","gate":"/g"}"#,
        );
        let assign = |client: &mut postgres::Client, task: i64| {
            record(
                client,
                1,
                &format!(
                    r#"{{"type":"task.assigned","id":{task},"mission_id":4,
                                "kind":"ephemeral","agent_id":"agent_worker_{task}",
                                "session_id":"session_{task}","brief":"b",
                                "created_by":"agent_supervisor","objective":1}}"#
                ),
            )
        };
        assign(client, 7);
        record(
            client,
            1,
            r#"{"type":"task.gated","id":7,"verdict":"rejected","revision":0}"#,
        );
        assign(client, 8);
        let last = record(
            client,
            1,
            r#"{"type":"task.aborted","id":8,"reason":"over"}"#,
        );
        refold(client);
        let gates = |client: &mut postgres::Client| -> (i32, i32, i32) {
            let row = client
                .query_one(
                    "select m.gate_rejections, m.gate_aborts, k.revisions
                               from mission_missions m join mission_tasks k on k.id = 7
                              where m.id = 4",
                    &[],
                )
                .expect("the fold reads");
            (row.get(0), row.get(1), row.get(2))
        };
        assert_eq!(gates(client), (1, 1, 1), "the store holds them once");

        let mut monitor = started(store);
        assert!(monitor.watermark >= last, "the mirror's watermark");
        let mission = &monitor.missions[&4];
        assert_eq!((mission.rejections, mission.aborts), (1, 1));
        assert_eq!(monitor.tasks[&7].revisions, 1);
        monitor.check(store).expect("the step checks");
        let mission = &monitor.missions[&4];
        assert_eq!(
            (mission.rejections, mission.aborts),
            (1, 1),
            "no check feeds a record the mirror holds again"
        );
        assert_eq!(monitor.tasks[&7].revisions, 1);

        assign(client, 9);
        record(
            client,
            0,
            r#"{"type":"task.gated","id":9,"verdict":"aborted","revision":0}"#,
        );
        monitor.check(store).expect("the step checks");
        assert_eq!(
            monitor.missions[&4].aborts, 2,
            "a record after the start is the checks'"
        );
        assert!(monitor.tasks.contains_key(&9));
    });
}

/// `task_parked` across restarts (sync/design-load-sensitive-
/// bound.md): a started step fires one for a task the store holds
/// parked, and none for a task released since its parking. Released
/// while the step is down, its alert clears at the next start
/// (`not_parked`, the start's reading); a task parked while the step
/// is down fires then, named by the record that parked it.
#[test]
fn a_started_step_says_each_parked_task_and_clears_a_released_one() {
    in_schema("alerts_task_parked", |store, client| {
        record(
            client,
            1,
            r#"{"type":"mission.added","id":4,"text":"m","origin":"human"}"#,
        );
        record(
            client,
            1,
            r#"{"type":"mission.configured","id":4,"accept":"gate","gate":"/g"}"#,
        );
        for task in [7, 8] {
            record(
                client,
                1,
                &format!(
                    r#"{{"type":"task.assigned","id":{task},"mission_id":4,
                                "kind":"ephemeral","agent_id":"agent_worker_{task}",
                                "session_id":"session_{task}","brief":"b",
                                "created_by":"agent_supervisor","objective":1}}"#
                ),
            );
        }
        let park = |client: &mut postgres::Client, task: i64| {
            record(
                client,
                1,
                &format!(
                    r#"{{"type":"task.gated","id":{task},"revision":0,
                                "verdict":"host_fault","evidence":"load_sensitive_parked",
                                "scenario":"099.sh","sensitive":["099.sh"],
                                "pushed":"{}","parked":true,"escalate":true,
                                "owners":[{{"scenario":"099.sh","owner":"rev-f"}}]}}"#,
                    "c".repeat(40)
                ),
            )
        };
        let release = |client: &mut postgres::Client, task: i64| {
            record(
                client,
                0,
                &format!(r#"{{"type":"task.released","id":{task},"by":"ckl","reason":"r"}}"#),
            )
        };
        let seven = park(client, 7);
        park(client, 8);
        release(client, 8);
        refold(client);
        let monitor = started(store);
        let key = format!("task_parked:7:{seven}");
        assert_eq!(alert(client, &key).0, "open");
        assert_eq!(monitor.parked.keys().copied().collect::<Vec<_>>(), [7]);
        let fired: i64 = client
            .query_one(
                "select count(*) from spawn_alerts where kind = 'task_parked'",
                &[],
            )
            .expect("count")
            .get(0);
        assert_eq!(fired, 1, "none for the released task");
        drop(monitor);

        // Down: 7 released, 8 parked again.
        release(client, 7);
        let eight = park(client, 8);
        refold(client);
        let monitor = started(store);
        assert_eq!(alert(client, &key).0, "cleared");
        let cause: String = client
            .query_one(
                "select cleared_evidence ->> 'cause' from spawn_alerts where key = $1",
                &[&key],
            )
            .expect("the clear")
            .get(0);
        assert_eq!(cause, "not_parked");
        assert_eq!(alert(client, &format!("task_parked:8:{eight}")).0, "open");
        assert_eq!(monitor.parked.keys().copied().collect::<Vec<_>>(), [8]);
        drop(monitor);
        // A start with nothing changed fires and clears nothing.
        let monitor = started(store);
        assert_eq!(alert(client, &format!("task_parked:8:{eight}")).0, "open");
        assert_eq!(monitor.parked.keys().copied().collect::<Vec<_>>(), [8]);
    });
}

/// The live shape of 2026-11-11 23:33 (lead-mac), on a store: two
/// owner `validator_defect` alerts from before objective 056, one per
/// mission (#4, gated; #7, a review mission with no gate), both about
/// 003.sh, which the gate directory no longer holds (retired). A step
/// started on that store clears both `gone` on its first check, no
/// gating needed, naming the directory it read; a third alert, about
/// a scenario the directory still holds, stays open.
#[test]
fn a_started_step_clears_old_per_mission_defects_whose_scenario_is_retired() {
    in_schema("alerts_defect_gone", |store, client| {
        let gate = std::env::temp_dir().join(format!("spawn-alerts-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&gate);
        std::fs::create_dir_all(&gate).expect("the gate directory");
        std::fs::write(gate.join("041.sh"), "").expect("a deployed scenario");
        let source = "/m/spawn.git";
        for (id, configured) in [
            (
                4,
                serde_json::json!({"type": "mission.configured", "id": 4, "accept": "gate",
                       "gate": gate.to_string_lossy()}),
            ),
            (
                7,
                serde_json::json!({"type": "mission.configured", "id": 7, "accept": "review"}),
            ),
        ] {
            record(
                client,
                3,
                &serde_json::json!({"type": "mission.added", "id": id, "text": "m",
                        "origin": "human", "sources": [source]})
                .to_string(),
            );
            record(client, 3, &configured.to_string());
        }
        refold(client);
        let fire = |key: &str, mission: i64, scenario: &str, owner: bool| {
            store
                .alert_record(&serde_json::json!({
                    "type": "alert.fired", "key": key, "kind": "validator_defect",
                    "subject": format!("mission #{mission}"),
                    "evidence": {"event_id": 130_068, "mission": mission,
                                 "to": "e2f68bdae04e5d37f3ce5ed59357776644d18772",
                                 "owner": owner, "request": 129_675,
                                 "scenario": scenario},
                    "text": format!("mission #{mission}: {scenario} failed on main too"),
                    "notice": false,
                }))
                .expect("an old per-mission alert");
        };
        fire("validator_defect:4:003.sh:130068", 4, "003.sh", true);
        fire("validator_defect:7:003.sh:130068", 7, "003.sh", true);
        fire("validator_defect:4:041.sh:130068", 4, "041.sh", false);
        let _monitor = started(store);
        let mut gone = |key: &str| -> (String, Option<Value>) {
            client
                .query_one(
                    "select state, cleared_evidence from spawn_alerts where key = $1",
                    &[&key],
                )
                .map(|row| (row.get(0), row.get(1)))
                .expect("the alert reads")
        };
        for key in [
            "validator_defect:4:003.sh:130068",
            "validator_defect:7:003.sh:130068",
        ] {
            let (state, evidence) = gone(key);
            assert_eq!(state, "cleared", "{key}");
            let evidence = evidence.expect("its clearing");
            assert_eq!(evidence["cause"], "gone", "{key}: {evidence}");
            assert_eq!(
                evidence["gates"],
                serde_json::json!([gate.to_string_lossy()]),
                "{evidence}"
            );
        }
        assert_eq!(
            gone("validator_defect:4:041.sh:130068").0,
            "open",
            "still deployed"
        );
        let _ = std::fs::remove_dir_all(&gate);
    });
}

/// Objective 058: a step started while a backlog mission has had no
/// task in work for longer than the bound reads when its last task
/// ended from the store and fires once; a restart fires nothing
/// again; the mission's next assignment clears it. Owner work fires
/// nothing.
#[test]
fn a_started_step_reads_a_missions_idle_time_from_the_store() {
    in_schema("alerts_mission_idle", |store, client| {
        for id in [1, 2] {
            record(
                client,
                3,
                &format!(
                    r#"{{"type":"mission.added","id":{id},"text":"m","origin":"human","sources":[]}}"#
                ),
            );
            record(
                client,
                3,
                &format!(
                    r#"{{"type":"task.assigned","id":{id},"mission_id":{id},"kind":"ephemeral",
                                "agent_id":"agent_w{id}","session_id":"session_w{id}","brief":"b",
                                "created_by":"spawn-integrate","objective":{id}}}"#
                ),
            );
        }
        record(
            client,
            3,
            r#"{"type":"mission.configured","id":1,"accept":"gate",
                        "objectives":{"backlog":"b","resident":"r"}}"#,
        );
        let ended = record(client, 2, r#"{"type":"task.cancelled","id":1}"#);
        record(client, 2, r#"{"type":"task.cancelled","id":2}"#);
        refold(client);
        let key = format!("mission_idle:1:{ended}");
        let monitor = started(store);
        assert_eq!(
            monitor.missions[&1].idle.map(|(_, event)| event),
            Some(ended)
        );
        assert!(monitor.missions[&1].is_backlog() && !monitor.missions[&2].is_backlog());
        assert_eq!(alert(client, &key).0, "open");
        let idle: i64 = client
            .query_one(
                "select count(*) from spawn_alerts where kind = 'mission_idle'",
                &[],
            )
            .expect("count")
            .get(0);
        assert_eq!(idle, 1, "none for owner work");
        let mut restarted = started(store);
        let fired: i64 = client
            .query_one(
                "select count(*) from spawn_alerts where kind = 'mission_idle'",
                &[],
            )
            .expect("count")
            .get(0);
        assert_eq!(fired, 1, "a restart fires nothing again");
        let assigned = record(
            client,
            0,
            r#"{"type":"task.assigned","id":3,"mission_id":1,"kind":"ephemeral",
                        "agent_id":"agent_w3","session_id":"session_w3","brief":"b",
                        "created_by":"spawn-integrate","objective":3}"#,
        );
        refold(client);
        restarted.check(store).expect("the step checks");
        assert_eq!(alert(client, &key), ("cleared".to_string(), Some(assigned)));
    });
}

/// Objective 053: a step started on a run of rejections (a restart)
/// knows the run's objective from the store, so the cancel of its
/// task fires the notice the store's fold agrees with.
#[test]
fn a_restarted_step_knows_the_runs_objective_and_its_cancel() {
    in_schema("alerts_run_cancel", |store, client| {
        record(
            client,
            3,
            r#"{"type":"mission.added","id":1,"text":"m","origin":"human","sources":[]}"#,
        );
        record(
            client,
            3,
            r#"{"type":"task.assigned","id":5,"mission_id":1,"kind":"ephemeral",
                        "agent_id":"agent_w","session_id":"session_w","brief":"b",
                        "created_by":"spawn-integrate","objective":5}"#,
        );
        for _ in 0..2 {
            record(
                client,
                2,
                r#"{"type":"task.gated","id":5,"verdict":"rejected"}"#,
            );
        }
        refold(client);
        let mut monitor = started(store);
        let cancelled = record(client, 0, r#"{"type":"task.cancelled","id":5}"#);
        refold(client);
        monitor.check(store).expect("the step checks");
        let (text, folded): (String, i32) = client
            .query_one(
                "select a.text, m.gate_rejections
                           from spawn_alerts a, mission_missions m
                          where a.key = $1 and m.id = 1",
                &[&format!("mission_state:1:{cancelled}")],
            )
            .map(|row| (row.get(0), row.get(1)))
            .expect("the cancel's notice");
        assert_eq!(
            text,
            "mission #1: gate_rejections 2 -> 0 (by task.cancelled)"
        );
        assert_eq!(folded, 0, "the store's count");
    });
}

#[test]
fn an_older_record_clears_nothing_at_a_first_start_or_after_a_restart() {
    in_schema("alerts_restarts", |store, client| {
        record(
            client,
            5,
            r#"{"type":"mission.added","id":1,"text":"m","origin":"human","sources":[]}"#,
        );
        let d1 = record(client, 5, r#"{"type":"backup.dumped","keys":["d1"]}"#);
        let v1 = record(
            client,
            4,
            r#"{"type":"backup.verified","ok":true,"key":"v1"}"#,
        );
        let h1 = record(
            client,
            3,
            r#"{"type":"mission.halted","id":1,"reason":"first"}"#,
        );
        let d2 = record(client, 3, r#"{"type":"backup.dumped","keys":["d2"]}"#);
        let r1 = record(client, 2, r#"{"type":"mission.resumed","id":1}"#);
        let h2 = record(
            client,
            1,
            r#"{"type":"mission.halted","id":1,"reason":"second"}"#,
        );
        let v2 = record(
            client,
            1,
            r#"{"type":"backup.verified","ok":false,"key":"v2","reason":"bad"}"#,
        );
        refold(client);
        assert!(d1 < d2 && v1 < v2 && h1 < r1 && r1 < h2);
        let halt = format!("mission_halted:1:{h2}");
        let stale = format!("backup_stale:dump:{d2}");
        let drill = format!("drill_failed:{v2}");

        // The first start: the second halt, the newer dump and the
        // failed drill are open; the first halt is cleared on its
        // resume, which the same history holds.
        let mut monitor = started(store);
        for key in [&halt, &stale, &drill] {
            assert_eq!(alert(client, key), ("open".to_string(), None), "{key}");
        }
        assert_eq!(
            alert(client, &format!("mission_halted:1:{h1}")),
            ("cleared".to_string(), Some(r1)),
            "fired and cleared naming its resume"
        );

        // Restarts: the older resume, dump and drill clear nothing.
        for _ in 0..2 {
            monitor = started(store);
            for key in [&halt, &stale, &drill] {
                assert_eq!(alert(client, key).0, "open", "{key} after a restart");
            }
        }

        // Later evidence clears each, naming it.
        let r2 = record(client, 0, r#"{"type":"mission.resumed","id":1}"#);
        let d3 = record(client, 0, r#"{"type":"backup.dumped","keys":["d3"]}"#);
        let v3 = record(
            client,
            0,
            r#"{"type":"backup.verified","ok":true,"key":"v3"}"#,
        );
        refold(client);
        monitor.check(store).expect("the step checks");
        assert_eq!(alert(client, &halt), ("cleared".to_string(), Some(r2)));
        assert_eq!(alert(client, &stale), ("cleared".to_string(), Some(d3)));
        assert_eq!(alert(client, &drill), ("cleared".to_string(), Some(v3)));

        // A further restart fires nothing again.
        let before = count(client);
        drop(started(store));
        assert_eq!(count(client), before);

        // A halt and its resume, and a failed drill and a good one,
        // written while the loop was down: neither opens.
        let h3 = record(
            client,
            0,
            r#"{"type":"mission.halted","id":1,"reason":"third"}"#,
        );
        let r3 = record(client, 0, r#"{"type":"mission.resumed","id":1}"#);
        let v4 = record(
            client,
            0,
            r#"{"type":"backup.verified","ok":false,"key":"v4","reason":"bad"}"#,
        );
        let v5 = record(
            client,
            0,
            r#"{"type":"backup.verified","ok":true,"key":"v5"}"#,
        );
        refold(client);
        drop(started(store));
        assert_eq!(
            alert(client, &format!("mission_halted:1:{h3}")),
            ("cleared".to_string(), Some(r3))
        );
        assert_eq!(
            alert(client, &format!("drill_failed:{v4}")),
            ("cleared".to_string(), Some(v5))
        );
    });
}

#[test]
fn restart_clears_mission_halted_via_source_moved_and_reconciles_unhalted_zombie() {
    in_schema("alerts_src_moved_zombie", |store, client| {
        let source = "/data01/restart-source-moved";
        record(
            client,
            3,
            &format!(
                r#"{{"type":"mission.added","id":1,"text":"m1","origin":"human","sources":["{source}"]}}"#
            ),
        );
        record(
            client,
            3,
            &format!(
                r#"{{"type":"mission.added","id":2,"text":"m2","origin":"human","sources":["{source}"]}}"#
            ),
        );
        record(
            client,
            3,
            &format!(
                r#"{{"type":"mission.added","id":3,"text":"m3","origin":"human","sources":["{source}"]}}"#
            ),
        );
        let h1 = record(
            client,
            2,
            r#"{"type":"mission.halted","id":1,"reason":"main_moved"}"#,
        );
        let h2 = record(
            client,
            2,
            r#"{"type":"mission.halted","id":2,"reason":"main_moved"}"#,
        );
        let h3 = record(
            client,
            2,
            r#"{"type":"mission.halted","id":3,"reason":"still_halted"}"#,
        );
        refold(client);

        let live = started(store);
        assert_eq!(alert(client, &format!("mission_halted:1:{h1}")).0, "open");
        assert_eq!(alert(client, &format!("mission_halted:2:{h2}")).0, "open");
        assert_eq!(alert(client, &format!("mission_halted:3:{h3}")).0, "open");
        drop(live);

        // 1) source.moved recorded while loop is down clears mission 1 via history replay on cold start.
        let moved = record(
            client,
            1,
            &format!(
                r#"{{"type":"source.moved","source":"{source}","from":"{}","to":"{}","clear":[1],"by":"human"}}"#,
                "1".repeat(40),
                "2".repeat(40)
            ),
        );
        // 2) Simulate an ancient/direct un-halt of mission 2 with no record in the 7-day history window.
        //    Mission 3 remains genuinely halted.
        refold(client);
        client
            .execute(
                "update mission_missions set halted = null, halt_event = null where id = 2",
                &[],
            )
            .expect("unhalt mission 2 in mirror");

        let _restarted = started(store);
        assert_eq!(
            alert(client, &format!("mission_halted:1:{h1}")),
            ("cleared".to_string(), Some(moved)),
            "cold-start history replay of source.moved clears mission 1's alert"
        );
        assert_eq!(
            alert(client, &format!("mission_halted:2:{h2}")).0,
            "cleared",
            "startup reconciliation clears zombie mission_halted when mirror is un-halted"
        );
        assert_eq!(
            alert(client, &format!("mission_halted:3:{h3}")).0,
            "open",
            "genuinely halted mission 3 stays open"
        );

        // Re-running startup reconciliation on another restart is idempotent.
        let _restarted_again = started(store);
        assert_eq!(
            alert(client, &format!("mission_halted:1:{h1}")).0,
            "cleared"
        );
        assert_eq!(
            alert(client, &format!("mission_halted:2:{h2}")).0,
            "cleared"
        );
        assert_eq!(alert(client, &format!("mission_halted:3:{h3}")).0, "open");
    });
}
