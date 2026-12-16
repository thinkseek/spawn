//! Committed event watermarks and advisory `LISTEN spawn_events` wake-up hints.

use std::time::Duration;

use postgres::{Client, NoTls};
use spawn_core::port::StoreError;

use crate::{PostgresStore, backend};

/// Authoritative committed log frontier ordered lexicographically by `(commit_xid, event_id)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommittedWatermark {
    /// Transaction ID (`xid8`) of the frontier committed event (`0` when empty).
    pub commit_xid: u64,
    /// Event ID of the frontier committed event (`0` when empty).
    pub event_id: i64,
}

impl CommittedWatermark {
    /// Construct a [`CommittedWatermark`] from a `(commit_xid, event_id)` pair.
    #[must_use]
    pub const fn new(commit_xid: u64, event_id: i64) -> Self {
        Self {
            commit_xid,
            event_id,
        }
    }

    /// Scalar `i64` event-id of the frontier event.
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.event_id
    }
}

pub(crate) fn parse_commit_xid(raw: &str) -> Result<u64, StoreError> {
    raw.parse::<u64>()
        .map_err(|error| StoreError::Corrupt(format!("invalid commit_xid {raw:?}: {error}")))
}

macro_rules! top_event_lat {
    ($filter:expr) => {
        concat!(
            "left join lateral (select commit_xid, id from spawn_events where commit_xid < wm.safe_xid ",
            $filter,
            " order by commit_xid desc, id desc limit 1)"
        )
    };
}

macro_rules! dispatch_filter {
    () => {
        "and event_name <> 'agent.observed' and not (event_name = 'node.recorded' and kind -> 'detail' -> 'record' ->> 'type' = 'node.heartbeat')"
    };
}

pub(crate) const WATERMARK: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    " select coalesce(top.commit_xid, '0'::xid8)::text as xid, coalesce(top.id, 0) as id, \
             wm.wm_raced, (wm.safe_xid < pg_snapshot_xmax(snap.s)) as wm_held \
        from wm cross join snap ",
    top_event_lat!(""),
    " top on true"
);

pub(crate) const DISPATCH_WATERMARK: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    " select coalesce(top.commit_xid, '0'::xid8)::text as xid, coalesce(top.id, 0) as id, \
             wm.wm_raced, (wm.safe_xid < pg_snapshot_xmax(snap.s)) as wm_held \
        from wm cross join snap ",
    top_event_lat!(dispatch_filter!()),
    " top on true"
);

pub(crate) const LOOP_WATERMARKS: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    " select coalesce(top.id, 0) as watermark, coalesce(dispatch.id, 0) as dispatch_watermark, \
             wm.wm_raced, (wm.safe_xid < pg_snapshot_xmax(snap.s)) as wm_held \
        from wm cross join snap ",
    top_event_lat!(""),
    " top on true ",
    top_event_lat!(dispatch_filter!()),
    " dispatch on true"
);

pub(crate) const NEXT_LEASE: &str = "select min(coalesce(c.lease_until_ms, 0)) from spawn_commands c where c.state not in ('finished', 'failed', 'cancelled') and not spawn_runtime_routed(c.session_id)";

/// Cache key for the integrator.
#[derive(Debug, PartialEq, Eq)]
pub struct IntegrateWatermark {
    /// Filtered, commit-safe frontier used by dispatch.
    pub events: i64,
    /// Latest control-session event id.
    pub control: i64,
    maps: Option<String>,
}

/// Committed watermark and snapshot hold flag ([`PostgresStore::watermark_status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatermarkStatus {
    /// Committed watermark event id.
    pub watermark: i64,
    /// Whether an open transaction holds the safe bound below `xmax`.
    pub held: bool,
}

