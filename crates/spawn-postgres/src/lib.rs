//! PostgreSQL adapters for the event log and the leased command queue.
//!
//! Times travel as epoch milliseconds, so this crate needs no date library.
//! Every write goes through the SQL functions in `sql/schema.sql`; the
//! ordering guarantees, role gates, and schema-local advisory locks live there
//! and are shared by every writer.
//!
//! # Security & Role Model
//!
//! Connections either authenticate as the schema **owner** (for migrations,
//! dispatcher/integrator mutations, alerts, backups, and D6/provenance ledger
//! writes) or as one of four database-scoped least-privilege logins derived by
//! [`role_url_with_passfile`]:
//! - `spawn_supervisor`: decision/mission actions and supervised table reads.
//! - `spawn_reader`: read-only queries (`spawn_read_*` functions and relation `SELECT`).
//! - `spawn_human`: `SECURITY DEFINER` human-gateway entrypoints (`spawn_human_*`).
//! - `spawn_node_gateway`: verify-then-commit node gateway RPCs (`spawn_node_gw_*`).
//!
//! Read helpers run single SQL statements, each prepared once per session and
//! reused (a database across a network pays a round trip for every statement
//! parsed afresh), and map PostgreSQL errors into [`StoreError`]: privilege /
//! exclusion checks map
//! to [`StoreError::Rejected`], transient disconnects or shutdowns map to
//! [`StoreError::Unreachable`], corrupt domain values map to
//! [`StoreError::Corrupt`], and unexpected SQL errors map to
//! [`StoreError::Backend`].
//!
//! Layout: each module holds its SQL next to the code that binds its
//! parameters and maps its rows (`row` holds the shared column decoders).
//!
//! - `event_log`: the [`EventLog`] port.
//! - `command_queue`: the [`CommandQueue`] port.
//! - `alerts`: the loop's alert transitions and the alerts they fold into.
//! - `sessions`: per-session read side over the `agent_*` views.
//! - `gateway`: grant-filtered reads and submissions for restricted logins.
//! - `fleet`: the dashboard and dispatcher read model.
//! - `missions`: missions, tasks and residents, and the integrator's lock.
//! - `scorecard`: the facts `spawn scorecard` measures, read in one snapshot.
//! - `verifications`: objectives' verifications after their landings.
//! - `provenance`: universal file provenance, append-only, and its blast radius.
//! - `remote_jobs`: spawn-node v1's ledger, the nodes' leases of remote jobs.
//!
//! [`EventLog`]: spawn_core::port::EventLog
//! [`CommandQueue`]: spawn_core::port::CommandQueue

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::sync::{Arc, Mutex, MutexGuard};

use postgres::types::ToSql;
use postgres::{Client, NoTls, Row};
use spawn_core::port::StoreError;

/// SQL: whether the `agent_executions` row aliased `$x` died young: it
/// ended lost or with a non-zero exit within a minute of its start, before
/// it made any progress (no tool call completed and no turn ended after it
/// started). An engine that launches and dies at once is a failed revival,
/// whatever its command's outcome says; one that worked before a fault took
/// it is not, and is revived at once (objective 032's soak).
macro_rules! died_young {
    ($x:literal) => {
        concat!(
            "(",
            $x,
            ".ended_at_ms is not null and ",
            $x,
            ".duration_ms < 60000 and (",
            $x,
            ".cause = 'lost' or coalesce(",
            $x,
            ".exit_code, 0) <> 0) and not exists (select 1 from spawn_events p \
             where p.session_id = ",
            $x,
            ".session_id and p.execution_id = ",
            $x,
            ".execution_id and p.event_name in ('tool.completed', 'turn.stopped')))"
        )
    };
}

/// SQL: whether the `agent_executions` row aliased `$x` ended lost before
/// its engine became ready: the log has no Bridge `screen.observed` of it
/// in state `ready` (the ready wait of a start or resume records one keyed
/// `<execution>:screen:ready` before it types; the Bridge's follow records
/// others). A start whose ready wait failed is abandoned and ends so,
/// whatever its duration.
macro_rules! lost_before_ready {
    ($x:literal) => {
        concat!(
            "(coalesce(",
            $x,
            ".cause, '') = 'lost' and not exists (select 1 from spawn_events r where \
             r.session_id = ",
            $x,
            ".session_id and r.source = 'bridge' and r.source_event_id = ",
            $x,
            ".execution_id || ':screen:ready') and not exists (select 1 from spawn_events r \
             where r.session_id = ",
            $x,
            ".session_id and r.event_name = 'screen.observed' and r.source = 'bridge' and \
             r.execution_id = ",
            $x,
            ".execution_id and r.kind -> 'detail' ->> 'state' = 'ready'))"
        )
    };
}

/// Maximum number of retries if an in-flight transaction in `pg_snapshot_xip`
/// commits mid-statement before its `pg_locks` entry is inspected. On the final
/// attempt the watermark fails closed to `pg_snapshot_xmin(snap.s)`.
pub(crate) const WATERMARK_RACE_ATTEMPTS: usize = 5;

/// Fail-closed schema-scoped `xid8` commit watermark CTE (`snap`, `xip`, `wm`):
/// - Fast path (`xmin = xmax`, empty `xip`): returns `pg_snapshot_xmax(s)` with
///   `wm_raced = false` and zero `pg_locks` scans.
/// - Active path (`xmin < xmax`): maps each active top-level `x` in
///   `pg_snapshot_xip(s)` to its `pg_locks` `virtualtransaction` (using 32-bit
///   epoch wraparound-safe match on `transactionid`).
///   - If any `xip` transaction already exited (`vtx is null`), sets
///     `wm_raced = true` and fails closed to `pg_snapshot_xmin(s)` so callers
///     retry or stay safe on the final attempt.
///   - Otherwise holds back every `x` unless ALL three conditions hold:
///     1. `vtx` holds zero non-`AccessShareLock` relation locks in `snap.ns_oid`;
///     2. `vtx` holds zero `L0` (`1399957400`) advisory locks on `snap.ns_oid`;
///     3. `vtx` holds >= 1 granted positive outside proof: cross-DB non-shared
///        relation lock, same-DB committed user-schema relation lock (excluding
///        `pg_catalog`, `information_schema`, `pg_temp_*`, `pg_toast_temp_*`),
///        or same-DB other-schema exclusive `L0` migration lock.
///
/// Uncommitted relations (`c.oid is null`) and `pg_catalog` locks never count
/// as outside proof (fail-closed for `CREATE TEMP TABLE`, `CREATE TABLE` in
/// this schema, bare `pg_current_xact_id()`, and lockless transactions).
///
/// Single-schema writer invariant: Spawn writers never mix writes to another
/// user schema's committed table with `spawn_append` in the same transaction
/// (every SQL entrypoint pins `search_path = %I, pg_temp`, and production runs
/// a single schema).
macro_rules! commit_watermark_cte {
    () => {
        "snap as materialized (
                    select pg_current_snapshot() as s,
                           (select oid from pg_database where datname = current_database()) as db_oid,
                           (select relnamespace from pg_class where oid = 'spawn_events'::regclass) as ns_oid
                 ), locks as materialized (
                    select l.locktype, l.mode, l.granted, l.database, l.relation,
                           l.classid, l.objid, l.objsubid, l.transactionid, l.virtualtransaction
                      from snap, pg_locks l
                     where pg_snapshot_xmin(snap.s) < pg_snapshot_xmax(snap.s)
                       and (
                           (l.locktype = 'transactionid' and l.mode = 'ExclusiveLock' and l.granted)
                           or (l.locktype = 'relation' and l.mode <> 'AccessShareLock')
                           or (l.locktype = 'advisory'
                               and l.database = snap.db_oid
                               and l.classid = 1399957400::oid
                               and l.objsubid = 2)
                       )
                 ), xip as materialized (
                    select x,
                           (select tl.virtualtransaction
                              from locks tl
                             where tl.locktype = 'transactionid'
                               and tl.transactionid = ((x::text::numeric % 4294967296)::bigint::text)::xid
                             limit 1) as vtx
                      from snap,
                           lateral pg_snapshot_xip(snap.s) as x
                     where pg_snapshot_xmin(snap.s) < pg_snapshot_xmax(snap.s)
                 ), wm as materialized (
                    select
                        case
                            when pg_snapshot_xmin(snap.s) = pg_snapshot_xmax(snap.s) then pg_snapshot_xmax(snap.s)
                            else coalesce(
                                (select min(xip.x)
                                   from xip, snap
                                  where xip.vtx is null
                                     or exists (
                                            select 1
                                              from locks rl
                                              join pg_class c on c.oid = rl.relation
                                             where rl.virtualtransaction = xip.vtx
                                               and rl.locktype = 'relation'
                                               and rl.database = snap.db_oid
                                               and c.relnamespace = snap.ns_oid
                                        )
                                     or exists (
                                            select 1
                                              from locks al
                                             where al.virtualtransaction = xip.vtx
                                               and al.locktype = 'advisory'
                                               and al.database = snap.db_oid
                                               and al.classid = 1399957400::oid
                                               and al.objsubid = 2
                                               and al.objid = snap.ns_oid
                                        )
                                     or not exists (
                                            select 1
                                              from locks rl
                                              left join pg_class c
                                                on rl.locktype = 'relation'
                                               and rl.database = snap.db_oid
                                               and c.oid = rl.relation
                                              left join pg_namespace n
                                                on n.oid = c.relnamespace
                                             where rl.virtualtransaction = xip.vtx
                                               and rl.granted
                                               and (
                                                   (
                                                       rl.locktype = 'relation'
                                                       and rl.database is not null
                                                       and rl.database <> 0::oid
                                                       and rl.database <> snap.db_oid
                                                   )
                                                   or (
                                                       rl.locktype = 'relation'
                                                       and rl.database = snap.db_oid
                                                       and c.oid is not null
                                                       and c.relnamespace <> snap.ns_oid
                                                       and n.nspname not in ('pg_catalog', 'information_schema')
                                                       and left(n.nspname, 8) <> 'pg_temp_'
                                                       and left(n.nspname, 14) <> 'pg_toast_temp_'
                                                   )
                                                   or (
                                                       rl.locktype = 'advisory'
                                                       and rl.database = snap.db_oid
                                                       and rl.classid = 1399957400::oid
                                                       and rl.objsubid = 2
                                                       and rl.objid <> snap.ns_oid
                                                       and rl.mode = 'ExclusiveLock'
                                                   )
                                               )
                                        )),
                                pg_snapshot_xmax(snap.s)
                            )
                        end as safe_xid,
                        (pg_snapshot_xmin(snap.s) < pg_snapshot_xmax(snap.s)
                         and exists (select 1 from xip where vtx is null)) as wm_raced
                      from snap
                 )"
    };
}

mod acks;
mod activity;
mod agent_queue;
mod alerts;
mod command_queue;
mod commit_map;
pub mod control_mask;
mod coord;
mod coord_assign;
mod coord_drift;
mod coord_read;
mod coord_view;
mod cost;
pub mod d6_refs;
mod device_tokens;
mod event_log;
mod experience;
mod features;
mod fleet;
mod follow_ups;
mod gateway;
pub mod gc;
mod grading;
mod host;
mod loop_fence;
mod missions;
mod nodes;
mod passfile;
pub mod provenance;
mod recovery;
mod remote_jobs;
mod replay_cache;
mod row;
mod scorecard;
mod sessions;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod verifications;
mod wake;

pub use acks::{AckRecord, ReportAnswer};
pub use agent_queue::{AgentQueueEnqueueParams, AgentQueueError, AgentQueueKeyMatch};
pub use control_mask::stored_text as control_stored_text;
pub use coord::credential_free;
pub use coord_assign::{Assignment, Contracted};
pub use coord_drift::{DriftTarget, PendingDrift};
pub use coord_read::{BundleSource, BundleTotals, ContextRecord, HeldContract, TaskMerge};
pub use cost::{
    ArchiveCounted, ArchiveFile, ArchiveState, ArchivedMessage, SessionCounted, SessionFile,
    SessionMessage,
};
pub use d6_refs::{
    DbIdentity, RefKind, RefLogRow, RefRow, SnapshotRecordRow, SnapshotRow, SnapshotState,
};
pub use device_tokens::{
    CreateDeviceTokenParams, DeviceTokenError, DeviceTokenRecord, DeviceTokenRole,
    MAX_DEVICE_LABEL_CHARS, MAX_DEVICE_UA_CHARS, sanitize_user_agent, validate_device_id,
    validate_device_label, validate_token_hash,
};
pub use follow_ups::FollowUpRow;
pub use gateway::{
    HumanInput, HumanKey, HumanMaster, HumanResume, HumanTask, HumanWrite, MAX_MASTER_KEY_BYTES,
    MasterMessageMode, MoveRefusal,
};
pub use gc::{ActiveRemoteJobRefs, GcNodeSweep, GcPolicy, GcSweepOutcome};
pub use grading::RoutedTask;
pub use host::{
    DatabaseIdentity, HostLocality, LibpqDefaults, RemoteHost, database_identity_with_defaults,
    test_database_size_with_passfile, test_schemas_with_passfile,
};
pub use loop_fence::{Lead, LoopFence, LoopScope};
pub use missions::{ActivityEvent, ControlRecordStream, LandingHold, PushRequest};
pub use nodes::StoreConnector;
pub use passfile::resolve_passfile_path;
pub use provenance::{
    ProvAttributionSource, ProvBlastRadiusNode, ProvBoundary, ProvChangeInput, ProvChangeKind,
    ProvChangeRecord, ProvDirection, ProvEdgeInput, ProvEdgeKind, ProvEdgeRecord, ProvEntryClass,
    ProvEntryInput, ProvEntryRecord, ProvLink,
};
pub use remote_jobs::{
    Committed, DEFAULT_NODE_GRACE_MS, DEFAULT_NODE_LEASE_TTL_MS, DEFAULT_NODE_LOST_MS,
    DeliveryFence, FaultNext, FaultOutcome, FaultStrike, HeldReturn, MAX_NODE_FAILOVER_MS,
    MIN_NODE_GRACE_MS, MIN_NODE_LEASE_TTL_MS, MIN_NODE_LOST_MS, NodeAction, NodeDisk, NodeDiskRole,
    NodeEnroll, NodeFailoverPolicy, NodeRelease, NodeReturn, NodeStatus, NodeUpgrade,
    NodeUpgradeReason, NodeUpgradeState, NodeV1, Publication, RemoteAgentCompleted,
    RemoteCheckpointRow, RemoteJob, RemoteJobKind, RemoteJobProgress, RemoteJobResult,
    RemoteJobSpec, RemoteJobState, Reservation, ResultPreflight, ReturnState, ReturnWriter,
    SweepOutcome,
};
pub use replay_cache::{NoReplayCache, ReplayCache, ReplayPath};
pub use row::RETIRED_EVENTS;
pub use sessions::{
    ExecutionRow, Freshness, LivenessFacts, LogEntry, OpenTool, SessionLatest, SessionState,
    TimelineEntry,
};
pub use wake::{COST_CHANNEL, CommittedWatermark, HEAR_BATCH_MAX, Hear, Listener, WatermarkStatus};

