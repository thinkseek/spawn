//! `spawn loop`'s leader lock and fencing epoch, one of each per scope.
//!
//! A scope is what one resident loop leads: the schema the event log
//! (`spawn_events`) resolves in, named by its OID, and the loop's Bridge
//! shard (`i/n`; an unsharded loop is `0/1`). Two loops of one scope never
//! act together: the first takes the scope's advisory lock on its own
//! session ([`PostgresStore::loop_lead`]), and the second stands by until
//! that session ends. Loops of different shards each lead their own.
//!
//! Taking the lock moves the scope's epoch (`spawn_loop_fences`) one up in
//! the same statement, on the same session. Every connection the leader
//! opens while it leads carries `<scope>@<epoch>` in the session setting
//! `spawn.loop_fence` ([`PostgresStore::fenced`]), and every write to a
//! table of the schema is checked against the scope's epoch inside the
//! statement (`spawn_loop_fence_check`, a statement trigger on each table,
//! reading the epoch row `for share`). A loop whose lock session died while
//! its other connections lived therefore writes nothing once a successor
//! has led: each statement either commits before the successor's epoch, or
//! is refused with [`StoreError::Fenced`] and writes nothing. A connection
//! that carries no fence (`spawn serve`, the CLI, the integrator) is never
//! checked.
//!
//! The scope comes from where `spawn_events` resolves (`to_regclass`), not
//! from `current_schema()`: a search path with an empty schema ahead of the
//! fleet's still names the fleet's schema, and a session where the event
//! log does not resolve at all leads nothing ([`PostgresStore::loop_scope`]
//! is `None`), which the loop takes as a startup error.

use spawn_core::port::{BridgeShard, StoreError};

use crate::{PostgresStore, quote_pg_ident};

/// The SQLSTATE `spawn_loop_fence_check` refuses a stale write with.
pub(crate) const FENCED_SQLSTATE: &str = "SPF01";

/// The session setting a fenced connection carries: `<scope>@<epoch>`.
pub(crate) const FENCE_SETTING: &str = "spawn.loop_fence";

/// Bounded wait for the claim's epoch upsert behind a stale transaction
/// holding `FOR SHARE` on the fence row. Without the bound a promotion can
/// hang forever behind a retired term's open transaction instead of failing
/// fast, dropping its store, and retrying after the loop's backoff.
pub(crate) const CLAIM_LOCK_TIMEOUT: &str = "2000ms";

/// Two-key advisory-lock namespace for the loops' leader locks, a key of
/// its own beside the Bridges' (`1_399_957_338`) and every lock in
/// `schema.sql`. The second key is the scope's hash.
const LOCK_NAMESPACE: i32 = 1_399_957_339;

/// The schema `spawn_events` resolves in on this session, by name and OID.
const RESOLVE: &str = "select n.nspname::text as schema, n.oid::bigint as oid
                         from pg_class c join pg_namespace n on n.oid = c.relnamespace
                        where c.oid = to_regclass('spawn_events')";

/// What one loop leads: the event log's schema and the loop's shard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopScope {
    schema: String,
    oid: i64,
    index: u16,
    total: u16,
}

impl LoopScope {
    /// The scope's key: `<schema oid>:<shard index>/<shard total>`, the
    /// fence row's and (hashed) the lock's.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}:{}/{}", self.oid, self.index, self.total)
    }

    /// The OID of the schema the event log resolves in.
    #[must_use]
    pub const fn schema_oid(&self) -> i64 {
        self.oid
    }
}

/// One leader's term of a scope: the scope's key and the epoch its lock
/// moved to. Displayed as the session setting carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopFence {
    scope: String,
    epoch: i64,
}

impl LoopFence {
    /// Build a term fence from a scope key ([`LoopScope::key`]) and the epoch
    /// its claim moved the row to.
    #[must_use]
    pub fn new(scope: impl Into<String>, epoch: i64) -> Self {
        Self {
            scope: scope.into(),
            epoch,
        }
    }

    /// The scope's key ([`LoopScope::key`]).
    #[must_use]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// The epoch this term holds.
    #[must_use]
    pub const fn epoch(&self) -> i64 {
        self.epoch
    }
}

impl std::fmt::Display for LoopFence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}@{}", self.scope, self.epoch)
    }
}

/// One try for a scope's leader lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lead {
    /// Another session holds it: nothing was written.
    Standby,
    /// This session holds it now, at the term's epoch; the session carries
    /// that fence from here on.
    Leader(LoopFence),
}

impl PostgresStore {
    /// The scope this session leads as `shard`: the schema `spawn_events`
    /// resolves in through this session's search path, or `None` when it
    /// resolves nowhere (no schema the path names holds the event log).
    pub fn loop_scope(&self, shard: BridgeShard) -> Result<Option<LoopScope>, StoreError> {
        let (index, total) = shard.index_and_total();
        Ok(self.query_opt(RESOLVE, &[])?.map(|row| LoopScope {
            schema: row.get("schema"),
            oid: row.get("oid"),
            index,
            total,
        }))
    }

