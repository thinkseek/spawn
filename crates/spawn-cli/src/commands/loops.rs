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
//! - the cost step ([`cost::record`]), which folds the Bridge's
//!   `model.usage` records into each message's priced cost, and waits for
//!   nothing but them (what only the transcript archive holds is
//!   counted once at start, beside the passes: [`cost::archive::start`];
//!   the other Claude Code sessions' transcripts, apart from the engines'
//!   record, at start and hourly: [`cost::sessions::start`]);
//! - the resolver ([`crate::resolve::Resolver::step`]), each pass, inert
//!   unless `SPAWN_AUTO_APPROVE=all`;
//! - the alerts ([`alerts::Monitor::check`]), which waits for its next host
//!   reading (`SPAWN_ALERT_CHECK_SECS`, 30 s) or a bound's due time.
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
//!
//! One loop acts per scope (the event log's schema and the loop's Bridge
//! shard): a pass runs only while the loop's store session holds the
//! scope's leader lock ([`leader`]), and what it acts with — the Bridge,
//! the Observer and the collectors ([`term`]) — is built when it takes the
//! lock and dropped when it gives it up. A second loop of the scope stands
//! by and does nothing until the first one's session closes, so a
//! restart's successor never overlaps its predecessor's passes, and a
//! write the predecessor still makes after the successor led is refused by
//! the database (the term's fencing epoch). SIGHUP rereads the unit's
//! environment file at the top of the next pass ([`reload`]).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use spawn_postgres::PostgresStore;

use crate::Flags;
use crate::config::{
    env_value, loop_interval, open_store, spawn_program, supervised, workspace_root,
};
use crate::runtime::tick_runtime;
use crate::{alerts, cost, disk, dispatch, supervise};

mod housekeeping;
mod leader;
mod reload;
mod term;

use housekeeping::{HkReload, Laps, Lease, SLOW_PASS, Worked, bridge_due, held_wait};
use leader::{ClaimError, Role, Session};
use spawn_core::port::BridgeShard;
use spawn_host::systemd::{Notice, Notify};
use term::Runtime;

/// What a Bridge's recovery says when another process still owns its
/// worker (`spawn_postgres`'s command queue): while a predecessor gives its
/// term up, its Bridge holds the worker a little longer, and a successor's
/// promotion stands by and asks again rather than counting it as a
/// failure.
const WORKER_HELD: &str = "is still owned by a live process";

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

/// The usage of `spawn loop`, the only copy (main's help reads it).
pub(crate) const LOOP_USAGE: &str = "usage: spawn loop [--repo <bare repo>] [--root <workspace root>] [--judge-url <url>]\n      \
                                     (the fleet until SIGTERM, SIGINT, or main-PID SIGUSR1 epoch drain: Bridge, Observer,\n       \
                                     dispatcher and, with SPAWN_SUPERVISOR=1, the supervisor's liveness rule;\n       \
                                     one loop leads a database, a second stands by; SIGHUP rereads SPAWN_RELOAD_FILE;\n       \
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

/// A flag SIGHUP (`systemctl --user reload spawn-loop`, `ExecReload=`) sets
/// instead of ending the process: the next pass rereads the unit's
/// environment file at its top, before anything runs ([`reload`]). SIGHUPs
/// before that pass are one reload.
fn reload_on_signal() -> Result<Arc<AtomicBool>, String> {
    let reload = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGHUP, Arc::clone(&reload))
        .map_err(|error| format!("handle signal {}: {error}", signal_hook::consts::SIGHUP))?;
    Ok(reload)
}

/// Say SIGHUP is handled from now on: this process's pid into `file`
/// (`SPAWN_RELOAD_READY_FILE`), written whole by a rename. The unit's
/// `ExecReload=` signals only the pid the file names, so a reload asked
/// before this process installed its handler, or of a binary that has none
/// (a rollback's), is refused rather than ending the process. A file that
/// cannot be written is said; reloads are then refused until a restart.
fn say_reload_ready(file: Option<&std::path::Path>) {
    let Some(file) = file else {
        return;
    };
    let pid = std::process::id();
    let staged = file.with_extension(format!("{pid}.tmp"));
    let written =
        std::fs::write(&staged, format!("{pid}\n")).and_then(|()| std::fs::rename(&staged, file));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&staged);
        eprintln!(
            "spawn loop: SPAWN_RELOAD_READY_FILE: {error}; a reload is refused until the next start"
        );
    }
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

    /// Make the step due at the next pass: what it planned was decided
    /// under settings a reload changed.
    fn due_now(&mut self) {
        self.due = Some(0);
    }
}

/// The steps of one loop's passes, each with what decides whether a pass
/// runs it. The recording-only steps (cost fold, alerts, storage and
/// core-lines samples, grading upkeep, the untested-agy notice) live on the
/// term's [`housekeeping`] thread with their own `Step` marks.
#[derive(Debug, Default)]
struct Schedule {
    bridge: Step,
    observer: Step,
    recovery: Step,
    dispatch: Step,
    residents: Step,
    alive: Step,
}

impl Schedule {
    fn new() -> Self {
        Self {
            bridge: Step::new(),
            observer: Step::new(),
            recovery: Step::new(),
            dispatch: Step::new(),
            residents: Step::new(),
            alive: Step::new(),
        }
    }

