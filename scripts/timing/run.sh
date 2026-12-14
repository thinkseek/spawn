#!/usr/bin/env bash
# Run blackbox/e2e/RSI scenarios under adversarial timing across N seeds and summarize results.
# usage: scripts/timing/run.sh [-n <seeds>] [-s "<seed> ..."] [-o <dir>] [-j <jobs>] [-k <kinds>] [-x <scale>] [<target> ...]
set -uo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
seeds="" count=3 out="" jobs=1 kinds=${SPAWN_TIMING_KINDS:-all} scale=${SPAWN_TIMING_SCALE:-100}
usage() {
    echo "usage: scripts/timing/run.sh [-n <seeds>] [-s \"<seed> ...\"] [-o <dir>] [-j <jobs>] [-k <kinds>] [-x <scale>] [<target> ...]" >&2
    exit 2
}
while getopts "n:s:o:j:k:x:" option; do
    case "$option" in
    n) count=$OPTARG ;;
    s) seeds=$OPTARG ;;
    o) out=$OPTARG ;;
    j) jobs=$OPTARG ;;
    k) kinds=$OPTARG ;;
    x) scale=$OPTARG ;;
    *) usage ;;
    esac
done
shift $((OPTIND - 1))
[ -n "$seeds" ] || seeds=$(seq 1 "$count" | tr '\n' ' ')
: "${SPAWN_BIN:?SPAWN_BIN is required}"
: "${SPAWN_TEST_DATABASE_URL:?SPAWN_TEST_DATABASE_URL is required}"
[ -x "$SPAWN_BIN" ] || { echo "timing: no binary at $SPAWN_BIN" >&2; exit 2; }
SPAWN_BIN=$(cd "$(dirname "$SPAWN_BIN")" && pwd)/$(basename "$SPAWN_BIN")
out=${out:-${TMPDIR:-/tmp}/spawn-timing-$(date +%Y%m%d-%H%M%S)}
mkdir -p "$out"
out=$(cd "$out" && pwd)

targets=("$@")
[ ${#targets[@]} -gt 0 ] || targets=(bb e2e rsi:001 rsi:003 rsi:004)
expanded=()
for target in "${targets[@]}"; do
    if [ "$target" = bb ]; then
        for scenario in "$root"/scripts/blackbox/scenarios/*.sh; do
            expanded+=("bb:$(basename "$scenario" .sh)")
        done
    else
        expanded+=("$target")
    fi
done

# shellcheck source=scripts/pg-url.sh
. "$root/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL" || { echo "timing: bad SPAWN_TEST_DATABASE_URL" >&2; exit 2; }
pg_base=$(pg_url_server "$SPAWN_TEST_DATABASE_URL")

run_one() {
    local seed=$1 target=$2 name=${2//:/-}
    local dir=$out/$seed log=$out/$seed/$name.log started=$SECONDS rc
    mkdir -p "$dir"
    (
        if [ "$seed" = off ]; then unset SPAWN_TIMING SPAWN_TIMING_SEED
        else
            export SPAWN_TIMING=adversarial SPAWN_TIMING_SEED=$seed \
                SPAWN_TIMING_KINDS=$kinds SPAWN_TIMING_SCALE=$scale SPAWN_TIMING_OUT=$dir/$name.timing
        fi
        case "$target" in
        bb:*) SPAWN_PSQL=psql SPAWN_PG_BASE=$pg_base exec bash "$root/scripts/blackbox/run-scenarios.sh" "${target#bb:}.sh" ;;
        e2e) SPAWN_DATABASE_URL=$SPAWN_TEST_DATABASE_URL exec bash "$root/scripts/e2e.sh" ;;
        rsi:*)
            if [ "$seed" = off ]; then exec sh "$root/rsi/scenarios/${target#rsi:}.sh"; fi
            exec bash "$root/scripts/timing/with.sh" -d "$SPAWN_TIMING_OUT/timing-rsi" sh "$root/rsi/scenarios/${target#rsi:}.sh" ;;
        *) echo "timing: unknown target $target" >&2; exit 2 ;;
        esac
    ) >"$log" 2>&1 </dev/null
    rc=$?
    echo "$rc $((SECONDS - started))" >"$dir/$name.result"
    printf 'timing: seed %-4s %-22s %s (%ss)\n' "$seed" "$target" \
        "$([ "$rc" -eq 0 ] && echo pass || echo "FAIL rc=$rc")" "$((SECONDS - started))"
}

echo "timing: seeds: $seeds; kinds: $kinds; scale: $scale%; binary: $SPAWN_BIN; results: $out"
for seed in $seeds; do
    running=0
    for target in "${expanded[@]}"; do
        run_one "$seed" "$target" &
        running=$((running + 1))
        if [ "$running" -ge "$jobs" ]; then wait -n; running=$((running - 1)); fi
    done
    wait
    pkill -f "python3 -I $out/$seed/.*/mirror.py" 2>/dev/null || true
done

{
    printf 'target'
    for seed in $seeds; do printf '\t%s' "$seed"; done
    printf '\n'
    for target in "${expanded[@]}"; do
        printf '%s' "$target"
        for seed in $seeds; do
            read -r rc _ <"$out/$seed/${target//:/-}.result" 2>/dev/null || rc=x
            case "$rc" in 0) cell=pass ;; x) cell=- ;; *) cell="FAIL($rc)" ;; esac
            printf '\t%s' "$cell"
        done
        printf '\n'
    done
} >"$out/summary.tsv"
{
    head -1 "$out/summary.tsv" | sed 's/\t/ | /g; s/^/| /; s/$/ |/'
    head -1 "$out/summary.tsv" | sed 's/[^\t]*/---/g; s/\t/ | /g; s/^/| /; s/$/ |/'
    tail -n +2 "$out/summary.tsv" | sed 's/\t/ | /g; s/^/| /; s/$/ |/'
} >"$out/summary.md"
cat "$out/summary.md"
echo "timing: results in $out"
! grep -q 'FAIL' "$out/summary.tsv"
