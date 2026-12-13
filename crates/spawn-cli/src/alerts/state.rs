//! The step's state: the [`Monitor`] it keeps between passes, the events a
//! pass decides ([`Event`]), and what it folds from the record (tasks,
//! missions, pending waits, backups, defects, logs, the supervisor's plan).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use serde_json::Value;

use super::settings::Settings;
use super::{archives, guardrails, server_errors};

/// One alert transition the step decided on, before it is recorded.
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
    /// An open alert's text and evidence as its condition is now
    /// (`alert.updated`, objective 219): not a fire, nothing new is told.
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
}

/// One recorded alert, as the store has it.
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

/// One remote gate job of the ledger, as the step's reading has it (#742).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct GateJob {
    pub(super) job: String,
    pub(super) state: String,
    pub(super) node_id: Option<String>,
    pub(super) enqueued_at_ms: i64,
    pub(super) leased_at_ms: Option<i64>,
    pub(super) lease_expires_ms: Option<i64>,
    /// The grant's own `timeout_s` in ms: past the lease's start plus this
    /// the run is over even if the lease has not lapsed.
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

    /// A gate judging the task now: leased, its lease unexpired, and inside
    /// its own wall clock. A missing lease, an expired one or a run past
    /// its timeout is no gate being judged, and the stall watch applies.
    pub(super) fn running(&self, now: i64) -> bool {
        let Some(leased) = self.leased_at_ms else {
            return false;
        };
        self.state == "leased"
            && self.lease_expires_ms.is_some_and(|expires| expires > now)
            && self
                .timeout_ms
                .is_none_or(|timeout| now < leased.saturating_add(timeout))
    }
}

/// A task, as the fold would have it: the state the records left, and what
/// the delivery bound needs.
#[derive(Debug, Clone)]
pub(super) struct Task {
    pub(super) mission: i64,
    pub(super) state: Option<String>,
    pub(super) agent: String,
    pub(super) objective: Option<i64>,
    pub(super) revisions: i64,
    /// Its `task.assigned` record and time.
    pub(super) assigned_event: Option<i64>,
    pub(super) assigned_at: i64,
    /// Whether its agent holds no delivered or reported task.
    pub(super) agent_free: bool,
    /// When the task entered `revise` (the rejection/conflict/send-back
    /// record's time), for `task_revise_stalled`; cleared on any move out.
    pub(super) revise_since_ms: Option<i64>,
    /// When the task entered `reported` (its `task.reported` or a `stale`
    /// gating back to reported), for `task_gate_wait_stalled`; host-fault
    /// records leave the state and this untouched.
    pub(super) reported_since_ms: Option<i64>,
}

impl Monitor {
    /// The gate job the task's reported episode last had leased, and when
    /// (#742): the live ledger is authoritative while it still lists the
    /// task, and only a task the ledger has swept falls back to the episode
    /// the alert rows remember.
    ///
    /// The two sources must not be merged by timestamp: a cleared row is
    /// stamped at its clear time (`C1`), which is always later than the
    /// clearing gate's lease (`L1`), so `max_by_key(at)` let the row's stale
    /// key suffix (`J0`, the run the alert first fired under) beat the newer
    /// ledger gate (`J1`) even though `J1` is the run that cleared it. That
    /// composed the known `:J0` key forever and suppressed the `:J1`
    /// re-alert when `J1` later died without a verdict.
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

    /// The remote gate judging the task at `now` (#742), if one is: leased,
    /// its lease unexpired and inside the grant's own timeout (itself from
    /// the ledger's latest reading, never a guess).
    pub(super) fn running_gate(&self, task: i64, now: i64) -> Option<&GateJob> {
        self.gate_jobs
            .get(&task)?
            .iter()
            .filter(|job| job.running(now))
            .max_by_key(|job| job.leased_at_ms)
    }

    /// The `task_gate_wait_stalled` key of the task's episode: its reported
    /// entry and the last gate job leased in it. The job is part of the key
    /// because the store refuses a second `alert.fired` for a key ever: a
    /// gate that cleared the alert and then died with no verdict must alert
    /// again, and the next run gets its own key.
    pub(super) fn stall_key(&self, task: i64, since: i64, kind: &str) -> String {
        match self.gate_episode(task, since) {
            Some((job, _)) => format!("{kind}:{task}:{since}:{job}"),
            None => format!("{kind}:{task}:{since}"),
        }
    }

