#!/usr/bin/env python3
"""Tests for scripts/move-check.py: a pure move passes, and each way of
changing code while moving it fails.

    scripts/move-check-test.py

Each case builds a commit in a scratch git repository and runs the check
on it. The repository, and HOME for git, live in one scratch directory
under $TMPDIR, made here and removed at the end; nothing outside it is
written or removed (cc-rules (a): the run refuses a HOME that is not its
own scratch). Needs git, rustfmt and python3.
"""

from __future__ import annotations

import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

CHECK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "move-check.py")
SOURCE = "src/big.rs"

BASE = '''\
//! A big file.

use std::fmt;

/// Joins two names.
fn join(first: &str, second: &str) -> String {
    let joined = format!("{first} and {second}");
    let width = joined.len();
    assert!(width > 0, "never empty");
    joined
}

/// Says hello.
pub fn hello(name: &str) -> String {
    join("hello", name)
}

struct Shown(u32);

impl fmt::Display for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The tests.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_joins() {
        let count = || {
            hello("a").len()
        };
        assert_eq!(count(), 11);
        let text = "two
    lines";
        // A comment kept as it was.
        assert!(text.contains("lines"));
    }
}
'''

MOD_STUB = '''\
/// The tests.
#[cfg(test)]
mod tests;
'''

TESTS_FILE = '''\
use super::*;

#[test]
fn hello_joins() {
    let count = || hello("a").len();
    assert_eq!(count(), 11);
    let text = "two
    lines";
    // A comment kept as it was.
    assert!(text.contains("lines"));
}
'''

JOIN = '''\
/// Joins two names.
fn join(first: &str, second: &str) -> String {
    let joined = format!("{first} and {second}");
    let width = joined.len();
    assert!(width > 0, "never empty");
    joined
}
'''

JOIN_FILE = '''\
//! Joining names.

/// Joins two names.
pub(super) fn join(first: &str, second: &str) -> String {
    let joined = format!("{first} and {second}");
    let width = joined.len();
    assert!(width > 0, "never empty");
    joined
}
'''


SHOWN = '''\
struct Shown(u32);

impl fmt::Display for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
'''

SHOWN_FILE = '''\
use std::fmt;

pub(super) struct Shown(u32);

impl fmt::Display for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
'''

SHOWN_MOVED = BASE.replace(SHOWN + "\n", "").replace("use std::fmt;\n", "use std::fmt;\n\nmod shown;\n")

SLIDE_MIDDLE = '''\
fn middle() -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    write!(text, "{}", 2).unwrap();
    text
}

'''

SLIDE_BASE = '''\
fn first() -> u32 {
    1
}

''' + SLIDE_MIDDLE + '''\
fn last() -> u32 {
    3
}
'''

SLIDE_MIDDLE_FILE = '''\
pub(super) fn middle() -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    write!(text, "{}", 2).unwrap();
    text
}
'''


def moved_tests(source: str) -> str:
    start = source.index("/// The tests.")
    return source[:start] + MOD_STUB


def moved_join(source: str, use_line: str = "use join::join;\n") -> str:
    source = source.replace(JOIN + "\n", "")
    return source.replace("use std::fmt;\n", f"use std::fmt;\n\nmod join;\n{use_line}")


def tree(files: dict[str, str]) -> dict[str, str]:
    return files


# A case may additionally seed files that already exist in the BASE endpoint
# (written into the per-case "another base" commit). Those paths are absent
# from the base..head diff and therefore model pre-existing, unreviewed tree
# files that an added loader may activate (R6 P1-3 force-parent activation).
# The seventh tuple element is the source file handed to the verifier
# (default ``src/big.rs``); R7 P1-2 cases anchor a custom ``[lib] path``.
CASES: list[tuple[str, int, dict[str, str], str, str, dict[str, str], str]] = []


def case(
    name: str,
    expect: int,
    files: dict[str, str],
    says: str = "",
    base: str = BASE,
    base_files: dict[str, str] | None = None,
    source: str = SOURCE,
) -> None:
    CASES.append((name, expect, files, says, base, base_files or {}, source))


# Passes.
case("a module's body moved to its own file, as rustfmt lays it out", 0,
     {SOURCE: moved_tests(BASE), "src/big/tests.rs": TESTS_FILE})
case("an item moved to a new file with pub(super) and a use", 0,
     {SOURCE: moved_join(BASE), "src/big/join.rs": JOIN_FILE})
case("both at once", 0,
     {SOURCE: moved_join(moved_tests(BASE)), "src/big/tests.rs": TESTS_FILE, "src/big/join.rs": JOIN_FILE})
case("a glob re-export passes but is flagged", 0,
     {SOURCE: moved_join(BASE, "use join::*;\n"), "src/big/join.rs": JOIN_FILE}, "glob import added")

case("a re-export rustfmt wraps over lines, one under #[cfg(test)]", 0,
     {SOURCE: moved_join(BASE, "#[cfg(test)]\nuse join::{\n    join,\n};\n"), "src/big/join.rs": JOIN_FILE})
case("an import the source no longer needs, removed and flagged", 0,
     {SOURCE: moved_join(SHOWN_MOVED, "use join::join;\n").replace("use std::fmt;\n", ""),
      "src/big/join.rs": JOIN_FILE, "src/big/shown.rs": SHOWN_FILE}, "import removed: use std")
case("a run diffed as the previous item's } plus the item", 0,
     {SOURCE: SLIDE_BASE.replace(SLIDE_MIDDLE, "mod middle;\n"), "src/big/middle.rs": SLIDE_MIDDLE_FILE}, "", SLIDE_BASE)

case("an #[allow] on an added use passes, flagged", 0,
     {SOURCE: moved_join(BASE, "#[allow(warnings)]\nuse join::join;\n"), "src/big/join.rs": JOIN_FILE},
     "attribute other than #[cfg(test)] added: #[allow(warnings)]")
case("a #[cfg] on a new file's use passes, flagged", 0,
     {SOURCE: moved_join(BASE), "src/big/join.rs": JOIN_FILE.replace("//! Joining names.\n", "//! Joining names.\n\n#[cfg(any())]\nuse std::fmt;\n")},
     "attribute other than #[cfg(test)] added: #[cfg(any())]")

# Fails: what M1 asks to be shown.
case("two moved lines swapped", 1,
     {SOURCE: moved_join(BASE), "src/big/join.rs": JOIN_FILE.replace(
         '    let joined = format!("{first} and {second}");\n    let width = joined.len();\n',
         '    let width = joined.len();\n    let joined = format!("{first} and {second}");\n')})
