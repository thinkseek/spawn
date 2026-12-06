//! Local HTTP/1.1-over-UDS IPC server (`spawn-ipc-v1`, Option B2; `docs/spawn-ipc-v1.md`)
//! and unified bounded PostgreSQL role connection pools shared with TCP `spawn serve`.
//!
//! Binds `$XDG_RUNTIME_DIR/spawn/core.sock` (or `--ipc-sock <path>`) atomically
//! (`flock` on `<sock>.lock` -> bind temp socket -> `chmod 0600` -> hard-link),
//! verifies Linux `SO_PEERCRED` (`peer_uid == geteuid()`), derives role-scoped
//! PostgreSQL URLs for `spawn_reader` / `spawn_human` / `spawn_node_gateway`
//! once at startup, drops the owner URL immediately, and isolates the four
//! admission pools with 1C/1G safe defaults: `reads(6)`, `writes(2)`, `node(6)`, `events(2)`.
//!
//! Under `spawn-core.socket` it serves the socket systemd passes
//! (`LISTEN_FDS`, at the same path, else it exits 78) instead of binding
//! one, so a connection made while the core restarts waits in the socket's
//! queue. Either way it holds `<sock>.lock` while it serves, so a second
//! core (one started by hand without `LISTEN_FDS`) cannot link its own
//! socket at the path; nor can one while `<sock>.systemd` says the socket
//! unit owns the path ([`socket_unit_marker`]). SIGTERM drains
//! ([`crate::serve::drain`]): the accept loop stops, each client taken is
//! answered once ([`admit`]) and no later request is, a stream says
//! `event: restart`, the requests under way get at most
//! [`crate::serve::drain::GRACE`], the service manager is told
//! `STOPPING=1`, and it exits 0 (a socket it bound itself is removed).
//! SIGHUP reloads ([`crate::serve::reload`]).

mod admit;
mod events;
mod http;
mod node;
mod routes;
#[cfg(test)]
pub(in crate::serve) use routes::dispatch_ipc_with_pools_for_test;
#[cfg(test)]
mod tests;

use std::fs::{self, File};
use std::io::BufReader;
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::{FlockOperation, flock};
use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;
use zeroize::Zeroizing;

use self::admit::{Admissions, Answering};
use self::http::{ReadOutcome, read_request, write_json_error};
use self::routes::handle_connection_request;
use crate::serve::STATEMENT_TIMEOUT;
use crate::serve::drain;
use crate::serve::reload::{Reloader, StreamLimits};
use crate::{Flags, env_value};
use spawn_host::systemd::{Notice, Notify};

pub(crate) const ENV_READS_POOL: &str = "SPAWN_SERVE_READS_POOL";
pub(crate) const ENV_WRITES_POOL: &str = "SPAWN_SERVE_WRITES_POOL";
pub(crate) const ENV_NODE_POOL: &str = "SPAWN_SERVE_NODE_POOL";
pub(crate) const ENV_EVENTS_POOL: &str = "SPAWN_SERVE_EVENTS_POOL";
/// Issue #553: bounded wait for a free pooled connection, in milliseconds.
pub(crate) const ENV_POOL_WAIT_MS: &str = "SPAWN_SERVE_POOL_WAIT_MS";
pub(crate) const POOL_BUSY_PREFIX: &str = "busy: ";

pub(crate) const READS_POOL_SIZE: usize = 6;
pub(crate) const WRITES_POOL_SIZE: usize = 2;
pub(crate) const NODE_POOL_SIZE: usize = 6;
pub(crate) const EVENTS_POOL_SIZE: usize = 2;
pub(crate) const DEFAULT_POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest accepted acquire wait: 10 minutes. Beyond that an operator almost
/// certainly mis-set the value; fail closed at startup rather than park
/// requests for many minutes.
pub(crate) const MAX_POOL_WAIT_MS: u64 = 600_000;

const IDLE_TIMEOUT: Duration = Duration::from_mins(1);
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

static BIND_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Pool concurrency limits and queue wait timeout shared by TCP `spawn serve`
/// and UDS `spawn serve --ipc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PoolConfig {
    pub(crate) reads: usize,
    pub(crate) writes: usize,
    pub(crate) node: usize,
    pub(crate) events: usize,
    pub(crate) wait_timeout: Duration,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            reads: READS_POOL_SIZE,
            writes: WRITES_POOL_SIZE,
            node: NODE_POOL_SIZE,
            events: EVENTS_POOL_SIZE,
            wait_timeout: DEFAULT_POOL_WAIT_TIMEOUT,
        }
    }
}

impl PoolConfig {
    /// Parse `SPAWN_SERVE_{READS,WRITES,NODE,EVENTS}_POOL` fail-closed:
    /// any set value must parse cleanly as an integer `>= 1`. The acquire
    /// wait is `SPAWN_SERVE_POOL_WAIT_MS` (whole milliseconds in
    /// `1..=MAX_POOL_WAIT_MS`), defaulting to [`DEFAULT_POOL_WAIT_TIMEOUT`].
    pub(crate) fn from_env(env: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        Ok(Self {
            reads: parse_pool_size(&env, ENV_READS_POOL, READS_POOL_SIZE)?,
            writes: parse_pool_size(&env, ENV_WRITES_POOL, WRITES_POOL_SIZE)?,
            node: parse_pool_size(&env, ENV_NODE_POOL, NODE_POOL_SIZE)?,
            events: parse_pool_size(&env, ENV_EVENTS_POOL, EVENTS_POOL_SIZE)?,
            wait_timeout: parse_pool_wait_ms(&env)?,
        })
    }

    pub(crate) fn from_serve_pool_env(env: &crate::config::ServePoolEnv) -> Result<Self, String> {
        Self::from_env(|name| env.get(name).map(str::to_string))
    }
}

