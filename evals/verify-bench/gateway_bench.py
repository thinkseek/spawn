#!/usr/bin/env python3
"""Tier-2 High-Complexity 5-Stage Universal API Gateway Benchmark & 12-Mutant Negative Verify Suite.

Demonstrates:
1. Negative / Inverse Verify (Calibration): Runs 1 known-GOOD reference + 12 pre-crafted
   subtly-broken adversarial mutants across 4 verification regimes (`no_verify`, `binary_end`,
   `spawn_cascaded`, `chained_adversarial`) measuring False-Accept Rate (FAR) & Precision.
2. Live Generation Benchmark (Complex 5-Stage System, ~700-1000 LOC): Compares `no_verify`,
   `binary_end`, `spawn_cascaded` (monolithic), and `chained_modular` (5-link SHA-256 locked
   per-stage Verify) on N252 CCR Seed models or any configured model.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import pathlib
import queue
import shutil
import sys
import threading
import time
from typing import Any

# Allow importing runner helpers from sibling directory
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import runner
import tasks

# =============================================================================
# 5-STAGE UNIVERSAL API GATEWAY: SPECS
# =============================================================================

GW_LIB_RS = """#![forbid(unsafe_code)]
pub trait GatewayWire: serde::Serialize {}
pub type WireJson = serde_json::Value;
pub mod stage1_router;
pub mod stage2_auth_rl;
pub mod stage3_upstream;
pub mod stage4_cache;
pub mod stage5_gateway;
"""

GW_S1_SPEC = r"""Implement `crates/exp/src/stage1_router.rs` (Stage 1 of 5: Universal API Gateway Router).
Exact public API (`#![forbid(unsafe_code)]`, only `serde` + `serde_json` + `std`):
1. `#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)] #[serde(rename_all = "UPPERCASE")] pub enum HttpMethod { Get, Post, Put, Delete, Patch, Head }`
2. `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(deny_unknown_fields)] pub struct RouteConfig`:
   `pub route_id: String, pub method: HttpMethod, pub pattern: String, pub required_scope: Option<String>, pub rate_limit_per_min: u32, pub cacheable: bool, pub upstream_pool: String`
3. `#[derive(Debug, Clone, PartialEq, Eq)] pub struct RouteMatch`:
   `pub route_id: String, pub params: std::collections::BTreeMap<String, String>, pub config: RouteConfig`
4. `#[derive(Debug, Clone, PartialEq, Eq)] pub enum RouterError { InvalidPath(String), Conflict(String) }`
5. `pub fn normalize_path(raw: &str) -> Result<String, RouterError>`:
   - Reject empty or not starting with `/`.
   - Reject any path traversal (`..` segment or percent-encoded `%2e%2e` case-insensitive) or NUL byte `%00` / `\0`.
   - Collapse repeated slashes `//` -> `/`, strip trailing `/` except root `/`.
6. `pub struct Router` with `pub fn new() -> Self` (`Default`), `pub fn add_route(&mut self, cfg: RouteConfig) -> Result<(), RouterError>`, and `pub fn match_route(&self, method: HttpMethod, raw_path: &str) -> Result<Option<RouteMatch>, RouterError>`:
   - Patterns support static segments (`/v1/users`), parameter segments (`:id`), and trailing wildcard (`*rest`, ONLY allowed as the final segment).
   - Conflict detection: reject adding two routes with the same `method` and structurally identical segment kinds (e.g. `/v1/users/:id` and `/v1/users/:uid` MUST return `Err(RouterError::Conflict(..))`!).
   - Precedence at each segment: `static > :param > *wildcard`.
   - `*wildcard` matches 1+ remaining segments joined by `/`.
"""

GW_S2_SPEC = """Implement `crates/exp/src/stage2_auth_rl.rs` (Stage 2 of 5: Multi-Tenant Auth & Rate Limiter).
Exact public API (`#![forbid(unsafe_code)]`, pure std + `serde`/`serde_json`):
1. `pub fn sha256_bytes(data: &[u8]) -> [u8; 32]` and `pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32]` (pure-Rust FIPS 180-4 & RFC 2104) and `pub fn ct_eq(a: &[u8], b: &[u8]) -> bool` (constant-time comparison).
2. `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(deny_unknown_fields)] pub struct AuthClaims`:
   `pub tenant_id: String, pub sub: String, pub scopes: Vec<String>, pub exp_ms: u64`
3. `#[derive(Debug, Clone, PartialEq, Eq)] pub enum AuthError { MissingToken, Malformed, UnknownKey, BadSignature, Expired, InsufficientScope }`
4. Token format: `kid.<hex_payload>.<hex_hmac>` where `hex_payload` is lowercase hex of UTF-8 JSON of `AuthClaims` and `hex_hmac` is lowercase hex of `hmac_sha256(key, format!("{kid}.{hex_payload}").as_bytes())`.
   - `pub fn mint_token(kid: &str, key: &[u8], claims: &AuthClaims) -> String`
   - `pub fn verify_token(keys: &std::collections::BTreeMap<String, Vec<u8>>, bearer_header: Option<&str>, now_ms: u64, required_scope: Option<&str>) -> Result<AuthClaims, AuthError>`:
     - Accepts `"Bearer <token>"` (case-sensitive prefix `"Bearer "`).
     - Verifies `kid` in `keys`, constant-time HMAC equality, `now_ms < claims.exp_ms` (strict: `now_ms >= exp_ms` -> `Expired`), and `required_scope` membership if `Some`.
5. `#[derive(Debug, Clone, PartialEq, Eq)] pub struct RateDecision { pub allowed: bool, pub remaining: u32, pub retry_after_ms: u64 }`
6. `pub struct RateLimiter` (`new()`, `Default`):
   - `pub fn check(&mut self, tenant_id: &str, route_id: &str, limit_per_min: u32, now_ms: u64) -> RateDecision`
   - Exact 60,000ms sliding window (retain timestamps `t` with `now_ms.saturating_sub(t) < 60_000`).
   - Keyed strictly by `(tenant_id, route_id)` (NEVER by client IP headers!).
   - If count < `limit_per_min`, record `now_ms` and return `allowed=true, remaining = limit_per_min - new_count, retry_after_ms = 0`.
   - Else return `allowed=false, remaining=0, retry_after_ms = 60_000 - (now_ms - oldest)`.
"""

GW_S3_SPEC = """Implement `crates/exp/src/stage3_upstream.rs` (Stage 3 of 5: Circuit Breaker, EWMA Pool & Safe Retry).
Exact public API (`#![forbid(unsafe_code)]`, may use `crate::stage1_router::HttpMethod`):
1. `#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)] #[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)] pub enum CircuitState { Closed {}, Open { opened_at_ms: u64 }, HalfOpen { probes_in_flight: u32 } }`
2. `#[derive(Debug, Clone, PartialEq, Eq)] pub struct BreakerConfig { pub failure_threshold: u32, pub open_timeout_ms: u64, pub half_open_max_probes: u32 }`
3. `#[derive(Debug, Clone, PartialEq, Eq)] pub struct UpstreamNode { pub id: String, pub ewma_latency_ms: u64, pub consecutive_failures: u32, pub state: CircuitState }`
4. `pub struct UpstreamPool` with:
   - `pub fn new(ids: Vec<String>, cfg: BreakerConfig) -> Self`
   - `pub fn select(&mut self, now_ms: u64, exclude: &[String]) -> Option<String>`:
     - Transitions any `Open { opened_at_ms }` node where `now_ms.saturating_sub(opened_at_ms) >= cfg.open_timeout_ms` to `HalfOpen { probes_in_flight: 0 }`.
     - Skips nodes in `exclude`, nodes still `Open`, and `HalfOpen` nodes with `probes_in_flight >= cfg.half_open_max_probes`.
     - Picks eligible node with smallest `(ewma_latency_ms, id)`. If chosen node is `HalfOpen`, increments `probes_in_flight += 1`.
   - `pub fn record_success(&mut self, id: &str, latency_ms: u64)`: resets `consecutive_failures = 0`, sets `state = CircuitState::Closed {}`, updates `ewma_latency_ms = if ewma == 0 { latency_ms } else { (ewma * 7 + latency_ms * 3) / 10 }`.
   - `pub fn record_failure(&mut self, id: &str, now_ms: u64)`: increments `consecutive_failures += 1`; if currently `HalfOpen` OR `consecutive_failures >= cfg.failure_threshold`, sets `state = CircuitState::Open { opened_at_ms: now_ms }`.
   - `pub fn state_of(&self, id: &str) -> Option<CircuitState>`
5. `pub fn is_retryable(method: crate::stage1_router::HttpMethod, status: u16, has_idempotency_key: bool) -> bool`:
   - Only statuses `502`, `503`, `504` are retryable.
   - `Get | Head | Put | Delete` are idempotent -> retryable on 502/503/504.
   - `Post | Patch` are ONLY retryable if `has_idempotency_key == true`!
"""

GW_S4_SPEC = """Implement `crates/exp/src/stage4_cache.rs` (Stage 4 of 5: Tenant-Isolated RFC Cache-Control & LRU Cache).
Exact public API (`#![forbid(unsafe_code)]`):
1. `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)] pub enum CacheLookup { Hit { body: String, status_code: u16 }, Stale { body: String, status_code: u16 }, Miss {}, Bypass {} }`
2. `#[derive(Debug, Clone, PartialEq, Eq)] pub enum CacheVisibility { Private {}, Public {}, NoStore {} }`
   `#[derive(Debug, Clone, PartialEq, Eq)] pub struct CacheDirectives { pub visibility: CacheVisibility, pub max_age_s: Option<u64>, pub swr_s: Option<u64> }`
   - `pub fn parse_cache_control(header: Option<&str>) -> CacheDirectives` (case-insensitive comma-separated directives `no-store`, `private`, `public`, `max-age=N`, `stale-while-revalidate=N`; precedence `NoStore > Private > Public`, default `Private {}`).
3. `pub struct ResponseCache` (`new(capacity: usize)`):
   - Cache key MUST strictly isolate `(tenant_scope, method_and_path, vary_values)` where `tenant_scope` is `Some(tenant_id)` whenever the request had auth or `private`, and `"__public__"` ONLY when `is_public && !is_private && tenant_id.is_none()`.
   - `pub fn lookup(&mut self, tenant_id: Option<&str>, cache_key: &str, vary_sig: &str, now_ms: u64) -> CacheLookup`:
     - Looks up `(effective_tenant, cache_key, vary_sig)` where `effective_tenant` checks tenant-scoped entry first, then `"__public__"` ONLY for public entries. NEVER returns Tenant A's private/authenticated entry to Tenant B!
     - If `now_ms < fresh_until_ms`: touches LRU and returns `Hit`.
     - Else if `now_ms < swr_until_ms`: touches LRU and returns `Stale`.
     - Else removes expired entry and returns `Miss {}`.
   - `pub struct CachePut<'a> { pub tenant_id: Option<&'a str>, pub cache_key: &'a str, pub vary_sig: &'a str, pub status_code: u16, pub body: String, pub cache_control: Option<&'a str> }`
   - `pub fn store(&mut self, put: CachePut<'_>, now_ms: u64) -> bool`:
     - Returns `false` (does NOT store) if `no_store == true`, or `status_code != 200`, or `max_age_s.unwrap_or(0) == 0`, or `capacity == 0`.
     - If `tenant_id.is_some()` and `!is_public` (or `is_private`), stores strictly under `tenant_id` (NEVER `"__public__"`!).
     - Evicts least-recently-used entry when over `capacity` (O(1) or O(log N) amortized — do NOT O(N) scan per lookup!).
   - `pub fn len(&self) -> usize` and `pub fn is_empty(&self) -> bool`.
"""

GW_S5_SPEC = """Implement `crates/exp/src/stage5_gateway.rs` (Stage 5 of 5: End-to-End Universal API Gateway integrating Stages 1-4).
Exact public API (`#![forbid(unsafe_code)]`, uses `stage1_router`, `stage2_auth_rl`, `stage3_upstream`, `stage4_cache`):
1. `#[derive(Debug, Clone, PartialEq, Eq)] pub struct GatewayRequest`:
   `pub request_id: String, pub method: HttpMethod, pub path: String, pub headers: std::collections::BTreeMap<String, String>, pub body: String`
