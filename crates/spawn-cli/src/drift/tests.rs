#![cfg(test)]

//! Drift over real D6 trees: what a move of main asks of a task, from the
//! task's touched paths (a Merkle diff from its effective base) and the
//! write-free merge probe, classified by `coord::classify`:
//!
//! - a disjoint landing asks nothing (no record);
//! - an overlapping landing that merges cleanly (another hunk of the
//!   registry) asks a rebase;
//! - an overlapping landing that conflicts (the same line) asks a replan,
//!   naming the conflict;
//! - a landing that changes only a file a fact cites asks a refresh;
//!
//! and the probe writes nothing into the store; and a holder a pending
//! replan already asks about is not drifted again by the same sibling's
//! next checkpoint.
//!
//! On a real PostgreSQL (`SPAWN_TEST_DATABASE_URL`), the judgement cites the
//! facts of the bundle the worker was **actually delivered**: the contract
//! names a bundle digest kept in the same scratch context CAS as the D6
//! trees, and that bundle plus every fact it names is read back verified.
//! Two staged sequences pin the timing the cap makes decisive:
//!
//! - the delivered bundle names the cited fact because it was folded and
//!   kept before sibling leases filled `RECORD_CAP`; a later fresh fold
//!   drops that fact, yet the landing still asks a refresh against the
//!   worker's earlier context;
//! - the sibling leases fill the cap before the delivered bundle is folded,
//!   so the delivered bundle names no fact and the same move asks nothing.
//!
//! When the contract's bundle was never kept in the CAS (the golden
//! synthetic contract, or an evicted D6 record), the judgement falls back to
//! the bundle folded for the mission now: a landing that changes a file
//! only a fact that fold leaves out cites nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use spawn_cas::{Digest, TreeEntryKind, TreeMutation, empty_tree_digest};
use spawn_core::coord::{
    Canonical, DriftAction, DriftCause, Evidence, Fact, FileLockLease, LeaseMode, LeasePath,
    NonEmpty, Replan, RepoPath, Sha256, Text, classify,
};
use spawn_core::id::CommitId;
use spawn_host::CasMerkleStore;
use spawn_postgres::PendingDrift;

use super::landing::action;
use super::sibling::{replans_asked, to_record};
use super::{Measured, may_conflict};
use crate::coord_cli::bundle_tests::{Mission, SOURCE, leases};
use crate::coord_store::bundle::keep;
use crate::coord_store::cas::ContextCas;
use crate::deliver::D6Tree;

/// A scratch directory of its own, removed when dropped.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("spawn-drift-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a scratch directory");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file(cas: &CasMerkleStore, path: &str, text: &str) -> TreeMutation {
    let (digest, size) = cas.put_bytes_blob(text.as_bytes()).expect("a blob");
    TreeMutation::Upsert {
        path: path
            .split('/')
            .map(|name| name.as_bytes().to_vec())
            .collect(),
        kind: TreeEntryKind::File,
        id: digest.as_bytes(),
        size,
    }
}

fn tree(cas: &CasMerkleStore, from: &Digest, changes: &[TreeMutation]) -> Digest {
    cas.apply_mutations(from, changes).expect("a tree")
}

fn paths(list: &[&str]) -> BTreeSet<RepoPath> {
    list.iter()
        .map(|path| RepoPath::new(*path).expect("a path"))
        .collect()
}

fn lease(path: &str, mode: LeaseMode) -> FileLockLease {
    FileLockLease {
        path: LeasePath::File(RepoPath::new(path).expect("a path")),
        mode,
    }
}

/// The fact the bundled-sequence tests use: its evidence is the blob of the
/// base `docs/cited.md` (`"cited 1\n"`), so `cited` is the path it cites.
fn cited_fact() -> Fact {
    Fact {
        claim: Text::new("Read from docs/cited.md.").expect("a claim"),
        evidence: Evidence::Blob {
            path: RepoPath::new("docs/cited.md").expect("a path"),
            blob: Sha256::of(b"cited 1\n"),
        },
    }
}

