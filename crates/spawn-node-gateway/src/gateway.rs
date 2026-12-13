//! The request path (design §2; docs/node-protocol-v1.md), in order:
//!
//! 1. strip the public prefix; the target's grammar, the route and method,
//!    the five `Spawn-Node-*` headers (each once), `seq` 0 for enroll
//!    only, and the `Content-Length` (one, canonical, within the verb's
//!    cap) — all before any body byte is read: `400 bad_request` (`413
//!    too_large` for a result);
//! 2. pacing per source address and per `node_id`: `429 busy`;
//! 3. `|ts_ms − now| ≤ 120 000`: `409 clock_skew`;
//! 4. the signed body read (the whole body, or a result's metadata line)
//!    and checked as strict JSON;
//! 5. a key-cache hit verifies at once: a bad signature is `401
//!    bad_signature` with no database call;
//! 6. the `spawn_node_gw_*` call, verify-then-commit: the transaction
//!    commits only once the signature verifies against the key the ledger
//!    returned (and the answer could be built);
//! 7. every answer but an artifact's body is signed (seven lines,
//!    `Spawn-Primary-Key`, `Spawn-Primary-Sig`) and carries
//!    `server_time_ms`.

use std::io::{self, BufRead as _, Read as _};
use std::net::{IpAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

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
    Ack, Beat, FEATURE_USAGE_REPORT, FEATURE_USAGE_REPORT_VERSION, Fenced, LeaseRef, Release,
};
use spawn_node_proto::json::{self, OrderedMap};
use spawn_node_proto::response::{
    HEADER_PRIMARY_KEY, HEADER_PRIMARY_SIG, RefusalBody, RequestId, sign_response,
};
use spawn_node_proto::result::ResultMeta;
use spawn_node_proto::spec::{Holds, NodeSpec, spec_sha256};
use spawn_node_proto::{
    Checked, Envelope, Limit, Method, PublicKey, Refusal, SigningKey, VERSION, Verb, check_request,
};
use spawn_postgres::{NodeEnroll, PostgresStore, ResultPreflight};

use crate::artifacts::{self, Miss, REGISTRY_MANIFEST};
use crate::cache::KeyCache;
use crate::cas_sync::{JobGrants, StagingBudget};
use crate::dbpool::PgPool;
use crate::http::{self, HandleOutcome, Request, Response, UpgradeResponse};
use crate::limits::{Class, Limiter, Rates};
use crate::results::{self, InFlight, Stored};
use crate::s3_offload::S3Offload;
use crate::span;
use crate::terminal_bridge::{TerminalBridge, UpgradeAdmission, ws_accept_key};

/// The gateway's clock: Unix milliseconds.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;
/// A new connection to the ledger as the gateway's login.
pub type Connector = Arc<dyn Fn() -> Result<PostgresStore, String> + Send + Sync>;

/// The system clock.
pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    })
}

/// What a gateway is made of.
pub struct Settings {
    /// Primary Ed25519 signing key used to sign gateway responses.
    pub primary: SigningKey,
    /// Cell identifiers accepted by this gateway.
    pub cells: Vec<String>,
    /// Optional reverse-proxy URL prefix stripped before routing.
    pub public_prefix: String,
    /// Root directory containing artifact blobs and manifests.
    pub artifacts: PathBuf,
    /// Directory where job logs and metadata are persisted.
    pub results: PathBuf,
    /// Optional D6 CAS root directory for cross-host sync (`SPAWN_NODE_GATEWAY_CAS_DIR`).
    pub cas_dir: Option<PathBuf>,
    /// Per-job/global staging byte caps and idle TTL for CAS upload accounting.
    pub staging_limits: crate::cas_sync::StagingLimits,
    /// Opt-in S3/R2/COS offload mirror and presigner.
    pub s3_offload: Option<Arc<S3Offload>>,
    /// Monotonic/wall clock source used for timestamps and signatures.
    pub clock: Clock,
    /// Factory opening a synchronous PostgreSQL store connection for the
    /// shared bounded pool.
    pub connector: Connector,
    /// Maximum live PostgreSQL connections in the shared pool
    /// (`SPAWN_NODE_GATEWAY_DB_POOL`; the workers borrow per ledger call).
    pub db_pool: usize,
}

const NODE_AUTH_LOCK_STRIPES: usize = 256;

/// The gateway, shared by its workers.
pub struct Gateway {
    primary: SigningKey,
    cells: Vec<String>,
    public_prefix: String,
    artifacts: PathBuf,
    results: PathBuf,
    pub(crate) cas: Option<Arc<spawn_cas::Store>>,
    pub(crate) cas_staging: Arc<StagingBudget>,
    /// Process-local job-scoped CAS read/write grants (ledger roots + uploads).
    pub(crate) cas_grants: Arc<JobGrants>,
    s3_offload: Option<Arc<S3Offload>>,
    clock: Clock,
    /// Bounded shared PostgreSQL pool; workers borrow a store only inside
    /// [`Gateway::ledger`] and return it (or drop a broken one).
    db_pool: PgPool,
    pub(crate) keys: Arc<KeyCache>,
    auth_epoch_lock: RwLock<()>,
    node_auth_locks: Box<[Mutex<()>]>,
    limiter: Limiter,
    /// Shared with the admin bridge: a result is never removed while a
    /// node uploads it.
    in_flight: Arc<InFlight>,
    terminal_bridge: Arc<TerminalBridge>,
    spool: results::Spool,
    db_calls: AtomicU64,
}

pub(crate) struct NodeAuthGuard<'a> {
    _node_guard: std::sync::MutexGuard<'a, ()>,
    _epoch_guard: std::sync::RwLockReadGuard<'a, ()>,
}

/// The `(node_id, boot_id, seq)` a response binds: the request's headers,
/// each one only when it is well formed (empty or 0 otherwise).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rid {
    /// Lowercase 64-hex node identifier from the request header, or empty.
    pub node_id: String,
    /// Lowercase 32-hex boot identifier from the request header, or empty.
    pub boot_id: String,
    /// Parsed decimal sequence number from the request header, or `0`.
    pub seq: u64,
}

impl Rid {
    /// Borrows the response-binding request identity tuple for signing.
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
                .filter(|value| spawn_node_proto::codec::is_lower_hex(value, len))
                .unwrap_or_default()
                .to_string()
        };
        Self {
            node_id: hex(spawn_node_proto::envelope::HEADER_NODE_ID, 64),
            boot_id: hex(spawn_node_proto::envelope::HEADER_BOOT, 32),
            seq: request
                .header(spawn_node_proto::envelope::HEADER_SEQ)
                .and_then(|value| parse_decimal(value).ok())
                .unwrap_or(0),
        }
    }
}

/// Why a request gets no success answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    Refuse(Refusal),
    /// No such artifact: a signed `404 not_found`.
    NotFound,
}

impl From<Refusal> for Answer {
    fn from(refusal: Refusal) -> Self {
        Self::Refuse(refusal)
    }
}

pub(crate) type Flow = Result<Response, Answer>;

/// A checked request, the time it is answered at and what the answer binds.
#[derive(Clone, Copy)]
struct Call<'c, 'a> {
    checked: &'c Checked<'a>,
    now: u64,
    rid: &'c Rid,
}

pub(crate) const BAD: Answer = Answer::Refuse(Refusal::BadRequest);

/// `POST /node/v1/spec`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecAnswer {
    /// Protocol version (`1`).
    pub v: u64,
    /// Server timestamp in Unix milliseconds.
    pub server_time_ms: u64,
    /// False when the ledger held this spec already.
    pub changed: bool,
}

/// `POST /node/v1/jobs/<job_id>/result`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultAnswer {
    /// Protocol version (`1`).
    pub v: u64,
    /// Server timestamp in Unix milliseconds.
    pub server_time_ms: u64,
    /// Identifier of the job whose result was recorded.
    pub job_id: String,
    /// Lease epoch associated with the job result.
    pub lease_epoch: u64,
}

/// A grant as `spawn_node_gw_beat` returns it.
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
    /// False when the node holds the job's base commit warm (it is among
    /// the beat's `warm_bases`): the baseline bundle is then left out of
    /// the grant (design §3.1). Absent: needed.
    #[serde(default)]
    needs_baseline: Option<bool>,
}

/// The grant fields a job's `spec` may carry.
#[derive(Debug, Default, Deserialize)]
struct JobSpec {
    #[serde(default)]
    timeout_s: Option<u64>,
    /// Read by the job's kind ([`GrantInputs::of_kind`]) once it is known.
    #[serde(default)]
    inputs: Option<Value>,
    #[serde(default)]
    env: Option<OrderedMap<String>>,
    #[serde(default)]
    requires: Option<Holds>,
    #[serde(default)]
    artifact_urls: Option<Vec<ArtifactUrl>>,
}

/// Extract and validate the optional `release` offer from the ledger's
/// heartbeat answer (issue #350). The ledger builds the object with an extra
/// `updated_at_ms`; the protocol [`Release`] ignores unknown fields. A missing
/// or null key means no offer. Validation uses the same grammar the node
/// applies, so a malformed ledger answer fails the beat instead of reaching a
/// node as a release it would refuse.
fn release_from_answer(answer: &Value) -> Result<Option<Release>, String> {
    let release = serde_json::from_value::<Option<Release>>(
        answer.get("release").cloned().unwrap_or(Value::Null),
    )
    .map_err(|error| format!("release: {error}"))?;
    if let Some(release) = &release {
        release
            .validate()
            .map_err(|error| format!("release: {error:?}"))?;
    }
    Ok(release)
}