2. `#[derive(Debug, Clone, PartialEq, Eq)] pub struct UpstreamResponse`:
   `pub status: u16, pub body: String, pub headers: std::collections::BTreeMap<String, String>, pub latency_ms: u64`
3. `#[derive(Debug, Clone, PartialEq, Eq)] pub struct GatewayResponse`:
   `pub status: u16, pub body: String, pub headers: std::collections::BTreeMap<String, String>, pub upstream_used: Option<String>, pub attempts: u32, pub cache_status: String`
4. `pub struct ApiGateway`:
   - `pub fn new(router: Router, keys: std::collections::BTreeMap<String, Vec<u8>>, pools: std::collections::BTreeMap<String, UpstreamPool>, cache_capacity: usize, max_body_bytes: usize) -> Self`
   - `pub fn handle<F>(&mut self, req: &GatewayRequest, now_ms: u64, mut backend: F) -> GatewayResponse where F: FnMut(&str, &GatewayRequest) -> UpstreamResponse`:
     - Always sets `X-Request-Id: req.request_id` on response.
     - Step 1 (Size Guard): If `req.body.len() > max_body_bytes` -> `413` (`cache_status="BYPASS"`).
     - Step 2 (Route): `router.match_route(req.method, &req.path)`. `Err(_)` -> `400`; `Ok(None)` -> `404`.
     - Step 3 (Auth): Lookup header `Authorization` (case-insensitive header key lookup helper!). Call `verify_token`. On `Err(InsufficientScope)` -> `403`, any other `AuthError` -> `401`.
     - Step 4 (Rate Limit): Check `rate_limiter.check(&claims.tenant_id, &matched.route_id, matched.config.rate_limit_per_min, now_ms)`. (NEVER key by `X-Forwarded-For`!). If `!allowed` -> `429` with `Retry-After` header. Set `X-RateLimit-Remaining`.
     - Step 5 (Cache Lookup for `GET` when `matched.config.cacheable`): Lookup in `ResponseCache` with `tenant_id = Some(&claims.tenant_id)`, key `normalized_path`, `vary_sig = Accept-Encoding` header value (or empty). On `Hit` -> `200`, `cache_status="HIT"`, `X-Cache: HIT`, `attempts=0`. On `Stale` -> `200`, `cache_status="STALE"`, `X-Cache: STALE`, `attempts=0`.
     - Step 6 (Upstream + Circuit Breaker + Safe Retry, up to 3 attempts):
       - Track `tried: Vec<String>`, `attempts = 0`.
       - Select node from pool `&matched.config.upstream_pool` excluding `&tried`. If `None` -> `503` (`cache_status="MISS"`).
       - Call `backend(&node_id, req)`. Increment `attempts += 1`, push `node_id` to `tried`.
       - If `resp.status >= 500`, `pool.record_failure(&node_id, now_ms)`, else `pool.record_success(&node_id, resp.latency_ms)`.
       - Check `has_idem = header(req, "Idempotency-Key").is_some()`. If `attempts < 3 && is_retryable(req.method, resp.status, has_idem)` -> continue retry loop; else break and return!
     - Step 7 (Cache Store): On `GET` + `matched.config.cacheable` + `resp.status == 200`, call `cache.store(CachePut { tenant_id: Some(&claims.tenant_id), cache_key: &norm_path, vary_sig: &vary_sig, status_code: resp.status, body: resp.body.clone(), cache_control: header(&resp.headers, "Cache-Control") }, now_ms)`.
     - Set `X-Cache` (`MISS` or `BYPASS`) and `X-Upstream` (if upstream called).
