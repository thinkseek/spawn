//! HTTP API and static files for the observer UI: 37 GET route patterns
//! (`GET /api/stream` among them) and 14 POST routes. Eleven are a person's
//! writes through `spawn_human_*`; two are the feature registry's: scan and
//! file association ([`feature_scan_post`], [`feature_associate_post`]); one
//! is read-only side chat (`POST /api/sessions/<id>/side-chat`). `GET
//! /api/subscriptions` is strictly read-only runtime truth
//! ([`subscriptions::read`]). Every route is a row of [`ROUTES`], which
//! the router dispatches on; every route, with its method and CLI twin, is
//! listed in docs/api.md, and a test keeps the two equal. The 11 routes
//! issue 98 renamed answer under their old spellings too, 14 alias patterns
//! ([`ALIASES`]):
//! `handle()` rewrites a legacy path to its canonical one first, and the
//! answer adds `Link: <canonical>; rel="successor-version"` (only when the
//! path is safe in a header: [`linkable`]).
//!
//! Every read goes through the same store methods the CLI uses, as the
//! read-only `spawn_reader` login, so a defect in a read cannot change
//! state. An API path that reads answers 405 to any method but GET and HEAD.
//!
//! The first write is `POST /api/sessions/<id>/input` with `{"text": "...",
//! "key": "<idempotency key>"}` (the key may come in an `Idempotency-Key`
//! header instead): the input `spawn submit --principal human --agent <the
//! session's agent> --session <id> --key <key> --action
//! '{"type":"input","text":...}'` makes, with the same idempotency rule, so
//! a retried POST types once (the same session and text: a key another
//! session's input used, or other text, is 409 and nothing is made, GitHub
//! #16 item 8); like every person's input it waits for the session's turn.
//! It answers 202 with the command, which `/api/sessions/<id>/commands` then
//! follows. A session no agent has used is
//! 404; one that runs no execution (it never ran one, or its latest ended)
//! is 409 with the reason ("<session> runs no execution: an input needs a
//! running engine; resume the session"), and no command is made, so the
//! person learns at once that nothing would read it (objective 040; `spawn
//! submit` still records such an input, which the Bridge fails with the
//! same words). It runs as the `spawn_human`
//! login, whose rights are `spawn_human_input` and `spawn_human_key`
//! (crates/spawn-postgres/sql/schema.sql): it submits no other action, reads
//! nothing and appends no event. `{"probe": true}` in place of a text passes
//! every guard and writes nothing: the page asks it before it offers its
//! input box. The guards, in order: the read guard below (the clients that
//! may read may write, and no other); POST only, 405 otherwise; unless the
//! request carries the token, an `Origin` naming this server as the `Host`
//! does (a page on another site cannot make the owner's browser type), and,
//! when no token is set at all, a client socket the owner's uid holds (as
//! `SPAWN_SERVE_LOCAL_OPEN` checks: anyone on a token-less loopback server
//! reads, only the owner types); `Content-Type: application/json` (no form
//! a page may post without asking first), 415 otherwise; a body of at most
//! [`MAX_INPUT_BODY`] bytes, 413 otherwise; then a key and a text a person
//! types (not blank, at most [`MAX_INPUT_TEXT`] bytes, no control character
//! but tab and line ends), 400 otherwise.
//!
//! The second write is `POST /api/sessions/<id>/key` with `{"name":
//! "escape", "key": "<idempotency key>"}` (backlog P1): the key command
//! `spawn submit --principal human ... --action '{"type":"key","key":...}'`
//! makes, through `spawn_human_key`, with the same guards and idempotency
//! rule. The name is one of escape, up, down, left, right, enter, y, n,
//! digit1, digit2, digit3 (the bare `1` to `3` name the digits too; issue
//! #91) (400 otherwise). A key is its own action, never text, and does not wait for
//! the turn: the Bridge sends it at once. A session no agent has used is
//! 404; one that runs no execution is 409 with the reason, and so is an
//! idempotency key another request used; no command is made.
//!
//! A person may also restart or reassign a stalled worker from its agent
//! page: `POST /api/sessions/<id>/restart` and `POST
//! /api/sessions/<id>/reassign` with `{"reason": "...", "key": "<idempotency key>"}`
//! (the key may come in an `Idempotency-Key` header; optional reason of at
//! most [`MAX_REASON`] bytes, no control character), through `spawn_human_task`
//! (the `spawn_human` login's third function), with the input's guards. The
//! session's delivered task is restarted (`task.restarted`, the dispatcher
//! stops the running execution and resumes its native session) or reassigned
//! (cancelled and assigned again to a fresh worker whose branch starts from
//! the old one's last checkpoint), `by` `human`. It answers 202 with
//! `{"task", "session_id", "agent_id", "principal": "human"}`, the task and
//! the worker that now carry the work, or 409 `{"error", "refused"}` when
//! its task cannot be moved now (`refused` `not_movable`) or the
//! key was another move's (`key_used`), and nothing is recorded. `GET
//! /api/sessions/<id>` links old and new: each execution's `restart_of` (the
//! execution of the same session a restart's resume replaced, else null),
//! and the session's `reassigned_to` and `reassigned_from` (`{"task",
//! "session_id"}` or null).
//!
//! A person may also resume a halted mission from Needs you (objective
//! 051): `POST /api/missions/<id>/resume` with `{"halt": <event>, "key":
//! "<idempotency key>"}` (the key may come in an `Idempotency-Key` header),
//! with the input's guards in the same order, `{"probe": true}` passing them
//! and writing nothing (200). It runs through `spawn_human_resume`, the
//! `spawn_human` login's fourth function, which records the owner's
//! `mission.resumed` with `by` from its own `spawn_principal()` (`human`,
//! never from here) and the `halt` it resumes; serve never writes it as the
//! owner. The halt is the mission's `mission.halted` event the page showed
//! (`/api/missions`' `halt.event`): it answers 202 `{"event": <the
//! mission.resumed record>}` for the halt the mission is in, the same event
//! for the same key again, and 409 with the reason, recording nothing, when
//! the mission is not halted or is halted on another halt (a page not
//! refreshed since); 404 for no such mission; 400 without a key or a halt.
//!
//! A person may also hold a mission (objective 099):
//! `POST /api/missions/<id>/pause` with `{"reason": "..."}` or no body, through
//! `spawn_human_pause`. It answers 202 `{ok: true, mission, event, reason,
//! principal}` for the `mission.paused` record, 409 with the reason when the
//! mission is closed or already paused (recording nothing), and 404 for no
//! such mission.
//!
//! Master Control (issue #91 P1a): `POST /api/master/message` with
//! `{"text": "...", "mode": "auto" | "steer" | "queue" | "restart", "key":
//! "<idempotency key>"}` (the key may come in an `Idempotency-Key` header;
//! the mode is `auto` when left out), or `{"probe": true}`, with the
//! input's guards in its order, writes to the supervisor through
//! `spawn_human_master_message`, one of the `spawn_human` login's functions.
//! It never answers 409 for a supervisor that runs no execution: it wakes
//! it first (a resume when a native session is bound, else a start; none
//! when one is already in flight) and the input follows; `steer` presses
//! Esc into a running turn first, `restart` stops a running supervisor
//! first. 202 `{command_id, wake_command_id, stop_command_id,
//! steer_command_id, session_id, mode, principal, woke, replayed}`; a
//! retried POST makes nothing; 409 only for a key another request used. An
//! optional `"context"` names the page anchor the message is about
//! (`{"kind": "feature" | "mission" | "friction" | "alert", ...}`): the server
//! prepends one deterministic `[context: ...]` line to the text, and a probe
//! (which writes nothing) carries none.
//!
//! Approvals ([`approvals`]): `GET /api/approvals` lists the permission
//! and selection prompts the live panes show, found by fixed text rules (no
//! agent protocol), and `POST /api/approvals/<session_id>/act` answers one with
//! named keys or a text through `spawn_human_key` and `spawn_human_input`,
//! with the input's guards. `GET /api/context/digest` ([`digest`]) is the
//! fleet in one small answer with a bounded Markdown block. `GET
//! /api/stream` ([`stream`]) is the log as Server-Sent Events, on slots of
//! its own beside [`MAX_IN_FLIGHT`], fed by one `LISTEN spawn_events`
//! listener, with `Last-Event-ID` / `?after=` catch-up. `serve` accepts
//! its clients itself and relays them to tiny_http through one thread
//! ([`transport`]), so a stream's deadline ends its connection, and a
//! client's address is its own socket's. Each node
//! of `/api/nodes` carries its `power` and the low-battery soft drain
//! (`low_battery_drain`, `effective_drained`, `schedulable`).
//!
//! Reading is still worth guarding: `/api/sessions/<id>/pane` shows any live pane.
//! `serve` binds 127.0.0.1 unless told otherwise, and on any other address
//! it refuses to start without `SPAWN_SERVE_TOKEN`. With a token set, every
//! API request must carry it (`Authorization: Bearer <token>` or
//! `?token=<token>`), except, with `SPAWN_SERVE_LOCAL_OPEN=1`, from a loopback
//! client that runs as the owner's uid (Linux: the uid of its socket in
//! `/proc/net/tcp{,6}`; without `/proc`, no client is exempt), and, with
//! `SPAWN_SERVE_OPEN_NETWORKS` (comma-separated CIDRs, e.g. the owner's
//! intranet `192.168.31.0/24`), from a client inside one of them that names
//! this server by an IP address inside one of them (an IP literal `Host`:
//! a page that rebinds its own name sends its name, so it reads nothing).
//! Off by default.
//! `Authorization: Bearer` takes precedence over `?token=` (no fallback when
//! the header fails verification). An explicitly presented invalid or expired
//! credential always fails closed with `401` (including on loopback,
//! `SPAWN_SERVE_OPEN_NETWORKS`, or when `SPAWN_SERVE_TOKEN` is unset) and never
//! falls back to `LocalOwner`. Read-only `sv1` viewer tokens
//! (`spawn serve viewer-token`, default `2h`, max `24h` enforced at minting;
//! rotate `SPAWN_SERVE_TOKEN` to revoke all viewer tokens) allow `GET`/`HEAD`
//! across every read endpoint including `/api/sessions/<id>/pane`, answer `403`
//! on mutations, and close established `/api/stream` connections at expiry.
//! An API read served without the token (no token set, or the local-open
//! exemption) also needs a `Host` naming this server (127.0.0.1, localhost,
//! [::1] or the bound address, with its port) and no cross-origin `Origin`:
//! a page that rebinds its own name to 127.0.0.1, or a proxy on this machine
//! that forwards another name here, reads nothing without the token.
//! The built UI's static files are served without it:
//! they are the public build and hold no data, and a browser fetches them
//! without headers.
//!
//! How a read is sent (validators and 304, the boards' answers shared for a
//! second among the pages that poll, the lists' first lines) is
//! [`answers`]'s.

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
mod device_auth;
mod digest;
mod drain;
pub(crate) mod feature_map;
mod gzip;
mod hardware;
mod hardware_extra;
mod home;
mod host_pressure;
mod input_cache;
mod ipc;
mod labels;
mod prov;
mod pwa;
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
mod workers;

use auth_token::AuthPrincipal;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_core::command::NamedKey;
use spawn_core::event::{GlobalPosition, SessionSeq};
use spawn_core::id::{IdempotencyKey, SessionId};
use spawn_core::server_error::{self, Service as ServerErrorService};
use spawn_postgres::ServeWatermark;
use tiny_http::{Header, Method, Request, Response};

use spawn_core::tui::{TerminalAddress, TuiAction};
use spawn_host::herdr_global::{DiscoveryScope, HerdrGlobalClient, SocketScope};

use crate::objectives::{
    BacklogAt, Direction, Landing, Outcome, Task, attempts, choose, holds, landed_value,
    load_backlog, metric_lines, overruns,
};
use crate::{Flags, env_or, env_value};
use input_cache::{Freshness, TtlCache};

/// Prefix of an error that answers 400.
pub(super) const BAD_REQUEST: &str = "bad request: ";

/// Prefix of an error that answers 503.
pub(super) const BUSY: &str = ipc::POOL_BUSY_PREFIX;

/// A session id from a URL, or a 400.
pub(super) fn session_id(id: &str) -> Result<SessionId, String> {
    SessionId::new(id).map_err(|error| format!("{BAD_REQUEST}{error}"))
}

/// Gate rejections (or aborts) in a row that halt a mission, mirrored from
/// the integrator for display.
const HALT_AFTER: u32 = 3;

/// Default page size of the timeline.
const DEFAULT_LIMIT: usize = 200;

/// Largest page the timeline returns.
const MAX_LIMIT: usize = 1000;

/// Largest body `POST /api/sessions/<id>/input` takes, in bytes.
const MAX_INPUT_BODY: usize = 16 * 1024;

/// Longest text a person types from the page, in bytes. `spawn_human_input`
/// (schema.sql) holds the same bound.
pub(super) const MAX_INPUT_TEXT: usize = 8 * 1024;

/// The usage of `spawn serve`, the only copy (main's help reads it).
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

/// Dispatch `spawn serve`, `spawn serve viewer-token`, and `spawn serve device-token`.
pub fn command(rest: &[String]) -> Result<i32, String> {
    if rest.first().map(String::as_str) == Some("viewer-token") {
        let flags = Flags::parse(&rest[1..])?;
        return viewer_token(&flags);
    }
    if rest.first().map(String::as_str) == Some("device-token") {
        let flags = Flags::parse_with_switches(&rest[1..], &["json"])?;
        return device_auth::device_token_cli(&flags);
    }
    serve(&Flags::parse_with_switches(rest, &["ipc"])?)
}

/// Mint and print a short-lived read-only `sv1` viewer token (`spawn serve viewer-token`).
/// Never echoes `SPAWN_SERVE_TOKEN` or any credential value.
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
    let now_secs = auth_token::current_epoch_secs()?;
    let (token, _) = auth_token::mint_viewer_token(&master, now_secs, ttl_secs)?;
    println!("{token}");
    Ok(0)
}

/// Serve the API and the built UI until SIGTERM drains it ([`drain`]):
/// on the socket systemd passes (`spawn-serve.socket`), else on the address
/// it binds itself.
fn serve(flags: &Flags) -> Result<i32, String> {
    // First, while no thread runs: taking them unsets `LISTEN_FDS`.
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
    let listen = match listen_on(&mut sockets, &address) {
        Ok(listen) => listen,
        Err(refused) => {
            eprintln!("serve: {}", refused_socket(&refused, &address));
            return Ok(crate::config::CREDENTIAL_EXIT_CODE);
        }
    };
    // The token rule reads the address listened on: a passed socket's own
    // (`Listen::choose` holds it to the told one), else the told one.
    let token = access_token(&listen.address(), raw_token)?;
    // The loop records costs at these prices; a page served beside a setting
    // that cannot be read would show figures nobody can trust, so it stops.
    crate::cost::Prices::from_env()?;
    // Read once, here, so a bad value is warned of at start.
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
    // The bound address, not the requested one: with port 0 the kernel picks.
    // The effective SSE admission cap is logged once at start (issue #552):
    // `SPAWN_SSE_MAX_SLOTS` / `SPAWN_SERVE_SSE_SLOTS` or the 64 default.
    println!(
        "serve: http://{} web {} auth {guard} pools reads={} writes={} events={} sse_slots={} \
         sse_per_peer={}",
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
            "serve: on the socket systemd passed (spawn-serve.socket): a restart refuses no \
             connection"
        );
    }
    let port = server.address().port();
    let gateway_bridge = crate::config::gateway_admin_bridge_config()?
        .map(attach::GatewayBridgeClient::from_config)
        .transpose()?;
    let settings = Shared {
        web,
        token,
        port: Some(port),
        hosts: server_hosts(&address, port),
        open,
        pools: Ok(pools),
        agent_socket: crate::config::herdr_discovery_env().hc_socket,
        local_open: crate::config::serve_local_open(),
        herdr_discovery: crate::config::herdr_discovery_env(),
        device_cache: Arc::new(device_auth::DeviceAuthCache::new()),
        gateway_bridge,
        #[cfg(test)]
        test_devices: None,
        peers: server.peers(),
    };
    // Listen again on the same socket, or on the bound address, so a
    // client's port stays right.
    let bound = server.address().to_string();
    let listen = listen.again(server.address());
    let streams = Slots::with_per_peer(limits.slots, Some(limits.per_peer));
    let warm_pools = settings.pools.as_ref().ok().and_then(Clone::clone);
    hardware::start_sampler(warm_pools.as_ref().map(|pools| Arc::clone(&pools.reader)));
    warm_boards(warm_pools.clone());
    warm_core_lines(warm_pools);
    // Stalls ride on the next stream's `ready` (stall.rs); stops with serve.
    let _stall_watchdog = stall::StallWatchdog::start();
    let drain = on_signals(&settings, &streams, limits, &bound)?;
    serve_until_drained(server, &settings, &listen, &streams, &drain, &bound)
}

/// Where serve listens: the socket systemd passed, held to `address`, else
/// `address` itself ([`transport::Listen::choose`]).
fn listen_on(
    sockets: &mut listenfd::ListenFd,
    address: &str,
) -> Result<transport::Listen, transport::Refused> {
    let inherited = sockets
        .take_tcp_listener(0)
        .map_err(|error| transport::Refused::Unreadable(error.to_string()))?;
    transport::Listen::choose(inherited, address)
}

/// Warm the core lines on a thread of their own, through the reader pool
/// when there is one.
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

/// SIGHUP reloads `streams`' limits (in force: `limits`), SIGTERM drains
/// ([`drain`]); the service manager is told serve is ready. Returns the
/// drain every door serves under.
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
        .map(|pools| Arc::clone(&pools.events_hub));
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
            // Ask WebSocket observe sessions to close 1012 and detach before
            // the ordinary stream/door drain begins (issue #452 2A).
            attach::drain_all();
            begin.begin(hub.as_deref());
        },
    )?;
    notify.tell(spawn_host::systemd::Notice::Ready(&format!(
        "serving http://{bound}"
    )));
    Ok(drain)
}

/// Serve `server` until `drain` is asked, listening again through
/// `listen` each time a listener stops ([`keep_listening`]).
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
            let opened = drain.open(|| listen.listen())?;
            Ok(opened.map(|server| Listening::over(server, settings)))
        },
        |stops| drain.wait_asked(listen_again_pause(stops)),
    )
}

/// What serve says when it does not serve the socket systemd passed (it
/// exits 78 then: [`transport::Refused`]).
fn refused_socket(refused: &transport::Refused, address: &str) -> String {
    match refused {
        transport::Refused::Elsewhere(local) => format!(
            "spawn-serve.socket listens on {local}, but serve was told {address} (--address or \
             SPAWN_SERVE_ADDRESS): make the two the same (deploy/systemd/README.md)"
        ),
        transport::Refused::Unreadable(error) => format!("the socket systemd passed: {error}"),
    }
}

/// One listener and what its requests' handlers read. The clients are the
/// listener's own ([`transport::PeerTable`]): a request still held when the
/// listener stopped finds no client in the table of the one that listens
/// again, and none in its own, which is emptied as it stops.
struct Listening {
    server: transport::BoundServer,
    shared: Arc<Shared>,
}

impl Listening {
    /// `server` with `settings`, but for the clients, which are `server`'s.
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

/// What guards the API, as `serve` says it when it starts: the token (if
/// one is set) and the networks that read without it.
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

/// Why a listener stopped serving ([`keep_listening`]).
enum Stopped {
    /// It failed (one failed accept ends tiny_http's accept thread): it is
    /// listened on again.
    Failed(std::io::Error),
    /// serve was drained (SIGTERM, [`drain`]): it exits 0.
    Drained,
}

/// Serve from `listener` and, each time it stops, listen again on
/// `address`. Returns 0 once drained, and an error when it cannot listen
/// again.
///
/// One failed accept() (a connection reset before it was taken, too many
/// open files, no memory) ends tiny_http's accept thread for good, and its
/// error goes only to the `log` crate. Its requests then end, and serve
/// once returned Ok(0) and exited without a word: a page and every client
/// saw a refused port and nothing said why. Now the stop is said on stderr
/// (the journal), and the same address is listened on again after a
/// pause. If that fails, every try, serve exits with an error, so its unit
/// restarts it and the reason is in the journal.
///
/// `rest(stops)` is the pause before each try, and says whether a drain was
/// asked during it; `listen` gives none once the drain is asked. Either way
/// serve exits 0 at once, with no listener opened after the drain: a stop
/// is never held by the pauses (up to 5 s, five tries) past the unit's
/// `TimeoutStopSec=`.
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
        let started = std::time::Instant::now();
        let error = match serve(&listener) {
            Stopped::Failed(error) => error,
            Stopped::Drained => return drained(""),
        };
        // A listener that served a while starts the pauses over.
        if started.elapsed() >= LISTEN_AGAIN_QUIET {
            stops = 0;
        }
        stops = stops.saturating_add(1);
        eprintln!("serve: the listener stopped: {error}; listening again on {address}");
        // The old listener's socket goes first, so its port can be bound again.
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
                        "serve: cannot listen again on {address} after the listener stopped \
                         ({tries} tries): {error}"
                    ));
                }
            }
        };
        eprintln!("serve: listening again on http://{address}");
        listener = next;
    }
}

/// Tries to listen again after the listener stopped, before serve gives up.
const LISTEN_AGAIN_TRIES: u32 = 5;

/// A listener that served this long before it stopped starts the pauses
/// over.
const LISTEN_AGAIN_QUIET: std::time::Duration = std::time::Duration::from_mins(1);

/// The pause before listening again after the `stops`-th stop in a row:
/// 200 ms, doubling, at most 5 s.
fn listen_again_pause(stops: u32) -> std::time::Duration {
    let millis = 200u64.saturating_mul(1u64 << stops.saturating_sub(1).min(5));
    std::time::Duration::from_millis(millis.min(5000))
}

/// Concurrent worker threads handling non-stream requests in `spawn serve`.
const MAX_IN_FLIGHT: usize = 16;

/// Bounded waiting queue in front of [`MAX_IN_FLIGHT`] workers for traffic bursts;
/// requests beyond `MAX_IN_FLIGHT + MAX_REQUEST_QUEUE` answer 503 at once.
const MAX_REQUEST_QUEUE: usize = 1024;

/// Longest one dashboard statement runs on the reader's connection.
pub(super) const STATEMENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What every request's handler reads.
#[derive(Clone)]
struct Shared {
    web: PathBuf,
    token: Option<String>,
    port: Option<u16>,
    hosts: Vec<String>,
    /// Networks whose clients read without the token
    /// (`SPAWN_SERVE_OPEN_NETWORKS`, [`open_network_request`]).
    open: Vec<Network>,
    /// Unified role connection pools (`reads`, `writes`, `node`, `events`)
    /// derived once at startup; the owner URL is dropped immediately.
    pools: Result<Option<Arc<ipc::ServePools>>, String>,
    /// Optional explicit Herdr UDS socket override for global `/api/agents*` endpoints
    /// (`HC_SOCKET` in production, or mock UDS socket in unit tests).
    agent_socket: Option<PathBuf>,
    /// Whether loopback requests owned by the current uid may read without a token.
    local_open: bool,
    /// Injected global `herdr-core` discovery environment (`HC_SOCKET`, `XDG_RUNTIME_DIR`).
    herdr_discovery: spawn_host::HerdrDiscoveryEnv,
    /// Short-lived positive verification cache for persistent `sd1.` device tokens.
    device_cache: Arc<device_auth::DeviceAuthCache>,
    /// Optional loopback admin bridge into `spawn-node-gateway` for remote node terminals.
    gateway_bridge: Option<attach::GatewayBridgeClient>,
    /// In-memory device store double used by HTTP unit/integration tests in `serve.rs`.
    #[cfg(test)]
    test_devices: Option<Arc<device_auth::TestDeviceStore>>,
    /// Whose request each is: tiny_http sees the front door's loopback
    /// bridge, never the client ([`transport`]).
    peers: Arc<transport::PeerTable>,
}

impl Shared {
    /// The address of the client `request` came from: its own socket's,
    /// never the front door's bridge. None for a request that did not come
    /// through the front door, or whose listener has stopped.
    fn peer(&self, request: &Request) -> Option<SocketAddr> {
        self.peers.client(request).map(|client| client.peer)
    }

    #[cfg(test)]
    fn pools_from_owner(owner_url: Option<String>) -> Result<Option<Arc<ipc::ServePools>>, String> {
        let Some(url) = owner_url else {
            return Ok(None);
        };
        ipc::ServePools::from_serve_env(Some(&url), None, ipc::PoolConfig::default())
    }
}

/// Requests in flight, at most `limit`, and, when `per_peer` is set, at
/// most that many from one client address that is not loopback (the
/// streams' [`stream::STREAMS_PER_PEER`], as `nodes/relay.rs`'s
/// `PER_PEER`): one far client cannot take every stream slot. Loopback
/// clients (the owner's own machine, or a local proxy) count only toward
/// `limit` (unless `count_loopback`, which only a test sets).
struct Slots {
    taken: AtomicUsize,
    /// `limit` and `per_peer`, one snapshot; the streams' are swapped by a
    /// reload ([`Slots::set_limits`]).
    limits: PackedLimits,
    count_loopback: bool,
    peers: Mutex<HashMap<IpAddr, usize>>,
}

/// One request's place among [`Slots`] (and its address's, if counted),
/// given back when it is dropped.
struct Slot {
    slots: Arc<Slots>,
    peer: Option<IpAddr>,
}

/// Why [`Slots::take_from`] gave no slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Busy {
    /// Every slot is taken.
    All,
    /// This address holds its `per_peer` already.
    Peer,
}

/// The exact 503 message a [`BusyRefusals`] item is answered with (R4 WI-3).
/// The messages are fixed wire contracts: the coordinator work order pins
/// the three strings verbatim so clients and tests can match them.
#[derive(Debug, Clone, Copy)]
enum BusyReply {
    /// The bounded serve-request queue was full.
    Queue,
    /// The stream slot admission failed; `None`/[`Busy::All`] is the global
    /// cap, [`Busy::Peer`] the per-address cap.
    Stream(Option<Busy>),
}

impl BusyReply {
    /// The exact JSON `error` message for this refusal class.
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

    /// Swap the limits (a reload, [`reload`]), both in one store: a slot
    /// taken stays taken, and one past a lowered limit is refused until
    /// enough are given back. Slots with no per-address limit keep none.
    /// One thread reloads ([`drain::watch`]), so nothing stores between
    /// this load and its store.
    fn set_limits(&self, limits: reload::StreamLimits) {
        let (_, per_peer) = self.limits.load();
        self.limits
            .store(limits.slots, per_peer.map(|_| limits.per_peer));
    }

    /// The limit and the per-address one, of one store.
    #[cfg(test)]
    fn limits(&self) -> (usize, Option<usize>) {
        self.limits.load()
    }

    /// As [`Slots::with_per_peer`], loopback clients counted too: a test's
    /// clients are all loopback.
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

    /// A slot for a request from `peer`: one of `limit`, and one of its
    /// address's `per_peer` if that is counted (a `per_peer` set, an
    /// address that is not loopback).
    /// Both limits are read once, from one snapshot: a reload meanwhile
    /// never pairs its slots with the old per-address limit.
    fn take_from(slots: &Arc<Self>, peer: Option<IpAddr>) -> Result<Slot, Busy> {
        let (limit, per_peer) = slots.limits.load();
        slots
            .taken
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                (taken < limit).then_some(taken + 1)
            })
            .map_err(|_| Busy::All)?;
        // Dropped on a refusal below, it gives the shared place back.
        let mut slot = Slot {
            slots: Arc::clone(slots),
            peer: None,
        };
        let counted = per_peer
            .zip(peer.map(|peer| peer.to_canonical()))
            .filter(|(_, peer)| slots.count_loopback || !peer.is_loopback());
        if let Some((per_peer, peer)) = counted {
            let mut peers = slots.peers.lock().unwrap_or_else(PoisonError::into_inner);
            if peers.get(&peer).copied().unwrap_or(0) >= per_peer {
                return Err(Busy::Peer);
            }
            *peers.entry(peer).or_insert(0) += 1;
            slot.peer = Some(peer);
        }
        Ok(slot)
    }
}

/// [`Slots`]' two limits as one atomic word, so one load reads both: the
/// limit in the high 32 bits, the per-address limit plus one in the low 32
/// (0: no per-address limit). Each saturates at `u32::MAX` (a stream limit
/// is at most 4096).
struct PackedLimits(AtomicU64);

impl PackedLimits {
    fn new(limit: usize, per_peer: Option<usize>) -> Self {
        Self(AtomicU64::new(Self::pack(limit, per_peer)))
    }

    fn pack(limit: usize, per_peer: Option<usize>) -> u64 {
        let word = |value: usize| u64::from(u32::try_from(value).unwrap_or(u32::MAX));
        let low = per_peer.map_or(0, |per_peer| word(per_peer.saturating_add(1)));
        (word(limit) << 32) | low
    }

    fn store(&self, limit: usize, per_peer: Option<usize>) {
        self.0.store(Self::pack(limit, per_peer), Ordering::Release);
    }

