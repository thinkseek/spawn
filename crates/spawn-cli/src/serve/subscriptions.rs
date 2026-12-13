//! Read-only subscription & runtime capacity view (`GET /api/subscriptions`).
//!
//! Reports 100% real runtime truth only — no synthetic file store and no fake
//! display-only mutations:
//!
//! - **Keep agent state (`keep`)**: reads `GET /v1/state` over the local Keep
//!   agent Unix socket (`$SPAWN_KEEP_AGENT_SOCKET`, `$KEEP_AGENT_SOCKET`,
//!   `$XDG_RUNTIME_DIR/keep-agent/agent.sock`, or
//!   `/run/user/<uid>/keep-agent/agent.sock`): node, connection mode, last
//!   contact, clock skew, and every held lease. Credential values are never
//!   read, stored, logged, or returned.
//! - **Budget accounts (`accounts`)**: reads `spawn_budget_accounts` +
//!   `spawn_budget_reservations` from PostgreSQL via `spawn_reader` when a
//!   database is configured.
//! - **Quota pools (`pools`)**: real shared pools derived from live Keep held
//!   leases and PostgreSQL budget accounts, each shared pool counted once.
//! - **Routable model presets (`presets`)**: real graded presets from
//!   `grading_presets` via `spawn_reader`.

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

/// How stale Keep's last contact may be before the node counts as offline.
const KEEP_STALE_MS: i64 = 2 * 60 * 1_000;

/// The longest the Keep agent's state endpoint may take.
const KEEP_LIMIT: Duration = Duration::from_secs(2);

/// The most of the Keep agent's answer that is read.
const KEEP_BODY_LIMIT: u64 = 1024 * 1024;

/// A masked account: an e-mail keeps its first character and its domain
/// (`a***@example.com`); any other identifier keeps two leading and one
/// trailing character (`ab***z`). A short value is all stars.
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
    let tail = chars.last().copied().unwrap_or('*');
    format!("{head}***{tail}")
}

/// Sanitize and bound a human-readable string: one line, redacted, <= 300 chars.
fn sanitize(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    let line = spawn_core::redact::redact(line);
    line.chars().take(300).collect()
}

/// Mask email-shaped account identifiers while keeping safe symbolic ids redacted.
fn safe_account_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains('@') {
        mask_account(trimmed)
    } else {
        sanitize(trimmed)
    }
}

/// One Keep lease as the agent reports it.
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

/// One held lease and its directory.
#[derive(Debug, Clone, Deserialize)]
struct KeepHeld {
    lease: KeepLease,
}

/// The Keep agent's `GET /v1/state` answer.
#[derive(Debug, Clone, Deserialize, Default)]
struct KeepState {
    #[serde(default)]
    node: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    last_contact: Option<String>,
    #[serde(default)]
    held: Vec<KeepHeld>,
}

/// What a read of the local Keep agent's state yields.
#[derive(Debug, Clone)]
enum KeepRead {
    /// No socket or unreadable response.
    Unavailable(String),
    /// The agent answered.
    State {
        state: KeepState,
        last_contact_ms: Option<i64>,
    },
}

/// Read the local Keep agent's state, never a credential.
fn keep_state() -> KeepRead {
    let path = keep_socket(
        crate::env_value("SPAWN_KEEP_AGENT_SOCKET"),
        crate::env_value("KEEP_AGENT_SOCKET"),
        crate::env_value("XDG_RUNTIME_DIR"),
        rustix::process::geteuid().as_raw(),
    );
    match read_keep(&path, KEEP_LIMIT) {
        Ok(state) => {
            let last_contact_ms = state.last_contact.as_deref().and_then(parse_rfc3339_ms);
            KeepRead::State {
                state,
                last_contact_ms,
            }
        }
        Err(why) => KeepRead::Unavailable(why),
    }
}

/// The agent socket path: explicit variable, else runtime dir, else `/run/user/<uid>`.
fn keep_socket(
    explicit: Option<String>,
    legacy: Option<String>,
    runtime_dir: Option<String>,
    uid: u32,
) -> PathBuf {
    if let Some(path) = explicit.or(legacy).filter(|path| !path.trim().is_empty()) {
        return PathBuf::from(path);
    }
    let root = runtime_dir
        .filter(|path| !path.trim().is_empty())
        .map_or_else(|| PathBuf::from(format!("/run/user/{uid}")), PathBuf::from);
    root.join("keep-agent/agent.sock")
}

/// One HTTP/1.1 `GET /v1/state` over the Keep agent's Unix socket.
fn read_keep(path: &Path, limit: Duration) -> Result<KeepState, String> {
    let mut stream =
        UnixStream::connect(path).map_err(|error| format!("Keep agent unreachable: {error}"))?;
    stream
        .set_read_timeout(Some(limit))
        .and_then(|()| stream.set_write_timeout(Some(limit)))
        .map_err(|error| format!("Keep agent socket: {error}"))?;
    stream
        .write_all(
            b"GET /v1/state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAccept: \
              application/json\r\n\r\n",
        )
        .map_err(|error| format!("Keep agent write: {error}"))?;
    let mut body = Vec::new();
    stream
        .take(KEEP_BODY_LIMIT)
        .read_to_end(&mut body)
        .map_err(|error| format!("Keep agent read: {error}"))?;
    let text = String::from_utf8_lossy(&body);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "Keep agent answered no HTTP body".to_string())?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(format!("Keep agent answered HTTP {status}"));
    }
    serde_json::from_str(body).map_err(|error| format!("Keep agent state is not JSON: {error}"))
}