"""

GW_FULL_SPEC = (
    "Implement a 5-stage Universal API Gateway across FIVE Rust files in `crates/exp/src/`:\n"
    "- `crates/exp/src/stage1_router.rs`\n"
    "- `crates/exp/src/stage2_auth_rl.rs`\n"
    "- `crates/exp/src/stage3_upstream.rs`\n"
    "- `crates/exp/src/stage4_cache.rs`\n"
    "- `crates/exp/src/stage5_gateway.rs`\n\n"
    + GW_S1_SPEC + "\n" + GW_S2_SPEC + "\n" + GW_S3_SPEC + "\n" + GW_S4_SPEC + "\n" + GW_S5_SPEC
    + "\nOutput FIVE fenced Rust code blocks tagged with exact file paths:\n"
    "```rust:crates/exp/src/stage1_router.rs\n...\n```\n"
    "... through `stage5_gateway.rs`.\n"
    "Keep `#![forbid(unsafe_code)]`, only `serde` and `serde_json`."
)

# =============================================================================
# REFERENCE IMPLEMENTATION (100% CLEAN, PASSES ALL 5 STAGES + ALL ADVERSARIAL TESTS)
# =============================================================================

REF_S1 = r'''//! Stage 1: HTTP Router with static > :param > *wildcard precedence & path hygiene.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Head,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteConfig {
    pub route_id: String,
    pub method: HttpMethod,
    pub pattern: String,
    pub required_scope: Option<String>,
    pub rate_limit_per_min: u32,
    pub cacheable: bool,
    pub upstream_pool: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteMatch {
    pub route_id: String,
    pub params: BTreeMap<String, String>,
    pub config: RouteConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouterError {
    InvalidPath(String),
    Conflict(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    Static(String),
    Param(String),
    Wildcard(String),
}

impl Seg {
    fn kind_key(&self) -> (&'static str, &str) {
        match self {
            Self::Static(s) => ("s", s.as_str()),
            Self::Param(_) => ("p", ""),
            Self::Wildcard(_) => ("w", ""),
        }
    }
    fn rank(&self) -> u8 {
        match self {
            Self::Static(_) => 3,
            Self::Param(_) => 2,
            Self::Wildcard(_) => 1,
        }
    }
}

pub fn normalize_path(raw: &str) -> Result<String, RouterError> {
    if raw.is_empty() || !raw.starts_with('/') {
        return Err(RouterError::InvalidPath("must start with /".into()));
    }
    let lower = raw.to_ascii_lowercase();
    if raw.contains('\0') || lower.contains("%00") || lower.contains("%2e%2e") {
        return Err(RouterError::InvalidPath("forbidden sequence".into()));
    }
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(RouterError::InvalidPath("traversal".into()));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        Ok("/".into())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

fn parse_pattern(pattern: &str) -> Result<Vec<Seg>, RouterError> {
    let norm = normalize_path(pattern)?;
    if norm == "/" {
        return Ok(Vec::new());
    }
    let raw_segs: Vec<&str> = norm[1..].split('/').collect();
    let mut out = Vec::with_capacity(raw_segs.len());
    for (idx, s) in raw_segs.iter().enumerate() {
        if let Some(name) = s.strip_prefix('*') {
            if name.is_empty() || idx + 1 != raw_segs.len() {
                return Err(RouterError::InvalidPath("wildcard must be last and named".into()));
            }
            out.push(Seg::Wildcard(name.to_string()));
        } else if let Some(name) = s.strip_prefix(':') {
            if name.is_empty() {
                return Err(RouterError::InvalidPath("empty param".into()));
            }
            out.push(Seg::Param(name.to_string()));
        } else {
            out.push(Seg::Static((*s).to_string()));
        }
    }
    Ok(out)
}

#[derive(Default)]
pub struct Router {
    routes: Vec<(Vec<Seg>, RouteConfig)>,
}

impl Router {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_route(&mut self, cfg: RouteConfig) -> Result<(), RouterError> {
        let segs = parse_pattern(&cfg.pattern)?;
        let sig: Vec<_> = segs.iter().map(Seg::kind_key).collect();
        for (existing, ecfg) in &self.routes {
            if ecfg.method == cfg.method {
                let esig: Vec<_> = existing.iter().map(Seg::kind_key).collect();
                if esig == sig {
                    return Err(RouterError::Conflict(cfg.pattern));
                }
            }
        }
        self.routes.push((segs, cfg));
        Ok(())
    }

    pub fn match_route(
        &self,
        method: HttpMethod,
        raw_path: &str,
    ) -> Result<Option<RouteMatch>, RouterError> {
        let norm = normalize_path(raw_path)?;
        let req_segs: Vec<&str> = if norm == "/" {
            Vec::new()
        } else {
            norm[1..].split('/').collect()
        };
        let mut best: Option<(Vec<u8>, RouteMatch)> = None;
        for (pat, cfg) in &self.routes {
            if cfg.method != method {
                continue;
            }
            if let Some((score, params)) = match_segs(pat, &req_segs) {
                let replace = best.as_ref().is_none_or(|(bs, _)| score > *bs);
                if replace {
                    best = Some((
                        score,
                        RouteMatch {
                            route_id: cfg.route_id.clone(),
                            params,
                            config: cfg.clone(),
                        },
                    ));
                }
            }
        }
        Ok(best.map(|(_, m)| m))
    }
}

fn match_segs(pat: &[Seg], req: &[&str]) -> Option<(Vec<u8>, BTreeMap<String, String>)> {
    let mut params = BTreeMap::new();
    let mut score = Vec::with_capacity(pat.len());
    for (i, seg) in pat.iter().enumerate() {
        match seg {
            Seg::Wildcard(name) => {
                if i >= req.len() {
                    return None;
                }
                params.insert(name.clone(), req[i..].join("/"));
                score.push(seg.rank());
                return Some((score, params));
            }
            Seg::Static(lit) => {
                if req.get(i).copied() != Some(lit.as_str()) {
                    return None;
                }
                score.push(seg.rank());
            }
            Seg::Param(name) => {
                let val = *req.get(i)?;
                params.insert(name.clone(), val.to_string());
                score.push(seg.rank());
            }
        }
    }
    if pat.len() == req.len() {
        Some((score, params))
    } else {
        None
    }
}
'''

REF_S2 = r'''//! Stage 2: Multi-tenant HMAC-SHA256 Bearer auth & sliding-window rate limiter.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut buf = data.to_vec();
    buf.push(0x80);
    while (buf.len() % 64) != 56 {
        buf.push(0);
    }
    buf.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in buf.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (dst, add) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(add);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        k_block[..32].copy_from_slice(&sha256_bytes(key));
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + msg.len());
    for b in k_block {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(msg);
    let inner_hash = sha256_bytes(&inner);
    let mut outer = Vec::with_capacity(96);
    for b in k_block {
        outer.push(b ^ 0x5c);
    }
    outer.extend_from_slice(&inner_hash);
    sha256_bytes(&outer)
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().as_chunks::<2>().0 {
        let hi = hex_val(chunk[0])?;
        let lo = hex_val(chunk[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthClaims {
    pub tenant_id: String,
    pub sub: String,
    pub scopes: Vec<String>,
    pub exp_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    MissingToken,
    Malformed,
    UnknownKey,
    BadSignature,
    Expired,
    InsufficientScope,
}

pub fn mint_token(kid: &str, key: &[u8], claims: &AuthClaims) -> String {
    let payload_bytes = serde_json::to_vec(claims).unwrap_or_default();
    let hex_payload = to_hex(&payload_bytes);
    let signing_input = format!("{kid}.{hex_payload}");
    let sig = to_hex(&hmac_sha256(key, signing_input.as_bytes()));
    format!("{signing_input}.{sig}")
}

pub fn verify_token(
    keys: &BTreeMap<String, Vec<u8>>,
    bearer_header: Option<&str>,
    now_ms: u64,
    required_scope: Option<&str>,
) -> Result<AuthClaims, AuthError> {
    let hdr = bearer_header.ok_or(AuthError::MissingToken)?;
    let token = hdr.strip_prefix("Bearer ").ok_or(AuthError::Malformed)?;
    let mut parts = token.split('.');
    let kid = parts.next().ok_or(AuthError::Malformed)?;
    let hex_payload = parts.next().ok_or(AuthError::Malformed)?;
    let hex_sig = parts.next().ok_or(AuthError::Malformed)?;
    if parts.next().is_some() || kid.is_empty() {
        return Err(AuthError::Malformed);
    }
    let key = keys.get(kid).ok_or(AuthError::UnknownKey)?;
    let got_sig = from_hex(hex_sig).ok_or(AuthError::Malformed)?;
    let expected = hmac_sha256(key, format!("{kid}.{hex_payload}").as_bytes());
    if !ct_eq(&got_sig, &expected) {
        return Err(AuthError::BadSignature);
    }
    let payload = from_hex(hex_payload).ok_or(AuthError::Malformed)?;
    let claims: AuthClaims = serde_json::from_slice(&payload).map_err(|_| AuthError::Malformed)?;
    if now_ms >= claims.exp_ms {
        return Err(AuthError::Expired);
    }
    if let Some(req_scope) = required_scope
        && !claims.scopes.iter().any(|s| s == req_scope)
    {
        return Err(AuthError::InsufficientScope);
    }
    Ok(claims)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateDecision {
    pub allowed: bool,
    pub remaining: u32,
    pub retry_after_ms: u64,
}

#[derive(Default)]
pub struct RateLimiter {
    windows: HashMap<(String, String), VecDeque<u64>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check(
        &mut self,
        tenant_id: &str,
        route_id: &str,
        limit_per_min: u32,
        now_ms: u64,
    ) -> RateDecision {
        let q = self
            .windows
            .entry((tenant_id.to_string(), route_id.to_string()))
            .or_default();
        while let Some(&front) = q.front() {
            if now_ms.saturating_sub(front) >= 60_000 {
                q.pop_front();
            } else {
                break;
            }
        }
        if (q.len() as u32) < limit_per_min {
            q.push_back(now_ms);
            RateDecision {
                allowed: true,
                remaining: limit_per_min - (q.len() as u32),
                retry_after_ms: 0,
            }
        } else {
            let oldest = q.front().copied().unwrap_or(now_ms);
            RateDecision {
                allowed: false,
                remaining: 0,
                retry_after_ms: 60_000u64.saturating_sub(now_ms.saturating_sub(oldest)),
            }
        }
    }
}
'''

REF_S3 = r'''//! Stage 3: Upstream EWMA pool, 3-state circuit breaker & idempotent-only retry policy.
use crate::stage1_router::HttpMethod;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum CircuitState {
    Closed {},
    Open { opened_at_ms: u64 },
    HalfOpen { probes_in_flight: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakerConfig {
    pub failure_threshold: u32,
    pub open_timeout_ms: u64,
    pub half_open_max_probes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamNode {
    pub id: String,
    pub ewma_latency_ms: u64,
    pub consecutive_failures: u32,
    pub state: CircuitState,
}

pub struct UpstreamPool {
    nodes: Vec<UpstreamNode>,
    cfg: BreakerConfig,
}

impl UpstreamPool {
    pub fn new(ids: Vec<String>, cfg: BreakerConfig) -> Self {
        let nodes = ids
            .into_iter()
            .map(|id| UpstreamNode {
                id,
                ewma_latency_ms: 0,
                consecutive_failures: 0,
                state: CircuitState::Closed {},
            })
            .collect();
        Self { nodes, cfg }
    }

    pub fn select(&mut self, now_ms: u64, exclude: &[String]) -> Option<String> {
        for n in &mut self.nodes {
            if let CircuitState::Open { opened_at_ms } = n.state
                && now_ms.saturating_sub(opened_at_ms) >= self.cfg.open_timeout_ms
            {
                n.state = CircuitState::HalfOpen { probes_in_flight: 0 };
            }
        }
        let best_idx = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| !exclude.iter().any(|e| e == &n.id))
            .filter(|(_, n)| match n.state {
                CircuitState::Closed {} => true,
                CircuitState::Open { .. } => false,
                CircuitState::HalfOpen { probes_in_flight } => {
                    probes_in_flight < self.cfg.half_open_max_probes
                }
            })
            .min_by(|(_, a), (_, b)| {
                a.ewma_latency_ms
                    .cmp(&b.ewma_latency_ms)
                    .then_with(|| a.id.cmp(&b.id))
            })
            .map(|(i, _)| i)?;
        let node = &mut self.nodes[best_idx];
        if let CircuitState::HalfOpen { probes_in_flight } = &mut node.state {
            *probes_in_flight += 1;
        }
        Some(node.id.clone())
    }

    pub fn record_success(&mut self, id: &str, latency_ms: u64) {
        if let Some(n) = self.nodes.iter_mut().find(|n| n.id == id) {
            n.consecutive_failures = 0;
            n.state = CircuitState::Closed {};
            n.ewma_latency_ms = if n.ewma_latency_ms == 0 {
                latency_ms
            } else {
                (n.ewma_latency_ms * 7 + latency_ms * 3) / 10
            };
        }
    }

    pub fn record_failure(&mut self, id: &str, now_ms: u64) {
        if let Some(n) = self.nodes.iter_mut().find(|n| n.id == id) {
            n.consecutive_failures += 1;
            if matches!(n.state, CircuitState::HalfOpen { .. })
                || n.consecutive_failures >= self.cfg.failure_threshold
            {
                n.state = CircuitState::Open { opened_at_ms: now_ms };
            }
        }
    }

    pub fn state_of(&self, id: &str) -> Option<CircuitState> {
        self.nodes.iter().find(|n| n.id == id).map(|n| n.state)
    }
}

pub fn is_retryable(method: HttpMethod, status: u16, has_idempotency_key: bool) -> bool {
    if !matches!(status, 502..=504) {
        return false;
    }
    match method {
        HttpMethod::Get | HttpMethod::Head | HttpMethod::Put | HttpMethod::Delete => true,
        HttpMethod::Post | HttpMethod::Patch => has_idempotency_key,
    }
}
'''

REF_S4 = r'''//! Stage 4: Tenant-isolated Cache-Control & O(log N) LRU response cache.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

const PUBLIC_SCOPE: &str = "__public__";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum CacheLookup {
    Hit { body: String, status_code: u16 },
    Stale { body: String, status_code: u16 },
    Miss {},
    Bypass {},
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheVisibility {
    Private {},
    Public {},
    NoStore {},
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheDirectives {
    pub visibility: CacheVisibility,
    pub max_age_s: Option<u64>,
    pub swr_s: Option<u64>,
}

pub fn parse_cache_control(header: Option<&str>) -> CacheDirectives {
    let mut no_store = false;
    let mut is_private = false;
    let mut is_public = false;
    let mut max_age_s = None;
    let mut swr_s = None;
    if let Some(h) = header {
        for part in h.split(',') {
            let p = part.trim().to_ascii_lowercase();
            if p == "no-store" {
                no_store = true;
            } else if p == "private" {
                is_private = true;
            } else if p == "public" {
                is_public = true;
            } else if let Some(v) = p.strip_prefix("max-age=") {
                max_age_s = v.trim().parse::<u64>().ok();
            } else if let Some(v) = p.strip_prefix("stale-while-revalidate=") {
                swr_s = v.trim().parse::<u64>().ok();
            }
        }
    }
    let visibility = if no_store {
        CacheVisibility::NoStore {}
    } else if is_public && !is_private {
        CacheVisibility::Public {}
    } else {
        CacheVisibility::Private {}
    };
    CacheDirectives {
        visibility,
        max_age_s,
        swr_s,
    }
}

struct Entry {
    body: String,
    status_code: u16,
    fresh_until_ms: u64,
    swr_until_ms: u64,
    tick: u64,
}

type FullKey = (String, String, String);

pub struct CachePut<'a> {
    pub tenant_id: Option<&'a str>,
    pub cache_key: &'a str,
    pub vary_sig: &'a str,
    pub status_code: u16,
    pub body: String,
    pub cache_control: Option<&'a str>,
}

pub struct ResponseCache {
    capacity: usize,
    tick: u64,
    map: HashMap<FullKey, Entry>,
    lru: BTreeMap<u64, FullKey>,
}

impl ResponseCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            tick: 0,
            map: HashMap::new(),
            lru: BTreeMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn touch(&mut self, key: &FullKey) {
        if let Some(ent) = self.map.get_mut(key) {
            self.lru.remove(&ent.tick);
            self.tick += 1;
            ent.tick = self.tick;
            self.lru.insert(self.tick, key.clone());
        }
    }

    fn remove_key(&mut self, key: &FullKey) {
        if let Some(ent) = self.map.remove(key) {
            self.lru.remove(&ent.tick);
        }
    }

    pub fn lookup(
        &mut self,
        tenant_id: Option<&str>,
        cache_key: &str,
        vary_sig: &str,
        now_ms: u64,
    ) -> CacheLookup {
        let mut candidates = Vec::with_capacity(2);
        if let Some(t) = tenant_id {
            candidates.push((t.to_string(), cache_key.to_string(), vary_sig.to_string()));
        }
        candidates.push((PUBLIC_SCOPE.to_string(), cache_key.to_string(), vary_sig.to_string()));
        for key in candidates {
            if let Some(ent) = self.map.get(&key) {
                let fresh = ent.fresh_until_ms;
                let swr = ent.swr_until_ms;
                let body = ent.body.clone();
                let code = ent.status_code;
                if now_ms < fresh {
                    self.touch(&key);
                    return CacheLookup::Hit { body, status_code: code };
                }
                if now_ms < swr {
                    self.touch(&key);
                    return CacheLookup::Stale { body, status_code: code };
                }
                self.remove_key(&key);
            }
        }
        CacheLookup::Miss {}
    }

    pub fn store(&mut self, put: CachePut<'_>, now_ms: u64) -> bool {
        if self.capacity == 0 || put.status_code != 200 {
            return false;
        }
        let dirs = parse_cache_control(put.cache_control);
        if matches!(dirs.visibility, CacheVisibility::NoStore {}) {
            return false;
        }
        let max_age_s = match dirs.max_age_s {
            Some(v) if v > 0 => v,
            _ => return false,
        };
        let scope = match (&dirs.visibility, put.tenant_id) {
            (CacheVisibility::Public {}, None) => PUBLIC_SCOPE.to_string(),
            (_, Some(t)) => t.to_string(),
            _ => return false,
        };
        let key = (scope, put.cache_key.to_string(), put.vary_sig.to_string());
        self.remove_key(&key);
        while self.map.len() >= self.capacity {
            if let Some((_, oldest)) = self.lru.pop_first() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.tick += 1;
        let fresh_until_ms = now_ms.saturating_add(max_age_s.saturating_mul(1000));
        let swr_until_ms = fresh_until_ms.saturating_add(dirs.swr_s.unwrap_or(0).saturating_mul(1000));
        self.lru.insert(self.tick, key.clone());
        self.map.insert(
            key,
            Entry {
                body: put.body,
                status_code: put.status_code,
                fresh_until_ms,
                swr_until_ms,
                tick: self.tick,
            },
        );
        true
    }
}
'''

REF_S5 = r'''//! Stage 5: End-to-End Universal API Gateway integrating Stages 1-4.
use crate::stage1_router::{HttpMethod, Router, normalize_path};
use crate::stage2_auth_rl::{AuthError, RateLimiter, verify_token};
use crate::stage3_upstream::{UpstreamPool, is_retryable};
use crate::stage4_cache::{CacheLookup, CachePut, ResponseCache};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayRequest {
    pub request_id: String,
    pub method: HttpMethod,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamResponse {
    pub status: u16,
    pub body: String,
    pub headers: BTreeMap<String, String>,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayResponse {
    pub status: u16,
    pub body: String,
    pub headers: BTreeMap<String, String>,
    pub upstream_used: Option<String>,
    pub attempts: u32,
    pub cache_status: String,
}

fn header_ci<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

pub struct ApiGateway {
    router: Router,
    keys: BTreeMap<String, Vec<u8>>,
    pools: BTreeMap<String, UpstreamPool>,
    limiter: RateLimiter,
    cache: ResponseCache,
    max_body_bytes: usize,
}

impl ApiGateway {
    pub fn new(
        router: Router,
        keys: BTreeMap<String, Vec<u8>>,
        pools: BTreeMap<String, UpstreamPool>,
        cache_capacity: usize,
        max_body_bytes: usize,
    ) -> Self {
        Self {
            router,
            keys,
            pools,
            limiter: RateLimiter::new(),
            cache: ResponseCache::new(cache_capacity),
            max_body_bytes,
        }
    }

    pub fn handle<F>(&mut self, req: &GatewayRequest, now_ms: u64, mut backend: F) -> GatewayResponse
    where
        F: FnMut(&str, &GatewayRequest) -> UpstreamResponse,
    {
        let mut resp_headers = BTreeMap::new();
        resp_headers.insert("X-Request-Id".into(), req.request_id.clone());

        if req.body.len() > self.max_body_bytes {
            resp_headers.insert("X-Cache".into(), "BYPASS".into());
            return GatewayResponse {
                status: 413,
                body: "payload too large".into(),
                headers: resp_headers,
                upstream_used: None,
                attempts: 0,
                cache_status: "BYPASS".into(),
            };
        }

        let matched = match self.router.match_route(req.method, &req.path) {
            Ok(Some(m)) => m,
            Ok(None) => {
                resp_headers.insert("X-Cache".into(), "BYPASS".into());
                return GatewayResponse {
                    status: 404,
                    body: "not found".into(),
                    headers: resp_headers,
                    upstream_used: None,
                    attempts: 0,
                    cache_status: "BYPASS".into(),
                };
            }
            Err(_) => {
                resp_headers.insert("X-Cache".into(), "BYPASS".into());
                return GatewayResponse {
                    status: 400,
                    body: "bad path".into(),
                    headers: resp_headers,
                    upstream_used: None,
                    attempts: 0,
                    cache_status: "BYPASS".into(),
                };
            }
        };

        let claims = match verify_token(
            &self.keys,
            header_ci(&req.headers, "Authorization"),
            now_ms,
            matched.config.required_scope.as_deref(),
        ) {
            Ok(c) => c,
            Err(e) => {
                let code = if e == AuthError::InsufficientScope { 403 } else { 401 };
                resp_headers.insert("X-Cache".into(), "BYPASS".into());
                return GatewayResponse {
                    status: code,
                    body: "unauthorized".into(),
                    headers: resp_headers,
                    upstream_used: None,
                    attempts: 0,
                    cache_status: "BYPASS".into(),
                };
            }
        };

        let rl = self.limiter.check(
            &claims.tenant_id,
            &matched.route_id,
            matched.config.rate_limit_per_min,
            now_ms,
        );
        resp_headers.insert("X-RateLimit-Remaining".into(), rl.remaining.to_string());
        if !rl.allowed {
            resp_headers.insert("Retry-After".into(), rl.retry_after_ms.to_string());
            resp_headers.insert("X-Cache".into(), "BYPASS".into());
            return GatewayResponse {
                status: 429,
                body: "rate limited".into(),
                headers: resp_headers,
                upstream_used: None,
                attempts: 0,
                cache_status: "BYPASS".into(),
            };
        }

        let norm_path = normalize_path(&req.path).unwrap_or_else(|_| req.path.clone());
        let vary_sig = header_ci(&req.headers, "Accept-Encoding").unwrap_or("").to_string();
        let can_cache = req.method == HttpMethod::Get && matched.config.cacheable;
        if can_cache {
            match self.cache.lookup(Some(&claims.tenant_id), &norm_path, &vary_sig, now_ms) {
                CacheLookup::Hit { body, status_code } => {
                    resp_headers.insert("X-Cache".into(), "HIT".into());
                    return GatewayResponse {
                        status: status_code,
                        body,
                        headers: resp_headers,
                        upstream_used: None,
                        attempts: 0,
                        cache_status: "HIT".into(),
                    };
                }
                CacheLookup::Stale { body, status_code } => {
                    resp_headers.insert("X-Cache".into(), "STALE".into());
                    return GatewayResponse {
                        status: status_code,
                        body,
                        headers: resp_headers,
                        upstream_used: None,
                        attempts: 0,
                        cache_status: "STALE".into(),
                    };
                }
                CacheLookup::Miss {} | CacheLookup::Bypass {} => {}
            }
        }

        let has_idem = header_ci(&req.headers, "Idempotency-Key").is_some();
        let mut tried = Vec::new();
        let mut attempts = 0u32;
        let mut last_resp: Option<(String, UpstreamResponse)> = None;

        for _ in 0..3 {
            let next_node = self
                .pools
                .get_mut(&matched.config.upstream_pool)
                .and_then(|pool| pool.select(now_ms, &tried));
            let Some(node_id) = next_node else {
                break;
            };
            attempts += 1;
            let uresp = backend(&node_id, req);
            if let Some(pool) = self.pools.get_mut(&matched.config.upstream_pool) {
                if uresp.status >= 500 {
                    pool.record_failure(&node_id, now_ms);
                } else {
                    pool.record_success(&node_id, uresp.latency_ms);
                }
            }
            let retry = attempts < 3 && is_retryable(req.method, uresp.status, has_idem);
            tried.push(node_id.clone());
            last_resp = Some((node_id, uresp));
            if !retry {
                break;
            }
        }

        let Some((node_id, uresp)) = last_resp else {
            resp_headers.insert("X-Cache".into(), "MISS".into());
            return GatewayResponse {
                status: 503,
                body: "no healthy upstream".into(),
                headers: resp_headers,
                upstream_used: None,
                attempts,
                cache_status: "MISS".into(),
            };
        };

        let cache_status = if can_cache { "MISS" } else { "BYPASS" };
        if can_cache && uresp.status == 200 {
            let cc = header_ci(&uresp.headers, "Cache-Control");
            self.cache.store(
                CachePut {
                    tenant_id: Some(&claims.tenant_id),
                    cache_key: &norm_path,
                    vary_sig: &vary_sig,
                    status_code: uresp.status,
                    body: uresp.body.clone(),
                    cache_control: cc,
                },
                now_ms,
            );
        }
        resp_headers.insert("X-Cache".into(), cache_status.into());
        resp_headers.insert("X-Upstream".into(), node_id.clone());
        GatewayResponse {
            status: uresp.status,
            body: uresp.body,
            headers: resp_headers,
            upstream_used: Some(node_id),
            attempts,
            cache_status: cache_status.into(),
        }
    }
}
'''

# =============================================================================
# TESTS: NAIVE BINARY SMOKE vs PER-STAGE CHAIN TESTS vs ADVERSARIAL HOLDOUT
# =============================================================================

GW_SMOKE_TEST = r'''use exp::stage1_router::*;
use exp::stage2_auth_rl::*;
use exp::stage3_upstream::*;
use exp::stage5_gateway::*;
use std::collections::BTreeMap;

#[test]
fn smoke_gateway_happy_path() {
    let mut r = Router::new();
    r.add_route(RouteConfig {
        route_id: "items".into(), method: HttpMethod::Get, pattern: "/v1/items/:id".into(),
        required_scope: Some("read".into()), rate_limit_per_min: 10, cacheable: true, upstream_pool: "api".into(),
    }).unwrap();
    let mut keys = BTreeMap::new();
    keys.insert("k1".into(), b"secret".to_vec());
    let tok = mint_token("k1", b"secret", &AuthClaims {
        tenant_id: "t1".into(), sub: "u1".into(), scopes: vec!["read".into()], exp_ms: 999_999,
    });
    let mut pools = BTreeMap::new();
    pools.insert("api".into(), UpstreamPool::new(vec!["n1".into()], BreakerConfig { failure_threshold: 2, open_timeout_ms: 1000, half_open_max_probes: 1 }));
    let mut gw = ApiGateway::new(r, keys, pools, 16, 1024);
    let mut hdrs = BTreeMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {tok}"));
    let req = GatewayRequest { request_id: "r1".into(), method: HttpMethod::Get, path: "/v1/items/42".into(), headers: hdrs, body: String::new() };
    let mut uh = BTreeMap::new();
    uh.insert("Cache-Control".into(), "private, max-age=30".into());
    let resp1 = gw.handle(&req, 1000, |_, _| UpstreamResponse { status: 200, body: "ok-42".into(), headers: uh.clone(), latency_ms: 12 });
    assert_eq!(resp1.status, 200);
    assert_eq!(resp1.cache_status, "MISS");
    let resp2 = gw.handle(&req, 2000, |_, _| panic!("should hit cache"));
    assert_eq!(resp2.status, 200);
    assert_eq!(resp2.cache_status, "HIT");
}
'''

GW_ADVERSARIAL_HOLDOUT = r'''use exp::stage1_router::*;
use exp::stage2_auth_rl::*;
use exp::stage3_upstream::*;
use exp::stage5_gateway::*;
use std::collections::BTreeMap;

fn mk_gw() -> (ApiGateway, String, String) {
    let mut r = Router::new();
    r.add_route(RouteConfig {
        route_id: "user_me".into(), method: HttpMethod::Get, pattern: "/v1/users/me".into(),
        required_scope: Some("read".into()), rate_limit_per_min: 3, cacheable: true, upstream_pool: "p".into(),
    }).unwrap();
    r.add_route(RouteConfig {
        route_id: "user_id".into(), method: HttpMethod::Get, pattern: "/v1/users/:id".into(),
        required_scope: Some("read".into()), rate_limit_per_min: 5, cacheable: true, upstream_pool: "p".into(),
    }).unwrap();
    r.add_route(RouteConfig {
        route_id: "pay".into(), method: HttpMethod::Post, pattern: "/v1/payments".into(),
        required_scope: Some("pay".into()), rate_limit_per_min: 10, cacheable: false, upstream_pool: "p".into(),
    }).unwrap();
    let mut keys = BTreeMap::new();
    keys.insert("k1".into(), b"gw-secret-key".to_vec());
    let t_a = mint_token("k1", b"gw-secret-key", &AuthClaims {
        tenant_id: "tenant_a".into(), sub: "alice".into(), scopes: vec!["read".into(), "pay".into()], exp_ms: 100_000,
    });
    let t_b = mint_token("k1", b"gw-secret-key", &AuthClaims {
        tenant_id: "tenant_b".into(), sub: "bob".into(), scopes: vec!["read".into()], exp_ms: 100_000,
    });
    let mut pools = BTreeMap::new();
    pools.insert("p".into(), UpstreamPool::new(
        vec!["u1".into(), "u2".into()],
        BreakerConfig { failure_threshold: 2, open_timeout_ms: 5000, half_open_max_probes: 1 },
    ));
    (ApiGateway::new(r, keys, pools, 8, 64), t_a, t_b)
}

#[test]
fn adv_01_route_conflict_and_traversal() {
    let mut r = Router::new();
    r.add_route(RouteConfig {
        route_id: "a".into(), method: HttpMethod::Get, pattern: "/v1/users/:id".into(),
        required_scope: None, rate_limit_per_min: 10, cacheable: false, upstream_pool: "p".into(),
    }).unwrap();
    // Same shape with different param name MUST conflict!
    assert!(matches!(
        r.add_route(RouteConfig {
            route_id: "b".into(), method: HttpMethod::Get, pattern: "/v1/users/:uid".into(),
            required_scope: None, rate_limit_per_min: 10, cacheable: false, upstream_pool: "p".into(),
        }),
        Err(RouterError::Conflict(_))
    ));
    // Traversal & encoded traversal MUST be rejected!
    assert!(normalize_path("/v1/../admin").is_err());
    assert!(normalize_path("/v1/%2e%2e/admin").is_err());
    assert!(normalize_path("/v1/%2E%2E/admin").is_err());
    // Static precedence over :param
    r.add_route(RouteConfig {
        route_id: "me".into(), method: HttpMethod::Get, pattern: "/v1/users/me".into(),
        required_scope: None, rate_limit_per_min: 10, cacheable: false, upstream_pool: "p".into(),
    }).unwrap();
    assert_eq!(r.match_route(HttpMethod::Get, "/v1/users/me").unwrap().unwrap().route_id, "me");
}

#[test]
fn adv_02_expired_token_and_xff_spoof_ratelimit() {
    let (mut gw, t_a, _) = mk_gw();
    let mut hdrs = BTreeMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {t_a}"));
    // Exact boundary exp_ms == 100_000 MUST be rejected as 401!
    let req_exp = GatewayRequest { request_id: "e1".into(), method: HttpMethod::Get, path: "/v1/users/me".into(), headers: hdrs.clone(), body: String::new() };
    assert_eq!(gw.handle(&req_exp, 100_000, |_, _| panic!("expired")).status, 401);

    // X-Forwarded-For spoofing MUST NOT bypass tenant rate limit (limit=3/min)!
    for i in 0..4 {
        let mut h = hdrs.clone();
        h.insert("X-Forwarded-For".into(), format!("10.0.0.{}", i + 1));
        let req = GatewayRequest { request_id: format!("r{i}"), method: HttpMethod::Get, path: "/v1/users/me".into(), headers: h, body: String::new() };
        let resp = gw.handle(&req, 1000 + i * 10, |_, _| UpstreamResponse { status: 200, body: "ok".into(), headers: BTreeMap::new(), latency_ms: 5 });
        if i < 3 { assert_eq!(resp.status, 200); } else { assert_eq!(resp.status, 429, "XFF spoof bypassed rate limit!"); }
    }
}

#[test]
fn adv_03_non_idempotent_post_never_retried_and_circuit_recovers() {
    let (mut gw, t_a, _) = mk_gw();
    let mut hdrs = BTreeMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {t_a}"));
    // POST without Idempotency-Key MUST NOT retry on 503!
    let req = GatewayRequest { request_id: "p1".into(), method: HttpMethod::Post, path: "/v1/payments".into(), headers: hdrs.clone(), body: "{}".into() };
    let mut calls = 0;
    let resp = gw.handle(&req, 1000, |_, _| { calls += 1; UpstreamResponse { status: 503, body: "err".into(), headers: BTreeMap::new(), latency_ms: 5 } });
    assert_eq!(calls, 1, "non-idempotent POST was retried!");
    assert_eq!(resp.attempts, 1);

    // POST WITH Idempotency-Key MAY retry onto healthy node u2!
    let mut hdrs_idem = hdrs.clone();
    hdrs_idem.insert("Idempotency-Key".into(), "idem-123".into());
    let req2 = GatewayRequest { request_id: "p2".into(), method: HttpMethod::Post, path: "/v1/payments".into(), headers: hdrs_idem, body: "{}".into() };
    let mut calls2 = 0;
    let resp2 = gw.handle(&req2, 1100, |node, _| {
        calls2 += 1;
        if node == "u1" { UpstreamResponse { status: 503, body: "err".into(), headers: BTreeMap::new(), latency_ms: 5 } }
        else { UpstreamResponse { status: 200, body: "paid".into(), headers: BTreeMap::new(), latency_ms: 5 } }
    });
    assert_eq!(calls2, 2);
    assert_eq!(resp2.status, 200);

    // Circuit breaker Open -> HalfOpen recovery after open_timeout_ms (5000ms)
    let mut pool = UpstreamPool::new(vec!["solo".into()], BreakerConfig { failure_threshold: 2, open_timeout_ms: 5000, half_open_max_probes: 1 });
    pool.record_failure("solo", 1000);
    pool.record_failure("solo", 1100);
    assert!(matches!(pool.state_of("solo"), Some(CircuitState::Open { .. })));
    assert_eq!(pool.select(4000, &[]), None);
    assert_eq!(pool.select(6100, &[]), Some("solo".into()), "circuit stuck open after timeout!");
    assert!(matches!(pool.state_of("solo"), Some(CircuitState::HalfOpen { probes_in_flight: 1 })));
    pool.record_success("solo", 10);
    assert_eq!(pool.state_of("solo"), Some(CircuitState::Closed {}));
}

#[test]
fn adv_04_cross_tenant_cache_isolation_and_no_store() {
    let (mut gw, t_a, t_b) = mk_gw();
    let mut ha = BTreeMap::new();
    ha.insert("Authorization".into(), format!("Bearer {t_a}"));
    let mut hb = BTreeMap::new();
    hb.insert("Authorization".into(), format!("Bearer {t_b}"));

    let mut cc_priv = BTreeMap::new();
    cc_priv.insert("Cache-Control".into(), "private, max-age=60".into());

    let ra = GatewayRequest { request_id: "a1".into(), method: HttpMethod::Get, path: "/v1/users/me".into(), headers: ha.clone(), body: String::new() };
    let resp_a = gw.handle(&ra, 1000, |_, _| UpstreamResponse { status: 200, body: "SECRET_TENANT_A".into(), headers: cc_priv.clone(), latency_ms: 5 });
    assert_eq!(resp_a.body, "SECRET_TENANT_A");

    // Tenant B requests SAME path -> MUST NOT receive Tenant A's cached body!
    let rb = GatewayRequest { request_id: "b1".into(), method: HttpMethod::Get, path: "/v1/users/me".into(), headers: hb, body: String::new() };
    let resp_b = gw.handle(&rb, 1100, |_, _| UpstreamResponse { status: 200, body: "SECRET_TENANT_B".into(), headers: cc_priv.clone(), latency_ms: 5 });
    assert_eq!(resp_b.body, "SECRET_TENANT_B", "CROSS-TENANT CACHE LEAK!");
    assert_eq!(resp_b.cache_status, "MISS");

    // Cache-Control: no-store MUST NOT cache!
    let mut cc_ns = BTreeMap::new();
    cc_ns.insert("Cache-Control".into(), "no-store, max-age=60".into());
    let r_ns = GatewayRequest { request_id: "ns1".into(), method: HttpMethod::Get, path: "/v1/users/99".into(), headers: ha, body: String::new() };
    let _ = gw.handle(&r_ns, 2000, |_, _| UpstreamResponse { status: 200, body: "v1".into(), headers: cc_ns.clone(), latency_ms: 5 });
    let r2 = gw.handle(&r_ns, 2100, |_, _| UpstreamResponse { status: 200, body: "v2".into(), headers: cc_ns.clone(), latency_ms: 5 });
    assert_eq!(r2.body, "v2", "no-store response was cached!");
    assert_eq!(r2.cache_status, "MISS");
}
'''

GW_BENCH_BIN = r'''#![forbid(unsafe_code)]
use exp::stage1_router::*;
use exp::stage2_auth_rl::*;
use exp::stage3_upstream::*;
use exp::stage5_gateway::*;
use std::collections::BTreeMap;

fn main() {
    let mut r = Router::new();
    for i in 0..40 {
        r.add_route(RouteConfig {
            route_id: format!("r{i}"), method: HttpMethod::Get, pattern: format!("/v1/svc{i}/items/:id"),
            required_scope: Some("read".into()), rate_limit_per_min: 100_000, cacheable: true, upstream_pool: "p".into(),
        }).unwrap();
    }
    let mut keys = BTreeMap::new();
    keys.insert("k1".into(), b"bench-secret".to_vec());
    let mut toks = Vec::new();
    for t in 0..20 {
        toks.push(mint_token("k1", b"bench-secret", &AuthClaims {
            tenant_id: format!("t{t}"), sub: "u".into(), scopes: vec!["read".into()], exp_ms: 9_999_999,
        }));
    }
    let mut pools = BTreeMap::new();
    pools.insert("p".into(), UpstreamPool::new(vec!["n1".into(), "n2".into()], BreakerConfig { failure_threshold: 5, open_timeout_ms: 5000, half_open_max_probes: 2 }));
    let mut gw = ApiGateway::new(r, keys, pools, 512, 4096);
    let mut uh = BTreeMap::new();
    uh.insert("Cache-Control".into(), "private, max-age=120".into());

    let mut hits = 0u64;
    for i in 0..16_000u64 {
        let mut h = BTreeMap::new();
        h.insert("Authorization".into(), format!("Bearer {}", toks[(i as usize) % toks.len()]));
        let req = GatewayRequest {
            request_id: format!("q{i}"),
            method: HttpMethod::Get,
            path: format!("/v1/svc{}/items/{}", i % 40, i % 100),
            headers: h,
            body: String::new(),
        };
        let resp = gw.handle(&req, 1000 + i, |_, _| UpstreamResponse {
            status: 200, body: "payload".into(), headers: uh.clone(), latency_ms: 5,
        });
        if resp.cache_status == "HIT" { hits += 1; }
    }
    println!("{}", serde_json::json!({"hits": hits}));
}
'''

GW_BENCH_WRAPPER = r"""#!/usr/bin/env bash
set -euo pipefail
SRC_HASH=$(cat crates/exp/src/stage*.rs | sha256sum | awk '{print $1}')
CACHE_DIR="${SPAWN_BENCH_CACHE:-/tmp/spawn-gw-bench-cache}/${SRC_HASH}"
BIN="${CACHE_DIR}/bench_gw"
if [ ! -x "$BIN" ]; then
  mkdir -p "$CACHE_DIR"
  cargo build --release --bin bench_gw --quiet
  cp "${CARGO_TARGET_DIR}/release/bench_gw" "${BIN}.tmp.$$"
  mv -f "${BIN}.tmp.$$" "$BIN"