/// The move of the bundled sequences: main changes `docs/cited.md` from
/// `"cited 1\n"` to `"cited 2\n"`; returns the main tree and the real Merkle
/// delta of that move from `Case`'s base.
fn cited_move(case: &Case) -> (D6Tree<'_>, BTreeSet<RepoPath>) {
    let main_root = tree(
        &case.cas,
        &case.base,
        &[file(&case.cas, "docs/cited.md", "cited 2\n")],
    );
    let base = D6Tree::of_root(&case.cas, case.base.clone());
    let main = D6Tree::of_root(&case.cas, main_root);
    let delta = base.touched(&main).expect("the move's paths");
    (main, delta)
}

/// Every file under `dir`, counted: what a write would add to.
fn files(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() { files(&path) } else { 1 }
            })
            .sum()
    })
}

const REGISTRY: &str = "docs/feature-map/registry.json";

/// The registry's lines `a` to `j`, one changed: `line` set to `text`.
fn registry(edits: &[(usize, &str)]) -> String {
    let mut lines: Vec<String> = ('a'..='j').map(|c| format!("  \"{c}\": {{}},")).collect();
    for (line, text) in edits {
        lines[*line] = (*text).to_string();
    }
    format!("{{\n{}\n}}\n", lines.join("\n"))
}

/// A base, a task head (its own edits) and a main (the landing), with what
/// the move asks of the task holding `leases`, whose facts cite `cited`.
struct Case {
    scratch: Scratch,
    cas: CasMerkleStore,
    base: Digest,
}

impl Case {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        let cas = CasMerkleStore::open(scratch.0.join("cas")).expect("a store");
        let base = tree(
            &cas,
            &empty_tree_digest(),
            &[
                file(&cas, REGISTRY, &registry(&[])),
                file(&cas, "src/task.rs", "task 1\n"),
                file(&cas, "src/other.rs", "other 1\n"),
                file(&cas, "docs/cited.md", "cited 1\n"),
            ],
        );
        Self { scratch, cas, base }
    }

    fn ask(
        &self,
        head: &[TreeMutation],
        main: &[TreeMutation],
        leases: &[FileLockLease],
        cited: &BTreeMap<Sha256, RepoPath>,
    ) -> Option<DriftAction> {
        let head = tree(&self.cas, &self.base, head);
        let main = tree(&self.cas, &self.base, main);
        let base_tree = D6Tree::of_root(&self.cas, self.base.clone());
        let main_tree = D6Tree::of_root(&self.cas, main);
        let delta = base_tree.touched(&main_tree).expect("the move's paths");
        let measured = Measured {
            base: D6Tree::of_root(&self.cas, self.base.clone()),
            head: D6Tree::of_root(&self.cas, head),
        };
        let touched = measured.touched().expect("the task's paths");
        let before = files(&self.scratch.0);
        let conflicts = if may_conflict(&delta, &touched) {
            measured
                .conflicts(&self.cas, &main_tree)
                .expect("the probe")
        } else {
            BTreeSet::new()
        };
        assert_eq!(files(&self.scratch.0), before, "the probe writes nothing");
        let leases: BTreeSet<FileLockLease> = leases.iter().cloned().collect();
        classify(&delta, &leases, &touched, cited, &conflicts)
    }
}

#[test]
fn a_disjoint_landing_asks_nothing() {
    let case = Case::new("disjoint");
    let head = [file(&case.cas, "src/task.rs", "task 2\n")];
    let main = [file(&case.cas, "src/other.rs", "other 2\n")];
    let leases = [lease("src/task.rs", LeaseMode::Exclusive)];
    assert_eq!(case.ask(&head, &main, &leases, &BTreeMap::new()), None);
}

