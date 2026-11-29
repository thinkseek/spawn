#!/usr/bin/env bash
# Bi-directional cold-start drill on disposable PostgreSQL clusters: the
# forward door (archive the old database, then deploy/clean-remigrate-db.sh
# builds a clean new one) and the rollback door (wipe, restore the archive,
# prove every row came back). Nothing leaves this host: no R2, no live
# database, no systemd unit.
#
#   SPAWN_BIN=/path/to/spawn [SPAWN_DRILL_PG_BIN=/usr/lib/postgresql/17/bin] \
#     deploy/test-coldstart-restore.sh
#
# Linux, bash 5. Needs gpg, gpgconf, ps, sha256sum and one PostgreSQL installation's
# initdb, postgres, pg_ctl, pg_isready, psql, pg_dump and pg_restore (on
# PATH, or in SPAWN_DRILL_PG_BIN: the drill reports its exact version), and
# a built spawn binary (SPAWN_BIN; its init-db, node list and gc run for
# real). SPAWN_DRILL_EVENTS sets the seeded spawn_events rows (default 20000).
#
# 1. legacy: a fresh cluster, `spawn init-db`, then the state a cold start
#    leaves behind: active missions under /home/ckl, their tasks, an event
#    log, an agent queue with expired leases and old delivered rows; then
#    `spawn init-db` once more, as every deploy runs it over live data (it
#    backfills control.recorded events for rows that have none; reported)
# 2. fingerprint: per table, the sorted md5 of every row; the login roles'
#    privilege matrix; the /home/ckl row count
# 3. forward: pg_dump -Fc, the event count read back out of the dump, gpg
#    AES256 sealed and opened again with backup/pg-backup.sh's options (a
#    local file, never uploaded); then clean-remigrate-db.sh --execute on a
#    second, empty cluster with a recording systemctl whose
#    spawn-backup-verify.service passes only once the archive is proved; the
#    new database holds 0 /home/ckl rows and the roles, and spawn gc
#    --db-only runs (dry run and apply) with bounded output
# 4. reverse: the legacy cluster is stopped and its data directory deleted;
#    a third cluster gets the archive (decrypt, SHA-256 against the sealed
#    record, pg_restore --no-owner --no-acl), then `spawn init-db` puts back
#    the login roles and grants a fresh cluster lacks; every table's row
#    fingerprints, the privilege matrix and the /home/ckl count equal the
#    pre-archive ones, before and after that init-db (a migration over
#    restored data writes nothing)
#
# Each cluster listens on 127.0.0.1 and a socket inside the drill's mode-700
# directory, and runs under `timeout SPAWN_DRILL_LIFETIME` (default an hour),
# so a drill killed before its exit trap leaves no server behind for long.
# The exit trap stops every server the drill started, ready or not, before
# it removes their directories.
#
# Isolation: no inherited PG* variable reaches a client (a PGHOSTADDR would
# send every socket connection elsewhere); gpg runs with a GNUPGHOME of the
# drill's own, whose agent the exit trap stops, so $HOME/.gnupg is never
# touched. Credentials: passwords and database URLs live in mode-600 files
# under the drill's secrets directory and are read only inside functions
# that switch xtrace off (`local -; set +x`), so `bash -x` traces no
# password and no URL; libpq clients log in over the trusted private socket
# and need no password at all.
set -euo pipefail
umask 077
while IFS= read -r v; do unset "$v"; done < <(compgen -e PG)
PROG=test-coldstart-restore
here=$(cd "$(dirname "$0")" && pwd)
# gpg_common, env_value: the sealing options and record parser pg-backup.sh uses.
. "$here/backup/lib.sh"
CLEAN_SCRIPT=${CLEAN_REMIGRATE_SCRIPT:-$here/clean-remigrate-db.sh}
EVENTS=${SPAWN_DRILL_EVENTS:-20000}
LIFETIME=${SPAWN_DRILL_LIFETIME:-3600}
DB=spawn
OWNER=spawn_owner
ADMIN=drill_admin
LOGIN_BASES=(spawn_supervisor spawn_reader spawn_human spawn_node_gateway)
GC_OUTPUT_MAX=65536
[[ $EVENTS =~ ^[1-9][0-9]*$ ]] || die "SPAWN_DRILL_EVENTS must be a positive integer"
[[ $LIFETIME =~ ^[1-9][0-9]*$ ]] || die "SPAWN_DRILL_LIFETIME must be whole seconds"
[ -n "${SPAWN_BIN-}" ] || die "set SPAWN_BIN to a built spawn binary"
[ -x "$SPAWN_BIN" ] || die "SPAWN_BIN $SPAWN_BIN is not executable"
[ -f "$CLEAN_SCRIPT" ] || die "no clean-remigrate script at $CLEAN_SCRIPT"
[ -z "${SPAWN_DRILL_PG_BIN-}" ] || PATH=$SPAWN_DRILL_PG_BIN:$PATH
need_tools initdb postgres pg_ctl pg_isready psql pg_dump pg_restore timeout setsid \
  gpg gpgconf ps sha256sum awk sort diff cmp find od tr stat