    /// Every pass step, for the rules that hold for all of them.
    fn steps(&self) -> [&Step; 6] {
        [
            &self.bridge,
            &self.observer,
            &self.recovery,
            &self.dispatch,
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

    /// After a reload: the dispatcher runs at the next pass when the stall
    /// bounds moved (a shortened bound acts at once, not at the deadline
    /// the old one set). A moved disk threshold is pushed to the term's
    /// housekeeping handle ([`housekeeping::HkReload`]), whose alerts step
    /// becomes due there.
    fn reloaded(&mut self, bounds: bool) {
        if bounds {
            self.dispatch.due_now();
        }
    }
}

/// The `STATUS=` a reload leaves: its outcome, then the role the loop holds,
/// so a reload never hides whether this loop leads.
fn reload_status(line: &str, role: Role) -> String {
    format!("{line}; {}", role.said())
}

/// Whether a reload's changed keys include one of the model-relay keys
/// ([`reload::RELAY_KEYS`]). Only a relay-key move may re-apply the cached
/// relay to the running term's Bridge; a disk-only or stall-bounds-only
/// reload leaves that Bridge's relay (and its startup preflight fallback)
/// untouched.
fn relay_keys_moved(keys: &[&'static str]) -> bool {
    keys.iter().any(|key| reload::RELAY_KEYS.contains(key))
}

/// What a pass's errors leave of the loop's term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// Nothing, or a failure of the work alone: the lock session, the
    /// runtime and the lead stay, and the next pass goes on with them.
    Term,
    /// A newer leader's epoch refused a write: the lead is gone. The
    /// runtime goes at once and the loop stands by; nothing failed.
    Superseded,
    /// The database could not be reached: the lock session may be gone
    /// with the lock. The runtime goes, then the session; the next pass
    /// opens a new one and asks again.
    Reopen,
}

impl Kept {
    fn after(errors: &[String]) -> Self {
        if errors
            .iter()
            .any(|error| spawn_core::port::is_fenced(error))
        {
            Self::Superseded
        } else if errors
            .iter()
            .any(|error| spawn_core::port::is_unreachable(error))
        {
            Self::Reopen
        } else {
            Self::Term
        }
    }
}

/// Whether the current leader term's engine sessions are usable in this
/// pass. A `StoreError::Unreachable` from the Bridge/Observer marks them
/// [`Sessions::Lost`] at once (the review R1 rule of PR #356): another
/// session may own the worker by now, so the same pass neither polls the
/// Bridge's screens nor waits on its files, and the next claim installs a
/// fresh term with fresh connections and resets the latch to [`Sessions::Open`].
/// Other store errors (a refused write, a constraint) leave it open: the
/// term and its sessions stay whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sessions {
    /// The term's engine sessions may be used.
    Open,
    /// A step reported the database unreachable: stop using the sessions
    /// for the rest of this pass.
    Lost,
}

impl Sessions {
    fn after(self, error: &spawn_core::port::StoreError) -> Self {
        if matches!(error, spawn_core::port::StoreError::Unreachable(_)) {
            Self::Lost
        } else {
            self
        }
    }
}

/// This host's clock in epoch milliseconds.
fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

/// How the loop counts failed passes. A pass that failed only because the
/// database could not be reached paces the loop but never ends it: the
/// engines run on untouched, and the recovery records the outage's
/// interruptions at the first pass that gets through. A pass that stood by
/// (another loop holds the leader lock: [`Pace::stood_by`]) counts toward
/// nothing. Every other failure counts toward [`MAX_FAILURES`].
#[derive(Default)]
struct Pace {
    failures: u32,
    outages: u32,
}

impl Pace {
    /// The pause before the next pass, or an error once too many passes in a
    /// row failed. (What the failure leaves of the term is [`Kept::after`]'s.)
    fn after(
        &mut self,
        errors: &[String],
        interval: Duration,
        recovery: &mut crate::recover::Recovery,
    ) -> Result<Duration, String> {
        let unreachable = errors
            .iter()
            .find(|error| spawn_core::port::is_unreachable(error));
        if let Some(error) = unreachable {
            recovery.failed(
                spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0,
                error,
            );
        }
        Ok(if errors.is_empty() {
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
        })
    }

