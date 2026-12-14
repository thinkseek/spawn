#!/usr/bin/env bash
# Controller tree manager: build, activate, switch, update, list, verify, gc, deps, deps-prune, path.
# Stores immutable commit generations under $SPAWN_LIVE/controllers (default ~/.local/share/spawn-rsi).
set -euo pipefail

say() { printf 'controller: %s\n' "$*" >&2; }
die() { printf 'controller: %s\n' "$*" >&2; exit 1; }

live=${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}
tree=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
dir=$live/controllers deps=$live/deps pin_pid=${SPAWN_CONTROLLER_PIN_PID:-$$}

SLOT_MANIFEST_HEADER=spawn-controller-slots-v1
SLOT_REL_LEGACY=bin/spawn-gate
SLOT_REL_X86_64=bin/spawn-gate-linux-x86_64
SLOT_REL_AARCH64=bin/spawn-gate-linux-aarch64

usage() {
  die "usage: deploy/controller.sh build|update <name> <git-dir> <commit> [<web-node-modules>] [<gate-bin>] \
[--gate-linux-x86_64 <path>] [--gate-linux-aarch64 <path>] | activate <name> <built-directory> | \
switch <name> <commit> | list <name> | verify <name> | gc <name> | deps <name> <git-dir> <commit> | \
deps-prune <name> | path <name>"
}

parse_build_args() {
  BUILD_POS=() OPT_GATE_X86_64='' OPT_GATE_AARCH64=''
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --gate-linux-x86_64) [ "$#" -ge 2 ] || die "$1 requires a path"; OPT_GATE_X86_64=$2; shift 2 ;;
      --gate-linux-x86_64=*) OPT_GATE_X86_64=${1#*=}; shift ;;
      --gate-linux-aarch64) [ "$#" -ge 2 ] || die "$1 requires a path"; OPT_GATE_AARCH64=$2; shift 2 ;;
      --gate-linux-aarch64=*) OPT_GATE_AARCH64=${1#*=}; shift ;;
      --) shift; BUILD_POS+=("$@"); break ;;
      -*) die "unknown build/update option: $1" ;;
      *) BUILD_POS+=("$1"); shift ;;
    esac
  done
}

valid_name() { [[ $1 =~ ^[a-z][a-z0-9-]*$ ]] || die "a controller name is lowercase letters, digits and dashes, not $1"; }

locked=''
lock() {
  [ "$locked" = "$1" ] && return 0
  mkdir -p "$dir"
  exec 8>>"$dir/.$1.lock"
  flock -w 600 8 || die "another build or switch of $1 holds $dir/.$1.lock"
  locked=$1
}

set_mode() { find "$1" -path "$1/web/node_modules" -prune -o \( -type d -o -type f \) -exec chmod "$2" {} +; }
set_mode_all() { find "$1" \( -type d -o -type f \) -exec chmod "$2" {} +; }
remove_tree() {
  [ -e "$1" ] || [ -L "$1" ] || return 0
  set_mode "$1" u+w 2>/dev/null || true
  set_mode_all "$1" u+w 2>/dev/null || true
  python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$1"
}

in_use() {
  local hit physical
  if ! physical=$(readlink -f "$1" 2>/dev/null) || [ -z "$physical" ] ||
    [ "$(readlink "/proc/$BASHPID/cwd" 2>/dev/null)" != "$(pwd -P)" ]; then
    say "cannot tell whether a process uses $1 (/proc or the path does not resolve)"
    return 0
  fi
  hit=$(find /proc/[0-9]*/cwd /proc/[0-9]*/root /proc/[0-9]*/fd -maxdepth 1 \
    \( -lname "$physical" -o -lname "$physical/*" -o -lname "$1" -o -lname "$1/*" \) -print -quit 2>/dev/null) || true
  [ -n "$hit" ]
}

