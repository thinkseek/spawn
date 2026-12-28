//! Task/mission-private memory. Global resident memory remains read-only here.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use spawn_core::coord::RECORD_CAP;
use spawn_host::agent_files::read_regular;
use spawn_host::tree_path::TreePath;

use super::context_pack::Record;

pub(crate) const SCOPED_MEMORY: &str = "scoped-memory.json";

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

    fn path(self, root: &Path, note: MemoryNote) -> Result<PathBuf, String> {
        Self::new(self.owner, self.id)?;
        Ok(root
            .join(self.owner.dir())
            .join(self.id.to_string())
            .join(note.file()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoryNote {
    Pitfalls,
    Constraints,
}

impl MemoryNote {
    const fn file(self) -> &'static str {
        match self {
            Self::Pitfalls => "pitfalls.md",
            Self::Constraints => "constraints.md",
        }
    }
}

fn read_note(root: &Path, scope: MemoryScope, note: MemoryNote) -> Result<String, String> {
    let path = scope.path(root, note)?;
    let relative = format!("{}/{}/{}", scope.owner.dir(), scope.id, note.file());
    let limit = u64::try_from(RECORD_CAP).unwrap_or(u64::MAX);
    let (bytes, _, truncated) = match read_regular(root, &TreePath::from(relative.as_str()), limit)
    {
        Ok(Some(note)) => note,
        Ok(None) => return Ok(String::new()),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    if truncated {
        return Err(format!(
            "read {}: note exceeds {RECORD_CAP} bytes",
            path.display()
        ));
    }
    String::from_utf8(bytes).map_err(|error| format!("read {}: {error}", path.display()))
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
