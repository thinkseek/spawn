#!/bin/sh
# Check (issue #98, PR-4): the tree's deploy/test-sync-units.sh passes on its
# own deploy/sync-units.sh, the step of every deploy (and of the cutover)
# that keeps the host's installed systemd user units the same as the
# deployed commit's deploy/systemd. Before it no deploy installed a unit,
# and spawn-maintenance.service ran two weeks with a setting main had
# removed. The test runs on a scratch unit directory and a fake systemctl
# of its own: no live unit is read or changed. About 1 s.
#
# Exit status: 0 every case passes; 1 one failed, or the tree has no test.
set -eu
for f in deploy/sync-units.sh deploy/test-sync-units.sh deploy/systemd/host-local; do
    [ -f "$f" ] || { echo "check-sync-units: no $f in the tree"; exit 1; }
done

verify_home=""
cleanup() {
    if [ -n "$verify_home" ]; then
        rm -f -- "$verify_home/.local/share/spawn-rsi/bin/spawn-hc"
        rmdir -- "$verify_home/.local/share/spawn-rsi/bin" 2>/dev/null || true
        rmdir -- "$verify_home/.local/share/spawn-rsi" 2>/dev/null || true
        rmdir -- "$verify_home/.local/share" 2>/dev/null || true
        rmdir -- "$verify_home/.local" 2>/dev/null || true
        rmdir -- "$verify_home" 2>/dev/null || true
    fi
}

# Older candidate branches may run an unpatched deploy/test-sync-units.sh inside
# the remote gate's private empty $HOME; provide a temporary scratch HOME with a
# stub spawn-hc when the caller's $HOME lacks one.
if [ ! -x "${HOME-}/.local/share/spawn-rsi/bin/spawn-hc" ]; then
    trap cleanup EXIT
    verify_home=$(mktemp -d "${TMPDIR:-/tmp}/check-sync-units-home.XXXXXX")
    mkdir -p "$verify_home/.local/share/spawn-rsi/bin"
    printf '#!/bin/sh\nexit 0\n' >"$verify_home/.local/share/spawn-rsi/bin/spawn-hc"
    chmod +x "$verify_home/.local/share/spawn-rsi/bin/spawn-hc"
    if HOME="$verify_home" bash deploy/test-sync-units.sh; then
        echo "check-sync-units: ok"
    else
        echo "check-sync-units: FAIL"; exit 1
    fi
else
    if bash deploy/test-sync-units.sh; then
        echo "check-sync-units: ok"
    else
        echo "check-sync-units: FAIL"; exit 1
    fi
fi
