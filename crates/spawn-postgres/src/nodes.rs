//! The nodes (multi-host P1, docs/fleet-architecture.md §1.2): their
//! records are written through the owner-only `spawn_node_record` and read
//! back from the log, each fact one seek of `spawn_events_node`
//! (`spawn_node_latest`): no table holds them, and no read scans a node's
//! heartbeats.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::{ConnectOptions, PostgresStore, SchemaScope, SecretString, backend, quote_pg_ident};

/// How a background worker reaches this store's database and schema on a
/// connection of its own, made on the worker's thread (never the caller's):
/// every statement bounded by `timeout`, and a lock waited for at most
/// half of it, so the worker never holds the append lock long nor waits on
/// it long.
#[derive(Clone)]
pub struct StoreConnector {
    url: SecretString,
    passfile: Option<PathBuf>,
    schema: SchemaScope,
    timeout: Duration,
}

impl std::fmt::Debug for StoreConnector {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoreConnector")
            .field("url", &self.url)
            .field("passfile", &self.passfile)
            .field("schema", &self.schema)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl StoreConnector {
    /// Whether this connector targets the default `search_path` or a validated isolated schema.
    #[must_use]
    pub const fn schema_scope(&self) -> &SchemaScope {
        &self.schema
    }

    /// Connect (the connect itself bounded at 5 s).
    pub fn connect(&self) -> Result<PostgresStore, StoreError> {
        let mut store = PostgresStore::connect_with_options(
            self.url.expose_secret(),
            &ConnectOptions {
                passfile: self.passfile.clone(),
                statement_timeout: Some(self.timeout),
            },
        )?;
        let timeout = (self.timeout / 2).as_millis().max(1);
        let session = match self.schema.set_search_path_sql() {
            Some(set_path) => format!("set lock_timeout = {timeout}; {set_path}"),
            None => format!("set lock_timeout = {timeout}"),
        };
        store
            .lock()
            .batch_execute(&session)
            .map_err(|error| backend(&error))?;
        store.schema = self.schema.clone();
        Ok(store)
    }
}

/// The current joins: every name a `node.joined` ever named, found by a
/// skip scan of `spawn_events_node` (one seek per name, however often a
/// name was removed and joined again), each name's latest `node.joined`
/// with no `node.removed` after it, and after it its latest record of each
/// type the reads name; `$select` is what each read builds of them.
macro_rules! joined {
    ($select:literal) => {
        concat!(
            r"with recursive names(name) as (
    (select e.kind -> 'detail' -> 'record' ->> 'name' from spawn_events e
      where e.session_id = 'session_control' and e.event_name = 'node.recorded'
        and e.kind -> 'detail' -> 'record' ->> 'type' = 'node.joined'
      order by 1 limit 1)
  union all
    select (select e.kind -> 'detail' -> 'record' ->> 'name' from spawn_events e
             where e.session_id = 'session_control' and e.event_name = 'node.recorded'
               and e.kind -> 'detail' -> 'record' ->> 'type' = 'node.joined'
               and e.kind -> 'detail' -> 'record' ->> 'name' > n.name
             order by 1 limit 1)
      from names n where n.name is not null)
select coalesce(jsonb_agg(x.node order by x.name), '[]'::jsonb) from (select ",
            $select,
            r" from names n
 cross join lateral (select n.name, latest.* from spawn_node_latest('node.joined', n.name, 0) latest) j
  left join lateral spawn_node_latest('node.lost', j.name, j.seq) l on true
  left join lateral spawn_node_latest('node.back', j.name, j.seq) b on true
  left join lateral spawn_node_latest('node.heartbeat', j.name, j.seq) h on true
  left join lateral spawn_node_latest('node.drained', j.name, j.seq) d on true
  left join lateral spawn_node_latest('node.undrained', j.name, j.seq) u on true
  left join lateral spawn_node_latest('node.removed', j.name, j.seq) r on true
 where r.id is null) x"
        )
    };
}

