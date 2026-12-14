#!/usr/bin/env bash
# Pull-based sync of a managed node to a published Spawn build (node|full).
# Usage: scripts/fleet-sync-node.sh --manifest <file|url> [options]
#   or   --spawn-sha <sha> --node-sha <sha> (--artifacts <dir|url> | --source-dir <dir>) [--checksums <file|url>]
# Exit codes: 0 synced/current, 1 refused, 2 usage, 3 rolled back, 4 rollback failed.
set -euo pipefail

if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "fleet-sync-node: bash >= 4.4 is required" >&2
  exit 1
fi

prog=fleet-sync-node
say() { printf '%s: %s\n' "$prog" "$*"; }
warn() { printf '%s: %s\n' "$prog" "$*" >&2; }
die() { warn "refused: $*"; exit 1; }
die_usage() { warn "$*"; exit 2; }
usage() { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }
rmtree() { python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$1"; }

dry_run=0 mode=node manifest="" checksums="" artifacts="" source_dir="" spawn_sha="" node_sha=""
bin_dir="${SPAWN_SYNC_BIN_DIR:-$HOME/.local/share/spawn-rsi/bin}" web_dir="" units="" units_set=0
health_cmd="" health_retries=5 health_interval=2 health_timeout=10 smoke_timeout=10
systemctl_cmd="${SPAWN_SYNC_SYSTEMCTL:-systemctl --user}" force=0

declare -A val_flags=(
  [--mode]=mode [--manifest]=manifest [--checksums]=checksums [--artifacts]=artifacts
  [--source-dir]=source_dir [--spawn-sha]=spawn_sha [--node-sha]=node_sha
  [--bin-dir]=bin_dir [--web-dir]=web_dir [--health-cmd]=health_cmd
  [--health-retries]=health_retries [--health-interval]=health_interval
  [--health-timeout]=health_timeout [--smoke-timeout]=smoke_timeout [--systemctl]=systemctl_cmd
)
while [ "$#" -gt 0 ]; do
  if [ -n "${val_flags[$1]+x}" ]; then
    [ "$#" -ge 2 ] && [ -n "$2" ] || die_usage "$1 needs a value"
    printf -v "${val_flags[$1]}" '%s' "$2"
    shift 2
  else
    case "$1" in
      --check | --dry-run) dry_run=1 ;;
      --force) force=1 ;;
      --units) [ "$#" -ge 2 ] || die_usage "--units needs a value"; units=$2; units_set=1; shift ;;
      -h | --help) usage ;;
      *) die_usage "unknown argument: $1" ;;
    esac
    shift
  fi
done

case "$mode" in node | full) ;; *) die_usage "--mode must be node or full" ;; esac
for n in "$health_retries" "$health_interval" "$health_timeout" "$smoke_timeout"; do
  [[ "$n" =~ ^[0-9]+$ ]] || die_usage "retry/interval/timeout values must be whole numbers"
done
[ "$health_retries" -ge 1 ] || die_usage "--health-retries must be at least 1"
if [ -n "$manifest" ] && [ -n "$spawn_sha$node_sha$checksums" ]; then
  die_usage "--manifest excludes --spawn-sha/--node-sha/--checksums"
fi
if [ -z "$manifest" ] && { [ -z "$spawn_sha" ] || [ -z "$node_sha" ]; }; then
  die_usage "give --manifest, or both --spawn-sha and --node-sha"
fi
[ -n "$web_dir" ] || web_dir="$(dirname "$bin_dir")/web"
if [ "$units_set" = 0 ]; then
  units="spawn-node-edge.service spawn-node-gw.service spawn-node-out.service"
  [ "$mode" != full ] || units="spawn-core.service $units"
fi