/// Both committed frontiers read by [`PostgresStore::loop_watermarks`] in one round trip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopWatermarks {
    /// Unfiltered committed event watermark.
    pub watermark: i64,
    /// Heartbeat/telemetry-filtered committed frontier.
    pub dispatch_watermark: i64,
    /// Whether an open transaction holds the safe watermark back.
    pub held: bool,
}

const CHANNEL: &str = "spawn_events";
/// Notification channel for cost-record fold updates.
pub const COST_CHANNEL: &str = "spawn_cost";
/// Maximum notifications [`Listener::hear`] processes in one pass.
pub const HEAR_BATCH_MAX: usize = 256;

/// Outcome of one bounded [`Listener::hear`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Hear {
    /// Notifications consumed this pass (at most [`HEAR_BATCH_MAX`]).
    pub drained: usize,
    /// At least one `spawn_events` notification was consumed.
    pub event_wake: bool,
    /// At least one `spawn_cost` notification matched `cost_schema`.
    pub cost_changed: bool,
}

fn classify(channel: &str, payload: &str, cost_schema: &str, hear: &mut Hear) {
    hear.drained += 1;
    if channel == CHANNEL {
        hear.event_wake = true;
    } else if channel == COST_CHANNEL && payload == cost_schema {
        hear.cost_changed = true;
    }
}

impl PostgresStore {
    /// Authoritative committed event frontier (`WATERMARK`).
    pub fn committed_watermark(&self) -> Result<CommittedWatermark, StoreError> {
        let row = self.query_one_watermark(WATERMARK, &[])?;
        let commit_xid = parse_commit_xid(&row.get::<_, String>("xid"))?;
        Ok(CommittedWatermark::new(commit_xid, row.get("id")))
    }

    /// Committed watermark and whether an open transaction holds it back.
    pub fn watermark_status(&self) -> Result<WatermarkStatus, StoreError> {
        let row = self.query_one_watermark(WATERMARK, &[])?;
        Ok(WatermarkStatus {
            watermark: row.get("id"),
            held: row.get("wm_held"),
        })
    }

    /// Scalar committed event watermark (`self.committed_watermark()?.as_i64()`).
    pub fn watermark(&self) -> Result<i64, StoreError> {
        self.committed_watermark().map(CommittedWatermark::as_i64)
    }

    /// Heartbeat/telemetry-filtered committed wake frontier (`DISPATCH_WATERMARK`).
    pub fn dispatch_watermark(&self) -> Result<i64, StoreError> {
        Ok(self.query_one_watermark(DISPATCH_WATERMARK, &[])?.get("id"))
    }

