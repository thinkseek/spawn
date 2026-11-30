# shellcheck shell=bash
# Shared by the Always-On gate harnesses (docs/always-on-gates.md); sourced,
# never run. Linux, bash >= 4.4, python3.
#
# Isolation, for every harness:
# - Everything it creates lives in one new directory, mktemp'd under the
#   caller's --scratch root ($AO_RUN_DIR, mode 700): PostgreSQL data, its
#   socket, passwords, bench scratch. The exit trap stops what it started
#   and removes that directory (--keep leaves it). Nothing else is removed:
#   the only other path a harness may create is the L1 directory d6.sh makes
#   under an explicit --l1-root, removed the same way.
# - Its PostgreSQL servers listen on no TCP port (listen_addresses = ''),
#   only on a socket in their own mode-700 directory, run under `timeout
#   --lifetime` (a harness killed before its trap leaves no server behind for
#   long), and are stopped by the process id this harness recorded, never by
#   name or pattern. The superuser's password (scram over TCP, unused) is a
#   fresh random one in a mode-600 file; the socket login is trust.
# - No inherited PG* variable and no SPAWN_*DATABASE_URL* variable survives
#   into the harness: nothing it runs can reach a live database.
# - The 1 CPU / 1 GiB envelope (--pg-limit): `systemd` runs postgres in a
#   transient user scope (CPUQuota=100%, MemoryMax=1G, MemorySwapMax=0), the
#   only mode the control-plane gate accepts. `taskset` pins it to one CPU
#   and relies on its memory settings: a measurement, never a GO (no kernel
#   memory cap). `none` runs it unconstrained. `auto` picks systemd when a
#   user scope can be made, else taskset.

AO_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
AO_REPO=$(cd "$AO_DIR/../.." && pwd)
AO_SCRATCH="" AO_OUT="" AO_PG_BIN="" AO_PG_LIMIT=auto AO_SKIP_BUILD=0 AO_KEEP=0 AO_LIFETIME=14400
AO_RUN_DIR="" AO_RAW="" AO_STEPS="" AO_DIM="" AO_MON_PID="" AO_PG_SEQ=0
AO_REST=() AO_INPUTS=() AO_BINARIES=() AO_EXTRA_DIRS=()
declare -A AO_PG_LAUNCHER=() AO_PG_UNIT=()
# The server's settings: the small control-plane box's (max_connections=30).
AO_PG_CONF=(
  "max_connections = 30"
  "shared_buffers = 128MB"
  "work_mem = 4MB"
  "maintenance_work_mem = 32MB"
  "effective_cache_size = 512MB"
  "fsync = on"
  "synchronous_commit = on"
  "log_lock_waits = on"
)

ao_log() { printf '[always-on %s] %s\n' "${AO_DIM:-?}" "$*" >&2; }
ao_die() { ao_log "error: $*"; exit 2; }

# shellcheck disable=SC2034  # read by each harness's usage()
AO_COMMON_USAGE='  --scratch DIR     root for every file the harness makes (required; a new
                    ao.XXXXXX directory under it, removed at exit)
  --out DIR         report directory: <dim>.json, raw/<dim>/ (required)
  --pg-bin DIR      PostgreSQL programs (initdb, postgres, pg_ctl, psql ...);
                    default: PATH
  --pg-limit MODE   auto (default) | systemd | taskset | none
  --skip-build      reuse already built binaries
  --keep            keep the scratch directory (debugging)
  --lifetime SECS   upper bound on each server'"'"'s life (default 14400)'

# ao_parse_common ARGS...: the common flags; the rest go to AO_REST.
ao_parse_common() {
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --scratch) AO_SCRATCH=${2-}; shift 2 ;;
      --out) AO_OUT=${2-}; shift 2 ;;
      --pg-bin) AO_PG_BIN=${2-}; shift 2 ;;
      --pg-limit) AO_PG_LIMIT=${2-}; shift 2 ;;
      --skip-build) AO_SKIP_BUILD=1; shift ;;
      --keep) AO_KEEP=1; shift ;;
      --lifetime) AO_LIFETIME=${2-}; shift 2 ;;
      *) AO_REST+=("$1"); shift ;;
    esac
  done
}

