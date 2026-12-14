#!/bin/sh
# Check: code-health ratchets hold (--enforce + test-check-code-health.sh).
# needs: tool:python3 tool:git tool:bash
set -eu
here=$(pwd)
for f in check-code-health.py code-health-watch.json test-check-code-health.sh; do
    [ -f "$here/scripts/$f" ] || { echo "check-code-health: no scripts/$f in the tree"; exit 1; }
done
scratch=$(mktemp -d "${TMPDIR:-/tmp}/check-code-health.XXXXXX")
trap 'python3 -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$scratch"' EXIT
step() {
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
