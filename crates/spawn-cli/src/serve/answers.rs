//! Response validators (weak `ETag`), shared polling answer cache, text excerpts, and gzip negotiation.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use spawn_postgres::ServeWatermark;
use tiny_http::{Request, Response};

use super::gzip;
use super::input_cache::Flight;
use super::lock::lock;

pub(super) const SHARE_FOR: Duration = Duration::from_secs(1);
const SWEEP_PAST: usize = 64;
const MAX_SLOTS: usize = 256;
const API_CACHE_CONTROL: &str = "no-cache";
pub(super) const EXCERPT_LINES: usize = 6;
pub(super) const EXCERPT_BYTES: usize = 480;
const PROMPT_LINES: usize = 10;
const PROMPT_BYTES: usize = 240;
pub(super) const REASON_BYTES: usize = 300;
const SUMMARY_GATE_FIELDS: &[&str] = &["verdict", "reason", "metric", "candidate", "at_ms"];
const SUMMARY_STAGE_FIELDS: &[&str] = &["stage", "verdict", "at_ms", "took_ms"];

#[derive(Debug, Clone)]
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) body: String,
    pub(super) etag: Option<String>,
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

    fn expired_now(&self) -> bool {
        self.valid_until_ms.is_some_and(|d| super::now_ms() > d)
    }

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
        let key = match baseline.get("ttl_state").and_then(Value::as_str) {
            Some("fresh") => Some("expires_at_ms"),
            Some("rollback_grace") => Some("rollback_grace_until_ms"),
            _ => None,
        };
        if let Some(k) = key {
            min_deadline(deadline, baseline.get(k).and_then(Value::as_i64));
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

fn features_valid_until_ms(value: &Value) -> Option<i64> {
    let mut deadline = None;
    for mission in value["missions"].as_array().into_iter().flatten() {
        if let Some(ev) = mission.get("release_evidence") {
            evidence_expiry_ms(ev, &mut deadline);
        }
        for feature in mission["features"].as_array().into_iter().flatten() {
            if let Some(ev) = feature.get("release_evidence") {
                evidence_expiry_ms(ev, &mut deadline);
            }
        }
    }
    deadline
}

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

fn clocks(path: &str) -> &'static [&'static str] {
    CLOCKS
        .iter()
        .chain(PATTERN_CLOCKS.iter())
        .find(|(pattern, _)| fits(pattern, path))
        .map_or(&[], |(_, fields)| fields)
}

fn fits(pattern: &str, path: &str) -> bool {
    let (mut wanted, mut given) = (pattern.split('/'), path.split('/'));
    loop {
        match (wanted.next(), given.next()) {
            (None, None) => return true,
            (Some("*"), Some(seg)) if !seg.is_empty() => {}
            (Some(want), Some(seg)) if want == seg => {}
            _ => return false,
        }
    }
}

const CLOCKS: [(&str, &[&str]); 16] = [
    ("/api/overview", &["generated_at_ms"]),
    ("/api/home", &["generated_at_ms"]),
    ("/api/fleet", &["generated_at_ms"]),
    ("/api/missions", &["generated_at_ms"]),
    ("/api/objectives", &["generated_at_ms"]),
    ("/api/approvals", &["generated_at_ms"]),
    ("/api/attention", &["generated_at_ms"]),
    ("/api/features", &["generated_at_ms"]),
    ("/api/hardware", &["generated_at_ms"]),
    ("/api/graft/monitor", &["generated_at_ms"]),
    ("/api/objectives/pane", &["captured_at_ms"]),
    ("/api/cost", &["since_ms", "until_ms"]),
    (
        "/api/scorecard",
        &["since_ms", "until_ms", "previous_since_ms"],
    ),
    ("/api/scorecard/fleet", &["since_ms", "until_ms"]),
    ("/api/scorecard/delivery", &["since_ms", "until_ms"]),
    ("/api/interventions", &["since_ms", "until_ms"]),
];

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
                hasher.write_u64(if f == 0.0 { 0 } else { f.to_bits() });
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

pub(super) fn file_etag(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    format!("W/\"{:016x}\"", hasher.finish())
}

pub(super) fn not_modified(if_none_match: Option<&str>, etag: &str) -> bool {
    fn opaque(tag: &str) -> &str {
        let tag = tag.trim();
        tag.strip_prefix("W/").unwrap_or(tag)
    }
    let wanted = opaque(etag);
    if_none_match.is_some_and(|value| {
        value
            .split(',')
            .any(|tag| tag.trim() == "*" || opaque(tag) == wanted)
    })
}