/// Every node joined and not removed, by name: its join record's fields
/// with `join` (the event id) and `joined_ms`; how the primary reaches it,
/// `transport` (`ssh` for a join that says none), `endpoint` (a tcp or udp
/// node's; null for ssh, whose destination stays in `ssh`, which the web
/// read drops), `via` (its hops, `[]` without) and `mode` (relay with hops
/// and direct without when the join says none); `node_id`, `role`
/// (`worker` when the join says none) and `zone` (issue #87, null when the
/// join says none; a join's `pubkey` stays among its fields, which the web
/// read drops); `state`, `lost` before
/// `drained` before `live`; `lost_since_ms`, the time of its open
/// `node.lost` (null unless lost); `heartbeat`, its latest sample
/// `{at_ms, load1, mem_available, disk_free, power}` or null; `power`
/// (issue #91), its latest heartbeat's power, or its join's when no
/// heartbeat holds one, `{on_ac, battery_pct, charging, remaining_mins}`
/// or null (no battery or AC sensor, or records from before power was
/// read).
pub(crate) const NODES: &str = joined!(
    r"j.name, (j.record - 'type') || jsonb_build_object(
      'join', j.id, 'joined_ms', j.at_ms,
      'transport', coalesce(j.record ->> 'transport', 'ssh'),
      'endpoint', case when coalesce(j.record ->> 'transport', 'ssh') <> 'ssh'
                       then j.record ->> 'endpoint' end,
      'via', case when jsonb_typeof(j.record -> 'via') = 'array'
                  then j.record -> 'via' else '[]'::jsonb end,
      'mode', coalesce(j.record ->> 'mode',
                       case when jsonb_array_length(case when jsonb_typeof(j.record -> 'via') = 'array'
                                                         then j.record -> 'via' else '[]'::jsonb end) > 0
                            then 'relay' else 'direct' end),
      'node_id', j.record ->> 'node_id',
      'role', coalesce(j.record ->> 'role', 'worker'),
      'zone', j.record ->> 'zone',
      'state', case when l.seq > coalesce(b.seq, 0) then 'lost'
                    when d.seq > coalesce(u.seq, 0) then 'drained' else 'live' end,
      'lost_since_ms', case when l.seq > coalesce(b.seq, 0) then l.at_ms end,
      'heartbeat', case when h.id is not null then jsonb_build_object(
          'at_ms', h.at_ms, 'load1', h.record -> 'load1',
          'mem_available', h.record -> 'mem_available',
          'disk_free', h.record -> 'disk_free',
          'power', h.record -> 'power') end,
      'power', case when h.id is not null and h.record ? 'power' then h.record -> 'power'
                    else j.record -> 'power' end) as node"
);

/// What the heartbeat worker needs of each node: `{name, ssh, transport,
/// endpoint, via, mode, join, beat_ms, lost}` and, when its join names
/// them (issue #87), `node_id`, `pubkey`, `role` and `zone` (a coord
/// node's `node_id` and `pubkey` pin whom its probes are sealed to; a join
/// without a role is a worker's) (`transport` `ssh`,
/// `endpoint` the ssh destination, `via` `[]` and `mode` as [`NODES`] says
/// for a join that names none), `beat_ms` its latest heartbeat's time or null, `lost`
/// its latest `node.lost` since the join (with `event_id`, `at_ms`,
/// `open`, no `node.back` after it, and `alerted`, its `node_lost` alert
/// fired) or null.
pub(crate) const MEMBERS: &str = joined!(
    r"j.name, jsonb_build_object(
      'name', j.name, 'ssh', j.record ->> 'ssh',
      'transport', coalesce(j.record ->> 'transport', 'ssh'),
      'endpoint', coalesce(j.record ->> 'endpoint', j.record ->> 'ssh'),
      'via', case when jsonb_typeof(j.record -> 'via') = 'array'
                  then j.record -> 'via' else '[]'::jsonb end,
      'mode', coalesce(j.record ->> 'mode',
                       case when jsonb_array_length(case when jsonb_typeof(j.record -> 'via') = 'array'
                                                         then j.record -> 'via' else '[]'::jsonb end) > 0
                            then 'relay' else 'direct' end),
      'join', j.id, 'beat_ms', h.at_ms,
      'lost', case when l.id is not null then l.record || jsonb_build_object(
          'event_id', l.id, 'at_ms', l.at_ms, 'open', l.seq > coalesce(b.seq, 0),
          'alerted', exists (select 1 from spawn_alerts a
                              where a.key = format('node_lost:%s:%s', j.name, l.id))) end)
      || jsonb_strip_nulls(jsonb_build_object(
          'node_id', j.record ->> 'node_id', 'pubkey', j.record ->> 'pubkey',
          'role', j.record ->> 'role', 'zone', j.record ->> 'zone')) as node"
);

