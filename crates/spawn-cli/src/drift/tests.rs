#![cfg(test)]

//! Drift over real D6 trees and PG delivered-bundle context CAS verification.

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

const REGISTRY: &str = "docs/feature-map/registry.json";

struct Scratch(std::path::PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("spawn-drift-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file(cas: &CasMerkleStore, path: &str, text: &str) -> TreeMutation {
    let (digest, size) = cas.put_bytes_blob(text.as_bytes()).unwrap();
    TreeMutation::Upsert {
        path: path.split('/').map(|n| n.as_bytes().to_vec()).collect(),
        kind: TreeEntryKind::File,
        id: digest.as_bytes(),
        size,
    }
}

fn tree(cas: &CasMerkleStore, from: &Digest, changes: &[TreeMutation]) -> Digest {
    cas.apply_mutations(from, changes).unwrap()
}

fn paths(list: &[&str]) -> BTreeSet<RepoPath> {
    list.iter().map(|p| RepoPath::new(*p).unwrap()).collect()
}

fn lease(path: &str, mode: LeaseMode) -> FileLockLease {
    FileLockLease {
        path: LeasePath::File(RepoPath::new(path).unwrap()),
        mode,
    }
}

fn cited_fact() -> Fact {
    Fact {
        claim: Text::new("Read from docs/cited.md.").unwrap(),
        evidence: Evidence::Blob {
            path: RepoPath::new("docs/cited.md").unwrap(),
            blob: Sha256::of(b"cited 1\n"),
        },
    }
}

fn cited_move(case: &Case) -> (D6Tree<'_>, BTreeSet<RepoPath>) {
    let main_root = tree(
        &case.cas,
        &case.base,
        &[file(&case.cas, "docs/cited.md", "cited 2\n")],
    );
    let base = D6Tree::of_root(&case.cas, case.base.clone());
    let main = D6Tree::of_root(&case.cas, main_root);
    let delta = base.touched(&main).unwrap();
    (main, delta)
}

fn files(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |es| {
        es.flatten()
            .map(|e| {
                if e.path().is_dir() {
                    files(&e.path())
                } else {
                    1
                }
            })
            .sum()
    })
}

fn registry(edits: &[(usize, &str)]) -> String {
    let mut lines: Vec<String> = ('a'..='j').map(|c| format!("  \"{c}\": {{}},")).collect();
    for (line, text) in edits {
        lines[*line] = (*text).to_string();
    }
    format!("{{\n{}\n}}\n", lines.join("\n"))
}

struct Case {
    scratch: Scratch,
    cas: CasMerkleStore,
    base: Digest,
}

impl Case {
    fn new(name: &str) -> Self {
        let scratch = Scratch::new(name);
        let cas = CasMerkleStore::open(scratch.0.join("cas")).unwrap();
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
        let main_tree = D6Tree::of_root(&self.cas, main);
        let delta = D6Tree::of_root(&self.cas, self.base.clone())
            .touched(&main_tree)
            .unwrap();
        let measured = Measured {
            base: D6Tree::of_root(&self.cas, self.base.clone()),
            head: D6Tree::of_root(&self.cas, head),
        };
        let touched = measured.touched().unwrap();
        let before = files(&self.scratch.0);
        let conflicts = if may_conflict(&delta, &touched) {
            measured.conflicts(&self.cas, &main_tree).unwrap()
        } else {
            BTreeSet::new()
        };
        assert_eq!(files(&self.scratch.0), before, "the probe writes nothing");
        classify(
            &delta,
            &leases.iter().cloned().collect(),
            &touched,
            cited,
            &conflicts,
        )
    }
}

fn target_of(mission: &Mission, target: i64) -> spawn_postgres::DriftTarget {
    mission
        .store
        .drift_targets(Some(SOURCE), None)
        .unwrap()
        .into_iter()
        .find(|c| c.task == target)
        .unwrap()
}

fn sibling_drift(holder: i64, sibling: i64, event: i64, action: DriftAction) -> PendingDrift {
    PendingDrift {
        task: holder,
        mission: 1,
        agent_id: format!("agent_worker_{holder}"),
        session_id: format!("session_worker_{holder}"),
        event: event + 1,
        cause: DriftCause::SiblingTouched {
            task: sibling,
            commit: CommitId::new("s".repeat(40)).unwrap(),
            event,
        },
        action,
        merged: false,
    }
}

