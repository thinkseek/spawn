#!/usr/bin/env bash
# Bi-directional cold-start drill on disposable PostgreSQL clusters:
#   1. legacy: seed active missions/events/queue + init-db + fingerprint
#   2. forward: pg_dump -Fc + AES256 gpg seal + clean-remigrate-db.sh --execute + gc
#   3. reverse: wipe legacy, restore archive onto fresh cluster + init-db + row/privilege parity
#   4. zero credential/URL leakage across drill outputs
set -euo pipefail
umask 077
while IFS= read -r v; do unset "$v"; done < <(compgen -e PG)

PROG=test-coldstart-restore
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=deploy/backup/lib.sh
. "$here/backup/lib.sh"
# shellcheck source=deploy/test-common.sh
. "$here/test-common.sh"

CLEAN_SCRIPT=${CLEAN_REMIGRATE_SCRIPT:-$here/clean-remigrate-db.sh}
EVENTS=${SPAWN_DRILL_EVENTS:-20000}
LIFETIME=${SPAWN_DRILL_LIFETIME:-3600}
DB=spawn OWNER=spawn_owner ADMIN=drill_admin GC_OUTPUT_MAX=65536
LOGIN_BASES=(spawn_supervisor spawn_reader spawn_human spawn_node_gateway)

[[ $EVENTS =~ ^[1-9][0-9]*$ ]] || die "SPAWN_DRILL_EVENTS must be positive"
[[ $LIFETIME =~ ^[1-9][0-9]*$ ]] || die "SPAWN_DRILL_LIFETIME must be whole seconds"
[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || die "set executable SPAWN_BIN"
[ -f "$CLEAN_SCRIPT" ] || die "missing $CLEAN_SCRIPT"
[ -z "${SPAWN_DRILL_PG_BIN-}" ] || PATH=$SPAWN_DRILL_PG_BIN:$PATH
need_tools initdb postgres pg_ctl pg_isready psql pg_dump pg_restore timeout setsid gpg gpgconf ps sha256sum awk sort diff cmp find od tr stat
[ -n "${EPOCHREALTIME-}" ] || die "bash 5+ required"

work= sockets= secrets= GNUPGHOME=
declare -A PORT PID
alive() { local s; s=$(ps -o stat= -p "$1" 2>/dev/null) || return 1; [[ $s != Z* ]]; }
stop_pg() {
  local role=$1 data=$work/pg/$1/data pid=${PID[$1]-}
  [ -n "$pid" ] || return 0
  [ ! -f "$data/postmaster.pid" ] || pg_ctl -D "$data" -m immediate -w -t 20 stop >/dev/null 2>&1 || true
  for _ in $(seq 40); do alive "$pid" || break; sleep 0.25; done
  if alive "$pid"; then kill -KILL -- "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true; fi
  wait "$pid" 2>/dev/null || true
  unset 'PID[$role]' 'PORT[$role]'
}
cleanup() {
  local role
  if [ -n "$GNUPGHOME" ] && [ -d "$GNUPGHOME" ]; then
    gpgconf --homedir "$GNUPGHOME" --kill gpg-agent >/dev/null 2>&1 || true
    gpgconf --homedir "$GNUPGHOME" --remove-socketdir >/dev/null 2>&1 || true
  fi
  for role in "${!PID[@]}"; do stop_pg "$role"; done
  rm_tree "$sockets" "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

work=$(mktemp -d "${TMPDIR:-/tmp}/coldstart-drill.XXXXXX")
sockets=$(mktemp -d /tmp/csd.XXXXXX)
secrets=$work/secrets; mkdir -m 700 "$secrets" "$sockets/gnupg"
export GNUPGHOME=$sockets/gnupg
mkdir -p "$work/fp" "$work/archive-store" "$work/bin" "$work/systemctl-state" "$work/home" "$work/tmp" "$work/rsi"
now_ms() { local t=${EPOCHREALTIME/[.,]/}; printf '%s' "$((t / 1000))"; }
secs() { awk -v ms="$1" 'BEGIN { printf "%.3f", ms / 1000 }'; }

free_port() { python3 -I -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'; }
new_secret() { od -An -tx1 -N16 /dev/urandom | tr -d ' \n' >"$1"; }
dsn() { local -; set +x; printf 'postgres://%s:%s@127.0.0.1:%s/%s?sslmode=disable' "$OWNER" "$(<"$secrets/$1.owner")" "${PORT[$1]}" "$DB"; }
create_owner() {
  local -; set +x
  printf "create role %s login nosuperuser createrole nocreatedb password '%s';\ncreate database %s owner %s;\n" "$OWNER" "$(<"$secrets/$1.owner")" "$DB" "$OWNER" |
    psql -XAtq -v ON_ERROR_STOP=1 -h "$2" -p "$3" -U "$ADMIN" -d postgres >/dev/null
}
start_pg() {
  local role=$1 dir=$work/pg/$1 sock=$sockets/$1 port pid
  new_secret "$secrets/$role.su"; new_secret "$secrets/$role.owner"
  mkdir -p "$dir" "$sock"; chmod 700 "$dir" "$sock"
  initdb -D "$dir/data" -U "$ADMIN" --auth-local=trust --auth-host=scram-sha-256 --pwfile="$secrets/$role.su" --encoding=UTF8 --locale=C >"$dir/initdb.log" 2>&1 || die "initdb $role failed"
  port=$(free_port)
  printf "listen_addresses='127.0.0.1'\nport=%s\nunix_socket_directories='%s'\nfsync=off\nsynchronous_commit=off\nfull_page_writes=off\n" "$port" "$sock" >>"$dir/data/postgresql.conf"
  setsid timeout "$LIFETIME" postgres -D "$dir/data" >"$dir/server.log" 2>&1 </dev/null &
  pid=$!; PID[$role]=$pid
  for _ in $(seq 120); do pg_isready -q -h "$sock" -p "$port" && break; alive "$pid" || break; sleep 0.25; done
  pg_isready -q -h "$sock" -p "$port" || die "$role did not start"
  PORT[$role]=$port; create_owner "$role" "$sock" "$port" || die "create_owner $role failed"
}
conn() { printf '%s\n' -h "$sockets/$1" -p "${PORT[$1]}" -U "$OWNER" -d "$DB"; }
sql() { local r=$1; shift; local -a c; mapfile -t c < <(conn "$r"); psql -XAtq -v ON_ERROR_STOP=1 "${c[@]}" "$@"; }
spawn_on() { local -; set +x; local r=$1; shift; SPAWN_DATABASE_URL=$(dsn "$r") HOME=$work/home "$SPAWN_BIN" "$@"; }

fingerprint() {
  local role=$1 dir=$2 t; mkdir -p "$dir/rows"
  sql "$role" -c "select c.relname from pg_class c join pg_namespace n on n.oid=c.relnamespace where n.nspname='public' and c.relkind in ('r','p') order by 1" >"$dir/tables"
  : >"$dir/counts"; : >"$dir/ckl"
  while IFS= read -r t; do
    sql "$role" -c "select md5(x::text) h from public.\"$t\" x order by h" >"$dir/rows/$t"
    printf '%s %s\n' "$t" "$(wc -l <"$dir/rows/$t" | tr -d ' ')" >>"$dir/counts"
    printf '%s %s\n' "$t" "$(sql "$role" -c "select count(*) from public.\"$t\" x where x::text like '%/home/ckl%'")" >>"$dir/ckl"
  done <"$dir/tables"
  sql "$role" >"$dir/privileges" <<SQL
with bases(b) as (values $(printf "('%s')," "${LOGIN_BASES[@]}" | sed 's/,$//')),
logins as (select b, r.rolname, r.rolcanlogin from bases join pg_roles r on r.rolname = spawn_login_role(b)),
rels as (select c.oid, c.relname from pg_class c join pg_namespace n on n.oid=c.relnamespace where n.nspname='public' and c.relkind in ('r','p','v','m')),
privs(p) as (values ('SELECT'),('INSERT'),('UPDATE'),('DELETE'),('TRUNCATE')),
funcs as (select p.oid, p.oid::regprocedure::text sig from pg_proc p join pg_namespace n on n.oid=p.pronamespace where n.nspname='public')
select l.b||' table '||r.relname||' '||pr.p from logins l, rels r, privs pr where has_table_privilege(l.rolname,r.oid,pr.p)
union all select l.b||' function '||f.sig from logins l, funcs f where has_function_privilege(l.rolname,f.oid,'EXECUTE')
union all select l.b||' login '||l.rolcanlogin::text from logins l order by 1;
SQL
}
ckl_total() { awk '{ n += $2 } END { print n + 0 }' "$1/ckl"; }
count_of() { awk -v t="$2" '$1 == t { print $2 }' "$1/counts"; }
same_data() {
  local a=$1 b=$2 lbl=$3 t diffs=0
  diff -q "$a/tables" "$b/tables" >/dev/null || { fail "$lbl: table sets differ"; return; }
  while IFS= read -r t; do cmp -s "$a/rows/$t" "$b/rows/$t" || diffs=$((diffs + 1)); done <"$a/tables"
  assert_eq "$lbl: all table row hashes match" "$diffs" "0"
}
gc_check() {
  local role=$1 lbl=$2; shift 2; local out=$work/gc-$role-$lbl.json rc=0
  spawn_on "$role" gc --db-only --json --rsi-dir "$work/rsi" "$@" >"$out" 2>"$out.err" || rc=$?
  check "$role: gc $lbl rc=0 & bounded" bash -c '[ "$1" = 0 ] && [ "$(wc -c <"$2")" -le "$3" ] && grep -q "\"dry_run\"" "$2"' _ "$rc" "$out" "$GC_OUTPUT_MAX"
}

# 1. Legacy cluster with seeded state
t0=$(now_ms); start_pg legacy
pg_version=$(sql legacy -c "select current_setting('server_version')")
spawn_on legacy init-db >/dev/null || die "legacy init-db failed"
sql legacy -v events="$EVENTS" >/dev/null <<'SQL'
begin;
insert into spawn_agent_sessions (agent_id, session_id) select 'agent_legacy_'||a, 'sess_legacy_'||a from generate_series(1, 24) a;
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id, kind, session_seq, recorded_at_ms)
select 'agent_legacy_'||a, 'sess_legacy_'||a, 'exec_'||a||'_'||(g/50), 'bridge', 'ev_'||g,
  case g%4 when 0 then jsonb_build_object('name','execution.started','detail',jsonb_build_object('engine','claude','workspace','/home/ckl/projects/Spawn/.claude/worktrees/agent-'||a))
           when 1 then jsonb_build_object('name','tool.used','detail',jsonb_build_object('tool','Bash'))
           when 2 then jsonb_build_object('name','message.sent','detail',jsonb_build_object('text','step '||g))
           else jsonb_build_object('name','execution.finished','detail',jsonb_build_object('ok',g%7<>0)) end,
  row_number() over (partition by a order by g), 1763000000000 + g*1000
from generate_series(1, :events) g, lateral (select 1 + g%24 as a) x;
insert into spawn_session_state (session_id, agent_id, last_session_seq, last_event_id, last_event_at_ms, event_count)
select session_id, agent_id, max(session_seq), max(id), max(recorded_at_ms), count(*) from spawn_events group by 1, 2;
insert into mission_missions (text, origin, sources, state, created_at_ms, updated_at_ms)
select 'legacy '||m||' /home/ckl/projects/Spawn', 'owner', jsonb_build_array(jsonb_build_object('repo','/home/ckl/projects/Spawn','branch','main')), 'active', 1763000000000+m, 1763100000000+m from generate_series(1,5) m;
insert into mission_tasks (mission_id, kind, agent_id, session_id, brief, state, created_by, created_at_ms, updated_at_ms)
select m.id, 'ephemeral', 'agent_legacy_'||(1+(m.id*3+t)%24), 'sess_legacy_'||(1+(m.id*3+t)%24), 'task '||t||' /home/ckl/projects/Spawn', 'assigned', 'spawn_supervisor', m.created_at_ms+t, m.updated_at_ms+t
from mission_missions m, generate_series(1,3) t;
insert into spawn_agent_queue (terminal_address, agent_id, session_id, principal, idempotency_key, mode, body, position, status, created_at_ms, updated_at_ms, delivered_at_ms, initial_mode, initial_body_sha256, claimed_at_ms, lease_ms)
select 'term_'||(1+q%6), 'agent_legacy_'||(1+q%24), 'sess_legacy_'||(1+q%24), 'human', 'idem_'||q, 'queue', 'cd /home/ckl/projects/Spawn && step '||q, q*1024,
  case when q<=10 then 'queued' when q<=30 then 'delivered' else 'delivering' end,
  case when q<=30 then spawn_now_ms()-3600000 else 1700000000000 end, case when q<=30 then spawn_now_ms()-3600000 else 1700000000000 end,
  case when q>10 and q<=30 then spawn_now_ms()-3600000 end, 'queue', md5('body'||q)||md5('body'||q), case when q>30 then 1700000000000 end, 60000
from generate_series(1,36) q;
commit;
SQL
spawn_on legacy init-db >/dev/null || die "second legacy init-db failed"
fingerprint legacy "$work/fp/pre"
pre_ckl=$(ckl_total "$work/fp/pre"); pre_events=$(count_of "$work/fp/pre" spawn_events)
check "legacy has /home/ckl rows & 4 logins" bash -c '[ "$1" -gt 0 ] && [ "$(grep -c " login true$" "$2")" -eq 4 ]' _ "$pre_ckl" "$work/fp/pre/privileges"

# 2. Forward: archive + gpg seal + clean-remigrate-db.sh --execute + gc
fwd0=$(now_ms); key_file=$secrets/backup.key.k1
(set -C; head -c 32 /dev/urandom | base64 >"$key_file"); chmod 600 "$key_file"
ts=$(date -u +%Y%m%d-%H%M%S); dump=$work/spawn-$ts.dump; sealed=$work/archive-store/spawn-$ts.dump.gpg
mapfile -t legacy_conn < <(conn legacy)
pg_dump -Fc "${legacy_conn[@]}" -f "$dump" || die "pg_dump failed"
dump_events=$(pg_restore -a -n public -t spawn_events -f - "$dump" | awk '/^COPY public\.spawn_events /{on=1;next} on&&/^\\\.$/{on=0} on{n++} END{print n+0}')
dump_sha=$(sha256sum "$dump" | cut -d' ' -f1)
gpg "${gpg_common[@]}" --passphrase-file "$key_file" --symmetric --cipher-algo AES256 --compress-algo none -o "$sealed" "$dump"
assert_eq "archive SHA-256 round-trips" "$(gpg "${gpg_common[@]}" --passphrase-file "$key_file" -d "$sealed" | sha256sum | cut -d' ' -f1)" "$dump_sha"
assert_eq "archive event count matches" "$dump_events" "$pre_events"
printf 'sha256=%s\nspawn_events=%s\n' "$dump_sha" "$dump_events" >"$sealed.meta"; rm -f -- "$dump"; : >"$work/archive-verified"

mk_exec "$work/bin/systemctl" '#!/usr/bin/env bash
set -euo pipefail
printf "%s\n" "$*" >>"$DRILL_SYSTEMCTL_LOG"
case "${1-} ${2-}" in
  "--user start") [ "${3-}" = --wait ] || exit 64; [ "${4-}" != spawn-backup-verify.service ] || [ -e "$DRILL_ARCHIVE_VERIFIED" ] || exit 1 ;;
  "--user stop") : >"$DRILL_SYSTEMCTL_STATE/${3:?}" ;;
  "--user is-active") [ -e "$DRILL_SYSTEMCTL_STATE/${3:?}" ] && echo inactive || echo active ;;
  *) exit 64 ;;
