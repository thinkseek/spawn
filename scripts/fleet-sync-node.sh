#!/usr/bin/env bash
# Pull-based sync of a managed node to a published Spawn build (node|full).
# Usage: scripts/fleet-sync-node.sh --manifest <file|url> [options]
#   or   --spawn-sha <sha> --node-sha <sha> (--artifacts <dir|url> | --source-dir <dir>) [--checksums <file|url>]
# Exit codes: 0 synced/current, 1 refused, 2 usage, 3 rolled back, 4 rollback failed.
set -euo pipefail

prog=fleet-sync-node
# shellcheck source=scripts/lib-common.sh
. "$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)/lib-common.sh"
require_bash44 "$prog"

dry_run=0 mode=node manifest="" checksums="" artifacts="" source_dir="" spawn_sha="" node_sha=""
bin_dir="${SPAWN_SYNC_BIN_DIR:-$HOME/.local/share/spawn-rsi/bin}" web_dir="" units="" units_set=0
health_cmd="" health_retries=5 health_interval=2 health_timeout=10 smoke_timeout=10
systemctl_cmd="${SPAWN_SYNC_SYSTEMCTL:-systemctl --user}" force=0

declare -A val_flags=(
  [--mode]=mode [--manifest]=manifest [--checksums]=checksums [--artifacts]=artifacts
  [--source-dir]=source_dir [--spawn-sha]=spawn_sha [--node-sha]=node_sha [--bin-dir]=bin_dir
  [--web-dir]=web_dir [--health-cmd]=health_cmd [--health-retries]=health_retries
  [--health-interval]=health_interval [--health-timeout]=health_timeout [--smoke-timeout]=smoke_timeout [--systemctl]=systemctl_cmd
)
while [ "$#" -gt 0 ]; do
  if [ -n "${val_flags[$1]+x}" ]; then
    [ "$#" -ge 2 ] && [ -n "$2" ] || die_usage "$1 needs a value"
    printf -v "${val_flags[$1]}" '%s' "$2"; shift 2
  else
    case "$1" in
      --check | --dry-run) dry_run=1 ;; --force) force=1 ;;
      --units) [ "$#" -ge 2 ] || die_usage "--units needs a value"; units=$2; units_set=1; shift ;;
      -h | --help) usage ;; *) die_usage "unknown argument: $1" ;;
    esac
    shift
  fi
done

case "$mode" in node | full) ;; *) die_usage "--mode must be node or full" ;; esac
for n in "$health_retries" "$health_interval" "$health_timeout" "$smoke_timeout"; do [[ "$n" =~ ^[0-9]+$ ]] || die_usage "numeric option invalid"; done
[ "$health_retries" -ge 1 ] || die_usage "--health-retries must be >= 1"
[ -z "$manifest" ] || [ -z "$spawn_sha$node_sha$checksums" ] || die_usage "--manifest excludes --spawn-sha/--node-sha/--checksums"
[ -n "$manifest" ] || { [ -n "$spawn_sha" ] && [ -n "$node_sha" ]; } || die_usage "give --manifest, or both --spawn-sha and --node-sha"
[ -n "$web_dir" ] || web_dir="$(dirname "$bin_dir")/web"
if [ "$units_set" = 0 ]; then
  units="spawn-node-edge.service spawn-node-gw.service spawn-node-out.service"
  [ "$mode" != full ] || units="spawn-core.service $units"
fi

