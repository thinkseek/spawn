#![cfg(test)]

//! `classify`: the exhaustive truth table of one changed path (how the task
//! holds it, whether it touched it, whether the probe found a conflict,
//! whether a fact cites it), run with file and directory leases, then every
//! pair of table rows over two changed paths against the composition rule,
//! then the directory/file collisions that only nesting paths can see.

use std::collections::{BTreeMap, BTreeSet};

use super::samples::{lease, path, paths, sha};
use crate::coord::{
    DriftAction, FileLockLease, LeaseMode, LeasePath, NonEmpty, Replan, RepoPath, Sha256, classify,
};

/// What one changed path asks for, by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Nothing: the move missed the task.
    Nothing,
    /// The facts citing it are stale.
    Refresh,
    /// It overlaps the task and merges cleanly.
    Rebase,
    /// It overlaps the task and conflicts, or is held exclusively.
    Replan,
}

const NO: Option<LeaseMode> = None;
const SH: Option<LeaseMode> = Some(LeaseMode::Shared);
const EX: Option<LeaseMode> = Some(LeaseMode::Exclusive);

/// (strongest lease covering the path, touched, probe conflict, cited) ->
/// verdict: every combination, once.
type Row = (Option<LeaseMode>, bool, bool, bool, Verdict);

const TABLE: [Row; 24] = [
    // Neither held nor touched: only a cited file matters, and a conflict
    // reported on such a path is ignored.
    (NO, false, false, false, Verdict::Nothing),
    (NO, false, false, true, Verdict::Refresh),
    (NO, false, true, false, Verdict::Nothing),
    (NO, false, true, true, Verdict::Refresh),
    // Touched, or held shared: it overlaps, and the probe decides.
    (NO, true, false, false, Verdict::Rebase),
    (NO, true, false, true, Verdict::Rebase),
    (NO, true, true, false, Verdict::Replan),
    (NO, true, true, true, Verdict::Replan),
    (SH, false, false, false, Verdict::Rebase),
    (SH, false, false, true, Verdict::Rebase),
    (SH, false, true, false, Verdict::Replan),
    (SH, false, true, true, Verdict::Replan),
    (SH, true, false, false, Verdict::Rebase),
    (SH, true, false, true, Verdict::Rebase),
    (SH, true, true, false, Verdict::Replan),
    (SH, true, true, true, Verdict::Replan),
    // Held exclusively: always replan.
    (EX, false, false, false, Verdict::Replan),
    (EX, false, false, true, Verdict::Replan),
    (EX, false, true, false, Verdict::Replan),
    (EX, false, true, true, Verdict::Replan),
    (EX, true, false, false, Verdict::Replan),
    (EX, true, false, true, Verdict::Replan),
    (EX, true, true, false, Verdict::Replan),
    (EX, true, true, true, Verdict::Replan),
];

/// The changed paths a row is laid over, each with the directory a
/// directory lease on it names.
const CHANGED: [(&str, &str); 2] = [("src/lib.rs", "src"), ("docs/guide.md", "docs")];

/// One call's inputs.
struct Inputs {
    delta_main: BTreeSet<RepoPath>,
    leases: BTreeSet<FileLockLease>,
    touched: BTreeSet<RepoPath>,
    cited: BTreeMap<Sha256, RepoPath>,
    conflicts: BTreeSet<RepoPath>,
}

impl Inputs {
    /// Leases, touched paths, cited facts and conflicts on paths no move
    /// changes, some sharing a string prefix with a changed path (`src/li`,
    /// `src/lib`): none of it may matter.
    fn unrelated() -> Self {
        Self {
            delta_main: BTreeSet::new(),
            leases: BTreeSet::from([
                lease(LeasePath::File(path("README.md")), LeaseMode::Exclusive),
                lease(LeasePath::File(path("src/lib.r")), LeaseMode::Exclusive),
                lease(LeasePath::Dir(path("src/li")), LeaseMode::Exclusive),
                lease(LeasePath::Dir(path("docs/guide")), LeaseMode::Exclusive),
            ]),
            touched: BTreeSet::from([path("Cargo.toml"), path("src/lib")]),
            cited: BTreeMap::from([(sha("fact README.md"), path("README.md"))]),
            conflicts: BTreeSet::from([path("Cargo.lock")]),
        }
    }