    /// Remember one task's gate episode from an alert row a fresh loop read
    /// back (its own key's suffix, or the job a clear named), so the key a
    /// restart composes is the one it fired before.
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

/// Whether a mission was configured with a gate directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MissionGate {
    ReviewOnly,
    Gated,
}

/// Whether a mission pulls tasks from an objective backlog or owner requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MissionWorkSource {
    Owner,
    Backlog,
}

/// Whether the owner has paused the mission (`mission.paused`, objective 099).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MissionPause {
    Running,
    Paused,
}

/// Startup phase of an alert [`Monitor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MonitorBoot {
    Unstarted,
    Started,
}

/// One-time seeding state of guardrail history samples on [`Monitor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GuardrailSeed {
    Unseeded,
    Seeded,
}

/// A mission's watched fold fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Mission {
    pub(super) state: String,
    pub(super) halted: Option<String>,
    pub(super) rejections: i64,
    /// The objective of every rejection in the run of `rejections`, as the
    /// fold keeps it (`gate_rejection_objective`): a cancel of a task of it
    /// ends the run.
    pub(super) run_objective: Option<i64>,
    pub(super) aborts: i64,
    pub(super) escalated: bool,
    pub(super) accept: Option<String>,
    /// Whether the mission was configured with a gate directory
    /// (`mission_missions.gate is not null`, mirrored as `gated` and set by
    /// `mission.configured` with a non-empty `gate`). The
    /// `task_gate_wait_stalled` watch exists only for such missions: a
    /// review-accept mission has no gate verdict to wait for.
    pub(super) gate: MissionGate,
    /// Its latest `mission.closed` record's event.
    pub(super) closed_event: Option<i64>,
    /// It takes its work from an objective backlog (`objectives` on its
    /// record: `--backlog`, `--resident`); owner work does not.
    pub(super) work_source: MissionWorkSource,
    /// When its last task ended with none in work after it, and the record
    /// that ended it (`at_ms`, `event_id`); none while a task is in work.
    /// The owner's resume of a pause starts it again, at its record.
    pub(super) idle: Option<(i64, i64)>,
    /// The owner has paused it (`mission.paused`, objective 099): no
    /// `mission_idle` while the pause lasts.
    pub(super) pause: MissionPause,
}

impl Mission {
    /// Closed: `done`, `cancelled` or any state but `open` and `active`.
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

/// An open (or pending) `validator_defect` alert: a task's (one mission) or
/// an owner landing's (one source, the open missions it moved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Defect {
    pub(super) key: String,
    pub(super) owner: bool,
    /// The owner landing's source; none for a task's, or an owner's alert
    /// fired before alerts were per source.
    pub(super) source: Option<String>,
    pub(super) scenario: String,
    pub(super) missions: Vec<i64>,
}

/// An `admission.waiting` with no `admission.admitted` after it yet.
#[derive(Debug, Clone)]
pub(super) struct Pending {
    pub(super) event_id: i64,
    pub(super) at_ms: i64,
    pub(super) subject: String,
    pub(super) evidence: Value,
}

/// The newest backup record of one subject (`dump` or `bundle`).
#[derive(Debug, Clone)]
pub(super) struct Backup {
    pub(super) event_id: i64,
    pub(super) at_ms: i64,
    pub(super) key: Option<String>,
}

/// One database log the crash alert reads.
#[derive(Debug, Clone)]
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