fn parse_pool_size(
    env: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: usize,
) -> Result<usize, String> {
    let Some(raw) = env(name) else {
        return Ok(default);
    };
    raw.trim()
        .parse::<usize>()
        .ok()
        .filter(|value| *value >= 1)
        .ok_or_else(|| format!("{name}={raw:?} must be an integer >= 1"))
}

/// Parse `SPAWN_SERVE_POOL_WAIT_MS`: unset/empty keeps the 10 s default; a
/// set value must be a whole number of milliseconds in `1..=MAX_POOL_WAIT_MS`
/// (so `0`, negatives, non-integers and absurd values fail closed at start).
fn parse_pool_wait_ms(env: &impl Fn(&str) -> Option<String>) -> Result<Duration, String> {
    let Some(raw) = env(ENV_POOL_WAIT_MS) else {
        return Ok(DEFAULT_POOL_WAIT_TIMEOUT);
    };
    let ms = raw
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|value| (1..=MAX_POOL_WAIT_MS).contains(value))
        .ok_or_else(|| {
            format!("{ENV_POOL_WAIT_MS}={raw:?} must be a whole number of milliseconds from 1 to {MAX_POOL_WAIT_MS}")
        })?;
    Ok(Duration::from_millis(ms))
}

/// Scoped role URLs derived once at startup; owner `SPAWN_DATABASE_URL` is
/// never retained on [`IpcState`] or [`crate::serve::Shared`].
pub(super) struct RoleUrls {
    pub(super) reader: Zeroizing<String>,
    pub(super) human: Zeroizing<String>,
    pub(super) node_gateway: Zeroizing<String>,
}

impl RoleUrls {
    pub(super) fn from_owner(owner_url: &str) -> Result<Self, String> {
        let passfile = crate::config::pg_passfile();
        let mut urls = spawn_postgres::role_urls_with_passfile(
            owner_url,
            &["spawn_reader", "spawn_human", "spawn_node_gateway"],
            passfile.as_deref(),
        )?;
        let node_gateway = Zeroizing::new(urls.pop().ok_or("missing spawn_node_gateway role url")?);
        let human = Zeroizing::new(urls.pop().ok_or("missing spawn_human role url")?);
        let reader = Zeroizing::new(urls.pop().ok_or("missing spawn_reader role url")?);
        Ok(Self {
            reader,
            human,
            node_gateway,
        })
    }

    pub(super) fn from_explicit(reader: String, human: String, node_gateway: String) -> Self {
        Self {
            reader: Zeroizing::new(reader),
            human: Zeroizing::new(human),
            node_gateway: Zeroizing::new(node_gateway),
        }
    }
}

/// Closed failure mode for bounded [`RoleConnPool`] admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PoolError {
    Busy(String),
    Backend(String),
}

impl PoolError {
    pub(crate) fn status_and_message(self) -> (u16, String) {
        match self {
            Self::Busy(message) => (503, message),
            Self::Backend(message) => (500, message),
        }
    }
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(msg) | Self::Backend(msg) => f.write_str(msg),
        }
    }
}

struct PoolState {
    idle: Vec<PostgresStore>,
    in_use: usize,
}

/// Unified, bounded, warm-reusing PostgreSQL connection pool for one role URL.
/// Enforces `idle.len() + in_use <= max`, finite queue waiting on saturation,
/// automatic eviction when [`PoolSlot::mark_broken`] / [`CheckedOutConn::mark_broken`]
/// or panic unwind / unhealthy backend check triggers, and closing evicted sockets
/// before releasing admission slots.
pub(crate) struct RoleConnPool {
    name: &'static str,
    url: Zeroizing<String>,
    max: usize,
    wait_timeout: Duration,
    state: Mutex<PoolState>,
    cond: Condvar,
    #[cfg(test)]
    open_conns: AtomicUsize,
    #[cfg(test)]
    peak_open_conns: AtomicUsize,
}

/// Bounded concurrency reservation on a [`RoleConnPool`]; connects lazily on
/// [`Self::ensure_connected`], reuses warm idle connections, and returns healthy
/// connections to the pool on drop (or evicts and closes broken/panicking ones
/// before waking waiting borrowers).
pub(crate) struct PoolSlot {
    pool: Arc<RoleConnPool>,
    conn: Option<PostgresStore>,
    reused: bool,
    broken: AtomicBool,
}

impl PoolSlot {
    pub(crate) fn ensure_connected(&mut self) -> Result<&PostgresStore, PoolError> {
        if self.conn.is_none() {
            let popped = {
                let mut guard = self
                    .pool
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                guard.idle.pop()
            };
            if let Some(store) = popped {
                self.reused = true;
                self.conn = Some(store);
            } else {
                let store = PostgresStore::connect_with_options(
                    &self.pool.url,
                    &crate::config::pg_connect_options(Some(STATEMENT_TIMEOUT)),
                )
                .map_err(|e| PoolError::Backend(e.to_string()))?;
                #[cfg(test)]
                self.pool.record_open_conn();
                self.reused = false;
                self.conn = Some(store);
            }
        }
        Ok(self
            .conn
            .as_ref()
            .expect("connection populated by ensure_connected"))
    }

    pub(crate) fn into_connected(mut self) -> Result<CheckedOutConn, PoolError> {
        self.ensure_connected()?;
        Ok(CheckedOutConn { slot: self })
    }

    pub(crate) fn mark_broken(&self) {
        self.broken.store(true, Ordering::Release);
    }

    pub(crate) fn is_broken(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }

    pub(crate) fn was_reused(&self) -> bool {
        self.reused
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.conn.is_some()
    }

    pub(crate) fn store(&self) -> &PostgresStore {
        self.conn
            .as_ref()
            .expect("pooled store slot present until drop")
    }
}

