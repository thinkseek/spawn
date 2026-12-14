//! Daily physical disk-extent readings for `host.storage_bytes` (objective 180/185).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use spawn_postgres::PostgresStore;

use crate::core_lines_sample::Reading;
use crate::serve::core_lines::StorageBytesSettings;

pub(crate) const DAY_MS: i64 = 86_400_000;
pub(crate) const RETRY_MS: i64 = 600_000;
pub(crate) const SCRIPT_LIMIT: Duration = Duration::from_hours(1);
pub(crate) const BOUND_SECS: u64 = 1200;
pub(crate) const WHY_MAX_CHARS: usize = 300;
const HOLD_LOOK_MS: i64 = 5_000;
pub(crate) const SCRIPT: &str = "storage-extents.py";

pub(crate) const TRANSCRIPTS: &str = "transcripts";
pub(crate) const BUILD_CACHE: &str = "build_cache";
pub(crate) const SCRATCH: &str = "scratch";
pub(crate) const SESSION_BACKUPS: &str = "session_backups";
pub(crate) const TEST_DATABASES: &str = "test_databases";
pub(crate) const LIVE_DATABASE: &str = "live_database";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Source {
    pub(crate) name: &'static str,
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) exclude: Vec<PathBuf>,
}

#[derive(Clone)]
pub(crate) struct Plan {
    pub(crate) sources: Vec<Source>,
    pub(crate) session_status: Option<PathBuf>,
    pub(crate) test_databases: Vec<(String, String)>,
    pub(crate) script: PathBuf,
}

#[cfg(test)]
pub(crate) fn build_cache_roots(env: impl Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    build_cache_roots_for(None, env)
}

pub(crate) fn build_cache_roots_for(
    workspace_root: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
) -> Vec<PathBuf> {
    let var = |name: &str| {
        env(name)
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    };
    let home = var("HOME");
    let under_home = |rest: &str| home.as_ref().map(|h| h.join(rest));
    let xdg = var("XDG_CACHE_HOME").or_else(|| under_home(".cache"));
    let bun = var("BUN_INSTALL_CACHE_DIR").or_else(|| under_home(".bun/install/cache"));
    let pnpm = var("PNPM_HOME")
        .map(|p| p.join("store"))
        .or_else(|| under_home(".local/share/pnpm/store"));
    let effective_ws = workspace_root
        .map(Path::to_path_buf)
        .or_else(|| var("SPAWN_WORKSPACE_ROOT"));
    let shared = crate::runtime::resolve_shared_build_cache(&env, effective_ws.as_deref())
        .ok()
        .flatten();
    let present = |path: Option<PathBuf>| path.filter(|p| p.is_dir());
    let (mut roots, mut seen) = (Vec::new(), Vec::new());
    for root in [xdg, present(bun), present(pnpm), present(shared)]
        .into_iter()
        .flatten()
    {
        let canonical = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if !seen.contains(&canonical) {
            seen.push(canonical);
            roots.push(root);
        }
    }
    roots
}

pub(crate) fn script_path() -> PathBuf {
    crate::env_value("SPAWN_STORAGE_EXTENTS")
        .filter(|p| !p.trim().is_empty())
        .map_or_else(
            || {
                let exe = std::env::current_exe().ok();
                let argv0 = std::env::args_os().next().map(PathBuf::from);
                script_beside(exe.as_deref(), argv0.as_deref())
            },
            PathBuf::from,
        )
}

fn script_beside(exe: Option<&Path>, argv0: Option<&Path>) -> PathBuf {
    let beside = |binary: &Path| binary.parent().map(|dir| dir.join(SCRIPT));
    let fallback = exe.and_then(beside);
    fallback
        .clone()
        .filter(|p| p.is_file())
        .or_else(|| argv0.and_then(beside).filter(|p| p.is_file()))
        .or(fallback)
        .unwrap_or_else(|| PathBuf::from(SCRIPT))
}

pub(crate) fn sources(
    root: Option<&Path>,
    projects: PathBuf,
    cache: Vec<PathBuf>,
    settings: &StorageBytesSettings,
) -> Vec<Source> {
    let mut transcripts: Vec<PathBuf> =
        root.map(crate::storage::archive_path).into_iter().collect();
    transcripts.push(projects);
    vec![
        Source {
            name: TRANSCRIPTS,
            roots: transcripts,
            exclude: Vec::new(),
        },
        Source {
            name: BUILD_CACHE,
            roots: cache,
            exclude: Vec::new(),
        },
        Source {
            name: SCRATCH,
            roots: settings.scratch_roots.clone(),
            exclude: settings.scratch_exclude.clone(),
        },
    ]
}