impl Gateway {
    /// Constructs a new [`Gateway`] instance from validated [`Settings`],
    /// once it holds its results spool ([`results::Spool::open`]): an
    /// error, nothing swept, while another gateway serves that directory.
    pub fn new(settings: Settings) -> io::Result<Self> {
        // No upload of this process runs yet: under the spool's lock, the
        // spool sweeps what an earlier process left.
        let spool = results::Spool::open(&settings.results, results::SPOOL_CAP_BYTES)?;
        let cas = settings.cas_dir.and_then(|dir| {
            std::fs::create_dir_all(&dir).ok()?;
            spawn_cas::Store::open(dir).ok().map(Arc::new)
        });
        let keys = Arc::new(KeyCache::default());
        let terminal_bridge = Arc::new(TerminalBridge::with_key_cache(Arc::clone(&keys)));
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
            clock: settings.clock,
            db_pool: PgPool::new(settings.connector, settings.db_pool),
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

    /// Serializes ledger auth decisions with `KeyCache` publication/eviction per
    /// `node_id` so delayed older-boot or pre-revocation workers cannot overwrite
    /// newer boots or clear revocations.
    pub(crate) fn lock_node_auth(&self, node_id: &str) -> NodeAuthGuard<'_> {
        let epoch_guard = self
            .auth_epoch_lock
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for &byte in node_id.as_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3_u64);
        }
        let idx = usize::try_from(hash % (self.node_auth_locks.len() as u64)).unwrap_or(0);
        let node_guard = self.node_auth_locks[idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        NodeAuthGuard {
            _node_guard: node_guard,
            _epoch_guard: epoch_guard,
        }
    }

    /// Acquires exclusive authorization epoch serialization across all nodes during
    /// enrollment/re-enrollment so a concurrent superseded `node_id` heartbeat cannot
    /// re-populate an evicted key or session for the same canonical node name.
    fn lock_enroll_auth(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.auth_epoch_lock
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn evict_enrolled_node(&self, node_id: &str, node_name: Option<&str>) {
        let evicted_ids = self.keys.evict_by_id_or_name(node_id, node_name);
        for old_id in evicted_ids {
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
        let evicted_ids =
            self.keys
                .insert_with_name(node_id, key, boot_id, node_name.map(str::to_owned));
        for old_id in evicted_ids {
            self.terminal_bridge.evict_node(&old_id);
        }
        if let Some(name) = node_name {
            self.terminal_bridge.evict_node_name_if_other(name, node_id);
        }
    }

    /// Swap the pacing allowances in place (at start, and on a SIGHUP
    /// reload: [`crate::reload`]).
    pub fn set_rates(&self, rates: Rates) {
        self.limiter.set_rates(rates);
    }

    /// The pacing allowances in force.
    pub fn rates(&self) -> Rates {
        self.limiter.rates()
    }

    /// The primary's public key.
    pub fn primary_key(&self) -> PublicKey {
        self.primary.public_key()
    }

    /// Database calls made so far (connections opened and gateway functions
    /// called).
    pub fn db_calls(&self) -> u64 {
        self.db_calls.load(Ordering::SeqCst)
    }

    /// The results being uploaded right now, for the admin bridge
    /// ([`crate::admin::Admin`]) to respect.
    pub fn in_flight(&self) -> Arc<InFlight> {
        Arc::clone(&self.in_flight)
    }

    /// Persistent node WebSocket terminal bridge shared with [`crate::admin::Admin`].
    pub fn terminal_bridge(&self) -> Arc<TerminalBridge> {
        Arc::clone(&self.terminal_bridge)
    }

    /// The key cache.
    pub fn keys(&self) -> &KeyCache {
        &self.keys
    }

    /// A response signed over the seven lines; `now` must be the
    /// `server_time_ms` the body carries.
    pub fn signed(&self, status: u16, rid: &Rid, now: u64, body: Vec<u8>) -> Response {
        let signature = sign_response(&self.primary, status, rid.id(), now, &body);
        Response::bytes(status, body)
            .header("Content-Type", "application/json")
            .header(HEADER_PRIMARY_KEY, signature.primary_key)
            .header(HEADER_PRIMARY_SIG, signature.sig)
    }

    /// A refusal of section 2.4, signed.
    pub fn refusal(&self, refusal: Refusal, rid: &Rid, now: u64) -> Response {
        self.signed(
            refusal.status(),
            rid,
            now,
            RefusalBody::new(refusal, now).to_bytes(),
        )
    }

    fn not_found(&self, rid: &Rid, now: u64) -> Response {
        let body = RefusalBody {
            v: VERSION,
            error: "not_found".to_string(),
            server_time_ms: now,
        };
        self.signed(404, rid, now, body.to_bytes())
    }

    /// The answer to one request.
    pub fn handle(&self, request: &mut Request<'_>) -> Response {
        match self.handle_or_upgrade(request) {
            HandleOutcome::Response(response) => response,
            HandleOutcome::Upgrade(_) => {
                let now = (self.clock)();
                let rid = Rid::of(request);
                self.refusal(Refusal::BadRequest, &rid, now)
            }
        }
    }

    /// Handles one request, upgrading `GET /node/v1/terminal-bridge` when
    /// authenticated and well-formed.
    pub fn handle_or_upgrade(&self, request: &mut Request<'_>) -> HandleOutcome {
        let now = (self.clock)();
        let rid = Rid::of(request);
        match self.route_outcome(request, now, &rid) {
            Ok(outcome) => outcome,
            Err(Answer::Refuse(refusal)) => {
                HandleOutcome::Response(self.refusal(refusal, &rid, now))
            }
            Err(Answer::NotFound) => HandleOutcome::Response(self.not_found(&rid, now)),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn route_outcome(
        &self,
        request: &mut Request<'_>,
        now: u64,
        rid: &Rid,
    ) -> Result<HandleOutcome, Answer> {
        // 1. Structure, before any body byte. The admin bridge's routes
        // live on its own loopback listener only ([`crate::admin`]): here
        // they do not exist, under the public prefix (stripped first, so a
        // prefix of `/internal` serves the nodes' routes beneath it) or
        // without it.
        let Some(target) = strip_public_prefix(&request.target, &self.public_prefix) else {
            return Err(if crate::admin::is_internal(&request.target) {
                Answer::NotFound
            } else {
                BAD
            });
        };
        let target = target.to_string();
        if crate::admin::is_internal(&target) {
            return Err(Answer::NotFound);
        }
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
                | Verb::CasObjectPut { .. }
                | Verb::CasBatchPut { .. }
                | Verb::CasBatchGet => Refusal::TooLarge.into(),
                _ => BAD,
            });
        }

        // 2. Pacing.
        let class = match verb {
            Verb::Artifact(_)
            | Verb::RegistryManifest
            | Verb::CasHave
            | Verb::CasObjectGet { .. }
            | Verb::CasObjectPut { .. }
            | Verb::CasBatchGet
            | Verb::CasBatchPut { .. } => Class::Artifact,
            _ => Class::Api,
        };
        if !self
            .limiter
            .allow(class, source_address(request), &envelope.node_id)
        {
            return Err(Refusal::RateLimited.into());
        }

        // 3. The clock.
        if is_clock_skewed(envelope.ts_ms, now) {
            return Err(Refusal::ClockSkew.into());
        }

        // 4. The signed body, then every structural check of the protocol.
        let body = read_signed_body(request, &verb, len)?;
        let checked = check_request(&request.method, &target, |name| request.header(name), &body)
            .map_err(|error| Answer::Refuse(error.refusal()))?;

        match &verb {
            Verb::Enroll => self.enroll(&checked, now, rid).map(HandleOutcome::Response),
            Verb::Heartbeat => self.beat(&checked, now, rid).map(HandleOutcome::Response),
            Verb::Spec => self.spec(&checked, now, rid).map(HandleOutcome::Response),
            Verb::AgentEvents => self
                .agent_events(&checked, now, rid)
                .map(HandleOutcome::Response),
            Verb::TerminalBridge => self
                .terminal_bridge_upgrade(request, &checked, now, rid)
                .map(HandleOutcome::Upgrade),
            Verb::Result { job_id } => {
                let call = Call {
                    checked: &checked,
                    now,
                    rid,
                };
                self.result(request, &call, len, job_id)
                    .map(HandleOutcome::Response)
            }
            Verb::Artifact(_) => self
                .artifact(request, &checked)
                .map(HandleOutcome::Response),
            Verb::RegistryManifest => self
                .manifest(&checked, now, rid)
                .map(HandleOutcome::Response),
            Verb::CasHave => self
                .handle_cas_have(&checked, now, rid)
                .map(HandleOutcome::Response),
            Verb::CasObjectGet { digest, query } => self
                .handle_cas_object_get(&checked, digest, query, now)
                .map(HandleOutcome::Response),
            Verb::CasObjectPut { digest, query } => self
                .handle_cas_object_put(&checked, digest, query, now, rid)
                .map(HandleOutcome::Response),
            Verb::CasBatchGet => self
                .handle_cas_batch_get(&checked, now, rid)
                .map(HandleOutcome::Response),
            Verb::CasBatchPut { query } => self
                .handle_cas_batch_put(&checked, query, now, rid)
                .map(HandleOutcome::Response),
            Verb::Checkpoint { job_id } => self
                .handle_checkpoint(&checked, job_id, now, rid)
                .map(HandleOutcome::Response),
        }
    }

    fn terminal_bridge_upgrade(
        &self,
        request: &Request<'_>,
        checked: &Checked<'_>,
        now: u64,
        rid: &Rid,
    ) -> Result<UpgradeResponse, Answer> {
        let Some(cached) = self.keys.get(&checked.envelope.node_id) else {
            return Err(Refusal::BeatFirst.into());
        };
        if cached.boot_id != checked.envelope.boot_id {
            return Err(Refusal::BeatFirst.into());
        }
        checked
            .verify(&cached.key)
            .map_err(|_| Refusal::BadSignature)?;
        let Some(node_name) = cached.node_name else {
            return Err(Refusal::BeatFirst.into());
        };
        let has_token = |name: &str, token: &str| {
            request.header_values(name).any(|value| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case(token))
            })
        };
        if !has_token("Connection", "upgrade") || !has_token("Upgrade", "websocket") {
            return Err(BAD);
        }
        if request.header("Sec-WebSocket-Version").map(str::trim) != Some("13") {
            return Err(BAD);
        }
        if !has_token(
            "Sec-WebSocket-Protocol",
            spawn_node_proto::terminal_bridge::BRIDGE_WS_SUBPROTOCOL,
        ) {
            return Err(BAD);
        }
        let Some(accept) = request.header("Sec-WebSocket-Key").and_then(ws_accept_key) else {
            return Err(BAD);
        };
        let bridge = self.terminal_bridge();
        let admission = match bridge.admit_upgrade_seq(
            &checked.envelope.node_id,
            &checked.envelope.boot_id,
            checked.envelope.seq,
        ) {
            UpgradeAdmission::Admitted(admission) => admission,
            UpgradeAdmission::BeatFirst => return Err(Refusal::BeatFirst.into()),
            UpgradeAdmission::Replay => return Err(Refusal::Replay.into()),
            UpgradeAdmission::Busy => return Err(Refusal::Unavailable.into()),
        };
        let sig = sign_response(&self.primary, 101, rid.id(), now, &[]);
        let node_id = checked.envelope.node_id.clone();
        let boot_id = checked.envelope.boot_id.clone();
        Ok(UpgradeResponse {
            headers: vec![
                ("Upgrade".to_string(), "websocket".to_string()),
                ("Connection".to_string(), "Upgrade".to_string()),
                ("Sec-WebSocket-Accept".to_string(), accept),
                (
                    "Sec-WebSocket-Protocol".to_string(),
                    spawn_node_proto::terminal_bridge::BRIDGE_WS_SUBPROTOCOL.to_string(),
                ),
                (
                    spawn_node_proto::terminal_bridge::HEADER_SERVER_TIME_MS.to_string(),
                    now.to_string(),
                ),
                (HEADER_PRIMARY_KEY.to_string(), sig.primary_key),
                (HEADER_PRIMARY_SIG.to_string(), sig.sig),
            ],
            on_upgrade: Box::new(move |socket, leftover| {
                bridge.attach_admitted_node(
                    &node_id, &boot_id, &node_name, admission, socket, leftover,
                );
            }),
        })
    }

    /// Step 5: a cache hit verifies now; a miss is verified against the
    /// ledger's key (verify-then-commit).
    pub(crate) fn verify_cached(&self, checked: &Checked<'_>) -> Result<(), Answer> {
        match self.keys.get(&checked.envelope.node_id) {
            Some(cached) => checked
                .verify(&cached.key)
                .map_err(|_| Refusal::BadSignature.into()),
            None => Ok(()),
        }
    }

    /// The node's cached key for its current boot: what the verbs that
    /// never reach the ledger require (`409 beat_first` without it).
    fn require_cached(&self, checked: &Checked<'_>) -> Result<(), Answer> {
        let cached = self
            .keys
            .get(&checked.envelope.node_id)
            .filter(|cached| cached.boot_id == checked.envelope.boot_id)
            .ok_or(Answer::Refuse(Refusal::BeatFirst))?;
        checked
            .verify(&cached.key)
            .map_err(|_| Refusal::BadSignature.into())
    }

    fn serves(&self, cell_id: &str) -> bool {
        self.cells.iter().any(|cell| cell == cell_id)
    }

    /// One ledger call on a connection borrowed from the shared pool for
    /// the duration of the call only. The pool opens a connection when one
    /// of its bounded slots is free and otherwise waits; on a connector
    /// failure or a call error the borrowed store is discarded (its pool
    /// slot is freed, so capacity never leaks) and the answer is `503 busy`.
    pub(crate) fn ledger<T, E: std::fmt::Display>(
        &self,
        call: impl FnOnce(&PostgresStore) -> Result<T, E>,
    ) -> Result<T, Answer> {
        self.db_calls.fetch_add(1, Ordering::SeqCst);
        let mut pooled = match self.db_pool.acquire() {
            Ok(pooled) => pooled,
            Err(error) => {
                eprintln!("spawn-node-gateway: database: {error}");
                return Err(Refusal::Unavailable.into());
            }
        };
        match call(pooled.get()) {
            Ok(value) => Ok(value),
            Err(error) => {
                eprintln!("spawn-node-gateway: database: {error}");
                pooled.discard();
                Err(Answer::Refuse(Refusal::Unavailable))
            }
        }
    }

    /// The refusal a ledger answer means. `verified`: the request's
    /// signature verified against the key the answer returned.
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
            // `bad_request` is the generic payload rejection (signed 400).
            "bad_request" => Refusal::BadRequest,
            // P1#6/R3 F6: a checkpoint idempotency key reused with drifted
            // metadata is a distinct signed 409 `idempotency_conflict`; the
            // node logs and must not resend the same bytes.
            "idempotency_conflict" => Refusal::IdempotencyConflict,
            _ => Refusal::Unavailable,
        };
        Err(refusal.into())
    }

    /// `POST /node/v1/enroll`: proof of possession (the new key signs its
    /// own request, seq 0), then the token consumed and the key pinned.
    fn enroll(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let body = checked.signed_body;
        let enroll: EnrollRequest = json::parse(body).map_err(|_| BAD)?;
        enroll.validate().map_err(|_| BAD)?;
        let pubkey = enroll.pubkey().map_err(|_| BAD)?;
        let token = enroll.token().map_err(|_| BAD)?;
        // A token for another primary can never be answered here: the
        // node would refuse this primary's key.
        if !token.pins(&self.primary.public_key()) || !self.serves(&enroll.spec.cell_id) {
            return Err(BAD);
        }
        checked
            .verify(&pubkey)
            .map_err(|_| Answer::Refuse(Refusal::BadSignature))?;
        let spec_bytes = &body[span::member(body, "spec").ok_or(BAD)?];
        NodeSpec::parse(spec_bytes).map_err(|_| BAD)?;
        let spec: Value = serde_json::from_slice(spec_bytes).map_err(|_| BAD)?;
        let spec_sha = spec_sha256(spec_bytes);
        let token_sha = sha256(token.as_str().as_bytes());
        let envelope = &checked.envelope;
        let call = NodeEnroll {
            token_sha256: &token_sha,
            pubkey: &pubkey.0,
            boot_id: &envelope.boot_id,
            spec_sha256: &spec_sha,
            spec: &spec,
        };
        {
            let _auth = self.lock_enroll_auth();
            let enrolled =
                self.ledger(|ledger| ledger.node_gw_enroll(&call, |answer| answer["ok"] == true))?;
            if !enrolled.committed {
                return Err(
                    match enrolled.answer["error"].as_str().unwrap_or_default() {
                        "bad_request" => BAD,
                        // Not (or no longer) a node this token may enroll.
                        "bad_token" | "key_in_use" => Refusal::UnknownNode.into(),
                        _ => Refusal::Unavailable.into(),
                    },
                );
            }
            let node_name = enrolled.answer.get("name").and_then(Value::as_str);
            self.evict_enrolled_node(&envelope.node_id, node_name);
        }
        let answer = EnrollAnswer {
            v: VERSION,
            server_time_ms: now,
            primary_pubkey: self.primary.public_key().to_b64u(),
        };
        Ok(self.signed(200, rid, now, json::to_vec(&answer)))
    }

    /// `POST /node/v1/heartbeat`.
    fn beat(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let beat = Beat::parse(checked.signed_body).map_err(|_| BAD)?;
        if !self.serves(&beat.cell_id) {
            return Err(BAD);
        }
        self.verify_cached(checked)?;
        let value: Value = serde_json::from_slice(checked.signed_body).map_err(|_| BAD)?;
        let envelope = &checked.envelope;
        let seq = i64::try_from(envelope.seq).map_err(|_| BAD)?;
        let body = {
            let _auth = self.lock_node_auth(&envelope.node_id);
            let mut verified = None;
            let mut built = None;
            let called = self.ledger(|ledger| {
                ledger.node_gw_beat(
                    &envelope.node_id,
                    &envelope.boot_id,
                    seq,
                    &value,
                    |answer| {
                        let Some(key) =
                            ledger_key(answer).filter(|key| checked.verify(key).is_ok())
                        else {
                            return false;
                        };
                        verified = Some(key);
                        if answer["ok"] != true {
                            return false;
                        }
                        match self.ack(answer, &envelope.node_id, now) {
                            Ok(body) => {
                                built = Some(body);
                                true
                            }
                            Err(error) => {
                                eprintln!("spawn-node-gateway: beat answer: {error}");
                                false
                            }
                        }
                    },
                )
            })?;
            self.refused(&called.answer, verified.is_some(), &envelope.node_id)?;
            let (Some(key), Some(body), true) = (verified, built, called.committed) else {
                return Err(Refusal::Unavailable.into());
            };
            let node_name = called.answer.get("name").and_then(Value::as_str);
            self.publish_verified_key(&envelope.node_id, key, &envelope.boot_id, node_name);
            body
        };
        Ok(self.signed(200, rid, now, body))
    }

    /// The heartbeat's answer from the ledger's, its grants signed.
    fn ack(&self, answer: &Value, node_id: &str, now: u64) -> Result<Vec<u8>, String> {
        let field = |name: &str| answer[name].clone();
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
            .filter_map(|grant| match self.grant(grant, node_id, expires_ms, now) {
                Ok(signed) => Some(signed),
                Err(error) => {
                    // The node never holds it; its next beat gives the
                    // lease back (grant_lost).
                    eprintln!("spawn-node-gateway: grant dropped: {error}");
                    None
                }
            })
            .collect();
        // The ledger's offer (issue #350) is copied verbatim into the Ack;
        // a missing key is `Null` and means no offer.
        let release = release_from_answer(answer)?;
        let ack = Ack {
            v: VERSION,
            server_time_ms: now,
            next_beat_ms: number("next_beat_ms")?,
            lease_ttl_s,
            need_spec: answer["need_spec"] == true,
            need_sync: serde_json::from_value::<Holds>(field("need_sync"))
                .map_err(|error| format!("need_sync: {error}"))?,
            renewed: serde_json::from_value::<Vec<LeaseRef>>(field("renewed"))
                .map_err(|error| format!("renewed: {error}"))?,
            fenced: serde_json::from_value::<Vec<Fenced>>(field("fenced"))
                .map_err(|error| format!("fenced: {error}"))?,
            acked_results: serde_json::from_value::<Vec<LeaseRef>>(field("acked_results"))
                .map_err(|error| format!("acked_results: {error}"))?,
            grants,
            drain: answer["drain"] == true,
            release,
            features: Some(Self::features()),
        };
        Ok(ack.to_bytes())
    }

    /// The capability map every answer carries: the extensions this
    /// gateway accepts. A node sends one only while it sees the key here,
    /// so the reader deploys before any sender and a rollback stops the
    /// extension at once.
    fn features() -> std::collections::BTreeMap<String, u64> {
        let mut features = std::collections::BTreeMap::new();
        features.insert(
            FEATURE_USAGE_REPORT.to_string(),
            FEATURE_USAGE_REPORT_VERSION,
        );
        features
    }

    /// One grant's exact bytes, signed with the primary key over
    /// `spawn-node-grant-v1\n` + hex(SHA-256(bytes)) + `\n`.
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

    /// `POST /node/v1/spec`.
    fn spec(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let body = checked.signed_body;
        let spec = NodeSpec::parse(body).map_err(|_| BAD)?;
        if !self.serves(&spec.cell_id) {
            return Err(BAD);
        }
        self.verify_cached(checked)?;
        let value: Value = serde_json::from_slice(body).map_err(|_| BAD)?;
        let sha = spec_sha256(body);
        let envelope = &checked.envelope;
        let called = {
            let _auth = self.lock_node_auth(&envelope.node_id);
            let mut verified = None;
            let called = self.ledger(|ledger| {
                ledger.node_gw_spec(
                    &envelope.node_id,
                    &envelope.boot_id,
                    &sha,
                    &value,
                    |answer| {
                        let Some(key) =
                            ledger_key(answer).filter(|key| checked.verify(key).is_ok())
                        else {
                            return false;
                        };
                        verified = Some(key);
                        answer["ok"] == true
                    },
                )
            })?;
            self.refused(&called.answer, verified.is_some(), &envelope.node_id)?;
            let (Some(key), true) = (verified, called.committed) else {
                return Err(Refusal::Unavailable.into());
            };
            self.keys
                .refresh_if_present(&envelope.node_id, key, &envelope.boot_id);
            called
        };
        let answer = SpecAnswer {
            v: VERSION,
            server_time_ms: now,
            changed: called.answer["changed"] == true,
        };
        Ok(self.signed(200, rid, now, json::to_vec(&answer)))
    }

    /// `POST /node/v1/agent-events`: verify-then-commit ingest of locally fused
    /// `agent.observed` events under `<node_name>/<terminal>`.
    fn agent_events(&self, checked: &Checked<'_>, now: u64, rid: &Rid) -> Flow {
        let push = NodeAgentEventsPush::parse(checked.signed_body)
            .map_err(|error| Answer::Refuse(error.refusal()))?;
        if !self.serves(&push.cell_id) {
            return Err(BAD);
        }
        self.verify_cached(checked)?;
        let payload =
            ledger_payload(&push.events).map_err(|error| Answer::Refuse(error.refusal()))?;
        let envelope = &checked.envelope;
        let called = {
            let _auth = self.lock_node_auth(&envelope.node_id);
            let mut verified = None;
            let called = self.ledger(|ledger| {
                ledger.node_gw_agent_events(
                    &envelope.node_id,
                    &envelope.boot_id,
                    &push.terminal,
                    &payload,
                    |answer| {
                        let Some(key) =
                            ledger_key(answer).filter(|key| checked.verify(key).is_ok())
                        else {
                            return false;
                        };
                        verified = Some(key);
                        answer["ok"] == true
                    },
                )
            })?;
            self.refused(&called.answer, verified.is_some(), &envelope.node_id)?;
            let (Some(key), true) = (verified, called.committed) else {
                return Err(Refusal::Unavailable.into());
            };
            self.keys
                .refresh_if_present(&envelope.node_id, key, &envelope.boot_id);
            called
        };
        // The node's answer stays as it was; the usage only goes to the log.
        if called.answer["usage_inserted"].as_u64().unwrap_or(0) > 0
            || called.answer["usage_dropped"].as_u64().unwrap_or(0) > 0
        {
            eprintln!(
                "spawn-node-gateway: agent-events {}: execution {}, usage inserted {}, dropped {}",
                called.answer["terminal_address"]
                    .as_str()
                    .unwrap_or_default(),
                called.answer["execution_id"].as_str().unwrap_or("none"),
                called.answer["usage_inserted"],
                called.answer["usage_dropped"],
            );
        }
        let answer = NodeAgentEventsAnswer {
            v: VERSION,
            server_time_ms: now,
            terminal_address: called.answer["terminal_address"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            received: called.answer["received"].as_u64().unwrap_or(0),
            inserted: called.answer["inserted"].as_u64().unwrap_or(0),
            deduplicated: called.answer["deduplicated"].as_u64().unwrap_or(0),
            latest_event_id: called.answer["latest_event_id"].as_i64(),
            execution_id: called.answer["execution_id"].as_str().map(str::to_string),
            usage_inserted: called.answer["usage_inserted"].as_u64(),
            usage_dropped: called.answer["usage_dropped"].as_u64(),
        };
        Ok(self.signed(200, rid, now, json::to_vec(&answer)))
    }

    /// `POST /node/v1/jobs/<job_id>/result`: the log (and an agent's
    /// bundle) streamed to disk and checked, the files in place, then the
    /// fenced completion.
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
        let meta = ResultMeta::parse(meta_line).map_err(|error| Answer::Refuse(error.refusal()))?;
        // The line as the ledger stores it (jsonb): a NUL anywhere in it
        // is refused here, before a byte is stored, never by the ledger
        // after `meta.json` and the bundle are on disk.
        let mut value: Value = serde_json::from_slice(meta_line).map_err(|_| BAD)?;
        if meta.job_id != job_id || json_contains_nul(&value) {
            return Err(BAD);
        }
        let rest = len - meta_line.len() as u64 - 1;
        let bundle_bytes = meta.bundle_bytes();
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
            .filter(|agent_return| agent_return.bundle_bytes > 0)
            .map(|agent_return| {
                (
                    agent_return.bundle_bytes,
                    agent_return.bundle_sha256.as_str(),
                )
            });
        let epoch = i64::try_from(meta.lease_epoch).map_err(|_| BAD)?;
        let dir = results::result_dir(&self.results, job_id, meta.lease_epoch);
        let node_id = &checked.envelope.node_id;
        let result_sha256 = sha256_hex(meta_line);
        // The very value the ledger is sent, before the spool is touched.
        value["result_sha256"] = Value::String(result_sha256.clone());
        let answered = ResultAnswer {
            v: VERSION,
            server_time_ms: now,
            job_id: job_id.to_string(),
            lease_epoch: meta.lease_epoch,
        };
        // The result's claim first: it serializes the ledger lookup below
        // with an upload of the same result and with the admin bridge's
        // reclaim of it, so a lookup never reads a state another upload or
        // a reclaim changes before this request acts on it.
        let _claim = self
            .in_flight
            .claim(&format!("{job_id}.{}", meta.lease_epoch))
            .ok_or(Answer::Refuse(Refusal::RateLimited))?;
        // What the result comes to, before any spool room is taken or a
        // file written: a retry of the result the ledger holds (its answer
        // lost) is answered as it was, a fenced one refused, so neither is
        // ever written back after a reclaim nor refused by a full spool; a
        // conflicting one is refused once its body checks.
        let preflight = self.ledger(|ledger| {
            ledger.node_gw_result_preflight(node_id, job_id, epoch, &result_sha256)
        })?;
        match preflight {
            ResultPreflight::Acked => {
                return Ok(self.signed(200, rid, now, json::to_vec(&answered)));
            }
            ResultPreflight::Fenced => return Err(Refusal::LeaseFenced.into()),
            ResultPreflight::Conflict => {
                results::check(meta.log_bytes, &meta.log_sha256, bundle, request.body())
                    .map_err(|error| refused_result(job_id, error))?;
                return Err(Refusal::LeaseFenced.into());
            }
            ResultPreflight::Accept => {}
        }
        // The spool's cap (4 GiB), the whole result reserved under it
        // until this request ends: past it, `503 busy`, and the node sends
        // the result again later.
        let whole = rest.saturating_add(meta_line.len() as u64);
        let _reserved = self
            .spool
            .reserve(&dir, whole)
            .map_err(|error| {
                eprintln!("spawn-node-gateway: results spool: {error}");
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
        .map_err(|error| refused_result(job_id, error))?;
        let done = self
            .ledger(|ledger| ledger.node_gw_result(node_id, job_id, epoch, &value, |done| *done))?;
        if !done.answer {
            if stored == Stored::Written {
                results::remove(&dir);
            }
            return Err(Refusal::LeaseFenced.into());
        }
        Ok(self.signed(200, rid, now, json::to_vec(&answered)))
    }

    /// `GET /node/v1/artifacts/<algo:hex>`: no ledger call; the cached key
    /// required; the body unsigned (its address verifies it).
    fn artifact(&self, request: &Request<'_>, checked: &Checked<'_>) -> Flow {
        let miss = |miss: Miss| match miss {
            Miss::NotFound => Answer::NotFound,
        };
        let Verb::Artifact(digest) = &checked.verb else {
            return Err(BAD);
        };
        let path = artifacts::artifact_path(&self.artifacts, digest);
        self.require_cached(checked)?;
        artifacts::serve(&path, request.header("Range")).map_err(miss)
    }

    /// `GET /node/v1/registry-manifest`: no ledger call; the cached key
    /// required; a signed JSON answer like every other (design §2.3), the
    /// manifest file's members with `v` and `server_time_ms` set.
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

/// Whether any string or member name of `value` holds a NUL, which
/// PostgreSQL's `jsonb` refuses.
fn json_contains_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(json_contains_nul),
        Value::Object(members) => members
            .iter()
            .any(|(name, member)| name.contains('\0') || json_contains_nul(member)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// The answer to a result of `job_id` that was not stored.
fn refused_result(job_id: &str, error: results::Refused) -> Answer {
    match error {
        results::Refused::Mismatch => BAD,
        results::Refused::TooLarge => Refusal::TooLarge.into(),
        results::Refused::Conflict => Refusal::LeaseFenced.into(),
        results::Refused::Io(error) => {
            eprintln!("spawn-node-gateway: result {job_id}: {error}");
            Refusal::Unavailable.into()
        }
    }
}

/// A grant's exact bytes from a lease `spawn_node_gw_beat` returned: the
/// job's kind, epoch, attempt and cost, and the grant fields of its spec
/// (without the baseline bundle when the ledger says `needs_baseline:
/// false`); validated, within 8 KiB.
pub fn build_grant(grant: &Value, node_id: &str, expires_ms: u64) -> Result<Vec<u8>, String> {
    build_grant_with_offload(grant, node_id, expires_ms, 0, None)
}

/// [`build_grant`] with optional S3 offload URL rewriting for mirrored
/// `/node/v1/artifacts/<digest>` entries.
pub fn build_grant_with_offload(
    grant: &Value,
    node_id: &str,
    expires_ms: u64,
    now_unix_secs: u64,
    s3_offload: Option<&S3Offload>,
) -> Result<Vec<u8>, String> {
    let ledger: LedgerGrant =
        serde_json::from_value(grant.clone()).map_err(|error| format!("ledger grant: {error}"))?;
    let job: JobSpec = if ledger.spec.is_object() {
        serde_json::from_value(ledger.spec.clone())
            .map_err(|error| format!("{}: job spec: {error}", ledger.job_id))?
    } else {
        JobSpec::default()
    };
    let kind = match ledger.kind.as_str() {
        // A shadow gate runs as a gate; the ledger alone knows it decides nothing.
        "gate" | "gate_shadow" => JobKind::Gate,
        "build" => JobKind::Build,
        "de_batch" => JobKind::DeBatch,
        // Its inputs and env are checked below (`Grant::validate`).
        "agent" => JobKind::Agent,
        other => return Err(format!("{}: kind {other}", ledger.job_id)),
    };
    let inputs = job
        .inputs
        .map(|value| GrantInputs::of_kind(kind, value))
        .transpose()
        .map_err(|error| format!("{}: job spec inputs: {error}", ledger.job_id))?;
    let mut artifact_urls = job.artifact_urls;
    if ledger.needs_baseline == Some(false)
        && let Some(urls) = artifact_urls.as_mut()
    {
        urls.retain(|url| url.role != ArtifactRole::BaselineBundle);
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
        cost: ledger.cost.filter(|cost| !cost.is_empty()),
        timeout_s: job.timeout_s,
        inputs,
        env: job.env,
        requires: job.requires.filter(|requires| !requires.is_empty()),
        artifact_urls,
    };
    grant
        .validate()
        .map_err(|error| format!("{}: {error}", grant.job_id))?;
    // An agent's terminal is its job: the ledger ties the terminal's
    // events and usage to the job's execution by it (AR-5C).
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

/// The node's key in a ledger answer (standard base64, PostgreSQL's
/// `encode(…, 'base64')`).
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

/// The body length from the one `Content-Length` (canonical decimal); a
/// GET has none or 0, a POST exactly one; no `Transfer-Encoding`.
fn content_length(request: &Request<'_>, method: Method) -> Result<u64, Answer> {
    if request.header_count("Transfer-Encoding") > 0 {
        return Err(BAD);
    }
    let len = match (request.header_count("Content-Length"), method) {
        (0, Method::Get) => 0,
        (1, _) => request
            .header("Content-Length")
            .and_then(|value| parse_decimal(value).ok())
            .ok_or(BAD)?,
        _ => return Err(BAD),
    };
    if method == Method::Get && len != 0 {
        return Err(BAD);
    }
    Ok(len)
}

/// The address a request is paced by: the TCP peer, or behind a reverse
/// proxy on this host (a loopback peer) the last `X-Forwarded-For` entry,
/// the one that proxy wrote.
fn source_address(request: &Request<'_>) -> IpAddr {
    if request.peer.is_loopback()
        && let Some(forwarded) = request
            .header_values("X-Forwarded-For")
            .last()
            .and_then(|value| value.rsplit(',').next())
            .and_then(|last| last.trim().parse().ok())
    {
        return forwarded;
    }
    request.peer
}

/// The bytes the signature covers: a result's metadata line (at most
/// 256 KiB, `413` past it) followed by its `\n`, or the whole body.
fn read_signed_body(request: &mut Request<'_>, verb: &Verb, len: u64) -> Result<Vec<u8>, Answer> {
    let mut body = Vec::new();
    if let Verb::Result { .. } = verb {
        let window = len.min(Limit::ResultMeta.bytes() as u64 + 1);
        request
            .body()
            .take(window)
            .read_until(b'\n', &mut body)
            .map_err(|_| BAD)?;
        if body.last() != Some(&b'\n') {
            return Err(if body.len() > Limit::ResultMeta.bytes() {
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

/// A worker: the shared gateway (and its bounded PostgreSQL pool). Each
/// worker thread serves connections serially and borrows a pool connection
/// only inside a ledger call.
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
        let now = (self.gateway.clock)();
        self.gateway
            .refusal(Refusal::BadRequest, &Rid::default(), now)
    }
}

/// Serve `listener` with `workers` threads; returns the running server (its
/// address, and its drain).
pub fn spawn(
    listener: TcpListener,
    gateway: &Arc<Gateway>,
    workers: usize,
) -> std::io::Result<http::Server> {
    spawn_with(listener, gateway, workers, http::Timeouts::default())
}

/// [`spawn`] with other connection deadlines.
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

    fn lease(needs_baseline: Option<bool>) -> Value {
        let url = |role: &str, byte: char| {
            let digest = format!("sha256:{}", byte.to_string().repeat(64));
            json!({"role": role, "digest": digest, "size": 10,
                   "url": format!("/node/v1/artifacts/{digest}")})
        };
        let mut lease = json!({
            "job_id": "gate-0123456789ab-k3x9q2ma", "lease_epoch": 2, "kind": "gate",
            "cost": {"gate_sandbox": 1}, "attempt": 1,
            "spec": {"timeout_s": 600, "artifact_urls": [
                url("delta_bundle", 'a'), url("baseline_bundle", 'b'), url("controller_pack", 'c')]}
        });
        if let Some(needed) = needs_baseline {
            lease["needs_baseline"] = needed.into();
        }
        lease
    }

    fn roles(bytes: &[u8]) -> Vec<ArtifactRole> {
        let grant: Grant = serde_json::from_slice(bytes).unwrap();
        grant
            .artifact_urls
            .unwrap()
            .into_iter()
            .map(|url| url.role)
            .collect()
    }

    #[test]
    fn the_baseline_bundle_is_granted_only_when_needed() {
        let node = "0".repeat(64);
        let all = [
            ArtifactRole::DeltaBundle,
            ArtifactRole::BaselineBundle,
            ArtifactRole::ControllerPack,
        ];
        let needed = build_grant(&lease(Some(true)), &node, 9).unwrap();
        assert_eq!(roles(&needed), all);
        let absent = build_grant(&lease(None), &node, 9).unwrap();
        assert_eq!(roles(&absent), all, "absent means needed");
        let warm = build_grant(&lease(Some(false)), &node, 9).unwrap();
        assert_eq!(
            roles(&warm),
            [ArtifactRole::DeltaBundle, ArtifactRole::ControllerPack]
        );
        let grant: Grant = serde_json::from_slice(&warm).unwrap();
        assert_eq!(
            (grant.lease_epoch, grant.expires_ms, grant.timeout_s),
            (2, 9, Some(600))
        );
        assert_eq!(grant.node_id, node);
    }

    /// The unattended agent grant of agent runtime 2: spawn-node's
    /// `testdata/ar5c/agent_grant_v2.json` (pinned in `spawn-cli`'s
    /// `remote_agent.rs`), less its empty `requires` and `artifact_urls`.
    const AGENT_GRANT_V2: &str = r#"{"v":1,"job_id":"agent-0123456789abcdef","lease_epoch":1,"node_id":"3f6c1b2e9d8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e","kind":"agent","expires_ms":1793771200000,"attempt":1,"cost":{"agent_claude":1,"tmpfs_mb":32768},"timeout_s":14400,"inputs":{"engine":"claude","terminal":"agent-0123456789abcdef","workspace":{"repo":"spawn","base":"5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c"},"prompt_mode":"oneshot","initial_prompt":"Fix the flaky test.\n\nCommit your work; write .spawn/report.md.","model":"claude-opus-5-5"},"env":{"SPAWN_EXECUTION_ID":"agent-0123456789abcdef","SPAWN_MISSION_ID":"7","SPAWN_TASK_ID":"42"}}"#;

    /// An agent lease as `spawn_node_gw_beat` returns it.
    fn agent_lease() -> Value {
        let job = "agent-0123456789abcdef";
        json!({
            "job_id": job, "lease_epoch": 1, "kind": "agent", "attempt": 1,
            "cost": {"tmpfs_mb": 32768, "agent_claude": 1},
            "needs_baseline": true,
            "spec": {"timeout_s": 14400,
                     "inputs": {"engine": "claude", "terminal": job,
                                "workspace": {"repo": "spawn",
                                              "base": "5f0c2a9b7e1d3c4a6b8d0e2f4a6c8e0b1d3f5a7c"},
                                "prompt_mode": "oneshot",
                                "initial_prompt": "Fix the flaky test.\n\nCommit your work; write .spawn/report.md.",
                                "model": "claude-opus-5-5"},
                     "env": {"SPAWN_TASK_ID": "42", "SPAWN_MISSION_ID": "7",
                             "SPAWN_EXECUTION_ID": job}}
        })
    }

    #[test]
    fn an_agent_lease_makes_the_v2_agent_grant() {
        let node = "3f6c1b2e9d8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e";
        let bytes = build_grant(&agent_lease(), node, 1_793_771_200_000).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), AGENT_GRANT_V2);
        // Its env names only agent variables; its inputs are an agent's.
        let mut forbidden = agent_lease();
        forbidden["spec"]["env"]["SPAWN_GATE_JOBS"] = "4".into();
        assert!(build_grant(&forbidden, node, 9).is_err());
        let mut gate_shaped = lease(None);
        gate_shaped["kind"] = "agent".into();
        assert!(build_grant(&gate_shaped, node, 9).is_err());
        let mut no_inputs = agent_lease();
        no_inputs["spec"].as_object_mut().unwrap().remove("inputs");
        assert!(build_grant(&no_inputs, node, 9).is_err());
        // Its terminal is its job, named: never another, never left out.
        let mut elsewhere = agent_lease();
        elsewhere["spec"]["inputs"]["terminal"] = "t7".into();
        assert!(build_grant(&elsewhere, node, 9).is_err());
        let mut unnamed = agent_lease();
        unnamed["spec"]["inputs"]
            .as_object_mut()
            .unwrap()
            .remove("terminal");
        assert!(build_grant(&unnamed, node, 9).is_err());
    }

    /// A context pack (Track 2B) is never stripped as a warm node's
    /// baseline is: the grant keeps it beside the digest its inputs name,
    /// and a lease whose pack and digest disagree makes no grant.
    #[test]
    fn an_agent_lease_keeps_its_context_pack_and_refuses_a_mismatched_one() {
        let node = "0".repeat(64);
        let pack = format!("sha256:{}", "c".repeat(64));
        let url = |role: &str, digest: &str| {
            json!({"role": role, "digest": digest, "size": 10,
                   "url": format!("/node/v1/artifacts/{digest}")})
        };
        let baseline = format!("sha256:{}", "b".repeat(64));
        let mut lease = agent_lease();
        lease["needs_baseline"] = false.into();
        lease["spec"]["inputs"]["context_digest"] = pack.clone().into();
        lease["spec"]["artifact_urls"] = json!([
            url("baseline_bundle", &baseline),
            url("context_pack", &pack)
        ]);
        let bytes = build_grant(&lease, &node, 9).unwrap();
        assert_eq!(roles(&bytes), [ArtifactRole::ContextPack]);
        let grant: Grant = serde_json::from_slice(&bytes).unwrap();
        let Some(GrantInputs::Agent(inputs)) = grant.inputs else {
            panic!("an agent's inputs");
        };
        assert_eq!(inputs.context_digest.as_deref(), Some(pack.as_str()));
        lease["needs_baseline"] = true.into();
        assert_eq!(
            roles(&build_grant(&lease, &node, 9).unwrap()),
            [ArtifactRole::BaselineBundle, ArtifactRole::ContextPack]
        );
        let mut mismatched = lease.clone();
        mismatched["spec"]["inputs"]["context_digest"] =
            format!("sha256:{}", "d".repeat(64)).into();
        assert!(build_grant(&mismatched, &node, 9).is_err());
        let mut unnamed = lease.clone();
        unnamed["spec"]["inputs"]
            .as_object_mut()
            .unwrap()
            .remove("context_digest");
        assert!(build_grant(&unnamed, &node, 9).is_err());
        let mut packless = lease;
        packless["spec"]["artifact_urls"] = json!([url("baseline_bundle", &baseline)]);
        assert!(build_grant(&packless, &node, 9).is_err());
    }

    #[test]
    fn a_lease_that_makes_no_valid_grant_is_refused() {
        let node = "0".repeat(64);
        let mut forbidden = lease(None);
        forbidden["spec"]["env"] = json!({"PATH": "/tmp"});
        assert!(build_grant(&forbidden, &node, 9).is_err());
        let mut odd = lease(None);
        odd["kind"] = "mystery".into();
        assert!(build_grant(&odd, &node, 9).is_err());
    }

    fn ledger_release() -> Value {
        json!({
            "seq": 1,
            "tag": "v0.7.0",
            "build_sha": "0123456789abcdef0123456789abcdef01234567",
            "assets": {
                "linux/amd64": format!("sha256:{}", "a".repeat(64)),
                "linux/arm64": format!("sha256:{}", "b".repeat(64)),
            },
            "updated_at_ms": 1_796_233_000_000i64
        })
    }

    #[test]
    fn the_ledger_release_offer_is_parsed_validated_and_order_preserved() {
        let answer =
            json!({"next_beat_ms": 30000, "lease_ttl_s": 300, "release": ledger_release()});
        let release = release_from_answer(&answer)
            .expect("valid offer")
            .expect("release present");
        assert_eq!(release.seq, 1);
        assert_eq!(release.tag, "v0.7.0");
        assert_eq!(release.build_sha.len(), 40);
        assert_eq!(
            release
                .assets
                .0
                .iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>(),
            vec!["linux/amd64", "linux/arm64"]
        );
        // The extra ledger timestamp is ignored by the protocol ADT.
        assert!(release.validate().is_ok());

        // Composed into the Ack wire shape exactly as `Gateway::ack` does:
        // the key is present, ordered, and the node-side parser accepts it.
        let ack = Ack {
            v: VERSION,
            server_time_ms: 1,
            next_beat_ms: 30000,
            lease_ttl_s: 300,
            need_spec: false,
            need_sync: Holds::default(),
            renewed: vec![],
            fenced: vec![],
            acked_results: vec![],
            grants: vec![],
            drain: false,
            release: Some(release),
            features: None,
        };
        let bytes = ack.to_bytes();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains(r#""release":{"seq":1,"tag":"v0.7.0""#));
        let parsed = Ack::parse(&bytes).unwrap();
        assert_eq!(parsed.release.unwrap().tag, "v0.7.0");
    }

    /// Every answer advertises the usage-report extension: a new node sends
    /// it only after seeing the key, so deploying this gateway first is what
    /// lets a sender be enabled, and a rollback removes it again.
    #[test]
    fn every_ack_advertises_the_usage_report_extension() {
        let features = Gateway::features();
        assert_eq!(features[FEATURE_USAGE_REPORT], FEATURE_USAGE_REPORT_VERSION);
    }

    #[test]
    fn a_missing_or_null_release_means_no_offer() {
        let absent = json!({"next_beat_ms": 30000});
        assert_eq!(release_from_answer(&absent).unwrap(), None);
        let nulled = json!({"release": Value::Null});
        assert_eq!(release_from_answer(&nulled).unwrap(), None);

        // And an Ack without a release stays byte-stable-ish: the key is
        // skipped, which keeps the golden heartbeat response shape.
        let ack = Ack {
            v: VERSION,
            server_time_ms: 1,
            next_beat_ms: 30000,
            lease_ttl_s: 300,
            need_spec: false,
            need_sync: Holds::default(),
            renewed: vec![],
            fenced: vec![],
            acked_results: vec![],
            grants: vec![],
            drain: false,
            release: None,
            features: None,
        };
        let text = String::from_utf8(ack.to_bytes()).unwrap();
        assert!(!text.contains("release"));
        Ack::parse(ack.to_bytes().as_slice()).unwrap();
    }

    #[test]
    fn a_malformed_ledger_release_is_rejected() {
        let mut bad_seq = json!({"release": ledger_release()});
        bad_seq["release"]["seq"] = 0.into();
        assert!(release_from_answer(&bad_seq).is_err());

        let mut bad_digest = json!({"release": ledger_release()});
        bad_digest["release"]["assets"]["linux/amd64"] = "sha256:short".into();
        assert!(release_from_answer(&bad_digest).is_err());

        let mut bad_asset_platform = json!({"release": ledger_release()});
        bad_asset_platform["release"]["assets"] =
            json!({"linux": format!("sha256:{}", "a".repeat(64))});
        assert!(release_from_answer(&bad_asset_platform).is_err());

        let not_object = json!({"release": "nope"});
        assert!(release_from_answer(&not_object).is_err());
    }

    #[test]
    fn node_auth_gate_serializes_boot_publication_and_revocation_order() {
        let base_tmp = if std::env::temp_dir().as_os_str().len() > 64 {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base_tmp.join(format!("sngw-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let artifacts = dir.join("artifacts");
        let results = dir.join("results");
        std::fs::create_dir_all(&artifacts).unwrap();
        std::fs::create_dir_all(&results).unwrap();

        let gw = Arc::new(
            Gateway::new(Settings {
                primary: SigningKey::from_seed(&[9u8; 32]).unwrap(),
                cells: vec!["c1".to_string()],
                public_prefix: String::new(),
                artifacts,
                results,
                cas_dir: None,
                staging_limits: crate::cas_sync::StagingLimits::default(),
                s3_offload: None,
                clock: system_clock(),
                connector: Arc::new(|| Err("unused mock connector".to_string())),
                db_pool: crate::dbpool::DEFAULT_DB_POOL,
            })
            .unwrap(),
        );

        let node_id = "a".repeat(64);
        let old_boot = "b".repeat(32);
        let new_boot = "c".repeat(32);
        let key = SigningKey::from_seed(&[7u8; 32]).unwrap().public_key();

        // Case (a): delayed older-boot worker pauses before cache publication; newer-boot
        // worker waits on node_auth_locks and publishes last, so old boot cannot win.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let gw1 = Arc::clone(&gw);
        let nid1 = node_id.clone();
        let ob1 = old_boot.clone();
        let t1 = std::thread::spawn(move || {
            let _auth = gw1.lock_node_auth(&nid1);
            entered_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            gw1.keys
                .insert_with_name(&nid1, key, &ob1, Some("orb".to_string()));
        });
        entered_rx.recv().unwrap();
        let gw2 = Arc::clone(&gw);
        let nid2 = node_id.clone();
        let nb2 = new_boot.clone();
        let t2 = std::thread::spawn(move || {
            let _auth = gw2.lock_node_auth(&nid2);
            gw2.keys
                .insert_with_name(&nid2, key, &nb2, Some("orb".to_string()));
        });
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(gw.keys.get(&node_id).unwrap().boot_id, new_boot);

        // Case (b): pre-revocation worker pauses before publication while revocation runs;
        // revocation waits on node_auth_locks and evicts after, never before.
        let (rev_tx, rev_rx) = std::sync::mpsc::channel();
        let gw3 = Arc::clone(&gw);
        let nid3 = node_id.clone();
        let nb3 = new_boot.clone();
        let t3 = std::thread::spawn(move || {
            let _auth = gw3.lock_node_auth(&nid3);
            rev_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
            gw3.keys
                .insert_with_name(&nid3, key, &nb3, Some("orb".to_string()));
        });
        rev_rx.recv().unwrap();
        let gw4 = Arc::clone(&gw);
        let nid4 = node_id.clone();
        let t4 = std::thread::spawn(move || {
            let _auth = gw4.lock_node_auth(&nid4);
            let err = gw4
                .refused(&json!({"ok": false, "error": "revoked"}), true, &nid4)
                .unwrap_err();
            assert_eq!(err, Answer::Refuse(Refusal::Revoked));
        });
        t3.join().unwrap();
        t4.join().unwrap();
        assert!(gw.keys.get(&node_id).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn reenroll_test_gateway(case: &str) -> (PathBuf, Arc<Gateway>) {
        let base_tmp = if std::env::temp_dir().as_os_str().len() > 64 {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base_tmp.join(format!("sngw-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let artifacts = dir.join("artifacts");
        let results = dir.join("results");
        std::fs::create_dir_all(&artifacts).unwrap();
        std::fs::create_dir_all(&results).unwrap();
        let gw = Arc::new(
            Gateway::new(Settings {
                primary: SigningKey::from_seed(&[9u8; 32]).unwrap(),
                cells: vec!["c1".to_string()],
                public_prefix: String::new(),
                artifacts,
                results,
                cas_dir: None,
                staging_limits: crate::cas_sync::StagingLimits::default(),
                s3_offload: None,
                clock: system_clock(),
                connector: Arc::new(|| Err("unused mock connector".to_string())),
                db_pool: crate::dbpool::DEFAULT_DB_POOL,
            })
            .unwrap(),
        );
        (dir, gw)
    }

    fn send_signed_gateway_request(
        addr: std::net::SocketAddr,
        signer: &spawn_node_proto::NodeSigner,
        target: &str,
        seq: u64,
        extra_headers: &[(&str, &str)],
    ) -> (u16, String, Vec<u8>) {
        use std::fmt::Write as _;
        use std::io::{Read as _, Write as _};
        use std::net::TcpStream;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let now = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let envelope = signer.sign(Method::Get, target, seq, now, b"").unwrap();
        let mut req = format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\n");
        for &(k, v) in extra_headers {
            let _ = write!(req, "{k}: {v}\r\n");
        }
        for (k, v) in envelope.to_headers() {
            let _ = write!(req, "{k}: {v}\r\n");
        }
        req.push_str("\r\n");

        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        sock.set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        sock.write_all(req.as_bytes()).unwrap();
        sock.flush().unwrap();

        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        let sep = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = sock.read(&mut chunk).unwrap();
            assert!(n > 0, "unexpected EOF reading gateway response");
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = std::str::from_utf8(&buf[..sep]).unwrap().to_string();
        let status: u16 = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap();
        let content_len = head
            .lines()
            .find_map(|line| {
                let (name, val) = line.split_once(':')?;
                name.eq_ignore_ascii_case("Content-Length")
                    .then(|| val.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut body = buf[sep + 4..].to_vec();
        while body.len() < content_len {
            let n = sock.read(&mut chunk).unwrap();
            assert!(n > 0, "unexpected EOF reading response body");
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_len);
        (status, head, body)
    }

    fn push_test_inventory_frame(
        gw: &Gateway,
        node_sock: &mut std::os::unix::net::UnixStream,
        local: &str,
    ) {
        use std::io::Write as _;
        use std::time::Duration;

        let inv = spawn_node_proto::terminal_bridge::BridgeFrame::Inventory(
            spawn_node_proto::terminal_bridge::TerminalInventoryPush {
                seq: 1,
                terminals: vec![spawn_node_proto::terminal_bridge::NodeTerminalSummary {
                    local: local.to_string(),
                    name: None,
                    origin: spawn_core::tui::TerminalOrigin::External,
                    state: spawn_core::tui::TerminalLiveState::Live { pid: Some(1) },
                    cwd: String::new(),
                    title: String::new(),
                    argv: vec![],
                    labels: std::collections::BTreeMap::new(),
                    cols: 80,
                    rows: 24,
                    agent: None,
                    agent_status: spawn_core::port::AgentStatus::Unknown,
                    session: None,
                    telemetry: None,
                    turn: 0,
                    keep: false,
                }],
            },
        );
        let payload = spawn_node_proto::terminal_bridge::encode_bridge_frame(&inv).unwrap();
        let mut framed = Vec::with_capacity(payload.len() + 14);
        framed.push(0x81);
        if payload.len() <= 125 {
            framed.push(0x80 | u8::try_from(payload.len()).unwrap());
        } else {
            framed.push(0x80 | 0x7e);
            framed.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
        }
        let mask = [0x11u8, 0x22, 0x33, 0x44];
        framed.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            framed.push(b ^ mask[i % 4]);
        }
        node_sock.write_all(&framed).unwrap();
        for _ in 0..50 {
            if !gw
                .terminal_bridge
                .list_terminals(spawn_node_proto::terminal_bridge::BridgeScope::All)
                .is_empty()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn reenrollment_evicts_old_key_and_prevents_old_key_displacing_replacement() {
        use std::io::Read as _;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let (dir, gw) = reenroll_test_gateway("reenroll");
        let old_id = "1".repeat(64);
        let new_id = "2".repeat(64);
        let old_boot = "a".repeat(32);
        let new_boot = "b".repeat(32);
        let old_key = SigningKey::from_seed(&[1u8; 32]).unwrap().public_key();
        let new_key = SigningKey::from_seed(&[2u8; 32]).unwrap().public_key();

        gw.publish_verified_key(&old_id, old_key, &old_boot, Some("orb"));
        let UpgradeAdmission::Admitted(adm_old) =
            gw.terminal_bridge.admit_upgrade_seq(&old_id, &old_boot, 1)
        else {
            panic!("old admission must succeed");
        };
        let (gw_old, mut node_old) = UnixStream::pair().unwrap();
        node_old
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        gw.terminal_bridge.attach_admitted_node(
            &old_id,
            &old_boot,
            "orb",
            adm_old,
            Box::new(gw_old),
            Vec::new(),
        );

        {
            let _enroll = gw.lock_enroll_auth();
            gw.evict_enrolled_node(&new_id, Some("orb"));
        }

        assert!(gw.keys.get(&old_id).is_none());
        assert!(gw.keys.get(&new_id).is_none());

        let mut eof_buf = [0u8; 16];
        assert_eq!(node_old.read(&mut eof_buf).unwrap_or(0), 0);
        assert_eq!(
            gw.terminal_bridge.admit_upgrade_seq(&old_id, &old_boot, 99),
            UpgradeAdmission::BeatFirst
        );
        assert_eq!(
            gw.terminal_bridge.admit_upgrade_seq(&new_id, &new_boot, 1),
            UpgradeAdmission::BeatFirst
        );

        gw.publish_verified_key(&new_id, new_key, &new_boot, Some("orb"));
        assert_eq!(gw.keys.get(&new_id).unwrap().boot_id, new_boot);

        let UpgradeAdmission::Admitted(adm_new) =
            gw.terminal_bridge.admit_upgrade_seq(&new_id, &new_boot, 1)
        else {
            panic!("new admission must succeed after beat");
        };
        let (gw_new, mut node_new) = UnixStream::pair().unwrap();
        node_new
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        node_new
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        gw.terminal_bridge.attach_admitted_node(
            &new_id,
            &new_boot,
            "orb",
            adm_new,
            Box::new(gw_new),
            Vec::new(),
        );

        let (gw_rogue, mut node_rogue) = UnixStream::pair().unwrap();
        node_rogue
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        gw.terminal_bridge
            .attach_node(&old_id, &old_boot, "orb", Box::new(gw_rogue), Vec::new());
        assert_eq!(node_rogue.read(&mut eof_buf).unwrap_or(0), 0);

        push_test_inventory_frame(&gw, &mut node_new, "t_alive");
        assert_eq!(
            gw.terminal_bridge
                .list_terminals(spawn_node_proto::terminal_bridge::BridgeScope::All)
                .len(),
            1
        );

        gw.terminal_bridge.drain(Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reenrollment_enforces_beat_first_over_http_for_upgrade_and_cached_verbs() {
        use std::time::Duration;

        let (dir, gw) = reenroll_test_gateway("reenroll-http");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = crate::spawn_with(listener, &gw, 1, http::Timeouts::default()).unwrap();
        let addr = server.addr();

        let old_key = SigningKey::from_seed(&[3u8; 32]).unwrap().public_key();
        let new_signing = SigningKey::from_seed(&[4u8; 32]).unwrap();
        let new_signer = spawn_node_proto::NodeSigner::new(new_signing, &"c".repeat(32)).unwrap();
        let new_pub = new_signer.key.public_key();

        gw.publish_verified_key(&"1".repeat(64), old_key, &"a".repeat(32), Some("orb"));
        {
            let _enroll = gw.lock_enroll_auth();
            gw.evict_enrolled_node(&new_signer.node_id, Some("orb"));
        }
        assert!(gw.keys.get(&new_signer.node_id).is_none());

        let ws_key = base64::engine::general_purpose::STANDARD.encode(b"0123456789abcdef");
        let ws_headers = [
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", ws_key.as_str()),
            (
                "Sec-WebSocket-Protocol",
                spawn_node_proto::terminal_bridge::BRIDGE_WS_SUBPROTOCOL,
            ),
        ];

        assert_http_beat_first(addr, &new_signer, &ws_headers, 1);

        gw.publish_verified_key(
            &new_signer.node_id,
            new_pub,
            &new_signer.boot_id,
            Some("orb"),
        );
        let (ok_status, ok_head, _) = send_signed_gateway_request(
            addr,
            &new_signer,
            "/node/v1/terminal-bridge",
            3,
            &ws_headers,
        );
        assert_eq!(ok_status, 101, "{ok_head}");

        server.drain(Duration::from_secs(2));
        gw.terminal_bridge.drain(Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn assert_http_beat_first(
        addr: std::net::SocketAddr,
        signer: &spawn_node_proto::NodeSigner,
        ws_headers: &[(&str, &str)],
        seq_start: u64,
    ) {
        let (upgrade_status, _, upgrade_body) = send_signed_gateway_request(
            addr,
            signer,
            "/node/v1/terminal-bridge",
            seq_start,
            ws_headers,
        );
        assert_eq!(upgrade_status, 409);
        assert_eq!(
            serde_json::from_slice::<Value>(&upgrade_body).unwrap()["error"].as_str(),
            Some("beat_first")
        );

        let (manifest_status, _, manifest_body) = send_signed_gateway_request(
            addr,
            signer,
            "/node/v1/registry-manifest",
            seq_start + 1,
            &[("Connection", "close")],
        );
        assert_eq!(manifest_status, 409);
        assert_eq!(
            serde_json::from_slice::<Value>(&manifest_body).unwrap()["error"].as_str(),
            Some("beat_first")
        );
    }

    #[test]
    fn same_key_reenrollment_evicts_own_cache_and_session_until_next_beat() {
        use std::io::Read as _;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let (dir, gw) = reenroll_test_gateway("same-key-reenroll");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = crate::spawn_with(listener, &gw, 1, http::Timeouts::default()).unwrap();
        let addr = server.addr();

        let same_boot_signer = spawn_node_proto::NodeSigner::new(
            SigningKey::from_seed(&[5u8; 32]).unwrap(),
            &"a".repeat(32),
        )
        .unwrap();
        let next_boot_signer = spawn_node_proto::NodeSigner::new(
            SigningKey::from_seed(&[5u8; 32]).unwrap(),
            &"b".repeat(32),
        )
        .unwrap();
        let shared_pub = same_boot_signer.key.public_key();

        gw.publish_verified_key(
            &same_boot_signer.node_id,
            shared_pub,
            &same_boot_signer.boot_id,
            Some("orb"),
        );
        let (gw_live, mut node_live) = UnixStream::pair().unwrap();
        node_live
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        gw.terminal_bridge.attach_node(
            &same_boot_signer.node_id,
            &same_boot_signer.boot_id,
            "orb",
            Box::new(gw_live),
            Vec::new(),
        );

        {
            let _enroll = gw.lock_enroll_auth();
            gw.evict_enrolled_node(&same_boot_signer.node_id, Some("orb"));
        }
        assert!(gw.keys.get(&same_boot_signer.node_id).is_none());
        let mut eof_buf = [0u8; 16];
        assert_eq!(node_live.read(&mut eof_buf).unwrap_or(0), 0);

        let ws_key = base64::engine::general_purpose::STANDARD.encode(b"0123456789abcdef");
        let ws_headers = [
            ("Connection", "Upgrade"),
            ("Upgrade", "websocket"),
            ("Sec-WebSocket-Version", "13"),
            ("Sec-WebSocket-Key", ws_key.as_str()),
            (
                "Sec-WebSocket-Protocol",
                spawn_node_proto::terminal_bridge::BRIDGE_WS_SUBPROTOCOL,
            ),
        ];
        assert_http_beat_first(addr, &same_boot_signer, &ws_headers, 1);
        assert_http_beat_first(addr, &next_boot_signer, &ws_headers, 1);

        gw.publish_verified_key(
            &next_boot_signer.node_id,
            shared_pub,
            &next_boot_signer.boot_id,
            Some("orb"),
        );
        let (ok_status, ok_head, _) = send_signed_gateway_request(
            addr,
            &next_boot_signer,
            "/node/v1/terminal-bridge",
            3,
            &ws_headers,
        );
        assert_eq!(ok_status, 101, "{ok_head}");

        server.drain(Duration::from_secs(2));
        gw.terminal_bridge.drain(Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_grant_with_offload_rewrites_mirrored_urls_and_fits_limit() {
        let dir = std::env::temp_dir().join(format!("sngw-s3-grant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let node = "0".repeat(64);
        let cfg = crate::s3_offload::S3OffloadConfig::from_env(&|name| match name {
            crate::s3_offload::ENV_S3_ENDPOINT => {
                Some("https://acct.r2.cloudflarestorage.com".into())
            }
            crate::s3_offload::ENV_S3_BUCKET => Some("spawn-art".into()),
            crate::s3_offload::ENV_S3_CREDENTIALS_FILE => Some("/run/keep/s3.creds".into()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        let creds = crate::s3_offload::S3Credentials::from_parts("AKGRANT", "SKGRANT").unwrap();
        let s3 = S3Offload::new(cfg, creds, dir.clone());

        for ch in ['a', 'b', 'c'] {
            let d =
                spawn_cas::Digest::parse(&format!("sha256:{}", ch.to_string().repeat(64))).unwrap();
            let p = artifacts::artifact_path(&dir, &d);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"blob").unwrap();
            let mut m = p.as_os_str().to_os_string();
            m.push(".s3");
            std::fs::write(m, b"1\n").unwrap();
        }
        let bytes = build_grant_with_offload(
            &lease(None),
            &node,
            1_700_000_900_000,
            1_700_000_000,
            Some(&s3),
        )
        .unwrap();
        assert!(bytes.len() <= Limit::Grant.bytes(), "size={}", bytes.len());
        let grant: Grant = serde_json::from_slice(&bytes).unwrap();
        grant.validate().unwrap();
        let urls = grant.artifact_urls.unwrap();
        assert_eq!(urls.len(), 3);
        for item in &urls {
            assert!(
                item.url.starts_with(
                    "https://acct.r2.cloudflarestorage.com/spawn-art/artifacts/sha256/"
                )
            );
            assert!(item.url.contains("X-Amz-Signature="));
            assert!(!item.is_gateway_path());
        }

        // Remove baseline marker -> only delta & controller_pack rewrite; baseline stays relative.
        let base_d = spawn_cas::Digest::parse(&format!("sha256:{}", "b".repeat(64))).unwrap();
        let mut base_m = artifacts::artifact_path(&dir, &base_d)
            .as_os_str()
            .to_os_string();
        base_m.push(".s3");
        std::fs::remove_file(base_m).unwrap();
        let s3_fresh = S3Offload::new(
            s3.config().clone(),
            crate::s3_offload::S3Credentials::from_parts("AKGRANT", "SKGRANT").unwrap(),
            dir.clone(),
        );
        let partial_bytes = build_grant_with_offload(
            &lease(None),
            &node,
            1_700_000_900_000,
            1_700_000_000,
            Some(&s3_fresh),
        )
        .unwrap();
        let partial: Grant = serde_json::from_slice(&partial_bytes).unwrap();
        partial.validate().unwrap();
        let purls = partial.artifact_urls.unwrap();
        assert!(!purls[0].is_gateway_path());
        assert!(purls[1].is_gateway_path());
        assert!(!purls[2].is_gateway_path());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gateway_manifest_includes_presigned_url_only_when_mirrored() {
        let dir = std::env::temp_dir().join(format!("sngw-s3-mf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (art, res) = (dir.join("artifacts"), dir.join("results"));
        std::fs::create_dir_all(&art).unwrap();
        std::fs::create_dir_all(&res).unwrap();

        let pack_digest = spawn_cas::sha256_of(b"registry-pack");
        let reg_hex = "a".repeat(64);
        std::fs::write(
            art.join(REGISTRY_MANIFEST),
            format!(r#"{{"registry":"{reg_hex}","pack":{{"digest":"{pack_digest}","size":13}}}}"#),
        )
        .unwrap();

        let cfg = crate::s3_offload::S3OffloadConfig::from_env(&|name| match name {
            crate::s3_offload::ENV_S3_ENDPOINT => {
                Some("https://acct.r2.cloudflarestorage.com".into())
            }
            crate::s3_offload::ENV_S3_BUCKET => Some("spawn-art".into()),
            crate::s3_offload::ENV_S3_CREDENTIALS_FILE => Some("/run/keep/s3.creds".into()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        let creds = crate::s3_offload::S3Credentials::from_parts("AKMF", "SKMF").unwrap();
        let s3 = Arc::new(S3Offload::new(cfg, creds, art.clone()));

        let gw = Arc::new(
            Gateway::new(Settings {
                primary: SigningKey::from_seed(&[9u8; 32]).unwrap(),
                cells: vec!["c1".to_string()],
                public_prefix: String::new(),
                artifacts: art.clone(),
                results: res,
                cas_dir: None,
                staging_limits: crate::cas_sync::StagingLimits::default(),
                s3_offload: Some(s3),
                clock: system_clock(),
                connector: Arc::new(|| Err("unused mock connector".to_string())),
                db_pool: crate::dbpool::DEFAULT_DB_POOL,
            })
            .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = crate::spawn_with(listener, &gw, 1, http::Timeouts::default()).unwrap();
        let signer = spawn_node_proto::NodeSigner::new(
            SigningKey::from_seed(&[6u8; 32]).unwrap(),
            &"d".repeat(32),
        )
        .unwrap();
        gw.publish_verified_key(
            &signer.node_id,
            signer.key.public_key(),
            &signer.boot_id,
            Some("n"),
        );

        // Unmirrored: no pack.url.
        let (st1, _, b1) = send_signed_gateway_request(
            server.addr(),
            &signer,
            "/node/v1/registry-manifest",
            1,
            &[("Connection", "close")],
        );
        assert_eq!(st1, 200);
        let j1: Value = serde_json::from_slice(&b1).unwrap();
        assert!(j1["pack"].get("url").is_none());

        // Mirrored: pack.url carries presigned https:// URL.
        let pfile = artifacts::artifact_path(&art, &pack_digest);
        std::fs::create_dir_all(pfile.parent().unwrap()).unwrap();
        std::fs::write(&pfile, b"registry-pack").unwrap();
        let mut marker = pfile.as_os_str().to_os_string();
        marker.push(".s3");
        std::fs::write(marker, b"1\n").unwrap();

        let (st2, _, b2) = send_signed_gateway_request(
            server.addr(),
            &signer,
            "/node/v1/registry-manifest",
            2,
            &[("Connection", "close")],
        );
        assert_eq!(st2, 200);
        let j2: Value = serde_json::from_slice(&b2).unwrap();
        let url = j2["pack"]["url"].as_str().expect("presigned manifest url");
        assert!(
            url.starts_with("https://acct.r2.cloudflarestorage.com/spawn-art/artifacts/sha256/")
        );
        assert!(url.contains("X-Amz-Signature="));

        server.drain(std::time::Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
