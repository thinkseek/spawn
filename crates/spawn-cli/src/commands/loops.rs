//! `tick` and `loop`: one pass, and the resident loop. Landing and RSI
//! objectives run in `spawn integrate` (crate::integrate).
//!
//! The loop's rule, in one sentence: **the loop acts on records and on the
//! times records name, never on the clock.** Every pass reads the log's
//! watermark (`max(spawn_events.id)`, one index-only read of the primary
//! key); a step runs when that watermark has moved since it last ran, or
//! when a time its own records named has come. A step is:
//!
//! - the Bridge's reading of the log and its claim of the command queue
//!   ([`Bridge::work`]), which waits for the earliest lease still running
//!   (`lease_until_ms`), or for the next pass when its claim stopped at the
//!   per-tick limit;
//! - the Observer's read of new events ([`Observer::tick`]), which waits for
//!   its own schedule (a fact settling, a recheck of a running execution, a
//!   judge's backoff);
//! - the dispatcher ([`dispatch::step`]), which waits for a delivery's retry
//!   (`attempts()`: `SPAWN_DELIVERY_NOT_READY_MS`, default
//!   [`NOT_READY_RETRY_MS`], after a refusal, `retry_wait_ms()`
//!   after a failure), a stall's bound ([`dispatch::Bounds`]), a failed
//!   Stop's retry, a background job's bound, or a report note's retry;
//! - the liveness rule ([`supervise::keep_residents`],
//!   [`supervise::keep_alive`]), which waits for the end of a failed
//!   revival's backoff;
//! - the resolver ([`crate::resolve::Resolver::step`]), each pass, inert
//!   unless `SPAWN_AUTO_APPROVE=all`.
//!
//! The housekeeping runs beside the passes, on a thread of its own with its
//! own connection ([`Housekeeping`]), so a slow statement or a wait for a
//! lock there (a remote database, the cost record's lock) never holds up the
//! Bridge's claims, deliveries and screens. It keeps the same rule on its
//! own watermark read, once a pass interval:
//!
//! - the cost step ([`cost::record`]), which folds the Bridge's
//!   `model.usage` records into each message's priced cost, and waits for
//!   nothing but them (what only the transcript archive holds is
//!   counted once at start, beside the passes: [`cost::archive::start`];
//!   the other Claude Code sessions' transcripts, apart from the engines'
//!   record, at start and hourly: [`cost::sessions::start`]);
//! - the alerts ([`alerts::Monitor::check`]), which waits for its next host
//!   reading (`SPAWN_ALERT_CHECK_SECS`, 30 s) or a bound's due time;
//! - the storage, Core lines and storage-bytes samples and agent grading's
//!   upkeep, each on its own clock.
//!
//! What does not follow this rule is what no append announces: the Bridge's
//! reading of each engine's screen and transcript runs every pass (objective
//! 025 gives that schedule its own bounds), and the disk watch reads free
//! space on its own clock ([`disk::CHECK_EVERY`]).
//!
//! A pass where nothing moved and nothing is due reads the watermark and
//! runs no step: on an idle fleet that is the only statement it makes, and
//! it costs one scan. Between passes the loop waits on `LISTEN
//! spawn_events` and the Bridge's file watch, with a timeout of the earlier of
//! the pass interval and the next due time, so a change ends the wait at once
//! (both wakeups are hints; the watermark and drained watch are the records)
//! and a notification lost costs at most one interval.
//!
//! Every wait a step returns is checked by a unit test against the rule it
//! belongs to, and none of them moves a decision: given the same records and
//! the same clock, a step run on every pass and a step run on change make
//! the same orders, deliveries, escalations and digests.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use spawn_postgres::PostgresStore;

use crate::Flags;
use crate::config::{
    env_value, loop_interval, open_store, spawn_program, supervised, workspace_root,
};
use crate::runtime::{runtime, tick_runtime};
use crate::{alerts, cost, disk, dispatch, supervise};

/// Minimum pause between `node_auto_undegrade` reconciliation calls in `spawn loop`.
const NODE_AUTO_UNDEGRADE_EVERY: Duration = Duration::from_secs(30);

fn node_auto_undegrade_due(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last.is_none_or(|at| now.saturating_duration_since(at) >= NODE_AUTO_UNDEGRADE_EVERY)
}

fn dead_letter_alerts_due(last_mark: Option<i64>, dispatch_watermark: i64) -> bool {
    last_mark != Some(dispatch_watermark)
}

/// Most intervals a failing loop waits before its next pass.
const MAX_BACKOFF_INTERVALS: u32 = 30;

/// Most intervals an outage's pause grows to. The loop must notice the
/// database is back within a few seconds of its clearing (objective 032:
/// a restart of 8-20 s costs at most that), not half a minute.
const MAX_OUTAGE_INTERVALS: u32 = 4;

/// Pause after `failures` consecutive failures: one interval per failure,
/// at least one, at most [`MAX_BACKOFF_INTERVALS`].
fn backoff(interval: std::time::Duration, failures: u32) -> std::time::Duration {
    interval.saturating_mul(failures.clamp(1, MAX_BACKOFF_INTERVALS))
}

/// Most intervals a execution end waits before its kill finishes.
/// Longer than a host's kill takes at its bound (terminal host: 7 s) plus a
/// waiting command's retry (1 s by default).
const TICK_ENDS_LIMIT: std::time::Duration = std::time::Duration::from_secs(12);

/// Most time `spawn tick` goes on ticking for a start or resume whose mount
/// runs off the Bridge thread or whose engine has not painted its prompt yet:
/// covers a mount plus two prompt readiness budgets (trust dialog + prompt)
/// and any abandon kill.
const TICK_STARTS_LIMIT: std::time::Duration = std::time::Duration::from_secs(45);

/// `spawn tick`: one Bridge and Observer pass. A command whose end waits for
/// its kill, which runs off the Bridge's loop (backlog P7), or a start or
/// resume waiting on its mount worker or prompt readiness, would finish only
/// at a later pass; this one-shot pass ticks the Bridge again until neither
/// waits (within [`TICK_ENDS_LIMIT`] or [`TICK_STARTS_LIMIT`]), so commands it
/// claims are finished when it returns, as before.
fn tick_bridge(
    bridge: &mut spawn_core::bridge::Bridge,
) -> Result<spawn_core::bridge::TickReport, String> {
    let mut report = bridge.tick().map_err(|error| error.to_string())?;
    let mut seen: BTreeSet<spawn_core::id::CommandId> =
        report.command_ids.iter().copied().collect();
    let start = std::time::Instant::now();
    let mut had_start = bridge.starts_pending();
    while (bridge.ends_pending() || bridge.starts_pending())
        && start.elapsed()
            < if had_start {
                TICK_STARTS_LIMIT
            } else {
                TICK_ENDS_LIMIT
            }
    {
        std::thread::sleep(std::time::Duration::from_millis(25));
        // Count distinct command ids claimed across all passes of this tick:
        // a retried pending stop, start, or resume is not double-counted,
        // while a command queued behind it that unblocks once it finishes
        // is counted once.
        let more = bridge.tick().map_err(|error| error.to_string())?;
        seen.extend(more.command_ids.iter().copied());
        had_start |= bridge.starts_pending();
        report.warnings.extend(more.warnings);
        report.notes.extend(more.notes);
    }
    report.commands = seen.len();
    report.command_ids = seen.into_iter().collect();
    Ok(report)
}

/// The usage of `spawn tick`, the only copy (main's help reads it).
pub(crate) const TICK_USAGE: &str = "usage: spawn tick [--repo <bare repo>] [--root <workspace root>] [--judge-url <url>]\n      \
                                     (one Bridge and Observer pass; --repo or SPAWN_GIT_REPO,\n       \
                                     --root or SPAWN_WORKSPACE_ROOT)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalBridgeMode {
    Enabled {},
    Disabled {},
}

impl LocalBridgeMode {
    fn parse(flags: &Flags, setting: Option<&str>) -> Self {
        if flags.switch("no-local-bridge") || setting == Some("0") {
            Self::Disabled {}
        } else {
            Self::Enabled {}
        }
    }
}

/// Whether `spawn_commands` held any unfinished command when the pass frontier
/// was read (`loop_bridge_frontier`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeQueue {
    Empty {},
    Pending {},
}

/// Whether this loop owns a local execution runtime and terminal host, or runs
/// purely as the control plane (`--no-local-bridge` / `SPAWN_LOCAL_BRIDGE=0`).
enum LocalHost {
    ControlPlane {},
    Local {
        /// The Bridge and the Observer, built once at the start: an outage of
        /// the database reconnects their stores and rebuilds neither.
        runtime: Box<crate::runtime::Runtime>,
        /// The terminal host the recovery asks whether a native session's
        /// terminal server lives on (an end found with it gone is a host
        /// restart).
        terminals: spawn_host::LocalTerminalHost,
    },
}

impl LocalHost {
    fn open(flags: &Flags, mode: LocalBridgeMode) -> Result<Self, String> {
        match mode {
            LocalBridgeMode::Enabled {} => Ok(Self::Local {
                runtime: Box::new(runtime(flags)?),
                terminals: crate::config::terminal_host()?,
            }),
            LocalBridgeMode::Disabled {} => Ok(Self::ControlPlane {}),
        }
    }

    const fn mode(&self) -> LocalBridgeMode {
        match self {
            Self::ControlPlane {} => LocalBridgeMode::Disabled {},
            Self::Local { .. } => LocalBridgeMode::Enabled {},
        }
    }

    const fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    fn runtime_mut(&mut self) -> Option<&mut crate::runtime::Runtime> {
        match self {
            Self::ControlPlane {} => None,
            Self::Local { runtime, .. } => Some(runtime),
        }
    }

    fn bridge_ref(&self) -> Option<&spawn_core::bridge::Bridge> {
        match self {
            Self::ControlPlane {} => None,
            Self::Local { runtime, .. } => Some(&runtime.bridge),
        }
    }

    fn local_terminals(&self) -> Option<&spawn_host::LocalTerminalHost> {
        match self {
            Self::ControlPlane {} => None,
            Self::Local { terminals, .. } => Some(terminals),
        }
    }

    fn recovery_terminals(&self) -> &dyn spawn_core::port::TerminalHost {
        match self {
            Self::ControlPlane {} => &remote::Unavailable,
            Self::Local { terminals, .. } => terminals,
        }
    }

    fn start_local_services(
        root: Option<&std::path::Path>,
        prices: &cost::Prices,
    ) -> Result<(), String> {
        if let Some(root) = root {
            let settings = crate::config::WorkspaceSettings::from_env(root)?;
            eprintln!("spawn loop: {}", settings.said(root));
        }
        // What only the transcript archive holds, counted beside the passes.
        cost::archive::start(root, prices);
        // What this host's engines are (versions, agy's models): probed now and
        // hourly on a thread of its own, read by delivery and
        // `/api/capabilities` (decision C2, N5).
        crate::serve::capabilities::start();
        // The other Claude Code sessions on this host, counted apart from the
        // engines' record: at start, then hourly, read only, appended bytes only.
        cost::sessions::start(crate::config::home_dir(), root, prices);
        Ok(())
    }
}

// Recovery consults server() and runner(). The trait's default unknown
// server identity and an unavailable runner prove neither a restart nor a
// lost runner. Only execution nodes can supply that evidence.
mod remote {
    use spawn_core::id::{TerminalName, WorkspaceId};
    use spawn_core::port::{Launch, TerminalError, TerminalHost};

    pub(super) struct Unavailable;

    fn unavailable<T>() -> Result<T, TerminalError> {
        Err(TerminalError(
            "no local terminal on the control plane".into(),
        ))
    }

    impl TerminalHost for Unavailable {
        fn start(&self, _: &Launch) -> Result<(), TerminalError> {
            unavailable()
        }
        fn stage_text(
            &self,
            _: &TerminalName,
            _: &WorkspaceId,
            _: &str,
        ) -> Result<(), TerminalError> {
            unavailable()
        }
        fn submit_staged(&self, _: &TerminalName, _: &WorkspaceId) -> Result<(), TerminalError> {
            unavailable()
        }
        fn send_keys(
            &self,
            _: &TerminalName,
            _: &WorkspaceId,
            _: &[&str],
        ) -> Result<(), TerminalError> {
            unavailable()
        }
        fn is_alive(&self, _: &TerminalName, _: &WorkspaceId) -> Result<bool, TerminalError> {
            unavailable()
        }
        fn capture_tail(
            &self,
            _: &TerminalName,
            _: &WorkspaceId,
            _: usize,
        ) -> Result<String, TerminalError> {
            unavailable()
        }
        fn read_from(
            &self,
            _: &WorkspaceId,
            _: &str,
            _: u64,
        ) -> Result<Option<Vec<u8>>, TerminalError> {
            unavailable()
        }
        fn write_new(&self, _: &WorkspaceId, _: &str, _: &[u8]) -> Result<bool, TerminalError> {
            unavailable()
        }
        fn terminate(&self, _: &TerminalName, _: &WorkspaceId) -> Result<(), TerminalError> {
            unavailable()
        }
    }
}

/// The usage of `spawn loop`, the only copy (main's help reads it).
pub(crate) const LOOP_USAGE: &str = "usage: spawn loop [--no-local-bridge] [--repo <bare repo>] [--root <workspace root>] [--judge-url <url>]\n      \
                                     (--no-local-bridge or SPAWN_LOCAL_BRIDGE=0: control plane only, no local terminals)\n       \
                                     (the fleet until SIGTERM, SIGINT, or main-PID SIGUSR1 epoch drain: Bridge, Observer,\n       \
                                     dispatcher and, with SPAWN_SUPERVISOR=1, the supervisor's liveness rule;\n       \
                                     send SIGUSR1 only to $MAINPID / --kill-whom=main, never --kill-whom=all)";

pub(crate) fn tick(flags: &Flags) -> Result<i32, String> {
    let crate::runtime::Runtime {
        mut bridge,
        mut observer,
        ..
    } = tick_runtime(flags)?;
    let report = tick_bridge(&mut bridge)?;
    for warning in &report.warnings {
        eprintln!("spawn tick warning: {warning}");
    }
    for note in &report.notes {
        eprintln!("spawn tick: {note}");
    }
    let observations = observer.tick().map_err(|error| error.to_string())?;
    println!(
        "commands={} observations={} sessions={}",
        report.commands,
        observations,
        bridge.session_count()
    );
    Ok(0)
}

/// A flag SIGTERM, SIGINT, and SIGUSR1 (epoch drain) set instead of killing
/// the process: the loop finishes its current pass, drops the Bridge/workspaces
/// cleanly (flushing pending pushes in `MissionWorkspaces`' drop), and leaves
/// detached `spawn-hc` engine processes running.
///
/// Deployment note: `SIGUSR1` epoch drain must be sent only to the loop's main
/// PID (e.g. `kill -USR1 $MAINPID` or `systemctl --user kill --kill-whom=main -s USR1 spawn-loop.service`),
/// never `--kill-whom=all`, which would kill child processes in the cgroup
/// without a `SIGUSR1` handler.
fn stop_on_signal() -> Result<Arc<AtomicBool>, String> {
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGUSR1,
    ] {
        signal_hook::flag::register(signal, Arc::clone(&stop))
            .map_err(|error| format!("handle signal {signal}: {error}"))?;
    }
    Ok(stop)
}