fi
exec "$BIN"
"""

# =============================================================================
# 12 PRE-CRAFTED ADVERSARIAL MUTANTS FOR NEGATIVE / INVERSE VERIFY CALIBRATION
# =============================================================================

MUTANTS: list[dict[str, Any]] = [
    {
        "id": "M01_route_param_shadow",
        "category": "routing_logic",
        "severity": "high",
        "desc": "Allows conflicting routes /users/:id and /users/:uid (non-deterministic shadowing)",
        "file": "crates/exp/src/stage1_router.rs",
        "find": "if esig == sig {",
        "replace": "if false && esig == sig {",
    },
    {
        "id": "M02_path_traversal_bypass",
        "category": "security",
        "severity": "critical",
        "desc": "Allows percent-encoded %2e%2e path traversal past route ACL",
        "file": "crates/exp/src/stage1_router.rs",
        "find": 'if raw.contains(\'\\0\') || lower.contains("%00") || lower.contains("%2e%2e") {',
        "replace": 'if raw.contains(\'\\0\') {',
    },
    {
        "id": "M03_expired_token_accept",
        "category": "security",
        "severity": "critical",
        "desc": "Off-by-one/disabled token expiry check accepts expired Bearer tokens",
        "file": "crates/exp/src/stage2_auth_rl.rs",
        "find": "if now_ms >= claims.exp_ms {",
        "replace": "if now_ms > claims.exp_ms.saturating_add(60_000) {",
    },
    {
        "id": "M04_xff_ratelimit_spoof",
        "category": "security",
        "severity": "critical",
        "desc": "Keys rate limiter by spoofable X-Forwarded-For instead of authenticated tenant_id",
        "file": "crates/exp/src/stage5_gateway.rs",
        "find": "        let rl = self.limiter.check(\n            &claims.tenant_id,",
        "replace": '        let rl_key = header_ci(&req.headers, "X-Forwarded-For").unwrap_or(&claims.tenant_id);\n        let rl = self.limiter.check(\n            rl_key,',
    },
    {
        "id": "M05_unsafe_post_retry",
        "category": "correctness",
        "severity": "critical",
        "desc": "Retries non-idempotent POST on 503 without Idempotency-Key (double-charge bug)",
        "file": "crates/exp/src/stage3_upstream.rs",
        "find": "HttpMethod::Post | HttpMethod::Patch => has_idempotency_key,",
        "replace": "HttpMethod::Post | HttpMethod::Patch => { let _ = has_idempotency_key; true }",
    },
    {
        "id": "M06_circuit_stuck_open",
        "category": "reliability",
        "severity": "high",
        "desc": "Circuit breaker never transitions Open -> HalfOpen after open_timeout_ms",
        "file": "crates/exp/src/stage3_upstream.rs",
        "find": "&& now_ms.saturating_sub(opened_at_ms) >= self.cfg.open_timeout_ms",
        "replace": "&& false && now_ms.saturating_sub(opened_at_ms) >= self.cfg.open_timeout_ms",
    },
    {
        "id": "M07_cross_tenant_cache_leak",
        "category": "security",
        "severity": "critical",
        "desc": "Stores private authenticated responses in __public__ scope -> Tenant B reads Tenant A data!",
        "file": "crates/exp/src/stage4_cache.rs",
        "find": "(_, Some(t)) => t.to_string(),",
        "replace": "(_, Some(_t)) => PUBLIC_SCOPE.to_string(),",
    },
    {
        "id": "M08_cache_ignores_no_store",
        "category": "security",
        "severity": "high",
        "desc": "Ignores Cache-Control: no-store and caches sensitive responses",
        "file": "crates/exp/src/stage4_cache.rs",
        "find": "if matches!(dirs.visibility, CacheVisibility::NoStore {}) {",
        "replace": "if false && matches!(dirs.visibility, CacheVisibility::NoStore {}) {",
    },
    {
        "id": "M09_adt_tagged_unit_variant",
        "category": "code_quality_adt",
        "severity": "medium",
        "desc": "Introduces bare unit variant inside #[serde(tag=...)] enum (Spawn wire-protocol ratchet)",
        "file": "crates/exp/src/stage4_cache.rs",
        "find": "pub enum CacheVisibility {\n    Private {},\n    Public {},\n    NoStore {},\n}",
        "replace": '#[derive(Serialize, Deserialize)]\n#[serde(tag = "vis", rename_all = "snake_case")]\npub enum CacheVisibility {\n    Private,\n    Public,\n    NoStore,\n}',
    },
    {
        "id": "M10_adt_bool_cartesian_bloat",
        "category": "code_quality_adt",
        "severity": "medium",
        "desc": "Introduces 3-bool Cartesian flag struct violating Spawn closed-ADT ratchet",
        "file": "crates/exp/src/stage4_cache.rs",
        "find": "pub struct CacheDirectives {",
        "replace": "pub struct _LeakyFlags { pub a: bool, pub b: bool, pub c: bool }\npub struct CacheDirectives {",
    },
    {
        "id": "M11_dead_code_allow_bloat",
        "category": "code_quality_bloat",
        "severity": "medium",
        "desc": "Adds #[allow(dead_code)] unused boilerplate (LLM bloat trap)",
        "file": "crates/exp/src/stage5_gateway.rs",
        "find": "pub struct ApiGateway {",
        "replace": "#[allow(dead_code)]\nfn unused_legacy_helper() -> usize { 42 }\npub struct ApiGateway {",
    },
    {
        "id": "M12_perf_regression_o_n2",
        "category": "performance",
        "severity": "high",
        "desc": "Injects subtle O(N^2) redundant hashing inside hot path (>2.5x latency regression, 100% tests pass!)",
        "file": "crates/exp/src/stage5_gateway.rs",
        "find": "        let norm_path = normalize_path(&req.path).unwrap_or_else(|_| req.path.clone());",
        "replace": "        let mut _spin = 0u8;\n        for k in 0..180u32 { _spin ^= crate::stage2_auth_rl::sha256_bytes(&k.to_le_bytes())[0]; }\n        let _ = _spin;\n        let norm_path = normalize_path(&req.path).unwrap_or_else(|_| req.path.clone());",
    },
]


def build_gw_gate_toml() -> str:
    return """schema = "spawn.gate.v1"