judged() {
  local physical file named what path
  judged_why=""
  [ -n "${SPAWN_WORKSPACE_ROOT-}" ] && [ -d "$SPAWN_WORKSPACE_ROOT/judgings" ] || return 1
  physical=$(readlink -f "$1" 2>/dev/null) || physical=$1
  for file in "$SPAWN_WORKSPACE_ROOT"/judgings/*/judging.json; do
    [ -e "$file" ] || continue
    if ! named=$(jq -er '"gate \(.gate // "")", "scenarios \(.scenarios // "")"' "$file" 2>/dev/null); then
      judged_why="$file cannot be read, so it may name it"
      return 0
    fi
    while read -r what path; do
      case $path in
      "$physical"/* | "$1"/* | "$physical" | "$1")
        judged_why="the judging $(basename "$(dirname "$file")") runs its $what from it"
        return 0
        ;;
      esac
    done <<<"$named"
  done
  return 1
}

copy_modules() {
  if cp -a --reflink=always "$1" "$2" 2>/dev/null; then
    say "web/node_modules: reflinked from $1"
    return
  fi
  remove_tree "$2"
  if cp -a "$1" "$2"; then
    printf 'controller: warning: web/node_modules is a full copy of %s (%s): the filesystem makes no reflinks\n' \
      "$1" "$(du -sh "$2" | cut -f1)" >&2
    return
  fi
  remove_tree "$2"
  die "web/node_modules copy from $1 failed"
}

deps_sha() {
  git --git-dir="$1" cat-file -e "$2:pnpm-lock.yaml" 2>/dev/null || return 0
  git --git-dir="$1" show "$2:pnpm-lock.yaml" | sha256sum | cut -d' ' -f1
}

deps() {
  local name=$1 git_dir=$2 commit=$3 sha root final pnpm tmp
  valid_name "$name"
  commit=$(git --git-dir="$git_dir" rev-parse --verify --quiet "$commit^{commit}") || die "no commit $3 in $git_dir"
  sha=$(deps_sha "$git_dir" "$commit")
  [ -n "$sha" ] || die "$commit has no pnpm-lock.yaml at its root: no deps to install"
  root=$deps/$name final=$root/$sha
  lock "$name"
  if [ -f "$final/.deps" ] && [ "$(cat "$final/.deps")" = "$sha" ]; then
    say "deps $name-$sha is already installed"
    printf '%s\n' "$final"
    return
  fi
  [ ! -e "$final" ] || die "$final exists but is not a complete deps tree (no .deps naming $sha): look at it and remove it"
  pnpm=${SPAWN_PNPM:-pnpm}
  command -v "$pnpm" >/dev/null 2>&1 || die "$pnpm is not on PATH: it installs a deps tree"
  mkdir -p "$root"
  tmp=$(mktemp -d "$root/.$sha.tmp.XXXXXX")
  # shellcheck disable=SC2064
  trap "remove_tree '$tmp'" EXIT
  git --git-dir="$git_dir" archive "$commit" | tar -x -C "$tmp"
  SPAWN_PNPM=$pnpm sh "$tree/scripts/web-install.sh" "$tmp" --prefer-offline --strict=supply ||
    die "pnpm install failed in $tmp (above)"
  [ -f "$tmp/node_modules/.pnpm/lock.yaml" ] || die "$tmp has no node_modules/.pnpm/lock.yaml after pnpm install"
  if find "$tmp" -type f -links +1 -print -quit | grep -q .; then
    die "$tmp has files hardlinked outside it (pnpm imported from the store as hardlinks): \
the tree could not be made read-only without changing the store"
  fi
  printf '%s\n' "$sha" >"$tmp/.deps"
  set_mode_all "$tmp" a-w
  chmod u+w "$tmp"
  mv -T "$tmp" "$final"
  chmod a-w "$final"
  trap - EXIT
  say "installed deps $name-$sha"
  printf '%s\n' "$final"
}

deps_point() {
  [ -n "$2" ] && [ -d "$deps/$1/$2" ] || return 0
  ln -sfn "$2" "$deps/$1/.current.new"
  mv -T "$deps/$1/.current.new" "$deps/$1/current"
}

deps_linked() {
  local ws target
  for ws in "$live"/ws/*/node_modules/.pnpm; do
    [ -L "$ws" ] || continue
    target=$(readlink -f "$ws" 2>/dev/null) || continue
    case "$target" in "$1"/*) return 0 ;; esac
  done
  return 1
}

deps_prune() {
  local name=$1 root=$deps/$1 keep_current='' keep_prev='' entry base
  [ -d "$root" ] || return 0
  [ -f "$dir/$name/.deps" ] && keep_current=$(cat "$dir/$name/.deps")
  [ -L "$dir/$name.prev" ] && [ -f "$dir/$name.prev/.deps" ] && keep_prev=$(cat "$dir/$name.prev/.deps")
  for entry in "$root"/*; do
    [ -d "$entry" ] || continue
    base=${entry##*/}
    [[ $base =~ ^[0-9a-f]{64}$ ]] || continue
    [ "$base" = "$keep_current" ] || [ "$base" = "$keep_prev" ] && continue
    if deps_linked "$entry"; then say "kept deps/$name/$base: an agent's workspace still links to it"; continue; fi
    if in_use "$entry"; then say "kept deps/$name/$base: a process still uses it"; continue; fi
    remove_tree "$entry"
    say "removed deps/$name/$base"
  done
}

gate_sha() { sha256sum -- "$1" | awk '{print $1}'; }
gate_src_strict() { [ -n "$1" ] && [ ! -L "$1" ] && [ -f "$1" ] && [ -x "$1" ]; }
path_occupied() { [ -e "$1" ] || [ -L "$1" ]; }

installed_slot_matches() {
  local installed=$1/$2 src=$3 want have
  gate_src_strict "$installed" || return 1
  want=$(gate_sha "$src") && have=$(gate_sha "$installed") && [ -n "$want" ] && [ "$want" = "$have" ]
}

