//! A contract revision's parts that come before its record: the contract
//! file ([`ContractFile`]), what the revision is written from
//! ([`Plan`]), its records kept before it is recorded, after the
//! credential check ([`stage`], [`keep_checked`]), and its own bytes kept
//! after ([`publish`]). [`super::contracted`] writes revisions with them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use spawn_core::coord::{
    Acceptance, BaseRef, Canonical, ContextRef, FileLockLease, Invariant, LeaseMode, LeasePath,
    RepoPath, Sha256, TaskContract, Text,
};
use spawn_core::feature_coverage::{FeatureCheck, FeatureRegistry, FeatureVerificationSpec};
use spawn_core::id::CommitId;
use spawn_core::path_role::classify_path;
use spawn_core::port::StoreError;
use spawn_postgres::{PostgresStore, credential_free};

use super::input::{Binding, ContractInput, ProtectedBytes};
use crate::Flags;
use crate::coord_store::bundle::Folded;
use crate::coord_store::cas::ContextCas;

/// Truncate `text` to at most `max_bytes` bytes without splitting a UTF-8 code point.
fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn acceptance_from_feature_check(check: &FeatureCheck) -> Result<Acceptance, String> {
    match check {
        FeatureCheck::Scenario { name } => Ok(Acceptance::Scenario {
            name: Text::new(name)
                .map_err(|error| format!("verification check scenario: {error}"))?,
        }),
        FeatureCheck::Check { name } => Ok(Acceptance::Check {
            name: Text::new(name).map_err(|error| format!("verification check name: {error}"))?,
        }),
        FeatureCheck::Test { command } => Ok(Acceptance::Test {
            name: Text::new(command)
                .map_err(|error| format!("verification check test: {error}"))?,
        }),
        FeatureCheck::Review {} => Ok(Acceptance::Review {}),
    }
}

fn invariants_from_verification(
    spec: &FeatureVerificationSpec,
) -> Result<BTreeSet<Invariant>, String> {
    let mut out = BTreeSet::new();
    for raw in &spec.invariants {
        let invariant = match raw.trim() {
            "leases_respected" => Invariant::LeasesRespected {},
            "registry_covers_files" => Invariant::RegistryCoversFiles {},
            "base_tests_kept" => Invariant::BaseTestsKept {},
            "no_build_time_code" => Invariant::NoBuildTimeCode {},
            "protected_paths_untouched" => {
                return Err(
                    "invariant `protected_paths_untouched` requires a digest-bound protected list file"
                        .to_string(),
                );
            }
            other => {
                return Err(format!("unknown verification invariant {other:?}"));
            }
        };
        out.insert(invariant);
    }
    Ok(out)
}

/// Resolve the feature-map registry path from `--registry`, `SPAWN_FEATURE_REGISTRY`,
/// `SPAWN_FEATURE_ROOT`, or `<cwd>/docs/feature-map/registry.json`.
fn resolve_feature_registry_path(registry_override: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = registry_override {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("--registry requires a non-empty path".to_string());
        }
        return Ok(PathBuf::from(trimmed));
    }
    if let Some(env_path) = crate::config::feature_registry_override() {
        return Ok(env_path);
    }
    let root = crate::config::feature_root_override()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    Ok(root.join(crate::feature_inventory::DEFAULT_REGISTRY_REL))
}

/// A contract file and the directory its relative paths are read from.
pub(crate) struct ContractFile {
    pub(super) input: ContractInput,
    dir: PathBuf,
    pub(crate) feature: Option<String>,
}

