//! The subscription center (issue #732): the accounts Spawn may spend on,
//! their allowed range, the nodes that hold their credentials, the
//! concurrency actually in use, and the one action a person needs at the
//! end -- revoke.
//!
//! Two supported sources, and nothing else:
//!
//! - **The engines' own login interfaces.** `claude auth status --json`,
//!   `codex login status` and `agy login --status` are zero-cost status
//!   readings (no model call, no secret copied). A candidate is discovered
//!   only through these; the sign-in itself stays the engine's own command
//!   (`claude auth login`, `codex login`, `agy login`), which the page
//!   offers and never runs for the person.
//! - **Keep's agent interface.** The local `keep agent` answers
//!   `GET /v1/state` on its Unix socket (`$SPAWN_KEEP_AGENT_SOCKET`,
//!   `$XDG_RUNTIME_DIR/keep-agent/agent.sock`, or
//!   `/run/user/<uid>/keep-agent/agent.sock`): the node it serves, its
//!   connection, its last contact and every lease it holds (entry, route,
//!   session, issue and expiry). Credential values are never read.
//!
//! What this module *does not* claim: no provider publishes a quota figure
//! through the interfaces above, so a quota is `unknown` with the time of
//! the next probe, never an invented number. A paid connectivity probe is
//! not implemented (this build runs only zero-cost status readings): asking
//! for one needs `allow_paid: true`, and even then the answer is
//! `unsupported`, never a fake success.
//!
//! Availability is deliberately conservative. A subscription is `available`
//! only while a fresh, successful observation says so; an expired login, a
//! refused login, an unreachable Keep, a revoked subscription or a stale
//! observation is `unavailable` (or `unknown` with the next probe time). A
//! quota pool shared by several presets is counted once ([`pools`]).
//!
//! The store is a 0600 JSON file (`SPAWN_SUBSCRIPTIONS_FILE`, else
//! `$XDG_STATE_HOME/spawn/subscriptions.json`, else
//! `$HOME/.local/state/spawn/subscriptions.json`). It holds display data
//! only: provider, auth method, a masked account, an optional plan, the
//! presets linked to it, the node, the pool id and the last observation.
//! No credential, token, secret or raw account identifier is written,
//! returned, logged or exported.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiny_http::{Method, Request};

use super::auth_token::AuthPrincipal;
use super::{BAD_REQUEST, Shared, authorize_mutation_request, json_response};

/// How long one login-status reading stays the answer: five minutes. Older
/// than this, the subscription is `unknown` and the answer says when to
/// probe again.
const PROBE_TTL_MS: i64 = 5 * 60 * 1_000;

/// How stale Keep's last contact may be before the node counts as offline.
const KEEP_STALE_MS: i64 = 2 * 60 * 1_000;

/// The largest difference between this host's clock and Keep's stamp that
/// still counts as agreement.
const CLOCK_SKEW_LIMIT_MS: i64 = 2 * 60 * 1_000;

/// The longest one zero-cost status reading runs.
const STATUS_LIMIT: Duration = Duration::from_secs(10);

/// The longest the agent's state endpoint may take.
const KEEP_LIMIT: Duration = Duration::from_secs(2);

/// The most of the agent's answer that is read.
const KEEP_BODY_LIMIT: u64 = 1024 * 1024;

/// The most a pool id or entry id may be.
const ID_LIMIT: usize = 128;

/// The answer when the caller asks for a probe that would cost money
/// without saying, in the same request, that it may.
const PAID_NEEDS_PERMISSION: &str = "a paid connectivity probe needs explicit permission (\"allow_paid\": true) in the same request";

/// The answer when one is permitted: this build has none to run.
const PAID_UNSUPPORTED: &str =
    "this build has no paid connectivity probe; only zero-cost provider status interfaces run";

/// The store's on-disk shape. `version` is written so a later format can
/// refuse rather than misread.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stored {
    version: u32,
    #[serde(default)]
    subscriptions: Vec<Record>,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            version: 1,
            subscriptions: Vec::new(),
        }
    }
}

/// One subscription as Spawn keeps it: display state only.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Record {
    id: String,
    provider: String,
    auth_method: String,
    /// `cli` (an engine's own login) or `keep` (a Keep entry).
    source: String,
    /// The engine whose login this is (`claude`, `codex`, `agy`); `None`
    /// for a Keep entry.
    engine: Option<String>,
    /// A display label the person gave, or a safe default.
    label: String,
    /// Already masked; never a raw account identifier.
    account: Option<String>,
    /// Whether the source gave a stable account identifier. A pool with an
    /// unknown identity is never merged across nodes.
    identity_known: bool,
    plan: Option<String>,
    #[serde(default)]
    allowed_models: Vec<String>,
    #[serde(default)]
    presets: Vec<String>,
    /// The stable shared-pool key: two presets on the same pool are one
    /// pool in the answer.
    pool_id: String,
    /// The Keep entry id, for a Keep-backed subscription.
    entry_id: Option<String>,
    /// The node that owns the credential. `None` until an observation says.
    node: Option<String>,
    /// The most concurrent slots this subscription may use, when the person
    /// set one.
    slots_limit: Option<u32>,
    created_at_ms: i64,
    updated_at_ms: i64,
    revoked_at_ms: Option<i64>,
    reauth_required: bool,
    last_probe: Option<Observation>,
}

/// One successful or refused zero-cost reading.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Observation {
    at_ms: i64,
    /// `ok`, `auth_failed`, `offline`, `expired` or `unknown`.
    outcome: String,
    /// A bounded, sanitized explanation.
    detail: Option<String>,
    /// When the engine says the login ends, if it says.
    expires_at_ms: Option<i64>,
}

/// The subscriptions store: an optional path, the records, and why the path
/// could not be read (a mutation then refuses rather than overwrite).
pub(crate) struct Store {
    path: Option<PathBuf>,
    load_error: Option<String>,
    state: Mutex<Stored>,
}

impl Store {
    /// The store this host's environment names. A path that cannot be read
    /// leaves every mutation refused until the file is fixed.
    pub(crate) fn from_env() -> Arc<Self> {
        let path = store_path(
            crate::env_value("SPAWN_SUBSCRIPTIONS_FILE"),
            crate::env_value("XDG_STATE_HOME"),
            crate::env_value("HOME"),
        );
        Self::at(path)
    }

    /// The same store at `path`, `None` (no durable home) or a path that is
    /// missing.
    fn at(path: Option<PathBuf>) -> Arc<Self> {
        let (state, load_error) = match &path {
            Some(path) if path.exists() => match std::fs::read_to_string(path) {
                Ok(text) => match serde_json::from_str::<Stored>(&text) {
                    Ok(stored) if stored.version == 1 => (stored, None),
                    Ok(stored) => (
                        Stored::default(),
                        Some(format!(
                            "{} holds version {}, not 1; nothing is changed until it is fixed",
                            path.display(),
                            stored.version
                        )),
                    ),
                    Err(error) => (
                        Stored::default(),
                        Some(format!(
                            "{} is not a subscriptions file ({error}); nothing is changed until it is fixed",
                            path.display()
                        )),
                    ),
                },
                Err(error) => (
                    Stored::default(),
                    Some(format!(
                        "{} cannot be read ({error}); nothing is changed until it is fixed",
                        path.display()
                    )),
                ),
            },
            Some(_) => (Stored::default(), None),
            None => (
                Stored::default(),
                Some(
                    "no durable subscriptions file: set SPAWN_SUBSCRIPTIONS_FILE, XDG_STATE_HOME \
                     or HOME"
                        .to_string(),
                ),
            ),
        };
        Arc::new(Self {
            path,
            load_error,
            state: Mutex::new(state),
        })
    }

