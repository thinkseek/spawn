#!/bin/sh
# Check 240: run deploy/test-on-landing.sh in a scratch git repo against
# SPAWN_BIN and SPAWN_TEST_DATABASE_URL whenever landing paths differ from base.
# Exit: 0 pass/skipped, 1 fail, 2 harness failure.
set -eu
base=${SPAWN_BASELINE_TREE-}
if [ -n "$base" ] && [ -d "$base" ]; then
    same=1
    for path in deploy/on-landing.sh deploy/test-on-landing.sh deploy/backup/lib.sh \
        crates/spawn-cli/src/main.rs crates/spawn-cli/src/missions.rs crates/spawn-cli/src/integrate.rs \
        crates/spawn-cli/src/integrate crates/spawn-postgres/src crates/spawn-postgres/sql \
        rsi/scenarios/check-on-landing.sh; do
        if [ -e "$path" ] || [ -e "$base/$path" ]; then
            diff -rq -- "$base/$path" "$path" >/dev/null 2>&1 || { same=""; echo "changed against the base: $path"; }
        fi
    done
    if [ -n "$same" ]; then
        echo "check-on-landing: on-landing, its test and the commands it drives are the base's: not run"
        exit 0
    fi
fi

asserted=""
harness() { echo "check-on-landing: harness: $*" >&2; exit 2; }
check_failed() { asserted=1; echo "blackbox: $*" >&2; exit 1; }

for tool in bash git psql jq flock mktemp getent; do
    command -v "$tool" >/dev/null 2>&1 || harness "$tool is not installed"
done
[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "SPAWN_TEST_DATABASE_URL is not set"
tree=$(pwd)
[ -d "$tree/deploy" ] || harness "run from the tree under test: no deploy/ under $tree"
controller=$(cd "$(dirname "$0")/../.." && pwd) || harness "no controller above $0"
[ -f "$controller/scripts/pg-url.sh" ] || harness "no scripts/pg-url.sh in $controller"
# shellcheck source=scripts/pg-url.sh
. "$controller/scripts/pg-url.sh"
server_url=$(pg_url_server "$SPAWN_TEST_DATABASE_URL") || harness "SPAWN_TEST_DATABASE_URL does not parse"

WORK=$(mktemp -d) || harness "mktemp failed"
[ -n "$WORK" ] && [ -d "$WORK" ] || harness "mktemp gave no directory"
finish() {
    rc=$?
    trap - EXIT
    set +e
    python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$WORK"
    if [ "$rc" -eq 0 ]; then exit 0; fi
    if [ "$rc" -eq 1 ] && [ -n "$asserted" ]; then exit 1; fi
    [ "$rc" -eq 2 ] || echo "check-on-landing: harness: unexpected exit $rc" >&2
    exit 2
}
trap finish EXIT
trap 'exit 130' INT TERM

real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
[ -n "$real_home" ] || harness "no home for uid $(id -u)"
case $WORK/ in "$real_home"/*) harness "scratch $WORK is in real home $real_home" ;; esac
mkdir -m 700 "$WORK/home" "$WORK/tmp" "$WORK/repo" || harness "cannot make scratch dirs"

if [ ! -f "$tree/deploy/test-on-landing.sh" ]; then
    echo "check-on-landing: the tree has no deploy/test-on-landing.sh: nothing to check"
    exit 0
fi
for f in deploy/on-landing.sh deploy/backup/lib.sh; do
    [ -f "$tree/$f" ] || check_failed "the tree has no $f (deploy/test-on-landing.sh needs it)"
done

cp -R "$tree/deploy" "$WORK/repo/deploy" || harness "cannot copy deploy/"
(
    cd "$WORK/repo" && HOME=$WORK/home git init -q -b main && HOME=$WORK/home git add -A &&
        HOME=$WORK/home git -c user.name=240 -c user.email=240@spawn.invalid commit -q -m "deploy/"
) >/dev/null 2>&1 || harness "cannot make scratch git repo"
(umask 077 && printf '%s/postgres\n' "$server_url" >"$WORK/test-url") || harness "cannot write test URL file"

status=0
(
    cd "$WORK/repo" && HOME=$WORK/home TMPDIR=$WORK/tmp SPAWN_BIN=$SPAWN_BIN \
        SPAWN_DEPLOY_TEST_URL_FILE=$WORK/test-url bash deploy/test-on-landing.sh
) >"$WORK/test.out" 2>&1 </dev/null || status=$?
last=$(tail -n 1 "$WORK/test.out")
failing=$(grep -m 5 '^FAIL' "$WORK/test.out" | cut -c1-200 | tr '\n' '|' || true)
[ "$status" -ne 2 ] || harness "deploy/test-on-landing.sh exited 2; last line: $last"
[ "$status" -eq 0 ] || check_failed "deploy/test-on-landing.sh exited $status; last: $last; $failing"
[ "$last" = "on-landing: all cases pass" ] || check_failed "unexpected last line: $last"
[ -z "$failing" ] || check_failed "deploy/test-on-landing.sh printed failures: $failing"
passed=$(grep -c '^ok ' "$WORK/test.out" || true)
[ "$passed" -ge 87 ] || check_failed "deploy/test-on-landing.sh ran $passed checks (<87)"
echo "check-on-landing: the tree's landing tick passes its test: $passed checks, $last"
exit 0