    /// The limit and the per-address limit, of one store.
    fn load(&self) -> (usize, Option<usize>) {
        let packed = self.0.load(Ordering::Acquire);
        let wide = |word: u64| usize::try_from(word).unwrap_or(usize::MAX);
        let low = packed & u64::from(u32::MAX);
        (wide(packed >> 32), (low > 0).then(|| wide(low - 1)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(peer) = self.peer {
            let mut peers = self
                .slots
                .peers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(held) = peers.get_mut(&peer) {
                *held = held.saturating_sub(1);
                if *held == 0 {
                    peers.remove(&peer);
                }
            }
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

/// Serve `server`'s requests until its listener stops: streams run on their own
/// `streams` slots, while regular requests run on `workers` fixed worker threads
/// fed by a bounded queue of capacity `queue_cap` (answering 503 past it). Once
/// it stops, no queued request is dispatched and the workers are waited for
/// only until the door's own deadline ([`workers`]): a drain ends within its
/// grace.
fn serve_requests_with_queue(
    server: &transport::BoundServer,
    shared: &Arc<Shared>,
    workers: usize,
    queue_cap: usize,
    streams: &Arc<Slots>,
) -> std::io::Error {
    let handler = Arc::clone(shared);
    // R8 P2-4: one per-front-connection in-flight tracker for the whole
    // receive loop; the busy-refusal pool shares it so a pipelined request
    // behind a held one is shed instead of queueing behind the ordered writer.
    let in_flight = Arc::new(ConnectionInFlight::new());
    let queue = workers::Workers::start(
        workers,
        queue_cap,
        "serve-request",
        move |guarded: GuardedRequest| {
            // R10 F4: the intact bundle (Request + in-flight guard) enters
            // the panic boundary and the attach handoff. `handle_captured`
            // reads the raw route through `GuardedRequest::request`; on
            // every exit (including a caught panic) the bundle drops
            // Request-first, so tiny_http's 500 synthesis and the count
            // release keep their structural order.
            if let Err(error) = handle_captured(guarded, &handler) {
                eprintln!("serve: {error}");
            }
        },
    );
    let mut refusals = Refusals::default();
    // R4 WI-3: 503 overload refusals have their own bounded queue and
    // worker pool, separate from the strictly-403 past-the-listener queue.
    let mut busy = BusyRefusals::new(Arc::clone(&in_flight));
    loop {
        let request = match server.recv() {
            Ok(request) => request,
            Err(error) => {
                if !queue.close_by(server.stopped_by()) {
                    eprintln!("serve: requests still under way past the deadline are left behind");
                }
                // R10 F2: bounded shutdown of the lazy-body shed reapers as
                // well. Severed/queued cleanups are drained until the door's
                // deadline; a blocked unsevered drain past it is detached
                // (its bridge closes with the stopped door) rather than
                // joining an unbounded FIFO on the receive thread.
                if !busy.close_by(server.stopped_by()) {
                    eprintln!(
                        "serve: lazy-body shed cleanups still pending past the deadline are left behind"
                    );
                }
                // The signal closure only flips the process-wide drain latch
                // (the detached serve-signals thread cannot gate exit). Wait
                // here on the main receive thread for live serve-attach
                // sessions to reach their boundary-truncated Close 1012 and
                // exit, so process shutdown is actually ordered (P1-5).
                attach::wait_drained(attach::SHUTDOWN_DRAIN_WAIT);
                return error;
            }
        };
        // R2 P1#3/P2#6: the receive thread never attributes a caller's raw
        // route to the thread-local panic/error slot. Admission 503s below
        // are captured explicitly under the one static `/overload` shape;
        // accepted requests get their route scope inside `handle_captured`.
        // Whose request it is comes before any admission: one that did not
        // come through the listener takes no worker, no place in the queue
        // and no stream slot, and is told so (403) even with every one of
        // those taken. The answer is produced on a Refusals thread, never
        // synchronously on this loop (R3 P1-3).
        // R4 WI-3: the registered client handle (with its TransportAbort) is
        // captured once here and handed to every 503 refusal path, which
        // needs the abort handle for the terminal-close wire contract.
        let Some(client) = shared.peers.client(&request) else {
            refusals.refuse(request);
            continue;
        };
        // R8 P2-4: the receive-loop guard counts this request on its front
        // connection for its whole admitted lifetime. It travels inside
        // [`GuardedRequest`] into the worker/stream thread or, on a refusal
        // path, intact into [`BusyRefusals::refuse_guarded`] (R9 P2-3): the
        // bundle is never unwrapped, and the count decision sees this
        // request's own guard plus any earlier in-flight request.
        let guarded = GuardedRequest {
            request,
            _in_flight: in_flight.enter(client.abort.connection_id()),
        };
        if stream::is_stream(&guarded.request) {
            let taken =
                Slots::take_from(streams, shared.peer(&guarded.request).map(|peer| peer.ip()));
            let Ok(slot) = taken else {
                // Off-loop 503: the BusyRefusals worker writes the exact
                // existing busy body (per-address vs global) and owns the
                // request's body drain / terminal close, so the receive
                // loop never blocks on a slow sender or answers a Request
                // inline. R4 WI-1: the #448 overload capture is preserved on
                // this stream-slot exhaustion path.
                // R9 P2-3: the whole bundle (Request + its in-flight guard)
                // moves into `refuse_guarded`; nothing is unwrapped here.
                capture_overload();
                busy.refuse_guarded(
                    guarded,
                    BusyReply::Stream(taken.err()),
                    client.abort.clone(),
                );
                continue;
            };
            let shared = Arc::clone(shared);
            // R2 P2#5: keep the route for the rare thread-spawn failure,
            // which happens before `handle_captured` can open its scope.
            let route = guarded.request.url().to_owned();
            let spawned = std::thread::Builder::new()
                .name("serve-stream".to_string())
                .spawn(move || {
                    let _slot = slot;
                    // R10 F4: move the whole GuardedRequest into the panic
                    // boundary. For attach routes the bundle travels on into
                    // `handle_stream` and the `GuardedUpgrade`, keeping the
                    // in-flight count until the Request/upgraded stream is
                    // gone on every exit (panic too).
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
        // Attach routes (`/api/agents/<addr>/attach[-ticket]`) no longer get
        // a receive-loop slot/thread special case: they enter the bounded
        // serve-request queue like every other API request, run all
        // validation/auth/open/capacity admission on the worker, and only
        // then spawn their own `serve-attach` session thread inside
        // `attach::handle_stream` (P1-2).
        match queue.offer(guarded) {
            Ok(()) => {}
            Err(guarded) => {
                // Queue full: answer the 503 off-loop on a BusyRefusals
                // worker with the exact queue-busy body instead of responding
                // inline. R4 WI-1: the #448 overload capture is preserved on
                // this queue-full path too.
                // R9 P2-3: the bundle (Request + its own in-flight guard)
                // moves intact into `refuse_guarded`; the count decision is
                // made from the tracker while the guard is still held.
                capture_overload();
                busy.refuse_guarded(guarded, BusyReply::Queue, client.abort);
            }
        }
    }
}

/// The answer to a request that did not come through this server's
/// listener (a process on this machine that reached tiny_http's loopback
/// port itself, [`transport`]): 403, and nothing is served to it. The
/// response goes through [`json_response`] so a 4xx is not captured as a
/// server error (only status >= 500 is).
fn forbid_past_the_listener(request: Request) -> Result<(), String> {
    request
        .respond(json_response(
            403,
            &json!({ "error": "forbidden: not through this server's listener" }),
        ))
        .map_err(|error| error.to_string())
}

/// How many requests past the listener are answered at once
/// ([`Refusals`]).
const REFUSERS: usize = 4;

/// [`forbid_past_the_listener`] for the receive loop: at most [`REFUSERS`]
/// threads, each started as it is first needed, each answering the next
/// request of one queue.
///
/// Answering a request takes it, and tiny_http then reads out the rest of
/// a body its sender still owes; dropping one unanswered answers it (500)
/// and waits the same way. A sender that never sends its body holds
/// whichever thread answers it until it sends or closes, and tiny_http
/// gives no handle on its connection to end that sooner. So the receive
/// loop only hands a request over ([`Refusals::refuse`]): it never answers
/// or drops one itself, and waits for nobody. With every thread held, a
/// request waits in the queue for the next that is free; one handed over
/// when no thread could be started waits for one started later. However
/// many such requests come, they take no more than [`REFUSERS`] threads,
/// and no worker or stream slot.
///
/// R4 WI-3: this queue is strictly the 403 past-the-listener class. The
/// 503 overload class lives in [`BusyRefusals`] with its own cap, threads
/// and terminal-close deadline.
#[derive(Default)]
struct Refusals {
    queue: Arc<RefusalQueue>,
    /// Threads started so far: each lasts until the queue is closed and
    /// empty.
    started: usize,
}

#[derive(Default)]
struct RefusalQueue {
    state: Mutex<RefusalState>,
    cond: Condvar,
}

#[derive(Default)]
struct RefusalState {
    waiting: VecDeque<Request>,
    closed: bool,
}

impl Refusals {
    /// Hand `request` over to be answered 403 (struct doc). It is queued
    /// first, so a thread that cannot be started leaves it waiting there,
    /// never back on the caller's thread.
    fn refuse(&mut self, request: Request) {
        self.queue
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waiting
            .push_back(request);
        self.queue.cond.notify_one();
        if self.started < REFUSERS {
            let queue = Arc::clone(&self.queue);
            let spawned = std::thread::Builder::new()
                .name("serve-forbid".to_string())
                .spawn(move || queue.answer_all());
            match spawned {
                Ok(_) => self.started += 1,
                Err(error) => {
                    eprintln!("serve: no thread to refuse requests past the listener: {error}");
                }
            }
        }
    }
}

impl Drop for Refusals {
    /// The receive loop has ended: each thread ends once nothing waits.
    fn drop(&mut self) {
        self.queue
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.queue.cond.notify_all();
    }
}

impl RefusalQueue {
    /// One refusing thread: the next request, answered 403 until the queue
    /// is closed and empty.
    fn answer_all(&self) {
        loop {
            let request = {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if let Some(request) = state.waiting.pop_front() {
                        break request;
                    }
                    if state.closed {
                        return;
                    }
                    state = self
                        .cond
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            if let Err(error) = forbid_past_the_listener(request) {
                eprintln!("serve: {error}");
            }
        }
    }
}

/// How many 503 overload requests are answered at once ([`BusyRefusals`]).
const BUSY_REFUSERS: usize = 4;

/// Hard cap on queued 503 items. Past it the receive loop sheds the item
/// O(1): it asks the transport to sever that connection within 50 ms and
/// drops the [`Request`], so an overload flood can never grow the queue
/// without bound or hold the receive loop.
const MAX_BUSY_QUEUE: usize = 64;

/// Deadline for a busy refusal's terminal response: the transport must
/// have written the raw `Connection: close` response (plus the close
/// sentinel) through the relay within this long, or the connection is
/// severed instead.
const BUSY_REPLY_DEADLINE: Duration = Duration::from_millis(500);

/// R8 P2-4: per-front-connection in-flight counts for the busy-refusal
/// decision. The key is the relay connection id
/// ([`transport::TransportAbort::connection_id`]): one front TCP connection
/// owns exactly one relay connection and one bridge TCP connection, so all
/// requests pipelined on that front connection share the key even though
/// tiny_http sees them on one bridge address.
#[derive(Default)]
struct ConnectionInFlight {
    counts: Mutex<HashMap<u64, usize>>,
}

impl ConnectionInFlight {
    fn new() -> Self {
        Self::default()
    }

    /// Take an unconditional guard for `conn_id`: the receive loop holds one
    /// for every admitted request for the whole time that request is owned
    /// by a worker, a stream thread, or the refusal path.
    fn enter(self: &Arc<Self>, conn_id: u64) -> InFlightGuard {
        self.bump(conn_id, 1);
        InFlightGuard {
            tracker: Arc::clone(self),
            conn_id,
        }
    }

    fn bump(&self, conn_id: u64, delta: usize) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        *counts.entry(conn_id).or_insert(0) += delta;
    }

    fn decrement(&self, conn_id: u64) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&conn_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&conn_id);
            }
        }
    }

    /// Current per-connection in-flight count. Production refusal routing
    /// (`BusyRefusals::refuse_guarded`) uses the `> 1` test; the unit teeth
    /// assert the same accounting.
    fn count(&self, conn_id: u64) -> usize {
        self.counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&conn_id)
            .copied()
            .unwrap_or(0)
    }
}

/// RAII count decrement for one [`ConnectionInFlight`] entry.
struct InFlightGuard {
    tracker: Arc<ConnectionInFlight>,
    conn_id: u64,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.tracker.decrement(self.conn_id);
    }
}

/// A [`Request`] paired with the receive-loop in-flight guard for its front
/// connection. `request` is declared FIRST so Rust drops the Request (and its
/// tiny_http writer) before `_in_flight` decrements the per-connection count,
/// including on unwind and on spawn/offer failure.
///
/// R10 F4: the bundle is `pub(super)` and travels intact across the
/// serve→attach handoff (`handle_api_request` → `attach::handle_route` →
/// `attach::handle_stream` → the `serve-attach` thread), so the in-flight
/// count stays held until the upgraded stream bundle
/// ([`GuardedUpgrade`]) — whose stream field is likewise declared first —
/// drops after the session.
pub(super) struct GuardedRequest {
    request: Request,
    _in_flight: InFlightGuard,
}

impl GuardedRequest {
    /// Borrow the wrapped [`Request`] for routing/inspection without unwrapping
    /// the guard (R10 F4 handoff).
    pub(super) fn request(&self) -> &Request {
        &self.request
    }

    /// Run `f` with the wrapped [`Request`] while the in-flight guard stays
    /// alive. Because `request` is the first field and is moved into `f`,
    /// the Request (and its tiny_http writer) is released when `f` returns or
    /// unwinds BEFORE `_in_flight` drops and decrements the per-connection
    /// count (R9 P2-3). Every receive-loop ownership path goes through this
    /// method so the drop order is structural rather than hand-ordered.
    /// `pub(super)` so the `serve::attach` handoff runs early-error answers
    /// through the same bundle-preserving path (R10 F4).
    pub(super) fn handle<F, R>(self, f: F) -> R
    where
        F: FnOnce(Request) -> R,
    {
        // R9 P2-3: destructure into an explicitly-named guard local. The
        // Request moves into `f` and is released when the closure returns or
        // unwinds; `in_flight_guard` stays alive in this frame until then and
        // is dropped afterwards (or during unwind), so the count decrement
        // always happens after the Request is gone.
        let GuardedRequest {
            request,
            _in_flight: in_flight_guard,
        } = self;
        let result = f(request);
        drop(in_flight_guard);
        result
    }

    /// Perform the tiny_http WebSocket upgrade while carrying the in-flight
    /// guard into the returned [`GuardedUpgrade`] (R10 F4). The 101 response
    /// is written by `Request::upgrade`; the returned boxed ReadWrite stream
    /// owns tiny_http's upgraded reader/writer and is declared BEFORE the
    /// guard in [`GuardedUpgrade`], so the stream (and any blocking reader
    /// teardown) releases before the count decrements.
    pub(super) fn upgrade<R: std::io::Read>(
        self,
        protocol: &str,
        response: Response<R>,
    ) -> GuardedUpgrade {
        let GuardedRequest {
            request,
            _in_flight: in_flight_guard,
        } = self;
        let stream = request.upgrade(protocol, response);
        GuardedUpgrade {
            stream,
            _in_flight: in_flight_guard,
        }
    }

    /// Test-only bundle wrapping a bare real [`Request`] with a fresh
    /// tracker guard, so attach unit tests can drive
    /// `run_attach_thread`/`handle_stream` with the same bundle shape as
    /// production.
    #[cfg(test)]
    pub(super) fn test_wrap(request: Request) -> Self {
        let tracker = Arc::new(ConnectionInFlight::new());
        Self {
            request,
            _in_flight: tracker.enter(u64::MAX),
        }
    }

    /// Test-only bundle with a caller-owned tracker and connection id so a
    /// tooth in `serve::tests` can observe the in-flight count across the
    /// `GuardedUpgrade` / `handle_stream` handoff (R10 F5). Private to the
    /// `serve` module tree; the attach test module keeps using
    /// [`GuardedRequest::test_wrap`].
    #[cfg(test)]
    fn test_wrap_tracked(
        request: Request,
        tracker: &Arc<ConnectionInFlight>,
        conn_id: u64,
    ) -> Self {
        Self {
            request,
            _in_flight: tracker.enter(conn_id),
        }
    }
}

/// The upgraded WebSocket stream paired with the same receive-loop
/// in-flight guard as its originating [`GuardedRequest`] (R10 F4). `stream`
/// is the FIRST field: on drop (including panic unwind and early returns)
/// tiny_http's SequentialWriter/reader and the upgraded socket resources
/// release before `_in_flight` decrements the per-connection count.
pub(super) struct GuardedUpgrade {
    stream: Box<dyn tiny_http::ReadWrite + Send>,
    _in_flight: InFlightGuard,
}

impl GuardedUpgrade {
    /// Mutable access to the upgraded stream for the bounded pipeline-prefix
    /// drain before the long-lived session takes the leased client socket.
    pub(super) fn stream_mut(&mut self) -> &mut Box<dyn tiny_http::ReadWrite + Send> {
        &mut self.stream
    }
}

/// The raw triple accepted by [`BusyRefusals::refuse`] (test/legacy entry).
/// The wrapper builds a fresh receive-loop guard for `abort`'s connection
/// and delegates to [`BusyRefusals::refuse_guarded`]; production receive-loop
/// callers construct the [`GuardedRequest`] once and call
/// `refuse_guarded` directly so the guard is never unwrapped.
#[cfg(test)]
struct BusyRequest {
    request: Request,
    reply: BusyReply,
    abort: transport::TransportAbort,
}

/// One 503 overload item waiting for a [`BusyRefusals`] worker. The whole
/// [`GuardedRequest`] bundle travels here (R9 P2-3); `answer_one` runs the
/// answer through [`GuardedRequest::handle`], preserving Request-before-guard
/// drop order.
struct BusyItem {
    guarded: GuardedRequest,
    reply: BusyReply,
    abort: transport::TransportAbort,
}

/// R10 F1/F2 (Codex R9 verdict 1 P1 + 1 P2): a bounded multi-reaper pool for
/// lazy-body shed cleanups. When a shed request carries a body tiny_http has
/// not buffered (`Content-Length > 1024`, `Transfer-Encoding`, or
/// `Connection: upgrade`), dropping its extracted writer can block inside
/// tiny_http's `EqualReader` drain until the bridge closes. That blocking
/// cleanup must never run on the shared receive thread (which would stall
/// every other front connection) and a single unbounded FIFO/thread could
/// let one stalled drain pin every later cleanup. Lazy bundles are therefore
/// parked in a strictly capped [`ShedState::waiting`] FIFO and drained by up
/// to [`SHED_REAPERS`] `"serve-shed-N"` threads: a blocked drain on one
/// reaper cannot stall a severed item taken by another, the queue never
/// exceeds [`MAX_SHED_QUEUE`] (the oldest genuinely-unsevered item is evicted
/// under the cap), and shutdown waits for the drains only until the caller
/// deadline / [`SHED_DROP_GRACE`], then detaches the threads exactly like
/// [`workers::Workers::close_by`].
const SHED_REAPERS: usize = 4;
const MAX_SHED_QUEUE: usize = 64;
const SHED_DROP_GRACE: Duration = Duration::from_millis(200);

/// One lazy shed bundle plus the abort handle its enqueue decision used. The
/// abort is carried so a later purge can drop entries whose bridge has since
/// reached Severed (their `EqualReader` drain then sees immediate EOF).
///
/// R11 Polish A: the guarded request is `Option` so every consumption path
/// funnels through [`ShedItem::reap`] (or the [`Drop`] fallback). If an item
/// is ever dropped while still holding its request — for example a queue
/// torn down with zero reaper threads under the test `fail_spawn` seam — the
/// fallback still extracts the raw writer instead of letting
/// `Request::drop` run tiny_http's synthesized blocking 500 path.
struct ShedItem {
    guarded: Option<GuardedRequest>,
    abort: transport::TransportAbort,
}

impl ShedItem {
    /// Consume the bundle and release the request's raw writer (and with it
    /// the lazy body reader) through [`GuardedRequest::handle`], so the
    /// in-flight guard decrements only after the writer is gone. The abort
    /// handle drops with the rest of `self`.
    fn reap(mut self) {
        if let Some(guarded) = self.guarded.take() {
            guarded.handle(|request| drop(request.into_writer()));
        }
    }

    /// R14 M2: shutdown-time disposal of a bundle that is still unconfirmed
    /// EOF after the bounded cap loop gave up (shutdown latch / halted door /
    /// closed reaper with a full queue). If the bridge EOF is confirmed — the
    /// shared flag is published or a direct write-side shutdown succeeds —
    /// reap the writer safely: the lazy `EqualReader` drain ends at once.
    /// Otherwise the guarded request is `mem::forget`-ed: dropping it would
    /// run tiny_http's lazy-body cleanup, which can block draining an open
    /// bridge's unread `Content-Length` body, and shutdown / `ShedItem::drop`
    /// must never hang the receive thread or reaper teardown. The in-flight
    /// guard is intentionally leaked with the request; process/connection
    /// teardown reclaims the underlying fds.
    fn abandon_at_shutdown(mut self) {
        let Some(guarded) = self.guarded.take() else {
            return;
        };
        if self.abort.bridge_eof() || self.abort.ensure_bridge_eof() {
            guarded.handle(|request| drop(request.into_writer()));
        } else {
            std::mem::forget(guarded);
        }
    }
}

impl Drop for ShedItem {
    fn drop(&mut self) {
        // R14 M2: the Drop fallback applies the SAME EOF guard as
        // [`ShedItem::abandon_at_shutdown`]. An unconfirmed open bridge must
        // never drive the blocking lazy-writer drain inside `Drop` — this
        // impl runs on whatever thread drops the last queue entry, including
        // the receive thread during `BusyRefusals` teardown or the zero-worker
        // `close_by` expiry path. Forget the guarded request instead; the
        // bridge closes with the relay/connection teardown.
        let Some(guarded) = self.guarded.take() else {
            return;
        };
        if self.abort.bridge_eof() || self.abort.ensure_bridge_eof() {
            guarded.handle(|request| drop(request.into_writer()));
        } else {
            std::mem::forget(guarded);
        }
    }
}

struct ShedState {
    waiting: VecDeque<ShedItem>,
    /// Items currently being cleaned by a reaper thread.
    active: usize,
    closed: bool,
}

/// Shared queue/cond state behind [`ShedReaper`] and every reaper worker.
struct ShedShared {
    state: Mutex<ShedState>,
    /// An item was queued, or the pool closed.
    work: Condvar,
    /// The queue is empty and no cleanup is active (fully drained).
    idle: Condvar,
    /// R13 F2: a queue slot just freed — a worker popped the front item, a
    /// purge removed EOF-confirmed items, or `close_by` woke the pool. The
    /// bounded `BusyRefusals::shed` cap loop waits on this (≤10 ms per
    /// wait) so a full 64-entry queue never grows to 65 and the caller
    /// never spins.
    slot_freed: Condvar,
}

/// RAII active counter: decrements [`ShedState::active`] and wakes the idle
/// waiter when the pool is fully drained, on both normal return and unwind.
struct ShedActiveGuard {
    shared: Arc<ShedShared>,
}

impl Drop for ShedActiveGuard {
    fn drop(&mut self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.active = state.active.saturating_sub(1);
        if state.active == 0 && state.waiting.is_empty() {
            self.shared.idle.notify_all();
        }
    }
}

struct ShedReaper {
    shared: Arc<ShedShared>,
    threads: Vec<std::thread::JoinHandle<()>>,
    closed: bool,
    /// Test-only deterministic switch: when `true`,
    /// [`ShedReaper::ensure_reaper_capacity`] never spawns, so the
    /// enqueue/park/purge/evict state machine is exercised without worker
    /// threads racing the assertions.
    #[cfg(test)]
    fail_spawn: bool,
}

impl Default for ShedReaper {
    fn default() -> Self {
        Self::new()
    }
}

impl ShedReaper {
    fn new() -> Self {
        Self {
            shared: Arc::new(ShedShared {
                state: Mutex::new(ShedState {
                    waiting: VecDeque::new(),
                    active: 0,
                    closed: false,
                }),
                work: Condvar::new(),
                idle: Condvar::new(),
                slot_freed: Condvar::new(),
            }),
            threads: Vec::new(),
            closed: false,
            #[cfg(test)]
            fail_spawn: false,
        }
    }

    /// Spawn at most one additional `"serve-shed-N"` worker while the pool is
    /// below [`SHED_REAPERS`] and load (`active + queued`) exceeds the number
    /// of live threads (or no thread exists yet). A spawn failure is logged
    /// and leaves `threads` unchanged; callers keep an unsevered bundle
    /// parked rather than dropping it inline (F1 P1).
    fn ensure_reaper_capacity(&mut self) {
        #[cfg(test)]
        if self.fail_spawn {
            return;
        }
        if self.threads.len() >= SHED_REAPERS {
            return;
        }
        let need = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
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
            Ok(handle) => {
                self.threads.push(handle);
            }
            Err(error) => {
                eprintln!("serve: no thread for lazy-body shed reaper {index}: {error}");
            }
        }
    }

    /// Remove every queued item whose bridge EOF is confirmed and return it
    /// to the caller. R12 F1/F2: the selector is
    /// [`transport::TransportAbort::ensure_bridge_eof`], NOT the gate's
    /// `Severed` state — it publishes the EOF flag and directly shuts a
    /// live bridge write side (or observes the relay dropped its strong
    /// `Arc`) in O(1), so a stalled relay loop can still unblock the lazy
    /// writer drain. The caller reaps the returned items OUTSIDE the mutex:
    /// confirmed bridge EOF makes the `EqualReader` drain end at once, so
    /// the cleanup cannot block the receive thread. Items with a synthetic
    /// `bridge: None` handle (test-only) return `false` and stay queued.
    fn purge_eof(&self) -> Vec<ShedItem> {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut purged = Vec::new();
        let mut kept = VecDeque::with_capacity(state.waiting.len());
        while let Some(item) = state.waiting.pop_front() {
            if item.abort.ensure_bridge_eof() {
                purged.push(item);
            } else {
                kept.push_back(item);
            }
        }
        let removed = purged.len();
        state.waiting = kept;
        drop(state);
        if removed > 0 {
            // R13 F2: freed `removed` queue slots; wake the cap loop.
            self.shared.slot_freed.notify_all();
        }
        purged
    }

    /// Strict cap-enforcing enqueue (R13 F2): push `item` to the back and
    /// wake a worker ONLY while `waiting.len() < MAX_SHED_QUEUE`. At the
    /// cap the item is returned as `Err(item)` untouched — the queue can
    /// never hold 65 entries through this API. Callers then either reap the
    /// returned item (EOF-confirmed branch) or run the bounded slot-wait
    /// loop (unconfirmed branch).
    // The `Err` payload is the caller's own `ShedItem`: the strict-cap
    // contract requires handing the untouched item back so the caller can
    // reap or re-park it with no boxed indirection (R13 F2 mandated shape).
    #[allow(clippy::result_large_err)]
    fn try_push_back(&mut self, item: ShedItem) -> Result<(), ShedItem> {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.waiting.len() >= MAX_SHED_QUEUE {
                return Err(item);
            }
            state.waiting.push_back(item);
        }
        self.shared.work.notify_one();
        Ok(())
    }

    /// Park the calling `shed` cap loop for at most `at_most` (the production
    /// caller passes 10 ms) until a worker pop or an EOF purge notifies
    /// `slot_freed`, or the timeout elapses. This is a BOUNDED poll-style
    /// wait, not a shutdown rendezvous: the caller re-checks the strict cap,
    /// its incoming bridge EOF, queued purges, and the R14 shutdown flags
    /// (`attach::draining`, [`transport::TransportAbort::door_halted`],
    /// [`ShedReaper::is_closed`]) on every iteration BEFORE parking again.
    /// `close_by` also notifies `slot_freed` as a best-effort prompt, but
    /// shutdown exit correctness never depends on that wake being observed.
    fn wait_for_slot(&self, at_most: Duration) {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _ = self
            .shared
            .slot_freed
            .wait_timeout(state, at_most)
            .unwrap_or_else(PoisonError::into_inner);
    }

    /// Current queued length (the strict-cap decision is enforced inside
    /// `try_push_back`; this accessor is a test/observability seam).
    #[cfg(test)]
    fn queue_len(&self) -> usize {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waiting
            .len()
    }

    /// R14 M2: whether this reaper has entered shutdown — the local flag set
    /// at the top of [`ShedReaper::close_by`] (and by the [`Drop`] fallback)
    /// OR the shared state's closed flag. The `BusyRefusals::shed` cap loop
    /// polls this on every iteration so a `close_by` racing a full unconfirmed
    /// queue makes the caller abandon its pending bundle and return instead of
    /// parking for a slot.
    fn is_closed(&self) -> bool {
        self.closed
            || self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .closed
    }

    /// Bounded shutdown: mark closed, purge/reap severed queued entries, wake
    /// every worker, and wait for the queue to drain and active cleanups to
    /// finish until `deadline`. On success all worker threads are joined and
    /// `true` is returned. On deadline expiry with worker threads present the
    /// threads are detached (handles cleared, like [`workers::Workers::close_by`])
    /// and `false` is returned; blocked drains finish on their own once their
    /// bridges close.
    ///
    /// R14 M2: the zero-worker case (real spawn failure or the test
    /// `fail_spawn` seam) no longer returns immediately while items remain.
    /// It runs a bounded deadline loop of `purge_eof` + `ensure_reaper_capacity`:
    /// if a worker spawns, control falls into the normal worker-wait/join
    /// path; EOF-confirmed items are reaped as they appear; at deadline
    /// expiry every item still queued is drained outside the mutex and
    /// disposed via [`ShedItem::abandon_at_shutdown`] (reaping confirmed ones,
    /// forgetting unconfirmed ones) so `close_by` and the [`Drop`] fallback
    /// return within the deadline instead of hanging in a lazy writer drain.
    fn close_by(&mut self, deadline: Instant) -> bool {
        self.closed = true;
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.closed = true;
        }
        self.shared.work.notify_all();
        // R13 F2: wake any cap-loop waiter parked on a full queue as a
        // best-effort prompt; the R14 shutdown branch in `shed` does not rely
        // on this wake (it checks the closed/halt flags each iteration).
        self.shared.slot_freed.notify_all();
        // Queued bundles with confirmed bridge EOF can be reaped immediately
        // on this thread; this also makes the no-thread / spawn-failure case
        // drain what it safely can before the emptiness check. R12 F1/F2:
        // purge_eof confirms EOF directly (and shuts live bridges) instead
        // of relying on the relay having published Severed.
        let purged = self.purge_eof();
        for item in purged {
            item.reap();
        }
        if self.threads.is_empty() {
            // R14 M2: bounded zero-worker drain loop.
            loop {
                let purged = self.purge_eof();
                for item in purged {
                    item.reap();
                }
                // A spawn may now succeed (load/capacity changed); once a
                // worker exists, hand off to the normal wait+join path.
                self.ensure_reaper_capacity();
                if !self.threads.is_empty() {
                    break;
                }
                let (waiting_len, active) = {
                    let state = self
                        .shared
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    (state.waiting.len(), state.active)
                };
                if waiting_len == 0 && active == 0 {
                    return true;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                // Poll at ≤5 ms granularity: the expiry/abandon bound stays
                // tight while the loop never spins.
                std::thread::sleep(left.min(Duration::from_millis(5)));
            }
            if self.threads.is_empty() {
                // Deadline expired with no workers and items still queued:
                // drain the queue OUTSIDE the mutex and dispose each item.
                // `abandon_at_shutdown` repeats the authoritative EOF check
                // per item (reaping newly confirmed bundles, forgetting the
                // rest) and never blocks on an open bridge.
                let remaining: Vec<ShedItem> = {
                    let mut state = self
                        .shared
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    std::mem::take(&mut state.waiting).into_iter().collect()
                };
                if !remaining.is_empty() {
                    eprintln!(
                        "serve: shed reaper close deadline reached with {} \
                         queued lazy bundle(s) still unconfirmed; abandoning \
                         them without blocking on open bridges",
                        remaining.len()
                    );
                }
                for item in remaining {
                    item.abandon_at_shutdown();
                }
                self.shared.slot_freed.notify_all();
                return false;
            }
        }
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while !state.waiting.is_empty() || state.active > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Detach blocked reapers; never join an unbounded drain.
                self.threads.clear();
                return false;
            }
            state = self
                .shared
                .idle
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(state);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
        true
    }
}

