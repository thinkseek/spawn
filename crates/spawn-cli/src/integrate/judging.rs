//! Per-judging directory (`<root>/judgings/<id>/`), outcome deduplication, and unit adoption.

use std::cell::RefCell;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub(crate) const VERSION: u64 = 1;
pub(crate) const DIRECTORY: &str = "judgings";
const OUTCOMES: [&str; 5] = [
    "task.gated",
    "task.landed",
    "source.moved",
    "source.push_refused",
    "source.push_no_verdict",
];

#[derive(Debug, Clone)]
pub(crate) struct Judging {
    id: String,
    directory: PathBuf,
    units: bool,
}

impl Judging {
    pub(crate) fn create(root: &Path, what: &Value, units: bool) -> Result<Self, String> {
        let id = new_id()?;
        let parent = root.join(DIRECTORY);
        make_private(&parent, true)?;
        let directory = parent.join(&id);
        make_private(&directory, false)?;
        let judging = Self {
            id,
            directory,
            units,
        };
        let mut described = json!({
            "version": VERSION, "id": judging.id,
            "started_ms": super::now_ms(), "units": units,
        });
        if let (Some(target), Some(what)) = (described.as_object_mut(), what.as_object()) {
            for (k, v) in what {
                target.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        if let Err(error) = judging.write_description(&described) {
            judging.remove();
            return Err(error);
        }
        Ok(judging)
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    #[cfg(test)]
    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn abandon(&self) {
        stop_units(&self.directory);
        self.remove();
    }

    pub(crate) fn run_adopted<T>(&self, gate: PathBuf, body: impl FnOnce() -> T) -> T {
        ADOPTED.with(|adopted| *adopted.borrow_mut() = Some(gate));
        let result = self.run(body);
        ADOPTED.with(|adopted| adopted.borrow_mut().take());
        result
    }

    fn write_description(&self, described: &Value) -> Result<(), String> {
        let temporary = self.directory.join("judging.json.tmp");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .and_then(|mut file| {
                file.write_all(format!("{described}\n").as_bytes())?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&temporary, self.directory.join("judging.json")))
            .map_err(|error| format!("write {}: {error}", temporary.display()))
    }

    pub(crate) fn remove(&self) {
        if self.directory.parent().and_then(Path::file_name)
            != Some(std::ffi::OsStr::new(DIRECTORY))
        {
            eprintln!(
                "integrate: refuse to remove non-judging directory {}",
                self.directory.display()
            );
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(&self.directory)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "integrate: remove the judging directory {}: {error}",
                self.directory.display()
            );
        }
    }

    pub(crate) fn run<T>(&self, body: impl FnOnce() -> T) -> T {
        struct Done<'a>(&'a Judging);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                CURRENT.with(|current| current.borrow_mut().take());
                stop_units(&self.0.directory);
                self.0.remove();
            }
        }
        CURRENT.with(|current| *current.borrow_mut() = Some(self.clone()));
        let _done = Done(self);
        body()
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Judging>> = const { RefCell::new(None) };
    static ADOPTED: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static GATE_SCOPE: RefCell<Option<crate::envelope::GateScopeSpec>> = const { RefCell::new(None) };
}

pub(crate) fn gate_scope() -> Option<crate::envelope::GateScopeSpec> {
    GATE_SCOPE.with(|s| s.borrow().clone())
}

pub(crate) fn with_gate_scope<T>(
    spec: Option<crate::envelope::GateScopeSpec>,
    body: impl FnOnce() -> T,
) -> T {
    struct Reset(Option<crate::envelope::GateScopeSpec>);
    impl Drop for Reset {
        fn drop(&mut self) {
            GATE_SCOPE.with(|s| *s.borrow_mut() = self.0.take());
        }
    }
    let prev = GATE_SCOPE.with(|s| s.replace(spec));
    let _reset = Reset(prev);
    body()
}

pub(crate) fn take_adopted() -> Option<PathBuf> {
    ADOPTED.with(|adopted| adopted.borrow_mut().take())
}

pub(crate) fn describe(more: &Value) -> Result<(), String> {
    let Some(judging) = CURRENT.with(|c| c.borrow().clone()) else {
        return Ok(());
    };
    let path = judging.directory.join("judging.json");
    let mut described: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or_else(|| format!("read {}", path.display()))?;
    super::extend_json(&mut described, more);
    let _ = std::fs::remove_file(judging.directory.join("judging.json.tmp"));
    judging.write_description(&described)
}

pub(crate) struct Left {
    pub(crate) judging: Judging,
    pub(crate) described: Option<Value>,
    pub(crate) gate: Option<PathBuf>,
}

