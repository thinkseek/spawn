//! `spawn task split <parent-task-id> --split-file <path> [--parent-budget <u64>] [--cas-dir <dir>]`:
//! atomically cancel an open contracted parent task, release its `coord_leases`,
//! assign 1..=4 child tasks with scoped revision-1 contracts binding `split_from`,
//! and persist the resulting `SplitEdge` in `coord_splits`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_core::coord::{
    Acceptance, Canonical, ContextRef, ContractSplitRef, FileLockLease, Invariant,
    MAX_CHILDREN_PER_SPLIT, MAX_FISSION_DEPTH, NonEmpty, RECORD_CAP, Sha256, TaskContract, Text,
    lease_subset_of, leases_conflict,
};
use spawn_postgres::{PostgresStore, SplitChildSpec};

use super::input::{ProtectedBytes, read_capped, read_protected_bytes};
use super::revision::{Refusal, keep_checked, publish};
use crate::Flags;
use crate::coord_store::cas::ContextCas;

/// Usage line for `spawn task split`.
pub(crate) const SPLIT_USAGE: &str = "usage: spawn task split <parent-task-id> --split-file <path> [--parent-budget <u64>] [--cas-dir <dir>]";

/// Strict JSON proposal accepted by `spawn task split --split-file`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SplitSpecFile {
    #[serde(default)]
    pub(crate) parent_budget: Option<u64>,
    pub(crate) children: Vec<SplitChildFile>,
}

