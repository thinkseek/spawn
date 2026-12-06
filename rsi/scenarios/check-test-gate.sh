#!/bin/sh
# Check: the gate's own tests, scripts/rsi/test-gate.sh, pass on a tree that
# changes the gate. No gate ran them before: every change to the gate was
# tested only by whoever ran them by hand, as test-maintenance was never
# run at all until check-maintenance (batch 13, 2026-11-09).
#
# Only when the tree differs from the base (SPAWN_BASELINE_TREE) in what the
# gate runs or its tests read: scripts/rsi/ (gate.sh, gate-pg.sh and the
# tests themselves), the helpers gate.sh sources (scripts/disk.sh,
# scripts/stage.sh, scripts/pg-url.sh), the two scenario files the tests
# copy (rsi/scenarios/protected, check-schema-upgrade.sh) and the helper
# that check-schema-upgrade.sh calls in test 23
# (scripts/blackbox/scenario-db.sh). Otherwise it passes at once, so a tree
# that leaves the gate alone pays nothing. On the base itself nothing differs: a candidate
# that changes the gate is the one to leave its tests green.
#
# What it costs when it runs: the whole suite as one run of the candidate
# phase, 1,000 to 1,584 s inside a gate on this host (2026-11-09, 38fda305
# against 37be5787, load 5 to 19), so a gate that changes the gate takes
# about 17 to 26 minutes more where nothing else is as long; its scratch
# peaked at 348 MB, on disk. It runs gates of its own, in sandboxes nested
# in this one, with a home, caches and host slots of their own, and the
# host's PostgreSQL programs when it has them.
set -eu
[ -f scripts/rsi/test-gate.sh ] || exit 0
base=${SPAWN_BASELINE_TREE-}
if [ -n "$base" ] && [ -d "$base" ]; then
    same=1
    for path in scripts/rsi scripts/disk.sh scripts/stage.sh scripts/pg-url.sh rsi/scenarios/protected \
        rsi/scenarios/check-schema-upgrade.sh scripts/blackbox/scenario-db.sh deploy/gate; do
        if [ -e "$path" ] || [ -e "$base/$path" ]; then
            diff -rq -- "$base/$path" "$path" >/dev/null 2>&1 || {
                same=""
                echo "changed against the base: $path"
            }
        fi
    done
    if [ -n "$same" ]; then
        echo "the gate and its tests are the base's: not run"
        exit 0
    fi
