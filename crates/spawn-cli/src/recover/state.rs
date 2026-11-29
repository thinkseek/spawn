//! The loop's state: what it knows between passes that no record holds
//! yet, and its `host.loop_started` record.

use std::collections::BTreeMap;

use serde_json::json;
use spawn_postgres::PostgresStore;

use super::facts::Outage;

/// Whether this loop process has recorded its `host.loop_started` record,
/// together with the earlier loop's `boot_id` read right before writing it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) enum LoopStart {
    #[default]
    Pending,
    Recorded {
        earlier_boot_id: Option<String>,
    },
}

/// What the loop knows between passes: the outage it is in, the loop before
/// it, and when an open wait last re-read its cause. Everything the
/// decisions rest on is in the log; this is only what no record holds yet.
#[derive(Debug, Default)]
pub(crate) struct Recovery {
    /// Whether `host.loop_started` has been written, paired with the
    /// earlier loop's `boot_id`.
    pub(super) start: LoopStart,
    /// The outage in progress, or the one since this pass reached the
    /// database.
    pub(super) outage: Option<Outage>,
    /// When an open wait last re-read its cause, by session and attempt.
    pub(super) probes: BTreeMap<String, i64>,
    /// Whether this pass left a wait open: its cause (a model that refuses,
    /// a login that expires, a full disk) is cleared by an observation no
    /// append announces, so the loop must run the step again every probe,
    /// not only when the log moves.
    pub(super) open_waits: bool,
    /// The earliest time a revival this pass left pending is due (a resume
    /// or a handoff behind its backoff): the step must run then, whether
    /// the log moves or not.
    pub(super) pending_due: Option<i64>,
}

impl Recovery {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(super) fn earlier_boot_id(&self) -> Option<&str> {
        match &self.start {
            LoopStart::Pending => None,
            LoopStart::Recorded { earlier_boot_id } => earlier_boot_id.as_deref(),
        }
    }

    /// A pass that failed, `error` being one line of why: an outage while
    /// the database is unreachable, counted pass by pass.
    pub(crate) fn failed(&mut self, now_ms: i64, error: &str) {
        match &mut self.outage {
            Some(outage) => {
                outage.failed_passes = outage.failed_passes.saturating_add(1);
            }
            None => {
                self.outage = Some(Outage {
                    from_ms: now_ms,
                    to_ms: now_ms,
                    failed_passes: 1,
                    error: error.to_string(),
                });
            }
        }
    }

    /// Whether the failed passes since the last good one made an outage the
    /// recovery must record: the first pass that reaches the database runs
    /// it at once, whether the log moved or not.
    pub(crate) fn outage_pending(&self) -> bool {
        self.outage.is_some()
    }

    /// The earliest time the loop must run the step again with no log
    /// move: a wait's probe, a pending revival's due, or now while an
    /// outage is pending.
    pub(crate) fn next_due(&self, probe_ms: i64, now_ms: i64) -> Option<i64> {
        let probe = self.open_waits.then(|| now_ms.saturating_add(probe_ms));
        let outage = self.outage.is_some().then_some(now_ms);
        [probe, self.pending_due, outage]
            .into_iter()
            .flatten()
            .min()
    }

    /// A revival is due at `due`, later than now: the step runs then.
    pub(super) fn hold_until(&mut self, due: i64) {
        self.pending_due = Some(self.pending_due.map_or(due, |held| held.min(due)));
    }

    /// The outage this pass clears: the one the last failed passes made, if
    /// any, ending at `now_ms`. `None` when no pass failed or the last pass
    /// did.
    pub(crate) fn clearing(&self, now_ms: i64) -> Option<Outage> {
        self.outage.as_ref().map(|outage| Outage {
            to_ms: now_ms,
            ..outage.clone()
        })
    }
}

impl Recovery {
    /// Record this loop's start once, keeping the loop before it.
    pub(super) fn record_start(
        &mut self,
        store: &PostgresStore,
        now_ms: i64,
    ) -> Result<(), String> {
        if matches!(self.start, LoopStart::Recorded { .. }) {
            return Ok(());
        }
        let earlier_boot_id = store
            .loop_started()
            .map_err(|error| error.to_string())?
            .and_then(|earlier| earlier["boot_id"].as_str().map(str::to_string));
        let record = json!({
            "type": "host.loop_started",
            "boot_id": boot_id(),
            "started_at_ms": now_ms,
        });
        store
            .host_record(&record)
            .map_err(|error| format!("host.loop_started: {error}"))?;
        self.start = LoopStart::Recorded { earlier_boot_id };
        Ok(())
    }
}

/// The host's boot id (`/proc/sys/kernel/random/boot_id`), or `unknown` on a
/// host that has none.
pub(super) fn boot_id() -> String {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_or_else(|_| "unknown".to_string(), |id| id.trim().to_string())
}
