//! Host-side second witness for embedded `herdr-core` sessions:
//! `/proc` process-tree verification, screen rule matching, and optional OSC 7501 status.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::Path;

use spawn_core::agent_events::{AgentEngine, ProcessNode, ProcessTreeTelemetry};
use spawn_core::port::{AgentReading, AgentStatus};
use spawn_core::screen::{
    ScreenState, drop_agy_account_lines, is_agy_trust_dialog, is_trust_dialog, read_agy_screen,
    read_claude_screen,
};

use crate::terminal_support::proc_stat_after_comm;

const INTERPRETERS: [&str; 11] = [
    "sh", "bash", "dash", "zsh", "env", "node", "nodejs", "bun", "deno", "python", "python3",
];
const MAX_PROCESS_TREE_NODES: usize = 32;
const MAX_CMDLINE_CHARS: usize = 160;
const IGNORE_LEAF_COMMS: &[&str] = &[
    "sh", "bash", "dash", "zsh", "fish", "sleep", "cat", "tail", "env", "timeout",
];

type WitnessOutcome = (AgentStatus, Option<&'static str>, bool);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OscStatus {
    pub state: String,
    pub kind: Option<String>,
    pub progress: Option<u8>,
    pub app: String,
    pub title: String,
    pub msg: String,
}

impl OscStatus {
    pub(crate) fn from_json(value: &serde_json::Value) -> Option<Self> {
        let str_or_empty = |k| {
            value
                .get(k)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Some(Self {
            state: value.get("state")?.as_str()?.to_string(),
            kind: value
                .get("kind")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            progress: value
                .get("progress")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u8::try_from(v).ok()),
            app: str_or_empty("app"),
            title: str_or_empty("title"),
            msg: str_or_empty("msg"),
        })
    }
}

fn engine_manifest(engine: &AgentEngine) -> &'static str {
    match engine {
        AgentEngine::Agy {} => "host-witness:agy-2026.10.05.1",
        AgentEngine::Claude {} => "host-witness:claude-1",
        AgentEngine::Codex {} => "host-witness:codex-1",
        AgentEngine::OpenCode {} => "host-witness:opencode-1",
        AgentEngine::Gemini {} => "host-witness:gemini-1",
        AgentEngine::Generic { .. } => "host-witness:generic-1",
    }
}

pub(crate) fn no_agent() -> AgentReading {
    AgentReading {
        agent: None,
        status: AgentStatus::Unknown,
        rule: None,
        blocker_visible: false,
        session: None,
        seq: 0,
        manifest: None,
    }
}

fn classify_process(comm: &str, argv: &[String]) -> Option<AgentEngine> {
    if let Some(agent) = AgentEngine::from_binary_name(comm) {
        return Some(agent);
    }
    let base = path_basename(argv.first()?)?;
    if let Some(agent) = AgentEngine::from_binary_name(base) {
        return Some(agent);
    }
    INTERPRETERS
        .contains(&base)
        .then(|| interpreter_target(argv).and_then(AgentEngine::from_binary_name))
        .flatten()
}

fn path_basename(arg: &str) -> Option<&str> {
    (!arg.is_empty())
        .then(|| Path::new(arg).file_name()?.to_str())
        .flatten()
}

