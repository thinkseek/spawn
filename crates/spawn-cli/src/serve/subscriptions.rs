//! Read-only subscription & runtime capacity view (`GET /api/subscriptions`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::grading::GradedPreset;
use spawn_core::quota_view::QuotaExtraSnapshot;
use spawn_postgres::{BudgetAccountSummary, NodeLocalQuota, NodeStatus, NodeV1};

use super::quota_extra::read_extra_quotas_from_env;

use crate::scorecard::time::parse_rfc3339 as parse_rfc3339_ms;

const KEEP_STALE_MS: i64 = 2 * 60 * 1_000;
const KEEP_LIMIT: Duration = Duration::from_secs(2);
const KEEP_BODY_LIMIT: u64 = 1024 * 1024;
const KEEP_FLEET_DIGEST_ENV: &str = "SPAWN_KEEP_FLEET_DIGEST";

fn mask_account(raw: &str) -> String {
    if let Some((local, domain)) = raw.split_once('@') {
        let first = local.chars().next().unwrap_or('*');
        return format!("{first}***@{domain}");
    }
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= 3 {
        return "***".to_string();
    }
    let head: String = chars.iter().take(2).collect();
    format!("{head}***{}", chars.last().copied().unwrap_or('*'))
}

fn sanitize(text: &str) -> String {
    spawn_core::redact::redact(text.lines().next().unwrap_or_default().trim())
        .chars()
        .take(300)
        .collect()
}

