#!/usr/bin/env python3
"""Table-driven contract tests for scripts/move-check.py."""

from __future__ import annotations

import importlib.util
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

CHECK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "move-check.py")
SRC = "src/big.rs"

JOIN = (
    '/// Joins two names.\n'
    'fn join(first: &str, second: &str) -> String {\n'
    '    let joined = format!("{first} and {second}");\n'
    '    let width = joined.len();\n'
    '    assert!(width > 0, "never empty");\n'
    '    joined\n}\n'
)
SHOWN = (
    "struct Shown(u32);\n\n"
    "impl fmt::Display for Shown {\n"
    "    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n"
    '        write!(f, "{}", self.0)\n    }\n}\n'
)
MOD_STUB = "/// The tests.\n#[cfg(test)]\nmod tests;\n"
TESTS_FILE = (
    "use super::*;\n\n#[test]\nfn hello_joins() {\n"
    '    let count = || hello("a").len();\n'
    "    assert_eq!(count(), 11);\n"
    '    let text = "two\n    lines";\n'
    "    // A comment kept as it was.\n"
    '    assert!(text.contains("lines"));\n}\n'
)
BASE = (
    "//! A big file.\n\nuse std::fmt;\n\n"
    + JOIN
    + '\n/// Says hello.\npub fn hello(name: &str) -> String {\n    join("hello", name)\n}\n\n'
    + SHOWN
    + '\n/// The tests.\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n'
    '    #[test]\n    fn hello_joins() {\n'
    '        let count = || {\n            hello("a").len()\n        };\n'
    '        assert_eq!(count(), 11);\n'
    '        let text = "two\n    lines";\n'
    '        // A comment kept as it was.\n'
    '        assert!(text.contains("lines"));\n    }\n}\n'
)
JOIN_FILE = "//! Joining names.\n\n" + JOIN.replace("fn join", "pub(super) fn join")
SHOWN_FILE = "use std::fmt;\n\n" + SHOWN.replace("struct Shown", "pub(super) struct Shown")
SHOWN_MOVED = BASE.replace(SHOWN + "\n", "").replace("use std::fmt;\n", "use std::fmt;\n\nmod shown;\n")
SLIDE_MID = 'fn middle() -> String {\n    use std::fmt::Write as _;\n    let mut text = String::new();\n    write!(text, "{}", 2).unwrap();\n    text\n}\n\n'
SLIDE_BASE = "fn first() -> u32 {\n    1\n}\n\n" + SLIDE_MID + "fn last() -> u32 {\n    3\n}\n"
SLIDE_FILE = SLIDE_MID.rstrip("\n").replace("fn middle", "pub(super) fn middle") + "\n"

R5_CFG = "#[cfg(unix)]\nfn r5_cfg_item() -> u32 { 1 }\n"
R5_DUAL = "fn r5_dual_item() -> u32 { 9 }\n"
R5_INC = 'fn r5_nested_inc() { wrapper!(include_bytes!("policy.bin")); }\n'
R6_P13_ITEM = "fn r6_p1_3_moved() -> u32 {\n    13\n}\n"
R6_P13_HELPER = "pub fn r6_p1_3_helper() -> u32 {\n    7\n}\n"
R6_P14_ITEM = "#[cfg(unix)]\nfn r6_cfg_attr_item() -> u32 { 1 }\n"
R6_P15_ITEM = "fn r6_p1_5_item() -> u32 { 5 }\n"
R6_M1 = "macro_rules! r6p16_m1 {\n    () => { 1 };\n}\n"
R6_M2 = "macro_rules! r6p16_m2 {\n    () => { 2 };\n}\n"
R6_USE = "fn r6p16_use_m1() -> u32 {\n    r6p16_m1!();\n    r6p16_m2!();\n    3\n}\n"
R6_P16_BASE = f"{R6_M1}\n{R6_M2}\n{R6_USE}"
R6_P17_ITEM = 'fn r6_raw_inc() { r#include_str!("data.txt"); }\n'
R7_P15_M = "macro_rules! r7p15_m {\n    () => { 1 };\n}\n"
R7_P15_F = "fn r7_p1_5_f() -> u32 {\n    r7p15_m!();\n    2\n}\n"
R9_P13_ITEM = '#[cfg_attr(feature = "outer", cfg_attr(feature = "inner", cfg(feature = "enabled")))]\nfn r9_p1_3_chain_item() -> u32 { 1 }\n'
R9_P14_BASE = '#[path = "shared.rs"]\nmod r9p14_left;\n\n#[path = "shared.rs"]\nmod r9p14_right;\n\nfn r9_p1_4_moved() -> u32 { 4 }\n'
R9_M = "macro_rules! r9p15_m {\n    () => { 1 };\n}\n"
R9_F = "fn r9_p1_5_f() -> u32 {\n    r9p15_m!();\n    2\n}\n"