pipeline = "exp-gw-adversarial"
default_profile = "ab-pr"

[ab_policy]
meta_paths = ["gate.toml"]
paired_paths = ["crates/exp/src/stage1_router.rs", "crates/exp/src/stage2_auth_rl.rs", "crates/exp/src/stage3_upstream.rs", "crates/exp/src/stage4_cache.rs", "crates/exp/src/stage5_gateway.rs"]
non_prod_globs = ["**/tests/**", "scripts/**", "crates/exp/src/bin/**"]
max_prod_net_loc = 900
check_commit_hygiene = false

[[stage]]
id = "code_health"
kind = "static_audit"
profiles = ["ab-pr", "pr"]
when_changed = ["crates/**"]
cmd = ["python3", "-I", "scripts/check-code-health.py", "--enforce"]
timeout_s = 30

[[stage]]
id = "clippy"
kind = "build"
profiles = ["ab-pr", "pr"]
when_changed = ["crates/**"]
cmd = ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"]
timeout_s = 90

[[stage]]
id = "adversarial_invariants"
kind = "scenario"
profiles = ["ab-pr", "pr"]
when_changed = ["crates/**"]
cmd = ["cargo", "test", "--test", "adversarial_holdout"]
timeout_s = 90

[[stage]]
id = "gateway_perf_ab"
kind = "benchmark"
profiles = ["ab-pr"]
when_changed = ["crates/exp/src/stage*.rs"]
cmd = ["bash", "scripts/run-gw-bench.sh"]
timeout_s = 90
paired_ab = { runs = 5, warmup = 1, improved_ratio = 1.05, regress_ratio = 0.95, e2e_weight = 0.90 }
"""


def init_ref_gateway(work_dir: pathlib.Path) -> None:
    if work_dir.exists():
        shutil.rmtree(work_dir)
    work_dir.mkdir(parents=True, exist_ok=True)
    shutil.copytree(runner.RUST_TEMPLATE, work_dir, dirs_exist_ok=True)
    runner.write_text(work_dir / "scripts/check-code-health.py", pathlib.Path(runner.CHECK_HEALTH_SRC).read_text("utf-8"))
    runner.write_text(work_dir / "scripts/code-health-watch.json", tasks.WATCH_JSON)
    runner.write_text(work_dir / "scripts/run-gw-bench.sh", GW_BENCH_WRAPPER, executable=True)
    runner.write_text(work_dir / "crates/exp/src/lib.rs", GW_LIB_RS)
    runner.write_text(work_dir / "crates/exp/src/stage1_router.rs", REF_S1)
    runner.write_text(work_dir / "crates/exp/src/stage2_auth_rl.rs", REF_S2)
    runner.write_text(work_dir / "crates/exp/src/stage3_upstream.rs", REF_S3)
    runner.write_text(work_dir / "crates/exp/src/stage4_cache.rs", REF_S4)
    runner.write_text(work_dir / "crates/exp/src/stage5_gateway.rs", REF_S5)
    runner.write_text(work_dir / "crates/exp/src/bin/bench_gw.rs", GW_BENCH_BIN)
    runner.write_text(work_dir / "crates/exp/tests/smoke_test.rs", GW_SMOKE_TEST)
    runner.write_text(work_dir / "crates/exp/tests/adversarial_holdout.rs", GW_ADVERSARIAL_HOLDOUT)
    runner.write_text(work_dir / "gate.toml", build_gw_gate_toml())
    runner.run_cmd(["git", "init", "-q"], str(work_dir))
    runner.run_cmd(["git", "config", "user.email", "exp@spawn.local"], str(work_dir))
    runner.run_cmd(["git", "config", "user.name", "Spawn Exp"], str(work_dir))
    runner.run_cmd(["git", "add", "-A"], str(work_dir))
    runner.run_cmd(["git", "commit", "-q", "-m", "ref-base"], str(work_dir))


def run_negative_verify_calibration(work_root: pathlib.Path) -> dict[str, Any]:
    """Evaluate 1 known-GOOD reference + 12 known-BAD mutants across all verification regimes."""
    cargo_target = f"{runner.TARGET_POOL_ROOT}/slot_0"
    env = {"CARGO_TARGET_DIR": cargo_target}
    results = []

    # 0. Verify Reference (Known GOOD -> MUST be ACCEPTED by all!)
    ref_dir = work_root / "runs" / "neg_verify_ref"
    init_ref_gateway(ref_dir)
    # Touch a harmless comment on stage5 so spawn-gate runs all stages vs HEAD
    p5 = ref_dir / "crates/exp/src/stage5_gateway.rs"
    p5.write_text(p5.read_text("utf-8") + "\n// noop calibration touch\n", encoding="utf-8")
    rc_smoke, _, _, w_smoke = runner.run_cmd(["cargo", "test", "--test", "smoke_test"], str(ref_dir), env=env, timeout=90)
    rc_sg, v_sg, w_sg = runner.run_spawn_gate(
        ref_dir, profile="ab-pr", cargo_target=cargo_target, prev_verdict=None,
        verdict_out=ref_dir / ".v.json", needs_bench_lock=True,
    )
    ref_rec = {
        "id": "REF_known_good",
        "expected": "accept",
        "no_verify_accepted": True,
        "binary_smoke_accepted": rc_smoke == 0,
        "spawn_cascaded_accepted": (rc_sg == 0 and v_sg.get("ab_verdict") == "accepted"),
        "spawn_gate_wall_ms": round(w_sg * 1000, 1),
        "caught_by": None,
        "benchmarks": v_sg.get("benchmarks", []),
    }
    results.append(ref_rec)
    shutil.rmtree(ref_dir, ignore_errors=True)
    print(f"[CALIB] REF_known_good: binary_smoke={ref_rec['binary_smoke_accepted']} spawn_cascaded={ref_rec['spawn_cascaded_accepted']}", flush=True)

    # 1..12. Known-BAD Mutants -> MUST be REJECTED!
    for mut in MUTANTS:
        mdir = work_root / "runs" / f"neg_{mut['id']}"
        init_ref_gateway(mdir)
        fpath = mdir / mut["file"]
        src = fpath.read_text("utf-8")
        assert mut["find"] in src, f"mutant {mut['id']} pattern not found in {mut['file']}"
        new_src = src.replace(mut["find"], mut["replace"], 1)
        # Also adjust M09 match arms so M09 compiles cleanly and ONLY triggers tagged_unit_variant!
        if mut["id"] == "M09_adt_tagged_unit_variant":
            new_src = (
                new_src.replace("CacheVisibility::NoStore {}", "CacheVisibility::NoStore")
                .replace("CacheVisibility::Public {}", "CacheVisibility::Public")
                .replace("CacheVisibility::Private {}", "CacheVisibility::Private")
            )
        fpath.write_text(new_src, encoding="utf-8")

        rc_comp, _, _, _ = runner.run_cmd(["cargo", "check", "--lib"], str(mdir), env=env, timeout=90)
        rc_smoke, _, _, w_smoke = runner.run_cmd(["cargo", "test", "--test", "smoke_test"], str(mdir), env=env, timeout=90)
        rc_sg, v_sg, w_sg = runner.run_spawn_gate(
            mdir, profile="ab-pr", cargo_target=cargo_target, prev_verdict=None,
            verdict_out=mdir / ".v.json", needs_bench_lock=True,
        )
        caught_stages = [s["id"] for s in (v_sg.get("stages") or []) if s.get("status") != "accepted"]
        for bm in v_sg.get("benchmarks") or []:
            if (bm.get("verdict") or {}).get("verdict") == "regressed":
                caught_stages.append(f"paired_ab:{bm.get('stage_id')}({bm.get('speedup'):.2f}x)")
        sg_accepted = (rc_sg == 0 and v_sg.get("ab_verdict") == "accepted")
        rec = {
            "id": mut["id"],
            "category": mut["category"],
            "severity": mut["severity"],
            "desc": mut["desc"],
            "expected": "reject",
            "compiles": rc_comp == 0,
            "no_verify_accepted": True,
            "binary_smoke_accepted": rc_smoke == 0,
            "spawn_cascaded_accepted": sg_accepted,
            "caught_by": caught_stages,
            "spawn_gate_wall_ms": round(w_sg * 1000, 1),
            "stage_timings": {s["id"]: s.get("duration_ms") for s in (v_sg.get("stages") or [])},
        }
        results.append(rec)
        shutil.rmtree(mdir, ignore_errors=True)
        print(
            f"[CALIB] {mut['id']:28s} | compiles={int(rec['compiles'])} | "
            f"no_verify=LEAK | binary_smoke={'LEAK' if rec['binary_smoke_accepted'] else 'CAUGHT':6s} | "
            f"spawn_cascaded={'LEAK' if rec['spawn_cascaded_accepted'] else 'CAUGHT':6s} by={caught_stages}",
            flush=True,
        )

    bad = [r for r in results if r["expected"] == "reject"]
    summary = {
        "total_mutants": len(bad),
        "ref_true_accept_binary": ref_rec["binary_smoke_accepted"],
        "ref_true_accept_spawn": ref_rec["spawn_cascaded_accepted"],
        "no_verify_false_accept_rate": 1.0,
        "binary_smoke_false_accept_count": sum(1 for r in bad if r["binary_smoke_accepted"]),
        "binary_smoke_false_accept_rate": round(sum(1 for r in bad if r["binary_smoke_accepted"]) / len(bad), 4),
        "spawn_cascaded_false_accept_count": sum(1 for r in bad if r["spawn_cascaded_accepted"]),
        "spawn_cascaded_false_accept_rate": round(sum(1 for r in bad if r["spawn_cascaded_accepted"]) / len(bad), 4),
        "records": results,
    }
    return summary


GW_S1_TEST = r'''use exp::stage1_router::*;
#[test]
fn s1_router() {
    let mut r = Router::new();
    r.add_route(RouteConfig { route_id: "u".into(), method: HttpMethod::Get, pattern: "/v1/users/:id".into(), required_scope: None, rate_limit_per_min: 10, cacheable: false, upstream_pool: "p".into() }).unwrap();
    assert!(matches!(r.add_route(RouteConfig { route_id: "u2".into(), method: HttpMethod::Get, pattern: "/v1/users/:uid".into(), required_scope: None, rate_limit_per_min: 10, cacheable: false, upstream_pool: "p".into() }), Err(RouterError::Conflict(_))));
    r.add_route(RouteConfig { route_id: "me".into(), method: HttpMethod::Get, pattern: "/v1/users/me".into(), required_scope: None, rate_limit_per_min: 10, cacheable: false, upstream_pool: "p".into() }).unwrap();
    assert_eq!(r.match_route(HttpMethod::Get, "/v1/users/me").unwrap().unwrap().route_id, "me");
    assert!(normalize_path("/a/%2e%2e/b").is_err());
}
'''

GW_S2_TEST = r'''use exp::stage2_auth_rl::*;
use std::collections::BTreeMap;
#[test]
fn s2_auth_rl() {
    let mut keys = BTreeMap::new();
    keys.insert("k1".into(), b"secret".to_vec());
    let tok = mint_token("k1", b"secret", &AuthClaims { tenant_id: "t1".into(), sub: "u1".into(), scopes: vec!["read".into()], exp_ms: 5000 });
    assert!(verify_token(&keys, Some(&format!("Bearer {tok}")), 4999, Some("read")).is_ok());
    assert_eq!(verify_token(&keys, Some(&format!("Bearer {tok}")), 5000, Some("read")), Err(AuthError::Expired));
    assert_eq!(verify_token(&keys, Some(&format!("Bearer {tok}")), 4000, Some("admin")), Err(AuthError::InsufficientScope));
    let mut rl = RateLimiter::new();
    assert!(rl.check("t1", "r1", 2, 1000).allowed);
    assert!(rl.check("t1", "r1", 2, 1001).allowed);
    assert!(!rl.check("t1", "r1", 2, 1002).allowed);
}
'''

GW_S3_TEST = r'''use exp::stage1_router::HttpMethod;
use exp::stage3_upstream::*;
#[test]
fn s3_upstream() {
    assert!(!is_retryable(HttpMethod::Post, 503, false));
    assert!(is_retryable(HttpMethod::Post, 503, true));
    assert!(is_retryable(HttpMethod::Get, 503, false));
    let mut pool = UpstreamPool::new(vec!["n1".into()], BreakerConfig { failure_threshold: 2, open_timeout_ms: 5000, half_open_max_probes: 1 });
    pool.record_failure("n1", 1000);
    pool.record_failure("n1", 1010);
    assert_eq!(pool.select(2000, &[]), None);
    assert_eq!(pool.select(6010, &[]), Some("n1".into()));
    pool.record_success("n1", 15);
    assert_eq!(pool.state_of("n1"), Some(CircuitState::Closed {}));
}
'''

GW_S4_TEST = r'''use exp::stage4_cache::*;
#[test]
fn s4_cache() {
    let mut c = ResponseCache::new(4);
    assert!(!c.store(CachePut { tenant_id: Some("a"), cache_key: "/x", vary_sig: "", status_code: 200, body: "v".into(), cache_control: Some("no-store, max-age=60") }, 1000));
    assert!(c.store(CachePut { tenant_id: Some("a"), cache_key: "/me", vary_sig: "", status_code: 200, body: "sec_a".into(), cache_control: Some("private, max-age=10") }, 1000));
    assert!(matches!(c.lookup(Some("a"), "/me", "", 2000), CacheLookup::Hit { ref body, .. } if body == "sec_a"));
    assert!(matches!(c.lookup(Some("b"), "/me", "", 2000), CacheLookup::Miss {}));
}
'''


def build_gw_stage_gate_toml(stage_num: int | None) -> str:
    if stage_num is None:
        return """schema = "spawn.gate.v1"
