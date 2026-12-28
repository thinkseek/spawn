//! Public `spawn-node` v1 HTTP gateway: validates framing, rate limits, clock
//! skew, Ed25519 signatures, runs verify-then-commit `spawn_node_gw_*` calls,
//! streams results/artifacts, and signs JSON responses with the primary key.

use std::io::{self, BufRead as _, Read as _};
use std::net::{IpAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use spawn_node_proto::agent_events::{NodeAgentEventsAnswer, NodeAgentEventsPush, ledger_payload};
use spawn_node_proto::codec::{parse_decimal, sha256, sha256_hex};
use spawn_node_proto::enroll::{EnrollAnswer, EnrollRequest};
use spawn_node_proto::envelope::{REQUEST_HEADERS, is_clock_skewed, strip_public_prefix};
use spawn_node_proto::grant::{
    ArtifactRole, ArtifactUrl, Grant, GrantInputs, JobKind, SignedGrant,
};
use spawn_node_proto::heartbeat::{
    Ack, Beat, FEATURE_USAGE_REPORT, FEATURE_USAGE_REPORT_VERSION, GateToolchainOffer, Release,
};
use spawn_node_proto::json::{self, OrderedMap};
use spawn_node_proto::response::{
    HEADER_PRIMARY_KEY, HEADER_PRIMARY_SIG, RefusalBody, RequestId, sign_response,
};
use spawn_node_proto::result::ResultMeta;
use spawn_node_proto::spec::{Holds, NodeSpec, spec_sha256};
use spawn_node_proto::usage_buckets::{NodeUsageAnswer, NodeUsagePush};
use spawn_node_proto::{
    Checked, Envelope, Limit, Method, PublicKey, Refusal, SigningKey, VERSION, Verb, check_request,
};
use spawn_postgres::{Committed, NodeEnroll, PostgresStore, ResultPreflight};

use crate::artifacts::{self, Miss, REGISTRY_MANIFEST};
use crate::cache::KeyCache;
use crate::cas_sync::{JobGrants, StagingBudget};
use crate::dbpool::{PgPool, PooledStore};
use crate::http::{self, HandleOutcome, Request, Response, UpgradeResponse};
use crate::limits::{Class, Limiter, Rates};
use crate::results::{self, InFlight, Stored};
use crate::s3_offload::S3Offload;
use crate::span;
use crate::terminal_bridge::{TerminalBridge, UpgradeAdmission, ws_accept_key};

/// Gateway clock returning Unix milliseconds.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;
/// Factory opening a `spawn_node_gateway` PostgreSQL connection.
pub type Connector = Arc<dyn Fn() -> Result<PostgresStore, String> + Send + Sync>;

/// System wall clock in Unix milliseconds.
pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    })
}

/// Construction parameters for [`Gateway`].
pub struct Settings {
    /// Primary Ed25519 signing key for gateway responses and grants.
    pub primary: SigningKey,
    /// Cell IDs accepted by this gateway.
    pub cells: Vec<String>,
    /// Optional reverse-proxy URL prefix stripped before routing.
    pub public_prefix: String,
    /// Artifact blobs and manifest root directory.
    pub artifacts: PathBuf,
    /// Job result spool directory.
    pub results: PathBuf,
    /// Optional D6 CAS root directory.
    pub cas_dir: Option<PathBuf>,
    /// Per-job/global staging byte caps and TTL for CAS uploads.
    pub staging_limits: crate::cas_sync::StagingLimits,
    /// Opt-in S3/R2/COS offload mirror and presigner.
    pub s3_offload: Option<Arc<S3Offload>>,
    /// Optional non-secret `SRW1` X25519 recipient public key (`srw1pub_...`).
    pub raw_archive_pubkey: Option<String>,
    /// Optional local immutable directory for `SRW1` raw session segments.
    pub raw_sessions_dir: Option<PathBuf>,
    /// Clock source for timestamps and signatures.
    pub clock: Clock,
    /// PostgreSQL store connector for the shared pool.
    pub connector: Connector,
    /// Maximum live connections in the shared PostgreSQL pool.
    pub db_pool: usize,
    /// Per-attempt pool acquire timeout in milliseconds.
    pub db_acquire_ms: u64,
}

const NODE_AUTH_LOCK_STRIPES: usize = 256;

/// Response header carrying the stable reason code for a `503 busy` refusal.
/// The signed body keeps `error: "busy"`, so the server-error fingerprint and
/// alert matching are unchanged while on-wire/log evidence distinguishes the
/// cause (pool saturation, cold-connect settle/connector failure, query error,
/// upgrade admission).
const HEADER_UNAVAILABLE_REASON: &str = "X-Spawn-Unavailable-Reason";
/// Reason for a non-pool gateway-local `503 busy` path without a more specific
/// classifier (spool, manifest, framing-adjacent storage failures).
const REASON_UNAVAILABLE: &str = "unavailable";
/// Reason for a ledger query failure (statement/lock timeout, SQLSTATE error).
const REASON_QUERY_ERROR: &str = "query_error";
/// Reason for a heartbeat ledger call that exhausted bounded timeout retries
/// (statement/lock cancellation). Distinct from the generic [`REASON_QUERY_ERROR`]
/// so dump-window timeout episodes stay identifiable in logs and headers.
const REASON_QUERY_TIMEOUT: &str = "query_timeout";
/// Reason for `UpgradeAdmission::Busy` (replay-entry table saturated).
const REASON_UPGRADE_BUSY: &str = "upgrade_admission_busy";
/// Total wall-clock budget for one heartbeat's database waits: pool
/// acquisition (saturation and connector retries) and ledger timeout retries
/// share this deadline. Each connect/statement attempt keeps its own timeout
/// (5 s connect/statement, 4 s lock), so the deadline bounds retry
/// scheduling and backoffs rather than interrupting an in-flight attempt.
const HEARTBEAT_WAIT_BUDGET: Duration = Duration::from_secs(15);
/// Additional heartbeat ledger attempts after a statement/lock-timeout
/// cancellation. The beat runs in one transaction and is seq-guarded, so the
/// aborted statement left no committed write and re-running is safe.
const HEARTBEAT_LEDGER_RETRIES: u32 = 2;

/// Shared node gateway state accessed by HTTP workers.
pub struct Gateway {
    primary: SigningKey,
    cells: Vec<String>,
    public_prefix: String,
    artifacts: PathBuf,
    results: PathBuf,
    pub(crate) cas: Option<Arc<spawn_cas::Store>>,
    pub(crate) cas_staging: Arc<StagingBudget>,
    pub(crate) cas_grants: Arc<JobGrants>,
    s3_offload: Option<Arc<S3Offload>>,
    raw_archive_pubkey: Option<String>,
    raw_archive_key_id: Option<String>,
    raw_sessions_dir: PathBuf,
    clock: Clock,
    db_pool: Arc<PgPool>,
    pub(crate) keys: Arc<KeyCache>,
    auth_epoch_lock: RwLock<()>,
    node_auth_locks: Box<[Mutex<()>]>,
    limiter: Limiter,
    in_flight: Arc<InFlight>,
    terminal_bridge: Arc<TerminalBridge>,
    spool: results::Spool,
    db_calls: AtomicU64,
}

pub(crate) struct NodeAuthGuard<'a> {
    _node_guard: std::sync::MutexGuard<'a, ()>,
    _epoch_guard: std::sync::RwLockReadGuard<'a, ()>,
}

/// Response-binding `(node_id, boot_id, seq)` extracted from well-formed request headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rid {
    /// Lowercase 64-hex node identifier, or empty.
    pub node_id: String,
    /// Lowercase 32-hex boot identifier, or empty.
    pub boot_id: String,
    /// Parsed decimal sequence number, or `0`.
    pub seq: u64,
}

impl Rid {
    /// Borrows the response-binding identity tuple for signing.
    pub fn id(&self) -> RequestId<'_> {
        RequestId {
            node_id: &self.node_id,
            boot_id: &self.boot_id,
            seq: self.seq,
        }
    }

    fn of(request: &Request<'_>) -> Self {
        let hex = |name: &str, len: usize| {
            request
                .header(name)
                .filter(|v| spawn_node_proto::codec::is_lower_hex(v, len))
                .unwrap_or_default()
                .to_string()
        };
        Self {
            node_id: hex(spawn_node_proto::envelope::HEADER_NODE_ID, 64),
            boot_id: hex(spawn_node_proto::envelope::HEADER_BOOT, 32),
            seq: request
                .header(spawn_node_proto::envelope::HEADER_SEQ)
                .and_then(|v| parse_decimal(v).ok())
                .unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    Refuse(Refusal),
    NotFound,
    /// A `503 busy` refusal whose precise failure class is carried as a stable
    /// reason code (see [`dbpool::REASON_POOL_BUSY`] and friends). The body
    /// `error` stays `busy` so the alert fingerprint `97741f3ff4db386a` is
    /// unchanged; the code is emitted in logs and the diagnostic response header.
    Busy(&'static str),
}

impl From<Refusal> for Answer {
    fn from(refusal: Refusal) -> Self {
        Self::Refuse(refusal)
    }
}

pub(crate) type Flow = Result<Response, Answer>;

#[derive(Clone, Copy)]
pub(crate) struct Call<'c, 'a> {
    pub(crate) checked: &'c Checked<'a>,
    pub(crate) now: u64,
    pub(crate) rid: &'c Rid,
}

pub(crate) const BAD: Answer = Answer::Refuse(Refusal::BadRequest);

/// `POST /node/v1/spec` response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecAnswer {
    /// Protocol version (`1`).
    pub v: u64,
    /// Server timestamp in Unix milliseconds.
    pub server_time_ms: u64,
    /// False when the ledger already held this spec.
    pub changed: bool,
}

/// `POST /node/v1/jobs/<job_id>/result` response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultAnswer {
    /// Protocol version (`1`).
    pub v: u64,
    /// Server timestamp in Unix milliseconds.
    pub server_time_ms: u64,
    /// Job identifier.
    pub job_id: String,
    /// Lease epoch of the recorded result.
    pub lease_epoch: u64,
}

