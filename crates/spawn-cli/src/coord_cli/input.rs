//! A contract as a person writes it (`--contract-file`): the parts only
//! its author knows (goal, non-goals, leases, invariants, acceptance), with
//! what Spawn can fill in (the task, its revision and mission, the source,
//! the base, the context bundle) left out or optional. [`ContractInput`]
//! is input, never a record: [`ContractInput::contract`] builds the
//! [`TaskContract`] that is recorded.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use spawn_core::coord::{
    Acceptance, BaseRef, ContextRef, ContractSplitRef, FileLockLease, Invariant, NonEmpty,
    RECORD_CAP, Sha256, TaskContract, Text,
};

use spawn_host::tree_path::TreePath;

use crate::coord_store::protected::ProtectedList;

/// A `--contract-file`: JSON, every field but `goal` optional.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContractInput {
    /// What the task is for.
    pub(crate) goal: Text<4096>,
    /// The source the task works on; the mission's first source when
    /// absent.
    #[serde(default)]
    pub(crate) source: Option<Text<200>>,
    /// What it starts from; the previous revision's, or the source's main
    /// now, when absent.
    #[serde(default)]
    pub(crate) base: Option<BaseRef>,
    /// What it must not do.
    #[serde(default)]
    pub(crate) non_goals: Vec<Text<200>>,
    /// The paths it may change.
    #[serde(default)]
    pub(crate) leases: BTreeSet<FileLockLease>,
    /// What every candidate must keep.
    #[serde(default)]
    pub(crate) invariants: BTreeSet<Invariant>,
    /// A protected list in the gate's format (`<scenarios>/protected`),
    /// relative to the contract file: its bytes are stored in the context
    /// store and the contract keeps `protected_paths_untouched` naming them.
    #[serde(default)]
    pub(crate) protected: Option<PathBuf>,
    /// How it is accepted, in order; a review when empty.
    #[serde(default)]
    pub(crate) acceptance: Vec<Acceptance>,
    /// Optional fission parent contract lineage when split from a parent task.
    #[serde(default)]
    pub(crate) split_from: Option<ContractSplitRef>,
}

/// A protected list read from a contract file: its bytes, which the
/// context store keeps, and their digest, which the contract names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtectedBytes {
    pub(crate) bytes: Vec<u8>,
    pub(crate) digest: Sha256,
}

/// At most `cap` bytes from `reader`, refused (`what` names them) when
/// there are more: never more than `cap + 1` bytes are read.
pub(crate) fn read_capped(reader: impl Read, cap: usize, what: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read {what}: {error}"))?;
    if bytes.len() > cap {
        return Err(format!("{what} is at most {cap} bytes"));
    }
    Ok(bytes)
}

/// Read and validate a protected-paths file relative to `dir` within [`RECORD_CAP`].
pub(crate) fn read_protected_bytes(dir: &Path, path: &Path) -> Result<ProtectedBytes, String> {
    let shown = path.display();
    let relative = path
        .to_str()
        .ok_or_else(|| format!("the protected list {shown} is not a UTF-8 path"))?;
    let limit = u64::try_from(RECORD_CAP).unwrap_or(u64::MAX);
    let (bytes, _, more) =
        spawn_host::agent_files::read_regular(dir, &TreePath::from(relative), limit)
            .map_err(|error| format!("the protected list {shown}: {error}"))?
            .ok_or_else(|| format!("the protected list {shown} is not there"))?;
    if more {
        return Err(format!(
            "the protected list {shown} is over {RECORD_CAP} bytes"
        ));
    }
    ProtectedList::parse(&bytes).map_err(|error| format!("{shown}: {error}"))?;
    let digest = Sha256::of(&bytes);
    Ok(ProtectedBytes { bytes, digest })
}

/// What Spawn fills in around a [`ContractInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub(crate) task: i64,
    pub(crate) revision: u32,
    pub(crate) mission: i64,
    pub(crate) source: Text<200>,
    pub(crate) base: BaseRef,
    pub(crate) context: ContextRef,
}

impl ContractInput {
    /// The contract file at `path`: at most [`RECORD_CAP`] bytes of JSON
    /// that this type takes (unknown fields refused), never more read.
    pub(crate) fn read(path: &Path) -> Result<Self, String> {
        let file = std::fs::File::open(path)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        let bytes = read_capped(file, RECORD_CAP, "a contract file")
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Self::parse(&bytes).map_err(|error| format!("{}: {error}", path.display()))
    }

    /// A contract file's bytes.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > RECORD_CAP {
            return Err(format!(
                "a contract file is at most {RECORD_CAP} bytes, not {}",
                bytes.len()
            ));
        }
        serde_json::from_slice(bytes).map_err(|error| format!("not a contract file: {error}"))
    }

    /// The protected list the file names, read inside `dir` (the contract
    /// file's directory) the way a worker's file is read
    /// ([`spawn_host::agent_files::read_regular`]: a relative path, no `..`,
    /// no symlink on the way, a regular file, at most [`RECORD_CAP`] bytes)
    /// and checked to be one; none when it names none.
    pub(crate) fn protected_bytes(&self, dir: &Path) -> Result<Option<ProtectedBytes>, String> {
        let Some(path) = &self.protected else {
            return Ok(None);
        };
        read_protected_bytes(dir, path).map(Some)
    }

    /// The invariants the contract keeps: the file's, and the protected
    /// list's when it names one.
    pub(crate) fn invariants(&self, protected: Option<&ProtectedBytes>) -> BTreeSet<Invariant> {
        let mut invariants = self.invariants.clone();
        if let Some(list) = protected {
            invariants.insert(Invariant::ProtectedPathsUntouched { list: list.digest });
        }
        invariants
    }

    /// The contract this input makes, bound to `binding`, keeping
    /// `invariants` ([`Self::invariants`]).
    pub(crate) fn contract(
        &self,
        binding: Binding,
        invariants: BTreeSet<Invariant>,
    ) -> Result<TaskContract, String> {
        let acceptance = if self.acceptance.is_empty() {
            vec![Acceptance::Review {}]
        } else {
            self.acceptance.clone()
        };
        Ok(TaskContract {
            task: binding.task,
            revision: binding.revision,
            mission: binding.mission,
            source: binding.source,
            base: binding.base,
            goal: self.goal.clone(),
            non_goals: self.non_goals.clone(),
            leases: self.leases.clone(),
            invariants,
            acceptance: NonEmpty::new(acceptance).map_err(|error| error.to_string())?,
            context: binding.context,
            split_from: self.split_from.clone(),
        })
    }
}