    /// The pause after a pass that stood by: another loop holds the leader
    /// lock, so this pass did nothing and nothing in it failed. It counts
    /// toward neither [`MAX_FAILURES`] nor an outage's pause: both streaks
    /// end, and the loop asks for the lock again one interval later, for
    /// as long as the leader's session lives.
    fn stood_by(&mut self, interval: Duration) -> Duration {
        self.failures = 0;
        self.outages = 0;
        interval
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
/// growing pause; the store, and with it the Bridge and the Observer, are
/// rebuilt after a pass that could not reach the database. After
/// [`MAX_FAILURES`] failed passes in a row the loop exits with an error and
/// systemd starts it again — but a pass that failed only because the
/// database could not be reached is [`Pace`]d, never counted: the engines
/// run on untouched, and the loop outlives the outage.
///
/// The runtime is built only once this loop holds its scope's leader lock
/// ([`leader`], [`term`]): a loop that starts beside a leader stands by,
/// builds no Bridge and starts no collector until that loop's session
/// closes, asking again each interval (a claim that fails is paced like any
/// pass), and a SIGHUP while it stands by is read at its next pass. What a
/// runtime could never be built with stops the loop at its start, naming
/// it. The service manager is told how the loop is (`READY=1` and
/// `STATUS=` at its start and each change of role, `RELOADING=1` around a
/// SIGHUP reload, `STOPPING=1`).
pub(crate) fn resident_loop(flags: &Flags) -> Result<i32, String> {
    // A recovery setting out of its range runs nothing.
    let config = crate::recover::Config::from_env()?;
    let stopping = stop_on_signal()?;
    let reloading = reload_on_signal()?;
    say_reload_ready(crate::config::reload_ready_file().as_deref());
    let (bounds, mut warnings) = dispatch::Bounds::from_env();
    let (waits, more) = crate::deliver::Waits::from_env();
    warnings.extend(more);
    let (alerting, more) = alerts::Monitor::from_env();
    warnings.extend(more);
    // The per-term housekeeping builds its own samplers and monitor (same
    // environment); these startup probes only emit the same warnings once at
    // process start.
    let (_core_lines, more) = crate::core_lines_sample::Sampler::from_env();
    warnings.extend(more);
    let (_grading, more) = crate::grading::Upkeep::from_env();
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
    if let Some(root) = &root {
        let settings = crate::config::WorkspaceSettings::from_env(root)?;
        eprintln!("spawn loop: {}", settings.said(root));
    }
    crate::runtime::validate(flags)?;
    let shard = crate::runtime::bridge_shard()?;
    let monitor = disk::Monitor::new(root.as_deref());
    let (low_gb, ok_gb) = alerting.disk_thresholds();
    // The disk-reload handle is shared by this fleet (SIGHUP pushes) and the
    // current leader term's housekeeping thread (drains at each pass).
    let hk = HkReload::new();
    let reloader = reload::Reloader::new(
        crate::config::reload_file(),
        reload::Settings::boot(
            bounds,
            reload::Disk { low_gb, ok_gb },
            &crate::config::env_value,
        ),
    );
    let mut fleet = Fleet {
        flags,
        session: Session::Closed,
        shard,
        home: crate::config::home_dir(),
        listener: None,
        schedule: Schedule::new(),
        supervised: supervised(),
        dispatching: env_value("SPAWN_DISPATCH").is_none_or(|value| value != "0"),
        spawn: spawn_program(),
        workspace_root: root,
        disk: monitor,
        terminals: crate::config::terminal_host()?,
        config,
        recovery: crate::recover::Recovery::new(),
        pace: Pace::default(),
        pause: loop_interval(),
        bounds,
        waits,
        prices,
        interval: loop_interval(),
        steps_at: None,
        resolver: crate::resolve::Resolver::new(approve),
        reloading,
        reloader,
        notify: Notify::new(crate::config::notify_socket().as_deref()),
        told: Role::Closed,
        hk,
        disk_thresholds: (low_gb, ok_gb),
        sessions: Sessions::Open,
        watermark_held: false,
    };
    fleet
        .notify
        .tell(Notice::Ready("started: asking for the lead"));
    loop {
        fleet.pass()?;
        if fleet.wait(&stopping) {
            let said = if fleet.session.role() == Role::Leader {
                "stopping: pending pushes are made first"
            } else {
                "stopping: it does not lead"
            };
            fleet.notify.tell(Notice::Stopping(said));
            eprintln!("spawn loop: {said}");
            return Ok(0);
        }
    }
}

/// The loop between passes: the Bridge, the Observer and the reads over the
/// store, and the marks that say what each has acted on. The recording-only
/// steps run on the current term's [`housekeeping`] thread and own their
/// samplers and marks there.
struct Fleet<'a> {
    /// The command line, for the runtime each term builds.
    flags: &'a Flags,
    /// The store's session and the loop's role on it ([`leader`]): a
    /// leader's term holds the runtime — the merged engine (the Bridge,
    /// the Observer and their store), the term's housekeeping thread and
    /// the collectors ([`term`]) — built when it took the lock, each with
    /// its own connection (the store does not reconnect), and built again
    /// at the next term after an outage of the database.
    session: Session<Runtime>,
    /// The Bridge shard this loop owns: with the event log's schema, the
    /// scope it leads.
    shard: BridgeShard,
    /// The account's home, whose other Claude Code sessions a term's
    /// collector counts.
    home: Option<std::path::PathBuf>,
    /// The connection that listens for `spawn_events`, on its own session.
    listener: Option<spawn_postgres::Listener>,
    schedule: Schedule,
    supervised: bool,
    dispatching: bool,
    spawn: String,
    workspace_root: Option<std::path::PathBuf>,
    disk: disk::Monitor,
    /// The terminal host the recovery asks whether a native session's
    /// terminal server lives on (an end found with it gone is a host
    /// restart).
    terminals: spawn_host::LocalTerminalHost,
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
    /// The prices each term's housekeeping cost fold records each model
    /// call at (`SPAWN_MODEL_PRICES`, read once at start).
    prices: cost::Prices,
    interval: Duration,
    /// The run-time resolver (`SPAWN_AUTO_APPROVE`, [`crate::resolve`]):
    /// a step each pass, which reads and submits nothing unless the switch
    /// is `all`.
    resolver: crate::resolve::Resolver,
    /// When the steps last ran over the store. They run at most once a pass
    /// interval, which is the resolution the loop always had: a burst of
    /// notifications inside one interval is one pass's work, not one run per
    /// event.
    steps_at: Option<std::time::Instant>,
    /// Set by SIGHUP: the next pass reloads at its top ([`reload`]).
    reloading: Arc<AtomicBool>,
    /// The settings a SIGHUP reload swaps, and the startup-only ones it
    /// guards ([`reload::Reloader`]).
    reloader: reload::Reloader,
    /// The service manager (`NOTIFY_SOCKET`; nobody outside a unit).
    notify: Notify,
    /// The role last said to the journal and the manager, so each change is
    /// said once.
    told: Role,
    /// The disk-threshold reload handle shared with the current term's
    /// housekeeping thread (a SIGHUP pushes the new pair; the thread drains
    /// it at its next pass).
    hk: Arc<HkReload>,
    /// The disk thresholds the reload settings currently name, for change
    /// detection at the next SIGHUP.
    disk_thresholds: (u64, u64),
    /// The in-pass latch for the leader term's engine sessions
    /// ([`Sessions`]); reset to open by every successful claim and leave.
    sessions: Sessions,
    /// The last pass read a watermark an open transaction held back
    /// (`watermark_status().held`): the wait after that pass is shortened.
    watermark_held: bool,
}

impl Fleet<'_> {
    /// Open the store if it is closed and ask for the lead on its session
    /// if this loop does not hold it ([`Session::claim`]); taking it builds
    /// the term's runtime ([`term::Recipe::build`]), its relay the one in
    /// force ([`reload`]). A change of role is said once.
    fn claim(&mut self) -> Result<(), ClaimError> {
        let session = std::mem::replace(&mut self.session, Session::Closed);
        let recipe = term::Recipe {
            flags: self.flags,
            root: self.workspace_root.as_deref(),
            home: self.home.clone(),
            prices: &self.prices,
            hk: Arc::clone(&self.hk),
            disk: self.disk_thresholds,
            interval: self.interval,
        };
        let relay = self.reloader.settings().relay.source();
        let claimed = session
            .claim(self.shard, open_store, |fence| recipe.build(fence, &relay))
            .map(|session| self.session = session);
        if claimed.is_err() {
            self.listener = None;
        } else {
            // A successful claim installs a fresh term (or keeps the leading
            // one): its engine and housekeeping connections are new or
            // untouched, so the in-pass session latch starts open.
            self.sessions = Sessions::Open;
        }
        self.said_role();
        claimed
    }