#[derive(Debug, Deserialize)]
struct LedgerGrant {
    job_id: String,
    lease_epoch: u64,
    kind: String,
    #[serde(default)]
    cost: Option<OrderedMap<u64>>,
    #[serde(default)]
    attempt: Option<u64>,
    #[serde(default)]
    spec: Value,
    #[serde(default)]
    needs_baseline: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct JobSpec {
    timeout_s: Option<u64>,
    inputs: Option<Value>,
    env: Option<OrderedMap<String>>,
    requires: Option<Holds>,
    artifact_urls: Option<Vec<ArtifactUrl>>,
}

fn field_as<T: serde::de::DeserializeOwned>(answer: &Value, name: &str) -> Result<T, String> {
    serde_json::from_value(answer[name].clone()).map_err(|e| format!("{name}: {e}"))
}

fn release_from_answer(answer: &Value) -> Result<Option<Release>, String> {
    let release = field_as::<Option<Release>>(answer, "release")?;
    if let Some(release) = &release {
        release.validate().map_err(|e| format!("release: {e:?}"))?;
    }
    Ok(release)
}

fn gate_toolchain_from_answer(answer: &Value) -> Result<Option<GateToolchainOffer>, String> {
    let offer = field_as::<Option<GateToolchainOffer>>(answer, "gate_toolchain")?;
    if let Some(offer) = &offer {
        offer
            .validate()
            .map_err(|e| format!("gate_toolchain: {e:?}"))?;
    }
    Ok(offer)
}

impl Gateway {
    /// Constructs a [`Gateway`] after acquiring the exclusive results spool lock.
    pub fn new(settings: Settings) -> io::Result<Self> {
        let spool = results::Spool::open(&settings.results, results::SPOOL_CAP_BYTES)?;
        let cas = settings.cas_dir.and_then(|dir| {
            std::fs::create_dir_all(&dir).ok()?;
            spawn_cas::Store::open(dir).ok().map(Arc::new)
        });
        let keys = Arc::new(KeyCache::default());
        let db_pool = Arc::new(PgPool::with_acquire_timeout(
            settings.connector,
            settings.db_pool,
            std::time::Duration::from_millis(settings.db_acquire_ms),
        ));
        let terminal_bridge = Arc::new(
            TerminalBridge::with_key_cache(Arc::clone(&keys)).with_runtime(Arc::clone(&db_pool)),
        );
        let raw_archive_key_id = settings.raw_archive_pubkey.as_deref().and_then(|raw| {
            spawn_node_proto::raw_archive::ArchivePublicKey::parse(raw)
                .ok()
                .map(|pk| pk.key_id())
        });
        let raw_sessions_dir = settings
            .raw_sessions_dir
            .unwrap_or_else(|| settings.artifacts.join("raw-sessions"));
        Ok(Self {
            primary: settings.primary,
            cells: settings.cells,
            public_prefix: settings.public_prefix,
            artifacts: settings.artifacts,
            results: settings.results,
            cas,
            cas_staging: Arc::new(StagingBudget::new(settings.staging_limits)),
            cas_grants: Arc::new(JobGrants::new()),
            s3_offload: settings.s3_offload,
            raw_archive_pubkey: settings.raw_archive_pubkey,
            raw_archive_key_id,
            raw_sessions_dir,
            clock: settings.clock,
            db_pool,
            keys,
            auth_epoch_lock: RwLock::new(()),
            node_auth_locks: (0..NODE_AUTH_LOCK_STRIPES)
                .map(|_| Mutex::new(()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            limiter: Limiter::default(),
            in_flight: Arc::new(InFlight::default()),
            terminal_bridge,
            spool,
            db_calls: AtomicU64::new(0),
        })
    }

    pub(crate) fn lock_node_auth(&self, node_id: &str) -> NodeAuthGuard<'_> {
        let epoch_guard = self
            .auth_epoch_lock
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hash = node_id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3_u64)
        });
        let idx = usize::try_from(hash % (self.node_auth_locks.len() as u64)).unwrap_or(0);
        NodeAuthGuard {
            _node_guard: crate::lock(&self.node_auth_locks[idx]),
            _epoch_guard: epoch_guard,
        }
    }

    fn lock_enroll_auth(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.auth_epoch_lock
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn evict_enrolled_node(&self, node_id: &str, node_name: Option<&str>) {
        for old_id in self.keys.evict_by_id_or_name(node_id, node_name) {
            self.terminal_bridge.evict_node(&old_id);
        }
        self.terminal_bridge.evict_node(node_id);
        if let Some(name) = node_name {
            self.terminal_bridge.evict_node_name(name);
        }
    }

    fn publish_verified_key(
        &self,
        node_id: &str,
        key: PublicKey,
        boot_id: &str,
        node_name: Option<&str>,
    ) {
        for old_id in
            self.keys
                .insert_with_name(node_id, key, boot_id, node_name.map(str::to_owned))
        {
            self.terminal_bridge.evict_node(&old_id);
        }
        if let Some(name) = node_name {
            self.terminal_bridge.remember_node_name(name);
            self.terminal_bridge.evict_node_name_if_other(name, node_id);
        }
    }

    /// Swaps rate-limit allowances in place.
    pub fn set_rates(&self, rates: Rates) {
        self.limiter.set_rates(rates);
    }

    /// Active rate-limit allowances.
    pub fn rates(&self) -> Rates {
        self.limiter.rates()
    }

    /// Primary Ed25519 public key.
    pub fn primary_key(&self) -> PublicKey {
        self.primary.public_key()
    }

    /// Total database calls made so far.
    pub fn db_calls(&self) -> u64 {
        self.db_calls.load(Ordering::SeqCst)
    }

    /// Current shared-pool occupancy and busy-timeout counters for status
    /// surfaces (capacity, live, idle, timeouts, retries).
    pub fn db_pool_stats(&self) -> crate::dbpool::PoolStats {
        self.db_pool.stats()
    }

    /// Pre-connects idle database connections up to the pool capacity before
    /// the HTTP listener accepts traffic.
    ///
    /// `timeout` bounds the startup wait; the number of connections established
    /// is returned. If no connection can be established within `timeout`, the
    /// error is returned so the entrypoint fails closed and lets the supervisor
    /// restart the process rather than serving a cold pool. Must be called
    /// before [`spawn`] starts accepting requests.
    pub fn warm_up(&self, timeout: std::time::Duration) -> Result<usize, String> {
        Arc::clone(&self.db_pool).warm_up(timeout)
    }

    /// Shared in-flight result tracker for the admin bridge.
    pub fn in_flight(&self) -> Arc<InFlight> {
        Arc::clone(&self.in_flight)
    }

    /// Shared persistent node WebSocket terminal bridge.
    pub fn terminal_bridge(&self) -> Arc<TerminalBridge> {
        Arc::clone(&self.terminal_bridge)
    }

    /// Node public-key cache.
    pub fn keys(&self) -> &KeyCache {
        &self.keys
    }

    pub(crate) fn raw_archive_key_id(&self) -> Option<&str> {
        self.raw_archive_key_id.as_deref()
    }

    pub(crate) fn raw_sessions_dir(&self) -> &std::path::Path {
        &self.raw_sessions_dir
    }

    pub(crate) fn raw_sessions_s3(&self) -> Option<&S3Offload> {
        self.s3_offload.as_deref()
    }

    /// Builds a response signed with the primary key over `status`, `rid`, `now`, and `body`.
    pub fn signed(&self, status: u16, rid: &Rid, now: u64, body: Vec<u8>) -> Response {
        let sig = sign_response(&self.primary, status, rid.id(), now, &body);
        Response::bytes(status, body)
            .header("Content-Type", "application/json")
            .header(HEADER_PRIMARY_KEY, sig.primary_key)
            .header(HEADER_PRIMARY_SIG, sig.sig)
    }

    /// Builds a signed protocol refusal response.
    pub fn refusal(&self, refusal: Refusal, rid: &Rid, now: u64) -> Response {
        let mut response = self.signed(
            refusal.status(),
            rid,
            now,
            RefusalBody::new(refusal, now).to_bytes(),
        );
        if refusal == Refusal::Unavailable {
            response = response.header(HEADER_UNAVAILABLE_REASON, REASON_UNAVAILABLE);
        }
        response
    }

    /// Builds a signed `503 busy` response tagged with a specific reason code.
    fn unavailable(&self, reason: &'static str, rid: &Rid, now: u64) -> Response {
        let response = self.signed(
            Refusal::Unavailable.status(),
            rid,
            now,
            RefusalBody::new(Refusal::Unavailable, now).to_bytes(),
        );
        response.header(HEADER_UNAVAILABLE_REASON, reason)
    }

    fn not_found(&self, rid: &Rid, now: u64) -> Response {
        let body = RefusalBody {
            v: VERSION,
            error: "not_found".to_string(),
            server_time_ms: now,
        };
        self.signed(404, rid, now, body.to_bytes())
    }

    /// Handles a standard HTTP request.
    pub fn handle(&self, request: &mut Request<'_>) -> Response {
        match self.handle_or_upgrade(request) {
            HandleOutcome::Response(response) => response,
            HandleOutcome::Upgrade(_) => {
                self.refusal(Refusal::BadRequest, &Rid::of(request), (self.clock)())
            }
        }
    }

    /// Handles one request, upgrading `GET /node/v1/terminal-bridge` when authorized.
    pub fn handle_or_upgrade(&self, request: &mut Request<'_>) -> HandleOutcome {
        let (now, rid) = ((self.clock)(), Rid::of(request));
        match self.route_outcome(request, now, &rid) {
            Ok(outcome) => outcome,
            Err(Answer::Refuse(refusal)) => {
                HandleOutcome::Response(self.refusal(refusal, &rid, now))
            }
            Err(Answer::Busy(reason)) => {
                HandleOutcome::Response(self.unavailable(reason, &rid, now))
            }
            Err(Answer::NotFound) => HandleOutcome::Response(self.not_found(&rid, now)),
        }
    }

    fn preflight_request(
        &self,
        request: &Request<'_>,
        now: u64,
    ) -> Result<(String, Verb, u64), Answer> {
        let Some(target) = strip_public_prefix(&request.target, &self.public_prefix) else {
            return Err(if crate::admin::is_internal(&request.target) {
                Answer::NotFound
            } else {
                BAD
            });
        };
        if crate::admin::is_internal(target) {
            return Err(Answer::NotFound);
        }
        let target = target.to_string();
        let method = Method::parse(&request.method).map_err(|_| BAD)?;
        let verb = Verb::route(method, &target).map_err(|_| BAD)?;
        if REQUEST_HEADERS
            .iter()
            .any(|name| request.header_count(name) > 1)
        {
            return Err(BAD);
        }
        let envelope = Envelope::from_headers(|name| request.header(name)).map_err(|_| BAD)?;
        if (verb == Verb::Enroll) != (envelope.seq == 0) {
            return Err(BAD);
        }
        let len = content_length(request, method)?;
        if len > verb.body_cap() as u64 {
            return Err(match verb {
                Verb::Result { .. }
                | Verb::RawSessionSegment
                | Verb::CasObjectPut { .. }
                | Verb::CasBatchPut { .. }
                | Verb::CasBatchGet => Refusal::TooLarge.into(),
                _ => BAD,
            });
        }
        if !self
            .limiter
            .allow_source(verb_class(&verb), source_address(request))
        {
            return Err(Refusal::RateLimited.into());
        }
        if is_clock_skewed(envelope.ts_ms, now) {
            return Err(Refusal::ClockSkew.into());
        }
        Ok((target, verb, len))
    }

    fn route_outcome(
        &self,
        request: &mut Request<'_>,
        now: u64,
        rid: &Rid,
    ) -> Result<HandleOutcome, Answer> {
        let (target, verb, len) = self.preflight_request(request, now)?;
        let body = read_signed_body(request, &verb, len)?;
        let checked = check_request(&request.method, &target, |name| request.header(name), &body)
            .map_err(|e| Answer::Refuse(e.refusal()))?;
        if matches!(verb, Verb::TerminalBridge) {
            return self
                .terminal_bridge_upgrade(request, &checked, now, rid)
                .map(HandleOutcome::Upgrade);
        }
        let response = match &verb {
            Verb::Enroll => self.enroll(&checked, now, rid),
            Verb::Heartbeat => self.beat(&checked, now, rid),
            Verb::Spec => self.spec(&checked, now, rid),
            Verb::AgentEvents => self.agent_events(&checked, now, rid),
            Verb::UsageBuckets => self.usage_buckets(&checked, now, rid),
            Verb::Result { job_id } => self.result(
                request,
                &Call {
                    checked: &checked,
                    now,
                    rid,
                },
                len,
                job_id,
            ),
            Verb::Artifact(_) => self.artifact(request, &checked),
            Verb::RegistryManifest => self.manifest(&checked, now, rid),
            Verb::CasHave => self.handle_cas_have(&checked, now, rid),
            Verb::CasObjectGet { digest, query } => {
                self.handle_cas_object_get(&checked, digest, query, now)
            }
            Verb::CasObjectPut { digest, query } => {
                self.handle_cas_object_put(&checked, digest, query, now, rid)
            }
            Verb::CasBatchGet => self.handle_cas_batch_get(&checked, now, rid),
            Verb::CasBatchPut { query } => self.handle_cas_batch_put(&checked, query, now, rid),
            Verb::Checkpoint { job_id } => self.handle_checkpoint(&checked, job_id, now, rid),
            Verb::RawSessionSegment => self.handle_raw_session_segment(
                request,
                &Call {
                    checked: &checked,
                    now,
                    rid,
                },
                len,
            ),
            Verb::TerminalBridge => unreachable!(),
        }?;
        Ok(HandleOutcome::Response(response))
    }

    fn terminal_bridge_upgrade(
        &self,
        request: &Request<'_>,
        checked: &Checked<'_>,
        now: u64,
        rid: &Rid,
    ) -> Result<UpgradeResponse, Answer> {
        let node_name = self.require_cached(checked)?.ok_or(Refusal::BeatFirst)?;
        if !request.has_header_token("Connection", "upgrade")
            || !request.has_header_token("Upgrade", "websocket")
            || request.header("Sec-WebSocket-Version").map(str::trim) != Some("13")
            || !request.has_header_token(
                "Sec-WebSocket-Protocol",
                spawn_node_proto::terminal_bridge::BRIDGE_WS_SUBPROTOCOL,
            )
        {
            return Err(BAD);
        }
        let accept = request
            .header("Sec-WebSocket-Key")
            .and_then(ws_accept_key)
            .ok_or(BAD)?;
        let bridge = self.terminal_bridge();
        let admission = match bridge.admit_upgrade_seq(
            &checked.envelope.node_id,
            &checked.envelope.boot_id,
            checked.envelope.seq,
        ) {
            UpgradeAdmission::Admitted(a) => a,
            UpgradeAdmission::BeatFirst => return Err(Refusal::BeatFirst.into()),
            UpgradeAdmission::Replay => return Err(Refusal::Replay.into()),
            UpgradeAdmission::Busy => {
                eprintln!(
                    "spawn-node-gateway: unavailable reason={REASON_UPGRADE_BUSY} node={} boot={} seq={} (upgrade replay table saturated)",
                    checked.envelope.node_id, checked.envelope.boot_id, checked.envelope.seq
                );
                return Err(Answer::Busy(REASON_UPGRADE_BUSY));
            }
        };
        let sig = sign_response(&self.primary, 101, rid.id(), now, &[]);
        let (node_id, boot_id) = (
            checked.envelope.node_id.clone(),
            checked.envelope.boot_id.clone(),
        );
        Ok(UpgradeResponse {
            headers: vec![
                ("Upgrade".into(), "websocket".into()),
                ("Connection".into(), "Upgrade".into()),
                ("Sec-WebSocket-Accept".into(), accept),
                (
                    "Sec-WebSocket-Protocol".into(),
                    spawn_node_proto::terminal_bridge::BRIDGE_WS_SUBPROTOCOL.into(),
                ),
                (
                    spawn_node_proto::terminal_bridge::HEADER_SERVER_TIME_MS.into(),
                    now.to_string(),
                ),
                (HEADER_PRIMARY_KEY.into(), sig.primary_key),
                (HEADER_PRIMARY_SIG.into(), sig.sig),
            ],
            on_upgrade: Box::new(move |socket, leftover| {
                bridge.attach_admitted_node(
                    &node_id, &boot_id, &node_name, admission, socket, leftover,
                );
            }),
        })
    }

    /// Debits the authenticated node's rate-limit bucket.
    ///
    /// Must only be called after the request signature has verified against
    /// the cached or pinned node key.
    fn charge_authenticated_node(&self, checked: &Checked<'_>) -> Result<(), Answer> {
        if self
            .limiter
            .allow_node(verb_class(&checked.verb), &checked.envelope.node_id)
        {
            Ok(())
        } else {
            Err(Refusal::RateLimited.into())
        }
    }

    pub(crate) fn cached_key(&self, node_id: &str) -> Option<PublicKey> {
        self.keys.get(node_id).map(|cached| cached.key)
    }

    pub(crate) fn verify_cached(&self, checked: &Checked<'_>) -> Result<Option<PublicKey>, Answer> {
        match self.keys.get(&checked.envelope.node_id) {
            Some(cached) => {
                checked
                    .verify(&cached.key)
                    .map_err(|_| Answer::from(Refusal::BadSignature))?;
                self.charge_authenticated_node(checked)?;
                Ok(Some(cached.key))
            }
            None => Ok(None),
        }
    }

    pub(crate) fn require_cached(&self, checked: &Checked<'_>) -> Result<Option<String>, Answer> {
        let cached = self
            .keys
            .get(&checked.envelope.node_id)
            .filter(|c| c.boot_id == checked.envelope.boot_id)
            .ok_or(Answer::Refuse(Refusal::BeatFirst))?;
        checked
            .verify(&cached.key)
            .map_err(|_| Answer::from(Refusal::BadSignature))?;
        self.charge_authenticated_node(checked)?;
        Ok(cached.node_name)
    }

    pub(crate) fn serves(&self, cell_id: &str) -> bool {
        self.cells.iter().any(|cell| cell == cell_id)
    }

    pub(crate) fn ledger<T, E: std::fmt::Display>(
        &self,
        call: impl FnOnce(&PostgresStore) -> Result<T, E>,
    ) -> Result<T, Answer> {
        let mut pooled = self.acquire_ledger()?;
        Self::run_ledger(&mut pooled, call)
    }

    /// Checks out a pool connection with bounded busy/connector retries and
    /// counts the ledger call. Callers that additionally take a per-node auth
    /// stripe must acquire the connection **before** that lock so a
    /// saturation wait (which can run for seconds) never blocks other nodes
    /// sharing the stripe or enroll's epoch write.
    pub(crate) fn acquire_ledger(&self) -> Result<PooledStore<'_>, Answer> {
        self.acquire_ledger_until(Instant::now() + crate::dbpool::DEFAULT_ACQUIRE_BUDGET)
    }

    /// Checks out a pool connection, stopping the retry phase at `deadline`.
    /// The heartbeat shares one total budget between acquisition and its
    /// ledger timeout retries.
    pub(crate) fn acquire_ledger_until(
        &self,
        deadline: Instant,
    ) -> Result<PooledStore<'_>, Answer> {
        self.db_calls.fetch_add(1, Ordering::SeqCst);
        let budget = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        // Retry pool-busy timeouts and connector establishment failures with
        // bounded jittered backoff; the classes stay distinguishable through
        // the stable reason code. Cold-connect settle and unknown setup errors
        // still surface immediately.
        self.db_pool
            .acquire_with_recovery(
                crate::dbpool::DEFAULT_ACQUIRE_RETRIES,
                crate::dbpool::DEFAULT_CONNECTOR_RETRIES,
                crate::dbpool::RETRY_BACKOFF_BASE,
                budget,
            )
            .map_err(|err| {
                let reason = crate::dbpool::acquire_failure_reason(&err);
                let stats = self.db_pool.stats();
                eprintln!(
                    "spawn-node-gateway: unavailable reason={reason} (pool live={}/{} idle={} connecting={}): {err}",
                    stats.live, stats.capacity, stats.idle, stats.connecting
                );
                Answer::Busy(reason)
            })
    }

    /// Runs a ledger call on an already-checked-out connection, mapping query
    /// failures to [`Refusal::Unavailable`] and discarding the suspect connection.
    pub(crate) fn run_ledger<T, E: std::fmt::Display>(
        pooled: &mut PooledStore<'_>,
        call: impl FnOnce(&PostgresStore) -> Result<T, E>,
    ) -> Result<T, Answer> {
        call(pooled.get()).map_err(|err| {
            let stats = pooled.stats();
            eprintln!(
                "spawn-node-gateway: unavailable reason={REASON_QUERY_ERROR} (pool live={}/{} idle={} connecting={}): {err}",
                stats.live, stats.capacity, stats.idle, stats.connecting
            );
            pooled.discard();
            Answer::Busy(REASON_QUERY_ERROR)
        })
    }

    /// Runs the heartbeat ledger call, retrying bounded statement/lock-timeout
    /// cancellations within `deadline`.
    ///
    /// A `57014`/`55P03` cancellation aborts only the call's transaction (the
    /// `postgres` client rolls it back when the transaction guard drops), and
    /// `spawn_node_gw_beat` writes under a monotonic `(node, boot, seq)`
    /// guard, so the same call is safe to re-run on the same connection; the
    /// auth stripe is held across the retry, so the pool is never re-acquired
    /// under the stripe (preserving pool-before-auth lock order). Any other
    /// error, and a timeout after the retry budget/deadline, discards the
    /// connection and maps to `503 busy` with a stable reason code; the signed
    /// body stays `{"error":"busy"}`.
    pub(crate) fn run_beat_ledger<S, T, E>(
        pooled: &mut PooledStore<'_, S>,
        deadline: Instant,
        max_retries: u32,
        base_backoff: Duration,
        mut call: impl FnMut(&S) -> Result<T, E>,
    ) -> Result<T, Answer>
    where
        S: Send + 'static,
        E: std::fmt::Display,
    {
        let mut retry = 0u32;
        loop {
            match call(pooled.get()) {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let text = error.to_string();
                    let timeout_class = spawn_postgres::query_timeout_failure_text(&text);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let can_retry =
                        timeout_class && retry < max_retries && remaining > Duration::ZERO;
                    if can_retry {
                        let wait =
                            crate::dbpool::jittered_backoff(base_backoff, retry).min(remaining);
                        let stats = pooled.stats();
                        eprintln!(
                            "spawn-node-gateway: ledger timeout reason={REASON_QUERY_TIMEOUT} attempt={}/{} (pool live={}/{} idle={} connecting={}): {text}; retrying",
                            retry + 1,
                            max_retries + 1,
                            stats.live,
                            stats.capacity,
                            stats.idle,
                            stats.connecting
                        );
                        if wait > Duration::ZERO {
                            std::thread::sleep(wait);
                        }
                        retry += 1;
                        continue;
                    }
                    let reason = if timeout_class {
                        REASON_QUERY_TIMEOUT
                    } else {
                        REASON_QUERY_ERROR
                    };
                    let stats = pooled.stats();
                    eprintln!(
                        "spawn-node-gateway: unavailable reason={reason} (pool live={}/{} idle={} connecting={}): {text}",
                        stats.live, stats.capacity, stats.idle, stats.connecting
                    );
                    pooled.discard();
                    return Err(Answer::Busy(reason));
                }
            }
        }
    }

    /// Runs a verify-then-commit node ledger call under the per-node auth stripe,
    /// returning `Err((verified, answer))` so CAS callers can clean up verified refusals.
    pub(crate) fn verified_ledger_call<E: std::fmt::Display>(
        &self,
        checked: &Checked<'_>,
        cached_key: Option<PublicKey>,
        insert_key: bool,
        call: impl FnOnce(&PostgresStore, &mut dyn FnMut(&Value) -> bool) -> Result<Committed<Value>, E>,
    ) -> Result<(Committed<Value>, PublicKey), (bool, Answer)> {
        let env = &checked.envelope;
        // Acquire (and wait/retry on pool saturation) before taking the auth
        // stripe: the wait must not serialize other nodes on this stripe. This
        // establishes a uniform pool -> auth-lock lock order across the gateway.
        let mut pooled = self.acquire_ledger().map_err(|err| (false, err))?;
        let _auth = self.lock_node_auth(&env.node_id);
        let mut verified = None;
        let called = Self::run_ledger(&mut pooled, |ledger| {
            let mut commit = |answer: &Value| {
                let Some(key) = verify_with_cached(checked, cached_key, answer) else {
                    return false;
                };
                verified = Some(key);
                answer["ok"] == true
            };
            call(ledger, &mut commit)
        })
        .map_err(|err| (verified.is_some(), err))?;
        // The ledger call is committed; return the connection before the
        // in-memory refusal/key-cache work below.
        drop(pooled);
        self.refused(&called.answer, verified.is_some(), &env.node_id)
            .map_err(|err| (verified.is_some(), err))?;
        let (Some(key), true) = (verified, called.committed) else {
            return Err((verified.is_some(), Answer::Refuse(Refusal::Unavailable)));
        };
        if cached_key.is_none() {
            self.charge_authenticated_node(checked)
                .map_err(|err| (true, err))?;
        }
        if insert_key {
            self.keys.insert(&env.node_id, key, &env.boot_id);
        } else {
            self.keys
                .refresh_if_present(&env.node_id, key, &env.boot_id);
        }
        Ok((called, key))
    }

    pub(crate) fn refused(
        &self,
        answer: &Value,
        verified: bool,
        node_id: &str,
    ) -> Result<(), Answer> {
        if answer["ok"] == true {
            return if verified {
                Ok(())
            } else {
                Err(Refusal::BadSignature.into())
            };
        }
        let refusal = match answer["error"].as_str().unwrap_or_default() {
            "unknown_node" => {
                self.keys.evict(node_id);
                self.terminal_bridge.evict_node(node_id);
                Refusal::UnknownNode
            }
            "revoked" => {
                self.keys.evict(node_id);
                self.terminal_bridge.evict_node(node_id);
                if verified {
                    Refusal::Revoked
                } else {
                    Refusal::BadSignature
                }
            }
            _ if !verified => Refusal::BadSignature,
            "stale_boot" => Refusal::StaleBoot,
            "replay" => Refusal::Replay,
            "beat_first" => Refusal::BeatFirst,
            "lease_fenced" => Refusal::LeaseFenced,
            "bad_request" => Refusal::BadRequest,
            "idempotency_conflict" => Refusal::IdempotencyConflict,
            _ => Refusal::Unavailable,
        };
        Err(refusal.into())
    }

    fn enroll(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let body = checked.signed_body;
        let enroll: EnrollRequest = json::parse(body).map_err(|_| BAD)?;
        enroll.validate().map_err(|_| BAD)?;
        let (pubkey, token) = (
            enroll.pubkey().map_err(|_| BAD)?,
            enroll.token().map_err(|_| BAD)?,
        );
        if !token.pins(&self.primary.public_key()) || !self.serves(&enroll.spec.cell_id) {
            return Err(BAD);
        }
        checked
            .verify(&pubkey)
            .map_err(|_| Answer::Refuse(Refusal::BadSignature))?;
        self.charge_authenticated_node(checked)?;
        let spec_bytes = &body[span::member(body, "spec").ok_or(BAD)?];
        NodeSpec::parse(spec_bytes).map_err(|_| BAD)?;
        let spec: Value = serde_json::from_slice(spec_bytes).map_err(|_| BAD)?;
        let (spec_sha, token_sha) = (spec_sha256(spec_bytes), sha256(token.as_str().as_bytes()));
        let envelope = &checked.envelope;
        let call = NodeEnroll {
            token_sha256: &token_sha,
            pubkey: &pubkey.0,
            boot_id: &envelope.boot_id,
            spec_sha256: &spec_sha,
            spec: &spec,
        };
        let enrolled = self.ledger(|l| l.node_gw_enroll(&call, |a| a["ok"] == true))?;
        if !enrolled.committed {
            return Err(
                match enrolled.answer["error"].as_str().unwrap_or_default() {
                    "bad_request" => BAD,
                    "bad_token" | "key_in_use" => Refusal::UnknownNode.into(),
                    _ => Refusal::Unavailable.into(),
                },
            );
        }
        {
            let _auth = self.lock_enroll_auth();
            self.evict_enrolled_node(
                &envelope.node_id,
                enrolled.answer.get("name").and_then(Value::as_str),
            );
        }
        let answer = EnrollAnswer {
            v: VERSION,
            server_time_ms: now,
            primary_pubkey: self.primary.public_key().to_b64u(),
        };
        Ok(self.signed(200, rid, now, json::to_vec(&answer)))
    }

    fn beat(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let beat = Beat::parse(checked.signed_body).map_err(|_| BAD)?;
        if !self.serves(&beat.cell_id) {
            return Err(BAD);
        }
        let cached_key = self.verify_cached(checked)?;
        let value: Value = serde_json::from_slice(checked.signed_body).map_err(|_| BAD)?;
        let envelope = &checked.envelope;
        let seq = i64::try_from(envelope.seq).map_err(|_| BAD)?;
        // Check out the pool connection (including the bounded busy and
        // connector retries) BEFORE taking the per-node auth stripe. A
        // saturation wait can last several seconds; holding the stripe (and
        // the global epoch read guard) across it would stall every other node
        // hashed to this stripe and block enroll's epoch write. The beat is
        // normally one ledger roundtrip (`node_gw_beat`); the only retries
        // happen after a statement/lock-timeout cancellation, on the same
        // checked-out connection, still inside the stripe. The shared deadline
        // covers acquisition and those timeout retries.
        let wait_deadline = Instant::now() + HEARTBEAT_WAIT_BUDGET;
        let mut pooled = self.acquire_ledger_until(wait_deadline)?;
        let answer = {
            let _auth = self.lock_node_auth(&envelope.node_id);
            let mut verified = None;
            let called = Self::run_beat_ledger(
                &mut pooled,
                wait_deadline,
                HEARTBEAT_LEDGER_RETRIES,
                crate::dbpool::RETRY_BACKOFF_BASE,
                |ledger| {
                    ledger.node_gw_beat(
                        &envelope.node_id,
                        &envelope.boot_id,
                        seq,
                        &value,
                        |answer| {
                            let Some(key) = verify_with_cached(checked, cached_key, answer) else {
                                return false;
                            };
                            verified = Some(key);
                            answer["ok"] == true
                        },
                    )
                },
            )?;
            // The beat function has committed; release the connection before
            // in-memory refusal classification and key-cache publication.
            drop(pooled);
            self.refused(&called.answer, verified.is_some(), &envelope.node_id)?;
            let (Some(key), true) = (verified, called.committed) else {
                return Err(Refusal::Unavailable.into());
            };
            if cached_key.is_none() {
                self.charge_authenticated_node(checked)?;
            }
            self.publish_verified_key(
                &envelope.node_id,
                key,
                &envelope.boot_id,
                called.answer.get("name").and_then(Value::as_str),
            );
            called.answer
        };
        let body = self.ack(&answer, &envelope.node_id, now).map_err(|err| {
            eprintln!("spawn-node-gateway: beat answer: {err}");
            Answer::Refuse(Refusal::Unavailable)
        })?;
        Ok(self.signed(200, rid, now, body))
    }

    fn ack(&self, answer: &Value, node_id: &str, now: u64) -> Result<Vec<u8>, String> {
        let number = |name: &str| {
            answer[name]
                .as_u64()
                .ok_or_else(|| format!("no {name} in the ledger's answer"))
        };
        let lease_ttl_s = number("lease_ttl_s")?;
        let expires_ms = number("server_time_ms")? + lease_ttl_s * 1000;
        let grants = answer["grants"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|g| match self.grant(g, node_id, expires_ms, now) {
                Ok(signed) => Some(signed),
                Err(err) => {
                    eprintln!("spawn-node-gateway: grant dropped: {err}");
                    None
                }
            })
            .collect();
        let mut features = std::collections::BTreeMap::from([(
            FEATURE_USAGE_REPORT.to_string(),
            FEATURE_USAGE_REPORT_VERSION,
        )]);
        if self.raw_archive_pubkey.is_some() {
            features.insert(
                spawn_node_proto::raw_archive::FEATURE_RAW_ARCHIVE.to_string(),
                spawn_node_proto::raw_archive::FEATURE_RAW_ARCHIVE_VERSION,
            );
        }
        let ack = Ack {
            v: VERSION,
            server_time_ms: now,
            next_beat_ms: number("next_beat_ms")?,
            lease_ttl_s,
            need_spec: answer["need_spec"] == true,
            need_sync: field_as(answer, "need_sync")?,
            renewed: field_as(answer, "renewed")?,
            fenced: field_as(answer, "fenced")?,
            acked_results: field_as(answer, "acked_results")?,
            grants,
            drain: answer["drain"] == true,
            release: release_from_answer(answer)?,
            features: Some(features),
            gate_toolchain: gate_toolchain_from_answer(answer)?,
            raw_archive_pubkey: self.raw_archive_pubkey.clone(),
        };
        Ok(ack.to_bytes())
    }

    fn grant(
        &self,
        grant: &Value,
        node_id: &str,
        expires_ms: u64,
        now_ms: u64,
    ) -> Result<SignedGrant, String> {
        let bytes = build_grant_with_offload(
            grant,
            node_id,
            expires_ms,
            now_ms / 1000,
            self.s3_offload.as_deref(),
        )?;
        Ok(SignedGrant::sign(&self.primary, &bytes))
    }

    fn spec(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let body = checked.signed_body;
        let spec = NodeSpec::parse(body).map_err(|_| BAD)?;
        if !self.serves(&spec.cell_id) {
            return Err(BAD);
        }
        let cached_key = self.verify_cached(checked)?;
        let value: Value = serde_json::from_slice(body).map_err(|_| BAD)?;
        let sha = spec_sha256(body);
        let env = &checked.envelope;
        let (called, _) = self
            .verified_ledger_call(checked, cached_key, false, |l, c| {
                l.node_gw_spec(&env.node_id, &env.boot_id, &sha, &value, c)
            })
            .map_err(|(_, err)| err)?;
        let answer = SpecAnswer {
            v: VERSION,
            server_time_ms: now,
            changed: called.answer["changed"] == true,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&answer)))
    }

    fn agent_events(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let push = NodeAgentEventsPush::parse(checked.signed_body)
            .map_err(|e| Answer::Refuse(e.refusal()))?;
        if !self.serves(&push.cell_id) {
            return Err(BAD);
        }
        let cached_key = self.verify_cached(checked)?;
        let payload = ledger_payload(&push.events).map_err(|e| Answer::Refuse(e.refusal()))?;
        let env = &checked.envelope;
        let (called, _) = self
            .verified_ledger_call(checked, cached_key, false, |l, c| {
                l.node_gw_agent_events(&env.node_id, &env.boot_id, &push.terminal, &payload, c)
            })
            .map_err(|(_, err)| err)?;
        let a = &called.answer;
        let (usage_inserted, usage_dropped) =
            (a["usage_inserted"].as_u64(), a["usage_dropped"].as_u64());
        if usage_inserted.unwrap_or(0) > 0 || usage_dropped.unwrap_or(0) > 0 {
            eprintln!(
                "spawn-node-gateway: agent-events {}: execution {}, usage inserted {}, dropped {}",
                a["terminal_address"].as_str().unwrap_or_default(),
                a["execution_id"].as_str().unwrap_or("none"),
                a["usage_inserted"],
                a["usage_dropped"],
            );
        }
        let answer = NodeAgentEventsAnswer {
            v: VERSION,
            server_time_ms: now,
            terminal_address: a["terminal_address"].as_str().unwrap_or_default().into(),
            received: a["received"].as_u64().unwrap_or(0),
            inserted: a["inserted"].as_u64().unwrap_or(0),
            deduplicated: a["deduplicated"].as_u64().unwrap_or(0),
            latest_event_id: a["latest_event_id"].as_i64(),
            execution_id: a["execution_id"].as_str().map(str::to_string),
            usage_inserted,
            usage_dropped,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&answer)))
    }

    fn usage_buckets(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let push =
            NodeUsagePush::parse(checked.signed_body).map_err(|e| Answer::Refuse(e.refusal()))?;
        if !self.serves(&push.cell_id) {
            return Err(BAD);
        }
        let cached_key = self.verify_cached(checked)?;
        let rows = serde_json::to_value(&push.buckets).map_err(|_| BAD)?;
        let prices = serde_json::json!({});
        let env = &checked.envelope;
        let (called, _) = self
            .verified_ledger_call(checked, cached_key, false, |l, c| {
                l.node_gw_usage(&env.node_id, &env.boot_id, &rows, &prices, c)
            })
            .map_err(|(_, err)| err)?;
        let a = &called.answer;
        let answer = NodeUsageAnswer {
            v: VERSION,
            server_time_ms: now,
            accepted: a["accepted"].as_u64().unwrap_or(0),
            skipped: a["skipped"].as_u64().unwrap_or(0),
        };
        Ok(self.signed(200, rid, now, json::to_vec(&answer)))
    }

    fn result(
        &self,
        request: &mut Request<'_>,
        call: &Call<'_, '_>,
        len: u64,
        job_id: &str,
    ) -> Flow {
        let Call { checked, now, rid } = *call;
        self.require_cached(checked)?;
        let meta_line = checked.signed_body;
        let meta = ResultMeta::parse(meta_line).map_err(|e| Answer::Refuse(e.refusal()))?;
        let mut value: Value = serde_json::from_slice(meta_line).map_err(|_| BAD)?;
        if meta.job_id != job_id || json_contains_nul(&value) {
            return Err(BAD);
        }
        let (rest, bundle_bytes) = (len - meta_line.len() as u64 - 1, meta.bundle_bytes());
        if meta.log_bytes > Limit::ResultLog.bytes() as u64
            || bundle_bytes > Limit::ResultBundle.bytes() as u64
        {
            return Err(Refusal::TooLarge.into());
        }
        if rest != meta.log_bytes + bundle_bytes {
            return Err(BAD);
        }
        let bundle = meta
            .agent_return
            .as_ref()
            .filter(|r| r.bundle_bytes > 0)
            .map(|r| (r.bundle_bytes, r.bundle_sha256.as_str()));
        let epoch = i64::try_from(meta.lease_epoch).map_err(|_| BAD)?;
        let dir = results::result_dir(&self.results, job_id, meta.lease_epoch);
        let node_id = &checked.envelope.node_id;
        let result_sha256 = sha256_hex(meta_line);
        value["result_sha256"] = Value::String(result_sha256.clone());
        let answered = ResultAnswer {
            v: VERSION,
            server_time_ms: now,
            job_id: job_id.to_string(),
            lease_epoch: meta.lease_epoch,
        };
        let _claim = self
            .in_flight
            .claim(&format!("{job_id}.{}", meta.lease_epoch))
            .ok_or(Answer::Refuse(Refusal::RateLimited))?;
        match self.ledger(|l| l.node_gw_result_preflight(node_id, job_id, epoch, &result_sha256))? {
            ResultPreflight::Acked => {
                return Ok(self.signed(200, rid, now, json::to_vec(&answered)));
            }
            ResultPreflight::Fenced => return Err(Refusal::LeaseFenced.into()),
            ResultPreflight::Conflict => {
                results::check(meta.log_bytes, &meta.log_sha256, bundle, request.body())
                    .map_err(|e| refused_result(job_id, e))?;
                return Err(Refusal::LeaseFenced.into());
            }
            ResultPreflight::Accept => {}
        }
        let whole = rest.saturating_add(meta_line.len() as u64);
        let _reserved = self
            .spool
            .reserve(&dir, whole)
            .map_err(|err| {
                eprintln!("spawn-node-gateway: results spool: {err}");
                Answer::Refuse(Refusal::Unavailable)
            })?
            .ok_or_else(|| {
                eprintln!("spawn-node-gateway: result {job_id}: the results spool is full");
                Answer::Refuse(Refusal::Unavailable)
            })?;
        let stored = results::store(
            &dir,
            meta_line,
            meta.log_bytes,
            &meta.log_sha256,
            bundle,
            request.body(),
        )
        .map_err(|e| refused_result(job_id, e))?;
        let done = self.ledger(|l| l.node_gw_result(node_id, job_id, epoch, &value, |d| *d))?;
        if !done.answer {
            if stored == Stored::Written {
                results::remove(&dir);
            }
            return Err(Refusal::LeaseFenced.into());
        }
        Ok(self.signed(200, rid, now, json::to_vec(&answered)))
    }

    fn artifact(&self, request: &Request<'_>, checked: &Checked<'_>) -> Flow {
        let Verb::Artifact(digest) = &checked.verb else {
            return Err(BAD);
        };
        let path = artifacts::artifact_path(&self.artifacts, digest);
        self.require_cached(checked)?;
        artifacts::serve(&path, request.header("Range")).map_err(|Miss::NotFound| Answer::NotFound)
    }

    fn manifest(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        self.require_cached(checked)?;
        let path = self.artifacts.join(REGISTRY_MANIFEST);
        let body = match artifacts::manifest_body(&path, now, self.s3_offload.as_deref()) {
            Ok(body) => body,
            Err(artifacts::ManifestError::Missing) => return Err(Answer::NotFound),
            Err(artifacts::ManifestError::Invalid(why)) => {
                eprintln!("spawn-node-gateway: {}: {why}", path.display());
                return Err(Refusal::Unavailable.into());
            }
        };
        Ok(self.signed(200, rid, now, body))
    }
}