case("one word changed on a widened line", 1,
     {SOURCE: moved_join(BASE), "src/big/join.rs": JOIN_FILE.replace("second: &str)", "other: &str)")})

# Fails: other changes.
case("two lines swapped in a moved module body", 1,
     {SOURCE: moved_tests(BASE), "src/big/tests.rs": TESTS_FILE.replace(
         "    let count = || hello(\"a\").len();\n    assert_eq!(count(), 11);\n",
         "    assert_eq!(count(), 11);\n    let count = || hello(\"a\").len();\n")}, "")
case("a string literal's inner indentation changed", 1,
     {SOURCE: moved_tests(BASE), "src/big/tests.rs": TESTS_FILE.replace("\n    lines\"", "\nlines\"")})
case("a comment changed", 1,
     {SOURCE: moved_tests(BASE), "src/big/tests.rs": TESTS_FILE.replace("kept as it was", "kept as is")})
case("a line added to a new file", 1,
     {SOURCE: moved_join(BASE), "src/big/join.rs": JOIN_FILE + "\nconst EXTRA: u32 = 1;\n"}, "not moved from")
case("a removed line found nowhere", 1,
     {SOURCE: BASE.replace('    join("hello", name)\n', '    join("hi", name)\n')})
case("a line added to the source that is not mod/use", 1,
     {SOURCE: moved_join(BASE).replace("use join::join;\n", "use join::join;\nconst EXTRA: u32 = 1;\n"),
      "src/big/join.rs": JOIN_FILE}, "added what is not")
case("an attribute added above no mod/use", 1,
     {SOURCE: moved_join(BASE).replace("struct Shown", "#[derive(Debug)]\nstruct Shown"),
      "src/big/join.rs": JOIN_FILE}, "")
case("another file changed", 1,
     {SOURCE: moved_join(BASE), "src/big/join.rs": JOIN_FILE, "src/other.rs": "fn other() {}\n// changed\n"},
     "only")
case("a moved item kept a copy in the source", 1,
     {SOURCE: BASE.replace("use std::fmt;\n", "use std::fmt;\n\nmod join;\n"), "src/big/join.rs": JOIN_FILE},
     "not moved from")
case("an item moved twice", 1,
     {SOURCE: moved_join(BASE), "src/big/join.rs": JOIN_FILE,
      "src/big/again.rs": JOIN_FILE.replace("//! Joining names.\n\n", "")}, "")
case("a visibility other than pub(super)/pub(crate)", 1,
     {SOURCE: moved_join(BASE), "src/big/join.rs": JOIN_FILE.replace("pub(super) fn", "pub fn")})
case("an inline module renamed", 1,
     {SOURCE: BASE.replace("/// The tests.\n#[cfg(test)]\nmod tests {", "/// The tests.\n#[cfg(test)]\nmod testz {")
      .replace("mod testz {", "mod testz {", 1)}, "")
case("a use inside a moved fn's body dropped", 1,
     {SOURCE: SLIDE_BASE.replace(SLIDE_MIDDLE, ""),
      "src/big/middle.rs": SLIDE_MIDDLE_FILE.replace("    use std::fmt::Write as _;\n", "")}, "", SLIDE_BASE)
case("the module stub left out", 1,
     {SOURCE: moved_tests(BASE).replace(MOD_STUB, ""), "src/big/tests.rs": TESTS_FILE})

# ---------------------------------------------------------------------------
# Codex High R5 regression cases (R6 commit): P1-5 cfg route-subset gates,
# P1-7 one file compiled under two distinct mod routes, and P1-9
# source-relative include macros hidden inside opaque macro arguments.
# These drive the real move-check.py launcher + compiled spawn-check binary
# through scratch git repositories, mirroring the standalone spawn-gate
# repository's r5_* integration tests with the harness's src/big.rs
# layout (a pathless `mod r5cfg;` in src/big.rs resolves to src/big/r5cfg.rs,
# while `#[path = "..."]` joins against src/).
# ---------------------------------------------------------------------------

R5_CFG_ITEM_UNIX = '#[cfg(unix)]\nfn r5_cfg_item() -> u32 { 1 }\n'
R5_DUAL_ITEM = 'fn r5_dual_item() -> u32 { 9 }\n'
R5_INC_ITEM = 'fn r5_nested_inc() { wrapper!(include_bytes!("policy.bin")); }\n'
R5_INC_SAME_ITEM = 'fn r5_inc_same() { wrapper!(include_bytes!("policy.bin")); }\n'

case("r5_p1_7: one added file under two explicit #[path] routes fails", 1,
     {SOURCE: '#[path = "r5dual.rs"]\nmod r5dual_a;\n\n'
               '#[path = "r5dual.rs"]\nmod r5dual_b;\n',
      "src/r5dual.rs": R5_DUAL_ITEM},
     "distinct mod declaration routes", R5_DUAL_ITEM)

case("r5_p1_7: a single explicit route to the moved file passes", 0,
     {SOURCE: '#[path = "r5dual.rs"]\nmod r5dual_a;\n',
      "src/r5dual.rs": R5_DUAL_ITEM},
     "", R5_DUAL_ITEM)

case("r5_p1_5: #[cfg(unix)] item under a #[cfg(windows)] edge has no live route", 1,
     {SOURCE: '#[cfg(windows)]\nmod r5cfg;\n',
      "src/big/r5cfg.rs": R5_CFG_ITEM_UNIX},
     "no live module route", R5_CFG_ITEM_UNIX)

case("r5_p1_5: #[cfg(unix)] item under a matching #[cfg(unix)] edge passes", 0,
     {SOURCE: '#[cfg(unix)]\nmod r5cfg;\n',
      "src/big/r5cfg.rs": R5_CFG_ITEM_UNIX},
     "", R5_CFG_ITEM_UNIX)

case("r5_p1_9: opaque macro arg with include_bytes! across parent dirs fails", 1,
     {SOURCE: '#[path = "r5inc/load.rs"]\nmod r5inc_load;\n',
      "src/r5inc/load.rs": R5_INC_ITEM},
     "source-relative `include_bytes!`", R5_INC_ITEM)

case("r5_p1_9: nested include whose parent directory does not shift passes", 0,
     {SOURCE: '#[path = "r5inc_load.rs"]\nmod r5inc_load;\n',
      "src/r5inc_load.rs": R5_INC_SAME_ITEM},
     "", R5_INC_SAME_ITEM)