#[test]
fn an_overlapping_landing_that_merges_cleanly_asks_a_rebase() {
    let case = Case::new("clean");
    let head = [
        file(&case.cas, "src/task.rs", "task 2\n"),
        file(
            &case.cas,
            REGISTRY,
            &registry(&[(8, "  \"i\": {\"task\": 1},")]),
        ),
    ];
    let main = [file(
        &case.cas,
        REGISTRY,
        &registry(&[(1, "  \"b\": {\"main\": 1},")]),
    )];
    let leases = [
        lease("src/task.rs", LeaseMode::Exclusive),
        lease(REGISTRY, LeaseMode::Shared),
    ];
    assert_eq!(
        case.ask(&head, &main, &leases, &BTreeMap::new()),
        Some(DriftAction::Rebase {
            paths: spawn_core::coord::NonEmpty::new(paths(&[REGISTRY])).expect("paths"),
        })
    );
}

#[test]
fn a_conflicting_landing_asks_a_replan_naming_the_conflict() {
    let case = Case::new("conflict");
    let head = [file(
        &case.cas,
        REGISTRY,
        &registry(&[(4, "  \"e\": {\"task\": 1},")]),
    )];
    let main = [file(
        &case.cas,
        REGISTRY,
        &registry(&[(4, "  \"e\": {\"main\": 1},")]),
    )];
    let leases = [lease(REGISTRY, LeaseMode::Shared)];
    let Some(DriftAction::Replan(replan)) = case.ask(&head, &main, &leases, &BTreeMap::new())
    else {
        panic!("a replan");
    };
    assert_eq!(**replan.conflicts(), paths(&[REGISTRY]));
}

#[test]
fn a_landing_under_an_exclusive_lease_asks_a_replan_even_when_clean() {
    let case = Case::new("exclusive");
    let main = [file(&case.cas, "src/task.rs", "task from main\n")];
    let leases = [lease("src/task.rs", LeaseMode::Exclusive)];
    let Some(DriftAction::Replan(replan)) = case.ask(&[], &main, &leases, &BTreeMap::new()) else {
        panic!("a replan");
    };
    assert_eq!(**replan.conflicts(), paths(&["src/task.rs"]));
}

#[test]
fn a_landing_that_changes_only_a_cited_file_asks_a_refresh() {
    let case = Case::new("cited");
    let fact = Sha256::of(b"a fact read from docs/cited.md");
    let cited: BTreeMap<Sha256, RepoPath> =
        [(fact, RepoPath::new("docs/cited.md").expect("a path"))]
            .into_iter()
            .collect();
    let head = [file(&case.cas, "src/task.rs", "task 2\n")];
    let main = [file(&case.cas, "docs/cited.md", "cited 2\n")];
    let leases = [lease("src/task.rs", LeaseMode::Exclusive)];
    assert_eq!(
        case.ask(&head, &main, &leases, &cited),
        Some(DriftAction::RefreshFacts {
            stale: spawn_core::coord::NonEmpty::new([fact].into_iter().collect()).expect("a fact"),
        })
    );
}

