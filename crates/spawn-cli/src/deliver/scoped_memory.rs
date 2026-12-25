//! Task/mission-private memory. Global resident memory remains read-only here.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use super::context_pack::Record;

pub(crate) const SCOPED_MEMORY: &str = "scoped-memory.json";
const MAX_NOTE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
    Task,
    Mission,
}

impl Owner {
    const fn dir(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Mission => "mission",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MemoryScope {
    owner: Owner,
    id: i64,
}

impl MemoryScope {
    pub(crate) fn new(owner: Owner, id: i64) -> Result<Self, String> {
        if id <= 0 {
            return Err("memory scope id must be a positive server-issued integer".into());
        }
        Ok(Self { owner, id })
    }

    pub(crate) const fn id(self) -> i64 {
        self.id
    }

    fn path(self, root: &Path, note: MemoryNote) -> Result<PathBuf, String> {
        Self::new(self.owner, self.id)?;
        Ok(root
            .join(self.owner.dir())
            .join(self.id.to_string())
            .join(note.file()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryNote {
    Pitfalls,
    Constraints,
}

impl MemoryNote {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "pitfalls" => Ok(Self::Pitfalls),
            "constraints" => Ok(Self::Constraints),
            _ => Err("kind must be pitfalls or constraints".into()),
        }
    }

    const fn file(self) -> &'static str {
        match self {
            Self::Pitfalls => "pitfalls.md",
            Self::Constraints => "constraints.md",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryPhase {
    Active,
    Terminal,
}

fn read_note(root: &Path, scope: MemoryScope, note: MemoryNote) -> Result<String, String> {
    let path = scope.path(root, note)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("read {}: {error}", path.display())),
    }
}

pub(crate) fn write_note(
    root: &Path,
    scope: MemoryScope,
    phase: MemoryPhase,
    note: MemoryNote,
    text: &str,
) -> Result<PathBuf, String> {
    if phase == MemoryPhase::Terminal {
        return Err(format!(
            "{} {} is terminal: scoped memory write access is revoked",
            scope.owner.dir(),
            scope.id
        ));
    }
    if text.len() > MAX_NOTE_BYTES {
        return Err(format!(
            "{} is {} bytes; the limit is {MAX_NOTE_BYTES}",
            note.file(),
            text.len()
        ));
    }
    let path = scope.path(root, note)?;
    let parent = path.parent().expect("a note has a scope directory");
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("create {}: {error}", parent.display()))?;
    std::fs::write(&path, text).map_err(|error| format!("write {}: {error}", path.display()))?;
    Ok(path)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ScopeNotes {
    scope: Option<MemoryScope>,
    pitfalls: String,
    constraints: String,
}

impl ScopeNotes {
    fn load(root: &Path, scope: MemoryScope) -> Result<Self, String> {
        Ok(Self {
            scope: Some(scope),
            pitfalls: read_note(root, scope, MemoryNote::Pitfalls)?,
            constraints: read_note(root, scope, MemoryNote::Constraints)?,
        })
    }

    fn is_empty(&self) -> bool {
        self.pitfalls.is_empty() && self.constraints.is_empty()
    }

    fn json(&self) -> Value {
        let scope = self.scope.expect("loaded notes have a scope");
        json!({
            "scope": scope.owner.dir(), "id": scope.id,
            "pitfalls": self.pitfalls, "constraints": self.constraints,
        })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ScopedMemory {
    task: ScopeNotes,
    mission: Option<ScopeNotes>,
}

impl ScopedMemory {
    pub(crate) fn load(root: &Path, task: i64, mission: Option<i64>) -> Result<Self, String> {
        let task = MemoryScope::new(Owner::Task, task)?;
        let mission = mission
            .map(|id| MemoryScope::new(Owner::Mission, id))
            .transpose()?;
        Ok(Self {
            task: ScopeNotes::load(root, task)?,
            mission: mission
                .map(|scope| ScopeNotes::load(root, scope))
                .transpose()?,
        })
    }

    pub(crate) fn record(&self) -> Result<Option<Record>, String> {
        if self.task.is_empty() && self.mission.as_ref().is_none_or(ScopeNotes::is_empty) {
            return Ok(None);
        }
        let promotion_candidates: Vec<Value> = [Some(&self.task), self.mission.as_ref()]
            .into_iter()
            .flatten()
            .flat_map(|notes| {
                let scope = notes.scope.expect("loaded notes have a scope");
                [
                    ("pitfalls", &notes.pitfalls),
                    ("constraints", &notes.constraints),
                ]
                .into_iter()
                .filter(|(_, text)| !text.is_empty())
                .map(move |(kind, text)| {
                    json!({"scope": scope.owner.dir(), "id": scope.id, "kind": kind,
                           "text": text, "global_rule": null})
                })
            })
            .collect();
        let value = json!({
            "version": 1,
            "task": self.task.json(),
            "mission": self.mission.as_ref().map(ScopeNotes::json),
            "promotion_candidates": promotion_candidates,
            "global_experience": "read-only; promotion requires explicit review",
        });
        let bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        Ok(Some(Record::of(bytes)))
    }
}

pub(crate) fn default_root() -> Option<PathBuf> {
    if let Some(root) = crate::config::data_root_dir() {
        return Some(root.join("scoped-memory"));
    }
    crate::config::home_dir().map(|home| home.join(".local/share/spawn-rsi/scoped-memory"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteBody {
    kind: String,
    text: String,
}

fn http_error(status: u16, message: impl Into<String>) -> (u16, String) {
    (status, message.into())
}

fn task_terminal(store: &spawn_postgres::PostgresStore, id: i64) -> Result<bool, String> {
    let board = store.task_label_facts(&[id]).map_err(|e| e.to_string())?;
    let task = board["missions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|mission| mission["tasks"].as_array())
        .flatten()
        .find(|task| task["id"].as_i64() == Some(id));
    let state = task
        .and_then(|task| task["state"].as_str())
        .ok_or_else(|| format!("task {id} does not exist"))?;
    Ok(matches!(state, "accepted" | "landed" | "cancelled"))
}

fn mission_terminal(store: &spawn_postgres::PostgresStore, id: i64) -> Result<bool, String> {
    let mission = store.mission_by_id(id).map_err(|e| e.to_string())?;
    let state = mission
        .as_ref()
        .and_then(|mission| mission["state"].as_str())
        .ok_or_else(|| format!("mission {id} does not exist"))?;
    Ok(matches!(state, "done" | "dropped"))
}

pub(crate) fn write_http(
    body: &[u8],
    owner: Owner,
    raw_id: &str,
) -> Result<(u16, Value), (u16, String)> {
    let id = raw_id
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| http_error(400, "memory scope id must be a positive integer"))?;
    let scope = MemoryScope::new(owner, id).map_err(|e| http_error(400, e))?;
    let request: NoteBody = serde_json::from_slice(body)
        .map_err(|e| http_error(400, format!("invalid scoped-memory JSON: {e}")))?;
    let note = MemoryNote::parse(&request.kind).map_err(|e| http_error(400, e))?;
    let store = crate::open_store().map_err(|e| http_error(500, e))?;
    let terminal = match owner {
        Owner::Task => task_terminal(&store, id),
        Owner::Mission => mission_terminal(&store, id),
    }
    .map_err(|e| {
        let status = if e.contains("does not exist") {
            404
        } else {
            500
        };
        http_error(status, e)
    })?;
    let root = default_root().ok_or_else(|| http_error(500, "no server data root for memory"))?;
    let phase = if terminal {
        MemoryPhase::Terminal
    } else {
        MemoryPhase::Active
    };
    let path = write_note(&root, scope, phase, note, &request.text).map_err(|e| {
        let status = if e.contains("terminal") { 409 } else { 400 };
        http_error(status, e)
    })?;
    Ok((
        200,
        json!({"written": true, "scope": owner.dir(), "id": scope.id(),
               "file": note.file(), "bytes": request.text.len(),
               "path": path.strip_prefix(&root).unwrap_or(&path)}),
    ))
}