[ -n "${EPOCHREALTIME-}" ] || die "bash 5 or newer is needed (EPOCHREALTIME)"

# Every path the exit trap removes starts empty, and the trap is set before
# the first mktemp: a failure anywhere after it leaves nothing behind.
work= sockets= secrets= GNUPGHOME=
# PORT: a ready cluster's port. PID: the `timeout` that runs a started
# postmaster (its process group leader), set before the readiness wait.
declare -A PORT PID
# alive PID: the process exists and is not a zombie.
alive() { local s; s=$(ps -o stat= -p "$1" 2>/dev/null) || return 1; [[ $s != Z* ]]; }
# stop_pg ROLE: stop that cluster's postmaster, started or ready: pg_ctl's
# immediate stop, then SIGKILL to its process group if it is still there.
stop_pg() {
  local role=$1 data=$work/pg/$1/data pid=${PID[$1]-} i
  [ -n "$pid" ] || return 0
  [ ! -f "$data/postmaster.pid" ] || pg_ctl -D "$data" -m immediate -w -t 20 stop >/dev/null 2>&1 || true
  for i in $(seq 40); do alive "$pid" || break; sleep 0.25; done
  if alive "$pid"; then
    warn "the $role cluster did not stop; killing its process group"
    kill -KILL -- "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
    for i in $(seq 20); do alive "$pid" || break; sleep 0.25; done
  fi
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
  [ -z "$sockets" ] || [ ! -d "$sockets" ] || find "$sockets" -depth -delete || warn "could not remove $sockets"
  [ -z "$work" ] || [ ! -d "$work" ] || find "$work" -depth -delete || warn "could not remove $work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

work=$(mktemp -d "${TMPDIR:-/tmp}/coldstart-drill.XXXXXX")
# Unix sockets live in a short directory of their own: a socket path has a
# 107-byte limit, which a long TMPDIR (an agent's sandbox) exceeds. The gpg
# agent's sockets live there too, for the same reason.
sockets=$(mktemp -d /tmp/csd.XXXXXX)
secrets=$work/secrets
mkdir -m 700 "$secrets" "$sockets/gnupg"
GNUPGHOME=$sockets/gnupg
export GNUPGHOME

failed=0
ok() { printf 'ok: %s\n' "$*"; }
bad() { printf 'FAILED: %s\n' "$*" >&2; failed=1; }
now_ms() { local t=${EPOCHREALTIME/[.,]/}; printf '%s' "$((t / 1000))"; }
secs() { awk -v ms="$1" 'BEGIN { printf "%.3f", ms / 1000 }'; }
mkdir -p "$work/fp" "$work/archive-store" "$work/bin" "$work/systemctl-state" "$work/home" "$work/tmp" "$work/rsi"

# --- disposable clusters ---------------------------------------------------
# free_port: a TCP port on 127.0.0.1 nothing answers on.
free_port() {
  local p i
  for i in $(seq 50); do
    p=$((20000 + $(od -An -tu2 -N2 /dev/urandom | tr -d ' ') % 40000))
    if ! (exec 3<>"/dev/tcp/127.0.0.1/$p") 2>/dev/null; then printf '%s' "$p"; return 0; fi
  done
  die "no free port found"
}
# new_secret FILE: a fresh random password in FILE (mode 600); its value is
# never in a variable outside a quiet function, nor in any argv or trace.
new_secret() { od -An -tx1 -N16 /dev/urandom | tr -d ' \n' > "$1"; }
# dsn ROLE: the owner's database URL for that cluster. Only quiet functions
# (xtrace off) call it, and only into an environment variable.
dsn() {
  local -; set +x
  printf 'postgres://%s:%s@127.0.0.1:%s/%s?sslmode=disable' "$OWNER" "$(< "$secrets/$1.owner")" "${PORT[$1]}" "$DB"
}
# create_owner ROLE SOCK PORT: the owner role and its database; the password
# reaches psql on stdin, never on a command line or in a trace.
create_owner() {
  local -; set +x
  printf "create role %s login nosuperuser createrole nocreatedb password '%s';\ncreate database %s owner %s;\n" \
    "$OWNER" "$(< "$secrets/$1.owner")" "$DB" "$OWNER" |
    psql -XAtq -v ON_ERROR_STOP=1 -h "$2" -p "$3" -U "$ADMIN" -d postgres >/dev/null
}
# start_pg ROLE: a cluster whose only TCP login is scram on 127.0.0.1, with a
# NOSUPERUSER CREATEROLE owner (what the fleet's test databases give
# engines) owning an empty database $DB. Sets PID[ROLE] as soon as the
# server is launched, PORT[ROLE] once it is ready.
start_pg() {
  local role=$1 dir=$work/pg/$1 sock=$sockets/$1 port i pid
  new_secret "$secrets/$role.su"
  new_secret "$secrets/$role.owner"
  mkdir -p "$dir" "$sock"
  chmod 700 "$dir" "$sock"
  initdb -D "$dir/data" -U "$ADMIN" --auth-local=trust --auth-host=scram-sha-256 \
    --pwfile="$secrets/$role.su" --encoding=UTF8 --locale=C > "$dir/initdb.log" 2>&1 \
    || die "initdb for the $role cluster failed: $(tail -3 "$dir/initdb.log")"
  port=$(free_port)
  cat >> "$dir/data/postgresql.conf" <<EOF
listen_addresses = '127.0.0.1'
port = $port
unix_socket_directories = '$sock'
fsync = off
synchronous_commit = off
full_page_writes = off
EOF
  setsid timeout "$LIFETIME" postgres -D "$dir/data" > "$dir/server.log" 2>&1 < /dev/null &
  pid=$!
  PID[$role]=$pid
  for i in $(seq 120); do
    pg_isready -q -h "$sock" -p "$port" && break
    alive "$pid" || break
    sleep 0.25
  done
  pg_isready -q -h "$sock" -p "$port" || die "the $role cluster did not start: $(tail -3 "$dir/server.log")"
  PORT[$role]=$port
  create_owner "$role" "$sock" "$port" || die "cannot create the owner role and database on the $role cluster"
}
# conn ROLE: libpq flags for the owner over that cluster's private socket.
conn() { printf '%s\n' -h "$sockets/$1" -p "${PORT[$1]}" -U "$OWNER" -d "$DB"; }
# sql ROLE ARGS...: psql as the owner.
sql() { local role=$1; shift; local -a c; mapfile -t c < <(conn "$role"); psql -XAtq -v ON_ERROR_STOP=1 "${c[@]}" "$@"; }
# spawn_on ROLE ARGS...: the spawn binary against that cluster (quiet: the URL).
spawn_on() {
  local -; set +x
  local role=$1; shift
  SPAWN_DATABASE_URL=$(dsn "$role") HOME=$work/home "$SPAWN_BIN" "$@"
}

# --- fingerprints ------------------------------------------------------------
# fingerprint ROLE DIR: per public base table, the sorted md5 of each row's
# text (row-by-row parity, independent of key or physical order), the row
# count, the login roles' privileges, and the /home/ckl row count.
fingerprint() {
  local role=$1 dir=$2 t
  mkdir -p "$dir/rows"
  sql "$role" -c "select c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace
                  where n.nspname = 'public' and c.relkind in ('r', 'p') order by 1" > "$dir/tables"
  : > "$dir/counts"
  while IFS= read -r t; do
    sql "$role" -c "select md5(x::text) h from public.\"$t\" x order by h" > "$dir/rows/$t"
    printf '%s %s\n' "$t" "$(wc -l < "$dir/rows/$t" | tr -d ' ')" >> "$dir/counts"
  done < "$dir/tables"
  # Only roles that exist: a cluster restored from a dump has none until init-db.
  sql "$role" > "$dir/privileges" <<SQL
with bases(b) as (values $(printf "('%s')," "${LOGIN_BASES[@]}" | sed 's/,$//')),
logins as (select b, r.rolname, r.rolcanlogin from bases join pg_roles r on r.rolname = spawn_login_role(b)),
rels as (select c.oid, c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace
          where n.nspname = 'public' and c.relkind in ('r', 'p', 'v', 'm')),
privs(p) as (values ('SELECT'), ('INSERT'), ('UPDATE'), ('DELETE'), ('TRUNCATE')),
funcs as (select p.oid, p.oid::regprocedure::text sig from pg_proc p join pg_namespace n on n.oid = p.pronamespace
           where n.nspname = 'public')
select l.b || ' table ' || r.relname || ' ' || pr.p
  from logins l, rels r, privs pr
 where has_table_privilege(l.rolname, r.oid, pr.p)
union all
select l.b || ' function ' || f.sig
  from logins l, funcs f
 where has_function_privilege(l.rolname, f.oid, 'EXECUTE')
union all
select l.b || ' login ' || l.rolcanlogin::text from logins l
order by 1;
SQL
  sql "$role" -c "select coalesce(max(id), 0) from spawn_events" > "$dir/max_event_id"
  : > "$dir/ckl"
  while IFS= read -r t; do
    printf '%s %s\n' "$t" "$(sql "$role" -c "select count(*) from public.\"$t\" x where x::text like '%/home/ckl%'")" >> "$dir/ckl"
  done < "$dir/tables"
}
ckl_total() { awk '{ n += $2 } END { print n + 0 }' "$1/ckl"; }
rows_total() { awk '{ n += $2 } END { print n + 0 }' "$1/counts"; }
count_of() { awk -v t="$2" '$1 == t { print $2 }' "$1/counts"; }
# new_events ROLE DIR: spawn_events written after fingerprint DIR, by name and agent.
new_events() {
  sql "$1" -F' ' -c "select coalesce(event_name, '-'), agent_id, count(*) from spawn_events
                     where id > $(cat "$2/max_event_id") group by 1, 2 order by 3 desc, 1 limit 12" | tr '\n' ';'
}

