//! The leased command queue port over `spawn_commands`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use postgres::Client;
use spawn_core::command::{Claimed, Outcome, Submission};
use spawn_core::id::{CommandId, Principal};
use spawn_core::port::{BridgeShard, CommandOwnership, CommandQueue, ShardCoverage, StoreError};

use crate::PostgresStore;
use crate::row::{agent_id, bigint, command_id, corrupt, session_id};

/// `$1` principal, `$2` idempotency key, `$3` agent, `$4` session, `$5` action.
pub(crate) const SUBMIT: &str = "select out_id from spawn_submit($1, $2, $3, $4, $5)";

/// Lease the next command, if any. `$1` worker, `$2` lease in milliseconds,
/// `$3` the max claim attempts before the claim dead-letters a poison
/// command (#381; `0` disables the cap).
pub(crate) const CLAIM: &str =
    "select out_id, out_attempt, out_agent, out_session, out_action, out_principal,
            out_created_at_ms
                   from spawn_claim($1, $2, $3)";

/// Lease the next command owned by shard `$3 / $4`, if any; `$5` is the
/// max claim-attempt cap (#381).
pub(crate) const CLAIM_SHARD: &str =
    "select out_id, out_attempt, out_agent, out_session, out_action, out_principal,
            out_created_at_ms
                   from spawn_claim_shard($1, $2, $3, $4, $5)";

/// Renew the current claim's lease: `$1` command, `$2` attempt, `$3` ms.
pub(crate) const LEASE_RENEW: &str = "select spawn_lease_renew($1, $2, $3)";

/// How many times a non-waiting command may be claimed before the claim
/// sweep dead-letters it (#381). Legitimate `:waiting` re-claims are exempt
/// in SQL; this bounds crash-looping / repeatedly-failing handlers.
pub(crate) const CLAIM_MAX_ATTEMPTS: i32 = 32;

fn claimed_from_row(row: &postgres::Row) -> Result<Claimed, StoreError> {
    Ok(Claimed {
        command_id: command_id(row, "out_id"),
        attempt: u32::try_from(row.get::<_, i32>("out_attempt")).unwrap_or(0),
        agent_id: agent_id(row, "out_agent")?,
        session_id: session_id(row, "out_session")?,
        principal: row.get("out_principal"),
        created_at_ms: row.get("out_created_at_ms"),
        action: row.get("out_action"),
    })
}

/// Two-key advisory-lock namespace for Bridges, a key of their own: the
/// integrator's lock (`INTEGRATOR_LOCK_KEY`, 1_399_957_336), the append lock
/// (1_399_957_335), the landing lock (1_399_957_337) and the others in
/// `schema.sql` never share it, so a Bridge cannot read as an integrator. The
/// second key includes both schema and worker, so test schemas and
/// differently named workers stay apart.
const WORKER_LOCK_NAMESPACE: i32 = 1_399_957_338;
const WORKER_LOCK: &str = "select pg_try_advisory_lock(
    $1, hashtext(current_schema() || ':bridge:' || $2)) as held,
    hashtext(current_schema() || ':bridge:' || $2) as lock_key";
/// Whether this session holds the worker `$2`'s lock (`$1` the namespace):
/// `pg_locks` shows a two-key advisory lock as the two keys in `classid`
/// and `objid` (each as an unsigned `oid`), `objsubid` 2.
macro_rules! worker_held {
    () => {
        "exists (select 1 from pg_locks l
                  where l.locktype = 'advisory' and l.granted
                    and l.pid = pg_backend_pid() and l.objsubid = 2
                    and l.classid = $1::int4::oid
                    and l.objid = hashtext(current_schema() || ':bridge:' || $2)::oid)"
    };
}
/// The worker's shard unregistered, while this session still holds its lock.
const UNREGISTER_HELD: &str = concat!(
    "select spawn_unregister_bridge_shard($2) where ",
    worker_held!()
);
/// The worker's lock let go, if this session holds it.
const UNLOCK_HELD: &str = concat!(
    "select pg_advisory_unlock($1, hashtext(current_schema() || ':bridge:' || $2)) where ",
    worker_held!()
);

/// Holds the same server session as the store, not a separate connection: if
/// this session dies, both the ownership lock and every queue operation die
/// together. SIGKILL therefore frees the lock without running Rust destructors.
/// A store that reconnects takes the lock again on its new session
/// ([`PostgresStore::reconnect`]), and this guard lets it go there.
struct PostgresOwnership {
    client: Arc<Mutex<Client>>,
    workers: Arc<Mutex<std::collections::HashMap<String, BridgeShard>>>,
    worker: String,
}

