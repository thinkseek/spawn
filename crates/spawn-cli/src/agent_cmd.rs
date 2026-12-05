//! `spawn agent`: zero-invasion global Herdr terminal discovery, snapshot, and
//! guard-checked TUI control CLI (Wave-AR AR-2).
//!
//! Uses closed Sum/Product ADTs over `spawn_core::tui` and
//! `spawn_host::herdr_global`: illegal flag combinations (`--if-guard` paired
//! with `--force`), invalid chords, malformed guards, and unobservable
//! `PlainTextOnly` screens all fail closed before mutating any terminal.

use std::fmt::Write as _;
use std::path::PathBuf;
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
    AgentCarrier, AgentControlMode, DiscoveredTerminal, KeyChord, KeyChordSequence, ScreenGuard,
    SendPolicy, SnapshotFidelity, TerminalAddress, TerminalLiveState, TerminalOrigin, TuiAction,
    TuiActionOutcome, TuiSnapshot, WaitReason,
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

/// Usage lines printed by `spawn agent --help` and echoed verbatim in `main::MORE_USAGE`.
pub(crate) const USAGE: &str = agent_usage_body!("usage: ");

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
    fn explicit_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::Auto => None,
            Self::Explicit(path) => Some(path.as_path()),
        }
    }

    fn resolve_typed(&self) -> Result<SocketScope, GlobalHerdrError> {
        SocketScope::resolve(self.explicit_path(), &crate::config::herdr_discovery_env())
    }

    fn resolve(&self) -> Result<SocketScope, String> {
        self.resolve_typed().map_err(|err| err.to_string())
    }
}

const fn can_fallback_to_gateway(kind: GlobalErrorKind) -> bool {
    matches!(
        kind,
        GlobalErrorKind::NotFound | GlobalErrorKind::Unavailable
    )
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

/// Entrypoint for `spawn agent ...`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let parsed = parse_args(rest)?;
    match parsed.action {
        AgentAction::Ls { all } => run_ls_command(&parsed.socket, all, parsed.format),
        AgentAction::Snapshot { addr } => {
            run_snapshot_command(&parsed.socket, &addr, parsed.format)
        }
        AgentAction::Events {
            addr,
            limit,
            after_key,
            follow,
            interval_ms,
            persist,
        } => run_events_command(
            &parsed.socket,
            parsed.format,
            &EventsRequest {
                addr: &addr,
                limit,
                after_key: after_key.as_deref(),
                follow,
                interval_ms,
                persist,
            },
        ),
        AgentAction::Send {
            addr,
            text,
            policy,
            queue_mode,
            key,
            expected_guard,
            force,
        } => run_send_command(
            &parsed.socket,
            parsed.format,
            SendArgs {
                addr,
                text,
                policy,
                queue_mode,
                key,
                expected_guard,
                force,
            },
        ),
        AgentAction::Keys {
            addr,
            keys,
            expected_guard,
        } => {
            let action = TuiAction::SendKeys {
                keys,
                expected_guard,
            };
            run_execute_command(&parsed.socket, addr.as_str(), &action, parsed.format)
        }
        AgentAction::Interrupt { addr, timeout_ms } => {
            let action = TuiAction::Interrupt { timeout_ms };
            run_execute_command(&parsed.socket, addr.as_str(), &action, parsed.format)
        }
        AgentAction::Wait {
            addr,
            timeout_ms,
            after_turn,
            output_contains,
        } => {
            let action = TuiAction::WaitSettled {
                after_turn,
                output_contains,
                timeout_ms,
            };
            run_execute_command(&parsed.socket, addr.as_str(), &action, parsed.format)
        }
        AgentAction::Queue(action) => run_queue_command(&parsed.socket, parsed.format, action),
    }
}

fn configured_gateway_bridge(socket: &SocketArg) -> Result<Option<GatewayBridgeClient>, String> {
    if matches!(socket, SocketArg::Explicit(_)) {
        return Ok(None);
    }
    crate::config::gateway_admin_bridge_config()?
        .map(GatewayBridgeClient::from_config)
        .transpose()
}

fn list_terminals_with_bridge(
    socket: &SocketArg,
    all: bool,
    bridge: Option<&GatewayBridgeClient>,
) -> Result<Vec<DiscoveredTerminal>, String> {
    let local_res = socket.resolve().and_then(|scope| {
        HerdrGlobalClient::discover_in_scope(&scope, all, DiscoveryScope::All)
            .map_err(|err| err.to_string())
    });
    let Some(bridge) = bridge else {
        return local_res;
    };
    let remote_res = bridge
        .list_terminals(all, DiscoveryScope::All)
        .map_err(|(status, msg)| format!("gateway bridge error ({status}): {msg}"));
    match (local_res, remote_res) {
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
            Ok(local)
        }
        (Ok(local), Err(err)) => {
            eprintln!("agent ls: remote gateway bridge failed: {err}");
            Ok(local)
        }
        (Err(_), Ok(remote)) => Ok(remote),
        (Err(local_err), Err(_)) => Err(local_err),
    }
}

fn run_ls_command(socket: &SocketArg, all: bool, format: OutputFormat) -> Result<i32, String> {
    let bridge = configured_gateway_bridge(socket)?;
    let terminals = list_terminals_with_bridge(socket, all, bridge.as_ref())?;
    match format {
        OutputFormat::Json => {
            let payload = json!({ "agents": terminals, "count": terminals.len() });
            print_pretty_json(&payload)?;
        }
        OutputFormat::Human => print!("{}", format_ls_human(&terminals)),
    }
    Ok(0)
}

fn snapshot_with_scope_and_bridge(
    scope_res: Result<SocketScope, GlobalHerdrError>,
    addr: &TerminalAddress,
    bridge: Option<&GatewayBridgeClient>,
) -> Result<TuiSnapshot, String> {
    let local_err = match scope_res.and_then(|scope| {
        let client = HerdrGlobalClient::client_for_address(&scope, addr.as_str())?;
        client.snapshot(addr.as_str())
    }) {
        Ok(snap) => return Ok(snap),
        Err(err) => err,
    };
    if !can_fallback_to_gateway(local_err.kind) {
        return Err(local_err.to_string());
    }
    if let Some(bridge) = bridge
        && let Some((node, local)) = GatewayBridgeClient::split_remote_address(addr.as_str())
    {
        return bridge
            .snapshot(node, local, DiscoveryScope::All)
            .map_err(|(status, msg)| format!("gateway bridge error ({status}): {msg}"));
    }
    Err(local_err.to_string())
}

fn snapshot_with_bridge(
    socket: &SocketArg,
    addr: &TerminalAddress,
    bridge: Option<&GatewayBridgeClient>,
) -> Result<TuiSnapshot, String> {
    snapshot_with_scope_and_bridge(socket.resolve_typed(), addr, bridge)
}

fn run_snapshot_command(
    socket: &SocketArg,
    addr: &TerminalAddress,
    format: OutputFormat,
) -> Result<i32, String> {
    let bridge = configured_gateway_bridge(socket)?;
    let snap = snapshot_with_bridge(socket, addr, bridge.as_ref())?;
    match format {
        OutputFormat::Json => print_pretty_json(&snap)?,
        OutputFormat::Human => print!("{}", format_snapshot_human(&snap)),
    }
    Ok(0)
}

struct SendArgs {
    addr: TerminalAddress,
    text: String,
    policy: SendPolicy,
    queue_mode: Option<AgentQueueMode>,
    key: Option<String>,
    expected_guard: Option<ScreenGuard>,
    force: bool,
}

fn run_send_command(
    socket: &SocketArg,
    format: OutputFormat,
    args: SendArgs,
) -> Result<i32, String> {
    if args.queue_mode.is_none() && args.key.is_none() {
        let action = TuiAction::SendText {
            text: args.text,
            policy: args.policy,
            wait_timeout_ms: None,
        };
        return run_execute_command(socket, args.addr.as_str(), &action, format);
    }
    let store = crate::config::open_store()?;
    let key = match args.key {
        Some(key) => key,
        None => crate::commands::queue::generate_idempotency_key("agent")?
            .as_str()
            .to_string(),
    };
    let req = AgentQueueDispatchRequest {
        mode: args.queue_mode.unwrap_or(AgentQueueMode::Auto),
        text: (!args.text.is_empty()).then_some(args.text),
        key: Some(key.clone()),
        expected_guard: args.expected_guard,
        force: args.force,
    };
    run_dispatch_with_store(&store, socket, &args.addr, &req, &key, format)
}

fn run_dispatch_with_store(
    store: &PostgresStore,
    socket: &SocketArg,
    addr: &TerminalAddress,
    req: &AgentQueueDispatchRequest,
    key: &str,
    format: OutputFormat,
) -> Result<i32, String> {
    let env = crate::config::herdr_discovery_env();
    let bridge = configured_gateway_bridge(socket)?;
    let target = QueueHerdrTarget {
        address: addr,
        agent_socket: socket.explicit_path(),
        discovery_env: &env,
        gateway_bridge: bridge.as_ref(),
    };
    let (_, outcome) = dispatch_queue(QueueStoreAccess::Direct(store), target, req, key, "owner")
        .map_err(|(_, msg)| msg)?;
    print_dispatch_outcome(format, &outcome)
}

fn print_pretty_json(value: &impl serde::Serialize) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).map_err(|err| err.to_string())?
    );
    Ok(())
}

fn print_dispatch_outcome(
    format: OutputFormat,
    outcome: &AgentQueueDispatchOutcome,
) -> Result<i32, String> {
    match format {
        OutputFormat::Json => print_pretty_json(outcome)?,
        OutputFormat::Human => println!("{}", format_dispatch_outcome_human(outcome)),
    }
    Ok(0)
}

fn run_queue_command(
    socket: &SocketArg,
    format: OutputFormat,
    action: QueueAction,
) -> Result<i32, String> {
    let store = crate::config::open_store()?;
    match action {
        QueueAction::Read(read) => run_queue_read(&store, format, read),
        QueueAction::Db(db) => run_queue_db_mutation(&store, format, db),
        QueueAction::Live(live) => run_queue_live_mutation(&store, socket, format, live),
    }
}

fn run_queue_read(
    store: &PostgresStore,
    format: OutputFormat,
    action: QueueReadAction,
) -> Result<i32, String> {
    match action {
        QueueReadAction::List { addr, all, limit } => {
            let list = store
                .list_agent_queue(&addr, all, limit)
                .map_err(|err| err.to_string())?;
            match format {
                OutputFormat::Json => print_pretty_json(&list)?,
                OutputFormat::Human => print!("{}", format_queue_list_human(&list)),
            }
            Ok(0)
        }
        QueueReadAction::Get { addr, id } => {
            let item = store
                .get_agent_queue_item(&addr, id)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| format!("queue item {id} not found on terminal {addr}"))?;
            match format {
                OutputFormat::Json => print_pretty_json(&item)?,
                OutputFormat::Human => println!("{}", format_queue_item_human(&item)),
            }
            Ok(0)
        }
    }
}

