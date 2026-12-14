#!/usr/bin/env bash
# Nightly runner: runs <scenarios-dir>/nightly/*.sh on live main via gate.sh, writes
# <facts>/<source>.json, and fires/clears nightly_red & nightly_stale owner alerts.
# usage: nightly.sh [--stale] <source> [<scenarios-dir>]
set -uo pipefail

say() { printf 'nightly: %s\n' "$*"; }
die() { printf 'nightly: %s\n' "$*" >&2; exit 2; }
flat_lines() { tr '\n' ' ' <<<"$1" | sed 's/ $//'; }
skip_and_exit() { write_fact skipped "" "" "" "$1" "$2"; check_stale; exit 0; }

stale_only=""
if [ "${1-}" = --stale ]; then
  stale_only=1
  shift
fi
[ $# -ge 1 ] && [ $# -le 2 ] || die "usage: nightly.sh [--stale] <source> [<scenarios-dir>]"
source_name=$1
case $source_name in '' | *[!A-Za-z0-9._-]*) die "a source is a name ([A-Za-z0-9._-]), not '$source_name'" ;; esac
live=${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}
scenarios=$(readlink -f "${2:-$live/controllers/$source_name/rsi/scenarios}") ||
  die "no scenario directory ${2:-$live/controllers/$source_name/rsi/scenarios}"
[ -d "$scenarios" ] || die "no scenario directory $scenarios"
controller=$(cd "$scenarios/../.." && pwd)
repo=${SPAWN_NIGHTLY_REPO:-$live/missions/$source_name.git}
root=${SPAWN_WORKSPACE_ROOT:?nightly needs SPAWN_WORKSPACE_ROOT (spawn.env)}
facts=$root/nightly
fact=$facts/$source_name.json
gate_env_file=${SPAWN_GATE_ENV_FILE:-$HOME/.config/spawn/gate-env}
wait_secs=${SPAWN_NIGHTLY_WAIT_SECS:-7200}
poll_secs=${SPAWN_NIGHTLY_POLL_SECS:-60}
sample_secs=${SPAWN_NIGHTLY_SAMPLE_SECS:-15}
stale_secs=${SPAWN_NIGHTLY_STALE_SECS:-93600}
slot_dir=$HOME/.cache/spawn/gate-slots

mkdir -p "$facts" || die "cannot make $facts"
exec 9>>"$facts/.$source_name.lock"
if [ -n "$stale_only" ]; then
  lock_ok() { flock -n 9; }
else
  lock_ok() { flock -w "${SPAWN_NIGHTLY_LOCK_WAIT_SECS:-120}" 9; }
fi
if ! lock_ok; then
  say "another nightly of $source_name runs; this one does nothing"
  exit 0
fi

now_ms() { echo $(($(date +%s%N) / 1000000)); }

main=""
if [ -z "$stale_only" ]; then
  main=$(git --git-dir="$repo" rev-parse --verify --quiet refs/heads/main) || die "no main in $repo"
fi
previous='{}'
if [ -s "$fact" ]; then
  previous=$(jq -c 'if type == "object" then . else {} end' "$fact" 2>/dev/null) || previous='{}'
fi
last_green=$(jq -r '.last_green // empty' <<<"$previous")
red_since=$(jq -r 'if .state == "red" then (.red_since // .main // empty) else (.red_since // empty) end' <<<"$previous")
red_failed=""
[ -z "$red_since" ] || red_failed=$(jq -r '(.failed // [])[]' <<<"$previous")
skipped_runs=$(jq -r '.skipped_runs // 0' <<<"$previous")
judged_at=$(jq -r '.judged_at // empty' <<<"$previous")
fact_written=""