impl Drop for PoolSlot {
    fn drop(&mut self) {
        let conn = self.conn.take();
        let mut evict = self.broken.load(Ordering::Acquire) || std::thread::panicking();
        if !evict
            && let Some(ref store) = conn
            && store.backend_pid().is_err()
        {
            evict = true;
        }
        // Close evicted or broken sockets *before* decrementing `in_use` and waking
        // a waiting borrower so transient open sockets never exceed `self.pool.max`.
        let reusable = if evict {
            if let Some(store) = conn {
                drop(store);
                #[cfg(test)]
                self.pool.record_close_conn();
            }
            None
        } else {
            conn
        };
        let overflow = {
            let mut guard = self
                .pool
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(store) = reusable {
                if guard.idle.len() + guard.in_use <= self.pool.max {
                    guard.idle.push(store);
                    guard.in_use = guard.in_use.saturating_sub(1);
                    self.pool.cond.notify_one();
                    None
                } else {
                    Some(store)
                }
            } else {
                guard.in_use = guard.in_use.saturating_sub(1);
                self.pool.cond.notify_one();
                None
            }
        };
        if let Some(store) = overflow {
            drop(store);
            #[cfg(test)]
            self.pool.record_close_conn();
            let mut guard = self
                .pool
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.in_use = guard.in_use.saturating_sub(1);
            self.pool.cond.notify_one();
        }
    }
}

/// Connected lease checked out from a [`RoleConnPool`], auto-returned (or
/// evicted if marked broken, unhealthy, or unwound by panic) on drop.
pub(crate) struct CheckedOutConn {
    slot: PoolSlot,
}

impl CheckedOutConn {
    pub(crate) fn mark_broken(&self) {
        self.slot.mark_broken();
    }

    pub(crate) fn was_reused(&self) -> bool {
        self.slot.reused
    }

    #[cfg(test)]
    pub(crate) fn was_reused_for_test(&self) -> bool {
        self.slot.reused
    }
}

impl std::ops::Deref for CheckedOutConn {
    type Target = PostgresStore;

    fn deref(&self) -> &Self::Target {
        self.slot
            .conn
            .as_ref()
            .expect("checked-out connection present until drop")
    }
}

/// A database URL as a key that names it (`RoleConnPool::target`): equal
/// URLs give equal keys, and the key gives nothing of the URL back.
pub(crate) fn target_of(url: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    hasher.finish()
}

impl RoleConnPool {
    /// The database this pool connects to, as a key ([`target_of`] its URL):
    /// what the server keeps of one database's reads is never another's
    /// (serve/input_cache.rs).
    pub(crate) fn target(&self) -> u64 {
        target_of(&self.url)
    }

    pub(crate) fn new(
        name: &'static str,
        url: Zeroizing<String>,
        max: usize,
        wait_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            url,
            max: max.max(1),
            wait_timeout,
            state: Mutex::new(PoolState {
                idle: Vec::new(),
                in_use: 0,
            }),
            cond: Condvar::new(),
            #[cfg(test)]
            open_conns: AtomicUsize::new(0),
            #[cfg(test)]
            peak_open_conns: AtomicUsize::new(0),
        })
    }

    #[cfg(test)]
    fn record_open_conn(&self) {
        let now = self.open_conns.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak_open_conns.fetch_max(now, Ordering::AcqRel);
    }

    #[cfg(test)]
    fn record_close_conn(&self) {
        self.open_conns.fetch_sub(1, Ordering::AcqRel);
    }

    pub(crate) fn acquire_slot(self: &Arc<Self>, timeout: Duration) -> Result<PoolSlot, PoolError> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.in_use >= self.max {
            if timeout.is_zero() {
                return Err(PoolError::Busy(format!(
                    "busy: {} pool saturated (limit {})",
                    self.name, self.max
                )));
            }
            let deadline = Instant::now() + timeout;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(PoolError::Busy(format!(
                        "busy: {} pool saturated (limit {})",
                        self.name, self.max
                    )));
                }
                let (next, wait_res) = self
                    .cond
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next;
                if guard.in_use < self.max {
                    break;
                }
                if wait_res.timed_out() {
                    return Err(PoolError::Busy(format!(
                        "busy: {} pool saturated (limit {})",
                        self.name, self.max
                    )));
                }
            }
        }
        guard.in_use += 1;
        Ok(PoolSlot {
            pool: Arc::clone(self),
            conn: None,
            reused: false,
            broken: AtomicBool::new(false),
        })
    }

    pub(crate) fn acquire(self: &Arc<Self>) -> Result<PoolSlot, PoolError> {
        self.acquire_slot(self.wait_timeout)
    }

    pub(crate) fn checkout(self: &Arc<Self>) -> Result<CheckedOutConn, PoolError> {
        self.acquire_slot(self.wait_timeout)?.into_connected()
    }

    /// Verify reused idle sockets with `pg_backend_pid()` *before* dispatching SQL
    /// so stale/half-open backends are evicted without post-dispatch replay.
    pub(crate) fn checkout_verified(self: &Arc<Self>) -> Result<CheckedOutConn, PoolError> {
        for _ in 0..=self.max {
            let conn = self.checkout()?;
            if !conn.was_reused() || conn.backend_pid().is_ok() {
                return Ok(conn);
            }
            conn.mark_broken();
            drop(conn);
        }
        self.checkout()
    }

    #[cfg(test)]
    pub(crate) fn try_acquire_slot(self: &Arc<Self>) -> Option<PoolSlot> {
        self.acquire_slot(Duration::ZERO).ok()
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, usize) {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (guard.in_use, guard.idle.len())
    }

    #[cfg(test)]
    pub(crate) fn open_conns(&self) -> usize {
        self.open_conns.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn peak_open_conns(&self) -> usize {
        self.peak_open_conns.load(Ordering::Acquire)
    }
}