impl CommandOwnership for PostgresOwnership {}

impl Drop for PostgresOwnership {
    /// Under the session lock, as a reconnect takes the store's workers
    /// ([`PostgresStore::reconnect`]): the worker leaves the map only once
    /// its lock is let go, so a reconnect finds it either held or gone.
    fn drop(&mut self) {
        let mut client = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(error) = let_worker_go(&mut client, &self.worker) {
            eprintln!("spawn: {error}");
        }
        self.workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.worker);
    }
}

/// Unregister `worker`'s shard and let its lock go, on `client`'s session,
/// if that session holds the lock: one that does not (a reconnect another
/// owner beat to the worker) leaves that owner's registration alone. A
/// session already gone holds neither: that is no failure. Both steps are
/// tried; the first that failed on a live session is the error, naming the
/// worker and the step (a registration left behind is read as absent, its
/// lock gone: `spawn_shard_coverage`).
pub(crate) fn let_worker_go(client: &mut Client, worker: &str) -> Result<(), StoreError> {
    let mut failed = None;
    for (step, sql) in [("unregister", UNREGISTER_HELD), ("unlock", UNLOCK_HELD)] {
        if let Err(error) = client.query(sql, &[&WORKER_LOCK_NAMESPACE, &worker]) {
            let error = crate::backend(&error);
            if client.is_closed() || matches!(error, StoreError::Unreachable(_)) {
                return Ok(());
            }
            failed.get_or_insert(error.during(&format!("Bridge worker {worker}: {step}")));
        }
    }
    failed.map_or(Ok(()), Err)
}

/// What taking a Bridge worker on a store's session came to.
pub(crate) enum Taken {
    /// The session holds the worker's lock and its shard is registered;
    /// this many of the worker's live leases were made claimable.
    Owned(u64),
    /// Another session holds the worker's lock.
    ElsewhereHeld,
}

/// The refusal of a worker another session owns.
pub(crate) fn still_owned(worker: &str) -> StoreError {
    StoreError::Rejected(format!(
        "Bridge worker {worker} is still owned by a live process"
    ))
}

/// A worker's shard registered, under the lock key it holds.
const REGISTER: &str = "select spawn_register_bridge_shard($1, $2, $3, $4)";

/// A worker's live leases made claimable at once. Deliberately a direct
/// owner-only update, not a definer function a restricted queue login could
/// use to steal leases.
const EXPIRE_LEASES: &str = "update spawn_commands
    set lease_until_ms = spawn_now_ms()
  where state not in ('finished', 'failed', 'cancelled')
    and lease_worker = $1
    and lease_until_ms > spawn_now_ms()";

impl PostgresStore {
    /// A Bridge's ownership of `worker`, on `client`, this store's session
    /// under its lock: the worker's lock, its shard registered, and its live
    /// leases claimable at once, as the first recover takes it and as a
    /// reconnect takes it again on a new session
    /// ([`PostgresStore::reconnect`]). A failure after the lock lets the lock
    /// and the registration go again. An error names the worker and the
    /// step that failed.
    pub(crate) fn take_worker(
        &self,
        client: &mut Client,
        worker: &str,
        shard: BridgeShard,
    ) -> Result<Taken, StoreError> {
        let (index, total) = shard.index_and_total();
        let step = |what: &str| format!("Bridge worker {worker}: {what}");
        let row = self
            .with_statement(client, WORKER_LOCK, |client, statement| {
                client.query_one(statement, &[&WORKER_LOCK_NAMESPACE, &worker])
            })
            .map_err(|error| error.during(&step("take its lock")))?;
        if !row.get::<_, bool>("held") {
            return Ok(Taken::ElsewhereHeld);
        }
        let lock_key: i32 = row.get("lock_key");
        let shard_index = i32::from(index);
        let shard_total = i32::from(total);
        let registered = self
            .with_statement(client, REGISTER, |client, statement| {
                client.query(statement, &[&worker, &shard_index, &shard_total, &lock_key])
            })
            .map_err(|error| error.during(&step("register its shard")))
            .and_then(|_| {
                self.with_statement(client, EXPIRE_LEASES, |client, statement| {
                    client.execute(statement, &[&worker])
                })
                .map_err(|error| error.during(&step("make its leases claimable")))
            });
        match registered {
            Ok(recovered) => Ok(Taken::Owned(recovered)),
            Err(error) => {
                if let Err(also) = let_worker_go(client, worker) {
                    eprintln!("spawn: {also}");
                }
                Err(error)
            }
        }
    }
}

