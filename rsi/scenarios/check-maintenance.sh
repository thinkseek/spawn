#!/bin/sh
# Check: scripts/test-maintenance.sh passes on scripts/maintenance.sh.
set -eu
[ -f scripts/test-maintenance.sh ] || exit 0
sh scripts/test-maintenance.sh