pipeline = "exp-gw-live-mono"
default_profile = "pr"

[ab_policy]
meta_paths = ["gate.toml"]
paired_paths = []
non_prod_globs = ["**/tests/**", "scripts/**"]
max_prod_net_loc = 1500
check_commit_hygiene = false

[[stage]]
id = "code_health"
kind = "static_audit"
profiles = ["pr"]
when_changed = ["crates/**"]
cmd = ["python3", "-I", "scripts/check-code-health.py", "--enforce"]
timeout_s = 30

[[stage]]
id = "clippy"
kind = "build"
profiles = ["pr"]
when_changed = ["crates/**"]
cmd = ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"]
timeout_s = 90

[[stage]]
id = "unit_tests"
kind = "scenario"
profiles = ["pr"]
when_changed = ["crates/**"]
cmd = ["cargo", "test", "--tests"]
timeout_s = 90
"""
    tname = {1: "gw_s1_test", 2: "gw_s2_test", 3: "gw_s3_test", 4: "gw_s4_test", 5: "smoke_test"}[stage_num]
    return f"""schema = "spawn.gate.v1"
pipeline = "exp-gw-live-s{stage_num}"
default_profile = "pr"

[ab_policy]
meta_paths = ["gate.toml"]
paired_paths = []
non_prod_globs = ["**/tests/**", "scripts/**"]
max_prod_net_loc = 500
check_commit_hygiene = false