fn run_queue_db_mutation(
    store: &PostgresStore,
    format: OutputFormat,
    action: QueueDbAction,
) -> Result<i32, String> {
    match action {
        QueueDbAction::Edit { addr, id, text } => {
            let item = store
                .agent_queue_edit(&addr, id, &text)
                .map_err(|err| err.to_string())?;
            match format {
                OutputFormat::Json => print_pretty_json(&json!({ "item": item }))?,
                OutputFormat::Human => println!("{}", format_queue_item_human(&item)),
            }
            Ok(0)
        }
        QueueDbAction::Reorder {
            addr,
            id,
            before_id,
        } => {
            let (item, items) = store
                .agent_queue_reorder(&addr, id, before_id)
                .map_err(|err| err.to_string())?;
            match format {
                OutputFormat::Json => {
                    print_pretty_json(&json!({ "item": item, "items": items }))?;
                }
                OutputFormat::Human => {
                    println!("reordered item #{} ({} queued):", item.id, items.len());
                    for entry in &items {
                        println!("  {}", format_queue_item_human(entry));
                    }
                }
            }
            Ok(0)
        }
        QueueDbAction::Requeue { addr, id } => {
            let item = store
                .agent_queue_requeue(&addr, id)
                .map_err(|err| err.to_string())?;
            match format {
                OutputFormat::Json => print_pretty_json(&json!({ "item": item }))?,
                OutputFormat::Human => println!("{}", format_queue_item_human(&item)),
            }
            Ok(0)
        }
        QueueDbAction::Cancel { addr, id } => {
            let item = store
                .agent_queue_cancel(&addr, id)
                .map_err(|err| err.to_string())?;
            match format {
                OutputFormat::Json => print_pretty_json(&json!({ "item": item }))?,
                OutputFormat::Human => println!("{}", format_queue_item_human(&item)),
            }
            Ok(0)
        }
    }
}

fn run_queue_live_mutation(
    store: &PostgresStore,
    socket: &SocketArg,
    format: OutputFormat,
    action: QueueLiveAction,
) -> Result<i32, String> {
    let env = crate::config::herdr_discovery_env();
    let bridge = configured_gateway_bridge(socket)?;
    let target_for = |addr| QueueHerdrTarget {
        address: addr,
        agent_socket: socket.explicit_path(),
        discovery_env: &env,
        gateway_bridge: bridge.as_ref(),
    };
    match action {
        QueueLiveAction::Add {
            addr,
            mode,
            text,
            key,
            expected_guard,
            force,
        } => {
            let resolved_key = match key {
                Some(key) => key,
                None => crate::commands::queue::generate_idempotency_key("agent")?
                    .as_str()
                    .to_string(),
            };
            let req = AgentQueueDispatchRequest {
                mode,
                text: (!text.is_empty()).then_some(text),
                key: Some(resolved_key.clone()),
                expected_guard,
                force,
            };
            run_dispatch_with_store(store, socket, &addr, &req, &resolved_key, format)
        }
        QueueLiveAction::Promote {
            addr,
            id,
            expected_guard,
            force,
        } => {
            let outcome = promote_queue_item(
                QueueStoreAccess::Direct(store),
                target_for(&addr),
                id,
                &AgentQueuePromoteRequest {
                    expected_guard,
                    force,
                },
            )
            .map_err(|(_, msg)| msg)?;
            print_dispatch_outcome(format, &outcome)
        }
        QueueLiveAction::Drain {
            addr,
            expected_guard,
            force,
        } => {
            let outcome = drain_queue(
                QueueStoreAccess::Direct(store),
                target_for(&addr),
                &AgentQueueDrainRequest {
                    expected_guard,
                    force,
                },
            )
            .map_err(|(_, msg)| msg)?;
            match format {
                OutputFormat::Json => print_pretty_json(&outcome)?,
                OutputFormat::Human => println!("{}", format_drain_outcome_human(&outcome)),
            }
            Ok(0)
        }
    }
}

fn execute_action_with_scope_and_bridge(
    scope_res: Result<SocketScope, GlobalHerdrError>,
    addr: &str,
    action: &TuiAction,
    bridge: Option<&GatewayBridgeClient>,
) -> Result<TuiActionOutcome, String> {
    let local_err = match scope_res.and_then(|scope| {
        let client = HerdrGlobalClient::client_for_address(&scope, addr)?;
        if client.probe_address(addr)? {
            return Ok(Some(
                client.execute(addr, action).map_err(|err| err.to_string()),
            ));
        }
        Ok(None)
    }) {
        Ok(Some(outcome)) => return outcome,
        Ok(None) => GlobalHerdrError::new(
            GlobalErrorKind::NotFound,
            format!("terminal {addr} not found on local herdr socket"),
        ),
        Err(err) => err,
    };
    if !can_fallback_to_gateway(local_err.kind) {
        return Err(local_err.to_string());
    }
    if let Some(bridge) = bridge
        && let Some((node, local)) = GatewayBridgeClient::split_remote_address(addr)
    {
        return bridge
            .execute(node, local, action)
            .map_err(|(status, msg)| format!("gateway bridge error ({status}): {msg}"));
    }
    Err(local_err.to_string())
}

fn execute_action_with_bridge(
    socket: &SocketArg,
    addr: &str,
    action: &TuiAction,
    bridge: Option<&GatewayBridgeClient>,
) -> Result<TuiActionOutcome, String> {
    execute_action_with_scope_and_bridge(socket.resolve_typed(), addr, action, bridge)
}

fn run_execute_command(
    socket: &SocketArg,
    addr: &str,
    action: &TuiAction,
    format: OutputFormat,
) -> Result<i32, String> {
    let bridge = configured_gateway_bridge(socket)?;
    let outcome = execute_action_with_bridge(socket, addr, action, bridge.as_ref())?;
    match format {
        OutputFormat::Json => print_pretty_json(&outcome)?,
        OutputFormat::Human => println!("{}", format_outcome_human(addr, &outcome)),
    }
    Ok(0)
}

fn parse_args(rest: &[String]) -> Result<ParsedAgentCommand, String> {
    let Some((verb, tail)) = rest.split_first() else {
        return Err(format!("agent subcommand required\n{USAGE}"));
    };
    match verb.as_str() {
        "ls" => parse_ls(tail),
        "snapshot" => parse_snapshot(tail),
        "events" => parse_events(tail),
        "send" => parse_send(tail),
        "keys" => parse_keys(tail),
        "interrupt" => parse_interrupt(tail),
        "wait" => parse_wait(tail),
        "queue" => parse_queue(tail),
        other => Err(format!("unknown agent subcommand {other:?}\n{USAGE}")),
    }
}

struct CommonState {
    socket: SocketArg,
    format: OutputFormat,
}

impl CommonState {
    fn new() -> Self {
        Self {
            socket: SocketArg::Auto,
            format: OutputFormat::Human,
        }
    }

    fn set_socket(&mut self, value: String) -> Result<(), String> {
        if !matches!(self.socket, SocketArg::Auto) {
            return Err("duplicate --socket flag".to_string());
        }
        if value.trim().is_empty() {
            return Err("--socket requires a non-empty path".to_string());
        }
        self.socket = SocketArg::Explicit(PathBuf::from(value));
        Ok(())
    }

    fn set_json(&mut self) {
        self.format = OutputFormat::Json;
    }
}

fn take_flag_value(
    flag: &str,
    inline: Option<&str>,
    iter: &mut std::iter::Peekable<std::slice::Iter<'_, String>>,
) -> Result<String, String> {
    if let Some(val) = inline {
        if val.is_empty() {
            return Err(format!("{flag} requires a value"));
        }
        return Ok(val.to_string());
    }
    let Some(next) = iter.next() else {
        return Err(format!("{flag} requires a value"));
    };
    Ok(next.clone())
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((name, val)) => (name, Some(val)),
        None => (arg, None),
    }
}

fn parse_ls(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut all = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        let (flag, inline) = split_flag(arg);
        match flag {
            "--all" if inline.is_none() => all = true,
            "--json" if inline.is_none() => common.set_json(),
            "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
            "--" if inline.is_none() => {
                if let Some(extra) = iter.next() {
                    return Err(format!("unexpected positional argument {extra:?} for ls"));
                }
                break;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown flag {arg:?} for `spawn agent ls`"));
            }
            other => {
                return Err(format!(
                    "unexpected positional argument {other:?} for `spawn agent ls`"
                ));
            }
        }
    }
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Ls { all },
    })
}

fn parse_snapshot(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut addr: Option<TerminalAddress> = None;
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                _ => {
                    return Err(format!("unknown flag {arg:?} for `spawn agent snapshot`"));
                }
            }
            continue;
        }
        if addr.is_some() {
            return Err(format!(
                "unexpected extra argument {arg:?} for `spawn agent snapshot`"
            ));
        }
        addr = Some(TerminalAddress::parse(arg)?);
    }
    let addr = addr.ok_or_else(|| "usage: spawn agent snapshot <addr>".to_string())?;
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Snapshot { addr },
    })
}

fn parse_events_limit(raw: &str) -> Result<usize, String> {
    let n = raw.trim().parse::<usize>().map_err(|_| {
        format!("invalid --limit {raw:?}: expected integer between 1 and {MAX_EVENTS_LIMIT}")
    })?;
    if !(1..=MAX_EVENTS_LIMIT).contains(&n) {
        return Err(format!(
            "--limit {n} out of range (expected 1..={MAX_EVENTS_LIMIT})"
        ));
    }
    Ok(n)
}

struct EventsRequest<'a> {
    addr: &'a TerminalAddress,
    limit: usize,
    after_key: Option<&'a str>,
    follow: bool,
    interval_ms: u64,
    persist: bool,
}

enum EventsSource<'a> {
    Local(HerdrGlobalClient),
    Remote {
        bridge: &'a GatewayBridgeClient,
        node: String,
        local: String,
    },
}

impl EventsSource<'_> {
    fn terminal_origin(&self, addr: &str) -> Result<spawn_core::tui::TerminalOrigin, String> {
        match self {
            Self::Local(client) => client
                .terminal_origin_scoped(addr, DiscoveryScope::All)
                .map_err(|err| err.to_string()),
            Self::Remote {
                bridge,
                node,
                local,
            } => bridge
                .terminal_origin(node, local, DiscoveryScope::All)
                .map_err(|(status, msg)| format!("gateway bridge error ({status}): {msg}")),
        }
    }

    fn events_since(
        &self,
        addr: &str,
        limit: usize,
        after_key: Option<&str>,
    ) -> Result<FusedEventsReport, String> {
        match self {
            Self::Local(client) => client
                .events_scoped_since(addr, DiscoveryScope::All, limit, after_key)
                .map_err(|err| err.to_string()),
            Self::Remote {
                bridge,
                node,
                local,
            } => bridge
                .events(node, local, DiscoveryScope::All, limit, after_key)
                .map_err(|(status, msg)| format!("gateway bridge error ({status}): {msg}")),
        }
    }
}

