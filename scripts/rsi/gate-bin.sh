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
#      it; the outer gate's sandbox forwards its fixed /tmp pin through the
#      integrator's GATE_ENV into a nested gate). A relative, missing,
#      symlinked or non-executable value is a hard error; there is
#      deliberately no PATH lookup fallback.
#   2. A packaged controller tree — an immutable controller tree (a regular,
#      non-symlink `.controller` marker written last by deploy/controller.sh
#      into a chmod-a-w revision directory) or an unpacked controller pack
#      without that marker — resolves the architecture slot matching the
#      running kernel FIRST: `bin/spawn-gate-<platform>` where <platform> is
#      `linux-x86_64` or `linux-aarch64`. controller.sh installs both arch
#      slots plus the host-native legacy `bin/spawn-gate`; on an aarch64
#      node the legacy slot is the x86_64 build host's binary and must not
#      be executed (exec format error), so the host-arch slot wins. The
#      legacy `bin/spawn-gate` is tried only when the platform slot is
#      absent (a legacy single-arch generation). If the preferred platform
#      slot EXISTS but is a symlink or otherwise fails the strict predicate,
#      resolution FAILS CLOSED with no legacy/target fallback: a tampered or
#      half-installed dual-arch generation must never silently run another
#      slot. If neither slot is trusted, resolution fails closed; a shared
#      CARGO_TARGET_DIR or stale target/debug output must never shadow the
#      packaged gate.
#   3. A checkout-local `$gate_root/bin/spawn-gate` that passes the strict
#      predicate (e.g. an unpacked controller tree without its marker and
#      without platform slots) is the legacy fallback inside step 2's order.
#   4. A dev checkout (a tree containing Cargo.toml with none of the above
#      strict sources): scripts/rsi/gate-fetch.sh resolves the owner-pinned
#      standalone release for this host. The fetcher accepts only an exact
#      size-plus-SHA-256 cache hit or downloads the pinned static musl asset
#      into private temporary storage before an atomic 0755 installation.
#      There is no Cargo build or shared target-directory fallback.
#   5. A manifest-less scratch copy (no Cargo.toml): scan the conventional
#      target outputs with the same strict predicate. This scan is reached
#      ONLY when the tree carries no named multi-arch slot evidence: the
#      presence of either bin/spawn-gate-linux-x86_64 or
#      bin/spawn-gate-linux-aarch64 (regular file or symlink) marks the tree
#      as a packaged multi-arch tree. Such a tree with no usable host-arch
#      slot and no strict legacy gate fails closed before the target scan
#      (Codex CR P1 #1): a markerless pack holding only the other
#      architecture's slot, or a present-but-invalid slot already rejected by
#      step 2, must never fall through to a development target/ artifact.
#
# Every resolved binary is snapshotted once by gate.sh into an invocation-
# private 0700 temp directory as a read-only (0500) `spawn-gate` via
# gate_pin_binary, so all static stages and the cache-key SHA-256 hash the
# exact same immutable per-invocation bytes (Codex R3 P1 #4). The pin copy is
# always verified against the protected deploy/gate/pin-manifest.json when
# the source is a release-resolution slot: a named per-arch source
# (basename spawn-gate-linux-<platform>) is verified with an EXACT
# `--platform <platform>` pin and a missing/non-regular manifest or fetcher
# is a hard error — verification is never skipped for a named slot (Codex CR
# P1 #1). The legacy bin/spawn-gate source keeps the fetcher's host-platform
# default verification when the manifest is present, which is correct because
# step 2 selects the slot matching this kernel (and the legacy slot is by
# construction the build host's native asset). CR round 2 P1 #2 closes the
# remaining legacy-skip hole: for EVERY call rooted at a gate_root the pin
# manifest, when present as a symlink or non-regular entry, is rejected
# unconditionally — including a gate_pin_binary call made with an explicit
# SPAWN_GATE_BIN override (issue #534 comment 1): the override keeps its
# SHA-256 digest-verification exemption for the pin branches below, but never
# exempts a malformed/symlinked trust-root manifest; and a legacy source
# inside a tree that carries ANY named per-arch slot
# (`gate_tree_has_named_slots`) is packaged multi-arch evidence too, so it
# requires the regular manifest and executable fetcher and is verified with
# the host-default pin (no `--platform`). Only a tree with zero named slots
# AND no manifest keeps the manifest-less scratch/checkout carve-out. An
# explicit SPAWN_GATE_BIN injection remains the trusted test-double
# boundary for byte-pin verification only.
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