#[test]
fn a_landing_asks_a_refresh_only_for_facts_the_tasks_bundle_names() {
    let case = Case::new("bundled");
    let mission = Mission::new("drift_bundled");
    let target = mission.task("target");
    mission.contract(target, [lease("src/task.rs", LeaseMode::Exclusive)]);
    let cited = cited_fact();
    let digest = spawn_core::coord::Canonical::digest(&cited).expect("a digest");
    mission.reporter("reporter", std::slice::from_ref(&cited), true);
    // Main changes only the cited file; the target has no checkpoint, so it
    // touched nothing and nothing is probed.
    let delta = paths(&["docs/cited.md"]);
    let main = D6Tree::of_root(&case.cas, case.base.clone());
    // The target's contract names the golden synthetic bundle, whose record
    // was never kept in this scratch CAS: `cited_by` takes the missing
    // delivered-bundle branch and falls back to the fold for the mission
    // now. Before the sibling leases fill the cap that fold names the fact.
    let judge = |mission: &Mission| {
        let targets = mission
            .store
            .drift_targets(Some(SOURCE), None)
            .expect("the targets");
        let target = targets
            .iter()
            .find(|candidate| candidate.task == target)
            .expect("the target");
        action(&mission.store, &case.cas, target, &delta, &main).expect("judged")
    };
    assert_eq!(mission.fold(target).facts.len(), 1);
    assert_eq!(
        judge(&mission),
        Some(DriftAction::RefreshFacts {
            stale: spawn_core::coord::NonEmpty::new([digest].into_iter().collect())
                .expect("a fact"),
        })
    );
    // Other tasks now hold enough leases to fill the bundle: the fact, the
    // mission's only one and so its best ranked, is left out of the fresh
    // fold, and the fallback judgement asks nothing.
    mission.holder("older", leases("a", 900));
    mission.holder("newer", leases("b", 900));
    let folded = mission.fold(target);
    assert!(folded.facts.is_empty());
    assert_eq!(folded.omitted.facts, 1);
    assert_eq!(judge(&mission), None);
}

/// Sequence A of the delivered-bundle judgement (the P1 regression): the
/// cited fact is reported and the target's bundle is folded and kept in the
/// scratch CAS **before** sibling leases fill `RECORD_CAP`. The target's
/// staged contract names that kept bundle. Afterwards two sibling tasks
/// hold 1,800 leases, so a fresh fold drops the cited fact; the landing
/// changing `docs/cited.md` must still ask a refresh, because the worker was
/// delivered the bundle that names the fact.
#[test]
fn a_landing_judges_staleness_against_the_bundle_delivered_before_cap_fill() {
    let case = Case::new("delivered_first");
    let mission = Mission::new("drift_delivered_first");
    let target = mission.task("target");
    let cited = cited_fact();
    let fact_digest = spawn_core::coord::Canonical::digest(&cited).expect("a digest");
    // The fact is established by an open reporter while no sibling lease
    // competes for the record cap.
    mission.reporter("reporter", std::slice::from_ref(&cited), true);
    // Fold the target's delivered bundle now: it names the fact and omits
    // nothing, and keep bundle + fact in the SAME scratch CAS the landing
    // judgement opens from `case.cas`'s root.
    let delivered = mission.fold(target);
    assert_eq!(
        delivered.facts.len(),
        1,
        "the delivered bundle names the fact"
    );
    assert_eq!(delivered.omitted.facts, 0);
    let bundle_digest = delivered.bundle.digest().expect("a bundle digest");
    let context = ContextCas::open(case.cas.cas().root()).expect("the scratch context store");
    let kept = keep(&context, &delivered).expect("keep the delivered bundle and its facts");
    assert_eq!(
        kept.first(),
        Some(&bundle_digest),
        "the bundle digest is kept first"
    );
    assert!(
        kept.contains(&fact_digest),
        "the cited fact is kept beside the bundle"
    );
    // Stage the target's real contract naming exactly that delivered bundle.
    mission.contract_with_bundle(
        target,
        [lease("src/task.rs", LeaseMode::Exclusive)],
        bundle_digest,
    );
    // Only after delivery do the two sibling holders fill the cap: a fresh
    // fold for the target now has no room for the fact.
    mission.holder("older", leases("a", 900));
    mission.holder("newer", leases("b", 900));
    let refolded = mission.fold(target);
    assert!(
        refolded.facts.is_empty(),
        "a fresh fold drops the cited fact"
    );
    assert_eq!(refolded.omitted.facts, 1);
    // Main changes the cited file; the target has no checkpoint, so its own
    // touched set is empty and no merge probe runs.
    let (main, delta) = cited_move(&case);
    let targets = mission
        .store
        .drift_targets(Some(SOURCE), None)
        .expect("the targets");
    let held = targets
        .iter()
        .find(|candidate| candidate.task == target)
        .expect("the target");
    let verdict = action(&mission.store, &case.cas, held, &delta, &main).expect("judged");
    assert_eq!(
        verdict,
        Some(DriftAction::RefreshFacts {
            stale: NonEmpty::new(BTreeSet::from([fact_digest])).expect("one stale fact"),
        })
    );
}