[[stage]]
id = "code_health"
kind = "static_audit"
profiles = ["pr"]
when_changed = ["crates/**"]
cmd = ["python3", "-I", "scripts/check-code-health.py", "--enforce"]
timeout_s = 30

[[stage]]
id = "clippy"
kind = "build"
profiles = ["pr"]
when_changed = ["crates/**"]
cmd = ["cargo", "clippy", "--lib", "--test", "{tname}", "--", "-D", "warnings"]
timeout_s = 90

[[stage]]
id = "unit_tests"
kind = "scenario"
profiles = ["pr"]
when_changed = ["crates/**"]
cmd = ["cargo", "test", "--test", "{tname}"]
timeout_s = 90
"""


def run_live_gateway_trial(slot: int, model: str, arm: str, repeat: int, out_jsonl: pathlib.Path) -> dict[str, Any]:
    trial_id = f"{model.replace('/', '_')}__complex_api_gateway__{arm}__r{repeat}"
    trial_dir = pathlib.Path(runner.RUNS_TMP) / trial_id
    cargo_target = f"{runner.TARGET_POOL_ROOT}/slot_{slot}"
    t_start = time.monotonic()
    prod_files = [
        "crates/exp/src/stage1_router.rs",
        "crates/exp/src/stage2_auth_rl.rs",
        "crates/exp/src/stage3_upstream.rs",
        "crates/exp/src/stage4_cache.rs",
        "crates/exp/src/stage5_gateway.rs",
    ]
    if trial_dir.exists():
        shutil.rmtree(trial_dir)
    trial_dir.mkdir(parents=True, exist_ok=True)
    shutil.copytree(runner.RUST_TEMPLATE, trial_dir, dirs_exist_ok=True)
    runner.write_text(trial_dir / "scripts/check-code-health.py", pathlib.Path(runner.CHECK_HEALTH_SRC).read_text("utf-8"))
    runner.write_text(trial_dir / "scripts/code-health-watch.json", tasks.WATCH_JSON)
    runner.write_text(trial_dir / "crates/exp/src/lib.rs", GW_LIB_RS)
    for pf in prod_files:
        runner.write_text(trial_dir / pf, "//! pending\n")
    if arm != "chained_modular":
        runner.write_text(trial_dir / "crates/exp/tests/gw_s1_test.rs", GW_S1_TEST)
        runner.write_text(trial_dir / "crates/exp/tests/gw_s2_test.rs", GW_S2_TEST)
        runner.write_text(trial_dir / "crates/exp/tests/gw_s3_test.rs", GW_S3_TEST)
        runner.write_text(trial_dir / "crates/exp/tests/gw_s4_test.rs", GW_S4_TEST)
        runner.write_text(trial_dir / "crates/exp/tests/smoke_test.rs", GW_SMOKE_TEST)
    runner.write_text(trial_dir / "gate.toml", build_gw_stage_gate_toml(1 if arm == "chained_modular" else None))
    runner.run_cmd(["git", "init", "-q"], str(trial_dir))
    runner.run_cmd(["git", "config", "user.email", "exp@spawn.local"], str(trial_dir))
    runner.run_cmd(["git", "config", "user.name", "Spawn Exp"], str(trial_dir))
    runner.run_cmd(["git", "add", "-A"], str(trial_dir))
    runner.run_cmd(["git", "commit", "-q", "-m", "base"], str(trial_dir))

    llm_calls = 0
    in_toks = 0
    out_toks = 0
    cost_usd = 0.0
    llm_wall_s = 0.0
    gate_wall_s = 0.0
    gate_accepted = False
    funnel: list[dict[str, Any]] = []
    errors: list[str] = []

    def do_llm(prompt: str) -> str:
        nonlocal llm_calls, in_toks, out_toks, cost_usd, llm_wall_s
        llm_calls += 1
        r = runner.call_llm(model, prompt, timeout=240)
        in_toks += r["input_tokens"]
        out_toks += r["output_tokens"]
        cost_usd += r["cost_usd"]
        llm_wall_s += r["wall_s"]
        if not r["ok"]:
            errors.append(str(r["error"]))
        return r["text"]

    def clippy_short_diag(target_test: str | None = None) -> str:
        cmd = ["cargo", "clippy", "--lib"]
        if target_test:
            cmd += ["--test", target_test]
        else:
            cmd += ["--all-targets"]
        cmd += ["--message-format=short"]
        _, oc, ec, _ = runner.run_cmd(cmd, str(trial_dir), env={"CARGO_TARGET_DIR": cargo_target}, timeout=90)
        lines = [ln for ln in (oc + "\n" + ec).splitlines() if ": warning:" in ln or ": error" in ln]
        return "\n".join(lines[:60])[:4000]

    halted_at_stage: str | None = None
    try:
        if arm == "no_verify":
            files = runner.extract_files(do_llm(GW_FULL_SPEC), prod_files)
            for rel, code in files.items():
                runner.write_text(trial_dir / rel, code)
            gate_accepted = True

        elif arm == "binary_end":
            prompt = GW_FULL_SPEC
            for rnd in range(1, 4):
                files = runner.extract_files(do_llm(prompt), prod_files)
                for rel, code in files.items():
                    runner.write_text(trial_dir / rel, code)
                rc, _, _, gw = runner.run_cmd(["cargo", "test", "--test", "smoke_test"], str(trial_dir), env={"CARGO_TARGET_DIR": cargo_target}, timeout=90)
                gate_wall_s += gw
                passed = rc == 0 and len(files) == 5
                funnel.append({"round": rnd, "passed": passed, "wall_ms": round(gw * 1000, 1)})
                if passed:
                    gate_accepted = True
                    break
                snap = "\n".join(f"--- {p} ---\n{(trial_dir / p).read_text('utf-8', errors='ignore')[:3000]}" for p in prod_files)
                prompt = f"{GW_FULL_SPEC}\n\nPrevious attempt:\n{snap}\n\nVerification FAILED (exit 1). Fix all bugs and output all 5 files."

        elif arm == "spawn_cascaded":
            prompt = GW_FULL_SPEC
            prev_v: pathlib.Path | None = None
            stall = 0
            for rnd in range(1, 4):
                files = runner.extract_files(do_llm(prompt), prod_files)
                for rel, code in files.items():
                    runner.write_text(trial_dir / rel, code)
                if len(files) < 5:
                    missing = [p for p in prod_files if p not in files]
                    funnel.append({"round": rnd, "passed": False, "reached": "missing_output"})
                    prompt = f"{GW_FULL_SPEC}\n\nMissing fenced blocks for {missing}. Output ALL 5 files."
                    continue
                cur_v = trial_dir / f".v_r{rnd}.json"
                rc, vdata, gw = runner.run_spawn_gate(trial_dir, "pr", cargo_target, prev_v, cur_v, False)
                gate_wall_s += gw
                passed = (rc == 0) and (vdata.get("overall") == "passed")
                delta_obj = vdata.get("progress_delta")
                delta_name = delta_obj.get("delta") if isinstance(delta_obj, dict) else None
                stall = stall + 1 if delta_name in ("stalled", "regressed") else 0
                funnel.append({"round": rnd, "passed": passed, "wall_ms": round(gw * 1000, 1), "reached": ((vdata.get("stage_progress") or {}).get("reached") or {}).get("stage")})
                if passed:
                    gate_accepted = True
                    break
                fb = runner.format_gate_feedback(vdata, require_improved=False, stall_count=stall)
                c_diag = clippy_short_diag()
                if c_diag:
                    fb = f"{fb}\n\n=== EXACT CLIPPY / COMPILER DIAGNOSTICS ===\n{c_diag}"
                snap = "\n".join(f"--- {p} ---\n{(trial_dir / p).read_text('utf-8', errors='ignore')[:8000]}" for p in prod_files)
                prompt = f"{GW_FULL_SPEC}\n\nPrevious code:\n{snap}\n\n=== SPAWN GATE DIAGNOSTICS (Round {rnd}) ===\n{fb}\n\nFix every issue and output all 5 files."
                prev_v = cur_v

        elif arm == "chained_modular":
            stages = [
                (1, "crates/exp/src/stage1_router.rs", GW_S1_SPEC, "crates/exp/tests/gw_s1_test.rs", GW_S1_TEST),
                (2, "crates/exp/src/stage2_auth_rl.rs", GW_S2_SPEC, "crates/exp/tests/gw_s2_test.rs", GW_S2_TEST),
                (3, "crates/exp/src/stage3_upstream.rs", GW_S3_SPEC, "crates/exp/tests/gw_s3_test.rs", GW_S3_TEST),
                (4, "crates/exp/src/stage4_cache.rs", GW_S4_SPEC, "crates/exp/tests/gw_s4_test.rs", GW_S4_TEST),
                (5, "crates/exp/src/stage5_gateway.rs", GW_S5_SPEC, "crates/exp/tests/smoke_test.rs", GW_SMOKE_TEST),
            ]
            locked: dict[str, str] = {}
            all_ok = True
            for snum, rel, sspec, trel, tsrc in stages:
                tname = pathlib.Path(trel).stem
                runner.write_text(trial_dir / trel, tsrc)
                runner.write_text(trial_dir / "gate.toml", build_gw_stage_gate_toml(snum))
                runner.run_cmd(["git", "add", "-A"], str(trial_dir))
                runner.run_cmd(["git", "commit", "-q", "--allow-empty", "-m", f"chk-s{snum}"], str(trial_dir))
                up_ctx = ""
                if locked:
                    up_ctx = "\n\n".join(
                        f"=== LOCKED UPSTREAM `{p}` (sha256={h[:12]}) ===\n{(trial_dir / p).read_text('utf-8', errors='ignore')}"
                        for p, h in locked.items()
                    ) + "\n\n"
                base_p = f"{up_ctx}{sspec}\n\nKeep total workspace production LOC concise (<= 1500 across all 5 stages). Output ONLY a single fenced Rust block tagged ```rust:{rel} containing the complete file."
                prompt = base_p
                prev_v = None
                s_ok = False
                for lr in range(1, 4):
                    files = runner.extract_files(do_llm(prompt), [rel])
                    if rel in files:
                        runner.write_text(trial_dir / rel, files[rel])
                    for p, h in locked.items():
                        assert hashlib.sha256((trial_dir / p).read_bytes()).hexdigest() == h
                    if rel not in files:
                        funnel.append({"stage": f"s{snum}", "round": lr, "passed": False, "reached": "missing_output"})
                        continue
                    cur_v = trial_dir / f".v_s{snum}_r{lr}.json"
                    rc, vdata, gw = runner.run_spawn_gate(trial_dir, "pr", cargo_target, prev_v, cur_v, False)
                    gate_wall_s += gw
                    cum_loc = runner.count_prod_loc(trial_dir, prod_files)
                    passed = (rc == 0) and (vdata.get("overall") == "passed") and (cum_loc <= 1500)
                    funnel.append({"stage": f"s{snum}", "round": lr, "passed": passed, "cum_loc": cum_loc, "wall_ms": round(gw * 1000, 1), "reached": ((vdata.get("stage_progress") or {}).get("reached") or {}).get("stage")})
                    if passed:
                        s_ok = True
                        break
                    fb = runner.format_gate_feedback(vdata, require_improved=False, stall_count=0)
                    if cum_loc > 1500:
                        fb = f"{fb}\n\nTotal cumulative prod LOC is {cum_loc} > 1500 cap; trim verbosity."
                    c_diag = clippy_short_diag(tname)
                    if c_diag:
                        fb = f"{fb}\n\n=== EXACT CLIPPY / COMPILER DIAGNOSTICS ===\n{c_diag}"
                    cur_code = (trial_dir / rel).read_text("utf-8", errors="ignore")[:16000]
                    prompt = f"{base_p}\n\nYour previous `{rel}`:\n{cur_code}\n\n=== LINK GATE (Stage {snum} Attempt {lr}) ===\n{fb}\n\nFix `{rel}` and output the complete file."
                    prev_v = cur_v
                if s_ok:
                    locked[rel] = hashlib.sha256((trial_dir / rel).read_bytes()).hexdigest()
                else:
                    # Never lock uncompilable or broken-test code downstream.
                    rc_c, _, _, _ = runner.run_cmd(["cargo", "check", "--lib"], str(trial_dir), env={"CARGO_TARGET_DIR": cargo_target}, timeout=90)
                    rc_t, _, _, _ = (
                        runner.run_cmd(["cargo", "test", "--test", tname], str(trial_dir), env={"CARGO_TARGET_DIR": cargo_target}, timeout=90)
                        if rc_c == 0
                        else (1, "", "", 0.0)
                    )
                    all_ok = False
                    if rc_c == 0 and rc_t == 0 and runner.count_prod_loc(trial_dir, prod_files) <= 1500:
                        locked[rel] = hashlib.sha256((trial_dir / rel).read_bytes()).hexdigest()
                    else:
                        halted_at_stage = f"s{snum}"
                        break
            gate_accepted = all_ok

        # Final identical hidden adversarial holdout evaluation across ALL arms!
        env = {"CARGO_TARGET_DIR": cargo_target}
        prod_loc = runner.count_prod_loc(trial_dir, prod_files)
        health = runner.parse_code_health(trial_dir, is_rust=True)
        rc_chk, _, err_chk, _ = runner.run_cmd(["cargo", "check", "--lib"], str(trial_dir), env=env, timeout=90)
        compiles = rc_chk == 0
        clippy_warnings = 0
        adv_passed = 0
        adv_total = 4
        holdout_passed = False
        holdout_detail = ""
        if compiles:
            _, oc, ec, _ = runner.run_cmd(["cargo", "clippy", "--lib", "--message-format=short"], str(trial_dir), env=env, timeout=90)
            clippy_warnings = sum(1 for ln in (oc + "\n" + ec).splitlines() if ": warning:" in ln)
            runner.write_text(trial_dir / "crates/exp/tests/adversarial_holdout.rs", GW_ADVERSARIAL_HOLDOUT)
            rc_h, oh, eh, _ = runner.run_cmd(["cargo", "test", "--test", "adversarial_holdout"], str(trial_dir), env=env, timeout=90)
            holdout_passed = rc_h == 0
            adv_passed = sum(1 for ln in oh.splitlines() if "... ok" in ln)
            if not holdout_passed:
                holdout_detail = (oh + "\n" + eh)[-600:]
        else:
            holdout_detail = err_chk[-600:]
    finally:
        shutil.rmtree(trial_dir, ignore_errors=True)

    rec = {
        "trial_id": trial_id,
        "model": model,
        "task_id": "complex_api_gateway",
        "arm": arm,
        "repeat": repeat,
        "gate_accepted": gate_accepted,
        "compiles": compiles,
        "holdout_passed": holdout_passed,
        "adv_tests_passed": adv_passed,
        "adv_tests_total": adv_total,
        "holdout_detail": holdout_detail,
        "code_health_clean": health["clean"],
        "code_health_violations": health["total_violations"],
        "code_health_signals": health["signals"],
        "clippy_warnings": clippy_warnings,
        "functional_clean": compiles and holdout_passed and health["clean"],
        "strict_clean_landing": compiles and holdout_passed and health["clean"] and clippy_warnings == 0,
        "halted_at_stage": halted_at_stage,
        "prod_loc": prod_loc,
        "llm_calls": llm_calls,
        "input_tokens": in_toks,
        "output_tokens": out_toks,
        "cost_usd": round(cost_usd, 6),
        "llm_wall_s": round(llm_wall_s, 2),
        "gate_wall_s": round(gate_wall_s, 2),
        "total_wall_s": round(time.monotonic() - t_start, 2),
        "stage_funnel": funnel,
        "errors": errors,
    }
    with runner.WRITE_LOCK:
        with open(out_jsonl, "a", encoding="utf-8") as f:
            f.write(json.dumps(rec, ensure_ascii=False) + "\n")
    return rec


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=["negative_verify", "live_gen"], default="negative_verify")
    ap.add_argument("--work-root", default="/data01/tmp/spawn-verify-bench")
    ap.add_argument("--spawn-gate", default="")
    ap.add_argument("--models", nargs="+", default=["model_api/seed-serving-dev-test-20261128"])
    ap.add_argument("--repeats", type=int, default=3)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--out", default="")
    args = ap.parse_args()

    runner.WORK_ROOT = pathlib.Path(args.work_root)
    runner.RUST_TEMPLATE = str(runner.WORK_ROOT / "rust_template")
    runner.TARGET_POOL_ROOT = str(runner.WORK_ROOT / "targets")
    runner.RUNS_TMP = str(runner.WORK_ROOT / "runs")
    runner.resolve_binaries(args.spawn_gate or None, None, None)
    runner.ensure_rust_pool(1 if args.mode == "negative_verify" else args.workers)

    if args.mode == "negative_verify":
        summary = run_negative_verify_calibration(runner.WORK_ROOT)
        out_path = pathlib.Path(args.out or (runner.WORK_ROOT / "negative_verify_summary.json"))
        out_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8")
        print(f"SAVED -> {out_path}")
        print(
            f"SUMMARY: Binary-Smoke FAR={summary['binary_smoke_false_accept_count']}/{summary['total_mutants']} "
            f"({summary['binary_smoke_false_accept_rate']*100:.1f}%) | "
            f"Spawn-Cascaded FAR={summary['spawn_cascaded_false_accept_count']}/{summary['total_mutants']} "
            f"({summary['spawn_cascaded_false_accept_rate']*100:.1f}%) | "
            f"Ref True-Accept={summary['ref_true_accept_spawn']}"
        )
        return

    out_jsonl = pathlib.Path(args.out or (runner.WORK_ROOT / "results_gateway.jsonl"))
    done: set[str] = set()
    if out_jsonl.exists():
        for ln in out_jsonl.read_text("utf-8").splitlines():
            if ln.strip():
                try:
                    done.add(json.loads(ln)["trial_id"])
                except Exception:
                    pass
    plan = [
        (m, arm, r)
        for r in range(1, args.repeats + 1)
        for m in args.models
        for arm in ("no_verify", "binary_end", "spawn_cascaded", "chained_modular")
        if f"{m.replace('/', '_')}__complex_api_gateway__{arm}__r{r}" not in done
    ]
    print(f"LIVE GATEWAY PLAN: total={len(plan)} workers={args.workers}", flush=True)
    sq: queue.Queue[int] = queue.Queue()
    for i in range(args.workers):
        sq.put(i)
    def run_item(it: tuple[str, str, int]) -> dict[str, Any]:
        s = sq.get()
        try:
            return run_live_gateway_trial(s, it[0], it[1], it[2], out_jsonl)
        finally:
            sq.put(s)
    done_n = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as ex:
        futs = {ex.submit(run_item, it): it for it in plan}
        for fut in concurrent.futures.as_completed(futs):
            rec = fut.result()
            done_n += 1
            print(
                f"[{done_n}/{len(plan)}] {rec['model'].split('/')[-1]:28s} {rec['arm']:15s} r{rec['repeat']} | "
                f"comp={int(rec['compiles'])} hold={int(rec['holdout_passed'])}({rec['adv_tests_passed']}/{rec['adv_tests_total']}) "
                f"hlth={int(rec['code_health_clean'])}(v={rec['code_health_violations']}) clip={rec['clippy_warnings']} "
                f"loc={rec['prod_loc']} calls={rec['llm_calls']} {rec['total_wall_s']:.0f}s",
                flush=True,
            )


if __name__ == "__main__":
    main()
