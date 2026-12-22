//! Native event-driven self-healer (Layer 1 in-process PG actions + Layer 2 on-demand stuck-doctor).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::command::{CommandAction, NamedKey, Submission};
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::port::CommandQueue as _;
use spawn_core::redact::redact;
use spawn_postgres::PostgresStore;

use crate::config::env_value;

const PRINCIPAL: &str = "spawn-self-heal";
const RESIDENT_AGENT: &str = "agent_resident_ops";
const RESIDENT_SESSION: &str = "session_resident_ops";
const SUPERVISOR_AGENT: &str = "agent_supervisor";
const SUPERVISOR_SESSION: &str = "session_supervisor";

pub(crate) const WORKING_STALE_MS: i64 = 1_800_000;
pub(crate) const WORKING_COOLDOWN_MS: i64 = 1_800_000;
const WORKING_STUCK_MIN: f64 = 0.75;

pub(crate) const SUPERVISOR_IDLE_MS: i64 = 900_000;
pub(crate) const SUPERVISOR_COOLDOWN_MS: i64 = 900_000;
const SUPERVISOR_STUCK_MIN: f64 = 0.70;

pub(crate) const PERSISTENT_STUCK_MS: i64 = 900_000;
pub(crate) const DEFAULT_DOCTOR_DWELL_MS: i64 = 180_000;
pub(crate) const DEFAULT_DOCTOR_COOLDOWN_MS: i64 = 3_600_000;
pub(crate) const DEFAULT_RESIDENT_COMPACT_TOKENS: i64 = 200_000;
pub(crate) const RESIDENT_COMPACT_COOLDOWN_MS: i64 = 1_800_000;
pub(crate) const DEFAULT_BLOCKED_TASK_DWELL_MS: i64 = 2_700_000;
const DEFAULT_AUTO_RESUME_MAX: u32 = 3;
const DEFAULT_DOCTOR_TIMEOUT: Duration = Duration::from_mins(5);
const PROMPT_LOG_TAIL_BYTES: usize = 1200;
const BUNDLE_LOG_TAIL_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum HealAction {
    InterruptWorkingResident {
        agent_id: String,
        session_id: String,
        idle_ms: i64,
        stuck: f64,
    },
    NudgeSupervisor {
        session_id: String,
        open_alerts: usize,
        summary: String,
    },
    TriggerStuckDoctor {
        incident: DoctorIncident,
    },
    CompactResidentContext {
        agent_id: String,
        session_id: String,
        context_tokens: i64,
    },
    CancelBlockedTask {
        task: BlockedTask,
        dwell_ms: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum DoctorIncident {
    MissionHalted {
        mission_id: i64,
        halt_event: i64,
        reason: String,
        latest_gate_reason: Option<String>,
        latest_gate_log_tail: Option<String>,
    },
    AgentStuckPersistent {
        session_id: String,
        alert_key: String,
        text: String,
    },
}

impl DoctorIncident {
    pub(crate) fn fingerprint(&self) -> String {
        match self {
            Self::MissionHalted {
                mission_id,
                halt_event,
                ..
            } => format!("doctor:mission_halted:{mission_id}:{halt_event}"),
            Self::AgentStuckPersistent { alert_key, .. } => {
                format!("doctor:agent_stuck:{alert_key}")
            }
        }
    }

    const fn kind(&self) -> &'static str {
        match self {
            Self::MissionHalted { .. } => "mission_halted",
            Self::AgentStuckPersistent { .. } => "agent_stuck_persistent",
        }
    }

    fn gate_evidence(&self) -> (Option<&str>, Option<&str>) {
        match self {
            Self::MissionHalted {
                latest_gate_reason,
                latest_gate_log_tail,
                ..
            } => (
                latest_gate_reason.as_deref(),
                latest_gate_log_tail.as_deref(),
            ),
            Self::AgentStuckPersistent { .. } => (None, None),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub(crate) doctor_dwell_ms: i64,
    pub(crate) doctor_cooldown_ms: i64,
    pub(crate) doctor_cmd: Option<String>,
    pub(crate) auto_resume_max: u32,
    pub(crate) state_dir: PathBuf,
    pub(crate) doctor_timeout: Duration,
    pub(crate) resident_compact_tokens: i64,
    pub(crate) blocked_task_dwell_ms: i64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            doctor_dwell_ms: DEFAULT_DOCTOR_DWELL_MS,
            doctor_cooldown_ms: DEFAULT_DOCTOR_COOLDOWN_MS,
            doctor_cmd: None,
            auto_resume_max: DEFAULT_AUTO_RESUME_MAX,
            state_dir: PathBuf::from("/tmp/spawn-state"),
            doctor_timeout: DEFAULT_DOCTOR_TIMEOUT,
            resident_compact_tokens: DEFAULT_RESIDENT_COMPACT_TOKENS,
            blocked_task_dwell_ms: DEFAULT_BLOCKED_TASK_DWELL_MS,
        }
    }
}

impl Config {
    pub(crate) fn from_env() -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let parse_i64 = |name: &str, default: i64, warnings: &mut Vec<String>| -> i64 {
            match env_value(name) {
                None => default,
                Some(raw) if raw.trim().is_empty() => default,
                Some(raw) => match raw.trim().parse::<i64>() {
                    Ok(v) if v >= 0 => v,
                    _ => {
                        warnings.push(format!("{name}: {raw:?} invalid; using {default}"));
                        default
                    }
                },
            }
        };
        let auto_resume_max = env_value("SPAWN_MISSION_AUTO_RESUME_MAX")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&v| v >= 1)
            .unwrap_or(DEFAULT_AUTO_RESUME_MAX);
        let doctor_cmd = env_value("SPAWN_STUCK_DOCTOR_CMD")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let state_dir = env_value("SPAWN_STATE_DIR")
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env_value("XDG_STATE_HOME")
                    .filter(|v| !v.trim().is_empty())
                    .map(|p| PathBuf::from(p).join("spawn"))
            })
            .or_else(|| {
                env_value("HOME")
                    .filter(|v| !v.trim().is_empty())
                    .map(|h| PathBuf::from(h).join(".local/state/spawn"))
            })
            .unwrap_or_else(|| PathBuf::from("/tmp/spawn-state"));
        let cfg = Self {
            doctor_dwell_ms: parse_i64(
                "SPAWN_STUCK_DOCTOR_DWELL_MS",
                DEFAULT_DOCTOR_DWELL_MS,
                &mut warnings,
            ),
            doctor_cooldown_ms: parse_i64(
                "SPAWN_STUCK_DOCTOR_COOLDOWN_MS",
                DEFAULT_DOCTOR_COOLDOWN_MS,
                &mut warnings,
            ),
            doctor_cmd,
            auto_resume_max,
            state_dir,
            doctor_timeout: DEFAULT_DOCTOR_TIMEOUT,
            resident_compact_tokens: parse_i64(
                "SPAWN_RESIDENT_COMPACT_TOKENS",
                DEFAULT_RESIDENT_COMPACT_TOKENS,
                &mut warnings,
            ),
            blocked_task_dwell_ms: parse_i64(
                "SPAWN_BLOCKED_TASK_DWELL_MS",
                DEFAULT_BLOCKED_TASK_DWELL_MS,
                &mut warnings,
            ),
        };
        (cfg, warnings)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct FleetMember {
    #[serde(default)]
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) engine: String,
    #[serde(default)]
    pub(crate) live: bool,
    #[serde(default)]
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) stuck: f64,
    #[serde(default)]
    pub(crate) ambiguity: Option<String>,
    #[serde(default)]
    pub(crate) last_event_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OpenAlert {
    pub(crate) key: String,
    #[serde(default = "default_alert_kind")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) subject: String,
    #[serde(default)]
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) fired_at_ms: i64,
    #[serde(default)]
    pub(crate) evidence: Value,
}

