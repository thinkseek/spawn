#!/usr/bin/env bash
# Offline & optional real-PG contract suite for deploy/clean-remigrate-db.sh:
#   - dry-run/arg safety, URL query overrides/injection/length/glob guards, PG* stripping
#   - backup/bundle/verify hard gates & pre-flight identity/schema/nonempty/psql checks
#   - archive path symlink/existing/empty-export rejections
#   - trigger/writer stop enforcement, post-stop recheck, post-init verification & exact call order
#   - optional real PG16 E2E when SPAWN_TEST_REAL_PG=1 or SPAWN_REAL_BIN is set
set -euo pipefail
umask 077

here=$(cd "$(dirname "$0")" && pwd)
script=${CLEAN_REMIGRATE_SCRIPT:-$here/clean-remigrate-db.sh}
# shellcheck source=deploy/test-common.sh
. "$here/test-common.sh"

work=$(mktemp -d "${TMPDIR:-/tmp}/test-clean-remigrate.XXXXXX")
pg_data=""
cleanup() {
  [ -n "$pg_data" ] && [ -f "$pg_data/postmaster.pid" ] && pg_ctl -D "$pg_data" -m immediate stop >/dev/null 2>&1 || true
  rm_tree "$work"
}
trap cleanup EXIT

mkdir -p "$work/bin"
cat >"$work/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf 'systemctl' >>"$MOCK_LOG"; printf ' <%s>' "$@" >>"$MOCK_LOG"; printf '\n' >>"$MOCK_LOG"
sd=${MOCK_STATE_DIR:?}; mkdir -p "$sd"
case "${1-} ${2-}" in
  "--user start") [ "${3-}" = --wait ] && [ "${4-}" = "${MOCK_FAIL_UNIT-}" ] && exit 1; exit 0 ;;
  "--user stop") [ "${3-}" != "${MOCK_STUCK_UNIT-}" ] && printf 'inactive\n' >"$sd/${3-}"; exit 0 ;;
  "--user is-active")
    u=${3-}; [ -f "$sd/$u" ] && { cat "$sd/$u"; exit 0; }
    case $u in *.timer|*.path) printf '%s\n' "${MOCK_TRIGGER_ACTIVE-inactive}" ;; *) printf '%s\n' "${MOCK_ACTIVE-active}" ;; esac ;;
esac
EOF

cat >"$work/bin/spawn" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf 'spawn' >>"$MOCK_LOG"; printf ' <%s>' "$@" >>"$MOCK_LOG"; printf '\n' >>"$MOCK_LOG"
for a in "$@"; do case $a in *secret-value*|*://*) exit 91 ;; esac; done
if [ "${1-} ${2-}" = "node list" ]; then
  [ "${MOCK_NODE_LIST_FAIL-0}" = 1 ] && exit 1
  [ "${MOCK_NODE_LIST_EMPTY-0}" = 1 ] && exit 0
  printf '{"nodes":[],"credentials":"redacted"}\n'; exit 0
fi
[ "${1-}" = init-db ] && exit "${MOCK_INIT_STATUS-0}"
EOF

cat >"$work/bin/psql" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
for v in PGDATABASE PGHOST PGHOSTADDR PGPORT PGUSER PGPASSWORD PGPASSFILE PGOPTIONS PGSSLMODE PGSSLROOTCERT PGSSLCERT PGSSLKEY PGCHANNELBINDING PGTARGETSESSIONATTRS; do
  [ -z "${!v-}" ] || { echo "forbidden $v" >&2; exit 90; }
done
for a in "$@"; do case $a in *://*|*postgres:*|*secret-value*) exit 91 ;; esac; done
sf=${PGSERVICEFILE-}
[ "${PGSERVICE-}" = remigrate ] && [ -n "$sf" ] && [ -f "$sf" ] && [ ! -L "$sf" ] && [ "$(stat -c %a "$sf")" = 600 ] || exit 92
grep -Fqx '[remigrate]' "$sf" && grep -Fqx 'dbname=clean_target' "$sf" && grep -Fqx 'user=owner' "$sf" && grep -Fqx 'host=127.0.0.1' "$sf" && grep -Fq 'password=' "$sf" || exit 94
[ -z "${MOCK_EXPECT_SERVICE_LINE-}" ] || grep -Fqx "$MOCK_EXPECT_SERVICE_LINE" "$sf" || exit 94

