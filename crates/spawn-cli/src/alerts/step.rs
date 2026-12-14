//! One pass of the step: read what is new, feed each control record to its
//! kind, take the readings and the bounds that fall due, record, and plan
//! the next due time.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::guardrails;
use super::state::{Event, Monitor};

/// The most control records one pass handles; the next pass goes on.
pub(super) const BATCH: i64 = 500;

impl Monitor {
    pub(super) fn watermark_pos(&self) -> spawn_postgres::CommittedWatermark {
        spawn_postgres::CommittedWatermark::new(self.watermark_xid, self.watermark)
    }

    pub(super) fn set_watermark_pos(&mut self, pos: spawn_postgres::CommittedWatermark) {
        self.watermark = pos.event_id;
        self.watermark_xid = pos.commit_xid;
    }

    /// Parse a serialized `xid8` string field from alert JSON payloads.
    pub(super) fn parse_xid(value: &serde_json::Value) -> u64 {
        value
            .as_str()
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(0)
    }

    /// Advance `control_after` and consume any control records since the last
    /// check, skipping transactions already reflected in [`Self::mirror_snapshot`].
    fn advance_control(
        &mut self,
        store: &PostgresStore,
        now: i64,
        clock_wm: spawn_postgres::CommittedWatermark,
        lines: &mut Vec<String>,
    ) -> Result<(), String> {
        let batch = store
            .alert_control_excluding(
                self.control_after.event_id,
                BATCH,
                self.mirror_snapshot.as_deref(),
            )
            .map_err(|error| error.to_string())?;
        let records = batch["records"].as_array().map_or(&[][..], Vec::as_slice);
        // One record at a time, as at the start: a halt and its resume
        // in one batch end cleared, naming the resume.
        for entry in records {
            let id = entry["event_id"].as_i64().unwrap_or_default();
            let at = entry["at_ms"].as_i64().unwrap_or(now);
            let mut fed = Vec::new();
            self.feed(id, at, &entry["record"], &mut fed);
            self.flush(store, now, &fed, lines);
        }
        let batch_wm = batch["watermark"].as_i64().map_or(clock_wm, |id| {
            spawn_postgres::CommittedWatermark::new(Self::parse_xid(&batch["watermark_xid"]), id)
        });
        let next_pos = batch["next"].as_i64().map_or(self.control_after, |id| {
            spawn_postgres::CommittedWatermark::new(Self::parse_xid(&batch["next_xid"]), id)
        });
        // What the step has read: the last control record when the
        // batch was cut at its limit (the rest waits for the next
        // check), and otherwise everything up to CONTROL's own committed
        // frontier so mid-step commits are never replayed (objective 023).
        if i64::try_from(records.len()).unwrap_or(i64::MAX) < BATCH {
            let advanced = clock_wm.max(batch_wm);
            self.set_watermark_pos(self.watermark_pos().max(advanced));
            self.control_after = self.control_after.max(advanced);
        } else {
            self.control_after = self.control_after.max(next_pos);
            if next_pos < clock_wm {
                self.set_watermark_pos(self.watermark_pos().max(next_pos));
            }
        }
        if self.control_after.commit_xid >= self.mirror_snapshot_xmax {
            self.mirror_snapshot = None;
        }
        Ok(())
    }

