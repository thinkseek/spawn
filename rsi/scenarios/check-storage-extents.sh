#!/bin/sh
# Check: scripts/test-storage-extents.py passes on scripts/storage-extents.py.
set -eu
here=$(pwd)
for f in scripts/storage-extents.py scripts/test-storage-extents.py; do
    [ -f "$here/$f" ] || { echo "check-storage-extents: no $f in the tree"; exit 1; }
done
out=$(mktemp)
trap 'rm -f "$out"' EXIT
rc=0
python3 -I -B "$here/scripts/test-storage-extents.py" >"$out" 2>&1 || rc=$?
tail -n 3 "$out"
if [ "$rc" -eq 0 ] && grep -q '^OK$' "$out"; then
    echo "check-storage-extents: ok"
else
    echo "check-storage-extents: FAIL (exit $rc)"
    exit 1
fi