impl CommandQueue for PostgresStore {
    fn recover_worker(
        &self,
        worker: &str,
    ) -> Result<(Box<dyn CommandOwnership>, usize), StoreError> {
        self.recover_worker_for_shard(worker, BridgeShard::All)
    }

    /// Under the session lock, as a reconnect takes the store's workers
    /// ([`PostgresStore::reconnect`]).
    fn recover_worker_for_shard(
        &self,
        worker: &str,
        shard: BridgeShard,
    ) -> Result<(Box<dyn CommandOwnership>, usize), StoreError> {
        let mut client = self.lock();
        match self
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(worker.to_string())
        {
            std::collections::hash_map::Entry::Occupied(_) => return Err(still_owned(worker)),
            std::collections::hash_map::Entry::Vacant(free) => {
                free.insert(shard);
            }
        }
        let taken = self.take_worker(&mut client, worker, shard);
        if let Ok(Taken::Owned(recovered)) = taken {
            return Ok((
                Box::new(PostgresOwnership {
                    client: self.client.clone(),
                    workers: self.workers.clone(),
                    worker: worker.to_string(),
                }),
                usize::try_from(recovered).unwrap_or(usize::MAX),
            ));
        }
        self.workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(worker);
        match taken {
            Err(error) => Err(error),
            Ok(_) => Err(still_owned(worker)),
        }
    }

    fn shard_coverage(&self) -> Result<Option<ShardCoverage>, StoreError> {
        let rows = self.query(
            "select out_total, out_present from spawn_shard_coverage()",
            &[],
        )?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let total_i32: i32 = row.get("out_total");
        let total = u16::try_from(total_i32)
            .map_err(|_| StoreError::Backend(format!("invalid shard total {total_i32}")))?;
        let raw_present: Vec<i32> = row.get("out_present");
        let mut present_set = std::collections::BTreeSet::new();
        for idx_i32 in raw_present {
            let idx = u16::try_from(idx_i32)
                .map_err(|_| StoreError::Backend(format!("invalid shard index {idx_i32}")))?;
            if idx < total {
                present_set.insert(idx);
            }
        }
        let present: Vec<u16> = present_set.iter().copied().collect();
        let missing: Vec<u16> = (0..total)
            .filter(|idx| !present_set.contains(idx))
            .collect();
        Ok(Some(ShardCoverage {
            total,
            present,
            missing,
        }))
    }

    fn record_engine_check(
        &self,
        worker: &str,
        running: &[spawn_core::id::ExecutionId],
    ) -> Result<(), StoreError> {
        // A direct owner-only update, as the lease recovery's, on the
        // connection that holds the worker's lock (the ownership shares
        // it): its pid and start time name that lock holder, which a later
        // backend given the same pid does not share.
        let running: Vec<&str> = running
            .iter()
            .map(spawn_core::id::ExecutionId::as_str)
            .collect();
        self.execute(
            "update spawn_bridge_shards
                set checked_ms = spawn_now_ms(), checked_pid = pg_backend_pid(),
                    checked_backend_start = (select a.backend_start from pg_stat_activity a
                                              where a.pid = pg_backend_pid()),
                    checked_executions = $2
              where worker = $1",
            &[&worker, &running],
        )?;
        Ok(())
    }

    /// Submits a command via `spawn_submit(...)` in one transaction, deduplicating
    /// on `(principal, idempotency_key)` and returning the assigned [`CommandId`].
    ///
    /// Errors: invalid/disallowed submissions map to [`StoreError::Rejected`],
    /// serialization faults to [`StoreError::Corrupt`], and connectivity errors to
    /// [`StoreError::Unreachable`].
    fn submit(
        &self,
        principal: &Principal,
        submission: &Submission,
    ) -> Result<CommandId, StoreError> {
        let action = serde_json::to_value(&submission.action).map_err(corrupt)?;
        let row = self.query_one(
            SUBMIT,
            &[
                &principal.as_str(),
                &submission.idempotency_key.as_str(),
                &submission.agent_id.as_str(),
                &submission.session_id.as_str(),
                &action,
            ],
        )?;
        Ok(command_id(&row, "out_id"))
    }

    fn claim(&self, worker: &str, ttl: Duration) -> Result<Option<Claimed>, StoreError> {
        self.claim_for_shard(worker, ttl, BridgeShard::All)
    }