/// Sequence B of the delivered-bundle judgement: the two sibling lease
/// holders fill `RECORD_CAP` **before** the target's bundle is folded and
/// kept. The delivered bundle therefore names no fact (`omitted.facts ==
/// 1`); the target's contract names that empty-fact bundle. After staging
/// it, the sibling leases are released through fresh contract revisions and
/// a fresh fold is asserted to include the fact again — so the landing
/// changing `docs/cited.md` asking nothing can only be because the judgement
/// is pinned to the fact-less bundle the worker was delivered, not to the
/// mission as it stands after the cap clears.
#[test]
fn a_landing_asks_nothing_when_the_delivered_bundle_left_the_fact_out() {
    let case = Case::new("delivered_empty");
    let mission = Mission::new("drift_delivered_empty");
    let target = mission.task("target");
    let cited = cited_fact();
    let fact_digest = spawn_core::coord::Canonical::digest(&cited).expect("a digest");
    mission.reporter("reporter", std::slice::from_ref(&cited), true);
    // Sibling leases fill the cap first.
    let older = mission.holder("older", leases("a", 900));
    let newer = mission.holder("newer", leases("b", 900));
    // The bundle delivered to the target has no room for the mission's only
    // fact.
    let delivered = mission.fold(target);
    assert!(delivered.bundle.facts.is_empty());
    assert!(delivered.facts.is_empty());
    assert_eq!(delivered.omitted.facts, 1);
    let bundle_digest = delivered.bundle.digest().expect("a bundle digest");
    let context = ContextCas::open(case.cas.cas().root()).expect("the scratch context store");
    let kept = keep(&context, &delivered).expect("keep the delivered bundle");
    assert_eq!(kept.first(), Some(&bundle_digest));
    assert!(!kept.contains(&fact_digest), "the omitted fact is not kept");
    // Stage the target's contract naming that fact-less delivered bundle.
    mission.contract_with_bundle(
        target,
        [lease("src/task.rs", LeaseMode::Exclusive)],
        bundle_digest,
    );
    // CR #446 Sequence B tightening: release the two sibling holders' leases
    // through a bumped contract revision with an empty lease set (the real
    // lease-release path). The cap is free again, so a fresh fold for the
    // target now names the cited fact.
    mission.release_leases(older);
    mission.release_leases(newer);
    let refolded = mission.fold(target);
    assert_eq!(
        refolded.facts.len(),
        1,
        "after the sibling leases are released a fresh fold includes the cited fact"
    );
    assert_eq!(refolded.omitted.facts, 0);
    assert!(
        refolded.bundle.facts.contains(&fact_digest),
        "the fresh fold names the cited fact the delivered bundle omitted"
    );
    let (main, delta) = cited_move(&case);
    let targets = mission
        .store
        .drift_targets(Some(SOURCE), None)
        .expect("the targets");
    let held = targets
        .iter()
        .find(|candidate| candidate.task == target)
        .expect("the target");
    assert_eq!(held.held.contract.context.bundle, bundle_digest);
    let verdict = action(&mission.store, &case.cas, held, &delta, &main).expect("judged");
    assert_eq!(
        verdict, None,
        "the delivered empty bundle pins the judgement even though the current fold now cites the fact"
    );
}

