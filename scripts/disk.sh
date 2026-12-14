# shellcheck shell=sh
# POSIX-sh disk room & scratch ownership helpers (sourced by gate.sh and maintenance.sh).
GATE_SCRATCH_PREFIX=spawn-gate
GATE_SCRATCH_OWNER=.gate-owner

disk_free_kb() {
    df -Pk -- "$1" 2>/dev/null | awk 'NR == 2 && $4 ~ /^[0-9]+$/ { print $4; found = 1 } END { exit !found }'
}

gate_room() {
    disk_dir=${TMPDIR:-/tmp}
    disk_min_gb=${SPAWN_GATE_MIN_FREE_GB:-10}
    case $disk_min_gb in
    '' | *[!0-9]*) echo "gate: SPAWN_GATE_MIN_FREE_GB is whole GiB, not '$disk_min_gb'" >&2; return 1 ;;
    esac
    if ! disk_free=$(disk_free_kb "$disk_dir"); then
        echo "gate: cannot read the free space of $disk_dir (TMPDIR)" >&2; return 1
    fi
    if [ "$disk_free" -lt $((disk_min_gb * 1048576)) ]; then
        free_gib=$(awk -v kb="$disk_free" 'BEGIN { printf "%.1f", kb / 1048576 }')
        printf 'gate: %s GiB free in %s (TMPDIR), under SPAWN_GATE_MIN_FREE_GB=%s: not starting. %s\n' \
            "$free_gib" "$disk_dir" "$disk_min_gb" \
            "No room to judge now, not a verdict: the integrator judges the candidate again later." >&2
        return 2
    fi
}

proc_start() { tr '\n' ' ' <"/proc/$1/stat" 2>/dev/null | sed 's/^.*) //' | cut -d' ' -f20; }

proc_identity() {
    proc_boot=$(cat /proc/sys/kernel/random/boot_id 2>/dev/null) || proc_boot=""
    proc_ns=$(readlink /proc/self/ns/pid 2>/dev/null) || proc_ns=""
    [ -z "$proc_boot" ] || [ -z "$proc_ns" ] || printf '%s %s\n' "$proc_boot" "$proc_ns"
}

gate_scratch() {
    gate_scratch_dir=$(mktemp -d "${TMPDIR:-/tmp}/$GATE_SCRATCH_PREFIX.XXXXXX") || return
    gate_scratch_start=$(proc_start "$$") || gate_scratch_start=""
    gate_scratch_identity=$(proc_identity) || gate_scratch_identity=""
    if [ -n "$gate_scratch_start" ] && [ -n "$gate_scratch_identity" ]; then
        printf '%s %s %s\n' "$$" "$gate_scratch_start" "$gate_scratch_identity" \
            >"$gate_scratch_dir/$GATE_SCRATCH_OWNER" 2>/dev/null || :
    fi
    printf '%s\n' "$gate_scratch_dir"
}

gate_scratch_owner() {
    owner_file=$1/$GATE_SCRATCH_OWNER
    owner_here=$(proc_identity) || owner_here=""
    if [ ! -f "$owner_file" ] || [ -L "$owner_file" ] || [ -z "$owner_here" ] || [ -z "$(proc_start "$$")" ]; then
        echo unknown; return 0
    fi
    owner_pid="" owner_start="" owner_boot="" owner_ns="" owner_rest=""
    IFS=' ' read -r owner_pid owner_start owner_boot owner_ns owner_rest <"$owner_file" 2>/dev/null || :
    case "$owner_pid$owner_start" in '' | *[!0-9]*) echo unknown; return 0 ;; esac
    if [ -z "$owner_pid" ] || [ -z "$owner_start" ] || [ -z "$owner_boot" ] || [ -z "$owner_ns" ] || [ -n "$owner_rest" ]; then
        echo unknown
    elif [ "$owner_boot" != "${owner_here% *}" ]; then echo gone
    elif [ "$owner_ns" != "${owner_here#* }" ]; then echo unknown
    elif [ "$(proc_start "$owner_pid")" = "$owner_start" ]; then echo alive
    else echo gone
    fi
}