fn default_alert_kind() -> String {
    "alert".to_string()
}

fn default_unknown() -> String {
    "unknown".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GatedSnapshot {
    pub(crate) mission: i64,
    pub(crate) task: i64,
    #[serde(default)]
    pub(crate) event_id: i64,
    #[serde(default = "default_unknown")]
    pub(crate) verdict: String,
    #[serde(default)]
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) log_tail: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct HaltedMission {
    pub(crate) id: i64,
    #[serde(default)]
    pub(crate) paused: bool,
    #[serde(default)]
    pub(crate) auto_resume_count: u32,
    #[serde(default)]
    pub(crate) halt_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TriggerRecord {
    pub(crate) fingerprint: String,
    pub(crate) at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ResidentContext {
    pub(crate) session_id: String,
    pub(crate) context_tokens: i64,
    pub(crate) at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BlockedTask {
    pub(crate) task_id: i64,
    pub(crate) mission_id: i64,
    pub(crate) job_id: String,
    pub(crate) leased_at_ms: i64,
    #[serde(default)]
    pub(crate) detail: String,
}

/// One `rows` record: the row-level `state` gate plus the flattened alert payload.
#[derive(Deserialize)]
struct OpenAlertRow {
    #[serde(default)]
    state: String,
    #[serde(flatten)]
    alert: OpenAlert,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Snapshot {
    pub(crate) fleet: Vec<FleetMember>,
    pub(crate) open_alerts: Vec<OpenAlert>,
    pub(crate) latest_gated: Vec<GatedSnapshot>,
    pub(crate) halted_missions: Vec<HaltedMission>,
    pub(crate) triggers: Vec<TriggerRecord>,
    pub(crate) resident_context: Vec<ResidentContext>,
    pub(crate) blocked_tasks: Vec<BlockedTask>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NudgedHalt {
    event_id: i64,
    reason: String,
}

pub(crate) struct SelfHealer {
    config: Config,
    last_triggered: HashMap<String, i64>,
    last_nudged_halts: HashMap<i64, NudgedHalt>,
    doctor_in_flight: Arc<AtomicBool>,
    next_due_ms: Option<i64>,
}

impl SelfHealer {
    pub(crate) fn from_env() -> (Self, Vec<String>) {
        let (config, warnings) = Config::from_env();
        (Self::new(config), warnings)
    }

    pub(crate) fn new(config: Config) -> Self {
        Self {
            config,
            last_triggered: HashMap::new(),
            last_nudged_halts: HashMap::new(),
            doctor_in_flight: Arc::new(AtomicBool::new(false)),
            next_due_ms: None,
        }
    }

    pub(crate) fn due_ms(&self) -> Option<i64> {
        self.next_due_ms
    }

    pub(crate) fn check(
        &mut self,
        store: &PostgresStore,
        now_ms: i64,
    ) -> Result<Vec<String>, String> {
        let alerts_val = store
            .open_alert_rows()
            .map_err(|e| format!("open_alert_rows: {e}"))?;
        let open_alerts = parse_open_alerts(&alerts_val);
        let fleet_val = store.fleet_json().map_err(|e| format!("fleet_json: {e}"))?;
        let fleet = parse_fleet(&fleet_val);
        let resident_working = fleet.iter().any(|m| {
            m.live && m.session_id == RESIDENT_SESSION && m.state.eq_ignore_ascii_case("WORKING")
        });
        let perpetual_waiting = self.config.resident_compact_tokens > 0
            && fleet.iter().any(|m| {
                m.live
                    && matches!(m.session_id.as_str(), SUPERVISOR_SESSION | RESIDENT_SESSION)
                    && m.state.eq_ignore_ascii_case("WAITING")
            });
        if open_alerts.is_empty()
            && !resident_working
            && !perpetual_waiting
            && self.config.blocked_task_dwell_ms == 0
        {
            self.next_due_ms = None;
            return Ok(Vec::new());
        }
        let lookback = self
            .config
            .doctor_cooldown_ms
            .max(WORKING_COOLDOWN_MS)
            .max(SUPERVISOR_COOLDOWN_MS)
            .max(RESIDENT_COMPACT_COOLDOWN_MS)
            .saturating_add(PERSISTENT_STUCK_MS);
        let ctx_val = store
            .self_heal_context(now_ms.saturating_sub(lookback))
            .map_err(|e| format!("self_heal_context: {e}"))?;
        let snapshot = Snapshot {
            fleet,
            open_alerts,
            latest_gated: parse_latest_gated(&ctx_val),
            halted_missions: parse_halted_missions(&ctx_val),
            triggers: parse_triggers(&ctx_val),
            resident_context: parse_rows(&ctx_val["resident_context"]),
            blocked_tasks: parse_rows(&ctx_val["blocked_tasks"]),
        };
        let (actions, due) = self.plan(&snapshot, now_ms);
        self.next_due_ms = due;
        let mut lines = Vec::new();
        for action in actions {
            match self.execute(store, &snapshot, &action, now_ms) {
                Ok(Some(line)) => lines.push(line),
                Ok(None) => {}
                Err(err) => lines.push(format!("[self-heal] error: {err}")),
            }
        }
        Ok(lines)
    }

    pub(crate) fn plan(
        &mut self,
        snapshot: &Snapshot,
        now_ms: i64,
    ) -> (Vec<HealAction>, Option<i64>) {
        self.hydrate_triggers(&snapshot.triggers);
        let mut actions = Vec::new();
        let mut due: Option<i64> = None;
        let mut bump = |at: i64| {
            due = Some(due.map_or(at, |cur| cur.min(at)));
        };

        if let Some(action) = self.plan_working_resident(snapshot, now_ms, &mut bump) {
            actions.push(action);
        }
        if let Some(action) = self.plan_supervisor_nudge(snapshot, now_ms, &mut bump) {
            actions.push(action);
        }
        self.plan_mission_halted_doctors(snapshot, now_ms, &mut actions, &mut bump);
        self.plan_persistent_stuck_doctors(snapshot, now_ms, &mut actions, &mut bump);
        self.plan_resident_compactions(snapshot, now_ms, &mut actions, &mut bump);
        self.plan_blocked_task_timeouts(snapshot, now_ms, &mut actions, &mut bump);
        (actions, due)
    }

    fn hydrate_triggers(&mut self, triggers: &[TriggerRecord]) {
        for tr in triggers {
            self.last_triggered
                .entry(tr.fingerprint.clone())
                .and_modify(|at| *at = (*at).max(tr.at_ms))
                .or_insert(tr.at_ms);
        }
    }

    fn cooldown_ready(&self, fingerprint: &str, now_ms: i64, cooldown_ms: i64) -> Result<(), i64> {
        match self.last_triggered.get(fingerprint).copied() {
            Some(last) if now_ms.saturating_sub(last) < cooldown_ms => {
                Err(last.saturating_add(cooldown_ms))
            }
            _ => Ok(()),
        }
    }

    fn plan_working_resident(
        &self,
        snapshot: &Snapshot,
        now_ms: i64,
        bump: &mut impl FnMut(i64),
    ) -> Option<HealAction> {
        let member = snapshot
            .fleet
            .iter()
            .find(|m| m.session_id == RESIDENT_SESSION || m.agent_id == RESIDENT_AGENT)?;
        if !member.live || !member.state.eq_ignore_ascii_case("WORKING") {
            return None;
        }
        let wedged =
            member.stuck >= WORKING_STUCK_MIN || member.ambiguity.as_deref() == Some("quiet_live");
        if !wedged {
            return None;
        }
        let last_ms = member.last_event_at_ms?;
        let idle_ms = now_ms.saturating_sub(last_ms);
        if idle_ms < WORKING_STALE_MS {
            bump(last_ms.saturating_add(WORKING_STALE_MS));
            return None;
        }
        let fp = resident_escape_fp(&member.session_id);
        if let Err(next) = self.cooldown_ready(&fp, now_ms, WORKING_COOLDOWN_MS) {
            bump(next);
            return None;
        }
        Some(HealAction::InterruptWorkingResident {
            agent_id: member.agent_id.clone(),
            session_id: member.session_id.clone(),
            idle_ms,
            stuck: member.stuck,
        })
    }

    fn actionable_alerts_for_supervisor<'a>(&self, snapshot: &'a Snapshot) -> Vec<&'a OpenAlert> {
        snapshot
            .open_alerts
            .iter()
            .filter(|a| {
                if a.kind == "unverified_landings" {
                    return false;
                }
                if a.kind == "agent_stuck" && a.subject == SUPERVISOR_SESSION {
                    return false;
                }
                if a.kind == "mission_halted" {
                    let Some((mid, event_id, reason)) = parse_mission_halted(a) else {
                        return false;
                    };
                    return match self.last_nudged_halts.get(&mid) {
                        Some(prev) => event_id > prev.event_id || reason != prev.reason,
                        None => true,
                    };
                }
                true
            })
            .collect()
    }

    fn plan_supervisor_nudge(
        &self,
        snapshot: &Snapshot,
        now_ms: i64,
        bump: &mut impl FnMut(i64),
    ) -> Option<HealAction> {
        let sup = snapshot
            .fleet
            .iter()
            .find(|m| m.session_id == SUPERVISOR_SESSION)?;
        if !sup.live || !sup.state.eq_ignore_ascii_case("WAITING") {
            return None;
        }
        let has_stuck_alert = snapshot
            .open_alerts
            .iter()
            .any(|a| a.kind == "agent_stuck" && a.subject == SUPERVISOR_SESSION);
        if !has_stuck_alert {
            return None;
        }
        let idle_ms = sup.last_event_at_ms.map(|ms| now_ms.saturating_sub(ms));
        let wedged = sup.stuck >= SUPERVISOR_STUCK_MIN
            || (sup.ambiguity.as_deref() == Some("turn_stopped_idle")
                && idle_ms.is_some_and(|ms| ms >= SUPERVISOR_IDLE_MS));
        if !wedged {
            if sup.ambiguity.as_deref() == Some("turn_stopped_idle")
                && let Some(last) = sup.last_event_at_ms
            {
                bump(last.saturating_add(SUPERVISOR_IDLE_MS));
            }
            return None;
        }
        let actionable = self.actionable_alerts_for_supervisor(snapshot);
        if actionable.is_empty() {
            return None;
        }
        let fp = supervisor_nudge_fp(&sup.session_id);
        if let Err(next) = self.cooldown_ready(&fp, now_ms, SUPERVISOR_COOLDOWN_MS) {
            bump(next);
            return None;
        }
        let summary = build_supervisor_summary(sup, &actionable, &snapshot.latest_gated, idle_ms);
        Some(HealAction::NudgeSupervisor {
            session_id: sup.session_id.clone(),
            open_alerts: actionable.len(),
            summary,
        })
    }

    fn plan_mission_halted_doctors(
        &self,
        snapshot: &Snapshot,
        now_ms: i64,
        actions: &mut Vec<HealAction>,
        bump: &mut impl FnMut(i64),
    ) {
        for alert in snapshot
            .open_alerts
            .iter()
            .filter(|a| a.kind == "mission_halted")
        {
            let Some((mission_id, halt_event, reason)) = parse_mission_halted(alert) else {
                continue;
            };
            let hm = snapshot.halted_missions.iter().find(|m| m.id == mission_id);
            if hm.is_some_and(|m| m.paused) {
                continue;
            }
            let auto_exhausted =
                hm.is_some_and(|m| m.auto_resume_count >= self.config.auto_resume_max);
            let halt_at = hm.and_then(|m| m.halt_at_ms).unwrap_or(alert.fired_at_ms);
            let halted_for = now_ms.saturating_sub(halt_at);
            if !auto_exhausted && halted_for < self.config.doctor_dwell_ms {
                bump(halt_at.saturating_add(self.config.doctor_dwell_ms));
                continue;
            }
            let gated = latest_gate_for(&snapshot.latest_gated, Some(mission_id));
            let incident = DoctorIncident::MissionHalted {
                mission_id,
                halt_event,
                reason: redact(&reason),
                latest_gate_reason: gated.map(|g| redact(&g.reason)),
                latest_gate_log_tail: gated
                    .filter(|g| !g.log_tail.is_empty())
                    .map(|g| bounded_redacted_tail(&g.log_tail, BUNDLE_LOG_TAIL_BYTES)),
            };
            if let Err(next) = self.cooldown_ready(
                &incident.fingerprint(),
                now_ms,
                self.config.doctor_cooldown_ms,
            ) {
                bump(next);
                continue;
            }
            actions.push(HealAction::TriggerStuckDoctor { incident });
        }
    }

    fn plan_persistent_stuck_doctors(
        &self,
        snapshot: &Snapshot,
        now_ms: i64,
        actions: &mut Vec<HealAction>,
        bump: &mut impl FnMut(i64),
    ) {
        for alert in snapshot
            .open_alerts
            .iter()
            .filter(|a| a.kind == "agent_stuck")
        {
            let session_id = &alert.subject;
            let l1_at = [
                supervisor_nudge_fp(session_id),
                resident_escape_fp(session_id),
            ]
            .into_iter()
            .filter_map(|fp| self.last_triggered.get(&fp).copied())
            .max();
            let Some(nudged_at) = l1_at else {
                continue;
            };
            if nudged_at < alert.fired_at_ms {
                continue;
            }
            if session_id == SUPERVISOR_SESSION
                && !snapshot.open_alerts.iter().any(|a| {
                    a.kind != "unverified_landings"
                        && !(a.kind == "agent_stuck" && a.subject == SUPERVISOR_SESSION)
                })
            {
                continue;
            }
            let waited = now_ms.saturating_sub(nudged_at);
            if waited < PERSISTENT_STUCK_MS {
                bump(nudged_at.saturating_add(PERSISTENT_STUCK_MS));
                continue;
            }
            let incident = DoctorIncident::AgentStuckPersistent {
                session_id: session_id.clone(),
                alert_key: alert.key.clone(),
                text: redact(&alert.text),
            };
            if let Err(next) = self.cooldown_ready(
                &incident.fingerprint(),
                now_ms,
                self.config.doctor_cooldown_ms,
            ) {
                bump(next);
                continue;
            }
            actions.push(HealAction::TriggerStuckDoctor { incident });
        }
    }

    fn plan_resident_compactions(
        &self,
        snapshot: &Snapshot,
        now_ms: i64,
        actions: &mut Vec<HealAction>,
        bump: &mut impl FnMut(i64),
    ) {
        if self.config.resident_compact_tokens <= 0 {
            return;
        }
        for m in &snapshot.fleet {
            let is_perpetual =
                matches!(m.session_id.as_str(), SUPERVISOR_SESSION | RESIDENT_SESSION);
            let is_claude = m.engine.is_empty() || m.engine.eq_ignore_ascii_case("claude");
            if !m.live || !m.state.eq_ignore_ascii_case("WAITING") || !is_perpetual || !is_claude {
                continue;
            }
            let Some(ctx) = snapshot.resident_context.iter().find(|c| {
                c.session_id == m.session_id
                    && c.context_tokens >= self.config.resident_compact_tokens
            }) else {
                continue;
            };
            let fp = resident_compact_fp(&m.session_id);
            if self
                .last_triggered
                .get(&fp)
                .is_some_and(|&last| ctx.at_ms <= last)
            {
                continue;
            }
            match self.cooldown_ready(&fp, now_ms, RESIDENT_COMPACT_COOLDOWN_MS) {
                Err(next) => bump(next),
                Ok(()) => actions.push(HealAction::CompactResidentContext {
                    agent_id: m.agent_id.clone(),
                    session_id: m.session_id.clone(),
                    context_tokens: ctx.context_tokens,
                }),
            }
        }
    }

    fn plan_blocked_task_timeouts(
        &self,
        snapshot: &Snapshot,
        now_ms: i64,
        actions: &mut Vec<HealAction>,
        bump: &mut impl FnMut(i64),
    ) {
        if self.config.blocked_task_dwell_ms <= 0 {
            return;
        }
        for bt in &snapshot.blocked_tasks {
            let dwell_ms = now_ms.saturating_sub(bt.leased_at_ms);
            if dwell_ms < self.config.blocked_task_dwell_ms {
                bump(
                    bt.leased_at_ms
                        .saturating_add(self.config.blocked_task_dwell_ms),
                );
                continue;
            }
            if !self
                .last_triggered
                .contains_key(&blocked_task_fp(bt.task_id, &bt.job_id))
            {
                actions.push(HealAction::CancelBlockedTask {
                    task: BlockedTask {
                        detail: redact(&bt.detail),
                        ..bt.clone()
                    },
                    dwell_ms,
                });
            }
        }
    }

    fn exec_compact_resident(
        &mut self,
        store: &PostgresStore,
        agent_id: &str,
        session_id: &str,
        context_tokens: i64,
        now_ms: i64,
    ) -> Result<Option<String>, String> {
        let key = format!(
            "self-heal-compact-{session_id}-{}",
            now_ms / RESIDENT_COMPACT_COOLDOWN_MS.max(1)
        );
        let action = CommandAction::Input {
            text: "/compact".into(),
            tags: Vec::new(),
        };
        submit_command(store, agent_id, session_id, &key, action)?;
        self.record_trigger(
            store,
            &resident_compact_fp(session_id),
            "context_bloat",
            "compact_resident_context",
            now_ms,
        )?;
        Ok(Some(format!(
            "[self-heal] compacted {session_id} ({context_tokens} context tokens)"
        )))
    }

    fn exec_cancel_blocked_task(
        &mut self,
        store: &PostgresStore,
        task: &BlockedTask,
        dwell_ms: i64,
        now_ms: i64,
    ) -> Result<Option<String>, String> {
        store
            .task_cancel(task.task_id)
            .map_err(|e| format!("task_cancel {}: {e}", task.task_id))?;
        let fp = blocked_task_fp(task.task_id, &task.job_id);
        self.record_trigger(
            store,
            &fp,
            "blocked_task_timeout",
            "cancel_blocked_task",
            now_ms,
        )?;
        Ok(Some(format!(
            "[self-heal] cancelled zombie blocked task #{} (mission #{}, job {}, dwell {} min): {}",
            task.task_id,
            task.mission_id,
            task.job_id,
            dwell_ms / 60_000,
            task.detail
        )))
    }

    fn exec_trigger_doctor(
        &mut self,
        store: &PostgresStore,
        snapshot: &Snapshot,
        incident: &DoctorIncident,
        now_ms: i64,
    ) -> Result<Option<String>, String> {
        let fp = incident.fingerprint();
        match self.dispatch_doctor(incident, snapshot, now_ms)? {
            DoctorDispatch::Busy {} => Ok(Some(format!(
                "[self-heal] doctor_busy kind={} fingerprint={fp}",
                incident.kind()
            ))),
            DoctorDispatch::LoggedOnly {} => {
                self.record_trigger(store, &fp, incident.kind(), "trigger_stuck_doctor", now_ms)?;
                Ok(Some(format!(
                    "[self-heal] doctor_needed kind={} fingerprint={fp}",
                    incident.kind()
                )))
            }
            DoctorDispatch::Spawned { bundle } => {
                self.record_trigger(store, &fp, incident.kind(), "trigger_stuck_doctor", now_ms)?;
                Ok(Some(format!(
                    "[self-heal] doctor_spawned kind={} fingerprint={fp} bundle={}",
                    incident.kind(),
                    bundle.display()
                )))
            }
        }
    }

    fn execute(
        &mut self,
        store: &PostgresStore,
        snapshot: &Snapshot,
        action: &HealAction,
        now_ms: i64,
    ) -> Result<Option<String>, String> {
        match action {
            HealAction::InterruptWorkingResident {
                agent_id,
                session_id,
                idle_ms,
                stuck,
            } => {
                let bucket = now_ms / WORKING_COOLDOWN_MS.max(1);
                let key = format!("self-heal-escape-{bucket}");
                submit_command(
                    store,
                    agent_id,
                    session_id,
                    &key,
                    CommandAction::Key {
                        key: NamedKey::Escape,
                    },
                )?;
                let fp = resident_escape_fp(session_id);
                self.record_trigger(
                    store,
                    &fp,
                    "resident_stuck",
                    "interrupt_working_resident",
                    now_ms,
                )?;
                Ok(Some(format!(
                    "[self-heal] interrupted {session_id} with Escape (idle {} min, stuck {stuck:.2})",
                    idle_ms / 60_000
                )))
            }
            HealAction::NudgeSupervisor {
                session_id,
                open_alerts,
                summary,
            } => {
                let bucket = now_ms / SUPERVISOR_COOLDOWN_MS.max(1);
                let key = format!("self-heal-supervisor-nudge-{bucket}");
                submit_command(
                    store,
                    SUPERVISOR_AGENT,
                    session_id,
                    &key,
                    CommandAction::Input {
                        text: summary.clone(),
                        tags: Vec::new(),
                    },
                )?;
                for alert in self.actionable_alerts_for_supervisor(snapshot) {
                    if let Some((mid, event_id, reason)) = parse_mission_halted(alert) {
                        self.last_nudged_halts
                            .insert(mid, NudgedHalt { event_id, reason });
                    }
                }
                let fp = supervisor_nudge_fp(session_id);
                self.record_trigger(store, &fp, "supervisor_stuck", "nudge_supervisor", now_ms)?;
                Ok(Some(format!(
                    "[self-heal] nudged {session_id} ({open_alerts} actionable alert(s))"
                )))
            }
            HealAction::TriggerStuckDoctor { incident } => {
                self.exec_trigger_doctor(store, snapshot, incident, now_ms)
            }
            HealAction::CompactResidentContext {
                agent_id,
                session_id,
                context_tokens,
            } => self.exec_compact_resident(store, agent_id, session_id, *context_tokens, now_ms),
            HealAction::CancelBlockedTask { task, dwell_ms } => {
                self.exec_cancel_blocked_task(store, task, *dwell_ms, now_ms)
            }
        }
    }

    fn record_trigger(
        &mut self,
        store: &PostgresStore,
        fingerprint: &str,
        kind: &str,
        action: &str,
        at_ms: i64,
    ) -> Result<(), String> {
        store
            .host_record(&json!({
                "type": "self_heal.triggered",
                "fingerprint": fingerprint,
                "kind": kind,
                "action": action,
                "at_ms": at_ms,
            }))
            .map_err(|e| format!("self_heal.triggered: {e}"))?;
        self.last_triggered.insert(fingerprint.to_string(), at_ms);
        Ok(())
    }

    pub(crate) fn dispatch_doctor(
        &self,
        incident: &DoctorIncident,
        snapshot: &Snapshot,
        now_ms: i64,
    ) -> Result<DoctorDispatch, String> {
        let Some(cmd) = self.config.doctor_cmd.as_deref() else {
            return Ok(DoctorDispatch::LoggedOnly {});
        };
        if self
            .doctor_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok(DoctorDispatch::Busy {});
        }
        let guard = FlightGuard(Arc::clone(&self.doctor_in_flight));
        let bundle = write_doctor_bundle(&self.config.state_dir, incident, snapshot, now_ms)?;
        let child = Command::new(cmd)
            .arg(&bundle)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn stuck-doctor {cmd:?}: {e}"))?;
        let timeout = self.config.doctor_timeout;
        std::thread::Builder::new()
            .name("spawn-stuck-doctor".to_string())
            .spawn(move || reap_doctor(child, timeout, guard))
            .map_err(|e| format!("spawn stuck-doctor reaper: {e}"))?;
        Ok(DoctorDispatch::Spawned { bundle })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DoctorDispatch {
    Busy {},
    LoggedOnly {},
    Spawned { bundle: PathBuf },
}

struct FlightGuard(Arc<AtomicBool>);

impl Drop for FlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn reap_doctor(mut child: std::process::Child, timeout: Duration, _guard: FlightGuard) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn write_doctor_bundle(
    state_dir: &Path,
    incident: &DoctorIncident,
    snapshot: &Snapshot,
    now_ms: i64,
) -> Result<PathBuf, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = state_dir.join("stuck-doctor");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!(
        "incident-{now_ms}-{}-{seq}.json",
        std::process::id()
    ));
    let (gate_reason, gate_tail) = incident.gate_evidence();
    let fallback_gate = latest_gate_for(&snapshot.latest_gated, None);
    let latest_gate_reason = gate_reason
        .map(str::to_string)
        .or_else(|| fallback_gate.map(|g| redact(&g.reason)));
    let latest_gate_log_tail = gate_tail.map(str::to_string).or_else(|| {
        fallback_gate
            .filter(|g| !g.log_tail.is_empty())
            .map(|g| bounded_redacted_tail(&g.log_tail, BUNDLE_LOG_TAIL_BYTES))
    });
    let alerts: Vec<Value> = snapshot
        .open_alerts
        .iter()
        .map(|a| {
            json!({
                "key": a.key,
                "kind": a.kind,
                "subject": a.subject,
                "text": redact(&a.text),
                "fired_at_ms": a.fired_at_ms,
            })
        })
        .collect();
    let mut incident_json =
        serde_json::to_value(incident).map_err(|e| format!("encode incident: {e}"))?;
    let (kind, fingerprint) = (incident.kind(), incident.fingerprint());
    if let Some(obj) = incident_json.as_object_mut() {
        obj.entry("kind").or_insert_with(|| json!(kind));
        obj.entry("fingerprint")
            .or_insert_with(|| json!(fingerprint));
    }
    let payload = json!({
        "kind": kind,
        "fingerprint": fingerprint,
        "incident": incident_json,
        "open_alerts": alerts,
        "latest_gate_reason": latest_gate_reason,
        "latest_gate_log_tail": latest_gate_log_tail,
        "at_ms": now_ms,
    });
    let bytes = serde_json::to_vec_pretty(&payload).map_err(|e| format!("encode bundle: {e}"))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    file.write_all(&bytes)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    file.write_all(b"\n")
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(path)
}

fn submit_command(
    store: &PostgresStore,
    agent_id: &str,
    session_id: &str,
    key: &str,
    action: CommandAction,
) -> Result<(), String> {
    let submission = Submission {
        agent_id: AgentId::new(agent_id).map_err(|e| e.to_string())?,
        session_id: SessionId::new(session_id).map_err(|e| e.to_string())?,
        idempotency_key: IdempotencyKey::new(key).map_err(|e| e.to_string())?,
        action,
    };
    let principal = Principal::new(PRINCIPAL).map_err(|e| e.to_string())?;
    store
        .submit(&principal, &submission)
        .map(|_| ())
        .map_err(|e| format!("submit {key}: {e}"))
}

fn resident_escape_fp(session_id: &str) -> String {
    format!("resident_escape:{session_id}")
}

fn supervisor_nudge_fp(session_id: &str) -> String {
    format!("supervisor_nudge:{session_id}")
}

fn resident_compact_fp(session_id: &str) -> String {
    format!("resident_compact:{session_id}")
}

fn blocked_task_fp(task_id: i64, job_id: &str) -> String {
    format!("blocked_task_cancel:{task_id}:{job_id}")
}

fn parse_mission_halted(alert: &OpenAlert) -> Option<(i64, i64, String)> {
    let rest = alert.key.strip_prefix("mission_halted:")?;
    let mut parts = rest.split(':');
    let mission_id = parts.next()?.parse::<i64>().ok()?;
    let event_id = alert
        .evidence
        .get("event_id")
        .and_then(Value::as_i64)
        .or_else(|| parts.next().and_then(|s| s.parse::<i64>().ok()))
        .unwrap_or(0);
    let reason = alert
        .evidence
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(alert.text.as_str())
        .to_string();
    Some((mission_id, event_id, reason))
}

fn latest_gate_for(gated: &[GatedSnapshot], mission_id: Option<i64>) -> Option<&GatedSnapshot> {
    if let Some(mid) = mission_id
        && let Some(found) = gated.iter().find(|g| g.mission == mid)
    {
        return Some(found);
    }
    gated.iter().max_by_key(|g| g.event_id)
}

fn bounded_redacted_tail(raw: &str, max_bytes: usize) -> String {
    let clean = redact(raw);
    if clean.len() <= max_bytes {
        return clean;
    }
    let mut start = clean.len() - max_bytes;
    while !clean.is_char_boundary(start) {
        start += 1;
    }
    clean[start..].to_string()
}

fn build_supervisor_summary(
    sup: &FleetMember,
    actionable: &[&OpenAlert],
    latest_gated: &[GatedSnapshot],
    idle_ms: Option<i64>,
) -> String {
    let waited = idle_ms.map_or_else(String::new, |ms| format!(" for {} min", ms / 60_000));
    let preview: Vec<String> = actionable
        .iter()
        .take(3)
        .map(|a| format!("{} ({})", a.key, redact(&a.subject)))
        .collect();
    let extra = if actionable.len() > 3 {
        format!(" (+{} more)", actionable.len() - 3)
    } else {
        String::new()
    };
    let mut msg = format!(
        "[self-heal] {} is WAITING idle{waited} with {} actionable alert(s): {}{extra}.",
        sup.session_id,
        actionable.len(),
        preview.join(", ")
    );
    let halted_mission = actionable
        .iter()
        .find_map(|a| parse_mission_halted(a).map(|(mid, _, _)| mid));
    if let Some(gate) = latest_gate_for(latest_gated, halted_mission) {
        let reason = redact(&gate.reason);
        let _ = write!(
            msg,
            " Latest task.gated (mission #{}, task #{}, verdict={}): {reason}.",
            gate.mission, gate.task, gate.verdict
        );
        if !gate.log_tail.is_empty() {
            let tail = bounded_redacted_tail(&gate.log_tail, PROMPT_LOG_TAIL_BYTES);
            let _ = write!(msg, " Log tail:\n{tail}");
        }
    }
    msg.push_str(" Inspect live DB truth and handle the open escalations/missions.");
    msg
}

fn parse_rows<T: serde::de::DeserializeOwned>(value: &Value) -> Vec<T> {
    value
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(|row| serde_json::from_value(row.clone()).ok())
        .collect()
}

fn parse_open_alerts(value: &Value) -> Vec<OpenAlert> {
    parse_rows::<OpenAlertRow>(&value["rows"])
        .into_iter()
        .filter(|row| row.state == "open")
        .map(|row| row.alert)
        .collect()
}

fn parse_fleet(value: &Value) -> Vec<FleetMember> {
    parse_rows(value)
}

fn parse_latest_gated(ctx: &Value) -> Vec<GatedSnapshot> {
    parse_rows(&ctx["latest_gated"])
}

fn parse_halted_missions(ctx: &Value) -> Vec<HaltedMission> {
    parse_rows(&ctx["halted_missions"])
}

fn parse_triggers(ctx: &Value) -> Vec<TriggerRecord> {
    parse_rows(&ctx["triggers"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn scratch_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "spawn-self-heal-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn resident(state: &str, stuck: f64, amb: Option<&str>, last_ms: i64) -> FleetMember {
        FleetMember {
            agent_id: RESIDENT_AGENT.to_string(),
            session_id: RESIDENT_SESSION.to_string(),
            engine: "claude".to_string(),
            live: true,
            state: state.to_string(),
            stuck,
            ambiguity: amb.map(str::to_string),
            last_event_at_ms: Some(last_ms),
        }
    }

    fn supervisor(stuck: f64, amb: Option<&str>, last_ms: i64) -> FleetMember {
        FleetMember {
            agent_id: SUPERVISOR_AGENT.to_string(),
            session_id: SUPERVISOR_SESSION.to_string(),
            engine: "claude".to_string(),
            live: true,
            state: "WAITING".to_string(),
            stuck,
            ambiguity: amb.map(str::to_string),
            last_event_at_ms: Some(last_ms),
        }
    }

    #[test]
    fn working_quiet_stuck_resident_interrupt_and_cooldown() {
        let now = 10_000_000;
        let mut healer = SelfHealer::new(Config::default());

        // Not yet stale (10 min < 30 min): schedules due_ms, emits nothing.
        let fresh = Snapshot {
            fleet: vec![resident("WORKING", 0.9, Some("quiet_live"), now - 600_000)],
            ..Snapshot::default()
        };
        let (actions, due) = healer.plan(&fresh, now);
        assert!(actions.is_empty());
        assert_eq!(due, Some(now - 600_000 + WORKING_STALE_MS));

        // Healthy stale-looking resident (stuck < 0.75, not quiet_live): ignored.
        let healthy = Snapshot {
            fleet: vec![resident(
                "WORKING",
                0.1,
                Some("turn_stopped_idle"),
                now - 2_400_000,
            )],
            ..Snapshot::default()
        };
        let (actions, _) = healer.plan(&healthy, now);
        assert!(actions.is_empty());

        // Wedged for 40 min: emits InterruptWorkingResident.
        let wedged = Snapshot {
            fleet: vec![resident(
                "WORKING",
                0.85,
                Some("quiet_live"),
                now - 2_400_000,
            )],
            ..Snapshot::default()
        };
        let (actions, _) = healer.plan(&wedged, now);
        assert_eq!(
            actions,
            vec![HealAction::InterruptWorkingResident {
                agent_id: RESIDENT_AGENT.to_string(),
                session_id: RESIDENT_SESSION.to_string(),
                idle_ms: 2_400_000,
                stuck: 0.85,
            }]
        );

        // Cooldown hydrated from PG trigger suppresses duplicate within 30 min.
        let mut cooled = wedged.clone();
        cooled.triggers.push(TriggerRecord {
            fingerprint: resident_escape_fp(RESIDENT_SESSION),
            at_ms: now - 300_000,
        });
        let (actions, due) = healer.plan(&cooled, now);
        assert!(actions.is_empty());
        assert_eq!(due, Some(now - 300_000 + WORKING_COOLDOWN_MS));
    }

    #[test]
    fn supervisor_nudge_carries_redacted_gate_evidence_and_skips_owner_only() {
        let now = 20_000_000;
        let mut healer = SelfHealer::new(Config::default());

        // Owner-only (unverified_landings) + self agent_stuck -> skipped.
        let owner_only = Snapshot {
            fleet: vec![supervisor(0.9, Some("turn_stopped_idle"), now - 2_000_000)],
            open_alerts: vec![
                OpenAlert {
                    key: "agent_stuck:session_supervisor:10".into(),
                    kind: "agent_stuck".into(),
                    subject: SUPERVISOR_SESSION.into(),
                    text: "idle".into(),
                    fired_at_ms: now - 1_000_000,
                    evidence: json!({}),
                },
                OpenAlert {
                    key: "unverified_landings:1".into(),
                    kind: "unverified_landings".into(),
                    subject: "mission #1".into(),
                    text: "needs owner verify".into(),
                    fired_at_ms: now - 1_000_000,
                    evidence: json!({}),
                },
            ],
            ..Snapshot::default()
        };
        let (actions, _) = healer.plan(&owner_only, now);
        assert!(actions.is_empty());

        // New mission_halted + latest task.gated with secret -> nudges with redacted reason & tail.
        let secret = "postgres://spawn:supersecret99@db.local:5432/spawn";
        let mut with_halt = owner_only;
        with_halt.open_alerts.push(OpenAlert {
            key: "mission_halted:1:900".into(),
            kind: "mission_halted".into(),
            subject: "mission #1".into(),
            text: "mission #1 halted: 3 gate aborts".into(),
            fired_at_ms: now - 60_000,
            evidence: json!({"event_id": 900, "reason": "3 gate aborts"}),
        });
        with_halt.latest_gated.push(GatedSnapshot {
            mission: 1,
            task: 42,
            event_id: 899,
            verdict: "aborted".into(),
            reason: format!("remote_required: host_fault on n252 using {secret}"),
            log_tail: format!("FAILED check-tests.sh ring/invoked.timestamp\ndsn={secret}\n"),
        });
        let (actions, _) = healer.plan(&with_halt, now);
        assert_eq!(actions.len(), 1);
        let HealAction::NudgeSupervisor {
            session_id,
            open_alerts,
            summary,
        } = &actions[0]
        else {
            panic!("expected NudgeSupervisor, got {actions:?}");
        };
        assert_eq!(session_id, SUPERVISOR_SESSION);
        assert_eq!(*open_alerts, 1);
        assert!(
            summary.contains("mission #1, task #42, verdict=aborted"),
            "{summary}"
        );
        assert!(summary.contains("ring/invoked.timestamp"), "{summary}");
        assert!(summary.contains(spawn_core::redact::REDACTED), "{summary}");
        assert!(!summary.contains("supersecret99"), "{summary}");

        // Same halt_event + same reason already nudged -> skipped even after cooldown!
        healer.last_nudged_halts.insert(
            1,
            NudgedHalt {
                event_id: 900,
                reason: "3 gate aborts".into(),
            },
        );
        let (actions, _) = healer.plan(&with_halt, now + SUPERVISOR_COOLDOWN_MS + 1);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, HealAction::NudgeSupervisor { .. })),
            "same halt must not re-nudge supervisor: {actions:?}"
        );
    }

    #[test]
    fn doctor_incident_dwell_exhausted_cooldown_and_persistent_stuck() {
        let now = 30_000_000;
        let mut healer = SelfHealer::new(Config::default());

        // 1. MissionHalted before dwell (60s < 180s) & budget not exhausted -> schedules due_ms.
        let mut snap = Snapshot {
            open_alerts: vec![OpenAlert {
                key: "mission_halted:7:501".into(),
                kind: "mission_halted".into(),
                subject: "mission #7".into(),
                text: "mission #7 halted: abort streak".into(),
                fired_at_ms: now - 60_000,
                evidence: json!({"event_id": 501, "reason": "abort streak"}),
            }],
            halted_missions: vec![HaltedMission {
                id: 7,
                paused: false,
                auto_resume_count: 1,
                halt_at_ms: Some(now - 60_000),
            }],
            latest_gated: vec![GatedSnapshot {
                mission: 7,
                task: 99,
                event_id: 500,
                verdict: "aborted".into(),
                reason: "host_fault".into(),
                log_tail: "Authorization: Bearer sk-live-secret-token-1234567890\nboom".into(),
            }],
            ..Snapshot::default()
        };
        let (actions, due) = healer.plan(&snap, now);
        assert!(actions.is_empty());
        assert_eq!(due, Some(now - 60_000 + 180_000));

        // 2. Auto-resume budget exhausted (3 >= 3) triggers immediately without waiting dwell!
        snap.halted_missions[0].auto_resume_count = 3;
        let (actions, _) = healer.plan(&snap, now);
        assert_eq!(actions.len(), 1);
        let HealAction::TriggerStuckDoctor { incident } = &actions[0] else {
            panic!("expected TriggerStuckDoctor, got {actions:?}");
        };
        let DoctorIncident::MissionHalted {
            mission_id,
            halt_event,
            latest_gate_log_tail,
            ..
        } = incident
        else {
            panic!("expected MissionHalted");
        };
        assert_eq!((*mission_id, *halt_event), (7, 501));
        assert!(
            !latest_gate_log_tail
                .as_deref()
                .unwrap_or_default()
                .contains("sk-live-secret-token")
        );

        // 3. Fingerprint cooldown suppresses re-trigger within 1 hour.
        snap.triggers.push(TriggerRecord {
            fingerprint: incident.fingerprint(),
            at_ms: now,
        });
        let (actions, _) = healer.plan(&snap, now + 1_000_000);
        assert!(actions.is_empty());

        // 4. Persistent agent_stuck >= 15 min after Layer 1 nudge triggers AgentStuckPersistent.
        let stuck_snap = Snapshot {
            open_alerts: vec![OpenAlert {
                key: "agent_stuck:session_resident_ops:33".into(),
                kind: "agent_stuck".into(),
                subject: RESIDENT_SESSION.into(),
                text: "resident quiet".into(),
                fired_at_ms: now - 1_500_000,
                evidence: json!({}),
            }],
            triggers: vec![TriggerRecord {
                fingerprint: resident_escape_fp(RESIDENT_SESSION),
                at_ms: now - PERSISTENT_STUCK_MS - 1_000,
            }],
            ..Snapshot::default()
        };
        let (actions, _) = healer.plan(&stuck_snap, now);
        assert_eq!(
            actions,
            vec![HealAction::TriggerStuckDoctor {
                incident: DoctorIncident::AgentStuckPersistent {
                    session_id: RESIDENT_SESSION.into(),
                    alert_key: "agent_stuck:session_resident_ops:33".into(),
                    text: "resident quiet".into(),
                }
            }]
        );
    }

    #[test]
    fn doctor_single_flight_non_blocking_spawn_and_bundle_redaction() {
        let now = 30_000_000;
        let root = scratch_dir("doctor");
        let marker = root.join("ran.log");
        let gate_file = root.join("hold");
        let script = root.join("mock-doctor.sh");
        std::fs::write(&gate_file, "hold").unwrap();
        std::fs::write(
            &script,
            format!(
                "#!/usr/bin/env bash\necho \"$1\" >> {}\nwhile [ -f {} ]; do sleep 0.05; done\n",
                marker.display(),
                gate_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&script, perms).unwrap();

        let healer = SelfHealer::new(Config {
            doctor_cmd: Some(script.to_string_lossy().to_string()),
            state_dir: root.join("state"),
            doctor_timeout: Duration::from_secs(10),
            ..Config::default()
        });
        let incident = DoctorIncident::MissionHalted {
            mission_id: 7,
            halt_event: 501,
            reason: "abort streak".into(),
            latest_gate_reason: Some("host_fault".into()),
            latest_gate_log_tail: Some(redact("Bearer sk-live-secret-token-1234567890\nboom")),
        };
        let snap = Snapshot {
            open_alerts: vec![OpenAlert {
                key: "mission_halted:7:501".into(),
                kind: "mission_halted".into(),
                subject: "mission #7".into(),
                text: "token=sk-live-secret-token-1234567890".into(),
                fired_at_ms: now - 60_000,
                evidence: json!({}),
            }],
            ..Snapshot::default()
        };

        let first = healer.dispatch_doctor(&incident, &snap, now).unwrap();
        let DoctorDispatch::Spawned { bundle } = first else {
            panic!("expected Spawned, got {first:?}");
        };
        let mode = std::fs::metadata(&bundle).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let body = std::fs::read_to_string(&bundle).unwrap();
        assert!(body.contains("mission_halted"));
        assert!(!body.contains("sk-live-secret-token"));
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["kind"], "mission_halted");
        assert_eq!(parsed["fingerprint"], "doctor:mission_halted:7:501");
        assert_eq!(parsed["incident"]["kind"], "mission_halted");
        assert_eq!(
            parsed["incident"]["fingerprint"],
            "doctor:mission_halted:7:501"
        );

        let second = healer.dispatch_doctor(&incident, &snap, now + 1).unwrap();
        assert_eq!(second, DoctorDispatch::Busy {});

        std::fs::remove_file(&gate_file).unwrap();
        let wait_until = Instant::now() + Duration::from_secs(5);
        while healer.doctor_in_flight.load(Ordering::SeqCst) && Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!healer.doctor_in_flight.load(Ordering::SeqCst));
        assert!(
            std::fs::read_to_string(&marker)
                .unwrap()
                .contains(&bundle.to_string_lossy().to_string())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn doctor_unset_cmd_logs_only_and_serde_roundtrips_cleanly() {
        let healer = SelfHealer::new(Config::default());
        let incident = DoctorIncident::AgentStuckPersistent {
            session_id: SUPERVISOR_SESSION.into(),
            alert_key: "agent_stuck:session_supervisor:9".into(),
            text: "still stuck".into(),
        };
        assert_eq!(
            healer
                .dispatch_doctor(&incident, &Snapshot::default(), 1000)
                .unwrap(),
            DoctorDispatch::LoggedOnly {}
        );
        let action = HealAction::TriggerStuckDoctor { incident };
        let encoded = serde_json::to_string(&action).unwrap();
        let decoded: HealAction = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, action);
    }

    #[test]
    fn compact_resident_context_respects_threshold_turn_progress_and_cooldown() {
        let mut healer = SelfHealer::new(Config::default());
        let now = 10_000_000;
        let base_snap = Snapshot {
            fleet: vec![FleetMember {
                agent_id: SUPERVISOR_AGENT.into(),
                session_id: SUPERVISOR_SESSION.into(),
                engine: "claude".into(),
                live: true,
                state: "WAITING".into(),
                stuck: 0.0,
                ambiguity: None,
                last_event_at_ms: Some(now - 5_000),
            }],
            resident_context: vec![ResidentContext {
                session_id: SUPERVISOR_SESSION.into(),
                context_tokens: DEFAULT_RESIDENT_COMPACT_TOKENS + 50_000,
                at_ms: now - 5_000,
            }],
            ..Snapshot::default()
        };
        let (actions, _) = healer.plan(&base_snap, now);
        assert!(matches!(
            actions.as_slice(),
            [HealAction::CompactResidentContext { session_id, context_tokens, .. }]
                if session_id == SUPERVISOR_SESSION && *context_tokens == DEFAULT_RESIDENT_COMPACT_TOKENS + 50_000
        ));

        // Same turn already compacted -> no loop even after cooldown.
        let mut after_snap = base_snap.clone();
        after_snap.triggers.push(TriggerRecord {
            fingerprint: resident_compact_fp(SUPERVISOR_SESSION),
            at_ms: now,
        });
        let (again, _) = healer.plan(&after_snap, now + RESIDENT_COMPACT_COOLDOWN_MS + 10_000);
        assert!(again.is_empty(), "must not re-compact without a newer turn");

        // Newer bloated turn within cooldown -> deferred until cooldown ends.
        after_snap.resident_context[0].at_ms = now + 60_000;
        let (cool, due) = healer.plan(&after_snap, now + 120_000);
        assert!(cool.is_empty());
        assert_eq!(due, Some(now + RESIDENT_COMPACT_COOLDOWN_MS));
    }

    #[test]
    fn blocked_task_cancels_after_dwell_cap_and_dedups_by_fingerprint() {
        let mut healer = SelfHealer::new(Config::default());
        let now = 20_000_000;
        let snap = Snapshot {
            blocked_tasks: vec![
                BlockedTask {
                    task_id: 101,
                    mission_id: 9,
                    job_id: "job-young".into(),
                    leased_at_ms: now - DEFAULT_BLOCKED_TASK_DWELL_MS + 60_000,
                    detail: "waiting".into(),
                },
                BlockedTask {
                    task_id: 102,
                    mission_id: 9,
                    job_id: "job-zombie".into(),
                    leased_at_ms: now - DEFAULT_BLOCKED_TASK_DWELL_MS - 1_000,
                    detail: "blocked on permission".into(),
                },
            ],
            ..Snapshot::default()
        };
        let (actions, due) = healer.plan(&snap, now);
        assert!(matches!(
            actions.as_slice(),
            [HealAction::CancelBlockedTask { task, .. }]
                if task.task_id == 102 && task.mission_id == 9 && task.job_id == "job-zombie"
        ));
        assert_eq!(due, Some(now + 60_000));

        let mut dedup = snap;
        dedup.triggers.push(TriggerRecord {
            fingerprint: blocked_task_fp(102, "job-zombie"),
            at_ms: now,
        });
        let (again, _) = healer.plan(&dedup, now + 5_000);
        assert!(again.is_empty());
    }
}