/// Run a strictly read-only `op` on a pooled connection, transparently retrying
/// once on a verified fresh connection when a reused idle backend fails `Unreachable`.
pub(crate) fn with_read<T>(
    pool: &Arc<RoleConnPool>,
    mut op: impl FnMut(&PostgresStore) -> Result<T, StoreError>,
) -> Result<T, (u16, String)> {
    let conn = pool.checkout().map_err(PoolError::status_and_message)?;
    match op(&conn) {
        Ok(value) => Ok(value),
        Err(first_err) => {
            conn.mark_broken();
            let retry_fresh = conn.was_reused() && matches!(first_err, StoreError::Unreachable(_));
            drop(conn);
            if !retry_fresh {
                return Err((500, first_err.to_string()));
            }
            let fresh = pool
                .checkout_verified()
                .map_err(PoolError::status_and_message)?;
            op(&fresh).map_err(|err| {
                fresh.mark_broken();
                (500, err.to_string())
            })
        }
    }
}

/// Run a non-idempotent or state-mutating `op` (`FnOnce`) at most ONCE after
/// verifying the connection is alive *before* SQL dispatch. Never replays after
/// SQL dispatch, and evicts broken connections immediately on error.
pub(crate) fn with_write<T>(
    pool: &Arc<RoleConnPool>,
    op: impl FnOnce(&PostgresStore) -> Result<T, StoreError>,
) -> Result<T, (u16, String)> {
    let conn = pool
        .checkout_verified()
        .map_err(PoolError::status_and_message)?;
    op(&conn).map_err(|err| {
        conn.mark_broken();
        (500, err.to_string())
    })
}

fn with_schema_search_path(url: &str, schema: &str) -> String {
    let sep = if url.contains('?') { "&" } else { "?" };
    format!("{url}{sep}options=-csearch_path%3D{schema}")
}

/// Unified control-plane pool container used by both TCP `spawn serve` and
/// UDS `spawn serve --ipc`.
pub(crate) struct ServePools {
    pub(crate) reader: Arc<RoleConnPool>,
    pub(crate) human: Option<Arc<RoleConnPool>>,
    pub(crate) node: Option<Arc<RoleConnPool>>,
    pub(crate) events: Arc<RoleConnPool>,
    pub(crate) events_hub: Arc<crate::serve::stream::Hub>,
}

impl ServePools {
    pub(super) fn from_urls(urls: &RoleUrls, config: PoolConfig) -> Arc<Self> {
        Arc::new(Self {
            reader: RoleConnPool::new(
                "reads",
                urls.reader.clone(),
                config.reads,
                config.wait_timeout,
            ),
            human: Some(RoleConnPool::new(
                "writes",
                urls.human.clone(),
                config.writes,
                config.wait_timeout,
            )),
            node: Some(RoleConnPool::new(
                "node",
                urls.node_gateway.clone(),
                config.node,
                config.wait_timeout,
            )),
            events: RoleConnPool::new(
                "events",
                urls.reader.clone(),
                config.events,
                config.wait_timeout,
            ),
            events_hub: Arc::new(crate::serve::stream::Hub::new(
                crate::serve::stream::CLIENT_BUFFER,
            )),
        })
    }

    pub(crate) fn from_serve_env(
        owner_url: Option<&str>,
        reader_override: Option<&str>,
        config: PoolConfig,
    ) -> Result<Option<Arc<Self>>, String> {
        let Some(owner) = owner_url.filter(|s| !s.trim().is_empty()) else {
            let Some(reader) = reader_override.filter(|s| !s.trim().is_empty()) else {
                return Ok(None);
            };
            let reader_url = Zeroizing::new(reader.to_string());
            return Ok(Some(Arc::new(Self {
                reader: RoleConnPool::new(
                    "reads",
                    reader_url.clone(),
                    config.reads,
                    config.wait_timeout,
                ),
                human: None,
                node: None,
                events: RoleConnPool::new("events", reader_url, config.events, config.wait_timeout),
                events_hub: Arc::new(crate::serve::stream::Hub::new(
                    crate::serve::stream::CLIENT_BUFFER,
                )),
            })));
        };
        let mut urls = RoleUrls::from_owner(owner)?;
        if let Some(reader) = reader_override.filter(|s| !s.trim().is_empty()) {
            urls.reader = Zeroizing::new(reader.to_string());
        }
        Ok(Some(Self::from_urls(&urls, config)))
    }

    pub(crate) fn ensure_stream_listener(self: &Arc<Self>) {
        let events_pool = Arc::clone(&self.events);
        self.events_hub.start_arc(move || {
            events_pool
                .checkout_verified()
                .map_err(|err| err.to_string())
        });
    }

    pub(super) fn human_pool(&self) -> &Arc<RoleConnPool> {
        self.human
            .as_ref()
            .expect("IPC server always initializes human pool")
    }

    pub(super) fn node_pool(&self) -> &Arc<RoleConnPool> {
        self.node
            .as_ref()
            .expect("IPC server always initializes node pool")
    }
}

impl Drop for ServePools {
    fn drop(&mut self) {
        self.events_hub.stop();
    }
}

pub(super) struct IpcState {
    pub(super) pools: Arc<ServePools>,
    pub(super) cas_root: PathBuf,
    pub(super) epoch: String,
    pub(super) agent_socket: Option<PathBuf>,
    pub(super) gateway_bridge: Option<crate::serve::attach::GatewayBridgeClient>,
    /// Requests being answered now ([`admit`]): a drain waits for them.
    admissions: Arc<Admissions>,
}

impl IpcState {
    #[cfg(test)]
    fn with_test_wait_timeout(
        urls: RoleUrls,
        cas_root: PathBuf,
        schema: Option<&str>,
        wait_timeout: Duration,
    ) -> Self {
        let config = PoolConfig {
            wait_timeout,
            ..PoolConfig::default()
        };
        Self::with_config(urls, cas_root, schema, config)
    }

    #[cfg(test)]
    pub(super) fn with_test_agent_socket(mut self, socket: PathBuf) -> Self {
        self.agent_socket = Some(socket);
        self
    }

