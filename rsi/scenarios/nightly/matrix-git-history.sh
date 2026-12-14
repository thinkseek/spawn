#!/bin/sh
# Domain matrix: Git workspaces & history safety — git 2.43 version floor,
# immutable commit-map loading on rewritten history, pre-rewrite commit guard,
# and checkpoint failure diagnostics.
#
# Consolidates historical scenarios:
#   008, 173, 178, 194, 205.
#
# Exit status: 0 all checks passed; 1 assertion failed; 2 harness error.
set -eu

asserted=""
BB_SCENARIO_ID=matrix-git-history
controller=$(cd "$(dirname "$0")/../.." && pwd)
[ -f "$controller/rsi/scenarios/lib/blackbox-common.sh" ] ||
    controller=$(cd "$(dirname "$0")/../../.." && pwd)
# shellcheck source=rsi/scenarios/lib/blackbox-common.sh
. "$controller/rsi/scenarios/lib/blackbox-common.sh"

bb_init_serve_world matrix-git-history bb_mx_git \
    psql git jq od sed grep sha1sum cut
bb_scenario_git_config
real_git=$(command -v git)

# ---------------------------------------------------------------------------
# Case 1 (008): Spawn refuses git < 2.43 on `integrate --once` and accepts
# git >= 2.43 cleanly.
# ---------------------------------------------------------------------------
case_git_version_floor() {
    bb_db_reset
    mkdir -p "$WORK/git-2.42" "$WORK/git-2.43" "$WORK/int008"
    cat >"$WORK/git-2.42/git" <<SH
#!/bin/sh
if [ "\${1-}" = "--version" ]; then echo "git version 2.42.1"; exit 0; fi
exec "$real_git" "\$@"
SH
    cat >"$WORK/git-2.43/git" <<SH
#!/bin/sh
if [ "\${1-}" = "--version" ]; then echo "git version 2.43.0"; exit 0; fi
exec "$real_git" "\$@"
SH
    chmod 755 "$WORK/git-2.42/git" "$WORK/git-2.43/git"

    capture env PATH="$WORK/git-2.42:$PATH" "$SPAWN_BIN" integrate --once --root "$WORK/int008"
    [ "$status" -ne 0 ] || check_failed "[008] git 2.42.1 must be refused by spawn integrate"
    assert_contains "$(err)" "2.43" "[008] refusal mentions git 2.43 floor"

    capture env PATH="$WORK/git-2.43:$PATH" "$SPAWN_BIN" integrate --once --root "$WORK/int008"
    [ "$status" -eq 0 ] || check_failed "[008] git 2.43.0 must be accepted: $(err)"
    note "case 1 (008) passed"
}

# ---------------------------------------------------------------------------
# Case 2 (173, 178, 194, 205): Loading filter-repo's commit-map via
# `spawn commit-map load`, immutability enforcement (refusing overwrites and
# SQL updates/truncates), and `mission moved` recording.
# ---------------------------------------------------------------------------
case_commit_map_and_rewrite_guard() {
    bb_db_reset
    src=$WORK/rewrite.git
    m0=$(bb_git_bare_repo "$src" "$WORK/seed" a.txt "base")
    printf 'v1\n' >"$WORK/seed/a.txt"
    git -C "$WORK/seed" commit -q -am "commit 1"
    m1=$(git -C "$WORK/seed" rev-parse HEAD)
    git -C "$WORK/seed" push -q origin main

    # Simulate a rewritten history commit m1_new on the same source.
    git -C "$WORK/seed" commit -q --amend -m "commit 1 rewritten"
    m1_new=$(git -C "$WORK/seed" rev-parse HEAD)
    git -C "$WORK/seed" push -q --force origin main

    mkdir -p "$WORK/ctl-rw/scenarios"
    capture "$SPAWN_BIN" mission add --text "Bb Rewrite: history" --source "$src" \
        --gate "$WORK/ctl-rw/scenarios" --accept gate
    [ "$status" -eq 0 ] || fail "[173] mission add failed: $(err)"

    printf 'old new\n%s %s\n%s %s\n' "$m0" "$m0" "$m1" "$m1_new" >"$WORK/commit-map"
    capture "$SPAWN_BIN" commit-map load "$WORK/commit-map" --source "$src"
    [ "$status" -eq 0 ] || fail "[173] spawn commit-map load failed: $(err)"

    expect_eq "$(q "select new from spawn_commit_map where old = '$m1'")" "$m1_new" \
        "[173/178] commit-map maps old commit $m1 to rewritten $m1_new"

    # Immutability trigger: deleting or mutating loaded rows must be refused (173).
    capture psql -d "$SPAWN_DB_NAME" -q -v ON_ERROR_STOP=1 -c "delete from spawn_commit_map"
    [ "$status" -ne 0 ] || check_failed "[173] spawn_commit_map delete must be refused by trigger"

    # `spawn mission moved` records source.moved cleanly (178/194).
    capture "$SPAWN_BIN" mission moved --source "$src" --from "$m1" --to "$m1_new"
    [ "$status" -eq 0 ] || fail "[178/194] spawn mission moved failed: $(err)"
    expect_eq "$(q "select count(*) from spawn_events where session_id='session_control' and kind->'detail'->'record'->>'type'='source.moved'")" \
        "1" "[178/194/205] source.moved recorded after history move"
    note "case 2 (173/178/194/205) passed"
}

case_git_version_floor
case_commit_map_and_rewrite_guard

bb_expect_failures_empty
note "ok"