    /// An in-memory store for tests: no file, no environment.
    #[cfg(test)]
    pub(crate) fn in_memory() -> Arc<Self> {
        Arc::new(Self {
            path: None,
            load_error: None,
            state: Mutex::new(Stored::default()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Stored> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The records now, and why the file could not be used.
    fn snapshot(&self) -> (Vec<Record>, Option<String>) {
        (self.lock().subscriptions.clone(), self.load_error.clone())
    }

    /// Why the store cannot be changed, when it cannot.
    fn storage_error(&self) -> Option<String> {
        self.load_error.clone()
    }

    /// Store `record`, refusing through `check` first. A file that cannot be
    /// written changes nothing in memory either.
    fn insert(
        &self,
        record: Record,
        check: impl FnOnce(&[Record]) -> Result<(), String>,
    ) -> Result<Record, String> {
        if let Some(error) = &self.load_error {
            return Err(error.clone());
        }
        let mut state = self.lock();
        let mut next = state.clone();
        check(&next.subscriptions)?;
        next.subscriptions.push(record.clone());
        self.persist(&next)?;
        *state = next;
        Ok(record)
    }

    /// Change the record `id` once, and keep it: `change` returns what to
    /// answer, or refuses with nothing changed.
    fn change<T>(
        &self,
        id: &str,
        change: impl FnOnce(&mut Record) -> Result<T, String>,
    ) -> Result<T, String> {
        if let Some(error) = &self.load_error {
            return Err(error.clone());
        }
        let mut state = self.lock();
        let mut next = state.clone();
        let record = next
            .subscriptions
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or_else(|| format!("no subscription {id}"))?;
        let answer = change(record)?;
        self.persist(&next)?;
        *state = next;
        Ok(answer)
    }

    fn persist(&self, state: &Stored) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("create {}: {error}", parent.display()))?;
        }
        let text = serde_json::to_vec_pretty(state)
            .map_err(|error| format!("the subscriptions file: {error}"))?;
        let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|error| format!("write {}: {error}", temp.display()))?;
        file.write_all(&text)
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("write {}: {error}", temp.display()))?;
        std::fs::rename(&temp, path)
            .map_err(|error| format!("replace {}: {error}", path.display()))?;
        Ok(())
    }
}

/// The store path from the environment's three variables, in order.
fn store_path(
    explicit: Option<String>,
    xdg_state_home: Option<String>,
    home: Option<String>,
) -> Option<PathBuf> {
    let non_empty = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
    if let Some(path) = non_empty(explicit) {
        return Some(PathBuf::from(path));
    }
    if let Some(dir) = non_empty(xdg_state_home) {
        return Some(PathBuf::from(dir).join("spawn/subscriptions.json"));
    }
    non_empty(home).map(|home| PathBuf::from(home).join(".local/state/spawn/subscriptions.json"))
}

/// What one engine's supported status interface says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Status {
    logged_in: bool,
    auth_method: Option<String>,
    /// A stable account identifier when the engine gives one. Never stored
    /// or returned: only its hash names a shared pool.
    identity: Option<String>,
    account: Option<String>,
    plan: Option<String>,
    expires_at_ms: Option<i64>,
    detail: Option<String>,
}

/// The engines whose own status interface this module reads, and the
/// provider each points at.
const ENGINES: [(&str, &str, &str); 3] = [
    ("claude", "anthropic", "Claude Code"),
    ("codex", "openai", "Codex"),
    ("agy", "google", "agy"),
];

/// The sign-in command an engine's own documentation gives.
fn sign_in_command(engine: &str) -> String {
    match engine {
        "claude" => "claude auth login".to_string(),
        "codex" => "codex login".to_string(),
        "agy" => "agy login".to_string(),
        other => format!("{other} login"),
    }
}

/// The program that runs an engine's status interface.
fn program(engine: &str) -> String {
    let env = match engine {
        "claude" => "SPAWN_CLAUDE_PROGRAM",
        "codex" => "SPAWN_CODEX_PROGRAM",
        "agy" => "SPAWN_AGY_PROGRAM",
        _ => return engine.to_string(),
    };
    crate::env_value(env).unwrap_or_else(|| engine.to_string())
}

/// Read `engine`'s own supported status interface (zero cost).
fn status(engine: &str) -> Status {
    let program = program(engine);
    match engine {
        "claude" => match super::capabilities::run_bounded(
            &program,
            &["auth", "status", "--json"],
            STATUS_LIMIT,
        ) {
            Ok(out) => claude_status(&out),
            Err(error) => Status {
                logged_in: false,
                auth_method: None,
                identity: None,
                account: None,
                plan: None,
                expires_at_ms: None,
                detail: Some(sanitize(&error)),
            },
        },
        "codex" => {
            match super::capabilities::run_bounded(&program, &["login", "status"], STATUS_LIMIT) {
                Ok(out) => codex_status(&out),
                Err(error) => Status {
                    logged_in: false,
                    auth_method: None,
                    identity: None,
                    account: None,
                    plan: None,
                    expires_at_ms: None,
                    detail: Some(sanitize(&error)),
                },
            }
        }
        "agy" => {
            match super::capabilities::run_bounded(&program, &["login", "--status"], STATUS_LIMIT) {
                Ok(_) => Status {
                    logged_in: true,
                    auth_method: Some("oauth".to_string()),
                    identity: None,
                    account: None,
                    plan: None,
                    expires_at_ms: None,
                    detail: None,
                },
                Err(error) => Status {
                    logged_in: false,
                    auth_method: None,
                    identity: None,
                    account: None,
                    plan: None,
                    expires_at_ms: None,
                    detail: Some(sanitize(&error)),
                },
            }
        }
        _ => Status {
            logged_in: false,
            auth_method: None,
            identity: None,
            account: None,
            plan: None,
            expires_at_ms: None,
            detail: Some(format!("{engine} has no supported status interface")),
        },
    }
}

/// `claude auth status --json`, read fail-closed: only `loggedIn: true` is
/// a login. Optional fields are taken when the engine gives them.
fn claude_status(out: &str) -> Status {
    let value: Value = serde_json::from_str(out.trim()).unwrap_or(Value::Null);
    let logged_in = value
        .get("loggedIn")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let expires = value.get("loginExpiresAt").and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(parse_rfc3339_ms))
            .filter(|ms| *ms > 0)
    });
    let raw_account = text("email")
        .or_else(|| text("account"))
        .or_else(|| text("accountId"));
    Status {
        logged_in,
        auth_method: text("authMethod"),
        identity: raw_account.clone(),
        account: raw_account.as_deref().map(mask_account),
        plan: text("subscriptionType").or_else(|| text("plan")),
        expires_at_ms: expires,
        detail: if logged_in {
            None
        } else {
            Some("claude auth status says not logged in".to_string())
        },
    }
}

/// `codex login status`: its own words, no secret.
fn codex_status(out: &str) -> Status {
    let lower = out.to_ascii_lowercase();
    let logged_in = !lower.contains("not logged in") && !lower.contains("no credentials");
    Status {
        logged_in,
        auth_method: Some("oauth".to_string()),
        identity: None,
        account: None,
        plan: None,
        expires_at_ms: None,
        detail: if logged_in {
            None
        } else {
            Some("codex login status says not logged in".to_string())
        },
    }
}

/// A masked account: an e-mail keeps its first character and its domain
/// (`a***@example.com`); any other identifier keeps two leading and one
/// trailing character (`ab***z`). A short value is all stars. The raw value
/// is never stored or returned.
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

/// The stable id of a record's pool, when the source gives an identity.
fn pool_id(provider: &str, source: &str, identity: Option<&str>, engine: Option<&str>) -> String {
    match (source, identity) {
        ("keep", _) => String::new(), // the entry id completes it
        (_, Some(identity)) => format!("{provider}:account:{}", stable_hash(identity)),
        (_, None) => format!(
            "{provider}:{source}:{}:unidentified",
            engine.unwrap_or("unknown")
        ),
    }
}