pub(crate) fn plan(root: Option<&Path>, settings: &StorageBytesSettings) -> Plan {
    Plan {
        sources: sources(
            root,
            crate::storage::projects_path(),
            build_cache_roots_for(root, crate::env_value),
            settings,
        ),
        session_status: crate::storage::session_backup_status(),
        test_databases: settings.test_databases.clone(),
        script: script_path(),
    }
}

pub(crate) fn script_input(sources: &[Source], bound_secs: u64) -> Value {
    let paths = |ps: &[PathBuf]| {
        ps.iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
    };
    json!({
        "bound_secs": bound_secs,
        "sources": sources
            .iter()
            .filter(|s| !s.roots.is_empty())
            .map(|s| json!({ "name": s.name, "roots": paths(&s.roots), "exclude": paths(&s.exclude) }))
            .collect::<Vec<_>>(),
    })
}

fn not_measured(why: impl Into<String>) -> Value {
    json!({"not_measured": why.into()})
}

pub(crate) fn script_sources(
    sources: &[Source],
    answer: &Result<Value, String>,
) -> Map<String, Value> {
    let mut out = Map::new();
    for source in sources {
        let entry = if source.roots.is_empty() {
            not_measured("no root to read")
        } else {
            match answer {
                Err(error) => not_measured(format!("the extents script: {error}")),
                Ok(answer) => answer["sources"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|e| e["name"] == source.name)
                    .map_or_else(
                        || not_measured("the extents script gave no answer for it"),
                        script_entry,
                    ),
            }
        };
        out.insert(source.name.to_string(), entry);
    }
    out
}

fn script_entry(entry: &Value) -> Value {
    if let Some(why) = entry["not_measured"].as_str() {
        let clean: String = why
            .chars()
            .filter(|c| !c.is_control())
            .take(WHY_MAX_CHARS)
            .collect();
        if !clean.trim().is_empty() {
            return not_measured(clean);
        }
    }
    if entry["over_bound"] == true {
        return not_measured(format!(
            "over its bound of {BOUND_SECS} s ({} files read)",
            entry["files"].as_u64().unwrap_or_default()
        ));
    }
    match entry["bytes"].as_u64() {
        Some(bytes) => json!({
            "bytes": bytes,
            "files": entry["files"].as_u64().unwrap_or_default(),
            "unreadable": entry["unreadable"].as_u64().unwrap_or_default(),
            "seconds": entry["seconds"].as_f64().unwrap_or_default(),
        }),
        None => not_measured("the extents script's answer for it has no bytes"),
    }
}

pub(crate) fn session_backups(status: Option<&Path>) -> Value {
    match (status, crate::storage::session_backup_bytes(status)) {
        (_, Some(bytes)) => json!({"bytes": bytes}),
        (None, None) => not_measured("no status file is configured"),
        (Some(_), None) => not_measured("the status file gives no estimated_bytes"),
    }
}

pub(crate) fn test_databases(
    databases: &[(String, String)],
    read: impl Fn(&str) -> Result<Value, String>,
) -> Value {
    let (mut counted, mut bytes) = (Vec::new(), 0u64);
    for (role, url) in databases {
        let size = match read(url) {
            Ok(size) => size,
            Err(error) => {
                return not_measured(format!(
                    "the test database {role} could not be read: {error}"
                ));
            }
        };
        let name = size["name"].as_str().unwrap_or_default().to_string();
        if counted.contains(&name) {
            continue;
        }
        let Some(size_bytes) = size["bytes"].as_u64() else {
            return not_measured(format!("the test database {role} gave no size"));
        };
        bytes = bytes.saturating_add(size_bytes);
        counted.push(name);
    }
    json!({"bytes": bytes, "databases": counted.len()})
}

pub(crate) fn live_database(size: Result<Value, String>) -> Value {
    match size {
        Ok(size) => size["bytes"].as_u64().map_or_else(
            || not_measured("the live database gave no size"),
            |bytes| json!({"bytes": bytes}),
        ),
        Err(error) => not_measured(format!("the live database could not be read: {error}")),
    }
}

