#!/usr/bin/env bash
# Run a command under adversarial timing shims (scripts/timing/timing.sh).
# usage: SPAWN_BIN=... scripts/timing/with.sh [-d <timing-dir>] <cmd> [<arg> ...]
set -uo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
dir="" keep=""
if [ "${1:-}" = -d ]; then dir=$2 keep=1; shift 2; fi
[ $# -gt 0 ] || { echo "usage: SPAWN_BIN=... scripts/timing/with.sh [-d <timing-dir>] <cmd> [<arg> ...]" >&2; exit 2; }
: "${SPAWN_BIN:?SPAWN_BIN is required}"
[ -n "$dir" ] || dir=$(mktemp -d "${TMPDIR:-/tmp}/spawn-timing.XXXXXX") || exit 2

# shellcheck source=scripts/timing/timing.sh
. "$root/scripts/timing/timing.sh"
timing_enable "$dir" "$SPAWN_BIN" || exit 2
SPAWN_BIN=$TIMING_SPAWN SPAWN_TIMING=adversarial
export SPAWN_BIN SPAWN_TIMING
"$@"
rc=$?
timing_report "$dir"
pkill -f "python3 -I $dir/mirror.py" 2>/dev/null || true
[ -n "$keep" ] || python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$dir"
exit "$rc"