esac'

start_pg fresh
clean_rc=0
(local_x() { local -; set +x; env -i PATH="/usr/local/bin:/usr/bin:/bin" HOME="$work/home" TMPDIR="$work/tmp" \
  DRILL_SYSTEMCTL_LOG="$work/systemctl.log" DRILL_SYSTEMCTL_STATE="$work/systemctl-state" DRILL_ARCHIVE_VERIFIED="$work/archive-verified" \
  SYSTEMCTL="$work/bin/systemctl" SPAWN_BIN="$SPAWN_BIN" PSQL="$(command -v psql)" \
  SPAWN_DATABASE_URL="$(dsn legacy)" SPAWN_CLEAN_DATABASE_URL="$(dsn fresh)" SPAWN_CLEAN_EXPECT_DATABASE="$DB" \
  bash "$CLEAN_SCRIPT" --execute --archive-dir "$work/remigrate-archive" --confirm-clean-remigrate="$DB" >"$work/clean.out" 2>&1; }; local_x) || clean_rc=$?
assert_eq "clean-remigrate-db --execute rc=0" "$clean_rc" "0"
assert_grep "clean-remigrate SUCCESS" "SUCCESS" "$work/clean.out"
check "nodes.json 600 & TMPDIR empty" bash -c '[ "$(stat -c %a "$1")" = 600 ] && [ -z "$(find "$2" -mindepth 1 -print -quit)" ]' _ "$work/remigrate-archive/nodes.json" "$work/tmp"

