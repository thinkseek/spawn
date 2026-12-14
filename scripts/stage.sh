# shellcheck shell=sh
# POSIX-sh stage timing helpers: `stage <suite> <result> <ms>ms <name>` + optional JSONL.
stage_now() { date +%s%3N; }
stage_json() { printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g'; }
stage_emit() {
    printf '%sstage %s %s %sms %s\n' "${STAGE_PREFIX-}" "$1" "$2" "$3" "$4"
    if [ -n "${SPAWN_STAGE_LOG-}" ]; then
        printf '{"suite":"%s","stage":"%s","result":"%s","ms":%s}\n' \
            "$(stage_json "$1")" "$(stage_json "$4")" "$(stage_json "$2")" "$3" >>"$SPAWN_STAGE_LOG"
    fi
}
stage_open() { stage_close ok; stage_suite=$1 stage_name=$2 stage_at=$(stage_now); }
stage_close() {
    [ -n "${stage_name-}" ] || return 0
    stage_emit "$stage_suite" "$1" "$(($(stage_now) - stage_at))" "$stage_name"
    stage_name=
}
stage_mark() {
    stage_time=$(stage_now)
    stage_emit "$1" "$2" "$((stage_time - ${stage_last:-$stage_time}))" "$3"
    stage_last=$stage_time
}
stage_start() { stage_last=$(stage_now); }