impl ContractFile {
    /// A contract file's JSON built in code (`crate::objectives::frontier`).
    pub(crate) fn of(contract: &serde_json::Value) -> Result<Self, String> {
        let input = ContractInput::parse(contract.to_string().as_bytes())?;
        let (dir, feature) = (PathBuf::from("."), None);
        Ok(Self {
            input,
            dir,
            feature,
        })
    }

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
        Ok(Some(Self {
            input,
            dir,
            feature: None,
        }))
    }

    /// Resolve a `spawn task assign` contract from either `--contract-file`
    /// or `--feature <id> [--registry <path>]` (mutually exclusive).
    #[cfg(test)]
    pub(crate) fn from_assign_flags(flags: &Flags) -> Result<Option<Self>, String> {
        let (has_contract_file, feature_flag, registry_flag) = Self::validate_assign_flags(flags)?;
        if has_contract_file {
            return Self::from_flags(flags);
        }
        let Some(feature_id) = feature_flag else {
            return Ok(None);
        };
        Self::from_feature(&feature_id, registry_flag.as_deref()).map(Some)
    }

    /// Resolve a `spawn task assign` contract, falling back to `--mission`'s
    /// configured source repository when no explicit registry path or local
    /// checkout registry file exists.
    pub(crate) fn from_assign_flags_with_store(
        store: &PostgresStore,
        flags: &Flags,
    ) -> Result<Option<Self>, String> {
        let (has_contract_file, feature_flag, registry_flag) = Self::validate_assign_flags(flags)?;
        if has_contract_file {
            return Self::from_flags(flags);
        }
        let Some(feature_id) = feature_flag else {
            return Ok(None);
        };
        if registry_flag.is_some()
            || crate::config::feature_registry_override().is_some()
            || crate::config::feature_root_override().is_some()
        {
            return Self::from_feature(&feature_id, registry_flag.as_deref()).map(Some);
        }
        let cwd_path = resolve_feature_registry_path(None)?;
        if cwd_path.is_file() {
            return Self::from_feature_path(&feature_id, &cwd_path).map(Some);
        }
        if let Some(mission_id) = flags
            .get("mission")
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            && let Ok(Some(src)) = store.mission_source(mission_id)
        {
            let src_path = Path::new(&src);
            let direct = src_path.join(crate::feature_inventory::DEFAULT_REGISTRY_REL);
            if direct.is_file() {
                return Self::from_feature_path(&feature_id, &direct).map(Some);
            }
            if src_path.is_dir()
                && let Ok(Some(text)) = crate::sources::main_blob(
                    src_path,
                    crate::feature_inventory::DEFAULT_REGISTRY_REL,
                )
            {
                let label = format!(
                    "{}:{}",
                    src_path.display(),
                    crate::feature_inventory::DEFAULT_REGISTRY_REL
                );
                return Self::from_feature_bytes(
                    &feature_id,
                    text.as_bytes(),
                    &label,
                    PathBuf::from("."),
                )
                .map(Some);
            }
        }
        Self::from_feature_path(&feature_id, &cwd_path).map(Some)
    }

    fn validate_assign_flags(
        flags: &Flags,
    ) -> Result<(bool, Option<String>, Option<String>), String> {
        let has_contract_file = flags.get("contract-file").is_some();
        let feature_flag = flags.get("feature");
        let registry_flag = flags.get("registry");
        if has_contract_file && feature_flag.is_some() {
            return Err("cannot combine --contract-file with --feature".to_string());
        }
        if registry_flag.is_some() && feature_flag.is_none() {
            return Err("--registry requires --feature".to_string());
        }
        Ok((has_contract_file, feature_flag, registry_flag))
    }

    /// Auto-derive a task contract from feature node `feature_id` in the
    /// feature-map registry. Fails closed if the feature is missing or has no
    /// `verification` proposition.
    pub(crate) fn from_feature(
        feature_id: &str,
        registry_override: Option<&str>,
    ) -> Result<Self, String> {
        let registry_path = resolve_feature_registry_path(registry_override)?;
        Self::from_feature_path(feature_id, &registry_path)
    }

    fn from_feature_path(feature_id: &str, registry_path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(registry_path).map_err(|error| {
            format!("read feature registry {}: {error}", registry_path.display())
        })?;
        let dir = registry_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let label = registry_path.display().to_string();
        Self::from_feature_bytes(feature_id, &bytes, &label, dir)
    }

    fn from_feature_bytes(
        feature_id: &str,
        bytes: &[u8],
        source_label: &str,
        dir: PathBuf,
    ) -> Result<Self, String> {
        let feature_id = feature_id.trim();
        if feature_id.is_empty() {
            return Err("--feature requires a non-empty feature id".to_string());
        }
        let registry: FeatureRegistry = serde_json::from_slice(bytes)
            .map_err(|error| format!("parse feature registry {source_label}: {error}"))?;
        let node = registry
            .features
            .iter()
            .find(|feat| feat.id == feature_id)
            .ok_or_else(|| format!("unknown feature `{feature_id}` in {source_label}"))?;
        let verification = node.verification().ok_or_else(|| {
            format!("undefined feature `{feature_id}`: no verification spec in {source_label}")
        })?;

        let mut owner_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for feat in &registry.features {
            let unique_paths: BTreeSet<&str> = feat
                .files
                .iter()
                .map(|raw| raw.trim().trim_start_matches("./"))
                .collect();
            for path in unique_paths {
                *owner_counts.entry(path).or_default() += 1;
            }
        }

        let mut leases = BTreeSet::new();
        for raw_path in &node.files {
            let norm = raw_path.trim().trim_start_matches("./");
            if classify_path(norm).is_excluded_from_prod_dep_graph() {
                continue;
            }
            if norm.contains('*') || norm.contains('?') {
                return Err(format!(
                    "feature `{feature_id}` lists glob path {raw_path:?}, which cannot be leased as a concrete production file"
                ));
            }
            if norm.ends_with('/') {
                return Err(format!(
                    "feature `{feature_id}` lists directory path {raw_path:?}, which cannot be leased as a file"
                ));
            }
            let repo_path = RepoPath::new(norm).map_err(|error| {
                format!("feature `{feature_id}` invalid file path {raw_path:?}: {error}")
            })?;
            let mode = if owner_counts.get(norm).copied().unwrap_or(1) <= 1 {
                LeaseMode::Exclusive
            } else {
                LeaseMode::Shared
            };
            leases.insert(FileLockLease {
                path: LeasePath::File(repo_path),
                mode,
            });
        }
        if leases.is_empty() {
            return Err(format!(
                "feature `{feature_id}` has no production files to lease"
            ));
        }

        let mut invariants = invariants_from_verification(verification)?;
        invariants.insert(Invariant::LeasesRespected {});
        let acceptance = vec![acceptance_from_feature_check(&verification.check)?];
        let raw_goal = format!(
            "Deliver verified feature `{feature_id}`: {}",
            node.title.trim()
        );
        let goal = Text::new(truncate_utf8_bytes(&raw_goal, 4096))
            .map_err(|error| format!("feature `{feature_id}` goal: {error}"))?;

        Ok(Self {
            input: ContractInput {
                goal,
                source: None,
                base: None,
                non_goals: Vec::new(),
                leases,
                invariants,
                protected: None,
                acceptance,
                split_from: None,
            },
            dir,
            feature: Some(feature_id.to_string()),
        })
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
    cas_dir: Option<&Path>,
    mission: i64,
    file: &ContractFile,
    prior: Option<&TaskContract>,
) -> Result<Plan, String> {
    let input = &file.input;
    let protected = input.protected_bytes(&file.dir)?;
    let mission_source = store
        .mission_source(mission)
        .map_err(|error| error.to_string())?;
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
        (None, None) => main_base(store, cas_dir, source.as_str())?,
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
    let invariants = file.input.invariants(plan.protected.as_ref());
    let folded = crate::coord_store::bundle::fold(store, plan.mission, task, invariants.clone())?;
    if folded.omitted.any() {
        eprintln!(
            "context: mission {}'s bundle names {} fact(s), {} sibling lease(s) and {} \
             decision(s); {} (at most {} facts, and the record cap)",
            plan.mission,
            folded.facts.len(),
            folded.bundle.siblings.len(),
            folded.bundle.decisions.len(),
            folded.omitted.line(),
            crate::coord_store::bundle::MAX_BUNDLE_FACTS
        );
    }
    let mut staged = Staged {
        bundle: folded.bundle.digest().map_err(|error| error.to_string())?,
        through_event: folded.bundle.through_event,
        invariants,
        kept: Vec::new(),
    };
    let provisional = staged.contract(file, plan, task.max(1), 1)?;
    staged.kept = keep_checked(cas, &provisional, &folded, plan.protected.as_ref())?;
    Ok(staged)
}

/// Refuse `contract` and the protected list when either holds
/// credential-shaped text, before anything is kept; then keep the bundle,
/// the facts it names and the list in `cas`. Returns their digests, the
/// bundle's first.
pub(crate) fn keep_checked(
    cas: &ContextCas,
    contract: &TaskContract,
    folded: &Folded,
    protected: Option<&ProtectedBytes>,
) -> Result<Vec<Sha256>, Refusal> {
    credential_free("contract", contract)?;
    if let Some(list) = protected {
        credential_free("protected list", &String::from_utf8_lossy(&list.bytes))?;
    }
    let mut kept = crate::coord_store::bundle::keep(cas, folded)?;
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
pub(super) fn main_base(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    source: &str,
) -> Result<BaseRef, String> {
    let (_, main) = crate::sources::source_head(source)?;
    let snapshot = crate::sources::hydrate_source_main_snapshot(store, cas_dir, source, &main)?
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