fn interpreter_target(argv: &[String]) -> Option<&str> {
    for arg in argv.iter().skip(1) {
        if arg == "--" || (arg.contains('=') && !arg.contains('/')) {
            continue;
        }
        if arg.starts_with('-') {
            if matches!(arg.as_str(), "-c" | "-e" | "--eval")
                || arg.chars().skip(1).any(|c| c == 'c')
            {
                return None;
            }
            continue;
        }
        return path_basename(arg);
    }
    None
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ProcSnapshot {
    children: BTreeMap<u32, Vec<u32>>,
    stats: BTreeMap<u32, (char, u32)>,
}

impl ProcSnapshot {
    pub(crate) fn capture() -> Self {
        let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        let mut stats = BTreeMap::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Self::default();
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if let Some((state, ppid)) = read_proc_stat(pid)
                && state != 'Z'
            {
                stats.insert(pid, (state, ppid));
                children.entry(ppid).or_default().push(pid);
            }
        }
        Self { children, stats }
    }

    pub(crate) fn tree_pids(&self, leader_pid: u32) -> Vec<u32> {
        if leader_pid <= 1 || !self.stats.contains_key(&leader_pid) {
            return Vec::new();
        }
        let mut order = Vec::new();
        let mut queue = VecDeque::from([leader_pid]);
        let mut seen = HashSet::from([leader_pid]);
        while let Some(pid) = queue.pop_front() {
            order.push(pid);
            for &kid in self.children.get(&pid).into_iter().flatten() {
                if seen.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
        order
    }
}

pub(crate) fn inspect_process_tree_in(
    snapshot: &ProcSnapshot,
    leader_pid: u32,
) -> Option<ProcessTreeTelemetry> {
    let pids = snapshot.tree_pids(leader_pid);
    if pids.is_empty() {
        return None;
    }
    let mut processes = Vec::new();
    let mut argvs = Vec::new();
    for pid in pids.into_iter().take(MAX_PROCESS_TREE_NODES) {
        let Some(&(state, ppid)) = snapshot.stats.get(&pid) else {
            continue;
        };
        let (comm, argv) = read_proc_comm_argv(pid).unwrap_or_default();
        let command = format_sanitized_command(&comm, &argv);
        argvs.push(argv);
        processes.push(ProcessNode {
            pid,
            ppid,
            comm,
            state: state.to_string(),
            rss_kib: read_proc_rss_kib(pid),
            command,
        });
    }
    if processes.is_empty() {
        return None;
    }
    let total_rss_kib = processes.iter().map(|p| p.rss_kib).sum();
    let active_leaf_command = pick_active_leaf_command(leader_pid, &processes, &argvs);
    let process_count = processes.len();
    Some(ProcessTreeTelemetry {
        leader_pid,
        process_count,
        child_count: process_count.saturating_sub(1),
        total_rss_kib,
        active_leaf_command,
        processes,
    })
}

fn pick_active_leaf_command(
    leader_pid: u32,
    processes: &[ProcessNode],
    argvs: &[Vec<String>],
) -> Option<String> {
    let non_agent = processes.iter().zip(argvs).rev().find_map(|(n, argv)| {
        (n.pid != leader_pid
            && !IGNORE_LEAF_COMMS.contains(&n.comm.as_str())
            && classify_process(&n.comm, argv).is_none()
            && !n.command.is_empty())
        .then(|| n.command.clone())
    });
    non_agent.or_else(|| {
        processes.iter().zip(argvs).rev().find_map(|(n, argv)| {
            (classify_process(&n.comm, argv).is_some() && !n.command.is_empty())
                .then(|| n.command.clone())
        })
    })
}

fn read_proc_stat(pid: u32) -> Option<(char, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = proc_stat_after_comm(&stat)?.split_whitespace();
    Some((fields.next()?.chars().next()?, fields.next()?.parse().ok()?))
}

fn read_proc_rss_kib(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        })
        .unwrap_or(0)
}

fn format_sanitized_command(comm: &str, argv: &[String]) -> String {
    let raw = if argv.is_empty() {
        comm.to_string()
    } else {
        argv.join(" ")
    };
    let collapsed = spawn_core::redact::redact(&raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = collapsed.chars();
    let mut out: String = chars.by_ref().take(MAX_CMDLINE_CHARS).collect();
    if chars.next().is_some() {
        out.push_str("...");
    }
    out
}

fn read_proc_comm_argv(pid: u32) -> Option<(String, Vec<String>)> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim_end_matches(&['\n', '\r'][..]).to_string())
        .unwrap_or_default();
    let argv = std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()?
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    Some((comm, argv))
}

pub(crate) fn observe_in(
    snapshot: &ProcSnapshot,
    leader_pid: Option<u32>,
    raw_screen: &str,
    osc_status: Option<&OscStatus>,
) -> AgentReading {
    let Some(pid) = leader_pid else {
        return no_agent();
    };
    let Some(agent) = snapshot
        .tree_pids(pid)
        .into_iter()
        .find_map(|p| read_proc_comm_argv(p).and_then(|(c, a)| classify_process(&c, &a)))
    else {
        return no_agent();
    };
    witness_screen(&agent, raw_screen, osc_status)
}

pub(crate) fn observe(
    leader_pid: Option<u32>,
    raw_screen: &str,
    osc_status: Option<&OscStatus>,
) -> AgentReading {
    observe_in(&ProcSnapshot::capture(), leader_pid, raw_screen, osc_status)
}