    /// One pass: read what is new, decide, record. Returns lines for the
    /// loop's log. Never fails the loop: the caller says the error and tries
    /// again at the next check.
    pub(crate) fn check(&mut self, store: &PostgresStore) -> Result<Vec<String>, String> {
        let mut lines = Vec::new();
        if self.boot == super::state::MonitorBoot::Unstarted {
            self.start(store, &mut lines)?;
        }
        let (clock_wm, now) = store
            .alert_clock_watermark()
            .map_err(|error| error.to_string())?;
        let reading_due = now >= self.next_reading_ms;
        let bound_due = self.next_bound_ms.is_some_and(|due| now >= due);
        // A Core lines reading in flight is looked at by every check.
        let guardrails_due = self.guardrail_reads.in_flight();
        if clock_wm <= self.watermark_pos()
            && !reading_due
            && !bound_due
            && !guardrails_due
            && !self.archives_due
        {
            return Ok(lines);
        }
        let mut events = Vec::new();
        let moved = clock_wm > self.watermark_pos();
        if moved {
            self.advance_control(store, now, clock_wm, &mut lines)?;
            let (observations, commands) = store
                .alert_changes(self.commands_after)
                .map_err(|error| error.to_string())?;
            self.read_supervisor(store, now, &observations, &mut lines);
            self.observe(&observations, &mut events);
            self.commands(&commands, &mut events);
            self.commands_after = now.saturating_sub(1000);
        }
        // The messages are read when the log moved (a new command, a taking,
        // an end or a transcript event all append) and when a pending one
        // falls due: the new commands, the pending ones due, and the open
        // alerts' whose session took a message, ended or recorded a
        // `source = 'claude'` transcript event since, so an idle pass reads
        // next to nothing (objective 023).
        if moved || self.messages_due.is_some_and(|due| now >= due) {
            self.read_messages(store, now, &mut events, &mut lines);
        }
        // The transcript archive's events: at the first check, when the log
        // moved, and after a read that failed (objective 193).
        self.read_archives(store, now, moved, &mut lines);
        let task_stalled_due = self.delivered_silence_due_ms.is_some_and(|due| now >= due);
        let periodic = reading_due
            .then(|| {
                store
                    .alert_periodic(
                        now.saturating_sub(super::gates::GATE_JOB_WINDOW_MS),
                        self.settings.task_stalled_ms > 0,
                    )
                    .ok()
            })
            .flatten();
        if let Some([_, _, _, _, activity]) = &periodic {
            self.task_activity(activity, now, &mut events);
        } else if reading_due || task_stalled_due {
            self.read_task_activity(store, now, &mut events, &mut lines);
        }
        if reading_due {
            self.next_reading_ms = now.saturating_add(self.settings.check_ms);
            self.read_host(now, &mut events, &mut lines);
            self.read_integrator(store, now, &mut events, &mut lines);
            self.read_controllers(store, now, &mut events, &mut lines);
            if let Some([sources, jobs, ..]) = &periodic {
                let watched = super::sources::host_sources(sources);
                events.extend(self.source_events(&watched, crate::sources::source_readable, now));
                self.gates(jobs, now, &mut events);
            } else {
                self.read_sources(store, now, &mut events, &mut lines);
                self.read_gates(store, now, &mut events, &mut lines);
            }
            self.read_defect_gates(store, now, &mut events, &mut lines);
            self.read_budgets(store, now, &mut events, &mut lines);
            self.read_unverified(store, now, &mut events, &mut lines);
            if let Some([_, _, reds, streaks, _]) = &periodic {
                self.source_reds(now, reds, &mut events);
                self.host_fault_streaks(now, streaks, &mut events);
            } else {
                self.read_source_reds(store, now, &mut events, &mut lines);
                self.read_host_fault_streaks(store, now, &mut events, &mut lines);
            }
            self.read_idle(now, &mut events);
            if now >= self.database_due_ms {
                self.database_due_ms = now.saturating_add(self.settings.database_ms);
                self.read_databases(store, now, &mut events, &mut lines);
            }
            if now >= self.guardrail_due_ms {
                self.guardrail_due_ms = now.saturating_add(self.settings.guardrail_ms);
                self.start_guardrails(now);
            }
        }
        self.poll_guardrails(now, &mut events, &mut lines);
        self.bounds(now, &mut events);
        self.flush(store, now, &events, &mut lines);
        self.plan(now);
        Ok(lines)
    }

    /// The earliest time the step waits for even when no record is
    /// written: its next host reading (`SPAWN_ALERT_CHECK_SECS`), a
    /// bound's due time, or, while a Core lines reading runs on its thread,
    /// the next look at it (alerts/guardrails.rs). Before the first check it
    /// is `0`, so a fresh loop runs it once.
    pub(crate) fn due_ms(&self) -> i64 {
        let due = self.next_bound_ms.map_or(self.next_reading_ms, |bound| {
            bound.min(self.next_reading_ms)
        });
        // While a Core lines reading runs, look again shortly.
        self.guardrail_reads
            .poll_ms()
            .map_or(due, |poll| poll.min(due))
    }

