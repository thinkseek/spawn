//! `spawn agent`: zero-invasion global Herdr terminal discovery, snapshot, and guard-checked TUI control CLI.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use spawn_core::agent_events::{
    AgentHealth, DEFAULT_FUSED_EVENT_LIMIT, EventOrigin, FusedAgentEvent, FusedEventKind,
    FusedEventsReport, ObservabilitySource, UsageTotals,
};
use spawn_core::agent_queue::{
    AgentQueueDispatchOutcome, AgentQueueDispatchRequest, AgentQueueDrainOutcome,
    AgentQueueDrainRequest, AgentQueueItem, AgentQueueList, AgentQueueMode,
    AgentQueuePromoteRequest, DEFAULT_QUEUE_LIST_LIMIT, MAX_LEDGER_BATCH_EVENTS,
    MAX_QUEUE_LIST_LIMIT, build_ledger_batch, resolve_terminal_ledger_identity, validate_queue_key,
    validate_queue_text,
};
use spawn_core::tui::{
    DiscoveredTerminal, KeyChord, KeyChordSequence, ScreenGuard, SendPolicy, SnapshotFidelity,
    TerminalAddress, TerminalLiveState, TerminalOrigin, TuiAction, TuiActionOutcome, TuiSnapshot,
    WaitReason,
};
use spawn_host::herdr_global::{
    DiscoveryScope, GlobalErrorKind, GlobalHerdrError, HerdrGlobalClient, SocketScope,
};
use spawn_postgres::PostgresStore;

use crate::serve::agent_queue::{
    QueueHerdrTarget, QueueStoreAccess, dispatch_queue, drain_queue, promote_queue_item,
};
use crate::serve::attach::GatewayBridgeClient;

macro_rules! agent_usage_body {
    ($first_prefix:literal) => {
        concat!(
            $first_prefix,
            "spawn agent ls [--all] [--socket <path>] [--json]\n",
            "       spawn agent snapshot <addr> [--socket <path>] [--json]\n",
            "       spawn agent events <addr> [--limit <n>] [--after-key <key>] [--follow] [--interval <dur>] [--persist] [--socket <path>] [--json]\n",
            "       spawn agent send <addr> [<text>] [--if-guard <hash> | --force] [--mode auto|steer|queue|interrupt] [--key <idempotency-key>] [--socket <path>] [--json]\n",
            "       spawn agent keys <addr> <chord...> [--if-guard <hash>] [--socket <path>] [--json]\n",
            "       spawn agent interrupt <addr> [--timeout <duration>] [--socket <path>] [--json]\n",
            "       spawn agent wait <addr> [--timeout <duration>] [--after-turn <n>] [--output <text>] [--socket <path>] [--json]\n",
            "       spawn agent queue <list|get|add|edit|reorder|promote|requeue|cancel|drain> <addr> [...] [--socket <path>] [--json]",
        )
    };
}
pub(crate) use agent_usage_body;

pub(crate) const USAGE: &str = agent_usage_body!("usage: ");
const QUEUE_USAGE: &str = "usage: spawn agent queue <list|get|add|edit|reorder|promote|requeue|cancel|drain> <addr> [...] [--socket <path>] [--json]";

const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1_000;
const MAX_EVENTS_LIMIT: usize = 1_000;
const DEFAULT_FOLLOW_INTERVAL_MS: u64 = 1_000;
const MIN_FOLLOW_INTERVAL_MS: u64 = 100;
const MAX_FOLLOW_INTERVAL_MS: u64 = 60_000;
const MAX_AFTER_KEY_LEN: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Human,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SocketArg {
    Auto,
    Explicit(PathBuf),
}

impl SocketArg {
    fn explicit_path(&self) -> Option<&Path> {
        match self {
            Self::Auto => None,
            Self::Explicit(p) => Some(p.as_path()),
        }
    }
    fn resolve_raw(&self) -> Result<SocketScope, GlobalHerdrError> {
        SocketScope::resolve(self.explicit_path(), &crate::config::herdr_discovery_env())
    }
}

enum CliAgentClient {
    Local(HerdrGlobalClient),
    Remote {
        bridge: GatewayBridgeClient,
        node: String,
        local: String,
    },
}

impl CliAgentClient {
    fn snapshot(&self, addr: &str) -> Result<TuiSnapshot, String> {
        match self {
            Self::Local(c) => c.snapshot(addr).map_err(|e| e.to_string()),
            Self::Remote {
                bridge,
                node,
                local,
            } => bridge
                .snapshot(node, local, DiscoveryScope::All)
                .map_err(|(_, m)| m),
        }
    }
    fn terminal_origin(&self, addr: &str) -> Result<TerminalOrigin, String> {
        match self {
            Self::Local(c) => c
                .terminal_origin_scoped(addr, DiscoveryScope::All)
                .map_err(|e| e.to_string()),
            Self::Remote {
                bridge,
                node,
                local,
            } => bridge
                .fetch_raw_snapshot(node, local, DiscoveryScope::All)
                .map(|r| r.origin)
                .map_err(|(_, m)| m),
        }
    }
    fn events_since(
        &self,
        addr: &str,
        limit: usize,
        after_key: Option<&str>,
    ) -> Result<FusedEventsReport, String> {
        match self {
            Self::Local(c) => c
                .events_scoped_since(addr, DiscoveryScope::All, limit, after_key)
                .map_err(|e| e.to_string()),
            Self::Remote {
                bridge,
                node,
                local,
            } => bridge
                .events(node, local, DiscoveryScope::All, limit, after_key)
                .map_err(|(_, m)| m),
        }
    }
    fn execute(&self, addr: &str, action: &TuiAction) -> Result<TuiActionOutcome, String> {
        match self {
            Self::Local(c) => c.execute(addr, action).map_err(|e| e.to_string()),
            Self::Remote {
                bridge,
                node,
                local,
            } => bridge.execute(node, local, action).map_err(|(_, m)| m),
        }
    }
}

fn load_gateway_bridge() -> Result<Option<GatewayBridgeClient>, String> {
    crate::config::gateway_admin_bridge_config()?
        .map(GatewayBridgeClient::from_config)
        .transpose()
}

