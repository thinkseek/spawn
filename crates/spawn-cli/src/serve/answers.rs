//! How `spawn serve` sends what it read: validators, answers shared among
//! the pages that poll, and the lists' first lines.
//!
//! - Validation. Every API answer that succeeded carries a weak `ETag`, a
//!   hash of what it says; a request whose `If-None-Match` names it gets
//!   `304 Not Modified` and no body. Pure freshness clocks (`generated_at_ms`
//!   or `captured_at_ms` across [`CLOCKS`] and [`PATTERN_CLOCKS`] — covering
//!   `/api/overview`, `/api/fleet`, `/api/missions`, `/api/objectives`,
//!   `/api/approvals`, `/api/context/digest`, `/api/attention`,
//!   `/api/features`, `/api/objectives/pane`, and `/api/sessions/*/pane`,
//!   plus sub-minute/sub-MB `health` bucketing in `normalize_fleet_etag`) are
//!   left out of the hash: an answer that differs only there is the same
//!   answer, read later. The page keeps what it last read with its tag, sends
//!   the tag on every poll, and on a 304 knows the answer still holds now.
//! - Sharing. The boards every open page polls ([`shared`]) are computed
//!   once per moment: an answer is kept [`SHARE_FOR`] (one second) from
//!   when its reads began, and a request that accepts an answer that old
//!   gets it, or waits for the one being computed, instead of reading the
//!   database again. A request accepts one by saying so, `Cache-Control:
//!   max-age=<seconds>` (capped at [`SHARE_FOR`]), which the page sends on
//!   its polls (every two seconds or more, so it never reads an answer
//!   older than its poll). Any other request (a script, `curl`, a test
//!   that reads what it just wrote) is computed fresh, and what it read is
//!   then shared. So N open pages cost one computation a second per board,
//!   and nobody reads an answer from before their own write.
//! - Revalidation. A board's answer is kept with the [`AnswerStamp`] read
//!   before it was computed: the parts of the store's watermark (newest
//!   event, triage, feature map, attestation and node beat) its route reads
//!   ([`stamp`]). A shared read past [`SHARE_FOR`] whose stamp is unchanged
//!   takes the kept answer (its gzip already made) for up to [`valid_for`]
//!   from its computation, instead of computing it again. A shared
//!   read of `/api/fleet` or `/api/attention` may also take their slow
//!   inputs (disk records, backups, labels) kept a few seconds longer; any
//!   other reads them now (`input_cache.rs`).
//! - First lines. The boards' lists show a task's title and first lines;
//!   [`trim_texts`] cuts a long text to its first lines and says how long
//!   it was (`<field>_bytes`), and the whole text is a GET of its own,
//!   asked when the task is opened.
//!
//! - Compression. API answers and compressible static assets are
//!   negotiated with RFC 1952 `gzip` ([`super::gzip`]) whenever the client
//!   advertises `Accept-Encoding: gzip` and compression shrinks the payload,
//!   carrying `Vary: Accept-Encoding` and keeping the weak `ETag` (`W/"..."`).

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use spawn_postgres::ServeWatermark;
use tiny_http::{Header, Request, Response};

use super::gzip;

/// How long a board's answer is shared from when its reads began.
pub(super) const SHARE_FOR: Duration = Duration::from_secs(1);

/// Answers kept past this many keys are swept of the expired ones.
const SWEEP_PAST: usize = 64;

/// One answer of an API read: its status, its JSON body and, when it
/// succeeded, its validator; its gzip form is made once, at its first
/// compressed send, and kept with it.
#[derive(Debug, Clone)]
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) body: String,
    pub(super) etag: Option<String>,
    /// Earliest UTC epoch-ms deadline at which a time-bounded verdict in this
    /// answer (e.g. `/api/features` baseline TTL, rollback grace, or runtime
    /// probe expiry) becomes stale and must be recomputed regardless of DB watermark.
    valid_until_ms: Option<i64>,
    gzip: OnceLock<Option<Arc<[u8]>>>,
}

impl Answer {
    pub(super) fn new(status: u16, body: String, etag: Option<String>) -> Self {
        Self::new_with_deadline(status, body, etag, None)
    }

    pub(super) fn new_with_deadline(
        status: u16,
        body: String,
        etag: Option<String>,
        valid_until_ms: Option<i64>,
    ) -> Self {
        Self {
            status,
            body,
            etag,
            valid_until_ms,
            gzip: OnceLock::new(),
        }
    }

    fn expired_at(&self, now_ms: i64) -> bool {
        self.valid_until_ms
            .is_some_and(|deadline| now_ms > deadline)
    }

    /// The body gzip-compressed, when it is long enough and that shrinks it.
    fn gzip(&self) -> Option<&[u8]> {
        self.gzip
            .get_or_init(|| {
                (self.body.len() >= gzip::MIN_COMPRESS_BYTES)
                    .then(|| gzip::compress_if_smaller(self.body.as_bytes()))
                    .flatten()
                    .map(Arc::from)
            })
            .as_deref()
    }
}

impl PartialEq for Answer {
    fn eq(&self, other: &Self) -> bool {
        (self.status, &self.body, &self.etag) == (other.status, &other.body, &other.etag)
    }
}

impl Eq for Answer {}

fn min_deadline(slot: &mut Option<i64>, candidate: Option<i64>) {
    if let Some(ts) = candidate {
        *slot = Some(slot.map_or(ts, |cur| cur.min(ts)));
    }
}

fn evidence_expiry_ms(evidence: &Value, deadline: &mut Option<i64>) {
    if let Some(baseline) = evidence.get("baseline") {
        match baseline.get("ttl_state").and_then(Value::as_str) {
            Some("fresh") => {
                min_deadline(
                    deadline,
                    baseline.get("expires_at_ms").and_then(Value::as_i64),
                );
            }
            Some("rollback_grace") => min_deadline(
                deadline,
                baseline
                    .get("rollback_grace_until_ms")
                    .and_then(Value::as_i64),
            ),
            _ => {}
        }
    }
    if let Some(runtime) = evidence.get("runtime")
        && matches!(
            runtime.get("state").and_then(Value::as_str),
            Some("healthy" | "red")
        )
    {
        min_deadline(
            deadline,
            runtime.get("expires_at_ms").and_then(Value::as_i64),
        );
    }
}

/// Earliest UTC epoch-ms deadline at which any active signature TTL, rollback
/// grace, or runtime probe in a `/api/features` payload expires.
fn features_valid_until_ms(value: &Value) -> Option<i64> {
    let mut deadline = None;
    for mission in value
        .get("missions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(ev) = mission.get("release_evidence") {
            evidence_expiry_ms(ev, &mut deadline);
        }
        for feature in mission
            .get("features")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(ev) = feature.get("release_evidence") {
                evidence_expiry_ms(ev, &mut deadline);
            }
        }
    }
    deadline
}

/// The answer of a read of `path`: 200 with its weak ETag, or the error's
/// status (400 for a caller's mistake, `bad_request` prefixed, 503 when
/// saturated, else 500) and no tag.
pub(super) fn answer(path: &str, read: Result<Value, String>, bad_request: &str) -> Answer {
    match read {
        Ok(value) => {
            let body = value.to_string();
            let etag = etag(path, &value, &body);
            let valid_until_ms = (path == "/api/features")
                .then(|| features_valid_until_ms(&value))
                .flatten();
            Answer::new_with_deadline(200, body, Some(etag), valid_until_ms)
        }
        Err(error) => {
            let status = if error.starts_with(bad_request) {
                400
            } else if error.starts_with(super::BUSY) {
                503
            } else {
                500
            };
            Answer::new(
                status,
                serde_json::json!({ "error": error }).to_string(),
                None,
            )
        }
    }
}

/// Top-level fields of a path's answer that say only when it was made,
/// left out of its ETag.
fn clocks(path: &str) -> &'static [&'static str] {
    CLOCKS
        .iter()
        .chain(PATTERN_CLOCKS.iter())
        .find(|(pattern, _)| fits(pattern, path))
        .map_or(&[], |(_, fields)| fields)
}

/// Whether `path` fits `pattern`, segment by segment: a `*` segment is any
/// one segment that is not empty, any other must be equal.
fn fits(pattern: &str, path: &str) -> bool {
    let mut wanted = pattern.split('/');
    let mut given = path.split('/');
    loop {
        match (wanted.next(), given.next()) {
            (None, None) => return true,
            (Some("*"), Some(segment)) if !segment.is_empty() => {}
            (Some(want), Some(segment)) if want == segment => {}
            _ => return false,
        }
    }
}

/// [`clocks`]' table: a canonical path (`*` for one segment) and its clocks.
const CLOCKS: [(&str, &[&str]); 15] = [
    ("/api/overview", &["generated_at_ms"]),
    ("/api/home", &["generated_at_ms"]),
    ("/api/fleet", &["generated_at_ms"]),
    ("/api/missions", &["generated_at_ms"]),
    ("/api/objectives", &["generated_at_ms"]),
    ("/api/approvals", &["generated_at_ms"]),
    ("/api/context/digest", &["generated_at_ms"]),
    ("/api/attention", &["generated_at_ms"]),
    ("/api/features", &["generated_at_ms"]),
    ("/api/hardware", &["generated_at_ms"]),
    ("/api/objectives/pane", &["captured_at_ms"]),
    ("/api/cost", &["since_ms", "until_ms"]),
    (
        "/api/scorecard",
        &["since_ms", "until_ms", "previous_since_ms"],
    ),
    ("/api/scorecard/fleet", &["since_ms", "until_ms"]),
    ("/api/interventions", &["since_ms", "until_ms"]),
];

/// Dynamic clock paths whose segment pattern has `*`.
const PATTERN_CLOCKS: [(&str, &[&str]); 1] = [("/api/sessions/*/pane", &["captured_at_ms"])];

#[derive(Clone, Copy)]
enum EtagNorm {
    None,
    Fleet,
    Home,
    Cost,
}

