//! HTTP API, SSE/WS dispatch, and static file server for `spawn serve`.

pub(crate) mod agent_queue;
mod agent_status;
mod answers;
pub(crate) mod approvals;
pub(crate) mod attach;
pub(crate) mod attention;
mod attention_triage;
mod auth_token;
pub(crate) mod automations;
pub(crate) mod capabilities;
pub(crate) mod checkpoints;
pub(crate) mod core_lines;
#[cfg(test)]
mod cost_reconcile_tests;
pub(crate) mod deliverables;
mod device_auth;
mod digest;
mod drain;
pub(crate) mod feature_map;
mod graft_monitor;
mod gzip;
mod hardware;
mod hardware_extra;
mod home;
mod host_pressure;
mod input_cache;
mod ipc;
mod labels;
mod lock;
mod prov;
mod push;
mod push_events;
mod push_transport;
mod pwa;
mod quota_extra;
mod raw_sessions;
mod reload;
mod side_chat;
mod small_model;
mod stall;
mod storage;
mod stream;
mod subscriptions;
#[cfg(test)]
mod support_tests;
mod transport;
mod ui_eval;
mod workers;

use ui_eval::respond_ingest as ui_eval_ingest;

use auth_token::AuthPrincipal;
use input_cache::{Freshness, TtlCache};
use serde_json::{Value, json};
use spawn_core::command::NamedKey;
use spawn_core::event::{GlobalPosition, SessionSeq};
use spawn_core::id::{IdempotencyKey, SessionId};
use spawn_core::server_error::{self, Service as ServerErrorService};
use spawn_core::tui::{TerminalAddress, TuiAction};
use spawn_host::herdr_global::{DiscoveryScope, GlobalHerdrError, HerdrGlobalClient, SocketScope};
use spawn_postgres::ServeWatermark;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response};

use self::agent_queue::agent_error_tuple;
use crate::objectives::{
    BacklogAt, Direction, Landing, Outcome, Task, attempts, choose_prioritized, holds,
    landed_value, load_backlog, metric_lines, overruns,
};
use crate::{Flags, env_or, env_value};

pub(super) const BAD_REQUEST: &str = "bad request: ";
pub(super) const BUSY: &str = ipc::POOL_BUSY_PREFIX;
pub(super) const MAX_INPUT_TEXT: usize = 8 * 1024;
pub(super) const STATEMENT_TIMEOUT: Duration = Duration::from_secs(10);
const HALT_AFTER: u32 = 3;
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 1000;
const MAX_INPUT_BODY: usize = 16 * 1024;
const LISTEN_AGAIN_TRIES: u32 = 5;
const LISTEN_AGAIN_QUIET: Duration = Duration::from_mins(1);
const MAX_IN_FLIGHT: usize = 16;
const MAX_REQUEST_QUEUE: usize = 1024;
const REFUSERS: usize = 4;
const BUSY_REFUSERS: usize = 4;
const MAX_BUSY_QUEUE: usize = 64;
const BUSY_REPLY_DEADLINE: Duration = Duration::from_millis(500);
const SHED_REAPERS: usize = 4;
const MAX_SHED_QUEUE: usize = 64;
const SHED_DROP_GRACE: Duration = Duration::from_millis(200);
const MAX_TOKEN_LEN: usize = 512;
const WATERMARK_TTL: Duration = Duration::from_millis(150);
const MAX_AGENT_WAIT_MS: u64 = 120_000;
const MAX_AGENT_EVENTS_LIMIT: usize = 1_000;
const MAX_REASON: usize = 2000;
const CONTEXT_FIELD_CHARS: usize = 160;
const EPISODES_DEFAULT_LIMIT: usize = 50;
const EPISODES_MAX_LIMIT: usize = 200;
const EPISODES_MAX_BODY_BYTES: usize = 3_500_000;
const STORAGE_TREE_DEFAULT_LIMIT: usize = 120;
const STORAGE_TREE_MAX_LIMIT: usize = 500;
const STORAGE_PROJECT_MAX_LEN: usize = 256;
const STORAGE_REF_LOG_SCAN_MAX: usize = 500;
const STORAGE_HISTORY_MAX: usize = 80;
const SNAPSHOT_ANCESTOR_MAX_DEPTH: usize = 32;
const SNAPSHOT_CHILDREN_SCAN_MAX: usize = 256;
const LIVENESS_TASK_QUIET_MS: i64 = 10 * 60_000;
const BACKUPS_TTL: Duration = Duration::from_secs(30);
const HOST_DISK_TTL: Duration = Duration::from_secs(5);
const LABEL_FACTS_TTL: Duration = Duration::from_secs(3);
const STATIC_CACHE_MAX_ENTRIES: usize = 32;
const STATIC_CACHE_MAX_ENTRY_BYTES: usize = 1024 * 1024;
const STATIC_CACHE_MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;

pub(crate) const USAGE: &str = "usage: spawn serve [--address <host:port>] [--web <dir>] [--ipc [--ipc-sock <path>] [--cas <dir>]]\n      \
                                spawn serve viewer-token [--ttl <duration>]\n      \
                                spawn serve device-token [--label <name>] [--role operator|viewer] [--json]\n      \
                                (the dashboard and the HTTP API, docs/api.md; --address or\n       \
                                SPAWN_SERVE_ADDRESS, default 127.0.0.1:8787; --web or SPAWN_WEB_DIR,\n       \
                                default web/dist; off loopback it needs SPAWN_SERVE_TOKEN;\n       \
                                --ipc serves HTTP/1.1-over-UDS at $XDG_RUNTIME_DIR/spawn/core.sock;\n       \
                                viewer-token mints a short-lived read-only sv1 token, default 2h, max 24h;\n       \
                                device-token mints a persistent revocable sd1 device token in Postgres;\n       \
                                allows all GET endpoints including live panes; rotate SPAWN_SERVE_TOKEN to revoke)";

fn is_read_method(request: &Request) -> bool {
    matches!(request.method(), Method::Get | Method::Head)
}

fn dec_count<K: Eq + std::hash::Hash>(map: &Mutex<HashMap<K, usize>>, key: &K) {
    let mut counts = lock(map);
    if let Some(count) = counts.get_mut(key) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            counts.remove(key);
        }
    }
}

pub(in crate::serve) fn set_field(val: &mut Value, key: &str, field: Value) {
    if let Some(fields) = val.as_object_mut() {
        fields.insert(key.to_string(), field);
    }
}

use lock::lock;

pub(super) fn session_id(id: &str) -> Result<SessionId, String> {
    SessionId::new(id).map_err(|error| format!("{BAD_REQUEST}{error}"))
}

fn respond_json(request: Request, status: u16, body: &Value) -> Result<(), String> {
    request.respond(json_response(status, body)).map_err(err)
}

fn respond_error(request: Request, status: u16, msg: &str) -> Result<(), String> {
    respond_json(request, status, &json!({ "error": msg }))
}

fn respond_not_allowed(request: Request, allow: &'static str) -> Result<(), String> {
    request.respond(not_allowed(allow)).map_err(err)
}

fn respond_result_json(
    request: Request,
    res: Result<(u16, Value), (u16, String)>,
) -> Result<(), String> {
    let (status, body) = match res {
        Ok(answer) => answer,
        Err((status, error)) => (status, json!({ "error": error })),
    };
    respond_json(request, status, &body)
}

pub(super) fn respond_post(
    mut request: Request,
    f: impl FnOnce(&mut Request) -> Result<(u16, Value), (u16, String)>,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return respond_not_allowed(request, "POST");
    }
    let res = f(&mut request);
    respond_result_json(request, res)
}

fn respond_answer(request: Request, answer: &answers::Answer) -> Result<(), String> {
    let if_none_match = header(&request, "If-None-Match").map(str::to_string);
    answers::respond(request, answer, if_none_match.as_deref())
}

fn parse_positive_i64(raw: &str, what: &str) -> Result<i64, (u16, String)> {
    raw.parse::<i64>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| (400, format!("{BAD_REQUEST}bad {what} {raw}")))
}

pub fn command(rest: &[String]) -> Result<i32, String> {
    match rest.first().map(String::as_str) {
        Some("viewer-token") => viewer_token(&Flags::parse(&rest[1..])?),
        Some("device-token") => {
            device_auth::device_token_cli(&Flags::parse_with_switches(&rest[1..], &["json"])?)
        }
        _ => serve(&Flags::parse_with_switches(rest, &["ipc"])?),
    }
}

fn viewer_token(flags: &Flags) -> Result<i32, String> {
    if let Some(unknown) = flags.names().find(|&name| name != "ttl") {
        return Err(format!(
            "unknown flag --{unknown} for `spawn serve viewer-token`"
        ));
    }
    let master = match serve_token() {
        Ok(Some(token)) => zeroize::Zeroizing::new(token),
        Ok(None) => {
            return Err(
                "SPAWN_SERVE_TOKEN (or $CREDENTIALS_DIRECTORY/spawn-serve.token) must be set to mint a viewer token"
                    .to_string(),
            );
        }
        Err(error) => {
            eprintln!("serve: {error}");
            return Ok(crate::config::CREDENTIAL_EXIT_CODE);
        }
    };
    if !is_header_safe_token(&master) {
        return Err(format!(
            "refusing to mint viewer token: SPAWN_SERVE_TOKEN must be 1 to {MAX_TOKEN_LEN} visible ASCII characters"
        ));
    }
    let ttl_secs = match flags.get("ttl") {
        Some(raw) => auth_token::parse_ttl_secs(&raw)?,
        None => auth_token::DEFAULT_VIEWER_TTL_SECS,
    };
    let (token, _) =
        auth_token::mint_viewer_token(&master, auth_token::current_epoch_secs()?, ttl_secs)?;
    println!("{token}");
    Ok(0)
}

fn serve(flags: &Flags) -> Result<i32, String> {
    let mut sockets = crate::config::systemd_sockets();
    if flags.switch("ipc") || flags.get("ipc-sock").is_some() {
        return ipc::run(flags, &mut sockets);
    }
    let address = flags
        .get("address")
        .or_else(|| env_value("SPAWN_SERVE_ADDRESS"))
        .unwrap_or_else(|| "127.0.0.1:8787".to_string());
    let web = PathBuf::from(
        flags
            .get("web")
            .unwrap_or_else(|| env_or("SPAWN_WEB_DIR", "web/dist")),
    );
    let raw_token = match serve_token() {
        Ok(token) => token,
        Err(error) => {
            eprintln!("serve: {error}");
            return Ok(crate::config::CREDENTIAL_EXIT_CODE);
        }
    };
    let cookie_domain = device_auth::cookie_domain_from_env()?;
    let listen = match sockets
        .take_tcp_listener(0)
        .map_err(|error| transport::Refused::Unreadable(error.to_string()))
        .and_then(|inherited| transport::Listen::choose(inherited, &address))
    {
        Ok(listen) => listen,
        Err(refused) => {
            eprintln!("serve: {}", refused_socket(&refused, &address));
            return Ok(crate::config::CREDENTIAL_EXIT_CODE);
        }
    };
    let token = access_token(&listen.address(), raw_token)?;
    crate::cost::Prices::from_env()?;
    crate::config::message_taken_ms();
    let limits = reload::StreamLimits::from_lookup(&env_value)?;
    let pool_config = ipc::PoolConfig::from_serve_pool_env(&crate::config::serve_pool_env())?;
    let owner_url = env_value("SPAWN_DATABASE_URL");
    let reader_override = env_value("SPAWN_SERVE_DATABASE_URL");
    let pools = ipc::ServePools::from_serve_env(
        owner_url.as_deref(),
        reader_override.as_deref(),
        pool_config,
    )?;
    drop(owner_url);
    let open = open_networks(env_value("SPAWN_SERVE_OPEN_NETWORKS").as_deref())?;
    let server = listen
        .listen()
        .map_err(|error| format!("listen {address}: {error}"))?;
    let guard = guard_words(token.is_some(), &open);
    println!(
        "serve: http://{} web {} auth {guard} pools reads={} writes={} events={} sse_slots={} sse_per_peer={}",
        server.address(),
        web.display(),
        pool_config.reads,
        pool_config.writes,
        pool_config.events,
        limits.slots,
        limits.per_peer,
    );
    if matches!(listen, transport::Listen::Inherited { .. }) {
        println!(
            "serve: on the socket systemd passed (spawn-serve.socket): a restart refuses no connection"
        );
    }
    let port = server.address().port();
    let gateway_bridge = crate::config::gateway_admin_bridge_config()?
        .map(attach::GatewayBridgeClient::from_config)
        .transpose()?;
    let herdr_discovery = crate::config::herdr_discovery_env();
    let settings = Shared {
        web,
        token,
        port: Some(port),
        hosts: server_hosts(&address, port),
        open,
        pools: Ok(pools),
        agent_socket: herdr_discovery.hc_socket.clone(),
        local_open: crate::config::serve_local_open(),
        herdr_discovery,
        device_cache: Arc::new(device_auth::DeviceAuthCache::new()),
        gateway_bridge,
        cookie_domain,
        #[cfg(test)]
        test_devices: None,
        peers: server.peers(),
    };
    let bound = server.address().to_string();
    let listen = listen.again(server.address());
    let streams = Slots::with_per_peer(limits.slots, Some(limits.per_peer));
    let warm_pools = settings.pools.as_ref().ok().and_then(Clone::clone);
    hardware::start_sampler(warm_pools.as_ref().map(|p| Arc::clone(&p.reader)));
    warm_boards(warm_pools.clone());
    warm_core_lines(warm_pools.clone());
    push::provision_background(warm_pools.clone());
    push_events::start_enqueue_loop(warm_pools.clone());
    push_transport::start_sender_loop(warm_pools);
    let _stall_watchdog = stall::StallWatchdog::start();
    let drain = on_signals(&settings, &streams, limits, &bound)?;
    serve_until_drained(server, &settings, &listen, &streams, &drain, &bound)
}

fn warm_core_lines(pools: Option<Arc<ipc::ServePools>>) {
    std::thread::spawn(move || {
        let text = match pools {
            Some(pools) => run_with_reader_pool_status(
                &pools.reader,
                false,
                core_lines::warm,
                |_| false,
                |err| format!("core lines not warmed (pool busy): {err}"),
            ),
            None => core_lines::warm(),
        };
        println!("serve: {text}");
    });
}

fn on_signals(
    settings: &Shared,
    streams: &Arc<Slots>,
    limits: reload::StreamLimits,
    bound: &str,
) -> Result<Arc<drain::Drain>, String> {
    let drain = Arc::new(drain::Drain::new());
    let hub = settings
        .pools
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map(|p| Arc::clone(&p.events_hub));
    let notify = spawn_host::systemd::Notify::new(crate::config::notify_socket().as_deref());
    let reloader = reload::Reloader::new(
        crate::config::reload_file(),
        &crate::config::process_env_for_config,
        limits,
        Some(Arc::clone(streams)),
    );
    let begin = Arc::clone(&drain);
    drain::watch(
        "serve",
        drain::Signals::register()?,
        reloader,
        notify.clone(),
        move || {
            attach::drain_all();
            begin.begin(hub.as_deref());
        },
    )?;
    notify.tell(spawn_host::systemd::Notice::Ready(&format!(
        "serving http://{bound}"
    )));
    Ok(drain)
}

fn serve_until_drained(
    server: transport::BoundServer,
    settings: &Shared,
    listen: &transport::Listen,
    streams: &Arc<Slots>,
    drain: &drain::Drain,
    bound: &str,
) -> Result<i32, String> {
    drain.watch(server.drainer());
    keep_listening(
        Listening::over(server, settings),
        bound,
        |listening| {
            let error = serve_requests_with_queue(
                &listening.server,
                &listening.shared,
                MAX_IN_FLIGHT,
                MAX_REQUEST_QUEUE,
                streams,
            );
            if drain.asked() {
                Stopped::Drained
            } else {
                Stopped::Failed(error)
            }
        },
        |_address| {
            Ok(drain
                .open(|| listen.listen())?
                .map(|server| Listening::over(server, settings)))
        },
        |stops| drain.wait_asked(listen_again_pause(stops)),
    )
}

fn refused_socket(refused: &transport::Refused, address: &str) -> String {
    match refused {
        transport::Refused::Elsewhere(local) => format!(
            "spawn-serve.socket listens on {local}, but serve was told {address} (--address or SPAWN_SERVE_ADDRESS): make the two the same (deploy/systemd/README.md)"
        ),
        transport::Refused::Unreadable(error) => format!("the socket systemd passed: {error}"),
    }
}

struct Listening {
    server: transport::BoundServer,
    shared: Arc<Shared>,
}

impl Listening {
    fn over(server: transport::BoundServer, settings: &Shared) -> Self {
        Self {
            shared: Arc::new(Shared {
                peers: server.peers(),
                ..settings.clone()
            }),
            server,
        }
    }
}

fn guard_words(token: bool, open: &[Network]) -> String {
    match (token, open.is_empty()) {
        (false, _) => "none".to_string(),
        (true, true) => "token".to_string(),
        (true, false) => format!(
            "token, none from {}",
            open.iter()
                .map(Network::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

enum Stopped {
    Failed(std::io::Error),
    Drained,
}

fn keep_listening<L>(
    mut listener: L,
    address: &str,
    mut serve: impl FnMut(&L) -> Stopped,
    mut listen: impl FnMut(&str) -> Result<Option<L>, String>,
    mut rest: impl FnMut(u32) -> bool,
) -> Result<i32, String> {
    let drained = |when: &str| {
        eprintln!("serve: drained{when}; exiting");
        Ok(0)
    };
    let mut stops: u32 = 0;
    loop {
        let started = Instant::now();
        let error = match serve(&listener) {
            Stopped::Failed(error) => error,
            Stopped::Drained => return drained(""),
        };
        if started.elapsed() >= LISTEN_AGAIN_QUIET {
            stops = 0;
        }
        stops = stops.saturating_add(1);
        eprintln!("serve: the listener stopped: {error}; listening again on {address}");
        drop(listener);
        let mut tries = 0;
        let next = loop {
            tries += 1;
            if rest(stops) {
                return drained(" before listening again");
            }
            match listen(address) {
                Ok(Some(next)) => break next,
                Ok(None) => return drained(" before listening again"),
                Err(error) if tries < LISTEN_AGAIN_TRIES => {
                    eprintln!("serve: cannot listen again on {address} yet: {error}");
                }
                Err(error) => {
                    return Err(format!(
                        "serve: cannot listen again on {address} after the listener stopped ({tries} tries): {error}"
                    ));
                }
            }
        };
        eprintln!("serve: listening again on http://{address}");
        listener = next;
    }
}

fn listen_again_pause(stops: u32) -> Duration {
    let millis = 200u64.saturating_mul(1u64 << stops.saturating_sub(1).min(5));
    Duration::from_millis(millis.min(5000))
}

#[derive(Clone)]
struct Shared {
    web: PathBuf,
    token: Option<String>,
    port: Option<u16>,
    hosts: Vec<String>,
    open: Vec<Network>,
    pools: Result<Option<Arc<ipc::ServePools>>, String>,
    agent_socket: Option<PathBuf>,
    local_open: bool,
    herdr_discovery: spawn_host::HerdrDiscoveryEnv,
    device_cache: Arc<device_auth::DeviceAuthCache>,
    gateway_bridge: Option<attach::GatewayBridgeClient>,
    cookie_domain: Option<String>,
    #[cfg(test)]
    test_devices: Option<Arc<device_auth::TestDeviceStore>>,
    peers: Arc<transport::PeerTable>,
}

impl Shared {
    fn peer(&self, request: &Request) -> Option<SocketAddr> {
        self.peers.client(request).map(|client| client.peer)
    }

    #[cfg(test)]
    fn pools_from_owner(owner_url: Option<String>) -> Result<Option<Arc<ipc::ServePools>>, String> {
        owner_url
            .map(|url| {
                ipc::ServePools::from_serve_env(Some(&url), None, ipc::PoolConfig::default())
            })
            .transpose()
            .map(Option::flatten)
    }
}

struct Slots {
    taken: AtomicUsize,
    limits: PackedLimits,
    count_loopback: bool,
    peers: Mutex<HashMap<IpAddr, usize>>,
}

struct Slot {
    slots: Arc<Slots>,
    peer: Option<IpAddr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Busy {
    All,
    Peer,
}

#[derive(Debug, Clone, Copy)]
enum BusyReply {
    Queue,
    Stream(Option<Busy>),
}

impl BusyReply {
    fn message(self) -> &'static str {
        match self {
            BusyReply::Queue => "busy: too many requests at once",
            BusyReply::Stream(Some(Busy::Peer)) => "busy: too many streams from this address",
            BusyReply::Stream(Some(Busy::All) | None) => "busy: too many streams at once",
        }
    }
}

impl Slots {
    #[cfg(test)]
    fn new(limit: usize) -> Arc<Self> {
        Self::with_per_peer(limit, None)
    }

    fn with_per_peer(limit: usize, per_peer: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            taken: AtomicUsize::new(0),
            limits: PackedLimits::new(limit, per_peer),
            count_loopback: false,
            peers: Mutex::new(HashMap::new()),
        })
    }

    fn set_limits(&self, limits: reload::StreamLimits) {
        let (_, per_peer) = self.limits.load();
        self.limits
            .store(limits.slots, per_peer.map(|_| limits.per_peer));
    }

    #[cfg(test)]
    fn limits(&self) -> (usize, Option<usize>) {
        self.limits.load()
    }

    #[cfg(test)]
    fn counting_loopback(limit: usize, per_peer: usize) -> Arc<Self> {
        Arc::new(Self {
            taken: AtomicUsize::new(0),
            limits: PackedLimits::new(limit, Some(per_peer)),
            count_loopback: true,
            peers: Mutex::new(HashMap::new()),
        })
    }

    #[cfg(test)]
    fn take(slots: &Arc<Self>) -> Option<Slot> {
        Self::take_from(slots, None).ok()
    }

    fn take_from(slots: &Arc<Self>, peer: Option<IpAddr>) -> Result<Slot, Busy> {
        let (limit, per_peer) = slots.limits.load();
        slots
            .taken
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                (taken < limit).then_some(taken + 1)
            })
            .map_err(|_| Busy::All)?;
        let mut slot = Slot {
            slots: Arc::clone(slots),
            peer: None,
        };
        let counted = per_peer
            .zip(peer.map(|p| p.to_canonical()))
            .filter(|(_, peer)| slots.count_loopback || !peer.is_loopback());
        if let Some((per_peer, peer)) = counted {
            let mut peers = lock(&slots.peers);
            if peers.get(&peer).copied().unwrap_or(0) >= per_peer {
                return Err(Busy::Peer);
            }
            *peers.entry(peer).or_insert(0) += 1;
            slot.peer = Some(peer);
        }
        Ok(slot)
    }
}

struct PackedLimits(AtomicU64);

impl PackedLimits {
    fn new(limit: usize, per_peer: Option<usize>) -> Self {
        Self(AtomicU64::new(Self::pack(limit, per_peer)))
    }

    fn pack(limit: usize, per_peer: Option<usize>) -> u64 {
        let word = |v: usize| u64::from(u32::try_from(v).unwrap_or(u32::MAX));
        let low = per_peer.map_or(0, |p| word(p.saturating_add(1)));
        (word(limit) << 32) | low
    }

    fn store(&self, limit: usize, per_peer: Option<usize>) {
        self.0.store(Self::pack(limit, per_peer), Ordering::Release);
    }

    fn load(&self) -> (usize, Option<usize>) {
        let packed = self.0.load(Ordering::Acquire);
        let wide = |w: u64| usize::try_from(w).unwrap_or(usize::MAX);
        let low = packed & u64::from(u32::MAX);
        (wide(packed >> 32), (low > 0).then(|| wide(low - 1)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(peer) = self.peer {
            dec_count(&self.slots.peers, &peer);
        }
        self.slots.taken.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
fn serve_requests(
    server: &transport::BoundServer,
    shared: &Arc<Shared>,
    slots: &Arc<Slots>,
    streams: &Arc<Slots>,
) -> std::io::Error {
    serve_requests_with_queue(server, shared, slots.limits.load().0, 0, streams)
}

fn serve_requests_with_queue(
    server: &transport::BoundServer,
    shared: &Arc<Shared>,
    workers: usize,
    queue_cap: usize,
    streams: &Arc<Slots>,
) -> std::io::Error {
    let handler = Arc::clone(shared);
    let in_flight = Arc::new(ConnectionInFlight::new());
    let queue = workers::Workers::start(
        workers,
        queue_cap,
        "serve-request",
        move |guarded: GuardedRequest| {
            if let Err(error) = handle_captured(guarded, &handler) {
                eprintln!("serve: {error}");
            }
        },
    );
    let mut refusals = Refusals::default();
    let mut busy = BusyRefusals::new(Arc::clone(&in_flight));
    loop {
        let request = match server.recv() {
            Ok(request) => request,
            Err(error) => {
                if !queue.close_by(server.stopped_by()) {
                    eprintln!("serve: requests still under way past the deadline are left behind");
                }
                if !busy.close_by(server.stopped_by()) {
                    eprintln!(
                        "serve: lazy-body shed cleanups still pending past the deadline are left behind"
                    );
                }
                attach::wait_drained(attach::SHUTDOWN_DRAIN_WAIT);
                return error;
            }
        };
        let Some(client) = shared.peers.client(&request) else {
            refusals.refuse(request);
            continue;
        };
        let guarded = GuardedRequest {
            request,
            in_flight: in_flight.enter(client.abort.connection_id()),
        };
        if stream::is_stream(&guarded.request) {
            let taken = Slots::take_from(streams, shared.peer(&guarded.request).map(|p| p.ip()));
            let Ok(slot) = taken else {
                capture_overload();
                busy.refuse_guarded(
                    guarded,
                    BusyReply::Stream(taken.err()),
                    client.abort.clone(),
                );
                continue;
            };
            let shared = Arc::clone(shared);
            let route = guarded.request.url().to_owned();
            let spawned = std::thread::Builder::new()
                .name("serve-stream".to_string())
                .spawn(move || {
                    let _slot = slot;
                    if let Err(error) = handle_captured(guarded, &shared) {
                        eprintln!("serve: {error}");
                    }
                });
            if let Err(error) = spawned {
                server_error::capture_http(
                    ServerErrorService::SpawnServe,
                    &route,
                    500,
                    &format!("serve: failed to spawn stream worker thread: {error}"),
                );
                eprintln!("serve: no thread for a stream: {error}");
            }
            continue;
        }
        if let Err(guarded) = queue.offer(guarded) {
            capture_overload();
            busy.refuse_guarded(guarded, BusyReply::Queue, client.abort);
        }
    }
}

fn forbid_past_the_listener(request: Request) -> Result<(), String> {
    respond_error(
        request,
        403,
        "forbidden: not through this server's listener",
    )
}

struct AsyncQueue<T> {
    state: Mutex<(VecDeque<T>, bool)>,
    cond: Condvar,
}

impl<T> Default for AsyncQueue<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new((VecDeque::new(), false)),
            cond: Condvar::new(),
        }
    }
}

impl<T: Send + 'static> AsyncQueue<T> {
    fn push(&self, item: T) {
        lock(&self.state).0.push_back(item);
        self.cond.notify_one();
    }

    fn close(&self) {
        lock(&self.state).1 = true;
        self.cond.notify_all();
    }

    fn spawn_if_under(
        self: &Arc<Self>,
        started: &mut usize,
        cap: usize,
        name: &str,
        err_ctx: &str,
        handle: fn(T),
    ) {
        if *started < cap {
            let queue = Arc::clone(self);
            match std::thread::Builder::new()
                .name(name.to_string())
                .spawn(move || queue.drain_loop(handle))
            {
                Ok(_) => *started += 1,
                Err(error) => eprintln!("serve: {err_ctx}: {error}"),
            }
        }
    }