staged_gate_slot_verified() {
  local stage=$1 rel=$2 src=$3 p=$1/$2 m
  if [ -L "$p" ] || [ ! -f "$p" ]; then
    echo "controller build: staged gate slot $rel is missing, a symbolic link or not a regular file" >&2; return 1
  fi
  [ -x "$p" ] || { echo "controller build: staged gate slot $rel is not executable" >&2; return 1; }
  m=$(LC_ALL=C stat -c '%a' -- "$p" 2>/dev/null) || { echo "controller build: cannot stat staged gate slot $rel" >&2; return 1; }
  case "$m" in
    [0-7][0-7][0-7] | [0-7][0-7][0-7][0-7]) ;;
    *) echo "controller build: staged gate slot $rel reports an unreadable mode: $m" >&2; return 1 ;;
  esac
  if [ $((8#$m & 0222)) -ne 0 ]; then
    echo "controller build: staged gate slot $rel is not read-only (mode $m still has write bits)" >&2; return 1
  fi
  if [ $((8#$m & 0111)) -eq 0 ]; then
    echo "controller build: staged gate slot $rel has no execute bits (mode $m)" >&2; return 1
  fi
  if ! installed_slot_matches "$stage" "$rel" "$src"; then
    echo "controller build: staged gate slot $rel bytes do not match the requested source $src (SHA-256 mismatch)" >&2
    return 1
  fi
}

slot_manifest_record() {
  local size sha
  size=$(LC_ALL=C stat -c %s -- "$3" 2>/dev/null) || return 1
  sha=$(gate_sha "$3") || return 1
  printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$size" "$sha"
}
gate_descriptor_slot() {
  if [ -z "$3" ]; then printf '%s\t%s\tabsent\n' "$1" "$2"; else slot_manifest_record "$1" "$2" "$3"; fi
}

gate_request_fingerprint() {
  local legacy=$1 x86=$2 arm=$3 fp
  if [ -z "$x86" ] && [ -z "$arm" ]; then gate_sha "$legacy" | awk '{ print substr($1,1,8) }'; return 0; fi
  fp=$({
    printf 'spawn-controller-gate-set-v1\n'
    gate_descriptor_slot legacy "$SLOT_REL_LEGACY" "$legacy"
    gate_descriptor_slot x86_64 "$SLOT_REL_X86_64" "$x86"
    gate_descriptor_slot aarch64 "$SLOT_REL_AARCH64" "$arm"
  } | sha256sum | awk '{ print substr($1,1,8) }') || return 1
  printf '%s\n' "$fp"
}

gate_slot_summary() {
  local p=$1/$2 sha
  path_occupied "$p" || { printf '%s\n' '-'; return 0; }
  if [ -L "$p" ] || [ ! -f "$p" ] || [ ! -x "$p" ]; then printf '%s\n' symlink; return 0; fi
  sha=$(gate_sha "$p" 2>/dev/null) || { printf '%s\n' unreadable; return 0; }
  printf '%s\n' "${sha:0:16}"
}

write_slot_manifest() {
  local stage=$1 commit=$2 gate_legacy=$3 gate_x86=$4 gate_arm=$5
  {
    printf '%s\n%s\n' "$SLOT_MANIFEST_HEADER" "$commit"
    [ -z "$gate_legacy" ] || slot_manifest_record legacy "$SLOT_REL_LEGACY" "$stage/$SLOT_REL_LEGACY"
    [ -z "$gate_x86" ] || slot_manifest_record x86_64 "$SLOT_REL_X86_64" "$stage/$SLOT_REL_X86_64"
    [ -z "$gate_arm" ] || slot_manifest_record aarch64 "$SLOT_REL_AARCH64" "$stage/$SLOT_REL_AARCH64"
  } >"$stage/.controller-slots" || return 1
}

parse_slot_manifest() {
  local mp=$1 commit=$2 line lineno=0 label rel size sha j
  META_LABELS=() META_RELS=() META_SIZES=() META_SHAS=()
  [ -f "$mp" ] || return 1
  while IFS= read -r line || [ -n "$line" ]; do
    lineno=$((lineno + 1))
    case $lineno in
      1) [ "$line" = "$SLOT_MANIFEST_HEADER" ] || return 1 ;;
      2) [[ $line =~ ^[0-9a-f]{40}$ ]] && [ "$line" = "$commit" ] || return 1 ;;
      *)
        IFS=$'\t' read -r label rel size sha <<<"$line" || return 1
        case "$label:$rel" in
          "legacy:$SLOT_REL_LEGACY"|"x86_64:$SLOT_REL_X86_64"|"aarch64:$SLOT_REL_AARCH64") ;;
          *) return 1 ;;
        esac
        [[ $size =~ ^[1-9][0-9]*$ ]] && [[ $sha =~ ^[0-9a-f]{64}$ ]] || return 1
        for j in "${META_RELS[@]+"${META_RELS[@]}"}"; do [ "$j" != "$rel" ] || return 1; done
        META_LABELS+=("$label") META_RELS+=("$rel") META_SIZES+=("$size") META_SHAS+=("$sha")
        ;;
    esac
  done <"$mp"
  [ "$lineno" -ge 2 ]
}

meta_records_rel() {
  local j
  for j in "${META_RELS[@]+"${META_RELS[@]}"}"; do [ "$j" = "$1" ] && return 0; done
  return 1
}

slot_record_matches() {
  local p=$1/$2
  gate_src_strict "$p" &&
    [ "$(LC_ALL=C stat -c %s -- "$p" 2>/dev/null)" = "$3" ] &&
    [ "$(gate_sha "$p" 2>/dev/null)" = "$4" ]
}