/// Schema installed by [`PostgresStore::migrate`].
const SCHEMA: &str = include_str!("../sql/schema.sql");

fn is_transient_driver_error(error: &postgres::Error) -> bool {
    if error.is_closed() {
        return true;
    }
    let text = error.to_string();
    if text == "timeout waiting for server" {
        return true;
    }
    std::error::Error::source(error)
        .is_some_and(<dyn std::error::Error + 'static>::is::<std::io::Error>)
        && (text == "error connecting to server" || text == "error communicating with the server")
}

fn non_db_driver_message(error: &postgres::Error) -> String {
    if error.to_string() == "invalid connection string" {
        return "invalid database URL configuration".to_string();
    }
    match std::error::Error::source(error) {
        Some(source) => format!("{error}: {source}"),
        None => error.to_string(),
    }
}

pub(crate) fn passfile_store_error(error: &passfile::PassfileConfigError) -> StoreError {
    match error {
        passfile::PassfileConfigError::InvalidUrl(_) => {
            StoreError::Backend("invalid database URL configuration".to_string())
        }
        passfile::PassfileConfigError::PassfileRead { .. } => {
            StoreError::Backend(error.to_string())
        }
    }
}

/// Conversion of a driver error.
fn backend(error: &postgres::Error) -> StoreError {
    if let Some(db) = error.as_db_error() {
        // A loop's write under an epoch a newer leader moved past
        // (`spawn_loop_fence_check`, [`loop_fence`]): refused, typed.
        if db.code().code() == loop_fence::FENCED_SQLSTATE {
            return StoreError::Fenced(db.message().to_string());
        }
        return match db.code() {
            // Not allowed, or a second active execution of one session. The
            // SQLSTATE is embedded in the message so callers that must
            // distinguish a privilege rejection (42501, a file that must be
            // retained for a later pass, issue #442) from other verdicts can
            // classify the same `StoreError::Rejected` variant.
            &postgres::error::SqlState::INSUFFICIENT_PRIVILEGE
            | &postgres::error::SqlState::EXCLUSION_VIOLATION => {
                StoreError::Rejected(format!("{} ({})", db.message(), db.code().code()))
            }
            // The server is going away, or coming back (a restart: an
            // administrator's shutdown, a crash's, a server that cannot
            // serve connections yet). The work is not at fault; the loop
            // waits for the database instead of ending (crate::port's
            // `is_unreachable`, objective 032).
            &postgres::error::SqlState::ADMIN_SHUTDOWN
            | &postgres::error::SqlState::CRASH_SHUTDOWN
            | &postgres::error::SqlState::CANNOT_CONNECT_NOW => {
                StoreError::Unreachable(db.message().to_string())
            }
            _ => StoreError::Backend(format!(
                "{} ({}) {}",
                db.message(),
                db.code().code(),
                db.detail().unwrap_or("")
            )),
        };
    }
    // Transient network disconnects / I/O errors map to `Unreachable`, while
    // configuration, authentication, TLS, or codec errors fail closed as `Backend`.
    if is_transient_driver_error(error) {
        StoreError::Unreachable(error.to_string())
    } else {
        StoreError::Backend(non_db_driver_message(error))
    }
}

/// Best-effort scrubbed UTF-8 secret wrapper whose [`Debug`] representation
/// redacts its contents and whose backing buffer is overwritten on [`Drop`].
///
/// Reallocations prior to wrapping, derived `Clone`s, or copies retained by the
/// database driver are not cleared by dropping a single instance.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub(crate) struct SecretString(String);

impl SecretString {
    pub(crate) fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub(crate) fn expose_secret(&self) -> &str {
        &self.0
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        // Best-effort overwrite of the owned buffer without introducing extra
        // zeroization dependencies; driver-side or earlier copies are unaffected.
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        let capacity = bytes.capacity();
        bytes.resize(capacity, 0);
        bytes.fill(0);
        std::hint::black_box(bytes.as_slice());
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        bytes.clear();
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

/// Maximum byte length of an un-truncated PostgreSQL identifier (`NAMEDATALEN - 1`).
pub const MAX_SCHEMA_NAME_BYTES: usize = 63;

/// Validated unquoted PostgreSQL schema identifier (`[A-Za-z_][A-Za-z0-9_]*`, at most 63 bytes).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ValidatedSchemaName(String);

impl ValidatedSchemaName {
    /// Validate and construct a plain schema identifier.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Rejected`] when `name` is empty, exceeds
    /// [`MAX_SCHEMA_NAME_BYTES`], begins with a digit, or contains characters
    /// outside ASCII `[A-Za-z0-9_]`.
    pub fn parse(name: &str) -> Result<Self, StoreError> {
        if name.len() > MAX_SCHEMA_NAME_BYTES {
            return Err(StoreError::Rejected(format!(
                "schema name {name} exceeds {MAX_SCHEMA_NAME_BYTES} bytes"
            )));
        }
        let mut bytes = name.bytes();
        let valid = bytes
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !valid {
            return Err(StoreError::Rejected(format!(
                "schema name {name} is not a plain identifier"
            )));
        }
        Ok(Self(name.to_string()))
    }

    /// Borrow the validated schema identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Return the double-quoted PostgreSQL identifier form preserving exact case and keywords.
    #[must_use]
    pub fn quote_ident(&self) -> String {
        quote_pg_ident(&self.0)
    }
}

fn quote_pg_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

impl std::fmt::Display for ValidatedSchemaName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Closed schema target for a [`PostgresStore`] or [`StoreConnector`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SchemaScope {
    /// Default connection `search_path`.
    #[default]
    Default,
    /// Explicitly validated isolated schema (typically a per-test schema).
    Isolated(ValidatedSchemaName),
}

impl SchemaScope {
    /// Construct an isolated [`SchemaScope`] from a raw schema identifier.
    pub fn isolated(schema: &str) -> Result<Self, StoreError> {
        ValidatedSchemaName::parse(schema).map(Self::Isolated)
    }

    /// The isolated schema name, or `None` for [`Self::Default`].
    #[must_use]
    pub const fn schema_name(&self) -> Option<&ValidatedSchemaName> {
        match self {
            Self::Default => None,
            Self::Isolated(name) => Some(name),
        }
    }

    pub(crate) fn set_search_path_sql(&self) -> Option<String> {
        self.schema_name()
            .map(|schema| format!("set search_path to {}", schema.quote_ident()))
    }
}

/// Explicit connection options injected by entry boundaries into [`PostgresStore`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectOptions {
    /// Optional explicit passfile path (`PGPASSFILE` / `$HOME/.pgpass`) resolved outside core.
    pub passfile: Option<std::path::PathBuf>,
    /// Optional per-session `statement_timeout` (with 5 s connect timeout).
    pub statement_timeout: Option<std::time::Duration>,
}

/// PostgreSQL store.
pub struct PostgresStore {
    client: Arc<Mutex<Client>>,
    /// Bridge workers owned on this session, with the shard each serves.
    /// PostgreSQL advisory locks are re-entrant on one session, so this map
    /// still refuses a second Bridge; [`Self::reconnect`] takes their locks
    /// again on a new session. Read and changed only under the session lock
    /// (`client`), with the locks it names taken or let go in the same
    /// stretch.
    workers: Arc<Mutex<std::collections::HashMap<String, spawn_core::port::BridgeShard>>>,
    /// The password in the URL this store connected with: the owner's, when
    /// it migrates, and the key the logins' passwords are derived from.
    password: SecretString,
    /// The URL this store connected with, for the server-wide migration
    /// lock ([`PostgresStore::migrate`]).
    url: SecretString,
    /// The options this store connected with (its passfile, its statement
    /// timeout): a session it opens again ([`Self::reconnect`]) has them too,
    /// and its own connections (LISTEN) take its passfile. Boxed: serve's
    /// connection pool holds stores by value in its slots.
    options: Box<ConnectOptions>,
    /// The statements this session has prepared ([`Statements`]).
    statements: Mutex<Statements>,
    /// The schema a test store moved into ([`Self::connect_in_schema_with_options`]),
    /// for a connection of its own made elsewhere (nodes.rs `StoreConnector`).
    schema: SchemaScope,
    /// The fence string (`<scope>@<epoch>`) this store's session carries,
    /// remembered so [`Self::reconnect`] puts it back on the fresh session:
    /// a reconnect must never silently drop the write guard a leading term
    /// relies on. Set by [`crate::loop_fence::PostgresStore::loop_lead`] and
    /// [`crate::loop_fence::PostgresStore::fenced`]. The mutex is boxed so
    /// the inline size of `PostgresStore` stays small: serve's IPC pool
    /// embeds stores by value in `PoolSlot`, which is a variant field of
    /// `serve::OpenMode`/`ReaderContext` (clippy `large_enum_variant`).
    fence: Box<Mutex<Option<String>>>,
}

impl std::fmt::Debug for PostgresStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PostgresStore")
            .field("url", &self.url)
            .field("password", &self.password)
            .field("options", &self.options)
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

/// The restricted logins, by their base name; each database has its own
/// role for each (`spawn_login_role`). `spawn_supervisor` and `spawn_reader`
/// act as the principals of their names, `spawn_human` (which may only call
/// `spawn_human_input`) as `human`, and `spawn_node_gateway` (spawn-node
/// v1's gateway, which may only call the four `spawn_node_gw_*` functions)
/// as nobody. Their passwords derive from the owner's ([`role_url_with_passfile`]) and are
/// set on every migration.
const LOGINS: [&str; 4] = [
    "spawn_supervisor",
    "spawn_reader",
    "spawn_human",
    remote_jobs::GATEWAY_LOGIN,
];

impl PostgresStore {
    /// Connect to the database in `url` using explicit boundary [`ConnectOptions`].
    pub fn connect_with_options(url: &str, options: &ConnectOptions) -> Result<Self, StoreError> {
        let config = session_config(url, options)?;
        let password = config
            .get_password()
            .map(|bytes| SecretString::new(String::from_utf8_lossy(bytes)))
            .unwrap_or_default();
        let client = config.connect(NoTls).map_err(|error| backend(&error))?;
        Ok(Self {
            client: Arc::new(Mutex::new(client)),
            workers: Arc::new(Mutex::new(std::collections::HashMap::new())),
            password,
            url: SecretString::new(url),
            options: Box::new(options.clone()),
            statements: Mutex::new(Statements::default()),
            schema: SchemaScope::Default,
            fence: Box::new(Mutex::new(None)),
        })
    }

    /// Whether this store operates on the default `search_path` or a validated isolated schema.
    #[must_use]
    pub const fn schema_scope(&self) -> &SchemaScope {
        &self.schema
    }

    /// Connect and move this session into `schema`, creating it when absent,
    /// using explicit [`ConnectOptions`].
    ///
    /// Tests use one schema per case, so a shared database cannot leak
    /// commands or events between them. The session carries the schema's
    /// name as its `application_name`, and a schema it makes carries
    /// `{"made_at_ms": <ms>}` as its comment ([`made_schema_sql`]), so a
    /// reader tells a schema a live test holds, and how old one is
    /// (objective 094).
    pub fn connect_in_schema_with_options(
        url: &str,
        schema: &str,
        options: &ConnectOptions,
    ) -> Result<Self, StoreError> {
        let validated = ValidatedSchemaName::parse(schema)?;
        let mut store = Self::connect_with_options(url, options)?;
        enter_schema(&mut store.lock(), &validated)?;
        store.schema = SchemaScope::Isolated(validated);
        store.migrate()?;
        Ok(store)
    }

    fn lock(&self) -> MutexGuard<'_, Client> {
        self.client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Open a new session in place of this store's, after the database could
    /// not be reached: everyone holding this store goes on with it, and
    /// nothing they built from what it read is read again.
    ///
    /// The new session is opened first ([`Self::open_session`]), so a
    /// database still out of reach leaves the old one as it was, and the
    /// store's users go on with the old one meanwhile. Then it is put in
    /// place under the session lock ([`Self::put_session`]): the old session
    /// lets each Bridge worker the store owns go, as the owner's guard does
    /// when dropped, and is closed, so a session still alive (the pass
    /// failed on another connection) frees its locks before the new one asks
    /// for them, and one already gone refuses at once. What it held is taken
    /// again on the new one: its schema, and each of those workers, as
    /// [`CommandQueue::recover_worker_for_shard`] takes it (the lock, the
    /// shard's registration, the worker's live leases claimable at once).
    /// A worker whose lock another session holds meanwhile is refused, as a
    /// second owner's recover is: the caller must not use the worker's queue
    /// until a later reconnect takes it. The statements the old session
    /// prepared went with it. An error names the step that failed.
    ///
    /// [`CommandQueue::recover_worker_for_shard`]: spawn_core::port::CommandQueue::recover_worker_for_shard
    pub fn reconnect(&self) -> Result<(), StoreError> {
        self.put_session(self.open_session()?)
    }

    /// A new session for this store, from its URL and options; the store's
    /// own session stays in use meanwhile.
    fn open_session(&self) -> Result<Client, StoreError> {
        session_config(self.url.expose_secret(), &self.options)
            .and_then(|config| config.connect(NoTls).map_err(|error| backend(&error)))
            .map_err(|error| error.during("reconnect: connect"))
    }

    /// Put `fresh` in place of the store's session, all under the session
    /// lock: the replacement is fully prepared — its schema entered and the
    /// store's term fence re-applied — BEFORE the installed session is
    /// touched, so a setup failure drops `fresh` and leaves the current
    /// (known-good, fenced) session in the mutex; an unfenced or
    /// wrong-schema session is never installed. Only after that do the
    /// Bridge workers it owns get let go on the old session, the swap
    /// happen, the old session close and the statement cache clear, and the
    /// workers be taken on the new one in one stretch that no ownership
    /// guard's drop and no other reconnect can enter, so a worker whose
    /// guard is gone is never taken again, and no session takes a worker
    /// twice.
    fn put_session(&self, mut fresh: Client) -> Result<(), StoreError> {
        let mut client = self.lock();
        // Remember the term fence before any swap: the replacement must carry
        // the same `<scope>@<epoch>` or its trigger guard would be gone.
        let fence = self
            .fence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // Prepare `fresh` on its own connection first. Nothing here touches
        // `*client`, so an error returns with the old session still installed
        // and usable; `fresh` drops with its broken/half-configured session.
        if let Some(schema) = self.schema.schema_name() {
            enter_schema(&mut fresh, schema)
                .map_err(|error| error.during("reconnect: enter the schema"))?;
        }
        if let Some(fence) = &fence {
            fresh
                .execute(
                    "select set_config($1, $2, false)",
                    &[&loop_fence::FENCE_SETTING, fence],
                )
                .map_err(|error| backend(&error).during("reconnect: re-apply loop fence"))?;
        }
        let workers = self
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for worker in workers.keys() {
            // Said, and the session closed all the same: closing it lets
            // its locks go.
            if let Err(error) = command_queue::let_worker_go(&mut client, worker) {
                eprintln!("spawn: {}", error.during("reconnect"));
            }
        }
        drop(std::mem::replace(&mut *client, fresh));
        // The prepared-statement cache belongs to the old connection, which
        // just closed; the new session prepares its own on first use.
        self.statements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .clear();
        for (worker, shard) in workers {
            let taken = self
                .take_worker(&mut client, &worker, shard)
                .map_err(|error| error.during("reconnect"))?;
            if let command_queue::Taken::ElsewhereHeld = taken {
                return Err(command_queue::still_owned(&worker).during("reconnect"));
            }
        }
        Ok(())
    }

    /// A store over a connection of its own, in this store's schema and as
    /// its owner: `SELECT`s go through the caller (no migration, no lock on
    /// the shared connection). The integrator uses one for an owner's
    /// landing, so the landing hold it takes is its own session's and is
    /// never granted again on the shared connection a judging records
    /// through; the landing's records still go through the shared store.
    pub fn new_connection(&self) -> Result<PostgresStore, StoreError> {
        let (target_schema, resolved_scope) = match &self.schema {
            SchemaScope::Isolated(schema) => {
                (schema.clone(), SchemaScope::Isolated(schema.clone()))
            }
            SchemaScope::Default => {
                // The schema this store's session is in (e.g. a connection whose URL
                // set search_path without calling connect_in_schema_with_options).
                let current: Option<String> = self
                    .lock()
                    .query_one("select current_schema()", &[])
                    .map_err(|error| backend(&error))?
                    .get(0);
                let current = current
                    .ok_or_else(|| StoreError::Backend("current_schema is empty".to_string()))?;
                let validated = ValidatedSchemaName::parse(&current)?;
                let scope = if validated.as_str() == "public" {
                    SchemaScope::Default
                } else {
                    SchemaScope::Isolated(validated.clone())
                };
                (validated, scope)
            }
        };
        let mut store = PostgresStore::connect_with_options(
            self.url.expose_secret(),
            &ConnectOptions {
                passfile: self.options.passfile.clone(),
                statement_timeout: None,
            },
        )?;
        {
            let mut client = store.lock();
            client
                .batch_execute(&format!(
                    "set search_path to {}",
                    target_schema.quote_ident()
                ))
                .map_err(|error| backend(&error))?;
        }
        store.schema = resolved_scope;
        // A leading loop's session carries its term's fence
        // ([`PostgresStore::fenced`]): so does a connection made from it, and
        // the new store remembers the string for its own reconnects.
        match self.carried_fence()? {
            Some(fence) => {
                let store = store.carrying(&fence)?;
                *store
                    .fence
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fence);
                Ok(store)
            }
            None => Ok(store),
        }
    }

    /// Install or refresh the schema, and set the logins' passwords.
    /// Idempotent: every process of one install derives the same ones.
    pub fn migrate(&self) -> Result<(), StoreError> {
        self.migrate_in("postgres")
    }

    /// [`Self::migrate`] with `maintenance_db` as the server's maintenance
    /// database (a test names the target database itself).
    ///
    /// Roles and grants are cluster-wide, so migrations of two databases
    /// (or schemas) on one server race on them ("tuple concurrently
    /// updated"). Advisory locks belong to one database, so migrations take
    /// theirs in the server's maintenance database, which every database on
    /// the server shares: one migration at a time per server. Invalid
    /// URL/passfile config or fatal SQL errors fail closed at once;
    /// transient maintenance-DB unavailability retries boundedly, and a
    /// maintenance database out of reach goes on without the server's lock.
    ///
    /// Every migration, with the server's lock or without it, then takes
    /// the target database's own ([`DatabaseMigrationLock`]): a migration
    /// that fell back and one that did not still go one at a time in a
    /// database. Both are held over the schema's transaction and the
    /// indexes built concurrently after it (nodes.rs): no other migration
    /// alters `spawn_events` while one is built. Lock order: the server's,
    /// the database's, then the schema's and the index builds'. Every wait
    /// is tried between statements ([`try_lock_until`]), never in one: a
    /// waiting statement holds a snapshot, which a concurrent index build
    /// waits for.
    pub(crate) fn migrate_in(&self, maintenance_db: &str) -> Result<(), StoreError> {
        let server = server_migration_lock_in(
            self.url.expose_secret(),
            maintenance_db,
            self.options.passfile.as_deref(),
        )?;
        let mut database = DatabaseMigrationLock::take(self)?;
        // The migration's own session enters the store's schema, under both
        // locks; a store over the default scope keeps its URL's path.
        let entered = match &self.schema {
            SchemaScope::Isolated(schema) => enter_schema(database.client_mut(), schema),
            SchemaScope::Default => Ok(()),
        };
        let migrated = entered
            .and_then(|()| self.migrate_schema(database.client_mut()))
            .and_then(|()| Self::node_index(database.client_mut()))
            .and_then(|()| Self::remote_execution_index(database.client_mut()));
        let released = database.release();
        if let ServerMigrationLock::Held(client) = server {
            let _ = client.close();
        }
        migrated.and(released)
    }

    /// The schema's transaction ([`Self::migrate_once`]) on `client`, again
    /// after a lost catalog race, boundedly.
    fn migrate_schema(&self, client: &mut Client) -> Result<(), StoreError> {
        let mut attempt: u32 = 0;
        loop {
            match self.migrate_once(client) {
                Err(error) if attempt < MIGRATE_ATTEMPTS && concurrent_catalog_update(&error) => {
                    attempt += 1;
                    std::thread::sleep(retry_pause(attempt));
                }
                result => return result.map_err(|error| backend(&error)),
            }
        }
    }

    /// One migration, in one transaction: the schema takes the append lock
    /// first, so the migrations of one database (which share its logins)
    /// set the logins one at a time. Dropped on failure, it rolls back.
    fn migrate_once(&self, client: &mut Client) -> Result<(), postgres::Error> {
        let mut transaction = client.transaction()?;
        transaction.batch_execute(SCHEMA)?;
        // No owner password (peer or trust login, PGPASSWORD): a password
        // derived from "" would be a constant anyone can compute, and a
        // password an earlier migration set (or a fixed one from an older
        // install) would outlive the owner's choice to have none. Such a
        // migration turns the logins off (spawn_logins_off warns).
        if self.password.is_empty() {
            transaction.batch_execute("select spawn_logins_off()")?;
            remote_jobs::gateway_login_off(&mut transaction)?;
        } else {
            for base in LOGINS {
                // The schema above made the login and its salt, in this
                // transaction: it is there.
                let Some((role, salt)) = login_row(&mut transaction, base)? else {
                    continue;
                };
                // The server gets a SCRAM verifier computed here, never the
                // password: `alter role` takes no bind parameter, so its text
                // reaches pg_stat_activity and, on an error, the server log.
                // The verifier is base64, `$` and `:`, and the role
                // [a-z0-9_]: nothing needs quoting.
                let password = role_password(self.password.expose_secret(), &salt, &role);
                let verifier =
                    postgres_protocol::password::scram_sha_256(password.expose_secret().as_bytes());
                transaction.batch_execute(&format!(
                    "alter role \"{role}\" with login password '{verifier}'"
                ))?;
            }
        }
        remote_jobs::gateway_login_timeouts(&mut transaction)?;
        transaction.commit()
    }
}

/// Key of the server-wide migration lock (an arbitrary constant). A
/// one-key lock: apart from every two-key lock of the schema, the
/// schema's own `(1399957400, <schema>)` included.
const MIGRATION_LOCK_KEY: i64 = 1_399_957_400;

/// Key of the target database's own migration lock
/// ([`DatabaseMigrationLock`]), apart from [`MIGRATION_LOCK_KEY`]: a
/// database that is also the maintenance one holds both without waiting
/// on itself.
const DATABASE_MIGRATION_LOCK_KEY: i64 = 1_399_957_406;

/// How long a migration tries for a migration lock before it gives up:
/// every migration of the server queues on it (a test suite's hundreds).
const MIGRATION_LOCK_WAIT: std::time::Duration = std::time::Duration::from_mins(10);

/// The pauses between tries of a session lock ([`try_lock_until`]): from
/// the first, doubled up to the last.
const LOCK_PAUSES: (std::time::Duration, std::time::Duration) = (
    std::time::Duration::from_millis(25),
    std::time::Duration::from_millis(200),
);

/// `try_once` (a `pg_try_advisory_lock`) until it answers `true`, for at
/// most `wait`: whether it did. Between tries no statement runs, so the
/// session waiting holds no snapshot: a statement waiting for a lock holds
/// one, which a concurrent index build by the lock's holder would wait for.
pub(crate) fn try_lock_until<E>(
    wait: std::time::Duration,
    mut try_once: impl FnMut() -> Result<bool, E>,
) -> Result<bool, E> {
    let started = std::time::Instant::now();
    let mut pause = LOCK_PAUSES.0;
    loop {
        if try_once()? {
            return Ok(true);
        }
        if started.elapsed() >= wait {
            return Ok(false);
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(LOCK_PAUSES.1);
    }
}

/// The target database's own migration lock
/// ([`DATABASE_MIGRATION_LOCK_KEY`]), taken by every migration after the
/// server's (when it had it): migrations of one database go one at a time,
/// those whose maintenance database was out of reach included. Held by a
/// session of its own, opened from the store's URL and options (its
/// search path and name kept), on which the migration runs
/// ([`Self::client_mut`]); never the store's shared session, which a
/// reconnect may replace. The session is closed however the migration
/// ends ([`Self::release`], or when dropped: an early error, a panic's
/// unwinding), and with it go every session lock it held, the index
/// builds' included, even when the unlock itself failed.
struct DatabaseMigrationLock {
    client: Option<Client>,
}

impl DatabaseMigrationLock {
    fn take(store: &PostgresStore) -> Result<Self, StoreError> {
        let mut client = session_config(store.url.expose_secret(), &store.options)?
            .connect(NoTls)
            .map_err(|error| backend(&error))?;
        let had = try_lock_until(MIGRATION_LOCK_WAIT, || {
            client
                .query_one(
                    "select pg_try_advisory_lock($1)",
                    &[&DATABASE_MIGRATION_LOCK_KEY],
                )
                .map(|row| row.get::<_, bool>(0))
        });
        match had {
            Ok(true) => Ok(Self {
                client: Some(client),
            }),
            Ok(false) => {
                let _ = client.close();
                Err(StoreError::Backend(
                    "timed out waiting for the database's migration lock".to_string(),
                ))
            }
            Err(error) => {
                let _ = client.close();
                Err(backend(&error))
            }
        }
    }

    /// The migration's session, live until [`Self::release`].
    fn client_mut(&mut self) -> &mut Client {
        self.client
            .as_mut()
            .expect("migration client live until release")
    }

    /// Unlock, checked (a lock lost mid-migration is an error), then close
    /// the session whatever the unlock came to.
    fn release(mut self) -> Result<(), StoreError> {
        let Some(mut client) = self.client.take() else {
            return Ok(());
        };
        let released = client
            .query_one(
                "select pg_advisory_unlock($1)",
                &[&DATABASE_MIGRATION_LOCK_KEY],
            )
            .map_err(|error| backend(&error))
            .and_then(|row| {
                if row.get::<_, bool>(0) {
                    Ok(())
                } else {
                    Err(StoreError::Backend(
                        "the database's migration lock was not held at its release".to_string(),
                    ))
                }
            });
        let _ = client.close();
        released
    }
}

impl Drop for DatabaseMigrationLock {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = client.close();
        }
    }
}

/// Maximum bounded attempts to acquire the server-wide migration lock when the
/// maintenance database (`postgres`) is transiently unreachable or saturated.
const SERVER_LOCK_ATTEMPTS: u32 = 5;

/// Why the server-wide migration lock was explicitly yielded to the caller's
/// bounded catalog-race retry loop rather than held across migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MigrationLockFallback {
    MaintenanceDbInaccessible,
    TransientlyUnreachable,
}

