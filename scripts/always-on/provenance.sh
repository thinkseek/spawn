#!/usr/bin/env bash
# Always-On gate, dimension 4: context and work-hour completeness
# (docs/always-on-gates.md). Runs always_on_control_plane_bench's
# attribution part on a disposable server: --attribution-tasks ephemeral
# tasks through the real Bridge::work()/poll() (transcripts in a local
# archive, PostgreSQL cost views), each task's agent_id, execution_id,
# task_id, model_label, transcript_ref, duration and tokens/cost read back
# from independent sources (mission_tasks/prov_task_facts, executions,
# prov_execution_agents + spawn_events, the archived transcript bytes,
# cost_window, scorecard_facts) and cross-checked, plus 12 mutated
# observations that must each be caught. The same binary also runs its
# event-log and shard-claim load; dimension 2 judges those, this one
# ignores them. Writes <out>/provenance.json and raw/provenance/.
set -euo pipefail
# shellcheck source=scripts/always-on/lib.sh
. "$(dirname "$0")/lib.sh"

usage() {
  cat <<EOF
Usage: scripts/always-on/provenance.sh --scratch DIR --out DIR [options]
$AO_COMMON_USAGE
  --attribution-tasks N   Bridge-driven tasks to trace (default 16)
EOF
}

TASKS=16
ao_parse_common "$@"
set -- "${AO_REST[@]+"${AO_REST[@]}"}"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --attribution-tasks) TASKS=${2-}; shift 2 ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; ao_die "unknown option $1" ;;
  esac
done
[[ $TASKS =~ ^[1-9][0-9]*$ ]] || ao_die "--attribution-tasks takes a positive whole number"

ao_init provenance

CP_BIN=$(ao_target_dir)/release/examples/always_on_control_plane_bench
ao_input attribution_tasks "$TASKS"
ao_binary always_on_control_plane_bench "$CP_BIN"

ao_build_examples always_on_control_plane_bench
[ -x "$CP_BIN" ] || ao_log "missing $CP_BIN: the bench step will fail"

ao_pg_start main
ao_step cp_bench ao_with_url SPAWN_BENCH_DATABASE_URL main "$CP_BIN" \
  --attribution-tasks "$TASKS" --archive-root "$AO_RUN_DIR/archive" >"$AO_RAW/cp.json"

rc=0
ao_score || rc=$?
exit "$rc"