fn last_line(text: &str) -> String {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect()
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> Option<std::thread::JoinHandle<String>> {
    pipe.map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    })
}

#[cfg(test)]
thread_local! {
    pub(crate) static GATHERING: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

fn gathered(
    handle: Option<std::thread::JoinHandle<String>>,
    stop: &AtomicBool,
    begun: Instant,
    limit: Duration,
) -> Result<String, String> {
    #[cfg(test)]
    GATHERING.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook();
        }
    });
    let Some(handle) = handle else {
        return Ok(String::new());
    };
    while !handle.is_finished() {
        if stop.load(Ordering::SeqCst) {
            return Err("output stayed open after stop".to_string());
        }
        if begun.elapsed() >= limit {
            return Err(format!(
                "output stayed open past its limit of {} s",
                limit.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(handle.join().unwrap_or_default())
}

pub(crate) fn run_script(
    script: &Path,
    input: &Value,
    limit: Duration,
    stop: &AtomicBool,
) -> Result<Value, String> {
    use std::os::unix::process::CommandExt as _;
    let mut child = Command::new("nice")
        .args(["-n", "19", "python3", "-I", "-B"])
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| format!("could not start it: {error}"))?;
    let group = rustix::process::Pid::from_child(&child);
    let input = input.to_string().into_bytes();
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let begun = Instant::now();
    let status = loop {
        let why = match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if stop.load(Ordering::SeqCst) => "stopped by a hold".to_string(),
            Ok(None) if begun.elapsed() >= limit => {
                format!("stopped after its limit of {} s", limit.as_secs())
            }
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) => format!("could not wait for it: {error}"),
        };
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        let _ = child.kill();
        let _ = child.wait();
        return Err(why);
    };
    let stdout = gathered(stdout, stop, begun, limit)?;
    let stderr = gathered(stderr, stop, begun, limit)?;
    if !status.success() {
        return Err(format!("it failed ({status}): {}", last_line(&stderr)));
    }
    serde_json::from_str(stdout.trim()).map_err(|_| "it gave no JSON answer".to_string())
}

pub(crate) fn read(plan: &Plan, stop: &AtomicBool) -> Map<String, Value> {
    let answer = if plan.sources.iter().any(|s| !s.roots.is_empty()) {
        run_script(
            &plan.script,
            &script_input(&plan.sources, BOUND_SECS),
            SCRIPT_LIMIT,
            stop,
        )
    } else {
        Ok(json!({"sources": []}))
    };
    let mut sources = script_sources(&plan.sources, &answer);
    sources.insert(
        SESSION_BACKUPS.to_string(),
        session_backups(plan.session_status.as_deref()),
    );
    sources.insert(
        TEST_DATABASES.to_string(),
        test_databases(&plan.test_databases, |url| {
            spawn_postgres::test_database_size_with_passfile(
                url,
                crate::config::pg_passfile().as_deref(),
            )
            .map_err(|e| e.to_string())
        }),
    );
    sources
}

pub(crate) struct Flight {
    pub(crate) reading: Reading<Map<String, Value>>,
    pub(crate) stop: Arc<AtomicBool>,
}

pub(crate) fn start(plan: Plan) -> Flight {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    Flight {
        reading: Reading::spawn(move || Ok(read(&plan, &flag))),
        stop,
    }
}

pub(crate) fn quiet_hold(file: Option<&Path>) -> Option<String> {
    let file = file?;
    match std::fs::read_to_string(file) {
        Ok(text)
            if text
                .lines()
                .next()
                .unwrap_or_default()
                .split_whitespace()
                .next()
                == Some("ENDED") =>
        {
            None
        }
        Ok(_) => Some("the quiet-hold file does not say ENDED".to_string()),
        Err(error) => Some(format!(
            "the quiet-hold file cannot be read ({})",
            error.kind()
        )),
    }
}

pub(crate) fn source_hold(holds: &Value) -> Option<String> {
    let held: Vec<&str> = holds["holds"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| h["source"].as_str().unwrap_or("a source"))
        .collect();
    (!held.is_empty()).then(|| format!("the owner holds {}", held.join(", ")))
}

pub(crate) trait World {
    fn readings(&mut self) -> Result<Value, String>;
    fn holds(&mut self) -> Result<Value, String>;
    fn settings(&mut self) -> Result<StorageBytesSettings, String>;
    fn prepare(&mut self, settings: &StorageBytesSettings) -> Plan;
    fn start(&mut self, plan: Plan) -> Flight;
    fn live_database(&mut self) -> Value;
    fn write(&mut self, record: &Value) -> Result<i64, String>;
}

