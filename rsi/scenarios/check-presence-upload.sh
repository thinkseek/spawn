#!/bin/sh
set -eu
base=${SPAWN_BASELINE_TREE-}
if [ -n "$base" ]&&[ -d "$base" ];then
same=1
for path in scripts/observe3 deploy/systemd/spawn-agent-presence-upload.service \
deploy/systemd/spawn-agent-presence-upload.timer rsi/scenarios/check-presence-upload.sh;do
if [ -e "$path" ]||[ -e "$base/$path" ];then
diff -rq -- "$base/$path" "$path" >/dev/null 2>&1||{
same=""
echo "changed against the base: $path"
}
fi
done
if [ -n "$same" ];then
echo "check-presence-upload: the uploader and its test are the base's: not run"
exit 0
fi
fi
here=$(pwd)
for f in presence_upload.py test_presence_upload.py agent_presence.py;do
[ -f "$here/scripts/observe3/$f" ]||{
echo "check-presence-upload: no scripts/observe3/$f in the tree"
exit 1
}
done
out=$(mktemp)
trap 'rm -f "$out"' EXIT
rc=0
python3 -I "$here/scripts/observe3/test_presence_upload.py" >"$out" 2>&1||rc=$?
tail -4 "$out"
if [ "$rc" -eq 0 ]&&grep -q '^OK$' "$out";then
echo "check-presence-upload: ok"
else
echo "check-presence-upload: FAIL (exit $rc)"
exit 1
fi