fn safe_account_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains('@') {
        mask_account(trimmed)
    } else {
        sanitize(trimmed)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct KeepLease {
    lease_id: String,
    entry_id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    route: String,
    #[serde(default)]
    node: String,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    issued_at: Option<String>,
    #[serde(default)]
    expires_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct KeepHeld {
    lease: KeepLease,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct KeepState {
    node: String,
    mode: String,
    last_contact: Option<String>,
    held: Vec<KeepHeld>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct KeepFleetEntry {
    id: String,
    kind: String,
    route: Option<String>,
    disabled: bool,
    max_concurrency: u32,
    max_nodes: u32,
    tags: Vec<String>,
    cooldown_until: Option<String>,
    active: u32,
    nodes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct KeepFleetDigest {
    updated_at_ms: Option<i64>,
    entries: Vec<KeepFleetEntry>,
    leases: Vec<KeepLease>,
}

#[derive(Default)]
struct FleetSources<'a> {
    digest: Option<&'a KeepFleetDigest>,
    nodes: &'a [NodeV1],
    lost_after_ms: i64,
    extra_quotas: &'a [QuotaExtraSnapshot],
    stale_extra_sources: &'a [String],
}

fn read_keep_fleet_digest() -> Option<KeepFleetDigest> {
    let path = crate::env_value(KEEP_FLEET_DIGEST_ENV)?;
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn digest_fresh(digest: &KeepFleetDigest, now: i64) -> bool {
    digest
        .updated_at_ms
        .is_some_and(|at| (now - at).abs() <= KEEP_STALE_MS)
}

fn provider_of_hint(hint: &str, fallback: &str) -> String {
    let lower = hint.to_ascii_lowercase();
    [
        (&["agy", "antigravity", "gemini", "google"][..], "google"),
        (&["codex", "openai"], "openai"),
        (&["claude", "anthropic"], "anthropic"),
        (&["deepseek"], "deepseek"),
        (&["github"], "github"),
        (&["ark/", "kimi"], "ark"),
        (&["model_api/", "seed-serving", "seed"][..], "seed"),
    ]
    .iter()
    .find_map(|(needles, name)| needles.iter().any(|n| lower.contains(n)).then_some(*name))
    .map_or_else(
        || {
            if fallback.trim().is_empty() {
                "unknown".to_string()
            } else {
                fallback.to_string()
            }
        },
        str::to_string,
    )
}

fn entry_provider(entry: &KeepFleetEntry) -> String {
    let route = entry.route.as_deref().unwrap_or_default();
    let tags = entry.tags.join(" ");
    let hint = format!("{} {} {} {}", entry.kind, route, entry.id, tags);
    provider_of_hint(&hint, route)
}

fn entry_billing_kind(kind: &str) -> &'static str {
    match kind {
        "agy_cli" | "claude_cli" => "oauth_subscription",
        "claude_proxy" | "http_proxy" => "api_proxy",
        _ => "keep_entry",
    }
}

fn standby_node_names(nodes: &[NodeV1], now: i64, lost_after_ms: i64) -> BTreeSet<String> {
    nodes
        .iter()
        .filter(|n| {
            n.status == NodeStatus::Revoked || super::v1_node_is_standby(n, now, lost_after_ms)
        })
        .map(|n| n.name.clone())
        .collect()
}

#[derive(Debug, Clone)]
enum KeepRead {
    Unavailable(String),
    State {
        state: KeepState,
        last_contact_ms: Option<i64>,
    },
}

fn keep_state() -> KeepRead {
    let path = keep_socket(
        crate::env_value("SPAWN_KEEP_AGENT_SOCKET"),
        crate::env_value("KEEP_AGENT_SOCKET"),
        crate::env_value("XDG_RUNTIME_DIR"),
        rustix::process::geteuid().as_raw(),
    );
    match read_keep(&path, KEEP_LIMIT) {
        Ok(state) => KeepRead::State {
            last_contact_ms: state.last_contact.as_deref().and_then(parse_rfc3339_ms),
            state,
        },
        Err(why) => KeepRead::Unavailable(why),
    }
}

fn keep_socket(
    explicit: Option<String>,
    legacy: Option<String>,
    runtime_dir: Option<String>,
    uid: u32,
) -> PathBuf {
    if let Some(path) = explicit.or(legacy).filter(|p| !p.trim().is_empty()) {
        return PathBuf::from(path);
    }
    runtime_dir
        .filter(|p| !p.trim().is_empty())
        .map_or_else(|| PathBuf::from(format!("/run/user/{uid}")), PathBuf::from)
        .join("keep-agent/agent.sock")
}

fn read_keep(path: &Path, limit: Duration) -> Result<KeepState, String> {
    let mut stream =
        UnixStream::connect(path).map_err(|e| format!("Keep agent unreachable: {e}"))?;
    stream
        .set_read_timeout(Some(limit))
        .and_then(|()| stream.set_write_timeout(Some(limit)))
        .map_err(|e| format!("Keep agent socket: {e}"))?;
    stream
        .write_all(
            b"GET /v1/state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAccept: \
              application/json\r\n\r\n",
        )
        .map_err(|e| format!("Keep agent write: {e}"))?;
    let mut body = Vec::new();
    stream
        .take(KEEP_BODY_LIMIT)
        .read_to_end(&mut body)
        .map_err(|e| format!("Keep agent read: {e}"))?;
    let text = String::from_utf8_lossy(&body);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "Keep agent answered no HTTP body".to_string())?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(format!("Keep agent answered HTTP {status}"));
    }
    serde_json::from_str(body).map_err(|e| format!("Keep agent state is not JSON: {e}"))
}

fn lease_provider(lease: &KeepLease) -> String {
    let hint = format!("{} {} {}", lease.kind, lease.route, lease.entry_id);
    provider_of_hint(&hint, &lease.route)
}

fn keep_pool(provider: &str, entry_id: &str) -> String {
    format!("{provider}:keep:{entry_id}")
}

#[derive(Debug, Clone, Serialize)]
struct LeaseView {
    lease_id: String,
    entry_id: String,
    provider: String,
    node: String,
    session: Option<String>,
    route: String,
    issued_at_ms: Option<i64>,
    expires_at_ms: Option<i64>,
}

impl LeaseView {
    fn of(lease: &KeepLease) -> Self {
        Self {
            lease_id: lease.lease_id.clone(),
            entry_id: lease.entry_id.clone(),
            provider: lease_provider(lease),
            node: lease.node.clone(),
            session: lease.session.clone(),
            route: lease.route.clone(),
            issued_at_ms: lease.issued_at.as_deref().and_then(parse_rfc3339_ms),
            expires_at_ms: lease.expires_at.as_deref().and_then(parse_rfc3339_ms),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct AccountView {
    account_id: String,
    provider: String,
    billing_kind: String,
    status: String,
    status_reason: Option<String>,
    pool_id: Option<String>,
    budget_micro_usd: Option<i64>,
    budget_verified: bool,
    spent_micro_usd: i64,
    committed_micro_usd: i64,
    in_flight_reserved_micro_usd: i64,
    available_micro_usd: Option<i64>,
    updated_at_ms: i64,
}

impl AccountView {
    fn of(s: &BudgetAccountSummary) -> Self {
        Self {
            account_id: safe_account_id(&s.account_id),
            provider: sanitize(&s.provider),
            billing_kind: sanitize(&s.billing_kind),
            status: sanitize(&s.status),
            status_reason: s.status_reason.as_deref().map(sanitize),
            pool_id: s.pool_id.as_deref().map(sanitize),
            budget_micro_usd: s.budget_micro_usd,
            budget_verified: s.budget_verified,
            spent_micro_usd: s.spent_micro_usd,
            committed_micro_usd: s.committed_micro_usd,
            in_flight_reserved_micro_usd: s.in_flight_reserved_micro_usd,
            available_micro_usd: s.available_micro_usd,
            updated_at_ms: s.updated_at_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct PresetView {
    preset_id: String,
    engine_label: String,
    model_label: String,
    profile: String,
    driver: &'static str,
    state: &'static str,
    routing_grade: Option<&'static str>,
    cost_rank: u32,
    routable: bool,
    cooling_until_ms: Option<i64>,
}

impl PresetView {
    fn of(preset: &GradedPreset, now: i64) -> Self {
        let cooling_until_ms = preset.cooling_until_ms.filter(|&until| until > now);
        Self {
            preset_id: preset.preset_id.clone(),
            engine_label: preset.engine_label.clone(),
            model_label: preset.model_label.clone(),
            profile: preset.profile_name().to_string(),
            driver: preset.driver_id().driver,
            state: preset.state.as_str(),
            routing_grade: preset
                .routing_grade()
                .map(spawn_core::grading::SkillGrade::as_str),
            cost_rank: preset.cost_rank,
            routable: preset.is_routable() && cooling_until_ms.is_none(),
            cooling_until_ms,
        }
    }
}

const KEEP_STALE_REASON: &str = "Keep's last contact is stale (clock skew or no network)";

fn keep_health(
    keep: &KeepRead,
    now: i64,
    mode_prefix: &str,
) -> (bool, bool, Option<i64>, Option<String>) {
    match keep {
        KeepRead::Unavailable(why) => (false, true, None, Some(sanitize(why))),
        KeepRead::State {
            state,
            last_contact_ms,
        } => {
            let skew = last_contact_ms.map(|at| now - at);
            let stale = skew.is_some_and(|delta| delta.abs() > KEEP_STALE_MS);
            let reason = if state.mode != "connected" {
                Some(format!("{mode_prefix}{}", state.mode))
            } else if stale {
                Some(KEEP_STALE_REASON.to_string())
            } else {
                None
            };
            (reason.is_none(), stale, skew, reason)
        }
    }
}

fn keep_source(keep: &KeepRead, now: i64, observed: &[LeaseView]) -> Value {
    let (available, stale, skew, reason) = keep_health(keep, now, "mode ");
    let (node, mode, last_contact_ms) = match keep {
        KeepRead::Unavailable(_) => (None, None, None),
        KeepRead::State {
            state,
            last_contact_ms,
        } => (
            (!state.node.is_empty()).then_some(state.node.as_str()),
            (!state.mode.is_empty()).then_some(state.mode.as_str()),
            *last_contact_ms,
        ),
    };
    json!({
        "available": available, "reason": reason, "node": node, "mode": mode,
        "last_contact_ms": last_contact_ms, "clock_skew_ms": skew,
        "stale": stale, "leases": observed,
    })
}

#[derive(Default)]
struct PoolAcc {
    provider: String,
    kind: Option<String>,
    sources: BTreeSet<&'static str>,
    nodes: BTreeSet<String>,
    active_nodes: BTreeSet<String>,
    authorized_nodes: BTreeSet<String>,
    accounts: BTreeSet<String>,
    billing_kinds: BTreeSet<String>,
    leases_in_use: u32,
    max_concurrency: Option<u32>,
    max_nodes: Option<u32>,
    cooldown_until_ms: Option<i64>,
    available: bool,
    unavailable_reason: Option<String>,
}

impl PoolAcc {
    fn new(provider: String) -> Self {
        Self {
            provider,
            ..Self::default()
        }
    }

    fn note_availability(&mut self, ok: bool, reason: impl FnOnce() -> Option<String>) {
        if ok {
            self.available = true;
            self.unavailable_reason = None;
        } else if !self.available && self.unavailable_reason.is_none() {
            self.unavailable_reason = reason();
        }
    }
}

fn add_fleet_digest_pools(
    by_pool: &mut BTreeMap<String, PoolAcc>,
    digest: &KeepFleetDigest,
    standby_nodes: &BTreeSet<String>,
    now: i64,
) {
    let fresh = digest_fresh(digest, now);
    for item in &digest.entries {
        if item.id.trim().is_empty() || item.kind == "static_secret" {
            continue;
        }
        let provider = entry_provider(item);
        let pool_id = keep_pool(&provider, &item.id);
        let acc = by_pool
            .entry(pool_id)
            .or_insert_with(|| PoolAcc::new(provider));
        acc.sources.insert("keep");
        if !item.kind.is_empty() {
            acc.kind = Some(item.kind.clone());
        }
        if item.max_concurrency > 0 {
            acc.max_concurrency = Some(item.max_concurrency);
        }
        if item.max_nodes > 0 {
            acc.max_nodes = Some(item.max_nodes);
        }
        acc.accounts.insert(safe_account_id(&item.id));
        acc.billing_kinds
            .insert(entry_billing_kind(&item.kind).to_string());
        for node in &item.nodes {
            if !node.is_empty() {
                acc.active_nodes.insert(node.clone());
                acc.nodes.insert(node.clone());
            }
        }
        for tag in &item.tags {
            if let Some(target) = tag.strip_prefix("node:")
                && !target.is_empty()
                && target != "*"
                && !standby_nodes.contains(target)
            {
                acc.authorized_nodes.insert(target.to_string());
                acc.nodes.insert(target.to_string());
            }
        }
        acc.leases_in_use = acc.leases_in_use.max(item.active);
        let cooldown_ms = item
            .cooldown_until
            .as_deref()
            .and_then(parse_rfc3339_ms)
            .filter(|&until| until > now);
        if cooldown_ms.is_some() {
            acc.cooldown_until_ms = cooldown_ms;
        }
        let (ok, reason) = if !fresh {
            (false, Some("Keep fleet digest is stale".to_string()))
        } else if item.disabled {
            (false, Some("disabled in Keep".to_string()))
        } else if cooldown_ms.is_some() {
            (false, Some("cooling down in Keep".to_string()))
        } else {
            (true, None)
        };
        acc.note_availability(ok, || reason);
    }
}

fn node_local_quota_availability(
    quotas: &[NodeLocalQuota],
    engine: &str,
    model: &str,
    now: i64,
) -> Option<(bool, Option<String>, Option<i64>)> {
    let lower = model.to_ascii_lowercase();
    let family = match engine {
        "agy" if lower.contains("gemini") => "gemini",
        "agy" if lower.contains("claude") || lower.contains("gpt") => "claude_gpt",
        "codex" => "codex",
        _ => return None,
    };
    let rows: Vec<_> = quotas
        .iter()
        .filter(|q| q.engine == engine && q.family == family)
        .collect();
    if rows.is_empty() {
        return None;
    }
    let ok = rows
        .iter()
        .any(|q| !q.disabled && q.remaining_pct.is_none_or(|p| p > 0));
    let rst = (!ok)
        .then(|| {
            rows.iter()
                .filter_map(|q| q.reset_at_ms.filter(|&m| m > now))
                .min()
        })
        .flatten();
    Some((ok, (!ok).then(|| "local quota exhausted".into()), rst))
}

fn add_node_local_pools(
    by_pool: &mut BTreeMap<String, PoolAcc>,
    fleet: &FleetSources<'_>,
    presets: &[GradedPreset],
    now: i64,
) {
    let lost_ms = fleet.lost_after_ms.max(1);
    for node in fleet.nodes {
        if node.status != NodeStatus::Active || super::v1_node_is_standby(node, now, lost_ms) {
            continue;
        }
        let live = !super::v1_node_is_lost(node, now, lost_ms) && !node.drained && !node.degraded;
        let reason = if node.drained {
            Some("node drained".to_string())
        } else if node.degraded {
            Some("node degraded".to_string())
        } else {
            Some("node offline".to_string())
        };
        let Some(spec) = node.spec.as_ref() else {
            continue;
        };
        if let Some(engines) = spec["engine_models"].as_object() {
            for (engine, models) in engines {
                for model in models
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    let provider = provider_of_hint(model, engine);
                    let id = format!("{provider}:node:{}:{model}", node.name);
                    let acc = by_pool.entry(id).or_insert_with(|| PoolAcc::new(provider));
                    acc.sources.insert("node");
                    acc.authorized_nodes.insert(node.name.clone());
                    acc.nodes.insert(node.name.clone());
                    acc.accounts.insert(safe_account_id(model));
                    acc.billing_kinds.insert("node_local".to_string());
                    if live
                        && let Some((ok, why, rst)) =
                            node_local_quota_availability(&node.local_quotas, engine, model, now)
                    {
                        acc.cooldown_until_ms = rst.or(acc.cooldown_until_ms);
                        acc.note_availability(ok, || why);
                    } else {
                        acc.note_availability(live, || reason.clone());
                    }
                }
            }
        }
        for preset in presets {
            if !preset.is_routable() || !preset.model_label.starts_with("model_api/") {
                continue;
            }
            let cap_key = format!("agent_{}", preset.engine_label);
            let slots = spec["capacities_total"][&cap_key].as_u64().unwrap_or(0);
            if slots == 0 {
                continue;
            }
            let provider = provider_of_hint(&preset.model_label, &preset.engine_label);
            let id = format!("{provider}:node:{}:{}", node.name, preset.preset_id);
            let acc = by_pool.entry(id).or_insert_with(|| PoolAcc::new(provider));
            acc.sources.insert("node");
            acc.authorized_nodes.insert(node.name.clone());
            acc.nodes.insert(node.name.clone());
            acc.accounts.insert(safe_account_id(&preset.model_label));
            acc.billing_kinds.insert("node_local".to_string());
            acc.note_availability(live, || reason.clone());
        }
    }
}

fn build_pools(
    keep: &KeepRead,
    observed: &[LeaseView],
    accounts: &[AccountView],
    presets: &[GradedPreset],
    fleet: &FleetSources<'_>,
    now: i64,
) -> Vec<Value> {
    let (keep_ok, _, _, keep_reason) = keep_health(keep, now, "Keep agent mode is ");
    let standby = standby_node_names(fleet.nodes, now, fleet.lost_after_ms.max(1));

    let mut by_pool: BTreeMap<String, PoolAcc> = BTreeMap::new();
    for lease in observed {
        let entry = by_pool
            .entry(keep_pool(&lease.provider, &lease.entry_id))
            .or_insert_with(|| PoolAcc::new(lease.provider.clone()));
        entry.sources.insert("keep");
        if !lease.node.is_empty() {
            entry.active_nodes.insert(lease.node.clone());
            entry.nodes.insert(lease.node.clone());
        }
        entry.leases_in_use = entry.leases_in_use.saturating_add(1);
        entry.note_availability(keep_ok, || keep_reason.clone());
    }

    if let Some(digest) = fleet.digest {
        add_fleet_digest_pools(&mut by_pool, digest, &standby, now);
    }

    add_node_local_pools(&mut by_pool, fleet, presets, now);

    for account in accounts {
        let id = account
            .pool_id
            .clone()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| format!("{}:account:{}", account.provider, account.account_id));
        let entry = by_pool
            .entry(id)
            .or_insert_with(|| PoolAcc::new(account.provider.clone()));
        entry.sources.insert("budget");
        entry.accounts.insert(account.account_id.clone());
        entry.billing_kinds.insert(account.billing_kind.clone());
        entry.note_availability(account.status == "active", || {
            account
                .status_reason
                .clone()
                .or_else(|| Some(account.status.clone()))
        });
    }

    by_pool
        .into_iter()
        .map(|(id, acc)| {
            let source = match (
                acc.sources.contains("keep"),
                acc.sources.contains("budget"),
                acc.sources.contains("node"),
            ) {
                (true, true, _) => "keep+budget",
                (true, false, _) => "keep",
                (false, true, _) => "budget",
                (false, false, true) => "node",
                (false, false, false) => "unknown",
            };
            json!({
                "id": id, "provider": acc.provider, "kind": acc.kind, "source": source,
                "available": acc.available,
                "availability": if acc.available { "available" } else { "unavailable" },
                "unavailable_reason": (!acc.available).then_some(acc.unavailable_reason).flatten(),
                "cooldown_until_ms": acc.cooldown_until_ms,
                "max_concurrency": acc.max_concurrency,
                "max_nodes": acc.max_nodes,
                "counted_once": true,
                "active_nodes": acc.active_nodes,
                "authorized_nodes": acc.authorized_nodes,
                "nodes": acc.nodes, "accounts": acc.accounts, "billing_kinds": acc.billing_kinds,
                "leases_in_use": acc.leases_in_use,
            })
        })
        .collect()
}

fn merge_observed_leases(
    keep: &KeepRead,
    digest: Option<&KeepFleetDigest>,
    now: i64,
) -> Vec<LeaseView> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    if let KeepRead::State { state, .. } = keep {
        for held in &state.held {
            if seen.insert(held.lease.lease_id.clone()) {
                out.push(LeaseView::of(&held.lease));
            }
        }
    }
    if let Some(d) = digest.filter(|d| digest_fresh(d, now)) {
        for lease in &d.leases {
            if !lease.lease_id.is_empty() && seen.insert(lease.lease_id.clone()) {
                out.push(LeaseView::of(lease));
            }
        }
    }
    out
}

#[cfg(test)]
fn view(
    keep: &KeepRead,
    accounts: &[BudgetAccountSummary],
    presets: &[GradedPreset],
    now: i64,
) -> Value {
    view_with_fleet(keep, accounts, presets, &FleetSources::default(), now)
}

fn build_local_quotas(fleet: &FleetSources<'_>, now: i64) -> Vec<Value> {
    let lost_ms = fleet.lost_after_ms.max(1);
    fleet.nodes.iter()
        .filter(|n| n.status == NodeStatus::Active && !super::v1_node_is_standby(n, now, lost_ms))
        .flat_map(|node| node.local_quotas.iter().map(move |q| json!({
            "node": node.name, "engine": q.engine, "profile": q.profile, "family": q.family,
            "remaining_pct": q.remaining_pct, "five_hour_pct": q.five_hour_pct, "weekly_pct": q.weekly_pct,
            "disabled": q.disabled, "available": !q.disabled && q.remaining_pct.is_none_or(|p| p > 0),
            "reset_at_ms": q.reset_at_ms, "five_hour_reset_at_ms": q.five_hour_reset_at_ms,
            "weekly_reset_at_ms": q.weekly_reset_at_ms, "account_fp": q.account_fp,
            "account_label": q.account_label, "probed_at_ms": q.probed_at_ms,
        })))
        .collect()
}

fn view_with_fleet(
    keep: &KeepRead,
    accounts: &[BudgetAccountSummary],
    presets: &[GradedPreset],
    fleet: &FleetSources<'_>,
    now: i64,
) -> Value {
    let observed = merge_observed_leases(keep, fleet.digest, now);
    let account_views: Vec<AccountView> = accounts.iter().map(AccountView::of).collect();
    let preset_views: Vec<PresetView> = presets.iter().map(|p| PresetView::of(p, now)).collect();
    let pools = build_pools(keep, &observed, &account_views, presets, fleet, now);
    let local_quotas = build_local_quotas(fleet, now);
    let available_pools = pools
        .iter()
        .filter(|p| p["available"].as_bool() == Some(true))
        .count();
    let routable_presets = preset_views.iter().filter(|p| p.routable).count();
    let leases_in_use = pools
        .iter()
        .filter_map(|p| p["leases_in_use"].as_u64())
        .sum::<u64>()
        .max(u64::try_from(observed.len()).unwrap_or(u64::MAX));
    json!({
        "generated_at_ms": now, "read_only": true,
        "keep": keep_source(keep, now, &observed),
        "accounts": account_views, "pools": pools, "local_quotas": local_quotas, "presets": preset_views,
        "extra_quotas": fleet.extra_quotas, "stale_extra_sources": fleet.stale_extra_sources,
        "counts": {
            "accounts": account_views.len(), "pools": pools.len(),
            "available_pools": available_pools, "leases_in_use": leases_in_use,
            "presets": preset_views.len(), "routable_presets": routable_presets,
        },
    })
}

pub(super) fn read() -> Value {
    let now = super::now_ms();
    let keep = keep_state();
    let digest = read_keep_fleet_digest();
    let extra = read_extra_quotas_from_env(now);
    let (accounts, presets, nodes, lost_after_ms) = super::open_store().map_or_else(
        |_| {
            (
                Vec::new(),
                Vec::new(),
                Vec::new(),
                spawn_postgres::DEFAULT_NODE_LOST_MS,
            )
        },
        |store| {
            let lost_ms = super::node_v1_lost_after_ms(&store)
                .unwrap_or(spawn_postgres::DEFAULT_NODE_LOST_MS);
            (
                store.budget_accounts_list().unwrap_or_default(),
                store.grading_catalog().unwrap_or_default(),
                store.nodes_v1().unwrap_or_default(),
                lost_ms,
            )
        },
    );
    let fleet = FleetSources {
        digest: digest.as_ref(),
        nodes: &nodes,
        lost_after_ms,
        extra_quotas: &extra.fresh,
        stale_extra_sources: &extra.stale_sources,
    };
    view_with_fleet(&keep, &accounts, &presets, &fleet, now)
}

#[cfg(test)]
mod tests;