is_url() { case "$1" in http://* | https://*) return 0 ;; *) return 1 ;; esac; }
shown() {
  local s=$1
  if is_url "$s"; then
    s=${s%%\?*}; s=${s%%#*}
    s=$(printf '%s' "$s" | sed -E 's#^(https?://)[^/@]*@#\1#')
  fi
  printf '%s' "$s"
}
if command -v sha256sum >/dev/null 2>&1; then sha256_of() { sha256sum -- "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then sha256_of() { shasum -a 256 -- "$1" | cut -d' ' -f1; }
else die "neither sha256sum nor shasum is installed"
fi

scratch=$(mktemp -d "${TMPDIR:-/tmp}/fleet-sync-node.XXXXXX")
lock_dir=""
cleanup() {
  rmtree "$scratch"
  [ -z "$lock_dir" ] || rmdir "$lock_dir" 2>/dev/null || true
}
trap cleanup EXIT

fetch() {
  if is_url "$1"; then
    command -v curl >/dev/null 2>&1 || die "curl is needed to fetch $(shown "$1")"
    curl -fsSL --proto '=https,http' --retry 3 --max-time 600 --speed-limit 32768 --speed-time 60 -o "$2" -- "$1" ||
      die "could not fetch $(shown "$1")"
  else
    [ -f "$1" ] || die "no such file: $1"
    cp -- "$1" "$2"
  fi
}

declare -A want_sha=()
have_checksums=0
parse_checksum_line() {
  if [[ "$1" =~ ^([0-9a-fA-F]{64})[[:space:]]+\*?([A-Za-z0-9._-]+)$ ]]; then
    local sum=${BASH_REMATCH[1],,} name=${BASH_REMATCH[2]}
    if [ -n "${want_sha[$name]:-}" ] && [ "${want_sha[$name]}" != "$sum" ]; then
      die "$2: two different checksums for $name"
    fi
    want_sha[$name]=$sum
    have_checksums=1
    return 0
  fi
  return 1
}
strip() { local s=${1%$'\r'}; s=${s#"${s%%[![:space:]]*}"}; printf '%s' "${s%"${s##*[![:space:]]}"}"; }
load_sum_file() { # <kind: manifest|checksums> <src>
  local kind=$1 n=0 raw line
  fetch "$2" "$scratch/$kind"
  while IFS= read -r raw || [ -n "$raw" ]; do
    n=$((n + 1))
    line=$(strip "$raw")
    case "$line" in '' | '#'*) continue ;; esac
    if [ "$kind" = manifest ]; then
      case "$line" in
        spawn_sha=*) spawn_sha=${line#spawn_sha=}; continue ;;
        node_sha=*) node_sha=${line#node_sha=}; continue ;;
        artifacts=*) [ -n "$artifacts" ] || artifacts=${line#artifacts=}; continue ;;
      esac
    fi
    parse_checksum_line "$line" "$kind line $n" || die "$kind line $n does not parse"
  done < "$scratch/$kind"
  [ "$have_checksums" = 1 ] || die "$kind lists no checksums"
}

if [ -n "$manifest" ]; then load_sum_file manifest "$manifest"
elif [ -n "$checksums" ]; then load_sum_file checksums "$checksums"
fi
[[ "$spawn_sha" =~ ^[0-9a-f]{40}$ ]] || die "spawn sha is not 40 lowercase hex"
[[ "$node_sha" =~ ^[0-9a-f]{40}$ ]] || die "node sha is not 40 lowercase hex"

if [ -n "$source_dir" ]; then
  command -v git >/dev/null 2>&1 || die "git is needed for --source-dir"
  head=$(git -C "$source_dir" rev-parse HEAD 2>/dev/null) || die "$source_dir is not a git checkout"
  [ "$head" = "$spawn_sha" ] || die "$source_dir is at $head, not spawn sha $spawn_sha"
  [ -n "$artifacts" ] || artifacts="$source_dir/target/release"
fi
[ -n "$artifacts" ] || die "no artifact source: give --artifacts, --source-dir or artifacts= in the manifest"
if is_url "$artifacts"; then
  [ "$have_checksums" = 1 ] || die "artifacts from a URL need checksums (--manifest or --checksums)"
else
  [ -d "$artifacts" ] || die "artifact directory not found: $artifacts"
fi

binaries=(spawn-node)
[ "$mode" != full ] || binaries+=(spawn spawn-hc)
state_file="$bin_dir/.fleet-sync.state"
current=""
[ ! -f "$state_file" ] || current=$(cat "$state_file")
target="spawn_sha=$spawn_sha node_sha=$node_sha mode=$mode"

say "plan: mode=$mode spawn=$spawn_sha node=$node_sha"
say "plan: artifacts from $(shown "$artifacts"); checksums: $([ "$have_checksums" = 1 ] && echo verified || echo none)"
say "plan: install ${binaries[*]}$([ "$mode" = full ] && echo ' web') into $bin_dir$([ "$mode" = full ] && echo " (web: $web_dir)")"
say "plan: restart units: ${units:-<none>}; health: ${health_cmd:-<none>}"
if [ "$current" = "$target" ] && [ "$force" = 0 ]; then say "already current ($target)"; exit 0; fi

stage_one() {
  local name=$1 dest=$2 src
  if is_url "$artifacts"; then
    fetch "${artifacts%/}/$name" "$dest"
  else
    src="$artifacts/$name"
    [ -f "$src" ] || die "artifact missing: $src"
    cp -- "$src" "$dest" || die "could not copy $src"
  fi
  if [ "$have_checksums" = 1 ]; then
    local want=${want_sha[$name]:-} got
    [ -n "$want" ] || die "no checksum listed for $name"
    got=$(sha256_of "$dest")
    [ "$got" = "$want" ] || die "sha256 mismatch for $name (want $want, got $got)"
  fi
}

run_bounded() {
  local secs=$1; shift
  if command -v timeout >/dev/null 2>&1; then timeout -k 2 "$secs" "$@"; return; fi
  "$@" &
  local pid=$! waited=0
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$waited" -ge "$((secs * 10))" ]; then
      kill -TERM "$pid" 2>/dev/null || true; sleep 1
      kill -KILL "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true
      return 124
    fi
    sleep 0.1
    waited=$((waited + 1))
  done
  wait "$pid"
}
smoke() {
  run_bounded "$smoke_timeout" "$1" --version >/dev/null 2>&1 ||
    run_bounded "$smoke_timeout" "$1" --help >/dev/null 2>&1
}

if [ "$dry_run" = 1 ]; then
  stage_dir="$scratch/stage"
  mkdir -p "$stage_dir"
else
  mkdir -p "$bin_dir"
  stage_dir="$bin_dir"
  lock_dir="$bin_dir/.fleet-sync.lock"
  mkdir "$lock_dir" 2>/dev/null || { lock_dir=""; die "another sync holds $bin_dir/.fleet-sync.lock"; }
fi

staged=()
discard_staged() {
  local f
  for f in "${staged[@]}"; do rmtree "$f"; rm -f -- "$f"; done
}
for name in "${binaries[@]}"; do
  dest="$stage_dir/$name.staged"
  rm -f -- "$dest"
  staged+=("$dest")
  (stage_one "$name" "$dest") || { discard_staged; exit 1; }
  chmod 0755 "$dest"
  smoke "$dest" || { discard_staged; die "staged $name failed its smoke run (--version/--help)"; }
  say "staged $name ($(sha256_of "$dest"))"
done
web_staged=""
if [ "$mode" = full ]; then
  if [ "$dry_run" = 1 ]; then web_staged="$scratch/web.staged"; else web_staged="${web_dir%/}.staged"; fi
  rmtree "$web_staged"
  staged+=("$web_staged")
  if is_url "$artifacts" || [ -f "$artifacts/web.tar.gz" ] || [ -n "${want_sha[web.tar.gz]:-}" ]; then
    (stage_one web.tar.gz "$scratch/web.tar.gz") || { discard_staged; exit 1; }
    mkdir -p "$web_staged"
    tar -xzf "$scratch/web.tar.gz" -C "$web_staged" || { discard_staged; die "web.tar.gz does not extract"; }
  elif [ -d "$artifacts/web" ]; then
    [ "$have_checksums" = 0 ] || { discard_staged; die "checksums given but web.tar.gz is not listed"; }
    cp -R -- "$artifacts/web" "$web_staged"
  else
    discard_staged; die "full mode needs web.tar.gz or a web/ directory in the artifacts"
  fi
  say "staged web"
fi
if [ "$dry_run" = 1 ]; then say "dry run: verified and smoke-tested; nothing changed"; exit 0; fi

swapped=() first_install=()
for name in "${binaries[@]}"; do
  live="$bin_dir/$name"
  if [ -e "$live" ]; then
    if cmp -s -- "$live" "$live.staged"; then rm -f -- "$live.staged"; say "$name unchanged"; continue; fi
    rm -f -- "$live.prev.tmp"
    ln -- "$live" "$live.prev.tmp" 2>/dev/null || cp -p -- "$live" "$live.prev.tmp"
    mv -f -- "$live.prev.tmp" "$live.prev"
    swapped+=("$name")
  else
    first_install+=("$name")
  fi
  mv -f -- "$live.staged" "$live"
  say "installed $name"
done
web_swapped=0 web_first=0
if [ "$mode" = full ]; then
  if [ -d "$web_dir" ]; then
    rmtree "${web_dir%/}.prev"
    mv -- "$web_dir" "${web_dir%/}.prev"
    web_swapped=1
  else
    mkdir -p "$(dirname "$web_dir")"
    web_first=1
  fi
  mv -- "$web_staged" "$web_dir"
  say "installed web"
fi

restart_units() {
  [ -n "$units" ] || return 0
  # shellcheck disable=SC2086
  $systemctl_cmd restart -- $units
}
health_ok() {
  [ -n "$health_cmd" ] || return 0
  local try
  for ((try = 1; try <= health_retries; try++)); do
    if run_bounded "$health_timeout" bash -c "$health_cmd" >/dev/null 2>&1; then
      say "health ok (try $try)"
      return 0
    fi
    warn "health check failed (try $try/$health_retries)"
    if [ "$try" -lt "$health_retries" ]; then sleep "$health_interval"; fi
  done
  return 1
}
rollback() {
  local failed=0 name live
  warn "rolling back to the .prev copies"
  for name in "${swapped[@]}"; do
    live="$bin_dir/$name"
    { cp -p -- "$live.prev" "$live.rollback" && mv -f -- "$live.rollback" "$live"; } || failed=1
  done
  for name in "${first_install[@]}"; do rm -f -- "$bin_dir/$name" || failed=1; done
  if [ "$web_swapped" = 1 ]; then
    { rmtree "${web_dir%/}.failed" && mv -- "$web_dir" "${web_dir%/}.failed" &&
      cp -R -- "${web_dir%/}.prev" "$web_dir" && rmtree "${web_dir%/}.failed"; } || failed=1
  elif [ "$web_first" = 1 ]; then
    rmtree "$web_dir" || failed=1
  fi
  restart_units || failed=1
  if [ "$failed" = 0 ] && health_ok; then warn "rolled back; the previous build is healthy"; exit 3; fi
  warn "rollback failed or the previous build is unhealthy too: fix by hand"
  exit 4
}

restart_units || { warn "restarting units failed"; rollback; }
health_ok || rollback
printf '%s\n' "$target" > "$state_file.tmp"
mv -f -- "$state_file.tmp" "$state_file"
say "synced ($target)"