# gate_host_platform: the closed pinned Linux architecture slot name for this
# kernel, matching gate-fetch.sh's host detection and the pack slot names
# `bin/spawn-gate-<platform>`. Prints `linux-x86_64` or `linux-aarch64`;
# returns non-zero (with a diagnostic) on any other OS/architecture, where
# no pinned gate slot can be trusted.
gate_host_platform() {
    host_os=$(uname -s) || {
        echo "gate: cannot detect the host operating system" >&2
        return 1
    }
    [ "$host_os" = Linux ] || {
        echo "gate: unsupported operating system: $host_os (only Linux gate slots are pinned)" >&2
        return 1
    }
    host_arch=$(uname -m) || {
        echo "gate: cannot detect the host architecture" >&2
        return 1
    }
    case "$host_arch" in
    x86_64) printf '%s\n' linux-x86_64 ;;
    aarch64 | arm64) printf '%s\n' linux-aarch64 ;;
    *)
        echo "gate: unsupported Linux architecture: $host_arch (only x86_64 and aarch64 are pinned)" >&2
        return 1
        ;;
    esac
}

# gate_packaged_slot <gate_root> <platform>: print the trusted packaged gate
# path under <gate_root>/bin in resolver order (host-arch slot first, then
# the legacy single slot). The caller decides the immutable-controller
# diagnostics; this helper only implements the strict predicates and the
# present-but-invalid platform slot rule.
#
# Sets `gate_packaged_path` and returns 0 when a strict slot is found.
# Returns 1 with `gate_packaged_path` empty when no slot is trusted; when the
# preferred platform slot is present but non-strict, sets
# `gate_packaged_slot_bad` to its path so the caller can fail closed with
# the no-fallback diagnostic.
gate_packaged_resolve() {
    gpr_root=$1
    gpr_platform=$2
    gate_packaged_path=
    gate_packaged_slot_bad=
    gpr_platform_slot=$gpr_root/bin/spawn-gate-$gpr_platform
    if [ -e "$gpr_platform_slot" ] || [ -L "$gpr_platform_slot" ]; then
        if gate_bin_strict "$gpr_platform_slot"; then
            gate_packaged_path=$gpr_platform_slot
            return 0
        fi
        gate_packaged_slot_bad=$gpr_platform_slot
        return 1
    fi
    gpr_legacy=$gpr_root/bin/spawn-gate
    if gate_bin_strict "$gpr_legacy"; then
        gate_packaged_path=$gpr_legacy
        return 0
    fi
    return 1
}