def mv_tests(src: str) -> str:
    return src[: src.index("/// The tests.")] + MOD_STUB


def mv_join(src: str, use_line: str = "use join::join;\n") -> str:
    return src.replace(JOIN + "\n", "").replace("use std::fmt;\n", f"use std::fmt;\n\nmod join;\n{use_line}")


# (name, expect_rc, head_files, expected_substr, base_text, pre_existing_base_files, source_path)
CASES: list[tuple[str, int, dict[str, str], str, str, dict[str, str], str]] = [
    # Pure moves & flagged advisories
    ("module body moved", 0, {SRC: mv_tests(BASE), "src/big/tests.rs": TESTS_FILE}, "", BASE, {}, SRC),
    ("item moved with pub(super) + use", 0, {SRC: mv_join(BASE), "src/big/join.rs": JOIN_FILE}, "", BASE, {}, SRC),
    ("module and item moved together", 0, {SRC: mv_join(mv_tests(BASE)), "src/big/tests.rs": TESTS_FILE, "src/big/join.rs": JOIN_FILE}, "", BASE, {}, SRC),
    ("glob re-export flagged", 0, {SRC: mv_join(BASE, "use join::*;\n"), "src/big/join.rs": JOIN_FILE}, "glob import added", BASE, {}, SRC),
    ("wrapped #[cfg(test)] re-export", 0, {SRC: mv_join(BASE, "#[cfg(test)]\nuse join::{\n    join,\n};\n"), "src/big/join.rs": JOIN_FILE}, "", BASE, {}, SRC),
    ("removed unused import flagged", 0, {SRC: mv_join(SHOWN_MOVED).replace("use std::fmt;\n", ""), "src/big/join.rs": JOIN_FILE, "src/big/shown.rs": SHOWN_FILE}, "import removed: use std", BASE, {}, SRC),
    ("diff sliding across previous closing brace", 0, {SRC: SLIDE_BASE.replace(SLIDE_MID, "mod middle;\n"), "src/big/middle.rs": SLIDE_FILE}, "", SLIDE_BASE, {}, SRC),
    ("#[allow] on added use flagged", 0, {SRC: mv_join(BASE, "#[allow(warnings)]\nuse join::join;\n"), "src/big/join.rs": JOIN_FILE}, "attribute other than #[cfg(test)] added: #[allow(warnings)]", BASE, {}, SRC),
    ("#[cfg] on new file use flagged", 0, {SRC: mv_join(BASE), "src/big/join.rs": JOIN_FILE.replace("//! Joining names.\n", "//! Joining names.\n\n#[cfg(any())]\nuse std::fmt;\n")}, "attribute other than #[cfg(test)] added: #[cfg(any())]", BASE, {}, SRC),

    # Mutated / non-move rejections
    ("swapped moved lines", 1, {SRC: mv_join(BASE), "src/big/join.rs": JOIN_FILE.replace('    let joined = format!("{first} and {second}");\n    let width = joined.len();\n', '    let width = joined.len();\n    let joined = format!("{first} and {second}");\n')}, "", BASE, {}, SRC),
    ("changed param on widened line", 1, {SRC: mv_join(BASE), "src/big/join.rs": JOIN_FILE.replace("second: &str)", "other: &str)")}, "", BASE, {}, SRC),
    ("swapped lines in module body", 1, {SRC: mv_tests(BASE), "src/big/tests.rs": TESTS_FILE.replace('    let count = || hello("a").len();\n    assert_eq!(count(), 11);\n', '    assert_eq!(count(), 11);\n    let count = || hello("a").len();\n')}, "", BASE, {}, SRC),
    ("string inner indent changed", 1, {SRC: mv_tests(BASE), "src/big/tests.rs": TESTS_FILE.replace('\n    lines"', '\nlines"')}, "", BASE, {}, SRC),
    ("comment changed", 1, {SRC: mv_tests(BASE), "src/big/tests.rs": TESTS_FILE.replace("kept as it was", "kept as is")}, "", BASE, {}, SRC),
    ("extra line added to new file", 1, {SRC: mv_join(BASE), "src/big/join.rs": JOIN_FILE + "\nconst EXTRA: u32 = 1;\n"}, "not moved from", BASE, {}, SRC),
    ("removed line found nowhere", 1, {SRC: BASE.replace('    join("hello", name)\n', '    join("hi", name)\n')}, "", BASE, {}, SRC),
    ("non-mod/use line added to source", 1, {SRC: mv_join(BASE).replace("use join::join;\n", "use join::join;\nconst EXTRA: u32 = 1;\n"), "src/big/join.rs": JOIN_FILE}, "added what is not", BASE, {}, SRC),
    ("attr added above non-mod/use", 1, {SRC: mv_join(BASE).replace("struct Shown", "#[derive(Debug)]\nstruct Shown"), "src/big/join.rs": JOIN_FILE}, "", BASE, {}, SRC),
    ("unrelated file modified", 1, {SRC: mv_join(BASE), "src/big/join.rs": JOIN_FILE, "src/other.rs": "fn other() {}\n// changed\n"}, "only", BASE, {}, SRC),
    ("moved item duplicated in source", 1, {SRC: BASE.replace("use std::fmt;\n", "use std::fmt;\n\nmod join;\n"), "src/big/join.rs": JOIN_FILE}, "not moved from", BASE, {}, SRC),
    ("item moved to two files", 1, {SRC: mv_join(BASE), "src/big/join.rs": JOIN_FILE, "src/big/again.rs": JOIN_FILE.replace("//! Joining names.\n\n", "")}, "", BASE, {}, SRC),
    ("widened visibility to pub", 1, {SRC: mv_join(BASE), "src/big/join.rs": JOIN_FILE.replace("pub(super) fn", "pub fn")}, "", BASE, {}, SRC),
    ("inline module renamed", 1, {SRC: BASE.replace("mod tests {", "mod testz {")}, "", BASE, {}, SRC),
    ("use inside moved fn dropped", 1, {SRC: SLIDE_BASE.replace(SLIDE_MID, ""), "src/big/middle.rs": SLIDE_FILE.replace("    use std::fmt::Write as _;\n", "")}, "", SLIDE_BASE, {}, SRC),
    ("module stub omitted", 1, {SRC: mv_tests(BASE).replace(MOD_STUB, ""), "src/big/tests.rs": TESTS_FILE}, "", BASE, {}, SRC),

    # R5: dual routes, cfg route-subset, nested include_bytes!
    ("r5_p1_7: dual #[path] routes fail", 1, {SRC: '#[path = "r5dual.rs"]\nmod r5dual_a;\n\n#[path = "r5dual.rs"]\nmod r5dual_b;\n', "src/r5dual.rs": R5_DUAL}, "distinct mod declaration routes", R5_DUAL, {}, SRC),
    ("r5_p1_7: single #[path] route passes", 0, {SRC: '#[path = "r5dual.rs"]\nmod r5dual_a;\n', "src/r5dual.rs": R5_DUAL}, "", R5_DUAL, {}, SRC),
    ("r5_p1_5: cfg(unix) under cfg(windows) fails", 1, {SRC: "#[cfg(windows)]\nmod r5cfg;\n", "src/big/r5cfg.rs": R5_CFG}, "no live module route", R5_CFG, {}, SRC),
    ("r5_p1_5: matching cfg(unix) passes", 0, {SRC: "#[cfg(unix)]\nmod r5cfg;\n", "src/big/r5cfg.rs": R5_CFG}, "", R5_CFG, {}, SRC),
    ("r5_p1_9: include_bytes! dir shift fails", 1, {SRC: '#[path = "r5inc/load.rs"]\nmod r5inc_load;\n', "src/r5inc/load.rs": R5_INC}, "source-relative `include_bytes!`", R5_INC, {}, SRC),
    ("r5_p1_9: include_bytes! same dir passes", 0, {SRC: '#[path = "r5inc_load.rs"]\nmod r5inc_load;\n', "src/r5inc_load.rs": R5_INC}, "", R5_INC, {}, SRC),

    # R6: force-parent activation, cfg_attr, dual cfg routes, macro rank chain, raw include_str!
    ("r6_p1_3: force-parent pre-existing helper fails", 1, {SRC: '#[path = "nodes/a.rs"]\nmod r6p13_a;\n', "src/nodes/a.rs": R6_P13_ITEM + "\nmod r6p13_helper;\n"}, "activates pre-existing unreviewed file", R6_P13_ITEM, {"src/nodes/r6p13_helper.rs": "pub fn r6p13_existing_helper() -> u32 { 4 }\n"}, SRC),
    ("r6_p1_3: force-parent reviewed helper passes", 0, {SRC: '#[path = "nodes/a.rs"]\nmod r6p13_a;\n', "src/nodes/a.rs": R6_P13_ITEM + "\nmod r6p13_helper;\n", "src/nodes/r6p13_helper.rs": R6_P13_HELPER}, "", R6_P13_ITEM + "\n" + R6_P13_HELPER, {}, SRC),
    ("r6_p1_4: contradictory cfg_attr blocks", 1, {SRC: '#[cfg_attr(unix, cfg(windows))]\n#[path = "r6cfgattr.rs"]\nmod r6cfgattr;\n', "src/r6cfgattr.rs": R6_P14_ITEM}, "cfg_attr(unix,cfg(windows))", R6_P14_ITEM, {}, SRC),
    ("r6_p1_5: dual cfg mod decls fail", 1, {SRC: '#[cfg(unix)]\nmod r6p15;\n\n#[cfg(all(unix, target_pointer_width = "64"))]\nmod r6p15;\n', "src/big/r6p15.rs": R6_P15_ITEM}, "2 distinct mod declaration routes", R6_P15_ITEM, {}, SRC),
    ("r6_p1_6: macro rank chain valid order passes", 0, {SRC: "mod r6p16_outer;\n", "src/big/r6p16_outer.rs": R6_M1 + "\nmod r6p16_child;\n", "src/big/r6p16_outer/r6p16_child.rs": f"{R6_M2}\n{R6_USE}"}, "", R6_P16_BASE, {}, SRC),
    ("r6_p1_6: macro rank chain inverted order fails", 1, {SRC: "mod r6p16_outer;\n", "src/big/r6p16_outer.rs": "mod r6p16_child;\n\n" + R6_M1, "src/big/r6p16_outer/r6p16_child.rs": f"{R6_M2}\n{R6_USE}"}, "macro-scope chain across intermediate modules", R6_P16_BASE, {}, SRC),
    ("r6_p1_7: raw r#include_str! shift fails", 1, {SRC: '#[path = "r6inc/load.rs"]\nmod r6inc_load;\n', "src/r6inc/load.rs": R6_P17_ITEM}, "source-relative `include_str!`", R6_P17_ITEM, {}, SRC),

    # R7: custom [lib] path, header-only router, no-co-moved child rank, provably-false cfg
    ("r7_p1_2: custom [lib] path misc/tests passes", 0, {"misc/lib.rs": "mod tests;\n", "misc/tests.rs": "mod demo;\n", "misc/tests/demo.rs": "fn r7_p1_2_moved() -> u32 { 42 }\n"}, "", "mod tests;\n\nfn r7_p1_2_moved() -> u32 { 42 }\n", {"Cargo.toml": '[package]\nname = "misc-demo"\nversion = "0.1.0"\n\n[lib]\npath = "misc/lib.rs"\n'}, "misc/lib.rs"),
    ("r7_p1_4: dual #[path] header router fails", 1, {SRC: '#[path = "router.rs"]\nmod r7p14_left;\n\n#[path = "router.rs"]\nmod r7p14_right;\n', "src/router.rs": "mod r7p14_body;\n", "src/r7p14_body.rs": "fn r7_p1_4_body() -> u32 { 9 }\n"}, "2 distinct mod declaration routes", "fn r7_p1_4_body() -> u32 { 9 }\n", {}, SRC),
    ("r7_p1_4: single #[path] header router passes", 0, {SRC: '#[path = "router.rs"]\nmod r7p14_left;\n', "src/router.rs": "mod r7p14_body;\n", "src/r7p14_body.rs": "fn r7_p1_4_body() -> u32 { 9 }\n"}, "", "fn r7_p1_4_body() -> u32 { 9 }\n", {}, SRC),
    ("r7_p1_5: no-co-moved child after macro passes", 0, {SRC: "mod r7p15_outer;\n", "src/big/r7p15_outer.rs": R7_P15_M + "\nmod r7p15_child;\n", "src/big/r7p15_outer/r7p15_child.rs": R7_P15_F}, "", f"{R7_P15_M}\n{R7_P15_F}", {}, SRC),
    ("r7_p1_5: child before macro fails", 1, {SRC: "mod r7p15_outer;\n", "src/big/r7p15_outer.rs": "mod r7p15_child;\n\n" + R7_P15_M, "src/big/r7p15_outer/r7p15_child.rs": R7_P15_F}, "macro-scope chain across intermediate modules", f"{R7_P15_M}\n{R7_P15_F}", {}, SRC),
    ("r7_p2_1: cfg(any()) dead mod skipped", 0, {SRC: "mod r7p21_live;\n\n#[cfg(any())]\nmod r7p21_dead;\n", "src/big/r7p21_live.rs": "fn r7_p2_1_moved() -> u32 { 1 }\n"}, "", "fn r7_p2_1_moved() -> u32 { 1 }\n", {"src/big/r7p21_dead.rs": "fn r7_p2_1_dead() -> u32 { 2 }\n"}, SRC),
    ("r7_p2_1: cfg(all(unix, any())) dead mod skipped", 0, {SRC: "mod r7p21_live;\n\n#[cfg(all(unix, any()))]\nmod r7p21_dead;\n", "src/big/r7p21_live.rs": "fn r7_p2_1_moved() -> u32 { 1 }\n"}, "", "fn r7_p2_1_moved() -> u32 { 1 }\n", {"src/big/r7p21_dead.rs": "fn r7_p2_1_dead() -> u32 { 2 }\n"}, SRC),
    ("r7_p2_1: live cfg(unix) edge activates & fails", 1, {SRC: "mod r7p21_live;\n\n#[cfg(unix)]\nmod r7p21_dead;\n", "src/big/r7p21_live.rs": "fn r7_p2_1_moved() -> u32 { 1 }\n"}, "activates pre-existing unreviewed file", "fn r7_p2_1_moved() -> u32 { 1 }\n", {"src/big/r7p21_dead.rs": "fn r7_p2_1_dead() -> u32 { 2 }\n"}, SRC),

    # R9: demoted src/lib.rs, 3-level cfg_attr chain, pre-existing dual routes, multiset macros
    ("r9_p1_2: explicit [lib] demotes src/lib.rs", 0, {"src/lib.rs": "mod child;\n\nmod moved;\n", "src/lib/moved.rs": "fn r9_p1_2_moved() -> u32 { 7 }\n"}, "", "mod child;\n\nfn r9_p1_2_moved() -> u32 { 7 }\n", {"Cargo.toml": '[package]\nname = "r9p12-demo"\nversion = "0.1.0"\nedition = "2021"\n\n[lib]\npath = "src/entry.rs"\n', "src/entry.rs": "mod lib;\n", "src/lib/child.rs": "pub fn r9_p1_2_child() -> u32 { 3 }\n"}, "src/lib.rs"),
    ("r9_p1_3: 3-level cfg_attr vs inner-only rejects", 1, {SRC: '#[cfg_attr(feature = "inner", cfg(feature = "enabled"))]\nmod r9p13;\n', "src/big/r9p13.rs": R9_P13_ITEM}, r'cfg_attr(feature = \"inner\",cfg(feature = \"enabled\"))', R9_P13_ITEM, {}, SRC),
    ("r9_p1_3: matching full cfg_attr chain passes", 0, {SRC: '#[cfg_attr(feature = "outer", cfg_attr(feature = "inner", cfg(feature = "enabled")))]\nmod r9p13;\n', "src/big/r9p13.rs": R9_P13_ITEM}, "", R9_P13_ITEM, {}, SRC),
    ("r9_p1_4: pre-existing dual routes allow move", 0, {SRC: R9_P14_BASE.replace("fn r9_p1_4_moved() -> u32 { 4 }\n", "mod r9p14_helper;\n"), "src/big/r9p14_helper.rs": "fn r9_p1_4_moved() -> u32 { 4 }\n"}, "", R9_P14_BASE, {"src/shared.rs": "pub fn r9p14_shared() -> u32 { 1 }\n"}, SRC),
    ("r9_p1_4: new extra route to shared.rs rejects", 1, {SRC: R9_P14_BASE.replace("fn r9_p1_4_moved() -> u32 { 4 }\n", '#[path = "shared.rs"]\nmod r9p14_extra;\n\nmod r9p14_helper;\n'), "src/big/r9p14_helper.rs": "fn r9_p1_4_moved() -> u32 { 4 }\n"}, "activates pre-existing unreviewed file", R9_P14_BASE, {"src/shared.rs": "pub fn r9p14_shared() -> u32 { 1 }\n"}, SRC),
    ("r9_p1_5: duplicate identical macros multiset", 0, {SRC: f"{R9_M}\nmod r9p15_outer;\n", "src/big/r9p15_outer.rs": f"{R9_M}\nmod r9p15_child;\n", "src/big/r9p15_outer/r9p15_child.rs": R9_F}, "", f"{R9_M}\n{R9_M}\n{R9_F}", {}, SRC),
]