/// Explicit outcome of acquiring the cluster-wide migration advisory lock in
/// the maintenance `postgres` database.
#[derive(Debug, PartialEq, Eq)]
enum ServerMigrationLock<C = Client> {
    Held(C),
    Fallback(MigrationLockFallback),
}

/// Classification of one maintenance-DB connect or `pg_try_advisory_lock` failure.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LockAttemptFailure {
    Transient,
    MaintenanceDbInaccessible,
    Fatal(String),
}

fn classify_maintenance_connect_error(error: &postgres::Error) -> LockAttemptFailure {
    use postgres::error::SqlState;
    let Some(db) = error.as_db_error() else {
        return if is_transient_driver_error(error) {
            LockAttemptFailure::Transient
        } else {
            LockAttemptFailure::Fatal(non_db_driver_message(error))
        };
    };
    match db.code() {
        &SqlState::INSUFFICIENT_PRIVILEGE
        | &SqlState::INVALID_CATALOG_NAME
        | &SqlState::INVALID_AUTHORIZATION_SPECIFICATION
        | &SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE => {
            LockAttemptFailure::MaintenanceDbInaccessible
        }
        &SqlState::TOO_MANY_CONNECTIONS
        | &SqlState::ADMIN_SHUTDOWN
        | &SqlState::CRASH_SHUTDOWN
        | &SqlState::CANNOT_CONNECT_NOW => LockAttemptFailure::Transient,
        _ => LockAttemptFailure::Fatal(format!("{} ({})", db.message(), db.code().code())),
    }
}

