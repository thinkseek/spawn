#!/bin/sh
set -eu
base=${SPAWN_BASELINE_TREE-}
if [ -n "$base" ]&&[ -d "$base" ];then
same=1
for path in scripts/observe3 deploy/systemd/spawn-agent-presence.service deploy/systemd/spawn-agent-presence.timer \
rsi/scenarios/check-agent-presence.sh;do
if [ -e "$path" ]||[ -e "$base/$path" ];then
diff -rq -- "$base/$path" "$path" >/dev/null 2>&1||{
same=""
echo "changed against the base: $path"
}
fi
done
if [ -n "$same" ];then
echo "check-agent-presence: the exporter and its test are the base's: not run"
exit 0
fi
fi
here=$(pwd)
[ -f "$here/scripts/observe3/agent_presence.py" ]||{
echo "check-agent-presence: no scripts/observe3/agent_presence.py in the tree"
exit 1
}
[ -f "$here/scripts/observe3/test_agent_presence.py" ]||{
echo "check-agent-presence: no scripts/observe3/test_agent_presence.py in the tree"
exit 1
}
out=$(mktemp)
trap 'rm -f "$out"' EXIT
rc=0
python3 -I "$here/scripts/observe3/test_agent_presence.py" >"$out" 2>&1||rc=$?
tail -4 "$out"
if [ "$rc" -eq 0 ]&&grep -q '^OK$' "$out";then
echo "check-agent-presence: ok"
else
echo "check-agent-presence: FAIL (exit $rc)"
exit 1
fi