    /// Take `scope`'s leader lock on this store's own session without
    /// waiting for the advisory lock. Held: the scope's epoch moved up one
    /// inside an explicit transaction with a bounded `lock_timeout`, and this
    /// session carries the new fence; the store remembers the fence string so
    /// a later [`PostgresStore::reconnect`] re-applies it. Not held: nothing
    /// written.
    ///
    /// The epoch upsert can block on a stale transaction holding `FOR SHARE`
    /// on the fence row (a retired term whose stop timed out). The claim
    /// bounds that wait with [`CLAIM_LOCK_TIMEOUT`]; on any error the
    /// transaction is rolled back and the advisory lock this try acquired is
    /// released best-effort, because session advisory locks survive a
    /// transaction rollback. The lock itself is the session's: it goes when
    /// the session ends (the loop exits, is killed, or loses its connection).
    /// A caller whose claim fails drops the store, so no failed try's
    /// session — and no stacked advisory acquisition — leaks.
    pub fn loop_lead(&self, scope: &LoopScope) -> Result<Lead, StoreError> {
        let key = scope.key();
        let mut client = self.lock();

        let mut tx = client
            .transaction()
            .map_err(|error| crate::backend(&error))?;
        let claimed: Result<Option<i64>, StoreError> = (|| {
            // `set_config(..., true)` is SET LOCAL: the bound dies with the
            // claim transaction, and the parameter is passed as a value.
            tx.execute(
                "select set_config('lock_timeout', $1, true)",
                &[&CLAIM_LOCK_TIMEOUT],
            )
            .map_err(|error| crate::backend(&error))?;
            let held: bool = tx
                .query_one(
                    "select pg_try_advisory_lock($1, hashtext($2)) as held",
                    &[&LOCK_NAMESPACE, &key],
                )
                .map_err(|error| crate::backend(&error))?
                .get("held");
            if !held {
                return Ok(None);
            }
            let sql = format!(
                "insert into {schema}.spawn_loop_fences as f (scope, epoch)
                 values ($1, 1)
                 on conflict (scope) do update set epoch = f.epoch + 1, led_at = now()
                 returning f.epoch",
                schema = quote_pg_ident(&scope.schema),
            );
            let row = tx
                .query_one(&sql, &[&key])
                .map_err(|error| crate::backend(&error))?;
            let epoch: i64 = row.get(0);
            // Session-level GUC (`is_local = false`): it outlives the claim
            // transaction on the committed path, exactly like the old
            // single-statement CTE's set_config. The rendered fence is one
            // text parameter: concatenating an `i64` parameter in SQL would
            // let operator resolution type it as text and fail serialization.
            let fence_value = format!("{key}@{epoch}");
            tx.execute(
                "select set_config($1, $2, false)",
                &[&FENCE_SETTING, &fence_value],
            )
            .map_err(|error| crate::backend(&error))?;
            Ok(Some(epoch))
        })();

        let epoch = match claimed {
            Ok(Some(epoch)) => epoch,
            Ok(None) => {
                tx.commit().map_err(|error| crate::backend(&error))?;
                return Ok(Lead::Standby);
            }
            Err(error) => {
                let _ = tx.rollback();
                // The advisory lock is session-scoped and survived the
                // rollback; release the acquisition this failed try took so a
                // retry on a fresh store does not find it still held here.
                let _ = client.execute(
                    "select pg_advisory_unlock($1, hashtext($2))",
                    &[&LOCK_NAMESPACE, &key],
                );
                return Err(error);
            }
        };
        tx.commit().map_err(|error| crate::backend(&error))?;

        let fence = LoopFence::new(key, epoch);
        *self
            .fence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fence.to_string());
        Ok(Lead::Leader(fence))
    }

    /// This store with its session carrying `fence`: every write it makes
    /// from now on is checked against the scope's epoch (module doc). A
    /// connection this store makes ([`PostgresStore::new_connection`])
    /// carries it too.
    pub fn fenced(self, fence: &LoopFence) -> Result<Self, StoreError> {
        let rendered = fence.to_string();
        let store = self.carrying(&rendered)?;
        *store
            .fence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rendered);
        Ok(store)
    }

    /// This store with its session's `spawn.loop_fence` set to `fence`
    /// (`<scope>@<epoch>`, as [`LoopFence`] displays).
    pub(crate) fn carrying(self, fence: &str) -> Result<Self, StoreError> {
        self.query_one(
            "select set_config($1, $2, false)",
            &[&FENCE_SETTING, &fence],
        )?;
        Ok(self)
    }

    /// The fence this session carries, if any: the session itself is where
    /// it is kept, so the store holds nothing more than its connection.
    pub fn carried_fence(&self) -> Result<Option<String>, StoreError> {
        Ok(self
            .query_one(
                "select current_setting($1, true) as fence",
                &[&FENCE_SETTING],
            )?
            .get::<_, Option<String>>("fence")
            .filter(|fence| !fence.is_empty()))
    }

    /// The epoch `scope` is at now: `None` before any loop led it.
    pub fn loop_epoch(&self, scope: &LoopScope) -> Result<Option<i64>, StoreError> {
        let sql = format!(
            "select epoch from {}.spawn_loop_fences where scope = $1",
            quote_pg_ident(&scope.schema)
        );
        Ok(self
            .query_opt(&sql, &[&scope.key()])?
            .map(|row| row.get("epoch")))
    }
}