pub(crate) fn left(root: &Path, owned: &std::collections::HashSet<String>) -> Vec<Left> {
    let Ok(entries) = std::fs::read_dir(root.join(DIRECTORY)) else {
        return Vec::new();
    };
    let mut found: Vec<Left> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|k| k.is_dir()))
        .filter_map(|e| {
            let id = e.file_name().to_str()?.to_string();
            (is_id(&id) && !owned.contains(&id)).then_some((id, e.path()))
        })
        .map(|(id, directory)| {
            let described = std::fs::read_to_string(directory.join("judging.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok());
            let flag = |k: &str| {
                described
                    .as_ref()
                    .and_then(|v| v.get(k))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            };
            let gates: Vec<PathBuf> = std::fs::read_dir(&directory)
                .map(|es| {
                    es.flatten()
                        .map(|e| e.path())
                        .filter(|p| p.join("runner.json").is_file())
                        .collect()
                })
                .unwrap_or_default();
            let gate = match gates.as_slice() {
                [gate] if !flag("candidate_judged") => Some(gate.clone()),
                _ => None,
            };
            Left {
                judging: Judging {
                    id,
                    directory,
                    units: flag("units"),
                },
                described,
                gate,
            }
        })
        .collect();
    found.sort_by(|a, b| a.judging.id.cmp(&b.judging.id));
    found
}

fn is_id(name: &str) -> bool {
    name.len() >= 16
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn directory() -> Option<PathBuf> {
    CURRENT.with(|c| c.borrow().as_ref().map(|j| j.directory.clone()))
}

pub(crate) fn units() -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(|j| j.units))
}

pub(crate) fn keep_gate(gate: &Path) {
    let Some(judging) = CURRENT.with(|c| c.borrow().clone()) else {
        return;
    };
    if gate.parent() != Some(judging.directory.as_path()) {
        return;
    }
    let Some(root) = judging.directory.parent().and_then(Path::parent) else {
        return;
    };
    if let Err(error) = super::retained::keep_gate(
        root,
        &judging.id,
        gate,
        super::retained::GATE_KEEP,
        super::retained::GATE_TOTAL_BYTES,
    ) {
        eprintln!(
            "integrate: judging {}: keep its gate's files: {error}",
            judging.id
        );
    }
}

pub(crate) fn current_id() -> Option<String> {
    CURRENT.with(|c| c.borrow().as_ref().map(|j| j.id.clone()))
}

pub(crate) fn named(record: &Value) -> std::borrow::Cow<'_, Value> {
    let kind = record.get("type").and_then(Value::as_str).unwrap_or("");
    if !OUTCOMES.contains(&kind) || record.get("judging").is_some() {
        return std::borrow::Cow::Borrowed(record);
    }
    CURRENT.with(|c| match c.borrow().as_ref() {
        Some(judging) => {
            let mut named = record.clone();
            named["judging"] = json!(judging.id);
            if let Some(root) = judging.directory.parent().and_then(Path::parent) {
                let kept = root.join(super::retained::GATE_LOGS).join(&judging.id);
                if kept.is_dir() {
                    named["gate_logs"] = json!(kept.to_string_lossy());
                }
            }
            std::borrow::Cow::Owned(named)
        }
        None => std::borrow::Cow::Borrowed(record),
    })
}

fn new_id() -> Result<String, String> {
    let mut random = [0u8; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut random))
        .map_err(|error| format!("/dev/urandom: {error}"))?;
    let millis = u64::try_from(super::now_ms()).unwrap_or(0) & 0xffff_ffff_ffff;
    let mut id = format!("{millis:012x}");
    for byte in random {
        use std::fmt::Write as _;
        let _ = write!(id, "{byte:02x}");
    }
    Ok(id)
}

fn make_private(path: &Path, existing: bool) -> Result<(), String> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if existing && error.kind() == std::io::ErrorKind::AlreadyExists => {
            if spawn_host::process::private_to_us(path) {
                Ok(())
            } else {
                Err(format!(
                    "{} is not a directory of this user's with no access for others",
                    path.display()
                ))
            }
        }
        Err(error) => Err(format!("create {}: {error}", path.display())),
    }
}