fn classify_lock_query_error(error: &postgres::Error) -> LockAttemptFailure {
    use postgres::error::SqlState;
    let Some(db) = error.as_db_error() else {
        return if is_transient_driver_error(error) {
            LockAttemptFailure::Transient
        } else {
            LockAttemptFailure::Fatal(non_db_driver_message(error))
        };
    };
    match db.code() {
        &SqlState::ADMIN_SHUTDOWN | &SqlState::CRASH_SHUTDOWN | &SqlState::CANNOT_CONNECT_NOW => {
            LockAttemptFailure::Transient
        }
        _ => LockAttemptFailure::Fatal(format!("{} ({})", db.message(), db.code().code())),
    }
}

/// Acquire the cluster-wide migration advisory lock fail-closed on invalid URL
/// configuration or fatal SQL errors, and retry boundedly on transient
/// maintenance-DB unavailability.
#[cfg(test)]
fn acquire_server_migration_lock_with<C, F, P>(
    url: &str,
    passfile: Option<&std::path::Path>,
    max_attempts: u32,
    attempt_fn: F,
    pause_fn: P,
) -> Result<ServerMigrationLock<C>, StoreError>
where
    F: FnMut(&postgres::Config) -> Result<C, LockAttemptFailure>,
    P: FnMut(u32),
{
    acquire_server_migration_lock_for_db_with(
        url,
        "postgres",
        passfile,
        max_attempts,
        attempt_fn,
        pause_fn,
    )
}

fn acquire_server_migration_lock_for_db_with<C, F, P>(
    url: &str,
    maintenance_db: &str,
    passfile: Option<&std::path::Path>,
    max_attempts: u32,
    mut attempt_fn: F,
    mut pause_fn: P,
) -> Result<ServerMigrationLock<C>, StoreError>
where
    F: FnMut(&postgres::Config) -> Result<C, LockAttemptFailure>,
    P: FnMut(u32),
{
    let config = maintenance_config_for_db(url, maintenance_db, passfile)?;
    let attempts = max_attempts.max(1);
    for attempt in 1..=attempts {
        match attempt_fn(&config) {
            Ok(client) => return Ok(ServerMigrationLock::Held(client)),
            Err(LockAttemptFailure::MaintenanceDbInaccessible) => {
                return Ok(ServerMigrationLock::Fallback(
                    MigrationLockFallback::MaintenanceDbInaccessible,
                ));
            }
            Err(LockAttemptFailure::Fatal(message)) => {
                return Err(StoreError::Backend(format!(
                    "server migration lock failed: {message}"
                )));
            }
            Err(LockAttemptFailure::Transient) => {
                if attempt < attempts {
                    pause_fn(attempt);
                }
            }
        }
    }
    Ok(ServerMigrationLock::Fallback(
        MigrationLockFallback::TransientlyUnreachable,
    ))
}

/// The migration lock, held in the server's maintenance database
/// `maintenance_db` until the returned connection drops, tried between
/// statements ([`try_lock_until`]); failing closed on invalid
/// configuration, fatal SQL errors, or no lock within
/// [`MIGRATION_LOCK_WAIT`].
fn server_migration_lock_in(
    url: &str,
    maintenance_db: &str,
    passfile: Option<&std::path::Path>,
) -> Result<ServerMigrationLock<Client>, StoreError> {
    acquire_server_migration_lock_for_db_with(
        url,
        maintenance_db,
        passfile,
        SERVER_LOCK_ATTEMPTS,
        |config| {
            let mut client = config
                .connect(NoTls)
                .map_err(|error| classify_maintenance_connect_error(&error))?;
            let had = try_lock_until(MIGRATION_LOCK_WAIT, || {
                client
                    .query_one("select pg_try_advisory_lock($1)", &[&MIGRATION_LOCK_KEY])
                    .map(|row| row.get::<_, bool>(0))
            });
            // Not had: the session closed at once, with anything it held.
            match had {
                Ok(true) => Ok(client),
                Ok(false) => {
                    let _ = client.close();
                    Err(LockAttemptFailure::Fatal(
                        "timed out waiting for server migration lock".to_string(),
                    ))
                }
                Err(error) => {
                    let _ = client.close();
                    Err(classify_lock_query_error(&error))
                }
            }
        },
        |attempt| std::thread::sleep(retry_pause(attempt)),
    )
}

/// `url`'s connection with its database replaced by `maintenance_db`, keeping
/// host, port, credentials and every other parameter, as the driver reads them.
/// Never names `url` on error.
fn maintenance_config_for_db(
    url: &str,
    maintenance_db: &str,
    passfile: Option<&std::path::Path>,
) -> Result<postgres::Config, StoreError> {
    let mut config = passfile::config(url, passfile).map_err(|error| match error {
        passfile::PassfileConfigError::InvalidUrl(_) => {
            StoreError::Backend("invalid maintenance database URL configuration".to_string())
        }
        passfile::PassfileConfigError::PassfileRead { .. } => passfile_store_error(&error),
    })?;
    config
        .dbname(maintenance_db)
        .connect_timeout(std::time::Duration::from_secs(5));
    Ok(config)
}

#[cfg(test)]
fn maintenance_config(url: &str) -> Result<postgres::Config, StoreError> {
    maintenance_config_for_db(url, "postgres", None)
}

/// One restricted login of the database `client` is in: its role name
/// (`spawn_login_role`) and the salt in its comment, or `None` before the
/// schema made it. The schema must be on the connection's search path.
fn login_row(
    client: &mut impl postgres::GenericClient,
    base: &str,
) -> Result<Option<(String, String)>, postgres::Error> {
    let row = client.query_opt(
        "select r.rolname::text,
                substring(shobj_description(r.oid, 'pg_authid')
                          from '^spawn login salt ([0-9a-f]{64})$')
           from pg_roles r where r.rolname = spawn_login_role($1)",
        &[&base],
    )?;
    Ok(row.and_then(|row| {
        let salt: Option<String> = row.get(1);
        salt.map(|salt| (row.get(0), salt))
    }))
}

fn no_login(base: &str) -> StoreError {
    StoreError::Backend(format!(
        "{base}: this database has no such login yet; run spawn init-db"
    ))
}

/// How often a migration that lost a race on the cluster's catalogs is run
/// again.
const MIGRATE_ATTEMPTS: u32 = 12;

/// Whether `error` is another session changing the same cluster-wide catalog
/// row at the same moment: a lost race, not a broken migration.
fn concurrent_catalog_update(error: &postgres::Error) -> bool {
    use postgres::error::SqlState;
    let Some(database) = error.as_db_error() else {
        return false;
    };
    let code = database.code();
    *code == SqlState::T_R_SERIALIZATION_FAILURE
        || *code == SqlState::T_R_DEADLOCK_DETECTED
        || (*code == SqlState::INTERNAL_ERROR
            && database.message().contains("tuple concurrently"))
        // Two `create role` / `create type` at once: the loser hits the
        // catalog's unique index.
        || (*code == SqlState::UNIQUE_VIOLATION
            && database.constraint().is_some_and(|name| name.starts_with("pg_")))
}

/// A pause that grows with the attempt and differs between processes, so
/// racing migrations fall out of step: 20 ms * attempt, plus up to 50 ms.
fn retry_pause(attempt: u32) -> std::time::Duration {
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos() ^ std::process::id())
        % 50;
    std::time::Duration::from_millis(u64::from(20 * attempt + jitter))
}

/// The password `url` connects with, as the driver reads it (the user
/// info, decoded, or a `password=` parameter), else `passfile`'s matching
/// entry ([`passfile`], objective 109), or empty [`SecretString`].
#[cfg(test)]
fn url_password_with_passfile(url: &str, passfile: Option<&std::path::Path>) -> SecretString {
    passfile::config(url, passfile)
        .ok()
        .and_then(|config| {
            config
                .get_password()
                .map(|bytes| SecretString::new(String::from_utf8_lossy(bytes)))
        })
        .unwrap_or_default()
}

#[cfg(test)]
fn url_password(url: &str) -> String {
    url_password_with_passfile(url, None)
        .expose_secret()
        .to_string()
}

/// PBKDF2-HMAC-SHA256 rounds of a login password: a guess at the owner's
/// password from a login's password costs this many HMACs.
const ROLE_PASSWORD_ROUNDS: u32 = 600_000;

/// The password of one restricted login: PBKDF2-HMAC-SHA256 of the owner's
/// password, salted with the login's random salt (in its role comment) and
/// its name, [`ROLE_PASSWORD_ROUNDS`] rounds, in hex. Only a holder of the
/// owner's password can form it, nothing secret is stored to agree on it,
/// and a login that knows its own password and salt still needs the rounds
/// for every guess at the owner's. Computed once per process.
fn role_password(owner_password: &str, salt: &str, role: &str) -> SecretString {
    use std::collections::HashMap;
    use std::sync::{Arc, OnceLock};
    type Key = (SecretString, String, String);
    static DERIVED: OnceLock<Mutex<HashMap<Key, Arc<OnceLock<SecretString>>>>> = OnceLock::new();
    let key = (
        SecretString::new(owner_password),
        salt.to_string(),
        role.to_string(),
    );
    // One cell per login: threads asking for one login at once derive it
    // once, and different logins derive side by side.
    let cell = Arc::clone(
        DERIVED
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key)
            .or_default(),
    );
    cell.get_or_init(|| pbkdf2_hex(owner_password, salt, role))
        .clone()
}

fn pbkdf2_hex(owner_password: &str, salt: &str, role: &str) -> SecretString {
    // The derivation itself is spawn-kdf's, compiled optimised in debug
    // builds too; its output is pinned (`the_login_passwords_are_the_ones_installs_have`).
    let output = spawn_kdf::pbkdf2_sha256(
        owner_password.as_bytes(),
        format!("spawn-login-v2\0{salt}\0{role}").as_bytes(),
        ROLE_PASSWORD_ROUNDS,
    );
    let mut hex = String::with_capacity(64);
    for byte in output {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    SecretString::new(hex)
}

/// The owner's URL with its credentials replaced by one of the database's
/// restricted logins (`spawn_supervisor`, `spawn_reader`, `spawn_human`: the
/// role of that name for this database, see `spawn_login_role`), using an explicit
/// `passfile` when the owner's URL omits its password. It reads the login's
/// name and salt through the owner's URL, which must be the one that
/// migrated (its search path finds the schema). The boundary is the
/// login's privileges; its password keeps anyone who lacks the owner's
/// credentials from using it, which matters once the database is reachable
/// from elsewhere.
///
/// # Errors
///
/// When the owner's URL is not `scheme://...`, has no password (even in
/// `passfile`), or the database is unreachable or not migrated.
pub fn role_url_with_passfile(
    owner: &str,
    role: &str,
    passfile: Option<&std::path::Path>,
) -> Result<String, String> {
    let mut config =
        passfile::config(owner, passfile).map_err(|error| format!("{role}: {error}"))?;
    let password = config
        .get_password()
        .map(|bytes| SecretString::new(String::from_utf8_lossy(bytes)))
        .unwrap_or_default();
    let Some((scheme, rest)) = owner.split_once("://").filter(|_| !password.is_empty()) else {
        return Err(format!(
            "{role}: the database URL must be scheme://user:password@host/..., or its \
             password a passfile line's (the restricted logins' passwords derive from the owner's)"
        ));
    };
    config.connect_timeout(std::time::Duration::from_secs(5));
    let mut client = config
        .connect(NoTls)
        .map_err(|error| format!("{role}: {}", backend(&error)))?;
    let (name, salt) = login_row(&mut client, role)
        .map_err(|error| format!("{role}: {}", backend(&error)))?
        .ok_or_else(|| no_login(role).to_string())?;
    let derived = role_password(password.expose_secret(), &salt, &name);
    login_url(scheme, rest, &name, derived.expose_secret())
        .map_err(|error| format!("{role}: {error}"))
}

/// `scheme://role:password@` and the rest of the owner's URL (`rest`, what
/// follows `scheme://`): its host, port, database and parameters, without
/// its user info and without a `user=` or `password=` parameter. The result
/// is read back with the driver's `Config`: it must name `role` and
/// `password` and the owner's hosts, ports and database, or it is an error,
/// never a URL that would log in as someone else or somewhere else.
fn login_url(scheme: &str, rest: &str, role: &str, password: &str) -> Result<String, String> {
    let owner: postgres::Config = format!("{scheme}://{rest}")
        .parse()
        .map_err(|error: postgres::Error| error.to_string())?;
    // The user info ends the authority's last `@`; the authority ends at the
    // first `/` or `?`.
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let tail = match tail.split_once('?') {
        Some((path, query)) => {
            let kept: Vec<&str> = query
                .split('&')
                .filter(|pair| !pair.starts_with("user=") && !pair.starts_with("password="))
                .collect();
            if kept.is_empty() {
                path.to_string()
            } else {
                format!("{path}?{}", kept.join("&"))
            }
        }
        None => tail.to_string(),
    };
    let url = format!("{scheme}://{role}:{password}@{host}{tail}");
    let login: postgres::Config = url
        .parse()
        .map_err(|error: postgres::Error| error.to_string())?;
    let same = login.get_user() == Some(role)
        && login.get_password() == Some(password.as_bytes())
        && login.get_hosts() == owner.get_hosts()
        && login.get_ports() == owner.get_ports()
        && login.get_dbname() == owner.get_dbname();
    if same {
        Ok(url)
    } else {
        Err("the owner's URL does not give a login URL that reaches the same database".to_string())
    }
}

/// The identity of the server `url` reaches: its `system_identifier`, set
/// once by initdb. Two URLs that spell one server differently (socket or
/// TCP, a hostname, 127.0.0.2, a LAN address) give the same identity. One
/// read, no writes; the connection gives up after 5 seconds. Uses an explicit
/// `passfile` when `url` omits its password.
///
/// # Errors
///
/// When the URL does not parse, the server is unreachable, or the login may
/// not read `pg_control_system()`.
pub fn cluster_identity_with_passfile(
    url: &str,
    passfile: Option<&std::path::Path>,
) -> Result<String, StoreError> {
    let mut config =
        passfile::config(url, passfile).map_err(|error| passfile_store_error(&error))?;
    config.connect_timeout(std::time::Duration::from_secs(5));
    let mut client = config.connect(NoTls).map_err(|error| backend(&error))?;
    let row = client
        .query_one(
            "select system_identifier::text from pg_control_system()",
            &[],
        )
        .map_err(|error| backend(&error))?;
    row.try_get(0).map_err(|error| backend(&error))
}

/// A probe of a test database that failed: the probe, in words, and the
/// error it met. Neither names the URL, so neither holds its password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeFailure {
    /// Human-readable description of the probe step that failed.
    pub probe: String,
    /// Diagnostic error message (sanitized; never includes connection credentials).
    pub error: String,
}

/// The rows the parallel probe counts.
const PROBE_ROWS: i64 = 100_000;