    fn drain_loop(&self, handle: fn(T)) {
        loop {
            let item = {
                let mut state = lock(&self.state);
                loop {
                    if let Some(item) = state.0.pop_front() {
                        break item;
                    }
                    if state.1 {
                        return;
                    }
                    state = self
                        .cond
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            handle(item);
        }
    }
}

#[derive(Default)]
struct Refusals {
    queue: Arc<AsyncQueue<Request>>,
    started: usize,
}

impl Refusals {
    fn refuse(&mut self, request: Request) {
        self.queue.push(request);
        self.queue.spawn_if_under(
            &mut self.started,
            REFUSERS,
            "serve-forbid",
            "no thread to refuse requests past the listener",
            |request| {
                if let Err(error) = forbid_past_the_listener(request) {
                    eprintln!("serve: {error}");
                }
            },
        );
    }
}

impl Drop for Refusals {
    fn drop(&mut self) {
        self.queue.close();
    }
}

#[derive(Default)]
struct ConnectionInFlight {
    counts: Mutex<HashMap<u64, usize>>,
}

impl ConnectionInFlight {
    fn new() -> Self {
        Self::default()
    }

    fn enter(self: &Arc<Self>, conn_id: u64) -> InFlightGuard {
        *lock(&self.counts).entry(conn_id).or_insert(0) += 1;
        InFlightGuard {
            tracker: Arc::clone(self),
            conn_id,
        }
    }

    fn count(&self, conn_id: u64) -> usize {
        lock(&self.counts).get(&conn_id).copied().unwrap_or(0)
    }
}

struct InFlightGuard {
    tracker: Arc<ConnectionInFlight>,
    conn_id: u64,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        dec_count(&self.tracker.counts, &self.conn_id);
    }
}

pub(super) struct GuardedRequest {
    request: Request,
    in_flight: InFlightGuard,
}

impl GuardedRequest {
    pub(super) fn request(&self) -> &Request {
        &self.request
    }

    pub(super) fn handle<F, R>(self, f: F) -> R
    where
        F: FnOnce(Request) -> R,
    {
        let result = f(self.request);
        drop(self.in_flight);
        result
    }

    pub(super) fn upgrade<R: std::io::Read>(
        self,
        protocol: &str,
        response: Response<R>,
    ) -> GuardedUpgrade {
        GuardedUpgrade {
            stream: self.request.upgrade(protocol, response),
            _in_flight: self.in_flight,
        }
    }

    #[cfg(test)]
    pub(super) fn test_wrap(request: Request) -> Self {
        Self::test_wrap_tracked(request, &Arc::new(ConnectionInFlight::new()), u64::MAX)
    }

    #[cfg(test)]
    fn test_wrap_tracked(
        request: Request,
        tracker: &Arc<ConnectionInFlight>,
        conn_id: u64,
    ) -> Self {
        Self {
            request,
            in_flight: tracker.enter(conn_id),
        }
    }
}

pub(super) struct GuardedUpgrade {
    stream: Box<dyn tiny_http::ReadWrite + Send>,
    _in_flight: InFlightGuard,
}

impl GuardedUpgrade {
    pub(super) fn stream_mut(&mut self) -> &mut Box<dyn tiny_http::ReadWrite + Send> {
        &mut self.stream
    }
}

#[cfg(test)]
struct BusyRequest {
    request: Request,
    reply: BusyReply,
    abort: transport::TransportAbort,
}

struct BusyItem {
    guarded: GuardedRequest,
    reply: BusyReply,
    abort: transport::TransportAbort,
}

fn bridge_done(abort: &transport::TransportAbort) -> bool {
    abort.bridge_eof() || abort.ensure_bridge_eof()
}

struct ShedItem {
    guarded: Option<GuardedRequest>,
    abort: transport::TransportAbort,
}

impl ShedItem {
    fn reap(mut self) {
        if let Some(guarded) = self.guarded.take() {
            guarded.handle(|request| drop(request.into_writer()));
        }
    }

    fn abandon_inner(&mut self) {
        let Some(guarded) = self.guarded.take() else {
            return;
        };
        if bridge_done(&self.abort) {
            guarded.handle(|request| drop(request.into_writer()));
        } else {
            std::mem::forget(guarded);
        }
    }
}

impl Drop for ShedItem {
    fn drop(&mut self) {
        self.abandon_inner();
    }
}

#[derive(Default)]
struct ShedState {
    waiting: VecDeque<ShedItem>,
    active: usize,
    closed: bool,
}

#[derive(Default)]
struct ShedShared {
    state: Mutex<ShedState>,
    work: Condvar,
    idle: Condvar,
    slot_freed: Condvar,
}

struct ShedActiveGuard(Arc<ShedShared>);

impl Drop for ShedActiveGuard {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.active = state.active.saturating_sub(1);
        if state.active == 0 && state.waiting.is_empty() {
            self.0.idle.notify_all();
        }
    }
}

#[derive(Default)]
struct ShedReaper {
    shared: Arc<ShedShared>,
    threads: Vec<std::thread::JoinHandle<()>>,
    closed: bool,
    #[cfg(test)]
    fail_spawn: bool,
}

impl ShedReaper {
    fn new() -> Self {
        Self::default()
    }

    fn ensure_reaper_capacity(&mut self) {
        #[cfg(test)]
        if self.fail_spawn {
            return;
        }
        if self.threads.len() >= SHED_REAPERS {
            return;
        }
        let need = {
            let state = lock(&self.shared.state);
            self.threads.is_empty() || state.active + state.waiting.len() > self.threads.len()
        };
        if !need {
            return;
        }
        let index = self.threads.len();
        let shared = Arc::clone(&self.shared);
        match std::thread::Builder::new()
            .name(format!("serve-shed-{index}"))
            .spawn(move || shared.run())
        {
            Ok(handle) => self.threads.push(handle),
            Err(error) => eprintln!("serve: no thread for lazy-body shed reaper {index}: {error}"),
        }
    }

    fn reap_eof(&self) -> usize {
        let purged = {
            let mut state = lock(&self.shared.state);
            let (purged, kept): (VecDeque<_>, VecDeque<_>) = state
                .waiting
                .drain(..)
                .partition(|item| item.abort.ensure_bridge_eof());
            state.waiting = kept;
            purged
        };
        if !purged.is_empty() {
            self.shared.slot_freed.notify_all();
        }
        let n = purged.len();
        purged.into_iter().for_each(ShedItem::reap);
        n
    }

    #[allow(clippy::result_large_err)]
    fn try_push_back(&self, item: ShedItem) -> Result<(), ShedItem> {
        let mut state = lock(&self.shared.state);
        if state.waiting.len() >= MAX_SHED_QUEUE {
            return Err(item);
        }
        state.waiting.push_back(item);
        Ok(())
    }

    #[allow(clippy::result_large_err)]
    fn enqueue_and_grow(&mut self, item: ShedItem) -> Result<(), ShedItem> {
        self.try_push_back(item)?;
        self.shared.work.notify_one();
        self.ensure_reaper_capacity();
        Ok(())
    }

    fn wait_for_slot(&self, at_most: Duration) {
        let _ = self
            .shared
            .slot_freed
            .wait_timeout(lock(&self.shared.state), at_most)
            .unwrap_or_else(PoisonError::into_inner);
    }

    #[cfg(test)]
    fn queue_len(&self) -> usize {
        lock(&self.shared.state).waiting.len()
    }

    fn is_closed(&self) -> bool {
        self.closed || lock(&self.shared.state).closed
    }

    fn close_by(&mut self, deadline: Instant) -> bool {
        self.closed = true;
        lock(&self.shared.state).closed = true;
        self.shared.work.notify_all();
        self.shared.slot_freed.notify_all();
        self.reap_eof();
        if self.threads.is_empty() {
            loop {
                self.reap_eof();
                self.ensure_reaper_capacity();
                if !self.threads.is_empty() {
                    break;
                }
                let idle = {
                    let s = lock(&self.shared.state);
                    s.waiting.is_empty() && s.active == 0
                };
                if idle {
                    return true;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                std::thread::sleep(left.min(Duration::from_millis(5)));
            }
            if self.threads.is_empty() {
                let remaining = std::mem::take(&mut lock(&self.shared.state).waiting);
                if !remaining.is_empty() {
                    eprintln!(
                        "serve: shed reaper close deadline reached with {} queued lazy bundle(s) still unconfirmed; abandoning them without blocking on open bridges",
                        remaining.len()
                    );
                }
                drop(remaining);
                self.shared.slot_freed.notify_all();
                return false;
            }
        }
        let (state, _) = self
            .shared
            .idle
            .wait_timeout_while(
                lock(&self.shared.state),
                deadline.saturating_duration_since(Instant::now()),
                |s| !s.waiting.is_empty() || s.active > 0,
            )
            .unwrap_or_else(PoisonError::into_inner);
        if !state.waiting.is_empty() || state.active > 0 {
            self.threads.clear();
            return false;
        }
        drop(state);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
        true
    }
}

impl ShedShared {
    fn run(self: &Arc<Self>) {
        loop {
            let item = {
                let mut state = lock(&self.state);
                loop {
                    if let Some(item) = state.waiting.pop_front() {
                        state.active += 1;
                        self.slot_freed.notify_all();
                        break item;
                    }
                    if state.closed {
                        return;
                    }
                    state = self
                        .work
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            let _active = ShedActiveGuard(Arc::clone(self));
            item.reap();
        }
    }
}

impl Drop for ShedReaper {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.close_by(Instant::now() + SHED_DROP_GRACE);
        }
    }
}

#[derive(Default)]
struct BusyRefusals {
    queue: Arc<AsyncQueue<BusyItem>>,
    started: usize,
    in_flight: Arc<ConnectionInFlight>,
    shed_reaper: ShedReaper,
}

impl BusyRefusals {
    fn new(in_flight: Arc<ConnectionInFlight>) -> Self {
        Self {
            queue: Arc::default(),
            started: 0,
            in_flight,
            shed_reaper: ShedReaper::new(),
        }
    }

    #[cfg(test)]
    fn refuse(&mut self, raw: BusyRequest) {
        let guarded = GuardedRequest {
            request: raw.request,
            in_flight: self.in_flight.enter(raw.abort.connection_id()),
        };
        self.refuse_guarded(guarded, raw.reply, raw.abort);
    }

    fn refuse_guarded(
        &mut self,
        guarded: GuardedRequest,
        reply: BusyReply,
        abort: transport::TransportAbort,
    ) {
        if self.in_flight.count(abort.connection_id()) > 1 {
            self.shed(guarded, &abort, "busy-in-flight");
            return;
        }
        {
            let mut state = lock(&self.queue.state);
            if state.0.len() >= MAX_BUSY_QUEUE {
                drop(state);
                self.shed(guarded, &abort, "busy-queue-full");
                return;
            }
            state.0.push_back(BusyItem {
                guarded,
                reply,
                abort,
            });
        }
        self.queue.cond.notify_one();
        self.queue.spawn_if_under(
            &mut self.started,
            BUSY_REFUSERS,
            "serve-busy",
            "no thread to answer busy refusals",
            Self::answer_one,
        );
    }

    fn close_by(&mut self, deadline: Instant) -> bool {
        self.queue.close();
        self.shed_reaper.close_by(deadline)
    }

    fn shed(
        &mut self,
        guarded: GuardedRequest,
        abort: &transport::TransportAbort,
        context: &'static str,
    ) {
        if !abort.abort_within(Duration::from_millis(50)) {
            eprintln!(
                "serve: busy refusal ({context}) did not sever within 50 ms; confirming bridge EOF directly"
            );
        }
        if !request_has_lazy_body(&guarded.request) {
            guarded.handle(|request| drop(request.into_writer()));
            return;
        }
        self.shed_reaper.reap_eof();
        let mut pending = ShedItem {
            guarded: Some(guarded),
            abort: abort.clone(),
        };
        if bridge_done(abort) {
            self.shed_reaper.ensure_reaper_capacity();
            if self.shed_reaper.threads.is_empty() {
                pending.reap();
            } else if let Err(item) = self.shed_reaper.enqueue_and_grow(pending) {
                item.reap();
            }
            return;
        }
        let mut logged_cap = false;
        loop {
            self.shed_reaper.ensure_reaper_capacity();
            match self.shed_reaper.enqueue_and_grow(pending) {
                Ok(()) => return,
                Err(returned) => pending = returned,
            }
            if !logged_cap {
                logged_cap = true;
                eprintln!(
                    "serve: busy refusal ({context}) shed queue at strict cap {MAX_SHED_QUEUE} with unconfirmed bridge EOF; bounded wait for a slot"
                );
            }
            if bridge_done(abort) {
                pending.reap();
                return;
            }
            if self.shed_reaper.reap_eof() > 0 {
                continue;
            }
            if attach::draining() || abort.door_halted() || self.shed_reaper.is_closed() {
                if bridge_done(abort) {
                    pending.reap();
                    return;
                }
                self.shed_reaper.reap_eof();
                match self.shed_reaper.enqueue_and_grow(pending) {
                    Ok(()) => return,
                    Err(returned) => pending = returned,
                }
                eprintln!(
                    "serve: busy refusal ({context}) exiting shed cap loop at shutdown with queue full ({MAX_SHED_QUEUE}) and an unconfirmed bridge; abandoning the pending bundle"
                );
                drop(pending);
                return;
            }
            self.shed_reaper.wait_for_slot(Duration::from_millis(10));
        }
    }

    fn answer_one(
        BusyItem {
            guarded,
            reply,
            abort,
        }: BusyItem,
    ) {
        let message = reply.message();
        guarded.handle(|request| {
            if !request_has_lazy_body(&request) {
                let _guard = abort.arm_abort_at(Instant::now() + BUSY_REPLY_DEADLINE);
                if let Err(error) =
                    request.respond(json_response_plain(503, &json!({ "error": message })))
                {
                    eprintln!("serve: busy refusal answer failed: {error}");
                }
            } else if let Err(error) = respond_terminal_json(
                request,
                &abort,
                503,
                "Service Unavailable",
                message,
                BUSY_REPLY_DEADLINE,
            ) {
                eprintln!("serve: terminal busy refusal failed: {error}");
            }
        });
    }
}

impl Drop for BusyRefusals {
    fn drop(&mut self) {
        self.queue.close();
    }
}

pub(super) fn request_connection_upgrade(request: &Request) -> bool {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Connection"))
        .is_some_and(|h| h.value.as_str().to_ascii_lowercase().contains("upgrade"))
}

pub(super) fn request_has_lazy_body(request: &Request) -> bool {
    if request_connection_upgrade(request)
        || request
            .headers()
            .iter()
            .any(|h| h.field.equiv("Transfer-Encoding"))
    {
        return true;
    }
    match request.body_length() {
        None | Some(0) => false,
        Some(len) if len <= 1024 => request.headers().iter().any(|h| {
            h.field.equiv("Expect") && h.value.as_str().trim().eq_ignore_ascii_case("100-continue")
        }),
        Some(_) => true,
    }
}

pub(super) struct TerminalReply<'a> {
    pub(super) status: u16,
    pub(super) reason: &'a str,
    pub(super) body: &'a [u8],
    pub(super) content_type: &'a str,
    pub(super) extra_headers: &'a [(&'a str, &'a str)],
}

fn respond_terminal_json(
    request: Request,
    abort: &transport::TransportAbort,
    status: u16,
    reason: &str,
    message: &str,
    deadline: Duration,
) -> Result<(), String> {
    let body = serde_json::to_vec(&json!({ "error": message }))
        .map_err(|error| format!("encode terminal JSON: {error}"))?;
    respond_terminal_raw(
        request,
        abort,
        &TerminalReply {
            status,
            reason,
            body: &body,
            content_type: "application/json; charset=utf-8",
            extra_headers: &[],
        },
        deadline,
    )
}

fn respond_terminal_raw(
    request: Request,
    abort: &transport::TransportAbort,
    reply: &TerminalReply<'_>,
    deadline: Duration,
) -> Result<(), String> {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let is_head = *request.method() == Method::Head;
    let Some(sentinel) = abort.begin_terminal_close(Instant::now() + deadline) else {
        drop(request.into_writer());
        return Ok(());
    };
    let mut writer = request.into_writer();
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n",
        reply.status, reply.reason, reply.content_type
    );
    for (name, value) in reply.extra_headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if let Some(link) = successor_link() {
        let _ = write!(head, "{link}\r\n");
    }
    let _ = write!(head, "Content-Length: {}\r\n\r\n", reply.body.len());
    writer
        .write_all(head.as_bytes())
        .and_then(|()| {
            if is_head {
                Ok(())
            } else {
                writer.write_all(reply.body)
            }
        })
        .and_then(|()| writer.write_all(sentinel.as_bytes()))
        .and_then(|()| writer.flush())
        .map_err(|error| format!("write terminal response: {error}"))?;
    drop(writer);
    Ok(())
}

fn serve_token() -> Result<Option<String>, String> {
    serve_token_with(
        env_value("CREDENTIALS_DIRECTORY").as_deref().map(Path::new),
        env_value("SPAWN_SERVE_TOKEN"),
    )
}

fn serve_token_with(
    cred_dir: Option<&Path>,
    env_token: Option<String>,
) -> Result<Option<String>, String> {
    if let Some(token) = crate::config::load_credential_secret(cred_dir, "spawn-serve.token")? {
        return Ok(Some(token.into_inner()));
    }
    Ok(env_token)
}

fn access_token(address: &str, token: Option<String>) -> Result<Option<String>, String> {
    if let Some(token) = &token
        && !is_header_safe_token(token)
    {
        return Err(format!(
            "refusing to serve with this SPAWN_SERVE_TOKEN: a token is 1 to {MAX_TOKEN_LEN} visible ASCII characters (no space, newline or other byte), so a browser can send it as a header (web/src/token.ts holds the same rule)"
        ));
    }
    if token.is_none() && !is_loopback(address) {
        return Err(format!(
            "refusing to serve on {address} without SPAWN_SERVE_TOKEN; bind 127.0.0.1 or set a token"
        ));
    }
    Ok(token)
}

fn plain(address: SocketAddr) -> SocketAddr {
    match address {
        SocketAddr::V6(v6) => v6
            .ip()
            .to_ipv4_mapped()
            .map_or(address, |v4| SocketAddr::new(IpAddr::V4(v4), v6.port())),
        SocketAddr::V4(_) => address,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ProcSocket {
    local: SocketAddr,
    remote: SocketAddr,
    uid: u32,
}

fn proc_address(text: &str) -> Option<SocketAddr> {
    let (address, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |hex: &str| u32::from_str_radix(hex, 16).ok().map(u32::to_ne_bytes);
    let ip = match address.len() {
        8 => IpAddr::from(word(address)?),
        32 => {
            let mut bytes = [0u8; 16];
            for (index, chunk) in bytes.chunks_mut(4).enumerate() {
                chunk.copy_from_slice(&word(address.get(index * 8..index * 8 + 8)?)?);
            }
            IpAddr::from(bytes)
        }
        _ => return None,
    };
    Some(plain(SocketAddr::new(ip, port)))
}

fn proc_sockets(table: &str) -> Vec<ProcSocket> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            Some(ProcSocket {
                local: proc_address(fields.get(1)?)?,
                remote: proc_address(fields.get(2)?)?,
                uid: fields.get(7)?.parse().ok()?,
            })
        })
        .collect()
}

fn peer_uid(peer: SocketAddr, port: u16, tables: &[String]) -> Option<u32> {
    let peer = plain(peer);
    tables
        .iter()
        .flat_map(|t| proc_sockets(t))
        .find(|s| s.local == peer && s.remote.port() == port)
        .map(|s| s.uid)
}

fn owner_uid() -> Option<u32> {
    Path::new("/proc/self")
        .exists()
        .then(spawn_host::current_uid)
}

fn local_exemption(
    enabled: bool,
    peer: Option<SocketAddr>,
    peer_uid: Option<u32>,
    owner: Option<u32>,
) -> bool {
    enabled
        && peer.is_some_and(|p| plain(p).ip().is_loopback())
        && owner.is_some()
        && peer_uid == owner
}

fn owners_own_request(peer: Option<SocketAddr>, shared: &Shared) -> bool {
    shared.local_open && owners_client(peer, shared.port)
}

fn owners_client(peer: Option<SocketAddr>, port: Option<u16>) -> bool {
    let tables: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect();
    let uid = peer
        .zip(port)
        .and_then(|(p, port)| peer_uid(p, port, &tables));
    local_exemption(true, peer, uid, owner_uid())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Network {
    address: IpAddr,
    prefix: u8,
}

impl Network {
    fn contains(&self, ip: IpAddr) -> bool {
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
            IpAddr::V4(_) => ip,
        };
        let prefix = u32::from(self.prefix);
        match (self.address, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

fn open_networks(text: Option<&str>) -> Result<Vec<Network>, String> {
    let mut networks = Vec::new();
    for entry in text
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let refuse = |why: &str| {
            format!("refusing to serve: SPAWN_SERVE_OPEN_NETWORKS entry {entry:?} {why}")
        };
        let (addr_s, prefix_s) = entry
            .split_once('/')
            .map_or((entry, None), |(a, p)| (a, Some(p)));
        let address: IpAddr = addr_s
            .parse()
            .map_err(|_| refuse("is not an IP address or CIDR"))?;
        let width: u8 = if address.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix_s {
            None => width,
            Some(p) => p
                .parse::<u8>()
                .ok()
                .filter(|v| *v <= width)
                .ok_or_else(|| refuse("has no valid prefix length"))?,
        };
        if prefix == 0 {
            return Err(refuse("opens every address: set no token instead of that"));
        }
        networks.push(Network { address, prefix });
    }
    Ok(networks)
}

fn origin_matches_http_host(origin: Option<&str>, host: &str) -> bool {
    origin.is_none_or(|origin| {
        origin
            .trim()
            .strip_prefix("http://")
            .is_some_and(|rest| authority(rest) == host)
    })
}

fn open_network_request(
    peer: Option<SocketAddr>,
    host: Option<&str>,
    origin: Option<&str>,
    port: Option<u16>,
    open: &[Network],
) -> bool {
    let inside = |ip: IpAddr| open.iter().any(|n| n.contains(ip));
    let (Some(peer), Some(host), Some(port)) = (peer, host, port) else {
        return false;
    };
    if !inside(plain(peer).ip()) {
        return false;
    }
    let host_auth = authority(host);
    let named: Option<SocketAddr> = host_auth.parse().ok();
    named.is_some_and(|n| n.port() == port && inside(n.ip()))
        && origin_matches_http_host(origin, &host_auth)
}

fn is_header_safe_token(token: &str) -> bool {
    (1..=MAX_TOKEN_LEN).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic())
}

fn is_loopback(address: &str) -> bool {
    let Ok(resolved) = std::net::ToSocketAddrs::to_socket_addrs(address) else {
        return false;
    };
    let resolved: Vec<SocketAddr> = resolved.collect();
    !resolved.is_empty() && resolved.iter().all(|s| s.ip().is_loopback())
}

fn server_hosts(address: &str, port: u16) -> Vec<String> {
    let mut hosts: Vec<String> = ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .map(|h| format!("{h}:{port}"))
        .collect();
    let bound = address
        .rsplit_once(':')
        .map_or(address, |(h, _)| h)
        .to_ascii_lowercase();
    let wildcard = bound
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_unspecified());
    if !bound.is_empty() && !wildcard {
        let named = format!("{bound}:{port}");
        if !hosts.contains(&named) {
            hosts.push(named);
        }
    }
    hosts
}

fn authority(text: &str) -> String {
    let text = text.trim().to_ascii_lowercase();
    let has_port = match text.rfind(']') {
        Some(close) => text[close..].contains(':'),
        None => text.contains(':'),
    };
    if has_port { text } else { format!("{text}:80") }
}

fn tokenless_request(host: Option<&str>, origin: Option<&str>, hosts: &[String]) -> bool {
    let Some(host) = host.map(authority) else {
        return false;
    };
    hosts.contains(&host) && origin_matches_http_host(origin, &host)
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

fn header_list(request: &Request, name: &'static str) -> Option<String> {
    let values: Vec<&str> = request
        .headers()
        .iter()
        .filter(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

fn presented_token<'a>(request: &'a Request, query: &'a str) -> Option<&'a str> {
    header(request, "Authorization")
        .and_then(|v| {
            let (scheme, rest) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim())
        })
        .or_else(|| parameter(query, "token"))
}

enum ReaderContext {
    Pooled {
        pool: Arc<ipc::RoleConnPool>,
        parked: Option<ipc::PoolSlot>,
        reused_any: bool,
    },
    #[cfg(test)]
    UrlOverride(String),
}

enum OpenMode {
    Pooled {
        pool: Arc<ipc::RoleConnPool>,
        parked: Option<ipc::PoolSlot>,
    },
    #[cfg(test)]
    Override(String),
    Ambient,
}

std::thread_local! {
    static READER_CONTEXT: std::cell::RefCell<Option<ReaderContext>> = const { std::cell::RefCell::new(None) };
}

static AMBIENT_READER_POOLS: LazyLock<Mutex<HashMap<String, Arc<ipc::RoleConnPool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) struct PooledStore {
    slot: Option<ipc::PoolSlot>,
}

impl PooledStore {
    pub(super) fn mark_broken(&self) {
        if let Some(slot) = &self.slot {
            slot.mark_broken();
        }
    }
}

impl std::ops::Deref for PooledStore {
    type Target = spawn_postgres::PostgresStore;

    fn deref(&self) -> &Self::Target {
        self.slot
            .as_ref()
            .expect("pooled store slot present until drop")
            .store()
    }
}

impl Drop for PooledStore {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            if std::thread::panicking() || slot.is_broken() {
                drop(slot);
                return;
            }
            READER_CONTEXT.with(|cell| {
                if let Some(ReaderContext::Pooled { parked, .. }) = cell.borrow_mut().as_mut()
                    && parked.is_none()
                {
                    *parked = Some(slot);
                    return;
                }
                drop(slot);
            });
        }
    }
}

fn reader_pool_for_url(url: &str) -> Arc<ipc::RoleConnPool> {
    let mut map = lock(&AMBIENT_READER_POOLS);
    if let Some(pool) = map.get(url) {
        return Arc::clone(pool);
    }
    let config =
        ipc::PoolConfig::from_serve_pool_env(&crate::config::serve_pool_env()).unwrap_or_default();
    let pool = ipc::RoleConnPool::new(
        "reads",
        zeroize::Zeroizing::new(url.to_string()),
        config.reads,
        config.wait_timeout,
    );
    if map.len() > 32 {
        map.clear();
    }
    map.insert(url.to_string(), Arc::clone(&pool));
    pool
}

pub(super) fn checkout_pooled(pool: &Arc<ipc::RoleConnPool>) -> Result<PooledStore, String> {
    let mut slot = pool.acquire().map_err(err)?;
    slot.ensure_connected().map_err(err)?;
    Ok(PooledStore { slot: Some(slot) })
}

struct ReaderContextReset(Option<ReaderContext>);
impl Drop for ReaderContextReset {
    fn drop(&mut self) {
        READER_CONTEXT.with(|cell| *cell.borrow_mut() = self.0.take());
    }
}

pub(super) fn run_with_reader_pool_status<T>(
    pool: &Arc<ipc::RoleConnPool>,
    acquire_upfront: bool,
    mut f: impl FnMut() -> T,
    is_backend_failure: impl Fn(&T) -> bool,
    busy_fallback: impl FnOnce(ipc::PoolError) -> T,
) -> T {
    for attempt in 0..2 {
        let initial_slot = if acquire_upfront {
            match pool.acquire() {
                Ok(slot) => Some(slot),
                Err(e) => return busy_fallback(e),
            }
        } else {
            None
        };
        let prev = READER_CONTEXT.with(|cell| {
            cell.borrow_mut().replace(ReaderContext::Pooled {
                pool: Arc::clone(pool),
                parked: initial_slot,
                reused_any: false,
            })
        });
        let _reset = ReaderContextReset(prev);
        let result = f();
        let (parked, reused_any) = READER_CONTEXT.with(|cell| match cell.borrow_mut().take() {
            Some(ReaderContext::Pooled {
                parked, reused_any, ..
            }) => (parked, reused_any),
            other => {
                *cell.borrow_mut() = other;
                (None, false)
            }
        });
        if is_backend_failure(&result) {
            let mut can_retry = reused_any;
            if let Some(slot) = parked {
                if slot.was_reused() {
                    can_retry = true;
                }
                if slot.is_connected() {
                    slot.mark_broken();
                }
                drop(slot);
            }
            if attempt == 0 && can_retry {
                continue;
            }
        } else {
            drop(parked);
        }
        return result;
    }
    unreachable!("reader retry loop exits within two attempts")
}

pub(super) fn clone_reader_pool() -> Option<Arc<ipc::RoleConnPool>> {
    READER_CONTEXT.with(|cell| match cell.borrow().as_ref() {
        Some(ReaderContext::Pooled { pool, .. }) => Some(Arc::clone(pool)),
        _ => None,
    })
}

