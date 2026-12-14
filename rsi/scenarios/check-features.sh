#!/bin/sh
# Check: feature map registry is complete (0 wild/stale/orphans/invalid_relations).
# Exit: 0 ok, 1 failure, 2 harness fault.
set -eu
harness() { echo "check-features: harness: $*" >&2; exit 2; }
[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
tree=$(pwd)
registry=$tree/docs/feature-map/registry.json
[ -f "$registry" ] || { echo "check-features: no docs/feature-map/registry.json in the tree under test"; exit 1; }
set --
[ -z "${SPAWN_GATE_SCENARIOS-}" ] || set -- --gate "$SPAWN_GATE_SCENARIOS"
status=0
report=$(env -i PATH="$PATH" "$SPAWN_BIN" features check --root "$tree" --registry "$registry" "$@" 2>&1) || status=$?
printf "%s\n" "$report"
summary=$(printf "%s\n" "$report" | grep "^feature coverage " | head -n 1) || true
[ -n "$summary" ] || { echo "check-features: FAIL: no summary line from spawn features check (exit $status)"; exit 1; }
bad=""
for count in wild stale orphans invalid_relations; do
    case " $summary " in *" $count=0 "*) ;; *) bad="$bad $count" ;; esac
done
if [ "$status" -ne 0 ] || [ -n "$bad" ]; then
    echo "check-features: FAIL (exit $status; not 0:${bad:- none}): name each file above in a feature of docs/feature-map/registry.json, or drop the stale path"
    exit 1
fi
echo "check-features: ok"