/// Whether the test database `url` can run what the workspace tests run:
/// a connection within `limit`, then, in one transaction that changes
/// nothing, a parallel query within `limit` (`debug_parallel_query`, or
/// `force_parallel_mode` before PostgreSQL 16, with parallel plans made
/// free): a Gather with a worker, so the server allocates the dynamic shared
/// memory a parallel query needs (/dev/shm in a container). A server whose
/// /dev/shm is too small fails it with "could not resize shared memory
/// segment" instead of failing a gate's tests 25 minutes in. Uses an
/// explicit `passfile` when `url` omits its password.
///
/// Each step is bounded by `limit` whatever the server does: the probe runs
/// on a thread of its own, abandoned if it does not answer in time.
///
/// # Errors
///
/// The step that failed and its error: a URL that does not parse, a
/// connection refused or not made within `limit`, a query that errs or does
/// not finish within `limit`.
pub fn parallel_query_probe_with_passfile(
    url: &str,
    limit: std::time::Duration,
    passfile: Option<&std::path::Path>,
) -> Result<(), ProbeFailure> {
    let seconds = limit.as_secs().max(1);
    let connect = format!("connect within {seconds} s");
    let query = format!(
        "a parallel query within {seconds} s (one transaction: SET LOCAL \
         max_parallel_workers_per_gather = 2, parallel_setup_cost = 0, parallel_tuple_cost = 0, \
         debug_parallel_query = on (force_parallel_mode before PostgreSQL 16); SELECT count(*) \
         FROM generate_series(1, {PROBE_ROWS}))"
    );
    let failure = |probe: &str, error: String| ProbeFailure {
        probe: probe.to_string(),
        error,
    };
    let mut config = passfile::config(url, passfile).map_err(|error| {
        let message = match &error {
            passfile::PassfileConfigError::InvalidUrl(err) => probe_error(err),
            passfile::PassfileConfigError::PassfileRead { .. } => error.to_string(),
        };
        failure("read SPAWN_TEST_DATABASE_URL as a postgres URL", message)
    })?;
    config.connect_timeout(limit);
    let (sender, receiver) = std::sync::mpsc::channel::<Result<bool, String>>();
    std::thread::Builder::new()
        .name("test-database-probe".to_string())
        .spawn(move || {
            let mut client = match config.connect(NoTls) {
                Ok(client) => client,
                Err(error) => {
                    let _ = sender.send(Err(probe_error(&error)));
                    return;
                }
            };
            if sender.send(Ok(false)).is_err() {
                return;
            }
            let _ = sender.send(parallel_query(&mut client, limit).map(|()| true));
        })
        .map_err(|error| failure(&connect, format!("cannot start the probe: {error}")))?;
    let late = |step: &str| format!("no answer within {seconds} s ({step})");
    match receiver.recv_timeout(limit) {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => return Err(failure(&connect, error)),
        Err(_) => return Err(failure(&connect, late("connecting"))),
    }
    match receiver.recv_timeout(limit) {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(failure(&query, error)),
        Err(_) => Err(failure(&query, late("querying"))),
    }
}

/// The probe's query on `client`: a parallel plan forced, counted, rolled
/// back. The server cancels it after `limit` too.
fn parallel_query(client: &mut Client, limit: std::time::Duration) -> Result<(), String> {
    let error = |error: postgres::Error| probe_error(&error);
    let mut transaction = client.transaction().map_err(error)?;
    let version: i32 = transaction
        .query_one("select current_setting('server_version_num')::integer", &[])
        .map_err(error)?
        .get(0);
    // Renamed in PostgreSQL 16.
    let force = if version >= 160_000 {
        "debug_parallel_query"
    } else {
        "force_parallel_mode"
    };
    transaction
        .batch_execute(&format!(
            "set local statement_timeout = {}; \
             set local max_parallel_workers_per_gather = 2; \
             set local parallel_setup_cost = 0; \
             set local parallel_tuple_cost = 0; \
             set local {force} = on",
            limit.as_millis().max(1)
        ))
        .map_err(error)?;
    let count: i64 = transaction
        .query_one(
            &format!("select count(*) from generate_series(1, {PROBE_ROWS})"),
            &[],
        )
        .map_err(error)?
        .get(0);
    transaction.rollback().map_err(error)?;
    if count == PROBE_ROWS {
        Ok(())
    } else {
        Err(format!("the query counted {count} rows, not {PROBE_ROWS}"))
    }
}

/// A driver error in words: the server's own message and code when it sent
/// one, else the driver's (which says what the connection met).
fn probe_error(error: &postgres::Error) -> String {
    match error.as_db_error() {
        Some(db) => format!("{}: {} ({})", db.severity(), db.message(), db.code().code()),
        None => error.to_string(),
    }
}

/// Statement parameters, as the driver takes them.
type Params<'a> = [&'a (dyn ToSql + Sync)];

/// The statements one session has prepared, by their SQL text. The loop
/// runs the same few dozen statements on every pass, and a statement parsed
/// afresh costs a round trip of its own before it runs: over a database a
/// network away that is half of every pass. The texts are the build's own
/// (values are always parameters), so the cache stays small; past
/// [`Statements::BOUND`] it starts over.
#[derive(Default)]
struct Statements(std::collections::HashMap<Box<str>, postgres::Statement>);

impl Statements {
    /// More distinct statements than this build has: never reached unless
    /// something builds its SQL from values.
    const BOUND: usize = 1024;
}

/// Whether the server refused a prepared statement it would have run
/// parsed afresh: one the session no longer has (`26000`), or one prepared
/// before a migration changed what it returns (`0A000` from the plan cache's
/// `RevalidateCachedQuery`, "cached plan must not change result type").
/// Both are refused before the statement runs. Told by code and the
/// server's routine, never by the message, which the server translates
/// (`lc_messages`).
fn stale_statement(error: &postgres::Error) -> bool {
    error.as_db_error().is_some_and(|db| {
        *db.code() == postgres::error::SqlState::INVALID_SQL_STATEMENT_NAME
            || (*db.code() == postgres::error::SqlState::FEATURE_NOT_SUPPORTED
                && db.routine() == Some("RevalidateCachedQuery"))
    })
}

/// One session's configuration for the database at `url` with `options`:
/// the passfile's password when the URL has none, the statement timeout,
/// and the notices it prints. A store's first session and each it opens
/// again ([`PostgresStore::reconnect`]) are made from it.
fn session_config(url: &str, options: &ConnectOptions) -> Result<postgres::Config, StoreError> {
    let mut config = passfile::config(url, options.passfile.as_deref())
        .map_err(|error| passfile_store_error(&error))?;
    if let Some(timeout) = options.statement_timeout {
        let limit = format!("-c statement_timeout={}", timeout.as_millis().max(1));
        let merged = match config.get_options() {
            Some(existing) if !existing.trim().is_empty() => format!("{existing} {limit}"),
            _ => limit,
        };
        config
            .options(&merged)
            .connect_timeout(std::time::Duration::from_secs(5));
    }
    // The schema warns (`raise warning`) about what a migration left for
    // a human, such as tables it kept. The many notices of an idempotent
    // migration ("already exists, skipping") stay quiet.
    config.notice_callback(|notice| {
        if notice.parsed_severity() == Some(postgres::error::Severity::Warning) {
            eprintln!("spawn: database: {}", notice.message());
        }
    });
    Ok(config)
}

/// Make `client`'s session work in `schema`, as a test store does from its
/// start ([`PostgresStore::connect_in_schema_with_options`]): the schema made
/// when absent, the session named after it, and the `search_path` set.
fn enter_schema(client: &mut Client, schema: &ValidatedSchemaName) -> Result<(), StoreError> {
    client
        .batch_execute(&format!(
            "{}; set search_path to {}",
            made_schema_sql(schema.as_str()),
            schema.quote_ident()
        ))
        .map_err(|error| backend(&error))
}

/// One statement under the connection lock, prepared once per session
/// ([`Statements`]), with driver errors converted. A method that needs
/// several statements without interleaving takes [`PostgresStore::lock`]
/// itself.
impl PostgresStore {
    /// Run `sql` on `client` with this session's statement for it, prepared
    /// the first time. A statement the server refuses as stale
    /// ([`stale_statement`]) is prepared again and run once more, as it
    /// would have run parsed afresh.
    fn with_statement<T>(
        &self,
        client: &mut Client,
        sql: &str,
        run: impl Fn(&mut Client, &postgres::Statement) -> Result<T, postgres::Error>,
    ) -> Result<T, StoreError> {
        let statement = self.statement(client, sql)?;
        match run(client, &statement) {
            Err(error) if stale_statement(&error) => {
                self.statements
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0
                    .remove(sql);
                let statement = self.statement(client, sql)?;
                run(client, &statement).map_err(|error| backend(&error))
            }
            result => result.map_err(|error| backend(&error)),
        }
    }

    /// This session's statement for `sql`, prepared now if it has none.
    fn statement(&self, client: &mut Client, sql: &str) -> Result<postgres::Statement, StoreError> {
        let mut statements = self
            .statements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(statement) = statements.0.get(sql) {
            return Ok(statement.clone());
        }
        let statement = client.prepare(sql).map_err(|error| backend(&error))?;
        if statements.0.len() >= Statements::BOUND {
            statements.0.clear();
        }
        statements.0.insert(sql.into(), statement.clone());
        Ok(statement)
    }

    fn query(&self, sql: &str, params: &Params<'_>) -> Result<Vec<Row>, StoreError> {
        self.with_statement(&mut self.lock(), sql, |client, statement| {
            client.query(statement, params)
        })
    }

    fn query_opt(&self, sql: &str, params: &Params<'_>) -> Result<Option<Row>, StoreError> {
        self.with_statement(&mut self.lock(), sql, |client, statement| {
            client.query_opt(statement, params)
        })
    }

    fn query_one(&self, sql: &str, params: &Params<'_>) -> Result<Row, StoreError> {
        self.with_statement(&mut self.lock(), sql, |client, statement| {
            client.query_one(statement, params)
        })
    }

    /// The single value of a query that returns one row with one column,
    /// typically a `jsonb` aggregate.
    fn query_json(&self, sql: &str, params: &Params<'_>) -> Result<serde_json::Value, StoreError> {
        Ok(self.query_one(sql, params)?.get(0))
    }

    /// [`Self::query_json`] for a query that may return no row.
    fn query_opt_json(
        &self,
        sql: &str,
        params: &Params<'_>,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        Ok(self.query_opt(sql, params)?.map(|row| row.get(0)))
    }

    /// Rows changed.
    fn execute(&self, sql: &str, params: &Params<'_>) -> Result<u64, StoreError> {
        self.with_statement(&mut self.lock(), sql, |client, statement| {
            client.execute(statement, params)
        })
    }

    /// Execute a query carrying `commit_watermark_cte!()` (`wm_raced` column)
    /// and retry up to [`WATERMARK_RACE_ATTEMPTS`] on an in-flight commit race.
    pub(crate) fn query_one_watermark(
        &self,
        sql: &str,
        params: &Params<'_>,
    ) -> Result<Row, StoreError> {
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            let row = self.query_one(sql, params)?;
            if !row.get::<_, bool>("wm_raced") || attempt >= WATERMARK_RACE_ATTEMPTS {
                return Ok(row);
            }
        }
    }
}