# ---------------------------------------------------------------------------
# Codex High R6 regression cases (R7 round), driven through the real
# move-check.py launcher + compiled spawn-check binary in scratch git repos.
# The harness source anchor is src/big.rs: a pathless `mod x;` resolves via
# the stem rule to src/big/x.rs, while an explicit `#[path = "..."]` joins
# against the declaring file's parent (src/). These mirror the r6_*
# integration tests in the standalone thinkseek/spawn-gate repository.
# ---------------------------------------------------------------------------

R6_P13_ITEM = 'fn r6_p1_3_moved() -> u32 {\n    13\n}\n'
R6_P13_HEAD = '#[path = "nodes/a.rs"]\nmod r6p13_a;\n'
R6_P13_A = R6_P13_ITEM + '\nmod r6p13_helper;\n'
R6_P13_HELPER_PREEXISTING = 'pub fn r6p13_existing_helper() -> u32 { 4 }\n'
R6_P13_HELPER_REVIEWED = 'pub fn r6_p1_3_helper() -> u32 {\n    7\n}\n'

# R6 P1-3 (exact Codex fixture): the added nodes/a.rs is loaded through an
# explicit #[path], so its pathless `mod r6p13_helper;` resolves with
# force_parent=true to src/nodes/r6p13_helper.rs. That helper is a PRE-EXISTING
# file (seeded in the base commit via base_files, unchanged at head), so the
# activation gate must fail closed naming it and the parent-directory rule.
case("r6_p1_3: explicit #[path] loader activates a pre-existing force-parent helper", 1,
     {SOURCE: R6_P13_HEAD,
      "src/nodes/a.rs": R6_P13_A},
     "activates pre-existing unreviewed file",
     R6_P13_ITEM,
     {"src/nodes/r6p13_helper.rs": R6_P13_HELPER_PREEXISTING})

# R6 P1-3 control: the same wiring where the helper is itself an added file
# under review (its item moved from the base alongside the root item) is a
# pure move and passes with two moved items.
case("r6_p1_3: force-parent wiring to a reviewed added helper passes", 0,
     {SOURCE: R6_P13_HEAD,
      "src/nodes/a.rs": R6_P13_A,
      "src/nodes/r6p13_helper.rs": R6_P13_HELPER_REVIEWED},
     "",
     R6_P13_ITEM + "\n" + R6_P13_HELPER_REVIEWED)

R6_P14_ITEM = '#[cfg(unix)]\nfn r6_cfg_attr_item() -> u32 { 1 }\n'

# R6 P1-4: #[cfg_attr(unix, cfg(windows))] composes a contradictory cfg layer
# on the route. The opaque atom is not a subset of the moved item's {unix}
# set -> hard cfg-route violation (exit 1), not an advisory.
case("r6_p1_4: cfg_attr wrapping a contradictory nested cfg blocks the move", 1,
     {SOURCE: '#[cfg_attr(unix, cfg(windows))]\n'
               '#[path = "r6cfgattr.rs"]\nmod r6cfgattr;\n',
      "src/r6cfgattr.rs": R6_P14_ITEM},
     "cfg_attr(unix,cfg(windows))",
     R6_P14_ITEM)

# R6 P1-4 control (Rust-level only): a cfg_attr applying an ordinary payload
# (`#[cfg_attr(test, allow(dead_code))]`, no nested cfg) contributes zero cfg
# atoms; the move_check unit test `r6_p1_4_cfg_attr_ordinary_payloads_yield_no_atoms`
# and the static_checks control pin that. End-to-end, an UNCONDITIONAL item
# behind any cfg_attr edge is still conservatively rejected by the separate R4
# unconditional-reachability gate (which keys on has_cfg_attr), so that shape
# is not asserted as a pass here; the contradictory nested-cfg case above is
# the P1-4 end-to-end contract.

R6_P15_ITEM = 'fn r6_p1_5_item() -> u32 { 5 }\n'
R6_P15_DUAL_HEAD = (
    '#[cfg(unix)]\nmod r6p15;\n\n'
    '#[cfg(all(unix, target_pointer_width = "64"))]\nmod r6p15;\n'
)

# R6 P1-5: two declaration sites of the same mod name with distinct cfg
# predicates must keep distinct route identity and trip the duplicate-route
# violation (the pathless stem layout puts the target at src/big/r6p15.rs).
case("r6_p1_5: dual cfg declaration sites create two distinct routes", 1,
     {SOURCE: R6_P15_DUAL_HEAD,
      "src/big/r6p15.rs": R6_P15_ITEM},
     "2 distinct mod declaration routes",
     R6_P15_ITEM)

R6_P16_BASE = r"""macro_rules! r6p16_m1 {
    () => { 1 };
}

macro_rules! r6p16_m2 {
    () => { 2 };
}

fn r6p16_use_m1() -> u32 {
    r6p16_m1!();
    r6p16_m2!();
    3
}
"""
R6_P16_HEAD = "mod r6p16_outer;\n"
R6_P16_CHILD = r"""macro_rules! r6p16_m2 {
    () => { 2 };
}

fn r6p16_use_m1() -> u32 {
    r6p16_m1!();
    r6p16_m2!();
    3
}
"""
R6_P16_OUTER_PASS = r"""macro_rules! r6p16_m1 {
    () => { 1 };
}

mod r6p16_child;
"""
R6_P16_OUTER_FAIL = r"""mod r6p16_child;

macro_rules! r6p16_m1 {
    () => { 1 };
}
"""

# R6 P1-6 PASS: m1 precedes the `mod r6p16_child;` edge in outer.rs, so the
# cumulative added macro rank is 1 and root+cum+cand equals every base rank.
case("r6_p1_6: cumulative macro rank chain passes when the intermediate macro precedes the edge",
     0,
     {SOURCE: R6_P16_HEAD,
      "src/big/r6p16_outer.rs": R6_P16_OUTER_PASS,
      "src/big/r6p16_outer/r6p16_child.rs": R6_P16_CHILD},
     "",
     R6_P16_BASE)

# R6 P1-6 FAIL: the child edge precedes m1, so cum=0 and m2/use_m1 break the
# rank equation; exactly the two chain violations are emitted.
case("r6_p1_6: child edge before the intermediate macro breaks the cumulative rank chain", 1,
     {SOURCE: R6_P16_HEAD,
      "src/big/r6p16_outer.rs": R6_P16_OUTER_FAIL,
      "src/big/r6p16_outer/r6p16_child.rs": R6_P16_CHILD},
     "macro-scope chain across intermediate modules",
     R6_P16_BASE)

