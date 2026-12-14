//! Read-only subscription & runtime capacity view (`GET /api/subscriptions`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::grading::GradedPreset;
use spawn_postgres::BudgetAccountSummary;

use crate::scorecard::time::parse_rfc3339 as parse_rfc3339_ms;

const KEEP_STALE_MS: i64 = 2 * 60 * 1_000;
const KEEP_LIMIT: Duration = Duration::from_secs(2);
const KEEP_BODY_LIMIT: u64 = 1024 * 1024;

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
    let hint = format!("{} {}", lease.kind, lease.route).to_ascii_lowercase();
    [
        (&["agy", "antigravity", "gemini"][..], "google"),
        (&["codex", "openai"], "openai"),
        (&["claude", "anthropic"], "anthropic"),
        (&["deepseek"], "deepseek"),
    ]
    .iter()
    .find_map(|(needles, name)| needles.iter().any(|n| hint.contains(n)).then_some(*name))
    .map_or_else(
        || {
            if lease.route.trim().is_empty() {
                "unknown".to_string()
            } else {
                lease.route.clone()
            }
        },
        str::to_string,
    )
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
    sources: BTreeSet<&'static str>,
    nodes: BTreeSet<String>,
    accounts: BTreeSet<String>,
    billing_kinds: BTreeSet<String>,
    leases_in_use: u32,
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

fn build_pools(
    keep: &KeepRead,
    observed: &[LeaseView],
    accounts: &[AccountView],
    now: i64,
) -> Vec<Value> {
    let (keep_ok, _, _, keep_reason) = keep_health(keep, now, "Keep agent mode is ");

    let mut by_pool: BTreeMap<String, PoolAcc> = BTreeMap::new();
    for lease in observed {
        let entry = by_pool
            .entry(keep_pool(&lease.provider, &lease.entry_id))
            .or_insert_with(|| PoolAcc::new(lease.provider.clone()));
        entry.sources.insert("keep");
        if !lease.node.is_empty() {
            entry.nodes.insert(lease.node.clone());
        }
        entry.leases_in_use = entry.leases_in_use.saturating_add(1);
        entry.note_availability(keep_ok, || keep_reason.clone());
    }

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
            let source = match (acc.sources.contains("keep"), acc.sources.contains("budget")) {
                (true, true) => "keep+budget",
                (true, false) => "keep",
                (false, true) => "budget",
                (false, false) => "unknown",
            };
            json!({
                "id": id, "provider": acc.provider, "source": source,
                "available": acc.available,
                "availability": if acc.available { "available" } else { "unavailable" },
                "unavailable_reason": (!acc.available).then_some(acc.unavailable_reason).flatten(),
                "counted_once": true,
                "nodes": acc.nodes, "accounts": acc.accounts, "billing_kinds": acc.billing_kinds,
                "leases_in_use": acc.leases_in_use,
            })
        })
        .collect()
}

fn view(
    keep: &KeepRead,
    accounts: &[BudgetAccountSummary],
    presets: &[GradedPreset],
    now: i64,
) -> Value {
    let observed: Vec<LeaseView> = match keep {
        KeepRead::State { state, .. } => {
            state.held.iter().map(|h| LeaseView::of(&h.lease)).collect()
        }
        KeepRead::Unavailable(_) => Vec::new(),
    };
    let account_views: Vec<AccountView> = accounts.iter().map(AccountView::of).collect();
    let preset_views: Vec<PresetView> = presets.iter().map(|p| PresetView::of(p, now)).collect();
    let pools = build_pools(keep, &observed, &account_views, now);
    let available_pools = pools
        .iter()
        .filter(|p| p["available"].as_bool() == Some(true))
        .count();
    let routable_presets = preset_views.iter().filter(|p| p.routable).count();
    json!({
        "generated_at_ms": now, "read_only": true,
        "keep": keep_source(keep, now, &observed),
        "accounts": account_views, "pools": pools, "presets": preset_views,
        "counts": {
            "accounts": account_views.len(), "pools": pools.len(),
            "available_pools": available_pools, "leases_in_use": observed.len(),
            "presets": preset_views.len(), "routable_presets": routable_presets,
        },
    })
}

pub(super) fn read() -> Value {
    let now = super::now_ms();
    let keep = keep_state();
    let (accounts, presets) = super::open_store().map_or_else(
        |_| (Vec::new(), Vec::new()),
        |store| {
            (
                store.budget_accounts_list().unwrap_or_default(),
                store.grading_catalog().unwrap_or_default(),
            )
        },
    );
    view(&keep, &accounts, &presets, now)
}

#[cfg(test)]
mod tests;
