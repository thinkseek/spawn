#!/usr/bin/env bash
# Always-On gate, dimension 2: the control plane on a 1 CPU / 1 GiB
# PostgreSQL 17 with max_connections=30 (docs/always-on-gates.md).
#
# One disposable server in the envelope (--pg-limit; only `systemd` can give
# a GO), sampled every 0.5 s for connections, deadlocks and memory while it
# carries, in turn:
# 1. always_on_control_plane_bench: concurrent multi-session EventLog
#    appends read back through the xid8 watermark (missed, duplicate and
#    out-of-order reads, deterministic (commit_xid, id) inversions, xmin
#    holdbacks), then multi-shard Bridge claims (claim_for_shard + finish);
# 2. the 1000-concurrent-request `spawn serve` test
#    (thousand_concurrent_http_requests_stay_bounded_under_1c1g_pg) with its
#    SPAWN_TEST_DATABASE_URL on this server.
# The cgroup's limits are read at start, its OOM counter and memory peak at
# the end, before the server stops. Writes <out>/control_plane.json and
# raw/control_plane/.
set -euo pipefail
# shellcheck source=scripts/always-on/lib.sh
. "$(dirname "$0")/lib.sh"

usage() {
  cat <<EOF
Usage: scripts/always-on/control_plane.sh --scratch DIR --out DIR [options]
$AO_COMMON_USAGE
  --sessions N              concurrent agent sessions (default 16)
  --events-per-session N    events each session appends (default 64)
  --shards N                Bridge shards claiming at once (default 4)
  --commands-per-session N  commands each session submits (default 16)
  --writer-pool N           concurrent writer connections (default 8)
  --skip-serve-test         do not run the 1000-request serve test (its check is then not_run)
EOF
}

SESSIONS=16 EVENTS=64 SHARDS=4 COMMANDS=16 WRITERS=8 SERVE_TEST=run
SERVE_TEST_NAME=thousand_concurrent_http_requests_stay_bounded_under_1c1g_pg
ao_parse_common "$@"
set -- "${AO_REST[@]+"${AO_REST[@]}"}"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --sessions) SESSIONS=${2-}; shift 2 ;;
    --events-per-session) EVENTS=${2-}; shift 2 ;;
    --shards) SHARDS=${2-}; shift 2 ;;
    --commands-per-session) COMMANDS=${2-}; shift 2 ;;
    --writer-pool) WRITERS=${2-}; shift 2 ;;
    --skip-serve-test) SERVE_TEST=skipped; shift ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; ao_die "unknown option $1" ;;
  esac
done
for n in "$SESSIONS" "$EVENTS" "$SHARDS" "$COMMANDS" "$WRITERS"; do
  [[ $n =~ ^[1-9][0-9]*$ ]] || ao_die "numeric options take positive whole numbers, got '$n'"
done

ao_init control_plane

CP_BIN=$(ao_target_dir)/release/examples/always_on_control_plane_bench
ao_input sessions "$SESSIONS"
ao_input events_per_session "$EVENTS"
ao_input shards "$SHARDS"
ao_input commands_per_session "$COMMANDS"
ao_input writer_pool "$WRITERS"
ao_input serve_test "$SERVE_TEST"
ao_binary always_on_control_plane_bench "$CP_BIN"

ao_build_examples always_on_control_plane_bench
[ -x "$CP_BIN" ] || ao_log "missing $CP_BIN: the bench step will fail"
if [ "$SERVE_TEST" = run ]; then
  # Built before the server starts, so compile time is not inside the envelope's window.
  ao_step serve_build cargo test --offline --release -p spawn-cli --bin spawn --no-run
fi

ao_pg_start main
ao_cgroup main "$AO_RAW/cgroup_start.json" || ao_log "could not read the server's cgroup"
ao_phase idle
ao_monitor_start main "$AO_RAW/samples.jsonl"
sleep 2

ao_phase cp_bench
ao_step cp_bench ao_with_url SPAWN_BENCH_DATABASE_URL main "$CP_BIN" \
  --sessions "$SESSIONS" --events-per-session "$EVENTS" --shards "$SHARDS" \
  --commands-per-session "$COMMANDS" --writer-pool "$WRITERS" \
  --archive-root "$AO_RUN_DIR/archive" >"$AO_RAW/cp.json"

if [ "$SERVE_TEST" = run ]; then
  ao_phase serve_burst
  ao_step serve_burst ao_with_url SPAWN_TEST_DATABASE_URL main \
    cargo test --offline --release -p spawn-cli --bin spawn -- \
    --test-threads=1 --nocapture "$SERVE_TEST_NAME" >"$AO_RAW/serve.log" 2>&1
fi

ao_phase end
sleep 1
ao_monitor_stop
ao_cgroup main "$AO_RAW/cgroup_end.json" || ao_log "could not read the server's cgroup at the end"
ver=$(ao_psql main -Atqc "show server_version") || ver=""
num=$(ao_psql main -Atqc "show server_version_num") || num=""
maxc=$(ao_psql main -Atqc "show max_connections") || maxc=""
if [[ $num =~ ^[0-9]+$ ]] && [[ $maxc =~ ^[0-9]+$ ]]; then
  printf '{"server_version":"%s","server_version_num":%s,"max_connections":%s}\n' "$ver" "$num" "$maxc" >"$AO_RAW/pg.json"
fi
cp "$(ao_pg_dir main)/server.log" "$AO_RAW/pg_server.log" 2>/dev/null || true

rc=0
ao_score || rc=$?
exit "$rc"