# same_data A B LABEL: every table of A is in B with the same row hashes.
same_data() {
  local a=$1 b=$2 label=$3 t diffs=0
  if ! diff -q "$a/tables" "$b/tables" >/dev/null; then
    bad "$label: table sets differ: $(diff "$a/tables" "$b/tables" | tr '\n' ' ')"
    return
  fi
  while IFS= read -r t; do
    if ! cmp -s "$a/rows/$t" "$b/rows/$t"; then
      diffs=$((diffs + 1))
      bad "$label: table $t differs ($(wc -l < "$a/rows/$t" | tr -d ' ') vs $(wc -l < "$b/rows/$t" | tr -d ' ') rows, $(diff "$a/rows/$t" "$b/rows/$t" | grep -c '^[<>]') changed row hashes)"
    fi
  done < "$a/tables"
  [ "$diffs" = 0 ] && ok "$label: $(wc -l < "$a/tables" | tr -d ' ') tables, $(rows_total "$a") rows, every row hash identical"
}

# gc_check ROLE LABEL ARGS...: spawn gc --db-only exits 0 with a bounded JSON
# report; prints its db section.
gc_check() {
  local role=$1 label=$2; shift 2
  local out=$work/gc-$role-$label.json rc=0
  spawn_on "$role" gc --db-only --json --rsi-dir "$work/rsi" "$@" > "$out" 2> "$out.err" || rc=$?
  local size
  size=$(wc -c < "$out" | tr -d ' ')
  if [ "$rc" = 0 ] && [ "$size" -le "$GC_OUTPUT_MAX" ] && grep -q '"dry_run"' "$out"; then
    ok "$role: spawn gc --db-only $* exits 0, $size bytes: $(tr -d ' \n' < "$out" | grep -o '"db":{[^}]*}' | head -1)"
  else
    bad "$role: spawn gc --db-only $* rc=$rc size=$size: $(head -c 400 "$out.err")"
  fi
}