write_fact() { # <state> <failed> <flaky> <skipped> <gates_beside> <reason>
  local state=$1 failed=$2 at
  at=$(now_ms)
  case $state in
  green | flaky) last_green=$main; red_since="" ;;
  red) red_since=${red_since:-$main} ;;
  skipped) [ -z "$red_since" ] || failed=$red_failed ;;
  esac
  if [ "$state" = skipped ]; then
    skipped_runs=$((skipped_runs + 1))
  else
    skipped_runs=0
    judged_at=$at
  fi
  jq -n --arg main "$main" --argjson at "$at" --arg state "$state" \
    --arg failed "$failed" --arg flaky "$3" --arg skipped "$4" --argjson beside "$5" \
    --arg reason "$6" --arg last_green "$last_green" --arg red_since "$red_since" \
    --argjson skipped_runs "$skipped_runs" --arg judged_at "$judged_at" '
    def names: split("\n") | map(select(. != ""));
    {v: 1, main: $main, at: $at, state: $state, failed: ($failed | names),
     last_green: (if $last_green == "" then null else $last_green end),
     red_since: (if $red_since == "" then null else $red_since end),
     flaky: ($flaky | names), skipped: ($skipped | names), gates_beside: $beside,
     skipped_runs: $skipped_runs,
     judged_at: (if $judged_at == "" then null else ($judged_at | tonumber) end)}
    + (if $reason == "" then {} else {reason: $reason} end)' >"$fact.tmp" &&
    mv -f "$fact.tmp" "$fact" || die "cannot write $fact"
  fact_written=1
  say "$source_name at $main: $state${red_since:+ (red since $red_since)}\
${2:+ (failed: $(flat_lines "$2"))}${3:+ (flaky: $(flat_lines "$3"))}\
${4:+ (skipped: $(flat_lines "$4"))}${6:+: $6}; gates beside it: $5; $fact"
}

db_ready=""
db_open() {
  [ -z "$db_ready" ] || return 0
  if [ -z "${SPAWN_DATABASE_URL-}" ] || [ ! -f "$controller/scripts/pg-url.sh" ]; then
    say "no SPAWN_DATABASE_URL (or no $controller/scripts/pg-url.sh): no alert raised or cleared"
    return 1
  fi
  # shellcheck source=scripts/pg-url.sh
  . "$controller/scripts/pg-url.sh"
  if ! pg_url_export "$SPAWN_DATABASE_URL"; then
    say "SPAWN_DATABASE_URL is not one postgres URL: no alert raised or cleared"
    return 1
  fi
  export PGDATABASE=$pg_url_database
  unset SPAWN_DATABASE_URL
  db_ready=1
}
alert_record() { psql -X -At -q -v ON_ERROR_STOP=1 -v r="$1" -c "select spawn_alert_record(:'r'::jsonb);"; }
open_alerts() {
  psql -X -At -q -v ON_ERROR_STOP=1 -v s="$source_name" -v k="${1:-nightly_red}" \
    -c "select key from spawn_alerts where kind = :'k' and subject = :'s' and state = 'open' order by key;"
}
fire_alert() { # <kind> <key> <evidence-json> <text> [<log-prefix>]
  local kind=$1 key=$2 evidence=$3 text=$4 prefix=${5-} open
  db_open || return 0
  if ! open=$(open_alerts "$kind"); then
    say "the alerts could not be read: no alert raised"
    return 0
  fi
  if grep -qxF -- "$key" <<<"$open"; then
    say "${prefix:+$prefix; }alert $key is open already${prefix:+}"
    return 0
  fi
  if alert_record "$(jq -cn --arg key "$key" --arg kind "$kind" --arg subject "$source_name" \
    --argjson evidence "$evidence" --arg text "$text" \
    '{type: "alert.fired", key: $key, kind: $kind, subject: $subject, evidence: $evidence, text: $text, notice: false}')" >/dev/null; then
    say "${prefix:+$prefix; }alert fired: $key"
  else
    say "alert $key could not be recorded (above)"
  fi
}
raise_red() { # <failed names>
  local landings="" evidence text
  if [ -n "$last_green" ] && git --git-dir="$repo" cat-file -e "$last_green^{commit}" 2>/dev/null; then
    landings=$(git --git-dir="$repo" log --first-parent --format='%h %s' -n 30 "$last_green..$main" 2>/dev/null)
  fi
  evidence=$(jq -n --arg main "$main" --arg last_green "$last_green" --arg red_since "$red_since" \
    --arg failed "$1" --arg landings "$landings" '
    def names: split("\n") | map(select(. != ""));
    {main: $main, red_since: $red_since,
     last_green: (if $last_green == "" then null else $last_green end),
     failed: ($failed | names), landings: ($landings | names)}')
  text="the nightly of $source_name fails $(tr '\n' ' ' <<<"$1" | sed 's/ $//') on main $(cut -c1-12 <<<"$main")"
  if [ -n "$last_green" ]; then
    text="$text; last green $(cut -c1-12 <<<"$last_green"), $(grep -c . <<<"$landings") landing(s) since"
  else
    text="$text; no green run yet"
  fi
  fire_alert nightly_red "nightly_red:$source_name:$red_since" "$evidence" "$text"
}
clear_red() { # [<kind>]
  db_open || return 0
  local open key kind=${1:-nightly_red}
  if ! open=$(open_alerts "$kind"); then
    say "the alerts could not be read: none cleared"
    return 0
  fi
  while IFS= read -r key; do
    [ -n "$key" ] || continue
    if alert_record "$(jq -cn --arg key "$key" --arg kind "$kind" --arg subject "$source_name" \
      --arg main "$(jq -r '.main // empty' "$fact" 2>/dev/null)" --arg state "$(jq -r '.state // empty' "$fact" 2>/dev/null)" \
      '{type: "alert.cleared", key: $key, kind: $kind, subject: $subject, evidence: {main: $main, state: $state}}')" >/dev/null; then
      say "alert cleared: $key"
    else
      say "alert $key could not be cleared (above)"
    fi
  done <<<"$open"
}
check_stale() {
  local why="" age runs triggered key evidence
  if [ ! -s "$fact" ]; then
    triggered=$(systemctl --user show -p LastTriggerUSec --value "spawn-nightly@$source_name.timer" 2>/dev/null)
    case $triggered in '' | 0 | n/a) ;; *) why="no fact file, though spawn-nightly@$source_name.timer last fired at $triggered" ;; esac
  else
    age=$((($(now_ms) - $(jq -r '.at // 0' "$fact")) / 1000))
    runs=$(jq -r '.skipped_runs // 0' "$fact")
    if [ "$age" -gt "$stale_secs" ]; then
      why="the newest nightly of $source_name is ${age}s old (over ${stale_secs}s)"
    elif [ "$runs" -ge "${SPAWN_NIGHTLY_STALE_RUNS:-2}" ]; then
      why="$runs nightly runs of $source_name in a row were skipped, the last: $(jq -r '.reason // "no reason"' "$fact")"
    fi
  fi
  if [ -z "$why" ]; then
    if [ -s "$fact" ] && [ "$(jq -r '.skipped_runs // 0' "$fact")" = 0 ]; then clear_red nightly_stale; fi
    return 0
  fi
  key="nightly_stale:$source_name:$( (jq -r '.judged_at // "never"' "$fact" 2>/dev/null) || echo never)"
  [ "$key" != "nightly_stale:$source_name:" ] || key="nightly_stale:$source_name:never"
  evidence=$(jq -cn --arg why "$why" --arg fact "$fact" \
    --argjson last "$( (jq -c '{state, main, at, judged_at, skipped_runs, reason}' "$fact" 2>/dev/null) || echo null)" \
    '{why: $why, fact: $fact, last: $last}')
  fire_alert nightly_stale "$key" "$evidence" "the nightly of $source_name covers nothing: $why" "stale: $why"
}

