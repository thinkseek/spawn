//! Contract inputs, feature-derived contracts, revision planning, staging, and publishing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_core::coord::{
    Acceptance, BaseRef, Canonical, ContextRef, ContractSplitRef, FileLockLease, IntentSpec,
    Invariant, LeaseMode, LeasePath, NonEmpty, RECORD_CAP, RepoPath, Sha256, TaskContract, Text,
};
use spawn_core::feature_coverage::{FeatureCheck, FeatureRegistry, FeatureVerificationSpec};
use spawn_core::id::CommitId;
use spawn_core::path_role::classify_path;
use spawn_core::port::StoreError;
use spawn_host::tree_path::TreePath;
use spawn_postgres::{Assignment, PostgresStore, credential_free};

#[cfg(test)]
pub(crate) use super::read_capped;
use super::{MAX_REGISTRY_BYTES, read_regular_file_capped};
use crate::Flags;
use crate::coord_store::bundle::Folded;
use crate::coord_store::cas::ContextCas;
use crate::coord_store::protected::ProtectedList;

// --- Contract Input & Protected Lists ---

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContractInput {
    pub(crate) goal: Text<4096>,
    #[serde(default)]
    pub(crate) source: Option<Text<200>>,
    #[serde(default)]
    pub(crate) base: Option<BaseRef>,
    #[serde(default)]
    pub(crate) non_goals: Vec<Text<200>>,
    #[serde(default)]
    pub(crate) leases: BTreeSet<FileLockLease>,
    #[serde(default)]
    pub(crate) invariants: BTreeSet<Invariant>,
    #[serde(default)]
    pub(crate) protected: Option<PathBuf>,
    #[serde(default)]
    pub(crate) acceptance: Vec<Acceptance>,
    #[serde(default)]
    pub(crate) split_from: Option<ContractSplitRef>,
    #[serde(default)]
    pub(crate) intent: Option<IntentSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtectedBytes {
    pub(crate) bytes: Vec<u8>,
    pub(crate) digest: Sha256,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub(crate) task: i64,
    pub(crate) revision: u32,
    pub(crate) mission: i64,
    pub(crate) source: Text<200>,
    pub(crate) base: BaseRef,
    pub(crate) context: ContextRef,
}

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

impl ContractInput {
    pub(crate) fn read(path: &Path) -> Result<Self, String> {
        super::read_json_capped(path, RECORD_CAP, "a contract file")
    }

    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        super::parse_json_capped(bytes, RECORD_CAP, "a contract file")
    }

    pub(crate) fn protected_bytes(&self, dir: &Path) -> Result<Option<ProtectedBytes>, String> {
        self.protected
            .as_deref()
            .map(|path| read_protected_bytes(dir, path))
            .transpose()
    }

    pub(crate) fn invariants(&self, protected: Option<&ProtectedBytes>) -> BTreeSet<Invariant> {
        let mut invariants = self.invariants.clone();
        if let Some(list) = protected {
            invariants.insert(Invariant::ProtectedPathsUntouched { list: list.digest });
        }
        invariants
    }

    pub(crate) fn contract(
        &self,
        binding: Binding,
        invariants: BTreeSet<Invariant>,
    ) -> Result<TaskContract, String> {
        if let Some(spec) = &self.intent {
            super::intent_cmd::validate_intent_spec(spec, &self.acceptance)?;
        }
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
            intent: self.intent.clone(),
        })
    }
}

// --- Contract File & Feature Derivation ---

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

pub(crate) fn acceptance_from_feature_check(check: &FeatureCheck) -> Result<Acceptance, String> {
    match check {
        FeatureCheck::Scenario { name } => Ok(Acceptance::Scenario {
            name: Text::new(name).map_err(|e| format!("verification check scenario: {e}"))?,
        }),
        FeatureCheck::Check { name } => Ok(Acceptance::Check {
            name: Text::new(name).map_err(|e| format!("verification check name: {e}"))?,
        }),
        FeatureCheck::Test { command } => Ok(Acceptance::Test {
            name: Text::new(command).map_err(|e| format!("verification check test: {e}"))?,
        }),
        FeatureCheck::Review {} => Ok(Acceptance::Review {}),
    }
}