    fn with_config(
        mut urls: RoleUrls,
        cas_root: PathBuf,
        schema: Option<&str>,
        config: PoolConfig,
    ) -> Self {
        if let Some(schema) = schema {
            urls = RoleUrls::from_explicit(
                with_schema_search_path(&urls.reader, schema),
                with_schema_search_path(&urls.human, schema),
                with_schema_search_path(&urls.node_gateway, schema),
            );
        }
        let pools = ServePools::from_urls(&urls, config);
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let epoch = format!("boot-{now_ms:x}-{}", std::process::id());
        Self {
            pools,
            cas_root,
            epoch,
            agent_socket: None,
            gateway_bridge: None,
            admissions: Arc::new(Admissions::default()),
        }
    }

    fn with_gateway_bridge(
        mut self,
        bridge: Option<crate::serve::attach::GatewayBridgeClient>,
    ) -> Self {
        self.gateway_bridge = bridge;
        self
    }
}

#[cfg(test)]
pub(crate) struct IpcServer {
    sock_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
    _lock_file: File,
}

#[cfg(test)]
impl Drop for IpcServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.sock_path);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

pub(crate) fn default_socket_path() -> Result<PathBuf, String> {
    if let Some(explicit) = env_value("SPAWN_IPC_SOCK") {
        return Ok(PathBuf::from(explicit));
    }
    let runtime = env_value("XDG_RUNTIME_DIR").ok_or_else(|| {
        "neither --ipc-sock/SPAWN_IPC_SOCK nor XDG_RUNTIME_DIR is set".to_string()
    })?;
    Ok(PathBuf::from(runtime).join("spawn").join("core.sock"))
}

pub(crate) fn default_cas_root() -> PathBuf {
    if let Some(cas) = env_value("SPAWN_CAS_ROOT") {
        return PathBuf::from(cas);
    }
    PathBuf::from("/var/lib/spawn/cas")
}

/// A file's device and inode: which file a path names now.
type FileId = (u64, u64);

fn file_id(path: &Path) -> Option<FileId> {
    fs::symlink_metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

/// Bind `sock_path` under its directory resolved ([`canonical_socket_path`])
/// and publish it, removing nothing that is there: take the exclusive
/// `flock` on sibling `.lock` ([`own_socket_path`]); refuse a path its
/// socket unit owns ([`socket_unit_marker`]), one that is not a socket, one
/// a socket listens on ([`listened_on`]), and a socket file left behind
/// (removing it could race `spawn-core.socket` replacing it, or take the
/// name of a listener this core cannot see); bind a temporary socket, set
/// mode `0600`, run `before_publish` on the listener (every setup of the
/// core's that can fail: one that fails publishes nothing), then publish
/// the socket with a hard link, which fails rather than replace a socket
/// bound at the path meanwhile. The temporary socket always goes. Gives
/// the listener, the lock, the published file, which the core removes at
/// its exit only while the path still names it ([`remove_published`]), and
/// what `before_publish` made.
pub(super) fn bind_uds<T>(
    sock_path: &Path,
    before_publish: impl FnOnce(&UnixListener) -> Result<T, String>,
) -> Result<(UnixListener, File, FileId, T), String> {
    let parent = sock_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("invalid socket path {}", sock_path.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod 0700 {}: {e}", parent.display()))?;
    let sock_path = canonical_socket_path(sock_path)?;
    let lock_file = own_socket_path(&sock_path)?;
    let marker = socket_unit_marker(&sock_path)?;
    if fs::symlink_metadata(&marker).is_ok() {
        return Err(format!(
            "spawn-core.socket owns {} ({} exists): start the core through its socket unit, or \
             stop spawn-core.socket first (it removes the marker; one left by a socket unit that \
             never stopped is removed by hand)",
            sock_path.display(),
            marker.display()
        ));
    }
    let existing = fs::symlink_metadata(&sock_path).ok();
    if existing
        .as_ref()
        .is_some_and(|meta| !meta.file_type().is_socket())
    {
        return Err(format!(
            "{} exists and is not a socket: left as it is and not bound over (check --ipc-sock \
             or SPAWN_IPC_SOCK)",
            sock_path.display()
        ));
    }
    // spawn-core.socket listens on the path while spawn-core.service is
    // stopped, and nobody holds the lock then: the path stays the socket
    // unit's, which hands its listener to the next core it starts.
    if listened_on(&sock_path) {
        return Err(format!(
            "a socket listens on {} already (spawn-core.socket, with spawn-core.service \
             stopped?): not bound over; start the core through its socket unit, or stop that \
             unit first",
            sock_path.display()
        ));
    }
    if existing.is_some() {
        return Err(format!(
            "a socket file is at {} already, with no listener this core can see: a core never \
             removes it (spawn-core.socket may be replacing it); stop spawn-core.socket, or \
             remove the file left behind, then start again",
            sock_path.display()
        ));
    }
    let sock_name = sock_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid socket filename {}", sock_path.display()))?;
    let seq = BIND_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path =
        sock_path.with_file_name(format!(".{sock_name}.tmp.{}.{seq}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    let listener =
        UnixListener::bind(&tmp_path).map_err(|e| format!("bind {}: {e}", tmp_path.display()))?;
    let published = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod 0600 {}: {e}", tmp_path.display()))
        .and_then(|()| file_id(&tmp_path).ok_or_else(|| format!("stat {}", tmp_path.display())))
        .and_then(|published| {
            let made = before_publish(&listener)?;
            fs::hard_link(&tmp_path, &sock_path)
                .map(|()| (published, made))
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        format!(
                            "a socket was bound at {} during this start: not replaced",
                            sock_path.display()
                        )
                    } else {
                        format!(
                            "link {} -> {}: {e}",
                            tmp_path.display(),
                            sock_path.display()
                        )
                    }
                })
        });
    let _ = fs::remove_file(&tmp_path);
    published.map(|(published, made)| (listener, lock_file, published, made))
}

/// Remove the socket this core published at `sock_path` ([`bind_uds`]),
/// called while its lock is still held, and only while the path still names
/// that file and its socket unit does not own the path: one put there since
/// stays, and so does whatever is there once `spawn-core.socket` has said
/// it owns the path ([`socket_unit_marker`]).
fn remove_published(sock_path: &Path, published: FileId) {
    let Ok(sock_path) = canonical_socket_path(sock_path) else {
        return;
    };
    let Ok(marker) = socket_unit_marker(&sock_path) else {
        return;
    };
    if fs::symlink_metadata(&marker).is_err() && file_id(&sock_path) == Some(published) {
        let _ = fs::remove_file(&sock_path);
    }
}

/// `<sock>.systemd` beside `sock_path` in its resolved directory: present
/// while `spawn-core.socket` owns the path. The socket unit's
/// `ExecStartPre=` makes it under the path's lock, before systemd binds the
/// socket, and its `ExecStopPost=` removes it, so a core that holds the lock
/// sees it before it binds, and before it removes its socket at exit.
fn socket_unit_marker(sock_path: &Path) -> Result<PathBuf, String> {
    sibling(&canonical_socket_path(sock_path)?, "systemd")
}

/// `<sock>.<suffix>` beside `sock_path`.
fn sibling(sock_path: &Path, suffix: &str) -> Result<PathBuf, String> {
    let sock_name = sock_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid socket filename {}", sock_path.display()))?;
    Ok(sock_path.with_file_name(format!("{sock_name}.{suffix}")))
}

/// `sock_path` with its directory resolved (`fs::canonicalize`: no `.`,
/// `..` or symlink left), so its lock and a listener's name are one path
/// whatever spelling the core was given. The directory must exist.
fn canonical_socket_path(sock_path: &Path) -> Result<PathBuf, String> {
    let name = sock_path
        .file_name()
        .ok_or_else(|| format!("invalid socket filename {}", sock_path.display()))?;
    let parent = sock_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent =
        fs::canonicalize(parent).map_err(|e| format!("resolve {}: {e}", parent.display()))?;
    Ok(parent.join(name))
}

/// Hold `sock_path`'s owner lock, the exclusive `flock` on its sibling
/// `<sock>.lock` in its resolved directory ([`canonical_socket_path`]), for
/// as long as the file returned is open: one core per path, however
/// spelled, whether it bound the socket ([`bind_uds`]) or serves the one
/// systemd passed. It does not wait: a path another core holds is refused
/// at once, and nothing is bound or published over it.
pub(super) fn own_socket_path(sock_path: &Path) -> Result<File, String> {
    let sock_path = canonical_socket_path(sock_path)?;
    let lock_path = sibling(&sock_path, "lock")?;
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("open {}: {e}", lock_path.display()))?;
    match flock(&lock_file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(lock_file),
        Err(rustix::io::Errno::WOULDBLOCK) => Err(format!(
            "another spawn core holds {} and serves {}: not started beside it",
            lock_path.display(),
            sock_path.display()
        )),
        Err(e) => Err(format!("flock {}: {e}", lock_path.display())),
    }
}

