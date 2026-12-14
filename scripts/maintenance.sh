#!/bin/sh
# Hourly cleanup of Spawn-owned state: (1) gate scratch dirs, (2) pre-deploy dumps,
# (3) gate base cache, (4) gate-pg server templates, (5) test database catalogs,
# (6) stale workspace archives (ws-archive-*, archive/ws-*) and idle worker dirs
# (agent_worker_*) older than SPAWN_MAINTENANCE_WORKSPACE_AGE_DAYS (default 7).
# Runs every step even if an earlier one fails; exits 1 if any fails.
# SPAWN_MAINTENANCE_DRY_RUN=1 prints planned removals without deleting.
set -u
set -f
export LC_ALL=C
IFS='
'

# shellcheck source=scripts/disk.sh
. "$(dirname "$0")/disk.sh"

dry=${SPAWN_MAINTENANCE_DRY_RUN:-0}
note=
[ "$dry" != 1 ] || note=" (dry run)"
failed=0
say() { echo "maintenance: $*"; }
fail() { echo "maintenance: error: $*" >&2; failed=1; }
rm_tree_strict() { python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1])' "$1"; }
whole() {
    case $2 in '' | *[!0-9]*) fail "$1 is a whole number, not '$2'"; return 1 ;; esac
}

scratch_in_use() {
    physical=$(readlink -f -- "$1" 2>/dev/null) || return 0
    [ -n "$physical" ] && [ -n "$(readlink "/proc/$$/cwd" 2>/dev/null)" ] || return 0
    set +f
    hit=$(find /proc/[0-9]*/cwd /proc/[0-9]*/root /proc/[0-9]*/fd -maxdepth 1 \
        \( -lname "$physical" -o -lname "$physical/*" \) -print -quit 2>/dev/null)
    set -f
    [ -n "$hit" ]
}

# 1. gate scratch directories
tmp=${TMPDIR:-/tmp}
age=${SPAWN_MAINTENANCE_SCRATCH_AGE_MIN:-1440}
if whole SPAWN_MAINTENANCE_SCRATCH_AGE_MIN "$age"; then
    case ${SPAWN_GATE_WALL_CLOCK_MINUTES-} in
    '' | *[!0-9]*) ;;
    *) [ "$SPAWN_GATE_WALL_CLOCK_MINUTES" -le "$age" ] || age=$SPAWN_GATE_WALL_CLOCK_MINUTES ;;
    esac
    removed=0 running=0
    for dir in $(find "$tmp" -mindepth 1 -maxdepth 1 -type d -name "$GATE_SCRATCH_PREFIX.??????" -user "$(id -u)" | sort); do
        case $(gate_scratch_owner "$dir") in
        alive) running=$((running + 1)); continue ;;
        gone) ;;
        *) [ -n "$(find "$dir" -maxdepth 0 -mmin +"$age")" ] || continue ;;
        esac
        if scratch_in_use "$dir"; then
            say "scratch: kept $dir: its gate is gone, but a process still uses it (or /proc cannot tell)"
            continue
        fi
        if [ "$dry" = 1 ]; then say "scratch: would remove $dir"; continue; fi
        chmod -R u+w -- "$dir" 2>/dev/null
        if rm_tree_strict "$dir"; then removed=$((removed + 1))
        else fail "scratch: could not remove $dir"
        fi
    done
    say "scratch: removed $removed gate scratch director$([ "$removed" = 1 ] && echo y || echo ies) from $tmp, kept $running whose gate runs$note"
fi

# 2. deploy.sh dumps
backups=${SPAWN_BACKUP_DIR:-$HOME/.local/share/spawn-rsi/backups}
keep=${SPAWN_MAINTENANCE_KEEP_DUMPS:-5}
if whole SPAWN_MAINTENANCE_KEEP_DUMPS "$keep" && [ -d "$backups" ]; then
    pruned=0
    for dump in $(find "$backups" -mindepth 1 -maxdepth 1 -type f \
        -name 'spawn-[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]-[0-9][0-9][0-9][0-9][0-9][0-9].dump' | sort | head -n "-$keep"); do
        if [ "$dry" = 1 ]; then say "dumps: would remove $dump"; continue; fi
        if rm -f -- "$dump"; then pruned=$((pruned + 1)); else fail "dumps: could not remove $dump"; fi
    done
    say "dumps: removed $pruned, kept the newest $keep deploy dumps in $backups$note"
fi

# 3. gate base cache
cache=${XDG_CACHE_HOME:-$HOME/.cache}/spawn/gate-base
days=${SPAWN_MAINTENANCE_CACHE_AGE_DAYS:-14}
if whole SPAWN_MAINTENANCE_CACHE_AGE_DAYS "$days" && [ -d "$cache" ]; then
    expired=0
    for entry in $(find "$cache" -mindepth 1 -maxdepth 1 -type f -user "$(id -u)" \
        -regextype posix-extended -regex '.*/[0-9a-f]{64}(\.[0-9]+|\.lock)?' -mtime +"$days" | sort); do
        if [ "$dry" = 1 ]; then say "cache: would remove $entry"; continue; fi
        if rm -f -- "$entry"; then expired=$((expired + 1)); else fail "cache: could not remove $entry"; fi
    done
    say "cache: removed $expired base results no gate used for $days days from $cache$note"
fi