impl EtagNorm {
    fn for_path(path: &str) -> Self {
        match path {
            "/api/fleet" => Self::Fleet,
            "/api/home" => Self::Home,
            "/api/cost" => Self::Cost,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Copy)]
enum ObjectScope {
    Root(EtagNorm),
    FleetHealth,
    FleetMemory,
    FleetStorage,
    FleetDiskItem,
    HomeFreshness,
    CostPrevious,
    Plain,
}

fn bucket_step(scope: ObjectScope, key: &str) -> Option<i64> {
    match (scope, key) {
        (ObjectScope::FleetHealth, "agent_ms_24h") => Some(60_000),
        (ObjectScope::FleetMemory, "available_bytes") => Some(32 * 1024 * 1024),
        (ObjectScope::FleetStorage | ObjectScope::FleetDiskItem, "free_bytes") => {
            Some(16 * 1024 * 1024)
        }
        _ => None,
    }
}

fn hash_json_value(hasher: &mut DefaultHasher, value: &Value, scope: ObjectScope) {
    match value {
        Value::Null => hasher.write_u8(0x00),
        Value::Bool(b) => {
            hasher.write_u8(0x01);
            hasher.write_u8(u8::from(*b));
        }
        Value::Number(num) => {
            hasher.write_u8(0x02);
            if let Some(i) = num.as_i64() {
                hasher.write_u8(0x01);
                hasher.write_i64(i);
            } else if let Some(u) = num.as_u64() {
                hasher.write_u8(0x02);
                hasher.write_u64(u);
            } else if let Some(f) = num.as_f64() {
                hasher.write_u8(0x03);
                let bits = if f == 0.0 { 0 } else { f.to_bits() };
                hasher.write_u64(bits);
            }
        }
        Value::String(s) => {
            hasher.write_u8(0x03);
            hasher.write_usize(s.len());
            hasher.write(s.as_bytes());
        }
        Value::Array(items) => {
            hasher.write_u8(0x04);
            let elem_scope = if matches!(scope, ObjectScope::FleetDiskItem) {
                ObjectScope::FleetDiskItem
            } else {
                ObjectScope::Plain
            };
            for item in items {
                hash_json_value(hasher, item, elem_scope);
            }
            hasher.write_u8(0xf4);
        }
        Value::Object(map) => hash_json_object(hasher, map, &[], scope),
    }
}

fn hash_json_object(
    hasher: &mut DefaultHasher,
    map: &serde_json::Map<String, Value>,
    top_skip: &[&str],
    scope: ObjectScope,
) {
    hasher.write_u8(0x05);
    for (key, value) in map {
        let skipped = match scope {
            ObjectScope::Root(_) => top_skip.contains(&key.as_str()),
            ObjectScope::FleetHealth => key == "generated_at_ms" || key == "agent_hours_24h",
            ObjectScope::HomeFreshness => key == "generated_at_ms",
            ObjectScope::CostPrevious => key == "since_ms" || key == "until_ms",
            _ => false,
        };
        if skipped {
            continue;
        }
        hasher.write_u8(0x03);
        hasher.write_usize(key.len());
        hasher.write(key.as_bytes());
        if let Some(step) = bucket_step(scope, key)
            && let Some(raw) = value.as_i64()
        {
            hasher.write_u8(0x02);
            hasher.write_u8(0x01);
            hasher.write_i64(raw.div_euclid(step));
            continue;
        }
        let child_scope = match (scope, key.as_str()) {
            (ObjectScope::Root(EtagNorm::Fleet), "health") => ObjectScope::FleetHealth,
            (ObjectScope::Root(EtagNorm::Home), "freshness") => ObjectScope::HomeFreshness,
            (ObjectScope::Root(EtagNorm::Cost), "previous") => ObjectScope::CostPrevious,
            (ObjectScope::FleetHealth, "memory") => ObjectScope::FleetMemory,
            (ObjectScope::FleetHealth, "storage") => ObjectScope::FleetStorage,
            (ObjectScope::FleetHealth, "disk") if value.is_array() => ObjectScope::FleetDiskItem,
            _ => ObjectScope::Plain,
        };
        hash_json_value(hasher, value, child_scope);
    }
    hasher.write_u8(0xf5);
}

/// The weak ETag of an answer of `path`: a stream hash of its body (`body`,
/// the serialization of `value`) without its volatile clocks or sub-minute jitter.
fn etag(path: &str, value: &Value, body: &str) -> String {
    let fields = clocks(path);
    let norm = EtagNorm::for_path(path);
    let mut hasher = DefaultHasher::new();
    match value.as_object() {
        Some(object)
            if fields.iter().any(|field| object.contains_key(*field))
                || matches!(norm, EtagNorm::Fleet) && object.contains_key("health")
                || matches!(norm, EtagNorm::Home) && object.contains_key("freshness")
                || matches!(norm, EtagNorm::Cost) && object.contains_key("previous") =>
        {
            hash_json_object(&mut hasher, object, fields, ObjectScope::Root(norm));
        }
        _ => hasher.write(body.as_bytes()),
    }
    format!("W/\"{:016x}\"", hasher.finish())
}

/// The weak ETag of a static file's bytes.
pub(super) fn file_etag(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    format!("W/\"{:016x}\"", hasher.finish())
}

/// Whether an `If-None-Match` value names `etag` (weak comparison: `W/`
/// is ignored on both sides), or is `*`.
pub(super) fn not_modified(if_none_match: Option<&str>, etag: &str) -> bool {
    let opaque = |tag: &str| {
        let tag = tag.trim();
        tag.strip_prefix("W/").unwrap_or(tag).to_string()
    };
    let wanted = opaque(etag);
    if_none_match.is_some_and(|value| {
        value
            .split(',')
            .any(|tag| tag.trim() == "*" || opaque(tag) == wanted)
    })
}

/// How old a shared answer a request accepts, from its `Cache-Control`:
/// `max-age=<seconds>`, at most [`SHARE_FOR`]; none (zero) without it, or
/// with `no-cache` or `no-store`.
pub(super) fn accepted_age(cache_control: Option<&str>) -> Duration {
    let Some(value) = cache_control else {
        return Duration::ZERO;
    };
    let mut age = Duration::ZERO;
    for directive in value
        .split(',')
        .map(|part| part.trim().to_ascii_lowercase())
    {
        if directive == "no-cache" || directive == "no-store" {
            return Duration::ZERO;
        }
        if let Some(seconds) = directive
            .strip_prefix("max-age=")
            .and_then(|seconds| seconds.trim_matches('"').parse::<u64>().ok())
        {
            age = Duration::from_secs(seconds).min(SHARE_FOR);
        }
    }
    age
}

/// Whether `path`'s answers are shared ([`SHARE_FOR`]): the boards every
/// open page polls, and the panes. `path` is canonical: `handle()` has
/// rewritten a legacy alias already. A session's commands and judgements,
/// its timeline, the log and a task's texts are read fresh every time (the
/// page's input box follows its commands).
pub(super) fn shared(path: &str) -> bool {
    matches!(
        path,
        "/api/home"
            | "/api/overview"
            | "/api/attention"
            | "/api/fleet"
            | "/api/missions"
            | "/api/objectives"
            | "/api/objectives/pane"
            | "/api/features"
            | "/api/scorecard"
            | "/api/approvals"
            | "/api/context/digest"
            | "/api/alerts"
            | "/api/interventions"
            | "/api/core-lines"
            | "/api/nodes"
            | "/api/cost"
            | "/api/grading"
            | "/api/verifications"
            | "/api/capabilities"
    ) || fits("/api/sessions/*/pane", path)
}

/// What a kept board answer was computed from: the parts of the store's
/// [`ServeWatermark`] its route reads ([`stamp`]). While a later read finds
/// the same stamp, the kept answer still holds and is sent again uncomputed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AnswerStamp([i64; 5]);

/// How long a kept answer of `path` may go on being revalidated by its
/// [`stamp`] instead of computed again; zero for none (the live panes, whose
/// terminals change with no row written, and every unshared read).
pub(super) fn valid_for(path: &str) -> Duration {
    match path {
        "/api/home" => Duration::from_secs(15),
        "/api/fleet" | "/api/nodes" => Duration::from_secs(10),
        "/api/cost" | "/api/scorecard" | "/api/core-lines" => Duration::from_secs(30),
        "/api/features"
        | "/api/objectives"
        | "/api/missions"
        | "/api/overview"
        | "/api/approvals"
        | "/api/alerts"
        | "/api/grading"
        | "/api/interventions"
        | "/api/verifications"
        | "/api/capabilities"
        | "/api/context/digest"
        | "/api/attention" => Duration::from_mins(5),
        _ => Duration::ZERO,
    }
}

/// The stamp of an answer of `path` read at `now_ms` against `mark`, with
/// the trust anchors file's mtime (`anchors_ns`, `/api/features` only).
/// Every board follows the control stream (`control_seq`); only the boards
/// that show live sessions (overview, approvals, attention, fleet, home)
/// follow their events too (`session_events_max_id`), and neither moves
/// with a worker's heartbeat or usage. Boards of the database alone never
/// follow a node's beat; those that show nodes follow their beats coarsely,
/// and the windowed counts (cost, scorecard, core lines) their clock every
/// half minute.
pub(super) fn stamp(
    path: &str,
    mark: &ServeWatermark,
    now_ms: i64,
    anchors_ns: i64,
) -> AnswerStamp {
    let control = mark.control_seq;
    let sessions = mark.session_events_max_id;
    AnswerStamp(match path {
        "/api/features" => [
            control,
            mark.feature_maps_max_ms,
            mark.attestations_max_ms,
            anchors_ns,
            mark.runtime_probes_max_ms,
        ],
        "/api/objectives" => [control, mark.feature_maps_max_ms, 0, 0, 0],
        "/api/cost" | "/api/scorecard" | "/api/core-lines" => [control, now_ms / 30_000, 0, 0, 0],
        "/api/nodes" => [control, mark.node_state_max_ms / 5_000, 0, 0, 0],
        "/api/overview" | "/api/approvals" => [control, sessions, 0, 0, 0],
        "/api/attention" => [control, sessions, mark.triage_max_ms, 0, 0],
        "/api/fleet" => [
            control,
            sessions,
            mark.node_state_max_ms / 5_000,
            now_ms / 5_000,
            0,
        ],
        "/api/home" => [
            control,
            sessions,
            mark.triage_max_ms,
            mark.feature_maps_max_ms,
            mark.node_state_max_ms / 10_000,
        ],
        _ => [control, 0, 0, 0, 0],
    })
}

/// The key a shared answer is kept under: the path and its query without
/// the token (a page that sends it in the URL shares with one that sends a
/// header).
pub(super) fn key(path: &str, query: &str) -> String {
    let rest: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && !pair.starts_with("token=") && *pair != "token")
        .collect();
    if rest.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", rest.join("&"))
    }
}

/// An answer kept for sharing: when its reads began, when it was last
/// known to hold (its reads, or a later read of the same [`AnswerStamp`]),
/// and the stamp read before it was computed.
struct Kept {
    computed_at: Instant,
    validated_at: Instant,
    stamp: Option<AnswerStamp>,
    answer: Arc<Answer>,
}

/// What one whole-response computation in flight gives its waiters. A
/// computation never returns an `Err` itself (its failures are encoded as
/// [`Answer::status`]); the only error carried here is a panic, which
/// wakes waiters so they re-decide and compute again.
struct AnswerFlight {
    /// The slot generation this flight's leader was assigned. Waiters use
    /// it after waking to tell whether a newer generation has since
    /// published (R2-2: a waiter joining A's flight must not take A once a
    /// newer B has superseded it).
    generation: u64,
    outcome: Mutex<Option<Result<Arc<Answer>, String>>>,
    ended: Condvar,
}

