//! Multi-host node event log reads (`spawn_node_latest`), background connectors, and concurrent index builds.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::{ConnectOptions, PostgresStore, SchemaScope, SecretString, backend, quote_pg_ident};

/// Connector targeting this store's database and schema on a dedicated bounded connection.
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
    /// Target schema scope.
    #[must_use]
    pub const fn schema_scope(&self) -> &SchemaScope {
        &self.schema
    }

    /// Connect with statement and lock timeouts configured.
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

macro_rules! via_mode_sql {
    () => {
        "'via', case when jsonb_typeof(j.record -> 'via') = 'array' then j.record -> 'via' else '[]'::jsonb end, \
         'mode', coalesce(j.record ->> 'mode', case when jsonb_array_length( \
           case when jsonb_typeof(j.record -> 'via') = 'array' then j.record -> 'via' else '[]'::jsonb end) > 0 \
           then 'relay' else 'direct' end)"
    };
}

macro_rules! joined {
    ($select:expr) => {
        concat!(
            "with recursive names(name) as ( \
               (select e.kind -> 'detail' -> 'record' ->> 'name' from spawn_events e \
                 where e.session_id = 'session_control' and e.event_name = 'node.recorded' \
                   and e.kind -> 'detail' -> 'record' ->> 'type' = 'node.joined' order by 1 limit 1) \
               union all \
               select (select e.kind -> 'detail' -> 'record' ->> 'name' from spawn_events e \
                        where e.session_id = 'session_control' and e.event_name = 'node.recorded' \
                          and e.kind -> 'detail' -> 'record' ->> 'type' = 'node.joined' \
                          and e.kind -> 'detail' -> 'record' ->> 'name' > n.name order by 1 limit 1) \
                 from names n where n.name is not null) \
             select coalesce(jsonb_agg(x.node order by x.name), '[]'::jsonb) from (select ",
            $select,
            " from names n \
              cross join lateral (select n.name, latest.* from spawn_node_latest('node.joined', n.name, 0) latest) j \
               left join lateral spawn_node_latest('node.lost', j.name, j.seq) l on true \
               left join lateral spawn_node_latest('node.back', j.name, j.seq) b on true \
               left join lateral spawn_node_latest('node.heartbeat', j.name, j.seq) h on true \
               left join lateral spawn_node_latest('node.drained', j.name, j.seq) d on true \
               left join lateral spawn_node_latest('node.undrained', j.name, j.seq) u on true \
               left join lateral spawn_node_latest('node.removed', j.name, j.seq) r on true \
              where r.id is null) x"
        )
    };
}

pub(crate) const NODES: &str = joined!(concat!(
    "j.name, (j.record - 'type') || jsonb_build_object( \
      'join', j.id, 'joined_ms', j.at_ms, 'transport', coalesce(j.record ->> 'transport', 'ssh'), \
      'endpoint', case when coalesce(j.record ->> 'transport', 'ssh') <> 'ssh' then j.record ->> 'endpoint' end, ",
    via_mode_sql!(),
    ", 'node_id', j.record ->> 'node_id', 'role', coalesce(j.record ->> 'role', 'worker'), 'zone', j.record ->> 'zone', \
      'state', case when l.seq > coalesce(b.seq, 0) then 'lost' when d.seq > coalesce(u.seq, 0) then 'drained' else 'live' end, \
      'lost_since_ms', case when l.seq > coalesce(b.seq, 0) then l.at_ms end, \
      'heartbeat', case when h.id is not null then jsonb_build_object( \
          'at_ms', h.at_ms, 'load1', h.record -> 'load1', 'mem_available', h.record -> 'mem_available', \
          'disk_free', h.record -> 'disk_free', 'power', h.record -> 'power') end, \
      'power', case when h.id is not null and h.record ? 'power' then h.record -> 'power' else j.record -> 'power' end) as node"
));

pub(crate) const MEMBERS: &str = joined!(concat!(
    "j.name, jsonb_build_object( \
      'name', j.name, 'ssh', j.record ->> 'ssh', 'transport', coalesce(j.record ->> 'transport', 'ssh'), \
      'endpoint', coalesce(j.record ->> 'endpoint', j.record ->> 'ssh'), ",
    via_mode_sql!(),
    ", 'join', j.id, 'beat_ms', h.at_ms, \
      'lost', case when l.id is not null then l.record || jsonb_build_object( \
          'event_id', l.id, 'at_ms', l.at_ms, 'open', l.seq > coalesce(b.seq, 0), \
          'alerted', exists (select 1 from spawn_alerts a where a.key = format('node_lost:%s:%s', j.name, l.id))) end) \
      || jsonb_strip_nulls(jsonb_build_object( \
          'node_id', j.record ->> 'node_id', 'pubkey', j.record ->> 'pubkey', \
          'role', j.record ->> 'role', 'zone', j.record ->> 'zone')) as node"
));

const NODE_INDEX: &str = "((kind -> 'detail' -> 'record' ->> 'type'), (kind -> 'detail' -> 'record' ->> 'name'), session_seq) \
    where session_id = 'session_control' and event_name = 'node.recorded'";