fn json_contains_nul(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains('\0'),
        Value::Array(items) => items.iter().any(json_contains_nul),
        Value::Object(m) => m
            .iter()
            .any(|(k, v)| k.contains('\0') || json_contains_nul(v)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn refused_result(job_id: &str, error: results::Refused) -> Answer {
    match error {
        results::Refused::Mismatch => BAD,
        results::Refused::TooLarge => Refusal::TooLarge.into(),
        results::Refused::Conflict => Refusal::LeaseFenced.into(),
        results::Refused::Io(err) => {
            eprintln!("spawn-node-gateway: result {job_id}: {err}");
            Refusal::Unavailable.into()
        }
    }
}

/// Builds and validates signed grant bytes from a ledger heartbeat lease.
pub fn build_grant(grant: &Value, node_id: &str, expires_ms: u64) -> Result<Vec<u8>, String> {
    build_grant_with_offload(grant, node_id, expires_ms, 0, None)
}

/// [`build_grant`] with optional S3 offload presigned URL rewriting.
pub fn build_grant_with_offload(
    grant: &Value,
    node_id: &str,
    expires_ms: u64,
    now_unix_secs: u64,
    s3_offload: Option<&S3Offload>,
) -> Result<Vec<u8>, String> {
    let ledger: LedgerGrant =
        serde_json::from_value(grant.clone()).map_err(|e| format!("ledger grant: {e}"))?;
    let job: JobSpec = if ledger.spec.is_object() {
        serde_json::from_value(ledger.spec.clone())
            .map_err(|e| format!("{}: job spec: {e}", ledger.job_id))?
    } else {
        JobSpec::default()
    };
    let kind = match ledger.kind.as_str() {
        "gate" | "gate_shadow" => JobKind::Gate,
        "build" => JobKind::Build,
        "de_batch" => JobKind::DeBatch,
        "agent" => JobKind::Agent,
        other => return Err(format!("{}: kind {other}", ledger.job_id)),
    };
    let inputs = job
        .inputs
        .map(|v| GrantInputs::of_kind(kind, v))
        .transpose()
        .map_err(|e| format!("{}: job spec inputs: {e}", ledger.job_id))?;
    let mut artifact_urls = job.artifact_urls;
    if ledger.needs_baseline == Some(false)
        && let Some(urls) = artifact_urls.as_mut()
    {
        urls.retain(|u| u.role != ArtifactRole::BaselineBundle);
    }
    if let Some(s3) = s3_offload
        && let Some(urls) = artifact_urls.as_mut()
    {
        for item in urls.iter_mut() {
            if let Some(raw_digest) = item.url.strip_prefix("/node/v1/artifacts/")
                && raw_digest == item.digest
                && let Ok(digest) = spawn_cas::Digest::parse(raw_digest)
                && s3.has_mirrored(&digest)
            {
                item.url = s3.presign_get(&digest, now_unix_secs, s3.config().presign_ttl_secs);
            }
        }
    }
    let grant = Grant {
        v: VERSION,
        job_id: ledger.job_id,
        lease_epoch: ledger.lease_epoch,
        node_id: node_id.to_string(),
        kind,
        expires_ms,
        attempt: ledger.attempt,
        cost: ledger.cost.filter(|c| !c.is_empty()),
        timeout_s: job.timeout_s,
        inputs,
        env: job.env,
        requires: job.requires.filter(|r| !r.is_empty()),
        artifact_urls,
    };
    grant
        .validate()
        .map_err(|e| format!("{}: {e}", grant.job_id))?;
    if let Some(GrantInputs::Agent(inputs)) = &grant.inputs
        && inputs.terminal.as_deref() != Some(grant.job_id.as_str())
    {
        return Err(format!(
            "{}: an agent's terminal is not its job",
            grant.job_id
        ));
    }
    let bytes = grant.to_bytes();
    if bytes.len() > Limit::Grant.bytes() {
        return Err(format!("{}: {} bytes", grant.job_id, bytes.len()));
    }
    Ok(bytes)
}

fn verb_class(verb: &Verb) -> Class {
    match verb {
        Verb::Artifact(_)
        | Verb::RegistryManifest
        | Verb::CasHave
        | Verb::CasObjectGet { .. }
        | Verb::CasObjectPut { .. }
        | Verb::CasBatchGet
        | Verb::CasBatchPut { .. }
        | Verb::RawSessionSegment => Class::Artifact,
        _ => Class::Api,
    }
}

fn verify_with_cached(
    checked: &Checked<'_>,
    cached_key: Option<PublicKey>,
    answer: &Value,
) -> Option<PublicKey> {
    let key = ledger_key(answer)?;
    (cached_key == Some(key) || checked.verify(&key).is_ok()).then_some(key)
}

pub(crate) fn ledger_key(answer: &Value) -> Option<PublicKey> {
    let text: String = answer["pubkey"]
        .as_str()?
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text)
        .ok()?;
    Some(PublicKey(bytes.try_into().ok()?))
}

fn content_length(request: &Request<'_>, method: Method) -> Result<u64, Answer> {
    if request.header_count("Transfer-Encoding") > 0 {
        return Err(BAD);
    }
    let len = match (request.header_count("Content-Length"), method) {
        (0, Method::Get) => 0,
        (1, _) => request
            .header("Content-Length")
            .and_then(|v| parse_decimal(v).ok())
            .ok_or(BAD)?,
        _ => return Err(BAD),
    };
    if method == Method::Get && len != 0 {
        return Err(BAD);
    }
    Ok(len)
}

fn source_address(request: &Request<'_>) -> IpAddr {
    if request.peer.is_loopback()
        && let Some(forwarded) = request
            .header_values("X-Forwarded-For")
            .last()
            .and_then(|v| v.rsplit(',').next())
            .and_then(|last| last.trim().parse().ok())
    {
        return forwarded;
    }
    request.peer
}

pub(crate) fn read_signed_body(
    request: &mut Request<'_>,
    verb: &Verb,
    len: u64,
) -> Result<Vec<u8>, Answer> {
    let mut body = Vec::new();
    let line_cap = match verb {
        Verb::Result { .. } => Some(Limit::ResultMeta.bytes()),
        Verb::RawSessionSegment => Some(Limit::RawSessionMeta.bytes()),
        _ => None,
    };
    if let Some(cap) = line_cap {
        let window = len.min(cap as u64 + 1);
        request
            .body()
            .take(window)
            .read_until(b'\n', &mut body)
            .map_err(|_| BAD)?;
        if body.last() != Some(&b'\n') {
            return Err(if body.len() > cap {
                Refusal::TooLarge.into()
            } else {
                BAD
            });
        }
    } else {
        request
            .body()
            .take(len)
            .read_to_end(&mut body)
            .map_err(|_| BAD)?;
        if body.len() as u64 != len {
            return Err(BAD);
        }
    }
    Ok(body)
}

/// HTTP worker delegating requests to a shared [`Gateway`].
pub struct Worker {
    gateway: Arc<Gateway>,
}

impl http::Handler for Worker {
    fn handle(&mut self, request: &mut Request<'_>) -> Response {
        self.gateway.handle(request)
    }

    fn handle_or_upgrade(&mut self, request: &mut Request<'_>) -> HandleOutcome {
        self.gateway.handle_or_upgrade(request)
    }

    fn malformed(&mut self, _peer: IpAddr) -> Response {
        self.gateway
            .refusal(Refusal::BadRequest, &Rid::default(), (self.gateway.clock)())
    }
}

/// Serves `listener` with `workers` threads using default timeouts.
pub fn spawn(
    listener: TcpListener,
    gateway: &Arc<Gateway>,
    workers: usize,
) -> std::io::Result<http::Server> {
    spawn_with(listener, gateway, workers, http::Timeouts::default())
}

/// [`spawn`] with custom connection timeouts.
pub fn spawn_with(
    listener: TcpListener,
    gateway: &Arc<Gateway>,
    workers: usize,
    timeouts: http::Timeouts,
) -> std::io::Result<http::Server> {
    http::spawn(listener, workers, timeouts, || Worker {
        gateway: Arc::clone(gateway),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use spawn_node_proto::response::verify_response;

    const AGENT_GRANT_V2: &str = r#"{"v":1,"job_id":"agent-0123456789abcdef","lease_epoch":1,"node_id":"3f6c1b2e9d8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e","kind":"agent","expires_ms":1793771200000,"attempt":1,"cost":{"agent_claude":1,"tmpfs_mb":32768},"timeout_s":14400,"inputs":{"engine":"claude","terminal":"agent-0123456789abcdef","workspace":{"repo":"spawn","base":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c"},"prompt_mode":"oneshot","initial_prompt":"Fix the flaky test.\n\nCommit your work; write .spawn/report.md.","model":"claude-opus-5-5"},"env":{"SPAWN_EXECUTION_ID":"agent-0123456789abcdef","SPAWN_MISSION_ID":"7","SPAWN_TASK_ID":"42"}}"#;

    fn gate_lease(needs_baseline: Option<bool>) -> Value {
        let url = |role: &str, ch: char| {
            let d = format!("sha256:{}", ch.to_string().repeat(64));
            json!({"role": role, "digest": d, "size": 10, "url": format!("/node/v1/artifacts/{d}")})
        };
        let mut l = json!({
            "job_id": "gate-0123456789ab-k3x9q2ma", "lease_epoch": 2, "kind": "gate",
            "cost": {"gate_sandbox": 1}, "attempt": 1,
            "spec": {"timeout_s": 600, "artifact_urls": [
                url("delta_bundle", 'a'), url("baseline_bundle", 'b'), url("controller_pack", 'c')]}
        });
        if let Some(n) = needs_baseline {
            l["needs_baseline"] = n.into();
        }
        l
    }

    fn agent_lease() -> Value {
        let job = "agent-0123456789abcdef";
        json!({
            "job_id": job, "lease_epoch": 1, "kind": "agent", "attempt": 1,
            "cost": {"tmpfs_mb": 32768, "agent_claude": 1}, "needs_baseline": true,
            "spec": {"timeout_s": 14400,
                     "inputs": {"engine": "claude", "terminal": job,
                                "workspace": {"repo": "spawn", "base": "5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c"},
                                "prompt_mode": "oneshot",
                                "initial_prompt": "Fix the flaky test.\n\nCommit your work; write .spawn/report.md.",
                                "model": "claude-opus-5-5"},
                     "env": {"SPAWN_TASK_ID": "42", "SPAWN_MISSION_ID": "7", "SPAWN_EXECUTION_ID": job}}
        })
    }

    fn roles(bytes: &[u8]) -> Vec<ArtifactRole> {
        serde_json::from_slice::<Grant>(bytes)
            .unwrap()
            .artifact_urls
            .unwrap()
            .into_iter()
            .map(|u| u.role)
            .collect()
    }

    fn test_gateway(case: &str, s3: Option<Arc<S3Offload>>) -> (PathBuf, Arc<Gateway>) {
        let preferred = if std::env::temp_dir().as_os_str().len() > 64 {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = [preferred, std::env::temp_dir()]
            .into_iter()
            .map(|base| base.join(format!("sngw-{case}-{}", std::process::id())))
            .find(|dir| {
                let _ = std::fs::remove_dir_all(dir);
                std::fs::create_dir_all(dir.join("artifacts")).is_ok()
                    && std::fs::create_dir_all(dir.join("results")).is_ok()
            })
            .expect("writable scratch directory for gateway test");
        let (art, res) = (dir.join("artifacts"), dir.join("results"));
        let gw = Arc::new(
            Gateway::new(Settings {
                primary: SigningKey::from_seed(&[9u8; 32]).unwrap(),
                cells: vec!["c1".into()],
                public_prefix: String::new(),
                artifacts: art,
                results: res,
                cas_dir: None,
                staging_limits: crate::cas_sync::StagingLimits::default(),
                s3_offload: s3,
                raw_archive_pubkey: None,
                raw_sessions_dir: None,
                clock: system_clock(),
                connector: Arc::new(|| Err("unused mock".into())),
                db_pool: crate::dbpool::DEFAULT_DB_POOL,
                db_acquire_ms: crate::dbpool::DEFAULT_DB_ACQUIRE_MS,
            })
            .unwrap(),
        );
        (dir, gw)
    }

    fn signed_get(
        addr: std::net::SocketAddr,
        signer: &spawn_node_proto::NodeSigner,
        target: &str,
        seq: u64,
        extra: &[(&str, &str)],
    ) -> (u16, Vec<u8>) {
        use std::fmt::Write as _;
        use std::io::{Read as _, Write as _};
        let now = system_clock()();
        let env = signer.sign(Method::Get, target, seq, now, b"").unwrap();
        let mut req = format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\n");
        for &(k, v) in extra {
            let _ = write!(req, "{k}: {v}\r\n");
        }
        for (k, v) in env.to_headers() {
            let _ = write!(req, "{k}: {v}\r\n");
        }
        req.push_str("\r\n");
        let mut sock = std::net::TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        sock.write_all(req.as_bytes()).unwrap();
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 2048]);
        let sep = loop {
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p;
            }
            let n = sock.read(&mut chunk).unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = std::str::from_utf8(&buf[..sep]).unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let clen = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("Content-Length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut body = buf[sep + 4..].to_vec();
        while body.len() < clen {
            let n = sock.read(&mut chunk).unwrap();
            assert!(n > 0);
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(clen);
        (status, body)
    }

    #[test]
    fn structured_grant_preserves_session_and_driver() {
        let mut lease = agent_lease();
        let inputs = &mut lease["spec"]["inputs"];
        inputs["structured_driver"] = true.into();
        inputs["driver_kind"] = "claude_stream".into();
        inputs["session_id"] = "session_worker_p".into();
        let bytes = build_grant(&lease, &"a".repeat(64), 9).unwrap();
        let wire: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wire["inputs"], lease["spec"]["inputs"]);
    }

    #[test]
    fn gateway_grant_context_pack_and_release_offer_contract() {
        let node = "3f6c1b2e9d8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e";
        let all = [
            ArtifactRole::DeltaBundle,
            ArtifactRole::BaselineBundle,
            ArtifactRole::ControllerPack,
        ];
        assert_eq!(
            roles(&build_grant(&gate_lease(Some(true)), node, 9).unwrap()),
            all
        );
        assert_eq!(
            roles(&build_grant(&gate_lease(None), node, 9).unwrap()),
            all
        );
        assert_eq!(
            roles(&build_grant(&gate_lease(Some(false)), node, 9).unwrap()),
            [ArtifactRole::DeltaBundle, ArtifactRole::ControllerPack]
        );
        assert_eq!(
            String::from_utf8(build_grant(&agent_lease(), node, 1_793_771_200_000).unwrap())
                .unwrap(),
            AGENT_GRANT_V2
        );
        let mut_case = |mut v: Value, f: fn(&mut Value)| {
            f(&mut v);
            assert!(build_grant(&v, node, 9).is_err());
        };
        mut_case(agent_lease(), |l| {
            l["spec"]["env"]["SPAWN_GATE_JOBS"] = "4".into();
        });
        mut_case(agent_lease(), |l| {
            l["spec"]["inputs"]["terminal"] = "t7".into();
        });
        mut_case(gate_lease(None), |l| {
            l["spec"]["env"] = json!({"PATH": "/tmp"});
        });
        mut_case(gate_lease(None), |l| l["kind"] = "mystery".into());

        let (pack, base) = (
            format!("sha256:{}", "c".repeat(64)),
            format!("sha256:{}", "b".repeat(64)),
        );
        let mut l = agent_lease();
        l["needs_baseline"] = false.into();
        l["spec"]["inputs"]["context_digest"] = pack.clone().into();
        l["spec"]["artifact_urls"] = json!([
            {"role": "baseline_bundle", "digest": base, "size": 10, "url": format!("/node/v1/artifacts/{base}")},
            {"role": "context_pack", "digest": pack, "size": 10, "url": format!("/node/v1/artifacts/{pack}")},
        ]);
        assert_eq!(
            roles(&build_grant(&l, node, 9).unwrap()),
            [ArtifactRole::ContextPack]
        );
        l["spec"]["inputs"]["context_digest"] = format!("sha256:{}", "d".repeat(64)).into();
        assert!(build_grant(&l, node, 9).is_err());

        let rel = json!({
            "seq": 1, "tag": "v0.7.0", "build_sha": "0123456789abcdef0123456789abcdef01234567",
            "assets": {"linux/amd64": format!("sha256:{}", "a".repeat(64))},
            "updated_at_ms": 1_796_233_000_000i64
        });
        let parsed = release_from_answer(&json!({"release": rel}))
            .unwrap()
            .unwrap();
        assert_eq!((parsed.seq, parsed.tag.as_str()), (1, "v0.7.0"));
        assert_eq!(
            release_from_answer(&json!({"release": Value::Null})).unwrap(),
            None
        );
        assert!(release_from_answer(&json!({"release": {"seq": 0}})).is_err());
        assert!(release_from_answer(&json!({"release": "nope"})).is_err());

        let tc_sha = "e0076ff19ecf8c98659784ca06346e84dbf2007f4be5e9eba61f8bb04a8085ec";
        let tc = gate_toolchain_from_answer(&json!({
            "gate_toolchain": {
                "seq": 2,
                "version": "v1-20261216",
                "url": "https://github.com/thinkseek/spawn-gate/releases/download/toolchain-v1/bundle.tar.gz",
                "sha256": tc_sha,
                "size": 409_025_030
            }
        }))
        .unwrap()
        .unwrap();
        assert_eq!((tc.seq, tc.version.as_str()), (2, "v1-20261216"));
        assert_eq!(gate_toolchain_from_answer(&json!({})).unwrap(), None);
        assert_eq!(
            gate_toolchain_from_answer(&json!({"gate_toolchain": Value::Null})).unwrap(),
            None
        );
        assert!(gate_toolchain_from_answer(&json!({"gate_toolchain": {"seq": 0}})).is_err());
        assert!(gate_toolchain_from_answer(&json!({"gate_toolchain": "bad"})).is_err());
    }

    fn assert_s3_offload_grant_rewrites() {
        let s3_dir = std::env::temp_dir().join(format!("sngw-s3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&s3_dir);
        std::fs::create_dir_all(&s3_dir).unwrap();
        let cfg = crate::s3_offload::S3OffloadConfig::from_env(&|n| match n {
            crate::s3_offload::ENV_S3_ENDPOINT => {
                Some("https://acct.r2.cloudflarestorage.com".into())
            }
            crate::s3_offload::ENV_S3_BUCKET => Some("spawn-art".into()),
            crate::s3_offload::ENV_S3_CREDENTIALS_FILE => Some("/run/keep/s3.creds".into()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        let creds = crate::s3_offload::S3Credentials::from_parts("AK", "SK").unwrap();
        let s3 = S3Offload::new(cfg, creds, s3_dir.clone());
        for ch in ['a', 'c'] {
            let d =
                spawn_cas::Digest::parse(&format!("sha256:{}", ch.to_string().repeat(64))).unwrap();
            let p = artifacts::artifact_path(&s3_dir, &d);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"blob").unwrap();
            let mut m = p.as_os_str().to_os_string();
            m.push(".s3");
            std::fs::write(m, b"1\n").unwrap();
        }
        let bytes = build_grant_with_offload(
            &gate_lease(None),
            &"0".repeat(64),
            1_700_000_900_000,
            1_700_000_000,
            Some(&s3),
        )
        .unwrap();
        assert!(bytes.len() <= Limit::Grant.bytes());
        let urls = serde_json::from_slice::<Grant>(&bytes)
            .unwrap()
            .artifact_urls
            .unwrap();
        assert!(!urls[0].is_gateway_path() && urls[0].url.contains("X-Amz-Signature="));
        assert!(
            urls[1].is_gateway_path(),
            "unmirrored baseline stays relative"
        );
        assert!(!urls[2].is_gateway_path());
        let _ = std::fs::remove_dir_all(&s3_dir);
    }

    #[test]
    fn gateway_auth_reenrollment_beat_first_and_s3_offload_contract() {
        use std::io::Read as _;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let (dir, gw) = test_gateway("auth-reenroll", None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = crate::spawn_with(listener, &gw, 1, http::Timeouts::default()).unwrap();

        let old_id = "1".repeat(64);
        let old_key = SigningKey::from_seed(&[1u8; 32]).unwrap().public_key();
        let signer = spawn_node_proto::NodeSigner::new(
            SigningKey::from_seed(&[4u8; 32]).unwrap(),
            &"c".repeat(32),
        )
        .unwrap();
        gw.publish_verified_key(&old_id, old_key, &"a".repeat(32), Some("orb"));
        let (gw_old, mut node_old) = UnixStream::pair().unwrap();
        node_old
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        gw.terminal_bridge.attach_node(
            &old_id,
            &"a".repeat(32),
            "orb",
            Box::new(gw_old),
            Vec::new(),
        );
        {
            let _enroll = gw.lock_enroll_auth();
            gw.evict_enrolled_node(&signer.node_id, Some("orb"));
        }
        assert!(gw.keys.get(&old_id).is_none());
        assert_eq!(node_old.read(&mut [0u8; 8]).unwrap_or(0), 0);

        let ws_key = base64::engine::general_purpose::STANDARD.encode(b"0123456789abcdef");
        let ws_hdrs = [
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", ws_key.as_str()),
            (
                "Sec-WebSocket-Protocol",
                spawn_node_proto::terminal_bridge::BRIDGE_WS_SUBPROTOCOL,
            ),
        ];
        for (seq, path, hdrs) in [
            (1, "/node/v1/terminal-bridge", &ws_hdrs[..]),
            (
                2,
                "/node/v1/registry-manifest",
                &[("Connection", "close")][..],
            ),
        ] {
            let (st, body) = signed_get(server.addr(), &signer, path, seq, hdrs);
            assert_eq!(st, 409);
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["error"],
                "beat_first"
            );
        }
        gw.publish_verified_key(
            &signer.node_id,
            signer.key.public_key(),
            &signer.boot_id,
            Some("orb"),
        );
        let (st, _) = signed_get(
            server.addr(),
            &signer,
            "/node/v1/terminal-bridge",
            3,
            &ws_hdrs,
        );
        assert_eq!(st, 101);
        server.drain(Duration::from_secs(2));
        gw.terminal_bridge.drain(Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);

        assert_s3_offload_grant_rewrites();
    }

    #[test]
    fn unavailable_fingerprint_and_body_stay_busy() {
        // The recurring alert key is bound to this exact fingerprint. The
        // diagnostic reason header/log codes must never change the body
        // `error` (which is what `capture_gateway_response` fingerprints).
        assert_eq!(
            spawn_core::server_error::fingerprint("/node/v1/heartbeat", 503, "busy"),
            "97741f3ff4db386a"
        );
        let body = RefusalBody::new(Refusal::Unavailable, 1).to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"], "busy");
    }

    /// Parses a buffered response body and verifies its primary-key signature
    /// over `(status, rid, server_time_ms, body)`.
    fn assert_response_signature(
        gw: &Gateway,
        response: &Response,
        status: u16,
        rid: &Rid,
        now: u64,
    ) -> Vec<u8> {
        let crate::http::Body::Bytes(body) = &response.body else {
            panic!("expected buffered body for status {status}");
        };
        let key_header = response
            .header_value(HEADER_PRIMARY_KEY)
            .expect("Spawn-Primary-Key header");
        let sig_header = response
            .header_value(HEADER_PRIMARY_SIG)
            .expect("Spawn-Primary-Sig header");
        assert_eq!(key_header, gw.primary_key().key_id());
        let signed_at = verify_response(
            &gw.primary_key(),
            status,
            rid.id(),
            key_header,
            sig_header,
            body,
        )
        .unwrap_or_else(|error| panic!("status {status} signature must verify: {error}"));
        assert_eq!(signed_at, now, "signed server_time_ms must match the body");
        body.clone()
    }

    #[test]
    fn signed_busy_responses_carry_every_stable_reason_code() {
        // Every stable reason code emitted by the gateway rides on the signed
        // 503 `busy` response: exact header value and canonical casing, the
        // unchanged `error == "busy"` body, and a signature that verifies
        // against the gateway primary key over the actual response bytes.
        let (dir, gw) = test_gateway("busy-reason-codes", None);
        let rid = Rid {
            node_id: "a".repeat(64),
            boot_id: "b".repeat(32),
            seq: 7,
        };
        let now = 1_700_000_000_123;

        // The six `Answer::Busy(reason)` classes share `Gateway::unavailable`;
        // the generic `unavailable` class is produced by `refusal(Unavailable)`.
        let mut cases: Vec<(&'static str, Response)> = Vec::new();
        for code in [
            crate::dbpool::REASON_POOL_BUSY,
            crate::dbpool::REASON_CONNECT_SETTLE,
            crate::dbpool::REASON_CONNECTOR_ERROR,
            REASON_QUERY_TIMEOUT,
            REASON_QUERY_ERROR,
            REASON_UPGRADE_BUSY,
        ] {
            cases.push((code, gw.unavailable(code, &rid, now)));
        }
        cases.push((
            REASON_UNAVAILABLE,
            gw.refusal(Refusal::Unavailable, &rid, now),
        ));
        assert_eq!(cases.len(), 7);

        for (code, response) in cases {
            assert_eq!(response.status, 503, "reason {code}: status");

            let reason_headers: Vec<&(String, String)> = response
                .headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(HEADER_UNAVAILABLE_REASON))
                .collect();
            assert_eq!(
                reason_headers.len(),
                1,
                "reason {code}: exactly one {HEADER_UNAVAILABLE_REASON} header"
            );
            assert_eq!(
                reason_headers[0].0, HEADER_UNAVAILABLE_REASON,
                "reason {code}: canonical header name casing"
            );
            assert_eq!(reason_headers[0].1, code, "reason {code}: header value");

            let body = assert_response_signature(&gw, &response, 503, &rid, now);
            let value: Value = serde_json::from_slice(&body)
                .unwrap_or_else(|error| panic!("reason {code}: body is not JSON: {error}"));
            assert_eq!(value["v"].as_u64(), Some(VERSION), "reason {code}: body v");
            assert_eq!(value["error"], "busy", "reason {code}: body error");
            assert_eq!(
                value["server_time_ms"].as_u64(),
                Some(now),
                "reason {code}: body server_time_ms"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refusal_variants_other_than_unavailable_omit_reason_header() {
        // Only the 503 `Unavailable` refusal attaches the diagnostic reason
        // header. In particular `RateLimited` shares the wire error `busy`
        // but is a 429 and must not carry the header; `NotFound` is built by
        // the dedicated 404 builder (`Answer::NotFound`), not `refusal`.
        let (dir, gw) = test_gateway("busy-reason-omission", None);
        let rid = Rid {
            node_id: "c".repeat(64),
            boot_id: "d".repeat(32),
            seq: 3,
        };
        let now = 1_700_000_000_000;

        for refusal in Refusal::ALL {
            if refusal == Refusal::Unavailable {
                continue;
            }
            let response = gw.refusal(refusal, &rid, now);
            assert_eq!(response.status, refusal.status(), "{refusal:?} status");
            let reason_count = response
                .headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case(HEADER_UNAVAILABLE_REASON))
                .count();
            assert_eq!(
                reason_count, 0,
                "{refusal:?} must not carry {HEADER_UNAVAILABLE_REASON}"
            );

            let body = assert_response_signature(&gw, &response, refusal.status(), &rid, now);
            let value: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(value["error"], refusal.error(), "{refusal:?} body error");
        }

        let not_found = gw.not_found(&rid, now);
        assert_eq!(not_found.status, 404);
        assert!(
            not_found.header_value(HEADER_UNAVAILABLE_REASON).is_none(),
            "404 not_found must not carry {HEADER_UNAVAILABLE_REASON}"
        );
        let body = assert_response_signature(&gw, &not_found, 404, &rid, now);
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"], "not_found");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unavailable_reason_wire_codes_are_stable() {
        // The seven stable header codes, byte-for-byte. They are the values
        // passed to `Gateway::unavailable` / `refusal(Unavailable)` by the
        // `Answer::Busy(reason)` producers: dbpool acquisition classification
        // (pool saturation, cold-connect settle, connector failure), ledger
        // query timeout/error, and upgrade admission saturation.
        assert_eq!(HEADER_UNAVAILABLE_REASON, "X-Spawn-Unavailable-Reason");
        assert_eq!(HEADER_PRIMARY_KEY, "Spawn-Primary-Key");
        assert_eq!(HEADER_PRIMARY_SIG, "Spawn-Primary-Sig");
        assert_eq!(REASON_UNAVAILABLE, "unavailable");
        assert_eq!(crate::dbpool::REASON_POOL_BUSY, "pool_busy");
        assert_eq!(crate::dbpool::REASON_CONNECT_SETTLE, "connect_settle");
        assert_eq!(crate::dbpool::REASON_CONNECTOR_ERROR, "connector_error");
        assert_eq!(REASON_QUERY_TIMEOUT, "query_timeout");
        assert_eq!(REASON_QUERY_ERROR, "query_error");
        assert_eq!(REASON_UPGRADE_BUSY, "upgrade_admission_busy");
    }

    #[test]
    fn warm_up_fails_closed_when_the_connector_cannot_connect() {
        let (dir, gw) = test_gateway("warm-up-fail", None);
        let error = gw
            .warm_up(std::time::Duration::from_secs(2))
            .expect_err("an unreachable database must fail startup warm-up");
        assert!(
            error.contains("unused mock"),
            "connector failure must surface from warm-up, got {error:?}"
        );
        assert_eq!(gw.db_pool_stats().idle, 0);
        assert_eq!(gw.db_pool_stats().live, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Heartbeat ledger timeout retry (RSI cycle 3) ---

    use crate::dbpool::PgPool;

    #[derive(Debug)]
    struct FakeBeatStore;

    fn fake_beat_pool(calls: Arc<std::sync::atomic::AtomicUsize>) -> Arc<PgPool<FakeBeatStore>> {
        Arc::new(PgPool::with_acquire_timeout(
            Arc::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(FakeBeatStore)
            }),
            1,
            Duration::from_secs(1),
        ))
    }

    fn timeout_error(code: &str) -> String {
        format!("storage backend failure: canceling statement due to statement timeout ({code})")
    }

    #[test]
    fn beat_ledger_retries_timeout_then_succeeds_on_same_connection() {
        for code in ["57014", "55P03"] {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let pool = fake_beat_pool(Arc::clone(&calls));
            let mut pooled = pool.acquire().unwrap();
            let mut attempts = 0u32;
            let result = Gateway::run_beat_ledger(
                &mut pooled,
                Instant::now() + Duration::from_secs(2),
                HEARTBEAT_LEDGER_RETRIES,
                Duration::from_millis(1),
                |_store| {
                    attempts += 1;
                    if attempts == 1 {
                        Err(timeout_error(code))
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(result.is_ok(), "code {code} should retry to success");
            assert_eq!(attempts, 2, "code {code}");
            // The retry reuses the checked-out connection; no new connector.
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            drop(pooled);
            let stats = pool.stats();
            assert_eq!((stats.live, stats.idle), (1, 1));
        }
    }

    #[test]
    fn beat_ledger_timeout_exhaustion_discards_and_labels_timeout() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pool = fake_beat_pool(Arc::clone(&calls));
        let mut pooled = pool.acquire().unwrap();
        let mut attempts = 0u32;
        let err = Gateway::run_beat_ledger(
            &mut pooled,
            Instant::now() + Duration::from_secs(2),
            HEARTBEAT_LEDGER_RETRIES,
            Duration::from_millis(1),
            |_store| -> Result<(), String> {
                attempts += 1;
                Err(timeout_error("57014"))
            },
        )
        .unwrap_err();
        assert_eq!(attempts, HEARTBEAT_LEDGER_RETRIES + 1);
        assert!(
            matches!(err, Answer::Busy(REASON_QUERY_TIMEOUT)),
            "expected query_timeout reason, got {err:?}"
        );
        // Final failure discards the suspect connection.
        drop(pooled);
        let stats = pool.stats();
        assert_eq!((stats.live, stats.idle), (0, 0));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn beat_ledger_non_timeout_error_is_not_retried() {
        let pool = fake_beat_pool(Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let mut pooled = pool.acquire().unwrap();
        let mut attempts = 0u32;
        let err = Gateway::run_beat_ledger(
            &mut pooled,
            Instant::now() + Duration::from_secs(2),
            HEARTBEAT_LEDGER_RETRIES,
            Duration::from_millis(1),
            |_store| -> Result<(), String> {
                attempts += 1;
                Err("storage backend failure: relation missing (42P01)".to_string())
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(
            matches!(err, Answer::Busy(REASON_QUERY_ERROR)),
            "expected query_error reason, got {err:?}"
        );
        drop(pooled);
        let stats = pool.stats();
        assert_eq!((stats.live, stats.idle), (0, 0));
    }

    #[test]
    fn beat_ledger_timeout_after_deadline_is_not_retried() {
        let pool = fake_beat_pool(Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let mut pooled = pool.acquire().unwrap();
        let mut attempts = 0u32;
        let deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("instant subtraction");
        let err = Gateway::run_beat_ledger(
            &mut pooled,
            deadline,
            HEARTBEAT_LEDGER_RETRIES,
            Duration::from_millis(1),
            |_store| -> Result<(), String> {
                attempts += 1;
                Err(timeout_error("55P03"))
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 1, "deadline must prevent another retry");
        assert!(matches!(err, Answer::Busy(REASON_QUERY_TIMEOUT)));
    }
}
