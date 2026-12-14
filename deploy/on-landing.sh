#!/usr/bin/env bash
# Deploy-on-landing (#54): one timer tick deciding whether to run deploy/deploy.sh --main.
set -euo pipefail

if [ -z "${SPAWN_LIVE-}" ]; then
  printf 'on-landing: error: SPAWN_LIVE is not set (the unit sets it): nothing was done\n' >&2
  exit 2
fi
live=$SPAWN_LIVE
export SPAWN_LIVE
missions=$live/missions/spawn.git
checkout=$live/deploy-checkout
said_file=$live/on-landing.said
reason_prefix="deploy-on-landing "

say() { printf 'on-landing: %s\n' "$*"; }
say_once() {
  [ "$(cat "$said_file" 2>/dev/null)" = "$*" ] && return 0
  say "$*"
  printf '%s\n' "$*" >"$said_file.tmp" && mv "$said_file.tmp" "$said_file"
}
die() { printf 'on-landing: error: %s\n' "$*" >&2; exit 1; }
whole() {
  [[ $2 =~ ^[1-9][0-9]{0,5}$ ]] || die "$1 must be a whole number of seconds (1 to 999999), not '$2'"
}
spawn_live() { "$live/bin/spawn" "$@"; }
failed() {
  local out
  out=$(spawn_live mission deployed --head "$1" --ok false --by landing --reason "$2" 2>&1) ||
    printf 'on-landing: could not record the failure (%s)\n' "$(printf '%s' "$out" | head -c 300 | tr '\n' ' ')" >&2
  die "$2"
}