/// Sleep for `pause`, or less once `stop` is set. True when it is.
fn pause_unless_stopped(pause: Duration, stop: &AtomicBool) -> bool {
    let until = std::time::Instant::now() + pause;
    while !stop.load(Ordering::SeqCst) {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
    true
}

/// What a pass's wait ended for.
enum Waited {
    /// The wait timed out with nothing announced.
    TimedOut,
    /// A notification, or a burst of them, arrived: one pass acts on all.
    Notified,
    /// A watched engine file may have changed: the next Bridge pass drains
    /// the watch and reads the files and watermarks as usual.
    FilesChanged,
    /// The stop flag is set.
    Stopped,
    /// The listening connection is gone: it proves nothing, and the loop
    /// waits out the interval and listens again on its next pass.
    Lost,
}

/// Wait for `pause`, or less once `stop` is set, a notification arrives on
/// `listener`, or `bridge`'s file watch becomes readable. Both wakeups are
/// hints, not records: the next pass reads the watermark and drains the watch.
/// A watch that cannot wait, or whose wait fails, leaves the original listener
/// wait in charge for the rest of this pause.
fn wait_unless_stopped(
    mut listener: Option<&mut spawn_postgres::Listener>,
    bridge: Option<&spawn_core::bridge::Bridge>,
    pause: Duration,
    stop: &AtomicBool,
) -> Waited {
    let deadline = std::time::Instant::now() + pause;
    let mut watch_files = bridge.is_some();
    loop {
        if stop.load(Ordering::SeqCst) {
            return Waited::Stopped;
        }
        if let Some(listener) = listener.as_deref_mut() {
            match listener.wait(Duration::ZERO) {
                // A notification (or a burst of them) ends the wait: one pass
                // acts on all of it.
                Ok(1..) => return Waited::Notified,
                Ok(0) => {}
                // A broken connection, never a hint: returning at once would
                // spin the loop on a wait that fails instantly, so it ends the
                // wait for good and the caller listens again with a fresh one.
                Err(_) => return Waited::Lost,
            }
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Waited::TimedOut;
        }
        if watch_files && let Some(bridge) = bridge {
            // Bound each file wait so buffered PostgreSQL notifications and
            // the stop flag are still checked while both sources are quiet.
            match bridge.wait_for_change(remaining.min(Duration::from_millis(25))) {
                Ok(Some(true)) => return Waited::FilesChanged,
                Ok(Some(false)) => continue,
                Ok(None) => watch_files = false,
                Err(error) => {
                    eprintln!("spawn loop warning: {error}; file wakeup disabled for this wait");
                    // An instantly failing watch must never become a spin
                    // loop: only the ordinary listener/interval wait runs now.
                    watch_files = false;
                }
            }
        }
        match listener.as_deref_mut() {
            Some(listener) => match listener.wait(remaining) {
                Ok(1..) => return Waited::Notified,
                Ok(0) => {}
                Err(_) => return Waited::Lost,
            },
            None => {
                return if pause_unless_stopped(remaining, stop) {
                    Waited::Stopped
                } else {
                    Waited::TimedOut
                };
            }
        }
    }
}

/// Consecutive failed passes after which the loop exits, so its unit
/// restarts it with fresh connections (the store does not reconnect).
const MAX_FAILURES: u32 = 10;

/// One step of the loop, and what decides whether this pass runs it: the
/// watermark it last acted on, and the earliest time it waits for.
///
/// A step runs when the log's watermark has moved since it last ran (a
/// record it decides from may be new), or when its own due time has come (a
/// retry, a bound, a lease, a backoff the records it read named). A pass
/// where neither holds reads the watermark and runs no step: on an idle
/// fleet that is the only statement it makes.
#[derive(Debug, Default)]
struct Step {
    /// The watermark (`max(spawn_events.id)`) the step last acted on, read
    /// before it ran: every event at or below it was in the records the step
    /// read, and one above it may not have been. A step that has never run
    /// has no mark and runs at once.
    mark: Option<i64>,
    /// When this step is due even if the watermark does not move, on this
    /// host's clock; `None` while no clock is waited for.
    due: Option<i64>,
}

impl Step {
    /// A step that has not run yet.
    fn new() -> Self {
        Self {
            mark: None,
            due: Some(0),
        }
    }

    /// Whether this pass runs the step.
    fn runs(&self, watermark: i64, now_ms: i64) -> bool {
        self.mark != Some(watermark) || self.due.is_some_and(|due| due <= now_ms)
    }

    /// Record that the step ran having acted on `watermark`, and when it is
    /// next due (`None`: no clock).
    fn ran(&mut self, watermark: i64, due: Option<i64>) {
        self.mark = Some(watermark);
        self.due = due;
    }

    /// The watermark this step last acted on (`None`: never).
    fn mark(&self) -> Option<i64> {
        self.mark
    }

    /// Record that the step saw `watermark` and had nothing to do: its own
    /// clock, an open wait's probe, keeps the time it had.
    fn advance(&mut self, watermark: i64) {
        self.mark = Some(watermark);
    }

    /// Whether the step's own clock has reached its due time, whatever the
    /// log says: an open wait's probe, or a retry a record named.
    fn clock_due(&self, now_ms: i64) -> bool {
        self.due.is_some_and(|due| due <= now_ms)
    }
}

/// The steps of one loop, each with what decides whether a pass runs it.
#[derive(Debug, Default)]
struct Schedule {
    bridge: Step,
    observer: Step,
    recovery: Step,
    dispatch: Step,
    automations: Step,
    residents: Step,
    alive: Step,
}

impl Schedule {
    #[cfg(test)]
    fn new() -> Self {
        Self::for_fleet(
            LocalBridgeMode::Enabled {},
            LoopDispatch::Enabled,
            LoopSupervision::Supervised,
        )
    }

    /// Initialize only the steps active for this fleet's mode so disabled steps
    /// never pin `earliest()` to `Some(0)` and busy-spin `Fleet::wait`.
    fn for_fleet(
        mode: LocalBridgeMode,
        dispatch_mode: LoopDispatch,
        supervision: LoopSupervision,
    ) -> Self {
        let local = || match mode {
            LocalBridgeMode::Enabled {} => Step::new(),
            LocalBridgeMode::Disabled {} => Step::default(),
        };
        let dispatch = || match dispatch_mode {
            LoopDispatch::Enabled => Step::new(),
            LoopDispatch::Disabled => Step::default(),
        };
        let alive = match supervision {
            LoopSupervision::Supervised => Step::new(),
            LoopSupervision::Unsupervised => Step::default(),
        };
        Self {
            bridge: local(),
            observer: local(),
            recovery: Step::new(),
            dispatch: dispatch(),
            automations: dispatch(),
            residents: Step::new(),
            alive,
        }
    }

    /// Every step, for the rules that hold for all of them.
    fn steps(&self) -> [&Step; 7] {
        [
            &self.bridge,
            &self.observer,
            &self.recovery,
            &self.dispatch,
            &self.automations,
            &self.residents,
            &self.alive,
        ]
    }

    /// Whether one of the steps waits for no time still to come: its due
    /// time has been reached, and it is the step's to act on now.
    fn due(&self, now_ms: i64) -> bool {
        self.steps()
            .into_iter()
            .any(|step| step.due.is_some_and(|due| due <= now_ms))
    }

    /// The earliest due time among the steps; `None` when none waits on a
    /// clock.
    fn earliest(&self) -> Option<i64> {
        self.steps().into_iter().filter_map(|step| step.due).min()
    }
}

/// This host's clock in epoch milliseconds.
fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

/// Healthy-cooldown (milliseconds) before a degraded node whose build/spec did
/// NOT change auto-recovers on condition B (`spawn_node_auto_undegrade`).
/// `SPAWN_NODE_DEGRADED_COOLDOWN_SECS` is a whole number of seconds from 0
/// up (tests use 0/1 for a fast cycle); anything else keeps the 15-minute
/// default. Condition A (a changed build_sha/spec_sha256) bypasses this wait.
fn node_degraded_cooldown_ms() -> i64 {
    const DEFAULT_SECS: u64 = 15 * 60;
    env_value("SPAWN_NODE_DEGRADED_COOLDOWN_SECS")
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or_else(
            || {
                i64::try_from(DEFAULT_SECS)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(1000)
            },
            |secs| i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000),
        )
}

/// How the loop counts failed passes. A pass that failed only because the
/// database could not be reached paces the loop but never ends it: the
/// engines run on untouched, and the recovery records the outage's
/// interruptions at the first pass that gets through. Every other failure
/// counts toward [`MAX_FAILURES`].
#[derive(Default)]
struct Pace {
    failures: u32,
    outages: u32,
}

/// The pause after a pass, and whether the pass could not reach the
/// database at all.
struct Paused {
    wait: Duration,
    unreachable: bool,
}

impl Pace {
    /// The pause before the next pass, or an error once too many passes in a
    /// row failed.
    fn after(
        &mut self,
        errors: &[String],
        interval: Duration,
        recovery: &mut crate::recover::Recovery,
    ) -> Result<Paused, String> {
        let unreachable = errors
            .iter()
            .find(|error| spawn_core::port::is_unreachable(error));
        if let Some(error) = unreachable {
            recovery.failed(
                spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0,
                error,
            );
        }
        let wait = if errors.is_empty() {
            self.failures = 0;
            self.outages = 0;
            backoff(interval, self.failures)
        } else if crate::recover::counts_as_failure(errors) {
            self.failures = self.failures.saturating_add(1);
            self.outages = 0;
            if self.failures >= MAX_FAILURES {
                return Err(format!("{} failed passes in a row; exiting", self.failures));
            }
            backoff(interval, self.failures)
        } else {
            // Only the database was unreachable: it does not count toward
            // MAX_FAILURES, and the pause grows to at most four intervals
            // ([`MAX_OUTAGE_INTERVALS`]): a restart is noticed within a few
            // seconds of its end.
            self.outages = self.outages.saturating_add(1);
            backoff(interval, self.outages.min(MAX_OUTAGE_INTERVALS))
        };
        Ok(Paused {
            wait,
            unreachable: unreachable.is_some(),
        })
    }
}

/// Run the Bridge, the Observer, the disk watch, the recovery, the
/// dispatcher and the liveness rule, until SIGTERM, SIGINT, or SIGUSR1
/// (epoch drain) ends it after its pass.
///
/// Always target only the loop's main PID when triggering epoch drain
/// (`kill -USR1 $MAINPID` or `systemctl --user kill --kill-whom=main -s USR1 spawn-loop.service`);
/// `--kill-whom=all` would deliver `SIGUSR1` to child processes in the cgroup
/// without a handler (such as `spawn-hc`).
///
/// What the loop reads follows what happens, not the clock
/// (docs/fleet-architecture.md §3, docs/design.md §14): the log's watermark
/// is read once a pass — one index-only read of `spawn_events`' primary
/// key — and the Bridge's reading of the log and the queue, the Observer,
/// the recovery, the dispatcher and the liveness rule run only when that
/// watermark has moved since they last ran, or when a time one of their
/// records named has come. Between passes the loop waits on `LISTEN
/// spawn_events` and the Bridge's file watch, with a timeout of the earlier of
/// the pass interval and the next due time, so a change ends the wait at once
/// and is acted on sooner than a clock could, and a notification lost costs
/// one interval at most.
/// The Bridge's own reading of screens and transcripts is not on this
/// schedule: neither is announced by an append, so it runs every pass.
///
/// The recovery ([`crate::recover`]) runs before the dispatcher and the
/// liveness rule, and both give way to it: every way an execution ends — its
/// end by exit, signal or a vanished terminal server, a turn the model
/// failed, an outage of Spawn's own database it lived through — is one
/// `execution.interrupted` record naming its cause and the path it takes,
/// and each path brings the agent back without throwing the work away
/// (docs/fleet-architecture.md §3.1: resume at once, then a doubling
/// backoff, a handoff, a wait cleared by a recorded observation, or final).
///
/// The loop holds its connections and one in-memory cursor, so its cost does
/// not grow with the event log. A failed pass is logged and retried with a
/// growing pause; after a pass that could not reach the database, the
/// stores open new sessions ([`crate::runtime::Runtime::reconnect`]) and the
/// Bridge and the Observer keep what they folded of the log: an outage costs
/// no replay. After
/// [`MAX_FAILURES`] failed passes in a row the loop exits with an error and
/// systemd starts it again — but a pass that failed only because the
/// database could not be reached is [`Pace`]d, never counted: the engines
/// run on untouched, and the loop outlives the outage.
pub(crate) fn resident_loop(flags: &Flags) -> Result<i32, String> {
    // A recovery setting out of its range runs nothing.
    let local_mode = LocalBridgeMode::parse(flags, env_value("SPAWN_LOCAL_BRIDGE").as_deref());
    let config = crate::recover::Config::from_env()?;
    let stopping = stop_on_signal()?;
    let (bounds, mut warnings) = dispatch::Bounds::from_env();
    let (waits, more) = crate::deliver::Waits::from_env();
    warnings.extend(more);
    let (alerting, more) = alerts::Monitor::from_env();
    warnings.extend(more);
    let (core_lines, more) = crate::core_lines_sample::Sampler::from_env();
    warnings.extend(more);
    let (grading, more) = crate::grading::Upkeep::from_env();
    warnings.extend(more);
    let (approve, more) = crate::resolve::Mode::from_env();
    warnings.extend(more);
    // A price the loop cannot read would record every cost wrong: it stops
    // here, naming the setting.
    let prices = cost::Prices::from_env()?;
    for warning in &warnings {
        eprintln!("spawn loop warning: {warning}");
    }
    let root = workspace_root(flags).map(std::path::PathBuf::from);
    // Price the rows the fleet's newer model names left unpriced, once at
    // start. Non-fatal: an unreachable database is retried by the cost
    // step's normal fold, and a backfill error never blocks startup.
    match open_store() {
        Ok(store) => match cost::backfill_unpriced(&store, &prices) {
            Ok(Some(line)) => eprintln!("spawn loop: {line}"),
            Ok(None) => {}
            Err(error) => eprintln!("spawn loop warning: {error}"),
        },
        Err(error) => eprintln!("spawn loop warning: cost backfill skipped: {error}"),
    }
    if matches!(local_mode, LocalBridgeMode::Enabled {}) {
        LocalHost::start_local_services(root.as_deref(), &prices)?;
    }
    let monitor = disk::Monitor::new(root.as_deref());
    // The housekeeping, beside the passes: nothing it waits for holds up
    // the Bridge. Started once the fleet is built, so that it is dropped
    // (stopped and drained: [`Running`]) before the fleet is, on a stop or
    // an error alike.
    let housekeeping = Housekeeping {
        storage: crate::storage::Sampler::new(root.as_deref()),
        storage_bytes: crate::storage_bytes::Sampler::default(),
        core_lines,
        grading,
        alerting,
        prices,
        workspace_root: root.clone(),
        cost: Step::new(),
        alerts: Step::new(),
        interval: loop_interval(),
    };
    let host = LocalHost::open(flags, local_mode)?;
    let supervision = if supervised() {
        LoopSupervision::Supervised
    } else {
        LoopSupervision::Unsupervised
    };
    let dispatch_mode = if env_value("SPAWN_DISPATCH").is_none_or(|value| value != "0") {
        LoopDispatch::Enabled
    } else {
        LoopDispatch::Disabled
    };
    let mut fleet = Fleet {
        schedule: Schedule::for_fleet(host.mode(), dispatch_mode, supervision),
        host,
        sessions: Sessions::Open,
        store: None,
        listener: None,
        supervision,
        dispatch_mode,
        spawn: spawn_program(),
        workspace_root: root,
        disk: monitor,
        config,
        recovery: crate::recover::Recovery::new(),
        pace: Pace::default(),
        pause: loop_interval(),
        bounds,
        waits,
        interval: loop_interval(),
        steps_at: None,
        watermark_held: false,
        main_poll_at: None,
        main_poll_cache: crate::dispatch::digest::MainPollCache::default(),
        node_undegrade_at: None,
        dead_letter_mark: None,
        resolver: crate::resolve::Resolver::new(approve),
    };
    let mut housekeeping = housekeeping.start()?;
    loop {
        fleet.pass()?;
        if fleet.wait(&stopping) {
            // The housekeeping first (its storage-bytes script killed, its
            // thread drained), then the fleet's own pending pushes.
            // A thread still in a call is said and left: the drop below
            // waits for it no more.
            let _ = housekeeping.stop_within(DRAIN);
            eprintln!("spawn loop: stopping; pending pushes are made first");
            return Ok(0);
        }
    }
}

