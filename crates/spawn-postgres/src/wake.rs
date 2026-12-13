//! Waking on change: the committed event watermark (authoritative boundary)
//! and `LISTEN spawn_events` (wake-up hint).
//!
//! `spawn loop` decides what to do from records, and a record is written
//! only by an append: `spawn_append_trusted` notifies `spawn_events` with
//! every event it writes. So two things say something about the log,
//! and only one of them is authoritative:
//!
//! - the committed watermark ([`CommittedWatermark`], [`PostgresStore::committed_watermark`],
//!   [`PostgresStore::watermark`]): bounded below any in-flight transaction
//!   (`commit_xid < wm.safe_xid` and strictly before any later-id out-of-order
//!   commit via `commit_watermark_cte!()`). A step that has acted on this
//!   watermark has acted on every committed event at or below it, and an
//!   in-flight writer with a smaller `id` holds the watermark back until it
//!   commits so slower transactions are never silently skipped;
//! - a notification on `spawn_events` ([`PostgresStore::listen`]): an advisory
//!   wake-up **hint** only, never a commit or visibility boundary. A lost,
//!   missed, reordered, or uncommitted notification proves nothing, and its
//!   absence is never read as "nothing happened": the next pass reads the
//!   authoritative committed watermark anyway (docs/design.md §14).
//!
//! Times the loop waits for are not in this module: they are computed by
//! each step from the records it read (a delivery's retry, a stall's bound,
//! a lease's `lease_until_ms`), never counted by the loop.

use std::time::Duration;

use postgres::{Client, NoTls};

use crate::PostgresStore;
use spawn_core::port::StoreError;

use crate::backend;

/// Authoritative committed log frontier: `(commit_xid, event_id)` of the
/// newest committed event strictly below `wm.safe_xid` (`commit_watermark_cte!()`),
/// ordered lexicographically by `commit_xid` first and `event_id` second.
///
/// Both fields are `0` on an empty or wholly uncommitted log. Safe to compare
/// monotonically across commits and to resume replay from `(commit_xid, id) >
/// cursor` without skipping out-of-order lower `event_id` commits.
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

    /// Return the scalar `i64` event-id of the frontier event.
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.event_id
    }
}

pub(crate) fn parse_commit_xid(raw: &str) -> Result<u64, StoreError> {
    raw.parse::<u64>()
        .map_err(|error| StoreError::Corrupt(format!("invalid commit_xid {raw:?}: {error}")))
}

/// The log's authoritative committed frontier in `(commit_xid, id)` order
/// strictly below the schema-scoped `xid8` commit watermark
/// (`commit_watermark_cte!()`), `('0', 0)` on an empty or wholly uncommitted log.
pub(crate) const WATERMARK: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    "
      select coalesce(top.commit_xid, '0'::xid8)::text as xid,
             coalesce(top.id, 0) as id,
             wm.wm_raced,
             (wm.safe_xid < pg_snapshot_xmax(snap.s)) as wm_held
        from wm
        cross join snap
        left join lateral (
            select commit_xid, id
              from spawn_events
             where commit_xid < wm.safe_xid
             order by commit_xid desc, id desc
             limit 1
        ) top on true"
);

/// The dispatch Step's authoritative wake frontier: the newest committed
/// event below `wm.safe_xid` (`commit_watermark_cte!()`) that is NOT one
/// of the two high-frequency read-only streams the idle dispatch pass must
/// ignore — P1 `node.heartbeat` samples (`node.recorded` with
/// `kind -> detail -> record ->> type = 'node.heartbeat'`, a node beats
/// every ~5 s) and external read-only `agent.observed` telemetry.
///
/// This is the gate `spawn loop`'s dispatch Step decides from
/// (`PostgresStore::dispatch_watermark`). It is deliberately broader than
/// `remote_jobs::PostgresStore::control_watermark` (control records only):
/// when a local worker finishes a turn, Bridge/Observer record
/// `artifact.committed`, `turn.stopped`, `observation.recorded` and
/// `command.finished` — none of which is `control.recorded` — and dispatch
/// owns `deliver::collect_reports` (`.spawn/report.md` -> `task.reported`)
/// and `ack::answers`. Gating on the control-only frontier left dispatch
/// asleep after `task.delivered`, stalling `rsi/scenarios/059.sh` at the
/// 150 s reported wait (P0, PR #559 RC5). The unfiltered [`WATERMARK`]
/// frontier in turn woke the ~33-query planning pass on every heartbeat.
/// Everything else — `control.recorded`, `observation.recorded`,
/// `artifact.committed`, `turn.stopped`/`turn.failed`, `command.*`,
/// `screen.observed`, and non-heartbeat `node.recorded` transitions
/// (`node.back`, `remote_job.*`) — moves this frontier and wakes dispatch.
///
/// The predicate matches the partial index
/// `spawn_events_dispatch_watermark` (`nodes.rs::DISPATCH_WATERMARK_INDEX`)
/// exactly, so the lateral backward scan reads the frontier from the index
/// tail. Like [`WATERMARK`], it selects `wm.wm_raced` (and the snapshot
/// hold flag) for [`PostgresStore::query_one_watermark`]'s race retry.
pub(crate) const DISPATCH_WATERMARK: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    "
      select coalesce(top.commit_xid, '0'::xid8)::text as xid,
             coalesce(top.id, 0) as id,
             wm.wm_raced,
             (wm.safe_xid < pg_snapshot_xmax(snap.s)) as wm_held
        from wm
        cross join snap
        left join lateral (
            select commit_xid, id
              from spawn_events
             where commit_xid < wm.safe_xid
               and event_name <> 'agent.observed'
               and not (
                   event_name = 'node.recorded'
                   and kind -> 'detail' -> 'record' ->> 'type' = 'node.heartbeat'
               )
             order by commit_xid desc, id desc
             limit 1
        ) top on true"
);