/// The statements that make a test's `schema` when absent and name the
/// session after it (objective 094): `application_name` is the schema's
/// name (unless the URL named the session itself: a test that finds its own
/// backend by a name of its own keeps it), so a reader sees which schemas a
/// live session holds, and a schema
/// made here carries `{"made_at_ms": <ms>}` (the server's clock) as its
/// comment, the time a reader dates it by. A schema another session made
/// first keeps its own comment. `schema` must be a plain identifier (the
/// callers check it): it goes into SQL as it is.
pub fn made_schema_sql(schema: &str) -> String {
    let lit = schema.replace('\'', "''");
    let ident = quote_pg_ident(schema);
    format!(
        "do $named$ begin \
           if current_setting('application_name') = '' then \
             perform set_config('application_name', '{lit}', false); \
           end if; \
         end $named$; \
         do $made$ \
         declare \
           v_ns_oid bigint; \
           v_ns_key integer; \
         begin \
           begin \
             if not exists (select 1 from pg_namespace where nspname = '{lit}') then \
               create schema {ident}; \
               v_ns_oid := (quote_ident('{lit}')::regnamespace)::oid::bigint; \
               v_ns_key := (v_ns_oid - case when v_ns_oid >= 2147483648 then 4294967296 else 0 end)::integer; \
               perform pg_advisory_xact_lock(1399957400, v_ns_key); \
               execute format('comment on schema %I is %L', '{lit}', \
                 jsonb_build_object('made_at_ms', \
                   floor(extract(epoch from clock_timestamp()) * 1000)::bigint)::text); \
             end if; \
           exception when duplicate_schema then null; \
           end; \
           v_ns_oid := (quote_ident('{lit}')::regnamespace)::oid::bigint; \
           v_ns_key := (v_ns_oid - case when v_ns_oid >= 2147483648 then 4294967296 else 0 end)::integer; \
           perform pg_advisory_xact_lock(1399957400, v_ns_key); \
         end $made$"
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{
        ConnectOptions, LockAttemptFailure, MAX_SCHEMA_NAME_BYTES, MigrationLockFallback,
        SchemaScope, SecretString, ServerMigrationLock, ValidatedSchemaName,
        acquire_server_migration_lock_with, login_url, role_password, role_url_with_passfile,
        url_password,
    };

    /// The restricted logins' passwords are byte for byte what every install
    /// already has (computed by the derivation as it was at 554a4bd4, before
    /// spawn-kdf): a different one would set new passwords at the next
    /// migration and lock the fleet's other processes out of its database.
    /// The last case is a login as an install names it
    /// (`spawn_login_role('spawn_supervisor')` in database `spawn`).
    #[test]
    fn the_login_passwords_are_the_ones_installs_have() {
        for (owner, salt, role, password) in [
            (
                "owner",
                "ab".repeat(32),
                "spawn_reader_db",
                "f4e769b999554a01831a49183a5a9ffe13646043436172744f18a3fed9cc7185",
            ),
            (
                "",
                "00".to_string(),
                "spawn_human_x",
                "b06e99b80df3e38614f43f508ccd574abe465cfad207b8f37bbf23b6313b5798",
            ),
            (
                "p\u{e4}ssw\u{f6}rd with spaces",
                "cd".repeat(32),
                "spawn_supervisor_spawn_test",
                "b369a5c6b48d61eab9515eebe860416ee78c572573d7f450db8171e28804ddad",
            ),
            (
                "fleet-owner-secret",
                "0123456789abcdef".repeat(4),
                "spawn_supervisor_spawn",
                "2b9dc89a75cd2e38bf9d10f7272d67a6c698e8e1fa53fd4ae8498d40f66a3b6a",
            ),
        ] {
            // role_password, the path a migration takes (cached), and
            // through it pbkdf2_hex.
            assert_eq!(
                role_password(owner, &salt, role).expose_secret(),
                password,
                "{role}"
            );
        }
    }

    /// A dashboard reader gives up on a slow statement (audit M2): the
    /// timeout is its connection's, not the server's. Needs
    /// `SPAWN_TEST_DATABASE_URL`, like the integration tests.
    #[test]
    fn a_readers_statement_gives_up_after_its_timeout() {
        use std::time::{Duration, Instant};
        let url = std::env::var("SPAWN_TEST_DATABASE_URL")
            .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
        let reader = super::PostgresStore::connect_with_options(
            &url,
            &ConnectOptions {
                passfile: None,
                statement_timeout: Some(Duration::from_millis(200)),
            },
        )
        .expect("connect");
        let started = Instant::now();
        let slow = reader.lock().query_one("select pg_sleep(5)::text", &[]);
        let error = slow.expect_err("a five-second statement ran to the end");
        assert_eq!(
            error.code(),
            Some(&postgres::error::SqlState::QUERY_CANCELED),
            "{error}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        let plain = super::PostgresStore::connect_with_options(&url, &ConnectOptions::default())
            .expect("connect");
        assert!(
            plain
                .lock()
                .query_one("select pg_sleep(0.5)::text", &[])
                .is_ok()
        );
    }

    /// The `&str` helpers prepare a statement once per session and run it
    /// again from the cache; one the server no longer takes as prepared (a
    /// table changed under it, or the session lost it) is prepared again and
    /// run as it would have run parsed afresh; and a reconnected store
    /// prepares on its new session, in its schema. Needs
    /// `SPAWN_TEST_DATABASE_URL`, like the integration tests.
    #[test]
    fn a_session_prepares_each_statement_once() {
        const SUM: &str = "select $1::int + 1";
        const READ: &str = "select * from prepared_probe";
        // Dropped after the store (declared before it).
        let schema = crate::testing::TestSchema::new("prepared_once");
        let store = schema.store();
        let prepared = |store: &super::PostgresStore, sql: &str| -> i64 {
            store
                .lock()
                .query_one(
                    "select count(*) from pg_prepared_statements where statement = $1",
                    &[&sql],
                )
                .expect("the session's statements")
                .get(0)
        };
        for n in 0..3 {
            let sum: i32 = store.query_one(SUM, &[&n]).expect("sum").get(0);
            assert_eq!(sum, n + 1);
        }
        assert_eq!(prepared(&store, SUM), 1, "prepared once, run three times");

        // A table that changed under its statement.
        store
            .lock()
            .batch_execute(
                "create table prepared_probe (a int); insert into prepared_probe values (1)",
            )
            .expect("a table");
        assert_eq!(store.query(READ, &[]).expect("read")[0].len(), 1);
        store
            .lock()
            .batch_execute("alter table prepared_probe add column b text")
            .expect("a column more");
        assert_eq!(store.query(READ, &[]).expect("read again")[0].len(), 2);

        // A session that lost its statements.
        store
            .lock()
            .batch_execute("deallocate all")
            .expect("deallocate");
        let sum: i32 = store.query_one(SUM, &[&41]).expect("sum").get(0);
        assert_eq!(sum, 42);
        assert_eq!(prepared(&store, SUM), 1);

        // A reconnected store's new session has none until it runs one.
        store.reconnect().expect("reconnect");
        assert_eq!(prepared(&store, SUM), 0);
        assert_eq!(store.statements.lock().expect("statements").0.len(), 0);
        let sum: i32 = store.query_one(SUM, &[&1]).expect("sum").get(0);
        assert_eq!(sum, 2);
        assert_eq!(prepared(&store, SUM), 1);
        assert_eq!(
            store.query(READ, &[]).expect("read in its schema")[0].len(),
            2
        );
    }

    /// A replacement session whose setup fails must never be swapped in:
    /// the store keeps its installed session, which still carries the term
    /// fence and enforces the trigger. A terminated candidate client fails
    /// the pre-swap schema/fence preparation; writes through the store keep
    /// raising [`StoreError::Fenced`] on a stale term, and a later real
    /// reconnect re-applies the remembered fence on the new session and
    /// recovers once the term matches the epoch row.
    #[allow(clippy::too_many_lines)] // one failed-swap scenario: dead candidate, fenced incumbent, real reconnect recovery
    #[test]
    fn a_failed_put_session_keeps_the_installed_fenced_session() {
        use super::loop_fence::LoopFence;
        use spawn_core::port::StoreError;

        let schema = crate::testing::TestSchema::new("put_session_guard");
        let store = schema.store();
        let scope = "r3_put_session_guard";
        // A probe table created after the migration's trigger installer ran,
        // given the same `spawn_loop_fence` statement trigger the installer
        // attaches to every user table.
        let mut admin = admin_in(&schema);
        admin
            .batch_execute(&format!(
                "create table r3_guard_probe (id int);\n\
                 insert into spawn_loop_fences (scope, epoch) values ('{scope}', 1);\n\
                 create trigger spawn_loop_fence before insert or update or delete \
                 on r3_guard_probe for each statement execute function spawn_loop_fence_check();"
            ))
            .expect("probe table, fence row and trigger");
        let store = store
            .fenced(&LoopFence::new(scope, 1))
            .expect("fence the installed session at epoch 1");
        assert_eq!(
            store.carried_fence().expect("read the fence"),
            Some(format!("{scope}@1"))
        );
        store
            .execute("insert into r3_guard_probe (id) values (1)", &[])
            .expect("a write at the matching epoch passes the fence");

        // A successor moves the epoch; this session's @1 term is now stale.
        admin
            .execute(
                "update spawn_loop_fences set epoch = 2 where scope = $1",
                &[&scope],
            )
            .expect("a successor moves the epoch");
        let stale = store
            .execute("insert into r3_guard_probe (id) values (2)", &[])
            .expect_err("a stale term is refused with SPF01");
        assert!(
            matches!(stale, StoreError::Fenced(_)),
            "expected StoreError::Fenced, got {stale:?}"
        );

        // Fault injection: a candidate session whose backend is terminated
        // before `put_session` prepares it.
        let mut dead = postgres::Client::connect(schema.url(), postgres::NoTls)
            .expect("candidate session connects");
        let dead_pid: i32 = dead
            .query_one("select pg_backend_pid()", &[])
            .expect("candidate backend pid")
            .get(0);
        admin
            .execute("select pg_terminate_backend($1)", &[&dead_pid])
            .expect("terminate the candidate backend");
        assert!(
            dead.query_one("select 1", &[]).is_err(),
            "the candidate client is dead before put_session"
        );
        let put_error = store
            .put_session(dead)
            .expect_err("setup on a terminated candidate must fail before the swap");
        assert!(
            put_error.to_string().contains("reconnect"),
            "the failure names the reconnect step: {put_error}"
        );

        // The installed session is the old one: its GUC is still set and its
        // trigger still refuses the stale @1 term — no unfenced replacement
        // was installed, and the refused statements wrote nothing.
        assert_eq!(
            store
                .carried_fence()
                .expect("the old session still carries its fence"),
            Some(format!("{scope}@1"))
        );
        let still_fenced = store
            .execute("insert into r3_guard_probe (id) values (3)", &[])
            .expect_err("the installed fenced session still enforces SPF01");
        assert!(
            matches!(still_fenced, StoreError::Fenced(_)),
            "expected StoreError::Fenced after the failed swap, got {still_fenced:?}"
        );
        let count: i64 = store
            .query_one("select count(*) from r3_guard_probe", &[])
            .expect("count probe rows")
            .get(0);
        assert_eq!(count, 1, "only the matching-epoch insert landed");

        // A genuine reconnect builds a healthy session and re-applies the
        // remembered fence; the trigger is live on the new session too.
        store
            .reconnect()
            .expect("reconnect builds and prepares a new session");
        assert_eq!(
            store
                .carried_fence()
                .expect("fence re-applied on the new session"),
            Some(format!("{scope}@1"))
        );
        let after_reconnect = store
            .execute("insert into r3_guard_probe (id) values (4)", &[])
            .expect_err("the reconnected session still carries the stale @1 term");
        assert!(
            matches!(after_reconnect, StoreError::Fenced(_)),
            "expected StoreError::Fenced on the reconnected session, got {after_reconnect:?}"
        );

        // Re-fence at the current epoch (the term a new leader would carry)
        // and writes flow again on the recovered session.
        let store = store
            .fenced(&LoopFence::new(scope, 2))
            .expect("re-fence at the current epoch");
        store
            .execute("insert into r3_guard_probe (id) values (5)", &[])
            .expect("a write at the current epoch passes after recovery");
        let count: i64 = store
            .query_one("select count(*) from r3_guard_probe", &[])
            .expect("count probe rows after recovery")
            .get(0);
        assert_eq!(count, 2, "the two matching-epoch inserts landed");
    }

    /// An owner connection in `schema`, beside the stores a case runs.
    fn admin_in(schema: &crate::testing::TestSchema) -> postgres::Client {
        let mut client =
            postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin connection");
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("enter the schema");
        client
    }

    /// The sessions holding `worker`'s Bridge lock in `client`'s schema
    /// (`pg_locks` shows a two-key advisory lock's keys as unsigned).
    fn worker_holders(client: &mut postgres::Client, worker: &str) -> Vec<i32> {
        client
            .query(
                "select pid from pg_locks
                  where locktype = 'advisory' and granted and objsubid = 2
                    and classid::bigint = 1399957338
                    and objid::bigint
                        = hashtext(current_schema() || ':bridge:' || $1)::bigint & 4294967295",
                &[&worker],
            )
            .expect("the lock's holders")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    /// A reconnect reads the Bridge workers its store owns, lets them go on
    /// the old session and takes them on the new one in one stretch under
    /// the session lock (PR #356 review, round 2): an ownership guard
    /// dropped while a reconnect is under way, its new session open and not
    /// yet in place, is gone from what the reconnect takes, so no session
    /// is left holding a worker with no guard to let it go. Reconnects in
    /// turn, and from two threads at once, hold the worker once each: the
    /// guard dropped after them lets it go. Needs
    /// `SPAWN_TEST_DATABASE_URL`, like the integration tests.
    #[test]
    fn a_reconnect_never_takes_a_worker_whose_guard_was_dropped() {
        use spawn_core::port::{CommandQueue, StoreError};
        const WORKER: &str = "guard-dropped";
        // Dropped after the stores (declared before them).
        let schema = crate::testing::TestSchema::new("reconnect_guard");
        let store = schema.store();
        let other = schema.store();
        let mut admin = admin_in(&schema);
        let refused = |taken: Result<(), StoreError>| matches!(taken, Err(StoreError::Rejected(why)) if why.contains("still owned"));

        let (guard, _) = store.recover_worker(WORKER).expect("own the worker");
        for _ in 0..2 {
            store.reconnect().expect("reconnect");
            assert_eq!(worker_holders(&mut admin, WORKER).len(), 1);
            assert!(refused(other.recover_worker(WORKER).map(drop)));
        }
        // Reconnects from two threads at once: each puts its session in
        // place and takes the worker on it in turn, never on another's.
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..3 {
                        store.reconnect().expect("reconnect");
                    }
                });
            }
        });
        assert_eq!(worker_holders(&mut admin, WORKER).len(), 1);
        assert!(refused(other.recover_worker(WORKER).map(drop)));
        drop(guard);
        assert!(worker_holders(&mut admin, WORKER).is_empty(), "held once");

        // The guard drops while a reconnect is under way, and the worker
        // is taken and let go elsewhere meanwhile.
        let (guard, _) = store.recover_worker(WORKER).expect("own the worker again");
        let fresh = store.open_session().expect("the reconnect's new session");
        drop(guard);
        let (meanwhile, _) = other
            .recover_worker(WORKER)
            .expect("the guard let the worker go");
        drop(meanwhile);
        store.put_session(fresh).expect("the new session in place");
        assert!(
            worker_holders(&mut admin, WORKER).is_empty(),
            "the reconnect took a worker whose guard was dropped"
        );
        let (taken, _) = other.recover_worker(WORKER).expect("the worker is free");
        assert!(refused(store.recover_worker(WORKER).map(drop)));
        drop(taken);
        assert!(worker_holders(&mut admin, WORKER).is_empty());
    }

    /// The server's refusal of a stale plan is told by its code and the
    /// routine that raised it, never by its words, which the server writes
    /// in the session's language (PR #356 review, round 2): under French
    /// messages, a statement prepared before its table changed is prepared
    /// again and run, as in English; and a function that raises the same
    /// code with the English words of a stale plan runs once, its error
    /// returned. The French part needs a server with French messages (an
    /// `fr_FR` locale, translations, a login that may set `lc_messages`);
    /// without one it says so, and the rest runs in the server's language.
    /// Needs `SPAWN_TEST_DATABASE_URL`, like the integration tests.
    #[test]
    fn a_stale_plan_is_told_by_its_code_and_routine_not_its_words() {
        const READ: &str = "select * from stale_probe";
        const STALE_WORDS: &str = "cached plan must not change result type";
        // Dropped after the store (declared before it).
        let schema = crate::testing::TestSchema::new("stale_words");
        let store = schema.store();
        store
            .lock()
            .batch_execute(&format!(
                "create table stale_probe (a int); insert into stale_probe values (1);
                 create sequence stale_like_runs;
                 create function stale_like() returns int language plpgsql as $$
                 begin
                     perform nextval('stale_like_runs');
                     raise exception using errcode = '0A000', message = '{STALE_WORDS}';
                 end $$"
            ))
            .expect("the probe's table and function");
        let french = ["fr_FR.UTF-8", "fr_FR.utf8"].into_iter().any(|locale| {
            store
                .lock()
                .batch_execute(&format!("set lc_messages to '{locale}'"))
                .is_ok()
        });
        assert_eq!(store.query(READ, &[]).expect("read")[0].len(), 1);

        // What the server says to a statement prepared before the change.
        let mut client = store.lock();
        let before = client.prepare(READ).expect("prepare");
        client
            .batch_execute("alter table stale_probe add column b text")
            .expect("a column more");
        let stale = client.query(&before, &[]).expect_err("a stale plan");
        drop(client);
        let said = stale.as_db_error().expect("the server's refusal");
        assert_eq!(
            said.code(),
            &postgres::error::SqlState::FEATURE_NOT_SUPPORTED
        );
        assert_eq!(said.routine(), Some("RevalidateCachedQuery"));
        let in_french = french && said.message() != STALE_WORDS;
        if !in_french {
            eprintln!(
                "a_stale_plan_is_told_by_its_code_and_routine_not_its_words: \
                 no French messages on this server; the stale plan was read in English"
            );
        }

        assert_eq!(
            store
                .query(READ, &[])
                .expect("prepared again and run, whatever the words")[0]
                .len(),
            2
        );
        let raised = store
            .query("select stale_like()", &[])
            .expect_err("the function's own error");
        assert!(raised.to_string().contains("0A000"), "{raised}");
        let runs: i64 = store
            .lock()
            .query_one(
                "select case when is_called then last_value else 0 end from stale_like_runs",
                &[],
            )
            .expect("the runs")
            .get(0);
        assert_eq!(runs, 1, "an error worded like a stale plan was run again");
    }

    /// A live session that cannot let its worker go says so, naming the
    /// worker and the step, and still lets the lock go (PR #356 review,
    /// round 2: the failure was dropped unsaid); the registration left
    /// behind is read as absent, its lock gone. A session already gone has
    /// nothing to let go: that is no failure. Needs
    /// `SPAWN_TEST_DATABASE_URL`, like the integration tests.
    #[test]
    fn a_worker_a_live_session_cannot_let_go_is_reported_by_name() {
        use spawn_core::port::CommandQueue;
        const WORKER: &str = "cannot-let-go";
        // Dropped after the store (declared before it).
        let schema = crate::testing::TestSchema::new("let_go_report");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        let (owned, _) = store.recover_worker(WORKER).expect("own the worker");
        let mut blocker = admin_in(&schema);
        blocker
            .batch_execute("begin; lock table spawn_bridge_shards in share mode")
            .expect("hold the registrations still");
        store
            .lock()
            .batch_execute("set lock_timeout to '40ms'")
            .expect("a short wait");
        let failed = super::command_queue::let_worker_go(&mut store.lock(), WORKER)
            .expect_err("the unregistration waited past its timeout");
        let said = failed.to_string();
        assert!(
            said.contains(&format!("Bridge worker {WORKER}: unregister: ")),
            "{said}"
        );
        assert!(
            worker_holders(&mut admin, WORKER).is_empty(),
            "the lock is let go all the same"
        );
        blocker.batch_execute("rollback").expect("let go");
        let left: i64 = admin
            .query_one(
                "select count(*) from spawn_bridge_shards where worker = $1",
                &[&WORKER],
            )
            .expect("the registrations")
            .get(0);
        assert_eq!(left, 1, "the registration is left behind");
        let coverage = store
            .shard_coverage()
            .expect("the coverage")
            .expect("a registered cluster");
        assert_eq!(coverage.missing, [0], "read as absent: its lock is gone");

        // A session already gone.
        let pid: i32 = store
            .lock()
            .query_one("select pg_backend_pid()", &[])
            .expect("the store's session")
            .get(0);
        let ended: bool = admin
            .query_one("select pg_terminate_backend($1, 5000)", &[&pid])
            .expect("end the store's session")
            .get(0);
        assert!(ended);
        super::command_queue::let_worker_go(&mut store.lock(), WORKER)
            .expect("nothing to let go on a session already gone");
        drop(owned);
    }

    /// A reconnect that fails says which step failed (PR #356 review, round
    /// 2): one whose new session cannot register its worker's shard names
    /// the reconnect, the worker and the step, and leaves the worker's lock
    /// free; the next reconnect takes the worker. Needs
    /// `SPAWN_TEST_DATABASE_URL`, like the integration tests.
    #[test]
    fn a_failed_reconnect_names_its_step() {
        use spawn_core::port::{CommandQueue, StoreError};
        const WORKER: &str = "reconnect-step";
        // Dropped after the stores (declared before them).
        let schema = crate::testing::TestSchema::new("reconnect_step");
        let store = super::PostgresStore::connect_in_schema_with_options(
            schema.url(),
            schema.name(),
            &ConnectOptions {
                passfile: crate::testing::test_passfile(),
                statement_timeout: Some(std::time::Duration::from_secs(1)),
            },
        )
        .expect("a store whose statements give up after a second");
        let other = schema.store();
        let mut admin = admin_in(&schema);
        let (owned, _) = store.recover_worker(WORKER).expect("own the worker");
        let mut blocker = admin_in(&schema);
        blocker
            .batch_execute("begin; lock table spawn_bridge_shards in share mode")
            .expect("hold the registrations still");
        let failed = store
            .reconnect()
            .expect_err("the new session could not register the shard");
        let said = failed.to_string();
        assert!(
            said.contains(&format!(
                "reconnect: Bridge worker {WORKER}: register its shard: "
            )),
            "{said}"
        );
        assert!(worker_holders(&mut admin, WORKER).is_empty());
        blocker.batch_execute("rollback").expect("let go");
        store.reconnect().expect("the next reconnect");
        assert_eq!(worker_holders(&mut admin, WORKER).len(), 1);
        assert!(matches!(
            other.recover_worker(WORKER),
            Err(StoreError::Rejected(why)) if why.contains("still owned")
        ));
        drop(owned);
        assert!(worker_holders(&mut admin, WORKER).is_empty());
    }

    /// [`a_migration_without_the_owner_password_turns_the_logins_off`]'s check
    /// after the passwordless migration: the four logins cannot log in, read
    /// from `pg_roles`, which every login reads (`pg_authid` is the
    /// superuser's; the test server's login need not be one). Its `rolpassword`
    /// is a mask, so "no password is left" is shown by the refused logins, and
    /// read from `pg_authid` only where the login may.
    fn assert_logins_off(name: &str, ours: &str) {
        use postgres::{Client, NoTls};
        let logins = "rolname in ('spawn_supervisor_' || $1, 'spawn_reader_' || $1,
                              'spawn_human_' || $1, 'spawn_node_gateway_' || $1)";
        let mut admin = Client::connect(ours, NoTls).expect("admin");
        let off: Vec<(String, bool)> = admin
            .query(
                &format!(
                    "select rolname::text, rolcanlogin from pg_roles where {logins} order by 1"
                ),
                &[&name],
            )
            .expect("the logins")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        assert_eq!(
            off,
            [
                (format!("spawn_human_{name}"), false),
                (format!("spawn_node_gateway_{name}"), false),
                (format!("spawn_reader_{name}"), false),
                (format!("spawn_supervisor_{name}"), false),
            ]
        );
        let superuser: bool = admin
            .query_one(
                "select rolsuper from pg_roles where rolname = current_user",
                &[],
            )
            .expect("the test login")
            .get(0);
        if superuser {
            let passwords: i64 = admin
                .query_one(
                    &format!(
                        "select count(*) from pg_authid where {logins} and rolpassword is null"
                    ),
                    &[&name],
                )
                .expect("the passwords")
                .get(0);
            assert_eq!(passwords, 4, "no password is left");
        }
    }

    /// With no owner password (a peer or trust login: nothing in the URL,
    /// so nothing the logins could derive from), a migration turns the
    /// logins off, says so, and removes a password an earlier install set;
    /// a migration with the password turns them on again. Needs
    /// `SPAWN_TEST_DATABASE_URL`; the case gets a database of its own.
    #[test]
    fn a_migration_without_the_owner_password_turns_the_logins_off() {
        use postgres::{Client, NoTls};
        let url = std::env::var("SPAWN_TEST_DATABASE_URL")
            .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let name = format!("spawn_test_{}_{nanos:x}_logins_off", std::process::id());
        let mut admin = Client::connect(&url, NoTls).expect("admin");
        admin
            .batch_execute(&format!("create database {name}"))
            .expect("a database of its own");
        let mut config: postgres::Config = url.parse().expect("parses");
        config.dbname(&name);
        let ours = url
            .rsplit_once('/')
            .map_or(url.clone(), |(base, _)| format!("{base}/{name}"));
        let login = format!("spawn_supervisor_{name}");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let store =
                super::PostgresStore::connect_with_options(&ours, &ConnectOptions::default())
                    .expect("connect");
            store.migrate().expect("migrate with the owner's password");
            let supervisor =
                role_url_with_passfile(&ours, "spawn_supervisor", None).expect("the login's URL");
            assert!(Client::connect(&supervisor, NoTls).is_ok());
            // As an earlier install left it: a fixed password anyone can guess.
            Client::connect(&url, NoTls)
                .expect("admin")
                .batch_execute(&format!("alter role {login} login password '{login}'"))
                .expect("an earlier install's password");
            let mut fixed = config.clone();
            fixed.user(&login).password(&login);
            assert!(fixed.connect(NoTls).is_ok());

            let mut passwordless =
                super::PostgresStore::connect_with_options(&ours, &ConnectOptions::default())
                    .expect("connect");
            passwordless.password = SecretString::default();
            passwordless
                .migrate()
                .expect("migrate without the owner's password");
            assert!(
                fixed.connect(NoTls).is_err(),
                "the earlier password is gone"
            );
            assert!(
                Client::connect(&supervisor, NoTls).is_err(),
                "the derived one too"
            );
            assert_logins_off(&name, &ours);
            // It says so.
            let warnings = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let sink = std::sync::Arc::clone(&warnings);
            let mut owner = config.clone();
            owner.notice_callback(move |notice| {
                if notice.parsed_severity() == Some(postgres::error::Severity::Warning) {
                    sink.lock()
                        .expect("warnings")
                        .push(notice.message().to_string());
                }
            });
            owner
                .connect(NoTls)
                .expect("connect")
                .batch_execute("select spawn_logins_off()")
                .expect("turn them off again");
            let warnings = warnings.lock().expect("warnings").clone();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("no owner password") && warnings[0].contains(&login),
                "{warnings:?}"
            );
            // A migration with the password turns them on again.
            super::PostgresStore::connect_with_options(&ours, &ConnectOptions::default())
                .expect("connect")
                .migrate()
                .expect("migrate with the owner's password");
            assert!(Client::connect(&supervisor, NoTls).is_ok());
            assert!(fixed.connect(NoTls).is_err());
        }));
        let _ = admin.batch_execute(&format!("drop database if exists {name} with (force)"));
        for base in super::LOGINS {
            let _ = admin.batch_execute(&format!("drop role if exists {base}_{name}"));
        }
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn the_migration_lock_lives_in_the_servers_maintenance_database() {
        use super::maintenance_config;
        let config = maintenance_config("postgres://u:p%40ss@db.local:5433/spawn?sslmode=disable")
            .expect("parses");
        assert_eq!(config.get_dbname(), Some("postgres"));
        assert_eq!(config.get_user(), Some("u"));
        assert_eq!(config.get_password(), Some(&b"p@ss"[..]));
        assert_eq!(config.get_ports(), [5433]);
        let socket = maintenance_config("postgres://u@%2Frun%2Fpostgresql/spawn").expect("parses");
        assert_eq!(socket.get_dbname(), Some("postgres"));
        assert_eq!(
            socket.get_hosts(),
            [postgres::config::Host::Unix("/run/postgresql".into())]
        );
        let err =
            maintenance_config("not a url secret_pw").expect_err("invalid url must fail closed");
        assert!(
            !err.to_string().contains("secret_pw"),
            "config error must not leak credentials: {err}"
        );
    }

    #[test]
    fn server_migration_lock_fails_closed_and_retries_boundedly_on_transient_errors() {
        let mut connect_calls = 0u32;
        let bad_url = acquire_server_migration_lock_with::<(), _, _>(
            "not a url super_secret",
            None,
            5,
            |_| {
                connect_calls += 1;
                Ok(())
            },
            |_| {},
        )
        .expect_err("invalid URL must fail closed immediately");
        assert_eq!(connect_calls, 0);
        assert!(!bad_url.to_string().contains("super_secret"));

        let mut ok_calls = 0u32;
        let held = acquire_server_migration_lock_with(
            "postgres://u:pw@127.0.0.1/spawn",
            None,
            5,
            |_| {
                ok_calls += 1;
                Ok(42usize)
            },
            |_| {},
        )
        .expect("immediate lock");
        assert_eq!(ok_calls, 1);
        assert_eq!(held, ServerMigrationLock::Held(42usize));

        let mut retry_calls = 0u32;
        let mut retry_pauses = Vec::new();
        let retried = acquire_server_migration_lock_with(
            "postgres://u:pw@127.0.0.1/spawn",
            None,
            5,
            |_| {
                retry_calls += 1;
                if retry_calls < 3 {
                    Err(LockAttemptFailure::Transient)
                } else {
                    Ok("locked")
                }
            },
            |attempt| retry_pauses.push(attempt),
        )
        .expect("retries transiently");
        assert_eq!(retry_calls, 3);
        assert_eq!(retry_pauses, vec![1, 2]);
        assert_eq!(retried, ServerMigrationLock::Held("locked"));

        let mut exhausted_calls = 0u32;
        let mut exhausted_pauses = Vec::new();
        let exhausted = acquire_server_migration_lock_with::<(), _, _>(
            "postgres://u:pw@127.0.0.1/spawn",
            None,
            4,
            |_| {
                exhausted_calls += 1;
                Err(LockAttemptFailure::Transient)
            },
            |attempt| exhausted_pauses.push(attempt),
        )
        .expect("transient exhaustion yields fallback");
        assert_eq!(exhausted_calls, 4);
        assert_eq!(exhausted_pauses, vec![1, 2, 3]);
        assert_eq!(
            exhausted,
            ServerMigrationLock::Fallback(MigrationLockFallback::TransientlyUnreachable)
        );

        let mut denied_calls = 0u32;
        let denied = acquire_server_migration_lock_with::<(), _, _>(
            "postgres://u:pw@127.0.0.1/spawn",
            None,
            5,
            |_| {
                denied_calls += 1;
                Err(LockAttemptFailure::MaintenanceDbInaccessible)
            },
            |_| panic!("should not retry inaccessible maintenance db"),
        )
        .expect("inaccessible maintenance db yields fallback without retry");
        assert_eq!(denied_calls, 1);
        assert_eq!(
            denied,
            ServerMigrationLock::Fallback(MigrationLockFallback::MaintenanceDbInaccessible)
        );

        let fatal = acquire_server_migration_lock_with::<(), _, _>(
            "postgres://u:pw@127.0.0.1/spawn",
            None,
            5,
            |_| {
                Err(LockAttemptFailure::Fatal(
                    "syntax error (42601)".to_string(),
                ))
            },
            |_| panic!("should not retry fatal SQL error"),
        )
        .expect_err("fatal SQL error must fail closed immediately");
        assert!(fatal.to_string().contains("42601"), "{fatal}");
    }

    #[test]
    fn validated_schema_name_and_scope_enforce_plain_identifiers() {
        let max_len = "a".repeat(MAX_SCHEMA_NAME_BYTES);
        let too_long = "a".repeat(MAX_SCHEMA_NAME_BYTES + 1);
        for good in [
            "spawn_test_1",
            "_private",
            "PublicSchema",
            "a",
            "select",
            max_len.as_str(),
        ] {
            let parsed = ValidatedSchemaName::parse(good).expect(good);
            assert_eq!(parsed.as_str(), good);
            assert_eq!(parsed.quote_ident(), format!("\"{good}\""));
            assert_eq!(
                SchemaScope::isolated(good)
                    .expect(good)
                    .set_search_path_sql(),
                Some(format!("set search_path to \"{good}\""))
            );
        }
        assert_eq!(SchemaScope::Default.schema_name(), None);
        assert_eq!(SchemaScope::Default.set_search_path_sql(), None);
        for bad in [
            "",
            "1abc",
            "a-b",
            "a; drop table x",
            "a b",
            "\"quoted\"",
            too_long.as_str(),
        ] {
            assert!(ValidatedSchemaName::parse(bad).is_err(), "{bad}");
            assert!(SchemaScope::isolated(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn secret_string_and_store_debug_redact_credentials() {
        let secret = SecretString::new("top-secret-pw-991");
        assert_eq!(secret.expose_secret(), "top-secret-pw-991");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        drop(secret);

        let Ok(url) = std::env::var(crate::testing::TEST_DATABASE_URL) else {
            return;
        };
        let schema = crate::testing::TestSchema::new("debug_redact");
        let store = schema.store();
        assert!(matches!(store.schema_scope(), SchemaScope::Isolated(_)));
        let connector = store.connector(std::time::Duration::from_secs(5));
        let store_dbg = format!("{store:?}");
        let conn_dbg = format!("{connector:?}");
        let schema_dbg = format!("{schema:?}");
        assert!(store_dbg.contains("[REDACTED]"), "{store_dbg}");
        assert!(conn_dbg.contains("[REDACTED]"), "{conn_dbg}");
        assert!(schema_dbg.contains("[REDACTED]"), "{schema_dbg}");
        assert!(!store_dbg.contains(&url), "store Debug leaked DB URL");
        assert!(!conn_dbg.contains(&url), "connector Debug leaked DB URL");
        assert!(!schema_dbg.contains(&url), "TestSchema Debug leaked DB URL");
        let pw = super::url_password_with_passfile(&url, None);
        if !pw.is_empty() {
            assert!(
                !store_dbg.contains(pw.expose_secret()),
                "store Debug leaked password"
            );
            assert!(
                !conn_dbg.contains(pw.expose_secret()),
                "connector Debug leaked password"
            );
            assert!(
                !schema_dbg.contains(pw.expose_secret()),
                "TestSchema Debug leaked password"
            );
        }
    }

    #[test]
    fn every_spelling_of_the_owner_password_is_one_password() {
        // As the driver reads it, the one that connects: decoded user info,
        // or a `password=` parameter.
        assert_eq!(url_password("postgres://o:p%40ss@h/db"), "p@ss");
        assert_eq!(url_password("postgres://o@h/db?password=p%40ss"), "p@ss");
        assert_eq!(
            url_password("host=h user=o password=p@ss dbname=db"),
            "p@ss"
        );
        assert_eq!(url_password("postgres://o@h/db"), "");
        assert_eq!(url_password("not a url"), "");
    }

    #[test]
    fn a_login_password_is_salted_per_login_and_derived_slowly() {
        let salt = "ab".repeat(32);
        let password = role_password("owner", &salt, "spawn_reader_db");
        assert_eq!(password.expose_secret().len(), 64);
        assert_eq!(
            password.expose_secret(),
            role_password("owner", &salt, "spawn_reader_db").expose_secret()
        );
        assert_ne!(
            password.expose_secret(),
            role_password("owner", &"cd".repeat(32), "spawn_reader_db").expose_secret()
        );
        assert_ne!(
            password.expose_secret(),
            role_password("owner", &salt, "spawn_supervisor_db").expose_secret()
        );
        assert_ne!(
            password.expose_secret(),
            role_password("other", &salt, "spawn_reader_db").expose_secret()
        );
        // PBKDF2-HMAC-SHA256, checked against Python's hashlib.pbkdf2_hmac
        // ('sha256', b'owner', b'spawn-login-v2\0' + salt + b'\0spawn_reader_db',
        // 600000).hex().
        assert_eq!(
            password.expose_secret(),
            "f4e769b999554a01831a49183a5a9ffe13646043436172744f18a3fed9cc7185"
        );
    }

    #[test]
    fn no_owner_password_means_no_login_url() {
        assert!(
            role_url_with_passfile("postgres://spawn@localhost/spawn", "spawn_reader", None)
                .is_err()
        );
        assert!(
            role_url_with_passfile("host=/run/postgresql dbname=spawn", "spawn_reader", None)
                .is_err()
        );
        assert_eq!(
            login_url(
                "postgres",
                "o:pw@h:1/db?sslmode=disable",
                "spawn_reader_db",
                "secret"
            ),
            Ok("postgres://spawn_reader_db:secret@h:1/db?sslmode=disable".to_string())
        );
        // A password given as a parameter, or an `@` in a parameter, never
        // moves the login elsewhere or keeps the owner's credentials.
        assert_eq!(
            login_url(
                "postgres",
                "o@h:1/db?password=owner&application_name=a@b&user=o",
                "spawn_reader_db",
                "secret"
            ),
            Ok("postgres://spawn_reader_db:secret@h:1/db?application_name=a@b".to_string())
        );
        assert_eq!(
            login_url("postgres", "o:p%40ss@h/db", "spawn_reader_db", "secret"),
            Ok("postgres://spawn_reader_db:secret@h/db".to_string())
        );
    }

    #[test]
    fn explicit_passfile_resolves_url_password_and_connect_options_connects() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "spawn-lib-passfile-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let pf = dir.join("pgpass");
        std::fs::write(&pf, "db.local:5433:spawn_db:spawn_u:passfileSecret!\n").expect("write");
        std::fs::set_permissions(&pf, std::fs::Permissions::from_mode(0o600)).expect("chmod");

        let url = "postgres://spawn_u@db.local:5433/spawn_db";
        assert_eq!(
            super::url_password_with_passfile(url, None).expose_secret(),
            ""
        );
        assert_eq!(
            super::url_password_with_passfile(url, Some(&pf)).expose_secret(),
            "passfileSecret!"
        );

        let opts = super::ConnectOptions {
            passfile: Some(pf.clone()),
            statement_timeout: None,
        };
        assert_eq!(opts.passfile.as_deref(), Some(pf.as_path()));
        assert!(opts.statement_timeout.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn passfile_errors_and_driver_config_errors_fail_closed() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "spawn-lib-badpf-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let pf = dir.join("pgpass");
        std::fs::write(&pf, [0xff, 0xfe, b'\n']).expect("write");
        std::fs::set_permissions(&pf, std::fs::Permissions::from_mode(0o600)).expect("chmod");

        let url = "postgres://spawn_u@127.0.0.1:5432/spawn_db";
        let opts = ConnectOptions {
            passfile: Some(pf.clone()),
            statement_timeout: None,
        };
        let connect_err =
            super::PostgresStore::connect_with_options(url, &opts).expect_err("bad passfile");
        assert!(
            matches!(connect_err, spawn_core::port::StoreError::Backend(ref msg) if msg.contains("invalid passfile")),
            "{connect_err:?}"
        );

        let role_err = role_url_with_passfile(url, "spawn_reader", Some(&pf))
            .expect_err("role_url must propagate passfile read error");
        assert!(role_err.contains("invalid passfile"), "{role_err}");

        let cluster_err = super::cluster_identity_with_passfile(url, Some(&pf))
            .expect_err("cluster identity must propagate passfile read error");
        assert!(
            matches!(cluster_err, spawn_core::port::StoreError::Backend(ref msg) if msg.contains("invalid passfile")),
            "{cluster_err:?}"
        );

        let probe_err = super::parallel_query_probe_with_passfile(
            url,
            std::time::Duration::from_secs(1),
            Some(&pf),
        )
        .expect_err("probe must fail on bad passfile");
        assert!(
            probe_err.error.contains("invalid passfile"),
            "{probe_err:?}"
        );

        let mut attempts = 0u32;
        let lock_err = acquire_server_migration_lock_with::<(), _, _>(
            url,
            Some(&pf),
            5,
            |_| {
                attempts += 1;
                Ok(())
            },
            |_| panic!("bad passfile must not retry"),
        )
        .expect_err("lock must fail closed on undecodable passfile");
        assert_eq!(attempts, 0);
        assert!(
            matches!(lock_err, spawn_core::port::StoreError::Backend(ref msg) if msg.contains("invalid passfile")),
            "{lock_err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Kind::Config from tokio-postgres must fail closed rather than look Transient / Unreachable.
        let cfg_err = postgres::Config::new()
            .connect(postgres::NoTls)
            .err()
            .expect("empty postgres::Config yields Kind::Config");
        assert!(
            matches!(
                super::classify_maintenance_connect_error(&cfg_err),
                LockAttemptFailure::Fatal(ref msg) if msg.contains("invalid configuration")
            ),
            "{}",
            cfg_err
        );
        assert!(
            matches!(
                super::classify_lock_query_error(&cfg_err),
                LockAttemptFailure::Fatal(ref msg) if msg.contains("invalid configuration")
            ),
            "{}",
            cfg_err
        );
        assert!(
            matches!(
                super::backend(&cfg_err),
                spawn_core::port::StoreError::Backend(ref msg) if msg.contains("invalid configuration")
            ),
            "{:?}",
            super::backend(&cfg_err)
        );
    }

    #[test]
    fn server_migration_lock_treats_sqlstate_55000_as_inaccessible_maintenance_db() {
        struct DropDb {
            admin: postgres::Client,
            name: String,
        }
        impl Drop for DropDb {
            fn drop(&mut self) {
                let _ = self.admin.batch_execute(&format!(
                    "drop database if exists {}",
                    super::quote_pg_ident(&self.name)
                ));
            }
        }

        let Ok(url) = std::env::var(crate::testing::TEST_DATABASE_URL) else {
            return;
        };
        let config =
            crate::passfile::config(&url, crate::testing::test_passfile().as_deref()).expect("cfg");
        let mut admin = config.connect(postgres::NoTls).expect("connect");
        let locked_db = format!(
            "spawn_maint_55000_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        admin
            .batch_execute(&format!(
                "create database {} allow_connections = false",
                super::quote_pg_ident(&locked_db)
            ))
            .expect("create closed db");

        let _guard = DropDb {
            admin,
            name: locked_db.clone(),
        };

        match super::server_migration_lock_in(
            &url,
            &locked_db,
            crate::testing::test_passfile().as_deref(),
        ) {
            Ok(ServerMigrationLock::Fallback(fallback)) => {
                assert_eq!(fallback, MigrationLockFallback::MaintenanceDbInaccessible);
            }
            Ok(ServerMigrationLock::Held(_)) => {
                panic!("unexpectedly acquired lock on allow_connections=false database");
            }
            Err(error) => panic!("SQLSTATE 55000 must fall back, not fail: {error:?}"),
        }
        let _ = config.get_dbname();
    }

    #[test]
    fn connect_in_schema_preserves_mixed_case_and_reserved_keyword_identifiers() {
        struct SchemaDrop {
            url: String,
            names: Vec<String>,
        }
        impl Drop for SchemaDrop {
            fn drop(&mut self) {
                if let Ok(mut client) =
                    crate::passfile::config(&self.url, crate::testing::test_passfile().as_deref())
                        .and_then(|c| {
                            c.connect(postgres::NoTls)
                                .map_err(crate::passfile::PassfileConfigError::InvalidUrl)
                        })
                {
                    for name in &self.names {
                        let _ = client.batch_execute(&format!(
                            "drop schema if exists {} cascade",
                            super::quote_pg_ident(name)
                        ));
                    }
                }
            }
        }

        let Ok(url) = std::env::var(crate::testing::TEST_DATABASE_URL) else {
            return;
        };
        let schema_63 = format!("s{}_{}", std::process::id(), "k".repeat(60))
            .chars()
            .take(MAX_SCHEMA_NAME_BYTES)
            .collect::<String>();
        let schema_64 = format!("{schema_63}x");
        assert!(
            super::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema_64,
                &crate::testing::test_connect_options(),
            )
            .is_err(),
            "64-byte schema name must be rejected before connecting"
        );

        let mixed = format!("CaseProbe_{}", std::process::id());
        let keyword = "select".to_string();

        let _cleanup = SchemaDrop {
            url: url.clone(),
            names: vec![mixed.clone(), keyword.clone(), schema_63.clone()],
        };

        for candidate in [&mixed, &keyword, &schema_63] {
            let store = super::PostgresStore::connect_in_schema_with_options(
                &url,
                candidate,
                &crate::testing::test_connect_options(),
            )
            .expect("connect_in_schema");
            let current: String = store
                .lock()
                .query_one("select current_schema()::text", &[])
                .expect("current_schema")
                .get(0);
            assert_eq!(current, *candidate);

            let fresh = store.new_connection().expect("new_connection");
            let fresh_current: String = fresh
                .lock()
                .query_one("select current_schema()::text", &[])
                .expect("fresh current_schema")
                .get(0);
            assert_eq!(fresh_current, *candidate);

            let pooled = store
                .connector(std::time::Duration::from_secs(5))
                .connect()
                .expect("connector connect");
            let pooled_current: String = pooled
                .lock()
                .query_one("select current_schema()::text", &[])
                .expect("connector current_schema")
                .get(0);
            assert_eq!(pooled_current, *candidate);
        }
    }

    #[test]
    fn refused_connection_maps_to_transient_and_unreachable() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        let err = postgres::Config::new()
            .host("127.0.0.1")
            .port(port)
            .user("spawn")
            .dbname("spawn")
            .connect(postgres::NoTls)
            .err()
            .expect("connection to dropped listener must fail");
        assert!(super::is_transient_driver_error(&err), "{err}");
        assert!(
            matches!(
                super::backend(&err),
                spawn_core::port::StoreError::Unreachable(_)
            ),
            "{:?}",
            super::backend(&err)
        );
        assert!(
            matches!(
                super::classify_maintenance_connect_error(&err),
                LockAttemptFailure::Transient
            ),
            "{err}"
        );
    }
}
