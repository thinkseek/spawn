#!/usr/bin/env bash
# Always-On gate, dimension 3: cross-node operations (docs/always-on-gates.md).
#
# Blocked: the graceful-upgrade-with-in-flight-tasks and watchdog checks wait
# for hot-reload PR-B (#333) and PR-C1/C2; they are reported not_run, so this
# dimension cannot be GO yet.
#
# Runnable now, opt-in: the R2 encrypted backup round-trip, with credentials
# the operator gives (--r2-env-file, the r2.env format `spawn backup` reads).
# On two disposable servers (source and drill): `spawn init-db`, --events
# seeded spawn_events rows, then the real `spawn backup dump` (pg_dump,
# gpg AES-256 with a throwaway key made for this run, sha256 checked, PUT to
# R2) and `spawn backup verify` (GET, decrypt, sha256 against the record,
# pg_restore into a new database on the drill server, events and highest id
# compared with the record). Every object goes under
# SPAWN_BACKUP_PREFIX=locktest/always-on/<run>/: on the fleet's bucket that
# prefix is locked 1 day and expires after 2 (deploy/backup/README.md); on
# any other bucket its cleanup is the operator's. `spawn` runs with an
# emptied environment: its own HOME, key directory, GNUPGHOME and workspace
# root under the scratch directory, never the host's ~/.config/spawn or
# credentials directory. Writes <out>/cross_node.json and raw/cross_node/.
set -euo pipefail
# shellcheck source=scripts/always-on/lib.sh
. "$(dirname "$0")/lib.sh"

usage() {
  cat <<EOF
Usage: scripts/always-on/cross_node.sh --scratch DIR --out DIR [options]
$AO_COMMON_USAGE
  --r2-env-file FILE  R2 credentials (r2.env format) for the round-trip; without
                      it the round-trip is not_run
  --spawn-bin PATH    the spawn binary (default: build target/release/spawn)
  --events N          spawn_events rows to seed before the dump (default 2000)
EOF
}

R2_ENV="" SPAWN_BIN="" EVENTS=2000
ao_parse_common "$@"
set -- "${AO_REST[@]+"${AO_REST[@]}"}"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --r2-env-file) R2_ENV=${2-}; shift 2 ;;
    --spawn-bin) SPAWN_BIN=${2-}; shift 2 ;;
    --events) EVENTS=${2-}; shift 2 ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; ao_die "unknown option $1" ;;
  esac
done
[[ $EVENTS =~ ^[1-9][0-9]*$ ]] || ao_die "--events takes a positive whole number"

ao_init cross_node

if [ -z "$R2_ENV" ]; then
  ao_input r2_roundtrip not_requested
  printf '{"requested":false}\n' >"$AO_RAW/r2.json"
  rc=0
  ao_score || rc=$?
  exit "$rc"
fi

[ -f "$R2_ENV" ] && [ -r "$R2_ENV" ] || ao_die "--r2-env-file $R2_ENV is not a readable file"
R2_ENV=$(cd "$(dirname "$R2_ENV")" && pwd -P)/$(basename "$R2_ENV")
for tool in gpg gpgconf pg_dump pg_restore curl; do
  command -v "$tool" >/dev/null 2>&1 || ao_die "the R2 round-trip needs '$tool' on PATH"
done
if [ -z "$SPAWN_BIN" ]; then
  SPAWN_BIN=$(ao_target_dir)/release/spawn
  [ "$AO_SKIP_BUILD" -eq 1 ] || ao_step build_spawn cargo build --offline --release -p spawn-cli --bin spawn
fi
[ -x "$SPAWN_BIN" ] || ao_die "no spawn binary at $SPAWN_BIN"
PREFIX="locktest/always-on/${AO_RUN_DIR##*/}/"
ao_input r2_roundtrip requested
ao_input r2_prefix "$PREFIX"
ao_input seed_events "$EVENTS"
ao_binary spawn "$SPAWN_BIN"