/// One proposed child task inside [`SplitSpecFile`].
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SplitChildFile {
    #[serde(default)]
    pub(crate) worker: Option<Text<64>>,
    #[serde(default)]
    pub(crate) brief: Option<Text<4096>>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    pub(crate) goal: Text<4096>,
    #[serde(default)]
    pub(crate) non_goals: Vec<Text<200>>,
    pub(crate) leases: BTreeSet<FileLockLease>,
    #[serde(default)]
    pub(crate) invariants: BTreeSet<Invariant>,
    #[serde(default)]
    pub(crate) protected: Option<PathBuf>,
    pub(crate) acceptance: Vec<Acceptance>,
    pub(crate) budget: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct ValidatedChild {
    pub(crate) worker: String,
    pub(crate) brief: String,
    pub(crate) model: String,
    pub(crate) goal: Text<4096>,
    pub(crate) non_goals: Vec<Text<200>>,
    pub(crate) leases: BTreeSet<FileLockLease>,
    pub(crate) invariants: BTreeSet<Invariant>,
    pub(crate) protected: Option<ProtectedBytes>,
    pub(crate) acceptance: NonEmpty<Vec<Acceptance>>,
    pub(crate) budget: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct ValidatedSplit {
    pub(crate) parent_depth: u8,
    pub(crate) parent_budget: u64,
    pub(crate) children: Vec<ValidatedChild>,
}

impl SplitSpecFile {
    pub(crate) fn read(path: &Path) -> Result<Self, String> {
        let file = std::fs::File::open(path)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        let bytes = read_capped(file, RECORD_CAP, "a split file")
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Self::parse(&bytes).map_err(|error| format!("{}: {error}", path.display()))
    }

    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > RECORD_CAP {
            return Err(format!(
                "a split file is at most {RECORD_CAP} bytes, not {}",
                bytes.len()
            ));
        }
        serde_json::from_slice(bytes).map_err(|error| format!("not a split file: {error}"))
    }
}

fn validate_split_depth_and_budgets(
    parent: &TaskContract,
    children: &[SplitChildFile],
    spec_parent_budget: Option<u64>,
    cli_parent_budget: Option<u64>,
) -> Result<(u8, u64), String> {
    let parent_depth = match &parent.split_from {
        None => 0u8,
        Some(split_ref) => split_ref
            .parent_depth
            .checked_add(1)
            .ok_or_else(|| "parent fission depth overflows u8".to_string())?,
    };
    if parent_depth
        .checked_add(1)
        .is_none_or(|next| next > MAX_FISSION_DEPTH)
    {
        return Err(format!(
            "fission depth limit exceeded: parent depth {parent_depth} + 1 > {MAX_FISSION_DEPTH}"
        ));
    }

    let mut total_child_budget: u64 = 0;
    for (idx, child) in children.iter().enumerate() {
        if child.budget == 0 {
            return Err(format!("split child {idx} budget must be positive (> 0)"));
        }
        if i64::try_from(child.budget).is_err() {
            return Err(format!(
                "split child {idx} budget {} exceeds i64::MAX",
                child.budget
            ));
        }
        total_child_budget = total_child_budget
            .checked_add(child.budget)
            .ok_or_else(|| "split child budget sum overflows u64".to_string())?;
    }

    let parent_budget = cli_parent_budget
        .or(spec_parent_budget)
        .or_else(|| {
            parent
                .split_from
                .as_ref()
                .map(|split_ref| split_ref.allocated_budget)
        })
        .unwrap_or(total_child_budget);
    if parent_budget == 0 || i64::try_from(parent_budget).is_err() {
        return Err(format!(
            "parent_budget {parent_budget} must be within 1..={}",
            i64::MAX
        ));
    }
    if let Some(split_ref) = &parent.split_from
        && parent_budget > split_ref.allocated_budget
    {
        return Err(format!(
            "parent_budget {parent_budget} exceeds parent contract allocated_budget {}",
            split_ref.allocated_budget
        ));
    }
    if total_child_budget > parent_budget {
        return Err(format!(
            "sum of child budgets ({total_child_budget}) exceeds parent_budget ({parent_budget})"
        ));
    }
    Ok((parent_depth, parent_budget))
}

fn validate_split_child(
    idx: usize,
    parent: &TaskContract,
    child: &SplitChildFile,
    protected: Option<&ProtectedBytes>,
) -> Result<ValidatedChild, String> {
    if child.leases.is_empty() {
        return Err(format!("split child {idx} must declare at least one lease"));
    }
    if child.acceptance.is_empty() {
        return Err(format!(
            "split child {idx} must declare at least one acceptance criterion"
        ));
    }
    let acceptance = NonEmpty::new(child.acceptance.clone())
        .map_err(|error| format!("split child {idx} acceptance: {error}"))?;
    let model = child.model.as_deref().unwrap_or("default").to_string();
    if !matches!(model.as_str(), "default" | "cheap") {
        return Err(format!(
            "split child {idx} model {model:?} must be 'default' or 'cheap'"
        ));
    }
    for lease in &child.leases {
        if !parent
            .leases
            .iter()
            .any(|parent_lease| lease_subset_of(lease, parent_lease))
        {
            return Err(format!(
                "split child {idx} lease {lease:?} is not contained inside any parent lease"
            ));
        }
    }
    let mut invariants = child.invariants.clone();
    if let Some(list) = protected {
        invariants.insert(Invariant::ProtectedPathsUntouched { list: list.digest });
    }
    for required in &parent.invariants {
        if !invariants.contains(required) {
            return Err(format!(
                "split child {idx} drops required parent invariant {required:?}"
            ));
        }
    }
    let worker = child.worker.as_ref().map_or_else(
        || format!("split-{}-{}", parent.task, idx + 1),
        |text| text.as_str().to_string(),
    );
    let brief = child
        .brief
        .as_ref()
        .map_or_else(|| child.goal.as_str(), Text::as_str)
        .to_string();
    Ok(ValidatedChild {
        worker,
        brief,
        model,
        goal: child.goal.clone(),
        non_goals: child.non_goals.clone(),
        leases: child.leases.clone(),
        invariants,
        protected: protected.cloned(),
        acceptance,
        budget: child.budget,
    })
}

fn validate_sibling_leases(children: &[ValidatedChild]) -> Result<(), String> {
    for left in 0..children.len() {
        for right in (left + 1)..children.len() {
            for left_lease in &children[left].leases {
                for right_lease in &children[right].leases {
                    if leases_conflict(left_lease, right_lease) {
                        return Err(format!(
                            "sibling lease conflict between child {left} and child {right}: {left_lease:?} vs {right_lease:?}"
                        ));
                    }
                    if left_lease.path.overlaps(&right_lease.path) {
                        return Err(format!(
                            "sibling lease paths overlap between child {left} and child {right}: {:?} vs {:?}",
                            left_lease.path, right_lease.path
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Validate all Axiom-2 fission invariants for `spec` against `parent` before
/// touching the database or context store.
pub(crate) fn validate_split_spec(
    parent: &TaskContract,
    spec: &SplitSpecFile,
    protected_by_child: &[Option<ProtectedBytes>],
    cli_parent_budget: Option<u64>,
) -> Result<ValidatedSplit, String> {
    if spec.children.is_empty() || spec.children.len() > MAX_CHILDREN_PER_SPLIT {
        return Err(format!(
            "split must propose 1..={MAX_CHILDREN_PER_SPLIT} children, got {}",
            spec.children.len()
        ));
    }
    if protected_by_child.len() != spec.children.len() {
        return Err(format!(
            "protected list slice length ({}) does not match children ({})",
            protected_by_child.len(),
            spec.children.len()
        ));
    }
    if parent.leases.is_empty() {
        return Err(format!(
            "parent task {} contract has no leases to split",
            parent.task
        ));
    }

    let (parent_depth, parent_budget) = validate_split_depth_and_budgets(
        parent,
        &spec.children,
        spec.parent_budget,
        cli_parent_budget,
    )?;
    let children = spec
        .children
        .iter()
        .zip(protected_by_child)
        .enumerate()
        .map(|(idx, (child, protected))| {
            validate_split_child(idx, parent, child, protected.as_ref())
        })
        .collect::<Result<Vec<_>, String>>()?;
    validate_sibling_leases(&children)?;

    Ok(ValidatedSplit {
        parent_depth,
        parent_budget,
        children,
    })
}

fn stage_split_children(
    store: &PostgresStore,
    cas: &ContextCas,
    parent: &TaskContract,
    parent_digest: Sha256,
    validated: &ValidatedSplit,
) -> Result<(Vec<SplitChildSpec>, Vec<Vec<Sha256>>), String> {
    let mut specs = Vec::with_capacity(validated.children.len());
    let mut kept_by_child = Vec::with_capacity(validated.children.len());
    for (idx, child) in validated.children.iter().enumerate() {
        let folded = crate::coord_store::bundle::fold(
            store,
            parent.mission,
            parent.task,
            child.invariants.clone(),
        )?;
        let bundle_digest = folded.bundle.digest().map_err(|error| error.to_string())?;
        let context = ContextRef {
            bundle: bundle_digest,
            through_event: folded.bundle.through_event,
        };
        let provisional_task = parent
            .task
            .saturating_add(i64::try_from(idx).unwrap_or(0))
            .saturating_add(1);
        let provisional = TaskContract {
            task: provisional_task,
            revision: 1,
            mission: parent.mission,
            source: parent.source.clone(),
            base: parent.base.clone(),
            goal: child.goal.clone(),
            non_goals: child.non_goals.clone(),
            leases: child.leases.clone(),
            invariants: child.invariants.clone(),
            acceptance: child.acceptance.clone(),
            context: context.clone(),
            split_from: Some(ContractSplitRef {
                parent_contract: parent_digest,
                parent_depth: validated.parent_depth,
                parent_budget: validated.parent_budget,
                allocated_budget: child.budget,
            }),
        };
        let mut kept = keep_checked(cas, &provisional, &folded, child.protected.as_ref())
            .map_err(Refusal::message)?;
        for inv in &child.invariants {
            if let Invariant::ProtectedPathsUntouched { list } = inv
                && !kept.contains(list)
            {
                kept.push(*list);
            }
        }
        kept_by_child.push(kept);
        specs.push(SplitChildSpec {
            worker: child.worker.clone(),
            brief: child.brief.clone(),
            model: child.model.clone(),
            goal: child.goal.clone(),
            non_goals: child.non_goals.clone(),
            leases: child.leases.clone(),
            invariants: child.invariants.clone(),
            acceptance: child.acceptance.clone(),
            context,
            budget: child.budget,
        });
    }
    Ok((specs, kept_by_child))
}

/// Execute `spawn task split` end-to-end against `store` and `cas`, returning
/// the JSON output payload.
pub(crate) fn execute_split(
    store: &PostgresStore,
    cas: &ContextCas,
    parent_task: i64,
    split_file_path: &Path,
    cli_parent_budget: Option<u64>,
) -> Result<Value, String> {
    let spec = SplitSpecFile::read(split_file_path)?;
    let spec_dir = split_file_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let held = store
        .task_contract_held(parent_task)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("task {parent_task} has no held contract"))?;

    let mut protected_by_child = Vec::with_capacity(spec.children.len());
    for child in &spec.children {
        let protected = child
            .protected
            .as_deref()
            .map(|path| read_protected_bytes(spec_dir, path))
            .transpose()?;
        protected_by_child.push(protected);
    }

    let validated = validate_split_spec(
        &held.contract,
        &spec,
        &protected_by_child,
        cli_parent_budget,
    )?;
    let (specs, kept_by_child) =
        stage_split_children(store, cas, &held.contract, held.digest, &validated)?;

    let recorded = store
        .task_split_contracted(parent_task, validated.parent_budget, &specs)
        .map_err(|error| {
            let text = error.to_string();
            if text.contains(" collide with those task ") {
                format!("no split recorded: lease conflict (23P01): {text}")
            } else {
                text
            }
        })?;

    let mut children_json = Vec::with_capacity(recorded.children.len());
    for (recorded_child, kept) in recorded.children.iter().zip(&kept_by_child) {
        let unkept = publish(cas, &recorded_child.contract, kept);
        let mut entry = json!({
            "task": recorded_child.task,
            "event": recorded_child.event,
            "digest": recorded_child.digest.to_string(),
            "bundle": recorded_child.contract.context.bundle.to_string(),
            "allocated_budget": recorded_child
                .contract
                .split_from
                .as_ref()
                .map(|sr| sr.allocated_budget),
        });
        if let Some(why) = unkept {
            entry["context_store"] = json!(format!(
                "not kept ({why}); run `spawn task contract {}` to put and pin it again",
                recorded_child.task
            ));
        }
        children_json.push(entry);
    }

    Ok(json!({
        "parent_task": recorded.parent_task,
        "mission": recorded.mission,
        "parent_contract": recorded.parent_contract.to_string(),
        "split_edge": recorded.split_edge,
        "children": children_json,
    }))
}

fn parse_positive_u64(raw: &str, flag: &str) -> Result<u64, String> {
    let val: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("--{flag} must be a positive integer, not {raw:?}"))?;
    if val == 0 || i64::try_from(val).is_err() {
        return Err(format!(
            "--{flag} must be within 1..={}, not {val}",
            i64::MAX
        ));
    }
    Ok(val)
}

/// CLI entrypoint for `spawn task split <parent-task-id> --split-file <path> [--parent-budget <u64>] [--cas-dir <dir>]`.
pub(crate) fn task_split_command(rest: &[String]) -> Result<i32, String> {
    let Some((word, tail)) = rest.split_first() else {
        return Err(SPLIT_USAGE.to_string());
    };
    if matches!(word.as_str(), "--help" | "-h") {
        println!("{SPLIT_USAGE}");
        return Ok(0);
    }
    let parent_task: i64 =
        word.parse().ok().filter(|task| *task > 0).ok_or_else(|| {
            format!("spawn task split: <parent-task-id> is a task id, not {word}")
        })?;
    let flags = Flags::parse(tail)?;
    for name in flags.names() {
        if !matches!(name, "split-file" | "parent-budget" | "cas-dir") {
            return Err(format!("unknown flag --{name}\n{SPLIT_USAGE}"));
        }
    }
    let split_file = flags
        .get("split-file")
        .filter(|raw| !raw.trim().is_empty())
        .ok_or_else(|| format!("--split-file is required\n{SPLIT_USAGE}"))?;
    let cli_parent_budget = flags
        .get("parent-budget")
        .map(|raw| parse_positive_u64(&raw, "parent-budget"))
        .transpose()?;
    let store = crate::open_store()?;
    let cas = super::contracted::open_cas(&flags)?;
    let answer = execute_split(
        &store,
        &cas,
        parent_task,
        Path::new(&split_file),
        cli_parent_budget,
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).unwrap_or_default()
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use spawn_core::coord::{
        BaseRef, FileLockLease, LeaseMode, LeasePath, RepoPath, SplitEdge, TaskContract,
    };
    use spawn_core::id::CommitId;
    use spawn_postgres::testing::TestSchema;

    use super::*;

    const CONTRACT_BYTES: &[u8] =
        include_bytes!("../../../spawn-core/testdata/context-v1/task-contract.ctx");

    fn sample_parent_contract(
        leases: BTreeSet<FileLockLease>,
        invariants: BTreeSet<Invariant>,
        split_from: Option<ContractSplitRef>,
    ) -> TaskContract {
        let mut contract = TaskContract::decode(CONTRACT_BYTES).expect("golden contract");
        contract.task = 10;
        contract.mission = 1;
        contract.revision = 1;
        contract.leases = leases;
        contract.invariants = invariants;
        contract.split_from = split_from;
        contract
    }

    fn lease(path: &str, mode: LeaseMode) -> FileLockLease {
        let (root, dir) = path.strip_suffix('/').map_or((path, false), |r| (r, true));
        FileLockLease {
            path: if dir {
                LeasePath::Dir(RepoPath::new(root).expect("dir"))
            } else {
                LeasePath::File(RepoPath::new(root).expect("file"))
            },
            mode,
        }
    }

    fn acc_check() -> Vec<Acceptance> {
        vec![Acceptance::Check {
            name: Text::new("tests").expect("check"),
        }]
    }

    fn child_file(
        goal: &str,
        leases: BTreeSet<FileLockLease>,
        invariants: BTreeSet<Invariant>,
        acceptance: Vec<Acceptance>,
        budget: u64,
    ) -> SplitChildFile {
        SplitChildFile {
            worker: None,
            brief: None,
            model: None,
            goal: Text::new(goal).expect("goal"),
            non_goals: Vec::new(),
            leases,
            invariants,
            protected: None,
            acceptance,
            budget,
        }
    }

    #[test]
    fn split_spec_parsing_rejects_unknown_fields_and_invalid_json() {
        let bad = br#"{"parent_budget": 100, "extra": 1, "children": []}"#;
        assert!(SplitSpecFile::parse(bad).is_err());

        let child_extra = br#"{
            "children": [{
                "goal": "a",
                "leases": [{"path": {"file": "src/a.rs"}, "mode": "exclusive"}],
                "acceptance": [{"type": "review"}],
                "budget": 10,
                "unknown": true
            }]
        }"#;
        assert!(SplitSpecFile::parse(child_extra).is_err());
    }

    #[test]
    fn validate_split_spec_enforces_count_depth_and_budget_invariants() {
        let parent_inv =
            BTreeSet::from([Invariant::LeasesRespected {}, Invariant::NoBuildTimeCode {}]);
        let parent = sample_parent_contract(
            BTreeSet::from([lease("src/", LeaseMode::Exclusive)]),
            parent_inv.clone(),
            None,
        );

        let empty = SplitSpecFile {
            parent_budget: Some(10),
            children: Vec::new(),
        };
        assert!(validate_split_spec(&parent, &empty, &[], None).is_err());

        let five = SplitSpecFile {
            parent_budget: Some(100),
            children: (0..5)
                .map(|i| {
                    child_file(
                        &format!("g{i}"),
                        BTreeSet::from([lease(&format!("src/f{i}.rs"), LeaseMode::Exclusive)]),
                        parent_inv.clone(),
                        acc_check(),
                        10,
                    )
                })
                .collect(),
        };
        assert!(validate_split_spec(&parent, &five, &vec![None; 5], None).is_err());

        let deep_parent = sample_parent_contract(
            BTreeSet::from([lease("src/", LeaseMode::Exclusive)]),
            parent_inv.clone(),
            Some(ContractSplitRef {
                parent_contract: Sha256::of(b"c1"),
                parent_depth: 1,
                parent_budget: 100,
                allocated_budget: 50,
            }),
        );
        let one_ok = SplitSpecFile {
            parent_budget: Some(50),
            children: vec![child_file(
                "g0",
                BTreeSet::from([lease("src/a.rs", LeaseMode::Exclusive)]),
                parent_inv.clone(),
                acc_check(),
                10,
            )],
        };
        assert!(validate_split_spec(&deep_parent, &one_ok, &[None], None).is_err());

        let zero_budget = SplitSpecFile {
            parent_budget: Some(10),
            children: vec![child_file(
                "g0",
                BTreeSet::from([lease("src/a.rs", LeaseMode::Exclusive)]),
                parent_inv.clone(),
                acc_check(),
                0,
            )],
        };
        assert!(validate_split_spec(&parent, &zero_budget, &[None], None).is_err());

        let over_budget = SplitSpecFile {
            parent_budget: Some(10),
            children: vec![
                child_file(
                    "g0",
                    BTreeSet::from([lease("src/a.rs", LeaseMode::Exclusive)]),
                    parent_inv.clone(),
                    acc_check(),
                    6,
                ),
                child_file(
                    "g1",
                    BTreeSet::from([lease("src/b.rs", LeaseMode::Exclusive)]),
                    parent_inv,
                    acc_check(),
                    5,
                ),
            ],
        };
        assert!(validate_split_spec(&parent, &over_budget, &[None, None], None).is_err());
    }

    #[test]
    fn validate_split_spec_enforces_lease_invariant_and_acceptance_rules() {
        let parent_inv =
            BTreeSet::from([Invariant::LeasesRespected {}, Invariant::NoBuildTimeCode {}]);
        let parent = sample_parent_contract(
            BTreeSet::from([
                lease("src/", LeaseMode::Exclusive),
                lease("docs/", LeaseMode::Shared),
            ]),
            parent_inv.clone(),
            None,
        );
        let single =
            |p: &str, m: LeaseMode, inv: BTreeSet<Invariant>, acc: Vec<Acceptance>| SplitSpecFile {
                parent_budget: Some(10),
                children: vec![child_file("g0", BTreeSet::from([lease(p, m)]), inv, acc, 5)],
            };

        let weak = BTreeSet::from([Invariant::LeasesRespected {}]);
        for bad in [
            single(
                "other/a.rs",
                LeaseMode::Exclusive,
                parent_inv.clone(),
                acc_check(),
            ),
            single(
                "docs/a.md",
                LeaseMode::Exclusive,
                parent_inv.clone(),
                acc_check(),
            ),
            single("src/a.rs", LeaseMode::Exclusive, weak, acc_check()),
            single(
                "src/a.rs",
                LeaseMode::Exclusive,
                parent_inv.clone(),
                Vec::new(),
            ),
            SplitSpecFile {
                parent_budget: Some(10),
                children: vec![child_file(
                    "g0",
                    BTreeSet::new(),
                    parent_inv,
                    acc_check(),
                    5,
                )],
            },
        ] {
            assert!(validate_split_spec(&parent, &bad, &[None], None).is_err());
        }
    }

    #[test]
    fn validate_split_spec_enforces_sibling_conflicts_and_accepts_valid() {
        let parent_inv =
            BTreeSet::from([Invariant::LeasesRespected {}, Invariant::NoBuildTimeCode {}]);
        let parent = sample_parent_contract(
            BTreeSet::from([
                lease("src/", LeaseMode::Exclusive),
                lease("docs/", LeaseMode::Shared),
            ]),
            parent_inv.clone(),
            None,
        );
        for mode_right in [LeaseMode::Exclusive, LeaseMode::Shared] {
            let conflict = SplitSpecFile {
                parent_budget: Some(20),
                children: vec![
                    child_file(
                        "g0",
                        BTreeSet::from([lease("docs/guide.md", LeaseMode::Shared)]),
                        parent_inv.clone(),
                        acc_check(),
                        10,
                    ),
                    child_file(
                        "g1",
                        BTreeSet::from([lease("docs/guide.md", mode_right)]),
                        parent_inv.clone(),
                        acc_check(),
                        10,
                    ),
                ],
            };
            assert!(validate_split_spec(&parent, &conflict, &[None, None], None).is_err());
        }

        let valid = SplitSpecFile {
            parent_budget: Some(100),
            children: vec![
                child_file(
                    "g0",
                    BTreeSet::from([lease("src/a.rs", LeaseMode::Exclusive)]),
                    parent_inv.clone(),
                    acc_check(),
                    60,
                ),
                child_file(
                    "g1",
                    BTreeSet::from([lease("docs/a.md", LeaseMode::Shared)]),
                    parent_inv,
                    acc_check(),
                    40,
                ),
            ],
        };
        let ok = validate_split_spec(&parent, &valid, &[None, None], None).expect("valid split");
        assert_eq!(
            (ok.parent_depth, ok.parent_budget, ok.children.len()),
            (0, 100, 2)
        );
    }

    #[test]
    fn execute_split_persists_pg_rows_and_pins_child_contracts_in_context_cas() {
        let schema = TestSchema::new("coord_cli_split_exec");
        let store = schema.store();
        let source_path = "/tmp/spawn-cli-split-repo";
        let mission = store
            .mission_add("split exec", &json!([source_path]), "human")
            .expect("mission");
        let parent_task = store
            .task_assign(mission, "ephemeral", "parent", "parent task", "default")
            .expect("parent task");

        let mut parent_contract = sample_parent_contract(
            BTreeSet::from([lease("src/", LeaseMode::Exclusive)]),
            BTreeSet::from([Invariant::LeasesRespected {}]),
            None,
        );
        parent_contract.task = parent_task;
        parent_contract.mission = mission;
        parent_contract.source = Text::new(source_path).expect("source");
        parent_contract.base = BaseRef {
            commit: CommitId::new("a".repeat(40)).expect("commit"),
            snapshot: Sha256::of(b"base-snap"),
        };
        store
            .task_contract(&parent_contract)
            .expect("parent contract");
        let parent_digest = parent_contract.digest().expect("parent digest");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let scratch =
            std::env::temp_dir().join(format!("spawn-cli-split-{}-{nanos:x}", std::process::id()));
        let cas = ContextCas::new(spawn_cas::Store::open(scratch.join("cas")).expect("open cas"));

        let split_path = scratch.join("split.json");
        let child_json = |worker: &str, path: &str, budget: u64| {
            json!({
                "worker": worker, "goal": format!("implement {worker}"),
                "leases": [{"path": {"file": path}, "mode": "exclusive"}],
                "invariants": [{"type": "leases_respected"}],
                "acceptance": [{"type": "check", "name": "tests"}],
                "budget": budget
            })
        };
        std::fs::write(
            &split_path,
            serde_json::to_vec(&json!({
                "parent_budget": 100,
                "children": [child_json("part-a", "src/a.rs", 60), child_json("part-b", "src/b.rs", 40)]
            }))
            .expect("json"),
        )
        .expect("write split file");

        let out =
            execute_split(&store, &cas, parent_task, &split_path, None).expect("execute_split");
        assert_eq!(
            (&out["parent_task"], &out["parent_contract"]),
            (&json!(parent_task), &json!(parent_digest.to_string()))
        );
        let edge: SplitEdge =
            serde_json::from_value(out["split_edge"].clone()).expect("split edge");
        assert_eq!(
            store
                .get_split_edge_by_parent(&parent_digest)
                .expect("edge"),
            Some(edge.clone())
        );

        let children = out["children"].as_array().expect("children array");
        assert_eq!(children.len(), 2);
        for (idx, child_entry) in children.iter().enumerate() {
            let child_task = child_entry["task"].as_i64().expect("child task");
            let digest: Sha256 = child_entry["digest"]
                .as_str()
                .expect("digest")
                .parse()
                .expect("sha256");
            assert_eq!(digest, edge.children[idx]);
            let cas_bytes = cas
                .get(&digest)
                .expect("cas read")
                .expect("child contract in CAS");
            let decoded = TaskContract::decode(&cas_bytes).expect("decode CAS");
            assert_eq!(decoded.task, child_task);
            assert_eq!(
                decoded.split_from,
                Some(ContractSplitRef {
                    parent_contract: parent_digest,
                    parent_depth: 0,
                    parent_budget: 100,
                    allocated_budget: edge.child_budgets[idx],
                })
            );
            assert!(
                cas.pinned(child_task)
                    .expect("pins")
                    .iter()
                    .any(|d| d.to_string() == digest.to_string())
            );
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