# --- 1. legacy cluster with pre-cold-start state ----------------------------
t0=$(now_ms)
start_pg legacy
pg_version=$(sql legacy -c "select current_setting('server_version')")
log "server PostgreSQL $pg_version ($(command -v postgres)); pg_dump: $(pg_dump --version)"
spawn_on legacy init-db >/dev/null || die "spawn init-db on the legacy cluster failed"
sql legacy -v events="$EVENTS" > /dev/null <<'SQL'
begin;
-- 24 agents, one session each; events spread over them.
insert into spawn_agent_sessions (agent_id, session_id)
select 'agent_legacy_' || a, 'sess_legacy_' || a from generate_series(1, 24) a;
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
select 'agent_legacy_' || a, 'sess_legacy_' || a, 'exec_' || a || '_' || (g / 50),
       'bridge', 'ev_' || g,
       case g % 4
         when 0 then jsonb_build_object('name', 'execution.started', 'detail',
              jsonb_build_object('engine', 'claude', 'workspace',
                                 '/home/ckl/projects/Spawn/.claude/worktrees/agent-' || a))
         when 1 then jsonb_build_object('name', 'tool.used', 'detail',
              jsonb_build_object('tool', 'Bash', 'command', 'cargo test -p spawn-cli'))
         when 2 then jsonb_build_object('name', 'message.sent', 'detail',
              jsonb_build_object('text', 'step ' || g || ' ' || repeat('x', g % 97)))
         else jsonb_build_object('name', 'execution.finished', 'detail',
              jsonb_build_object('ok', g % 7 <> 0))
       end,
       row_number() over (partition by a order by g),
       1763000000000 + g * 1000
  from generate_series(1, :events) g, lateral (select 1 + g % 24 as a) x;