fingerprint fresh "$work/fp/fresh"
assert_eq "fresh has 0 /home/ckl rows" "$(ckl_total "$work/fp/fresh")" "0"
check "fresh table & privilege parity" bash -c 'diff -q "$1/tables" "$2/tables" >/dev/null && cmp -s "$1/privileges" "$2/privileges"' _ "$work/fp/pre" "$work/fp/fresh"
gc_check fresh dry; gc_check fresh apply --apply
fwd_ms=$(( $(now_ms) - fwd0 ))

# 3. Reverse: wipe legacy, decrypt, pg_restore, init-db, full parity
rev0=$(now_ms); stop_pg legacy; rm_tree "$work/pg/legacy"
start_pg restored; restored_dump=$work/restored.dump
gpg "${gpg_common[@]}" --passphrase-file "$key_file" -o "$restored_dump" -d "$sealed"
assert_eq "decrypted dump matches sealed SHA-256" "$(sha256sum "$restored_dump" | cut -d' ' -f1)" "$(env_value "$sealed.meta" sha256)"
mapfile -t restored_conn < <(conn restored)
pg_restore "${restored_conn[@]}" --no-owner --no-acl --exit-on-error "$restored_dump" >"$work/restore.out" 2>&1
rm -f -- "$restored_dump"
fingerprint restored "$work/fp/restored-raw"
same_data "$work/fp/pre" "$work/fp/restored-raw" "restore before init-db"
spawn_on restored init-db >"$work/restore-init.out" 2>&1
fingerprint restored "$work/fp/restored"
same_data "$work/fp/pre" "$work/fp/restored" "restore after init-db"
check "restored privileges & /home/ckl count match" bash -c 'cmp -s "$1/privileges" "$2/privileges" && [ "$3" = "$4" ]' _ "$work/fp/pre" "$work/fp/restored" "$(ckl_total "$work/fp/restored")" "$pre_ckl"
gc_check restored dry
rev_ms=$(( $(now_ms) - rev0 ))

# 4. Zero credential/URL leakage
leaked() {
  local -; set +x; local f
  for f in "$secrets"/*; do grep -RqsF --exclude-dir=secrets -- "$(<"$f")" "$work" "$sockets" && return 0; done
  grep -RqsF --exclude-dir=secrets 'postgres://' "$work" "$sockets"
}
if leaked; then fail "credential reached drill output"; else pass "zero credential/URL leakage"; fi

log "drill PG $pg_version: forward $(secs "$fwd_ms")s, reverse $(secs "$rev_ms")s, total $(secs $(( $(now_ms) - t0 )))s"
finish_suite "coldstart-restore"