pub(crate) struct StoreWorld<'a> {
    pub(crate) store: &'a PostgresStore,
    pub(crate) root: Option<&'a Path>,
}

impl World for StoreWorld<'_> {
    fn readings(&mut self) -> Result<Value, String> {
        self.store.host_storage_bytes().map_err(|e| e.to_string())
    }
    fn holds(&mut self) -> Result<Value, String> {
        self.store.source_holds().map_err(|e| e.to_string())
    }
    fn settings(&mut self) -> Result<StorageBytesSettings, String> {
        crate::serve::core_lines::storage_bytes_settings()
    }
    fn prepare(&mut self, settings: &StorageBytesSettings) -> Plan {
        plan(self.root, settings)
    }
    fn start(&mut self, plan: Plan) -> Flight {
        start(plan)
    }
    fn live_database(&mut self) -> Value {
        live_database(self.store.database_size().map_err(|e| e.to_string()))
    }
    fn write(&mut self, record: &Value) -> Result<i64, String> {
        self.store.host_record(record).map_err(|e| e.to_string())
    }
}

fn gate(world: &mut impl World, settings: &StorageBytesSettings) -> Result<Option<String>, String> {
    if let Some(why) = quiet_hold(settings.quiet_hold_file.as_deref()) {
        return Ok(Some(why));
    }
    Ok(source_hold(&world.holds()?))
}

struct InFlight {
    flight: Flight,
    started_ms: i64,
    looked_ms: i64,
    settings: StorageBytesSettings,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Cancel(Arc<Mutex<Cancelled>>);

#[derive(Debug, Default)]
struct Cancelled {
    cancelled: bool,
    flight: Option<Arc<AtomicBool>>,
}

impl Cancel {
    pub(crate) fn cancel(&self) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.cancelled = true;
        if let Some(flight) = &state.flight {
            flight.store(true, Ordering::SeqCst);
        }
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancelled
    }

    fn launch(&self, start: impl FnOnce() -> Flight) -> Option<Flight> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.cancelled {
            return None;
        }
        let flight = start();
        state.flight = Some(Arc::clone(&flight.stop));
        Some(flight)
    }
}

#[derive(Default)]
pub(crate) struct Sampler {
    next_ms: i64,
    reading: Option<InFlight>,
    abandoned: Option<Reading<Map<String, Value>>>,
    cancel: Cancel,
}

impl Sampler {
    pub(crate) fn canceller(&self) -> Cancel {
        self.cancel.clone()
    }

    fn abandon_reading(&mut self) {
        if let Some(stopped) = self.reading.take() {
            stopped.flight.stop.store(true, Ordering::SeqCst);
            self.abandoned = Some(stopped.flight.reading);
        }
    }