    /// Read the integrator's cache key and database clock in one snapshot, or `None` while held.
    pub fn integrate_watermark(&self) -> Result<Option<(IntegrateWatermark, i64)>, StoreError> {
        static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            format!(
                "select w.*, spawn_now_ms() as now_ms, \
                        coalesce((select id from spawn_events where session_id = 'session_control' and event_name = 'control.recorded' order by id desc limit 1), 0) as control, \
                        (select md5(string_agg(mission_id::text || ':' || xmin::text, ',' order by mission_id)) from mission_feature_maps) as maps \
                   from ({DISPATCH_WATERMARK}) w"
            )
        });
        let row = self.query_one_watermark(&SQL, &[])?;
        Ok((!row.get::<_, bool>("wm_held")).then(|| {
            (
                IntegrateWatermark {
                    events: row.get("id"),
                    control: row.get("control"),
                    maps: row.get("maps"),
                },
                row.get("now_ms"),
            )
        }))
    }

    /// Read unfiltered and dispatch-filtered committed watermarks in one round trip.
    pub fn loop_watermarks(&self) -> Result<LoopWatermarks, StoreError> {
        let row = self.query_one_watermark(LOOP_WATERMARKS, &[])?;
        Ok(LoopWatermarks {
            watermark: row.get("watermark"),
            dispatch_watermark: row.get("dispatch_watermark"),
            held: row.get("wm_held"),
        })
    }

    /// Earliest lease expiry among unfinished commands, or `None` when empty.
    pub fn next_lease_ms(&self) -> Result<Option<i64>, StoreError> {
        self.query_scalar(NEXT_LEASE, &[])
    }

    /// Open a dedicated connection listening on `spawn_events`.
    pub fn listen(&self) -> Result<Listener, StoreError> {
        self.listen_channels(&[CHANNEL])
    }

    /// Open a dedicated connection listening on `spawn_events` and `spawn_cost`.
    pub fn listen_with_cost(&self) -> Result<Listener, StoreError> {
        self.listen_channels(&[CHANNEL, COST_CHANNEL])
    }

    /// Listen before binding sessions so a concurrent submission cannot be missed.
    pub fn listen_runtime(&self) -> Result<Listener, StoreError> {
        self.listen_channels(&["spawn_runtime"])
    }

    /// Open a dedicated connection listening on a caller-chosen channel (tests).
    #[cfg(any(test, feature = "testing"))]
    pub fn listen_on(&self, channel: &str) -> Result<Listener, StoreError> {
        let valid = !channel.is_empty()
            && channel.len() <= 63
            && channel
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
            && channel
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !valid {
            return Err(StoreError::Rejected(format!(
                "channel name {channel:?} is not a lowercase bare identifier of at most 63 bytes"
            )));
        }
        self.listen_channels(&[channel])
    }

    fn listen_channels(&self, channels: &[&str]) -> Result<Listener, StoreError> {
        let config =
            crate::passfile::config(self.url.expose_secret(), self.options.passfile.as_deref())
                .map_err(|error| crate::passfile_store_error(&error))?;
        let mut client = config.connect(NoTls).map_err(|error| backend(&error))?;
        for channel in channels {
            client
                .batch_execute(&format!("listen {channel}"))
                .map_err(|error| backend(&error))?;
        }
        Ok(Listener { client })
    }
}

/// Dedicated `LISTEN` connection delivering advisory wake-up hints.
pub struct Listener {
    client: Client,
}

impl Listener {
    /// Wait for a session wake. The timeout only bounds shutdown latency.
    pub fn next_session(&mut self, timeout: Duration) -> Result<Option<String>, StoreError> {
        use fallible_iterator::FallibleIterator;
        self.client
            .notifications()
            .timeout_iter(timeout)
            .next()
            .map(|notice| notice.map(|n| n.payload().to_owned()))
            .map_err(|e| backend(&e))
    }

    /// Wait up to `timeout` for a notification and return the number drained.
    pub fn wait(&mut self, timeout: Duration) -> Result<usize, StoreError> {
        use fallible_iterator::FallibleIterator;
        let mut received = self.drain();
        if received > 0 {
            return Ok(received);
        }
        let blocked = matches!(
            self.client.notifications().timeout_iter(timeout).next(),
            Ok(Some(_))
        );
        if blocked {
            received += 1 + self.drain();
        }
        Ok(received)
    }

    /// Drain and classify up to [`HEAR_BATCH_MAX`] notifications, waiting up to `timeout` if empty.
    pub fn hear(&mut self, timeout: Duration, cost_schema: &str) -> Result<Hear, StoreError> {
        let mut hear = Hear::default();
        self.drain_buffered(cost_schema, &mut hear)?;
        if hear.drained == 0 && !timeout.is_zero() {
            let first = {
                use fallible_iterator::FallibleIterator;
                self.client
                    .notifications()
                    .timeout_iter(timeout)
                    .next()
                    .map_err(|error| backend(&error))?
            };
            if let Some(n) = first {
                classify(n.channel(), n.payload(), cost_schema, &mut hear);
                self.drain_buffered(cost_schema, &mut hear)?;
            }
        }
        Ok(hear)
    }

