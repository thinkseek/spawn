#!/bin/sh
set -eu
[ -f scripts/test-maintenance.sh ]||exit 0
sh scripts/test-maintenance.sh
