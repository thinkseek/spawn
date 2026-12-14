#!/bin/sh
# Check: scripts/keep/test-credential-health.sh and scripts/redact/test-secret-values.sh pass.
set -eu
here=$(pwd)
for f in keep/credential-health.sh keep/credentials.manifest keep/test-credential-health.sh \
    redact/secret-values.py redact/test-secret-values.sh; do
    [ -f "$here/scripts/$f" ] || { echo "check-credential-health: no scripts/$f in the tree"; exit 1; }
done
if bash "$here/scripts/keep/test-credential-health.sh" && bash "$here/scripts/redact/test-secret-values.sh"; then
    echo "check-credential-health: ok"
else
    echo "check-credential-health: FAIL"; exit 1
fi
