#!/bin/sh
# gate-bin.sh — strict resolution of the spawn-gate executable that runs the
# gate's static stages. Sourced by scripts/rsi/gate.sh and
# scripts/rsi/test-gate.sh; the exact resolver is regression-tested by
# scripts/rsi/test-gate-bin.sh.
#
# Trust chain (Codex R2 finding 4). Every accepted source must name an
# ABSOLUTE path to a REGULAR, NON-SYMLINK, EXECUTABLE file: `[ -f ]` and
# `[ -x ]` follow symlinks, so the non-symlink test is mandatory and first.
#
#   1. SPAWN_GATE_BIN — an explicit injection (the gate's own test suite and
#      check-test-gate.sh copy the fetched binary to a regular file and pass
#      it). A relative, missing, symlinked or non-executable value is a hard
#      error; there is deliberately no PATH lookup fallback.
#   2. An immutable controller tree — a regular, non-symlink `.controller`
#      marker written last by deploy/controller.sh into a chmod-a-w revision
#      directory — ALWAYS uses `$gate_root/bin/spawn-gate` (the binary the
#      controller build installed and SHA-256-checked). If that file is
#      missing, a symlink or not executable, resolution FAILS CLOSED: a
#      shared CARGO_TARGET_DIR or a stale target/debug output must never
#      shadow the packaged gate.
#   3. A checkout-local `$gate_root/bin/spawn-gate` that passes the strict
#      predicate (e.g. an unpacked controller tree without its marker).
#   4. A dev checkout (a tree containing Cargo.toml with none of the above
#      strict sources): scripts/rsi/gate-fetch.sh resolves the owner-pinned
#      standalone release for this host. The fetcher accepts only an exact
#      size-plus-SHA-256 cache hit or downloads the pinned static musl asset
#      into private temporary storage before an atomic 0755 installation.
#      There is no Cargo build or shared target-directory fallback.
#   5. A manifest-less scratch copy (no Cargo.toml): scan the conventional
#      target outputs with the same strict predicate.
#
# Every resolved binary is snapshotted once by gate.sh into an invocation-
# private 0700 temp directory as a read-only (0500) `spawn-gate` via
# gate_pin_binary, so all static stages and the cache-key SHA-256 hash the
# exact same immutable per-invocation bytes (Codex R3 P1 #4).
#
# The caller must set `gate_root` (the directory two levels above this
# file's location in the gate tree) before calling gate_rust_bin. This file
# is POSIX sh and must stay shellcheck-clean.