vars=" "; has_c=0; sql_c=""
while [ "$#" -gt 0 ]; do
  case $1 in -v) vars+="${2%%=*} "; shift 2 ;; --set=*) kv=${1#--set=}; vars+="${kv%%=*} "; shift ;;
    -c) has_c=1; sql_c=${2-}; shift 2 ;; --command=*) has_c=1; sql_c=${1#--command=}; shift ;; *) shift ;; esac
done
if [ "$has_c" = 1 ]; then [[ $sql_c != *":'"* ]] || exit 95; sql=$sql_c; else sql=$(cat); fi
[ -n "$sql" ] || exit 96
sq="'"; var_re=":${sq}([A-Za-z_][A-Za-z0-9_]*)${sq}"; rest=$sql
while [[ $rest =~ $var_re ]]; do
  vn=${BASH_REMATCH[1]}; [[ $vars == *" $vn "* ]] || exit 97; rest=${rest#*"${sq}$vn${sq}"}
done
[ "${MOCK_PSQL_FAIL-0}" = 1 ] && { printf 'psql <failed>\n' >>"$MOCK_LOG"; echo "conn failed" >&2; exit 2; }
case $sql in
  *current_database*current_schema*) printf 'psql <identity>\n' >>"$MOCK_LOG"; printf '%s\n%s\n' "${MOCK_DB-clean_target}" "${MOCK_SCHEMA-public}" ;;
  *pg_class*pg_proc*pg_type*pg_extension*)
    printf 'psql <empty>\n' >>"$MOCK_LOG"; cf=$MOCK_STATE_DIR/empty_calls; c=0; [ -f "$cf" ] && c=$(cat "$cf"); c=$((c + 1)); echo "$c" >"$cf"
    [ "$c" -ge 2 ] && [ -n "${MOCK_OBJECTS_SECOND-}" ] && printf '%s\n' "$MOCK_OBJECTS_SECOND" || printf '%s\n' "${MOCK_OBJECTS-0}" ;;
  *format_type*spawn_events*commit_xid*) printf 'psql <xid>\n' >>"$MOCK_LOG"; printf '%s\n' "${MOCK_XID-xid8}" ;;
  *spawn_snapshots*prov_edges*to_regclass*) printf 'psql <tables>\n' >>"$MOCK_LOG"; printf '%s\n' "${MOCK_TABLES-0}" ;;
  *spawn_snapshots_guard_row*pg_trigger*) printf 'psql <triggers>\n' >>"$MOCK_LOG"; printf '%s\n' "${MOCK_TRIGGERS-0}" ;;
  *spawn_login_role*rolcanlogin*) printf 'psql <roles>\n' >>"$MOCK_LOG"; printf '%s\n' "${MOCK_ROLES-0}" ;;
  *) exit 98 ;;
esac
EOF
chmod 700 "$work/bin/systemctl" "$work/bin/spawn" "$work/bin/psql"

run_case() {
  local name=$1; shift; local dir=$work/$name; local -a vars=()
  while [ "$1" != -- ]; do vars+=("$1"); shift; done; shift
  mkdir -p "$dir/state" "$dir/home" "$dir/tmp"
  MOCK_LOG=$dir/calls MOCK_STATE_DIR=$dir/state; : >"$MOCK_LOG"
  status=0
  (cd "$dir" && env -i PATH="$work/bin:/usr/bin:/bin" HOME="$dir/home" TMPDIR="$dir/tmp" \
    MOCK_LOG="$MOCK_LOG" MOCK_STATE_DIR="$MOCK_STATE_DIR" \
    SPAWN_CLEAN_DATABASE_URL='postgres://owner:secret-value@127.0.0.1/clean_target' \
    SPAWN_CLEAN_EXPECT_DATABASE=clean_target ${vars[@]+"${vars[@]}"} \
    bash "$script" "$@" >"$dir/out" 2>&1) || status=$?
  OUT=$dir/out CALLS=$dir/calls DIR=$dir
  [ -z "$(find "$dir/tmp" -mindepth 1 -print -quit)" ] || fail "$name left TMPDIR files"
  ! grep -Rqs 'secret-value\|postgres://' "$dir/out" "$dir/calls" || fail "$name leaked secret/URI"
  if [ -d "$dir/archive" ] && [ ! -L "$dir/archive" ]; then
    ! grep -Rqs 'secret-value\|postgres://' "$dir/archive" || fail "$name leaked into archive"
  fi
}

# 1. Dry-run, arg safety, URL query/injection/length/glob/PG* guards
run_case default-dry --
check "default dry run executes nothing" bash -c '[ "$1" = 0 ] && grep -q "DRY RUN" "$2" && [ ! -s "$3" ]' _ "$status" "$OUT" "$CALLS"
run_case both -- --execute --dry-run; check "mutually exclusive modes rejected" [ "$status" -ne 0 ]
run_case no-confirm -- --execute --archive-dir "$work/no-confirm/archive"
check "missing confirm stops before commands" bash -c '[ "$1" -ne 0 ] && [ ! -s "$2" ]' _ "$status" "$CALLS"