pub(super) fn with_scoped_reader<T>(
    pool: &Arc<ipc::RoleConnPool>,
    f: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    run_with_reader_pool_status(pool, false, f, Result::is_err, |e| Err(err(e)))
}

#[cfg(test)]
pub(super) fn with_reader_url<T>(url: &str, f: impl FnOnce() -> T) -> T {
    let prev = READER_CONTEXT.with(|slot| {
        slot.borrow_mut()
            .replace(ReaderContext::UrlOverride(url.to_string()))
    });
    let _reset = ReaderContextReset(prev);
    f()
}

pub(super) fn reader_target() -> u64 {
    READER_CONTEXT.with(|cell| match cell.borrow().as_ref() {
        Some(ReaderContext::Pooled { pool, .. }) => pool.target(),
        #[cfg(test)]
        Some(ReaderContext::UrlOverride(url)) => ipc::target_of(url),
        None => 0,
    })
}

pub(super) fn give_back_reader() {
    READER_CONTEXT.with(|cell| {
        if let Some(ReaderContext::Pooled { parked, .. }) = cell.borrow_mut().as_mut() {
            drop(parked.take());
        }
    });
}

fn open_store() -> Result<PooledStore, String> {
    let mode = READER_CONTEXT.with(|cell| match cell.borrow_mut().as_mut() {
        Some(ReaderContext::Pooled { pool, parked, .. }) => OpenMode::Pooled {
            pool: Arc::clone(pool),
            parked: parked.take(),
        },
        #[cfg(test)]
        Some(ReaderContext::UrlOverride(url)) => OpenMode::Override(url.clone()),
        None => OpenMode::Ambient,
    });
    match mode {
        OpenMode::Pooled { pool, parked } => {
            let mut slot = match parked {
                Some(slot) => slot,
                None => pool.acquire().map_err(err)?,
            };
            slot.ensure_connected().map_err(err)?;
            if slot.was_reused() {
                READER_CONTEXT.with(|cell| {
                    if let Some(ReaderContext::Pooled { reused_any, .. }) =
                        cell.borrow_mut().as_mut()
                    {
                        *reused_any = true;
                    }
                });
            }
            Ok(PooledStore { slot: Some(slot) })
        }
        #[cfg(test)]
        OpenMode::Override(url) => {
            if url.trim().is_empty() {
                return Err("SPAWN_DATABASE_URL is not set".to_string());
            }
            checkout_pooled(&reader_pool_for_url(&url))
        }
        OpenMode::Ambient => {
            let controller = env_value("SPAWN_DATABASE_URL")
                .ok_or_else(|| "SPAWN_DATABASE_URL is not set".to_string())?;
            let url = match env_value("SPAWN_SERVE_DATABASE_URL") {
                Some(url) => url,
                None => spawn_postgres::role_url_with_passfile(
                    &controller,
                    "spawn_reader",
                    crate::config::pg_passfile().as_deref(),
                )?,
            };
            checkout_pooled(&reader_pool_for_url(&url))
        }
    }
}

fn human_pool(shared: &Shared) -> Result<Arc<ipc::RoleConnPool>, (u16, String)> {
    match &shared.pools {
        Ok(Some(pools)) => pools
            .human
            .clone()
            .ok_or_else(|| (500, "SPAWN_DATABASE_URL is not set".to_string())),
        Ok(None) => Err((500, "SPAWN_DATABASE_URL is not set".to_string())),
        Err(e) => Err((500, e.clone())),
    }
}

fn checkout_human(shared: &Shared) -> Result<ipc::CheckedOutConn, (u16, String)> {
    human_pool(shared)?
        .checkout_verified()
        .map_err(ipc::PoolError::status_and_message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AccessDenied {
    Unauthorized,
    UnauthorizedInvalidCookie,
    ForbiddenHostOrOrigin,
}

fn access(
    request: &Request,
    query: &str,
    shared: &Shared,
    lookup: device_auth::DeviceLookup,
) -> Result<AuthPrincipal, AccessDenied> {
    let (host, origin) = (header(request, "Host"), header(request, "Origin"));
    let named = tokenless_request(host, origin, &shared.hosts);
    let peer = shared.peer(request);
    let presented = presented_token(request, query);
    let cookie_token = device_auth::extract_device_cookie(request);
    let Some(master) = shared.token.as_deref() else {
        if presented.is_some() {
            return Err(AccessDenied::Unauthorized);
        }
        if cookie_token.is_some() {
            return Err(AccessDenied::UnauthorizedInvalidCookie);
        }
        return named
            .then_some(AuthPrincipal::LocalOwner)
            .ok_or(AccessDenied::ForbiddenHostOrOrigin);
    };
    if let Some(raw) = presented {
        if let Some(p) =
            auth_token::authenticate_bearer(raw, master, auth_token::current_epoch_secs().ok())
        {
            return Ok(p);
        }
        if let device_auth::DeviceVerdict::Active(p) =
            device_auth::verify_device_credential(raw, shared, false, lookup)
        {
            return Ok(p);
        }
        return Err(AccessDenied::Unauthorized);
    }
    if let Some(raw_cookie) = cookie_token {
        return match device_auth::verify_device_credential(raw_cookie, shared, true, lookup) {
            device_auth::DeviceVerdict::Active(p) => Ok(p),
            device_auth::DeviceVerdict::Rejected => Err(AccessDenied::UnauthorizedInvalidCookie),
            device_auth::DeviceVerdict::Unavailable => Err(AccessDenied::Unauthorized),
        };
    }
    ((named && owners_own_request(peer, shared))
        || open_network_request(peer, host, origin, shared.port, &shared.open))
    .then_some(AuthPrincipal::LocalOwner)
    .ok_or(AccessDenied::Unauthorized)
}

pub(super) const ROUTES: &[(&str, &str)] = &[
    ("GET", "/api/overview"),
    ("GET", "/api/home"),
    ("GET", "/api/fleet"),
    ("GET", "/api/attention"),
    ("GET", "/api/missions"),
    ("GET", "/api/events"),
    ("GET", "/api/sessions/<id>"),
    ("GET", "/api/sessions/<id>/commands"),
    ("GET", "/api/sessions/<id>/judgements"),
    ("GET", "/api/sessions/<id>/pane"),
    ("GET", "/api/tasks/<n>"),
    ("GET", "/api/tasks/<n>/gate"),
    ("GET", "/api/tasks/<n>/checkpoints"),
    ("GET", "/api/objectives"),
    ("GET", "/api/objectives/<m>/<n>"),
    ("GET", "/api/objectives/pane"),
    ("GET", "/api/scorecard"),
    ("GET", "/api/scorecard/fleet"),
    ("GET", "/api/interventions"),
    ("GET", "/api/alerts"),
    ("GET", "/api/cost"),
    ("GET", "/api/core-lines"),
    ("GET", "/api/subscriptions"),
    ("GET", "/api/verifications"),
    ("GET", "/api/nodes"),
    ("GET", "/api/grading"),
    ("GET", "/api/capabilities"),
    ("GET", "/api/features"),
    ("GET", "/api/features/coverage"),
    ("GET", "/api/features/coverage/projects"),
    ("GET", "/api/stream"),
    ("GET", "/api/approvals"),
    ("GET", "/api/context/digest"),
    ("GET", "/api/prov/who"),
    ("GET", "/api/prov/change/<id>"),
    ("GET", "/api/prov/blast"),
    ("GET", "/api/automations"),
    ("GET", "/api/deliverables"),
    ("GET", "/api/deliverables/media/<sha256>"),
    ("GET", "/api/auth/sso-bounce"),
    ("GET", "/api/push/config"),
    ("POST", "/api/sessions/<id>/input"),
    ("POST", "/api/sessions/<id>/key"),
    ("POST", "/api/sessions/<id>/restart"),
    ("POST", "/api/sessions/<id>/reassign"),
    ("POST", "/api/sessions/<id>/side-chat"),
    ("POST", "/api/missions/<id>/resume"),
    ("POST", "/api/missions/<id>/pause"),
    ("POST", "/api/master/message"),
    ("POST", "/api/approvals/<session_id>/act"),
    ("POST", "/api/attention/triage"),
    ("POST", "/api/tasks/<n>/checkpoints/action"),
    ("POST", "/api/tasks/<n>/memory"),
    ("POST", "/api/missions/<id>/memory"),
    ("POST", "/api/features/scan"),
    ("POST", "/api/features/associate"),
    ("POST", "/api/automations/act"),
    ("POST", "/api/nodes/<name>/guardian/ensure"),
    ("POST", "/api/push/settings"),
    ("POST", "/api/push/subscriptions"),
    ("POST", "/api/push/subscriptions/unregister"),
    ("POST", "/api/grading/ui-eval"),
];

const ALIASES: &[(&str, &str)] = &[
    ("/api/session/<id>", "/api/sessions/<id>"),
    ("/api/fleet/<id>/commands", "/api/sessions/<id>/commands"),
    (
        "/api/fleet/<id>/judgements",
        "/api/sessions/<id>/judgements",
    ),
    ("/api/pane/<id>", "/api/sessions/<id>/pane"),
    ("/api/session/<id>/input", "/api/sessions/<id>/input"),
    ("/api/session/<id>/key", "/api/sessions/<id>/key"),
    ("/api/session/<id>/restart", "/api/sessions/<id>/restart"),
    ("/api/session/<id>/reassign", "/api/sessions/<id>/reassign"),
    ("/api/mission/<id>/resume", "/api/missions/<id>/resume"),
    ("/api/mission/<id>/pause", "/api/missions/<id>/pause"),
    ("/api/missions/task/<n>", "/api/tasks/<n>"),
    ("/api/rsi/task/<n>", "/api/tasks/<n>/gate"),
    ("/api/rsi", "/api/objectives"),
    ("/api/rsi/objective/<m>/<n>", "/api/objectives/<m>/<n>"),
    ("/api/rsi/pane", "/api/objectives/pane"),
];

fn fit<'a>(pattern: &str, path: &'a str) -> Option<Vec<&'a str>> {
    let (mut wanted, mut given, mut values) = (pattern.split('/'), path.split('/'), Vec::new());
    loop {
        match (wanted.next(), given.next()) {
            (None, None) => return Some(values),
            (Some(want), Some(seg)) if want.starts_with('<') && want.ends_with('>') => {
                if seg.is_empty() {
                    return None;
                }
                values.push(seg);
            }
            (Some(want), Some(seg)) if want == seg => {}
            _ => return None,
        }
    }
}

pub(super) fn route(path: &str) -> Option<(&'static str, &'static str, Vec<&str>)> {
    ROUTES
        .iter()
        .find_map(|(method, pattern)| fit(pattern, path).map(|values| (*method, *pattern, values)))
}

fn canonical(path: &str) -> Option<(String, &'static str)> {
    ALIASES.iter().find_map(|(legacy, successor)| {
        let mut values = fit(legacy, path)?.into_iter();
        let rewritten: Vec<&str> = successor
            .split('/')
            .map(|seg| {
                if seg.starts_with('<') {
                    values.next().unwrap_or(seg)
                } else {
                    seg
                }
            })
            .collect();
        Some((rewritten.join("/"), *legacy))
    })
}

std::thread_local! {
    static SUCCESSOR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

struct Successor;
impl Successor {
    fn new(path: String) -> Self {
        SUCCESSOR.with(|s| *s.borrow_mut() = Some(path));
        Self
    }
}
impl Drop for Successor {
    fn drop(&mut self) {
        SUCCESSOR.with(|s| s.borrow_mut().take());
    }
}

fn successor_link() -> Option<Header> {
    SUCCESSOR.with(|s| {
        s.borrow().as_deref().filter(|p| linkable(p)).and_then(|p| {
            Header::from_bytes("Link", format!("<{p}>; rel=\"successor-version\"")).ok()
        })
    })
}

fn linkable(path: &str) -> bool {
    !path.is_empty()
        && path
            .bytes()
            .all(|b| (0x21..=0x7E).contains(&b) && !matches!(b, b'<' | b'>' | b'"'))
}

static LOGGED_ALIASES: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

fn alias_log_line(legacy: &'static str) -> String {
    let successor = ALIASES
        .iter()
        .find(|(p, _)| *p == legacy)
        .map_or("?", |(_, s)| *s);
    format!(
        "serve: legacy path {legacy} answered as {successor} (logged once; docs/api.md lists the canonical routes)"
    )
}

fn log_alias(legacy: &'static str) {
    if LOGGED_ALIASES
        .lock()
        .is_ok_and(|mut logged| logged.insert(legacy))
    {
        eprintln!("{}", alias_log_line(legacy));
    }
}

fn with_shared_reader<T>(
    shared: &Shared,
    f: impl FnMut() -> T,
    is_backend_failure: impl Fn(&T) -> bool,
    busy_fallback: impl FnOnce(ipc::PoolError) -> T,
) -> T {
    with_reader(reader_pool(shared), f, is_backend_failure, busy_fallback)
}

fn reader_pool(shared: &Shared) -> Option<&Arc<ipc::RoleConnPool>> {
    shared.pools.as_ref().ok()?.as_ref().map(|p| &p.reader)
}

fn with_reader<T>(
    pool: Option<&Arc<ipc::RoleConnPool>>,
    mut f: impl FnMut() -> T,
    is_backend_failure: impl Fn(&T) -> bool,
    busy_fallback: impl FnOnce(ipc::PoolError) -> T,
) -> T {
    match pool {
        Some(pool) => {
            run_with_reader_pool_status(pool, false, f, is_backend_failure, busy_fallback)
        }
        None => f(),
    }
}

fn busy_answer(e: ipc::PoolError) -> answers::Answer {
    let (status, msg) = e.status_and_message();
    answers::Answer::new(status, json!({ "error": msg }).to_string(), None)
}

struct WatermarkState {
    kept: Option<(Instant, ServeWatermark)>,
    flight: Option<Arc<input_cache::Flight<ServeWatermark>>>,
    generation: u64,
}

fn serve_watermark(pool: Option<&Arc<ipc::RoleConnPool>>) -> Option<ServeWatermark> {
    static STATE: Mutex<WatermarkState> = Mutex::new(WatermarkState {
        kept: None,
        flight: None,
        generation: 0,
    });
    struct WatermarkFlightGuard {
        flight: Arc<input_cache::Flight<ServeWatermark>>,
        finished: bool,
    }
    impl Drop for WatermarkFlightGuard {
        fn drop(&mut self) {
            if !self.finished {
                let mut state = lock(&STATE);
                if state
                    .flight
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
                {
                    state.flight = None;
                }
                drop(state);
                self.flight.end(Err("watermark load panicked".to_string()));
            }
        }
    }
    let flight = {
        let mut state = lock(&STATE);
        if let Some((at, mark)) = state.kept
            && at.elapsed() < WATERMARK_TTL
        {
            return Some(mark);
        }
        if let Some(in_flight) = &state.flight {
            let wait = Arc::clone(in_flight);
            drop(state);
            return wait.wait().ok().map(|m| *m);
        }
        state.generation = state.generation.wrapping_add(1);
        let f = input_cache::Flight::new(state.generation, Instant::now());
        state.flight = Some(Arc::clone(&f));
        f
    };
    let mut guard = WatermarkFlightGuard {
        flight: Arc::clone(&flight),
        finished: false,
    };
    let read = || open_store().and_then(|s| s.serve_watermark());
    let loaded = with_reader(pool, read, |_| false, |e| Err(e.to_string()));
    let outcome = match loaded {
        Ok(mark) => {
            let mut state = lock(&STATE);
            state.kept = Some((Instant::now(), mark));
            if state
                .flight
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &flight))
            {
                state.flight = None;
            }
            drop(state);
            Ok(Arc::new(mark))
        }
        Err(error) => {
            let mut state = lock(&STATE);
            if state
                .flight
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &flight))
            {
                state.flight = None;
            }
            drop(state);
            Err(error)
        }
    };
    guard.finished = true;
    flight.end(outcome.clone());
    outcome.ok().map(|m| *m)
}

fn trust_anchors_mtime_ns() -> i64 {
    crate::config::env_value("SPAWN_TRUST_ANCHORS_FILE")
        .and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |s| i64::try_from(s.as_nanos()).unwrap_or(i64::MAX))
}

pub(in crate::serve) fn shared_answer(
    path: &str,
    query: &str,
    accepted: Duration,
    pool: Option<&Arc<ipc::RoleConnPool>>,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Arc<answers::Answer> {
    let freshness = Freshness::of(accepted);
    let stamp = || {
        let mark = serve_watermark(pool)?;
        let anchors = match path {
            "/api/features" => trust_anchors_mtime_ns(),
            "/api/grading" => ui_eval::report_mtime_ns(),
            _ => 0,
        };
        Some(answers::stamp(path, &mark, now_ms(), anchors))
    };
    let compute = || {
        with_reader(
            pool,
            || match reader_with_bridge(path, query, freshness, gateway_bridge) {
                Some(read) => answers::answer(path, read(), BAD_REQUEST),
                None => {
                    answers::Answer::new(404, json!({ "error": "not found" }).to_string(), None)
                }
            },
            |a| a.status == 500,
            busy_answer,
        )
    };
    answers::ANSWERS.get_validated(
        &answers::key(path, query),
        accepted,
        answers::valid_for(path),
        stamp,
        compute,
    )
}

fn warm_boards(pools: Option<Arc<ipc::ServePools>>) {
    std::thread::spawn(move || {
        let pool = pools.as_ref().map(|p| &p.reader);
        for (path, query) in [
            ("/api/home", ""),
            ("/api/missions", "summary=1"),
            ("/api/features", ""),
            ("/api/objectives", ""),
        ] {
            let status = shared_answer(path, query, Duration::ZERO, pool, None).status;
            println!("serve: {path} warmed ({status})");
        }
    });
}

fn admit_stream(request: Request, query: &str, shared: &Shared) -> Result<(), String> {
    match access(
        &request,
        query,
        shared,
        device_auth::DeviceLookup::Authoritative,
    ) {
        Ok(principal) => stream::stream(request, query, &principal, shared),
        Err(reason) => refuse(request, reason, shared.cookie_domain.as_deref()),
    }
}

fn finish(
    guarded: GuardedRequest,
    f: impl FnOnce(Request) -> Result<(), String>,
) -> Result<Option<GuardedRequest>, String> {
    guarded.handle(f).map(|()| None)
}

fn respond_get_answer(
    guarded: GuardedRequest,
    shared: &Shared,
    build: impl FnMut() -> answers::Answer,
) -> Result<Option<GuardedRequest>, String> {
    if !is_read_method(guarded.request()) {
        return finish(guarded, |req| respond_not_allowed(req, "GET"));
    }
    let answer = with_shared_reader(shared, build, |a| a.status == 500, busy_answer);
    finish(guarded, |req| respond_answer(req, &answer))
}

fn post_human(
    request: Request,
    access: &AuthPrincipal,
    shared: &Shared,
    what: &str,
    apply: impl FnOnce(
        &[u8],
        Option<String>,
        Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
    ) -> Result<(u16, Value), (u16, String)>,
) -> Result<(), String> {
    respond_post(request, |req| {
        let (body, header_key) = write_body(req, access, shared, what)?;
        apply(&body, header_key, human_pool(shared).as_ref())
    })
}

fn dispatch_pattern_route(
    guarded: GuardedRequest,
    pattern: &str,
    id: &str,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<Option<GuardedRequest>, String> {
    macro_rules! human_post {
        ($what:expr, $apply:expr) => {
            finish(guarded, |r| post_human(r, access, shared, $what, $apply))
        };
    }
    match pattern {
        "/api/sessions/<id>/input" => {
            human_post!("an input", |b, k, p| apply_input_body(b, id, k, false, p))
        }
        "/api/sessions/<id>/key" => human_post!("a key", |b, k, p| apply_key_body(b, id, k, p)),
        "/api/missions/<id>/resume" => {
            human_post!("a resume", |b, k, p| apply_resume_body(b, id, k, false, p))
        }
        "/api/missions/<id>/pause" => {
            human_post!("a pause", |b, k, p| apply_pause_body(
                b,
                id,
                k.as_deref(),
                p
            ))
        }
        "/api/sessions/<id>/restart" => {
            human_post!("a restart", |b, k, p| apply_move_body(
                b, id, "restart", k, p
            ))
        }
        "/api/sessions/<id>/reassign" => {
            human_post!("a reassign", |b, k, p| apply_move_body(
                b, id, "reassign", k, p
            ))
        }
        "/api/master/message" => {
            human_post!("a message", |b, k, p| apply_master_body(b, k, false, p))
        }
        "/api/sessions/<id>/side-chat" => {
            finish(guarded, |r| side_chat::respond(r, id, access, shared))
        }
        "/api/stream" => finish(guarded, |r| admit_stream(r, query, shared)),
        "/api/deliverables/media/<sha256>" => {
            finish(guarded, |r| deliverables::respond_media(r, id, shared))
        }
        "/api/approvals/<session_id>/act" => {
            finish(guarded, |r| approvals::act(r, id, access, shared))
        }
        "/api/attention/triage" => {
            finish(guarded, |r| attention_triage::respond(r, access, shared))
        }
        "/api/automations/act" => finish(guarded, |r| automations::respond(r, access, shared)),
        "/api/tasks/<n>/checkpoints/action" => {
            finish(guarded, |r| checkpoints::respond(r, id, access, shared))
        }
        "/api/tasks/<n>/memory" => human_post!("a scoped memory note", |body, _, _| {
            crate::deliver::write_scoped_memory(body, crate::deliver::MemoryOwner::Task, id)
        }),
        "/api/missions/<id>/memory" => human_post!("a scoped memory note", |body, _, _| {
            crate::deliver::write_scoped_memory(body, crate::deliver::MemoryOwner::Mission, id)
        }),
        "/api/features/scan" => finish(guarded, |r| feature_scan_post(r, query, access, shared)),
        "/api/features/associate" => finish(guarded, |r| {
            feature_associate_post(r, query, access, shared)
        }),
        "/api/nodes/<name>/guardian/ensure" => finish(guarded, |r| {
            node_guardian_ensure_post(r, id, access, shared)
        }),
        "/api/push/settings" => human_post!("a push setting", |b, _k, p| {
            push::set_enabled(b, &access.identity_tag(), p)
        }),
        "/api/push/subscriptions" => human_post!("a push subscription", |b, _k, p| {
            push::subscribe(b, &access.identity_tag(), p)
        }),
        "/api/push/subscriptions/unregister" => {
            human_post!("a push unregister", |b, _k, p| {
                push::unsubscribe(b, &access.identity_tag(), p)
            })
        }
        "/api/grading/ui-eval" => finish(guarded, |r| {
            respond_post(r, |req| {
                authorize_mutation_request(req, access, shared, "a ui-eval report")?;
                if !is_json(header(req, "Content-Type")) {
                    return Err((
                        415,
                        "a ui-eval report requires Content-Type: application/json".into(),
                    ));
                }
                ui_eval::ingest_request(req)
            })
        }),
        _ => Ok(Some(guarded)),
    }
}

fn handle_api_request(
    guarded: GuardedRequest,
    path: &str,
    query: &str,
    shared: &Shared,
) -> Result<Option<GuardedRequest>, String> {
    if path == "/api/auth/logout" {
        return finish(guarded, |r| device_auth::handle_logout(r, query, shared));
    }
    if path == "/api/auth/sso-bounce" {
        return finish(guarded, |r| {
            device_auth::handle_sso_bounce(r, query, shared)
        });
    }
    if attach::is_attach_path(path) {
        return attach::handle_route(guarded, path, query, shared).map(|()| None);
    }
    if path == "/api/graft/monitor"
        && guarded.request().method() == &Method::Post
        && graft_monitor::has_valid_ingest_token(guarded.request())
    {
        return finish(guarded, graft_monitor::respond_ingest);
    }
    if ui_eval::token_ingest(path, guarded.request()) {
        return finish(guarded, ui_eval_ingest);
    }
    let dom = shared.cookie_domain.as_deref();
    let access = match access(
        guarded.request(),
        query,
        shared,
        device_auth::DeviceLookup::Cached,
    ) {
        Ok(principal) => principal,
        Err(reason) => return finish(guarded, |r| refuse(r, reason, dom)),
    };
    if let Some(auth_route) = device_auth::parse_auth_route(path) {
        return finish(guarded, |r| {
            device_auth::respond_auth_route(r, auth_route, query, &access, shared)
        });
    }
    if !access.can_mutate() && !is_read_method(guarded.request()) {
        return finish(guarded, refuse_readonly_mutation);
    }
    if path == "/api/push/config" {
        let owner = access.identity_tag();
        return respond_get_answer(guarded, shared, move || push::config_answer(&owner));
    }
    if path == "/api/features/truth" || path == "/api/episodes" {
        if !matches!(guarded.request().method(), Method::Get | Method::Head) {
            return finish(guarded, |r| {
                r.respond(not_allowed("GET")).map_err(|e| e.to_string())
            });
        }
        let answer = with_shared_reader(
            shared,
            || {
                if path == "/api/features/truth" {
                    feature_map::feature_truth_answer(query)
                } else {
                    episodes_answer(query)
                }
            },
            |a| a.status == 500,
            busy_answer,
        );
        let if_none_match = header(guarded.request(), "If-None-Match").map(str::to_string);
        return finish(guarded, |r| {
            answers::respond(r, &answer, if_none_match.as_deref())
        });
    }
    if path == "/api/hardware" || path == "/api/scorecard/delivery" {
        return respond_get_answer(guarded, shared, || hardware_or_delivery_answer(path, query));
    }
    if path == "/api/graft/monitor" {
        return graft_monitor::answer(guarded, query, shared);
    }
    if is_storage_read_route(path) {
        return finish(guarded, |r| respond_storage_read(r, path, query, shared));
    }
    if raw_sessions::is_raw_sessions_route(path) {
        return finish(guarded, |r| raw_sessions::respond(r, path, query, shared));
    }
    if let Some(agent_route) = parse_agent_route(path) {
        return finish(guarded, |r| {
            respond_agent_route(r, agent_route, query, &access, shared)
        });
    }
    let Some((method, pattern, values)) = route(path) else {
        return finish(guarded, |r| static_file(r, &shared.web, path));
    };
    let id = values.first().copied().unwrap_or_default();
    let Some(guarded) = dispatch_pattern_route(guarded, pattern, id, query, &access, shared)?
    else {
        return Ok(None);
    };
    debug_assert_eq!(method, "GET", "every POST route is answered above");
    if !is_read_method(guarded.request()) {
        return finish(guarded, |r| respond_not_allowed(r, "GET"));
    }
    if path == "/api/features/coverage" && mission_query(query).is_some() {
        return finish(guarded, |r| feature_coverage_mission_get(r, query, shared));
    }
    Ok(Some(guarded))
}

fn handle_captured(guarded: GuardedRequest, shared: &Arc<Shared>) -> Result<(), String> {
    let raw_route = guarded.request().url().to_owned();
    let method = guarded.request().method().as_str().to_owned();
    let started = std::time::Instant::now();
    let _scope = server_error::enter_request_scope(&raw_route);
    let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle_guarded(guarded, shared)
    })) {
        Ok(result) => result,
        Err(payload) => {
            let route = server_error::current_route().unwrap_or(raw_route.clone());
            let redacted =
                server_error::capture_panic(ServerErrorService::SpawnServe, &route, &*payload);
            eprintln!(
                "serve: request handler panicked on {}; answered 500: {redacted}",
                server_error::sanitize_route(&route)
            );
            Ok(())
        }
    };
    let elapsed_ms = started.elapsed().as_millis();
    let clean_path = server_error::sanitize_route(&raw_route);
    if elapsed_ms >= 500
        && clean_path.starts_with("/api/")
        && !clean_path.starts_with("/api/events")
        && !clean_path.starts_with("/api/stream")
        && !clean_path.contains("/attach")
    {
        eprintln!("serve: slow {method} {clean_path} ({elapsed_ms}ms)");
    }
    outcome
}