def run(argv: list[str], cwd: str, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True, check=False)


def write_text(path: str | Path, text: str, mode: int | None = None) -> None:
    p = Path(path)
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)
    if mode is not None:
        os.chmod(p, mode)


def run_r15_symlink_probe(scratch: str, env: dict[str, str]) -> tuple[bool, str]:
    repo = Path(scratch) / "r15-raw-type-repo"
    write_text(repo / "src/lib.rs", "fn keep() -> u32 { 7 }\n\nfn moved() -> u32 { 42 }\n")
    write_text(repo / "src/type_real.rs", "pub fn r15() -> u32 { 9 }\n")
    os.symlink("type_real.rs", repo / "src/type.rs")
    for cmd in (["git", "init", "-q", "-b", "main"], ["git", "add", "-A"], ["git", "commit", "-q", "-m", "base"]):
        run(cmd, str(repo), env)
    start = run(["git", "rev-parse", "HEAD"], str(repo), env).stdout.strip()
    write_text(repo / "src/lib.rs", "mod moved;\nmod r#type;\n\nfn keep() -> u32 { 7 }\n")
    write_text(repo / "src/moved.rs", "fn moved() -> u32 { 42 }\n")
    for cmd in (["git", "add", "-A"], ["git", "commit", "-q", "-m", "head"]):
        run(cmd, str(repo), env)
    done = run([sys.executable, "-I", CHECK, "-C", str(repo), start, "HEAD", "src/lib.rs"], str(repo), env)
    out = done.stdout + done.stderr
    return (done.returncode == 1 and "src/type.rs" in out and "120000" in out), out