/// FNV-1a over an identifier: stable across processes and releases. The
/// identifier itself is not written.
fn stable_hash(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// A record id from its source and pool, stable across restarts.
fn record_id(provider: &str, source: &str, pool: &str) -> String {
    format!("{provider}-{source}-{}", &stable_hash(pool)[..12])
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

/// The agent's `GET /v1/state` answer, as this module reads it.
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

/// What a read of the agent's state is.
#[derive(Debug, Clone)]
enum KeepRead {
    /// No socket: Keep is not configured or not running on this host.
    Unavailable(String),
    /// The agent answered.
    State {
        state: KeepState,
        last_contact_ms: Option<i64>,
    },
}

/// Read the local agent's state, never a credential.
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

/// The node the Keep agent serves, when it answers: the node whose CLI
/// login this is.
fn keep_node() -> Option<String> {
    match keep_state() {
        KeepRead::State { state, .. } if !state.node.is_empty() => Some(state.node),
        _ => None,
    }
}

/// The agent socket path: an explicit variable, else the runtime directory,
/// else `/run/user/<uid>`.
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

/// One HTTP/1.1 `GET /v1/state` over the agent's Unix socket.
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
    let state: KeepState = serde_json::from_str(body)
        .map_err(|error| format!("Keep agent state is not JSON: {error}"))?;
    Ok(state)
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

/// A Keep pool: the entry is the shared credential, so two presets routed
/// to one entry are one pool.
fn keep_pool(provider: &str, entry_id: &str) -> String {
    format!("{provider}:keep:{entry_id}")
}

/// A keep record's answer.
fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

/// The parse of an RFC 3339 UTC stamp with optional fractions and offset;
/// `None` for anything else.
fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = text.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset_minutes) = if let Some(rest) = rest.strip_suffix('Z') {
        (rest, 0)
    } else {
        let split = rest
            .rfind(['+', '-'])
            .filter(|index| *index > 1)
            .unwrap_or(rest.len());
        let (clock, offset) = rest.split_at(split);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let digits = offset.trim_start_matches(['+', '-']).replace(':', "");
        if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let hours: i64 = digits[..2].parse().ok()?;
        let minutes: i64 = digits[2..].parse().ok()?;
        (clock, sign * (hours * 60 + minutes))
    };
    let mut clock_parts = clock.split(':');
    let hour: i64 = clock_parts.next()?.parse().ok()?;
    let minute: i64 = clock_parts.next()?.parse().ok()?;
    let second_text = clock_parts.next()?;
    if clock_parts.next().is_some() || !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    let (second, fraction) = second_text
        .split_once('.')
        .map_or((second_text, ""), |(second, fraction)| (second, fraction));
    let second: i64 = second.parse().ok()?;
    if !(0..=60).contains(&second) {
        return None;
    }
    let millis: i64 = if fraction.is_empty() {
        0
    } else {
        let digits: String = fraction.chars().take(3).collect();
        let mut digits = digits;
        while digits.len() < 3 {
            digits.push('0');
        }
        digits.parse().ok()?
    };
    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_minutes * 60;
    Some(seconds * 1_000 + millis)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Bound and sanitize a message from a status run: one line, at most 300
/// characters, credential-shaped runs redacted.
fn sanitize(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    let line = spawn_core::redact::redact(line);
    line.chars().take(300).collect()
}

/// Answer one subscription route.
pub(super) fn respond(
    mut request: Request,
    pattern: &str,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    let read_only = matches!(request.method(), Method::Get | Method::Head);
    if pattern == "/api/subscriptions" && read_only {
        let answer = super::answers::answer("/api/subscriptions", Ok(read(shared)), BAD_REQUEST);
        let if_none_match = super::header(&request, "If-None-Match").map(str::to_string);
        return super::answers::respond(request, &answer, if_none_match.as_deref());
    }
    if *request.method() != Method::Post {
        let allow = if pattern == "/api/subscriptions" {
            "GET"
        } else {
            "POST"
        };
        return request
            .respond(super::not_allowed(allow))
            .map_err(|error| error.to_string());
    }
    if let Some(error) = shared.subscriptions.storage_error() {
        return request
            .respond(json_response(503, &json!({ "error": error })))
            .map_err(|error| error.to_string());
    }
    let body = match super::read_body(&mut request) {
        Ok(body) => body,
        Err((status, error)) => {
            return request
                .respond(json_response(status, &json!({ "error": error })))
                .map_err(|error| error.to_string());
        }
    };
    let result = match pattern {
        "/api/subscriptions/discover" => discover_body(&body, access, &request, shared),
        "/api/subscriptions/connect" => create_body(&body, access, &request, shared),
        "/api/subscriptions/<id>/verify" => verify_body(id, &body, access, &request, shared),
        "/api/subscriptions/<id>/reauth" => reauth_body(id, access, &request, shared),
        "/api/subscriptions/<id>/revoke" => revoke_body(id, &body, access, &request, shared),
        _ => Err((404, "no such subscription route".to_string())),
    };
    match result {
        Ok((status, body)) => request
            .respond(json_response(status, &body))
            .map_err(|error| error.to_string()),
        Err((status, error)) => request
            .respond(json_response(status, &json!({ "error": error })))
            .map_err(|error| error.to_string()),
    }
}

/// `GET /api/subscriptions`: the records, the Keep view, the pools and the
/// availability, never a credential.
fn read(shared: &Shared) -> Value {
    let now = now_ms();
    let (records, storage_error) = shared.subscriptions.snapshot();
    let keep = keep_state();
    view(&records, &keep, now, storage_error.as_deref())
}

fn discover_body(
    body: &[u8],
    access: &AuthPrincipal,
    request: &Request,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    authorize_mutation_request(request, access, shared, "a subscription discovery")?;
    let body = parse_body(body)?;
    let engines: Vec<String> = body.get("providers").and_then(Value::as_array).map_or_else(
        || ENGINES.iter().map(|(id, _, _)| (*id).to_string()).collect(),
        |rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .filter(|engine| ENGINES.iter().any(|(id, _, _)| id == engine))
                .map(str::to_string)
                .collect()
        },
    );
    let now = now_ms();
    let candidates: Vec<Value> = engines
        .iter()
        .map(|engine| {
            let status = status(engine);
            let provider = ENGINES
                .iter()
                .find(|(id, _, _)| id == engine)
                .map_or("unknown", |(_, provider, _)| *provider);
            json!({
                "id": format!("{provider}:cli:{engine}"),
                "engine": engine,
                "provider": provider,
                "supported": true,
                "paid": false,
                "logged_in": status.logged_in,
                "auth_method": status.auth_method,
                "account": status.account,
                "plan": status.plan,
                "expires_at_ms": status.expires_at_ms,
                "detail": status.detail,
                "sign_in": sign_in_command(engine),
            })
        })
        .collect();
    Ok((
        200,
        json!({ "probed_at_ms": now, "paid": false, "candidates": candidates }),
    ))
}

fn create_body(
    body: &[u8],
    access: &AuthPrincipal,
    request: &Request,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    authorize_mutation_request(request, access, shared, "a subscription")?;
    let body = parse_body(body)?;
    let now = now_ms();
    if body.get("candidate_id").is_some() {
        connect_candidate(&body, now, shared)
    } else {
        connect_keep(&body, now, shared)
    }
}

/// The display label a create request gives, else the caller's default.
fn label_or(body: &Value, fallback: impl FnOnce() -> String) -> String {
    body.get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.trim().is_empty())
        .map_or_else(fallback, |label| label.trim().to_string())
}