fn handle_guarded(guarded: GuardedRequest, shared: &Shared) -> Result<(), String> {
    if shared.peers.client(guarded.request()).is_none() {
        return guarded.handle(forbid_past_the_listener);
    }
    let url = guarded.request().url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let rewritten = canonical(path);
    let _successor = rewritten.as_ref().map(|(successor, legacy)| {
        log_alias(legacy);
        Successor::new(successor.clone())
    });
    let path = rewritten.as_ref().map_or(path, |(s, _)| s.as_str());
    server_error::set_current_route(Some(path));
    let guarded = if path.starts_with("/api/") {
        let Some(guarded) = handle_api_request(guarded, path, query, shared)? else {
            return Ok(());
        };
        guarded
    } else {
        if !is_read_method(guarded.request())
            && matches!(
                access(guarded.request(), query, shared, device_auth::DeviceLookup::Cached),
                Ok(ref p) if !p.can_mutate()
            )
        {
            return guarded.handle(refuse_readonly_mutation);
        }
        guarded
    };
    guarded.handle(|request| {
        if let Some(asset) = pwa::asset(path) {
            return pwa::respond(request, asset, &shared.web);
        }
        let accepted = answers::accepted_age(header_list(&request, "Cache-Control").as_deref());
        let freshness = Freshness::of(accepted);
        if reader(path, query, freshness).is_none() {
            return static_file(request, &shared.web, path);
        }
        let answer = if answers::shared(path) {
            shared_answer(
                path,
                query,
                accepted,
                reader_pool(shared),
                shared.gateway_bridge.as_ref(),
            )
        } else {
            Arc::new(with_shared_reader(
                shared,
                || {
                    let read =
                        reader_with_bridge(path, query, freshness, shared.gateway_bridge.as_ref())
                            .expect("checked");
                    answers::answer(path, read(), BAD_REQUEST)
                },
                |a| a.status == 500,
                busy_answer,
            ))
        };
        respond_answer(request, &answer)
    })
}

#[cfg(test)]
fn handle(request: Request, shared: &Shared) -> Result<(), String> {
    handle_guarded(GuardedRequest::test_wrap(request), shared)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AgentQueueItemPostAction {
    Reorder,
    Promote,
    Requeue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AgentQueueRoute {
    Collection {
        address: TerminalAddress,
    },
    Drain {
        address: TerminalAddress,
    },
    Item {
        address: TerminalAddress,
        id: i64,
    },
    ItemPost {
        address: TerminalAddress,
        id: i64,
        action: AgentQueueItemPostAction,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AgentRoute {
    List,
    Snapshot { address: TerminalAddress },
    Events { address: TerminalAddress },
    EventsSync { address: TerminalAddress },
    Action { address: TerminalAddress },
    Queue(AgentQueueRoute),
    InvalidAddress,
    InvalidQueueId,
}

fn decode_agent_address(raw: &str) -> Option<TerminalAddress> {
    TerminalAddress::parse(&percent_decode_strict(raw)?).ok()
}

fn parse_queue_item_id(raw: &str) -> Option<i64> {
    (!raw.is_empty() && !raw.contains('/')).then(|| raw.parse::<i64>().ok().filter(|id| *id > 0))?
}

fn parse_agent_queue_subroute(rest: &str) -> Option<AgentRoute> {
    let (raw_addr, tail) = rest.rsplit_once("/queue/")?;
    if raw_addr.is_empty() || tail.is_empty() {
        return None;
    }
    let (raw_id, action) = if let Some(id) = tail.strip_suffix("/reorder") {
        (id, Some(AgentQueueItemPostAction::Reorder))
    } else if let Some(id) = tail.strip_suffix("/promote") {
        (id, Some(AgentQueueItemPostAction::Promote))
    } else if let Some(id) = tail.strip_suffix("/requeue") {
        (id, Some(AgentQueueItemPostAction::Requeue))
    } else {
        (tail, None)
    };
    if raw_id.contains('/') {
        return None;
    }
    let Some(address) = decode_agent_address(raw_addr) else {
        return Some(AgentRoute::InvalidAddress);
    };
    let Some(id) = parse_queue_item_id(raw_id) else {
        return Some(AgentRoute::InvalidQueueId);
    };
    Some(AgentRoute::Queue(match action {
        Some(action) => AgentQueueRoute::ItemPost {
            address,
            id,
            action,
        },
        None => AgentQueueRoute::Item { address, id },
    }))
}

pub(super) fn parse_agent_route(path: &str) -> Option<AgentRoute> {
    type MakeAgentRoute = fn(TerminalAddress) -> AgentRoute;
    if path == "/api/agents" {
        return Some(AgentRoute::List);
    }
    let rest = path.strip_prefix("/api/agents/")?;
    let suffixes: &[(&str, MakeAgentRoute)] = &[
        ("/snapshot", |address| AgentRoute::Snapshot { address }),
        ("/events/sync", |address| AgentRoute::EventsSync { address }),
        ("/events", |address| AgentRoute::Events { address }),
        ("/action", |address| AgentRoute::Action { address }),
        ("/queue/drain", |address| {
            AgentRoute::Queue(AgentQueueRoute::Drain { address })
        }),
        ("/queue", |address| {
            AgentRoute::Queue(AgentQueueRoute::Collection { address })
        }),
    ];
    for (suffix, make) in suffixes {
        if let Some(raw_addr) = rest.strip_suffix(suffix) {
            return Some(decode_agent_address(raw_addr).map_or(AgentRoute::InvalidAddress, make));
        }
    }
    parse_agent_queue_subroute(rest)
}

pub(in crate::serve) fn agent_visibility(access: &AuthPrincipal) -> DiscoveryScope {
    if access.can_mutate() {
        DiscoveryScope::All
    } else {
        DiscoveryScope::SpawnManagedOnly
    }
}

pub(super) fn parse_agents_all_query(query: &str) -> Result<bool, String> {
    match query_param(query, "all") {
        None => Ok(false),
        Some(raw) => match percent_decoded(raw).as_deref() {
            Some("true" | "1") => Ok(true),
            Some("false" | "0") => Ok(false),
            _ => Err(format!("{BAD_REQUEST}all must be true, false, 1, or 0")),
        },
    }
}

fn parse_agent_events_limit_query(query: &str) -> Result<usize, String> {
    let Some(raw) = query_param(query, "limit") else {
        return Ok(spawn_core::agent_events::DEFAULT_FUSED_EVENT_LIMIT);
    };
    let decoded = percent_decoded(raw)
        .ok_or_else(|| format!("{BAD_REQUEST}invalid limit query parameter"))?;
    let parsed = decoded.trim().parse::<usize>().map_err(|_| {
        format!("{BAD_REQUEST}limit must be an integer between 1 and {MAX_AGENT_EVENTS_LIMIT}")
    })?;
    if !(1..=MAX_AGENT_EVENTS_LIMIT).contains(&parsed) {
        return Err(format!(
            "{BAD_REQUEST}limit must be between 1 and {MAX_AGENT_EVENTS_LIMIT}"
        ));
    }
    Ok(parsed)
}

fn check_agent_wait_ms(ms: u64, field: &str) -> Result<(), (u16, String)> {
    if ms == 0 || ms > MAX_AGENT_WAIT_MS {
        Err((
            400,
            format!("{BAD_REQUEST}{field} must be between 1 and {MAX_AGENT_WAIT_MS}"),
        ))
    } else {
        Ok(())
    }
}

fn validate_agent_action(action: &TuiAction) -> Result<(), (u16, String)> {
    match action {
        TuiAction::SendText {
            text,
            wait_timeout_ms,
            ..
        } => {
            if text.is_empty() {
                return Err((
                    400,
                    format!("{BAD_REQUEST}send_text text must not be empty"),
                ));
            }
            if text.len() > MAX_INPUT_TEXT {
                return Err((
                    400,
                    format!("{BAD_REQUEST}send_text text exceeds {MAX_INPUT_TEXT} bytes"),
                ));
            }
            if let Some(ms) = wait_timeout_ms {
                check_agent_wait_ms(*ms, "wait_timeout_ms")?;
            }
            Ok(())
        }
        TuiAction::SendKeys { .. } => Ok(()),
        TuiAction::Interrupt { timeout_ms } => {
            if let Some(ms) = timeout_ms {
                check_agent_wait_ms(*ms, "timeout_ms")?;
            }
            Ok(())
        }
        TuiAction::WaitSettled { timeout_ms, .. } => check_agent_wait_ms(*timeout_ms, "timeout_ms"),
        TuiAction::RespondRequest {
            request_id,
            decision,
            feedback,
            answers,
        } => {
            if request_id.trim().is_empty() || request_id.len() > 256 {
                return Err((400, format!("{BAD_REQUEST}invalid request_id")));
            }
            if decision.is_none() && answers.is_empty() {
                return Err((
                    400,
                    format!("{BAD_REQUEST}respond_request requires decision or answers"),
                ));
            }
            if feedback.as_deref().is_some_and(|f| f.len() > 8192) || answers.len() > 32 {
                return Err((
                    400,
                    format!("{BAD_REQUEST}respond_request payload too large"),
                ));
            }
            Ok(())
        }
    }
}

pub(crate) fn agent_list_payload(terminals: &[spawn_core::tui::DiscoveredTerminal]) -> Value {
    let mut payload = json!({"agents": terminals, "count": terminals.len()});
    if !terminals.is_empty()
        && let Ok(Some(store)) = open_optional_store()
        && let Ok(mut board) = store.fleet_board()
    {
        if let Ok(context) = label_context(Freshness::Shared) {
            labels::label_fleet(&mut board, &context);
        }
        agent_status::with_status(&mut board);
        if let Ok(remote_agents) = store.home_remote_agents()
            && let Some(rows) = board.as_array_mut()
        {
            home::merge_remote_agents(rows, &remote_agents);
        }
        agent_status::attach_runtime(&mut payload["agents"], &board);
    }
    payload
}

pub(super) fn node_guardian_ensure(
    raw_name: &str,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<(u16, Value), (u16, String)> {
    let name = percent_decode_strict(raw_name)
        .filter(|n| spawn_node_proto::terminal_bridge::is_safe_node_name(n))
        .ok_or_else(|| (400, format!("{BAD_REQUEST}invalid node name: {raw_name}")))?;
    let Some(bridge) = gateway_bridge else {
        return Err((
            503,
            format!("node {name} is offline: gateway terminal bridge is not configured"),
        ));
    };
    let out = bridge.ensure_guardian(&name)?;
    Ok((
        200,
        json!({
            "node": name,
            "address": format!("{name}/{}", out.local),
            "status": out.status,
            "agent_id": format!("agent_guardian_{name}"),
            "session_id": format!("session_guardian_{name}"),
            "engine": out.engine,
            "model": out.model,
            "fallback": out.fallback,
            "fallback_reason": out.fallback_reason,
        }),
    ))
}

fn node_guardian_ensure_post(
    request: Request,
    raw_name: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    respond_post(request, |req| {
        let _ = optional_json_mutation_body(req, access, shared, "a node guardian summon")?;
        node_guardian_ensure(raw_name, shared.gateway_bridge.as_ref())
    })
}

fn local_herdr_client(
    agent_socket: Option<&Path>,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
    address: &str,
) -> Result<HerdrGlobalClient, (u16, String)> {
    SocketScope::resolve(agent_socket, discovery_env)
        .and_then(|scope| HerdrGlobalClient::client_for_address(&scope, address))
        .map_err(agent_error_tuple)
}

fn serialize_agent_answer(
    route: &str,
    label: &str,
    val: &impl serde::Serialize,
) -> Result<answers::Answer, (u16, String)> {
    let value = serde_json::to_value(val).map_err(|e| (500, format!("serialize {label}: {e}")))?;
    Ok(answers::answer(route, Ok(value), BAD_REQUEST))
}

pub(in crate::serve) fn agent_list_answer_with_bridge(
    query: &str,
    access: &AuthPrincipal,
    agent_socket: Option<&Path>,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<answers::Answer, (u16, String)> {
    let include_exited = parse_agents_all_query(query).map_err(|e| (400, e))?;
    let visibility = agent_visibility(access);
    let local_res = SocketScope::resolve(agent_socket, discovery_env)
        .and_then(|scope| HerdrGlobalClient::discover_in_scope(&scope, include_exited, visibility))
        .map_err(agent_error_tuple);
    let terminals = match gateway_bridge {
        None => local_res?,
        Some(bridge) => match (local_res, bridge.list_terminals(include_exited, visibility)) {
            (Ok(mut local), Ok(remote)) => {
                if !remote.is_empty() {
                    let mut seen: std::collections::HashSet<String> =
                        local.iter().map(|t| t.address.clone()).collect();
                    for t in remote {
                        if seen.insert(t.address.clone()) {
                            local.push(t);
                        }
                    }
                }
                local
            }
            (Ok(local), Err(e)) => {
                eprintln!("serve: remote agent list failed ({}): {}", e.0, e.1);
                local
            }
            (Err(_), Ok(remote)) => remote,
            (Err(local_err), Err(_)) => return Err(local_err),
        },
    };
    Ok(answers::answer(
        "/api/agents",
        Ok(agent_list_payload(&terminals)),
        BAD_REQUEST,
    ))
}

fn remote_bridge_for_err<'a>(
    local_err: &(u16, String),
    gateway_bridge: Option<&'a attach::GatewayBridgeClient>,
    address: &'a TerminalAddress,
) -> Option<(&'a attach::GatewayBridgeClient, &'a str, &'a str)> {
    matches!(local_err.0, 404 | 503).then_some(())?;
    let bridge = gateway_bridge?;
    let (node, local) = attach::GatewayBridgeClient::split_remote_address(address.as_str())?;
    Some((bridge, node, local))
}

fn agent_local_or_bridge<T: serde::Serialize>(
    route: &'static str,
    label: &'static str,
    target: agent_queue::QueueHerdrTarget<'_>,
    local_op: impl FnOnce(HerdrGlobalClient) -> Result<T, GlobalHerdrError>,
    remote_op: impl FnOnce(&attach::GatewayBridgeClient, &str, &str) -> Result<T, (u16, String)>,
) -> Result<answers::Answer, (u16, String)> {
    let val = match local_herdr_client(
        target.agent_socket,
        target.discovery_env,
        target.address.as_str(),
    )
    .and_then(|c| local_op(c).map_err(agent_error_tuple))
    {
        Ok(v) => v,
        Err(local_err) => {
            match remote_bridge_for_err(&local_err, target.gateway_bridge, target.address) {
                Some((bridge, node, local)) => remote_op(bridge, node, local)?,
                None => return Err(local_err),
            }
        }
    };
    serialize_agent_answer(route, label, &val)
}

pub(in crate::serve) fn agent_snapshot_answer_with_bridge(
    address: &TerminalAddress,
    access: &AuthPrincipal,
    agent_socket: Option<&Path>,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<answers::Answer, (u16, String)> {
    let visibility = agent_visibility(access);
    let target = agent_queue::QueueHerdrTarget {
        address,
        agent_socket,
        discovery_env,
        gateway_bridge,
    };
    agent_local_or_bridge(
        "/api/agents/*/snapshot",
        "agent snapshot",
        target,
        |c| c.snapshot_scoped(address.as_str(), visibility),
        |bridge, node, local| bridge.snapshot(node, local, visibility),
    )
}

fn parse_agent_after_key_query(query: &str) -> Result<Option<String>, String> {
    let Some(raw) = query_param(query, "after_key") else {
        return Ok(None);
    };
    let decoded = percent_decoded(raw)
        .ok_or_else(|| format!("{BAD_REQUEST}invalid after_key query parameter"))?;
    if decoded.is_empty() || decoded.len() > 256 || decoded.chars().any(char::is_control) {
        return Err(format!(
            "{BAD_REQUEST}after_key must be non-empty, <= 256 bytes, and contain no control characters"
        ));
    }
    Ok(Some(decoded))
}

pub(in crate::serve) fn agent_events_answer_with_bridge(
    address: &TerminalAddress,
    query: &str,
    access: &AuthPrincipal,
    agent_socket: Option<&Path>,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<answers::Answer, (u16, String)> {
    let limit = parse_agent_events_limit_query(query).map_err(|e| (400, e))?;
    let after_key = parse_agent_after_key_query(query).map_err(|e| (400, e))?;
    let visibility = agent_visibility(access);
    let target = agent_queue::QueueHerdrTarget {
        address,
        agent_socket,
        discovery_env,
        gateway_bridge,
    };
    agent_local_or_bridge(
        "/api/agents/*/events",
        "agent events",
        target,
        |c| c.events_scoped_since(address.as_str(), visibility, limit, after_key.as_deref()),
        |bridge, node, local| {
            let exec_id = bridge.remote_job_execution_id(address.as_str(), local, visibility);
            let persisted = open_store()
                .ok()
                .and_then(|store| {
                    let cap = i64::try_from(limit).unwrap_or(1000).clamp(200, 1000);
                    let rows = store
                        .recent_agent_observed(exec_id.as_deref(), Some(address.as_str()), cap)
                        .ok();
                    give_back_reader();
                    rows
                })
                .unwrap_or_default();
            bridge
                .events_with_observed(
                    node,
                    local,
                    visibility,
                    limit,
                    after_key.as_deref(),
                    &persisted,
                )
                .map(|(_, report)| report)
        },
    )
}

pub(in crate::serve) fn agent_action_checked_bytes_with_bridge(
    raw_body: &[u8],
    address: &TerminalAddress,
    agent_socket: Option<&Path>,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<(u16, Value), (u16, String)> {
    let action: TuiAction = serde_json::from_slice(raw_body).map_err(|e| {
        (
            400,
            format!("{BAD_REQUEST}the body is not a valid TuiAction: {e}"),
        )
    })?;
    validate_agent_action(&action)?;
    let scope = SocketScope::resolve(agent_socket, discovery_env).map_err(agent_error_tuple)?;
    let remote_target = gateway_bridge.and_then(|bridge| {
        attach::GatewayBridgeClient::split_remote_address(address.as_str())
            .map(|(node, local)| (bridge, node, local))
    });
    let outcome = if let Some((bridge, node, local)) = remote_target {
        let local_client = match &scope {
            SocketScope::Discovered(_) => {
                match HerdrGlobalClient::client_for_address(&scope, address.as_str()) {
                    Ok(c) => Some(c),
                    Err(e)
                        if matches!(
                            e.kind,
                            spawn_host::herdr_global::GlobalErrorKind::NotFound
                                | spawn_host::herdr_global::GlobalErrorKind::Unavailable
                        ) =>
                    {
                        None
                    }
                    Err(e) => return Err(agent_error_tuple(e)),
                }
            }
            SocketScope::Explicit(sock) => {
                let c = HerdrGlobalClient::at_socket(sock);
                c.probe_address(address.as_str())
                    .map_err(agent_error_tuple)?
                    .then_some(c)
            }
        };
        match local_client {
            Some(c) => c
                .execute(address.as_str(), &action)
                .map_err(agent_error_tuple)?,
            None => bridge.execute(node, local, &action)?,
        }
    } else {
        HerdrGlobalClient::client_for_address(&scope, address.as_str())
            .and_then(|c| c.execute(address.as_str(), &action))
            .map_err(agent_error_tuple)?
    };
    let body = serde_json::to_value(&outcome)
        .map_err(|e| (500, format!("serialize TuiActionOutcome: {e}")))?;
    Ok((200, body))
}

fn respond_agent_answer(
    request: Request,
    res: Result<answers::Answer, (u16, String)>,
) -> Result<(), String> {
    match res {
        Ok(answer) => respond_answer(request, &answer),
        Err((status, message)) => respond_error(request, status, &message),
    }
}

fn agent_reader_pool(shared: &Shared) -> Result<&Arc<ipc::RoleConnPool>, (u16, String)> {
    match &shared.pools {
        Ok(Some(pools)) => Ok(&pools.reader),
        Ok(None) => Err((
            503,
            "agent queue storage requires a configured PostgreSQL database".to_string(),
        )),
        Err(e) => Err((500, e.clone())),
    }
}

fn agent_queue_pools(shared: &Shared) -> Result<agent_queue::QueuePools<'_>, (u16, String)> {
    let reader = agent_reader_pool(shared)?;
    let human = match &shared.pools {
        Ok(Some(pools)) => pools.human.as_ref().ok_or_else(|| {
            (
                503,
                "agent queue storage requires human write role pool".to_string(),
            )
        })?,
        _ => unreachable!("checked by agent_reader_pool"),
    };
    Ok(agent_queue::QueuePools { reader, human })
}

fn queue_target<'a>(
    address: &'a TerminalAddress,
    shared: &'a Shared,
) -> agent_queue::QueueHerdrTarget<'a> {
    agent_queue::QueueHerdrTarget {
        address,
        agent_socket: shared.agent_socket.as_deref(),
        discovery_env: &shared.herdr_discovery,
        gateway_bridge: shared.gateway_bridge.as_ref(),
    }
}

fn respond_agent_get(
    request: Request,
    build: impl FnOnce() -> Result<answers::Answer, (u16, String)>,
) -> Result<(), String> {
    if !is_read_method(&request) {
        return respond_not_allowed(request, "GET");
    }
    respond_agent_answer(request, build())
}

fn respond_agent_route(
    request: Request,
    route: AgentRoute,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    let sock = shared.agent_socket.as_deref();
    let bridge = shared.gateway_bridge.as_ref();
    match route {
        AgentRoute::InvalidAddress => respond_error(
            request,
            400,
            &format!("{BAD_REQUEST}invalid agent terminal address"),
        ),
        AgentRoute::InvalidQueueId => {
            respond_error(request, 400, &format!("{BAD_REQUEST}invalid queue item id"))
        }
        AgentRoute::List => respond_agent_get(request, || {
            agent_list_answer_with_bridge(query, access, sock, &shared.herdr_discovery, bridge)
        }),
        AgentRoute::Snapshot { address } => respond_agent_get(request, || {
            agent_snapshot_answer_with_bridge(
                &address,
                access,
                sock,
                &shared.herdr_discovery,
                bridge,
            )
        }),
        AgentRoute::Events { address } => respond_agent_get(request, || {
            agent_events_answer_with_bridge(
                &address,
                query,
                access,
                sock,
                &shared.herdr_discovery,
                bridge,
            )
        }),
        AgentRoute::EventsSync { address } => respond_post(request, |req| {
            let raw = optional_json_mutation_body(req, access, shared, "an agent events sync")?;
            let pools = agent_queue_pools(shared)?;
            agent_queue::sync_events_bytes(pools.human, queue_target(&address, shared), &raw)
        }),
        AgentRoute::Action { address } => respond_post(request, |req| {
            let (raw, _) = write_body(req, access, shared, "an agent action")?;
            agent_action_checked_bytes_with_bridge(
                &raw,
                &address,
                sock,
                &shared.herdr_discovery,
                bridge,
            )
        }),
        AgentRoute::Queue(queue_route) => {
            respond_agent_queue_route(request, queue_route, query, access, shared)
        }
    }
}

fn respond_agent_queue_route(
    mut request: Request,
    route: AgentQueueRoute,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    let vis = agent_visibility(access);
    match route {
        AgentQueueRoute::Collection { address } => {
            let target = queue_target(&address, shared);
            match request.method() {
                Method::Get | Method::Head => respond_agent_answer(
                    request,
                    agent_reader_pool(shared)
                        .and_then(|pool| agent_queue::list_queue_answer(pool, target, query, vis)),
                ),
                Method::Post => {
                    let expected =
                        header(&request, "X-Spawn-Expected-Target-Session").map(str::to_string);
                    let res = write_body(&mut request, access, shared, "a queue dispatch")
                        .and_then(|(raw, key)| {
                            agent_queue::post_queue_bytes(
                                agent_queue_pools(shared)?,
                                target,
                                &raw,
                                key,
                                expected.as_deref(),
                            )
                        });
                    respond_result_json(request, res)
                }
                _ => respond_not_allowed(request, "GET, HEAD, POST"),
            }
        }
        AgentQueueRoute::Drain { address } => respond_post(request, |req| {
            let raw = optional_json_mutation_body(req, access, shared, "a queue drain")?;
            agent_queue::drain_queue_bytes(
                agent_queue_pools(shared)?,
                queue_target(&address, shared),
                &raw,
            )
        }),
        AgentQueueRoute::Item { address, id } => {
            let target = queue_target(&address, shared);
            match request.method() {
                Method::Get | Method::Head => respond_agent_answer(
                    request,
                    agent_reader_pool(shared)
                        .and_then(|pool| agent_queue::get_queue_item_answer(pool, target, id, vis)),
                ),
                Method::Patch => {
                    let res = write_body(&mut request, access, shared, "an agent queue edit")
                        .and_then(|(raw, _)| {
                            agent_queue::edit_queue_item_bytes(
                                agent_queue_pools(shared)?.human,
                                target,
                                id,
                                &raw,
                            )
                        });
                    respond_result_json(request, res)
                }
                Method::Delete => {
                    let res = authorize_mutation_request(
                        &request,
                        access,
                        shared,
                        "an agent queue cancel",
                    )
                    .and_then(|()| {
                        agent_queue::cancel_queue_item_bytes(
                            agent_queue_pools(shared)?.human,
                            target,
                            id,
                        )
                    });
                    respond_result_json(request, res)
                }
                _ => respond_not_allowed(request, "GET, HEAD, PATCH, DELETE"),
            }
        }
        AgentQueueRoute::ItemPost {
            address,
            id,
            action,
        } => respond_post(request, |req| {
            let target = queue_target(&address, shared);
            let human = || Ok(agent_queue_pools(shared)?.human);
            match action {
                AgentQueueItemPostAction::Reorder => {
                    let (raw, _) = write_body(req, access, shared, "an agent queue reorder")?;
                    agent_queue::reorder_queue_item_bytes(human()?, target, id, &raw)
                }
                AgentQueueItemPostAction::Promote => {
                    let raw =
                        optional_json_mutation_body(req, access, shared, "an agent queue promote")?;
                    agent_queue::promote_queue_item_bytes(human()?, target, id, &raw)
                }
                AgentQueueItemPostAction::Requeue => {
                    authorize_mutation_request(req, access, shared, "an agent queue requeue")?;
                    agent_queue::requeue_queue_item_bytes(human()?, target, id)
                }
            }
        }),
    }
}

type Read<'a> = Box<dyn FnOnce() -> Result<Value, String> + 'a>;

pub(in crate::serve) fn reader<'a>(
    path: &'a str,
    query: &'a str,
    freshness: Freshness,
) -> Option<Read<'a>> {
    reader_with_bridge(path, query, freshness, None)
}

fn reader_with_bridge<'a>(
    path: &'a str,
    query: &'a str,
    freshness: Freshness,
    gateway_bridge: Option<&'a attach::GatewayBridgeClient>,
) -> Option<Read<'a>> {
    let (method, pattern, values) = route(path)?;
    if method != "GET" {
        return None;
    }
    let id = values.first().copied().unwrap_or_default();
    Some(match pattern {
        "/api/overview" => Box::new(overview),
        "/api/objectives" => Box::new(rsi_overview),
        "/api/objectives/pane" => Box::new(move || rsi_pane_with_bridge(query, gateway_bridge)),
        "/api/objectives/<m>/<n>" => {
            let rest = path.strip_prefix("/api/objectives/").unwrap_or_default();
            Box::new(move || rsi_objective(rest))
        }
        "/api/home" => Box::new(move || home::home(freshness)),
        "/api/fleet" => Box::new(move || fleet_with_bridge(freshness, gateway_bridge)),
        "/api/attention" => Box::new(move || attention::attention(freshness)),
        "/api/automations" => Box::new(move || automations::list(query)),
        "/api/deliverables" => Box::new(move || deliverables::list(query)),
        "/api/missions" => Box::new(move || missions(query)),
        "/api/events" => Box::new(move || events(query)),
        "/api/scorecard" => Box::new(move || scorecard(query)),
        "/api/scorecard/fleet" => Box::new(move || scorecard_fleet(query)),
        "/api/interventions" => Box::new(move || interventions(query)),
        "/api/alerts" => Box::new(move || alerts(query)),
        "/api/cost" => Box::new(move || cost(query)),
        "/api/core-lines" => Box::new(core_lines::core_lines),
        "/api/subscriptions" => Box::new(|| Ok(subscriptions::read())),
        "/api/verifications" => Box::new(verifications),
        "/api/nodes" => Box::new(nodes),
        "/api/grading" => Box::new(grading),
        "/api/capabilities" => Box::new(|| Ok(capabilities::capabilities())),
        "/api/approvals" => Box::new(approvals::approvals),
        "/api/context/digest" => Box::new(digest::digest),
        "/api/prov/who" => Box::new(move || prov::who(query)),
        "/api/prov/change/<id>" => Box::new(move || prov::change(id)),
        "/api/prov/blast" => Box::new(move || prov::blast(query)),
        "/api/features" => Box::new(move || feature_map::feature_map(query)),
        "/api/features/coverage" => Box::new(feature_coverage_get),
        "/api/features/coverage/projects" => Box::new(feature_coverage_projects),
        "/api/sessions/<id>" => Box::new(move || session(id, query)),
        "/api/sessions/<id>/commands" => Box::new(move || session_list(id, "commands", query)),
        "/api/sessions/<id>/judgements" => Box::new(move || session_list(id, "judgements", query)),
        "/api/sessions/<id>/pane" => {
            Box::new(move || attach::pane_with_bridge(id, None, gateway_bridge))
        }
        "/api/tasks/<n>" => Box::new(move || mission_task(id)),
        "/api/tasks/<n>/gate" => Box::new(move || rsi_task(id)),
        "/api/tasks/<n>/checkpoints" => Box::new(move || checkpoints::task_checkpoints(id)),
        _ => return None,
    })
}

fn refuse(request: Request, reason: AccessDenied, dom: Option<&str>) -> Result<(), String> {
    refuse_routed(request, reason, None, dom)
}

fn refuse_routed(
    request: Request,
    reason: AccessDenied,
    client: Option<&transport::Client>,
    dom: Option<&str>,
) -> Result<(), String> {
    let (status, phrase, message, extra): (u16, &str, &str, Vec<(String, String)>) = match reason {
        AccessDenied::Unauthorized => (
            401,
            "Unauthorized",
            "unauthorized",
            vec![("WWW-Authenticate".into(), "Bearer".into())],
        ),
        AccessDenied::UnauthorizedInvalidCookie => {
            let mut extra = vec![("WWW-Authenticate".to_string(), "Bearer".to_string())];
            extra.extend(
                device_auth::clear_device_cookie_headers(&request, dom)
                    .into_iter()
                    .map(|h| (h.field.to_string(), h.value.as_str().to_string())),
            );
            (401, "Unauthorized", "unauthorized", extra)
        }
        AccessDenied::ForbiddenHostOrOrigin => (
            403,
            "Forbidden",
            "forbidden: the Host or Origin does not name this server",
            Vec::new(),
        ),
    };
    if let Some(client) = client
        && request_has_lazy_body(&request)
    {
        let body = serde_json::to_vec(&json!({ "error": message }))
            .map_err(|e| format!("encode access refusal JSON: {e}"))?;
        let extra_ref: Vec<(&str, &str)> = extra
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        return respond_terminal_raw(
            request,
            &client.abort,
            &TerminalReply {
                status,
                reason: phrase,
                body: &body,
                content_type: "application/json; charset=utf-8",
                extra_headers: &extra_ref,
            },
            attach::TICKET_BODY_REFUSE_DEADLINE,
        );
    }
    let mut response = json_response(status, &json!({ "error": message }));
    for (name, value) in &extra {
        if let Ok(h) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response = response.with_header(h);
        }
    }
    request.respond(response).map_err(err)
}