    /// The role, said to the journal and the manager when it changed since
    /// it was last said: a lead lost is said as soon as it is.
    fn said_role(&mut self) {
        let role = self.session.role();
        if role != self.told {
            match self.session.fence() {
                Some(fence) => eprintln!("spawn loop: {} (term {fence})", role.said()),
                None => eprintln!("spawn loop: {}", role.said()),
            }
            self.notify.tell(Notice::Ready(role.said()));
            self.told = role;
        }
    }

    /// A pass that does nothing: another loop leads this scope, or this
    /// one's promotion waits for its predecessor's Bridge to let the worker
    /// go. Nothing failed: both streaks end ([`Pace::stood_by`]).
    fn stand_by(&mut self) {
        self.listener = None;
        self.pause = self.pace.stood_by(self.interval);
    }

    /// Give the lead up (or close a standby's session): the runtime first,
    /// while the lock is still held, then the session and the lock with it
    /// ([`leader::Term`]). The schedule starts over, as at a start, for the
    /// next term's runtime.
    fn leave(&mut self) {
        self.session = Session::Closed;
        self.listener = None;
        self.schedule = Schedule::new();
        self.steps_at = None;
        self.sessions = Sessions::Open;
        self.watermark_held = false;
        self.said_role();
    }

    /// SIGHUP's turn, at the top of a pass where nothing is under way, a
    /// standby's pass too: the file read again and the settings swapped
    /// whole ([`reload`]), or kept; what moved is acted on at this pass (a
    /// stall bound's dispatcher, a threshold's host reading, a relay's
    /// running Bridge and its prepared starts). The line goes to the
    /// journal, and with the role to the manager.
    fn reload(&mut self) {
        self.notify.tell(Notice::Reloading);
        let check = |relay, lookup: crate::config_reload::Lookup<'_>| {
            crate::runtime::check_relay(relay, lookup).map(|(relay, lines)| {
                for line in &lines {
                    eprintln!("{line}");
                }
                relay
            })
        };
        let outcome = self
            .reloader
            .reload(&crate::config::process_env_for_config, &check);
        if let crate::config_reload::Outcome::Reloaded { keys, .. } = &outcome {
            let settings = self.reloader.settings();
            let bounds = !self.bounds.changed(&settings.bounds).is_empty();
            let disk = self.disk_thresholds != (settings.disk.low_gb, settings.disk.ok_gb);
            self.bounds = settings.bounds;
            self.disk_thresholds = (settings.disk.low_gb, settings.disk.ok_gb);
            self.schedule.reloaded(bounds);
            // The term's housekeeping thread applies the new thresholds at
            // its next pass (and cuts its wait short via the wake flag); a
            // reload while standing by leaves the pair pending for the next
            // term's first drain.
            if disk {
                self.hk.push_disk(settings.disk.low_gb, settings.disk.ok_gb);
            }
            // Re-apply the relay to the running term's Bridge ONLY when a
            // relay key actually moved. A disk-only or stall-bounds-only
            // reload leaves the term's Bridge relay — and the preflight
            // fallback it settled on at the term's start — untouched;
            // otherwise `Relay::apply` would push the cached boot/reload
            // relay (possibly `None` after a failed probe's fallback) over
            // a Bridge whose prepared starts were cleared against it.
            if relay_keys_moved(keys)
                && let Some(term) = self.session.runtime_mut()
            {
                settings.relay.apply(&mut term.engine.bridge);
            }
        }
        let line = outcome.line();
        eprintln!("spawn loop: {line}");
        self.notify
            .tell(Notice::Ready(&reload_status(&line, self.session.role())));
    }

    /// Pace the loop after a pass that had `errors` ([`Pace`]), and keep or
    /// give up what the pass leaves ([`Kept`]): a failure of the work keeps
    /// the term whole (its lock session, its Bridge and its worker); a
    /// newer leader's refusal gives the lead up and stands by; an outage
    /// gives it up and opens a new session next pass.
    fn paced(&mut self, errors: &[String]) -> Result<(), String> {
        match Kept::after(errors) {
            Kept::Superseded => {
                eprintln!("spawn loop: another loop leads this scope now; giving the lead up");
                self.leave();
                self.stand_by();
                Ok(())
            }
            kept => {
                self.pause = self.pace.after(errors, self.interval, &mut self.recovery)?;
                if kept == Kept::Reopen {
                    self.leave();
                }
                Ok(())
            }
        }
    }