generation_slots_metadata_ok() {
  local g=$1 commit=$2 mp=$1/.controller-slots i rel
  [ -f "$mp" ] || return 0
  parse_slot_manifest "$mp" "$commit" || return 1
  for i in "${!META_RELS[@]}"; do
    slot_record_matches "$g" "${META_RELS[$i]}" "${META_SIZES[$i]}" "${META_SHAS[$i]}" || return 1
  done
  for rel in "$SLOT_REL_LEGACY" "$SLOT_REL_X86_64" "$SLOT_REL_AARCH64"; do
    path_occupied "$g/$rel" && ! meta_records_rel "$rel" && return 1
  done
  return 0
}

generation_readonly() { [ -d "$1" ] && [ "$(find "$1" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -eq 0 ]; }
generation_complete() {
  [ -f "$1/.controller" ] && [ "$(cat "$1/.controller" 2>/dev/null)" = "$2" ] &&
    generation_readonly "$1" && generation_slots_metadata_ok "$1" "$2"
}
generation_gate_ok() {
  [ -n "$2$3$4" ] || return 0
  { [ -z "$2" ] || installed_slot_matches "$1" "$SLOT_REL_LEGACY" "$2"; } &&
    { [ -z "$3" ] || installed_slot_matches "$1" "$SLOT_REL_X86_64" "$3"; } &&
    { [ -z "$4" ] || installed_slot_matches "$1" "$SLOT_REL_AARCH64" "$4"; }
}
candidate_reusable() { generation_complete "$1" "$2" && generation_gate_ok "$1" "$3" "$4" "$5"; }

generation_target() {
  local name=$1 commit=$2 gate_legacy=$3 gate_x86=$4 gate_arm=$5 gate8 base cand n=2
  gate8=$(gate_request_fingerprint "$gate_legacy" "$gate_x86" "$gate_arm") || die "cannot fingerprint the requested gate set"
  base=$dir/$name-$commit-$gate8
  if candidate_reusable "$base" "$commit" "$gate_legacy" "$gate_x86" "$gate_arm" || ! path_occupied "$base"; then
    printf '%s\n' "$base"; return
  fi
  while :; do
    cand=$base.g$n
    if candidate_reusable "$cand" "$commit" "$gate_legacy" "$gate_x86" "$gate_arm" || ! path_occupied "$cand"; then
      printf '%s\n' "$cand"; return
    fi
    n=$((n + 1))
  done
}

write_pin() {
  local base=${1##*/} pdir=$dir/.pins
  mkdir -p -- "$pdir" && printf 'pin-pid=%s\ngeneration=%s\n' "$pin_pid" "$base" >"$pdir/$base.$pin_pid"
}
clear_pins() { local m=$dir/.pins/$1.$pin_pid; path_occupied "$m" && rm -f -- "$m" || true; }
prune_pins() {
  local pdir=$dir/.pins marker name pid
  [ -d "$pdir" ] || return 0
  for marker in "$pdir"/*; do
    path_occupied "$marker" || continue
    name=${marker##*/} pid=${name##*.}
    [[ $pid =~ ^[0-9]+$ ]] || continue
    if ! kill -0 "$pid" 2>/dev/null; then
      rm -f -- "$marker"
      say "pruned stale pin $name: owner pid $pid is no longer alive"
    fi
  done
}
pin_live_for() {
  local base=$1 marker name pid
  for marker in "$dir/.pins/$base".*; do
    path_occupied "$marker" || continue
    name=${marker##*/} pid=${name#"$base."}
    [[ $pid =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null && return 0
  done
  return 1
}

mtime_ns() {
  local stamp
  if stamp=$(LC_ALL=C stat -c '%.9Y' -- "$1" 2>/dev/null) && [[ $stamp == *.* ]]; then
    printf '%s%s\n' "${stamp%%.*}" "${stamp##*.}" | cut -c1-19
  else
    LC_ALL=C stat -c '%Y' -- "$1" 2>/dev/null || printf '0\n'
  fi
}

find_surviving_generation() {
  local name=$1 commit=$2 gate_legacy=$3 gate_x86=$4 gate_arm=$5
  local current="" prev="" base entry mt best="" best_mtime=0
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  [ -L "$dir/$name.prev" ] && prev=$(readlink "$dir/$name.prev")
  if [ -n "$current" ] && candidate_reusable "$dir/$current" "$commit" "$gate_legacy" "$gate_x86" "$gate_arm"; then
    printf '%s\n' "$current"; return 0
  fi
  if [ -n "$prev" ] && [ "$prev" != "$current" ] &&
    candidate_reusable "$dir/$prev" "$commit" "$gate_legacy" "$gate_x86" "$gate_arm"; then
    printf '%s\n' "$prev"; return 0
  fi
  for entry in "$dir/$name-$commit" "$dir/$name-$commit"-*; do
    path_occupied "$entry" || continue
    base=${entry##*/}
    if [ "$base" != "$name-$commit" ] && ! [[ $base =~ ^"$name-$commit"-[0-9a-f]{8}(\.g[0-9]+)?$ ]]; then continue; fi
    candidate_reusable "$entry" "$commit" "$gate_legacy" "$gate_x86" "$gate_arm" || continue
    mt=$(mtime_ns "$entry")
    if [ "$mt" -ge "$best_mtime" ]; then best_mtime=$mt best=$base; fi
  done
  [ -z "$best" ] || printf '%s\n' "$best"
}

baseline_smoke_check() {
  local tree=$1 scenarios=$1/rsi/scenarios target=${SPAWN_CONTROLLER_SMOKE_TARGET-} bin status=0
  [ -d "$scenarios" ] && [ -n "$(ls -A -- "$scenarios" 2>/dev/null)" ] ||
    die "MissingScenariosDir: $scenarios is missing or empty; the active controller was not changed"
  [ -f "$scenarios/check-features.sh" ] || return 0
  if [ -n "$target" ]; then
    [ -f "$target/docs/feature-map/registry.json" ] ||
      die "BaselineCheckFailed: SPAWN_CONTROLLER_SMOKE_TARGET $target holds no docs/feature-map/registry.json; the active controller was not changed"
  elif [ ! -f "$tree/docs/feature-map/registry.json" ]; then
    return 0
  fi
  if [ "${SPAWN_BIN+x}" = x ]; then bin=$SPAWN_BIN; else bin=$(command -v spawn || true); fi
  (
    if [ -z "$target" ]; then
      target=$(mktemp -d) || exit 1
      trap 'remove_tree "$target"' EXIT
      tar -C "$tree" --anchored --mode=u+w \
        --exclude=./.controller --exclude=./.controller-slots --exclude=./.deps \
        --exclude="./$SLOT_REL_LEGACY" --exclude="./$SLOT_REL_X86_64" --exclude="./$SLOT_REL_AARCH64" \
        --exclude=./web/node_modules -cf - . | tar -C "$target" -xf - || exit 1
    fi
    cd "$target" && SPAWN_BIN=$bin SPAWN_GATE_SCENARIOS=$scenarios sh "$scenarios/check-features.sh"
  ) >&2 || status=$?
  [ "$status" -eq 0 ] || die "BaselineCheckFailed: $scenarios/check-features.sh exited $status; the active controller was not changed"
  say "baseline smoke passed: $scenarios/check-features.sh"
}

check_gate_src() { # <path> <label> <hint>
  [ -z "$1" ] || gate_src_strict "$1" ||
    die "$2 $1 is not a regular executable file (it must be a regular, non-symlink, executable file; $3)"
}
finalize_gate_slot() { # <stage> <rel> <src>
  say "installed $2 from $3"
  chmod a-w -- "$1/$2" || die "failed to lock staged gate slot $2 read-only before verification"
  staged_gate_slot_verified "$1" "$2" "$3" ||
    die "early gate verification failed for $2 before writing staging markers; no generation was published and the active controller was not changed"
}

build() {
  local name=$1 git_dir=$2 commit=$3 modules=${4-} gate_bin=${5-}
  local gate_x86=${OPT_GATE_X86_64-} gate_arm=${OPT_GATE_AARCH64-}
  check_gate_src "$gate_bin" "gate binary" "fetch it with scripts/rsi/gate-fetch.sh spawn-gate and pass its path as the fifth argument"
  check_gate_src "$gate_x86" "--gate-linux-x86_64 path" "fetched with scripts/rsi/gate-fetch.sh --platform linux-x86_64 spawn-gate"
  check_gate_src "$gate_arm" "--gate-linux-aarch64 path" "fetched with scripts/rsi/gate-fetch.sh --platform linux-aarch64 spawn-gate"
  valid_name "$name"
  commit=$(git --git-dir="$git_dir" rev-parse --verify --quiet "$commit^{commit}") || die "no commit $3 in $git_dir"
  local final=$dir/$name-$commit target="" reused
  lock "$name"
  reused=$(find_surviving_generation "$name" "$commit" "$gate_bin" "$gate_x86" "$gate_arm")
  if [ -n "$reused" ]; then
    if [ -z "$gate_x86$gate_arm" ]; then
      if [ "$reused" = "$name-$commit" ] && [ -z "$gate_bin" ]; then say "$name-$commit is already built"
      else say "$reused is already built with the supplied bin/spawn-gate"
      fi
    else
      say "$reused is already built with the supplied gate set (bin/spawn-gate${gate_bin:+ legacy}${gate_x86:+ linux-x86_64}${gate_arm:+ linux-aarch64})"
    fi
    write_pin "$dir/$reused" || die "failed to write the build pin for $reused"
    printf '%s\n' "$dir/$reused"
    return
  fi
  if [ -f "$final/.controller" ] && [ "$(cat "$final/.controller")" = "$commit" ]; then
    [ -n "$gate_bin$gate_x86$gate_arm" ] ||
      die "$final has the commit's .controller but no read-only root to reuse: look at it and remove or repair it"
    target=$(generation_target "$name" "$commit" "$gate_bin" "$gate_x86" "$gate_arm")
    if [ -f "$target/.controller" ] && generation_gate_ok "$target" "$gate_bin" "$gate_x86" "$gate_arm" && generation_readonly "$target"; then
      if [ -z "$gate_x86$gate_arm" ]; then say "$(basename "$target") is already built with the supplied bin/spawn-gate"
      else say "$(basename "$target") is already built with the supplied gate set"
      fi
      write_pin "$target" || die "failed to write the build pin for $target"
      printf '%s\n' "$target"
      return
    fi
    if [ -z "$gate_x86$gate_arm" ]; then
      say "$name-$commit exists but its bin/spawn-gate is missing, not a regular non-symlink executable, \
differs from the supplied gate, or its root is writable: publishing fresh generation $(basename "$target") while keeping $name-$commit intact"
    else
      say "$name-$commit exists but its installed gate set does not satisfy the request (a requested platform \
slot is missing, non-strict or differs, or its root is writable): publishing fresh generation $(basename "$target") while keeping $name-$commit intact"
    fi
  else
    ! path_occupied "$final" || die "$final exists but is not a complete controller (no .controller naming $commit): look at it and remove it"
    target=$final
  fi
  local sha
  sha=$(deps_sha "$git_dir" "$commit")
  if [ -n "$sha" ] && { [ ! -f "$deps/$name/$sha/.deps" ] || [ "$(cat "$deps/$name/$sha/.deps")" != "$sha" ]; }; then
    die "$commit has a pnpm-lock.yaml at its root, and no deps tree $deps/$name/$sha: deploy/controller.sh deps $name $git_dir $commit"
  fi
  if [ -n "$modules" ]; then
    modules=$(readlink -f "$modules") && [ -d "$modules" ] || die "no node_modules directory $4"
    if [ -f "$modules/.pnpm/lock.yaml" ] &&
      ! git --git-dir="$git_dir" show "$commit:web/pnpm-lock.yaml" 2>/dev/null | cmp -s - "$modules/.pnpm/lock.yaml"; then
      die "$modules was installed from another lockfile than $commit's web/pnpm-lock.yaml: run pnpm install --frozen-lockfile there first"
    fi
  fi
  local tmp archived_slot archived_marker
  tmp=$(mktemp -d "$dir/.$name-$commit.tmp.XXXXXX")
  # shellcheck disable=SC2064
  trap "remove_tree '$tmp'" EXIT
  git --git-dir="$git_dir" archive "$commit" | tar -x -C "$tmp" ||
    die "failed to extract commit $commit from $git_dir into staging $tmp (git archive | tar)"
  if [ -L "$tmp/bin" ]; then
    die "commit $commit supplies bin as a symbolic link -> $(readlink "$tmp/bin" 2>/dev/null || echo '?'); refusing to install gate slots through a staging symlink"
  fi
  if [ -e "$tmp/bin" ] && [ ! -d "$tmp/bin" ]; then
    die "commit $commit supplies bin as a non-directory ($(LC_ALL=C stat -c '%F' -- "$tmp/bin" 2>/dev/null || echo unknown)); refusing to install gate slots there"
  fi
  for archived_slot in "$SLOT_REL_LEGACY" "$SLOT_REL_X86_64" "$SLOT_REL_AARCH64"; do
    ! path_occupied "$tmp/$archived_slot" ||
      die "commit $commit already supplies $archived_slot in the archive; generated gate slots must be installed from the validated gate sources, never taken from the archived tree"
  done
  for archived_marker in .controller .deps .controller-slots; do
    ! path_occupied "$tmp/$archived_marker" ||
      die "commit $commit already supplies $archived_marker in the archive; the build writes its own staging markers and an archive-supplied marker could redirect writes outside staging"
  done
  if [ -n "$modules" ]; then
    [ -d "$tmp/web" ] || die "$commit has no web/ for $modules"
    [ ! -e "$tmp/web/node_modules" ] || die "$commit tracks web/node_modules"
    copy_modules "$modules" "$tmp/web/node_modules" || die "failed to copy node_modules into staging $tmp/web/node_modules"
  fi
  if [ -n "$gate_bin$gate_x86$gate_arm" ]; then
    mkdir -p -- "$tmp/bin" || die "cannot create staging bin directory $tmp/bin"
    if [ -n "$gate_bin" ]; then
      install -T -m 0755 -- "$gate_bin" "$tmp/bin/spawn-gate" || die "failed to install legacy gate slot $SLOT_REL_LEGACY from $gate_bin"
      finalize_gate_slot "$tmp" "$SLOT_REL_LEGACY" "$gate_bin"
    fi
    if [ -n "$gate_x86" ]; then
      install -T -m 0755 -- "$gate_x86" "$tmp/bin/spawn-gate-linux-x86_64" || die "failed to install x86_64 named gate slot $SLOT_REL_X86_64 from $gate_x86"
      finalize_gate_slot "$tmp" "$SLOT_REL_X86_64" "$gate_x86"
    fi
    if [ -n "$gate_arm" ]; then
      install -T -m 0755 -- "$gate_arm" "$tmp/bin/spawn-gate-linux-aarch64" || die "failed to install aarch64 named gate slot $SLOT_REL_AARCH64 from $gate_arm"
      finalize_gate_slot "$tmp" "$SLOT_REL_AARCH64" "$gate_arm"
    fi
  fi
  printf '%s\n' "$commit" >"$tmp/.controller" || die "failed to write $tmp/.controller"
  [ -z "$sha" ] || printf '%s\n' "$sha" >"$tmp/.deps" || die "failed to write $tmp/.deps"
  write_slot_manifest "$tmp" "$commit" "$gate_bin" "$gate_x86" "$gate_arm" ||
    die "failed to write the .controller-slots build record in $tmp"
  set_mode "$tmp" a-w || die "failed to lock staging tree $tmp read-only"
  baseline_smoke_check "$tmp"
  mv -T -- "$tmp" "$target" || die "failed to publish $target from staging $tmp; the active controller was not changed"
  trap - EXIT
  write_pin "$target" || die "failed to write the build pin for $target"
  if [ "$target" = "$final" ]; then say "built $name-$commit"; else say "built generation $(basename "$target") for $name-$commit"; fi
  printf '%s\n' "$target"
}

activate() {
  local name=$1 built=$2 target current="" sha=''
  valid_name "$name"
  case "$built" in /*) target=${built##*/} ;; *) target=$built ;; esac
  case "$target" in "$name-"*) ;; *) die "activate target '$built' is not a generation of controller $name" ;; esac
  lock "$name"
  [ -f "$dir/$target/.controller" ] && [ -n "$(cat "$dir/$target/.controller")" ] ||
    die "$dir/$target is not a built controller generation (no .controller): deploy/controller.sh build first"
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  if [ -e "$dir/$name" ] && [ ! -L "$dir/$name" ]; then die "$dir/$name exists and is not a symlink"; fi
  if [ "$current" = "$target" ]; then
    say "$name is already $target"
  else
    [ "${3-}" = rollback ] || baseline_smoke_check "$dir/$target"
    if [ -n "$current" ]; then
      ln -sfn "$current" "$dir/.$name.prev.new"
      mv -T "$dir/.$name.prev.new" "$dir/$name.prev"
    fi
    ln -sfn "$target" "$dir/.$name.new"
    mv -T "$dir/.$name.new" "$dir/$name"
    say "$name -> $target${current:+ (was $current)}"
  fi
  clear_pins "$target"
  cleanup "$name"
  [ -f "$dir/$target/.deps" ] && sha=$(cat "$dir/$target/.deps")
  deps_point "$name" "$sha"
  deps_prune "$name"
}

switch() {
  local name=$1 commit=$2 target="" prev_base cur_base primary=$1-$2
  valid_name "$name"
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || die "switch takes a full commit id, not $commit"
  lock "$name"
  if generation_complete "$dir/$primary" "$commit"; then target=$primary
  elif [ -L "$dir/$name.prev" ] && prev_base=$(readlink "$dir/$name.prev") && generation_complete "$dir/$prev_base" "$commit"; then target=$prev_base
  elif [ -L "$dir/$name" ] && cur_base=$(readlink "$dir/$name") && generation_complete "$dir/$cur_base" "$commit"; then target=$cur_base
  else target=$(find_surviving_generation "$name" "$commit" "" "" "")
  fi
  [ -n "$target" ] || die "no built generation of $name for commit $commit (build it with deploy/controller.sh build $name <git-dir> $commit)"
  activate "$name" "$target" rollback
}

cleanup() {
  local name=$1 keep_current="" keep_prev="" entry base
  [ -L "$dir/$name" ] && keep_current=$(readlink "$dir/$name") || true
  [ -L "$dir/$name.prev" ] && keep_prev=$(readlink "$dir/$name.prev") || true
  prune_pins
  for entry in "$dir/$name"-* "$dir/.$name"-*.tmp.*; do
    [ -e "$entry" ] || continue
    base=${entry##*/}
    case $base in
      "$name-"[0-9a-f]*) [[ ${base#"$name-"} =~ ^[0-9a-f]{40}(-[0-9a-f]{8}(\.g[0-9]+)?)?$ ]] || continue ;;
      ".$name-"*.tmp.*) ;;
      *) continue ;;
    esac
    [ "$base" = "$keep_current" ] || [ "$base" = "$keep_prev" ] && continue
    if pin_live_for "$base"; then say "kept $base: a build->activate pin names a live deployment pid"; continue; fi
    if in_use "$entry"; then say "kept $base: a process still uses it"; continue; fi
    if judged "$entry"; then say "kept $base: $judged_why"; continue; fi
    remove_tree "$entry"
    say "removed $base"
  done
}

list_generations() {
  local name=$1 current="" prev="" entry base commit gate role found=0 sum_x86 sum_arm
  valid_name "$name"
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  [ -L "$dir/$name.prev" ] && prev=$(readlink "$dir/$name.prev")
  for entry in "$dir/$name"-*; do
    path_occupied "$entry" || continue
    base=${entry##*/}
    [[ ${base#"$name-"} =~ ^[0-9a-f]{40}(-[0-9a-f]{8}(\.g[0-9]+)?)?$ ]] || continue
    found=1
    if [ -f "$entry/.controller" ]; then commit=$(cat "$entry/.controller")
    else commit=${base#"$name-"}; commit=${commit:0:40}
    fi
    role=generation
    [ "$base" = "$current" ] && role=current
    [ "$base" = "$prev" ] && role="$role,prev"
    gate=$(gate_slot_summary "$entry" "$SLOT_REL_LEGACY")
    sum_x86=$(gate_slot_summary "$entry" "$SLOT_REL_X86_64")
    sum_arm=$(gate_slot_summary "$entry" "$SLOT_REL_AARCH64")
    printf '%s\t%s\tcommit=%s\tgate=%s;x86_64=%s;aarch64=%s\n' "$role" "$base" "$commit" "$gate" "$sum_x86" "$sum_arm"
  done
  [ "$found" = 1 ] || say "no generations for $name under $dir"
}

verify() {
  local name=$1 target commit line installed want arch gen rel size sha have i
  valid_name "$name"
  [ -L "$dir/$name" ] || die "$dir/$name is not a symlink: no active controller for $name"
  target=$(readlink "$dir/$name") gen=$dir/$target
  [ -f "$gen/.controller" ] || die "active generation $target has no .controller"
  commit=$(cat "$gen/.controller")
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || die "active generation $target has a bad .controller: $commit"
  line="verify $name -> $target commit=$commit"
  if [ -f "$gen/.controller-slots" ]; then
    parse_slot_manifest "$gen/.controller-slots" "$commit" ||
      die "active generation $target has an invalid or inconsistent .controller-slots record"
    for i in "${!META_RELS[@]}"; do
      rel=${META_RELS[$i]} size=${META_SIZES[$i]} sha=${META_SHAS[$i]} installed=$gen/$rel
      gate_src_strict "$installed" || die "active generation $target: $rel is not a regular non-symlink executable"
      have=$(LC_ALL=C stat -c %s -- "$installed" 2>/dev/null) || die "cannot stat $installed"
      [ "$have" = "$size" ] || die "active generation $target: $rel size $have does not match the build-time record $size"
      want=$(gate_sha "$installed") || die "cannot hash $installed"
      [ "$want" = "$sha" ] || die "active generation $target: $rel SHA-256 does not match the build-time .controller-slots record (tampered or incomplete)"
      case "$rel" in
        "$SLOT_REL_LEGACY") line="$line gate-sha256=$sha" ;;
        "$SLOT_REL_X86_64") line="$line gate-linux-x86_64-sha256=$sha" ;;
        "$SLOT_REL_AARCH64") line="$line gate-linux-aarch64-sha256=$sha" ;;
      esac
    done
    for rel in "$SLOT_REL_LEGACY" "$SLOT_REL_X86_64" "$SLOT_REL_AARCH64"; do
      if path_occupied "$gen/$rel" && ! meta_records_rel "$rel"; then
        die "active generation $target: $rel is installed but absent from the build-time .controller-slots record"
      fi
    done
    [ "${#META_RELS[@]}" -eq 0 ] && line="$line (no bin/spawn-gate: 4-arg build form)"
    printf '%s\n' "$line"
    return 0
  fi
  for rel in "$SLOT_REL_LEGACY" "$SLOT_REL_X86_64" "$SLOT_REL_AARCH64"; do
    installed=$gen/$rel
    if path_occupied "$installed"; then
      gate_src_strict "$installed" || die "active generation $target: $rel is not a regular non-symlink executable"
      want=$(gate_sha "$installed") || die "cannot hash $installed"
      case "$rel" in
        "$SLOT_REL_LEGACY") line="$line gate-sha256=$want" ;;
        "$SLOT_REL_X86_64") line="$line gate-linux-x86_64-sha256=$want" ;;
        "$SLOT_REL_AARCH64") line="$line gate-linux-aarch64-sha256=$want" ;;
      esac
    elif [ "$rel" = "$SLOT_REL_LEGACY" ]; then
      line="$line (no bin/spawn-gate: 4-arg build form)"
    fi
  done
  printf '%s\n' "$line"
}

[ $# -ge 1 ] || usage
verb=$1
shift
case $verb in
  build) parse_build_args "$@"; [ "${#BUILD_POS[@]}" -ge 3 ] && [ "${#BUILD_POS[@]}" -le 5 ] || usage; build "${BUILD_POS[@]}" ;;
  activate) [ $# -eq 2 ] || usage; activate "$@" ;;
  switch) [ $# -eq 2 ] || usage; switch "$@" ;;
  update)
    parse_build_args "$@"
    [ "${#BUILD_POS[@]}" -ge 3 ] && [ "${#BUILD_POS[@]}" -le 5 ] || usage
    sha=$(deps_sha "${BUILD_POS[1]}" "${BUILD_POS[2]}")
    if [ -n "$sha" ] && [ ! -f "$deps/${BUILD_POS[0]}/$sha/.deps" ]; then
      deps "${BUILD_POS[0]}" "${BUILD_POS[1]}" "${BUILD_POS[2]}" >/dev/null
    fi
    built=$(build "${BUILD_POS[@]}") || die "controller update: build failed for ${BUILD_POS[0]} at ${BUILD_POS[2]}; the active controller was not changed"
    [ -n "$built" ] || die "controller update: build printed no generation path for ${BUILD_POS[0]}; the active controller was not changed"
    activate "${BUILD_POS[0]}" "$built"
    ;;
  list) [ $# -eq 1 ] || usage; list_generations "$1" ;;
  verify) [ $# -eq 1 ] || usage; verify "$1" ;;
  gc) [ $# -eq 1 ] || usage; valid_name "$1"; lock "$1"; cleanup "$1" ;;
  deps) [ $# -eq 3 ] || usage; deps "$@" ;;
  deps-prune) [ $# -eq 1 ] || usage; valid_name "$1"; lock "$1"; deps_prune "$1" ;;
  path) [ $# -eq 1 ] || usage; valid_name "$1"; printf '%s\n' "$dir/$1" ;;
  *) usage ;;
esac