/// Cache key for the integrator. Feature maps also have direct writes
/// (including sync state changes that leave updated_at_ms untouched).
#[derive(Debug, PartialEq, Eq)]
pub struct IntegrateWatermark {
    /// The same filtered, commit-safe frontier used by dispatch.
    pub events: i64,
    /// Mission, task and alert writes are serialized by the control session.
    pub control: i64,
    maps: Option<String>,
}

/// When the earliest leased command in the queue may be claimed: the next
/// time the Bridge has work it cannot do now. `null` when nothing is
/// unfinished; `0` when an unfinished command holds no lease at all (a
/// command that waits behind another), which this loop cannot date: it is
/// due at the next pass.
pub(crate) const NEXT_LEASE: &str = concat!(
    "select min(coalesce(c.lease_until_ms, 0)) from spawn_commands c",
    " where c.state not in ('finished', 'failed', 'cancelled')"
);

/// What [`PostgresStore::watermark_status`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatermarkStatus {
    /// The committed watermark, as [`PostgresStore::watermark`] reads it.
    pub watermark: i64,
    /// An open transaction holds it back: a later commit may not be under
    /// it yet, and is read once that transaction ends.
    pub held: bool,
}

/// Combined loop watermarks (`WATERMARK` + `DISPATCH_WATERMARK` + `wm_held`)
/// read in one round trip under a single `commit_watermark_cte!()` snapshot.
pub(crate) const LOOP_WATERMARKS: &str = concat!(
    "with ",
    commit_watermark_cte!(),
    "
      select coalesce(top.id, 0) as watermark,
             coalesce(dispatch.id, 0) as dispatch_watermark,
             wm.wm_raced,
             (wm.safe_xid < pg_snapshot_xmax(snap.s)) as wm_held
        from wm
        cross join snap
        left join lateral (
            select commit_xid, id
              from spawn_events
             where commit_xid < wm.safe_xid
             order by commit_xid desc, id desc
             limit 1
        ) top on true
        left join lateral (
            select commit_xid, id
              from spawn_events
             where commit_xid < wm.safe_xid
               and event_name <> 'agent.observed'
               and not (
                   event_name = 'node.recorded'
                   and kind -> 'detail' -> 'record' ->> 'type' = 'node.heartbeat'
               )
             order by commit_xid desc, id desc
             limit 1
        ) dispatch on true"
);

/// Both committed frontiers read by [`PostgresStore::loop_watermarks`] in one
/// round trip, together with the snapshot hold flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopWatermarks {
    /// Unfiltered committed event watermark (`WATERMARK`).
    pub watermark: i64,
    /// Heartbeat/telemetry-filtered committed frontier (`DISPATCH_WATERMARK`).
    pub dispatch_watermark: i64,
    /// Whether an open transaction holds the safe watermark back.
    pub held: bool,
}

/// The channel `spawn_append_trusted` notifies on every append.
const CHANNEL: &str = "spawn_events";

/// The channel a cost fold that changed the cost record notifies, its
/// payload the schema of that record (`spawn_cost_record`,
/// `spawn_cost_archive_record`; [`PostgresStore::cost_record_schema`]). A
/// hint like `CHANNEL`'s, never a record.
pub const COST_CHANNEL: &str = "spawn_cost";

impl PostgresStore {
    /// Authoritative committed event frontier (`WATERMARK`), typed as
    /// [`CommittedWatermark`].
    ///
    /// Runs as one read-only commit-watermark snapshot (`commit_xid < safe_xid`,
    /// retrying on snapshot race, no advisory lock); malformed `xid8` text maps to
    /// [`StoreError::Corrupt`] and connection loss to [`StoreError::Unreachable`].
    pub fn committed_watermark(&self) -> Result<CommittedWatermark, StoreError> {
        let row = self.query_one_watermark(WATERMARK, &[])?;
        let xid: String = row.get("xid");
        let commit_xid = parse_commit_xid(&xid)?;
        Ok(CommittedWatermark::new(commit_xid, row.get("id")))
    }

