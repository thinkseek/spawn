//! One session's pass: what it reads of the session's facts and records,
//! and how many revivals in a row failed.

use std::collections::BTreeMap;
use std::path::Path as FsPath;

use spawn_core::port::TerminalHost;
use spawn_postgres::PostgresStore;

use super::config::Config;
use super::facts::{End, Outage, Turn};
use super::pending::{Fact, pending, refused};
use super::records::{Interrupted, Recorded};
use super::rows::{Executed, Execution, FactsRow};
use super::schedule::{effective_floor_bytes, key, resume_due, resume_failed};
use super::state::Recovery;
use super::step::reassigned_away;
use super::{Cause, KEY_PREFIX};
use crate::deliver::Work;
use crate::disk;

/// One session's pass.
pub(super) struct One<'a> {
    pub(super) state: &'a mut Recovery,
    pub(super) store: &'a PostgresStore,
    pub(super) work: &'a Work,
    pub(super) terminals: &'a dyn TerminalHost,
    pub(super) monitor: &'a disk::Monitor,
    pub(super) root: Option<&'a FsPath>,
    pub(super) config: &'a Config,
    pub(super) now_ms: i64,
    pub(super) spawn: &'a str,
    pub(super) row: &'a FactsRow,
    pub(super) execution: &'a Execution,
    /// The execution's recovery records as this pass knows them: what was
    /// read, and what this pass recorded.
    pub(super) records: Vec<Recorded>,
    pub(super) residents: &'a BTreeMap<String, String>,
    pub(super) retired: &'a [String],
    pub(super) lines: Vec<String>,
}

#[derive(Clone)]
pub(super) struct DiskSample {
    pub(super) reading: disk::Reading,
    pub(super) floor: u64,
}

impl One<'_> {
    /// The session's pass, in order: the outage it lived through, the next
    /// fact of its execution, then the way back from its latest
    /// interruption.
    pub(super) fn run(&mut self, outage: Option<&Outage>) -> Result<(), String> {
        if let Some(outage) = outage
            && self.ran_through(outage)
            && !self.recorded_outage(outage)
        {
            self.interrupt_outage(outage)?;
        }
        if let Some(fact) = self.next_fact() {
            self.interrupt(fact)?;
        }
        // A worker whose task went to a fresh one is never revived.
        if reassigned_away(&self.row.session_id, self.work) {
            return Ok(());
        }
        self.resume_path()
    }

    pub(super) fn live(&self) -> bool {
        self.execution.is_live()
    }

    /// The interruptions recorded for the execution, oldest first.
    pub(super) fn interruptions(&self) -> Vec<&Interrupted> {
        self.records
            .iter()
            .filter_map(|record| match record {
                Recorded::Interrupted(interrupted) => Some(interrupted),
                Recorded::Cleared { .. } => None,
            })
            .collect()
    }

    /// Whether a clear answering `record` has already been recorded.
    pub(super) fn cleared_after(&self, record: &Interrupted) -> bool {
        self.records.iter().any(|later| {
            matches!(later, Recorded::Cleared { event_id, .. } if *event_id > record.event_id)
        })
    }

    /// Whether the execution ran through the outage: it started before the
    /// first failed pass and had not ended by it.
    fn ran_through(&self, outage: &Outage) -> bool {
        self.execution.started_at_ms < outage.from_ms
            && self
                .execution
                .end()
                .is_none_or(|end| end.ended_at_ms > outage.from_ms)
    }

    /// Whether this outage is already recorded for the execution: its record
    /// names the window's start.
    fn recorded_outage(&self, outage: &Outage) -> bool {
        self.interruptions().iter().any(|record| {
            record.cause == Cause::DatabaseUnavailable
                && record.evidence["from_ms"].as_i64() == Some(outage.from_ms)
        })
    }

    /// The next fact of the execution that no interruption explains, in log
    /// order: the failed turn after the latest one recorded, or the end.
    ///
    /// While a wait is open its execution's end is no interruption of its
    /// own — the wait's revival resumes it — unless a Stop ended it: a
    /// person's decision outranks the wait.
    fn next_fact(&self) -> Option<Fact> {
        pending(
            &self.records,
            &self.row.turns,
            &self.row.failed_tools,
            self.execution,
            &self.row.stops,
            &self.row.commands,
        )
    }

    /// The failed turn the engine ended after when the model refused it for
    /// good, with no progress since ([`refused`]).
    pub(super) fn refused_turn(&self, end: &End) -> Option<&Turn> {
        let after = self
            .interruptions()
            .last()
            .map_or(0, |record| record.fact_event_id);
        refused(
            &self.row.turns,
            self.row.progress.event_id,
            after,
            Some(end.event_id),
        )
    }

    /// A free-space reading of the workspace's filesystem, taken now, paired
    /// with its volume-scaled execution floor ([`effective_floor_bytes`]): on
    /// the workspace itself while its mount is there, else on the root that
    /// holds every workspace (the same filesystem, on this host).
    pub(super) fn disk_sample(&self) -> Option<DiskSample> {
        let mounted = self
            .execution
            .workspace
            .as_deref()
            .map(|workspace| {
                workspace
                    .split_once(':')
                    .map_or(workspace, |(_, path)| path)
                    .to_string()
            })
            .map(std::path::PathBuf::from)
            .filter(|path| path.exists());
        let path = mounted.or_else(|| self.root.map(std::path::Path::to_path_buf))?;
        let measured = disk::space(&path).ok()?;
        let total = (measured.total > 0).then_some(measured.total);
        let floor = effective_floor_bytes(self.monitor.thresholds(), total);
        Some(DiskSample {
            reading: disk::Reading {
                place: disk::Place {
                    label: "workspace",
                    path,
                },
                free: measured.free,
            },
            floor,
        })
    }
}