    /// One pass: reload if SIGHUP asked, open the store if it was closed
    /// and ask for the lead on it — a loop that does not hold it does
    /// nothing else ([`Fleet::stand_by`]), and one that takes it builds its
    /// runtime then — read the watermark once, run the steps it names, and
    /// read the Bridge's screens and transcripts, which no append announces,
    /// so they are read every pass. A write a newer leader refused, or an
    /// outage, ends the pass's work where it is found. The pass's failures
    /// are [`Pace`]d: one that could only not reach the database never ends
    /// the loop.
    fn pass(&mut self) -> Result<(), String> {
        if self.reloading.swap(false, Ordering::SeqCst) {
            self.reload();
        }
        let now = now_ms();
        let mut laps = Laps::start();
        let mut lines: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        // What the Bridge measured (each end's kill and its wait), logged.
        let mut notes: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        match self.claim() {
            Ok(()) => {}
            Err(error) if error.ends_loop() => return Err(error.to_string()),
            Err(ClaimError::Build(why)) if why.contains(WORKER_HELD) => {
                eprintln!("spawn loop: runtime: {why}; asking for the lead again next pass");
                self.stand_by();
                return Ok(());
            }
            Err(error) => {
                Fleet::fail(&mut errors, "store", &error.to_string());
                return self.paced(&errors);
            }
        }
        let Some(open) = self.session.leading().cloned() else {
            self.stand_by();
            return Ok(());
        };
        // The pass's first statement on the leader's session: a session that
        // does not answer may have lost the lock with it, so nothing else
        // runs this pass, and the next one claims again on a new session.
        // `watermark_status` also says whether an open transaction holds the
        // watermark back, which shortens the wait after this pass.
        self.watermark_held = false;
        let watermark = match open.watermark_status() {
            Ok(status) => {
                self.watermark_held = status.held;
                status.watermark
            }
            Err(error) => {
                Fleet::fail(&mut errors, "watermark", &error.to_string());
                return self.paced(&errors);
            }
        };
        laps.lap("open+watermark");
        // A time the records named runs its step now, never behind the pass
        // interval; a change of the log may wait for that interval, so a
        // burst of appends inside one interval is one pass's work.
        let due =
            self.schedule.due(now) || self.steps_at.is_none_or(|at| at.elapsed() >= self.interval);
        self.bridge_work(
            &open,
            watermark,
            now,
            (&mut warnings, &mut notes),
            &mut errors,
        );
        laps.lap("bridge.work");
        if due && Kept::after(&errors) == Kept::Term {
            self.steps_at = Some(std::time::Instant::now());
            self.steps(&open, watermark, now, &mut lines, &mut errors, &mut laps);
        }
        // The screens and transcripts the Bridge reads are not announced by
        // an append: this is what keeps them on the pass interval, and what
        // keeps an engine's turn end seen as soon as it is written. A
        // session the Bridge's own step just lost is not polled this pass.
        if Kept::after(&errors) == Kept::Term && self.sessions == Sessions::Open {
            let polled = self
                .session
                .runtime_mut()
                .map(|term| term.engine.bridge.poll());
            match polled {
                Some(Ok(report)) => {
                    warnings.extend(report.warnings);
                    notes.extend(report.notes);
                }
                Some(Err(error)) => {
                    self.sessions = self.sessions.after(&error);
                    Fleet::fail(&mut errors, "bridge", &error.to_string());
                }
                None => {}
            }
            laps.lap("bridge.poll");
        }
        // The resolver, each pass, after the Bridge has read the screens: a
        // dialog the table answers gets its keys as commands of
        // `spawn-resolve`, which the Bridge presses at its next work. It
        // never fails a pass: an error is said and tried next pass.
        if Kept::after(&errors) == Kept::Term && self.resolver.runs() {
            let world = crate::resolve::Fleet {
                store: &open,
                host: &self.terminals,
            };
            match self.resolver.step(&world) {
                Ok(more) => lines.extend(more),
                Err(error) => lines.push(format!("resolve: {error}")),
            }
            laps.lap("resolve");
        }
        // A pass that held up the Bridge's claims and deliveries says where
        // its time went (over a remote database, each statement is a round
        // trip). The recording steps' time is accounted on their own thread.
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
        drop(open);
        self.paced(&errors)
    }

    /// The Bridge's reading of the log and its claims of the queue: a few
    /// reads, and the one step that turns a submitted command into work, so
    /// it runs whenever the watermark moved or its lease says so, never
    /// behind the pass interval the heavier steps keep to. The next due time
    /// comes from [`housekeeping::bridge_due`]'s table, which never spins on
    /// a lease already due that the round claimed nothing of.
    fn bridge_work(
        &mut self,
        open: &std::sync::Arc<PostgresStore>,
        watermark: i64,
        now: i64,
        (warnings, notes): (&mut Vec<String>, &mut Vec<String>),
        errors: &mut Vec<String>,
    ) {
        const MAX_WORK_ROUNDS: usize = 4;
        if !self.schedule.bridge.runs(watermark, now)
            || self.sessions == Sessions::Lost
            || self.session.runtime().is_none()
        {
            return;
        }
        let mut final_due = None;
        for round in 0..MAX_WORK_ROUNDS {
            let worked = self
                .session
                .runtime_mut()
                .map(|term| term.engine.bridge.work());
            let Some(worked) = worked else {
                return;
            };
            let (report, more) = match worked {
                Ok(worked) => worked,
                Err(error) => {
                    self.sessions = self.sessions.after(&error);
                    Fleet::fail(errors, "bridge", &error.to_string());
                    return;
                }
            };
            warnings.extend(report.warnings);
            notes.extend(report.notes);
            let lease = match open.next_lease_ms() {
                Ok(due) => Lease::Read(due),
                Err(error) => {
                    Fleet::fail(errors, "bridge", &error.to_string());
                    Lease::Unread
                }
            };
            let at = now_ms();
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
            let due_now = matches!(lease, Lease::Read(Some(due_ms)) if due_ms <= at);
            let ready_now = more && report.commands > 0 && due_now;
            if !ready_now || round + 1 == MAX_WORK_ROUNDS {
                break;
            }
        }
        self.schedule.bridge.ran(watermark, final_due);
    }