/// Connect an engine whose own status interface says it is signed in.
fn connect_candidate(
    body: &Value,
    now: i64,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    let candidate = required_text(body, "candidate_id", ID_LIMIT)?;
    let (provider, engine) = candidate
        .split_once(":cli:")
        .ok_or_else(|| (400, format!("{BAD_REQUEST}unknown candidate {candidate}")))?;
    if !ENGINES
        .iter()
        .any(|(id, known, _)| *id == engine && *known == provider)
    {
        return Err((400, format!("{BAD_REQUEST}unknown candidate {candidate}")));
    }
    let status = status(engine);
    if !status.logged_in {
        return Err((
            409,
            format!(
                "{engine} is not logged in: run `{}` in the engine's own environment, then \
                 discover again",
                sign_in_command(engine)
            ),
        ));
    }
    let pool = pool_id(provider, "cli", status.identity.as_deref(), Some(engine));
    let id = record_id(provider, "cli", &pool);
    let node = keep_node();
    let record = Record {
        id: id.clone(),
        provider: provider.to_string(),
        auth_method: status
            .auth_method
            .clone()
            .unwrap_or_else(|| "cli".to_string()),
        source: "cli".to_string(),
        engine: Some(engine.to_string()),
        label: label_or(body, || format!("{} ({engine})", engine_title(engine))),
        account: status.account.clone(),
        identity_known: status.identity.is_some(),
        plan: status.plan.clone(),
        allowed_models: Vec::new(),
        presets: presets(body)?,
        pool_id: pool,
        entry_id: None,
        node,
        slots_limit: slots_limit(body)?,
        created_at_ms: now,
        updated_at_ms: now,
        revoked_at_ms: None,
        reauth_required: false,
        last_probe: Some(Observation {
            at_ms: now,
            outcome: "ok".to_string(),
            detail: status.detail.clone(),
            expires_at_ms: status.expires_at_ms,
        }),
    };
    let saved = shared
        .subscriptions
        .insert(record, |records| {
            if records.iter().any(|record| record.id == id) {
                return Err("this subscription is already connected".to_string());
            }
            Ok(())
        })
        .map_err(|why| (409, why))?;
    let keep = keep_state();
    Ok((
        201,
        json!({ "subscription": view_record(&saved, &keep, now).to_value() }),
    ))
}

/// Link one Keep entry as a shared pool: the entry id, never its value.
fn connect_keep(body: &Value, now: i64, shared: &Shared) -> Result<(u16, Value), (u16, String)> {
    let provider = required_text(body, "provider", ID_LIMIT)?;
    let source = required_text(body, "source", 16)?;
    if source != "keep" {
        return Err((
            400,
            format!("{BAD_REQUEST}source is `cli` (use candidate_id) or `keep`"),
        ));
    }
    let entry_id = required_text(body, "entry_id", ID_LIMIT)?;
    if !entry_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
    {
        return Err((
            400,
            format!("{BAD_REQUEST}an entry id is letters, digits, dot, underscore, colon or dash"),
        ));
    }
    let pool = keep_pool(&provider, &entry_id);
    let node = keep_node();
    let record = Record {
        id: record_id(&provider, "keep", &pool),
        provider: provider.clone(),
        auth_method: "keep-route".to_string(),
        source: "keep".to_string(),
        engine: None,
        label: label_or(body, || format!("Keep entry {entry_id}")),
        account: None,
        identity_known: true,
        plan: None,
        allowed_models: Vec::new(),
        presets: presets(body)?,
        pool_id: pool.clone(),
        entry_id: Some(entry_id),
        node,
        slots_limit: slots_limit(body)?,
        created_at_ms: now,
        updated_at_ms: now,
        revoked_at_ms: None,
        reauth_required: false,
        last_probe: None,
    };
    let saved = shared
        .subscriptions
        .insert(record, |records| {
            if records.iter().any(|record| record.pool_id == pool) {
                return Err("this shared pool is already connected".to_string());
            }
            Ok(())
        })
        .map_err(|why| (409, why))?;
    let keep = keep_state();
    Ok((
        201,
        json!({ "subscription": view_record(&saved, &keep, now).to_value() }),
    ))
}

/// The title an engine's status line uses.
fn engine_title(engine: &str) -> &str {
    ENGINES
        .iter()
        .find(|(id, _, _)| *id == engine)
        .map_or(engine, |(_, _, title)| *title)
}

fn verify_body(
    id: &str,
    body: &[u8],
    access: &AuthPrincipal,
    request: &Request,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    authorize_mutation_request(request, access, shared, "a subscription verification")?;
    let body = parse_body(body)?;
    let paid = body.get("probe").and_then(Value::as_str) == Some("paid");
    if paid {
        let allowed = body.get("allow_paid").and_then(Value::as_bool) == Some(true);
        if !allowed {
            return Err((403, PAID_NEEDS_PERMISSION.to_string()));
        }
        return Err((501, PAID_UNSUPPORTED.to_string()));
    }
    let now = now_ms();
    let keep = keep_state();
    let observation = shared
        .subscriptions
        .change(id, |record| {
            let observation = observe(record, &keep, now);
            record.last_probe = Some(observation.clone());
            record.updated_at_ms = now;
            Ok(observation)
        })
        .map_err(|why| (404, why))?;
    let (records, _) = shared.subscriptions.snapshot();
    let record = records
        .iter()
        .find(|record| record.id == id)
        .ok_or_else(|| (404, format!("no subscription {id}")))?;
    Ok((
        200,
        json!({
            "subscription": view_record(record, &keep, now).to_value(),
            "observed": observation,
        }),
    ))
}

fn reauth_body(
    id: &str,
    access: &AuthPrincipal,
    request: &Request,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    authorize_mutation_request(request, access, shared, "a subscription reauthentication")?;
    let now = now_ms();
    let (record, sign_in) = shared
        .subscriptions
        .change(id, |record| {
            record.reauth_required = true;
            record.updated_at_ms = now;
            Ok((record.clone(), sign_in_for(record)))
        })
        .map_err(|why| (404, why))?;
    Ok((
        200,
        json!({
            "subscription_id": record.id,
            "reauth_required": true,
            "sign_in": sign_in,
            "note": "Spawn does not run a sign-in for you: the command runs in the engine's own \
                     environment, and the next verification reads its status",
        }),
    ))
}

fn revoke_body(
    id: &str,
    body: &[u8],
    access: &AuthPrincipal,
    request: &Request,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    authorize_mutation_request(request, access, shared, "a subscription revocation")?;
    let body = parse_body(body)?;
    let confirmed = body.get("confirm").and_then(Value::as_bool) == Some(true)
        || body.get("confirm").and_then(Value::as_str) == Some("revoke");
    if !confirmed {
        return Err((
            400,
            format!("{BAD_REQUEST}revocation needs \"confirm\": true"),
        ));
    }
    let now = now_ms();
    let keep = keep_state();
    let (record, was_revoked) = shared
        .subscriptions
        .change(id, |record| {
            let was_revoked = record.revoked_at_ms.is_some();
            record.revoked_at_ms.get_or_insert(now);
            record.reauth_required = false;
            record.updated_at_ms = now;
            Ok((record.clone(), was_revoked))
        })
        .map_err(|why| (404, why))?;
    let leases = leases_for(&keep, &record.pool_id);
    let in_flight: Vec<Value> = leases
        .iter()
        .map(|lease| {
            json!({
                "lease_id": lease.lease_id,
                "node": lease.node,
                "session": lease.session,
                "expires_at_ms": lease.expires_at_ms,
            })
        })
        .collect();
    Ok((
        200,
        json!({
            "subscription": view_record(&record, &keep, now).to_value(),
            "already_revoked": was_revoked,
            "new_leases": "stopped",
            "in_flight": in_flight,
            "in_flight_note": "no new lease is requested for this subscription; a lease already \
                               held ends at its own expires_at_ms",
        }),
    ))
}

