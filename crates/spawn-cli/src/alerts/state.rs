//! Alert monitor state, transition events, and folded mission/task mirrors.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use serde_json::Value;

use super::settings::Settings;
use super::{guardrails, server_errors, storage_rules};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Event {
    Fire {
        key: String,
        kind: &'static str,
        subject: String,
        evidence: Value,
        text: String,
        notice: bool,
    },
    Clear {
        key: String,
        evidence: Value,
    },
    Update {
        key: String,
        evidence: Value,
        text: String,
    },
}

impl Event {
    pub(super) fn key(&self) -> &str {
        match self {
            Self::Fire { key, .. } | Self::Clear { key, .. } | Self::Update { key, .. } => key,
        }
    }

    pub(super) fn fire(
        key: String,
        kind: &'static str,
        subject: impl Into<String>,
        evidence: Value,
        text: String,
    ) -> Self {
        Self::Fire {
            key,
            kind,
            subject: subject.into(),
            evidence,
            text,
            notice: false,
        }
    }

    pub(super) fn notice(
        key: String,
        kind: &'static str,
        subject: impl Into<String>,
        evidence: Value,
        text: String,
    ) -> Self {
        Self::Fire {
            key,
            kind,
            subject: subject.into(),
            evidence,
            text,
            notice: true,
        }
    }

    pub(super) fn clear(key: String, evidence: Value) -> Self {
        Self::Clear { key, evidence }
    }