    /// Lays `row` over the changed path `at`, leased (if at all) on the path
    /// itself or on its directory, and returns the path, the digest of the
    /// fact that would cite it, and the row's verdict.
    fn add(&mut self, at: usize, row: Row, dir_lease: bool) -> (RepoPath, Sha256, Verdict) {
        let (held, touched, conflicts, cited, verdict) = row;
        let (file, dir) = CHANGED[at];
        let changed = path(file);
        let fact = sha(&format!("fact {file}"));
        self.delta_main.insert(changed.clone());
        if let Some(mode) = held {
            let leased = if dir_lease {
                LeasePath::Dir(path(dir))
            } else {
                LeasePath::File(changed.clone())
            };
            self.leases.insert(lease(leased, mode));
        }
        if touched {
            self.touched.insert(changed.clone());
        }
        if conflicts {
            self.conflicts.insert(changed.clone());
        }
        if cited {
            self.cited.insert(fact, changed.clone());
        }
        (changed, fact, verdict)
    }

    fn classify(&self) -> Option<DriftAction> {
        classify(
            &self.delta_main,
            &self.leases,
            &self.touched,
            &self.cited,
            &self.conflicts,
        )
    }
}

/// The composition rule: the paths whose verdict overlaps the task decide
/// (`Replan` naming the replanned ones if any, else `Rebase`); only when
/// none overlaps do the cited ones ask for `RefreshFacts`.
fn expected(rows: &[(RepoPath, Sha256, Verdict)]) -> Option<DriftAction> {
    let with = |verdicts: &[Verdict]| -> BTreeSet<RepoPath> {
        rows.iter()
            .filter(|(_, _, verdict)| verdicts.contains(verdict))
            .map(|(changed, _, _)| changed.clone())
            .collect()
    };
    if let Ok(paths) = NonEmpty::new(with(&[Verdict::Rebase, Verdict::Replan])) {
        return Some(match NonEmpty::new(with(&[Verdict::Replan])) {
            Ok(conflicts) => DriftAction::Replan(Replan::new(paths, conflicts).expect("a subset")),
            Err(_) => DriftAction::Rebase { paths },
        });
    }
    let stale: BTreeSet<Sha256> = rows
        .iter()
        .filter(|(_, _, verdict)| *verdict == Verdict::Refresh)
        .map(|(_, fact, _)| *fact)
        .collect();
    NonEmpty::new(stale)
        .ok()
        .map(|stale| DriftAction::RefreshFacts { stale })
}

#[test]
fn one_changed_path_follows_the_truth_table() {
    for dir_lease in [false, true] {
        for row in TABLE {
            let mut inputs = Inputs::unrelated();
            let added = inputs.add(0, row, dir_lease);
            assert_eq!(
                inputs.classify(),
                expected(&[added]),
                "{row:?} dir_lease={dir_lease}"
            );
        }
    }
}

#[test]
fn two_changed_paths_compose_by_the_rule() {
    let mut kinds = BTreeSet::new();
    for dir_leases in [(false, false), (false, true), (true, false), (true, true)] {
        for first in TABLE {
            for second in TABLE {
                let mut inputs = Inputs::unrelated();
                let rows = [
                    inputs.add(0, first, dir_leases.0),
                    inputs.add(1, second, dir_leases.1),
                ];
                let action = inputs.classify();
                if let Some(DriftAction::Replan(replan)) = &action {
                    assert!(replan.conflicts().is_subset(replan.paths()));
                }
                kinds.insert(match &action {
                    None => "none",
                    Some(DriftAction::RefreshFacts { .. }) => "refresh_facts",
                    Some(DriftAction::Rebase { .. }) => "rebase",
                    Some(DriftAction::Replan(_)) => "replan",
                });
                assert_eq!(
                    action,
                    expected(&rows),
                    "{first:?} {second:?} {dir_leases:?}"
                );
            }
        }
    }
    assert_eq!(kinds.len(), 4, "every outcome occurs: {kinds:?}");
}