insert into spawn_session_state (session_id, agent_id, last_session_seq, last_event_id,
                                 last_event_at_ms, event_count)
select session_id, agent_id, max(session_seq), max(id), max(recorded_at_ms), count(*)
  from spawn_events group by session_id, agent_id;
-- 5 active missions on /home/ckl (the legacy host's checkout), 7 done elsewhere.
insert into mission_missions (text, origin, sources, state, created_at_ms, updated_at_ms)
select 'legacy mission ' || m || ' in /home/ckl/projects/Spawn', 'owner',
       jsonb_build_array(jsonb_build_object('repo', '/home/ckl/projects/Spawn', 'branch', 'main')),
       'active', 1763000000000 + m, 1763100000000 + m
  from generate_series(1, 5) m;
insert into mission_missions (text, origin, sources, state, summary, created_at_ms, updated_at_ms)
select 'finished mission ' || m, 'owner', '[]'::jsonb, 'done', 'landed',
       1762000000000 + m, 1762100000000 + m
  from generate_series(1, 7) m;
insert into mission_tasks (mission_id, kind, agent_id, session_id, brief, state, created_by,
                           created_at_ms, updated_at_ms)
select m.id, 'ephemeral', 'agent_legacy_' || (1 + (m.id * 3 + t) % 24), 'sess_legacy_' || (1 + (m.id * 3 + t) % 24),
       'task ' || t || ' of mission ' || m.id ||
         case when m.state = 'active' then ' (cwd /home/ckl/projects/Spawn)' else '' end,
       case when m.state = 'active' then 'assigned' else 'landed' end,
       'spawn_supervisor', m.created_at_ms + t, m.updated_at_ms + t
  from mission_missions m, generate_series(1, 3) t;
-- Agent queue: queued, delivered, an old delivered row past retention, and
-- delivering rows whose lease expired long ago (work for spawn_gc_sweep).
insert into spawn_agent_queue (terminal_address, agent_id, session_id, principal, idempotency_key,
                               mode, body, position, status, created_at_ms, updated_at_ms,
                               delivered_at_ms, initial_mode, initial_body_sha256, claimed_at_ms, lease_ms)
select 'term_' || (1 + q % 6), 'agent_legacy_' || (1 + q % 24), 'sess_legacy_' || (1 + q % 24),
       'human', 'idem_' || q, 'queue', 'cd /home/ckl/projects/Spawn && continue step ' || q,
       q * 1024,
       case when q <= 10 then 'queued' when q <= 30 then 'delivered' else 'delivering' end,
       case when q <= 30 then spawn_now_ms() - 3600000 else 1700000000000 end,
       case when q <= 30 then spawn_now_ms() - 3600000 else 1700000000000 end,
       case when q > 10 and q <= 30 then spawn_now_ms() - 3600000 end,
       'queue', md5('body' || q) || md5('body' || q),
       case when q > 30 then 1700000000000 end,
       60000
  from generate_series(1, 36) q;
commit;
SQL
# Every deploy runs init-db over live data: run it once more now, as the
# live database has had it, and report what it wrote over the seeded rows.
fingerprint legacy "$work/fp/seeded"
spawn_on legacy init-db >/dev/null || die "spawn init-db over the seeded legacy database failed"
fingerprint legacy "$work/fp/pre"
if cmp -s "$work/fp/seeded/counts" "$work/fp/pre/counts"; then
  ok "legacy: init-db over seeded data wrote nothing"
else
  log "note: init-db over the seeded data wrote: $(diff "$work/fp/seeded/counts" "$work/fp/pre/counts" | grep '^>' | tr '\n' ' '); new spawn_events: $(new_events legacy "$work/fp/seeded")"
fi
pre_ckl=$(ckl_total "$work/fp/pre")
log "seeded in $(secs $(( $(now_ms) - t0 ))) s: $(rows_total "$work/fp/pre") rows in $(wc -l < "$work/fp/pre/tables" | tr -d ' ') tables; spawn_events $(count_of "$work/fp/pre" spawn_events), mission_missions $(count_of "$work/fp/pre" mission_missions), mission_tasks $(count_of "$work/fp/pre" mission_tasks), spawn_agent_queue $(count_of "$work/fp/pre" spawn_agent_queue); /home/ckl rows $pre_ckl; $(wc -l < "$work/fp/pre/privileges" | tr -d ' ') privilege lines"
[ "$pre_ckl" -gt 0 ] || die "seeding left no /home/ckl rows"
[ "$(count_of "$work/fp/seeded" spawn_events)" = "$EVENTS" ] || die "seeded $(count_of "$work/fp/seeded" spawn_events) spawn_events, wanted $EVENTS"
pre_events=$(count_of "$work/fp/pre" spawn_events)
for b in "${LOGIN_BASES[@]}"; do
  grep -q "^$b login true\$" "$work/fp/pre/privileges" || bad "legacy: no login role for $b"
done
ok "legacy: 4 restricted logins; grants: $(for b in "${LOGIN_BASES[@]}"; do printf '%s=%s ' "$b" "$(grep -c "^$b " "$work/fp/pre/privileges")"; done)"

# --- 2. forward: archive, then clean remigrate ----------------------------
fwd0=$(now_ms)
key_file=$secrets/backup.key.k1
(set -C; head -c 32 /dev/urandom | base64 > "$key_file")
chmod 600 "$key_file"
ts=$(date -u +%Y%m%d-%H%M%S)
dump=$work/spawn-$ts.dump
sealed=$work/archive-store/spawn-$ts.dump.gpg
mapfile -t legacy_conn < <(conn legacy)
pg_dump -Fc "${legacy_conn[@]}" -f "$dump" || die "pg_dump failed"
toc=$(pg_restore -l "$dump") || die "pg_restore -l cannot read the dump"
grep -q 'TABLE DATA public spawn_events ' <<<"$toc" || die "the dump has no data for spawn_events"
dump_events=$(pg_restore -a -n public -t spawn_events -f - "$dump" |
  awk '/^COPY public\.spawn_events /{on=1; next} on && /^\\\.$/{on=0} on{n++} END{print n+0}')
dump_sha=$(sha256sum "$dump" | cut -d' ' -f1)
gpg "${gpg_common[@]}" --passphrase-file "$key_file" \
  --symmetric --cipher-algo AES256 --compress-algo none -o "$sealed" "$dump" || die "gpg encryption failed"
check_sha=$(gpg "${gpg_common[@]}" --passphrase-file "$key_file" -d "$sealed" | sha256sum | cut -d' ' -f1)
[ "$check_sha" = "$dump_sha" ] || die "the sealed archive does not open to the dump"
# What pg-backup.sh records as object metadata (x-amz-meta-sha256, -spawn-events).
printf 'sha256=%s\nspawn_events=%s\n' "$dump_sha" "$dump_events" > "$sealed.meta"
rm -f -- "$dump"
[ "$dump_events" = "$pre_events" ] && ok "archive: $(wc -c < "$sealed" | tr -d ' ') sealed bytes, spawn_events $dump_events in the dump, SHA-256 round-trips" \
  || bad "archive: the dump holds $dump_events spawn_events, the database $pre_events"
: > "$work/archive-verified"

# The recording systemctl: no unit is touched. The verify unit passes only
# when the archive above was proved, as spawn-backup-verify.service does.
cat > "$work/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "$DRILL_SYSTEMCTL_LOG"
case "${1-} ${2-}" in
  "--user start")
    [ "${3-}" = --wait ] || exit 64
    [ "${4-}" != spawn-backup-verify.service ] || [ -e "$DRILL_ARCHIVE_VERIFIED" ] || exit 1
    exit 0 ;;
  "--user stop") : > "$DRILL_SYSTEMCTL_STATE/${3:?}"; exit 0 ;;
  "--user is-active")
    if [ -e "$DRILL_SYSTEMCTL_STATE/${3:?}" ]; then echo inactive; else echo active; fi
    exit 0 ;;