fi
# Where it runs: a nested gate refuses to run its scripts from under /tmp,
# /run or /var/tmp (the roots its own sandbox empties), and the tree is
# under the gate's TMPDIR (/var/tmp/spawn on this host), so the tests run
# from a copy of the tree's scripts/ and rsi/scenarios/ (which they read) at $HOME/test-gate, a path no gate empties, with their scratch
# beside it. That path is the sandbox's own /tmp/test-gate (on disk, in the
# gate's scratch) mounted there by a bwrap of its own: the sandbox's $HOME
# is a tmpfs, and the suite's trees and builds are not to be held in memory.
# gate.sh resolves and pins this binary on the host, then exposes it at
# /tmp/spawn-gate-pin/spawn-gate through a read-only bind after every mask. An
# older controller clears that override and provides no cache, so its offline
# sandbox instead searches only host PATH/system-pin copies whose staged bytes
# exactly match the protected release. It never downloads from that sandbox:
# upgrade the controller or stage v0.1.1 on PATH / in the documented system
# cache. Outside a gate sandbox the ordinary verified installer remains used.
test_tmp=${SPAWN_GATE_TEST_TMPDIR:-/tmp}
case "$test_tmp" in
/*) ;;
*)
    echo "check-test-gate: SPAWN_GATE_TEST_TMPDIR must be absolute: $test_tmp" >&2
    exit 3
    ;;
esac
mkdir -p "$test_tmp/test-gate" "$HOME/test-gate"
exec bwrap --dev-bind / / --bind "$test_tmp/test-gate" "$HOME/test-gate" --chdir "$PWD" \
    sh -c '
    set -eu
    umask 077
    root=$HOME/test-gate
    candidate_root=$(pwd -P)
    fetcher=$candidate_root/scripts/rsi/gate-fetch.sh
    manifest=$candidate_root/deploy/gate/pin-manifest.json
    [ -f "$fetcher" ] && [ ! -L "$fetcher" ] && [ -x "$fetcher" ] || {
        echo "check-test-gate: missing regular executable release fetcher: $fetcher" >&2
        exit 3
    }
    "$fetcher" --check-manifest >/dev/null || exit 3
    release_shape=$(python3 -I - "$manifest" <<'"'"'PY'"'"'
import json
import os
import sys

with open(sys.argv[1], encoding="utf-8") as source:
    document = json.load(source)
arch = os.uname().machine
platform = {"x86_64": "linux-x86_64", "aarch64": "linux-aarch64", "arm64": "linux-aarch64"}.get(arch)
if platform is None:
    raise SystemExit(f"check-test-gate: unsupported Linux architecture: {arch}")
print(document["version"])
print(f"spawn-gate-{platform}")
PY
    ) || exit 3
    old_ifs=$IFS
    IFS="
"
    set -- $release_shape
    IFS=$old_ifs
    [ "$#" -eq 2 ] || exit 3
    version=$1
    asset=$2
    mkdir -p "$root/tree/rsi" "$root/tree/deploy/gate" "$root/tmp" "$root/bin"
    chmod 0700 "$root/bin"

    # Copy first and verify the copy, never a mutable source pathname. Reject a
    # final symlink and every canonical location within the audited candidate.
    stage_verified() {
        source_path=$1
        case "$source_path" in /*) ;; *) return 1 ;; esac
        [ ! -L "$source_path" ] && [ -f "$source_path" ] && [ -x "$source_path" ] || return 1
        canonical=$(realpath -- "$source_path") || return 1
        [ "$candidate_root" != / ] || return 1
        case "$canonical" in
        "$candidate_root" | "$candidate_root"/*) return 1 ;;
        esac
        temporary=$root/bin/.spawn-gate.candidate
        rm -f -- "$temporary"
        cp -- "$canonical" "$temporary" || return 1
        chmod 0755 "$temporary" || return 1
        "$fetcher" --verify-file spawn-gate "$temporary" || return 1
        mv -f -T -- "$temporary" "$root/bin/spawn-gate" || return 1
    }

    if [ -n "${SPAWN_GATE_BIN:-}" ]; then
        # A new gate or explicit operator pin is authoritative. Never fall back
        # to PATH/cache/network when this exact source is absent or tampered.
        if ! stage_verified "$SPAWN_GATE_BIN"; then
            echo "check-test-gate: explicit SPAWN_GATE_BIN is not a verified release outside the candidate: $SPAWN_GATE_BIN" >&2
            exit 3
        fi
    elif [ "${SPAWN_GATE_SANDBOX:-}" = 1 ]; then
        # Compatibility with a pre-standalone controller: --clearenv removed
        # SPAWN_GATE_BIN and the network is unavailable, but its ro-bind / and
        # restored non-HOME PATH directories expose administrator-staged bytes.
        found=
        old_ifs=$IFS
        IFS=:
        for directory in $PATH; do
            case "$directory" in /*) ;; *) continue ;; esac
            for name in spawn-gate "$asset"; do
                if stage_verified "$directory/$name"; then
                    found=1
                    break 2
                fi
            done
        done
        IFS=$old_ifs
        if [ -z "$found" ]; then
            for source_path in \
                "/var/cache/spawn-gate/$version/$asset" \
                "/usr/local/share/spawn-gate/$version/$asset"; do
                if stage_verified "$source_path"; then
                    found=1
                    break
                fi
            done
        fi
        [ -n "$found" ] || {
            echo "check-test-gate: offline old-controller sandbox has no verified $version spawn-gate; upgrade controller gate.sh or stage it on a non-HOME PATH directory or /var/cache/spawn-gate/$version/$asset" >&2
            exit 3
        }
    else
        "$fetcher" --install-to spawn-gate "$root/bin/spawn-gate" || {
            echo "check-test-gate: could not install the verified standalone spawn-gate" >&2
            exit 3
        }
    fi
    cp -a scripts "$root/tree/"
    cp -a rsi/scenarios "$root/tree/rsi/"
    cp -a deploy/gate/pin-manifest.json "$root/tree/deploy/gate/"
    "$root/tree/scripts/rsi/gate-fetch.sh" --verify-file spawn-gate "$root/bin/spawn-gate"
    SPAWN_GATE_BIN="$root/bin/spawn-gate" TMPDIR="$root/tmp" exec sh "$root/tree/scripts/rsi/test-gate.sh"
    '