# 4. private test server templates
servers=${XDG_CACHE_HOME:-$HOME/.cache}/spawn/gate-pg
if whole SPAWN_MAINTENANCE_CACHE_AGE_DAYS "$days" 2>/dev/null && [ -d "$servers" ]; then
    gone=0
    for root in $(find "$servers" -mindepth 1 -maxdepth 1 -type d -user "$(id -u)" \
        -regextype posix-extended -regex '.*/[0-9a-f]{64}' | sort) \
        $(find "$servers" -mindepth 1 -maxdepth 1 -type d -user "$(id -u)" \
            -regextype posix-extended -regex '.*/\.[0-9a-f]{64}\.[A-Za-z0-9]{6}' -mmin +1440 | sort); do
        case "${root##*/}" in
        .*) ;;
        *)
            [ -f "$root/ready" ] && [ -z "$(find "$root/ready" -mtime +"$days")" ] && continue
            [ -f "$root/ready" ] || continue ;;
        esac
        if [ "$dry" = 1 ]; then say "servers: would remove $root"; continue; fi
        chmod -R u+w -- "$root" 2>/dev/null
        if rm_tree_strict "$root" && rm -f -- "$root.lock"; then gone=$((gone + 1))
        else fail "servers: could not remove $root"
        fi
    done
    say "servers: removed $gone private test server templates no gate used for $days days from $servers$note"
fi

# 5. test databases' system catalogs
for catalogs_url_var in SPAWN_FLEET_TEST_DATABASE_URL SPAWN_TEST_DATABASE_URL; do
    catalogs_status=0
    sh "$(dirname "$0")/vacuum-catalogs.sh" --url-var "$catalogs_url_var" || catalogs_status=$?
    case $catalogs_status in
    0 | 3) ;;
    *) fail "catalogs: the step failed or was refused for $catalogs_url_var (above)" ;;
    esac
done

# safe_rmtree <allowed_root> <target>: remove a single direct child directory
# of <allowed_root> via Python shutil.rmtree after verifying realpath parent
# containment, non-symlink status, and strict basename allowlist.
safe_rmtree() {
    python3 -I - "$1" "$2" <<'PY'
import os, re, shutil, stat, sys

allowed_root, target = sys.argv[1], sys.argv[2]
if os.path.islink(target) or not os.path.isdir(target):
    sys.exit(2)
root_real = os.path.realpath(allowed_root)
target_real = os.path.realpath(target)
if not root_real or root_real == "/" or os.path.dirname(target_real) != root_real:
    sys.exit(3)
name = os.path.basename(target_real)
if name == "agent_supervisor" or name.startswith("agent_resident_"):
    sys.exit(4)
if not re.match(r"^(ws-archive-.+|ws-.+|agent_worker_.+)$", name):
    sys.exit(5)

def on_err(func, path, _exc):
    try:
        os.chmod(path, stat.S_IRWXU)
    except OSError:
        pass
    try:
        os.chmod(os.path.dirname(path), stat.S_IRWXU)
    except OSError:
        pass
    func(path)

shutil.rmtree(target_real, onerror=on_err)
PY
}

# 6. stale workspace archives and idle worker directories
ws_root=${SPAWN_WORKSPACE_ROOT:-}
ws_days=${SPAWN_MAINTENANCE_WORKSPACE_AGE_DAYS:-7}
if [ -z "$ws_root" ]; then
    say "workspaces: skipped: SPAWN_WORKSPACE_ROOT is not set"
elif whole SPAWN_MAINTENANCE_WORKSPACE_AGE_DAYS "$ws_days" && [ -d "$ws_root" ] && [ ! -L "$ws_root" ]; then
    ws_removed=0
    ws_kept_busy=0
    ws_parent=$(dirname "$ws_root")
    ws_uid=$(id -u)

    prune_ws_matches() {
        # $1=root_dir $2=find_pattern $3=check_inner_mtime(0|1)
        p_root=$1
        p_pat=$2
        p_inner=$3
        [ -d "$p_root" ] && [ ! -L "$p_root" ] || return 0
        for dir in $(find "$p_root" -mindepth 1 -maxdepth 1 -type d -user "$ws_uid" \
            -name "$p_pat" -mtime +"$ws_days" | sort); do
            [ ! -L "$dir" ] || continue
            base=${dir##*/}
            case "$base" in
            agent_supervisor | agent_resident_*) continue ;;
            esac
            if [ "$p_inner" = 1 ] && [ -n "$(find "$dir" -mtime -"$ws_days" -print -quit 2>/dev/null)" ]; then
                continue
            fi
            if scratch_in_use "$dir"; then
                ws_kept_busy=$((ws_kept_busy + 1))
                say "workspaces: kept $dir: a process still uses it (or /proc cannot tell)"
                continue
            fi
            if [ "$dry" = 1 ]; then
                say "workspaces: would remove $dir"
                continue
            fi
            if safe_rmtree "$p_root" "$dir"; then
                ws_removed=$((ws_removed + 1))
            else
                fail "workspaces: could not remove $dir"
            fi
        done
    }

    prune_ws_matches "$ws_parent" 'ws-archive-*' 0
    prune_ws_matches "$ws_parent/archive" 'ws-*' 0
    prune_ws_matches "$ws_root/archive" 'ws-*' 0
    prune_ws_matches "$ws_root" 'agent_worker_*' 1
    say "workspaces: removed $ws_removed stale archive/worker director$([ "$ws_removed" = 1 ] && echo y || echo ies) older than $ws_days days (kept $ws_kept_busy in use)$note"
fi

exit "$failed"