/// Whether a socket listens on `sock_path` (its directory resolved) now,
/// looked at without connecting (a connect would start spawn-core.service
/// through spawn-core.socket): a listening stream socket bound at a name
/// for that path in `/proc/net/unix` ([`names`]), whatever the path's file
/// is now. Where that table cannot be read (off Linux, no `/proc`), any
/// socket file at the path counts as listening: nothing else tells a live
/// one from one left behind.
fn listened_on(sock_path: &Path) -> bool {
    match fs::read_to_string("/proc/net/unix") {
        Ok(table) => table
            .lines()
            .skip(1)
            .filter_map(listening_path)
            .any(|bound| names(Path::new(bound), sock_path)),
        Err(_) => fs::symlink_metadata(sock_path).is_ok_and(|meta| meta.file_type().is_socket()),
    }
}

/// The name one `/proc/net/unix` line (`Num RefCount Protocol Flags Type St
/// Inode Path`) gives a listening stream socket bound at a path, absolute or
/// relative: `Flags` holds `__SO_ACCEPTCON` (`0x10000`) once it listens, and
/// `Type` is `0001`. None for any other socket, one bound nowhere, or one at
/// an abstract name (`@...`).
fn listening_path(line: &str) -> Option<&str> {
    let mut rest = line;
    let mut fields = [""; 7];
    for field in &mut fields {
        rest = rest.trim_start_matches(' ');
        let end = rest.find(' ')?;
        (*field, rest) = rest.split_at(end);
    }
    let listening = u32::from_str_radix(fields[3], 16).is_ok_and(|flags| flags & 0x0001_0000 != 0);
    if !listening || fields[4] != "0001" {
        return None;
    }
    rest.strip_prefix(' ')
        .filter(|path| !path.is_empty() && !path.starts_with('@'))
}

/// Whether `bound`, the name a listener was bound at, names `sock_path` (its
/// directory resolved): the same path, or the same file name in a directory
/// that resolves to the same one. A relative name is resolved against its
/// binder's directory, which is not known here: the same file name counts
/// (fail-closed).
fn names(bound: &Path, sock_path: &Path) -> bool {
    if bound.is_relative() {
        return bound.file_name() == sock_path.file_name();
    }
    bound == sock_path
        || (bound.file_name() == sock_path.file_name()
            && bound
                .parent()
                .and_then(|dir| fs::canonicalize(dir).ok())
                .is_some_and(|dir| Some(dir.as_path()) == sock_path.parent()))
}

#[cfg(target_os = "linux")]
pub(super) fn verify_peer_uid(stream: &UnixStream) -> Result<(), String> {
    let cred = rustix::net::sockopt::socket_peercred(stream)
        .map_err(|e| format!("SO_PEERCRED failed: {e}"))?;
    let expected = rustix::process::geteuid();
    if cred.uid != expected {
        return Err(format!(
            "peer uid {} does not match euid {}",
            cred.uid.as_raw(),
            expected.as_raw()
        ));
    }
    Ok(())
}