fn resolve_events_source_with_scope<'a>(
    scope_res: Result<SocketScope, GlobalHerdrError>,
    addr: &str,
    bridge: Option<&'a GatewayBridgeClient>,
) -> Result<EventsSource<'a>, String> {
    let local_err = match scope_res.and_then(|scope| {
        let client = HerdrGlobalClient::client_for_address(&scope, addr)?;
        client.terminal_origin_scoped(addr, DiscoveryScope::All)?;
        Ok(client)
    }) {
        Ok(client) => return Ok(EventsSource::Local(client)),
        Err(err) => err,
    };
    if !can_fallback_to_gateway(local_err.kind) {
        return Err(local_err.to_string());
    }
    if let Some(bridge) = bridge
        && let Some((node, local)) = GatewayBridgeClient::split_remote_address(addr)
    {
        return Ok(EventsSource::Remote {
            bridge,
            node: node.to_string(),
            local: local.to_string(),
        });
    }
    Err(local_err.to_string())
}

fn resolve_events_source<'a>(
    socket: &SocketArg,
    addr: &str,
    bridge: Option<&'a GatewayBridgeClient>,
) -> Result<EventsSource<'a>, String> {
    resolve_events_source_with_scope(socket.resolve_typed(), addr, bridge)
}

fn run_events_command(
    socket: &SocketArg,
    format: OutputFormat,
    req: &EventsRequest<'_>,
) -> Result<i32, String> {
    let bridge = configured_gateway_bridge(socket)?;
    let source = resolve_events_source(socket, req.addr.as_str(), bridge.as_ref())?;
    let ledger = if req.persist {
        let store = crate::config::open_store()?;
        let origin = source.terminal_origin(req.addr.as_str())?;
        let identity = resolve_terminal_ledger_identity(req.addr, &origin);
        Some((store, identity))
    } else {
        None
    };

    if !req.follow {
        let report = source.events_since(req.addr.as_str(), req.limit, req.after_key)?;
        if let Some((store, identity)) = ledger {
            let batch = build_ledger_batch(&report, req.addr, req.limit);
            let summary = store
                .agent_events_ingest(
                    req.addr,
                    &identity,
                    report.fidelity,
                    report.latest_key.clone(),
                    &batch,
                )
                .map_err(|err| err.to_string())?;
            match format {
                OutputFormat::Json => print_pretty_json(&json!({
                    "report": report,
                    "ledger": summary,
                }))?,
                OutputFormat::Human => {
                    print!("{}", format_events_human(&report));
                    println!(
                        "ledger: session={} inserted={} deduplicated={}",
                        summary.session_id, summary.inserted, summary.deduplicated
                    );
                }
            }
            return Ok(0);
        }
        match format {
            OutputFormat::Json => print_pretty_json(&report)?,
            OutputFormat::Human => print!("{}", format_events_human(&report)),
        }
        return Ok(0);
    }

    run_events_follow(&source, format, req, ledger.as_ref())
}

fn run_events_follow(
    source: &EventsSource<'_>,
    format: OutputFormat,
    req: &EventsRequest<'_>,
    ledger: Option<&(PostgresStore, spawn_core::agent_queue::AgentLedgerIdentity)>,
) -> Result<i32, String> {
    use std::io::Write as _;

    let mut cursor: Option<String> = req.after_key.map(str::to_string);
    let mut last_screen_keys: Option<Vec<String>> = None;
    let mut first_batch = true;
    loop {
        let raw_report = source.events_since(req.addr.as_str(), req.limit, cursor.as_deref())?;
        let ingested = if let Some((store, identity)) = ledger
            && (first_batch || !raw_report.events.is_empty())
        {
            let batch = build_ledger_batch(&raw_report, req.addr, req.limit);
            Some(
                store
                    .agent_events_ingest(
                        req.addr,
                        identity,
                        raw_report.fidelity,
                        raw_report.latest_key.clone(),
                        &batch,
                    )
                    .map_err(|err| err.to_string())?,
            )
        } else {
            None
        };
        let cursor_was_none = cursor.is_none();
        if let Some(latest) = &raw_report.latest_key {
            cursor = Some(latest.clone());
        }
        let report = filter_follow_report(
            raw_report,
            &mut last_screen_keys,
            first_batch,
            cursor_was_none,
        );
        let exited = matches!(report.summary.health, AgentHealth::Exited);
        emit_follow_batch(format, &report, first_batch, exited)?;
        if first_batch
            && format == OutputFormat::Human
            && let Some(summary) = ingested
        {
            println!(
                "ledger: session={} inserted={} deduplicated={}",
                summary.session_id, summary.inserted, summary.deduplicated
            );
        }
        let _ = std::io::stdout().flush();
        first_batch = false;
        if exited {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(req.interval_ms));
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

fn emit_follow_batch(
    format: OutputFormat,
    report: &FusedEventsReport,
    first_batch: bool,
    exited: bool,
) -> Result<(), String> {
    match format {
        OutputFormat::Json => {
            if first_batch || !report.events.is_empty() || report.cursor_reset || exited {
                println!(
                    "{}",
                    serde_json::to_string(report).map_err(|err| err.to_string())?
                );
            }
        }
        OutputFormat::Human => {
            if first_batch {
                print!("{}", format_events_human(report));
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
    Ok(())
}

fn parse_events(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut addr: Option<TerminalAddress> = None;
    let mut limit = DEFAULT_FUSED_EVENT_LIMIT;
    let mut after_key: Option<String> = None;
    let mut follow = false;
    let mut persist = false;
    let mut interval_ms = DEFAULT_FOLLOW_INTERVAL_MS;
    let mut interval_set = false;
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--follow" if inline.is_none() => follow = true,
                "--persist" if inline.is_none() => persist = true,
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                "--limit" => {
                    limit = parse_events_limit(&take_flag_value("--limit", inline, &mut iter)?)?;
                }
                "--after-key" => {
                    after_key = Some(parse_after_key(&take_flag_value(
                        "--after-key",
                        inline,
                        &mut iter,
                    )?)?);
                }
                "--interval" => {
                    interval_ms =
                        parse_interval_ms(&take_flag_value("--interval", inline, &mut iter)?)?;
                    interval_set = true;
                }
                _ => {
                    return Err(format!("unknown flag {arg:?} for `spawn agent events`"));
                }
            }
            continue;
        }
        if addr.is_some() {
            return Err(format!(
                "unexpected extra argument {arg:?} for `spawn agent events`"
            ));
        }
        addr = Some(TerminalAddress::parse(arg)?);
    }
    if interval_set && !follow {
        return Err("`--interval` requires `--follow` for `spawn agent events`".to_string());
    }
    if persist && limit > MAX_LEDGER_BATCH_EVENTS {
        return Err(format!(
            "invalid --limit {limit}: `--persist` allows at most {MAX_LEDGER_BATCH_EVENTS} events per batch"
        ));
    }
    let addr = addr.ok_or_else(|| "usage: spawn agent events <addr>".to_string())?;
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Events {
            addr,
            limit,
            after_key,
            follow,
            interval_ms,
            persist,
        },
    })
}

fn parse_after_key(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("`--after-key` must not be empty".to_string());
    }
    if raw.len() > MAX_AFTER_KEY_LEN {
        return Err(format!(
            "`--after-key` exceeds maximum length of {MAX_AFTER_KEY_LEN} bytes"
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err("`--after-key` must not contain control characters".to_string());
    }
    Ok(raw.to_string())
}

fn parse_interval_ms(raw: &str) -> Result<u64, String> {
    let ms = parse_duration_ms(raw)?;
    if !(MIN_FOLLOW_INTERVAL_MS..=MAX_FOLLOW_INTERVAL_MS).contains(&ms) {
        return Err(format!(
            "invalid `--interval` {raw:?}: expected between {MIN_FOLLOW_INTERVAL_MS}ms and {MAX_FOLLOW_INTERVAL_MS}ms"
        ));
    }
    Ok(ms)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendGuardMode {
    Default,
    Force,
    IfGuard(ScreenGuard),
}

impl SendGuardMode {
    fn set_force(self) -> Result<Self, String> {
        match self {
            Self::Default | Self::Force => Ok(Self::Force),
            Self::IfGuard(_) => Err(
                "cannot combine --if-guard and --force: a guarded send cannot force past a blocked dialog".to_string(),
            ),
        }
    }

    fn set_if_guard(self, guard: ScreenGuard) -> Result<Self, String> {
        match self {
            Self::Default => Ok(Self::IfGuard(guard)),
            Self::IfGuard(_) => Err("duplicate --if-guard flag".to_string()),
            Self::Force => Err(
                "cannot combine --if-guard and --force: a guarded send cannot force past a blocked dialog".to_string(),
            ),
        }
    }

    fn into_policy(self) -> SendPolicy {
        match self {
            Self::Default => SendPolicy::WhenUnblocked,
            Self::Force => SendPolicy::ForceEvenIfBlocked,
            Self::IfGuard(expected_guard) => SendPolicy::OnlyIf {
                expected_guard,
                status: None,
            },
        }
    }

    fn into_guard_and_force(self) -> (Option<ScreenGuard>, bool) {
        match self {
            Self::Default => (None, false),
            Self::Force => (None, true),
            Self::IfGuard(guard) => (Some(guard), false),
        }
    }
}

fn parse_send(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut mode = SendGuardMode::Default;
    let mut queue_mode: Option<AgentQueueMode> = None;
    let mut key: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                "--force" if inline.is_none() => mode = mode.set_force()?,
                "--if-guard" => {
                    let raw = take_flag_value("--if-guard", inline, &mut iter)?;
                    mode = mode.set_if_guard(ScreenGuard::parse(&raw)?)?;
                }
                "--mode" => {
                    if queue_mode.is_some() {
                        return Err("duplicate --mode flag".to_string());
                    }
                    let raw = take_flag_value("--mode", inline, &mut iter)?;
                    queue_mode = Some(AgentQueueMode::parse(&raw)?);
                }
                "--key" => {
                    if key.is_some() {
                        return Err("duplicate --key flag".to_string());
                    }
                    let raw = take_flag_value("--key", inline, &mut iter)?;
                    validate_queue_key(&raw)?;
                    key = Some(raw);
                }
                _ => return Err(format!("unknown flag {arg:?} for `spawn agent send`")),
            }
            continue;
        }
        positionals.push(arg.clone());
    }
    let interrupt_only = queue_mode == Some(AgentQueueMode::Interrupt);
    let text = match positionals.len() {
        1 if interrupt_only => String::new(),
        2 => {
            let text = positionals.swap_remove(1);
            if text.is_empty() && !interrupt_only {
                return Err(
                    "send text must not be empty (use `spawn agent keys <addr> enter` to press Enter)"
                        .to_string(),
                );
            }
            text
        }
        _ => {
            return Err(
                "usage: spawn agent send <addr> [<text>] [--if-guard <hash> | --force] [--mode auto|steer|queue|interrupt] [--key <idempotency-key>]"
                    .to_string(),
            );
        }
    };
    let addr = TerminalAddress::parse(&positionals[0])?;
    let (expected_guard, force) = mode.into_guard_and_force();
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Send {
            addr,
            text,
            policy: mode.into_policy(),
            queue_mode,
            key,
            expected_guard,
            force,
        },
    })
}

