#!/usr/bin/env bash
# Always-On gate, dimension 1: D6 storage and concurrent branches
# (docs/always-on-gates.md). Runs the storage_benchmark example (pure D6:
# L1 tmpfs + FastCDC + CAS Merkle + PostgreSQL ref ledger) at 8 and 16
# concurrent branches, --repeats times each, every run with concurrent
# landings and a SIGKILL + torn-journal drill; then stops PostgreSQL,
# restarts it on the same data and re-verifies the last 16-branch run's
# crash state in a fresh process with a newly injected torn tail. Writes
# <out>/d6.json (score.py) and raw/d6/.
set -euo pipefail
# shellcheck source=scripts/always-on/lib.sh
. "$(dirname "$0")/lib.sh"

usage() {
  cat <<EOF
Usage: scripts/always-on/d6.sh --scratch DIR --out DIR [options]
$AO_COMMON_USAGE
  --l1-root DIR     a tmpfs directory for D6's L1 upper layers (default:
                    the scratch directory, which then must be on tmpfs);
                    a new ao-l1.XXXXXX directory is made under it
  --repeats N       runs per branch count (default 3; >= 2 to judge p95 stability)
  --iterations N    measured checkpoint cycles per branch (default 12)
  --warmup N        warm-up cycles per branch (default 2)
  --files N         files per branch workspace (default 128)
  --file-bytes N    bytes per file (default 4096)
  --fastcdc-bytes N oversized FastCDC file per branch, > 4 MiB (default 5242880)
  --pg-pool-size N  PostgreSQL pool of the 16-branch run (default 12)
EOF
}

L1_ROOT="" REPEATS=3 ITERATIONS=12 WARMUP=2 FILES=128 FILE_BYTES=4096 FASTCDC_BYTES=5242880 POOL_16=12
ao_parse_common "$@"
set -- "${AO_REST[@]+"${AO_REST[@]}"}"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --l1-root) L1_ROOT=${2-}; shift 2 ;;
    --repeats) REPEATS=${2-}; shift 2 ;;
    --iterations) ITERATIONS=${2-}; shift 2 ;;
    --warmup) WARMUP=${2-}; shift 2 ;;
    --files) FILES=${2-}; shift 2 ;;
    --file-bytes) FILE_BYTES=${2-}; shift 2 ;;
    --fastcdc-bytes) FASTCDC_BYTES=${2-}; shift 2 ;;
    --pg-pool-size) POOL_16=${2-}; shift 2 ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; ao_die "unknown option $1" ;;
  esac
done
for n in "$REPEATS" "$ITERATIONS" "$WARMUP" "$FILES" "$FILE_BYTES" "$FASTCDC_BYTES" "$POOL_16"; do
  [[ $n =~ ^[0-9]+$ ]] || ao_die "numeric options take whole numbers, got '$n'"
done
[ "$REPEATS" -ge 1 ] || ao_die "--repeats must be >= 1"

ao_init d6

if [ -n "$L1_ROOT" ]; then
  [ -d "$L1_ROOT" ] && [ -w "$L1_ROOT" ] || ao_die "--l1-root $L1_ROOT is not a writable directory"
  L1_BASE=$(mktemp -d "$L1_ROOT/ao-l1.XXXXXX")
  AO_EXTRA_DIRS+=("$L1_BASE")
else
  L1_BASE=$AO_RUN_DIR/l1
  mkdir "$L1_BASE"
fi
L1_FS=$(stat -f -c %T "$L1_BASE" 2>/dev/null || echo unknown)
[ "$L1_FS" = tmpfs ] || ao_log "warning: L1 root $L1_BASE is on $L1_FS, not tmpfs: d6.l1_tmpfs will fail"
SOURCE_REV=$(git -C "$AO_REPO" rev-parse HEAD)
STORAGE_BIN=$(ao_target_dir)/release/examples/storage_benchmark

ao_input l1_root "$L1_BASE"
ao_input l1_fs_type "$L1_FS"
ao_input repeats "$REPEATS"
ao_input iterations "$ITERATIONS"
ao_input warmup "$WARMUP"
ao_input files "$FILES"
ao_input file_bytes "$FILE_BYTES"
ao_input fastcdc_bytes "$FASTCDC_BYTES"
ao_input pg_pool_size "8:8,16:$POOL_16"
ao_binary storage_benchmark "$STORAGE_BIN"

ao_build_examples storage_benchmark
[ -x "$STORAGE_BIN" ] || ao_log "missing $STORAGE_BIN: every run step will fail"

ao_pg_start main
MANIFEST=$AO_RUN_DIR/crash-manifest.json
for r in $(seq "$REPEATS"); do
  for n in 8 16; do
    pool=8 extra=()
    [ "$n" -eq 16 ] && pool=$POOL_16
    if [ "$n" -eq 16 ] && [ "$r" -eq "$REPEATS" ]; then
      extra=(--keep --save-crash-manifest "$MANIFEST")
    fi
    ao_step "d6_${n}_r${r}" ao_with_url SPAWN_BENCH_DATABASE_URL main "$STORAGE_BIN" \
      --backend d6 --root "$AO_RUN_DIR/d6-$n-r$r" --concurrency "$n" --pg-pool-size "$pool" \
      --tmpfs-root "$L1_BASE/$n-r$r" --tmpfs-budget-mb 2048 \
      --iterations "$ITERATIONS" --warmup "$WARMUP" --files "$FILES" --file-bytes "$FILE_BYTES" \
      --edits 4 --oversized-file-bytes "$FASTCDC_BYTES" --land-branches --crash-restart-drill \
      --source-revision "$SOURCE_REV" "${extra[@]}" >"$AO_RAW/d6_${n}_r${r}.json"
  done
done

# Force-kill/restart self-heal across a PostgreSQL restart: same data, a
# fresh server process, a fresh verifier process, a new torn journal tail.
ao_pg_stop main
ao_pg_launch main
if [ -f "$MANIFEST" ]; then
  ao_step pg_restart_verify ao_with_url SPAWN_BENCH_DATABASE_URL main "$STORAGE_BIN" \
    --internal-crash-verify --inject-torn-tail "$MANIFEST" >"$AO_RAW/pg_restart_verify.json"
else
  printf '{"step":"pg_restart_verify","rc":127,"seconds":0}\n' >>"$AO_STEPS"
  ao_log "no crash manifest from the last 16-branch run: the PG restart drill cannot run"
fi
cp "$(ao_pg_dir main)/server.log" "$AO_RAW/pg_server.log" 2>/dev/null || true

rc=0
ao_score || rc=$?
exit "$rc"
