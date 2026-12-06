#!/usr/bin/env bash
# Tests for deploy/backup/pg-client-check.sh (issue #348): the fail-closed
# PG client major-version gate the backup verify/drill units run as
# ExecStartPre. Fake pg_dump/pg_restore/psql stand in for the PG client;
# no PostgreSQL, docker or network is needed. Everything lives in a mktemp
# directory removed with Python shutil (the task's no-rm-rf hygiene rule).
#
#   bash deploy/backup/test-pg-client-check.sh
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
check=$here/pg-client-check.sh

failures=0
passed=0
pass() { printf 'ok   %s\n' "$1"; passed=$((passed + 1)); }
fail() { printf 'FAIL %s\n' "$1" >&2; failures=$((failures + 1)); }
# run_check <env assignments...> -- <args...> : runs the gate with the given
# environment prefix; rc in check_rc, output in $scratch/check.{out,err}.
check_rc=0
run_check() {
  local -a envs=()
  while [ "$#" -gt 0 ] && [ "$1" != -- ]; do envs+=("$1"); shift; done
  [ "$#" -gt 0 ] && shift
  set +e
  env "${envs[@]}" bash "$check" "$@" >"$scratch/check.out" 2>"$scratch/check.err"
  check_rc=$?
  set -e
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/test-pg-client-check.XXXXXX")
check_out=$scratch/check.out
check_err=$scratch/check.err
cleanup() {
  python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$scratch" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

# make_fake_pg_bin <dir> <version-string>: three executable fake client
# tools that report FAKE_PG_VERSION (inherited from the gate's environment).
make_fake_pg_bin() {
  local dir=$1 ver=$2 tool
  mkdir -p "$dir"
  for tool in pg_dump pg_restore psql; do
    cat >"$dir/$tool" <<EOF
#!/bin/sh
echo "\$(basename "\$0") (PostgreSQL) $ver"
EOF
    chmod 0755 "$dir/$tool"
  done
}

# 1. PG17 client passes (plain and Debian-suffixed version strings).
bin17=$scratch/pg17-bin
make_fake_pg_bin "$bin17" '17.5'
run_check "SPAWN_BACKUP_PG_BIN=$bin17" "FAKE_PG_VERSION=17.5" --
if [ "$check_rc" -eq 0 ] && grep -q "PostgreSQL client major >= 17 verified" "$check_out"; then
  pass "PG 17.5 client passes the default >=17 gate"
else
  fail "PG 17.5 should pass (rc=$check_rc): $(cat "$check_err")"
fi

bin17deb=$scratch/pg17-deb-bin
make_fake_pg_bin "$bin17deb" '17.5 (Debian 17.5-1.pgdg12+1)'
run_check "SPAWN_BACKUP_PG_BIN=$bin17deb" --
if [ "$check_rc" -eq 0 ] && grep -q "pg_dump major 17 ok" "$check_out"; then
  pass "Debian-suffixed PG17 version parses to major 17 and passes"
else
  fail "Debian PG17 string should pass (rc=$check_rc): $(cat "$check_err")"
fi

# 2. Older clients fail closed with exit 2 and an actionable PG17 message.
bin16=$scratch/pg16-bin
make_fake_pg_bin "$bin16" '16.4'
run_check "SPAWN_BACKUP_PG_BIN=$bin16" --
if [ "$check_rc" -eq 2 ] && grep -q "require major >= 17" "$check_err" &&
   grep -q "PG17 client compatibility" "$check_err"; then
  pass "PG 16.4 client fails with exit 2 and the PG17 compatibility message"
else
  fail "PG 16.4 should fail rc=2 with guidance (rc=$check_rc): $(cat "$check_err")"
fi

bin15=$scratch/pg15-bin
make_fake_pg_bin "$bin15" '15.10'
run_check "SPAWN_BACKUP_PG_BIN=$bin15" --
[ "$check_rc" -eq 2 ] && pass "PG 15 client fails the gate" ||
  fail "PG 15 should fail (rc=$check_rc)"

# 3. Newer majors pass; the minimum is configurable.
bin18=$scratch/pg18-bin
make_fake_pg_bin "$bin18" '18.0'
run_check "SPAWN_BACKUP_PG_BIN=$bin18" --
[ "$check_rc" -eq 0 ] && pass "PG 18 client passes the >=17 gate" ||
  fail "PG 18 should pass (rc=$check_rc): $(cat "$check_err")"

run_check "SPAWN_BACKUP_PG_BIN=$bin17" "SPAWN_BACKUP_PG_MIN_MAJOR=18" --
if [ "$check_rc" -eq 2 ] && grep -q "require major >= 18" "$check_err"; then
  pass "SPAWN_BACKUP_PG_MIN_MAJOR=18 raises the bar and PG17 fails"
else
  fail "min-major override should make PG17 fail (rc=$check_rc): $(cat "$check_err")"
fi

run_check "SPAWN_BACKUP_PG_BIN=$bin17" "SPAWN_BACKUP_PG_MIN_MAJOR=notanint" --
[ "$check_rc" -eq 2 ] && pass "non-integer SPAWN_BACKUP_PG_MIN_MAJOR refused with exit 2" ||
  fail "bad min major should exit 2 (rc=$check_rc)"

# 4. A bin dir missing one of the three tools fails naming it.
binpartial=$scratch/pg-partial-bin
mkdir -p "$binpartial"
cat >"$binpartial/pg_dump" <<'EOF'
#!/bin/sh
echo "pg_dump (PostgreSQL) 17.5"
EOF
chmod 0755 "$binpartial/pg_dump"
cat >"$binpartial/psql" <<'EOF'
#!/bin/sh
echo "psql (PostgreSQL) 17.5"
EOF
chmod 0755 "$binpartial/psql"
run_check "SPAWN_BACKUP_PG_BIN=$binpartial" --
if [ "$check_rc" -eq 2 ] && grep -q "pg_restore" "$check_err"; then
  pass "missing pg_restore in SPAWN_BACKUP_PG_BIN fails closed naming the tool"
else
  fail "partial client dir should fail naming pg_restore (rc=$check_rc): $(cat "$check_err")"
fi

# 5. A SPAWN_BACKUP_PG_BIN path that does not exist fails closed.
run_check "SPAWN_BACKUP_PG_BIN=$scratch/does-not-exist-pg" --
[ "$check_rc" -eq 2 ] && pass "nonexistent SPAWN_BACKUP_PG_BIN fails with exit 2" ||
  fail "nonexistent bin dir should fail (rc=$check_rc)"

# 6. Versioned-directory discovery via the test seam: a fake
#    <root>/usr/lib/postgresql/17/bin tree is selected as the newest major
#    without SPAWN_BACKUP_PG_BIN. PATH is stripped of any real pg_dump.
disc_root=$scratch/disc-root
make_fake_pg_bin "$disc_root/usr/lib/postgresql/17/bin" '17.2'
make_fake_pg_bin "$disc_root/usr/lib/postgresql/16/bin" '16.9'
empty_path=$scratch/empty-path
mkdir -p "$empty_path"
run_check "SPAWN_PG_VERSIONED_GLOBS=$disc_root/usr/lib/postgresql/*/bin" \
  "PATH=$empty_path:/usr/bin:/bin" --
if [ "$check_rc" -eq 0 ] && grep -q "in $disc_root/usr/lib/postgresql/17/bin" "$check_out"; then
  pass "versioned-glob discovery selects the newest (17) client bin dir"
else
  fail "discovery should pick PG17 and pass (rc=$check_rc): $(cat "$check_err")$(cat "$check_out")"
fi

# Discovery with only an older versioned dir fails the major gate.
disc_old=$scratch/disc-old-root
make_fake_pg_bin "$disc_old/usr/pgsql-16/bin" '16.9'
run_check "SPAWN_PG_VERSIONED_GLOBS=$disc_old/usr/pgsql-*/bin" \
  "PATH=$empty_path:/usr/bin:/bin" --
[ "$check_rc" -eq 2 ] && grep -q "major 16" "$check_err" &&
  pass "discovered PG16 versioned dir is rejected by the >=17 gate" ||
  fail "discovered PG16 should fail (rc=$check_rc): $(cat "$check_err")"

# 7. Static contract: the gate is the ExecStartPre the six verify/drill
#    units wire, and the script is shellcheck-error-clean (run by the task
#    gate separately; here just confirm the shipped units reference it).
repo_root=$(cd "$here/../.." && pwd)
wired=0
for u in spawn-backup-verify.service spawn-backup-restore-drill.service \
  spawn-backup-restore-drill-controllers.service spawn-backup-restore-drill-missions.service \
  spawn-backup-restore-drill-sync.service spawn-backup-restore-drill-transcripts.service; do
  if grep -q "ExecStartPre=.*deploy/backup/pg-client-check.sh" "$repo_root/deploy/systemd/$u"; then
    wired=$((wired + 1))
  fi
done
[ "$wired" -eq 6 ] && pass "all six verify/drill units run pg-client-check.sh as ExecStartPre" ||
  fail "expected 6 units wired to pg-client-check.sh, found $wired"

echo "test-pg-client-check: $passed passed, $failures failed"
[ "$failures" = 0 ] && echo "test-pg-client-check: all cases pass"
[ "$failures" = 0 ]