def run_resolver_boundary(scratch: str, base_env: dict[str, str]) -> int:
    failed = 0

    def rec(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failed
        failed += not ok
        print(f"{'ok' if ok else 'FAILED'}: resolver-boundary: {name}")
        if not ok and detail:
            print("    " + detail.strip().replace("\n", "\n    "))

    cand = Path(scratch) / "resolver-candidate"
    decoys = cand / "bin"
    trusted = Path(scratch) / "resolver-trusted"
    fake_root = Path(scratch) / "resolver-fetch-root"
    decoy_marker = Path(scratch) / "candidate-decoy-ran"
    for h in ("python3", "sha256sum", "curl", "gh", "sh"):
        write_text(decoys / h, f"#!/bin/sh\nprintf '%s\\n' '{h}' >'{decoy_marker}'\nexit 99\n", 0o755)
    analyzer = trusted / "spawn-check"
    path_log = Path(scratch) / "fetcher-path"
    write_text(analyzer, "#!/bin/sh\nexit 0\n", 0o755)
    fetcher = fake_root / "scripts/rsi/gate-fetch.sh"
    write_text(fetcher, '#!/bin/sh\nprintf "%s" "$PATH" >"$FETCH_PATH_LOG"\nprintf "%s\\n" "$FETCH_ANALYZER"\n', 0o755)

    spec = importlib.util.spec_from_file_location("move_check_launcher", CHECK)
    assert spec and spec.loader
    launcher = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(launcher)

    def with_env(updates: dict[str, str], fn) -> None:
        saved_env, saved_root = os.environ.copy(), launcher.script_repo_root
        try:
            for k in ("SPAWN_CHECK_BIN", "SPAWN_MOVE_CHECK_BIN"):
                os.environ.pop(k, None)
            os.environ.update(updates)
            launcher.script_repo_root = lambda: fake_root
            fn()
        finally:
            launcher.script_repo_root = saved_root
            os.environ.clear()
            os.environ.update(saved_env)

    # 1. Candidate PATH decoys excluded from fetcher
    def check_decoys() -> None:
        resolved = launcher.fetch_analyzer(str(cand))
        cp = path_log.read_text().split(os.pathsep)
        rec("candidate decoys excluded from fetcher PATH", resolved == [str(analyzer)] and str(decoys) not in cp and "/usr/bin" in cp and not decoy_marker.exists(), f"{resolved!r} {cp!r}")

    with_env({"PATH": os.pathsep.join((str(decoys), "/usr/bin", "/bin")), "FETCH_PATH_LOG": str(path_log), "FETCH_ANALYZER": str(analyzer)}, check_decoys)

    # 2. Trailing space & CR preserved verbatim in SPAWN_CHECK_BIN
    write_text(trusted / "analyzer", '#!/bin/sh\nprintf "plain\\n" >"$MOVE_ANALYZER_LOG"\nexit 0\n', 0o755)
    for label, suffix in (("trailing", " "), ("carriage", "\r")):
        target = trusted / ("analyzer" + suffix)
        write_text(target, f'#!/bin/sh\nprintf "{label}\\n" >"$MOVE_ANALYZER_LOG"\nexit 0\n', 0o755)
        log = Path(scratch) / f"sel-{label}"
        env = {**base_env, "SPAWN_CHECK_BIN": str(target), "MOVE_ANALYZER_LOG": str(log)}
        env.pop("SPAWN_MOVE_CHECK_BIN", None)
        d = run([sys.executable, "-I", CHECK, "-C", str(cand), "base", "head", "src/lib.rs"], scratch, env)
        sel = log.read_text().splitlines() if log.exists() else []
        rec(f"SPAWN_CHECK_BIN {label} preserved", d.returncode == 0 and sel == [label], f"rc={d.returncode} sel={sel!r}")

    # 3. Invalid SPAWN_CHECK_BIN fails closed (exit 2)
    (trusted / "dir-ov").mkdir(parents=True, exist_ok=True)
    write_text(trusted / "nonexec-ov", "no\n", 0o644)
    for name, ov in (("missing", trusted / "nope"), ("directory", trusted / "dir-ov"), ("non-executable", trusted / "nonexec-ov")):
        log = Path(scratch) / f"inv-{name}"
        env = {**base_env, "SPAWN_CHECK_BIN": str(ov), "MOVE_ANALYZER_LOG": str(log)}
        env.pop("SPAWN_MOVE_CHECK_BIN", None)
        d = run([sys.executable, "-I", CHECK, "-C", str(cand), "base", "head", "src/lib.rs"], scratch, env)
        rec(f"{name} SPAWN_CHECK_BIN fails closed", d.returncode == 2 and not log.exists(), f"rc={d.returncode}")

    # 4. Private 0700 install copy cleaned after main()
    priv_shared = trusted / "private-shared-spawn-check"
    priv_path_log, priv_mode_log = Path(scratch) / "priv-path", Path(scratch) / "priv-mode"
    write_text(priv_shared, '#!/bin/sh\nprintf "%s\\n" "$0" >"$PRIVATE_PATH_LOG"\nstat -c %a "$(dirname "$0")" >"$PRIVATE_MODE_LOG"\nexit 0\n', 0o755)
    write_text(fetcher, '#!/bin/sh\n[ "$#" -eq 3 ] && [ "$1" = --install-to ] && [ "$2" = spawn-check ] || exit 90\ncp -- "$FETCH_ANALYZER" "$3" && chmod 0700 "$3" && printf "%s\\n" "$3"\n', 0o755)

    def check_private() -> None:
        st = launcher.main(["-C", str(cand), "base", "head", "src/lib.rs"])
        pp, pm = priv_path_log.read_text().splitlines()[0], priv_mode_log.read_text().strip()
        rec("private 0700 copy cleaned after main", st == 0 and pp != str(priv_shared) and os.path.basename(pp) == "spawn-check" and pm == "700" and not os.path.exists(pp) and not os.path.exists(os.path.dirname(pp)), f"st={st} pp={pp!r} pm={pm!r}")

    with_env({"PATH": "/usr/bin:/bin", "TMPDIR": scratch, "FETCH_ANALYZER": str(priv_shared), "PRIVATE_PATH_LOG": str(priv_path_log), "PRIVATE_MODE_LOG": str(priv_mode_log)}, check_private)
    return failed


def main() -> int:
    parent = os.environ.get("TMPDIR") or tempfile.gettempdir()
    scratch = tempfile.mkdtemp(prefix="move-check-test-", dir=parent)
    home = os.path.join(scratch, "home")
    os.mkdir(home)
    real_home = os.path.expanduser("~")
    if os.path.realpath(home) == os.path.realpath(real_home) or not home.startswith(scratch + os.sep):
        print(f"move-check-test: refusing HOME {home}", file=sys.stderr)
        return 2
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.setdefault("RUSTUP_HOME", os.path.join(real_home, ".rustup"))
    env.setdefault("CARGO_HOME", os.path.join(real_home, ".cargo"))
    env.update(HOME=home, TMPDIR=scratch, GIT_CONFIG_NOSYSTEM="1", GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    repo = os.path.join(scratch, "repo")
    failed = r15_failed = resolver_failed = 0
    try:
        os.mkdir(repo)
        run(["git", "init", "-q", "-b", "main"], repo, env)
        for path, text in ((SRC, BASE), ("src/other.rs", "fn other() {}\n"), ("rustfmt.toml", 'edition = "2024"\n')):
            write_text(os.path.join(repo, path), text)
        run(["git", "add", "-A"], repo, env)
        run(["git", "commit", "-q", "-m", "base"], repo, env)
        for name, expect, files, says, base, base_files, source in CASES:
            run(["git", "checkout", "-q", "--detach", "main"], repo, env)
            run(["git", "clean", "-qfd"], repo, env)
            if base != BASE or base_files:
                if base != BASE:
                    write_text(os.path.join(repo, source), base)
                for path, text in base_files.items():
                    write_text(os.path.join(repo, path), text)
                run(["git", "add", "-A"], repo, env)
                run(["git", "commit", "-q", "-m", "alt base"], repo, env)
            start = run(["git", "rev-parse", "HEAD"], repo, env).stdout.strip()
            for path, text in files.items():
                write_text(os.path.join(repo, path), text)
            run(["git", "add", "-A"], repo, env)
            run(["git", "commit", "-q", "-m", name], repo, env)
            done = run([sys.executable, "-I", CHECK, "-C", repo, start, "HEAD", source], repo, env)
            out = done.stdout + done.stderr
            ok = done.returncode == expect and says in out
            failed += not ok
            print(f"{'ok' if ok else 'FAILED'}: {name} (exit {done.returncode}, expected {expect})")
            if not ok:
                print("    " + out.strip().replace("\n", "\n    "))

        r15_ok, r15_out = run_r15_symlink_probe(scratch, env)
        r15_failed = 0 if r15_ok else 1
        print(f"{'ok' if r15_ok else 'FAILED'}: r15_f5 raw module symlink probe")
        if not r15_ok:
            print("    " + r15_out.strip().replace("\n", "\n    "))
        resolver_failed = run_resolver_boundary(scratch, env)
    finally:
        if scratch.startswith(os.path.realpath(parent) + os.sep) or scratch.startswith(parent + os.sep):
            shutil.rmtree(scratch)
    print(f"move-check-test: {len(CASES) - failed} of {len(CASES)} cases pass")
    print(f"move-check-test: r15_f5={'pass' if not r15_failed else 'FAIL'} resolver={'pass' if not resolver_failed else f'FAIL({resolver_failed})'}")
    return 1 if (failed or r15_failed or resolver_failed) else 0


if __name__ == "__main__":
    sys.exit(main())