/// The loop's alert step: what it knows, and what it records.
pub(crate) struct Monitor {
    pub(super) settings: Settings,
    pub(super) boot: MonitorBoot,
    /// The last event id the step looked at.
    pub(super) watermark: i64,
    /// Transaction ID (`xid8`) paired with [`Self::watermark`].
    pub(super) watermark_xid: u64,
    /// Monotonic `(commit_xid, event_id)` cursor already folded into alerts
    /// (`MIRROR` / `CONTROL`), never regressed by clock lag or mid-step commits.
    pub(super) control_after: spawn_postgres::CommittedWatermark,
    /// Snapshot (`pg_current_snapshot()::text`) from `MIRROR` at start, used to
    /// skip post-`safe_xid` control records already reflected in `MIRROR` until
    /// `control_after.commit_xid >= mirror_snapshot_xmax`.
    pub(super) mirror_snapshot: Option<String>,
    /// Exclusive upper bound (`pg_snapshot_xmax`) of [`Self::mirror_snapshot`].
    pub(super) mirror_snapshot_xmax: u64,
    /// When the host and the logs are read next, on the database's clock.
    pub(super) next_reading_ms: i64,
    /// The earliest bound that has not fired yet.
    pub(super) next_bound_ms: Option<i64>,
    /// Every alert the store holds, by key: the record a restart reads back.
    pub(super) known: BTreeMap<String, Row>,
    pub(super) tasks: HashMap<i64, Task>,
    pub(super) missions: HashMap<i64, Mission>,
    /// The pending admission waits, by kind and agent or task.
    pub(super) admitted: HashMap<String, Pending>,
    /// The model judge's `down` records with no `up` after them, by judge.
    pub(super) judge_down: HashMap<String, Pending>,
    /// The owner's landing requests with no outcome yet, by request (its
    /// event id): subject the source, evidence its commit
    /// (`owner_request_waiting`).
    pub(super) owner_requests: BTreeMap<i64, Pending>,
    /// An open (or pending) model-login alert key, by execution id.
    pub(super) auth: HashMap<String, String>,
    /// The open (or pending) `scenario_red` key, by mission and scenario.
    pub(super) red: HashMap<(i64, String), String>,
    /// The open (or pending) `validator_defect` alerts.
    pub(super) defects: Vec<Defect>,
    /// The open (or pending) `task_parked` key, by task.
    pub(super) parked: BTreeMap<i64, String>,
    /// The newest dump and bundle records.
    pub(super) backups: BTreeMap<&'static str, Backup>,
    pub(super) commands_after: i64,
    pub(super) logs: Vec<LogWatch>,
    /// The first reading of the current run that found no integrator
    /// holding its lock while reported work waited (`integrator_down`).
    pub(super) unlocked_since: Option<i64>,
    /// The first reading of the current run that found each mission's main
    /// ahead of its controller (`controller_behind`).
    pub(super) behind_since: BTreeMap<i64, i64>,
    /// The (mission, source) pairs the last reading found away with no
    /// alert yet, and when it did (`source_away` fires on the second
    /// reading in a row, so a path that comes and goes does not flap). A
    /// restart forgets them: its first reading starts the count again.
    pub(super) away_once: BTreeMap<(i64, String), i64>,
    /// When the earliest pending message reaches its bound, as the last
    /// reading of the messages found (`message_not_taken`).
    pub(super) messages_due: Option<i64>,
    /// The newest command the messages' reading has seen: the next reads
    /// the commands after it.
    pub(super) messages_after: i64,
    /// The tracked messages not taken, not alerted and whose session had not
    /// ended with them when last read, by the time each falls due: read
    /// again then.
    pub(super) pending: BTreeMap<i64, i64>,
    /// From when the next reading looks for a `message.taken`, an
    /// `execution.ended` or a `source = 'claude'` transcript event that may
    /// clear an open alert: the last reading's time, less a margin for an
    /// append that committed late.
    pub(super) messages_since: i64,
    /// `messages_since` before the latest successful message reading. A
    /// transient failure to record a message alert's clear restores it, so
    /// the event that justified the clear remains in the retry's window.
    pub(super) messages_previous_since: i64,
    /// What the supervisor had to dispatch when last read
    /// ([`crate::serve::attention::supervisor_dispatch`]), read only while
    /// its latest judgement is stuck or its `agent_stuck` is open; `None`
    /// before a read (or after one that failed): its judgement alone
    /// decides, as before objective 057.
    pub(super) supervisor: Option<Dispatch>,
    /// When the supervisor's dispatch may be read again: at most once per
    /// `SPAWN_ALERT_CHECK_SECS`.
    pub(super) supervisor_due_ms: i64,
    /// When the databases' sizes are read next (`database_size`).
    pub(super) database_due_ms: i64,
    /// When the Core lines figures are read next (`guardrail_out_of_range`).
    pub(super) guardrail_due_ms: i64,
    /// Each figure out of its range at every reading since, by key: the
    /// first reading of this stretch. A restart forgets it.
    pub(super) guardrail_out: BTreeMap<String, i64>,
    /// Each figure with an open alert that has not been out since, by key:
    /// the first reading of this stretch.
    pub(super) guardrail_back: BTreeMap<String, i64>,
    /// The Core lines reading in flight on a thread of its own, and one
    /// given up that may still run (cc-astra A18: never inside a pass).
    pub(super) guardrail_reads: guardrails::Reads,
    /// Whether this loop's first answered reading has seeded the counts
    /// from the hourly samples (objective 192): once per loop, whatever it
    /// found.
    pub(super) guardrail_seed: GuardrailSeed,
    /// Each figure whose newest `guardrail_out_of_range` alert the owner
    /// judged while open, with that alert's out-since (objective 192 (5)),
    /// from the alert rows the loop starts with or an `alert.judged` record
    /// it reads while it runs (objective 209): taken by every fresh reading
    /// that finds the figure out, ended only by positive evidence it was
    /// back in range.
    pub(super) guardrail_judged: BTreeMap<String, i64>,
    /// Each figure's newest fresh reading in range (`in`), by key: a
    /// judgement read after it of an alert out since before it keeps no
    /// stretch (objective 209 (1)).
    pub(super) guardrail_in: BTreeMap<String, i64>,
    /// Each session whose `agent_stuck` the owner judged `false`, `stale`
    /// or `duplicate` while open (issue #80), with the execution that alert
    /// was of (its evidence's `execution_event`; `None` for an alert fired
    /// before it was recorded), from the alert rows the loop starts with
    /// ([`Monitor::seed_stuck_judged`]) or an `alert.judged` record it reads
    /// while it runs: no `agent_stuck` fires for the session until its stuck
    /// stretch ends ([`Monitor::observe`]).
    pub(super) stuck_judged: BTreeMap<String, Option<i64>>,
    /// The last archive event the step read (`archive_failed`, objective
    /// 193): the next read is of the ones after it. `0` at start, so the
    /// first read rebuilds every occurrence.
    pub(super) archives_after: i64,
    /// Whether the archive events are read at the next check whatever the
    /// log does: at the first check, and after a read that failed.
    pub(super) archives_due: bool,
    /// Each transcript's current `archive_failed` occurrence, by agent and
    /// native session.
    pub(super) archive_occurrences: BTreeMap<(String, String), archives::Occurrence>,
    /// Earliest timestamp when a currently silent delivered task crosses
    /// `settings.task_stalled_ms`.
    pub(super) delivered_silence_due_ms: Option<i64>,
    /// `server_error` episodes folded from the redacted JSONL spool, by
    /// episode key (`server_error:<service>:<fingerprint>:<first_at_ms>`).
    pub(super) server_episodes: BTreeMap<String, server_errors::ServerEpisode>,
    /// The JSONL tail cursor for [`Settings::server_error_log`].
    pub(super) server_error_watch: server_errors::SpoolWatch,
    /// Current episode key per `(service slug, fingerprint)` shape, used
    /// for quiet-gap continuity and the per-service shape cap.
    pub(super) server_shape_current: BTreeMap<(String, String), String>,
    /// Immutable startup overlap watermark (newest seeded `last_at_ms`)
    /// per `(service slug, fingerprint)` shape.
    pub(super) server_seed_watermarks: BTreeMap<(String, String), i64>,
    /// The newest drill run (`run` start ms) each [`super::operations::DrillScope`]
    /// has already seen a PASS for in this fold. R3 overlap ordering: an
    /// older run's failure that arrives after a newer run's pass is
    /// suppressed in memory (the persisted `after` run guard handles the
    /// restart replay and stale clears). A named controller pass also seeds
    /// the `ControllersRun` scope because reaching the per-controller loop
    /// proves the run restored its bundle.
    pub(super) drilled_pass_run: BTreeMap<super::operations::DrillScope, i64>,
    /// Each task's remote gate jobs as the last reading of the ledger found
    /// them (`alerts/gates.rs`, #742): what says a gate is judging the task
    /// and closes its `task_gate_wait_stalled` while it runs.
    pub(super) gate_jobs: BTreeMap<i64, Vec<GateJob>>,
    /// Each task's last gate episode the alert rows remember, by task: the
    /// job and when it was the episode's. Seeded from the rows a restarted
    /// loop reads back, so it composes the same key the ledger's sweep may
    /// no longer name.
    pub(super) gate_episodes: BTreeMap<i64, (String, i64)>,
}