fn refuse_readonly_mutation(request: Request) -> Result<(), String> {
    respond_error(request, 403, auth_token::READONLY_MUTATION_ERROR)
}

fn not_allowed(allow: &'static str) -> Response<std::io::Cursor<Vec<u8>>> {
    let header = static_header("Allow", allow);
    json_response(
        405,
        &json!({ "error": format!("method not allowed: this path takes {allow} only") }),
    )
    .with_header(header)
}

fn authorize_origin_and_role(
    request: &Request,
    access: &AuthPrincipal,
    what: &str,
) -> Result<(), (u16, String)> {
    match access {
        AuthPrincipal::AdminToken
        | AuthPrincipal::DeviceOperator {
            via_cookie: false, ..
        } => Ok(()),
        AuthPrincipal::DeviceOperator {
            via_cookie: true, ..
        } => device_auth::cookie_request_is_same_origin(request)
            .then_some(())
            .ok_or_else(|| {
                (
                    403,
                    format!("forbidden: {what} using a device cookie needs this page's own Origin"),
                )
            }),
        AuthPrincipal::ReadOnlyViewer { .. } | AuthPrincipal::DeviceViewer { .. } => {
            Err((403, auth_token::READONLY_MUTATION_ERROR.to_string()))
        }
        AuthPrincipal::LocalOwner => {
            same_origin(header(request, "Host"), header(request, "Origin"))
                .then_some(())
                .ok_or_else(|| {
                    (
                        403,
                        format!("forbidden: {what} without the token needs this page's own Origin"),
                    )
                })
        }
    }
}

fn authorize_mutation_request(
    request: &Request,
    access: &AuthPrincipal,
    shared: &Shared,
    what: &str,
) -> Result<(), (u16, String)> {
    authorize_origin_and_role(request, access, what)?;
    if matches!(access, AuthPrincipal::LocalOwner)
        && shared.token.is_none()
        && !owners_client(shared.peer(request), shared.port)
    {
        return Err((
            403,
            "forbidden: with no SPAWN_SERVE_TOKEN set, only the owner's own client on this machine types"
                .to_string(),
        ));
    }
    if let Some(expected) = header(request, "X-Spawn-Expected-Principal")
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let actual = access.identity_tag();
        if expected != actual {
            return Err((
                403,
                format!(
                    "auth_changed: authorization changed from {expected} to {actual}; refused to prevent misdelivery"
                ),
            ));
        }
    }
    Ok(())
}

pub(super) fn read_optional_json_bytes(
    request: &mut Request,
    what: &str,
    bad_ct_msg: &str,
) -> Result<Vec<u8>, (u16, String)> {
    let content_type = header(request, "Content-Type").map(str::to_string);
    if content_type.is_some() && !is_json(content_type.as_deref()) {
        return Err((415, bad_ct_msg.to_string()));
    }
    let body = read_body(request)?;
    if !body.iter().all(u8::is_ascii_whitespace) && !is_json(content_type.as_deref()) {
        return Err((
            415,
            format!("{what} expects Content-Type: application/json when sending a body"),
        ));
    }
    Ok(body)
}

fn optional_json_mutation_body(
    request: &mut Request,
    access: &AuthPrincipal,
    shared: &Shared,
    what: &str,
) -> Result<Vec<u8>, (u16, String)> {
    authorize_mutation_request(request, access, shared, what)?;
    read_optional_json_bytes(
        request,
        what,
        &format!("{what} expects a JSON body (Content-Type: application/json)"),
    )
}

fn write_body(
    request: &mut Request,
    access: &AuthPrincipal,
    shared: &Shared,
    what: &str,
) -> Result<(Vec<u8>, Option<String>), (u16, String)> {
    authorize_mutation_request(request, access, shared, what)?;
    if !is_json(header(request, "Content-Type")) {
        return Err((
            415,
            format!("{what} is a JSON body (Content-Type: application/json)"),
        ));
    }
    let header_key = header(request, "Idempotency-Key").map(str::to_string);
    Ok((read_body(request)?, header_key))
}

pub(super) fn idempotency(
    body: Option<String>,
    header: Option<String>,
    what: &str,
) -> Result<IdempotencyKey, (u16, String)> {
    match (body, header) {
        (Some(b), Some(h)) if b != h => Err((
            400,
            format!("{BAD_REQUEST}the key and the Idempotency-Key header differ"),
        )),
        (Some(k), _) | (None, Some(k)) => {
            IdempotencyKey::new(k).map_err(|e| (400, format!("{BAD_REQUEST}the key: {e}")))
        }
        (None, None) => Err((
            400,
            format!(
                "{BAD_REQUEST}{what} needs an idempotency key (\"key\", or an Idempotency-Key header), so that a retried POST makes one command"
            ),
        )),
    }
}

fn with_human_writer<T>(
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
    op: impl FnOnce(&spawn_postgres::PostgresStore) -> Result<T, spawn_core::port::StoreError>,
) -> Result<T, (u16, String)> {
    ipc::with_write(human.map_err(Clone::clone)?, op)
}

pub(super) fn run_write_probe(
    has_extra_fields: bool,
    reject_msg: &str,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
    body: Value,
) -> Result<(u16, Value), (u16, String)> {
    if has_extra_fields {
        return Err((400, format!("{BAD_REQUEST}{reject_msg}")));
    }
    let _ = human
        .map_err(Clone::clone)?
        .checkout_verified()
        .map_err(ipc::PoolError::status_and_message)?;
    Ok((200, body))
}

fn no_agent_err(session: &SessionId, verb: &str) -> (u16, String) {
    (
        404,
        format!(
            "no agent has used {}: there is nothing to {verb}",
            session.as_str()
        ),
    )
}

fn trimmed_reason(raw: Option<String>) -> Option<String> {
    raw.map(|r| r.trim().to_string()).filter(|r| !r.is_empty())
}

fn parse_json_body<T: serde::de::DeserializeOwned>(
    raw: &[u8],
    what: &str,
) -> Result<T, (u16, String)> {
    serde_json::from_slice(raw)
        .map_err(|e| (400, format!("{BAD_REQUEST}the body is not {what}: {e}")))
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct InputBody {
    text: Option<String>,
    key: Option<String>,
    probe: bool,
}

pub(super) fn apply_input_body(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    allow_header_key_on_probe: bool,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: InputBody = parse_json_body(raw_body, "an input")?;
    let session = session_id(id).map_err(|e| (400, e))?;
    if body.probe {
        return run_write_probe(
            body.text.is_some()
                || body.key.is_some()
                || (!allow_header_key_on_probe && header_key.is_some()),
            "a probe carries no text and no key",
            human,
            json!({ "writable": true, "session_id": session.as_str(), "max_text_bytes": MAX_INPUT_TEXT }),
        );
    }
    let key = idempotency(body.key, header_key, "an input")?;
    let text = typed_text(body.text).map_err(|e| (400, format!("{BAD_REQUEST}{e}")))?;
    match with_human_writer(human, |s| s.submit_human_input(&session, &key, &text))? {
        spawn_postgres::HumanInput::Submitted(cmd) => Ok((
            202,
            json!({ "command_id": cmd.0, "session_id": session.as_str(), "principal": "human" }),
        )),
        spawn_postgres::HumanInput::NoAgent => Err(no_agent_err(&session, "type into")),
        spawn_postgres::HumanInput::NotRunning(why) | spawn_postgres::HumanInput::KeyUsed(why) => {
            Err((409, why))
        }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct KeyBody {
    name: Option<String>,
    key: Option<String>,
}

pub(super) fn apply_key_body(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: KeyBody = parse_json_body(raw_body, "a key")?;
    let session = session_id(id).map_err(|e| (400, e))?;
    let key = idempotency(body.key, header_key, "a key")?;
    let name = body
        .name
        .ok_or_else(|| (400, format!("{BAD_REQUEST}a key needs a name")))?;
    let name = NamedKey::from_name(&name).map_err(|e| (400, format!("{BAD_REQUEST}{e}")))?;
    match with_human_writer(human, |s| s.submit_human_key(&session, &key, name))? {
        spawn_postgres::HumanKey::Submitted(cmd) => Ok((
            202,
            json!({ "command_id": cmd.0, "session_id": session.as_str(), "principal": "human", "key": name.name() }),
        )),
        spawn_postgres::HumanKey::NoAgent => Err(no_agent_err(&session, "press keys into")),
        spawn_postgres::HumanKey::NotRunning(why) | spawn_postgres::HumanKey::KeyUsed(why) => {
            Err((409, why))
        }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MoveBody {
    reason: Option<String>,
    key: Option<String>,
}

pub(super) fn apply_move_body(
    raw_body: &[u8],
    id: &str,
    action: &str,
    header_key: Option<String>,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let what = if action == "restart" {
        "a restart"
    } else {
        "a reassign"
    };
    let body: MoveBody = parse_json_body(raw_body, what)?;
    let session = session_id(id).map_err(|e| (400, e))?;
    let key = idempotency(body.key, header_key, what)?;
    let reason = trimmed_reason(body.reason);
    if let Some(reason) = &reason {
        if reason.len() > MAX_REASON {
            return Err((
                400,
                format!(
                    "{BAD_REQUEST}the reason is {} bytes; at most {MAX_REASON}",
                    reason.len()
                ),
            ));
        }
        if reason.chars().any(char::is_control) {
            return Err((
                400,
                format!("{BAD_REQUEST}the reason holds a control character"),
            ));
        }
    }
    match with_human_writer(human, |s| {
        s.human_task(&session, action, reason.as_deref(), &key)
    })? {
        spawn_postgres::HumanTask::Moved(mut moved) => {
            set_field(&mut moved, "principal", json!("human"));
            Ok((202, moved))
        }
        spawn_postgres::HumanTask::Refused(r) => {
            Ok((409, json!({ "error": r.words(), "refused": r.key() })))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum MasterContext {
    Feature {
        id: String,
        #[serde(default)]
        title: Option<String>,
    },
    Mission {
        id: i64,
        #[serde(default)]
        title: Option<String>,
    },
    Friction {
        bucket: String,
        #[serde(default)]
        remediation: Option<String>,
    },
    Alert {
        id: String,
        #[serde(default)]
        severity: Option<String>,
    },
}

impl MasterContext {
    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Feature { id, .. } => required_context(id, "a feature's id"),
            Self::Mission { id, .. } if *id > 0 => Ok(()),
            Self::Mission { .. } => Err("a mission's id is positive".to_string()),
            Self::Friction { bucket, .. } => required_context(bucket, "a friction bucket"),
            Self::Alert { id, .. } => required_context(id, "an alert's id"),
        }
    }

    fn prefix(&self) -> String {
        let id_owned;
        let (kind, id_s, detail) = match self {
            Self::Feature { id, title } => ("feature", id.as_str(), title.as_deref()),
            Self::Mission { id, title } => {
                id_owned = id.to_string();
                ("mission", id_owned.as_str(), title.as_deref())
            }
            Self::Friction {
                bucket,
                remediation,
            } => ("friction", bucket.as_str(), remediation.as_deref()),
            Self::Alert { id, severity } => ("alert", id.as_str(), severity.as_deref()),
        };
        format!("[context: {kind}={}]\n", named(id_s, detail, " | "))
    }
}

fn named(id: &str, detail: Option<&str>, separator: &str) -> String {
    let id = context_text(id);
    match detail.map(context_text) {
        Some(detail) if !detail.is_empty() => format!("{id}{separator}{detail}"),
        _ => id,
    }
}

fn context_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(CONTEXT_FIELD_CHARS).collect();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

fn required_context(value: &str, what: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        Err(format!("{what} is required"))
    } else {
        Ok(())
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MasterBody {
    text: Option<String>,
    mode: Option<String>,
    key: Option<String>,
    context: Option<MasterContext>,
    probe: bool,
}

pub(super) fn apply_master_body(
    raw_body: &[u8],
    header_key: Option<String>,
    allow_header_key_on_probe: bool,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: MasterBody = parse_json_body(raw_body, "a message")?;
    if body.probe {
        let modes: Vec<_> = spawn_postgres::MasterMessageMode::ALL
            .iter()
            .map(|m| m.name())
            .collect();
        return run_write_probe(
            body.text.is_some()
                || body.key.is_some()
                || body.mode.is_some()
                || body.context.is_some()
                || (!allow_header_key_on_probe && header_key.is_some()),
            "a probe carries no text, no mode, no key and no context",
            human,
            json!({
                "writable": true,
                "session_id": crate::supervise::SUPERVISOR_SESSION,
                "max_text_bytes": MAX_INPUT_TEXT,
                "max_key_bytes": spawn_postgres::MAX_MASTER_KEY_BYTES,
                "modes": modes,
            }),
        );
    }
    let mode = spawn_postgres::MasterMessageMode::from_name(body.mode.as_deref().unwrap_or("auto"))
        .map_err(|e| (400, format!("{BAD_REQUEST}{e}")))?;
    let key = idempotency(body.key, header_key, "a message")?;
    if key.as_str().len() > spawn_postgres::MAX_MASTER_KEY_BYTES {
        return Err((
            400,
            format!(
                "{BAD_REQUEST}a message's idempotency key is at most {} bytes",
                spawn_postgres::MAX_MASTER_KEY_BYTES
            ),
        ));
    }
    let mut text = typed_text(body.text).map_err(|e| (400, format!("{BAD_REQUEST}{e}")))?;
    if let Some(context) = body.context.as_ref() {
        context
            .validate()
            .map_err(|e| (400, format!("{BAD_REQUEST}{e}")))?;
        let prefixed = format!("{}{text}", context.prefix());
        if prefixed.len() > MAX_INPUT_TEXT {
            return Err((
                400,
                format!(
                    "{BAD_REQUEST}the text is {} bytes with its context; a message is at most {MAX_INPUT_TEXT}",
                    prefixed.len()
                ),
            ));
        }
        text = prefixed;
    }
    match with_human_writer(human, |s| s.human_master_message(&key, &text, mode))? {
        spawn_postgres::HumanMaster::Submitted(answer) => Ok((202, answer)),
        spawn_postgres::HumanMaster::KeyUsed(why) => Err((409, why)),
        spawn_postgres::HumanMaster::Refused(why) => Err((400, format!("{BAD_REQUEST}{why}"))),
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ResumeBody {
    halt: Option<i64>,
    key: Option<String>,
    probe: bool,
}

pub(super) fn apply_resume_body(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    allow_header_key_on_probe: bool,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: ResumeBody = parse_json_body(raw_body, "a resume")?;
    let mission = parse_positive_i64(id, "mission")?;
    if body.probe {
        return run_write_probe(
            body.halt.is_some()
                || body.key.is_some()
                || (!allow_header_key_on_probe && header_key.is_some()),
            "a probe carries no halt and no key",
            human,
            json!({ "writable": true, "mission": mission }),
        );
    }
    let key = idempotency(body.key, header_key, "a resume")?;
    let halt = body.halt.ok_or_else(|| {
        (
            400,
            format!(
                "{BAD_REQUEST}a resume names the halt it resumes (\"halt\", the mission's halt.event), so that a page not refreshed resumes no other"
            ),
        )
    })?;
    match with_human_writer(human, |s| s.human_resume(mission, halt, &key))? {
        spawn_postgres::HumanResume::Resumed(event) => {
            home::forget();
            Ok((
                202,
                json!({ "event": event, "mission": mission, "halt": halt, "principal": "human" }),
            ))
        }
        spawn_postgres::HumanResume::NoMission(why) => Err((404, why)),
        spawn_postgres::HumanResume::Refused(why) => Err((409, why)),
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PauseBody {
    reason: Option<String>,
}

pub(super) fn apply_pause_body(
    raw_body: &[u8],
    id: &str,
    key: Option<&str>,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: PauseBody = if raw_body.iter().all(u8::is_ascii_whitespace) {
        PauseBody::default()
    } else {
        parse_json_body(raw_body, "a pause")?
    };
    let mission = parse_positive_i64(id, "mission")?;
    let reason = trimmed_reason(body.reason);
    if reason.as_deref().is_some_and(|r| r.chars().count() > 500) {
        return Err((
            400,
            format!("{BAD_REQUEST}a pause's reason is at most 500 characters"),
        ));
    }
    match with_human_writer(human, |s| s.human_pause(mission, reason.as_deref(), key))? {
        spawn_postgres::HumanPause::Paused(event) => {
            home::forget();
            Ok((
                202,
                json!({ "ok": true, "mission": mission, "event": event, "reason": reason, "principal": "human" }),
            ))
        }
        spawn_postgres::HumanPause::NoMission(why) => Err((404, why)),
        spawn_postgres::HumanPause::Refused(why) => Err((409, why)),
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_FEATURE_COVERAGE_SOURCE: std::cell::RefCell<Option<crate::config::FeatureCoverageSource>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(in crate::serve) fn with_test_feature_coverage_source<T>(
    source: crate::config::FeatureCoverageSource,
    f: impl FnOnce() -> T,
) -> T {
    struct Reset(Option<crate::config::FeatureCoverageSource>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_FEATURE_COVERAGE_SOURCE.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let prev = TEST_FEATURE_COVERAGE_SOURCE.with(|slot| slot.borrow_mut().replace(source));
    let _reset = Reset(prev);
    f()
}

fn default_feature_coverage_source() -> crate::config::FeatureCoverageSource {
    #[cfg(test)]
    if let Some(overridden) = TEST_FEATURE_COVERAGE_SOURCE.with(|slot| slot.borrow().clone()) {
        return overridden;
    }
    crate::config::feature_coverage_source()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotReadOnlyOp {
    Associate,
    Scan,
}

fn registry_read_only_json(registry_path: &Path, message: &str, reason: &str) -> (u16, Value) {
    (
        409,
        json!({
            "error": message, "code": "registry_read_only", "registry_writable": false,
            "read_only_reason": reason, "registry_path": registry_path.display().to_string(),
        }),
    )
}

fn snapshot_read_only_refusal(snapshot_path: &Path, op: SnapshotReadOnlyOp) -> (u16, Value) {
    let reason = crate::feature_inventory::PRECOMPUTED_SNAPSHOT_READ_ONLY_REASON;
    let message = match op {
        SnapshotReadOnlyOp::Associate => format!(
            "the feature registry on this deployment is read-only, so the association was not saved: {reason}"
        ),
        SnapshotReadOnlyOp::Scan => format!(
            "the feature registry on this deployment is read-only, so a live feature scan cannot run (read GET /api/features/coverage for the precomputed snapshot): {reason}"
        ),
    };
    registry_read_only_json(snapshot_path, &message, reason)
}

fn refuse_if_precomputed_snapshot(op: SnapshotReadOnlyOp) -> Result<(), (u16, Value)> {
    if let crate::config::FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } =
        default_feature_coverage_source()
    {
        return Err(snapshot_read_only_refusal(&snapshot_path, op));
    }
    Ok(())
}

fn feature_coverage_get() -> Result<Value, String> {
    crate::feature_inventory::api_coverage_payload_from_source(&default_feature_coverage_source())
}

pub(super) fn feature_coverage_for_query(query: &str) -> (u16, Value) {
    match feature_coverage_source_for_query(query) {
        Ok(source) => match crate::feature_inventory::api_coverage_payload_from_source(&source) {
            Ok(payload) => (200, payload),
            Err(error) => (500, json!({ "error": error })),
        },
        Err(refusal) => refusal,
    }
}

fn reader_err_json(e: ipc::PoolError) -> (u16, Value) {
    let (st, msg) = e.status_and_message();
    (st, json!({ "error": msg }))
}

fn find_open_mission(missions: &Value, id: i64) -> Result<&Value, (u16, Value)> {
    missions
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| m["id"].as_i64() == Some(id))
        .ok_or_else(|| {
            (
                404,
                json!({ "error": format!("no open objective mission {id}"), "code": "mission_not_found", "mission": id }),
            )
        })
}

fn respond_with_reader_status(
    request: Request,
    shared: &Shared,
    op: impl FnMut() -> (u16, Value),
) -> Result<(), String> {
    let (status, body) = with_shared_reader(shared, op, |(st, _)| *st == 500, reader_err_json);
    respond_json(request, status, &body)
}

fn feature_coverage_mission_get(
    request: Request,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    respond_with_reader_status(request, shared, || feature_coverage_for_query(query))
}

pub(super) fn resolve_mission_coverage_source(
    missions: &Value,
    id: i64,
    default_source: &crate::config::FeatureCoverageSource,
    canonical_spawn_repo: Option<&Path>,
) -> Result<crate::config::FeatureCoverageSource, (u16, Value)> {
    let mission = find_open_mission(missions, id)?;
    let fallback_snapshot = || match default_source {
        crate::config::FeatureCoverageSource::PrecomputedSnapshot { snapshot_path }
            if feature_map::is_spawn_repo_mission_with(mission, canonical_spawn_repo) =>
        {
            Some(crate::config::FeatureCoverageSource::PrecomputedSnapshot {
                snapshot_path: snapshot_path.clone(),
            })
        }
        _ => None,
    };
    match mission_paths(mission, id) {
        Ok((root, registry)) => match coverage_registry_checked(&registry, id) {
            Ok(()) => Ok(crate::config::FeatureCoverageSource::LiveRepo { root, registry }),
            Err(e) => {
                if std::fs::symlink_metadata(&registry)
                    .is_err_and(|io_e| io_e.kind() == std::io::ErrorKind::NotFound)
                    && let Some(snap) = fallback_snapshot()
                {
                    return Ok(snap);
                }
                Err(e)
            }
        },
        Err(e) => {
            if mission
                .pointer("/objectives/features")
                .is_some_and(Value::is_string)
                && let Some(snap) = fallback_snapshot()
            {
                return Ok(snap);
            }
            Err(e)
        }
    }
}

pub(super) fn feature_coverage_source_for_query(
    query: &str,
) -> Result<crate::config::FeatureCoverageSource, (u16, Value)> {
    let Some(text) = mission_query(query) else {
        return Ok(default_feature_coverage_source());
    };
    let Ok(id) = text.parse::<i64>() else {
        return Err((
            400,
            json!({ "error": format!("{BAD_REQUEST}bad mission {text}"), "code": "bad_mission" }),
        ));
    };
    let missions = open_store()
        .and_then(|s| s.objective_missions().map_err(err))
        .map_err(|e| (500, json!({ "error": e })))?;
    resolve_mission_coverage_source(
        &missions,
        id,
        &default_feature_coverage_source(),
        crate::config::canonical_spawn_mission_repo().as_deref(),
    )
}

fn feature_paths(query: &str) -> Result<(PathBuf, PathBuf), (u16, Value)> {
    refuse_if_precomputed_snapshot(SnapshotReadOnlyOp::Associate)?;
    match feature_coverage_source_for_query(query)? {
        crate::config::FeatureCoverageSource::LiveRepo { root, registry } => Ok((root, registry)),
        crate::config::FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } => Err(
            snapshot_read_only_refusal(&snapshot_path, SnapshotReadOnlyOp::Associate),
        ),
    }
}

pub(super) fn feature_scan_for_query(query: &str) -> (u16, Value) {
    if let Err(refusal) = refuse_if_precomputed_snapshot(SnapshotReadOnlyOp::Scan) {
        return refusal;
    }
    feature_coverage_for_query(query)
}

pub(super) fn feature_associate_for_query(query: &str, raw_body: &[u8]) -> (u16, Value) {
    match feature_paths(query) {
        Ok((root, registry)) => match feature_associate_at(&root, &registry, raw_body) {
            Ok(ans) | Err(FeatureAssociateRefusal::Structured(ans)) => ans,
            Err(FeatureAssociateRefusal::Plain((st, msg))) => (st, json!({ "error": msg })),
        },
        Err(refusal) => refusal,
    }
}

pub(super) fn query_param<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|pair| match pair.split_once('=') {
            Some((k, v)) => (k == name).then_some(v),
            None => (pair == name).then_some(""),
        })
}

pub(super) fn mission_query(query: &str) -> Option<&str> {
    query_param(query, "mission")
}

fn coverage_registry_checked(registry: &Path, id: i64) -> Result<(), (u16, Value)> {
    crate::feature_inventory::load_registry(registry)
        .map(|_| ())
        .map_err(|error| {
            (
                400,
                json!({
                    "error": format!(
                        "{BAD_REQUEST}mission {id}'s --features file is not a coverage registry: {error}"
                    ),
                    "code": "not_a_coverage_registry",
                    "mission": id,
                }),
            )
        })
}

#[cfg(test)]
fn mission_feature_paths(missions: &Value, id: i64) -> Result<(PathBuf, PathBuf), (u16, Value)> {
    mission_paths(find_open_mission(missions, id)?, id)
}

fn mission_paths(mission: &Value, id: i64) -> Result<(PathBuf, PathBuf), (u16, Value)> {
    let refused = |status: u16, code: &str, error: String| {
        (
            status,
            json!({ "error": error, "code": code, "mission": id }),
        )
    };
    let given = mission
        .pointer("/objectives/features")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            refused(
                400,
                "no_features_registry",
                format!(
                    "{BAD_REQUEST}mission {id} has no --features registry configured (spawn mission configure {id} --features <registry.json>)"
                ),
            )
        })?;
    let backlog = json!({ "backlog": mission.pointer("/objectives/backlog") });
    let registry = feature_map::resolve(&backlog, given)
        .map_err(|e| refused(400, "no_features_registry", format!("{BAD_REQUEST}{e}")))?;
    Ok((
        crate::feature_inventory::project_root_for_registry(&registry),
        registry,
    ))
}

fn feature_coverage_projects() -> Result<Value, String> {
    let store = open_store()?;
    Ok(coverage_projects(
        &store.objective_mission_headers().map_err(err)?,
    ))
}

pub(super) fn coverage_mission_paths(mission: &Value, id: i64) -> Option<(PathBuf, PathBuf)> {
    let (root, registry) = mission_paths(mission, id).ok()?;
    coverage_registry_checked(&registry, id).ok()?;
    Some((root, registry))
}

fn coverage_projects(missions: &Value) -> Value {
    let projects: Vec<Value> = missions
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["id"].as_i64()?;
            let (root, registry) = coverage_mission_paths(m, id)?;
            Some(json!({
                "mission": id, "text": m["text"],
                "registry_path": registry.display().to_string(), "root": root.display().to_string(),
            }))
        })
        .collect();
    json!({ "projects": projects })
}

fn feature_scan_post(
    mut request: Request,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return respond_not_allowed(request, "POST");
    }
    if let Err((status, msg)) = authorize_origin_and_role(&request, access, "a scan") {
        return respond_error(request, status, &msg);
    }
    let _ = read_body(&mut request);
    respond_with_reader_status(request, shared, || feature_scan_for_query(query))
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FeatureAssociateBody {
    path: String,
    features: Vec<String>,
}

fn feature_associate_post(
    mut request: Request,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return respond_not_allowed(request, "POST");
    }
    let (status, body) = match feature_associate_checked(&mut request, query, access, shared) {
        Ok(ans) | Err(FeatureAssociateRefusal::Structured(ans)) => ans,
        Err(FeatureAssociateRefusal::Plain((st, e))) => (st, json!({ "error": e })),
    };
    respond_json(request, status, &body)
}

#[derive(Debug)]
pub(super) enum FeatureAssociateRefusal {
    Plain((u16, String)),
    Structured((u16, Value)),
}

impl From<(u16, String)> for FeatureAssociateRefusal {
    fn from(plain: (u16, String)) -> Self {
        Self::Plain(plain)
    }
}

fn feature_associate_checked(
    request: &mut Request,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(u16, Value), FeatureAssociateRefusal> {
    let (raw_body, _) = write_body(request, access, shared, "a feature association")?;
    refuse_if_precomputed_snapshot(SnapshotReadOnlyOp::Associate)
        .map_err(FeatureAssociateRefusal::Structured)?;
    let (root, registry) = with_shared_reader(
        shared,
        || feature_paths(query),
        |res| matches!(res, Err((500, _))),
        |e| Err(reader_err_json(e)),
    )
    .map_err(FeatureAssociateRefusal::Structured)?;
    feature_associate_at(&root, &registry, &raw_body)
}

pub(super) fn feature_associate_at(
    root: &Path,
    registry: &Path,
    raw_body: &[u8],
) -> Result<(u16, Value), FeatureAssociateRefusal> {
    let body: FeatureAssociateBody = serde_json::from_slice(raw_body).map_err(|e| {
        (
            400,
            format!("{BAD_REQUEST}the body must be {{\"path\": ..., \"features\": [...]}}: {e}"),
        )
    })?;
    let read_only = |reason: Option<String>| {
        let reason = reason.unwrap_or_else(|| "the feature registry is read-only".to_string());
        FeatureAssociateRefusal::Structured(registry_read_only_json(
            registry,
            &format!(
                "the feature registry on this deployment is read-only, so the association was not saved: {reason}"
            ),
            &reason,
        ))
    };
    let writability = crate::feature_inventory::probe_registry_writable(registry);
    if !writability.writable {
        return Err(read_only(writability.read_only_reason));
    }
    crate::feature_inventory::api_associate_payload(root, registry, &body.path, &body.features)
        .map(|payload| (200, payload))
        .map_err(|error| {
            let again = crate::feature_inventory::probe_registry_writable(registry);
            if again.writable {
                FeatureAssociateRefusal::Plain((400, format!("{BAD_REQUEST}{error}")))
            } else {
                read_only(again.read_only_reason)
            }
        })
}

fn same_origin(host: Option<&str>, origin: Option<&str>) -> bool {
    let (Some(host), Some(origin)) = (host, origin) else {
        return false;
    };
    origin
        .trim()
        .strip_prefix("http://")
        .is_some_and(|rest| authority(rest) == authority(host))
}

fn is_json(content_type: Option<&str>) -> bool {
    content_type
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
}

fn read_body(request: &mut Request) -> Result<Vec<u8>, (u16, String)> {
    use std::io::Read;
    let too_big = || {
        (
            413,
            format!("the body is over {MAX_INPUT_BODY} bytes, the most an input takes"),
        )
    };
    if request.body_length().is_some_and(|l| l > MAX_INPUT_BODY) {
        return Err(too_big());
    }
    let mut body = Vec::new();
    let limit = u64::try_from(MAX_INPUT_BODY).unwrap_or(u64::MAX) + 1;
    Read::take(request.as_reader(), limit)
        .read_to_end(&mut body)
        .map_err(|e| (400, format!("{BAD_REQUEST}the body could not be read: {e}")))?;
    if body.len() > MAX_INPUT_BODY {
        return Err(too_big());
    }
    Ok(body)
}

fn typed_text(text: Option<String>) -> Result<String, String> {
    let text = text.ok_or("an input needs a text")?;
    if text.trim().is_empty() {
        return Err("the text is empty".to_string());
    }
    if text.len() > MAX_INPUT_TEXT {
        return Err(format!(
            "the text is {} bytes; an input is at most {MAX_INPUT_TEXT}",
            text.len()
        ));
    }
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return Err(
            "the text holds a control character; only tab and line ends are typed".to_string(),
        );
    }
    Ok(text)
}

pub(super) fn static_header(name: &'static str, value: &str) -> Header {
    Header::from_bytes(name, value).expect("static header is valid")
}

pub(super) fn no_referrer() -> Header {
    static_header("Referrer-Policy", "no-referrer")
}

pub(super) fn capture_server_error(status: u16, summary: &str) {
    if status < 500 {
        return;
    }
    let route = server_error::current_route().unwrap_or_else(|| "/".to_owned());
    server_error::capture_http(ServerErrorService::SpawnServe, &route, status, summary);
}

fn json_response(status: u16, body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    if status >= 500 {
        let summary = body
            .get("error")
            .and_then(Value::as_str)
            .map_or_else(|| body.to_string(), str::to_owned);
        capture_server_error(status, &summary);
    }
    json_response_plain(status, body)
}

fn json_response_plain(status: u16, body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    let response = Response::from_string(body.to_string())
        .with_status_code(status)
        .with_header(static_header(
            "Content-Type",
            "application/json; charset=utf-8",
        ))
        .with_header(no_referrer());
    match successor_link() {
        Some(link) => response.with_header(link),
        None => response,
    }
}

fn capture_overload() {
    server_error::capture_http(
        ServerErrorService::SpawnServe,
        "/overload",
        503,
        "busy: serve admission capacity full",
    );
}

fn overview() -> Result<Value, String> {
    let store = open_store()?;
    let sessions: Vec<Value> = store
        .states()
        .map_err(err)?
        .into_iter()
        .map(|state| {
            let mut observation = json!(state.observation);
            if let Some(fields) = observation.as_object_mut() {
                fields.remove("evidence");
            }
            json!({
                "session_id": state.session_id.as_str(), "agent_id": state.agent_id.as_str(),
                "observation": observation, "session_seq": state.session_seq.0,
                "recorded_at_ms": state.recorded_at.0,
            })
        })
        .collect();
    let rsi = objective_missions(&store)?.first().map(rsi_summary);
    Ok(json!({ "sessions": sessions, "rsi": rsi }))
}

pub(in crate::serve) fn trimmed(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |t| i64::try_from(t.as_millis()).unwrap_or(i64::MAX))
}

fn for_each_board_task(board: &mut Value, mut f: impl FnMut(&mut Value)) {
    for task in board
        .get_mut("missions")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|m| m.get_mut("tasks").and_then(Value::as_array_mut))
        .flatten()
    {
        f(task);
    }
}

fn missions(query: &str) -> Result<Value, String> {
    let summary = flag_param(query, "summary");
    let store = open_store()?;
    let mut board = if summary {
        store.mission_board_summary(50)
    } else {
        store.mission_board(50)
    }
    .map_err(err)?;
    let gates = store.last_gates().map_err(err)?;
    with_last_gates(&mut board, &gates);
    let activity = store.task_activity().map_err(err)?;
    with_activity(&mut board, &activity);
    with_task_jobs(
        &mut board,
        &store.home_task_jobs().unwrap_or_else(|_| json!([])),
    );
    if let Ok(recoveries) = store.task_recovery_views() {
        with_task_recovery(&mut board, &recoveries);
    }
    with_task_liveness(&mut board, now_ms());
    checkpoints::with_task_sync_state(&store, &mut board, now_ms());
    labels::label_board(&mut board);
    if summary {
        answers::summary_board(&mut board);
    } else {
        answers::slim_board(&mut board);
    }
    Ok(board)
}

fn with_task_recovery(
    board: &mut Value,
    views: &std::collections::BTreeMap<i64, spawn_core::task_recovery::TaskRecoveryView>,
) {
    if views.is_empty() {
        return;
    }
    for_each_board_task(board, |task| {
        if let Some(id) = task.get("id").and_then(Value::as_i64)
            && let Some(view) = views.get(&id)
            && let Ok(val) = serde_json::to_value(view)
        {
            set_field(task, "recovery", val);
        }
    });
}

fn verifications() -> Result<Value, String> {
    let store = open_store()?;
    Ok(crate::verify::list(
        &store.verification_facts().map_err(err)?,
        now_ms(),
    ))
}

fn grading() -> Result<Value, String> {
    let store = open_store()?;
    let catalog = store.grading_catalog().map_err(err)?;
    let activity = store.grading_activity().map_err(err)?;
    let samples = store.grading_pv5_samples().map_err(err)?;
    let friction = crate::grading::system_friction(&store, &catalog).map_err(err)?;
    let now = now_ms();
    let since_all = crate::grading::friction_since_ms(&catalog);
    let since_30d = since_all.map(|s| s.max(now.saturating_sub(30 * 86_400_000)));
    let eval_friction = if since_30d == since_all {
        friction.clone()
    } else {
        crate::grading::system_friction_30d(&store, &catalog, now).map_err(err)?
    };
    let mut payload = crate::grading::api_catalog_with_samples(
        &catalog,
        &activity,
        &samples,
        &friction,
        now,
        crate::grading::reprobe_interval_ms(),
    );
    let nodes = store.nodes_v1().unwrap_or_default();
    let episodes = store
        .replay_episodes_in_memory(None, false, &crate::grading::GRADING_REPLAY_CACHE)
        .map(|(eps, _)| eps)
        .unwrap_or_default();
    if let Ok(prices) = crate::model_prices::Prices::with_store(&store) {
        payload["resource_routing"] = crate::grading::resource_routing::api_resource_routing(
            &catalog, &nodes, &episodes, &prices, now,
        );
        payload["evaluation"] = crate::grading::evaluator_report::api_evaluation(
            &catalog,
            &nodes,
            &episodes,
            &prices,
            &eval_friction,
            now,
        );
    }
    payload["ui_eval"] = ui_eval::snapshot_json();
    Ok(payload)
}

fn v1_node_is_lost(node: &spawn_postgres::NodeV1, now: i64, lost_after_ms: i64) -> bool {
    node.status == spawn_postgres::NodeStatus::Active
        && node
            .last_beat_ms
            .is_none_or(|beat| now.saturating_sub(beat) > lost_after_ms)
}

fn v1_node_is_standby(node: &spawn_postgres::NodeV1, now: i64, lost_after_ms: i64) -> bool {
    node.drained && v1_node_is_lost(node, now, lost_after_ms)
}

fn v1_node_state(node: &spawn_postgres::NodeV1, now: i64, lost_after_ms: i64) -> String {
    let mut state = if v1_node_is_standby(node, now, lost_after_ms) {
        "standby".to_string()
    } else if v1_node_is_lost(node, now, lost_after_ms) {
        "lost".to_string()
    } else {
        node.status.as_str().to_string()
    };
    if node.drained {
        state.push_str(",drained");
    }
    if node.degraded {
        state.push_str(",degraded");
    }
    state
}

fn normalized_v1_guardian(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::Object(obj)) => {
            let mut out = obj.clone();
            out.entry("fallback").or_insert(Value::Bool(false));
            Value::Object(out)
        }
        _ => Value::Null,
    }
}

fn v1_node_json(
    node: &spawn_postgres::NodeV1,
    now: i64,
    lost_after_ms: i64,
    release: Option<&spawn_postgres::NodeRelease>,
) -> Value {
    let hw = hardware::project_v1_hardware(node);
    let heartbeat = node.last_beat_ms.map(|at_ms| {
        json!({
            "at_ms": at_ms, "load1": hw.load1, "mem_available": hw.mem_available_bytes,
            "tmpfs_free_mb": hw.tmpfs_free_mb, "tmpfs_total_mb": hw.tmpfs_total_mb,
            "capacities": hw.capacities, "power": node.power,
        })
    });
    let rollout = crate::nodes::rollout::rollout_for(node, release);
    let always_on = crate::nodes::availability::NodeAvailability::from_labels(
        hw.labels.iter().map(String::as_str),
    )
    .always_on();
    let lost = v1_node_is_lost(node, now, lost_after_ms);
    let standby = node.drained && lost;
    json!({
        "name": node.name, "proto": "node-v1", "node_id": node.node_id, "cell_id": node.cell_id,
        "status": node.status, "state": v1_node_state(node, now, lost_after_ms),
        "drained": node.drained, "degraded": node.degraded,
        "lost": lost, "standby": standby, "always_on": always_on,
        "host_fault_strikes": node.host_fault_strikes, "last_beat_ms": node.last_beat_ms,
        "beat_state": node.beat_state, "unready_reasons": node.unready_reasons,
        "spec_matched": node.beat_check.spec_matched, "spec_sha256": node.spec_sha256,
        "warm_bases": node.warm_bases, "power": node.power, "build_sha": node.build_sha,
        "node_version": node.node_version, "upgrade": node.upgrade,
        "rollout": crate::nodes::rollout::rollout_json(rollout.as_ref()),
        "arch": hw.arch, "os": hw.os, "labels": hw.labels, "cores": hw.cores,
        "mem_total": hw.mem_total_bytes, "disk_total": hw.disk_total_bytes,
        "disk_free": hw.disk_free_bytes, "disks": hw.disks, "gpu": hw.gpu,
        "heartbeat": heartbeat, "cpu_pct": hw.cpu_pct,
        "mem_used_bytes": hw.mem_used_bytes, "mem_used_pct": hw.mem_used_pct,
        "guardian": normalized_v1_guardian(node.guardian.as_ref()),
    })
}

fn v1_takes_grants(node: &spawn_postgres::NodeV1, now: i64, lost_after_ms: i64) -> bool {
    node.status == spawn_postgres::NodeStatus::Active
        && !v1_node_is_lost(node, now, lost_after_ms)
        && !node.drained
        && !node.degraded
        && node.beat_state.as_deref().is_some_and(|s| s != "draining")
        && node.unready_reasons.is_empty()
        && node.beat_check.spec_matched
}

fn merge_nodes_with_v1(
    mut p1: Value,
    v1: &[spawn_postgres::NodeV1],
    now: i64,
    threshold: u8,
    lost_after_ms: i64,
    release: Option<&spawn_postgres::NodeRelease>,
) -> Value {
    crate::nodes::power::with_soft_drain(&mut p1, threshold);
    let mut all = match p1 {
        Value::Array(items) => items,
        Value::Null => Vec::new(),
        other => vec![other],
    };
    if !v1.is_empty() {
        let originals: Vec<String> = v1
            .iter()
            .map(|n| v1_node_state(n, now, lost_after_ms))
            .collect();
        let mut v1_array = Value::Array(
            v1.iter()
                .zip(&originals)
                .map(|(node, original_state)| {
                    let mut obj = v1_node_json(node, now, lost_after_ms, release);
                    let mapped = if node.drained {
                        "drained"
                    } else if v1_takes_grants(node, now, lost_after_ms) {
                        "live"
                    } else {
                        original_state.as_str()
                    };
                    set_field(&mut obj, "state", json!(mapped));
                    obj
                })
                .collect(),
        );
        crate::nodes::power::with_soft_drain(&mut v1_array, threshold);
        if let Value::Array(mut items) = v1_array {
            for (entry, original_state) in items.iter_mut().zip(originals) {
                set_field(entry, "state", json!(original_state));
            }
            all.extend(items);
        }
    }
    public_nodes(Value::Array(all))
}

fn ignore_missing_table<T>(
    res: Result<T, spawn_core::port::StoreError>,
    table: Option<&str>,
    fallback: T,
) -> Result<T, String> {
    res.or_else(|e| {
        let msg = e.to_string();
        let missing = match table {
            Some(t) => msg.contains(t) && msg.contains("does not exist"),
            None => msg.contains("does not exist") || msg.contains("42P01"),
        };
        if missing { Ok(fallback) } else { Err(msg) }
    })
}

pub(super) fn node_v1_lost_after_ms(store: &spawn_postgres::PostgresStore) -> Result<i64, String> {
    ignore_missing_table(
        store.node_failover_policy().map(|p| p.lost_ms),
        Some("spawn_node_failover_policy"),
        spawn_postgres::DEFAULT_NODE_LOST_MS,
    )
}

fn nodes() -> Result<Value, String> {
    let store = open_store()?;
    Ok(json!({ "nodes": merged_nodes(&store)? }))
}

fn merged_nodes(store: &spawn_postgres::PostgresStore) -> Result<Value, String> {
    let p1 = store.nodes().map_err(err)?;
    let v1 = ignore_missing_table(store.nodes_v1(), Some("spawn_node_state"), Vec::new())?;
    let lost_ms = if v1.is_empty() {
        spawn_postgres::DEFAULT_NODE_LOST_MS
    } else {
        node_v1_lost_after_ms(store)?
    };
    let release = store
        .node_release()
        .map_err(|e| eprintln!("/api/nodes: active node release not read: {e}"))
        .ok()
        .flatten();
    Ok(merge_nodes_with_v1(
        p1,
        &v1,
        now_ms(),
        crate::nodes::power::low_battery_from_env(),
        lost_ms,
        release.as_ref(),
    ))
}

fn public_nodes(mut nodes: Value) -> Value {
    for node in nodes.as_array_mut().into_iter().flatten() {
        let always_on = crate::nodes::availability::NodeAvailability::of_node(node).always_on();
        if let Some(node) = node.as_object_mut() {
            node.insert("always_on".to_string(), Value::Bool(always_on));
            for key in ["ssh", "endpoint", "note", "pubkey"] {
                node.remove(key);
            }
        }
    }
    nodes
}

fn load_task(
    task: &str,
    fetch: fn(
        &spawn_postgres::PostgresStore,
        i64,
    ) -> Result<Option<Value>, spawn_core::port::StoreError>,
) -> Result<Value, String> {
    let id: i64 = task
        .parse()
        .map_err(|_| format!("{BAD_REQUEST}bad task {task}"))?;
    fetch(&*open_store()?, id)
        .map_err(err)?
        .ok_or_else(|| format!("task {id} does not exist"))
}

fn mission_task(task: &str) -> Result<Value, String> {
    load_task(task, spawn_postgres::PostgresStore::task_texts)
}

fn parse_episodes_mission_query(query: &str) -> Result<Option<i64>, String> {
    mission_query(query)
        .map(|raw| {
            raw.parse::<i64>()
                .map_err(|_| format!("{BAD_REQUEST}bad mission {raw}"))
        })
        .transpose()
}

fn parse_episodes_limit_query(query: &str) -> Result<usize, String> {
    let Some(raw) = query_param(query, "limit") else {
        return Ok(EPISODES_DEFAULT_LIMIT);
    };
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{BAD_REQUEST}bad limit {raw}"));
    }
    Ok(raw
        .parse::<usize>()
        .unwrap_or(EPISODES_MAX_LIMIT)
        .min(EPISODES_MAX_LIMIT))
}