    /// Claims the next eligible command for `worker` (scoped to `shard`) in one
    /// `spawn_claim` / `spawn_claim_shard` transaction, assigning a `ttl` lease
    /// and dead-lettering non-waiting commands past `CLAIM_MAX_ATTEMPTS`.
    fn claim_for_shard(
        &self,
        worker: &str,
        ttl: Duration,
        shard: BridgeShard,
    ) -> Result<Option<Claimed>, StoreError> {
        let ttl = bigint(ttl.as_millis());
        let cap = CLAIM_MAX_ATTEMPTS;
        let rows = match shard {
            BridgeShard::All => self.query(CLAIM, &[&worker, &ttl, &cap])?,
            BridgeShard::Partition(partition) => {
                let shard_index = i32::from(partition.index());
                let shard_total = i32::from(partition.total());
                self.query(
                    CLAIM_SHARD,
                    &[&worker, &ttl, &shard_index, &shard_total, &cap],
                )?
            }
        };
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        claimed_from_row(row).map(Some)
    }

    fn renew_lease(&self, claimed: &Claimed, ttl: Duration) -> Result<(), StoreError> {
        let attempt = i32::try_from(claimed.attempt).unwrap_or(i32::MAX);
        let command = bigint(claimed.command_id.0);
        let ms = bigint(ttl.as_millis());
        let renewed: bool = self
            .query_one(LEASE_RENEW, &[&command, &attempt, &ms])?
            .get(0);
        if renewed {
            Ok(())
        } else {
            Err(StoreError::LeaseLost {
                command: claimed.command_id,
                attempt: claimed.attempt,
            })
        }
    }

    fn release(&self, claimed: &Claimed, retry_in: Duration) -> Result<(), StoreError> {
        let attempt = i32::try_from(claimed.attempt).unwrap_or(i32::MAX);
        let command = bigint(claimed.command_id.0);
        let retry = bigint(retry_in.as_millis());
        self.query(
            "select spawn_release($1, $2, $3)",
            &[&command, &attempt, &retry],
        )?;
        Ok(())
    }

    /// Finishes or cancels a claimed command attempt atomically in one
    /// `spawn_finish` / `spawn_cancel` transaction with redacted failure text;
    /// stale attempts map to [`StoreError::LeaseLost`].
    fn finish(&self, claimed: &Claimed, outcome: &Outcome) -> Result<(), StoreError> {
        let attempt = i32::try_from(claimed.attempt).unwrap_or(i32::MAX);
        let command = bigint(claimed.command_id.0);
        let row = match outcome {
            Outcome::Succeeded => self.query_one(
                "select spawn_finish($1, $2, true, $3)",
                &[&command, &attempt, &None::<String>],
            )?,
            Outcome::Failed(reason) => {
                let error = Some(spawn_core::redact::redact(reason));
                self.query_one(
                    "select spawn_finish($1, $2, false, $3)",
                    &[&command, &attempt, &error],
                )?
            }
            Outcome::Cancelled(reason) => {
                let reason = spawn_core::redact::redact(reason);
                self.query_one(
                    "select spawn_cancel($1, $2, $3)",
                    &[&command, &attempt, &reason],
                )?
            }
        };
        let status: String = row.get(0);
        match status.as_str() {
            "done" | "already" => Ok(()),
            "stale" => Err(StoreError::LeaseLost {
                command: claimed.command_id,
                attempt: claimed.attempt,
            }),
            other => Err(StoreError::Backend(format!("finish returned {other}"))),
        }
    }
}

impl PostgresStore {
    /// Cancels an open (unleased or leased) command in one `spawn_cancel(...)`
    /// transaction without counting it as a `command_failed` failure; returns
    /// `true` iff this call transitioned the row to `cancelled`.
    pub fn cancel_open_command(&self, command_id: i64, reason: &str) -> Result<bool, StoreError> {
        let reason = spawn_core::redact::redact(reason);
        let row = self.query_one("select spawn_cancel($1, null, $2)", &[&command_id, &reason])?;
        let status: String = row.get(0);
        Ok(status == "done")
    }

    /// Returns open non-human `"continue"` input command IDs for `session_id`
    /// (`#108/#109` stale nudge auto-cancel when task state moves on).
    pub fn open_continue_commands(&self, session_id: &str) -> Result<Vec<i64>, StoreError> {
        let rows = self.query(
            "select id
               from spawn_commands
              where session_id = $1
                and state not in ('finished', 'failed', 'cancelled')
                and principal <> 'human'
                and action ->> 'type' = 'input'
                and lower(btrim(coalesce(action ->> 'text', ''))) = 'continue'
              order by id",
            &[&session_id],
        )?;
        Ok(rows.into_iter().map(|row| row.get(0)).collect())
    }
}