fn parse_keys(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut expected_guard: Option<ScreenGuard> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                "--if-guard" => {
                    if expected_guard.is_some() {
                        return Err("duplicate --if-guard flag".to_string());
                    }
                    let raw = take_flag_value("--if-guard", inline, &mut iter)?;
                    expected_guard = Some(ScreenGuard::parse(&raw)?);
                }
                _ => return Err(format!("unknown flag {arg:?} for `spawn agent keys`")),
            }
            continue;
        }
        positionals.push(arg.clone());
    }
    if positionals.len() < 2 {
        return Err("usage: spawn agent keys <addr> <chord...> [--if-guard <hash>]".to_string());
    }
    let addr = TerminalAddress::parse(&positionals[0])?;
    let mut chords = Vec::with_capacity(positionals.len() - 1);
    for raw_chord in &positionals[1..] {
        chords.push(KeyChord::parse(raw_chord)?);
    }
    let keys = KeyChordSequence::new(chords)?;
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Keys {
            addr,
            keys,
            expected_guard,
        },
    })
}

fn parse_interrupt(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut addr: Option<TerminalAddress> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                "--timeout" => {
                    if timeout_ms.is_some() {
                        return Err("duplicate --timeout flag".to_string());
                    }
                    let raw = take_flag_value("--timeout", inline, &mut iter)?;
                    timeout_ms = Some(parse_duration_ms(&raw)?);
                }
                _ => return Err(format!("unknown flag {arg:?} for `spawn agent interrupt`")),
            }
            continue;
        }
        if addr.is_some() {
            return Err(format!(
                "unexpected extra argument {arg:?} for `spawn agent interrupt`"
            ));
        }
        addr = Some(TerminalAddress::parse(arg)?);
    }
    let addr = addr.ok_or_else(|| "usage: spawn agent interrupt <addr>".to_string())?;
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Interrupt { addr, timeout_ms },
    })
}

fn parse_wait(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut addr: Option<TerminalAddress> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut after_turn: Option<u64> = None;
    let mut output_contains: Option<String> = None;
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                "--timeout" => {
                    if timeout_ms.is_some() {
                        return Err("duplicate --timeout flag".to_string());
                    }
                    let raw = take_flag_value("--timeout", inline, &mut iter)?;
                    timeout_ms = Some(parse_duration_ms(&raw)?);
                }
                "--after-turn" => {
                    if after_turn.is_some() {
                        return Err("duplicate --after-turn flag".to_string());
                    }
                    let raw = take_flag_value("--after-turn", inline, &mut iter)?;
                    let n = raw.parse::<u64>().map_err(|_| {
                        format!("--after-turn expects a non-negative integer, got {raw:?}")
                    })?;
                    after_turn = Some(n);
                }
                "--output" => {
                    if output_contains.is_some() {
                        return Err("duplicate --output flag".to_string());
                    }
                    let raw = take_flag_value("--output", inline, &mut iter)?;
                    output_contains = Some(raw);
                }
                _ => return Err(format!("unknown flag {arg:?} for `spawn agent wait`")),
            }
            continue;
        }
        if addr.is_some() {
            return Err(format!(
                "unexpected extra argument {arg:?} for `spawn agent wait`"
            ));
        }
        addr = Some(TerminalAddress::parse(arg)?);
    }
    let addr =
        addr.ok_or_else(|| "usage: spawn agent wait <addr> [--timeout <duration>]".to_string())?;
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Wait {
            addr,
            timeout_ms: timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS),
            after_turn,
            output_contains,
        },
    })
}

const QUEUE_USAGE: &str = "usage: spawn agent queue <list|get|add|edit|reorder|promote|requeue|cancel|drain> <addr> [...] [--socket <path>] [--json]";

fn parse_queue(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let Some((verb, rest)) = tail.split_first() else {
        return Err(format!("queue subcommand required\n{QUEUE_USAGE}"));
    };
    match verb.as_str() {
        "list" => parse_queue_list(rest),
        "get" => parse_queue_item_only("get", rest, |addr, id| {
            QueueAction::Read(QueueReadAction::Get { addr, id })
        }),
        "add" => parse_queue_add(rest),
        "edit" => parse_queue_edit(rest),
        "reorder" => parse_queue_reorder(rest),
        "promote" => parse_queue_promote(rest),
        "requeue" => parse_queue_item_only("requeue", rest, |addr, id| {
            QueueAction::Db(QueueDbAction::Requeue { addr, id })
        }),
        "cancel" => parse_queue_item_only("cancel", rest, |addr, id| {
            QueueAction::Db(QueueDbAction::Cancel { addr, id })
        }),
        "drain" => parse_queue_drain(rest),
        other => Err(format!("unknown queue subcommand {other:?}\n{QUEUE_USAGE}")),
    }
}

fn parse_queue_id_arg(raw: &str, what: &str) -> Result<i64, String> {
    let id = raw
        .trim()
        .parse::<i64>()
        .map_err(|_| format!("invalid {what} {raw:?}: expected positive integer"))?;
    if id <= 0 {
        return Err(format!("invalid {what} {raw:?}: expected positive integer"));
    }
    Ok(id)
}

fn parse_queue_list_limit(raw: &str) -> Result<usize, String> {
    let n = raw.trim().parse::<usize>().map_err(|_| {
        format!("invalid --limit {raw:?}: expected integer between 1 and {MAX_QUEUE_LIST_LIMIT}")
    })?;
    if !(1..=MAX_QUEUE_LIST_LIMIT).contains(&n) {
        return Err(format!(
            "--limit {n} out of range (expected 1..={MAX_QUEUE_LIST_LIMIT})"
        ));
    }
    Ok(n)
}

fn parse_queue_list(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut addr: Option<TerminalAddress> = None;
    let mut all = false;
    let mut limit = DEFAULT_QUEUE_LIST_LIMIT;
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--all" if inline.is_none() => all = true,
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                "--limit" => {
                    limit =
                        parse_queue_list_limit(&take_flag_value("--limit", inline, &mut iter)?)?;
                }
                _ => return Err(format!("unknown flag {arg:?} for `spawn agent queue list`")),
            }
            continue;
        }
        if addr.is_some() {
            return Err(format!(
                "unexpected extra argument {arg:?} for `spawn agent queue list`"
            ));
        }
        addr = Some(TerminalAddress::parse(arg)?);
    }
    let addr = addr
        .ok_or_else(|| "usage: spawn agent queue list <addr> [--all] [--limit <n>]".to_string())?;
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Queue(QueueAction::Read(QueueReadAction::List {
            addr,
            all,
            limit,
        })),
    })
}

fn parse_queue_item_only(
    verb: &str,
    tail: &[String],
    build: fn(TerminalAddress, i64) -> QueueAction,
) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                _ => {
                    return Err(format!(
                        "unknown flag {arg:?} for `spawn agent queue {verb}`"
                    ));
                }
            }
            continue;
        }
        positionals.push(arg.clone());
    }
    if positionals.len() != 2 {
        return Err(format!("usage: spawn agent queue {verb} <addr> <id>"));
    }
    let addr = TerminalAddress::parse(&positionals[0])?;
    let id = parse_queue_id_arg(&positionals[1], "queue item id")?;
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Queue(build(addr, id)),
    })
}

fn parse_queue_add(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut guard_mode = SendGuardMode::Default;
    let mut mode = AgentQueueMode::Queue;
    let mut mode_set = false;
    let mut key: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                "--force" if inline.is_none() => guard_mode = guard_mode.set_force()?,
                "--if-guard" => {
                    let raw = take_flag_value("--if-guard", inline, &mut iter)?;
                    guard_mode = guard_mode.set_if_guard(ScreenGuard::parse(&raw)?)?;
                }
                "--mode" => {
                    if mode_set {
                        return Err("duplicate --mode flag".to_string());
                    }
                    mode = AgentQueueMode::parse(&take_flag_value("--mode", inline, &mut iter)?)?;
                    mode_set = true;
                }
                "--key" => {
                    if key.is_some() {
                        return Err("duplicate --key flag".to_string());
                    }
                    let raw = take_flag_value("--key", inline, &mut iter)?;
                    validate_queue_key(&raw)?;
                    key = Some(raw);
                }
                _ => return Err(format!("unknown flag {arg:?} for `spawn agent queue add`")),
            }
            continue;
        }
        positionals.push(arg.clone());
    }
    let interrupt_only = mode == AgentQueueMode::Interrupt;
    let text = match positionals.len() {
        1 if interrupt_only => String::new(),
        2 => {
            let text = positionals.swap_remove(1);
            validate_queue_text(&text, interrupt_only)?;
            text
        }
        _ => {
            return Err(
                "usage: spawn agent queue add <addr> [<text>] [--mode auto|steer|queue|interrupt] [--key <key>] [--if-guard <hash> | --force]"
                    .to_string(),
            );
        }
    };
    let addr = TerminalAddress::parse(&positionals[0])?;
    let (expected_guard, force) = guard_mode.into_guard_and_force();
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Queue(QueueAction::Live(QueueLiveAction::Add {
            addr,
            mode,
            text,
            key,
            expected_guard,
            force,
        })),
    })
}

fn parse_queue_edit(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                _ => return Err(format!("unknown flag {arg:?} for `spawn agent queue edit`")),
            }
            continue;
        }
        positionals.push(arg.clone());
    }
    if positionals.len() != 3 {
        return Err("usage: spawn agent queue edit <addr> <id> <text>".to_string());
    }
    let addr = TerminalAddress::parse(&positionals[0])?;
    let id = parse_queue_id_arg(&positionals[1], "queue item id")?;
    validate_queue_text(&positionals[2], false)?;
    let text = positionals.swap_remove(2);
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Queue(QueueAction::Db(QueueDbAction::Edit { addr, id, text })),
    })
}

fn parse_queue_reorder(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let mut common = CommonState::new();
    let mut before_target: Option<Option<i64>> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                "--end" if inline.is_none() => {
                    if before_target.is_some() {
                        return Err("cannot combine or duplicate --before / --end".to_string());
                    }
                    before_target = Some(None);
                }
                "--before" => {
                    if before_target.is_some() {
                        return Err("cannot combine or duplicate --before / --end".to_string());
                    }
                    let raw = take_flag_value("--before", inline, &mut iter)?;
                    before_target = Some(Some(parse_queue_id_arg(&raw, "--before item id")?));
                }
                _ => {
                    return Err(format!(
                        "unknown flag {arg:?} for `spawn agent queue reorder`"
                    ));
                }
            }
            continue;
        }
        positionals.push(arg.clone());
    }
    if positionals.len() != 2 {
        return Err(
            "usage: spawn agent queue reorder <addr> <id> [--before <target-id> | --end]"
                .to_string(),
        );
    }
    let before_id = before_target.ok_or_else(|| {
        "specify --before <id> or --end for `spawn agent queue reorder`".to_string()
    })?;
    let addr = TerminalAddress::parse(&positionals[0])?;
    let id = parse_queue_id_arg(&positionals[1], "queue item id")?;
    if before_id == Some(id) {
        return Err("cannot reorder queue item before itself".to_string());
    }
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Queue(QueueAction::Db(QueueDbAction::Reorder {
            addr,
            id,
            before_id,
        })),
    })
}