/// The open `node_lost` alerts, `{key: subject}`: read once per connection
/// by the heartbeat worker, which keeps them after.
const NODE_ALERTS: &str = r"
select coalesce(jsonb_object_agg(a.key, a.subject), '{}'::jsonb)
  from spawn_alerts a where a.kind = 'node_lost' and a.state = 'open'";

/// The node index (schema.sql, "The nodes"), built concurrently after the
/// schema's transaction: appends go on while it is built. Its spec, after
/// `on <schema>.spawn_events` ([`PostgresStore::concurrent_index`]).
const NODE_INDEX: &str = r"
    ((kind -> 'detail' -> 'record' ->> 'type'),
                     (kind -> 'detail' -> 'record' ->> 'name'), session_seq)
    where session_id = 'session_control' and event_name = 'node.recorded'";

/// The advisory lock namespace (the first key) under which
/// [`PostgresStore::concurrent_index`] builds an index; the second key is
/// `hashtext('<schema>.<index>')`. No other lock of the schema uses it.
pub(crate) const INDEX_LOCK: i32 = 1_399_957_405;

/// How long [`PostgresStore::concurrent_index`] tries for [`INDEX_LOCK`]
/// ([`crate::try_lock_until`]) before it gives up.
const INDEX_LOCK_WAIT: Duration = Duration::from_mins(2);

/// A remote agent job's own events (AR-5C), found by its execution without
/// reading the rest: its usage (source `usage`) and its node's
/// `agent.observed` entries, which tell a remotely delivered task's activity
/// (`TASK_ACTIVITY`) and none of which is any local session's. Built as the
/// node index is, after the schema's transaction. Its spec, as
/// [`NODE_INDEX`]'s.
const REMOTE_EXECUTION_INDEX: &str = r"
    (execution_id, id)
    where execution_id is not null
      and (source = 'usage' or event_name = 'agent.observed')";

/// The dispatch Step's wake frontier index, built as [`NODE_INDEX`] and
/// [`REMOTE_EXECUTION_INDEX`] are (concurrently, after the schema's
/// transaction). Its predicate is exactly the one in
/// [`crate::wake::DISPATCH_WATERMARK`]: the newest `(commit_xid, id)` of a
/// committed event that may require dispatch to act, excluding only the two
/// high-frequency read-only streams that must not wake the heavy planning
/// pass — P1 `node.heartbeat` samples (`node.recorded` with
/// `detail.record.type = 'node.heartbeat'`, a node beats every ~5 s) and
/// external read-only `agent.observed` telemetry. Every other event
/// (`control.recorded`, `observation.recorded`, `artifact.committed`,
/// `turn.stopped`/`turn.failed`, `command.*`, `screen.observed`, and
/// non-heartbeat `node.recorded` transitions such as `node.back` /
/// `remote_job.*`) stays in the index and moves the frontier. The leading
/// `commit_xid` key lets the watermark's lateral backward scan
/// (`commit_xid < wm.safe_xid order by commit_xid desc, id desc limit 1`)
/// read the frontier from the index tail in O(1) instead of scanning the
/// whole log.
const DISPATCH_WATERMARK_INDEX: &str = r"
    (commit_xid, id)
    where event_name <> 'agent.observed'
      and not (
          event_name = 'node.recorded'
          and kind -> 'detail' -> 'record' ->> 'type' = 'node.heartbeat'
      )";