/// What the supervisor has to dispatch, as one read of the attention view
/// found it (`agent_stuck`, objective 057).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Dispatch {
    /// It asks the owner a question (the attention view's `question`).
    pub(crate) question: bool,
    /// The plan's pending and told escalations.
    pub(crate) items: Vec<DispatchItem>,
}

/// One escalation of the supervisor's plan.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DispatchItem {
    pub(crate) tag: String,
    /// The agent it is about, when it is about one.
    pub(crate) agent: Option<String>,
    /// It is a worker's own judgement (attention, idle, a nudge that did
    /// not help), not a record the supervisor must act on.
    pub(crate) judgement: bool,
}

impl Dispatch {
    /// From [`crate::serve::attention::supervisor_dispatch`]'s answer.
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

impl LogWatch {
    fn new(subject: &'static str, path: Option<PathBuf>) -> Self {
        Self {
            subject,
            path,
            offset: 0,
            seated: false,
            carry: String::new(),
            said: false,
            last_match_ms: 0,
            last_line: None,
        }
    }
}

impl Monitor {
    /// The step with the environment's settings; the warnings are said once.
    pub(crate) fn from_env() -> (Self, Vec<String>) {
        let (settings, warnings) = Settings::from_env();
        (Self::with(settings), warnings)
    }

