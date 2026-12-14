#!/usr/bin/env bash
# Throwaway-PG contract suite for scripts/sweep-test-schemas.sh (P21).
set -euo pipefail
umask 077

here=$(cd "$(dirname "$0")" && pwd)
PROG=test-sweep-test-schemas
pg_bin=${PG_BIN:-/usr/lib/postgresql/16/bin}
for tool in "$pg_bin/initdb" "$pg_bin/pg_ctl"; do [ -x "$tool" ] || { echo "$PROG: no $tool (PG_BIN)" >&2; exit 2; }; done
command -v psql >/dev/null || { echo "$PROG: no psql" >&2; exit 2; }
# shellcheck source=deploy/test-common.sh
. "$here/../deploy/test-common.sh"

real_home=$(cd "$(getent passwd "$(id -u)" | cut -d: -f6)" && pwd -P)
scratch=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/sweep-schemas-test.XXXXXX")" && pwd -P)
case "$scratch/" in "$real_home"/*) rmdir "$scratch"; echo "$PROG: scratch in real home" >&2; exit 2 ;; esac
fake_home=$scratch/home; mkdir -m 700 "$fake_home"
holder_pid=""
cleanup() {
  [ -z "$holder_pid" ] || kill "$holder_pid" 2>/dev/null || true
  "$pg_bin/pg_ctl" -D "$scratch/data" -m immediate stop >/dev/null 2>&1 || true
  rm_tree "$scratch"
}
trap cleanup EXIT
export HOME=$fake_home XDG_CONFIG_HOME=$fake_home/.config XDG_CACHE_HOME=$fake_home/.cache
guard_scratch_home "$scratch" "$real_home" HOME
unset SPAWN_DATABASE_URL SPAWN_TEST_DATABASE_URL SPAWN_ENV_FILE PGHOST PGPORT PGDATABASE PGUSER PGPASSWORD PGOPTIONS

port=$((20000 + RANDOM % 20000)); socket=$scratch/sock; mkdir -m 700 "$socket"
"$pg_bin/initdb" -D "$scratch/data" -A trust -U drill_admin >/dev/null
"$pg_bin/pg_ctl" -D "$scratch/data" -l "$scratch/pg.log" -w -o "-k $socket -p $port -c listen_addresses=''" start >/dev/null
enc_socket=${socket//\//%2F}
admin() { psql -X -qtA -v ON_ERROR_STOP=1 -h "$socket" -p "$port" -U drill_admin -d sweep_db "$@"; }
psql -X -q -h "$socket" -p "$port" -U drill_admin -d postgres -c "create database sweep_db" -c "create role plain_login login" >/dev/null
admin -c "grant create on database sweep_db to plain_login" >/dev/null

target_url="postgres://drill_admin@$enc_socket:$port/sweep_db"
plain_url="postgres://plain_login@$enc_socket:$port/sweep_db"
live_elsewhere="postgres://live@$enc_socket:$((port + 1))/live_db"
dead=$(($(cat /proc/sys/kernel/pid_max) + 1))

age_old() {
  admin -c "checkpoint" >/dev/null
  admin -c "select pg_relation_filepath(c.oid) from pg_class c join pg_namespace n on n.oid=c.relnamespace where n.nspname='$1' and pg_relation_filepath(c.oid) is not null" |
    while IFS= read -r f; do [ -e "$scratch/data/$f" ] && touch -d '2 days ago' "$scratch/data/$f"; done
}
make_s() { admin -c "create schema $1" -c "create table $1.t (x int)" -c "insert into $1.t values (1)" >/dev/null; [ "${2-}" != old ] || age_old "$1"; }
exists() { [ "$(admin -c "select count(*) from pg_namespace where nspname='$1'")" = 1 ]; }
schema_count() { admin -c "select count(*) from pg_namespace where nspname like 'spawn\_test\_%'"; }
run() {
  local vars=(); while [ $# -gt 0 ] && [ "$1" != -- ]; do vars+=("$1"); shift; done
  [ $# -eq 0 ] || shift; guard_scratch_home "$scratch" "$real_home" HOME
  out=$scratch/out; set +e; (for v in "${vars[@]}"; do export "${v?}"; done; exec bash "$here/sweep-test-schemas.sh" "$@") >"$out" 2>&1; status=$?; set -e
}
has() { grep -qE "$1" "$out"; }
aged() { sed -E "s/^listed [0-9]+ /listed $(($(date +%s) - 90000)) /" "$1"; }
aged_listed() { echo "listed $(($(date +%s) - 90000)) xid $(admin -c 'select pg_snapshot_xmin(pg_current_snapshot())')"; }
fp="seqv=00000000000000000000000000000000 objs=1 ids=00000000000000000000000000000000"
list_of() {
  run HOME="$HOME" PATH="$PATH" SPAWN_TEST_DATABASE_URL="$target_url"
  aged "$out" | grep -E '^(database|listed) '
  for n in "$@"; do grep "^would-drop $n " "$out"; done
  [ -z "${padding-}" ] || printf '%s\n' "$padding"
}

old_gone=spawn_test_${dead}_aa01_1_old_gone; old_young=spawn_test_${dead}_aa02_2_written_since
old_vanish=spawn_test_${dead}_aa03_3_vanishes; old_locked=spawn_test_${dead}_aa04_4_locked
old_keep2=spawn_test_${dead}_aa05_5_also_goes; old_viewed=spawn_test_${dead}_aa06_6_viewed
old_fk=spawn_test_${dead}_aa07_7_fk; alive=spawn_test_$$_bb01_1_alive
young=spawn_test_${dead}_cc01_1_young; nopid=spawn_test_sweepprobe_nopid
for s in "$old_gone" "$old_young" "$old_vanish" "$old_locked" "$old_keep2" "$old_viewed" "$old_fk" "$alive" "$nopid"; do make_s "$s" old; done
make_s "$young"

# 1. Print-only
mkdir -p "$fake_home/.local/share/spawn-rsi"
run HOME="$HOME" PATH="$PATH" SPAWN_TEST_DATABASE_URL="$target_url"
check "1: print-only classifies 7 would-drop, keeps alive/young/nopid, drops 0" bash -c '
  [ "$1" -eq 0 ] && [ "$2" = 10 ] && grep -qE "^database sweep_db port $3$" "$4" && grep -qE "^listed [0-9]+ xid [0-9]+$" "$4" \
  && grep -qE "^would-drop $5 pid=$6 idle=4[78]h " "$4" && grep -qE "^keep +$7 pid=${10} .* pid ${10} runs here$" "$4" \
  && grep -qE "^keep +$8 .*written 0h ago \(< 24h\)$" "$4" && grep -qE "^keep +$9 .* no pid in the name$" "$4" \
  && grep -qE "^sweep-test-schemas \(print-only, nothing dropped\): would drop 7 schema" "$4"
' _ "$status" "$(schema_count)" "$port" "$out" "$old_gone" "$dead" "$alive" "$young" "$nopid" "$$"
cp "$out" "$scratch/list-fresh.md"; aged "$scratch/list-fresh.md" >"$scratch/list.md"

# 2. --apply refusals (all exit 2, drop 0)
refused() { check "2: refuse $1" bash -c '[ "$1" -eq 2 ] && grep -qE -- "$2" "$3" && [ "$4" = 10 ]' _ "$status" "$2" "$out" "$(schema_count)"; }
run HOME="$HOME" PATH="$PATH" SPAWN_TEST_DATABASE_URL="$target_url" -- --apply "$scratch/list.md"
refused "no live URL" "refused: no live database URL is known"
printf 'SPAWN_DATABASE_URL="postgres://live@%s:%s/live_db"\n' "$enc_socket" "$port" >"$fake_home/.local/share/spawn-rsi/spawn.env"
run HOME="$HOME" PATH="$PATH" SPAWN_TEST_DATABASE_URL="$target_url" -- --apply "$scratch/list.md"
refused "live port collision" "refused: the target is on the live database's port"
assert_not_grep "live db name not printed" "live_db" "$out"
printf 'SPAWN_DATABASE_URL=%s\n' "$live_elsewhere" >"$fake_home/.local/share/spawn-rsi/spawn.env"
run HOME="$HOME" PATH="$PATH" SPAWN_TEST_DATABASE_URL="$target_url" SPAWN_DATABASE_URL="postgres://live@$enc_socket:$((port + 2))/sweep_db" -- --apply "$scratch/list.md"
refused "live db name collision" "refused: the target has the live database's name"
assert_not_grep "live port not printed" "$((port + 2))" "$out"

live=(HOME="$HOME" PATH="$PATH" SPAWN_TEST_DATABASE_URL="$target_url")
grep -v '^listed ' "$scratch/list.md" >"$scratch/unlisted.md"
sed "s/^database sweep_db port $port\$/database other_db port $port/" "$scratch/list.md" >"$scratch/other.md"
cat "$scratch/list.md" "$scratch/list.md" >"$scratch/twice.md"
{ cat "$scratch/list.md"; echo "would-drop public pid=1 idle=99h size=0MB mods=0 seq=0 $fp"; } >"$scratch/public.md"
{ cat "$scratch/list.md"; echo "would-drop spawn_test_nopid_x pid=- idle=99h size=0MB mods=0 seq=0 $fp"; } >"$scratch/nopid.md"
{ cat "$scratch/list.md"; echo "would-drop $old_gone pid=$dead idle=48h size=0MB mods=1 seq=0 $fp"; } >"$scratch/dup.md"
sed -E "/^would-drop $old_gone /s/ objs=[0-9]+ ids=[0-9a-f]+//" "$scratch/list.md" >"$scratch/noobjs.md"

while IFS='|' read -r lbl pat args; do
  # shellcheck disable=SC2086
  run "${live[@]}" -- $args; refused "$lbl" "$pat"
done <<EOF
min-idle-hours 23|min-idle-hours of at least 24|--apply $scratch/list.md --min-idle-hours 23
missing list|no readable list file|--apply $scratch/no-such-list
apply no list|needs the reviewed list file|--apply
fresh list <24h|needs it at least 24h old|--apply $scratch/list-fresh.md
missing listed line|has no single|--apply $scratch/unlisted.md
dry-run+apply|--dry-run with --apply|--dry-run --apply $scratch/list.md
apply+dry-run|--dry-run with --apply|--apply $scratch/list.md --dry-run
preview without apply|--preview goes with --apply|--preview
0 target sections|holds 0 sections|--apply $scratch/other.md
2 target sections|holds 2 sections|--apply $scratch/twice.md
non-test schema public|not spawn_test_<pid>_...: public|--apply $scratch/public.md
nopid schema|not spawn_test_<pid>_...: spawn_test_nopid_x|--apply $scratch/nopid.md
duplicate name|names listed twice: $old_gone|--apply $scratch/dup.md
missing objs/ids|without mods=, seq=, seqv=, objs= and ids=|--apply $scratch/noobjs.md
EOF

# 3. --apply reviewed list + outside dependents + not-on-list + 3b active session lock
admin -c "insert into $old_young.t values (2)" -c "checkpoint" >/dev/null
admin -c "create schema other_app" -c "create view other_app.v as select x from $old_viewed.t" \
  -c "alter table $old_fk.t add primary key (x)" -c "create table other_app.r (x int references $old_fk.t (x))" >/dev/null
age_old "$old_viewed"; age_old "$old_fk"; admin -c "drop schema $old_vanish cascade" >/dev/null
not_listed=spawn_test_${dead}_dd01_1_not_listed; other_only=spawn_test_${dead}_ee01_1_other_section
make_s "$not_listed" old; make_s "$other_only" old
{ cat "$scratch/list.md"; printf 'database other_db port %s\nwould-drop %s pid=%s idle=48h size=0MB\n' "$port" "$other_only" "$dead"; } | grep -v "^would-drop $old_locked " >"$scratch/rev3a.md"
run "${live[@]}" -- --apply "$scratch/rev3a.md"
check "3a: apply drops 2, skips 4 (written/gone/view/fk), keeps 3 not-on-list" bash -c '
  [ "$1" -eq 0 ] && grep -qx "dropped $2" "$3" && grep -qx "dropped $4" "$3" \
  && grep -qE "^skipped $5 changed since" "$3" && grep -qE "^skipped $6 gone$" "$3" \
  && grep -qE "^skipped $7 dependents-outside " "$3" && grep -qE "^skipped $8 dependents-outside " "$3" \
  && grep -qE "^not-on-list $9 " "$3" && grep -qE "^sweep-test-schemas --apply: 3 qualifying" "$3" \
  && grep -qE "^sweep-test-schemas --apply: dropped 2, skipped 4, failed 0$" "$3"
' _ "$status" "$old_gone" "$out" "$old_keep2" "$old_young" "$old_vanish" "$old_viewed" "$old_fk" "$not_listed"
if ! exists "$old_gone" && ! exists "$old_keep2" && exists "$old_young" && exists "$old_viewed" && exists "$old_fk" && exists "$not_listed"; then
  pass "3a: dropped gone & protected schemas intact"
else
  fail "3a: dropped gone & protected schemas intact"
fi

# 3b. Held lock + other session -> exit 1 & skips second as not quiescent; drops both once session gone
list_of "$old_locked" "$not_listed" >"$scratch/quiet.md"
PGAPPNAME=sweep_holder admin -c "begin" -c "lock table $old_locked.t in access share mode" -c "select pg_sleep(120)" >/dev/null 2>&1 &
holder_pid=$!
for _ in $(seq 300); do [ "$(admin -c "select count(*) from pg_locks l join pg_class c on c.oid=l.relation where c.relname='t' and c.relnamespace='$old_locked'::regnamespace and l.granted")" -ge 1 ] && break; sleep 0.1; done
t0=$(date +%s); run "${live[@]}" -- --apply "$scratch/quiet.md"
check "3b: held lock fails bounded & skips sibling as not quiescent" bash -c '
  [ "$1" -eq 1 ] && [ $(($(date +%s) - $2)) -lt 40 ] \
  && grep -qE "^skipped $3 the drop failed: " "$4" && grep -qE "^skipped $5 not quiescent " "$4"
' _ "$status" "$t0" "$old_locked" "$out" "$not_listed"
admin -c "select pg_terminate_backend(pid) from pg_stat_activity where application_name='sweep_holder'" >/dev/null
wait "$holder_pid" 2>/dev/null || true; holder_pid=""
for _ in $(seq 100); do [ "$(admin -c "select count(*) from pg_stat_activity where application_name='sweep_holder'")" = 0 ] && break; sleep 0.1; done
run "${live[@]}" -- --apply "$scratch/quiet.md"
check "3b: quiescent apply drops both" bash -c '[ "$1" -eq 0 ] && grep -qx "dropped $2" "$3" && grep -qx "dropped $4" "$3"' _ "$status" "$old_locked" "$out" "$not_listed"

# 4. Non-superuser (unknown file times) + 5. Long list (>64KB pipe buffer)
unknown=spawn_test_${dead}_ff01_1_age_unknown; make_s "$unknown" old
admin -c "alter schema $unknown owner to plain_login" -c "alter table $unknown.t owner to plain_login" >/dev/null
plain=(HOME="$HOME" PATH="$PATH" SPAWN_TEST_DATABASE_URL="$plain_url")
run "${plain[@]}"
check "4: plain_login keeps unknown-age schema" bash -c '[ "$1" -eq 0 ] && grep -q "cannot read the relation files" "$2" && grep -qE "^keep +$3 .* its age is unknown$" "$2"' _ "$status" "$out" "$unknown"
{ echo "database sweep_db port $port"; aged_listed; echo "would-drop $unknown pid=$dead idle=48h size=0MB mods=1 seq=0 $fp"; } >"$scratch/unk.md"
run "${plain[@]}" -- --apply "$scratch/unk.md"
check "4: plain_login --apply skips unknown-age & keeps schema" bash -c '[ "$1" -eq 0 ] && grep -qE "^skipped $2 its age is unknown$" "$3"' _ "$status" "$unknown" "$out"
check "4: unknown still exists" exists "$unknown"

long1=spawn_test_${dead}_ab01_1_long1; long2=spawn_test_${dead}_ab02_2_long2; make_s "$long1" old; make_s "$long2" old
padding=$(for i in $(seq 1100); do echo "would-drop spawn_test_${dead}_ff${i}_padding_padding_padding_padding_padding_padding pid=$dead idle=48h size=0MB mods=0 seq=0 $fp"; done)
list_of "$long1" "$long2" >"$scratch/long.md"; padding=""
run "${live[@]}" -- --apply "$scratch/long.md"
check "5: >64KB list drops both without SIGPIPE false not-on-list" bash -c '[ "$1" -eq 0 ] && ! grep -q "^not-on-list $2 " "$4" && grep -qx "dropped $2" "$4" && grep -qx "dropped $3" "$4"' _ "$status" "$long1" "$long2" "$out"

# 6. Under-lock change detection + cached sequence + --preview + 7. Non-superuser session visibility
c_func=spawn_test_${dead}_ca01_1_func; c_ins=spawn_test_${dead}_ca02_2_ins; c_del=spawn_test_${dead}_ca03_3_del
c_op=spawn_test_${dead}_ca04_4_op; c_ok=spawn_test_${dead}_ca05_5_ok; c_drop=spawn_test_${dead}_ca06_6_drop
c_open=spawn_test_${dead}_ca07_7_open; c_s1=spawn_test_${dead}_ca09_9_s1; c_s1ok=spawn_test_${dead}_ca10_10_s1ok
c_seq=spawn_test_${dead}_ca08_8_seq
c_all=("$c_func" "$c_ins" "$c_del" "$c_op" "$c_ok" "$c_drop" "$c_open" "$c_s1" "$c_s1ok")
make_s "$c_seq"; admin -c "create sequence $c_seq.s cache 10" >/dev/null; age_old "$c_seq"
mkfifo "$scratch/drawer.in"; PGAPPNAME=sweep_drawer admin <"$scratch/drawer.in" >"$scratch/drawer.out" 2>&1 & drawer=$!
exec 8>"$scratch/drawer.in"; echo "select nextval('$c_seq.s');" >&8
for _ in $(seq 100); do [ "$(admin -c "select coalesce(last_value,0) from pg_sequences where schemaname='$c_seq'")" != 0 ] && break; sleep 0.1; done
for s in "${c_all[@]}"; do make_s "$s"; done
for s in "$c_s1" "$c_s1ok"; do admin -c "create sequence $s.s cache 1" -c "select nextval('$s.s')" >/dev/null; done
admin -c "create function $c_op.lt(int,int) returns boolean language sql immutable as 'select \$1 < \$2'" \
  -c "create function $c_drop.f() returns int language sql as 'select 1'" -c "create function $c_open.f() returns int language sql as 'select 1'" >/dev/null
for s in "${c_all[@]}"; do age_old "$s"; done
mkfifo "$scratch/writer.in"; admin <"$scratch/writer.in" >"$scratch/writer.out" 2>&1 & writer=$!
exec 7>"$scratch/writer.in"; echo "begin; create or replace function $c_open.f() returns int language sql as 'select 2';" >&7
for _ in $(seq 100); do [ "$(admin -c "select count(*) from pg_stat_activity where datname='sweep_db' and state='idle in transaction' and backend_xid is not null")" = 1 ] && break; sleep 0.1; done
admin -c "select txid_current()" >/dev/null
list_of "${c_all[@]}" >"$scratch/changes.md"
echo "select nextval('$c_seq.s');" >&8; echo '\q' >&8; exec 8>&-; wait "$drawer"
echo "would-drop $c_seq pid=$dead idle=48h size=0MB mods=1 seq=0 $fp" >>"$scratch/changes.md"
echo "commit;" >&7; exec 7>&-; wait "$writer"
admin -c "create function $c_func.g() returns int language sql as 'select 1'" -c "drop function $c_drop.f()" \
  -c "select nextval('$c_s1.s')" -c "insert into $c_ins.t values (5)" -c "delete from $c_del.t" \
  -c "create operator public.<<< (function = $c_op.lt, leftarg = int, rightarg = int)" >/dev/null
run "${live[@]}" -- --apply "$scratch/changes.md" --preview
check "6: --preview rolls back all 2 would-drop & keeps all 10" bash -c '[ "$1" -eq 0 ] && grep -qE "^would drop $2 \(preview: rolled back\)$" "$3" && grep -qE "^sweep-test-schemas --apply --preview \(nothing dropped\): would drop 2, skipped 8, failed 0$" "$3"' _ "$status" "$c_ok" "$out"
run "${live[@]}" -- --apply "$scratch/changes.md"
check "6: --apply drops only untouched + unused cache1, skips all 8 changed/dependent/cached" bash -c '
  [ "$1" -eq 0 ] && grep -qx "dropped $2" "$3" && grep -qx "dropped $4" "$3" \
  && grep -qE "^skipped $5 changed since" "$3" && grep -qE "^skipped $6 changed since" "$3" \
  && grep -qE "^skipped $7 changed since .*pg_proc" "$3" && grep -qE "^skipped $8 changed since .*sequence values" "$3" \
  && grep -qE "^skipped $9 has 1 sequence" "$3" && grep -qE "^skipped ${10} dependents-outside " "$3" \
  && grep -qE "^sweep-test-schemas --apply: dropped 2, skipped 8, failed 0$" "$3"
' _ "$status" "$c_ok" "$out" "$c_s1ok" "$c_func" "$c_drop" "$c_open" "$c_s1" "$c_seq" "$c_op"

# 7. Non-superuser sweeper still detects another role's session (null backend_type)
admin -c "create role sweeper login" -c "grant execute on function pg_stat_file(text,boolean) to sweeper" >/dev/null
g7=spawn_test_${dead}_ga01_1_other_role; make_s "$g7"
admin -c "alter schema $g7 owner to sweeper" -c "alter table $g7.t owner to sweeper" >/dev/null; age_old "$g7"
list_of "$g7" >"$scratch/g7.md"
sweeping=(HOME="$HOME" PATH="$PATH" SPAWN_TEST_DATABASE_URL="postgres://sweeper@$enc_socket:$port/sweep_db")
PGAPPNAME=sweep_other admin -c "select pg_sleep(120)" >/dev/null 2>&1 & other_pid=$!
for _ in $(seq 100); do [ "$(admin -c "select count(*) from pg_stat_activity where application_name='sweep_other'")" = 1 ] && break; sleep 0.1; done
run "${sweeping[@]}" -- --apply "$scratch/g7.md"
check "7: sweeper skips while other role connected" bash -c '[ "$1" -eq 0 ] && grep -qE "^skipped $2 not quiescent " "$3"' _ "$status" "$g7" "$out"
admin -c "select pg_terminate_backend(pid) from pg_stat_activity where application_name='sweep_other'" >/dev/null; wait "$other_pid" 2>/dev/null || true
for _ in $(seq 100); do [ "$(admin -c "select count(*) from pg_stat_activity where application_name='sweep_other'")" = 0 ] && break; sleep 0.1; done
run "${sweeping[@]}" -- --apply "$scratch/g7.md"
check "7: sweeper drops once other role gone" bash -c '[ "$1" -eq 0 ] && grep -qx "dropped $2" "$3"' _ "$status" "$g7" "$out"

guard_scratch_home "$scratch" "$real_home" HOME
if [ "$failures" -eq 0 ]; then echo "test-sweep-test-schemas: all cases pass"; else echo "test-sweep-test-schemas: $failures FAIL"; exit 1; fi