/// Historical P1 `node.heartbeat` samples in `[since_ms, until_ms)`, oldest first.
const NODE_HEARTBEAT_HISTORY: &str = r"
select coalesce(jsonb_agg(row_json order by at_ms), '[]'::jsonb)
  from (select e.recorded_at_ms as at_ms,
               jsonb_build_object(
                   'at_ms', e.recorded_at_ms,
                   'name', e.kind -> 'detail' -> 'record' ->> 'name',
                   'load1', e.kind -> 'detail' -> 'record' -> 'load1',
                   'mem_available', e.kind -> 'detail' -> 'record' -> 'mem_available',
                   'disk_free', e.kind -> 'detail' -> 'record' -> 'disk_free'
               ) as row_json
          from spawn_events e
         where e.session_id = 'session_control'
           and e.event_name = 'node.recorded'
           and e.kind -> 'detail' -> 'record' ->> 'type' = 'node.heartbeat'
           and e.recorded_at_ms >= $1::bigint
           and e.recorded_at_ms < $2::bigint
         order by e.recorded_at_ms desc
         limit $3::bigint) recent";

impl PostgresStore {
    /// A [`StoreConnector`] to this store's database and schema; no I/O.
    pub fn connector(&self, timeout: Duration) -> StoreConnector {
        StoreConnector {
            url: self.url.clone(),
            passfile: self.options.passfile.clone(),
            schema: self.schema.clone(),
            timeout,
        }
    }

    /// Record a node's fact through `spawn_node_record` (owner only), every
    /// string masked as every control record is. Returns the event's id.
    pub fn node_record(&self, record: &Value) -> Result<i64, StoreError> {
        Ok(self
            .query_one(
                "select spawn_node_record($1)",
                &[&crate::control_mask::masked(record)],
            )?
            .get(0))
    }

    /// Every node joined and not removed (`NODES`), an array.
    pub fn nodes(&self) -> Result<Value, StoreError> {
        self.query_json(NODES, &[])
    }

    /// The joined nodes' membership (`MEMBERS`), an array; prepared
    /// once, since the heartbeat worker reads it again and again.
    pub fn node_members(&self) -> Result<Value, StoreError> {
        self.query_json(MEMBERS, &[])
    }

    /// The open `node_lost` alerts (`NODE_ALERTS`), `{key: subject}`.
    pub fn node_alerts(&self) -> Result<Value, StoreError> {
        self.query_json(NODE_ALERTS, &[])
    }

    /// Recorded P1 `node.heartbeat` events in `[since_ms, until_ms)`, oldest first,
    /// capped at `limit` newest events.
    pub fn node_heartbeat_history(
        &self,
        since_ms: i64,
        until_ms: i64,
        limit: i64,
    ) -> Result<Value, StoreError> {
        if until_ms <= since_ms || limit < 1 {
            return Ok(Value::Array(Vec::new()));
        }
        self.query_json(NODE_HEARTBEAT_HISTORY, &[&since_ms, &until_ms, &limit])
    }

    /// Build the node index when it is not there, or not valid (a build
    /// cut short leaves an invalid one, dropped and built again):
    /// concurrently, outside any transaction, so no append waits for it.
    /// A second migration finds it and does nothing.
    pub(crate) fn node_index(client: &mut postgres::Client) -> Result<(), StoreError> {
        Self::concurrent_index(client, "spawn_events_node", NODE_INDEX)
    }

    /// Build the remote execution index ([`REMOTE_EXECUTION_INDEX`]) as
    /// [`Self::node_index`] builds its own.
    pub(crate) fn remote_execution_index(client: &mut postgres::Client) -> Result<(), StoreError> {
        Self::concurrent_index(
            client,
            "spawn_events_remote_execution",
            REMOTE_EXECUTION_INDEX,
        )
    }