impl One<'_> {
    /// Failed resumes in a row since the session's last execution that
    /// stayed up, and the failed revival commands after them.
    pub(super) fn failures_in_a_row(&self) -> u32 {
        let commands = self.failed_commands();
        self.failed_resumes().saturating_add(commands)
    }

    /// The executions a revival started that died young, since the
    /// session's last execution that stayed up (or made progress): a
    /// revival that made progress succeeded, whatever ended it later.
    fn failed_resumes(&self) -> u32 {
        let healthy = self
            .row
            .executions
            .iter()
            .filter(|execution| !Self::died_young(execution))
            .map(|execution| execution.started_at_ms)
            .max()
            .unwrap_or(0);
        u32::try_from(
            self.row
                .executions
                .iter()
                .filter(|execution| {
                    execution.started_at_ms > healthy
                        && execution.key.starts_with(KEY_PREFIX)
                        && Self::died_young(execution)
                })
                .count(),
        )
        .unwrap_or(u32::MAX)
    }

    fn died_young(execution: &Executed) -> bool {
        resume_failed(
            execution
                .ended_at_ms
                .map(|ended| ended.saturating_sub(execution.started_at_ms)),
            execution.progress,
        )
    }

    /// When the latest failed resume ended.
    fn last_failure_ms(&self) -> Option<i64> {
        self.row
            .executions
            .iter()
            .filter(|execution| {
                execution.key.starts_with(KEY_PREFIX) && Self::died_young(execution)
            })
            .filter_map(|execution| execution.ended_at_ms)
            .max()
    }

    /// Failed `recover-` commands of the execution's latest interruption:
    /// a revival that never started an execution counts as a failed resume.
    fn failed_commands(&self) -> u32 {
        let Some(last) = self.interruptions().last().copied() else {
            return 0;
        };
        let prefix = self.key_prefix(last);
        u32::try_from(
            self.row
                .commands
                .iter()
                .filter(|sent| {
                    sent.key.starts_with(&prefix)
                        && sent.outcome.is_failed()
                        && sent.key.starts_with(KEY_PREFIX)
                })
                .count(),
        )
        .unwrap_or(u32::MAX)
    }

    /// When the next resume is due.
    pub(super) fn resume_due(&self) -> i64 {
        resume_due(
            self.config.resume_backoff,
            self.failures_in_a_row(),
            self.last_failure_ms(),
            self.now_ms,
        )
    }

    /// How many records in a row hold `cause`, before the new one.
    pub(super) fn consecutive(&self, cause: Cause) -> u32 {
        u32::try_from(
            self.interruptions()
                .iter()
                .rev()
                .take_while(|record| record.cause == cause)
                .count(),
        )
        .unwrap_or(u32::MAX)
    }

    /// The key of an interruption's revival: `recover-<execution>-<attempt>`.
    pub(super) fn key_prefix(&self, record: &Interrupted) -> String {
        key(&self.execution.id, record.attempt)
    }
}