pub(in crate::serve) fn bound_episodes(
    mut episodes: Vec<spawn_core::control::TaskEpisode>,
    limit: usize,
) -> Vec<spawn_core::control::TaskEpisode> {
    episodes.sort_by_key(|ep| std::cmp::Reverse((ep.updated_at_ms, ep.assigned_seq, ep.task_id)));
    episodes.truncate(limit);
    episodes
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

pub(in crate::serve) fn episodes_payload(
    mission_id: Option<i64>,
    episodes: &[spawn_core::control::TaskEpisode],
    summary: &Value,
    parity_ok: bool,
    drifts: &[Value],
) -> Value {
    json!({
        "mission": mission_id, "episodes": episodes, "summary": summary,
        "parity_ok": parity_ok, "warnings": summary["warnings"].as_u64().unwrap_or(0),
        "drift_count": drifts.len(),
    })
}

fn bounded_episodes_payload_with_cap(
    mission_id: Option<i64>,
    episodes: Vec<spawn_core::control::TaskEpisode>,
    limit: usize,
    summary: &Value,
    parity_ok: bool,
    drifts: &[Value],
    max_bytes: usize,
) -> Value {
    let bounded = bound_episodes(episodes, limit);
    let payload = episodes_payload(mission_id, &bounded, summary, parity_ok, drifts);
    if payload.to_string().len() <= max_bytes {
        return payload;
    }
    let (mut lo, mut hi, mut best) = (1usize, bounded.len(), 0usize);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if episodes_payload(mission_id, &bounded[..mid], summary, parity_ok, drifts)
            .to_string()
            .len()
            <= max_bytes
        {
            best = mid;
            lo = mid + 1;
        } else {
            hi = mid - 1;
        }
    }
    if best > 0 {
        return episodes_payload(mission_id, &bounded[..best], summary, parity_ok, drifts);
    }
    if let Some(first) = bounded.first() {
        let mut trimmed = first.clone();
        trimmed.brief = truncate_utf8(&trimmed.brief, 4096);
        trimmed.last_report = trimmed
            .last_report
            .as_deref()
            .map(|t| truncate_utf8(t, 4096));
        trimmed.review_note = trimmed
            .review_note
            .as_deref()
            .map(|t| truncate_utf8(t, 4096));
        let candidate = episodes_payload(
            mission_id,
            std::slice::from_ref(&trimmed),
            summary,
            parity_ok,
            drifts,
        );
        if candidate.to_string().len() <= max_bytes {
            return candidate;
        }
    }
    episodes_payload(mission_id, &[], summary, parity_ok, drifts)
}

pub(in crate::serve) fn bounded_episodes_payload(
    mission_id: Option<i64>,
    episodes: Vec<spawn_core::control::TaskEpisode>,
    limit: usize,
    summary: &Value,
    parity_ok: bool,
    drifts: &[Value],
) -> Value {
    bounded_episodes_payload_with_cap(
        mission_id,
        episodes,
        limit,
        summary,
        parity_ok,
        drifts,
        EPISODES_MAX_BODY_BYTES,
    )
}

pub(in crate::serve) fn episodes_answer(query: &str) -> answers::Answer {
    let read = (|| -> Result<Value, String> {
        let mission_id = parse_episodes_mission_query(query)?;
        let limit = parse_episodes_limit_query(query)?;
        let store = open_store()?;
        let cache = &crate::grading::GRADING_REPLAY_CACHE;
        let (episodes, summary) = store
            .replay_episodes_in_memory(mission_id, false, cache)
            .map_err(err)?;
        let (parity_ok, drifts) = store.episode_parity(&episodes, mission_id).map_err(err)?;
        Ok(bounded_episodes_payload(
            mission_id, episodes, limit, &summary, parity_ok, &drifts,
        ))
    })();
    answers::answer("/api/episodes", read, BAD_REQUEST)
}

fn parse_storage_tree_query(query: &str) -> Result<(Option<String>, usize), String> {
    let project = decoded_param(query, "project")?;
    if let Some(ref proj) = project
        && (proj.len() > STORAGE_PROJECT_MAX_LEN || proj.chars().any(char::is_control))
    {
        return Err(format!("{BAD_REQUEST}bad project"));
    }
    let limit = match parameter(query, "limit") {
        None => STORAGE_TREE_DEFAULT_LIMIT,
        Some(raw) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("{BAD_REQUEST}bad limit {raw}"));
            }
            let parsed: usize = raw
                .parse()
                .map_err(|_| format!("{BAD_REQUEST}bad limit {raw}"))?;
            if parsed == 0 || parsed > STORAGE_TREE_MAX_LIMIT {
                return Err(format!(
                    "{BAD_REQUEST}limit must be between 1 and {STORAGE_TREE_MAX_LIMIT}, got {parsed}"
                ));
            }
            parsed
        }
    };
    Ok((project, limit))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SnapshotLookup {
    Digest(String),
    GitOid(String),
}

impl SnapshotLookup {
    fn as_str(&self) -> &str {
        match self {
            Self::Digest(id) | Self::GitOid(id) => id.as_str(),
        }
    }
}

fn parse_snapshot_lookup(raw: &str) -> Result<SnapshotLookup, String> {
    let decoded =
        percent_decoded(raw).ok_or_else(|| format!("{BAD_REQUEST}bad snapshot id {raw}"))?;
    let normalized = decoded.to_ascii_lowercase();
    if let Some(hex) = normalized.strip_prefix("sha256:")
        && hex.len() == 64
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Ok(SnapshotLookup::Digest(normalized));
    }
    if normalized.len() == 40 && normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(SnapshotLookup::GitOid(normalized));
    }
    Err(format!(
        "{BAD_REQUEST}snapshot id must be sha256:<64 hex> or 40-hex git oid, got {decoded:?}"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorageRefKind {
    Main,
    Task,
    Worker,
    Wip,
    Tag,
}

impl StorageRefKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Task => "task",
            Self::Worker => "worker",
            Self::Wip => "wip",
            Self::Tag => "tag",
        }
    }
}