/// The sign-in a record needs, from its engine or its source.
fn sign_in_for(record: &Record) -> Value {
    if record.source == "keep" {
        json!({
            "command": "keep put",
            "note": "put the credential on the owner's machine; Keep delivers it to this node's \
                     agent, and the next verification reads its state",
        })
    } else {
        let engine = record.engine.as_deref().unwrap_or("claude");
        json!({
            "command": sign_in_command(engine),
            "note": "run it in the engine's own environment; Spawn copies no credential",
        })
    }
}

/// One zero-cost observation of a record.
fn observe(record: &Record, keep: &KeepRead, now: i64) -> Observation {
    if record.source == "keep" {
        return keep_observation(record, keep, now);
    }
    let Some(engine) = record.engine.as_deref() else {
        return Observation {
            at_ms: now,
            outcome: "unknown".to_string(),
            detail: Some("no supported status interface for this provider".to_string()),
            expires_at_ms: None,
        };
    };
    let status = status(engine);
    let outcome = if status.logged_in {
        if status.expires_at_ms.is_some_and(|expires| expires <= now) {
            "expired"
        } else {
            "ok"
        }
    } else if status
        .detail
        .as_deref()
        .is_some_and(|detail| detail.contains("not started"))
    {
        "offline"
    } else {
        "auth_failed"
    };
    Observation {
        at_ms: now,
        outcome: outcome.to_string(),
        detail: status.detail,
        expires_at_ms: status.expires_at_ms,
    }
}

/// A Keep record's observation: connected and fresh is `ok` only when the
/// entry has a live lease; otherwise the account is connected but its use
/// is unobserved (`unknown`).
fn keep_observation(record: &Record, keep: &KeepRead, now: i64) -> Observation {
    let KeepRead::State {
        state,
        last_contact_ms,
    } = keep
    else {
        let KeepRead::Unavailable(why) = keep else {
            unreachable!()
        };
        return Observation {
            at_ms: now,
            outcome: "offline".to_string(),
            detail: Some(sanitize(why)),
            expires_at_ms: None,
        };
    };
    if state.mode != "connected" {
        return Observation {
            at_ms: now,
            outcome: "offline".to_string(),
            detail: Some(format!("Keep agent mode is {}", state.mode)),
            expires_at_ms: None,
        };
    }
    if last_contact_ms.is_some_and(|at| (now - at).abs() > KEEP_STALE_MS) {
        return Observation {
            at_ms: now,
            outcome: "offline".to_string(),
            detail: Some("Keep's last contact is stale (clock skew or no network)".to_string()),
            expires_at_ms: None,
        };
    }
    let entry = record.entry_id.as_deref().unwrap_or_default();
    let lease = state
        .held
        .iter()
        .map(|held| &held.lease)
        .find(|lease| lease.entry_id == entry);
    match lease {
        Some(lease) => Observation {
            at_ms: now,
            outcome: "ok".to_string(),
            detail: Some(format!("held by {} ({})", lease.node, lease.route)),
            expires_at_ms: lease.expires_at.as_deref().and_then(parse_rfc3339_ms),
        },
        None => Observation {
            at_ms: now,
            outcome: "unknown".to_string(),
            detail: Some("connected; no live lease on this node".to_string()),
            expires_at_ms: None,
        },
    }
}

/// The leases a record's pool holds.
fn leases_for(keep: &KeepRead, pool: &str) -> Vec<LeaseView> {
    let KeepRead::State { state, .. } = keep else {
        return Vec::new();
    };
    state
        .held
        .iter()
        .map(|held| &held.lease)
        .filter(|lease| keep_pool(&lease_provider(lease), &lease.entry_id) == pool)
        .map(|lease| LeaseView {
            lease_id: lease.lease_id.clone(),
            entry_id: lease.entry_id.clone(),
            provider: lease_provider(lease),
            node: lease.node.clone(),
            session: lease.session.clone(),
            route: lease.route.clone(),
            issued_at_ms: lease.issued_at.as_deref().and_then(parse_rfc3339_ms),
            expires_at_ms: lease.expires_at.as_deref().and_then(parse_rfc3339_ms),
        })
        .collect()
}

fn parse_body(body: &[u8]) -> Result<Value, (u16, String)> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(body)
        .map_err(|error| (400, format!("{BAD_REQUEST}the body is not JSON: {error}")))
}

fn required_text(body: &Value, key: &str, limit: usize) -> Result<String, (u16, String)> {
    let text = body
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| (400, format!("{BAD_REQUEST}\"{key}\" is required")))?;
    if text.len() > limit {
        return Err((
            400,
            format!("{BAD_REQUEST}\"{key}\" is at most {limit} bytes"),
        ));
    }
    Ok(text.to_string())
}

fn presets(body: &Value) -> Result<Vec<String>, (u16, String)> {
    let mut out = BTreeSet::new();
    for preset in body
        .get("presets")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let preset = preset
            .as_str()
            .map(str::trim)
            .filter(|preset| !preset.is_empty())
            .ok_or_else(|| (400, format!("{BAD_REQUEST}presets are names")))?;
        if preset.len() > 64 {
            return Err((
                400,
                format!("{BAD_REQUEST}a preset name is at most 64 bytes"),
            ));
        }
        out.insert(preset.to_string());
    }
    Ok(out.into_iter().collect())
}

fn slots_limit(body: &Value) -> Result<Option<u32>, (u16, String)> {
    match body.get("slots_limit") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let slots = value
                .as_u64()
                .and_then(|slots| u32::try_from(slots).ok())
                .filter(|slots| (1..=1024).contains(slots))
                .ok_or_else(|| (400, format!("{BAD_REQUEST}slots_limit is 1 to 1024")))?;
            Ok(Some(slots))
        }
    }
}

/// One lease in an answer.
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

/// One subscription's answer.
#[derive(Debug, Clone, Serialize)]
struct SubscriptionView {
    id: String,
    provider: String,
    source: String,
    auth_method: String,
    engine: Option<String>,
    label: String,
    account: Option<String>,
    identity: &'static str,
    plan: Option<String>,
    allowed_models: Vec<String>,
    presets: Vec<String>,
    pool_id: String,
    shared_pool: bool,
    node: Option<String>,
    state: &'static str,
    availability: &'static str,
    unavailable_reason: Option<String>,
    quota: QuotaView,
    slots: SlotsView,
    leases: Vec<LeaseView>,
    observed_at_ms: Option<i64>,
    next_probe_at_ms: Option<i64>,
    created_at_ms: i64,
    updated_at_ms: i64,
    revoked_at_ms: Option<i64>,
}

impl SubscriptionView {
    fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({ "error": "subscription" }))
    }
}

/// What is known about the quota: never a number without an official
/// source.
#[derive(Debug, Clone, Serialize)]
struct QuotaView {
    source: &'static str,
    status: &'static str,
    available: Option<bool>,
    observed_at_ms: Option<i64>,
    next_probe_at_ms: Option<i64>,
    detail: Option<String>,
}

/// Concurrency as observed.
#[derive(Debug, Clone, Serialize)]
struct SlotsView {
    in_use: u32,
    limit: Option<u32>,
    check: &'static str,
}