    /// The steps whose input is the store besides the Bridge's own reads:
    /// the Observer's judgements, the disk watch, the recovery, the
    /// dispatcher and the liveness rule. Each runs when the watermark moved
    /// or its own time came, and records both. The recording-only steps
    /// (storage samples, grading, cost fold, alerts) run on the term's
    /// [`housekeeping`] thread.
    fn steps(
        &mut self,
        open: &std::sync::Arc<PostgresStore>,
        watermark: i64,
        now: i64,
        lines: &mut Vec<String>,
        errors: &mut Vec<String>,
        laps: &mut Laps,
    ) {
        if self.schedule.observer.runs(watermark, now)
            && self.sessions == Sessions::Open
            && let Some(runtime) = self.session.runtime_mut()
        {
            match runtime.engine.observer.tick() {
                Ok(_) => self
                    .schedule
                    .observer
                    .ran(watermark, runtime.engine.observer.next_due_ms()),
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
        // The recovery first of the rules that revive an agent: it records
        // every interruption once, with its cause and its evidence, and
        // takes the one way back that cause has. The dispatcher's
        // one-resume rule and the liveness rule's revival give way to what
        // it has recorded (docs/fleet-architecture.md §3.1).
        self.recovery_step(open, watermark, now, lines, errors);
        laps.lap("recovery");
        if self.dispatching && self.schedule.dispatch.runs(watermark, now) {
            match dispatch::step(
                open,
                self.supervised,
                &self.spawn,
                self.workspace_root.as_deref(),
                &self.disk,
                &self.bounds,
                self.waits,
            ) {
                Ok((more, due)) => {
                    lines.extend(more);
                    self.schedule.dispatch.ran(watermark, due);
                }
                Err(error) => Fleet::fail(errors, "dispatch", &error),
            }
            laps.lap("dispatch");
        }
        // Under the disk floor no resident is revived (a new execution); the
        // supervisor still is, to act on the warning.
        if !self.disk.below_floor() && self.schedule.residents.runs(watermark, now) {
            match supervise::keep_residents(open) {
                Ok((more, due)) => {
                    lines.extend(more);
                    self.schedule.residents.ran(watermark, due);
                }
                Err(error) => Fleet::fail(errors, "residents", &error),
            }
            laps.lap("residents");
        }
        if self.supervised && self.schedule.alive.runs(watermark, now) {
            match supervise::keep_alive(open) {
                Ok((line, due)) => {
                    lines.extend(line);
                    self.schedule.alive.ran(watermark, due);
                }
                Err(error) => Fleet::fail(errors, "supervise", &error),
            }
            laps.lap("supervise");
        }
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
    ) {
        // The recovery reads a few kinds of record, not every event: a pass
        // whose watermark moved on a screen or a delivery asks once, cheaply,
        // and skips every session's facts when none of them is here. An open
        // wait's probe, and an outage the failed passes left, force it
        // regardless.
        let pending_outage = self.recovery.outage_pending();
        if !self.schedule.recovery.runs(watermark, now) && !pending_outage {
            return;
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
                    let world = crate::recover::World {
                        store: open,
                        work: &work,
                        terminals: &self.terminals,
                        monitor: &self.disk,
                        root: self.workspace_root.as_deref(),
                        config: &self.config,
                        now_ms: now,
                        spawn: &self.spawn,
                    };
                    match crate::recover::step(&mut self.recovery, &world) {
                        Ok(more) => {
                            lines.extend(more);
                            // An open wait is re-read every probe (the
                            // credentials file, the free space, a retry's
                            // due time: [`crate::recover::Config::probe`]);
                            // with none, the step runs again when the log
                            // moves, never before — an idle pass then costs
                            // the watermark read alone.
                            let due = self.recovery.next_due(self.config.probe, now);
                            self.schedule.recovery.ran(watermark, due);
                        }
                        Err(error) => Fleet::fail(errors, "recover", &error),
                    }
                }
                Err(error) => Fleet::fail(errors, "recover", &error),
            }
        } else if self.schedule.recovery.runs(watermark, now) {
            // Nothing the recovery reads moved: it acts on the watermark
            // this pass and keeps the probe time an open wait already had.
            self.schedule.recovery.advance(watermark);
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
        if self.session.role() != Role::Leader {
            // A standby (or a loop whose session closed) listens to nothing
            // (the leader's appends are not its work) and asks for the lead
            // again after the pause its last pass set.
            return pause_unless_stopped(self.pause, stopping);
        }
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
        // A watermark an open transaction held back is read soon after that
        // transaction commits: never wait the whole interval for it.
        let pause = held_wait(pause, self.watermark_held);
        // A notification on the log ends the wait at once: a hint that the
        // watermark moved, never the record that it did. Without a listener
        // the wait is the interval, and the watermark is still read every
        // pass.
        if self.listener.is_none()
            && let Some(open) = self.session.leading()
        {
            match open.listen() {
                Ok(listener) => self.listener = Some(listener),
                Err(error) => {
                    eprintln!("spawn loop: listen: {error}; the watermark alone wakes it");
                }
            }
        }
        let bridge = if self.sessions == Sessions::Open {
            self.session.runtime().map(|runtime| &runtime.engine.bridge)
        } else {
            None
        };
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

/// Process-wide signal handlers share delivery: the unit tests that raise
/// a real signal in this process (here and in `spawn integrate`'s) hold
/// this, so parallel test threads do not race each other's flags.
#[cfg(test)]
pub(crate) static SIGNAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use spawn_core::bridge::{Bridge, BridgeConfig};
    use spawn_core::memory::MemoryStore;
    use spawn_core::port::{FileWatch, WatchError};
    use spawn_core::time::SystemClock;
    use spawn_postgres::PostgresStore;

    use super::{
        Fleet, Kept, MAX_FAILURES, MAX_OUTAGE_INTERVALS, Notify, Pace, Role, SIGNAL_TEST_LOCK,
        Schedule, Sessions, Step, Waited, backoff, now_ms, pause_unless_stopped, relay_keys_moved,
        reload_on_signal, reload_status, say_reload_ready, stop_on_signal, tick_bridge,
        wait_unless_stopped,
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

    /// A schedule whose six pass steps have all run on `watermark` and wait
    /// for no clock, for the cases that set one of them. The recording-only
    /// steps (cost/alerts/…) live on the housekeeping thread.
    fn settled(watermark: i64) -> Schedule {
        let mut schedule = Schedule::new();
        for step in [
            &mut schedule.bridge,
            &mut schedule.observer,
            &mut schedule.recovery,
            &mut schedule.dispatch,
            &mut schedule.residents,
            &mut schedule.alive,
        ] {
            step.ran(watermark, None);
        }
        schedule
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

    /// `systemctl reload` (SIGHUP) sets the reload flag the next pass reads at
    /// its top, and neither ends the process nor stops the loop.
    #[test]
    fn sighup_asks_a_reload_and_neither_ends_the_process_nor_stops_the_loop() {
        let _guard = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stop = stop_on_signal().expect("stop handlers");
        let reload = reload_on_signal().expect("the reload handler");
        signal_hook::low_level::raise(signal_hook::consts::SIGHUP).expect("raise SIGHUP");
        let started = Instant::now();
        while !reload.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            reload.swap(false, Ordering::SeqCst),
            "the next pass reloads"
        );
        assert!(
            !pause_unless_stopped(Duration::from_millis(10), &stop),
            "a reload is no stop"
        );
    }

    /// Only a reload whose changed keys name a relay key may re-apply the
    /// cached relay to the running term's Bridge (P1-1D): disk and
    /// stall-bounds reloads leave it untouched.
    #[test]
    fn relay_apply_is_gated_on_a_relay_key_moving() {
        assert!(!relay_keys_moved(&[]));
        assert!(!relay_keys_moved(&["SPAWN_ALERT_DISK_LOW_GB"]));
        assert!(!relay_keys_moved(&[
            "SPAWN_STALL_GATE_SECS",
            "SPAWN_ALERT_DISK_OK_GB"
        ]));
        assert!(relay_keys_moved(&["SPAWN_MODEL_RELAY"]));
        assert!(relay_keys_moved(&[
            "SPAWN_STALL_GATE_SECS",
            "SPAWN_CHEAP_MODEL"
        ]));
        assert!(relay_keys_moved(&["SPAWN_OPUS_MODEL"]));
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
                    action: spawn_core::command::CommandAction::Stop,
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
            pace.after(&dark, interval, &mut recovery)
                .expect("an outage never ends the loop");
        }
        assert_eq!(pace.failures, 0, "no outage pass counts as a failure");
        let paused = pace
            .after(&dark, interval, &mut recovery)
            .expect("still an outage");
        assert_eq!(
            paused,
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

    /// A pass that stood by (another loop holds the leader lock) counts
    /// toward nothing: however long the leader lives, the standby never
    /// reaches [`MAX_FAILURES`], waits one interval between tries, and a
    /// streak of failures before it ends with it.
    #[test]
    fn standing_by_never_counts_toward_the_exit_and_ends_a_failure_streak() {
        let interval = Duration::from_millis(100);
        let other = vec!["storage backend failure: permission denied".to_string()];
        let mut pace = Pace::default();
        let mut recovery = crate::recover::Recovery::new();
        for _ in 1..MAX_FAILURES {
            pace.after(&other, interval, &mut recovery)
                .expect("under the bound");
        }
        assert_eq!(pace.failures, MAX_FAILURES - 1);
        for _ in 0..(MAX_FAILURES * 30) {
            assert_eq!(pace.stood_by(interval), interval, "one interval per try");
        }
        assert_eq!(pace.failures, 0, "a standby's waits are no failures");
        assert_eq!(pace.outages, 0);
        pace.after(&other, interval, &mut recovery)
            .expect("one failure after leading again is the first of a new streak");
        assert_eq!(pace.failures, 1);
    }

    #[test]
    fn a_failure_of_the_work_keeps_the_term_and_only_a_refusal_or_an_outage_gives_it_up() {
        assert_eq!(Kept::after(&[]), Kept::Term);
        assert_eq!(
            Kept::after(&["dispatch: a delivery could not be written".to_string()]),
            Kept::Term,
            "an ordinary failure keeps the lock session, the Bridge and its worker"
        );
        let refused = spawn_core::port::StoreError::Fenced("loop scope 1:0/1 is at epoch 3".into());
        assert_eq!(
            Kept::after(&["dispatch: x".to_string(), refused.to_string()]),
            Kept::Superseded,
            "a newer leader's refusal gives the lead up"
        );
        let outage = spawn_core::port::StoreError::Unreachable("connection closed".into());
        assert_eq!(Kept::after(&[outage.to_string()]), Kept::Reopen);
    }

    #[test]
    fn a_reload_makes_the_dispatcher_due_when_its_bounds_moved() {
        let watermark = 7;
        let now = 1_000;
        for bounds in [false, true] {
            let mut schedule = settled(watermark);
            schedule.reloaded(bounds);
            assert_eq!(schedule.dispatch.runs(watermark, now), bounds, "dispatch");
            assert!(!schedule.observer.runs(watermark, now), "observer");
            assert!(!schedule.recovery.runs(watermark, now), "recovery");
            assert!(!schedule.residents.runs(watermark, now), "residents");
            assert!(!schedule.alive.runs(watermark, now), "alive");
            assert_eq!(
                schedule.earliest(),
                if bounds { Some(0) } else { None },
                "only the moved bounds arm a clock"
            );
        }
    }

    /// A SIGHUP that moves the disk thresholds pushes the pair into the
    /// term's housekeeping handle: its next pass applies them to its monitor
    /// and makes the alerts step due. The fleet's own threshold tuple is the
    /// change detector; the handle is the cross-thread delivery.
    #[test]
    fn a_disk_reload_pushes_thresholds_into_the_housekeeping_step() {
        let hk = super::housekeeping::HkReload::new();
        let (mut alerting, _warnings) = crate::alerts::Monitor::from_env();
        let mut alerts = Step::new();
        alerts.ran(7, None);
        assert!(!alerts.runs(7, 1_000), "a settled alerts step is not due");

        hk.push_disk(11, 22);
        hk.drain_disk(&mut alerting, &mut alerts);
        assert_eq!(alerting.disk_thresholds(), (11, 22));
        assert!(
            alerts.runs(7, 1_000),
            "the moved thresholds make alerts due at once"
        );

        // A drain with no pending change leaves the step's planned clock.
        alerts.ran(7, Some(60_000));
        hk.drain_disk(&mut alerting, &mut alerts);
        assert_eq!(alerting.disk_thresholds(), (11, 22), "the pair stays");
        assert!(
            !alerts.runs(7, 1_000),
            "an empty drain does not wipe the clock"
        );
    }

    #[test]
    fn the_reload_ready_file_names_this_process_whole() {
        let dir = crate::storage::tests::scratch("reload-ready");
        let file = dir.join("spawn-loop.reload-ready");
        std::fs::write(&file, "1\n").expect("a stale file from an earlier process");
        say_reload_ready(Some(&file));
        assert_eq!(
            std::fs::read_to_string(&file).expect("the file"),
            format!("{}\n", std::process::id())
        );
        let left: Vec<_> = std::fs::read_dir(&dir)
            .expect("the directory")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(left.len(), 1, "no staged file left: {left:?}");
        say_reload_ready(None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_reload_status_keeps_the_role_the_loop_holds() {
        let line = "config.reloaded generation=2 keys=SPAWN_STALL_GATE_SECS";
        for role in [Role::Closed, Role::Standby, Role::Leader] {
            let status = reload_status(line, role);
            assert!(status.starts_with(line), "{status}");
            assert!(status.ends_with(role.said()), "{status}");
        }
        assert_ne!(
            reload_status(line, Role::Standby),
            reload_status(line, Role::Leader)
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

    /// A loop fleet over `engine` as `resident_loop` builds the term, with the
    /// default settings, workspace root `root`, no dispatching and no signal
    /// wiring; the leader session is installed over the SAME store the engine
    /// uses, so the lost-session test kills exactly the runtime's backend.
    /// The term's housekeeping and collector threads are inert: these tests
    /// drive `bridge_work`/`wait` directly.
    fn fleet_over<'a>(
        flags: &'a crate::Flags,
        engine: crate::runtime::Runtime,
        root: &std::path::Path,
        store: Arc<PostgresStore>,
    ) -> Fleet<'a> {
        let (bounds, _) = super::dispatch::Bounds::from_env();
        let (waits, _) = crate::deliver::Waits::from_env();
        let (approve, _) = crate::resolve::Mode::from_env();
        Fleet {
            flags,
            session: super::leader::leader_for_test(super::term::Runtime::inert(engine), store),
            shard: crate::runtime::bridge_shard().expect("default shard"),
            home: None,
            listener: None,
            schedule: Schedule::new(),
            supervised: false,
            dispatching: false,
            spawn: "spawn".to_string(),
            workspace_root: Some(root.to_path_buf()),
            disk: super::disk::Monitor::new(Some(root)),
            terminals: crate::config::terminal_host().expect("terminals"),
            config: crate::recover::Config::from_env().expect("recover config"),
            recovery: crate::recover::Recovery::new(),
            pace: Pace::default(),
            pause: crate::config::loop_interval(),
            bounds,
            waits,
            prices: crate::cost::Prices::parse("{}").expect("no prices"),
            interval: crate::config::loop_interval(),
            steps_at: None,
            reloading: Arc::new(AtomicBool::new(false)),
            reloader: super::reload::Reloader::new(
                None,
                super::reload::Settings::boot(
                    bounds,
                    super::reload::Disk {
                        low_gb: 0,
                        ok_gb: 0,
                    },
                    &crate::config::env_value,
                ),
            ),
            notify: Notify::new(crate::config::notify_socket().as_deref()),
            told: Role::Closed,
            hk: super::housekeeping::HkReload::new(),
            disk_thresholds: (0, 0),
            sessions: Sessions::Open,
            watermark_held: false,
            resolver: crate::resolve::Resolver::new(approve),
        }
    }

    /// Review R1 of PR #356, integrated into the PR #333 term FSM: a Bridge
    /// step that could not reach the database marks the term's sessions lost
    /// at once, not at the end of the pass — another session may own the
    /// worker by now, so the same pass neither polls the Bridge's screens nor
    /// waits on its files, and the next claim installs a fresh term.
    #[test]
    fn a_bridge_step_that_cannot_reach_the_database_loses_the_sessions_at_once() {
        let flags = crate::Flags::parse(&[]).expect("flags");
        let schema = spawn_postgres::testing::TestSchema::new("loop_lost");
        let store = Arc::new(schema.store());
        let memory = Arc::new(MemoryStore::new("spawn", Arc::new(SystemClock)));
        let mut config = BridgeConfig::new("spawn-loop-lost");
        config.recover_worker_leases = true;
        let bridge = Bridge::new(store.clone(), store.clone(), memory.clone(), memory, config);
        let observer = spawn_core::observe::Observer::new(store.clone());
        let runtime = crate::runtime::Runtime::recovered(bridge, observer).expect("the start");
        let root = std::env::temp_dir().join(format!("spawn-loop-lost-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("root");
        let mut fleet = fleet_over(&flags, runtime, &root, store.clone());

        // The database ends the runtime's session: the test store's backend
        // carries the schema name as its application_name.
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
            0,
            now_ms(),
            (&mut warnings, &mut notes),
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|error| spawn_core::port::is_unreachable(error)),
            "{errors:?}"
        );
        assert_eq!(fleet.sessions, Sessions::Lost);
        std::fs::remove_dir_all(&root).expect("remove the root");
    }

    /// Review H1 of PR #391, integrated into the PR #333 pass: a cost fold
    /// held open (a real `spawn_cost_record`) holds the committed watermark
    /// back, fail-closed, and the pass says so (`watermark_status().held`);
    /// the wait after it is shortened to the held bound, and once the fold
    /// commits the command submitted meanwhile is read and claimed by
    /// `Bridge::work`.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_command_is_claimed_soon_after_a_cost_fold_commits() {
        use spawn_core::command::{CommandAction, Submission};
        use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, Source};
        use spawn_core::id::{
            AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId, WorkspaceId,
        };
        use spawn_core::port::{CommandQueue, EventLog};

        let flags = crate::Flags::parse(&[]).expect("flags");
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
        let runtime = crate::runtime::Runtime::recovered(bridge, observer).expect("the start");
        let root = std::env::temp_dir().join(format!("spawn-loop-claim-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("root");
        let mut fleet = fleet_over(&flags, runtime, &root, store.clone());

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
                    at_ms: now_ms(),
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
            before,
            now_ms(),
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
            status.watermark,
            now_ms(),
            (&mut warnings, &mut notes),
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(pending(&mut watch), 0, "claimed once the fold committed");
        std::fs::remove_dir_all(&root).expect("remove the root");
    }
}