    pub(crate) fn settle(&mut self, bound: Duration) -> bool {
        self.cancel.cancel();
        self.abandon_reading();
        let until = Instant::now() + bound;
        while self.abandoned.as_ref().is_some_and(Reading::running) {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    fn retry_err(
        &mut self,
        now_ms: i64,
        msg: impl std::fmt::Display,
    ) -> Result<Option<String>, String> {
        self.next_ms = now_ms.saturating_add(RETRY_MS);
        Err(format!(
            "storage bytes: {msg}; trying again in {} s",
            RETRY_MS / 1000
        ))
    }

    fn retry_gate(&mut self, now_ms: i64, why: impl std::fmt::Display) -> String {
        self.next_ms = now_ms.saturating_add(RETRY_MS);
        format!(
            "storage bytes: not measured (owner gate): {why}; looking again in {} s",
            RETRY_MS / 1000
        )
    }

    pub(crate) fn check_with(
        &mut self,
        now_ms: i64,
        world: &mut impl World,
    ) -> Result<Option<String>, String> {
        if self.abandoned.as_ref().is_some_and(|old| !old.running()) {
            self.abandoned = None;
        }
        if self.cancel.cancelled() {
            self.abandon_reading();
            return Ok(None);
        }
        if self.reading.is_some() {
            return self.in_flight(now_ms, world);
        }
        if now_ms < self.next_ms || self.abandoned.is_some() {
            return Ok(None);
        }
        let readings = match world.readings() {
            Ok(r) => r,
            Err(e) => {
                return self.retry_err(now_ms, format!("the readings could not be read: {e}"));
            }
        };
        let db_now = readings["now_ms"].as_i64().unwrap_or(now_ms);
        if let Some(at) = readings["newest"]["at_ms"].as_i64() {
            let left = at.saturating_add(DAY_MS).saturating_sub(db_now);
            if left > 0 {
                self.next_ms = now_ms.saturating_add(left);
                return Ok(None);
            }
        }
        let settings = match world.settings() {
            Ok(s) => s,
            Err(e) => {
                return Ok(Some(self.retry_gate(
                    now_ms,
                    format!("the Core lines file could not be read: {e}"),
                )));
            }
        };
        match gate(world, &settings) {
            Ok(None) => {}
            Ok(Some(why)) => return Ok(Some(self.retry_gate(now_ms, why))),
            Err(e) => return self.retry_err(now_ms, format!("the holds could not be read: {e}")),
        }
        let plan = world.prepare(&settings);
        let Some(flight) = self.cancel.launch(|| world.start(plan)) else {
            return Ok(None);
        };
        self.reading = Some(InFlight {
            flight,
            started_ms: now_ms,
            looked_ms: now_ms,
            settings,
        });
        Ok(Some(
            "storage bytes: reading the real bytes on disk of each source".to_string(),
        ))
    }

    fn stop(&mut self, now_ms: i64, why: &str) -> Result<Option<String>, String> {
        self.abandon_reading();
        self.retry_err(now_ms, format!("stopped the reading: {why}"))
    }

    fn in_flight(&mut self, now_ms: i64, world: &mut impl World) -> Result<Option<String>, String> {
        let Some(mut flight) = self.reading.take() else {
            return Ok(None);
        };
        if now_ms.saturating_sub(flight.looked_ms) >= HOLD_LOOK_MS {
            flight.looked_ms = now_ms;
            let gated = gate(world, &flight.settings);
            self.reading = Some(flight);
            match gated {
                Ok(None) => {}
                Ok(Some(why)) => return self.stop(now_ms, &format!("(owner gate) {why}")),
                Err(e) => return self.stop(now_ms, &format!("the holds could not be read: {e}")),
            }
        } else {
            self.reading = Some(flight);
        }
        let Some(flight) = self.reading.as_ref() else {
            return Ok(None);
        };
        let sources = match flight.flight.reading.try_answer() {
            Err(TryRecvError::Empty) => {
                let limit = i64::try_from(SCRIPT_LIMIT.as_millis()).unwrap_or(i64::MAX);
                if now_ms.saturating_sub(flight.started_ms) > limit.saturating_add(RETRY_MS) {
                    return self.stop(now_ms, "it ran past its limit");
                }
                return Ok(None);
            }
            Err(TryRecvError::Disconnected) => {
                self.reading = None;
                return self.retry_err(now_ms, "the reading ended without an answer");
            }
            Ok(Err(error)) => {
                self.reading = None;
                return self.retry_err(now_ms, error);
            }
            Ok(Ok(sources)) => sources,
        };
        self.reading = None;
        self.write(now_ms, sources, world)
    }

    fn write(
        &mut self,
        now_ms: i64,
        mut sources: Map<String, Value>,
        world: &mut impl World,
    ) -> Result<Option<String>, String> {
        sources.insert(LIVE_DATABASE.to_string(), world.live_database());
        let summary = summary(&sources);
        let record = json!({"type": "host.storage_bytes", "sources": sources});
        if let Err(e) = world.write(&record) {
            return self.retry_err(now_ms, format!("the reading could not be recorded: {e}"));
        }
        self.next_ms = now_ms.saturating_add(DAY_MS);
        Ok(Some(format!("storage bytes: recorded {summary}")))
    }

    pub(crate) fn check(
        &mut self,
        store: &PostgresStore,
        root: Option<&Path>,
        now_ms: i64,
    ) -> Result<Option<String>, String> {
        self.check_with(now_ms, &mut StoreWorld { store, root })
    }
}

fn summary(sources: &Map<String, Value>) -> String {
    sources
        .iter()
        .map(|(name, source)| match source["bytes"].as_u64() {
            Some(bytes) => format!("{name} {}", crate::disk::gib(bytes)),
            None => format!("{name} not measured"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod shared_cache_tests {
    use super::*;
    use std::path::PathBuf;

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
                .filter(|v| !v.is_empty())
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spawn-sb-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    type SharedCacheCase<'a> = (Option<&'a Path>, &'a [(&'a str, &'a str)], Vec<PathBuf>);

    #[test]
    fn shared_build_cache_roots_opt_in_and_dedup() {
        let base = temp_dir("shared");
        let (ws, xdg, custom) = (
            base.join("workspaces"),
            base.join("xdg"),
            base.join("custom-caches"),
        );
        let shared_default = ws.join(".caches");
        for d in [&ws, &xdg, &shared_default, &custom] {
            std::fs::create_dir_all(d).unwrap();
        }
        let link = base.join("shared-link");
        std::os::unix::fs::symlink(&xdg, &link).unwrap();
        let (xs, ws_s, cs, ls) = (
            xdg.to_str().unwrap(),
            ws.to_str().unwrap(),
            custom.to_str().unwrap(),
            link.to_str().unwrap(),
        );
        let missing_ws = base.join("missing-ws");

        let cases: &[SharedCacheCase<'_>] = &[
            (Some(&ws), &[("XDG_CACHE_HOME", xs)], vec![xdg.clone()]),
            (
                Some(&ws),
                &[("XDG_CACHE_HOME", xs), ("SPAWN_SHARED_BUILD_CACHES", "1")],
                vec![xdg.clone(), shared_default.clone()],
            ),
            (
                None,
                &[
                    ("XDG_CACHE_HOME", xs),
                    ("SPAWN_WORKSPACE_ROOT", ws_s),
                    ("SPAWN_SHARED_BUILD_CACHES", "true"),
                ],
                vec![xdg.clone(), shared_default],
            ),
            (
                Some(&ws),
                &[("XDG_CACHE_HOME", xs), ("SPAWN_SHARED_BUILD_CACHE_DIR", cs)],
                vec![xdg.clone(), custom.clone()],
            ),
            (
                Some(&ws),
                &[("XDG_CACHE_HOME", xs), ("SPAWN_SHARED_BUILD_CACHE_DIR", ls)],
                vec![xdg.clone()],
            ),
            (
                Some(&missing_ws),
                &[("XDG_CACHE_HOME", xs), ("SPAWN_SHARED_BUILD_CACHES", "1")],
                vec![xdg.clone()],
            ),
            (
                Some(&ws),
                &[
                    ("XDG_CACHE_HOME", xs),
                    ("SPAWN_SHARED_BUILD_CACHE_DIR", "/etc"),
                ],
                vec![xdg.clone()],
            ),
        ];
        for (root, pairs, expected) in cases {
            assert_eq!(build_cache_roots_for(*root, env_of(pairs)), *expected);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shared_cache_roots_empty_missing_zero_byte_and_symlink_boundaries() {
        let base = temp_dir("edge");
        let (ws, xdg) = (base.join("ws"), base.join("xdg"));
        let (empty_cache, zero_cache, outside) = (
            base.join("empty-cache"),
            base.join("zero-byte-cache"),
            base.join("outside-target"),
        );
        for d in [&ws, &xdg, &empty_cache, &zero_cache, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(zero_cache.join("zero.bin"), b"").unwrap();
        std::fs::write(outside.join("data.bin"), b"outside").unwrap();
        let regular_file = base.join("regular-file.txt");
        std::fs::write(&regular_file, b"not a directory").unwrap();
        let broken_link = base.join("broken-link");
        std::os::unix::fs::symlink(base.join("non-existent-target"), &broken_link).unwrap();
        let loop_link = base.join("loop-link");
        std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();

        let xs = xdg.to_str().unwrap();
        let missing = base.join("does-not-exist");
        for (dir, included) in [
            (&missing, false),
            (&empty_cache, true),
            (&zero_cache, true),
            (&broken_link, false),
            (&regular_file, false),
            (&loop_link, false),
        ] {
            let want = if included {
                vec![xdg.clone(), dir.clone()]
            } else {
                vec![xdg.clone()]
            };
            assert_eq!(
                build_cache_roots_for(
                    Some(&ws),
                    env_of(&[
                        ("XDG_CACHE_HOME", xs),
                        ("SPAWN_SHARED_BUILD_CACHE_DIR", dir.to_str().unwrap())
                    ])
                ),
                want
            );
        }
        assert_eq!(
            build_cache_roots_for(
                Some(&ws),
                env_of(&[("XDG_CACHE_HOME", xs), ("SPAWN_SHARED_BUILD_CACHES", "1")])
            ),
            vec![xdg.clone()]
        );

        let link_out = ws.join(".caches");
        std::os::unix::fs::symlink(&outside, &link_out).unwrap();
        assert_eq!(
            build_cache_roots_for(
                Some(&ws),
                env_of(&[("XDG_CACHE_HOME", xs), ("SPAWN_SHARED_BUILD_CACHES", "1")])
            ),
            vec![xdg.clone(), link_out]
        );
        assert_eq!(
            build_cache_roots_for(
                Some(&ws),
                env_of(&[
                    ("XDG_CACHE_HOME", xs),
                    ("BUN_INSTALL_CACHE_DIR", outside.to_str().unwrap()),
                    ("SPAWN_SHARED_BUILD_CACHES", "1"),
                ])
            ),
            vec![xdg, outside]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn storage_bytes_json_field_stability_and_zero_byte_accounting() {
        let mk = |name: &'static str, root: Option<&str>| Source {
            name,
            roots: root.into_iter().map(PathBuf::from).collect(),
            exclude: Vec::new(),
        };
        let list = [
            mk(TRANSCRIPTS, Some("/srv/transcripts")),
            mk(BUILD_CACHE, Some("/srv/cache")),
            mk(SCRATCH, None),
        ];
        let input = script_input(&list, 1200);
        assert_eq!(input["bound_secs"], 1200);
        assert_eq!(input["sources"].as_array().unwrap().len(), 2);
        assert_eq!(
            input["sources"][0],
            json!({"name": "transcripts", "roots": ["/srv/transcripts"], "exclude": []})
        );
        assert_eq!(input["sources"][1]["name"], "build_cache");

        let zero = script_sources(
            &list,
            &Ok(json!({ "sources": [
                {"name": "transcripts", "bytes": 0, "files": 0, "unreadable": 0, "seconds": 0.05},
                {"name": "build_cache", "bytes": 0, "files": 4, "unreadable": 0, "seconds": 0.12},
            ]})),
        );
        assert_eq!(zero["transcripts"]["bytes"], 0);
        assert_eq!(zero["build_cache"]["files"], 4);
        assert_eq!(zero["scratch"], json!({"not_measured": "no root to read"}));

        let err = script_sources(&list, &Err("killed by signal".into()));
        assert_eq!(
            err["transcripts"],
            json!({"not_measured": "the extents script: killed by signal"})
        );
        assert_eq!(err["scratch"], json!({"not_measured": "no root to read"}));

        let ob = script_sources(
            &list,
            &Ok(json!({ "sources": [{"name": "transcripts", "over_bound": true, "files": 999}] })),
        );
        assert_eq!(
            ob["transcripts"],
            json!({"not_measured": "over its bound of 1200 s (999 files read)"})
        );
        assert_eq!(
            ob["build_cache"],
            json!({"not_measured": "the extents script gave no answer for it"})
        );

        let tmp = temp_dir("session");
        let status_file = tmp.join("status.json");
        std::fs::write(&status_file, r#"{"estimated_bytes": 0}"#).unwrap();
        let sb = session_backups(Some(&status_file));
        assert_eq!(sb, json!({"bytes": 0}));
        assert_eq!(
            session_backups(None),
            json!({"not_measured": "no status file is configured"})
        );
        let db = live_database(Ok(json!({"bytes": 0})));
        assert_eq!(db, json!({"bytes": 0}));
        let tdb = test_databases(
            &[
                ("role1".into(), "url1".into()),
                ("role2".into(), "url2".into()),
            ],
            |url| Ok(json!({"name": "db_test", "bytes": if url == "url1" { 0 } else { 100 }})),
        );
        assert_eq!(tdb, json!({"bytes": 0, "databases": 1}));

        let mut full = zero;
        full.insert(SESSION_BACKUPS.into(), sb);
        full.insert(TEST_DATABASES.into(), tdb);
        full.insert(LIVE_DATABASE.into(), db);
        let rec = json!({ "type": "host.storage_bytes", "sources": full });
        let keys = rec["sources"].as_object().unwrap();
        for k in [
            TRANSCRIPTS,
            BUILD_CACHE,
            SCRATCH,
            SESSION_BACKUPS,
            TEST_DATABASES,
            LIVE_DATABASE,
        ] {
            assert!(keys.contains_key(k), "missing {k}");
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