esac
exit 64
EOF
chmod 700 "$work/bin/systemctl"

# clean_remigrate: clean-remigrate-db.sh --execute from legacy to fresh
# (quiet: both URLs).
clean_remigrate() {
  local -; set +x
  env -i PATH="/usr/local/bin:/usr/bin:/bin" HOME="$work/home" TMPDIR="$work/tmp" \
    DRILL_SYSTEMCTL_LOG="$work/systemctl.log" DRILL_SYSTEMCTL_STATE="$work/systemctl-state" \
    DRILL_ARCHIVE_VERIFIED="$work/archive-verified" \
    SYSTEMCTL="$work/bin/systemctl" SPAWN_BIN="$SPAWN_BIN" PSQL="$(command -v psql)" \
    SPAWN_DATABASE_URL="$(dsn legacy)" \
    SPAWN_CLEAN_DATABASE_URL="$(dsn fresh)" SPAWN_CLEAN_EXPECT_DATABASE="$DB" \
    bash "$CLEAN_SCRIPT" --execute --archive-dir "$work/remigrate-archive" \
      --confirm-clean-remigrate="$DB" > "$work/clean.out" 2>&1
}
start_pg fresh
clean_rc=0
clean_remigrate || clean_rc=$?
if [ "$clean_rc" = 0 ] && grep -q SUCCESS "$work/clean.out"; then
  ok "clean-remigrate-db.sh --execute: rc 0, init-db verified xid8, D6/provenance tables, triggers, 4 login roles"