    pub(crate) fn with(settings: Settings) -> Self {
        let logs = vec![
            LogWatch::new("test", settings.test_log.clone()),
            LogWatch::new("live", settings.live_log.clone()),
        ];
        let server_error_watch = server_errors::SpoolWatch::new();
        Self {
            settings,
            boot: MonitorBoot::Unstarted,
            watermark: 0,
            watermark_xid: 0,
            control_after: spawn_postgres::CommittedWatermark::default(),
            mirror_snapshot: None,
            mirror_snapshot_xmax: 0,
            next_reading_ms: 0,
            next_bound_ms: None,
            known: BTreeMap::new(),
            tasks: HashMap::new(),
            missions: HashMap::new(),
            admitted: HashMap::new(),
            judge_down: HashMap::new(),
            owner_requests: BTreeMap::new(),
            auth: HashMap::new(),
            red: HashMap::new(),
            defects: Vec::new(),
            parked: BTreeMap::new(),
            backups: BTreeMap::new(),
            commands_after: 0,
            logs,
            unlocked_since: None,
            behind_since: BTreeMap::new(),
            away_once: BTreeMap::new(),
            messages_due: None,
            messages_after: 0,
            pending: BTreeMap::new(),
            messages_since: 0,
            messages_previous_since: 0,
            supervisor: None,
            supervisor_due_ms: 0,
            database_due_ms: 0,
            guardrail_due_ms: 0,
            guardrail_out: BTreeMap::new(),
            guardrail_back: BTreeMap::new(),
            guardrail_reads: guardrails::Reads::default(),
            guardrail_seed: GuardrailSeed::Unseeded,
            guardrail_judged: BTreeMap::new(),
            guardrail_in: BTreeMap::new(),
            stuck_judged: BTreeMap::new(),
            archives_after: 0,
            archives_due: true,
            archive_occurrences: BTreeMap::new(),
            delivered_silence_due_ms: None,
            server_episodes: BTreeMap::new(),
            server_error_watch,
            server_shape_current: BTreeMap::new(),
            server_seed_watermarks: BTreeMap::new(),
            drilled_pass_run: BTreeMap::new(),
            gate_jobs: BTreeMap::new(),
            gate_episodes: BTreeMap::new(),
        }
    }
}