fn invariants_from_verification(
    spec: &FeatureVerificationSpec,
) -> Result<BTreeSet<Invariant>, String> {
    spec.invariants
        .iter()
        .map(|raw| match raw.trim() {
            "leases_respected" => Ok(Invariant::LeasesRespected {}),
            "registry_covers_files" => Ok(Invariant::RegistryCoversFiles {}),
            "base_tests_kept" => Ok(Invariant::BaseTestsKept {}),
            "no_build_time_code" => Ok(Invariant::NoBuildTimeCode {}),
            "protected_paths_untouched" => Err(
                "invariant `protected_paths_untouched` requires a digest-bound protected list file"
                    .to_string(),
            ),
            other => Err(format!("unknown verification invariant {other:?}")),
        })
        .collect()
}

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

pub(crate) struct DerivedFeatureSpec {
    pub(crate) goal: Text<4096>,
    pub(crate) leases: BTreeSet<FileLockLease>,
    pub(crate) invariants: BTreeSet<Invariant>,
    pub(crate) acceptance: NonEmpty<Vec<Acceptance>>,
}

fn path_under_dir(path: &str, dir: &str) -> bool {
    path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn derive_exclusive_feature_dirs(
    feature_id: &str,
    registry: &FeatureRegistry,
    node_files: &[String],
    registry_rel: &str,
) -> Result<Vec<RepoPath>, String> {
    let other_files: Vec<&str> = registry
        .features
        .iter()
        .filter(|feat| feat.id != feature_id)
        .flat_map(|feat| feat.files.iter())
        .map(|raw| raw.trim().trim_start_matches("./"))
        .collect();
    let candidate_dirs: BTreeSet<&str> = node_files
        .iter()
        .filter_map(|raw| raw.trim().trim_start_matches("./").rsplit_once('/'))
        .map(|(dir, _)| dir)
        .filter(|dir| !dir.is_empty())
        .collect();
    let mut kept: Vec<&str> = Vec::new();
    for dir in candidate_dirs {
        if path_under_dir(registry_rel, dir)
            || other_files.iter().any(|other| path_under_dir(other, dir))
            || kept.iter().any(|parent| path_under_dir(dir, parent))
        {
            continue;
        }
        kept.push(dir);
    }
    kept.into_iter()
        .map(|dir| {
            RepoPath::new(dir).map_err(|error| {
                format!("feature `{feature_id}` invalid dir path {dir:?}: {error}")
            })
        })
        .collect()
}

pub(crate) fn derive_feature_contract_spec(
    feature_id: &str,
    registry: &FeatureRegistry,
    source_label: &str,
    empty_err: &str,
) -> Result<DerivedFeatureSpec, String> {
    derive_feature_contract_spec_inner(feature_id, registry, source_label, empty_err, true)
}

/// Derive a contract for an objective: the feature's registry files plus the
/// objective backlog's explicit `files` list.
///
/// Unlike the manual `--feature` derivation ([`derive_feature_contract_spec`]),
/// a feature whose registry entry lists no production file is not rejected up
/// front: objective-declared production paths may supply greenfield work, and
/// an objective may itself deliver only non-production work — an `examples/`
/// showcase or an external golden test under `tests/`. Those paths are still
/// leased with the same exclusive/shared mode rules, and the objective's own
/// `files` are merged below. Returning a contract is what lets such an
/// objective be assigned (RSI mission #10 objective 18,
/// `cap-cairn-pa-examples`). The merged declaration is still checked so a
/// contract is never emitted for a feature that names no file at all.
pub(crate) fn derive_objective_feature_contract_spec(
    feature_id: &str,
    registry: &FeatureRegistry,
    source_label: &str,
    extra_files: &[String],
) -> Result<DerivedFeatureSpec, String> {
    let spec = derive_feature_contract_spec_inner(
        feature_id,
        registry,
        source_label,
        "objective feature id must be non-empty",
        false,
    )?;
    let mut spec = spec;
    extend_leases_with_objective_files(feature_id, registry, extra_files, &mut spec.leases)?;
    let node = registry
        .features
        .iter()
        .find(|feat| feat.id == feature_id.trim())
        .ok_or_else(|| format!("unknown feature `{feature_id}` in {source_label}"))?;
    // The objective path is allowed to be non-production-only (examples/tests
    // work). The only remaining fail-closed case is a declaration that names
    // nothing whatsoever, which would otherwise yield a vacuous contract.
    if node.files.is_empty() && extra_files.is_empty() {
        return Err(format!(
            "feature `{feature_id}` has no files to lease: its registry entry and the \
             objective `files` list are both empty"
        ));
    }
    Ok(spec)
}

fn derive_feature_contract_spec_inner(
    feature_id: &str,
    registry: &FeatureRegistry,
    source_label: &str,
    empty_err: &str,
    require_registry_production: bool,
) -> Result<DerivedFeatureSpec, String> {
    let feature_id = feature_id.trim();
    if feature_id.is_empty() {
        return Err(empty_err.to_string());
    }
    let node = registry
        .features
        .iter()
        .find(|feat| feat.id == feature_id)
        .ok_or_else(|| format!("unknown feature `{feature_id}` in {source_label}"))?;
    let verification = node.verification().ok_or_else(|| {
        format!("undefined feature `{feature_id}`: no verification spec in {source_label}")
    })?;
    let registry_rel = crate::feature_inventory::DEFAULT_REGISTRY_REL;
    let mut owner_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for feat in &registry.features {
        for path in feat
            .files
            .iter()
            .map(|r| r.trim().trim_start_matches("./"))
            .collect::<BTreeSet<_>>()
        {
            *owner_counts.entry(path).or_default() += 1;
        }
    }
    let mut has_prod = false;
    let mut leases = BTreeSet::new();
    for raw_path in &node.files {
        let norm = raw_path.trim().trim_start_matches("./");
        if norm.contains(['*', '?']) {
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
        if !classify_path(norm).is_excluded_from_prod_dep_graph() {
            has_prod = true;
        }
        let mode = if norm == registry_rel || owner_counts.get(norm).copied().unwrap_or(1) > 1 {
            LeaseMode::Shared
        } else {
            LeaseMode::Exclusive
        };
        leases.insert(FileLockLease {
            path: LeasePath::File(repo_path),
            mode,
        });
    }
    if !has_prod && require_registry_production {
        return Err(format!(
            "feature `{feature_id}` has no production files to lease"
        ));
    }
    leases.insert(FileLockLease {
        path: LeasePath::File(
            RepoPath::new(registry_rel).map_err(|error| {
                format!("invalid feature registry path {registry_rel:?}: {error}")
            })?,
        ),
        mode: LeaseMode::Shared,
    });
    for dir in derive_exclusive_feature_dirs(feature_id, registry, &node.files, registry_rel)? {
        leases.insert(FileLockLease {
            path: LeasePath::Dir(dir),
            mode: LeaseMode::Exclusive,
        });
    }
    let mut invariants = invariants_from_verification(verification)?;
    invariants.insert(Invariant::LeasesRespected {});
    let raw_goal = format!(
        "Deliver verified feature `{feature_id}`: {}",
        node.title.trim()
    );
    let goal = Text::new(truncate_utf8_bytes(&raw_goal, 4096))
        .map_err(|error| format!("feature `{feature_id}` goal: {error}"))?;
    Ok(DerivedFeatureSpec {
        goal,
        leases,
        invariants,
        acceptance: NonEmpty::new(vec![acceptance_from_feature_check(&verification.check)?])
            .map_err(|e| e.to_string())?,
    })
}

/// Merge objective-declared `"files"` (concrete file paths or trailing-`/`
/// directory prefixes for greenfield/cross-feature work) into `leases`.
///
/// Lease shape follows what the objective actually has to create:
/// - a concrete path already known to the registry (an existing file), or a
///   root/shared integration file, gets a `File` lease; paths owned by
///   another feature or named as a shared root are leased `Shared`;
/// - a concrete path the registry does not know, whose parent directory holds
///   no registry-known file (a not-yet-created greenfield directory), is
///   widened to an exclusive `Dir` lease on that parent so every file the
///   objective generates there (siblings such as `mod.rs`, `.h`, proof
///   manifests) is covered;
/// - a trailing-`/` entry is an explicit directory lease, `Shared` when
///   another feature owns anything under it and `Exclusive` otherwise.
pub(crate) fn extend_leases_with_objective_files(
    feature_id: &str,
    registry: &FeatureRegistry,
    extra_files: &[String],
    leases: &mut BTreeSet<FileLockLease>,
) -> Result<(), String> {
    if extra_files.is_empty() {
        return Ok(());
    }
    let registry_rel = crate::feature_inventory::DEFAULT_REGISTRY_REL;
    let all_files: BTreeSet<&str> = registry
        .features
        .iter()
        .flat_map(|feat| feat.files.iter().map(|r| r.trim().trim_start_matches("./")))
        .collect();
    let other_files: BTreeSet<&str> = registry
        .features
        .iter()
        .filter(|feat| feat.id != feature_id)
        .flat_map(|feat| feat.files.iter().map(|r| r.trim().trim_start_matches("./")))
        .collect();
    for raw in extra_files {
        let trimmed = raw.trim().trim_start_matches("./");
        if trimmed.is_empty() {
            return Err(format!(
                "feature `{feature_id}` objective has empty file lease"
            ));
        }
        if trimmed.contains(['*', '?']) {
            return Err(format!(
                "feature `{feature_id}` objective lists glob path {raw:?}, which cannot be leased"
            ));
        }
        let is_dir = trimmed.ends_with('/');
        let norm = trimmed.trim_end_matches('/');
        if norm.is_empty() {
            return Err(format!(
                "feature `{feature_id}` objective lists root path {raw:?}, which cannot be leased"
            ));
        }
        let protected = matches!(
            norm,
            "rsi" | "scripts/rsi" | "scripts/blackbox" | "scripts/e2e.sh" | ".spawn"
        ) || norm.starts_with("rsi/")
            || norm.starts_with("scripts/rsi/")
            || norm.starts_with("scripts/blackbox/")
            || norm.starts_with(".spawn/");
        if protected {
            return Err(format!(
                "feature `{feature_id}` objective cannot lease protected path {raw:?}"
            ));
        }
        let repo_path = RepoPath::new(norm).map_err(|error| {
            format!("feature `{feature_id}` objective invalid lease path {raw:?}: {error}")
        })?;
        // Skip when an existing lease already covers the path (e.g. the feature
        // derivation leased the concrete file, or a parent directory lease).
        if leases
            .iter()
            .any(|existing| existing.path.covers(&repo_path))
        {
            continue;
        }
        let (lease_path, mode) = if is_dir {
            let prefix = format!("{norm}/");
            let owned_by_other = other_files
                .iter()
                .any(|p| *p == norm || p.starts_with(&prefix));
            (
                LeasePath::Dir(repo_path),
                if owned_by_other {
                    LeaseMode::Shared
                } else {
                    LeaseMode::Exclusive
                },
            )
        } else {
            let owned_by_other = norm == registry_rel || other_files.contains(norm);
            let shared_root = is_shared_root_file(norm, registry_rel);
            if owned_by_other || shared_root {
                (LeasePath::File(repo_path), LeaseMode::Shared)
            } else if let Some(parent) = parent_dir(norm)
                && !parent_is_greenfield(parent, &all_files)
            {
                // Existing directory: the objective edits one concrete file in
                // it; lease exactly that file rather than the whole tree.
                (LeasePath::File(repo_path), LeaseMode::Exclusive)
            } else {
                // New file in a directory the registry does not know at all:
                // widen to the parent directory so generated siblings are covered.
                let parent = parent_dir(norm).unwrap_or(".");
                let dir_path = RepoPath::new(parent).map_err(|error| {
                    format!("feature `{feature_id}` objective invalid lease directory {parent:?}: {error}")
                })?;
                (LeasePath::Dir(dir_path), LeaseMode::Exclusive)
            }
        };
        leases.insert(FileLockLease {
            path: lease_path,
            mode,
        });
    }
    Ok(())
}

/// Whether `path` is a root/integration file that several objectives may need
/// to wire into and therefore must be held `Shared`: the feature registry
/// itself and crate root modules (`crates/<crate>/src/lib.rs`, `src/lib.rs`).
fn is_shared_root_file(path: &str, registry_rel: &str) -> bool {
    path == registry_rel || path == "src/lib.rs" || path.ends_with("/src/lib.rs")
}

/// The parent directory of a repository-relative file path, or `None` for a
/// file at the repository root.
fn parent_dir(path: &str) -> Option<&str> {
    path.rsplit_once('/')
        .map(|(parent, _)| parent)
        .filter(|p| !p.is_empty())
}

/// A parent directory is greenfield when no registry-known file lives at or
/// below it: the directory (and the files the objective will create there) is
/// not yet part of the feature map.
fn parent_is_greenfield(parent: &str, all_files: &BTreeSet<&str>) -> bool {
    let prefix = format!("{parent}/");
    !all_files
        .iter()
        .any(|p| *p == parent || p.starts_with(&prefix))
}

fn parent_or_dot(path: &Path) -> PathBuf {
    path.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

pub(crate) struct ContractFile {
    pub(super) input: ContractInput,
    dir: PathBuf,
    pub(crate) feature: Option<String>,
}

impl ContractFile {
    pub(crate) fn of(contract: &Value) -> Result<Self, String> {
        Ok(Self {
            input: ContractInput::parse(contract.to_string().as_bytes())?,
            dir: PathBuf::from("."),
            feature: None,
        })
    }

    pub(crate) fn from_flags(flags: &Flags) -> Result<Option<Self>, String> {
        let Some(path) = flags.get("contract-file") else {
            return Ok(None);
        };
        let path = PathBuf::from(path);
        Ok(Some(Self {
            input: ContractInput::read(&path)?,
            dir: parent_or_dot(&path),
            feature: None,
        }))
    }

    #[cfg(test)]
    pub(crate) fn from_assign_flags(flags: &Flags) -> Result<Option<Self>, String> {
        let (has_file, feature_flag, registry_flag) = Self::validate_assign_flags(flags)?;
        if has_file {
            return Self::from_flags(flags);
        }
        feature_flag
            .as_deref()
            .map(|id| Self::from_feature(id, registry_flag.as_deref()))
            .transpose()
    }

    pub(crate) fn from_assign_flags_with_store(
        store: &PostgresStore,
        flags: &Flags,
    ) -> Result<Option<Self>, String> {
        let (has_file, feature_flag, registry_flag) = Self::validate_assign_flags(flags)?;
        if has_file {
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
            let rel = crate::feature_inventory::DEFAULT_REGISTRY_REL;
            let direct = src_path.join(rel);
            if direct.is_file() {
                return Self::from_feature_path(&feature_id, &direct).map(Some);
            }
            if src_path.is_dir()
                && let Ok(Some(text)) = crate::sources::main_blob(src_path, rel)
            {
                let label = format!("{}:{rel}", src_path.display());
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
        let (has_file, feature, registry) = (
            flags.get("contract-file").is_some(),
            flags.get("feature"),
            flags.get("registry"),
        );
        if has_file && feature.is_some() {
            return Err("cannot combine --contract-file with --feature".to_string());
        }
        if registry.is_some() && feature.is_none() {
            return Err("--registry requires --feature".to_string());
        }
        Ok((has_file, feature, registry))
    }

    pub(crate) fn from_feature(
        feature_id: &str,
        registry_override: Option<&str>,
    ) -> Result<Self, String> {
        Self::from_feature_path(
            feature_id,
            &resolve_feature_registry_path(registry_override)?,
        )
    }

    fn from_feature_path(feature_id: &str, registry_path: &Path) -> Result<Self, String> {
        let bytes = read_regular_file_capped(registry_path, MAX_REGISTRY_BYTES, "feature registry")
            .map_err(|e| format!("read feature registry {}: {e}", registry_path.display()))?;
        Self::from_feature_bytes(
            feature_id,
            &bytes,
            &registry_path.display().to_string(),
            parent_or_dot(registry_path),
        )
    }

    fn from_feature_bytes(
        feature_id: &str,
        bytes: &[u8],
        source_label: &str,
        dir: PathBuf,
    ) -> Result<Self, String> {
        let trimmed = feature_id.trim();
        if trimmed.is_empty() {
            return Err("--feature requires a non-empty feature id".to_string());
        }
        if bytes.len() > MAX_REGISTRY_BYTES {
            return Err(format!("feature registry {source_label} is too large"));
        }
        let registry: FeatureRegistry = serde_json::from_slice(bytes)
            .map_err(|error| format!("parse feature registry {source_label}: {error}"))?;
        let spec = derive_feature_contract_spec(
            trimmed,
            &registry,
            source_label,
            "--feature requires a non-empty feature id",
        )?;
        Ok(Self {
            input: ContractInput {
                goal: spec.goal,
                source: None,
                base: None,
                non_goals: Vec::new(),
                leases: spec.leases,
                invariants: spec.invariants,
                protected: None,
                acceptance: spec.acceptance.into_inner(),
                split_from: None,
                intent: None,
            },
            dir,
            feature: Some(trimmed.to_string()),
        })
    }
}

// --- Planning, Staging, Publishing & Contracted Assignment ---

pub(crate) enum Refusal {
    Collision(String),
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
            StoreError::Rejected(msg) if msg.contains(" collide with those task ") => {
                Self::Collision(msg)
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

pub(crate) struct Plan {
    mission: i64,
    source: Text<200>,
    base: BaseRef,
    protected: Option<ProtectedBytes>,
}

pub(crate) fn plan(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    mission: i64,
    file: &ContractFile,
    prior: Option<&TaskContract>,
) -> Result<Plan, String> {
    let input = &file.input;
    if let Some(spec) = &input.intent {
        super::intent_cmd::validate_intent_spec(spec, &input.acceptance)?;
    }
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

pub(crate) struct Staged {
    pub(super) bundle: Sha256,
    through_event: i64,
    invariants: BTreeSet<Invariant>,
    pub(super) kept: Vec<Sha256>,
}

impl Staged {
    fn contract(
        &self,
        file: &ContractFile,
        plan: &Plan,
        task: i64,
        revision: u32,
    ) -> Result<TaskContract, String> {
        file.input.contract(
            Binding {
                task,
                revision,
                mission: plan.mission,
                source: plan.source.clone(),
                base: plan.base.clone(),
                context: ContextRef {
                    bundle: self.bundle,
                    through_event: self.through_event,
                },
            },
            self.invariants.clone(),
        )
    }
}

fn stage(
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

pub(crate) struct Written {
    pub(crate) contract: TaskContract,
    pub(crate) digest: Sha256,
    pub(crate) bundle: Sha256,
    pub(crate) event: i64,
    pub(crate) unkept: Option<String>,
}

impl Written {
    pub(crate) fn view(&self) -> Value {
        let mut view = json!({
            "revision": self.contract.revision,
            "digest": self.digest.to_string(),
            "bundle": self.bundle.to_string(),
            "base": self.contract.base.commit.as_str(),
            "event": self.event,
        });
        if let Some(why) = &self.unkept {
            view["context_store"] = json!(format!(
                "not kept ({why}); run `spawn task contract {}` to put and pin it again",
                self.contract.task
            ));
        }
        view
    }
}

pub(crate) fn open_cas(flags: &Flags) -> Result<ContextCas, String> {
    ContextCas::open(&ContextCas::locate(flags.get("cas-dir").as_deref())?)
}

pub(crate) fn write_revision(
    store: &PostgresStore,
    cas: &ContextCas,
    task: i64,
    revision: u32,
    file: &ContractFile,
    plan: &Plan,
) -> Result<Written, Refusal> {
    let staged = stage(store, cas, task, file, plan)?;
    let contract = staged.contract(file, plan, task, revision)?;
    let event = store.task_contract(&contract)?;
    let digest = contract.digest().map_err(|error| error.to_string())?;
    let unkept = publish(cas, &contract, &staged.kept);
    Ok(Written {
        contract,
        digest,
        bundle: staged.bundle,
        event,
        unkept,
    })
}

pub(crate) fn assign_contracted(
    store: &PostgresStore,
    tail: &[String],
    flags: Flags,
    file: &ContractFile,
    assign: impl FnOnce(
        &Flags,
        &mut dyn FnMut(&Assignment<'_>) -> Result<i64, StoreError>,
    ) -> Result<Value, String>,
) -> Result<Value, String> {
    let mission = flags
        .get("mission")
        .and_then(|text| text.parse::<i64>().ok())
        .ok_or("--mission N is required")?;
    let cas = open_cas(&flags)?;
    let plan = plan(store, Some(cas.root()), mission, file, None)?;
    let staged = stage(store, &cas, 0, file, &plan).map_err(Refusal::message)?;
    let flags = if flags.get("brief").is_some() || flags.get("brief-file").is_some() {
        flags
    } else {
        let mut words = tail.to_vec();
        words.extend(["--brief".to_string(), file.input.goal.as_str().to_string()]);
        Flags::parse_with_switches(&words, &["again", "pin"])?
    };
    let mut recorded = None;
    let mut answer = assign(&flags, &mut |assignment| {
        let contracted = store
            .task_assign_contracted(assignment, |task| staged.contract(file, &plan, task, 1))?;
        let task = contracted.task;
        recorded = Some(contracted);
        Ok(task)
    })
    .map_err(|error| {
        if error.contains(" collide with those task ") {
            format!("no task assigned: lease conflict (23P01): {error}")
        } else {
            error
        }
    })?;
    let contracted = recorded.ok_or("task assign answered without assigning")?;
    let digest = contracted
        .contract
        .digest()
        .map_err(|error| error.to_string())?;
    let unkept = publish(&cas, &contracted.contract, &staged.kept);
    answer["contract"] = Written {
        contract: contracted.contract,
        digest,
        bundle: staged.bundle,
        event: contracted.event,
        unkept,
    }
    .view();
    if let Some(feature_id) = &file.feature {
        answer["feature"] = json!(feature_id);
    }
    Ok(answer)
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    #[test]
    fn feature_registry_reads_reject_symlink_and_oversize() {
        let sc = crate::test_scratch::TestScratch::new("revision", "registry-nofollow");
        let (target, link) = (sc.path().join("registry.json"), sc.path().join("link.json"));
        std::fs::write(&target, b"{}").unwrap(); std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(ContractFile::from_feature_path("feat-x", &link).is_err());
        assert!(ContractFile::from_feature_bytes("feat-x", &vec![b' '; MAX_REGISTRY_BYTES + 1], "big", PathBuf::from(".")).is_err());
    }
}