/// The provider a Keep lease belongs to, from its kind, else its route.
fn lease_provider(lease: &KeepLease) -> String {
    let hint = format!("{} {}", lease.kind, lease.route).to_ascii_lowercase();
    if hint.contains("agy") || hint.contains("antigravity") || hint.contains("gemini") {
        "google".to_string()
    } else if hint.contains("codex") || hint.contains("openai") {
        "openai".to_string()
    } else if hint.contains("claude") || hint.contains("anthropic") {
        "anthropic".to_string()
    } else if hint.contains("deepseek") {
        "deepseek".to_string()
    } else if lease.route.trim().is_empty() {
        "unknown".to_string()
    } else {
        lease.route.clone()
    }
}

/// A Keep pool key: the entry is the shared credential, so multiple leases on
/// one entry share one pool.
fn keep_pool(provider: &str, entry_id: &str) -> String {
    format!("{provider}:keep:{entry_id}")
}

/// This host's clock, in milliseconds.
fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

/// One live Keep lease in the API response.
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

/// One real PostgreSQL budget account in the API response.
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
    fn of(summary: &BudgetAccountSummary) -> Self {
        Self {
            account_id: safe_account_id(&summary.account_id),
            provider: sanitize(&summary.provider),
            billing_kind: sanitize(&summary.billing_kind),
            status: sanitize(&summary.status),
            status_reason: summary.status_reason.as_deref().map(sanitize),
            pool_id: summary.pool_id.as_deref().map(sanitize),
            budget_micro_usd: summary.budget_micro_usd,
            budget_verified: summary.budget_verified,
            spent_micro_usd: summary.spent_micro_usd,
            committed_micro_usd: summary.committed_micro_usd,
            in_flight_reserved_micro_usd: summary.in_flight_reserved_micro_usd,
            available_micro_usd: summary.available_micro_usd,
            updated_at_ms: summary.updated_at_ms,
        }
    }
}

/// One real graded model preset in the API response.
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
        let driver = preset.driver_id();
        let routing_grade = preset
            .routing_grade()
            .map(spawn_core::grading::SkillGrade::as_str);
        let cooling_until_ms = preset.cooling_until_ms.filter(|&until| until > now);
        Self {
            preset_id: preset.preset_id.clone(),
            engine_label: preset.engine_label.clone(),
            model_label: preset.model_label.clone(),
            profile: preset.profile_name().to_string(),
            driver: driver.driver,
            state: preset.state.as_str(),
            routing_grade,
            cost_rank: preset.cost_rank,
            routable: preset.is_routable() && cooling_until_ms.is_none(),
            cooling_until_ms,
        }
    }
}

/// Keep source summary: node, mode, last contact, clock skew, and live leases.
fn keep_source(keep: &KeepRead, now: i64, observed: &[LeaseView]) -> Value {
    match keep {
        KeepRead::Unavailable(why) => json!({
            "available": false,
            "reason": sanitize(why),
            "node": Value::Null,
            "mode": Value::Null,
            "last_contact_ms": Value::Null,
            "clock_skew_ms": Value::Null,
            "stale": true,
            "leases": observed,
        }),
        KeepRead::State {
            state,
            last_contact_ms,
        } => {
            let skew = last_contact_ms.map(|at| now - at);
            let stale = skew.is_some_and(|delta| delta.abs() > KEEP_STALE_MS);
            let available = state.mode == "connected" && !stale;
            let reason = if state.mode != "connected" {
                json!(format!("mode {}", state.mode))
            } else if stale {
                json!("Keep's last contact is stale (clock skew or no network)")
            } else {
                Value::Null
            };
            json!({
                "available": available,
                "reason": reason,
                "node": (!state.node.is_empty()).then_some(state.node.as_str()),
                "mode": (!state.mode.is_empty()).then_some(state.mode.as_str()),
                "last_contact_ms": last_contact_ms,
                "clock_skew_ms": skew,
                "stale": stale,
                "leases": observed,
            })
        }
    }
}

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