# ao_init DIM: validate, make the run directory, install the exit trap.
ao_init() {
  AO_DIM=$1
  [ "${BASH_VERSINFO[0]}" -gt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -ge 4 ]; } \
    || ao_die "bash >= 4.4 is required"
  [ "$(uname -s)" = Linux ] || ao_die "Linux only (/proc, cgroups, systemd-run)"
  [ -n "$AO_SCRATCH" ] || ao_die "--scratch DIR is required"
  [ -n "$AO_OUT" ] || ao_die "--out DIR is required"
  [[ $AO_SCRATCH =~ ^/[A-Za-z0-9._/-]+$ ]] || ao_die "--scratch must be an absolute path of [A-Za-z0-9._/-]"
  [ -d "$AO_SCRATCH" ] && [ -w "$AO_SCRATCH" ] || ao_die "--scratch $AO_SCRATCH is not a writable directory"
  local real
  real=$(cd "$AO_SCRATCH" && pwd -P)
  case "$real" in
    / | /proc* | /sys* | /dev | /boot* | /etc* | /usr* | /bin* | /sbin* | /lib*) ao_die "--scratch $real is a system path" ;;
  esac
  [ "$real" != "$(cd ~ && pwd -P)" ] || ao_die "--scratch may not be \$HOME itself; give a directory under it"
  # Socket path: <scratch>/ao.XXXXXX/p-<name>/s/.s.PGSQL.5432 within 107 bytes.
  [ "$(( ${#AO_SCRATCH} + 40 ))" -le 104 ] || ao_die "--scratch is too long for a Unix socket path (keep it under 64 bytes)"
  [[ $AO_LIFETIME =~ ^[1-9][0-9]*$ ]] || ao_die "--lifetime must be whole seconds"
  if [ -n "$AO_PG_BIN" ]; then
    [ -x "$AO_PG_BIN/postgres" ] || ao_die "--pg-bin $AO_PG_BIN has no postgres"
    PATH="$AO_PG_BIN:$PATH"
  fi
  local tool
  for tool in python3 timeout setsid initdb postgres pg_ctl pg_isready createdb psql; do
    command -v "$tool" >/dev/null 2>&1 || ao_die "required tool '$tool' not on PATH"
  done
  AO_PG_BIN=$(dirname "$(command -v postgres)")
  # Nothing inherited may point a client at a live server.
  local v
  while IFS= read -r v; do
    case "$v" in PG* | SPAWN_*DATABASE_URL*) unset "$v" ;; esac
  done < <(compgen -e)
  ao_resolve_limit
  mkdir -p "$AO_OUT"
  AO_OUT=$(cd "$AO_OUT" && pwd -P)
  AO_RAW=$AO_OUT/raw/$AO_DIM
  if [ -d "$AO_RAW" ] && [ -n "$(ls -A "$AO_RAW")" ]; then
    ao_die "$AO_RAW already holds a run's raw output; give a new --out"
  fi
  mkdir -p "$AO_RAW"
  AO_STEPS=$AO_RAW/steps.jsonl
  : >"$AO_STEPS"
  umask 077
  AO_RUN_DIR=$(mktemp -d "$AO_SCRATCH/ao.XXXXXX")
  trap ao_cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  mkdir -p "$AO_RUN_DIR/home" "$AO_RUN_DIR/tmp"
  export TMPDIR=$AO_RUN_DIR/tmp
  ao_input scratch_dir "$AO_RUN_DIR"
  ao_input pg_limit "$AO_PG_LIMIT"
  ao_input pg_bin "$AO_PG_BIN"
  ao_input pg_conf "$(IFS=';'; printf '%s' "${AO_PG_CONF[*]}")"
  ao_log "scratch $AO_RUN_DIR, report $AO_OUT, PostgreSQL $(postgres --version), limit $AO_PG_LIMIT"
}

ao_resolve_limit() {
  case "$AO_PG_LIMIT" in
    auto)
      if command -v systemd-run >/dev/null 2>&1 && systemd-run --user --scope --quiet true >/dev/null 2>&1; then
        AO_PG_LIMIT=systemd
      elif command -v taskset >/dev/null 2>&1; then
        AO_PG_LIMIT=taskset
      else
        AO_PG_LIMIT=none
      fi ;;
    systemd)
      if ! command -v systemd-run >/dev/null 2>&1 || ! command -v systemctl >/dev/null 2>&1; then
        ao_die "--pg-limit systemd needs systemd-run and systemctl"
      fi ;;
    taskset) command -v taskset >/dev/null 2>&1 || ao_die "--pg-limit taskset needs taskset" ;;
    none) ;;
    *) ao_die "--pg-limit must be auto, systemd, taskset or none" ;;
  esac
}

# ao_input KEY VALUE / ao_binary NAME PATH: recorded in <dim>.json.
ao_input() { AO_INPUTS+=(--input "$1=$2"); }
ao_binary() { AO_BINARIES+=(--binary "$1=$2"); }