const REMOTE_EXECUTION_INDEX: &str = "(execution_id, id) where execution_id is not null and (source = 'usage' or event_name = 'agent.observed')";
const DISPATCH_WATERMARK_INDEX: &str = "(commit_xid, id) where event_name <> 'agent.observed' \
    and not (event_name = 'node.recorded' and kind -> 'detail' -> 'record' ->> 'type' = 'node.heartbeat')";

pub(crate) const INDEX_LOCK: i32 = 1_399_957_405;
const INDEX_LOCK_WAIT: Duration = Duration::from_mins(2);

const NODE_HEARTBEAT_HISTORY: &str = r"
select coalesce(jsonb_agg(row_json order by at_ms), '[]'::jsonb) from (
  select e.recorded_at_ms as at_ms,
         jsonb_build_object('at_ms', e.recorded_at_ms, 'name', e.kind -> 'detail' -> 'record' ->> 'name',
           'load1', e.kind -> 'detail' -> 'record' -> 'load1',
           'mem_available', e.kind -> 'detail' -> 'record' -> 'mem_available',
           'disk_free', e.kind -> 'detail' -> 'record' -> 'disk_free') as row_json
    from spawn_events e
   where e.session_id = 'session_control' and e.event_name = 'node.recorded'
     and e.kind -> 'detail' -> 'record' ->> 'type' = 'node.heartbeat'
     and e.recorded_at_ms >= $1::bigint and e.recorded_at_ms < $2::bigint
   order by e.recorded_at_ms desc limit $3::bigint) recent";

impl PostgresStore {
    pg_methods! {
        /// Record a masked node fact through `spawn_node_record`.
        pub fn node_record(&self, record: &Value) -> Result<i64, StoreError> {
            query_scalar("select spawn_node_record($1)", &crate::control_mask::masked(record))
        }
        /// Every joined, non-removed node (`NODES`).
        pub fn nodes(&self) -> Result<Value, StoreError> { query_json(NODES) }
        /// Joined node membership for the heartbeat worker (`MEMBERS`).
        pub fn node_members(&self) -> Result<Value, StoreError> { query_json(MEMBERS) }
    }

    /// Create a [`StoreConnector`] targeting this store's database and schema.
    pub fn connector(&self, timeout: Duration) -> StoreConnector {
        StoreConnector {
            url: self.url.clone(),
            passfile: self.options.passfile.clone(),
            schema: self.schema.clone(),
            timeout,
        }
    }

    /// Recorded P1 `node.heartbeat` events in `[since_ms, until_ms)`, oldest first.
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

    pub(crate) fn isolated_indexes(
        tx: &mut postgres::Transaction<'_>,
    ) -> Result<(), postgres::Error> {
        for (name, spec) in [
            ("spawn_events_node", NODE_INDEX),
            ("spawn_events_remote_execution", REMOTE_EXECUTION_INDEX),
            ("spawn_events_dispatch_watermark", DISPATCH_WATERMARK_INDEX),
        ] {
            tx.batch_execute(&format!(
                "create index if not exists {name} on spawn_events {spec}"
            ))?;
        }
        Ok(())
    }

    pub(crate) fn node_index(client: &mut postgres::Client) -> Result<(), StoreError> {
        Self::concurrent_index(client, "spawn_events_node", NODE_INDEX)
    }

    pub(crate) fn remote_execution_index(client: &mut postgres::Client) -> Result<(), StoreError> {
        Self::concurrent_index(
            client,
            "spawn_events_remote_execution",
            REMOTE_EXECUTION_INDEX,
        )
    }

    pub(crate) fn dispatch_watermark_index(
        client: &mut postgres::Client,
    ) -> Result<(), StoreError> {
        Self::concurrent_index(
            client,
            "spawn_events_dispatch_watermark",
            DISPATCH_WATERMARK_INDEX,
        )
    }

    fn concurrent_index(
        client: &mut postgres::Client,
        name: &str,
        spec: &str,
    ) -> Result<(), StoreError> {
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
        let built = crate::retry_lost_race(|| build_index(client, &schema, name, spec))
            .map_err(|error| backend(&error));
        let released = client
            .query_one(
                "select pg_advisory_unlock($1, hashtext($2))",
                &[&INDEX_LOCK, &key],
            )
            .map_err(|error| backend(&error))
            .and_then(|row| {
                row.get::<_, bool>(0).then_some(()).ok_or_else(|| {
                    StoreError::Backend(format!(
                        "the build lock of index {key} was not held at its release"
                    ))
                })
            });
        built.and(released)
    }
}

fn build_index(
    client: &mut postgres::Client,
    schema: &str,
    name: &str,
    spec: &str,
) -> Result<(), postgres::Error> {
    let valid: Option<bool> = client
        .query_opt(
            "select i.indisvalid from pg_index i join pg_class c on c.oid = i.indexrelid \
             join pg_namespace n on n.oid = c.relnamespace where n.nspname = $1 and c.relname = $2",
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