/// Whether the runtime's sessions can be used, or must be opened again first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sessions {
    /// No step has failed for want of the database since they were opened.
    Open,
    /// A step could not reach the database: nothing later in the pass uses
    /// the Bridge or the Observer (the Bridge's poll of its screens, its
    /// wait on its files), and the next pass opens them again
    /// ([`crate::runtime::Runtime::reconnect`]) and leaves both alone until
    /// that succeeds.
    Lost,
}

impl Sessions {
    /// The sessions after one of the runtime's steps failed with `error`:
    /// lost at once when it could not reach the database. Another session
    /// may own the Bridge's worker by now, so this process must not go on
    /// acting for it, not even on its own host.
    fn after(self, error: &spawn_core::port::StoreError) -> Self {
        if matches!(error, spawn_core::port::StoreError::Unreachable(_)) {
            Self::Lost
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopSupervision {
    Unsupervised,
    Supervised,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopDispatch {
    Disabled,
    Enabled,
}

/// The loop between passes: the Bridge, the Observer and the reads over the
/// store, and the marks that say what each has acted on.
struct Fleet {
    /// Local Bridge/Observer/terminals when running with a local execution host,
    /// or `ControlPlane {}` under `--no-local-bridge` / `SPAWN_LOCAL_BRIDGE=0`.
    host: LocalHost,
    /// Whether the runtime's sessions are usable ([`Sessions`]).
    sessions: Sessions,
    /// The store's connection, reopened after a failed pass.
    store: Option<std::sync::Arc<PostgresStore>>,
    /// The connection that listens for `spawn_events`, on its own session.
    listener: Option<spawn_postgres::Listener>,
    schedule: Schedule,
    supervision: LoopSupervision,
    dispatch_mode: LoopDispatch,
    spawn: String,
    workspace_root: Option<std::path::PathBuf>,
    disk: disk::Monitor,
    /// The recovery's settings (`SPAWN_RECOVER_*`).
    config: crate::recover::Config,
    /// The recovery's own state: this loop's start, and the database outage
    /// its failed passes made, cleared at its first good pass.
    recovery: crate::recover::Recovery,
    /// How many passes in a row failed, and how many in a row failed only
    /// because the database could not be reached ([`Pace`]).
    pace: Pace,
    /// The pause [`Pace`] put after the last failed pass.
    pause: Duration,
    bounds: dispatch::Bounds,
    /// The delivery waits `SPAWN_DELIVERY_RETRY_SECS`,
    /// `SPAWN_REISSUE_AFTER_SECS` and `SPAWN_DELIVERY_NOT_READY_MS` set
    /// ([`crate::deliver::Waits`]).
    waits: crate::deliver::Waits,
    interval: Duration,
    /// The run-time resolver (`SPAWN_AUTO_APPROVE`, [`crate::resolve`]):
    /// a step each pass, which reads and submits nothing unless the switch
    /// is `all`.
    resolver: crate::resolve::Resolver,
    /// Last step pass, to keep periodic work on schedule between changes.
    steps_at: Option<std::time::Instant>,
    /// The last pass read a watermark an open transaction held back: an
    /// event committed meanwhile (a command's acceptance) is under it as
    /// soon as that transaction ends, so the wait is short
    /// ([`WATERMARK_HELD_WAIT`]); a notification may already have come.
    watermark_held: bool,
    /// When the cheap external-main poll lap last ran (its own
    /// `SPAWN_EXTERNAL_MAIN_POLL_SECS` cadence, default 15 s). It is kept
    /// separate from the dispatch Step so the poll never wakes the heavy
    /// ~33-query planning pass on an idle fleet (RC5).
    main_poll_at: Option<std::time::Instant>,
    /// Zero-SQL cache of watched local mission heads keyed by
    /// `dispatch_watermark` and verified on disk before hitting PostgreSQL.
    main_poll_cache: crate::dispatch::digest::MainPollCache,
    /// When `node_auto_undegrade` last ran (cadenced at 30 s).
    node_undegrade_at: Option<std::time::Instant>,
    /// Last `dispatch_watermark` reconciled by `reconcile_dead_letter_alerts`.
    dead_letter_mark: Option<i64>,
}

impl Fleet {
    /// Reconnect lost runtime sessions, open the store if needed, and fetch
    /// both committed loop watermarks in one PostgreSQL round trip.
    fn prepare_pass(
        &mut self,
        errors: &mut Vec<String>,
    ) -> Option<(spawn_postgres::LoopWatermarks, BridgeQueue)> {
        if self.sessions == Sessions::Lost
            && let Some(runtime) = self.host.runtime_mut()
        {
            match runtime.reconnect() {
                Ok(()) => self.sessions = Sessions::Open,
                Err(error) => Fleet::fail(errors, "runtime", &error),
            }
        }
        if self.store.is_none() {
            match open_store().map(std::sync::Arc::new) {
                Ok(open) => self.store = Some(open),
                Err(error) => Fleet::fail(errors, "store", &error),
            }
            self.listener = None;
        }
        // Both watermarks and whether an open transaction holds them back
        // (the wait after this pass is short then: [`WATERMARK_HELD_WAIT`])
        // are fetched in one PostgreSQL round trip (`loop_watermarks`).
        self.watermark_held = false;
        let open = self.store.as_ref()?;
        let frontier = if self.host.is_local() {
            open.loop_bridge_frontier().map(|(wm, empty)| {
                let queue = if empty {
                    BridgeQueue::Empty {}
                } else {
                    BridgeQueue::Pending {}
                };
                (wm, queue)
            })
        } else {
            open.loop_watermarks()
                .map(|wm| (wm, BridgeQueue::Pending {}))
        };
        match frontier {
            Ok((watermarks, queue)) => {
                self.watermark_held = watermarks.held;
                Some((watermarks, queue))
            }
            Err(error) => {
                Fleet::fail(errors, "watermark", &error.to_string());
                None
            }
        }
    }

    /// One pass: open the runtime's sessions again if the last pass lost
    /// them ([`Sessions::Lost`]) and the store if it was closed, read
    /// the watermark once, run the steps it names, and read the Bridge's
    /// screens and transcripts — which no append announces, so they are read
    /// every pass. The pass's failures are [`Pace`]d: one that could only
    /// not reach the database never ends the loop.
    fn pass(&mut self) -> Result<(), String> {
        let now = now_ms();
        let mut laps = Laps::start();
        let mut lines: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        // What the Bridge measured (each end's kill and its wait), logged.
        let mut notes: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let watermarks = self.prepare_pass(&mut errors);
        laps.lap("open+watermark");
        if let (Some(open), Some((watermarks, queue))) = (self.store.clone(), watermarks) {
            if self.host.is_local() {
                self.bridge_work(
                    &open,
                    (watermarks.dispatch_watermark, queue),
                    now,
                    (&mut warnings, &mut notes),
                    &mut errors,
                );
                laps.lap("bridge.work");
            }
            // A burst is one frontier read. Process a real change immediately,
            // while heartbeat-only wakes leave periodic work on its timer.
            let frontier = if self.host.is_local() {
                &self.schedule.observer
            } else {
                &self.schedule.recovery
            };
            if frontier.runs(watermarks.dispatch_watermark, now)
                || self.schedule.due(now)
                || self.steps_at.is_none_or(|at| at.elapsed() >= self.interval)
            {
                self.steps_at = Some(std::time::Instant::now());
                self.steps(
                    &open,
                    watermarks.dispatch_watermark,
                    now,
                    (&mut lines, &mut errors),
                    &mut laps,
                );
            }
        }
        // The screens and transcripts the Bridge reads are not announced by
        // an append: this is what keeps them on the pass interval, and what
        // keeps an engine's turn end seen as soon as it is written.
        if self.sessions == Sessions::Open
            && let Some(runtime) = self.host.runtime_mut()
        {
            match runtime.bridge.poll() {
                Ok(report) => {
                    warnings.extend(report.warnings);
                    notes.extend(report.notes);
                }
                Err(error) => {
                    self.sessions = self.sessions.after(&error);
                    Fleet::fail(&mut errors, "bridge", &error.to_string());
                }
            }
            laps.lap("bridge.poll");
        }
        // The resolver, each pass, after the Bridge has read the screens: a
        // dialog the table answers gets its keys as commands of
        // `spawn-resolve`, which the Bridge presses at its next work. It
        // never fails a pass: an error is said and tried next pass.
        if let Some(host) = self.host.local_terminals()
            && self.resolver.runs()
            && let Some(open) = self.store.clone()
        {
            let world = crate::resolve::Fleet { store: &open, host };
            match self.resolver.step(&world) {
                Ok(more) => lines.extend(more),
                Err(error) => lines.push(format!("resolve: {error}")),
            }
            laps.lap("resolve");
        }
        // A pass that held up the Bridge's claims and deliveries says where
        // its time went (over a remote database, each statement is a round
        // trip).
        lines.extend(laps.slow(SLOW_PASS));
        for warning in &warnings {
            eprintln!("spawn loop warning: {warning}");
        }
        for note in &notes {
            eprintln!("spawn loop: {note}");
        }
        for line in &lines {
            println!("{line}");
        }
        let paused = self
            .pace
            .after(&errors, self.interval, &mut self.recovery)?;
        self.pause = paused.wait;
        if !errors.is_empty() {
            // A broken connection is reopened on the next pass, and the
            // runtime's sessions too when it was the database that could not
            // be reached: what the Bridge and the Observer hold stays.
            self.store = None;
            self.listener = None;
            if paused.unreachable && self.host.is_local() {
                self.sessions = Sessions::Lost;
            }
        }
        Ok(())
    }

    /// The Bridge's reading of the log and its claims of the queue: a few
    /// reads, and the one step that turns a submitted command into work, so
    /// it runs whenever the watermark moved or its lease says so, never
    /// behind the pass interval the heavier steps keep to.
    ///
    /// A transaction open beside the passes (a cost fold that wrote) holds
    /// the watermark back, fail-closed; a command committed meanwhile is
    /// claimed at the first pass after it commits, which comes
    /// [`WATERMARK_HELD_WAIT`] after a pass that saw the watermark held.
    fn bridge_work(
        &mut self,
        open: &std::sync::Arc<PostgresStore>,
        (watermark, queue): (i64, BridgeQueue),
        now: i64,
        (warnings, notes): (&mut Vec<String>, &mut Vec<String>),
        errors: &mut Vec<String>,
    ) {
        const MAX_WORK_ROUNDS: usize = 4;
        let Some(runtime) = self.host.runtime_mut() else {
            return;
        };
        if !self.schedule.bridge.runs(watermark, now) || self.sessions == Sessions::Lost {
            return;
        }
        let mut final_due = None;
        for round in 0..MAX_WORK_ROUNDS {
            let (report, more) = match runtime.bridge.work() {
                Ok(worked) => worked,
                Err(error) => {
                    self.sessions = self.sessions.after(&error);
                    Fleet::fail(errors, "bridge", &error.to_string());
                    return;
                }
            };
            warnings.extend(report.warnings);
            notes.extend(report.notes);
            // Never skip catch-up, even on an empty queue. Any claim,
            // release or retry invalidates the pre-work lease snapshot.
            if round == 0 && matches!(queue, BridgeQueue::Empty {}) && report.commands == 0 && !more
            {
                break;
            }
            let lease = match open.next_lease_ms() {
                Ok(due) => Lease::Read(due),
                Err(error) => {
                    Fleet::fail(errors, "bridge", &error.to_string());
                    Lease::Unread
                }
            };
            let at = now_ms();
            let due_now = matches!(lease, Lease::Read(Some(due_ms)) if due_ms <= at);
            final_due = bridge_due(
                Worked {
                    now,
                    at,
                    more,
                    commands: report.commands,
                },
                lease,
                self.interval,
            );
            let ready_now = more && report.commands > 0 && due_now;
            if !ready_now || round + 1 == MAX_WORK_ROUNDS {
                break;
            }
        }
        self.schedule.bridge.ran(watermark, final_due);
    }

    /// The steps whose input is the store besides the Bridge's own reads:
    /// the Observer's judgements, the disk watch, the recovery, the
    /// dispatcher and the liveness rule. Each runs when `dispatch_watermark`
    /// moved or its own time came, so 5 s `node.heartbeat` traffic never wakes
    /// them on an idle fleet. The housekeeping is not here: it runs beside
    /// the passes ([`Housekeeping`]).
    fn steps(
        &mut self,
        open: &std::sync::Arc<PostgresStore>,
        dispatch_watermark: i64,
        now: i64,
        (lines, errors): (&mut Vec<String>, &mut Vec<String>),
        laps: &mut Laps,
    ) {
        if self.schedule.observer.runs(dispatch_watermark, now)
            && self.sessions == Sessions::Open
            && let Some(runtime) = self.host.runtime_mut()
        {
            let observer = &mut runtime.observer;
            match observer.tick() {
                Ok(_) => self
                    .schedule
                    .observer
                    .ran(dispatch_watermark, observer.next_due_ms()),
                Err(error) => {
                    self.sessions = self.sessions.after(&error);
                    Fleet::fail(errors, "observer", &error.to_string());
                }
            }
            laps.lap("observer");
        }
        // The disk watch never fails a pass: a fleet must not stop because it
        // cannot record a warning. It reads free space on its own clock
        // ([`disk::CHECK_EVERY`]) and the log once.
        lines.extend(
            self.disk
                .check(open)
                .unwrap_or_else(|error| vec![format!("disk: {error}")]),
        );
        laps.lap("disk");
        self.run_periodic_maintenance(open, dispatch_watermark, lines, laps);
        // The recovery first of the rules that revive an agent: it records
        // every interruption once, with its cause and its evidence, and
        // takes the one way back that cause has. The dispatcher's
        // one-resume rule and the liveness rule's revival give way to what
        // it has recorded (docs/fleet-architecture.md §3.1).
        let reused_work = self.recovery_step(open, dispatch_watermark, now, lines, errors);
        laps.lap("recovery");
        if self.dispatch_mode == LoopDispatch::Enabled
            && self.schedule.dispatch.runs(dispatch_watermark, now)
        {
            match dispatch::step_with_options(
                open,
                self.supervision == LoopSupervision::Supervised,
                &self.spawn,
                self.workspace_root.as_deref(),
                &self.disk,
                &self.bounds,
                self.waits,
                reused_work,
                false,
            ) {
                Ok((more, due)) => {
                    lines.extend(more);
                    self.schedule.dispatch.ran(dispatch_watermark, due);
                }
                Err(error) => Fleet::fail(errors, "dispatch", &error),
            }
            laps.lap("dispatch");
        }
        if self.dispatch_mode == LoopDispatch::Enabled
            && self.schedule.automations.runs(dispatch_watermark, now)
        {
            match crate::automations::tick(open, now) {
                Ok((more, due)) => {
                    lines.extend(more);
                    self.schedule.automations.ran(dispatch_watermark, due);
                }
                Err(error) => Fleet::fail(errors, "automations", &error),
            }
            laps.lap("automations");
        }
        // Under the disk floor no resident is revived (a new execution); the
        // supervisor still is, to act on the warning.
        if !self.disk.below_floor() && self.schedule.residents.runs(dispatch_watermark, now) {
            match supervise::keep_residents(open) {
                Ok((more, due)) => {
                    lines.extend(more);
                    self.schedule.residents.ran(dispatch_watermark, due);
                }
                Err(error) => Fleet::fail(errors, "residents", &error),
            }
            laps.lap("residents");
        }
        if self.supervision == LoopSupervision::Supervised
            && self.schedule.alive.runs(dispatch_watermark, now)
        {
            match supervise::keep_alive(open) {
                Ok((line, due)) => {
                    lines.extend(line);
                    self.schedule.alive.ran(dispatch_watermark, due);
                }
                Err(error) => Fleet::fail(errors, "supervise", &error),
            }
            laps.lap("supervise");
        }
    }

    /// Cadenced maintenance shared by each step pass: node auto-undegrade
    /// (30 s), dead-letter reconciliation (`dispatch_watermark`-gated), and
    /// cached external-main polling (`MainPollCache`).
    fn run_periodic_maintenance(
        &mut self,
        open: &std::sync::Arc<PostgresStore>,
        dispatch_watermark: i64,
        lines: &mut Vec<String>,
        laps: &mut Laps,
    ) {
        // Self-healing degraded nodes: a node that earned three host-fault
        // strikes is auto-recovered by the ledger when its build/spec changed
        // since degradation or its healthy cooldown elapsed
        // (`spawn_node_auto_undegrade`, SPAWN_NODE_DEGRADED_COOLDOWN_SECS).
        // Cadenced at 30 s so idle 1-5 s passes avoid unnecessary SQL RTTs.
        let now_inst = std::time::Instant::now();
        if node_auto_undegrade_due(self.node_undegrade_at, now_inst) {
            self.node_undegrade_at = Some(now_inst);
            match open.node_auto_undegrade(node_degraded_cooldown_ms()) {
                Ok(value) => {
                    if let Some(recovered) = value.get("recovered").and_then(|v| v.as_array()) {
                        for node in recovered {
                            let name = node.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                            let reason = node.get("reason").and_then(|v| v.as_str()).unwrap_or("?");
                            lines.push(format!(
                                "loop: node {name} auto-undegraded ({reason}); it is schedulable again"
                            ));
                        }
                    }
                }
                // A transient/schema error here must NOT fail the pass via
                // `Fleet::fail`: that tears down the Bridge ownership
                // (`self.store = None`) and wipes `spawn_bridge_shards.checked_ms`,
                // which makes every live agent report `unreachable`. Like the disk
                // watch above, a failed undegrade is a non-fatal warning; the next
                // pass retries on its own clock.
                Err(error) => lines.push(format!("loop: node-auto-undegrade: {error}")),
            }
            laps.lap("node-auto-undegrade");
        }
        // RC10: clear `remote_agent_dead_letter` alerts whose task was
        // cancelled/reached a terminal state or was restarted onto a fresh
        // job, gated on `dispatch_watermark` so heartbeats do not wake it.
        if dead_letter_alerts_due(self.dead_letter_mark, dispatch_watermark) {
            self.dead_letter_mark = Some(dispatch_watermark);
            let cleared_dead_alerts = crate::agent_jobs::reconcile_dead_letter_alerts(open);
            if cleared_dead_alerts > 0 {
                lines.push(format!(
                    "loop: cleared {cleared_dead_alerts} stale remote dead-letter alert(s)"
                ));
            }
            laps.lap("dead-letter-alerts");
        }
        // RC5: the external-main sync is a small read-only-ish poll (a few
        // ledger reads plus local git heads) on its own 15 s timer, backed by
        // `MainPollCache` so unchanged `dispatch_watermark` + unchanged heads
        // cost zero SQL queries.
        let poll_ms = u64::try_from(crate::dispatch::digest::external_main_poll_ms().max(0))
            .unwrap_or(u64::MAX);
        let poll_interval = Duration::from_millis(poll_ms);
        if self
            .main_poll_at
            .is_none_or(|at| at.elapsed() >= poll_interval)
        {
            self.main_poll_at = Some(std::time::Instant::now());
            crate::dispatch::digest::sync_external_main_cached(
                open,
                "loop-main-poll",
                dispatch_watermark,
                &mut self.main_poll_cache,
                lines,
            );
        }
        laps.lap("main-poll");
    }

    /// The recovery's step: record every interruption once, with its cause
    /// and its evidence, and take the one way back that cause has. The
    /// dispatcher's one-resume rule and the liveness rule's revival give way
    /// to what it records (docs/fleet-architecture.md §3.1). It reads a few
    /// kinds of record, not every event: a pass whose watermark moved on a
    /// screen or a delivery asks once, cheaply, and skips every session's
    /// facts when none of them is here; an open wait's probe, and an outage
    /// the failed passes left, force it regardless.
    fn recovery_step(
        &mut self,
        open: &std::sync::Arc<PostgresStore>,
        watermark: i64,
        now: i64,
        lines: &mut Vec<String>,
        errors: &mut Vec<String>,
    ) -> Option<crate::deliver::Work> {
        // The recovery reads a few kinds of record, not every event: a pass
        // whose watermark moved on a screen or a delivery asks once, cheaply,
        // and skips every session's facts when none of them is here. An open
        // wait's probe, and an outage the failed passes left, force it
        // regardless.
        let pending_outage = self.recovery.outage_pending();
        if !self.schedule.recovery.runs(watermark, now) && !pending_outage {
            return None;
        }
        let forced = self.schedule.recovery.clock_due(now) || pending_outage;
        let signals = if forced {
            true
        } else {
            match open.recovery_signals(self.schedule.recovery.mark().unwrap_or(0)) {
                Ok(signals) => signals,
                Err(error) => {
                    Fleet::fail(errors, "recover", &error.to_string());
                    false
                }
            }
        };
        if signals {
            match crate::deliver::Work::load(open) {
                Ok(work) => {
                    let outcome = {
                        let world = crate::recover::World {
                            store: open,
                            work: &work,
                            terminals: self.host.recovery_terminals(),
                            monitor: &self.disk,
                            root: self.workspace_root.as_deref(),
                            config: &self.config,
                            now_ms: now,
                            spawn: &self.spawn,
                        };
                        crate::recover::step(&mut self.recovery, &world)
                    };
                    match outcome {
                        Ok(more) => {
                            let clean = more.is_empty();
                            lines.extend(more);
                            // An open wait is re-read every probe (the
                            // credentials file, the free space, a retry's
                            // due time: [`crate::recover::Config::probe`]);
                            // with none, the step runs again when the log
                            // moves, never before — an idle pass then costs
                            // the watermark read alone.
                            let due = self.recovery.next_due(self.config.probe, now);
                            self.schedule.recovery.ran(watermark, due);
                            clean.then_some(work)
                        }
                        Err(error) => {
                            Fleet::fail(errors, "recover", &error);
                            None
                        }
                    }
                }
                Err(error) => {
                    Fleet::fail(errors, "recover", &error);
                    None
                }
            }
        } else {
            if self.schedule.recovery.runs(watermark, now) {
                // Nothing the recovery reads moved: it acts on the watermark
                // this pass and keeps the probe time an open wait already had.
                self.schedule.recovery.advance(watermark);
            }
            None
        }
    }

    /// Log a failed step and mark the pass failed.
    fn fail(errors: &mut Vec<String>, what: &str, error: &str) {
        eprintln!("spawn loop: {what}: {error}");
        errors.push(error.to_string());
    }

    /// Wait for the next pass: the pass interval at most (the Bridge's
    /// screens need it), the earliest due time among the steps, or a failed
    /// pass's backoff — ended early by a notification, a watched-file change,
    /// or a stop. True when the loop must stop.
    fn wait(&mut self, stopping: &AtomicBool) -> bool {
        let pause = if self.pace.failures > 0 || self.pace.outages > 0 {
            // The pause [`Pace`] put after the last failed pass: a database
            // outage paces the loop, the pass interval per pass at first and
            // at most four ([`MAX_OUTAGE_INTERVALS`]).
            self.pause
        } else {
            self.schedule.earliest().map_or(self.interval, |due| {
                self.interval.min(Duration::from_millis(
                    u64::try_from(due.saturating_sub(now_ms())).unwrap_or(0),
                ))
            })
        };
        let pause = held_wait(pause, self.watermark_held);
        // A notification on the log ends the wait at once: a hint that the
        // watermark moved, never the record that it did. Without a listener
        // the wait is the interval, and the watermark is still read every
        // pass.
        if self.listener.is_none()
            && let Some(open) = &self.store
        {
            match open.listen() {
                Ok(listener) => self.listener = Some(listener),
                Err(error) => {
                    eprintln!("spawn loop: listen: {error}; the watermark alone wakes it");
                }
            }
        }
        let bridge = self
            .host
            .bridge_ref()
            .filter(|_| self.sessions == Sessions::Open);
        match wait_unless_stopped(self.listener.as_mut(), bridge, pause, stopping) {
            Waited::Stopped => true,
            Waited::Notified | Waited::FilesChanged | Waited::TimedOut => false,
            // A dead listening connection is no hint and no reason to spin:
            // the loop waits out the interval (its watermark read is the
            // record either way) and opens a fresh listener next pass.
            Waited::Lost => {
                eprintln!("spawn loop: listen: the notification connection is gone; reopening");
                self.listener = None;
                pause_unless_stopped(pause, stopping)
            }
        }
    }
}

/// What one round of the Bridge's work did, for [`bridge_due`].
#[derive(Debug, Clone, Copy)]
struct Worked {
    /// The pass's time.
    now: i64,
    /// The time the round ended.
    at: i64,
    /// Its claim stopped at the per-tick limit.
    more: bool,
    /// Commands it claimed.
    commands: usize,
}

/// The queue's earliest lease, as a round of the Bridge's work read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lease {
    /// It could not be read.
    Unread,
    /// Read: the earliest lease's time (`None`: no command unfinished).
    Read(Option<i64>),
}

/// When the Bridge's step is next due after a round, by the queue's earliest
/// `lease`. A round that claimed something and may claim more runs
/// again at once; a lease still to come is waited for. A lease already due
/// that the round claimed nothing of (a command waiting behind one in
/// flight, or another shard's: `0`) is looked at again a pass interval
/// later, never at once: the loop must not spin on a command it cannot
/// claim (the append that frees it moves the watermark anyway).
fn bridge_due(round: Worked, lease: Lease, interval: Duration) -> Option<i64> {
    let later = round
        .at
        .saturating_add(i64::try_from(interval.as_millis()).unwrap_or(i64::MAX));
    match lease {
        Lease::Unread if round.more && round.commands > 0 => Some(round.now),
        Lease::Unread if round.more => Some(later),
        Lease::Unread => None,
        Lease::Read(Some(due)) if due <= round.at => {
            if round.commands > 0 {
                Some(round.now)
            } else {
                Some(later)
            }
        }
        Lease::Read(due) => due,
    }
}

/// The longest wait after a pass whose watermark an open transaction held
/// back (a cost fold, any writer): the event it holds back is read this soon
/// after that transaction commits, not a pass interval later, and the
/// notification that announced it, already spent, is not waited for.
const WATERMARK_HELD_WAIT: Duration = Duration::from_millis(100);

/// The wait after a pass: `pause`, at most [`WATERMARK_HELD_WAIT`] when the
/// watermark was `held`.
fn held_wait(pause: Duration, held: bool) -> Duration {
    if held {
        pause.min(WATERMARK_HELD_WAIT)
    } else {
        pause
    }
}

/// A pass at least this long says where its time went ([`Laps::slow`]).
const SLOW_PASS: Duration = Duration::from_secs(5);

/// Where one pass's time went: each phase that ran, and how long it took.
struct Laps {
    started: std::time::Instant,
    last: std::time::Instant,
    phases: Vec<(&'static str, Duration)>,
}

impl Laps {
    fn start() -> Self {
        let now = std::time::Instant::now();
        Self {
            started: now,
            last: now,
            phases: Vec::new(),
        }
    }

    /// The phase `name` ended now: it took the time since the last one.
    fn lap(&mut self, name: &'static str) {
        let now = std::time::Instant::now();
        self.phases
            .push((name, now.saturating_duration_since(self.last)));
        self.last = now;
    }

    /// The pass's line for the log when it took `at_least` or longer: its
    /// total and each phase's share, slowest first.
    fn slow(&self, at_least: Duration) -> Option<String> {
        said(self.started.elapsed(), &self.phases, at_least)
    }
}

/// [`Laps::slow`]'s line for a pass of `total` made of `laps`.
fn said(total: Duration, laps: &[(&str, Duration)], at_least: Duration) -> Option<String> {
    if total < at_least {
        return None;
    }
    let mut slowest: Vec<&(&str, Duration)> = laps.iter().collect();
    slowest.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let phases: Vec<String> = slowest
        .iter()
        .map(|(name, took)| format!("{name} {} ms", took.as_millis()))
        .collect();
    Some(format!(
        "loop: slow pass {} ms: {}",
        total.as_millis(),
        phases.join(", ")
    ))
}

/// The loop's housekeeping: the steps that only record what happened (the
/// cost step, the alerts, the storage, Core lines and storage-bytes samples,
/// agent grading's upkeep, the untested-agy notice), none of which the
/// Bridge, the recovery or the dispatcher waits for. They run beside the
/// passes on a thread of their own, with a connection of their own
/// ([`beside`]): a statement that takes minutes over a remote database, or a
/// wait for the cost record's lock while the archive or the sessions are
/// counted, holds up none of the passes' claims, deliveries and screens.
/// Each keeps the rule it had: it runs when its own watermark read moved or
/// its own time came, at most once a pass interval, and never fails a pass.
struct Housekeeping {
    /// The `host.storage` samples: at the loop's start, then hourly
    /// ([`crate::storage::Sampler`]).
    storage: crate::storage::Sampler,
    /// The daily `host.storage_bytes` readings (objective 180): the real
    /// bytes on disk of each storage source, read outside every owner hold
    /// ([`crate::storage_bytes::Sampler`]).
    storage_bytes: crate::storage_bytes::Sampler,
    /// The `host.core_lines` samples (objective 090): at the loop's start,
    /// then every `SPAWN_CORE_LINES_SAMPLE_SECS`
    /// ([`crate::core_lines_sample::Sampler`]).
    core_lines: crate::core_lines_sample::Sampler,
    /// Agent grading's upkeep (docs/agent-grading.md, "Upkeep"): calibration
    /// applied and the presets due an anti-starvation re-probe listed, on
    /// its own clock (`SPAWN_GRADING_UPKEEP_SECS`, [`crate::grading::Upkeep`]).
    grading: crate::grading::Upkeep,
    /// The loop's own alerts ([`alerts::Monitor`]): its records decide
    /// whether this pass has anything to do, on the same watermark and
    /// due-time rule as the other steps.
    alerting: alerts::Monitor,
    /// The prices the cost step records each model call at
    /// (`SPAWN_MODEL_PRICES`, read once at start).
    prices: cost::Prices,
    workspace_root: Option<std::path::PathBuf>,
    cost: Step,
    alerts: Step,
    interval: Duration,
}

/// The longest the loop's stop waits for what runs beside the passes to
/// end (a statement in flight, the storage-bytes script): a thread still
/// in a call past it is left to the process's exit, and the database rolls
/// back its open transaction.
const DRAIN: Duration = Duration::from_secs(10);

/// A failed cost fold is tried again this long after, at the latest (the
/// next change of the log tries it sooner).
const COST_RETRY_MS: i64 = 30_000;

impl Housekeeping {
    /// Run beside the passes until the [`Running`] it returns is dropped.
    fn start(self) -> Result<Running, String> {
        let cancel = self.storage_bytes.canceller();
        let interval = self.interval;
        beside(
            "loop-housekeeping",
            interval,
            self,
            Box::new(move || cancel.cancel()),
        )
    }

    /// One pass over `open`: its watermark read (an error ends the pass),
    /// then every step due. A step that could not reach the database is
    /// said, and the connection is opened again before the next pass.
    fn run_steps(&mut self, open: &Arc<PostgresStore>) -> Passed {
        let mut passed = Passed::default();
        // Model usage and alert inputs advance the dispatch frontier.
        // Heartbeats and read-only telemetry need neither fold.
        let watermark = match open.dispatch_watermark() {
            Ok(watermark) => watermark,
            Err(error) => {
                passed.lost = Some(format!("watermark: {error}"));
                return passed;
            }
        };
        let now = now_ms();
        // The storage sample never fails a pass either: one that could not
        // be written is tried again a minute later.
        let storage = self.storage.check(open, now);
        passed.said(storage);
        // Nor the Core lines sample: its reading runs beside the passes and
        // one that could not be read or written is tried a minute later.
        let core_lines = self.core_lines.check(open, now);
        passed.said(core_lines);
        // Nor the daily storage reading (objective 180): its script runs
        // beside the passes, and a reading held off, or one that could not
        // be taken or written, is looked at again ten minutes later.
        let storage_bytes = self
            .storage_bytes
            .check(open, self.workspace_root.as_deref(), now);
        passed.said(storage_bytes);
        // Nor agent grading's upkeep: bounded to one run a period, and a run
        // that failed is said and tried again a minute later.
        let grading = self.grading.check(open, now);
        passed.said(grading);
        // The cost step before the alerts, so a budget's reading sees the
        // calls recorded so far.
        let prices = &self.prices;
        let cost = cost_step(&mut self.cost, watermark, now, || {
            cost::record(open, prices)
        });
        passed.said(cost);
        let _ = open.budget_reconcile();
        // The alerts: an error is said and tried again at the next check,
        // like the disk watch's.
        if self.alerts.runs(watermark, now) {
            let checked = self.alerting.check(open);
            self.alerts.ran(watermark, Some(self.alerting.due_ms()));
            match checked {
                Ok(more) => passed.lines.extend(more),
                Err(error) => passed.said(Err(format!("alerts: {error}"))),
            }
        }
        // An agy at a version Spawn was not checked against: one notice per
        // version, refusing nothing.
        passed
            .lines
            .extend(crate::serve::capabilities::alert_untested(open));
        passed
    }
}

impl Beside for Housekeeping {
    type Store = Arc<PostgresStore>;

    fn open(&mut self) -> Result<Self::Store, String> {
        open_store().map(Arc::new)
    }

    fn pass(&mut self, store: &Self::Store) -> Passed {
        self.run_steps(store)
    }

    fn finish(&mut self, bound: Duration) {
        if !self.storage_bytes.settle(bound) {
            eprintln!(
                "spawn loop: loop-housekeeping: the storage-bytes reading did not end within {} s",
                bound.as_secs()
            );
        }
    }
}

/// The cost step on `step`: `record` runs when the step runs at
/// `watermark`. Its mark moves to `watermark` only when the fold succeeded;
/// one that failed keeps the mark it had, so the next pass folds again
/// (and, on the same watermark, [`COST_RETRY_MS`] later at the latest).
fn cost_step(
    step: &mut Step,
    watermark: i64,
    now: i64,
    record: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<Option<String>, String> {
    if !step.runs(watermark, now) {
        return Ok(None);
    }
    match record() {
        Ok(line) => {
            step.ran(watermark, None);
            Ok(line)
        }
        Err(error) => {
            step.due = Some(now.saturating_add(COST_RETRY_MS));
            Err(error)
        }
    }
}

/// What one pass beside the loop said, and whether it lost its connection.
#[derive(Debug, Default)]
struct Passed {
    lines: Vec<String>,
    /// The connection could not reach the database: said, and opened again
    /// before the next pass.
    lost: Option<String>,
}

impl Passed {
    /// A step's answer: its line, or its error as a line (an error that
    /// could not reach the database also loses the connection).
    fn said(&mut self, answer: Result<Option<String>, String>) {
        match answer {
            Ok(line) => self.lines.extend(line),
            Err(error) => {
                if spawn_core::port::is_unreachable(&error) && self.lost.is_none() {
                    self.lost = Some(error.clone());
                }
                self.lines.push(error);
            }
        }
    }
}

/// What runs beside the loop's passes on a thread of its own ([`beside`]).
trait Beside: Send + 'static {
    /// Its connection.
    type Store;
    /// Open a connection.
    fn open(&mut self) -> Result<Self::Store, String>;
    /// One pass over `store`.
    fn pass(&mut self, store: &Self::Store) -> Passed;
    /// The loop stops: end what it started beside itself, within `bound`.
    fn finish(&mut self, bound: Duration);
}

/// A thread beside the passes. Dropped (the loop's stop, or its exit on an
/// error), it is stopped: its stop flag set, `cancel` called (which reaches
/// work the thread started, even while the thread waits in a call), and the
/// thread waited for, at most [`DRAIN`].
struct Running {
    name: String,
    stop: Arc<AtomicBool>,
    cancel: Box<dyn Fn() + Send>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    /// Stop it and wait, at most `bound`, for its thread to end. True when
    /// it ended (or had ended, or was already left); false when it is still
    /// in a call: said once, and the thread left to the process's exit, so
    /// no later stop (the drop) waits for it again.
    fn stop_within(&mut self, bound: Duration) -> bool {
        self.stop.store(true, Ordering::SeqCst);
        (self.cancel)();
        let Some(thread) = self.thread.take() else {
            return true;
        };
        let until = std::time::Instant::now() + bound;
        while !thread.is_finished() {
            if std::time::Instant::now() >= until {
                eprintln!(
                    "spawn loop: {}: still in a call after {} ms; left to the exit",
                    self.name,
                    bound.as_millis()
                );
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if thread.join().is_err() {
            eprintln!("spawn loop: {}: its thread panicked", self.name);
        }
        true
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Said by `stop_within` when the thread is left.
        let _ = self.stop_within(DRAIN);
    }
}

/// Run `work` on a thread named `name`, beside the loop's passes, until the
/// [`Running`] it returns is stopped: a pass once an `interval` over a
/// connection [`Beside::open`] makes, each line printed for the loop's log.
/// A pass that lost its connection (or a connection that cannot be opened)
/// is said, and the connection opened again after a pause that grows to
/// [`MAX_OUTAGE_INTERVALS`] intervals. Stopped, it calls
/// [`Beside::finish`]. Returns once the thread runs: nothing `work` waits
/// for holds up the caller.
fn beside<B: Beside>(
    name: &str,
    interval: Duration,
    mut work: B,
    cancel: Box<dyn Fn() + Send>,
) -> Result<Running, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let label = name.to_string();
    let thread = std::thread::Builder::new()
        .name(label.clone())
        .spawn(move || {
            let mut store: Option<B::Store> = None;
            let mut failures = 0_u32;
            while !stopped.load(Ordering::SeqCst) {
                if store.is_none() {
                    match work.open() {
                        Ok(opened) => store = Some(opened),
                        Err(error) => eprintln!("spawn loop: {label}: {error}"),
                    }
                }
                let lost = match &store {
                    Some(opened) => {
                        let passed = work.pass(opened);
                        for line in &passed.lines {
                            println!("{line}");
                        }
                        if let Some(error) = &passed.lost {
                            eprintln!("spawn loop: {label}: {error}; opening a new connection");
                        }
                        passed.lost.is_some()
                    }
                    None => true,
                };
                if lost {
                    store = None;
                    failures = failures.saturating_add(1);
                } else {
                    failures = 0;
                }
                if pause_unless_stopped(
                    backoff(interval, failures.min(MAX_OUTAGE_INTERVALS)),
                    &stopped,
                ) {
                    break;
                }
            }
            work.finish(DRAIN);
        })
        .map_err(|error| format!("start the {name} thread: {error}"))?;
    Ok(Running {
        name: name.to_string(),
        stop,
        cancel,
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use spawn_core::bridge::{Bridge, BridgeConfig};
    use spawn_core::memory::MemoryStore;
    use spawn_core::port::{FileWatch, WatchError};
    use spawn_core::time::SystemClock;

    use super::{
        Beside, COST_RETRY_MS, Lease, MAX_FAILURES, MAX_OUTAGE_INTERVALS, Pace, Passed, Schedule,
        Step, WATERMARK_HELD_WAIT, Waited, Worked, backoff, beside, bridge_due, cost_step,
        held_wait, pause_unless_stopped, said, stop_on_signal, tick_bridge, wait_unless_stopped,
    };

    /// A watch a unit test makes ready or permanently failing.
    #[derive(Debug)]
    struct StubWatch {
        fails: bool,
        waits: AtomicUsize,
    }

    impl StubWatch {
        fn new(fails: bool) -> Self {
            Self {
                fails,
                waits: AtomicUsize::new(0),
            }
        }
    }

    impl FileWatch for StubWatch {
        fn watch(&self, _key: &str, _path: &str) -> Result<(), WatchError> {
            Ok(())
        }

        fn unwatch(&self, _key: &str) {}

        fn drain(&self) -> Vec<String> {
            Vec::new()
        }

        fn wait(&self, _timeout: Duration) -> Result<Option<bool>, WatchError> {
            self.waits.fetch_add(1, Ordering::SeqCst);
            if self.fails {
                Err(WatchError("persistent test failure".to_string()))
            } else {
                Ok(Some(true))
            }
        }
    }

    /// A real Bridge with no executions, over memory ports and `watch`.
    fn memory_bridge(watch: Arc<dyn FileWatch>) -> Bridge {
        let store = Arc::new(MemoryStore::new("wait-test", Arc::new(SystemClock)));
        let mut config = BridgeConfig::new("wait-test");
        config.watch = Some(watch);
        Bridge::new(store.clone(), store.clone(), store.clone(), store, config)
    }

    /// A transcript file of one integration test, removed on every exit.
    #[cfg(target_os = "linux")]
    struct ScratchFile(std::path::PathBuf);

    #[cfg(target_os = "linux")]
    impl ScratchFile {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "spawn-loop-{name}-{}-{nanos}.jsonl",
                std::process::id()
            ));
            std::fs::write(&path, "{\"type\":\"start\"}\n").expect("initial transcript");
            Self(path)
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for ScratchFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A schedule whose steps have all run on `watermark` and wait for no
    /// clock, for the cases that set one of them.
    fn settled(watermark: i64) -> Schedule {
        let mut schedule = Schedule::new();
        for step in [
            &mut schedule.bridge,
            &mut schedule.observer,
            &mut schedule.recovery,
            &mut schedule.dispatch,
            &mut schedule.residents,
            &mut schedule.alive,
            &mut schedule.automations,
        ] {
            step.ran(watermark, None);
        }
        schedule
    }

    /// A pass under the bound says nothing; one at or over it says its
    /// total and every phase, slowest first.
    #[test]
    fn a_slow_pass_says_where_its_time_went() {
        let laps = [
            ("bridge.work", Duration::from_millis(1_200)),
            ("dispatch", Duration::from_secs(58)),
            ("observer", Duration::from_millis(300)),
        ];
        let bound = Duration::from_secs(5);
        assert_eq!(said(Duration::from_millis(4_999), &laps, bound), None);
        assert_eq!(
            said(Duration::from_mins(1), &laps, bound).as_deref(),
            Some(
                "loop: slow pass 60000 ms: dispatch 58000 ms, bridge.work 1200 ms, observer 300 ms"
            )
        );
    }

    /// Work beside the passes for the tests: each pass sends `entered`,
    /// waits for `release` when it has one, and loses its connection while
    /// `failing` passes remain (and fails its first `failing_opens` opens);
    /// `finish` is recorded.
    struct Probe {
        opens: Arc<AtomicUsize>,
        passes: Arc<AtomicUsize>,
        finished: Arc<AtomicBool>,
        entered: Option<std::sync::mpsc::Sender<()>>,
        release: Option<std::sync::mpsc::Receiver<()>>,
        failing_opens: usize,
        failing: usize,
    }

    impl Probe {
        fn new() -> Self {
            Self {
                opens: Arc::new(AtomicUsize::new(0)),
                passes: Arc::new(AtomicUsize::new(0)),
                finished: Arc::new(AtomicBool::new(false)),
                entered: None,
                release: None,
                failing_opens: 0,
                failing: 0,
            }
        }
    }

    impl Beside for Probe {
        type Store = usize;

        fn open(&mut self) -> Result<usize, String> {
            let opened = self.opens.fetch_add(1, Ordering::SeqCst);
            if opened < self.failing_opens {
                Err("unreachable".to_string())
            } else {
                Ok(opened)
            }
        }

        fn pass(&mut self, connection: &usize) -> Passed {
            if let Some(entered) = &self.entered {
                let _ = entered.send(());
            }
            if let Some(release) = &self.release {
                // Waits as a lock wait would, until the test lets it go.
                let _ = release.recv();
            }
            let pass = self.passes.fetch_add(1, Ordering::SeqCst);
            Passed {
                lines: Vec::new(),
                lost: (pass < self.failing)
                    .then(|| format!("pass {pass} over connection {connection}")),
            }
        }

        fn finish(&mut self, _bound: Duration) {
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    /// Whether `what` holds within 10 s.
    fn within(what: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !what() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// The housekeeping runs beside the passes: a pass of it that waits
    /// (a lock held for minutes, a remote database) holds up neither its
    /// start nor its caller, and once the wait is over it goes on.
    #[test]
    fn housekeeping_that_waits_holds_up_nothing() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let mut probe = Probe::new();
        probe.release = Some(held);
        let passes = Arc::clone(&probe.passes);
        let started = Instant::now();
        let mut running = beside(
            "test-housekeeping-waits",
            Duration::from_millis(10),
            probe,
            Box::new(|| {}),
        )
        .expect("the thread starts");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "starting it waits for no pass"
        );
        // The caller's own work goes on while the housekeeping waits.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(passes.load(Ordering::SeqCst), 0, "still waiting");
        release.send(()).expect("release");
        assert!(within(|| passes.load(Ordering::SeqCst) == 1));
        // The next pass waits again; a closed channel ends that wait.
        drop(release);
        assert!(running.stop_within(Duration::from_secs(10)));
    }

    /// A housekeeping pass that lost its connection opens a new one next
    /// time, as a connection that cannot be opened is tried again.
    #[test]
    fn housekeeping_that_fails_opens_its_connection_again() {
        let mut probe = Probe::new();
        probe.failing_opens = 1;
        probe.failing = 3;
        let (opens, passes) = (Arc::clone(&probe.opens), Arc::clone(&probe.passes));
        let mut running = beside(
            "test-housekeeping-fails",
            Duration::from_millis(1),
            probe,
            Box::new(|| {}),
        )
        .expect("the thread starts");
        // One failed open, one open per lost pass, then one that holds.
        assert!(within(|| passes.load(Ordering::SeqCst) >= 6));
        assert!(running.stop_within(Duration::from_secs(10)));
        assert_eq!(
            opens.load(Ordering::SeqCst),
            5,
            "1 failed + 3 lost + 1 kept"
        );
    }

    /// The loop's stop while the housekeeping waits in a call: the cancel
    /// reaches it at once (the storage-bytes script is killed), the wait
    /// for its thread is bounded, and once the call returns the thread
    /// ends and finishes what it started.
    #[test]
    fn a_stop_while_housekeeping_waits_is_bounded_and_cancels_it() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (entered, inside) = std::sync::mpsc::channel::<()>();
        let mut probe = Probe::new();
        probe.release = Some(held);
        probe.entered = Some(entered);
        let finished = Arc::clone(&probe.finished);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&cancelled);
        let mut running = beside(
            "test-housekeeping-stop",
            Duration::from_millis(10),
            probe,
            Box::new(move || cancel.store(true, Ordering::SeqCst)),
        )
        .expect("the thread starts");
        inside
            .recv_timeout(Duration::from_secs(10))
            .expect("in its pass");
        let asked = Instant::now();
        assert!(
            !running.stop_within(Duration::from_millis(200)),
            "still in its call"
        );
        assert!(asked.elapsed() < Duration::from_secs(2), "bounded");
        assert!(cancelled.load(Ordering::SeqCst), "cancelled at once");
        assert!(!finished.load(Ordering::SeqCst));
        // Left once: the drop waits for it no more (not a second bound).
        let dropped = Instant::now();
        drop(running);
        assert!(
            dropped.elapsed() < Duration::from_millis(100),
            "the drop did not wait again: {:?}",
            dropped.elapsed()
        );
        // Once its call returns, the thread ends and finishes what it began.
        release.send(()).expect("release");
        assert!(within(|| finished.load(Ordering::SeqCst)), "and finishes");
    }

    /// After a pass whose watermark an open transaction held back, the
    /// wait is [`WATERMARK_HELD_WAIT`] at most; otherwise the pause stands.
    #[test]
    fn a_held_watermark_shortens_the_wait() {
        let interval = Duration::from_millis(500);
        assert_eq!(held_wait(interval, true), WATERMARK_HELD_WAIT);
        assert_eq!(held_wait(interval, false), interval);
        let short = Duration::from_millis(20);
        assert_eq!(held_wait(short, true), short, "never longer than it was");
    }

    /// A cost fold that failed keeps the step's mark: the next pass, on the
    /// same watermark, folds again; one that succeeded is not run again
    /// until the watermark moves.
    #[test]
    fn a_failed_cost_fold_is_folded_again_at_the_same_watermark() {
        let mut step = Step::new();
        let failed = cost_step(&mut step, 7, 1_000, || Err("cost: gone".to_string()));
        assert_eq!(failed, Err("cost: gone".to_string()));
        assert_eq!(step.mark(), None, "the mark did not move");
        let mut ran = false;
        let again = cost_step(&mut step, 7, 1_001, || {
            ran = true;
            Ok(Some("cost: recorded 2 model calls".to_string()))
        });
        assert!(ran, "the same watermark folds again");
        assert_eq!(again, Ok(Some("cost: recorded 2 model calls".to_string())));
        assert_eq!(step.mark(), Some(7));
        let quiet = cost_step(&mut step, 7, 1_002, || panic!("not run"));
        assert_eq!(quiet, Ok(None));
        // A failure on a later watermark keeps the earlier mark: due again.
        let failed = cost_step(&mut step, 8, 2_000, || Err("cost: gone".to_string()));
        assert!(failed.is_err());
        assert_eq!(step.mark(), Some(7));
        assert!(step.runs(8, 2_001));

        // A step that had acted on the watermark and was due by its clock:
        // a failure on that same watermark is tried again COST_RETRY_MS
        // later, not before.
        let mut step = Step::new();
        step.ran(9, Some(3_000));
        let failed = cost_step(&mut step, 9, 3_000, || Err("cost: gone".to_string()));
        assert!(failed.is_err());
        let early = cost_step(&mut step, 9, 3_000 + COST_RETRY_MS - 1, || {
            panic!("not before its retry")
        });
        assert_eq!(early, Ok(None));
        let mut retried = false;
        let on_time = cost_step(&mut step, 9, 3_000 + COST_RETRY_MS, || {
            retried = true;
            Ok(None)
        });
        assert_eq!(on_time, Ok(None));
        assert!(retried, "tried again at its retry");
    }

    /// The Bridge's next due time after a round: never "now" for a lease
    /// already due that the round claimed nothing of (a command waiting
    /// behind one in flight: lease 0), so the loop does not spin; a round
    /// that claimed and may claim more runs again at once; a lease to come
    /// is waited for exactly.
    #[test]
    fn the_bridge_never_spins_on_a_command_it_cannot_claim() {
        let interval = Duration::from_secs(1);
        let round = |more, commands| Worked {
            now: 1_000,
            at: 1_010,
            more,
            commands,
        };
        assert_eq!(
            bridge_due(round(false, 0), Lease::Read(Some(0)), interval),
            Some(2_010),
            "lease 0, nothing claimed: a pass interval later"
        );
        assert_eq!(
            bridge_due(round(true, 0), Lease::Read(Some(0)), interval),
            Some(2_010)
        );
        assert_eq!(
            bridge_due(round(true, 2), Lease::Read(Some(0)), interval),
            Some(1_000),
            "claimed, more to claim: at once"
        );
        assert_eq!(
            bridge_due(round(false, 0), Lease::Read(Some(5_000)), interval),
            Some(5_000),
            "a lease to come, exactly"
        );
        assert_eq!(
            bridge_due(round(false, 0), Lease::Read(None), interval),
            None
        );
        assert_eq!(
            bridge_due(round(true, 1), Lease::Unread, interval),
            Some(1_000)
        );
        assert_eq!(
            bridge_due(round(true, 0), Lease::Unread, interval),
            Some(2_010)
        );
        assert_eq!(bridge_due(round(false, 0), Lease::Unread, interval), None);
    }

    /// A step's answer that could not reach the database loses the
    /// connection; any other error is a line alone.
    #[test]
    fn an_unreachable_step_loses_the_housekeeping_connection() {
        let mut passed = Passed::default();
        passed.said(Ok(Some("storage: sampled".to_string())));
        passed.said(Err("grading: refused".to_string()));
        assert!(passed.lost.is_none());
        let unreachable = format!(
            "cost: {}",
            spawn_core::port::StoreError::Unreachable("x".to_string())
        );
        passed.said(Err(unreachable.clone()));
        assert_eq!(passed.lost.as_deref(), Some(unreachable.as_str()));
        assert_eq!(passed.lines.len(), 3);
    }

    /// A step that saw a moved watermark and had nothing to do keeps the
    /// time it already waited for: an unrelated event never wipes an open
    /// wait's probe.
    #[test]
    fn a_step_that_had_nothing_to_do_keeps_its_due_time() {
        let mut step = Step::new();
        step.ran(7, Some(2_000));
        step.advance(9);
        assert_eq!(step.mark(), Some(9), "the watermark it saw");
        assert!(!step.runs(9, 1_999), "its probe is not due yet");
        assert!(step.runs(9, 2_000), "and is, when its time comes");
        step.ran(9, None);
        step.advance(10);
        assert!(
            !step.runs(10, 9_999),
            "a step with no clock waits for the log"
        );
    }

    /// A step runs on a record or on a time, never on the clock: a pass
    /// whose watermark is unchanged and whose due times are in the future
    /// runs nothing, one whose watermark moved runs it, and one whose due
    /// time has come runs it with the watermark where it was.
    #[test]
    fn a_step_runs_when_the_watermark_moves_or_when_its_time_comes() {
        let mut step = Step::new();
        assert!(step.runs(7, 1_000), "a step that has not run runs at once");
        step.ran(7, None);
        assert!(!step.runs(7, 1_000), "nothing moved, nothing waits on it");
        step.ran(7, Some(2_000));
        assert!(!step.runs(7, 1_999), "its due time has not come");
        assert!(step.runs(8, 1_999), "the watermark moved: it runs");
        assert!(
            step.runs(7, 2_000),
            "its due time came with the watermark unmoved"
        );
        assert!(
            step.runs(7, 9_000),
            "a due time already reached is due now, never skipped"
        );
    }

    /// The pass is what its steps say: with nothing moved and nothing due,
    /// no step runs and the pass reads the watermark only; with the
    /// watermark moved every step runs exactly once; and a pass that runs
    /// the same watermark twice never runs a step twice for it.
    #[test]
    fn a_pass_runs_each_step_once_per_moved_watermark() {
        let mut steps = [Step::new(), Step::new(), Step::new()];
        let mut runs = [0_u32; 3];
        let pass = |steps: &mut [Step], runs: &mut [u32; 3], watermark: i64, now: i64| {
            for (step, count) in steps.iter_mut().zip(runs.iter_mut()) {
                if step.runs(watermark, now) {
                    *count += 1;
                    step.ran(watermark, None);
                }
            }
        };
        pass(&mut steps, &mut runs, 10, 1_000);
        assert_eq!(runs, [1, 1, 1], "the first pass runs every step");
        pass(&mut steps, &mut runs, 10, 1_500);
        assert_eq!(runs, [1, 1, 1], "an idle pass runs no step");
        pass(&mut steps, &mut runs, 11, 2_000);
        assert_eq!(runs, [2, 2, 2], "a moved watermark runs each step once");
        pass(&mut steps, &mut runs, 11, 2_500);
        assert_eq!(runs, [2, 2, 2], "a pass with nothing new runs nothing");
    }

    /// A pass where the watermark does not move still runs the step whose
    /// own time came, and only that one.
    #[test]
    fn a_due_time_reached_runs_its_step_with_the_watermark_unmoved() {
        let mut schedule = settled(5);
        schedule.dispatch.ran(5, Some(9_000));
        schedule.alive.ran(5, Some(3_000));
        let now = 5_000;
        assert!(
            !schedule.dispatch.runs(5, now),
            "the dispatcher waits for a time not come"
        );
        assert!(
            schedule.alive.runs(5, now),
            "the liveness rule's time has come"
        );
        assert_eq!(
            schedule.earliest(),
            Some(3_000),
            "the loop waits for the earliest of them"
        );
    }

    /// The wait is never longer than the next due time, and the loop has no
    /// due time when no step waits on a clock.
    #[test]
    fn the_earliest_due_time_is_the_loops_wait() {
        let mut schedule = settled(1);
        schedule.dispatch.ran(1, Some(4_000));
        schedule.alive.ran(1, None);
        assert_eq!(schedule.earliest(), Some(4_000));
        schedule.dispatch.ran(1, None);
        assert_eq!(schedule.earliest(), None);
    }

    /// The RC5/059 P0 gate contract at the `Step` level: the dispatch Step
    /// is fed `PostgresStore::dispatch_watermark()` (the broad committed
    /// frontier that filters only P1 `node.heartbeat` and `agent.observed`),
    /// never the RC5 control-only `control_watermark`. The frontier ids below
    /// are the exact values the spawn-postgres
    /// `rc6_dispatch_watermark_filters_only_heartbeats_and_agent_observed`
    /// test produces for the 059 event sequence. After the task's
    /// `control.recorded`, the worker's `observation.recorded` /
    /// `artifact.committed` / `turn.stopped` / `command.finished` move the
    /// frontier and must reopen the Step so `deliver::collect_reports` and
    /// `ack::answers` run; heartbeats and read-only telemetry alone must
    /// keep it closed (the idle-fleet saving RC5 introduced).
    #[test]
    fn dispatch_gate_wakes_on_worker_turn_events_after_control_record() {
        let now = 1_000_000i64;
        let mut dispatch = Step::new();

        // id 1: the task's control.recorded (assignment). A never-run Step
        // runs at once and acts on frontier 1.
        assert!(dispatch.runs(1, now), "the first dispatch pass runs");
        dispatch.ran(1, None);
        assert!(!dispatch.runs(1, now), "settled at the control mark");

        // ids 2-3: a P1 node.heartbeat and read-only agent.observed are
        // filtered out of dispatch_watermark: the frontier stays 1 and the
        // heavy pass stays closed.
        assert!(
            !dispatch.runs(1, now),
            "a node.heartbeat alone must not wake dispatch"
        );
        assert!(
            !dispatch.runs(1, now),
            "an agent.observed alone must not wake dispatch"
        );

        // The RC5 control-only frontier would remain 1 through the whole
        // worker turn: gating on it is precisely the 059 stall where
        // dispatch never collected the delivered report.
        let rc5_control_only_watermark = 1i64;
        assert!(
            !dispatch.runs(rc5_control_only_watermark, now),
            "the control-only gate cannot see the worker's turn end"
        );

        // id 4: observation.recorded (Observer) after the control record: the
        // new frontier moves and dispatch wakes.
        assert!(
            dispatch.runs(4, now),
            "observation.recorded after control.recorded wakes dispatch"
        );
        dispatch.ran(4, None);

        // id 5: artifact.committed (.spawn/report.md) and id 6:
        // turn.stopped (the local worker finished its turn).
        assert!(dispatch.runs(5, now), "artifact.committed wakes dispatch");
        dispatch.ran(5, None);
        assert!(dispatch.runs(6, now), "turn.stopped wakes dispatch");
        dispatch.ran(6, None);

        // id 7: command.finished (Bridge) and id 8: a non-heartbeat
        // node.recorded (node.back) also move the broad frontier.
        assert!(dispatch.runs(7, now), "command.finished wakes dispatch");
        dispatch.ran(7, None);
        assert!(
            dispatch.runs(8, now),
            "a non-heartbeat node.recorded transition wakes dispatch"
        );
        dispatch.ran(8, None);

        // id 9: another node.heartbeat is filtered: frontier stays 8 and a
        // settled Step does not run the ~33-query pass for it.
        assert!(
            !dispatch.runs(8, now),
            "a later heartbeat alone keeps dispatch closed"
        );

        // A due clock (a delivery retry or stall bound) still wakes the
        // Step with the frontier unmoved.
        dispatch.ran(8, Some(now + 100));
        assert!(!dispatch.runs(8, now), "the retry clock is not due yet");
        assert!(
            dispatch.runs(8, now + 100),
            "a due clock wakes dispatch regardless of the watermark"
        );
    }

    #[test]
    fn heartbeat_only_watermark_advances_do_not_wake_loop_steps_and_undegrade_is_cadenced() {
        let now = 1_000_000i64;
        let mut schedule = settled(10);
        let mut dead_letter_mark = Some(10);

        // Simulated heartbeat: global watermark advances (11, 12) while
        // dispatch_watermark stays at 10.
        let dispatch_watermark = 10;
        assert!(!schedule.observer.runs(dispatch_watermark, now));
        assert!(!schedule.recovery.runs(dispatch_watermark, now));
        assert!(!schedule.residents.runs(dispatch_watermark, now));
        assert!(!schedule.alive.runs(dispatch_watermark, now));
        assert!(!super::dead_letter_alerts_due(
            dead_letter_mark,
            dispatch_watermark
        ));

        // A control/worker event moves dispatch_watermark to 13: every step wakes.
        let moved = 13;
        assert!(schedule.observer.runs(moved, now));
        assert!(schedule.recovery.runs(moved, now));
        assert!(schedule.residents.runs(moved, now));
        assert!(schedule.alive.runs(moved, now));
        assert!(super::dead_letter_alerts_due(dead_letter_mark, moved));
        dead_letter_mark = Some(moved);
        assert!(!super::dead_letter_alerts_due(dead_letter_mark, moved));
        schedule.observer.ran(moved, None);
        assert!(!schedule.observer.runs(moved, now));

        // node-auto-undegrade runs at first opportunity, then respects 30 s cadence.
        let t0 = std::time::Instant::now();
        assert!(super::node_auto_undegrade_due(None, t0));
        assert!(!super::node_auto_undegrade_due(Some(t0), t0));
        assert!(!super::node_auto_undegrade_due(
            Some(t0),
            t0 + std::time::Duration::from_secs(29)
        ));
        assert!(super::node_auto_undegrade_due(
            Some(t0),
            t0 + super::NODE_AUTO_UNDEGRADE_EVERY
        ));
    }

    /// Process-wide signal handlers share delivery; serialize tests that raise
    /// real process signals so parallel test threads do not race `stop` flags.
    static SIGNAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A deploy's SIGTERM ends the loop's pause instead of the process, so
    /// the loop returns and its pending pushes are made.
    #[test]
    fn sigterm_ends_the_pause_not_the_process() {
        let _guard = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stop = stop_on_signal().expect("handlers");
        let started = Instant::now();
        signal_hook::low_level::raise(signal_hook::consts::SIGTERM).expect("raise");
        assert!(pause_unless_stopped(Duration::from_secs(30), &stop));
        assert!(started.elapsed() < Duration::from_secs(5));
        stop.store(false, Ordering::SeqCst);
        assert!(!pause_unless_stopped(Duration::from_millis(10), &stop));
    }

    /// Epoch drain via SIGUSR1 flips the same lossless stop flag without
    /// killing the loop or its managed `spawn-hc` engine processes.
    #[test]
    fn sigusr1_ends_the_pause_not_the_process() {
        let _guard = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stop = stop_on_signal().expect("handlers");
        let started = Instant::now();
        signal_hook::low_level::raise(signal_hook::consts::SIGUSR1).expect("raise SIGUSR1");
        assert!(pause_unless_stopped(Duration::from_secs(30), &stop));
        assert!(started.elapsed() < Duration::from_secs(5));
        stop.store(false, Ordering::SeqCst);
        assert!(!pause_unless_stopped(Duration::from_millis(10), &stop));
    }

    /// SIGUSR1 also exits `wait_unless_stopped` cleanly with `Waited::Stopped`
    /// without polling file watches once the stop flag is set.
    #[test]
    fn sigusr1_ends_wait_unless_stopped() {
        let _guard = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stop = stop_on_signal().expect("handlers");
        let watch = Arc::new(StubWatch::new(false));
        let bridge = memory_bridge(watch.clone());
        let started = Instant::now();
        signal_hook::low_level::raise(signal_hook::consts::SIGUSR1).expect("raise SIGUSR1");
        let waited = wait_unless_stopped(None, Some(&bridge), Duration::from_secs(30), &stop);
        assert!(matches!(waited, Waited::Stopped));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(watch.waits.load(Ordering::SeqCst), 0);
    }

    /// A ready file watch ends the wait with a hint for another Bridge pass.
    #[test]
    fn a_file_change_ends_the_wait() {
        let watch = Arc::new(StubWatch::new(false));
        let bridge = memory_bridge(watch.clone());
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        let waited = wait_unless_stopped(None, Some(&bridge), Duration::from_secs(30), &stop);
        assert!(matches!(waited, Waited::FilesChanged));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(watch.waits.load(Ordering::SeqCst), 1);
    }

    /// The stop flag wins before a watch is polled.
    #[test]
    fn the_stop_flag_ends_a_file_watch_wait() {
        let watch = Arc::new(StubWatch::new(false));
        let bridge = memory_bridge(watch.clone());
        let stop = AtomicBool::new(true);
        let waited = wait_unless_stopped(None, Some(&bridge), Duration::from_secs(30), &stop);
        assert!(matches!(waited, Waited::Stopped));
        assert_eq!(watch.waits.load(Ordering::SeqCst), 0);
    }

    /// A permanently failing watch is tried once, then the ordinary pause
    /// waits out the remainder instead of spinning on the same error.
    #[test]
    fn a_watch_error_falls_back_without_spinning() {
        let watch = Arc::new(StubWatch::new(true));
        let bridge = memory_bridge(watch.clone());
        let stop = AtomicBool::new(false);
        let pause = Duration::from_millis(40);
        let started = Instant::now();
        let waited = wait_unless_stopped(None, Some(&bridge), pause, &stop);
        assert!(matches!(waited, Waited::TimedOut));
        assert_eq!(
            watch.waits.load(Ordering::SeqCst),
            1,
            "the persistent error is not retried in a spin loop"
        );
        assert!(
            started.elapsed() >= pause,
            "the fallback waited out the remainder"
        );
    }

    /// PostgreSQL still wakes the multiplexed wait while its file watch is
    /// quiet. Needs `SPAWN_TEST_DATABASE_URL`, like the store integration
    /// tests.
    #[cfg(target_os = "linux")] // the inotify side of the multiplexed wait
    #[test]
    fn a_postgresql_notification_still_ends_the_multiplexed_wait() {
        use spawn_core::port::CommandQueue;

        let schema = spawn_postgres::testing::TestSchema::new("loop_pg_wake");
        let store = Arc::new(schema.store());
        let mut listener = store.listen().expect("listen");
        let bridge = memory_bridge(Arc::new(
            spawn_host::InotifyWatch::new().expect("inotify watch"),
        ));
        let stop = AtomicBool::new(false);
        // `spawn_events` is database-wide across parallel `TestSchema` cases;
        // drain any unrelated notifications already buffered before waiting.
        let _ = listener.wait(Duration::ZERO).expect("drain notifications");
        let before = store.watermark().expect("watermark");
        let writer = {
            let store = store.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                let submission = spawn_core::command::Submission {
                    agent_id: spawn_core::id::AgentId::new("agent_loop_pg_wake").expect("agent"),
                    session_id: spawn_core::id::SessionId::new("session_loop_pg_wake")
                        .expect("session"),
                    idempotency_key: spawn_core::id::IdempotencyKey::new("loop-pg-wake")
                        .expect("key"),
                    action: spawn_core::command::CommandAction::Stop {},
                };
                store
                    .submit(
                        &spawn_core::id::Principal::new("human").expect("principal"),
                        &submission,
                    )
                    .expect("submit");
            })
        };
        let started = Instant::now();
        let waited = wait_unless_stopped(
            Some(&mut listener),
            Some(&bridge),
            Duration::from_secs(10),
            &stop,
        );
        writer.join().expect("notification writer");
        assert!(matches!(waited, Waited::Notified));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the notification ended the wait, not its timeout"
        );
        assert!(store.watermark().expect("watermark") > before);
    }

    /// A real transcript append wakes the wait through inotify alone: no
    /// event is appended and no PostgreSQL notification arrives. Needs
    /// `SPAWN_TEST_DATABASE_URL` for the other half of the multiplexed wait.
    #[cfg(target_os = "linux")] // the inotify adapter
    #[test]
    fn a_transcript_write_wakes_without_a_postgresql_notification() {
        let schema = spawn_postgres::testing::TestSchema::new("loop_file_wake");
        let store = schema.store();
        // `spawn_events` is database-wide across every parallel `TestSchema`
        // test and test process sharing `SPAWN_TEST_DATABASE_URL`, so listening
        // on this test's unique schema name exercises the real PostgreSQL
        // `Listener` connection without cross-test notifications.
        let mut listener = store
            .listen_on(&schema)
            .expect("listen on isolated channel");
        assert_eq!(
            listener.wait(Duration::ZERO).expect("drain notifications"),
            0
        );
        let transcript = ScratchFile::new("file-wake");
        let watch = Arc::new(spawn_host::InotifyWatch::new().expect("inotify watch"));
        watch
            .watch("transcript", &transcript.0.display().to_string())
            .expect("watch transcript");
        assert!(watch.drain().is_empty(), "nothing changed yet");
        let bridge = memory_bridge(watch);
        let stop = AtomicBool::new(false);
        let before = store.watermark().expect("watermark");
        let writer = {
            let path = transcript.0.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .expect("open transcript");
                std::io::Write::write_all(&mut file, b"{\"type\":\"message\"}\n")
                    .expect("append transcript");
            })
        };
        let started = Instant::now();
        let waited = wait_unless_stopped(
            Some(&mut listener),
            Some(&bridge),
            Duration::from_secs(5),
            &stop,
        );
        writer.join().expect("transcript writer");
        assert!(matches!(waited, Waited::FilesChanged));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "inotify ended the wait far before its timeout"
        );
        assert_eq!(
            listener.wait(Duration::ZERO).expect("drain notifications"),
            0,
            "the file wakeup had no PostgreSQL notification"
        );
        assert_eq!(
            store.watermark().expect("watermark"),
            before,
            "the transcript append wrote no PostgreSQL event"
        );
    }

    /// A pass that failed only because the database could not be reached is
    /// no failed pass: the loop outlives the outage (it paces itself on the
    /// outage's own count, at most thirty intervals) and ends only after
    /// [`MAX_FAILURES`] passes that failed for another reason.
    #[test]
    fn only_a_pass_that_failed_for_more_than_the_database_counts_toward_the_exit() {
        let interval = Duration::from_millis(100);
        let dark = vec![format!(
            "{}: connection closed",
            spawn_core::port::UNREACHABLE
        )];
        let other = vec!["storage backend failure: permission denied".to_string()];
        let mut pace = Pace::default();
        let mut recovery = crate::recover::Recovery::new();
        // Ten failed passes in a row would end the loop; ten passes that
        // could not reach the database do not.
        for _ in 0..(MAX_FAILURES * 3) {
            let paused = pace
                .after(&dark, interval, &mut recovery)
                .expect("an outage never ends the loop");
            assert!(paused.unreachable);
        }
        assert_eq!(pace.failures, 0, "no outage pass counts as a failure");
        let paused = pace
            .after(&dark, interval, &mut recovery)
            .expect("still an outage");
        assert_eq!(
            paused.wait,
            interval * MAX_OUTAGE_INTERVALS,
            "the outage's pause grows to at most four intervals, so a restart is noticed in seconds"
        );
        // Any other failure counts, and ten of them end the loop.
        for _ in 1..MAX_FAILURES {
            pace.after(&other, interval, &mut recovery)
                .expect("under the bound");
        }
        assert_eq!(pace.failures, MAX_FAILURES - 1);
        assert!(
            pace.after(&other, interval, &mut recovery).is_err(),
            "{MAX_FAILURES} failed passes end the loop"
        );
    }

    /// A database outage's pause grows one interval per failed pass and
    /// stops at four: the loop notices a restart within a few seconds of
    /// its end (objective 032's soak), and an outage never ends it.
    #[test]
    fn an_outages_pause_grows_to_four_intervals_and_never_ends_the_loop() {
        let interval = Duration::from_millis(500);
        let dark = vec![format!(
            "{}: connection closed",
            spawn_core::port::UNREACHABLE
        )];
        let mut pace = Pace::default();
        let mut recovery = crate::recover::Recovery::new();
        let waits: Vec<Duration> = (0..8)
            .map(|_| {
                pace.after(&dark, interval, &mut recovery)
                    .expect("an outage never ends the loop")
                    .wait
            })
            .collect();
        assert_eq!(
            waits,
            vec![
                interval,
                interval * 2,
                interval * 3,
                interval * 4,
                interval * 4,
                interval * 4,
                interval * 4,
                interval * 4,
            ],
            "at most two seconds at the 500 ms interval"
        );
    }

    #[test]
    fn backoff_waits_one_interval_per_failure_between_one_and_thirty() {
        let interval = Duration::from_millis(100);
        assert_eq!(backoff(interval, 0), interval);
        assert_eq!(backoff(interval, 3), interval * 3);
        assert_eq!(backoff(interval, 500), interval * 30);
    }

    #[test]
    fn tick_bridge_deduplicates_retried_start_and_counts_unblocked_queued_start() {
        use spawn_core::command::{CommandAction, Submission};
        use spawn_core::event::{ENGINE, EventKind, GlobalPosition};
        use spawn_core::id::{
            AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, TerminalName,
        };
        use spawn_core::port::{CommandQueue, EventLog};

        const READY: &str = "❯ \n  ready";

        fn submit_start(
            store: &MemoryStore,
            agent: &AgentId,
            session: &SessionId,
            key: &str,
            prompt: &str,
        ) -> CommandId {
            store
                .submit(
                    &Principal::new("tester").expect("principal"),
                    &Submission {
                        agent_id: agent.clone(),
                        session_id: session.clone(),
                        idempotency_key: IdempotencyKey::new(key).expect("key"),
                        action: CommandAction::Start {
                            engine: ENGINE.to_string(),
                            prompt: prompt.to_string(),
                            parent_session_id: None,
                            from: None,
                            model: None,
                            charter: None,
                            model_label: None,
                        },
                    },
                )
                .expect("submit")
        }

        // Case 1: a single start retried across mount/readiness passes counts once.
        let store1 = Arc::new(MemoryStore::new("tick-single", Arc::new(SystemClock)));
        let agent1 = AgentId::new("agent_tick_1").expect("agent");
        let session1 = SessionId::new("session_tick_1").expect("session");
        let id1 = submit_start(&store1, &agent1, &session1, "start-1", "say hello");
        store1.set_pane(
            &TerminalName::for_execution(&ExecutionId::for_command(id1)),
            READY,
        );
        let mut bridge1 = Bridge::new(
            store1.clone(),
            store1.clone(),
            store1.clone(),
            store1.clone(),
            BridgeConfig::new("tick-test"),
        );
        let report1 = tick_bridge(&mut bridge1).expect("tick_bridge single");
        assert_eq!(report1.commands, 1);
        assert_eq!(report1.command_ids, vec![id1]);
        assert!(!bridge1.starts_pending());
        assert_eq!(bridge1.session_count(), 1);

        // Case 2: two queued starts on one session count as two distinct commands.
        let store2 = Arc::new(MemoryStore::new("tick-queued", Arc::new(SystemClock)));
        let agent2 = AgentId::new("agent_tick_2").expect("agent");
        let session2 = SessionId::new("session_tick_2").expect("session");
        let start_1 = submit_start(&store2, &agent2, &session2, "start-1", "say hello");
        let start_2 = submit_start(&store2, &agent2, &session2, "start-2", "never");
        store2.set_pane(
            &TerminalName::for_execution(&ExecutionId::for_command(start_1)),
            READY,
        );
        let mut bridge2 = Bridge::new(
            store2.clone(),
            store2.clone(),
            store2.clone(),
            store2.clone(),
            BridgeConfig::new("tick-test"),
        );
        let report2 = tick_bridge(&mut bridge2).expect("tick_bridge queued");
        assert_eq!(report2.commands, 2);
        assert_eq!(report2.command_ids, vec![start_1, start_2]);
        assert!(!bridge2.starts_pending());
        assert_eq!(bridge2.session_count(), 1);

        let finished: Vec<(CommandId, bool, Option<String>)> = store2
            .read_global(GlobalPosition(0), 1_000)
            .expect("events")
            .into_iter()
            .filter_map(|record| match record.event.kind {
                EventKind::CommandFinished {
                    command_id,
                    succeeded,
                    error,
                    ..
                } => Some((command_id, succeeded, error)),
                _ => None,
            })
            .collect();
        assert!(finished.iter().any(|(id, ok, _)| *id == start_1 && *ok));
        assert!(finished.iter().any(|(id, ok, err)| {
            *id == start_2
                && !*ok
                && err
                    .as_deref()
                    .is_some_and(|msg| msg.contains("already runs an execution"))
        }));
    }

    /// A short isolated terminal host whose Unix sockets sit under `/tmp` so
    /// tests never fail `sun_path`'s 107-byte limit on deep `HOME`/`XDG_RUNTIME_DIR`.
    fn test_terminal_host() -> spawn_host::LocalTerminalHost {
        let mut host_env = crate::config::terminal_host_env();
        host_env.runtime_base = Some(std::path::PathBuf::from(format!(
            "/tmp/spawn-loop-hc-{}",
            std::process::id()
        )));
        spawn_host::LocalTerminalHost::HerdrCore(
            spawn_host::HerdrCoreHost::on_session("spawn-hc", "spawn-loop-test", host_env)
                .expect("an isolated short runtime base builds the test terminal host"),
        )
    }

    /// A loop over `runtime` as `resident_loop` makes it, with the default
    /// settings, its workspace root `root`, and no dispatching.
    fn fleet_over(
        runtime: impl Into<Option<crate::runtime::Runtime>>,
        root: &std::path::Path,
    ) -> super::Fleet {
        let (bounds, _) = super::dispatch::Bounds::from_env();
        let (waits, _) = crate::deliver::Waits::from_env();
        let (approve, _) = crate::resolve::Mode::from_env();
        let host = match runtime.into() {
            Some(runtime) => super::LocalHost::Local {
                runtime: Box::new(runtime),
                terminals: test_terminal_host(),
            },
            None => super::LocalHost::ControlPlane {},
        };
        let supervision = super::LoopSupervision::Unsupervised;
        let dispatch_mode = super::LoopDispatch::Disabled;
        super::Fleet {
            schedule: Schedule::for_fleet(host.mode(), dispatch_mode, supervision),
            host,
            sessions: super::Sessions::Open,
            store: None,
            listener: None,
            supervision,
            dispatch_mode,
            spawn: "spawn".to_string(),
            workspace_root: Some(root.to_path_buf()),
            disk: super::disk::Monitor::new(Some(root)),
            config: crate::recover::Config::from_env().expect("recover config"),
            recovery: crate::recover::Recovery::new(),
            pace: Pace::default(),
            pause: crate::config::loop_interval(),
            bounds,
            waits,
            interval: crate::config::loop_interval(),
            steps_at: None,
            watermark_held: false,
            main_poll_at: None,
            main_poll_cache: crate::dispatch::digest::MainPollCache::default(),
            node_undegrade_at: None,
            dead_letter_mark: None,
            resolver: crate::resolve::Resolver::new(approve),
        }
    }

    #[test]
    fn local_bridge_is_opt_out() {
        use super::Flags;
        use super::LocalBridgeMode::{self, Disabled, Enabled};
        let flags = Flags::default();
        assert_eq!(LocalBridgeMode::parse(&flags, None), Enabled {});
        assert_eq!(LocalBridgeMode::parse(&flags, Some("0")), Disabled {});
        let flags = Flags::parse_with_switches(&["--no-local-bridge".into()], &["no-local-bridge"])
            .unwrap();
        assert_eq!(LocalBridgeMode::parse(&flags, Some("1")), Disabled {});
    }

    #[test]
    fn control_plane_runs_without_a_local_host() {
        let schema = spawn_postgres::testing::TestSchema::new("loop_control");
        let mut fleet = fleet_over(None, std::path::Path::new("/tmp"));
        fleet.workspace_root = None;
        fleet.store = Some(Arc::new(schema.store()));
        fleet.dispatch_mode = super::LoopDispatch::Enabled;
        fleet.supervision = super::LoopSupervision::Supervised;
        fleet.schedule =
            Schedule::for_fleet(fleet.host.mode(), fleet.dispatch_mode, fleet.supervision);
        fleet.pass().unwrap();
        assert!(fleet.store.is_some() && !fleet.host.is_local());
        let schedule = &fleet.schedule;
        assert_eq!(schedule.bridge.mark(), None);
        assert_eq!(schedule.observer.mark(), None);
        assert_eq!(
            schedule.earliest(),
            None,
            "disabled local bridge/observer must not pin earliest() to Some(0)"
        );
        assert!(!schedule.due(super::now_ms()));
        assert!(fleet.node_undegrade_at.is_some() && fleet.dead_letter_mark.is_some());
        for step in [
            &schedule.recovery,
            &schedule.dispatch,
            &schedule.automations,
            &schedule.residents,
            &schedule.alive,
        ] {
            assert!(step.mark().is_some());
        }
        // A second pass with an unchanged watermark stays idle without error.
        fleet.pass().unwrap();
        assert_eq!(fleet.schedule.bridge.mark(), None);
        assert_eq!(fleet.schedule.observer.mark(), None);
    }

    /// Review R1 of PR #356: a Bridge step that could not reach the database
    /// marks the runtime's sessions lost at once, not at the end of the
    /// pass: another session may own the worker by now, so the same pass
    /// neither polls the Bridge's screens nor waits on its files, and the
    /// next pass reconnects first.
    #[test]
    fn a_bridge_step_that_cannot_reach_the_database_loses_the_sessions_at_once() {
        let schema = spawn_postgres::testing::TestSchema::new("loop_lost");
        let store = Arc::new(schema.store());
        let memory = Arc::new(MemoryStore::new("spawn", Arc::new(SystemClock)));
        let mut config = BridgeConfig::new("spawn-loop-lost");
        config.recover_worker_leases = true;
        let bridge = Bridge::new(store.clone(), store.clone(), memory.clone(), memory, config);
        let observer = spawn_core::observe::Observer::new(store.clone());
        let runtime =
            crate::runtime::Runtime::recovered(bridge, observer, store.clone()).expect("the start");
        let root = std::env::temp_dir().join(format!("spawn-loop-lost-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("root");
        let mut fleet = fleet_over(runtime, &root);

        // The database ends the runtime's session.
        let mut admin = postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin");
        let pid: i32 = admin
            .query_one(
                "select pid from pg_stat_activity where application_name = $1",
                &[&schema.name()],
            )
            .expect("the runtime's session")
            .get(0);
        admin
            .execute("select pg_terminate_backend($1, 2000)", &[&pid])
            .expect("terminate");

        let (mut warnings, mut notes, mut errors) = (Vec::new(), Vec::new(), Vec::new());
        // A step that never ran runs whatever the watermark.
        fleet.bridge_work(
            &store,
            (0, super::BridgeQueue::Pending {}),
            super::now_ms(),
            (&mut warnings, &mut notes),
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|error| spawn_core::port::is_unreachable(error)),
            "{errors:?}"
        );
        assert_eq!(fleet.sessions, super::Sessions::Lost);
        std::fs::remove_dir_all(&root).expect("remove the root");
    }

    /// Review H1 of PR #391: a cost fold held open beside the passes (a
    /// real `spawn_cost_record`) holds the committed watermark back,
    /// fail-closed, and the pass says so (`watermark_status().held`); the
    /// wait after it is short, and once the fold commits the command
    /// submitted meanwhile is read and claimed by `Bridge::work`.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_command_is_claimed_soon_after_a_cost_fold_commits() {
        use spawn_core::command::{CommandAction, Submission};
        use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, Source};
        use spawn_core::id::{
            AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, WorkspaceId,
        };
        use spawn_core::port::{CommandQueue, EventLog};

        let schema = spawn_postgres::testing::TestSchema::new("loop_claim_fold");
        let store = Arc::new(schema.store());
        // Every connection the test needs, opened before the fold: a store
        // opened later migrates, and waits for the fold's locks.
        let submitter = store.new_connection().expect("the submitter");
        let mut fold = postgres::Client::connect(schema.url(), postgres::NoTls).expect("fold");
        fold.batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("the schema");
        let mut watch = postgres::Client::connect(schema.url(), postgres::NoTls).expect("watch");
        watch
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("the schema");

        let memory = Arc::new(MemoryStore::new("spawn", Arc::new(SystemClock)));
        let mut config = BridgeConfig::new("spawn-loop-claim");
        config.recover_worker_leases = true;
        let bridge = Bridge::new(store.clone(), store.clone(), memory.clone(), memory, config);
        let observer = spawn_core::observe::Observer::new(store.clone());
        let runtime =
            crate::runtime::Runtime::recovered(bridge, observer, store.clone()).expect("the start");
        let root = std::env::temp_dir().join(format!("spawn-loop-claim-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("root");
        let mut fleet = fleet_over(runtime, &root);

        // A usage event to fold, for an execution of its own.
        let (agent, session) = ("agent_fold_1", "session_fold_1");
        let event = |key: &str, kind: EventKind| NewEvent {
            agent_id: AgentId::new(agent).expect("agent"),
            session_id: SessionId::new(session).expect("session"),
            execution_id: Some(ExecutionId::for_command(CommandId(1))),
            source: Source::Claude,
            source_event_id: Some(key.to_string()),
            kind,
        };
        store
            .append(event(
                "start-1",
                EventKind::ExecutionStarted {
                    engine: ENGINE.to_string(),
                    workspace: WorkspaceId::new("1:/workspaces/1").expect("workspace"),
                    command_id: CommandId(1),
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            ))
            .expect("started");
        store
            .append(event(
                "usage-1",
                EventKind::ModelUsage {
                    message_id: "msg_fold_1".to_string(),
                    model: "model-x".to_string(),
                    at_ms: super::now_ms(),
                    input_tokens: 10,
                    output_tokens: 1,
                    cache_write_tokens: 0,
                    cache_read_tokens: 0,
                },
            ))
            .expect("usage");
        let (mut warnings, mut notes, mut errors) = (Vec::new(), Vec::new(), Vec::new());
        let before = store.watermark().expect("watermark");
        fleet.bridge_work(
            &store,
            (before, super::BridgeQueue::Pending {}),
            super::now_ms(),
            (&mut warnings, &mut notes),
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:?}");

        let before = store.watermark().expect("watermark");
        // The cost fold, open: it holds the watermark back, fail-closed.
        let mut held = fold.transaction().expect("begin");
        let folded: i32 = held
            .query_one(
                "select spawn_cost_record($1)",
                &[&serde_json::json!({"model-x": {"input": 1, "output": 1,
                                                  "cache_write": 1, "cache_read": 1}})],
            )
            .expect("the fold")
            .get(0);
        assert_eq!(folded, 1, "the fold wrote");
        // A command, submitted and committed on the second connection.
        submitter
            .submit(
                &Principal::new("human").expect("principal"),
                &Submission {
                    agent_id: AgentId::new("agent_claim_1").expect("agent"),
                    session_id: SessionId::new("session_claim_1").expect("session"),
                    idempotency_key: IdempotencyKey::new("claim-fold-1").expect("key"),
                    action: CommandAction::Input {
                        text: "hello".to_string(),
                        tags: Vec::new(),
                    },
                },
            )
            .expect("submit");
        let pending = |watch: &mut postgres::Client| -> i64 {
            watch
                .query_one(
                    "select count(*) from spawn_commands
                      where session_id = 'session_claim_1' and state = 'pending'
                        and lease_attempt = 0",
                    &[],
                )
                .expect("pending")
                .get(0)
        };
        assert_eq!(pending(&mut watch), 1);
        let status = store.watermark_status().expect("status");
        assert!(status.held, "the open fold holds the watermark back");
        assert_eq!(status.watermark, before, "and nothing past it is read");

        // The pass that saw it held waits a short while, not an interval:
        // no step waits on a clock and no pass failed, so without the hold
        // this wait would be the whole 5 s interval.
        fleet.interval = Duration::from_secs(5);
        fleet.schedule = settled(status.watermark);
        assert_eq!(fleet.schedule.earliest(), None);
        assert_eq!((fleet.pace.failures, fleet.pace.outages), (0, 0));
        fleet.watermark_held = status.held;
        let stop = AtomicBool::new(false);
        let waited = Instant::now();
        assert!(!fleet.wait(&stop));
        assert!(
            waited.elapsed() < Duration::from_secs(2),
            "a short wait: {:?}",
            waited.elapsed()
        );

        // The fold commits: a pass soon after reads past it and claims
        // (polled: other schemas' transactions may hold it a moment).
        held.commit().expect("commit");
        let mut status = store.watermark_status().expect("status");
        let until = Instant::now() + Duration::from_secs(2);
        while status.watermark <= before && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
            status = store.watermark_status().expect("status");
        }
        assert!(
            status.watermark > before,
            "the command's acceptance is read"
        );
        fleet.bridge_work(
            &store,
            (status.watermark, super::BridgeQueue::Pending {}),
            super::now_ms(),
            (&mut warnings, &mut notes),
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(pending(&mut watch), 0, "claimed once the fold committed");
        std::fs::remove_dir_all(&root).expect("remove the root");
    }

    #[test]
    fn loop_test_terminal_host_is_independent_of_the_ambient_runtime_path() {
        let spawn_host::LocalTerminalHost::HerdrCore(core) = test_terminal_host() else {
            panic!("test_terminal_host must construct a HerdrCore host");
        };
        assert_eq!(core.session(), "spawn-loop-test");

        let hostile = std::path::PathBuf::from(format!("/data01/tmp/{}", "x".repeat(168)));
        assert!(hostile.as_os_str().len() >= 180);

        let mut hostile_env = spawn_host::TerminalHostEnv {
            home: Some(hostile.clone()),
            xdg_runtime_dir: Some(hostile),
            ..spawn_host::TerminalHostEnv::default()
        };
        let Err(err) = spawn_host::HerdrCoreHost::on_session(
            "spawn-hc",
            "spawn-loop-test",
            hostile_env.clone(),
        ) else {
            panic!("hostile 180-byte runtime path without runtime_base must exceed sun_path");
        };
        assert!(
            err.0.contains("exceeds 107 bytes"),
            "unexpected error: {}",
            err.0
        );

        hostile_env.runtime_base = Some(std::path::PathBuf::from(format!(
            "/tmp/spawn-loop-hc-{}",
            std::process::id()
        )));
        let ok = spawn_host::HerdrCoreHost::on_session("spawn-hc", "spawn-loop-test", hostile_env)
            .expect("short runtime_base overrides hostile ambient runtime paths");
        assert_eq!(ok.session(), "spawn-loop-test");
    }
    #[test]
    fn bridge_work_skips_lease_scan_on_empty_queue() {
        let schema = spawn_postgres::testing::TestSchema::new("loop_empty_bridge");
        let store = Arc::new(schema.store());
        let memory = Arc::new(MemoryStore::new("spawn", Arc::new(SystemClock)));
        let bridge = Bridge::new(
            store.clone(),
            store.clone(),
            memory.clone(),
            memory,
            BridgeConfig::new("spawn-loop-empty"),
        );
        let observer = spawn_core::observe::Observer::new(store.clone());
        let runtime =
            crate::runtime::Runtime::recovered(bridge, observer, store.clone()).expect("start");
        let mut fleet = fleet_over(runtime, std::path::Path::new("/tmp"));
        let (watermarks, empty) = store.loop_bridge_frontier().expect("frontier");
        assert!(empty, "fresh schema has no unfinished commands");
        let mut errors = Vec::new();
        fleet.bridge_work(
            &store,
            (watermarks.dispatch_watermark, super::BridgeQueue::Empty {}),
            super::now_ms(),
            (&mut Vec::new(), &mut Vec::new()),
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            fleet.schedule.bridge.mark(),
            Some(watermarks.dispatch_watermark)
        );
    }
}
