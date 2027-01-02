//! PostgreSQL adapters for Spawn's event log, command queue, missions, and node ledger.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::sync::{Arc, Mutex, MutexGuard};

use postgres::types::ToSql;
use postgres::{Client, NoTls, Row};
use spawn_core::port::StoreError;

macro_rules! pg_methods {
    ($(
        $(#[$meta:meta])*
        $vis:vis fn $name:ident(&self $(, $arg:ident : $ty:ty)* $(,)?) -> Result<$ret:ty, StoreError> {
            $helper:ident($sql:expr $(, $($param:expr),* $(,)?)?)
        }
    )*) => {
        $(
            $(#[$meta])*
            $vis fn $name(&self $(, $arg : $ty)*) -> Result<$ret, StoreError> {
                self.$helper($sql, &[$($($param),*)?])
            }
        )*
    };
}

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

pub(crate) const WATERMARK_RACE_ATTEMPTS: usize = 16;

macro_rules! commit_watermark_cte {
    () => {
        "snap as materialized (
  select pg_current_snapshot() as s,
         (select oid from pg_database where datname = current_database()) as db_oid,
         (select relnamespace from pg_class where oid = 'spawn_events'::regclass) as ns_oid
), locks as materialized (
  select l.pid, l.locktype, l.mode, l.granted, l.database, l.relation, l.classid, l.objid, l.objsubid, l.transactionid, l.virtualtransaction
    from snap, pg_locks l
   where pg_snapshot_xmin(snap.s) < pg_snapshot_xmax(snap.s)
     and ((l.locktype = 'transactionid' and l.mode = 'ExclusiveLock' and l.granted)
          or (l.locktype = 'relation' and l.mode <> 'AccessShareLock')
          or (l.locktype = 'advisory' and l.database = snap.db_oid and l.classid = 1399957400::oid and l.objsubid = 2))
), xip as materialized (
  select x, (select tl.virtualtransaction from locks tl
              where tl.locktype = 'transactionid'
                and tl.transactionid = ((x::text::numeric % 4294967296)::bigint::text)::xid limit 1) as vtx,
         (select tl.pid from locks tl
           where tl.locktype = 'transactionid'
             and tl.transactionid = ((x::text::numeric % 4294967296)::bigint::text)::xid limit 1) as pid
    from snap, lateral pg_snapshot_xip(snap.s) as x
   where pg_snapshot_xmin(snap.s) < pg_snapshot_xmax(snap.s)
), elsewhere as materialized (
  select a.pid from snap, pg_stat_activity a
   where pg_snapshot_xmin(snap.s) < pg_snapshot_xmax(snap.s)
     and a.datname is not null and a.datname <> current_database()
), wm as materialized (
  select case when pg_snapshot_xmin(snap.s) = pg_snapshot_xmax(snap.s) then pg_snapshot_xmax(snap.s)
    else coalesce((select min(xip.x) from xip, snap
      where not exists (select 1 from elsewhere e where e.pid = xip.pid)
        and (xip.vtx is null
         or exists (select 1 from locks rl join pg_class c on c.oid = rl.relation
                     where rl.virtualtransaction = xip.vtx and rl.locktype = 'relation'
                       and rl.database = snap.db_oid and c.relnamespace = snap.ns_oid)
         or exists (select 1 from locks al
                     where al.virtualtransaction = xip.vtx and al.locktype = 'advisory'
                       and al.database = snap.db_oid and al.classid = 1399957400::oid and al.objsubid = 2 and al.objid = snap.ns_oid)
         or not exists (select 1 from locks rl
                         left join pg_class c on rl.locktype = 'relation' and rl.database = snap.db_oid and c.oid = rl.relation
                         left join pg_namespace n on n.oid = c.relnamespace
                        where rl.virtualtransaction = xip.vtx and rl.granted
                          and ((rl.locktype = 'relation' and rl.database is not null and rl.database <> 0::oid and rl.database <> snap.db_oid)
                               or (rl.locktype = 'relation' and rl.database = 0::oid and rl.relation = 'pg_database'::regclass
                                   and rl.mode in ('RowExclusiveLock', 'ShareUpdateExclusiveLock', 'ExclusiveLock', 'AccessExclusiveLock'))
                               or (rl.locktype = 'relation' and rl.database = snap.db_oid and c.oid is not null
                                   and c.relnamespace <> snap.ns_oid and n.nspname not in ('pg_catalog', 'information_schema')
                                   and left(n.nspname, 8) <> 'pg_temp_' and left(n.nspname, 14) <> 'pg_toast_temp_')
                               or (rl.locktype = 'advisory' and rl.database = snap.db_oid and rl.classid = 1399957400::oid
                                   and rl.objsubid = 2 and rl.objid <> snap.ns_oid and rl.mode = 'ExclusiveLock'))))),
      pg_snapshot_xmax(snap.s)) end as safe_xid,
    (pg_snapshot_xmin(snap.s) < pg_snapshot_xmax(snap.s) and exists (select 1 from xip where vtx is null)) as wm_raced
  from snap)"
    };
}

mod acks;
mod activity;
mod admission;
mod agent_queue;
mod alerts;
mod attention_triage;
mod automations;
mod checkpoints;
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
mod deliverables;
mod delivery_outcome;
mod device_tokens;
mod event_log;
mod experience;
mod features;
mod fleet;
mod fold_snapshots;
mod follow_ups;
mod gateway;
pub mod gc;
mod grading;
mod host;
mod migrate_fingerprint;
mod missions;
mod model_prices;
mod nodes;
mod passfile;
pub mod provenance;
mod push;
mod push_events;
mod raw_sessions;
mod recovery;
mod remote_jobs;
mod replay_cache;
mod row;
mod scorecard;
mod sessions;
pub mod swe_dataset;
pub mod swe_redact;
mod task_recovery;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod verifications;
mod wake;
mod watermark;

pub use acks::{AckRecord, ReportAnswer};
pub use activity::ObservedEventRow;
pub use admission::{
    BudgetAccountSummary, BudgetAccountUpsert, BudgetReserveOutcome, BudgetReserveRequest,
    DispatchAuditEntry, DispatchAuditRecord, DispatchFenceClaimRequest, GrantIssueParams,
    OutboundMarkOutcome,
};
pub use agent_queue::{AgentQueueEnqueueParams, AgentQueueError, AgentQueueKeyMatch};
pub use attention_triage::{
    MAX_SNOOZE_MS, MAX_TRIAGE_TARGET_BYTES, TriageApplied, TriageMark, TriageMarks, TriageSet,
    TriageTo,
};
pub use automations::{
    AdmitRunOutcome, AdmitRunRequest, AutomationRecord, AutomationRunRecord, CompleteRunRequest,
    RunDispatchMode,
};
pub use checkpoints::{
    HandoffAuthFacts, HandoffTargetNodeFacts, TaskActiveRemoteJob, TaskCheckpointEntry,
    TaskCheckpointView,
};
pub use control_mask::stored_text as control_stored_text;
pub use coord::credential_free;
pub use coord_assign::{Assignment, Contracted, ObjectiveAssignment};
pub use coord_drift::{DriftTarget, PendingDrift};
pub use coord_read::{
    AgentHandoffs, BundleSource, BundleTotals, ContextRecord, HeldContract, TaskAcceptanceEvidence,
    TaskChainEvidence, TaskMerge, TaskSigningContext, evidence_record_digest,
};
pub use cost::{
    ArchiveCounted, ArchiveFile, ArchiveState, ArchivedMessage, BillImportResult,
    BillRollbackResult, CostWatermark, ReconciliationQuery,
};
pub use d6_refs::{
    DbIdentity, RefKind, RefLogRow, RefRow, SnapshotRecordRow, SnapshotRow, SnapshotState,
};
pub use deliverables::{
    DeliverableMediaBlob, DeliverableMediaInput, DeliverableMediaMeta, MAX_DELIVERABLE_MEDIA_BYTES,
};
pub use delivery_outcome::{DELIVERY_COVERAGE_TARGET, SIGNAL_LIMITATIONS};
pub use device_tokens::{
    CreateDeviceTokenParams, DeviceTokenError, DeviceTokenRecord, DeviceTokenRole,
    MAX_DEVICE_LABEL_CHARS, MAX_DEVICE_UA_CHARS, sanitize_user_agent, validate_device_id,
    validate_device_label, validate_token_hash,
};
pub use features::FeatureRuntimeProbe;
pub use follow_ups::FollowUpRow;
pub use gateway::{
    HumanInput, HumanKey, HumanMaster, HumanPause, HumanResume, HumanTask, HumanWrite,
    MAX_MASTER_KEY_BYTES, MasterMessageMode, MoveRefusal,
};
pub use gc::{ActiveRemoteJobRefs, GcNodeSweep, GcPolicy, GcSweepOutcome, NoticePruneOutcome};
pub use grading::{
    EvalFunnelSample, EvalGateEvent, EvalReviewRejection, GradingEvalTelemetry, RoutedTask,
    TaskFriction,
};
pub use host::{
    DatabaseIdentity, HostLocality, LibpqDefaults, RemoteHost, database_identity_with_defaults,
    test_database_size_with_passfile, test_schemas_with_passfile,
};
pub use missions::SourceMovedEdge;
pub use missions::{
    ActivityEvent, ControlRecordStream, LandingHold, PushRequest, ResidentToKeep, ReviewAttribution,
};
pub use model_prices::ModelPrice;
pub use nodes::StoreConnector;
pub use passfile::resolve_passfile_path;
pub use provenance::{
    ProvAttributionSource, ProvBlastRadiusNode, ProvBoundary, ProvChangeInput, ProvChangeKind,
    ProvChangeRecord, ProvDirection, ProvEdgeInput, ProvEdgeKind, ProvEdgeRecord, ProvEntryClass,
    ProvEntryInput, ProvEntryRecord, ProvLink,
};
pub use push::PushStatus;
pub use push_events::{PushClaim, PushEvent};
pub use raw_sessions::{
    RawSessionBucketCount, RawSessionFilter, RawSessionSegmentRow, RawSessionSummaryFilter,
    RawSessionSummaryRow, RawSessionTotals,
};
pub use remote_jobs::{
    Committed, DEFAULT_NODE_GRACE_MS, DEFAULT_NODE_LEASE_TTL_MS, DEFAULT_NODE_LOST_MS,
    DeliveryFence, FaultNext, FaultOutcome, FaultStrike, GateDegradationRow, GateTmpfsSample,
    HeldReturn, MAX_NODE_FAILOVER_MS, MAX_TERMINAL_JOB_RETRIES, MIN_NODE_GRACE_MS,
    MIN_NODE_LEASE_TTL_MS, MIN_NODE_LOST_MS, NodeAction, NodeBeatCheck, NodeDisk, NodeDiskRole,
    NodeEnroll, NodeFailoverPolicy, NodeGateToolchain, NodeGateToolchainAsset,
    NodeGateToolchainBackoff, NodeGateToolchainBeat, NodeGateToolchainReason,
    NodeGateToolchainState, NodeLocalQuota, NodeOutage, NodeRelease, NodeReturn, NodeStatus,
    NodeUpgrade, NodeUpgradeReason, NodeUpgradeState, NodeV1, Publication, RemoteAgentCompleted,
    RemoteAgentRevision, RemoteCheckpointRow, RemoteDeliveryFence, RemoteJob, RemoteJobKind,
    RemoteJobProgress, RemoteJobResult, RemoteJobSpec, RemoteJobState, RemotePlacementTask,
    RemoteReportRefusedOutcome, Reservation, ResultPreflight, ReturnState, ReturnWriter,
    RevisionPriorJob, SweepOutcome, TerminalRetryGate, terminal_job_backoff_ms,
};
pub use replay_cache::{MemoryReplayCache, ReplayCache, ReplayPath};
pub use row::RETIRED_EVENTS;
pub use sessions::{
    ExecutionRow, Freshness, LivenessFacts, LogEntry, NativeSessionBinding, OpenTool,
    SessionCommandState, SessionLatest, SessionState, TimelineEntry,
};
pub use task_recovery::{ScheduledRecoveryTask, UsageReportFault};
pub use wake::{
    COST_CHANNEL, CommittedWatermark, HEAR_BATCH_MAX, Hear, IntegrateWatermark, Listener,
    LoopWatermarks,
};
pub use watermark::ServeWatermark;

/// Schema installed by [`PostgresStore::migrate`].
pub const SCHEMA: &str = concat!(
    include_str!("../sql/schema.sql"),
    "\n",
    include_str!("../sql/agent_queue.sql"),
    "\n",
    include_str!("../sql/auto_gc.sql"),
    "\n",
    include_str!("../sql/device_tokens.sql"),
    "\n",
    include_str!("../sql/follow_ups.sql"),
    "\n",
    include_str!("../sql/roles_and_grants.sql"),
    "\n",
    include_str!("../sql/attention_triage.sql"),
    "\n",
    include_str!("../sql/alert_resolve.sql"),
    "\n",
    include_str!("../sql/automations.sql"),
    "\n",
    include_str!("../sql/checkpoints.sql"),
    "\n",
    include_str!("../sql/cost_reconcile.sql"),
    "\n",
    include_str!("../sql/feature_ttl.sql"),
    "\n",
    include_str!("../sql/push.sql"),
    "\n",
    include_str!("../sql/push_events.sql"),
);

/// Dispatch admission, budget reservation, and audit schema installed after [`SCHEMA`].
pub const ADMISSION_SCHEMA: &str = include_str!("../sql/admission.sql");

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

fn config_password(config: &postgres::Config) -> SecretString {
    config
        .get_password()
        .map(|bytes| SecretString::new(String::from_utf8_lossy(bytes)))
        .unwrap_or_default()
}

fn backend(error: &postgres::Error) -> StoreError {
    if let Some(db) = error.as_db_error() {
        let code = db.code();
        let message = db.message();
        return match code {
            &postgres::error::SqlState::INSUFFICIENT_PRIVILEGE
            | &postgres::error::SqlState::EXCLUSION_VIOLATION => {
                StoreError::Rejected(format!("{message} ({})", code.code()))
            }
            &postgres::error::SqlState::ADMIN_SHUTDOWN
            | &postgres::error::SqlState::CRASH_SHUTDOWN
            | &postgres::error::SqlState::CANNOT_CONNECT_NOW => {
                StoreError::Unreachable(message.to_string())
            }
            _ => backend_failure(message, code.code(), db.detail().unwrap_or("")),
        };
    }
    if is_transient_driver_error(error) {
        StoreError::Unreachable(error.to_string())
    } else {
        StoreError::Backend(non_db_driver_message(error))
    }
}

/// Flatten a PostgreSQL error with its real SQLSTATE: deadlock and
/// serialization failures keep the code structurally on the error so retry
/// classification never parses user data echoed into the message.
fn backend_failure(message: &str, code: &str, detail: &str) -> StoreError {
    let rendered = format!("{message} ({code}) {detail}");
    if concurrency_sqlstate(code) {
        StoreError::BackendRetry {
            message: rendered,
            sqlstate: code.to_string(),
        }
    } else {
        StoreError::Backend(rendered)
    }
}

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
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        let cap = bytes.capacity();
        bytes.resize(cap, 0);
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

pub(crate) const MAX_SCHEMA_NAME_BYTES: usize = 63;

/// Validated unquoted PostgreSQL schema identifier (`[A-Za-z_][A-Za-z0-9_]*`, <= 63 bytes).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ValidatedSchemaName(String);

impl ValidatedSchemaName {
    /// Validate and construct a plain schema identifier.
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

/// One mission's feature-map snapshot stored in `mission_feature_maps`
/// (kept here, beside [`PostgresStore`], so its sync callers depend only on the store).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeatureMapUpsert<'a> {
    /// Owning mission id.
    pub mission: i64,
    /// Source head the snapshot was taken at.
    pub head: &'a str,
    /// Registry path inside the source.
    pub path: &'a str,
    /// Registry text, if present at `head`.
    pub registry: Option<&'a str>,
    /// Coverage counts.
    pub counts: &'a serde_json::Value,
    /// Whether the map is clean (resets sync attempts).
    pub clean: bool,
    /// Backlog snapshot, if the mission has one.
    pub backlog: Option<&'a serde_json::Value>,
}

/// PostgreSQL store.
pub struct PostgresStore {
    client: Arc<Mutex<Client>>,
    workers: Arc<Mutex<std::collections::HashMap<String, spawn_core::port::BridgeShard>>>,
    password: SecretString,
    url: SecretString,
    options: Box<ConnectOptions>,
    statements: Mutex<Statements>,
    schema: SchemaScope,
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

pub(crate) const LOGINS: [&str; 4] = [
    "spawn_supervisor",
    "spawn_reader",
    "spawn_human",
    remote_jobs::GATEWAY_LOGIN,
];

impl PostgresStore {
    /// Connect to the database in `url` using explicit boundary [`ConnectOptions`].
    pub fn connect_with_options(url: &str, options: &ConnectOptions) -> Result<Self, StoreError> {
        let config = session_config(url, options)?;
        let password = config_password(&config);
        let client = config.connect(NoTls).map_err(|error| backend(&error))?;
        Ok(Self {
            client: Arc::new(Mutex::new(client)),
            workers: Arc::new(Mutex::new(std::collections::HashMap::new())),
            password,
            url: SecretString::new(url),
            options: Box::new(options.clone()),
            statements: Mutex::new(Statements::default()),
            schema: SchemaScope::Default,
        })
    }

    /// Whether this store operates on the default `search_path` or a validated isolated schema.
    #[must_use]
    pub const fn schema_scope(&self) -> &SchemaScope {
        &self.schema
    }

    /// Connect and move this session into `schema`, creating it when absent.
    pub fn connect_in_schema_with_options(
        url: &str,
        schema: &str,
        options: &ConnectOptions,
    ) -> Result<Self, StoreError> {
        let validated = ValidatedSchemaName::parse(schema)?;
        let mut store = Self::connect_with_options(url, options)?;
        enter_schema(&mut store.lock(), &validated)?;
        store.schema = SchemaScope::Isolated(validated);
        store.migrate_isolated()?;
        Ok(store)
    }

    fn lock(&self) -> MutexGuard<'_, Client> {
        self.client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Open a new session in place of this store's and re-acquire owned Bridge worker locks.
    pub fn reconnect(&self) -> Result<(), StoreError> {
        self.put_session(self.open_session()?)
    }

    fn open_session(&self) -> Result<Client, StoreError> {
        session_config(self.url.expose_secret(), &self.options)
            .and_then(|config| config.connect(NoTls).map_err(|error| backend(&error)))
            .map_err(|error| error.during("reconnect: connect"))
    }

    fn put_session(&self, fresh: Client) -> Result<(), StoreError> {
        let mut client = self.lock();
        let workers = self
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for worker in workers.keys() {
            if let Err(error) = command_queue::let_worker_go(&mut client, worker) {
                eprintln!("spawn: {}", error.during("reconnect"));
            }
        }
        drop(std::mem::replace(&mut *client, fresh));
        self.statements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .clear();
        if let Some(schema) = self.schema.schema_name() {
            enter_schema(&mut client, schema)
                .map_err(|error| error.during("reconnect: enter the schema"))?;
        }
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

    /// Open a dedicated connection in this store's schema without migrating.
    pub fn new_connection(&self) -> Result<PostgresStore, StoreError> {
        let (target_schema, resolved_scope) = match &self.schema {
            SchemaScope::Isolated(schema) => {
                (schema.clone(), SchemaScope::Isolated(schema.clone()))
            }
            SchemaScope::Default => {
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
        store
            .lock()
            .batch_execute(&format!(
                "set search_path to {}",
                target_schema.quote_ident()
            ))
            .map_err(|error| backend(&error))?;
        store.schema = resolved_scope;
        Ok(store)
    }

    // Only isolated schemas may reuse database-wide logins. Bootstrap and repair
    // still run under both migration locks on a separate connection.
    fn migrate_isolated(&self) -> Result<(), StoreError> {
        let ready = {
            let mut client = self.lock();
            db_logins_ready(&mut client, !self.password.is_empty())?
        };
        if !ready {
            return self.migrate();
        }
        self.apply_isolated_schema(None)
    }

    /// Apply the schema parts and per-schema indexes on the store's own
    /// connection without the cluster migration locks. `enter` pins the
    /// connection to a validated schema first (the explicit-scope entry
    /// point already did so; search-path URLs pass the detected schema).
    fn apply_isolated_schema(&self, enter: Option<&ValidatedSchemaName>) -> Result<(), StoreError> {
        let mut client = self.lock();
        if let Some(schema) = enter {
            enter_schema(&mut client, schema)?;
        }
        retry_lost_race(|| {
            let mut transaction = client.transaction()?;
            transaction.batch_execute(&migration_lock_timeout_sql())?;
            transaction.batch_execute(SCHEMA)?;
            transaction.batch_execute(ADMISSION_SCHEMA)?;
            migrate_fingerprint::ensure_table(&mut transaction)?;
            Self::isolated_indexes(&mut transaction)?;
            transaction.commit()
        })
        .map_err(|error| backend(&error))
    }

    /// Detect an ephemeral `spawn_test_*` schema carried by the connection's
    /// `search_path` startup option (the test/e2e `options=-csearch_path=<schema>`
    /// seam). Production schemas (whether `public` or a custom non-`public`
    /// schema) and anything ambiguous stay on `migrate_locked()`.
    fn detect_search_path_schema(&self) -> Result<Option<ValidatedSchemaName>, StoreError> {
        let mut client = self.lock();
        let setting: String = client
            .query_one("show search_path", &[])
            .map(|row| row.get(0))
            .map_err(|error| backend(&error))?;
        Ok(test_schema_from_search_path(&setting))
    }

    /// Migrate an ephemeral `spawn_test_*` schema URL (search_path option).
    /// Once the database logins are provisioned, schema DDL runs on the
    /// lock-free isolated path so parallel test schemas migrate concurrently.
    /// Production and custom non-test schemas never enter this path. The first
    /// migrator bootstraps the cluster-wide roles under both locks; waiters
    /// re-check readiness after acquiring the server lock and then release it
    /// before their own schema apply.
    fn migrate_search_path_schema(
        &self,
        schema: &ValidatedSchemaName,
        maintenance_db: &str,
    ) -> Result<(), StoreError> {
        let expect_login = !self.password.is_empty();
        let ready = {
            let mut client = self.lock();
            db_logins_ready(&mut client, expect_login)?
        };
        if ready {
            return self.apply_isolated_schema(Some(schema));
        }
        let server = server_migration_lock_in(
            self.url.expose_secret(),
            maintenance_db,
            self.options.passfile.as_deref(),
        )?;
        let mut database = DatabaseMigrationLock::take(self)?;
        let ready = db_logins_ready(database.client_mut(), expect_login)?;
        if ready {
            // The holder committed the shared logins while we waited. Release
            // both migration locks before applying this schema so concurrent
            // schema migrations do not queue on them.
            let released = database.release();
            if let ServerMigrationLock::Held(client) = server {
                let _ = client.close();
            }
            released?;
            return self.apply_isolated_schema(Some(schema));
        }
        let entered = enter_schema(database.client_mut(), schema);
        let migrated = entered
            .and_then(|()| self.migrate_schema(database.client_mut()))
            .and_then(|()| Self::node_index(database.client_mut()))
            .and_then(|()| Self::remote_execution_index(database.client_mut()))
            .and_then(|()| Self::dispatch_watermark_index(database.client_mut()))
            .and_then(|()| Self::control_record_task_index(database.client_mut()));
        let released = database.release();
        if let ServerMigrationLock::Held(client) = server {
            let _ = client.close();
        }
        migrated.and(released)
    }

    /// Install or refresh the schema and set derived login passwords.
    pub fn migrate(&self) -> Result<(), StoreError> {
        self.migrate_in("postgres")
    }

    pub(crate) fn migrate_in(&self, maintenance_db: &str) -> Result<(), StoreError> {
        // Only ephemeral `spawn_test_*` schemas supplied via the URL's
        // `search_path` option take the concurrent fast path once database
        // logins exist. All production/custom schemas stay on
        // `migrate_locked()` so password rotation and concurrent index builds
        // are never skipped outside tests.
        if matches!(self.schema, SchemaScope::Default)
            && let Some(schema) = self.detect_search_path_schema()?
        {
            return self.migrate_search_path_schema(&schema, maintenance_db);
        }
        self.migrate_locked(maintenance_db)
    }

    fn migrate_locked(&self, maintenance_db: &str) -> Result<(), StoreError> {
        if migrate_fingerprint::is_current(&self.schema, &mut self.lock(), &self.password)? {
            return Ok(());
        }
        let server = server_migration_lock_in(
            self.url.expose_secret(),
            maintenance_db,
            self.options.passfile.as_deref(),
        )?;
        let mut database = DatabaseMigrationLock::take(self)?;
        let db = database.client_mut();
        let entered = match &self.schema {
            SchemaScope::Isolated(schema) => enter_schema(db, schema),
            SchemaScope::Default => Ok(()),
        };
        let migrated = entered.and_then(|()| migrate_fingerprint::migrate_if_stale(self, db));
        let released = database.release();
        if let ServerMigrationLock::Held(client) = server {
            let _ = client.close();
        }
        migrated.and(released)
    }

    pub(crate) fn migrate_schema(&self, client: &mut Client) -> Result<(), StoreError> {
        retry_lost_race(|| self.migrate_once(client)).map_err(|error| backend(&error))
    }

    fn migrate_once(&self, client: &mut Client) -> Result<(), postgres::Error> {
        let mut transaction = client.transaction()?;
        // Fail a DDL lock wait fast (55P03) so `retry_lost_race` can back off
        // and retry instead of deadlocking against a fleet reader. `SET LOCAL`
        // is rolled back with the transaction, so it never leaks onto the
        // store's shared session.
        transaction.batch_execute(&migration_lock_timeout_sql())?;
        transaction.batch_execute(SCHEMA)?;
        transaction.batch_execute(ADMISSION_SCHEMA)?;
        if self.password.is_empty() {
            transaction.batch_execute("select spawn_logins_off()")?;
            remote_jobs::gateway_login_off(&mut transaction)?;
        } else {
            let mut derived_inputs = Vec::with_capacity(LOGINS.len());
            for base in LOGINS {
                if let Some(pair) = login_row(&mut transaction, base)? {
                    derived_inputs.push(pair);
                }
            }
            let owner_password = self.password.expose_secret();
            let verifiers = parallel_map(derived_inputs, |(role, salt)| {
                let password = role_password(owner_password, &salt, &role);
                let verifier =
                    postgres_protocol::password::scram_sha_256(password.expose_secret().as_bytes());
                (role, SecretString::new(verifier))
            });
            for (role, verifier) in verifiers {
                transaction.batch_execute(&format!(
                    "alter role \"{role}\" with login password '{}'",
                    verifier.expose_secret()
                ))?;
            }
        }
        remote_jobs::gateway_login_timeouts(&mut transaction)?;
        migrate_fingerprint::record(&mut transaction, &self.password)?;
        transaction.commit()
    }
}

const MIGRATION_LOCK_KEY: i64 = 1_399_957_400;
const DATABASE_MIGRATION_LOCK_KEY: i64 = 1_399_957_406;
const MIGRATION_LOCK_WAIT: std::time::Duration = std::time::Duration::from_mins(10);
const LOCK_PAUSES: (std::time::Duration, std::time::Duration) = (
    std::time::Duration::from_millis(25),
    std::time::Duration::from_millis(200),
);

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

    fn client_mut(&mut self) -> &mut Client {
        self.client
            .as_mut()
            .expect("migration client live until release")
    }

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

const SERVER_LOCK_ATTEMPTS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MigrationLockFallback {
    MaintenanceDbInaccessible,
    TransientlyUnreachable,
}

#[derive(Debug, PartialEq, Eq)]
enum ServerMigrationLock<C = Client> {
    Held(C),
    Fallback(MigrationLockFallback),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LockAttemptFailure {
    Transient,
    MaintenanceDbInaccessible,
    Fatal(String),
}

pub(crate) fn parallel_map<T: Send, U: Send>(items: Vec<T>, f: impl Fn(T) -> U + Sync) -> Vec<U> {
    if items.len() < 2 {
        return items.into_iter().map(f).collect();
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .into_iter()
            .map(|item| {
                let f = &f;
                scope.spawn(move || f(item))
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

fn classify_lock_error(error: &postgres::Error, allow_inaccessible: bool) -> LockAttemptFailure {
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
        | &SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE
            if allow_inaccessible =>
        {
            LockAttemptFailure::MaintenanceDbInaccessible
        }
        &SqlState::TOO_MANY_CONNECTIONS if allow_inaccessible => LockAttemptFailure::Transient,
        &SqlState::ADMIN_SHUTDOWN | &SqlState::CRASH_SHUTDOWN | &SqlState::CANNOT_CONNECT_NOW => {
            LockAttemptFailure::Transient
        }
        _ => LockAttemptFailure::Fatal(format!("{} ({})", db.message(), db.code().code())),
    }
}

fn classify_maintenance_connect_error(error: &postgres::Error) -> LockAttemptFailure {
    classify_lock_error(error, true)
}

fn classify_lock_query_error(error: &postgres::Error) -> LockAttemptFailure {
    classify_lock_error(error, false)
}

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

pub(crate) fn db_logins_ready(client: &mut Client, expect_login: bool) -> Result<bool, StoreError> {
    let timeouts = remote_jobs::GATEWAY_TIMEOUTS.map(|(key, value)| format!("{key}={value}"));
    // A fresh schema has no spawn_login_role() yet. Match its naming rule and
    // require direct CONNECT grants (PUBLIC access would mask a missing grant).
    client.query_one(
        "with db as (select datname::text d, datacl from pg_database where datname = current_database())
         select count(*) = cardinality($1::text[])
            and not exists (select from pg_roles where rolname = 'spawn_terminal' and rolcanlogin)
         from db cross join unnest($1::text[]) base
         join pg_roles r on r.rolname = case
            when d ~ '^[a-z0-9_]+$' and length(base) + 1 + length(d) <= 63 then base || '_' || d
            else left(base || '_' || regexp_replace(lower(d), '[^a-z0-9_]+', '_', 'g'), 54)
                 || '_' || left(md5(d), 8) end
         where r.rolcanlogin = $2
           and shobj_description(r.oid, 'pg_authid') ~ '^spawn login salt [0-9a-f]{64}$'
           and exists (select from aclexplode(datacl) where grantee = r.oid and privilege_type = 'CONNECT')
           and (base <> $3 or r.rolconfig @> $4::text[])",
        &[&&LOGINS[..], &expect_login, &remote_jobs::GATEWAY_LOGIN, &&timeouts[..]],
    ).map(|row| row.get(0)).map_err(|error| backend(&error))
}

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
        row.get::<_, Option<String>>(1)
            .map(|salt| (row.get(0), salt))
    }))
}

fn no_login(base: &str) -> StoreError {
    StoreError::Backend(format!(
        "{base}: this database has no such login yet; run spawn init-db"
    ))
}

const MIGRATE_ATTEMPTS: u32 = 12;

/// Extra attempts for an idempotent read after a deadlock (`40P01`) or
/// serialization failure (`40001`). Reads run in autocommit, so a statement
/// that loses a lock race is rolled back before the error reaches us; a short
/// jittered pause lets the concurrent migration DDL finish and release its
/// locks. Four retries (five attempts total) keep worst-case sleep around
/// 0.2 s, well inside a serve request budget.
const READ_RETRIES: u32 = 4;

/// Maximum wait for a migration DDL statement to acquire its locks. The
/// migration transaction is retried via [`retry_lost_race`] after a `55P03`
/// lock timeout, so a schema change blocked on a long reader fails fast
/// instead of waiting for the deadlock detector.
const MIGRATION_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn migration_lock_timeout_sql() -> String {
    format!(
        "set local lock_timeout = '{}s'",
        MIGRATION_LOCK_TIMEOUT.as_secs()
    )
}

fn concurrent_catalog_update(error: &postgres::Error) -> bool {
    use postgres::error::SqlState;
    let Some(database) = error.as_db_error() else {
        return false;
    };
    let code = database.code();
    *code == SqlState::T_R_SERIALIZATION_FAILURE
        || *code == SqlState::T_R_DEADLOCK_DETECTED
        || *code == SqlState::LOCK_NOT_AVAILABLE
        || (*code == SqlState::INTERNAL_ERROR && database.message().contains("tuple concurrently"))
        || (*code == SqlState::UNIQUE_VIOLATION
            && database
                .constraint()
                .is_some_and(|name| name.starts_with("pg_")))
}

/// Whether an autocommit statement can be re-run after the server aborted it
/// for a lock/serialization race. Only the two transaction-concurrency
/// SQLSTATEs are retried: missing relations, permission failures, connection
/// loss and other backend errors must surface immediately.
fn read_concurrency_failure(error: &postgres::Error) -> bool {
    error
        .as_db_error()
        .is_some_and(|database| concurrency_sqlstate(database.code().code()))
}

/// SQLSTATEs that abort a transaction or statement for a lock/serialization
/// race and are therefore safe to re-run when the work is idempotent or
/// read-only.
fn concurrency_sqlstate(code: &str) -> bool {
    matches!(code, "40P01" | "40001")
}

/// Whether a flattened [`StoreError`] is a deadlock or serialization failure.
///
/// Transaction closures return [`StoreError`] (the raw [`postgres::Error`] has
/// already been flattened by [`backend`]), so the real SQLSTATE is carried on
/// [`StoreError::BackendRetry`]. Plain [`StoreError::Backend`] messages are not
/// classified by text: user data echoed into a backend message could contain
/// `(40P01)` or `(40001)`.
pub(crate) fn store_concurrency_failure(error: &StoreError) -> bool {
    matches!(error, StoreError::BackendRetry { sqlstate, .. } if concurrency_sqlstate(sqlstate))
}

/// Text-level form of [`store_concurrency_failure`], for callers that only
/// have the [`StoreError`] rendered through its [`std::fmt::Display`] (the CLI
/// converts store errors to `String`).
pub fn concurrency_failure_text(message: &str) -> bool {
    concurrency_error_text(message)
}

fn concurrency_error_text(message: &str) -> bool {
    message.contains("(40P01)") || message.contains("(40001)")
}

/// Text-level classifier for statement/lock timeout cancellations:
/// `57014` (`QUERY_CANCELED`, the login `statement_timeout`) and `55P03`
/// (`LOCK_NOT_AVAILABLE`, the login `lock_timeout`). The backend mapper always
/// appends the SQLSTATE as `(code)`, so callers holding only the rendered
/// [`StoreError`] (or its `Display`) can classify without a live connection.
///
/// Such a cancellation aborts only the current transaction; callers that run
/// each attempt in its own transaction and guard writes with a monotonic
/// sequence (the node gateway heartbeat) may safely re-run the statement on a
/// fresh transaction after a bounded backoff.
pub fn query_timeout_failure_text(message: &str) -> bool {
    message.contains("(57014)") || message.contains("(55P03)")
}

/// Run `run` with a bounded retry policy.
///
/// `retries` is the number of additional attempts after the first; `pause` is
/// invoked with the 1-based attempt number before each retry. The loop is
/// generic over the error type so policy tests run offline with injected
/// errors and a recording pause.
fn retry_with<T, E>(
    retries: u32,
    is_retryable: impl Fn(&E) -> bool,
    mut pause: impl FnMut(u32),
    mut run: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let mut attempt: u32 = 0;
    loop {
        match run() {
            Err(error) if attempt < retries && is_retryable(&error) => {
                attempt += 1;
                pause(attempt);
            }
            result => return result,
        }
    }
}

fn retry_lost_race<T>(
    run: impl FnMut() -> Result<T, postgres::Error>,
) -> Result<T, postgres::Error> {
    retry_with(
        MIGRATE_ATTEMPTS,
        concurrent_catalog_update,
        |attempt| std::thread::sleep(retry_pause(attempt)),
        run,
    )
}

/// Re-run an idempotent statement after a deadlock or serialization failure.
///
/// Used for autocommit reads (`query`/`query_one`/`query_opt`) and for
/// autocommit statements in [`PostgresStore::execute`]: a statement killed by
/// `40P01`/`40001` is rolled back as its own transaction, so the write has not
/// applied. Multi-statement explicit transactions never pass through this
/// helper; [`PostgresStore::in_tx`] is not retried because its closure is
/// `FnOnce` and may not be safe to re-invoke.
fn retry_concurrency<T>(
    run: impl FnMut() -> Result<T, postgres::Error>,
) -> Result<T, postgres::Error> {
    retry_with(
        READ_RETRIES,
        read_concurrency_failure,
        |attempt| std::thread::sleep(read_retry_pause(attempt)),
        run,
    )
}

fn retry_store_concurrency<T>(run: impl FnMut() -> Result<T, StoreError>) -> Result<T, StoreError> {
    retry_with(
        READ_RETRIES,
        store_concurrency_failure,
        |attempt| std::thread::sleep(read_retry_pause(attempt)),
        run,
    )
}

fn retry_pause(attempt: u32) -> std::time::Duration {
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos() ^ std::process::id())
        % 50;
    std::time::Duration::from_millis(u64::from(20 * attempt + jitter))
}

/// Short backoff for read retries: 5 ms per attempt plus 0–19 ms jitter.
/// Worst case across [`READ_RETRIES`] is roughly 180 ms.
fn read_retry_pause(attempt: u32) -> std::time::Duration {
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos() ^ std::process::id())
        % 20;
    std::time::Duration::from_millis(u64::from(5 * attempt + jitter))
}

#[cfg(test)]
fn url_password_with_passfile(url: &str, passfile: Option<&std::path::Path>) -> SecretString {
    passfile::config(url, passfile)
        .ok()
        .map(|config| config_password(&config))
        .unwrap_or_default()
}

#[cfg(test)]
fn url_password(url: &str) -> String {
    url_password_with_passfile(url, None)
        .expose_secret()
        .to_string()
}

const ROLE_PASSWORD_ROUNDS: u32 = 600_000;

pub(crate) fn role_password(owner_password: &str, salt: &str, role: &str) -> SecretString {
    use std::collections::HashMap;
    use std::sync::{Arc, OnceLock};
    type Key = (SecretString, String, String);
    static DERIVED: OnceLock<Mutex<HashMap<Key, Arc<OnceLock<SecretString>>>>> = OnceLock::new();
    let key = (
        SecretString::new(owner_password),
        salt.to_string(),
        role.to_string(),
    );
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

/// Derive a restricted login URL from the owner URL and optional passfile.
pub fn role_url_with_passfile(
    owner: &str,
    role: &str,
    passfile: Option<&std::path::Path>,
) -> Result<String, String> {
    let mut urls = role_urls_with_passfile(owner, &[role], passfile)?;
    Ok(urls.swap_remove(0))
}

/// Derive restricted login URLs for all `roles` in one owner connection.
pub fn role_urls_with_passfile(
    owner: &str,
    roles: &[&str],
    passfile: Option<&std::path::Path>,
) -> Result<Vec<String>, String> {
    let first_role = roles.first().copied().unwrap_or("role");
    let mut config =
        passfile::config(owner, passfile).map_err(|error| format!("{first_role}: {error}"))?;
    let password = config_password(&config);
    let Some((scheme, rest)) = owner.split_once("://").filter(|_| !password.is_empty()) else {
        return Err(format!(
            "{first_role}: the database URL must be scheme://user:password@host/..., or its \
             password a passfile line's (the restricted logins' passwords derive from the owner's)"
        ));
    };
    if roles.is_empty() {
        return Ok(Vec::new());
    }
    config.connect_timeout(std::time::Duration::from_secs(5));
    let mut client = config
        .connect(NoTls)
        .map_err(|error| format!("{first_role}: {}", backend(&error)))?;
    let mut fetched = Vec::with_capacity(roles.len());
    for &role in roles {
        let (name, salt) = login_row(&mut client, role)
            .map_err(|error| format!("{role}: {}", backend(&error)))?
            .ok_or_else(|| no_login(role).to_string())?;
        fetched.push((role, name, salt));
    }
    drop(client);
    let owner_pw = password.expose_secret();
    let derived = parallel_map(fetched, |(role, name, salt)| {
        let pw = role_password(owner_pw, &salt, &name);
        (role, name, pw)
    });
    derived
        .into_iter()
        .map(|(role, name, pw)| {
            login_url(scheme, rest, &name, pw.expose_secret())
                .map_err(|error| format!("{role}: {error}"))
        })
        .collect()
}

fn login_url(scheme: &str, rest: &str, role: &str, password: &str) -> Result<String, String> {
    let owner: postgres::Config = format!("{scheme}://{rest}")
        .parse()
        .map_err(|error: postgres::Error| error.to_string())?;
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

/// Read PostgreSQL `system_identifier` for `url` using an optional passfile.
pub fn cluster_identity_with_passfile(
    url: &str,
    passfile: Option<&std::path::Path>,
) -> Result<String, StoreError> {
    let mut config =
        passfile::config(url, passfile).map_err(|error| passfile_store_error(&error))?;
    config.connect_timeout(std::time::Duration::from_secs(5));
    let mut client = config.connect(NoTls).map_err(|error| backend(&error))?;
    client
        .query_one(
            "select system_identifier::text from pg_control_system()",
            &[],
        )
        .map_err(|error| backend(&error))?
        .try_get(0)
        .map_err(|error| backend(&error))
}

/// Failure detail from [`parallel_query_probe_with_passfile`], sanitized of credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeFailure {
    /// Human-readable description of the probe step that failed.
    pub probe: String,
    /// Diagnostic error message (sanitized; never includes connection credentials).
    pub error: String,
}

const PROBE_ROWS: i64 = 100_000;

/// Probe that `url` accepts connections and runs a parallel query within `limit`.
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

fn parallel_query(client: &mut Client, limit: std::time::Duration) -> Result<(), String> {
    let error = |error: postgres::Error| probe_error(&error);
    let mut transaction = client.transaction().map_err(error)?;
    let version: i32 = transaction
        .query_one("select current_setting('server_version_num')::integer", &[])
        .map_err(error)?
        .get(0);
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

fn probe_error(error: &postgres::Error) -> String {
    match error.as_db_error() {
        Some(db) => format!("{}: {} ({})", db.severity(), db.message(), db.code().code()),
        None => error.to_string(),
    }
}

type Params<'a> = [&'a (dyn ToSql + Sync)];

#[derive(Default)]
struct Statements(std::collections::HashMap<Box<str>, postgres::Statement>);

impl Statements {
    const BOUND: usize = 1024;
}

fn stale_statement(error: &postgres::Error) -> bool {
    error.as_db_error().is_some_and(|db| {
        *db.code() == postgres::error::SqlState::INVALID_SQL_STATEMENT_NAME
            || (*db.code() == postgres::error::SqlState::FEATURE_NOT_SUPPORTED
                && db.routine() == Some("RevalidateCachedQuery"))
    })
}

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
    config.notice_callback(|notice| {
        if notice.parsed_severity() == Some(postgres::error::Severity::Warning) {
            eprintln!("spawn: database: {}", notice.message());
        }
    });
    Ok(config)
}

fn enter_schema(client: &mut Client, schema: &ValidatedSchemaName) -> Result<(), StoreError> {
    client
        .batch_execute(&format!(
            "{}; set search_path to {}",
            made_schema_sql(schema.as_str()),
            schema.quote_ident()
        ))
        .map_err(|error| backend(&error))
}

/// Parse a single `search_path` entry into an isolated `spawn_test_*` test
/// schema name. Only Spawn's ephemeral test schemas qualify: production
/// schemas (whether `public` or a custom non-`public` schema), multi-schema
/// paths, trailing commas, and quoted non-canonical names stay on the
/// cluster-wide locked migration path so password rotation and concurrent
/// index builds are never skipped outside tests.
fn test_schema_from_search_path(setting: &str) -> Option<ValidatedSchemaName> {
    if setting.contains(',') {
        return None;
    }
    let raw = setting.trim();
    if raw.is_empty() {
        return None;
    }
    let ident = if raw.starts_with('"') || raw.ends_with('"') {
        if !(raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2) {
            return None;
        }
        let inner = &raw[1..raw.len() - 1];
        if inner.contains('"') {
            return None;
        }
        inner.to_owned()
    } else {
        // PostgreSQL folds unquoted identifiers in `search_path` to ASCII lowercase.
        raw.to_ascii_lowercase()
    };
    if !ident.starts_with("spawn_test_") {
        return None;
    }
    ValidatedSchemaName::parse(&ident).ok()
}

impl PostgresStore {
    fn with_statement<T>(
        &self,
        client: &mut Client,
        sql: &str,
        run: impl Fn(&mut Client, &postgres::Statement) -> Result<T, postgres::Error>,
    ) -> Result<T, StoreError> {
        self.with_statement_raw(client, sql, run)
            .map_err(|error| backend(&error))
    }

    /// Like [`Self::with_statement`] but keeps the raw [`postgres::Error`] so
    /// read paths can classify a deadlock/serialization failure before the
    /// error is flattened into [`StoreError`].
    fn with_statement_raw<T>(
        &self,
        client: &mut Client,
        sql: &str,
        run: impl Fn(&mut Client, &postgres::Statement) -> Result<T, postgres::Error>,
    ) -> Result<T, postgres::Error> {
        let statement = self.statement(client, sql)?;
        match run(client, &statement) {
            Err(error) if stale_statement(&error) => {
                self.statements
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0
                    .remove(sql);
                let statement = self.statement(client, sql)?;
                run(client, &statement)
            }
            result => result,
        }
    }

    fn statement(
        &self,
        client: &mut Client,
        sql: &str,
    ) -> Result<postgres::Statement, postgres::Error> {
        let mut statements = self
            .statements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(statement) = statements.0.get(sql) {
            return Ok(statement.clone());
        }
        let statement = client.prepare(sql)?;
        if statements.0.len() >= Statements::BOUND {
            statements.0.clear();
        }
        statements.0.insert(sql.into(), statement.clone());
        Ok(statement)
    }

    fn query(&self, sql: &str, params: &Params<'_>) -> Result<Vec<Row>, StoreError> {
        retry_concurrency(|| {
            self.with_statement_raw(&mut self.lock(), sql, |c, s| c.query(s, params))
        })
        .map_err(|error| backend(&error))
    }
    fn query_opt(&self, sql: &str, params: &Params<'_>) -> Result<Option<Row>, StoreError> {
        retry_concurrency(|| {
            self.with_statement_raw(&mut self.lock(), sql, |c, s| c.query_opt(s, params))
        })
        .map_err(|error| backend(&error))
    }
    fn query_one(&self, sql: &str, params: &Params<'_>) -> Result<Row, StoreError> {
        retry_concurrency(|| {
            self.with_statement_raw(&mut self.lock(), sql, |c, s| c.query_one(s, params))
        })
        .map_err(|error| backend(&error))
    }
    /// Single-row autocommit query that keeps the raw [`postgres::Error`] so
    /// callers can map SQLSTATEs before flattening into [`StoreError`].
    fn query_one_raw(&self, sql: &str, params: &Params<'_>) -> Result<Row, postgres::Error> {
        retry_concurrency(|| {
            self.with_statement_raw(&mut self.lock(), sql, |c, s| c.query_one(s, params))
        })
    }
    fn query_scalar<T: for<'a> postgres::types::FromSql<'a>>(
        &self,
        sql: &str,
        params: &Params<'_>,
    ) -> Result<T, StoreError> {
        Ok(self.query_one(sql, params)?.get(0))
    }
    fn query_opt_scalar<T: for<'a> postgres::types::FromSql<'a>>(
        &self,
        sql: &str,
        params: &Params<'_>,
    ) -> Result<Option<T>, StoreError> {
        Ok(self.query_opt(sql, params)?.map(|row| row.get(0)))
    }
    fn query_opt_nullable<T: for<'a> postgres::types::FromSql<'a>>(
        &self,
        sql: &str,
        params: &Params<'_>,
    ) -> Result<Option<T>, StoreError> {
        Ok(self
            .query_opt(sql, params)?
            .and_then(|row| row.get::<_, Option<T>>(0)))
    }
    fn query_json(&self, sql: &str, params: &Params<'_>) -> Result<serde_json::Value, StoreError> {
        self.query_scalar(sql, params)
    }
    fn query_opt_json(
        &self,
        sql: &str,
        params: &Params<'_>,
    ) -> Result<Option<serde_json::Value>, StoreError> {
        self.query_opt_scalar(sql, params)
    }
    fn query_decoded<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
        params: &Params<'_>,
    ) -> Result<T, StoreError> {
        serde_json::from_value(self.query_json(sql, params)?).map_err(row::corrupt)
    }
    fn query_opt_decoded<T: serde::de::DeserializeOwned>(
        &self,
        sql: &str,
        params: &Params<'_>,
    ) -> Result<Option<T>, StoreError> {
        self.query_opt_json(sql, params)?
            .map(|value| serde_json::from_value(value).map_err(row::corrupt))
            .transpose()
    }
    fn query_vec<T>(
        &self,
        sql: &str,
        params: &Params<'_>,
        mut map: impl FnMut(&Row) -> Result<T, StoreError>,
    ) -> Result<Vec<T>, StoreError> {
        self.query(sql, params)?.iter().map(&mut map).collect()
    }
    fn query_map<T>(
        &self,
        sql: &str,
        params: &Params<'_>,
        mut map: impl FnMut(&Row) -> T,
    ) -> Result<Vec<T>, StoreError> {
        Ok(self.query(sql, params)?.iter().map(&mut map).collect())
    }
    /// Execute one statement in autocommit, retrying a deadlock/serialization
    /// race with the same bounded policy as reads.
    ///
    /// An autocommit statement is its own transaction: when the server aborts
    /// it for `40P01`/`40001`, the whole statement (including any `select
    /// spawn_*()` function it calls) is rolled back, so re-running it applies
    /// the write exactly once. Multi-statement work inside an explicit
    /// transaction must go through [`Self::in_tx`] and is deliberately not
    /// retried here.
    fn execute(&self, sql: &str, params: &Params<'_>) -> Result<u64, StoreError> {
        retry_concurrency(|| {
            self.with_statement_raw(&mut self.lock(), sql, |c, s| c.execute(s, params))
        })
        .map_err(|error| backend(&error))
    }
    fn exec_void(&self, sql: &str, params: &Params<'_>) -> Result<(), StoreError> {
        self.execute(sql, params).map(|_| ())
    }
    fn in_tx<T>(
        &self,
        run: impl FnOnce(&mut postgres::Transaction<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut client = self.lock();
        let mut tx = client.transaction().map_err(|error| backend(&error))?;
        let result = run(&mut tx)?;
        tx.commit().map_err(|error| backend(&error))?;
        Ok(result)
    }
    fn in_migrated_tx<T>(
        &self,
        mut run: impl FnMut(&mut postgres::Transaction<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        retry_store_concurrency(|| {
            self.in_tx(|tx| {
                tx.execute("select spawn_lock_migrate_shared()", &[])
                    .map_err(|error| backend(&error))?;
                run(tx)
            })
        })
    }
    fn execute_migrated(&self, sql: &str, params: &Params<'_>) -> Result<u64, StoreError> {
        self.in_migrated_tx(|tx| tx.execute(sql, params).map_err(|error| backend(&error)))
    }
    fn exec_void_migrated(&self, sql: &str, params: &Params<'_>) -> Result<(), StoreError> {
        self.execute_migrated(sql, params).map(|_| ())
    }
    /// Run a read-only repeatable-read transaction, re-running the whole
    /// transaction after a deadlock/serialization race.
    ///
    /// The closure only reads, so re-invoking it is safe; the server rolls the
    /// aborted transaction back before the error returns. The closure must be
    /// [`FnMut`] because the previous attempt's transaction is dropped and a
    /// fresh one is started.
    fn in_ro_tx<T>(
        &self,
        mut run: impl FnMut(&mut postgres::Transaction<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        retry_store_concurrency(|| {
            let mut client = self.lock();
            let mut tx = client
                .build_transaction()
                .isolation_level(postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .map_err(|error| backend(&error))?;
            let result = run(&mut tx)?;
            tx.commit().map_err(|error| backend(&error))?;
            Ok(result)
        })
    }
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

/// SQL block that creates test `schema` (recording `made_at_ms`) and names the session after it.
pub fn made_schema_sql(schema: &str) -> String {
    let (lit, ident) = (schema.replace('\'', "''"), quote_pg_ident(schema));
    format!(
        "do $named$ begin if current_setting('application_name') = '' then \
         perform set_config('application_name', '{lit}', false); end if; end $named$; \
         do $made$ declare v_ns_oid bigint; v_ns_key integer; begin \
         begin if not exists (select 1 from pg_namespace where nspname = '{lit}') then \
           create schema {ident}; \
           v_ns_oid := (quote_ident('{lit}')::regnamespace)::oid::bigint; \
           v_ns_key := (v_ns_oid - case when v_ns_oid >= 2147483648 then 4294967296 else 0 end)::integer; \
           perform pg_advisory_xact_lock(1399957400, v_ns_key); \
           execute format('comment on schema %I is %L', '{lit}', \
             jsonb_build_object('made_at_ms', floor(extract(epoch from clock_timestamp()) * 1000)::bigint)::text); \
         end if; exception when duplicate_schema then null; end; \
         v_ns_oid := (quote_ident('{lit}')::regnamespace)::oid::bigint; \
         v_ns_key := (v_ns_oid - case when v_ns_oid >= 2147483648 then 4294967296 else 0 end)::integer; \
         perform pg_advisory_xact_lock(1399957400, v_ns_key); end $made$"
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
    use postgres::{Client, NoTls};
    use spawn_core::port::{CommandQueue, StoreError};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn test_url() -> String {
        std::env::var("SPAWN_TEST_DATABASE_URL")
            .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database")
    }

    fn unique_nanos() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    }

    fn temp_passfile(tag: &str, bytes: &[u8]) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!(
            "spawn-lib-{tag}-{}-{}",
            std::process::id(),
            unique_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let pf = dir.join("pgpass");
        std::fs::write(&pf, bytes).expect("write");
        std::fs::set_permissions(&pf, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        (dir, pf)
    }

    fn admin_in(schema: &crate::testing::TestSchema) -> Client {
        let mut client = Client::connect(schema.url(), NoTls).expect("admin connection");
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("enter the schema");
        client
    }

    fn worker_holders(client: &mut Client, worker: &str) -> Vec<i32> {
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

    fn current_schema_name(store: &super::PostgresStore) -> String {
        store
            .lock()
            .query_one("select current_schema()::text", &[])
            .expect("current_schema")
            .get(0)
    }

    #[test]
    fn role_password_url_maintenance_and_schema_identifier_contracts() {
        let salt = "ab".repeat(32);
        for (owner, s, role, expected) in [
            (
                "owner",
                salt.as_str(),
                "spawn_reader_db",
                "f4e769b999554a01831a49183a5a9ffe13646043436172744f18a3fed9cc7185",
            ),
            (
                "",
                "00",
                "spawn_human_x",
                "b06e99b80df3e38614f43f508ccd574abe465cfad207b8f37bbf23b6313b5798",
            ),
            (
                "p\u{e4}ssw\u{f6}rd with spaces",
                &"cd".repeat(32),
                "spawn_supervisor_spawn_test",
                "b369a5c6b48d61eab9515eebe860416ee78c572573d7f450db8171e28804ddad",
            ),
            (
                "fleet-owner-secret",
                &"0123456789abcdef".repeat(4),
                "spawn_supervisor_spawn",
                "2b9dc89a75cd2e38bf9d10f7272d67a6c698e8e1fa53fd4ae8498d40f66a3b6a",
            ),
        ] {
            let derived = role_password(owner, s, role);
            assert_eq!(derived.expose_secret(), expected, "{role}");
            assert_eq!(derived.expose_secret().len(), 64);
        }
        let pw = role_password("owner", &salt, "spawn_reader_db");
        assert_eq!(
            pw.expose_secret(),
            role_password("owner", &salt, "spawn_reader_db").expose_secret()
        );
        for other in [
            role_password("owner", &"cd".repeat(32), "spawn_reader_db"),
            role_password("owner", &salt, "spawn_supervisor_db"),
            role_password("other", &salt, "spawn_reader_db"),
        ] {
            assert_ne!(pw.expose_secret(), other.expose_secret());
        }

        for (input, expected) in [
            ("postgres://o:p%40ss@h/db", "p@ss"),
            ("postgres://o@h/db?password=p%40ss", "p@ss"),
            ("host=h user=o password=p@ss dbname=db", "p@ss"),
            ("postgres://o@h/db", ""),
            ("not a url", ""),
        ] {
            assert_eq!(url_password(input), expected);
        }
        for no_pw in [
            "postgres://spawn@localhost/spawn",
            "host=/run/postgresql dbname=spawn",
        ] {
            assert!(role_url_with_passfile(no_pw, "spawn_reader", None).is_err());
        }
        for (rest, expected) in [
            (
                "o:pw@h:1/db?sslmode=disable",
                "postgres://spawn_reader_db:secret@h:1/db?sslmode=disable",
            ),
            (
                "o@h:1/db?password=owner&application_name=a@b&user=o",
                "postgres://spawn_reader_db:secret@h:1/db?application_name=a@b",
            ),
            ("o:p%40ss@h/db", "postgres://spawn_reader_db:secret@h/db"),
        ] {
            assert_eq!(
                login_url("postgres", rest, "spawn_reader_db", "secret"),
                Ok(expected.to_string())
            );
        }
    }

    #[test]
    fn maintenance_config_and_schema_identifier_contracts() {
        let cfg =
            super::maintenance_config("postgres://u:p%40ss@db.local:5433/spawn?sslmode=disable")
                .expect("parses");
        assert_eq!(
            (
                cfg.get_dbname(),
                cfg.get_user(),
                cfg.get_password(),
                cfg.get_ports()
            ),
            (Some("postgres"), Some("u"), Some(&b"p@ss"[..]), &[5433][..])
        );
        let sock =
            super::maintenance_config("postgres://u@%2Frun%2Fpostgresql/spawn").expect("parses");
        assert_eq!(sock.get_dbname(), Some("postgres"));
        assert_eq!(
            sock.get_hosts(),
            [postgres::config::Host::Unix("/run/postgresql".into())]
        );
        let bad = super::maintenance_config("not a url secret_pw").expect_err("invalid url");
        assert!(!bad.to_string().contains("secret_pw"), "{bad}");

        let max_len = "a".repeat(MAX_SCHEMA_NAME_BYTES);
        let too_long = "a".repeat(MAX_SCHEMA_NAME_BYTES + 1);
        for good in [
            "spawn_test_1",
            "_private",
            "PublicSchema",
            "a",
            "select",
            &max_len,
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
        assert_eq!(
            (
                SchemaScope::Default.schema_name(),
                SchemaScope::Default.set_search_path_sql()
            ),
            (None, None)
        );
        for bad in [
            "",
            "1abc",
            "a-b",
            "a; drop table x",
            "a b",
            "\"quoted\"",
            &too_long,
        ] {
            assert!(ValidatedSchemaName::parse(bad).is_err(), "{bad}");
            assert!(SchemaScope::isolated(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn search_path_parsing_distinguishes_isolated_schema_from_defaults() {
        let schema = |setting: &str| {
            super::test_schema_from_search_path(setting).map(|s| s.as_str().to_owned())
        };
        assert_eq!(
            schema("spawn_test_1_burst_0"),
            Some("spawn_test_1_burst_0".into())
        );
        assert_eq!(
            schema("  spawn_test_1_burst_0  "),
            Some("spawn_test_1_burst_0".into())
        );
        assert_eq!(
            schema("\"spawn_test_quoted\""),
            Some("spawn_test_quoted".into())
        );
        // Unquoted identifiers are folded to ASCII lowercase by PostgreSQL.
        assert_eq!(schema("SPAWN_TEST_UPPER"), Some("spawn_test_upper".into()));
        // Quoted uppercase, padded/malformed quotes, commas, and multi-schema paths fall back.
        assert_eq!(schema("\"SPAWN_TEST_UPPER\""), None);
        assert_eq!(schema("\" spawn_test_x \""), None);
        assert_eq!(schema("\"\"spawn_test_x\"\""), None);
        assert_eq!(schema("\"spawn_test_x"), None);
        assert_eq!(schema("spawn_test_1, "), None);
        assert_eq!(schema("public, spawn_test_x"), None);
        // Cluster defaults and all production/custom non-test schemas stay locked.
        assert_eq!(schema("\"$user\", public"), None);
        assert_eq!(schema("$user"), None);
        assert_eq!(schema("public"), None);
        assert_eq!(schema("PUBLIC"), None);
        assert_eq!(schema("\"PUBLIC\""), None);
        assert_eq!(schema("my_prod_schema"), None);
        assert_eq!(schema("MySchema"), None);
        assert_eq!(schema(""), None);
        assert_eq!(schema("a-b"), None);
    }

    #[test]
    fn a_readers_statement_gives_up_after_its_timeout() {
        let url = test_url();
        let reader = super::PostgresStore::connect_with_options(
            &url,
            &ConnectOptions {
                passfile: None,
                statement_timeout: Some(Duration::from_millis(200)),
            },
        )
        .expect("connect");
        let started = Instant::now();
        let error = reader
            .lock()
            .query_one("select pg_sleep(5)::text", &[])
            .expect_err("a five-second statement ran to the end");
        assert_eq!(
            error.code(),
            Some(&postgres::error::SqlState::QUERY_CANCELED),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        let plain = super::PostgresStore::connect_with_options(&url, &ConnectOptions::default())
            .expect("connect");
        assert!(
            plain
                .lock()
                .query_one("select pg_sleep(0.5)::text", &[])
                .is_ok()
        );
    }

    #[test]
    fn a_session_prepares_each_statement_once() {
        const SUM: &str = "select $1::int + 1";
        const READ: &str = "select * from prepared_probe";
        let schema = crate::testing::TestSchema::new("prepared_once");
        let store = schema.store();
        let prepared = |sql: &str| -> i64 {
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
            assert_eq!(
                store.query_one(SUM, &[&n]).expect("sum").get::<_, i32>(0),
                n + 1
            );
        }
        assert_eq!(prepared(SUM), 1, "prepared once, run three times");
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
        store
            .lock()
            .batch_execute("deallocate all")
            .expect("deallocate");
        assert_eq!(
            store.query_one(SUM, &[&41]).expect("sum").get::<_, i32>(0),
            42
        );
        assert_eq!(prepared(SUM), 1);
        store.reconnect().expect("reconnect");
        assert_eq!(prepared(SUM), 0);
        assert_eq!(store.statements.lock().expect("statements").0.len(), 0);
        assert_eq!(
            store.query_one(SUM, &[&1]).expect("sum").get::<_, i32>(0),
            2
        );
        assert_eq!(prepared(SUM), 1);
        assert_eq!(
            store.query(READ, &[]).expect("read in its schema")[0].len(),
            2
        );
    }

    #[test]
    fn a_deadlock_runs_again_and_another_error_does_not() {
        let schema = crate::testing::TestSchema::new("lost_race");
        let mut client = admin_in(&schema);
        let raise = |client: &mut Client, code: &str| {
            client.batch_execute(&format!(
                "do $$ begin raise exception 'raised' using errcode = '{code}'; end $$"
            ))
        };
        let mut calls = 0;
        let ran = super::retry_lost_race(|| {
            calls += 1;
            if calls < 3 {
                raise(&mut client, "40P01").map(|()| 0)
            } else {
                Ok(calls)
            }
        });
        assert_eq!(ran.expect("run again past two deadlocks"), 3);
        let mut calls = 0;
        assert!(
            super::retry_lost_race(|| {
                calls += 1;
                raise(&mut client, "40P01")
            })
            .is_err()
        );
        assert_eq!(calls, super::MIGRATE_ATTEMPTS + 1, "bounded");
        let mut calls = 0;
        let broken = super::retry_lost_race(|| {
            calls += 1;
            raise(&mut client, "42P01")
        });
        assert_eq!(
            broken.expect_err("refused").code(),
            Some(&postgres::error::SqlState::UNDEFINED_TABLE)
        );
        assert_eq!(calls, 1, "never run again");
    }

    #[test]
    fn read_retry_policy_retries_then_succeeds_with_attempt_pauses() {
        #[derive(Debug, PartialEq, Eq)]
        struct Transient;
        let mut calls: u32 = 0;
        let mut pauses = Vec::new();
        let result = super::retry_with(
            super::READ_RETRIES,
            |_error: &Transient| true,
            |attempt| pauses.push(attempt),
            || {
                calls += 1;
                if calls < 3 { Err(Transient) } else { Ok(calls) }
            },
        );
        assert_eq!(result, Ok(3));
        assert_eq!(calls, 3);
        assert_eq!(pauses, vec![1, 2]);
    }

    #[test]
    fn read_retry_policy_propagates_unclassified_errors_without_pause() {
        #[derive(Debug, PartialEq, Eq)]
        struct Fatal;
        let mut calls: u32 = 0;
        let mut pauses = Vec::new();
        let result: Result<u32, Fatal> = super::retry_with(
            super::READ_RETRIES,
            |_error: &Fatal| false,
            |attempt| pauses.push(attempt),
            || {
                calls += 1;
                Err(Fatal)
            },
        );
        assert_eq!(result, Err(Fatal));
        assert_eq!(calls, 1, "a genuine error is not retried");
        assert!(pauses.is_empty());
    }

    #[test]
    fn read_retry_policy_is_bounded_to_the_configured_retries() {
        let mut calls: u32 = 0;
        let mut pauses = Vec::new();
        let result: Result<u32, ()> = super::retry_with(
            super::READ_RETRIES,
            |_error: &()| true,
            |attempt| pauses.push(attempt),
            || {
                calls += 1;
                Err(())
            },
        );
        assert_eq!(result, Err(()));
        assert_eq!(calls, super::READ_RETRIES + 1, "first attempt plus retries");
        assert_eq!(
            pauses,
            (1..=super::READ_RETRIES).collect::<Vec<_>>(),
            "pause before every retry"
        );
    }

    #[test]
    fn read_retry_backoff_total_stays_well_under_a_second() {
        let total: Duration = (1..=super::READ_RETRIES).map(super::read_retry_pause).sum();
        assert!(
            total < Duration::from_millis(500),
            "read retry backoff too long: {total:?}"
        );
        for attempt in 1..=super::READ_RETRIES {
            assert!(
                super::read_retry_pause(attempt) <= Duration::from_millis(40),
                "attempt {attempt} pause too long"
            );
        }
    }

    #[test]
    fn concurrency_classifier_uses_structured_sqlstate_not_message_text() {
        // The backend mapper renders `message (SQLSTATE) detail`; the Display
        // impl prefixes `storage backend failure:`.
        let deadlock = super::backend_failure(
            "deadlock detected",
            "40P01",
            "Process 1234 waits for ShareLock; blocked by 5678",
        );
        assert!(super::store_concurrency_failure(&deadlock));
        assert!(super::concurrency_failure_text(&deadlock.to_string()));

        let serialization = super::backend_failure(
            "could not serialize access due to concurrent update",
            "40001",
            "",
        );
        assert!(super::store_concurrency_failure(&serialization));
        assert!(super::concurrency_failure_text(&serialization.to_string()));

        let undefined =
            super::backend_failure("relation \"coord_contracts\" does not exist", "42P01", "");
        assert!(!super::store_concurrency_failure(&undefined));
        assert!(!super::concurrency_failure_text(&undefined.to_string()));

        // User data echoing the concurrency token is still SQLSTATE 23505.
        let echoed =
            super::backend_failure("user echoed (40P01) inside a unique violation", "23505", "");
        assert!(
            !super::store_concurrency_failure(&echoed),
            "echoed (40P01) with SQLSTATE 23505 must not retry: {echoed}"
        );
        assert!(matches!(echoed, StoreError::Backend(_)));

        // Only BackendRetry carries the structured SQLSTATE; other variants must not match.
        assert!(!super::store_concurrency_failure(&StoreError::Backend(
            "deadlock detected (40P01)".to_string()
        )));
        assert!(!super::store_concurrency_failure(&StoreError::Rejected(
            "deadlock detected (40P01)".to_string()
        )));
        assert!(!super::store_concurrency_failure(&StoreError::Unreachable(
            "deadlock detected (40P01)".to_string()
        )));
        // The CLI classifier works on the rendered Display string.
        assert!(super::concurrency_failure_text(&format!("{deadlock}")));
        assert!(!super::concurrency_failure_text("connection refused"));

        // A real server error with SQLSTATE 23505 and `(40P01)` in the message stays
        // a plain Backend failure rather than a retryable concurrency race.
        let schema = crate::testing::TestSchema::new("concurrency_echo");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        admin
            .batch_execute(
                "create or replace function echo_concurrency_token() returns integer language plpgsql as $$
                 begin
                   raise exception 'user echoed (40P01) and (40001)' using errcode = '23505';
                 end $$;",
            )
            .expect("install echo probe");
        let err = store
            .query_one("select echo_concurrency_token()", &[])
            .expect_err("23505 propagates");
        assert!(matches!(err, StoreError::Backend(_)), "{err:?}");
        assert!(!super::store_concurrency_failure(&err), "{err}");
        assert!(err.to_string().contains("23505"), "{err}");
    }

    #[test]
    fn query_timeout_classifier_matches_statement_and_lock_codes() {
        let statement_timeout =
            StoreError::Backend("canceling statement due to statement timeout (57014)".to_string());
        let lock_timeout =
            StoreError::Backend("canceling statement due to lock timeout (55P03)".to_string());
        assert!(super::query_timeout_failure_text(
            &statement_timeout.to_string()
        ));
        assert!(super::query_timeout_failure_text(&lock_timeout.to_string()));
        // A code in a detail message without the parenthesized SQLSTATE token
        // is not classified, and unrelated errors are not timeouts.
        assert!(!super::query_timeout_failure_text(
            "timeout occurred while waiting for 57014 lock"
        ));
        assert!(!super::query_timeout_failure_text(
            "relation \"spawn_node_state\" does not exist (42P01)"
        ));
        assert!(!super::query_timeout_failure_text("connection refused"));
    }

    /// Install `probe` which advances a sequence and raises `code` while the
    /// counter is below `fail_below`, then returns the counter. Sequence
    /// advances are not rolled back, so its value counts store attempts.
    fn install_raising_read_probe(admin: &mut Client, name: &str, code: &str, fail_below: i64) {
        admin
            .batch_execute(&format!(
                "create sequence if not exists {name}_seq; \
                 create or replace function {name}() returns bigint language plpgsql as $$ \
                 declare n bigint; \
                 begin \
                   select nextval('{name}_seq') into n; \
                   if n < {fail_below} then \
                     raise exception using errcode = '{code}', message = 'simulated {code}'; \
                   end if; \
                   return n; \
                 end $$;"
            ))
            .expect("install the read probe");
    }

    fn probe_calls(admin: &mut Client, name: &str) -> i64 {
        admin
            .query_one(&format!("select last_value from {name}_seq"), &[])
            .expect("sequence value")
            .get(0)
    }

    #[test]
    fn a_store_read_retries_past_deadlock_and_succeeds() {
        let schema = crate::testing::TestSchema::new("read_deadlock");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        install_raising_read_probe(&mut admin, "deadlock_read_probe", "40P01", 3);
        let value: i64 = store
            .query_one("select deadlock_read_probe()", &[])
            .expect("the read succeeded after retry")
            .get(0);
        assert_eq!(value, 3);
        assert_eq!(probe_calls(&mut admin, "deadlock_read_probe"), 3);
    }

    #[test]
    fn a_store_read_retries_past_serialization_failure() {
        let schema = crate::testing::TestSchema::new("read_serialization");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        install_raising_read_probe(&mut admin, "serial_read_probe", "40001", 2);
        let value: i64 = store
            .query("select serial_read_probe()", &[])
            .expect("the read succeeded after retry")
            .first()
            .expect("one row")
            .get(0);
        assert_eq!(value, 2);
        assert_eq!(probe_calls(&mut admin, "serial_read_probe"), 2);
    }

    #[test]
    fn a_store_read_does_not_retry_a_non_deadlock_error() {
        let schema = crate::testing::TestSchema::new("read_undefined_table");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        install_raising_read_probe(&mut admin, "missing_table_probe", "42P01", i64::MAX);
        let error = store
            .query_one("select missing_table_probe()", &[])
            .expect_err("undefined table propagates");
        assert!(
            error.to_string().contains("42P01"),
            "the original backend error must be preserved: {error}"
        );
        assert_eq!(probe_calls(&mut admin, "missing_table_probe"), 1);
    }

    #[test]
    fn a_persistent_read_deadlock_is_bounded_and_still_fails() {
        let schema = crate::testing::TestSchema::new("read_deadlock_bound");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        install_raising_read_probe(&mut admin, "persistent_deadlock_probe", "40P01", i64::MAX);
        let error = store
            .query_opt("select persistent_deadlock_probe()", &[])
            .expect_err("the bounded retries give up");
        assert!(
            error.to_string().contains("40P01"),
            "the last deadlock error must be returned: {error}"
        );
        assert_eq!(
            probe_calls(&mut admin, "persistent_deadlock_probe"),
            i64::from(super::READ_RETRIES + 1),
            "the read retry bound is enforced"
        );
    }

    /// Like [`install_raising_read_probe`], but each attempt inserts a row
    /// before raising. The insert must roll back with the aborted statement,
    /// proving a retried autocommit write does not double-apply.
    fn install_raising_write_probe(admin: &mut Client, name: &str, code: &str, fail_below: i64) {
        admin
            .batch_execute(&format!(
                "create table if not exists {name}_log (n bigint); \
                 create sequence if not exists {name}_seq; \
                 create or replace function {name}() returns bigint language plpgsql as $$ \
                 declare n bigint; begin \
                   select nextval('{name}_seq') into n; \
                   insert into {name}_log(n) values (n); \
                   if n < {fail_below} then \
                     raise exception using errcode = '{code}', message = 'simulated {code}'; \
                   end if; \
                   return n; \
                 end $$;"
            ))
            .expect("install the write probe");
    }

    #[test]
    fn an_autocommit_write_retries_past_a_deadlock_without_a_partial_write() {
        let schema = crate::testing::TestSchema::new("write_deadlock");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        install_raising_write_probe(&mut admin, "write_deadlock_probe", "40P01", 3);

        store
            .exec_void("select write_deadlock_probe()", &[])
            .expect("the statement is retried past the deadlock");

        assert_eq!(
            probe_calls(&mut admin, "write_deadlock_probe"),
            3,
            "the sequence counts every attempt"
        );
        let rows: i64 = admin
            .query_one("select count(*) from write_deadlock_probe_log", &[])
            .expect("count the persisted writes")
            .get(0);
        assert_eq!(
            rows, 1,
            "aborted attempts roll their inserts back; only the committed attempt persists"
        );
    }

    /// Read-only-safe probe: raises `code` while the passed `attempt` is below
    /// `fail_below`. Unlike the sequence probe it performs no writes, so it
    /// works inside a `READ ONLY` transaction. The Rust counter records how
    /// many times the transaction closure ran.
    fn install_raising_attempt_probe(admin: &mut Client, name: &str, code: &str) {
        admin
            .batch_execute(&format!(
                "create or replace function {name}(attempt bigint, fail_below bigint) \
                 returns bigint language plpgsql as $$ begin \
                   if attempt < fail_below then \
                     raise exception using errcode = '{code}', \
                       message = 'simulated {code}'; \
                   end if; \
                   return attempt; \
                 end $$;"
            ))
            .expect("install the attempt probe");
    }

    #[test]
    fn a_read_only_transaction_retries_the_whole_tx_past_deadlock() {
        let schema = crate::testing::TestSchema::new("ro_tx_deadlock");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        install_raising_attempt_probe(&mut admin, "ro_tx_deadlock_probe", "40P01");
        let mut calls: i64 = 0;

        let value: i64 = store
            .in_ro_tx(|tx| {
                calls += 1;
                let row = tx
                    .query_one("select ro_tx_deadlock_probe($1, $2)", &[&calls, &3_i64])
                    .map_err(|e| super::backend(&e))?;
                Ok(row.get(0))
            })
            .expect("the read-only transaction is retried");

        assert_eq!(value, 3);
        assert_eq!(calls, 3, "the whole transaction closure runs again");
    }

    #[test]
    fn a_read_only_transaction_retries_past_serialization_failure() {
        let schema = crate::testing::TestSchema::new("ro_tx_serialization");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        install_raising_attempt_probe(&mut admin, "ro_tx_serial_probe", "40001");
        let mut calls: i64 = 0;

        let value: i64 = store
            .in_ro_tx(|tx| {
                calls += 1;
                let row = tx
                    .query_one("select ro_tx_serial_probe($1, $2)", &[&calls, &2_i64])
                    .map_err(|e| super::backend(&e))?;
                Ok(row.get(0))
            })
            .expect("the read-only transaction is retried");

        assert_eq!(value, 2);
        assert_eq!(calls, 2);
    }

    #[test]
    fn a_read_only_transaction_does_not_retry_a_non_concurrency_error() {
        let schema = crate::testing::TestSchema::new("ro_tx_undefined");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        install_raising_attempt_probe(&mut admin, "ro_tx_missing_probe", "42P01");
        let mut calls: i64 = 0;

        let error = store
            .in_ro_tx(|tx| {
                calls += 1;
                let row = tx
                    .query_one("select ro_tx_missing_probe($1, $2)", &[&calls, &i64::MAX])
                    .map_err(|e| super::backend(&e))?;
                Ok::<i64, StoreError>(row.get(0))
            })
            .expect_err("undefined table propagates");

        assert!(
            error.to_string().contains("42P01"),
            "the original backend error must be preserved: {error}"
        );
        assert_eq!(calls, 1, "a non-concurrency error is not retried");
    }

    #[test]
    fn a_persistent_read_only_transaction_deadlock_is_bounded() {
        let schema = crate::testing::TestSchema::new("ro_tx_deadlock_bound");
        let store = schema.store();
        let mut admin = admin_in(&schema);
        install_raising_attempt_probe(&mut admin, "ro_tx_persistent_probe", "40P01");
        let mut calls: i64 = 0;

        let error = store
            .in_ro_tx(|tx| {
                calls += 1;
                let row = tx
                    .query_one(
                        "select ro_tx_persistent_probe($1, $2)",
                        &[&calls, &i64::MAX],
                    )
                    .map_err(|e| super::backend(&e))?;
                Ok::<i64, StoreError>(row.get(0))
            })
            .expect_err("the bounded retries give up");

        assert!(
            error.to_string().contains("40P01"),
            "the last deadlock error must be returned: {error}"
        );
        assert_eq!(
            calls,
            i64::from(super::READ_RETRIES + 1),
            "the transaction retry bound is enforced"
        );
    }

    #[test]
    fn a_reconnect_never_takes_a_worker_whose_guard_was_dropped() {
        const WORKER: &str = "guard-dropped";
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

        let (guard, _) = store.recover_worker(WORKER).expect("own the worker again");
        let fresh = store.open_session().expect("the reconnect's new session");
        drop(guard);
        drop(
            other
                .recover_worker(WORKER)
                .expect("the guard let the worker go"),
        );
        store.put_session(fresh).expect("the new session in place");
        assert!(worker_holders(&mut admin, WORKER).is_empty());
        let (taken, _) = other.recover_worker(WORKER).expect("the worker is free");
        assert!(refused(store.recover_worker(WORKER).map(drop)));
        drop(taken);
        assert!(worker_holders(&mut admin, WORKER).is_empty());
    }

    #[test]
    fn a_stale_plan_is_told_by_its_code_and_routine_not_its_words() {
        const READ: &str = "select * from stale_probe";
        const STALE_WORDS: &str = "cached plan must not change result type";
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
        if !(french && said.message() != STALE_WORDS) {
            eprintln!(
                "a_stale_plan_is_told_by_its_code_and_routine_not_its_words: \
                 no French messages on this server; the stale plan was read in English"
            );
        }
        assert_eq!(store.query(READ, &[]).expect("prepared again")[0].len(), 2);
        let raised = store
            .query("select stale_like()", &[])
            .expect_err("own error");
        assert!(raised.to_string().contains("0A000"), "{raised}");
        let runs: i64 = store
            .lock()
            .query_one(
                "select case when is_called then last_value else 0 end from stale_like_runs",
                &[],
            )
            .expect("the runs")
            .get(0);
        assert_eq!(runs, 1);
    }

    #[test]
    fn a_worker_a_live_session_cannot_let_go_is_reported_by_name() {
        const WORKER: &str = "cannot-let-go";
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
        let said = super::command_queue::let_worker_go(&mut store.lock(), WORKER)
            .expect_err("the unregistration waited past its timeout")
            .to_string();
        assert!(
            said.contains(&format!("Bridge worker {WORKER}: unregister: ")),
            "{said}"
        );
        assert!(worker_holders(&mut admin, WORKER).is_empty());
        blocker.batch_execute("rollback").expect("let go");
        let left: i64 = admin
            .query_one(
                "select count(*) from spawn_bridge_shards where worker = $1",
                &[&WORKER],
            )
            .expect("the registrations")
            .get(0);
        assert_eq!(left, 1);
        assert_eq!(
            store
                .shard_coverage()
                .expect("coverage")
                .expect("registered")
                .missing,
            [0]
        );
        let pid: i32 = store
            .lock()
            .query_one("select pg_backend_pid()", &[])
            .expect("pid")
            .get(0);
        assert!(
            admin
                .query_one("select pg_terminate_backend($1, 5000)", &[&pid])
                .expect("terminate")
                .get::<_, bool>(0)
        );
        super::command_queue::let_worker_go(&mut store.lock(), WORKER).expect("session gone");
        drop(owned);
    }

    #[test]
    fn a_failed_reconnect_names_its_step() {
        const WORKER: &str = "reconnect-step";
        let schema = crate::testing::TestSchema::new("reconnect_step");
        let store = super::PostgresStore::connect_in_schema_with_options(
            schema.url(),
            schema.name(),
            &ConnectOptions {
                passfile: crate::testing::test_passfile(),
                statement_timeout: Some(Duration::from_secs(1)),
            },
        )
        .expect("store");
        let other = schema.store();
        let mut admin = admin_in(&schema);
        let (owned, _) = store.recover_worker(WORKER).expect("own the worker");
        let mut blocker = admin_in(&schema);
        blocker
            .batch_execute("begin; lock table spawn_bridge_shards in share mode")
            .expect("hold");
        let said = store.reconnect().expect_err("register failed").to_string();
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

    fn assert_logins_off(name: &str, ours: &str) {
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

    #[test]
    fn isolated_schemas_reuse_logins_and_repair_disabled_roles() {
        let db = crate::testing::TestDatabase::new("reuse");
        let owner = db.store();
        let reader = role_url_with_passfile(db.url(), "spawn_reader", None).expect("reader");
        let connect = |schema| {
            super::PostgresStore::connect_in_schema_with_options(
                db.url(),
                schema,
                &ConnectOptions::default(),
            )
            .expect("isolated migration")
        };
        assert!(super::db_logins_ready(&mut owner.lock(), true).expect("ready"));
        let check = |schema| {
            drop(connect(schema));
            Client::connect(&reader, NoTls)
                .expect("reader login")
                .batch_execute(&format!("select * from {schema}.spawn_events limit 0"))
                .expect("reader grant");
        };
        check("second");
        owner
            .lock()
            .batch_execute("select spawn_logins_off()")
            .expect("disable");
        assert!(!super::db_logins_ready(&mut owner.lock(), true).expect("disabled"));
        check("repaired");
    }

    #[test]
    fn a_migration_without_the_owner_password_turns_the_logins_off() {
        let url = test_url();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let name = format!("spawn_test_{}_{nanos:x}_logins_off", std::process::id());
        let mut admin = Client::connect(&url, NoTls).expect("admin");
        admin
            .batch_execute(&format!("create database {name}"))
            .expect("create db");
        let mut config: postgres::Config = url.parse().expect("parses");
        config.dbname(&name);
        let ours = url
            .rsplit_once('/')
            .map_or(url.clone(), |(base, _)| format!("{base}/{name}"));
        let login = format!("spawn_supervisor_{name}");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            super::PostgresStore::connect_with_options(&ours, &ConnectOptions::default())
                .expect("connect")
                .migrate()
                .expect("migrate with the owner's password");
            let supervisor =
                role_url_with_passfile(&ours, "spawn_supervisor", None).expect("the login's URL");
            assert!(Client::connect(&supervisor, NoTls).is_ok());
            Client::connect(&url, NoTls)
                .expect("admin")
                .batch_execute(&format!("alter role {login} login password '{login}'"))
                .expect("earlier password");
            let mut fixed = config.clone();
            fixed.user(&login).password(&login);
            assert!(fixed.connect(NoTls).is_ok());

            let mut passwordless =
                super::PostgresStore::connect_with_options(&ours, &ConnectOptions::default())
                    .expect("connect");
            passwordless.password = SecretString::default();
            passwordless.migrate().expect("migrate without password");
            assert!(fixed.connect(NoTls).is_err());
            assert!(Client::connect(&supervisor, NoTls).is_err());
            assert_logins_off(&name, &ours);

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
            super::PostgresStore::connect_with_options(&ours, &ConnectOptions::default())
                .expect("connect")
                .migrate()
                .expect("migrate with password");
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
    fn server_migration_lock_fails_closed_and_retries_boundedly_on_transient_errors() {
        const URL: &str = "postgres://u:pw@127.0.0.1/spawn";
        fn run<T>(
            url: &str,
            max: u32,
            mut f: impl FnMut(u32) -> Result<T, LockAttemptFailure>,
        ) -> (u32, Vec<u32>, Result<ServerMigrationLock<T>, StoreError>) {
            let (mut calls, mut pauses) = (0u32, Vec::new());
            let res = acquire_server_migration_lock_with(
                url,
                None,
                max,
                |_| {
                    calls += 1;
                    f(calls)
                },
                |attempt| pauses.push(attempt),
            );
            (calls, pauses, res)
        }

        let (calls, _, bad_url) = run("not a url super_secret", 5, |_| Ok(()));
        assert_eq!(calls, 0);
        assert!(!bad_url.unwrap_err().to_string().contains("super_secret"));

        let (ok_calls, _, held) = run(URL, 5, |_| Ok(42usize));
        assert_eq!(
            (ok_calls, held.unwrap()),
            (1, ServerMigrationLock::Held(42))
        );

        let (retry_calls, pauses, retried) = run(URL, 5, |c| {
            if c < 3 {
                Err(LockAttemptFailure::Transient)
            } else {
                Ok("locked")
            }
        });
        assert_eq!(
            (retry_calls, pauses, retried.unwrap()),
            (3, vec![1, 2], ServerMigrationLock::Held("locked"))
        );

        let (ex_calls, ex_pauses, exhausted) =
            run::<()>(URL, 4, |_| Err(LockAttemptFailure::Transient));
        assert_eq!(
            (ex_calls, ex_pauses, exhausted.unwrap()),
            (
                4,
                vec![1, 2, 3],
                ServerMigrationLock::Fallback(MigrationLockFallback::TransientlyUnreachable)
            )
        );

        let (denied_calls, denied_pauses, denied) = run::<()>(URL, 5, |_| {
            Err(LockAttemptFailure::MaintenanceDbInaccessible)
        });
        assert_eq!(
            (denied_calls, denied_pauses, denied.unwrap()),
            (
                1,
                Vec::new(),
                ServerMigrationLock::Fallback(MigrationLockFallback::MaintenanceDbInaccessible)
            )
        );

        let (_, fatal_pauses, fatal) = run::<()>(URL, 5, |_| {
            Err(LockAttemptFailure::Fatal(
                "syntax error (42601)".to_string(),
            ))
        });
        assert!(fatal_pauses.is_empty());
        assert!(fatal.unwrap_err().to_string().contains("42601"));
    }

    #[test]
    fn passfile_redaction_and_driver_error_classification_contracts() {
        let secret = SecretString::new("top-secret-pw-991");
        assert_eq!(secret.expose_secret(), "top-secret-pw-991");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        drop(secret);
        if let Ok(url) = std::env::var(crate::testing::TEST_DATABASE_URL) {
            let schema = crate::testing::TestSchema::new("debug_redact");
            let store = schema.store();
            assert!(matches!(store.schema_scope(), SchemaScope::Isolated(_)));
            let connector = store.connector(Duration::from_secs(5));
            let pw = super::url_password_with_passfile(&url, None);
            for dbg in [
                format!("{store:?}"),
                format!("{connector:?}"),
                format!("{schema:?}"),
            ] {
                assert!(dbg.contains("[REDACTED]"), "{dbg}");
                assert!(!dbg.contains(&url), "Debug leaked DB URL");
                if !pw.is_empty() {
                    assert!(!dbg.contains(pw.expose_secret()), "Debug leaked password");
                }
            }
        }

        let (ok_dir, ok_pf) = temp_passfile(
            "passfile",
            b"db.local:5433:spawn_db:spawn_u:passfileSecret!\n",
        );
        let ok_url = "postgres://spawn_u@db.local:5433/spawn_db";
        assert_eq!(
            super::url_password_with_passfile(ok_url, None).expose_secret(),
            ""
        );
        assert_eq!(
            super::url_password_with_passfile(ok_url, Some(&ok_pf)).expose_secret(),
            "passfileSecret!"
        );
        let ok_opts = ConnectOptions {
            passfile: Some(ok_pf.clone()),
            statement_timeout: None,
        };
        assert_eq!(ok_opts.passfile.as_deref(), Some(ok_pf.as_path()));
        assert!(ok_opts.statement_timeout.is_none());
        let _ = std::fs::remove_dir_all(&ok_dir);
    }

    #[test]
    fn bad_passfile_and_driver_error_classification_contracts() {
        let (dir, pf) = temp_passfile("badpf", &[0xff, 0xfe, b'\n']);
        let url = "postgres://spawn_u@127.0.0.1:5432/spawn_db";
        let opts = ConnectOptions {
            passfile: Some(pf.clone()),
            statement_timeout: None,
        };
        assert!(matches!(
            super::PostgresStore::connect_with_options(url, &opts),
            Err(StoreError::Backend(ref msg)) if msg.contains("invalid passfile")
        ));
        assert!(
            role_url_with_passfile(url, "spawn_reader", Some(&pf))
                .unwrap_err()
                .contains("invalid passfile")
        );
        assert!(matches!(
            super::cluster_identity_with_passfile(url, Some(&pf)),
            Err(StoreError::Backend(ref msg)) if msg.contains("invalid passfile")
        ));
        assert!(
            super::parallel_query_probe_with_passfile(url, Duration::from_secs(1), Some(&pf))
                .unwrap_err()
                .error
                .contains("invalid passfile")
        );
        let mut attempts = 0u32;
        assert!(matches!(
            acquire_server_migration_lock_with::<(), _, _>(
                url,
                Some(&pf),
                5,
                |_| {
                    attempts += 1;
                    Ok(())
                },
                |_| panic!("bad passfile must not retry"),
            ),
            Err(StoreError::Backend(ref msg)) if msg.contains("invalid passfile")
        ));
        assert_eq!(attempts, 0);
        let _ = std::fs::remove_dir_all(&dir);

        let cfg_err = postgres::Config::new()
            .connect(NoTls)
            .err()
            .expect("empty config must fail");
        assert!(matches!(
            super::classify_maintenance_connect_error(&cfg_err),
            LockAttemptFailure::Fatal(ref msg) if msg.contains("invalid configuration")
        ));
        assert!(matches!(
            super::classify_lock_query_error(&cfg_err),
            LockAttemptFailure::Fatal(ref msg) if msg.contains("invalid configuration")
        ));
        assert!(matches!(
            super::backend(&cfg_err),
            StoreError::Backend(ref msg) if msg.contains("invalid configuration")
        ));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        let refused = postgres::Config::new()
            .host("127.0.0.1")
            .port(port)
            .user("spawn")
            .dbname("spawn")
            .connect(NoTls)
            .err()
            .expect("closed port must refuse");
        assert!(super::is_transient_driver_error(&refused), "{refused}");
        assert!(matches!(
            super::backend(&refused),
            StoreError::Unreachable(_)
        ));
        assert!(matches!(
            super::classify_maintenance_connect_error(&refused),
            LockAttemptFailure::Transient
        ));
    }

    #[test]
    fn server_migration_lock_treats_sqlstate_55000_as_inaccessible_maintenance_db() {
        struct DropDb(Client, String);
        impl Drop for DropDb {
            fn drop(&mut self) {
                let _ = self.0.batch_execute(&format!(
                    "drop database if exists {}",
                    super::quote_pg_ident(&self.1)
                ));
            }
        }
        let Ok(url) = std::env::var(crate::testing::TEST_DATABASE_URL) else {
            return;
        };
        let config =
            crate::passfile::config(&url, crate::testing::test_passfile().as_deref()).expect("cfg");
        let mut admin = config.connect(NoTls).expect("connect");
        let locked_db = format!(
            "spawn_maint_55000_{}_{}",
            std::process::id(),
            unique_nanos()
        );
        admin
            .batch_execute(&format!(
                "create database {} allow_connections = false",
                super::quote_pg_ident(&locked_db)
            ))
            .expect("create closed db");
        let _guard = DropDb(admin, locked_db.clone());
        let res = super::server_migration_lock_in(
            &url,
            &locked_db,
            crate::testing::test_passfile().as_deref(),
        );
        assert!(
            matches!(
                res,
                Ok(ServerMigrationLock::Fallback(
                    MigrationLockFallback::MaintenanceDbInaccessible
                ))
            ),
            "SQLSTATE 55000 must fall back, not fail"
        );
        let _ = config.get_dbname();
    }

    #[test]
    fn connect_in_schema_preserves_mixed_case_and_reserved_keyword_identifiers() {
        struct SchemaDrop(String, Vec<String>);
        impl Drop for SchemaDrop {
            fn drop(&mut self) {
                if let Ok(mut client) =
                    crate::passfile::config(&self.0, crate::testing::test_passfile().as_deref())
                        .and_then(|c| {
                            c.connect(NoTls)
                                .map_err(crate::passfile::PassfileConfigError::InvalidUrl)
                        })
                {
                    for name in &self.1 {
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
        let schema_63: String = format!("s{}_{}", std::process::id(), "k".repeat(60))
            .chars()
            .take(MAX_SCHEMA_NAME_BYTES)
            .collect();
        let schema_64 = format!("{schema_63}x");
        assert!(
            super::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema_64,
                &crate::testing::test_connect_options(),
            )
            .is_err()
        );
        let mixed = format!("CaseProbe_{}", std::process::id());
        let keyword = "select".to_string();
        let _cleanup = SchemaDrop(
            url.clone(),
            vec![mixed.clone(), keyword.clone(), schema_63.clone()],
        );
        for candidate in [&mixed, &keyword, &schema_63] {
            let store = super::PostgresStore::connect_in_schema_with_options(
                &url,
                candidate,
                &crate::testing::test_connect_options(),
            )
            .expect("connect_in_schema");
            assert_eq!(current_schema_name(&store), *candidate);
            assert_eq!(
                current_schema_name(&store.new_connection().expect("new_connection")),
                *candidate
            );
            assert_eq!(
                current_schema_name(
                    &store
                        .connector(Duration::from_secs(5))
                        .connect()
                        .expect("connector")
                ),
                *candidate
            );
        }
    }

    #[test]
    fn in_migrated_tx_retries_deadlock_and_serialization_failures() {
        let schema = crate::testing::TestSchema::new("in_migrated_tx_retry");
        let store = schema.store();
        for sqlstate in ["40P01", "40001"] {
            let mut attempts = 0u32;
            let got = store
                .in_migrated_tx(|tx| {
                    attempts += 1;
                    if attempts == 1 {
                        let sql = format!(
                            "do $$ begin raise exception 'simulated race' using errcode = '{sqlstate}'; end $$;"
                        );
                        tx.batch_execute(&sql).map_err(|e| super::backend(&e))?;
                    }
                    let v: i32 = tx
                        .query_one("select 42", &[])
                        .map_err(|e| super::backend(&e))?
                        .get(0);
                    Ok(v)
                })
                .expect("retries concurrency sqlstate");
            assert_eq!((got, attempts), (42, 2), "sqlstate {sqlstate}");
        }
    }
}