    fn drain_buffered(&mut self, cost_schema: &str, hear: &mut Hear) -> Result<(), StoreError> {
        use fallible_iterator::FallibleIterator;
        let mut notifications = self.client.notifications();
        let mut buffered = notifications.iter();
        while hear.drained < HEAR_BATCH_MAX {
            let Some(n) = buffered.next().map_err(|error| backend(&error))? else {
                break;
            };
            classify(n.channel(), n.payload(), cost_schema, hear);
        }
        Ok(())
    }

    fn drain(&mut self) -> usize {
        use fallible_iterator::FallibleIterator;
        let mut received = 0;
        let mut notifications = self.client.notifications();
        let mut buffered = notifications.iter();
        while matches!(buffered.next(), Ok(Some(_))) {
            received += 1;
        }
        received
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use std::time::{Duration, Instant};

    use postgres::{Client, NoTls};
    use spawn_core::port::CommandQueue;

    use super::{CHANNEL, COST_CHANNEL, HEAR_BATCH_MAX, Hear};
    use crate::PostgresStore;

    fn test_env(case: &str) -> (String, crate::testing::TestSchema, PostgresStore) {
        let schema = crate::testing::TestSchema::new(case);
        let url = schema.url().to_string();
        let store = schema.store();
        (url, schema, store)
    }

    fn submit_stop(store: &PostgresStore, suffix: &str) {
        let submission = spawn_core::command::Submission {
            agent_id: spawn_core::id::AgentId::new(format!("agent_resident_{suffix}"))
                .expect("agent"),
            session_id: spawn_core::id::SessionId::new(format!("session_resident_{suffix}"))
                .expect("session"),
            idempotency_key: spawn_core::id::IdempotencyKey::new(format!("{suffix}-test"))
                .expect("key"),
            action: spawn_core::command::CommandAction::Stop {},
        };
        store
            .submit(
                &spawn_core::id::Principal::new("human").expect("principal"),
                &submission,
            )
            .expect("submit");
    }

    fn connect_in_schema(url: &str, schema: &str) -> Client {
        let mut client = crate::passfile::config(url, crate::testing::test_passfile().as_deref())
            .expect("config")
            .connect(NoTls)
            .expect("connect");
        let quoted = crate::ValidatedSchemaName::parse(schema)
            .expect("schema")
            .quote_ident();
        client
            .batch_execute(&format!("set search_path to {quoted}"))
            .expect("search_path");
        client
    }

    fn tx_row_xid(tx: &mut postgres::Transaction<'_>, event_id: i64) -> u64 {
        tx.query_one(
            "select commit_xid::text from spawn_events where id = $1",
            &[&event_id],
        )
        .expect("commit_xid")
        .get::<_, String>(0)
        .parse()
        .expect("parse commit_xid")
    }

    #[test]
    fn a_notification_ends_the_wait_and_the_watermark_names_the_append() {
        let (_url, _schema, store) = test_env("wake");
        let mut listener = store.listen().expect("listen");
        let _ = listener.wait(Duration::from_millis(500));
        let before = store.watermark().expect("watermark");
        submit_stop(&store, "wake");
        let started = Instant::now();
        assert!(listener.wait(Duration::from_secs(10)).expect("wait") >= 1);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(store.watermark().expect("watermark") > before);
    }

    #[test]
    fn the_next_lease_dates_the_queues_wait() {
        let (_url, _schema, store) = test_env("lease");
        assert_eq!(store.next_lease_ms().expect("lease"), None);
        submit_stop(&store, "lease");
        assert_eq!(store.next_lease_ms().expect("lease"), Some(0));
        assert!(
            store
                .claim("worker-lease", Duration::from_mins(1))
                .expect("claim")
                .is_some()
        );
        assert!(store.next_lease_ms().expect("lease").expect("a lease") > 0);
    }

    #[test]
    fn listen_on_rejects_invalid_channels_and_isolates_from_spawn_events() {
        use spawn_core::port::StoreError;
        let (url, schema, store) = test_env("wake_chan");
        let too_long = "a".repeat(64);
        for bad in ["", "1bad", "a; select 1", "Upper", too_long.as_str()] {
            assert!(
                matches!(store.listen_on(bad), Err(StoreError::Rejected(_))),
                "{bad:?}"
            );
        }
        let mut listener = store.listen_on(&schema).expect("listen_on");
        submit_stop(&store, "wake_chan");
        assert_eq!(listener.wait(Duration::from_millis(50)).expect("wait"), 0);
        let mut notify = crate::passfile::config(&url, None)
            .expect("config")
            .connect(NoTls)
            .expect("notify client");
        notify
            .batch_execute(&format!("notify {}", schema.name()))
            .expect("notify");
        assert!(listener.wait(Duration::from_secs(5)).expect("wait") >= 1);
    }

    #[test]
    fn watermark_holds_back_behind_uncommitted_transaction_and_advances_on_commit() {
        let (url, schema, store) = test_env("wake_xid8_wm");
        let baseline = store.committed_watermark().expect("baseline");
        let kind = serde_json::json!({"name": "session.noted", "detail": {"text": "wm test"}});
        let (mut conn_a, mut conn_b) = (
            connect_in_schema(&url, &schema),
            connect_in_schema(&url, &schema),
        );
        let mut tx_a = conn_a.transaction().expect("begin tx_a");
        let id_a: i64 = tx_a
            .query_one("select out_id from spawn_append_trusted('agent_a', 'session_wm_a', null, 'bridge', null, $1)", &[&kind])
            .expect("append a")
            .get(0);
        let id_b: i64 = conn_b
            .query_one("select out_id from spawn_append_trusted('agent_b', 'session_wm_b', null, 'bridge', null, $1)", &[&kind])
            .expect("append b")
            .get(0);
        assert!(id_b > id_a);
        let while_open = store
            .committed_watermark()
            .expect("watermark while tx_a open");
        assert!(while_open <= baseline && while_open.event_id < id_a);
        assert_eq!(
            store.watermark().expect("scalar watermark"),
            while_open.as_i64()
        );
        tx_a.commit().expect("commit tx_a");
        let after_commit = store.committed_watermark().expect("watermark after commit");
        assert_eq!(after_commit.event_id, id_b);
        assert!(after_commit > baseline && after_commit.commit_xid > 0);
    }

    #[test]
    fn watermark_advances_monotonically_in_xid_order_with_reversed_ids_and_blocker() {
        use spawn_core::event::GlobalPosition;
        use spawn_core::port::EventLog;
        let (url, schema, store) = test_env("wake_rev_xid");
        let baseline = store.committed_watermark().expect("baseline");
        let kind = serde_json::to_value(spawn_core::event::EventKind::ArchiveFailed {
            native: "rev_xid".into(),
            reason: "test".into(),
        })
        .expect("event kind json");
        let (mut conn_b, mut conn_c, mut conn_a) = (
            connect_in_schema(&url, &schema),
            connect_in_schema(&url, &schema),
            connect_in_schema(&url, &schema),
        );
        let append = |tx: &mut postgres::Transaction<'_>, a: &str, s: &str| -> i64 {
            tx.query_one(
                "select out_id from spawn_append_trusted($1, $2, null, 'bridge', null, $3)",
                &[&a, &s, &kind],
            )
            .expect("append")
            .get(0)
        };
        let mut tx_b = conn_b.transaction().expect("tx_b");
        let id_b0 = append(&mut tx_b, "agent_b0", "session_rev_b0");
        let x_b = tx_row_xid(&mut tx_b, id_b0);
        let mut tx_c = conn_c.transaction().expect("tx_c");
        let id_c = append(&mut tx_c, "agent_c", "session_rev_c");
        let x_c = tx_row_xid(&mut tx_c, id_c);
        let mut tx_a = conn_a.transaction().expect("tx_a");
        let id_a = append(&mut tx_a, "agent_a", "session_rev_a");
        let x_a = tx_row_xid(&mut tx_a, id_a);
        assert!(x_b < x_c && x_c < x_a);
        let id_b = append(&mut tx_b, "agent_b", "session_rev_b");
        assert!(id_a < id_b);
        tx_b.commit().expect("commit tx_b");
        let wm_b = store.committed_watermark().expect("wm_b");
        assert_eq!(wm_b, super::CommittedWatermark::new(x_b, id_b));
        assert!(wm_b > baseline);
        tx_a.commit().expect("commit tx_a");
        assert_eq!(store.committed_watermark().expect("wm blocker"), wm_b);
        tx_c.commit().expect("commit tx_c");
        let wm_after_c = store.committed_watermark().expect("wm_after_c");
        assert_eq!(wm_after_c, super::CommittedWatermark::new(x_a, id_a));
        assert!(wm_after_c > wm_b);
        let replayed_ids: Vec<i64> = store
            .read_global(GlobalPosition(u64::try_from(id_b).expect("i64")), 100)
            .expect("read_global")
            .iter()
            .map(|r| i64::try_from(r.position.0).expect("i64"))
            .collect();
        assert_eq!(replayed_ids, vec![id_c, id_a]);
    }

