#!/bin/sh
# Check: the tree's code-health ratchets hold.
# PR #674 added the gates (scripts/check-code-health.py: large-file watch, script
# risk rules, Rust allow/expect ceilings); this is their one entry point, for
# the RSI gate and for CI alike.
#
# What it runs, in order (about 10 s, no network, no database, no $HOME):
# - the checker over this tree with --enforce: a file past its watched
#   baseline + headroom, an unwatched 2000-line file, a stale baseline or
#   allowlist entry, a risky shell/python line, or a Rust suppression count
#   over its ratchet fails, named path:line [rule].
# - scripts/test-check-code-health.sh, the checker's own fixture cases: a tree
#   that weakens the checker fails here.
#
# What it needs of the host, read by the gate before anything runs
# (scripts/rsi/gate.sh "Preflight"):
# needs: tool:python3 tool:git tool:bash
#
# Exit 0 clean. Exit 1 on a finding, a failing case, or a missing script.
set -eu
here=$(pwd)
for f in check-code-health.py code-health-watch.json test-check-code-health.sh; do
    [ -f "$here/scripts/$f" ] || { echo "check-code-health: no scripts/$f in the tree"; exit 1; }
done
scratch=$(mktemp -d "${TMPDIR:-/tmp}/check-code-health.XXXXXX")
trap 'python3 -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$scratch"' EXIT
step() { # step <name> <command...>: its output only when it fails
    name=$1; shift
    if "$@" >"$scratch/out" 2>&1; then
        tail -n 1 "$scratch/out"
    else
        grep -E 'FAIL|error|refused' "$scratch/out" | head -n 40
        tail -n 1 "$scratch/out"
        echo "check-code-health: FAIL ($name)"
        exit 1
    fi
}
step checker python3 -I "$here/scripts/check-code-health.py" --root "$here" --enforce
step checker-cases bash "$here/scripts/test-check-code-health.sh"
echo "check-code-health: ok"