R6_P17_ITEM = 'fn r6_raw_inc() { r#include_str!("data.txt"); }\n'

# R6 P1-7: the raw-identifier spelling r#include_str! renders as
# `r#include_str`; the family mapper strips r# and the source-relative
# include shift gate fires across src/ -> src/r6inc.
case("r6_p1_7: raw-identifier r#include_str! across parent dirs is caught", 1,
     {SOURCE: '#[path = "r6inc/load.rs"]\nmod r6inc_load;\n',
      "src/r6inc/load.rs": R6_P17_ITEM},
     "source-relative `include_str!`",
     R6_P17_ITEM)

# ---------------------------------------------------------------------------
# Codex High R7 regression cases (R8 round), driven through the real
# move-check.py launcher + compiled spawn-check binary in scratch git repos.
# These mirror the r7_* integration tests in
# standalone thinkseek/spawn-gate repository and the r7 unit tests.
# ---------------------------------------------------------------------------

# R7 P1-2: a repository-root package declares `[lib] path = "misc/lib.rs"`.
# The old repo-global root scan classified `misc/tests/demo.rs` as an
# integration-test target (the `tests` segment without a preceding `src`);
# the nearest-owning-package grammar treats the whole `misc/tests/` tree as
# ordinary modules reached via `misc/tests.rs`. The move therefore passes
# end-to-end through the custom lib anchor (per-case `source`).
R7_P12_ITEM = "fn r7_p1_2_moved() -> u32 { 42 }\n"
R7_P12_MANIFEST = (
    "[package]\nname = \"misc-demo\"\nversion = \"0.1.0\"\n\n"
    "[lib]\npath = \"misc/lib.rs\"\n"
)
case("r7_p1_2: custom [lib] path makes misc/tests subtree ordinary modules and passes",
     0,
     {"misc/lib.rs": "mod tests;\n",
      "misc/tests.rs": "mod demo;\n",
      "misc/tests/demo.rs": R7_P12_ITEM},
     "",
     "mod tests;\n\n" + R7_P12_ITEM,
     # The manifest pre-exists at the base endpoint (unchanged by the move
     # diff, so the launcher's changed-path allowlist accepts the case); the
     # CLI still loads it from the head tree and applies the package grammar.
     {"Cargo.toml": R7_P12_MANIFEST},
     "misc/lib.rs")

# R7 P1-4: TWO head declarations load the SAME header-only added router via
# explicit #[path]; the router only declares `mod r7p14_body;` and carries no
# moved body, so the old consumed-paths-only duplicate check missed it. The
# live-file route scan now fails anchoring on router.rs. The single-route
# control with the same wiring passes.
R7_P14_ITEM = "fn r7_p1_4_body() -> u32 { 9 }\n"
R7_P14_ROUTER = "mod r7p14_body;\n"
R7_P14_DUAL_HEAD = (
    '#[path = "router.rs"]\nmod r7p14_left;\n\n'
    '#[path = "router.rs"]\nmod r7p14_right;\n'
)
R7_P14_SINGLE_HEAD = '#[path = "router.rs"]\nmod r7p14_left;\n'
R7_P14_FILES = {
    SOURCE: R7_P14_DUAL_HEAD,
    "src/router.rs": R7_P14_ROUTER,
    "src/r7p14_body.rs": R7_P14_ITEM,
}
case("r7_p1_4: header-only router reached by two #[path] routes fails", 1,
     R7_P14_FILES,
     "2 distinct mod declaration routes",
     R7_P14_ITEM)
case("r7_p1_4: single route through the same header router passes", 0,
     {**R7_P14_FILES, SOURCE: R7_P14_SINGLE_HEAD},
     "",
     R7_P14_ITEM)

# R7 P1-5: `macro_rules! r7p15_m` moves into the intermediate added
# outer.rs; `fn r7_p1_5_f` moves ALONE (no co-moved macro in its group) into
# outer/r7p15_child.rs. Base ranks: f base_rank=1, base_retained_rank=0.
# PASS order (m before `mod child;`) gives cum offset 1 and equation
# 0+1+0==1; FAIL order (child edge before m) gives offset 0 and the chain
# equation violation. This exercises the corrected !has_co_moved_rules
# retained-rank branch through the real CLI.
R7_P15_BASE = r"""macro_rules! r7p15_m {
    () => { 1 };
}

fn r7_p1_5_f() -> u32 {
    r7p15_m!();
    2
}
"""
R7_P15_HEAD = "mod r7p15_outer;\n"
R7_P15_CHILD = r"""fn r7_p1_5_f() -> u32 {
    r7p15_m!();
    2
}
"""
R7_P15_OUTER_PASS = r"""macro_rules! r7p15_m {
    () => { 1 };
}

mod r7p15_child;
"""
R7_P15_OUTER_FAIL = r"""mod r7p15_child;

macro_rules! r7p15_m {
    () => { 1 };
}
"""
case("r7_p1_5: no-co-moved child after intermediate macro passes via retained rank + equation",
     0,
     {SOURCE: R7_P15_HEAD,
      "src/big/r7p15_outer.rs": R7_P15_OUTER_PASS,
      "src/big/r7p15_outer/r7p15_child.rs": R7_P15_CHILD},
     "",
     R7_P15_BASE)
case("r7_p1_5: child edge before the co-moved intermediate macro fails the chain equation",
     1,
     {SOURCE: R7_P15_HEAD,
      "src/big/r7p15_outer.rs": R7_P15_OUTER_FAIL,
      "src/big/r7p15_outer/r7p15_child.rs": R7_P15_CHILD},
     "macro-scope chain across intermediate modules",
     R7_P15_BASE)

# R7 P2-1: provably-false `#[cfg(any())]` / `#[cfg(all(unix, any()))]` mod
# decls name a PRE-EXISTING unreviewed tree file (seeded via base_files) that
# is never compiled; the activation scans must skip them and the move passes.
# A live `#[cfg(unix)]` edge to the same pre-existing file still fails the
# activation gate and names the declaration.
R7_P21_MOVED = "fn r7_p2_1_moved() -> u32 { 1 }\n"
R7_P21_DEAD_FILE = "fn r7_p2_1_dead() -> u32 { 2 }\n"
R7_P21_LIVE_FILE = R7_P21_MOVED
case("r7_p2_1: #[cfg(any())] dead mod to a pre-existing file is skipped and passes",
     0,
     {SOURCE: "mod r7p21_live;\n\n#[cfg(any())]\nmod r7p21_dead;\n",
      "src/big/r7p21_live.rs": R7_P21_LIVE_FILE},
     "",
     R7_P21_MOVED,
     {"src/big/r7p21_dead.rs": R7_P21_DEAD_FILE})
