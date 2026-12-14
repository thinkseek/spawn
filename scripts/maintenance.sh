#!/bin/sh
# Hourly cleanup of Spawn-owned state: (1) gate scratch dirs, (2) pre-deploy dumps,
# (3) gate base cache, (4) gate-pg server templates, (5) test database catalogs.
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

exit "$failed"