/// #446 regression: delivered-bundle verification scans every named fact
/// before falling back. When an earlier-named fact is missing from the
/// context store but a later-named fact is present and undecodable, the
/// corruption must surface as an error instead of the early
/// `Ok(None)` fallback masking it. The missing digest is ordered first so
/// the old short-circuit would have hidden the later record.
#[test]
fn a_missing_earlier_fact_does_not_mask_corruption_of_a_later_fact() {
    let case = Case::new("miss_corrupt");
    let mission = Mission::new("drift_miss_corrupt");
    let target = mission.task("target");
    let cited = cited_fact();
    mission.reporter("reporter", std::slice::from_ref(&cited), true);

    let context = ContextCas::open(case.cas.cas().root()).expect("the scratch context store");
    // A present-but-undecodable fact record, stored content-addressed under
    // the digest the crafted bundle names.
    let corrupt_bytes = b"this is not a canonical Fact record (#446)";
    let d_corrupt = context
        .put_bytes(corrupt_bytes)
        .expect("put the corrupt fact bytes");
    // A digest with no record of its own; the all-zero digest sorts before
    // every real content digest, so the missing fact is visited first.
    let d_missing: Sha256 = format!("sha256:{}", "00".repeat(32))
        .parse()
        .expect("the zero digest parses");
    assert!(d_missing < d_corrupt, "the missing digest must sort first");

    // Craft the delivered bundle naming exactly the two probe facts, and
    // keep it in the same scratch CAS the judgement opens.
    let folded = mission.fold(target);
    let mut bundle = folded.bundle.clone();
    bundle.facts = BTreeSet::from([d_missing, d_corrupt]);
    let bundle_digest = context
        .put(&bundle)
        .expect("keep the crafted delivered bundle");
    mission.contract_with_bundle(
        target,
        [lease("src/task.rs", LeaseMode::Exclusive)],
        bundle_digest,
    );

    let (main, delta) = cited_move(&case);
    let targets = mission
        .store
        .drift_targets(Some(SOURCE), None)
        .expect("the targets");
    let held = targets
        .iter()
        .find(|candidate| candidate.task == target)
        .expect("the target");
    let error = action(&mission.store, &case.cas, held, &delta, &main)
        .expect_err("corruption in a later fact must fail the judgement");
    assert!(
        error.contains("decode a delivered fact"),
        "expected the later fact's decode error, got: {error}"
    );
}

/// #446: when a named fact is missing but every present fact verifies, the
/// scan records the missing digest and reports the incomplete delivered
/// bundle; `cited_by` then takes the documented fresh-fold fallback (which
/// names the mission's cited fact once no leases compete).
#[test]
fn a_missing_named_fact_is_recorded_and_the_fallback_fold_cites_the_rest() {
    let case = Case::new("miss_recorded");
    let mission = Mission::new("drift_miss_recorded");
    let target = mission.task("target");
    let cited = cited_fact();
    let d_good = spawn_core::coord::Canonical::digest(&cited).expect("a fact digest");
    mission.reporter("reporter", std::slice::from_ref(&cited), true);

    let context = ContextCas::open(case.cas.cas().root()).expect("the scratch context store");
    // The one present fact is kept correctly beside the crafted bundle.
    assert_eq!(context.put(&cited).expect("keep the cited fact"), d_good);
    let d_missing: Sha256 = format!("sha256:{}", "00".repeat(32))
        .parse()
        .expect("the zero digest parses");

    let folded = mission.fold(target);
    let mut bundle = folded.bundle.clone();
    bundle.facts = BTreeSet::from([d_missing, d_good]);
    let bundle_digest = context
        .put(&bundle)
        .expect("keep the crafted delivered bundle");
    mission.contract_with_bundle(
        target,
        [lease("src/task.rs", LeaseMode::Exclusive)],
        bundle_digest,
    );

    let targets = mission
        .store
        .drift_targets(Some(SOURCE), None)
        .expect("the targets");
    let held = targets
        .iter()
        .find(|candidate| candidate.task == target)
        .expect("the target");

    let outcome = super::delivered_cited(&case.cas, held)
        .expect("the scan itself succeeds for a missing-but-valid set");
    match outcome {
        super::DeliveredBundle::Incomplete { missing } => {
            assert_eq!(missing, BTreeSet::from([d_missing]));
        }
        super::DeliveredBundle::Complete(_) => panic!("the missing fact must be recorded"),
    }

    let cited_map = super::cited_by(&mission.store, &case.cas, held)
        .expect("the fresh-fold fallback cites the mission's fact");
    assert_eq!(
        cited_map.get(&d_good),
        Some(&RepoPath::new("docs/cited.md").expect("a path")),
        "the fallback fold names the cited file"
    );
}