# ao_step NAME CMD...: run CMD, record its exit code and seconds; never
# aborts the harness (a failed step fails its checks). Sets AO_LAST_RC.
ao_step() {
  local name=$1 start=$SECONDS
  shift
  AO_LAST_RC=0
  ao_log "step $name"
  "$@" || AO_LAST_RC=$?
  printf '{"step":"%s","rc":%d,"seconds":%d}\n' "$name" "$AO_LAST_RC" "$((SECONDS - start))" >>"$AO_STEPS"
  [ "$AO_LAST_RC" -eq 0 ] || ao_log "step $name exited $AO_LAST_RC"
  return 0
}

ao_target_dir() { printf '%s' "${CARGO_TARGET_DIR:-$AO_REPO/target}"; }

# ao_build_examples NAME...: release-build spawn-host examples (unless --skip-build).
ao_build_examples() {
  [ "$AO_SKIP_BUILD" -eq 0 ] || return 0
  local args=() name
  for name in "$@"; do args+=(--example "$name"); done
  ao_step build_examples cargo build --offline --release -p spawn-host "${args[@]}"
}

# ao_pg_dir NAME / ao_pg_sock NAME: a server's directory and socket directory.
ao_pg_dir() { printf '%s/p-%s' "$AO_RUN_DIR" "$1"; }
ao_pg_sock() { printf '%s/p-%s/s' "$AO_RUN_DIR" "$1"; }

# ao_pg_start NAME: a fresh cluster with database spawn_bench, started.
ao_pg_start() {
  local name=$1 dir pw
  dir=$(ao_pg_dir "$name")
  mkdir -m 700 "$dir" "$dir/s"
  od -An -tx1 -N16 /dev/urandom | tr -d ' \n' >"$dir/pw"
  initdb -D "$dir/data" -U postgres --auth-local=trust --auth-host=scram-sha-256 --pwfile="$dir/pw" \
    --encoding=UTF8 --locale=C >"$dir/initdb.log" 2>&1 \
    || ao_die "initdb for $name failed: $(tail -3 "$dir/initdb.log")"
  {
    printf "listen_addresses = ''\nport = 5432\nunix_socket_directories = '%s'\n" "$dir/s"
    printf '%s\n' "${AO_PG_CONF[@]}"
  } >>"$dir/data/postgresql.conf"
  ao_pg_launch "$name"
  createdb -h "$dir/s" -U postgres spawn_bench || ao_die "createdb on $name failed"
  pw=$(<"$dir/pw")
  printf 'postgres://postgres:%s@localhost/spawn_bench?host=%s' "$pw" "$dir/s" >"$dir/url"
}

# ao_pg_launch NAME: start (or restart) the server on its existing data.
ao_pg_launch() {
  local name=$1 dir unit="" cpu
  dir=$(ao_pg_dir "$name")
  AO_PG_SEQ=$((AO_PG_SEQ + 1))
  case "$AO_PG_LIMIT" in
    systemd)
      unit="ao-pg-${AO_RUN_DIR##*/ao.}-$name-$AO_PG_SEQ.scope"
      systemd-run --user --scope --quiet --unit="$unit" \
        -p CPUQuota=100% -p MemoryMax=1G -p MemorySwapMax=0 \
        timeout "$AO_LIFETIME" postgres -D "$dir/data" >>"$dir/server.log" 2>&1 </dev/null &
      ;;
    taskset)
      cpu=$(( $(nproc) - 1 ))
      setsid timeout "$AO_LIFETIME" taskset -c "$cpu" postgres -D "$dir/data" >>"$dir/server.log" 2>&1 </dev/null &
      ;;
    none)
      setsid timeout "$AO_LIFETIME" postgres -D "$dir/data" >>"$dir/server.log" 2>&1 </dev/null &
      ;;
  esac
  AO_PG_LAUNCHER[$name]=$!
  AO_PG_UNIT[$name]=$unit
  for _ in $(seq 240); do
    pg_isready -q -h "$dir/s" -U postgres && [ -f "$dir/data/postmaster.pid" ] && return 0
    kill -0 "${AO_PG_LAUNCHER[$name]}" 2>/dev/null || break
    sleep 0.25
  done
  ao_die "PostgreSQL $name did not start: $(tail -5 "$dir/server.log" 2>/dev/null)"
}

# ao_pg_pid NAME: the postmaster's process id.
ao_pg_pid() { head -n 1 "$(ao_pg_dir "$1")/data/postmaster.pid" | tr -d '[:space:]'; }