ao_pg_start src
ao_pg_start drill
KEYS=$AO_RUN_DIR/keys
WS=$AO_RUN_DIR/ws
AO_GNUPGHOME=$AO_RUN_DIR/g
mkdir -m 700 "$KEYS" "$WS" "$AO_GNUPGHOME"
head -c 48 /dev/urandom | base64 | tr -d '\n' >"$KEYS/backup.key.k1"
chmod 600 "$KEYS/backup.key.k1"
SAFE_PATH="$AO_PG_BIN:/usr/local/bin:/usr/bin:/bin"

# spawn_run ARGS...: the spawn binary in an emptied environment, against the
# source server, its drill server and this run's key and prefix.
# shellcheck disable=SC2329  # invoked through ao_step
spawn_run() {
  local -
  set +x
  (
    while IFS= read -r v; do unset "$v" 2>/dev/null || true; done < <(compgen -e)
    export PATH="$SAFE_PATH" HOME="$AO_RUN_DIR/home" TMPDIR="$AO_RUN_DIR/tmp" GNUPGHOME="$AO_GNUPGHOME"
    SPAWN_DATABASE_URL=$(<"$(ao_pg_dir src)/url")
    SPAWN_BACKUP_DRILL_DATABASE_URL=$(<"$(ao_pg_dir drill)/url")
    export SPAWN_DATABASE_URL SPAWN_BACKUP_DRILL_DATABASE_URL
    export SPAWN_WORKSPACE_ROOT="$WS" SPAWN_BACKUP_KEY_DIR="$KEYS" SPAWN_BACKUP_KEY_FILE="$KEYS/backup.key.k1"
    export SPAWN_R2_ENV_FILE="$R2_ENV" SPAWN_BACKUP_PREFIX="$PREFIX" SPAWN_BACKUP_PG_BIN="$AO_PG_BIN"
    exec "$SPAWN_BIN" "$@"
  )
}

ao_step init_db spawn_run init-db
# The seed is deploy/test-coldstart-restore.sh's event log, without its missions and queue.
ao_step seed ao_psql src -q -v events="$EVENTS" <<'SQL'
begin;
insert into spawn_agent_sessions (agent_id, session_id)
select 'agent_ao_' || a, 'sess_ao_' || a from generate_series(1, 24) a;
insert into spawn_events (agent_id, session_id, execution_id, source, source_event_id,
                          kind, session_seq, recorded_at_ms)
select 'agent_ao_' || a, 'sess_ao_' || a, 'exec_' || a || '_' || (g / 50), 'bridge', 'ev_' || g,
       jsonb_build_object('name', 'message.sent', 'detail', jsonb_build_object('text', 'step ' || g)),
       row_number() over (partition by a order by g), 1763000000000 + g * 1000
  from generate_series(1, :events) g, lateral (select 1 + g % 24 as a) x;
insert into spawn_session_state (session_id, agent_id, last_session_seq, last_event_id,
                                 last_event_at_ms, event_count)
select session_id, agent_id, max(session_seq), max(id), max(recorded_at_ms), count(*)
  from spawn_events where agent_id like 'agent_ao_%' group by session_id, agent_id;
commit;
SQL
counts=$(ao_psql src -Atqc "select count(*) || ',' || coalesce(max(id), 0) from spawn_events") || counts=""
[[ $counts =~ ^[0-9]+,[0-9]+$ ]] || counts="0,0"
ao_step backup_dump spawn_run backup dump >"$AO_RAW/dump.log" 2>&1
dump_rc=$AO_LAST_RC
ao_step backup_verify spawn_run backup verify >"$AO_RAW/verify.log" 2>&1
verify_rc=$AO_LAST_RC
printf '{"requested":true,"prefix":"%s","seeded_events":%s,"seeded_max_id":%s,"dump_rc":%d,"verify_rc":%d}\n' \
  "$PREFIX" "${counts%%,*}" "${counts##*,}" "$dump_rc" "$verify_rc" >"$AO_RAW/r2.json"

rc=0
ao_score || rc=$?
exit "$rc"