case("r7_p2_1: #[cfg(all(unix, any()))] compound dead mod is provably false and skipped",
     0,
     {SOURCE: "mod r7p21_live;\n\n#[cfg(all(unix, any()))]\nmod r7p21_dead;\n",
      "src/big/r7p21_live.rs": R7_P21_LIVE_FILE},
     "",
     R7_P21_MOVED,
     {"src/big/r7p21_dead.rs": R7_P21_DEAD_FILE})
case("r7_p2_1: a live #[cfg(unix)] edge to the pre-existing file still activates and fails",
     1,
     {SOURCE: "mod r7p21_live;\n\n#[cfg(unix)]\nmod r7p21_dead;\n",
      "src/big/r7p21_live.rs": R7_P21_LIVE_FILE},
     "activates pre-existing unreviewed file",
     R7_P21_MOVED,
     {"src/big/r7p21_dead.rs": R7_P21_DEAD_FILE})

# ---------------------------------------------------------------------------
# Codex High R9 regression cases (R9 round), driven through the real
# move-check.py launcher + compiled spawn-check binary in scratch git repos.
# These mirror the r9_* unit/integration tests in move_check.rs and
# tests/static_checks.rs and the trusted-launcher Rust unit tests.
# ---------------------------------------------------------------------------

# R9 P1-2: a repository-root package with an explicit `[lib] path =
# "src/entry.rs"` makes the conventional `src/lib.rs` an ORDINARY module
# (loaded via `mod lib;` from entry.rs), not a Cargo target root. A
# `mod moved;` inside `src/lib.rs` must therefore resolve through the stem
# directory `src/lib/moved.rs`; the old unconditional `src/lib.rs` auto-root
# used the parent-dir rule and looked for `src/moved.rs`, so the move failed.
R9_P12_MANIFEST = (
    "[package]\n"
    'name = "r9p12-demo"\n'
    'version = "0.1.0"\n'
    'edition = "2021"\n'
    "\n"
    "[lib]\n"
    'path = "src/entry.rs"\n'
)
R9_P12_ENTRY = "mod lib;\n"
R9_P12_CHILD = "pub fn r9_p1_2_child() -> u32 { 3 }\n"
R9_P12_LIB_BASE = "mod child;\n\nfn r9_p1_2_moved() -> u32 { 7 }\n"
R9_P12_LIB_HEAD = "mod child;\n\nmod moved;\n"
R9_P12_MOVED = "fn r9_p1_2_moved() -> u32 { 7 }\n"
case("r9_p1_2: explicit [lib] path demotes default src/lib.rs to a stem module and passes",
     0,
     {"src/lib.rs": R9_P12_LIB_HEAD,
      "src/lib/moved.rs": R9_P12_MOVED},
     "",
     R9_P12_LIB_BASE,
     {"Cargo.toml": R9_P12_MANIFEST,
      "src/entry.rs": R9_P12_ENTRY,
      "src/lib/child.rs": R9_P12_CHILD},
     "src/lib.rs")

# R9 P1-3: a three-level nested cfg_attr chain on the moved item emits exactly
# ONE fully-wrapped atom. A destination edge carrying only the INNER wrapper
# has an atom set that is not a superset of the item's full-chain atom -> the
# cfg-route gate rejects (the old extend() leaked the standalone inner atom and
# wrongly accepted the over-gated move).
R9_P13_CHAIN_ITEM = (
    '#[cfg_attr(feature = "outer", cfg_attr(feature = "inner", '
    'cfg(feature = "enabled")))]\n'
    "fn r9_p1_3_chain_item() -> u32 { 1 }\n"
)
R9_P13_INNER_EDGE_HEAD = (
    '#[cfg_attr(feature = "inner", cfg(feature = "enabled"))]\n'
    "mod r9p13;\n"
)
R9_P13_FULL_EDGE_HEAD = (
    '#[cfg_attr(feature = "outer", cfg_attr(feature = "inner", '
    'cfg(feature = "enabled")))]\n'
    "mod r9p13;\n"
)
case("r9_p1_3: full nested cfg_attr chain item vs inner-only edge is rejected",
     1,
     {SOURCE: R9_P13_INNER_EDGE_HEAD,
      "src/big/r9p13.rs": R9_P13_CHAIN_ITEM},
     # The gate renders the observed route sets with `{:?}` (Debug), so the
     # quoted `feature = "inner"` atom appears with backslash-escaped quotes.
     r'cfg_attr(feature = \"inner\",cfg(feature = \"enabled\"))',
     R9_P13_CHAIN_ITEM)
# Accept control: the destination edge carries the SAME full chain as the
# moved item, so the route atom set equals the item atom set and the move is a
# pure move.
case("r9_p1_3: matching full nested cfg_attr chain on the edge passes",
     0,
     {SOURCE: R9_P13_FULL_EDGE_HEAD,
      "src/big/r9p13.rs": R9_P13_CHAIN_ITEM},
     "",
     R9_P13_CHAIN_ITEM)

# R9 P1-4: two PRE-EXISTING unchanged `#[path = "shared.rs"]` routes share a
# pre-existing `src/shared.rs` (seeded in the alternate base). Moving an
# unrelated function into a new singly-wired `src/big/r9p14_helper.rs` must
# pass: the duplicate-route gate is scoped to ADDED files. Note the explicit
# `#[path]` from `src/big.rs` resolves against the declaring file's parent
# directory (`src/shared.rs`).
R9_P14_MOVED = "fn r9_p1_4_moved() -> u32 { 4 }\n"
R9_P14_SHARED = "pub fn r9p14_shared() -> u32 { 1 }\n"
R9_P14_DUAL_BASE = (
    '#[path = "shared.rs"]\n'
    "mod r9p14_left;\n\n"
    '#[path = "shared.rs"]\n'
    "mod r9p14_right;\n\n"
    + R9_P14_MOVED
)
R9_P14_DUAL_HEAD = (
    '#[path = "shared.rs"]\n'
    "mod r9p14_left;\n\n"
    '#[path = "shared.rs"]\n'
    "mod r9p14_right;\n\n"
    "mod r9p14_helper;\n"
)
case("r9_p1_4: pre-existing dual routes to unchanged shared.rs do not block unrelated move",
     0,
     {SOURCE: R9_P14_DUAL_HEAD,
      "src/big/r9p14_helper.rs": R9_P14_MOVED},
     "",
     R9_P14_DUAL_BASE,
     {"src/shared.rs": R9_P14_SHARED})