gates_running() { # [<own work dir>]
  local units procs=0 pid cmd parent nested pids=" " own=" "
  units=$(systemctl --user list-units 'spawn-gate-*' --state=active --no-legend --plain 2>/dev/null | grep -c . || true)
  for pid in $(pgrep -f 'scripts/rsi/gate\.sh ' 2>/dev/null); do
    cmd=$(tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline") || continue
    case $cmd in *scripts/rsi/gate.sh*) ;; *) continue ;; esac
    pids="$pids$pid "
    if [ -n "${1-}" ]; then case $cmd in *"$1"*) own="$own$pid " ;; esac; fi
  done
  for pid in $pids; do
    case $own in *" $pid "*) continue ;; esac
    parent=$pid nested=""
    while :; do
      parent=$(awk '/^PPid:/ { print $2 }' "/proc/$parent/status" 2>/dev/null)
      case $parent in '' | 0 | 1) break ;; esac
      case $pids in *" $parent "*) nested=1 && break ;; esac
    done
    [ -n "$nested" ] || procs=$((procs + 1))
  done
  [ "$units" -ge "$procs" ] && echo "$units" || echo "$procs"
}

if [ -n "$stale_only" ]; then
  check_stale
  exit 0
fi

started_s=$(date +%s)
on_signal() {
  if [ -z "$fact_written" ]; then
    local beside
    beside=$(cat "${work:-/nonexistent}/beside" 2>/dev/null)
    write_fact skipped "" "" "" "${beside:-0}" \
      "stopped by a signal after $(($(date +%s) - started_s))s (the unit's timeout, or a stop): not judged"
    check_stale
  fi
  exit 2
}
trap on_signal INT TERM HUP

