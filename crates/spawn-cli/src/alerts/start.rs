//! Alert monitor startup: mirror seeding, snapshot-consistent history replay, and startup reconciliation.

use std::collections::BTreeMap;

use serde_json::Value;
use spawn_postgres::{CommittedWatermark, PostgresStore};

use super::operations::deploy_cursor;
use super::state::{
    Mission, MissionGate, MissionPause, MissionWorkSource, Monitor, MonitorBoot, Row, Task,
};
use super::stuck::LIKELY;

const HISTORY_MS: i64 = 7 * 86_400_000;
const HISTORY_LIMIT: i64 = 5_000;
const COMMAND_LOOKBACK_MS: i64 = 600_000;

pub(super) struct HistoryReplay<'a> {
    mirror_wm: CommittedWatermark,
    snapshot: Option<&'a str>,
}

impl Monitor {
    pub(super) fn replay_history_with_page_size(
        &mut self,
        store: &PostgresStore,
        rows: &Value,
        replay: &HistoryReplay<'_>,
        now: i64,
        lines: &mut Vec<String>,
        page_limit: i64,
    ) -> Result<(), String> {
        self.replay_history_pages(store, replay, now, lines, page_limit)?;
        self.replay_deploys(store, rows, replay, now, lines)
    }

    fn replay_history_pages(
        &mut self,
        store: &PostgresStore,
        replay: &HistoryReplay<'_>,
        now: i64,
        lines: &mut Vec<String>,
        page_limit: i64,
    ) -> Result<(), String> {
        let since_ms = now.saturating_sub(HISTORY_MS);
        let mut cursor = (0_u64, 0_i64);
        loop {
            let history = store
                .alert_history_page(
                    since_ms,
                    page_limit,
                    replay.snapshot,
                    &cursor.0.to_string(),
                    cursor.1,
                )
                .map_err(|e| e.to_string())?;
            let owned = history.as_array().cloned().unwrap_or_default();
            let entries: Vec<&Value> = owned.iter().collect();
            let last_page =
                i64::try_from(entries.len()).unwrap_or(i64::MAX) < page_limit || page_limit <= 0;
            let page_end = self.feed_history_page(store, replay, &entries, now, lines, cursor)?;
            if last_page {
                break;
            }
            if page_end == cursor {
                return Err(format!(
                    "alert history page of {} did not advance past ({}, {})",
                    entries.len(),
                    cursor.0,
                    cursor.1
                ));
            }
            cursor = page_end;
        }
        Ok(())
    }

    fn feed_history_page(
        &mut self,
        store: &PostgresStore,
        replay: &HistoryReplay<'_>,
        entries: &[&Value],
        now: i64,
        lines: &mut Vec<String>,
        mut cursor: (u64, i64),
    ) -> Result<(u64, i64), String> {
        for entry in entries {
            let id = entry["event_id"].as_i64().unwrap_or_default();
            let xid = Self::parse_xid(&entry["commit_xid"]);
            if (xid, id) <= cursor {
                return Err(format!(
                    "alert history page did not advance past ({}, {}): got ({xid}, {id})",
                    cursor.0, cursor.1
                ));
            }
            cursor = (xid, id);
            if replay.snapshot.is_none() && CommittedWatermark::new(xid, id) > replay.mirror_wm {
                continue;
            }
            let at = entry["at_ms"].as_i64().unwrap_or(now);
            let mut fed = Vec::new();
            self.feed(id, at, &entry["record"], &mut fed);
            self.flush(store, now, &fed, lines);
        }
        Ok(cursor)
    }

    fn replay_deploys(
        &mut self,
        store: &PostgresStore,
        rows: &Value,
        replay: &HistoryReplay<'_>,
        now: i64,
        lines: &mut Vec<String>,
    ) -> Result<(), String> {
        let cursor = deploy_cursor(&rows["rows"]);
        let since = if cursor == 0 {
            now.saturating_sub(HISTORY_MS)
        } else {
            0
        };
        let deploys = store
            .alert_deploys_in_snapshot(
                cursor,
                replay.mirror_wm.event_id,
                since,
                HISTORY_LIMIT,
                replay.snapshot,
            )
            .map_err(|e| e.to_string())?;
        for entry in deploys.as_array().into_iter().flatten() {
            let id = entry["event_id"].as_i64().unwrap_or_default();
            let mut fed = Vec::new();
            self.deploy_record(id, &entry["record"], &mut fed);
            self.flush(store, now, &fed, lines);
        }
        Ok(())
    }

    pub(super) fn start(
        &mut self,
        store: &PostgresStore,
        lines: &mut Vec<String>,
    ) -> Result<(), String> {
        self.start_with_history_page(store, lines, HISTORY_LIMIT)
    }

