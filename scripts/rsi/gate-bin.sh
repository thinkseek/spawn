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
#      check-test-gate.sh copy the built binary to a regular file and pass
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
#      strict sources): cargo is MANDATORY and the target output is trusted
#      ONLY AFTER an offline locked build of THIS manifest into a
#      CHECKOUT-ISOLATED target directory
#      (`<CARGO_TARGET_DIR-or-$gate_root/target>/spawn-gate-checkout-<hash of
#      canonical $gate_root>`). Two concurrent checkouts that share
#      CARGO_TARGET_DIR therefore never clobber each other's debug/spawn-gate.
#      If cargo is missing or the build fails, resolution FAILS CLOSED — it
#      never scans a shared target that may hold another checkout's binary.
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

# gate_target_dir: the absolute cargo target directory the resolver may use.
# CARGO_TARGET_DIR, when set, must be absolute (cargo itself accepts relative
# paths against cwd, but the gate invokes builds from $gate_root while other
# callers may run from elsewhere; an absolute path removes the ambiguity).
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

# gate_checkout_target_dir <gate_root> <base_target_dir>: the checkout-isolated
# cargo target directory for one canonical gate root. The 12-hex hash of the
# canonical root path scopes the build artifact so two checkouts sharing a
# CARGO_TARGET_DIR (or the default $gate_root/target base) never write the
# same debug/spawn-gate. The hash is of the canonical (symlink-resolved) path,
# so two path spellings of one checkout reuse the same generation.
gate_checkout_target_dir() {
    checkout_root=$1
    base_target=$2
    canonical_root=$(cd "$checkout_root" 2>/dev/null && pwd -P) || {
        echo "gate: cannot canonicalize gate root: $checkout_root" >&2
        return 1
    }
    root_hash=$(printf '%s' "$canonical_root" | sha256sum | awk '{ print substr($1, 1, 12) }')
    printf '%s/spawn-gate-checkout-%s\n' "$base_target" "$root_hash"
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
        # Manifest-bearing checkout: the dev build is the only trusted source
        # (Codex R3 P1 #4). Cargo is mandatory — with it missing we fail
        # closed with status 3 instead of scanning a shared target that may
        # contain another checkout's spawn-gate.
        if ! command -v cargo >/dev/null 2>&1; then
            echo "gate: $gate_root/Cargo.toml requires an offline locked cargo build to prove the spawn-gate binary, but cargo was not found on PATH; refusing to scan shared target directories" >&2
            return 3
        fi
        # Build into the checkout-isolated target dir so a concurrent checkout
        # sharing CARGO_TARGET_DIR can never overwrite this debug/spawn-gate
        # between the build, the static stages and the cache-key hash.
        checkout_target=$(gate_checkout_target_dir "$gate_root" "$trusted_target") || return 1
        # Build first, then validate the output. The build's own output goes
        # to stderr (the function's stdout is reserved for the resolved path).
        if (
            cd "$gate_root" &&
            CARGO_TARGET_DIR="$checkout_target" \
                cargo build --offline --locked --quiet \
                --manifest-path "$gate_root/Cargo.toml" -p spawn-gate
        ) >&2 && gate_bin_strict "$checkout_target/debug/spawn-gate"; then
            printf '%s\n' "$checkout_target/debug/spawn-gate"
            return 0
        fi
        echo "gate: cannot prove the spawn-gate binary in $checkout_target is built from $gate_root (offline locked build failed or its output is not a regular non-symlink executable); set SPAWN_GATE_BIN to a trusted binary" >&2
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

    echo "gate: no trusted spawn-gate binary under $gate_root (set SPAWN_GATE_BIN to an absolute regular executable or run: cargo build --offline --locked -p spawn-gate)" >&2
    return 1
}