    /// One control record the step has not seen: fold it into what the step
    /// knows and decide the alerts it makes.
    pub(super) fn feed(&mut self, event_id: i64, at_ms: i64, record: &Value, out: &mut Vec<Event>) {
        let Some(kind) = record["type"].as_str() else {
            return;
        };
        match kind {
            "task.assigned" | "task.delivered" | "task.reported" | "task.gated"
            | "task.reviewed" | "task.landed" | "task.aborted" | "task.over_budget"
            | "task.cancelled" | "task.restarted" => self.task_record(event_id, at_ms, record, out),
            "task.released" => {
                if let Some(task) = record["id"].as_i64() {
                    self.parked_record(event_id, task, record, out);
                }
            }
            "mission.added" | "mission.closed" | "mission.halted" | "mission.resumed"
            | "mission.configured" => self.mission_record(event_id, at_ms, record, out),
            "mission.paused" | "mission.unpaused" => {
                self.pause_record(event_id, at_ms, record, out);
            }
            "admission.waiting" | "admission.admitted" => {
                self.admission_record(event_id, at_ms, record, out);
            }
            "backup.dumped" | "backup.bundled" => self.backup_record(event_id, at_ms, record, out),
            "backup.verified" => self.verified_record(event_id, record, out),
            // The restore drills' verdicts (objective 198/199 and the
            // missions/transcripts/sync drills) share the `drill_failed`
            // kind and its per-occurrence key; the handler scopes the
            // subject to the controller or the drilled resource. Before
            // PR #523 these four types fell through `_ => {}` and a red
            // controllers drill reached neither alerts nor Home.
            "backup.drilled.controllers"
            | "backup.drilled.missions"
            | "backup.drilled.transcripts"
            | "backup.drilled.sync" => self.drilled_record(event_id, record, out),
            "deploy.finished" => self.deploy_record(event_id, record, out),
            "execution.interrupted" | "execution.cleared" => {
                self.auth_record(event_id, record, out);
            }
            "host.judge" => self.judge_record(event_id, at_ms, record, out),
            "source.moved" => {
                self.owner_request_ended(event_id, record, out);
                self.owner_landing(event_id, record, out);
                self.source_moved_clears(event_id, record, out);
            }
            "source.push_requested" => self.owner_request(event_id, at_ms, record),
            "source.push_refused" => self.owner_request_ended(event_id, record, out),
            "alert.judged" => self.judged_record(record),
            _ => {}
        }
    }

    /// The owner judged an alert (`spawn alert judge`, objective 092): an
    /// open one is cleared by it, so the step clears it no more, and a later
    /// occurrence of its kind and subject fires anew. Judged `right`
    /// (objective 148) it stays open: its condition still clears it.
    /// A `guardrail_out_of_range` alert judged so keeps its stretch
    /// (objective 209): [`Monitor::judged_stretch`]. So does an
    /// `agent_stuck` (issue #80): its session fires none until its stuck
    /// stretch ends ([`Monitor::observe`]). Open, the alert's stretch had
    /// not ended by any judgement the step read under 0.5 or by an end:
    /// either would have cleared it. A rules judgement clears no open
    /// alert, so one judged after it holds the stretch current then.
    fn judged_record(&mut self, record: &Value) {
        if record["verdict"] == "right" {
            return;
        }
        let mut stretch = None;
        if let Some(row) = record["key"]
            .as_str()
            .and_then(|key| self.known.get_mut(key))
            && row.open()
        {
            row.state = "cleared".to_string();
            if row.kind == guardrails::KIND || row.kind == "agent_stuck" {
                stretch = Some((row.kind.clone(), row.subject.clone(), row.evidence.clone()));
            }
        }
        match stretch {
            Some((kind, subject, evidence)) if kind == "agent_stuck" => {
                self.stuck_judged
                    .insert(subject, evidence["execution_event"].as_i64());
            }
            Some((_, subject, evidence)) => self.judged_stretch(&subject, &evidence),
            None => {}
        }
    }

