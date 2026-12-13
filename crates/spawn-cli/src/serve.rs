//! HTTP API and static files for the observer UI: 35 GET route patterns
//! (`GET /api/stream` among them) and 17 POST routes. Eight are a person's
//! writes: session input, key, restart or reassign, mission resume, a
//! message to the supervisor ([`master_message`]), approval act
//! (`POST /api/approvals/<session_id>/act`) and attention triage
//! (`POST /api/attention/triage`). Two are the feature registry's: scan and
//! file association ([`feature_scan_post`], [`feature_associate_post`]). One
//! is read-only side chat (`POST /api/sessions/<id>/side-chat`). Five are the
//! subscription center's (issue #732): discovery, connection, verification,
//! reauthorization and revocation ([`subscriptions::respond`]). Every route is a row of [`ROUTES`], which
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
pub(crate) mod capabilities;
pub(crate) mod core_lines;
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

use spawn_core::id::{TerminalName, WorkspaceId};
use spawn_core::port::TerminalHost;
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

/// Pane lines the RSI page shows.
const PANE_LINES: usize = 120;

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
        subscriptions: subscriptions::Store::from_env(),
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
    /// The subscription center's records (issue #732): display state only.
    subscriptions: Arc<subscriptions::Store>,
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
    ("POST", "/api/subscriptions/connect"),
    ("POST", "/api/subscriptions/discover"),
    ("POST", "/api/subscriptions/<id>/verify"),
    ("POST", "/api/subscriptions/<id>/reauth"),
    ("POST", "/api/subscriptions/<id>/revoke"),
    ("POST", "/api/features/scan"),
    ("POST", "/api/features/associate"),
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
        "/api/subscriptions"
        | "/api/subscriptions/connect"
        | "/api/subscriptions/discover"
        | "/api/subscriptions/<id>/verify"
        | "/api/subscriptions/<id>/reauth"
        | "/api/subscriptions/<id>/revoke" => {
            return guarded
                .handle(|request| subscriptions::respond(request, pattern, id, &access, shared))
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
            Ok(json!({ "agents": terminals, "count": terminals.len() })),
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
        Ok(json!({ "agents": terminals, "count": terminals.len() })),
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
        let report = bridge.events(node, local, visibility, limit, after_key.as_deref())?;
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
                let res = write_body(&mut request, access, shared, "a queue dispatch").and_then(
                    |(raw_body, header_key)| {
                        let pools = agent_queue_pools(shared)?;
                        agent_queue::post_queue_bytes(
                            pools,
                            queue_target(&address, shared),
                            &raw_body,
                            header_key,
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
        "/api/missions" => Box::new(move || missions(query)),
        "/api/events" => Box::new(move || events(query)),
        "/api/scorecard" => Box::new(move || scorecard(query)),
        "/api/scorecard/fleet" => Box::new(move || scorecard_fleet(query)),
        "/api/interventions" => Box::new(move || interventions(query)),
        "/api/alerts" => Box::new(move || alerts(query)),
        "/api/cost" => Box::new(move || cost(query)),
        "/api/core-lines" => Box::new(core_lines::core_lines),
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
        "/api/sessions/<id>/pane" => Box::new(move || pane_with_bridge(id, None, gateway_bridge)),
        "/api/tasks/<n>" => Box::new(move || mission_task(id)),
        "/api/tasks/<n>/gate" => Box::new(move || rsi_task(id)),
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
    match access {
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
    }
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

fn now_ms() -> i64 {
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
    with_task_liveness(&mut board, now_ms());
    labels::label_board(&mut board);
    if flag_param(query, "summary") {
        answers::summary_board(&mut board);
    } else {
        answers::slim_board(&mut board);
    }
    Ok(board)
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
    Ok(crate::grading::api_catalog_with_samples(
        &catalog,
        &activity,
        &samples,
        &friction,
        now_ms(),
        crate::grading::reprobe_interval_ms(),
    ))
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
    let mut body = pane_with_bridge(session, resident["agent_id"].as_str(), gateway_bridge)?;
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
    // Drop synthetic `agent_term_*`/`session_term_*` remote-terminal
    // projections that never started: they are terminal projections, not
    // agents, and must not pollute the Fleet list. Real prefixed rows with
    // an execution survive (their status is not ended/never_started).
    agent_status::filter_synthetic_ghosts(&mut agents);
    // Merge active remote agent jobs (leased/queued) into the board: a
    // resident running on a node has a stale local ended/never-started row
    // that the job overlays, and a remote-only worker is appended (#748).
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

/// The tail of a session's terminal, read from Herdr: a live peek at compute,
/// not storage. Capturing a pane changes nothing, so the API stays read-only.
/// It leaves the host masked unless the session's newest start is
/// positively Claude Code's (decision C2, N4: a failed lookup masks;
/// `spawn_core::driver::excerpt_for`).
/// `owner` names the session's agent when the session has no state yet (a
/// resident before its first event).
fn pane_with_bridge(
    id: &str,
    owner: Option<&str>,
    gateway_bridge: Option<&attach::GatewayBridgeClient>,
) -> Result<Value, String> {
    let store = open_store()?;
    let session = session_id(id)?;
    let latest = store.executions(&session).map_err(err)?.into_iter().next();
    let Some(execution) = latest else {
        return Ok(
            json!({ "live": false, "terminal": null, "captured_at_ms": now_ms(), "text": "" }),
        );
    };
    let Some(agent) = store
        .state(&session)
        .map_err(err)?
        .map(|state| state.agent_id.to_string())
        .or_else(|| owner.map(str::to_string))
    else {
        return Err(format!("{id} has no owner"));
    };
    let live = execution.ended_at.is_none();
    let engine = store.latest_engine(&session).ok().flatten();
    let terminal = TerminalName::for_execution(&execution.execution_id);
    let root = env_or("SPAWN_WORKSPACE_ROOT", "/tmp");
    let workspace = WorkspaceId::new(format!("{agent}:{root}/{agent}")).map_err(err)?;
    let host = crate::config::terminal_host()?;
    let text = if live {
        let raw = host
            .capture_tail(&terminal, &workspace, PANE_LINES)
            .unwrap_or_default();
        spawn_core::driver::excerpt_for(engine.as_deref(), &raw)
    } else {
        String::new()
    };
    let mut lines: Vec<&str> = text.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    if live
        && lines.is_empty()
        && let Some(bridge) = gateway_bridge
    {
        give_back_reader();
        if let Ok(terminals) = bridge.list_terminals(
            false,
            spawn_host::herdr_global::DiscoveryScope::SpawnManagedOnly,
        ) && let Some(found) = terminals.into_iter().find(|t| {
            matches!(
                &t.origin,
                spawn_core::tui::TerminalOrigin::SpawnManaged { owner_session, .. }
                if owner_session == id
            )
        }) && let Some((node, local)) =
            attach::GatewayBridgeClient::split_remote_address(&found.address)
            && let Ok(snap) = bridge.snapshot(
                node,
                local,
                spawn_host::herdr_global::DiscoveryScope::SpawnManagedOnly,
            )
        {
            let excerpt = spawn_core::driver::excerpt_for(engine.as_deref(), &snap.plain_text());
            let mut remote_lines: Vec<&str> = excerpt.lines().collect();
            while remote_lines
                .last()
                .is_some_and(|line| line.trim().is_empty())
            {
                remote_lines.pop();
            }
            return Ok(json!({
                "live": !remote_lines.is_empty(),
                "terminal": found.address,
                "captured_at_ms": now_ms(),
                "text": remote_lines.join("\n"),
            }));
        }
    }
    Ok(json!({
        "live": live && !lines.is_empty(),
        "terminal": terminal.as_str(),
        "captured_at_ms": now_ms(),
        "text": lines.join("\n"),
    }))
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
    let mut rows = crate::alerts::window(&store, since.as_deref())?;
    if flag_param(query, "active") {
        retain_active_alerts(&mut rows);
    }
    Ok(rows)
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
    let store = open_store()?;
    let mut answer = crate::cost::window(&store, name, length_ms)?;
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
mod tests {
    #![allow(clippy::disallowed_methods)]
    use serde_json::json;

    use super::transport::BoundServer;
    use super::{
        Arc, BAD_REQUEST, Condvar, DEFAULT_LIMIT, FeatureAssociateRefusal, LogStart, MAX_IN_FLIGHT,
        MAX_INPUT_BODY, MAX_INPUT_TEXT, MAX_LIMIT, Mutex, PoisonError, ProcSocket, Shared, Slots,
        access_token, backups, content_type, coverage_projects, coverage_registry_checked,
        feature_associate_at, feature_paths, handle, is_json, is_loopback, keep_listening,
        listen_again_pause, load_mission_backlog, local_exemption, log_window,
        mission_feature_paths, mission_query, objective_json, objective_prompt,
        open_network_request, open_networks, owner_uid, peer_uid, proc_sockets, public_nodes,
        rsi_objective, rsi_summary, same_origin, serve_requests, server_hosts, stream,
        tokenless_request, typed_text, with_activity, with_last_gates, with_objectives,
        with_task_jobs, with_task_liveness,
    };
    use crate::objectives::{AdtContract, Task};
    use std::net::SocketAddr;
    use std::path::PathBuf;

    /// Private 0700 scratch directory under a short canonical root (`/tmp`
    /// when it exists, else `std::env::temp_dir()`) holding a mock-agent
    /// Unix domain socket, so `hc.sock` stays under `SUN_LEN` (108) even
    /// with a ~92-byte `TMPDIR`.
    ///
    /// The directory is created atomically and exclusively with
    /// `DirBuilder::create` (never `create_dir_all` over a predictable name
    /// in the shared `/tmp`: an existing entry, symlink included, makes us
    /// retry with a fresh sequence). The guard exists before any listener
    /// binds and removes the directory on drop, panic paths included.
    struct UdsScratch(PathBuf);

    impl std::ops::Deref for UdsScratch {
        type Target = std::path::Path;

        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for UdsScratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Allocate a short, exclusive 0700 socket scratch named
    /// `sp-sv-<pid>-<seq>`. `_tag` documents the caller but stays out of the
    /// path so the final `hc.sock` path is always well under 100 bytes.
    fn short_uds_sock_dir(_tag: &str) -> UdsScratch {
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = if std::path::Path::new("/tmp").is_dir() {
            std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
        } else {
            std::env::temp_dir()
        };
        for _ in 0..32 {
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = root.join(format!("sp-sv-{}-{seq}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {
                    // Construct RAII owner immediately before fallible checks so
                    // even a path-budget panic removes the created directory.
                    let scratch = UdsScratch(dir);
                    let socket = scratch.0.join("hc.sock");
                    assert!(
                        socket.as_os_str().len() < 100,
                        "mock agent socket path must stay under SUN_LEN: {}",
                        socket.display()
                    );
                    return scratch;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("create the UDS scratch {}: {error}", dir.display()),
            }
        }
        panic!(
            "could not allocate a unique UDS scratch under {}",
            root.display()
        )
    }

    fn address(text: &str) -> SocketAddr {
        text.parse().expect("a socket address")
    }

    /// `/proc/net/tcp` on a little-endian host: a listener on
    /// 127.0.0.1:8787, another user's client (uid 1001) at port 54321 and
    /// the server's end of that connection (uid 1000), and the owner's own
    /// client at port 54322.
    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:2253 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1313053 1 0000000000000000 100 0 0 10 0
   1: 0100007F:D431 0100007F:2253 01 00000000:00000000 00:00000000 00000000  1001        0 1313100 1 0000000000000000 20 4 30 10 -1
   2: 0100007F:2253 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000        0 1313101 1 0000000000000000 20 4 30 10 -1
   3: 0100007F:D432 0100007F:2253 01 00000000:00000000 00:00000000 00000000  1000        0 1313102 1 0000000000000000 20 4 30 10 -1
   4: garbage
";

    /// `/proc/net/tcp6`: a client at [::1]:54323 of uid 1001 and one at
    /// [::ffff:127.0.0.1]:54324 of uid 1000, both to port 8787.
    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:D433 00000000000000000000000001000000:2253 01 00000000:00000000 00:00000000 00000000  1001        0 77 1 0000000000000000 20 4 30 10 -1
   1: 0000000000000000FFFF00000100007F:D434 0000000000000000FFFF00000100007F:2253 01 00000000:00000000 00:00000000 00000000  1000        0 78 1 0000000000000000 20 4 30 10 -1
";

    #[test]
    fn an_objective_is_read_whole_from_its_missions_backlog() {
        let dir = std::env::temp_dir().join(format!("spawn-serve-backlog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        // Longer than the first lines `/api/rsi` sends.
        let prompt = format!(
            "Make the gate faster.\n{}",
            "Every line counts.\n".repeat(200)
        );
        let objective = json!({"id": 4, "title": "Faster gate", "prompt": prompt});
        std::fs::write(dir.join("004.json"), objective.to_string()).expect("write");
        let missions = json!([
            {"id": 3, "objectives": {"backlog": "/nowhere"}},
            {"id": 7, "objectives": {"backlog": dir.to_str()}},
        ]);

        let answer = objective_prompt(&missions, &json!({}), 7, 4).expect("the objective");
        assert_eq!(answer["prompt"], json!(prompt), "the whole prompt");
        assert_eq!(answer["prompt_bytes"], json!(prompt.len()));
        assert_eq!(answer["title"], "Faster gate");
        assert_eq!(answer["mission"], 7);
        assert!(
            objective_prompt(&missions, &json!({}), 7, 5).is_err(),
            "not in the backlog"
        );
        assert!(
            objective_prompt(&missions, &json!({}), 8, 4).is_err(),
            "no such open mission"
        );
        // A malformed path is refused before the store is opened.
        for rest in ["", "7", "7/", "x/4", "7/x", "7/4/1"] {
            let error = rsi_objective(rest).expect_err("malformed");
            assert!(error.starts_with(BAD_REQUEST), "{rest}: {error}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_endian = "little")]
    #[test]
    fn proc_net_tcp_rows_parse_into_addresses_and_uids() {
        let sockets = proc_sockets(TCP);
        assert_eq!(
            sockets.len(),
            4,
            "the header and a garbage line are skipped"
        );
        assert_eq!(
            sockets[1],
            ProcSocket {
                local: address("127.0.0.1:54321"),
                remote: address("127.0.0.1:8787"),
                uid: 1001,
            }
        );
        let six = proc_sockets(TCP6);
        assert_eq!(six[0].local, address("[::1]:54323"));
        // An IPv4-mapped address reads as the IPv4 one.
        assert_eq!(six[1].local, address("127.0.0.1:54324"));
        assert_eq!(six[1].uid, 1000);
    }

    #[cfg(target_endian = "little")]
    #[test]
    fn a_peers_uid_is_the_uid_of_its_own_end_of_the_connection() {
        let tables = [TCP.to_string(), TCP6.to_string()];
        assert_eq!(
            peer_uid(address("127.0.0.1:54321"), 8787, &tables),
            Some(1001)
        );
        assert_eq!(
            peer_uid(address("127.0.0.1:54322"), 8787, &tables),
            Some(1000)
        );
        assert_eq!(peer_uid(address("[::1]:54323"), 8787, &tables), Some(1001));
        assert_eq!(
            peer_uid(address("[::ffff:127.0.0.1]:54324"), 8787, &tables),
            Some(1000),
            "a dual-stack listener's IPv4 peer"
        );
        assert_eq!(
            peer_uid(address("127.0.0.1:54321"), 9999, &tables),
            None,
            "a connection to another port"
        );
        assert_eq!(peer_uid(address("127.0.0.1:1"), 8787, &tables), None);
        assert_eq!(
            peer_uid(address("127.0.0.1:54322"), 8787, &[]),
            None,
            "no /proc"
        );
    }

    #[test]
    fn open_networks_are_cidrs_and_a_malformed_one_stops_serve() {
        assert!(open_networks(None).expect("unset").is_empty());
        assert!(open_networks(Some(" , ")).expect("empty").is_empty());
        let open = open_networks(Some("192.168.31.0/24, 100.64.0.0/10,fd00::/8, 10.0.0.5"))
            .expect("four networks");
        let shown: Vec<String> = open.iter().map(ToString::to_string).collect();
        assert_eq!(
            shown,
            [
                "192.168.31.0/24",
                "100.64.0.0/10",
                "fd00::/8",
                "10.0.0.5/32"
            ]
        );
        for wrong in [
            "192.168.31.0/33",
            "intranet",
            "192.168.31.0/x",
            "fd00::/129",
        ] {
            assert!(open_networks(Some(wrong)).is_err(), "{wrong} is refused");
        }
        for everything in ["0.0.0.0/0", "::/0"] {
            assert!(
                open_networks(Some(everything)).is_err(),
                "{everything} would be no token at all"
            );
        }
        let ip = |text: &str| text.parse::<std::net::IpAddr>().expect("ip");
        let lan = open[0];
        assert!(lan.contains(ip("192.168.31.7")));
        assert!(!lan.contains(ip("192.168.32.7")));
        assert!(
            lan.contains(ip("::ffff:192.168.31.7")),
            "IPv4 mapped into IPv6"
        );
        assert!(!lan.contains(ip("fd00::1")));
        assert!(open[2].contains(ip("fd12:3456::1")));
        assert!(open[3].contains(ip("10.0.0.5")) && !open[3].contains(ip("10.0.0.6")));
    }

    /// The owner's intranet reads without the token (2026-11-06, "No token
    /// needed for the intranet"): a client inside an open network that names
    /// this server by its address inside it. Nothing else does.
    #[test]
    fn a_client_on_an_open_network_reads_without_the_token_and_nothing_else_does() {
        let open = open_networks(Some("192.168.31.0/24")).expect("network");
        let peer = Some(address("192.168.31.50:51234"));
        let host = Some("192.168.31.112:8787");
        let port = Some(8787);
        assert!(open_network_request(peer, host, None, port, &open));
        assert!(open_network_request(
            peer,
            host,
            Some("http://192.168.31.112:8787"),
            port,
            &open
        ));
        assert!(
            open_network_request(
                Some(address("[::ffff:192.168.31.50]:51234")),
                host,
                None,
                port,
                &open
            ),
            "an IPv4 client on an IPv6 socket"
        );
        let refused = [
            (
                Some(address("100.126.1.1:51234")),
                host,
                None,
                "a client outside the network",
            ),
            (
                peer,
                Some("evil.example:8787"),
                None,
                "a page that rebinds its own name",
            ),
            (
                peer,
                Some("192.168.31.112:9999"),
                None,
                "a Host naming another port",
            ),
            (
                peer,
                Some("192.168.31.112"),
                None,
                "a Host with no port (port 80)",
            ),
            (
                peer,
                Some("8.8.8.8:8787"),
                None,
                "a Host outside the network",
            ),
            (
                peer,
                host,
                Some("http://evil.example"),
                "a cross-origin page",
            ),
            (
                peer,
                host,
                Some("https://192.168.31.112:8787"),
                "another scheme",
            ),
            (None, host, None, "no peer address"),
            (peer, None, None, "no Host"),
        ];
        for (peer, host, origin, why) in refused {
            assert!(
                !open_network_request(peer, host, origin, port, &open),
                "{why}"
            );
        }
        assert!(
            !open_network_request(peer, host, None, port, &[]),
            "no open network set: the token, as before"
        );
    }

    /// The handler itself lets an open network's client through with a token
    /// set, and only then: here the "intranet" is loopback, the one network
    /// a test can be a client on. A read let through finds no database (no
    /// SPAWN_DATABASE_URL in the test), which is anything but 401.
    #[test]
    fn the_handler_opens_the_api_to_an_open_network_only() {
        let named = "Host: 127.0.0.1:PORT\r\n";
        assert_eq!(
            status_with(Some("secret"), "", "/api/overview", named),
            401,
            "no open network: the token"
        );
        assert_ne!(
            status_with(Some("secret"), "127.0.0.0/8", "/api/overview", named),
            401,
            "a client inside the open network naming this server by its address"
        );
        assert_eq!(
            status_with(
                Some("secret"),
                "127.0.0.0/8",
                "/api/overview",
                "Host: localhost:PORT\r\n"
            ),
            401,
            "a name, not an address: the token"
        );
        assert_eq!(
            status_with(Some("secret"), "10.0.0.0/8", "/api/overview", named),
            401,
            "a client outside the open network: the token"
        );
    }

    /// The body of an input every guard but the one tested lets through.
    const BODY: &str = r#"{"text":"stop objective_87","key":"k-1"}"#;

    /// `answer` refuses with `status`, before the database: these tests set
    /// no SPAWN_DATABASE_URL, so a request past every guard would answer 500
    /// "SPAWN_DATABASE_URL is not set" instead.
    fn refused(answer: &Answer, status: u16, why: &str) {
        assert_eq!(answer.status, status, "{why}: {answer:?}");
        assert!(
            !answer.body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("SPAWN_DATABASE_URL"),
            "{why}: refused before the database"
        );
    }

    /// The read guard refuses an input as it refuses a read: the clients
    /// that may read may write, and no other.
    #[test]
    fn the_read_guard_refuses_an_input_as_it_refuses_a_read() {
        let json = "Content-Type: application/json\r\n";
        for (token, open, headers, status, why) in [
            (
                Some("secret"),
                "",
                "Host: 127.0.0.1:PORT\r\n",
                401,
                "a token set and none carried",
            ),
            (
                Some("secret"),
                "",
                "Host: attacker.example:PORT\r\nOrigin: http://attacker.example:PORT\r\n",
                401,
                "a rebound name",
            ),
            (
                None,
                "",
                "Host: attacker.example:PORT\r\n",
                403,
                "no token set, a Host that does not name this server",
            ),
            (
                None,
                "",
                "Host: 127.0.0.1:PORT\r\nOrigin: http://attacker.example\r\n",
                403,
                "a page on another site",
            ),
            (
                Some("secret"),
                "127.0.0.0/8",
                "Host: 127.0.0.1:PORT\r\nOrigin: http://evil.example\r\n",
                401,
                "an open network's client from another site's page",
            ),
        ] {
            let headers = format!("{headers}{json}");
            refused(&post(token, open, None, INPUT, &headers, BODY), status, why);
        }
    }

    /// Past the read guard, an input without the token needs its page's own
    /// `Origin`, which a browser sends with every POST: a script with no
    /// Origin needs the token.
    #[test]
    fn an_input_without_the_token_needs_its_pages_origin() {
        let named = "Host: 127.0.0.1:PORT\r\nContent-Type: application/json\r\n";
        for (token, open, why) in [
            (None, "", "no token set"),
            (Some("secret"), "127.0.0.0/8", "an open network's client"),
        ] {
            let answer = post(token, open, None, INPUT, named, BODY);
            refused(&answer, 403, why);
            assert!(
                answer.body["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("Origin")),
                "{why}: {answer:?}"
            );
        }
    }

    #[test]
    fn the_input_path_takes_post_only() {
        for method in ["GET", "PUT", "DELETE", "PATCH"] {
            let answer = exchange(
                Some("secret"),
                "",
                None,
                &format!(
                    "{method} {INPUT} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     Authorization: Bearer secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
            );
            refused(&answer, 405, method);
            assert!(answer.head.contains("Allow: POST"), "{method}: {answer:?}");
        }
    }

    /// Only JSON (a form or a text post is one a page may send without
    /// asking first), and at most 16 KiB of it, declared or chunked.
    #[test]
    fn an_input_is_a_json_body_of_at_most_16_kib() {
        for content in [
            "",
            "Content-Type: text/plain\r\n",
            "Content-Type: application/x-www-form-urlencoded\r\n",
            "Content-Type: multipart/form-data; boundary=x\r\n",
        ] {
            let headers =
                format!("Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n{content}");
            refused(
                &post(Some("secret"), "", None, INPUT, &headers, BODY),
                415,
                content,
            );
        }
        let big = format!(r#"{{"text":"{}","key":"k-1"}}"#, "a".repeat(MAX_INPUT_BODY));
        refused(
            &post(Some("secret"), "", None, INPUT, SCRIPT, &big),
            413,
            "a body over 16 KiB",
        );
        let chunked = exchange(
            Some("secret"),
            "",
            None,
            &format!(
                "POST {INPUT} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
                 Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\
                 Connection: close\r\n\r\n{:x}\r\n{big}\r\n0\r\n\r\n",
                big.len()
            ),
        );
        refused(&chunked, 413, "a chunked body over 16 KiB");
    }

    /// The body names a text and its key, nothing else: no action type, no
    /// agent; the text is one a person types.
    #[test]
    fn an_inputs_body_is_a_text_and_a_key_and_nothing_else() {
        let long = format!(
            r#"{{"text":"{}","key":"k-1"}}"#,
            "a".repeat(MAX_INPUT_TEXT + 1)
        );
        for (body, why) in [
            ("not json", "not JSON"),
            (r#"{"text":"x","key":"k","type":"stop"}"#, "an action type"),
            (
                r#"{"text":"x","key":"k","agent":"agent_worker_a"}"#,
                "an agent",
            ),
            (r#"{"text":"x"}"#, "no key"),
            (r#"{"key":"k"}"#, "no text"),
            (r#"{"text":"  \n ","key":"k"}"#, "a blank text"),
            (long.as_str(), "a text over 8 KiB"),
            (r#"{"text":"a\u001b[201~b","key":"k"}"#, "an escape"),
            (r#"{"text":"x","key":""}"#, "an empty key"),
            (r#"{"probe":true,"text":"x"}"#, "a probe with a text"),
        ] {
            refused(
                &post(Some("secret"), "", None, INPUT, SCRIPT, body),
                400,
                why,
            );
        }
        let other_key = format!("{SCRIPT}Idempotency-Key: other\r\n");
        refused(
            &post(Some("secret"), "", None, INPUT, &other_key, BODY),
            400,
            "a key in the body and another in the header",
        );
        let malformed = "/api/session/not%20a%20session/input";
        refused(
            &post(Some("secret"), "", None, malformed, SCRIPT, BODY),
            400,
            "a malformed session id",
        );
    }

    const KEY: &str = "/api/session/session_supervisor/key";

    /// The key path has the input's guards (POST only, the page's Origin
    /// without the token, JSON), and its body is a name of the closed set
    /// and an idempotency key, nothing else: no text, no action type.
    /// Past every guard it reaches the database (here none: 500).
    #[test]
    fn a_keys_path_has_the_inputs_guards_and_a_name_of_the_set() {
        let get = exchange(
            Some("secret"),
            "",
            None,
            &format!(
                "GET {KEY} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                 Authorization: Bearer secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        );
        refused(&get, 405, "GET");
        let body = r#"{"name":"escape","key":"k-1"}"#;
        let named = "Host: 127.0.0.1:PORT\r\nContent-Type: application/json\r\n";
        let no_origin = post(None, "", None, KEY, named, body);
        refused(&no_origin, 403, "no token and no Origin");
        let text =
            "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\nContent-Type: text/plain\r\n";
        refused(
            &post(Some("secret"), "", None, KEY, text, body),
            415,
            "not JSON",
        );
        for (bad, why) in [
            ("not json", "not JSON"),
            (r#"{"name":"escape"}"#, "no idempotency key"),
            (r#"{"key":"k"}"#, "no name"),
            (r#"{"name":"f1","key":"k"}"#, "a key outside the set"),
            (r#"{"name":"Escape","key":"k"}"#, "names are exact"),
            (r#"{"name":"escape","key":"k","text":"x"}"#, "a text"),
            (
                r#"{"name":"escape","key":"k","type":"stop"}"#,
                "an action type",
            ),
            (r#"{"name":"escape","key":""}"#, "an empty key"),
        ] {
            refused(&post(Some("secret"), "", None, KEY, SCRIPT, bad), 400, why);
        }
        let f1 = post(
            Some("secret"),
            "",
            None,
            KEY,
            SCRIPT,
            r#"{"name":"f1","key":"k"}"#,
        );
        assert!(
            f1.body["error"]
                .as_str()
                .is_some_and(|error| error.contains(r#"key "f1" is not one of escape, up"#)),
            "the refusal names the key: {f1:?}"
        );
        let reached = post(Some("secret"), "", None, KEY, SCRIPT, body);
        assert_eq!(reached.status, 500, "{reached:?}");
        assert_eq!(reached.body["error"], "SPAWN_DATABASE_URL is not set");
    }

    /// The restart and reassign paths have the input's guards (POST only,
    /// the page's Origin without the token, JSON), an idempotency key (via
    /// `"key"` and/or `Idempotency-Key` header, matching when both), and an
    /// optional reason of at most 2000 bytes with no control character. Past
    /// every guard each reaches the database (here none: 500).
    #[test]
    fn the_restart_and_reassign_paths_have_the_inputs_guards_and_a_reason_alone() {
        for path in [
            "/api/session/session_worker_a_7/restart",
            "/api/session/session_worker_a_7/reassign",
        ] {
            let get = exchange(
                Some("secret"),
                "",
                None,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     Authorization: Bearer secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
            );
            refused(&get, 405, "GET");
            let body = r#"{"reason":"stalled on a hung tool","key":"move-1"}"#;
            let named = "Host: 127.0.0.1:PORT\r\nContent-Type: application/json\r\n";
            refused(
                &post(None, "", None, path, named, body),
                403,
                "no token and no Origin",
            );
            let text = "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
                        Content-Type: text/plain\r\n";
            refused(
                &post(Some("secret"), "", None, path, text, body),
                415,
                "not JSON",
            );
            let long = format!(r#"{{"reason":"{}","key":"k"}}"#, "x".repeat(2001));
            let long_key = format!(r#"{{"reason":"x","key":"{}"}}"#, "k".repeat(257));
            for (bad, why) in [
                ("not json", "not JSON"),
                (r#"{"reason":"stalled on a hung tool"}"#, "missing key"),
                (r#"{"reason":"x","key":""}"#, "empty key"),
                (r#"{"reason":"x","key":"k\u0007"}"#, "control char in key"),
                (long_key.as_str(), "key too long"),
                (r#"{"reason":"x","key":"k","task":7}"#, "a task"),
                (
                    r#"{"reason":"x","key":"k","type":"stop"}"#,
                    "an action type",
                ),
                (r#"{"reason":"a\u001bb","key":"k"}"#, "a control character"),
                (long.as_str(), "too long"),
            ] {
                refused(&post(Some("secret"), "", None, path, SCRIPT, bad), 400, why);
            }
            let with_other_header = format!("{SCRIPT}Idempotency-Key: other-key\r\n");
            refused(
                &post(Some("secret"), "", None, path, &with_other_header, body),
                400,
                "mismatched body key and Idempotency-Key header",
            );
            let reached = post(Some("secret"), "", None, path, SCRIPT, body);
            assert_eq!(reached.status, 500, "{reached:?}");
            assert_eq!(reached.body["error"], "SPAWN_DATABASE_URL is not set");

            let with_same_header = format!("{SCRIPT}Idempotency-Key: move-1\r\n");
            let reached_both = post(Some("secret"), "", None, path, &with_same_header, body);
            assert_eq!(reached_both.status, 500, "{reached_both:?}");

            let header_only = format!("{SCRIPT}Idempotency-Key: header-move-1\r\n");
            let reached_header = post(
                Some("secret"),
                "",
                None,
                path,
                &header_only,
                r#"{"reason":"stalled"}"#,
            );
            assert_eq!(reached_header.status, 500, "{reached_header:?}");
        }
    }

    const RESUME: &str = "/api/mission/6/resume";

    /// The resume path has the input's guards (POST only, the page's Origin
    /// without the token, JSON), a body of a halt and a key alone (or a
    /// probe), and a mission named by its number. Past every guard it
    /// reaches the database (here none: 500).
    #[test]
    fn a_resumes_path_has_the_inputs_guards_and_a_halt_and_a_key() {
        let get = exchange(
            Some("secret"),
            "",
            None,
            &format!(
                "GET {RESUME} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                 Authorization: Bearer secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        );
        refused(&get, 405, "GET");
        let body = r#"{"halt":61,"key":"k-1"}"#;
        let named = "Host: 127.0.0.1:PORT\r\nContent-Type: application/json\r\n";
        refused(
            &post(None, "", None, RESUME, named, body),
            403,
            "no token and no Origin",
        );
        let elsewhere = format!("{named}Origin: http://elsewhere.example\r\n");
        refused(
            &post(None, "", None, RESUME, &elsewhere, body),
            403,
            "another site's page",
        );
        let text = "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
                    Content-Type: text/plain\r\n";
        refused(
            &post(Some("secret"), "", None, RESUME, text, body),
            415,
            "not JSON",
        );
        for (bad, why) in [
            ("not json", "not JSON"),
            (r#"{"halt":61}"#, "no idempotency key"),
            (r#"{"key":"k"}"#, "no halt"),
            (r#"{"halt":"61","key":"k"}"#, "a halt that is no event id"),
            (r#"{"halt":61,"key":"k","by":"owner"}"#, "who resumes"),
            (r#"{"halt":61,"key":""}"#, "an empty key"),
            (r#"{"probe":true,"halt":61}"#, "a probe with a halt"),
        ] {
            refused(
                &post(Some("secret"), "", None, RESUME, SCRIPT, bad),
                400,
                why,
            );
        }
        for path in ["/api/mission/six/resume", "/api/mission/-1/resume"] {
            refused(
                &post(Some("secret"), "", None, path, SCRIPT, body),
                400,
                "a mission that is no number",
            );
        }
        let other_key = format!("{SCRIPT}Idempotency-Key: other\r\n");
        refused(
            &post(Some("secret"), "", None, RESUME, &other_key, body),
            400,
            "a key in the body and another in the header",
        );
        for reaching in [body, r#"{"probe":true}"#] {
            let reached = post(Some("secret"), "", None, RESUME, SCRIPT, reaching);
            assert_eq!(reached.status, 500, "{reached:?}");
            assert_eq!(reached.body["error"], "SPAWN_DATABASE_URL is not set");
        }
        let header_key = format!("{SCRIPT}Idempotency-Key: k-1\r\n");
        let reached = post(
            Some("secret"),
            "",
            None,
            RESUME,
            &header_key,
            r#"{"halt":61}"#,
        );
        assert_eq!(reached.status, 500, "the key in its header: {reached:?}");
    }

    /// A person's resume reaches the test database as the `spawn_human`
    /// login: the halt the mission is in, once per key, `by` human; any
    /// other is 409 with the reason and records nothing; no mission is 404.
    #[test]
    fn a_persons_resume_reaches_the_test_database_once_for_the_halt_it_names() {
        in_test_schema(|owner, store| {
            let to = |path: &str, body: &str| {
                post(
                    Some("secret"),
                    "",
                    Some(owner.to_string()),
                    path,
                    SCRIPT,
                    body,
                )
            };
            let mission = store
                .mission_add("Resumed from the page", &json!([]), "human")
                .expect("a mission");
            let path = format!("/api/mission/{mission}/resume");
            let probe = to(&path, r#"{"probe":true}"#);
            assert_eq!(probe.status, 200, "{probe:?}");
            let idle = to(&path, r#"{"halt":1,"key":"r-0"}"#);
            assert_eq!(idle.status, 409, "{idle:?}");
            assert!(
                idle.body["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("not halted")),
                "{idle:?}"
            );
            let halt = store
                .integrator_record(&json!({"type": "mission.halted", "id": mission,
                                           "reason": "the scenarios fell from 5 to 2",
                                           "gone": ["c.sh"]}))
                .expect("halted");
            let stale = to(&path, &format!(r#"{{"halt":{},"key":"r-1"}}"#, halt - 1));
            assert_eq!(stale.status, 409, "{stale:?}");
            let missing = to(
                "/api/mission/999999/resume",
                &format!(r#"{{"halt":{halt},"key":"r-1"}}"#),
            );
            assert_eq!(missing.status, 404, "{missing:?}");
            let body = format!(r#"{{"halt":{halt},"key":"r-2"}}"#);
            let first = to(&path, &body);
            assert_eq!(first.status, 202, "{first:?}");
            let event = first.body["event"].as_i64().expect("the record's event");
            let again = to(&path, &body);
            assert_eq!(again.status, 202, "{again:?}");
            assert_eq!(again.body["event"], event, "a retried POST resumes once");
            let board = store.mission_board(10).expect("the board");
            assert!(board["missions"][0]["halted"].is_null());
            assert!(board["missions"][0]["halt"].is_null());
            let mut client =
                postgres::Client::connect(owner, postgres::NoTls).expect("the owner connects");
            let records: Vec<serde_json::Value> = client
                .query(
                    "select kind -> 'detail' -> 'record' from spawn_events
                      where session_id = 'session_control'
                        and kind -> 'detail' -> 'record' ->> 'type' = 'mission.resumed'",
                    &[],
                )
                .expect("the records")
                .iter()
                .map(|row| row.get(0))
                .collect();
            assert_eq!(records.len(), 1, "{records:?}");
            assert_eq!(records[0]["by"], "human");
            assert_eq!(records[0]["halt"], halt);
            assert_eq!(records[0]["id"], mission);
        });
    }

    /// Who may write past the guards: the token's holder from anywhere, the
    /// page itself on an open network, and, with no token set, the owner's
    /// own client. Each reaches the database (here none: 500).
    #[test]
    fn the_clients_that_read_may_write_from_their_own_page() {
        let body = r#"{"text":"hello","key":"k-1"}"#;
        let reached = |answer: Answer, why: &str| {
            assert_eq!(answer.status, 500, "{why}: {answer:?}");
            assert_eq!(
                answer.body["error"], "SPAWN_DATABASE_URL is not set",
                "{why}: every guard passed"
            );
        };
        reached(
            post(Some("secret"), "", None, INPUT, SCRIPT, body),
            "the token, no Origin",
        );
        reached(
            post(
                Some("secret"),
                "",
                None,
                INPUT,
                &format!("{SCRIPT}Origin: http://elsewhere.example\r\n"),
                body,
            ),
            "the token from another page: it holds the token",
        );
        reached(
            post(Some("secret"), "127.0.0.0/8", None, INPUT, PAGE, body),
            "an open network's page, naming this server by its address",
        );
        reached(
            post(
                Some("secret"),
                "",
                None,
                &format!("{INPUT}?token=secret"),
                PAGE,
                body,
            ),
            "the token as a parameter",
        );
        reached(
            post(
                Some("secret"),
                "",
                None,
                INPUT,
                "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
                 Content-Type: Application/JSON; charset=utf-8\r\n",
                body,
            ),
            "JSON with a charset",
        );
        let local = post(None, "", None, INPUT, PAGE, body);
        if owner_known() {
            reached(local, "no token set: the owner's own client (this test)");
        } else {
            assert_eq!(local.status, 403, "no /proc: no client is the owner's");
        }
        let probe = post(None, "", None, INPUT, PAGE, r#"{"probe":true}"#);
        if owner_known() {
            reached(probe, "a probe passes the same guards");
        }
    }

    #[test]
    fn a_read_path_takes_get_and_head_only() {
        for method in ["POST", "PUT", "DELETE"] {
            let answer = exchange(
                None,
                "",
                None,
                &format!(
                    "{method} /api/overview HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                ),
            );
            assert_eq!(answer.status, 405, "{method}");
            assert!(answer.head.contains("Allow: GET"), "{answer:?}");
        }
        // A GET still reads (no database here: anything but 405).
        assert_eq!(
            status_with(
                None,
                "",
                "/api/session/not%20a%20session",
                "Host: 127.0.0.1:PORT\r\n"
            ),
            400
        );
    }

    #[test]
    fn a_persons_text_and_its_page_are_checked_as_typed() {
        assert_eq!(
            typed_text(Some("hi\tthere\r\nok".into())),
            Ok("hi\tthere\r\nok".into())
        );
        assert_eq!(
            typed_text(Some("字".repeat(MAX_INPUT_TEXT / 3))).map(|text| text.len()),
            Ok(MAX_INPUT_TEXT / 3 * 3)
        );
        for bad in [
            None,
            Some(String::new()),
            Some(" \n\t".to_string()),
            Some("a".repeat(MAX_INPUT_TEXT + 1)),
            Some("\u{1b}[A".to_string()),
            Some("\u{9b}A".to_string()),
            Some("a\u{0}b".to_string()),
        ] {
            assert!(typed_text(bad.clone()).is_err(), "{bad:?}");
        }
        assert!(is_json(Some("application/json")));
        assert!(is_json(Some(" application/JSON ; charset=utf-8")));
        assert!(!is_json(Some("text/plain")));
        assert!(!is_json(Some("application/json-seq")));
        assert!(!is_json(None));
        assert!(same_origin(
            Some("127.0.0.1:8787"),
            Some("http://127.0.0.1:8787")
        ));
        assert!(same_origin(
            Some("LOCALHOST:8787"),
            Some("http://localhost:8787")
        ));
        assert!(!same_origin(Some("127.0.0.1:8787"), None), "no Origin");
        assert!(!same_origin(None, Some("http://127.0.0.1:8787")));
        assert!(!same_origin(
            Some("127.0.0.1:8787"),
            Some("https://127.0.0.1:8787")
        ));
        assert!(!same_origin(
            Some("127.0.0.1:8787"),
            Some("http://127.0.0.1:9999")
        ));
        assert!(!same_origin(Some("127.0.0.1:8787"), Some("null")));
    }

    /// Run `case` on a schema of its own in the test database
    /// (`SPAWN_TEST_DATABASE_URL`, never the live one), migrated, its session
    /// `session_supervisor` used by `agent_supervisor`, with its owner's URL
    /// (the schema on its search path, as an install's URL names it) and
    /// store. The schema is dropped afterwards.
    fn in_test_schema(case: impl FnOnce(&str, &spawn_postgres::PostgresStore)) {
        use spawn_core::event::{EventKind, NewEvent, Source};
        use spawn_core::id::AgentId;
        use spawn_core::port::EventLog;
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("serve_input");
        let store = spawn_postgres::PostgresStore::connect_in_schema_with_options(
            &url,
            &schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("a schema of its own, migrated");
        let separator = if url.contains('?') { '&' } else { '?' };
        let owner = format!("{url}{separator}options=-csearch_path%3D{schema}");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store
                .append(NewEvent {
                    agent_id: AgentId::new("agent_supervisor").expect("valid agent"),
                    session_id: spawn_core::id::SessionId::new("session_supervisor")
                        .expect("valid session"),
                    execution_id: None,
                    source: Source::Claude,
                    source_event_id: Some("message-1".to_string()),
                    kind: EventKind::MessageReceived,
                })
                .expect("the session's first event");
            case(&owner, &store);
        }));
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    /// Run `case` against a database of the test's own on the test server
    /// (`SPAWN_TEST_DATABASE_URL`): a [`spawn_postgres::testing::TestDatabase`]
    /// guard creates a fresh database, migrates it (provisioning the four
    /// per-database restricted logins) and drops it with those logins when
    /// the test ends, including after a panic. The seeded
    /// `MessageReceived` for `agent_supervisor`/`session_supervisor` is the
    /// same one [`in_test_schema`] plants.
    ///
    /// The 1c1g stress sampler counts
    /// `pg_stat_activity where datname = current_database()`; on the shared
    /// test database that count includes every other parallel test's
    /// connections (a full package run read 83 against the 22 bound), while
    /// in this exclusive database it counts only the system under test's
    /// whole footprint — all of its pools connect here — so the bound's
    /// meaning is unchanged and it stays `<= 22`.
    fn in_own_database(case: impl FnOnce(&str, &spawn_postgres::PostgresStore)) {
        use spawn_core::event::{EventKind, NewEvent, Source};
        use spawn_core::id::AgentId;
        use spawn_core::port::EventLog;
        let database = spawn_postgres::testing::TestDatabase::new("serve1k");
        let owner = database.url().to_string();
        let store = database.store();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store
                .append(NewEvent {
                    agent_id: AgentId::new("agent_supervisor").expect("valid agent"),
                    session_id: spawn_core::id::SessionId::new("session_supervisor")
                        .expect("valid session"),
                    execution_id: None,
                    source: Source::Claude,
                    source_event_id: Some("message-1".to_string()),
                    kind: EventKind::MessageReceived,
                })
                .expect("the session's first event");
            case(&owner, &store);
        }));
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    /// Objective 82, through the real store: the health's `backups` is
    /// null for each kind before any upload, then the newest record of each
    /// kind as `{at_ms, key, bytes}`, whatever other records lie between.
    #[test]
    fn the_health_carries_the_newest_dump_and_bundle() {
        in_test_schema(|owner, store| {
            let backups = || {
                serde_json::Value::clone(
                    &super::with_reader_url(owner, || backups(super::Freshness::Now))
                        .expect("backups"),
                )
            };
            assert_eq!(
                backups(),
                json!({"dump": null, "bundle": null}),
                "no upload yet"
            );
            let mut client =
                postgres::Client::connect(owner, postgres::NoTls).expect("the owner connects");
            let mut upload = |kind: &str, key: &str, bytes: i64, at_ms: i64| {
                let id = store
                    .backup_record(&json!({"type": kind, "keys": [key, "other"], "bytes": bytes}))
                    .expect("a backup record");
                client
                    .execute(
                        "update spawn_events set recorded_at_ms = $1 where id = $2",
                        &[&at_ms, &id],
                    )
                    .expect("placed");
            };
            upload("backup.dumped", "postgres/hourly/a.dump.gpg", 900, 1_000);
            assert_eq!(
                backups(),
                json!({"dump": {"at_ms": 1_000, "key": "postgres/hourly/a.dump.gpg", "bytes": 900},
                       "bundle": null}),
                "a dump and no bundle"
            );
            upload("backup.bundled", "bundles/full/b.tar.zst.gpg", 50, 2_000);
            upload("backup.dumped", "postgres/hourly/c.dump.gpg", 940, 3_000);
            store
                .backup_record(&json!({"type": "backup.verified", "ok": true}))
                .expect("a drill record");
            assert_eq!(
                backups(),
                json!({"dump": {"at_ms": 3_000, "key": "postgres/hourly/c.dump.gpg", "bytes": 940},
                       "bundle": {"at_ms": 2_000, "key": "bundles/full/b.tar.zst.gpg", "bytes": 50}}),
                "the newest of each kind"
            );
        });
    }

    /// PR #313 round 3, over TCP: a page's timed poll (`max-age=1`) takes
    /// the kept newest backups; a read that says `no-cache` (the live
    /// stream's, after a `backup.*` record) reads the store and keeps what it
    /// read; and `Cache-Control` sent on two lines is read whole, so
    /// `max-age=1` then `no-cache` is a fresh read. Each read has a query of
    /// its own (`tcp-<n>`: whole answers are shared by path and query in the
    /// process, answers.rs), so only a kept input could make it stale. The
    /// kept inputs' times to live are pinned.
    #[test]
    fn a_timed_poll_takes_the_kept_backups_and_a_no_cache_read_the_stores_over_tcp() {
        use std::time::Duration;
        assert_eq!(
            (
                super::BACKUPS_TTL,
                super::HOST_DISK_TTL,
                super::LABEL_FACTS_TTL
            ),
            (
                Duration::from_secs(30),
                Duration::from_secs(5),
                Duration::from_secs(3)
            )
        );
        in_test_schema(|owner, store| {
            let read = |probe: u32, cache_control: &str| {
                let answer = exchange(
                    None,
                    "",
                    Some(owner.to_string()),
                    &format!(
                        "GET /api/fleet?probe=tcp-{probe} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                         {cache_control}Connection: close\r\n\r\n"
                    ),
                );
                assert_eq!(answer.status, 200, "{answer:?}");
                answer.body["health"]["backups"]["dump"]["key"].clone()
            };
            let timed = "Cache-Control: max-age=1\r\n";
            assert_eq!(read(1, timed), json!(null), "no copy yet, and that is kept");
            store
                .backup_record(&json!({"type": "backup.dumped",
                                       "keys": ["postgres/hourly/route.dump.gpg"], "bytes": 7}))
                .expect("a database copy");
            assert_eq!(
                read(2, timed),
                json!(null),
                "a timed poll takes the kept input"
            );
            assert_eq!(
                read(3, "Cache-Control: max-age=1\r\nCache-Control: no-cache\r\n"),
                json!("postgres/hourly/route.dump.gpg"),
                "no-cache on a second line makes the read fresh"
            );
            assert_eq!(
                read(4, timed),
                json!("postgres/hourly/route.dump.gpg"),
                "and the timed polls after it take what it read"
            );
            store
                .backup_record(&json!({"type": "backup.dumped",
                                       "keys": ["postgres/hourly/later.dump.gpg"], "bytes": 8}))
                .expect("a later copy");
            assert_eq!(
                read(5, "Cache-Control: no-cache\r\n"),
                json!("postgres/hourly/later.dump.gpg"),
                "the live stream's read is never the kept one"
            );
        });
    }

    /// PR #313 ADR-003 Fix 1, over TCP: a burst of concurrent identical
    /// same-query timed reads (`Cache-Control: max-age=1`) coalesces onto
    /// ONE whole-response computation in the process-global `ANSWERS`
    /// slot. Every connection gets the same 200 body and the slot takes
    /// exactly one lead; the other requests wait on the leader's flight or
    /// take the young kept answer (and hold no reader lease while they
    /// wait — the lease is acquired inside the leader's lock-free compute).
    /// The generation-ordering half of the contract is pinned at the engine
    /// level in answers.rs (`a_late_older_generation_never_republishes_a_newer_answer`);
    /// this is the transport wiring teeth.
    /// #748 end-to-end over TCP: an active remote agent job (queued here;
    /// the leased overlay is pinned in `serve::home::tests`) merges into both
    /// `/api/fleet` and `/api/home` with its real agent id and remote block.
    #[test]
    fn active_remote_jobs_merge_into_fleet_and_home() {
        in_test_schema(|owner, store| {
            let mut client = postgres::Client::connect(owner, postgres::NoTls).expect("owner");
            client
                .execute(
                    "insert into mission_missions (id, text, origin, sources, state,
                                                   created_at_ms, updated_at_ms)
                     values (1, 'Green: reflink batch', 'test', '[]'::jsonb, 'active', 1, 2)",
                    &[],
                )
                .expect("mission");
            client
                .execute(
                    "insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief,
                                                state, created_by, created_at_ms, updated_at_ms)
                     values (95, 1, 'ephemeral', 'agent_worker_http_95', 'agent_worker_http_95',
                             'Goal: green reflink worker', 'assigned', 'human', 1, 2)",
                    &[],
                )
                .expect("task");
            let base = "c".repeat(40);
            let spec = spawn_postgres::RemoteJobSpec {
                job_id: "agent-748-http-worker".to_string(),
                kind: spawn_postgres::RemoteJobKind::Agent,
                cell_id: None,
                priority: None,
                judging_id: None,
                mission_id: Some(1),
                task_id: Some(95),
                spec: json!({"timeout_s": 60,
                             "inputs": {"engine": "claude", "model": "claude-opus-5-5",
                                        "terminal": "agent-748-http-worker",
                                        "workspace": {"repo": "spawn", "base": base},
                                        "prompt_mode": "oneshot"}}),
                requires: std::collections::BTreeMap::new(),
                cost: std::collections::BTreeMap::from([
                    ("agent_claude".to_string(), 1),
                    ("tmpfs_mb".to_string(), 32_768),
                ]),
                base_commit: Some(base),
                max_attempts: None,
                queue_wait_ms: None,
                attended_on: None,
                required_labels: Vec::new(),
            };
            store
                .remote_job_enqueue(&spec)
                .expect("enqueue the remote worker");
            let probe = format!("748http{}", std::process::id());
            let get = |path: &str, tag: &str| {
                exchange(
                    None,
                    "",
                    Some(owner.to_string()),
                    &format!(
                        "GET {path}?probe={probe}-{tag} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                         Connection: close\r\n\r\n"
                    ),
                )
            };
            let fleet = get("/api/fleet", "fleet");
            assert_eq!(fleet.status, 200, "{fleet:?}");
            let workers = fleet.body["agents"]
                .as_array()
                .expect("fleet agents")
                .iter()
                .filter(|agent| agent["agent_id"] == json!("agent_worker_http_95"))
                .collect::<Vec<_>>();
            assert_eq!(workers.len(), 1, "one merged remote worker: {fleet:?}");
            let worker = workers[0];
            assert_eq!(worker["status"]["kind"], json!("queued"));
            assert_eq!(worker["live"], json!(true), "an active work thread is live");
            assert_eq!(worker["remote"]["state"], json!("queued"));
            assert_eq!(worker["remote"]["task_id"], json!(95));
            assert_eq!(worker["remote"]["engine"], json!("claude"));
            assert_eq!(worker["remote"]["job_id"], json!("agent-748-http-worker"));
            assert_eq!(worker["task_title"], json!("Green reflink worker"));

            let home = get("/api/home", "home");
            assert_eq!(home.status, 200, "{home:?}");
            assert_eq!(home.body["agents"]["queued"], json!(1), "{home:?}");
            let item = home.body["agents"]["items"]
                .as_array()
                .expect("home items")
                .iter()
                .find(|item| item["agent_id"] == json!("agent_worker_http_95"))
                .expect("the remote worker on Home");
            assert_eq!(item["bucket"], json!("queued"));
            assert_eq!(item["task"]["title"], json!("Green reflink worker"));
            assert_eq!(item["remote"]["job_id"], json!("agent-748-http-worker"));
            assert!(item["agent_id"].as_str().is_some_and(|id| !id.is_empty()));
        });
    }

    #[test]
    fn concurrent_same_query_tcp_reads_coalesce_to_one_answer() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicU64, Ordering};
        const N: usize = 8;
        static PROBE: AtomicU64 = AtomicU64::new(0);
        in_test_schema(|owner, _store| {
            let probe = format!(
                "coalesce-tcp-{}-{}",
                std::process::id(),
                PROBE.fetch_add(1, Ordering::SeqCst)
            );
            let query = format!("probe={probe}");
            let key = super::answers::key("/api/fleet", &query);
            let raw = format!(
                "GET /api/fleet?{query} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                 Cache-Control: max-age=1\r\nConnection: close\r\n\r\n"
            );
            let barrier = std::sync::Arc::new(Barrier::new(N));
            let mut handles = Vec::new();
            for _ in 0..N {
                let owner = owner.to_string();
                let raw = raw.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    exchange(None, "", Some(owner), &raw)
                }));
            }
            let answers: Vec<Answer> = handles
                .into_iter()
                .map(|handle| handle.join().expect("a TCP reader thread"))
                .collect();
            for answer in &answers {
                assert_eq!(answer.status, 200, "{answer:?}");
                assert!(
                    answer.body.get("health").is_some(),
                    "a fleet answer carries its health: {answer:?}"
                );
            }
            let first = &answers[0].body;
            for answer in &answers[1..] {
                assert_eq!(
                    &answer.body, first,
                    "coalesced same-query TCP reads receive one answer"
                );
            }
            assert_eq!(
                super::answers::ANSWERS.lead_count(&key),
                1,
                "eight same-query TCP reads lead exactly one whole-response computation"
            );
        });
    }

    /// Kept inputs are kept per database: the reads of one reader's
    /// database never take another's, and outside a request there is none.
    #[test]
    fn each_readers_database_keeps_its_own_inputs() {
        let target = |url: &str| super::with_reader_url(url, super::reader_target);
        let one = target("postgres://spawn_reader@db:5432/one");
        assert_ne!(one, target("postgres://spawn_reader@db:5432/two"));
        assert_eq!(one, target("postgres://spawn_reader@db:5432/one"));
        assert_eq!(super::reader_target(), 0, "no reader outside a request");
    }

    /// The per-part timing, through the real store: a reading says how
    /// long each of its parts took, and the parts do not overlap (rev-e F1:
    /// every read inside it is in one part). The archive and the cost are the kept
    /// performance values' (another test may have computed them within the
    /// minute), so they are both timed or both not, never one alone.
    #[test]
    fn a_reading_times_each_of_its_parts() {
        in_test_schema(|_owner, store| {
            let dir = std::env::temp_dir().join(format!(
                "spawn-core-lines-parts-{}-{}",
                std::process::id(),
                super::now_ms()
            ));
            std::fs::create_dir_all(&dir).expect("a directory");
            let mut parts = super::core_lines::Parts::default();
            let begun = std::time::Instant::now();
            super::core_lines::core_lines_timed(
                store,
                Some(&dir.join("core-lines.json")),
                Some(&dir.join("nightly")),
                &mut parts,
            )
            .expect("the answer");
            let whole = begun.elapsed();
            assert!(
                [
                    parts.open,
                    parts.trends,
                    parts.facts,
                    parts.storage,
                    parts.health
                ]
                .iter()
                .all(Option::is_some),
                "{parts:?}"
            );
            assert_eq!(parts.archive.is_some(), parts.cost.is_some(), "{parts:?}");
            // Disjoint parts: their sum is never more than the whole.
            assert!(parts.sum() <= whole, "{parts:?} over {whole:?}");
            std::fs::remove_dir_all(&dir).expect("clean up");
        });
    }

    /// The warm-up at serve's start, through the real store: it runs a
    /// reading (its parts say whether it measured or took the kept
    /// figures), and the reading after it, the first person's, takes the
    /// kept performance figures and reads no archive file at all.
    #[test]
    fn a_reading_after_the_warm_up_is_kept_and_reads_no_archive() {
        in_test_schema(|_owner, store| {
            let dir = std::env::temp_dir().join(format!(
                "spawn-core-lines-warm-{}-{}",
                std::process::id(),
                super::now_ms()
            ));
            std::fs::create_dir_all(&dir).expect("a directory");
            let file = dir.join("core-lines.json");
            let nightly = dir.join("nightly");
            let warmed =
                super::core_lines::warm_at(store, Some(&file), Some(&nightly)).expect("warmed");
            assert!(
                warmed.performance.is_some() && warmed.storage.is_some(),
                "the warm-up ran a reading: {warmed:?}"
            );
            let mut parts = super::core_lines::Parts::default();
            super::core_lines::core_lines_timed(store, Some(&file), Some(&nightly), &mut parts)
                .expect("the answer");
            assert_eq!(parts.performance, Some("kept"), "{parts:?}");
            assert_eq!(parts.archive, None, "no archive read: {parts:?}");
            assert_eq!(parts.cost, None, "{parts:?}");
            std::fs::remove_dir_all(&dir).expect("clean up");
        });
    }

    /// Objective 084, through the real store: `/api/core-lines`' answer
    /// with no ranges file, a broken one and one with ranges, read at each
    /// request.
    #[test]
    fn the_core_lines_answer_reads_its_ranges_file_at_each_request() {
        use serde_json::Value;
        in_test_schema(|_owner, store| {
            let dir = std::env::temp_dir().join(format!(
                "spawn-core-lines-serve-{}-{}",
                std::process::id(),
                super::now_ms()
            ));
            std::fs::create_dir_all(&dir).expect("a directory");
            let file = dir.join("core-lines.json");
            let nightly = dir.join("nightly");
            let read = || {
                super::core_lines::core_lines_at(store, Some(&file), Some(&nightly))
                    .expect("the answer")
            };
            let figure = |view: &Value, key: &str| {
                view["lines"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|line| {
                        std::iter::once(line["north_star"].clone())
                            .chain(line["guardrails"].as_array().cloned().unwrap_or_default())
                    })
                    // The owner's set (objective 176): the alert figures and
                    // the diagnostics are figures too.
                    .chain(view["alert_figures"].as_array().cloned().unwrap_or_default())
                    .chain(view["diagnostics"].as_array().cloned().unwrap_or_default())
                    .find(|figure| figure["key"] == key)
                    .unwrap_or_else(|| panic!("no {key}: {view}"))
            };
            // No file: no ranges, no error.
            let none = read();
            assert_eq!(none["ranges_file"], json!(file.display().to_string()));
            assert_eq!(none["ranges_error"], Value::Null);
            assert_eq!(none["ignored_ranges"], json!([]));
            assert_eq!(figure(&none, "storage.free_bytes")["range"], Value::Null);
            assert_eq!(
                figure(&none, "performance.report_to_live")["state"],
                json!("not_collected")
            );
            // Objective 087: no backup record and no nightly directory, no
            // recoverability figure.
            for key in [
                "recoverability.cloud_dump_age",
                "recoverability.cloud_bundle_age",
                "recoverability.nightly_age",
                "recoverability.nightly_red",
            ] {
                assert_eq!(figure(&none, key)["value"], Value::Null, "{key}");
            }
            // A file: its ranges, and the entries it cannot use listed.
            std::fs::write(
                &file,
                r#"{"ranges": {"storage.leaked_test_schemas": {"min": 0, "max": 1000000000000},
                    "storage.free_bites": {"min": 1},
                    "recoverability.restores_passed": {"min": 6},
                    "storage.free_bytes": {"max": "many"},
                    "storage.database_ratio": {"max": 10}}}"#,
            )
            .expect("the file");
            let ranged = read();
            assert_eq!(ranged["ranges_error"], Value::Null);
            assert_eq!(
                ranged["ignored_ranges"],
                json!([{"key": "storage.database_ratio",
                        "reason": super::core_lines::RETIRED_REASON},
                       {"key": "storage.free_bites", "reason": "unknown figure"},
                       // Free disk takes no range at all (objective 182).
                       {"key": "storage.free_bytes",
                        "reason": "an alert of its own (disk_low, objective 204)"}])
            );
            let ratio = figure(&ranged, "storage.leaked_test_schemas");
            assert_eq!(
                ratio["range"],
                json!({"min": 0, "max": 1_000_000_000_000_i64})
            );
            // The test servers' schemas are counted; with none read, none.
            let expected = if ratio["value"].is_null() {
                "not_collected"
            } else {
                "in"
            };
            assert_eq!(ratio["state"], json!(expected), "{ratio}");
            let restores = figure(&ranged, "recoverability.restores_passed");
            assert_eq!(restores["range"], json!({"min": 6}));
            assert_eq!(restores["state"], json!("not_collected"));
            // A broken file: no ranges, and why.
            std::fs::write(&file, "{\"ranges\": ").expect("the file");
            let broken = read();
            assert!(
                broken["ranges_error"]
                    .as_str()
                    .is_some_and(|why| !why.is_empty())
            );
            assert_eq!(broken["ignored_ranges"], json!([]));
            assert_eq!(
                figure(&broken, "storage.leaked_test_schemas")["range"],
                Value::Null
            );
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Task 545 (reviews 532/533 of 515): a reading through the real store
    /// in a test (the serve and Core lines readings reach
    /// [`super::storage::report`], as does the alerts monitor's guardrail
    /// reading) looks for build directories under the tests' path, never
    /// under the host's `/tmp` or `SPAWN_ALERT_TMPFS_PATH`. A look there
    /// stops the test itself (`storage::tmpfs_build_targets`); this one
    /// fails when a reading's look holds a watched host path.
    #[test]
    fn a_reading_in_a_test_never_looks_at_the_hosts_tmpfs() {
        in_test_schema(|_owner, store| {
            let storage = super::storage::report(store, super::now_ms()).expect("the figures");
            let looked = storage["tmpfs_build_targets"]["root"]
                .as_str()
                .map(std::path::PathBuf::from)
                .expect("the tmpfs looked under");
            assert_eq!(looked, std::path::Path::new(super::storage::TESTS_TMPFS));
            for watched in super::storage::watched_host_paths() {
                assert!(
                    !watched.starts_with(&looked),
                    "a test's reading looked under {}, which holds the host's {}",
                    looked.display(),
                    watched.display()
                );
            }
            assert_eq!(
                storage["tmpfs_build_targets"]["targets"],
                serde_json::json!([])
            );
        });
    }

    /// Objective 064, through the real store: each line for the owner
    /// carries the tasks it names with their states now, and only a review
    /// ask whose tasks have all ended is settled.
    #[test]
    fn the_owners_lines_carry_their_tasks_states_and_whether_they_are_settled() {
        in_test_schema(|owner, store| {
            let mission = store
                .mission_add("064 owner work", &json!([]), "human")
                .expect("a mission");
            let task = |brief: &str| {
                store
                    .task_assign(mission, "ephemeral", "w1", brief, "default")
                    .expect("a task")
            };
            let (a, b, c, d) = (task("a"), task("b"), task("c"), task("d"));
            let mut client =
                postgres::Client::connect(owner, postgres::NoTls).expect("the owner connects");
            let mut record = |value: serde_json::Value| {
                client
                    .query_one("select spawn_control_record($1)", &[&value])
                    .expect("a record");
            };
            for id in [a, b, d] {
                record(json!({"type": "task.reported", "id": id, "commit": "c"}));
            }
            for id in [a, b] {
                record(json!({"type": "task.reviewed", "id": id, "accepted": true}));
            }
            store.task_cancel(c).expect("cancelled");
            let lines: Vec<(String, Option<i64>)> = [
                format!("reports {a}, {b} and {c} are still waiting for your review."),
                format!("task #{d} waits for your review."),
                format!("task {a} landed; deploying it needs spawn init-db."),
                format!("mission #{mission} has no backlog yet; task 999999 neither."),
            ]
            .into_iter()
            .map(|text| (text, Some(5)))
            .collect();
            let mut warnings = Vec::new();
            let notes = super::attention::owner_notes(store, &lines, 2, &mut warnings);
            assert!(warnings.is_empty(), "{warnings:?}");
            let shape = |index: usize| json!({"tasks": notes[index]["tasks"], "settled": notes[index]["settled"]});
            assert_eq!(
                shape(0),
                json!({"tasks": [{"id": a, "state": "accepted"}, {"id": b, "state": "accepted"},
                                 {"id": c, "state": "cancelled"}],
                       "settled": true})
            );
            assert_eq!(
                shape(1),
                json!({"tasks": [{"id": d, "state": "reported"}], "settled": false})
            );
            assert_eq!(
                shape(2),
                json!({"tasks": [{"id": a, "state": "accepted"}], "settled": false}),
                "an ask other than a review stands"
            );
            assert_eq!(shape(3), json!({"tasks": [], "settled": false}));
            assert_eq!(notes[0]["text"], json!(lines[0].0));
            assert_eq!(notes[0]["at_ms"], json!(5));
            let current: Vec<&serde_json::Value> =
                (0..4).map(|index| &notes[index]["current"]).collect();
            assert_eq!(
                current,
                [&json!(true), &json!(true), &json!(false), &json!(false)]
            );
        });
    }

    #[test]
    fn a_cost_task_row_carries_its_label_as_the_missions_board_gives_it() {
        in_test_schema(|_owner, store| {
            let supply = store
                .mission_add(
                    "Supply PA: give every provider an AI business agent.",
                    &json!(["/x/supply.git"]),
                    "human",
                )
                .expect("a mission");
            let other = store
                .mission_add("Work on the docs", &json!([]), "human")
                .expect("a mission");
            let extras = store
                .task_assign(
                    supply,
                    "ephemeral",
                    "w1",
                    "Implement extras in Supply PA: docs/protocol.md, sections Extras",
                    "default",
                )
                .expect("a task");
            let docs = store
                .task_assign(
                    other,
                    "ephemeral",
                    "w2",
                    "Goal: rewrite the guide.",
                    "default",
                )
                .expect("a task");
            let mut board = store.mission_board(50).expect("the board");
            super::labels::label_board(&mut board);
            let board_label = |id: i64| {
                board["missions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|mission| mission["tasks"].as_array().into_iter().flatten())
                    .find(|task| task["id"] == id)
                    .map_or_else(
                        || panic!("no task {id} on the board: {board}"),
                        |task| task["label"].clone(),
                    )
            };
            let mut answer = json!({"tasks": [
                {"task": extras, "usd": 1.0},
                {"task": docs, "usd": 0.5},
                {"task": 999_999, "usd": 0.1},
            ]});
            super::label_cost_tasks(store, &mut answer).expect("labelled");
            let label = |index: usize| answer["tasks"][index]["label"].clone();
            assert!(label(0).is_string(), "{answer}");
            assert_eq!(label(0), board_label(extras), "{answer}");
            assert_eq!(label(1), board_label(docs), "{answer}");
            assert_eq!(label(2), serde_json::Value::Null, "not in the record");
            // No tasks: nothing to label, and no error.
            let mut empty = json!({"tasks": []});
            super::label_cost_tasks(store, &mut empty).expect("labelled");
            assert_eq!(empty, json!({"tasks": []}));
        });
    }

    /// One model call of `worker`'s execution 1, timed `at_ms`, of `input`
    /// tokens on `model-x` (the test's price: $3 a million input tokens).
    fn spend(
        store: &spawn_postgres::PostgresStore,
        agent: &str,
        session: &str,
        id: &str,
        at_ms: i64,
        input: u64,
    ) {
        use spawn_core::event::{EventKind, NewEvent, Source};
        use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId};
        use spawn_core::port::EventLog;
        store
            .append(NewEvent {
                agent_id: AgentId::new(agent).expect("valid agent"),
                session_id: SessionId::new(session).expect("valid session"),
                execution_id: Some(ExecutionId::for_command(CommandId(1))),
                source: Source::Claude,
                source_event_id: Some(format!("usage:{id}")),
                kind: EventKind::ModelUsage {
                    message_id: id.to_string(),
                    model: "model-x".to_string(),
                    at_ms,
                    input_tokens: input,
                    output_tokens: 0,
                    cache_write_tokens: 0,
                    cache_read_tokens: 0,
                },
            })
            .expect("append");
    }

    /// A worker's task of `mission` and its execution 1 started: the
    /// worker's agent and session.
    fn started_worker(store: &spawn_postgres::PostgresStore, mission: i64) -> (String, String) {
        use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, Source};
        use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
        use spawn_core::port::EventLog;
        let task = store
            .task_assign(mission, "ephemeral", "w1", "brief", "default")
            .expect("a task");
        let (agent, session) = (
            format!("agent_worker_w1_{task}"),
            format!("session_worker_w1_{task}"),
        );
        store
            .append(NewEvent {
                agent_id: AgentId::new(&agent).expect("valid agent"),
                session_id: SessionId::new(&session).expect("valid session"),
                execution_id: Some(ExecutionId::for_command(CommandId(1))),
                source: Source::Claude,
                source_event_id: Some("start-1".to_string()),
                kind: EventKind::ExecutionStarted {
                    engine: ENGINE.to_string(),
                    workspace: WorkspaceId::new("1:/workspaces/1").expect("valid"),
                    command_id: CommandId(1),
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            })
            .expect("started");
        (agent, session)
    }

    /// GitHub #64, through the real store: `/api/cost`'s window also says
    /// the window of equal length before it, its trend by the hour (24h) or
    /// the day (7d), and each budgeted mission's spend of the UTC day.
    #[test]
    fn a_cost_window_says_the_window_before_its_trend_and_the_budgets() {
        const HOUR: i64 = 3_600_000;
        const DAY: i64 = 24 * HOUR;
        in_test_schema(|_owner, store| {
            let mission = store
                .mission_add("Budgeted work", &json!([]), "human")
                .expect("a mission");
            store
                .mission_configure(
                    mission,
                    None,
                    "review",
                    Some(&json!({"daily_usd": 2.5})),
                    None,
                    &[],
                )
                .expect("a daily budget");
            let (agent, session) = started_worker(store, mission);
            let now = store.database_now_ms().expect("now");
            // Today (UTC) $3.00; last night, just before the UTC day and
            // inside the last 24 h, $0.60 (not today's budget); 30 h ago
            // $1.50 (the 24h window's previous one); 10 days ago $0.30 (the
            // week's previous window).
            let day_start = now - now.rem_euclid(DAY);
            let calls = [
                ("today", (now - 1000).max(day_start), 1_000_000, 3.0),
                ("last_night", day_start - 1, 200_000, 0.6),
                ("yesterday", now - 30 * HOUR, 500_000, 1.5),
                ("ancient", now - 10 * DAY, 100_000, 0.3),
            ];
            for (id, at_ms, input, _usd) in calls {
                spend(store, &agent, &session, id, at_ms, input);
            }
            let prices = json!({"model-x": {"input": 3, "output": 15, "cache_write": 3.75, "cache_read": 0.3}});
            assert_eq!(store.cost_record(&prices).expect("record"), 4);
            let usd = |value: &serde_json::Value| value.as_f64().unwrap_or(f64::NAN);
            let near = |value: &serde_json::Value, expected: f64, what: &str| {
                assert!(
                    (usd(value) - expected).abs() < 1e-9,
                    "{what}: {value}, expected {expected}"
                );
            };
            for (name, length_ms, steps, step_ms, before) in
                [("24h", DAY, 24, HOUR, 1.5), ("7d", 7 * DAY, 7, DAY, 0.3)]
            {
                let answer = crate::cost::window(store, name, length_ms).expect("the window");
                let since = answer["since_ms"].as_i64().expect("since");
                let previous = &answer["previous"];
                assert_eq!(
                    previous["since_ms"],
                    json!(since - length_ms),
                    "{name}: {answer}"
                );
                assert_eq!(previous["until_ms"], json!(since), "{name}: {answer}");
                near(
                    &previous["total"]["usd"],
                    before,
                    &format!("{name}: the window before"),
                );
                assert_eq!(previous["landed"], json!(0), "{name}: {answer}");
                assert_eq!(answer["trend_step_ms"], json!(step_ms), "{name}: {answer}");
                let trend = answer["trend"].as_array().expect("a trend");
                assert_eq!(trend.len(), steps, "{name}: {answer}");
                for (index, step) in (0_i64..).zip(trend) {
                    assert_eq!(
                        step["since_ms"],
                        json!(since + index * step_ms),
                        "{name}: {answer}"
                    );
                }
                // Each call in the step its time falls in, nothing elsewhere.
                let until = answer["until_ms"].as_i64().expect("until");
                let mut expected = vec![0.0; steps];
                for (_id, at_ms, _input, usd) in calls {
                    if at_ms >= since && at_ms < until {
                        expected
                            [usize::try_from((at_ms - since) / step_ms).expect("in the window")] +=
                            usd;
                    }
                }
                for (index, (step, usd)) in trend.iter().zip(expected).enumerate() {
                    near(&step["usd"], usd, &format!("{name}: step {index}"));
                }
                let budgets = answer["budgets"].as_array().expect("budgets");
                assert_eq!(budgets.len(), 1, "{name}: {answer}");
                assert_eq!(budgets[0]["mission"], json!(mission), "{name}: {answer}");
                near(
                    &budgets[0]["budget_usd"],
                    2.5,
                    &format!("{name}: the budget"),
                );
                near(
                    &budgets[0]["spent_usd"],
                    3.0,
                    &format!("{name}: today's spend alone, from the UTC day's start"),
                );
                // The other sessions' part: there, apart, and empty here.
                assert_eq!(answer["sessions"]["rows"], json!([]), "{name}: {answer}");
                near(
                    &answer["sessions"]["total"]["usd"],
                    0.0,
                    &format!("{name}: sessions"),
                );
            }
        });
    }

    #[test]
    fn a_cost_mission_row_carries_its_name_as_the_missions_board_gives_it() {
        in_test_schema(|_owner, store| {
            let supply = store
                .mission_add(
                    "Owner work on Supply PA: changes the owner reviews.",
                    &json!(["/x/supply.git"]),
                    "human",
                )
                .expect("a mission");
            let docs = store
                .mission_add("Docs: rewrite the guide.", &json!([]), "human")
                .expect("a mission");
            // A task of the first mission alone: the second is named all
            // the same, with none of its tasks in the answer.
            let task = store
                .task_assign(supply, "ephemeral", "w1", "Goal: one change.", "default")
                .expect("a task");
            let mut board = store.mission_board(50).expect("the board");
            super::labels::label_board(&mut board);
            let board_name = |id: i64| {
                board["missions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|mission| mission["id"] == id)
                    .map_or_else(
                        || panic!("no mission {id} on the board: {board}"),
                        |mission| mission["mission_name"].clone(),
                    )
            };
            let mut answer = json!({
                "missions": [
                    {"mission": supply, "usd": 1.0},
                    {"mission": docs, "usd": 0.5},
                    {"mission": 999_999, "usd": 0.1},
                ],
                "tasks": [{"task": task, "mission": supply, "usd": 1.0}],
            });
            super::label_cost_tasks(store, &mut answer).expect("labelled");
            let name = |index: usize| answer["missions"][index]["name"].clone();
            assert_eq!(name(0), json!("Supply PA · owner work"), "{answer}");
            assert_eq!(name(0), board_name(supply), "{answer}");
            assert_eq!(name(1), board_name(docs), "{answer}");
            assert!(name(1).is_string(), "{answer}");
            assert_eq!(name(2), serde_json::Value::Null, "not in the record");
            assert!(answer["tasks"][0]["label"].is_string(), "{answer}");
        });
    }

    /// GitHub #728, through the HTTP handler: `/api/cost` carries the
    /// per-execution usage coverage the Cost page shows, joining a remote
    /// agent job to the same cost record by execution id. The existing
    /// window figures are unchanged beside it.
    #[test]
    fn the_cost_answer_carries_per_execution_usage_coverage() {
        in_test_schema(|owner, store| {
            let now = store.database_now_ms().expect("now");
            let mut db = postgres::Client::connect(owner, postgres::NoTls).expect("the owner");
            db.execute(
                "insert into spawn_node_state (name, node_id, pubkey, status, beat)
                 values ('n252', repeat('a', 64), decode(repeat('ab', 32), 'hex'), 'active',
                         '{\"node_version\":\"0.1.25\"}'::jsonb)",
                &[],
            )
            .expect("a node");
            db.execute(
                "insert into spawn_remote_jobs
                     (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms,
                      finished_at_ms, exit_code, attempts, node_id)
                 values ('agent-728-api-0001', 'agent', 'completed', 1, 42,
                         '{\"inputs\":{\"engine\":\"claude\",\"model\":\"claude-opus-5-5\"}}'::jsonb,
                         $1, $2, 0, 1, repeat('a', 64))",
                &[&(now - 3_600_000), &(now - 60_000)],
            )
            .expect("a remote agent job");
            db.execute(
                "insert into spawn_cost_messages
                     (message_id, execution_id, agent_id, session_id, task_id, mission_id,
                      model, at_ms, input_tokens, output_tokens, cache_write_tokens,
                      cache_read_tokens, usd, rates, event_id, event_at_ms, recorded_at_ms)
                 values ('msg-api-1', 'exec_agent-728-api-0001', 'agent_term_api',
                         'session_term_api', 42, 1, 'claude-sonnet-4-5', $1,
                         1000000, 0, 0, 0, 3,
                         '{\"input\":3,\"output\":15,\"cache_write\":3.75,\"cache_read\":0.3}'::jsonb,
                         1, $1, $1)",
                &[&(now - 120_000)],
            )
            .expect("the message");
            let answer = super::with_reader_url(owner, || super::cost("window=24h"))
                .expect("the cost answer");
            let coverage = &answer["coverage"];
            assert_eq!(coverage["total"], json!(1), "{answer}");
            assert_eq!(coverage["with_usage"], json!(1), "{answer}");
            assert_eq!(coverage["collected"], json!(1), "{answer}");
            assert_eq!(coverage["missing"], json!(0), "{answer}");
            let row = &coverage["executions"][0];
            assert_eq!(row["job"], json!("agent-728-api-0001"), "{answer}");
            assert_eq!(
                row["execution"],
                json!("exec_agent-728-api-0001"),
                "{answer}"
            );
            assert_eq!(row["coverage"], json!("collected"), "{answer}");
            assert_eq!(row["requested_model"], json!("claude-opus-5-5"), "{answer}");
            assert_eq!(
                row["reported_models"],
                json!(["claude-sonnet-4-5"]),
                "{answer}"
            );
            assert_eq!(row["model_mismatch"], json!(true), "{answer}");
            assert!(
                answer["total"]["usd"].as_f64().unwrap_or_default() >= 3.0,
                "the window's figures are unchanged: {answer}"
            );
        });
    }

    /// The supervisor's session starts an execution, as the Bridge records it.
    fn execution_starts(store: &spawn_postgres::PostgresStore) {
        spawn_core::port::EventLog::append(
            store,
            spawn_core::event::NewEvent {
                agent_id: spawn_core::id::AgentId::new("agent_supervisor").expect("valid agent"),
                session_id: spawn_core::id::SessionId::new("session_supervisor")
                    .expect("valid session"),
                execution_id: Some(
                    spawn_core::id::ExecutionId::new("exec_key").expect("valid execution"),
                ),
                source: spawn_core::event::Source::Bridge,
                source_event_id: Some("exec_key:started".to_string()),
                kind: spawn_core::event::EventKind::ExecutionStarted {
                    engine: spawn_core::event::ENGINE.to_string(),
                    workspace: spawn_core::id::WorkspaceId::new("1:/workspaces/1")
                        .expect("valid workspace"),
                    command_id: spawn_core::id::CommandId(1),
                    fork: None,
                    model: spawn_core::event::ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            },
        )
        .expect("an execution starts");
    }

    /// The accepted case, end to end through the handler into the test
    /// database: the probe writes nothing; an input to a session that runs
    /// no execution is refused 409 with the reason and records nothing
    /// (objective 040); once it runs, an input is the command `spawn submit
    /// --principal human` makes, and a retried POST types once.
    #[test]
    fn a_persons_input_reaches_the_test_database_once() {
        in_test_schema(|owner, store| {
            let commands = || {
                store
                    .commands_json("session_supervisor", 50, 120_000)
                    .expect("commands")
            };
            let to = |token, open, headers: &str, path: &str, body: &str| {
                post(token, open, Some(owner.to_string()), path, headers, body)
            };
            let probe = to(Some("secret"), "", SCRIPT, INPUT, r#"{"probe":true}"#);
            assert_eq!(probe.status, 200, "{probe:?}");
            assert_eq!(probe.body["writable"], true);
            assert_eq!(probe.body["max_text_bytes"], MAX_INPUT_TEXT);
            assert_eq!(commands(), json!([]), "a probe writes nothing");

            // Nothing runs yet: refused with the reason, nothing recorded.
            let stopped = to(
                Some("secret"),
                "",
                SCRIPT,
                INPUT,
                r#"{"text":"anyone there?","key":"page-0"}"#,
            );
            assert_eq!(stopped.status, 409, "{stopped:?}");
            assert_eq!(
                stopped.body["error"],
                "session_supervisor runs no execution: an input needs a running engine; \
                 resume the session"
            );
            assert_eq!(commands(), json!([]), "a refused input records nothing");
            execution_starts(store);

            let body = r#"{"text":"Stop objective_87 and report.\nThanks","key":"page-1"}"#;
            let first = to(Some("secret"), "", SCRIPT, INPUT, body);
            assert_eq!(first.status, 202, "{first:?}");
            assert_eq!(first.body["principal"], "human");
            assert_eq!(first.body["session_id"], "session_supervisor");
            let id = first.body["command_id"].as_u64().expect("a command");
            let again = to(Some("secret"), "", SCRIPT, INPUT, body);
            assert_eq!(again.status, 202);
            assert_eq!(again.body["command_id"], id, "a retried POST types once");
            let listed = commands();
            assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
            assert_eq!(listed[0]["command_id"], id);
            assert_eq!(listed[0]["principal"], "human");
            assert_eq!(listed[0]["action"], "input");
            assert_eq!(listed[0]["text"], "Stop objective_87 and report.\nThanks");
            assert_eq!(listed[0]["state"], "pending");
            assert_eq!(listed[0]["waiting"], false);

            // The key is that message's: other text under it is refused,
            // not answered with the first command (GitHub #16 item 8).
            let other = to(
                Some("secret"),
                "",
                SCRIPT,
                INPUT,
                r#"{"text":"Something else","key":"page-1"}"#,
            );
            assert_eq!(other.status, 409, "{other:?}");
            assert_eq!(
                other.body["error"],
                "idempotency key 'page-1' was already used for another input or key: send \
                 this one with a new key"
            );
            assert_eq!(commands().as_array().map(Vec::len), Some(1));

            // The key in a header, from the page of an open network.
            let page_with_key = format!("{PAGE}Idempotency-Key: page-2\r\n");
            let header = to(
                Some("secret"),
                "127.0.0.0/8",
                &page_with_key,
                INPUT,
                r#"{"text":"second"}"#,
            );
            assert_eq!(header.status, 202, "{header:?}");
            assert_ne!(header.body["command_id"], id);
            if owner_known() {
                let local = to(None, "", PAGE, INPUT, r#"{"text":"third","key":"page-3"}"#);
                assert_eq!(
                    local.status, 202,
                    "no token set, the owner's client: {local:?}"
                );
            }
            let unknown = to(
                Some("secret"),
                "",
                SCRIPT,
                "/api/session/session_never_seen/input",
                r#"{"text":"hello","key":"page-4"}"#,
            );
            assert_eq!(unknown.status, 404, "{unknown:?}");
            let listed = commands();
            let listed = listed.as_array().expect("a list");
            assert!(listed.iter().all(|command| command["principal"] == "human"));
            assert_eq!(listed.len(), if owner_known() { 3 } else { 2 });
        });
    }

    /// A person's key end to end through the handler into the test
    /// database: refused 409 with the reason while the session runs no
    /// execution (and nothing recorded), then the key command `spawn submit
    /// --principal human` makes, once for a retried POST; 404 for a session
    /// no agent has used.
    #[test]
    fn a_persons_key_reaches_the_test_database_once_and_only_into_a_running_engine() {
        in_test_schema(|owner, store| {
            let commands = || {
                store
                    .commands_json("session_supervisor", 50, 120_000)
                    .expect("commands")
            };
            let to = |path: &str, body: &str| {
                post(
                    Some("secret"),
                    "",
                    Some(owner.to_string()),
                    path,
                    SCRIPT,
                    body,
                )
            };
            let stopped = to(KEY, r#"{"name":"escape","key":"key-1"}"#);
            assert_eq!(stopped.status, 409, "{stopped:?}");
            assert_eq!(
                stopped.body["error"],
                "session_supervisor runs no execution: a key needs a running engine; resume \
                 the session"
            );
            assert_eq!(commands(), json!([]), "a refused key records nothing");

            execution_starts(store);
            let body = r#"{"name":"down","key":"key-2"}"#;
            let first = to(KEY, body);
            assert_eq!(first.status, 202, "{first:?}");
            assert_eq!(first.body["principal"], "human");
            assert_eq!(first.body["key"], "down");
            let id = first.body["command_id"].as_u64().expect("a command");
            let again = to(KEY, body);
            assert_eq!(
                again.body["command_id"], id,
                "a retried POST makes one command"
            );
            let listed = commands();
            assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
            assert_eq!(listed[0]["action"], "key");
            assert_eq!(listed[0]["text"], "down");
            assert_eq!(listed[0]["principal"], "human");
            let unknown = to(
                "/api/session/session_never_seen/key",
                r#"{"name":"up","key":"key-3"}"#,
            );
            assert_eq!(unknown.status, 404, "{unknown:?}");
        });
    }

    #[test]
    fn only_the_owners_loopback_client_reads_without_the_token() {
        let loopback = Some(address("127.0.0.1:54322"));
        assert!(local_exemption(true, loopback, Some(1000), Some(1000)));
        assert!(
            !local_exemption(true, loopback, Some(1001), Some(1000)),
            "another user on this machine"
        );
        assert!(
            !local_exemption(true, loopback, None, Some(1000)),
            "uid unknown"
        );
        assert!(
            !local_exemption(true, loopback, None, None),
            "no /proc at all"
        );
        assert!(
            !local_exemption(false, loopback, Some(1000), Some(1000)),
            "off"
        );
        assert!(
            !local_exemption(
                true,
                Some(address("192.168.1.10:5000")),
                Some(1000),
                Some(1000)
            ),
            "not loopback"
        );
        assert!(!local_exemption(true, None, Some(1000), Some(1000)));
    }

    #[test]
    fn this_processs_own_connection_is_found_as_the_owners() {
        let Some(owner) = owner_uid() else {
            return; // No /proc: nothing is exempt, and nothing to find.
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
        let port = listener.local_addr().expect("bound").port();
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let (_server_end, peer) = listener.accept().expect("accept");
        assert_eq!(peer, client.local_addr().expect("client address"));
        let tables: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"]
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .collect();
        assert_eq!(peer_uid(peer, port, &tables), Some(owner));
    }

    fn objective(id: u32, recurring: bool) -> Task {
        Task::for_test(id, recurring)
    }

    fn task(
        id: i64,
        objective: u32,
        state: &str,
        at: i64,
        metric: Option<&str>,
    ) -> serde_json::Value {
        json!({"id": id, "objective": objective, "state": state, "updated_at_ms": at,
               "metric": metric, "revisions": 0, "gates": []})
    }

    #[test]
    fn objectives_read_their_status_from_landed_tasks() {
        let tasks = [
            task(13, 2, "revise", 40, None),
            task(
                12,
                2,
                "landed",
                30,
                Some("METRIC ingest_total_ns baseline=1200 candidate=1021"),
            ),
            task(
                11,
                2,
                "landed",
                20,
                Some("METRIC ingest_total_ns baseline=1573 candidate=1200"),
            ),
            task(10, 1, "landed", 10, None),
        ];
        let one_shot = objective_json(&objective(1, false), &tasks, None);
        assert_eq!(one_shot["status"], "solved");
        let recurring = objective_json(&objective(2, true), &tasks, None);
        assert_eq!(recurring["status"], "met");
        assert_eq!(recurring["current"], 1021.0);
        assert_eq!(recurring["tasks"], json!([13, 12, 11]));
        let landings = recurring["landings"].as_array().expect("landings");
        assert_eq!(landings.len(), 2);
        // Oldest first: the chart reads them in order.
        assert_eq!(landings[0]["task"], 11);
        assert_eq!(landings[0]["baseline"], 1573.0);
        assert_eq!(landings[1]["candidate"], 1021.0);
        let untouched = objective_json(&objective(3, false), &tasks, None);
        assert_eq!(untouched["status"], "open");
        assert_eq!(untouched["landings"], json!([]));
        assert!(untouched["adt_contract"].is_null());
        let mut contracted = objective(4, false);
        contracted.adt_contract = Some(AdtContract {
            summary: "one closed enum".to_string(),
            types: vec!["enum Kind".to_string()],
            invariants: vec!["no duplicate rows".to_string()],
        });
        let row = objective_json(&contracted, &tasks, None);
        assert_eq!(
            row["adt_contract"],
            json!({"summary": "one closed enum", "types": ["enum Kind"],
                   "invariants": ["no duplicate rows"]})
        );
    }

    /// An owner-judged objective is shown as the owner's, and is never what
    /// the mission assigns next.
    #[test]
    fn an_owner_judged_objective_is_the_owners_on_the_board() {
        let mut owner = objective(1, false);
        owner.owner_judged = true;
        // The rows as the board builds them, and then through a real
        // backlog directory below.
        let owner_row = objective_json(&owner, &[], None);
        let fleet_row = objective_json(&objective(2, false), &[], None);
        assert_eq!(
            objective_json(&objective(1, false), &[], None)["status"],
            "open"
        );
        assert_eq!(owner_row["status"], "owner");
        assert_eq!(owner_row["owner_judged"], true);
        assert_eq!(fleet_row["status"], "open");
        assert_eq!(fleet_row["owner_judged"], false);
        // `next_objective` is the first "open" row: the owner's is not it.
        let rows = [owner_row, fleet_row];
        let next = rows
            .iter()
            .find(|row| row["status"] == "open")
            .map(|row| row["id"].clone());
        assert_eq!(next, Some(json!(2)));
        // Through the mission's own backlog: the owner's objective is shown
        // as the owner's and is not what the mission assigns next.
        let dir = std::env::temp_dir().join(format!("spawn-board-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("029.json"),
            r#"{"id": 29, "title": "the owner's", "prompt": "p", "owner_judged": true}"#,
        )
        .expect("write");
        std::fs::write(
            dir.join("030.json"),
            r#"{"id": 30, "title": "the fleet's", "prompt": "p"}"#,
        )
        .expect("write");
        let board = with_objectives(json!({
            "id": 4,
            "objectives": {"backlog": dir.to_str()},
            "tasks": [],
        }));
        assert_eq!(board["backlog_error"], json!(null));
        assert_eq!(board["next_objective"], json!(30), "not the owner's");
        let rows = board["objectives"].as_array().expect("rows");
        assert_eq!(rows[0]["id"], json!(29));
        assert_eq!(rows[0]["status"], "owner");
        assert_eq!(rows[0]["owner_judged"], json!(true));
        assert_eq!(rows[1]["status"], "open");
        assert_eq!(rows[1]["owner_judged"], json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A control plane with no mirror of the source (`gcp-edge`) reads a
    /// relative backlog from the integrator's snapshot
    /// (`feature_map_live.backlog`): on the board, in an objective's prompt,
    /// and with no lock file made beside the absent mirror.
    #[test]
    fn a_relative_backlog_without_a_mirror_is_read_from_its_snapshot() {
        let root = std::env::temp_dir().join(format!(
            "spawn-board-snapshot-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("a workspace root without mirrors");
        let snapshot = json!({"path": "rsi/backlog", "files": [
            {"path": "rsi/backlog/002.json", "text": r#"{"id": 2, "title": "Two", "prompt": "b"}"#},
            {"path": "rsi/backlog/001.json", "text": r#"{"id": 1, "title": "One", "prompt": "a"}"#},
        ]});
        let mission = json!({"id": 7, "sources": ["/srv/acme.git"], "tasks": [],
                             "objectives": {"backlog": "rsi/backlog/"},
                             "feature_map_live": {"backlog": snapshot}});

        let tasks = load_mission_backlog(&mission, &snapshot, "rsi/backlog/", Some(&root))
            .expect("read from the snapshot");
        let ids: Vec<u32> = tasks.iter().map(|task| task.id).collect();
        assert_eq!(ids, [1, 2], "by id");
        let made: Vec<_> = std::fs::read_dir(&root).expect("the root").collect();
        assert!(
            made.is_empty(),
            "no .sources-*.lock or mirror made: {made:?}"
        );
        // A snapshot of another directory is none: the mirror is read.
        let other = json!({"path": "rsi/other", "files": []});
        assert!(load_mission_backlog(&mission, &other, "rsi/backlog", Some(&root)).is_err());

        let board = with_objectives(mission.clone());
        assert_eq!(board["backlog_error"], json!(null), "{board}");
        assert_eq!(board["objectives"][0]["title"], "One");
        assert_eq!(board["objectives"][1]["title"], "Two");
        let live = json!({"7": {"backlog": snapshot}});
        let answer = objective_prompt(&json!([mission]), &live, 7, 2).expect("the objective");
        assert_eq!(
            (answer["title"].as_str(), answer["prompt"].as_str()),
            (Some("Two"), Some("b"))
        );
        assert!(objective_prompt(&json!([]), &live, 7, 2).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A backlog directory that has been moved or deleted is named, not
    /// silently read as an empty backlog: the feature map must not render
    /// four empty columns as "no capabilities" without saying why.
    #[test]
    fn a_backlog_directory_that_is_gone_is_named_on_the_board() {
        let missing = std::env::temp_dir().join(format!(
            "spawn-board-gone-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&missing);
        let board = with_objectives(json!({
            "id": 4,
            "gate": "/g",
            "objectives": {"backlog": missing.display().to_string()},
            "tasks": [],
        }));
        let error = board["backlog_error"].as_str().expect("named");
        assert!(
            error.starts_with(&format!("read {}: ", missing.display())),
            "{error}"
        );
        assert_eq!(board["objectives"], json!([]));
    }

    #[test]
    fn migrated_spawn_mission_resolves_local_backlog_fallback() {
        let dir = backlog_dir("board-migrated-fallback", &[1], &[]);
        let missing = "/home/old-host/.local/share/spawn-rsi/controllers/spawn/rsi/backlog";
        let mission = json!({
            "id": 4,
            "sources": ["https://github.com/thinkseek/spawn.git"],
        });
        let (objectives, backlog, error, used_fallback, configured) =
            super::resolve_mission_backlog_with(&mission, missing, None, Some(dir.clone()));
        assert_eq!(objectives.len(), 1);
        assert_eq!(backlog.as_deref(), Some(dir.to_str().unwrap()));
        assert_eq!(error, None);
        assert!(used_fallback);
        assert_eq!(configured.as_deref(), Some(missing));

        let external = json!({
            "id": 9,
            "sources": ["https://github.com/other/project.git"],
        });
        let (ext_obj, ext_backlog, ext_err, ext_fb, _) =
            super::resolve_mission_backlog_with(&external, missing, None, Some(dir.clone()));
        assert!(ext_obj.is_empty());
        assert_eq!(ext_backlog.as_deref(), Some(missing));
        assert!(ext_err.is_some());
        assert!(!ext_fb);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recurring_objective_above_its_target_stays_open() {
        let tasks = [task(
            11,
            2,
            "landed",
            20,
            Some("METRIC ingest_total_ns baseline=1573 candidate=1200"),
        )];
        let recurring = objective_json(&objective(2, true), &tasks, None);
        assert_eq!(recurring["status"], "open");
        assert_eq!(recurring["current"], 1200.0);
    }

    /// A backlog of `ids` in a fresh directory, each objective's JSON
    /// extended by `extra` (its id's entry).
    fn backlog_dir(name: &str, ids: &[u32], extra: &[(u32, &str)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("spawn-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        for id in ids {
            let more = extra
                .iter()
                .find(|(of, _)| of == id)
                .map_or("", |(_, more)| *more);
            std::fs::write(
                dir.join(format!("{id:03}.json")),
                format!(r#"{{"id": {id}, "title": "o{id}", "prompt": "p"{more}}}"#),
            )
            .expect("write");
        }
        dir
    }

    /// An objective the integrator recorded solved on the base reads as
    /// solved and names its record; `next_objective` is the integrator's
    /// own choice: not solved, not in flight, yields behind the others.
    #[test]
    fn an_objective_solved_on_the_base_is_solved_and_next_is_the_integrators_choice() {
        let dir = backlog_dir("board-solved", &[1, 2, 3, 4, 5], &[]);
        let board = with_objectives(json!({
            "id": 1,
            "gate": "/g",
            "objectives": {"backlog": dir.to_str()},
            "tasks": [
                task(4, 4, "cancelled", 40, None),
                task(3, 3, "reported", 30, None),
                task(2, 2, "cancelled", 20, None),
                task(1, 1, "landed", 10, None),
            ],
            "solved_on_base": [{"event": 77, "objective": 2, "task": 2, "base": "b0", "at_ms": 5}],
            "outcomes": [
                {"type": "task.gated", "task": 4, "objective": 4, "verdict": "rejected"},
                {"type": "task.gated", "task": 4, "objective": 4, "verdict": "rejected"},
                {"type": "task.gated", "task": 4, "objective": 4, "verdict": "rejected"},
                {"type": "task.cancelled", "task": 4, "objective": 4, "yielded": true},
            ],
        }));
        let rows = board["objectives"].as_array().expect("rows");
        let statuses: Vec<&serde_json::Value> = rows.iter().map(|row| &row["status"]).collect();
        assert_eq!(statuses, ["solved", "solved", "open", "open", "open"]);
        assert_eq!(
            rows[1]["solved_on_base"],
            json!({"event": 77, "task": 2, "base": "b0", "at_ms": 5})
        );
        for at in [0, 2, 3, 4] {
            assert_eq!(
                rows[at]["solved_on_base"],
                serde_json::Value::Null,
                "row {at}"
            );
        }
        // Its landings are a landing's only; the record is not one.
        assert_eq!(rows[1]["landings"], json!([]));
        assert_eq!(board["next_objective"], json!(5));
        // The inputs are taken out of the row.
        assert!(board.get("outcomes").is_none());
        assert!(board.get("solved_on_base").is_none());
        let summary = rsi_summary(&board);
        assert_eq!(summary["objectives"]["open"], 3);
        assert_eq!(summary["objectives"]["solved"], 2);
        assert_eq!(summary["next_objective"], 5);

        // Without objective 5, the yielded 4 is next; with 4 in flight too,
        // nothing is.
        let dir4 = backlog_dir("board-solved-4", &[1, 2, 3, 4], &[]);
        let mut mission = json!({
            "id": 1, "gate": "/g", "objectives": {"backlog": dir4.to_str()},
            "tasks": [task(1, 1, "landed", 10, None)],
            "solved_on_base": [{"event": 77, "objective": 2, "task": 2, "base": "b0"}],
        });
        mission["tasks"]
            .as_array_mut()
            .expect("tasks")
            .push(task(3, 3, "delivered", 30, None));
        assert_eq!(with_objectives(mission.clone())["next_objective"], json!(4));
        mission["tasks"]
            .as_array_mut()
            .expect("tasks")
            .push(task(5, 4, "accepted", 50, None));
        assert_eq!(
            with_objectives(mission)["next_objective"],
            serde_json::Value::Null
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir4);
    }

    /// The row's `solved_on_base` carries `at_ms`, the time of the
    /// integrator's `objective.solved` record, which the RSI page's
    /// Landings card places the objective at (web/src/rsiProgress.ts).
    #[test]
    fn solved_on_base_carries_the_records_time() {
        let dir = backlog_dir("board-solved-at", &[1, 2], &[]);
        let board = with_objectives(json!({
            "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()},
            "tasks": [task(1, 1, "landed", 10, None)],
            "solved_on_base": [{"event": 9, "objective": 2, "task": 7, "base": "b",
                                "at_ms": 1_793_724_858_211_i64}],
        }));
        let row = &board["objectives"][1];
        assert_eq!(row["status"], "solved");
        assert_eq!(row["solved_on_base"]["at_ms"], json!(1_793_724_858_211_i64));
        assert_eq!(row["solved_on_base"]["task"], json!(7));
        assert_eq!(
            board["objectives"][0]["solved_on_base"],
            serde_json::Value::Null
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `after` is obeyed against records solved on the base; a held
    /// objective is not next until the mission is configured again.
    #[test]
    fn next_objective_obeys_order_holds_and_only_its_own_records() {
        let dir = backlog_dir("board-order", &[1, 2, 3], &[(1, r#", "after": [2]"#)]);
        // Objective 2 open: 1 waits for it, so 2 is next.
        let open = with_objectives(json!({
            "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()}, "tasks": [],
        }));
        assert_eq!(open["next_objective"], json!(2));
        // Objective 2 solved on the base: 1 may go.
        let solved = with_objectives(json!({
            "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()}, "tasks": [],
            "solved_on_base": [{"event": 9, "objective": 2, "task": 7, "base": "b"}],
        }));
        assert_eq!(solved["objectives"][1]["status"], "solved");
        assert_eq!(solved["next_objective"], json!(1));
        // Objective 1 held after a second overrun, not configured since:
        // 3 is next; a newer configure ends the hold.
        let held = json!({
            "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()}, "tasks": [],
            "configured_ms": 100,
            "solved_on_base": [{"event": 9, "objective": 2, "task": 7, "base": "b"}],
            "outcomes": [{"type": "task.over_budget", "task": 8, "objective": 1,
                          "chain": true, "at_ms": 200}],
        });
        assert_eq!(with_objectives(held.clone())["next_objective"], json!(3));
        let mut configured = held;
        configured["configured_ms"] = json!(300);
        assert_eq!(with_objectives(configured)["next_objective"], json!(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Objective 210: an objective retired by hand reads as `retired`
    /// whatever its kind (a recurring one with no value too), its row
    /// carries the mission's `retired` row of it, every other row carries
    /// null, and `next_objective` never names it.
    #[test]
    fn a_retired_objective_is_retired_and_never_next() {
        let dir = backlog_dir(
            "board-retired",
            &[1, 2, 3],
            &[(
                2,
                r#", "recurring": true, "metric": "m_ms", "target": 1, "direction": "lower""#,
            )],
        );
        let retired = json!([
            {"objective": 1, "by": "lead", "reason": "renumbered", "caller": "owner", "at_ms": 5},
            {"objective": 2, "by": "lead", "reason": "parked", "caller": "spawn_supervisor",
             "at_ms": 6},
            {"objective": 9, "by": "lead", "reason": "gone", "caller": "owner", "at_ms": 7},
        ]);
        let board = with_objectives(json!({
            "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()}, "tasks": [],
            "retired": retired,
        }));
        assert_eq!(board["objectives"][0]["status"], "retired");
        assert_eq!(board["objectives"][0]["retired"], retired[0]);
        assert_eq!(board["objectives"][1]["status"], "retired", "recurring");
        assert_eq!(
            board["objectives"][1]["retired"]["caller"],
            "spawn_supervisor"
        );
        assert_eq!(board["objectives"][2]["status"], "open");
        assert!(board["objectives"][2]["retired"].is_null());
        assert_eq!(board["retired"], retired, "the mission keeps its list");
        assert_eq!(board["next_objective"], json!(3));
        // With 3 in flight, nothing is next.
        let busy = with_objectives(json!({
            "id": 1, "gate": "/g", "objectives": {"backlog": dir.to_str()},
            "tasks": [task(4, 3, "delivered", 10, None)], "retired": retired,
        }));
        assert_eq!(busy["next_objective"], serde_json::Value::Null);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_board_gets_each_tasks_last_gate_and_keeps_its_stages() {
        let stages = json!([{"stage": "assigned", "at_ms": 1},
                            {"stage": "delivered", "at_ms": 3_385_001, "took_ms": 3_385_000}]);
        let mut board = json!({"missions": [{"tasks": [{"id": 7, "stages": stages}, {"id": 8}]}]});
        with_last_gates(&mut board, &json!({"7": {"verdict": "accepted"}}));
        assert_eq!(
            board["missions"][0]["tasks"][0]["last_gate"]["verdict"],
            "accepted"
        );
        assert_eq!(board["missions"][0]["tasks"][0]["stages"], stages);
        assert!(board["missions"][0]["tasks"][1]["last_gate"].is_null());
    }

    /// Objective 211: a delivered task carries its activity; every other
    /// task, and a delivered one the read has none for, carries null.
    #[test]
    fn a_delivered_task_carries_its_activity_and_every_other_null() {
        let mut board = json!({"missions": [{"tasks": [
            {"id": 1, "state": "delivered"},
            {"id": 2, "state": "reported"},
            {"id": 3, "state": "delivered"},
        ]}]});
        let found = json!({"since_ms": 10, "at_ms": 20, "event": "tool.completed",
                           "tool_calls": 2});
        with_activity(
            &mut board,
            &json!({"1": found, "2": {"since_ms": 1, "at_ms": null, "event": null,
                                      "tool_calls": 0}}),
        );
        let tasks = &board["missions"][0]["tasks"];
        assert_eq!(tasks[0]["activity"], found);
        assert!(tasks[1]["activity"].is_null(), "not delivered: null");
        assert!(tasks[2]["activity"].is_null(), "no activity read: null");
        assert!(
            tasks[2]
                .as_object()
                .expect("a task")
                .contains_key("activity"),
            "the key is always there"
        );
    }

    /// #729: a task carries the canonical agent job and the latest gate job
    /// the ledger named, under its own `{agent, gate}`; every other task has
    /// `remote` null and the key is always there.
    #[test]
    fn a_task_carries_its_canonical_agent_job_and_latest_gate() {
        let mut board = json!({"missions": [{"tasks": [
            {"id": 1, "state": "delivered"},
            {"id": 2, "state": "reported"},
            {"id": 3, "state": "assigned"},
        ]}]});
        let rows = json!([
            {"task": 1, "mission": 9, "mission_state": "active", "mission_halted": false,
             "mission_paused": false, "task_state": "delivered", "kind": "agent",
             "job": "job_a", "state": "dead_letter", "attempts": 1, "max_attempts": 2,
             "node": "n252", "enqueued_at_ms": 1, "leased_at_ms": 2,
             "lease_expires_ms": null, "grace_until_ms": null, "queue_deadline_ms": null,
             "finished_at_ms": 3, "timeout_ms": 1_000},
            {"task": 1, "mission": 9, "mission_state": "active", "mission_halted": false,
             "mission_paused": false, "task_state": "delivered", "kind": "gate",
             "job": "job_g", "state": "leased", "attempts": 1, "max_attempts": 1,
             "node": "n253", "enqueued_at_ms": 4, "leased_at_ms": 5,
             "lease_expires_ms": 9, "grace_until_ms": null, "queue_deadline_ms": null,
             "finished_at_ms": null, "timeout_ms": 2_000},
            {"task": 2, "mission": 9, "mission_state": "active", "mission_halted": false,
             "mission_paused": false, "task_state": "reported", "kind": "gate",
             "job": "job_g2", "state": "queued", "attempts": 0, "max_attempts": 1,
             "node": null, "enqueued_at_ms": 6, "leased_at_ms": null,
             "lease_expires_ms": null, "grace_until_ms": null, "queue_deadline_ms": 8,
             "finished_at_ms": null, "timeout_ms": 2_000},
        ]);
        with_task_jobs(&mut board, &rows);
        let tasks = &board["missions"][0]["tasks"];
        assert_eq!(tasks[0]["remote"]["agent"]["job"], "job_a");
        assert_eq!(tasks[0]["remote"]["agent"]["state"], "dead_letter");
        assert_eq!(tasks[0]["remote"]["agent"]["finished_at_ms"], 3);
        assert_eq!(tasks[0]["remote"]["gate"]["node"], "n253");
        assert_eq!(tasks[1]["remote"]["agent"], json!(null));
        assert_eq!(tasks[1]["remote"]["gate"]["state"], "queued");
        assert!(tasks[2]["remote"].is_null(), "no job read: null");
        assert!(
            tasks[2].as_object().expect("a task").contains_key("remote"),
            "the key is always there"
        );
    }

    #[test]
    fn task_liveness_sets_generated_at_ms_and_distinguishes_task_states() {
        let now = 2_000_000_000;
        let min = 60_000;
        let mut board = json!({
            "missions": [
                {
                    "id": 1,
                    "gate": "/repo/rsi/scenarios",
                    "tasks": [
                        {
                            "id": 10,
                            "state": "delivered",
                            "updated_at_ms": now - 3 * min,
                            "activity": { "since_ms": now - 5 * min, "at_ms": now - 3 * min, "tool_calls": 4 }
                        },
                        {
                            "id": 11,
                            "state": "delivered",
                            "updated_at_ms": now - 2 * min,
                            "activity": { "since_ms": now - 2 * min, "at_ms": null, "tool_calls": 0 }
                        },
                        {
                            "id": 12,
                            "state": "delivered",
                            "updated_at_ms": now - 12 * min,
                            "activity": { "since_ms": now - 18 * min, "at_ms": now - 12 * min, "tool_calls": 7 }
                        },
                        {
                            "id": 13,
                            "state": "delivered",
                            "updated_at_ms": now - 22 * min,
                            "activity": { "since_ms": now - 25 * min, "at_ms": now - 22 * min, "tool_calls": 1 }
                        },
                        {
                            "id": 14,
                            "state": "reported",
                            "stages": [{ "stage": "reported", "at_ms": now - min }]
                        },
                        {
                            "id": 15,
                            "state": "accepted",
                            "updated_at_ms": now - min
                        },
                        {
                            "id": 16,
                            "state": "landed",
                            "updated_at_ms": now - min
                        }
                    ]
                },
                {
                    "id": 2,
                    "gate": null,
                    "tasks": [
                        {
                            "id": 20,
                            "state": "accepted",
                            "updated_at_ms": now - min
                        }
                    ]
                }
            ]
        });

        with_task_liveness(&mut board, now);
        assert_eq!(board["generated_at_ms"], now);

        let gated = &board["missions"][0]["tasks"];
        assert_eq!(gated[0]["liveness_state"], "active_working");
        assert_eq!(gated[0]["last_event_at_ms"], now - 3 * min);
        assert_eq!(gated[0]["silence_ms"], 3 * min);

        assert_eq!(gated[1]["liveness_state"], "briefed_quiet");
        assert_eq!(gated[1]["last_event_at_ms"], now - 2 * min);
        assert_eq!(gated[1]["silence_ms"], 2 * min);

        assert_eq!(gated[2]["liveness_state"], "briefed_quiet");
        assert_eq!(gated[2]["silence_ms"], 12 * min);

        assert_eq!(gated[3]["liveness_state"], "stalled");
        assert_eq!(gated[3]["silence_ms"], 22 * min);

        assert_eq!(gated[4]["liveness_state"], "waiting_review");
        assert_eq!(gated[4]["last_event_at_ms"], now - min);
        assert!(gated[4]["silence_ms"].is_null());

        assert_eq!(gated[5]["liveness_state"], "waiting_review");
        assert_eq!(gated[6]["liveness_state"], "terminal");

        let ungated = &board["missions"][1]["tasks"];
        assert_eq!(ungated[0]["liveness_state"], "terminal");
    }

    #[test]
    fn only_a_loopback_address_serves_without_a_token() {
        assert!(is_loopback("127.0.0.1:8787"));
        assert!(is_loopback("[::1]:8787"));
        assert!(!is_loopback("0.0.0.0:8787"));
        assert!(!is_loopback("[::]:8787"));
        assert!(!is_loopback("192.168.1.10:8787"));
        assert!(!is_loopback("not an address"));
        assert_eq!(access_token("127.0.0.1:8787", None), Ok(None));
        assert!(access_token("0.0.0.0:8787", None).is_err());
        assert_eq!(
            access_token("0.0.0.0:8787", Some("t".to_string())),
            Ok(Some("t".to_string()))
        );
    }

    /// Audit L11: a token the browser could never send as a header is
    /// refused at start, the same rule as the UI's (web/src/token.ts).
    #[test]
    fn serve_refuses_a_token_no_browser_can_send() {
        for good in [
            "t",
            "bb-serve-token-1",
            &"a".repeat(512),
            "!~#%&*+-./:=?@^_|",
        ] {
            assert!(
                access_token("0.0.0.0:8787", Some(good.to_string())).is_ok(),
                "{good}"
            );
        }
        for bad in [
            "",
            "a b",
            "a\nb",
            "a\rb",
            "a\u{0}b",
            "a\tb",
            "令牌",
            "café",
            &"a".repeat(513),
        ] {
            let refused =
                access_token("127.0.0.1:8787", Some(bad.to_string())).expect_err("not a token");
            assert!(refused.contains("visible ASCII"), "{bad:?}: {refused}");
        }
    }

    #[test]
    fn serve_token_prefers_keep_credential_over_env_and_fails_closed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::storage::tests::scratch("serve-token-keep");
        assert_eq!(
            super::serve_token_with(None, Some("env-tok-1".to_string())).unwrap(),
            Some("env-tok-1".to_string())
        );
        assert_eq!(
            super::serve_token_with(Some(&dir), Some("env-tok-2".to_string())).unwrap(),
            Some("env-tok-2".to_string())
        );

        let keep_tok = "keep-tok-9941";
        let path = dir.join("spawn-serve.token");
        std::fs::write(&path, format!("{keep_tok}\n")).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).expect("mode");
        assert_eq!(
            super::serve_token_with(Some(&dir), Some("env-tok-ignored".to_string())).unwrap(),
            Some(keep_tok.to_string())
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("bad mode");
        let err = super::serve_token_with(Some(&dir), Some("env-tok-fallback-forbidden".into()))
            .expect_err("bad mode must fail closed");
        assert!(err.starts_with("credential spawn-serve.token"));
        assert!(!err.contains(keep_tok));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_server_is_named_by_loopback_and_its_bound_address() {
        let loopback = ["127.0.0.1:8787", "localhost:8787", "[::1]:8787"];
        assert_eq!(server_hosts("127.0.0.1:8787", 8787), loopback);
        assert_eq!(
            server_hosts("0.0.0.0:8787", 8787),
            loopback,
            "a wildcard names nothing"
        );
        assert_eq!(server_hosts("[::]:8787", 8787), loopback);
        assert_eq!(
            server_hosts("192.168.1.10:0", 41000)
                .last()
                .map(String::as_str),
            Some("192.168.1.10:41000"),
            "the bound port, not the requested 0"
        );
        assert_eq!(
            server_hosts("Spawn-Box:8787", 8787)
                .last()
                .map(String::as_str),
            Some("spawn-box:8787")
        );
    }

    #[test]
    fn only_this_servers_host_and_origin_read_without_the_token() {
        let hosts = server_hosts("192.168.1.10:8787", 8787);
        for host in [
            "127.0.0.1:8787",
            "localhost:8787",
            "LOCALHOST:8787",
            "[::1]:8787",
            "192.168.1.10:8787",
        ] {
            assert!(tokenless_request(Some(host), None, &hosts), "{host}");
        }
        // DNS rebinding: the page's own name reaches 127.0.0.1.
        assert!(!tokenless_request(
            Some("attacker.example:8787"),
            None,
            &hosts
        ));
        assert!(!tokenless_request(Some("attacker.example"), None, &hosts));
        // Another port is another origin; no Host at all is refused.
        assert!(!tokenless_request(Some("127.0.0.1:9999"), None, &hosts));
        assert!(!tokenless_request(Some("localhost"), None, &hosts));
        assert!(!tokenless_request(None, None, &hosts));
        // Origin: the same host over http, or none; anything else is foreign.
        let same = Some("http://127.0.0.1:8787");
        assert!(tokenless_request(Some("127.0.0.1:8787"), same, &hosts));
        assert!(tokenless_request(
            Some("localhost:8787"),
            Some("http://localhost:8787"),
            &hosts
        ));
        for origin in [
            "http://attacker.example",
            "http://attacker.example:8787",
            "http://localhost:8787",
            "https://127.0.0.1:8787",
            "null",
        ] {
            assert!(
                !tokenless_request(Some("127.0.0.1:8787"), Some(origin), &hosts),
                "{origin}"
            );
        }
        // Port 80 is implied on both sides.
        let web = server_hosts("127.0.0.1:80", 80);
        assert!(tokenless_request(
            Some("localhost"),
            Some("http://localhost"),
            &web
        ));
    }

    /// Status of one GET of `path` from `serve`'s request handler with no
    /// token set, sending `headers` (each line ending in CRLF, `PORT` replaced
    /// by the server's port) and no other.
    fn tokenless_status(path: &str, headers: &str) -> u16 {
        status_with(None, "", path, headers)
    }

    /// Status of one GET of `path` from `serve`'s request handler with
    /// `token` set (or none) and `open` as `SPAWN_SERVE_OPEN_NETWORKS`,
    /// sending `headers` as [`tokenless_status`] does.
    fn status_with(token: Option<&'static str>, open: &str, path: &str, headers: &str) -> u16 {
        exchange(
            token,
            open,
            None,
            &format!("GET {path} HTTP/1.1\r\n{headers}Connection: close\r\n\r\n"),
        )
        .status
    }

    /// One answer of `serve`'s request handler.
    #[derive(Debug)]
    struct Answer {
        status: u16,
        /// The status line and headers.
        head: String,
        body: serde_json::Value,
    }

    /// One raw exchange with `serve`'s request handler, `token` set (or
    /// none), `open` as `SPAWN_SERVE_OPEN_NETWORKS` and `owner` as
    /// `SPAWN_DATABASE_URL`: `raw` is sent as it is, `PORT` replaced by the
    /// server's port.
    fn exchange(
        token: Option<&'static str>,
        open: &str,
        owner: Option<String>,
        raw: &str,
    ) -> Answer {
        use std::io::{Read, Write};
        let server = BoundServer::bind("127.0.0.1:0").expect("listen");
        let port = server.address().port();
        let shared = Shared {
            web: std::env::temp_dir(),
            token: token.map(str::to_string),
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: open_networks(Some(open)).expect("networks"),
            pools: Shared::pools_from_owner(owner),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        };
        let worker = std::thread::spawn(move || {
            let request = server.recv().expect("request");
            handle(request, &shared).expect("answered");
        });
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        client
            .write_all(raw.replace("PORT", &port.to_string()).as_bytes())
            .expect("send");
        let mut answer = String::new();
        client.read_to_string(&mut answer).expect("read");
        worker.join().expect("handler");
        let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
        Answer {
            status: head
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .expect("status line"),
            head: head.to_string(),
            body: serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        }
    }

    /// A POST of `body` to `path`, sending `headers` (each ending in CRLF,
    /// `PORT` replaced) and its length, to a server set up as [`exchange`]
    /// says.
    fn post(
        token: Option<&'static str>,
        open: &str,
        owner: Option<String>,
        path: &str,
        headers: &str,
        body: &str,
    ) -> Answer {
        exchange(
            token,
            open,
            owner,
            &format!(
                "POST {path} HTTP/1.1\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
    }

    /// The headers of the page's own POST: its Host, its Origin, JSON.
    const PAGE: &str = "Host: 127.0.0.1:PORT\r\nOrigin: http://127.0.0.1:PORT\r\n\
                        Content-Type: application/json\r\n";

    /// The headers of a script with the token: no Origin.
    const SCRIPT: &str = "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
                          Content-Type: application/json\r\n";

    const INPUT: &str = "/api/session/session_supervisor/input";

    /// Whether this host can tell the owner's sockets (`/proc`): with no
    /// token set, only the owner's client types.
    fn owner_known() -> bool {
        owner_uid().is_some()
    }

    /// A server running `serve`'s own loop ([`serve_requests`]) with at most
    /// `limit` requests at once, over a web directory holding a 64 MiB
    /// `big.bin`. Returns the port and the directory.
    fn serving(tag: &str, limit: usize) -> (u16, std::path::PathBuf) {
        let web = std::env::temp_dir().join(format!("spawn-serve-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&web).expect("web");
        std::fs::write(web.join("big.bin"), vec![0u8; 64 << 20]).expect("big file");
        let server = BoundServer::bind("127.0.0.1:0").expect("listen");
        let port = server.address().port();
        let shared = Arc::new(Shared {
            web: web.clone(),
            token: None,
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Ok(None),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        });
        let slots = Slots::new(limit);
        let streams = Slots::new(stream::SSE_SLOTS);
        std::thread::spawn(move || serve_requests(&server, &shared, &slots, &streams));
        (port, web)
    }

    /// A listener that stops (one failed accept ends tiny_http's accept
    /// thread) is listened on again, each stop said; when it cannot be,
    /// every try, serve gives up with an error instead of `Ok(0)`.
    #[test]
    fn a_stopped_listener_is_listened_on_again_then_given_up_with_an_error() {
        let mut served = Vec::new();
        let mut listens = 0;
        let outcome = keep_listening(
            1u32,
            "127.0.0.1:9",
            |listener: &u32| {
                served.push(*listener);
                super::Stopped::Failed(std::io::Error::other("accept failed"))
            },
            |_address: &str| {
                listens += 1;
                if listens == 1 {
                    Ok(Some(2u32))
                } else {
                    Err("address in use".to_string())
                }
            },
            |_stops| false,
        );
        assert_eq!(
            served,
            vec![1, 2],
            "the first listener, then the one listened on again"
        );
        assert_eq!(listens, 1 + 5, "one listen that worked, then five tries");
        let error = outcome.expect_err("serve gives up with an error, never Ok(0)");
        assert!(
            error.contains("cannot listen again on 127.0.0.1:9")
                && error.contains("(5 tries)")
                && error.contains("address in use"),
            "{error}"
        );
    }

    /// A drain asked while serve pauses to listen again ends the pause and
    /// serve at once (0), and no listener is opened after it: five tries of
    /// up to 5 s each would hold the stop past `TimeoutStopSec=20`. A drain
    /// asked as the listener would open (`listen` gives none) exits 0 too.
    #[test]
    fn a_drain_asked_while_pausing_to_listen_again_exits_at_once_and_opens_nothing() {
        let drain = Arc::new(super::drain::Drain::new());
        let asking = Arc::clone(&drain);
        let asker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            asking.begin(None);
        });
        let mut listens = 0;
        let began = std::time::Instant::now();
        let outcome = keep_listening(
            1u32,
            "127.0.0.1:9",
            |_listener: &u32| super::Stopped::Failed(std::io::Error::other("accept failed")),
            |_address: &str| {
                listens += 1;
                Ok(Some(2u32))
            },
            |stops| drain.wait_asked(listen_again_pause(stops.max(6))),
        );
        asker.join().expect("no panic");
        assert_eq!(outcome, Ok(0));
        assert_eq!(listens, 0, "nothing listened on after the drain");
        assert!(
            began.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            began.elapsed()
        );
        let outcome = keep_listening(
            1u32,
            "127.0.0.1:9",
            |_listener: &u32| super::Stopped::Failed(std::io::Error::other("accept failed")),
            |_address: &str| Ok(None),
            |_stops| false,
        );
        assert_eq!(outcome, Ok(0), "the drain asked as the listener would open");
    }

    #[test]
    fn the_pause_before_listening_again_doubles_from_200_ms_to_at_most_5_s() {
        let millis = |stops| listen_again_pause(stops).as_millis();
        assert_eq!(
            [
                millis(1),
                millis(2),
                millis(3),
                millis(5),
                millis(6),
                millis(40)
            ],
            [200, 400, 800, 3200, 5000, 5000]
        );
    }

    /// The real listener: stopped, it is listened on again on the same
    /// port, and a request there is answered.
    #[test]
    fn a_stopped_tiny_http_listener_answers_again_on_the_same_port() {
        let server = BoundServer::bind("127.0.0.1:0").expect("listen");
        let listen = super::transport::Listen::Bound(server.address().to_string());
        answers_again_on_the_same_port("again", server, listen);
    }

    /// The same on the socket systemd passed (`spawn-serve.socket`): it is
    /// listened on again through a duplicate of it, never a bind (the port
    /// stays systemd's, and a bind finds it in use), and a request is
    /// answered.
    #[test]
    fn a_stopped_listener_on_the_socket_systemd_passed_answers_again_without_a_bind() {
        let systemd = std::net::TcpListener::bind("127.0.0.1:0").expect("systemd's socket");
        let address = systemd.local_addr().expect("its address").to_string();
        let listen = super::transport::Listen::choose(Some(systemd), &address)
            .expect("a socket on the told address is served");
        assert!(
            BoundServer::bind(&address).is_err(),
            "the port is the socket's: a bind finds it in use"
        );
        let server = listen.listen().expect("a door on the socket");
        answers_again_on_the_same_port("again-inherited", server, listen);
    }

    /// A socket systemd passed on another address than the one serve was
    /// told is refused (serve exits 78), so the token rule is never judged
    /// on an address serve does not listen on; with no socket, the told
    /// address is bound as before.
    #[test]
    fn a_socket_systemd_passed_on_another_address_is_refused() {
        let systemd = std::net::TcpListener::bind("127.0.0.1:0").expect("systemd's socket");
        let local = systemd.local_addr().expect("its address");
        let told = format!("127.0.0.1:{}", local.port().wrapping_add(1).max(1));
        match super::transport::Listen::choose(Some(systemd), &told) {
            Err(super::transport::Refused::Elsewhere(at)) => assert_eq!(at, local),
            other => panic!("refused as elsewhere: {:?}", other.map(|_| ())),
        }
        let said = super::refused_socket(&super::transport::Refused::Elsewhere(local), &told);
        assert!(
            said.contains(&local.to_string()) && said.contains("SPAWN_SERVE_ADDRESS"),
            "{said}"
        );
        assert!(matches!(
            super::transport::Listen::choose(None, &told),
            Ok(super::transport::Listen::Bound(address)) if address == told
        ));
    }

    /// SIGTERM's drain on the socket systemd passed: the door stops taking
    /// clients and its `recv` ends; a client that connects before the next
    /// serve waits in the socket's queue, never refused, and the next door
    /// on the same socket answers it (a restart under `spawn-serve.socket`).
    #[test]
    fn a_drained_door_leaves_new_clients_queued_for_the_next_serve() {
        use std::io::{Read, Write};
        let systemd = std::net::TcpListener::bind("127.0.0.1:0").expect("systemd's socket");
        let port = systemd.local_addr().expect("its address").port();
        let listen = super::transport::Listen::choose(Some(systemd), &format!("127.0.0.1:{port}"))
            .expect("a socket on the told address is served");
        let first = listen.listen().expect("the first serve's door");
        first.drainer().drain(std::time::Duration::from_secs(2));
        assert!(
            first.recv().is_err(),
            "a drained door takes no more requests"
        );
        drop(first);
        let mut client =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("queued, not refused");
        write!(
            client,
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        )
        .expect("send");
        let web = std::env::temp_dir().join(format!("spawn-serve-drain-{}", std::process::id()));
        std::fs::create_dir_all(&web).expect("web");
        std::fs::write(web.join("index.html"), "<!doctype html>\n").expect("index");
        let second = listen
            .listen()
            .expect("the next serve's door, on the same socket");
        let shared = Arc::new(static_shared(&web, &second));
        let (slots, streams) = (Slots::new(4), Slots::new(stream::SSE_SLOTS));
        std::thread::spawn(move || serve_requests(&second, &shared, &slots, &streams));
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        let mut answer = String::new();
        client.read_to_string(&mut answer).expect("the answer");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        std::fs::remove_dir_all(&web).ok();
    }

    /// What a request's handler reads for a server of the built UI in `web`,
    /// with no token and no store.
    fn static_shared(web: &std::path::Path, server: &BoundServer) -> Shared {
        let port = server.address().port();
        Shared {
            web: web.to_path_buf(),
            token: None,
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Ok(None),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        }
    }

    /// `server` stops once (as a failed accept ends tiny_http's accept
    /// thread), is listened on again through `listen` on the same port, and
    /// a request there is answered.
    fn answers_again_on_the_same_port(
        tag: &str,
        server: BoundServer,
        listen: super::transport::Listen,
    ) {
        use std::io::{Read, Write};
        let web = std::env::temp_dir().join(format!("spawn-serve-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&web).expect("web");
        std::fs::write(web.join("index.html"), "<!doctype html>\n").expect("index");
        let port = server.address().port();
        let settings = static_shared(&web, &server);
        let address = format!("127.0.0.1:{port}");
        let slots = Slots::new(4);
        let streams = Slots::new(stream::SSE_SLOTS);
        let mut first = true;
        // Asked only once the new listener is bound: a request the stopped
        // one took before it was dropped is answered 500 by tiny_http.
        let (bound, listening) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            keep_listening(
                super::Listening::over(server, &settings),
                &address,
                |listening: &super::Listening| {
                    if std::mem::take(&mut first) {
                        return super::Stopped::Failed(std::io::Error::other(
                            "test: the accept thread stopped",
                        ));
                    }
                    super::Stopped::Failed(serve_requests(
                        &listening.server,
                        &listening.shared,
                        &slots,
                        &streams,
                    ))
                },
                |_address| {
                    let server = listen.listen()?;
                    bound.send(()).ok();
                    Ok(Some(super::Listening::over(server, &settings)))
                },
                |_stops| {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    false
                },
            )
        });
        listening
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the stopped listener is listened on again within 10 s");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let answer = loop {
            let attempt =
                std::net::TcpStream::connect(("127.0.0.1", port)).and_then(|mut stream| {
                    write!(
                        stream,
                        "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                    )?;
                    let mut answer = String::new();
                    stream.read_to_string(&mut answer)?;
                    Ok(answer)
                });
            match attempt {
                Ok(answer) if !answer.is_empty() => break answer,
                _ if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                other => panic!("no answer on port {port} after the listener stopped: {other:?}"),
            }
        };
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        std::fs::remove_dir_all(&web).ok();
    }

    /// A client that asks for `big.bin` and never reads the answer.
    fn stalled_client(port: u16) -> std::net::TcpStream {
        use std::io::Write;
        let mut stalled = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        write!(
            stalled,
            "GET /big.bin HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        )
        .expect("send");
        std::thread::sleep(std::time::Duration::from_millis(500));
        stalled
    }

    /// The status of a request answered without the store (a malformed
    /// session id is 400), or `None` when no answer came within 3 s.
    fn quick_status(port: u16) -> Option<u16> {
        use std::io::{Read, Write};
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .expect("timeout");
        write!(
            client,
            "GET /api/session/not%20a%20session HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Connection: close\r\n\r\n"
        )
        .expect("send");
        let mut answer = [0u8; 12];
        let read = client.read(&mut answer).ok()?;
        std::str::from_utf8(&answer[..read])
            .ok()?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    /// Audit M2: a client that asks for a large file and never reads it
    /// holds one request's thread, not the server.
    #[test]
    fn a_client_that_stops_reading_does_not_stall_the_others() {
        let (port, web) = serving("stall", 2);
        let stalled = stalled_client(port);
        let status = quick_status(port);
        let _ = std::fs::remove_dir_all(&web);
        drop(stalled);
        assert_eq!(
            status,
            Some(400),
            "a second client is answered while the first does not read"
        );
    }

    /// With every slot held, the next request is told 503 at once, not
    /// left waiting.
    #[test]
    fn a_request_past_the_limit_is_answered_busy() {
        let (port, web) = serving("busy", 1);
        let stalled = stalled_client(port);
        let status = quick_status(port);
        drop(stalled);
        // The slot comes back once the stalled request ends.
        let mut freed = None;
        for _ in 0..50 {
            freed = quick_status(port);
            if freed == Some(400) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = std::fs::remove_dir_all(&web);
        assert_eq!(status, Some(503));
        assert_eq!(freed, Some(400), "a freed slot serves again");
    }

    /// The whole answer to one GET of `path` with `headers` (CRLF-ended).
    fn raw_get(port: u16, path: &str, headers: &str) -> String {
        use std::io::{Read, Write};
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        write!(
            client,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{headers}Connection: close\r\n\r\n"
        )
        .expect("send");
        let mut answer = String::new();
        client.read_to_string(&mut answer).expect("read");
        answer
    }

    /// The value of header `name` in a raw answer.
    fn raw_header<'a>(answer: &'a str, name: &str) -> Option<&'a str> {
        answer.split("\r\n\r\n").next()?.lines().find_map(|line| {
            let (field, value) = line.split_once(':')?;
            field.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    /// A file carries its tag; asked again with it, it is not sent again.
    /// The build's assets are kept by the browser for good.
    #[test]
    fn a_file_is_tagged_and_an_unchanged_one_is_not_sent_again() {
        let (port, web) = serving("etag", 4);
        std::fs::write(web.join("index.html"), "<html>spawn</html>").expect("page");
        std::fs::create_dir_all(web.join("assets")).expect("assets");
        std::fs::write(web.join("assets/app-1a2b.js"), "1").expect("asset");
        let first = raw_get(port, "/index.html", "");
        let tag = raw_header(&first, "ETag").expect("a tag").to_string();
        let page_cache = raw_header(&first, "Cache-Control").map(str::to_string);
        let again = raw_get(port, "/index.html", &format!("If-None-Match: {tag}\r\n"));
        let other = raw_get(port, "/index.html", "If-None-Match: W/\"0\"\r\n");
        let asset = raw_get(port, "/assets/app-1a2b.js", "");
        let _ = std::fs::remove_dir_all(&web);
        assert!(first.starts_with("HTTP/1.1 200"), "{first}");
        assert!(first.ends_with("<html>spawn</html>"));
        assert!(tag.starts_with("W/\""), "{tag}");
        assert_eq!(page_cache.as_deref(), Some("no-cache"));
        assert!(again.starts_with("HTTP/1.1 304"), "{again}");
        assert_eq!(raw_header(&again, "ETag"), Some(tag.as_str()));
        assert!(again.ends_with("\r\n\r\n"), "no body: {again}");
        assert!(other.starts_with("HTTP/1.1 200"), "another tag: {other}");
        assert_eq!(
            raw_header(&asset, "Cache-Control"),
            Some("public, max-age=31536000, immutable")
        );
    }

    /// The page, its files (sent or not sent again), the PWA shell and a JSON
    /// answer all carry `Referrer-Policy: no-referrer`: the address a pairing
    /// link opens holds a credential, and no `Referer` may carry it on.
    #[test]
    fn the_page_its_files_and_json_answers_send_no_referrer() {
        let (port, web) = serving("referrer", 4);
        std::fs::write(web.join("index.html"), "<html>spawn</html>").expect("page");
        std::fs::create_dir_all(web.join("assets")).expect("assets");
        std::fs::write(web.join("assets/app-1a2b.js"), "1").expect("asset");
        let page = raw_get(port, "/", "");
        let tag = raw_header(&page, "ETag").expect("a tag").to_string();
        let unchanged = raw_get(port, "/", &format!("If-None-Match: {tag}\r\n"));
        let asset = raw_get(port, "/assets/app-1a2b.js", "");
        let worker = raw_get(port, "/sw.js", "");
        let worker_tag = raw_header(&worker, "ETag").expect("a tag").to_string();
        let worker_unchanged = raw_get(port, "/sw.js", &format!("If-None-Match: {worker_tag}\r\n"));
        let session = raw_get(port, "/api/auth/session", "");
        let refused = raw_get(port, "/api/auth/session", "Authorization: Bearer nope\r\n");
        let _ = std::fs::remove_dir_all(&web);
        for (answer, status) in [
            (&page, "200"),
            (&unchanged, "304"),
            (&asset, "200"),
            (&worker, "200"),
            (&worker_unchanged, "304"),
            (&session, "200"),
            (&refused, "401"),
        ] {
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status}")),
                "{status}: {answer}"
            );
            assert_eq!(
                raw_header(answer, "Referrer-Policy"),
                Some("no-referrer"),
                "{answer}"
            );
        }
    }

    /// The PWA shell (issue #91 P1b) is the binary's own (serve/pwa.rs):
    /// the manifest as `application/manifest+json`, the service worker as
    /// JavaScript, the icon as SVG, each `no-cache` with a tag that gets
    /// 304, served with no file of the built directory and before one of
    /// the same name. Nothing else is answered by it, nor by the page
    /// (there is no index.html fallback: a missing file is a 404).
    #[test]
    fn the_pwa_shell_is_served_with_its_types_and_never_as_the_page() {
        let (port, web) = serving("pwa", 4);
        std::fs::write(web.join("index.html"), "<html>spawn</html>").expect("page");
        std::fs::write(web.join("sw.js"), "a stale worker").expect("a built worker");
        let manifest = raw_get(port, "/manifest.webmanifest", "");
        let worker = raw_get(port, "/sw.js", "");
        let icon = raw_get(port, "/icon.svg", "");
        let missing = raw_get(port, "/missing.webmanifest", "");
        let nested = raw_get(port, "/assets/sw.js", "");
        let queried = raw_get(port, "/sw.js?v=2", "");
        let tag = raw_header(&worker, "ETag").expect("a tag").to_string();
        let again = raw_get(port, "/sw.js", &format!("If-None-Match: {tag}\r\n"));
        let _ = std::fs::remove_dir_all(&web);
        for (answer, kind, body) in [
            (
                &manifest,
                "application/manifest+json",
                "\"start_url\": \"/\"",
            ),
            (
                &worker,
                "application/javascript; charset=utf-8",
                "addEventListener(\"fetch\"",
            ),
            (&icon, "image/svg+xml", "<svg"),
        ] {
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            assert_eq!(raw_header(answer, "Content-Type"), Some(kind));
            assert_eq!(raw_header(answer, "Cache-Control"), Some("no-cache"));
            assert!(answer.contains(body), "{answer}");
            assert!(
                !answer.contains("<html>spawn</html>"),
                "not the page: {answer}"
            );
        }
        assert!(
            !worker.contains("a stale worker"),
            "the embedded worker wins"
        );
        assert!(queried.contains("addEventListener(\"fetch\""), "{queried}");
        assert!(again.starts_with("HTTP/1.1 304"), "{again}");
        assert_eq!(raw_header(&again, "Cache-Control"), Some("no-cache"));
        for answer in [&missing, &nested] {
            assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
            assert!(
                !answer.contains("<html>spawn</html>"),
                "not the page: {answer}"
            );
        }
    }

    /// The embedded shell: exactly three paths, the worker never caching
    /// the API, the manifest naming the icon served beside it.
    #[test]
    fn the_embedded_pwa_shell_is_three_files_that_agree() {
        let paths: Vec<&str> = super::pwa::ASSETS.iter().map(|asset| asset.path).collect();
        assert_eq!(paths, ["/sw.js", "/manifest.webmanifest", "/icon.svg"]);
        assert!(super::pwa::asset("/sw.js").is_some());
        assert!(super::pwa::asset("/sw.js/").is_none());
        assert!(super::pwa::asset("/assets/sw.js").is_none());
        let worker = super::pwa::asset("/sw.js").expect("worker").body;
        assert!(worker.contains("url.pathname.startsWith(\"/api/\")"));
        assert!(worker.contains("request.headers.has(\"Authorization\")"));
        let manifest: serde_json::Value = serde_json::from_str(
            super::pwa::asset("/manifest.webmanifest")
                .expect("manifest")
                .body,
        )
        .expect("the manifest is JSON");
        for icon in manifest["icons"].as_array().expect("icons") {
            let src = icon["src"].as_str().expect("src");
            assert!(super::pwa::asset(src).is_some(), "{src} is served");
        }
    }

    /// Each built file's type: a manifest and icons among them.
    #[test]
    fn built_files_are_typed_by_their_names() {
        assert_eq!(
            content_type("manifest.webmanifest"),
            "application/manifest+json"
        );
        assert_eq!(
            content_type("assets/index-1a2b.js"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(content_type("icon.svg"), "image/svg+xml");
        assert_eq!(content_type("icon-192.png"), "image/png");
        assert_eq!(content_type("favicon.ico"), "image/x-icon");
        assert_eq!(content_type("index.html"), "text/html; charset=utf-8");
        assert_eq!(content_type("unkernel.wasm"), "application/wasm");
        assert_eq!(content_type("unknown"), "application/octet-stream");
    }

    /// `/api/features` is a route of its own, behind the same read guard: a
    /// tokenless request naming this server reaches its read (there is no
    /// SPAWN_DATABASE_URL in the test, so 500 says so) rather than a 404. A
    /// mistyped path is still 404.
    #[test]
    fn the_feature_map_route_reaches_its_read() {
        let named = "Host: 127.0.0.1:PORT\r\n";
        let answer = exchange(
            None,
            "",
            None,
            &format!("GET /api/features HTTP/1.1\r\n{named}Connection: close\r\n\r\n"),
        );
        assert_eq!(answer.status, 500, "{answer:?}");
        assert_eq!(answer.body["error"], "SPAWN_DATABASE_URL is not set");
        assert_eq!(tokenless_status("/api/feature", named), 404);
        assert_eq!(tokenless_status("/api/features/", named), 404);
        // The coverage page's project list is a read of its own too.
        assert_eq!(
            tokenless_status("/api/features/coverage/projects", named),
            500
        );
    }

    #[test]
    fn the_feature_coverage_and_scan_routes_enforce_methods_and_guards() {
        let named = "Host: 127.0.0.1:PORT\r\n";
        // GET on POST-only endpoints answers 405.
        assert_eq!(tokenless_status("/api/features/scan", named), 405);
        assert_eq!(tokenless_status("/api/features/associate", named), 405);
        // POST on GET-only coverage endpoint answers 405.
        let post_cov = exchange(
            None,
            "",
            None,
            &format!(
                "POST /api/features/coverage HTTP/1.1\r\n{named}Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(post_cov.status, 405, "{post_cov:?}");
        // POST /api/features/scan without Origin and without token answers 403.
        let scan_no_origin = exchange(
            None,
            "",
            None,
            &format!(
                "POST /api/features/scan HTTP/1.1\r\n{named}Content-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        );
        assert_eq!(scan_no_origin.status, 403, "{scan_no_origin:?}");
        // POST /api/features/associate with invalid JSON body under token answers 400.
        let bad_assoc = exchange(
            Some("secret-token"),
            "",
            None,
            &format!(
                "POST /api/features/associate HTTP/1.1\r\n{named}Authorization: Bearer secret-token\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        );
        assert_eq!(bad_assoc.status, 400, "{bad_assoc:?}");
    }

    /// A deployed controller tree is read-only: an association is refused
    /// with a structured 409 naming why, before anything is attempted, and
    /// the registry is left exactly as it was.
    #[cfg(unix)]
    #[test]
    fn a_feature_association_against_a_read_only_registry_is_refused_with_409() {
        use std::os::unix::fs::PermissionsExt;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "spawn-serve-assoc-read-only-{}-{nanos}",
            std::process::id()
        ));
        let dir = root.join("docs/feature-map");
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::create_dir_all(&dir).expect("registry dir");
        std::fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n").expect("lib.rs");
        std::fs::write(root.join("src/wild.rs"), "pub fn wild() {}\n").expect("wild.rs");
        let registry = dir.join("registry.json");
        let boundary = spawn_core::feature_coverage::BoundaryPolicy::default_spawn_boundary();
        let registry_json = json!({
            "schema_version": spawn_core::feature_coverage::SCHEMA_VERSION,
            "initiative_id": "t559u",
            "boundary": boundary,
            "features": [{
                "id": "domain-core",
                "title": "Core",
                "kind": "domain",
                "summary": "Core files",
                "files": ["src/lib.rs"],
            }],
        });
        let text = serde_json::to_string_pretty(&registry_json).expect("json");
        std::fs::write(&registry, &text).expect("registry");
        crate::feature_inventory::load_registry(&registry).expect("fixture registry parses");

        let body = br#"{"path": "src/wild.rs", "features": ["domain-core"]}"#;
        std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o444))
            .expect("chmod file");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("chmod dir");
        let refused = feature_associate_at(&root, &registry, body);
        let unchanged = std::fs::read_to_string(&registry).expect("read back");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("restore");
        std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o644))
            .expect("restore file");
        // A malformed body is still a 400, read-only or not.
        let bad = feature_associate_at(&root, &registry, b"{}");
        // Writable again: the same association saves.
        let saved = feature_associate_at(&root, &registry, body);
        let _ = std::fs::remove_dir_all(&root);

        assert!(
            matches!(bad, Err(FeatureAssociateRefusal::Plain((400, _)))),
            "{bad:?}"
        );
        let (status, payload) = saved.expect("a writable registry saves");
        assert_eq!(status, 200);
        assert_eq!(payload["registry_writable"], json!(true));
        assert_eq!(payload["report"]["counts"]["unassociated_wild"], json!(1));
        if refused.is_ok() {
            // Root ignores permission bits: nothing read-only to observe.
            eprintln!("skipping: permission bits are not enforced for this user");
            return;
        }
        let Err(FeatureAssociateRefusal::Structured((status, refusal))) = refused else {
            panic!("expected a structured refusal, got {refused:?}");
        };
        assert_eq!(status, 409);
        assert_eq!(refusal["code"], "registry_read_only");
        assert_eq!(refusal["registry_writable"], json!(false));
        let error = refusal["error"].as_str().expect("error");
        assert!(error.contains("read-only"), "{error}");
        assert!(!error.contains("os error"), "no raw OS error: {error}");
        assert!(
            refusal["read_only_reason"]
                .as_str()
                .is_some_and(|r| !r.is_empty())
        );
        assert_eq!(unchanged, text, "the registry is untouched");
    }

    /// An API answer that failed carries no tag, so it is never "not
    /// modified": a malformed id answers 400 whatever the request names.
    #[test]
    fn an_api_error_is_never_answered_not_modified() {
        let (port, web) = serving("etag-error", 4);
        let answer = raw_get(
            port,
            "/api/session/not%20a%20session",
            "If-None-Match: *\r\n",
        );
        let _ = std::fs::remove_dir_all(&web);
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
        assert_eq!(raw_header(&answer, "ETag"), None);
        assert_eq!(raw_header(&answer, "Cache-Control"), Some("no-cache"));
    }

    #[test]
    fn a_rebound_or_cross_origin_api_read_is_refused_before_it_reaches_the_store() {
        // A malformed session id answers 400 without a store: the request
        // passed the guard.
        let path = "/api/session/not%20a%20session";
        assert_eq!(tokenless_status(path, "Host: 127.0.0.1:PORT\r\n"), 400);
        assert_eq!(
            tokenless_status(
                path,
                "Host: localhost:PORT\r\nOrigin: http://localhost:PORT\r\n"
            ),
            400
        );
        assert_eq!(
            tokenless_status(path, "Host: attacker.example:PORT\r\n"),
            403
        );
        assert_eq!(
            tokenless_status(path, "Host: 127.0.0.1\r\n"),
            403,
            "port missing"
        );
        assert_eq!(tokenless_status(path, ""), 403, "no Host");
        assert_eq!(
            tokenless_status(
                path,
                "Host: 127.0.0.1:PORT\r\nOrigin: http://attacker.example\r\n"
            ),
            403
        );
    }

    #[test]
    fn the_log_reads_after_a_position_or_from_a_time_with_a_capped_page() {
        assert_eq!(log_window(""), Ok((LogStart::After(0), DEFAULT_LIMIT)));
        assert_eq!(
            log_window("after=42&limit=10"),
            Ok((LogStart::After(42), 10))
        );
        assert_eq!(
            log_window("since_ms=1700000000000"),
            Ok((LogStart::Since(1_700_000_000_000), DEFAULT_LIMIT))
        );
        assert_eq!(
            log_window("limit=999999999999"),
            Ok((LogStart::After(0), MAX_LIMIT))
        );
        for bad in ["after=-1", "after=x", "limit=ten", "since_ms=1&after=2"] {
            let error = log_window(bad).expect_err(bad);
            assert!(error.starts_with(BAD_REQUEST), "{bad}: {error}");
        }
    }

    #[test]
    fn secrets_match_only_when_equal() {
        assert!(super::auth_token::constant_time_eq(b"abc", b"abc"));
        assert!(!super::auth_token::constant_time_eq(b"abd", b"abc"));
        assert!(!super::auth_token::constant_time_eq(b"ab", b"abc"));
        assert!(!super::auth_token::constant_time_eq(b"", b"abc"));
    }

    #[test]
    fn the_summary_names_the_open_task() {
        let mission = json!({
            "id": 4, "halted": null, "baseline": "abc",
            "objectives": [{"status": "open"}, {"status": "met"}, {"status": "solved"}],
            "tasks": [
                {"id": 13, "state": "revise", "objective": 3, "revisions": 1,
                 "session_id": "session_resident_rsi", "gates": [{"verdict": "rejected"}]},
                task(12, 2, "landed", 30, None),
            ],
        });
        let summary = rsi_summary(&mission);
        assert_eq!(summary["mission"], 4);
        assert_eq!(summary["open_task"]["id"], 13);
        assert_eq!(summary["open_task"]["session_id"], "session_resident_rsi");
        assert_eq!(summary["open_task"]["last_verdict"], "rejected");
        assert_eq!(
            summary["objectives"],
            json!({"open": 1, "solved": 1, "met": 1, "owner_judged": 0})
        );
    }

    #[test]
    fn accepted_work_waiting_for_the_gate_is_the_open_task() {
        let mission = |gate: serde_json::Value, state: &str| {
            json!({
                "id": 4, "halted": null, "gate": gate, "objectives": [],
                "tasks": [task(14, 3, state, 50, None), task(12, 2, "landed", 30, None)],
            })
        };
        for state in ["accepted", "landing"] {
            let summary = rsi_summary(&mission(json!("/srv/rsi/scenarios"), state));
            assert_eq!(summary["open_task"]["id"], 14, "{state}");
            assert_eq!(summary["open_task"]["state"], state);
        }
        // Without a gate, acceptance is the end.
        let summary = rsi_summary(&mission(serde_json::Value::Null, "accepted"));
        assert!(summary["open_task"].is_null());
        let summary = rsi_summary(&mission(json!("/srv/rsi/scenarios"), "cancelled"));
        assert!(summary["open_task"].is_null());
    }

    /// `?mission=<id>` reads that open objective mission's `--features`
    /// registry (relative beside its backlog) and the project root it
    /// belongs to; no such mission is a structured 404, a mission without
    /// a registry a structured 400.
    #[test]
    fn mission_feature_paths_find_any_projects_registry() {
        let missions = json!([
            {"id": 4, "objectives": {"backlog": "/srv/spawn/rsi/backlog",
                                     "features": "/srv/spawn/docs/feature-map/registry.json"}},
            {"id": 9, "objectives": {"backlog": "/srv/acme/backlog",
                                     "features": "../docs/feature-map/registry.json"}},
            {"id": 11, "objectives": {"backlog": "/srv/flake/backlog"}},
        ]);
        let (root, registry) = mission_feature_paths(&missions, 4).expect("spawn");
        assert_eq!(root, PathBuf::from("/srv/spawn"));
        assert_eq!(
            registry,
            PathBuf::from("/srv/spawn/docs/feature-map/registry.json")
        );
        let (root, registry) = mission_feature_paths(&missions, 9).expect("acme");
        // The registry is the path as configured; the root is where it is.
        assert_eq!(
            registry,
            PathBuf::from("/srv/acme/backlog/../docs/feature-map/registry.json")
        );
        assert_eq!(root, PathBuf::from("/srv/acme"));

        let (status, body) = mission_feature_paths(&missions, 11).expect_err("no registry");
        assert_eq!(status, 400);
        assert_eq!(body["code"], "no_features_registry");
        assert_eq!(body["mission"], 11);
        assert!(
            body["error"].as_str().unwrap().starts_with(BAD_REQUEST),
            "{body}"
        );

        let (status, body) = mission_feature_paths(&missions, 12).expect_err("no mission");
        assert_eq!(status, 404);
        assert_eq!(body["code"], "mission_not_found");

        // Without `?mission` the server's own root stays the default.
        let (root, registry) = feature_paths("").expect("default");
        assert_eq!(root, crate::feature_inventory::default_root());
        assert_eq!(
            registry,
            crate::feature_inventory::default_registry_path(&root)
        );
        let (status, body) = feature_paths("mission=abc").expect_err("bad id");
        assert_eq!(status, 400);
        assert_eq!(body["code"], "bad_mission");
    }

    /// A bare `?mission` or an empty `?mission=` is a bad mission (400),
    /// never the default project; a query without it is the default.
    #[test]
    fn a_bare_or_empty_mission_is_a_bad_mission() {
        assert_eq!(mission_query(""), None);
        assert_eq!(mission_query("limit=3&missions=4"), None);
        assert_eq!(mission_query("mission"), Some(""));
        assert_eq!(mission_query("token=x&mission="), Some(""));
        assert_eq!(mission_query("mission=4&limit=3"), Some("4"));
        for query in ["mission", "mission=", "token=x&mission"] {
            let (status, body) = feature_paths(query).expect_err(query);
            assert_eq!(status, 400, "{query}");
            assert_eq!(body["code"], "bad_mission", "{query}");
        }
    }

    /// A mission's `--features` file must be a coverage registry: a legacy
    /// identity-only feature map or a missing file is a structured 400.
    #[test]
    fn a_legacy_feature_map_is_not_a_coverage_registry() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "spawn-serve-coverage-registry-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let legacy = dir.join("legacy.json");
        std::fs::write(
            &legacy,
            r#"{"features": [{"id": "a", "title": "A", "objectives": [1]}]}"#,
        )
        .expect("legacy");
        let registry = dir.join("registry.json");
        std::fs::write(
            &registry,
            r#"{"schema_version": 1, "initiative_id": "x", "features": [],
                "boundary": {"project_name": "Acme", "description": "d",
                             "included_categories": [], "exclusions": []}}"#,
        )
        .expect("registry");
        assert!(coverage_registry_checked(&registry, 9).is_ok());
        for refused in [legacy, dir.join("missing.json")] {
            let (status, body) = coverage_registry_checked(&refused, 9).expect_err("refused");
            assert_eq!(status, 400);
            assert_eq!(body["code"], "not_a_coverage_registry");
            assert_eq!(body["mission"], 9);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A relative registry that walks out of the backlog's repository
    /// (`../../../acme/meta/features.json` from Spawn's backlog) keeps its
    /// configured path (opened and saved as the OS resolves it), and its
    /// root is Acme's directory, not a path through Spawn.
    #[test]
    fn a_relative_registry_is_normalized_out_of_the_backlog() {
        let missions = json!([
            {"id": 9, "objectives": {"backlog": "/srv/spawn/rsi/backlog",
                                     "features": "../../../acme/meta/features.json"}},
        ]);
        let (root, registry) = mission_feature_paths(&missions, 9).expect("acme");
        assert_eq!(
            registry,
            PathBuf::from("/srv/spawn/rsi/backlog/../../../acme/meta/features.json")
        );
        assert_eq!(root, PathBuf::from("/srv/acme/meta"));
    }

    /// The coverage page's projects are every open objective mission with a
    /// coverage registry, however many missions there are: one past
    /// `/api/features`' 50-mission cap is listed; a mission without a
    /// registry, with a legacy map, or with a missing file is not.
    #[test]
    fn coverage_projects_list_every_eligible_mission_past_the_feature_map_cap() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "spawn-serve-coverage-projects-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("backlog")).expect("backlog");
        let registry = r#"{"schema_version": 1, "initiative_id": "x", "features": [],
            "boundary": {"project_name": "P", "description": "d",
                         "included_categories": [], "exclusions": []}}"#;
        std::fs::write(dir.join("backlog/registry.json"), registry).expect("registry");
        std::fs::write(
            dir.join("backlog/legacy.json"),
            r#"{"features": [{"id": "a", "title": "A", "objectives": [1]}]}"#,
        )
        .expect("legacy");
        let backlog = dir.join("backlog").display().to_string();
        let missions: Vec<serde_json::Value> = (1..=60)
            .map(|id| {
                let features = match id {
                    3 | 57 => json!("registry.json"),
                    58 => json!("legacy.json"),
                    59 => json!("missing.json"),
                    _ => serde_json::Value::Null,
                };
                json!({"id": id, "text": format!("Mission {id}"),
                       "objectives": {"backlog": backlog, "features": features}})
            })
            .collect();
        let answer = coverage_projects(&serde_json::Value::Array(missions));
        let projects = answer["projects"].as_array().expect("projects");
        let ids: Vec<i64> = projects
            .iter()
            .filter_map(|project| project["mission"].as_i64())
            .collect();
        assert_eq!(ids, [3, 57]);
        assert_eq!(projects[1]["text"], "Mission 57");
        assert_eq!(
            projects[1]["registry_path"],
            dir.join("backlog/registry.json").display().to_string()
        );
        assert!(
            coverage_projects(&json!([]))["projects"]
                .as_array()
                .is_some_and(Vec::is_empty)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/api/nodes` says how each node is reached, never where.
    #[test]
    fn the_nodes_read_withholds_destinations_endpoints_and_notes() {
        let nodes = public_nodes(json!([
            {"name": "legacy", "ssh": "ckl@legacy", "note": "rack 4", "transport": "ssh",
             "endpoint": null, "via": [], "mode": "direct", "state": "live"},
            {"name": "edge", "ssh": null, "note": null, "transport": "udp",
             "endpoint": "udp://203.0.113.9:7001", "via": ["gw"], "mode": "hole_punch",
             "state": "lost"},
        ]));
        for node in nodes.as_array().expect("a list") {
            for key in ["ssh", "endpoint", "note"] {
                assert!(node.get(key).is_none(), "{key}: {node}");
            }
        }
        assert_eq!(
            json!([
                nodes[1]["transport"],
                nodes[1]["mode"],
                nodes[1]["via"],
                nodes[1]["state"]
            ]),
            json!(["udp", "hole_punch", ["gw"], "lost"])
        );
        assert_eq!(nodes[0]["transport"], "ssh");
    }

    /// Issue #87: a coord node's coordinator URL and public key stay out of
    /// `/api/nodes`; its role, zone and node id stay in.
    #[test]
    fn the_nodes_read_withholds_a_coord_nodes_url_and_public_key() {
        let nodes = public_nodes(json!([
            {"name": "laptop", "ssh": null, "note": "home", "transport": "coord",
             "endpoint": "wss://coord.example/mesh", "via": [], "mode": "relay",
             "state": "live", "node_id": "ab".repeat(32),
             "pubkey": "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=",
             "role": "peer", "zone": "home"},
        ]));
        let node = &nodes[0];
        for key in ["ssh", "endpoint", "note", "pubkey"] {
            assert!(node.get(key).is_none(), "{key}: {node}");
        }
        assert_eq!(
            json!([
                node["transport"],
                node["mode"],
                node["via"],
                node["state"],
                node["role"],
                node["zone"]
            ]),
            json!(["coord", "relay", [], "live", "peer", "home"])
        );
        assert_eq!(node["node_id"], "ab".repeat(32));
    }

    /// A server running `serve`'s loop with `regular` request slots and
    /// `streams` stream slots, `token` set. Returns its port.
    fn serving_slots(token: Option<&'static str>, regular: usize, streams: usize) -> u16 {
        serving_on(token, Slots::new(regular), Slots::new(streams))
    }

    /// A server with the read guard of `token` on these slots: its port.
    fn serving_on(token: Option<&'static str>, slots: Arc<Slots>, streams: Arc<Slots>) -> u16 {
        serving_past(token, slots, streams).0
    }

    /// As [`serving_on`], with tiny_http's own loopback address too: the
    /// one a process that goes past the listener connects to.
    fn serving_past(
        token: Option<&'static str>,
        slots: Arc<Slots>,
        streams: Arc<Slots>,
    ) -> (u16, std::net::SocketAddr) {
        let server = BoundServer::bind("127.0.0.1:0").expect("listen");
        let port = server.address().port();
        let past = server.past_the_door().expect("tiny_http's own address");
        let shared = Arc::new(Shared {
            web: std::env::temp_dir(),
            token: token.map(str::to_string),
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Ok(None),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        });
        std::thread::spawn(move || serve_requests(&server, &shared, &slots, &streams));
        (port, past)
    }

    /// One request sent to `to` as `head` (its request line and headers),
    /// with no body: the connection, kept open, and the answer's status
    /// and text as far as its head and `wanted` go.
    fn sent_past(
        to: std::net::SocketAddr,
        head: &str,
        wanted: &str,
    ) -> (std::net::TcpStream, u16, String) {
        use std::io::{Read, Write};
        let mut client = std::net::TcpStream::connect(to).expect("connect");
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        client
            .write_all(format!("{head}\r\n\r\n").as_bytes())
            .expect("send");
        let mut answer = String::new();
        let mut buffer = [0u8; 1024];
        while !answer.contains(wanted) {
            let read = client.read(&mut buffer).expect("an answer");
            assert!(read > 0, "ended before {wanted:?}: {answer}");
            answer.push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
        let status = answer
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        (client, status, answer)
    }

    const NOT_THROUGH: &str = "forbidden: not through this server's listener";

    /// Round 4: whose request it is comes before any admission. With no
    /// worker and no stream slot to give, every request through the
    /// listener is 503; one sent to tiny_http's own port is still 403,
    /// never 503, a stream's as any other.
    #[test]
    fn a_request_past_the_listener_is_403_even_with_every_slot_taken() {
        let streams = Slots::new(0);
        let (port, past) = serving_past(Some("secret"), Slots::new(0), Arc::clone(&streams));
        let (status, body) = raw_status(port, "/api/overview", "");
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("too many requests"), "{body}");
        let (status, body) = raw_status(port, "/api/stream", "");
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("too many streams"), "{body}");
        for path in ["/api/overview", "/api/stream", "/"] {
            let head = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close");
            let (_kept, status, answer) = sent_past(past, &head, NOT_THROUGH);
            assert_eq!(status, 403, "{path}: {answer}");
            assert!(!answer.contains("busy"), "{path}: {answer}");
        }
        assert_eq!(streams.taken.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    /// Round 4: a request past the listener takes no worker and no stream
    /// slot, and does not hold the receive loop. Two such requests each
    /// owe a body they never send (tiny_http reads a request's body out
    /// when it is answered, so whoever answers waits for it): both are 403
    /// at once, the one stream slot is never taken, and the one worker and
    /// the one stream slot still serve the requests that come through the
    /// listener.
    #[test]
    fn a_request_past_the_listener_takes_no_worker_and_no_stream_slot() {
        let streams = Slots::new(1);
        let (port, past) = serving_past(Some("secret"), Slots::new(1), Arc::clone(&streams));
        let owing = |path: &str| {
            let head = format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 65536");
            sent_past(past, &head, NOT_THROUGH)
        };
        let (regular, status, answer) = owing("/api/overview");
        assert_eq!(status, 403, "{answer}");
        let (stream, status, answer) = owing("/api/stream");
        assert_eq!(status, 403, "{answer}");
        // Both still owe their bodies, and hold nothing but their own
        // connections.
        assert_eq!(streams.taken.load(std::sync::atomic::Ordering::Acquire), 0);
        for _ in 0..3 {
            let (status, body) = raw_status(port, "/api/overview", "");
            assert_eq!(status, 401, "the one worker is free: {body}");
            let (status, body) = raw_status(port, "/api/stream", "");
            assert_eq!(status, 401, "the one stream slot is free: {body}");
        }
        drop((regular, stream));
    }

    /// A connection to `to` that sends a request owing a body of 64 KiB,
    /// and never sends it.
    fn owing_past(to: std::net::SocketAddr) -> std::net::TcpStream {
        use std::io::Write;
        let mut sender = std::net::TcpStream::connect(to).expect("connect");
        sender
            .write_all(b"POST /api/overview HTTP/1.1\r\nHost: x\r\nContent-Length: 65536\r\n\r\n")
            .expect("send");
        sender
    }

    /// Whether `sender` has been answered 403 by now (its read timeout).
    fn refused_by_now(sender: &mut std::net::TcpStream) -> bool {
        use std::io::Read;
        let mut answer = [0u8; 256];
        match sender.read(&mut answer) {
            Ok(0) => panic!("closed without an answer"),
            Ok(read) => {
                let answer = String::from_utf8_lossy(&answer[..read]);
                assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
                true
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                false
            }
            Err(error) => panic!("no answer: {error}"),
        }
    }

    /// Round 6: requests past the listener take at most `REFUSERS`
    /// threads, and handing one over never waits. Four times as many as
    /// there are threads each owe a body they never send: each is handed
    /// over at once, only `REFUSERS` of them are answered (a thread that
    /// answered one then waits for its body), and the rest are answered in
    /// turn, `REFUSERS` at a time, as the senders answered before close.
    #[test]
    fn requests_past_the_listener_take_a_bounded_number_of_threads() {
        use std::time::{Duration, Instant};
        let server = tiny_http::Server::http("127.0.0.1:0").expect("listen");
        let address = server.server_addr().to_ip().expect("an IP address");
        let mut refusals = super::Refusals::default();
        let mut waiting: Vec<std::net::TcpStream> = Vec::new();
        for _ in 0..super::REFUSERS * 4 {
            // One sender at a time: tiny_http gives each connection a task
            // of its pool, and connections that come all at once can leave
            // a task queued behind threads every one of which is held by a
            // body never sent, so its request would never be received.
            waiting.push(owing_past(address));
            let request = server.recv().expect("a request");
            let handed = Instant::now();
            refusals.refuse(request);
            assert!(
                handed.elapsed() < Duration::from_millis(500),
                "handing a request over waited {:?}",
                handed.elapsed()
            );
        }
        assert_eq!(refusals.started, super::REFUSERS);
        for sender in &waiting {
            sender
                .set_read_timeout(Some(Duration::from_millis(20)))
                .expect("timeout");
        }
        while !waiting.is_empty() {
            let due = super::REFUSERS.min(waiting.len());
            let mut answered = vec![false; waiting.len()];
            let until = Instant::now() + Duration::from_secs(5);
            while answered.iter().filter(|seen| **seen).count() < due {
                assert!(Instant::now() < until, "not {due} answered within 5 s");
                for (sender, seen) in waiting.iter_mut().zip(answered.iter_mut()) {
                    *seen = *seen || refused_by_now(sender);
                }
            }
            // A while longer: none more is answered while every thread
            // waits for a body.
            std::thread::sleep(Duration::from_millis(300));
            for (sender, seen) in waiting.iter_mut().zip(answered.iter_mut()) {
                *seen = *seen || refused_by_now(sender);
            }
            assert_eq!(
                answered.iter().filter(|seen| **seen).count(),
                due,
                "more answered at once than there are threads to answer"
            );
            // Those answered close, and their threads go on to the next.
            let mut answered = answered.into_iter();
            waiting.retain(|_| !answered.next().unwrap_or(false));
        }
        assert_eq!(refusals.started, super::REFUSERS);
    }

    /// Round 6: a flood of requests past the listener, more than there are
    /// threads to refuse them and each owing a body it never sends, never
    /// holds the receive loop: the requests that come through the
    /// listener are served all along.
    #[test]
    fn a_flood_past_the_listener_never_holds_the_receive_loop() {
        use std::time::{Duration, Instant};
        let (port, past) = serving_past(Some("secret"), Slots::new(1), Slots::new(1));
        let flood: Vec<_> = (0..super::REFUSERS * 4).map(|_| owing_past(past)).collect();
        // The receive loop has taken them all by now.
        std::thread::sleep(Duration::from_millis(300));
        for _ in 0..3 {
            let asked = Instant::now();
            let (status, body) = raw_status(port, "/api/overview", "");
            assert_eq!(status, 401, "served through the listener: {body}");
            assert!(
                asked.elapsed() < Duration::from_secs(2),
                "the receive loop was held for {:?}",
                asked.elapsed()
            );
        }
        drop(flood);
    }

    // --- PR #460 R4 required wire tests (work order WI-2/WI-3) -------------

    use std::time::{Duration, Instant};

    /// A ticket-POST wire server backed by the mock herdr UDS: the real
    /// front-door relay plus the real `serve_requests` worker pool, with the
    /// static bearer token `secret` and `agent_socket` pointing at the mock.
    /// The `BoundServer` moves into the serve thread exactly as in
    /// [`serving_past`]; the returned [`UdsScratch`] guard removes the socket
    /// directory when the caller drops it.
    fn ticket_mock_server() -> (
        u16,
        PathBuf,
        UdsScratch,
        std::thread::JoinHandle<()>,
        Arc<MockAgentServerState>,
    ) {
        let sock_dir = short_uds_sock_dir("r4-ticket");
        let mock_sock = sock_dir.join("hc.sock");
        let (mock_handle, mock_state) = spawn_mock_agent_uds(&mock_sock);
        let server = BoundServer::bind("127.0.0.1:0").expect("listen ticket server");
        let port = server.address().port();
        let shared = Arc::new(Shared {
            web: std::env::temp_dir(),
            token: Some("secret".to_string()),
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Ok(None),
            agent_socket: Some(mock_sock.clone()),
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        });
        let slots = Arc::new(Slots::new(4));
        let streams = Arc::new(Slots::new(4));
        std::thread::spawn(move || {
            let _ = serve_requests(&server, &shared, &slots, &streams);
        });
        (port, mock_sock, sock_dir, mock_handle, mock_state)
    }

    /// Read one complete HTTP/1.1 response (head + `Content-Length` body)
    /// from a buffered stream. Ticket and busy 503 responses carry an
    /// explicit Content-Length.
    fn read_one_http_response(
        reader: &mut std::io::BufReader<std::net::TcpStream>,
    ) -> (u16, String, Vec<u8>) {
        use std::io::{BufRead, Read};
        let mut head = Vec::new();
        let mut line = Vec::new();
        let mut status = 0u16;
        let mut content_length = None;
        loop {
            line.clear();
            let n = reader
                .read_until(b'\n', &mut line)
                .expect("read response head line");
            assert!(n > 0, "EOF while reading response head");
            head.extend_from_slice(&line);
            if line.as_slice() == b"\r\n" || line.as_slice() == b"\n" {
                break;
            }
            let text = String::from_utf8_lossy(&line);
            if status == 0 {
                status = text
                    .split_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(0);
            }
            let lower = text.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("content-length:") {
                content_length = rest.trim().parse().ok();
            }
        }
        let body_len = content_length.expect("response carries Content-Length");
        let mut body = vec![0u8; body_len];
        reader.read_exact(&mut body).expect("read response body");
        (status, String::from_utf8_lossy(&head).into_owned(), body)
    }

    /// Read until the peer closes, with a 200 ms socket read timeout so a
    /// stalled peer is retried until the outer `timeout` deadline. Panics
    /// with the bytes collected so far on timeout.
    fn read_to_eof_within(client: &mut std::net::TcpStream, timeout: Duration) -> Vec<u8> {
        use std::io::Read;
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("set read timeout");
        let deadline = Instant::now() + timeout;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            assert!(
                Instant::now() < deadline,
                "read_to_eof timed out after {timeout:?}; {} bytes: {}",
                out.len(),
                String::from_utf8_lossy(&out[..out.len().min(400)])
            );
            match client.read(&mut buf) {
                Ok(0) => return out,
                Ok(read) => out.extend_from_slice(&buf[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => panic!("read to eof failed: {error}; {} bytes", out.len()),
            }
        }
    }

    /// R5 required test (P1-6 contract tightening): three ticket POSTs using
    /// Content-Length bodies only — a tiny `{}` object, a JSON object padded
    /// to exactly the 4096 cap, and a bodyless `Content-Length: 0` — reuse
    /// ONE keep-alive TCP connection through the front-door relay and its
    /// `ClientFraming` automaton; each gets a 200 ticket with
    /// `Cache-Control: no-store`, no `Connection: close`, and the three
    /// tickets are distinct. Since the native-interactive upgrade (#558) the
    /// ticket body is a strict optional `{"mode": "observe"|"interactive"}`
    /// object: malformed bodies are a terminal 400 (covered by the
    /// `parse_ticket_mode_body` unit tests), so the framing cases here use
    /// contract-valid bodies. A `Transfer-Encoding` request on this route is
    /// now a terminal 411 (see
    /// `ticket_transfer_encoding_gets_terminal_411_and_closes_wire`), so
    /// chunked reuse is no longer part of the keep-alive contract.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn ticket_cl_only_bodies_reuse_one_keep_alive_connection_with_distinct_tickets() {
        use std::fmt::Write as _;
        use std::io::Write as _;
        let (port, mock_sock, _sock_dir, mock_handle, _mock_state) = ticket_mock_server();
        let mut client = std::io::BufReader::new(
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect ticket client"),
        );
        client
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("timeout");
        let origin = format!("http://127.0.0.1:{port}");
        let base = format!(
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: {origin}\r\n\
             Authorization: Bearer secret\r\n"
        );

        // Request 1: a tiny valid JSON object (the optional mode defaults to
        // observe), with a two-byte Content-Length.
        let mut req1 = base.clone();
        req1.push_str("Content-Length: 2\r\n\r\n{}");
        client
            .get_mut()
            .write_all(req1.as_bytes())
            .expect("write ticket request 1");
        let (status1, head1, body1) = read_one_http_response(&mut client);
        assert_eq!(status1, 200, "req1 head: {head1} body: {body1:?}");
        let json1: serde_json::Value = serde_json::from_slice(&body1).expect("ticket json 1");
        let ticket1 = json1["ticket"].as_str().expect("ticket 1").to_owned();
        assert!(ticket1.len() >= 16, "ticket too short: {ticket1}");
        assert_eq!(json1["mode"], "observe");
        assert_eq!(json1["protocol"], "spawn-attach-ticket");
        let lower1 = head1.to_ascii_lowercase();
        assert!(lower1.contains("cache-control: no-store"), "{head1}");
        assert!(!lower1.contains("connection: close"), "{head1}");

        // Request 2: a contract-valid JSON object padded with whitespace to
        // Content-Length exactly at the 4096 ticket body cap
        // (`attach::TICKET_BODY_LIMIT`).
        let mut body2 = br#"{"mode":"observe"}"#.to_vec();
        body2.extend(std::iter::repeat_n(b' ', 4096 - body2.len()));
        assert_eq!(body2.len(), 4096);
        let mut req2 = base.clone();
        let _ = write!(req2, "Content-Length: {}\r\n\r\n", body2.len());
        req2.push_str(&String::from_utf8_lossy(&body2));
        client
            .get_mut()
            .write_all(req2.as_bytes())
            .expect("write ticket request 2");
        let (status2, head2, body2_response) = read_one_http_response(&mut client);
        assert_eq!(status2, 200, "req2 head: {head2} body: {body2_response:?}");
        let json2: serde_json::Value =
            serde_json::from_slice(&body2_response).expect("ticket json 2");
        let ticket2 = json2["ticket"].as_str().expect("ticket 2").to_owned();
        assert_ne!(ticket2, ticket1);
        assert_eq!(json2["mode"], "observe");
        let lower2 = head2.to_ascii_lowercase();
        assert!(lower2.contains("cache-control: no-store"), "{head2}");
        assert!(!lower2.contains("connection: close"), "{head2}");

        // Request 3: bodyless `Content-Length: 0`; the route skips the body
        // read and still mints a ticket on the same keep-alive connection.
        let mut req3 = base;
        req3.push_str("Content-Length: 0\r\n\r\n");
        client
            .get_mut()
            .write_all(req3.as_bytes())
            .expect("write ticket request 3");
        let (status3, head3, body3) = read_one_http_response(&mut client);
        assert_eq!(status3, 200, "req3 head: {head3} body: {body3:?}");
        let json3: serde_json::Value = serde_json::from_slice(&body3).expect("ticket json 3");
        let ticket3 = json3["ticket"].as_str().expect("ticket 3").to_owned();
        assert_ne!(ticket3, ticket1);
        assert_ne!(ticket3, ticket2);
        assert_eq!(json3["mode"], "observe");
        assert_eq!(json3["protocol"], "spawn-attach-ticket");
        let lower3 = head3.to_ascii_lowercase();
        assert!(lower3.contains("cache-control: no-store"), "{head3}");
        assert!(!lower3.contains("connection: close"), "{head3}");

        drop(client);
        stop_mock_agent_uds(&mock_sock);
        let _ = mock_handle.join();
    }

    /// R5 required test (P1-6; Seed QA R5 calibration for t02 case3 / t16):
    /// a ticket POST carrying ANY `Transfer-Encoding` header — here a
    /// well-formed chunked body (one 0x2000 = 8192-byte chunk plus the
    /// terminating zero chunk) followed by a pipelined second request — is
    /// rejected fail-closed with a terminal **411 Length Required** before
    /// any chunked decoder is engaged. The wire carries the byte-exact JSON
    /// error `ticket request does not accept Transfer-Encoding; send
    /// Content-Length`, a literal `Connection: close`, the 45-byte close
    /// sentinel is stripped by the relay (no NUL / `spawn-close:` marker),
    /// exactly one response reaches the client, and the end is clean. Ten
    /// fresh-connection rounds pin the FSM ordering; the gate repeats the
    /// targeted suite under `--test-threads=1`.
    #[test]
    fn ticket_transfer_encoding_gets_terminal_411_and_closes_wire() {
        use std::io::Write as _;
        const TE_MESSAGE: &str =
            "ticket request does not accept Transfer-Encoding; send Content-Length";
        let expected_body = serde_json::to_vec(&serde_json::json!({ "error": TE_MESSAGE }))
            .expect("encode expected 411 JSON body");
        let (port, _past) = serving_past(Some("secret"), Slots::new(4), Slots::new(4));
        for round in 0..10u32 {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", port))
                .unwrap_or_else(|error| panic!("round {round}: connect: {error}"));
            let origin = format!("http://127.0.0.1:{port}");
            let mut buf = format!(
                "POST /api/agents/t1/attach-ticket HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\n\
                 Origin: {origin}\r\n\
                 Authorization: Bearer secret\r\n\
                 Transfer-Encoding: chunked\r\n\
                 \r\n\
                 2000\r\n"
            )
            .into_bytes();
            // Chunk size 0x2000 = 8192 payload bytes: a syntactically valid
            // chunked body that the relay automaton forwards and the ticket
            // route now refuses on the TE header alone.
            buf.extend_from_slice(&[b'x'; 8192]);
            buf.extend_from_slice(b"\r\n0\r\n\r\n");
            // Pipelined second request: the relay's terminal teardown and
            // SentinelFilter/Drain must keep its answer off this wire.
            buf.extend_from_slice(
                format!(
                    "GET /api/overview HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Authorization: Bearer secret\r\n\
                     Connection: close\r\n\
                     \r\n"
                )
                .as_bytes(),
            );
            // The buffer is small enough for loopback; a write failure here
            // still leaves the read assertions to report the wire state.
            let _ = client.write_all(&buf);
            let bytes = read_to_eof_within(&mut client, Duration::from_secs(15));
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.starts_with("HTTP/1.1 411 Length Required"),
                "round {round}: unexpected wire start: {}",
                text.chars().take(300).collect::<String>()
            );
            let sep = bytes
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .unwrap_or_else(|| panic!("round {round}: no head/body separator: {text}"));
            let head_lower = String::from_utf8_lossy(&bytes[..sep]).to_ascii_lowercase();
            assert!(
                head_lower.contains("connection: close"),
                "round {round}: missing literal close header: {head_lower}"
            );
            assert!(
                head_lower.contains("content-type: application/json; charset=utf-8"),
                "round {round}: missing JSON content type: {head_lower}"
            );
            // Byte-exact JSON error body (the route emits
            // `json!({"error": message})` through the terminal raw writer).
            let body = &bytes[sep + 4..];
            assert_eq!(
                body,
                expected_body.as_slice(),
                "round {round}: 411 body mismatch: {}",
                String::from_utf8_lossy(body)
            );
            let parsed: serde_json::Value = serde_json::from_slice(body).expect("411 body is JSON");
            assert_eq!(parsed["error"].as_str(), Some(TE_MESSAGE));
            assert!(
                !bytes.contains(&0u8),
                "round {round}: close sentinel NUL leaked to the client"
            );
            assert!(
                !text.contains("spawn-close:"),
                "round {round}: close sentinel marker leaked to the client"
            );
            assert_eq!(
                text.matches("HTTP/1.1 ").count(),
                1,
                "round {round}: a pipelined second response reached the wire: {text}"
            );
        }
    }

    /// R6 P1-2 (Codex R5 P1): a ticket POST carrying `Connection: upgrade`
    /// (the shape that makes tiny_http select its raw source reader,
    /// request.rs:175-189) is refused with a terminal raw 400 BEFORE any body
    /// read — the ticket route never upgrades. Driven through the real
    /// front-door relay like the R5 TE→411 contract test, including a
    /// pipelined second request whose answer must be suppressed by the
    /// sentinel teardown.
    #[test]
    fn ticket_r6_connection_upgrade_gets_terminal_400_and_closes_wire() {
        use std::io::Write as _;
        const UPGRADE_MESSAGE: &str = "ticket request does not accept Connection: upgrade";
        let expected_body = serde_json::to_vec(&serde_json::json!({ "error": UPGRADE_MESSAGE }))
            .expect("encode expected 400 JSON body");
        let (port, _past) = serving_past(Some("secret"), Slots::new(4), Slots::new(4));
        for round in 0..8u32 {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", port))
                .unwrap_or_else(|error| panic!("round {round}: connect: {error}"));
            let origin = format!("http://127.0.0.1:{port}");
            let mut buf = format!(
                "POST /api/agents/t1/attach-ticket HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\n\
                 Origin: {origin}\r\n\
                 Authorization: Bearer secret\r\n\
                 Connection: upgrade\r\n\
                 Upgrade: websocket\r\n\
                 Sec-WebSocket-Version: 13\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Content-Length: 0\r\n\
                 \r\n"
            )
            .into_bytes();
            // A body that must NEVER be read by the ticket route (the guard
            // fires first); it is valid CL:0 anyway, but the pipelined
            // request below proves the relay/handler ordering.
            buf.extend_from_slice(
                format!(
                    "GET /api/overview HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Authorization: Bearer secret\r\n\
                     Connection: close\r\n\
                     \r\n"
                )
                .as_bytes(),
            );
            let _ = client.write_all(&buf);
            let bytes = read_to_eof_within(&mut client, Duration::from_secs(15));
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                text.starts_with("HTTP/1.1 400 Bad Request"),
                "round {round}: unexpected wire start: {}",
                text.chars().take(300).collect::<String>()
            );
            let sep = bytes
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .unwrap_or_else(|| panic!("round {round}: no head/body separator: {text}"));
            let head_lower = String::from_utf8_lossy(&bytes[..sep]).to_ascii_lowercase();
            assert!(
                head_lower.contains("connection: close"),
                "round {round}: missing literal close header: {head_lower}"
            );
            assert!(
                head_lower.contains("content-type: application/json; charset=utf-8"),
                "round {round}: missing JSON content type: {head_lower}"
            );
            let body = &bytes[sep + 4..];
            assert_eq!(
                body,
                expected_body.as_slice(),
                "round {round}: 400 body mismatch: {}",
                String::from_utf8_lossy(body)
            );
            let parsed: serde_json::Value = serde_json::from_slice(body).expect("400 body is JSON");
            assert_eq!(parsed["error"].as_str(), Some(UPGRADE_MESSAGE));
            assert!(
                !bytes.contains(&0u8),
                "round {round}: close sentinel NUL leaked to the client"
            );
            assert!(
                !text.contains("spawn-close:"),
                "round {round}: close sentinel marker leaked to the client"
            );
            assert_eq!(
                text.matches("HTTP/1.1 ").count(),
                1,
                "round {round}: a pipelined second response reached the wire: {text}"
            );
        }
    }

    /// R5 P1-5: [`super::request_has_lazy_body`] must mirror tiny_http 0.12's
    /// reader selection (`Request::new_request`) because the raw terminal
    /// close path (literal `Connection: close` + sentinel FSM) is only safe
    /// to take for requests whose body is still lazy; already-buffered bodies
    /// get an ordinary keep-alive response. Each shape is driven through the
    /// real front-door relay so the predicate sees the same parsed
    /// [`tiny_http::Request`] the receive loop dispatches.
    #[test]
    fn request_has_lazy_body_mirrors_tiny_http_reader_selection() {
        use std::io::Write as _;
        struct Case {
            label: &'static str,
            raw: &'static [u8],
            lazy: bool,
        }
        // `raw` is a complete request (headers + body where declared). The
        // chunked case uses a valid terminating frame so the relay framing
        // automaton forwards it.
        let cases: &[Case] = &[
            Case {
                label: "GET without a body",
                raw: b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
                lazy: false,
            },
            Case {
                label: "POST Content-Length: 0",
                raw: b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                lazy: false,
            },
            Case {
                label: "POST Content-Length: 1 buffered Cursor",
                raw: b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx",
                lazy: false,
            },
            Case {
                label: "POST Content-Length: 1024 at the Cursor boundary",
                raw: concat!(
                    "POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 1024\r\n",
                    "Connection: close\r\n\r\n"
                )
                .as_bytes(),
                lazy: false,
            },
            Case {
                label: "POST Content-Length: 1025 uses the bounded EqualReader",
                raw: concat!(
                    "POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 1025\r\n",
                    "Connection: close\r\n\r\n"
                )
                .as_bytes(),
                lazy: true,
            },
            Case {
                label: "small Content-Length with Expect: 100-continue stays lazy",
                raw: b"POST /t HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nExpect: 100-continue\r\nConnection: close\r\n\r\nx",
                lazy: true,
            },
            Case {
                label: "any Transfer-Encoding selects the chunked decoder",
                raw: b"POST /t HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n1\r\nx\r\n0\r\n\r\n",
                lazy: true,
            },
            Case {
                label: "R6 Connection: upgrade selects the raw reader before Content-Length: 0",
                raw: b"GET /t HTTP/1.1\r\nHost: x\r\nConnection: upgrade\r\nUpgrade: websocket\r\nContent-Length: 0\r\n\r\n",
                lazy: true,
            },
            Case {
                label: "R6 first Connection carrying an upgrade token with a small CL stays lazy",
                raw: b"POST /t HTTP/1.1\r\nHost: x\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nContent-Length: 1\r\n\r\nx",
                lazy: true,
            },
            Case {
                label: "R6 a non-upgrade Connection with a small buffered CL is not lazy",
                raw: b"POST /t HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\nContent-Length: 1\r\n\r\nx",
                lazy: false,
            },
        ];
        for case in cases {
            // The 1024/1025 cases need their declared body bytes appended.
            let mut raw = case.raw.to_vec();
            if case.label.contains("1024 at the Cursor boundary") {
                raw.extend(std::iter::repeat_n(b'a', 1024));
            } else if case.label.contains("1025 uses the bounded EqualReader") {
                raw.extend(std::iter::repeat_n(b'a', 1025));
            }
            let server = BoundServer::bind("127.0.0.1:0").expect("bind predicate server");
            let mut client =
                std::net::TcpStream::connect(server.address()).expect("connect predicate client");
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            client.write_all(&raw).expect("write predicate request");
            let request = server
                .recv_timeout(Duration::from_secs(10))
                .expect("recv predicate request")
                .unwrap_or_else(|| panic!("{}: relay forwarded no request", case.label));
            let verdict = super::request_has_lazy_body(&request);
            assert_eq!(
                verdict, case.lazy,
                "request_has_lazy_body mismatch for {}",
                case.label
            );
            let _ = request.respond(tiny_http::Response::from_string("ok"));
        }
    }

    /// R4 required test 4: a ticket POST declaring `Content-Length: 65536`
    /// with headers only (no body bytes) is refused immediately with the
    /// terminal 413 wire contract — literal `Connection: close`, sentinel
    /// stripped, exactly one response, clean EOF.
    #[test]
    fn ticket_declared_oversize_headers_only_gets_immediate_terminal_413() {
        use std::io::Write as _;
        let (port, _past) = serving_past(Some("secret"), Slots::new(4), Slots::new(4));
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let request = format!(
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Origin: http://127.0.0.1:{port}\r\n\
             Authorization: Bearer secret\r\n\
             Content-Length: 65536\r\n\
             \r\n"
        );
        client
            .write_all(request.as_bytes())
            .expect("write headers-only oversize request");
        let bytes = read_to_eof_within(&mut client, Duration::from_secs(15));
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.starts_with("HTTP/1.1 413 Payload Too Large"),
            "unexpected wire: {}",
            text.chars().take(300).collect::<String>()
        );
        let head_end = text.find("\r\n\r\n").map_or(text.len(), |index| index + 4);
        let head_lower = text[..head_end].to_ascii_lowercase();
        assert!(head_lower.contains("connection: close"), "{head_lower}");
        assert!(text.contains("ticket request body is too large"), "{text}");
        assert!(!bytes.contains(&0u8), "sentinel NUL leaked");
        assert!(!text.contains("spawn-close:"), "sentinel marker leaked");
        assert_eq!(
            text.matches("HTTP/1.1 ").count(),
            1,
            "more than one response on the wire: {text}"
        );
    }

    /// R4 required test 5: the bounded [`super::BusyRefusals`] queue holds
    /// exactly [`super::MAX_BUSY_QUEUE`] real relayed CL:0 items with no
    /// drain thread started (`started == 0`); the 65th item through the real
    /// `refuse` hits the cap and its client is severed (RST/EOF) while the
    /// queue stays at 64 and no worker spawns; a manual `answer_all` drain
    /// answers all 64 with the exact Queue 503 message; and a separate
    /// strict [`super::Refusals`] pool answers a request that reached
    /// tiny_http's own port directly with 403 `NOT_THROUGH`, proving the
    /// 403 and 503 pools are isolated.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn busy_refusals_cap_shed_severs_drains_and_refusals_pool_is_isolated() {
        use std::io::{Read as _, Write as _};
        let server = BoundServer::bind("127.0.0.1:0").expect("listen busy test server");
        let port = server.address().port();
        let past = server
            .past_the_door()
            .expect("tiny_http own address for the past-door client");
        let shared = Arc::new(Shared {
            web: std::env::temp_dir(),
            token: Some("secret".to_string()),
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Ok(None),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        });
        let peers = Arc::clone(&shared.peers);
        let mut busy = super::BusyRefusals::default();

        // 64 real relayed CL:0 POSTs, each recv'd from tiny_http and mapped
        // to its relay peer, pushed straight into the busy queue (bypassing
        // refuse() so no drain worker is started).
        let mut clients: Vec<std::io::BufReader<std::net::TcpStream>> =
            Vec::with_capacity(super::MAX_BUSY_QUEUE);
        for i in 0..super::MAX_BUSY_QUEUE {
            let mut client = std::io::BufReader::new(
                std::net::TcpStream::connect(("127.0.0.1", port))
                    .unwrap_or_else(|error| panic!("connect queued {i}: {error}")),
            );
            client
                .get_mut()
                .write_all(
                    format!(
                        "POST /api/busy-probe-{i} HTTP/1.1\r\n\
                         Host: 127.0.0.1:{port}\r\n\
                         Content-Length: 0\r\n\
                         \r\n"
                    )
                    .as_bytes(),
                )
                .expect("write queued busy request");
            let request = server.recv().expect("recv queued busy request");
            let client_handle = peers
                .client(&request)
                .unwrap_or_else(|| panic!("queued request {i} has a registered relay peer"));
            // R8 P2-4/R9 P2-3: each directly queued item carries its
            // connection's in-flight guard inside a GuardedRequest exactly as
            // the receive loop would attach one.
            let in_flight_guard = busy.in_flight.enter(client_handle.abort.connection_id());
            busy.queue
                .state
                .lock()
                .unwrap()
                .waiting
                .push_back(super::BusyItem {
                    guarded: super::GuardedRequest {
                        request,
                        _in_flight: in_flight_guard,
                    },
                    reply: super::BusyReply::Queue,
                    abort: client_handle.abort.clone(),
                });
            clients.push(client);
        }
        assert_eq!(
            busy.queue.state.lock().unwrap().waiting.len(),
            super::MAX_BUSY_QUEUE
        );
        assert_eq!(busy.started, 0, "direct queue fill starts no drain worker");

        // The 65th request through the real refuse() takes the cap branch:
        // its connection is shed within the 50 ms abort wait.
        let mut shed =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect cap-shed client");
        shed.set_read_timeout(Some(Duration::from_millis(200)))
            .expect("shed read timeout");
        shed.write_all(
            format!(
                "POST /api/busy-shed HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\n\
                 Content-Length: 0\r\n\
                 \r\n"
            )
            .as_bytes(),
        )
        .expect("write cap-shed request");
        let shed_request = server.recv().expect("recv cap-shed request");
        let shed_peer = peers
            .client(&shed_request)
            .expect("cap-shed request has a relay peer");
        busy.refuse(super::BusyRequest {
            request: shed_request,
            reply: super::BusyReply::Queue,
            abort: shed_peer.abort.clone(),
        });
        assert_eq!(
            busy.queue.state.lock().unwrap().waiting.len(),
            super::MAX_BUSY_QUEUE,
            "cap shed must not grow the queue"
        );
        assert_eq!(busy.started, 0, "cap shed spawns no drain worker");

        // The shed client observes the kernel RST (or a clean EOF in a
        // scheduling-tolerant run) and never receives a 503.
        let shed_deadline = Instant::now() + Duration::from_secs(5);
        let mut shed_gone = false;
        let mut shed_buf = [0u8; 64];
        while Instant::now() < shed_deadline {
            match shed.read(&mut shed_buf) {
                Ok(0) => {
                    shed_gone = true;
                    break;
                }
                Ok(n) => panic!(
                    "cap-shed client received {n} response bytes instead of a reset: {:?}",
                    &shed_buf[..n]
                ),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => {
                    assert!(
                        matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::ConnectionAborted
                        ),
                        "cap-shed client error: {error}"
                    );
                    shed_gone = true;
                    break;
                }
            }
        }
        assert!(shed_gone, "the cap-shed client was never severed");

        // Drain the 64 queued items through the real answer_all loop.
        let drain_queue = Arc::clone(&busy.queue);
        let drain = std::thread::spawn(move || drain_queue.answer_all());
        for (i, reader) in clients.iter_mut().enumerate() {
            reader
                .get_mut()
                .set_read_timeout(Some(Duration::from_secs(20)))
                .expect("drain read timeout");
            let (status, head, body) = read_one_http_response(reader);
            assert_eq!(status, 503, "queued item {i} status: {head}");
            let json: serde_json::Value = serde_json::from_slice(&body).expect("busy 503 json");
            assert_eq!(
                json["error"], "busy: too many requests at once",
                "queued item {i} body: {body:?}"
            );
            assert!(
                !head.to_ascii_lowercase().contains("too many streams"),
                "Queue class must not carry a stream message: {head}"
            );
        }
        {
            let mut state = busy.queue.state.lock().unwrap();
            state.closed = true;
            busy.queue.cond.notify_all();
        }
        drain.join().expect("busy answer_all drain thread joined");
        assert!(busy.queue.state.lock().unwrap().waiting.is_empty());
        assert_eq!(busy.started, 0);

        // Isolation: a direct-to-tiny_http request (past the relay) has no
        // peer table entry and is answered strictly 403 by a Refusals pool.
        let mut past_client = std::net::TcpStream::connect(past).expect("connect past-door client");
        past_client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("past client timeout");
        past_client
            .write_all(b"GET /api/overview HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .expect("write past-door request");
        let past_request = server.recv().expect("recv past-door request");
        assert!(
            peers.client(&past_request).is_none(),
            "a direct tiny_http request has no relay peer"
        );
        let mut refusals = super::Refusals::default();
        refusals.refuse(past_request);
        let past_bytes = read_to_eof_within(&mut past_client, Duration::from_secs(10));
        let past_text = String::from_utf8_lossy(&past_bytes);
        assert!(
            past_text.starts_with("HTTP/1.1 403"),
            "past-door answer: {past_text}"
        );
        assert!(
            past_text.contains(NOT_THROUGH),
            "past-door body: {past_text}"
        );
        assert!(
            !past_text.contains("busy"),
            "403 pool must not emit a busy body: {past_text}"
        );
        assert!(busy.queue.state.lock().unwrap().waiting.is_empty());

        drop(clients);
        drop(shed);
        drop(past_client);
    }

    /// R8 P2-4 (Codex R7 P2 finding): a refusal for a request pipelined
    /// behind an already in-flight request on the SAME front connection must
    /// be shed O(1) — the per-connection tracker sees the held count and
    /// `refuse` severs within 50 ms and drops the writer, all under the
    /// 200 ms tooth, with no queue item and no busy worker. A refusal on a
    /// fresh idle connection (B) is still queued and answered with the exact
    /// Queue 503 promptly, and its tracker count returns to 0 after the
    /// answer; the held A1 guard keeps A's count at 1 until released.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r8_busy_refusal_pipelined_in_flight_connection_sheds_fast_other_conn_gets_503() {
        use std::io::{Read as _, Write as _};
        let server = BoundServer::bind("127.0.0.1:0").expect("listen pipelined busy test server");
        let port = server.address().port();
        let shared = Arc::new(Shared {
            web: std::env::temp_dir(),
            token: Some("secret".to_string()),
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Ok(None),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        });
        let peers = Arc::clone(&shared.peers);
        let mut busy = super::BusyRefusals::default();

        // One front connection carrying TWO pipelined CL:0 requests: A1 is
        // held in flight by the test (standing in for a serve worker blocked
        // well past CLOSE_GRACE), A2 is the overload refusal.
        let mut held_conn =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect pipelined conn A");
        held_conn
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("held conn read timeout");
        let pipelined = format!(
            "POST /api/r8-pipe-a1 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Content-Length: 0\r\n\
             \r\n\
             POST /api/r8-pipe-a2 HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Content-Length: 0\r\n\
             \r\n"
        );
        held_conn
            .write_all(pipelined.as_bytes())
            .expect("write pipelined A1+A2");

        let held_request = server.recv().expect("recv A1");
        let held_peer = peers
            .client(&held_request)
            .expect("A1 has a registered relay peer");
        let held_relay_id = held_peer.abort.connection_id();
        let pipelined_request = server.recv().expect("recv A2 pipelined behind A1");
        let pipelined_peer = peers
            .client(&pipelined_request)
            .expect("A2 has a registered relay peer");
        assert_eq!(
            pipelined_peer.abort.connection_id(),
            held_relay_id,
            "pipelined requests on one front connection share the relay connection id"
        );

        // Hold A1's in-flight guard (the GuardedRequest a serve worker owns)
        // for > 2 s before A2 is refused, reproducing the slow-held scenario.
        let held_guard = busy.in_flight.enter(held_relay_id);
        assert_eq!(busy.in_flight.count(held_relay_id), 1);
        std::thread::sleep(Duration::from_millis(2100));

        // A2 reaches the busy refusal path while its connection is not idle:
        // the raw wrapper attaches A2's own guard (count 2 with A1's held
        // guard), `refuse_guarded` sees `count > 1` and sheds synchronously
        // through the bundle's `handle` (R9 P2-3/P1-2).
        let shed_start = Instant::now();
        busy.refuse(super::BusyRequest {
            request: pipelined_request,
            reply: super::BusyReply::Queue,
            abort: pipelined_peer.abort.clone(),
        });
        let shed_elapsed = shed_start.elapsed();
        assert!(
            shed_elapsed < Duration::from_millis(200),
            "in-flight pipelined refusal must shed in <200 ms even with A1 held >2 s; \
             took {shed_elapsed:?}"
        );
        assert_eq!(
            busy.queue.state.lock().unwrap().waiting.len(),
            0,
            "the in-flight connection's refusal is shed, never queued"
        );
        assert_eq!(busy.started, 0, "the shed path spawns no busy worker");
        assert_eq!(
            busy.in_flight.count(held_relay_id),
            1,
            "A2's bundled guard is consumed by the inline shed; only A1's held count remains"
        );

        // The shared front connection is reset by A2's shed abort.
        let mut shed_buf = [0u8; 64];
        let shed_deadline = Instant::now() + Duration::from_secs(5);
        let mut held_gone = false;
        while Instant::now() < shed_deadline {
            match held_conn.read(&mut shed_buf) {
                Ok(0) => {
                    held_gone = true;
                    break;
                }
                Ok(n) => panic!(
                    "conn A received {n} bytes after the shed instead of a reset: {:?}",
                    &shed_buf[..n]
                ),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => {
                    assert!(
                        matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::ConnectionAborted
                        ),
                        "conn A shed error: {error}"
                    );
                    held_gone = true;
                    break;
                }
            }
        }
        assert!(held_gone, "the pipelined in-flight connection was severed");

        // Conn B is a fresh idle connection: its refusal is enqueued and a
        // busy worker answers the exact Queue 503 promptly.
        let mut fresh_conn = std::io::BufReader::new(
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect fresh conn B"),
        );
        fresh_conn
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("fresh conn read timeout");
        fresh_conn
            .get_mut()
            .write_all(
                format!(
                    "POST /api/r8-pipe-b1 HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Content-Length: 0\r\n\
                     \r\n"
                )
                .as_bytes(),
            )
            .expect("write B1");
        let fresh_request = server.recv().expect("recv B1");
        let fresh_peer = peers
            .client(&fresh_request)
            .expect("B1 has a registered relay peer");
        let fresh_relay_id = fresh_peer.abort.connection_id();
        assert_ne!(
            fresh_relay_id, held_relay_id,
            "conn B is a distinct relay connection"
        );

        let answer_start = Instant::now();
        // R9 P2-4 (Fix 5): build B1's bundle explicitly and assert the exact
        // one-count accounting on the test thread BEFORE handing it to
        // `refuse_guarded`, which wakes the live serve-busy worker. A
        // count==1 assertion after the call would race that worker, which may
        // already have written B1's 503 and dropped the guard.
        let b1_guarded = super::GuardedRequest {
            request: fresh_request,
            _in_flight: busy.in_flight.enter(fresh_relay_id),
        };
        assert_eq!(
            busy.in_flight.count(fresh_relay_id),
            1,
            "the un-woken B1 bundle holds exactly one in-flight count"
        );
        busy.refuse_guarded(
            b1_guarded,
            super::BusyReply::Queue,
            fresh_peer.abort.clone(),
        );
        assert_eq!(busy.started, 1, "the idle refusal starts one busy worker");

        let (status, head, body) = read_one_http_response(&mut fresh_conn);
        assert_eq!(status, 503, "B1 gets a prompt 503: {head}");
        let json: serde_json::Value = serde_json::from_slice(&body).expect("busy 503 json");
        assert_eq!(
            json["error"], "busy: too many requests at once",
            "B1 body: {body:?}"
        );
        assert!(
            answer_start.elapsed() < Duration::from_secs(5),
            "B1's 503 must not wait behind the shed A path"
        );

        // The answer consumed the item and its guard: B's count returns to 0
        // once the busy worker drops the BusyItem.
        let count_deadline = Instant::now() + Duration::from_secs(5);
        while busy.in_flight.count(fresh_relay_id) != 0 && Instant::now() < count_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            busy.in_flight.count(fresh_relay_id),
            0,
            "B's in-flight count returns to 0 after the 503 is answered"
        );
        assert!(
            busy.queue.state.lock().unwrap().waiting.is_empty(),
            "the B item was drained"
        );

        // Release A1's simulated hold and verify its tracker entry drains.
        drop(held_guard);
        let held_count_deadline = Instant::now() + Duration::from_secs(5);
        while busy.in_flight.count(held_relay_id) != 0 && Instant::now() < held_count_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            busy.in_flight.count(held_relay_id),
            0,
            "A's count drains when A1's guard is released"
        );

        // R9 P2-4 (Fix 5): a deterministic count==1 tooth on a bundle that is
        // NEVER queued or handed to a worker — a fresh conn C request held by
        // the test thread. No background worker can race this count; releasing
        // the bundle through `handle` drains C back to 0.
        let mut c_conn = std::net::TcpStream::connect(("127.0.0.1", port))
            .expect("connect deterministic held-bundle conn C");
        c_conn
            .write_all(
                format!(
                    "POST /api/r8-pipe-c1 HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Content-Length: 0\r\n\
                     \r\n"
                )
                .as_bytes(),
            )
            .expect("write C1");
        let c_request = server.recv().expect("recv C1");
        let c_peer = peers
            .client(&c_request)
            .expect("C1 has a registered relay peer");
        let c_id = c_peer.abort.connection_id();
        let c_guarded = super::GuardedRequest {
            request: c_request,
            _in_flight: busy.in_flight.enter(c_id),
        };
        assert_eq!(
            busy.in_flight.count(c_id),
            1,
            "an un-woken held GuardedRequest counts exactly one"
        );
        c_guarded.handle(|request| drop(request.into_writer()));
        assert_eq!(
            busy.in_flight.count(c_id),
            0,
            "releasing the held bundle through handle drains C"
        );
        drop(c_conn);

        // A1 was never answered; extract and drop its tiny_http writer O(1)
        // (the same non-blocking cleanup the shed path uses) rather than
        // running Request's synthesized-error drop on the torn bridge.
        drop(held_request.into_writer());
        drop(held_conn);
        drop(fresh_conn);
    }

    /// R9 P1-2 (Codex R8 P1-2): a lazy `Content-Length: 4096` request whose
    /// body never arrives makes tiny_http's `EqualReader::drop` drain block
    /// while the bridge stays open. `BusyRefusals::shed` must return in well
    /// under 150 ms on the caller thread (the bounded 50 ms abort wait plus a
    /// reaper handoff), move the blocking writer cleanup onto the dedicated
    /// `"serve-shed"` thread while the bundle's count stays at 1, and drain
    /// the bundle to count 0 once the live relay aborts the connection and
    /// shuts the bridge write side (giving the blocked EqualReader EOF).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r9_busy_refusal_lazy_body_shed_reaper_returns_fast_and_drains() {
        use std::io::Write as _;
        const FAKE_CONN_ID: u64 = 9_001_001;
        let server = BoundServer::bind("127.0.0.1:0").expect("listen lazy-shed test server");
        let port = server.address().port();
        let peers = server.peers();
        let mut busy = super::BusyRefusals::default();

        // A headers-only lazy request: CL 4096 (> 1024) selects EqualReader;
        // no body bytes are sent and the front client stays open, so the
        // relay keeps the bridge to tiny_http open and the EqualReader drop
        // would block in its drain loop.
        let mut lazy_client =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect lazy shed client");
        lazy_client.set_nodelay(true).expect("lazy client nodelay");
        lazy_client
            .write_all(
                format!(
                    "POST /api/r9-lazy-shed HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Content-Length: 4096\r\n\
                     \r\n"
                )
                .as_bytes(),
            )
            .expect("write lazy headers only");
        let lazy_request = server.recv().expect("recv lazy request");
        assert!(
            super::request_has_lazy_body(&lazy_request),
            "Content-Length: 4096 must classify as a lazy body"
        );
        let lazy_peer = peers
            .client(&lazy_request)
            .expect("lazy request has a registered relay peer");

        // Inert abort handle: its 50 ms wait times out (no relay drains the
        // door and the fresh gate never severs), deterministically exercising
        // the `!severed` branch of `shed` without touching a live relay.
        let fake_abort = super::transport::TransportAbort::test_unresponsive(FAKE_CONN_ID);
        let guarded = super::GuardedRequest {
            request: lazy_request,
            _in_flight: busy.in_flight.enter(FAKE_CONN_ID),
        };
        assert_eq!(busy.in_flight.count(FAKE_CONN_ID), 1);

        // R10 F5 watchdog: a regression back to the R9 P1 shape (an
        // unsevered lazy writer dropped INLINE on the caller thread when the
        // reaper could not take the bundle) would make `shed` block inside
        // the EqualReader drain. The watchdog waits 500 ms for `shed` to
        // return; on timeout it severs the REAL lazy peer's abort with a
        // 2 s budget, unblocking the inline drain so `shed` returns around
        // the 500 ms mark and the `<150 ms` assertion below fails
        // deterministically instead of hanging the whole suite. In the
        // healthy R10 design `shed` returns after the bounded 50 ms abort
        // wait and a queue handoff, so the flag is set and the watchdog
        // exits without touching the live peer.
        let watchdog_state = Arc::new((Mutex::new(false), Condvar::new()));
        let watchdog_state_for_thread = Arc::clone(&watchdog_state);
        let watchdog_abort = lazy_peer.abort.clone();
        let watchdog = std::thread::spawn(move || {
            let (done_lock, done_cvar) = &*watchdog_state_for_thread;
            let mut done = done_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let watchdog_start = Instant::now();
            loop {
                if *done {
                    return;
                }
                let elapsed = watchdog_start.elapsed();
                let Some(remaining) = Duration::from_millis(500).checked_sub(elapsed) else {
                    break;
                };
                let (guard, timeout) = done_cvar
                    .wait_timeout(done, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                done = guard;
                if timeout.timed_out() {
                    break;
                }
            }
            if !*done {
                let _ = watchdog_abort.abort_within(Duration::from_secs(2));
            }
        });

        let shed_start = Instant::now();
        busy.shed(guarded, &fake_abort, "r9-lazy-test");
        let shed_elapsed = shed_start.elapsed();
        {
            let (done_lock, done_cvar) = &*watchdog_state;
            let mut done = done_lock.lock().unwrap_or_else(PoisonError::into_inner);
            *done = true;
            done_cvar.notify_all();
        }
        watchdog
            .join()
            .expect("the R10 shed watchdog thread must not panic");
        assert!(
            shed_elapsed < Duration::from_millis(150),
            "lazy shed must return on the caller thread in <150 ms (50 ms abort budget + \
             reaper handoff), took {shed_elapsed:?}"
        );
        assert_eq!(
            busy.in_flight.count(FAKE_CONN_ID),
            1,
            "the reaper owns the bundle and its guard while the blocked drain is pending"
        );
        assert!(
            !busy.shed_reaper.threads.is_empty(),
            "the lazy bundle spawned the bounded serve-shed reaper pool"
        );

        // The cleanup is genuinely still blocked on the open bridge: the
        // count must not drain while no EOF has reached the EqualReader.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            busy.in_flight.count(FAKE_CONN_ID),
            1,
            "the EqualReader drain stays blocked off-thread until the bridge closes"
        );

        // Close the bridge as production abort teardown does: ask the LIVE
        // relay for the lazy connection (the shed's fake abort touched no
        // relay). `client_gone` shuts the bridge write side, so the reaper's
        // EqualReader read sees EOF and the bundle (Request then guard) drops.
        let severed = lazy_peer.abort.abort_within(Duration::from_secs(5));
        assert!(severed, "the live relay severs the lazy connection");

        let drain_deadline = Instant::now() + Duration::from_secs(10);
        while busy.in_flight.count(FAKE_CONN_ID) != 0 && Instant::now() < drain_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            busy.in_flight.count(FAKE_CONN_ID),
            0,
            "the serve-shed reaper drained the lazy bundle after bridge EOF"
        );

        drop(lazy_client);
        // Dropping BusyRefusals closes the reaper state and joins the idle
        // `"serve-shed"` thread after it drains.
        drop(busy);
    }

    /// R9 P2-3 (Codex R8 P2-3): `GuardedRequest::handle` keeps the
    /// in-flight guard alive for the whole closure and releases the Request
    /// before the guard decrements — on the normal path and when the closure
    /// panics under `catch_unwind`. The count is 1 inside the closure and 0
    /// after `handle` returns / the unwind is caught, so no path leaks the
    /// per-connection count by unwrapping the bundle.
    #[test]
    fn r9_guarded_request_handle_releases_guard_after_request_even_on_panic() {
        use std::io::Write as _;
        const ID_OK: u64 = 9_002_001;
        const ID_PANIC: u64 = 9_002_002;
        let server = BoundServer::bind("127.0.0.1:0").expect("listen handle-order test server");
        let port = server.address().port();
        let tracker = Arc::new(super::ConnectionInFlight::new());

        // Normal path: count bracketing around the closure.
        let mut client_ok =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect handle-ok client");
        client_ok
            .write_all(
                format!(
                    "POST /api/r9-handle-ok HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Content-Length: 0\r\n\
                     \r\n"
                )
                .as_bytes(),
            )
            .expect("write handle-ok request");
        let request_ok = server.recv().expect("recv handle-ok request");
        let guarded_ok = super::GuardedRequest {
            request: request_ok,
            _in_flight: tracker.enter(ID_OK),
        };
        assert_eq!(tracker.count(ID_OK), 1);
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_inside = Arc::clone(&ran);
        guarded_ok.handle(|request| {
            assert_eq!(
                tracker.count(ID_OK),
                1,
                "the guard is held while the closure owns the Request"
            );
            // Production cleanup shape: extract and drop the raw writer.
            drop(request.into_writer());
            ran_inside.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            tracker.count(ID_OK),
            0,
            "the guard decrements only after handle's closure completes"
        );
        drop(client_ok);

        // Panicking closure under catch_unwind: the bundle unwinds and the
        // guard is still released before catch_unwind returns.
        let mut client_panic =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect handle-panic client");
        client_panic
            .write_all(
                format!(
                    "POST /api/r9-handle-panic HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Content-Length: 0\r\n\
                     \r\n"
                )
                .as_bytes(),
            )
            .expect("write handle-panic request");
        let request_panic = server.recv().expect("recv handle-panic request");
        let guarded_panic = super::GuardedRequest {
            request: request_panic,
            _in_flight: tracker.enter(ID_PANIC),
        };
        assert_eq!(tracker.count(ID_PANIC), 1);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            guarded_panic.handle(|_request| {
                assert_eq!(tracker.count(ID_PANIC), 1);
                panic!("r9 drop-order tooth");
            });
        }));
        assert!(
            caught.is_err(),
            "the closure panic propagates through handle"
        );
        assert_eq!(
            tracker.count(ID_PANIC),
            0,
            "the in-flight guard is released during unwind even when the closure panics"
        );
        drop(client_panic);
    }

    // --- PR #460 R10 F5: ShedReaper bounded-pool / F4 handoff teeth -------

    use super::transport::TransportAbort;
    use super::{
        BusyRefusals, ConnectionInFlight, GuardedRequest, MAX_SHED_QUEUE, Request, SHED_REAPERS,
        ShedItem, ShedReaper, request_has_lazy_body,
    };

    /// Poll a caller-owned [`ConnectionInFlight`] count until it reaches `want`
    /// or `timeout` elapses. Returns the final equality.
    fn r10_wait_count(
        tracker: &Arc<ConnectionInFlight>,
        conn_id: u64,
        want: usize,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if tracker.count(conn_id) == want {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        tracker.count(conn_id) == want
    }

    /// Snapshot the queued request URLs of a [`ShedReaper`] without touching
    /// the worker threads (the queue mutex is only held for the map).
    fn r10_shed_queue_urls(reaper: &ShedReaper) -> Vec<String> {
        let state = reaper
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state
            .waiting
            .iter()
            .map(|item| {
                item.guarded
                    .as_ref()
                    .expect("queued ShedItem owns its GuardedRequest")
                    .request()
                    .url()
                    .to_owned()
            })
            .collect()
    }

    /// Open one headers-only lazy `Content-Length: 4096` POST against a
    /// [`BoundServer`], receive its tiny_http request on the test thread, and
    /// return the open front client (kept alive so the bridge drain blocks),
    /// the request bundle input, and the LIVE relay abort for that peer.
    fn r10_lazy_request(
        server: &BoundServer,
        port: u16,
        path: &str,
    ) -> (std::net::TcpStream, Request, TransportAbort) {
        use std::io::Write as _;
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port))
            .unwrap_or_else(|error| panic!("connect r10 lazy client for {path}: {error}"));
        client
            .set_nodelay(true)
            .expect("r10 lazy client TCP_NODELAY");
        client
            .write_all(
                format!(
                    "POST {path} HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Content-Length: 4096\r\n\
                     \r\n"
                )
                .as_bytes(),
            )
            .unwrap_or_else(|error| panic!("write r10 lazy headers for {path}: {error}"));
        let request = server
            .recv()
            .unwrap_or_else(|error| panic!("recv r10 lazy request for {path}: {error}"));
        assert!(
            request_has_lazy_body(&request),
            "{path}: Content-Length: 4096 must classify as a lazy body"
        );
        let abort = server
            .peers()
            .client(&request)
            .unwrap_or_else(|| panic!("{path}: lazy request has a registered relay peer"))
            .abort
            .clone();
        (client, request, abort)
    }

    /// R10 F5 safety watchdog for a shed timing tooth (same shape as the R9
    /// test's watchdog): waits 500 ms for the measured `shed` call to return;
    /// on timeout it severs the REAL lazy peer's abort with a 2 s budget so
    /// any regression to an inline unsevered writer drop unwinds at ~500 ms
    /// and fails the `<150 ms` assertion instead of hanging the suite.
    fn r10_shed_watchdog(
        watchdog_abort: TransportAbort,
    ) -> (Arc<(Mutex<bool>, Condvar)>, std::thread::JoinHandle<()>) {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let state_for_thread = Arc::clone(&state);
        let handle = std::thread::spawn(move || {
            let (done_lock, done_cvar) = &*state_for_thread;
            let mut done = done_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let start = Instant::now();
            loop {
                if *done {
                    return;
                }
                let elapsed = start.elapsed();
                let Some(remaining) = Duration::from_millis(500).checked_sub(elapsed) else {
                    break;
                };
                let (guard, timeout) = done_cvar
                    .wait_timeout(done, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                done = guard;
                if timeout.timed_out() {
                    break;
                }
            }
            if !*done {
                let _ = watchdog_abort.abort_within(Duration::from_secs(2));
            }
        });
        (state, handle)
    }

    /// Signal the R10 shed watchdog that the measured call returned and join it.
    fn r10_watchdog_finish(
        state: &Arc<(Mutex<bool>, Condvar)>,
        handle: std::thread::JoinHandle<()>,
    ) {
        let (done_lock, done_cvar) = &**state;
        let mut done = done_lock.lock().unwrap_or_else(PoisonError::into_inner);
        *done = true;
        done_cvar.notify_all();
        drop(done);
        handle
            .join()
            .expect("the R10 shed watchdog thread must not panic");
    }

    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    /// R12 F4/F1 watchdog bundle: the fired flag, the done condvar state and
    /// the watchdog thread join handle (named to keep the helper signature
    /// under `clippy::type_complexity`).
    type R12SeverWatchdog = (
        Arc<AtomicBool>,
        Arc<(Mutex<bool>, Condvar)>,
        std::thread::JoinHandle<()>,
    );

    /// R12 F4/F1 timing tooth: a watchdog that waits `after` for the measured
    /// call to signal `done` via the condvar. If the deadline elapses first
    /// it records `fired` and severs `watch_abort` with a 2 s budget, so a
    /// regression to an unbounded join or an inline unconfirmed-EOF writer
    /// drop unwinds at the watchdog deadline and the test's tight timing
    /// assertion fails instead of hanging the suite. Returns the fired flag,
    /// the done signal state and the watchdog join handle.
    fn r12_sever_watchdog(watch_abort: TransportAbort, after: Duration) -> R12SeverWatchdog {
        let fired = Arc::new(AtomicBool::new(false));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let fired_for_thread = Arc::clone(&fired);
        let done_for_thread = Arc::clone(&done);
        let handle = std::thread::spawn(move || {
            let (done_lock, done_cvar) = &*done_for_thread;
            let mut is_done = done_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let deadline = Instant::now() + after;
            loop {
                if *is_done {
                    return;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let remaining = deadline.saturating_duration_since(now);
                let (guard, timeout) = done_cvar
                    .wait_timeout(is_done, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                is_done = guard;
                if timeout.timed_out() {
                    break;
                }
            }
            if !*is_done {
                fired_for_thread.store(true, AtomicOrdering::Release);
                let _ = watch_abort.abort_within(Duration::from_secs(2));
            }
        });
        (fired, done, handle)
    }

    /// Signal the R12 watchdog that the measured call returned and join it.
    fn r12_watchdog_finish(
        done: &Arc<(Mutex<bool>, Condvar)>,
        handle: std::thread::JoinHandle<()>,
    ) {
        let (done_lock, done_cvar) = &**done;
        let mut is_done = done_lock.lock().unwrap_or_else(PoisonError::into_inner);
        *is_done = true;
        done_cvar.notify_all();
        drop(is_done);
        handle
            .join()
            .expect("the R12 watchdog thread must not panic");
    }

    /// R10 F1 (P1) + F2: with `fail_spawn = true` and an UNSEVERED lazy
    /// bundle, `BusyRefusals::shed` must return in `< 150 ms` (the bounded
    /// 50 ms abort wait plus queue handoff), leave the item parked in the
    /// queue with the in-flight count still at 1, and never inline-drop the
    /// unsevered lazy writer. Once spawn is re-enabled the parked item gets a
    /// reaper; severing the live bridge drains it to count 0.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r10_shed_fail_spawn_parks_unsevered_and_drains_after_sever() {
        const ID: u64 = 9_003_001;
        let server = BoundServer::bind("127.0.0.1:0").expect("bind r10-t1 server");
        let port = server.address().port();
        let mut busy = BusyRefusals::default();
        busy.shed_reaper.fail_spawn = true;

        let (lazy_client, lazy_request, live_abort) =
            r10_lazy_request(&server, port, "/api/r10-t1-park");
        // Inert abort: its 50 ms budget times out (no relay services the
        // fresh gate), deterministically selecting the `!severed` branch.
        let fake_abort = TransportAbort::test_unresponsive(ID);
        let guarded = GuardedRequest::test_wrap_tracked(lazy_request, &busy.in_flight, ID);
        assert_eq!(busy.in_flight.count(ID), 1);

        let (watch_state, watch_handle) = r10_shed_watchdog(live_abort.clone());
        let shed_start = Instant::now();
        busy.shed(guarded, &fake_abort, "r10-t1-fail-spawn");
        let shed_elapsed = shed_start.elapsed();
        r10_watchdog_finish(&watch_state, watch_handle);

        assert!(
            shed_elapsed < Duration::from_millis(150),
            "fail-spawn unsevered shed must return in <150 ms, took {shed_elapsed:?}"
        );
        assert_eq!(
            busy.shed_reaper.queue_len(),
            1,
            "the unsevered bundle stays parked in the bounded queue"
        );
        assert!(
            busy.shed_reaper.threads.is_empty(),
            "fail_spawn must prevent reaper spawn"
        );
        assert_eq!(
            busy.in_flight.count(ID),
            1,
            "the parked bundle keeps its in-flight guard (no inline drop)"
        );

        // Re-enable scaling: the next capacity attempt (as a later shed call
        // would make) spawns the single reaper for the parked item.
        busy.shed_reaper.fail_spawn = false;
        busy.shed_reaper.ensure_reaper_capacity();
        assert_eq!(busy.shed_reaper.threads.len(), 1);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            busy.in_flight.count(ID),
            1,
            "the reaper's EqualReader drain stays blocked while the bridge is open"
        );

        // Sever the REAL live bridge (the fake abort touched no relay): the
        // blocked drain sees EOF and the bundle (Request then guard) drops.
        assert!(
            live_abort.abort_within(Duration::from_secs(5)),
            "the live relay severs the r10-t1 lazy connection"
        );
        assert!(
            r10_wait_count(&busy.in_flight, ID, 0, Duration::from_secs(10)),
            "the parked bundle drains after the bridge EOF"
        );

        drop(lazy_client);
        // BusyRefusals Drop closes the shed reaper; the idle worker joins.
        drop(busy);
        drop(server);
    }

    /// R10 F2: one blocked reaper drain (connection A stays open) must not
    /// stall a second, already-severed item taken by a freshly scaled second
    /// reaper; and `ShedReaper::close_by(now + 100 ms)` returns `false`
    /// within `< 300 ms` while A is blocked, detaching the stuck threads
    /// (handles cleared). Severing A afterwards lets its guard drain.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r10_shed_reaper_multi_reaper_isolation_and_bounded_close() {
        const ID_A: u64 = 9_004_001;
        const ID_B: u64 = 9_004_002;
        let server = BoundServer::bind("127.0.0.1:0").expect("bind r10-t2 server");
        let port = server.address().port();
        let tracker = Arc::new(ConnectionInFlight::new());
        let mut reaper = ShedReaper::new();

        // Pair A: a lazy bridge that stays open; its reaper blocks in the
        // EqualReader drain and occupies reaper 0.
        let (client_a, request_a, abort_a_live) = r10_lazy_request(&server, port, "/api/r10-t2-a");
        let item_a = ShedItem {
            guarded: Some(GuardedRequest::test_wrap_tracked(request_a, &tracker, ID_A)),
            abort: abort_a_live.clone(),
        };
        assert!(
            reaper.try_push_back(item_a).is_ok(),
            "item_a admitted below the strict cap"
        );
        reaper.ensure_reaper_capacity();
        assert_eq!(reaper.threads.len(), 1);
        let active_deadline = Instant::now() + Duration::from_secs(5);
        while reaper
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            != 1
            && Instant::now() < active_deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            reaper
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .active,
            1,
            "reaper 0 popped A and is active in its blocking drain"
        );
        assert_eq!(tracker.count(ID_A), 1);

        // Pair B: sever its bridge BEFORE queueing, so its cleanup is immediate.
        let (client_b, request_b, abort_b) = r10_lazy_request(&server, port, "/api/r10-t2-b");
        assert!(
            abort_b.abort_within(Duration::from_secs(5)),
            "r10-t2-b bridge severs before queueing"
        );
        let item_b = ShedItem {
            guarded: Some(GuardedRequest::test_wrap_tracked(request_b, &tracker, ID_B)),
            abort: abort_b,
        };
        assert!(
            reaper.try_push_back(item_b).is_ok(),
            "item_b admitted below the strict cap"
        );
        reaper.ensure_reaper_capacity();
        // load = active A (1) + queued B (1) = 2 > one live thread -> scale.
        assert_eq!(
            reaper.threads.len(),
            2,
            "a blocked active drain plus queued work scales to a second reaper"
        );
        assert!(
            r10_wait_count(&tracker, ID_B, 0, Duration::from_secs(10)),
            "the severed B item is reaped by reaper 1 without waiting on A"
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            tracker.count(ID_A),
            1,
            "A's drain remains blocked on its open bridge"
        );
        assert_eq!(reaper.threads.len(), 2, "both reaper handles remain pooled");

        // Bounded close with a 100 ms deadline while A is stuck: must report
        // not-drained and return well under 300 ms, detaching the threads.
        // R12 F4: a 600 ms watchdog around the call turns a regression to an
        // unbounded join into a deterministic failure — it severs A's live
        // bridge so the stuck drain unwinds, records `watchdog_fired`, and
        // the `< 300 ms` assertion below fails instead of hanging the suite.
        let (watchdog_fired, watch_done, watch_handle) =
            r12_sever_watchdog(abort_a_live.clone(), Duration::from_millis(600));
        let close_start = Instant::now();
        let drained = reaper.close_by(Instant::now() + Duration::from_millis(100));
        let close_elapsed = close_start.elapsed();
        r12_watchdog_finish(&watch_done, watch_handle);
        assert!(
            !watchdog_fired.load(AtomicOrdering::Acquire),
            "R12 F4 watchdog must not fire: close_by returned within 600 ms"
        );
        assert!(
            !drained,
            "A's blocked drain prevents a full drain within 100 ms"
        );
        assert!(
            close_elapsed < Duration::from_millis(300),
            "bounded close must not join an unbounded drain; took {close_elapsed:?}"
        );
        assert!(reaper.closed, "close_by marks the reaper closed");
        assert!(
            reaper.threads.is_empty(),
            "deadline expiry detaches stuck reaper threads (handles cleared)"
        );

        // Now sever A's bridge: the detached reaper 0 finishes its drain and
        // releases the guard even though close_by already returned false.
        assert!(
            abort_a_live.abort_within(Duration::from_secs(5)),
            "r10-t2-a bridge severs after the bounded close"
        );
        assert!(
            r10_wait_count(&tracker, ID_A, 0, Duration::from_secs(10)),
            "the detached A reaper drains after its bridge EOF"
        );

        drop(client_b);
        drop(client_a);
        // `closed` is set, so Drop must not run a second bounded close/join.
        drop(reaper);
        drop(server);
    }

    /// R10 F2 / R12 F1-F2 / R13 F2 queue state machine: [`ShedReaper::purge_eof`]
    /// removes exactly the queued item whose bridge EOF is confirmed through
    /// [`transport::TransportAbort::ensure_bridge_eof`] — the entry-0 tooth
    /// carries `test_unresponsive_with_bridge` and shuts the REAL live
    /// loopback bridge write side directly on the test thread with no relay
    /// wake — while bridge-less synthetic handles are retained. The queue is
    /// refilled through the R13 strict-cap [`ShedReaper::try_push_back`]:
    /// the 65th entry is rejected with the item returned while
    /// `queue_len() == MAX_SHED_QUEUE` (strictly 64, never 65); after the
    /// pool scales to exactly [`SHED_REAPERS`] under sustained load with four
    /// workers blocked in lazy drains and slots pop, item 65 is admitted and
    /// all 66 bundles drain cleanly after their real bridges sever.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r10_shed_queue_purges_severed_before_eviction_and_caps_at_64() {
        const ID_BASE: u64 = 9_005_000;
        let server = BoundServer::bind("127.0.0.1:0").expect("bind r10-t3 server");
        let port = server.address().port();
        let tracker = Arc::new(ConnectionInFlight::new());
        let mut reaper = ShedReaper::new();
        reaper.fail_spawn = true;

        let mut clients = Vec::new();
        let mut aborts = Vec::new();
        let mut urls = Vec::new();
        let mut items = Vec::new();
        for i in 0..66u64 {
            let path = format!("/api/r10-t3-cap-{i}");
            let (client, request, abort) = r10_lazy_request(&server, port, &path);
            urls.push(request.url().to_owned());
            clients.push(client);
            aborts.push(abort.clone());
            // R12: the queued item's EOF selector uses a test handle. Entry 0
            // clones the real gate's bridge Weak so purge_eof confirms EOF by
            // shutting the live bridge directly; every other entry gets a
            // bridge-less inert handle that must never confirm EOF. The real
            // `aborts` vec drives the scale/drain phase afterwards.
            let item_abort = if i == 0 {
                abort.test_unresponsive_with_bridge(ID_BASE)
            } else {
                TransportAbort::test_unresponsive(ID_BASE + i)
            };
            items.push(ShedItem {
                guarded: Some(GuardedRequest::test_wrap_tracked(
                    request,
                    &tracker,
                    ID_BASE + i,
                )),
                abort: item_abort,
            });
        }

        // Park the first 64 with no workers (fail_spawn). Every enqueue goes
        // through the strict cap API; 64 is exactly the limit.
        for item in items.drain(0..64) {
            assert!(
                reaper.try_push_back(item).is_ok(),
                "the first 64 fillers fit the strict cap"
            );
        }
        assert_eq!(reaper.queue_len(), MAX_SHED_QUEUE);
        assert!(reaper.threads.is_empty());

        // R12 purge_eof sweep over the full 64-deep queue: only entry 0's
        // bridge-cloning tooth confirms EOF (its ensure_bridge_eof shuts
        // bridge 0's write side directly); the 63 bridge-less synthetic
        // entries return false and stay queued in order.
        let purged = reaper.purge_eof();
        assert_eq!(purged.len(), 1, "only the bridge-EOF tooth is purged");
        assert_eq!(
            purged[0]
                .guarded
                .as_ref()
                .expect("purged ShedItem owns its GuardedRequest")
                .request()
                .url(),
            urls[0]
        );
        assert!(
            purged[0].abort.bridge_eof(),
            "the purged tooth published bridge EOF via the direct shutdown"
        );
        for item in purged {
            item.reap();
        }
        assert_eq!(tracker.count(ID_BASE), 0);
        assert_eq!(r10_shed_queue_urls(&reaper), urls[1..64].to_vec());
        assert_eq!(reaper.queue_len(), 63);

        // Entry 64 refills the freed slot: queue back at exactly 64.
        let item64 = items.remove(0);
        assert!(
            reaper.try_push_back(item64).is_ok(),
            "item64 refills the slot freed by the purge"
        );
        assert_eq!(r10_shed_queue_urls(&reaper), urls[1..65].to_vec());
        assert_eq!(reaper.queue_len(), MAX_SHED_QUEUE);

        // R13 F2 strict cap: entry 65 MUST be rejected with the item returned
        // and the queue stays at exactly 64 — it must never observe 65.
        let item65 = items.remove(0);
        let item65_url = {
            item65
                .guarded
                .as_ref()
                .expect("item65 owns its GuardedRequest")
                .request()
                .url()
                .to_owned()
        };
        let rejected65 = match reaper.try_push_back(item65) {
            Ok(()) => panic!("the 65th entry must be rejected at the strict cap of 64"),
            Err(returned) => returned,
        };
        assert_eq!(
            rejected65
                .guarded
                .as_ref()
                .expect("rejected item65 owns its GuardedRequest")
                .request()
                .url(),
            item65_url
        );
        assert_eq!(item65_url, urls[65]);
        assert_eq!(
            reaper.queue_len(),
            MAX_SHED_QUEUE,
            "the queue is strictly capped at 64, never 65"
        );

        // A second purge sweep with only bridge-less synthetic handles
        // confirms nothing and leaves the capped queue untouched.
        let second_purge = reaper.purge_eof();
        assert!(
            second_purge.is_empty(),
            "bridge-less synthetic items never confirm bridge EOF"
        );
        assert_eq!(reaper.queue_len(), MAX_SHED_QUEUE);

        // Scale the pool to its hard cap WHILE the 64 queued bridges
        // (entries 1..=64) are still unsevered: the first four workers pop one
        // item each and block in the lazy-body drain, so demand
        // (`active + waiting > threads`) stays high and the scaler spawns all
        // four `"serve-shed-N"` threads. Severing first would let one worker
        // drain the whole already-severed queue before the next poll and the
        // demand-driven cap would never be exercised.
        reaper.fail_spawn = false;
        let spawn_deadline = Instant::now() + Duration::from_secs(5);
        while reaper.threads.len() < SHED_REAPERS && Instant::now() < spawn_deadline {
            reaper.ensure_reaper_capacity();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            reaper.threads.len(),
            SHED_REAPERS,
            "the pool scales to its hard cap of 4 reapers under sustained load"
        );
        assert_eq!(
            tracker.count(ID_BASE),
            0,
            "entry 0 was released by the purge_eof tooth reap"
        );

        // Let the workers pop slots (each pop frees one queue position and
        // notifies `slot_freed`), then admit the rejected item65 through the
        // strict API; the queue must never exceed 64.
        let slot_deadline = Instant::now() + Duration::from_secs(5);
        while reaper.queue_len() >= MAX_SHED_QUEUE && Instant::now() < slot_deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            reaper.queue_len() < MAX_SHED_QUEUE,
            "workers must pop at least one slot before item65 is admitted"
        );
        assert!(
            reaper.try_push_back(rejected65).is_ok(),
            "item65 is admitted once a worker popped a slot"
        );
        assert!(
            reaper.queue_len() <= MAX_SHED_QUEUE,
            "admitting item65 after a pop keeps the queue at or below 64"
        );

        assert!(
            (1..66u64).all(|i| tracker.count(ID_BASE + i) == 1),
            "no unsevered bundle was dropped inline while scaling/admitting"
        );

        // Now sever every remaining REAL bridge (entries 1..=65); the four
        // blocked drains unblock and the pool drains all 65 remaining guards
        // (entry 0 already released by the purge tooth).
        for (i, abort) in aborts.iter().enumerate().take(66).skip(1) {
            assert!(
                abort.abort_within(Duration::from_secs(5)),
                "r10-t3 entry {i} severs"
            );
        }

        let drain_deadline = Instant::now() + Duration::from_secs(15);
        let mut all_drained = false;
        while Instant::now() < drain_deadline {
            if (0..66u64).all(|i| tracker.count(ID_BASE + i) == 0) {
                all_drained = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            all_drained,
            "all 66 shed bundles released their in-flight guards"
        );
        assert!(
            reaper.close_by(Instant::now() + Duration::from_secs(10)),
            "the fully-drained pool joins all four reapers"
        );

        drop(clients);
        drop(reaper);
        drop(server);
    }

    /// R10 F4: `GuardedRequest::upgrade` moves the in-flight guard into
    /// `GuardedUpgrade` (stream field first, guard second). The count stays 1
    /// across a handoff to a spawned thread while the bundle is alive — proven
    /// by an echo round-trip and a release barrier — and drops to 0 only
    /// after `GuardedUpgrade` drops. The panic half proves the same release
    /// during unwind under `catch_unwind`.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r10_guarded_upgrade_handoff_keeps_count_until_drop_normal_and_panic() {
        use std::io::{Read as _, Write as _};
        const ID_NORMAL: u64 = 9_006_001;
        const ID_PANIC: u64 = 9_006_002;
        let tracker = Arc::new(ConnectionInFlight::new());
        let upgrade_wire = |path: &str| {
            format!(
                "GET {path} HTTP/1.1\r\n\
                 Host: 127.0.0.1\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\
                 \r\n"
            )
        };
        let accept_response = || {
            tiny_http::Response::empty(101).with_header(
                tiny_http::Header::from_bytes(
                    "Sec-WebSocket-Accept",
                    "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=",
                )
                .expect("valid accept header"),
            )
        };

        // ---- Normal handoff across a spawned thread with a release barrier.
        let http = tiny_http::Server::http("127.0.0.1:0").expect("bind r10-t4 tiny_http");
        let addr = http
            .server_addr()
            .to_ip()
            .expect("r10-t4 server listens on IP");
        let mut raw = std::net::TcpStream::connect(addr).expect("connect r10-t4 raw peer");
        raw.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("raw read timeout");
        raw.write_all(upgrade_wire("/r10-t4-upgrade").as_bytes())
            .expect("write r10-t4 upgrade request");
        let request = http.recv().expect("recv r10-t4 upgrade request");
        let guarded = GuardedRequest::test_wrap_tracked(request, &tracker, ID_NORMAL);
        assert_eq!(tracker.count(ID_NORMAL), 1);
        let upgraded = guarded.upgrade("websocket", accept_response());
        assert_eq!(
            tracker.count(ID_NORMAL),
            1,
            "the guard moves into GuardedUpgrade with the count unchanged"
        );

        // Read the 101 head to observe the upgrade end-to-end.
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        loop {
            let n = raw.read(&mut byte).expect("read r10-t4 101 byte");
            assert_eq!(n, 1, "EOF while reading the r10-t4 101 head");
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
            assert!(head.len() < 4096, "r10-t4 101 head too long");
        }
        let head_text = String::from_utf8_lossy(&head);
        assert!(
            head_text.starts_with("HTTP/1.1 101"),
            "unexpected r10-t4 upgrade head: {head_text}"
        );
        assert!(
            head_text
                .to_ascii_lowercase()
                .contains("sec-websocket-accept: s3pplmbi"),
            "the standard accept needle is present: {head_text}"
        );

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let tracker_thread = Arc::clone(&tracker);
        let handoff = std::thread::spawn(move || {
            let mut upgraded = upgraded;
            assert_eq!(
                tracker_thread.count(ID_NORMAL),
                1,
                "the count is held inside the handoff thread"
            );
            let mut buf = [0_u8; 16];
            let n = upgraded
                .stream_mut()
                .read(&mut buf)
                .expect("handoff thread reads the echo byte");
            assert_eq!(n, 1, "exactly one echo byte was sent");
            upgraded
                .stream_mut()
                .write_all(&buf[..n])
                .expect("handoff thread echoes the byte");
            upgraded
                .stream_mut()
                .flush()
                .expect("handoff thread flushes the echo");
            ready_tx.send(()).expect("ready signal");
            release_rx.recv().expect("release barrier");
            drop(upgraded);
        });

        raw.write_all(&[0xAB]).expect("client sends the echo byte");
        let mut echo = [0_u8; 1];
        raw.read_exact(&mut echo).expect("client reads the echo");
        assert_eq!(echo[0], 0xAB, "the upgraded stream round-trips the byte");
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handoff thread reached the barrier");
        assert_eq!(
            tracker.count(ID_NORMAL),
            1,
            "while the handoff thread owns GuardedUpgrade (blocked on release), count stays 1"
        );
        release_tx.send(()).expect("release the handoff thread");
        handoff.join().expect("r10-t4 handoff thread joined");
        assert!(
            r10_wait_count(&tracker, ID_NORMAL, 0, Duration::from_secs(5)),
            "GuardedUpgrade drop releases the in-flight guard"
        );
        drop(raw);
        drop(http);

        // ---- Panic unwind: GuardedUpgrade drops during catch_unwind and the
        // guard is released (stream field drops before the guard).
        let http2 = tiny_http::Server::http("127.0.0.1:0").expect("bind r10-t4 panic server");
        let addr2 = http2
            .server_addr()
            .to_ip()
            .expect("r10-t4 panic server listens on IP");
        let mut raw2 = std::net::TcpStream::connect(addr2).expect("connect r10-t4 panic peer");
        raw2.write_all(upgrade_wire("/r10-t4-panic").as_bytes())
            .expect("write r10-t4 panic upgrade request");
        let request2 = http2.recv().expect("recv r10-t4 panic request");
        let guarded2 = GuardedRequest::test_wrap_tracked(request2, &tracker, ID_PANIC);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // `_upgraded` is alive when the panic fires; unwinding drops it
            // (stream field first, then the InFlightGuard) inside catch_unwind.
            let _upgraded = guarded2.upgrade("websocket", accept_response());
            assert_eq!(tracker.count(ID_PANIC), 1);
            panic!("r10 GuardedUpgrade unwind tooth");
        }));
        assert!(caught.is_err(), "the r10-t4 panic propagates");
        assert_eq!(
            tracker.count(ID_PANIC),
            0,
            "the guard releases during GuardedUpgrade unwind"
        );
        drop(raw2);
        drop(http2);
    }

    /// R10 F4 / R12 F5 integration tooth through the real route: a raw
    /// browser sends a direct-credential WebSocket upgrade to the
    /// [`BoundServer`] relay for the mock-known `t1` agent address (the mock
    /// UDS only serves `t1`/`t2`); the test drives `attach::handle_route`
    /// exactly as the serve worker would. A bounded per-`Sec-WebSocket-Key`
    /// barrier (unique valid 16-byte key, so parallel tests never collide)
    /// parks the spawned `serve-attach` thread at the exact
    /// pre-`drop(upgraded)` point (after the ordered prefix drain reached EOF
    /// at grant). After `handle_route` returns `Ok(())` the test waits on
    /// `entered` (10 s bound, loud failure instead of a hang), then
    /// deterministically asserts the caller-owned tracker count is still 1 —
    /// the whole `GuardedRequest` bundle is held by the attach thread. While
    /// the thread stays parked the test reads the relayed 101 head (the
    /// session loop has not started, so the receive queue holds only the
    /// head block and the head `BufReader` cannot swallow later WS frames),
    /// then injects the masked client Close into the leased socket BEFORE
    /// releasing the barrier: the six bytes are already queued when
    /// `run_session` starts, so the client Close is decoded before the mock's
    /// one-shot terminal close and the exact RFC 1000 empty-reason echo
    /// (`88 02 03 e8`) is emitted. The test then releases the barrier and
    /// waits for count 0 after `drop(GuardedUpgrade)`; the grant-strip/accept
    /// asserts and the RFC 1000 tail/EOF drain follow.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r10_handle_stream_handoff_keeps_count_until_guarded_upgrade_drops() {
        use std::io::{BufRead as _, Read as _, Write as _};

        const ID: u64 = 9_007_001;
        // The mock agent UDS (`spawn_mock_agent_uds` / `mock_agent_get_reply`)
        // only recognizes t1/t2; the route address MUST stay t1 for the
        // attach handshake to spawn. Barrier isolation instead comes from the
        // unique WebSocket key below (base64 of the 16 bytes
        // `r10-t5-key-00011`), which is the map key in attach.rs.
        const ATTACH_ADDRESS: &str = "t1";
        const BARRIER_KEY: &str = "cjEwLXQ1LWtleS0wMDAxMQ==";

        let sock_dir = short_uds_sock_dir("r10-t5");
        let mock_sock = sock_dir.join("hc.sock");
        let (mock_handle, _mock_state) = spawn_mock_agent_uds(&mock_sock);

        let server = BoundServer::bind("127.0.0.1:0").expect("bind r10-t5 BoundServer");
        let port = server.address().port();
        let shared = Arc::new(Shared {
            web: std::env::temp_dir(),
            token: Some("secret".to_string()),
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Ok(None),
            agent_socket: Some(mock_sock.clone()),
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        });

        let mut browser =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect r10-t5 browser");
        browser.set_nodelay(true).expect("r10-t5 browser nodelay");
        browser
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("r10-t5 browser read timeout");
        let origin = format!("http://127.0.0.1:{port}");
        browser
            .write_all(
                format!(
                    "GET /api/agents/{ATTACH_ADDRESS}/attach HTTP/1.1\r\n\
                     Host: 127.0.0.1:{port}\r\n\
                     Origin: {origin}\r\n\
                     Authorization: Bearer secret\r\n\
                     Upgrade: websocket\r\n\
                     Connection: Upgrade\r\n\
                     Sec-WebSocket-Key: {BARRIER_KEY}\r\n\
                     Sec-WebSocket-Version: 13\r\n\
                     \r\n"
                )
                .as_bytes(),
            )
            .expect("write r10-t5 upgrade request");

        let request = server.recv().expect("recv r10-t5 attach request");
        let tracker = Arc::new(ConnectionInFlight::new());
        let guarded = GuardedRequest::test_wrap_tracked(request, &tracker, ID);
        assert_eq!(tracker.count(ID), 1);

        // R12 F5: install the bounded per-key drain barrier BEFORE driving
        // the route. The guard removes the map entry on drop and always
        // releases a parked attach thread; the attach thread looks the key up
        // at its pre-`drop(upgraded)` hook.
        let drain_barrier = super::attach::test_install_prefix_drain_barrier(BARRIER_KEY);

        let route_path = format!("/api/agents/{ATTACH_ADDRESS}/attach");
        let route_result = super::attach::handle_route(guarded, &route_path, "", &shared);
        assert!(
            route_result.is_ok(),
            "handle_route spawns the serve-attach session: {route_result:?}"
        );

        // The attach thread reaches the entered barrier only AFTER the 101
        // upgrade, the grant lease and the prefix-drain EOF — all on the
        // spawned thread. The 10 s bound turns any regression into a loud
        // assertion instead of a suite hang.
        assert!(
            drain_barrier.wait_entered(Duration::from_secs(10)),
            "serve-attach reached the pre-drop prefix-drain barrier within 10 s"
        );
        // PRIMARY F4 boundary tooth at the exact handoff point: the attach
        // thread is parked BEFORE `drop(GuardedUpgrade)`, so the
        // receive-loop guard is still held by the handed-off bundle.
        assert_eq!(
            tracker.count(ID),
            1,
            "the InFlightGuard stays held at the pre-drop barrier (R10 F4/R12 F5)"
        );
        // Read the relayed 101 head WHILE the serve-attach thread is parked
        // at the pre-drop barrier: `run_session` has not started, so the
        // browser receive queue holds exactly the filtered head block (the
        // relay flushed it whole before granting the lease). Reading through
        // a cloned BufReader and dropping that reader before any WS frame is
        // sent guarantees its fill cannot swallow the Close echo below.
        let head_reader =
            std::io::BufReader::new(browser.try_clone().expect("clone r10-t5 browser for head"));
        let mut head_reader = head_reader;
        let mut head = Vec::new();
        let mut line = Vec::new();
        let head_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            line.clear();
            let n = head_reader
                .read_until(b'\n', &mut line)
                .expect("read r10-t5 101 head line");
            assert!(n > 0, "EOF while reading the r10-t5 101 head");
            head.extend_from_slice(&line);
            if line.as_slice() == b"\r\n" || line.as_slice() == b"\n" {
                break;
            }
            assert!(
                Instant::now() < head_deadline,
                "timed out reading the r10-t5 101 head: {head:?}"
            );
            assert!(head.len() < 4096, "r10-t5 101 head too large");
        }
        let head_text = String::from_utf8_lossy(&head);
        assert!(
            head_text.starts_with("HTTP/1.1 101"),
            "the real route must answer 101 through the relay: {head_text}"
        );
        assert!(
            !head_text.contains("X-Spawn-Upgrade-Grant"),
            "the relay strips the upgrade grant header from the wire: {head_text}"
        );
        assert!(
            head_text
                .to_ascii_lowercase()
                .contains("sec-websocket-accept: 3jp25yigqs96obafs1+gfzlmktq="),
            "the 101 carries the WebSocket accept for the unique barrier key: {head_text}"
        );
        drop(head_reader);

        // Inject the masked empty-payload client Close into the leased socket
        // BEFORE releasing the barrier. The grant already moved the
        // browser-facing socket into the `UpgradeLease` (the relay removed the
        // connection and no longer reads it), and the attach thread is parked
        // before `run_session`, so these six bytes are already queued in the
        // leased nonblocking socket's receive queue when the session starts.
        // The session loop decodes client frames before pulling herdr frames;
        // processing this Close sets `close_sent` and the herdr-pull gate
        // (`!close_sent`) then skips the mock's one-shot terminal close. The
        // client Close thus wins the ordering deterministically and the session
        // echoes the exact RFC 1000 empty-reason frame `88 02 03 e8`.
        let mask = [0x12_u8, 0x34, 0x56, 0x78];
        let masked_empty_close = [0x88_u8, 0x80, mask[0], mask[1], mask[2], mask[3]];
        browser
            .write_all(&masked_empty_close)
            .expect("write the masked r10-t5 client Close");
        let _ = browser.flush();

        // Release the attach thread into `drop(upgraded)`; the guard
        // decrement follows the Request/stream release inside
        // `GuardedRequest::handle`.
        drain_barrier.release();
        assert!(
            r10_wait_count(&tracker, ID, 0, Duration::from_secs(10)),
            "the barrier release lets GuardedUpgrade drop and release the guard"
        );
        // Direct re-check after the close frame is in flight and the handoff
        // bundle is fully released.
        assert_eq!(tracker.count(ID), 0, "the in-flight guard stays released");

        // Drain the session tail to EOF so the detached serve-attach thread
        // runs its client-close path to completion and releases the global /
        // per-peer attach slots before this test returns (keeps the shared
        // slot registry clean under the parallel full-suite run). The empty
        // masked Close is echoed with RFC 1000 (`88 02 03 e8`) and the
        // session then closes the leased socket.
        browser
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("r10-t5 tail read timeout");
        let tail_deadline = Instant::now() + Duration::from_secs(10);
        let mut tail = Vec::new();
        let mut tail_buf = [0_u8; 256];
        let mut saw_eof = false;
        while Instant::now() < tail_deadline {
            match browser.read(&mut tail_buf) {
                Ok(0) => {
                    saw_eof = true;
                    break;
                }
                Ok(n) => tail.extend_from_slice(&tail_buf[..n]),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        assert!(
            tail.windows(4)
                .any(|window| window == [0x88, 0x02, 0x03, 0xE8]),
            "the Close handshake must echo RFC 1000 before exit; tail={tail:?}"
        );
        assert!(
            saw_eof,
            "the session closes the leased browser socket after the close handshake"
        );

        drop(browser);
        stop_mock_agent_uds(&mock_sock);
        mock_handle
            .join()
            .expect("the r10-t5 mock agent UDS thread joined");
        drop(server);
    }

    /// R12 F1 (P1) + F2 (P2) dedicated overflow tooth: fill the bounded shed
    /// queue to the strict cap [`MAX_SHED_QUEUE`] = 64 with `fail_spawn`
    /// fillers carrying bridge-less synthetic aborts, then drive
    /// [`BusyRefusals::shed`] with item 65 whose abort is
    /// `test_unresponsive_with_bridge` — an inert-door handle that clones
    /// the REAL peer bridge `Weak` — and NO pre-sever of peer 65. The 50 ms
    /// abort wait times out (the inert door has no relay), but
    /// `ensure_bridge_eof` shuts the live bridge write side directly; the
    /// cap + empty-pool arm then reaps item 65 inline on the calling thread
    /// with a confirmed-EOF drain. The call must return in `< 150 ms`, the
    /// 500 ms watchdog must never fire, item 65's guard count reaches 0, and
    /// the 64 fillers stay queued at exactly the cap. A regression to the old
    /// eviction/inline-without-EOF path either blocks in the EqualReader
    /// drop (watchdog severs peer 65 at 500 ms and the timing/fired asserts
    /// fail) or evicts a filler (queue length/count asserts fail).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r11_full_shed_queue_overflow_direct_bridge_eof_does_not_block() {
        const ID_FILLER_BASE: u64 = 9_011_000;
        const ID_ITEM65: u64 = 9_011_065;
        let server = BoundServer::bind("127.0.0.1:0").expect("bind r11 server");
        let port = server.address().port();
        let tracker = Arc::new(ConnectionInFlight::new());
        let mut busy = BusyRefusals::default();
        busy.shed_reaper.fail_spawn = true;

        // 64 cap fillers: real lazy request bundles (so the queue holds real
        // Request/writer state and the later worker drain is meaningful) but
        // bridge-LESS synthetic abort handles, so purge_eof retains every one
        // and the direct-EOF selector can only match item 65's tooth.
        let mut clients = Vec::new();
        let mut real_aborts = Vec::new();
        for i in 0..MAX_SHED_QUEUE {
            let path = format!("/api/r11-overflow-filler-{i}");
            let (client, request, abort) = r10_lazy_request(&server, port, &path);
            clients.push(client);
            real_aborts.push(abort.clone());
            let item = ShedItem {
                guarded: Some(GuardedRequest::test_wrap_tracked(
                    request,
                    &tracker,
                    ID_FILLER_BASE + i as u64,
                )),
                abort: TransportAbort::test_unresponsive(ID_FILLER_BASE + i as u64),
            };
            assert!(
                busy.shed_reaper.try_push_back(item).is_ok(),
                "the 64 r11 cap fillers fit the strict cap"
            );
        }
        assert_eq!(busy.shed_reaper.queue_len(), MAX_SHED_QUEUE);
        assert!(busy.shed_reaper.threads.is_empty());
        for i in 0..MAX_SHED_QUEUE {
            assert_eq!(tracker.count(ID_FILLER_BASE + i as u64), 1);
        }

        // Item 65: a real lazy peer whose tooth handle has an inert door but
        // clones the live bridge Weak (the exact production gate shape minus
        // the serviced ask queue).
        let (client65, request65, real_abort65) =
            r10_lazy_request(&server, port, "/api/r11-overflow-item65");
        clients.push(client65);
        real_aborts.push(real_abort65.clone());
        let guarded65 = GuardedRequest::test_wrap_tracked(request65, &tracker, ID_ITEM65);
        let tooth65 = real_abort65.test_unresponsive_with_bridge(ID_ITEM65);

        let (watchdog_fired, watch_done, watch_handle) =
            r12_sever_watchdog(real_abort65.clone(), Duration::from_millis(500));
        let shed_start = Instant::now();
        busy.shed(guarded65, &tooth65, "r11-overflow-direct-eof");
        let shed_elapsed = shed_start.elapsed();
        r12_watchdog_finish(&watch_done, watch_handle);

        assert!(
            shed_elapsed < Duration::from_millis(150),
            "direct bridge-EOF inline reap must not block; took {shed_elapsed:?}"
        );
        assert!(
            !watchdog_fired.load(AtomicOrdering::Acquire),
            "the 500 ms r11 watchdog must not fire (shed returned promptly)"
        );
        assert!(
            tooth65.bridge_eof(),
            "the tooth's ensure_bridge_eof published EOF after shutting the live bridge"
        );
        assert_eq!(
            tracker.count(ID_ITEM65),
            0,
            "item 65 was reaped inline via confirmed direct bridge EOF"
        );
        assert_eq!(
            busy.shed_reaper.queue_len(),
            MAX_SHED_QUEUE,
            "the 64 cap fillers survive the item-65 inline reap (no eviction)"
        );
        for i in 0..MAX_SHED_QUEUE {
            assert_eq!(
                tracker.count(ID_FILLER_BASE + i as u64),
                1,
                "filler {i} remains parked with its guard held"
            );
        }

        // Clean teardown without the ShedItem Drop fallback doing 64 blocking
        // inline writer drops: scale the real 4-worker pool while the filler
        // bridges are still open (workers block in their lazy drains), then
        // sever every REAL filler bridge so all drains unblock and the pool
        // chews through the queue; bounded-close joins the workers.
        busy.shed_reaper.fail_spawn = false;
        let spawn_deadline = Instant::now() + Duration::from_secs(5);
        while busy.shed_reaper.threads.len() < SHED_REAPERS && Instant::now() < spawn_deadline {
            busy.shed_reaper.ensure_reaper_capacity();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            busy.shed_reaper.threads.len(),
            SHED_REAPERS,
            "the filler queue scales the pool to its hard cap"
        );
        for (i, abort) in real_aborts.iter().take(MAX_SHED_QUEUE).enumerate() {
            assert!(
                abort.abort_within(Duration::from_secs(5)),
                "r11 filler {i} real bridge severs"
            );
        }
        // Item 65's bridge was shut directly by the tooth; drive the real
        // gate too so the relay releases its Open/peer entry promptly.
        let _ = real_abort65.abort_within(Duration::from_secs(5));

        let drain_deadline = Instant::now() + Duration::from_secs(15);
        let mut all_drained = false;
        while Instant::now() < drain_deadline {
            let fillers_done =
                (0..MAX_SHED_QUEUE).all(|i| tracker.count(ID_FILLER_BASE + i as u64) == 0);
            if fillers_done && tracker.count(ID_ITEM65) == 0 {
                all_drained = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            all_drained,
            "all 64 filler bundles drained after their bridges sever"
        );
        assert!(
            busy.shed_reaper
                .close_by(Instant::now() + Duration::from_secs(10)),
            "the fully-drained r11 pool joins all four reapers"
        );

        drop(clients);
        drop(busy);
        drop(server);
    }

    /// R13 F3(a): a gate that is already `Severed` but carries NO bridge weak
    /// and whose `bridge_eof` flag is still `false` is NOT confirmed bridge
    /// EOF. `BusyRefusals::shed` must park the bundle through the bounded
    /// unconfirmed loop (here the queue is empty, so the strict push admits
    /// it and the call returns) rather than taking the old `severed ||`
    /// shortcut into the confirmed-EOF inline-reap branch. With the
    /// `fail_spawn` seam holding the worker count at zero, the old shortcut
    /// would call `ShedItem::reap()` on THIS thread and block forever in the
    /// real lazy request's `EqualReader` drain (its bridge is still open);
    /// the R13 code parks the item deterministically and returns promptly.
    #[test]
    fn r13_shed_severed_bridge_less_gate_is_not_confirmed_eof() {
        const ID_F3A: u64 = 9_013_001;
        let server = BoundServer::bind("127.0.0.1:0").expect("bind r13 f3a server");
        let port = server.address().port();
        let tracker = Arc::new(ConnectionInFlight::new());
        let mut busy = BusyRefusals::default();
        busy.shed_reaper.fail_spawn = true;

        let (client, request, real_abort) =
            r10_lazy_request(&server, port, "/api/r13-f3a-severed-bridge-less");
        let guarded = GuardedRequest::test_wrap_tracked(request, &tracker, ID_F3A);
        let tooth = TransportAbort::test_severed_bridge_less(ID_F3A);

        // The exact F3(a) harness shape: severed gate, no bridge, EOF false.
        assert!(
            tooth.abort_within(Duration::from_millis(50)),
            "the pre-severed bridge-less tooth reports severed immediately"
        );
        assert!(!tooth.bridge_eof(), "severed must not imply bridge EOF");
        assert!(
            !tooth.ensure_bridge_eof(),
            "a bridge-less gate cannot confirm EOF"
        );
        assert!(!tooth.bridge_eof());

        let shed_start = Instant::now();
        busy.shed(guarded, &tooth, "r13-f3a-severed-bridge-less");
        assert!(
            shed_start.elapsed() < Duration::from_millis(500),
            "the unconfirmed bundle must be parked, not inline-reaped/blocked; took {:?}",
            shed_start.elapsed()
        );

        assert_eq!(
            busy.shed_reaper.queue_len(),
            1,
            "the single unconfirmed bundle is parked in the strict queue"
        );
        assert_eq!(
            tracker.count(ID_F3A),
            1,
            "the queued item still owns its in-flight guard (no inline reap)"
        );
        assert!(
            !tooth.bridge_eof(),
            "the parked tooth still has no confirmed EOF"
        );

        // Cleanup: sever the REAL bridge backing the lazy Request, then allow
        // one reaper to pop and drain the parked bundle.
        assert!(
            real_abort.abort_within(Duration::from_secs(5)),
            "the real lazy peer abort severs and tears down its bridge"
        );
        busy.shed_reaper.fail_spawn = false;
        busy.shed_reaper.ensure_reaper_capacity();
        let drain_deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < drain_deadline && tracker.count(ID_F3A) != 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            tracker.count(ID_F3A),
            0,
            "the parked bundle is reaped after the real bridge reached EOF"
        );
        assert!(
            busy.shed_reaper
                .close_by(Instant::now() + Duration::from_secs(10)),
            "the single reaper joins after the queue drains"
        );

        drop(client);
        drop(busy);
        drop(server);
    }

    /// R13 F2: with the strict cap already holding 64 bridge-less-unconfirmed
    /// filler entries, a 65th `busy.shed` call (also unconfirmed) must never
    /// observe or produce `waiting.len() > 64`: a monitor samples the shared
    /// queue throughout the call and records the peak. The shed loop spawns
    /// reapers, whose pops free slots; the 65th bundle is admitted only once a
    /// slot exists (queue then stays <= 64). Severing all 65 REAL lazy bridges
    /// unblocks the blocked writer drains and the pool drains every bundle.
    #[test]
    // Concurrency scenario with a 64-filler harness + peak monitor + cleanup;
    // kept as one deterministic acceptance tooth.
    #[allow(clippy::too_many_lines)]
    fn r13_shed_full_unconfirmed_queue_caps_at_64_and_unblocks_on_pop() {
        const ID_F2_BASE: u64 = 9_013_100;
        const ID_F2_ITEM65: u64 = 9_013_165;
        let server = BoundServer::bind("127.0.0.1:0").expect("bind r13 f2 server");
        let port = server.address().port();
        let tracker = Arc::new(ConnectionInFlight::new());
        let mut busy = BusyRefusals::default();

        // Peak sampler on the live shared queue state (runs before/during/after
        // the measured `shed` call).
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop_monitor = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let monitor_shared = Arc::clone(&busy.shed_reaper.shared);
        let peak_for_monitor = Arc::clone(&peak);
        let stop_for_monitor = Arc::clone(&stop_monitor);
        let monitor = std::thread::spawn(move || {
            while !stop_for_monitor.load(std::sync::atomic::Ordering::Relaxed) {
                let len = monitor_shared
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .waiting
                    .len();
                peak_for_monitor.fetch_max(len, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        // Let the monitor sample the static full queue before the 65th shed.
        std::thread::sleep(Duration::from_millis(30));

        // 64 cap fillers: real lazy request bundles (meaningful drain later)
        // with bridge-LESS synthetic aborts, pushed through the strict API.
        let mut clients = Vec::new();
        let mut real_aborts = Vec::new();
        for i in 0..MAX_SHED_QUEUE {
            let path = format!("/api/r13-f2-filler-{i}");
            let (client, request, abort) = r10_lazy_request(&server, port, &path);
            clients.push(client);
            real_aborts.push(abort.clone());
            let item = ShedItem {
                guarded: Some(GuardedRequest::test_wrap_tracked(
                    request,
                    &tracker,
                    ID_F2_BASE + i as u64,
                )),
                abort: TransportAbort::test_unresponsive(ID_F2_BASE + i as u64),
            };
            assert!(
                busy.shed_reaper.try_push_back(item).is_ok(),
                "the 64 r13-f2 fillers fit the strict cap"
            );
        }
        assert_eq!(busy.shed_reaper.queue_len(), MAX_SHED_QUEUE);

        // The 65th bundle enters through the production `BusyRefusals::shed`
        // path with a bridge-less, never-severed tooth: strictly unconfirmed.
        let (client65, request65, real_abort65) =
            r10_lazy_request(&server, port, "/api/r13-f2-item65");
        clients.push(client65);
        real_aborts.push(real_abort65.clone());
        let guarded65 = GuardedRequest::test_wrap_tracked(request65, &tracker, ID_F2_ITEM65);
        let tooth65 = TransportAbort::test_unresponsive(ID_F2_ITEM65);

        let shed_start = Instant::now();
        busy.shed(guarded65, &tooth65, "r13-f2-full-unconfirmed-cap");
        let shed_elapsed = shed_start.elapsed();
        assert!(
            shed_elapsed < Duration::from_secs(2),
            "the cap loop must admit item65 within a few 10 ms slot waits; took {shed_elapsed:?}"
        );

        stop_monitor.store(true, std::sync::atomic::Ordering::Release);
        monitor
            .join()
            .expect("the cap monitor thread must not panic");
        let peak_seen = peak.load(std::sync::atomic::Ordering::Acquire);
        assert_eq!(
            peak_seen, MAX_SHED_QUEUE,
            "the monitor must sample the static strict-full queue (peak={peak_seen})"
        );
        assert!(
            peak_seen <= MAX_SHED_QUEUE,
            "the shared waiting queue must NEVER exceed 64 (observed peak {peak_seen})"
        );
        assert!(
            busy.shed_reaper.queue_len() <= MAX_SHED_QUEUE,
            "post-shed queue length stays within the strict cap"
        );
        // Every bundle's in-flight guard is still held: active workers are
        // blocked in lazy drains on still-open real bridges; queued items wait.
        for i in 0..MAX_SHED_QUEUE {
            assert_eq!(
                tracker.count(ID_F2_BASE + i as u64),
                1,
                "filler {i} guard held before bridge EOF"
            );
        }
        assert_eq!(
            tracker.count(ID_F2_ITEM65),
            1,
            "item65 guard held after admission"
        );

        // Unblock every real lazy drain: sever all 65 live relay aborts.
        for (i, abort) in real_aborts.iter().enumerate() {
            assert!(
                abort.abort_within(Duration::from_secs(5)),
                "r13-f2 real abort {i} severs its bridge"
            );
        }

        let drain_deadline = Instant::now() + Duration::from_secs(20);
        let mut all_drained = false;
        while Instant::now() < drain_deadline {
            let fillers_done =
                (0..MAX_SHED_QUEUE).all(|i| tracker.count(ID_F2_BASE + i as u64) == 0);
            if fillers_done && tracker.count(ID_F2_ITEM65) == 0 {
                all_drained = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            all_drained,
            "all 65 bundles drained after their real bridges reached EOF"
        );
        assert!(
            busy.shed_reaper
                .close_by(Instant::now() + Duration::from_secs(10)),
            "the r13-f2 pool joins all reapers after the queue drains"
        );

        drop(clients);
        drop(busy);
        drop(server);
    }

    /// R14 M2 tooth (a): with the strict 64-entry queue full of
    /// bridge-less-unconfirmed filler bundles and `fail_spawn = true` (zero
    /// worker threads), a 65th `BusyRefusals::shed` call whose tooth door is
    /// halted while `queue_len() == 64` must take the R14 shutdown branch and
    /// return inside 300 ms — abandoning the pending 65th bundle instead of
    /// parking on the slot condvar behind a full, spawn-less pool. The 64
    /// fillers stay queued (the shutdown branch never grows the queue past
    /// 64). Cleanup severs the 64 real lazy bridges and lets spawned reapers
    /// drain the fillers through the proven reap path.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r14_shed_full_unconfirmed_queue_exits_promptly_on_door_halt() {
        const ID_R14A_BASE: u64 = 9_014_100;
        const ID_R14A_ITEM65: u64 = 9_014_165;
        let server = BoundServer::bind("127.0.0.1:0").expect("bind r14 m2a server");
        let port = server.address().port();
        let tracker = Arc::new(ConnectionInFlight::new());
        let mut busy = BusyRefusals::default();
        busy.shed_reaper.fail_spawn = true;

        // 64 cap fillers: real lazy request bundles (real open bridges back
        // them) paired with bridge-LESS synthetic aborts — the exact R13 F2
        // harness shape.
        let mut clients = Vec::new();
        let mut real_aborts = Vec::new();
        for i in 0..MAX_SHED_QUEUE {
            let path = format!("/api/r14-m2a-filler-{i}");
            let (client, request, abort) = r10_lazy_request(&server, port, &path);
            clients.push(client);
            real_aborts.push(abort);
            let item = ShedItem {
                guarded: Some(GuardedRequest::test_wrap_tracked(
                    request,
                    &tracker,
                    ID_R14A_BASE + i as u64,
                )),
                abort: TransportAbort::test_unresponsive(ID_R14A_BASE + i as u64),
            };
            assert!(
                busy.shed_reaper.try_push_back(item).is_ok(),
                "the 64 r14-m2a fillers fit the strict cap"
            );
        }
        assert_eq!(busy.shed_reaper.queue_len(), MAX_SHED_QUEUE);

        // The 65th bundle enters through the production `shed` path with a
        // synthetic tooth whose INERT door is halted deterministically. The
        // queue is provably at cap (64) when the halt fires; the door has no
        // relay thread attached, so the hook has no production side effects.
        let (client65, request65, real_abort65) =
            r10_lazy_request(&server, port, "/api/r14-m2a-item65");
        clients.push(client65);
        real_aborts.push(real_abort65);
        let guarded65 = GuardedRequest::test_wrap_tracked(request65, &tracker, ID_R14A_ITEM65);
        let tooth65 = TransportAbort::test_unresponsive(ID_R14A_ITEM65);
        tooth65.test_halt_door();
        assert!(
            tooth65.door_halted(),
            "the R14 test hook arms the inert door"
        );

        let shed_start = Instant::now();
        busy.shed(guarded65, &tooth65, "r14-m2a-halt-door-full-cap");
        let shed_elapsed = shed_start.elapsed();
        assert!(
            shed_elapsed < Duration::from_millis(300),
            "the shutdown branch must exit the cap loop within 300 ms; took {shed_elapsed:?}"
        );
        assert_eq!(
            busy.shed_reaper.queue_len(),
            MAX_SHED_QUEUE,
            "the 65th pending bundle is abandoned, not admitted; queue stays at 64"
        );
        // The abandoned 65th guard is forgotten by design (its count stays 1);
        // every queued filler still owns its in-flight guard.
        assert_eq!(tracker.count(ID_R14A_ITEM65), 1);
        for i in 0..MAX_SHED_QUEUE {
            assert_eq!(
                tracker.count(ID_R14A_BASE + i as u64),
                1,
                "filler {i} guard still held while queued"
            );
        }

        // Cleanup: sever all 65 REAL bridges (the forgotten item65 Request
        // leaks its tiny_http stream by design; severing closes the relay
        // side), then spawn workers and drain the 64 queued fillers through
        // the normal reap path once their lazy drains see EOF.
        for (i, abort) in real_aborts.iter().enumerate() {
            assert!(
                abort.abort_within(Duration::from_secs(5)),
                "r14-m2a real abort {i} severs its bridge"
            );
        }
        busy.shed_reaper.fail_spawn = false;
        // Scale the full production pool (4 workers) so the 64 severed
        // fillers drain in parallel rather than through one sequential reap.
        for _ in 0..SHED_REAPERS {
            busy.shed_reaper.ensure_reaper_capacity();
        }
        let drain_deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < drain_deadline {
            if (0..MAX_SHED_QUEUE).all(|i| tracker.count(ID_R14A_BASE + i as u64) == 0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        for i in 0..MAX_SHED_QUEUE {
            assert_eq!(
                tracker.count(ID_R14A_BASE + i as u64),
                0,
                "filler {i} reaped after its real bridge reached EOF"
            );
        }
        assert!(
            busy.shed_reaper
                .close_by(Instant::now() + Duration::from_secs(10)),
            "the r14-m2a pool joins all reapers after the filler queue drains"
        );

        drop(clients);
        drop(busy);
        drop(server);
    }

    /// R14 M2 tooth (b): a zero-worker [`ShedReaper`] (`fail_spawn = true`)
    /// holding one real lazy request bundle paired with a bridge-less
    /// unconfirmed abort must make `close_by(now + 50 ms)` run the bounded
    /// purge/poll/expiry loop, drain-and-abandon the item at the deadline,
    /// and return `false` in under 300 ms. Dropping the closed reaper must not
    /// re-enter teardown or hang; a standalone unconfirmed `ShedItem` drop
    /// exercises the rewritten EOF-guarded `Drop` (forget branch) and returns
    /// immediately instead of blocking on the open lazy bridge.
    #[test]
    fn r14_shed_reaper_zero_worker_close_by_abandons_unconfirmed_without_hang() {
        const ID_R14B_QUEUED: u64 = 9_014_201;
        const ID_R14B_DROPPED: u64 = 9_014_202;
        let server = BoundServer::bind("127.0.0.1:0").expect("bind r14 m2b server");
        let port = server.address().port();
        let tracker = Arc::new(ConnectionInFlight::new());

        let (client_queued, request_queued, real_abort_queued) =
            r10_lazy_request(&server, port, "/api/r14-m2b-queued");
        let guarded_queued =
            GuardedRequest::test_wrap_tracked(request_queued, &tracker, ID_R14B_QUEUED);

        let mut reaper = ShedReaper::new();
        reaper.fail_spawn = true;
        let queued_item = ShedItem {
            guarded: Some(guarded_queued),
            abort: TransportAbort::test_unresponsive(ID_R14B_QUEUED),
        };
        assert!(reaper.try_push_back(queued_item).is_ok());
        assert_eq!(reaper.queue_len(), 1);
        assert!(!reaper.is_closed(), "a fresh reaper is not closed");

        // Standalone bundle for the ShedItem::drop guard tooth.
        let (client_dropped, request_dropped, real_abort_dropped) =
            r10_lazy_request(&server, port, "/api/r14-m2b-drop");
        let guarded_dropped =
            GuardedRequest::test_wrap_tracked(request_dropped, &tracker, ID_R14B_DROPPED);
        let standalone = ShedItem {
            guarded: Some(guarded_dropped),
            abort: TransportAbort::test_unresponsive(ID_R14B_DROPPED),
        };

        let close_start = Instant::now();
        let drained = reaper.close_by(Instant::now() + Duration::from_millis(50));
        let close_elapsed = close_start.elapsed();
        assert!(
            !drained,
            "zero-worker close with an unconfirmed item must report false after the deadline"
        );
        assert!(
            close_elapsed < Duration::from_millis(300),
            "zero-worker close_by must be bounded by its deadline; took {close_elapsed:?}"
        );
        assert_eq!(
            reaper.queue_len(),
            0,
            "the expiry path drains the waiting queue (items abandoned)"
        );
        assert!(reaper.is_closed(), "close_by marks the reaper closed");

        let reaper_drop_start = Instant::now();
        drop(reaper);
        assert!(
            reaper_drop_start.elapsed() < Duration::from_millis(300),
            "dropping the closed zero-worker reaper must not hang"
        );

        let item_drop_start = Instant::now();
        drop(standalone);
        assert!(
            item_drop_start.elapsed() < Duration::from_millis(300),
            "ShedItem::drop on an unconfirmed open bridge must take the forget \
             branch and return immediately; took {:?}",
            item_drop_start.elapsed()
        );

        // The two forgotten guards remain counted by design; release the real
        // relay bridges and the server so no relay thread/fd outlives the test.
        assert!(
            real_abort_queued.abort_within(Duration::from_secs(5)),
            "r14-m2b queued real abort severs"
        );
        assert!(
            real_abort_dropped.abort_within(Duration::from_secs(5)),
            "r14-m2b dropped real abort severs"
        );
        drop(client_queued);
        drop(client_dropped);
        drop(server);
    }

    /// Rev 1: over HTTP, a stream from an address that holds its share of
    /// the stream slots is 503 `too many streams from this address` (not
    /// the all-taken 503), and once one is given back the next reaches its
    /// handler (here the read guard, 401 without the token).
    #[test]
    fn a_stream_past_its_addresss_share_is_503_over_http() {
        use std::net::{IpAddr, Ipv4Addr};
        let streams = Slots::counting_loopback(stream::SSE_SLOTS, 1);
        let port = serving_on(Some("secret"), Slots::new(1), Arc::clone(&streams));
        let held = Slots::take_from(&streams, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)))
            .expect("this address's one stream");
        let (status, body) = raw_status(port, "/api/stream", "Authorization: Bearer secret\r\n");
        assert_eq!(status, 503, "{body}");
        assert!(
            body.contains("too many streams from this address"),
            "{body}"
        );
        assert!(!body.contains("at once"), "{body}");
        drop(held);
        let (status, body) = raw_status(port, "/api/stream", "");
        assert_eq!(status, 401, "the stream reached the read guard: {body}");
    }

    /// One raw GET to `port`: the status and the body.
    fn raw_status(port: u16, path: &str, headers: &str) -> (u16, String) {
        use std::io::{Read, Write};
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        client
            .write_all(
                format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{headers}Connection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .expect("send");
        let mut answer = String::new();
        let _ = client.read_to_string(&mut answer);
        let status = answer
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        (status, answer)
    }

    /// Issue #91: a stream takes one of the stream slots, never one of the
    /// requests' (`MAX_IN_FLIGHT`): with every request slot taken a stream
    /// still reaches its handler (here the read guard, which refuses it
    /// without the token), and with every stream slot taken a stream is
    /// 503 while the other requests are served.
    #[test]
    fn streams_take_their_own_slots_never_the_requests() {
        assert_eq!(stream::SSE_SLOTS, 64);
        assert_eq!(MAX_IN_FLIGHT, 16);
        // Two stream slots: a slot is freed only after its answer is read,
        // so a second stream sent at once may find the first still held.
        let no_requests = serving_slots(Some("secret"), 0, 2);
        let (status, body) = raw_status(no_requests, "/api/overview", "");
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("too many requests"), "{body}");
        let (status, body) = raw_status(no_requests, "/api/stream", "");
        assert_eq!(status, 401, "the stream reached the read guard: {body}");
        let (status, _) = raw_status(no_requests, "/api/stream?after_event_id=3", "");
        assert_eq!(status, 401);
        let no_streams = serving_slots(Some("secret"), 1, 0);
        let (status, body) = raw_status(
            no_streams,
            "/api/stream",
            "Authorization: Bearer secret\r\n",
        );
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("too many streams"), "{body}");
        // Review S1: a bad or doubled cursor is the caller's mistake, said
        // before the stream subscribes.
        // A slot each: one is freed only after its answer is read.
        let one_stream = serving_slots(Some("secret"), 0, 3);
        for path in [
            "/api/stream?after=x",
            "/api/stream?after=-1",
            "/api/stream?after=3&after_event_id=3",
        ] {
            let (status, body) = raw_status(one_stream, path, "Authorization: Bearer secret\r\n");
            assert_eq!(status, 400, "{path}: {body}");
        }
        let (status, body) = raw_status(no_streams, "/api/overview", "");
        assert_eq!(status, 401, "a request is still served: {body}");
    }

    /// A reload swaps both stream limits in one store, and an admission
    /// reads them once: from (64, 1) to (4, 4) with four slots held, one
    /// of them by the asking address, the old 64 never pairs with the new
    /// per-address 4, so the request is refused (every slot taken).
    #[test]
    fn an_admission_reads_both_reloaded_limits_from_one_snapshot() {
        use super::Busy;
        use super::reload::StreamLimits;
        use std::net::{IpAddr, Ipv4Addr};
        let streams = Slots::with_per_peer(64, Some(1));
        let far = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 7));
        let other = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 8));
        let mut held = vec![Slots::take_from(&streams, Some(far)).expect("its one")];
        held.extend(
            (0..3).map(|n| {
                Slots::take_from(&streams, None).unwrap_or_else(|_| panic!("loopback {n}"))
            }),
        );
        assert_eq!(
            Slots::take_from(&streams, Some(far)).err(),
            Some(Busy::Peer),
            "(64, 1): the address holds its one"
        );
        streams.set_limits(StreamLimits {
            slots: 4,
            per_peer: 4,
        });
        assert_eq!(streams.limits(), (4, Some(4)));
        assert_eq!(
            Slots::take_from(&streams, Some(far)).err(),
            Some(Busy::All),
            "(4, 4): every slot is taken"
        );
        assert_eq!(
            Slots::take_from(&streams, Some(other)).err(),
            Some(Busy::All)
        );
        held.pop();
        assert!(
            Slots::take_from(&streams, Some(far)).is_ok(),
            "one given back"
        );
        // Slots with no per-address limit keep none through a reload.
        let requests = Slots::new(8);
        requests.set_limits(StreamLimits {
            slots: 2,
            per_peer: 1,
        });
        assert_eq!(requests.limits(), (2, None));
    }

    /// Task #574: one client address that is not loopback holds at most
    /// `STREAMS_PER_PEER` stream slots, so it cannot take all 64; its
    /// refusal is its own (`Busy::Peer`), other addresses are served, a
    /// slot given back is its address's again, and loopback (the owner's
    /// own machine: the 64-stream tests) counts only toward the 64.
    #[test]
    fn one_far_address_holds_at_most_its_share_of_the_stream_slots() {
        use super::Busy;
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        assert_eq!(stream::STREAMS_PER_PEER, 16);
        let streams = Slots::with_per_peer(stream::SSE_SLOTS, Some(stream::STREAMS_PER_PEER));
        let far = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 7));
        let other = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 8));
        let mut held: Vec<_> = (0..stream::STREAMS_PER_PEER)
            .map(|n| Slots::take_from(&streams, Some(far)).unwrap_or_else(|_| panic!("{n}")))
            .collect();
        assert_eq!(
            Slots::take_from(&streams, Some(far)).err(),
            Some(Busy::Peer),
            "the 17th from one address"
        );
        // The same address as an IPv4-mapped IPv6 one is the same address.
        let mapped = IpAddr::V6(Ipv4Addr::new(192, 168, 31, 7).to_ipv6_mapped());
        assert_eq!(
            Slots::take_from(&streams, Some(mapped)).err(),
            Some(Busy::Peer)
        );
        assert_eq!(
            streams.taken.load(std::sync::atomic::Ordering::Acquire),
            stream::STREAMS_PER_PEER,
            "a refusal holds no shared slot"
        );
        let beside = Slots::take_from(&streams, Some(other)).expect("another address");
        held.pop();
        let again = Slots::take_from(&streams, Some(far)).expect("a slot given back");
        // Loopback fills every slot left, uncapped by address.
        let loopback: Vec<_> = (0..stream::SSE_SLOTS - stream::STREAMS_PER_PEER - 1)
            .map(|n| {
                let peer = if n % 2 == 0 {
                    IpAddr::V4(Ipv4Addr::LOCALHOST)
                } else {
                    IpAddr::V6(Ipv6Addr::LOCALHOST)
                };
                Slots::take_from(&streams, Some(peer)).unwrap_or_else(|_| panic!("{n}"))
            })
            .collect();
        assert_eq!(
            Slots::take_from(&streams, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).err(),
            Some(Busy::All),
            "the 65th stream"
        );
        assert_eq!(
            Slots::take_from(&streams, Some(other)).err(),
            Some(Busy::All)
        );
        drop((held, beside, again, loopback));
        assert_eq!(streams.taken.load(std::sync::atomic::Ordering::Acquire), 0);
        assert!(
            streams
                .peers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "every address's count is given back"
        );
        // The requests' slots count no address.
        let requests = Slots::new(2);
        let _a = Slots::take_from(&requests, Some(far)).expect("one");
        let _b = Slots::take_from(&requests, Some(far)).expect("two");
        assert!(Slots::take(&requests).is_none());
    }

    const MASTER: &str = "/api/master/message";

    /// `POST /api/master/message` has the input's guards in its order, and
    /// its body is a text, a mode and a key, or a probe, nothing else.
    #[test]
    fn the_master_messages_path_has_the_inputs_guards() {
        let answer = exchange(
            Some("secret"),
            "",
            None,
            &format!("GET {MASTER} HTTP/1.1\r\n{SCRIPT}Connection: close\r\n\r\n"),
        );
        assert_eq!(answer.status, 405, "{answer:?}");
        let body = r#"{"text":"hello","key":"m-1"}"#;
        let cross = "Host: 127.0.0.1:PORT\r\nOrigin: http://evil.example\r\n\
                     Content-Type: application/json\r\n";
        assert_eq!(post(None, "", None, MASTER, cross, body).status, 403);
        let plain = "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
                     Content-Type: text/plain\r\n";
        assert_eq!(
            post(Some("secret"), "", None, MASTER, plain, body).status,
            415
        );
        let huge = format!(r#"{{"text":"{}","key":"m"}}"#, "x".repeat(MAX_INPUT_BODY));
        assert_eq!(
            post(Some("secret"), "", None, MASTER, SCRIPT, &huge).status,
            413
        );
        for (bad, why) in [
            (r#"{"text":"hi"}"#, "no key"),
            (r#"{"text":"   ","key":"k"}"#, "a blank text"),
            (r#"{"text":"a\u001b[2J","key":"k"}"#, "an escape"),
            (
                r#"{"text":"hi","key":"k","mode":"shout"}"#,
                "an unknown mode",
            ),
            (
                r#"{"text":"hi","key":"k","session":"session_worker_a"}"#,
                "a session",
            ),
            (r#"{"probe":true,"text":"hi"}"#, "a probe with a text"),
            (
                r#"{"probe":true,"context":{"kind":"feature","id":"cap-web-dashboard"}}"#,
                "a probe with a context",
            ),
            (
                r#"{"text":"hi","key":"k","context":{"kind":"feature","id":"  "}}"#,
                "a blank feature id",
            ),
            (
                r#"{"text":"hi","key":"k","context":{"kind":"friction","bucket":""}}"#,
                "a blank friction bucket",
            ),
            (
                r#"{"text":"hi","key":"k","context":{"kind":"alert","id":" "}}"#,
                "a blank alert id",
            ),
            (
                r#"{"text":"hi","key":"k","context":{"kind":"mission","id":0}}"#,
                "a mission id of zero",
            ),
            (
                r#"{"text":"hi","key":"k","context":{"kind":"mission","id":-3}}"#,
                "a negative mission id",
            ),
            (
                r#"{"text":"hi","key":"k","context":{"kind":"feature","id":"a","extra":1}}"#,
                "an unknown context field",
            ),
            (
                r#"{"text":"hi","key":"k","context":{"kind":"nonsense","id":"a"}}"#,
                "an unknown context kind",
            ),
        ] {
            let answer = post(Some("secret"), "", None, MASTER, SCRIPT, bad);
            assert_eq!(answer.status, 400, "{why}: {answer:?}");
        }
        let long = format!(
            r#"{{"text":"{}","key":"k"}}"#,
            "x".repeat(MAX_INPUT_TEXT + 1)
        );
        assert_eq!(
            post(Some("secret"), "", None, MASTER, SCRIPT, &long).status,
            400
        );
        let reached = post(Some("secret"), "", None, MASTER, SCRIPT, body);
        assert_eq!(reached.status, 500, "{reached:?}");
        assert_eq!(reached.body["error"], "SPAWN_DATABASE_URL is not set");
        // A valid anchor passes validation and reaches the writer (which
        // has no database here), so the prefix is the store's to record.
        let anchored = post(
            Some("secret"),
            "",
            None,
            MASTER,
            SCRIPT,
            r#"{"text":"why?","key":"m-context","context":{"kind":"feature",
                "id":"cap-web-dashboard","title":"Dashboard"}}"#,
        );
        assert_eq!(anchored.status, 500, "{anchored:?}");
        assert_eq!(anchored.body["error"], "SPAWN_DATABASE_URL is not set");
    }

    const PAUSE: &str = "/api/missions/6/pause";

    /// `POST /api/missions/<id>/pause` has the input's guards, an empty body
    /// is a pause without a reason, and anything but a reason is refused.
    #[test]
    fn the_missions_pause_path_takes_an_optional_reason_and_an_empty_body() {
        let answer = exchange(
            Some("secret"),
            "",
            None,
            &format!("GET {PAUSE} HTTP/1.1\r\n{SCRIPT}Connection: close\r\n\r\n"),
        );
        assert_eq!(answer.status, 405, "{answer:?}");
        let cross = "Host: 127.0.0.1:PORT\r\nOrigin: http://evil.example\r\n\
                     Content-Type: application/json\r\n";
        assert_eq!(post(None, "", None, PAUSE, cross, "{}").status, 403);
        let plain = "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
                     Content-Type: text/plain\r\n";
        assert_eq!(
            post(Some("secret"), "", None, PAUSE, plain, "{}").status,
            415
        );
        for body in [r#"{"reason":"x","key":"k"}"#, r#"{"reason":5}"#] {
            let refused = post(Some("secret"), "", None, PAUSE, SCRIPT, body);
            assert_eq!(refused.status, 400, "{body}: {refused:?}");
        }
        for body in ["", "{}", r#"{"reason":"  "}"#] {
            let reached = post(Some("secret"), "", None, PAUSE, SCRIPT, body);
            assert_eq!(reached.status, 500, "{body}: {reached:?}");
            assert_eq!(reached.body["error"], "SPAWN_DATABASE_URL is not set");
        }
    }

    /// The page anchor is a closed ADT: every kind deserializes to its own
    /// variant, an unknown kind or field is refused, and its one-line prefix
    /// is the same bytes for the same anchor.
    #[test]
    fn a_master_context_is_a_closed_anchor_with_one_deterministic_prefix() {
        use super::MasterContext;
        let feature: MasterContext = serde_json::from_value(json!({
            "kind": "feature", "id": "cap-web-dashboard", "title": "Dashboard\n  panel"
        }))
        .expect("a feature anchor");
        assert_eq!(
            feature.prefix(),
            "[context: feature=cap-web-dashboard | Dashboard panel]\n"
        );
        let mission: MasterContext = serde_json::from_value(json!({
            "kind": "mission", "id": 7, "title": "Wave A1"
        }))
        .expect("a mission anchor");
        assert_eq!(mission.prefix(), "[context: mission=7 | Wave A1]\n");
        let friction: MasterContext = serde_json::from_value(json!({
            "kind": "friction", "bucket": "handoff_schema_reject"
        }))
        .expect("a friction anchor");
        assert_eq!(
            friction.prefix(),
            "[context: friction=handoff_schema_reject]\n"
        );
        let alert: MasterContext = serde_json::from_value(json!({
            "kind": "alert", "id": "source_main_red", "severity": "warning"
        }))
        .expect("an alert anchor");
        assert_eq!(
            alert.prefix(),
            "[context: alert=source_main_red | warning]\n"
        );
        assert_eq!(
            serde_json::to_value(&feature).expect("serialized"),
            json!({"kind": "feature", "id": "cap-web-dashboard", "title": "Dashboard\n  panel"})
        );
        for (body, why) in [
            (json!({"kind": "nonsense", "id": "a"}), "an unknown kind"),
            (json!({"kind": "feature"}), "no id"),
            (json!({"kind": "feature", "id": "a", "extra": 1}), "a field"),
        ] {
            assert!(
                serde_json::from_value::<MasterContext>(body).is_err(),
                "{why}"
            );
        }
        for (body, why) in [
            (json!({"kind": "feature", "id": "  "}), "a blank feature id"),
            (json!({"kind": "friction", "bucket": ""}), "a blank bucket"),
            (json!({"kind": "alert", "id": " "}), "a blank alert id"),
            (json!({"kind": "mission", "id": 0}), "a zero mission"),
            (json!({"kind": "mission", "id": -1}), "a negative mission"),
        ] {
            let context: MasterContext =
                serde_json::from_value(body).expect("deserializes before it is checked");
            assert!(context.validate().is_err(), "{why}");
        }
        // A long field stays one bounded line.
        let long: MasterContext = serde_json::from_value(json!({
            "kind": "feature", "id": "x".repeat(400)
        }))
        .expect("a long id");
        let prefix = long.prefix();
        assert_eq!(prefix, format!("[context: feature={}…]\n", "x".repeat(160)));
        assert_eq!(prefix.lines().count(), 1, "one line: {prefix}");
    }

    /// Issue #91, through the handler into the test database: a message to
    /// a supervisor that runs no execution wakes it (never 409), a retried
    /// POST makes nothing, every mode is taken, and another request under a
    /// used key is 409.
    #[test]
    fn a_master_message_wakes_a_stopped_supervisor_and_is_typed_once() {
        in_test_schema(|owner, store| {
            let commands = || {
                store
                    .commands_json("session_supervisor", 50, 120_000)
                    .expect("commands")
            };
            let to = |body: &str| {
                post(
                    Some("secret"),
                    "",
                    Some(owner.to_string()),
                    MASTER,
                    SCRIPT,
                    body,
                )
            };
            let probe = to(r#"{"probe":true}"#);
            assert_eq!(probe.status, 200, "{probe:?}");
            assert_eq!(probe.body["session_id"], "session_supervisor");
            assert_eq!(
                probe.body["modes"],
                json!(["auto", "steer", "queue", "restart"])
            );
            assert_eq!(commands(), json!([]), "a probe writes nothing");

            let body = r#"{"text":"Are you there?","key":"mm-1"}"#;
            let woke = to(body);
            assert_eq!(woke.status, 202, "{woke:?}");
            assert_eq!(woke.body["session_id"], "session_supervisor");
            assert_eq!(woke.body["principal"], "human");
            assert_eq!(woke.body["mode"], "auto");
            assert!(woke.body["wake_command_id"].is_i64(), "{woke:?}");
            assert!(woke.body["command_id"].is_i64());
            let again = to(body);
            assert_eq!(again.status, 202);
            assert_eq!(again.body["command_id"], woke.body["command_id"]);
            assert_eq!(again.body["wake_command_id"], woke.body["wake_command_id"]);
            let listed = commands();
            assert_eq!(listed.as_array().map(Vec::len), Some(2), "{listed}");
            // Newest first: the input after its wake.
            assert_eq!(listed[0]["action"], "input");
            assert_eq!(listed[0]["text"], "Are you there?");
            assert_eq!(listed[1]["action"], "start");
            let other = to(r#"{"text":"Something else","key":"mm-1"}"#);
            assert_eq!(other.status, 409, "{other:?}");

            execution_starts(store);
            for (mode, key) in [("queue", "mm-2"), ("steer", "mm-3"), ("restart", "mm-4")] {
                let answer = to(&format!(
                    r#"{{"text":"mode {mode}","key":"{key}","mode":"{mode}"}}"#
                ));
                assert_eq!(answer.status, 202, "{mode}: {answer:?}");
                assert_eq!(answer.body["mode"], mode);
            }
            let header = format!("{SCRIPT}Idempotency-Key: mm-5\r\n");
            let keyed = post(
                Some("secret"),
                "",
                Some(owner.to_string()),
                MASTER,
                &header,
                r#"{"text":"by header"}"#,
            );
            assert_eq!(keyed.status, 202, "{keyed:?}");
            let actions: Vec<String> = commands()
                .as_array()
                .expect("a list")
                .iter()
                .map(|command| command["action"].as_str().unwrap_or("?").to_string())
                .collect();
            // Newest first: by header (woken by restart's start, after its
            // pending stop: no wake of its own); restart's input, its own
            // start (the first start, still in flight, is older than the
            // stop that would end what it begins) and its stop; steer's
            // input and Esc; queue's input; the first input and its start.
            assert_eq!(
                actions,
                [
                    "input", "input", "start", "stop", "input", "key", "input", "input", "start"
                ]
                .map(str::to_string),
                "the newest first"
            );
            let listed = commands();
            let (restart_wake, restart_stop) = (
                listed[2]["command_id"].as_i64().expect("an id"),
                listed[3]["command_id"].as_i64().expect("an id"),
            );
            assert!(
                restart_wake > restart_stop,
                "the wake is newer than the stop"
            );
            // A page anchor is one deterministic line before the person's
            // words, as the supervisor reads them.
            let anchored = to(r#"{"text":"Why is it red?","key":"mm-anchor",
                    "context":{"kind":"alert","id":"source_main_red","severity":"warning"}}"#);
            assert_eq!(anchored.status, 202, "{anchored:?}");
            let listed = commands();
            assert_eq!(
                listed[0]["text"],
                "[context: alert=source_main_red | warning]\nWhy is it red?"
            );
        });
    }

    /// Issue #91: `POST /api/approvals/<session_id>/act` with `keys` and `text`,
    /// through the handler into the test database: each key its own
    /// command, a digit stored as `digit<n>`; refused 409 while nothing
    /// runs, and nothing recorded.
    #[test]
    fn an_act_presses_keys_and_types_text_into_a_running_engine_once() {
        in_test_schema(|owner, store| {
            const ACT: &str = "/api/approvals/session_supervisor/act";
            let commands = || {
                store
                    .commands_json("session_supervisor", 50, 120_000)
                    .expect("commands")
            };
            let to = |body: &str| {
                post(
                    Some("secret"),
                    "",
                    Some(owner.to_string()),
                    ACT,
                    SCRIPT,
                    body,
                )
            };
            let probe = to(r#"{"probe":true}"#);
            assert_eq!(probe.status, 200, "{probe:?}");
            assert!(
                probe.body["keys"]
                    .as_array()
                    .is_some_and(|keys| keys.contains(&json!("digit1")))
            );
            let stopped = to(r#"{"action":"keys","keys":["2"],"key":"act-1"}"#);
            assert_eq!(stopped.status, 409, "{stopped:?}");
            assert_eq!(commands(), json!([]), "nothing recorded");
            execution_starts(store);
            let body = r#"{"action":"keys","keys":["2","enter"],"key":"act-2"}"#;
            let pressed = to(body);
            assert_eq!(pressed.status, 202, "{pressed:?}");
            assert_eq!(pressed.body["keys"], json!(["digit2", "enter"]));
            assert_eq!(pressed.body["principal"], "human");
            let ids = pressed.body["command_ids"].clone();
            assert_eq!(ids.as_array().map(Vec::len), Some(2));
            assert_eq!(
                to(body).body["command_ids"],
                ids,
                "a retried POST presses once"
            );
            let typed = to(r#"{"action":"text","text":"use main","key":"act-3"}"#);
            assert_eq!(typed.status, 202, "{typed:?}");
            assert_eq!(typed.body["text"], "use main");
            let listed = commands();
            let listed: Vec<(String, String)> = listed
                .as_array()
                .expect("a list")
                .iter()
                .map(|command| {
                    (
                        command["action"].as_str().unwrap_or("?").to_string(),
                        command["text"].as_str().unwrap_or("?").to_string(),
                    )
                })
                .collect();
            assert_eq!(
                listed,
                [("input", "use main"), ("key", "enter"), ("key", "digit2")]
                    .map(|(a, b)| (a.to_string(), b.to_string()))
            );
            let unknown = post(
                Some("secret"),
                "",
                Some(owner.to_string()),
                "/api/approvals/session_never_seen/act",
                SCRIPT,
                r#"{"action":"keys","keys":["y"],"key":"act-4"}"#,
            );
            assert_eq!(unknown.status, 404, "{unknown:?}");
            for (bad, why) in [
                (
                    r#"{"action":"keys","keys":["f1"],"key":"k"}"#,
                    "a key outside the set",
                ),
                (r#"{"action":"approve","key":"k"}"#, "an unknown action"),
                (
                    r#"{"action":"allow","key":"k"}"#,
                    "an answer without its approval_id",
                ),
                (r#"{"keys":["y"],"key":"k"}"#, "no action"),
                (r#"{"action":"keys","keys":["y"]}"#, "no key"),
            ] {
                assert_eq!(to(bad).status, 400, "{why}");
            }
        });
    }

    /// The named-key path takes the digits of a numbered prompt (issue #91).
    #[test]
    fn a_persons_digit_key_reaches_the_test_database() {
        in_test_schema(|owner, store| {
            execution_starts(store);
            let answer = post(
                Some("secret"),
                "",
                Some(owner.to_string()),
                KEY,
                SCRIPT,
                r#"{"name":"3","key":"digit-1"}"#,
            );
            assert_eq!(answer.status, 202, "{answer:?}");
            assert_eq!(answer.body["key"], "digit3");
            let listed = store
                .commands_json("session_supervisor", 50, 120_000)
                .expect("commands");
            assert_eq!(listed[0]["text"], "digit3");
        });
    }

    /// Pairs of strings: (method, path) or (legacy, canonical).
    type Pairs = Vec<(String, String)>;

    /// The canonical routes and legacy aliases of docs/api.md: each table
    /// row `| GET | `<path>` |` or `| POST | `<path>` |`, and each alias row
    /// `| `<legacy>` | `<canonical>` |`.
    fn documented_routes(doc: &str) -> (Pairs, Pairs) {
        let quoted = |line: &str| -> Vec<String> {
            line.split('`')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect()
        };
        let mut routes = Vec::new();
        let mut aliases = Vec::new();
        for line in doc.lines() {
            for method in ["GET", "POST"] {
                if line.starts_with(&format!("| {method} | `")) {
                    routes.push((method.to_string(), quoted(line)[0].clone()));
                }
            }
            if line.starts_with("| `/api/") {
                let paths = quoted(line);
                aliases.push((paths[0].clone(), paths[1].clone()));
            }
        }
        (routes, aliases)
    }

    #[test]
    fn routes_match_docs_api_md() {
        let doc = include_str!("../../../docs/api.md");
        let (routes, aliases) = documented_routes(doc);
        let table: Vec<(String, String)> = super::ROUTES
            .iter()
            .map(|(method, path)| (method.to_string(), path.to_string()))
            .collect();
        assert_eq!(
            routes, table,
            "docs/api.md's route tables and serve.rs's ROUTES, in the same order"
        );
        let gets = super::ROUTES.iter().filter(|(m, _)| *m == "GET").count();
        let posts = super::ROUTES.iter().filter(|(m, _)| *m == "POST").count();
        assert_eq!((gets, posts), (35, 17));
        assert!(
            doc.contains(&format!(
                "serves {gets} GET route patterns and {posts} POST routes"
            )),
            "docs/api.md states the counts"
        );
        let legacy: Vec<(String, String)> = super::ALIASES
            .iter()
            .map(|(old, new)| (old.to_string(), new.to_string()))
            .collect();
        assert_eq!(
            aliases, legacy,
            "docs/api.md's alias table and serve.rs's ALIASES, in the same order"
        );
    }

    /// Issue #732: a read-only viewer reads the subscription center and
    /// changes nothing of it.
    #[test]
    fn a_read_only_viewer_cannot_change_subscriptions() {
        let now = super::auth_token::current_epoch_secs().expect("the clock");
        let (viewer, _) =
            super::auth_token::mint_viewer_token("secret", now, 60).expect("mint a viewer");
        let answer = post(
            Some("secret"),
            "",
            None,
            "/api/subscriptions/discover",
            &format!(
                "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\n\
                 Content-Type: application/json\r\n"
            ),
            "{}",
        );
        assert_eq!(answer.status, 403);
        assert_eq!(
            answer.body["error"],
            super::auth_token::READONLY_MUTATION_ERROR
        );
    }

    /// Issue #732's routes answer through the owner's token: a read, a
    /// zero-cost discovery with no providers named, a missing subscription,
    /// and a paid probe refused before anything costs money. Nothing the
    /// answer carries is credential-shaped.
    #[test]
    fn the_subscription_routes_answer_and_hold_no_credential() {
        let headers = "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n";
        let read = exchange(
            Some("secret"),
            "",
            None,
            &format!("GET /api/subscriptions HTTP/1.1\r\n{headers}Connection: close\r\n\r\n"),
        );
        assert_eq!(read.status, 200, "{:?}", read.body);
        let subscriptions = read.body["subscriptions"]
            .as_array()
            .unwrap_or_else(|| panic!("an array of subscriptions: {:?}", read.body));
        assert_eq!(
            read.body["counts"]["subscriptions"].as_u64(),
            Some(subscriptions.len() as u64)
        );
        assert_eq!(read.body["storage"]["durable"], true);
        let text = read.body.to_string();
        for forbidden in ["\"secret\":", "\"token\":", "\"credential\":"] {
            assert!(!text.contains(forbidden), "{forbidden} in {text}");
        }
        let discover = post(
            Some("secret"),
            "",
            None,
            "/api/subscriptions/discover",
            &format!("{headers}Content-Type: application/json\r\n"),
            r#"{"providers":[]}"#,
        );
        assert_eq!(discover.status, 200, "{:?}", discover.body);
        assert_eq!(discover.body["candidates"], json!([]));
        let missing = post(
            Some("secret"),
            "",
            None,
            "/api/subscriptions/nope/verify",
            &format!("{headers}Content-Type: application/json\r\n"),
            "{}",
        );
        assert_eq!(missing.status, 404);
        let paid = post(
            Some("secret"),
            "",
            None,
            "/api/subscriptions/nope/verify",
            &format!("{headers}Content-Type: application/json\r\n"),
            r#"{"probe":"paid"}"#,
        );
        assert_eq!(paid.status, 501);
        assert!(
            paid.body["error"]
                .as_str()
                .is_some_and(|error| error.contains("no paid connectivity probe"))
        );
    }

    /// Task #574: docs/architecture.md tells the workspace as it is. Every
    /// member of the workspace's Cargo.toml is named there (as `` `name` ``),
    /// the crate count it states is the members' count, `spawn serve` is
    /// said to be a control plane with `docs/api.md`'s POST count, and the
    /// stale claims (five crates, no `LISTEN/NOTIFY`, a read-only serve with
    /// one write, blake3/zstd) never come back.
    #[test]
    fn docs_architecture_md_names_every_workspace_crate_and_no_stale_claim() {
        let doc = include_str!("../../../docs/architecture.md");
        let manifest = include_str!("../../../Cargo.toml");
        let members: Vec<&str> = manifest
            .split_once("members = [")
            .and_then(|(_, rest)| rest.split_once(']'))
            .map(|(list, _)| list)
            .expect("the workspace's members list")
            .split(',')
            .filter_map(|entry| entry.trim().strip_prefix("\"crates/"))
            .filter_map(|entry| entry.strip_suffix('"'))
            .collect();
        assert!(!members.is_empty(), "the workspace's members");
        for member in &members {
            assert!(
                doc.contains(&format!("| `{member}` |")),
                "docs/architecture.md's crate table has no row for {member}"
            );
        }
        assert!(
            doc.contains(&format!("用 {} 个 Rust crate", members.len())),
            "docs/architecture.md states the crate count"
        );
        let posts = super::ROUTES.iter().filter(|(m, _)| *m == "POST").count();
        let gets = super::ROUTES.iter().filter(|(m, _)| *m == "GET").count();
        assert!(
            doc.contains("Thin Web + PWA 控制面"),
            "serve is a control plane"
        );
        // Both places that give serve's route counts (§1 and §7's `serve`
        // row) give ROUTES' counts, and no other count is given.
        let counts = format!("{gets} 个 GET 路由模式和 {posts} 个 POST 路由");
        assert_eq!(
            doc.matches(&counts).count(),
            2,
            "docs/architecture.md states serve's route counts twice as {counts:?}"
        );
        assert_eq!(doc.matches("个 GET 路由模式").count(), 2);
        assert_eq!(doc.matches("个 POST 路由").count(), 2);
        // spawn-host stores no blocks with blake3 or zstd (the backups'
        // zstd is spawn-cli's, and may be said elsewhere).
        let host_row = doc
            .lines()
            .find(|line| line.starts_with("| `spawn-host` |"))
            .expect("spawn-host's row");
        for stale in ["blake3", "zstd"] {
            assert!(!host_row.contains(stale), "spawn-host's row says {stale}");
        }
        assert!(doc.contains("pg_notify('spawn_events'"));
        assert!(doc.contains("deploy/gate-runner.sh"));
        assert!(doc.contains("轻通信多保活 · 事件同步 · 数据库隔离"));
        for stale in [
            "5 个 Rust crate",
            "没有 `LISTEN/NOTIFY`",
            "不是控制面",
            "唯一的写入",
            "只读看板",
            "blake3",
            "全部代码同步阻塞",
        ] {
            // The bare crate-count needle is a digit run: the current count
            // `用 15 个 Rust crate` contains `5 个 Rust crate` as a suffix.
            // Flag it only when the matched digit is not the tail of a larger
            // count, so a real regression to five crates still fails.
            let stale_present = if stale.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                doc.match_indices(stale).any(|(idx, _)| {
                    doc[..idx]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !c.is_ascii_digit())
                })
            } else {
                doc.contains(stale)
            };
            assert!(!stale_present, "docs/architecture.md says {stale:?} again");
        }
    }

    /// A path that fits `pattern`, each `<name>` filled with `value`.
    fn filled(pattern: &str, value: &str) -> String {
        pattern
            .split('/')
            .map(|segment| {
                if segment.starts_with('<') {
                    value
                } else {
                    segment
                }
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    #[test]
    fn every_route_and_alias_names_one_route_only() {
        for (method, pattern) in super::ROUTES {
            assert!(["GET", "POST"].contains(method), "{pattern}");
            assert!(pattern.starts_with("/api/"), "{pattern}");
            for value in ["7", "session_a", "pane", "task"] {
                let path = filled(pattern, value);
                let matching: Vec<&str> = super::ROUTES
                    .iter()
                    .filter(|(_, other)| super::fit(other, &path).is_some())
                    .map(|(_, other)| *other)
                    .collect();
                assert_eq!(matching, vec![*pattern], "{path}");
                // The one overlap: `/api/missions/task/{resume,pause}` is the
                // legacy `/api/missions/task/<n>` (as it always was), never
                // mission "task" (a mission id is a number).
                let shadowed = matches!(
                    *pattern,
                    "/api/missions/<id>/resume" | "/api/missions/<id>/pause"
                ) && value == "task";
                assert_eq!(
                    super::canonical(&path).is_some(),
                    shadowed,
                    "a canonical path is no alias: {path}"
                );
            }
        }
        for (legacy, successor) in super::ALIASES {
            assert!(
                super::ROUTES.iter().any(|(_, route)| route == successor),
                "{legacy} answers as a route: {successor}"
            );
            assert!(
                super::route(legacy).is_none(),
                "a legacy pattern is no canonical route: {legacy}"
            );
            let path = filled(legacy, "7");
            assert_eq!(
                super::canonical(&path),
                Some((filled(successor, "7"), *legacy)),
                "{path}"
            );
        }
    }

    #[test]
    fn a_legacy_path_is_rewritten_to_its_canonical_path() {
        let rewritten = |path: &str| super::canonical(path).map(|(path, _)| path);
        for (legacy, successor) in [
            ("/api/session/session_a", "/api/sessions/session_a"),
            (
                "/api/session/not%20a%20session",
                "/api/sessions/not%20a%20session",
            ),
            (
                "/api/fleet/session_a/commands",
                "/api/sessions/session_a/commands",
            ),
            (
                "/api/fleet/session_a/judgements",
                "/api/sessions/session_a/judgements",
            ),
            ("/api/pane/session_a", "/api/sessions/session_a/pane"),
            (
                "/api/session/session_a/input",
                "/api/sessions/session_a/input",
            ),
            ("/api/session/session_a/key", "/api/sessions/session_a/key"),
            (
                "/api/session/session_a/restart",
                "/api/sessions/session_a/restart",
            ),
            (
                "/api/session/session_a/reassign",
                "/api/sessions/session_a/reassign",
            ),
            ("/api/mission/6/resume", "/api/missions/6/resume"),
            ("/api/missions/task/12", "/api/tasks/12"),
            ("/api/rsi/task/12", "/api/tasks/12/gate"),
            ("/api/rsi", "/api/objectives"),
            ("/api/rsi/objective/3/41", "/api/objectives/3/41"),
            ("/api/rsi/pane", "/api/objectives/pane"),
        ] {
            assert_eq!(rewritten(legacy).as_deref(), Some(successor), "{legacy}");
        }
        for path in [
            "/api/overview",
            "/api/sessions/session_a",
            "/api/session/",
            "/api/fleet/session_a",
            "/api/fleet/session_a/pane",
            "/api/rsi/objective/pane",
            "/api/rsi/",
            "/api/missions",
            "/index.html",
        ] {
            assert_eq!(rewritten(path), None, "{path}");
        }
    }

    /// The successor `Link` header in a response head, if any.
    fn link_of(head: &str) -> Option<String> {
        head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("link")
                .then(|| value.trim().to_string())
        })
    }

    #[test]
    fn a_legacy_path_answers_as_its_canonical_path_and_links_to_it() {
        let send = |token: Option<&'static str>, method: &str, path: &str| {
            exchange(
                token,
                "",
                None,
                &format!(
                    "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                ),
            )
        };
        let reads = [
            (
                "/api/session/not%20a%20session",
                "/api/sessions/not%20a%20session",
            ),
            (
                "/api/fleet/bad%20id/commands",
                "/api/sessions/bad%20id/commands",
            ),
            (
                "/api/fleet/bad%20id/judgements",
                "/api/sessions/bad%20id/judgements",
            ),
            ("/api/pane/bad%20id", "/api/sessions/bad%20id/pane"),
            ("/api/missions/task/x", "/api/tasks/x"),
            ("/api/rsi/task/x", "/api/tasks/x/gate"),
            ("/api/rsi", "/api/objectives"),
            ("/api/rsi/objective/x/4", "/api/objectives/x/4"),
            ("/api/rsi/pane?mission=x", "/api/objectives/pane?mission=x"),
        ];
        let writes = [
            (
                "/api/session/session_a/input",
                "/api/sessions/session_a/input",
            ),
            ("/api/session/session_a/key", "/api/sessions/session_a/key"),
            (
                "/api/session/session_a/restart",
                "/api/sessions/session_a/restart",
            ),
            (
                "/api/session/session_a/reassign",
                "/api/sessions/session_a/reassign",
            ),
            ("/api/mission/6/resume", "/api/missions/6/resume"),
        ];
        let mut cases = Vec::new();
        for (legacy, successor) in reads {
            // The read itself, a write method (405 GET) and a refusal (401).
            cases.push((None, "GET", legacy, successor));
            cases.push((None, "PUT", legacy, successor));
            cases.push((Some("secret"), "GET", legacy, successor));
        }
        for (legacy, successor) in writes {
            // A write without JSON or Origin, a read method (405 POST) and a
            // refusal (401).
            cases.push((None, "POST", legacy, successor));
            cases.push((None, "GET", legacy, successor));
            cases.push((Some("secret"), "POST", legacy, successor));
        }
        for (token, method, legacy, successor) in cases {
            let old = send(token, method, legacy);
            let new = send(token, method, successor);
            assert_eq!(old.status, new.status, "{method} {legacy}");
            assert_ne!(old.status, 404, "{method} {legacy} is routed");
            if old.status != 200 {
                assert_eq!(old.body, new.body, "{method} {legacy}");
            }
            let path = successor.split('?').next().unwrap_or(successor);
            assert_eq!(
                link_of(&old.head),
                Some(format!("<{path}>; rel=\"successor-version\"")),
                "{method} {legacy}: {}",
                old.head
            );
            assert_eq!(link_of(&new.head), None, "{method} {successor}");
        }
        // The read reached its own handler, not another's.
        let read = |path: &str| send(None, "GET", path);
        let task = read("/api/missions/task/x");
        assert_eq!(task.status, 400);
        assert_eq!(task.body["error"], format!("{BAD_REQUEST}bad task x"));
        let objective = read("/api/rsi/objective/x/4");
        assert_eq!(
            objective.body["error"],
            format!("{BAD_REQUEST}bad objective x/4")
        );
        let pane = read("/api/rsi/pane?mission=x");
        assert_eq!(pane.body["error"], format!("{BAD_REQUEST}bad mission x"));
        // A canonical path under no route is a 404, as before.
        assert_eq!(read("/api/sessions/a/b/c").status, 404);
        assert_eq!(read("/api/session/").status, 404);
    }

    #[test]
    fn the_time_parameters_take_their_aliases() {
        assert_eq!(
            log_window("since=1700000000000"),
            Ok((LogStart::Since(1_700_000_000_000), DEFAULT_LIMIT)),
            "since= is since_ms="
        );
        for bad in ["since=1&since_ms=1", "since=x", "since=1&after=2"] {
            let error = log_window(bad).expect_err(bad);
            assert!(error.starts_with(BAD_REQUEST), "{bad}: {error}");
        }
        // `/api/alerts`: window= is since=; both at once is a 400.
        let since = super::alerts_since;
        assert_eq!(since(""), Ok(None));
        assert_eq!(since("since=1h"), Ok(Some("1h".to_string())));
        assert_eq!(since("window=7d"), Ok(Some("7d".to_string())));
        for bad in ["since=1h&window=1h", "window=7d&since="] {
            let error = since(bad).expect_err(bad);
            assert!(error.starts_with(BAD_REQUEST), "{bad}: {error}");
        }
    }

    #[test]
    fn a_path_unsafe_in_a_header_gets_no_link_and_is_never_logged() {
        for path in [
            "/api/sessions/session_a",
            "/api/objectives/3/41",
            "/api/sessions/a%0Ab",
        ] {
            assert!(super::linkable(path), "{path}");
        }
        for path in [
            "",
            "/api/sessions/x\nX-Injected:1",
            "/api/sessions/x\rX-Injected:1",
            "/api/sessions/x\r\nX-Injected:1",
            "/api/sessions/a\u{1}b",
            "/api/sessions/a\u{7f}b",
            "/api/sessions/a\tb",
            "/api/sessions/a b",
            "/api/sessions/a>;rel=x",
            "/api/sessions/<a",
            "/api/sessions/a\"b",
            "/api/sessions/é",
        ] {
            assert!(!super::linkable(path), "{path:?}");
            let _successor = super::Successor::new(path.to_string());
            assert!(super::successor_link().is_none(), "{path:?}");
        }
        {
            let _successor = super::Successor::new("/api/sessions/session_a".to_string());
            let link = super::successor_link().expect("a safe path links");
            assert_eq!(
                link.value.as_str(),
                "</api/sessions/session_a>; rel=\"successor-version\""
            );
        }
        assert!(super::successor_link().is_none(), "the guard clears it");
        // The log line holds the two patterns and nothing of a request.
        for (legacy, successor) in super::ALIASES {
            assert_eq!(
                super::alias_log_line(legacy),
                format!(
                    "serve: legacy path {legacy} answered as {successor} (logged once; \
                     docs/api.md lists the canonical routes)"
                )
            );
        }
    }

    #[test]
    fn a_hostile_legacy_path_cannot_write_a_header_or_a_log_line() {
        let raw = |token: Option<&'static str>, path: &str| {
            exchange(
                token,
                "",
                None,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                ),
            )
        };
        for (legacy, successor) in [
            (
                "/api/session/x\nX-Injected:1",
                "/api/sessions/x\nX-Injected:1",
            ),
            (
                "/api/session/x\rX-Injected:1",
                "/api/sessions/x\rX-Injected:1",
            ),
            ("/api/session/a\u{1}b", "/api/sessions/a\u{1}b"),
            ("/api/session/a>;rel=x", "/api/sessions/a>;rel=x"),
            ("/api/session/<a", "/api/sessions/<a"),
            ("/api/session/a\"b", "/api/sessions/a\"b"),
            (
                "/api/pane/x\nX-Injected:1",
                "/api/sessions/x\nX-Injected:1/pane",
            ),
        ] {
            assert!(super::canonical(legacy).is_some(), "{legacy:?} is an alias");
            // Unauthenticated to a token-guarded server, and token-less.
            for token in [Some("secret"), None] {
                let old = raw(token, legacy);
                let new = raw(token, successor);
                assert_eq!(old.status, new.status, "{legacy:?} answers as canonical");
                assert_eq!(old.body, new.body, "{legacy:?}");
                if token.is_some() {
                    assert_eq!(old.status, 401, "{legacy:?}");
                }
                assert_eq!(link_of(&old.head), None, "{legacy:?}: {}", old.head);
                assert!(
                    !old.head.to_ascii_lowercase().contains("x-injected")
                        && !old.head.contains("rel=x"),
                    "{legacy:?}: {}",
                    old.head
                );
                let lines: Vec<&str> = old.head.split("\r\n").collect();
                assert!(
                    lines
                        .iter()
                        .all(|line| !line.contains(['\n', '\r', '\u{1}'])),
                    "{legacy:?}: every header line is whole: {lines:?}"
                );
            }
        }
        // A safe legacy path still links.
        let fine = raw(Some("secret"), "/api/session/session_a");
        assert_eq!(fine.status, 401);
        assert_eq!(
            link_of(&fine.head),
            Some("</api/sessions/session_a>; rel=\"successor-version\"".to_string())
        );
    }

    #[test]
    fn every_post_route_reaches_its_own_handler() {
        let posts: Vec<&str> = super::ROUTES
            .iter()
            .filter(|(method, _)| *method == "POST")
            .map(|(_, pattern)| *pattern)
            .collect();
        assert_eq!(posts.len(), 17);
        for pattern in posts {
            let path = filled(pattern, "7");
            // A read method: the write's own 405, naming POST (a route
            // left to the reads would answer 405 naming GET, or 404).
            let read = exchange(
                None,
                "",
                None,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n"
                ),
            );
            assert_eq!(read.status, 405, "{path}");
            assert!(
                read.head
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("allow: post")),
                "{path}: {}",
                read.head
            );
            // A POST is taken by it: refused by a write guard, never 404 or
            // the reads' 405.
            let write = post(None, "", None, &path, "Host: 127.0.0.1:PORT\r\n", "{}");
            assert!(
                ![404, 405].contains(&write.status),
                "{path}: {}",
                write.status
            );
        }
    }

    #[test]
    fn ipc_route_table_covers_every_canonical_route() {
        let table: serde_json::Value = serde_json::from_str(include_str!(
            "../../spawn-core/testdata/spawn-ipc-v1/routes.json"
        ))
        .expect("valid spawn-ipc-v1 routes.json");
        let routes = table["routes"].as_array().expect("routes array");
        let mut by_key = std::collections::BTreeMap::new();
        for entry in routes {
            let method = entry["method"].as_str().expect("method");
            let pattern = entry["pattern"].as_str().expect("pattern");
            assert!(
                by_key.insert((method, pattern), entry).is_none(),
                "duplicate route in routes.json: {method} {pattern}"
            );
        }
        assert_eq!(super::ROUTES.len(), 52);
        for &(method, pattern) in super::ROUTES {
            let entry = by_key.get(&(method, pattern)).unwrap_or_else(|| {
                panic!("missing canonical route in routes.json: {method} {pattern}")
            });
            if method == "GET" {
                assert_eq!(entry["pool"], "reads", "{pattern}");
                assert_eq!(entry["pg_role"], "spawn_reader", "{pattern}");
                assert_eq!(entry["idempotency_key"], false, "{pattern}");
            } else {
                assert_eq!(method, "POST", "{pattern}");
                assert_eq!(entry["pool"], "writes", "{pattern}");
                assert_eq!(entry["idempotency_key"], true, "{pattern}");
                let expected_role = if matches!(
                    pattern,
                    "/api/features/scan"
                        | "/api/features/associate"
                        | "/api/sessions/<id>/side-chat"
                        | "/api/subscriptions/connect"
                        | "/api/subscriptions/discover"
                        | "/api/subscriptions/<id>/verify"
                        | "/api/subscriptions/<id>/reauth"
                        | "/api/subscriptions/<id>/revoke"
                ) {
                    "none"
                } else {
                    "spawn_human"
                };
                assert_eq!(entry["pg_role"], expected_role, "{pattern}");
            }
        }
        let api_count = routes
            .iter()
            .filter(|entry| {
                entry["pattern"]
                    .as_str()
                    .is_some_and(|p| p.starts_with("/api/"))
            })
            .count();
        assert_eq!(
            api_count,
            super::ROUTES.len(),
            "routes.json /api/* count must match serve::ROUTES exactly"
        );
    }

    fn sample_episode(
        task_id: i64,
        mission_id: i64,
        updated_at_ms: i64,
        assigned_seq: i64,
        brief: &str,
    ) -> spawn_core::control::TaskEpisode {
        use spawn_core::control::{EpisodeOutcome, GradeWire, TaskEpisode, TaskKind};
        use spawn_core::mission::TaskState;
        TaskEpisode {
            task_id,
            mission_id,
            kind: TaskKind::Ephemeral,
            agent_id: format!("agent_worker_{task_id}"),
            session_id: format!("session_{task_id}"),
            brief: brief.to_string(),
            created_by: Some("supervisor".to_string()),
            objective: None,
            scenario: None,
            model: "default".to_string(),
            difficulty: GradeWire::L2,
            preset_id: None,
            first_preset_id: None,
            engine: None,
            model_label: None,
            pinned: false,
            reissue_of: None,
            continues: None,
            reassign_of: None,
            state: TaskState::Landed,
            outcome: EpisodeOutcome::Landed,
            rework: 0,
            quality_rejections: 0,
            reroutes: 0,
            restarts: 0,
            steals: 0,
            deliveries: 1,
            reports: 1,
            last_command_id: Some(task_id),
            last_remote_job: None,
            last_report: Some("done".to_string()),
            last_report_commit: None,
            review_note: None,
            base: None,
            candidate: None,
            metric: None,
            last_gate_verdict: None,
            review_sync_points: Vec::new(),
            gate_verdicts: Vec::new(),
            terminal_by: None,
            terminal_reason: None,
            assigned_seq,
            assigned_at_ms: updated_at_ms - 10,
            delivered_at_ms: Some(updated_at_ms - 5),
            closed_seq: Some(assigned_seq + 1),
            closed_at_ms: Some(updated_at_ms),
            updated_at_ms,
            stages: Vec::new(),
        }
    }

    fn sample_episodes_summary(total: usize) -> serde_json::Value {
        json!({
            "total": total,
            "landed": total,
            "accepted": 0,
            "rejected": 0,
            "cancelled": 0,
            "aborted": 0,
            "over_budget": 0,
            "in_flight": 0,
            "total_rework": 0,
            "total_reroutes": 0,
            "review_sync_points": 0,
            "gate_verdicts": 0,
            "warnings": 0,
        })
    }

    #[test]
    fn episodes_limit_query_parses_defaults_caps_and_rejects_bad_values() {
        assert_eq!(
            super::parse_episodes_limit_query(""),
            Ok(super::EPISODES_DEFAULT_LIMIT)
        );
        assert_eq!(
            super::parse_episodes_limit_query("mission=7"),
            Ok(super::EPISODES_DEFAULT_LIMIT)
        );
        assert_eq!(super::parse_episodes_limit_query("limit=5"), Ok(5));
        assert_eq!(
            super::parse_episodes_limit_query("mission=4&limit=5"),
            Ok(5)
        );
        assert_eq!(super::parse_episodes_limit_query("limit=0"), Ok(0));
        assert_eq!(super::parse_episodes_limit_query("limit=200"), Ok(200));
        assert_eq!(
            super::parse_episodes_limit_query("limit=500"),
            Ok(super::EPISODES_MAX_LIMIT)
        );
        assert_eq!(
            super::parse_episodes_limit_query("limit=99999999999999999999999"),
            Ok(super::EPISODES_MAX_LIMIT)
        );
        for bad in [
            "limit=",
            "limit",
            "limit=-1",
            "limit=abc",
            "limit=+5",
            "mission=4&limit=ten",
        ] {
            let err = super::parse_episodes_limit_query(bad).expect_err(bad);
            assert!(err.starts_with(BAD_REQUEST), "{bad}: {err}");
        }
    }

    #[test]
    fn bounded_episodes_payload_limits_sorts_newest_first_and_preserves_keys() {
        let episodes = vec![
            sample_episode(1, 4, 100, 10, "t1"),
            sample_episode(5, 4, 300, 11, "t5"),
            sample_episode(2, 4, 200, 15, "t2"),
            sample_episode(4, 4, 200, 20, "t4"),
            sample_episode(3, 4, 200, 20, "t3"),
            sample_episode(6, 4, 50, 1, "t6"),
            sample_episode(7, 4, 400, 1, "t7"),
            sample_episode(8, 4, 350, 2, "t8"),
        ];
        let summary = sample_episodes_summary(episodes.len());
        let payload = super::bounded_episodes_payload(Some(4), episodes, 5, &summary, true, &[]);
        let keys: Vec<&str> = payload
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "drift_count",
                "episodes",
                "mission",
                "parity_ok",
                "summary",
                "warnings",
            ]
        );
        assert_eq!(payload["mission"], 4);
        assert_eq!(payload["summary"]["total"], 8);
        assert_eq!(payload["parity_ok"], true);
        assert_eq!(payload["warnings"], 0);
        assert_eq!(payload["drift_count"], 0);
        let ids: Vec<i64> = payload["episodes"]
            .as_array()
            .expect("episodes array")
            .iter()
            .filter_map(|ep| ep["task_id"].as_i64())
            .collect();
        assert_eq!(ids, [7, 8, 5, 4, 3]);

        // Default limit (50) and hard upper cap (200).
        let many: Vec<_> = (1..=250)
            .map(|i| sample_episode(i, 9, i * 10, i, "brief"))
            .collect();
        let many_summary = sample_episodes_summary(many.len());
        let default_limit = super::parse_episodes_limit_query("").unwrap();
        let default_payload = super::bounded_episodes_payload(
            Some(9),
            many.clone(),
            default_limit,
            &many_summary,
            true,
            &[],
        );
        let default_ids: Vec<i64> = default_payload["episodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|ep| ep["task_id"].as_i64())
            .collect();
        assert_eq!(default_ids.len(), 50);
        assert_eq!(default_ids.first(), Some(&250));
        assert_eq!(default_ids.last(), Some(&201));

        let capped_limit = super::parse_episodes_limit_query("limit=500").unwrap();
        let capped_payload =
            super::bounded_episodes_payload(Some(9), many, capped_limit, &many_summary, true, &[]);
        let capped_ids: Vec<i64> = capped_payload["episodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|ep| ep["task_id"].as_i64())
            .collect();
        assert_eq!(capped_ids.len(), 200);
        assert_eq!(capped_ids.first(), Some(&250));
        assert_eq!(capped_ids.last(), Some(&51));
    }

    #[test]
    fn bounded_episodes_payload_respects_byte_budget() {
        const { assert!(super::EPISODES_MAX_BODY_BYTES < 4_194_304) };

        let large_brief = "x".repeat(10_000);
        let episodes: Vec<_> = (1..=10)
            .map(|i| sample_episode(i, 1, i * 100, i, &large_brief))
            .collect();
        let summary = sample_episodes_summary(episodes.len());
        let payload = super::bounded_episodes_payload_with_cap(
            Some(1),
            episodes,
            10,
            &summary,
            true,
            &[],
            35_000,
        );
        let encoded_len = payload.to_string().len();
        assert!(encoded_len <= 35_000, "encoded_len={encoded_len}");
        let kept = payload["episodes"].as_array().unwrap();
        assert!(!kept.is_empty() && kept.len() < 10, "kept={}", kept.len());
        assert_eq!(kept[0]["task_id"], 10);

        let huge_utf8 = "€".repeat(40_000);
        let mut single = sample_episode(99, 2, 500, 99, &huge_utf8);
        single.last_report = Some(huge_utf8.clone());
        let single_summary = sample_episodes_summary(1);
        let trimmed = super::bounded_episodes_payload_with_cap(
            Some(2),
            vec![single],
            5,
            &single_summary,
            true,
            &[],
            20_000,
        );
        assert!(trimmed.to_string().len() <= 20_000);
        assert_eq!(trimmed["episodes"].as_array().unwrap().len(), 1);
        assert!(trimmed["episodes"][0]["brief"].as_str().unwrap().len() <= 4096);
        assert!(super::truncate_utf8(&huge_utf8, 4096).len() <= 4096);
    }

    fn sample_v1_node(name: &str) -> spawn_postgres::NodeV1 {
        spawn_postgres::NodeV1 {
            name: name.to_string(),
            node_id: Some("a".repeat(64)),
            cell_id: "c0".to_string(),
            status: spawn_postgres::NodeStatus::Active,
            drained: false,
            degraded: false,
            lost_recorded: false,
            host_fault_strikes: 0,
            boot_id: Some("0".repeat(32)),
            beat_seq: 1,
            last_beat_ms: Some(1_000_000),
            spec_sha256: Some("b".repeat(64)),
            spec: None,
            warm_bases: Vec::new(),
            power: None,
            build_sha: None,
            node_version: None,
            load1_milli: None,
            mem_available_mb: None,
            mem_total_bytes: None,
            mem_avail_bytes: None,
            tmpfs_free_mb: None,
            tmpfs_total_mb: None,
            capacities: None,
            spec_matched: true,
            beat_state: Some("idle".to_string()),
            unready_reasons: Vec::new(),
            root_disk_misuse: false,
            scratch_free_mb: None,
            scratch_total_mb: None,
            ephemeral_ram_budget_bytes: None,
            disks: Vec::new(),
            upgrade: None,
        }
    }

    /// Through the real store: `/api/fleet` carries `/api/nodes`' list (a
    /// P1 join and a `spawn-node` v1 enrolment alike), and `/api/home`
    /// counts the cluster from that same list: single host before any node,
    /// a cluster of the control plane and every enrolled worker after.
    #[test]
    fn the_fleet_and_home_carry_the_enrolled_nodes() {
        in_test_schema(|owner, store| {
            super::with_reader_url(owner, || {
                let home =
                    super::home::home(super::Freshness::Now).expect("/api/home before any node");
                assert_eq!(home["cluster"]["topology"], json!({"kind": "single_host"}));
                assert_eq!(
                    super::fleet(super::Freshness::Now).expect("/api/fleet")["nodes"],
                    json!([])
                );
            });
            store
                .node_record(&json!({"type": "node.joined", "name": "p1-runner",
                    "ssh": "owner@runner.example", "arch": "x86_64", "os": "linux",
                    "kernel": "6", "cores": 4, "mem_total": 1, "disk_free": 1,
                    "cpu_max": null, "mem_max": null, "gpu": null, "exit_country": null}))
                .expect("a P1 join");
            store
                .node_enroll_token("v1-runner", None, &[7; 32], 600_000)
                .expect("a v1 enrolment");
            super::with_reader_url(owner, || {
                let listed = super::nodes().expect("/api/nodes")["nodes"].clone();
                let names: Vec<&str> = listed
                    .as_array()
                    .expect("a list")
                    .iter()
                    .filter_map(|node| node["name"].as_str())
                    .collect();
                assert!(names.contains(&"p1-runner"), "{listed}");
                assert_eq!(
                    super::fleet(super::Freshness::Now).expect("/api/fleet")["nodes"],
                    listed,
                    "the fleet's nodes are /api/nodes' list"
                );
                let home = super::home::home(super::Freshness::Now).expect("/api/home with nodes");
                let topology = &home["cluster"]["topology"];
                assert_eq!(topology["kind"], "cluster", "{home:#}");
                assert_eq!(
                    topology["total_nodes"].as_u64(),
                    Some(1 + names.len() as u64),
                    "the control plane and every enrolled worker: {home:#}"
                );
                let workers: Vec<&str> = home["cluster"]["nodes"]
                    .as_array()
                    .expect("nodes")
                    .iter()
                    .filter(|node| node["kind"] == "worker")
                    .filter_map(|node| node["name"].as_str())
                    .collect();
                assert!(workers.contains(&"p1-runner"), "{home:#}");
                assert_eq!(home["cluster"]["nodes"][0]["kind"], "control_plane");
                let agents = &home["agents"];
                assert_eq!(
                    agents["running"].as_u64().unwrap()
                        + agents["idle"].as_u64().unwrap()
                        + agents["waiting_human"].as_u64().unwrap()
                        + agents["unreachable"].as_u64().unwrap(),
                    agents["total"].as_u64().unwrap()
                );
                assert!(home["supervisor"]["state"]["kind"].is_string(), "{home:#}");
            });
        });
    }

    /// R2-1 (PR #313 Part-1 CR P1): with a reader pool of size 1 a cold
    /// `/api/home` must succeed. `home::read` used to take the request's own
    /// store first and then call `label_context`, whose cold label-facts load
    /// opens a SECOND lease on the same size-1 pool; the nested acquire waits
    /// out the busy timeout and the whole home read fails (HTTP 503 under
    /// `SPAWN_SERVE_READS_POOL=1`). The label facts are now loaded (and their
    /// lease released/parked) before the request store is taken.
    #[test]
    fn cold_home_succeeds_under_a_size_one_reader_pool() {
        use std::time::Duration;
        in_test_schema(|owner, _store| {
            // A unique pool target per schema URL, so no ambient cache slot or
            // other test's pool can mask the nested-lease ordering.
            let pool = super::ipc::RoleConnPool::new(
                "reads-r2-home",
                zeroize::Zeroizing::new(owner.to_string()),
                1,
                Duration::from_millis(750),
            );
            let home = super::run_with_reader_pool_status(
                &pool,
                false,
                || super::home::home(super::Freshness::Now),
                |result: &Result<serde_json::Value, String>| result.is_err(),
                |error: super::ipc::PoolError| -> Result<serde_json::Value, String> {
                    Err(error.to_string())
                },
            );
            let home = home.expect(
                "cold /api/home read succeeds with a size-1 reader pool (R2-1: \
                 label facts must load before the request store)",
            );
            assert!(home["system_status"].is_object(), "{home:#}");
            assert_eq!(
                home["cluster"]["topology"]["kind"], "single_host",
                "{home:#}"
            );
            assert!(home["supervisor"]["state"]["kind"].is_string(), "{home:#}");
            // The single slot must be back in the pool with no leaked lease.
            assert_eq!(pool.stats().0, 0, "no reader connection left in use");
        });
    }

    #[test]
    fn merge_nodes_with_v1_surfaces_enrolled_v1_nodes_with_telemetry_and_no_secrets() {
        let now = 1_000_000;
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let p1 = json!([
            {
                "name": "legacy-ssh",
                "ssh": "owner@legacy.local",
                "endpoint": null,
                "note": "keep private",
                "pubkey": "secret-pubkey",
                "transport": "ssh",
                "mode": "direct",
                "via": [],
                "state": "live",
                "power": null
            }
        ]);

        let mut n252 = sample_v1_node("n252");
        n252.build_sha = Some(sha.to_string());
        n252.node_version = Some("0.1.0".to_string());
        n252.power = Some(json!({
            "on_ac": true,
            "battery_pct": 100,
            "charging": false,
            "remaining_mins": null
        }));

        let mut nlost = sample_v1_node("nlost");
        nlost.last_beat_ms = Some(now - 200_000);

        let mut nbatt = sample_v1_node("nbatt");
        nbatt.power = Some(json!({
            "on_ac": false,
            "battery_pct": 15,
            "charging": false,
            "remaining_mins": 30
        }));

        let mut ndrained = sample_v1_node("ndrained");
        ndrained.drained = true;

        let mut ndegraded = sample_v1_node("ndegraded");
        ndegraded.degraded = true;
        ndegraded.host_fault_strikes = 3;

        let merged = super::merge_nodes_with_v1(
            p1,
            &[n252, nlost, nbatt, ndrained, ndegraded],
            now,
            20,
            spawn_postgres::DEFAULT_NODE_LOST_MS,
            None,
        );
        let rows = merged.as_array().expect("merged array");
        assert_eq!(rows.len(), 6);

        let p1_row = &rows[0];
        assert_eq!(p1_row["name"], "legacy-ssh");
        assert_eq!(p1_row["transport"], "ssh");
        for hidden in ["ssh", "endpoint", "note", "pubkey"] {
            assert!(p1_row.get(hidden).is_none(), "{hidden}");
        }

        let r_n252 = &rows[1];
        assert_eq!(r_n252["name"], "n252");
        assert_eq!(r_n252["proto"], "node-v1");
        assert_eq!(r_n252["status"], "active");
        assert_eq!(r_n252["build_sha"], sha);
        assert_eq!(r_n252["node_version"], "0.1.0");
        assert_eq!(r_n252["state"], "active");
        assert_eq!(r_n252["lost"], false);
        assert_eq!(r_n252["schedulable"], true);
        assert_eq!(r_n252["low_battery_drain"], false);
        assert_eq!(r_n252["effective_drained"], false);
        assert_eq!(r_n252["host_fault_strikes"], 0);
        assert_eq!(r_n252["last_beat_ms"], now);
        assert_eq!(r_n252["power"]["on_ac"], true);
        for hidden in ["ssh", "endpoint", "note", "pubkey"] {
            assert!(r_n252.get(hidden).is_none(), "{hidden}");
        }

        let r_lost = &rows[2];
        assert_eq!(r_lost["state"], "lost");
        assert_eq!(r_lost["lost"], true);
        assert_eq!(r_lost["schedulable"], false);

        let r_batt = &rows[3];
        assert_eq!(r_batt["state"], "active");
        assert_eq!(r_batt["low_battery_drain"], true);
        assert_eq!(r_batt["effective_drained"], true);
        assert_eq!(r_batt["schedulable"], false);

        let r_drained = &rows[4];
        assert_eq!(r_drained["state"], "active,drained");
        assert_eq!(r_drained["effective_drained"], true);
        assert_eq!(r_drained["schedulable"], false);

        let r_degraded = &rows[5];
        assert_eq!(r_degraded["state"], "active,degraded");
        assert_eq!(r_degraded["host_fault_strikes"], 3);
        assert_eq!(r_degraded["schedulable"], false);
    }

    #[test]
    fn merge_nodes_with_v1_projects_hardware_specs_and_beat_telemetry() {
        let now = 1_000_000;
        let mut n252 = sample_v1_node("n252");
        n252.spec = Some(json!({
            "v": 1,
            "name": "n252",
            "cell_id": "c0",
            "labels": ["linux", "x86_64"],
            "resources_total": { "cores": 192, "mem_mb": 2_000_000, "disk_mb": 3_460_000 },
            "tmpfs_budget_mb": 262_144
        }));
        n252.load1_milli = Some(19_200);
        n252.mem_available_mb = Some(1_000_000);
        n252.tmpfs_free_mb = Some(250_000);
        n252.tmpfs_total_mb = Some(262_144);

        let merged = super::merge_nodes_with_v1(
            json!([]),
            &[n252],
            now,
            20,
            spawn_postgres::DEFAULT_NODE_LOST_MS,
            None,
        );
        let row = &merged.as_array().expect("merged array")[0];
        assert_eq!(row["arch"], "x86_64");
        assert_eq!(row["os"], "linux");
        assert_eq!(row["cores"], 192);
        assert_eq!(row["mem_total"], 2_000_000_u64 * 1024 * 1024);
        assert_eq!(row["disk_total"], 3_460_000_u64 * 1024 * 1024);
        assert_eq!(row["heartbeat"]["load1"], 19.2);
        assert_eq!(
            row["heartbeat"]["mem_available"],
            1_000_000_u64 * 1024 * 1024
        );
        assert_eq!(row["cpu_pct"], 10.0);
        assert_eq!(row["mem_used_pct"], 50.0);
        assert_eq!(row["heartbeat"]["tmpfs_free_mb"], 250_000);
        assert_eq!(row["heartbeat"]["tmpfs_total_mb"], 262_144);
    }

    #[test]
    fn merge_nodes_with_v1_tracks_failover_policy_lost_ms_default_and_tuned() {
        let schema = spawn_postgres::testing::TestSchema::new("serve_v1_policy_lost");
        let owner = spawn_postgres::PostgresStore::connect_in_schema_with_options(
            schema.url(),
            &schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("owner connect");
        let base_url = schema.url();
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let owner_in_schema = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let reader_url =
            spawn_postgres::role_url_with_passfile(&owner_in_schema, "spawn_reader", None)
                .expect("reader url");
        let reader = spawn_postgres::PostgresStore::connect_with_options(
            &reader_url,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("reader connect");

        let mut silent_20s = sample_v1_node("n252");
        silent_20s.last_beat_ms = Some(1_000_000);
        let batch = [silent_20s];

        // Default 30s: 20s silent stays active, 35s silent becomes lost.
        let default_ms = super::node_v1_lost_after_ms(&reader).expect("default policy via reader");
        assert_eq!(default_ms, 30_000);
        let at_20s = super::merge_nodes_with_v1(json!([]), &batch, 1_020_000, 0, default_ms, None);
        assert_eq!(at_20s[0]["state"], "active");
        assert_eq!(at_20s[0]["lost"], false);
        let at_35s = super::merge_nodes_with_v1(json!([]), &batch, 1_035_000, 0, default_ms, None);
        assert_eq!(at_35s[0]["state"], "lost");
        assert_eq!(at_35s[0]["lost"], true);

        // Tuned to 15s: 20s silent now displays lost via reader lookup.
        owner
            .set_node_failover_policy(15_000, 30_000, 30_000)
            .unwrap();
        let tuned_15s = super::node_v1_lost_after_ms(&reader).expect("15s policy via reader");
        assert_eq!(tuned_15s, 15_000);
        let at_20s_short =
            super::merge_nodes_with_v1(json!([]), &batch, 1_020_000, 0, tuned_15s, None);
        assert_eq!(at_20s_short[0]["state"], "lost");
        assert_eq!(at_20s_short[0]["lost"], true);

        // Tuned to 120s: 50s silent stays active via reader lookup.
        owner
            .set_node_failover_policy(120_000, 30_000, 30_000)
            .unwrap();
        let tuned_120s = super::node_v1_lost_after_ms(&reader).expect("120s policy via reader");
        assert_eq!(tuned_120s, 120_000);
        let at_50s_long =
            super::merge_nodes_with_v1(json!([]), &batch, 1_050_000, 0, tuned_120s, None);
        assert_eq!(at_50s_long[0]["state"], "active");
        assert_eq!(at_50s_long[0]["lost"], false);
    }

    #[test]
    fn storage_tree_and_snapshot_validate_queries_and_ids_before_db() {
        let long_proj = format!("project={}", "a".repeat(257));
        for bad_query in [
            "limit=0",
            "limit=501",
            "limit=abc",
            "limit=",
            "project=%ff",
            long_proj.as_str(),
            "project=bad%00proj",
            "project=bad%0aproj",
            "project=bad%7fproj",
        ] {
            let ans = super::storage_tree_answer(bad_query);
            assert_eq!(ans.status, 400, "{bad_query}: {}", ans.body);
            let err = super::parse_storage_tree_query(bad_query).expect_err(bad_query);
            assert!(err.starts_with(super::BAD_REQUEST), "{bad_query}: {err}");
        }
        assert_eq!(
            super::parse_storage_tree_query("project=my%2Dproj&limit=40").expect("valid query"),
            (Some("my-proj".to_string()), 40)
        );
        for bad_id in ["bad", "sha256:1234", "g".repeat(40).as_str(), "%zz"] {
            let ans = super::storage_snapshot_answer(bad_id);
            assert_eq!(ans.status, 400, "{bad_id}: {}", ans.body);
        }
    }

    #[test]
    fn storage_classify_ref_kind_and_ref_log_action() {
        assert_eq!(
            super::classify_ref_kind("main", spawn_postgres::RefKind::Main),
            super::StorageRefKind::Main
        );
        assert_eq!(
            super::classify_ref_kind("refs/spawn/tasks/42/head", spawn_postgres::RefKind::Branch),
            super::StorageRefKind::Task
        );
        assert_eq!(
            super::classify_ref_kind(
                "refs/spawn/tasks/42/accepted",
                spawn_postgres::RefKind::Branch
            ),
            super::StorageRefKind::Task
        );
        assert_eq!(
            super::classify_ref_kind("task/42", spawn_postgres::RefKind::Branch),
            super::StorageRefKind::Task
        );
        assert_eq!(
            super::classify_ref_kind(
                "refs/spawn/workers/w1/head",
                spawn_postgres::RefKind::Branch
            ),
            super::StorageRefKind::Worker
        );
        assert_eq!(
            super::classify_ref_kind("refs/heads/spawn/w1", spawn_postgres::RefKind::Branch),
            super::StorageRefKind::Worker
        );
        assert_eq!(
            super::classify_ref_kind("worker/agent-1", spawn_postgres::RefKind::Branch),
            super::StorageRefKind::Worker
        );
        assert_eq!(
            super::classify_ref_kind("feature/misc", spawn_postgres::RefKind::Branch),
            super::StorageRefKind::Worker
        );
        assert_eq!(
            super::classify_ref_kind("wip/w1", spawn_postgres::RefKind::Wip),
            super::StorageRefKind::Wip
        );
        assert_eq!(
            super::classify_ref_kind("v0.1.0", spawn_postgres::RefKind::Tag),
            super::StorageRefKind::Tag
        );

        assert_eq!(
            super::classify_ref_log_action(None, "bootstrap main"),
            super::RefLogAction::Created
        );
        assert_eq!(
            super::classify_ref_log_action(Some("sha256:a"), "land task 42 merge"),
            super::RefLogAction::Merged
        );
        assert_eq!(
            super::classify_ref_log_action(Some("sha256:a"), "checkpoint fast-forward"),
            super::RefLogAction::FastForwarded
        );
        assert_eq!(
            super::classify_ref_log_action(Some("sha256:a"), "rollback to prior snapshot"),
            super::RefLogAction::RolledBack
        );
        assert_eq!(
            super::classify_ref_log_action(Some("sha256:a"), "retire d6 project refs"),
            super::RefLogAction::Retired
        );
        assert_eq!(
            super::classify_ref_log_action(Some("sha256:a"), "retarget branch"),
            super::RefLogAction::Moved
        );
    }

    #[test]
    fn storage_recovery_commands_escape_shell_tokens_and_utf8_ids() {
        assert_eq!(
            super::short_snapshot_id("sha256:αβγδ1234567890"),
            "αβγδ12345678"
        );
        let injected_snap = spawn_postgres::SnapshotRow {
            id: "sha256:αβ'$(id);abcd".to_string(),
            git_oid: "abc';$(id)".to_string(),
            tree: "sha256:00".to_string(),
            parents: vec![],
            project: "proj'; rm -rf / #".to_string(),
            state: spawn_postgres::SnapshotState::Live,
            created_at_ms: 1000,
        };
        let cmds = super::recovery_commands_for_snapshot(&injected_snap);
        assert_eq!(cmds.len(), 4);
        assert!(
            cmds[0]["command"]
                .as_str()
                .unwrap()
                .contains("'proj'\"'\"'; rm -rf / #'")
        );
        assert!(
            cmds[1]["command"]
                .as_str()
                .unwrap()
                .contains("spawn storage verify-bundle --bundle '/tmp/spawn-verify-αβ'\"'\"'$(id);abc.bundle' --project 'proj'\"'\"'; rm -rf / #' --json"),
            "{:?}",
            cmds[1]
        );
        assert!(
            cmds[3]["command"]
                .as_str()
                .unwrap()
                .contains("'recover/αβ'\"'\"'$(id);abc'")
        );
    }

    #[test]
    fn storage_tree_and_snapshot_graceful_when_database_url_unset() {
        let verify_unconfigured = || {
            let tree_ans = super::storage_tree_answer("");
            assert_eq!(tree_ans.status, 200, "{}", tree_ans.body);
            assert!(tree_ans.etag.is_some());
            let tree_body: serde_json::Value =
                serde_json::from_str(&tree_ans.body).expect("json tree");
            assert_eq!(tree_body["nodes"], json!([]));
            assert_eq!(tree_body["refs"], json!([]));
            assert_eq!(tree_body["history"], json!([]));
            assert_eq!(tree_body["summary"]["total_snapshots"], 0);
            assert!(
                tree_body["summary"]["mode_note"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("SPAWN_DATABASE_URL is not configured"),
                "{}",
                tree_ans.body
            );

            let digest = format!("sha256:{}", "aa".repeat(32));
            let snap_ans = super::storage_snapshot_answer(&digest);
            assert_eq!(snap_ans.status, 404, "{}", snap_ans.body);
            let snap_body: serde_json::Value =
                serde_json::from_str(&snap_ans.body).expect("json snap");
            assert_eq!(snap_body["code"], "snapshot_not_found");
        };

        // Explicit unconfigured URL path (covers environments where SPAWN_DATABASE_URL may be exported).
        super::with_reader_url("", verify_unconfigured);
        // Real unset SPAWN_DATABASE_URL path when running cleanly without DB env vars.
        if crate::env_value("SPAWN_DATABASE_URL").is_none()
            && crate::env_value("SPAWN_SERVE_DATABASE_URL").is_none()
        {
            verify_unconfigured();
        }

        // Genuine connection/SQL errors must still report HTTP 500 rather than silently returning 200.
        super::with_reader_url("postgres://invalid:invalid@127.0.0.1:1/nonexistent", || {
            let err_ans = super::storage_tree_answer("");
            assert_eq!(err_ans.status, 500, "{}", err_ans.body);
        });
    }

    struct SeededD6Dag {
        s0: String,
        s1: String,
        s3: String,
        o0: String,
        o3: String,
    }

    fn seed_d6_test_dag(store: &spawn_postgres::PostgresStore) -> SeededD6Dag {
        let hex64 = |b: &str| format!("sha256:{}", b.repeat(32));
        let oid40 = |b: &str| b.repeat(20);
        let tree = hex64("aa");
        let (s0, o0) = (hex64("10"), oid40("10"));
        let (s1, o1) = (hex64("20"), oid40("20"));
        let (s2, o2) = (hex64("30"), oid40("30"));
        let (s3, o3) = (hex64("40"), oid40("40"));
        let (sb, ob) = (hex64("50"), oid40("50"));

        let s0_ref = std::slice::from_ref(&s0);
        let merge_parents = [s0.clone(), s1.clone()];
        let specs: [(&str, &str, &[String], &str, i64); 5] = [
            (&s0, &o0, &[], "proj-alpha", 1_700_000_000_000),
            (&s1, &o1, s0_ref, "proj-alpha", 1_700_000_010_000),
            (&s2, &o2, s0_ref, "proj-alpha", 1_700_000_020_000),
            (&s3, &o3, &merge_parents, "proj-alpha", 1_700_000_030_000),
            (&sb, &ob, &[], "proj-beta", 1_700_000_040_000),
        ];
        for (id, oid, parents, proj, ts) in specs {
            store
                .record_snapshot(id, oid, &tree, parents, proj, ts)
                .expect(id);
        }

        store
            .land_main_ref("proj-alpha", "main", None, &s0, None, "bootstrap main")
            .expect("bootstrap main");
        let mission = store
            .mission_add("D6 serve test", &json!(["/tmp/proj-alpha.git"]), "human")
            .expect("add mission");
        store
            .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
            .expect("configure mission");
        let task = store
            .task_assign(mission, "ephemeral", "w_serve", "land d6", "default")
            .expect("assign");
        store.task_delivered(task, 1).expect("delivered");
        assert!(store.task_reported(task, "done").expect("reported"));
        store
            .integrator_record(&json!({
                "type": "task.gated",
                "id": task,
                "revision": 0,
                "verdict": "accepted",
                "base": o0,
                "candidate": o3,
                "project": "proj-alpha",
            }))
            .expect("task.gated");
        store
            .land_main_ref(
                "proj-alpha",
                "main",
                Some(&s0),
                &s3,
                Some(task),
                "land merge s3",
            )
            .expect("advance main");

        for (name, target, msg) in [
            ("worker/agent-1", &s1, "fork worker"),
            ("task/42", &s2, "fork task"),
            ("refs/spawn/tasks/99/head", &s1, "checkpoint fast-forward"),
        ] {
            store
                .cas_ref(
                    "proj-alpha",
                    name,
                    spawn_postgres::RefKind::Branch,
                    None,
                    target,
                    msg,
                )
                .expect(name);
        }
        store
            .land_main_ref("proj-beta", "main", None, &sb, None, "bootstrap beta")
            .expect("beta main");
        SeededD6Dag { s0, s1, s3, o0, o3 }
    }

    fn send_storage_test_http(reader_url: &str, raw_req: &str) -> Answer {
        use std::io::{Read, Write};
        let server = BoundServer::bind("127.0.0.1:0").expect("listen");
        let port = server.address().port();
        let shared = Shared {
            web: std::env::temp_dir(),
            token: None,
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: open_networks(Some("")).expect("networks"),
            pools: Ok(None),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        };
        let url_for_worker = reader_url.to_string();
        let worker = std::thread::spawn(move || {
            let request = server.recv().expect("request");
            super::with_reader_url(&url_for_worker, || {
                handle(request, &shared).expect("answered");
            });
        });
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        client
            .write_all(raw_req.replace("PORT", &port.to_string()).as_bytes())
            .expect("send");
        let mut answer = String::new();
        client.read_to_string(&mut answer).expect("read");
        worker.join().expect("handler");
        let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
        Answer {
            status: head
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .expect("status line"),
            head: head.to_string(),
            body: serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        }
    }

    fn assert_storage_store_queries(
        reader_store: &spawn_postgres::PostgresStore,
        dag: &SeededD6Dag,
    ) {
        let tree_json = super::storage_tree_for_store(reader_store, Some("proj-alpha"), 120)
            .expect("proj-alpha tree");
        assert_eq!(tree_json["projects"], json!(["proj-alpha", "proj-beta"]));
        assert_eq!(tree_json["active_project"], "proj-alpha");
        assert_eq!(tree_json["summary"]["backend"], "d6");
        assert_eq!(tree_json["summary"]["total_snapshots"], 4);
        assert_eq!(tree_json["summary"]["active_refs"], 4);
        assert_eq!(tree_json["summary"]["history_entries"], 5);
        assert_eq!(tree_json["summary"]["truncated"], false);
        assert_eq!(tree_json["nodes"][0]["snapshot_id"], dag.s3);
        assert!(tree_json["nodes"][0].get("is_merge").is_none());
        assert_eq!(tree_json["nodes"][0]["parent_ids"], json!([dag.s0, dag.s1]));
        assert_eq!(tree_json["nodes"][0]["refs"][0]["name"], "main");
        assert!(tree_json["nodes"][0]["refs"][0].get("ref_kind").is_none());
        assert_eq!(tree_json["refs"][0].get("ref_kind"), None);
        assert_eq!(tree_json["history"][0]["name"], "refs/spawn/tasks/99/head");
        assert_eq!(tree_json["history"][0]["kind"], "task");
        assert!(tree_json["history"][0].get("ref_kind").is_none());
        assert_eq!(tree_json["history"][3]["action"], "merged");

        let s3_lookup = super::parse_snapshot_lookup(&dag.s3).expect("parse s3");
        let snap_s3 = super::storage_snapshot_for_store(reader_store, &s3_lookup)
            .expect("query s3")
            .expect("s3 exists");
        assert_eq!(snap_s3["snapshot"]["snapshot_id"], dag.s3);
        assert!(snap_s3["snapshot"].get("is_merge").is_none());
        assert_eq!(snap_s3["ancestors"].as_array().unwrap().len(), 2);
        assert_eq!(snap_s3["refs"][0]["name"], "main");
        assert_eq!(snap_s3["recovery_commands"].as_array().unwrap().len(), 4);

        let o0_lookup = super::parse_snapshot_lookup(&dag.o0).expect("parse o0");
        let snap_s0_by_oid = super::storage_snapshot_for_store(reader_store, &o0_lookup)
            .expect("query o0")
            .expect("o0 exists");
        assert_eq!(snap_s0_by_oid["snapshot"]["snapshot_id"], dag.s0);
        assert_eq!(snap_s0_by_oid["children"].as_array().unwrap().len(), 3);
    }

    fn assert_storage_http_roundtrips(reader_url: &str, dag: &SeededD6Dag) {
        let tree_res = send_storage_test_http(
            reader_url,
            "GET /api/storage/tree?project=proj-alpha HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(tree_res.status, 200, "{}", tree_res.head);
        assert_eq!(tree_res.body["summary"]["total_snapshots"], 4);
        let etag = tree_res
            .head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("etag").then(|| v.trim().to_string())
            })
            .expect("ETag header");
        let cached = send_storage_test_http(
            reader_url,
            &format!(
                "GET /api/storage/tree?project=proj-alpha HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(cached.status, 304, "{}", cached.head);

        let snap_res = send_storage_test_http(
            reader_url,
            &format!(
                "GET /api/storage/snapshot/{} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n",
                dag.s3
            ),
        );
        assert_eq!(snap_res.status, 200, "{}", snap_res.head);
        assert_eq!(snap_res.body["snapshot"]["git_oid"], dag.o3);

        let missing_id = format!("sha256:{}", "ff".repeat(32));
        let not_found = send_storage_test_http(
            reader_url,
            &format!(
                "GET /api/storage/snapshot/{missing_id} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(not_found.status, 404, "{}", not_found.head);

        let bad_res = send_storage_test_http(
            reader_url,
            "GET /api/storage/snapshot/not-valid HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(bad_res.status, 400, "{}", bad_res.head);

        let method_res = send_storage_test_http(
            reader_url,
            "POST /api/storage/tree HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(method_res.status, 405, "{}", method_res.head);
    }

    #[test]
    fn storage_tree_and_snapshot_endpoints_work_empty_and_with_d6_dag() {
        in_test_schema(|owner, store| {
            let reader_url = spawn_postgres::role_url_with_passfile(owner, "spawn_reader", None)
                .expect("reader role url");
            let reader_store = spawn_postgres::PostgresStore::connect_with_options(
                &reader_url,
                &spawn_postgres::ConnectOptions::default(),
            )
            .expect("connect reader store");

            let empty = super::storage_tree_for_store(&reader_store, None, 120)
                .expect("empty tree succeeds");
            assert_eq!(empty["nodes"].as_array().unwrap().len(), 0);
            assert_eq!(empty["refs"].as_array().unwrap().len(), 0);
            assert_eq!(empty["history"].as_array().unwrap().len(), 0);
            assert_eq!(empty["summary"]["total_snapshots"], 0);
            assert_eq!(empty["summary"]["backend"], "d6");
            assert!(
                !empty["summary"]["mode_note"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty()
            );

            let dag = seed_d6_test_dag(store);
            assert_storage_store_queries(&reader_store, &dag);
            assert_storage_http_roundtrips(&reader_url, &dag);
        });
    }

    fn percentile_ms(sorted_us: &[u128], num: usize, den: usize) -> f64 {
        if sorted_us.is_empty() {
            return 0.0;
        }
        let idx = ((sorted_us.len() - 1) * num) / den;
        std::time::Duration::from_micros(u64::try_from(sorted_us[idx]).unwrap_or(u64::MAX))
            .as_secs_f64()
            * 1000.0
    }

    fn spawn_serve_activity_sampler(
        mut observer: postgres::Client,
        sampling: &Arc<std::sync::atomic::AtomicBool>,
    ) -> std::thread::JoinHandle<(usize, i64, i64)> {
        use std::sync::atomic::Ordering;
        let sampling_flag = Arc::clone(sampling);
        std::thread::spawn(move || {
            let mut samples = 0usize;
            let mut peak_total = 0_i64;
            let mut peak_role = 0_i64;
            loop {
                let row = observer
                    .query_one(
                        "select count(*)::bigint,
                                count(*) filter (
                                    where application_name = 'spawn_serve_stress_1000'
                                      and (usename like 'spawn_reader%' or usename like 'spawn_human%')
                                )::bigint
                           from pg_stat_activity
                          where datname = current_database()",
                        &[],
                    )
                    .expect("sample pg_stat_activity");
                samples += 1;
                peak_total = peak_total.max(row.get::<_, i64>(0));
                peak_role = peak_role.max(row.get::<_, i64>(1));
                if !sampling_flag.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            (samples, peak_total, peak_role)
        })
    }

    fn send_stress_http_request(port: u16, idx: usize) -> (u16, u128, String, bool) {
        use std::io::{Read, Write};
        let t0 = std::time::Instant::now();
        let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
            return (
                0_u16,
                t0.elapsed().as_micros(),
                "connect failed".to_string(),
                false,
            );
        };
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
        let is_write = idx.is_multiple_of(7);
        let req_bytes = if is_write {
            let body = format!(r#"{{"text":"stress {idx}","key":"stress-in-{idx}"}}"#);
            format!(
                "POST /api/sessions/session_supervisor/input HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\n\
                 Authorization: Bearer stress-secret\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                body.len(),
                body
            )
        } else {
            format!(
                "GET /api/events?limit=5 HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\n\
                 Authorization: Bearer stress-secret\r\n\
                 Connection: close\r\n\r\n"
            )
        };
        if let Err(e) = stream.write_all(req_bytes.as_bytes()) {
            return (0_u16, t0.elapsed().as_micros(), e.to_string(), is_write);
        }
        let mut resp = String::new();
        if let Err(e) = stream.read_to_string(&mut resp) {
            return (0_u16, t0.elapsed().as_micros(), e.to_string(), is_write);
        }
        let status = resp
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        (status, t0.elapsed().as_micros(), resp, is_write)
    }

    struct ServeBurstResult {
        latencies_us: Vec<u128>,
        ok_reads: usize,
        ok_writes: usize,
        failures: Vec<(u16, bool, String)>,
        too_many_clients: usize,
        elapsed: std::time::Duration,
    }

    fn run_serve_stress_burst(port: u16, concurrency: usize) -> ServeBurstResult {
        let barrier = Arc::new(std::sync::Barrier::new(concurrency));
        let begun = std::time::Instant::now();
        let handles: Vec<_> = (0..concurrency)
            .map(|idx| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    send_stress_http_request(port, idx)
                })
            })
            .collect();

        let mut latencies_us = Vec::with_capacity(concurrency);
        let mut ok_reads = 0usize;
        let mut ok_writes = 0usize;
        let mut failures = Vec::new();
        let mut too_many_clients = 0usize;

        for h in handles {
            let (status, lat_us, resp, is_write) = h.join().expect("client thread");
            latencies_us.push(lat_us);
            if resp
                .to_ascii_lowercase()
                .contains("too many clients already")
            {
                too_many_clients += 1;
            }
            if is_write && status == 202 {
                ok_writes += 1;
            } else if !is_write && status == 200 {
                ok_reads += 1;
            } else if failures.len() < 10 {
                failures.push((status, is_write, resp.chars().take(200).collect::<String>()));
            }
        }
        ServeBurstResult {
            latencies_us,
            ok_reads,
            ok_writes,
            failures,
            too_many_clients,
            elapsed: begun.elapsed(),
        }
    }

    #[test]
    fn thousand_concurrent_http_requests_stay_bounded_under_1c1g_pg() {
        use std::sync::atomic::{AtomicBool, Ordering};

        const CONCURRENCY: usize = 1000;

        in_own_database(|owner, store| {
            execution_starts(store);
            // The observer samples this test's own database: the total count
            // is then the system under test's whole footprint (every pool
            // connects here), never the shared test database's other
            // parallel suites.
            let observer = postgres::Client::connect(owner, postgres::NoTls).expect("observer pg");

            let config = super::ipc::PoolConfig::default();
            assert_eq!(
                (config.reads, config.writes, config.node, config.events),
                (6, 2, 6, 2)
            );

            let sep = if owner.contains('?') { '&' } else { '?' };
            let tagged_owner = format!("{owner}{sep}application_name=spawn_serve_stress_1000");
            let pools = super::ipc::ServePools::from_serve_env(Some(&tagged_owner), None, config)
                .expect("serve pools")
                .expect("configured pools");

            let server = Arc::new(BoundServer::bind("127.0.0.1:0").expect("listen"));
            let port = server.address().port();
            let shared = Arc::new(Shared {
                web: std::env::temp_dir(),
                token: Some("stress-secret".to_string()),
                port: Some(port),
                hosts: server_hosts("127.0.0.1:0", port),
                open: Vec::new(),
                pools: Ok(Some(pools)),
                agent_socket: None,
                local_open: false,
                herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
                device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
                test_devices: None,
                subscriptions: super::subscriptions::Store::in_memory(),
                gateway_bridge: None,
                peers: server.peers(),
            });
            let streams = Slots::with_per_peer(stream::SSE_SLOTS, Some(stream::STREAMS_PER_PEER));
            let server_for_loop = Arc::clone(&server);
            let server_shared = Arc::clone(&shared);
            let server_streams = Arc::clone(&streams);
            let server_thread = std::thread::spawn(move || {
                super::serve_requests_with_queue(
                    &server_for_loop,
                    &server_shared,
                    MAX_IN_FLIGHT,
                    super::MAX_REQUEST_QUEUE,
                    &server_streams,
                )
            });

            let (warm_st, warm_body) = raw_status(
                port,
                "/api/events?limit=5",
                "Authorization: Bearer stress-secret\r\n",
            );
            assert_eq!(warm_st, 200, "{warm_body}");

            let sampling = Arc::new(AtomicBool::new(true));
            let monitor = spawn_serve_activity_sampler(observer, &sampling);
            let mut burst = run_serve_stress_burst(port, CONCURRENCY);
            sampling.store(false, Ordering::Release);
            let (sample_count, peak_total, peak_role) = monitor.join().expect("sampler thread");
            server.unblock();
            let _ = server_thread.join();
            drop(shared);

            burst.latencies_us.sort_unstable();
            let p50 = percentile_ms(&burst.latencies_us, 50, 100);
            let p95 = percentile_ms(&burst.latencies_us, 95, 100);
            let p99 = percentile_ms(&burst.latencies_us, 99, 100);
            let rps = f64::from(u32::try_from(CONCURRENCY).unwrap_or(u32::MAX))
                / burst.elapsed.as_secs_f64();

            eprintln!(
                "[stress:spawn-serve-1000] reqs={CONCURRENCY} reads={} writes={} \
                 failures={} too_many_clients={} samples={sample_count} peak_role_conns={peak_role}/8 \
                 peak_pg_stat_activity={peak_total}/22 elapsed_ms={:.1} rps={rps:.1} \
                 p50_ms={p50:.2} p95_ms={p95:.2} p99_ms={p99:.2}",
                burst.ok_reads,
                burst.ok_writes,
                CONCURRENCY - burst.ok_reads - burst.ok_writes,
                burst.too_many_clients,
                burst.elapsed.as_secs_f64() * 1000.0
            );

            assert_eq!(burst.too_many_clients, 0, "must never hit max_connections");
            assert!(
                sample_count > 0,
                "pg_stat_activity sampler recorded 0 samples"
            );
            assert_eq!(
                burst.ok_reads + burst.ok_writes,
                CONCURRENCY,
                "sample failures: {:?}",
                burst.failures
            );
            assert!(
                peak_role > 0 && peak_role <= 8,
                "serve role pool connections must be in 1..=8, got {peak_role}"
            );
            assert!(
                peak_total > 0 && peak_total <= 22,
                "total pg_stat_activity must be in 1..=22, got {peak_total}"
            );
        });
    }

    fn read_tcp_until(client: &mut std::net::TcpStream, needle: &str) -> String {
        use std::io::Read;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = String::new();
        let mut buf = [0u8; 4096];
        while !seen.contains(needle) {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for {needle:?}: {seen}"
            );
            client.set_read_timeout(Some(remaining)).expect("timeout");
            let n = client.read(&mut buf).expect("read stream");
            assert!(n > 0, "EOF before {needle:?}: {seen}");
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        seen
    }

    fn open_tcp_sse(port: u16, token: &str) -> std::net::TcpStream {
        use std::io::Write;
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        write!(
            client,
            "GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
        )
        .unwrap();
        client.flush().unwrap();
        let _ = read_tcp_until(&mut client, "event: ready\n");
        client
    }

    #[test]
    fn tcp_sse_and_http_reads_succeed_concurrently_under_reads_pool_one() {
        use spawn_core::port::EventLog;

        in_test_schema(|owner, store| {
            execution_starts(store);
            let config = super::ipc::PoolConfig {
                reads: 1,
                writes: 1,
                node: 1,
                events: 2,
                wait_timeout: std::time::Duration::from_millis(400),
            };
            let pools = super::ipc::ServePools::from_serve_env(Some(owner), None, config)
                .expect("pools")
                .expect("configured");
            let server = Arc::new(BoundServer::bind("127.0.0.1:0").expect("listen"));
            let port = server.address().port();
            let shared = Arc::new(Shared {
                web: std::env::temp_dir(),
                token: Some("reads-one-secret".to_string()),
                port: Some(port),
                hosts: server_hosts("127.0.0.1:0", port),
                open: Vec::new(),
                pools: Ok(Some(Arc::clone(&pools))),
                agent_socket: None,
                local_open: false,
                herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
                device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
                test_devices: None,
                subscriptions: super::subscriptions::Store::in_memory(),
                gateway_bridge: None,
                peers: server.peers(),
            });
            let streams = Slots::with_per_peer(stream::SSE_SLOTS, Some(stream::STREAMS_PER_PEER));
            let server_for_loop = Arc::clone(&server);
            let server_shared = Arc::clone(&shared);
            let server_streams = Arc::clone(&streams);
            let server_thread = std::thread::spawn(move || {
                super::serve_requests_with_queue(
                    &server_for_loop,
                    &server_shared,
                    MAX_IN_FLIGHT,
                    super::MAX_REQUEST_QUEUE,
                    &server_streams,
                )
            });

            let mut sse1 = open_tcp_sse(port, "reads-one-secret");
            let mut sse2 = open_tcp_sse(port, "reads-one-secret");
            assert_eq!(pools.reader.stats().0, 0);

            for _ in 0..8 {
                let (st, body) = raw_status(
                    port,
                    "/api/events?limit=5",
                    "Authorization: Bearer reads-one-secret\r\n",
                );
                assert_eq!(st, 200, "{body}");
                let (st, body) = raw_status(
                    port,
                    "/api/overview",
                    "Authorization: Bearer reads-one-secret\r\n",
                );
                assert_eq!(st, 200, "{body}");
            }

            let live_id = store
                .append(spawn_core::event::NewEvent {
                    agent_id: spawn_core::id::AgentId::new("agent_tcp_reads1").unwrap(),
                    session_id: spawn_core::id::SessionId::new("session_tcp_reads1").unwrap(),
                    execution_id: None,
                    source: spawn_core::event::Source::Bridge,
                    source_event_id: Some("tcp-reads1-live".to_string()),
                    kind: spawn_core::event::EventKind::MessageReceived,
                })
                .unwrap()
                .record
                .position
                .0;
            for sse in [&mut sse1, &mut sse2] {
                let seen = read_tcp_until(sse, &format!("id: {live_id}\n"));
                assert!(seen.contains("\"session_tcp_reads1\""), "{seen}");
            }

            drop((sse1, sse2));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while pools.events.stats().0 != 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert_eq!(pools.reader.stats().0, 0);
            assert_eq!(pools.events.stats().0, 0);

            server.unblock();
            let _ = server_thread.join();
        });
    }

    fn send_method(
        token: Option<&'static str>,
        open: &str,
        method: &str,
        path: &str,
        headers: &str,
        body: &str,
    ) -> Answer {
        let len_hdr = if body.is_empty() {
            String::new()
        } else {
            format!("Content-Length: {}\r\n", body.len())
        };
        exchange(
            token,
            open,
            None,
            &format!(
                "{method} {path} HTTP/1.1\r\n{headers}{len_hdr}Connection: close\r\n\r\n{body}"
            ),
        )
    }

    fn raw_method(port: u16, method: &str, path: &str, headers: &str, body: &str) -> Answer {
        use std::io::{Read, Write};
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        let len_hdr = if body.is_empty() {
            String::new()
        } else {
            format!("Content-Length: {}\r\n", body.len())
        };
        client
            .write_all(
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{headers}{len_hdr}Connection: close\r\n\r\n{body}"
                )
                .as_bytes(),
            )
            .expect("send");
        let mut raw = String::new();
        let _ = client.read_to_string(&mut raw);
        let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        Answer {
            status: head
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0),
            head: head.to_string(),
            body: serde_json::from_str(resp_body).unwrap_or(serde_json::Value::Null),
        }
    }

    fn assert_viewer_rbac_matrix(viewer: &str, expired: &str, tampered: &str, wrong_secret: &str) {
        let viewer_json = format!(
            "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\nContent-Type: application/json\r\n"
        );
        let mutations = [
            ("POST", INPUT, r#"{"text":"hi","key":"k1"}"#, false),
            (
                "POST",
                "/api/sessions/session_supervisor/key",
                r#"{"key":"enter","key_id":"k2"}"#,
                false,
            ),
            (
                "POST",
                "/api/missions/1/resume",
                r#"{"halt":1,"key":"k3"}"#,
                false,
            ),
            (
                "POST",
                "/api/sessions/session_supervisor/restart",
                r#"{"key":"k4"}"#,
                false,
            ),
            (
                "POST",
                "/api/sessions/session_supervisor/reassign",
                r#"{"key":"k5"}"#,
                false,
            ),
            (
                "POST",
                "/api/approvals/session_supervisor/act",
                r#"{"probe":true}"#,
                false,
            ),
            (
                "POST",
                "/api/master/message",
                r#"{"text":"hi","key":"k6"}"#,
                false,
            ),
            ("POST", "/api/features/scan", "{}", false),
            (
                "POST",
                "/api/features/associate",
                r#"{"path":"a","features":["b"]}"#,
                false,
            ),
            ("PUT", "/api/fleet", "{}", false),
            ("PATCH", "/api/missions", "{}", false),
            ("DELETE", INPUT, "", false),
            ("POST", "/", "{}", false),
            ("POST", INPUT, r#"{"text":"hi","key":"k7"}"#, true),
        ];
        for (method, path, body, use_query) in mutations {
            let (target, hdrs) = if use_query {
                (
                    format!("{path}?token={viewer}"),
                    "Host: 127.0.0.1:PORT\r\nContent-Type: application/json\r\n".to_string(),
                )
            } else {
                (path.to_string(), viewer_json.clone())
            };
            let ans = send_method(Some("secret"), "127.0.0.0/8", method, &target, &hdrs, body);
            assert_eq!(ans.status, 403, "{method} {path}: {ans:?}");
            assert_eq!(
                ans.body["error"].as_str(),
                Some(super::auth_token::READONLY_MUTATION_ERROR),
                "{method} {path}: {ans:?}"
            );
        }

        for bad in [expired, tampered, wrong_secret] {
            let hdrs = format!(
                "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {bad}\r\nContent-Type: application/json\r\n"
            );
            let bad_get = send_method(
                Some("secret"),
                "127.0.0.0/8",
                "GET",
                "/api/overview",
                &hdrs,
                "",
            );
            assert_eq!(bad_get.status, 401, "{bad_get:?}");
            assert!(
                bad_get.head.contains("WWW-Authenticate: Bearer"),
                "{}",
                bad_get.head
            );

            let bad_post = send_method(Some("secret"), "127.0.0.0/8", "POST", INPUT, &hdrs, BODY);
            assert_eq!(bad_post.status, 401, "{bad_post:?}");
        }
    }

    #[test]
    fn viewer_token_http_rbac_allows_static_and_blocks_all_mutations_with_403() {
        let now = super::auth_token::current_epoch_secs().expect("clock");
        let (viewer, _) =
            super::auth_token::mint_viewer_token("secret", now, 3_600).expect("mint viewer");
        let (expired, _) =
            super::auth_token::mint_viewer_token("secret", now.saturating_sub(120), 60)
                .expect("mint expired");
        let mut tampered_bytes = viewer.clone().into_bytes();
        let last = tampered_bytes.len() - 1;
        tampered_bytes[last] = if tampered_bytes[last] == b'A' {
            b'B'
        } else {
            b'A'
        };
        let tampered = String::from_utf8(tampered_bytes).expect("ascii");
        let (wrong_secret, _) =
            super::auth_token::mint_viewer_token("other-secret", now, 3_600).expect("mint wrong");

        let viewer_auth = format!("Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\n");
        let root_get = send_method(
            Some("secret"),
            "",
            "GET",
            "/manifest.webmanifest",
            &viewer_auth,
            "",
        );
        assert_eq!(root_get.status, 200, "{}", root_get.head);
        let root_head = send_method(
            Some("secret"),
            "",
            "HEAD",
            "/manifest.webmanifest",
            &viewer_auth,
            "",
        );
        assert_eq!(root_head.status, 200, "{}", root_head.head);

        assert_viewer_rbac_matrix(&viewer, &expired, &tampered, &wrong_secret);

        let admin_post = post(Some("secret"), "", None, INPUT, SCRIPT, BODY);
        assert_ne!(admin_post.status, 401, "{admin_post:?}");
        assert_ne!(admin_post.status, 403, "{admin_post:?}");
    }

    #[test]
    fn viewer_token_precedence_and_tokenless_explicit_credentials_fail_closed_with_401() {
        let now = super::auth_token::current_epoch_secs().expect("clock");
        let (viewer, _) =
            super::auth_token::mint_viewer_token("secret", now, 3_600).expect("mint viewer");
        let (expired, _) =
            super::auth_token::mint_viewer_token("secret", now.saturating_sub(120), 60)
                .expect("mint expired");

        // Authorization: Bearer takes strict precedence over ?token=.
        let bad_bearer_good_query = send_method(
            Some("secret"),
            "127.0.0.0/8",
            "GET",
            "/api/overview?token=secret",
            "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer wrong-secret\r\n",
            "",
        );
        assert_eq!(bad_bearer_good_query.status, 401);
        assert!(
            bad_bearer_good_query
                .head
                .contains("WWW-Authenticate: Bearer")
        );

        let expired_bearer_valid_query = send_method(
            Some("secret"),
            "127.0.0.0/8",
            "GET",
            &format!("/api/overview?token={viewer}"),
            &format!("Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {expired}\r\n"),
            "",
        );
        assert_eq!(expired_bearer_valid_query.status, 401);

        let viewer_bearer_admin_query_post = send_method(
            Some("secret"),
            "",
            "POST",
            "/api/sessions/session_supervisor/input?token=secret",
            &format!(
                "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\nContent-Type: application/json\r\n"
            ),
            r#"{"text":"hi","key":"k-prec"}"#,
        );
        assert_eq!(viewer_bearer_admin_query_post.status, 403);

        let admin_bearer_bad_query = send_method(
            Some("secret"),
            "",
            "GET",
            "/api/overview?token=not-valid",
            "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n",
            "",
        );
        assert_ne!(admin_bearer_bad_query.status, 401);
        assert_ne!(admin_bearer_bad_query.status, 403);

        // Token-less server rejects ANY explicit credential fail-closed with 401.
        for (method, path, hdrs) in [
            (
                "GET",
                "/api/overview",
                "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer arbitrary-token\r\n",
            ),
            (
                "GET",
                "/api/overview",
                &format!("Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\n"),
            ),
            (
                "GET",
                "/api/overview?token=arbitrary-query-token",
                "Host: 127.0.0.1:PORT\r\n",
            ),
            (
                "POST",
                INPUT,
                "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer arbitrary-token\r\nContent-Type: application/json\r\n",
            ),
        ] {
            let ans = send_method(None, "", method, path, hdrs, "");
            assert_eq!(ans.status, 401, "{method} {path}: {ans:?}");
            assert!(
                ans.head.contains("WWW-Authenticate: Bearer"),
                "{}",
                ans.head
            );
        }

        // Credential-less token-less request with foreign Host still answers 403.
        let foreign_host = send_method(
            None,
            "",
            "GET",
            "/api/overview",
            "Host: attacker.example:PORT\r\n",
            "",
        );
        assert_eq!(foreign_host.status, 403);
    }

    fn with_live_viewer_server(
        owner: &str,
        master: &str,
        body: impl FnOnce(u16, &Arc<super::ipc::ServePools>),
    ) {
        with_live_viewer_server_with_agent_socket(owner, master, None, body);
    }

    fn with_live_viewer_server_with_agent_socket(
        owner: &str,
        master: &str,
        agent_socket: Option<PathBuf>,
        body: impl FnOnce(u16, &Arc<super::ipc::ServePools>),
    ) {
        let config = super::ipc::PoolConfig {
            reads: 2,
            writes: 1,
            node: 1,
            events: 2,
            wait_timeout: std::time::Duration::from_millis(500),
        };
        let pools = super::ipc::ServePools::from_serve_env(Some(owner), None, config)
            .expect("pools")
            .expect("configured");
        let server = Arc::new(BoundServer::bind("127.0.0.1:0").expect("listen"));
        let port = server.address().port();
        let shared = Arc::new(Shared {
            web: std::env::temp_dir(),
            token: Some(master.to_string()),
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Ok(Some(Arc::clone(&pools))),
            agent_socket,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        });
        let streams = Slots::with_per_peer(stream::SSE_SLOTS, Some(stream::STREAMS_PER_PEER));
        let server_for_loop = Arc::clone(&server);
        let server_shared = Arc::clone(&shared);
        let server_streams = Arc::clone(&streams);
        let server_thread = std::thread::spawn(move || {
            super::serve_requests_with_queue(
                &server_for_loop,
                &server_shared,
                MAX_IN_FLIGHT,
                super::MAX_REQUEST_QUEUE,
                &server_streams,
            )
        });
        body(port, &pools);
        server.unblock();
        let _ = server_thread.join();
    }

    fn open_query_sse(port: u16, token: &str) -> std::net::TcpStream {
        use std::io::Write;
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        write!(
            client,
            "GET /api/stream?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        )
        .unwrap();
        client.flush().unwrap();
        let _ = read_tcp_until(&mut client, "event: ready\n");
        client
    }

    fn verify_live_viewer_requests(
        port: u16,
        master: &str,
        viewer: &str,
        expired: &str,
        store: &spawn_postgres::PostgresStore,
    ) {
        use spawn_core::port::EventLog;

        let bearer_hdr = format!("Authorization: Bearer {viewer}\r\n");
        for (path, hdr) in [
            ("/api/overview", bearer_hdr.as_str()),
            ("/api/fleet", bearer_hdr.as_str()),
            (&format!("/api/overview?token={viewer}"), ""),
        ] {
            let (st, body) = raw_status(port, path, hdr);
            assert_eq!(st, 200, "GET {path}: {body}");
        }
        let head_ans = raw_method(port, "HEAD", "/api/overview", &bearer_hdr, "");
        assert_eq!(head_ans.status, 200, "{}", head_ans.head);

        let mut sse_bearer = open_tcp_sse(port, viewer);
        let mut sse_query = open_query_sse(port, viewer);
        let (expired_st, _) = raw_status(
            port,
            "/api/stream",
            &format!("Authorization: Bearer {expired}\r\n"),
        );
        assert_eq!(expired_st, 401);

        let live_id = store
            .append(spawn_core::event::NewEvent {
                agent_id: spawn_core::id::AgentId::new("agent_viewer_sse").unwrap(),
                session_id: spawn_core::id::SessionId::new("session_viewer_sse").unwrap(),
                execution_id: None,
                source: spawn_core::event::Source::Bridge,
                source_event_id: Some("viewer-sse-live".to_string()),
                kind: spawn_core::event::EventKind::MessageReceived,
            })
            .unwrap()
            .record
            .position
            .0;
        for sse in [&mut sse_bearer, &mut sse_query] {
            let seen = read_tcp_until(sse, &format!("id: {live_id}\n"));
            assert!(seen.contains("\"session_viewer_sse\""), "{seen}");
        }
        drop((sse_bearer, sse_query));

        let viewer_post = raw_method(
            port,
            "POST",
            "/api/sessions/session_viewer_sse/input",
            &format!("{bearer_hdr}Content-Type: application/json\r\n"),
            r#"{"probe":true}"#,
        );
        assert_eq!(viewer_post.status, 403, "{viewer_post:?}");
        assert_eq!(
            viewer_post.body["error"].as_str(),
            Some(super::auth_token::READONLY_MUTATION_ERROR)
        );

        let admin_post = raw_method(
            port,
            "POST",
            "/api/sessions/session_viewer_sse/input",
            &format!("Authorization: Bearer {master}\r\nContent-Type: application/json\r\n"),
            r#"{"probe":true}"#,
        );
        assert_eq!(admin_post.status, 200, "{admin_post:?}");
        assert_eq!(admin_post.body["writable"], true);
    }

    #[test]
    fn viewer_token_live_http_reads_and_sse_stream_succeed_while_mutations_return_403() {
        in_test_schema(|owner, store| {
            execution_starts(store);
            let master = "viewer-live-master-secret";
            let now = super::auth_token::current_epoch_secs().expect("clock");
            let (viewer, _) =
                super::auth_token::mint_viewer_token(master, now, 3_600).expect("mint viewer");
            let (expired, _) =
                super::auth_token::mint_viewer_token(master, now.saturating_sub(120), 60)
                    .expect("mint expired");
            with_live_viewer_server(owner, master, |port, _pools| {
                verify_live_viewer_requests(port, master, &viewer, &expired, store);
            });
        });
    }

    fn open_close_query_sse(port: u16, token: &str) -> std::net::TcpStream {
        use std::io::Write;
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        write!(
            client,
            "GET /api/stream?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        client.flush().unwrap();
        let _ = read_tcp_until(&mut client, "event: ready\n");
        client
    }

    fn assert_no_trailing_bytes(client: &mut std::net::TcpStream) {
        use std::io::Read as _;
        client
            .set_read_timeout(Some(std::time::Duration::from_millis(400)))
            .expect("short timeout");
        let mut buf = [0_u8; 256];
        match client.read(&mut buf) {
            Ok(0) => {}
            Ok(n) => panic!(
                "unexpected bytes after chunked EOF: {:?}",
                String::from_utf8_lossy(&buf[..n])
            ),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => panic!("unexpected trailing read error: {err}"),
        }
    }

    #[test]
    fn viewer_token_sse_stream_closes_at_expiry_without_post_expiry_events() {
        use spawn_core::port::EventLog as _;
        use std::io::Read as _;

        in_test_schema(|owner, store| {
            execution_starts(store);
            let master = "viewer-sse-expiry-master";
            with_live_viewer_server(owner, master, |port, pools| {
                let now = super::auth_token::current_epoch_secs().expect("clock");
                let (short_viewer, expires_at_ms) =
                    super::auth_token::mint_viewer_token(master, now, 2)
                        .expect("mint 2s viewer token");
                let mut sse_keepalive = open_tcp_sse(port, &short_viewer);
                let mut sse_close = open_close_query_sse(port, &short_viewer);
                sse_close
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .expect("read timeout");

                while super::auth_token::current_epoch_ms()
                    .is_some_and(|ms| ms < expires_at_ms + 1_000)
                {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }

                let after_id = store
                    .append(spawn_core::event::NewEvent {
                        agent_id: spawn_core::id::AgentId::new("agent_viewer_expired_sse").unwrap(),
                        session_id: spawn_core::id::SessionId::new("session_viewer_expired_sse")
                            .unwrap(),
                        execution_id: None,
                        source: spawn_core::event::Source::Bridge,
                        source_event_id: Some("viewer-sse-after-expiry".to_string()),
                        kind: spawn_core::event::EventKind::MessageReceived,
                    })
                    .unwrap()
                    .record
                    .position
                    .0;
                std::thread::sleep(std::time::Duration::from_millis(350));

                let mut close_tail = String::new();
                sse_close
                    .read_to_string(&mut close_tail)
                    .expect("expired Connection: close SSE must end at TCP EOF");
                assert!(close_tail.ends_with("0\r\n\r\n"), "{close_tail:?}");

                let ka_tail = read_tcp_until(&mut sse_keepalive, "0\r\n\r\n");
                assert_no_trailing_bytes(&mut sse_keepalive);

                for tail in [&close_tail, &ka_tail] {
                    assert!(
                        !tail.contains("session_viewer_expired_sse"),
                        "post-expiry event leaked to expired SSE stream: {tail}"
                    );
                    assert!(
                        !tail.contains(&format!("id: {after_id}\n")),
                        "post-expiry event id leaked to expired SSE stream: {tail}"
                    );
                }
                drop((sse_close, sse_keepalive));

                let bearer_hdr = format!("Authorization: Bearer {short_viewer}\r\n");
                let (overview_st, overview_body) = raw_status(port, "/api/overview", &bearer_hdr);
                assert_eq!(overview_st, 401, "{overview_body}");
                let (stream_bearer_st, stream_bearer_body) =
                    raw_status(port, "/api/stream", &bearer_hdr);
                assert_eq!(stream_bearer_st, 401, "{stream_bearer_body}");
                let (stream_query_st, stream_query_body) =
                    raw_status(port, &format!("/api/stream?token={short_viewer}"), "");
                assert_eq!(stream_query_st, 401, "{stream_query_body}");

                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while pools.events.stats().0 != 0 && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                assert_eq!(pools.events.stats().0, 0);
            });
        });
    }

    fn write_mock_herdr_frame(
        stream: &mut std::os::unix::net::UnixStream,
        channel: u32,
        kind: u8,
        payload: &[u8],
    ) {
        use std::io::Write as _;
        let mut header = [0_u8; 9];
        header[0..4].copy_from_slice(&channel.to_le_bytes());
        header[4] = kind;
        let len = u32::try_from(payload.len()).expect("frame fits u32");
        header[5..9].copy_from_slice(&len.to_le_bytes());
        let _ = stream.write_all(&header);
        let _ = stream.write_all(payload);
    }

    struct MockAgentServerState {
        selected: std::sync::atomic::AtomicUsize,
        turn: std::sync::atomic::AtomicU64,
        mutations: std::sync::atomic::AtomicUsize,
        external_screen_reads: std::sync::atomic::AtomicUsize,
    }

    fn handle_mock_framed_attach(
        mut stream: std::os::unix::net::UnixStream,
        state: &MockAgentServerState,
    ) {
        use std::io::{Read as _, Write as _};
        let hello_ack =
            "{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n";
        if stream.write_all(hello_ack.as_bytes()).is_err() {
            return;
        }
        let mut hdr = [0_u8; 9];
        if stream.read_exact(&mut hdr).is_err() {
            return;
        }
        let payload_len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
        let mut payload = vec![0_u8; payload_len.min(64 * 1024)];
        if stream.read_exact(&mut payload).is_err() {
            return;
        }
        let req: serde_json::Value =
            serde_json::from_slice(&payload).unwrap_or(serde_json::Value::Null);
        if req["params"]["terminal"].as_str() == Some("t2") {
            state
                .external_screen_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let attach_ack = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"channel\":1}}";
        write_mock_herdr_frame(&mut stream, 0, 0, attach_ack);
        let sel = state.selected.load(std::sync::atomic::Ordering::SeqCst);
        let paint = if sel == 0 {
            concat!(
                "\x18\x1b[!p\x1b[?1049l\x1b[H\x1b[2J",
                "Select action:\r\n",
                "  \x1b[0;7m1. Allow\x1b[0m\r\n",
                "  2. Deny",
                "\x1b(B\x1b[0m\x1b[2;3H\x1b[?25l\x1b[?9001l",
            )
        } else {
            concat!(
                "\x18\x1b[!p\x1b[?1049l\x1b[H\x1b[2J",
                "Select action:\r\n",
                "  1. Allow\r\n",
                "  \x1b[0;7m2. Deny\x1b[0m",
                "\x1b(B\x1b[0m\x1b[3;3H\x1b[?25l\x1b[?9001l",
            )
        };
        write_mock_herdr_frame(&mut stream, 1, 0, paint.as_bytes());
        write_mock_herdr_frame(&mut stream, 1, 2, b"");
    }

    fn mock_agent_list_result(turn_now: u64) -> serde_json::Value {
        json!({
            "terminals": [
                {
                    "address": "t1",
                    "name": "managed-worker",
                    "labels": {
                        "spawn_owner": "loop-a",
                        "spawn_terminal": "spawn-exec_1"
                    },
                    "argv": ["claude"],
                    "cwd": "/repo",
                    "state": "live",
                    "pid": 101,
                    "cols": 120,
                    "rows": 40,
                    "title": "claude",
                    "turn": turn_now,
                    "keep": false
                },
                {
                    "address": "t2",
                    "name": "human-pty",
                    "labels": {},
                    "argv": ["python3", "menu.py"],
                    "cwd": "/tmp",
                    "state": "live",
                    "pid": 202,
                    "cols": 120,
                    "rows": 40,
                    "title": "menu",
                    "status": { "state": "idle" },
                    "turn": turn_now,
                    "keep": false
                }
            ],
            "hidden_finished": 0,
            "machines": []
        })
    }

    fn mock_agent_get_reply(
        id: &serde_json::Value,
        term: &str,
        turn_now: u64,
    ) -> serde_json::Value {
        if term != "t1" && term != "t2" {
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32000,
                    "message": format!("{term} not found"),
                    "data": { "kind": "not_found" }
                }
            });
        }
        let labels = if term == "t1" {
            json!({ "spawn_owner": "loop-a", "spawn_terminal": "spawn-exec_1" })
        } else {
            json!({})
        };
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "address": term,
                "labels": labels,
                "state": "live",
                "pid": if term == "t1" { 101 } else { 202 },
                "cols": 120,
                "rows": 40,
                "title": "menu",
                "status": { "state": "idle" },
                "turn": turn_now
            }
        })
    }

    fn mock_agent_rpc_reply(
        req: &serde_json::Value,
        state: &MockAgentServerState,
    ) -> serde_json::Value {
        let method = req["method"].as_str().unwrap_or_default();
        let params = &req["params"];
        let turn_now = state.turn.load(std::sync::atomic::Ordering::SeqCst);
        match method {
            "terminal.list" => json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": mock_agent_list_result(turn_now)
            }),
            "terminal.get" => {
                let term = params["terminal"].as_str().unwrap_or_default();
                mock_agent_get_reply(&req["id"], term, turn_now)
            }
            "terminal.read" => {
                if params["terminal"].as_str() == Some("t2") {
                    state
                        .external_screen_reads
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "text": "Select action:\n  1. Allow\n  2. Deny\n",
                        "complete": true,
                        "how": "screen"
                    }
                })
            }
            "terminal.keys" => {
                state
                    .mutations
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if params["keys"]
                    .as_array()
                    .is_some_and(|ks| ks.iter().any(|k| k.as_str() == Some("down")))
                {
                    state.selected.store(1, std::sync::atomic::Ordering::SeqCst);
                }
                let next_turn = state.turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": { "status": "idle", "turn": next_turn }
                })
            }
            "terminal.send" => {
                state
                    .mutations
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let next_turn = state.turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": { "status": "working", "turn": next_turn, "started": true }
                })
            }
            "terminal.interrupt" => {
                state
                    .mutations
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": { "outcome": "stopped", "key": "esc" }
                })
            }
            "terminal.wait" => json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "terminal": params["terminal"],
                    "ended": true,
                    "reason": "status",
                    "status": "idle",
                    "turn": turn_now
                }
            }),
            other => panic!("unexpected mock agent rpc method: {other}"),
        }
    }

    fn spawn_mock_agent_uds(
        sock: &std::path::Path,
    ) -> (std::thread::JoinHandle<()>, Arc<MockAgentServerState>) {
        use std::io::{BufRead as _, Write as _};
        let listener = std::os::unix::net::UnixListener::bind(sock).expect("bind mock agent uds");
        let state = Arc::new(MockAgentServerState {
            selected: std::sync::atomic::AtomicUsize::new(0),
            turn: std::sync::atomic::AtomicU64::new(1),
            mutations: std::sync::atomic::AtomicUsize::new(0),
            external_screen_reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let srv_state = Arc::clone(&state);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    break;
                };
                let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone stream"));
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.is_empty() {
                    continue;
                }
                let req: serde_json::Value = serde_json::from_str(&line).expect("valid mock rpc");
                let method = req["method"].as_str().unwrap_or_default();
                if method == "__stop" {
                    let _ = (&stream).write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
                    break;
                }
                if method == "hello" && req["params"]["framed"] == true {
                    drop(reader);
                    handle_mock_framed_attach(stream, &srv_state);
                    continue;
                }
                let resp = mock_agent_rpc_reply(&req, &srv_state);
                let _ = (&stream).write_all(format!("{resp}\n").as_bytes());
            }
        });
        (handle, state)
    }

    fn stop_mock_agent_uds(sock: &std::path::Path) {
        use std::io::Write as _;
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(sock) {
            let _ = stream
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"__stop\",\"params\":{}}\n");
        }
    }

    fn assert_agent_http_auth_and_viewer(
        port: u16,
        viewer: &str,
        expired: &str,
        srv_state: &MockAgentServerState,
    ) {
        use spawn_core::tui::{KeyChord, KeyChordSequence, TerminalOrigin, TuiAction, TuiSnapshot};

        for (method, path, body) in [
            ("GET", "/api/agents", ""),
            ("GET", "/api/agents/t2/snapshot", ""),
            ("GET", "/api/agents/t2/events", ""),
            ("POST", "/api/agents/t2/action", "{}"),
        ] {
            let anon = raw_method(port, method, path, "", body);
            assert_eq!(anon.status, 401, "anon {method} {path}: {anon:?}");
            let exp_ans = raw_method(
                port,
                method,
                path,
                &format!("Authorization: Bearer {expired}\r\nContent-Type: application/json\r\n"),
                body,
            );
            assert_eq!(exp_ans.status, 401, "expired {method} {path}: {exp_ans:?}");
        }

        let viewer_hdr = format!("Authorization: Bearer {viewer}\r\n");
        for path in ["/api/agents", "/api/agents?all=true"] {
            let list_ans = raw_method(port, "GET", path, &viewer_hdr, "");
            assert_eq!(list_ans.status, 200, "{path}: {list_ans:?}");
            assert_eq!(
                list_ans.body["count"], 1,
                "viewer only sees SpawnManaged: {list_ans:?}"
            );
            let row = &list_ans.body["agents"][0];
            assert_eq!(row["address"], "t1");
            let origin: TerminalOrigin =
                serde_json::from_value(row["origin"].clone()).expect("parse origin");
            assert!(matches!(origin, TerminalOrigin::SpawnManaged { .. }));
        }
        assert_eq!(
            raw_method(port, "HEAD", "/api/agents", &viewer_hdr, "").status,
            200
        );

        let managed_snap = raw_method(port, "GET", "/api/agents/t1/snapshot", &viewer_hdr, "");
        assert_eq!(managed_snap.status, 200, "{managed_snap:?}");
        let t1_snap: TuiSnapshot =
            serde_json::from_value(managed_snap.body.clone()).expect("t1 snapshot");
        assert_eq!(t1_snap.address(), "t1");
        assert_eq!(
            raw_method(port, "HEAD", "/api/agents/t1/snapshot", &viewer_hdr, "").status,
            200
        );

        let managed_events = raw_method(port, "GET", "/api/agents/t1/events", &viewer_hdr, "");
        assert_eq!(managed_events.status, 200, "{managed_events:?}");
        assert_eq!(managed_events.body["address"], "t1");
        assert!(managed_events.body["events"].is_array());
        assert_eq!(
            raw_method(port, "HEAD", "/api/agents/t1/events", &viewer_hdr, "").status,
            200
        );

        for method in ["GET", "HEAD"] {
            for ext_path in ["/api/agents/t2/snapshot", "/api/agents/t2/events"] {
                let denied = raw_method(port, method, ext_path, &viewer_hdr, "");
                assert_eq!(
                    denied.status, 403,
                    "viewer {method} external {ext_path} must 403: {denied:?}"
                );
            }
        }
        assert_eq!(
            srv_state
                .external_screen_reads
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "ReadOnlyViewer must never read external PTY screen"
        );

        let viewer_json_hdr = format!("{viewer_hdr}Content-Type: application/json\r\n");
        let down_json = serde_json::to_string(&TuiAction::SendKeys {
            keys: KeyChordSequence::single(KeyChord::parse("down").expect("down")),
            expected_guard: Some(t1_snap.guard()),
        })
        .expect("serialize action");
        for path in ["/api/agents/t1/action", "/api/agents/t2/action"] {
            let viewer_action = raw_method(port, "POST", path, &viewer_json_hdr, &down_json);
            assert_eq!(viewer_action.status, 403, "{path}: {viewer_action:?}");
            assert_eq!(
                viewer_action.body["error"].as_str(),
                Some(super::auth_token::READONLY_MUTATION_ERROR)
            );
        }
        assert_eq!(
            srv_state
                .mutations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    fn assert_agent_http_admin_validation(port: u16, admin_hdr: &str, admin_json_hdr: &str) {
        use spawn_core::tui::TerminalOrigin;
        let list_ans = raw_method(port, "GET", "/api/agents", admin_hdr, "");
        assert_eq!(list_ans.status, 200, "{list_ans:?}");
        assert_eq!(list_ans.body["count"], 2);
        let origins: Vec<TerminalOrigin> = list_ans.body["agents"]
            .as_array()
            .expect("agents")
            .iter()
            .map(|item| serde_json::from_value(item["origin"].clone()).expect("origin"))
            .collect();
        assert!(origins.contains(&TerminalOrigin::External));
        assert_eq!(
            raw_method(port, "GET", "/api/agents?all=maybe", admin_hdr, "").status,
            400
        );
        assert_eq!(
            raw_method(
                port,
                "GET",
                "/api/agents/bad%20addr/snapshot",
                admin_hdr,
                ""
            )
            .status,
            400
        );
        assert_eq!(
            raw_method(port, "GET", "/api/agents/a%2Fb%2Fc/snapshot", admin_hdr, "").status,
            400
        );
        assert_eq!(
            raw_method(port, "GET", "/api/agents/missing/snapshot", admin_hdr, "").status,
            404
        );
        assert_eq!(
            raw_method(port, "GET", "/api/agents/missing/events", admin_hdr, "").status,
            404
        );
        for bad_ev in [
            "/api/agents/t1/events?limit=0",
            "/api/agents/t1/events?limit=1001",
            "/api/agents/t1/events?limit=abc",
            "/api/agents/t1/events?after_key=",
            &format!("/api/agents/t1/events?after_key={}", "k".repeat(300)),
        ] {
            assert_eq!(
                raw_method(port, "GET", bad_ev, admin_hdr, "").status,
                400,
                "{bad_ev}"
            );
        }
        assert_eq!(
            raw_method(port, "POST", "/api/agents/t1/events", admin_json_hdr, "{}").status,
            405
        );
        let admin_events = raw_method(port, "GET", "/api/agents/t2/events?limit=10", admin_hdr, "");
        assert_eq!(admin_events.status, 200, "{admin_events:?}");
        assert_eq!(admin_events.body["address"], "t2");
        assert!(admin_events.body["count"].as_u64().is_some());
        assert!(admin_events.body["summary"]["health"]["health"].is_string());
        if let Some(cursor) = admin_events.body["latest_key"].as_str() {
            let delta = raw_method(
                port,
                "GET",
                &format!("/api/agents/t2/events?after_key={cursor}"),
                admin_hdr,
                "",
            );
            assert_eq!(delta.status, 200, "{delta:?}");
            assert_eq!(delta.body["count"], 0);
            assert_eq!(delta.body["cursor_reset"], false);
        }
        assert_eq!(
            raw_method(port, "POST", "/api/agents", admin_json_hdr, "{}").status,
            405
        );
        assert_eq!(
            raw_method(port, "GET", "/api/agents/t2/action", admin_hdr, "").status,
            405
        );

        for bad_body in [
            "{}",
            r#"{"action":"send_text","text":"","policy":{"kind":"when_unblocked"}}"#,
            r#"{"action":"send_text","text":"x","policy":{"kind":"force_even_if_blocked","expected_guard":"0x1"}}"#,
            r#"{"action":"wait_settled","timeout_ms":0}"#,
        ] {
            let invalid = raw_method(
                port,
                "POST",
                "/api/agents/t2/action",
                admin_json_hdr,
                bad_body,
            );
            assert_eq!(invalid.status, 400, "{bad_body}: {invalid:?}");
        }
    }

    fn assert_agent_http_admin_keys_and_guard(
        port: u16,
        admin_hdr: &str,
        admin_json_hdr: &str,
    ) -> spawn_core::tui::ScreenGuard {
        use spawn_core::tui::{
            KeyChord, KeyChordSequence, SnapshotFidelity, TerminalLiveState, TuiAction,
            TuiActionOutcome, TuiSnapshot,
        };

        let snap_ans = raw_method(port, "GET", "/api/agents/t2/snapshot", admin_hdr, "");
        assert_eq!(snap_ans.status, 200, "{snap_ans:?}");
        let snap1: TuiSnapshot =
            serde_json::from_value(snap_ans.body.clone()).expect("TuiSnapshot JSON");
        assert!(matches!(
            snap1.fidelity(),
            SnapshotFidelity::StyledVt { .. }
        ));
        assert!(matches!(
            snap1.live_state(),
            TerminalLiveState::Live { pid: Some(202) }
        ));
        let guard1 = snap1.guard();
        let down_json = serde_json::to_string(&TuiAction::SendKeys {
            keys: KeyChordSequence::single(KeyChord::parse("down").expect("down")),
            expected_guard: Some(guard1),
        })
        .expect("serialize down");

        let exec_down = raw_method(
            port,
            "POST",
            "/api/agents/t2/action",
            admin_json_hdr,
            &down_json,
        );
        assert_eq!(exec_down.status, 200, "{exec_down:?}");
        let down_outcome: TuiActionOutcome =
            serde_json::from_value(exec_down.body).expect("KeysSent");
        assert!(matches!(down_outcome, TuiActionOutcome::KeysSent { .. }));

        let enter_stale = serde_json::to_string(&TuiAction::SendKeys {
            keys: KeyChordSequence::single(KeyChord::parse("enter").expect("enter")),
            expected_guard: Some(guard1),
        })
        .expect("serialize enter");
        let stale_res = raw_method(
            port,
            "POST",
            "/api/agents/t2/action",
            admin_json_hdr,
            &enter_stale,
        );
        assert_eq!(stale_res.status, 409, "{stale_res:?}");

        let fresh_snap: TuiSnapshot = serde_json::from_value(
            raw_method(port, "GET", "/api/agents/t2/snapshot", admin_hdr, "").body,
        )
        .expect("fresh snapshot");
        let guard2 = fresh_snap.guard();
        assert_ne!(guard2, guard1);
        guard2
    }

    fn assert_agent_http_admin_actions(port: u16, admin_hdr: &str, admin_json_hdr: &str) {
        use spawn_core::tui::{SendPolicy, TuiAction, TuiActionOutcome, WaitReason};

        let guard2 = assert_agent_http_admin_keys_and_guard(port, admin_hdr, admin_json_hdr);

        let send_guarded = serde_json::to_string(&TuiAction::SendText {
            text: "proceed".to_string(),
            policy: SendPolicy::OnlyIf {
                expected_guard: guard2,
                status: None,
            },
            wait_timeout_ms: Some(1_000),
        })
        .expect("serialize guarded send");
        let send_res = raw_method(
            port,
            "POST",
            "/api/agents/t2/action",
            admin_json_hdr,
            &send_guarded,
        );
        assert_eq!(send_res.status, 200, "{send_res:?}");
        assert!(matches!(
            serde_json::from_value::<TuiActionOutcome>(send_res.body).expect("TextSent"),
            TuiActionOutcome::TextSent { .. }
        ));

        let int_body = serde_json::to_string(&TuiAction::Interrupt {
            timeout_ms: Some(1_000),
        })
        .expect("int");
        let int_res = raw_method(
            port,
            "POST",
            "/api/agents/t2/action",
            admin_json_hdr,
            &int_body,
        );
        assert_eq!(int_res.status, 200, "{int_res:?}");
        assert!(matches!(
            serde_json::from_value::<TuiActionOutcome>(int_res.body).expect("Interrupted"),
            TuiActionOutcome::Interrupted(_)
        ));

        let wait_body = serde_json::to_string(&TuiAction::WaitSettled {
            after_turn: None,
            output_contains: None,
            timeout_ms: 1_000,
        })
        .expect("wait");
        let wait_res = raw_method(
            port,
            "POST",
            "/api/agents/t2/action",
            admin_json_hdr,
            &wait_body,
        );
        assert_eq!(wait_res.status, 200, "{wait_res:?}");
        assert!(matches!(
            serde_json::from_value::<TuiActionOutcome>(wait_res.body).expect("Waited"),
            TuiActionOutcome::Waited(ref w) if w.ended() && w.reason == WaitReason::Status
        ));
    }

    #[test]
    fn agent_error_status_maps_closed_kinds_without_substring_guessing() {
        use spawn_host::herdr_global::GlobalErrorKind;
        for (kind, status) in [
            (GlobalErrorKind::InvalidParams, 400),
            (GlobalErrorKind::ForbiddenExternal, 403),
            (GlobalErrorKind::NotFound, 404),
            (GlobalErrorKind::GuardMismatch, 409),
            (GlobalErrorKind::UnobservableSelection, 409),
            (GlobalErrorKind::StateConflict, 409),
            (GlobalErrorKind::AmbiguousAddress, 409),
            (GlobalErrorKind::Unavailable, 503),
            (GlobalErrorKind::Internal, 500),
        ] {
            assert_eq!(super::agent_queue::agent_error_status(kind), status);
        }
    }

    #[test]
    fn agent_http_endpoints_enforce_rbac_snapshot_and_action_validation() {
        let sock_dir = short_uds_sock_dir("agent-http");
        let mock_sock = sock_dir.join("hc.sock");
        let (srv_handle, srv_state) = spawn_mock_agent_uds(&mock_sock);

        in_test_schema(|owner, store| {
            execution_starts(store);
            let master = "agent-http-master-secret";
            let now = super::auth_token::current_epoch_secs().expect("clock");
            let (viewer, _) =
                super::auth_token::mint_viewer_token(master, now, 3_600).expect("mint viewer");
            let (expired, _) =
                super::auth_token::mint_viewer_token(master, now.saturating_sub(120), 60)
                    .expect("mint expired");

            with_live_viewer_server_with_agent_socket(
                owner,
                master,
                Some(mock_sock.clone()),
                |port, _pools| {
                    assert_agent_http_auth_and_viewer(port, &viewer, &expired, &srv_state);
                    let admin_hdr = format!("Authorization: Bearer {master}\r\n");
                    let admin_json_hdr = format!("{admin_hdr}Content-Type: application/json\r\n");
                    assert_agent_http_admin_validation(port, &admin_hdr, &admin_json_hdr);
                    assert_agent_http_admin_actions(port, &admin_hdr, &admin_json_hdr);
                },
            );
        });

        stop_mock_agent_uds(&mock_sock);
        srv_handle.join().expect("mock agent srv join");
    }

    fn assert_agent_queue_http_viewer_rbac_and_errors(
        port: u16,
        viewer_hdr: &str,
        admin_hdr: &str,
        admin_json_hdr: &str,
        srv_state: &MockAgentServerState,
    ) {
        let viewer_json_hdr = format!("{viewer_hdr}Content-Type: application/json\r\n");
        assert_eq!(
            raw_method(port, "GET", "/api/agents/t1/queue", viewer_hdr, "").status,
            200
        );
        for ext_get in ["/api/agents/t2/queue", "/api/agents/t2/queue/1"] {
            assert_eq!(
                raw_method(port, "GET", ext_get, viewer_hdr, "").status,
                403,
                "viewer GET {ext_get}"
            );
        }
        for (method, path, hdr, body) in [
            (
                "POST",
                "/api/agents/t1/queue",
                viewer_json_hdr.as_str(),
                r#"{"mode":"queue","text":"hi","key":"vk-1"}"#,
            ),
            (
                "POST",
                "/api/agents/t1/queue/drain",
                viewer_json_hdr.as_str(),
                "{}",
            ),
            (
                "PATCH",
                "/api/agents/t1/queue/1",
                viewer_json_hdr.as_str(),
                r#"{"text":"x"}"#,
            ),
            (
                "POST",
                "/api/agents/t1/queue/1/reorder",
                viewer_json_hdr.as_str(),
                r#"{"before_id":null}"#,
            ),
            (
                "POST",
                "/api/agents/t1/queue/1/promote",
                viewer_json_hdr.as_str(),
                "{}",
            ),
            ("POST", "/api/agents/t1/queue/1/requeue", viewer_hdr, ""),
            ("DELETE", "/api/agents/t1/queue/1", viewer_hdr, ""),
            (
                "POST",
                "/api/agents/t1/events/sync",
                viewer_json_hdr.as_str(),
                "{}",
            ),
        ] {
            let deny = raw_method(port, method, path, hdr, body);
            assert_eq!(deny.status, 403, "viewer {method} {path}: {deny:?}");
            assert_eq!(
                deny.body["error"].as_str(),
                Some(super::auth_token::READONLY_MUTATION_ERROR)
            );
        }
        assert_eq!(
            srv_state
                .mutations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            srv_state
                .external_screen_reads
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        assert_eq!(
            raw_method(port, "GET", "/api/agents/t1/queue/0", admin_hdr, "").status,
            400
        );
        assert_eq!(
            raw_method(port, "GET", "/api/agents/t1/queue/abc", admin_hdr, "").status,
            400
        );
        assert_eq!(
            raw_method(port, "GET", "/api/agents/t1/queue/", admin_hdr, "").status,
            404
        );
        assert_eq!(
            raw_method(port, "POST", "/api/agents/t1/queue/1/cancel", admin_hdr, "").status,
            404
        );
        for (method, path, hdr) in [
            ("DELETE", "/api/agents/t1/queue", admin_hdr),
            ("POST", "/api/agents/t1/queue/1", admin_json_hdr),
            ("GET", "/api/agents/t1/events/sync", admin_hdr),
        ] {
            let mna = raw_method(port, method, path, hdr, "");
            assert_eq!(mna.status, 405, "{method} {path}: {mna:?}");
            assert!(
                mna.head.to_ascii_lowercase().contains("\r\nallow:"),
                "{mna:?}"
            );
        }
    }

    fn assert_agent_queue_http_lifecycle_and_sync(
        port: u16,
        admin_hdr: &str,
        admin_json_hdr: &str,
        srv_state: &MockAgentServerState,
    ) {
        assert_agent_queue_http_crud_and_drain(port, admin_hdr, admin_json_hdr, srv_state);
        assert_agent_queue_http_events_sync(port, admin_hdr, admin_json_hdr);
    }

    fn assert_agent_queue_http_crud_and_drain(
        port: u16,
        admin_hdr: &str,
        admin_json_hdr: &str,
        srv_state: &MockAgentServerState,
    ) {
        let q1_body = r#"{"mode":"queue","text":"first step","key":"http-q-1"}"#;
        let q1 = raw_method(
            port,
            "POST",
            "/api/agents/t2/queue",
            admin_json_hdr,
            q1_body,
        );
        assert_eq!(q1.status, 202, "{q1:?}");
        assert_eq!(q1.body["replayed"], false);
        assert_eq!(q1.body["dispatched"], false);
        let id1 = q1.body["item"]["id"].as_i64().expect("id1");
        assert_eq!(
            srv_state
                .mutations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        let replay = raw_method(
            port,
            "POST",
            "/api/agents/t2/queue",
            admin_json_hdr,
            q1_body,
        );
        assert_eq!(replay.status, 200, "{replay:?}");
        assert_eq!(replay.body["replayed"], true);
        assert_eq!(replay.body["item"]["id"], id1);

        let mismatch_body = r#"{"mode":"queue","text":"tampered","key":"http-q-1"}"#;
        assert_eq!(
            raw_method(
                port,
                "POST",
                "/api/agents/t2/queue",
                admin_json_hdr,
                mismatch_body
            )
            .status,
            409
        );

        let q2 = raw_method(
            port,
            "POST",
            "/api/agents/t2/queue",
            admin_json_hdr,
            r#"{"mode":"queue","text":"second step","key":"http-q-2"}"#,
        );
        assert_eq!(q2.status, 202, "{q2:?}");
        let id2 = q2.body["item"]["id"].as_i64().expect("id2");

        let list = raw_method(port, "GET", "/api/agents/t2/queue", admin_hdr, "");
        assert_eq!(list.status, 200, "{list:?}");
        assert_eq!(list.body["queued_count"], 2);
        let got1 = raw_method(
            port,
            "GET",
            &format!("/api/agents/t2/queue/{id1}"),
            admin_hdr,
            "",
        );
        assert_eq!(got1.status, 200, "{got1:?}");
        assert_eq!(got1.body["text"], "first step");

        let edited = raw_method(
            port,
            "PATCH",
            &format!("/api/agents/t2/queue/{id1}"),
            admin_json_hdr,
            r#"{"text":"first edited"}"#,
        );
        assert_eq!(edited.status, 200, "{edited:?}");
        assert_eq!(edited.body["item"]["text"], "first edited");

        let reordered = raw_method(
            port,
            "POST",
            &format!("/api/agents/t2/queue/{id2}/reorder"),
            admin_json_hdr,
            &format!(r#"{{"before_id":{id1}}}"#),
        );
        assert_eq!(reordered.status, 200, "{reordered:?}");
        assert_eq!(reordered.body["items"][0]["id"], id2);

        let cancelled = raw_method(
            port,
            "DELETE",
            &format!("/api/agents/t2/queue/{id1}"),
            admin_hdr,
            "",
        );
        assert_eq!(cancelled.status, 200, "{cancelled:?}");
        assert_eq!(cancelled.body["item"]["status"], "cancelled");

        let drained = raw_method(port, "POST", "/api/agents/t2/queue/drain", admin_hdr, "");
        assert_eq!(drained.status, 200, "{drained:?}");
        assert_eq!(drained.body["drained"], true);
        assert_eq!(drained.body["item"]["id"], id2);
        assert_eq!(
            srv_state
                .mutations
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    fn assert_agent_queue_http_events_sync(port: u16, admin_hdr: &str, admin_json_hdr: &str) {
        let sync1 = raw_method(port, "POST", "/api/agents/t2/events/sync", admin_hdr, "");
        assert_eq!(sync1.status, 200, "{sync1:?}");
        let rec = sync1.body["received"].as_u64().expect("received");
        assert!(rec >= 1, "expected at least one event synced: {sync1:?}");
        assert_eq!(sync1.body["inserted"], rec);
        assert_eq!(sync1.body["deduplicated"], 0);

        let sync2 = raw_method(
            port,
            "POST",
            "/api/agents/t2/events/sync",
            admin_json_hdr,
            "{}",
        );
        assert_eq!(sync2.status, 200, "{sync2:?}");
        assert_eq!(sync2.body["inserted"], 0);
        assert_eq!(sync2.body["deduplicated"], rec);
    }

    fn assert_agent_queue_http_auto_replay_and_promote(
        port: u16,
        admin_hdr: &str,
        admin_json_hdr: &str,
        srv_state: &MockAgentServerState,
    ) {
        use spawn_core::tui::{KeyChord, KeyChordSequence, TuiAction, TuiSnapshot};

        let snap: TuiSnapshot = serde_json::from_value(
            raw_method(port, "GET", "/api/agents/t2/snapshot", admin_hdr, "").body,
        )
        .expect("t2 snapshot");
        let auto_body = json!({
            "mode": "auto",
            "text": "auto with guard",
            "key": "http-auto-1",
            "expected_guard": snap.guard().to_string(),
        })
        .to_string();
        let sent = raw_method(
            port,
            "POST",
            "/api/agents/t2/queue",
            admin_json_hdr,
            &auto_body,
        );
        assert_eq!(sent.status, 200, "{sent:?}");
        assert_eq!(sent.body["dispatched"], true);
        assert_eq!(sent.body["replayed"], false);
        assert_eq!(
            srv_state
                .mutations
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );

        let flip_body = serde_json::to_string(&TuiAction::SendKeys {
            keys: KeyChordSequence::single(KeyChord::parse("down").expect("down")),
            expected_guard: Some(snap.guard()),
        })
        .expect("flip");
        assert_eq!(
            raw_method(
                port,
                "POST",
                "/api/agents/t2/action",
                admin_json_hdr,
                &flip_body
            )
            .status,
            200
        );
        assert_eq!(
            srv_state
                .mutations
                .load(std::sync::atomic::Ordering::SeqCst),
            3
        );

        let stale_retry = raw_method(
            port,
            "POST",
            "/api/agents/t2/queue",
            admin_json_hdr,
            &auto_body,
        );
        assert_eq!(
            stale_retry.status, 200,
            "replay bypasses stale guard: {stale_retry:?}"
        );
        assert_eq!(stale_retry.body["replayed"], true);
        assert_eq!(
            srv_state
                .mutations
                .load(std::sync::atomic::Ordering::SeqCst),
            3
        );

        let q3 = raw_method(
            port,
            "POST",
            "/api/agents/t2/queue",
            admin_json_hdr,
            r#"{"mode":"queue","text":"promote me","key":"http-prom-1"}"#,
        );
        assert_eq!(q3.status, 202, "{q3:?}");
        let id3 = q3.body["item"]["id"].as_i64().expect("id3");
        let promoted = raw_method(
            port,
            "POST",
            &format!("/api/agents/t2/queue/{id3}/promote"),
            admin_json_hdr,
            "{}",
        );
        assert_eq!(promoted.status, 200, "{promoted:?}");
        assert_eq!(promoted.body["dispatched"], true);
        assert_eq!(
            srv_state
                .mutations
                .load(std::sync::atomic::Ordering::SeqCst),
            4
        );
    }

    fn assert_agent_queue_http_immutable_replay(port: u16, admin_json_hdr: &str) {
        let q_orig = r#"{"mode":"queue","text":"orig http","key":"http-n1-1"}"#;
        let created = raw_method(port, "POST", "/api/agents/t2/queue", admin_json_hdr, q_orig);
        assert_eq!(created.status, 202, "{created:?}");
        let id = created.body["item"]["id"].as_i64().expect("id");

        assert_eq!(
            raw_method(
                port,
                "PATCH",
                &format!("/api/agents/t2/queue/{id}"),
                admin_json_hdr,
                r#"{"text":"edited http"}"#,
            )
            .status,
            200
        );
        let rep_edit = raw_method(port, "POST", "/api/agents/t2/queue", admin_json_hdr, q_orig);
        assert_eq!(rep_edit.status, 200, "{rep_edit:?}");
        assert_eq!(rep_edit.body["replayed"], true);
        assert_eq!(rep_edit.body["item"]["text"], "edited http");

        assert_eq!(
            raw_method(
                port,
                "POST",
                &format!("/api/agents/t2/queue/{id}/promote"),
                admin_json_hdr,
                "{}",
            )
            .status,
            200
        );
        let rep_prom = raw_method(port, "POST", "/api/agents/t2/queue", admin_json_hdr, q_orig);
        assert_eq!(rep_prom.status, 200, "{rep_prom:?}");
        assert_eq!(rep_prom.body["replayed"], true);
        assert_eq!(rep_prom.body["item"]["mode"], "steer");
        assert_eq!(rep_prom.body["item"]["status"], "delivered");
        assert_eq!(
            raw_method(
                port,
                "POST",
                "/api/agents/t2/queue",
                admin_json_hdr,
                r#"{"mode":"steer","text":"orig http","key":"http-n1-1"}"#,
            )
            .status,
            409
        );
    }

    fn assert_agent_queue_http_requeue(
        port: u16,
        admin_hdr: &str,
        admin_json_hdr: &str,
        human: &Arc<super::ipc::RoleConnPool>,
    ) {
        use spawn_core::tui::TerminalAddress;

        let q_fail = raw_method(
            port,
            "POST",
            "/api/agents/t2/queue",
            admin_json_hdr,
            r#"{"mode":"queue","text":"recover me","key":"http-requeue-1"}"#,
        );
        assert_eq!(q_fail.status, 202, "{q_fail:?}");
        let fail_id = q_fail.body["item"]["id"].as_i64().expect("fail id");
        let addr = TerminalAddress::parse("t2").expect("t2");
        super::agent_queue::with_pool(human, |s| {
            let claimed = s
                .agent_queue_claim_head(&addr)
                .map_err(super::agent_queue::queue_error_tuple)?
                .expect("claimed head");
            assert_eq!(claimed.id, fail_id);
            s.agent_queue_complete(&addr, fail_id, false, Some("failed"), Some("boom"))
                .map(|_| ())
                .map_err(super::agent_queue::queue_error_tuple)
        })
        .expect("mark item failed");

        let req_res = raw_method(
            port,
            "POST",
            &format!("/api/agents/t2/queue/{fail_id}/requeue"),
            admin_hdr,
            "",
        );
        assert_eq!(req_res.status, 200, "{req_res:?}");
        assert_eq!(req_res.body["item"]["status"], "queued");
        assert_eq!(req_res.body["item"]["error"], serde_json::Value::Null);

        assert_eq!(
            raw_method(
                port,
                "POST",
                &format!("/api/agents/t2/queue/{fail_id}/requeue"),
                admin_hdr,
                "",
            )
            .status,
            409
        );
    }

    #[test]
    fn agent_queue_http_lifecycle_replay_and_viewer_rbac() {
        let sock_dir = short_uds_sock_dir("agent-queue-http");
        let mock_sock = sock_dir.join("hc.sock");
        let (srv_handle, srv_state) = spawn_mock_agent_uds(&mock_sock);

        in_test_schema(|owner, store| {
            execution_starts(store);
            let master = "agent-queue-http-master";
            let now = super::auth_token::current_epoch_secs().expect("clock");
            let (viewer, _) =
                super::auth_token::mint_viewer_token(master, now, 3_600).expect("mint viewer");
            let viewer_hdr = format!("Authorization: Bearer {viewer}\r\n");
            let admin_hdr = format!("Authorization: Bearer {master}\r\n");
            let admin_json_hdr = format!("{admin_hdr}Content-Type: application/json\r\n");

            with_live_viewer_server_with_agent_socket(
                owner,
                master,
                Some(mock_sock.clone()),
                |port, pools| {
                    assert_agent_queue_http_viewer_rbac_and_errors(
                        port,
                        &viewer_hdr,
                        &admin_hdr,
                        &admin_json_hdr,
                        &srv_state,
                    );
                    assert_agent_queue_http_lifecycle_and_sync(
                        port,
                        &admin_hdr,
                        &admin_json_hdr,
                        &srv_state,
                    );
                    assert_agent_queue_http_auto_replay_and_promote(
                        port,
                        &admin_hdr,
                        &admin_json_hdr,
                        &srv_state,
                    );
                    assert_agent_queue_http_immutable_replay(port, &admin_json_hdr);
                    assert_agent_queue_http_requeue(
                        port,
                        &admin_hdr,
                        &admin_json_hdr,
                        pools.human.as_ref().expect("human pool"),
                    );
                },
            );
        });

        stop_mock_agent_uds(&mock_sock);
        srv_handle.join().expect("mock agent srv join");
    }

    /// Exchange a single HTTP request through `handle()` on the calling thread so
    /// thread-local test overrides remain active without races.
    fn exchange_local_with_pools(
        token: Option<&'static str>,
        raw: &str,
        pools: Option<Arc<super::ipc::ServePools>>,
    ) -> Answer {
        use std::io::{Read, Write};
        let server = BoundServer::bind("127.0.0.1:0").expect("listen");
        let port = server.address().port();
        let shared = Shared {
            web: std::env::temp_dir(),
            token: token.map(str::to_string),
            port: Some(port),
            hosts: server_hosts("127.0.0.1:0", port),
            open: Vec::new(),
            pools: Ok(pools),
            agent_socket: None,
            local_open: false,
            herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
            device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
            test_devices: None,
            subscriptions: super::subscriptions::Store::in_memory(),
            gateway_bridge: None,
            peers: server.peers(),
        };
        let raw_req = raw.replace("PORT", &port.to_string());
        let client_handle = std::thread::spawn(move || {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
            client.write_all(raw_req.as_bytes()).expect("send");
            let mut answer = String::new();
            client.read_to_string(&mut answer).expect("read");
            answer
        });
        let request = server.recv().expect("request");
        handle(request, &shared).expect("answered");
        let answer = client_handle.join().expect("client join");
        let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
        Answer {
            status: head
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .expect("status line"),
            head: head.to_string(),
            body: serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        }
    }

    fn exchange_local(token: Option<&'static str>, raw: &str) -> Answer {
        exchange_local_with_pools(token, raw, None)
    }

    fn write_fixture_snapshot(base: &std::path::Path) -> std::path::PathBuf {
        use spawn_core::feature_coverage::{
            BoundaryPolicy, FeatureKind, FeatureNode, FeatureProvenance, FeatureRegistry,
            SCHEMA_VERSION,
        };
        let repo_root = base.join("repo");
        std::fs::create_dir_all(repo_root.join("src")).expect("src");
        std::fs::write(repo_root.join("src/lib.rs"), "pub fn ok() {}\n").expect("lib.rs");
        let reg_path = repo_root.join("docs/feature-map/registry.json");
        let reg = FeatureRegistry {
            schema_version: SCHEMA_VERSION,
            initiative_id: "t559u".to_string(),
            boundary: BoundaryPolicy::default_spawn_boundary(),
            features: vec![FeatureNode {
                id: "cap-ok".to_string(),
                title: "OK".to_string(),
                kind: FeatureKind::Capability,
                parent: None,
                summary: "Test feature".to_string(),
                status_note: None,
                files: vec!["src/lib.rs".to_string()],
                relations: Vec::new(),
                provenance: FeatureProvenance::default(),
            }],
            intent: Vec::new(),
        };
        crate::feature_inventory::save_registry_atomic(&reg_path, &reg).expect("save registry");
        let snapshot_payload =
            crate::feature_inventory::api_coverage_snapshot_payload(&repo_root, &reg_path)
                .expect("snapshot payload");
        let snapshot_path = base.join("feature-coverage.json");
        std::fs::write(
            &snapshot_path,
            serde_json::to_string_pretty(&snapshot_payload).expect("serialize snapshot"),
        )
        .expect("write snapshot");
        // Remove the source tree to prove serve performs zero disk walk.
        std::fs::remove_dir_all(&repo_root).expect("remove source repo");
        snapshot_path
    }

    #[test]
    fn precomputed_snapshot_serves_coverage_and_refuses_associate() {
        use crate::config::FeatureCoverageSource;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!(
            "spawn-serve-precomputed-snapshot-{}-{nanos}",
            std::process::id()
        ));
        let snapshot_path = write_fixture_snapshot(&base);

        super::with_test_feature_coverage_source(
            FeatureCoverageSource::PrecomputedSnapshot { snapshot_path },
            || {
                let get_res = exchange_local(
                    Some("secret-token"),
                    "GET /api/features/coverage HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     Authorization: Bearer secret-token\r\nConnection: close\r\n\r\n",
                );
                assert_eq!(get_res.status, 200, "{get_res:?}");
                assert_eq!(get_res.body["registry_writable"], json!(false));
                assert!(
                    get_res.body["read_only_reason"]
                        .as_str()
                        .is_some_and(|r| !r.trim().is_empty())
                );
                assert_eq!(get_res.body["report"]["counts"]["covered"], json!(1));
                assert_eq!(get_res.body["features"].as_array().map(Vec::len), Some(1));

                let scan_res = exchange_local(
                    Some("secret-token"),
                    "POST /api/features/scan HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     Authorization: Bearer secret-token\r\nContent-Length: 2\r\n\
                     Connection: close\r\n\r\n{}",
                );
                assert_eq!(scan_res.status, 409, "{scan_res:?}");
                assert_eq!(scan_res.body["code"], "registry_read_only");
                assert_eq!(scan_res.body["registry_writable"], json!(false));
                assert!(
                    scan_res.body["read_only_reason"]
                        .as_str()
                        .is_some_and(|r| !r.trim().is_empty())
                );

                let assoc_body = r#"{"path":"src/lib.rs","features":["cap-ok"]}"#;
                let assoc_res = exchange_local(
                    Some("secret-token"),
                    &format!(
                        "POST /api/features/associate HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                         Authorization: Bearer secret-token\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{assoc_body}",
                        assoc_body.len()
                    ),
                );
                assert_eq!(assoc_res.status, 409, "{assoc_res:?}");
                assert_eq!(assoc_res.body["code"], "registry_read_only");
                assert_eq!(assoc_res.body["registry_writable"], json!(false));
                assert!(
                    assoc_res.body["read_only_reason"]
                        .as_str()
                        .is_some_and(|r| !r.is_empty())
                );
            },
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn precomputed_snapshot_mission_fallback_and_corrupt_snapshot_fail_closed() {
        use crate::config::FeatureCoverageSource;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!(
            "spawn-serve-precomputed-neg-{}-{nanos}",
            std::process::id()
        ));
        let snapshot_path = write_fixture_snapshot(&base);

        let canonical_repo =
            std::path::Path::new("/home/spawn/.local/share/spawn-rsi/missions/spawn.git");
        let missions = json!([
            {
                "id": 4,
                "sources": ["/home/spawn/.local/share/spawn-rsi/missions/spawn.git"],
                "objectives": {"backlog": "/none/backlog", "features": "../docs/feature-map/registry.json"}
            },
            {
                "id": 5,
                "sources": ["https://github.com:443/thinkseek/spawn.git"],
                "objectives": {"backlog": "/none/backlog", "features": "../docs/feature-map/registry.json"}
            },
            {
                "id": 8,
                "sources": ["/worker/owner-fork/missions/spawn.git"],
                "objectives": {"backlog": "/none/fork", "features": "../docs/feature-map/registry.json"}
            },
            {
                "id": 9,
                "sources": ["/m/missions/acme.git"],
                "objectives": {"backlog": "/none/acme", "features": "../docs/feature-map/registry.json"}
            }
        ]);
        let src = FeatureCoverageSource::PrecomputedSnapshot {
            snapshot_path: snapshot_path.clone(),
        };
        assert!(matches!(
            super::resolve_mission_coverage_source(&missions, 4, &src, Some(canonical_repo))
                .expect("canonical spawn resolves"),
            FeatureCoverageSource::PrecomputedSnapshot { .. }
        ));
        assert!(matches!(
            super::resolve_mission_coverage_source(&missions, 5, &src, Some(canonical_repo))
                .expect("port-normalized github url resolves"),
            FeatureCoverageSource::PrecomputedSnapshot { .. }
        ));
        for refused_id in [8, 9] {
            let (status, body) = super::resolve_mission_coverage_source(
                &missions,
                refused_id,
                &src,
                Some(canonical_repo),
            )
            .expect_err("non-canonical/external refused");
            assert_eq!(status, 400, "mission {refused_id}: {body}");
            assert_eq!(body["code"], "not_a_coverage_registry");
        }

        std::fs::write(&snapshot_path, "{corrupt json").expect("corrupt snapshot");
        super::with_test_feature_coverage_source(src.clone(), || {
            let err_get = exchange_local(
                Some("secret-token"),
                "GET /api/features/coverage HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                 Authorization: Bearer secret-token\r\nConnection: close\r\n\r\n",
            );
            assert_eq!(err_get.status, 500, "{err_get:?}");
            assert!(err_get.body["error"].is_string());

            let err_scan = exchange_local(
                Some("secret-token"),
                "POST /api/features/scan HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                 Authorization: Bearer secret-token\r\nContent-Length: 2\r\n\
                 Connection: close\r\n\r\n{}",
            );
            assert_eq!(err_scan.status, 409, "{err_scan:?}");
            assert_eq!(err_scan.body["code"], "registry_read_only");
        });

        std::fs::remove_file(&snapshot_path).expect("delete snapshot");
        super::with_test_feature_coverage_source(src, || {
            let (status, body) = super::feature_coverage_for_query("");
            assert_eq!(status, 500, "{body:?}");
            assert!(body["error"].is_string());
        });

        let _ = std::fs::remove_dir_all(&base);
    }

    fn setup_writable_mission_repo_and_snapshot(
        base: &std::path::Path,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        Vec<u8>,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        use spawn_core::feature_coverage::{
            BoundaryPolicy, FeatureKind, FeatureNode, FeatureProvenance, FeatureRegistry,
            SCHEMA_VERSION,
        };

        let mission_root = base.join("mission-repo");
        let backlog_dir = mission_root.join("rsi");
        std::fs::create_dir_all(mission_root.join("src")).expect("src");
        std::fs::create_dir_all(&backlog_dir).expect("backlog");
        std::fs::write(mission_root.join("src/lib.rs"), "pub fn lib() {}\n").expect("lib.rs");
        std::fs::write(mission_root.join("src/wild.rs"), "pub fn wild() {}\n").expect("wild.rs");
        let mission_reg = mission_root.join("docs/feature-map/registry.json");
        let reg = FeatureRegistry {
            schema_version: SCHEMA_VERSION,
            initiative_id: "m1".to_string(),
            boundary: BoundaryPolicy::default_spawn_boundary(),
            features: vec![FeatureNode {
                id: "cap-ok".to_string(),
                title: "OK".to_string(),
                kind: FeatureKind::Capability,
                parent: None,
                summary: "Writable mission feature".to_string(),
                status_note: None,
                files: vec!["src/lib.rs".to_string()],
                relations: Vec::new(),
                provenance: FeatureProvenance::default(),
            }],
            intent: Vec::new(),
        };
        crate::feature_inventory::save_registry_atomic(&mission_reg, &reg)
            .expect("save mission reg");
        let before_bytes = std::fs::read(&mission_reg).expect("read before bytes");

        let snapshot_payload =
            crate::feature_inventory::api_coverage_snapshot_payload(&mission_root, &mission_reg)
                .expect("snapshot");
        let snapshot_path = base.join("feature-coverage.json");
        std::fs::write(
            &snapshot_path,
            serde_json::to_string_pretty(&snapshot_payload).expect("serialize snapshot"),
        )
        .expect("write snapshot");
        (
            mission_root,
            backlog_dir,
            before_bytes,
            mission_reg,
            snapshot_path,
        )
    }

    fn assert_snapshot_refuses_mission_mutations_on_http_and_ipc(
        pools: &Arc<super::ipc::ServePools>,
        assoc_query: &str,
        assoc_body: &str,
        snapshot_path: std::path::PathBuf,
        mission_reg: &std::path::Path,
        before_bytes: &[u8],
    ) {
        use crate::config::FeatureCoverageSource;

        super::with_test_feature_coverage_source(
            FeatureCoverageSource::PrecomputedSnapshot { snapshot_path },
            || {
                let http_cov = exchange_local_with_pools(
                    Some("secret-token"),
                    "GET /api/features/coverage HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                     Authorization: Bearer secret-token\r\nConnection: close\r\n\r\n",
                    Some(Arc::clone(pools)),
                );
                assert_eq!(http_cov.status, 200, "{http_cov:?}");
                assert_eq!(http_cov.body["registry_writable"], json!(false));

                let (ipc_cov_st, ipc_cov_body) = super::ipc::dispatch_ipc_with_pools_for_test(
                    Arc::clone(pools),
                    "GET",
                    "/api/features/coverage",
                    "",
                    Vec::new(),
                );
                assert_eq!(ipc_cov_st, 200, "{ipc_cov_body:?}");
                assert_eq!(ipc_cov_body["registry_writable"], json!(false));

                let http_assoc = exchange_local_with_pools(
                    Some("secret-token"),
                    &format!(
                        "POST /api/features/associate?{assoc_query} HTTP/1.1\r\n\
                         Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret-token\r\n\
                         Content-Type: application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{assoc_body}",
                        assoc_body.len()
                    ),
                    Some(Arc::clone(pools)),
                );
                assert_eq!(http_assoc.status, 409, "{http_assoc:?}");
                assert_eq!(http_assoc.body["code"], "registry_read_only");
                assert_eq!(http_assoc.body["registry_writable"], json!(false));

                let (ipc_assoc_st, ipc_assoc_body) = super::ipc::dispatch_ipc_with_pools_for_test(
                    Arc::clone(pools),
                    "POST",
                    "/api/features/associate",
                    assoc_query,
                    assoc_body.as_bytes().to_vec(),
                );
                assert_eq!(ipc_assoc_st, 409, "{ipc_assoc_body:?}");
                assert_eq!(ipc_assoc_body["code"], "registry_read_only");
                assert_eq!(ipc_assoc_body["registry_writable"], json!(false));

                for scan_query in ["", assoc_query] {
                    let req_path = if scan_query.is_empty() {
                        "/api/features/scan".to_string()
                    } else {
                        format!("/api/features/scan?{scan_query}")
                    };
                    let http_scan = exchange_local_with_pools(
                        Some("secret-token"),
                        &format!(
                            "POST {req_path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                             Authorization: Bearer secret-token\r\nContent-Length: 2\r\n\
                             Connection: close\r\n\r\n{{}}"
                        ),
                        Some(Arc::clone(pools)),
                    );
                    assert_eq!(
                        http_scan.status, 409,
                        "http scan {scan_query}: {http_scan:?}"
                    );
                    assert_eq!(http_scan.body["code"], "registry_read_only");

                    let (ipc_scan_st, ipc_scan_body) = super::ipc::dispatch_ipc_with_pools_for_test(
                        Arc::clone(pools),
                        "POST",
                        "/api/features/scan",
                        scan_query,
                        Vec::new(),
                    );
                    assert_eq!(ipc_scan_st, 409, "ipc scan {scan_query}: {ipc_scan_body:?}");
                    assert_eq!(ipc_scan_body["code"], "registry_read_only");
                }

                assert_eq!(
                    std::fs::read(mission_reg).expect("read after"),
                    before_bytes,
                    "mission registry bytes must stay untouched in snapshot mode"
                );
            },
        );
    }

    fn assert_live_mission_remains_writable(
        pools: &Arc<super::ipc::ServePools>,
        mission_root: std::path::PathBuf,
        mission_reg: &std::path::Path,
        assoc_query: &str,
        assoc_body: &str,
        before_bytes: &[u8],
    ) {
        use crate::config::FeatureCoverageSource;

        super::with_test_feature_coverage_source(
            FeatureCoverageSource::LiveRepo {
                root: mission_root,
                registry: mission_reg.to_path_buf(),
            },
            || {
                let live_cov = exchange_local_with_pools(
                    Some("secret-token"),
                    &format!(
                        "GET /api/features/coverage?{assoc_query} HTTP/1.1\r\n\
                         Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret-token\r\n\
                         Connection: close\r\n\r\n"
                    ),
                    Some(Arc::clone(pools)),
                );
                assert_eq!(live_cov.status, 200, "{live_cov:?}");
                assert_eq!(live_cov.body["registry_writable"], json!(true));

                let live_assoc = exchange_local_with_pools(
                    Some("secret-token"),
                    &format!(
                        "POST /api/features/associate?{assoc_query} HTTP/1.1\r\n\
                         Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret-token\r\n\
                         Content-Type: application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{assoc_body}",
                        assoc_body.len()
                    ),
                    Some(Arc::clone(pools)),
                );
                assert_eq!(live_assoc.status, 200, "{live_assoc:?}");
                assert_ne!(
                    std::fs::read(mission_reg).expect("read after live"),
                    before_bytes
                );
            },
        );
    }

    #[test]
    fn precomputed_snapshot_refuses_mission_associate_and_scan_on_http_and_ipc() {
        in_test_schema(|owner, store| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let base = std::env::temp_dir().join(format!(
                "spawn-serve-mission-ro-{}-{nanos}",
                std::process::id()
            ));
            let (mission_root, backlog_dir, before_bytes, mission_reg, snapshot_path) =
                setup_writable_mission_repo_and_snapshot(&base);

            let mission_id = store
                .mission_add("Mission Writable", &json!([]), "human")
                .expect("mission_add");
            let obj = json!({
                "backlog": backlog_dir.display().to_string(),
                "resident": "rsi",
                "features": mission_reg.display().to_string(),
            });
            store
                .mission_configure(
                    mission_id,
                    Some("/scenarios"),
                    "review",
                    None,
                    Some(&obj),
                    &[],
                )
                .expect("mission_configure");

            let config = super::ipc::PoolConfig {
                reads: 1,
                writes: 1,
                node: 1,
                events: 1,
                wait_timeout: std::time::Duration::from_millis(500),
            };
            let pools = super::ipc::ServePools::from_serve_env(Some(owner), None, config)
                .expect("pools")
                .expect("configured");

            let assoc_body = r#"{"path":"src/wild.rs","features":["cap-ok"]}"#;
            let assoc_query = format!("mission={mission_id}");

            assert_snapshot_refuses_mission_mutations_on_http_and_ipc(
                &pools,
                &assoc_query,
                assoc_body,
                snapshot_path,
                &mission_reg,
                &before_bytes,
            );
            assert_live_mission_remains_writable(
                &pools,
                mission_root,
                &mission_reg,
                &assoc_query,
                assoc_body,
                &before_bytes,
            );

            let _ = std::fs::remove_dir_all(&base);
        });
    }

    #[test]
    fn active_alerts_filter_keeps_open_and_current_notices_only() {
        let mut rows = json!([
            {"key": "open-1", "state": "open", "superseded_by": null},
            {"key": "cleared-1", "state": "cleared", "superseded_by": null},
            {"key": "notice-old", "state": "notice", "superseded_by": "notice-new"},
            {"key": "notice-new", "state": "notice", "superseded_by": null}
        ]);
        super::retain_active_alerts(&mut rows);
        let keys: Vec<&str> = rows
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|row| row["key"].as_str())
            .collect();
        assert_eq!(keys, vec!["open-1", "notice-new"]);
    }

    #[test]
    fn static_asset_cache_hits_and_invalidates_when_file_changes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("spawn-static-cache-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("app.js");
        let payload_a = "console.log('a');".repeat(40);
        std::fs::write(&file, &payload_a).expect("write a");

        let cache = std::sync::Mutex::new(super::StaticAssetCache::new(
            4,
            super::STATIC_CACHE_MAX_ENTRY_BYTES,
            super::STATIC_CACHE_MAX_TOTAL_BYTES,
        ));
        let first = super::load_static_asset(file.clone(), true, &cache).expect("first load");
        assert_eq!(first.raw.as_ref(), payload_a.as_bytes());
        assert!(first.gzip.is_some());

        // Second load hits the same cached entry.
        let second = super::load_static_asset(file.clone(), true, &cache).expect("cached load");
        assert_eq!(first.etag, second.etag);
        assert!(Arc::ptr_eq(&first.raw, &second.raw));

        // Rewrite with different length invalidates the cached entry.
        let payload_b = format!("{payload_a}\nconsole.log('b');");
        std::fs::write(&file, &payload_b).expect("write b");
        let third = super::load_static_asset(file, true, &cache).expect("reloaded");
        assert_eq!(third.raw.as_ref(), payload_b.as_bytes());
        assert_ne!(first.etag, third.etag);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn static_asset_cache_enforces_entry_and_total_byte_budgets() {
        let mut cache = super::StaticAssetCache::new(4, 100, 150);
        let asset = |raw_len: usize, tag: &str| super::CachedStaticAsset {
            len: raw_len as u64,
            modified: None,
            ino: 0,
            etag: tag.to_string(),
            raw: Arc::from(vec![b'x'; raw_len]),
            gzip: None,
        };

        // Entry over max_entry_bytes is skipped.
        cache.insert(PathBuf::from("/oversize.js"), asset(101, "over"));
        assert_eq!(cache.total_bytes, 0);
        assert!(
            cache
                .get_matching(std::path::Path::new("/oversize.js"), 101, None, 0)
                .is_none()
        );

        cache.insert(PathBuf::from("/a.js"), asset(80, "a"));
        cache.insert(PathBuf::from("/b.js"), asset(80, "b"));
        // 80 + 80 > 150, so /a.js is FIFO-evicted.
        assert!(
            cache
                .get_matching(std::path::Path::new("/a.js"), 80, None, 0)
                .is_none()
        );
        assert!(
            cache
                .get_matching(std::path::Path::new("/b.js"), 80, None, 0)
                .is_some()
        );
        assert_eq!(cache.total_bytes, 80);
    }

    #[test]
    fn agent_routes_parse_local_and_federated_addresses_consistently() {
        use super::{AgentQueueItemPostAction, AgentQueueRoute, AgentRoute, parse_agent_route};
        use spawn_core::tui::{MAX_TERMINAL_ADDRESS_BYTES, TerminalAddress};

        let local = TerminalAddress::parse("t7").expect("t7");
        let remote = TerminalAddress::parse("n252/t7").expect("n252/t7");
        for (raw, expected) in [("t7", &local), ("n252%2Ft7", &remote), ("n252/t7", &remote)] {
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{raw}/snapshot")),
                Some(AgentRoute::Snapshot {
                    address: expected.clone()
                })
            );
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{raw}/events")),
                Some(AgentRoute::Events {
                    address: expected.clone()
                })
            );
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{raw}/events/sync")),
                Some(AgentRoute::EventsSync {
                    address: expected.clone()
                })
            );
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{raw}/action")),
                Some(AgentRoute::Action {
                    address: expected.clone()
                })
            );
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{raw}/queue")),
                Some(AgentRoute::Queue(AgentQueueRoute::Collection {
                    address: expected.clone()
                }))
            );
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{raw}/queue/drain")),
                Some(AgentRoute::Queue(AgentQueueRoute::Drain {
                    address: expected.clone()
                }))
            );
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{raw}/queue/5")),
                Some(AgentRoute::Queue(AgentQueueRoute::Item {
                    address: expected.clone(),
                    id: 5
                }))
            );
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{raw}/queue/5/requeue")),
                Some(AgentRoute::Queue(AgentQueueRoute::ItemPost {
                    address: expected.clone(),
                    id: 5,
                    action: AgentQueueItemPostAction::Requeue
                }))
            );
        }

        let too_long = "a".repeat(MAX_TERMINAL_ADDRESS_BYTES + 1);
        for bad in [
            "bad%ZZ",
            "n252%00t7",
            "bad%",
            "a/b/c",
            "../t1",
            "n252/..",
            too_long.as_str(),
        ] {
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{bad}/snapshot")),
                Some(AgentRoute::InvalidAddress),
                "snapshot {bad}"
            );
            assert_eq!(
                parse_agent_route(&format!("/api/agents/{bad}/queue/5/requeue")),
                Some(AgentRoute::InvalidAddress),
                "requeue {bad}"
            );
        }
        assert_eq!(parse_agent_route("/api/agents/n252/t7/queue/"), None);
        assert_eq!(parse_agent_route("/api/agents/n252/t7/queue/5/bogus"), None);
    }

    fn send_raw_http(port: u16, raw: &str) -> (u16, String, serde_json::Value) {
        use std::io::{Read, Write};
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        client
            .write_all(raw.replace("PORT", &port.to_string()).as_bytes())
            .expect("send");
        let mut answer = String::new();
        client.read_to_string(&mut answer).expect("read");
        let (head, body) = answer.split_once("\r\n\r\n").unwrap_or((&answer, ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .expect("status line");
        (
            status,
            head.to_string(),
            serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        )
    }

    fn extract_set_cookie(head: &str, name: &str) -> Option<String> {
        for line in head.lines() {
            let trimmed = line.trim_end_matches('\r');
            if let Some((k, v)) = trimmed.split_once(':')
                && k.eq_ignore_ascii_case("Set-Cookie")
            {
                let prefix = format!("{name}=");
                if let Some(after) = v.trim_start().strip_prefix(&prefix) {
                    let val = after.split(';').next().unwrap_or("");
                    return Some(val.to_string());
                }
            }
        }
        None
    }

    fn bind_operator_device_and_check_cookie(port: u16) -> (String, String) {
        let bind_body = r#"{"label":"My iPad"}"#;
        let (st, head, body) = send_raw_http(
            port,
            &format!(
                "POST /api/auth/device/bind HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nOrigin: https://127.0.0.1:PORT\r\nAuthorization: Bearer master-secret\r\nX-Forwarded-Proto: https\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bind_body}",
                bind_body.len()
            ),
        );
        assert_eq!(st, 201, "{body}");
        assert_eq!(body["device"]["role"], "operator");
        assert_eq!(body["device"]["label"], "My iPad");
        assert_eq!(body["cookie_bound"], true);
        let op_id = body["device"]["id"]
            .as_str()
            .expect("device id")
            .to_string();
        // S2: bound into the cookie, the new secret is in the cookie alone.
        assert!(body.get("token").is_none(), "token echoed: {body}");
        assert!(!body.to_string().contains("sd1."), "token echoed: {body}");
        assert!(
            head.contains("HttpOnly")
                && head.contains("Max-Age=315360000")
                && head.contains("; Secure")
        );
        let op_tok = extract_set_cookie(&head, "spawn_device_token").expect("device cookie");
        assert!(op_tok.starts_with(&format!("sd1.{op_id}.")), "{op_tok}");

        let (st, _, sess) = send_raw_http(
            port,
            &format!(
                "GET /api/auth/session HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nCookie: spawn_device_token={op_tok}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 200, "{sess}");
        assert_eq!(sess["authenticated"], true);
        assert_eq!(sess["role"], "operator");
        assert_eq!(sess["can_mutate"], true);
        assert_eq!(sess["cookie_bound"], true);
        assert_eq!(sess["principal"], "device_operator");
        assert_eq!(sess["device"]["id"], op_id);
        (op_id, op_tok)
    }

    fn assert_viewer_rbac_and_revoke(port: u16, op_id: &str, op_tok: &str) {
        let probe_body = r#"{"probe":true}"#;
        let viewer_bind =
            r#"{"label":"Guest Wall","role":"viewer","set_cookie":false,"mint_new":true}"#;
        let (st, vhead, vbody) = send_raw_http(
            port,
            &format!(
                "POST /api/auth/device/bind HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nOrigin: http://127.0.0.1:PORT\r\nCookie: spawn_device_token={op_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{viewer_bind}",
                viewer_bind.len()
            ),
        );
        assert_eq!(st, 201, "{vbody}");
        // Not bound into a cookie: the pairing credential is in the body, once.
        assert_eq!(vbody["cookie_bound"], false);
        assert!(
            extract_set_cookie(&vhead, "spawn_device_token").is_none(),
            "{vhead}"
        );
        let v_tok = vbody["token"].as_str().expect("viewer token").to_string();

        let (st, _, vsess) = send_raw_http(
            port,
            &format!(
                "GET /api/auth/session HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer {v_tok}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 200, "{vsess}");
        assert_eq!(vsess["role"], "viewer");
        assert_eq!(vsess["can_mutate"], false);

        let (st, _, vpost) = send_raw_http(
            port,
            &format!(
                "POST /api/master/message HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer {v_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{probe_body}",
                probe_body.len()
            ),
        );
        assert_eq!(
            st, 403,
            "DeviceViewer must get 403 on Master Control: {vpost}"
        );

        let (st, head, rbody) = send_raw_http(
            port,
            &format!(
                "POST /api/auth/devices/{op_id}/revoke HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nOrigin: http://127.0.0.1:PORT\r\nCookie: spawn_device_token={op_tok}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 200, "{rbody}");
        assert!(
            head.contains("Max-Age=0"),
            "self-revoke must clear cookie: {head}"
        );

        let (st, head, _) = send_raw_http(
            port,
            &format!(
                "GET /api/auth/session HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nCookie: spawn_device_token={op_tok}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 401);
        assert!(
            head.contains("Max-Age=0"),
            "rejected cookie must be cleared: {head}"
        );

        let (st, _, _) = send_raw_http(
            port,
            &format!(
                "GET /api/auth/session HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer {v_tok}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 200);
    }

    /// S5 over HTTP, then S2 on binding a device's own token again.
    fn assert_https_origin_rule_and_rebind(port: u16, op_tok: &str) {
        let probe_body = r#"{"probe":true}"#;
        // S5: over HTTPS the same host's `http://` origin is not this page.
        let (st, _, downgraded) = send_raw_http(
            port,
            &format!(
                "POST /api/master/message HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nOrigin: http://127.0.0.1:PORT\r\nX-Forwarded-Proto: https\r\nCookie: spawn_device_token={op_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{probe_body}",
                probe_body.len()
            ),
        );
        assert_eq!(
            st, 403,
            "an http Origin on an HTTPS cookie POST must fail CSRF: {downgraded}"
        );
        let (st, _, upgraded) = send_raw_http(
            port,
            &format!(
                "POST /api/master/message HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nOrigin: https://127.0.0.1:PORT\r\nX-Forwarded-Proto: https\r\nCookie: spawn_device_token={op_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{probe_body}",
                probe_body.len()
            ),
        );
        assert!(
            st != 401 && st != 403,
            "an https Origin on an HTTPS cookie POST passes: {st} {upgraded}"
        );

        // Binding the device's own token again sets the cookie and echoes no token.
        let (st, head, rebound) = send_raw_http(
            port,
            &format!(
                "POST /api/auth/device/bind HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer {op_tok}\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(st, 200, "{rebound}");
        assert_eq!(rebound["reused"], true);
        assert_eq!(rebound["cookie_bound"], true);
        assert!(rebound.get("token").is_none(), "token echoed: {rebound}");
        assert_eq!(
            extract_set_cookie(&head, "spawn_device_token").as_deref(),
            Some(op_tok)
        );
    }

    /// A server over `devices` as its device store (`None`: it has no store
    /// to ask), no database behind it, and the admin token `master-secret`.
    struct DeviceAuthServer {
        server: Arc<BoundServer>,
        port: u16,
        serving: Option<std::thread::JoinHandle<()>>,
    }

    impl DeviceAuthServer {
        fn start(devices: Option<Arc<super::device_auth::TestDeviceStore>>) -> Self {
            let server = Arc::new(BoundServer::bind("127.0.0.1:0").expect("listen"));
            let port = server.address().port();
            let shared = Arc::new(Shared {
                web: std::env::temp_dir(),
                token: Some("master-secret".to_string()),
                port: Some(port),
                hosts: server_hosts("127.0.0.1:0", port),
                open: Vec::new(),
                pools: Ok(None),
                agent_socket: None,
                local_open: false,
                herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
                device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
                test_devices: devices,
                subscriptions: super::subscriptions::Store::in_memory(),
                gateway_bridge: None,
                peers: server.peers(),
            });
            let streams = Slots::with_per_peer(stream::SSE_SLOTS, Some(stream::STREAMS_PER_PEER));
            let srv_loop = Arc::clone(&server);
            let serving = std::thread::spawn(move || {
                let _ = super::serve_requests_with_queue(
                    &srv_loop,
                    &shared,
                    MAX_IN_FLIGHT,
                    super::MAX_REQUEST_QUEUE,
                    &streams,
                );
            });
            Self {
                server,
                port,
                serving: Some(serving),
            }
        }
    }

    impl Drop for DeviceAuthServer {
        fn drop(&mut self) {
            self.server.unblock();
            if let Some(serving) = self.serving.take() {
                let _ = serving.join();
            }
        }
    }

    #[test]
    fn persistent_device_cookie_authorizes_master_message_enforces_csrf_and_revokes_cleanly() {
        let serving =
            DeviceAuthServer::start(Some(Arc::new(super::device_auth::TestDeviceStore::new())));
        let port = serving.port;

        let (op_id, op_tok) = bind_operator_device_and_check_cookie(port);

        let probe_body = r#"{"probe":true}"#;
        let (st, _, master_probe) = send_raw_http(
            port,
            &format!(
                "POST /api/master/message HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nOrigin: https://127.0.0.1:PORT\r\nCookie: spawn_device_token={op_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{probe_body}",
                probe_body.len()
            ),
        );
        assert_ne!(
            st, 401,
            "device operator cookie must authenticate: {master_probe}"
        );
        assert_ne!(
            st, 403,
            "device operator cookie with same-origin must pass RBAC/CSRF: {master_probe}"
        );

        let (st, _, csrf) = send_raw_http(
            port,
            &format!(
                "POST /api/master/message HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nOrigin: https://evil.example.com\r\nCookie: spawn_device_token={op_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{probe_body}",
                probe_body.len()
            ),
        );
        assert_eq!(st, 403, "cross-origin cookie POST must fail CSRF: {csrf}");

        assert_https_origin_rule_and_rebind(port, &op_tok);

        assert_viewer_rbac_and_revoke(port, &op_id, &op_tok);

        let (st, head, lbody) = send_raw_http(
            port,
            "POST /api/auth/logout HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nCookie: spawn_device_token=sd1.stale.bad\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(st, 200, "{lbody}");
        assert_eq!(lbody["signed_out"], true);
        assert!(
            head.contains("Max-Age=0"),
            "logout must clear cookie: {head}"
        );
    }

    /// Round 3, over HTTP: what a client sends in `Forwarded` or
    /// `X-Forwarded-Proto` in front of the proxy's own HTTPS marker does
    /// not hide it. The request is HTTPS: a cookie-backed write from the
    /// same host's `http://` page is refused, the `https://` page's passes,
    /// and the device cookie is set and cleared `Secure`. With nothing
    /// forwarded it is plain HTTP, as before.
    #[test]
    fn what_a_client_forwards_cannot_hide_the_proxys_https() {
        let serving =
            DeviceAuthServer::start(Some(Arc::new(super::device_auth::TestDeviceStore::new())));
        let port = serving.port;
        let (_, op_tok) = bind_operator_device_and_check_cookie(port);
        let probe_body = r#"{"probe":true}"#;
        let write_from = |origin: &str, forwarded: &str| -> u16 {
            send_raw_http(
                port,
                &format!(
                    "POST /api/master/message HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nOrigin: {origin}\r\n{forwarded}Cookie: spawn_device_token={op_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{probe_body}",
                    probe_body.len()
                ),
            )
            .0
        };
        let cookies = |forwarded: &str| -> (String, String) {
            let (st, bound, _) = send_raw_http(
                port,
                &format!(
                    "POST /api/auth/device/bind HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n{forwarded}Authorization: Bearer {op_tok}\r\nConnection: close\r\n\r\n"
                ),
            );
            assert_eq!(st, 200, "{bound}");
            let (st, cleared, _) = send_raw_http(
                port,
                &format!(
                    "POST /api/auth/logout HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n{forwarded}Connection: close\r\n\r\n"
                ),
            );
            assert_eq!(st, 200, "{cleared}");
            let set_cookie = |head: &str| {
                head.lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
                    .unwrap_or_else(|| panic!("no Set-Cookie: {head}"))
                    .to_string()
            };
            (set_cookie(&bound), set_cookie(&cleared))
        };
        for forwarded in [
            // The client's text and the proxy's on one line, and on two.
            "Forwarded: for=\"unclosed, proto=https\r\n",
            "Forwarded: for=\"unclosed\r\nForwarded: proto=https\r\n",
            "Forwarded: for=\"dangling\\\r\nForwarded: proto=https\r\n",
            "X-Forwarded-Proto: http, https\r\n",
            "X-Forwarded-Proto: http\r\nX-Forwarded-Proto: https\r\n",
            "X-Forwarded-Proto: http\r\nForwarded: for=1.2.3.4;proto=https\r\n",
            "X-Forwarded-Proto: wss\r\n",
        ] {
            assert_eq!(
                write_from("http://127.0.0.1:PORT", forwarded),
                403,
                "an http Origin over {forwarded:?}"
            );
            let passed = write_from("https://127.0.0.1:PORT", forwarded);
            assert!(
                passed != 401 && passed != 403,
                "the https Origin over {forwarded:?}: {passed}"
            );
            let (bound, cleared) = cookies(forwarded);
            assert!(bound.ends_with("; Secure"), "{forwarded:?}: {bound}");
            assert!(cleared.ends_with("; Secure"), "{forwarded:?}: {cleared}");
        }
        for plain in [
            "",
            "X-Forwarded-Proto: http\r\n",
            "Forwarded: for=1.2.3.4\r\n",
        ] {
            let passed = write_from("http://127.0.0.1:PORT", plain);
            assert!(
                passed != 401 && passed != 403,
                "the page's own http Origin over plain HTTP ({plain:?}): {passed}"
            );
            let (bound, cleared) = cookies(plain);
            assert!(!bound.contains("Secure"), "{plain:?}: {bound}");
            assert!(!cleared.contains("Secure"), "{plain:?}: {cleared}");
        }
    }

    /// `GET /api/stream` as the device of `credential` (a request header
    /// line), with a cursor no stream takes: an admitted stream answers 400
    /// for the cursor and ends, a refused one answers 401 before reading it.
    /// So admission is seen without a database to stream from.
    fn open_stream_as(port: u16, credential: &str, cursor: &str) -> (u16, String) {
        let (status, head, _) = send_raw_http(
            port,
            &format!(
                "GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n{credential}\r\n{cursor}\r\nConnection: close\r\n\r\n"
            ),
        );
        (status, head)
    }

    /// B3: a stream is admitted on the store's own answer. A device revoked
    /// where this process does not see it (the CLI, a second server) is still
    /// in this process's cache, and an ordinary request is answered from
    /// there for the few seconds the entry lives. A stream is not: opening
    /// or reconnecting one is refused at once, and that refusal drops the
    /// cache entry, so the next ordinary request is refused too.
    #[test]
    fn a_stream_is_admitted_on_the_stores_answer_not_the_cache() {
        const BAD_CURSOR: &str = "Last-Event-ID: not-a-cursor";
        let session = |port: u16, credential: &str| -> u16 {
            send_raw_http(
                port,
                &format!(
                    "GET /api/auth/session HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n{credential}\r\nConnection: close\r\n\r\n"
                ),
            )
            .0
        };
        for by_cookie in [true, false] {
            let devices = Arc::new(super::device_auth::TestDeviceStore::new());
            let serving = DeviceAuthServer::start(Some(Arc::clone(&devices)));
            let port = serving.port;
            let (device_id, token) = bind_operator_device_and_check_cookie(port);
            let credential = if by_cookie {
                format!("Cookie: spawn_device_token={token}")
            } else {
                format!("Authorization: Bearer {token}")
            };

            // An active device is admitted, and is in the cache from here on.
            let cached_from = std::time::Instant::now();
            assert_eq!(session(port, &credential), 200);
            let (admitted, _) = open_stream_as(port, &credential, BAD_CURSOR);
            assert_eq!(admitted, 400, "an active device's stream is admitted");

            // Revoked behind this process's back: nothing clears its cache.
            devices.revoke(&device_id).expect("revoke in the store");
            let from_cache = session(port, &credential);
            if cached_from.elapsed() < super::device_auth::VERIFY_CACHE_TTL {
                assert_eq!(
                    from_cache, 200,
                    "an ordinary request is still answered from the cache"
                );
            }

            // The stream is refused at once, opening or reconnecting.
            for cursor in [BAD_CURSOR, "Last-Event-ID: 5"] {
                let (refused, head) = open_stream_as(port, &credential, cursor);
                assert_eq!(refused, 401, "a revoked device's stream ({cursor}): {head}");
                assert_eq!(
                    head.contains("Max-Age=0"),
                    by_cookie,
                    "the refused cookie is cleared: {head}"
                );
            }
            // And the refusal dropped the stale entry.
            assert_eq!(
                session(port, &credential),
                401,
                "nothing is answered from the cache after the stream's refusal"
            );
        }
    }

    /// A device cookie the store could not be asked about is refused and
    /// kept: only a cookie the store has refused is cleared. A store that is
    /// down for a moment must not sign every browser out for good.
    #[test]
    fn a_device_cookie_is_kept_when_the_store_gives_no_answer() {
        let serving = DeviceAuthServer::start(None);
        let (_, token, _) = super::auth_token::mint_device_token().expect("a device token");
        for path in ["/api/auth/session", "/api/stream"] {
            let (status, head, _) = send_raw_http(
                serving.port,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nCookie: spawn_device_token={}\r\nConnection: close\r\n\r\n",
                    &*token
                ),
            );
            assert_eq!(status, 401, "{path}: {head}");
            assert!(
                !head.to_ascii_lowercase().contains("set-cookie"),
                "{path}: the cookie is kept: {head}"
            );
            // A cookie that is no device token is refused by its shape alone.
            let (status, head, _) = send_raw_http(
                serving.port,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nCookie: spawn_device_token=sd1.stale.bad\r\nConnection: close\r\n\r\n"
                ),
            );
            assert_eq!(status, 401, "{path}: {head}");
            assert!(head.contains("Max-Age=0"), "{path}: cleared: {head}");
        }
    }

    /// Serializes the #444 serve hook test against other tests touching the
    /// process-global server-error sink.
    static PR444_SERVE_SERVER_ERROR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Unique temp spool for the #444 serve hook test; on drop it
    /// uninstalls the global sink and removes the active file plus its
    /// rotation backup and the advisory flock sibling.
    struct Pr444ServeSpool {
        path: std::path::PathBuf,
        backup: std::path::PathBuf,
        lock: std::path::PathBuf,
    }

    impl Pr444ServeSpool {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "serve-server-error-hook-{tag}-{}-{nanos}.jsonl",
                std::process::id()
            ));
            let backup = std::path::PathBuf::from(format!("{}.1", path.display()));
            let lock = std::path::PathBuf::from(format!("{}.lock", path.display()));
            Self { path, backup, lock }
        }

        fn path(&self) -> &std::path::Path {
            &self.path
        }
    }

    impl Drop for Pr444ServeSpool {
        fn drop(&mut self) {
            spawn_core::server_error::uninstall();
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(&self.backup);
            let _ = std::fs::remove_file(&self.lock);
        }
    }

    /// Issue #444: the serve capture hooks route every >=500 JSON response
    /// (`json_response`) and every >=500 board answer (`answers::respond`)
    /// through the shared redacted spool, while 4xx records nothing. The
    /// process-global sink is shared with the whole test binary, so this test
    /// holds a serial lock and installs a unique temp spool it removes.
    #[test]
    #[allow(clippy::too_many_lines)] // json + board-answer phases and route/redaction assertions
    fn server_error_hooks_record_redacted_records() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        use spawn_core::server_error::{self, Service, Spool};

        let _lock = PR444_SERVE_SERVER_ERROR_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = Pr444ServeSpool::new("hook");
        server_error::install(Spool::new(tmp.path().to_path_buf()));
        server_error::install_panic_hook();

        // 1. `json_response` at 500 captures the redacted error under the
        // thread-local canonical route (query stripped by the core helper).
        server_error::set_current_route(Some("/__pr444_json__?token=plaintext-query"));
        let secret_dsn = "postgres://spawn:hunter2secret@db:5432/spawn";
        let _json_response = super::json_response(
            500,
            &json!({ "error": format!("database failed: {secret_dsn}") }),
        );

        // A 400 JSON response must not capture.
        server_error::set_current_route(Some("/__pr444_400__"));
        let _ = super::json_response(400, &json!({ "error": "bad request" }));

        // 1b. R2 P1#8: an admission overload captures the single static
        // `/overload` shape (503) via the same helper the receive loop calls
        // for stream-slot and queue exhaustion; no caller path is involved.
        super::capture_overload();

        // 2. `answers::respond` sends a 500 board Answer through the real
        // tiny_http path and captures its `error` body on the server thread
        // (where the route TLS is unset, so the request URL is used).
        let answer = super::answers::Answer::new(
            500,
            json!({
                "error": "board read failed for session 123e4567-e89b-12d3-a456-426614174000"
            })
            .to_string(),
            None,
        );
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind test server");
        let port = server.server_addr().to_ip().expect("ip").port();
        let server_thread = std::thread::spawn(move || {
            let request = server.recv().expect("recv");
            super::answers::respond(request, &answer, None).expect("respond");
        });
        let mut client = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        client
            .write_all(
                b"GET /__pr444_answer__ HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            )
            .expect("write");
        client
            .shutdown(std::net::Shutdown::Write)
            .expect("shutdown write");
        let mut response_bytes = Vec::new();
        client
            .read_to_end(&mut response_bytes)
            .expect("read response");
        let response_text = String::from_utf8_lossy(&response_bytes);
        assert!(
            response_text.starts_with("HTTP/1.1 500"),
            "the board answer is still a 500: {response_text:?}"
        );
        server_thread.join().expect("answer thread");

        // 3. The spool holds the >=500 shapes from this test's unique
        // routes plus the static `/overload` admission shape; the 400 route
        // is absent. The sink flushes on a background thread through a
        // bounded channel, so barrier-wait before reading the file.
        // Concurrent unrelated tests may append other routes while the
        // global sink is installed, so assert by our route keys rather
        // than a total count.
        server_error::flush_sink();
        let records = server_error::read_records(tmp.path()).expect("spool records readable");
        let json_record = records
            .iter()
            .find(|record| record.route == "/__pr444_json__")
            .expect("the json_response 500 produced a record");
        assert_eq!(json_record.service, Service::SpawnServe);
        assert_eq!(json_record.status, 500);
        assert!(
            json_record.summary.contains("[redacted]"),
            "the DSN password is redacted: {}",
            json_record.summary
        );
        assert!(
            !json_record.summary.contains("hunter2secret"),
            "the secret never reaches the spool: {}",
            json_record.summary
        );
        assert!(
            !json_record.route.contains("token="),
            "the query string is stripped from the route: {}",
            json_record.route
        );
        assert_eq!(json_record.fingerprint.len(), 16);

        let answer_record = records
            .iter()
            .find(|record| record.route == "/__pr444_answer__")
            .expect("the answers::respond 500 produced a record");
        assert_eq!(answer_record.service, Service::SpawnServe);
        assert_eq!(answer_record.status, 500);
        assert!(
            answer_record.summary.contains("board read failed"),
            "the answer error summary is captured: {}",
            answer_record.summary
        );
        assert_ne!(
            answer_record.fingerprint, json_record.fingerprint,
            "distinct routes/summaries get distinct fingerprints"
        );

        let overload_record = records
            .iter()
            .find(|record| record.route == "/overload")
            .expect("capture_overload produced the static /overload record");
        assert_eq!(overload_record.service, Service::SpawnServe);
        assert_eq!(overload_record.status, 503);
        assert!(
            overload_record.summary.contains("admission capacity full"),
            "the overload summary is captured: {}",
            overload_record.summary
        );
        assert_eq!(overload_record.fingerprint.len(), 16);

        assert!(
            records
                .iter()
                .all(|record| record.route != "/__pr444_400__"),
            "a 400 response is not captured: {records:?}"
        );
    }

    // R6 P2-5: the extracted `super::capture_server_error` is the single
    // >=500 capture gate shared by `json_response` and the attach route's
    // raw early-JSON branch (`route_early_json`). It must (a) record a 503
    // with `Service::SpawnServe` and the `/` fallback route when no
    // thread-local route is set, (b) attribute an explicit canonical route
    // (query stripped by the core recorder), and (c) gate every status below
    // 500. The static `/overload` shape intentionally keeps using
    // `super::capture_overload` and does not pass through this gate.
    #[test]
    fn r6_capture_server_error_gate_records_5xx_and_skips_4xx() {
        use spawn_core::server_error::{self, Service, Spool};

        let _lock = PR444_SERVE_SERVER_ERROR_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = Pr444ServeSpool::new("r6capture");
        server_error::install(Spool::new(tmp.path().to_path_buf()));

        // No thread-local route: the helper falls back to the canonical "/".
        server_error::set_current_route(None);
        super::capture_server_error(503, "r6-capture-503-root-marker");

        // Explicit route attribution with query canonicalization.
        server_error::set_current_route(Some("/__r6_capture_500__?token=plaintext-query"));
        super::capture_server_error(500, "r6-capture-500-route-marker");

        // 4xx (including 499) must never reach the spool.
        server_error::set_current_route(Some("/__r6_capture_400__"));
        super::capture_server_error(400, "r6-capture-400-marker");
        super::capture_server_error(499, "r6-capture-499-marker");

        server_error::flush_sink();
        let records = server_error::read_records(tmp.path()).expect("r6 spool records readable");

        let root_record = records
            .iter()
            .find(|record| record.summary.contains("r6-capture-503-root-marker"))
            .expect("the 503 on the / fallback route was captured");
        assert_eq!(root_record.service, Service::SpawnServe);
        assert_eq!(root_record.route, "/");
        assert_eq!(root_record.status, 503);
        assert_eq!(root_record.fingerprint.len(), 16);

        let route_record = records
            .iter()
            .find(|record| record.route == "/__r6_capture_500__")
            .expect("the explicit-route 500 was captured under the canonical route");
        assert_eq!(route_record.service, Service::SpawnServe);
        assert_eq!(route_record.status, 500);
        assert!(
            route_record.summary.contains("r6-capture-500-route-marker"),
            "summary passed through: {}",
            route_record.summary
        );
        assert!(
            !route_record.route.contains("token="),
            "the query string is stripped: {}",
            route_record.route
        );

        assert!(
            records
                .iter()
                .all(|record| record.route != "/__r6_capture_400__"),
            "a 4xx status must be gated before capture: {records:?}"
        );
        assert!(
            records
                .iter()
                .all(|record| !record.summary.contains("r6-capture-400-marker")
                    && !record.summary.contains("r6-capture-499-marker")),
            "4xx summaries must not reach the spool: {records:?}"
        );
    }

    fn send_mock_bridge_json(s: &mut std::net::TcpStream, status: u16, v: &serde_json::Value) {
        use std::io::Write as _;
        let b = serde_json::to_vec(v).unwrap();
        let resp = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            b.len()
        );
        s.write_all(resp.as_bytes()).unwrap();
        s.write_all(&b).unwrap();
    }

    fn handle_mock_serve_bridge_step(
        idx: usize,
        head: &str,
        body: &[u8],
        sock: &mut std::net::TcpStream,
    ) {
        use std::collections::BTreeMap;

        use spawn_core::port::AgentStatus;
        use spawn_core::tui::{TerminalLiveState, TerminalOrigin};
        use spawn_node_proto::terminal_bridge::{
            AdminRpcBody, BridgeRpcCommand, BridgeRpcResult, BridgeScope, NodeTerminalSummary,
            RemoteRawSnapshot,
        };

        let target = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        match idx {
            0 => {
                assert_eq!(target, "/internal/v1/terminals?scope=all");
                let mut labels = BTreeMap::new();
                labels.insert("spawn_owner".to_string(), "supervisor".to_string());
                labels.insert("spawn_terminal".to_string(), "t1".to_string());
                let summary = NodeTerminalSummary {
                    local: "t1".to_string(),
                    name: Some("t1".to_string()),
                    origin: TerminalOrigin::SpawnManaged {
                        owner_session: "supervisor".to_string(),
                        terminal_name: "t1".to_string(),
                        workspace: None,
                    },
                    state: TerminalLiveState::Live { pid: Some(99) },
                    cwd: "/ws".to_string(),
                    title: "Supervisor".to_string(),
                    argv: vec!["claude".to_string()],
                    labels,
                    cols: 80,
                    rows: 24,
                    agent: Some("claude".to_string()),
                    agent_status: AgentStatus::Idle,
                    session: None,
                    telemetry: None,
                    turn: 1,
                    keep: true,
                }
                .to_discovered("orb");
                send_mock_bridge_json(sock, 200, &json!({ "terminals": [summary] }));
            }
            1 => {
                assert_eq!(target, "/internal/v1/terminals/orb/t1/snapshot?scope=all");
                let snap = RemoteRawSnapshot {
                    local: "t1".to_string(),
                    origin: TerminalOrigin::SpawnManaged {
                        owner_session: "supervisor".to_string(),
                        terminal_name: "t1".to_string(),
                        workspace: None,
                    },
                    state: TerminalLiveState::Live { pid: Some(99) },
                    cols: 80,
                    rows: 24,
                    title: Some("Supervisor".to_string()),
                    raw_vt: Some("remote ok\x1b[?9001l".to_string()),
                    raw_text: None,
                    how: None,
                    complete: true,
                    why: None,
                    osc_status: None,
                    agent: Some("claude".to_string()),
                    agent_status: AgentStatus::Idle,
                    turn: 1,
                };
                send_mock_bridge_json(sock, 200, &serde_json::to_value(&snap).unwrap());
            }
            2 => {
                assert_eq!(
                    target,
                    "/internal/v1/terminals/orb/ext1/snapshot?scope=spawn_managed_only"
                );
                send_mock_bridge_json(
                    sock,
                    403,
                    &json!({ "error": "forbidden: external terminal", "kind": "forbidden_external" }),
                );
            }
            3 => {
                assert_eq!(target, "/internal/v1/terminals/orb/t1/rpc");
                let req: AdminRpcBody = serde_json::from_slice(body).unwrap();
                assert_eq!(req.scope, BridgeScope::All);
                assert!(matches!(req.command, BridgeRpcCommand::Interrupt { .. }));
                send_mock_bridge_json(
                    sock,
                    200,
                    &serde_json::to_value(&BridgeRpcResult::Interrupt {
                        outcome: "stopped".to_string(),
                        key: Some("ctrl+c".to_string()),
                    })
                    .unwrap(),
                );
            }
            _ => unreachable!(),
        }
    }

    fn spawn_mock_serve_bridge_admin(
        listener: std::net::TcpListener,
    ) -> std::thread::JoinHandle<()> {
        use std::io::Read as _;

        std::thread::spawn(move || {
            for idx in 0..4 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut tmp = [0u8; 2048];
                let sep = loop {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                    let n = sock.read(&mut tmp).unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&tmp[..n]);
                };
                let head = std::str::from_utf8(&raw[..sep]).unwrap();
                let cl = head
                    .lines()
                    .find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                let mut body = raw[sep + 4..].to_vec();
                while body.len() < cl {
                    let n = sock.read(&mut tmp).unwrap();
                    assert!(n > 0);
                    body.extend_from_slice(&tmp[..n]);
                }
                handle_mock_serve_bridge_step(idx, head, &body, &mut sock);
            }
        })
    }

    #[test]
    fn serve_agent_answers_fall_back_to_gateway_bridge_without_local_herdr() {
        use std::net::TcpListener;

        use serde_json::Value;
        use spawn_core::tui::TerminalAddress;

        use crate::serve::attach::GatewayBridgeClient;
        use crate::serve::{
            AuthPrincipal, agent_action_checked_bytes_with_bridge, agent_list_answer_with_bridge,
            agent_snapshot_answer_with_bridge,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "serve-remote-bridge-test-token-0123456";
        let mock = spawn_mock_serve_bridge_admin(listener);

        let bridge = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config::SecretString::new(token),
        })
        .unwrap();
        let nonexistent = PathBuf::from("/nonexistent-spawn-hc-socket.sock");
        let disc = spawn_host::HerdrDiscoveryEnv::default();

        let listed = agent_list_answer_with_bridge(
            "",
            &AuthPrincipal::LocalOwner,
            Some(&nonexistent),
            &disc,
            Some(&bridge),
        )
        .unwrap();
        assert_eq!(listed.status, 200);
        let listed_json: Value = serde_json::from_str(&listed.body).unwrap();
        assert_eq!(listed_json["count"], 1);
        assert_eq!(listed_json["agents"][0]["address"], "orb/t1");

        let addr_t1 = TerminalAddress::parse("orb/t1").unwrap();
        let snap = agent_snapshot_answer_with_bridge(
            &addr_t1,
            &AuthPrincipal::LocalOwner,
            Some(&nonexistent),
            &disc,
            Some(&bridge),
        )
        .unwrap();
        assert_eq!(snap.status, 200);

        let addr_ext = TerminalAddress::parse("orb/ext1").unwrap();
        let denied = agent_snapshot_answer_with_bridge(
            &addr_ext,
            &AuthPrincipal::ReadOnlyViewer {
                expires_at_ms: i64::MAX,
            },
            Some(&nonexistent),
            &disc,
            Some(&bridge),
        )
        .unwrap_err();
        assert_eq!(denied.0, 403);

        let (act_status, act_body) = agent_action_checked_bytes_with_bridge(
            br#"{"action":"interrupt"}"#,
            &addr_t1,
            Some(&nonexistent),
            &disc,
            Some(&bridge),
        )
        .unwrap();
        assert_eq!(act_status, 200);
        assert_eq!(act_body["outcome_kind"], "interrupted");

        mock.join().unwrap();
    }

    fn spawn_drop_on_send_uds(
        sock_path: &std::path::Path,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::Ordering;

        let uds = UnixListener::bind(sock_path).unwrap();
        uds.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let mut sends = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let mut stream = match uds.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let mut line = String::new();
                if std::io::BufReader::new(&stream)
                    .read_line(&mut line)
                    .is_err()
                    || line.is_empty()
                {
                    break;
                }
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                match req["method"].as_str().unwrap_or_default() {
                    "terminal.get" => {
                        let resp = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": req["id"],
                            "result": {
                                "address": "orb/t1",
                                "status": { "state": "idle" },
                                "labels": {},
                                "turn": 1
                            }
                        });
                        let _ = stream.write_all(format!("{resp}\n").as_bytes());
                    }
                    "terminal.send" => {
                        sends += 1;
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                        drop(stream);
                        if sends >= 2 {
                            break;
                        }
                    }
                    other => panic!("unexpected rpc method: {other}"),
                }
            }
        })
    }

    fn spawn_counting_bridge(
        listener: std::net::TcpListener,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        use std::sync::atomic::Ordering;

        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((sock, _)) => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        drop(sock);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        })
    }

    #[test]
    fn serve_agent_action_does_not_fall_back_after_local_herdr_write_error() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use spawn_core::tui::{SendPolicy, TerminalAddress, TuiAction};

        use crate::serve::agent_action_checked_bytes_with_bridge;
        use crate::serve::attach::GatewayBridgeClient;

        let base_tmp = if std::env::temp_dir().as_os_str().len() > 64 {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base_tmp.join(format!("sndw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let herdr_dir = dir.join("herdr-core");
        std::fs::create_dir_all(&herdr_dir).unwrap();
        let mock_sock = herdr_dir.join("default.sock");
        let stop_uds = Arc::new(AtomicBool::new(false));
        let uds_thread = spawn_drop_on_send_uds(&mock_sock, Arc::clone(&stop_uds));

        let bridge_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        bridge_listener.set_nonblocking(true).unwrap();
        let bridge_addr = bridge_listener.local_addr().unwrap();
        let bridge_hits = Arc::new(AtomicUsize::new(0));
        let stop_bridge = Arc::new(AtomicBool::new(false));
        let bridge_thread = spawn_counting_bridge(
            bridge_listener,
            Arc::clone(&bridge_hits),
            Arc::clone(&stop_bridge),
        );

        let bridge = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{bridge_addr}"),
            token: crate::config::SecretString::new("serve-no-double-write-token-012345"),
        })
        .unwrap();
        let raw_action = serde_json::to_vec(&TuiAction::SendText {
            text: "double-check".to_string(),
            policy: SendPolicy::ForceEvenIfBlocked,
            wait_timeout_ms: None,
        })
        .unwrap();
        let addr = TerminalAddress::parse("orb/t1").unwrap();

        let (status_explicit, _) = agent_action_checked_bytes_with_bridge(
            &raw_action,
            &addr,
            Some(&mock_sock),
            &spawn_host::HerdrDiscoveryEnv::default(),
            Some(&bridge),
        )
        .unwrap_err();
        assert_eq!(status_explicit, 503);

        let disc_dir = spawn_host::HerdrDiscoveryEnv {
            hc_socket: None,
            xdg_runtime_dir: Some(dir.clone()),
        };
        let (status_disc, _) = agent_action_checked_bytes_with_bridge(
            &raw_action,
            &addr,
            None,
            &disc_dir,
            Some(&bridge),
        )
        .unwrap_err();
        assert_eq!(status_disc, 503);
        assert_eq!(bridge_hits.load(Ordering::SeqCst), 0);

        stop_bridge.store(true, Ordering::Relaxed);
        stop_uds.store(true, Ordering::Relaxed);
        bridge_thread.join().unwrap();
        uds_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
