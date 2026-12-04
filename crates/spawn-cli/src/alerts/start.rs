//! The start: what a fresh or restarted step reads back from the store (its
//! alerts, the mirror of missions and tasks, the history it replays), so it
//! fires nothing twice and still knows what is open.

use std::collections::BTreeMap;

use serde_json::Value;
use spawn_postgres::PostgresStore;

use super::operations::deploy_cursor;
use super::state::{Mission, Monitor, Row, Task};
use super::stuck::LIKELY;

/// How far back a restarted loop reads the alert-family records: a condition
/// older than this has long been recorded (or is a new one).
const HISTORY_MS: i64 = 7 * 86_400_000;

const HISTORY_LIMIT: i64 = 5_000;

/// How far back a restarted loop looks for commands that finished failed.
const COMMAND_LOOKBACK_MS: i64 = 600_000;

impl Monitor {
    /// Replay alert-family history and deploy outcomes visible in `MIRROR`'s
    /// snapshot so restarts preserve state without double-folding concurrent
    /// writes.
    fn replay_history_and_deploys(
        &mut self,
        store: &PostgresStore,
        rows: &Value,
        mirror_wm: spawn_postgres::CommittedWatermark,
        mirror_snapshot: Option<&str>,
        now: i64,
        lines: &mut Vec<String>,
    ) -> Result<(), String> {
        let history = store
            .alert_history_in_snapshot(
                now.saturating_sub(HISTORY_MS),
                HISTORY_LIMIT,
                mirror_snapshot,
            )
            .map_err(|error| error.to_string())?;
        // Each record is recorded before the next is read, so a later record
        // in the same history (a halt's resume, a good drill after a failed
        // one) finds the alert its predecessor fired and clears it, naming
        // itself; a record older than an open alert's own clears nothing
        // ([`after`]).
        // Records committed outside `MIRROR`'s snapshot are withheld for the
        // checks so nothing folds twice (objective 106).
        for entry in history.as_array().into_iter().flatten() {
            let id = entry["event_id"].as_i64().unwrap_or_default();
            if mirror_snapshot.is_none() {
                let pos = spawn_postgres::CommittedWatermark::new(
                    Self::parse_xid(&entry["commit_xid"]),
                    id,
                );
                if pos > mirror_wm {
                    continue;
                }
            }
            let at = entry["at_ms"].as_i64().unwrap_or(now);
            let mut fed = Vec::new();
            self.feed(id, at, &entry["record"], &mut fed);
            self.flush(store, now, &fed, lines);
        }
        // The deploys' records are no part of the history: a deploy restarts
        // the loop and only then records how it ended (deploy/deploy.sh), so
        // its record is often at or below this start's watermark, where no
        // check feeds it. They are replayed from the last deploy record the
        // `deploy_failed` alerts name ([`deploy_cursor`]), one at a time as
        // above: the first success after an open alert's failure clears it,
        // and a failure recorded while the loop was down fires once. With no
        // such alert yet, the history's span bounds the read.
        let cursor = deploy_cursor(&rows["rows"]);
        let since = if cursor == 0 {
            now.saturating_sub(HISTORY_MS)
        } else {
            0
        };
        let deploys = store
            .alert_deploys_in_snapshot(
                cursor,
                mirror_wm.event_id,
                since,
                HISTORY_LIMIT,
                mirror_snapshot,
            )
            .map_err(|error| error.to_string())?;
        for entry in deploys.as_array().into_iter().flatten() {
            let id = entry["event_id"].as_i64().unwrap_or_default();
            let mut fed = Vec::new();
            self.deploy_record(id, &entry["record"], &mut fed);
            self.flush(store, now, &fed, lines);
        }
        Ok(())
    }