/// The drift a sibling's checkpoint `event` writes for `holder`.
fn sibling_drift(holder: i64, sibling: i64, event: i64, action: DriftAction) -> PendingDrift {
    PendingDrift {
        task: holder,
        mission: 1,
        agent_id: format!("agent_worker_{holder}"),
        session_id: format!("session_worker_{holder}"),
        event: event + 1,
        cause: DriftCause::SiblingTouched {
            task: sibling,
            commit: CommitId::new("s".repeat(40)).expect("a commit"),
            event,
        },
        action,
        merged: false,
    }
}

fn exclusive_replan() -> DriftAction {
    let touched = NonEmpty::new(paths(&["web/public/sw.js"])).expect("paths");
    DriftAction::Replan(Replan::new(touched.clone(), touched).expect("a replan"))
}

#[test]
fn a_second_checkpoint_of_the_same_sibling_does_not_drift_the_holder_again() {
    let (holder, sibling, other) = (7, 8, 9);
    let replan = exclusive_replan();
    // The first checkpoint: nothing pending, the replan is recorded.
    let mut asked = replans_asked(&[]);
    assert!(to_record(&mut asked, holder, sibling, &replan));
    // The next pass reads it pending; the sibling's next checkpoint
    // touches the same exclusive lease and records nothing.
    let pending = [sibling_drift(holder, sibling, 100, replan.clone())];
    let mut asked = replans_asked(&pending);
    assert!(!to_record(&mut asked, holder, sibling, &replan));
    assert!(
        !to_record(&mut asked, holder, sibling, &replan),
        "nor a third"
    );
    // Another sibling's touch is its own question.
    assert!(to_record(&mut asked, holder, other, &replan));
    // A pending rebase from that sibling asks nothing of the supervisor.
    let rebase = DriftAction::Rebase {
        paths: NonEmpty::new(paths(&["web/public/sw.js"])).expect("paths"),
    };
    let asked = replans_asked(&[sibling_drift(holder, sibling, 100, rebase)]);
    assert!(asked.is_empty());
}

#[test]
fn measured_touched_excludes_handoff_packet() {
    let scratch = Scratch::new("measured-excludes-handoff");
    let cas = CasMerkleStore::open(scratch.0.join("cas")).expect("a store");
    let base_root = tree(
        &cas,
        &empty_tree_digest(),
        &[file(&cas, "src/lib.rs", "v1\n")],
    );
    let head_with_work = tree(
        &cas,
        &base_root,
        &[
            file(&cas, "src/lib.rs", "v2\n"),
            file(
                &cas,
                spawn_core::coord::handoff::HANDOFF_PATH,
                "{\"task\":1}\n",
            ),
        ],
    );
    let head_handoff_only = tree(
        &cas,
        &base_root,
        &[file(
            &cas,
            spawn_core::coord::handoff::HANDOFF_PATH,
            "{\"task\":1}\n",
        )],
    );

    let measured = Measured {
        base: D6Tree::of_root(&cas, base_root.clone()),
        head: D6Tree::of_root(&cas, head_with_work),
    };
    assert_eq!(measured.touched(), Ok(paths(&["src/lib.rs"])));

    let handoff_only = Measured {
        base: D6Tree::of_root(&cas, base_root),
        head: D6Tree::of_root(&cas, head_handoff_only),
    };
    assert_eq!(handoff_only.touched(), Ok(BTreeSet::new()));
}