fn resolve_cli_client(socket: &SocketArg, addr: &str) -> Result<CliAgentClient, String> {
    let local_err = match socket
        .resolve_raw()
        .and_then(|s| HerdrGlobalClient::client_for_address(&s, addr))
    {
        Ok(c) => return Ok(CliAgentClient::Local(c)),
        Err(e) => e,
    };
    if matches!(
        local_err.kind,
        GlobalErrorKind::NotFound | GlobalErrorKind::Unavailable
    ) && let Some(bridge) = load_gateway_bridge()?
        && let Some((node, local)) = GatewayBridgeClient::split_remote_address(addr)
    {
        return Ok(CliAgentClient::Remote {
            bridge,
            node: node.to_string(),
            local: local.to_string(),
        });
    }
    Err(local_err.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QueueReadAction {
    List {
        addr: TerminalAddress,
        all: bool,
        limit: usize,
    },
    Get {
        addr: TerminalAddress,
        id: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QueueDbAction {
    Edit {
        addr: TerminalAddress,
        id: i64,
        text: String,
    },
    Reorder {
        addr: TerminalAddress,
        id: i64,
        before_id: Option<i64>,
    },
    Requeue {
        addr: TerminalAddress,
        id: i64,
    },
    Cancel {
        addr: TerminalAddress,
        id: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QueueLiveAction {
    Add {
        addr: TerminalAddress,
        mode: AgentQueueMode,
        text: String,
        key: Option<String>,
        expected_guard: Option<ScreenGuard>,
        force: bool,
    },
    Promote {
        addr: TerminalAddress,
        id: i64,
        expected_guard: Option<ScreenGuard>,
        force: bool,
    },
    Drain {
        addr: TerminalAddress,
        expected_guard: Option<ScreenGuard>,
        force: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QueueAction {
    Read(QueueReadAction),
    Db(QueueDbAction),
    Live(QueueLiveAction),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AgentAction {
    Ls {
        all: bool,
    },
    Snapshot {
        addr: TerminalAddress,
    },
    Events {
        addr: TerminalAddress,
        limit: usize,
        after_key: Option<String>,
        follow: bool,
        interval_ms: u64,
        persist: bool,
    },
    Send {
        addr: TerminalAddress,
        text: String,
        policy: SendPolicy,
        queue_mode: Option<AgentQueueMode>,
        key: Option<String>,
        expected_guard: Option<ScreenGuard>,
        force: bool,
    },
    Keys {
        addr: TerminalAddress,
        keys: KeyChordSequence,
        expected_guard: Option<ScreenGuard>,
    },
    Interrupt {
        addr: TerminalAddress,
        timeout_ms: Option<u64>,
    },
    Wait {
        addr: TerminalAddress,
        timeout_ms: u64,
        after_turn: Option<u64>,
        output_contains: Option<String>,
    },
    Queue(QueueAction),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedAgentCommand {
    socket: SocketArg,
    format: OutputFormat,
    action: AgentAction,
}

fn emit_out(
    format: OutputFormat,
    val: &impl serde::Serialize,
    human: impl FnOnce() -> String,
    trailing_nl: bool,
) -> Result<i32, String> {
    match format {
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(val).map_err(|e| e.to_string())?
        ),
        OutputFormat::Human => {
            if trailing_nl {
                println!("{}", human());
            } else {
                print!("{}", human());
            }
        }
    }
    Ok(0)
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let parsed = parse_args(rest)?;
    let (sock, fmt) = (&parsed.socket, parsed.format);
    match parsed.action {
        AgentAction::Ls { all } => run_ls_command(sock, all, fmt),
        AgentAction::Snapshot { addr } => {
            let snap = resolve_cli_client(sock, addr.as_str())?.snapshot(addr.as_str())?;
            emit_out(fmt, &snap, || format_snapshot_human(&snap), false)
        }
        AgentAction::Events {
            addr,
            limit,
            after_key,
            follow,
            interval_ms,
            persist,
        } => run_events_command(
            sock,
            fmt,
            &addr,
            (limit, after_key.as_deref(), follow, interval_ms, persist),
        ),
        AgentAction::Send {
            addr,
            text,
            policy,
            queue_mode,
            key,
            expected_guard,
            force,
        } => {
            if queue_mode.is_none() && key.is_none() {
                let act = TuiAction::SendText {
                    text,
                    policy,
                    wait_timeout_ms: None,
                };
                return execute_and_print(sock, addr.as_str(), &act, fmt);
            }
            let store = crate::config::open_store()?;
            let key = match key {
                Some(k) => k,
                None => crate::commands::queue::generate_idempotency_key("agent")?
                    .as_str()
                    .to_string(),
            };
            let req = AgentQueueDispatchRequest {
                mode: queue_mode.unwrap_or(AgentQueueMode::Auto),
                text: (!text.is_empty()).then_some(text),
                key: Some(key.clone()),
                expected_guard,
                force,
            };
            run_dispatch_with_store(&store, sock, &addr, &req, &key, fmt)
        }
        AgentAction::Keys {
            addr,
            keys,
            expected_guard,
        } => execute_and_print(
            sock,
            addr.as_str(),
            &TuiAction::SendKeys {
                keys,
                expected_guard,
            },
            fmt,
        ),
        AgentAction::Interrupt { addr, timeout_ms } => execute_and_print(
            sock,
            addr.as_str(),
            &TuiAction::Interrupt { timeout_ms },
            fmt,
        ),
        AgentAction::Wait {
            addr,
            timeout_ms,
            after_turn,
            output_contains,
        } => execute_and_print(
            sock,
            addr.as_str(),
            &TuiAction::WaitSettled {
                after_turn,
                output_contains,
                timeout_ms,
            },
            fmt,
        ),
        AgentAction::Queue(action) => run_queue_command(sock, fmt, action),
    }
}

fn run_ls_command(socket: &SocketArg, all: bool, fmt: OutputFormat) -> Result<i32, String> {
    let local_res = socket
        .resolve_raw()
        .and_then(|s| HerdrGlobalClient::discover_in_scope(&s, all, DiscoveryScope::All));
    let bridge = load_gateway_bridge()?;
    let mut terminals = match (
        local_res,
        bridge
            .as_ref()
            .map(|b| b.list_terminals(all, DiscoveryScope::All)),
    ) {
        (Ok(mut local), Some(Ok(remote))) => {
            let mut seen: HashSet<String> = local.iter().map(|t| t.address.clone()).collect();
            local.extend(
                remote
                    .into_iter()
                    .filter(|t| seen.insert(t.address.clone())),
            );
            local
        }
        (Ok(local), Some(Err((status, msg)))) => {
            eprintln!("warn: remote agent discovery failed ({status}): {msg}");
            local
        }
        (Ok(local), None) => local,
        (Err(_), Some(Ok(remote))) => remote,
        (Err(e), _) => return Err(e.to_string()),
    };
    for terminal in &mut terminals {
        terminal.title = spawn_core::tui::sanitize_title(&terminal.title);
        terminal.agent = terminal
            .agent
            .as_deref()
            .map(spawn_core::tui::sanitize_title)
            .filter(|s| !s.is_empty());
        terminal.current_activity = terminal
            .current_activity
            .as_deref()
            .map(|s| {
                spawn_core::tui::sanitize_title(s)
                    .chars()
                    .take(120)
                    .collect::<String>()
            })
            .filter(|s| !s.is_empty());
        terminal.screen_preview = terminal
            .screen_preview
            .as_deref()
            .and_then(spawn_core::tui::sanitize_screen_preview);
    }
    emit_out(
        fmt,
        &crate::serve::agent_list_payload(&terminals),
        || format_ls_human(&terminals),
        false,
    )
}

fn run_dispatch_with_store(
    store: &PostgresStore,
    socket: &SocketArg,
    addr: &TerminalAddress,
    req: &AgentQueueDispatchRequest,
    key: &str,
    fmt: OutputFormat,
) -> Result<i32, String> {
    let env = crate::config::herdr_discovery_env();
    let bridge = load_gateway_bridge()?;
    let target = QueueHerdrTarget {
        address: addr,
        agent_socket: socket.explicit_path(),
        discovery_env: &env,
        gateway_bridge: bridge.as_ref(),
    };
    let (_, outcome) = dispatch_queue(QueueStoreAccess::Direct(store), target, req, key, "owner")
        .map_err(|(_, m)| m)?;
    emit_out(
        fmt,
        &outcome,
        || format_dispatch_outcome_human(&outcome),
        true,
    )
}

fn run_queue_live(
    store: &PostgresStore,
    socket: &SocketArg,
    fmt: OutputFormat,
    live: QueueLiveAction,
) -> Result<i32, String> {
    let env = crate::config::herdr_discovery_env();
    let bridge = load_gateway_bridge()?;
    let tgt = |addr| QueueHerdrTarget {
        address: addr,
        agent_socket: socket.explicit_path(),
        discovery_env: &env,
        gateway_bridge: bridge.as_ref(),
    };
    match live {
        QueueLiveAction::Add {
            addr,
            mode,
            text,
            key,
            expected_guard,
            force,
        } => {
            let key = match key {
                Some(k) => k,
                None => crate::commands::queue::generate_idempotency_key("agent")?
                    .as_str()
                    .to_string(),
            };
            let req = AgentQueueDispatchRequest {
                mode,
                text: (!text.is_empty()).then_some(text),
                key: Some(key.clone()),
                expected_guard,
                force,
            };
            run_dispatch_with_store(store, socket, &addr, &req, &key, fmt)
        }
        QueueLiveAction::Promote {
            addr,
            id,
            expected_guard,
            force,
        } => {
            let out = promote_queue_item(
                QueueStoreAccess::Direct(store),
                tgt(&addr),
                id,
                &AgentQueuePromoteRequest {
                    expected_guard,
                    force,
                },
            )
            .map_err(|(_, m)| m)?;
            emit_out(fmt, &out, || format_dispatch_outcome_human(&out), true)
        }
        QueueLiveAction::Drain {
            addr,
            expected_guard,
            force,
        } => {
            let out = drain_queue(
                QueueStoreAccess::Direct(store),
                tgt(&addr),
                &AgentQueueDrainRequest {
                    expected_guard,
                    force,
                },
            )
            .map_err(|(_, m)| m)?;
            emit_out(fmt, &out, || format_drain_outcome_human(&out), true)
        }
    }
}

fn run_queue_command(
    socket: &SocketArg,
    fmt: OutputFormat,
    action: QueueAction,
) -> Result<i32, String> {
    let store = crate::config::open_store()?;
    match action {
        QueueAction::Read(QueueReadAction::List { addr, all, limit }) => {
            let list = store
                .list_agent_queue(&addr, all, limit)
                .map_err(|e| e.to_string())?;
            emit_out(fmt, &list, || format_queue_list_human(&list), false)
        }
        QueueAction::Read(QueueReadAction::Get { addr, id }) => {
            let item = store
                .get_agent_queue_item(&addr, id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("queue item {id} not found on terminal {addr}"))?;
            emit_out(fmt, &item, || format_queue_item_human(&item), true)
        }
        QueueAction::Db(QueueDbAction::Reorder {
            addr,
            id,
            before_id,
        }) => {
            let (item, items) = store
                .agent_queue_reorder(&addr, id, before_id)
                .map_err(|e| e.to_string())?;
            emit_out(
                fmt,
                &json!({ "item": item, "items": items }),
                || {
                    let mut out =
                        format!("reordered item #{} ({} queued):\n", item.id, items.len());
                    for e in &items {
                        let _ = writeln!(out, "  {}", format_queue_item_human(e));
                    }
                    out
                },
                false,
            )
        }
        QueueAction::Db(db) => {
            let item = match db {
                QueueDbAction::Edit { addr, id, text } => store.agent_queue_edit(&addr, id, &text),
                QueueDbAction::Requeue { addr, id } => store.agent_queue_requeue(&addr, id),
                QueueDbAction::Cancel { addr, id } => store.agent_queue_cancel(&addr, id),
                QueueDbAction::Reorder { .. } => unreachable!(),
            }
            .map_err(|e| e.to_string())?;
            emit_out(
                fmt,
                &json!({ "item": item }),
                || format_queue_item_human(&item),
                true,
            )
        }
        QueueAction::Live(live) => run_queue_live(&store, socket, fmt, live),
    }
}

fn execute_and_print(
    socket: &SocketArg,
    addr: &str,
    action: &TuiAction,
    fmt: OutputFormat,
) -> Result<i32, String> {
    let outcome = resolve_cli_client(socket, addr)?.execute(addr, action)?;
    emit_out(fmt, &outcome, || format_outcome_human(addr, &outcome), true)
}

fn run_events_command(
    socket: &SocketArg,
    fmt: OutputFormat,
    addr: &TerminalAddress,
    (limit, after_key, follow, interval_ms, persist): (usize, Option<&str>, bool, u64, bool),
) -> Result<i32, String> {
    use std::io::Write as _;
    let client = resolve_cli_client(socket, addr.as_str())?;
    let ledger = if persist {
        let store = crate::config::open_store()?;
        let identity =
            resolve_terminal_ledger_identity(addr, &client.terminal_origin(addr.as_str())?);
        Some((store, identity))
    } else {
        None
    };
    let ingest = |rep: &FusedEventsReport| -> Result<Option<_>, String> {
        let Some((store, id)) = ledger.as_ref() else {
            return Ok(None);
        };
        let batch = build_ledger_batch(rep, addr, limit);
        store
            .agent_events_ingest(addr, id, rep.fidelity, rep.latest_key.clone(), &batch)
            .map(Some)
            .map_err(|e| e.to_string())
    };
    if !follow {
        let report = client.events_since(addr.as_str(), limit, after_key)?;
        if let Some(summary) = ingest(&report)? {
            return emit_out(
                fmt,
                &json!({ "report": report, "ledger": summary }),
                || {
                    format!(
                        "{}ledger: session={} inserted={} deduplicated={}\n",
                        format_events_human(&report),
                        summary.session_id,
                        summary.inserted,
                        summary.deduplicated
                    )
                },
                false,
            );
        }
        return emit_out(fmt, &report, || format_events_human(&report), false);
    }
    let (mut cursor, mut last_keys, mut first) = (after_key.map(str::to_string), None, true);
    loop {
        let raw = client.events_since(addr.as_str(), limit, cursor.as_deref())?;
        let ingested = if first || !raw.events.is_empty() {
            ingest(&raw)?
        } else {
            None
        };
        let cursor_was_none = cursor.is_none();
        if let Some(latest) = &raw.latest_key {
            cursor = Some(latest.clone());
        }
        let report = filter_follow_report(raw, &mut last_keys, first, cursor_was_none);
        let exited = matches!(report.summary.health, AgentHealth::Exited {});
        match fmt {
            OutputFormat::Json => {
                if first || !report.events.is_empty() || report.cursor_reset || exited {
                    println!(
                        "{}",
                        serde_json::to_string(&report).map_err(|e| e.to_string())?
                    );
                }
            }
            OutputFormat::Human => {
                if first {
                    print!("{}", format_events_human(&report));
                } else {
                    if report.cursor_reset {
                        println!("cursor_reset: re-synced to latest window");
                    }
                    if !report.events.is_empty() {
                        let mut chunk = String::new();
                        append_event_lines(&mut chunk, &report.events);
                        print!("{chunk}");
                    }
                    if exited {
                        println!("health: exited");
                    }
                }
            }
        }
        if first
            && fmt == OutputFormat::Human
            && let Some(s) = ingested
        {
            println!(
                "ledger: session={} inserted={} deduplicated={}",
                s.session_id, s.inserted, s.deduplicated
            );
        }
        let _ = std::io::stdout().flush();
        first = false;
        if exited {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(interval_ms));
    }
}

fn filter_follow_report(
    mut report: FusedEventsReport,
    last_screen_keys: &mut Option<Vec<String>>,
    first_batch: bool,
    cursor_was_none: bool,
) -> FusedEventsReport {
    if report.latest_key.is_some() || !cursor_was_none {
        *last_screen_keys = None;
        return report;
    }
    let current_keys: Vec<String> = report
        .events
        .iter()
        .map(|ev| ev.canonical_key.clone())
        .collect();
    if !first_batch && let Some(prev) = last_screen_keys.as_ref() {
        report.events.retain(|ev| !prev.contains(&ev.canonical_key));
        report.count = report.events.len();
    }
    *last_screen_keys = Some(current_keys);
    report
}

struct CliArgs {
    socket: SocketArg,
    format: OutputFormat,
    switches: BTreeSet<String>,
    values: BTreeMap<String, String>,
    pos: Vec<String>,
}

impl CliArgs {
    fn parse(
        ctx: &str,
        tail: &[String],
        switches: &[&str],
        values: &[&str],
        no_dup: &[&str],
    ) -> Result<Self, String> {
        let mut out = Self {
            socket: SocketArg::Auto,
            format: OutputFormat::Human,
            switches: BTreeSet::new(),
            values: BTreeMap::new(),
            pos: Vec::new(),
        };
        let mut lit = false;
        let mut it = tail.iter();
        while let Some(arg) = it.next() {
            if !lit && arg == "--" {
                lit = true;
                continue;
            }
            if !lit && arg.starts_with('-') {
                let (flag, inline) = arg
                    .split_once('=')
                    .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
                let mut take = || -> Result<String, String> {
                    match inline {
                        Some("") => Err(format!("{flag} requires a value")),
                        Some(v) => Ok(v.to_string()),
                        None => it
                            .next()
                            .cloned()
                            .ok_or_else(|| format!("{flag} requires a value")),
                    }
                };
                if flag == "--json" && inline.is_none() {
                    out.format = OutputFormat::Json;
                } else if flag == "--socket" {
                    if !matches!(out.socket, SocketArg::Auto) {
                        return Err("duplicate --socket flag".to_string());
                    }
                    let v = take()?;
                    if v.trim().is_empty() {
                        return Err("--socket requires a non-empty path".to_string());
                    }
                    out.socket = SocketArg::Explicit(PathBuf::from(v));
                } else if inline.is_none() && switches.contains(&flag) {
                    out.switches.insert(flag.to_string());
                } else if values.contains(&flag) {
                    if no_dup.contains(&flag) && out.values.contains_key(flag) {
                        return Err(format!("duplicate {flag} flag"));
                    }
                    out.values.insert(flag.to_string(), take()?);
                } else {
                    return Err(format!("unknown flag {arg:?} for `{ctx}`"));
                }
            } else {
                out.pos.push(arg.clone());
            }
        }
        Ok(out)
    }

    fn finish(self, action: AgentAction) -> ParsedAgentCommand {
        ParsedAgentCommand {
            socket: self.socket,
            format: self.format,
            action,
        }
    }
    fn has(&self, f: &str) -> bool {
        self.switches.contains(f)
    }
    fn val(&self, f: &str) -> Option<&str> {
        self.values.get(f).map(String::as_str)
    }

    fn guard_and_force(&self) -> Result<(Option<ScreenGuard>, bool), String> {
        let force = self.has("--force");
        let guard = self.val("--if-guard").map(ScreenGuard::parse).transpose()?;
        if force && guard.is_some() {
            return Err("cannot combine --if-guard and --force: a guarded send cannot force past a blocked dialog".to_string());
        }
        Ok((guard, force))
    }

    fn single_addr(&self, ctx: &str, usage: &str) -> Result<TerminalAddress, String> {
        match self.pos.as_slice() {
            [] => Err(usage.to_string()),
            [a] => TerminalAddress::parse(a),
            [_, extra, ..] => Err(format!("unexpected extra argument {extra:?} for `{ctx}`")),
        }
    }
}

fn parse_limit(raw: &str, max: usize) -> Result<usize, String> {
    let n = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("invalid --limit {raw:?}: expected integer between 1 and {max}"))?;
    if !(1..=max).contains(&n) {
        return Err(format!("--limit {n} out of range (expected 1..={max})"));
    }
    Ok(n)
}

fn parse_queue_id(raw: &str, what: &str) -> Result<i64, String> {
    let id = raw
        .trim()
        .parse::<i64>()
        .map_err(|_| format!("invalid {what} {raw:?}: expected positive integer"))?;
    if id <= 0 {
        return Err(format!("invalid {what} {raw:?}: expected positive integer"));
    }
    Ok(id)
}

fn parse_events_args(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let a = CliArgs::parse(
        "spawn agent events",
        tail,
        &["--follow", "--persist"],
        &["--limit", "--after-key", "--interval"],
        &[],
    )?;
    let (follow, persist) = (a.has("--follow"), a.has("--persist"));
    let limit = a
        .val("--limit")
        .map_or(Ok(DEFAULT_FUSED_EVENT_LIMIT), |v| {
            parse_limit(v, MAX_EVENTS_LIMIT)
        })?;
    let after_key = a
        .val("--after-key")
        .map(|raw| {
            if raw.is_empty() {
                Err("`--after-key` must not be empty".to_string())
            } else if raw.len() > MAX_AFTER_KEY_LEN {
                Err(format!(
                    "`--after-key` exceeds maximum length of {MAX_AFTER_KEY_LEN} bytes"
                ))
            } else if raw.chars().any(char::is_control) {
                Err("`--after-key` must not contain control characters".to_string())
            } else {
                Ok(raw.to_string())
            }
        })
        .transpose()?;
    let interval_ms = match a.val("--interval") {
        Some(_) if !follow => {
            return Err("`--interval` requires `--follow` for `spawn agent events`".to_string());
        }
        Some(raw) => {
            let ms = parse_duration_ms(raw)?;
            if !(MIN_FOLLOW_INTERVAL_MS..=MAX_FOLLOW_INTERVAL_MS).contains(&ms) {
                return Err(format!(
                    "invalid `--interval` {raw:?}: expected between {MIN_FOLLOW_INTERVAL_MS}ms and {MAX_FOLLOW_INTERVAL_MS}ms"
                ));
            }
            ms
        }
        None => DEFAULT_FOLLOW_INTERVAL_MS,
    };
    if persist && limit > MAX_LEDGER_BATCH_EVENTS {
        return Err(format!(
            "invalid --limit {limit}: `--persist` allows at most {MAX_LEDGER_BATCH_EVENTS} events per batch"
        ));
    }
    let addr = a.single_addr("spawn agent events", "usage: spawn agent events <addr>")?;
    Ok(a.finish(AgentAction::Events {
        addr,
        limit,
        after_key,
        follow,
        interval_ms,
        persist,
    }))
}

struct ParsedDispatch {
    args: CliArgs,
    addr: TerminalAddress,
    text: String,
    mode: Option<AgentQueueMode>,
    key: Option<String>,
    expected_guard: Option<ScreenGuard>,
    force: bool,
}

fn parse_dispatch_args(
    ctx: &str,
    tail: &[String],
    default_mode: Option<AgentQueueMode>,
    usage: &str,
    strict_text: bool,
) -> Result<ParsedDispatch, String> {
    let mut args = CliArgs::parse(
        ctx,
        tail,
        &["--force"],
        &["--if-guard", "--mode", "--key"],
        &["--if-guard", "--mode", "--key"],
    )?;
    let (expected_guard, force) = args.guard_and_force()?;
    let mode = args
        .val("--mode")
        .map(AgentQueueMode::parse)
        .transpose()?
        .or(default_mode);
    let key = args
        .val("--key")
        .map(|k| {
            validate_queue_key(k)?;
            Ok::<_, String>(k.to_string())
        })
        .transpose()?;
    let interrupt_only = mode == Some(AgentQueueMode::Interrupt);
    let text = match args.pos.len() {
        1 if interrupt_only => String::new(),
        2 => {
            let t = args.pos.swap_remove(1);
            if strict_text {
                validate_queue_text(&t, interrupt_only)?;
            } else if t.is_empty() && !interrupt_only {
                return Err("send text must not be empty (use `spawn agent keys <addr> enter` to press Enter)".to_string());
            }
            t
        }
        _ => return Err(usage.to_string()),
    };
    let addr = TerminalAddress::parse(&args.pos[0])?;
    Ok(ParsedDispatch {
        args,
        addr,
        text,
        mode,
        key,
        expected_guard,
        force,
    })
}

fn parse_send_args(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let d = parse_dispatch_args(
        "spawn agent send",
        tail,
        None,
        "usage: spawn agent send <addr> [<text>] [--if-guard <hash> | --force] [--mode auto|steer|queue|interrupt] [--key <idempotency-key>]",
        false,
    )?;
    let policy = match (d.expected_guard, d.force) {
        (Some(expected_guard), _) => SendPolicy::OnlyIf {
            expected_guard,
            status: None,
        },
        (None, true) => SendPolicy::ForceEvenIfBlocked {},
        (None, false) => SendPolicy::WhenUnblocked {},
    };
    Ok(d.args.finish(AgentAction::Send {
        addr: d.addr,
        text: d.text,
        policy,
        queue_mode: d.mode,
        key: d.key,
        expected_guard: d.expected_guard,
        force: d.force,
    }))
}

fn parse_args(rest: &[String]) -> Result<ParsedAgentCommand, String> {
    let Some((verb, tail)) = rest.split_first() else {
        return Err(format!("agent subcommand required\n{USAGE}"));
    };
    match verb.as_str() {
        "ls" => {
            let a = CliArgs::parse("spawn agent ls", tail, &["--all"], &[], &[])?;
            if let Some(extra) = a.pos.first() {
                return Err(format!(
                    "unexpected positional argument {extra:?} for `spawn agent ls`"
                ));
            }
            let all = a.has("--all");
            Ok(a.finish(AgentAction::Ls { all }))
        }
        "snapshot" => {
            let a = CliArgs::parse("spawn agent snapshot", tail, &[], &[], &[])?;
            let addr =
                a.single_addr("spawn agent snapshot", "usage: spawn agent snapshot <addr>")?;
            Ok(a.finish(AgentAction::Snapshot { addr }))
        }
        "events" => parse_events_args(tail),
        "send" => parse_send_args(tail),
        "keys" => {
            let a = CliArgs::parse(
                "spawn agent keys",
                tail,
                &[],
                &["--if-guard"],
                &["--if-guard"],
            )?;
            let expected_guard = a.val("--if-guard").map(ScreenGuard::parse).transpose()?;
            if a.pos.len() < 2 {
                return Err(
                    "usage: spawn agent keys <addr> <chord...> [--if-guard <hash>]".to_string(),
                );
            }
            let addr = TerminalAddress::parse(&a.pos[0])?;
            let chords = a.pos[1..]
                .iter()
                .map(|c| KeyChord::parse(c))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(a.finish(AgentAction::Keys {
                addr,
                keys: KeyChordSequence::new(chords)?,
                expected_guard,
            }))
        }
        "interrupt" => {
            let a = CliArgs::parse(
                "spawn agent interrupt",
                tail,
                &[],
                &["--timeout"],
                &["--timeout"],
            )?;
            let timeout_ms = a.val("--timeout").map(parse_duration_ms).transpose()?;
            let addr = a.single_addr(
                "spawn agent interrupt",
                "usage: spawn agent interrupt <addr>",
            )?;
            Ok(a.finish(AgentAction::Interrupt { addr, timeout_ms }))
        }
        "wait" => {
            let a = CliArgs::parse(
                "spawn agent wait",
                tail,
                &[],
                &["--timeout", "--after-turn", "--output"],
                &["--timeout", "--after-turn", "--output"],
            )?;
            let timeout_ms = a
                .val("--timeout")
                .map(parse_duration_ms)
                .transpose()?
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
            let after_turn = a
                .val("--after-turn")
                .map(|r| {
                    r.parse::<u64>().map_err(|_| {
                        format!("--after-turn expects a non-negative integer, got {r:?}")
                    })
                })
                .transpose()?;
            let output_contains = a.val("--output").map(str::to_string);
            let addr = a.single_addr(
                "spawn agent wait",
                "usage: spawn agent wait <addr> [--timeout <duration>]",
            )?;
            Ok(a.finish(AgentAction::Wait {
                addr,
                timeout_ms,
                after_turn,
                output_contains,
            }))
        }
        "queue" => parse_queue(tail),
        other => Err(format!("unknown agent subcommand {other:?}\n{USAGE}")),
    }
}

fn parse_addr_id(pos: &[String], usage: &str) -> Result<(TerminalAddress, i64), String> {
    if pos.len() != 2 {
        return Err(usage.to_string());
    }
    Ok((
        TerminalAddress::parse(&pos[0])?,
        parse_queue_id(&pos[1], "queue item id")?,
    ))
}

fn parse_queue_mutations(
    verb: &str,
    ctx: &str,
    rest: &[String],
) -> Result<ParsedAgentCommand, String> {
    match verb {
        "add" => {
            let d = parse_dispatch_args(
                ctx,
                rest,
                Some(AgentQueueMode::Queue),
                "usage: spawn agent queue add <addr> [<text>] [--mode auto|steer|queue|interrupt] [--key <key>] [--if-guard <hash> | --force]",
                true,
            )?;
            Ok(d.args.finish(AgentAction::Queue(QueueAction::Live(
                QueueLiveAction::Add {
                    addr: d.addr,
                    mode: d.mode.unwrap_or(AgentQueueMode::Queue),
                    text: d.text,
                    key: d.key,
                    expected_guard: d.expected_guard,
                    force: d.force,
                },
            ))))
        }
        "reorder" => {
            let a = CliArgs::parse(ctx, rest, &["--end"], &["--before"], &["--before"])?;
            let (addr, id) = parse_addr_id(
                &a.pos,
                "usage: spawn agent queue reorder <addr> <id> [--before <target-id> | --end]",
            )?;
            let before_id = match (a.has("--end"), a.val("--before")) {
                (true, Some(_)) => {
                    return Err("cannot combine or duplicate --before / --end".to_string());
                }
                (true, None) => None,
                (false, Some(raw)) => Some(parse_queue_id(raw, "--before item id")?),
                (false, None) => {
                    return Err(
                        "specify --before <id> or --end for `spawn agent queue reorder`"
                            .to_string(),
                    );
                }
            };
            if before_id == Some(id) {
                return Err("cannot reorder queue item before itself".to_string());
            }
            Ok(a.finish(AgentAction::Queue(QueueAction::Db(
                QueueDbAction::Reorder {
                    addr,
                    id,
                    before_id,
                },
            ))))
        }
        "promote" | "drain" => {
            let a = CliArgs::parse(ctx, rest, &["--force"], &["--if-guard"], &["--if-guard"])?;
            let (expected_guard, force) = a.guard_and_force()?;
            let live = if verb == "promote" {
                let (addr, id) = parse_addr_id(
                    &a.pos,
                    "usage: spawn agent queue promote <addr> <id> [--if-guard <hash> | --force]",
                )?;
                QueueLiveAction::Promote {
                    addr,
                    id,
                    expected_guard,
                    force,
                }
            } else {
                if a.pos.len() != 1 {
                    return Err(
                        "usage: spawn agent queue drain <addr> [--if-guard <hash> | --force]"
                            .to_string(),
                    );
                }
                QueueLiveAction::Drain {
                    addr: TerminalAddress::parse(&a.pos[0])?,
                    expected_guard,
                    force,
                }
            };
            Ok(a.finish(AgentAction::Queue(QueueAction::Live(live))))
        }
        other => Err(format!("unknown queue subcommand {other:?}\n{QUEUE_USAGE}")),
    }
}

fn parse_queue(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let Some((verb, rest)) = tail.split_first() else {
        return Err(format!("queue subcommand required\n{QUEUE_USAGE}"));
    };
    let ctx = format!("spawn agent queue {verb}");
    match verb.as_str() {
        "list" => {
            let a = CliArgs::parse(&ctx, rest, &["--all"], &["--limit"], &[])?;
            let (all, limit) = (
                a.has("--all"),
                a.val("--limit").map_or(Ok(DEFAULT_QUEUE_LIST_LIMIT), |v| {
                    parse_limit(v, MAX_QUEUE_LIST_LIMIT)
                })?,
            );
            let addr = a.single_addr(
                &ctx,
                "usage: spawn agent queue list <addr> [--all] [--limit <n>]",
            )?;
            Ok(a.finish(AgentAction::Queue(QueueAction::Read(
                QueueReadAction::List { addr, all, limit },
            ))))
        }
        "get" | "requeue" | "cancel" => {
            let a = CliArgs::parse(&ctx, rest, &[], &[], &[])?;
            let (addr, id) = parse_addr_id(&a.pos, &format!("usage: {ctx} <addr> <id>"))?;
            let q = match verb.as_str() {
                "get" => QueueAction::Read(QueueReadAction::Get { addr, id }),
                "requeue" => QueueAction::Db(QueueDbAction::Requeue { addr, id }),
                _ => QueueAction::Db(QueueDbAction::Cancel { addr, id }),
            };
            Ok(a.finish(AgentAction::Queue(q)))
        }
        "edit" => {
            let mut a = CliArgs::parse(&ctx, rest, &[], &[], &[])?;
            if a.pos.len() != 3 {
                return Err("usage: spawn agent queue edit <addr> <id> <text>".to_string());
            }
            let (addr, id) = parse_addr_id(
                &a.pos[..2],
                "usage: spawn agent queue edit <addr> <id> <text>",
            )?;
            validate_queue_text(&a.pos[2], false)?;
            let text = a.pos.swap_remove(2);
            Ok(
                a.finish(AgentAction::Queue(QueueAction::Db(QueueDbAction::Edit {
                    addr,
                    id,
                    text,
                }))),
            )
        }
        v => parse_queue_mutations(v, &ctx, rest),
    }
}

fn parse_duration_ms(raw: &str) -> Result<u64, String> {
    if raw.is_empty() {
        return Err("duration must not be empty".to_string());
    }
    let (bytes, mut i, mut total) = (raw.as_bytes(), 0usize, 0u64);
    while i < bytes.len() {
        let ns = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == ns || i >= bytes.len() {
            return Err(format!(
                "invalid duration {raw:?}: expected units like 500ms, 5s, 2m, 1h"
            ));
        }
        let qty: u64 = raw[ns..i]
            .parse()
            .map_err(|_| format!("invalid duration number in {raw:?}"))?;
        let us = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let mult: u64 = match &raw[us..i] {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            u => {
                return Err(format!(
                    "invalid duration unit {u:?} in {raw:?}: expected ms, s, m, h, or d"
                ));
            }
        };
        total = qty
            .checked_mul(mult)
            .and_then(|s| total.checked_add(s))
            .ok_or_else(|| format!("duration {raw:?} overflows"))?;
    }
    if total == 0 {
        return Err(format!("duration {raw:?} must be at least 1ms"));
    }
    if total > MAX_WAIT_TIMEOUT_MS {
        return Err(format!(
            "duration {raw:?} exceeds maximum allowed {:?}",
            Duration::from_millis(MAX_WAIT_TIMEOUT_MS)
        ));
    }
    Ok(total)
}

fn format_ls_human(terminals: &[DiscoveredTerminal]) -> String {
    if terminals.is_empty() {
        return "no terminals found\n".to_string();
    }
    let mut out = String::new();
    for t in terminals {
        let origin = match &t.origin {
            TerminalOrigin::SpawnManaged { owner_session, .. } => {
                format!("managed({owner_session})")
            }
            TerminalOrigin::External {} => "external".to_string(),
        };
        let state = match &t.state {
            TerminalLiveState::Live { pid: Some(pid) } => format!("live(pid={pid})"),
            TerminalLiveState::Live { pid: None } => "live".to_string(),
            TerminalLiveState::Exited { .. } => "exited".to_string(),
        };
        let status = match t.agent_status {
            spawn_core::port::AgentStatus::Idle => "idle",
            spawn_core::port::AgentStatus::Working => "working",
            spawn_core::port::AgentStatus::Blocked => "blocked",
            spawn_core::port::AgentStatus::Unknown => "unknown",
        };
        let sess = t
            .session
            .as_ref()
            .map_or("-", |s| s.native_session_id.as_deref().unwrap_or(&s.path));
        let proc_col = t.telemetry.as_ref().map_or_else(
            || "proc=-\tdisc=-".to_string(),
            |tl| {
                format!(
                    "proc={}({}c,{}KiB,cmd={})\tdisc={}",
                    tl.process_count,
                    tl.child_count,
                    tl.total_rss_kib,
                    tl.active_command.as_deref().unwrap_or("-"),
                    tl.discovery_status.short_reason()
                )
            },
        );
        let _ = writeln!(
            out,
            "{}\t{origin}\t{state}\t{}\t{status}\tturn={}\tsession={sess}\t{proc_col}\t{}",
            t.address,
            t.agent.as_deref().unwrap_or("-"),
            t.turn,
            t.title
        );
    }
    out
}

fn format_health(h: &AgentHealth) -> String {
    match h {
        AgentHealth::Healthy {} => "healthy".to_string(),
        AgentHealth::Busy {} => "busy".to_string(),
        AgentHealth::Blocked { rule } => format!("blocked({rule})"),
        AgentHealth::Stalled { silent_ms } => format!("stalled({}s)", silent_ms / 1_000),
        AgentHealth::Erroring { error_count } => format!("erroring(errors={error_count})"),
        AgentHealth::Degraded { reason } => format!("degraded({reason})"),
        AgentHealth::Exited {} => "exited".to_string(),
    }
}

fn format_sources(sources: &BTreeSet<ObservabilitySource>) -> String {
    if sources.is_empty() {
        return "-".to_string();
    }
    sources
        .iter()
        .map(|s| match s {
            ObservabilitySource::HerdrPty => "pty",
            ObservabilitySource::NativeSession => "session",
            ObservabilitySource::SpawnControl => "control",
            ObservabilitySource::ProcTree => "proc",
            ObservabilitySource::Osc7501 => "osc",
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn format_events_human(r: &FusedEventsReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "address={} engine={} fidelity={:?} count={} truncated={} latest_key={} cursor_reset={}",
        r.address,
        r.engine.as_deref().unwrap_or("-"),
        r.fidelity,
        r.count,
        r.truncated,
        r.latest_key.as_deref().unwrap_or("-"),
        r.cursor_reset,
    );
    let s = &r.summary;
    let _ = writeln!(
        out,
        "health={} discovery={} sources={} turns={} tools={} tool_errs={} errs={} blocked={}",
        format_health(&s.health),
        s.discovery_status.short_reason(),
        format_sources(&s.sources_observed),
        s.turn_count,
        s.tool_call_count,
        s.tool_error_count,
        s.error_count,
        s.blocked_count,
    );
    if !s.in_flight_tools.is_empty() {
        let j = s
            .in_flight_tools
            .iter()
            .map(|t| format!("{}({})", t.tool_name, t.summary))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "in_flight: {j}");
    }
    if s.usage_totals != UsageTotals::default() {
        let u = &s.usage_totals;
        let _ = writeln!(
            out,
            "usage: model={} in={} out={} cache_read={} cache_write={}",
            u.last_model.as_deref().unwrap_or("-"),
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens
        );
    }
    if let Some(tr) = &r.process_tree {
        let _ = writeln!(
            out,
            "proc_tree: leader={} procs={} children={} rss_kib={} leaf={}",
            tr.leader_pid,
            tr.process_count,
            tr.child_count,
            tr.total_rss_kib,
            tr.active_leaf_command.as_deref().unwrap_or("-")
        );
    }
    if let Some(sess) = &r.session {
        let _ = writeln!(
            out,
            "session: path={} format={:?} method={:?} confidence={:?} id={}",
            sess.path,
            sess.format,
            sess.method,
            sess.confidence,
            sess.native_session_id.as_deref().unwrap_or("-")
        );
    }
    append_event_lines(&mut out, &r.events);
    out
}

fn append_event_lines(out: &mut String, events: &[FusedAgentEvent]) {
    for ev in events {
        let ts = ev
            .timestamp_ms
            .map_or_else(|| "-".to_string(), |v| v.to_string());
        let origins = ev
            .origins
            .iter()
            .map(|o| match o {
                EventOrigin::HerdrPty => "pty",
                EventOrigin::NativeSession => "session",
                EventOrigin::SpawnControl => "control",
            })
            .collect::<Vec<_>>()
            .join("+");
        let desc = match &ev.kind {
            FusedEventKind::SessionMeta {
                engine, cwd, model, ..
            } => format!(
                "session_meta engine={} model={} cwd={}",
                engine.as_deref().unwrap_or("-"),
                model.as_deref().unwrap_or("-"),
                cwd.as_deref().unwrap_or("-")
            ),
            FusedEventKind::TurnStarted { turn_id } => {
                format!("turn_started id={}", turn_id.as_deref().unwrap_or("-"))
            }
            FusedEventKind::TurnCompleted {
                turn_id,
                duration_ms,
                error,
            } => format!(
                "turn_completed id={} duration_ms={} error={}",
                turn_id.as_deref().unwrap_or("-"),
                duration_ms.map_or_else(|| "-".to_string(), |d| d.to_string()),
                error.as_deref().unwrap_or("-")
            ),
            FusedEventKind::UserInput { summary } => format!("user: {summary}"),
            FusedEventKind::Thinking { summary, .. } => format!("thinking: {summary}"),
            FusedEventKind::AssistantMessage { summary } => format!("assistant: {summary}"),
            FusedEventKind::ToolStarted {
                tool_name, summary, ..
            } => format!("tool_start({tool_name}): {summary}"),
            FusedEventKind::ToolCompleted {
                tool_name,
                ok,
                summary,
                ..
            } => format!("tool_done({tool_name}, ok={ok}): {summary}"),
            FusedEventKind::UsageRecorded {
                model,
                input_tokens,
                output_tokens,
                ..
            } => format!(
                "usage model={} in={input_tokens} out={output_tokens}",
                model.as_deref().unwrap_or("-")
            ),
            FusedEventKind::PromptBlocked {
                rule,
                choices_count,
            } => format!("prompt_blocked rule={rule} choices={choices_count}"),
            FusedEventKind::ProcessState { status, rule } => format!(
                "process_state status={status} rule={}",
                rule.as_deref().unwrap_or("-")
            ),
            FusedEventKind::ErrorObserved { message } => format!("error: {message}"),
        };
        let _ = writeln!(out, "{ts}\t[{origins}]\t{desc}");
    }
}

fn format_snapshot_human(snap: &TuiSnapshot) -> String {
    let mut out = String::new();
    let fidelity = match snap.fidelity() {
        SnapshotFidelity::StyledVt {
            alt_screen: true, ..
        } => "styled_vt(alt)",
        SnapshotFidelity::StyledVt {
            alt_screen: false, ..
        } => "styled_vt",
        SnapshotFidelity::PlainTextOnly { .. } => "plain_text_only",
    };
    let _ = writeln!(
        out,
        "address={} size={}x{} fidelity={} observable={} guard={} status={:?}",
        snap.address(),
        snap.cols(),
        snap.rows(),
        fidelity,
        snap.selection_observable(),
        snap.guard(),
        snap.agent_status(),
    );
    if !snap.choices().is_empty() {
        let _ = writeln!(out, "choices:");
        for c in snap.choices() {
            let mark = if c.selected { "*" } else { " " };
            let idx = c.index.map_or_else(|| "-".to_string(), |n| n.to_string());
            let _ = writeln!(out, "  [{mark}] {idx}: {}", c.label);
        }
    }
    for line in snap.plain_lines() {
        let _ = writeln!(out, "{line}");
    }
    out
}

fn format_outcome_human(addr: &str, outcome: &TuiActionOutcome) -> String {
    match outcome {
        TuiActionOutcome::TextSent {
            status,
            turn,
            started,
        } => format!(
            "sent {addr}: status={} turn={turn} started={}",
            status.as_deref().unwrap_or("-"),
            started.map_or_else(|| "-".to_string(), |v| v.to_string())
        ),
        TuiActionOutcome::KeysSent { status, turn } => format!(
            "keys {addr}: status={} turn={turn}",
            status.as_deref().unwrap_or("-")
        ),
        TuiActionOutcome::Interrupted(r) => format!(
            "interrupt {addr}: outcome={:?} key={}",
            r.outcome,
            r.key_sent.as_deref().unwrap_or("-")
        ),
        TuiActionOutcome::Waited(w) => {
            let reason = match &w.reason {
                WaitReason::Status {} => "status",
                WaitReason::Exit { .. } => "exit",
                WaitReason::Output {} => "output",
                WaitReason::Timeout {} => "timeout",
                WaitReason::NotStarted {} => "not_started",
                WaitReason::Children {} => "children",
                WaitReason::Message { .. } => "message",
                WaitReason::Other { raw, .. } => raw.as_str(),
            };
            format!(
                "wait {}: ended={} reason={reason} status={} turn={}",
                w.terminal,
                w.ended(),
                w.status.as_deref().unwrap_or("-"),
                w.turn
            )
        }
        TuiActionOutcome::RequestResponded {
            request_id,
            outcome,
        } => format!("respond {addr}: request_id={request_id} outcome={outcome}"),
    }
}

fn format_queue_item_human(item: &AgentQueueItem) -> String {
    let err = item
        .error
        .as_deref()
        .map_or_else(String::new, |m| format!(" error={m:?}"));
    format!(
        "#{} [{}] mode={} pos={} rev={} key={}{err} text={:?}",
        item.id,
        item.status,
        item.mode,
        item.position,
        item.revision,
        item.idempotency_key,
        item.text
    )
}

fn format_queue_list_human(list: &AgentQueueList) -> String {
    let mut out = format!(
        "terminal={} count={} queued={}\n",
        list.address, list.count, list.queued_count
    );
    for item in &list.items {
        let _ = writeln!(out, "  {}", format_queue_item_human(item));
    }
    out
}

fn format_dispatch_outcome_human(o: &AgentQueueDispatchOutcome) -> String {
    format!(
        "dispatched={} replayed={} {}",
        o.dispatched,
        o.replayed,
        format_queue_item_human(&o.item)
    )
}

fn format_drain_outcome_human(o: &AgentQueueDrainOutcome) -> String {
    let r = o.reason.as_deref().unwrap_or("-");
    match &o.item {
        Some(item) => format!(
            "drained={} reason={r} {}",
            o.drained,
            format_queue_item_human(item)
        ),
        None => format!("drained={} reason={r}", o.drained),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn addr(raw: &str) -> TerminalAddress {
        TerminalAddress::parse(raw).expect("addr")
    }

    #[test]
    fn parses_core_agent_subcommands_matrix() {
        let p = |argv: &[&str]| parse_args(&vecs(argv)).unwrap();
        let ls = p(&["ls", "--all", "--socket", "/tmp/a.sock", "--json"]);
        assert_eq!(
            (ls.format, ls.socket, ls.action),
            (
                OutputFormat::Json,
                SocketArg::Explicit(PathBuf::from("/tmp/a.sock")),
                AgentAction::Ls { all: true }
            )
        );
        assert_eq!(
            p(&["snapshot", "n252/t3"]).action,
            AgentAction::Snapshot {
                addr: addr("n252/t3")
            }
        );
        let g = ScreenGuard::from_raw(0xabcd);
        assert!(matches!(
            p(&["send", "t1", "hi", "--if-guard", &g.to_string(), "--json"]).action,
            AgentAction::Send { policy: SendPolicy::OnlyIf { expected_guard, .. }, .. } if expected_guard == g
        ));
        assert!(matches!(
            p(&["send", "t1", "--mode=interrupt", "--key", "k", "--force"]).action,
            AgentAction::Send {
                queue_mode: Some(AgentQueueMode::Interrupt),
                force: true,
                ..
            }
        ));
        assert!(matches!(
            p(&["send", "t1", "--force", "--", "-dash"]).action,
            AgentAction::Send { text, force: true, .. } if text == "-dash"
        ));
        assert!(matches!(
            p(&["keys", "t1", "down", "enter", "--if-guard", "0x42"]).action,
            AgentAction::Keys {
                expected_guard: Some(_),
                ..
            }
        ));
        assert_eq!(
            p(&["interrupt", "t1", "--timeout=1500ms"]).action,
            AgentAction::Interrupt {
                addr: addr("t1"),
                timeout_ms: Some(1500)
            }
        );
        assert_eq!(
            p(&[
                "wait",
                "t1",
                "--timeout",
                "1m30s",
                "--after-turn",
                "7",
                "--output",
                "DONE"
            ])
            .action,
            AgentAction::Wait {
                addr: addr("t1"),
                timeout_ms: 90_000,
                after_turn: Some(7),
                output_contains: Some("DONE".into())
            }
        );
        assert_eq!(
            p(&[
                "events",
                "t1",
                "--after-key",
                "tool:c:s",
                "--follow",
                "--interval",
                "500ms",
                "--persist"
            ])
            .action,
            AgentAction::Events {
                addr: addr("t1"),
                limit: DEFAULT_FUSED_EVENT_LIMIT,
                after_key: Some("tool:c:s".into()),
                follow: true,
                interval_ms: 500,
                persist: true
            }
        );
    }

    #[test]
    fn parses_queue_subcommands_and_rejects_invalid_flags_matrix() {
        let parsed = |argv: &[&str]| parse_args(&vecs(argv)).unwrap().action;
        assert!(matches!(
            parsed(&["queue", "list", "t1", "--all", "--limit", "50"]),
            AgentAction::Queue(QueueAction::Read(QueueReadAction::List {
                all: true,
                limit: 50,
                ..
            }))
        ));
        assert!(matches!(
            parsed(&["queue", "get", "t1", "42"]),
            AgentAction::Queue(QueueAction::Read(QueueReadAction::Get { id: 42, .. }))
        ));
        assert!(matches!(
            parsed(&["queue", "add", "t1", "next", "--key", "q-1"]),
            AgentAction::Queue(QueueAction::Live(QueueLiveAction::Add {
                mode: AgentQueueMode::Queue,
                ..
            }))
        ));
        assert!(matches!(
            parsed(&["queue", "edit", "t1", "42", "upd"]),
            AgentAction::Queue(QueueAction::Db(QueueDbAction::Edit { id: 42, .. }))
        ));
        assert!(matches!(
            parsed(&["queue", "reorder", "t1", "42", "--before", "10"]),
            AgentAction::Queue(QueueAction::Db(QueueDbAction::Reorder {
                before_id: Some(10),
                ..
            }))
        ));
        assert!(matches!(
            parsed(&["queue", "promote", "t1", "42", "--if-guard", "0x5"]),
            AgentAction::Queue(QueueAction::Live(QueueLiveAction::Promote {
                expected_guard: Some(_),
                ..
            }))
        ));
        assert!(matches!(
            parsed(&["queue", "requeue", "t1", "42"]),
            AgentAction::Queue(QueueAction::Db(QueueDbAction::Requeue { id: 42, .. }))
        ));
        assert!(matches!(
            parsed(&["queue", "cancel", "t1", "42"]),
            AgentAction::Queue(QueueAction::Db(QueueDbAction::Cancel { id: 42, .. }))
        ));
        assert!(matches!(
            parsed(&["queue", "drain", "t1", "--force"]),
            AgentAction::Queue(QueueAction::Live(QueueLiveAction::Drain {
                force: true,
                ..
            }))
        ));
        for bad in [
            &[][..],
            &["bogus"],
            &["snapshot", "a/b/c"],
            &["snapshot", ".."],
            &["events", "t1", "--limit", "0"],
            &["events", "t1", "--limit", "1001"],
            &["events", "t1", "--persist", "--limit", "201"],
            &["events", "t1", "--interval", "500ms"],
            &["send", "t1", "hi", "--if-guard", "0x1", "--force"],
            &["send", "t1", ""],
            &["send", "t1", "--mode", "queue"],
            &["keys", "t1", "invalid_chord_name"],
            &["wait", "t1", "--timeout", "0s"],
            &["queue", "unknown"],
            &["queue", "reorder", "t1", "5", "--before", "5"],
            &["queue", "edit", "t1", "5", "   "],
            &[
                "queue",
                "promote",
                "t1",
                "5",
                "--if-guard",
                "0x1",
                "--force",
            ],
        ] {
            assert!(parse_args(&vecs(bad)).is_err(), "must reject {bad:?}");
        }
    }

    fn sample_fused_report() -> spawn_core::agent_events::FusedEventsReport {
        use spawn_core::agent_events::*;
        use std::collections::BTreeSet;
        FusedEventsReport {
            address: "t1".into(),
            engine: Some("claude".into()),
            session: Some(SessionAttachment {
                path: "/tmp/s1.jsonl".into(),
                format: SessionFileFormat::ClaudeJsonl,
                method: SessionDiscoveryMethod::ProcessOpenFd,
                confidence: DiscoveryConfidence::ExactFd,
                native_session_id: Some("sid-1".into()),
                cwd: Some("/repo".into()),
            }),
            fidelity: EventFidelity::SessionEnriched,
            summary: AgentObservabilitySummary {
                health: AgentHealth::Busy {},
                discovery_status: SessionDiscoveryStatus::Attached {
                    method: SessionDiscoveryMethod::ProcessOpenFd,
                    confidence: DiscoveryConfidence::ExactFd,
                },
                sources_observed: BTreeSet::from([
                    ObservabilitySource::NativeSession,
                    ObservabilitySource::HerdrPty,
                ]),
                turn_count: 1,
                tool_call_count: 1,
                tool_error_count: 0,
                error_count: 0,
                blocked_count: 0,
                in_flight_tools: vec![InFlightTool {
                    tool_call_id: Some("t1".into()),
                    tool_name: "Bash".into(),
                    summary: "cargo test".into(),
                    started_at_ms: Some(1),
                }],
                usage_totals: UsageTotals {
                    last_model: Some("claude-sonnet".into()),
                    input_tokens: 1200,
                    output_tokens: 400,
                    cache_read_tokens: 50,
                    cache_write_tokens: 10,
                },
                first_event_at_ms: Some(1),
                last_event_at_ms: Some(1),
                last_tool_name: Some("Bash".into()),
                last_error: None,
            },
            process_tree: Some(ProcessTreeTelemetry {
                leader_pid: 4242,
                process_count: 2,
                child_count: 1,
                total_rss_kib: 12_288,
                active_leaf_command: Some("cargo test".into()),
                processes: vec![],
            }),
            latest_key: Some("tool:t1:started".into()),
            cursor_reset: false,
            count: 1,
            truncated: false,
            events: vec![FusedAgentEvent {
                canonical_key: "tool:t1:started".into(),
                timestamp_ms: Some(1),
                fidelity: EventFidelity::SessionEnriched,
                origins: BTreeSet::from([EventOrigin::NativeSession, EventOrigin::HerdrPty]),
                kind: FusedEventKind::ToolStarted {
                    tool_call_id: Some("t1".into()),
                    tool_name: "Bash".into(),
                    summary: "cargo test".into(),
                },
                session_id: Some("sid-1".into()),
                terminal_address: Some("t1".into()),
            }],
        }
    }

    #[test]
    fn human_formatting_and_follow_dedup_matrix() {
        use spawn_core::agent_events::FusedEventsReport;
        use spawn_core::agent_queue::AgentQueueStatus;

        let report = sample_fused_report();
        let rendered = format_events_human(&report);
        assert!(
            rendered.contains("address=t1 engine=claude fidelity=SessionEnriched")
                && rendered.contains("proc_tree: leader=4242")
                && rendered.contains("[pty+session]\ttool_start(Bash): cargo test")
        );

        let screen_only = FusedEventsReport {
            latest_key: None,
            ..report.clone()
        };
        let mut keys = None;
        assert_eq!(
            filter_follow_report(screen_only.clone(), &mut keys, true, true)
                .events
                .len(),
            1
        );
        assert!(
            filter_follow_report(screen_only, &mut keys, false, true)
                .events
                .is_empty()
        );
        assert_eq!(
            filter_follow_report(report, &mut keys, false, true)
                .events
                .len(),
            1
        );
        assert!(keys.is_none());

        let item = AgentQueueItem {
            id: 7,
            terminal_address: "t1".into(),
            agent_id: "a1".into(),
            session_id: "s1".into(),
            managed_session_id: None,
            idempotency_key: "k-7".into(),
            mode: AgentQueueMode::Queue,
            text: "check".into(),
            position: 1024,
            status: AgentQueueStatus::Queued,
            principal: "owner".into(),
            revision: 1,
            error: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            claimed_at_ms: None,
            lease_ms: 60_000,
            delivered_at_ms: None,
        };
        assert!(
            format_queue_list_human(&AgentQueueList {
                address: "t1".into(),
                count: 1,
                queued_count: 1,
                items: vec![item.clone()]
            })
            .contains("#7 [queued] mode=queue")
        );
        assert_eq!(
            format_drain_outcome_human(&AgentQueueDrainOutcome {
                drained: false,
                reason: Some("agent_busy".into()),
                item: None,
                delivery: None
            }),
            "drained=false reason=agent_busy"
        );
        assert!(
            format_dispatch_outcome_human(&AgentQueueDispatchOutcome {
                item,
                replayed: true,
                dispatched: false,
                delivery: None,
                interrupt: None
            })
            .contains("dispatched=false replayed=true #7")
        );
    }
}
