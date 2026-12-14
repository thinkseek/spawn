#!/usr/bin/env bash
# Minimize failing adversarial timing kinds for a target & seed.
# usage: scripts/timing/minimize.sh [-r <repeats>] [-o <dir>] <target> <seed> [<kind> ...]
set -uo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
repeats=2 out=""
usage() { echo "usage: scripts/timing/minimize.sh [-r <repeats>] [-o <dir>] <target> <seed> [<kind> ...]" >&2; exit 2; }
while getopts "r:o:" option; do
    case "$option" in r) repeats=$OPTARG ;; o) out=$OPTARG ;; *) usage ;; esac
done
shift $((OPTIND - 1))
[ $# -ge 2 ] || usage
target=$1 seed=$2; shift 2
kinds=("$@")
[ ${#kinds[@]} -gt 0 ] || kinds=(checkpoint push screen transcript integrate)
out=${out:-${TMPDIR:-/tmp}/spawn-timing-min-$(date +%Y%m%d-%H%M%S)}
mkdir -p "$out"

for set in all "${kinds[@]}"; do
    failures=0 first=""
    for repeat in $(seq 1 "$repeats"); do
        dir=$out/$set-$repeat
        bash "$root/scripts/timing/run.sh" -s "$seed" -k "$set" -o "$dir" "$target" >/dev/null 2>&1
        read -r rc _ <"$dir/$seed/${target//:/-}.result" 2>/dev/null || rc=x
        if [ "$rc" != 0 ]; then
            failures=$((failures + 1))
            [ -n "$first" ] || first=$(grep -m1 -E 'FAIL|blackbox: |harness: ' "$dir/$seed/${target//:/-}.log" | cut -c1-200)
        fi
    done
    printf 'minimize: %-22s seed %-4s kinds %-11s failed %s/%s %s\n' "$target" "$seed" "$set" "$failures" "$repeats" "$first"
done
echo "minimize: runs in $out"
