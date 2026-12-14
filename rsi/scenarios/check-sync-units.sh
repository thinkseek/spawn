#!/bin/sh
# Check: deploy/test-sync-units.sh passes on deploy/sync-units.sh.
set -eu
for f in deploy/sync-units.sh deploy/test-sync-units.sh deploy/systemd/host-local; do
    [ -f "$f" ] || { echo "check-sync-units: no $f in the tree"; exit 1; }
done
run_home=${HOME-}
verify_home=""
if [ ! -x "${HOME-}/.local/share/spawn-rsi/bin/spawn-hc" ]; then
    verify_home=$(mktemp -d "${TMPDIR:-/tmp}/check-sync-units-home.XXXXXX")
    trap 'python3 -I -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$verify_home"' EXIT
    mkdir -p "$verify_home/.local/share/spawn-rsi/bin"
    printf '#!/bin/sh\nexit 0\n' >"$verify_home/.local/share/spawn-rsi/bin/spawn-hc"
    chmod +x "$verify_home/.local/share/spawn-rsi/bin/spawn-hc"
    run_home=$verify_home
fi
if HOME="$run_home" bash deploy/test-sync-units.sh; then
    echo "check-sync-units: ok"
else
    echo "check-sync-units: FAIL"
    exit 1
fi