/// Build shared quota pools strictly from real Keep leases and PostgreSQL
/// budget accounts; each shared pool is counted once (`counted_once: true`).
fn build_pools(
    keep: &KeepRead,
    observed: &[LeaseView],
    accounts: &[AccountView],
    now: i64,
) -> Vec<Value> {
    let keep_ok = match keep {
        KeepRead::State {
            state,
            last_contact_ms,
        } => {
            state.mode == "connected"
                && last_contact_ms.is_none_or(|at| (now - at).abs() <= KEEP_STALE_MS)
        }
        KeepRead::Unavailable(_) => false,
    };
    let keep_reason = match keep {
        KeepRead::Unavailable(why) => Some(sanitize(why)),
        KeepRead::State { state, .. } if state.mode != "connected" => {
            Some(format!("Keep agent mode is {}", state.mode))
        }
        KeepRead::State { .. } if !keep_ok => {
            Some("Keep's last contact is stale (clock skew or no network)".to_string())
        }
        KeepRead::State { .. } => None,
    };

    let mut by_pool: BTreeMap<String, PoolAcc> = BTreeMap::new();
    for lease in observed {
        let id = keep_pool(&lease.provider, &lease.entry_id);
        let entry = by_pool.entry(id).or_insert_with(|| PoolAcc {
            provider: lease.provider.clone(),
            sources: BTreeSet::new(),
            nodes: BTreeSet::new(),
            accounts: BTreeSet::new(),
            billing_kinds: BTreeSet::new(),
            leases_in_use: 0,
            available: false,
            unavailable_reason: None,
        });
        entry.sources.insert("keep");
        if !lease.node.is_empty() {
            entry.nodes.insert(lease.node.clone());
        }
        entry.leases_in_use = entry.leases_in_use.saturating_add(1);
        if keep_ok {
            entry.available = true;
            entry.unavailable_reason = None;
        } else if !entry.available && entry.unavailable_reason.is_none() {
            entry.unavailable_reason.clone_from(&keep_reason);
        }
    }

    for account in accounts {
        let id = account
            .pool_id
            .clone()
            .filter(|pool| !pool.is_empty())
            .unwrap_or_else(|| format!("{}:account:{}", account.provider, account.account_id));
        let entry = by_pool.entry(id).or_insert_with(|| PoolAcc {
            provider: account.provider.clone(),
            sources: BTreeSet::new(),
            nodes: BTreeSet::new(),
            accounts: BTreeSet::new(),
            billing_kinds: BTreeSet::new(),
            leases_in_use: 0,
            available: false,
            unavailable_reason: None,
        });
        entry.sources.insert("budget");
        entry.accounts.insert(account.account_id.clone());
        entry.billing_kinds.insert(account.billing_kind.clone());
        if account.status == "active" {
            entry.available = true;
            entry.unavailable_reason = None;
        } else if !entry.available && entry.unavailable_reason.is_none() {
            entry.unavailable_reason = account
                .status_reason
                .clone()
                .or_else(|| Some(account.status.clone()));
        }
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
                "id": id,
                "provider": acc.provider,
                "source": source,
                "available": acc.available,
                "availability": if acc.available { "available" } else { "unavailable" },
                "unavailable_reason": if acc.available { None } else { acc.unavailable_reason },
                "counted_once": true,
                "nodes": acc.nodes.into_iter().collect::<Vec<_>>(),
                "accounts": acc.accounts.into_iter().collect::<Vec<_>>(),
                "billing_kinds": acc.billing_kinds.into_iter().collect::<Vec<_>>(),
                "leases_in_use": acc.leases_in_use,
            })
        })
        .collect()
}

/// Assemble the strictly read-only `/api/subscriptions` payload from real Keep
/// state, PostgreSQL budget accounts, and graded model presets.
fn view(
    keep: &KeepRead,
    accounts: &[BudgetAccountSummary],
    presets: &[GradedPreset],
    now: i64,
) -> Value {
    let observed: Vec<LeaseView> = match keep {
        KeepRead::State { state, .. } => state
            .held
            .iter()
            .map(|held| LeaseView::of(&held.lease))
            .collect(),
        KeepRead::Unavailable(_) => Vec::new(),
    };
    let account_views: Vec<AccountView> = accounts.iter().map(AccountView::of).collect();
    let preset_views: Vec<PresetView> = presets.iter().map(|p| PresetView::of(p, now)).collect();
    let pools = build_pools(keep, &observed, &account_views, now);
    let available_pools = pools
        .iter()
        .filter(|pool| pool.get("available").and_then(Value::as_bool) == Some(true))
        .count();
    let routable_presets = preset_views.iter().filter(|p| p.routable).count();
    json!({
        "generated_at_ms": now,
        "read_only": true,
        "keep": keep_source(keep, now, &observed),
        "accounts": account_views,
        "pools": pools,
        "presets": preset_views,
        "counts": {
            "accounts": account_views.len(),
            "pools": pools.len(),
            "available_pools": available_pools,
            "leases_in_use": observed.len(),
            "presets": preset_views.len(),
            "routable_presets": routable_presets,
        },
    })
}

/// `GET /api/subscriptions`: read-only live Keep status & held leases,
/// PostgreSQL budget accounts & shared quota pools, and routable model presets.
pub(super) fn read() -> Value {
    let now = now_ms();
    let keep = keep_state();
    let (accounts, presets) = match super::open_store() {
        Ok(store) => (
            store.budget_accounts_list().unwrap_or_default(),
            store.grading_catalog().unwrap_or_default(),
        ),
        Err(_) => (Vec::new(), Vec::new()),
    };
    view(&keep, &accounts, &presets, now)
}

#[cfg(test)]
mod tests;
