#!/bin/sh
# Template check for a Python project's gate: runs unittest over tests/test_*.py,
# emits VERIFIED_TESTS lines, and enforces monotonic base test preservation.
set -eu
command -v python3 >/dev/null 2>&1 || {
    echo "check-tests: harness: no python3" >&2
    exit 2
}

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
