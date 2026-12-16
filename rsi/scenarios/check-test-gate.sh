#!/bin/sh
# Check: run scripts/rsi/test-gate.sh in a nested bwrap sandbox whenever
# gate-owned files differ from SPAWN_BASELINE_TREE. Exit: 0 pass/unchanged, 1 fail, 3 setup error.
set -eu
[ -f scripts/rsi/test-gate.sh ] || exit 0
base=${SPAWN_BASELINE_TREE-}
if [ -n "$base" ] && [ -d "$base" ]; then
    same=1
    for path in scripts/rsi scripts/disk.sh scripts/stage.sh scripts/pg-url.sh rsi/scenarios/protected \
        rsi/scenarios/check-schema-upgrade.sh scripts/blackbox/scenario-db.sh deploy/gate; do
        if [ -e "$path" ] || [ -e "$base/$path" ]; then
            diff -rq -- "$base/$path" "$path" >/dev/null 2>&1 || { same=""; echo "changed against the base: $path"; }
        fi
    done
    if [ -n "$same" ]; then
        echo "the gate and its tests are the base's: not run"
        exit 0
    fi
fi
test_tmp=${SPAWN_GATE_TEST_TMPDIR:-/tmp}
case "$test_tmp" in
/*) ;;
*) echo "check-test-gate: SPAWN_GATE_TEST_TMPDIR must be absolute: $test_tmp" >&2; exit 3 ;;
esac
mkdir -p "$test_tmp/test-gate" "$HOME/test-gate"
set -- --dev-bind / /
[ "${SPAWN_GATE_SANDBOX:-}" = 1 ] || set -- "$@" --tmpfs /tmp
# shellcheck disable=SC2016
exec bwrap "$@" --bind "$test_tmp/test-gate" "$HOME/test-gate" --chdir "$PWD" \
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
import json, os, sys
doc = json.load(open(sys.argv[1], encoding="utf-8"))
arch = os.uname().machine
plat = {"x86_64": "linux-x86_64", "aarch64": "linux-aarch64", "arm64": "linux-aarch64"}.get(arch)
if plat is None:
    raise SystemExit(f"check-test-gate: unsupported Linux architecture: {arch}")
print(doc["version"])
print(f"spawn-gate-{plat}")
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

    stage_verified() {
        source_path=$1
        case "$source_path" in /*) ;; *) return 1 ;; esac
        [ ! -L "$source_path" ] && [ -f "$source_path" ] && [ -x "$source_path" ] || return 1
        canonical=$(realpath -- "$source_path") || return 1
        [ "$candidate_root" != / ] || return 1
        case "$canonical" in "$candidate_root" | "$candidate_root"/*) return 1 ;; esac
        temporary=$root/bin/.spawn-gate.candidate
        rm -f -- "$temporary"
        cp -- "$canonical" "$temporary" || return 1
        chmod 0755 "$temporary" || return 1
        "$fetcher" --verify-file spawn-gate "$temporary" || return 1
        mv -f -T -- "$temporary" "$root/bin/spawn-gate" || return 1
    }

    if [ -n "${SPAWN_GATE_BIN:-}" ]; then
        stage_verified "$SPAWN_GATE_BIN" || {
            echo "check-test-gate: explicit SPAWN_GATE_BIN is not a verified release outside the candidate: $SPAWN_GATE_BIN" >&2
            exit 3
        }
    elif [ "${SPAWN_GATE_SANDBOX:-}" = 1 ]; then
        found=
        old_ifs=$IFS
        IFS=:
        for directory in $PATH; do
            case "$directory" in /*) ;; *) continue ;; esac
            for name in spawn-gate "$asset"; do
                if stage_verified "$directory/$name"; then found=1; break 2; fi
            done
        done
        IFS=$old_ifs
        if [ -z "$found" ]; then
            for source_path in "/var/cache/spawn-gate/$version/$asset" "/usr/local/share/spawn-gate/$version/$asset"; do
                if stage_verified "$source_path"; then found=1; break; fi
            done
        fi
        [ -n "$found" ] || {
            echo "check-test-gate: offline old-controller sandbox has no verified $version spawn-gate" >&2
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