    #[test]
    fn classify_collapses_matching_cost_and_ignores_foreign_notices() {
        let schema = "schema_pr313";
        let mut ours = Hear::default();
        for _ in 0..10 {
            super::classify(COST_CHANNEL, schema, schema, &mut ours);
        }
        assert_eq!(
            ours,
            Hear {
                drained: 10,
                event_wake: false,
                cost_changed: true
            }
        );
        let mut foreign = Hear::default();
        for (ch, p) in [
            (COST_CHANNEL, "some_other_schema"),
            ("spawn_other", schema),
            (COST_CHANNEL, ""),
        ] {
            super::classify(ch, p, schema, &mut foreign);
        }
        assert_eq!(
            foreign,
            Hear {
                drained: 3,
                event_wake: false,
                cost_changed: false
            }
        );
        let mut events = Hear::default();
        super::classify(CHANNEL, "42", schema, &mut events);
        assert_eq!(
            events,
            Hear {
                drained: 1,
                event_wake: true,
                cost_changed: false
            }
        );
        let mut wrong = Hear::default();
        super::classify(COST_CHANNEL, "schema_pr313_extra", schema, &mut wrong);
        assert!(!wrong.cost_changed && wrong.drained == 1);
    }

    #[test]
    fn hear_bounds_a_large_burst_to_the_batch_max() {
        const BURST: usize = HEAR_BATCH_MAX * 2 + 144;
        let (url, schema, store) = test_env("wake_hear_burst");
        let mut listener = store.listen_on(schema.name()).expect("listen_on");
        let mut notify = crate::passfile::config(&url, None)
            .expect("config")
            .connect(NoTls)
            .expect("notify client");
        let burst_i32 = i32::try_from(BURST).expect("i32");
        notify
            .execute(
                "select pg_notify($1, 'burst-' || g::text) from generate_series(1, $2) as g",
                &[&schema.name(), &burst_i32],
            )
            .expect("fire burst");
        let deadline = Instant::now() + Duration::from_secs(15);
        let (mut total, mut max_pass) = (0usize, 0usize);
        while total < BURST && Instant::now() < deadline {
            let wake = listener
                .hear(Duration::from_millis(100), schema.name())
                .expect("hear");
            assert!(wake.drained <= HEAR_BATCH_MAX);
            max_pass = max_pass.max(wake.drained);
            total += wake.drained;
        }
        assert_eq!((total, max_pass), (BURST, HEAR_BATCH_MAX));
        assert_eq!(
            listener
                .hear(Duration::from_millis(100), schema.name())
                .expect("quiet"),
            Hear::default()
        );
    }
}