list=()
for file in "$scenarios"/nightly/*.sh; do
  [ -f "$file" ] && list+=("$file")
done
if [ ${#list[@]} -eq 0 ]; then skip_and_exit 0 "no scenario in $scenarios/nightly"; fi

keep=()
own="" test_url="" home=$HOME
if [ -r "$gate_env_file" ] && [ -f "$controller/deploy/gate-env.sh" ]; then
  # shellcheck source=deploy/gate-env.sh
  . "$controller/deploy/gate-env.sh"
  gate_env_read "$gate_env_file"
  if [ -z "$own" ] && [ -n "$test_url" ]; then
    # shellcheck source=scripts/pg-url.sh
    . "$controller/scripts/pg-url.sh"
    owner_server="" test_server=""
    pg_url_parse "${SPAWN_DATABASE_URL-}" && owner_server="$pg_url_host:$pg_url_port"
    pg_url_parse "$test_url" && test_server="$pg_url_host:$pg_url_port"
    if [ -n "$test_server" ] && [ "$test_server" != "$owner_server" ]; then
      keep+=("SPAWN_TEST_DATABASE_URL=$test_url")
    fi
  fi
else
  say "no gate environment at $gate_env_file: the gate runs with this unit's own"
fi
host_jobs=""
[ ! -f "$slot_dir/host_jobs" ] || host_jobs=$(tr -d ' \t\n' <"$slot_dir/host_jobs" 2>/dev/null)
if [ -z "$host_jobs" ]; then
  for assignment in "${keep[@]}"; do
    case $assignment in SPAWN_GATE_HOST_JOBS=*) host_jobs=${assignment#*=} ;; esac
  done
fi

held=()
close_held() {
  local fd
  for fd in "$@"; do
    [ -z "$fd" ] || exec {fd}>&-
  done
}
drain_slots() {
  local n=$1 i fd left first=""
  for ((i = 1; i <= n; i++)); do
    (umask 077 && : >>"$slot_dir/slot.$i") 2>/dev/null || continue
    exec {fd}>>"$slot_dir/slot.$i"
    left=$((deadline - $(date +%s)))
    [ "$left" -gt 0 ] || left=0
    if flock -w "$left" "$fd"; then
      if [ "$i" = 1 ]; then first=$fd; else held+=("$fd"); fi
    else
      exec {fd}>&-
      close_held "$first" "${held[@]}"
      held=()
      return 1
    fi
  done
  close_held "$first"
  say "holding ${#held[@]} of $n host scenario slots, drained in $(($(date +%s) - started_s))s (slot 1 is its own gate's)"
}

deadline=$(($(date +%s) + wait_secs))
if [[ ${host_jobs:-} =~ ^[1-9][0-9]*$ ]] && command -v flock >/dev/null 2>&1 &&
  mkdir -p "$slot_dir" && chmod 700 "$slot_dir" 2>/dev/null; then
  if ! drain_slots "$host_jobs"; then
    busy=$(gates_running)
    skip_and_exit "$busy" "the host's scenario slots were not all free within ${wait_secs}s ($busy gate(s) running): not run"
  fi
else
  while :; do
    busy=$(gates_running)
    [ "$busy" -gt 0 ] || break
    if [ "$(date +%s)" -ge "$deadline" ]; then
      skip_and_exit "$busy" "$busy gate(s) still running after ${wait_secs}s, and no slot budget to drain: not run"
    fi
    sleep "$poll_secs"
  done
fi

work=$(mktemp -d "$facts/.run-$source_name.XXXXXX") || die "cannot make a work directory under $facts"
sampler=""
cleanup() {
  [ -z "$sampler" ] || kill "$sampler" 2>/dev/null
  case $work in "$facts"/.run-"$source_name".??????)
    chmod -R u+w -- "$work" 2>/dev/null
    python3 -I -c 'import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$work" 2>/dev/null || true
    ;;
  esac
}
trap cleanup EXIT

: >"$work/beside"
(
  exec 9>&-
  close_held "${held[@]}"
  most=0
  while :; do
    n=$(gates_running "$work")
    [ "$n" -le "$most" ] || { most=$n; echo "$most" >"$work/beside"; }
    sleep "$sample_secs"
  done
) &
sampler=$!

judge() { # <scenario file>
  local file=$1 name dir ctl checked status verdict on runs entry
  name=$(basename "$file")
  if grep -qE '^# rsi: task-only' "$file"; then
    printf 'skipped\ntask-only: host-only scenario cannot run in sandbox\n'
    return 0
  fi
  dir=$work/$name
  ctl=$dir/ctl
  mkdir -p "$ctl/rsi/scenarios" "$dir/verdict"
  cp -a "$controller/scripts" "$ctl/scripts"
  [ ! -d "$controller/deploy" ] || cp -a "$controller/deploy" "$ctl/deploy"
  for entry in "$scenarios"/* "$scenarios"/.[!.]*; do
    [ -e "$entry" ] || continue
    case $(basename "$entry") in *.sh | nightly | serial | quarantined) continue ;; esac
    cp -a "$entry" "$ctl/rsi/scenarios/"
  done
  checked="check-nightly-${name%.sh}-run.sh"
  cp -a "$file" "$ctl/rsi/scenarios/$checked"
  printf '%s\n' "$checked" >"$ctl/rsi/scenarios/serial"
  (
    exec 9>&- </dev/null >"$dir/gate.log" 2>&1
    close_held "${held[@]}"
    for var in $(compgen -e); do
      if [ ${#keep[@]} -gt 0 ]; then
        unset "$var" 2>/dev/null || true
      else
        case $var in PATH | HOME | LANG | TMPDIR | CARGO_HOME | RUSTUP_HOME) ;; *) unset "$var" 2>/dev/null || true ;; esac
      fi
    done
    for assignment in "${keep[@]}"; do export "$assignment"; done
    export SPAWN_GATE_JOBS=1 SPAWN_GATE_VERDICT="$dir/verdict/verdict.json"
    exec sh "$ctl/scripts/rsi/gate.sh" "$repo" "$main" "$main" "$ctl/rsi/scenarios"
  )
  status=$?
  verdict=$(cat "$dir/verdict/verdict.json" 2>/dev/null)
  if [ "$status" = 0 ] && [ "$(jq -r '.verdict // empty' <<<"$verdict" 2>/dev/null)" = accepted ]; then
    if [ "$(jq -r '(.flakes // []) | length' <<<"$verdict")" -gt 0 ]; then
      printf 'flaky\nfailed once and passed again\n'
    else
      printf 'pass\n\n'
    fi
    return
  fi
  if [ "$status" = 0 ] && [ "$(jq -r '.verdict // empty' <<<"$verdict" 2>/dev/null)" = rejected ]; then
    printf 'failed\n%s\n' "$(jq -r '.reason // "rejected"' <<<"$verdict")"
    return
  fi
  on=$(jq -r '.on // empty' <<<"$verdict" 2>/dev/null)
  if [ "$status" = 6 ] && [ "$on" = main ]; then
    printf 'failed\n%s\n' "$(jq -r '.reason // "main is red on it"' <<<"$verdict")"
    return
  fi
  runs=$(jq -r '.runs // empty' <<<"$verdict" 2>/dev/null)
  if [ "$status" = 6 ] && [ "$on" = "candidate and base" ] &&
    [ "$runs" = "1, then 1 on the candidate; 1, then 1 on the base" ]; then
    printf 'failed\nit asserted on every run (%s)\n' "$runs"
    return
  fi
  printf 'skipped\nthe gate exited %s%s: %s\n' "$status" "${on:+ (on $on)}" \
    "$( (jq -r '.reason // empty' <<<"$verdict" 2>/dev/null) || true)$(grep -v '^$' "$dir/gate.log" | tail -n 1)"
}

failed="" flaky="" skipped="" real_skipped="" taskonly="" reasons="" judged_any=0
for file in "${list[@]}"; do
  name=$(basename "$file")
  started=$(date +%s)
  result=$(judge "$file")
  outcome=$(head -n 1 <<<"$result")
  why=$(sed -n 2p <<<"$result")
  say "$name: $outcome in $(($(date +%s) - started))s${why:+ ($why)}"
  cp "$work/$name/gate.log" "$facts/$source_name.$name.log" 2>/dev/null ||
    rm -f "$facts/$source_name.$name.log"
  case $outcome in
  pass) judged_any=1 ;;
  failed) failed="$failed$name"$'\n'; judged_any=1 ;;
  flaky) flaky="$flaky$name"$'\n'; judged_any=1 ;;
  skipped)
    skipped="$skipped$name"$'\n'
    reasons="${reasons:+$reasons; }$name: $why"
    case "$why" in
    task-only:*) taskonly="$taskonly$name"$'\n' ;;
    *) real_skipped="$real_skipped$name"$'\n'; judged_any=1 ;;
    esac
    ;;
  esac
done
kill "$sampler" 2>/dev/null
wait "$sampler" 2>/dev/null
sampler=""
beside=$(cat "$work/beside" 2>/dev/null)
beside=${beside:-0}

if [ -n "$failed" ]; then state=red
elif [ -n "$real_skipped" ]; then state=skipped
elif [ -n "$flaky" ]; then state=flaky
elif [ "$judged_any" -eq 0 ] && [ -n "$taskonly" ]; then state=skipped
else state=green; fi
write_fact "$state" "$failed" "$flaky" "$skipped" "$beside" "$reasons"
case $state in
red) raise_red "$failed" ;;
green | flaky) clear_red ;;
esac
check_stale
exit 0