is_url() { [[ "$1" == https://* ]]; }
reject_plaintext_url() {
  [[ "$1" != http://* ]] || die "refusing plaintext http URL (use https): $(redact_url "$1")"
}
shown() { [[ "$1" =~ ^[A-Za-z][A-Za-z0-9+.-]*:// ]] && redact_url "$1" || printf '%s' "$1"; }
init_sha256_tools

scratch=$(mktemp -d "${TMPDIR:-/tmp}/fleet-sync-node.XXXXXX") lock_dir=""
trap 'rm_tree "$scratch"; [ -z "$lock_dir" ] || rmdir "$lock_dir" 2>/dev/null || true' EXIT

fetch() {
  reject_plaintext_url "$1"
  if is_url "$1"; then
    command -v curl >/dev/null 2>&1 || die "curl is needed to fetch $(shown "$1")"
    curl -q -fsSL --proto '=https' --proto-redir '=https' --max-redirs 3 --retry 3 --max-time 600 --speed-limit 32768 --speed-time 60 -o "$2" -- "$1" || die "could not fetch $(shown "$1")"
  else [ -f "$1" ] || die "no such file: $1"; cp -- "$1" "$2"; fi
}

declare -A want_sha=()
have_checksums=0
strip() { local s=${1%$'\r'}; s=${s#"${s%%[![:space:]]*}"}; printf '%s' "${s%"${s##*[![:space:]]}"}"; }
load_sum_file() {
  local kind=$1 n=0 raw line sum name
  fetch "$2" "$scratch/$kind"
  while IFS= read -r raw || [ -n "$raw" ]; do
    n=$((n + 1)); line=$(strip "$raw")
    case "$line" in '' | '#'*) continue ;; esac
    if [ "$kind" = manifest ]; then
      case "$line" in
        spawn_sha=*) spawn_sha=${line#spawn_sha=}; continue ;;
        node_sha=*) node_sha=${line#node_sha=}; continue ;;
        artifacts=*) [ -n "$artifacts" ] || artifacts=${line#artifacts=}; continue ;;
      esac
    fi
    if [[ "$line" =~ ^([0-9a-fA-F]{64})[[:space:]]+\*?([A-Za-z0-9._-]+)$ ]]; then
      sum=${BASH_REMATCH[1],,} name=${BASH_REMATCH[2]}
      [ -z "${want_sha[$name]:-}" ] || [ "${want_sha[$name]}" = "$sum" ] || die "$kind line $n: conflicting checksums for $name"
      want_sha[$name]=$sum; have_checksums=1
    else die "$kind line $n does not parse"; fi
  done < "$scratch/$kind"
  [ "$have_checksums" = 1 ] || die "$kind lists no checksums"
}

if [ -n "$manifest" ]; then load_sum_file manifest "$manifest"
elif [ -n "$checksums" ]; then load_sum_file checksums "$checksums"; fi
[[ "$spawn_sha" =~ ^[0-9a-f]{40}$ ]] && [[ "$node_sha" =~ ^[0-9a-f]{40}$ ]] || die "spawn/node sha must be 40 lowercase hex"

if [ -n "$source_dir" ]; then
  command -v git >/dev/null 2>&1 || die "git is needed for --source-dir"
  head=$(git -C "$source_dir" rev-parse HEAD 2>/dev/null) || die "$source_dir is not a git checkout"
  [ "$head" = "$spawn_sha" ] || die "$source_dir is at $head, not spawn sha $spawn_sha"
  [ -n "$artifacts" ] || artifacts="$source_dir/target/release"
fi
[ -n "$artifacts" ] || die "no artifact source"
reject_plaintext_url "$artifacts"
if is_url "$artifacts"; then [ "$have_checksums" = 1 ] || die "URL artifacts need checksums"
else [ -d "$artifacts" ] || die "artifact directory not found: $(shown "$artifacts")"; fi

binaries=(spawn-node); [ "$mode" != full ] || binaries+=(spawn spawn-hc)
state_file="$bin_dir/.fleet-sync.state" current=""
[ ! -f "$state_file" ] || current=$(cat "$state_file")
target="spawn_sha=$spawn_sha node_sha=$node_sha mode=$mode"

say "plan: mode=$mode spawn=$spawn_sha node=$node_sha artifacts=$(shown "$artifacts"); checksums: $([ "$have_checksums" = 1 ] && echo verified || echo none)"
[ "$current" = "$target" ] && [ "$force" = 0 ] && { say "already current ($target)"; exit 0; }

stage_one() {
  if is_url "$artifacts"; then fetch "${artifacts%/}/$1" "$2"
  else [ -f "$artifacts/$1" ] || die "artifact missing: $artifacts/$1"; cp -- "$artifacts/$1" "$2" || die "could not copy $artifacts/$1"; fi
  if [ "$have_checksums" = 1 ]; then
    local want=${want_sha[$1]:-} got; [ -n "$want" ] || die "no checksum listed for $1"
    got=$(sha256_of "$2"); [ "$got" = "$want" ] || die "sha256 mismatch for $1 (want $want, got $got)"
  fi
}

run_bounded() {
  local secs=$1; shift
  if command -v timeout >/dev/null 2>&1; then timeout -k 2 "$secs" "$@"; return; fi
  "$@" & local pid=$! waited=0
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$waited" -ge "$((secs * 10))" ]; then kill -TERM "$pid" 2>/dev/null || true; sleep 1; kill -KILL "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; return 124; fi
    sleep 0.1; waited=$((waited + 1))
  done
  wait "$pid"
}
smoke() { run_bounded "$smoke_timeout" "$1" --version >/dev/null 2>&1 || run_bounded "$smoke_timeout" "$1" --help >/dev/null 2>&1; }

if [ "$dry_run" = 1 ]; then stage_dir="$scratch/stage"; mkdir -p "$stage_dir"
else
  mkdir -p "$bin_dir"; stage_dir="$bin_dir"; lock_dir="$bin_dir/.fleet-sync.lock"
  mkdir "$lock_dir" 2>/dev/null || { lock_dir=""; die "another sync holds $bin_dir/.fleet-sync.lock"; }
fi

staged=()
discard_staged() { local f; for f in "${staged[@]}"; do rm_tree "$f"; rm -f -- "$f"; done; }
for name in "${binaries[@]}"; do
  dest="$stage_dir/$name.staged"; rm -f -- "$dest"; staged+=("$dest")
  (stage_one "$name" "$dest") || { discard_staged; exit 1; }
  chmod 0755 "$dest"
  smoke "$dest" || { discard_staged; die "staged $name failed its smoke run (--version/--help)"; }
  say "staged $name ($(sha256_of "$dest"))"
done
web_staged=""
if [ "$mode" = full ]; then
  [ "$dry_run" = 1 ] && web_staged="$scratch/web.staged" || web_staged="${web_dir%/}.staged"
  rm_tree "$web_staged"; staged+=("$web_staged")
  if is_url "$artifacts" || [ -f "$artifacts/web.tar.gz" ] || [ -n "${want_sha[web.tar.gz]:-}" ]; then
    (stage_one web.tar.gz "$scratch/web.tar.gz") || { discard_staged; exit 1; }
    mkdir -p "$web_staged"; tar --no-same-owner --no-same-permissions -xzf "$scratch/web.tar.gz" -C "$web_staged" || { discard_staged; die "web.tar.gz does not extract"; }
  elif [ -d "$artifacts/web" ]; then
    [ "$have_checksums" = 0 ] || { discard_staged; die "checksums given but web.tar.gz is not listed"; }
    cp -R -- "$artifacts/web" "$web_staged"
  else discard_staged; die "full mode needs web.tar.gz or web/"; fi
  say "staged web"
fi
[ "$dry_run" = 1 ] && { say "dry run: verified and smoke-tested; nothing changed"; exit 0; }

swapped=() first_install=()
for name in "${binaries[@]}"; do
  live="$bin_dir/$name"
  if [ -e "$live" ]; then
    if cmp -s -- "$live" "$live.staged"; then rm -f -- "$live.staged"; say "$name unchanged"; continue; fi
    rm -f -- "$live.prev.tmp"; ln -- "$live" "$live.prev.tmp" 2>/dev/null || cp -p -- "$live" "$live.prev.tmp"
    mv -f -- "$live.prev.tmp" "$live.prev"; swapped+=("$name")
  else first_install+=("$name"); fi
  mv -f -- "$live.staged" "$live"; say "installed $name"
done
web_swapped=0 web_first=0
if [ "$mode" = full ]; then
  if [ -d "$web_dir" ]; then rm_tree "${web_dir%/}.prev"; mv -- "$web_dir" "${web_dir%/}.prev"; web_swapped=1
  else mkdir -p "$(dirname "$web_dir")"; web_first=1; fi
  mv -- "$web_staged" "$web_dir"; say "installed web"
fi

# shellcheck disable=SC2086
restart_units() { [ -z "$units" ] || $systemctl_cmd restart -- $units; }
health_ok() {
  [ -n "$health_cmd" ] || return 0
  local try
  for ((try = 1; try <= health_retries; try++)); do
    if run_bounded "$health_timeout" bash -c "$health_cmd" >/dev/null 2>&1; then say "health ok (try $try)"; return 0; fi
    warn "health check failed (try $try/$health_retries)"
    [ "$try" -lt "$health_retries" ] && sleep "$health_interval" || true
  done
  return 1
}
rollback() {
  local failed=0 name live; warn "rolling back to .prev"
  for name in "${swapped[@]}"; do live="$bin_dir/$name"; { cp -p -- "$live.prev" "$live.rollback" && mv -f -- "$live.rollback" "$live"; } || failed=1; done
  for name in "${first_install[@]}"; do rm -f -- "$bin_dir/$name" || failed=1; done
  if [ "$web_swapped" = 1 ]; then
    { rm_tree "${web_dir%/}.failed" && mv -- "$web_dir" "${web_dir%/}.failed" && cp -R -- "${web_dir%/}.prev" "$web_dir" && rm_tree "${web_dir%/}.failed"; } || failed=1
  elif [ "$web_first" = 1 ]; then rm_tree "$web_dir" || failed=1; fi
  restart_units || failed=1
  [ "$failed" = 0 ] && health_ok && { warn "rolled back; previous build healthy"; exit 3; }
  warn "rollback failed or previous build unhealthy"; exit 4
}

restart_units || { warn "restarting units failed"; rollback; }
health_ok || rollback
printf '%s\n' "$target" > "$state_file.tmp" && mv -f -- "$state_file.tmp" "$state_file"
say "synced ($target)"
