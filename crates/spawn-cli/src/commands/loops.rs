//! `tick` and `loop`: one pass, and the resident loop.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use spawn_postgres::PostgresStore;

use crate::Flags;
use crate::config::{
    env_value, loop_interval, open_store, spawn_program, supervised, workspace_root,
};
use crate::runtime::{runtime, tick_runtime};
use crate::{alerts, cost, disk, dispatch, supervise};

const NODE_AUTO_UNDEGRADE_EVERY: Duration = Duration::from_secs(30);
const MAX_BACKOFF_INTERVALS: u32 = 30;
const MAX_OUTAGE_INTERVALS: u32 = 4;
const TICK_ENDS_LIMIT: Duration = Duration::from_secs(12);
const TICK_STARTS_LIMIT: Duration = Duration::from_secs(45);
const MAX_FAILURES: u32 = 10;
const WATERMARK_HELD_WAIT: Duration = Duration::from_millis(100);
const SLOW_PASS: Duration = Duration::from_secs(5);
const DRAIN: Duration = Duration::from_secs(10);
const COST_RETRY_MS: i64 = 30_000;
const BUDGET_RECONCILE_EVERY_MS: i64 = 60_000;
const DISABLED_STEP_RETRY_MS: i64 = 1_000;

pub(crate) const TICK_USAGE: &str = "usage: spawn tick [--repo <bare repo>] [--root <workspace root>] [--judge-url <url>]\n      \
                                     (one Bridge and Observer pass; --repo or SPAWN_GIT_REPO,\n       \
                                     --root or SPAWN_WORKSPACE_ROOT)";

pub(crate) const LOOP_USAGE: &str = "usage: spawn loop [--no-local-bridge | --bridge-only] [--repo <bare repo>] [--root <workspace root>] [--judge-url <url>]\n      \
                                     (--no-local-bridge or SPAWN_LOCAL_BRIDGE=0: control plane only, no local terminals;\n       \
                                      --bridge-only or SPAWN_CONTROL_PLANE=0: local Bridge + Observer only, no dispatch/housekeeping;\n       \
                                      the fleet until SIGTERM, SIGINT, or main-PID SIGUSR1 epoch drain: Bridge, Observer,\n       \
                                      dispatcher and, with SPAWN_SUPERVISOR=1, the supervisor's liveness rule;\n       \
                                      send SIGUSR1 only to $MAINPID / --kill-whom=main, never --kill-whom=all)";

fn backoff(interval: Duration, failures: u32) -> Duration {
    interval.saturating_mul(failures.clamp(1, MAX_BACKOFF_INTERVALS))
}

use crate::verify::now_ms;