    pub(super) fn start_with_history_page(
        &mut self,
        store: &PostgresStore,
        lines: &mut Vec<String>,
        page_limit: i64,
    ) -> Result<(), String> {
        let (mirror, stalls, rows) = store.alert_startup().map_err(|e| e.to_string())?;
        let watermark = mirror["watermark"]
            .as_i64()
            .ok_or_else(|| "the alert mirror holds no watermark".to_string())?;
        let mirror_wm =
            CommittedWatermark::new(Self::parse_xid(&mirror["watermark_xid"]), watermark);
        let clock_wm = mirror["clock"].as_i64().map_or(mirror_wm, |id| {
            CommittedWatermark::new(Self::parse_xid(&mirror["clock_xid"]), id)
        });
        let mirror_snapshot = mirror["snapshot"].as_str().map(str::to_string);
        let mirror_snapshot_xmax = Self::parse_xid(&mirror["snapshot_xmax"]);
        let now = mirror["now_ms"]
            .as_i64()
            .unwrap_or_else(|| store.now_ms().unwrap_or_default());
        self.seed_mirror(&mirror);
        self.seed_task_stall_since(&stalls);
        self.seed_rows(&rows["rows"]);
        self.seed_gate_episodes(&rows["rows"]);
        let pre_existing_halted = self.pre_existing_halted_missions();
        self.seed_stuck_ended(store)?;
        let replay = HistoryReplay {
            mirror_wm,
            snapshot: mirror_snapshot.as_deref(),
        };
        self.replay_history_with_page_size(store, &rows, &replay, now, lines, page_limit)?;
        self.sync_mirror_unhalted(&mirror, &pre_existing_halted);
        let mut events = Vec::new();
        self.closed_defects(None, now, &mut events);
        self.reconcile_mission_halted(now, &mut events);
        self.start_parked(&mirror, now, &mut events);
        self.commands_after = now.saturating_sub(COMMAND_LOOKBACK_MS);
        let (observations, commands) = store
            .alert_changes(self.commands_after)
            .map_err(|e| e.to_string())?;
        self.read_supervisor(store, now, &observations, lines);
        self.observe(&observations, &mut events);
        self.commands(&commands, &mut events);
        let messages = store
            .alert_messages_all(self.settings.message_taken_ms, &self.open_messages())
            .map_err(|e| e.to_string())?;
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
        self.seed_owner_requests(store, now, &mut events)?;
        for log in &mut self.logs {
            let open = self
                .known
                .values()
                .filter(|r| r.open() && r.kind == "postgres_crash" && r.subject == log.subject)
                .max_by_key(|r| r.fired_at_ms);
            if let Some(row) = open {
                log.last_match_ms = row.fired_at_ms;
                log.last_line = row.evidence["lines"]
                    .as_array()
                    .and_then(|l| l.last())
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
        }
        self.flush(store, now, &events, lines);
        self.boot = MonitorBoot::Started;
        self.next_reading_ms = now;
        self.plan(now);
        Ok(())
    }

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
                    .filter(|r| r.kind == "agent_stuck" && r.subject == *session)
                    .filter_map(|r| r.evidence["event_id"].as_i64())
                    .max()
                    .unwrap_or(0);
                (session.clone(), after)
            })
            .unzip();
        let ended = store
            .alert_stuck_ended(&sessions, &after, LIKELY)
            .map_err(|e| e.to_string())?;
        for session in ended
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            self.stuck_judged.remove(session);
        }
        Ok(())
    }

    fn seed_mirror(&mut self, mirror: &Value) {
        for m in mirror["missions"].as_array().into_iter().flatten() {
            let id = m["id"].as_i64().unwrap_or_default();
            self.missions.insert(
                id,
                Mission {
                    state: m["state"].as_str().unwrap_or("open").to_string(),
                    halted: m["halted"].as_str().map(str::to_string),
                    rejections: m["gate_rejections"].as_i64().unwrap_or_default(),
                    run_objective: m["gate_rejection_objective"].as_i64(),
                    aborts: m["gate_aborts"].as_i64().unwrap_or_default(),
                    escalated: m["gate_room_escalated"].as_bool().unwrap_or(false),
                    accept: m["accept"].as_str().map(str::to_string),
                    gate: if m["gated"].as_bool().unwrap_or(false) {
                        MissionGate::Gated
                    } else {
                        MissionGate::ReviewOnly
                    },
                    closed_event: m["closed_event"].as_i64(),
                    work_source: if m["backlog"].as_bool().unwrap_or(false) {
                        MissionWorkSource::Backlog
                    } else {
                        MissionWorkSource::Owner
                    },
                    idle: m["idle"]["at_ms"]
                        .as_i64()
                        .zip(m["idle"]["event_id"].as_i64()),
                    pause: if m["paused"].as_bool().unwrap_or(false) {
                        MissionPause::Paused
                    } else {
                        MissionPause::Running
                    },
                },
            );
        }
        for t in mirror["tasks"].as_array().into_iter().flatten() {
            let id = t["id"].as_i64().unwrap_or_default();
            self.tasks.insert(
                id,
                Task {
                    mission: t["mission"].as_i64().unwrap_or_default(),
                    state: t["state"].as_str().map(str::to_string),
                    agent: t["agent_id"].as_str().unwrap_or("").to_string(),
                    objective: t["objective"].as_i64(),
                    revisions: t["revisions"].as_i64().unwrap_or_default(),
                    assigned_event: t["assigned_event"].as_i64(),
                    assigned_at: t["assigned_at_ms"].as_i64().unwrap_or_default(),
                    agent_free: t["agent_free"].as_bool().unwrap_or(true),
                    revise_since_ms: None,
                    reported_since_ms: None,
                },
            );
        }
    }

    fn seed_task_stall_since(&mut self, rows: &Value) {
        for row in rows.as_array().into_iter().flatten() {
            let (Some(id), Some(state), Some(since)) = (
                row["task_id"].as_i64(),
                row["state"].as_str(),
                row["since_ms"].as_i64(),
            ) else {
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
    }
}