/// Off Linux there is no `SO_PEERCRED` in rustix, and this crate reads no
/// peer credential through unsafe code: the peer is not checked, and the
/// socket's mode (0600, set by [`bind_uds`] before it is linked into
/// place) is what keeps other users out.
#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the Linux check's signature, so the caller is one for both"
)]
pub(super) fn verify_peer_uid(_stream: &UnixStream) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
pub(crate) fn spawn_ipc_server(
    sock_path: PathBuf,
    urls: RoleUrls,
    cas_root: PathBuf,
    schema: Option<&str>,
) -> Result<IpcServer, String> {
    let (server, _pools) =
        spawn_ipc_server_with_config(sock_path, urls, cas_root, schema, PoolConfig::default())?;
    Ok(server)
}

#[cfg(test)]
pub(crate) fn spawn_ipc_server_with_config(
    sock_path: PathBuf,
    urls: RoleUrls,
    cas_root: PathBuf,
    schema: Option<&str>,
    config: PoolConfig,
) -> Result<(IpcServer, Arc<ServePools>), String> {
    let (listener, lock_file, _, ()) = bind_uds(&sock_path, |listener| {
        listener
            .set_nonblocking(false)
            .map_err(|e| format!("set blocking: {e}"))
    })?;
    let state = Arc::new(IpcState::with_config(urls, cas_root, schema, config));
    let pools = Arc::clone(&state.pools);
    let shutdown = Arc::new(AtomicBool::new(false));
    let accept_shutdown = Arc::clone(&shutdown);
    let handle = std::thread::Builder::new()
        .name("ipc-accept".to_string())
        .spawn(move || accept_loop(&listener, &state, &accept_shutdown))
        .map_err(|e| format!("spawn ipc-accept: {e}"))?;
    Ok((
        IpcServer {
            sock_path,
            shutdown,
            accept_thread: Some(handle),
            _lock_file: lock_file,
        },
        pools,
    ))
}

/// How long the accept loop waits for a client before it looks at its stop
/// flag again: a drain (SIGTERM) is seen within this.
const ACCEPT_LOOK: Duration = Duration::from_millis(250);

fn accept_loop(listener: &UnixListener, state: &Arc<IpcState>, shutdown: &Arc<AtomicBool>) {
    while !shutdown.load(Ordering::Acquire) {
        match spawn_host::systemd::readable(listener.as_fd(), ACCEPT_LOOK) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(err) => {
                eprintln!("serve ipc: accept stopped: {err}");
                return;
            }
        }
        // A drain begun during the wait leaves a queued client in the
        // socket's queue (systemd's, under socket activation) for the next
        // process, not taken here and dropped.
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(err) => {
                if !shutdown.load(Ordering::Acquire) {
                    eprintln!("serve ipc: accept stopped: {err}");
                }
                return;
            }
        };
        // Taken: owed its first answer whatever the stop flag now says,
        // counted here, on the thread a drain's wait runs on next ([`admit`]).
        let owed = Admissions::owe(&state.admissions);
        // The listener's non-blocking mode is not its connections' (some
        // systems hand it on): each connection reads with timeouts.
        if stream.set_nonblocking(false).is_err() {
            continue;
        }
        let state = Arc::clone(state);
        let conn_shutdown = Arc::clone(shutdown);
        let _ = std::thread::Builder::new()
            .name("ipc-conn".to_string())
            .spawn(move || handle_client(stream, &state, &conn_shutdown, owed));
    }
}