tick() {
  [ -d "$live" ] || die "no live directory $live"
  exec 8>>"$live/on-landing.lock"
  flock -n 8 || exit 0
  [ -f "$live/spawn.env" ] || die "no $live/spawn.env"
  local paused=${SPAWN_DEPLOY_ON_LANDING-}
  set -a
  # shellcheck disable=SC1091
  . "$live/spawn.env"
  set +a
  [ -z "$paused" ] || SPAWN_DEPLOY_ON_LANDING=$paused
  if [ "${SPAWN_DEPLOY_ON_LANDING-1}" = 0 ]; then
    say_once "paused: SPAWN_DEPLOY_ON_LANDING=0"
    return 0
  fi
  local quiet=${SPAWN_DEPLOY_QUIET_SECS:-60} max_wait=${SPAWN_DEPLOY_MAX_WAIT_SECS:-1800}
  local retry=${SPAWN_DEPLOY_RETRY_SECS:-1800} hold_secs=${SPAWN_DEPLOY_HOLD_SECS:-3600}
  whole SPAWN_DEPLOY_QUIET_SECS "$quiet"
  whole SPAWN_DEPLOY_MAX_WAIT_SECS "$max_wait"
  whole SPAWN_DEPLOY_RETRY_SECS "$retry"
  whole SPAWN_DEPLOY_HOLD_SECS "$hold_secs"
  [ -x "$live/bin/spawn" ] || die "no live binary $live/bin/spawn"

  local deployed read main hold_reason
  deployed=$(readlink "$live/controllers/spawn" 2>/dev/null) || deployed=""
  deployed=${deployed#spawn-}
  [[ $deployed =~ ^[0-9a-f]{40}$ ]] || deployed=""
  read=$(spawn_live mission landing --source "$missions" ${deployed:+--deployed "$deployed"}) ||
    die "could not read main's landing from the store (above)"
  main=$(printf '%s' "$read" | jq -er '.main') || die "the store's answer names no main"

  hold_reason=$(printf '%s' "$read" | jq -r '.hold.reason // empty')
  if [[ $hold_reason == "$reason_prefix"* ]] && flock -n "$live/deploy.lock" true; then
    local released
    released=$(spawn_live mission release --source "$missions") ||
      die "could not release the hold a killed deploy-on-landing left (above)"
    say "released hold $(printf '%s' "$released" | jq -r '.released') ($hold_reason): its tick or deploy was killed before it could"
    : >"$said_file"
    read=$(spawn_live mission landing --source "$missions" ${deployed:+--deployed "$deployed"}) ||
      die "could not read main's landing from the store (above)"
    main=$(printf '%s' "$read" | jq -er '.main') || die "the store's answer names no main"
  fi

  if [ "$main" = "$deployed" ]; then
    say_once "live at main $main"
    return 0
  fi
  if [ "$(printf '%s' "$read" | jq -r '.hold')" != null ]; then
    say_once "main $main waits: the source is held ($(printf '%s' "$read" | jq -r '.hold.reason // "no reason"')); the holder's deploy follows"
    return 0
  fi

  local requests request commit waiting=""
  requests=$(printf '%s' "$read" | jq -r '.owner_requests[]? | "\(.request) \(.commit)"') ||
    die "the store's answer does not read (owner_requests)"
  while read -r request commit; do
    [ -n "$request" ] || continue
    if [[ $commit =~ ^[0-9a-f]{40}$ ]] &&
      git --git-dir "$missions" merge-base --is-ancestor "$commit" "$main" 2>/dev/null; then
      continue
    fi
    waiting="$request $commit"
    break
  done <<<"$requests"
  if [ -n "$waiting" ]; then
    say_once "main $main waits: the owner's landing request ${waiting% *} (${waiting#* }) is waiting for its judging or in it; \
deployed once it has an outcome (spawn mission push --withdraw ${waiting% *} ends it)"
    return 0
  fi
  if [ -e "$live/deploy.pending" ]; then
    say_once "main $main waits: a deploy is pending ($(cat "$live/deploy.pending")); the owner's next deploy completes it"
    return 0
  fi
  if [ "$(printf '%s' "$read" | jq -r '.landing')" = null ]; then
    say_once "main $main has no gate-accepted landing in the store: not deployed here (a deploy with a gate's verdict file deploys it)"
    return 0
  fi

  local fact red nightly_note=""
  fact=${SPAWN_WORKSPACE_ROOT:-}/nightly/$(basename "$missions" .git).json
  if [ -n "${SPAWN_WORKSPACE_ROOT-}" ] && [ -f "$fact" ]; then
    if ! red=$(jq -er 'if type == "object" then (.red_since // "") else error("not an object") end' "$fact" 2>/dev/null); then
      say_once "main $main waits: the nightly's fact $fact does not read as JSON; deployed once it does (a nightly run writes it again), or by hand"
      return 0
    fi
    if [ -n "$red" ]; then
      say_once "main $main waits: the nightly is red since $red (failed: $(jq -r '(.failed // []) | join(" ")' "$fact" 2>/dev/null)); \
deployed after a green night, or by hand"
      return 0
    fi
  else
    nightly_note="; no nightly fact at ${fact#/}, so red was not checked"
  fi

  local now at first last_ok last_head last_at judging
  now=$(printf '%s' "$read" | jq -r '.now_ms')
  last_ok=$(printf '%s' "$read" | jq -r '.last_deploy.ok | tostring')
  last_head=$(printf '%s' "$read" | jq -r '.last_deploy.head // empty')
  last_at=$(printf '%s' "$read" | jq -r '.last_deploy.at_ms // 0')
  if [ "$last_ok" = false ] && [ "$last_head" = "$main" ] && [ $((now - last_at)) -lt $((retry * 1000)) ]; then
    say_once "main $main waits: its deploy failed $(((now - last_at) / 1000)) s ago; \
tried again $retry s after it (SPAWN_DEPLOY_RETRY_SECS), or at the next landing"
    return 0
  fi
  at=$(printf '%s' "$read" | jq -r '.landing.at_ms')
  first=$(printf '%s' "$read" | jq -r '.first_undeployed_ms // .landing.at_ms')
  judging=$(printf '%s' "$read" | jq -r '.judging // empty')
  [[ $judging =~ ^[0-9]+$ ]] || judging=1
  if [ "$judging" -gt 0 ] && [ $((now - at)) -lt $((quiet * 1000)) ] && [ $((now - first)) -lt $((max_wait * 1000)) ]; then
    say_once "main $main waits: landed $(((now - at) / 1000)) s ago and $judging task(s) of the source are judged or landing; \
deployed after $quiet s without a landing (SPAWN_DEPLOY_QUIET_SECS), at the latest $max_wait s after the first landing \
not live (SPAWN_DEPLOY_MAX_WAIT_SECS), or as soon as none is"
    return 0
  fi
  if ! flock -n "$live/deploy.lock" true; then
    say_once "main $main waits: another deploy holds $live/deploy.lock"
    return 0
  fi

  local lrec lev
  lrec=$(printf '%s' "$read" | jq -r '.landing.record')
  lev=$(printf '%s' "$read" | jq -r '.landing.event')
  say "deploying main $main (landed by $lrec, event $lev; live is ${deployed:-unknown}; $judging judged or landing$nightly_note)"
  : >"$said_file"
  if [ ! -d "$checkout/.git" ]; then
    [ ! -e "$checkout" ] && [ ! -L "$checkout" ] ||
      failed "$main" "$checkout is there but is no clone of $missions: move it away by hand, and the next tick makes the clone"
    git clone -q --no-checkout "$missions" "$checkout" ||
      failed "$main" "could not clone $missions into $checkout"
  fi
  git -C "$checkout" fetch -q "$missions" main || failed "$main" "could not fetch main into $checkout"
  git -C "$checkout" -c advice.detachedHead=false checkout -q --force --detach "$main" ||
    failed "$main" "could not check out $main in $checkout"
  if [ -f "$checkout/web/pnpm-lock.yaml" ] &&
    ! cmp -s "$checkout/web/pnpm-lock.yaml" "$checkout/web/node_modules/.pnpm/lock.yaml"; then
    command -v pnpm >/dev/null || failed "$main" "pnpm is not on PATH: the UI's dependencies for $main cannot be installed"
    local installed
    installed=$(sh "$checkout/scripts/web-install.sh" "$checkout/web" --prefer-offline --strict=web 2>&1) ||
      failed "$main" "scripts/web-install.sh refused or failed in $checkout/web: $(printf '%s\n' "$installed" | tail -n 1)"
  fi
  local held
  held=$(SPAWN_SOURCE_HOLD_SECS=$hold_secs spawn_live mission hold --source "$missions" --reason "$reason_prefix$main") ||
    die "could not hold $missions (above)"
  if [ "$(printf '%s' "$held" | jq -r '.main')" != "$main" ]; then
    spawn_live mission release --source "$missions" >/dev/null ||
      say "could not release hold $(printf '%s' "$held" | jq -r '.hold'); the next tick releases it"
    say "main moved past $main before the hold; the next tick decides again"
    return 0
  fi
  say "held $missions at $main (hold $(printf '%s' "$held" | jq -r '.hold'), at most $hold_secs s)"
  cd "$checkout"
  bash deploy/deploy.sh --main
}

tick "$@"
exit 0