# ao_pg_stop NAME: stop the server this harness started; its data stays.
ao_pg_stop() {
  local name=$1 dir launcher
  launcher=${AO_PG_LAUNCHER[$name]-}
  [ -n "$launcher" ] || return 0
  dir=$(ao_pg_dir "$name")
  if [ -f "$dir/data/postmaster.pid" ]; then
    pg_ctl -D "$dir/data" -m fast -w -t 60 stop >/dev/null 2>&1 \
      || pg_ctl -D "$dir/data" -m immediate -w -t 20 stop >/dev/null 2>&1 || true
  fi
  for _ in $(seq 40); do kill -0 "$launcher" 2>/dev/null || break; sleep 0.25; done
  if kill -0 "$launcher" 2>/dev/null; then
    ao_log "server $name did not stop; killing the process this harness started ($launcher)"
    kill -KILL -- "-$launcher" 2>/dev/null || kill -KILL "$launcher" 2>/dev/null || true
  fi
  wait "$launcher" 2>/dev/null || true
  if [ -n "${AO_PG_UNIT[$name]-}" ]; then
    systemctl --user stop "${AO_PG_UNIT[$name]}" >/dev/null 2>&1 || true
  fi
  unset 'AO_PG_LAUNCHER[$name]' 'AO_PG_UNIT[$name]'
}

# ao_with_url VAR NAME CMD...: CMD with VAR set to server NAME's URL (the
# password never enters an argv or an xtrace line).
ao_with_url() {
  local -
  set +x
  local var=$1 name=$2
  shift 2
  ( export "$var=$(<"$(ao_pg_dir "$name")/url")"; exec "$@" )
}

# ao_psql NAME ARGS...: psql as the superuser over the private socket.
ao_psql() {
  local name=$1
  shift
  psql -X -v ON_ERROR_STOP=1 -h "$(ao_pg_sock "$name")" -U postgres -d spawn_bench "$@"
}

ao_phase() { printf '%s' "$1" >"$AO_RUN_DIR/phase"; }

# ao_monitor_start NAME OUT: sample server NAME every 0.5 s into OUT.
ao_monitor_start() {
  local name=$1 out=$2 dir
  dir=$(ao_pg_dir "$name")
  rm -f "$AO_RUN_DIR/monitor.stop"
  python3 -I "$AO_DIR/pgprobe.py" sample-loop --psql "$(command -v psql)" --sock "$dir/s" --db spawn_bench \
    --pgdata "$dir/data" --out "$out" --phase-file "$AO_RUN_DIR/phase" --stop-file "$AO_RUN_DIR/monitor.stop" &
  AO_MON_PID=$!
}

ao_monitor_stop() {
  [ -n "$AO_MON_PID" ] || return 0
  : >"$AO_RUN_DIR/monitor.stop"
  for _ in $(seq 40); do kill -0 "$AO_MON_PID" 2>/dev/null || break; sleep 0.25; done
  kill "$AO_MON_PID" 2>/dev/null || true
  wait "$AO_MON_PID" 2>/dev/null || true
  AO_MON_PID=""
}

# ao_cgroup NAME OUT: pgprobe's cgroup facts of server NAME's postmaster.
ao_cgroup() {
  local name=$1 out=$2
  python3 -I "$AO_DIR/pgprobe.py" cgroup --pid "$(ao_pg_pid "$name")" \
    ${AO_PG_UNIT[$name]:+--unit "${AO_PG_UNIT[$name]}"} >"$out"
}

# ao_score: write $AO_OUT/<dim>.json; returns its exit code (0 GO, 1 NO-GO, 3 INCOMPLETE).
ao_score() {
  local rc=0
  python3 -I "$AO_DIR/score.py" dim "$AO_DIM" --raw "$AO_RAW" --out "$AO_OUT/$AO_DIM.json" \
    --pg-bin "$AO_PG_BIN" "${AO_INPUTS[@]}" "${AO_BINARIES[@]}" || rc=$?
  return "$rc"
}

ao_cleanup() {
  local rc=$? name dir
  set +e
  ao_monitor_stop
  for name in "${!AO_PG_LAUNCHER[@]}"; do ao_pg_stop "$name"; done
  if [ -n "${AO_GNUPGHOME-}" ] && [ -d "$AO_GNUPGHOME" ]; then
    gpgconf --homedir "$AO_GNUPGHOME" --kill gpg-agent >/dev/null 2>&1
  fi
  if [ "$AO_KEEP" -eq 1 ]; then
    ao_log "kept $AO_RUN_DIR ${AO_EXTRA_DIRS[*]}"
    return "$rc"
  fi
  for dir in "${AO_EXTRA_DIRS[@]}" "$AO_RUN_DIR"; do
    case "$dir" in
      */ao.* | */ao-l1.*) rm -rf -- "$dir" ;;
      "") ;;
      *) ao_log "not removing $dir: not a directory this harness made" ;;
    esac
  done
  return "$rc"
}