    /// The committed watermark ([`Self::watermark`]) and whether an open
    /// transaction holds it back (`wm_held`: the safe bound is below the
    /// snapshot's `xmax`, so an event committed after that transaction began
    /// is not yet under the watermark). Read in the same statement; the
    /// watermark itself is exactly [`Self::watermark`]'s.
    pub fn watermark_status(&self) -> Result<WatermarkStatus, StoreError> {
        let row = self.query_one_watermark(WATERMARK, &[])?;
        Ok(WatermarkStatus {
            watermark: row.get("id"),
            held: row.get("wm_held"),
        })
    }

    /// Scalar committed event watermark (`WATERMARK`), equivalent to
    /// `self.committed_watermark()?.as_i64()`.
    pub fn watermark(&self) -> Result<i64, StoreError> {
        self.committed_watermark().map(CommittedWatermark::as_i64)
    }

    /// The dispatch Step's wake frontier (`DISPATCH_WATERMARK`): the scalar
    /// `spawn_events.id` of the newest committed event that is neither a P1
    /// `node.heartbeat` sample nor read-only `agent.observed` telemetry.
    ///
    /// `spawn loop` gates the heavy dispatch pass on this instead of the
    /// control-only `control_watermark` (which misses the worker-turn events that
    /// complete a local task's report chain) or the unfiltered [`Self::watermark`]
    /// (which moves on every heartbeat). The commit-watermark CTE and
    /// `query_one_watermark` give the same in-flight transaction safety and race
    /// retry as [`Self::watermark`]; the matching partial index
    /// `spawn_events_dispatch_watermark` backs the frontier scan.
    pub fn dispatch_watermark(&self) -> Result<i64, StoreError> {
        let row = self.query_one_watermark(DISPATCH_WATERMARK, &[])?;
        Ok(row.get("id"))
    }