    /// Build the dispatch watermark index ([`DISPATCH_WATERMARK_INDEX`]) as
    /// [`Self::node_index`] builds its own: the partial `(commit_xid, id)`
    /// index backing [`crate::wake::DISPATCH_WATERMARK`].
    pub(crate) fn dispatch_watermark_index(
        client: &mut postgres::Client,
    ) -> Result<(), StoreError> {
        Self::concurrent_index(
            client,
            "spawn_events_dispatch_watermark",
            DISPATCH_WATERMARK_INDEX,
        )
    }

    /// The index `name` of the session's schema, on its `spawn_events` by
    /// `spec` (what follows `on <table>`), built concurrently when it is
    /// not there, or not valid (dropped concurrently first). The schema is
    /// named in every statement: an index of the name in another schema of
    /// the search path is never taken for it, nor dropped.
    ///
    /// Under a session lock of its own ([`INDEX_LOCK`], per schema and
    /// index; neither the append lock nor the server's migration lock): two
    /// migrations never both find an index invalid, nor one drop what the
    /// other just built. The lock is tried, not waited on in a statement:
    /// a statement waiting holds a snapshot, which a concurrent build by
    /// the lock's holder would wait for in turn. Between tries no statement
    /// runs. Not had within [`INDEX_LOCK_WAIT`]: an error. Released however
    /// the build ends; a release that fails is the answer when the build
    /// did not fail first.
    fn concurrent_index(
        client: &mut postgres::Client,
        name: &str,
        spec: &str,
    ) -> Result<(), StoreError> {
        // No schema on the search path: NULL, refused as not a string.
        let schema: String = client
            .query_one("select current_schema()::text", &[])
            .and_then(|row| row.try_get(0))
            .map_err(|error| backend(&error))?;
        let key = format!("{schema}.{name}");
        let had = crate::try_lock_until(INDEX_LOCK_WAIT, || {
            client
                .query_one(
                    "select pg_try_advisory_lock($1, hashtext($2))",
                    &[&INDEX_LOCK, &key],
                )
                .map(|row| row.get::<_, bool>(0))
        })
        .map_err(|error| backend(&error))?;
        if !had {
            return Err(StoreError::Backend(format!(
                "the build lock of index {key} was not had within {} s",
                INDEX_LOCK_WAIT.as_secs()
            )));
        }
        let built = build_index(client, &schema, name, spec).map_err(|error| backend(&error));
        let released = client
            .query_one(
                "select pg_advisory_unlock($1, hashtext($2))",
                &[&INDEX_LOCK, &key],
            )
            .map_err(|error| backend(&error))
            .and_then(|row| {
                if row.get::<_, bool>(0) {
                    Ok(())
                } else {
                    Err(StoreError::Backend(format!(
                        "the build lock of index {key} was not held at its release"
                    )))
                }
            });
        built.and(released)
    }
}

/// [`PostgresStore::concurrent_index`]'s work, under its lock: index
/// `name` of `schema` checked, dropped when invalid, built on
/// `<schema>.spawn_events` by `spec` when absent.
fn build_index(
    client: &mut postgres::Client,
    schema: &str,
    name: &str,
    spec: &str,
) -> Result<(), postgres::Error> {
    let valid: Option<bool> = client
        .query_opt(
            "select i.indisvalid from pg_index i
               join pg_class c on c.oid = i.indexrelid
               join pg_namespace n on n.oid = c.relnamespace
              where n.nspname = $1 and c.relname = $2",
            &[&schema, &name],
        )?
        .map(|row| row.get(0));
    let quoted = quote_pg_ident(schema);
    match valid {
        Some(true) => return Ok(()),
        Some(false) => {
            client.batch_execute(&format!(
                "drop index concurrently if exists {quoted}.{name}"
            ))?;
        }
        None => {}
    }
    client.batch_execute(&format!(
        "create index concurrently if not exists {name} on {quoted}.spawn_events {spec}"
    ))
}