impl AnswerFlight {
    fn new(generation: u64) -> Arc<Self> {
        Arc::new(Self {
            generation,
            outcome: Mutex::new(None),
            ended: Condvar::new(),
        })
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn wait(&self) -> Result<Arc<Answer>, String> {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(given) = outcome.as_ref() {
                return given.clone();
            }
            outcome = self
                .ended
                .wait(outcome)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn end(&self, given: Result<Arc<Answer>, String>) {
        *self.outcome.lock().unwrap_or_else(PoisonError::into_inner) = Some(given);
        self.ended.notify_all();
    }
}

/// One key's mutable state. The per-key mutex guards only these short
/// decisions and the ordered publication; the potentially slow
/// `compute()` runs with no lock held.
#[derive(Default)]
struct SlotState {
    /// The newest published answer.
    kept: Option<Kept>,
    /// Monotonic generation of the newest publication: a computation that
    /// began earlier but ends later never overwrites a newer answer.
    published: u64,
    /// The next generation to assign (monotonic per key).
    next: u64,
    /// How many lead decisions this slot has taken (shared leaders and
    /// no-cache reads alike); tests pin same-query coalescing to one lead.
    leads: u64,
    /// The shared computation currently in flight (only `accepted > 0`
    /// leaders create one; a `no-cache` read computes alone).
    flight: Option<Arc<AnswerFlight>>,
    /// Number of lead computations currently running on this slot — shared
    /// leaders AND `no-cache` leads alike. Incremented under the slot lock
    /// when a lead decision is taken and decremented exactly once on the
    /// landing's finish path (normal publish or panic `Drop`). The sweep
    /// keeps a slot with `active_loads > 0` so a detached `no-cache` load
    /// still has its slot (and publication target) when it finishes (R2-2
    /// P2).
    active_loads: usize,
}

/// One key's pinned entry: its mutable [`SlotState`] plus the count of live
/// [`SlotPin`] guards. The pin count is serialized against the sweep in
/// [`Answers::pin_slot`] (both run under `Answers::slots`), so an entry with
/// a live pin can never be removed from the map — a waiter keeps observing
/// the same state across `flight.wait()` and its post-wake recheck (R2-2).
#[derive(Default)]
struct SlotEntry {
    state: Mutex<SlotState>,
    pins: AtomicUsize,
}

/// One key's entry, shared by every request for that key.
type Slot = Arc<SlotEntry>;

/// A non-`Clone` RAII pin on a [`Slot`] entry. [`Answers::pin_slot`]
/// increments `pins` while holding the map mutex; the sweep's `retain` reads
/// the same count under that mutex and keeps any pinned entry. Dropping the
/// guard decrements the count, so the entry becomes sweep-eligible again as
/// soon as the owning `get` call returns (including during a panic unwind).
struct SlotPin {
    slot: Slot,
}

impl Drop for SlotPin {
    fn drop(&mut self) {
        self.slot.pins.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The decision a request makes under its key's lock. A young kept answer
/// returns directly inside the lock; only waiting and leading reach the
/// match below.
enum SlotDecision {
    /// Join the computation in flight.
    Wait(Arc<AnswerFlight>),
    /// Lead generation `generation`, publishing through `flight` when this
    /// is a shared (accepted > 0) read.
    Lead {
        generation: u64,
        flight: Option<Arc<AnswerFlight>>,
    },
}

/// The shared answers, by [`key`].
#[derive(Default)]
pub(super) struct Answers {
    slots: Mutex<HashMap<String, Slot>>,
}

/// This server's shared answers.
pub(super) static ANSWERS: LazyLock<Answers> = LazyLock::new(Answers::default);

/// A leader's publication guard: on normal completion it publishes in
/// generation order and hands the answer to its flight's waiters; on panic
/// its [`Drop`] releases the flight and fails the waiters so they retry.
struct AnswerLanding {
    slot: Slot,
    generation: u64,
    at: Instant,
    stamp: Option<AnswerStamp>,
    flight: Option<Arc<AnswerFlight>>,
    landed: bool,
}

impl AnswerLanding {
    fn publish(mut self, answer: Arc<Answer>) -> Arc<Answer> {
        self.landed = true;
        self.finish(Some(Arc::clone(&answer)));
        answer
    }

    fn finish(&self, given: Option<Arc<Answer>>) {
        {
            let mut state = self
                .slot
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Exactly once per landing: `publish` marks `landed` and calls
            // finish, while the panic `Drop` calls finish(None) only when
            // `landed` is still false.
            state.active_loads = state.active_loads.saturating_sub(1);
            if let Some(answer) = &given
                && self.generation > state.published
            {
                state.published = self.generation;
                state.kept = Some(Kept {
                    computed_at: self.at,
                    validated_at: self.at,
                    stamp: self.stamp,
                    answer: Arc::clone(answer),
                });
            }
            if let Some(flight) = &self.flight
                && state
                    .flight
                    .as_ref()
                    .is_some_and(|mine| Arc::ptr_eq(mine, flight))
            {
                state.flight = None;
            }
        }
        if let Some(flight) = &self.flight {
            flight.end(match given {
                Some(answer) => Ok(answer),
                None => Err("the whole-response computation panicked".to_string()),
            });
        }
    }
}

impl Drop for AnswerLanding {
    fn drop(&mut self) {
        if !self.landed {
            self.finish(None);
        }
    }
}

impl Answers {
    /// [`Self::get_validated`] with no revalidation: a kept answer is
    /// taken only while at most `accepted` old.
    #[cfg(test)]
    pub(super) fn get(
        &self,
        key: &str,
        accepted: Duration,
        compute: impl FnOnce() -> Answer,
    ) -> Arc<Answer> {
        self.get_validated(key, accepted, Duration::ZERO, || None, compute)
    }

    /// The answer for `key`: one kept from at most `accepted` ago, or one
    /// computed at most `valid_for` ago whose [`AnswerStamp`] is still
    /// `stamp()`'s (it is then known to hold now), or the one another
    /// request is computing (waited for), or `compute`'s, published with
    /// the stamp read before it began (a write during the computation
    /// changes the next stamp, so it is never hidden). With `accepted`
    /// zero (`no-cache`), `compute` always runs; its result is published
    /// only in monotonic generation order, so an older computation that
    /// finishes late can never republish stale bytes over a newer
    /// `no-cache` answer. Every `compute` and `stamp` runs outside the key
    /// mutex, and concurrent shared misses coalesce onto one flight.
    pub(super) fn get_validated(
        &self,
        key: &str,
        accepted: Duration,
        valid_for: Duration,
        stamp: impl Fn() -> Option<AnswerStamp>,
        compute: impl FnOnce() -> Answer,
    ) -> Arc<Answer> {
        // Pin the key's entry for the whole invocation. The guard is bound
        // before `AnswerLanding` (a local of the lead arm), so if `compute()`
        // panics the landing's `Drop` runs first — releasing `active_loads`
        // and the flight — while this pin still counts; `SlotPin::drop` then
        // decrements the pin during the unwind. Because the pin makes the
        // sweep retain this exact entry, the post-wake generation recheck and
        // every retry loop observe the same slot a newer `no-cache` read may
        // have published into (R2-2).
        let pin = self.pin_slot(key);
        let slot = &pin.slot;
        let mut compute = Some(compute);
        // The stamp now, read at most once per call (outside the lock).
        let mut current: Option<Option<AnswerStamp>> = None;
        loop {
            let decision = {
                let mut state = slot.state.lock().unwrap_or_else(PoisonError::into_inner);
                if accepted.is_zero() {
                    // A no-cache read never takes or joins: it computes its
                    // own fresh generation and publishes in order.
                    state.next += 1;
                    state.leads += 1;
                    state.active_loads += 1;
                    SlotDecision::Lead {
                        generation: state.next,
                        flight: None,
                    }
                } else {
                    let mut unread = false;
                    if let Some(kept) = &mut state.kept
                        && !kept.answer.expired_at(super::now_ms())
                    {
                        if kept.validated_at.elapsed() <= accepted {
                            return Arc::clone(&kept.answer);
                        }
                        if kept.stamp.is_some() && kept.computed_at.elapsed() <= valid_for {
                            match current {
                                Some(now) if now == kept.stamp => {
                                    kept.validated_at = Instant::now();
                                    return Arc::clone(&kept.answer);
                                }
                                Some(_) => {}
                                None => unread = true,
                            }
                        }
                    }
                    if unread {
                        drop(state);
                        current = Some(stamp());
                        continue;
                    }
                    if let Some(flight) = &state.flight {
                        SlotDecision::Wait(Arc::clone(flight))
                    } else {
                        state.next += 1;
                        state.leads += 1;
                        state.active_loads += 1;
                        let generation = state.next;
                        let flight = AnswerFlight::new(generation);
                        state.flight = Some(Arc::clone(&flight));
                        SlotDecision::Lead {
                            generation,
                            flight: Some(flight),
                        }
                    }
                }
            };
            match decision {
                SlotDecision::Wait(flight) => {
                    // If the leader panicked (`Err`), or its answer is now
                    // superseded with no young kept rescue (R2-2 below), the
                    // arm ends and the loop head re-decides with this
                    // request's own computation (still unused).
                    if let Ok(answer) = flight.wait() {
                        // R2-2: the flight carries its leader's generation.
                        // While this waiter parked, a newer generation may
                        // have published — e.g. a no-cache B that ran after
                        // Shared A's flight was formed and aged past the
                        // `accepted` window before A finished. Never hand the
                        // waiter the superseded flight answer in that case.
                        let flight_gen = flight.generation();
                        let now = Instant::now();
                        let handed = {
                            let state = slot.state.lock().unwrap_or_else(PoisonError::into_inner);
                            if state.published <= flight_gen {
                                // This flight's own publication is still the
                                // newest (or its leader is the one that just
                                // published): its answer is current.
                                Some(answer)
                            } else if let Some(kept) = &state.kept
                                && !kept.answer.expired_at(super::now_ms())
                                && now.saturating_duration_since(kept.validated_at) < accepted
                            {
                                // A newer answer exists and is still inside
                                // this request's acceptance window: take it.
                                Some(Arc::clone(&kept.answer))
                            } else {
                                // Superseded and the newer kept answer has
                                // aged out: lead/join a fresh load with this
                                // request's still-unused compute.
                                None
                            }
                        };
                        if let Some(answer) = handed {
                            return answer;
                        }
                        // Superseded and no young kept answer: reaching the
                        // end of this arm loops back to the decision and
                        // leads/joins a fresh load with this compute.
                    }
                }
                SlotDecision::Lead { generation, flight } => {
                    let compute = compute
                        .take()
                        .expect("each get leads at most once with its compute");
                    let mut landing = AnswerLanding {
                        slot: Arc::clone(slot),
                        generation,
                        at: Instant::now(),
                        stamp: None,
                        flight,
                        landed: false,
                    };
                    // The stamp is read before the reads begin, so a write
                    // they miss moves the next stamp past it.
                    if !valid_for.is_zero() {
                        landing.stamp = current.unwrap_or_else(&stamp);
                    }
                    let answer = Arc::new(compute());
                    return landing.publish(answer);
                }
            }
        }
    }

    /// Forget `key`'s kept answer and every computation in flight for it,
    /// so the next read computes one that sees a write just made.
    pub(super) fn forget(&self, key: &str) {
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned();
        if let Some(slot) = slot {
            let mut state = slot.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.kept = None;
            state.next += 1;
            state.published = state.next;
        }
    }

    /// Pin `key`'s entry for the caller's whole `get` invocation, creating
    /// it when absent. Past [`SWEEP_PAST`] keys, expired entries with no
    /// live load and no pin are swept first. The pin count is incremented
    /// under the same `slots` mutex that runs the sweep's `retain`, so the
    /// returned [`SlotPin`] guarantees its entry stays in the map and keeps
    /// its identity until the guard drops — across `flight.wait()`, the
    /// post-wake generation recheck, and retry loops (R2-2).
    fn pin_slot(&self, key: &str) -> SlotPin {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if slots.len() > SWEEP_PAST && !slots.contains_key(key) {
            slots.retain(|_, slot| {
                // A live pin means a `get` is still using this exact entry —
                // it may be parked in `flight.wait()` or about to run its
                // post-wake recheck, in the window after the leader's landing
                // cleared `flight`/`active_loads` and before the waiter wakes.
                // Never sweep a pinned entry, however old or idle it looks.
                if slot.pins.load(Ordering::Acquire) > 0 {
                    return true;
                }
                match slot.state.try_lock() {
                    Ok(state) => {
                        let young = state
                            .kept
                            .as_ref()
                            .is_some_and(|kept| kept.validated_at.elapsed() <= SHARE_FOR);
                        // A slot with a lead still running (shared flight or a
                        // no-cache load that has `flight: None`) must survive:
                        // its landing publishes into this exact slot (R2-2 P2).
                        young || state.flight.is_some() || state.active_loads > 0
                    }
                    // A lock is held only across a short decision/publication;
                    // never remove a slot a request is actively touching.
                    Err(_) => true,
                }
            });
        }
        let slot = Arc::clone(slots.entry(key.to_string()).or_default());
        // Increment while still holding `slots`: this serializes the fetch_add
        // against the retain above and every later sweep, so the entry is
        // pinned before the map mutex is released. `Relaxed` suffices because
        // the mutex itself orders this write against the sweep's `Acquire`
        // load in the same critical section.
        slot.pins.fetch_add(1, Ordering::Relaxed);
        drop(slots);
        SlotPin { slot }
    }

    /// How many keys are kept (for tests).
    #[cfg(test)]
    fn len(&self) -> usize {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// How many live [`SlotPin`] guards `key`'s entry currently has (for
    /// R2-2 pin-sweep teeth and unwind-cleanup tests). A missing key reads 0.
    #[cfg(test)]
    fn pin_count(&self, key: &str) -> usize {
        let slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots
            .get(key)
            .map_or(0, |slot| slot.pins.load(Ordering::Acquire))
    }

    /// How many lead decisions `key`'s slot has taken (for transport
    /// coalescing tests): a burst of same-query shared reads must lead
    /// exactly once and let every other request wait on / take that answer.
    #[cfg(test)]
    pub(super) fn lead_count(&self, key: &str) -> u64 {
        let slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.get(key).map_or(0, |slot| {
            slot.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .leads
        })
    }

    /// How many lead computations are currently running on `key`'s slot
    /// (shared leaders and no-cache leads alike; for R2-2 sweep teeth).
    #[cfg(test)]
    fn active_loads(&self, key: &str) -> usize {
        let slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.get(key).map_or(0, |slot| {
            slot.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .active_loads
        })
    }
}

/// `Cache-Control` of every API answer: the page asks again every time
/// (with its tag), and no cache in between keeps one.
const API_CACHE_CONTROL: &str = "no-cache";

/// Send `answer` to `request`: 304 with the tag alone when the request's
/// `If-None-Match` names it, else the answer (gzip-compressed when the client
/// advertises `Accept-Encoding: gzip` and compression shrinks the payload).
pub(super) fn respond(
    request: Request,
    answer: &Answer,
    if_none_match: Option<&str>,
) -> Result<(), String> {
    let accept_encoding = super::header(&request, "Accept-Encoding").map(str::to_string);
    let cache = Header::from_bytes("Cache-Control", API_CACHE_CONTROL).expect("static header");
    let vary = Header::from_bytes("Vary", "Accept-Encoding").expect("static header");
    let tag = answer
        .etag
        .as_deref()
        .map(|etag| Header::from_bytes("ETag", etag).expect("a hex tag is a valid header"));
    let unchanged = answer
        .etag
        .as_deref()
        .is_some_and(|etag| not_modified(if_none_match, etag));
    let mut response = match tag {
        Some(tag) if unchanged => Response::empty(304)
            .with_header(tag)
            .with_header(cache)
            .with_header(vary)
            .boxed(),
        tag => {
            let kind = Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                .expect("static header");
            let mut response = if gzip::accepts_gzip(accept_encoding.as_deref())
                && let Some(compressed) = answer.gzip()
            {
                Response::from_data(compressed)
                    .with_status_code(answer.status)
                    .with_header(kind)
                    .with_header(cache)
                    .with_header(
                        Header::from_bytes("Content-Encoding", "gzip").expect("static header"),
                    )
                    .with_header(vary)
            } else {
                Response::from_string(answer.body.clone())
                    .with_status_code(answer.status)
                    .with_header(kind)
                    .with_header(cache)
                    .with_header(vary)
            };
            if let Some(tag) = tag {
                response.add_header(tag);
            }
            response.boxed()
        }
    };
    if let Some(link) = super::successor_link() {
        response.add_header(link);
    }
    response.add_header(super::no_referrer());
    if answer.status >= 500 {
        // Issue #444: a board/read answer that failed with 5xx is captured
        // through the same redacted spool as the JSON API's `json_response`
        // errors. The route prefers the canonical attribution set by
        // `serve::handle`; the request URL is the fallback in direct tests.
        let route = spawn_core::server_error::current_route()
            .or_else(|| Some(request.url().to_owned()))
            .unwrap_or_else(|| "/".to_owned());
        spawn_core::server_error::capture_http(
            spawn_core::server_error::Service::SpawnServe,
            &route,
            answer.status,
            &error_summary(&answer.body),
        );
    }
    request.respond(response).map_err(|error| error.to_string())
}

/// Pull the person-facing `error` message out of a JSON answer body for the
/// server-error summary; a body that is not the `{"error": ...}` shape is
/// passed through verbatim. The core spool applies redaction and the
/// character bound, so no secret can be serialized here.
fn error_summary(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| body.to_owned())
}

/// `Cache-Control` of a static file: the build's `assets/` are named by
/// their content (Vite), so a name never changes what it holds; anything
/// else (index.html) is asked again every time, with its tag.
pub(super) fn file_cache_control(relative: &str) -> &'static str {
    if relative.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

/// Lines of a text a list shows.
pub(super) const EXCERPT_LINES: usize = 6;

/// Bytes of a text a list shows.
pub(super) const EXCERPT_BYTES: usize = 480;

/// The first lines of `text`: at most `lines` lines and `bytes` bytes,
/// cut at a character boundary. A prefix of `text`.
pub(super) fn excerpt(text: &str, lines: usize, bytes: usize) -> &str {
    let by_lines = text
        .match_indices('\n')
        .nth(lines.saturating_sub(1))
        .map_or(text.len(), |(at, _)| at);
    let mut end = by_lines.min(bytes).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Each of `fields` of `object` (a JSON object) cut to its first lines
/// ([`excerpt`]), with its whole length in bytes beside it as
/// `<field>_bytes` (0 for a null or absent one). With `keep` false the
/// field is null and only its length is sent.
pub(super) fn trim_texts(
    object: &mut Value,
    fields: &[&str],
    lines: usize,
    bytes: usize,
    keep: bool,
) {
    let Some(object) = object.as_object_mut() else {
        return;
    };
    for field in fields {
        let (length, cut) = match object.get(*field).and_then(Value::as_str) {
            Some(text) => (
                text.len(),
                keep.then(|| Value::from(excerpt(text, lines, bytes))),
            ),
            None => (0, None),
        };
        if object.contains_key(*field) || length > 0 {
            object.insert((*field).to_string(), cut.unwrap_or(Value::Null));
        }
        object.insert(format!("{field}_bytes"), Value::from(length));
    }
}

/// Whether a mission is closed, as the page folds it (web/src/ordering.ts
/// `isActiveMission`): not halted, and in a state other than open or
/// active.
fn closed(mission: &Value) -> bool {
    mission["halted"].is_null()
        && mission["state"]
            .as_str()
            .is_some_and(|state| state != "open" && state != "active")
}

/// `/api/missions`' board as the page's lists show it: every task's brief
/// and review note cut to their first lines, and its report too, except in
/// a closed mission or a cancelled task (both folded on the page), whose
/// report is sent as its length alone. The texts in full are
/// `/api/tasks/<n>`.
pub(super) fn slim_board(board: &mut Value) {
    let Some(missions) = board.get_mut("missions").and_then(Value::as_array_mut) else {
        return;
    };
    for mission in missions {
        let folded = closed(mission);
        let Some(tasks) = mission.get_mut("tasks").and_then(Value::as_array_mut) else {
            continue;
        };
        for task in tasks {
            let cancelled = task["state"] == "cancelled";
            trim_texts(
                task,
                &["brief", "review_note"],
                EXCERPT_LINES,
                EXCERPT_BYTES,
                true,
            );
            trim_texts(
                task,
                &["report"],
                EXCERPT_LINES,
                EXCERPT_BYTES,
                !folded && !cancelled,
            );
        }
    }
}

/// Fields kept on a task's `last_gate` object in `/api/missions?summary=1`.
const SUMMARY_GATE_FIELDS: &[&str] = &["verdict", "reason", "metric", "candidate", "at_ms"];

/// Fields kept on each entry of a task's `stages` array in `/api/missions?summary=1`.
const SUMMARY_STAGE_FIELDS: &[&str] = &["stage", "verdict", "at_ms", "took_ms"];

fn pick_fields(value: &mut Value, allowed: &[&str]) {
    if let Some(obj) = value.as_object_mut() {
        obj.retain(|key, _| allowed.contains(&key.as_str()));
    }
}

/// Summary view of `/api/missions` for `/api/missions?summary=1`: keeps live
/// mission/task status, counters, halt context, and light stage summaries
/// needed by Home (`normalizeMissions` + `digestSince`, and the server's own
/// `/api/home`), Fleet, and Sidebar while stripping full text excerpts, bulky
/// stage details, closed-mission `last_gate`/`activity` payloads, residents'
/// charters and retired objectives' reasons (only the whole board's
/// Missions view shows them) to keep polling payloads small.
pub(super) fn summary_board(board: &mut Value) {
    for resident in items_mut(board, "residents") {
        drop_field(resident, "charter");
    }
    let Some(missions) = board.get_mut("missions").and_then(Value::as_array_mut) else {
        return;
    };
    for mission in missions {
        for retired in items_mut(mission, "retired") {
            drop_field(retired, "reason");
        }
        let folded = closed(mission);
        let Some(tasks) = mission.get_mut("tasks").and_then(Value::as_array_mut) else {
            continue;
        };
        for task in tasks {
            trim_texts(
                task,
                &["brief", "review_note", "report"],
                EXCERPT_LINES,
                EXCERPT_BYTES,
                false,
            );
            let Some(obj) = task.as_object_mut() else {
                continue;
            };
            if let Some(stages) = obj.get_mut("stages").and_then(Value::as_array_mut) {
                for stage in stages {
                    pick_fields(stage, SUMMARY_STAGE_FIELDS);
                }
            }
            if folded {
                if obj.contains_key("last_gate") {
                    obj.insert("last_gate".to_string(), Value::Null);
                }
                if obj.contains_key("activity") {
                    obj.insert("activity".to_string(), Value::Null);
                }
                continue;
            }
            if let Some(last_gate) = obj.get_mut("last_gate") {
                pick_fields(last_gate, SUMMARY_GATE_FIELDS);
            }
        }
    }
}

/// Lines of an objective's prompt `/api/objectives` sends: as many as its
/// card shows. Opened, the page reads the whole prompt
/// (`/api/objectives/<mission>/<id>`).
const PROMPT_LINES: usize = 10;

/// Bytes of an objective's prompt `/api/objectives` sends.
const PROMPT_BYTES: usize = 240;

/// Bytes of a retirement's or a gate verdict's reason `/api/objectives`
/// sends (a list line; the task's own read has its verdicts whole).
const REASON_BYTES: usize = 300;

/// The array `field` of `value`, each of its items (none when absent).
fn items_mut<'a>(value: &'a mut Value, field: &str) -> impl Iterator<Item = &'a mut Value> {
    value
        .get_mut(field)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
}

fn drop_field(value: &mut Value, field: &str) {
    if let Some(object) = value.as_object_mut() {
        object.remove(field);
    }
}

/// `value`'s `reason` cut to its first [`REASON_BYTES`].
fn cap_reason(value: &mut Value) {
    if let Some(Value::String(reason)) = value.get_mut("reason")
        && reason.len() > REASON_BYTES
    {
        let end = excerpt(reason, usize::MAX, REASON_BYTES).len();
        reason.truncate(end);
    }
}

/// `/api/objectives`'s missions as the page shows them: each objective's prompt
/// cut to its first lines (whole at `/api/objectives/<mission>/<id>`), each
/// task's brief and review note as their lengths alone (no list of the page
/// shows them; the task in full is `/api/tasks/<id>/gate`), and every
/// retirement's and gate verdict's reason cut to a list line's.
pub(super) fn slim_rsi(missions: &mut [Value]) {
    for mission in missions {
        for retired in items_mut(mission, "retired") {
            cap_reason(retired);
        }
        for objective in items_mut(mission, "objectives") {
            trim_texts(objective, &["prompt"], PROMPT_LINES, PROMPT_BYTES, true);
            if let Some(retired) = objective.get_mut("retired") {
                cap_reason(retired);
            }
        }
        for task in items_mut(mission, "tasks") {
            trim_texts(
                task,
                &["brief", "review_note"],
                EXCERPT_LINES,
                EXCERPT_BYTES,
                false,
            );
            for gate in items_mut(task, "gates") {
                cap_reason(gate);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::json;

    use super::{
        Answer, AnswerStamp, Answers, PoisonError, SHARE_FOR, SWEEP_PAST, ServeWatermark,
        accepted_age, answer, excerpt, file_cache_control, key, not_modified, shared, slim_board,
        slim_rsi, stamp, summary_board, trim_texts, valid_for,
    };

    #[test]
    fn an_answer_is_tagged_by_what_it_says_and_an_error_is_not_tagged() {
        let one = answer("/api/fleet", Ok(json!({"a": 1})), "bad request: ");
        let same = answer("/api/fleet", Ok(json!({"a": 1})), "bad request: ");
        let other = answer("/api/fleet", Ok(json!({"a": 2})), "bad request: ");
        assert_eq!(one.status, 200);
        assert_eq!(one.body, r#"{"a":1}"#);
        let tag = one.etag.clone().expect("a tag");
        assert!(tag.starts_with("W/\"") && tag.ends_with('"'), "{tag}");
        assert_eq!(one.etag, same.etag);
        assert_ne!(one.etag, other.etag);

        let bad = answer("/api/fleet", Err("bad request: no".into()), "bad request: ");
        assert_eq!((bad.status, bad.etag), (400, None));
        assert_eq!(bad.body, r#"{"error":"bad request: no"}"#);
        let failed = answer("/api/fleet", Err("down".into()), "bad request: ");
        assert_eq!((failed.status, failed.etag), (500, None));
    }

    #[test]
    fn a_clock_that_only_says_when_is_left_out_of_the_tag_and_kept_in_the_body() {
        let early = answer(
            "/api/objectives",
            Ok(json!({"generated_at_ms": 1, "missions": []})),
            "",
        );
        let late = answer(
            "/api/objectives",
            Ok(json!({"generated_at_ms": 2, "missions": []})),
            "",
        );
        assert_eq!(early.etag, late.etag, "the same answer, read later");
        assert!(late.body.contains("\"generated_at_ms\":2"));
        let changed = answer(
            "/api/objectives",
            Ok(json!({"generated_at_ms": 2, "missions": [1]})),
            "",
        );
        assert_ne!(early.etag, changed.etag);
        // The feature map's clock is its own too: deleting the `/api/features`
        // row of CLOCKS makes the page poll a fresh tag every four seconds.
        let features = |at: i64, missions: serde_json::Value| {
            answer(
                "/api/features",
                Ok(json!({"generated_at_ms": at, "missions": missions})),
                "",
            )
        };
        let first = features(1, json!([]));
        let later = features(2, json!([]));
        assert_eq!(first.etag, later.etag, "the map, read later");
        assert!(later.body.contains("\"generated_at_ms\":2"));
        assert_ne!(first.etag, features(2, json!([1])).etag);
        // Panes and /api/missions leave their clocks out of the tag while keeping exact values in the body.
        let pane = |at: i64| {
            answer(
                "/api/sessions/session_a/pane",
                Ok(json!({"captured_at_ms": at, "text": "x"})),
                "",
            )
            .etag
        };
        assert_eq!(pane(1), pane(2));

        let missions_early = answer(
            "/api/missions",
            Ok(json!({"generated_at_ms": 1, "missions": []})),
            "",
        );
        let missions_late = answer(
            "/api/missions",
            Ok(json!({"generated_at_ms": 9999, "missions": []})),
            "",
        );
        assert_eq!(missions_early.etag, missions_late.etag);
        assert!(missions_late.body.contains("\"generated_at_ms\":9999"));
        assert_ne!(
            missions_early.etag,
            answer(
                "/api/missions",
                Ok(json!({"generated_at_ms": 9999, "missions": [1]})),
                "",
            )
            .etag
        );
    }

    #[test]
    fn fleet_etag_ignores_clock_and_sub_mb_telemetry_jitter_while_keeping_body() {
        let fleet_payload = |at: i64,
                             free_bytes: i64,
                             avail_bytes: i64,
                             agent_ms: i64,
                             agents: serde_json::Value| {
            answer(
                "/api/fleet",
                Ok(json!({
                    "generated_at_ms": at,
                    "agents": agents,
                    "health": {
                        "generated_at_ms": at,
                        "agent_ms_24h": agent_ms,
                        "agent_hours_24h": 1.0 + f64::from(i32::try_from(agent_ms).expect("ms")) / 3_600_000.0,
                        "memory": { "available_bytes": avail_bytes },
                        "storage": { "free_bytes": free_bytes },
                        "disk": [{ "free_bytes": free_bytes }]
                    }
                })),
                "",
            )
        };
        let f1 = fleet_payload(
            1_000,
            44_206_051_328,
            2_139_088_007_168,
            37_413_512,
            json!([]),
        );
        let f2 = fleet_payload(
            5_000,
            44_205_912_064,
            2_139_076_714_496,
            37_411_300,
            json!([]),
        );
        assert_eq!(
            f1.etag, f2.etag,
            "sub-MB / sub-minute fleet jitter keeps ETag"
        );
        assert!(f2.body.contains("\"generated_at_ms\":5000"));
        assert!(f2.body.contains("44205912064"));
        let f_changed = fleet_payload(
            5_000,
            44_205_912_064,
            2_139_076_714_496,
            37_411_300,
            json!([{"id": 1}]),
        );
        assert_ne!(f1.etag, f_changed.etag, "agent change updates fleet ETag");
    }

    #[test]
    fn home_cost_scorecard_and_interventions_etags_ignore_clocks_and_hash_body() {
        let h1 = answer(
            "/api/home",
            Ok(json!({
                "generated_at_ms": 1_000,
                "freshness": { "generated_at_ms": 1_000, "source": "live" },
                "missions": [{ "id": 1 }]
            })),
            "",
        );
        let h2 = answer(
            "/api/home",
            Ok(json!({
                "generated_at_ms": 9_000,
                "freshness": { "generated_at_ms": 9_000, "source": "live" },
                "missions": [{ "id": 1 }]
            })),
            "",
        );
        let h_changed = answer(
            "/api/home",
            Ok(json!({
                "generated_at_ms": 9_000,
                "freshness": { "generated_at_ms": 9_000, "source": "live" },
                "missions": [{ "id": 2 }]
            })),
            "",
        );
        assert_eq!(h1.etag, h2.etag);
        assert_ne!(h1.etag, h_changed.etag);

        let c1 = answer(
            "/api/cost",
            Ok(json!({
                "since_ms": 100,
                "until_ms": 200,
                "total": 12.5,
                "previous": { "since_ms": 0, "until_ms": 100, "total": 10.0 }
            })),
            "",
        );
        let c2 = answer(
            "/api/cost",
            Ok(json!({
                "since_ms": 110,
                "until_ms": 210,
                "total": 12.5,
                "previous": { "since_ms": 10, "until_ms": 110, "total": 10.0 }
            })),
            "",
        );
        let c_changed = answer(
            "/api/cost",
            Ok(json!({
                "since_ms": 110,
                "until_ms": 210,
                "total": 13.0,
                "previous": { "since_ms": 10, "until_ms": 110, "total": 10.0 }
            })),
            "",
        );
        assert_eq!(c1.etag, c2.etag);
        assert_ne!(c1.etag, c_changed.etag);

        for (path, extra_key) in [
            ("/api/scorecard", Some("previous_since_ms")),
            ("/api/scorecard/fleet", None),
            ("/api/interventions", None),
        ] {
            let mut a = json!({ "since_ms": 100, "until_ms": 200, "landed": 3 });
            let mut b = json!({ "since_ms": 500, "until_ms": 600, "landed": 3 });
            if let Some(k) = extra_key {
                a[k] = json!(50);
                b[k] = json!(450);
            }
            let c = json!({ "since_ms": 500, "until_ms": 600, "landed": 4 });
            assert_eq!(
                answer(path, Ok(a.clone()), "").etag,
                answer(path, Ok(b), "").etag
            );
            assert_ne!(answer(path, Ok(a), "").etag, answer(path, Ok(c), "").etag);
        }
    }

    #[test]
    fn if_none_match_compares_weakly_and_takes_lists_and_a_star() {
        let tag = "W/\"00ff\"";
        assert!(not_modified(Some("W/\"00ff\""), tag));
        assert!(not_modified(Some("\"00ff\""), tag), "weak comparison");
        assert!(not_modified(Some("\"1\", W/\"00ff\""), tag));
        assert!(not_modified(Some("*"), tag));
        assert!(!not_modified(Some("W/\"00fe\""), tag));
        assert!(!not_modified(Some(""), tag));
        assert!(!not_modified(None, tag));
    }

    #[test]
    fn a_request_accepts_a_shared_answer_only_by_saying_how_old_capped_at_a_second() {
        assert_eq!(accepted_age(None), Duration::ZERO);
        assert_eq!(accepted_age(Some("max-age=1")), SHARE_FOR);
        assert_eq!(accepted_age(Some("max-age=60")), SHARE_FOR, "capped");
        assert_eq!(accepted_age(Some("max-age=0")), Duration::ZERO);
        assert_eq!(accepted_age(Some("no-cache")), Duration::ZERO);
        assert_eq!(accepted_age(Some("max-age=1, no-cache")), Duration::ZERO);
        assert_eq!(accepted_age(Some("Max-Age=1")), SHARE_FOR);
        assert_eq!(accepted_age(Some("max-age=x")), Duration::ZERO);
    }

    #[test]
    fn the_boards_and_panes_are_shared_and_a_sessions_commands_are_not() {
        for path in [
            "/api/overview",
            "/api/attention",
            "/api/fleet",
            "/api/missions",
            "/api/objectives",
            "/api/objectives/pane",
            "/api/features",
            "/api/scorecard",
            "/api/approvals",
            "/api/context/digest",
            "/api/alerts",
            "/api/interventions",
            "/api/core-lines",
            "/api/nodes",
            "/api/cost",
            "/api/grading",
            "/api/verifications",
            "/api/capabilities",
            "/api/sessions/session_a/pane",
        ] {
            assert!(shared(path), "{path}");
        }
        for path in [
            "/api/sessions/session_a/commands",
            "/api/sessions/session_a/judgements",
            "/api/sessions/session_a",
            "/api/events",
            "/api/tasks/3",
            "/api/tasks/3/gate",
            "/api/sessions//pane",
            "/api/sessions/a/b/pane",
        ] {
            assert!(!shared(path), "{path}");
        }
        assert_eq!(key("/api/fleet", ""), "/api/fleet");
        assert_eq!(key("/api/fleet", "token=abc"), "/api/fleet");
        assert_eq!(
            key("/api/scorecard", "since=7d&token=abc&mission=4"),
            "/api/scorecard?since=7d&mission=4"
        );
    }

    fn computed(count: &AtomicUsize, body: &str) -> Answer {
        count.fetch_add(1, Ordering::SeqCst);
        Answer::new(200, body.to_string(), None)
    }

    #[test]
    fn a_shared_answer_serves_for_a_second_and_a_fresh_request_always_reads() {
        let answers = Answers::default();
        let count = AtomicUsize::new(0);
        let first = answers.get("k", SHARE_FOR, || computed(&count, "one"));
        let second = answers.get("k", SHARE_FOR, || computed(&count, "two"));
        assert_eq!((first.body.as_str(), second.body.as_str()), ("one", "one"));
        assert_eq!(count.load(Ordering::SeqCst), 1, "computed once");
        // A request that accepts no age reads again, and shares what it read.
        let fresh = answers.get("k", Duration::ZERO, || computed(&count, "three"));
        assert_eq!(fresh.body, "three");
        let after = answers.get("k", SHARE_FOR, || computed(&count, "four"));
        assert_eq!(after.body, "three");
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // Another key is another answer.
        assert_eq!(
            answers.get("j", SHARE_FOR, || computed(&count, "j")).body,
            "j"
        );
        // Past its age it is read again.
        std::thread::sleep(Duration::from_millis(30));
        let old = answers.get("k", Duration::from_millis(10), || computed(&count, "five"));
        assert_eq!(old.body, "five");
    }

    #[test]
    fn a_kept_answer_whose_stamp_holds_is_sent_again_uncomputed() {
        let answers = Answers::default();
        let count = AtomicUsize::new(0);
        let mark = std::sync::Mutex::new(AnswerStamp([1, 0, 0, 0, 0]));
        let reads = AtomicUsize::new(0);
        let stamp = || {
            reads.fetch_add(1, Ordering::SeqCst);
            Some(*mark.lock().expect("mark"))
        };
        let tick = Duration::from_millis(1);
        let valid = Duration::from_mins(1);
        let get = |body: &'static str, accepted| {
            answers
                .get_validated("v", accepted, valid, stamp, || computed(&count, body))
                .body
                .clone()
        };
        assert_eq!(get("one", tick), "one");
        assert_eq!(reads.load(Ordering::SeqCst), 1, "read before computing");
        // Past `accepted`, the same stamp: the kept answer, uncomputed.
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(get("two", tick), "one");
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // Revalidated now: inside `accepted` again, no stamp read at all.
        assert_eq!(get("two", SHARE_FOR), "one");
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        // A write moves the stamp: computed again.
        *mark.lock().expect("mark") = AnswerStamp([2, 0, 0, 0, 0]);
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(get("three", tick), "three");
        // `no-cache` always computes, and publishes with its own stamp.
        assert_eq!(get("four", Duration::ZERO), "four");
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(get("five", tick), "four");
        assert_eq!(count.load(Ordering::SeqCst), 3);
        // Past `valid_for`, the same stamp no longer vouches for it.
        let short = answers.get_validated("w", tick, tick, stamp, || computed(&count, "w1"));
        std::thread::sleep(Duration::from_millis(5));
        let again = answers.get_validated("w", tick, tick, stamp, || computed(&count, "w2"));
        assert_eq!((short.body.as_str(), again.body.as_str()), ("w1", "w2"));
        // An unreadable stamp keeps nothing past `accepted`.
        let none = || None;
        let _ = answers.get_validated("u", tick, valid, none, || computed(&count, "u1"));
        std::thread::sleep(Duration::from_millis(5));
        let unstamped = answers.get_validated("u", tick, valid, none, || computed(&count, "u2"));
        assert_eq!(unstamped.body, "u2");
    }

    #[test]
    fn the_stamp_is_read_before_the_computation_so_a_write_during_it_is_seen() {
        let answers = Answers::default();
        let count = AtomicUsize::new(0);
        let mark = std::sync::Mutex::new(AnswerStamp([1, 0, 0, 0, 0]));
        let stamp = || Some(*mark.lock().expect("mark"));
        let tick = Duration::from_millis(1);
        let valid = Duration::from_mins(1);
        let first = answers.get_validated("race", tick, valid, stamp, || {
            // A write lands while the board is computed.
            *mark.lock().expect("mark") = AnswerStamp([2, 0, 0, 0, 0]);
            computed(&count, "before")
        });
        assert_eq!(first.body, "before");
        std::thread::sleep(Duration::from_millis(5));
        let next = answers.get_validated("race", tick, valid, stamp, || computed(&count, "after"));
        assert_eq!(
            next.body, "after",
            "the write moved the stamp past the kept one"
        );
    }

    #[test]
    fn forgetting_a_key_drops_its_answer_and_whatever_is_computing() {
        let answers = Answers::default();
        let count = AtomicUsize::new(0);
        let stamp = || Some(AnswerStamp([1, 0, 0, 0, 0]));
        let valid = Duration::from_mins(1);
        let _ = answers.get_validated("/api/home", SHARE_FOR, valid, stamp, || {
            computed(&count, "old")
        });
        // A computation that began before the write lands after it: unkept.
        let late = answers.get_validated("/api/home", Duration::ZERO, valid, stamp, || {
            answers.forget("/api/home");
            computed(&count, "late")
        });
        assert_eq!(late.body, "late");
        let next = answers.get_validated("/api/home", SHARE_FOR, valid, stamp, || {
            computed(&count, "new")
        });
        assert_eq!(next.body, "new");
        answers.forget("absent");
    }

    #[test]
    fn database_boards_ignore_node_beats_and_node_boards_follow_them_coarsely() {
        let mark = ServeWatermark {
            control_seq: 9,
            session_events_max_id: 21,
            triage_max_ms: 2,
            feature_maps_max_ms: 3,
            attestations_max_ms: 4,
            runtime_probes_max_ms: 5,
            node_state_max_ms: 12_345,
        };
        let beat = ServeWatermark {
            node_state_max_ms: 14_999,
            ..mark
        };
        for path in [
            "/api/missions",
            "/api/features",
            "/api/objectives",
            "/api/attention",
        ] {
            assert_eq!(stamp(path, &mark, 0, 7), stamp(path, &beat, 0, 7), "{path}");
            assert_eq!(valid_for(path), Duration::from_mins(5), "{path}");
        }
        assert_eq!(
            stamp("/api/fleet", &mark, 0, 0),
            stamp("/api/fleet", &beat, 0, 0)
        );
        let later = ServeWatermark {
            node_state_max_ms: 15_000,
            ..mark
        };
        assert_ne!(
            stamp("/api/fleet", &mark, 0, 0),
            stamp("/api/fleet", &later, 0, 0)
        );
        assert_eq!(
            stamp("/api/home", &mark, 0, 0),
            stamp("/api/home", &later, 0, 0)
        );
        assert_eq!(
            stamp("/api/features", &mark, 0, 7),
            AnswerStamp([9, 3, 4, 7, 5])
        );
        assert_eq!(
            stamp("/api/cost", &mark, 29_999, 0),
            stamp("/api/cost", &mark, 0, 0)
        );
        assert_ne!(
            stamp("/api/cost", &mark, 30_000, 0),
            stamp("/api/cost", &mark, 0, 0)
        );
        // A new deploy (a control record) or a new signed baseline (the
        // attestations table) refreshes `/api/features`; a node beat does not.
        let deploy = ServeWatermark {
            control_seq: mark.control_seq + 1,
            ..mark
        };
        let baseline = ServeWatermark {
            attestations_max_ms: mark.attestations_max_ms + 1,
            ..mark
        };
        let probe = ServeWatermark {
            runtime_probes_max_ms: mark.runtime_probes_max_ms + 1,
            ..mark
        };
        assert_ne!(
            stamp("/api/features", &mark, 0, 7),
            stamp("/api/features", &deploy, 0, 7)
        );
        assert_ne!(
            stamp("/api/features", &mark, 0, 7),
            stamp("/api/features", &baseline, 0, 7)
        );
        assert_ne!(
            stamp("/api/features", &mark, 0, 7),
            stamp("/api/features", &probe, 0, 7)
        );
        assert_eq!(
            stamp("/api/features", &mark, 0, 7),
            stamp("/api/features", &beat, 0, 7)
        );
        assert_eq!(valid_for("/api/home"), Duration::from_secs(15));
        // The live panes are never revalidated: their terminals write no row.
        assert_eq!(valid_for("/api/sessions/s/pane"), Duration::ZERO);
        assert_eq!(valid_for("/api/objectives/pane"), Duration::ZERO);
        assert!(shared("/api/home"));
    }

    #[test]
    fn features_answer_cache_expires_when_signature_or_probe_deadline_passes() {
        let now = crate::serve::now_ms();
        let future_payload = serde_json::json!({
            "missions": [{
                "release_evidence": {
                    "baseline": {"ttl_state": "rollback_grace", "expires_at_ms": now - 10_000, "rollback_grace_until_ms": now + 60_000},
                    "runtime": {"state": "unknown", "source": "none"}
                },
                "features": [{
                    "release_evidence": {
                        "baseline": {"ttl_state": "fresh", "expires_at_ms": now + 90_000},
                        "runtime": {"state": "healthy", "expires_at_ms": now + 30_000}
                    }
                }]
            }]
        });
        assert_eq!(
            super::features_valid_until_ms(&future_payload),
            Some(now + 30_000),
            "picks earliest active deadline across baseline TTL, rollback grace, and runtime probe"
        );
        let expired_only_payload = serde_json::json!({
            "missions": [{
                "release_evidence": {
                    "baseline": {"ttl_state": "expired", "expires_at_ms": now - 1_000},
                    "runtime": {"state": "unknown", "source": "expired", "stale": true, "expires_at_ms": now - 500}
                },
                "features": []
            }]
        });
        assert_eq!(
            super::features_valid_until_ms(&expired_only_payload),
            None,
            "already-expired verdicts impose no immediate cache invalidation deadline"
        );

        let answers = Answers::default();
        let fixed_stamp = Some(AnswerStamp([1, 2, 3, 4, 5]));
        let runs = std::sync::atomic::AtomicUsize::new(0);
        // Seed a cached answer whose deadline has already passed: even with
        // unchanged stamp and max-age=1, the very next read MUST recompute.
        let first = answers.get_validated(
            "/api/features",
            Duration::from_secs(1),
            Duration::from_mins(5),
            || fixed_stamp,
            || {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                super::answer(
                    "/api/features",
                    Ok(serde_json::json!({
                        "missions": [{
                            "release_evidence": {
                                "baseline": {"ttl_state": "fresh", "expires_at_ms": now - 1},
                                "runtime": {"state": "healthy", "expires_at_ms": now - 1}
                            },
                            "features": []
                        }]
                    })),
                    "BAD:",
                )
            },
        );
        let second = answers.get_validated(
            "/api/features",
            Duration::from_secs(1),
            Duration::from_mins(5),
            || fixed_stamp,
            || {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                super::answer(
                    "/api/features",
                    Ok(serde_json::json!({
                        "missions": [{
                            "release_evidence": {
                                "baseline": {"ttl_state": "expired", "expires_at_ms": now - 1},
                                "runtime": {"state": "unknown", "source": "expired", "stale": true}
                            },
                            "features": []
                        }]
                    })),
                    "BAD:",
                )
            },
        );
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_ne!(first.etag, second.etag);
        // Once recomputed as expired (no active future deadline), the next
        // read within max-age=1 reuses the kept answer normally.
        let third = answers.get_validated(
            "/api/features",
            Duration::from_secs(1),
            Duration::from_mins(5),
            || fixed_stamp,
            || {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                unreachable!("expired answer should stay cached until next write");
            },
        );
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(third.etag, second.etag);
    }

    #[test]
    fn control_boards_ignore_session_events_and_live_boards_follow_them() {
        let mark = ServeWatermark {
            control_seq: 9,
            session_events_max_id: 21,
            triage_max_ms: 2,
            feature_maps_max_ms: 3,
            attestations_max_ms: 4,
            runtime_probes_max_ms: 5,
            node_state_max_ms: 12_345,
        };
        let session = ServeWatermark {
            session_events_max_id: 22,
            ..mark
        };
        let control = ServeWatermark {
            control_seq: 10,
            session_events_max_id: 22,
            ..mark
        };
        for path in [
            "/api/features",
            "/api/objectives",
            "/api/cost",
            "/api/scorecard",
            "/api/core-lines",
            "/api/nodes",
            "/api/missions",
            "/api/alerts",
            "/api/grading",
            "/api/interventions",
            "/api/verifications",
            "/api/capabilities",
            "/api/context/digest",
        ] {
            assert_eq!(
                stamp(path, &mark, 0, 7),
                stamp(path, &session, 0, 7),
                "{path} ignores session events"
            );
            assert_ne!(
                stamp(path, &mark, 0, 7),
                stamp(path, &control, 0, 7),
                "{path} follows the control stream"
            );
        }
        for path in [
            "/api/overview",
            "/api/approvals",
            "/api/attention",
            "/api/fleet",
            "/api/home",
        ] {
            assert_ne!(
                stamp(path, &mark, 0, 7),
                stamp(path, &session, 0, 7),
                "{path} follows session events"
            );
            assert_ne!(
                stamp(path, &mark, 0, 7),
                stamp(path, &control, 0, 7),
                "{path} follows the control stream"
            );
        }
        assert_eq!(
            stamp("/api/home", &mark, 0, 0),
            AnswerStamp([9, 21, 2, 3, 1])
        );
        assert_eq!(
            stamp("/api/fleet", &mark, 10_000, 0),
            AnswerStamp([9, 21, 2, 2, 0])
        );
        assert_eq!(
            stamp("/api/missions", &mark, 0, 0),
            AnswerStamp([9, 0, 0, 0, 0])
        );
    }

    #[test]
    fn concurrent_requests_for_one_board_wait_for_one_computation() {
        let answers = Answers::default();
        let count = AtomicUsize::new(0);
        let bodies: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        answers
                            .get("board", SHARE_FOR, || {
                                std::thread::sleep(Duration::from_millis(100));
                                computed(&count, "board")
                            })
                            .body
                            .clone()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("a request"))
                .collect()
        });
        assert!(bodies.iter().all(|body| body == "board"));
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "eight requests, one computation"
        );
    }

    #[test]
    fn expired_answers_are_swept_once_many_keys_are_kept() {
        let answers = Answers::default();
        let count = AtomicUsize::new(0);
        for index in 0..=SWEEP_PAST {
            answers.get(&format!("k{index}"), Duration::from_millis(1), || {
                computed(&count, "x")
            });
        }
        assert_eq!(answers.len(), SWEEP_PAST + 1);
        std::thread::sleep(SHARE_FOR + Duration::from_millis(50));
        answers.get("new", SHARE_FOR, || computed(&count, "y"));
        assert_eq!(answers.len(), 1, "only the new key is left");
    }

    /// The ADR-003 Fix 1 regression (PR #313 review): a shared read A is
    /// paused inside its (lock-free) computation; a `no-cache` read B
    /// computes and publishes generation 2; a shared read then takes B;
    /// when A finally lands its older generation must not republish stale
    /// A over B. The old code held the key mutex across A's compute and
    /// the no-cache publish's `try_lock` silently failed, so A won.
    #[test]
    fn a_late_older_generation_never_republishes_a_newer_answer() {
        use std::sync::{Arc, mpsc};

        let answers = Arc::new(Answers::default());
        let key = "gen-order";
        let (a_started_tx, a_started_rx) = mpsc::channel::<()>();
        let (resume_a_tx, resume_a_rx) = mpsc::channel::<()>();
        let leader = std::thread::spawn({
            let answers = Arc::clone(&answers);
            move || {
                answers.get(key, SHARE_FOR, || {
                    a_started_tx.send(()).expect("A signals it is computing");
                    resume_a_rx.recv().expect("the test resumes A");
                    Answer::new(200, "A".to_string(), None)
                })
            }
        });
        a_started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the paused shared computation started");

        // The no-cache request computes fresh B and publishes it.
        let b = answers.get(key, Duration::ZERO, || {
            Answer::new(200, "B".to_string(), None)
        });
        assert_eq!(b.body, "B");
        // A shared request arriving after B's publication takes B, never
        // joins A's still-open flight (the young kept answer wins first).
        let shared_b = answers.get(key, SHARE_FOR, || {
            panic!("B is kept and young; no recomputation")
        });
        assert_eq!(shared_b.body, "B");

        resume_a_tx.send(()).expect("resume the late A computation");
        let a = leader.join().expect("the A leader thread");
        assert_eq!(
            a.body, "A",
            "the leader itself still receives its own answer"
        );

        // A's late publication is rejected by monotonic generation order.
        let after = answers.get(key, SHARE_FOR, || {
            panic!("B remains the published answer after A lands")
        });
        assert_eq!(after.body, "B");
    }

    /// A leader that panics releases its flight and wakes its waiters; a
    /// waiting request retries with its own computation and the recovered
    /// answer is published and shared.
    #[test]
    fn a_panicking_leader_wakes_waiters_which_recompute() {
        use std::sync::{Arc, mpsc};

        let answers = Arc::new(Answers::default());
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (resume_tx, resume_rx) = mpsc::channel::<()>();
        let leader = std::thread::spawn({
            let answers = Arc::clone(&answers);
            move || {
                answers.get("panic-key", SHARE_FOR, || {
                    started_tx.send(()).expect("leader started");
                    resume_rx.recv().expect("test resumes the panic");
                    panic!("boom in whole-response compute");
                })
            }
        });
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the panicking leader started");

        let (done_tx, done_rx) = mpsc::channel::<String>();
        let waiter = std::thread::spawn({
            let answers = Arc::clone(&answers);
            move || {
                let answer = answers.get("panic-key", SHARE_FOR, || {
                    Answer::new(200, "recovered".to_string(), None)
                });
                let _ = done_tx.send(answer.body.clone());
            }
        });
        // Let the waiter reach the flight (or the post-panic re-decision).
        std::thread::sleep(Duration::from_millis(50));
        resume_tx.send(()).expect("release the panicking leader");
        assert!(leader.join().is_err(), "the leader's panic propagates");
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the waiter recovered"),
            "recovered"
        );
        waiter.join().expect("the waiter thread joined");
        let again = answers.get("panic-key", SHARE_FOR, || {
            panic!("the recovered answer is kept and shared")
        });
        assert_eq!(again.body, "recovered");
    }

    /// R2-2 P1 scenario (a): Shared A leads generation 1 and is paused inside
    /// its lock-free compute. A no-cache B publishes generation 2 and then
    /// ages past the 1 s acceptance window. Waiter C arrives after that,
    /// finds B too old to take and joins A's still-open flight; when A lands
    /// its stale generation is rejected, C's post-wait recheck finds B past
    /// the rescue window and re-leads a fresh D load. C must receive D —
    /// never the superseded A.
    #[test]
    fn a_waiter_joining_a_superseded_flight_recomputes_instead_of_taking_a() {
        use std::sync::{Arc, mpsc};

        let answers = Arc::new(Answers::default());
        let key = "superseded-wait";
        let d_count = Arc::new(AtomicUsize::new(0));

        // A: the shared leader, paused until the test releases it.
        let (a_started_tx, a_started_rx) = mpsc::channel::<()>();
        let (resume_a_tx, resume_a_rx) = mpsc::channel::<()>();
        let leader_a = std::thread::spawn({
            let answers = Arc::clone(&answers);
            move || {
                answers.get(key, SHARE_FOR, || {
                    a_started_tx.send(()).expect("A signals it is computing");
                    resume_a_rx.recv().expect("the test resumes A");
                    Answer::new(200, "A".to_string(), None)
                })
            }
        });
        a_started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the paused shared computation started");

        // B: a no-cache read that publishes the newer generation immediately.
        let b = answers.get(key, Duration::ZERO, || {
            Answer::new(200, "B".to_string(), None)
        });
        assert_eq!(b.body, "B");

        // Age B past the shared acceptance window (Kept.at is when B's reads
        // began, i.e. just before its instant compute).
        std::thread::sleep(SHARE_FOR + Duration::from_millis(150));

        // C arrives now: B is too old to take, A's flight is still open, so
        // C joins A's flight. Its own D compute stays unused until the
        // post-wait recheck decides A is superseded and B is no young rescue.
        let (c_done_tx, c_done_rx) = mpsc::channel::<String>();
        let waiter_c = std::thread::spawn({
            let answers = Arc::clone(&answers);
            let d_count = Arc::clone(&d_count);
            move || {
                let answer = answers.get(key, SHARE_FOR, || {
                    d_count.fetch_add(1, Ordering::SeqCst);
                    Answer::new(200, "D".to_string(), None)
                });
                let _ = c_done_tx.send(answer.body.clone());
            }
        });
        // Let C reach flight.wait() (the assertions below also hold if C is
        // delayed and decides after A's flight ends).
        std::thread::sleep(Duration::from_millis(200));

        resume_a_tx
            .send(())
            .expect("release the late A computation");
        let a = leader_a.join().expect("the A leader thread");
        assert_eq!(a.body, "A", "the leader itself still receives its answer");

        let c_body = c_done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("C finished with a fresh load");
        assert_eq!(
            c_body, "D",
            "C must re-lead and get D, never the superseded A"
        );
        waiter_c.join().expect("the C waiter thread joined");
        assert_eq!(
            d_count.load(Ordering::SeqCst),
            1,
            "C's fresh D compute ran exactly once"
        );

        // D is now the young kept answer for the key.
        let kept = answers.get(key, SHARE_FOR, || {
            panic!("D is kept and young after C's fresh load")
        });
        assert_eq!(kept.body, "D");
    }

    /// R2-2 P1 rescue branch: C joins A's flight while A is paused; a
    /// no-cache B then publishes and is still young when A lands. A's stale
    /// generation is rejected, and C's post-wait recheck takes the young
    /// kept B instead of A — without running C's own compute.
    #[test]
    fn a_waiter_woken_with_a_superseded_flight_takes_a_younger_kept_answer() {
        use std::sync::{Arc, mpsc};

        let answers = Arc::new(Answers::default());
        let key = "young-rescue";
        let c_count = Arc::new(AtomicUsize::new(0));

        let (a_started_tx, a_started_rx) = mpsc::channel::<()>();
        let (resume_a_tx, resume_a_rx) = mpsc::channel::<()>();
        let leader_a = std::thread::spawn({
            let answers = Arc::clone(&answers);
            move || {
                answers.get(key, SHARE_FOR, || {
                    a_started_tx.send(()).expect("A signals it is computing");
                    resume_a_rx.recv().expect("the test resumes A");
                    Answer::new(200, "A".to_string(), None)
                })
            }
        });
        a_started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the paused shared computation started");

        // C joins A's flight before the newer B exists.
        let (c_done_tx, c_done_rx) = mpsc::channel::<String>();
        let waiter_c = std::thread::spawn({
            let answers = Arc::clone(&answers);
            let c_count = Arc::clone(&c_count);
            move || {
                let answer = answers.get(key, SHARE_FOR, || {
                    c_count.fetch_add(1, Ordering::SeqCst);
                    Answer::new(200, "D".to_string(), None)
                });
                let _ = c_done_tx.send(answer.body.clone());
            }
        });
        std::thread::sleep(Duration::from_millis(150));

        // B publishes while still young.
        let b = answers.get(key, Duration::ZERO, || {
            Answer::new(200, "B".to_string(), None)
        });
        assert_eq!(b.body, "B");

        resume_a_tx
            .send(())
            .expect("release the late A computation");
        let a = leader_a.join().expect("the A leader thread");
        assert_eq!(a.body, "A");

        let c_body = c_done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("C finished");
        assert_eq!(c_body, "B", "C takes the young newer kept answer");
        waiter_c.join().expect("the C waiter thread joined");
        assert_eq!(
            c_count.load(Ordering::SeqCst),
            0,
            "C's own compute must not run when the young rescue applies"
        );
    }

    /// R2-2 P2: a `no-cache` lead has `flight: None`, so the sweep's old
    /// retain predicate (`young || flight.is_some()`) could drop its slot
    /// while the compute is still running; the landing would then publish into
    /// a slot no longer reachable by key. `active_loads` keeps the slot until
    /// the landing's finish decrements it and publishes.
    #[test]
    fn sweep_keeps_a_slot_with_an_active_no_cache_load_until_it_publishes() {
        use std::sync::{Arc, mpsc};

        let answers = Arc::new(Answers::default());
        let count = AtomicUsize::new(0);
        let nc_key = "nc-active";

        let (nc_started_tx, nc_started_rx) = mpsc::channel::<()>();
        let (resume_nc_tx, resume_nc_rx) = mpsc::channel::<()>();
        let nc_thread = std::thread::spawn({
            let answers = Arc::clone(&answers);
            move || {
                answers.get(nc_key, Duration::ZERO, || {
                    nc_started_tx.send(()).expect("no-cache load started");
                    resume_nc_rx
                        .recv()
                        .expect("the test resumes the no-cache load");
                    Answer::new(200, "nc-done".to_string(), None)
                })
            }
        });
        nc_started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the blocked no-cache load started");
        assert_eq!(answers.active_loads(nc_key), 1);

        // SWEEP_PAST expired old keys, each with a 1 ms acceptance and an
        // instant answer; then age them past SHARE_FOR so the sweep drops them.
        for index in 0..SWEEP_PAST {
            answers.get(&format!("old{index}"), Duration::from_millis(1), || {
                computed(&count, "old")
            });
        }
        std::thread::sleep(SHARE_FOR + Duration::from_millis(150));

        // The new trigger key makes `slot()` run the sweep (the map is past
        // SWEEP_PAST and the trigger is absent). The 64 old slots are expired
        // with no loads; the blocked no-cache slot must survive on
        // active_loads even though it has no flight and no kept answer yet.
        answers.get("trigger", SHARE_FOR, || computed(&count, "trigger"));
        assert_eq!(
            answers.len(),
            2,
            "the active no-cache slot and the trigger remain; the 64 old slots swept"
        );
        assert_eq!(answers.active_loads(nc_key), 1);

        resume_nc_tx.send(()).expect("release the no-cache load");
        let nc = nc_thread.join().expect("the no-cache thread");
        assert_eq!(nc.body, "nc-done");
        assert_eq!(
            answers.active_loads(nc_key),
            0,
            "the landing's finish decremented active_loads exactly once"
        );

        // The retained slot's publication is reachable by key. Because the
        // blocked load's `Kept.at` is when its reads began (before the aging
        // sleep), ask with a window wide enough to cover the test's clock;
        // the panic compute proves the kept answer is taken, not recomputed.
        let kept = answers.get(nc_key, Duration::from_secs(30), || {
            panic!("the no-cache answer published into the retained slot is kept")
        });
        assert_eq!(kept.body, "nc-done");
    }

    /// R2-2 exact race regression for the Round 3 pin fix (Mac24 Codex
    /// High CR R2-Part1 `R2-2`). The deterministic sequence reproduces the
    /// reviewed interleaving with no timing threads:
    ///
    /// 1. 64 expired filler keys put the map past `SWEEP_PAST`;
    /// 2. shared leader A publishes generation 1 for K and is then aged past
    ///    `SHARE_FOR` (its `AnswerLanding::finish` has cleared `flight` and
    ///    decremented `active_loads` to zero);
    /// 3. waiter W holds its `SlotPin` for K — the first local `get` binds,
    ///    kept across `flight.wait()` and the post-wake recheck — here the
    ///    live guard itself stands in for W's whole call;
    /// 4. a sweep triggered by a fresh absent key must retain K solely on the
    ///    pin, although K is otherwise exactly sweep-eligible (old kept A,
    ///    no flight, zero loads);
    /// 5. the `no-cache` B read on K must publish into the SAME entry the
    ///    pinned waiter rechecks, so that recheck observes generation 2 >
    ///    A's flight generation 1 and can never hand back stale A;
    /// 6. after W drops its pin `pin_count` returns to zero and a later
    ///    sweep evicts K cleanly (zero leak).
    ///
    /// Removing the `slot.pins.load(...) > 0` arm from `pin_slot`'s retain
    /// makes this test fail at the first `pin_count == 1` assertion (K is
    /// swept while the guard is alive).
    #[test]
    fn r2_2_pinned_entry_survives_sweep_and_keeps_one_slot_identity() {
        use std::sync::Arc;

        let answers = Answers::default();
        let count = AtomicUsize::new(0);
        let key = "r2-2-pin-race";

        // 1. Sixty-four filler keys with instant 1 ms answers, then A's key.
        for index in 0..SWEEP_PAST {
            answers.get(&format!("fill{index}"), Duration::from_millis(1), || {
                computed(&count, "fill")
            });
        }
        // 2. Shared leader A publishes generation 1 for K immediately.
        let a = answers.get(key, SHARE_FOR, || Answer::new(200, "A".to_string(), None));
        assert_eq!(a.body, "A");
        assert_eq!(answers.lead_count(key), 1);

        // Age every kept answer past the shared window — the state the race
        // scenario reaches when A lands only after > SHARE_FOR.
        std::thread::sleep(SHARE_FOR + Duration::from_millis(150));

        // 3. W's pin: the guard `get` binds before its decision loop and
        // keeps it until the call returns (across `flight.wait`/recheck).
        let waiter_pin = answers.pin_slot(key);
        assert_eq!(answers.pin_count(key), 1);
        // A's landing has already cleared the flight and the load count.
        assert_eq!(answers.active_loads(key), 0);

        // 4. A fresh absent key past SWEEP_PAST triggers the sweep. The 64
        // fillers are expired with no loads; K is expired/idle too but is
        // pinned, so the pin predicate must retain it.
        answers.get("sweep-trigger", SHARE_FOR, || computed(&count, "trigger"));
        assert_eq!(
            answers.pin_count(key),
            1,
            "the pinned K entry survives the sweep (the map still sees its pin)"
        );
        assert_eq!(
            answers.len(),
            2,
            "K and the trigger remain; the 64 expired fillers are swept"
        );

        // The map now returns the exact same entry the waiter pinned.
        let re_pin = answers.pin_slot(key);
        assert!(
            Arc::ptr_eq(&waiter_pin.slot, &re_pin.slot),
            "pin_slot returns the same Arc<SlotEntry> for the pinned key"
        );
        assert_eq!(answers.pin_count(key), 2);
        drop(re_pin);
        assert_eq!(answers.pin_count(key), 1);

        // 5. The no-cache B read publishes into K's canonical (pinned) entry.
        let b = answers.get(key, Duration::ZERO, || {
            Answer::new(200, "B".to_string(), None)
        });
        assert_eq!(b.body, "B");

        // W's post-wake recheck against its OWN pinned slot: A's flight
        // carried generation 1; B is generation 2 in the same state. The
        // pre-fix disconnected old slot would still read published == 1 and
        // hand W stale A (`published <= flight_gen`).
        let flight_gen = 1u64;
        let (published, kept_body) = {
            let state = waiter_pin
                .slot
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (
                state.published,
                state.kept.as_ref().map(|kept| kept.answer.body.clone()),
            )
        };
        assert!(
            published > flight_gen,
            "the pinned waiter's recheck sees the newer B generation ({published} > {flight_gen})"
        );
        assert_eq!(kept_body.as_deref(), Some("B"));

        // 6. W exits: its pin drops and the counter is back to zero.
        drop(waiter_pin);
        assert_eq!(
            answers.pin_count(key),
            0,
            "SlotPin::drop decremented the pin exactly once"
        );

        // A later sweep with freshly aged keys evicts the now-unpinned,
        // expired K cleanly (zero leak).
        for index in 0..SWEEP_PAST {
            answers.get(&format!("again{index}"), Duration::from_millis(1), || {
                computed(&count, "again")
            });
        }
        std::thread::sleep(SHARE_FOR + Duration::from_millis(150));
        answers.get("sweep-final", SHARE_FOR, || computed(&count, "final"));
        assert_eq!(
            answers.len(),
            1,
            "only the final trigger survives the sweep"
        );
        assert_eq!(
            answers.pin_count(key),
            0,
            "K was evicted cleanly after its pin was released"
        );
    }

    /// R2-2 pin cleanup teeth: if `compute()` panics while `get` holds the
    /// key's `SlotPin`, the lead arm's `AnswerLanding` drops first (releasing
    /// `active_loads` and failing/clearing the flight) and the pin's `Drop`
    /// then returns the pin count to zero during the unwind. Neither counter
    /// may leak, and the slot stays usable for a recovered read.
    #[test]
    fn r2_2_pin_and_active_loads_are_released_when_compute_panics() {
        let answers = Answers::default();
        let key = "r2-2-panic-unwind";

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            answers.get(key, SHARE_FOR, || {
                panic!("compute boom while the slot pin is held");
            });
        }));
        assert!(
            panicked.is_err(),
            "the compute panic propagates through get"
        );