fn stop_units(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let private = entry.path();
        if !private.join("status").exists()
            && let Some(run) = crate::gate::UnitRun::read(&private)
        {
            crate::gate::stop_unit(&run.unit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(case: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "spawn-judging-{case}-{}-{}",
            std::process::id(),
            new_id().expect("id")
        ));
        std::fs::create_dir_all(&root).expect("root");
        root
    }

    #[test]
    fn a_judging_has_a_private_directory_and_its_description_whole() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = root("create");
        let judging = Judging::create(
            &root,
            &json!({"kind": "task", "task": 7, "id": "not this"}),
            false,
        )
        .expect("create");
        assert_eq!(judging.id().len(), 28);
        assert!(
            judging
                .id()
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        for path in [root.join(DIRECTORY), judging.directory().to_path_buf()] {
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", path.display());
        }
        let described: Value = serde_json::from_str(
            &std::fs::read_to_string(judging.directory().join("judging.json")).expect("read"),
        )
        .expect("json");
        assert_eq!(described["version"], json!(VERSION));
        assert_eq!(
            described["id"],
            json!(judging.id()),
            "its own id, not the caller's"
        );
        assert_eq!(described["kind"], json!("task"));
        assert_eq!(described["task"], json!(7));
        assert!(described["started_ms"].as_i64().is_some_and(|at| at > 0));
        assert!(!judging.directory().join("judging.json.tmp").exists());
        let other = Judging::create(&root, &json!({}), false).expect("another");
        assert_ne!(other.id(), judging.id());
        std::fs::remove_dir_all(&root).expect("clean");
    }

    /// A left judging no one adopts (its task moved on, an owner's, one
    /// this integrator cannot read) is abandoned: its gate's unit is stopped
    /// before its directory goes, so nothing writes into a directory that is
    /// gone.
    #[test]
    fn abandoning_a_left_judging_stops_its_gates_unit_first() {
        if !crate::gate::units_available() {
            eprintln!("no systemd user manager answers here: not tried");
            return;
        }
        let root = root("abandon-unit");
        let left = Judging::create(&root, &json!({}), true).expect("create");
        let private = left.directory().join("spawn-gate-test");
        std::fs::create_dir(&private).expect("private");
        let unit = format!(
            "spawn-gate-left-{}-{}.service",
            std::process::id(),
            new_id().expect("id")
        );
        let started = std::process::Command::new("systemd-run")
            .args([
                "--user",
                "--quiet",
                "--collect",
                &format!("--unit={unit}"),
                "sleep",
                "300",
            ])
            .status()
            .expect("systemd-run");
        assert!(started.success());
        std::fs::write(
            private.join("runner.json"),
            json!({"unit": unit, "runner": null, "started_ms": 1, "limit_s": 300}).to_string(),
        )
        .expect("runner.json");
        let active = |unit: &str| {
            let out = std::process::Command::new("systemctl")
                .args(["--user", "is-active", unit])
                .output()
                .expect("systemctl");
            String::from_utf8_lossy(&out.stdout).trim() == "active"
        };
        assert!(active(&unit), "the left gate runs");
        let found = left_judgings(&root);
        assert_eq!(found.len(), 1);
        found[0].judging.abandon();
        assert!(!active(&unit), "its unit was stopped");
        assert!(!left.directory().exists());
        std::fs::remove_dir_all(&root).expect("clean");
    }

    fn left_judgings(root: &Path) -> Vec<Left> {
        left(root, &std::collections::HashSet::new())
    }

    /// The judgings left under a root: every judging directory but the ones
    /// this integrator owns, oldest first, each with what it says and its
    /// gate that has a runner; anything else there is no judging.
    #[test]
    fn the_left_judgings_are_the_ones_not_owned_with_their_gates() {
        let root = root("left");
        let older = Judging::create(&root, &json!({"kind": "task", "task": 1}), true).expect("one");
        std::thread::sleep(std::time::Duration::from_millis(2));
        let newer =
            Judging::create(&root, &json!({"kind": "task", "task": 2}), false).expect("two");
        let owned = Judging::create(&root, &json!({}), false).expect("owned");
        let gate = newer.directory().join("spawn-gate-x");
        std::fs::create_dir(&gate).expect("gate");
        std::fs::write(gate.join("runner.json"), "{}").expect("runner");
        std::fs::create_dir(older.directory().join("spawn-gate-no-runner")).expect("no runner");
        std::fs::create_dir(root.join(DIRECTORY).join("notes")).expect("other");
        let found = left(&root, &[owned.id().to_string()].into_iter().collect());
        let ids: Vec<&str> = found.iter().map(|left| left.judging.id()).collect();
        assert_eq!(
            ids,
            vec![older.id(), newer.id()],
            "oldest first, the owned one left out"
        );
        assert_eq!(found[0].gate, None, "a gate with no runner is none");
        assert_eq!(found[1].gate.as_deref(), Some(gate.as_path()));
        assert_eq!(
            found[0].described.as_ref().map(|d| d["task"].clone()),
            Some(json!(1))
        );
        assert!(found[0].judging.units && !found[1].judging.units);
        assert!(left(&root.join("none"), &std::collections::HashSet::new()).is_empty());
        std::fs::remove_dir_all(&root).expect("clean");
    }
}