/// One record's answer.
fn view_record(record: &Record, keep: &KeepRead, now: i64) -> SubscriptionView {
    let leases = leases_for(keep, &record.pool_id);
    let (availability, reason) = availability(record, keep, now, &leases);
    let observed = record.last_probe.as_ref().map(|probe| probe.at_ms);
    let source = match record.source.as_str() {
        "keep" => "keep",
        _ => "cli-status",
    };
    let quota_status = match reason.as_deref() {
        Some("revoked" | "reauthentication required") => "unknown",
        _ if record
            .last_probe
            .as_ref()
            .is_some_and(|probe| probe.outcome == "expired") =>
        {
            "expired"
        }
        _ if record
            .last_probe
            .as_ref()
            .is_some_and(|probe| now - probe.at_ms > PROBE_TTL_MS) =>
        {
            "stale"
        }
        _ => "unknown",
    };
    let quoted = leases.len().try_into().unwrap_or(u32::MAX);
    let slots_check = if record.source != "keep" && leases.is_empty() {
        // A local CLI login has no lease to count; its concurrency is not
        // observed, whatever limit the person set.
        "unknown"
    } else {
        match record.slots_limit {
            Some(limit) if quoted > limit => "over_capacity",
            Some(limit) if quoted == limit => "full",
            Some(_) => "ok",
            None => "unknown",
        }
    };
    SubscriptionView {
        id: record.id.clone(),
        provider: record.provider.clone(),
        source: record.source.clone(),
        auth_method: record.auth_method.clone(),
        engine: record.engine.clone(),
        label: record.label.clone(),
        account: record.account.clone(),
        identity: if record.identity_known {
            "known"
        } else {
            "unknown"
        },
        plan: record.plan.clone(),
        allowed_models: record.allowed_models.clone(),
        presets: record.presets.clone(),
        pool_id: record.pool_id.clone(),
        shared_pool: false,
        node: record.node.clone().or_else(|| {
            leases
                .first()
                .map(|lease| lease.node.clone())
                .filter(|node| !node.is_empty())
        }),
        state: if record.revoked_at_ms.is_some() {
            "revoked"
        } else if record.reauth_required {
            "reauth_required"
        } else {
            "active"
        },
        availability,
        unavailable_reason: reason,
        quota: QuotaView {
            source,
            status: quota_status,
            available: None,
            observed_at_ms: observed,
            next_probe_at_ms: observed.map(|at| at + PROBE_TTL_MS),
            detail: Some("no official quota interface: the amount is unknown".to_string()),
        },
        slots: SlotsView {
            in_use: quoted,
            limit: record.slots_limit,
            check: slots_check,
        },
        leases,
        observed_at_ms: observed,
        next_probe_at_ms: observed.map(|at| at + PROBE_TTL_MS),
        created_at_ms: record.created_at_ms,
        updated_at_ms: record.updated_at_ms,
        revoked_at_ms: record.revoked_at_ms,
    }
}

/// Whether a record may be used now, and why not.
fn availability(
    record: &Record,
    keep: &KeepRead,
    now: i64,
    leases: &[LeaseView],
) -> (&'static str, Option<String>) {
    if record.revoked_at_ms.is_some() {
        return ("unavailable", Some("revoked".to_string()));
    }
    if record.reauth_required {
        return ("unavailable", Some("reauthentication required".to_string()));
    }
    let Some(probe) = &record.last_probe else {
        return (
            "unknown",
            Some("not observed yet; run a verification".to_string()),
        );
    };
    if probe.outcome == "auth_failed" {
        return (
            "unavailable",
            Some(
                probe
                    .detail
                    .clone()
                    .unwrap_or_else(|| "authentication failed".to_string()),
            ),
        );
    }
    if probe.outcome == "expired" || probe.expires_at_ms.is_some_and(|expires| expires <= now) {
        return ("expired", Some("the login expired".to_string()));
    }
    if probe.outcome == "offline" {
        return (
            "unavailable",
            Some(
                probe
                    .detail
                    .clone()
                    .unwrap_or_else(|| "the provider is unreachable".to_string()),
            ),
        );
    }
    if now - probe.at_ms > PROBE_TTL_MS {
        return (
            "unknown",
            Some(format!(
                "the last observation is older than {} s; verify again",
                PROBE_TTL_MS / 1_000
            )),
        );
    }
    if record.source == "keep" {
        let KeepRead::State { state, .. } = keep else {
            return (
                "unavailable",
                Some("the Keep agent is unavailable".to_string()),
            );
        };
        if state.mode != "connected" {
            return (
                "unavailable",
                Some(format!("the Keep agent is {}", state.mode)),
            );
        }
        if leases.is_empty() {
            return (
                "unknown",
                Some("connected; no live lease on this node".to_string()),
            );
        }
        if load_keep_skew(keep, now) {
            return (
                "unavailable",
                Some("this host's clock and Keep's disagree".to_string()),
            );
        }
    }
    ("available", None)
}

/// Whether Keep's last contact and this host's clock are too far apart.
fn load_keep_skew(keep: &KeepRead, now: i64) -> bool {
    matches!(
        keep,
        KeepRead::State {
            last_contact_ms: Some(at),
            ..
        } if (now - at).abs() > CLOCK_SKEW_LIMIT_MS
    )
}

/// The aggregate answer: records, leases Keep holds, pools counted once.
fn view(records: &[Record], keep: &KeepRead, now: i64, storage_error: Option<&str>) -> Value {
    let (mut views, observed) = observed_views(records, keep, now);
    shared_pools(&mut views);
    let pools = pools(&views);
    let available_pools = pools
        .iter()
        .filter(|pool| pool.get("available").and_then(Value::as_bool) == Some(true))
        .count();
    let in_use = observed.len().try_into().unwrap_or(u32::MAX);
    let keep_node = match keep {
        KeepRead::State { state, .. } => json!(state.node),
        KeepRead::Unavailable(_) => Value::Null,
    };
    json!({
        "generated_at_ms": now,
        "storage": {
            "durable": storage_error.is_none(),
            "error": storage_error,
        },
        "sources": {
            "keep": keep_source(keep, now, &observed),
            "cli": {
                "interfaces": ENGINES.iter().map(|(engine, provider, title)| json!({
                    "engine": engine,
                    "provider": provider,
                    "title": title,
                    "status": "supported",
                    "paid": false,
                    "sign_in": sign_in_command(engine),
                })).collect::<Vec<_>>(),
            },
        },
        "subscriptions": views,
        "pools": pools,
        "counts": {
            "subscriptions": views.len(),
            "pools": pools.len(),
            "available_pools": available_pools,
            "leases_in_use": in_use,
        },
        "keep_node": keep_node,
    })
}

/// Every subscription's answer, the recorded ones and the Keep leases this
/// node holds that no record names, with the leases the agent reported.
fn observed_views(
    records: &[Record],
    keep: &KeepRead,
    now: i64,
) -> (Vec<SubscriptionView>, Vec<LeaseView>) {
    let mut views: Vec<SubscriptionView> = records
        .iter()
        .map(|record| view_record(record, keep, now))
        .collect();
    let mut observed = Vec::new();
    let mut known_pools: BTreeSet<String> = records
        .iter()
        .map(|record| record.pool_id.clone())
        .collect();
    let KeepRead::State { state, .. } = keep else {
        return (views, observed);
    };
    for held in &state.held {
        let lease = &held.lease;
        let provider = lease_provider(lease);
        let pool = keep_pool(&provider, &lease.entry_id);
        observed.push(LeaseView {
            lease_id: lease.lease_id.clone(),
            entry_id: lease.entry_id.clone(),
            provider: provider.clone(),
            node: lease.node.clone(),
            session: lease.session.clone(),
            route: lease.route.clone(),
            issued_at_ms: lease.issued_at.as_deref().and_then(parse_rfc3339_ms),
            expires_at_ms: lease.expires_at.as_deref().and_then(parse_rfc3339_ms),
        });
        if known_pools.insert(pool.clone()) {
            let synthetic = synthetic_record(&provider, lease, &pool, now);
            views.push(view_record(&synthetic, keep, now));
        }
    }
    (views, observed)
}