pub(super) fn accepted_age(cache_control: Option<&str>) -> Duration {
    let Some(value) = cache_control else {
        return Duration::ZERO;
    };
    let mut age = Duration::ZERO;
    for directive in value.split(',').map(str::trim) {
        if directive.eq_ignore_ascii_case("no-cache") || directive.eq_ignore_ascii_case("no-store")
        {
            return Duration::ZERO;
        }
        if directive.len() >= 8
            && directive.as_bytes()[..8].eq_ignore_ascii_case(b"max-age=")
            && let Some(secs) = directive[8..].trim_matches('"').parse::<u64>().ok()
        {
            age = Duration::from_secs(secs).min(SHARE_FOR);
        }
    }
    age
}

/// Age budget for shared endpoints: only `/api/grading` and `/api/missions` validate an absent
/// `Cache-Control` header against their watermark stamp inside `valid_for` instead of forcing
/// a cold recompute. All other shared routes keep `accepted_age` (`Duration::ZERO` when absent)
/// because their stamps do not cover every input (e.g. chain-bundle writes behind `/api/features`).
/// Explicit `no-cache` or `no-store` always yields `Duration::ZERO` and bypasses the kept answer.
pub(super) fn shared_cache_age(path: &str, cache_control: Option<&str>) -> Duration {
    match (path, cache_control) {
        (
            "/api/grading"
            | "/api/missions"
            | "/api/scorecard"
            | "/api/scorecard/fleet"
            | "/api/scorecard/delivery"
            | "/api/cost"
            | "/api/core-lines",
            None,
        ) => Duration::from_nanos(1),
        (_, header) => accepted_age(header),
    }
}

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
            | "/api/features/coverage/projects"
            | "/api/scorecard"
            | "/api/scorecard/fleet"
            | "/api/scorecard/delivery"
            | "/api/approvals"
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AnswerStamp([i64; 5]);

impl AnswerStamp {
    pub(super) const fn from_raw(raw: [i64; 5]) -> Self {
        Self(raw)
    }
}

pub(super) fn valid_for(path: &str) -> Duration {
    match path {
        "/api/home" => Duration::from_secs(15),
        "/api/fleet" | "/api/nodes" => Duration::from_secs(10),
        "/api/cost"
        | "/api/scorecard"
        | "/api/scorecard/fleet"
        | "/api/scorecard/delivery"
        | "/api/core-lines" => Duration::from_secs(30),
        "/api/features"
        | "/api/features/coverage/projects"
        | "/api/objectives"
        | "/api/missions"
        | "/api/overview"
        | "/api/approvals"
        | "/api/alerts"
        | "/api/grading"
        | "/api/interventions"
        | "/api/verifications"
        | "/api/capabilities"
        | "/api/attention" => Duration::from_mins(5),
        _ => Duration::ZERO,
    }
}