/// Serve one client: its first request is answered (`owed`, counted when
/// it was taken), a later one only while no stop is asked ([`admit`]).
fn handle_client(
    stream: UnixStream,
    state: &Arc<IpcState>,
    shutdown: &AtomicBool,
    owed: Answering,
) {
    if let Err(why) = verify_peer_uid(&stream) {
        eprintln!("serve ipc: rejected peer: {why}");
        return;
    }
    let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let Ok(mut writer_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut owed = Some(owed);
    loop {
        // A kept-alive connection idle at a drain closes: only the first
        // request is owed.
        if owed.is_none() && shutdown.load(Ordering::Acquire) {
            return;
        }
        match read_request(&mut reader) {
            ReadOutcome::Eof => return,
            ReadOutcome::Error {
                status,
                code,
                message,
                close,
            } => {
                // Admitted as a request is, and the last answer once a
                // stop is asked.
                let Some(answering) = admitted(&mut owed, state, shutdown) else {
                    return;
                };
                let close = close || shutdown.load(Ordering::Acquire);
                let _ = write_json_error(&mut writer_stream, status, code, &message, close);
                drop(answering);
                if close {
                    return;
                }
            }
            ReadOutcome::Request(req) => {
                let Some(answering) = admitted(&mut owed, state, shutdown) else {
                    return;
                };
                let kept = handle_connection_request(&req, &mut writer_stream, state, shutdown);
                drop(answering);
                if !matches!(kept, Ok(true)) {
                    return;
                }
            }
        }
    }
}

/// The admission of the request (or the unreadable one) just read, counted
/// while it is answered so a drain waits for it: the first is owed its
/// answer; a later one is admitted only while no stop is asked, else none
/// and the connection closes unanswered (as the gateway ends an idle
/// connection on a drain).
fn admitted(
    owed: &mut Option<Answering>,
    state: &IpcState,
    shutdown: &AtomicBool,
) -> Option<Answering> {
    owed.take()
        .or_else(|| Admissions::admit(&state.admissions, shutdown))
}

/// Entrypoint for `spawn serve --ipc [--ipc-sock <path>] [--cas <dir>]`:
/// on the socket systemd passed (`sockets`, `spawn-core.socket`), else on
/// one bound here; until SIGTERM drains it (module doc).
pub(crate) fn run(flags: &Flags, sockets: &mut listenfd::ListenFd) -> Result<i32, String> {
    let sock_path = match flags.get("ipc-sock") {
        Some(path) => PathBuf::from(path),
        None => default_socket_path()?,
    };
    let cas_root = match flags.get("cas") {
        Some(path) => PathBuf::from(path),
        None => default_cas_root(),
    };
    let inherited = match sockets.take_unix_listener(0) {
        Ok(inherited) => inherited,
        Err(error) => {
            eprintln!("serve ipc: the socket systemd passed: {error}");
            return Ok(crate::config::CREDENTIAL_EXIT_CODE);
        }
    };
    if let Some(refused) = inherited
        .as_ref()
        .and_then(|listener| elsewhere(listener, &sock_path))
    {
        eprintln!("serve ipc: {refused}");
        return Ok(crate::config::CREDENTIAL_EXIT_CODE);
    }
    // The path's owner lock, held while this process serves the socket
    // systemd passed, so no core started beside it binds over that path.
    let inherited = inherited
        .map(|listener| own_socket_path(&sock_path).map(|owner| (listener, owner)))
        .transpose()?;
    crate::cost::Prices::from_env()?;
    crate::config::message_taken_ms();
    let pool_env = crate::config::serve_pool_env();
    let pool_config = PoolConfig::from_serve_pool_env(&pool_env)?;
    let owner_url = env_value("SPAWN_DATABASE_URL")
        .ok_or_else(|| "SPAWN_DATABASE_URL is required at IPC server startup".to_string())?;
    let urls = RoleUrls::from_owner(&owner_url)?;
    drop(owner_url);
    let limits = StreamLimits::from_lookup(&env_value)?;

    // Every setup that can fail, done before a socket bound here is
    // published ([`bind_uds`]): a start that fails leaves no socket behind,
    // and the service manager hears `READY=1` only once the core serves.
    let setup =
        |listener: &UnixListener| set_up(listener, urls, cas_root.clone(), pool_config, limits);
    // The socket systemd holds (its file is the socket unit's), or one bound
    // here; either way the path's lock is held while this process serves.
    let ((listener, _owner), published, (state, shutdown, notify)) =
        if let Some((listener, owner)) = inherited {
            let serving = setup(&listener)?;
            ((listener, owner), None, serving)
        } else {
            let (listener, owner, published, serving) = bind_uds(&sock_path, setup)?;
            ((listener, owner), Some(published), serving)
        };
    let bound_here = published.is_some();
    println!(
        "serve ipc: unix://{} cas {} pools reads={} writes={} node={} events={}",
        sock_path.display(),
        cas_root.display(),
        pool_config.reads,
        pool_config.writes,
        pool_config.node,
        pool_config.events
    );
    if !bound_here {
        println!(
            "serve ipc: on the socket systemd passed (spawn-core.socket): a restart refuses no \
             connection"
        );
    }
    crate::serve::hardware::start_sampler(Some(Arc::clone(&state.pools.reader)));
    notify.tell(Notice::Ready(&format!(
        "serving unix://{}",
        sock_path.display()
    )));
    accept_loop(&listener, &state, &shutdown);
    if shutdown.load(Ordering::Acquire) {
        // Told here as well as by the signal thread: this path exits as
        // soon as nothing is under way, and must not race that thread.
        notify.tell(Notice::Stopping(&format!(
            "draining: answers under way given at most {}s",
            drain::GRACE.as_secs()
        )));
        let words = if state.admissions.wait_idle(drain::GRACE) {
            "drained: every request under way was answered"
        } else {
            "drained: the grace passed with requests still under way"
        };
        eprintln!("serve ipc: {words}; exiting");
    }
    if let Some(published) = published {
        // Bound here: its file goes with it, so nothing finds a socket that
        // nobody serves (the unit no longer removes its runtime directory);
        // removed under the lock, and only while it is still this core's.
        remove_published(&sock_path, published);
    }
    Ok(0)
}

/// What the core serves with: its state, the stop flag a drain sets, and
/// what tells the service manager.
type Serving = (Arc<IpcState>, Arc<AtomicBool>, Notify);

/// Everything [`run`] sets up that can fail, on `listener` before it is
/// published: the listener made non-blocking, the pools, the signal
/// handlers and the threads that answer them ([`drain::watch`]).
fn set_up(
    listener: &UnixListener,
    urls: RoleUrls,
    cas_root: PathBuf,
    pool_config: PoolConfig,
    limits: StreamLimits,
) -> Result<Serving, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("serve ipc: a listener that does not block: {e}"))?;
    let gateway_bridge = crate::config::gateway_admin_bridge_config()?
        .map(crate::serve::attach::GatewayBridgeClient::from_config)
        .transpose()?;
    let state = Arc::new(
        IpcState::with_config(urls, cas_root, None, pool_config)
            .with_gateway_bridge(gateway_bridge),
    );
    let signals = drain::Signals::register()?;
    let shutdown = signals.stop();
    let notify = Notify::new(crate::config::notify_socket().as_deref());
    let reloader = Reloader::new(
        crate::config::reload_file(),
        &crate::config::process_env_for_config,
        limits,
        None,
    );
    drain::watch("serve ipc", signals, reloader, notify.clone(), || {})?;
    Ok((state, shutdown, notify))
}

/// Why the socket systemd passed is not served: one at another path than
/// `sock_path`, the one the core was told (it exits 78 then, as `spawn
/// serve` does for its TCP socket).
fn elsewhere(listener: &UnixListener, sock_path: &Path) -> Option<String> {
    match listener.local_addr() {
        Ok(local) if local.as_pathname() == Some(sock_path) => None,
        Ok(local) => Some(format!(
            "spawn-core.socket listens on {}, but serve --ipc was told {} (--ipc-sock, \
             SPAWN_IPC_SOCK or $XDG_RUNTIME_DIR/spawn/core.sock): make the two the same",
            local.as_pathname().map_or_else(
                || "an unnamed socket".to_string(),
                |path| path.display().to_string()
            ),
            sock_path.display()
        )),
        Err(error) => Some(format!("the socket systemd passed: {error}")),
    }
}
