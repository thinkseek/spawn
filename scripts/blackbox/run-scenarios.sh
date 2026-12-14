#!/usr/bin/env bash
# Run black-box scenarios against one built binary in isolated DB/repo/herdr sandboxes.
# usage: SPAWN_PSQL=... SPAWN_PG_BASE=... scripts/blackbox/run-scenarios.sh [pattern]
set -uo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/stage.sh
. "$root/scripts/stage.sh"
# shellcheck source=scripts/blackbox/lib-herdr.sh
. "$root/scripts/blackbox/lib-herdr.sh"
bin=${SPAWN_BIN:-${CARGO_TARGET_DIR:-$root/target}/debug/spawn}
pattern=${1:-*.sh}

[ -x "$bin" ] || { echo "blackbox: no binary at $bin; build it first" >&2; exit 1; }
: "${SPAWN_PSQL:?SPAWN_PSQL is required}"
: "${SPAWN_PG_BASE:?SPAWN_PG_BASE is required}"

run="$$_${RANDOM}${RANDOM}"
passed=0 failed=0 matched=0 failed_names=""

rm_tree() { python3 -I -c 'import shutil, sys; [shutil.rmtree(p, ignore_errors=True) for p in sys.argv[1:] if p]' "$@"; }
drop_database() { sh "$root/scripts/blackbox/scenario-db.sh" drop "$1" >/dev/null 2>&1; return 0; }
cleanup() {
    rm_tree "${work:-}"
    [ -z "${db:-}" ] || drop_database "$db"
    herdr_cleanup
    return 0
}
trap cleanup EXIT

base_path=$PATH
if [ "${SPAWN_TIMING:-}" = adversarial ]; then
    # shellcheck source=scripts/timing/timing.sh
    . "$root/scripts/timing/timing.sh"
fi

echo "blackbox: archive locations: an empty stand-in tool (no credential places) unless a scenario sets its own (SPAWN_GATE_SANDBOX=1; a loop says WARNING when it uses one)"
for scenario in "$root"/scripts/blackbox/scenarios/$pattern; do
    [ -f "$scenario" ] || continue
    matched=$((matched + 1))
    slug=$(basename "$scenario" .sh)
    db="bb_${slug//[^a-zA-Z0-9]/_}_$run"
    work=$(mktemp -d)
    sh "$root/scripts/blackbox/scenario-db.sh" sweep "${db%"$run"}" >/dev/null 2>&1

    if ! $SPAWN_PSQL -d postgres -tA -c "create database $db" >/dev/null 2>&1; then
        stage_emit blackbox fail 0 "$slug (create database)"
        failed=$((failed + 1)); failed_names="$failed_names $slug"; rm_tree "$work"; continue
    fi

    repo=$work/repo.git seed=$work/seed
    git init -q --bare --initial-branch=main "$repo"
    git init -q --initial-branch=main "$seed"
    printf 'base\n' >"$seed/README.md"
    git -C "$seed" add -A
    git -C "$seed" -c user.name=bb -c user.email=bb@localhost commit -qm base
    git -C "$seed" push -q "$repo" main:main
    mkdir -p "$work/ws" "$work/projects"

    cat >"$work/claude" <<'FAKE'
#!/bin/sh
printf 'Welcome to Claude Code\n\n❯ '
while IFS= read -r line; do printf '\necho: %s\n❯ ' "$line"; done
FAKE
    chmod 755 "$work/claude"

    SPAWN_BIN=$bin SPAWN_DATABASE_URL="$SPAWN_PG_BASE/$db" SPAWN_DB_NAME=$db
    SPAWN_GIT_REPO=$repo SPAWN_WORKSPACE_ROOT=$work/ws SPAWN_CLAUDE_PROGRAM=$work/claude
    SPAWN_CLAUDE_PROJECTS=$work/projects SPAWN_WORKER=worker-bb WORK=$work
    herdr_setup "$work" "$slug"
    printf '%s\n' \
        'print("{\"sources\": [], \"entries\": [], \"missing\": [], \"unreadable\": [], \"accepted\": [], \"accepted_paths\": [], \"watch\": [], \"probe\": []}")' \
        >"$work/empty-locations.py"
    SPAWN_GATE_SANDBOX=1 SPAWN_ARCHIVE_LOCATIONS_TOOL=$work/empty-locations.py
    export SPAWN_BIN SPAWN_DATABASE_URL SPAWN_DB_NAME SPAWN_GIT_REPO SPAWN_WORKSPACE_ROOT \
        SPAWN_CLAUDE_PROGRAM SPAWN_CLAUDE_PROJECTS SPAWN_WORKER WORK \
        SPAWN_GATE_SANDBOX SPAWN_ARCHIVE_LOCATIONS_TOOL

    PATH=$base_path timing_out=""
    if [ "${SPAWN_TIMING:-}" = adversarial ]; then
        timing_out=${SPAWN_TIMING_OUT:-$work}/timing-$slug
        if ! timing_enable "$timing_out" "$bin"; then
            stage_emit blackbox fail 0 "$slug (timing)"
            failed=$((failed + 1)); failed_names="$failed_names $slug"
            drop_database "$db"; rm_tree "$work"; continue
        fi
        SPAWN_BIN=$TIMING_SPAWN; export SPAWN_BIN PATH
    fi

    stage_open blackbox "$slug"
    if ( . "$root/scripts/blackbox/assertions.sh"; . "$scenario" ); then
        stage_close ok; passed=$((passed + 1))
    else
        stage_close fail; failed=$((failed + 1)); failed_names="$failed_names $slug"
    fi

    [ -n "$timing_out" ] && timing_report "$timing_out"
    herdr_cleanup; drop_database "$db"; rm_tree "$work"
done

[ "$matched" -gt 0 ] || { echo "blackbox: no scenario matches $pattern" >&2; exit 1; }
echo "blackbox: $passed passed, $failed failed"
[ "$failed" -eq 0 ] || { echo "blackbox: failed:$failed_names"; exit 1; }