else
  bad "clean-remigrate-db.sh rc=$clean_rc: $(tail -5 "$work/clean.out" | tr '\n' ' ')"
fi
expected_calls=$(printf '%s\n' \
  '--user start --wait spawn-backup.service' \
  '--user start --wait spawn-backup-bundle.service' \
  '--user start --wait spawn-backup-verify.service')
[ "$(head -3 "$work/systemctl.log" 2>/dev/null)" = "$expected_calls" ] \
  && [ "$(grep -c -- '--user stop' "$work/systemctl.log")" = 7 ] \
  && ok "systemctl: 3 backup units first, then 2 triggers + 5 writers stopped (recorded, none real)" \
  || bad "systemctl calls: $(tr '\n' ';' < "$work/systemctl.log" 2>/dev/null)"
[ -s "$work/remigrate-archive/nodes.json" ] && [ "$(stat -c %a "$work/remigrate-archive/nodes.json")" = 600 ] \
  && ok "node summary exported from legacy, mode 600" || bad "no mode-600 node summary in the remigrate archive"
[ -z "$(find "$work/tmp" -mindepth 1 -print -quit)" ] && ok "clean-remigrate left no temp files" \
  || bad "clean-remigrate left temp files: $(find "$work/tmp" -mindepth 1 | head -3 | tr '\n' ' ')"

fingerprint fresh "$work/fp/fresh"
fresh_ckl=$(ckl_total "$work/fp/fresh")
[ "$fresh_ckl" = 0 ] && ok "fresh: 0 /home/ckl rows (legacy had $pre_ckl)" \
  || bad "fresh: $fresh_ckl /home/ckl rows: $(awk '$2 > 0' "$work/fp/fresh/ckl" | tr '\n' ' ')"
for t in spawn_events mission_missions mission_tasks spawn_agent_queue; do
  [ "$(count_of "$work/fp/fresh" "$t")" = 0 ] || bad "fresh: $t holds $(count_of "$work/fp/fresh" "$t") rows"
done
ok "fresh: spawn_events/mission_missions/mission_tasks/spawn_agent_queue empty; $(rows_total "$work/fp/fresh") rows total (schema-seeded) in $(wc -l < "$work/fp/fresh/tables" | tr -d ' ') tables"
diff -q "$work/fp/pre/tables" "$work/fp/fresh/tables" >/dev/null \
  && ok "fresh: same $(wc -l < "$work/fp/fresh/tables" | tr -d ' ') tables as legacy" \
  || bad "fresh vs legacy table sets differ: $(diff "$work/fp/pre/tables" "$work/fp/fresh/tables" | tr '\n' ' ')"
cmp -s "$work/fp/pre/privileges" "$work/fp/fresh/privileges" \
  && ok "fresh: login roles' privilege matrix equals legacy's ($(wc -l < "$work/fp/fresh/privileges" | tr -d ' ') lines)" \
  || bad "fresh privilege matrix differs: $(diff "$work/fp/pre/privileges" "$work/fp/fresh/privileges" | head -6 | tr '\n' ' ')"
gc_check fresh dry
gc_check fresh apply --apply
fwd_ms=$(( $(now_ms) - fwd0 ))
log "FORWARD door: $(secs "$fwd_ms") s (archive + clean remigrate + verification + gc)"

# --- 3. reverse: wipe, restore, parity --------------------------------------
rev0=$(now_ms)
legacy_port=${PORT[legacy]}
stop_pg legacy
find "$work/pg/legacy" -depth -delete
[ ! -e "$work/pg/legacy" ] || die "the legacy cluster survived its removal"
! pg_isready -q -h 127.0.0.1 -p "$legacy_port" || die "the legacy cluster still answers"
ok "legacy cluster stopped and its data directory deleted"
start_pg restored
restored_dump=$work/restored.dump
gpg "${gpg_common[@]}" --passphrase-file "$key_file" -o "$restored_dump" -d "$sealed" \
  || die "decryption failed"