# gate_tree_has_named_slots <gate_root>: true when the tree carries at least
# one named per-arch slot path (a regular file OR a symlink, matching the
# resolver's packaged-tree evidence predicate). This stays true even when host
# detection or slot selection fell back to the legacy bin/spawn-gate source,
# so gate_pin_binary can treat a legacy pin inside a multi-arch tree as
# protected evidence instead of taking the manifest-less carve-out (round-2
# review P1 #2). Returns false for an empty root or a tree with no named
# slot path.
gate_tree_has_named_slots() {
    gth_root=$1
    [ -n "$gth_root" ] || return 1
    if [ -e "$gth_root/bin/spawn-gate-linux-x86_64" ] || [ -L "$gth_root/bin/spawn-gate-linux-x86_64" ]; then
        return 0
    fi
    if [ -e "$gth_root/bin/spawn-gate-linux-aarch64" ] || [ -L "$gth_root/bin/spawn-gate-linux-aarch64" ]; then
        return 0
    fi
    return 1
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
    # semantics for the release-pin digest checks below.
    pin_manifest=${gate_root:-}/deploy/gate/pin-manifest.json
    # CR round 2 P1 #2, guard (i), widened by issue #534 comment 1: for EVERY
    # call rooted in a gate tree the manifest path must be a regular
    # non-symlink entry, and this guard runs BEFORE the SPAWN_GATE_BIN branch
    # so an explicit override cannot skip it. A symlinked manifest (even to a
    # regular file) or a non-regular entry (FIFO, directory, socket, device)
    # is rejected unconditionally, before any source-basename branch or the
    # override digest exemption can take a verification skip.
    if [ -n "${gate_root:-}" ] && { [ -L "$pin_manifest" ] || { [ -e "$pin_manifest" ] && [ ! -f "$pin_manifest" ]; }; }; then
        echo "gate: pin manifest $pin_manifest is a symlink or non-regular file; refusing to pin unverified bytes" >&2
        return 1
    fi
    if [ -z "${SPAWN_GATE_BIN:-}" ]; then
        pin_basename=${pin_src##*/}
        pin_slot_platform=
        case "$pin_basename" in
        spawn-gate-linux-x86_64) pin_slot_platform=linux-x86_64 ;;
        spawn-gate-linux-aarch64) pin_slot_platform=linux-aarch64 ;;
        esac
        pin_fetcher=${gate_root:-}/scripts/rsi/gate-fetch.sh
        if [ -n "$pin_slot_platform" ]; then
            # A named per-arch slot is part of the protected three-slot pack.
            # Its private copy MUST be checked against that exact platform's
            # size-plus-SHA pin. A missing or symlinked manifest/fetcher is a
            # hard error: verification is never skipped for a named slot, even
            # when the pack was supplied without its manifest (Codex CR P1 #1).
            if [ -z "${gate_root:-}" ] || [ ! -f "$pin_manifest" ] || [ -L "$pin_manifest" ]; then
                echo "gate: named gate slot $pin_basename requires the regular pin manifest $pin_manifest; refusing to pin unverified bytes" >&2
                return 1
            fi
            if [ ! -f "$pin_fetcher" ] || [ -L "$pin_fetcher" ] || [ ! -x "$pin_fetcher" ]; then
                echo "gate: cannot verify the pinned named slot without the regular executable release fetcher: $pin_fetcher" >&2
                return 1
            fi
            "$pin_fetcher" --platform "$pin_slot_platform" \
                --verify-file spawn-gate "$pin_dest" || {
                echo "gate: copied $pin_slot_platform named slot bytes do not match the protected release pin" >&2
                return 1
            }
        elif [ -n "${gate_root:-}" ] && gate_tree_has_named_slots "${gate_root:-}"; then
            # CR round 2 P1 #2, branch (iii): the selected source is the
            # legacy bin/spawn-gate, but the tree carries named per-arch slots
            # (host detection fell back to the legacy positional, or the tree
            # is a complete multi-arch pack). That is packaged-tree evidence:
            # a missing manifest fails closed and the private copy is checked
            # through the fetcher's host-default platform pin (no --platform).
            if [ ! -f "$pin_manifest" ] || [ -L "$pin_manifest" ]; then
                echo "gate: packaged multi-arch tree $gate_root carries named gate slots but no regular pin manifest $pin_manifest; refusing to pin unverified legacy bytes" >&2
                return 1
            fi
            if [ ! -f "$pin_fetcher" ] || [ -L "$pin_fetcher" ] || [ ! -x "$pin_fetcher" ]; then
                echo "gate: cannot verify the pinned legacy copy in a named-slot tree without the regular executable release fetcher: $pin_fetcher" >&2
                return 1
            fi
            "$pin_fetcher" --verify-file spawn-gate "$pin_dest" || {
                echo "gate: copied spawn-gate bytes in a named-slot tree do not match the protected release pin" >&2
                return 1
            }
        elif [ -n "${gate_root:-}" ] && [ -f "$pin_manifest" ] && [ ! -L "$pin_manifest" ]; then
            # Branch (iv): a legacy host-native source in a tree with NO named
            # slots and a regular manifest keeps the host-default verification:
            # the resolver selected the kernel-matching asset and the legacy
            # slot is by construction the build host's native binary.
            if [ ! -f "$pin_fetcher" ] || [ -L "$pin_fetcher" ] || [ ! -x "$pin_fetcher" ]; then
                echo "gate: cannot verify the pinned copy without the regular executable release fetcher: $pin_fetcher" >&2
                return 1
            fi
            "$pin_fetcher" --verify-file spawn-gate "$pin_dest" || {
                echo "gate: copied spawn-gate bytes do not match the protected release pin" >&2
                return 1
            }
        fi
        # The remaining case — zero named slots and no manifest in gate_root —
        # keeps the manifest-less scratch/checkout carve-out: there is no
        # protected pin to verify against, and the strict source predicate
        # above already proved the copy is a regular executable.
    fi
    printf '%s\n' "$pin_dest"
}