#[test]
fn classify_landing_drift_sibling_dedup_and_handoff_exclusion_contract() {
    let case = Case::new("classify");
    let empty = BTreeMap::new();
    // Disjoint -> None.
    assert_eq!(
        case.ask(
            &[file(&case.cas, "src/task.rs", "task 2\n")],
            &[file(&case.cas, "src/other.rs", "other 2\n")],
            &[lease("src/task.rs", LeaseMode::Exclusive)],
            &empty
        ),
        None
    );
    // Clean shared overlap -> Rebase.
    assert_eq!(
        case.ask(
            &[
                file(&case.cas, "src/task.rs", "task 2\n"),
                file(
                    &case.cas,
                    REGISTRY,
                    &registry(&[(8, "  \"i\": {\"task\": 1},")])
                )
            ],
            &[file(
                &case.cas,
                REGISTRY,
                &registry(&[(1, "  \"b\": {\"main\": 1},")])
            )],
            &[
                lease("src/task.rs", LeaseMode::Exclusive),
                lease(REGISTRY, LeaseMode::Shared)
            ],
            &empty,
        ),
        Some(DriftAction::Rebase {
            paths: NonEmpty::new(paths(&[REGISTRY])).unwrap()
        })
    );
    // Conflicting shared overlap -> Replan.
    let Some(DriftAction::Replan(replan)) = case.ask(
        &[file(
            &case.cas,
            REGISTRY,
            &registry(&[(4, "  \"e\": {\"task\": 1},")]),
        )],
        &[file(
            &case.cas,
            REGISTRY,
            &registry(&[(4, "  \"e\": {\"main\": 1},")]),
        )],
        &[lease(REGISTRY, LeaseMode::Shared)],
        &empty,
    ) else {
        panic!("expected replan");
    };
    assert_eq!(**replan.conflicts(), paths(&[REGISTRY]));

    // Exclusive lease hit even without local edits -> Replan.
    let Some(DriftAction::Replan(replan)) = case.ask(
        &[],
        &[file(&case.cas, "src/task.rs", "task from main\n")],
        &[lease("src/task.rs", LeaseMode::Exclusive)],
        &empty,
    ) else {
        panic!("expected replan");
    };
    assert_eq!(**replan.conflicts(), paths(&["src/task.rs"]));
}

#[test]
fn cited_file_sibling_dedup_and_handoff_exclusion_contract() {
    let case = Case::new("cited");
    // Cited file change -> RefreshFacts.
    let fact = Sha256::of(b"a fact read from docs/cited.md");
    let cited = BTreeMap::from([(fact, RepoPath::new("docs/cited.md").unwrap())]);
    assert_eq!(
        case.ask(
            &[file(&case.cas, "src/task.rs", "task 2\n")],
            &[file(&case.cas, "docs/cited.md", "cited 2\n")],
            &[lease("src/task.rs", LeaseMode::Exclusive)],
            &cited
        ),
        Some(DriftAction::RefreshFacts {
            stale: NonEmpty::new(BTreeSet::from([fact])).unwrap()
        })
    );

    // Sibling replan dedup.
    let sw = NonEmpty::new(paths(&["web/public/sw.js"])).unwrap();
    let replan_act = DriftAction::Replan(Replan::new(sw.clone(), sw.clone()).unwrap());
    let mut asked = replans_asked(&[]);
    assert!(to_record(&mut asked, 7, 8, &replan_act));
    let mut asked = replans_asked(&[sibling_drift(7, 8, 100, replan_act.clone())]);
    assert!(!to_record(&mut asked, 7, 8, &replan_act));
    assert!(!to_record(&mut asked, 7, 8, &replan_act));
    assert!(to_record(&mut asked, 7, 9, &replan_act));
    assert!(
        replans_asked(&[sibling_drift(7, 8, 100, DriftAction::Rebase { paths: sw })]).is_empty()
    );

    // Measured::touched excludes handoff packet.
    let h_path = spawn_core::coord::handoff::HANDOFF_PATH;
    let base_root = tree(
        &case.cas,
        &empty_tree_digest(),
        &[file(&case.cas, "src/lib.rs", "v1\n")],
    );
    let with_work = tree(
        &case.cas,
        &base_root,
        &[
            file(&case.cas, "src/lib.rs", "v2\n"),
            file(&case.cas, h_path, "{\"task\":1}\n"),
        ],
    );
    let handoff_only = tree(
        &case.cas,
        &base_root,
        &[file(&case.cas, h_path, "{\"task\":1}\n")],
    );
    assert_eq!(
        Measured {
            base: D6Tree::of_root(&case.cas, base_root.clone()),
            head: D6Tree::of_root(&case.cas, with_work)
        }
        .touched(),
        Ok(paths(&["src/lib.rs"]))
    );
    assert_eq!(
        Measured {
            base: D6Tree::of_root(&case.cas, base_root),
            head: D6Tree::of_root(&case.cas, handoff_only)
        }
        .touched(),
        Ok(BTreeSet::new())
    );
}