# Reject control: a NEW third route `#[path = "shared.rs"] mod r9p14_extra;`
# activates the pre-existing unreviewed shared.rs via the activation gate.
R9_P14_TRIPLE_HEAD = (
    '#[path = "shared.rs"]\n'
    "mod r9p14_left;\n\n"
    '#[path = "shared.rs"]\n'
    "mod r9p14_right;\n\n"
    '#[path = "shared.rs"]\n'
    "mod r9p14_extra;\n\n"
    "mod r9p14_helper;\n"
)
case("r9_p1_4: a new extra route activating pre-existing shared.rs is rejected",
     1,
     {SOURCE: R9_P14_TRIPLE_HEAD,
      "src/big/r9p14_helper.rs": R9_P14_MOVED},
     "activates pre-existing unreviewed file",
     R9_P14_DUAL_BASE,
     {"src/shared.rs": R9_P14_SHARED})

# R9 P1-5: two token-identical `macro_rules! r9p15_m` definitions followed by
# `fn r9_p1_5_f`. The first macro stays in `src/big.rs`; the second moves into
# `src/big/r9p15_outer.rs` before `mod r9p15_child;`; the fn moves into
# `src/big/r9p15_outer/r9p15_child.rs`. Exact 1:1 multiplicity gives the
# `1 + 1 + 0 = 2` rank chain and the move is accepted (the old token-set
# collapse counted both identical macros as retained and rejected it).
R9_P15_BASE = r"""macro_rules! r9p15_m {
    () => { 1 };
}

macro_rules! r9p15_m {
    () => { 1 };
}

fn r9_p1_5_f() -> u32 {
    r9p15_m!();
    2
}
"""
R9_P15_HEAD = r"""macro_rules! r9p15_m {
    () => { 1 };
}

mod r9p15_outer;
"""
R9_P15_OUTER = r"""macro_rules! r9p15_m {
    () => { 1 };
}

mod r9p15_child;
"""
R9_P15_CHILD = r"""fn r9_p1_5_f() -> u32 {
    r9p15_m!();
    2
}
"""
case("r9_p1_5: duplicate identical macros preserve multiset ranks and the 1+1+0=2 chain passes",
     0,
     {SOURCE: R9_P15_HEAD,
      "src/big/r9p15_outer.rs": R9_P15_OUTER,
      "src/big/r9p15_outer/r9p15_child.rs": R9_P15_CHILD},
     "",
     R9_P15_BASE)


def run(argv: list[str], cwd: str, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True, check=False)


def run_r15_raw_mod_symlink_probe(scratch: str, env: dict[str, str]) -> tuple[bool, str]:
    """Codex High R15 F5 CLI regression.

    An unchanged ``120000`` symlink ``src/type.rs -> type_real.rs`` exists in
    both endpoints; the head adds ``mod r#type;`` (raw identifier whose
    filesystem name is ``type``) alongside a genuine function move. The
    checker must resolve the raw module to ``src/type.rs`` and reject the
    activation through the non-regular symlink entry, naming both the path and
    git mode ``120000`` with exit 1.
    """
    repo = os.path.join(scratch, "r15-raw-type-repo")
    src_dir = os.path.join(repo, "src")
    os.makedirs(src_dir, exist_ok=True)
    with open(os.path.join(src_dir, "lib.rs"), "w") as out:
        out.write(
            "fn r15_raw_type_keep() -> u32 { 7 }\n\n"
            "fn r15_raw_type_moved() -> u32 { 42 }\n"
        )
    with open(os.path.join(src_dir, "type_real.rs"), "w") as out:
        out.write("pub fn r15_type_real() -> u32 { 9 }\n")
    os.symlink("type_real.rs", os.path.join(src_dir, "type.rs"))
    run(["git", "init", "-q", "-b", "main"], repo, env)
    run(["git", "add", "-A"], repo, env)
    run(["git", "commit", "-q", "-m", "r15 base"], repo, env)
    start = run(["git", "rev-parse", "HEAD"], repo, env).stdout.strip()

    with open(os.path.join(src_dir, "lib.rs"), "w") as out:
        out.write(
            "mod moved;\n"
            "mod r#type;\n\n"
            "fn r15_raw_type_keep() -> u32 { 7 }\n"
        )
    with open(os.path.join(src_dir, "moved.rs"), "w") as out:
        out.write("fn r15_raw_type_moved() -> u32 { 42 }\n")
    run(["git", "add", "-A"], repo, env)
    run(["git", "commit", "-q", "-m", "r15 head"], repo, env)

    done = run(
        [sys.executable, "-I", CHECK, "-C", repo, start, "HEAD", "src/lib.rs"],
        repo,
        env,
    )
    output = done.stdout + done.stderr
    ok = (
        done.returncode == 1
        and "src/type.rs" in output
        and "120000" in output
    )
    return ok, output