# gate_rust_bin: print the trusted spawn-gate path on stdout; diagnostics on
# stderr; return non-zero when no source can be trusted.
gate_rust_bin() {
    # Codex CR P2 #6: reset the packaged-resolve result globals BEFORE host
    # detection. On an unsupported host gate_host_platform returns empty and
    # gate_packaged_resolve (the only helper that initializes these two
    # globals) is skipped; under `set -u` the later `[ -n
    # "$gate_packaged_slot_bad" ]` reads then abort the shell (dash exit 2)
    # before the legacy fallback can run.
    gate_packaged_path=
    gate_packaged_slot_bad=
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

    host_platform=$(gate_host_platform 2>/dev/null) || host_platform=
    controller_gate=$gate_root/bin/spawn-gate

    if gate_controller_is_immutable; then
        # The dual-arch slot order applies to the installed generation: the
        # host-arch slot first, the legacy host-native slot only when the
        # platform slot was never installed.
        if [ -n "$host_platform" ] && gate_packaged_resolve "$gate_root" "$host_platform"; then
            printf '%s\n' "$gate_packaged_path"
            return 0
        fi
        if [ -n "$gate_packaged_slot_bad" ]; then
            echo "gate: immutable controller $gate_root has a non-strict host-arch slot $gate_packaged_slot_bad (symlink or not a regular executable); refusing to fall back to bin/spawn-gate or let CARGO_TARGET_DIR shadow the packaged gate" >&2
            return 1
        fi
        if [ -z "$host_platform" ] && gate_bin_strict "$controller_gate"; then
            printf '%s\n' "$controller_gate"
            return 0
        fi
        echo "gate: immutable controller $gate_root has no trusted packaged gate (bin/spawn-gate${host_platform:+ or bin/spawn-gate-$host_platform}: missing, symlink or not executable); refusing to let CARGO_TARGET_DIR or a target directory shadow the packaged gate" >&2
        return 1
    fi

    # An unpacked controller pack or a checkout-local bin/ without the
    # immutable marker uses the same slot order. This is the remote-node
    # path: the packed tree carries all three slots and an aarch64 node must
    # select bin/spawn-gate-linux-aarch64 rather than the x86_64 legacy slot.
    if [ -n "$host_platform" ] && gate_packaged_resolve "$gate_root" "$host_platform"; then
        printf '%s\n' "$gate_packaged_path"
        return 0
    fi
    if [ -n "$gate_packaged_slot_bad" ]; then
        echo "gate: packaged host-arch gate slot $gate_packaged_slot_bad is present but not a regular non-symlink executable; refusing to fall back to the legacy slot or a target directory" >&2
        return 1
    fi
    if gate_bin_strict "$controller_gate"; then
        printf '%s\n' "$controller_gate"
        return 0
    fi

    # Codex CR P1 #1: either named per-arch slot is evidence of a packaged
    # multi-arch tree. A markerless pack that carries a named slot but has no
    # usable host-arch slot and no strict legacy gate must fail closed here,
    # before the manifest-less target/ scan: a pack holding only the other
    # architecture's slot (or a present-but-invalid host slot already rejected
    # above via gate_packaged_slot_bad) must never fall through to a development
    # target/ artifact and bypass the release pin. The immutable branch returns
    # on every outcome and never reaches this point.
    if [ -e "$gate_root/bin/spawn-gate-linux-x86_64" ] || [ -L "$gate_root/bin/spawn-gate-linux-x86_64" ] ||
       [ -e "$gate_root/bin/spawn-gate-linux-aarch64" ] || [ -L "$gate_root/bin/spawn-gate-linux-aarch64" ]; then
        echo "gate: packaged multi-arch gate tree at $gate_root carries named arch slots but no trusted host slot or legacy gate with a verified pin; refusing to fall through to a target/ scan" >&2
        return 1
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