#[test]
fn delivered_bundle_cap_timing_and_fallback_contract() {
    let cited = cited_fact();
    let fdig = Canonical::digest(&cited).unwrap();

    // 1. Missing CAS bundle falls back to fresh fold (refresh before cap fill, None after).
    let case = Case::new("bundled");
    let mission = Mission::new("drift_bundled");
    let target = mission.task("target");
    mission.contract(target, [lease("src/task.rs", LeaseMode::Exclusive)]);
    mission.reporter("reporter", std::slice::from_ref(&cited), true);
    let delta = paths(&["docs/cited.md"]);
    let main = D6Tree::of_root(&case.cas, case.base.clone());
    assert_eq!(mission.fold(target).facts.len(), 1);
    assert_eq!(
        action(
            &mission.store,
            &case.cas,
            &target_of(&mission, target),
            &delta,
            &main
        )
        .unwrap(),
        Some(DriftAction::RefreshFacts {
            stale: NonEmpty::new(BTreeSet::from([fdig])).unwrap()
        })
    );
    mission.holder("older", leases("a", 900));
    mission.holder("newer", leases("b", 900));
    let folded = mission.fold(target);
    assert!(folded.facts.is_empty() && folded.omitted.facts == 1);
    assert_eq!(
        action(
            &mission.store,
            &case.cas,
            &target_of(&mission, target),
            &delta,
            &main
        )
        .unwrap(),
        None
    );

    // 2. Sequence A: delivered bundle kept before cap fill still asks refresh after cap fill.
    let case_a = Case::new("delivered_first");
    let m_a = Mission::new("drift_delivered_first");
    let t_a = m_a.task("target");
    m_a.reporter("reporter", std::slice::from_ref(&cited), true);
    let bundle_a = m_a.fold(t_a);
    assert_eq!((bundle_a.facts.len(), bundle_a.omitted.facts), (1, 0));
    let bdig_a = bundle_a.bundle.digest().unwrap();
    let kept_a = keep(
        &ContextCas::open(case_a.cas.cas().root()).unwrap(),
        &bundle_a,
    )
    .unwrap();
    assert!(kept_a.first() == Some(&bdig_a) && kept_a.contains(&fdig));
    m_a.contract_with_bundle(t_a, [lease("src/task.rs", LeaseMode::Exclusive)], bdig_a);
    m_a.holder("older", leases("a", 900));
    m_a.holder("newer", leases("b", 900));
    assert!(m_a.fold(t_a).facts.is_empty() && m_a.fold(t_a).omitted.facts == 1);
    let (main_a, delta_a) = cited_move(&case_a);
    assert_eq!(
        action(
            &m_a.store,
            &case_a.cas,
            &target_of(&m_a, t_a),
            &delta_a,
            &main_a
        )
        .unwrap(),
        Some(DriftAction::RefreshFacts {
            stale: NonEmpty::new(BTreeSet::from([fdig])).unwrap()
        })
    );

    // 3. Sequence B: delivered bundle omitted fact due to cap -> stays None even after cap clears.
    let case_b = Case::new("delivered_empty");
    let m_b = Mission::new("drift_delivered_empty");
    let t_b = m_b.task("target");
    m_b.reporter("reporter", std::slice::from_ref(&cited), true);
    let (older, newer) = (
        m_b.holder("older", leases("a", 900)),
        m_b.holder("newer", leases("b", 900)),
    );
    let del_b = m_b.fold(t_b);
    assert!(del_b.bundle.facts.is_empty() && del_b.facts.is_empty() && del_b.omitted.facts == 1);
    let bdig_b = del_b.bundle.digest().unwrap();
    let kept_b = keep(&ContextCas::open(case_b.cas.cas().root()).unwrap(), &del_b).unwrap();
    assert!(kept_b.first() == Some(&bdig_b) && !kept_b.contains(&fdig));
    m_b.contract_with_bundle(t_b, [lease("src/task.rs", LeaseMode::Exclusive)], bdig_b);
    m_b.release_leases(older);
    m_b.release_leases(newer);
    let refolded = m_b.fold(t_b);
    assert!(
        refolded.facts.len() == 1
            && refolded.omitted.facts == 0
            && refolded.bundle.facts.contains(&fdig)
    );
    let (main_b, delta_b) = cited_move(&case_b);
    let held_b = target_of(&m_b, t_b);
    assert_eq!(held_b.held.contract.context.bundle, bdig_b);
    assert_eq!(
        action(&m_b.store, &case_b.cas, &held_b, &delta_b, &main_b).unwrap(),
        None
    );
}