    /// The bounds that fall due: an undelivered task, an admission's wait, a
    /// judge that answers nothing, a backup's age, a crash line gone quiet.
    pub(super) fn bounds(&mut self, now: i64, out: &mut Vec<Event>) {
        for (id, task) in &self.tasks {
            let Some(assigned) = task.assigned_event else {
                continue;
            };
            if task.state.as_deref() != Some("assigned") || !task.agent_free {
                continue;
            }
            let due = task
                .assigned_at
                .saturating_add(self.settings.undelivered_ms);
            if now < due {
                continue;
            }
            let key = format!("task_undelivered:{id}:{assigned}");
            if self.known.contains_key(&key) {
                continue;
            }
            out.push(Event::Fire {
                key,
                kind: "task_undelivered",
                subject: format!("task #{id}"),
                evidence: json!({
                    "task": id, "mission": task.mission, "agent_id": task.agent,
                    "assigned_event_id": assigned, "assigned_at_ms": task.assigned_at,
                    "waited_ms": now.saturating_sub(task.assigned_at),
                    "threshold_ms": self.settings.undelivered_ms,
                    "event_id": assigned,
                }),
                text: format!(
                    "task #{id} has been assigned for {} s with its agent free",
                    now.saturating_sub(task.assigned_at) / 1000
                ),
                notice: false,
            });
        }
        // Watchdog-1204 item 2: revise/reported stalls with no record
        // movement; their dues are planned in `plan` so the loop wakes at
        // the threshold.
        self.task_stall_bounds(now, out);
        for (matched, pending) in &self.admitted {
            let due = pending.at_ms.saturating_add(self.settings.admission_ms);
            let key = format!("admission_wait:{}", pending.event_id);
            if now < due || self.known.contains_key(&key) {
                continue;
            }
            out.push(Event::Fire {
                key,
                kind: "admission_wait",
                subject: pending.subject.clone(),
                evidence: json!({
                    "kind": pending.evidence["kind"],
                    "envelope_bytes": pending.evidence["envelope_bytes"],
                    "measure": pending.evidence["measure"],
                    "measured_bytes": pending.evidence["measured_bytes"],
                    "threshold_bytes": pending.evidence["threshold_bytes"],
                    "waited_ms": now.saturating_sub(pending.at_ms),
                    "threshold_ms": self.settings.admission_ms,
                    "event_id": pending.event_id,
                }),
                text: format!(
                    "{} has waited {} s to be admitted",
                    matched,
                    now.saturating_sub(pending.at_ms) / 1000
                ),
                notice: false,
            });
        }
        self.judge_bounds(now, out);
        self.owner_request_bounds(now, out);
        for (subject, max_age) in [
            ("dump", self.settings.dump_max_age_ms),
            ("bundle", self.settings.bundle_max_age_ms),
        ] {
            let Some(backup) = self.backups.get(subject) else {
                continue;
            };
            let due = backup.at_ms.saturating_add(max_age);
            let key = format!("backup_stale:{subject}:{}", backup.event_id);
            if now < due || self.known.contains_key(&key) {
                continue;
            }
            let age = now.saturating_sub(backup.at_ms);
            out.push(Event::Fire {
                key,
                kind: "backup_stale",
                subject: subject.to_string(),
                evidence: json!({
                    "key": backup.key, "age_secs": age / 1000,
                    "max_age_secs": max_age / 1000, "event_id": backup.event_id,
                }),
                text: format!(
                    "the newest {subject} is {} s old (its schedule allows {} s)",
                    age / 1000,
                    max_age / 1000
                ),
                notice: false,
            });
        }
        self.quiet_crashes(now, out);
        // `server_error` quiet clears are derived inside
        // `read_server_errors` (every reading tick, with the episode state
        // machine and sync retry), not in the generic bounds pass.
    }

    /// The host and the logs, read every `SPAWN_ALERT_CHECK_SECS`.
    fn read_host(&mut self, now: i64, out: &mut Vec<Event>, lines: &mut Vec<String>) {
        self.read_memory(now, out, lines);
        self.read_load(now, out, lines);
        self.read_tmpfs(now, out, lines);
        self.read_disk(now, out, lines);
        for index in 0..self.logs.len() {
            self.read_log(index, now, out, lines);
        }
        self.read_server_errors(now, out, lines);
    }