    pub(super) fn update(key: String, evidence: Value, text: String) -> Self {
        Self::Update {
            key,
            evidence,
            text,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Row {
    pub(super) kind: String,
    pub(super) subject: String,
    pub(super) state: String,
    pub(super) evidence: Value,
    pub(super) fired_event_id: i64,
    pub(super) fired_at_ms: i64,
}

impl Row {
    pub(super) fn open(&self) -> bool {
        self.state == "open"
    }

    pub(super) fn from_value(value: &Value) -> Option<(String, Self)> {
        let key = value["key"].as_str()?.to_string();
        Some((
            key,
            Self {
                kind: value["kind"].as_str().unwrap_or("alert").to_string(),
                subject: value["subject"].as_str().unwrap_or("").to_string(),
                state: value["state"].as_str().unwrap_or("open").to_string(),
                evidence: value["evidence"].clone(),
                fired_event_id: value["fired_event_id"].as_i64().unwrap_or(0),
                fired_at_ms: value["fired_at_ms"].as_i64().unwrap_or(0),
            },
        ))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct GateJob {
    pub(super) job: String,
    pub(super) state: String,
    pub(super) node_id: Option<String>,
    pub(super) enqueued_at_ms: i64,
    pub(super) leased_at_ms: Option<i64>,
    pub(super) lease_expires_ms: Option<i64>,
    pub(super) timeout_ms: Option<i64>,
}

impl GateJob {
    pub(super) fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            job: value["job"].as_str()?.to_string(),
            state: value["state"].as_str().unwrap_or_default().to_string(),
            node_id: value["node_id"].as_str().map(str::to_string),
            enqueued_at_ms: value["enqueued_at_ms"].as_i64()?,
            leased_at_ms: value["leased_at_ms"].as_i64(),
            lease_expires_ms: value["lease_expires_ms"].as_i64(),
            timeout_ms: value["timeout_ms"].as_i64(),
        })
    }

    pub(super) fn running(&self, now: i64) -> bool {
        self.leased_at_ms.is_some_and(|leased| {
            self.state == "leased"
                && self.lease_expires_ms.is_some_and(|expires| expires > now)
                && self
                    .timeout_ms
                    .is_none_or(|timeout| now < leased.saturating_add(timeout))
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct Task {
    pub(super) mission: i64,
    pub(super) state: Option<String>,
    pub(super) agent: String,
    pub(super) objective: Option<i64>,
    pub(super) revisions: i64,
    pub(super) assigned_event: Option<i64>,
    pub(super) assigned_at: i64,
    pub(super) agent_free: bool,
    pub(super) revise_since_ms: Option<i64>,
    pub(super) reported_since_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum MissionGate {
    #[default]
    ReviewOnly,
    Gated,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum MissionWorkSource {
    #[default]
    Owner,
    Backlog,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum MissionPause {
    #[default]
    Running,
    Paused,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum MonitorBoot {
    #[default]
    Unstarted,
    Started,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum GuardrailSeed {
    #[default]
    Unseeded,
    Seeded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Mission {
    pub(super) state: String,
    pub(super) halted: Option<String>,
    pub(super) rejections: i64,
    pub(super) run_objective: Option<i64>,
    pub(super) aborts: i64,
    pub(super) escalated: bool,
    pub(super) accept: Option<String>,
    pub(super) gate: MissionGate,
    pub(super) closed_event: Option<i64>,
    pub(super) work_source: MissionWorkSource,
    pub(super) idle: Option<(i64, i64)>,
    pub(super) pause: MissionPause,
}

impl Mission {
    pub(super) fn open_new() -> Self {
        Self {
            state: "open".to_string(),
            halted: None,
            rejections: 0,
            run_objective: None,
            aborts: 0,
            escalated: false,
            accept: None,
            gate: MissionGate::ReviewOnly,
            closed_event: None,
            work_source: MissionWorkSource::Owner,
            idle: None,
            pause: MissionPause::Running,
        }
    }

    pub(super) fn closed(&self) -> bool {
        !matches!(self.state.as_str(), "open" | "active")
    }

    pub(super) fn is_paused(&self) -> bool {
        self.pause == MissionPause::Paused
    }

    pub(super) fn has_gate(&self) -> bool {
        self.gate == MissionGate::Gated
    }

    pub(super) fn is_backlog(&self) -> bool {
        self.work_source == MissionWorkSource::Backlog
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Defect {
    pub(super) key: String,
    pub(super) owner: bool,
    pub(super) source: Option<String>,
    pub(super) scenario: String,
    pub(super) missions: Vec<i64>,
}

#[derive(Debug, Clone)]
pub(super) struct Pending {
    pub(super) event_id: i64,
    pub(super) at_ms: i64,
    pub(super) subject: String,
    pub(super) evidence: Value,
}

#[derive(Debug, Clone)]
pub(super) struct Backup {
    pub(super) event_id: i64,
    pub(super) at_ms: i64,
    pub(super) key: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct LogWatch {
    pub(super) subject: &'static str,
    pub(super) path: Option<PathBuf>,
    pub(super) offset: u64,
    pub(super) seated: bool,
    pub(super) carry: String,
    pub(super) said: bool,
    pub(super) last_match_ms: i64,
    pub(super) last_line: Option<String>,
}

impl LogWatch {
    fn new(subject: &'static str, path: Option<PathBuf>) -> Self {
        Self {
            subject,
            path,
            ..Self::default()
        }
    }
}

#[derive(Default)]
pub(crate) struct Monitor {
    pub(super) settings: Settings,
    pub(super) boot: MonitorBoot,
    pub(super) watermark: i64,
    pub(super) watermark_xid: u64,
    pub(super) control_after: spawn_postgres::CommittedWatermark,
    pub(super) mirror_snapshot: Option<String>,
    pub(super) mirror_snapshot_xmax: u64,
    pub(super) next_reading_ms: i64,
    pub(super) next_bound_ms: Option<i64>,
    pub(super) known: BTreeMap<String, Row>,
    pub(super) tasks: HashMap<i64, Task>,
    pub(super) missions: HashMap<i64, Mission>,
    pub(super) admitted: HashMap<String, Pending>,
    pub(super) judge_down: HashMap<String, Pending>,
    pub(super) owner_requests: BTreeMap<i64, Pending>,
    pub(super) auth: HashMap<String, String>,
    pub(super) red: HashMap<(i64, String), String>,
    pub(super) defects: Vec<Defect>,
    pub(super) parked: BTreeMap<i64, String>,
    pub(super) backups: BTreeMap<&'static str, Backup>,
    pub(super) commands_after: i64,
    pub(super) logs: Vec<LogWatch>,
    pub(super) unlocked_since: Option<i64>,
    pub(super) behind_since: BTreeMap<i64, i64>,
    pub(super) away_once: BTreeMap<(i64, String), i64>,
    pub(super) messages_due: Option<i64>,
    pub(super) messages_after: i64,
    pub(super) pending: BTreeMap<i64, i64>,
    pub(super) messages_since: i64,
    pub(super) messages_previous_since: i64,
    pub(super) supervisor: Option<Dispatch>,
    pub(super) supervisor_due_ms: i64,
    pub(super) database_due_ms: i64,
    pub(super) guardrail_due_ms: i64,
    pub(super) guardrail_out: BTreeMap<String, i64>,
    pub(super) guardrail_back: BTreeMap<String, i64>,
    pub(super) guardrail_reads: guardrails::Reads,
    pub(super) guardrail_seed: GuardrailSeed,
    pub(super) guardrail_judged: BTreeMap<String, i64>,
    pub(super) guardrail_in: BTreeMap<String, i64>,
    pub(super) stuck_judged: BTreeMap<String, Option<i64>>,
    pub(super) archives_after: i64,
    pub(super) archives_due: bool,
    pub(super) archive_occurrences: BTreeMap<(String, String), storage_rules::Occurrence>,
    pub(super) delivered_silence_due_ms: Option<i64>,
    pub(super) server_episodes: BTreeMap<String, server_errors::ServerEpisode>,
    pub(super) server_error_watch: server_errors::SpoolWatch,
    pub(super) server_shape_current: BTreeMap<(String, String), String>,
    pub(super) server_seed_watermarks: BTreeMap<(String, String), i64>,
    pub(super) drilled_pass_run: BTreeMap<super::operations::DrillScope, i64>,
    pub(super) gate_jobs: BTreeMap<i64, Vec<GateJob>>,
    pub(super) gate_episodes: BTreeMap<i64, (String, i64)>,
    pub(super) open_prs: BTreeMap<i64, String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Dispatch {
    pub(crate) question: bool,
    pub(crate) items: Vec<DispatchItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DispatchItem {
    pub(crate) tag: String,
    pub(crate) agent: Option<String>,
    pub(crate) judgement: bool,
}

impl Dispatch {
    pub(crate) fn from_value(value: &Value) -> Self {
        Self {
            question: value["question"].as_bool().unwrap_or(false),
            items: value["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| DispatchItem {
                    tag: item["tag"].as_str().unwrap_or_default().to_string(),
                    agent: item["agent_id"].as_str().map(str::to_string),
                    judgement: item["judgement"].as_bool().unwrap_or(false),
                })
                .collect(),
        }
    }
}

impl Monitor {
    pub(crate) fn from_env() -> (Self, Vec<String>) {
        let (settings, warnings) = Settings::from_env();
        (Self::with(settings), warnings)
    }

    pub(crate) fn with(settings: Settings) -> Self {
        let logs = vec![
            LogWatch::new("test", settings.test_log.clone()),
            LogWatch::new("live", settings.live_log.clone()),
        ];
        Self {
            settings,
            logs,
            archives_due: true,
            ..Self::default()
        }
    }

    /// Live gate ledger is authoritative while it lists the task; fall back to alert rows only after sweep.
    pub(super) fn gate_episode(&self, task: i64, since: i64) -> Option<(String, i64)> {
        if let Some(jobs) = self.gate_jobs.get(&task) {
            return jobs
                .iter()
                .filter(|job| job.enqueued_at_ms >= since)
                .filter_map(|job| job.leased_at_ms.map(|leased| (job.job.clone(), leased)))
                .max_by_key(|(_, leased)| *leased);
        }
        self.gate_episodes.get(&task).cloned()
    }

    pub(super) fn running_gate(&self, task: i64, now: i64) -> Option<&GateJob> {
        self.gate_jobs
            .get(&task)?
            .iter()
            .filter(|job| job.running(now))
            .max_by_key(|job| job.leased_at_ms)
    }

    pub(super) fn stall_key(&self, task: i64, since: i64, kind: &str) -> String {
        match self.gate_episode(task, since) {
            Some((job, _)) => format!("{kind}:{task}:{since}:{job}"),
            None => format!("{kind}:{task}:{since}"),
        }
    }

    pub(super) fn remember_gate_episode(&mut self, task: i64, job: String, at: i64) {
        let entry = self
            .gate_episodes
            .entry(task)
            .or_insert_with(|| (job.clone(), at));
        if at >= entry.1 {
            *entry = (job, at);
        }
    }
}