#[test]
fn delivered_bundle_missing_and_corrupt_fact_contract() {
    let cited = cited_fact();
    let d_good = Canonical::digest(&cited).unwrap();
    let d_missing: Sha256 = format!("sha256:{}", "00".repeat(32)).parse().unwrap();

    // Missing earlier fact must NOT mask corruption of a later fact (#446).
    let case = Case::new("miss_corrupt");
    let mission = Mission::new("drift_miss_corrupt");
    let target = mission.task("target");
    mission.reporter("reporter", std::slice::from_ref(&cited), true);
    let ctx = ContextCas::open(case.cas.cas().root()).unwrap();
    let d_corrupt = ctx
        .put_bytes(b"this is not a canonical Fact record (#446)")
        .unwrap();
    assert!(d_missing < d_corrupt);
    let mut bundle = mission.fold(target).bundle;
    bundle.facts = BTreeSet::from([d_missing, d_corrupt]);
    let bdig = ctx.put(&bundle).unwrap();
    mission.contract_with_bundle(target, [lease("src/task.rs", LeaseMode::Exclusive)], bdig);
    let (main, delta) = cited_move(&case);
    let err = action(
        &mission.store,
        &case.cas,
        &target_of(&mission, target),
        &delta,
        &main,
    )
    .unwrap_err();
    assert!(err.contains("decode a delivered fact"), "{err}");

    // Missing fact with all present facts valid -> Incomplete + fallback fold cites mission fact.
    let case2 = Case::new("miss_recorded");
    let m2 = Mission::new("drift_miss_recorded");
    let t2 = m2.task("target");
    m2.reporter("reporter", std::slice::from_ref(&cited), true);
    let ctx2 = ContextCas::open(case2.cas.cas().root()).unwrap();
    assert_eq!(ctx2.put(&cited).unwrap(), d_good);
    let mut b2 = m2.fold(t2).bundle;
    b2.facts = BTreeSet::from([d_missing, d_good]);
    let bdig2 = ctx2.put(&b2).unwrap();
    m2.contract_with_bundle(t2, [lease("src/task.rs", LeaseMode::Exclusive)], bdig2);
    let held2 = target_of(&m2, t2);
    match super::delivered_cited(&case2.cas, &held2).unwrap() {
        super::DeliveredBundle::Incomplete { missing } => {
            assert_eq!(missing, BTreeSet::from([d_missing]));
        }
        super::DeliveredBundle::Complete(_) => panic!("missing fact must be recorded"),
    }
    assert_eq!(
        super::cited_by(&m2.store, &case2.cas, &held2)
            .unwrap()
            .get(&d_good),
        Some(&RepoPath::new("docs/cited.md").unwrap())
    );
}