def run_resolver_trust_boundary_tests(scratch: str, base_env: dict[str, str]) -> int:
    """Focused Codex R1 P1-3/P1-4 launcher regressions."""
    failed = 0

    def record(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'ok' if ok else 'FAILED'}: resolver-boundary: {name}")
        if not ok and detail:
            print("    " + detail.strip().replace("\n", "\n    "))

    candidate = os.path.join(scratch, "resolver-candidate")
    decoys = os.path.join(candidate, "bin")
    trusted = os.path.join(scratch, "resolver-trusted")
    fake_root = Path(scratch) / "resolver-fetch-root"
    os.makedirs(decoys)
    os.makedirs(trusted)
    fetcher_dir = fake_root / "scripts" / "rsi"
    fetcher_dir.mkdir(parents=True)

    decoy_marker = os.path.join(scratch, "candidate-decoy-ran")
    for helper in ("python3", "sha256sum", "curl", "gh", "sh"):
        helper_path = os.path.join(decoys, helper)
        with open(helper_path, "w") as out:
            out.write(f"#!/bin/sh\nprintf '%s\\n' '{helper}' >'{decoy_marker}'\nexit 99\n")
        os.chmod(helper_path, 0o755)

    analyzer = os.path.join(trusted, "spawn-check")
    path_log = os.path.join(scratch, "fetcher-path")
    with open(analyzer, "w") as out:
        out.write("#!/bin/sh\nexit 0\n")
    os.chmod(analyzer, 0o755)
    fetcher = fetcher_dir / "gate-fetch.sh"
    with open(fetcher, "w") as out:
        out.write(
            "#!/bin/sh\n"
            "printf '%s' \"$PATH\" >\"$FETCH_PATH_LOG\"\n"
            "printf '%s\\n' \"$FETCH_ANALYZER\"\n"
        )
    os.chmod(fetcher, 0o755)

    spec = importlib.util.spec_from_file_location("move_check_launcher", CHECK)
    assert spec is not None and spec.loader is not None
    launcher = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(launcher)
    saved_environ = os.environ.copy()
    saved_root = launcher.script_repo_root
    try:
        os.environ["PATH"] = os.pathsep.join((decoys, "/usr/bin", "/bin"))
        os.environ.pop("SPAWN_CHECK_BIN", None)
        os.environ.pop("SPAWN_MOVE_CHECK_BIN", None)
        os.environ["FETCH_PATH_LOG"] = path_log
        os.environ["FETCH_ANALYZER"] = analyzer
        launcher.script_repo_root = lambda: fake_root
        resolved = launcher.fetch_analyzer(candidate)
        child_path = Path(path_log).read_text()
        record(
            "candidate helper decoys are excluded from the fetcher PATH",
            resolved == [analyzer]
            and decoys not in child_path.split(os.pathsep)
            and "/usr/bin" in child_path.split(os.pathsep)
            and not os.path.exists(decoy_marker),
            f"resolved={resolved!r}, child PATH={child_path!r}",
        )
    except Exception as exc:
        record("candidate helper decoys are excluded from the fetcher PATH", False, repr(exc))
    finally:
        launcher.script_repo_root = saved_root
        os.environ.clear()
        os.environ.update(saved_environ)

    # Both names exist. Only the path carrying the literal trailing space may
    # run; the previous stdout.strip() silently selected the other executable.
    trailing_analyzer = os.path.join(trusted, "analyzer ")
    plain_analyzer = os.path.join(trusted, "analyzer")
    for path, label in ((trailing_analyzer, "trailing"), (plain_analyzer, "plain")):
        with open(path, "w") as out:
            out.write(f"#!/bin/sh\nprintf '%s\\n' '{label}' >\"$MOVE_ANALYZER_LOG\"\nexit 0\n")
        os.chmod(path, 0o755)
    analyzer_log = os.path.join(scratch, "selected-analyzer")
    env = base_env.copy()
    env.pop("SPAWN_MOVE_CHECK_BIN", None)
    env["SPAWN_CHECK_BIN"] = trailing_analyzer
    env["MOVE_ANALYZER_LOG"] = analyzer_log
    done = run(
        [sys.executable, "-I", CHECK, "-C", candidate, "base", "head", "src/lib.rs"],
        scratch,
        env,
    )
    selected = Path(analyzer_log).read_text().splitlines() if os.path.exists(analyzer_log) else []
    record(
        "SPAWN_CHECK_BIN trailing space is preserved verbatim",
        done.returncode == 0 and selected == ["trailing"],
        f"exit={done.returncode}, selected={selected!r}\n{done.stdout}{done.stderr}",
    )

    # Raw stdout parsing must not apply universal-newline conversion: the real
    # fetcher prints the literal override followed by LF, yielding <CR><LF>.
    # Both names exist, so stripping CR would observably run the wrong file.
    carriage_analyzer = os.path.join(trusted, "analyzer\r")
    with open(carriage_analyzer, "w") as out:
        out.write("#!/bin/sh\nprintf '%s\\n' carriage >\"$MOVE_ANALYZER_LOG\"\nexit 0\n")
    os.chmod(carriage_analyzer, 0o755)
    carriage_log = os.path.join(scratch, "selected-analyzer-carriage")
    env = base_env.copy()
    env.pop("SPAWN_MOVE_CHECK_BIN", None)
    env["SPAWN_CHECK_BIN"] = carriage_analyzer
    env["MOVE_ANALYZER_LOG"] = carriage_log
    done = run(
        [sys.executable, "-I", CHECK, "-C", candidate, "base", "head", "src/lib.rs"],
        scratch,
        env,
    )
    selected = Path(carriage_log).read_text().splitlines() if os.path.exists(carriage_log) else []
    record(
        "SPAWN_CHECK_BIN trailing carriage return is preserved as raw bytes",
        done.returncode == 0 and selected == ["carriage"],
        f"exit={done.returncode}, selected={selected!r}\n{done.stdout}{done.stderr}",
    )

    directory_override = os.path.join(trusted, "analyzer-directory")
    nonexec_override = os.path.join(trusted, "analyzer-nonexec")
    os.mkdir(directory_override)
    with open(nonexec_override, "w") as out:
        out.write("not executable\n")
    os.chmod(nonexec_override, 0o644)
    for name, override in (
        ("missing", os.path.join(trusted, "missing-analyzer")),
        ("directory", directory_override),
        ("non-executable", nonexec_override),
    ):
        env = base_env.copy()
        env.pop("SPAWN_MOVE_CHECK_BIN", None)
        env["SPAWN_CHECK_BIN"] = override
        env["MOVE_ANALYZER_LOG"] = analyzer_log + "." + name
        done = run(
            [sys.executable, "-I", CHECK, "-C", candidate, "base", "head", "src/lib.rs"],
            scratch,
            env,
        )
        record(
            f"{name} SPAWN_CHECK_BIN fails closed",
            done.returncode == 2 and not os.path.exists(env["MOVE_ANALYZER_LOG"]),
            f"exit={done.returncode}\n{done.stdout}{done.stderr}",
        )
    # Exercise main()'s managed lifetime, not just resolve_runner(). The fake
    # fetcher implements the production --install-to contract and the analyzer
    # records its actual argv[0] and parent mode while the private copy exists.
    private_shared = os.path.join(trusted, "private-shared-spawn-check")
    private_path_log = os.path.join(scratch, "private-analyzer-path")
    private_mode_log = os.path.join(scratch, "private-analyzer-mode")
    with open(private_shared, "w") as out:
        out.write(
            "#!/bin/sh\n"
            "printf '%s\\n' \"$0\" >\"$PRIVATE_PATH_LOG\"\n"
            "stat -c %a \"$(dirname \"$0\")\" >\"$PRIVATE_MODE_LOG\"\n"
            "exit 0\n"
        )
    os.chmod(private_shared, 0o755)
    with open(fetcher, "w") as out:
        out.write(
            "#!/bin/sh\n"
            "[ \"$#\" -eq 3 ] && [ \"$1\" = --install-to ] && [ \"$2\" = spawn-check ] || exit 90\n"
            "cp -- \"$FETCH_ANALYZER\" \"$3\" || exit 91\n"
            "chmod 0700 \"$3\" || exit 92\n"
            "printf '%s\\n' \"$3\"\n"
        )
    os.chmod(fetcher, 0o755)
    saved_environ = os.environ.copy()
    saved_root = launcher.script_repo_root
    try:
        os.environ["PATH"] = os.pathsep.join(("/usr/bin", "/bin"))
        os.environ["TMPDIR"] = scratch
        os.environ.pop("SPAWN_CHECK_BIN", None)
        os.environ.pop("SPAWN_MOVE_CHECK_BIN", None)
        os.environ["FETCH_ANALYZER"] = private_shared
        os.environ["PRIVATE_PATH_LOG"] = private_path_log
        os.environ["PRIVATE_MODE_LOG"] = private_mode_log
        launcher.script_repo_root = lambda: fake_root
        private_status = launcher.main(["-C", candidate, "base", "head", "src/lib.rs"])
        private_path = Path(private_path_log).read_text().splitlines()[0]
        private_mode = Path(private_mode_log).read_text().strip()
        record(
            "release fetch executes a private 0700 copy and cleans it after main",
            private_status == 0
            and private_path != private_shared
            and os.path.basename(private_path) == "spawn-check"
            and private_mode == "700"
            and not os.path.exists(private_path)
            and not os.path.exists(os.path.dirname(private_path)),
            f"exit={private_status}, shared={private_shared!r}, executed={private_path!r}, mode={private_mode!r}",
        )
    except Exception as exc:
        record("release fetch executes a private 0700 copy and cleans it after main", False, repr(exc))
    finally:
        launcher.script_repo_root = saved_root
        os.environ.clear()
        os.environ.update(saved_environ)
    return failed