/// The record a held lease makes when no configured subscription names its
/// pool: observed, not written to the store.
fn synthetic_record(provider: &str, lease: &KeepLease, pool: &str, now: i64) -> Record {
    Record {
        id: record_id(provider, "keep", pool),
        provider: provider.to_string(),
        auth_method: "keep-route".to_string(),
        source: "keep".to_string(),
        engine: None,
        label: format!("Keep entry {}", lease.entry_id),
        account: None,
        identity_known: true,
        plan: None,
        allowed_models: Vec::new(),
        presets: Vec::new(),
        pool_id: pool.to_string(),
        entry_id: Some(lease.entry_id.clone()),
        node: Some(lease.node.clone()),
        slots_limit: None,
        created_at_ms: now,
        updated_at_ms: now,
        revoked_at_ms: None,
        reauth_required: false,
        last_probe: Some(Observation {
            at_ms: now,
            outcome: "ok".to_string(),
            detail: Some("observed on the Keep agent".to_string()),
            expires_at_ms: lease.expires_at.as_deref().and_then(parse_rfc3339_ms),
        }),
    }
}

/// The Keep source's answer: its node, mode, last contact, clock skew and
/// the leases it holds.
fn keep_source(keep: &KeepRead, now: i64, observed: &[LeaseView]) -> Value {
    match keep {
        KeepRead::Unavailable(why) => json!({
            "available": false,
            "reason": why,
            "node": Value::Null,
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
            json!({
                "available": state.mode == "connected"
                    && skew.is_none_or(|skew| skew.abs() <= KEEP_STALE_MS),
                "reason": if state.mode == "connected" { Value::Null }
                          else { json!(format!("mode {}", state.mode)) },
                "node": state.node,
                "last_contact_ms": last_contact_ms,
                "clock_skew_ms": skew,
                "stale": skew.is_some_and(|skew| skew.abs() > KEEP_STALE_MS),
                "leases": observed,
            })
        }
    }
}

/// Mark every view in a pool of more than one as sharing it.
fn shared_pools(views: &mut [SubscriptionView]) {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for view in views.iter() {
        *counts.entry(view.pool_id.clone()).or_default() += 1;
    }
    for view in views.iter_mut() {
        view.shared_pool = counts.get(&view.pool_id).is_some_and(|count| *count > 1);
    }
}

/// One pool's answer: its members, its nodes, its slots, and whether it is
/// available -- once, however many presets name it.
fn pools(views: &[SubscriptionView]) -> Vec<Value> {
    let mut by_pool: BTreeMap<&str, Vec<&SubscriptionView>> = BTreeMap::new();
    for view in views {
        by_pool.entry(view.pool_id.as_str()).or_default().push(view);
    }
    by_pool
        .into_iter()
        .map(|(pool, members)| {
            let available = members
                .iter()
                .find(|member| member.availability == "available");
            let in_use: u32 = members
                .iter()
                .map(|member| member.slots.in_use)
                .max()
                .unwrap_or(0);
            let limit = members.iter().filter_map(|member| member.slots.limit).min();
            let nodes: BTreeSet<&str> = members
                .iter()
                .filter_map(|member| member.node.as_deref())
                .collect();
            let check = if members.iter().any(|member| member.slots.check == "unknown") {
                "unknown"
            } else {
                match limit {
                    Some(limit) if in_use > limit => "over_capacity",
                    Some(limit) if in_use == limit => "full",
                    Some(_) => "ok",
                    None => "unknown",
                }
            };
            json!({
                "id": pool,
                "provider": members[0].provider,
                "available": available.is_some(),
                "availability": available
                    .map_or("unavailable", |member| member.availability),
                "unavailable_reason": available
                    .map_or_else(|| members[0].unavailable_reason.clone(), |_| None),
                "counted_once": true,
                "presets": members
                    .iter()
                    .flat_map(|member| member.presets.iter().cloned())
                    .collect::<BTreeSet<String>>()
                    .into_iter()
                    .collect::<Vec<String>>(),
                "subscriptions": members.iter().map(|member| member.id.clone()).collect::<Vec<_>>(),
                "nodes": nodes.into_iter().collect::<Vec<_>>(),
                "slots": { "in_use": in_use, "limit": limit, "check": check },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(source: &str, now: i64, outcome: &str) -> Record {
        Record {
            id: "anthropic-cli-000000000000".to_string(),
            provider: "anthropic".to_string(),
            auth_method: "oauth_token".to_string(),
            source: source.to_string(),
            engine: (source != "keep").then(|| "claude".to_string()),
            label: "Claude Code (claude)".to_string(),
            account: Some("a***@example.com".to_string()),
            identity_known: false,
            plan: None,
            allowed_models: Vec::new(),
            presets: Vec::new(),
            pool_id: "anthropic:cli:claude:unidentified".to_string(),
            entry_id: None,
            node: None,
            slots_limit: Some(1),
            created_at_ms: now,
            updated_at_ms: now,
            revoked_at_ms: None,
            reauth_required: false,
            last_probe: Some(Observation {
                at_ms: now,
                outcome: outcome.to_string(),
                detail: None,
                expires_at_ms: None,
            }),
        }
    }

    fn unchecked() -> KeepRead {
        KeepRead::Unavailable("no agent in tests".to_string())
    }

    #[test]
    fn a_masked_account_keeps_no_raw_identifier() {
        assert_eq!(mask_account("alice@example.com"), "a***@example.com");
        assert_eq!(mask_account("abcdef"), "ab***f");
        assert_eq!(mask_account("abc"), "***");
        assert!(!mask_account("alice@example.com").contains("alice"));
    }

    #[test]
    fn identifiers_are_stable_and_do_not_reveal_their_input() {
        let one = stable_hash("alice@example.com");
        assert_eq!(one, stable_hash("alice@example.com"));
        assert_eq!(one.len(), 16);
        assert!(!one.contains("alice"));
        assert_ne!(one, stable_hash("bob@example.com"));
        assert_eq!(
            pool_id("anthropic", "cli", None, Some("claude")),
            "anthropic:cli:claude:unidentified"
        );
        assert_eq!(keep_pool("google", "agy-neon-2"), "google:keep:agy-neon-2");
    }

    #[test]
    fn a_known_account_is_one_pool_across_nodes_and_never_written() {
        let one = pool_id(
            "anthropic",
            "cli",
            Some("alice@example.com"),
            Some("claude"),
        );
        assert_eq!(
            one,
            pool_id(
                "anthropic",
                "cli",
                Some("alice@example.com"),
                Some("claude")
            )
        );
        assert_ne!(
            one,
            pool_id("anthropic", "cli", Some("bob@example.com"), Some("claude"))
        );
        assert_ne!(
            one,
            pool_id("anthropic", "cli", None, Some("claude")),
            "an unidentified pool never merges with a known account"
        );
        assert!(!one.contains("alice"));
        assert!(!one.contains("example.com"));
    }

    #[test]
    fn keep_clock_skew_makes_the_source_unavailable() {
        let now = 1_000_000_000;
        let keep = KeepRead::State {
            state: KeepState {
                node: "n252".to_string(),
                mode: "connected".to_string(),
                last_contact: None,
                held: Vec::new(),
            },
            last_contact_ms: Some(now - KEEP_STALE_MS - 1),
        };
        let source = keep_source(&keep, now, &[]);
        assert_eq!(source["available"], false);
        assert_eq!(source["stale"], true);
        assert_eq!(source["clock_skew_ms"], KEEP_STALE_MS + 1);
        let future = KeepRead::State {
            state: KeepState {
                node: "n252".to_string(),
                mode: "connected".to_string(),
                last_contact: None,
                held: Vec::new(),
            },
            last_contact_ms: Some(now + KEEP_STALE_MS + 1),
        };
        assert_eq!(keep_source(&future, now, &[])["stale"], true);
    }

    #[test]
    fn availability_is_never_guessed() {
        let now = 1_000_000;
        let cli = record("cli", now, "ok");
        assert_eq!(
            availability(&cli, &unchecked(), now, &[]),
            ("available", None)
        );
        let mut failed = cli.clone();
        failed.last_probe = Some(Observation {
            at_ms: now,
            outcome: "auth_failed".to_string(),
            detail: Some("claude auth status says not logged in".to_string()),
            expires_at_ms: None,
        });
        assert_eq!(
            availability(&failed, &unchecked(), now, &[]).0,
            "unavailable"
        );
        let mut offline = cli.clone();
        offline.last_probe = Some(Observation {
            at_ms: now,
            outcome: "offline".to_string(),
            detail: Some("not started".to_string()),
            expires_at_ms: None,
        });
        assert_eq!(
            availability(&offline, &unchecked(), now, &[]).0,
            "unavailable"
        );
        let mut expired = cli.clone();
        expired.last_probe = Some(Observation {
            at_ms: now,
            outcome: "ok".to_string(),
            detail: None,
            expires_at_ms: Some(now - 1),
        });
        assert_eq!(availability(&expired, &unchecked(), now, &[]).0, "expired");
        let stale = record("cli", now - PROBE_TTL_MS - 1, "ok");
        assert_eq!(availability(&stale, &unchecked(), now, &[]).0, "unknown");
        let mut revoked = cli.clone();
        revoked.revoked_at_ms = Some(now);
        assert_eq!(
            availability(&revoked, &unchecked(), now, &[]).0,
            "unavailable"
        );
        assert_eq!(availability(&cli, &unchecked(), now, &[]).0, "available");
    }

    #[test]
    fn a_shared_pool_is_counted_once() {
        let now = 1_000_000;
        let mut first = record("cli", now, "ok");
        let mut second = first.clone();
        second.id = "anthropic-cli-111111111111".to_string();
        second.presets = vec!["default".to_string()];
        first.presets = vec!["cheap".to_string()];
        let keep = unchecked();
        let view = view(&[first.clone(), second.clone()], &keep, now, None);
        let pools = view["pools"].as_array().expect("pools");
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0]["counted_once"], true);
        assert_eq!(pools[0]["available"], true);
        assert_eq!(
            pools[0]["slots"]["check"], "unknown",
            "a CLI login's concurrency is unobserved"
        );
        assert_eq!(view["counts"]["pools"], 1);
        assert_eq!(view["counts"]["available_pools"], 1);
        let presets = pools[0]["presets"].as_array().expect("presets");
        assert_eq!(presets.len(), 2);
    }

    #[test]
    fn revoking_stops_new_leases_and_names_when_the_held_ones_end() {
        let now = 1_000_000;
        let mut revoked = record("cli", now, "ok");
        revoked.revoked_at_ms = Some(now);
        let keep = KeepRead::State {
            state: KeepState {
                node: "n252".to_string(),
                mode: "connected".to_string(),
                last_contact: None,
                held: vec![KeepHeld {
                    lease: KeepLease {
                        lease_id: "kl_1".to_string(),
                        entry_id: "shared".to_string(),
                        kind: "claude_cli".to_string(),
                        route: "claude".to_string(),
                        node: "n252".to_string(),
                        session: Some("session_1".to_string()),
                        issued_at: Some("1970-01-01T00:16:30Z".to_string()),
                        expires_at: Some("1970-01-01T00:33:20Z".to_string()),
                    },
                }],
            },
            last_contact_ms: Some(now),
        };
        let leases = leases_for(&keep, "anthropic:keep:shared");
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].expires_at_ms, Some(2_000_000));
        assert_eq!(availability(&revoked, &keep, now, &leases).0, "unavailable");
        assert_eq!(
            availability(&revoked, &keep, now, &leases).1.as_deref(),
            Some("revoked")
        );
    }

    #[test]
    fn the_answer_holds_no_credential_shaped_field() {
        let now = 1_000_000;
        let view = view(&[record("cli", now, "ok")], &unchecked(), now, None);
        let text = view.to_string();
        for forbidden in [
            "\"api_key\":",
            "\"apikey\":",
            "\"secret\":",
            "\"token\":",
            "\"password\":",
            "\"credential\":",
            "\"authorization\":",
        ] {
            assert!(
                !text.to_ascii_lowercase().contains(forbidden),
                "{forbidden} must not appear: {text}"
            );
        }
        assert!(text.contains("a***@example.com"));
        assert!(!text.contains("alice@example.com"));
    }

    #[test]
    fn keep_state_parses_leases_and_times() {
        let state: KeepState = serde_json::from_str(
            r#"{"node":"n252","mode":"connected","last_contact":"2026-12-13T01:54:22.941577214Z",
                "held":[{"lease":{"lease_id":"kl_e4","entry_id":"agy-neon-2","kind":"agy_cli",
                "generation":2,"route":"agy","node":"n252","session":"agent-2f",
                "issued_at":"2026-12-13T01:35:49.004768558Z",
                "expires_at":"2026-12-13T01:58:18.847855374Z"},"dir":"/run/x"}]}"#,
        )
        .expect("state");
        assert_eq!(state.mode, "connected");
        assert_eq!(
            state.last_contact.as_deref().and_then(parse_rfc3339_ms),
            Some(1_797_126_862_941)
        );
        let lease = &state.held[0].lease;
        assert_eq!(lease_provider(lease), "google");
        assert_eq!(
            keep_pool("google", &lease.entry_id),
            "google:keep:agy-neon-2"
        );
    }

    #[test]
    fn claude_status_is_fail_closed() {
        let logged_in = claude_status(
            r#"{"loggedIn":true,"authMethod":"oauth_token","email":"alice@example.com",
                "subscriptionType":"max","loginExpiresAt":null}"#,
        );
        assert!(logged_in.logged_in);
        assert_eq!(logged_in.auth_method.as_deref(), Some("oauth_token"));
        assert_eq!(logged_in.account.as_deref(), Some("a***@example.com"));
        assert_eq!(logged_in.plan.as_deref(), Some("max"));
        let out = claude_status(r#"{"loggedIn":false}"#);
        assert!(!out.logged_in);
        assert!(out.detail.is_some());
        assert!(!codex_status("Not logged in").logged_in);
        assert!(codex_status("Logged in").logged_in);
    }

    #[test]
    fn rfc3339_reads_offsets_and_rejects_other_shapes() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:01.5Z"), Some(1_500));
        assert_eq!(
            parse_rfc3339_ms("2026-12-13T01:54:22.941577214Z"),
            Some(1_797_126_862_941)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-12-13T02:54:22.941+01:00"),
            Some(1_797_126_862_941)
        );
        assert_eq!(
            parse_rfc3339_ms("2024-02-29T23:59:59Z"),
            Some(1_709_251_199_000)
        );
        assert_eq!(parse_rfc3339_ms("2024-13-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_ms("not a time"), None);
    }

    #[test]
    fn the_store_round_trips_and_refuses_a_bad_file() {
        let dir = std::env::temp_dir().join(format!(
            "spawn-subscriptions-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("subscriptions.json");
        let store = Store::at(Some(path.clone()));
        let now = 1_000_000;
        store
            .insert(record("cli", now, "ok"), |_| Ok(()))
            .expect("insert");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("a***@example.com"));
        assert!(!text.contains("alice@example.com"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let reopened = Store::at(Some(path.clone()));
        assert_eq!(reopened.snapshot().0.len(), 1);
        std::fs::write(&path, "not json").expect("write");
        let broken = Store::at(Some(path));
        assert!(broken.insert(record("cli", now, "ok"), |_| Ok(())).is_err());
        let _ = std::fs::remove_file(&dir.join("subscriptions.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_paid_probe_needs_permission_before_it_is_even_unsupported() {
        assert!(PAID_NEEDS_PERMISSION.contains("allow_paid"));
        assert!(PAID_UNSUPPORTED.contains("zero-cost"));
    }
}
