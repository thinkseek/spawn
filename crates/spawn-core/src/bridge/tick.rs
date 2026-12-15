//! One tick: the work pass, the shard coverage check, the poll and the

use std::time::Duration;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use super::config::ENGINE_CHECK_RECORD_MS;
use super::files::watch_key;
use super::report::TickReport;
use super::state::{Bridge, Handled};
use crate::command::{Claimed, Outcome};
use crate::event::EventRecord;
use crate::id::{ExecutionId, TerminalName};
use crate::port::{READ_BATCH, Runner, ShardCoveragePolicy, StoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EmptyCheckPolicy {
    Record {},
    SkipIfEmpty {},
}

impl Bridge {
    /// Handle queued commands and advance running executions: the whole
    pub fn tick(&mut self) -> Result<TickReport, StoreError> {
        let (mut report, _) = self.work()?;
        self.act(&mut report)?;
        self.catch_up()?;
        if let Err(error) = self.flush_fold_snapshots(false) {
            eprintln!("spawn: fold snapshot flush after tick failed: {error}");
        }
        Ok(report)
    }

    fn work_pass(&mut self, report: &mut TickReport) -> Result<(), StoreError> {
        let mut waited: Vec<(Claimed, i64, Duration)> = Vec::new();
        while report.commands < self.config.max_commands_per_tick {
            let Some(claimed) = self.queue.claim_for_shard(
                &self.config.worker,
                self.config.lease_ttl,
                self.config.shard,
            )?
            else {
                break;
            };
            let command_id = claimed.command_id;
            self.queue.renew_lease(&claimed, self.config.lease_ttl)?;
            match self.handle(&claimed, report)? {
                Handled::Finished(outcome) => {
                    if matches!(outcome, Outcome::Succeeded)
                        && claimed.principal == "spawn-liveness"
                        && matches!(
                            claimed.action.get("type").and_then(|v| v.as_str()),
                            Some("input" | "resume")
                        )
                    {
                        self.liveness_recoveries
                            .insert(claimed.session_id.clone(), self.clock.now().0);
                    }
                    self.held.remove(&claimed.command_id);
                    self.prepared.remove(&claimed.command_id);
                    self.prompting.remove(&claimed.command_id);
                    if let Some(pending) = self.mounting.get_mut(&claimed.command_id) {
                        pending.cancel();
                    }
                    self.reap_cancelled_mounts()?;
                    self.queue.finish(&claimed, &outcome)?;
                }
                Handled::Waiting { retry } => {
                    self.held.insert(claimed.command_id, claimed.clone());
                    waited.push((claimed, self.clock.now().0, retry));
                }
            }
            report.commands += 1;
            report.command_ids.push(command_id);
            self.catch_up()?;
        }
        let released_at = self.clock.now().0;
        for (claimed, handled_at, retry) in &waited {
            if self.held.contains_key(&claimed.command_id) {
                let elapsed = u64::try_from(released_at.saturating_sub(*handled_at)).unwrap_or(0);
                let remaining = retry.saturating_sub(Duration::from_millis(elapsed));
                self.queue.release(claimed, remaining)?;
            }
        }
        Ok(())
    }

    fn verify_shard_coverage(&self) -> Result<(), StoreError> {
        if self.config.shard_coverage_policy != ShardCoveragePolicy::RequireComplete {
            return Ok(());
        }
        let (index, total) = self.config.shard.index_and_total();
        if total <= 1 {
            return Ok(());
        }
        let coverage = self.queue.shard_coverage()?.ok_or_else(|| {
            StoreError::Rejected(format!(
                "sharded Bridge worker {} ({index}/{total}) cannot run without shard coverage registration (run recover first)",
                self.config.worker
            ))
        })?;
        if coverage.total != total {
            return Err(StoreError::Rejected(format!(
                "Bridge shard total {total} conflicts with active shard topology {}",
                coverage.total
            )));
        }
        if !coverage.is_complete() {
            let missing: Vec<String> = coverage.missing.iter().map(ToString::to_string).collect();
            return Err(StoreError::Rejected(format!(
                "sharded Bridge topology {total} has missing shard worker(s): [{}] (set SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS=true to override)",
                missing.join(", ")
            )));
        }
        Ok(())
    }

    /// The Bridge's own reading of the log and of the command queue: catch
    pub fn work(&mut self) -> Result<(TickReport, bool), StoreError> {
        self.validate_config()?;
        self.verify_shard_coverage()?;
        self.catch_up()?;
        self.reap_cancelled_mounts()?;
        let mut report = TickReport::default();
        self.work_pass(&mut report)?;
        report.notes.append(&mut self.stray_notes);
        let left = report.commands >= self.config.max_commands_per_tick;
        if let Err(error) = self.flush_fold_snapshots(true) {
            eprintln!("spawn: periodic fold snapshot flush failed: {error}");
        }
        Ok((report, left))
    }

    /// What the Bridge reads on its own clock, never from the log: each
    pub fn poll(&mut self) -> Result<TickReport, StoreError> {
        self.validate_config()?;
        let mut report = TickReport::default();
        self.reap_cancelled_mounts()?;
        self.mark_changed_files();
        self.lookup_failed.store(false, Ordering::SeqCst);
        self.runners = self.fleet_runners();
        let acted = self.act(&mut report);
        let runners = self.runners.take();
        acted?;
        self.record_engine_check(runners.as_ref(), &mut report)?;
        report.notes.append(&mut self.stray_notes);
        Ok(report)
    }

    fn mark_changed_files(&mut self) {
        let Some(watch) = self.config.watch.as_ref() else {
            return;
        };
        let changed: HashSet<String> = watch.drain().into_iter().collect();
        if changed.is_empty() {
            return;
        }
        for view in self.sessions.values_mut() {
            if let Some(active) = view.active.as_mut()
                && changed.contains(&watch_key(&active.execution_id))
            {
                active.follow.watch.mark_dirty();
            }
        }
    }

    fn running_engines(
        &self,
        runners: Option<&HashMap<TerminalName, Runner>>,
        report: &mut TickReport,
    ) -> Vec<ExecutionId> {
        let mut running = Vec::new();
        for (session, view) in &self.sessions {
            let Some(active) = view.active.as_ref() else {
                continue;
            };
            if !self.config.shard.owns_session(session) {
                continue;
            }
            let ending = active.reported_end.is_some()
                || active.unmounting
                || active.follow.end_failures > 0
                || active.follow.killing.is_some()
                || active.follow.stale.is_some();
            if ending {
                continue;
            }
            let runner = match runners {
                Some(runners) => runners.get(&active.terminal()).cloned(),
                None => match self.ask_runner(&active.terminal(), &active.workspace) {
                    Ok(runner) => Some(runner),
                    Err(error) => {
                        report
                            .warnings
                            .push(format!("runner {}: {error}", active.terminal()));
                        None
                    }
                },
            };
            if matches!(runner, Some(Runner::Running)) {
                running.push(active.execution_id.clone());
            }
        }
        running.sort();
        running
    }

    pub(super) fn record_engine_check(
        &mut self,
        runners: Option<&HashMap<TerminalName, Runner>>,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        self.record_engine_check_with(runners, report, EmptyCheckPolicy::Record {})
    }

    pub(super) fn record_engine_check_with(
        &mut self,
        runners: Option<&HashMap<TerminalName, Runner>>,
        report: &mut TickReport,
        empty_policy: EmptyCheckPolicy,
    ) -> Result<(), StoreError> {
        if self.ownership.is_none() {
            return Ok(());
        }
        let running = self.running_engines(runners, report);
        if self.lookup_failed.load(Ordering::SeqCst) {
            report
                .warnings
                .push("a runner lookup failed this pass; no engine check is recorded".to_string());
            return Ok(());
        }
        if matches!(empty_policy, EmptyCheckPolicy::SkipIfEmpty {}) && running.is_empty() {
            return Ok(());
        }
        let now = self.clock.now().0;
        if self
            .engine_check_recorded
            .as_ref()
            .is_some_and(|(at, seen)| {
                *seen == running && now.saturating_sub(*at) < ENGINE_CHECK_RECORD_MS
            })
        {
            return Ok(());
        }
        self.queue
            .record_engine_check(&self.config.worker, &running)?;
        self.engine_check_recorded = Some((now, running));
        Ok(())
    }

    pub(super) fn catch_up(&mut self) -> Result<(), StoreError> {
        self.catch_up_beside(&mut |_| {})
    }

    pub(super) fn catch_up_beside(
        &mut self,
        beside: &mut dyn FnMut(&[EventRecord]),
    ) -> Result<(), StoreError> {
        loop {
            let batch = self.log.read_global(self.cursor, READ_BATCH)?;
            if batch.is_empty() {
                return Ok(());
            }
            for record in &batch {
                self.fold_archive_event(&record.event);
                if self.fold_snapshot_covers(record) {
                    continue;
                }
                self.fold(record);
                self.note_session_watermark(record);
            }
            beside(&batch);
            if let Some(last) = batch.last() {
                self.cursor = last.position;
            }
            if batch.len() < READ_BATCH {
                return Ok(());
            }
        }
    }
}