impl ShedShared {
    /// One reaper worker's life: pop the next item under the lock and count it
    /// active, then run the blocking writer-drop OUTSIDE the mutex. The active
    /// guard balances the count on every exit (including panic unwind). The
    /// worker exits only once the pool is closed AND the queue is empty, so
    /// queued lazy cleanups are always attempted during a bounded close.
    fn run(self: &Arc<Self>) {
        loop {
            let item = {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if let Some(item) = state.waiting.pop_front() {
                        state.active += 1;
                        // R13 F2: the pop freed one queue slot; wake the
                        // bounded `shed` cap loop BEFORE the blocking reap so
                        // a full-queue caller is admitted promptly.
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
            let _active = ShedActiveGuard {
                shared: Arc::clone(self),
            };
            // `reap` releases the extracted writer (and thus the lazy body
            // reader) via `GuardedRequest::handle` before the in-flight guard
            // decrements; a blocked drain here only occupies this one reaper
            // thread. The abort handle drops with the consumed item.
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

/// The bounded, isolated 503 overload refusal pool (R4 WI-3). It is the
/// only place that answers [`BusyReply`] classes; the strictly-403
/// [`Refusals`] pool never sees a 503 and vice versa.
#[derive(Default)]
struct BusyRefusals {
    queue: Arc<BusyQueue>,
    /// Threads started so far.
    started: usize,
    /// R8 P2-4: per-connection in-flight tracker shared with the receive
    /// loop. `Default` yields a fresh tracker via `Arc::default`.
    in_flight: Arc<ConnectionInFlight>,
    /// R9 P1-2: off-thread cleanup for lazy-body shed bundles.
    shed_reaper: ShedReaper,
}

#[derive(Default)]
struct BusyQueue {
    state: Mutex<BusyState>,
    cond: Condvar,
}

#[derive(Default)]
struct BusyState {
    waiting: VecDeque<BusyItem>,
    closed: bool,
}

impl BusyRefusals {
    fn new(in_flight: Arc<ConnectionInFlight>) -> Self {
        Self {
            queue: Arc::new(BusyQueue::default()),
            started: 0,
            in_flight,
            shed_reaper: ShedReaper::new(),
        }
    }

    /// Test/legacy entry for the raw triple: wrap the request with a fresh
    /// guard for its connection and delegate to [`Self::refuse_guarded`].
    /// Production receive-loop paths build the [`GuardedRequest`] themselves
    /// and call `refuse_guarded` with the bundle intact.
    #[cfg(test)]
    fn refuse(&mut self, raw: BusyRequest) {
        let BusyRequest {
            request,
            reply,
            abort,
        } = raw;
        let guarded = GuardedRequest {
            request,
            _in_flight: self.in_flight.enter(abort.connection_id()),
        };
        self.refuse_guarded(guarded, reply, abort);
    }

    /// Hand one fully-bundled overload request to the pool (R9 P2-3). The
    /// bundle already holds this request's one in-flight count for
    /// `conn_id`. If the connection has ANOTHER request still in flight (a
    /// pipelined request behind this one), shed the bundle immediately: the
    /// ordered tiny_http writer could not deliver this 503 until the earlier
    /// request finished, and queueing would pin a busy worker on a stalled
    /// connection. Otherwise enqueue the item; when the queue is already at
    /// [`MAX_BUSY_QUEUE`], shed it the same way. The receive loop never blocks
    /// on a body cleanup and the queue stays bounded.
    fn refuse_guarded(
        &mut self,
        guarded: GuardedRequest,
        reply: BusyReply,
        abort: transport::TransportAbort,
    ) {
        let conn_id = abort.connection_id();
        if self.in_flight.count(conn_id) > 1 {
            self.shed(guarded, &abort, "busy-in-flight");
            return;
        }
        let mut state = self
            .queue
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.waiting.len() >= MAX_BUSY_QUEUE {
            // At cap: do not push. Drop the lock first (the abort ask and its
            // 50 ms gate wait must not hold the queue mutex), then shed.
            drop(state);
            self.shed(guarded, &abort, "busy-queue-full");
            return;
        }
        state.waiting.push_back(BusyItem {
            guarded,
            reply,
            abort,
        });
        drop(state);
        self.queue.cond.notify_one();
        if self.started < BUSY_REFUSERS {
            let queue = Arc::clone(&self.queue);
            let spawned = std::thread::Builder::new()
                .name("serve-busy".to_string())
                .spawn(move || queue.answer_all());
            match spawned {
                Ok(_) => self.started += 1,
                Err(error) => {
                    eprintln!("serve: no thread to answer busy refusals: {error}");
                }
            }
        }
    }

    /// Bounded shutdown of both the 503 answer pool and the R10 lazy shed
    /// reaper. The busy queue is closed (its workers finish answering queued
    /// items until their own drop); the shed reaper's [`ShedReaper::close_by`]
    /// drains/purges lazy cleanups until `deadline` and detaches blocked
    /// reaper threads on expiry. Returns the shed reaper's drained flag.
    fn close_by(&mut self, deadline: Instant) -> bool {
        self.queue
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.queue.cond.notify_all();
        self.shed_reaper.close_by(deadline)
    }

    /// Shed one refusal bundle off the receive path (R9 P1-2, R10 F1/F2,
    /// R12 F1/P1 + F2/P2 direct bridge-EOF guarantee). Ask the transport to
    /// sever within 50 ms — the wait is bounded and stays on the caller —
    /// then release the request's raw writer. A request with no lazy body
    /// drops O(1) inline; a lazy fixed-length/chunked/upgrade body whose
    /// `EqualReader` drop may drain the unread body off the bridge goes
    /// through the bounded multi-`ShedReaper` queue.
    ///
    /// R12 invariant: EVERY inline `ShedItem::reap()` on the receive thread
    /// is structurally gated on confirmed bridge EOF. After the 50 ms abort
    /// wait, `TransportAbort::ensure_bridge_eof` shuts a live bridge write
    /// side directly in O(1) (for 100% of real `BoundServer` connections
    /// `Relay::admit` installed `Some(Weak<TcpStream>)`), so even a stalled
    /// relay loop cannot leave an open bridge under the writer drop. Queued
    /// items are first swept by [`ShedReaper::purge_eof`] and reaped outside
    /// the mutex. When the incoming item has confirmed EOF and no reaper
    /// thread exists (real spawn failure or the test `fail_spawn` seam) or
    /// the queue is at the strict cap, it is reaped inline; otherwise it is
    /// parked and capacity is scaled. When EOF cannot be confirmed (only
    /// synthetic `bridge: None` test handles or an unexpected OS shutdown
    /// error), the item is ALWAYS parked — never inline-reaped — and the
    /// oldest-item eviction path was deleted entirely.
    fn shed(
        &mut self,
        guarded: GuardedRequest,
        abort: &transport::TransportAbort,
        context: &'static str,
    ) {
        let severed = abort.abort_within(Duration::from_millis(50));
        if !severed {
            eprintln!(
                "serve: busy refusal ({context}) did not sever within 50 ms; \
                 confirming bridge EOF directly"
            );
        }
        if !request_has_lazy_body(&guarded.request) {
            // R5 P1-1: extract the raw writer before dropping the Request so
            // `Request::drop` does not run tiny_http's blocking synthesized
            // 500 `respond_impl` path on the severed bridge; dropping the
            // extracted writer closes the stream.
            guarded.handle(|request| drop(request.into_writer()));
            return;
        }
        // R12 F1/F2 step (a): purge queued entries whose bridge EOF is
        // confirmed — the selector publishes the flag and shuts live bridges
        // directly. Their `EqualReader` drains end at EOF, so reap them here,
        // outside the reaper mutex.
        let purged = self.shed_reaper.purge_eof();
        for item in purged {
            item.reap();
        }
        let item = ShedItem {
            guarded: Some(guarded),
            abort: abort.clone(),
        };
        // R13 F3: confirm the INCOMING item's bridge EOF strictly from the
        // published flag / a direct write-side shutdown. The 50 ms `sever`
        // wait above only asks the relay to reach `Severed`; a severed gate
        // whose bridge EOF flag was never published (e.g. a synthetic
        // bridge-less handle, or a failed shutdown path) must NOT count as
        // confirmed EOF — `severed` is deliberately not OR-ed in here.
        let bridge_eof = abort.bridge_eof() || abort.ensure_bridge_eof();
        if bridge_eof {
            // R13 F2: attempt scale BEFORE the cap/empty decision so a spawn
            // is tried for the incoming item. If no worker exists afterwards
            // (a real spawn failure or the test `fail_spawn` seam), reap the
            // NEW item inline — bridge EOF is 100% confirmed so the drain is
            // immediate and `ShedItem::reap` is drop-safe. Otherwise the
            // strict `try_push_back` admits it only below the 64 cap; at the
            // cap it returns the item and this thread reaps it inline. The
            // queue can never hold 65 entries.
            self.shed_reaper.ensure_reaper_capacity();
            if self.shed_reaper.threads.is_empty() {
                item.reap();
                return;
            }
            match self.shed_reaper.try_push_back(item) {
                Ok(()) => {
                    self.shed_reaper.ensure_reaper_capacity();
                    return;
                }
                Err(item) => {
                    item.reap();
                    return;
                }
            }
        }
        // R13 F2: EOF unconfirmed — impossible for real BoundServer
        // connections (every production gate carries Some(Weak)); only
        // synthetic bridge-less test handles or an unexpected shutdown error
        // reach here. The incoming bundle is parked through a BOUNDED loop:
        // `try_push_back` rejects at the strict 64 cap and the caller waits
        // at most 10 ms for a worker pop / EOF purge to free a slot,
        // re-checks the incoming bridge EOF (a concurrent teardown may have
        // confirmed it), and sweeps queued EOF items for immediate reap.
        // NEVER inline-reap an unconfirmed item and NEVER grow `waiting` past
        // MAX_SHED_QUEUE.
        let mut pending = item;
        let mut logged_cap = false;
        loop {
            self.shed_reaper.ensure_reaper_capacity();
            match self.shed_reaper.try_push_back(pending) {
                Ok(()) => {
                    self.shed_reaper.ensure_reaper_capacity();
                    return;
                }
                Err(returned) => {
                    pending = returned;
                }
            }
            if !logged_cap {
                logged_cap = true;
                eprintln!(
                    "serve: busy refusal ({context}) shed queue at strict cap \
                     {MAX_SHED_QUEUE} with unconfirmed bridge EOF; bounded wait for a slot"
                );
            }
            // A concurrent relay teardown / direct shutdown may have confirmed
            // THIS item's bridge while we waited for the cap.
            if abort.bridge_eof() || abort.ensure_bridge_eof() {
                pending.reap();
                return;
            }
            // Sweep queued items whose bridges reached EOF; their removal frees
            // slots (and `purge_eof` notifies `slot_freed`).
            let purged = self.shed_reaper.purge_eof();
            if !purged.is_empty() {
                for done in purged {
                    done.reap();
                }
                continue;
            }
            // R14 M2: shutdown exit. A process drain latch (SIGTERM/SIGINT
            // `attach::drain_all`), this abort's relay door halted (`BoundServer`
            // drop / the deterministic test hook), or the reaper itself closed
            // means the receive thread must reach `ShedReaper::close_by` NOW
            // rather than park on the 10 ms slot condvar behind a full queue
            // with a stalled/spawn-less pool. Run the mandated final sequence:
            // one last incoming-EOF check, one more purge+reap sweep, and a
            // strict push retry (a purge may have freed a slot). If the item
            // is still unconfirmed and the queue is still full, abandon it
            // (EOF-confirmed -> safe reap; otherwise `mem::forget` the guarded
            // request so no blocking lazy drain runs here) and return.
            if attach::draining() || abort.door_halted() || self.shed_reaper.is_closed() {
                if abort.bridge_eof() || abort.ensure_bridge_eof() {
                    pending.reap();
                    return;
                }
                let purged = self.shed_reaper.purge_eof();
                for done in purged {
                    done.reap();
                }
                match self.shed_reaper.try_push_back(pending) {
                    Ok(()) => {
                        self.shed_reaper.ensure_reaper_capacity();
                        return;
                    }
                    Err(returned) => {
                        pending = returned;
                    }
                }
                eprintln!(
                    "serve: busy refusal ({context}) exiting shed cap loop at \
                     shutdown with queue full ({MAX_SHED_QUEUE}) and an \
                     unconfirmed bridge; abandoning the pending bundle"
                );
                pending.abandon_at_shutdown();
                return;
            }
            // No progress this round: park the caller for ≤10 ms until a
            // reaper pops a slot or close wakes the condvar. The wait is
            // bounded and the shutdown flags are re-checked at the top of the
            // next iteration.
            self.shed_reaper.wait_for_slot(Duration::from_millis(10));
        }
    }
}

impl Drop for BusyRefusals {
    fn drop(&mut self) {
        self.queue
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.queue.cond.notify_all();
    }
}

impl BusyQueue {
    /// One busy-refusal thread: answer items until the queue is closed and
    /// empty.
    fn answer_all(&self) {
        loop {
            let item = {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if let Some(item) = state.waiting.pop_front() {
                        break item;
                    }
                    if state.closed {
                        return;
                    }
                    state = self
                        .cond
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            Self::answer_one(item);
        }
    }

    /// Answer one overload item. A request whose body tiny_http has already
    /// buffered (no body, `Content-Length: 0`, or a small `Content-Length`
    /// without `Expect: 100-continue`) gets a normal keep-alive-capable plain
    /// 503 under a tokenized `abort_at` guard that is cleared by the guard's
    /// Drop; any request that may still carry a lazy body (Transfer-Encoding,
    /// large Content-Length, or `Expect: 100-continue`) gets the raw terminal
    /// `Connection: close` response with the close sentinel (R4 WI-2/WI-3,
    /// R5 P1-5).
    fn answer_one(item: BusyItem) {
        // R9 P2-3: the bundle stays intact; `GuardedRequest::handle` runs
        // the answer with the guard alive and releases the Request before the
        // guard's count decrement, including if the answer unwinds.
        let BusyItem {
            guarded,
            reply,
            abort,
        } = item;
        let message = reply.message();
        guarded.handle(|request| {
            if !request_has_lazy_body(&request) {
                let _guard = abort.arm_abort_at(Instant::now() + BUSY_REPLY_DEADLINE);
                let result =
                    request.respond(json_response_plain(503, &json!({ "error": message })));
                if let Err(error) = result {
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

/// R6 P1-2: mirror tiny_http 0.12 `new_request`'s `connection_upgrade`
/// predicate exactly (`tiny_http-0.12.0/src/request.rs:175-184`): the FIRST
/// `Connection` header (the iterator's `find`) whose value,
/// ASCII-lowercased, contains the substring `upgrade`. When this is true
/// tiny_http selects the raw source reader (`Box::new(source_data)`) instead
/// of a CL/TE body reader, so any declared body is left unread and a stalled
/// body/upgrade handshake can pin the connection.
pub(super) fn request_connection_upgrade(request: &Request) -> bool {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv("Connection"))
        .is_some_and(|header| {
            header
                .value
                .as_str()
                .to_ascii_lowercase()
                .contains("upgrade")
        })
}

/// Whether tiny_http 0.12 has NOT already buffered this request's body when
/// the handler runs, i.e. the body reader is lazy and a stalled body read can
/// pin the connection. Mirrors the reader selection in
/// `tiny_http-0.12.0/src/request.rs` (`new_request`): a `Connection: upgrade`
/// header selects the raw source reader first (R6 P1-2); any
/// `Transfer-Encoding` header selects the always-applied chunked decoder;
/// `body_length()` is the parsed first `Content-Length` (forced to `None`
/// when TE is present); `Some(1..=1024)` is eagerly read into a `Cursor`
/// unless the first `Expect` value is exactly `100-continue`
/// (ASCII case-insensitive, OWS trimmed); `Some(>1024)` uses the bounded
/// `EqualReader`; `None`/`Some(0)` yields an empty reader.
///
/// R5 P1-5: callers use this to decide whether an early refusal must take
/// the raw terminal-close path (which also arms the relay deadline and the
/// sentinel FSM) instead of an ordinary keep-alive `Response`.
pub(super) fn request_has_lazy_body(request: &Request) -> bool {
    if request_connection_upgrade(request) {
        return true;
    }
    let has_transfer_encoding = request
        .headers()
        .iter()
        .any(|header| header.field.equiv("Transfer-Encoding"));
    if has_transfer_encoding {
        return true;
    }
    match request.body_length() {
        None | Some(0) => false,
        Some(length) if length <= 1024 => request.headers().iter().any(|header| {
            header.field.equiv("Expect")
                && header
                    .value
                    .as_str()
                    .trim()
                    .eq_ignore_ascii_case("100-continue")
        }),
        Some(_) => true,
    }
}

/// Write a terminal response with an arbitrary JSON body through the raw
/// writer (R5 P1-5 generalization of [`respond_terminal_json`]).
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
        status,
        reason,
        &body,
        "application/json; charset=utf-8",
        &[],
        deadline,
    )
}

/// Write a terminal error response DIRECTLY to the request's raw writer with
/// an explicit `Connection: close` and the transport close sentinel appended
/// after the body (R4 WI-2; R5 P1-5 generalized for arbitrary status/reason/
/// body/content-type/extra headers such as `Allow` and
/// `WWW-Authenticate`).
///
/// tiny_http 0.12 silently drops response `Connection` headers
/// (`Response::add_header` filters hop-by-hop headers), so the literal
/// header must be emitted on the raw writer. The transport relay strips
/// the 45-byte `\x00spawn-close:<32 hex>` sentinel from the bridge stream
/// and then closes the client connection in order; the sentinel is never
/// visible on the wire to the client. For `HEAD` requests the body is
/// suppressed (but `Content-Length` still declares it) while the sentinel is
/// always written so the relay FSM closes. If the relay cannot begin the
/// terminal close (connection already gone / ask timeout), the request is
/// dropped and `Ok(())` returned: the transport has already severed the
/// client, so no answer is possible or needed.
// The eight parameters are the exact status/reason/body/content-type/header
// contract of a terminal raw response; grouping them into a struct would
// obscure the call sites that mirror the HTTP response grammar.
#[allow(clippy::too_many_arguments)]
fn respond_terminal_raw(
    request: Request,
    abort: &transport::TransportAbort,
    status: u16,
    reason: &str,
    body: &[u8],
    content_type: &str,
    extra_headers: &[(&str, &str)],
    deadline: Duration,
) -> Result<(), String> {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let is_head = *request.method() == Method::Head;
    let Some(sentinel) = abort.begin_terminal_close(Instant::now() + deadline) else {
        // R5 steer Fix 4: dropping the `Request` itself runs `Request::drop`
        // -> `respond_impl(500)`, which blocks on tiny_http's SequentialWriter
        // behind the winning worker of a concurrent pipelined-refusal race.
        // Taking the writer and dropping it closes the stream without that
        // synthetic 500 (the relay has already severed this client).
        drop(request.into_writer());
        return Ok(());
    };
    let mut writer = request.into_writer();
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Referrer-Policy: no-referrer\r\n\
         Connection: close\r\n"
    );
    for (name, value) in extra_headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    if let Some(link) = successor_link() {
        // `Header`'s Display is `Name: value`; it is a static-safe header.
        let _ = write!(head, "{link}\r\n");
    }
    let _ = write!(head, "Content-Length: {}\r\n\r\n", body.len());
    writer
        .write_all(head.as_bytes())
        .and_then(|()| {
            if is_head {
                Ok(())
            } else {
                writer.write_all(body)
            }
        })
        .and_then(|()| writer.write_all(sentinel.as_bytes()))
        .and_then(|()| writer.flush())
        .map_err(|error| format!("write terminal response: {error}"))?;
    drop(writer);
    Ok(())
}

/// Resolve the UI/API bearer token, preferring Keep's `$CREDENTIALS_DIRECTORY/spawn-serve.token`
/// when present and falling back to `SPAWN_SERVE_TOKEN`.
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

/// The token every API request must carry, if any: Keep's `spawn-serve.token`
/// credential file when delivered, else `SPAWN_SERVE_TOKEN`. An address that
/// is not loopback needs one.
fn access_token(address: &str, token: Option<String>) -> Result<Option<String>, String> {
    if let Some(token) = &token
        && !is_header_safe_token(token)
    {
        return Err(format!(
            "refusing to serve with this SPAWN_SERVE_TOKEN: a token is 1 to {MAX_TOKEN_LEN} \
             visible ASCII characters (no space, newline or other byte), so a browser can send \
             it as a header (web/src/token.ts holds the same rule)"
        ));
    }
    if token.is_none() && !is_loopback(address) {
        return Err(format!(
            "refusing to serve on {address} without SPAWN_SERVE_TOKEN; \
             bind 127.0.0.1 or set a token"
        ));
    }
    Ok(token)
}

/// `address` with an IPv4-mapped IPv6 address written as the IPv4 one, so
/// a dual-stack listener's peer compares with the kernel's IPv4 tables.
fn plain(address: SocketAddr) -> SocketAddr {
    match address {
        SocketAddr::V6(v6) => v6.ip().to_ipv4_mapped().map_or(address, |v4| {
            SocketAddr::new(std::net::IpAddr::V4(v4), v6.port())
        }),
        SocketAddr::V4(_) => address,
    }
}

/// One TCP socket of `/proc/net/tcp` or `/proc/net/tcp6`: its local and
/// remote address and the uid that owns it.
#[derive(Debug, PartialEq, Eq)]
struct ProcSocket {
    local: SocketAddr,
    remote: SocketAddr,
    uid: u32,
}

/// An address as `/proc/net/tcp{,6}` writes it: the address in hex, each
/// 32-bit word in the host's byte order, a colon, the port in hex.
fn proc_address(text: &str) -> Option<SocketAddr> {
    let (address, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |hex: &str| u32::from_str_radix(hex, 16).ok().map(u32::to_ne_bytes);
    let ip = match address.len() {
        8 => std::net::IpAddr::from(word(address)?),
        32 => {
            let mut bytes = [0u8; 16];
            for (index, chunk) in bytes.chunks_mut(4).enumerate() {
                chunk.copy_from_slice(&word(address.get(index * 8..index * 8 + 8)?)?);
            }
            std::net::IpAddr::from(bytes)
        }
        _ => return None,
    };
    Some(plain(SocketAddr::new(ip, port)))
}

/// The sockets of one `/proc/net/tcp{,6}` table: past the header line,
/// fields `sl local_address rem_address st tx:rx tr:when retrnsmt uid ...`.
/// A line that does not parse is skipped.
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

/// The uid that owns the client end of a connection from `peer` to this
/// server's `port`: the socket whose local address is `peer` and whose
/// remote port is `port`, in the kernel's `tables`.
fn peer_uid(peer: SocketAddr, port: u16, tables: &[String]) -> Option<u32> {
    let peer = plain(peer);
    tables
        .iter()
        .flat_map(|table| proc_sockets(table))
        .find(|socket| socket.local == peer && socket.remote.port() == port)
        .map(|socket| socket.uid)
}

/// The uid this server runs as; none without `/proc`, where no socket's
/// uid can be read either. Not the owner of `/proc/self`: the server is
/// not dumpable ([`spawn_host::undumpable`]), and that makes root own its
/// `/proc/<pid>`.
fn owner_uid() -> Option<u32> {
    std::path::Path::new("/proc/self")
        .exists()
        .then(spawn_host::current_uid)
}

/// Whether a request from `peer` reads without the token: only with
/// `SPAWN_SERVE_LOCAL_OPEN=1` (`enabled`), from loopback, and from a socket
/// the owner's uid holds. Another user on this machine reaches loopback too;
/// a peer whose uid is unknown (no `/proc`, no matching socket) is not
/// exempt.
fn local_exemption(
    enabled: bool,
    peer: Option<SocketAddr>,
    peer_uid: Option<u32>,
    owner: Option<u32>,
) -> bool {
    enabled
        && peer.is_some_and(|peer| plain(peer).ip().is_loopback())
        && owner.is_some()
        && peer_uid == owner
}

/// [`local_exemption`] for a request from `peer` to this server's
/// `shared`, with the uids read from `/proc`.
fn owners_own_request(peer: Option<SocketAddr>, shared: &Shared) -> bool {
    shared.local_open && owners_client(peer, shared.port)
}

/// Whether the client end of a connection from `peer` to this server's
/// `port` is a loopback socket the owner's uid holds, by `/proc` (none
/// without it): [`local_exemption`] whatever `SPAWN_SERVE_LOCAL_OPEN` says.
fn owners_client(peer: Option<SocketAddr>, port: Option<u16>) -> bool {
    let tables: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect();
    let uid = peer
        .zip(port)
        .and_then(|(peer, port)| peer_uid(peer, port, &tables));
    local_exemption(true, peer, uid, owner_uid())
}

/// One network of `SPAWN_SERVE_OPEN_NETWORKS`: an address and how many of
/// its leading bits a client's address must share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Network {
    address: std::net::IpAddr,
    prefix: u8,
}

impl Network {
    /// Whether `ip` lies in this network. An IPv4 address mapped into IPv6
    /// is compared as the IPv4 address it is.
    fn contains(&self, ip: std::net::IpAddr) -> bool {
        use std::net::IpAddr;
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

/// `SPAWN_SERVE_OPEN_NETWORKS` (`text`): comma-separated CIDRs, IPv4 or
/// IPv6 (`192.168.31.0/24`, `fd00::/8`); an address without `/` is that one
/// address. Unset or empty: none. A malformed entry stops `serve` from
/// starting rather than opening more or less than the owner wrote. A
/// network as wide as the whole address space (`/0`) is refused: that is
/// no token at all.
fn open_networks(text: Option<&str>) -> Result<Vec<Network>, String> {
    let mut networks = Vec::new();
    for entry in text.unwrap_or_default().split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let refuse = |why: &str| {
            format!("refusing to serve: SPAWN_SERVE_OPEN_NETWORKS entry {entry:?} {why}")
        };
        let (address, prefix) = entry
            .split_once('/')
            .map_or((entry, None), |(address, prefix)| (address, Some(prefix)));
        let address: std::net::IpAddr = address
            .parse()
            .map_err(|_| refuse("is not an IP address or CIDR"))?;
        let width: u8 = if address.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => width,
            Some(prefix) => prefix
                .parse::<u8>()
                .ok()
                .filter(|prefix| *prefix <= width)
                .ok_or_else(|| refuse("has no valid prefix length"))?,
        };
        if prefix == 0 {
            return Err(refuse("opens every address: set no token instead of that"));
        }
        networks.push(Network { address, prefix });
    }
    Ok(networks)
}

/// Whether a request from `peer` reads without the token because it comes
/// from an open network (`SPAWN_SERVE_OPEN_NETWORKS`): its address lies in
/// one of `open`, its `Host` is an IP address inside one of them with this
/// server's `port` (an IP literal: a page that rebinds its own name to this
/// host sends that name, so it reads nothing), and its `Origin`, if any, is
/// that same host over http.
fn open_network_request(
    peer: Option<SocketAddr>,
    host: Option<&str>,
    origin: Option<&str>,
    port: Option<u16>,
    open: &[Network],
) -> bool {
    let inside = |ip: std::net::IpAddr| open.iter().any(|network| network.contains(ip));
    let (Some(peer), Some(host), Some(port)) = (peer, host, port) else {
        return false;
    };
    if !inside(plain(peer).ip()) {
        return false;
    }
    let named: Option<SocketAddr> = authority(host).parse().ok();
    if !named.is_some_and(|named| named.port() == port && inside(named.ip())) {
        return false;
    }
    let host = authority(host);
    origin.is_none_or(|origin| {
        origin
            .trim()
            .strip_prefix("http://")
            .is_some_and(|rest| authority(rest) == host)
    })
}

/// Longest token `serve` accepts, and the UI sends.
const MAX_TOKEN_LEN: usize = 512;

/// Whether `token` is one the UI can send as `Authorization: Bearer`:
/// 1 to [`MAX_TOKEN_LEN`] visible ASCII characters (`web/src/token.ts`,
/// `TOKEN_PATTERN`, is the same rule).
fn is_header_safe_token(token: &str) -> bool {
    (1..=MAX_TOKEN_LEN).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Whether every address `address` resolves to is a loopback one. An
/// address that does not resolve counts as public.
fn is_loopback(address: &str) -> bool {
    let Ok(resolved) = std::net::ToSocketAddrs::to_socket_addrs(address) else {
        return false;
    };
    let resolved: Vec<std::net::SocketAddr> = resolved.collect();
    !resolved.is_empty() && resolved.iter().all(|socket| socket.ip().is_loopback())
}

/// The `Host` values that name this server on `port`: the loopback names,
/// and the address it was told to bind unless that is a wildcard. Each is
/// lowercase `host:port`.
fn server_hosts(address: &str, port: u16) -> Vec<String> {
    let mut hosts: Vec<String> = ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .map(|host| format!("{host}:{port}"))
        .collect();
    let bound = address
        .rsplit_once(':')
        .map_or(address, |(host, _)| host)
        .to_ascii_lowercase();
    let wildcard = bound
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_unspecified());
    if !bound.is_empty() && !wildcard {
        let named = format!("{bound}:{port}");
        if !hosts.contains(&named) {
            hosts.push(named);
        }
    }
    hosts
}

/// `authority` (a `Host` value, or an origin without its scheme) as
/// lowercase `host:port`, port 80 when it names none.
fn authority(text: &str) -> String {
    let text = text.trim().to_ascii_lowercase();
    let has_port = match text.rfind(']') {
        Some(close) => text[close..].contains(':'),
        None => text.contains(':'),
    };
    if has_port { text } else { format!("{text}:80") }
}

/// Whether a request with these `Host` and `Origin` headers may be served
/// without the token: its `Host` names this server (`hosts`, from
/// [`server_hosts`]) and its `Origin`, if any, is that same host over http.
/// A page that rebinds its own name to 127.0.0.1 sends its own name as the
/// `Host`; a page on another origin sends that origin.
fn tokenless_request(host: Option<&str>, origin: Option<&str>, hosts: &[String]) -> bool {
    let Some(host) = host.map(authority) else {
        return false;
    };
    if !hosts.contains(&host) {
        return false;
    }
    origin.is_none_or(|origin| {
        origin
            .trim()
            .strip_prefix("http://")
            .is_some_and(|rest| authority(rest) == host)
    })
}

/// The value of `request`'s header `name`, if it has one.
fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str())
}

/// Every value of `request`'s header `name`, its field lines joined as one
/// list (`a, b`), as HTTP reads a field sent on several lines (RFC 9110
/// §5.3), or `None` without one: `Cache-Control: max-age=1` and a later
/// `Cache-Control: no-cache` say both.
fn header_list(request: &Request, name: &'static str) -> Option<String> {
    let values: Vec<&str> = request
        .headers()
        .iter()
        .filter(|header| header.field.equiv(name))
        .map(|header| header.value.as_str())
        .collect();
    (!values.is_empty()).then(|| values.join(", "))
}

/// Extract an explicitly presented credential (`Authorization: Bearer` takes priority over `?token=`).
fn presented_token<'a>(request: &'a Request, query: &'a str) -> Option<&'a str> {
    let bearer = header(request, "Authorization").and_then(|value| {
        let (scheme, rest) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim())
    });
    bearer.or_else(|| parameter(query, "token"))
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
    let mut map = AMBIENT_READER_POOLS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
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
    let mut slot = pool.acquire().map_err(|e| e.to_string())?;
    slot.ensure_connected().map_err(|e| e.to_string())?;
    Ok(PooledStore { slot: Some(slot) })
}

pub(super) fn run_with_reader_pool_status<T>(
    pool: &Arc<ipc::RoleConnPool>,
    acquire_upfront: bool,
    mut f: impl FnMut() -> T,
    is_backend_failure: impl Fn(&T) -> bool,
    busy_fallback: impl FnOnce(ipc::PoolError) -> T,
) -> T {
    struct Reset(Option<ReaderContext>);
    impl Drop for Reset {
        fn drop(&mut self) {
            READER_CONTEXT.with(|cell| *cell.borrow_mut() = self.0.take());
        }
    }
    for attempt in 0..2 {
        let initial_slot = if acquire_upfront {
            match pool.acquire() {
                Ok(slot) => Some(slot),
                Err(err) => return busy_fallback(err),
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
        let _reset = Reset(prev);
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

/// Run `f` with an explicit `spawn_reader` database URL override (used by tests
/// so worker threads never read ambient `SPAWN_DATABASE_URL`).
#[cfg(test)]
pub(super) fn with_reader_url<T>(url: &str, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<ReaderContext>);
    impl Drop for Reset {
        fn drop(&mut self) {
            READER_CONTEXT.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let prev = READER_CONTEXT.with(|slot| {
        slot.borrow_mut()
            .replace(ReaderContext::UrlOverride(url.to_string()))
    });
    let _reset = Reset(prev);
    f()
}

/// Which database this thread's reads go to, as a key: its pool's target
/// (a hash of its URL), the test's URL's, or 0 for the process's own
/// (`SPAWN_DATABASE_URL`). input_cache.rs keeps each input per target.
pub(super) fn reader_target() -> u64 {
    READER_CONTEXT.with(|cell| match cell.borrow().as_ref() {
        Some(ReaderContext::Pooled { pool, .. }) => pool.target(),
        #[cfg(test)]
        Some(ReaderContext::UrlOverride(url)) => ipc::target_of(url),
        None => 0,
    })
}

/// Give the reader connection this thread keeps for its request (one not in
/// use: [`PooledStore`] parks it on drop) back to its pool. A read that
/// waits for another's load of a kept input (input_cache.rs) holds no
/// connection while it waits; the request's next read takes one again.
pub(super) fn give_back_reader() {
    READER_CONTEXT.with(|cell| {
        if let Some(ReaderContext::Pooled { parked, .. }) = cell.borrow_mut().as_mut() {
            drop(parked.take());
        }
    });
}

/// The dashboard's connection: checked out from the active unified
/// `RoleConnPool` as the read-only `spawn_reader` login, never the controller's.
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
                None => pool.acquire().map_err(|e| e.to_string())?,
            };
            slot.ensure_connected().map_err(|e| e.to_string())?;
            let reused = slot.was_reused();
            if reused {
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

fn stream_pools(shared: &Shared) -> Result<Option<Arc<ipc::ServePools>>, String> {
    shared.pools.clone()
}

fn human_pool(shared: &Shared) -> Result<Arc<ipc::RoleConnPool>, (u16, String)> {
    match &shared.pools {
        Ok(Some(pools)) => pools
            .human
            .clone()
            .ok_or_else(|| (500, "SPAWN_DATABASE_URL is not set".to_string())),
        Ok(None) => Err((500, "SPAWN_DATABASE_URL is not set".to_string())),
        Err(err) => Err((500, err.clone())),
    }
}

fn checkout_human(shared: &Shared) -> Result<ipc::CheckedOutConn, (u16, String)> {
    human_pool(shared)?
        .checkout_verified()
        .map_err(ipc::PoolError::status_and_message)
}

/// Closed denial reason returned by [`access`] before mapping to HTTP 401 vs 403.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AccessDenied {
    Unauthorized,
    UnauthorizedInvalidCookie,
    ForbiddenHostOrOrigin,
}

/// Resolve the closed authorization principal for one HTTP/SSE request.
/// Explicitly presented credentials (Bearer/`?token=` or `spawn_device_token` cookie)
/// never silently fall back to `LocalOwner`. A device credential is verified
/// from where `lookup` says. A cookie the store has refused is cleared
/// ([`AccessDenied::UnauthorizedInvalidCookie`]); one the store could not be
/// asked about is refused and kept, since nothing is known against it.
fn access(
    request: &Request,
    query: &str,
    shared: &Shared,
    lookup: device_auth::DeviceLookup,
) -> Result<AuthPrincipal, AccessDenied> {
    let host = header(request, "Host");
    let origin = header(request, "Origin");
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
        if let Some(principal) =
            auth_token::authenticate_bearer(raw, master, auth_token::current_epoch_secs().ok())
        {
            return Ok(principal);
        }
        if let device_auth::DeviceVerdict::Active(principal) =
            device_auth::verify_device_credential(raw, shared, false, lookup)
        {
            return Ok(principal);
        }
        return Err(AccessDenied::Unauthorized);
    }
    if let Some(raw_cookie) = cookie_token {
        return match device_auth::verify_device_credential(raw_cookie, shared, true, lookup) {
            device_auth::DeviceVerdict::Active(principal) => Ok(principal),
            device_auth::DeviceVerdict::Rejected => Err(AccessDenied::UnauthorizedInvalidCookie),
            device_auth::DeviceVerdict::Unavailable => Err(AccessDenied::Unauthorized),
        };
    }
    ((named && owners_own_request(peer, shared))
        || open_network_request(peer, host, origin, shared.port, &shared.open))
    .then_some(AuthPrincipal::LocalOwner)
    .ok_or(AccessDenied::Unauthorized)
}

/// Every canonical API route `spawn serve` answers: its method (`GET`
/// takes HEAD too) and its path pattern, where a `<name>` segment is any one
/// segment that is not empty. `handle()` and `reader()` dispatch on these
/// patterns only, and the test `routes_match_docs_api_md` keeps
/// docs/api.md's tables equal to this one. No two patterns fit one path.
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
    ("POST", "/api/features/scan"),
    ("POST", "/api/features/associate"),
    ("POST", "/api/automations/act"),
];

/// The legacy spelling of each renamed route and the canonical pattern it
/// answers as (the same `<name>`s). A request to a legacy path is answered
/// exactly as its canonical path is, plus `Link: <canonical>;
/// rel="successor-version"`; the first one of each spelling is logged.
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

/// The segments of `path` that `pattern`'s `<name>`s stand for, in order,
/// when `path` fits it (as [`ROUTES`] says), else `None`.
fn fit<'a>(pattern: &str, path: &'a str) -> Option<Vec<&'a str>> {
    let mut wanted = pattern.split('/');
    let mut given = path.split('/');
    let mut values = Vec::new();
    loop {
        match (wanted.next(), given.next()) {
            (None, None) => return Some(values),
            (Some(want), Some(segment)) if want.starts_with('<') && want.ends_with('>') => {
                if segment.is_empty() {
                    return None;
                }
                values.push(segment);
            }
            (Some(want), Some(segment)) if want == segment => {}
            _ => return None,
        }
    }
}

/// The route `path` names: its method, pattern and the values of the
/// pattern's `<name>`s.
pub(super) fn route(path: &str) -> Option<(&'static str, &'static str, Vec<&str>)> {
    ROUTES
        .iter()
        .find_map(|(method, pattern)| fit(pattern, path).map(|values| (*method, *pattern, values)))
}

/// The canonical path a legacy `path` answers as, with the legacy pattern
/// it fits, or `None` for a path that is no legacy alias.
fn canonical(path: &str) -> Option<(String, &'static str)> {
    ALIASES.iter().find_map(|(legacy, successor)| {
        let values = fit(legacy, path)?;
        let mut values = values.into_iter();
        let rewritten: Vec<&str> = successor
            .split('/')
            .map(|segment| {
                if segment.starts_with('<') {
                    values.next().unwrap_or(segment)
                } else {
                    segment
                }
            })
            .collect();
        Some((rewritten.join("/"), *legacy))
    })
}

std::thread_local! {
    /// The canonical path of the legacy request this thread is answering,
    /// if it is one: every response sent meanwhile names it ([`Successor`]).
    static SUCCESSOR: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// While alive, this thread's responses carry `Link: <path>;
/// rel="successor-version"` (one request is answered on one thread).
struct Successor;

impl Successor {
    fn new(path: String) -> Self {
        SUCCESSOR.with(|successor| *successor.borrow_mut() = Some(path));
        Successor
    }
}

impl Drop for Successor {
    fn drop(&mut self) {
        SUCCESSOR.with(|successor| successor.borrow_mut().take());
    }
}

/// The `Link` header naming the canonical path of the legacy request this
/// thread answers, if it is answering one whose path is safe in a header
/// ([`linkable`]); otherwise none, though the request is still answered as
/// its canonical path.
fn successor_link() -> Option<Header> {
    SUCCESSOR.with(|successor| {
        successor
            .borrow()
            .as_deref()
            .filter(|path| linkable(path))
            .and_then(|path| {
                Header::from_bytes("Link", format!("<{path}>; rel=\"successor-version\"")).ok()
            })
    })
}

/// Whether `path` may go into a `Link` header as `<path>`: graphic ASCII
/// only (no CR, LF, space or other control byte, which would split the
/// response) and none of `<`, `>` or `"`, which would end the URI
/// reference or open a parameter of the client's choosing.
fn linkable(path: &str) -> bool {
    !path.is_empty()
        && path
            .bytes()
            .all(|byte| (0x21..=0x7E).contains(&byte) && !matches!(byte, b'<' | b'>' | b'"'))
}

/// The legacy spellings already logged by this process: each once.
static LOGGED_ALIASES: std::sync::Mutex<BTreeSet<&'static str>> =
    std::sync::Mutex::new(BTreeSet::new());

/// The log line of the `legacy` spelling: its pattern and its canonical
/// pattern, both from [`ALIASES`], never a byte of the request.
fn alias_log_line(legacy: &'static str) -> String {
    let successor = ALIASES
        .iter()
        .find(|(pattern, _)| *pattern == legacy)
        .map_or("?", |(_, successor)| *successor);
    format!(
        "serve: legacy path {legacy} answered as {successor} (logged once; docs/api.md lists \
         the canonical routes)"
    )
}

/// Log the first request of the `legacy` spelling (its pattern only).
fn log_alias(legacy: &'static str) {
    let first = LOGGED_ALIASES
        .lock()
        .is_ok_and(|mut logged| logged.insert(legacy));
    if first {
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

/// The server's reader pool, when it has one.
fn reader_pool(shared: &Shared) -> Option<&Arc<ipc::RoleConnPool>> {
    shared
        .pools
        .as_ref()
        .ok()?
        .as_ref()
        .map(|pools| &pools.reader)
}

/// `f` with its reads through `pool` (leased at the first, not up front)
/// when there is one, else through the ambient store.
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

fn busy_answer(err: ipc::PoolError) -> answers::Answer {
    let (status, msg) = err.status_and_message();
    answers::Answer::new(status, json!({ "error": msg }).to_string(), None)
}

/// How long one read of the store's [`ServeWatermark`] serves every stamp.
const WATERMARK_TTL: Duration = Duration::from_millis(150);

/// The store's watermark, read at most once per [`WATERMARK_TTL`] (its
/// readers in the meantime wait for and share that read); `None` when it
/// cannot be read.
fn serve_watermark(pool: Option<&Arc<ipc::RoleConnPool>>) -> Option<ServeWatermark> {
    static KEPT: Mutex<Option<(Instant, ServeWatermark)>> = Mutex::new(None);
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, mark)) = *kept
        && at.elapsed() < WATERMARK_TTL
    {
        return Some(mark);
    }
    let read = || open_store().and_then(|store| store.serve_watermark());
    let mark = with_reader(pool, read, |_| false, |err| Err(err.to_string())).ok()?;
    *kept = Some((Instant::now(), mark));
    Some(mark)
}

/// When the trust anchors file was last written, in nanoseconds (0 for
/// none): `/api/features`' chain proofs follow it.
fn trust_anchors_mtime_ns() -> i64 {
    crate::config::env_value("SPAWN_TRUST_ANCHORS_FILE")
        .and_then(|path| std::fs::metadata(path).ok()?.modified().ok())
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
        })
}

/// A shared board's answer ([`answers::shared`]) at `path` with `query`:
/// kept, revalidated by its stamp ([`answers::valid_for`]), or computed
/// with its reads through `pool`. A watermark that cannot be read leaves
/// the answer unstamped (shared [`answers::SHARE_FOR`] alone).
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
        let anchors = if path == "/api/features" {
            trust_anchors_mtime_ns()
        } else {
            0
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

/// Compute the boards a page opens on, on a thread of their own, so the
/// first read after a start finds them kept.
fn warm_boards(pools: Option<Arc<ipc::ServePools>>) {
    std::thread::spawn(move || {
        let pool = pools.as_ref().map(|pools| &pools.reader);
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

/// `GET /api/stream`, its principal resolved against the store itself. Every
/// other request is over once it is answered, so the few seconds a device's
/// verification is cached bound what a revoked device still gets. A stream
/// goes on receiving events for as long as its window lasts, so it is
/// admitted only on the store's own answer: a device revoked by another
/// process (the CLI, a second server), which this process's cache has not
/// heard of, is refused as its stream opens or reconnects, and dropped from
/// the cache.
fn admit_stream(request: Request, query: &str, shared: &Shared) -> Result<(), String> {
    match access(
        &request,
        query,
        shared,
        device_auth::DeviceLookup::Authoritative,
    ) {
        Ok(principal) => stream::stream(request, query, &principal, shared),
        Err(reason) => refuse(request, reason),
    }
}

#[allow(clippy::too_many_lines)] // R10 F4: route dispatch carries the GuardedRequest handoff
fn handle_api_request(
    guarded: GuardedRequest,
    path: &str,
    query: &str,
    shared: &Shared,
) -> Result<Option<GuardedRequest>, String> {
    // Allow clearing stale/revoked device cookies unconditionally before failing closed in access().
    if path == "/api/auth/logout" {
        return guarded
            .handle(|request| device_auth::handle_logout(request, query, shared))
            .map(|()| None);
    }
    // Observe WebSocket attach routes do their own Authoritative auth (ticket
    // redemption or bearer/cookie) and must precede the Cached access and the
    // read-only POST guard: ticket minting is a POST a read-only viewer may use.
    // R10 F4: the intact bundle (with its in-flight guard) crosses into
    // attach and, for the stream route, into GuardedUpgrade.
    if attach::is_attach_path(path) {
        return attach::handle_route(guarded, path, query, shared).map(|()| None);
    }
    let access = match access(
        guarded.request(),
        query,
        shared,
        device_auth::DeviceLookup::Cached,
    ) {
        Ok(principal) => principal,
        Err(reason) => {
            return guarded
                .handle(|request| refuse(request, reason))
                .map(|()| None);
        }
    };
    if let Some(auth_route) = device_auth::parse_auth_route(path) {
        return guarded
            .handle(|request| {
                device_auth::respond_auth_route(request, auth_route, query, &access, shared)
            })
            .map(|()| None);
    }
    if !access.can_mutate() && !matches!(guarded.request().method(), Method::Get | Method::Head) {
        return guarded.handle(refuse_readonly_mutation).map(|()| None);
    }
    if path == "/api/features/truth" || path == "/api/episodes" {
        if !matches!(guarded.request().method(), Method::Get | Method::Head) {
            return guarded
                .handle(|request| {
                    request
                        .respond(not_allowed("GET"))
                        .map_err(|error| error.to_string())
                })
                .map(|()| None);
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
        return guarded
            .handle(|request| answers::respond(request, &answer, if_none_match.as_deref()))
            .map(|()| None);
    }
    if is_storage_read_route(path) {
        return guarded
            .handle(|request| respond_storage_read(request, path, query, shared))
            .map(|()| None);
    }
    if path == "/api/hardware" {
        if !matches!(guarded.request().method(), Method::Get | Method::Head) {
            return guarded
                .handle(|request| {
                    request
                        .respond(not_allowed("GET"))
                        .map_err(|error| error.to_string())
                })
                .map(|()| None);
        }
        let answer = with_shared_reader(
            shared,
            || hardware::hardware_answer(query),
            |a| a.status == 500,
            busy_answer,
        );
        let if_none_match = header(guarded.request(), "If-None-Match").map(str::to_string);
        return guarded
            .handle(|request| answers::respond(request, &answer, if_none_match.as_deref()))
            .map(|()| None);
    }
    if path == "/api/home" {
        if !matches!(guarded.request().method(), Method::Get | Method::Head) {
            return guarded
                .handle(|request| {
                    request
                        .respond(not_allowed("GET"))
                        .map_err(|error| error.to_string())
                })
                .map(|()| None);
        }
        let accepted =
            answers::accepted_age(header_list(guarded.request(), "Cache-Control").as_deref());
        let answer = shared_answer(
            path,
            query,
            accepted,
            reader_pool(shared),
            shared.gateway_bridge.as_ref(),
        );
        let if_none_match = header(guarded.request(), "If-None-Match").map(str::to_string);
        return guarded
            .handle(|request| answers::respond(request, &answer, if_none_match.as_deref()))
            .map(|()| None);
    }
    if let Some(agent_route) = parse_agent_route(path) {
        return guarded
            .handle(|request| respond_agent_route(request, agent_route, query, &access, shared))
            .map(|()| None);
    }
    let Some((method, pattern, values)) = route(path) else {
        return guarded
            .handle(|request| static_file(request, &shared.web, path))
            .map(|()| None);
    };
    let id = values.first().copied().unwrap_or_default();
    match pattern {
        "/api/sessions/<id>/input" => {
            return guarded
                .handle(|request| input(request, id, &access, shared))
                .map(|()| None);
        }
        "/api/sessions/<id>/key" => {
            return guarded
                .handle(|request| key(request, id, &access, shared))
                .map(|()| None);
        }
        "/api/missions/<id>/resume" => {
            return guarded
                .handle(|request| resume(request, id, &access, shared))
                .map(|()| None);
        }
        "/api/missions/<id>/pause" => {
            return guarded
                .handle(|request| pause(request, id, &access, shared))
                .map(|()| None);
        }
        "/api/sessions/<id>/restart" => {
            return guarded
                .handle(|request| moved(request, id, "restart", &access, shared))
                .map(|()| None);
        }
        "/api/sessions/<id>/reassign" => {
            return guarded
                .handle(|request| moved(request, id, "reassign", &access, shared))
                .map(|()| None);
        }
        "/api/sessions/<id>/side-chat" => {
            return guarded
                .handle(|request| side_chat::respond(request, id, &access, shared))
                .map(|()| None);
        }
        "/api/master/message" => {
            return guarded
                .handle(|request| master_message(request, &access, shared))
                .map(|()| None);
        }
        "/api/stream" => {
            return guarded
                .handle(|request| admit_stream(request, query, shared))
                .map(|()| None);
        }
        "/api/approvals/<session_id>/act" => {
            return guarded
                .handle(|request| approvals::act(request, id, &access, shared))
                .map(|()| None);
        }
        "/api/attention/triage" => {
            return guarded
                .handle(|request| attention_triage::respond(request, &access, shared))
                .map(|()| None);
        }
        "/api/automations/act" => {
            return guarded
                .handle(|request| automations::respond(request, &access, shared))
                .map(|()| None);
        }
        "/api/tasks/<n>/checkpoints/action" => {
            return guarded
                .handle(|request| checkpoints::respond(request, id, &access, shared))
                .map(|()| None);
        }
        "/api/features/scan" => {
            return guarded
                .handle(|request| feature_scan_post(request, query, &access, shared))
                .map(|()| None);
        }
        "/api/features/associate" => {
            return guarded
                .handle(|request| feature_associate_post(request, query, &access, shared))
                .map(|()| None);
        }
        _ => {}
    }
    debug_assert_eq!(method, "GET", "every POST route is answered above");
    if !matches!(guarded.request().method(), Method::Get | Method::Head) {
        return guarded
            .handle(|request| {
                request
                    .respond(not_allowed("GET"))
                    .map_err(|error| error.to_string())
            })
            .map(|()| None);
    }
    if path == "/api/features/coverage" && mission_query(query).is_some() {
        return guarded
            .handle(|request| feature_coverage_mission_get(request, query, shared))
            .map(|()| None);
    }
    // The request was not consumed by an API branch: hand the intact bundle
    // back so `handle_guarded` runs the common PWA/static/answers tail inside
    // `GuardedRequest::handle` (R10 F4).
    Ok(Some(guarded))
}

/// Run one request through [`handle`] at a panic boundary (issue #444).
///
/// The RAII [`server_error::RequestScope`] attributes the raw target route
/// to the thread-local panic slot and marks this thread as inside a captured
/// request for the chained panic hook: the hook stores the panic note but
/// does NOT forward the raw payload to the previous stderr/journald hook, so
/// a secret inside a panic message cannot reach the logs raw. The boundary
/// records a redacted `server_error` spool record with status 500 and logs
/// only the redacted summary returned by the core plus the sanitized route.
/// The route is re-read from the thread-local after the unwind so a panic
/// after [`handle`]'s canonical-path refinement folds to the canonical key.
/// The `Request` owned by the unwinding closure is dropped unanswered, and
/// tiny_http answers that drop with 500, so the connection still gets a
/// safe response and the worker thread survives. The scope clears the route
/// and capture flag on normal return *and* during unwinding, so a reused
/// worker thread never leaks attribution. The boundary never returns an
/// error for a caught panic.
fn handle_captured(guarded: GuardedRequest, shared: &Arc<Shared>) -> Result<(), String> {
    let raw_route = guarded.request().url().to_owned();
    let _scope = server_error::enter_request_scope(&raw_route);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle_guarded(guarded, shared)
    }));
    match outcome {
        Ok(result) => result,
        Err(payload) => {
            let route = server_error::current_route().unwrap_or(raw_route);
            let redacted =
                server_error::capture_panic(ServerErrorService::SpawnServe, &route, &*payload);
            eprintln!(
                "serve: request handler panicked on {}; answered 500: {redacted}",
                server_error::sanitize_route(&route)
            );
            Ok(())
        }
    }
}

/// Production request chain with the intact [`GuardedRequest`] bundle (R10
/// F4). The bundle stays wrapped through routing and into the attach
/// handoff; branches that fully answer the request run their handler inside
/// [`GuardedRequest::handle`], and an API branch that does not consume the
/// request returns the bundle for the common PWA/static/answers tail.
fn handle_guarded(guarded: GuardedRequest, shared: &Shared) -> Result<(), String> {
    // The receive loop refuses a request with no client before it admits
    // any (`serve_requests_with_queue`). One found here had a client then
    // and has none now: its listener stopped while it waited, and its
    // client was closed with it. Nothing is served to it either.
    if shared.peers.client(guarded.request()).is_none() {
        return guarded.handle(forbid_past_the_listener);
    }
    let url = guarded.request().url().to_string();
    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path, query),
        None => (url.as_str(), ""),
    };
    // A legacy path answers as its canonical one, from the first guard to
    // the shared answer's key, so both spellings share one answer.
    let rewritten = canonical(path);
    let _successor = rewritten.as_ref().map(|(successor, legacy)| {
        log_alias(legacy);
        Successor::new(successor.clone())
    });
    let path = rewritten
        .as_ref()
        .map_or(path, |(successor, _)| successor.as_str());
    // Refine the thread-local route attribution to the canonical path so
    // legacy aliases and their successors fold to one fingerprint.
    server_error::set_current_route(Some(path));
    let guarded = if path.starts_with("/api/") {
        let Some(guarded) = handle_api_request(guarded, path, query, shared)? else {
            return Ok(());
        };
        guarded
    } else {
        if !matches!(guarded.request().method(), Method::Get | Method::Head)
            && matches!(
                access(guarded.request(), query, shared, device_auth::DeviceLookup::Cached),
                Ok(ref p) if !p.can_mutate()
            )
        {
            return guarded.handle(refuse_readonly_mutation);
        }
        guarded
    };
    // The common tail owns the Request inside `GuardedRequest::handle`; the
    // guard releases only after the answer (and its writer) is gone.
    // origin/main #313 freshness/cache-control logic is kept verbatim inside
    // the R10 guarded wrap (R11 main-sync conflict resolution).
    guarded.handle(|request| {
        // The PWA shell is the binary's own (serve/pwa.rs), whatever the
        // built directory holds.
        if let Some(asset) = pwa::asset(path) {
            return pwa::respond(request, asset, &shared.web);
        }
        // How old a shared answer the request accepts, and so how old a kept
        // input of its read may be (input_cache.rs).
        let accepted = answers::accepted_age(header_list(&request, "Cache-Control").as_deref());
        let freshness = Freshness::of(accepted);
        if reader(path, query, freshness).is_none() {
            return static_file(request, &shared.web, path);
        }
        // A board's answer may be one computed for another page this second
        // (answers::SHARE_FOR), when the request accepts one that old; any
        // other is read now. A malformed identifier is the caller's mistake
        // (400), not the server's.
        let compute = || {
            with_shared_reader(
                shared,
                || {
                    let read =
                        reader_with_bridge(path, query, freshness, shared.gateway_bridge.as_ref())
                            .expect("checked");
                    answers::answer(path, read(), BAD_REQUEST)
                },
                |a| a.status == 500,
                busy_answer,
            )
        };
        let answer = if answers::shared(path) {
            shared_answer(
                path,
                query,
                accepted,
                reader_pool(shared),
                shared.gateway_bridge.as_ref(),
            )
        } else {
            Arc::new(compute())
        };
        let if_none_match = header(&request, "If-None-Match").map(str::to_string);
        answers::respond(request, &answer, if_none_match.as_deref())
    })
}

/// Test-only entry preserving the pre-R10 call shape: wrap a bare
/// [`Request`] in a fresh [`GuardedRequest`] with a private tracker guard
/// and delegate to [`handle_guarded`]. Existing serve unit tests call
/// `handle(request, &shared)` unchanged.
#[cfg(test)]
fn handle(request: Request, shared: &Shared) -> Result<(), String> {
    let tracker = Arc::new(ConnectionInFlight::new());
    let guarded = GuardedRequest {
        request,
        _in_flight: tracker.enter(u64::MAX),
    };
    handle_guarded(guarded, shared)
}

use self::agent_queue::agent_error_tuple;

const MAX_AGENT_WAIT_MS: u64 = 120_000;
const MAX_AGENT_EVENTS_LIMIT: usize = 1_000;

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
    let decoded = percent_decode_strict(raw)?;
    TerminalAddress::parse(&decoded).ok()
}

fn parse_queue_item_id(raw: &str) -> Option<i64> {
    (!raw.is_empty() && !raw.contains('/')).then(|| raw.parse::<i64>().ok().filter(|id| *id > 0))?
}

fn parse_agent_queue_subroute(rest: &str) -> Option<AgentRoute> {
    let (raw_addr, tail) = rest.rsplit_once("/queue/")?;
    if raw_addr.is_empty() || tail.is_empty() {
        return None;
    }
    let build = |make: fn(TerminalAddress, i64) -> AgentQueueRoute, raw_id: &str| {
        if raw_id.contains('/') {
            return None;
        }
        let Some(address) = decode_agent_address(raw_addr) else {
            return Some(AgentRoute::InvalidAddress);
        };
        let Some(id) = parse_queue_item_id(raw_id) else {
            return Some(AgentRoute::InvalidQueueId);
        };
        Some(AgentRoute::Queue(make(address, id)))
    };
    if let Some(raw_id) = tail.strip_suffix("/reorder") {
        return build(
            |address, id| AgentQueueRoute::ItemPost {
                address,
                id,
                action: AgentQueueItemPostAction::Reorder,
            },
            raw_id,
        );
    }
    if let Some(raw_id) = tail.strip_suffix("/promote") {
        return build(
            |address, id| AgentQueueRoute::ItemPost {
                address,
                id,
                action: AgentQueueItemPostAction::Promote,
            },
            raw_id,
        );
    }
    if let Some(raw_id) = tail.strip_suffix("/requeue") {
        return build(
            |address, id| AgentQueueRoute::ItemPost {
                address,
                id,
                action: AgentQueueItemPostAction::Requeue,
            },
            raw_id,
        );
    }
    build(|address, id| AgentQueueRoute::Item { address, id }, tail)
}

pub(super) fn parse_agent_route(path: &str) -> Option<AgentRoute> {
    if path == "/api/agents" {
        return Some(AgentRoute::List);
    }
    let rest = path.strip_prefix("/api/agents/")?;
    let decode =
        |raw_addr: &str, make: fn(TerminalAddress) -> AgentRoute| match decode_agent_address(
            raw_addr,
        ) {
            Some(address) => make(address),
            None => AgentRoute::InvalidAddress,
        };
    if let Some(raw_addr) = rest.strip_suffix("/snapshot") {
        return Some(decode(raw_addr, |address| AgentRoute::Snapshot { address }));
    }
    if let Some(raw_addr) = rest.strip_suffix("/events/sync") {
        return Some(decode(raw_addr, |address| AgentRoute::EventsSync {
            address,
        }));
    }
    if let Some(raw_addr) = rest.strip_suffix("/events") {
        return Some(decode(raw_addr, |address| AgentRoute::Events { address }));
    }
    if let Some(raw_addr) = rest.strip_suffix("/action") {
        return Some(decode(raw_addr, |address| AgentRoute::Action { address }));
    }
    if let Some(raw_addr) = rest.strip_suffix("/queue/drain") {
        return Some(decode(raw_addr, |address| {
            AgentRoute::Queue(AgentQueueRoute::Drain { address })
        }));
    }
    if let Some(raw_addr) = rest.strip_suffix("/queue") {
        return Some(decode(raw_addr, |address| {
            AgentRoute::Queue(AgentQueueRoute::Collection { address })
        }));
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
    match query_param(query, "limit") {
        None => Ok(spawn_core::agent_events::DEFAULT_FUSED_EVENT_LIMIT),
        Some(raw) => {
            let decoded = percent_decoded(raw)
                .ok_or_else(|| format!("{BAD_REQUEST}invalid limit query parameter"))?;
            let parsed = decoded.trim().parse::<usize>().map_err(|_| {
                format!(
                    "{BAD_REQUEST}limit must be an integer between 1 and {MAX_AGENT_EVENTS_LIMIT}"
                )
            })?;
            if !(1..=MAX_AGENT_EVENTS_LIMIT).contains(&parsed) {
                return Err(format!(
                    "{BAD_REQUEST}limit must be between 1 and {MAX_AGENT_EVENTS_LIMIT}"
                ));
            }
            Ok(parsed)
        }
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
            if let Some(ms) = wait_timeout_ms
                && (*ms == 0 || *ms > MAX_AGENT_WAIT_MS)
            {
                return Err((
                    400,
                    format!(
                        "{BAD_REQUEST}wait_timeout_ms must be between 1 and {MAX_AGENT_WAIT_MS}"
                    ),
                ));
            }
            Ok(())
        }
        TuiAction::SendKeys { .. } => Ok(()),
        TuiAction::Interrupt { timeout_ms } => {
            if let Some(ms) = timeout_ms
                && (*ms == 0 || *ms > MAX_AGENT_WAIT_MS)
            {
                return Err((
                    400,
                    format!("{BAD_REQUEST}timeout_ms must be between 1 and {MAX_AGENT_WAIT_MS}"),
                ));
            }
            Ok(())
        }
        TuiAction::WaitSettled { timeout_ms, .. } => {
            if *timeout_ms == 0 || *timeout_ms > MAX_AGENT_WAIT_MS {
                return Err((
                    400,
                    format!("{BAD_REQUEST}timeout_ms must be between 1 and {MAX_AGENT_WAIT_MS}"),
                ));
            }
            Ok(())
        }
    }
}

/// Terminal discovery owns visibility. Enrich only the managed terminals
/// already visible to this caller, preserving discovery when storage is down.
pub(crate) fn agent_list_payload(terminals: &[spawn_core::tui::DiscoveredTerminal]) -> Value {
    let mut payload = json!({"agents": terminals, "count": terminals.len()});
    if !terminals.is_empty()
        && let Ok(Some(store)) = open_optional_store()
        && let Ok(mut board) = store.fleet_board()
    {
        agent_status::with_status(&mut board);
        agent_status::attach_runtime(&mut payload["agents"], &board);
    }
    payload
}

pub(in crate::serve) fn agent_list_answer_with_bridge(
    query: &str,
    access: &AuthPrincipal,
    agent_socket: Option<&Path>,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<answers::Answer, (u16, String)> {
    let include_exited = parse_agents_all_query(query).map_err(|err| (400, err))?;
    let visibility = agent_visibility(access);
    let local_res = SocketScope::resolve(agent_socket, discovery_env)
        .map_err(agent_error_tuple)
        .and_then(|scope| {
            HerdrGlobalClient::discover_in_scope(&scope, include_exited, visibility)
                .map_err(agent_error_tuple)
        });
    let Some(bridge) = gateway_bridge else {
        let terminals = local_res?;
        return Ok(answers::answer(
            "/api/agents",
            Ok(agent_list_payload(&terminals)),
            BAD_REQUEST,
        ));
    };
    let remote_res = bridge.list_terminals(include_exited, visibility);
    let terminals = match (local_res, remote_res) {
        (Ok(mut local), Ok(remote)) => {
            if !remote.is_empty() {
                let mut seen: std::collections::HashSet<String> =
                    local.iter().map(|t| t.address.clone()).collect();
                for terminal in remote {
                    if seen.insert(terminal.address.clone()) {
                        local.push(terminal);
                    }
                }
            }
            local
        }
        (Ok(local), Err(err)) => {
            eprintln!("serve: remote agent list failed ({}): {}", err.0, err.1);
            local
        }
        (Err(_), Ok(remote)) => remote,
        (Err(local_err), Err(_)) => return Err(local_err),
    };
    Ok(answers::answer(
        "/api/agents",
        Ok(agent_list_payload(&terminals)),
        BAD_REQUEST,
    ))
}

pub(in crate::serve) fn agent_snapshot_answer_with_bridge(
    address: &TerminalAddress,
    access: &AuthPrincipal,
    agent_socket: Option<&Path>,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<answers::Answer, (u16, String)> {
    let visibility = agent_visibility(access);
    let local_err = match SocketScope::resolve(agent_socket, discovery_env)
        .map_err(agent_error_tuple)
        .and_then(|scope| {
            HerdrGlobalClient::client_for_address(&scope, address.as_str())
                .map_err(agent_error_tuple)
        })
        .and_then(|client| {
            client
                .snapshot_scoped(address.as_str(), visibility)
                .map_err(agent_error_tuple)
        }) {
        Ok(snap) => {
            let value = serde_json::to_value(&snap)
                .map_err(|err| (500, format!("serialize agent snapshot: {err}")))?;
            return Ok(answers::answer(
                "/api/agents/*/snapshot",
                Ok(value),
                BAD_REQUEST,
            ));
        }
        Err(err) => err,
    };
    if !matches!(local_err.0, 404 | 503) {
        return Err(local_err);
    }
    if let Some(bridge) = gateway_bridge
        && let Some((node, local)) =
            attach::GatewayBridgeClient::split_remote_address(address.as_str())
    {
        let snap = bridge.snapshot(node, local, visibility)?;
        let value = serde_json::to_value(&snap)
            .map_err(|err| (500, format!("serialize agent snapshot: {err}")))?;
        return Ok(answers::answer(
            "/api/agents/*/snapshot",
            Ok(value),
            BAD_REQUEST,
        ));
    }
    Err(local_err)
}

fn parse_agent_after_key_query(query: &str) -> Result<Option<String>, String> {
    match query_param(query, "after_key") {
        None => Ok(None),
        Some(raw) => {
            let decoded = percent_decoded(raw)
                .ok_or_else(|| format!("{BAD_REQUEST}invalid after_key query parameter"))?;
            if decoded.is_empty() || decoded.len() > 256 || decoded.chars().any(char::is_control) {
                return Err(format!(
                    "{BAD_REQUEST}after_key must be non-empty, <= 256 bytes, and contain no control characters"
                ));
            }
            Ok(Some(decoded))
        }
    }
}

pub(in crate::serve) fn agent_events_answer_with_bridge(
    address: &TerminalAddress,
    query: &str,
    access: &AuthPrincipal,
    agent_socket: Option<&Path>,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<answers::Answer, (u16, String)> {
    let limit = parse_agent_events_limit_query(query).map_err(|err| (400, err))?;
    let after_key = parse_agent_after_key_query(query).map_err(|err| (400, err))?;
    let visibility = agent_visibility(access);
    let local_err = match SocketScope::resolve(agent_socket, discovery_env)
        .map_err(agent_error_tuple)
        .and_then(|scope| {
            HerdrGlobalClient::client_for_address(&scope, address.as_str())
                .map_err(agent_error_tuple)
        })
        .and_then(|client| {
            client
                .events_scoped_since(address.as_str(), visibility, limit, after_key.as_deref())
                .map_err(agent_error_tuple)
        }) {
        Ok(report) => {
            let value = serde_json::to_value(&report)
                .map_err(|err| (500, format!("serialize agent events: {err}")))?;
            return Ok(answers::answer(
                "/api/agents/*/events",
                Ok(value),
                BAD_REQUEST,
            ));
        }
        Err(err) => err,
    };
    if !matches!(local_err.0, 404 | 503) {
        return Err(local_err);
    }
    if let Some(bridge) = gateway_bridge
        && let Some((node, local)) =
            attach::GatewayBridgeClient::split_remote_address(address.as_str())
    {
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
        let (_, report) = bridge.events_with_observed(
            node,
            local,
            visibility,
            limit,
            after_key.as_deref(),
            &persisted,
        )?;
        let value = serde_json::to_value(&report)
            .map_err(|err| (500, format!("serialize agent events: {err}")))?;
        return Ok(answers::answer(
            "/api/agents/*/events",
            Ok(value),
            BAD_REQUEST,
        ));
    }
    Err(local_err)
}

pub(in crate::serve) fn agent_action_checked_bytes_with_bridge(
    raw_body: &[u8],
    address: &TerminalAddress,
    agent_socket: Option<&Path>,
    discovery_env: &spawn_host::HerdrDiscoveryEnv,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<(u16, Value), (u16, String)> {
    let action: TuiAction = serde_json::from_slice(raw_body).map_err(|error| {
        (
            400,
            format!("{BAD_REQUEST}the body is not a valid TuiAction: {error}"),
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
                    Ok(client) => Some(client),
                    Err(err)
                        if matches!(
                            err.kind,
                            spawn_host::herdr_global::GlobalErrorKind::NotFound
                                | spawn_host::herdr_global::GlobalErrorKind::Unavailable
                        ) =>
                    {
                        None
                    }
                    Err(err) => return Err(agent_error_tuple(err)),
                }
            }
            SocketScope::Explicit(sock) => {
                let client = HerdrGlobalClient::at_socket(sock);
                if client
                    .probe_address(address.as_str())
                    .map_err(agent_error_tuple)?
                {
                    Some(client)
                } else {
                    None
                }
            }
        };
        if let Some(client) = local_client {
            client
                .execute(address.as_str(), &action)
                .map_err(agent_error_tuple)?
        } else {
            bridge.execute(node, local, &action)?
        }
    } else {
        HerdrGlobalClient::client_for_address(&scope, address.as_str())
            .map_err(agent_error_tuple)?
            .execute(address.as_str(), &action)
            .map_err(agent_error_tuple)?
    };
    let body = serde_json::to_value(&outcome)
        .map_err(|error| (500, format!("serialize TuiActionOutcome: {error}")))?;
    Ok((200, body))
}

fn respond_agent_answer(
    request: Request,
    res: Result<answers::Answer, (u16, String)>,
) -> Result<(), String> {
    match res {
        Ok(answer) => {
            let if_none_match = header(&request, "If-None-Match").map(str::to_string);
            answers::respond(request, &answer, if_none_match.as_deref())
        }
        Err((status, message)) => request
            .respond(json_response(status, &json!({ "error": message })))
            .map_err(|error| error.to_string()),
    }
}

fn agent_reader_pool(shared: &Shared) -> Result<&Arc<ipc::RoleConnPool>, (u16, String)> {
    match &shared.pools {
        Ok(Some(pools)) => Ok(&pools.reader),
        Ok(None) => Err((
            503,
            "agent queue storage requires a configured PostgreSQL database".to_string(),
        )),
        Err(err) => Err((500, err.clone())),
    }
}

fn agent_queue_pools(shared: &Shared) -> Result<agent_queue::QueuePools<'_>, (u16, String)> {
    match &shared.pools {
        Ok(Some(pools)) => match pools.human.as_ref() {
            Some(human) => Ok(agent_queue::QueuePools {
                reader: &pools.reader,
                human,
            }),
            None => Err((
                503,
                "agent queue storage requires human write role pool".to_string(),
            )),
        },
        Ok(None) => Err((
            503,
            "agent queue storage requires a configured PostgreSQL database".to_string(),
        )),
        Err(err) => Err((500, err.clone())),
    }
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

fn respond_result_json(
    request: Request,
    res: Result<(u16, Value), (u16, String)>,
) -> Result<(), String> {
    let (status, body) = match res {
        Ok(answer) => answer,
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

fn respond_agent_route(
    request: Request,
    route: AgentRoute,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    match route {
        AgentRoute::InvalidAddress => request
            .respond(json_response(
                400,
                &json!({ "error": format!("{BAD_REQUEST}invalid agent terminal address") }),
            ))
            .map_err(|error| error.to_string()),
        AgentRoute::InvalidQueueId => request
            .respond(json_response(
                400,
                &json!({ "error": format!("{BAD_REQUEST}invalid queue item id") }),
            ))
            .map_err(|error| error.to_string()),
        AgentRoute::List => {
            if !matches!(request.method(), Method::Get | Method::Head) {
                return request
                    .respond(not_allowed("GET"))
                    .map_err(|error| error.to_string());
            }
            respond_agent_answer(
                request,
                agent_list_answer_with_bridge(
                    query,
                    access,
                    shared.agent_socket.as_deref(),
                    &shared.herdr_discovery,
                    shared.gateway_bridge.as_ref(),
                ),
            )
        }
        AgentRoute::Snapshot { address } => {
            if !matches!(request.method(), Method::Get | Method::Head) {
                return request
                    .respond(not_allowed("GET"))
                    .map_err(|error| error.to_string());
            }
            respond_agent_answer(
                request,
                agent_snapshot_answer_with_bridge(
                    &address,
                    access,
                    shared.agent_socket.as_deref(),
                    &shared.herdr_discovery,
                    shared.gateway_bridge.as_ref(),
                ),
            )
        }
        AgentRoute::Events { address } => {
            if !matches!(request.method(), Method::Get | Method::Head) {
                return request
                    .respond(not_allowed("GET"))
                    .map_err(|error| error.to_string());
            }
            respond_agent_answer(
                request,
                agent_events_answer_with_bridge(
                    &address,
                    query,
                    access,
                    shared.agent_socket.as_deref(),
                    &shared.herdr_discovery,
                    shared.gateway_bridge.as_ref(),
                ),
            )
        }
        AgentRoute::EventsSync { address } => {
            respond_agent_events_sync(request, &address, access, shared)
        }
        AgentRoute::Action { address } => respond_agent_action(request, &address, access, shared),
        AgentRoute::Queue(queue_route) => {
            respond_agent_queue_route(request, queue_route, query, access, shared)
        }
    }
}

fn respond_agent_events_sync(
    mut request: Request,
    address: &TerminalAddress,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let res = optional_json_mutation_body(&mut request, access, shared, "an agent events sync")
        .and_then(|raw_body| {
            let pools = agent_queue_pools(shared)?;
            agent_queue::sync_events_bytes(pools.human, queue_target(address, shared), &raw_body)
        });
    respond_result_json(request, res)
}

fn respond_agent_action(
    mut request: Request,
    address: &TerminalAddress,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let res =
        write_body(&mut request, access, shared, "an agent action").and_then(|(raw_body, _)| {
            agent_action_checked_bytes_with_bridge(
                &raw_body,
                address,
                shared.agent_socket.as_deref(),
                &shared.herdr_discovery,
                shared.gateway_bridge.as_ref(),
            )
        });
    respond_result_json(request, res)
}

fn respond_agent_queue_route(
    mut request: Request,
    route: AgentQueueRoute,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    match route {
        AgentQueueRoute::Collection { address } => match request.method() {
            Method::Get | Method::Head => {
                let answer = agent_reader_pool(shared).and_then(|pool| {
                    agent_queue::list_queue_answer(
                        pool,
                        queue_target(&address, shared),
                        query,
                        agent_visibility(access),
                    )
                });
                respond_agent_answer(request, answer)
            }
            Method::Post => {
                let expected_target =
                    header(&request, "X-Spawn-Expected-Target-Session").map(str::to_string);
                let res = write_body(&mut request, access, shared, "a queue dispatch").and_then(
                    |(raw_body, header_key)| {
                        let pools = agent_queue_pools(shared)?;
                        agent_queue::post_queue_bytes(
                            pools,
                            queue_target(&address, shared),
                            &raw_body,
                            header_key,
                            expected_target.as_deref(),
                        )
                    },
                );
                respond_result_json(request, res)
            }
            _ => request
                .respond(not_allowed("GET, HEAD, POST"))
                .map_err(|error| error.to_string()),
        },
        AgentQueueRoute::Drain { address } => {
            if *request.method() != Method::Post {
                return request
                    .respond(not_allowed("POST"))
                    .map_err(|error| error.to_string());
            }
            let res = optional_json_mutation_body(&mut request, access, shared, "a queue drain")
                .and_then(|raw_body| {
                    let pools = agent_queue_pools(shared)?;
                    agent_queue::drain_queue_bytes(pools, queue_target(&address, shared), &raw_body)
                });
            respond_result_json(request, res)
        }
        AgentQueueRoute::Item { address, id } => {
            respond_agent_queue_item(request, &address, id, access, shared)
        }
        AgentQueueRoute::ItemPost {
            address,
            id,
            action,
        } => respond_agent_queue_item_post(request, &address, id, action, access, shared),
    }
}

fn respond_agent_queue_item(
    mut request: Request,
    address: &TerminalAddress,
    id: i64,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    match request.method() {
        Method::Get | Method::Head => {
            let answer = agent_reader_pool(shared).and_then(|pool| {
                agent_queue::get_queue_item_answer(
                    pool,
                    queue_target(address, shared),
                    id,
                    agent_visibility(access),
                )
            });
            respond_agent_answer(request, answer)
        }
        Method::Patch => {
            let res = write_body(&mut request, access, shared, "an agent queue edit").and_then(
                |(raw_body, _)| {
                    let pools = agent_queue_pools(shared)?;
                    agent_queue::edit_queue_item_bytes(
                        pools.human,
                        queue_target(address, shared),
                        id,
                        &raw_body,
                    )
                },
            );
            respond_result_json(request, res)
        }
        Method::Delete => {
            let res = authorize_mutation_request(&request, access, shared, "an agent queue cancel")
                .and_then(|()| {
                    let pools = agent_queue_pools(shared)?;
                    agent_queue::cancel_queue_item_bytes(
                        pools.human,
                        queue_target(address, shared),
                        id,
                    )
                });
            respond_result_json(request, res)
        }
        _ => request
            .respond(not_allowed("GET, HEAD, PATCH, DELETE"))
            .map_err(|error| error.to_string()),
    }
}

fn respond_agent_queue_item_post(
    mut request: Request,
    address: &TerminalAddress,
    id: i64,
    action: AgentQueueItemPostAction,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let res = match action {
        AgentQueueItemPostAction::Reorder => {
            write_body(&mut request, access, shared, "an agent queue reorder").and_then(
                |(raw_body, _)| {
                    let pools = agent_queue_pools(shared)?;
                    agent_queue::reorder_queue_item_bytes(
                        pools.human,
                        queue_target(address, shared),
                        id,
                        &raw_body,
                    )
                },
            )
        }
        AgentQueueItemPostAction::Promote => {
            optional_json_mutation_body(&mut request, access, shared, "an agent queue promote")
                .and_then(|raw_body| {
                    let pools = agent_queue_pools(shared)?;
                    agent_queue::promote_queue_item_bytes(
                        pools.human,
                        queue_target(address, shared),
                        id,
                        &raw_body,
                    )
                })
        }
        AgentQueueItemPostAction::Requeue => authorize_mutation_request(
            &request,
            access,
            shared,
            "an agent queue requeue",
        )
        .and_then(|()| {
            let pools = agent_queue_pools(shared)?;
            agent_queue::requeue_queue_item_bytes(pools.human, queue_target(address, shared), id)
        }),
    };
    respond_result_json(request, res)
}

/// One API read, not run yet.
type Read<'a> = Box<dyn FnOnce() -> Result<Value, String> + 'a>;

/// The read at canonical `path` with `query`, its kept inputs as `freshness`
/// accepts them (serve/input_cache.rs), or `None` when `path` is no API read (a
/// static file, or a 404).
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
        "/api/fleet" => Box::new(move || fleet(freshness)),
        "/api/attention" => Box::new(move || attention::attention(freshness)),
        "/api/automations" => Box::new(move || automations::list(query)),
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

/// Answer a refused API request: 401 with a bearer challenge when authentication
/// is required or an explicit credential failed, or 403 when a token-less
/// server rejects a non-matching Host or cross-origin Origin.
pub(super) fn refuse(request: Request, reason: AccessDenied) -> Result<(), String> {
    let secure = device_auth::is_https_request(&request);
    let response = match reason {
        AccessDenied::Unauthorized => {
            let challenge =
                Header::from_bytes("WWW-Authenticate", "Bearer").expect("static header is valid");
            json_response(401, &json!({ "error": "unauthorized" })).with_header(challenge)
        }
        AccessDenied::UnauthorizedInvalidCookie => {
            let challenge =
                Header::from_bytes("WWW-Authenticate", "Bearer").expect("static header is valid");
            let clear = device_auth::build_clear_device_cookie_header(secure);
            json_response(401, &json!({ "error": "unauthorized" }))
                .with_header(challenge)
                .with_header(clear)
        }
        AccessDenied::ForbiddenHostOrOrigin => json_response(
            403,
            &json!({ "error": "forbidden: the Host or Origin does not name this server" }),
        ),
    };
    request.respond(response).map_err(|error| error.to_string())
}

/// The exact wire shape of an [`AccessDenied`] refusal: status, reason
/// phrase, JSON `error` message, and extra headers (challenge / cookie clear).
struct AccessRefusalShape {
    status: u16,
    reason: &'static str,
    message: &'static str,
    extra: Vec<(String, String)>,
}

fn access_refusal_shape(request: &Request, reason: AccessDenied) -> AccessRefusalShape {
    let secure = device_auth::is_https_request(request);
    match reason {
        AccessDenied::Unauthorized => AccessRefusalShape {
            status: 401,
            reason: "Unauthorized",
            message: "unauthorized",
            extra: vec![("WWW-Authenticate".to_owned(), "Bearer".to_owned())],
        },
        AccessDenied::UnauthorizedInvalidCookie => {
            let clear = device_auth::build_clear_device_cookie_header(secure);
            AccessRefusalShape {
                status: 401,
                reason: "Unauthorized",
                message: "unauthorized",
                extra: vec![
                    ("WWW-Authenticate".to_owned(), "Bearer".to_owned()),
                    (clear.field.to_string(), clear.value.as_str().to_string()),
                ],
            }
        }
        AccessDenied::ForbiddenHostOrOrigin => AccessRefusalShape {
            status: 403,
            reason: "Forbidden",
            message: "forbidden: the Host or Origin does not name this server",
            extra: Vec::new(),
        },
    }
}

/// Answer an access refusal on an attach route (R5 P1-5). This preserves the
/// exact status/JSON body/extra headers of [`refuse`] — including the
/// `WWW-Authenticate: Bearer` challenge and the `Set-Cookie` clear header —
/// but when the request rides the front-door relay with a still-lazy body
/// and the relay client is registered, it writes the shape through
/// [`respond_terminal_raw`] (literal `Connection: close` + close sentinel,
/// bounded by [`attach::TICKET_BODY_REFUSE_DEADLINE`]); otherwise it answers
/// through tiny_http exactly as [`refuse`] does.
///
/// Private to the `serve` module tree (only [`super::attach`] routes early
/// refusals here): its `transport::Client` parameter is only visible inside
/// `serve`, so a wider `pub(super)` would trip `private_interfaces`.
fn refuse_routed(
    request: Request,
    reason: AccessDenied,
    client: Option<&transport::Client>,
) -> Result<(), String> {
    let shape = access_refusal_shape(&request, reason);
    if let Some(client) = client
        && request_has_lazy_body(&request)
    {
        let body = serde_json::to_vec(&json!({ "error": shape.message }))
            .map_err(|error| format!("encode access refusal JSON: {error}"))?;
        let extra: Vec<(&str, &str)> = shape
            .extra
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        return respond_terminal_raw(
            request,
            &client.abort,
            shape.status,
            shape.reason,
            &body,
            "application/json; charset=utf-8",
            &extra,
            attach::TICKET_BODY_REFUSE_DEADLINE,
        );
    }
    let mut response = json_response(shape.status, &json!({ "error": shape.message }));
    for (name, value) in &shape.extra {
        // The shapes above are all static-safe header names/values; rebuild
        // through the same constructor `refuse` uses.
        if let Ok(header) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response = response.with_header(header);
        }
    }
    request.respond(response).map_err(|error| error.to_string())
}

/// 403 Forbidden returned when a `ReadOnlyViewer` token attempts any mutation.
fn refuse_readonly_mutation(request: Request) -> Result<(), String> {
    request
        .respond(json_response(
            403,
            &json!({ "error": auth_token::READONLY_MUTATION_ERROR }),
        ))
        .map_err(|error| error.to_string())
}

/// 405, naming the one method (`allow`) the path takes.
fn not_allowed(allow: &'static str) -> Response<std::io::Cursor<Vec<u8>>> {
    let header = Header::from_bytes("Allow", allow).expect("static header is valid");
    json_response(
        405,
        &json!({ "error": format!("method not allowed: this path takes {allow} only") }),
    )
    .with_header(header)
}

/// `POST /api/sessions/<id>/input`, past the read guard (`access`): a
/// person's input to session `id`, or a probe of whether one would be taken
/// (module doc).
fn input(
    mut request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match typed(&mut request, id, access, shared) {
        Ok(answer) => answer,
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

/// The body of `POST /api/sessions/<id>/input`: a person's text and its
/// idempotency key, or `{"probe": true}` alone. Nothing else: no action
/// type, no agent, no principal.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct InputBody {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    probe: bool,
}

/// The checks of a person's input after its method, then the probe's answer
/// or the submission: `(status, answer)`, or `(status, why)` when refused.
/// The guards every person's write passes after its method (module doc),
/// in order, then its body and its `Idempotency-Key` header. `what` names
/// the write in the refusals ("an input", "a key").
fn authorize_mutation_request(
    request: &Request,
    access: &AuthPrincipal,
    shared: &Shared,
    what: &str,
) -> Result<(), (u16, String)> {
    let role_result = match access {
        AuthPrincipal::AdminToken
        | AuthPrincipal::DeviceOperator {
            via_cookie: false, ..
        } => Ok(()),
        AuthPrincipal::DeviceOperator {
            via_cookie: true, ..
        } => {
            if !device_auth::cookie_request_is_same_origin(request) {
                return Err((
                    403,
                    format!("forbidden: {what} using a device cookie needs this page's own Origin"),
                ));
            }
            Ok(())
        }
        AuthPrincipal::ReadOnlyViewer { .. } | AuthPrincipal::DeviceViewer { .. } => {
            Err((403, auth_token::READONLY_MUTATION_ERROR.to_string()))
        }
        AuthPrincipal::LocalOwner => {
            if !same_origin(header(request, "Host"), header(request, "Origin")) {
                return Err((
                    403,
                    format!("forbidden: {what} without the token needs this page's own Origin"),
                ));
            }
            if shared.token.is_none() && !owners_client(shared.peer(request), shared.port) {
                return Err((
                    403,
                    "forbidden: with no SPAWN_SERVE_TOKEN set, only the owner's own client on this \
                     machine types"
                        .to_string(),
                ));
            }
            Ok(())
        }
    };
    role_result?;
    if let Some(expected) = header(request, "X-Spawn-Expected-Principal")
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let actual = access.identity_tag();
        if expected != actual {
            return Err((
                403,
                format!(
                    "auth_changed: authorization changed from {expected} to {actual}; \
                     refused to prevent misdelivery"
                ),
            ));
        }
    }
    Ok(())
}

fn optional_json_mutation_body(
    request: &mut Request,
    access: &AuthPrincipal,
    shared: &Shared,
    what: &str,
) -> Result<Vec<u8>, (u16, String)> {
    authorize_mutation_request(request, access, shared, what)?;
    let content_type = header(request, "Content-Type").map(str::to_string);
    if content_type.is_some() && !is_json(content_type.as_deref()) {
        return Err((
            415,
            format!("{what} expects a JSON body (Content-Type: application/json)"),
        ));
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
    let body = read_body(request)?;
    Ok((body, header_key))
}

/// A write's idempotency key, from its body or its `Idempotency-Key`
/// header (the same when both), so a retried POST makes one command.
pub(super) fn idempotency(
    body: Option<String>,
    header: Option<String>,
    what: &str,
) -> Result<IdempotencyKey, (u16, String)> {
    match (body, header) {
        (Some(body), Some(header)) if body != header => Err((
            400,
            format!("{BAD_REQUEST}the key and the Idempotency-Key header differ"),
        )),
        (Some(key), _) | (None, Some(key)) => IdempotencyKey::new(key)
            .map_err(|error| (400, format!("{BAD_REQUEST}the key: {error}"))),
        (None, None) => Err((
            400,
            format!(
                "{BAD_REQUEST}{what} needs an idempotency key (\"key\", or an \
                 Idempotency-Key header), so that a retried POST makes one command"
            ),
        )),
    }
}

fn typed(
    request: &mut Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    let (body, header_key) = write_body(request, access, shared, "an input")?;
    let pool = human_pool(shared);
    apply_input_body_checked(&body, id, header_key, false, pool.as_ref())
}

fn with_human_writer<T>(
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
    op: impl FnOnce(&spawn_postgres::PostgresStore) -> Result<T, spawn_core::port::StoreError>,
) -> Result<T, (u16, String)> {
    let pool = human.map_err(Clone::clone)?;
    ipc::with_write(pool, op)
}

fn probe_human_writer(
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(), (u16, String)> {
    let pool = human.map_err(Clone::clone)?;
    let _ = pool
        .checkout_verified()
        .map_err(ipc::PoolError::status_and_message)?;
    Ok(())
}

pub(super) fn apply_input_body(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    allow_header_key_on_probe: bool,
    human: &Arc<ipc::RoleConnPool>,
) -> Result<(u16, Value), (u16, String)> {
    apply_input_body_checked(
        raw_body,
        id,
        header_key,
        allow_header_key_on_probe,
        Ok(human),
    )
}

fn apply_input_body_checked(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    allow_header_key_on_probe: bool,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: InputBody = serde_json::from_slice(raw_body).map_err(|error| {
        (
            400,
            format!("{BAD_REQUEST}the body is not an input: {error}"),
        )
    })?;
    let session = session_id(id).map_err(|error| (400, error))?;
    if body.probe {
        if body.text.is_some()
            || body.key.is_some()
            || (!allow_header_key_on_probe && header_key.is_some())
        {
            return Err((
                400,
                format!("{BAD_REQUEST}a probe carries no text and no key"),
            ));
        }
        probe_human_writer(human)?;
        return Ok((
            200,
            json!({ "writable": true, "session_id": session.as_str(),
                    "max_text_bytes": MAX_INPUT_TEXT }),
        ));
    }
    let key = idempotency(body.key, header_key, "an input")?;
    let text = typed_text(body.text).map_err(|error| (400, format!("{BAD_REQUEST}{error}")))?;
    match with_human_writer(human, |store| {
        store.submit_human_input(&session, &key, &text)
    })? {
        spawn_postgres::HumanInput::Submitted(command) => Ok((
            202,
            json!({ "command_id": command.0, "session_id": session.as_str(),
                    "principal": "human" }),
        )),
        spawn_postgres::HumanInput::NoAgent => Err((
            404,
            format!(
                "no agent has used {}: there is nothing to type into",
                session.as_str()
            ),
        )),
        // Nothing runs: refused with the store's reason, before any command
        // is made (objective 040), so the person learns it at once. A key
        // another request used is refused the same way (#16 item 8).
        spawn_postgres::HumanInput::NotRunning(why) | spawn_postgres::HumanInput::KeyUsed(why) => {
            Err((409, why))
        }
    }
}

/// `POST /api/sessions/<id>/key`, past the read guard (`access`): a
/// person's named key for session `id` (module doc, backlog P1).
fn key(
    mut request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match pressed(&mut request, id, access, shared) {
        Ok(answer) => answer,
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

/// The body of `POST /api/sessions/<id>/key`: the key's name (`escape`,
/// `up`, `down`, `left`, `right`, `enter`, `y`, `n`) and the idempotency
/// key. Nothing else: no text, no action type, no agent, no principal.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    key: Option<String>,
}

/// The checks of a person's key after its method, then the submission:
/// `(status, answer)`, or `(status, why)` when refused. A session no agent
/// has used is 404; one that runs no execution is 409 with the store's
/// reason, and no command is made.
fn pressed(
    request: &mut Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    let (body, header_key) = write_body(request, access, shared, "a key")?;
    let pool = human_pool(shared);
    apply_key_body_checked(&body, id, header_key, pool.as_ref())
}

pub(super) fn apply_key_body(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    human: &Arc<ipc::RoleConnPool>,
) -> Result<(u16, Value), (u16, String)> {
    apply_key_body_checked(raw_body, id, header_key, Ok(human))
}

fn apply_key_body_checked(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: KeyBody = serde_json::from_slice(raw_body)
        .map_err(|error| (400, format!("{BAD_REQUEST}the body is not a key: {error}")))?;
    let session = session_id(id).map_err(|error| (400, error))?;
    let key = idempotency(body.key, header_key, "a key")?;
    let name = body
        .name
        .ok_or_else(|| (400, format!("{BAD_REQUEST}a key needs a name")))?;
    let name =
        NamedKey::from_name(&name).map_err(|error| (400, format!("{BAD_REQUEST}{error}")))?;
    match with_human_writer(human, |store| store.submit_human_key(&session, &key, name))? {
        spawn_postgres::HumanKey::Submitted(command) => Ok((
            202,
            json!({ "command_id": command.0, "session_id": session.as_str(),
                    "principal": "human", "key": name.name() }),
        )),
        spawn_postgres::HumanKey::NoAgent => Err((
            404,
            format!(
                "no agent has used {}: there is nothing to press keys into",
                session.as_str()
            ),
        )),
        spawn_postgres::HumanKey::NotRunning(why) | spawn_postgres::HumanKey::KeyUsed(why) => {
            Err((409, why))
        }
    }
}

/// `POST /api/sessions/<id>/restart` and `/reassign`, past the read guard
/// (`access`): a person restarts the delivered task of session `id`, or
/// reassigns it to a fresh worker (module doc).
fn moved(
    mut request: Request,
    id: &str,
    action: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match move_task(&mut request, id, action, access, shared) {
        Ok(answer) => answer,
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

/// The body of `POST /api/sessions/<id>/restart` and `/reassign`: why and the
/// idempotency key (`key`, or the `Idempotency-Key` header).
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveBody {
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    key: Option<String>,
}

/// Longest reason a person gives for a restart or a reassign, in bytes
/// (`spawn_human_task`).
const MAX_REASON: usize = 2000;

/// The checks of a person's restart or reassign after its method, then the
/// record: `(202, {task, session_id, agent_id, principal})` of the task and
/// worker that now carry the work (replaying the same answer when the same
/// key is sent again with the same session, action and reason), `(409,
/// {error, refused})` when the store refuses it (`refused`, the closed
/// [`spawn_postgres::MoveRefusal`]: `not_movable` or `key_used`; `error`,
/// its plain words), or `(status, why)` when a check refuses it.
fn move_task(
    request: &mut Request,
    id: &str,
    action: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    let what = if action == "restart" {
        "a restart"
    } else {
        "a reassign"
    };
    let (body, header_key) = write_body(request, access, shared, what)?;
    let pool = human_pool(shared);
    apply_move_body_checked(&body, id, action, header_key, pool.as_ref())
}

pub(super) fn apply_move_body(
    raw_body: &[u8],
    id: &str,
    action: &str,
    header_key: Option<String>,
    human: &Arc<ipc::RoleConnPool>,
) -> Result<(u16, Value), (u16, String)> {
    apply_move_body_checked(raw_body, id, action, header_key, Ok(human))
}

fn apply_move_body_checked(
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
    let body: MoveBody = serde_json::from_slice(raw_body)
        .map_err(|error| (400, format!("{BAD_REQUEST}the body is not {what}: {error}")))?;
    let session = session_id(id).map_err(|error| (400, error))?;
    let key = idempotency(body.key, header_key, what)?;
    let reason = body
        .reason
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty());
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
    match with_human_writer(human, |store| {
        store.human_task(&session, action, reason.as_deref(), &key)
    })? {
        spawn_postgres::HumanTask::Moved(mut moved) => {
            if let Some(fields) = moved.as_object_mut() {
                fields.insert("principal".to_string(), json!("human"));
            }
            Ok((202, moved))
        }
        spawn_postgres::HumanTask::Refused(refused) => Ok((
            409,
            json!({ "error": refused.words(), "refused": refused.key() }),
        )),
    }
}

/// `POST /api/master/message`, past the read guard (`access`): a person's
/// message to the supervisor from Master Control (issue #91 P1a; module
/// doc), or a probe of whether one would be taken.
fn master_message(
    mut request: Request,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match messaged(&mut request, access, shared) {
        Ok(answer) => answer,
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

/// What a Master Control message is about: a closed set of page anchors, each
/// naming the thing its page shows (a feature's id, a mission's id, a
/// friction bucket, an alert's id). The server turns it into one deterministic
/// line and prepends it to the person's text, so the supervisor reads what the
/// page showed before the words (module doc). No free-form field: every
/// variant is the page's own anchor.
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

/// Most characters one context field keeps in the prefix; a longer one is cut
/// and says so with an ellipsis.
const CONTEXT_FIELD_CHARS: usize = 160;

impl MasterContext {
    /// Whether the anchor names what it must, and why not when it does not.
    /// A required id or bucket is a non-blank string; a mission's id is
    /// positive.
    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Feature { id, .. } => required_context(id, "a feature's id"),
            Self::Mission { id, .. } => {
                if *id > 0 {
                    Ok(())
                } else {
                    Err("a mission's id is positive".to_string())
                }
            }
            Self::Friction { bucket, .. } => required_context(bucket, "a friction bucket"),
            Self::Alert { id, .. } => required_context(id, "an alert's id"),
        }
    }

    /// The one line prepended to the message: every field on one line, the
    /// fields in a fixed order, the same bytes for the same anchor.
    fn prefix(&self) -> String {
        match self {
            Self::Feature { id, title } => {
                format!(
                    "[context: feature={}]\n",
                    named(id, title.as_deref(), " | ")
                )
            }
            Self::Mission { id, title } => {
                format!(
                    "[context: mission={}]\n",
                    named(&id.to_string(), title.as_deref(), " | ")
                )
            }
            Self::Friction {
                bucket,
                remediation,
            } => format!(
                "[context: friction={}]\n",
                named(bucket, remediation.as_deref(), " | ")
            ),
            Self::Alert { id, severity } => {
                format!(
                    "[context: alert={}]\n",
                    named(id, severity.as_deref(), " | ")
                )
            }
        }
    }
}

/// `id` and, when it has one, `detail` as the one-line `id<sep>detail` the
/// context prefix uses.
fn named(id: &str, detail: Option<&str>, separator: &str) -> String {
    let id = context_text(id);
    match detail.map(context_text) {
        Some(detail) if !detail.is_empty() => format!("{id}{separator}{detail}"),
        _ => id,
    }
}

/// One context field as the prefix carries it: trimmed, control characters
/// and runs of whitespace as one space, at most [`CONTEXT_FIELD_CHARS`]
/// characters (an ellipsis past the cut). Never a newline: the prefix is one
/// line however the page's text reads.
fn context_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let text = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut characters = text.chars();
    let kept: String = characters.by_ref().take(CONTEXT_FIELD_CHARS).collect();
    if characters.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

/// Whether a context anchor's required string is present.
fn required_context(value: &str, what: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        Err(format!("{what} is required"))
    } else {
        Ok(())
    }
}

/// The body of `POST /api/master/message`: the text, its mode (`auto`,
/// `steer`, `queue`, `restart`; `auto` when left out) and the idempotency
/// key, or `{"probe": true}` alone. Nothing else: no session (it is the
/// supervisor's), no agent, no principal. A `context` names the page anchor
/// the message is about (a probe carries none: it writes nothing).
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MasterBody {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    context: Option<MasterContext>,
    #[serde(default)]
    probe: bool,
}

/// The checks of a person's message after its method (the input's guards,
/// in its order), then the probe's answer or the submission: `(202,
/// {command_id, wake_command_id, session_id, mode, principal, ...})`, or
/// `(status, why)` when refused. A stopped or idle supervisor is woken,
/// never refused: the only 409 is a key another request used.
fn messaged(
    request: &mut Request,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    let (body, header_key) = write_body(request, access, shared, "a message")?;
    let pool = human_pool(shared);
    apply_master_body_checked(&body, header_key, false, pool.as_ref())
}

pub(super) fn apply_master_body(
    raw_body: &[u8],
    header_key: Option<String>,
    allow_header_key_on_probe: bool,
    human: &Arc<ipc::RoleConnPool>,
) -> Result<(u16, Value), (u16, String)> {
    apply_master_body_checked(raw_body, header_key, allow_header_key_on_probe, Ok(human))
}

fn apply_master_body_checked(
    raw_body: &[u8],
    header_key: Option<String>,
    allow_header_key_on_probe: bool,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: MasterBody = serde_json::from_slice(raw_body).map_err(|error| {
        (
            400,
            format!("{BAD_REQUEST}the body is not a message: {error}"),
        )
    })?;
    if body.probe {
        if body.text.is_some()
            || body.key.is_some()
            || body.mode.is_some()
            || body.context.is_some()
            || (!allow_header_key_on_probe && header_key.is_some())
        {
            return Err((
                400,
                format!("{BAD_REQUEST}a probe carries no text, no mode, no key and no context"),
            ));
        }
        probe_human_writer(human)?;
        return Ok((
            200,
            json!({ "writable": true, "session_id": crate::supervise::SUPERVISOR_SESSION,
                    "max_text_bytes": MAX_INPUT_TEXT,
                    "max_key_bytes": spawn_postgres::MAX_MASTER_KEY_BYTES,
                    "modes": spawn_postgres::MasterMessageMode::ALL
                        .iter()
                        .map(|mode| mode.name())
                        .collect::<Vec<_>>() }),
        ));
    }
    let mode = spawn_postgres::MasterMessageMode::from_name(body.mode.as_deref().unwrap_or("auto"))
        .map_err(|error| (400, format!("{BAD_REQUEST}{error}")))?;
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
    let mut text = typed_text(body.text).map_err(|error| (400, format!("{BAD_REQUEST}{error}")))?;
    if let Some(context) = body.context.as_ref() {
        context
            .validate()
            .map_err(|error| (400, format!("{BAD_REQUEST}{error}")))?;
        let prefixed = format!("{}{text}", context.prefix());
        if prefixed.len() > MAX_INPUT_TEXT {
            return Err((
                400,
                format!(
                    "{BAD_REQUEST}the text is {} bytes with its context; a message is at most \
                     {MAX_INPUT_TEXT}",
                    prefixed.len()
                ),
            ));
        }
        text = prefixed;
    }
    match with_human_writer(human, |store| store.human_master_message(&key, &text, mode))? {
        spawn_postgres::HumanMaster::Submitted(answer) => Ok((202, answer)),
        spawn_postgres::HumanMaster::KeyUsed(why) => Err((409, why)),
        spawn_postgres::HumanMaster::Refused(why) => Err((400, format!("{BAD_REQUEST}{why}"))),
    }
}

/// `POST /api/missions/<id>/resume`, past the read guard (`access`): a
/// person resumes mission `id` on the halt the page showed (module doc).
fn resume(
    mut request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match resumed(&mut request, id, access, shared) {
        Ok(answer) => answer,
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

/// The body of `POST /api/missions/<id>/resume`: the halt it resumes (its
/// `mission.halted` event) and the idempotency key, or `{"probe": true}`
/// alone. Nothing else: no principal, no reason.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ResumeBody {
    #[serde(default)]
    halt: Option<i64>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    probe: bool,
}

/// The checks of a person's resume after its method, then the probe's
/// answer or the record: `(202, {event})`, or `(status, why)` when refused.
fn resumed(
    request: &mut Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    let (body, header_key) = write_body(request, access, shared, "a resume")?;
    let pool = human_pool(shared);
    apply_resume_body_checked(&body, id, header_key, false, pool.as_ref())
}

pub(super) fn apply_resume_body(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    allow_header_key_on_probe: bool,
    human: &Arc<ipc::RoleConnPool>,
) -> Result<(u16, Value), (u16, String)> {
    apply_resume_body_checked(
        raw_body,
        id,
        header_key,
        allow_header_key_on_probe,
        Ok(human),
    )
}

fn apply_resume_body_checked(
    raw_body: &[u8],
    id: &str,
    header_key: Option<String>,
    allow_header_key_on_probe: bool,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: ResumeBody = serde_json::from_slice(raw_body).map_err(|error| {
        (
            400,
            format!("{BAD_REQUEST}the body is not a resume: {error}"),
        )
    })?;
    let mission: i64 = id
        .parse()
        .ok()
        .filter(|mission| *mission > 0)
        .ok_or_else(|| (400, format!("{BAD_REQUEST}bad mission {id}")))?;
    if body.probe {
        if body.halt.is_some()
            || body.key.is_some()
            || (!allow_header_key_on_probe && header_key.is_some())
        {
            return Err((
                400,
                format!("{BAD_REQUEST}a probe carries no halt and no key"),
            ));
        }
        probe_human_writer(human)?;
        return Ok((200, json!({ "writable": true, "mission": mission })));
    }
    let key = idempotency(body.key, header_key, "a resume")?;
    let halt = body.halt.ok_or_else(|| {
        (
            400,
            format!(
                "{BAD_REQUEST}a resume names the halt it resumes (\"halt\", the mission's \
                 halt.event), so that a page not refreshed resumes no other"
            ),
        )
    })?;
    match with_human_writer(human, |store| store.human_resume(mission, halt, &key))? {
        spawn_postgres::HumanResume::Resumed(event) => Ok((
            202,
            json!({ "event": event, "mission": mission, "halt": halt, "principal": "human" }),
        )),
        spawn_postgres::HumanResume::NoMission(why) => Err((404, why)),
        spawn_postgres::HumanResume::Refused(why) => Err((409, why)),
    }
}

/// `POST /api/missions/<id>/pause`, past the read guard (`access`): a person
/// holds mission `id` (objective 099), with an optional reason.
fn pause(
    mut request: Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match paused(&mut request, id, access, shared) {
        Ok(answer) => answer,
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

/// The body of `POST /api/missions/<id>/pause`: an optional reason. Nothing
/// else: no principal, no key. An empty body is a pause without one.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PauseBody {
    #[serde(default)]
    reason: Option<String>,
}

/// The checks of a person's pause after its method, then the record:
/// `(202, {ok, mission, event, reason, principal})`, or `(status, why)` when
/// refused.
fn paused(
    request: &mut Request,
    id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(u16, Value), (u16, String)> {
    let (body, header_key) = write_body(request, access, shared, "a pause")?;
    let pool = human_pool(shared);
    apply_pause_body_checked(&body, id, header_key.as_deref(), pool.as_ref())
}

fn apply_pause_body_checked(
    raw_body: &[u8],
    id: &str,
    key: Option<&str>,
    human: Result<&Arc<ipc::RoleConnPool>, &(u16, String)>,
) -> Result<(u16, Value), (u16, String)> {
    let body: PauseBody = if raw_body.iter().all(u8::is_ascii_whitespace) {
        PauseBody { reason: None }
    } else {
        serde_json::from_slice(raw_body).map_err(|error| {
            (
                400,
                format!("{BAD_REQUEST}the body is not a pause: {error}"),
            )
        })?
    };
    let mission: i64 = id
        .parse()
        .ok()
        .filter(|mission| *mission > 0)
        .ok_or_else(|| (400, format!("{BAD_REQUEST}bad mission {id}")))?;
    let reason = body
        .reason
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty());
    if reason
        .as_deref()
        .is_some_and(|reason| reason.chars().count() > 500)
    {
        return Err((
            400,
            format!("{BAD_REQUEST}a pause's reason is at most 500 characters"),
        ));
    }
    match with_human_writer(human, |store| {
        store.human_pause(mission, reason.as_deref(), key)
    })? {
        spawn_postgres::HumanPause::Paused(event) => Ok((
            202,
            json!({ "ok": true, "mission": mission, "event": event,
                    "reason": reason, "principal": "human" }),
        )),
        spawn_postgres::HumanPause::NoMission(why) => Err((404, why)),
        spawn_postgres::HumanPause::Refused(why) => Err((409, why)),
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_FEATURE_COVERAGE_SOURCE: std::cell::RefCell<
        Option<crate::config::FeatureCoverageSource>,
    > = const { std::cell::RefCell::new(None) };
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

fn snapshot_read_only_refusal(
    snapshot_path: &std::path::Path,
    op: SnapshotReadOnlyOp,
) -> (u16, Value) {
    let reason = crate::feature_inventory::PRECOMPUTED_SNAPSHOT_READ_ONLY_REASON;
    let message = match op {
        SnapshotReadOnlyOp::Associate => format!(
            "the feature registry on this deployment is read-only, so the association \
             was not saved: {reason}"
        ),
        SnapshotReadOnlyOp::Scan => format!(
            "the feature registry on this deployment is read-only, so a live feature scan \
             cannot run (read GET /api/features/coverage for the precomputed snapshot): {reason}"
        ),
    };
    (
        409,
        json!({
            "error": message,
            "code": "registry_read_only",
            "registry_writable": false,
            "read_only_reason": reason,
            "registry_path": snapshot_path.display().to_string(),
        }),
    )
}

fn refuse_if_precomputed_snapshot(op: SnapshotReadOnlyOp) -> Result<(), (u16, Value)> {
    if let crate::config::FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } =
        default_feature_coverage_source()
    {
        return Err(snapshot_read_only_refusal(&snapshot_path, op));
    }
    Ok(())
}

/// `GET /api/features/coverage`: current feature-map file coverage report,
/// boundary policy, exclusions, wild files, stale references, and features.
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

/// `GET /api/features/coverage?mission=<id>`: [`feature_coverage_get`] for
/// that mission's project ([`feature_coverage_source_for_query`]), its refusals structured.
fn feature_coverage_mission_get(
    request: Request,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    let (status, body) = with_shared_reader(
        shared,
        || feature_coverage_for_query(query),
        |(st, _)| *st == 500,
        |err| {
            let (st, msg) = err.status_and_message();
            (st, json!({ "error": msg }))
        },
    );
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

pub(super) fn resolve_mission_coverage_source(
    missions: &Value,
    id: i64,
    default_source: &crate::config::FeatureCoverageSource,
    canonical_spawn_repo: Option<&std::path::Path>,
) -> Result<crate::config::FeatureCoverageSource, (u16, Value)> {
    let mission = missions
        .as_array()
        .into_iter()
        .flatten()
        .find(|mission| mission["id"].as_i64() == Some(id))
        .ok_or_else(|| {
            (
                404,
                json!({ "error": format!("no open objective mission {id}"),
                        "code": "mission_not_found", "mission": id }),
            )
        })?;
    match mission_paths(mission, id) {
        Ok((root, registry)) => match coverage_registry_checked(&registry, id) {
            Ok(()) => Ok(crate::config::FeatureCoverageSource::LiveRepo { root, registry }),
            Err(err) => {
                if std::fs::symlink_metadata(&registry)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                    && let crate::config::FeatureCoverageSource::PrecomputedSnapshot {
                        snapshot_path,
                    } = default_source
                    && feature_map::is_spawn_repo_mission_with(mission, canonical_spawn_repo)
                {
                    return Ok(crate::config::FeatureCoverageSource::PrecomputedSnapshot {
                        snapshot_path: snapshot_path.clone(),
                    });
                }
                Err(err)
            }
        },
        Err(err) => {
            if let crate::config::FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } =
                default_source
                && feature_map::is_spawn_repo_mission_with(mission, canonical_spawn_repo)
                && mission
                    .pointer("/objectives/features")
                    .is_some_and(Value::is_string)
            {
                return Ok(crate::config::FeatureCoverageSource::PrecomputedSnapshot {
                    snapshot_path: snapshot_path.clone(),
                });
            }
            Err(err)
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
        .and_then(|store| store.objective_missions().map_err(err))
        .map_err(|error| (500, json!({ "error": error })))?;
    let canonical_spawn_repo = crate::config::canonical_spawn_mission_repo();
    resolve_mission_coverage_source(
        &missions,
        id,
        &default_feature_coverage_source(),
        canonical_spawn_repo.as_deref(),
    )
}

/// The writable project root and feature registry for the mutation route
/// (`POST /api/features/associate`; reads resolve through
/// [`feature_coverage_source_for_query`]). Precomputed snapshots refuse
/// mutation with a structured 409 (`registry_read_only`) before resolving
/// any mission path.
fn feature_paths(query: &str) -> Result<(PathBuf, PathBuf), (u16, Value)> {
    refuse_if_precomputed_snapshot(SnapshotReadOnlyOp::Associate)?;
    match feature_coverage_source_for_query(query)? {
        crate::config::FeatureCoverageSource::LiveRepo { root, registry } => Ok((root, registry)),
        crate::config::FeatureCoverageSource::PrecomputedSnapshot { snapshot_path } => Err(
            snapshot_read_only_refusal(&snapshot_path, SnapshotReadOnlyOp::Associate),
        ),
    }
}

/// Shared HTTP + IPC handler for `POST /api/features/scan`: in precomputed
/// snapshot deployments, unconditionally refuses with structured 409
/// (`registry_read_only`) before resolving any mission path.
pub(super) fn feature_scan_for_query(query: &str) -> (u16, Value) {
    if let Err(refusal) = refuse_if_precomputed_snapshot(SnapshotReadOnlyOp::Scan) {
        return refusal;
    }
    feature_coverage_for_query(query)
}

/// Shared HTTP + IPC handler for `POST /api/features/associate`: refuses
/// precomputed snapshot deployments with structured 409 (`registry_read_only`)
/// before resolving any mission path.
pub(super) fn feature_associate_for_query(query: &str, raw_body: &[u8]) -> (u16, Value) {
    if let Err(refusal) = refuse_if_precomputed_snapshot(SnapshotReadOnlyOp::Associate) {
        return refusal;
    }
    match feature_paths(query) {
        Ok((root, registry)) => match feature_associate_at(&root, &registry, raw_body) {
            Ok(ans) | Err(FeatureAssociateRefusal::Structured(ans)) => ans,
            Err(FeatureAssociateRefusal::Plain((st, msg))) => (st, json!({ "error": msg })),
        },
        Err(refusal) => refusal,
    }
}

/// A query parameter as given (`None` when absent, `Some("")` for bare
/// `?name` or `?name=`).
pub(super) fn query_param<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|pair| match pair.split_once('=') {
            Some((key, value)) => (key == name).then_some(value),
            None => (pair == name).then_some(""),
        })
}

/// The `mission` of a coverage request's query as given: `None` when the
/// query names none, `Some("")` for a bare `mission` or an empty
/// `mission=` (refused as a bad mission, never read as the default
/// project).
pub(super) fn mission_query(query: &str) -> Option<&str> {
    query_param(query, "mission")
}

/// 400 `not_a_coverage_registry` when mission `id`'s `--features` file is
/// not a coverage registry [`crate::feature_inventory::load_registry`]
/// takes (missing, unreadable, or a legacy identity-only feature map).
fn coverage_registry_checked(registry: &Path, id: i64) -> Result<(), (u16, Value)> {
    crate::feature_inventory::load_registry(registry)
        .map(|_| ())
        .map_err(|error| {
            (
                400,
                json!({
                    "error": format!(
                        "{BAD_REQUEST}mission {id}'s --features file is not a coverage \
                         registry: {error}"
                    ),
                    "code": "not_a_coverage_registry",
                    "mission": id,
                }),
            )
        })
}

/// Mission `id`'s registry and project root ([`mission_paths`]), from the
/// open objective missions `missions`: 404 when there is no such mission.
#[cfg(test)]
fn mission_feature_paths(missions: &Value, id: i64) -> Result<(PathBuf, PathBuf), (u16, Value)> {
    let mission = missions
        .as_array()
        .into_iter()
        .flatten()
        .find(|mission| mission["id"].as_i64() == Some(id))
        .ok_or_else(|| {
            (
                404,
                json!({ "error": format!("no open objective mission {id}"),
                        "code": "mission_not_found", "mission": id }),
            )
        })?;
    mission_paths(mission, id)
}

/// Mission row `mission`'s (id `id`) registry, its `objectives.features` as
/// configured (a relative path beside its backlog; never rewritten, so it
/// is opened and saved as the OS resolves it, symlinks and `..` included),
/// and the project root it belongs to; 400 when it names no `--features`
/// registry.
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
                    "{BAD_REQUEST}mission {id} has no --features registry configured \
                     (spawn mission configure {id} --features <registry.json>)"
                ),
            )
        })?;
    let backlog = json!({ "backlog": mission.pointer("/objectives/backlog") });
    let registry = feature_map::resolve(&backlog, given)
        .map_err(|error| refused(400, "no_features_registry", format!("{BAD_REQUEST}{error}")))?;
    let root = crate::feature_inventory::project_root_for_registry(&registry);
    Ok((root, registry))
}

/// `GET /api/features/coverage/projects`: every project the coverage page
/// can read ([`coverage_projects`]), over all open objective missions (no
/// `/api/features` mission limit).
fn feature_coverage_projects() -> Result<Value, String> {
    let store = open_store()?;
    let missions = store.objective_missions().map_err(err)?;
    Ok(coverage_projects(&missions))
}

/// Resolve `(root, registry)` for one eligible open objective mission (used
/// by [`coverage_projects`] and named `?project=` resolution).
pub(super) fn coverage_mission_paths(mission: &Value, id: i64) -> Option<(PathBuf, PathBuf)> {
    let (root, registry) = mission_paths(mission, id).ok()?;
    coverage_registry_checked(&registry, id).ok()?;
    Some((root, registry))
}

/// `{"projects": [{mission, text, registry_path, root}]}`: each mission of
/// `missions` whose `--features` file is a coverage registry
/// ([`coverage_registry_checked`]), in mission order; a mission without
/// one, or with a legacy identity-only map, is left out.
fn coverage_projects(missions: &Value) -> Value {
    let projects: Vec<Value> = missions
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|mission| {
            let id = mission["id"].as_i64()?;
            let (root, registry) = coverage_mission_paths(mission, id)?;
            Some(json!({
                "mission": id,
                "text": mission["text"],
                "registry_path": registry.display().to_string(),
                "root": root.display().to_string(),
            }))
        })
        .collect();
    json!({ "projects": projects })
}

/// `POST /api/features/scan`: one-click unassociated-file ("野文件") scan.
/// Performs a fresh read-only project inventory scan; never modifies or
/// deletes any file on disk.
fn feature_scan_post(
    mut request: Request,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    match access {
        AuthPrincipal::AdminToken
        | AuthPrincipal::DeviceOperator {
            via_cookie: false, ..
        } => {}
        AuthPrincipal::DeviceOperator {
            via_cookie: true, ..
        } => {
            if !device_auth::cookie_request_is_same_origin(&request) {
                return request
                    .respond(json_response(
                        403,
                        &json!({ "error": "forbidden: a scan using a device cookie needs this page's own Origin" }),
                    ))
                    .map_err(|error| error.to_string());
            }
        }
        AuthPrincipal::ReadOnlyViewer { .. } | AuthPrincipal::DeviceViewer { .. } => {
            return refuse_readonly_mutation(request);
        }
        AuthPrincipal::LocalOwner => {
            if !same_origin(header(&request, "Host"), header(&request, "Origin")) {
                return request
                    .respond(json_response(
                        403,
                        &json!({ "error": "forbidden: a scan without the token needs this page's own Origin" }),
                    ))
                    .map_err(|error| error.to_string());
            }
        }
    }
    let _ = read_body(&mut request);
    let (status, body) = with_shared_reader(
        shared,
        || feature_scan_for_query(query),
        |(st, _)| *st == 500,
        |err| {
            let (st, msg) = err.status_and_message();
            (st, json!({ "error": msg }))
        },
    );
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

/// Body of `POST /api/features/associate`: one repo-relative file path and
/// one or more genuine feature IDs to associate it with (many-to-many).
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FeatureAssociateBody {
    path: String,
    features: Vec<String>,
}

/// `POST /api/features/associate`: validate and atomically persist a
/// many-to-many file-to-feature association, returning the refreshed scan
/// report and association update summary.
fn feature_associate_post(
    mut request: Request,
    query: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match feature_associate_checked(&mut request, query, access, shared) {
        Ok(answer) | Err(FeatureAssociateRefusal::Structured(answer)) => answer,
        Err(FeatureAssociateRefusal::Plain((status, error))) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

/// Why `POST /api/features/associate` did not save: a plain `(status,
/// message)` answered as `{"error": message}`, or a complete JSON body (the
/// read-only registry refusal carries its own fields).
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
        |err| {
            let (st, msg) = err.status_and_message();
            Err((st, json!({ "error": msg })))
        },
    )
    .map_err(FeatureAssociateRefusal::Structured)?;
    feature_associate_at(&root, &registry, &raw_body)
}

/// The association itself, against an explicit project root and registry
/// path: parse the body, refuse a read-only registry with a structured 409
/// before anything is attempted, then validate and save.
pub(super) fn feature_associate_at(
    root: &std::path::Path,
    registry: &std::path::Path,
    raw_body: &[u8],
) -> Result<(u16, Value), FeatureAssociateRefusal> {
    let body: FeatureAssociateBody = serde_json::from_slice(raw_body).map_err(|error| {
        (
            400,
            format!(
                "{BAD_REQUEST}the body must be {{\"path\": ..., \"features\": [...]}}: {error}"
            ),
        )
    })?;
    let read_only = |reason: Option<String>| {
        let reason = reason.unwrap_or_else(|| "the feature registry is read-only".to_string());
        FeatureAssociateRefusal::Structured((
            409,
            json!({
                "error": format!(
                    "the feature registry on this deployment is read-only, so the association \
                     was not saved: {reason}"
                ),
                "code": "registry_read_only",
                "registry_writable": false,
                "read_only_reason": reason,
                "registry_path": registry.display().to_string(),
            }),
        ))
    };
    let writability = crate::feature_inventory::probe_registry_writable(registry);
    if !writability.writable {
        return Err(read_only(writability.read_only_reason));
    }
    crate::feature_inventory::api_associate_payload(root, registry, &body.path, &body.features)
        .map(|payload| (200, payload))
        .map_err(|error| {
            // The registry may have turned read-only between the probe and
            // the save: answer that the same way, never as a raw OS error.
            let again = crate::feature_inventory::probe_registry_writable(registry);
            if again.writable {
                FeatureAssociateRefusal::Plain((400, format!("{BAD_REQUEST}{error}")))
            } else {
                read_only(again.read_only_reason)
            }
        })
}

/// Whether `origin` is this page's own: present, and the same host over
/// http as the request's `Host`.
fn same_origin(host: Option<&str>, origin: Option<&str>) -> bool {
    let (Some(host), Some(origin)) = (host, origin) else {
        return false;
    };
    origin
        .trim()
        .strip_prefix("http://")
        .is_some_and(|rest| authority(rest) == authority(host))
}

/// Whether a `Content-Type` value is JSON's (`application/json`, with any
/// parameters).
fn is_json(content_type: Option<&str>) -> bool {
    content_type
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// A request's body, at most [`MAX_INPUT_BODY`] bytes (413 past it: a
/// declared length is refused unread).
fn read_body(request: &mut Request) -> Result<Vec<u8>, (u16, String)> {
    use std::io::Read;
    let too_big = || {
        (
            413,
            format!("the body is over {MAX_INPUT_BODY} bytes, the most an input takes"),
        )
    };
    if request
        .body_length()
        .is_some_and(|length| length > MAX_INPUT_BODY)
    {
        return Err(too_big());
    }
    let mut body = Vec::new();
    let limit = u64::try_from(MAX_INPUT_BODY).unwrap_or(u64::MAX) + 1;
    Read::take(request.as_reader(), limit)
        .read_to_end(&mut body)
        .map_err(|error| {
            (
                400,
                format!("{BAD_REQUEST}the body could not be read: {error}"),
            )
        })?;
    if body.len() > MAX_INPUT_BODY {
        return Err(too_big());
    }
    Ok(body)
}

/// `text` as a person types it, or why it is not: present, not blank, at
/// most [`MAX_INPUT_TEXT`] bytes, and no control character but tab and line
/// ends (an escape would reach the engine's terminal as keys).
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
        .any(|character| character.is_control() && !matches!(character, '\t' | '\n' | '\r'))
    {
        return Err(
            "the text holds a control character; only tab and line ends are typed".to_string(),
        );
    }
    Ok(text)
}

/// `Referrer-Policy: no-referrer`, on the page, its files and every JSON
/// answer: the address of a page opened by a pairing link (`/#token=sd1.…`,
/// or the older `/?token=…`) holds a credential until the page takes it out,
/// and a `Referer` would carry a query's to whatever the page loads or
/// links to. With this policy the browser sends none.
pub(super) fn no_referrer() -> Header {
    Header::from_bytes("Referrer-Policy", "no-referrer").expect("static header is valid")
}

/// R6 P2-5: the single #444 server-error capture entry point for error
/// responses produced inside a request boundary — both the JSON
/// [`json_response`] path and the raw early-JSON path in
/// [`crate::serve::attach::route_early_json`]. It gates on `status >= 500`
/// (4xx client errors are not server errors), attributes the record to the
/// thread-local route set by the RAII `RequestScope` at the boundary and
/// refined inside `handle` (falling back to `/`), and hands the summary to
/// the core helper which redacts it and computes the stable fingerprint.
/// The receive-thread admission overload path deliberately does NOT use
/// this: it calls [`capture_overload`] with the static `/overload` shape so
/// an overload episode key can never embed a caller-supplied path/query.
pub(super) fn capture_server_error(status: u16, summary: &str) {
    if status < 500 {
        return;
    }
    let route = server_error::current_route().unwrap_or_else(|| "/".to_owned());
    server_error::capture_http(ServerErrorService::SpawnServe, &route, status, summary);
}

fn json_response(status: u16, body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    // Issue #444: every JSON error at status >= 500 produced inside a
    // request boundary is a server error worth aggregating. The route is
    // the thread-local attribution set by the RAII `RequestScope` at the
    // boundary and refined to the canonical path inside `handle`; the core
    // helper redacts the summary and computes the stable fingerprint.
    // Receive-thread admission overloads have no scope and must use
    // [`json_response_plain`] plus the explicit static `/overload` capture.
    if status >= 500 {
        let summary = body
            .get("error")
            .and_then(Value::as_str)
            .map_or_else(|| body.to_string(), str::to_owned);
        capture_server_error(status, &summary);
    }
    json_response_plain(status, body)
}

/// Build a JSON response with the standard content-type and
/// `Referrer-Policy` headers WITHOUT the automatic #444 error capture.
/// Callers that own the attribution — the receive loop's admission 503s,
/// which capture the static `/overload` shape explicitly — use this so an
/// overload episode key can never embed a caller-supplied path or query.
fn json_response_plain(status: u16, body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    let header = Header::from_bytes("Content-Type", "application/json; charset=utf-8")
        .expect("static header is valid");
    let response = Response::from_string(body.to_string())
        .with_status_code(status)
        .with_header(header)
        .with_header(no_referrer());
    match successor_link() {
        Some(link) => response.with_header(link),
        None => response,
    }
}

/// R2 P1#8: every serve admission overload — stream-slot exhaustion or the
/// bounded request queue being full — folds into ONE static
/// `("serve", "/overload")` episode shape instead of one shape per caller
/// path. The installed sink is a bounded `sync_channel(256)` with a
/// background flusher and `try_send`, so this never blocks admission on
/// spool I/O.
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
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|state| {
            // The list shows the judgement's state, reason, confidence and
            // judge; its evidence (the screen it saw, most of the bytes) is
            // the session's own read (`/api/sessions/<id>`, `/api/fleet`).
            let mut observation = json!(state.observation);
            if let Some(fields) = observation.as_object_mut() {
                fields.remove("evidence");
            }
            json!({
                "session_id": state.session_id.as_str(),
                "agent_id": state.agent_id.as_str(),
                "observation": observation,
                "session_seq": state.session_seq.0,
                "recorded_at_ms": state.recorded_at.0,
            })
        })
        .collect();
    let rsi = objective_missions(&store)?.first().map(rsi_summary);
    Ok(json!({ "sessions": sessions, "rsi": rsi }))
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| {
            i64::try_from(time.as_millis()).unwrap_or(i64::MAX)
        })
}

/// `/api/missions`: the board, each task with its stages from the store
/// (`stages`: `[{stage, verdict?, at_ms, took_ms?}]`, oldest first) and its
/// last gate verdict (`last_gate`: `{verdict, reason, metric, candidate,
/// at_ms}` or null), each mission with the owner's `hold` on its source (the
/// active hold's event id, or null), and `holds`: every active hold
/// (`{source, hold, main, by, reason, held_at_ms, expires_ms, waiting}`). A task's `brief`, `review_note` and `report` are their
/// first lines, each with its length in bytes (`brief_bytes`, ...); a
/// closed mission's or a cancelled task's report is its length alone
/// ([`answers::slim_board`]). The texts in full are
/// `/api/tasks/<n>`. Each mission carries its `mission_name`, each
/// task its `label`, `task_title` and `mission_name`, each resident its
/// `label` ([`labels`]).
fn missions(query: &str) -> Result<Value, String> {
    let store = open_store()?;
    let mut board = store.mission_board(50).map_err(err)?;
    let gates = store.last_gates().map_err(err)?;
    with_last_gates(&mut board, &gates);
    let activity = store.task_activity().map_err(err)?;
    with_activity(&mut board, &activity);
    // Home's and the task detail's view of the job a task waits on now: a
    // failed read leaves every `remote` null, never fails the board.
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
    if flag_param(query, "summary") {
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
    let Some(missions) = board.get_mut("missions").and_then(Value::as_array_mut) else {
        return;
    };
    for mission in missions {
        let Some(tasks) = mission.get_mut("tasks").and_then(Value::as_array_mut) else {
            continue;
        };
        for task in tasks {
            let Some(id) = task.get("id").and_then(Value::as_i64) else {
                continue;
            };
            if let Some(view) = views.get(&id)
                && let Ok(val) = serde_json::to_value(view)
                && let Some(obj) = task.as_object_mut()
            {
                obj.insert("recovery".to_string(), val);
            }
        }
    }
}

/// `/api/verifications`: what `spawn verify list` prints (crate::verify),
/// read through the reader login on request.
fn verifications() -> Result<Value, String> {
    let store = open_store()?;
    let facts = store.verification_facts().map_err(err)?;
    Ok(crate::verify::list(&facts, now_ms()))
}

/// `/api/grading`: the grading catalog (docs/agent-grading.md) as the web
/// reads it ([`crate::grading::api_catalog_with_samples`]): every preset as
/// `spawn grade list --json` prints it, with its routing grade, the profile it
/// runs as (its named execution profile, else its model profile), `driver`,
/// `label_only`, `tier_role`, and whether it is due an anti-starvation
/// re-probe now; every profile the catalog names; and strictly additive
/// read-only PV5 28-day calibration window readiness metrics. Read through the
/// reader login like every other read.
fn grading() -> Result<Value, String> {
    let store = open_store()?;
    let catalog = store.grading_catalog().map_err(err)?;
    let activity = store.grading_activity().map_err(err)?;
    let samples = store.grading_pv5_samples().map_err(err)?;
    let friction = crate::grading::system_friction(&store, &catalog).map_err(err)?;
    let now = now_ms();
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
        .episode_parity_report(None, false)
        .map(|(eps, _, _, _)| eps)
        .unwrap_or_default();
    if let Ok(prices) = crate::model_prices::Prices::from_env() {
        payload["resource_routing"] = crate::grading::resource_routing::api_resource_routing(
            &catalog, &nodes, &episodes, &prices, now,
        );
    }
    Ok(payload)
}

/// Evaluate whether a `spawn-node` v1 host has missed heartbeats past `lost_after_ms`
/// (`spawn_node_failover_policy.lost_ms`, default [`spawn_postgres::DEFAULT_NODE_LOST_MS`]).
fn v1_node_is_lost(node: &spawn_postgres::NodeV1, now: i64, lost_after_ms: i64) -> bool {
    node.status == spawn_postgres::NodeStatus::Active
        && node
            .last_beat_ms
            .is_none_or(|beat| now.saturating_sub(beat) > lost_after_ms)
}

fn v1_node_state(node: &spawn_postgres::NodeV1, now: i64, lost_after_ms: i64) -> String {
    let mut state = if node.status == spawn_postgres::NodeStatus::Active
        && v1_node_is_lost(node, now, lost_after_ms)
    {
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

fn v1_node_json(
    node: &spawn_postgres::NodeV1,
    now: i64,
    lost_after_ms: i64,
    release: Option<&spawn_postgres::NodeRelease>,
) -> Value {
    let hw = hardware::project_v1_hardware(node);
    let heartbeat = node.last_beat_ms.map(|at_ms| {
        json!({
            "at_ms": at_ms,
            "load1": hw.load1,
            "mem_available": hw.mem_available_bytes,
            "tmpfs_free_mb": hw.tmpfs_free_mb,
            "tmpfs_total_mb": hw.tmpfs_total_mb,
            "capacities": hw.capacities,
            "power": node.power,
        })
    });
    let rollout = crate::nodes::rollout::rollout_for(node, release);
    json!({
        "name": node.name,
        "proto": "node-v1",
        "node_id": node.node_id,
        "cell_id": node.cell_id,
        "status": node.status,
        "state": v1_node_state(node, now, lost_after_ms),
        "drained": node.drained,
        "degraded": node.degraded,
        "lost": v1_node_is_lost(node, now, lost_after_ms),
        // Issue #622: whether its loss is an outage (its spec's
        // `availability:intermittent` label says it is not).
        "always_on": crate::nodes::availability::NodeAvailability::from_labels(
            hw.labels.iter().map(String::as_str),
        )
        .always_on(),
        "host_fault_strikes": node.host_fault_strikes,
        "last_beat_ms": node.last_beat_ms,
        // Why a beating node still takes no grant: its own beat's state,
        // its readiness, and whether it holds the spec it was given. A
        // reader of the list counts live capacity by these, as the
        // supervisor's capacity section does ([`v1_takes_grants`]).
        "beat_state": node.beat_state,
        "unready_reasons": node.unready_reasons,
        "spec_matched": node.spec_matched,
        "spec_sha256": node.spec_sha256,
        "warm_bases": node.warm_bases,
        "power": node.power,
        "build_sha": node.build_sha,
        "node_version": node.node_version,
        "upgrade": node.upgrade,
        "rollout": crate::nodes::rollout::rollout_json(rollout.as_ref()),
        "arch": hw.arch,
        "os": hw.os,
        "labels": hw.labels,
        "cores": hw.cores,
        "mem_total": hw.mem_total_bytes,
        "disk_total": hw.disk_total_bytes,
        "disk_free": hw.disk_free_bytes,
        "disks": hw.disks,
        "gpu": hw.gpu,
        "heartbeat": heartbeat,
        "cpu_pct": hw.cpu_pct,
        "mem_used_bytes": hw.mem_used_bytes,
        "mem_used_pct": hw.mem_used_pct,
    })
}

/// Whether an enrolled v1 node takes grants now: the rule the
/// supervisor's capacity section reads a node by (`crate::supervise`'s
/// `NodeHealth::Active`). Beating is not enough: a node drained, degraded,
/// whose own beat says `draining`, that gives an unready reason, or that
/// owes a new spec, is granted nothing, so the merged list never calls it
/// `live` and nothing is scheduled on it (`nodes::power::schedulable`).
fn v1_takes_grants(node: &spawn_postgres::NodeV1, now: i64, lost_after_ms: i64) -> bool {
    node.status == spawn_postgres::NodeStatus::Active
        && !v1_node_is_lost(node, now, lost_after_ms)
        && !node.drained
        && !node.degraded
        && node
            .beat_state
            .as_deref()
            .is_some_and(|state| state != "draining")
        && node.unready_reasons.is_empty()
        && node.spec_matched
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
            .map(|node| v1_node_state(node, now, lost_after_ms))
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
                    if let Some(fields) = obj.as_object_mut() {
                        fields.insert("state".to_string(), Value::String(mapped.to_string()));
                    }
                    obj
                })
                .collect(),
        );
        crate::nodes::power::with_soft_drain(&mut v1_array, threshold);
        if let Value::Array(mut items) = v1_array {
            for (entry, original_state) in items.iter_mut().zip(originals) {
                if let Some(fields) = entry.as_object_mut() {
                    fields.insert("state".to_string(), Value::String(original_state));
                }
            }
            all.extend(items);
        }
    }
    public_nodes(Value::Array(all))
}

fn node_v1_lost_after_ms(store: &spawn_postgres::PostgresStore) -> Result<i64, String> {
    match store.node_failover_policy() {
        Ok(policy) => Ok(policy.lost_ms),
        Err(error) => {
            let message = error.to_string();
            if message.contains("spawn_node_failover_policy") && message.contains("does not exist")
            {
                Ok(spawn_postgres::DEFAULT_NODE_LOST_MS)
            } else {
                Err(message)
            }
        }
    }
}

/// `/api/nodes`: every legacy P1 node joined and not removed (multi-host P1,
/// crate nodes.rs) plus every enrolled `spawn-node` v1 node (`spawn_node_state`),
/// `{nodes: [...]}`, read through the reader login like every other read. No
/// clock in it, so an unchanged list keeps its ETag. Each node carries its
/// `power` (null without a battery or AC sensor) and the low-battery soft drain
/// at `SPAWN_NODE_LOW_BATTERY_PCT` (issue #91, crate nodes/power.rs):
/// `low_battery_drain`, `effective_drained` and `schedulable`, which leave
/// its `state` and the owner's drain as they are. An enrolled v1 node also
/// carries why a beating node still takes no grant: its last beat's
/// `beat_state` and `unready_reasons`, and `spec_matched` (false while it
/// owes a new spec). `schedulable` is false for every one of them
/// ([`v1_takes_grants`]), and Home counts such a node degraded, never
/// live.
fn nodes() -> Result<Value, String> {
    let store = open_store()?;
    Ok(json!({ "nodes": merged_nodes(&store)? }))
}

/// Every node `/api/nodes` lists (legacy P1 joins, then enrolled
/// `spawn-node` v1 nodes), as the web reads them ([`public_nodes`]): the
/// one list `/api/nodes`, `/api/fleet` and `/api/home` answer with.
fn merged_nodes(store: &spawn_postgres::PostgresStore) -> Result<Value, String> {
    let p1 = store.nodes().map_err(|error| error.to_string())?;
    let v1 = match store.nodes_v1() {
        Ok(nodes) => nodes,
        Err(error) => {
            let message = error.to_string();
            if message.contains("spawn_node_state") && message.contains("does not exist") {
                Vec::new()
            } else {
                return Err(message);
            }
        }
    };
    let lost_ms = if v1.is_empty() {
        spawn_postgres::DEFAULT_NODE_LOST_MS
    } else {
        node_v1_lost_after_ms(store)?
    };
    // Issue #350: the active release drives each node's `rollout` verdict.
    // A missing ledger (older schema) or a read error degrades to null
    // rollouts rather than failing the whole nodes API.
    let release = match store.node_release() {
        Ok(release) => release,
        Err(error) => {
            eprintln!("/api/nodes: active node release not read: {error}");
            None
        }
    };
    Ok(merge_nodes_with_v1(
        p1,
        &v1,
        now_ms(),
        crate::nodes::power::low_battery_from_env(),
        lost_ms,
        release.as_ref(),
    ))
}

/// The store's nodes as the web reads them: without where each is reached
/// (its ssh destination, its tcp or udp endpoint, its coordinator's URL),
/// its note nor its public key; how it is reached (`transport`, `mode`,
/// its hops' names in `via`), its `state`, `role` and `zone` stay. Every
/// node says `always_on` (issue #622): a P1 join's own `false` is kept,
/// anything else is `true` ([`crate::nodes::availability`]).
fn public_nodes(mut nodes: Value) -> Value {
    for node in nodes.as_array_mut().into_iter().flatten() {
        let always_on = crate::nodes::availability::NodeAvailability::of_node(node).always_on();
        if let Some(node) = node.as_object_mut() {
            node.insert("always_on".to_string(), Value::Bool(always_on));
            node.remove("ssh");
            node.remove("endpoint");
            node.remove("note");
            node.remove("pubkey");
        }
    }
    nodes
}

/// `/api/tasks/<n>`: one task's brief, report and review note in
/// full, `{id, mission_id, brief, report, review_note, updated_at_ms}`, as
/// the Missions page asks when a task is opened.
fn mission_task(task: &str) -> Result<Value, String> {
    let id: i64 = task
        .parse()
        .map_err(|_| format!("{BAD_REQUEST}bad task {task}"))?;
    let store = open_store()?;
    store
        .task_texts(id)
        .map_err(err)?
        .ok_or_else(|| format!("task {id} does not exist"))
}

const EPISODES_DEFAULT_LIMIT: usize = 50;
const EPISODES_MAX_LIMIT: usize = 200;
/// Safe JSON body ceiling well below `spawn-node-edge`'s 4 MiB (`4_194_304`) IPC cap.
const EPISODES_MAX_BODY_BYTES: usize = 3_500_000;

fn parse_episodes_mission_query(query: &str) -> Result<Option<i64>, String> {
    let Some(raw) = mission_query(query) else {
        return Ok(None);
    };
    raw.parse::<i64>()
        .map(Some)
        .map_err(|_| format!("{BAD_REQUEST}bad mission {raw}"))
}

fn parse_episodes_limit_query(query: &str) -> Result<usize, String> {
    let Some(raw) = query_param(query, "limit") else {
        return Ok(EPISODES_DEFAULT_LIMIT);
    };
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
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
        "mission": mission_id,
        "episodes": episodes,
        "summary": summary,
        "parity_ok": parity_ok,
        "warnings": summary["warnings"].as_u64().unwrap_or(0),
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
    let mut lo = 1usize;
    let mut hi = bounded.len();
    let mut best = 0usize;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let candidate = episodes_payload(mission_id, &bounded[..mid], summary, parity_ok, drifts);
        if candidate.to_string().len() <= max_bytes {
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
            .map(|text| truncate_utf8(text, 4096));
        trimmed.review_note = trimmed
            .review_note
            .as_deref()
            .map(|text| truncate_utf8(text, 4096));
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

/// Read-only `GET|HEAD /api/episodes[?mission=<id>&limit=<n>]` JSON answer with weak ETag
/// validation (no wall clock in the body so identical snapshots yield `304`).
pub(in crate::serve) fn episodes_answer(query: &str) -> answers::Answer {
    let read = (|| -> Result<Value, String> {
        let mission_id = parse_episodes_mission_query(query)?;
        let limit = parse_episodes_limit_query(query)?;
        let store = open_store()?;
        let (episodes, summary, parity_ok, drifts) = store
            .episode_parity_report(mission_id, false)
            .map_err(err)?;
        Ok(bounded_episodes_payload(
            mission_id, episodes, limit, &summary, parity_ok, &drifts,
        ))
    })();
    answers::answer("/api/episodes", read, BAD_REQUEST)
}

const STORAGE_TREE_DEFAULT_LIMIT: usize = 120;
const STORAGE_TREE_MAX_LIMIT: usize = 500;
const STORAGE_PROJECT_MAX_LEN: usize = 256;
const STORAGE_REF_LOG_SCAN_MAX: usize = 500;
const STORAGE_HISTORY_MAX: usize = 80;
const SNAPSHOT_ANCESTOR_MAX_DEPTH: usize = 32;
const SNAPSHOT_CHILDREN_SCAN_MAX: usize = 256;

fn parse_storage_tree_query(query: &str) -> Result<(Option<String>, usize), String> {
    let project = parameter(query, "project")
        .map(|text| percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad project {text}")))
        .transpose()?
        .filter(|text| !text.is_empty());
    if let Some(ref proj) = project
        && (proj.len() > STORAGE_PROJECT_MAX_LEN || proj.chars().any(char::is_control))
    {
        return Err(format!("{BAD_REQUEST}bad project"));
    }
    let limit = match parameter(query, "limit") {
        None => STORAGE_TREE_DEFAULT_LIMIT,
        Some(raw) => {
            if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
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
        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Ok(SnapshotLookup::Digest(normalized));
    }
    if normalized.len() == 40 && normalized.bytes().all(|byte| byte.is_ascii_hexdigit()) {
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
    if lower.contains("rollback") || lower.contains("rolled-back") || lower.contains("rolled_back")
    {
        RefLogAction::RolledBack
    } else if lower.contains("retire") {
        RefLogAction::Retired
    } else if lower.contains("land") || lower.contains("merge") {
        RefLogAction::Merged
    } else if lower.contains("fast-forward")
        || lower.contains("fast_forward")
        || lower.contains("fast forward")
        || lower.contains("checkpoint")
        || lower.contains("commit")
    {
        RefLogAction::FastForwarded
    } else {
        RefLogAction::Moved
    }
}

fn is_missing_d6_relation(error: &spawn_core::port::StoreError) -> bool {
    let text = error.to_string();
    text.contains("does not exist") || text.contains("42P01")
}

fn list_all_refs_safe(
    store: &spawn_postgres::PostgresStore,
) -> Result<Vec<spawn_postgres::RefRow>, String> {
    match store.list_refs(None) {
        Ok(rows) => Ok(rows),
        Err(error) if is_missing_d6_relation(&error) => Ok(Vec::new()),
        Err(error) => Err(err(error)),
    }
}

fn list_all_ref_logs_safe(
    store: &spawn_postgres::PostgresStore,
) -> Result<Vec<spawn_postgres::RefLogRow>, String> {
    let latest = match store.latest_ref_log_seq() {
        Ok(seq) => seq,
        Err(error) if is_missing_d6_relation(&error) => return Ok(Vec::new()),
        Err(error) => return Err(err(error)),
    };
    if latest == 0 {
        return Ok(Vec::new());
    }
    let max_scan = u64::try_from(STORAGE_REF_LOG_SCAN_MAX).unwrap_or(500);
    let after_seq = i64::try_from(latest.saturating_sub(max_scan)).unwrap_or(0);
    match store.list_ref_log_after(after_seq) {
        Ok(mut rows) => {
            if rows.len() > STORAGE_REF_LOG_SCAN_MAX {
                let excess = rows.len() - STORAGE_REF_LOG_SCAN_MAX;
                rows.drain(..excess);
            }
            Ok(rows)
        }
        Err(error) if is_missing_d6_relation(&error) => Ok(Vec::new()),
        Err(error) => Err(err(error)),
    }
}

fn get_snapshot_safe(
    store: &spawn_postgres::PostgresStore,
    lookup: &SnapshotLookup,
) -> Result<Option<spawn_postgres::SnapshotRow>, String> {
    let res = match lookup {
        SnapshotLookup::Digest(id) => store.get_snapshot(id),
        SnapshotLookup::GitOid(oid) => store.get_snapshot_by_oid(oid),
    };
    match res {
        Ok(row) => Ok(row),
        Err(error) if is_missing_d6_relation(&error) => Ok(None),
        Err(error) => Err(err(error)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorageBackend {
    D6,
}

impl StorageBackend {
    const fn as_str(self) -> &'static str {
        match self {
            Self::D6 => "d6",
        }
    }
}

fn detect_storage_backend(has_d6_data: bool) -> (StorageBackend, String) {
    let note = if has_d6_data {
        "D6 persistent CAS Merkle tree and PostgreSQL ref ledger active."
    } else {
        "D6 storage mode active; no D6 snapshots or refs have been recorded yet."
    };
    (StorageBackend::D6, note.to_string())
}

fn shell_token(text: &str) -> String {
    if !text.is_empty()
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/' | b':')
        })
    {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

fn short_snapshot_id(id: &str) -> String {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    hex.chars().take(12).collect()
}

fn ref_json(row: &spawn_postgres::RefRow) -> Value {
    json!({
        "name": row.name,
        "kind": classify_ref_kind(&row.name, row.kind).as_str(),
        "snapshot_id": row.snapshot,
        "updated_at_ms": row.updated_at_ms,
    })
}

fn ref_badge_json(row: &spawn_postgres::RefRow) -> Value {
    json!({
        "name": row.name,
        "kind": classify_ref_kind(&row.name, row.kind).as_str(),
        "updated_at_ms": row.updated_at_ms,
    })
}

fn ref_log_json(row: &spawn_postgres::RefLogRow) -> Value {
    json!({
        "seq": row.seq,
        "project": row.project,
        "name": row.name,
        "kind": classify_ref_kind(&row.name, row.kind).as_str(),
        "old_snapshot": row.old_snapshot,
        "new_snapshot": row.new_snapshot,
        "reason": row.reason,
        "action": classify_ref_log_action(row.old_snapshot.as_deref(), &row.reason).as_str(),
        "at_ms": row.at_ms,
    })
}

fn enqueue_snapshot_id(
    queue: &mut std::collections::VecDeque<String>,
    queued: &mut std::collections::HashSet<String>,
    id: &str,
) {
    if queued.insert(id.to_string()) {
        queue.push_back(id.to_string());
    }
}

fn collect_project_snapshots(
    store: &spawn_postgres::PostgresStore,
    project: &str,
    project_refs: &[&spawn_postgres::RefRow],
    project_logs: &[&spawn_postgres::RefLogRow],
    limit: usize,
) -> Result<(Vec<spawn_postgres::SnapshotRow>, bool), String> {
    let mut queue = std::collections::VecDeque::new();
    let mut queued = std::collections::HashSet::new();
    for r in project_refs {
        if classify_ref_kind(&r.name, r.kind) == StorageRefKind::Main {
            enqueue_snapshot_id(&mut queue, &mut queued, &r.snapshot);
        }
    }
    for r in project_refs {
        enqueue_snapshot_id(&mut queue, &mut queued, &r.snapshot);
    }
    for entry in project_logs {
        enqueue_snapshot_id(&mut queue, &mut queued, &entry.new_snapshot);
        if let Some(old) = &entry.old_snapshot {
            enqueue_snapshot_id(&mut queue, &mut queued, old);
        }
    }

    let mut nodes = Vec::new();
    let mut seen_nodes = std::collections::HashSet::new();
    let mut truncated = false;
    while let Some(id) = queue.pop_front() {
        if nodes.len() >= limit {
            truncated = true;
            break;
        }
        let lookup = SnapshotLookup::Digest(id);
        let Some(row) = get_snapshot_safe(store, &lookup)? else {
            continue;
        };
        if row.project != project || !seen_nodes.insert(row.id.clone()) {
            continue;
        }
        for parent in &row.parents {
            enqueue_snapshot_id(&mut queue, &mut queued, parent);
        }
        nodes.push(row);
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
    if !matches!(request.method(), Method::Get | Method::Head) {
        return request
            .respond(not_allowed("GET"))
            .map_err(|error| error.to_string());
    }
    let answer = with_shared_reader(
        shared,
        || {
            if let Some(raw_id) = path.strip_prefix("/api/storage/snapshot/") {
                storage_snapshot_answer(raw_id)
            } else {
                storage_tree_answer(query)
            }
        },
        |a| a.status == 500,
        busy_answer,
    );
    let if_none_match = header(&request, "If-None-Match").map(str::to_string);
    answers::respond(request, &answer, if_none_match.as_deref())
}

fn empty_storage_tree_json(projects: &[String], backend: StorageBackend, mode_note: &str) -> Value {
    json!({
        "projects": projects,
        "active_project": Value::Null,
        "summary": {
            "total_snapshots": 0,
            "live_snapshots": 0,
            "collected_snapshots": 0,
            "active_refs": 0,
            "history_entries": 0,
            "truncated": false,
            "backend": backend.as_str(),
            "mode_note": mode_note,
        },
        "nodes": [],
        "refs": [],
        "history": [],
    })
}

fn storage_tree_for_store(
    store: &spawn_postgres::PostgresStore,
    requested_project: Option<&str>,
    limit: usize,
) -> Result<Value, String> {
    let all_refs = list_all_refs_safe(store)?;
    let all_logs = list_all_ref_logs_safe(store)?;
    let has_d6_data = !all_refs.is_empty() || !all_logs.is_empty();
    let (backend, mode_note) = detect_storage_backend(has_d6_data);

    let mut projects_set = BTreeSet::new();
    for r in &all_refs {
        projects_set.insert(r.project.clone());
    }
    for l in &all_logs {
        projects_set.insert(l.project.clone());
    }
    let projects: Vec<String> = projects_set.into_iter().collect();

    let active_project = requested_project.map(str::to_string).or_else(|| {
        all_refs
            .iter()
            .map(|r| r.project.clone())
            .min()
            .or_else(|| projects.first().cloned())
    });

    let Some(project) = active_project else {
        return Ok(empty_storage_tree_json(&projects, backend, &mode_note));
    };

    let mut project_refs: Vec<&spawn_postgres::RefRow> =
        all_refs.iter().filter(|r| r.project == project).collect();
    project_refs.sort_by(|a, b| {
        let a_main = classify_ref_kind(&a.name, a.kind) == StorageRefKind::Main;
        let b_main = classify_ref_kind(&b.name, b.kind) == StorageRefKind::Main;
        b_main.cmp(&a_main).then_with(|| a.name.cmp(&b.name))
    });

    let mut project_logs: Vec<&spawn_postgres::RefLogRow> =
        all_logs.iter().filter(|l| l.project == project).collect();
    project_logs.sort_by_key(|entry| std::cmp::Reverse(entry.seq));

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
        .filter(|row| row.state == spawn_postgres::SnapshotState::Live)
        .count();
    let collected_snapshots = nodes.len().saturating_sub(live_snapshots);

    let node_values: Vec<Value> = nodes
        .iter()
        .map(|row| {
            let attached = refs_by_snap.remove(row.id.as_str()).unwrap_or_default();
            json!({
                "snapshot_id": row.id,
                "parent_ids": row.parents,
                "tree_oid": row.tree,
                "created_at_ms": row.created_at_ms,
                "git_oid": row.git_oid,
                "state": row.state.as_str(),
                "refs": attached,
            })
        })
        .collect();
    let ref_values: Vec<Value> = project_refs.iter().map(|r| ref_json(r)).collect();
    let history_values: Vec<Value> = project_logs
        .iter()
        .take(STORAGE_HISTORY_MAX)
        .map(|l| ref_log_json(l))
        .collect();

    Ok(json!({
        "projects": projects,
        "active_project": project,
        "summary": {
            "total_snapshots": node_values.len(),
            "live_snapshots": live_snapshots,
            "collected_snapshots": collected_snapshots,
            "active_refs": ref_values.len(),
            "history_entries": project_logs.len(),
            "truncated": truncated,
            "backend": backend.as_str(),
            "mode_note": mode_note,
        },
        "nodes": node_values,
        "refs": ref_values,
        "history": history_values,
    }))
}

fn recovery_commands_for_snapshot(snap: &spawn_postgres::SnapshotRow) -> Vec<Value> {
    let short_id = short_snapshot_id(&snap.id);
    let proj_arg = shell_token(&snap.project);
    let bundle_arg = shell_token(&format!("/tmp/spawn-verify-{short_id}.bundle"));
    let git_arg = shell_token(&snap.git_oid);
    let branch_arg = shell_token(&format!("recover/{short_id}"));
    vec![
        json!({
            "id": "inspect_source",
            "label": "Inspect mission source",
            "description": "Read-only inspection of the mission source and mirror state.",
            "command": format!("spawn source show {proj_arg} --json"),
            "risk": "read_only",
        }),
        json!({
            "id": "verify_store",
            "label": "Verify D6 workspace store",
            "description": "Verify D6 CAS store, ref ledger, and .gc-fence via bundle roundtrip (run 'spawn storage reconcile --json' after PG restore; 'spawn storage gc --json' for CAS GC).",
            "command": format!("spawn storage verify-bundle --bundle {bundle_arg} --project {proj_arg} --json"),
            "risk": "read_only",
        }),
        json!({
            "id": "inspect_commit",
            "label": "Inspect projected commit",
            "description": "Show commit summary and touched paths for this snapshot's projected Git OID.",
            "command": format!("git show --stat {git_arg}"),
            "risk": "read_only",
        }),
        json!({
            "id": "create_branch",
            "label": "Create recovery branch",
            "description": "Non-destructive branch at this point-in-time snapshot to test or cherry-pick forward.",
            "command": format!("git checkout -b {branch_arg} {git_arg}"),
            "risk": "branch",
        }),
    ]
}

fn snapshot_ancestors(
    store: &spawn_postgres::PostgresStore,
    root: &spawn_postgres::SnapshotRow,
) -> Result<Vec<Value>, String> {
    let mut ancestors = Vec::new();
    let mut visited = std::collections::HashSet::from([root.id.clone()]);
    let mut queue = std::collections::VecDeque::new();
    for parent in &root.parents {
        if visited.insert(parent.clone()) {
            queue.push_back((parent.clone(), 1usize));
        }
    }
    while let Some((id, depth)) = queue.pop_front() {
        let lookup = SnapshotLookup::Digest(id);
        let Some(row) = get_snapshot_safe(store, &lookup)? else {
            continue;
        };
        ancestors.push(json!({
            "snapshot_id": row.id,
            "git_oid": row.git_oid,
            "tree_oid": row.tree,
            "parent_ids": row.parents,
            "state": row.state.as_str(),
            "created_at_ms": row.created_at_ms,
            "depth": depth,
        }));
        if depth < SNAPSHOT_ANCESTOR_MAX_DEPTH && ancestors.len() < SNAPSHOT_CHILDREN_SCAN_MAX {
            for next_parent in &row.parents {
                if visited.insert(next_parent.clone()) {
                    queue.push_back((next_parent.clone(), depth + 1));
                }
            }
        }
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

    let project_refs = match store.list_refs(Some(&snap.project)) {
        Ok(rows) => rows,
        Err(error) if is_missing_d6_relation(&error) => Vec::new(),
        Err(error) => return Err(err(error)),
    };
    let all_logs = list_all_ref_logs_safe(store)?;
    let mut project_logs: Vec<&spawn_postgres::RefLogRow> = all_logs
        .iter()
        .filter(|l| l.project == snap.project)
        .collect();
    project_logs.sort_by_key(|entry| std::cmp::Reverse(entry.seq));

    let ref_refs: Vec<&spawn_postgres::RefRow> = project_refs.iter().collect();
    let (project_nodes, _) = collect_project_snapshots(
        store,
        &snap.project,
        &ref_refs,
        &project_logs,
        SNAPSHOT_CHILDREN_SCAN_MAX,
    )?;

    let attached_refs: Vec<Value> = project_refs
        .iter()
        .filter(|r| r.snapshot == snap.id)
        .map(ref_badge_json)
        .collect();
    let children: Vec<Value> = project_nodes
        .iter()
        .filter(|candidate| candidate.parents.iter().any(|p| p == &snap.id))
        .map(|row| {
            json!({
                "snapshot_id": row.id,
                "git_oid": row.git_oid,
                "tree_oid": row.tree,
                "parent_ids": row.parents,
                "state": row.state.as_str(),
                "created_at_ms": row.created_at_ms,
            })
        })
        .collect();
    let scoped_history: Vec<Value> = project_logs
        .into_iter()
        .filter(|l| {
            l.new_snapshot == snap.id || l.old_snapshot.as_deref() == Some(snap.id.as_str())
        })
        .take(50)
        .map(ref_log_json)
        .collect();
    let ancestors = snapshot_ancestors(store, &snap)?;
    let recovery_commands = recovery_commands_for_snapshot(&snap);

    Ok(Some(json!({
        "snapshot": {
            "snapshot_id": snap.id,
            "project": snap.project,
            "parent_ids": snap.parents,
            "tree_oid": snap.tree,
            "git_oid": snap.git_oid,
            "state": snap.state.as_str(),
            "created_at_ms": snap.created_at_ms,
        },
        "refs": attached_refs,
        "ancestors": ancestors,
        "children": children,
        "history": scoped_history,
        "recovery_commands": recovery_commands,
    })))
}

enum OptionalStore {
    Unconfigured,
    Connected(PooledStore),
}

pub(in crate::serve) fn open_optional_store() -> Result<Option<PooledStore>, String> {
    match open_storage_store()? {
        OptionalStore::Unconfigured => Ok(None),
        OptionalStore::Connected(store) => Ok(Some(store)),
    }
}

fn open_storage_store() -> Result<OptionalStore, String> {
    let state = READER_CONTEXT.with(|cell| match cell.borrow().as_ref() {
        Some(ReaderContext::Pooled { .. }) => (false, true),
        #[cfg(test)]
        Some(ReaderContext::UrlOverride(url)) => (url.trim().is_empty(), true),
        None => (false, false),
    });
    if state.0 {
        return Ok(OptionalStore::Unconfigured);
    }
    if !state.1
        && env_value("SPAWN_SERVE_DATABASE_URL").is_none()
        && env_value("SPAWN_DATABASE_URL").is_none()
    {
        return Ok(OptionalStore::Unconfigured);
    }
    open_store().map(OptionalStore::Connected)
}

/// Read-only `GET|HEAD /api/storage/tree[?project=<name>&limit=<N>]` answer
/// with weak `ETag` validation (graceful empty response on empty ledger
/// or when `SPAWN_DATABASE_URL` is unset).
pub(in crate::serve) fn storage_tree_answer(query: &str) -> answers::Answer {
    let read = (|| -> Result<Value, String> {
        let (project, limit) = parse_storage_tree_query(query)?;
        match open_storage_store()? {
            OptionalStore::Unconfigured => {
                let (backend, _) = detect_storage_backend(false);
                Ok(empty_storage_tree_json(
                    &[],
                    backend,
                    "SPAWN_DATABASE_URL is not configured; D6 snapshot ledger is unavailable.",
                ))
            }
            OptionalStore::Connected(store) => {
                storage_tree_for_store(&store, project.as_deref(), limit)
            }
        }
    })();
    answers::answer("/api/storage/tree", read, BAD_REQUEST)
}

/// Read-only `GET|HEAD /api/storage/snapshot/<id>` answer (`400` on malformed id,
/// `404` when unknown or DB unconfigured, weak `ETag` / `304` on hit).
pub(in crate::serve) fn storage_snapshot_answer(raw_id: &str) -> answers::Answer {
    let read = (|| -> Result<(SnapshotLookup, Option<Value>), String> {
        let lookup = parse_snapshot_lookup(raw_id)?;
        let found = match open_storage_store()? {
            OptionalStore::Unconfigured => None,
            OptionalStore::Connected(store) => storage_snapshot_for_store(&store, &lookup)?,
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

/// Put each task's last gate verdict from `gates` (keyed by task id) on the
/// board.
fn with_last_gates(board: &mut Value, gates: &Value) {
    let Some(missions) = board.get_mut("missions").and_then(Value::as_array_mut) else {
        return;
    };
    for task in missions
        .iter_mut()
        .filter_map(|mission| mission.get_mut("tasks").and_then(Value::as_array_mut))
        .flatten()
    {
        let gate = task["id"]
            .as_i64()
            .and_then(|id| gates.get(id.to_string()))
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(fields) = task.as_object_mut() {
            fields.insert("last_gate".to_string(), gate);
        }
    }
}

/// Task liveness quiet/stalled thresholds (milliseconds), aligned with
/// `spawn-android` `FleetLivenessModel.kt` (`#63`).
const LIVENESS_TASK_QUIET_MS: i64 = 10 * 60_000;
const LIVENESS_TASK_STALLED_MS: i64 = 20 * 60_000;

/// Enrich `/api/missions` with top-level `generated_at_ms` and each task with
/// `last_event_at_ms`, `silence_ms`, and `liveness_state` (`active_working` /
/// `briefed_quiet` / `stalled` / `waiting_review` / `terminal`).
fn with_task_liveness(board: &mut Value, now_ms: i64) {
    if let Some(root) = board.as_object_mut() {
        root.insert("generated_at_ms".to_string(), json!(now_ms));
    }
    let Some(missions) = board.get_mut("missions").and_then(Value::as_array_mut) else {
        return;
    };
    for mission in missions {
        let gated = mission.get("gate").is_some_and(|gate| !gate.is_null());
        let Some(tasks) = mission.get_mut("tasks").and_then(Value::as_array_mut) else {
            continue;
        };
        for task in tasks {
            let latest_stage_at_ms =
                task.get("stages")
                    .and_then(Value::as_array)
                    .and_then(|stages| {
                        stages
                            .iter()
                            .filter_map(|stage| stage.get("at_ms").and_then(Value::as_i64))
                            .max()
                    });
            let fallback_ts = latest_stage_at_ms
                .or_else(|| task.get("updated_at_ms").and_then(Value::as_i64))
                .or_else(|| task.get("created_at_ms").and_then(Value::as_i64));
            let state = task
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (last_event_at_ms, silence_ms, liveness_state) = match state {
                "delivered" => {
                    let engine_at_ms = task
                        .get("activity")
                        .and_then(|activity| activity.get("at_ms"))
                        .and_then(Value::as_i64);
                    let delivered_since_ms = task
                        .get("activity")
                        .and_then(|activity| activity.get("since_ms"))
                        .and_then(Value::as_i64);
                    let last = engine_at_ms.or(delivered_since_ms).or(fallback_ts);
                    let silence = last.map(|ts| now_ms.saturating_sub(ts).max(0));
                    let liveness = if silence.is_some_and(|ms| ms >= LIVENESS_TASK_STALLED_MS) {
                        "stalled"
                    } else if engine_at_ms.is_none()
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
                // "assigned" and any unrecognized states read as briefed/quiet until delivered.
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

/// Put on each task what its worker did since the task reached it
/// (objective 211), from `activity` (keyed by task id, the delivered tasks
/// alone): `{since_ms, at_ms, event, tool_calls}` for a delivered task,
/// null for every other.
fn with_activity(board: &mut Value, activity: &Value) {
    let Some(missions) = board.get_mut("missions").and_then(Value::as_array_mut) else {
        return;
    };
    for task in missions
        .iter_mut()
        .filter_map(|mission| mission.get_mut("tasks").and_then(Value::as_array_mut))
        .flatten()
    {
        let delivered = task["state"] == "delivered";
        let found = task["id"]
            .as_i64()
            .and_then(|id| activity.get(id.to_string()))
            .filter(|_| delivered)
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(fields) = task.as_object_mut() {
            fields.insert("activity".to_string(), found);
        }
    }
}

/// Enrich `/api/missions` with each task's `remote`: the canonical remote
/// agent job it waits on and its latest gate job, each
/// `{job, state, attempts, max_attempts, node, enqueued_at_ms, leased_at_ms,
/// lease_expires_ms, grace_until_ms, queue_deadline_ms, finished_at_ms,
/// timeout_ms}`, under `{agent, gate}` (`null` for either none). Home and
/// the task detail read the same object, so a dead letter no successor
/// replaces and a gate whose lease still beats are told apart from a task
/// nobody picks up.
fn with_task_jobs(board: &mut Value, rows: &Value) {
    let mut jobs: std::collections::BTreeMap<i64, Value> = std::collections::BTreeMap::new();
    for row in rows.as_array().into_iter().flatten() {
        let Some(task) = row.get("task").and_then(Value::as_i64) else {
            continue;
        };
        let Some(fields) = row.as_object() else {
            continue;
        };
        let mut job = fields.clone();
        job.remove("task");
        let kind = job
            .remove("kind")
            .and_then(|kind| kind.as_str().map(str::to_string));
        let entry = jobs
            .entry(task)
            .or_insert_with(|| json!({"agent": null, "gate": null}));
        if let (Some(fields), Some(kind)) = (entry.as_object_mut(), kind) {
            fields.insert(kind, Value::Object(job));
        }
    }
    let Some(missions) = board.get_mut("missions").and_then(Value::as_array_mut) else {
        return;
    };
    for task in missions
        .iter_mut()
        .filter_map(|mission| mission.get_mut("tasks").and_then(Value::as_array_mut))
        .flatten()
    {
        let remote = task["id"]
            .as_i64()
            .and_then(|id| jobs.get(&id).cloned())
            .unwrap_or(Value::Null);
        if let Some(fields) = task.as_object_mut() {
            fields.insert("remote".to_string(), remote);
        }
    }
}

/// The RSI page (docs/fleet-architecture.md §10.4): every open objective
/// mission, read from the mission tables, the control stream and the
/// mission's backlog.
///
/// `GET /api/objectives` answers:
///
/// ```text
/// {
///   "generated_at_ms": 1793766328633,
///   "halt_after": 3,                      // rejections (or aborts) in a row that halt
///   "missions": [{                        // open objective missions, by id
///     "id": 4, "text": "...", "mission_name": "Spawn RSI",
///     "state": "open", "sources": ["..."],
///     "gate": "/.../rsi/scenarios", "accept": "gate",
///     "budget": {"minutes": 45, "tool_calls": 60} | null,
///     "baseline": "<commit>" | null,      // where the last landing left main
///     "halted": "<reason>" | null,        // set until a human resumes
///     "scenario_floor": 7, "gate_rejections": 0, "gate_aborts": 0,
///     "backlog": "/.../rsi/backlog" | null,
///     "backlog_error": "<why it could not be read>" | null,
///     "resident": {"name", "agent_id", "session_id", "state", "label",
///                  "task_title", "mission_name"} | null,
///     "next_objective": 3 | null,         // what the integrator assigns next:
///                                         // objectives::choose over the landings
///                                         // (and objective.solved records), the
///                                         // tasks in flight, attempts and holds
///     "objectives": [{                    // the backlog, by id
///       "id": 2, "title": "...", "prompt": "...", "recurring": true,
///       "metric": "ingest_total_ns" | null, "unit": "ns",
///       "direction": "lower" | "higher", "target": 1100 | null,
///       "owner_judged": false,            // the owner judges it, not the fleet
///       "feature": "cap-engine" | null,   // the FeatureMap capability it advances
///       "status": "open" | "solved" | "met" | "owner",   // "solved" by a landing
///                                         // or by an objective.solved record
///       "solved_on_base": {"event": 109278, "task": 201, "base": "<commit>",
///                          "at_ms": 1793724858211} | null,
///                                         // the integrator's objective.solved record
///                                         // (at_ms: when it was recorded)
///       "current": 1021 | null,           // latest landed metric value
///       "tasks": [10, 14],                // task ids for this objective
///       "landings": [{                    // landed tasks, oldest first
///         "task": 10, "at_ms": 1793724858211,
///         "metric": "METRIC ingest_total_ns baseline=1573 candidate=1021" | null,
///         "baseline": 1573 | null, "candidate": 1021 | null
///       }]
///     }],
///     "tasks": [{                         // newest first
///       "id", "label", "task_title", "mission_name",   // labels.rs
///       "kind", "agent_id", "session_id", "state", "revisions",
///       "objective", "candidate", "base", "metric", "scenario", "brief",
///       "review_note", "created_by", "created_at_ms", "delivered_at_ms",
///       "updated_at_ms",
///       "gates": [{                       // task.gated records, oldest first
///         "verdict": "accepted" | "rejected" | "aborted" | "conflict" | "incompatible"
///                    | "stale" | "no_room" | "host_fault",
///         "reason": "..." | null, "metric": "METRIC ..." | null,
///         "candidate": "<commit>" | null, "at_ms": 1793724858000
///       }]
///     }]
///   }]
/// }
/// ```
///
/// An objective's `prompt` is its first lines (about 1 KB), and a task's
/// `brief` and `review_note` are null, their lengths in bytes beside them
/// ([`answers::slim_rsi`]: `prompt_bytes`, `brief_bytes`,
/// `review_note_bytes`).
///
/// `GET /api/tasks/<n>/gate` answers one task: the fields above plus the full
/// `brief`, `report`, `gate_log` (the latest), `mission_id`, and `log` on
/// every gate verdict.
///
/// `GET /api/objectives/<m>/<n>` answers one objective's whole
/// prompt, `{mission, id, title, prompt, prompt_bytes}`, as the page asks
/// when the objective is pointed at.
///
/// `GET /api/objectives/pane[?mission=<id>]` answers the live pane of the mission's
/// resident (the first open objective mission by default), in the shape of
/// `/api/sessions/<id>/pane` plus `session_id`.
fn rsi_overview() -> Result<Value, String> {
    let store = open_store()?;
    let mut missions = objective_missions(&store)?;
    labels::label_rsi(&mut missions);
    answers::slim_rsi(&mut missions);
    Ok(json!({
        "generated_at_ms": now_ms(),
        "halt_after": HALT_AFTER,
        "missions": missions,
    }))
}

/// Open objective missions with their backlog's objectives filled in, each
/// with its tasks' outcomes (`PostgresStore::objective_outcomes`, the
/// integrator's own read) for [`with_objectives`]'s `next_objective`.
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

/// [`objective_missions`] with sources too, each with its `feature_map_live`.
pub(crate) fn feature_missions(
    store: &spawn_postgres::PostgresStore,
) -> Result<Vec<Value>, String> {
    with_backlogs(store, store.feature_missions().map_err(err)?)
}

/// `missions` with objectives filled in as [`objective_missions`] says, each
/// with its `feature_map_live` first: a relative backlog is read from its
/// snapshot where this host has no mirror ([`load_mission_backlog`]).
fn with_backlogs(
    store: &spawn_postgres::PostgresStore,
    missions: Value,
) -> Result<Vec<Value>, String> {
    let Value::Array(missions) = missions else {
        return Ok(Vec::new());
    };
    let live = store.feature_map_rows().map_err(err)?;
    missions
        .into_iter()
        .map(|mut mission| {
            mission["feature_map_live"] = live[mission["id"].to_string()].clone();
            if mission["objectives"].is_null() {
                return Ok(mission);
            }
            if let Some(id) = mission["id"].as_i64() {
                let outcomes = store.objective_outcomes(id).map_err(err)?;
                if let Some(fields) = mission.as_object_mut() {
                    fields.insert("outcomes".to_string(), outcomes);
                }
            }
            Ok(with_objectives(mission))
        })
        .collect()
}

/// Whether a task of an objective mission is in flight: from its
/// assignment until it lands or is cancelled. Accepted work of a mission
/// with a gate still waits for the gate and then lands; accepted without
/// one is closed.
fn task_in_flight(task: &Value, gated: bool) -> bool {
    match task["state"].as_str() {
        Some("landed" | "cancelled") | None => false,
        Some("accepted") => gated,
        Some(_) => true,
    }
}

/// One mission row with `backlog`, `backlog_error`, `features_file`,
/// `objectives` and `next_objective` added. A retired objective's row (the
/// row's `retired`, objective 210) has status `retired` and its `retired`
/// row, and `next_objective` never names it. The row's `solved_on_base`
/// (the mission's `objective.solved` records) and `outcomes` (its tasks'
/// outcomes, when read) are taken out: each objective row names its own
/// record, and `next_objective` is what [`crate::objectives::choose`] gives
/// one free slot from the integrator's own inputs (the landings, landed
/// tasks and `objective.solved` records as `OBJECTIVE_LANDINGS`; the
/// objectives with a task in flight; the attempts; the held objectives),
/// null when it would assign nothing. `features_file` is the
/// `objectives.features` path as configured (the feature map's
/// identity-only mapping, [`feature_map`]): null when the mission names
/// none.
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
    // A relative backlog is a directory of the source's main, read from
    // its mirror (`spawn project up`) or its snapshot: no host directory to
    // fall back to.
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
            let missing_on_disk = std::fs::symlink_metadata(path).is_err();
            if missing_on_disk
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

/// A mission row's backlog at `path`. A relative one is read from the
/// source's mirror under `root` (`SPAWN_WORKSPACE_ROOT` when none is given),
/// or from the integrator's `snapshot` of it
/// ([`crate::objectives::tasks_from_snapshot`]) where this host has no mirror
/// (a thin control plane: nothing under the workspace is touched, no lock
/// file made) or the mirror cannot be read.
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

/// The first source a mission row names (`sources`), if any.
fn mission_source(mission: &Value) -> Option<&str> {
    mission["sources"]
        .as_array()
        .and_then(|sources| sources.first())
        .and_then(Value::as_str)
}

/// The mirror a mission row's backlog is read from, when its backlog is a
/// directory of the source's main ([`BacklogAt::Mirror`]): the feature map
/// reads the mission's registry from the same mirror.
fn backlog_mirror(mission: &Value, backlog: &str) -> Option<String> {
    match BacklogAt::of(backlog, mission_source(mission), None) {
        Ok(BacklogAt::Mirror { mirror, .. }) => Some(mirror.display().to_string()),
        Ok(BacklogAt::Disk(_)) | Err(_) => None,
    }
}

pub(crate) fn with_objectives(mut mission: Value) -> Value {
    let configured_backlog = mission
        .pointer("/objectives/backlog")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mirror = configured_backlog
        .as_deref()
        .and_then(|backlog| backlog_mirror(&mission, backlog));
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
        Some(fields) => (fields.remove("solved_on_base"), fields.remove("outcomes")),
        None => (None, None),
    };
    let solved: Vec<Value> = solved
        .and_then(|solved| solved.as_array().cloned())
        .unwrap_or_default();
    let outcomes: Vec<Outcome> = outcomes
        .and_then(|outcomes| serde_json::from_value(outcomes).ok())
        .unwrap_or_default();
    let retired: Vec<Value> = mission
        .get("retired")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let record = |id: u32| {
        solved
            .iter()
            .find(|record| record["objective"].as_u64() == Some(u64::from(id)))
    };
    let rows: Vec<Value> = objectives
        .iter()
        .map(|objective| {
            retired_row(
                objective_json(objective, &tasks, record(objective.id)),
                retired_of(&retired, objective.id),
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

/// The mission's `retired` row of objective `id` (objective 210), if it was
/// retired by hand.
fn retired_of(retired: &[Value], id: u32) -> Option<&Value> {
    retired
        .iter()
        .find(|row| row["objective"].as_u64() == Some(u64::from(id)))
}

/// An objective row with its `retired` row (`{objective, by, reason,
/// caller, at_ms}`, null when it was not retired): a retired objective's
/// status is `retired`, whatever its kind (objective 210).
fn retired_row(mut row: Value, retired: Option<&Value>) -> Value {
    if let Some(fields) = row.as_object_mut() {
        if retired.is_some() {
            fields.insert("status".to_string(), json!("retired"));
        }
        fields.insert("retired".to_string(), json!(retired));
    }
    row
}

/// The records that close an objective besides a landing: the mission's
/// `objective.solved` records and its objectives retired by hand.
struct Closed<'a> {
    solved: &'a [Value],
    retired: &'a [Value],
}

/// What the integrator assigns next in `mission`: the objective
/// [`crate::objectives::choose`] gives one free slot, from the same inputs
/// as `crate::objectives::assign_next` (a retired objective is never it).
fn next_objective(
    mission: &Value,
    objectives: &[Task],
    tasks: &[Value],
    closed: &Closed<'_>,
    outcomes: &[Outcome],
) -> Option<u32> {
    // Newest first, as `OBJECTIVE_LANDINGS` gives them (`landed_value`
    // reads the first metric); a record solved on the base has none.
    let mut landed: Vec<&Value> = tasks
        .iter()
        .filter(|task| task["state"] == "landed")
        .collect();
    landed.sort_by_key(|task| {
        std::cmp::Reverse((task["updated_at_ms"].as_i64(), task["id"].as_i64()))
    });
    let landings: Vec<Landing> = landed
        .iter()
        .filter_map(|task| {
            Some(Landing {
                objective: u32::try_from(task["objective"].as_u64()?).ok()?,
                metric: task["metric"].as_str().map(str::to_string),
                retired: false,
            })
        })
        .chain(closed.solved.iter().filter_map(|record| {
            Some(Landing {
                objective: u32::try_from(record["objective"].as_u64()?).ok()?,
                metric: None,
                retired: false,
            })
        }))
        .chain(closed.retired.iter().filter_map(|row| {
            Some(Landing {
                objective: u32::try_from(row["objective"].as_u64()?).ok()?,
                metric: None,
                retired: true,
            })
        }))
        .collect();
    let gated = !mission["gate"].is_null();
    let in_flight: BTreeSet<u32> = tasks
        .iter()
        .filter(|task| task_in_flight(task, gated))
        .filter_map(|task| u32::try_from(task["objective"].as_u64()?).ok())
        .collect();
    let configured_ms = mission["configured_ms"].as_i64();
    let held: BTreeSet<u32> = overruns(outcomes)
        .iter()
        .filter(|(_, overrun)| holds(overrun, configured_ms))
        .map(|(objective, _)| *objective)
        .collect();
    choose(
        objectives,
        &landings,
        &in_flight,
        &attempts(outcomes),
        &held,
        1,
    )
    .first()
    .map(|task| task.id)
}

/// One backlog objective with its status and landings, from the mission's
/// tasks (newest first), and `solved`, the mission's `objective.solved`
/// record of it if one: a one-shot objective solved on the base is
/// solved, as a landing makes it, and its row names the record
/// (`solved_on_base`: `{event, task, base, at_ms}`, null for every other
/// objective).
fn objective_json(objective: &Task, tasks: &[Value], solved: Option<&Value>) -> Value {
    let mine: Vec<&Value> = tasks
        .iter()
        .filter(|task| task["objective"].as_u64() == Some(u64::from(objective.id)))
        .collect();
    let mut landed: Vec<&Value> = mine
        .iter()
        .copied()
        .filter(|task| task["state"] == "landed")
        .collect();
    // Newest first, as `landed_value` reads them.
    landed.sort_by_key(|task| {
        std::cmp::Reverse((task["updated_at_ms"].as_i64(), task["id"].as_i64()))
    });
    let landings: Vec<Landing> = landed
        .iter()
        .map(|task| Landing {
            objective: objective.id,
            metric: task["metric"].as_str().map(str::to_string),
            retired: false,
        })
        .collect();
    let current = landed_value(objective, &landings);
    let status = if objective.owner_judged {
        // The owner's, not the fleet's: it is never assigned, and
        // `next_objective` below (which reads status "open") never names it.
        "owner"
    } else if objective.kind.is_recurring() {
        if current.is_some_and(|value| objective.meets(value)) {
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
                    Some(name) => metrics.into_iter().find(|metric| metric.name == name),
                    None => metrics.pop(),
                }
            });
            json!({
                "task": task["id"],
                "at_ms": task["updated_at_ms"],
                "metric": line,
                "baseline": metric.as_ref().and_then(|metric| metric.baseline),
                "candidate": metric.as_ref().and_then(|metric| metric.candidate),
            })
        })
        .collect();
    json!({
        "id": objective.id,
        "title": objective.title,
        "prompt": objective.prompt,
        "recurring": objective.kind.is_recurring(),
        "metric": objective.kind.metric(),
        "unit": objective.unit,
        "direction": objective.kind.direction().map_or("lower", Direction::word),
        "target": objective.kind.target(),
        "feature": objective.feature,
        "adt_contract": objective.adt_contract,
        "owner_judged": objective.owner_judged,
        "status": status,
        "current": current,
        "tasks": mine.iter().map(|task| task["id"].clone()).collect::<Vec<_>>(),
        "landings": history,
        "solved_on_base": solved.map(|record| json!({
            "event": record["event"],
            "task": record["task"],
            "base": record["base"],
            "at_ms": record["at_ms"],
        })),
    })
}

/// The RSI line of `/api/overview`: the first open objective mission, its
/// open task and how many objectives are settled.
fn rsi_summary(mission: &Value) -> Value {
    let objectives = mission["objectives"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let count = |status: &str| {
        objectives
            .iter()
            .filter(|objective| objective["status"] == status)
            .count()
    };
    // In a mission with a gate, accepted work still waits for the gate and
    // then lands: the task is open until it landed (or was cancelled).
    let gated = !mission["gate"].is_null();
    let open_task = mission["tasks"].as_array().and_then(|tasks| {
        tasks
            .iter()
            .find(|task| task_in_flight(task, gated))
            .map(|task| {
                json!({
                    "id": task["id"],
                    "state": task["state"],
                    "objective": task["objective"],
                    "revisions": task["revisions"],
                    "session_id": task["session_id"],
                    "last_verdict": task["gates"]
                        .as_array()
                        .and_then(|gates| gates.last())
                        .map(|gate| gate["verdict"].clone()),
                })
            })
    });
    json!({
        "mission": mission["id"],
        "halted": mission["halted"],
        "baseline": mission["baseline"],
        "resident": mission["resident"],
        "next_objective": mission["next_objective"],
        "open_task": open_task,
        "objectives": {
            "open": count("open"),
            "solved": count("solved"),
            "met": count("met"),
            // The owner's own objectives, which the fleet never assigns
            // (backlog `owner_judged`).
            "owner_judged": count("owner"),
        },
    })
}

/// One objective task, with its full brief, report and every gate verdict
/// with its log.
fn rsi_task(task: &str) -> Result<Value, String> {
    let id: i64 = task
        .parse()
        .map_err(|_| format!("{BAD_REQUEST}bad task {task}"))?;
    let store = open_store()?;
    store
        .objective_task(id)
        .map_err(err)?
        .ok_or_else(|| format!("task {id} does not exist"))
}

/// `/api/objectives/<m>/<n>`: one objective's whole prompt, read
/// from the backlog of that open objective mission (`/api/objectives` sends the
/// prompt's first lines).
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

/// Objective `objective` of mission `mission` among the open objective
/// `missions`, with its whole prompt, from the mission's backlog (its
/// snapshot in `live`, the feature map rows, where no mirror is here).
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
        .find(|row| row["id"].as_i64() == Some(mission))
        .ok_or_else(|| format!("mission {mission} is not an open objective mission"))?;
    let backlog = row
        .pointer("/objectives/backlog")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("mission {mission} names no backlog"))?;
    let snapshot = &live[mission.to_string()]["backlog"];
    let found = load_mission_backlog(row, snapshot, backlog, None)?
        .into_iter()
        .find(|task| task.id == objective)
        .ok_or_else(|| format!("objective {objective} is not in mission {mission}'s backlog"))?;
    Ok(json!({
        "mission": mission,
        "id": found.id,
        "title": found.title,
        "prompt_bytes": found.prompt.len(),
        "prompt": found.prompt,
    }))
}

/// The live pane of an objective mission's resident.
fn rsi_pane_with_bridge(
    query: &str,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<Value, String> {
    let wanted = parameter(query, "mission")
        .map(|text| {
            text.parse::<i64>()
                .map_err(|_| format!("{BAD_REQUEST}bad mission {text}"))
        })
        .transpose()?;
    let store = open_store()?;
    let missions = store.objective_missions().map_err(err)?;
    let resident = missions
        .as_array()
        .into_iter()
        .flatten()
        .find(|mission| wanted.is_none_or(|id| mission["id"].as_i64() == Some(id)))
        .and_then(|mission| mission.get("resident"))
        .filter(|resident| resident.is_object())
        .cloned();
    let Some(resident) = resident else {
        return Ok(json!({ "live": false, "terminal": null, "session_id": null,
                          "captured_at_ms": now_ms(), "text": "" }));
    };
    let session = resident["session_id"].as_str().unwrap_or_default();
    let mut body =
        attach::pane_with_bridge(session, resident["agent_id"].as_str(), gateway_bridge)?;
    body["session_id"] = json!(session);
    Ok(body)
}

/// The fleet board: every session with its judgement, activity and label
/// (`label`, `task_title`, `mission_name`: [`labels`]), plus
/// fleet health, the decision ladder and each gated mission's gate-room
/// waits. Computed by SQL from storage, except what the host has now, read
/// at this request: the health's `disk` (free space, [`crate::disk::report`]),
/// `memory` (`/proc/meminfo`, [`crate::memory::report`]) and `storage`
/// (what uses the disk, [`storage::report`]: its sizes kept for ten minutes).
/// Its `backups` are the newest database copy and bundle (objective 82,
/// [`backups`]). Its `nodes` are `/api/nodes`' ([`merged_nodes`]): every
/// enrolled node, so a page that reads the board knows the cluster too.
fn fleet(freshness: Freshness) -> Result<Value, String> {
    // The kept inputs first, before this request takes a connection of its
    // own: a read that waits for another's load of one holds none
    // (input_cache.rs).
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
    let mut agents = store.fleet_board().map_err(err)?;
    labels::label_fleet(&mut agents, &context);
    agent_status::with_status(&mut agents);
    agent_status::filter_synthetic_ghosts(&mut agents);
    // Add queue entries and node/task labels to the selected executions.
    let remote_agents = store.home_remote_agents().map_err(err)?;
    if let Some(rows) = agents.as_array_mut() {
        home::merge_remote_agents(rows, &remote_agents);
    }
    Ok(json!({
        "generated_at_ms": until,
        "agents": agents,
        "health": health,
        "nodes": merged_nodes(&store)?,
    }))
}

/// How long `/api/fleet`'s and `/api/attention`'s timed polls may take
/// a kept input (serve/input_cache.rs): the newest backups, the host's disk
/// records, the agents' label facts.
const BACKUPS_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const HOST_DISK_TTL: std::time::Duration = std::time::Duration::from_secs(5);
const LABEL_FACTS_TTL: std::time::Duration = std::time::Duration::from_secs(3);

static BACKUPS: TtlCache<Value> = TtlCache::new(
    BACKUPS_TTL,
    input_cache::KEPT_BYTES_MAX,
    input_cache::json_bytes_capped,
);
static HOST_DISK: TtlCache<Value> = TtlCache::new(
    HOST_DISK_TTL,
    input_cache::KEPT_BYTES_MAX,
    input_cache::json_bytes_capped,
);
static LABEL_FACTS: TtlCache<Value> = TtlCache::new(
    LABEL_FACTS_TTL,
    input_cache::KEPT_BYTES_MAX,
    input_cache::json_bytes_capped,
);

/// The latest `host.disk` record of every path, as `freshness` accepts it;
/// a load reads through a connection of its own ([`open_store`]).
fn host_disk(freshness: Freshness) -> Result<Arc<Value>, String> {
    HOST_DISK.get(freshness, || open_store()?.host_disk().map_err(err))
}

/// The owner's `posts` posts in the queue over the strip's day (objective
/// 158), added as the Home card adds them: `interventions_24h` gains them,
/// `queue_posts_24h` says how many, and `human_per_agent_hour` is worked out
/// again from `interventions_24h` and `agent_ms_24h` (the card's one ratio).
/// Only called when the ranges file names the queue: without it the strip
/// is the store's, with no `queue_posts_24h`.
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

/// The health's `backups`: `{dump, bundle}`, each the newest `backup.dumped`
/// or `backup.bundled` record as `{at_ms, key, bytes}`, or null when there
/// is none.
fn backups(freshness: Freshness) -> Result<Arc<Value>, String> {
    BACKUPS.get(freshness, || open_store()?.newest_backups().map_err(err))
}

/// What the fleet board and the attention queue label their agents with
/// ([`labels`]): the missions, their tasks and the residents, their facts
/// as `freshness` accepts them.
fn label_context(freshness: Freshness) -> Result<labels::Context, String> {
    let facts = LABEL_FACTS.get(freshness, || open_store()?.label_facts().map_err(err))?;
    Ok(labels::Context::from_board(&facts, &labels::Titles::new()))
}

/// `/api/sessions/<id>/judgements` (`what` `judgements`) and
/// `/api/sessions/<id>/commands` (any other `what`), `?limit=` (50, at most
/// 500).
fn session_list(id: &str, what: &str, query: &str) -> Result<Value, String> {
    let session = session_id(id)?;
    let limit = parameter(query, "limit")
        .and_then(|text| text.parse::<u32>().ok())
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
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(0);
    let limit = parameter(query, "limit")
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(DEFAULT_LIMIT)
        .min(MAX_LIMIT);
    let store = open_store()?;
    let state = store.state(&session).map_err(|error| error.to_string())?;
    let links = store
        .session_links(session.as_str())
        .map_err(|error| error.to_string())?;
    let executions: Vec<Value> = store
        .executions(&session)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|row| {
            json!({
                "execution_id": row.execution_id.as_str(),
                "command_id": row.command_id.map(|id| id.0),
                "engine": row.engine,
                "started_at_ms": row.started_at.0,
                "ended_at_ms": row.ended_at.map(|time| time.0),
                "cause": row.cause,
                "exit_code": row.exit_code,
                "exit_reported": row.exit_reported,
                "duration_ms": row.duration_ms,
                "restart_of": links["restart_of"][row.execution_id.as_str()].clone(),
            })
        })
        .collect();
    let open_tools: Vec<Value> = store
        .open_tools(&session)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|tool| {
            json!({
                "execution_id": tool.execution_id.map(|id| id.as_str().to_string()),
                "tool_use_id": tool.tool_use_id,
                "tool_name": tool.tool_name,
                "session_seq": tool.session_seq.0,
            })
        })
        .collect();
    let freshness = store
        .freshness(&session)
        .map_err(|error| error.to_string())?
        .map(|fresh| {
            json!({
                "last_session_seq": fresh.last_session_seq.0,
                "last_event_id": fresh.last_event_id.0,
                "last_event_at_ms": fresh.last_event_at.0,
                "event_count": fresh.event_count,
            })
        });
    let timeline: Vec<Value> = store
        .timeline(&session, SessionSeq(after), limit)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|entry| {
            json!({
                "session_seq": entry.session_seq.0,
                "event_id": entry.event_id.0,
                "execution_id": entry.execution_id.map(|id| id.as_str().to_string()),
                "source": entry.source.as_str(),
                "event_name": entry.event_name,
                "detail": entry.detail,
                "recorded_at_ms": entry.recorded_at.0,
            })
        })
        .collect();
    Ok(json!({
        "session_id": session.as_str(),
        "state": state.map(|state| json!({
            "agent_id": state.agent_id.as_str(),
            "observation": state.observation,
            "session_seq": state.session_seq.0,
            "recorded_at_ms": state.recorded_at.0,
        })),
        "executions": executions,
        "reassigned_to": links["reassigned_to"].clone(),
        "reassigned_from": links["reassigned_from"].clone(),
        "open_tools": open_tools,
        "freshness": freshness,
        "timeline": timeline,
    }))
}

/// Where a read of the whole log starts: after a position, or at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogStart {
    After(u64),
    Since(i64),
}

/// The start and page size of `/api/events`: `after=<position>` or
/// `since_ms=<epoch ms>` (not both; `since=` is `since_ms=`'s alias, both
/// spellings at once a 400), and `limit`, capped. A number that does
/// not parse is the caller's mistake.
fn log_window(query: &str) -> Result<(LogStart, usize), String> {
    let number = |name: &str| -> Result<Option<i64>, String> {
        parameter(query, name)
            .map(|text| {
                text.parse::<i64>()
                    .ok()
                    .filter(|value| *value >= 0)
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
        .map_or(DEFAULT_LIMIT, |limit| {
            usize::try_from(limit).unwrap_or(MAX_LIMIT)
        })
        .min(MAX_LIMIT);
    Ok((start, limit))
}

/// Events of the whole log in log order, for the Show view: a page after a
/// position, and `next`, the position to read after next time (the last
/// one returned, or the start when nothing is newer). Read-only, through
/// the reader login like every other answer.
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
    let next = entries.last().map_or(after, |entry| entry.position);
    let events: Vec<Value> = entries
        .into_iter()
        .map(|entry| {
            json!({
                "id": entry.position.0,
                "agent_id": entry.agent_id,
                "session_id": entry.session_id,
                "execution_id": entry.execution_id,
                "source": entry.source,
                "event_name": entry.event_name,
                "detail": entry.detail,
                "recorded_at_ms": entry.recorded_at.0,
            })
        })
        .collect();
    Ok(json!({ "events": events, "next": next.0, "now_ms": now_ms() }))
}

/// `/api/scorecard?mission=&since=&until=`: exactly the JSON of `spawn
/// scorecard --json` with the same flags (crate::scorecard), read through
/// the reader login and from this server's own transcript archive
/// (`SPAWN_WORKSPACE_ROOT`). An empty parameter is one not given. Unlike the
/// strict `spawn scorecard` CLI, a control plane with no
/// `SPAWN_WORKSPACE_ROOT` (or one whose root has no `.transcripts`) answers
/// 200 with an empty archive — `tokens_short: "window"`, null cost — rather
/// than a 500: every Postgres-backed dimension still computes.
fn scorecard(query: &str) -> Result<Value, String> {
    let given = |name: &str| -> Result<Option<String>, String> {
        parameter(query, name)
            .map(|text| {
                percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad {name} {text}"))
            })
            .transpose()
            .map(|value| value.filter(|text| !text.is_empty()))
    };
    let asked = crate::scorecard::Query {
        mission: given("mission")?,
        since: given("since")?,
        until: given("until")?,
    };
    let store = open_store()?;
    let root = env_value("SPAWN_WORKSPACE_ROOT");
    crate::scorecard::measure_api(&store, root.as_deref().map(Path::new), &asked).map_err(
        |failure| match failure {
            crate::scorecard::Failure::Request(error) => format!("{BAD_REQUEST}{error}"),
            crate::scorecard::Failure::Record(error) => error,
        },
    )
}

/// `/api/scorecard/fleet?window=24h|7d|30d|90d&until=<RFC 3339>`: how the
/// fleet decides over `[until − window, until)` (24h when the window is
/// absent, now when `until` is), from the experience views
/// (crate::scorecard::fleet), read through the reader login. Any other
/// window, or an `until` that is not a time, is the caller's mistake: 400.
fn scorecard_fleet(query: &str) -> Result<Value, String> {
    let given = |name: &str| -> Result<Option<String>, String> {
        parameter(query, name)
            .map(|text| {
                percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad {name} {text}"))
            })
            .transpose()
            .map(|value| value.filter(|text| !text.is_empty()))
    };
    let (window, until) = (given("window")?, given("until")?);
    let failure = |failure: crate::scorecard::Failure| match failure {
        crate::scorecard::Failure::Request(error) => format!("{BAD_REQUEST}{error}"),
        crate::scorecard::Failure::Record(error) => error,
    };
    let mut store = None;
    let (name, span) =
        crate::scorecard::fleet::window_of(window.as_deref(), until.as_deref(), || {
            let opened = open_store().map_err(crate::scorecard::Failure::Record)?;
            let now = opened
                .database_now_ms()
                .map_err(|error| crate::scorecard::Failure::Record(error.to_string()))?;
            store = Some(opened);
            Ok(now)
        })
        .map_err(failure)?;
    let store = match store {
        Some(store) => store,
        None => open_store()?,
    };
    crate::scorecard::fleet::measure(&store, name, span).map_err(failure)
}

/// `/api/interventions?window=24h|7d&until=<RFC 3339>`: the north star
/// over `[until − window, until)` (24h when the window is absent, now when
/// `until` is) and the interventions behind it, one per intent of a person
/// (crate::scorecard::interventions), read through the reader login. Any
/// other window, or an `until` that is not a time, is the caller's
/// mistake: 400.
fn interventions(query: &str) -> Result<Value, String> {
    let given = |name: &str| -> Result<Option<String>, String> {
        parameter(query, name)
            .map(|text| {
                percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad {name} {text}"))
            })
            .transpose()
            .map(|value| value.filter(|text| !text.is_empty()))
    };
    let (window, until) = (given("window")?, given("until")?);
    let failure = |failure: crate::scorecard::Failure| match failure {
        crate::scorecard::Failure::Request(error) => format!("{BAD_REQUEST}{error}"),
        crate::scorecard::Failure::Record(error) => error,
    };
    let mut store = None;
    let (name, span) =
        crate::scorecard::interventions::window_of(window.as_deref(), until.as_deref(), || {
            let opened = open_store().map_err(crate::scorecard::Failure::Record)?;
            let now = opened
                .database_now_ms()
                .map_err(|error| crate::scorecard::Failure::Record(error.to_string()))?;
            store = Some(opened);
            Ok(now)
        })
        .map_err(failure)?;
    let store = match store {
        Some(store) => store,
        None => open_store()?,
    };
    crate::scorecard::interventions::measure(&store, name, span).map_err(failure)
}

/// `/api/alerts?since=` (or its alias `?window=`, not both): exactly the JSON array of `spawn alerts --once
/// --json` with the same flag (`crate::alerts::window`, notices folded:
/// objectives 151 and 166), from the same store method, read through the
/// reader login. An empty parameter is the configured window.
fn retain_active_alerts(value: &mut Value) {
    let Some(rows) = value.as_array_mut() else {
        return;
    };
    rows.retain(|alert| {
        let cleared = alert.get("state").and_then(Value::as_str) == Some("cleared");
        let superseded = alert.get("superseded_by").is_some_and(|v| !v.is_null());
        !cleared && !superseded
    });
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

/// `/api/alerts`' span: `?since=`, or its alias `?window=` (both at once,
/// or one that does not decode, is the caller's mistake).
fn alerts_since(query: &str) -> Result<Option<String>, String> {
    let spelled = |name: &str| {
        parameter(query, name)
            .map(|text| {
                percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad {name} {text}"))
            })
            .transpose()
    };
    match (spelled("since")?, spelled("window")?) {
        (Some(_), Some(_)) => Err(format!("{BAD_REQUEST}since or its alias window, not both")),
        (since, window) => Ok(since.or(window)),
    }
}

/// `/api/cost?window=24h|7d` (24h when absent; any other window is the
/// caller's mistake, 400): what the model calls timed in [now minus the
/// window, now) cost, per model, mission, task, agent and execution
/// (crate::cost), and what a landing cost in it, for the fleet and each
/// mission (`landed`, `usd_per_landing`), read through the reader login.
/// Each `tasks` row carries its `label`, the task's label as
/// `/api/missions` gives it ([`labels`]), or null for a task the record
/// does not hold; each `missions` row its `name`, the mission's
/// `mission_name` as `/api/missions` gives it, or null likewise.
fn cost(query: &str) -> Result<Value, String> {
    let asked = parameter(query, "window")
        .map(|text| percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad window {text}")))
        .transpose()?;
    let (name, length_ms) = crate::cost::window_of(asked.as_deref())
        .map_err(|error| format!("{BAD_REQUEST}{error}"))?;
    let recon_query = crate::cost::reconciliation_query(
        parameter(query, "allocation"),
        parameter(query, "mission"),
        parameter(query, "task"),
        parameter(query, "watermark_event_id"),
        parameter(query, "watermark_ms"),
    )
    .map_err(|error| format!("{BAD_REQUEST}{error}"))?;
    let store = open_store()?;
    let mut answer = crate::cost::window(&store, name, length_ms, &recon_query)?;
    label_cost_tasks(&store, &mut answer)?;
    Ok(answer)
}

/// A cost answer's `tasks` rows, each with its `label` as `/api/missions`
/// gives it, and its `missions` rows, each with its `name` (null for a
/// task or mission the record does not hold): read for those tasks and
/// missions alone ([`spawn_postgres::PostgresStore::label_facts_of`]).
fn label_cost_tasks(
    store: &spawn_postgres::PostgresStore,
    answer: &mut Value,
) -> Result<(), String> {
    let ids_of = |list: &str, field: &str| -> Vec<i64> {
        answer[list]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row[field].as_i64())
            .collect()
    };
    let tasks = ids_of("tasks", "task");
    let missions = ids_of("missions", "mission");
    let facts = store.label_facts_of(&tasks, &missions).map_err(err)?;
    labels::label_cost(
        answer,
        &labels::Context::from_board(&facts, &labels::Titles::new()),
    );
    Ok(())
}

/// Strictly decodes `%XX` escapes for URL path segments; rejects incomplete `%`,
/// non-hex escapes, `%00` NUL bytes, and invalid UTF-8 (`None`).
fn percent_decode_strict(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            if byte == 0 {
                return None;
            }
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A query parameter's value with its `%XX` escapes decoded (a `+` stays a
/// `+`: a time zone offset is one); `None` when it decodes to no UTF-8.
fn percent_decoded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(byte) = text
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).ok()
}

fn parameter<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then_some(value)
    })
}

fn flag_param(query: &str, name: &str) -> bool {
    parameter(query, name).is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

const STATIC_CACHE_MAX_ENTRIES: usize = 32;
const STATIC_CACHE_MAX_ENTRY_BYTES: usize = 1024 * 1024;
const STATIC_CACHE_MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;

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

    fn get_matching(
        &mut self,
        path: &Path,
        len: u64,
        modified: Option<std::time::SystemTime>,
        ino: u64,
    ) -> Option<CachedStaticAsset> {
        if let Some(entry) = self.entries.get(path) {
            if entry.len == len && entry.modified == modified && entry.ino == ino {
                return Some(entry.clone());
            }
        } else {
            return None;
        }
        if let Some(stale) = self.entries.remove(path) {
            self.total_bytes = self.total_bytes.saturating_sub(stale.byte_size());
            self.order.retain(|queued| queued != path);
        }
        None
    }

    fn insert(&mut self, path: PathBuf, asset: CachedStaticAsset) {
        if let Some(previous) = self.entries.remove(&path) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.byte_size());
            self.order.retain(|queued| queued != &path);
        }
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
    let len = meta.len();
    let modified = meta.modified().ok();
    let ino = metadata_ino(&meta);
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_matching(&file, len, modified, ino)
    {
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
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(file, asset.clone());
    Some(asset)
}

fn static_file(request: Request, web: &Path, path: &str) -> Result<(), String> {
    let relative = match path {
        "/" => "index.html".to_string(),
        other => other.trim_start_matches('/').to_string(),
    };
    // A request path never escapes the built directory.
    if relative.contains("..") {
        return request
            .respond(Response::empty(404))
            .map_err(|error| error.to_string());
    }
    let file = web.join(&relative);
    // `..` is refused above; a symlink inside the built directory could still
    // point outside it, so the resolved path must stay under the root.
    let canonical = match (std::fs::canonicalize(&file), std::fs::canonicalize(web)) {
        (Ok(file), Ok(root)) if file.starts_with(&root) => Some(file),
        _ => None,
    };
    let Some(file) = canonical else {
        return request
            .respond(Response::empty(404))
            .map_err(|error| error.to_string());
    };
    let compressible = is_compressible(&relative);
    let Some(asset) = load_static_asset(file, compressible, &STATIC_ASSET_CACHE) else {
        return request
            .respond(Response::empty(404))
            .map_err(|error| error.to_string());
    };
    // A file's tag is its bytes'; the build's assets/ are named by their
    // content and kept by the browser for good, the page asked again.
    let accept_encoding = header(&request, "Accept-Encoding").map(str::to_string);
    let tag = Header::from_bytes("ETag", asset.etag.as_str()).expect("a hex tag is a valid header");
    let cache = Header::from_bytes("Cache-Control", answers::file_cache_control(&relative))
        .expect("static header is valid");
    if answers::not_modified(header(&request, "If-None-Match"), &asset.etag) {
        let mut unchanged = Response::empty(304)
            .with_header(tag)
            .with_header(cache)
            .with_header(no_referrer());
        if compressible {
            unchanged.add_header(
                Header::from_bytes("Vary", "Accept-Encoding").expect("static header is valid"),
            );
        }
        return request
            .respond(unchanged)
            .map_err(|error| error.to_string());
    }
    let header = Header::from_bytes("Content-Type", content_type(&relative))
        .expect("static header is valid");
    let mut response = if compressible
        && gzip::accepts_gzip(accept_encoding.as_deref())
        && let Some(ref compressed) = asset.gzip
    {
        Response::from_data(compressed.as_ref())
            .with_header(header)
            .with_header(tag)
            .with_header(cache)
            .with_header(
                Header::from_bytes("Content-Encoding", "gzip").expect("static header is valid"),
            )
    } else {
        Response::from_data(asset.raw.as_ref())
            .with_header(header)
            .with_header(tag)
            .with_header(cache)
    };
    if compressible {
        response.add_header(
            Header::from_bytes("Vary", "Accept-Encoding").expect("static header is valid"),
        );
    }
    response.add_header(no_referrer());
    request.respond(response).map_err(|error| error.to_string())
}

fn is_compressible(relative: &str) -> bool {
    matches!(
        relative.rsplit('.').next(),
        Some("html" | "js" | "css" | "svg" | "json" | "webmanifest" | "wasm")
    )
}

/// The `Content-Type` of a built file: a web app manifest as
/// `application/manifest+json` and icons by their kind among them (the
/// dashboard's own PWA shell is embedded, serve/pwa.rs).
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
