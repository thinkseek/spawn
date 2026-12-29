# shellcheck shell=sh
# POSIX-sh adversarial timing harness (sourced by run-scenarios.sh, e2e.sh, with.sh).
# timing_enable <dir> [<spawn-bin>] installs git/spawn/engine-proxy shims on PATH;
# timing_report <dir> summarizes recorded perturbations.

timing_lib=${timing_lib:-$(cd "$(dirname "${BASH_SOURCE:-$0}")" 2>/dev/null && pwd)}

timing_seed() {
    if [ -n "${SPAWN_TIMING_SEED:-}" ]; then echo "$SPAWN_TIMING_SEED"
    else od -An -N2 -tu2 /dev/urandom | tr -d ' '
    fi
}

timing_check_val() {
    case "$2" in *"'"* | *[[:cntrl:]]*) echo "timing: invalid $1" >&2; return 1 ;; esac
}

timing_enable() {
    timing_dir=$1 timing_real_spawn=${2:-${SPAWN_BIN:-}}
    if [ -f "$timing_real_spawn" ] && grep -q 'timing-shim' "$timing_real_spawn" 2>/dev/null; then
        timing_real_spawn=$(sed -n "s/^D='\(.*\)'$/\1/p" "$timing_real_spawn")/config
        timing_real_spawn=$(sed -n "s/^REAL_SPAWN='\(.*\)'$/\1/p" "$timing_real_spawn")
    fi
    mkdir -p "$timing_dir/bin" "$timing_dir/n" || return 1
    timing_dir=$(cd "$timing_dir" && pwd)
    timing_real_git=$(timing_which git) || return 1
    TIMING_SEED=$(timing_seed)
    timing_kinds=${SPAWN_TIMING_KINDS:-all} timing_scale=${SPAWN_TIMING_SCALE:-100}
    timing_check_val timing_dir "$timing_dir" && timing_check_val TIMING_SEED "$TIMING_SEED" \
        && timing_check_val SPAWN_TIMING_KINDS "$timing_kinds" \
        && timing_check_val REAL_GIT "$timing_real_git" \
        && timing_check_val REAL_SPAWN "$timing_real_spawn" || return 1
    case "$timing_scale" in '' | *[!0-9]*) echo "timing: invalid SPAWN_TIMING_SCALE" >&2; return 1 ;; esac
    cat >"$timing_dir/config" <<EOF
# Adversarial timing profile (scripts/timing/timing.sh). Per mille, ms.
TIMING_SEED='$TIMING_SEED'
TIMING_KINDS='$timing_kinds'
TIMING_SCALE='$timing_scale'
REAL_GIT='$timing_real_git'
REAL_SPAWN='$timing_real_spawn'
P_COMMIT_TREE=500
COMMIT_TREE_MIN=300
COMMIT_TREE_MAX=4000
P_UPDATE_REF=300
UPDATE_REF_MIN=100
UPDATE_REF_MAX=1500
P_PUSH=400
PUSH_MIN=200
PUSH_MAX=3000
P_SCREEN_CHUNK=250
SCREEN_CHUNK_MIN=100
SCREEN_CHUNK_MAX=1200
P_SCREEN_PROMPT=500
SCREEN_PROMPT_MIN=300
SCREEN_PROMPT_MAX=2500
P_TRANSCRIPT_LINE=250
TRANSCRIPT_LINE_MIN=100
TRANSCRIPT_LINE_MAX=1200
P_TRANSCRIPT_END=500
TRANSCRIPT_END_MIN=300
TRANSCRIPT_END_MAX=2500
P_INTEGRATE=500
INTEGRATE_MIN=100
INTEGRATE_MAX=3000
EOF
    cp "$timing_lib/lib.sh" "$timing_lib/relay.py" "$timing_lib/mirror.py" "$timing_dir/" || return 1
    for shim in git spawn engine-proxy; do
        { echo '#!/usr/bin/env bash'; echo "D='$timing_dir'"; cat "$timing_lib/shim-$shim.bash"; } \
            >"$timing_dir/bin/$shim" || return 1
        chmod 755 "$timing_dir/bin/$shim"
    done
    : >>"$timing_dir/perturbations.log"
    PATH=$timing_dir/bin:$PATH TIMING_SPAWN=$timing_dir/bin/spawn
    export PATH TIMING_SPAWN
    echo "timing: adversarial seed=$TIMING_SEED kinds=${SPAWN_TIMING_KINDS:-all} scale=${SPAWN_TIMING_SCALE:-100} dir=$timing_dir" >&2
}

timing_which() {
    timing_old_ifs=$IFS; IFS=:
    for timing_path in $PATH; do
        [ -x "$timing_path/$1" ] && [ ! -d "$timing_path/$1" ] || continue
        grep -q 'timing-shim' "$timing_path/$1" 2>/dev/null && continue
        IFS=$timing_old_ifs; echo "$timing_path/$1"; return 0
    done
    IFS=$timing_old_ifs; echo "timing: no $1 in PATH" >&2; return 1
}

timing_report() {
    [ -f "$1/config" ] || return 0
    timing_report_seed=$(sed -n "s/^TIMING_SEED='\(.*\)'$/\1/p" "$1/config")
    timing_report_total=$(wc -l <"$1/perturbations.log" | tr -d ' ')
    echo "timing: seed=$timing_report_seed perturbations=$timing_report_total" >&2
    awk '{ kind = $2; sub(/#.*/, "", kind); action = $3; sub(/=.*/, "", action); count[kind " " action]++ }
         END { for (k in count) printf "timing:   %-28s %d\n", k, count[k] }' "$1/perturbations.log" | sort >&2
}
