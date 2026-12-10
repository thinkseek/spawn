#!/bin/sh
# Tests for scripts/rsi/templates/check-tests-python.sh, the generic Python
# check-tests.sh: (a) no tests/ and an empty tests/ pass with 0 tests; (b) a
# new passing test prints its VERIFIED_TESTS token and passes; (c) a failing
# test fails; (d) under SPAWN_BASELINE_TREE, deleting or renaming a test the
# base passed fails, while keeping it and adding one passes.
#
# Scratch trees live in one mktemp directory removed with Python shutil (no
# rm -rf). Run: sh scripts/rsi/test-check-tests-python.sh
set -eu
here=$(cd "$(dirname "$0")/../.." && pwd)
check=$here/scripts/rsi/templates/check-tests-python.sh
command -v python3 >/dev/null 2>&1 || { echo "test-check-tests-python: python3 required" >&2; exit 2; }
work=$(mktemp -d "${TMPDIR:-/tmp}/test-check-tests-python.XXXXXX")
trap 'python3 -I -c "import shutil, sys; shutil.rmtree(sys.argv[1])" "$work"' EXIT
failures=0
# tree <name> <test-file-body>...: a tree whose tests/test_<i>.py are the
# bodies in order ("-" for a tree with no tests/ at all).
tree() {
    tree_dir=$work/$1
    shift
    mkdir -p "$tree_dir"
    [ "${1-}" = "-" ] && return 0
    mkdir -p "$tree_dir/tests"
    tree_n=0
    for tree_body in "$@"; do
        tree_n=$((tree_n + 1))
        printf '%s\n' "$tree_body" >"$tree_dir/tests/test_$tree_n.py"
    done
}
# expect <name> <want-status> <tree> [<baseline>]: run the check in the tree.
expect() {
    expect_status=0
    (cd "$work/$3" && SPAWN_BASELINE_TREE=${4:+$work/$4} sh "$check") >"$work/$3.out" 2>&1 \
        || expect_status=$?
    if [ "$expect_status" = "$2" ]; then
        echo "ok   $1"
    else
        echo "FAIL $1: exit $expect_status, want $2" >&2
        sed 's/^/     | /' "$work/$3.out" >&2
        failures=$((failures + 1))
    fi
}
# has <name> <tree> <line>: the tree's last output holds the exact line.
has() {
    if grep -qxF "$3" "$work/$2.out"; then echo "ok   $1"; else
        echo "FAIL $1: no line '$3'" >&2
        failures=$((failures + 1))
    fi
}
pass='import unittest
class A(unittest.TestCase):
    def test_one(self):
        self.assertTrue(True)'
renamed='import unittest
class A(unittest.TestCase):
    def test_two(self):
        self.assertTrue(True)'
fail='import unittest
class B(unittest.TestCase):
    def test_bad(self):
        self.assertEqual(1, 2)'
added='import unittest
class C(unittest.TestCase):
    def test_new(self):
        pass'

tree none -
expect "(a) no tests/ passes" 0 none
has "(a) no tests/ counts 0" none "check-tests: ok (0 tests)"
tree empty
expect "(a) an empty tests/ passes" 0 empty
has "(a) an empty tests/ counts 0" empty "check-tests: ok (0 tests)"
tree base "$pass"
expect "(b) a passing test passes" 0 base
has "(b) its token is printed" base "VERIFIED_TESTS test_1::A::test_one"
tree failing "$pass" "$fail"
expect "(c) a failing test fails" 1 failing
tree broken "import nonexistent_module_xyz"
expect "(c) a test that does not import fails" 1 broken
tree grown "$pass" "$added"
expect "(d) keeping the base test and adding one passes" 0 grown base
has "(d) the new test's token is printed" grown "VERIFIED_TESTS test_2::C::test_new"
expect "(d) deleting every test fails" 1 empty base
expect "(d) dropping tests/ fails" 1 none base
tree moved "$renamed"
expect "(d) renaming the base test fails" 1 moved base
has "(d) the lost test is named" moved \
    "check-tests: FAIL: base test test_1::A::test_one no longer passes (deleted, renamed or broken)"
tree failing_base "$fail"
expect "(d) a base test that failed binds nothing" 0 base failing_base

[ "$failures" -eq 0 ] || { echo "test-check-tests-python: $failures failed" >&2; exit 1; }
echo "test-check-tests-python: ok"
