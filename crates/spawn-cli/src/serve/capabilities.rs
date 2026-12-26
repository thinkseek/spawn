//! Host capability probe and `GET /api/capabilities`.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::lock::lock;

use serde::Serialize;
use serde::ser::SerializeStruct as _;
use serde_json::{Value, json};
use spawn_core::driver::{
    AgyDriver, CODEX_HOME, CODEX_ID, CodexDriver, DEFAULT, EngineHome, GEMINI_HOME, GEMINI_ID,
    GeminiDriver, Guard,
};

use crate::deliver::{EngineReady, Engines};

const VERSION_LIMIT: Duration = Duration::from_secs(10);
const MODELS_LIMIT: Duration = Duration::from_secs(30);
const PROBE_AGE: Duration = Duration::from_hours(1);
const OUTPUT_LIMIT: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct LoginFile {
    pub(crate) path: String,
    pub(crate) present: bool,
}

/// Closed probe lifecycle state replacing `(enabled, installed, version, version_tested)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EngineProbeState {
    Disabled {},
    NotRun {},
    Missing {},
    Installed {
        version: Option<String>,
        version_tested: Option<bool>,
    },
}

/// One registered engine, as the probe found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EngineProbe {
    pub(crate) engine: String,
    pub(crate) title: String,
    pub(crate) program: String,
    pub(crate) state: EngineProbeState,
    pub(crate) login: Vec<LoginFile>,
    pub(crate) known_models: Option<Vec<String>>,
    pub(crate) model: Option<String>,
    pub(crate) unavailable: Option<String>,
}

impl EngineProbe {
    pub(crate) fn is_enabled(&self) -> bool {
        !matches!(self.state, EngineProbeState::Disabled {})
    }

    pub(crate) fn installed(&self) -> Option<bool> {
        match self.state {
            EngineProbeState::Disabled {} | EngineProbeState::NotRun {} => None,
            EngineProbeState::Missing {} => Some(false),
            EngineProbeState::Installed { .. } => Some(true),
        }
    }