pub(super) fn stamp(
    path: &str,
    mark: &ServeWatermark,
    now_ms: i64,
    anchors_ns: i64,
) -> AnswerStamp {
    let (control, sessions) = (mark.control_seq, mark.session_events_max_id);
    AnswerStamp(match path {
        "/api/features" => [
            control,
            mark.feature_maps_max_ms,
            mark.attestations_max_ms,
            anchors_ns,
            mark.runtime_probes_max_ms,
        ],
        "/api/objectives" => [control, mark.feature_maps_max_ms, 0, 0, 0],
        "/api/grading" => [
            control,
            anchors_ns,
            mark.feature_maps_max_ms,
            mark.attestations_max_ms,
            now_ms / 30_000,
        ],
        "/api/missions" => [control, sessions, now_ms / 30_000, 0, 0],
        "/api/cost" => [control, now_ms / 30_000, anchors_ns, 0, 0],
        "/api/scorecard"
        | "/api/scorecard/fleet"
        | "/api/scorecard/delivery"
        | "/api/core-lines" => [control, now_ms / 30_000, 0, 0, 0],
        "/api/nodes" => [control, mark.node_state_max_ms / 5_000, 0, 0, 0],
        "/api/overview" | "/api/approvals" => [control, sessions, 0, 0, 0],
        "/api/attention" => [control, sessions, mark.triage_max_ms, 0, 0],
        "/api/fleet" => [control, sessions, mark.node_state_max_ms / 5_000, 0, 0],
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

fn allowed_query_params(path: &str) -> &'static [&'static str] {
    match path {
        "/api/missions" => &["summary"],
        "/api/objectives/pane" => &["mission"],
        "/api/features" => &["limit", "mission"],
        "/api/scorecard" | "/api/scorecard/delivery" => &["mission", "since", "until"],
        "/api/scorecard/fleet" | "/api/interventions" => &["until", "window"],
        "/api/alerts" => &["active", "since", "window"],
        "/api/cost" => &[
            "allocation",
            "mission",
            "task",
            "watermark_event_id",
            "watermark_ms",
            "window",
        ],
        p if p == "/api/graft/monitor" || p.starts_with("/api/graft/monitor/") => &["window"],
        _ => &[],
    }
}

pub(super) fn key(path: &str, query: &str) -> String {
    let allowed = allowed_query_params(path);
    if allowed.is_empty() || query.is_empty() {
        return path.to_string();
    }
    let mut pairs: Vec<_> = query
        .split('&')
        .filter_map(|p| {
            p.split_once('=')
                .filter(|(k, _)| allowed.contains(k))
                .map(|(k, _)| (k, p))
        })
        .collect();
    if pairs.is_empty() {
        return path.to_string();
    }
    pairs.sort_by_key(|(k, _)| *k);
    format!(
        "{path}?{}",
        pairs
            .into_iter()
            .map(|(_, p)| p)
            .collect::<Vec<_>>()
            .join("&")
    )
}

struct Kept {
    computed_at: Instant,
    validated_at: Instant,
    stamp: Option<AnswerStamp>,
    answer: Arc<Answer>,
}

type AnswerFlight = Flight<Answer>;

#[derive(Default)]
struct SlotState {
    kept: Option<Kept>,
    published: u64,
    next: u64,
    leads: u64,
    flight: Option<Arc<AnswerFlight>>,
    active_loads: usize,
}

#[derive(Default)]
struct SlotEntry {
    state: Mutex<SlotState>,
    pins: AtomicUsize,
}

type Slot = Arc<SlotEntry>;

struct SlotPin {
    slot: Slot,
}

impl Drop for SlotPin {
    fn drop(&mut self) {
        self.slot.pins.fetch_sub(1, Ordering::AcqRel);
    }
}

enum SlotDecision {
    Wait(Arc<AnswerFlight>),
    Lead {
        generation: u64,
        flight: Option<Arc<AnswerFlight>>,
    },
}

#[derive(Default)]
pub(super) struct Answers {
    slots: Mutex<HashMap<String, Slot>>,
}

pub(super) static ANSWERS: LazyLock<Answers> = LazyLock::new(Answers::default);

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
            let mut state = lock(&self.slot.state);
            state.active_loads = state.active_loads.saturating_sub(1);
            if let Some(answer) = &given
                && self.generation > state.published
            {
                state.published = self.generation;
                // Never keep errors as warm answers: callers revalidate and retry next read.
                if answer.status == 200 {
                    state.kept = Some(Kept {
                        computed_at: self.at,
                        validated_at: self.at,
                        stamp: self.stamp,
                        answer: Arc::clone(answer),
                    });
                }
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
            flight.end(given.ok_or_else(|| "the whole-response computation panicked".to_string()));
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

impl SlotState {
    fn start_lead(&mut self, with_flight: bool) -> SlotDecision {
        self.next += 1;
        self.leads += 1;
        self.active_loads += 1;
        let generation = self.next;
        let flight = with_flight.then(|| {
            let f = Flight::new(generation, Instant::now());
            self.flight = Some(Arc::clone(&f));
            f
        });
        SlotDecision::Lead { generation, flight }
    }
}

impl Answers {
    #[cfg(test)]
    pub(super) fn get(
        &self,
        key: &str,
        accepted: Duration,
        compute: impl FnOnce() -> Answer,
    ) -> Arc<Answer> {
        self.get_validated(key, accepted, Duration::ZERO, || None, compute)
    }

    pub(super) fn get_validated(
        &self,
        key: &str,
        accepted: Duration,
        valid_for: Duration,
        stamp: impl Fn() -> Option<AnswerStamp>,
        compute: impl FnOnce() -> Answer,
    ) -> Arc<Answer> {
        let pin = self.pin_slot(key);
        let slot = &pin.slot;
        let mut compute = Some(compute);
        let mut current: Option<Option<AnswerStamp>> = None;
        loop {
            let decision = {
                let mut state = lock(&slot.state);
                if accepted.is_zero() {
                    state.start_lead(false)
                } else {
                    let mut unread = false;
                    if let Some(kept) = &mut state.kept
                        && !kept.answer.expired_now()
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
                        state.start_lead(true)
                    }
                }
            };
            match decision {
                SlotDecision::Wait(flight) => {
                    if let Ok(answer) = flight.wait() {
                        let now = Instant::now();
                        let state = lock(&slot.state);
                        let handed = if state.published <= flight.generation {
                            Some(answer)
                        } else if let Some(kept) = &state.kept
                            && !kept.answer.expired_now()
                            && now.saturating_duration_since(kept.validated_at) < accepted
                        {
                            Some(Arc::clone(&kept.answer))
                        } else {
                            None
                        };
                        if let Some(answer) = handed {
                            return answer;
                        }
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
                    if !valid_for.is_zero() {
                        landing.stamp = current.unwrap_or_else(&stamp);
                    }
                    return landing.publish(Arc::new(compute()));
                }
            }
        }
    }

    pub(super) fn forget(&self, key: &str) {
        let slot = lock(&self.slots).get(key).cloned();
        if let Some(slot) = slot {
            let mut state = lock(&slot.state);
            state.kept = None;
            state.next += 1;
            state.published = state.next;
        }
    }

    fn pin_slot(&self, key: &str) -> SlotPin {
        let mut slots = lock(&self.slots);
        let slot = if let Some(slot) = slots.get(key) {
            Arc::clone(slot)
        } else {
            if slots.len() >= SWEEP_PAST {
                slots.retain(|_, slot| {
                    slot.pins.load(Ordering::Acquire) > 0
                        || match slot.state.try_lock() {
                            Ok(s) => {
                                s.kept
                                    .as_ref()
                                    .is_some_and(|k| k.validated_at.elapsed() <= SHARE_FOR)
                                    || s.flight.is_some()
                                    || s.active_loads > 0
                            }
                            Err(_) => true,
                        }
                });
            }
            if slots.len() >= MAX_SLOTS {
                let mut idle: Vec<_> = slots
                    .iter()
                    .filter_map(|(k, s)| {
                        let st = (s.pins.load(Ordering::Acquire) == 0)
                            .then(|| s.state.try_lock().ok())??;
                        (st.flight.is_none() && st.active_loads == 0)
                            .then(|| (st.kept.as_ref().map(|c| c.validated_at), k.clone()))
                    })
                    .collect();
                idle.sort_by_key(|(at, _)| *at);
                for (_, k) in idle.into_iter().take(slots.len() - MAX_SLOTS + 1) {
                    slots.remove(&k);
                }
            }
            if slots.len() >= MAX_SLOTS {
                Arc::new(SlotEntry::default())
            } else {
                Arc::clone(slots.entry(key.to_string()).or_default())
            }
        };
        slot.pins.fetch_add(1, Ordering::Relaxed);
        drop(slots);
        SlotPin { slot }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        lock(&self.slots).len()
    }

    #[cfg(test)]
    fn pin_count(&self, key: &str) -> usize {
        lock(&self.slots)
            .get(key)
            .map_or(0, |s| s.pins.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(super) fn lead_count(&self, key: &str) -> u64 {
        lock(&self.slots)
            .get(key)
            .map_or(0, |s| lock(&s.state).leads)
    }

    #[cfg(test)]
    fn active_loads(&self, key: &str) -> usize {
        lock(&self.slots)
            .get(key)
            .map_or(0, |s| lock(&s.state).active_loads)
    }
}

pub(super) fn respond(
    request: Request,
    answer: &Answer,
    if_none_match: Option<&str>,
) -> Result<(), String> {
    let accepts_gzip = super::header(&request, "Accept-Encoding")
        .is_some_and(|value| gzip::accepts_gzip(Some(value)));
    let tag = answer
        .etag
        .as_deref()
        .map(|etag| super::static_header("ETag", etag));
    let unchanged = answer
        .etag
        .as_deref()
        .is_some_and(|etag| not_modified(if_none_match, etag));
    let mut response = match tag {
        Some(tag) if unchanged => Response::empty(304).with_header(tag).boxed(),
        tag => {
            let mut resp = if accepts_gzip && let Some(compressed) = answer.gzip() {
                Response::from_data(compressed)
                    .with_header(super::static_header("Content-Encoding", "gzip"))
            } else {
                Response::from_string(answer.body.clone())
            }
            .with_status_code(answer.status)
            .with_header(super::static_header(
                "Content-Type",
                "application/json; charset=utf-8",
            ));
            if let Some(tag) = tag {
                resp.add_header(tag);
            }
            resp.boxed()
        }
    };
    response.add_header(super::static_header("Cache-Control", API_CACHE_CONTROL));
    response.add_header(super::static_header("Vary", "Accept-Encoding"));
    if let Some(link) = super::successor_link() {
        response.add_header(link);
    }
    response.add_header(super::no_referrer());
    if answer.status >= 500 {
        let route =
            spawn_core::server_error::current_route().unwrap_or_else(|| request.url().to_owned());
        spawn_core::server_error::capture_http(
            spawn_core::server_error::Service::SpawnServe,
            &route,
            answer.status,
            &error_summary(&answer.body),
        );
    }
    request.respond(response).map_err(|error| error.to_string())
}

fn error_summary(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| body.to_owned())
}

pub(super) fn file_cache_control(relative: &str) -> &'static str {
    if relative.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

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

fn closed(mission: &Value) -> bool {
    mission["halted"].is_null()
        && mission["state"]
            .as_str()
            .is_some_and(|s| s != "open" && s != "active")
}

pub(super) fn slim_board(board: &mut Value) {
    for resident in items_mut(board, "residents") {
        trim_texts(resident, &["charter"], EXCERPT_LINES, EXCERPT_BYTES, true);
    }
    for mission in items_mut(board, "missions") {
        for retired in items_mut(mission, "retired") {
            cap_reason(retired);
        }
        let folded = closed(mission);
        for task in items_mut(mission, "tasks") {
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
            let Some(obj) = task.as_object_mut() else {
                continue;
            };
            if let Some(stages) = obj.get_mut("stages").and_then(Value::as_array_mut) {
                for stage in stages {
                    pick_fields(stage, SUMMARY_STAGE_FIELDS);
                }
            }
            if let Some(last_gate) = obj.get_mut("last_gate") {
                pick_fields(last_gate, SUMMARY_GATE_FIELDS);
                cap_reason(last_gate);
            }
        }
    }
}

fn pick_fields(value: &mut Value, allowed: &[&str]) {
    if let Some(obj) = value.as_object_mut() {
        obj.retain(|key, _| allowed.contains(&key.as_str()));
    }
}

pub(super) fn summary_board(board: &mut Value) {
    for resident in items_mut(board, "residents") {
        drop_field(resident, "charter");
    }
    for mission in items_mut(board, "missions") {
        for retired in items_mut(mission, "retired") {
            drop_field(retired, "reason");
        }
        let folded = closed(mission);
        for task in items_mut(mission, "tasks") {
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
                for key in ["last_gate", "activity"] {
                    if obj.contains_key(key) {
                        obj.insert(key.to_string(), Value::Null);
                    }
                }
            } else if let Some(last_gate) = obj.get_mut("last_gate") {
                pick_fields(last_gate, SUMMARY_GATE_FIELDS);
                cap_reason(last_gate);
            }
        }
    }
}

pub(super) fn items_mut<'a>(
    value: &'a mut Value,
    field: &str,
) -> impl Iterator<Item = &'a mut Value> {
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

fn cap_reason(value: &mut Value) {
    if let Some(Value::String(reason)) = value.get_mut("reason")
        && reason.len() > REASON_BYTES
    {
        let end = excerpt(reason, usize::MAX, REASON_BYTES).len();
        reason.truncate(end);
    }
}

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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::json;

    use super::{
        Answer, AnswerStamp, Answers, SHARE_FOR, ServeWatermark, accepted_age, answer, excerpt,
        file_cache_control, key, not_modified, shared, shared_cache_age, slim_board, slim_rsi,
        stamp, summary_board, trim_texts, valid_for,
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
        assert_eq!(accepted_age(Some("MAX-AGE=5")), SHARE_FOR);
        assert_eq!(accepted_age(Some("max-age=\"5\"")), SHARE_FOR);
        assert_eq!(accepted_age(Some("no-cache, max-age=5")), Duration::ZERO);
        assert_eq!(accepted_age(Some("NO-STORE")), Duration::ZERO);
        assert_eq!(accepted_age(Some("max-age=abc")), Duration::ZERO);
        assert_eq!(accepted_age(None), Duration::ZERO);
        assert_eq!(key("/api/fleet", ""), "/api/fleet");
        assert_eq!(key("/api/fleet", "token=x&a=1&b=2"), "/api/fleet");
        assert_eq!(
            key("/api/features", "&&mission=2&token=x&noise=9&limit=5&"),
            "/api/features?limit=5&mission=2"
        );
        assert!(shared("/api/fleet"));
        assert!(shared("/api/home"));
        assert!(shared("/api/scorecard/fleet"));
        assert_eq!(valid_for("/api/scorecard/fleet"), Duration::from_secs(30));
        assert!(!shared("/api/sessions/s1/commands"));
        assert!(valid_for("/api/home") > Duration::ZERO);
        assert!(file_cache_control("assets/app-12345678.js").contains("immutable"));
        assert!(file_cache_control("index.html").contains("no-cache"));
        assert_eq!(
            key("/api/missions", "token=x&summary=1"),
            "/api/missions?summary=1"
        );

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
        let deadline = Answer::new_with_deadline(
            200,
            r#"{"v":1}"#.into(),
            None,
            Some(super::super::now_ms() + 60_000),
        );
        assert!(!deadline.expired_now());
        let already_expired = Answer::new_with_deadline(
            200,
            r#"{"v":1}"#.into(),
            None,
            Some(super::super::now_ms() - 60_000),
        );
        assert!(already_expired.expired_now());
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

    #[test]
    fn shared_cache_age_absent_header_reuses_warm_stamp_window_and_no_cache_bypasses() {
        for path in ["/api/grading", "/api/missions"] {
            assert_eq!(shared_cache_age(path, None), Duration::from_nanos(1));
            assert!(!shared_cache_age(path, None).is_zero());
            assert_eq!(shared_cache_age(path, Some("max-age=5")), SHARE_FOR);
            assert_eq!(shared_cache_age(path, Some("no-cache")), Duration::ZERO);
            assert_eq!(shared_cache_age(path, Some("no-store")), Duration::ZERO);
        }
        // Regression guard: routes whose watermark stamp does not cover every backing write
        // (such as chain-bundle tampering behind `/api/features`) must not reuse a kept answer
        // on an absent Cache-Control header.
        for path in [
            "/api/features",
            "/api/home",
            "/api/fleet",
            "/api/objectives",
            "/api/overview",
            "/api/nodes",
        ] {
            assert_eq!(shared_cache_age(path, None), Duration::ZERO, "{path}");
            assert_eq!(
                shared_cache_age(path, Some("max-age=5")),
                shared_cache_age("/api/grading", Some("max-age=5")),
                "{path} explicit max-age still shares"
            );
        }

        let mark = ServeWatermark {
            control_seq: 42,
            session_events_max_id: 77,
            triage_max_ms: 1,
            feature_maps_max_ms: 100,
            attestations_max_ms: 200,
            runtime_probes_max_ms: 300,
            node_state_max_ms: 400,
        };
        assert_eq!(
            stamp("/api/missions", &mark, 95_000, 0),
            AnswerStamp::from_raw([42, 77, 95_000 / 30_000, 0, 0])
        );
        // Slot 4 is a 30s time bucket (same as /api/missions) so non-watermarked inputs such as
        // `grading_presets.cooling_until_ms` or `model_prices` still bound staleness to <=30s.
        assert_eq!(
            stamp("/api/grading", &mark, 95_000, 999),
            AnswerStamp::from_raw([42, 999, 100, 200, 95_000 / 30_000])
        );

        let cache = Answers::default();
        let leads = AtomicUsize::new(0);
        let epoch = std::sync::atomic::AtomicI64::new(10);
        let read = |age: Duration,
                    cache: &Answers,
                    leads: &AtomicUsize,
                    epoch: &std::sync::atomic::AtomicI64| {
            let before = leads.load(Ordering::SeqCst);
            let answer = cache.get_validated(
                "warm-window",
                age,
                Duration::from_mins(1),
                || {
                    Some(AnswerStamp::from_raw([
                        epoch.load(Ordering::SeqCst),
                        0,
                        0,
                        0,
                        0,
                    ]))
                },
                || {
                    std::thread::sleep(Duration::from_millis(30));
                    leads.fetch_add(1, Ordering::SeqCst);
                    Answer::new(200, r#"{"warm":true}"#.into(), None)
                },
            );
            (answer, before != leads.load(Ordering::SeqCst))
        };

        let warm_age = shared_cache_age("/api/grading", None);
        let (cold, recomputed) = read(warm_age, &cache, &leads, &epoch);
        assert!(recomputed && cold.status == 200);
        let warm_start = std::time::Instant::now();
        for _ in 0..20 {
            let (warm, recomputed) = read(warm_age, &cache, &leads, &epoch);
            assert!(!recomputed, "warm stamp window must not recompute");
            assert_eq!(warm.body, cold.body);
        }
        let warm_elapsed = warm_start.elapsed();
        assert!(
            warm_elapsed < Duration::from_millis(30),
            "20 warm watermark reads ({warm_elapsed:?}) must beat one 30ms cold compute"
        );
        assert_eq!(cache.lead_count("warm-window"), 1);

        // Matching explicit max-age and absent-header callers share the same warm slot.
        let (_, recomputed) = read(
            shared_cache_age("/api/grading", Some("max-age=1")),
            &cache,
            &leads,
            &epoch,
        );
        assert!(!recomputed);

        // Watermark movement inside valid_for invalidates once; explicit no-cache bypasses.
        epoch.store(11, Ordering::SeqCst);
        let (_, recomputed) = read(warm_age, &cache, &leads, &epoch);
        assert!(recomputed && cache.lead_count("warm-window") == 2);
        let (_, recomputed) = read(Duration::ZERO, &cache, &leads, &epoch);
        assert!(recomputed && cache.lead_count("warm-window") == 3);
    }

    #[test]
    fn answers_do_not_sticky_cache_error_statuses() {
        let cache = Answers::default();
        let leads = AtomicUsize::new(0);
        let stamp = || Some(AnswerStamp::from_raw([5, 0, 0, 0, 0]));
        let first =
            cache.get_validated("err", Duration::ZERO, Duration::from_mins(1), stamp, || {
                leads.fetch_add(1, Ordering::SeqCst);
                Answer::new(503, r#"{"error":"busy"}"#.into(), None)
            });
        assert_eq!(first.status, 503);
        let second = cache.get_validated(
            "err",
            shared_cache_age("/api/grading", None),
            Duration::from_mins(1),
            stamp,
            || {
                leads.fetch_add(1, Ordering::SeqCst);
                Answer::new(200, r#"{"ok":true}"#.into(), None)
            },
        );
        assert_eq!(second.status, 200);
        assert_eq!(leads.load(Ordering::SeqCst), 2);
        // A transient explicit-bypass failure leaves the prior good warm answer reusable.
        let bypass_err =
            cache.get_validated("err", Duration::ZERO, Duration::from_mins(1), stamp, || {
                leads.fetch_add(1, Ordering::SeqCst);
                Answer::new(500, r#"{"error":"transient"}"#.into(), None)
            });
        assert_eq!(bypass_err.status, 500);
        let after_err = cache.get_validated(
            "err",
            shared_cache_age("/api/grading", None),
            Duration::from_mins(1),
            stamp,
            || panic!("kept 200 must survive a transient bypass error"),
        );
        assert_eq!(after_err.body, second.body);
    }

    #[test]
    fn slim_and_summary_board_trim_unbounded_verbose_fields_non_breakingly() {
        let long = "x".repeat(2_000);
        let mut board = json!({
            "residents": [{"name": "r1", "charter": format!("line1\n{long}")}],
            "missions": [{
                "id": 7,
                "state": "active",
                "retired": [{"objective": 1, "reason": long}],
                "tasks": [{
                    "id": 70,
                    "state": "delivered",
                    "brief": "fix bug",
                    "report": "partial report",
                    "stages": [{"stage": "gated", "verdict": "rejected", "at_ms": 10, "took_ms": 5, "inputs": {"cmd": long}, "env": {"K": "V"}, "class": "gate"}],
                    "last_gate": {"verdict": "rejected", "reason": long, "metric": null, "candidate": null, "at_ms": 10, "inputs": {"cmd": "x"}, "class": "gate"}
                }]
            }]
        });
        slim_board(&mut board);
        let stage = &board["missions"][0]["tasks"][0]["stages"][0];
        assert_eq!(
            stage,
            &json!({"stage": "gated", "verdict": "rejected", "at_ms": 10, "took_ms": 5})
        );
        let gate = &board["missions"][0]["tasks"][0]["last_gate"];
        assert_eq!(gate["verdict"], json!("rejected"));
        assert_eq!(gate["at_ms"], json!(10));
        assert!(gate.get("inputs").is_none() && gate.get("class").is_none());
        assert!(
            gate["reason"]
                .as_str()
                .is_some_and(|s| s.len() <= super::REASON_BYTES && !s.is_empty())
        );
        let retired_reason = board["missions"][0]["retired"][0]["reason"]
            .as_str()
            .unwrap();
        assert_eq!(retired_reason.len(), super::REASON_BYTES);
        let charter = board["residents"][0]["charter"].as_str().unwrap();
        assert!(charter.starts_with("line1\n") && charter.len() <= super::EXCERPT_BYTES);
        assert!(board["residents"][0]["charter_bytes"].as_u64().unwrap() > 2_000);
        assert_eq!(board["missions"][0]["tasks"][0]["brief"], json!("fix bug"));

        summary_board(&mut board);
        assert!(
            board["missions"][0]["tasks"][0]["last_gate"]["reason"]
                .as_str()
                .unwrap()
                .len()
                <= super::REASON_BYTES
        );

        // Payload-bloat regression: verbose gate bindings across many stage rows collapse.
        let stages: Vec<serde_json::Value> = (0..80)
            .map(|i| {
                json!({
                    "stage": "gated", "verdict": "rejected", "at_ms": 100 + i, "took_ms": 50,
                    "inputs": {"patch": "p".repeat(4_000)}, "head_inputs": ["h".repeat(2_000)],
                    "env": {"RUSTFLAGS": "-C link-arg=".repeat(200)}, "class": "cargo"
                })
            })
            .collect();
        let raw_stage_bytes = json!({"stages": stages}).to_string().len();
        let mut heavy = json!({"missions": [{"id": 1, "state": "landed", "tasks": [{"id": 1, "state": "landed", "stages": stages}]}]});
        slim_board(&mut heavy);
        let slim_stage_bytes = heavy.to_string().len();
        assert!(
            slim_stage_bytes * 20 < raw_stage_bytes,
            "verbose stage bindings must be trimmed ({slim_stage_bytes} vs {raw_stage_bytes} bytes)"
        );
        let task = &heavy["missions"][0]["tasks"][0];
        assert_eq!(task["stages"].as_array().map(Vec::len), Some(80));
    }

    #[test]
    fn grading_and_missions_warm_watermark_cache_regression() {
        for path in ["/api/grading", "/api/missions"] {
            let cache = Answers::default();
            let mark = std::cell::RefCell::new(ServeWatermark {
                control_seq: 100,
                session_events_max_id: 10,
                ..ServeWatermark::default()
            });
            let compute_n = std::cell::Cell::new(0usize);
            let read = |accepted: Duration| {
                cache.get_validated(
                    &key(path, ""),
                    accepted,
                    valid_for(path),
                    || Some(stamp(path, &mark.borrow(), 95_000, 77)),
                    || {
                        compute_n.set(compute_n.get() + 1);
                        answer(path, Ok(json!({"gen": compute_n.get()})), "bad: ")
                    },
                )
            };
            let warm_age = shared_cache_age(path, None);
            let cold = read(warm_age);
            assert!(cold.body.contains("\"gen\":1"));
            for _ in 0..32 {
                let warm = read(warm_age);
                assert!(
                    Arc::ptr_eq(&cold, &warm),
                    "{path} warm hit must reuse kept Arc"
                );
            }
            assert_eq!(
                compute_n.get(),
                1,
                "{path} cold compute ran once for warm window"
            );

            mark.borrow_mut().control_seq = 101;
            let after_watermark = read(warm_age);
            assert!(after_watermark.body.contains("\"gen\":2"));
            assert!(!Arc::ptr_eq(&cold, &after_watermark));

            let bypass = read(accepted_age(Some("no-cache")));
            assert!(
                bypass.body.contains("\"gen\":3"),
                "explicit no-cache recomputes"
            );
        }
    }
}