# gate_bin_strict <path>: true only for an absolute path that is itself a
# regular (non-symlink) executable file.
gate_bin_strict() {
    case "$1" in
    /*) ;;
    *) return 1 ;;
    esac
    [ ! -L "$1" ] && [ -f "$1" ] && [ -x "$1" ]
}

# gate_controller_is_immutable: the atomic controller marker exists and is
# itself a regular file (a symlinked marker is not the installed contract).
# shellcheck disable=SC2154 # gate_root is assigned by the sourcing script
# (gate.sh resolves it before sourcing; test-gate.sh sets it likewise).
gate_controller_is_immutable() {
    [ -f "$gate_root/.controller" ] && [ ! -L "$gate_root/.controller" ]
}

# gate_target_dir: the absolute conventional target directory used only by
# manifest-less compatibility fixtures. CARGO_TARGET_DIR, when set, must be
# absolute so resolution is independent of the caller's working directory.
gate_target_dir() {
    if [ -z "${CARGO_TARGET_DIR:-}" ]; then
        printf '%s/target\n' "$gate_root"
        return 0
    fi
    case "$CARGO_TARGET_DIR" in
    /*) printf '%s\n' "$CARGO_TARGET_DIR" ;;
    *)
        echo "gate: CARGO_TARGET_DIR must be an absolute path, got: $CARGO_TARGET_DIR" >&2
        return 1
        ;;
    esac
}

# gate_binary_sha256 <path>: SHA-256 hex of a regular file.
gate_binary_sha256() {
    sha256sum -- "$1" 2>/dev/null | awk '{ print $1 }'
}

# gate_pin_binary <src> <pin_dir>: snapshot the resolved gate binary into an
# invocation-private directory as `spawn-gate`, harden the directory to 0700
# and the copy to read-only/executable 0500, and print the pinned path. The
# copy is independent of the source afterwards: mutating or rebuilding the
# original build output cannot change the bytes the stages execute or the
# cache key hashes. A stale destination from an earlier pin is removed first
# (the private directory is owned by the caller, so unlink works even though
# the pinned file itself is 0500).
gate_pin_binary() {
    pin_src=$1
    pin_dir=$2
    if [ -z "$pin_src" ] || [ -z "$pin_dir" ]; then
        echo "gate: gate_pin_binary requires <src> and <pin-dir>" >&2
        return 2
    fi
    if ! gate_bin_strict "$pin_src"; then
        echo "gate: cannot pin a non-strict spawn-gate binary: $pin_src" >&2
        return 1
    fi
    mkdir -p -- "$pin_dir" || return 1
    chmod 0700 -- "$pin_dir" 2>/dev/null || :
    pin_dest=$pin_dir/spawn-gate
    rm -f -- "$pin_dest" || return 1
    cp -- "$pin_src" "$pin_dest" || return 1
    chmod 0500 -- "$pin_dest" || return 1
    # A fetched cache pathname is only a source hint: verify the bytes of the
    # private copy after cp, so an ancestor swap during resolution cannot make
    # the invocation execute different bytes. Explicit SPAWN_GATE_BIN remains
    # the gate suite's trusted test-double boundary and keeps its prior
    # semantics; release-resolution sources have no such exemption.
    if [ -z "${SPAWN_GATE_BIN:-}" ] && [ -n "${gate_root:-}" ] &&
        [ -f "$gate_root/deploy/gate/pin-manifest.json" ]; then
        pin_fetcher=$gate_root/scripts/rsi/gate-fetch.sh
        if [ ! -f "$pin_fetcher" ] || [ -L "$pin_fetcher" ] || [ ! -x "$pin_fetcher" ]; then
            echo "gate: cannot verify the pinned copy without the regular executable release fetcher: $pin_fetcher" >&2
            return 1
        fi
        "$pin_fetcher" --verify-file spawn-gate "$pin_dest" || {
            echo "gate: copied spawn-gate bytes do not match the protected release pin" >&2
            return 1
        }
    fi
    printf '%s\n' "$pin_dest"
}

# gate_rust_bin: print the trusted spawn-gate path on stdout; diagnostics on
# stderr; return non-zero when no source can be trusted.
gate_rust_bin() {
    if [ -n "${SPAWN_GATE_BIN:-}" ]; then
        case "$SPAWN_GATE_BIN" in
        /*)
            if gate_bin_strict "$SPAWN_GATE_BIN"; then
                printf '%s\n' "$SPAWN_GATE_BIN"
                return 0
            fi
            echo "gate: SPAWN_GATE_BIN must be an absolute, regular, non-symlink executable file: $SPAWN_GATE_BIN" >&2
            return 1
            ;;
        *)
            echo "gate: SPAWN_GATE_BIN must be an absolute path, got: $SPAWN_GATE_BIN" >&2
            return 1
            ;;
        esac
    fi

    controller_gate=$gate_root/bin/spawn-gate
    if gate_controller_is_immutable; then
        if gate_bin_strict "$controller_gate"; then
            printf '%s\n' "$controller_gate"
            return 0
        fi
        echo "gate: immutable controller $gate_root has no trusted bin/spawn-gate (missing, symlink or not executable); refusing to let CARGO_TARGET_DIR or a target directory shadow the packaged gate" >&2
        return 1
    fi

    if gate_bin_strict "$controller_gate"; then
        printf '%s\n' "$controller_gate"
        return 0
    fi

    trusted_target=$(gate_target_dir) || return 1

    if [ -f "$gate_root/Cargo.toml" ]; then
        # A manifest-bearing checkout never trusts a pre-existing target
        # artifact. The standalone fetcher proves the release asset's exact
        # size and SHA-256 against the protected manifest before returning it.
        fetcher=$gate_root/scripts/rsi/gate-fetch.sh
        if [ ! -f "$fetcher" ] || [ -L "$fetcher" ] || [ ! -x "$fetcher" ]; then
            echo "gate: $gate_root requires the executable, regular, non-symlink pinned fetcher at $fetcher; refusing to scan target directories" >&2
            return 3
        fi
        if fetched_gate=$("$fetcher" spawn-gate) && gate_bin_strict "$fetched_gate"; then
            printf '%s\n' "$fetched_gate"
            return 0
        fi
        echo "gate: pinned spawn-gate fetch failed or did not return a strict executable; set SPAWN_GATE_BIN to a trusted binary" >&2
        return 1
    fi

    # Manifest-less scratch copy (no Cargo.toml): scan the conventional target
    # outputs with the same strict predicate.
    for candidate_bin in \
        "$trusted_target/release/spawn-gate" \
        "$trusted_target/debug/spawn-gate" \
        "$gate_root/target/release/spawn-gate" \
        "$gate_root/target/debug/spawn-gate"; do
        if gate_bin_strict "$candidate_bin"; then
            printf '%s\n' "$candidate_bin"
            return 0
        fi
    done

    echo "gate: no trusted spawn-gate binary under $gate_root (set SPAWN_GATE_BIN to an absolute regular executable or run: scripts/rsi/gate-fetch.sh spawn-gate)" >&2
    return 1
}