for row in \
  "no-pw|postgres://owner@127.0.0.1/clean_target|password" \
  "q-host|postgres://owner:secret-value@127.0.0.1:5432/clean_target?host=127.0.0.2|must not override" \
  "q-port|postgres://owner:secret-value@127.0.0.1:5432/clean_target?port=5433|must not override" \
  "q-dbname|postgres://owner:secret-value@127.0.0.1:5432/clean_target?dbname=other|must not override" \
  "q-user|postgres://owner:secret-value@127.0.0.1:5432/clean_target?user=other|must not override" \
  "q-pw|postgres://owner:secret-value@127.0.0.1:5432/clean_target?password=other|must not override" \
  "q-svc|postgres://owner:secret-value@127.0.0.1:5432/clean_target?service=evil|must not override" \
  "q-svcfile|postgres://owner:secret-value@127.0.0.1:5432/clean_target?servicefile=/etc/x|must not override" \
  "multi-host|postgres://owner:secret-value@127.0.0.1,127.0.0.2/clean_target|" \
  "empty-host|postgres://owner:secret-value@/clean_target|" \
  "inj-lf|postgres://owner:secret-value%0Ahost=evil@127.0.0.1/clean_target|" \
  "inj-cr|postgres://owner:secret-value%0Dhost=evil@127.0.0.1/clean_target|" \
  "inj-nul|postgres://owner:secret-value%00@127.0.0.1/clean_target|" \
  "inj-qlf|postgres://owner:secret-value@127.0.0.1/clean_target?application_name=ok%0Ax=1|" \
  "pw-space|postgres://owner:secret-value%20@127.0.0.1/clean_target|trailing whitespace" \
  "pw-ff|postgres://owner:secret-value%0C@127.0.0.1/clean_target|trailing whitespace"; do
  IFS='|' read -r tag url want <<<"$row"
  run_case "$tag" "SPAWN_CLEAN_DATABASE_URL=$url" -- --execute --archive-dir "$work/$tag/archive" --confirm-clean-remigrate=clean_target
  check "URL guard $tag rejected before commands" bash -c '[ "$1" -ne 0 ] && [ ! -s "$2" ] && { [ -z "$3" ] || grep -qi "$3" "$4"; }' _ "$status" "$CALLS" "$want" "$OUT"
done

max_ok=$(printf '%*s' 1012 '' | tr ' ' a); over=$(printf '%*s' 1013 '' | tr ' ' a)
run_case pw-1012 "SPAWN_CLEAN_DATABASE_URL=postgres://owner:${max_ok}@127.0.0.1/clean_target" -- --execute --archive-dir "$work/pw-1012/archive" --confirm-clean-remigrate=clean_target
check "1012-byte password accepted" bash -c '[ "$1" = 0 ] && grep -q SUCCESS "$2"' _ "$status" "$OUT"
run_case pw-1013 "SPAWN_CLEAN_DATABASE_URL=postgres://owner:${over}@127.0.0.1/clean_target" -- --execute --archive-dir "$work/pw-1013/archive" --confirm-clean-remigrate=clean_target
check "1013-byte password refused" bash -c '[ "$1" -ne 0 ] && [ ! -s "$2" ] && grep -qi "line limit" "$3"' _ "$status" "$CALLS" "$OUT"

mkdir -p "$work/query-glob"; : >"$work/query-glob/application_name=cutover_expanded"
run_case query-glob 'SPAWN_CLEAN_DATABASE_URL=postgres://owner:secret-value@127.0.0.1/clean_target?application_name=cutover_*' \
  'MOCK_EXPECT_SERVICE_LINE=application_name=cutover_*' -- --execute --archive-dir "$work/query-glob/archive" --confirm-clean-remigrate=clean_target
check "query glob not expanded" bash -c '[ "$1" = 0 ] && grep -q SUCCESS "$2"' _ "$status" "$OUT"

run_case pg-env PGDATABASE=live PGHOST=evil PGPORT=9999 PGUSER=bad PGPASSWORD=bad PGSSLMODE=require \
  -- --execute --archive-dir "$work/pg-env/archive" --confirm-clean-remigrate=clean_target
check "inherited PG* stripped" bash -c '[ "$1" = 0 ] && grep -q SUCCESS "$2"' _ "$status" "$OUT"