    /// Read what the step needs back: its alerts, the missions and tasks, the
    /// pending records, and where the event log stands.
    pub(super) fn start(
        &mut self,
        store: &PostgresStore,
        lines: &mut Vec<String>,
    ) -> Result<(), String> {
        let mirror = store.alert_mirror().map_err(|error| error.to_string())?;
        // Where the event log stood when the missions and tasks were read,
        // from the same snapshot (objective 106): every record visible in
        // `MIRROR`'s snapshot is replayed at start and excluded in `CONTROL`,
        // while records outside that snapshot (including earlier-XID concurrent
        // writers that commit later) are delivered cleanly on subsequent checks.
        let watermark = mirror["watermark"]
            .as_i64()
            .ok_or_else(|| "the alert mirror holds no watermark".to_string())?;
        let mirror_wm = spawn_postgres::CommittedWatermark::new(
            Self::parse_xid(&mirror["watermark_xid"]),
            watermark,
        );
        let clock_wm = mirror["clock"].as_i64().map_or(mirror_wm, |id| {
            spawn_postgres::CommittedWatermark::new(Self::parse_xid(&mirror["clock_xid"]), id)
        });
        let mirror_snapshot = mirror["snapshot"].as_str().map(str::to_string);
        let mirror_snapshot_xmax = Self::parse_xid(&mirror["snapshot_xmax"]);
        let now = mirror["now_ms"]
            .as_i64()
            .unwrap_or_else(|| store.now_ms().unwrap_or_default());
        self.seed_mirror(&mirror);
        // The mirror has the folded state but no state-entry time; rebuild
        // the two stall watches' `since` fields from the control stream so a
        // restarted loop still alerts on a task already stalled (the
        // watchdog-1204 loops ended only at a deploy/restart).
        self.seed_task_stall_since(store)?;
        let rows = store.alert_rows().map_err(|error| error.to_string())?;
        self.seed_rows(&rows["rows"]);
        self.seed_stuck_ended(store)?;
        self.replay_history_and_deploys(
            store,
            &rows,
            mirror_wm,
            mirror_snapshot.as_deref(),
            now,
            lines,
        )?;
        let mut events = Vec::new();
        // An alert read back whose missions all closed while the loop was
        // down, or before it fired (an owner alert of before objective 056,
        // one per mission), names no open mission: it clears now.
        self.closed_defects(None, now, &mut events);
        self.start_parked(&mirror, now, &mut events);
        let observations = store
            .alert_observations()
            .map_err(|error| error.to_string())?;
        self.read_supervisor(store, now, &observations, lines);
        self.observe(&observations, &mut events);
        self.commands_after = now.saturating_sub(COMMAND_LOOKBACK_MS);
        let commands = store
            .alert_failed_commands(self.commands_after)
            .map_err(|error| error.to_string())?;
        self.commands(&commands, &mut events);
        // The messages, read back as they stand: an alert the store holds
        // fires nothing again, and one due while the loop was down fires.
        let messages = store
            .alert_messages_all(self.settings.message_taken_ms, &self.open_messages())
            .map_err(|error| error.to_string())?;
        self.messages(&messages, &mut events);
        self.set_watermark_pos(clock_wm);
        self.control_after = clock_wm;
        if clock_wm.commit_xid < mirror_snapshot_xmax {
            self.mirror_snapshot = mirror_snapshot;
            self.mirror_snapshot_xmax = mirror_snapshot_xmax;
        } else {
            self.mirror_snapshot = None;
            self.mirror_snapshot_xmax = 0;
        }
        // Read after the watermark: a request or an outcome recorded since
        // is in both reads, and folds the same.
        self.seed_owner_requests(store, now, &mut events)?;
        for log in &mut self.logs {
            let open = self
                .known
                .iter()
                .filter(|(_, row)| {
                    row.open() && row.kind == "postgres_crash" && row.subject == log.subject
                })
                .max_by_key(|(_, row)| row.fired_at_ms);
            if let Some((_, row)) = open {
                log.last_match_ms = row.fired_at_ms;
                log.last_line = row.evidence["lines"]
                    .as_array()
                    .and_then(|lines| lines.last())
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
        }
        self.flush(store, now, &events, lines);
        self.started = true;
        self.next_reading_ms = now;
        self.plan(now);
        Ok(())
    }

    /// The alert `rows` the store holds (oldest first), as the start reads
    /// them back: the keys known, and what each kind keeps from them.
    pub(super) fn seed_rows(&mut self, rows: &Value) {
        for row in rows.as_array().into_iter().flatten() {
            if let Some((key, row)) = Row::from_value(row) {
                self.known.insert(key, row);
            }
        }
        self.seed_judged(rows);
        self.seed_stuck_judged(rows);
        self.seed_red();
        self.seed_defects();
        self.seed_parked();
        self.seed_server_errors(rows);
    }

    /// The judged stuck stretches in the alert `rows` the loop starts with
    /// (oldest first, issue #80): each session whose newest `agent_stuck`
    /// was cleared by a judgement (its cleared evidence `{judged}`; only a
    /// verdict other than `right` clears), with that alert's execution. A
    /// newer alert of the session means its stretch had ended: none kept.
    /// [`Monitor::seed_stuck_ended`] then drops the ones whose stretch ended
    /// after their alert, while the loop ran or was down; the start's first
    /// pass, the ones whose execution ended or is no longer current.
    fn seed_stuck_judged(&mut self, rows: &Value) {
        let mut newest: BTreeMap<String, (i64, Option<Option<i64>>)> = BTreeMap::new();
        for row in rows.as_array().into_iter().flatten() {
            if row["kind"] != "agent_stuck" {
                continue;
            }
            let Some(session) = row["subject"].as_str() else {
                continue;
            };
            let fired = row["fired_at_ms"].as_i64().unwrap_or(0);
            let judged = row["cleared_evidence"]["judged"]
                .is_string()
                .then(|| row["evidence"]["execution_event"].as_i64());
            if newest.get(session).is_none_or(|(at, _)| fired >= *at) {
                newest.insert(session.to_string(), (fired, judged));
            }
        }
        for (session, (_, judged)) in newest {
            if let Some(execution) = judged {
                self.stuck_judged.insert(session, execution);
            }
        }
    }

    /// The judged stuck stretches the start rebuilt that have ended
    /// (issue #80, review 519-a F1): a session that recorded, after the
    /// judgement its judged alert fired on, one under 0.5 or a rules one
    /// with no `stuck` holds nothing. A hold ends unwritten, so its judged
    /// row stays the session's newest; without this a stretch that ended
    /// while the loop ran would be held again at a restart, and a new one
    /// begun while the loop was down would fire none. An alert with no
    /// judgement in its evidence is read from the session's first.
    fn seed_stuck_ended(&mut self, store: &PostgresStore) -> Result<(), String> {
        if self.stuck_judged.is_empty() {
            return Ok(());
        }
        let (sessions, after): (Vec<String>, Vec<i64>) = self
            .stuck_judged
            .keys()
            .map(|session| {
                let after = self
                    .known
                    .values()
                    .filter(|row| row.kind == "agent_stuck" && row.subject == *session)
                    .filter_map(|row| row.evidence["event_id"].as_i64())
                    .max()
                    .unwrap_or(0);
                (session.clone(), after)
            })
            .unzip();
        let ended = store
            .alert_stuck_ended(&sessions, &after, LIKELY)
            .map_err(|error| error.to_string())?;
        for session in ended.as_array().into_iter().flatten() {
            if let Some(session) = session.as_str() {
                self.stuck_judged.remove(session);
            }
        }
        Ok(())
    }

    /// The missions and tasks as the start's mirror read them.
    fn seed_mirror(&mut self, mirror: &Value) {
        for mission in mirror["missions"].as_array().into_iter().flatten() {
            let id = mission["id"].as_i64().unwrap_or_default();
            self.missions.insert(
                id,
                Mission {
                    state: mission["state"].as_str().unwrap_or("open").to_string(),
                    halted: mission["halted"].as_str().map(str::to_string),
                    rejections: mission["gate_rejections"].as_i64().unwrap_or_default(),
                    run_objective: mission["gate_rejection_objective"].as_i64(),
                    aborts: mission["gate_aborts"].as_i64().unwrap_or_default(),
                    escalated: mission["gate_room_escalated"].as_bool().unwrap_or(false),
                    accept: mission["accept"].as_str().map(str::to_string),
                    // MIRROR emits `gated` as `m.gate is not null`; the
                    // live `mission.configured` fold maintains the same
                    // field for records folded after start.
                    has_gate: mission["gated"].as_bool().unwrap_or(false),
                    closed_event: mission["closed_event"].as_i64(),
                    backlog: mission["backlog"].as_bool().unwrap_or(false),
                    idle: mission["idle"]["at_ms"]
                        .as_i64()
                        .zip(mission["idle"]["event_id"].as_i64()),
                    paused: mission["paused"].as_bool().unwrap_or(false),
                },
            );
        }
        for task in mirror["tasks"].as_array().into_iter().flatten() {
            let id = task["id"].as_i64().unwrap_or_default();
            self.tasks.insert(
                id,
                Task {
                    mission: task["mission"].as_i64().unwrap_or_default(),
                    state: task["state"].as_str().map(str::to_string),
                    agent: task["agent_id"].as_str().unwrap_or("").to_string(),
                    objective: task["objective"].as_i64(),
                    revisions: task["revisions"].as_i64().unwrap_or_default(),
                    assigned_event: task["assigned_event"].as_i64(),
                    assigned_at: task["assigned_at_ms"].as_i64().unwrap_or_default(),
                    agent_free: task["agent_free"].as_bool().unwrap_or(true),
                    // Filled by [`Monitor::seed_task_stall_since`] from the
                    // control stream for tasks currently in revise/reported;
                    // None means the entry time is unknown, and the stall
                    // bounds neither fire nor clear on that uncertainty.
                    revise_since_ms: None,
                    reported_since_ms: None,
                },
            );
        }
    }

    /// Fill the stall watches' state-entry times from `TASK_STALL_SINCE`.
    /// Only a timing that describes the state the mirror folded is adopted:
    /// a commit racing the two start reads is folded on the first control
    /// pass, which sets the same fields from the record itself.
    fn seed_task_stall_since(&mut self, store: &PostgresStore) -> Result<(), String> {
        let rows = store
            .alert_task_stall_since()
            .map_err(|error| error.to_string())?;
        for row in rows.as_array().into_iter().flatten() {
            let Some(id) = row["task_id"].as_i64() else {
                continue;
            };
            let Some(state) = row["state"].as_str() else {
                continue;
            };
            let Some(since) = row["since_ms"].as_i64() else {
                continue;
            };
            let Some(task) = self.tasks.get_mut(&id) else {
                continue;
            };
            if task.state.as_deref() != Some(state) {
                continue;
            }
            match state {
                "revise" => task.revise_since_ms = Some(since),
                "reported" => task.reported_since_ms = Some(since),
                _ => {}
            }
        }
        Ok(())
    }
}