fn tick_bridge(
    bridge: &mut spawn_core::bridge::Bridge,
) -> Result<spawn_core::bridge::TickReport, String> {
    let mut report = bridge.tick().map_err(|e| e.to_string())?;
    let mut seen: BTreeSet<spawn_core::id::CommandId> =
        report.command_ids.iter().copied().collect();
    let start = Instant::now();
    let mut had_start = bridge.starts_pending();
    while (bridge.ends_pending() || bridge.starts_pending())
        && start.elapsed()
            < if had_start {
                TICK_STARTS_LIMIT
            } else {
                TICK_ENDS_LIMIT
            }
    {
        std::thread::sleep(Duration::from_millis(25));
        let more = bridge.tick().map_err(|e| e.to_string())?;
        seen.extend(more.command_ids.iter().copied());
        had_start |= bridge.starts_pending();
        report.warnings.extend(more.warnings);
        report.notes.extend(more.notes);
    }
    report.commands = seen.len();
    report.command_ids = seen.into_iter().collect();
    Ok(report)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopRole {
    /// Both local Bridge/Observer and control-plane dispatch/housekeeping.
    Combined {},
    /// Control plane only (`--no-local-bridge` / `SPAWN_LOCAL_BRIDGE=0`): no
    /// local Bridge, Observer, terminal host, or worker-shard lock.
    ControlPlaneOnly {},
    /// Local Bridge/Observer only (`--bridge-only` / `SPAWN_CONTROL_PLANE=0`):
    /// owns local Herdr terminals and bridge shard, skips dispatch/recovery/
    /// alerts/cost/housekeeping so a remote control-plane loop owns them.
    BridgeOnly {},
}

impl LoopRole {
    fn parse(
        flags: &Flags,
        local_bridge: Option<&str>,
        control_plane: Option<&str>,
    ) -> Result<Self, String> {
        let no_bridge = flags.switch("no-local-bridge") || local_bridge == Some("0");
        let bridge_only = flags.switch("bridge-only") || control_plane == Some("0");
        match (no_bridge, bridge_only) {
            (true, true) => Err(
                "cannot combine --no-local-bridge / SPAWN_LOCAL_BRIDGE=0 with \
                 --bridge-only / SPAWN_CONTROL_PLANE=0"
                    .into(),
            ),
            (true, false) => Ok(Self::ControlPlaneOnly {}),
            (false, true) => Ok(Self::BridgeOnly {}),
            (false, false) => Ok(Self::Combined {}),
        }
    }

    const fn has_local_bridge(self) -> bool {
        !matches!(self, Self::ControlPlaneOnly {})
    }

    const fn has_control_plane(self) -> bool {
        !matches!(self, Self::BridgeOnly {})
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeQueue {
    Empty {},
    Pending {},
}

enum LocalHost {
    ControlPlane {},
    Local {
        runtime: Box<crate::runtime::Runtime>,
        terminals: spawn_host::LocalTerminalHost,
    },
}

impl LocalHost {
    fn open(flags: &Flags, role: LoopRole) -> Result<Self, String> {
        if role.has_local_bridge() {
            Ok(Self::Local {
                runtime: Box::new(runtime(flags)?),
                terminals: crate::config::terminal_host()?,
            })
        } else {
            Ok(Self::ControlPlane {})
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
        cost::archive::start(root, prices);
        crate::serve::capabilities::start();
        Ok(())
    }
}

mod remote {
    use spawn_core::id::{TerminalName, WorkspaceId};
    use spawn_core::port::{Launch, TerminalError, TerminalHost};

    pub(super) struct Unavailable;

    fn err<T>() -> Result<T, TerminalError> {
        Err(TerminalError(
            "no local terminal on the control plane".into(),
        ))
    }

    macro_rules! stub_terminal {
        ($($fn:ident($($arg:ty),*) -> $ret:ty;)*) => {
            impl TerminalHost for Unavailable {
                $(fn $fn(&self, $(_: $arg),*) -> Result<$ret, TerminalError> { err() })*
            }
        };
    }

    stub_terminal! {
        start(&Launch) -> ();
        stage_text(&TerminalName, &WorkspaceId, &str) -> ();
        submit_staged(&TerminalName, &WorkspaceId) -> ();
        send_keys(&TerminalName, &WorkspaceId, &[&str]) -> ();
        is_alive(&TerminalName, &WorkspaceId) -> bool;
        capture_tail(&TerminalName, &WorkspaceId, usize) -> String;
        read_from(&WorkspaceId, &str, u64) -> Option<Vec<u8>>;
        write_new(&WorkspaceId, &str, &[u8]) -> bool;
        terminate(&TerminalName, &WorkspaceId) -> ();
    }
}

pub(crate) fn tick(flags: &Flags) -> Result<i32, String> {
    let crate::runtime::Runtime {
        mut bridge,
        mut observer,
        ..
    } = tick_runtime(flags)?;
    let report = tick_bridge(&mut bridge)?;
    for w in &report.warnings {
        eprintln!("spawn tick warning: {w}");
    }
    for n in &report.notes {
        eprintln!("spawn tick: {n}");
    }
    let observations = observer.tick().map_err(|e| e.to_string())?;
    println!(
        "commands={} observations={} sessions={}",
        report.commands,
        observations,
        bridge.session_count()
    );
    Ok(0)
}

fn stop_on_signal() -> Result<Arc<AtomicBool>, String> {
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGUSR1,
    ] {
        signal_hook::flag::register(sig, Arc::clone(&stop))
            .map_err(|e| format!("handle signal {sig}: {e}"))?;
    }
    Ok(stop)
}

fn pause_unless_stopped(pause: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + pause;
    while !stop.load(Ordering::SeqCst) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
    true
}

enum Waited {
    TimedOut,
    Notified,
    FilesChanged,
    Stopped,
    Lost,
}

fn wait_unless_stopped(
    mut listener: Option<&mut spawn_postgres::Listener>,
    bridge: Option<&spawn_core::bridge::Bridge>,
    pause: Duration,
    stop: &AtomicBool,
) -> Waited {
    let deadline = Instant::now() + pause;
    let mut watch_files = bridge.is_some();
    loop {
        if stop.load(Ordering::SeqCst) {
            return Waited::Stopped;
        }
        if let Some(l) = listener.as_deref_mut() {
            match l.wait(Duration::ZERO) {
                Ok(1..) => return Waited::Notified,
                Ok(0) => {}
                Err(_) => return Waited::Lost,
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Waited::TimedOut;
        }
        if watch_files && let Some(bridge) = bridge {
            match bridge.wait_for_change(remaining.min(Duration::from_millis(25))) {
                Ok(Some(true)) => return Waited::FilesChanged,
                // No file change within the slice: fall through to the real blocking wait
                // instead of spinning here at ~40 Hz.
                Ok(Some(false)) => {}
                Ok(None) => watch_files = false,
                Err(error) => {
                    eprintln!("spawn loop warning: {error}; file wakeup disabled for this wait");
                    watch_files = false;
                }
            }
        }
        match listener.as_deref_mut() {
            Some(l) => match l.wait(remaining) {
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

#[derive(Debug, Default)]
struct Step {
    mark: Option<i64>,
    due: Option<i64>,
}

impl Step {
    fn new() -> Self {
        Self {
            mark: None,
            due: Some(0),
        }
    }

    fn runs(&self, watermark: i64, now_ms: i64) -> bool {
        self.mark != Some(watermark) || self.clock_due(now_ms)
    }

    fn ran(&mut self, watermark: i64, due: Option<i64>) {
        self.mark = Some(watermark);
        self.due = due;
    }

    fn mark(&self) -> Option<i64> {
        self.mark
    }

    fn advance(&mut self, watermark: i64) {
        self.mark = Some(watermark);
    }

    fn clock_due(&self, now_ms: i64) -> bool {
        self.due.is_some_and(|due| due <= now_ms)
    }
}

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
            LoopRole::Combined {},
            LoopDispatch::Enabled,
            LoopSupervision::Supervised,
        )
    }

    fn for_fleet(
        role: LoopRole,
        dispatch_mode: LoopDispatch,
        supervision: LoopSupervision,
    ) -> Self {
        let active = |on| if on { Step::new() } else { Step::default() };
        let local = role.has_local_bridge();
        let control = role.has_control_plane();
        let disp = control && dispatch_mode == LoopDispatch::Enabled;
        Self {
            bridge: active(local),
            observer: active(local),
            recovery: active(control),
            dispatch: active(disp),
            automations: active(disp),
            residents: active(control),
            alive: active(control && supervision == LoopSupervision::Supervised),
        }
    }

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

    fn due(&self, now_ms: i64) -> bool {
        self.steps().into_iter().any(|s| s.clock_due(now_ms))
    }

    fn earliest(&self) -> Option<i64> {
        self.steps().into_iter().filter_map(|s| s.due).min()
    }
}

#[derive(Default)]
struct Pace {
    failures: u32,
    outages: u32,
}

struct Paused {
    wait: Duration,
    unreachable: bool,
}

impl Pace {
    fn after(
        &mut self,
        errors: &[String],
        interval: Duration,
        recovery: &mut crate::recover::Recovery,
    ) -> Result<Paused, String> {
        let unreachable = errors.iter().find(|e| spawn_core::port::is_unreachable(e));
        if let Some(error) = unreachable {
            recovery.failed(now_ms(), error);
        }
        let wait = if errors.is_empty() {
            self.failures = 0;
            self.outages = 0;
            backoff(interval, 0)
        } else if crate::recover::counts_as_failure(errors) {
            self.failures = self.failures.saturating_add(1);
            self.outages = 0;
            if self.failures >= MAX_FAILURES {
                return Err(format!("{} failed passes in a row; exiting", self.failures));
            }
            backoff(interval, self.failures)
        } else {
            self.outages = self.outages.saturating_add(1);
            backoff(interval, self.outages.min(MAX_OUTAGE_INTERVALS))
        };
        Ok(Paused {
            wait,
            unreachable: unreachable.is_some(),
        })
    }
}

pub(crate) fn resident_loop(flags: &Flags) -> Result<i32, String> {
    let role = LoopRole::parse(
        flags,
        env_value("SPAWN_LOCAL_BRIDGE").as_deref(),
        env_value("SPAWN_CONTROL_PLANE").as_deref(),
    )?;
    let config = crate::recover::Config::from_env()?;
    let _ = crate::envelope::EnvelopeSettings::from_lookup(&env_value)?;
    let stopping = stop_on_signal()?;
    let (bounds, mut warnings) = dispatch::Bounds::from_env();
    let (waits, m) = crate::deliver::Waits::from_env();
    warnings.extend(m);
    let (alerting, m) = alerts::Monitor::from_env();
    warnings.extend(m);
    let (self_heal, m) = alerts::self_heal::SelfHealer::from_env();
    warnings.extend(m);
    let (core_lines, m) = crate::core_lines_sample::Sampler::from_env();
    warnings.extend(m);
    let (grading, m) = crate::grading::Upkeep::from_env();
    warnings.extend(m);
    let (approve, m) = crate::resolve::Mode::from_env();
    warnings.extend(m);
    let prices = cost::Prices::from_env()?;
    for w in &warnings {
        eprintln!("spawn loop warning: {w}");
    }
    let root = workspace_root(flags).map(std::path::PathBuf::from);
    let interval = loop_interval();
    let host = LocalHost::open(flags, role)?;
    if role.has_local_bridge() {
        LocalHost::start_local_services(root.as_deref(), &prices)?;
    }
    let housekeeping = role.has_control_plane().then(|| Housekeeping {
        storage: crate::storage::Sampler::new(root.as_deref()),
        storage_bytes: crate::storage_bytes::Sampler::default(),
        core_lines,
        grading,
        alerting,
        self_heal,
        prices,
        workspace_root: root.clone(),
        backfill: StartupBackfill::Pending {},
        cost: Step::new(),
        budget: Step::new(),
        alerts: Step::new(),
        interval,
    });
    let supervision = if supervised() {
        LoopSupervision::Supervised
    } else {
        LoopSupervision::Unsupervised
    };
    let dispatch_mode = if env_value("SPAWN_DISPATCH").is_none_or(|v| v != "0") {
        LoopDispatch::Enabled
    } else {
        LoopDispatch::Disabled
    };
    let mut fleet = Fleet::new(
        (role, host),
        supervision,
        dispatch_mode,
        spawn_program(),
        root,
        config,
        (bounds, waits, interval, approve),
    );
    let mut housekeeping = housekeeping.map(Housekeeping::start).transpose()?;
    loop {
        fleet.pass()?;
        if fleet.wait(&stopping) {
            if let Some(running) = &mut housekeeping {
                let _ = running.stop_within(DRAIN);
            }
            eprintln!("spawn loop: stopping; pending pushes are made first");
            return Ok(0);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sessions {
    Open,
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

struct Fleet {
    role: LoopRole,
    host: LocalHost,
    sessions: Sessions,
    store: Option<Arc<PostgresStore>>,
    listener: Option<spawn_postgres::Listener>,
    schedule: Schedule,
    supervision: LoopSupervision,
    dispatch_mode: LoopDispatch,
    spawn: String,
    workspace_root: Option<std::path::PathBuf>,
    disk: disk::Monitor,
    config: crate::recover::Config,
    recovery: crate::recover::Recovery,
    pace: Pace,
    pause: Duration,
    bounds: dispatch::Bounds,
    waits: crate::deliver::Waits,
    interval: Duration,
    resolver: crate::resolve::Resolver,
    steps_at: Option<Instant>,
    watermark_held: bool,
    main_poll_at: Option<Instant>,
    main_poll_cache: crate::dispatch::digest::MainPollCache,
    node_undegrade_at: Option<Instant>,
    dead_letter_mark: Option<i64>,
}

fn run_step<I: IntoIterator<Item = String>>(
    step: &mut Step,
    enabled: bool,
    (wm, now): (i64, i64),
    label: &'static str,
    (lines, errors, laps): (&mut Vec<String>, &mut Vec<String>, &mut Laps),
    f: impl FnOnce() -> Result<(I, Option<i64>), String>,
) {
    if !enabled {
        step.ran(wm, Some(now.saturating_add(DISABLED_STEP_RETRY_MS)));
        return;
    }
    if !step.runs(wm, now) {
        return;
    }
    match f() {
        Ok((more, due)) => {
            lines.extend(more);
            step.ran(wm, due);
        }
        Err(error) => Fleet::fail(errors, label, &error),
    }
    laps.lap(label);
}

impl Fleet {
    fn new(
        (role, host): (LoopRole, LocalHost),
        supervision: LoopSupervision,
        dispatch_mode: LoopDispatch,
        spawn: String,
        workspace_root: Option<std::path::PathBuf>,
        config: crate::recover::Config,
        (bounds, waits, interval, approve): (
            dispatch::Bounds,
            crate::deliver::Waits,
            Duration,
            crate::resolve::Mode,
        ),
    ) -> Self {
        Self {
            schedule: Schedule::for_fleet(role, dispatch_mode, supervision),
            role,
            host,
            sessions: Sessions::Open,
            store: None,
            listener: None,
            supervision,
            dispatch_mode,
            spawn,
            disk: disk::Monitor::new(workspace_root.as_deref()),
            workspace_root,
            config,
            recovery: crate::recover::Recovery::new(),
            pace: Pace::default(),
            pause: interval,
            bounds,
            waits,
            interval,
            steps_at: None,
            watermark_held: false,
            main_poll_at: None,
            main_poll_cache: crate::dispatch::digest::MainPollCache::default(),
            node_undegrade_at: None,
            dead_letter_mark: None,
            resolver: crate::resolve::Resolver::new(approve),
        }
    }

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
            match open_store().map(Arc::new) {
                Ok(open) => self.store = Some(open),
                Err(error) => Fleet::fail(errors, "store", &error),
            }
            self.listener = None;
        }
        self.watermark_held = false;
        let open = self.store.as_ref()?;
        let frontier = if self.host.is_local() {
            open.loop_bridge_frontier().map(|(wm, empty)| {
                let q = if empty {
                    BridgeQueue::Empty {}
                } else {
                    BridgeQueue::Pending {}
                };
                (wm, q)
            })
        } else {
            open.loop_watermarks()
                .map(|wm| (wm, BridgeQueue::Pending {}))
        };
        match frontier {
            Ok((wm, q)) => {
                self.watermark_held = wm.held;
                Some((wm, q))
            }
            Err(error) => {
                Fleet::fail(errors, "watermark", &error.to_string());
                None
            }
        }
    }

    fn pass(&mut self) -> Result<(), String> {
        self.run_pass().map(|_| ())
    }

    fn poll_bridge(
        &mut self,
        warnings: &mut Vec<String>,
        notes: &mut Vec<String>,
        errors: &mut Vec<String>,
        laps: &mut Laps,
    ) {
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
                    Fleet::fail(errors, "bridge", &error.to_string());
                }
            }
            laps.lap("bridge.poll");
        }
    }

    fn run_pass(&mut self) -> Result<Laps, String> {
        let now = now_ms();
        let mut laps = Laps::start();
        let (mut lines, mut warnings, mut notes, mut errors) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let watermarks = self.prepare_pass(&mut errors);
        laps.lap("open+watermark");
        let open = self.store.clone();
        if let (Some(open), Some((wm, queue))) = (&open, watermarks)
            && self.host.is_local()
        {
            self.bridge_work(
                open,
                (wm.dispatch_watermark, queue),
                now,
                (&mut warnings, &mut notes),
                &mut errors,
            );
            laps.lap("bridge.work");
        }
        self.poll_bridge(&mut warnings, &mut notes, &mut errors, &mut laps);
        if let (Some(open), Some((wm, _))) = (open, watermarks) {
            let frontier = if self.host.is_local() {
                &self.schedule.observer
            } else {
                &self.schedule.recovery
            };
            if frontier.runs(wm.dispatch_watermark, now)
                || self.schedule.due(now)
                || self.steps_at.is_none_or(|at| at.elapsed() >= self.interval)
            {
                self.steps_at = Some(Instant::now());
                self.steps(
                    &open,
                    wm.dispatch_watermark,
                    now,
                    (&mut lines, &mut errors),
                    &mut laps,
                );
            }
        }
        if let Some(host) = self.host.local_terminals()
            && self.resolver.runs()
            && let Some(open) = self.store.clone()
        {
            match self
                .resolver
                .step(&crate::resolve::Fleet { store: &open, host })
            {
                Ok(more) => lines.extend(more),
                Err(error) => lines.push(format!("resolve: {error}")),
            }
            laps.lap("resolve");
        }
        lines.extend(laps.slow(SLOW_PASS));
        for w in &warnings {
            eprintln!("spawn loop warning: {w}");
        }
        for n in &notes {
            eprintln!("spawn loop: {n}");
        }
        for l in &lines {
            println!("{l}");
        }
        let paused = self
            .pace
            .after(&errors, self.interval, &mut self.recovery)?;
        self.pause = paused.wait;
        if !errors.is_empty() {
            self.store = None;
            self.listener = None;
            if paused.unreachable && self.host.is_local() {
                self.sessions = Sessions::Lost;
            }
        }
        Ok(laps)
    }

    fn bridge_work(
        &mut self,
        open: &Arc<PostgresStore>,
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
            if !(more && report.commands > 0 && due_now) || round + 1 == MAX_WORK_ROUNDS {
                break;
            }
        }
        self.schedule.bridge.ran(watermark, final_due);
    }

    fn steps(
        &mut self,
        open: &Arc<PostgresStore>,
        wm: i64,
        now: i64,
        (lines, errors): (&mut Vec<String>, &mut Vec<String>),
        laps: &mut Laps,
    ) {
        if self.schedule.observer.runs(wm, now)
            && self.sessions == Sessions::Open
            && let Some(runtime) = self.host.runtime_mut()
        {
            match runtime.observer.tick() {
                Ok(_) => self
                    .schedule
                    .observer
                    .ran(wm, runtime.observer.next_due_ms()),
                Err(error) => {
                    self.sessions = self.sessions.after(&error);
                    Fleet::fail(errors, "observer", &error.to_string());
                }
            }
            laps.lap("observer");
        }
        if self.sessions == Sessions::Open
            && let Some(runtime) = self.host.runtime_mut()
            && let Some(judge) = runtime.judge.clone()
            && let Err(error) = runtime.guardian_judge.tick(open, judge.as_ref(), now)
        {
            Fleet::fail(errors, "guardian_judge", &error);
        }
        lines.extend(
            self.disk
                .check(open)
                .unwrap_or_else(|e| vec![format!("disk: {e}")]),
        );
        laps.lap("disk");
        if !self.role.has_control_plane() {
            return;
        }
        self.run_periodic_maintenance(open, wm, lines, laps);
        let reused_work = self.recovery_step(open, wm, now, lines, errors);
        laps.lap("recovery");
        let disp = self.dispatch_mode == LoopDispatch::Enabled;
        let sup = self.supervision == LoopSupervision::Supervised;
        run_step(
            &mut self.schedule.dispatch,
            disp,
            (wm, now),
            "dispatch",
            (lines, errors, laps),
            || {
                let env = dispatch::DispatchEnv {
                    supervised: sup,
                    spawn: &self.spawn,
                    root: self.workspace_root.as_deref(),
                    disk: &self.disk,
                    bounds: &self.bounds,
                    waits: self.waits,
                };
                dispatch::step_with_options(open, &env, reused_work, false)
            },
        );
        run_step(
            &mut self.schedule.automations,
            disp,
            (wm, now),
            "automations",
            (lines, errors, laps),
            || crate::automations::tick(open, now),
        );
        run_step(
            &mut self.schedule.residents,
            !self.disk.below_floor(),
            (wm, now),
            "residents",
            (lines, errors, laps),
            || supervise::keep_residents(open),
        );
        run_step(
            &mut self.schedule.alive,
            sup,
            (wm, now),
            "supervise",
            (lines, errors, laps),
            || supervise::keep_alive(open),
        );
    }

    fn run_periodic_maintenance(
        &mut self,
        open: &Arc<PostgresStore>,
        wm: i64,
        lines: &mut Vec<String>,
        laps: &mut Laps,
    ) {
        let now_inst = Instant::now();
        if self
            .node_undegrade_at
            .is_none_or(|at| now_inst.saturating_duration_since(at) >= NODE_AUTO_UNDEGRADE_EVERY)
        {
            self.node_undegrade_at = Some(now_inst);
            match crate::integrate::auto_undegrade_nodes(open) {
                Ok(nodes) => {
                    for (name, reason) in nodes {
                        lines.push(format!(
                            "loop: node {name} auto-undegraded ({reason}); it is schedulable again"
                        ));
                    }
                }
                Err(error) => lines.push(format!("loop: node-auto-undegrade: {error}")),
            }
            laps.lap("node-auto-undegrade");
        }
        if self.dead_letter_mark != Some(wm) {
            self.dead_letter_mark = Some(wm);
            let cleared = crate::agent_jobs::reconcile_dead_letter_alerts(open);
            if cleared > 0 {
                lines.push(format!(
                    "loop: cleared {cleared} stale remote dead-letter alert(s)"
                ));
            }
            laps.lap("dead-letter-alerts");
        }
        if let Some(poll_ms) = crate::dispatch::digest::external_main_poll_ms() {
            let poll_ms = u64::try_from(poll_ms.max(0)).unwrap_or(u64::MAX);
            if self
                .main_poll_at
                .is_none_or(|at| at.elapsed() >= Duration::from_millis(poll_ms))
            {
                self.main_poll_at = Some(Instant::now());
                crate::dispatch::digest::sync_external_main_cached(
                    open,
                    "loop-main-poll",
                    wm,
                    &mut self.main_poll_cache,
                    lines,
                );
            }
            laps.lap("main-poll");
        }
    }

    fn recovery_step(
        &mut self,
        open: &Arc<PostgresStore>,
        watermark: i64,
        now: i64,
        lines: &mut Vec<String>,
        errors: &mut Vec<String>,
    ) -> Option<crate::deliver::Work> {
        let pending_outage = self.recovery.outage_pending();
        if !self.schedule.recovery.runs(watermark, now) && !pending_outage {
            return None;
        }
        let forced = self.schedule.recovery.clock_due(now) || pending_outage;
        let signals = Self::recovery_signal(
            &mut self.schedule.recovery,
            watermark,
            now,
            forced,
            errors,
            |mark| open.recovery_signals(mark).map_err(|e| e.to_string()),
        )?;
        if !signals {
            return None;
        }
        let work = match crate::deliver::Work::load(open) {
            Ok(w) => w,
            Err(error) => {
                Fleet::fail(errors, "recover", &error);
                return None;
            }
        };
        let outcome = crate::recover::step(
            &mut self.recovery,
            &crate::recover::World {
                store: open,
                work: &work,
                terminals: self.host.recovery_terminals(),
                monitor: &self.disk,
                root: self.workspace_root.as_deref(),
                config: &self.config,
                now_ms: now,
                spawn: &self.spawn,
            },
        );
        match outcome {
            Ok(more) => {
                let clean = more.is_empty();
                lines.extend(more);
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

    fn fail(errors: &mut Vec<String>, what: &str, error: &str) {
        eprintln!("spawn loop: {what}: {error}");
        errors.push(error.to_string());
    }

    fn recovery_signal(
        step: &mut Step,
        watermark: i64,
        now: i64,
        forced: bool,
        errors: &mut Vec<String>,
        read: impl FnOnce(i64) -> Result<bool, String>,
    ) -> Option<bool> {
        if forced {
            return Some(true);
        }
        match read(step.mark().unwrap_or(0)) {
            Ok(true) => Some(true),
            Ok(false) => {
                if step.runs(watermark, now) {
                    step.advance(watermark);
                }
                Some(false)
            }
            Err(error) => {
                Fleet::fail(errors, "recover", &error);
                None
            }
        }
    }

    fn wait(&mut self, stopping: &AtomicBool) -> bool {
        let pause = if self.pace.failures > 0 || self.pace.outages > 0 {
            self.pause
        } else {
            self.schedule.earliest().map_or(self.interval, |due| {
                self.interval.min(Duration::from_millis(
                    u64::try_from(due.saturating_sub(now_ms())).unwrap_or(0),
                ))
            })
        };
        let pause = held_wait(pause, self.watermark_held);
        if self.listener.is_none()
            && let Some(open) = &self.store
        {
            match open.listen() {
                Ok(l) => self.listener = Some(l),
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
            Waited::Lost => {
                eprintln!("spawn loop: listen: the notification connection is gone; reopening");
                self.listener = None;
                pause_unless_stopped(pause, stopping)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Worked {
    now: i64,
    at: i64,
    more: bool,
    commands: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lease {
    Unread,
    Read(Option<i64>),
}

fn bridge_due(round: Worked, lease: Lease, interval: Duration) -> Option<i64> {
    let later = round
        .at
        .saturating_add(i64::try_from(interval.as_millis()).unwrap_or(i64::MAX));
    match lease {
        Lease::Unread if round.more && round.commands > 0 => Some(round.now),
        Lease::Unread if round.more => Some(later),
        Lease::Unread => None,
        Lease::Read(Some(due)) if due <= round.at => {
            Some(if round.commands > 0 { round.now } else { later })
        }
        Lease::Read(due) => due,
    }
}

fn held_wait(pause: Duration, held: bool) -> Duration {
    if held {
        pause.min(WATERMARK_HELD_WAIT)
    } else {
        pause
    }
}

struct Laps {
    started: Instant,
    last: Instant,
    phases: Vec<(&'static str, Duration)>,
}

impl Laps {
    fn start() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last: now,
            phases: Vec::new(),
        }
    }

    fn lap(&mut self, name: &'static str) {
        let now = Instant::now();
        self.phases
            .push((name, now.saturating_duration_since(self.last)));
        self.last = now;
    }

    fn slow(&self, at_least: Duration) -> Option<String> {
        said(self.started.elapsed(), &self.phases, at_least)
    }
}

fn said(total: Duration, laps: &[(&str, Duration)], at_least: Duration) -> Option<String> {
    if total < at_least {
        return None;
    }
    let mut slowest: Vec<_> = laps.iter().collect();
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupBackfill {
    Pending {},
    Done {},
}

fn run_startup_backfill(
    state: &mut StartupBackfill,
    backfill: impl FnOnce() -> Result<Option<String>, String>,
) -> Option<Result<Option<String>, String>> {
    if !matches!(state, StartupBackfill::Pending {}) {
        return None;
    }
    let result = backfill();
    let keep_pending = matches!(&result, Err(error) if spawn_core::port::is_unreachable(error));
    if !keep_pending {
        *state = StartupBackfill::Done {};
    }
    Some(result)
}

struct Housekeeping {
    storage: crate::storage::Sampler,
    storage_bytes: crate::storage_bytes::Sampler,
    core_lines: crate::core_lines_sample::Sampler,
    grading: crate::grading::Upkeep,
    alerting: alerts::Monitor,
    self_heal: alerts::self_heal::SelfHealer,
    prices: cost::Prices,
    workspace_root: Option<std::path::PathBuf>,
    backfill: StartupBackfill,
    cost: Step,
    budget: Step,
    alerts: Step,
    interval: Duration,
}

impl Housekeeping {
    fn start(self) -> Result<Running, String> {
        let cancel = self.storage_bytes.canceller();
        beside(
            "loop-housekeeping",
            self.interval,
            self,
            Box::new(move || cancel.cancel()),
        )
    }

    fn run_steps(&mut self, open: &Arc<PostgresStore>) -> Passed {
        let mut passed = Passed::default();
        if let Some(outcome) = run_startup_backfill(&mut self.backfill, || {
            cost::backfill_unpriced(open, &self.prices)
        }) {
            match outcome {
                Ok(Some(line)) => eprintln!("spawn loop: {line}"),
                Ok(None) => {}
                Err(error) if spawn_core::port::is_unreachable(&error) => {
                    passed.said(Err(error));
                    return passed;
                }
                Err(error) => eprintln!("spawn loop warning: {error}"),
            }
        }
        let watermark = match open.dispatch_watermark() {
            Ok(wm) => wm,
            Err(error) => {
                passed.lost = Some(format!("watermark: {error}"));
                return passed;
            }
        };
        let now = now_ms();
        passed.said(self.storage.check(open, now));
        passed.said(self.core_lines.check(open, now));
        passed.said(
            self.storage_bytes
                .check(open, self.workspace_root.as_deref(), now),
        );
        passed.said(self.grading.check(open, now));
        let prices = &self.prices;
        passed.said(cost_step(&mut self.cost, watermark, now, || {
            cost::record(open, prices)
        }));
        match budget_reconcile_step(&mut self.budget, watermark, now, || open.budget_reconcile()) {
            Ok(_) => {}
            Err(error) => passed.said(Err(format!("budget reconcile: {error}"))),
        }
        if self.alerts.runs(watermark, now) {
            let checked = self.alerting.check(open);
            let mut due = self.alerting.due_ms();
            match checked {
                Ok(more) => passed.lines.extend(more),
                Err(error) => passed.said(Err(format!("alerts: {error}"))),
            }
            match self.self_heal.check(open, now) {
                Ok(more) => passed.lines.extend(more),
                Err(error) => passed.said(Err(format!("self_heal: {error}"))),
            }
            if let Some(heal_due) = self.self_heal.due_ms() {
                due = due.min(heal_due);
            }
            self.alerts.ran(watermark, Some(due));
        }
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

fn budget_reconcile_step<T, E>(
    step: &mut Step,
    watermark: i64,
    now: i64,
    reconcile: impl FnOnce() -> Result<T, E>,
) -> Result<bool, E> {
    if !step.runs(watermark, now) {
        return Ok(false);
    }
    match reconcile() {
        Ok(_) => step.ran(
            watermark,
            Some(now.saturating_add(BUDGET_RECONCILE_EVERY_MS)),
        ),
        Err(error) => {
            step.ran(watermark, Some(now.saturating_add(COST_RETRY_MS)));
            return Err(error);
        }
    }
    Ok(true)
}

#[derive(Debug, Default)]
struct Passed {
    lines: Vec<String>,
    lost: Option<String>,
}

impl Passed {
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

trait Beside: Send + 'static {
    type Store;
    fn open(&mut self) -> Result<Self::Store, String>;
    fn pass(&mut self, store: &Self::Store) -> Passed;
    fn finish(&mut self, bound: Duration);
}

struct Running {
    name: String,
    stop: Arc<AtomicBool>,
    cancel: Box<dyn Fn() + Send>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    fn stop_within(&mut self, bound: Duration) -> bool {
        self.stop.store(true, Ordering::SeqCst);
        (self.cancel)();
        let Some(thread) = self.thread.take() else {
            return true;
        };
        let until = Instant::now() + bound;
        while !thread.is_finished() {
            if Instant::now() >= until {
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
        let _ = self.stop_within(DRAIN);
    }
}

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
        .map_err(|e| format!("start the {name} thread: {e}"))?;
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
    use std::time::Duration;

    use spawn_core::bridge::{Bridge, BridgeConfig};
    use spawn_core::memory::MemoryStore;
    use spawn_core::port::{FileWatch, WatchError};
    use spawn_core::time::SystemClock;

    use super::{
        Beside, COST_RETRY_MS, Lease, MAX_FAILURES, MAX_OUTAGE_INTERVALS, Pace, Passed, Schedule,
        StartupBackfill, Step, WATERMARK_HELD_WAIT, Worked, backoff, beside, bridge_due, cost_step,
        held_wait, run_startup_backfill, said,
    };

    #[derive(Debug)]
    struct StubWatch {
        fails: bool,
        waits: AtomicUsize,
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
                Err(WatchError("persistent test failure".into()))
            } else {
                Ok(Some(true))
            }
        }
    }

    fn memory_bridge(watch: Arc<dyn FileWatch>) -> Bridge {
        let store = Arc::new(MemoryStore::new("wait-test", Arc::new(SystemClock)));
        let mut config = BridgeConfig::new("wait-test");
        config.watch = Some(watch);
        Bridge::new(store.clone(), store.clone(), store.clone(), store, config)
    }

    fn test_terminal_host() -> spawn_host::LocalTerminalHost {
        let mut host_env = crate::config::terminal_host_env();
        host_env.runtime_base = Some(std::path::PathBuf::from(format!(
            "/tmp/spawn-loop-hc-{}",
            std::process::id()
        )));
        spawn_host::LocalTerminalHost::HerdrCore(
            spawn_host::HerdrCoreHost::on_session("spawn-hc", "spawn-loop-test", host_env)
                .expect("short runtime base builds test terminal host"),
        )
    }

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

    fn fleet_over(
        runtime: impl Into<Option<crate::runtime::Runtime>>,
        root: &std::path::Path,
    ) -> super::Fleet {
        let (bounds, _) = super::dispatch::Bounds::from_env();
        let (waits, _) = crate::deliver::Waits::from_env();
        let (approve, _) = crate::resolve::Mode::from_env();
        let (role, host) = match runtime.into() {
            Some(runtime) => (
                super::LoopRole::Combined {},
                super::LocalHost::Local {
                    runtime: Box::new(runtime),
                    terminals: test_terminal_host(),
                },
            ),
            None => (
                super::LoopRole::ControlPlaneOnly {},
                super::LocalHost::ControlPlane {},
            ),
        };
        super::Fleet::new(
            (role, host),
            super::LoopSupervision::Unsupervised,
            super::LoopDispatch::Disabled,
            "spawn".into(),
            Some(root.to_path_buf()),
            crate::recover::Config::from_env().expect("recover config"),
            (bounds, waits, crate::config::loop_interval(), approve),
        )
    }

    struct Probe {
        passes: Arc<AtomicUsize>,
        finished: Arc<AtomicBool>,
        release: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl Beside for Probe {
        type Store = usize;
        fn open(&mut self) -> Result<usize, String> {
            Ok(1)
        }
        fn pass(&mut self, _: &usize) -> Passed {
            if let Some(rx) = &self.release {
                let _ = rx.recv();
            }
            self.passes.fetch_add(1, Ordering::SeqCst);
            Passed::default()
        }
        fn finish(&mut self, _: Duration) {
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    fn assert_beside_and_host_runtime_base() {
        let (tx, rx) = std::sync::mpsc::channel();
        let runs = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let mut bg = beside(
            "test-bg",
            Duration::from_millis(5),
            Probe {
                passes: Arc::clone(&runs),
                finished: Arc::clone(&finished),
                release: Some(rx),
            },
            Box::new(|| {}),
        )
        .unwrap();
        tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while runs.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(tx);
        assert!(bg.stop_within(Duration::from_secs(5)));
        assert!(runs.load(Ordering::SeqCst) >= 1 && finished.load(Ordering::SeqCst));

        let w = Arc::new(StubWatch {
            fails: true,
            waits: AtomicUsize::new(0),
        });
        let _b = memory_bridge(w);

        let hostile = std::path::PathBuf::from(format!("/data01/tmp/{}", "x".repeat(168)));
        let mut env = spawn_host::TerminalHostEnv {
            home: Some(hostile.clone()),
            xdg_runtime_dir: Some(hostile),
            ..spawn_host::TerminalHostEnv::default()
        };
        assert!(
            spawn_host::HerdrCoreHost::on_session("spawn-hc", "spawn-loop-test", env.clone())
                .is_err()
        );
        env.runtime_base = Some(std::path::PathBuf::from(format!(
            "/tmp/spawn-loop-hc-{}",
            std::process::id()
        )));
        assert_eq!(
            spawn_host::HerdrCoreHost::on_session("spawn-hc", "spawn-loop-test", env)
                .unwrap()
                .session(),
            "spawn-loop-test"
        );
    }

    #[test]
    fn loop_schedule_pace_cost_bridge_due_and_housekeeping_contract() {
        let laps = [
            ("bridge.work", Duration::from_millis(1_200)),
            ("dispatch", Duration::from_secs(58)),
        ];
        assert_eq!(
            said(Duration::from_millis(4_999), &laps, Duration::from_secs(5)),
            None
        );
        assert!(
            said(Duration::from_mins(1), &laps, Duration::from_secs(5))
                .unwrap()
                .contains("dispatch 58000 ms")
        );

        assert_eq!(
            held_wait(Duration::from_millis(500), true),
            WATERMARK_HELD_WAIT
        );
        assert_eq!(
            held_wait(Duration::from_millis(20), true),
            Duration::from_millis(20)
        );

        let mut step = Step::new();
        assert!(cost_step(&mut step, 7, 1_000, || Err("gone".into())).is_err());
        assert_eq!(
            cost_step(&mut step, 7, 1_001, || Ok(Some("ok".into()))),
            Ok(Some("ok".into()))
        );
        assert_eq!(
            cost_step(&mut step, 7, 1_002, || panic!("not run")),
            Ok(None)
        );
        step.ran(9, Some(3_000));
        assert!(cost_step(&mut step, 9, 3_000, || Err("gone".into())).is_err());
        assert_eq!(
            cost_step(&mut step, 9, 3_000 + COST_RETRY_MS - 1, || panic!("early")),
            Ok(None)
        );
        assert_eq!(
            cost_step(&mut step, 9, 3_000 + COST_RETRY_MS, || Ok(None)),
            Ok(None)
        );

        let iv = Duration::from_secs(1);
        let mk = |more, commands| Worked {
            now: 1_000,
            at: 1_010,
            more,
            commands,
        };
        assert_eq!(
            bridge_due(mk(false, 0), Lease::Read(Some(0)), iv),
            Some(2_010)
        );
        assert_eq!(
            bridge_due(mk(true, 2), Lease::Read(Some(0)), iv),
            Some(1_000)
        );
        assert_eq!(
            bridge_due(mk(false, 0), Lease::Read(Some(5_000)), iv),
            Some(5_000)
        );
        assert_eq!(bridge_due(mk(false, 0), Lease::Read(None), iv), None);

        let mut sched = settled(10);
        assert_eq!(sched.earliest(), None);
        sched.dispatch.ran(10, Some(500));
        assert_eq!(sched.earliest(), Some(500));
        assert!(!sched.due(499) && sched.due(500));

        assert_eq!(backoff(iv, 1), iv);
        assert_eq!(backoff(iv, 30), iv * 30);
        let mut pace = Pace::default();
        let mut rec = crate::recover::Recovery::new();
        let outage_err = vec![format!(
            "store: {}",
            spawn_core::port::StoreError::Unreachable("down".into())
        )];
        for _ in 0..MAX_FAILURES + 2 {
            let p = pace.after(&outage_err, iv, &mut rec).unwrap();
            assert!(p.wait <= iv * MAX_OUTAGE_INTERVALS);
        }
        assert_eq!(pace.failures, 0);

        let mut passed = Passed::default();
        passed.said(Err("grading: refused".into()));
        assert!(passed.lost.is_none());
        passed.said(Err(format!(
            "cost: {}",
            spawn_core::port::StoreError::Unreachable("x".into())
        )));
        assert!(passed.lost.is_some());

        assert_beside_and_host_runtime_base();
    }

    #[test]
    fn loop_role_parses_flags_env_and_rejects_conflict() {
        use super::Flags;
        use super::LoopRole::{self, BridgeOnly, Combined, ControlPlaneOnly};
        let empty = Flags::default();
        assert_eq!(LoopRole::parse(&empty, None, None).unwrap(), Combined {});
        assert_eq!(
            LoopRole::parse(&empty, Some("0"), None).unwrap(),
            ControlPlaneOnly {}
        );
        assert_eq!(
            LoopRole::parse(&empty, None, Some("0")).unwrap(),
            BridgeOnly {}
        );
        assert!(LoopRole::parse(&empty, Some("0"), Some("0")).is_err());

        let no_bridge = Flags::parse_with_switches(
            &["--no-local-bridge".into()],
            &["no-local-bridge", "bridge-only"],
        )
        .unwrap();
        assert_eq!(
            LoopRole::parse(&no_bridge, Some("1"), None).unwrap(),
            ControlPlaneOnly {}
        );
        assert!(LoopRole::parse(&no_bridge, None, Some("0")).is_err());

        let bridge_only = Flags::parse_with_switches(
            &["--bridge-only".into()],
            &["no-local-bridge", "bridge-only"],
        )
        .unwrap();
        assert_eq!(
            LoopRole::parse(&bridge_only, None, Some("1")).unwrap(),
            BridgeOnly {}
        );
        assert!(LoopRole::parse(&bridge_only, Some("0"), None).is_err());

        let both = Flags::parse_with_switches(
            &["--no-local-bridge".into(), "--bridge-only".into()],
            &["no-local-bridge", "bridge-only"],
        )
        .unwrap();
        assert!(LoopRole::parse(&both, None, None).is_err());
    }

    #[test]
    fn control_plane_runs_without_a_local_host() {
        let schema = spawn_postgres::testing::TestSchema::new("loop_control");
        let mut fleet = fleet_over(None, std::path::Path::new("/tmp"));
        fleet.workspace_root = None;
        fleet.store = Some(Arc::new(schema.store()));
        fleet.dispatch_mode = super::LoopDispatch::Enabled;
        fleet.supervision = super::LoopSupervision::Supervised;
        fleet.schedule = Schedule::for_fleet(fleet.role, fleet.dispatch_mode, fleet.supervision);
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
        fleet.pass().unwrap();
        assert_eq!(fleet.schedule.bridge.mark(), None);
        assert_eq!(fleet.schedule.observer.mark(), None);
    }

    #[test]
    fn control_plane_and_bridge_only_coexist_without_lock_or_step_overlap() {
        let schema = spawn_postgres::testing::TestSchema::new("loop_split_roles");
        let cp_store = Arc::new(schema.store());
        let bridge_store = Arc::new(schema.store());
        let bridge_runtime_store = Arc::new(schema.store());
        let memory = Arc::new(MemoryStore::new("spawn", Arc::new(SystemClock)));
        let bridge = Bridge::new(
            bridge_runtime_store.clone(),
            bridge_runtime_store.clone(),
            memory.clone(),
            memory,
            BridgeConfig::new("spawn-loop-bridge-only"),
        );
        let observer = spawn_core::observe::Observer::new(bridge_runtime_store.clone());
        let runtime = crate::runtime::Runtime::recovered(bridge, observer, bridge_runtime_store)
            .expect("bridge runtime");

        let mut cp_fleet = fleet_over(None, std::path::Path::new("/tmp"));
        cp_fleet.workspace_root = None;
        cp_fleet.store = Some(Arc::clone(&cp_store));
        cp_fleet.dispatch_mode = super::LoopDispatch::Enabled;
        cp_fleet.supervision = super::LoopSupervision::Supervised;
        cp_fleet.schedule =
            Schedule::for_fleet(cp_fleet.role, cp_fleet.dispatch_mode, cp_fleet.supervision);

        let mut bridge_fleet = fleet_over(runtime, std::path::Path::new("/tmp"));
        bridge_fleet.role = super::LoopRole::BridgeOnly {};
        bridge_fleet.store = Some(Arc::clone(&bridge_store));
        bridge_fleet.dispatch_mode = super::LoopDispatch::Enabled;
        bridge_fleet.supervision = super::LoopSupervision::Supervised;
        bridge_fleet.schedule = Schedule::for_fleet(
            bridge_fleet.role,
            bridge_fleet.dispatch_mode,
            bridge_fleet.supervision,
        );

        // Run both roles concurrently against the same PG schema across
        // multiple passes to prove zero advisory-lock / bridge-shard conflict
        // and strict responsibility partitioning.
        let (cp_fleet, bridge_fleet) = std::thread::scope(|scope| {
            let cp = scope.spawn(move || {
                for _ in 0..3 {
                    cp_fleet.pass().expect("control-plane pass");
                }
                cp_fleet
            });
            let br = scope.spawn(move || {
                for _ in 0..3 {
                    bridge_fleet.pass().expect("bridge-only pass");
                }
                bridge_fleet
            });
            (cp.join().unwrap(), br.join().unwrap())
        });

        // ControlPlaneOnly runs control-plane steps and never bridge/observer.
        assert_eq!(cp_fleet.schedule.bridge.mark(), None);
        assert_eq!(cp_fleet.schedule.observer.mark(), None);
        assert!(cp_fleet.schedule.recovery.mark().is_some());
        assert!(cp_fleet.schedule.dispatch.mark().is_some());
        assert!(cp_fleet.schedule.automations.mark().is_some());
        assert!(cp_fleet.schedule.residents.mark().is_some());
        assert!(cp_fleet.schedule.alive.mark().is_some());
        assert!(cp_fleet.node_undegrade_at.is_some());
        assert!(cp_fleet.dead_letter_mark.is_some());

        // BridgeOnly runs bridge + observer and never control-plane steps.
        assert!(bridge_fleet.schedule.bridge.mark().is_some());
        assert!(bridge_fleet.schedule.observer.mark().is_some());
        assert_eq!(bridge_fleet.schedule.recovery.mark(), None);
        assert_eq!(bridge_fleet.schedule.dispatch.mark(), None);
        assert_eq!(bridge_fleet.schedule.automations.mark(), None);
        assert_eq!(bridge_fleet.schedule.residents.mark(), None);
        assert_eq!(bridge_fleet.schedule.alive.mark(), None);
        assert_eq!(bridge_fleet.node_undegrade_at, None);
        assert_eq!(bridge_fleet.dead_letter_mark, None);
        assert_eq!(bridge_fleet.schedule.recovery.due, None);
        assert_eq!(bridge_fleet.schedule.dispatch.due, None);
        assert_eq!(bridge_fleet.schedule.automations.due, None);
        assert_eq!(bridge_fleet.schedule.residents.due, None);
        assert_eq!(bridge_fleet.schedule.alive.due, None);
        assert_ne!(
            bridge_fleet.schedule.earliest(),
            Some(0),
            "disabled control-plane steps must not pin earliest() to Some(0)"
        );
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

    #[test]
    fn startup_backfill_runs_once_in_housekeeping_and_retries_only_when_unreachable() {
        let mut state = StartupBackfill::Pending {};
        let transient = format!(
            "cost backfill: {}",
            spawn_core::port::StoreError::Unreachable("pg down".into())
        );
        assert_eq!(
            run_startup_backfill(&mut state, || Err(transient.clone())),
            Some(Err(transient))
        );
        assert_eq!(
            state,
            StartupBackfill::Pending {},
            "unreachable DB error must keep backfill pending for retry"
        );
        assert_eq!(
            run_startup_backfill(&mut state, || Ok(Some("cost: backfilled 3".into()))),
            Some(Ok(Some("cost: backfilled 3".into())))
        );
        assert_eq!(state, StartupBackfill::Done {});
        assert_eq!(
            run_startup_backfill(&mut state, || panic!("must not rerun after done")),
            None
        );

        let mut err_state = StartupBackfill::Pending {};
        assert_eq!(
            run_startup_backfill(&mut err_state, || Err(
                "cost backfill: permission denied".into()
            )),
            Some(Err("cost backfill: permission denied".into()))
        );
        assert_eq!(
            err_state,
            StartupBackfill::Done {},
            "non-transient error must not spin-spam on every housekeeping pass"
        );
    }

    #[test]
    fn fleet_pass_polls_bridge_before_steps_and_vouches_immediately_on_recovery() {
        const WORKER: &str = "spawn-loop-fast-poll";
        let schema = spawn_postgres::testing::TestSchema::new("loop_poll_before_steps");
        let loop_store = Arc::new(schema.store());
        let rt_store = Arc::new(schema.store());
        let memory = Arc::new(MemoryStore::new("spawn", Arc::new(SystemClock)));
        let bridge = Bridge::new(
            rt_store.clone(),
            rt_store.clone(),
            memory.clone(),
            memory,
            BridgeConfig::new(WORKER),
        );
        let observer = spawn_core::observe::Observer::new(rt_store.clone());
        let runtime =
            crate::runtime::Runtime::recovered(bridge, observer, rt_store).expect("recovered");

        let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).unwrap();
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .unwrap();
        let checked_ms = |c: &mut postgres::Client| -> Option<i64> {
            c.query_one(
                "select checked_ms from spawn_bridge_shards where worker = $1",
                &[&WORKER],
            )
            .unwrap()
            .get(0)
        };
        assert!(
            checked_ms(&mut client).is_some(),
            "Runtime::recovered must populate spawn_bridge_shards.checked_ms immediately"
        );

        let mut fleet = fleet_over(runtime, std::path::Path::new("/tmp"));
        fleet.store = Some(loop_store);
        let laps = fleet.run_pass().expect("pass");
        let names: Vec<&str> = laps.phases.iter().map(|(name, _)| *name).collect();
        let poll_idx = names
            .iter()
            .position(|&n| n == "bridge.poll")
            .expect("bridge.poll lap");
        let observer_idx = names
            .iter()
            .position(|&n| n == "observer")
            .expect("observer lap");
        let disk_idx = names.iter().position(|&n| n == "disk").expect("disk lap");
        assert!(
            poll_idx < observer_idx && poll_idx < disk_idx,
            "bridge.poll must run before steps (observer/disk/dispatch/supervise); got {names:?}"
        );
    }

    #[test]
    fn budget_reconcile_step_skips_unchanged_watermark_within_cadence() {
        let mut step = Step::new();
        let calls = std::cell::Cell::new(0_u32);
        let mut run = |wm, now| {
            super::budget_reconcile_step(&mut step, wm, now, || -> Result<(), ()> {
                calls.set(calls.get() + 1);
                Ok(())
            })
            .unwrap()
        };
        assert!(run(10, 1_000), "first pass must run");
        assert!(!run(10, 10_000), "unchanged watermark within 60s must skip");
        assert!(!run(10, 60_999), "1ms before cadence must still skip");
        assert_eq!(calls.get(), 1);

        assert!(
            run(10, 61_000),
            "60s cadence must run even if watermark idle"
        );
        assert_eq!(calls.get(), 2);

        assert!(run(11, 62_000), "watermark advance must run immediately");
        assert!(!run(11, 63_000), "subsequent idle tick must skip");
        assert_eq!(calls.get(), 3);
    }
}

#[cfg(test)]
#[path = "loops_tests.rs"]
mod hardening_tests;