def main() -> int:
    parent = os.environ.get("TMPDIR") or tempfile.gettempdir()
    scratch = tempfile.mkdtemp(prefix="move-check-test-", dir=parent)
    home = os.path.join(scratch, "home")
    os.mkdir(home)
    real_home = os.path.expanduser("~")
    if os.path.realpath(home) == os.path.realpath(real_home) or not home.startswith(scratch + os.sep):
        print(f"move-check-test: refusing: HOME {home} is not this run's scratch", file=sys.stderr)
        return 2
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    # rustup's rustfmt finds its toolchain from these, which default to HOME.
    env.setdefault("RUSTUP_HOME", os.path.join(real_home, ".rustup"))
    env.setdefault("CARGO_HOME", os.path.join(real_home, ".cargo"))
    env.update(HOME=home, TMPDIR=scratch, GIT_CONFIG_NOSYSTEM="1",
               GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    repo = os.path.join(scratch, "repo")
    failed = 0
    r15_failed = 0
    resolver_failed = 0
    try:
        os.mkdir(repo)
        run(["git", "init", "-q", "-b", "main"], repo, env)
        os.makedirs(os.path.join(repo, "src"))
        for path, text in {SOURCE: BASE, "src/other.rs": "fn other() {}\n",
                           "rustfmt.toml": 'edition = "2024"\n'}.items():
            with open(os.path.join(repo, path), "w") as out:
                out.write(text)
        run(["git", "add", "-A"], repo, env)
        run(["git", "commit", "-q", "-m", "base"], repo, env)
        for name, expect, files, says, base, base_files, source in CASES:
            run(["git", "checkout", "-q", "--detach", "main"], repo, env)
            run(["git", "clean", "-qfd"], repo, env)
            if base != BASE or base_files:
                if base != BASE:
                    base_source_path = os.path.join(repo, source)
                    os.makedirs(os.path.dirname(base_source_path), exist_ok=True)
                    with open(base_source_path, "w") as out:
                        out.write(base)
                for path, text in base_files.items():
                    target = os.path.join(repo, path)
                    os.makedirs(os.path.dirname(target), exist_ok=True)
                    with open(target, "w") as out:
                        out.write(text)
                run(["git", "add", "-A"], repo, env)
                run(["git", "commit", "-q", "-m", "another base"], repo, env)
            start = run(["git", "rev-parse", "HEAD"], repo, env).stdout.strip()
            for path, text in files.items():
                os.makedirs(os.path.dirname(os.path.join(repo, path)), exist_ok=True)
                with open(os.path.join(repo, path), "w") as out:
                    out.write(text)
            run(["git", "add", "-A"], repo, env)
            run(["git", "commit", "-q", "-m", name], repo, env)
            done = run([sys.executable, "-I", CHECK, "-C", repo, start, "HEAD", source], repo, env)
            output = done.stdout + done.stderr
            ok = done.returncode == expect and says in output
            failed += not ok
            print(f"{'ok' if ok else 'FAILED'}: {name} (exit {done.returncode}, expected {expect})")
            if not ok:
                print("    " + output.strip().replace("\n", "\n    "))

        # Codex High R15 F5: raw-identifier module resolution through the
        # unchanged 120000 symlink at src/type.rs (separate scratch repo).
        r15_ok, r15_output = run_r15_raw_mod_symlink_probe(scratch, env)
        if r15_ok:
            print("ok: r15_f5 raw module symlink probe (mod r#type -> src/type.rs mode 120000 rejected)")
        else:
            r15_failed += 1
            print("FAILED: r15_f5 raw module symlink probe (expected exit 1 naming src/type.rs and 120000)")
            print("    " + r15_output.strip().replace("\n", "\n    "))
        resolver_failed = run_resolver_trust_boundary_tests(scratch, env)
    finally:
        if scratch.startswith(os.path.realpath(parent) + os.sep) or scratch.startswith(parent + os.sep):
            shutil.rmtree(scratch)
    print(f"move-check-test: {len(CASES) - failed} of {len(CASES)} cases pass")
    print(
        "move-check-test: r15_f5 raw-mod symlink probe "
        f"{'pass' if r15_failed == 0 else 'FAIL'}"
    )
    print(
        "move-check-test: resolver trust boundary "
        f"{'pass' if resolver_failed == 0 else f'FAIL ({resolver_failed})'}"
    )
    return 1 if (failed or r15_failed or resolver_failed) else 0


if __name__ == "__main__":
    sys.exit(main())
