#!/bin/sh
set -eu
for f in deploy/sync-units.sh deploy/test-sync-units.sh deploy/systemd/host-local;do
[ -f "$f" ]||{
echo "check-sync-units: no $f in the tree"
exit 1
}
done
if bash deploy/test-sync-units.sh;then
echo "check-sync-units: ok"
else
echo "check-sync-units: FAIL"
exit 1
fi