fn classify_ref_kind(name: &str, db_kind: spawn_postgres::RefKind) -> StorageRefKind {
    match db_kind {
        spawn_postgres::RefKind::Main => StorageRefKind::Main,
        spawn_postgres::RefKind::Wip => StorageRefKind::Wip,
        spawn_postgres::RefKind::Tag => StorageRefKind::Tag,
        spawn_postgres::RefKind::Branch => {
            if name == "main" || name == "refs/heads/main" {
                StorageRefKind::Main
            } else if name.starts_with(spawn_host::workspace_rules::TASK_HEAD_REF_PREFIX)
                || name.starts_with("task/")
                || name.starts_with("spawn/task")
                || name.starts_with("refs/heads/spawn/task")
                || name.contains("task-")
            {
                StorageRefKind::Task
            } else if name.starts_with("wip/")
                || name.starts_with(spawn_host::workspace_rules::STALE_REF_PREFIX)
            {
                StorageRefKind::Wip
            } else {
                StorageRefKind::Worker
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefLogAction {
    Created,
    Merged,
    FastForwarded,
    RolledBack,
    Retired,
    Moved,
}

impl RefLogAction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Merged => "merged",
            Self::FastForwarded => "fast-forwarded",
            Self::RolledBack => "rolled-back",
            Self::Retired => "retired",
            Self::Moved => "moved",
        }
    }
}

fn classify_ref_log_action(old_snapshot: Option<&str>, reason: &str) -> RefLogAction {
    if old_snapshot.is_none() {
        return RefLogAction::Created;
    }
    let lower = reason.to_ascii_lowercase();
    if ["rollback", "rolled-back", "rolled_back"]
        .iter()
        .any(|k| lower.contains(k))
    {
        RefLogAction::RolledBack
    } else if lower.contains("retire") {
        RefLogAction::Retired
    } else if lower.contains("land") || lower.contains("merge") {
        RefLogAction::Merged
    } else if [
        "fast-forward",
        "fast_forward",
        "fast forward",
        "checkpoint",
        "commit",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        RefLogAction::FastForwarded
    } else {
        RefLogAction::Moved
    }
}

fn ignore_missing_d6<T: Default>(
    res: Result<T, spawn_core::port::StoreError>,
) -> Result<T, String> {
    ignore_missing_table(res, None, T::default())
}

fn get_snapshot_safe(
    store: &spawn_postgres::PostgresStore,
    lookup: &SnapshotLookup,
) -> Result<Option<spawn_postgres::SnapshotRow>, String> {
    ignore_missing_d6(match lookup {
        SnapshotLookup::Digest(id) => store.get_snapshot(id),
        SnapshotLookup::GitOid(oid) => store.get_snapshot_by_oid(oid),
    })
}

fn shell_token(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
    {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

fn short_snapshot_id(id: &str) -> String {
    id.strip_prefix("sha256:")
        .unwrap_or(id)
        .chars()
        .take(12)
        .collect()
}

fn ref_json(row: &spawn_postgres::RefRow) -> Value {
    json!({
        "name": row.name, "kind": classify_ref_kind(&row.name, row.kind).as_str(),
        "snapshot_id": row.snapshot, "updated_at_ms": row.updated_at_ms,
    })
}

fn ref_badge_json(row: &spawn_postgres::RefRow) -> Value {
    json!({
        "name": row.name, "kind": classify_ref_kind(&row.name, row.kind).as_str(),
        "updated_at_ms": row.updated_at_ms,
    })
}

fn ref_log_json(row: &spawn_postgres::RefLogRow) -> Value {
    json!({
        "seq": row.seq, "project": row.project, "name": row.name,
        "kind": classify_ref_kind(&row.name, row.kind).as_str(),
        "old_snapshot": row.old_snapshot, "new_snapshot": row.new_snapshot, "reason": row.reason,
        "action": classify_ref_log_action(row.old_snapshot.as_deref(), &row.reason).as_str(),
        "at_ms": row.at_ms,
    })
}

fn snapshot_base_json(row: &spawn_postgres::SnapshotRow) -> Value {
    json!({
        "snapshot_id": row.id, "git_oid": row.git_oid, "tree_oid": row.tree,
        "parent_ids": row.parents, "state": row.state.as_str(), "created_at_ms": row.created_at_ms,
    })
}

fn collect_project_snapshots(
    store: &spawn_postgres::PostgresStore,
    project: &str,
    project_refs: &[&spawn_postgres::RefRow],
    project_logs: &[spawn_postgres::RefLogRow],
    limit: usize,
) -> Result<(Vec<spawn_postgres::SnapshotRow>, bool), String> {
    fn enqueue(
        queue: &mut VecDeque<String>,
        queued: &mut std::collections::HashSet<String>,
        id: &str,
    ) {
        if queued.insert(id.to_string()) {
            queue.push_back(id.to_string());
        }
    }
    let mut queue = VecDeque::new();
    let mut queued = std::collections::HashSet::new();
    for r in project_refs
        .iter()
        .filter(|r| classify_ref_kind(&r.name, r.kind) == StorageRefKind::Main)
    {
        enqueue(&mut queue, &mut queued, &r.snapshot);
    }
    for r in project_refs {
        enqueue(&mut queue, &mut queued, &r.snapshot);
    }
    for entry in project_logs {
        enqueue(&mut queue, &mut queued, &entry.new_snapshot);
        if let Some(old) = &entry.old_snapshot {
            enqueue(&mut queue, &mut queued, old);
        }
    }
    let mut nodes = Vec::new();
    let mut seen_nodes = std::collections::HashSet::new();
    let mut truncated = false;
    while !queue.is_empty() {
        if nodes.len() >= limit {
            truncated = true;
            break;
        }
        let take = queue.len().min(
            limit
                .saturating_sub(nodes.len())
                .saturating_mul(2)
                .clamp(64, 512),
        );
        let batch: Vec<String> = queue.drain(..take).collect();
        let fetched = ignore_missing_d6(store.snapshots_by_ids(&batch))?;
        let mut by_id: HashMap<String, spawn_postgres::SnapshotRow> =
            fetched.into_iter().map(|r| (r.id.clone(), r)).collect();
        for id in batch {
            if nodes.len() >= limit {
                truncated = true;
                break;
            }
            let Some(row) = by_id.remove(&id) else {
                continue;
            };
            if row.project != project || !seen_nodes.insert(row.id.clone()) {
                continue;
            }
            for parent in &row.parents {
                enqueue(&mut queue, &mut queued, parent);
            }
            nodes.push(row);
        }
    }
    nodes.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok((nodes, truncated))
}

fn is_storage_read_route(path: &str) -> bool {
    path == "/api/storage/tree"
        || path
            .strip_prefix("/api/storage/snapshot/")
            .is_some_and(|raw_id| !raw_id.is_empty() && !raw_id.contains('/'))
}

fn respond_storage_read(
    request: Request,
    path: &str,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    if !is_read_method(&request) {
        return respond_not_allowed(request, "GET");
    }
    let answer = with_shared_reader(
        shared,
        || match path.strip_prefix("/api/storage/snapshot/") {
            Some(raw_id) => storage_snapshot_answer(raw_id),
            None => storage_tree_answer(query),
        },
        |a| a.status == 500,
        busy_answer,
    );
    respond_answer(request, &answer)
}

fn storage_tree_json(
    projects: &[String],
    active_project: Option<&str>,
    mode_note: &str,
    (live_snapshots, history_entries, truncated): (usize, usize, bool),
    (nodes, refs, history): (Vec<Value>, Vec<Value>, Vec<Value>),
) -> Value {
    json!({
        "projects": projects, "active_project": active_project,
        "summary": {
            "total_snapshots": nodes.len(), "live_snapshots": live_snapshots,
            "collected_snapshots": nodes.len().saturating_sub(live_snapshots),
            "active_refs": refs.len(), "history_entries": history_entries,
            "truncated": truncated, "backend": "d6", "mode_note": mode_note,
        },
        "nodes": nodes, "refs": refs, "history": history,
    })
}

fn empty_storage_tree_json(projects: &[String], mode_note: &str) -> Value {
    storage_tree_json(
        projects,
        None,
        mode_note,
        (0, 0, false),
        (Vec::new(), Vec::new(), Vec::new()),
    )
}

fn storage_tree_for_store(
    store: &spawn_postgres::PostgresStore,
    requested_project: Option<&str>,
    limit: usize,
) -> Result<Value, String> {
    let all_refs = ignore_missing_d6(store.list_refs(None))?;
    let log_projects = ignore_missing_d6(store.list_ref_log_projects())?;
    let mode_note = if !all_refs.is_empty() || !log_projects.is_empty() {
        "D6 persistent CAS Merkle tree and PostgreSQL ref ledger active."
    } else {
        "D6 storage mode active; no D6 snapshots or refs have been recorded yet."
    };
    let projects: Vec<String> = all_refs
        .iter()
        .map(|r| r.project.clone())
        .chain(log_projects)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let Some(project) = requested_project.map(str::to_string).or_else(|| {
        all_refs
            .iter()
            .map(|r| r.project.clone())
            .min()
            .or_else(|| projects.first().cloned())
    }) else {
        return Ok(empty_storage_tree_json(&projects, mode_note));
    };
    let mut project_refs: Vec<&spawn_postgres::RefRow> =
        all_refs.iter().filter(|r| r.project == project).collect();
    project_refs.sort_by(|a, b| {
        let a_main = classify_ref_kind(&a.name, a.kind) == StorageRefKind::Main;
        let b_main = classify_ref_kind(&b.name, b.kind) == StorageRefKind::Main;
        b_main.cmp(&a_main).then_with(|| a.name.cmp(&b.name))
    });
    let project_logs =
        ignore_missing_d6(store.list_ref_log_for_project(&project, STORAGE_REF_LOG_SCAN_MAX))?;
    let (nodes, truncated) =
        collect_project_snapshots(store, &project, &project_refs, &project_logs, limit)?;
    let mut refs_by_snap: HashMap<&str, Vec<Value>> = HashMap::new();
    for r in &project_refs {
        refs_by_snap
            .entry(r.snapshot.as_str())
            .or_default()
            .push(ref_badge_json(r));
    }
    let live_snapshots = nodes
        .iter()
        .filter(|r| r.state == spawn_postgres::SnapshotState::Live)
        .count();
    let node_values: Vec<Value> = nodes
        .iter()
        .map(|row| {
            let mut v = snapshot_base_json(row);
            v["refs"] = json!(refs_by_snap.remove(row.id.as_str()).unwrap_or_default());
            v
        })
        .collect();
    let ref_values: Vec<Value> = project_refs.iter().map(|r| ref_json(r)).collect();
    let history_values: Vec<Value> = project_logs
        .iter()
        .take(STORAGE_HISTORY_MAX)
        .map(ref_log_json)
        .collect();
    Ok(storage_tree_json(
        &projects,
        Some(&project),
        mode_note,
        (live_snapshots, project_logs.len(), truncated),
        (node_values, ref_values, history_values),
    ))
}

fn recovery_commands_for_snapshot(snap: &spawn_postgres::SnapshotRow) -> Vec<Value> {
    let short_id = short_snapshot_id(&snap.id);
    let (proj, git) = (shell_token(&snap.project), shell_token(&snap.git_oid));
    let bundle = shell_token(&format!("/tmp/spawn-verify-{short_id}.bundle"));
    let branch = shell_token(&format!("recover/{short_id}"));
    [
        (
            "inspect_source",
            "Inspect mission source",
            "Read-only inspection of the mission source and mirror state.",
            format!("spawn source show {proj} --json"),
            "read_only",
        ),
        (
            "verify_store",
            "Verify D6 workspace store",
            "Verify D6 CAS store, ref ledger, and .gc-fence via bundle roundtrip (run 'spawn storage reconcile --json' after PG restore; 'spawn storage gc --json' for CAS GC).",
            format!("spawn storage verify-bundle --bundle {bundle} --project {proj} --json"),
            "read_only",
        ),
        (
            "inspect_commit",
            "Inspect projected commit",
            "Show commit summary and touched paths for this snapshot's projected Git OID.",
            format!("git show --stat {git}"),
            "read_only",
        ),
        (
            "create_branch",
            "Create recovery branch",
            "Non-destructive branch at this point-in-time snapshot to test or cherry-pick forward.",
            format!("git checkout -b {branch} {git}"),
            "branch",
        ),
    ]
    .into_iter()
    .map(|(id, label, description, command, risk)| {
        json!({ "id": id, "label": label, "description": description, "command": command, "risk": risk })
    })
    .collect()
}

fn snapshot_ancestors(
    store: &spawn_postgres::PostgresStore,
    root: &spawn_postgres::SnapshotRow,
    known: &HashMap<&str, &spawn_postgres::SnapshotRow>,
) -> Result<Vec<Value>, String> {
    let mut ancestors = Vec::new();
    let mut visited = std::collections::HashSet::from([root.id.clone()]);
    let mut level: Vec<(String, usize)> = Vec::new();
    for parent in &root.parents {
        if visited.insert(parent.clone()) {
            level.push((parent.clone(), 1));
        }
    }
    while !level.is_empty() {
        let missing: Vec<String> = level
            .iter()
            .filter(|(id, _)| !known.contains_key(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        let fetched: HashMap<String, spawn_postgres::SnapshotRow> = if missing.is_empty() {
            HashMap::new()
        } else {
            ignore_missing_d6(store.snapshots_by_ids(&missing))?
                .into_iter()
                .map(|r| (r.id.clone(), r))
                .collect()
        };
        let mut next_level = Vec::new();
        for (id, depth) in level {
            let Some(row) = known.get(id.as_str()).copied().or_else(|| fetched.get(&id)) else {
                continue;
            };
            let mut entry = snapshot_base_json(row);
            entry["depth"] = json!(depth);
            ancestors.push(entry);
            if depth < SNAPSHOT_ANCESTOR_MAX_DEPTH && ancestors.len() < SNAPSHOT_CHILDREN_SCAN_MAX {
                for next_parent in &row.parents {
                    if visited.insert(next_parent.clone()) {
                        next_level.push((next_parent.clone(), depth + 1));
                    }
                }
            }
        }
        level = next_level;
    }
    Ok(ancestors)
}

fn storage_snapshot_for_store(
    store: &spawn_postgres::PostgresStore,
    lookup: &SnapshotLookup,
) -> Result<Option<Value>, String> {
    let Some(snap) = get_snapshot_safe(store, lookup)? else {
        return Ok(None);
    };
    let project_refs = ignore_missing_d6(store.list_refs(Some(&snap.project)))?;
    let project_logs =
        ignore_missing_d6(store.list_ref_log_for_project(&snap.project, STORAGE_REF_LOG_SCAN_MAX))?;
    let ref_refs: Vec<&spawn_postgres::RefRow> = project_refs.iter().collect();
    let (project_nodes, _) = collect_project_snapshots(
        store,
        &snap.project,
        &ref_refs,
        &project_logs,
        SNAPSHOT_CHILDREN_SCAN_MAX,
    )?;
    let mut known: HashMap<&str, &spawn_postgres::SnapshotRow> = project_nodes
        .iter()
        .map(|row| (row.id.as_str(), row))
        .collect();
    known.entry(snap.id.as_str()).or_insert(&snap);
    let attached_refs: Vec<Value> = project_refs
        .iter()
        .filter(|r| r.snapshot == snap.id)
        .map(ref_badge_json)
        .collect();
    let children: Vec<Value> = project_nodes
        .iter()
        .filter(|c| c.parents.iter().any(|p| p == &snap.id))
        .map(snapshot_base_json)
        .collect();
    let scoped_history: Vec<Value> = project_logs
        .iter()
        .filter(|l| {
            l.new_snapshot == snap.id || l.old_snapshot.as_deref() == Some(snap.id.as_str())
        })
        .take(50)
        .map(ref_log_json)
        .collect();
    let mut snap_val = snapshot_base_json(&snap);
    snap_val["project"] = json!(snap.project);
    Ok(Some(json!({
        "snapshot": snap_val, "refs": attached_refs,
        "ancestors": snapshot_ancestors(store, &snap, &known)?, "children": children,
        "history": scoped_history, "recovery_commands": recovery_commands_for_snapshot(&snap),
    })))
}

pub(in crate::serve) fn open_optional_store() -> Result<Option<PooledStore>, String> {
    let (empty, has_ctx) = READER_CONTEXT.with(|cell| match cell.borrow().as_ref() {
        Some(ReaderContext::Pooled { .. }) => (false, true),
        #[cfg(test)]
        Some(ReaderContext::UrlOverride(url)) => (url.trim().is_empty(), true),
        None => (false, false),
    });
    if empty
        || (!has_ctx
            && env_value("SPAWN_SERVE_DATABASE_URL").is_none()
            && env_value("SPAWN_DATABASE_URL").is_none())
    {
        return Ok(None);
    }
    open_store().map(Some)
}

pub(in crate::serve) fn storage_tree_answer(query: &str) -> answers::Answer {
    let read = (|| -> Result<Value, String> {
        let (project, limit) = parse_storage_tree_query(query)?;
        match open_optional_store()? {
            None => Ok(empty_storage_tree_json(
                &[],
                "SPAWN_DATABASE_URL is not configured; D6 snapshot ledger is unavailable.",
            )),
            Some(store) => storage_tree_for_store(&store, project.as_deref(), limit),
        }
    })();
    answers::answer("/api/storage/tree", read, BAD_REQUEST)
}

pub(in crate::serve) fn storage_snapshot_answer(raw_id: &str) -> answers::Answer {
    let read = (|| -> Result<(SnapshotLookup, Option<Value>), String> {
        let lookup = parse_snapshot_lookup(raw_id)?;
        let found = match open_optional_store()? {
            None => None,
            Some(store) => storage_snapshot_for_store(&store, &lookup)?,
        };
        Ok((lookup, found))
    })();
    match read {
        Ok((_, Some(value))) => answers::answer("/api/storage/snapshot/*", Ok(value), BAD_REQUEST),
        Ok((lookup, None)) => answers::Answer::new(
            404,
            json!({
                "error": format!("snapshot not found: {}", lookup.as_str()),
                "code": "snapshot_not_found",
            })
            .to_string(),
            None,
        ),
        Err(error) => answers::answer("/api/storage/snapshot/*", Err(error), BAD_REQUEST),
    }
}

fn with_last_gates(board: &mut Value, gates: &Value) {
    for_each_board_task(board, |task| {
        let gate = task["id"]
            .as_i64()
            .and_then(|id| gates.get(id.to_string()))
            .cloned()
            .unwrap_or(Value::Null);
        set_field(task, "last_gate", gate);
    });
}

fn with_task_liveness(board: &mut Value, now_ms: i64) {
    set_field(board, "generated_at_ms", json!(now_ms));
    for mission in board
        .get_mut("missions")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let gated = mission.get("gate").is_some_and(|g| !g.is_null());
        for task in mission
            .get_mut("tasks")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let fallback_ts = task
                .get("stages")
                .and_then(Value::as_array)
                .and_then(|s| {
                    s.iter()
                        .filter_map(|x| x.get("at_ms").and_then(Value::as_i64))
                        .max()
                })
                .or_else(|| task.get("updated_at_ms").and_then(Value::as_i64))
                .or_else(|| task.get("created_at_ms").and_then(Value::as_i64));
            let state = task
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (last_event_at_ms, silence_ms, liveness_state) = match state {
                "delivered" => {
                    let act = task.get("activity");
                    let engine_at_ms = act.and_then(|a| a.get("at_ms")).and_then(Value::as_i64);
                    let since_ms = act.and_then(|a| a.get("since_ms")).and_then(Value::as_i64);
                    let last = engine_at_ms.or(since_ms).or(fallback_ts);
                    let silence = last.map(|ts| now_ms.saturating_sub(ts).max(0));
                    let liveness = if engine_at_ms.is_none()
                        || silence.is_some_and(|ms| ms >= LIVENESS_TASK_QUIET_MS)
                    {
                        "briefed_quiet"
                    } else {
                        "active_working"
                    };
                    (last, silence, liveness)
                }
                "reported" | "revise" | "landing" => (fallback_ts, None, "waiting_review"),
                "accepted" => (
                    fallback_ts,
                    None,
                    if gated { "waiting_review" } else { "terminal" },
                ),
                "landed" | "cancelled" => (fallback_ts, None, "terminal"),
                _ => (fallback_ts, None, "briefed_quiet"),
            };
            if let Some(fields) = task.as_object_mut() {
                fields.insert("last_event_at_ms".to_string(), json!(last_event_at_ms));
                fields.insert("silence_ms".to_string(), json!(silence_ms));
                fields.insert("liveness_state".to_string(), json!(liveness_state));
            }
        }
    }
}

fn with_activity(board: &mut Value, activity: &Value) {
    for_each_board_task(board, |task| {
        let delivered = task["state"] == "delivered";
        let found = task["id"]
            .as_i64()
            .and_then(|id| activity.get(id.to_string()))
            .filter(|_| delivered)
            .cloned()
            .unwrap_or(Value::Null);
        set_field(task, "activity", found);
    });
}

fn with_task_jobs(board: &mut Value, rows: &Value) {
    let mut jobs: std::collections::BTreeMap<i64, Value> = std::collections::BTreeMap::new();
    for row in rows.as_array().into_iter().flatten() {
        let (Some(task), Some(fields)) = (row.get("task").and_then(Value::as_i64), row.as_object())
        else {
            continue;
        };
        let mut job = fields.clone();
        job.remove("task");
        let kind = job
            .remove("kind")
            .and_then(|k| k.as_str().map(str::to_string));
        let entry = jobs
            .entry(task)
            .or_insert_with(|| json!({"agent": null, "gate": null}));
        if let Some(kind) = kind {
            set_field(entry, &kind, Value::Object(job));
        }
    }
    for_each_board_task(board, |task| {
        let remote = task["id"]
            .as_i64()
            .and_then(|id| jobs.get(&id).cloned())
            .unwrap_or(Value::Null);
        set_field(task, "remote", remote);
    });
}

fn rsi_overview() -> Result<Value, String> {
    let store = open_store()?;
    let mut missions = objective_missions(&store)?;
    labels::label_rsi(&mut missions);
    answers::slim_rsi(&mut missions);
    Ok(json!({ "generated_at_ms": now_ms(), "halt_after": HALT_AFTER, "missions": missions }))
}

pub(crate) fn objective_missions(
    store: &spawn_postgres::PostgresStore,
) -> Result<Vec<Value>, String> {
    let mut missions = with_backlogs(store, store.objective_missions().map_err(err)?)?;
    for mission in &mut missions {
        if let Some(fields) = mission.as_object_mut() {
            fields.remove("feature_map_live");
        }
    }
    Ok(missions)
}

pub(crate) fn feature_missions_for(
    store: &spawn_postgres::PostgresStore,
    mission: Option<i64>,
) -> Result<Vec<Value>, String> {
    with_backlogs(store, store.feature_missions_for(mission).map_err(err)?)
}

fn with_backlogs(
    store: &spawn_postgres::PostgresStore,
    missions: Value,
) -> Result<Vec<Value>, String> {
    let Value::Array(missions) = missions else {
        return Ok(Vec::new());
    };
    let ids: Vec<i64> = missions.iter().filter_map(|m| m["id"].as_i64()).collect();
    let live = if ids.is_empty() {
        json!({})
    } else {
        store.feature_map_rows_for(&ids).map_err(err)?
    };
    let outcome_ids: Vec<i64> = missions
        .iter()
        .filter(|m| !m["objectives"].is_null())
        .filter_map(|m| m["id"].as_i64())
        .collect();
    let mut outcomes = if outcome_ids.is_empty() {
        json!({})
    } else {
        store.objective_outcomes_for(&outcome_ids).map_err(err)?
    };
    missions
        .into_iter()
        .map(|mut mission| {
            mission["feature_map_live"] = live[mission["id"].to_string()].clone();
            if mission["objectives"].is_null() {
                return Ok(mission);
            }
            if let Some(id) = mission["id"].as_i64() {
                let rows = outcomes
                    .as_object_mut()
                    .and_then(|map| map.remove(&id.to_string()))
                    .unwrap_or_else(|| json!([]));
                set_field(&mut mission, "outcomes", rows);
            }
            Ok(with_objectives(mission))
        })
        .collect()
}

fn task_in_flight(task: &Value, gated: bool) -> bool {
    match task["state"].as_str() {
        Some("landed" | "cancelled") | None => false,
        Some("accepted") => gated,
        Some(_) => true,
    }
}

fn resolve_mission_backlog(
    mission: &Value,
    path: &str,
) -> (
    Vec<Task>,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
) {
    if !Path::new(path).is_absolute() {
        let snapshot = &mission["feature_map_live"]["backlog"];
        return match load_mission_backlog(mission, snapshot, path, None) {
            Ok(objectives) => (objectives, Some(path.to_string()), None, false, None),
            Err(error) => (Vec::new(), Some(path.to_string()), Some(error), false, None),
        };
    }
    resolve_mission_backlog_with(
        mission,
        path,
        crate::config::canonical_spawn_mission_repo().as_deref(),
        crate::config::spawn_backlog_fallback(),
    )
}

fn resolve_mission_backlog_with(
    mission: &Value,
    path: &str,
    canonical_spawn_repo: Option<&Path>,
    fallback_dir: Option<PathBuf>,
) -> (
    Vec<Task>,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
) {
    match load_backlog(Path::new(path)) {
        Ok(objectives) => (objectives, Some(path.to_string()), None, false, None),
        Err(error) => {
            if std::fs::symlink_metadata(path).is_err()
                && feature_map::is_spawn_repo_mission_with(mission, canonical_spawn_repo)
                && let Some(dir) = fallback_dir
                && let Ok(objectives) = load_backlog(&dir)
            {
                return (
                    objectives,
                    Some(dir.display().to_string()),
                    None,
                    true,
                    Some(path.to_string()),
                );
            }
            (Vec::new(), Some(path.to_string()), Some(error), false, None)
        }
    }
}

fn load_mission_backlog(
    mission: &Value,
    snapshot: &Value,
    path: &str,
    root: Option<&Path>,
) -> Result<Vec<Task>, String> {
    let from_snapshot = || crate::objectives::tasks_from_snapshot(snapshot, path);
    let at = BacklogAt::of(path, mission_source(mission), root);
    if let Ok(BacklogAt::Mirror { mirror, .. }) = &at
        && !mirror.join("HEAD").is_file()
        && let Some(tasks) = from_snapshot()
    {
        return tasks;
    }
    at.and_then(|at| at.load())
        .or_else(|error| match from_snapshot() {
            Some(Ok(tasks)) => Ok(tasks),
            _ => Err(error),
        })
}

fn mission_source(mission: &Value) -> Option<&str> {
    mission["sources"]
        .as_array()
        .and_then(|s| s.first())
        .and_then(Value::as_str)
}

fn backlog_mirror(mission: &Value, backlog: &str) -> Option<String> {
    match BacklogAt::of(backlog, mission_source(mission), None) {
        Ok(BacklogAt::Mirror { mirror, .. }) => Some(mirror.display().to_string()),
        Ok(BacklogAt::Disk(_)) | Err(_) => None,
    }
}

pub(crate) fn with_objectives(mut mission: Value) -> Value {
    fn find_obj(rows: &[Value], id: u32) -> Option<&Value> {
        rows.iter()
            .find(|r| r["objective"].as_u64() == Some(u64::from(id)))
    }
    let configured_backlog = mission
        .pointer("/objectives/backlog")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mirror = configured_backlog
        .as_deref()
        .and_then(|b| backlog_mirror(&mission, b));
    let features_file = mission
        .pointer("/objectives/features")
        .and_then(Value::as_str)
        .map(str::to_string);
    let (objectives, backlog, error, backlog_fallback, backlog_configured_path) =
        match &configured_backlog {
            Some(path) => resolve_mission_backlog(&mission, path),
            None => (
                Vec::new(),
                None,
                Some("the mission names no backlog".to_string()),
                false,
                None,
            ),
        };
    let tasks = mission
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let (solved, outcomes) = match mission.as_object_mut() {
        Some(f) => (f.remove("solved_on_base"), f.remove("outcomes")),
        None => (None, None),
    };
    let solved: Vec<Value> = solved
        .and_then(|s| s.as_array().cloned())
        .unwrap_or_default();
    let outcomes: Vec<Outcome> = outcomes
        .and_then(|o| serde_json::from_value(o).ok())
        .unwrap_or_default();
    let retired: Vec<Value> = mission
        .get("retired")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rows: Vec<Value> = objectives
        .iter()
        .map(|obj| {
            retired_row(
                objective_json(obj, &tasks, find_obj(&solved, obj.id)),
                find_obj(&retired, obj.id),
            )
        })
        .collect();
    let closed = Closed {
        solved: &solved,
        retired: &retired,
    };
    let next = next_objective(&mission, &objectives, &tasks, &closed, &outcomes);
    if let Some(fields) = mission.as_object_mut() {
        fields.insert("backlog".to_string(), json!(backlog));
        fields.insert("backlog_error".to_string(), json!(error));
        if backlog_fallback {
            fields.insert("backlog_fallback".to_string(), json!(true));
            fields.insert(
                "backlog_configured_path".to_string(),
                json!(backlog_configured_path),
            );
        }
        fields.insert("features_file".to_string(), json!(features_file));
        if let Some(mirror) = mirror {
            fields.insert("backlog_mirror".to_string(), json!(mirror));
        }
        fields.insert("next_objective".to_string(), json!(next));
        fields.insert("objectives".to_string(), Value::Array(rows));
    }
    mission
}

fn retired_row(mut row: Value, retired: Option<&Value>) -> Value {
    if let Some(fields) = row.as_object_mut() {
        if retired.is_some() {
            fields.insert("status".to_string(), json!("retired"));
        }
        fields.insert("retired".to_string(), json!(retired));
    }
    row
}

struct Closed<'a> {
    solved: &'a [Value],
    retired: &'a [Value],
}

fn next_objective(
    mission: &Value,
    objectives: &[Task],
    tasks: &[Value],
    closed: &Closed<'_>,
    outcomes: &[Outcome],
) -> Option<u32> {
    let mut landed: Vec<&Value> = tasks.iter().filter(|t| t["state"] == "landed").collect();
    landed.sort_by_key(|t| std::cmp::Reverse((t["updated_at_ms"].as_i64(), t["id"].as_i64())));
    let to_landing = |r: &Value, metric, retired| {
        Some(Landing {
            objective: u32::try_from(r["objective"].as_u64()?).ok()?,
            metric,
            retired,
        })
    };
    let landings: Vec<Landing> = landed
        .iter()
        .filter_map(|t| to_landing(t, t["metric"].as_str().map(str::to_string), false))
        .chain(
            closed
                .solved
                .iter()
                .filter_map(|r| to_landing(r, None, false)),
        )
        .chain(
            closed
                .retired
                .iter()
                .filter_map(|r| to_landing(r, None, true)),
        )
        .collect();
    let gated = !mission["gate"].is_null();
    let in_flight: BTreeSet<u32> = tasks
        .iter()
        .filter(|t| task_in_flight(t, gated))
        .filter_map(|t| u32::try_from(t["objective"].as_u64()?).ok())
        .collect();
    let configured_ms = mission["configured_ms"].as_i64();
    let held: BTreeSet<u32> = overruns(outcomes)
        .iter()
        .filter(|(_, o)| holds(o, configured_ms))
        .map(|(obj, _)| *obj)
        .collect();
    let priority_scores =
        crate::objectives::priority_score_map(mission["sources"][0].as_str(), None);
    choose_prioritized(
        objectives,
        &landings,
        &in_flight,
        &attempts(outcomes),
        &held,
        &priority_scores,
        1,
    )
    .first()
    .map(|t| t.id)
}

fn objective_json(objective: &Task, tasks: &[Value], solved: Option<&Value>) -> Value {
    let mine: Vec<&Value> = tasks
        .iter()
        .filter(|t| t["objective"].as_u64() == Some(u64::from(objective.id)))
        .collect();
    let mut landed: Vec<&Value> = mine
        .iter()
        .copied()
        .filter(|t| t["state"] == "landed")
        .collect();
    landed.sort_by_key(|t| std::cmp::Reverse((t["updated_at_ms"].as_i64(), t["id"].as_i64())));
    let landings: Vec<Landing> = landed
        .iter()
        .map(|t| Landing {
            objective: objective.id,
            metric: t["metric"].as_str().map(str::to_string),
            retired: false,
        })
        .collect();
    let current = landed_value(objective, &landings);
    let status = if objective.owner_judged {
        "owner"
    } else if objective.kind.is_recurring() {
        if current.is_some_and(|v| objective.meets(v)) {
            "met"
        } else {
            "open"
        }
    } else if landed.is_empty() && solved.is_none() {
        "open"
    } else {
        "solved"
    };
    let history: Vec<Value> = landed
        .iter()
        .rev()
        .map(|task| {
            let line = task["metric"].as_str();
            let metric = line.and_then(|line| {
                let mut metrics = metric_lines(line);
                match objective.kind.metric() {
                    Some(name) => metrics.into_iter().find(|m| m.name == name),
                    None => metrics.pop(),
                }
            });
            json!({
                "task": task["id"], "at_ms": task["updated_at_ms"], "metric": line,
                "baseline": metric.as_ref().and_then(|m| m.baseline),
                "candidate": metric.as_ref().and_then(|m| m.candidate),
            })
        })
        .collect();
    json!({
        "id": objective.id, "title": objective.title, "prompt": objective.prompt,
        "recurring": objective.kind.is_recurring(), "metric": objective.kind.metric(),
        "unit": objective.unit,
        "direction": objective.kind.direction().map_or("lower", Direction::word),
        "target": objective.kind.target(), "feature": objective.feature,
        "adt_contract": objective.adt_contract, "owner_judged": objective.owner_judged,
        "status": status, "current": current,
        "tasks": mine.iter().map(|t| t["id"].clone()).collect::<Vec<_>>(),
        "landings": history,
        "solved_on_base": solved.map(|r| json!({
            "event": r["event"], "task": r["task"], "base": r["base"], "at_ms": r["at_ms"],
        })),
    })
}

fn rsi_summary(mission: &Value) -> Value {
    let objectives = mission["objectives"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let count = |status: &str| objectives.iter().filter(|o| o["status"] == status).count();
    let gated = !mission["gate"].is_null();
    let open_task = mission["tasks"].as_array().and_then(|tasks| {
        tasks.iter().find(|t| task_in_flight(t, gated)).map(|t| {
            let last_verdict = t["gates"]
                .as_array()
                .and_then(|g| g.last())
                .map(|g| g["verdict"].clone());
            json!({
                "id": t["id"], "state": t["state"], "objective": t["objective"],
                "revisions": t["revisions"], "session_id": t["session_id"],
                "last_verdict": last_verdict,
            })
        })
    });
    json!({
        "mission": mission["id"], "halted": mission["halted"], "baseline": mission["baseline"],
        "resident": mission["resident"], "next_objective": mission["next_objective"],
        "open_task": open_task,
        "objectives": {
            "open": count("open"), "solved": count("solved"),
            "met": count("met"), "owner_judged": count("owner"),
        },
    })
}

fn rsi_task(task: &str) -> Result<Value, String> {
    load_task(task, spawn_postgres::PostgresStore::objective_task)
}

fn rsi_objective(rest: &str) -> Result<Value, String> {
    let bad = || format!("{BAD_REQUEST}bad objective {rest}");
    let (mission, objective) = rest.split_once('/').ok_or_else(bad)?;
    let mission: i64 = mission.parse().map_err(|_| bad())?;
    let objective: u32 = objective.parse().map_err(|_| bad())?;
    let store = open_store()?;
    let missions = store.objective_missions().map_err(err)?;
    let live = store.feature_map_rows().map_err(err)?;
    objective_prompt(&missions, &live, mission, objective)
}

fn objective_prompt(
    missions: &Value,
    live: &Value,
    mission: i64,
    objective: u32,
) -> Result<Value, String> {
    let row = missions
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["id"].as_i64() == Some(mission))
        .ok_or_else(|| format!("mission {mission} is not an open objective mission"))?;
    let backlog = row
        .pointer("/objectives/backlog")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("mission {mission} names no backlog"))?;
    let found = load_mission_backlog(row, &live[mission.to_string()]["backlog"], backlog, None)?
        .into_iter()
        .find(|t| t.id == objective)
        .ok_or_else(|| format!("objective {objective} is not in mission {mission}'s backlog"))?;
    Ok(json!({
        "mission": mission, "id": found.id, "title": found.title,
        "prompt_bytes": found.prompt.len(), "prompt": found.prompt,
    }))
}

fn rsi_pane_with_bridge(
    query: &str,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<Value, String> {
    let wanted = parameter(query, "mission")
        .map(|t| {
            t.parse::<i64>()
                .map_err(|_| format!("{BAD_REQUEST}bad mission {t}"))
        })
        .transpose()?;
    let store = open_store()?;
    let missions = store.objective_missions().map_err(err)?;
    let resident = missions
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| wanted.is_none_or(|id| m["id"].as_i64() == Some(id)))
        .and_then(|m| m.get("resident"))
        .filter(|r| r.is_object())
        .cloned();
    let Some(resident) = resident else {
        return Ok(
            json!({ "live": false, "terminal": null, "session_id": null, "captured_at_ms": now_ms(), "text": "" }),
        );
    };
    let session = resident["session_id"].as_str().unwrap_or_default();
    let mut body =
        attach::pane_with_bridge(session, resident["agent_id"].as_str(), gateway_bridge)?;
    body["session_id"] = json!(session);
    Ok(body)
}

fn live_managed_terminals_for_fleet(
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Vec<spawn_core::tui::DiscoveredTerminal> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(bridge) = gateway_bridge
        && let Ok(remote) = bridge.list_terminals(false, DiscoveryScope::SpawnManagedOnly)
    {
        for t in remote {
            if seen.insert(t.address.clone()) {
                out.push(t);
            }
        }
    }
    let discovery_env = crate::config::herdr_discovery_env();
    if let Ok(scope) = SocketScope::resolve(None, &discovery_env)
        && let Ok(local) =
            HerdrGlobalClient::discover_in_scope(&scope, false, DiscoveryScope::SpawnManagedOnly)
    {
        for t in local {
            if seen.insert(t.address.clone()) {
                out.push(t);
            }
        }
    }
    out
}

fn fleet_with_bridge(
    freshness: Freshness,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<Value, String> {
    let disk = host_disk(freshness)?;
    let backups = backups(freshness)?;
    let context = label_context(freshness)?;
    let storage = storage::report_for_fleet(now_ms())?;
    let store = open_store()?;
    let mut health = store.fleet_health().map_err(err)?;
    let until = health["generated_at_ms"].as_i64().unwrap_or_else(now_ms);
    if health["generated_at_ms"].is_null() {
        health["generated_at_ms"] = json!(until);
    }
    if let Some(posts) = crate::scorecard::interventions::queue_posts_between(
        until.saturating_sub(crate::scorecard::time::DAY_MS),
        until,
    ) {
        add_queue_posts(&mut health, posts.len());
    }
    health["disk"] = crate::disk::report(&disk);
    health["memory"] = crate::memory::report();
    health["storage"] = storage;
    health["backups"] = Value::clone(&backups);
    let host_env = store.host_envelope().unwrap_or(Value::Null);
    let open_waits = store.admission_open_waits().unwrap_or_else(|_| json!([]));
    health["envelope"] = crate::envelope::slice_report(&host_env);
    let mut agents = store.fleet_board().map_err(err)?;
    labels::label_fleet(&mut agents, &context);
    agent_status::with_status(&mut agents);
    agent_status::filter_synthetic_ghosts(&mut agents);
    crate::envelope::enrich_fleet(&mut agents, &host_env, &open_waits);
    let remote_agents = store.home_remote_agents().map_err(err)?;
    if let Some(rows) = agents.as_array_mut() {
        home::merge_remote_agents(rows, &remote_agents);
    }
    let mut nodes = merged_nodes(&store)?;
    let live_terminals = live_managed_terminals_for_fleet(gateway_bridge);
    home::project_node_guardians(&mut nodes, &mut agents, &live_terminals);
    Ok(json!({ "generated_at_ms": until, "agents": agents, "health": health, "nodes": nodes }))
}

const fn ttl_json(ttl: Duration) -> TtlCache<Value> {
    TtlCache::new(
        ttl,
        input_cache::KEPT_BYTES_MAX,
        input_cache::json_bytes_capped,
    )
}

static BACKUPS: TtlCache<Value> = ttl_json(BACKUPS_TTL);
static HOST_DISK: TtlCache<Value> = ttl_json(HOST_DISK_TTL);
static LABEL_FACTS: TtlCache<Value> = ttl_json(LABEL_FACTS_TTL);

fn host_disk(freshness: Freshness) -> Result<Arc<Value>, String> {
    HOST_DISK.get(freshness, || open_store()?.host_disk().map_err(err))
}

fn add_queue_posts(health: &mut Value, posts: usize) {
    let posts = i64::try_from(posts).unwrap_or(i64::MAX);
    let total = health["interventions_24h"]
        .as_i64()
        .unwrap_or(0)
        .saturating_add(posts);
    let agent_ms = health["agent_ms_24h"].as_i64().unwrap_or(0);
    health["interventions_24h"] = json!(total);
    health["queue_posts_24h"] = json!(posts);
    health["human_per_agent_hour"] =
        crate::scorecard::interventions::per_agent_hour(total, agent_ms);
}

fn backups(freshness: Freshness) -> Result<Arc<Value>, String> {
    BACKUPS.get(freshness, || open_store()?.newest_backups().map_err(err))
}

fn label_context(freshness: Freshness) -> Result<labels::Context, String> {
    let facts = LABEL_FACTS.get(freshness, || open_store()?.label_facts().map_err(err))?;
    Ok(labels::Context::from_board(&facts, &labels::Titles::new()))
}

fn session_list(id: &str, what: &str, query: &str) -> Result<Value, String> {
    let session = session_id(id)?;
    let limit = parameter(query, "limit")
        .and_then(|t| t.parse::<u32>().ok())
        .unwrap_or(50)
        .min(500);
    let store = open_store()?;
    match what {
        "judgements" => store.judgements_json(session.as_str(), limit).map_err(err),
        _ => store
            .commands_json(session.as_str(), limit, crate::config::message_taken_ms())
            .map_err(err),
    }
}

fn session(id: &str, query: &str) -> Result<Value, String> {
    let session = session_id(id)?;
    let after = parameter(query, "after")
        .and_then(|t| t.parse::<u64>().ok())
        .unwrap_or(0);
    let limit = parameter(query, "limit")
        .and_then(|t| t.parse::<usize>().ok())
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT);
    let store = open_store()?;
    let state = store.state(&session).map_err(err)?;
    let links = store.session_links(session.as_str()).map_err(err)?;
    let executions: Vec<Value> = store
        .executions(&session)
        .map_err(err)?
        .into_iter()
        .map(|r| {
            json!({
                "execution_id": r.execution_id.as_str(), "command_id": r.command_id.map(|id| id.0),
                "engine": r.engine, "started_at_ms": r.started_at.0,
                "ended_at_ms": r.ended_at.map(|t| t.0), "cause": r.cause,
                "exit_code": r.exit_code, "exit_reported": r.exit_reported,
                "duration_ms": r.duration_ms,
                "restart_of": links["restart_of"][r.execution_id.as_str()].clone(),
            })
        })
        .collect();
    let open_tools: Vec<Value> = store
        .open_tools(&session)
        .map_err(err)?
        .into_iter()
        .map(|t| {
            json!({
                "execution_id": t.execution_id.map(|id| id.as_str().to_string()),
                "tool_use_id": t.tool_use_id, "tool_name": t.tool_name,
                "session_seq": t.session_seq.0,
            })
        })
        .collect();
    let freshness = store.freshness(&session).map_err(err)?.map(|f| {
        json!({
            "last_session_seq": f.last_session_seq.0, "last_event_id": f.last_event_id.0,
            "last_event_at_ms": f.last_event_at.0, "event_count": f.event_count,
        })
    });
    let timeline: Vec<Value> = store
        .timeline(&session, SessionSeq(after), limit)
        .map_err(err)?
        .into_iter()
        .map(|e| {
            json!({
                "session_seq": e.session_seq.0, "event_id": e.event_id.0,
                "execution_id": e.execution_id.map(|id| id.as_str().to_string()),
                "source": e.source.as_str(), "event_name": e.event_name,
                "detail": e.detail, "recorded_at_ms": e.recorded_at.0,
            })
        })
        .collect();
    let supervisor_reply = if session.as_str() == crate::supervise::SUPERVISOR_SESSION {
        attention::supervisor_reply(&store)
    } else {
        None
    };
    Ok(json!({
        "session_id": session.as_str(),
        "supervisor_reply": supervisor_reply,
        "state": state.map(|s| json!({
            "agent_id": s.agent_id.as_str(), "observation": s.observation,
            "session_seq": s.session_seq.0, "recorded_at_ms": s.recorded_at.0,
        })),
        "executions": executions, "reassigned_to": links["reassigned_to"].clone(),
        "reassigned_from": links["reassigned_from"].clone(), "open_tools": open_tools,
        "freshness": freshness, "timeline": timeline,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogStart {
    After(u64),
    Since(i64),
}

fn log_window(query: &str) -> Result<(LogStart, usize), String> {
    let number = |name: &str| -> Result<Option<i64>, String> {
        parameter(query, name)
            .map(|text| {
                text.parse::<i64>()
                    .ok()
                    .filter(|v| *v >= 0)
                    .ok_or_else(|| format!("{BAD_REQUEST}bad {name} {text}"))
            })
            .transpose()
    };
    let since = match (number("since_ms")?, number("since")?) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "{BAD_REQUEST}since_ms or its alias since, not both"
            ));
        }
        (since_ms, since) => since_ms.or(since),
    };
    let start = match (number("after")?, since) {
        (Some(_), Some(_)) => return Err(format!("{BAD_REQUEST}after or since_ms, not both")),
        (_, Some(since)) => LogStart::Since(since),
        (after, None) => LogStart::After(after.unwrap_or(0).unsigned_abs()),
    };
    let limit = number("limit")?
        .map_or(DEFAULT_LIMIT, |l| usize::try_from(l).unwrap_or(MAX_LIMIT))
        .min(MAX_LIMIT);
    Ok((start, limit))
}

fn events(query: &str) -> Result<Value, String> {
    let (start, limit) = log_window(query)?;
    let store = open_store()?;
    let after = match start {
        LogStart::After(after) => GlobalPosition(after),
        LogStart::Since(since) => store
            .position_before(spawn_core::time::Timestamp(since))
            .map_err(err)?,
    };
    let entries = store.log_after(after, limit).map_err(err)?;
    let next = entries.last().map_or(after, |e| e.position);
    let events: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            json!({
                "id": e.position.0, "agent_id": e.agent_id, "session_id": e.session_id,
                "execution_id": e.execution_id, "source": e.source, "event_name": e.event_name,
                "detail": e.detail, "recorded_at_ms": e.recorded_at.0,
            })
        })
        .collect();
    Ok(json!({ "events": events, "next": next.0, "now_ms": now_ms() }))
}