#[test]
fn the_strongest_covering_lease_decides() {
    let changed = path("src/lib.rs");
    let delta_main = BTreeSet::from([changed.clone()]);
    let nothing = BTreeSet::new();
    let no_facts = BTreeMap::new();
    let held_exclusively = Some(replan(&["src/lib.rs"], &["src/lib.rs"]));
    for held in [
        [
            lease(LeasePath::File(changed.clone()), LeaseMode::Shared),
            lease(LeasePath::Dir(path("src")), LeaseMode::Exclusive),
        ],
        [
            lease(LeasePath::Dir(path("src")), LeaseMode::Shared),
            lease(LeasePath::File(changed.clone()), LeaseMode::Exclusive),
        ],
        [
            lease(LeasePath::File(changed.clone()), LeaseMode::Shared),
            lease(LeasePath::File(changed.clone()), LeaseMode::Exclusive),
        ],
    ] {
        let leases = BTreeSet::from(held);
        let action = classify(&delta_main, &leases, &nothing, &no_facts, &nothing);
        assert_eq!(action, held_exclusively, "{leases:?}");
    }
    let shared = BTreeSet::from([
        lease(LeasePath::File(changed.clone()), LeaseMode::Shared),
        lease(LeasePath::Dir(path("src")), LeaseMode::Shared),
    ]);
    assert_eq!(
        classify(&delta_main, &shared, &nothing, &no_facts, &nothing),
        Some(DriftAction::Rebase {
            paths: paths(&["src/lib.rs"]),
        })
    );
}

#[test]
fn a_move_that_changed_nothing_asks_nothing() {
    let mut inputs = Inputs::unrelated();
    assert_eq!(inputs.classify(), None);
    inputs.add(0, (EX, true, true, true, Verdict::Replan), false);
    inputs.add(1, (SH, true, false, true, Verdict::Rebase), true);
    inputs.delta_main.clear();
    assert_eq!(inputs.classify(), None);
}

fn replan(overlap: &[&str], conflicts: &[&str]) -> DriftAction {
    DriftAction::Replan(Replan::new(paths(overlap), paths(conflicts)).expect("a subset"))
}

fn set(list: &[&str]) -> BTreeSet<RepoPath> {
    list.iter().copied().map(path).collect()
}

#[test]
fn a_directory_file_collision_is_never_dropped() {
    let no_leases = BTreeSet::new();
    let no_facts = BTreeMap::new();
    let run =
        |delta: &[&str], leases: &BTreeSet<FileLockLease>, touched: &[&str], probe: &[&str]| {
            classify(&set(delta), leases, &set(touched), &no_facts, &set(probe))
        };
    // Main adds the file `p` where the task adds `p/x`; the merge reports
    // the collision at `p`, a path the task never touched.
    assert_eq!(
        run(&["p"], &no_leases, &["p/x"], &["p"]),
        Some(replan(&["p"], &["p"]))
    );
    assert_eq!(
        run(&["p"], &no_leases, &["p/x"], &[]),
        Some(DriftAction::Rebase {
            paths: paths(&["p"])
        }),
        "a file over a touched directory overlaps the task even when it merges"
    );
    // Main turns the directory `p` into a file while the task edits `p/x`;
    // the collision is at `p`, the edit at `p/x`, and both are replanned.
    let both = Some(replan(&["p", "p/x"], &["p", "p/x"]));
    assert_eq!(run(&["p", "p/x"], &no_leases, &["p/x"], &["p"]), both);
    assert_eq!(run(&["p", "p/x"], &no_leases, &["p/x"], &["p/x"]), both);
    // A file put above a leased file or directory takes its place.
    for leased in [LeasePath::File(path("p/x")), LeasePath::Dir(path("p/x"))] {
        let below = |mode| BTreeSet::from([lease(leased.clone(), mode)]);
        assert_eq!(
            run(&["p"], &below(LeaseMode::Exclusive), &[], &[]),
            Some(replan(&["p"], &["p"])),
            "{leased:?}"
        );
        assert_eq!(
            run(&["p"], &below(LeaseMode::Shared), &[], &[]),
            Some(DriftAction::Rebase {
                paths: paths(&["p"])
            }),
            "{leased:?}"
        );
    }
    // A file lease holds its own path only: a directory put where the file
    // was changes it, an edit below an unchanged directory `p` does not.
    let file = BTreeSet::from([lease(LeasePath::File(path("p")), LeaseMode::Exclusive)]);
    assert_eq!(
        run(&["p", "p/y"], &file, &[], &[]),
        Some(replan(&["p"], &["p"]))
    );
    assert_eq!(run(&["p/x"], &file, &[], &[]), None);
    // Sharing a string prefix is not nesting.
    let near = BTreeSet::from([lease(LeasePath::Dir(path("px")), LeaseMode::Exclusive)]);
    assert_eq!(run(&["p"], &near, &["p.rs", "px/x"], &["px", "p.rs"]), None);
}