fn witness_screen(
    agent: &AgentEngine,
    raw_screen: &str,
    osc_status: Option<&OscStatus>,
) -> AgentReading {
    let clean = drop_agy_account_lines(raw_screen);
    let (status, rule, blocker_visible) = match agent {
        AgentEngine::Agy {} => witness_agy(&clean, osc_status),
        AgentEngine::Claude {} => witness_cli(
            is_trust_dialog(&clean),
            read_claude_screen(&clean).state,
            "claude_busy",
            osc_status,
        ),
        AgentEngine::Codex {} => witness_cli(
            spawn_core::driver_codex::is_codex_trust_dialog(&clean) || is_trust_dialog(&clean),
            spawn_core::driver_codex::read_codex_screen(&clean).state,
            "codex_busy",
            osc_status,
        ),
        AgentEngine::OpenCode {} | AgentEngine::Gemini {} | AgentEngine::Generic { .. } => {
            if is_trust_dialog(&clean) {
                (AgentStatus::Blocked, Some("trust_prompt"), true)
            } else if let Some(osc) = osc_reading(osc_status) {
                osc
            } else if spawn_core::screen::is_choice_footer(&clean) {
                (AgentStatus::Blocked, Some("permission_prompt"), true)
            } else {
                (AgentStatus::Unknown, None, false)
            }
        }
    };
    AgentReading {
        agent: Some(agent.as_str().to_string()),
        status,
        rule: rule.map(str::to_string),
        blocker_visible,
        session: None,
        seq: 0,
        manifest: Some(engine_manifest(agent).to_string()),
    }
}

fn osc_active_or_idle(osc_status: Option<&OscStatus>) -> WitnessOutcome {
    match osc_reading(osc_status) {
        Some((status, rule, blocker))
            if matches!(status, AgentStatus::Working | AgentStatus::Blocked) =>
        {
            (status, rule, blocker)
        }
        _ => (AgentStatus::Idle, None, false),
    }
}

fn witness_cli(
    trust: bool,
    state: ScreenState,
    busy_rule: &'static str,
    osc_status: Option<&OscStatus>,
) -> WitnessOutcome {
    if trust {
        return (AgentStatus::Blocked, Some("trust_prompt"), true);
    }
    match state {
        ScreenState::Permission => (AgentStatus::Blocked, Some("permission_prompt"), true),
        ScreenState::Busy => (AgentStatus::Working, Some(busy_rule), false),
        ScreenState::Ready | ScreenState::Drafted | ScreenState::Error => {
            osc_active_or_idle(osc_status)
        }
        ScreenState::Unknown => {
            osc_reading(osc_status).unwrap_or((AgentStatus::Unknown, None, false))
        }
    }
}

fn witness_agy(clean: &str, osc_status: Option<&OscStatus>) -> WitnessOutcome {
    if is_agy_trust_dialog(clean) {
        return (AgentStatus::Blocked, Some("trust_prompt"), true);
    }
    let non_empty: Vec<&str> = clean
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let bottom = non_empty[non_empty.len().saturating_sub(2)..]
        .join("\n")
        .to_ascii_lowercase();
    if bottom.contains("navigate") && bottom.contains("tab amend") {
        return (AgentStatus::Blocked, Some("permission_prompt"), true);
    }
    if bottom.contains("navigate") && bottom.contains("esc skip") {
        return (AgentStatus::Blocked, Some("question_prompt"), true);
    }
    let screen = read_agy_screen(clean);
    match screen.state {
        ScreenState::Permission => (AgentStatus::Blocked, Some("permission_prompt"), true),
        ScreenState::Busy if screen.evidence.contains("? for shortcuts") => {
            match osc_reading(osc_status) {
                Some((AgentStatus::Working, rule, false)) => (AgentStatus::Working, rule, false),
                _ => (AgentStatus::Idle, None, false),
            }
        }
        ScreenState::Busy => (
            AgentStatus::Working,
            Some("esc_cancel_footer_working"),
            false,
        ),
        ScreenState::Ready | ScreenState::Drafted => osc_active_or_idle(osc_status),
        ScreenState::Error | ScreenState::Unknown => {
            osc_reading(osc_status).unwrap_or((AgentStatus::Unknown, None, false))
        }
    }
}

fn osc_reading(osc_status: Option<&OscStatus>) -> Option<WitnessOutcome> {
    let status = osc_status?;
    match status.state.as_str() {
        "working" => Some((AgentStatus::Working, Some("osc7501_working"), false)),
        "blocked" => {
            let rule = match status.kind.as_deref() {
                Some("question") => "question_prompt",
                Some("auth") => "auth_prompt",
                _ => "permission_prompt",
            };
            Some((AgentStatus::Blocked, Some(rule), true))
        }
        "idle" | "done" | "error" => Some((AgentStatus::Idle, None, false)),
        _ => None,
    }
}