fn parse_queue_promote(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let (common, mode, positionals) = parse_guarded_positionals("promote", tail)?;
    if positionals.len() != 2 {
        return Err(
            "usage: spawn agent queue promote <addr> <id> [--if-guard <hash> | --force]"
                .to_string(),
        );
    }
    let addr = TerminalAddress::parse(&positionals[0])?;
    let id = parse_queue_id_arg(&positionals[1], "queue item id")?;
    let (expected_guard, force) = mode.into_guard_and_force();
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Queue(QueueAction::Live(QueueLiveAction::Promote {
            addr,
            id,
            expected_guard,
            force,
        })),
    })
}

fn parse_queue_drain(tail: &[String]) -> Result<ParsedAgentCommand, String> {
    let (common, mode, positionals) = parse_guarded_positionals("drain", tail)?;
    if positionals.len() != 1 {
        return Err(
            "usage: spawn agent queue drain <addr> [--if-guard <hash> | --force]".to_string(),
        );
    }
    let addr = TerminalAddress::parse(&positionals[0])?;
    let (expected_guard, force) = mode.into_guard_and_force();
    Ok(ParsedAgentCommand {
        socket: common.socket,
        format: common.format,
        action: AgentAction::Queue(QueueAction::Live(QueueLiveAction::Drain {
            addr,
            expected_guard,
            force,
        })),
    })
}

fn parse_guarded_positionals(
    verb: &str,
    tail: &[String],
) -> Result<(CommonState, SendGuardMode, Vec<String>), String> {
    let mut common = CommonState::new();
    let mut mode = SendGuardMode::Default;
    let mut positionals: Vec<String> = Vec::new();
    let mut literal_only = false;
    let mut iter = tail.iter().peekable();
    while let Some(arg) = iter.next() {
        if !literal_only && arg == "--" {
            literal_only = true;
            continue;
        }
        if !literal_only && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--json" if inline.is_none() => common.set_json(),
                "--socket" => common.set_socket(take_flag_value("--socket", inline, &mut iter)?)?,
                "--force" if inline.is_none() => mode = mode.set_force()?,
                "--if-guard" => {
                    let raw = take_flag_value("--if-guard", inline, &mut iter)?;
                    mode = mode.set_if_guard(ScreenGuard::parse(&raw)?)?;
                }
                _ => {
                    return Err(format!(
                        "unknown flag {arg:?} for `spawn agent queue {verb}`"
                    ));
                }
            }
            continue;
        }
        positionals.push(arg.clone());
    }
    Ok((common, mode, positionals))
}

/// Parses compact duration strings (`500ms`, `5s`, `2m`, `1m30s`, `1h`, `1d`) into
/// positive milliseconds, rejecting `0`, malformed syntax, and overflow.
fn parse_duration_ms(raw: &str) -> Result<u64, String> {
    if raw.is_empty() {
        return Err("duration must not be empty".to_string());
    }
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut total_ms: u64 = 0;
    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start || i >= bytes.len() {
            return Err(format!(
                "invalid duration {raw:?}: expected units like 500ms, 5s, 2m, 1h"
            ));
        }
        let qty: u64 = raw[num_start..i]
            .parse()
            .map_err(|_| format!("invalid duration number in {raw:?}"))?;
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let mult: u64 = match &raw[unit_start..i] {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60 * 1_000,
            "h" => 60 * 60 * 1_000,
            "d" => 24 * 60 * 60 * 1_000,
            unit => {
                return Err(format!(
                    "invalid duration unit {unit:?} in {raw:?}: expected ms, s, m, h, or d"
                ));
            }
        };
        let segment = qty
            .checked_mul(mult)
            .ok_or_else(|| format!("duration {raw:?} overflows"))?;
        total_ms = total_ms
            .checked_add(segment)
            .ok_or_else(|| format!("duration {raw:?} overflows"))?;
    }
    if total_ms == 0 {
        return Err(format!("duration {raw:?} must be at least 1ms"));
    }
    if total_ms > MAX_WAIT_TIMEOUT_MS {
        return Err(format!(
            "duration {raw:?} exceeds maximum allowed {:?}",
            Duration::from_millis(MAX_WAIT_TIMEOUT_MS)
        ));
    }
    Ok(total_ms)
}

fn format_ls_human(terminals: &[DiscoveredTerminal]) -> String {
    if terminals.is_empty() {
        return "no terminals found\n".to_string();
    }
    let mut out = String::new();
    for term in terminals {
        let origin = match &term.origin {
            TerminalOrigin::SpawnManaged { owner_session, .. } => {
                format!("managed({owner_session})")
            }
            TerminalOrigin::External => "external".to_string(),
        };
        let carrier = format_carrier_mode_tag(&term.carrier, &term.control_mode);
        let state = match &term.state {
            TerminalLiveState::Live { pid: Some(pid) } => format!("live(pid={pid})"),
            TerminalLiveState::Live { pid: None } => "live".to_string(),
            TerminalLiveState::Exited { .. } => "exited".to_string(),
        };
        let agent = term.agent.as_deref().unwrap_or("-");
        let status = match term.agent_status {
            spawn_core::port::AgentStatus::Idle => "idle",
            spawn_core::port::AgentStatus::Working => "working",
            spawn_core::port::AgentStatus::Blocked => "blocked",
            spawn_core::port::AgentStatus::Unknown => "unknown",
        };
        let session = term.session.as_ref().map_or_else(
            || "-".to_string(),
            |sess| {
                sess.native_session_id
                    .as_deref()
                    .unwrap_or(&sess.path)
                    .to_string()
            },
        );
        let proc_col = term.telemetry.as_ref().map_or_else(
            || "proc=-\tdisc=-".to_string(),
            |tel| {
                let cmd = tel.active_command.as_deref().unwrap_or("-");
                let disc = tel.discovery_status.short_reason();
                format!(
                    "proc={}({}c,{}KiB,cmd={cmd})\tdisc={disc}",
                    tel.process_count, tel.child_count, tel.total_rss_kib
                )
            },
        );
        let _ = writeln!(
            out,
            "{}\t{origin}\t{carrier}\t{state}\t{agent}\t{status}\tturn={}\tsession={session}\t{proc_col}\t{}",
            term.address, term.turn, term.title
        );
    }
    out
}

fn format_carrier_mode_tag(carrier: &AgentCarrier, mode: &AgentControlMode) -> &'static str {
    match (carrier, mode) {
        (AgentCarrier::HerdrTerminal {}, AgentControlMode::FullPty {}) => "herdr",
        (AgentCarrier::TmuxPane { .. }, AgentControlMode::ObserveWithTtyd { .. }) => "tmux(ttyd)",
        (AgentCarrier::TmuxPane { .. }, _) => "tmux(ro)",
        (AgentCarrier::T3Thread { .. }, _) => "t3(ro)",
        (AgentCarrier::BareProcess { .. }, _) => "proc(ro)",
        (AgentCarrier::ContainerProcess { .. }, _) => "ctr(ro)",
        _ => "obs(ro)",
    }
}

fn format_health(health: &AgentHealth) -> String {
    match health {
        AgentHealth::Healthy => "healthy".to_string(),
        AgentHealth::Busy => "busy".to_string(),
        AgentHealth::Blocked { rule } => format!("blocked({rule})"),
        AgentHealth::Stalled { silent_ms } => format!("stalled({}s)", silent_ms / 1_000),
        AgentHealth::Erroring { error_count } => format!("erroring(errors={error_count})"),
        AgentHealth::Degraded { reason } => format!("degraded({reason})"),
        AgentHealth::Exited => "exited".to_string(),
    }
}