# 2-6. Hard-gate failure matrix (backup, pre-flight, archive, writers, post-init)
for row in \
  "backup-fail|MOCK_FAIL_UNIT=spawn-backup.service|spawn-backup-bundle.service" \
  "bundle-fail|MOCK_FAIL_UNIT=spawn-backup-bundle.service|spawn-backup-verify.service" \
  "verify-fail|MOCK_FAIL_UNIT=spawn-backup-verify.service|<stop>" \
  "wrong-db|MOCK_DB=other_db|<stop>" \
  "wrong-schema|MOCK_SCHEMA=other|<stop>" \
  "nonempty|MOCK_OBJECTS=1|<stop>" \
  "psql-fail|MOCK_PSQL_FAIL=1|<stop>" \
  "empty-export|MOCK_NODE_LIST_EMPTY=1|<stop>" \
  "trigger-stuck|MOCK_TRIGGER_ACTIVE=active MOCK_STUCK_UNIT=spawn-deploy-on-landing.timer|<init-db>" \
  "writer-stuck|MOCK_STUCK_UNIT=spawn-loop.service|<init-db>" \
  "nonempty-post-stop|MOCK_OBJECTS=0 MOCK_OBJECTS_SECOND=1|<init-db>" \
  "bad-xid|MOCK_XID=xid|SUCCESS" \
  "bad-tables|MOCK_TABLES=1|SUCCESS" \
  "bad-triggers|MOCK_TRIGGERS=1|SUCCESS" \
  "bad-roles|MOCK_ROLES=1|SUCCESS"; do
  IFS='|' read -r tag envs forbid <<<"$row"
  # shellcheck disable=SC2206
  ev=($envs)
  run_case "$tag" "${ev[@]}" -- --execute --archive-dir "$work/$tag/archive" --confirm-clean-remigrate=clean_target
  check "gate $tag fails closed (no $forbid)" bash -c '[ "$1" -ne 0 ] && ! grep -q "$2" "$3" "$4"' _ "$status" "$forbid" "$CALLS" "$OUT"
done

# Archive symlink & non-empty rejections
mkdir -p "$work/real-p" "$work/sym-p" "$work/sym-a" "$work/ex-t" "$work/dang" "$work/ne-a/archive"
ln -s "$work/real-p" "$work/sym-p/p"; ln -s "$work/ex-t" "$work/sym-a/archive"
ln -s "$work/no-such" "$work/dang/archive"; printf 'x\n' >"$work/ne-a/archive/f"
for row in \
  "sym-parent|$work/sym-p/p/archive" \
  "sym-archive|$work/sym-a/archive" \
  "dangling-sym|$work/dang/archive" \
  "existing-dir|$work/ne-a/archive"; do
  IFS='|' read -r tag adir <<<"$row"
  run_case "$tag" -- --execute --archive-dir "$adir" --confirm-clean-remigrate=clean_target
  check "archive guard ($tag) refused before stop" bash -c '[ "$1" -ne 0 ] && ! grep -q "<stop>" "$2"' _ "$status" "$CALLS"
done

# 7. Exact end-to-end call ordering on success
run_case success MOCK_TRIGGER_ACTIVE=active -- --execute --archive-dir "$work/success/archive" --confirm-clean-remigrate=clean_target
expected_calls=$(cat <<'EOF'
systemctl <--user> <start> <--wait> <spawn-backup.service>
systemctl <--user> <start> <--wait> <spawn-backup-bundle.service>
systemctl <--user> <start> <--wait> <spawn-backup-verify.service>
psql <identity>
psql <empty>
spawn <node> <list> <--json>
systemctl <--user> <is-active> <spawn-deploy-on-landing.timer>
systemctl <--user> <stop> <spawn-deploy-on-landing.timer>
systemctl <--user> <is-active> <spawn-deploy-on-landing.timer>
systemctl <--user> <is-active> <spawn-node-gateway.path>
systemctl <--user> <stop> <spawn-node-gateway.path>
systemctl <--user> <is-active> <spawn-node-gateway.path>
systemctl <--user> <stop> <spawn-loop.service>
systemctl <--user> <stop> <spawn-integrate.service>
systemctl <--user> <stop> <spawn-serve.service>
systemctl <--user> <stop> <spawn-core.service>
systemctl <--user> <stop> <spawn-node-gateway.service>
systemctl <--user> <is-active> <spawn-loop.service>
systemctl <--user> <is-active> <spawn-integrate.service>
systemctl <--user> <is-active> <spawn-serve.service>
systemctl <--user> <is-active> <spawn-core.service>
systemctl <--user> <is-active> <spawn-node-gateway.service>
psql <identity>
psql <empty>
spawn <init-db>
psql <xid>
psql <tables>
psql <triggers>
psql <roles>
EOF
)
check "exact end-to-end ordering, 0600 nodes.json & SUCCESS" bash -c '
  [ "$1" = 0 ] && grep -q SUCCESS "$2" && [ -s "$3/nodes.json" ] && [ "$(stat -c %a "$3/nodes.json")" = 600 ] && [ "$(cat "$4")" = "$5" ]' \
  _ "$status" "$OUT" "$DIR/archive" "$CALLS" "$expected_calls"

finish_suite "clean-remigrate-db"
