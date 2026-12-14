#!/bin/sh
# gate-bin.sh — strict resolution and pinning of the standalone spawn-gate binary.
# Sourced by scripts/rsi/gate.sh and scripts/rsi/test-gate.sh; caller sets `gate_root`.

gate_bin_strict() {
    case "$1" in /*) ;; *) return 1 ;; esac
    [ ! -L "$1" ] && [ -f "$1" ] && [ -x "$1" ]
}

# shellcheck disable=SC2154 # gate_root is set by the sourcing script.
gate_controller_is_immutable() {
    [ -f "$gate_root/.controller" ] && [ ! -L "$gate_root/.controller" ]
}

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

# Sets gate_packaged_path (on 0) or gate_packaged_slot_bad (when host-arch slot exists but is non-strict).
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

gate_tree_has_named_slots() {
    gth_root=$1
    [ -n "$gth_root" ] || return 1
    [ -e "$gth_root/bin/spawn-gate-linux-x86_64" ] || [ -L "$gth_root/bin/spawn-gate-linux-x86_64" ] ||
        [ -e "$gth_root/bin/spawn-gate-linux-aarch64" ] || [ -L "$gth_root/bin/spawn-gate-linux-aarch64" ]
}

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

gate_binary_sha256() {
    sha256sum -- "$1" 2>/dev/null | awk '{ print $1 }'
}

# Snapshot resolved binary into an invocation-private 0700 dir at mode 0500 and verify against pin manifest.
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

    pin_manifest=${gate_root:-}/deploy/gate/pin-manifest.json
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
        pin_need_verify=0
        pin_verify_ctx="pinned copy"
        if [ -n "$pin_slot_platform" ]; then
            if [ -z "${gate_root:-}" ] || [ ! -f "$pin_manifest" ] || [ -L "$pin_manifest" ]; then
                echo "gate: named gate slot $pin_basename requires the regular pin manifest $pin_manifest; refusing to pin unverified bytes" >&2
                return 1
            fi
            pin_need_verify=1
            pin_verify_ctx="pinned named slot"
        elif [ -n "${gate_root:-}" ] && gate_tree_has_named_slots "${gate_root:-}"; then
            if [ ! -f "$pin_manifest" ] || [ -L "$pin_manifest" ]; then
                printf 'gate: packaged multi-arch tree %s carries named gate slots but no regular pin manifest %s; refusing to pin unverified legacy bytes\n' \
                    "$gate_root" "$pin_manifest" >&2
                return 1
            fi
            pin_need_verify=1
            pin_verify_ctx="pinned legacy copy in a named-slot tree"
        elif [ -n "${gate_root:-}" ] && [ -f "$pin_manifest" ] && [ ! -L "$pin_manifest" ]; then
            pin_need_verify=1
        fi
        if [ "$pin_need_verify" -eq 1 ]; then
            if [ ! -f "$pin_fetcher" ] || [ -L "$pin_fetcher" ] || [ ! -x "$pin_fetcher" ]; then
                echo "gate: cannot verify the $pin_verify_ctx without the regular executable release fetcher: $pin_fetcher" >&2
                return 1
            fi
            if [ -n "$pin_slot_platform" ]; then
                "$pin_fetcher" --platform "$pin_slot_platform" --verify-file spawn-gate "$pin_dest" || {
                    echo "gate: copied $pin_slot_platform named slot bytes do not match the protected release pin" >&2
                    return 1
                }
            else
                "$pin_fetcher" --verify-file spawn-gate "$pin_dest" || {
                    echo "gate: copied spawn-gate bytes do not match the protected release pin" >&2
                    return 1
                }
            fi
        fi
    fi
    printf '%s\n' "$pin_dest"
}

gate_rust_bin() {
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
        if [ -n "$host_platform" ] && gate_packaged_resolve "$gate_root" "$host_platform"; then
            printf '%s\n' "$gate_packaged_path"
            return 0
        fi
        if [ -n "$gate_packaged_slot_bad" ]; then
            printf 'gate: immutable controller %s has a non-strict host-arch slot %s (symlink or not a regular executable); %s\n' \
                "$gate_root" "$gate_packaged_slot_bad" \
                "refusing to fall back to bin/spawn-gate or let CARGO_TARGET_DIR shadow the packaged gate" >&2
            return 1
        fi
        if [ -z "$host_platform" ] && gate_bin_strict "$controller_gate"; then
            printf '%s\n' "$controller_gate"
            return 0
        fi
        printf 'gate: immutable controller %s has no trusted packaged gate (bin/spawn-gate%s: missing, symlink or not executable); %s\n' \
            "$gate_root" "${host_platform:+ or bin/spawn-gate-$host_platform}" \
            "refusing to let CARGO_TARGET_DIR or a target directory shadow the packaged gate" >&2
        return 1
    fi

    if [ -n "$host_platform" ] && gate_packaged_resolve "$gate_root" "$host_platform"; then
        printf '%s\n' "$gate_packaged_path"
        return 0
    fi
    if [ -n "$gate_packaged_slot_bad" ]; then
        printf 'gate: packaged host-arch gate slot %s is present but not a regular non-symlink executable; %s\n' \
            "$gate_packaged_slot_bad" "refusing to fall back to the legacy slot or a target directory" >&2
        return 1
    fi
    if gate_bin_strict "$controller_gate"; then
        printf '%s\n' "$controller_gate"
        return 0
    fi
    if gate_tree_has_named_slots "$gate_root"; then
        printf 'gate: packaged multi-arch gate tree at %s carries named arch slots but no trusted host slot or legacy gate with a verified pin; %s\n' \
            "$gate_root" "refusing to fall through to a target/ scan" >&2
        return 1
    fi

    trusted_target=$(gate_target_dir) || return 1
    if [ -f "$gate_root/Cargo.toml" ]; then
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

    for candidate_bin in \
        "$trusted_target/release/spawn-gate" "$trusted_target/debug/spawn-gate" \
        "$gate_root/target/release/spawn-gate" "$gate_root/target/debug/spawn-gate"; do
        if gate_bin_strict "$candidate_bin"; then
            printf '%s\n' "$candidate_bin"
            return 0
        fi
    done

    printf 'gate: no trusted spawn-gate binary under %s (%s)\n' \
        "$gate_root" "set SPAWN_GATE_BIN to an absolute regular executable or run: scripts/rsi/gate-fetch.sh spawn-gate" >&2
    return 1
}
