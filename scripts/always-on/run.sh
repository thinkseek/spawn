#!/usr/bin/env bash
# The Always-On Go/No-Go gates, all four dimensions (docs/always-on-gates.md):
# builds once, runs each dimension's harness in turn (each in its own process,
# with its own disposable PostgreSQL and its own scratch directory), then
# writes <out>/summary.{json,md}. Exit 0 only when every dimension is GO;
# 1 when any is NO-GO; 3 when none failed but some check did not run (or a
# dimension could not run); 2 on a usage or build error.
#
#   scripts/always-on/run.sh --scratch /data00/ao --out /data00/ao/report-1 \
#     --pg-bin /usr/lib/postgresql/17/bin --l1-root /dev/shm
#   scripts/always-on/run.sh --self-test     # the scorer's self-test; no PostgreSQL, no cargo
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)

usage() {
  cat <<'EOF'
Usage: scripts/always-on/run.sh --scratch DIR --out DIR [options]
       scripts/always-on/run.sh --self-test

  --only LIST         dimensions to run, comma-separated (default
                      d6,control_plane,provenance,cross_node)
  --scratch DIR       root for every file a harness makes (required)
  --out DIR           report directory (required): <dim>.json, summary.{json,md},
                      raw/<dim>/, logs/<dim>.log
  --pg-bin DIR        PostgreSQL 17 programs (default: PATH)
  --pg-limit MODE     auto (default) | systemd | taskset | none
  --lifetime SECS     upper bound on each server's life (default 14400)
  --skip-build        reuse already built binaries
  --keep              keep each harness's scratch directory
  --l1-root DIR       d6: tmpfs directory for L1 (default: the scratch, which must be tmpfs)
  --repeats N         d6: runs per branch count (default 3)
  --skip-serve-test   control_plane: skip the 1000-request serve test
  --r2-env-file FILE  cross_node: R2 credentials for the backup round-trip
  --spawn-bin PATH    cross_node: a built spawn binary
  --self-test         run score.py's self-test and check the scripts parse
EOF
}

DIMS=d6,control_plane,provenance,cross_node
SELF_TEST=0 SKIP_BUILD=0 OUT="" SCRATCH="" R2=0 SPAWN_BIN_GIVEN=0
COMMON=() D6_ARGS=() CP_ARGS=() XN_ARGS=()
while [ "$#" -gt 0 ]; do
  case "$1" in
    --only) DIMS=${2-}; shift 2 ;;
    --self-test) SELF_TEST=1; shift ;;
    --scratch) SCRATCH=${2-}; COMMON+=("$1" "${2-}"); shift 2 ;;
    --out) OUT=${2-}; shift 2 ;;
    --pg-bin | --pg-limit | --lifetime) COMMON+=("$1" "${2-}"); shift 2 ;;
    --keep) COMMON+=("$1"); shift ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    --l1-root | --repeats) D6_ARGS+=("$1" "${2-}"); shift 2 ;;
    --skip-serve-test) CP_ARGS+=("$1"); shift ;;
    --r2-env-file) R2=1; XN_ARGS+=("$1" "${2-}"); shift 2 ;;
    --spawn-bin) SPAWN_BIN_GIVEN=1; XN_ARGS+=("$1" "${2-}"); shift 2 ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; echo "run.sh: unknown option $1" >&2; exit 2 ;;
  esac
done

if [ "$SELF_TEST" -eq 1 ]; then
  for f in "$HERE"/*.sh; do bash -n "$f" || { echo "run.sh: $f does not parse" >&2; exit 1; }; done
  python3 -c 'import json, sys; json.load(open(sys.argv[1]))' "$HERE/thresholds.json"
  exec python3 -I "$HERE/selftest.py"
fi

[ -n "$SCRATCH" ] && [ -n "$OUT" ] || { usage >&2; exit 2; }
IFS=',' read -r -a SELECTED <<<"$DIMS"
for dim in "${SELECTED[@]}"; do
  case "$dim" in d6 | control_plane | provenance | cross_node) ;; *) echo "run.sh: unknown dimension $dim" >&2; exit 2 ;; esac
done
mkdir -p "$OUT/logs"
OUT=$(cd "$OUT" && pwd -P)

has() { local d; for d in "${SELECTED[@]}"; do [ "$d" = "$1" ] && return 0; done; return 1; }
if [ "$SKIP_BUILD" -eq 0 ]; then
  examples=()
  has d6 && examples+=(--example storage_benchmark)
  { has control_plane || has provenance; } && examples+=(--example always_on_control_plane_bench)
  if [ "${#examples[@]}" -gt 0 ]; then
    (cd "$REPO" && cargo build --offline --release -p spawn-host "${examples[@]}") \
      || { echo "run.sh: building the benchmark examples failed" >&2; exit 2; }
  fi
  if has cross_node && [ "$R2" -eq 1 ] && [ "$SPAWN_BIN_GIVEN" -eq 0 ]; then
    (cd "$REPO" && cargo build --offline --release -p spawn-cli --bin spawn) \
      || { echo "run.sh: building spawn failed" >&2; exit 2; }
  fi
fi

for dim in "${SELECTED[@]}"; do
  args=("${COMMON[@]}" --out "$OUT" --skip-build)
  case "$dim" in
    d6) args+=("${D6_ARGS[@]+"${D6_ARGS[@]}"}") ;;
    control_plane) args+=("${CP_ARGS[@]+"${CP_ARGS[@]}"}") ;;
    cross_node) args+=("${XN_ARGS[@]+"${XN_ARGS[@]}"}") ;;
  esac
  echo "run.sh: === $dim ===" >&2
  set +e
  bash "$HERE/$dim.sh" "${args[@]}" 2>&1 | tee "$OUT/logs/$dim.log"
  rc=${PIPESTATUS[0]}
  set -e
  echo "run.sh: $dim exited $rc" >&2
done

python3 -I "$HERE/score.py" summary --out-dir "$OUT"