    /// The earliest bound that has not fired yet, for the next due time.
    pub(super) fn plan(&mut self, now: i64) {
        let mut next = i64::MAX;
        // One walk over the tasks serves the assigned-undelivered bound and
        // the two watchdog stall bounds; the stall scheduling mirrors
        // [`super::tasks::Monitor::task_stall_bounds`]'s guards exactly so
        // `next_bound_ms` can never be pinned to a past due of a watch that
        // `bounds` would suppress (a paused/closed mission, or a gate-wait
        // watch on a gate-less mission).
        for (id, task) in &self.tasks {
            if task.state.as_deref() == Some("assigned")
                && task.agent_free
                && let Some(assigned) = task.assigned_event
                && !self
                    .known
                    .contains_key(&format!("task_undelivered:{id}:{assigned}"))
            {
                next = next.min(
                    task.assigned_at
                        .saturating_add(self.settings.undelivered_ms),
                );
            }
            self.plan_stall_bounds(*id, task, self.missions.get(&task.mission), now, &mut next);
        }
        for pending in self.admitted.values() {
            if !self
                .known
                .contains_key(&format!("admission_wait:{}", pending.event_id))
            {
                next = next.min(pending.at_ms.saturating_add(self.settings.admission_ms));
            }
        }
        for pending in self.judge_down.values() {
            if !self
                .known
                .contains_key(&format!("judge_down:{}", pending.event_id))
            {
                next = next.min(pending.at_ms.saturating_add(self.settings.judge_down_ms));
            }
        }
        if self.settings.owner_request_ms > 0 {
            for (request, pending) in &self.owner_requests {
                if !self
                    .known
                    .contains_key(&format!("owner_request_waiting:{request}"))
                {
                    next = next.min(pending.at_ms.saturating_add(self.settings.owner_request_ms));
                }
            }
        }
        for (subject, max_age) in [
            ("dump", self.settings.dump_max_age_ms),
            ("bundle", self.settings.bundle_max_age_ms),
        ] {
            if let Some(backup) = self.backups.get(subject)
                && !self
                    .known
                    .contains_key(&format!("backup_stale:{subject}:{}", backup.event_id))
            {
                next = next.min(backup.at_ms.saturating_add(max_age));
            }
        }
        for log in &self.logs {
            if !self.open_keys("postgres_crash", log.subject).is_empty() && log.last_match_ms > 0 {
                next = next.min(log.last_match_ms.saturating_add(self.settings.quiet_ms));
            }
        }
        for episode in self.server_episodes.values() {
            if self
                .known
                .get(&episode.key)
                .is_some_and(super::state::Row::open)
            {
                next = next.min(
                    episode
                        .last_at_ms
                        .saturating_add(self.settings.server_error_quiet_ms),
                );
            }
        }
        if let Some(due) = self.messages_due {
            next = next.min(due);
        }
        if let Some(due) = self.delivered_silence_due_ms {
            next = next.min(due);
        }
        self.next_bound_ms = (next != i64::MAX).then_some(next);
    }

    /// Schedule the two watchdog stall wakes for one task, mirroring the
    /// guards in [`super::tasks::Monitor::task_stall_bounds`] so the planner
    /// never proposes a due the bounds pass would suppress: a paused, halted
    /// or closed mission, or a gate-wait watch on a gate-less mission.
    fn plan_stall_bounds(
        &self,
        id: i64,
        task: &super::state::Task,
        mission: Option<&super::state::Mission>,
        now: i64,
        next: &mut i64,
    ) {
        if mission.is_some_and(|mission| {
            mission.is_paused() || mission.halted.is_some() || mission.closed()
        }) {
            return;
        }
        if let Some(since) = task.revise_since_ms
            && self.settings.revise_stall_ms > 0
            && task.state.as_deref() == Some("revise")
            && !self
                .known
                .contains_key(&format!("task_revise_stalled:{id}:{since}"))
        {
            *next = (*next).min(since.saturating_add(self.settings.revise_stall_ms));
        }
        // A missing mission row keeps the watch active (pure folds); a known
        // mission without a gate has no gate verdict to wait for. While a
        // remote gate is judging the task (#742) no due is planned either:
        // the next reading sees the gate run end, and the bound applies then.
        let gate_watch_active = mission.is_none_or(super::state::Mission::has_gate);
        if gate_watch_active
            && self.running_gate(id, now).is_none()
            && let Some(since) = task.reported_since_ms
            && self.settings.reported_stall_ms > 0
            && task.state.as_deref() == Some("reported")
            && !self
                .known
                .contains_key(&self.stall_key(id, since, "task_gate_wait_stalled"))
        {
            *next = (*next).min(since.saturating_add(self.settings.reported_stall_ms));
        }
    }
}