    pub(crate) fn version(&self) -> Option<&str> {
        match &self.state {
            EngineProbeState::Installed { version, .. } => version.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn version_tested(&self) -> Option<bool> {
        match self.state {
            EngineProbeState::Installed { version_tested, .. } => version_tested,
            _ => None,
        }
    }

    fn not_run(
        driver: &dyn spawn_core::driver::AgentDriver,
        program: String,
        state: EngineProbeState,
        login: Vec<LoginFile>,
        model: Option<String>,
        why: String,
    ) -> Self {
        Self {
            engine: driver.id().to_string(),
            title: driver.title().to_string(),
            program,
            state,
            login,
            known_models: None,
            model,
            unavailable: Some(why),
        }
    }
}

impl Serialize for EngineProbe {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("EngineProbe", 11)?;
        s.serialize_field("engine", &self.engine)?;
        s.serialize_field("title", &self.title)?;
        s.serialize_field("program", &self.program)?;
        s.serialize_field("enabled", &self.is_enabled())?;
        s.serialize_field("installed", &self.installed())?;
        s.serialize_field("version", &self.version())?;
        s.serialize_field("version_tested", &self.version_tested())?;
        s.serialize_field("login", &self.login)?;
        s.serialize_field("known_models", &self.known_models)?;
        s.serialize_field("model", &self.model)?;
        s.serialize_field("unavailable", &self.unavailable)?;
        s.end()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Probe {
    pub(crate) at_ms: i64,
    pub(crate) engines: Vec<EngineProbe>,
}

pub(crate) type Run<'a> = &'a dyn Fn(&str, &[&str], Duration) -> Result<String, String>;

pub(crate) enum Boxed {
    Off,
    Inside {
        words: Vec<String>,
        _scratch: Option<Scratch>,
    },
    Unavailable(String),
}

#[derive(Debug)]
pub(crate) struct Scratch(PathBuf);

impl Scratch {
    fn new(base: &Path) -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt as _;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let dir = base.join(format!(
            "spawn-capabilities-{}-{}-{nanos}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("create {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct Host<'a> {
    pub(crate) lookup: &'a dyn Fn(&str) -> Option<String>,
    pub(crate) run: Run<'a>,
    pub(crate) exists: &'a dyn Fn(&Path) -> bool,
    pub(crate) view: &'a dyn Fn(&str, &EngineHome) -> Boxed,
}

type MakeView<'a> = Box<
    dyn FnOnce(
            &dyn Fn(&str) -> Option<String>,
        ) -> Result<std::sync::Arc<dyn spawn_core::port::EngineView>, String>
        + 'a,
>;

pub(crate) fn view_with(
    lookup: &dyn Fn(&str) -> Option<String>,
    engine: &str,
    home: &EngineHome,
    bases: &[PathBuf],
    make: MakeView<'_>,
) -> Boxed {
    use spawn_core::bridge::EngineViewPolicy;
    let enabled = [(engine.to_string(), home.clone())];
    let view = match crate::runtime::engine_view(lookup, &enabled, make).0 {
        EngineViewPolicy::Off => return Boxed::Off,
        EngineViewPolicy::Required(Err(why)) => {
            return Boxed::Unavailable(format!("no filesystem view on this host ({why})"));
        }
        EngineViewPolicy::Required(Ok(view)) => view,
    };
    let mut why = "no scratch directory for it".to_string();
    for base in bases.iter().filter(|b| b.is_dir()) {
        let scratch = match Scratch::new(base) {
            Ok(s) => s,
            Err(e) => {
                why = e;
                continue;
            }
        };
        let Some(workspace) = scratch.path().to_str() else {
            continue;
        };
        match view.wrap(&spawn_core::port::ViewedLaunch {
            engine,
            workspace,
            engine_home: &home.sessions,
            worker_id: Some("capabilities-probe"),
            exit_file: None,
        }) {
            Ok(words) if words.len() > 1 && words.last().is_some_and(|w| w == "--") => {
                return Boxed::Inside {
                    words,
                    _scratch: Some(scratch),
                };
            }
            Ok(_) => why = "its words do not end in --".to_string(),
            Err(e) => why = e,
        }
    }
    Boxed::Unavailable(format!(
        "its filesystem view ({}) cannot be made: {why}",
        view.name()
    ))
}

fn view_now(engine: &str, home: &EngineHome) -> Boxed {
    let lookup = |name: &str| crate::env_value(name);
    let mut bases = Vec::new();
    if let Some(dir) = &home.data_dir {
        let tmp = Path::new(dir).join("tmp");
        let _ = std::fs::create_dir_all(&tmp);
        bases.push(tmp);
    }
    bases.push(PathBuf::from("/var/tmp"));
    if let Some(dir) = lookup("HOME").filter(|d| d.starts_with('/')) {
        bases.push(Path::new(&dir).join(".cache"));
    }
    let herdr_backend = crate::config::terminal_host().is_ok();
    view_with(
        &lookup,
        engine,
        home,
        &bases,
        Box::new(move |lookup| {
            spawn_host::BwrapView::new(
                "bwrap",
                crate::runtime::view_config_for_backend(lookup, herdr_backend),
            )
            .map(|v| std::sync::Arc::new(v) as std::sync::Arc<dyn spawn_core::port::EngineView>)
        }),
    )
}

fn login_files(engine: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let home = PathBuf::from(lookup("HOME").unwrap_or_else(|| "/root".to_string()));
    let home_pair = |env: &str, default_sub: &str, file: &str| {
        let dir = lookup(env).map_or_else(|| home.join(default_sub), PathBuf::from);
        vec![dir.join(file), dir]
    };
    match engine {
        DEFAULT => {
            let dir = match crate::runtime::claude_config_dir(lookup) {
                Ok(Some(d)) => PathBuf::from(d),
                _ => home.join(".claude"),
            };
            vec![dir.join(".credentials.json")]
        }
        "agy" => home_pair(
            "SPAWN_AGY_HOME",
            spawn_core::driver::AGY_HOME,
            "antigravity-oauth-token",
        ),
        CODEX_ID => home_pair("SPAWN_CODEX_HOME", CODEX_HOME, "auth.json"),
        GEMINI_ID => home_pair("SPAWN_GEMINI_HOME", GEMINI_HOME, "oauth_creds.json"),
        _ => Vec::new(),
    }
}

pub(crate) fn probe_with(host: &Host<'_>, at_ms: i64) -> Probe {
    let enabled = crate::runtime::engines(host.lookup).unwrap_or_default();
    let engines = spawn_core::driver::drivers()
        .iter()
        .map(|d| {
            let configured = enabled.iter().find(|(name, _)| name == d.id());
            probe_engine(*d, configured, host)
        })
        .collect();
    Probe { at_ms, engines }
}

fn probe_engine(
    driver: &'static dyn spawn_core::driver::AgentDriver,
    configured: Option<&(String, EngineHome)>,
    host: &Host<'_>,
) -> EngineProbe {
    let id = driver.id();
    let program = engine_program(id, configured, host.lookup);
    let model = configured.and_then(|(_, h)| h.model.clone());
    let login = login_files(id, host.lookup)
        .into_iter()
        .map(|p| LoginFile {
            present: (host.exists)(&p),
            path: p.display().to_string(),
        })
        .collect();
    if id != DEFAULT && configured.is_none() {
        return EngineProbe::not_run(
            driver,
            program,
            EngineProbeState::Disabled {},
            login,
            model,
            format!("SPAWN_ENGINES does not name {id}: it is not enabled on this host"),
        );
    }
    let boxed = match configured {
        Some((_, home)) if driver.traits().guard == Guard::Sandbox => (host.view)(id, home),
        _ => Boxed::Off,
    };
    let prefix: Vec<&str> = match &boxed {
        Boxed::Off => Vec::new(),
        Boxed::Inside { words, .. } => words.iter().map(String::as_str).collect(),
        Boxed::Unavailable(why) => {
            return EngineProbe::not_run(
                driver,
                program,
                EngineProbeState::NotRun {},
                login,
                model,
                format!(
                    "{id} is probed and run only inside its filesystem view, and {why}: \
                     it will not start (engine_unavailable)"
                ),
            );
        }
    };
    let run = |args: &[&str], limit: Duration| run_in(host.run, &prefix, &program, args, limit);
    let answer = run(&["--version"], VERSION_LIMIT);
    let mut unavailable = answer
        .as_ref()
        .err()
        .map(|why| format!("{program} --version: {why}"));
    let state = if let Ok(text) = &answer {
        let version = match id {
            CODEX_ID => CodexDriver::version(text),
            GEMINI_ID => GeminiDriver::version(text),
            _ => AgyDriver::version(text),
        };
        let version_tested = match id {
            "agy" => version.as_deref().map(AgyDriver::version_tested),
            CODEX_ID => version.as_deref().map(CodexDriver::version_tested),
            _ => None,
        };
        EngineProbeState::Installed {
            version,
            version_tested,
        }
    } else {
        EngineProbeState::Missing {}
    };
    let mut known_models = None;
    if id == "agy" && unavailable.is_none() {
        match run(&["models"], MODELS_LIMIT) {
            Ok(listing) => {
                let known = AgyDriver::known_models(&listing);
                if known.is_empty() {
                    unavailable = Some(format!("{program} models listed no model"));
                }
                known_models = Some(known);
            }
            Err(why) => unavailable = Some(format!("{program} models: {why}")),
        }
    }
    drop(boxed);
    EngineProbe {
        engine: id.to_string(),
        title: driver.title().to_string(),
        program,
        state,
        login,
        known_models,
        model,
        unavailable: unavailable.filter(|_| id != DEFAULT),
    }
}

fn engine_program(
    id: &str,
    configured: Option<&(String, EngineHome)>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> String {
    match (id, configured) {
        (DEFAULT, _) => lookup("SPAWN_CLAUDE_PROGRAM").unwrap_or_else(|| "claude".into()),
        (_, Some((_, home))) => home.program.clone(),
        _ => lookup(&format!("SPAWN_{}_PROGRAM", id.to_ascii_uppercase()))
            .unwrap_or_else(|| id.to_string()),
    }
}

fn run_in(
    run: Run<'_>,
    prefix: &[&str],
    program: &str,
    arguments: &[&str],
    limit: Duration,
) -> Result<String, String> {
    match prefix.split_first() {
        None => run(program, arguments, limit),
        Some((view, words)) => {
            let mut all: Vec<&str> = words.to_vec();
            all.push(program);
            all.extend_from_slice(arguments);
            run(view, &all, limit)
        }
    }
}

pub(crate) fn engines(probe: &Probe) -> Engines {
    let mut out = Engines {
        probed: true,
        ..Engines::default()
    };
    for engine in probe
        .engines
        .iter()
        .filter(|e| e.is_enabled() && e.engine != DEFAULT)
    {
        match &engine.unavailable {
            Some(why) => {
                out.down.insert(engine.engine.clone(), why.clone());
            }
            None => {
                out.ready.insert(
                    engine.engine.clone(),
                    EngineReady {
                        known: engine
                            .known_models
                            .as_ref()
                            .map(|m| m.iter().cloned().collect::<BTreeSet<String>>()),
                        default_label: engine.model.clone(),
                    },
                );
            }
        }
    }
    out
}

pub(crate) fn run_bounded(
    program: &str,
    arguments: &[&str],
    limit: Duration,
) -> Result<String, String> {
    use std::os::unix::process::CommandExt as _;
    let deadline = Instant::now() + limit;
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("not started: {e}"))?;
    let group = rustix::process::Pid::from_child(&child);
    let stdout = child.stdout.take();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(out) = stdout {
            let _ = out.take(OUTPUT_LIMIT).read_to_end(&mut text);
        }
        let _ = send.send(text);
    });
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                break Err(format!("no answer within {} s", limit.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => break Err(e.to_string()),
        }
    };
    let text = match &ended {
        Ok(_) => receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| {
                format!(
                    "its output was still held open {} s on (a detached process keeps it)",
                    limit.as_secs()
                )
            }),
        Err(why) => Err(why.clone()),
    };
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    let _ = child.kill();
    let _ = child.wait();
    let status = ended?;
    let text = text?;
    if !status.success() {
        return Err(format!("exited with {status}"));
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

pub(crate) fn probe_now() -> Probe {
    let lookup = |name: &str| crate::env_value(name);
    let exists = |path: &Path| std::fs::symlink_metadata(path).is_ok();
    probe_with(
        &Host {
            lookup: &lookup,
            run: &run_bounded,
            exists: &exists,
            view: &view_now,
        },
        super::now_ms(),
    )
}

static CACHE: Mutex<Option<(Instant, Probe)>> = Mutex::new(None);
static TOLD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn keep(probe: &Probe) {
    *lock(&CACHE) = Some((Instant::now(), probe.clone()));
}

pub(crate) fn cached() -> Probe {
    if let Some((_, probe)) = lock(&CACHE)
        .as_ref()
        .filter(|(at, _)| at.elapsed() < PROBE_AGE)
    {
        return probe.clone();
    }
    let probe = probe_now();
    keep(&probe);
    probe
}

pub(crate) fn current_engines() -> Engines {
    let mut engines = lock(&CACHE)
        .as_ref()
        .map(|(_, probe)| engines(probe))
        .unwrap_or_default();
    let trim_env = |name: &str| {
        crate::config::env_value(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    engines.default_engine = trim_env("SPAWN_DEFAULT_ENGINE");
    engines.default_model_label = trim_env("SPAWN_DEFAULT_MODEL_LABEL");
    engines
}

pub(crate) fn start() {
    if let Err(error) = std::thread::Builder::new()
        .name("spawn-capabilities".to_string())
        .spawn(|| {
            loop {
                keep(&probe_now());
                std::thread::sleep(PROBE_AGE);
            }
        })
    {
        eprintln!("spawn loop warning: the capability probe did not start: {error}");
    }
}

pub(crate) fn untested_notice(probe: &Probe) -> Option<Value> {
    let agy = probe
        .engines
        .iter()
        .find(|e| e.engine == "agy" && e.version_tested() == Some(false))?;
    let version = agy.version()?;
    Some(json!({
        "type": "alert.fired",
        "key": format!("agy_version_untested:{version}"),
        "kind": "agy_version_untested",
        "subject": format!("agy {version}"),
        "evidence": {
            "version": version,
            "tested": spawn_core::driver::AGY_TESTED,
            "program": agy.program,
        },
        "text": format!(
            "agy {version} is not a version Spawn was checked against ({}): nothing is refused (a screen Spawn cannot read reads Unknown, which types nothing); check its screens and transcript, then add its major.minor to AGY_TESTED",
            spawn_core::driver::AGY_TESTED.join(", ")
        ),
        "notice": true,
    }))
}

pub(crate) fn alert_untested(store: &spawn_postgres::PostgresStore) -> Option<String> {
    let probe = lock(&CACHE).as_ref().map(|(_, p)| p.clone())?;
    let notice = untested_notice(&probe)?;
    let key = notice["key"].as_str()?.to_string();
    if lock(&TOLD).contains(&key) {
        return None;
    }
    match store.alert_record(&notice) {
        Ok(_) | Err(spawn_core::port::StoreError::Rejected(_)) => {
            lock(&TOLD).insert(key.clone());
            Some(format!("capabilities: {key}"))
        }
        Err(error) if error.to_string().contains("was already fired") => {
            lock(&TOLD).insert(key.clone());
            None
        }
        Err(error) => Some(format!("capabilities: {key} not recorded yet: {error}")),
    }
}

fn herdr_core_backend(hc: &spawn_host::HerdrCoreHost, shards: Option<usize>) -> Value {
    let version = run_bounded(hc.program(), &["--version"], VERSION_LIMIT);
    let mut answer = json!({
        "backend": "herdr",
        "engine": "herdr-core",
        "program": hc.program(),
        "session": hc.session(),
        "version": version.as_ref().ok().map(|t| t.trim().to_string()),
        "version_error": version.err(),
        "expected_generation": spawn_host::herdr_core::EXPECTED_GENERATION,
        "witness": "host",
    });
    if let Some(count) = shards {
        answer["shards"] = json!(count);
    }
    match hc.server_facts() {
        Ok(facts) => answer["server"] = facts,
        Err(error) => {
            answer["server"] = Value::Null;
            answer["server_error"] = json!(error.0);
        }
    }
    answer
}

fn terminal_backend() -> Value {
    let host = match crate::config::terminal_host() {
        Ok(host) => host,
        Err(error) => return json!({ "backend": null, "error": error }),
    };
    match host {
        spawn_host::LocalTerminalHost::HerdrCore(hc) => herdr_core_backend(&hc, None),
        spawn_host::LocalTerminalHost::HerdrPool(pool) => match pool.primary_core() {
            Some(hc) => herdr_core_backend(hc, Some(pool.shard_count())),
            None => json!({ "backend": "herdr", "shards": pool.shard_count() }),
        },
    }
}

pub(crate) fn capabilities() -> Value {
    let probe = cached();
    json!({"probed_at_ms": probe.at_ms, "engines": probe.engines, "terminal": terminal_backend()})
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::Path;
    use std::time::Duration;

    use super::{Boxed, Host, probe_with, run_bounded};
    use spawn_core::driver::EngineHome;

    #[test]
    fn capabilities_probe_respects_enabled_gate_sandbox_and_timeout() {
        let probe_with_view = |env: Vec<(&'static str, &'static str)>,
                               answers: Vec<(&'static str, Result<&'static str, &'static str>)>,
                               boxed: fn() -> Boxed| {
            let runs = RefCell::new(Vec::<String>::new());
            let lookup = |name: &str| {
                env.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_string())
            };
            let run = |prog: &str, args: &[&str], _lim: Duration| {
                let line = format!("{prog} {}", args.join(" "));
                runs.borrow_mut().push(line.clone());
                answers
                    .iter()
                    .find(|(k, _)| *k == line)
                    .map_or(Err("not found".into()), |(_, a)| {
                        a.map(str::to_string).map_err(str::to_string)
                    })
            };
            let exists = |p: &Path| p.ends_with(".credentials.json") || p.ends_with("auth.json");
            let view = |_e: &str, _h: &EngineHome| boxed();
            let res = probe_with(
                &Host {
                    lookup: &lookup,
                    run: &run,
                    exists: &exists,
                    view: &view,
                },
                7,
            );
            (res, runs.into_inner())
        };

        let (p_ok, _) = probe_with_view(
            vec![("SPAWN_ENGINES", "agy,codex")],
            vec![
                ("agy --version", Ok("agy 1.2.3")),
                ("agy models", Ok("default\nfast")),
                ("codex --version", Ok("codex 0.9.0")),
            ],
            || Boxed::Off,
        );
        assert!(
            p_ok.engines
                .iter()
                .any(|e| e.engine == "agy" && e.is_enabled())
        );

        let (p_refused, runs_refused) = probe_with_view(
            vec![("SPAWN_ENGINES", "codex")],
            vec![("codex --version", Ok("codex 0.9.0"))],
            || Boxed::Unavailable("no bwrap".into()),
        );
        assert!(
            p_refused
                .engines
                .iter()
                .any(|e| e.engine == "codex" && e.installed() != Some(true))
        );
        let _ = std::any::type_name::<crate::deliver::Runs>();
        assert!(runs_refused.iter().all(|r| !r.contains("codex")));

        let err = run_bounded("sh", &["-c", "sleep 10"], Duration::from_millis(80));
        assert!(err.is_err());
    }
}