fn format_sources(sources: &std::collections::BTreeSet<ObservabilitySource>) -> String {
    if sources.is_empty() {
        return "-".to_string();
    }
    sources
        .iter()
        .map(|src| match src {
            ObservabilitySource::HerdrPty => "pty",
            ObservabilitySource::NativeSession => "session",
            ObservabilitySource::SpawnControl => "control",
            ObservabilitySource::ProcTree => "proc",
            ObservabilitySource::Osc7501 => "osc",
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn format_events_human(report: &FusedEventsReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "address={} engine={} fidelity={:?} count={} truncated={} latest_key={} cursor_reset={}",
        report.address,
        report.engine.as_deref().unwrap_or("-"),
        report.fidelity,
        report.count,
        report.truncated,
        report.latest_key.as_deref().unwrap_or("-"),
        report.cursor_reset,
    );
    append_observability_header(&mut out, report);
    if let Some(sess) = &report.session {
        let _ = writeln!(
            out,
            "session: path={} format={:?} method={:?} confidence={:?} id={}",
            sess.path,
            sess.format,
            sess.method,
            sess.confidence,
            sess.native_session_id.as_deref().unwrap_or("-"),
        );
    }
    append_event_lines(&mut out, &report.events);
    out
}

fn append_observability_header(out: &mut String, report: &FusedEventsReport) {
    let sum = &report.summary;
    let _ = writeln!(
        out,
        "health={} discovery={} sources={} turns={} tools={} tool_errs={} errs={} blocked={}",
        format_health(&sum.health),
        sum.discovery_status.short_reason(),
        format_sources(&sum.sources_observed),
        sum.turn_count,
        sum.tool_call_count,
        sum.tool_error_count,
        sum.error_count,
        sum.blocked_count,
    );
    if !sum.in_flight_tools.is_empty() {
        let joined = sum
            .in_flight_tools
            .iter()
            .map(|t| format!("{}({})", t.tool_name, t.summary))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "in_flight: {joined}");
    }
    if sum.usage_totals != UsageTotals::default() {
        let u = &sum.usage_totals;
        let _ = writeln!(
            out,
            "usage: model={} in={} out={} cache_read={} cache_write={}",
            u.last_model.as_deref().unwrap_or("-"),
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens,
        );
    }
    if let Some(tree) = &report.process_tree {
        let _ = writeln!(
            out,
            "proc_tree: leader={} procs={} children={} rss_kib={} leaf={}",
            tree.leader_pid,
            tree.process_count,
            tree.child_count,
            tree.total_rss_kib,
            tree.active_leaf_command.as_deref().unwrap_or("-"),
        );
    }
}

fn append_event_lines(out: &mut String, events: &[FusedAgentEvent]) {
    for ev in events {
        let ts = ev
            .timestamp_ms
            .map_or_else(|| "-".to_string(), |v| v.to_string());
        let origins = ev
            .origins
            .iter()
            .map(|origin| match origin {
                EventOrigin::HerdrPty => "pty",
                EventOrigin::NativeSession => "session",
                EventOrigin::SpawnControl => "control",
            })
            .collect::<Vec<_>>()
            .join("+");
        let desc = describe_fused_event_kind(&ev.kind);
        let _ = writeln!(out, "{ts}\t[{origins}]\t{desc}");
    }
}

fn describe_fused_event_kind(kind: &FusedEventKind) -> String {
    match kind {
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
    }
}

fn format_snapshot_human(snap: &TuiSnapshot) -> String {
    let mut out = String::new();
    let fidelity = match snap.fidelity() {
        SnapshotFidelity::StyledVt { alt_screen, .. } => {
            if *alt_screen {
                "styled_vt(alt)"
            } else {
                "styled_vt"
            }
        }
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
        for choice in snap.choices() {
            let mark = if choice.selected { "*" } else { " " };
            let idx = choice
                .index
                .map_or_else(|| "-".to_string(), |n| n.to_string());
            let _ = writeln!(out, "  [{mark}] {idx}: {}", choice.label);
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
        TuiActionOutcome::Interrupted(report) => format!(
            "interrupt {addr}: outcome={:?} key={}",
            report.outcome,
            report.key_sent.as_deref().unwrap_or("-")
        ),
        TuiActionOutcome::Waited(wait) => {
            let reason = match &wait.reason {
                WaitReason::Status => "status",
                WaitReason::Exit { .. } => "exit",
                WaitReason::Output => "output",
                WaitReason::Timeout => "timeout",
                WaitReason::NotStarted => "not_started",
                WaitReason::Children => "children",
                WaitReason::Message { .. } => "message",
                WaitReason::Other { raw, .. } => raw.as_str(),
            };
            format!(
                "wait {}: ended={} reason={reason} status={} turn={}",
                wait.terminal,
                wait.ended(),
                wait.status.as_deref().unwrap_or("-"),
                wait.turn
            )
        }
    }
}

fn format_queue_item_human(item: &AgentQueueItem) -> String {
    let err = item
        .error
        .as_deref()
        .map_or_else(String::new, |msg| format!(" error={msg:?}"));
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
    let mut out = String::new();
    let _ = writeln!(
        out,
        "terminal={} count={} queued={}",
        list.address, list.count, list.queued_count
    );
    for item in &list.items {
        let _ = writeln!(out, "  {}", format_queue_item_human(item));
    }
    out
}

fn format_dispatch_outcome_human(outcome: &AgentQueueDispatchOutcome) -> String {
    format!(
        "dispatched={} replayed={} {}",
        outcome.dispatched,
        outcome.replayed,
        format_queue_item_human(&outcome.item)
    )
}

fn format_drain_outcome_human(outcome: &AgentQueueDrainOutcome) -> String {
    let reason = outcome.reason.as_deref().unwrap_or("-");
    match &outcome.item {
        Some(item) => format!(
            "drained={} reason={reason} {}",
            outcome.drained,
            format_queue_item_human(item)
        ),
        None => format!("drained={} reason={reason}", outcome.drained),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn addr(raw: &str) -> TerminalAddress {
        TerminalAddress::parse(raw).expect("valid test terminal address")
    }

    #[test]
    fn parses_all_six_agent_subcommands_and_flags() {
        let ls = parse_args(&vecs(&["ls", "--all", "--socket", "/tmp/a.sock", "--json"]))
            .expect("parse ls");
        assert_eq!(ls.format, OutputFormat::Json);
        assert_eq!(ls.socket, SocketArg::Explicit(PathBuf::from("/tmp/a.sock")));
        assert_eq!(ls.action, AgentAction::Ls { all: true });

        let snap = parse_args(&vecs(&["snapshot", "n252/t3"])).expect("parse snapshot");
        assert_eq!(snap.format, OutputFormat::Human);
        assert_eq!(snap.socket, SocketArg::Auto);
        assert_eq!(
            snap.action,
            AgentAction::Snapshot {
                addr: addr("n252/t3")
            }
        );

        let g = ScreenGuard::from_raw(0xabcd);
        let send_guarded = parse_args(&vecs(&[
            "send",
            "t1",
            "hello world",
            "--if-guard",
            &g.to_string(),
            "--json",
        ]))
        .expect("parse guarded send");
        assert_eq!(
            send_guarded.action,
            AgentAction::Send {
                addr: addr("t1"),
                text: "hello world".to_string(),
                policy: SendPolicy::OnlyIf {
                    expected_guard: g,
                    status: None,
                },
                queue_mode: None,
                key: None,
                expected_guard: Some(g),
                force: false,
            }
        );

        let send_forced =
            parse_args(&vecs(&["send", "t1", "--force", "--", "-dash-msg"])).expect("forced");
        assert_eq!(
            send_forced.action,
            AgentAction::Send {
                addr: addr("t1"),
                text: "-dash-msg".to_string(),
                policy: SendPolicy::ForceEvenIfBlocked,
                queue_mode: None,
                key: None,
                expected_guard: None,
                force: true,
            }
        );

        let keys = parse_args(&vecs(&[
            "keys",
            "t1",
            "down",
            "enter",
            "--if-guard",
            "0x42",
        ]))
        .expect("parse keys");
        assert!(matches!(
            keys.action,
            AgentAction::Keys {
                expected_guard: Some(guard),
                ..
            } if guard == ScreenGuard::from_raw(0x42)
        ));

        let interrupt =
            parse_args(&vecs(&["interrupt", "t1", "--timeout=1500ms"])).expect("interrupt");
        assert_eq!(
            interrupt.action,
            AgentAction::Interrupt {
                addr: addr("t1"),
                timeout_ms: Some(1500),
            }
        );

        let snapshot = parse_args(&vecs(&["snapshot", "t1", "--json"])).expect("parse snapshot");
        assert_eq!(snapshot.action, AgentAction::Snapshot { addr: addr("t1") });
    }

    #[test]
    fn parses_agent_wait_subcommand_and_flags() {
        let wait = parse_args(&vecs(&[
            "wait",
            "t1",
            "--timeout",
            "1m30s",
            "--after-turn",
            "7",
            "--output",
            "DONE",
            "--json",
        ]))
        .expect("wait");
        assert_eq!(
            wait.action,
            AgentAction::Wait {
                addr: addr("t1"),
                timeout_ms: 90_000,
                after_turn: Some(7),
                output_contains: Some("DONE".to_string()),
            }
        );
    }

    #[test]
    fn parses_agent_events_subcommand_and_limit() {
        let events =
            parse_args(&vecs(&["events", "t1", "--limit", "25", "--json"])).expect("parse events");
        assert_eq!(events.format, OutputFormat::Json);
        assert_eq!(
            events.action,
            AgentAction::Events {
                addr: addr("t1"),
                limit: 25,
                after_key: None,
                follow: false,
                interval_ms: DEFAULT_FOLLOW_INTERVAL_MS,
                persist: false,
            }
        );

        let events_default = parse_args(&vecs(&["events", "t1"])).expect("events default");
        assert_eq!(
            events_default.action,
            AgentAction::Events {
                addr: addr("t1"),
                limit: DEFAULT_FUSED_EVENT_LIMIT,
                after_key: None,
                follow: false,
                interval_ms: DEFAULT_FOLLOW_INTERVAL_MS,
                persist: false,
            }
        );

        let followed = parse_args(&vecs(&[
            "events",
            "t1",
            "--after-key",
            "tool:call_1:started",
            "--follow",
            "--interval",
            "500ms",
            "--persist",
        ]))
        .expect("parse events follow");
        assert_eq!(
            followed.action,
            AgentAction::Events {
                addr: addr("t1"),
                limit: DEFAULT_FUSED_EVENT_LIMIT,
                after_key: Some("tool:call_1:started".to_string()),
                follow: true,
                interval_ms: 500,
                persist: true,
            }
        );
    }

    #[test]
    fn rejects_contradictory_send_flags_and_malformed_inputs_fail_closed() {
        for bad in [
            &[][..],
            &["bogus"],
            &["ls", "extra"],
            &["snapshot"],
            &["snapshot", "a/b/c"],
            &["snapshot", ".."],
            &["snapshot", "/t1"],
            &["snapshot", "t1/"],
            &["snapshot", "a//b"],
            &["events"],
            &["events", "t1", "--limit", "0"],
            &["events", "t1", "--limit", "1001"],
            &["events", "t1", "--limit", "abc"],
            &["events", "t1", "--after-key", ""],
            &["events", "t1", "--after-key", "bad\nkey"],
            &["events", "t1", "--interval", "50ms", "--follow"],
            &["events", "t1", "--interval", "5m", "--follow"],
            &["events", "t1", "--interval", "500ms"],
            &["events", "t1", "--follow=1"],
            &["events", "t1", "extra"],
            &["send", "t1", "hi", "--submit"],
            &["send", "t1", "hi", "--if-guard", "0x1", "--force"],
            &["send", "t1", "hi", "--force", "--if-guard", "0x1"],
            &["send", "t1", ""],
            &["send", "t1", "hi", "--if-guard", "not-a-guard"],
            &["keys", "t1"],
            &["keys", "t1", "invalid_chord_name"],
            &["wait", "t1", "--timeout", "0s"],
            &["wait", "t1", "--timeout", "5x"],
            &["wait", "t1", "--after-turn", "-1"],
            &["snapshot", "t1", "--socket", ""],
        ] {
            assert!(parse_args(&vecs(bad)).is_err(), "must reject {bad:?}");
        }
    }

    fn sample_human_events_report() -> FusedEventsReport {
        use spawn_core::agent_events::{
            AgentObservabilitySummary, DiscoveryConfidence, EventFidelity, FusedAgentEvent,
            InFlightTool, ProcessNode, ProcessTreeTelemetry, SessionAttachment,
            SessionDiscoveryMethod, SessionDiscoveryStatus, SessionFileFormat,
        };
        use std::collections::BTreeSet;

        FusedEventsReport {
            address: "t1".to_string(),
            engine: Some("claude".to_string()),
            session: Some(SessionAttachment {
                path: "/tmp/s1.jsonl".to_string(),
                format: SessionFileFormat::ClaudeJsonl,
                method: SessionDiscoveryMethod::ProcessOpenFd,
                confidence: DiscoveryConfidence::ExactFd,
                native_session_id: Some("sid-1".to_string()),
                cwd: Some("/repo".to_string()),
            }),
            fidelity: EventFidelity::SessionEnriched,
            summary: AgentObservabilitySummary {
                health: AgentHealth::Busy,
                discovery_status: SessionDiscoveryStatus::Attached {
                    method: SessionDiscoveryMethod::ProcessOpenFd,
                    confidence: DiscoveryConfidence::ExactFd,
                },
                sources_observed: BTreeSet::from([
                    ObservabilitySource::NativeSession,
                    ObservabilitySource::HerdrPty,
                    ObservabilitySource::ProcTree,
                ]),
                turn_count: 1,
                tool_call_count: 1,
                tool_error_count: 0,
                error_count: 0,
                blocked_count: 0,
                in_flight_tools: vec![InFlightTool {
                    tool_call_id: Some("t1".to_string()),
                    tool_name: "Bash".to_string(),
                    summary: "cargo test".to_string(),
                    started_at_ms: Some(1_795_860_000_000),
                }],
                usage_totals: UsageTotals {
                    last_model: Some("claude-sonnet".to_string()),
                    input_tokens: 1200,
                    output_tokens: 400,
                    cache_read_tokens: 50,
                    cache_write_tokens: 10,
                },
                first_event_at_ms: Some(1_795_860_000_000),
                last_event_at_ms: Some(1_795_860_000_000),
                last_tool_name: Some("Bash".to_string()),
                last_error: None,
            },
            process_tree: Some(ProcessTreeTelemetry {
                leader_pid: 4242,
                process_count: 2,
                child_count: 1,
                total_rss_kib: 12_288,
                active_leaf_command: Some("cargo test".to_string()),
                processes: vec![ProcessNode {
                    pid: 4242,
                    ppid: 1,
                    comm: "claude".to_string(),
                    state: "S".to_string(),
                    rss_kib: 12_288,
                    command: "claude".to_string(),
                }],
            }),
            latest_key: Some("tool:t1:started".to_string()),
            cursor_reset: false,
            count: 1,
            truncated: false,
            events: vec![FusedAgentEvent {
                canonical_key: "tool:t1:started".to_string(),
                timestamp_ms: Some(1_795_860_000_000),
                fidelity: EventFidelity::SessionEnriched,
                origins: BTreeSet::from([EventOrigin::NativeSession, EventOrigin::HerdrPty]),
                kind: FusedEventKind::ToolStarted {
                    tool_call_id: Some("t1".to_string()),
                    tool_name: "Bash".to_string(),
                    summary: "cargo test".to_string(),
                },
                session_id: Some("sid-1".to_string()),
                terminal_address: Some("t1".to_string()),
            }],
        }
    }

    #[test]
    fn format_events_human_displays_session_fidelity_and_event_lines() {
        let report = sample_human_events_report();
        let rendered = format_events_human(&report);
        assert!(
            rendered.contains("address=t1 engine=claude fidelity=SessionEnriched"),
            "{rendered}"
        );
        assert!(rendered.contains("health=busy"), "{rendered}");
        assert!(
            rendered.contains("in_flight: Bash(cargo test)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("usage: model=claude-sonnet in=1200 out=400"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "proc_tree: leader=4242 procs=2 children=1 rss_kib=12288 leaf=cargo test"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("session: path=/tmp/s1.jsonl"),
            "{rendered}"
        );
        assert!(
            rendered.contains("[pty+session]\ttool_start(Bash): cargo test"),
            "{rendered}"
        );
    }

    #[test]
    fn follow_filter_suppresses_repeated_screen_events_and_switches_to_session_cursor() {
        let screen_only = FusedEventsReport {
            latest_key: None,
            ..sample_human_events_report()
        };
        let mut screen_keys = None;
        let first = filter_follow_report(screen_only.clone(), &mut screen_keys, true, true);
        assert_eq!(first.events.len(), 1);

        let repeat = filter_follow_report(screen_only, &mut screen_keys, false, true);
        assert!(repeat.events.is_empty());

        let with_session = sample_human_events_report();
        let resumed = filter_follow_report(with_session, &mut screen_keys, false, true);
        assert_eq!(resumed.events.len(), 1);
        assert!(screen_keys.is_none());
    }

    #[test]
    fn parses_send_mode_and_key_and_rejects_invalid_events_persist_limits() {
        let steer = parse_args(&vecs(&[
            "send",
            "t1",
            "follow up",
            "--mode",
            "steer",
            "--key",
            "k-1",
        ]))
        .expect("parse steer");
        assert_eq!(
            steer.action,
            AgentAction::Send {
                addr: addr("t1"),
                text: "follow up".to_string(),
                policy: SendPolicy::WhenUnblocked,
                queue_mode: Some(AgentQueueMode::Steer),
                key: Some("k-1".to_string()),
                expected_guard: None,
                force: false,
            }
        );

        let interrupt = parse_args(&vecs(&[
            "send",
            "t1",
            "--mode=interrupt",
            "--key",
            "k-int",
            "--force",
        ]))
        .expect("parse interrupt without text");
        assert_eq!(
            interrupt.action,
            AgentAction::Send {
                addr: addr("t1"),
                text: String::new(),
                policy: SendPolicy::ForceEvenIfBlocked,
                queue_mode: Some(AgentQueueMode::Interrupt),
                key: Some("k-int".to_string()),
                expected_guard: None,
                force: true,
            }
        );

        for bad in [
            &["events", "t1", "--persist", "--limit", "201"][..],
            &["send", "t1", "hi", "--mode", "bogus"],
            &["send", "t1", "hi", "--mode", "steer", "--mode", "queue"],
            &["send", "t1", "hi", "--key", "k1", "--key", "k2"],
            &["send", "t1", "hi", "--key", "bad\nkey"],
            &["send", "t1", "--mode", "queue"],
            &[
                "send",
                "t1",
                "--mode",
                "steer",
                "--if-guard",
                "0x1",
                "--force",
            ],
        ] {
            assert!(parse_args(&vecs(bad)).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn parses_agent_queue_subcommands_and_rejects_bad_flags() {
        assert_eq!(
            parse_args(&vecs(&[
                "queue", "list", "t1", "--all", "--limit", "50", "--json"
            ]))
            .expect("queue list")
            .action,
            AgentAction::Queue(QueueAction::Read(QueueReadAction::List {
                addr: addr("t1"),
                all: true,
                limit: 50,
            }))
        );
        assert_eq!(
            parse_args(&vecs(&["queue", "get", "t1", "42"]))
                .expect("queue get")
                .action,
            AgentAction::Queue(QueueAction::Read(QueueReadAction::Get {
                addr: addr("t1"),
                id: 42,
            }))
        );
        assert_eq!(
            parse_args(&vecs(&["queue", "add", "t1", "next", "--key", "q-1"]))
                .expect("queue add")
                .action,
            AgentAction::Queue(QueueAction::Live(QueueLiveAction::Add {
                addr: addr("t1"),
                mode: AgentQueueMode::Queue,
                text: "next".to_string(),
                key: Some("q-1".to_string()),
                expected_guard: None,
                force: false,
            }))
        );
        assert_eq!(
            parse_args(&vecs(&["queue", "add", "t1", "--mode", "interrupt"]))
                .expect("queue add interrupt")
                .action,
            AgentAction::Queue(QueueAction::Live(QueueLiveAction::Add {
                addr: addr("t1"),
                mode: AgentQueueMode::Interrupt,
                text: String::new(),
                key: None,
                expected_guard: None,
                force: false,
            }))
        );
        assert_eq!(
            parse_args(&vecs(&["queue", "edit", "t1", "42", "updated"]))
                .expect("queue edit")
                .action,
            AgentAction::Queue(QueueAction::Db(QueueDbAction::Edit {
                addr: addr("t1"),
                id: 42,
                text: "updated".to_string(),
            }))
        );
        assert_eq!(
            parse_args(&vecs(&["queue", "reorder", "t1", "42", "--before", "10"]))
                .expect("queue reorder before")
                .action,
            AgentAction::Queue(QueueAction::Db(QueueDbAction::Reorder {
                addr: addr("t1"),
                id: 42,
                before_id: Some(10),
            }))
        );
        assert_eq!(
            parse_args(&vecs(&["queue", "reorder", "t1", "42", "--end"]))
                .expect("queue reorder end")
                .action,
            AgentAction::Queue(QueueAction::Db(QueueDbAction::Reorder {
                addr: addr("t1"),
                id: 42,
                before_id: None,
            }))
        );
    }

    #[test]
    fn parses_queue_promote_requeue_cancel_drain_and_rejects_invalid_flags() {
        assert_eq!(
            parse_args(&vecs(&[
                "queue",
                "promote",
                "t1",
                "42",
                "--if-guard",
                "0x5"
            ]))
            .expect("queue promote")
            .action,
            AgentAction::Queue(QueueAction::Live(QueueLiveAction::Promote {
                addr: addr("t1"),
                id: 42,
                expected_guard: Some(ScreenGuard::from_raw(0x5)),
                force: false,
            }))
        );
        assert_eq!(
            parse_args(&vecs(&["queue", "requeue", "t1", "42"]))
                .expect("queue requeue")
                .action,
            AgentAction::Queue(QueueAction::Db(QueueDbAction::Requeue {
                addr: addr("t1"),
                id: 42,
            }))
        );
        assert_eq!(
            parse_args(&vecs(&["queue", "cancel", "t1", "42"]))
                .expect("queue cancel")
                .action,
            AgentAction::Queue(QueueAction::Db(QueueDbAction::Cancel {
                addr: addr("t1"),
                id: 42,
            }))
        );
        assert_eq!(
            parse_args(&vecs(&["queue", "drain", "t1", "--force"]))
                .expect("queue drain")
                .action,
            AgentAction::Queue(QueueAction::Live(QueueLiveAction::Drain {
                addr: addr("t1"),
                expected_guard: None,
                force: true,
            }))
        );
        for bad in [
            &["queue"][..],
            &["queue", "unknown"],
            &["queue", "list", "t1", "--limit", "501"],
            &["queue", "get", "t1", "0"],
            &["queue", "requeue", "t1", "0"],
            &["queue", "requeue", "t1", "42", "extra"],
            &["queue", "reorder", "t1", "5"],
            &["queue", "reorder", "t1", "5", "--before", "5"],
            &["queue", "reorder", "t1", "5", "--before", "2", "--end"],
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

    #[test]
    fn formats_agent_queue_outputs_human() {
        use spawn_core::agent_queue::AgentQueueStatus;

        let item = AgentQueueItem {
            id: 7,
            terminal_address: "t1".to_string(),
            agent_id: "agent_1".to_string(),
            session_id: "session_1".to_string(),
            managed_session_id: None,
            idempotency_key: "k-7".to_string(),
            mode: AgentQueueMode::Queue,
            text: "check status".to_string(),
            position: 1024,
            status: AgentQueueStatus::Queued,
            principal: "owner".to_string(),
            revision: 1,
            error: None,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
            claimed_at_ms: None,
            lease_ms: 60_000,
            delivered_at_ms: None,
        };
        let list = AgentQueueList {
            address: "t1".to_string(),
            count: 1,
            queued_count: 1,
            items: vec![item.clone()],
        };
        let rendered_list = format_queue_list_human(&list);
        assert!(
            rendered_list.contains("terminal=t1 count=1 queued=1"),
            "{rendered_list}"
        );
        assert!(
            rendered_list.contains("#7 [queued] mode=queue"),
            "{rendered_list}"
        );
        let busy_drain = format_drain_outcome_human(&AgentQueueDrainOutcome {
            drained: false,
            reason: Some("agent_busy".to_string()),
            item: None,
            delivery: None,
        });
        assert_eq!(busy_drain, "drained=false reason=agent_busy");
        let dispatch_str = format_dispatch_outcome_human(&AgentQueueDispatchOutcome {
            item,
            replayed: true,
            dispatched: false,
            delivery: None,
            interrupt: None,
        });
        assert!(
            dispatch_str.contains("dispatched=false replayed=true #7"),
            "{dispatch_str}"
        );
    }

    fn mock_universal_carrier_list_json() -> Vec<u8> {
        use spawn_node_proto::terminal_bridge::NodeTerminalSummary;
        use std::collections::BTreeMap;

        let mk =
            |local: &str, carrier: AgentCarrier, control_mode: AgentControlMode, agent: &str| {
                NodeTerminalSummary {
                    local: local.to_string(),
                    name: None,
                    origin: TerminalOrigin::External,
                    carrier,
                    control_mode,
                    state: TerminalLiveState::Live { pid: Some(700) },
                    cwd: "/work".to_string(),
                    title: format!("{agent} on {local}"),
                    argv: vec![agent.to_string()],
                    labels: BTreeMap::new(),
                    cols: 80,
                    rows: 24,
                    agent: Some(agent.to_string()),
                    agent_status: spawn_core::port::AgentStatus::Idle,
                    session: None,
                    telemetry: None,
                    turn: 0,
                    keep: false,
                }
                .to_discovered("n252")
            };
        let list = vec![
            mk(
                "tmux-default-p4",
                AgentCarrier::TmuxPane {
                    socket: None,
                    pane_id: "%4".to_string(),
                    target: Some("main:0.0".to_string()),
                },
                AgentControlMode::ObserveWithTtyd {
                    target_kind: "tmux_attach".to_string(),
                },
                "claude",
            ),
            mk(
                "t3-abc",
                AgentCarrier::T3Thread {
                    thread_id: "abc".to_string(),
                    link: None,
                },
                AgentControlMode::ObserveOnly { reason: None },
                "gemini",
            ),
            mk(
                "proc-700",
                AgentCarrier::BareProcess {
                    start_id: Some("100".to_string()),
                    entrypoint: Some("cli".to_string()),
                },
                AgentControlMode::ObserveOnly { reason: None },
                "codex",
            ),
            mk(
                "ctr-c1",
                AgentCarrier::ContainerProcess {
                    runtime: "docker".to_string(),
                    container: "c1".to_string(),
                },
                AgentControlMode::ObserveOnly { reason: None },
                "claude",
            ),
        ];
        serde_json::to_vec(&json!({ "terminals": list })).unwrap()
    }

    fn spawn_mock_universal_bridge(listener: std::net::TcpListener) -> std::thread::JoinHandle<()> {
        use spawn_node_proto::terminal_bridge::RemoteRawSnapshot;
        use std::io::{Read as _, Write as _};

        std::thread::spawn(move || {
            for step in 0..2 {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut raw = [0u8; 4096];
                let _ = sock.read(&mut raw);
                let body_bytes = if step == 0 {
                    mock_universal_carrier_list_json()
                } else {
                    let raw_snap = RemoteRawSnapshot {
                        local: "t3-abc".to_string(),
                        origin: TerminalOrigin::External,
                        state: TerminalLiveState::Live { pid: Some(700) },
                        cols: 80,
                        rows: 24,
                        title: Some("gemini on t3-abc".to_string()),
                        raw_vt: None,
                        raw_text: Some("remote t3 summary output".to_string()),
                        how: Some("t3_mcp".to_string()),
                        complete: true,
                        why: None,
                        osc_status: None,
                        agent: Some("gemini".to_string()),
                        agent_status: spawn_core::port::AgentStatus::Idle,
                        turn: 1,
                    };
                    serde_json::to_vec(&raw_snap).unwrap()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body_bytes.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
                sock.write_all(&body_bytes).unwrap();
            }
        })
    }

    #[test]
    fn agent_ls_and_snapshot_surface_remote_universal_carriers_via_bridge() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "agent-cmd-bridge-test-token-0123456789";
        let server = spawn_mock_universal_bridge(listener);

        let bridge = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config::SecretString::new(token),
        })
        .unwrap();
        let missing = std::env::temp_dir().join(format!(
            "spawn-agent-cmd-missing-{}.sock",
            std::process::id()
        ));
        let explicit_missing = SocketArg::Explicit(missing);

        let listed = list_terminals_with_bridge(&explicit_missing, false, Some(&bridge)).unwrap();
        assert_eq!(listed.len(), 4);
        let human = format_ls_human(&listed);
        for want in [
            "n252/tmux-default-p4",
            "tmux(ttyd)",
            "n252/t3-abc",
            "t3(ro)",
            "n252/proc-700",
            "proc(ro)",
            "n252/ctr-c1",
            "ctr(ro)",
        ] {
            assert!(human.contains(want), "human output missing {want}: {human}");
        }
        let json_out = json!({ "agents": listed, "count": listed.len() }).to_string();
        assert!(json_out.contains("\"t3_thread\"") && json_out.contains("\"bare_process\""));

        let snap_addr = TerminalAddress::parse("n252/t3-abc").unwrap();
        let snap = snapshot_with_bridge(&explicit_missing, &snap_addr, Some(&bridge)).unwrap();
        assert_eq!(snap.address(), "n252/t3-abc");
        assert!(snap.plain_text().contains("remote t3 summary output"));

        server.join().unwrap();
    }

    fn spawn_mock_events_and_action_bridge(
        listener: std::net::TcpListener,
    ) -> std::thread::JoinHandle<()> {
        use spawn_node_proto::terminal_bridge::RemoteRawSnapshot;
        use std::io::{Read as _, Write as _};

        std::thread::spawn(move || {
            for step in 0..2 {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let (status, body) = if step == 0 {
                    let raw = RemoteRawSnapshot {
                        local: "t3-abc".to_string(),
                        origin: TerminalOrigin::External,
                        state: TerminalLiveState::Live { pid: Some(701) },
                        cols: 80,
                        rows: 24,
                        title: Some("gemini on t3-abc".to_string()),
                        raw_vt: None,
                        raw_text: Some(
                            "[user_message] ping\n\n[assistant_message] pong".to_string(),
                        ),
                        how: Some("t3_mcp".to_string()),
                        complete: true,
                        why: None,
                        osc_status: None,
                        agent: Some("gemini".to_string()),
                        agent_status: spawn_core::port::AgentStatus::Idle,
                        turn: 1,
                    };
                    (200u16, serde_json::to_vec(&raw).unwrap())
                } else {
                    (
                        409u16,
                        serde_json::to_vec(&json!({
                            "error": "observe-only external agent does not accept remote action"
                        }))
                        .unwrap(),
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
                sock.write_all(&body).unwrap();
            }
        })
    }

    #[test]
    fn agent_events_and_action_route_through_bridge() {
        use spawn_core::agent_events::EventFidelity;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = spawn_mock_events_and_action_bridge(listener);

        let bridge = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{addr}"),
            token: crate::config::SecretString::new("agent-cmd-events-test-token-0123456"),
        })
        .unwrap();
        let missing = std::env::temp_dir().join(format!(
            "spawn-agent-cmd-ev-missing-{}.sock",
            std::process::id()
        ));
        let explicit_missing = SocketArg::Explicit(missing);

        let src = resolve_events_source(&explicit_missing, "n252/t3-abc", Some(&bridge)).unwrap();
        let report = src.events_since("n252/t3-abc", 20, None).unwrap();
        assert_eq!(report.fidelity, EventFidelity::ScreenOnly);
        assert_eq!(report.count, 1);
        assert!(report.latest_key.is_none());

        let act = TuiAction::Interrupt { timeout_ms: None };
        let err = execute_action_with_bridge(&explicit_missing, "n252/t3-abc", &act, Some(&bridge))
            .unwrap_err();
        assert!(err.contains("409"), "expected 409 bridge error, got: {err}");

        server.join().unwrap();
    }

    fn spawn_mock_herdr_ambiguous_uds(
        sock_path: &std::path::Path,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::thread::JoinHandle<()> {
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::Ordering;

        let listener = UnixListener::bind(sock_path).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let reader = std::io::BufReader::new(&stream);
                for line in reader.lines().map_while(Result::ok) {
                    if line.is_empty() {
                        break;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let result = match req["method"].as_str().unwrap_or_default() {
                        "hello" => json!({ "generation": 1, "framed": false }),
                        "terminal.get" => json!({
                            "address": req["params"]["terminal"],
                            "labels": {},
                            "state": "live",
                            "pid": 1,
                            "cols": 80,
                            "rows": 24,
                            "title": "ambiguous"
                        }),
                        other => panic!("unexpected rpc method {other}"),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = (&stream).write_all(format!("{resp}\n").as_bytes());
                }
            }
        })
    }

    #[test]
    fn local_ambiguous_address_never_falls_back_to_gateway_bridge() {
        use std::net::TcpListener;
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        assert!(!can_fallback_to_gateway(GlobalErrorKind::AmbiguousAddress));
        assert!(!can_fallback_to_gateway(GlobalErrorKind::ForbiddenExternal));
        assert!(can_fallback_to_gateway(GlobalErrorKind::NotFound));
        assert!(can_fallback_to_gateway(GlobalErrorKind::Unavailable));

        let dir = std::env::temp_dir().join(format!("spawn-agent-ambig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s1 = dir.join("s1.sock");
        let s2 = dir.join("s2.sock");
        let stop = Arc::new(AtomicBool::new(false));
        let h1 = spawn_mock_herdr_ambiguous_uds(&s1, Arc::clone(&stop));
        let h2 = spawn_mock_herdr_ambiguous_uds(&s2, Arc::clone(&stop));

        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_addr = tcp.local_addr().unwrap();
        tcp.set_nonblocking(true).unwrap();
        let bridge_hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&bridge_hits);
        let stop_bg = Arc::clone(&stop);
        let tcp_srv = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                if tcp.accept().is_ok() {
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });
        let bridge = GatewayBridgeClient::from_config(crate::config::GatewayAdminBridgeConfig {
            url: format!("http://{tcp_addr}"),
            token: crate::config::SecretString::new("agent-cmd-ambig-test-token-0123456"),
        })
        .unwrap();

        let scope = SocketScope::Discovered(vec![s1.clone(), s2.clone()]);
        let act = TuiAction::Interrupt { timeout_ms: None };
        let act_err =
            execute_action_with_scope_and_bridge(Ok(scope.clone()), "n252/t1", &act, Some(&bridge))
                .unwrap_err();
        let ev_err =
            match resolve_events_source_with_scope(Ok(scope.clone()), "n252/t1", Some(&bridge)) {
                Ok(_) => panic!("expected AmbiguousAddress error on events"),
                Err(err) => err,
            };
        let addr = TerminalAddress::parse("n252/t1").unwrap();
        let snap_err = snapshot_with_scope_and_bridge(Ok(scope), &addr, Some(&bridge)).unwrap_err();
        for err in [&act_err, &ev_err, &snap_err] {
            assert!(err.contains("ambiguous_address"), "got: {err}");
        }
        assert_eq!(bridge_hits.load(Ordering::SeqCst), 0);

        stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&s1);
        let _ = UnixStream::connect(&s2);
        h1.join().unwrap();
        h2.join().unwrap();
        tcp_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
