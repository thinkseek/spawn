//! A contract revision's parts that come before its record: the contract
//! file ([`ContractFile`]), what the revision is written from
//! ([`Plan`]), its records kept before it is recorded, after the
//! credential check ([`stage`], [`keep_checked`]), and its own bytes kept
//! after ([`publish`]). [`super::contracted`] writes revisions with them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use spawn_core::coord::{
    BaseRef, Canonical, ContextBundle, ContextRef, Invariant, Sha256, Sibling, TaskContract, Text,
};
use spawn_core::id::CommitId;
use spawn_core::port::StoreError;
use spawn_postgres::{PostgresStore, credential_free};

use super::cas::ContextCas;
use super::input::{Binding, ContractInput, ProtectedBytes};
use crate::Flags;

/// A contract file and the directory its relative paths are read from.
pub(crate) struct ContractFile {
    pub(super) input: ContractInput,
    dir: PathBuf,
}

impl ContractFile {
    /// The `--contract-file` of `flags`, read and checked; none without one.
    pub(crate) fn from_flags(flags: &Flags) -> Result<Option<Self>, String> {
        let Some(path) = flags.get("contract-file") else {
            return Ok(None);
        };
        let path = PathBuf::from(path);
        let input = ContractInput::read(&path)?;
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        Ok(Some(Self { input, dir }))
    }
}

/// Why a revision was not written.
pub(crate) enum Refusal {
    /// A lease collides with one another open task holds (`23P01`); the
    /// store's message names the holders.
    Collision(String),
    /// Anything else.
    Other(String),
}

impl From<String> for Refusal {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<StoreError> for Refusal {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Rejected(message) if message.contains(" collide with those task ") => {
                Self::Collision(message)
            }
            other => Self::Other(other.to_string()),
        }
    }
}

impl Refusal {
    pub(crate) fn message(self) -> String {
        match self {
            Self::Collision(message) => format!("lease conflict (23P01): {message}"),
            Self::Other(message) => message,
        }
    }
}

/// What a revision is written from that does not need its task: the
/// source, the base and the protected list. Settled before a task is
/// assigned.
pub(crate) struct Plan {
    mission: i64,
    source: Text<200>,
    base: BaseRef,
    protected: Option<ProtectedBytes>,
}

/// The [`Plan`] of a revision in `mission` from `file`, after `prior`
/// (whose source and base stand unless the file names its own).
pub(crate) fn plan(
    store: &PostgresStore,
    mission: i64,
    file: &ContractFile,
    prior: Option<&TaskContract>,
) -> Result<Plan, String> {
    let input = &file.input;
    let protected = input.protected_bytes(&file.dir)?;
    let mission_source = store
        .bundle_inputs(mission, 0)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("no mission {mission}"))?
        .source;
    let source = match (&input.source, prior, mission_source) {
        (Some(source), _, _) => source.clone(),
        (None, Some(prior), _) => prior.source.clone(),
        (None, None, Some(source)) => Text::new(source).map_err(|error| {
            format!("mission {mission}'s source cannot be a contract's ({error}): name one")
        })?,
        (None, None, None) => {
            return Err(format!(
                "mission {mission} has no source: name one in the contract file"
            ));
        }
    };
    let base = match (&input.base, prior) {
        (Some(base), _) => base.clone(),
        (None, Some(prior)) => prior.base.clone(),
        (None, None) => main_base(store, source.as_str())?,
    };
    Ok(Plan {
        mission,
        source,
        base,
        protected,
    })
}

/// A revision's records kept before it is recorded: its bundle, folded
/// for its task, and its protected list, both in the context store.
pub(crate) struct Staged {
    pub(super) bundle: Sha256,
    through_event: i64,
    invariants: BTreeSet<Invariant>,
    pub(super) kept: Vec<Sha256>,
}