want_sha=$(env_value "$sealed.meta" sha256)
recorded_events=$(env_value "$sealed.meta" spawn_events)
[ "$(sha256sum "$restored_dump" | cut -d' ' -f1)" = "$want_sha" ] \
  && ok "decrypted archive matches the sealed SHA-256" || bad "decrypted archive SHA-256 mismatch"
restore_rc=0
mapfile -t restored_conn < <(conn restored)
pg_restore "${restored_conn[@]}" --no-owner --no-acl --exit-on-error "$restored_dump" \
  > "$work/restore.out" 2>&1 || restore_rc=$?
rm -f -- "$restored_dump"
[ "$restore_rc" = 0 ] && ok "pg_restore --no-owner --no-acl as $OWNER: rc 0" \
  || bad "pg_restore rc=$restore_rc: $(tail -5 "$work/restore.out" | tr '\n' ' ')"
fingerprint restored "$work/fp/restored-raw"
same_data "$work/fp/pre" "$work/fp/restored-raw" "restore (before init-db)"
[ "$(count_of "$work/fp/restored-raw" spawn_events)" = "$recorded_events" ] \
  && ok "restored spawn_events $recorded_events = the count sealed with the archive" \
  || bad "restored $(count_of "$work/fp/restored-raw" spawn_events) spawn_events, the archive recorded $recorded_events"
grep -q '^spawn_reader login true$' "$work/fp/restored-raw/privileges" \
  && bad "a fresh cluster already had the login roles before init-db" \
  || ok "restore alone leaves the fresh cluster without login roles (expected: pg_dump holds no roles)"
spawn_on restored init-db > "$work/restore-init.out" 2>&1 \
  && ok "spawn init-db on the restored database: rc 0" \
  || bad "spawn init-db on the restored database failed: $(tail -3 "$work/restore-init.out" | tr '\n' ' ')"
fingerprint restored "$work/fp/restored"
same_data "$work/fp/pre" "$work/fp/restored" "restore (after init-db)"
cmp -s "$work/fp/pre/counts" "$work/fp/restored/counts" \
  || log "init-db on the restored database wrote spawn_events: $(new_events restored "$work/fp/restored-raw")"
cmp -s "$work/fp/pre/privileges" "$work/fp/restored/privileges" \
  && ok "restored: privilege matrix equals the pre-archive one ($(wc -l < "$work/fp/restored/privileges" | tr -d ' ') lines)" \
  || bad "restored privilege matrix differs: $(diff "$work/fp/pre/privileges" "$work/fp/restored/privileges" | head -6 | tr '\n' ' ')"
[ "$(ckl_total "$work/fp/restored")" = "$pre_ckl" ] \
  && ok "restored: $pre_ckl /home/ckl rows, as before the archive" \
  || bad "restored: $(ckl_total "$work/fp/restored") /home/ckl rows, wanted $pre_ckl"
rev_ms=$(( $(now_ms) - rev0 ))
gc_check restored dry
log "REVERSE door: $(secs "$rev_ms") s (wipe + new cluster + decrypt + restore + init-db + parity)"
printf '%-22s %10s %10s %10s\n' table pre fresh restored
for t in spawn_events spawn_agent_sessions spawn_session_state mission_missions mission_tasks spawn_agent_queue; do
  printf '%-22s %10s %10s %10s\n' "$t" "$(count_of "$work/fp/pre" "$t")" "$(count_of "$work/fp/fresh" "$t")" "$(count_of "$work/fp/restored" "$t")"
done

# --- 4. no credential in anything the drill wrote --------------------------
# leaked: some password, or a database URL, is in a drill file outside the
# secrets directory (quiet: the passwords).
leaked() {
  local -; set +x
  local f
  for f in "$secrets"/*; do
    grep -RqsF --exclude-dir=secrets -- "$(< "$f")" "$work" "$sockets" && return 0
  done
  grep -RqsF --exclude-dir=secrets 'postgres://' "$work" "$sockets"
}
leaked && bad "a credential reached drill output" || ok "no password or database URL in any drill output"

[ "$failed" = 0 ] || { log "drill FAILED (PostgreSQL $pg_version)"; exit 1; }
log "drill PASSED on PostgreSQL $pg_version: forward $(secs "$fwd_ms") s, reverse $(secs "$rev_ms") s, total $(secs $(( $(now_ms) - t0 ))) s"
