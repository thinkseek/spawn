#!/bin/sh
# Check: no script in scripts/, deploy/, or rsi/ prints a credential (objective 174).
# Runs check-credential-prints.py and its test suite; exits 0 clean, 1 on finding/refusal.
set -eu
controller=$(cd "$(dirname "$0")/../.." && pwd)
if [ -z "${SPAWN_SECRET_VALUES-}" ] && [ ! -f /usr/local/lib/spawn/redact/secret-values.py ] &&
    [ -f "$controller/scripts/redact/secret-values.py" ]; then
    SPAWN_SECRET_VALUES=$controller/scripts/redact/secret-values.py
    export SPAWN_SECRET_VALUES
fi
here=$(pwd)
check_py=$here/scripts/rsi/check-credential-prints.py
tests=$here/scripts/rsi/test-check-credential-prints.sh
[ -f "$check_py" ] || { echo "check-credential-prints: no scripts/rsi/check-credential-prints.py in the tree"; exit 1; }
[ -f "$tests" ] || { echo "check-credential-prints: no scripts/rsi/test-check-credential-prints.sh in the tree"; exit 1; }
scratch=$(mktemp -d)
trap 'python3 -I -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$scratch"' EXIT
roots=""
for root in scripts deploy rsi; do [ -d "$root" ] && roots="$roots $here/$root"; done
rc=0
# shellcheck disable=SC2086
python3 -I "$check_py" $roots >"$scratch/findings" 2>"$scratch/err" || rc=$?
case $rc in
0) ;;
1) sed "s#^$here/##" "$scratch/findings" | head -n 40; tail -n 1 "$scratch/err"; exit 1 ;;
*) echo "check-credential-prints: the checker refused (exit $rc): $(grep -m 1 refused "$scratch/err" || tail -n 1 "$scratch/err")"; exit 1 ;;
esac
if ! bash "$tests" >"$scratch/tests.out" 2>&1; then
    grep -E 'FAIL|refused' "$scratch/tests.out" | head -n 20
    tail -n 1 "$scratch/tests.out"
    exit 1
fi
tail -n 1 "$scratch/err"
tail -n 1 "$scratch/tests.out"
