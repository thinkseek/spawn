# shellcheck shell=bash
# Shared bash helpers for adversarial timing shims (sourced with $D set).
# shellcheck source=/dev/null
. "$D/config"

t_on() {
    case ",$TIMING_KINDS," in *,-"$1",*) return 1 ;; esac
    case ",$TIMING_KINDS," in *,all,* | *,"$1",*) return 0 ;; esac
    return 1
}

t_hash() {
    local sum
    sum=$(printf '%s:%s' "$TIMING_SEED" "$1" | cksum)
    echo $(((${sum%% *}) % 1000))
}

t_roll() {
    t_n=0 t_roll=1000
    [ -w "$D/n" ] || return 0
    t_n=$({
        flock 9
        local n
        n=$(cat "$D/n/$1" 2>/dev/null)
        n=$((${n:-0} + 1))
        echo "$n" >"$D/n/$1"
        echo "$n"
    } 9>>"$D/n/$1.lock")
    t_roll=$(t_hash "$1:$t_n")
}

t_ms() {
    local h
    h=$(t_hash "$1:$t_n:delay")
    echo $((($2 + h * ($3 - $2) / 999) * TIMING_SCALE / 100))
}

t_sleep() { sleep "$(printf '%d.%03d' $(($1 / 1000)) $(($1 % 1000)))"; }

t_log() {
    printf '%s %s#%s %s %s\n' "$(date +%H:%M:%S.%3N)" "$1" "$t_n" "$2" "$3" \
        >>"$D/perturbations.log" 2>/dev/null || true
}

t_maybe_delay() {
    t_roll "$1"
    [ "$t_roll" -lt "$2" ] || return 1
    local ms
    ms=$(t_ms "$1" "$3" "$4")
    t_log "$1" "delay=${ms}ms" "$5"
    t_sleep "$ms"
    return 0
}
