#!/bin/sh
# Template check for a Python project's gate: copy it into the gate's
# scenarios directory as check-tests.sh. The gate runs it inside the
# candidate tree (scripts/rsi/gate.sh), with SPAWN_BASELINE_TREE naming the
# base's tree.
#
# Offline and stdlib only: `python3 -I` (no user site, no PYTHON* variables)
# runs unittest over tests/test_*.py of the tree. A tree with no tests/ has
# 0 tests and passes.
#
# Each passing test prints one `VERIFIED_TESTS <module::Class::test>` line
# (the test's id with `.` as `::`, e.g. `test_parse::ParseTest::test_empty`):
# the evidence a feature's `{"kind":"test","command":"<test>"}` verification
# is signed on (integrate.rs matches the whole token, or a `::` prefix or
# suffix of it).
#
# The test set is monotonic: with SPAWN_BASELINE_TREE holding tests/, the
# base's tests run first, and every one that passed there must pass in the
# candidate under the same id. A candidate that deletes, renames or breaks a
# passing base test fails, so no worker passes by dropping tests.
#
# Exit status: 0 every test passed and none of the base's was lost; 1 a test
# failed or did not import, or a base test is gone; 2 a harness fault (no
# python3).
set -eu
command -v python3 >/dev/null 2>&1 || {
    echo "check-tests: harness: no python3" >&2
    exit 2
}
# The tree's passing test ids, one token per line, on stdout; unittest's
# report on stderr; status 0 only when every test passed.
program='
import os, re, sys, unittest
tree = os.path.abspath(sys.argv[1])
sys.path.insert(0, tree)
tests = os.path.join(tree, "tests")
suite = unittest.defaultTestLoader.discover(tests, pattern="test_*.py", top_level_dir=tests)
class Result(unittest.TextTestResult):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.passed = []
    def addSuccess(self, test):
        super().addSuccess(test)
        self.passed.append(test.id())
result = unittest.TextTestRunner(stream=sys.stderr, resultclass=Result).run(suite)
for name in result.passed:
    test_id = name.replace(".", "::")
    if re.fullmatch(r"[A-Za-z0-9_:-]{1,240}", test_id):
        print(test_id)
sys.exit(0 if result.wasSuccessful() else 1)
'
# passing <tree> <file>: the tree's passing test ids into <file>, sorted.
passing() {
    if [ ! -d "$1/tests" ]; then
        : >"$2"
        return 0
    fi
    passing_status=0
    (cd "$1" && python3 -I -c "$program" "$1") >"$2.raw" || passing_status=$?
    LC_ALL=C sort -u "$2.raw" >"$2"
    rm -f "$2.raw"
    return "$passing_status"
}
work=$(mktemp -d "${TMPDIR:-/tmp}/check-tests.XXXXXX")
trap 'rm -f "$work/base" "$work/base.raw" "$work/candidate" "$work/candidate.raw" "$work/lost"; rmdir "$work"' EXIT
baseline=""
if [ -n "${SPAWN_BASELINE_TREE-}" ] && [ -d "$SPAWN_BASELINE_TREE/tests" ]; then
    baseline=$SPAWN_BASELINE_TREE
    # A base test that fails is no promise: only the base's passing ones bind.
    passing "$baseline" "$work/base" 2>/dev/null || :
fi
status=0
passing "$(pwd)" "$work/candidate" || status=$?
while IFS= read -r test_id; do
    echo "VERIFIED_TESTS $test_id"
done <"$work/candidate"
count=$(wc -l <"$work/candidate" | tr -d ' ')
if [ "$status" -ne 0 ]; then
    echo "check-tests: FAIL: a test failed or did not import (exit $status; $count passed)"
    exit 1
fi
if [ -n "$baseline" ]; then
    LC_ALL=C comm -23 "$work/base" "$work/candidate" >"$work/lost"
    if [ -s "$work/lost" ]; then
        while IFS= read -r test_id; do
            echo "check-tests: FAIL: base test $test_id no longer passes (deleted, renamed or broken)"
        done <"$work/lost"
        exit 1
    fi
fi
echo "check-tests: ok ($count tests)"