    /// Read the integrator's key and database clock in one snapshot.
    /// A held frontier may hide an already visible write, so return no key
    /// until it clears. Only tuple metadata is read from the map table.
    pub fn integrate_watermark(&self) -> Result<Option<(IntegrateWatermark, i64)>, StoreError> {
        static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            format!(
            "select w.*, spawn_now_ms() as now_ms,
                    coalesce((select id from spawn_events where session_id = 'session_control'
                                and event_name = 'control.recorded' order by id desc limit 1), 0) as control,
                    (select md5(string_agg(mission_id::text || ':' || xmin::text, ',' order by mission_id))
                       from mission_feature_maps) as maps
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

    /// Read both the unfiltered [`Self::watermark_status`] frontier and the
    /// heartbeat/telemetry-filtered [`Self::dispatch_watermark`] frontier in a
    /// single database round trip (`LOOP_WATERMARKS`).
    pub fn loop_watermarks(&self) -> Result<LoopWatermarks, StoreError> {
        let row = self.query_one_watermark(LOOP_WATERMARKS, &[])?;
        Ok(LoopWatermarks {
            watermark: row.get("watermark"),
            dispatch_watermark: row.get("dispatch_watermark"),
            held: row.get("wm_held"),
        })
    }

    /// The time the earliest unfinished command may be claimed
    /// (`NEXT_LEASE`): `None` when no command is unfinished.
    pub fn next_lease_ms(&self) -> Result<Option<i64>, StoreError> {
        Ok(self.query_one(NEXT_LEASE, &[])?.get(0))
    }

    /// Listen for this database's event notifications on a connection of
    /// its own ([`Listener`]).
    pub fn listen(&self) -> Result<Listener, StoreError> {
        self.listen_channels(&[CHANNEL])
    }

    /// [`Self::listen`], and on the same connection for the cost record's
    /// changes ([`COST_CHANNEL`]): what `spawn serve`'s stream tells its
    /// pages. Read with [`Listener::hear`].
    pub fn listen_with_cost(&self) -> Result<Listener, StoreError> {
        self.listen_channels(&[CHANNEL, COST_CHANNEL])
    }

    /// Listen on a caller-chosen PostgreSQL channel on a connection of its own.
    ///
    /// Tests sharing `SPAWN_TEST_DATABASE_URL` via [`crate::testing::TestSchema`]
    /// share the database-wide `spawn_events` channel, so a test asserting that
    /// no PostgreSQL notification wakes its wait isolates itself by listening on
    /// a schema-unique channel instead.
    #[cfg(any(test, feature = "testing"))]
    pub fn listen_on(&self, channel: &str) -> Result<Listener, StoreError> {
        let valid = !channel.is_empty()
            && channel.len() <= 63
            && channel
                .bytes()
                .next()
                .is_some_and(|first| first.is_ascii_lowercase() || first == b'_')
            && channel
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
        if !valid {
            return Err(StoreError::Rejected(format!(
                "channel name {channel:?} is not a lowercase bare identifier of at most 63 bytes"
            )));
        }
        self.listen_channels(&[channel])
    }

    fn listen_channels(&self, channels: &[&str]) -> Result<Listener, StoreError> {
        // `listen()` opens 1 private `LISTEN` connection outside any `RoleConnPool`:
        // `spawn serve`'s single shared hub in `ServePools` therefore holds 1 pooled
        // events connection + 1 private connection, staying within the default
        // `SPAWN_SERVE_EVENTS_POOL=2` budget solely because there is a single hub.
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

/// Maximum notifications [`Listener::hear`] processes in one pass. A burst
/// larger than this is drained across consecutive passes instead of cloning
/// the whole queue into a vector under one call (ADR-003 Finding 5).
pub const HEAR_BATCH_MAX: usize = 256;

/// Outcome of one bounded [`Listener::hear`] pass.
///
/// Notifications are classified by reference while they are popped; their
/// channel/payload strings are never cloned. A whole burst of matching cost
/// notices collapses to the single [`Hear::cost_changed`] flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Hear {
    /// Notifications consumed from the connection this pass (at most
    /// [`HEAR_BATCH_MAX`]; a full batch may leave more buffered for the next
    /// pass).
    pub drained: usize,
    /// At least one `spawn_events` notification was consumed: the log may
    /// have grown and the caller should page the authoritative watermark.
    pub event_wake: bool,
    /// At least one `spawn_cost` notification whose payload is exactly the
    /// schema the caller reads: the cost record changed. Any number of such
    /// notices in the pass sets this flag once.
    pub cost_changed: bool,
}

/// Classify one consumed notification by its borrowed channel/payload,
/// counting it in [`Hear::drained`]. Notifications from other channels or
/// other schemas are consumed (so the queue stays bounded) but set no flag.
fn classify(channel: &str, payload: &str, cost_schema: &str, hear: &mut Hear) {
    hear.drained += 1;
    if channel == CHANNEL {
        hear.event_wake = true;
    } else if channel == COST_CHANNEL && payload == cost_schema {
        hear.cost_changed = true;
    }
}

/// A connection that holds `LISTEN spawn_events` for the loop, so a change
/// ends its wait at once. Notifications are **only an advisory hint** to look
/// again — never a commit or visibility boundary; always read
/// [`PostgresStore::committed_watermark`] / [`PostgresStore::watermark`] to determine
/// which committed events exist.
pub struct Listener {
    client: Client,
}

impl Listener {
    /// Wait up to `timeout` for a notification: the number drained. A
    /// notification already buffered ends the wait at once, and the ones
    /// behind it are counted too (a burst is one wake-up; the caller acts on
    /// it by reading the watermark once, so a notification left unread only
    /// wakes the next pass a little sooner). A disconnect ends the wait, and
    /// the caller reconnects on its next pass.
    pub fn wait(&mut self, timeout: Duration) -> Result<usize, StoreError> {
        use fallible_iterator::FallibleIterator;
        let mut received = self.drain();
        if received > 0 {
            return Ok(received);
        }
        let blocked = {
            let mut notifications = self.client.notifications();
            let mut waiting = notifications.timeout_iter(timeout);
            matches!(waiting.next(), Ok(Some(_)))
        };
        if blocked {
            received += 1;
            received += self.drain();
        }
        Ok(received)
    }

    /// One bounded hearing pass for the `spawn serve` stream.
    ///
    /// First consumes notifications already buffered on the connection, up
    /// to [`HEAR_BATCH_MAX`]; when the buffer is empty and `timeout` is
    /// nonzero, waits up to `timeout` for the first notification and then
    /// drains the ones behind it within the same bound. Each notification is
    /// classified in place (see [`Hear`]): `spawn_events` sets
    /// [`Hear::event_wake`], a `spawn_cost` notice carrying exactly
    /// `cost_schema` sets [`Hear::cost_changed`] (collapsed to one flag no
    /// matter how many folds burst), and every other notice is counted only.
    /// A pass that fills the batch cap leaves the remainder buffered for the
    /// next call. A connection failure is an error: a caller acting on what
    /// it hears must know that it can hear nothing more.
    pub fn hear(&mut self, timeout: Duration, cost_schema: &str) -> Result<Hear, StoreError> {
        let mut hear = Hear::default();
        self.drain_buffered(cost_schema, &mut hear)?;
        if hear.drained == 0 && !timeout.is_zero() {
            let first = {
                use fallible_iterator::FallibleIterator;
                let mut notifications = self.client.notifications();
                let mut waiting = notifications.timeout_iter(timeout);
                waiting.next().map_err(|error| backend(&error))?
            };
            if let Some(notification) = first {
                classify(
                    notification.channel(),
                    notification.payload(),
                    cost_schema,
                    &mut hear,
                );
                self.drain_buffered(cost_schema, &mut hear)?;
            }
        }
        Ok(hear)
    }

    /// Consume currently buffered notifications until the batch cap or the
    /// queue is empty, classifying each by reference.
    fn drain_buffered(&mut self, cost_schema: &str, hear: &mut Hear) -> Result<(), StoreError> {
        use fallible_iterator::FallibleIterator;
        let mut notifications = self.client.notifications();
        let mut buffered = notifications.iter();
        while hear.drained < HEAR_BATCH_MAX {
            let Some(notification) = buffered.next().map_err(|error| backend(&error))? else {
                break;
            };
            classify(
                notification.channel(),
                notification.payload(),
                cost_schema,
                hear,
            );
        }
        Ok(())
    }

    /// Every notification already buffered on the connection.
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

    use super::{CHANNEL, COST_CHANNEL, HEAR_BATCH_MAX, Hear};
    use crate::PostgresStore;

    /// A notification ends the wait at once, another connection's append is
    /// what sends it, and the watermark names that append afterwards. Needs
    /// `SPAWN_TEST_DATABASE_URL`, like the integration tests.
    #[test]
    fn a_notification_ends_the_wait_and_the_watermark_names_the_append() {
        use spawn_core::port::CommandQueue;
        let url = std::env::var("SPAWN_TEST_DATABASE_URL")
            .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
        let schema = crate::testing::TestSchema::new("wake");
        let store = PostgresStore::connect_in_schema_with_options(
            &url,
            &schema,
            &crate::testing::test_connect_options(),
        )
        .expect("migrate");
        let mut listener = store.listen().expect("listen");
        // The channel is the database's, not the schema's: another case's
        // append may be waiting in it. Drain those first.
        let _ = listener.wait(Duration::from_millis(500));
        let before = store.watermark().expect("watermark");
        let submission = spawn_core::command::Submission {
            agent_id: spawn_core::id::AgentId::new("agent_resident_wake").expect("agent"),
            session_id: spawn_core::id::SessionId::new("session_resident_wake").expect("session"),
            idempotency_key: spawn_core::id::IdempotencyKey::new("wake-test").expect("key"),
            action: spawn_core::command::CommandAction::Stop {},
        };
        store
            .submit(
                &spawn_core::id::Principal::new("human").expect("principal"),
                &submission,
            )
            .expect("submit");
        // The clock starts at the wait, not at the submit: `spawn_submit`
        // takes the append lock, which a loaded test database can hold for
        // seconds, and what this case is about is the wait, not the write.
        // A notification sent before the wait may still be buffered: it is
        // read back at once rather than waited for.
        let started = Instant::now();
        let received = listener.wait(Duration::from_secs(10)).expect("wait");
        assert!(received >= 1, "the append notified the listener");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait ended with the notification, not its timeout"
        );
        assert!(
            store.watermark().expect("watermark") > before,
            "the append moved the watermark"
        );
        drop(store);
    }

    /// `next_lease_ms` dates the wait the Bridge's claim would otherwise
    /// have to poll for. Needs `SPAWN_TEST_DATABASE_URL`.
    #[test]
    fn the_next_lease_dates_the_queues_wait() {
        use spawn_core::port::CommandQueue;
        let url = std::env::var("SPAWN_TEST_DATABASE_URL")
            .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
        let schema = crate::testing::TestSchema::new("lease");
        let store = PostgresStore::connect_in_schema_with_options(
            &url,
            &schema,
            &crate::testing::test_connect_options(),
        )
        .expect("migrate");
        assert_eq!(
            store.next_lease_ms().expect("lease"),
            None,
            "an empty queue"
        );
        let submission = spawn_core::command::Submission {
            agent_id: spawn_core::id::AgentId::new("agent_resident_lease").expect("agent"),
            session_id: spawn_core::id::SessionId::new("session_resident_lease").expect("session"),
            idempotency_key: spawn_core::id::IdempotencyKey::new("lease-test").expect("key"),
            action: spawn_core::command::CommandAction::Stop {},
        };
        store
            .submit(
                &spawn_core::id::Principal::new("human").expect("principal"),
                &submission,
            )
            .expect("submit");
        assert_eq!(
            store.next_lease_ms().expect("lease"),
            Some(0),
            "an unfinished command with no lease is due at once"
        );
        let claimed = store
            .claim("worker-lease", Duration::from_mins(1))
            .expect("claim");
        assert!(claimed.is_some(), "the Bridge claims the command");
        let due = store.next_lease_ms().expect("lease").expect("a lease");
        assert!(due > 0, "the claimed command's lease dates the next pass");
        drop(store);
    }

    /// `listen_on` validates channel identifiers and isolates a test listener
    /// from the database-wide `spawn_events` channel while still delivering real
    /// PostgreSQL notifications on its own channel. Needs
    /// `SPAWN_TEST_DATABASE_URL`.
    #[test]
    fn listen_on_rejects_invalid_channels_and_isolates_from_spawn_events() {
        use postgres::NoTls;
        use spawn_core::port::{CommandQueue, StoreError};

        let url = std::env::var(crate::testing::TEST_DATABASE_URL)
            .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
        let schema = crate::testing::TestSchema::new("wake_chan");
        let store = PostgresStore::connect_in_schema_with_options(
            &url,
            &schema,
            &crate::testing::test_connect_options(),
        )
        .expect("migrate");

        let too_long = "a".repeat(64);
        for bad in ["", "1bad", "a; select 1", "Upper", too_long.as_str()] {
            assert!(
                matches!(store.listen_on(bad), Err(StoreError::Rejected(_))),
                "invalid channel {bad:?} must be rejected"
            );
        }

        let mut listener = store.listen_on(&schema).expect("listen_on");
        let submission = spawn_core::command::Submission {
            agent_id: spawn_core::id::AgentId::new("agent_resident_wake_chan").expect("agent"),
            session_id: spawn_core::id::SessionId::new("session_resident_wake_chan")
                .expect("session"),
            idempotency_key: spawn_core::id::IdempotencyKey::new("wake-chan-test").expect("key"),
            action: spawn_core::command::CommandAction::Stop {},
        };
        store
            .submit(
                &spawn_core::id::Principal::new("human").expect("principal"),
                &submission,
            )
            .expect("submit");
        assert_eq!(
            listener.wait(Duration::from_millis(50)).expect("wait"),
            0,
            "database-wide spawn_events must not wake an isolated test channel"
        );

        let mut notify = crate::passfile::config(&url, None)
            .expect("config")
            .connect(NoTls)
            .expect("notify client");
        notify
            .batch_execute(&format!("notify {}", schema.name()))
            .expect("notify");
        assert!(
            listener.wait(Duration::from_secs(5)).expect("wait") >= 1,
            "isolated channel must still deliver real PostgreSQL notifications"
        );
        drop(listener);
        drop(notify);
        drop(store);
    }

    /// Out-of-order commits: an in-flight writer holding a lower event id (`id_a`)
    /// holds `committed_watermark()` / `watermark()` below `id_a` even after another
    /// session commits a higher `id_b > id_a`, advancing cleanly to `id_b` once the
    /// earlier writer commits. Needs `SPAWN_TEST_DATABASE_URL`.
    #[test]
    fn watermark_holds_back_behind_uncommitted_transaction_and_advances_on_commit() {
        use postgres::{Client, NoTls};

        let url = std::env::var(crate::testing::TEST_DATABASE_URL)
            .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
        let schema = crate::testing::TestSchema::new("wake_xid8_wm");
        let store = PostgresStore::connect_in_schema_with_options(
            &url,
            &schema,
            &crate::testing::test_connect_options(),
        )
        .expect("migrate");
        let baseline = store.committed_watermark().expect("baseline");

        let connect_in_schema = || -> Client {
            let mut client =
                crate::passfile::config(&url, crate::testing::test_passfile().as_deref())
                    .expect("config")
                    .connect(NoTls)
                    .expect("connect");
            client
                .batch_execute(&format!("set search_path to {}", schema.name()))
                .expect("search_path");
            client
        };

        let kind = serde_json::json!({"name": "session.noted", "detail": {"text": "wm test"}});
        let mut conn_a = connect_in_schema();
        let mut conn_b = connect_in_schema();

        let mut tx_a = conn_a.transaction().expect("begin tx_a");
        let id_a: i64 = tx_a
            .query_one(
                "select out_id from spawn_append_trusted('agent_a', 'session_wm_a', null, 'bridge', null, $1)",
                &[&kind],
            )
            .expect("append a")
            .get(0);

        let id_b: i64 = conn_b
            .query_one(
                "select out_id from spawn_append_trusted('agent_b', 'session_wm_b', null, 'bridge', null, $1)",
                &[&kind],
            )
            .expect("append b")
            .get(0);
        assert!(id_b > id_a, "expected id_b ({id_b}) > id_a ({id_a})");

        let while_open = store
            .committed_watermark()
            .expect("watermark while tx_a open");
        assert!(
            while_open <= baseline && while_open.event_id < id_a,
            "committed watermark {while_open:?} jumped past uncommitted id_a={id_a} (baseline={baseline:?})"
        );
        assert_eq!(
            store.watermark().expect("scalar watermark"),
            while_open.as_i64()
        );

        tx_a.commit().expect("commit tx_a");
        let after_commit = store.committed_watermark().expect("watermark after commit");
        assert_eq!(
            after_commit.event_id, id_b,
            "watermark advances past both committed writes once tx_a commits: {after_commit:?}"
        );
        assert!(after_commit > baseline && after_commit.commit_xid > 0);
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

    /// Reversed `commit_xid` vs `id` order with a third older-XID blocker:
    /// B allocates `x_b` first, C allocates `x_c` second (staying open), A
    /// allocates `x_a` third and appends `id_a < id_b`, then B appends `id_b`
    /// and commits first. The frontier advances to `(x_b, id_b)`, does NOT
    /// move backward `id_b -> 0 -> id_b` when A commits behind open C, advances
    /// monotonically to `(x_a, id_a)` once C commits, and `read_global` from
    /// `id_b` recovers `id_a` without skipping or duplicating.
    #[test]
    fn watermark_advances_monotonically_in_xid_order_with_reversed_ids_and_blocker() {
        use postgres::{Client, NoTls};
        use spawn_core::event::GlobalPosition;
        use spawn_core::port::EventLog;

        let url = std::env::var(crate::testing::TEST_DATABASE_URL)
            .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
        let schema = crate::testing::TestSchema::new("wake_rev_xid");
        let store = PostgresStore::connect_in_schema_with_options(
            &url,
            &schema,
            &crate::testing::test_connect_options(),
        )
        .expect("migrate");
        let baseline = store.committed_watermark().expect("baseline");

        let connect_in_schema = || -> Client {
            let mut client =
                crate::passfile::config(&url, crate::testing::test_passfile().as_deref())
                    .expect("config")
                    .connect(NoTls)
                    .expect("connect");
            let quoted = crate::ValidatedSchemaName::parse(schema.name())
                .expect("schema")
                .quote_ident();
            client
                .batch_execute(&format!("set search_path to {quoted}"))
                .expect("search_path");
            client
        };

        let kind = serde_json::to_value(spawn_core::event::EventKind::ArchiveFailed {
            native: "rev_xid".to_string(),
            reason: "test".to_string(),
        })
        .expect("event kind json");
        let (mut conn_b, mut conn_c, mut conn_a) = (
            connect_in_schema(),
            connect_in_schema(),
            connect_in_schema(),
        );
        let mut tx_b = conn_b.transaction().expect("begin tx_b");
        let id_b0: i64 = tx_b
            .query_one("select out_id from spawn_append_trusted('agent_b0', 'session_rev_b0', null, 'bridge', null, $1)", &[&kind])
            .expect("append b0")
            .get(0);
        let x_b = tx_row_xid(&mut tx_b, id_b0);
        let mut tx_c = conn_c.transaction().expect("begin tx_c");
        let id_c: i64 = tx_c
            .query_one("select out_id from spawn_append_trusted('agent_c', 'session_rev_c', null, 'bridge', null, $1)", &[&kind])
            .expect("append c")
            .get(0);
        let x_c = tx_row_xid(&mut tx_c, id_c);
        let mut tx_a = conn_a.transaction().expect("begin tx_a");
        let id_a: i64 = tx_a
            .query_one("select out_id from spawn_append_trusted('agent_a', 'session_rev_a', null, 'bridge', null, $1)", &[&kind])
            .expect("append a")
            .get(0);
        let x_a = tx_row_xid(&mut tx_a, id_a);
        assert!(x_b < x_c && x_c < x_a, "x_b={x_b}, x_c={x_c}, x_a={x_a}");

        // B appends id_b > id_a under earlier x_b and commits first.
        let id_b: i64 = tx_b
            .query_one("select out_id from spawn_append_trusted('agent_b', 'session_rev_b', null, 'bridge', null, $1)", &[&kind])
            .expect("append b")
            .get(0);
        assert!(id_a < id_b, "expected id_a ({id_a}) < id_b ({id_b})");

        tx_b.commit().expect("commit tx_b");
        let wm_b = store.committed_watermark().expect("wm after tx_b commit");
        assert_eq!(wm_b, super::CommittedWatermark::new(x_b, id_b));
        assert!(wm_b > baseline);

        // Now A (with x_a > x_c and id_a < id_b) commits while C stays open.
        tx_a.commit().expect("commit tx_a");
        assert_eq!(
            store
                .committed_watermark()
                .expect("wm while blocker C open"),
            wm_b,
            "frontier must not move backward behind committed B when lower-id A commits above open blocker C"
        );

        // Release blocker C -> frontier advances monotonically in XID order to (x_a, id_a).
        tx_c.commit().expect("commit tx_c");
        let wm_after_c = store
            .committed_watermark()
            .expect("wm after blocker C commit");
        assert_eq!(wm_after_c, super::CommittedWatermark::new(x_a, id_a));
        assert!(wm_after_c > wm_b);

        let replayed = store
            .read_global(GlobalPosition(u64::try_from(id_b).expect("i64")), 100)
            .expect("read_global from id_b");
        let replayed_ids: Vec<i64> = replayed
            .iter()
            .map(|r| i64::try_from(r.position.0).expect("i64"))
            .collect();
        assert_eq!(replayed_ids, vec![id_c, id_a]);
    }

    /// Classification is by borrowed channel/payload and collapses any number
    /// of matching cost notices to one flag; foreign schemas and channels are
    /// counted but set no wake flag (ADR-003 Finding 5).
    #[test]
    fn classify_collapses_matching_cost_and_ignores_foreign_notices() {
        let schema = "schema_pr313";

        // A whole burst of this schema's cost folds: one collapsed flag,
        // every notice still counted.
        let mut ours = Hear::default();
        for _ in 0..10 {
            super::classify(COST_CHANNEL, schema, schema, &mut ours);
        }
        assert_eq!(
            ours,
            Hear {
                drained: 10,
                event_wake: false,
                cost_changed: true,
            }
        );

        // Another schema's cost notices and unrelated channels are consumed
        // (drained counts them) but wake neither the log nor the cost fold.
        let mut foreign = Hear::default();
        super::classify(COST_CHANNEL, "some_other_schema", schema, &mut foreign);
        super::classify("spawn_other", schema, schema, &mut foreign);
        super::classify(COST_CHANNEL, "", schema, &mut foreign);
        assert_eq!(
            foreign,
            Hear {
                drained: 3,
                event_wake: false,
                cost_changed: false,
            }
        );

        // The event channel wakes the log regardless of its payload.
        let mut events = Hear::default();
        super::classify(CHANNEL, "42", schema, &mut events);
        assert_eq!(
            events,
            Hear {
                drained: 1,
                event_wake: true,
                cost_changed: false,
            }
        );

        // A cost notice on the right channel but a different payload is a
        // foreign schema's fold, not ours.
        let mut wrong_payload = Hear::default();
        super::classify(
            COST_CHANNEL,
            "schema_pr313_extra",
            schema,
            &mut wrong_payload,
        );
        assert!(!wrong_payload.cost_changed);
        assert_eq!(wrong_payload.drained, 1);
    }

    /// A burst larger than [`HEAR_BATCH_MAX`] is split into bounded passes:
    /// no pass ever reports more than the cap, the cap is actually reached,
    /// and every notification on the listener's isolated channel is consumed
    /// exactly once. Needs `SPAWN_TEST_DATABASE_URL`.
    #[test]
    fn hear_bounds_a_large_burst_to_the_batch_max() {
        const BURST: usize = HEAR_BATCH_MAX * 2 + 144;
        use postgres::NoTls;

        let url = std::env::var(crate::testing::TEST_DATABASE_URL)
            .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
        let schema = crate::testing::TestSchema::new("wake_hear_burst");
        let store = PostgresStore::connect_in_schema_with_options(
            &url,
            &schema,
            &crate::testing::test_connect_options(),
        )
        .expect("migrate");
        // The schema-unique channel isolates this burst from every parallel
        // test sharing the database-wide spawn channels.
        let mut listener = store.listen_on(schema.name()).expect("listen_on");

        let mut notify = crate::passfile::config(&url, None)
            .expect("config")
            .connect(NoTls)
            .expect("notify client");
        // `generate_series(1, $2)` resolves to the int4 overload because the
        // literal `1` is integer, so the bound must bind as i32. Payloads are
        // distinct on purpose: PostgreSQL coalesces identical (channel,
        // payload) notices produced by one transaction into a single
        // notification, which would hide the batch splitting this test pins.
        let burst_i32 = i32::try_from(BURST).expect("burst count fits i32");
        notify
            .execute(
                "select pg_notify($1, 'burst-' || g::text) \
                 from generate_series(1, $2) as g",
                &[&schema.name(), &burst_i32],
            )
            .expect("fire the burst");

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut total = 0usize;
        let mut max_pass = 0usize;
        while total < BURST && Instant::now() < deadline {
            let wake = listener
                .hear(Duration::from_millis(100), schema.name())
                .expect("hear");
            assert!(
                wake.drained <= HEAR_BATCH_MAX,
                "one pass must never process more than the batch bound"
            );
            max_pass = max_pass.max(wake.drained);
            total += wake.drained;
        }
        assert_eq!(total, BURST, "every burst notification is consumed once");
        assert_eq!(
            max_pass, HEAR_BATCH_MAX,
            "the burst must be split at the {HEAR_BATCH_MAX}-notice cap"
        );

        // The queue is now empty: a bounded wait times out with a zero pass.
        let quiet = listener
            .hear(Duration::from_millis(100), schema.name())
            .expect("quiet hear");
        assert_eq!(quiet, Hear::default());
        drop(listener);
        drop(notify);
        drop(store);
    }
}