impl Staged {
    /// Revision `revision` of task `task`'s contract from `file`.
    pub(super) fn contract(
        &self,
        file: &ContractFile,
        plan: &Plan,
        task: i64,
        revision: u32,
    ) -> Result<TaskContract, String> {
        let binding = Binding {
            task,
            revision,
            mission: plan.mission,
            source: plan.source.clone(),
            base: plan.base.clone(),
            context: ContextRef {
                bundle: self.bundle,
                through_event: self.through_event,
            },
        };
        file.input.contract(binding, self.invariants.clone())
    }
}

/// Fold the bundle of task `task` (0: one not assigned yet, which holds
/// nothing yet), check what will be recorded ([`keep_checked`]) and keep
/// the bundle and the protected list in `cas`.
pub(super) fn stage(
    store: &PostgresStore,
    cas: &ContextCas,
    task: i64,
    file: &ContractFile,
    plan: &Plan,
) -> Result<Staged, Refusal> {
    let mission = plan.mission;
    let invariants = file.input.invariants(plan.protected.as_ref());
    let inputs = store
        .bundle_inputs(mission, task)?
        .ok_or_else(|| format!("no mission {mission}"))?;
    let bundle = ContextBundle {
        mission,
        through_event: inputs.through_event,
        goal: Sha256::of(inputs.mission_text.as_bytes()),
        invariants: invariants.clone(),
        facts: BTreeSet::new(),
        decisions: inputs.decisions.into_iter().collect(),
        siblings: inputs
            .siblings
            .into_iter()
            .map(|(task, lease)| Sibling { task, lease })
            .collect(),
    };
    let mut staged = Staged {
        bundle: bundle.digest().map_err(|error| error.to_string())?,
        through_event: inputs.through_event,
        invariants,
        kept: Vec::new(),
    };
    let provisional = staged.contract(file, plan, task.max(1), 1)?;
    staged.kept = keep_checked(cas, &provisional, &bundle, plan.protected.as_ref())?;
    Ok(staged)
}

/// Refuse `contract` and the protected list when either holds
/// credential-shaped text, before anything is kept; then keep `bundle` and
/// the list in `cas`. Returns their digests.
pub(crate) fn keep_checked(
    cas: &ContextCas,
    contract: &TaskContract,
    bundle: &ContextBundle,
    protected: Option<&ProtectedBytes>,
) -> Result<Vec<Sha256>, Refusal> {
    credential_free("contract", contract)?;
    if let Some(list) = protected {
        credential_free("protected list", &String::from_utf8_lossy(&list.bytes))?;
    }
    let mut kept = vec![cas.put(bundle)?];
    if let Some(list) = protected {
        kept.push(cas.put_bytes(&list.bytes)?);
    }
    Ok(kept)
}

/// After `contract` is recorded: its bytes kept in `cas` and pinned for
/// its task with `kept`. Why they were not, if they were not: a failure
/// here never undoes the record.
pub(crate) fn publish(
    cas: &ContextCas,
    contract: &TaskContract,
    kept: &[Sha256],
) -> Option<String> {
    cas.put(contract)
        .and_then(|put| {
            let mut pinned = kept.to_vec();
            pinned.push(put);
            cas.pin_task(contract.task, &pinned)
        })
        .err()
}

/// The base of a task on `source` with no base named: the source's main
/// now, and the D6 snapshot that holds it.
fn main_base(store: &PostgresStore, source: &str) -> Result<BaseRef, String> {
    let (_, main) = crate::integrate::source_head(source)?;
    let snapshot = store
        .get_snapshot_by_oid(&main)
        .map_err(|error| format!("look up the D6 snapshot of {source}'s main {main}: {error}"))?
        .ok_or_else(|| {
            format!(
                "{source}'s main {main} has no D6 snapshot: name the base in the contract file \
                 (\"base\": {{\"commit\": ..., \"snapshot\": \"sha256:...\"}})"
            )
        })?;
    Ok(BaseRef {
        commit: CommitId::new(main).map_err(|error| error.to_string())?,
        snapshot: snapshot.id.parse().map_err(|error| format!("{error}"))?,
    })
}