        assert_eq!(
            answers.pin_count(key),
            0,
            "the SlotPin was dropped during the panic unwind"
        );
        assert_eq!(
            answers.active_loads(key),
            0,
            "AnswerLanding::drop ran finish(None) and decremented active_loads"
        );
        assert_eq!(
            answers.lead_count(key),
            1,
            "the lead decision was taken once"
        );

        // The entry remains reachable and its flight was cleared, so a later
        // shared read leads a fresh successful load and shares its answer.
        let recovered = answers.get(key, SHARE_FOR, || {
            Answer::new(200, "recovered".to_string(), None)
        });
        assert_eq!(recovered.body, "recovered");
        assert_eq!(answers.pin_count(key), 0);
        assert_eq!(answers.active_loads(key), 0);
    }

    /// Many same-key shared requests released together coalesce onto one
    /// lock-free computation even when the compute is slow; every waiter
    /// receives the same answer.
    #[test]
    fn same_query_concurrent_shared_reads_coalesce_off_the_lock() {
        use std::sync::{Arc, Barrier};

        let answers = Arc::new(Answers::default());
        let count = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let answers = Arc::clone(&answers);
            let count = Arc::clone(&count);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                answers
                    .get("same-query", SHARE_FOR, || {
                        count.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(80));
                        Answer::new(200, "same".to_string(), None)
                    })
                    .body
                    .clone()
            }));
        }
        let bodies: Vec<String> = handles
            .into_iter()
            .map(|h| h.join().expect("a same-query reader"))
            .collect();
        assert!(bodies.iter().all(|body| body == "same"));
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "one computation for eight same-query reads"
        );
        let kept = answers.get("same-query", SHARE_FOR, || {
            panic!("the coalesced answer is kept")
        });
        assert_eq!(kept.body, "same");
    }

    #[test]
    fn an_excerpt_is_the_first_lines_cut_at_a_character_boundary() {
        assert_eq!(excerpt("a\nb\nc\nd", 2, 100), "a\nb");
        assert_eq!(excerpt("a\nb", 6, 100), "a\nb");
        assert_eq!(excerpt("abcdef", 6, 4), "abcd");
        assert_eq!(excerpt("", 6, 4), "");
        // "é" is two bytes: a cut never splits it.
        assert_eq!(excerpt("aé", 6, 2), "a");
        assert_eq!(excerpt("ééé", 6, 5), "éé");
        let long = "x".repeat(1000);
        assert_eq!(excerpt(&long, 6, 480).len(), 480);
    }

    #[test]
    fn trimmed_texts_keep_their_first_lines_and_their_length() {
        let mut task = json!({"id": 1, "brief": "Title\nline 2\nline 3", "report": "r".repeat(600),
                              "review_note": null});
        trim_texts(
            &mut task,
            &["brief", "report", "review_note", "absent"],
            2,
            480,
            true,
        );
        assert_eq!(task["brief"], "Title\nline 2");
        assert_eq!(task["brief_bytes"], 19);
        assert_eq!(task["report"].as_str().map(str::len), Some(480));
        assert_eq!(task["report_bytes"], 600);
        assert_eq!(task["review_note"], json!(null));
        assert_eq!(task["review_note_bytes"], 0);
        assert!(task.get("absent").is_none(), "an absent field stays absent");
        assert_eq!(task["absent_bytes"], 0);
        let mut folded = json!({"report": "done"});
        trim_texts(&mut folded, &["report"], 2, 480, false);
        assert_eq!(folded, json!({"report": null, "report_bytes": 4}));
    }

    #[test]
    fn the_board_sends_first_lines_and_no_report_of_a_closed_mission_or_cancelled_task() {
        let report = "line\n".repeat(50);
        let mut board = json!({"missions": [
            {"id": 2, "state": "active", "halted": null, "tasks": [
                {"id": 5, "state": "reported", "brief": "B", "report": report, "review_note": "n"},
                {"id": 6, "state": "cancelled", "brief": "B", "report": "r", "review_note": null}]},
            {"id": 1, "state": "done", "halted": null, "tasks": [
                {"id": 3, "state": "landed", "brief": "B", "report": "r", "review_note": null}]},
            {"id": 0, "state": "done", "halted": "why", "tasks": [
                {"id": 4, "state": "landed", "brief": "B", "report": "r", "review_note": null}]}],
            "residents": []});
        slim_board(&mut board);
        let task = |mission: usize, task: usize| board["missions"][mission]["tasks"][task].clone();
        assert_eq!(
            task(0, 0)["report"],
            "line\n".repeat(6).trim_end_matches('\n')
        );
        assert_eq!(task(0, 0)["report_bytes"], 250);
        assert_eq!(task(0, 0)["review_note"], "n");
        assert_eq!(
            task(0, 1)["report"],
            json!(null),
            "a cancelled task is folded"
        );
        assert_eq!(task(0, 1)["report_bytes"], 1);
        assert_eq!(
            task(1, 0)["report"],
            json!(null),
            "a closed mission is folded"
        );
        assert_eq!(task(1, 0)["brief"], "B", "its titles stay");
        assert_eq!(task(2, 0)["report"], "r", "a halted mission is open");
    }

    #[test]
    fn the_rsi_page_gets_its_prompts_cut_and_its_tasks_texts_as_lengths() {
        let prompt = "p".repeat(5000);
        let long = "r".repeat(1000);
        let mut missions = vec![json!({
            "objectives": [{"id": 1, "prompt": prompt,
                            "retired": {"objective": 1, "reason": long}}],
            "retired": [{"objective": 1, "reason": long}],
            "tasks": [{"id": 9, "brief": "b\n".repeat(20), "review_note": "ok",
                       "gates": [{"verdict": "rejected", "reason": long},
                                 {"verdict": "accepted", "reason": "ok"}]}]})];
        slim_rsi(&mut missions);
        let mission = &missions[0];
        let len = |value: &serde_json::Value| value.as_str().map(str::len);
        assert_eq!(len(&mission["objectives"][0]["prompt"]), Some(240));
        assert_eq!(
            len(&mission["objectives"][0]["retired"]["reason"]),
            Some(300)
        );
        assert_eq!(len(&mission["retired"][0]["reason"]), Some(300));
        assert_eq!(len(&mission["tasks"][0]["gates"][0]["reason"]), Some(300));
        assert_eq!(mission["tasks"][0]["gates"][1]["reason"], "ok");
        assert_eq!(missions[0]["objectives"][0]["prompt_bytes"], 5000);
        assert_eq!(missions[0]["tasks"][0]["brief"], json!(null));
        assert_eq!(missions[0]["tasks"][0]["brief_bytes"], 40);
        assert_eq!(missions[0]["tasks"][0]["review_note"], json!(null));
        assert_eq!(missions[0]["tasks"][0]["review_note_bytes"], 2);
    }

    #[test]
    fn built_assets_are_cached_for_good_and_the_page_is_asked_again() {
        assert_eq!(
            file_cache_control("assets/index-cf885A5y.js"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(file_cache_control("index.html"), "no-cache");
    }

    #[test]
    fn respond_negotiates_gzip_when_accepted_and_preserves_304() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let items = vec!["\"ok\""; 300].join(",");
        let large_body = format!(r#"{{"missions":[{items}]}}"#);
        let ans = answer(
            "/api/missions",
            Ok(serde_json::from_str(&large_body).expect("json")),
            "",
        );
        let etag = ans.etag.clone().expect("etag");

        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind test server");
        let port = server.server_addr().to_ip().expect("ip").port();
        let ans_clone = ans.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let req = server.recv().expect("recv");
                let inm = super::super::header(&req, "If-None-Match").map(str::to_string);
                super::respond(req, &ans_clone, inm.as_deref()).expect("respond");
            }
        });

        let send_raw = |raw_req: &str| -> Vec<u8> {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
            stream.write_all(raw_req.as_bytes()).expect("write");
            stream
                .shutdown(std::net::Shutdown::Write)
                .expect("shutdown");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).expect("read");
            buf
        };

        // 1. Accepts gzip -> Content-Encoding: gzip + Vary: Accept-Encoding + compressed body
        let raw_gz = send_raw(
            "GET /api/missions HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nAccept-Encoding: gzip\r\n\r\n",
        );
        let split = raw_gz
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("http headers");
        let hdrs = String::from_utf8_lossy(&raw_gz[..split]).to_ascii_lowercase();
        let gz_body = &raw_gz[split + 4..];
        assert!(hdrs.starts_with("http/1.1 200"));
        assert!(hdrs.contains("content-encoding: gzip"));
        assert!(hdrs.contains("vary: accept-encoding"));
        assert!(gz_body.len() < ans.body.len());

        // 2. No Accept-Encoding -> uncompressed plain JSON + Vary: Accept-Encoding
        let raw_plain =
            send_raw("GET /api/missions HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        let split2 = raw_plain
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("http headers");
        let hdrs2 = String::from_utf8_lossy(&raw_plain[..split2]).to_ascii_lowercase();
        let plain_body = &raw_plain[split2 + 4..];
        assert!(hdrs2.starts_with("http/1.1 200"));
        assert!(!hdrs2.contains("content-encoding: gzip"));
        assert!(hdrs2.contains("vary: accept-encoding"));
        assert_eq!(plain_body, ans.body.as_bytes());

        // 3. Matching If-None-Match -> 304 Not Modified + Vary: Accept-Encoding
        let raw_304 = send_raw(&format!(
            "GET /api/missions HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nAccept-Encoding: gzip\r\nIf-None-Match: {etag}\r\n\r\n"
        ));
        let split3 = raw_304
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("http headers");
        let hdrs3 = String::from_utf8_lossy(&raw_304[..split3]).to_ascii_lowercase();
        assert!(hdrs3.starts_with("http/1.1 304"));
        assert!(hdrs3.contains("vary: accept-encoding"));
        assert_eq!(&raw_304[split3 + 4..], b"");

        handle.join().expect("server thread");
    }

    #[test]
    fn an_answers_gzip_is_made_once_and_kept_with_it() {
        let large = Answer::new(200, "hello-spawn-gzip-".repeat(60), None);
        let first = large.gzip().expect("compressed").as_ptr();
        assert_eq!(large.gzip().expect("kept").as_ptr(), first);
        // A copy carries the kept bytes and still equals an uncompressed twin.
        assert_eq!(large.clone().gzip().expect("kept").as_ptr(), first);
        assert_eq!(
            large,
            Answer::new(200, "hello-spawn-gzip-".repeat(60), None)
        );
        assert!(Answer::new(200, "short".to_string(), None).gzip().is_none());
    }

    #[test]
    fn summary_board_strips_closed_mission_details_and_keeps_light_open_summaries() {
        let mut board = json!({
            "missions": [
                {
                    "id": 10,
                    "state": "active",
                    "halted": null,
                    "tasks": [
                        {
                            "id": 101,
                            "state": "delivered",
                            "brief": "full brief text",
                            "report": "full report text",
                            "review_note": "note",
                            "activity": {"idle_ms": 120},
                            "last_gate": {
                                "verdict": "accepted",
                                "reason": "ok",
                                "metric": 1.0,
                                "candidate": "abc",
                                "at_ms": 500,
                                "stdout": "very bulky logs"
                            },
                            "stages": [
                                {"stage": "gate", "verdict": "pass", "at_ms": 500, "took_ms": 42, "details": "huge"}
                            ]
                        }
                    ]
                },
                {
                    "id": 9,
                    "state": "done",
                    "halted": null,
                    "tasks": [
                        {
                            "id": 99,
                            "state": "landed",
                            "brief": "closed brief",
                            "report": "closed report",
                            "review_note": "closed note",
                            "activity": {"idle_ms": 999},
                            "last_gate": {"verdict": "accepted", "reason": "ok", "at_ms": 100},
                            "stages": [
                                {"stage": "gated", "verdict": "accepted", "at_ms": 95, "took_ms": 8, "details": "bulky log"},
                                {"stage": "landed", "verdict": "pass", "at_ms": 100, "took_ms": 10, "diff": "huge diff"}
                            ]
                        }
                    ]
                }
            ]
        });

        board["residents"] = json!([{"name": "r", "state": "approved", "charter": "long"}]);
        board["missions"][0]["retired"] = json!([{"objective": 3, "by": "o", "reason": "why"}]);
        summary_board(&mut board);
        assert_eq!(
            board["residents"],
            json!([{"name": "r", "state": "approved"}])
        );
        assert_eq!(
            board["missions"][0]["retired"],
            json!([{"objective": 3, "by": "o"}])
        );
        let open_task = &board["missions"][0]["tasks"][0];
        assert_eq!(open_task["brief"], json!(null));
        assert_eq!(open_task["brief_bytes"], 15);
        assert_eq!(open_task["report"], json!(null));
        assert_eq!(open_task["report_bytes"], 16);
        assert_eq!(open_task["review_note"], json!(null));
        assert_eq!(open_task["review_note_bytes"], 4);
        assert_eq!(open_task["activity"], json!({"idle_ms": 120}));
        assert_eq!(
            open_task["last_gate"],
            json!({"verdict": "accepted", "reason": "ok", "metric": 1.0, "candidate": "abc", "at_ms": 500})
        );
        assert_eq!(
            open_task["stages"],
            json!([{"stage": "gate", "verdict": "pass", "at_ms": 500, "took_ms": 42}])
        );

        let closed_task = &board["missions"][1]["tasks"][0];
        assert_eq!(closed_task["brief"], json!(null));
        assert_eq!(closed_task["brief_bytes"], 12);
        assert_eq!(closed_task["report"], json!(null));
        assert_eq!(closed_task["last_gate"], json!(null));
        assert_eq!(closed_task["activity"], json!(null));
        assert_eq!(
            closed_task["stages"],
            json!([
                {"stage": "gated", "verdict": "accepted", "at_ms": 95, "took_ms": 8},
                {"stage": "landed", "verdict": "pass", "at_ms": 100, "took_ms": 10}
            ])
        );
    }

    fn assert_value_has_no_credential(path: &str, value: &serde_json::Value) {
        const FORBIDDEN_KEYS: &[&str] = &[
            "token",
            "secret",
            "password",
            "api_key",
            "apikey",
            "authorization",
            "bearer",
            "dsn",
            "passfile",
            "device_token_hash",
            "token_hash",
        ];
        match value {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    let lower = k.to_ascii_lowercase();
                    assert!(
                        !FORBIDDEN_KEYS.contains(&lower.as_str()),
                        "{path} must not expose credential key {k:?}"
                    );
                    assert_value_has_no_credential(&format!("{path}.{k}"), v);
                }
            }
            serde_json::Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    assert_value_has_no_credential(&format!("{path}[{idx}]"), item);
                }
            }
            serde_json::Value::String(text) => {
                let redacted = spawn_core::redact::redact(text);
                assert_eq!(
                    redacted, *text,
                    "{path} string matched secret redactor: {redacted}"
                );
                assert!(
                    !text.contains("Bearer ") && !text.contains("postgres://"),
                    "{path} string carries credential-shaped prefix"
                );
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
        }
    }

    fn deterministic_board_answers()
    -> [(&'static str, serde_json::Value, &'static [&'static str]); 6] {
        let home = serde_json::to_value(super::super::home::build(
            &super::super::home::test_fixtures::rich_inputs(),
        ))
        .expect("serialize Home board");
        let hw_store = super::super::hardware::HardwareTelemetryStore::from_path(None);
        let hardware =
            super::super::hardware::build_hardware_payload("", 1_700_000_000_000, &hw_store, None)
                .expect("build Hardware board");

        let mut missions = json!({
            "generated_at_ms": 1_700_000_000_000_i64,
            "missions": [],
            "residents": []
        });
        slim_board(&mut missions);

        let mut rsi_missions = vec![];
        slim_rsi(&mut rsi_missions);
        let objectives = json!({
            "generated_at_ms": 1_700_000_000_000_i64,
            "halt_after": 3,
            "missions": rsi_missions
        });

        let features = json!({
            "generated_at_ms": 1_700_000_000_000_i64,
            "deploy": null,
            "live_anchor": null,
            "server_build_head": null,
            "missions": []
        });

        let alerts = json!({
            "window": "24h",
            "active": [],
            "recent": []
        });

        [
            (
                "/api/home",
                home,
                &[
                    "generated_at_ms",
                    "freshness",
                    "system_status",
                    "cluster",
                    "supervisor",
                    "always_on",
                    "agents",
                    "missions",
                    "action_required",
                    "upgrade",
                ],
            ),
            (
                "/api/missions",
                missions,
                &["generated_at_ms", "missions", "residents"],
            ),
            (
                "/api/features",
                features,
                &[
                    "generated_at_ms",
                    "deploy",
                    "live_anchor",
                    "server_build_head",
                    "missions",
                ],
            ),
            (
                "/api/objectives",
                objectives,
                &["generated_at_ms", "halt_after", "missions"],
            ),
            ("/api/alerts", alerts, &["window", "active", "recent"]),
            (
                "/api/hardware",
                hardware,
                &[
                    "generated_at_ms",
                    "window",
                    "since_ms",
                    "until_ms",
                    "step_ms",
                    "selected_node",
                    "tokens_scope",
                    "summary",
                    "nodes",
                    "series",
                ],
            ),
        ]
    }

    #[test]
    fn the_six_board_endpoints_answer_their_documented_top_level_keys() {
        for (path, payload, required_keys) in deterministic_board_answers() {
            if path == "/api/hardware" {
                assert!(
                    super::super::hardware::parse_hardware_query("").is_ok(),
                    "/api/hardware must accept an empty query"
                );
            } else {
                assert!(
                    super::super::ROUTES.contains(&("GET", path)),
                    "{path} must be a canonical GET row in ROUTES"
                );
                assert!(
                    super::super::reader(path, "", super::super::Freshness::Now).is_some(),
                    "{path} must be dispatched by serve::reader"
                );
            }
            let obj = payload
                .as_object()
                .unwrap_or_else(|| panic!("{path} answer must be a JSON object"));
            for key in required_keys {
                assert!(
                    obj.contains_key(*key),
                    "{path} answer missing documented top-level key {key:?}"
                );
            }
        }
    }

    #[test]
    fn a_board_clock_is_stamped_only_where_the_etag_excludes_it() {
        for (path, mut payload, _) in deterministic_board_answers() {
            let obj = payload.as_object().expect("board object");
            let stamps_clock = obj.contains_key("generated_at_ms");
            let excluded = super::clocks(path).contains(&"generated_at_ms");
            assert_eq!(
                stamps_clock, excluded,
                "{path}: generated_at_ms presence ({stamps_clock}) must match CLOCKS exclusion ({excluded})"
            );
            if stamps_clock {
                let first_tag = super::etag(path, &payload, &payload.to_string());
                payload["generated_at_ms"] = json!(1_700_000_999_999_i64);
                let second_tag = super::etag(path, &payload, &payload.to_string());
                assert_eq!(
                    first_tag, second_tag,
                    "{path}: changing generated_at_ms must not alter ETag"
                );
            }
        }
    }

    #[test]
    fn no_board_answer_carries_a_credential() {
        for (path, payload, _) in deterministic_board_answers() {
            assert_value_has_no_credential(path, &payload);
        }
    }

    #[test]
    fn an_unknown_board_query_is_refused_without_changing_a_good_answer() {
        // /api/hardware rejects unknown window or illegal node filter with HTTP 400.
        assert_eq!(
            super::super::hardware::hardware_answer("window=99y").status,
            400
        );
        assert_eq!(
            super::super::hardware::hardware_answer("node=%FF").status,
            400
        );
        assert_eq!(
            super::super::hardware::hardware_answer("node=bad%00name").status,
            400
        );
        let hw_store = super::super::hardware::HardwareTelemetryStore::from_path(None);
        let hw_ok =
            super::super::hardware::build_hardware_payload("", 1_700_000_000_000, &hw_store, None)
                .expect("clean hardware query succeeds");
        assert!(hw_ok.get("summary").is_some() && hw_ok.get("nodes").is_some());

        // /api/features rejects non-numeric limit or mission before touching PG.
        for bad_q in ["limit=notanumber", "mission=abc"] {
            let ans = answer(
                "/api/features",
                super::super::feature_map::feature_map(bad_q),
                super::super::BAD_REQUEST,
            );
            assert_eq!(ans.status, 400, "/api/features?{bad_q} must return 400");
        }

        // /api/alerts rejects conflicting since+window or invalid UTF-8 percent-encoding.
        for bad_q in ["since=1h&window=24h", "window=%FF"] {
            let ans = answer(
                "/api/alerts",
                super::super::alerts_since(bad_q).map(|_| json!({})),
                super::super::BAD_REQUEST,
            );
            assert_eq!(ans.status, 400, "/api/alerts?{bad_q} must return 400");
        }
        assert_eq!(
            super::super::alerts_since("").expect("empty alerts query"),
            None
        );
    }
}