fn decoded_param_raw(query: &str, name: &str) -> Result<Option<String>, String> {
    parameter(query, name)
        .map(|text| percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad {name} {text}")))
        .transpose()
}

fn decoded_param(query: &str, name: &str) -> Result<Option<String>, String> {
    Ok(decoded_param_raw(query, name)?.filter(|text| !text.is_empty()))
}

fn map_scorecard_failure(failure: crate::scorecard::Failure) -> String {
    match failure {
        crate::scorecard::Failure::Request(e) => format!("{BAD_REQUEST}{e}"),
        crate::scorecard::Failure::Record(e) => e,
    }
}

fn run_windowed_scorecard<W, S>(
    query: &str,
    window_of: impl FnOnce(
        Option<&str>,
        Option<&str>,
        &mut dyn FnMut() -> Result<i64, crate::scorecard::Failure>,
    ) -> Result<(W, S), crate::scorecard::Failure>,
    measure: impl FnOnce(
        &spawn_postgres::PostgresStore,
        W,
        S,
    ) -> Result<Value, crate::scorecard::Failure>,
) -> Result<Value, String> {
    let (window, until) = (
        decoded_param(query, "window")?,
        decoded_param(query, "until")?,
    );
    let mut store = None;
    let mut get_now = || {
        let opened = open_store().map_err(crate::scorecard::Failure::Record)?;
        let now = opened
            .database_now_ms()
            .map_err(|e| crate::scorecard::Failure::Record(e.to_string()))?;
        store = Some(opened);
        Ok(now)
    };
    let (name, span) = window_of(window.as_deref(), until.as_deref(), &mut get_now)
        .map_err(map_scorecard_failure)?;
    let store = match store {
        Some(store) => store,
        None => open_store()?,
    };
    measure(&store, name, span).map_err(map_scorecard_failure)
}

fn hardware_or_delivery_answer(path: &str, query: &str) -> answers::Answer {
    if path == "/api/hardware" {
        return hardware::hardware_answer(query);
    }
    delivery_outcome_answer(query)
}

pub(in crate::serve) fn delivery_outcome_answer(query: &str) -> answers::Answer {
    let q = crate::scorecard::Query {
        mission: parameter(query, "mission").map(str::to_string),
        since: parameter(query, "since").map(str::to_string),
        until: parameter(query, "until").map(str::to_string),
    };
    let read = crate::scorecard::validate_query(&q)
        .map_err(map_scorecard_failure)
        .and_then(|()| {
            let store = open_store()?;
            crate::scorecard::delivery::measure_json(&store, &q, false)
                .map_err(map_scorecard_failure)
        });
    answers::answer("/api/scorecard/delivery", read, BAD_REQUEST)
}

fn scorecard(query: &str) -> Result<Value, String> {
    let asked = crate::scorecard::Query {
        mission: decoded_param(query, "mission")?,
        since: decoded_param(query, "since")?,
        until: decoded_param(query, "until")?,
    };
    let store = open_store()?;
    let root = env_value("SPAWN_WORKSPACE_ROOT");
    crate::scorecard::measure_api(&store, root.as_deref().map(Path::new), &asked)
        .map_err(map_scorecard_failure)
}

fn scorecard_fleet(query: &str) -> Result<Value, String> {
    run_windowed_scorecard(
        query,
        |w, u, now| crate::scorecard::fleet::window_of(w, u, now),
        crate::scorecard::fleet::measure,
    )
}

fn interventions(query: &str) -> Result<Value, String> {
    run_windowed_scorecard(
        query,
        |w, u, now| crate::scorecard::interventions::window_of(w, u, now),
        crate::scorecard::interventions::measure,
    )
}

fn retain_active_alerts(value: &mut Value) {
    if let Some(rows) = value.as_array_mut() {
        rows.retain(|alert| {
            let cleared = alert.get("state").and_then(Value::as_str) == Some("cleared");
            let superseded = alert.get("superseded_by").is_some_and(|v| !v.is_null());
            !cleared && !superseded
        });
    }
}

fn alerts(query: &str) -> Result<Value, String> {
    let store = open_store()?;
    let since = alerts_since(query)?;
    if flag_param(query, "active") {
        let mut rows = crate::alerts::active_window(&store, since.as_deref())?;
        retain_active_alerts(&mut rows);
        return Ok(rows);
    }
    crate::alerts::window(&store, since.as_deref())
}

fn alerts_since(query: &str) -> Result<Option<String>, String> {
    match (
        decoded_param_raw(query, "since")?,
        decoded_param_raw(query, "window")?,
    ) {
        (Some(_), Some(_)) => Err(format!("{BAD_REQUEST}since or its alias window, not both")),
        (since, window) => Ok(since.or(window)),
    }
}

fn cost(query: &str) -> Result<Value, String> {
    let asked = decoded_param_raw(query, "window")?;
    let (name, length_ms) =
        crate::cost::window_of(asked.as_deref()).map_err(|e| format!("{BAD_REQUEST}{e}"))?;
    let recon_query = crate::cost::reconciliation_query(
        parameter(query, "allocation"),
        parameter(query, "mission"),
        parameter(query, "task"),
        parameter(query, "watermark_event_id"),
        parameter(query, "watermark_ms"),
    )
    .map_err(|e| format!("{BAD_REQUEST}{e}"))?;
    let store = open_store()?;
    let mut answer = crate::cost::window(&store, name, length_ms, &recon_query)?;
    label_cost_tasks(&store, &mut answer)?;
    Ok(answer)
}

fn label_cost_tasks(
    store: &spawn_postgres::PostgresStore,
    answer: &mut Value,
) -> Result<(), String> {
    let ids_of = |list: &str, field: &str| -> Vec<i64> {
        answer[list]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r[field].as_i64())
            .collect()
    };
    let facts = store
        .label_facts_of(&ids_of("tasks", "task"), &ids_of("missions", "mission"))
        .map_err(err)?;
    labels::label_cost(
        answer,
        &labels::Context::from_board(&facts, &labels::Titles::new()),
    );
    Ok(())
}

fn percent_decode_impl(text: &str, strict: bool) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let parsed = text
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            match parsed {
                Some(0) | None if strict => return None,
                Some(b) => {
                    out.push(b);
                    i += 3;
                    continue;
                }
                None => {}
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

pub(in crate::serve) fn percent_decode_strict(text: &str) -> Option<String> {
    percent_decode_impl(text, true)
}

fn percent_decoded(text: &str) -> Option<String> {
    percent_decode_impl(text, false)
}

fn parameter<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then_some(value)
    })
}

fn flag_param(query: &str, name: &str) -> bool {
    parameter(query, name).is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn metadata_ino(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

#[derive(Clone)]
struct CachedStaticAsset {
    len: u64,
    modified: Option<std::time::SystemTime>,
    ino: u64,
    etag: String,
    raw: Arc<[u8]>,
    gzip: Option<Arc<[u8]>>,
}

impl CachedStaticAsset {
    fn byte_size(&self) -> usize {
        self.raw
            .len()
            .saturating_add(self.gzip.as_ref().map_or(0, |gz| gz.len()))
    }
}

struct StaticAssetCache {
    max_entries: usize,
    max_entry_bytes: usize,
    max_total_bytes: usize,
    total_bytes: usize,
    order: VecDeque<PathBuf>,
    entries: HashMap<PathBuf, CachedStaticAsset>,
}

impl StaticAssetCache {
    fn new(max_entries: usize, max_entry_bytes: usize, max_total_bytes: usize) -> Self {
        Self {
            max_entries,
            max_entry_bytes,
            max_total_bytes,
            total_bytes: 0,
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    fn remove_entry(&mut self, path: &Path) {
        if let Some(prev) = self.entries.remove(path) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.byte_size());
            self.order.retain(|q| q != path);
        }
    }

    fn get_matching(
        &mut self,
        path: &Path,
        len: u64,
        modified: Option<std::time::SystemTime>,
        ino: u64,
    ) -> Option<CachedStaticAsset> {
        let matched = self.entries.get(path).map(|e| {
            (
                e.len == len && e.modified == modified && e.ino == ino,
                e.clone(),
            )
        });
        match matched {
            Some((true, hit)) => Some(hit),
            Some((false, _)) => {
                self.remove_entry(path);
                None
            }
            None => None,
        }
    }

    fn insert(&mut self, path: PathBuf, asset: CachedStaticAsset) {
        self.remove_entry(&path);
        let entry_bytes = asset.byte_size();
        if entry_bytes > self.max_entry_bytes || entry_bytes > self.max_total_bytes {
            return;
        }
        while !self.order.is_empty()
            && (self.order.len() >= self.max_entries
                || self.total_bytes.saturating_add(entry_bytes) > self.max_total_bytes)
        {
            if let Some(evicted) = self.order.pop_front()
                && let Some(removed) = self.entries.remove(&evicted)
            {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size());
            }
        }
        if self.order.len() < self.max_entries
            && self.total_bytes.saturating_add(entry_bytes) <= self.max_total_bytes
        {
            self.total_bytes += entry_bytes;
            self.order.push_back(path.clone());
            self.entries.insert(path, asset);
        }
    }
}

static STATIC_ASSET_CACHE: LazyLock<Mutex<StaticAssetCache>> = LazyLock::new(|| {
    Mutex::new(StaticAssetCache::new(
        STATIC_CACHE_MAX_ENTRIES,
        STATIC_CACHE_MAX_ENTRY_BYTES,
        STATIC_CACHE_MAX_TOTAL_BYTES,
    ))
});

fn load_static_asset(
    file: PathBuf,
    compressible: bool,
    cache: &Mutex<StaticAssetCache>,
) -> Option<CachedStaticAsset> {
    let meta = std::fs::metadata(&file).ok()?;
    if !meta.is_file() {
        return None;
    }
    let (len, modified, ino) = (meta.len(), meta.modified().ok(), metadata_ino(&meta));
    if let Some(hit) = lock(cache).get_matching(&file, len, modified, ino) {
        return Some(hit);
    }
    let bytes = std::fs::read(&file).ok()?;
    let etag = answers::file_etag(&bytes);
    let raw = Arc::<[u8]>::from(bytes);
    let gzip = compressible
        .then(|| gzip::compress_if_smaller(&raw).map(Arc::<[u8]>::from))
        .flatten();
    let asset = CachedStaticAsset {
        len,
        modified,
        ino,
        etag,
        raw,
        gzip,
    };
    lock(cache).insert(file, asset.clone());
    Some(asset)
}

fn respond_static<R: std::io::Read>(
    request: Request,
    mut resp: Response<R>,
    relative: &str,
    etag: &str,
    compressible: bool,
) -> Result<(), String> {
    resp.add_header(static_header("ETag", etag));
    resp.add_header(static_header(
        "Cache-Control",
        answers::file_cache_control(relative),
    ));
    resp.add_header(no_referrer());
    if compressible {
        resp.add_header(static_header("Vary", "Accept-Encoding"));
    }
    request.respond(resp).map_err(err)
}

fn static_file(request: Request, web: &Path, path: &str) -> Result<(), String> {
    let relative = match path {
        "/" => "index.html",
        other => other.trim_start_matches('/'),
    };
    let not_found = |req: Request| req.respond(Response::empty(404)).map_err(err);
    if relative.contains("..") {
        return not_found(request);
    }
    let canonical = match (
        std::fs::canonicalize(web.join(relative)),
        std::fs::canonicalize(web),
    ) {
        (Ok(file), Ok(root)) if file.starts_with(&root) => Some(file),
        _ => None,
    };
    let compressible = matches!(
        relative.rsplit('.').next(),
        Some("html" | "js" | "css" | "svg" | "json" | "webmanifest" | "wasm")
    );
    let Some(asset) =
        canonical.and_then(|file| load_static_asset(file, compressible, &STATIC_ASSET_CACHE))
    else {
        return not_found(request);
    };
    let accept_encoding = header(&request, "Accept-Encoding").map(str::to_string);
    if answers::not_modified(header(&request, "If-None-Match"), &asset.etag) {
        return respond_static(
            request,
            Response::empty(304),
            relative,
            &asset.etag,
            compressible,
        );
    }
    let response = if compressible
        && gzip::accepts_gzip(accept_encoding.as_deref())
        && let Some(ref compressed) = asset.gzip
    {
        Response::from_data(compressed.as_ref())
            .with_header(static_header("Content-Encoding", "gzip"))
    } else {
        Response::from_data(asset.raw.as_ref())
    }
    .with_header(static_header("Content-Type", content_type(relative)));
    respond_static(request, response, relative, &asset.etag, compressible)
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("webmanifest") => "application/manifest+json",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json; charset=utf-8",
        Some("woff2") => "font/woff2",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests;
