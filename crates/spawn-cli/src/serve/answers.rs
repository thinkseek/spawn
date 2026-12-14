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
        Answer, AnswerStamp, Answers, SHARE_FOR, accepted_age, answer, excerpt, file_cache_control,
        key, not_modified, shared, slim_board, slim_rsi, summary_board, trim_texts, valid_for,
    };

    #[test]
    fn etag_clock_stripping_jitter_and_if_none_match_matrix() {
        let a1 = answer("/api/fleet", Ok(json!({"a": 1})), "bad: ");
        let a2 = answer("/api/fleet", Ok(json!({"a": 1})), "bad: ");
        let a3 = answer("/api/fleet", Ok(json!({"a": 2})), "bad: ");
        assert_eq!(a1.status, 200);
        assert_eq!(a1.etag, a2.etag);
        assert_ne!(a1.etag, a3.etag);
        assert_eq!(
            answer("/api/fleet", Err("bad: x".into()), "bad: ").etag,
            None
        );

        for path in [
            "/api/objectives",
            "/api/features",
            "/api/missions",
            "/api/home",
        ] {
            let e1 = answer(path, Ok(json!({"generated_at_ms": 1, "items": []})), "");
            let e2 = answer(path, Ok(json!({"generated_at_ms": 9999, "items": []})), "");
            assert_eq!(e1.etag, e2.etag, "{path}");
            assert!(e2.body.contains("9999"), "{path}");
        }
        let fleet = |at: i64, free: i64| {
            answer(
                "/api/fleet",
                Ok(json!({
                    "generated_at_ms": at, "agents": [],
                    "health": {"generated_at_ms": at, "storage": {"free_bytes": free}, "memory": {"available_bytes": 2_139_088_007_168_i64}}
                })),
                "",
            )
        };
        assert_eq!(
            fleet(1000, 44_206_051_328).etag,
            fleet(5000, 44_205_912_064).etag
        );

        let tag = a1.etag.as_deref().unwrap();
        assert!(not_modified(Some(tag), tag));
        assert!(not_modified(Some("*"), tag));
        assert!(not_modified(Some(&format!("\"other\", {tag}")), tag));
        assert!(!not_modified(Some("\"other\""), tag));
    }

    #[test]
    fn answers_cache_sharing_stamps_coalescing_and_helpers() {
        assert_eq!(accepted_age(Some("max-age=5")), SHARE_FOR);
        assert_eq!(accepted_age(Some("no-cache")), Duration::ZERO);
        assert_eq!(accepted_age(None), Duration::ZERO);
        assert!(shared("/api/fleet"));
        assert!(shared("/api/home"));
        assert!(!shared("/api/sessions/s1/commands"));
        assert!(valid_for("/api/home") > Duration::ZERO);
        assert!(file_cache_control("assets/app-12345678.js").contains("immutable"));
        assert!(file_cache_control("index.html").contains("no-cache"));
        assert_eq!(key("/api/fleet", "token=x&a=1"), "/api/fleet?a=1");

        let cache = Answers::default();
        let hits = AtomicUsize::new(0);
        let first = cache.get("k1", SHARE_FOR, || {
            hits.fetch_add(1, Ordering::SeqCst);
            Answer::new(200, r#"{"v":1}"#.into(), None)
        });
        let second = cache.get("k1", SHARE_FOR, || {
            hits.fetch_add(1, Ordering::SeqCst);
            Answer::new(200, r#"{"v":2}"#.into(), None)
        });
        assert_eq!(first.body, second.body);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.pin_count("k1"), 0);
        assert_eq!(cache.lead_count("k1"), 1);
        assert_eq!(cache.active_loads("k1"), 0);

        let fresh = cache.get("k1", Duration::ZERO, || {
            hits.fetch_add(1, Ordering::SeqCst);
            Answer::new(200, r#"{"v":3}"#.into(), None)
        });
        assert_eq!(fresh.body, r#"{"v":3}"#);
        let stamp_v = AnswerStamp([10, 1, 2, 3, 0]);
        let validated = cache.get_validated(
            "k2",
            Duration::ZERO,
            Duration::from_secs(10),
            || Some(stamp_v),
            || Answer::new(200, r#"{"ok":true}"#.into(), None),
        );
        assert_eq!(validated.status, 200);
        cache.forget("k1");

        let mut board =
            json!({"missions": [{"id": 1, "tasks": [{"id": 1, "brief": "x".repeat(500)}]}]});
        slim_board(&mut board);
        summary_board(&mut board);
        let mut rsi = vec![json!({"id": 1, "objectives": [{"id": 1, "prompt": "p".repeat(500)}]})];
        slim_rsi(&mut rsi);
        let mut val = json!({"text": "a".repeat(2000)});
        trim_texts(&mut val, &["text"], 4, 64, true);
        assert!(excerpt("line1\nline2\nline3", 2, 100).lines().count() <= 2);
    }
}
