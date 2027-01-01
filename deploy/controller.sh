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
SLOT_RELS=("$SLOT_REL_LEGACY" "$SLOT_REL_X86_64" "$SLOT_REL_AARCH64")

usage() {
  die "usage: deploy/controller.sh build|update <name> <git-dir> <commit> [<web-node-modules>] [<gate-bin>] [--gate-linux-x86_64 <path>] [--gate-linux-aarch64 <path>] | activate <name> <dir> [rollback|checked] | switch <name> <commit> | list|verify|gc|deps-prune|path <name> | deps <name> <git-dir> <commit>"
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

valid_name() { [[ $1 =~ ^[a-z][a-z0-9-]*$ ]] || die "invalid controller name: $1"; }
locked=''
lock() {
  [ "$locked" = "$1" ] && return 0
  mkdir -p "$dir"; exec 8>>"$dir/.$1.lock"
  flock -w 600 8 || die "another build or switch of $1 holds $dir/.$1.lock"
  locked=$1
}

set_mode() { find "$1" -path "$1/web/node_modules" -prune -o \( -type d -o -type f \) -exec chmod "$2" {} +; }
set_mode_all() { find "$1" \( -type d -o -type f \) -exec chmod "$2" {} +; }
remove_tree() {
  [ -e "$1" ] || [ -L "$1" ] || return 0
  set_mode "$1" u+w 2>/dev/null || true; set_mode_all "$1" u+w 2>/dev/null || true
  python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$1"
}

in_use() {
  local hit physical
  if ! physical=$(readlink -f "$1" 2>/dev/null) || [ -z "$physical" ] ||
    [ "$(readlink "/proc/$BASHPID/cwd" 2>/dev/null)" != "$(pwd -P)" ]; then
    say "cannot tell whether a process uses $1 (/proc or path unresolved)"; return 0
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
      judged_why="$file unreadable"; return 0
    fi
    while read -r what path; do
      case $path in "$physical"/* | "$1"/* | "$physical" | "$1")
        judged_why="judging $(basename "$(dirname "$file")") runs its $what from it"; return 0 ;;
      esac
    done <<<"$named"
  done
  return 1
}

copy_modules() {
  if cp -a --reflink=always "$1" "$2" 2>/dev/null; then say "web/node_modules: reflinked from $1"; return; fi
  remove_tree "$2"
  if cp -a "$1" "$2"; then
    say "warning: web/node_modules is a full copy of $1 ($(du -sh "$2" | cut -f1)): filesystem makes no reflinks"; return
  fi
  remove_tree "$2"; die "web/node_modules copy from $1 failed"
}

deps_sha() {
  git --git-dir="$1" cat-file -e "$2:pnpm-lock.yaml" 2>/dev/null || return 0
  git --git-dir="$1" show "$2:pnpm-lock.yaml" | sha256sum | cut -d' ' -f1
}

deps() {
  local name=$1 git_dir=$2 commit=$3 sha root final pnpm=${SPAWN_PNPM:-pnpm} tmp
  valid_name "$name"
  commit=$(git --git-dir="$git_dir" rev-parse --verify --quiet "$commit^{commit}") || die "no commit $3 in $git_dir"
  sha=$(deps_sha "$git_dir" "$commit"); [ -n "$sha" ] || die "$commit has no root pnpm-lock.yaml"
  root=$deps/$name final=$root/$sha
  lock "$name"
  if [ -f "$final/.deps" ] && [ "$(cat "$final/.deps")" = "$sha" ]; then
    say "deps $name-$sha is already installed"; printf '%s\n' "$final"; return
  fi
  [ ! -e "$final" ] || die "$final exists but is incomplete (no .deps naming $sha)"
  command -v "$pnpm" >/dev/null 2>&1 || die "$pnpm is not on PATH"
  mkdir -p "$root"; tmp=$(mktemp -d "$root/.$sha.tmp.XXXXXX")
  # shellcheck disable=SC2064
  trap "remove_tree '$tmp'" EXIT
  git --git-dir="$git_dir" archive "$commit" | tar -x -C "$tmp"
  SPAWN_PNPM=$pnpm sh "$tree/scripts/web-install.sh" "$tmp" --prefer-offline --strict=supply || die "pnpm install failed in $tmp"
  [ -f "$tmp/node_modules/.pnpm/lock.yaml" ] || die "$tmp has no node_modules/.pnpm/lock.yaml after pnpm install"
  find "$tmp" -type f -links +1 -print -quit | grep -q . && die "$tmp has hardlinked files outside it"
  printf '%s\n' "$sha" >"$tmp/.deps"
  set_mode_all "$tmp" a-w; chmod u+w "$tmp"; mv -T "$tmp" "$final"; chmod a-w "$final"
  trap - EXIT; say "installed deps $name-$sha"; printf '%s\n' "$final"
}

deps_point() { [ -n "$2" ] && [ -d "$deps/$1/$2" ] || return 0; ln -sfn "$2" "$deps/$1/.current.new"; mv -T "$deps/$1/.current.new" "$deps/$1/current"; }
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
    [ -d "$entry" ] || continue; base=${entry##*/}
    [[ $base =~ ^[0-9a-f]{64}$ ]] || continue
    [ "$base" = "$keep_current" ] || [ "$base" = "$keep_prev" ] && continue
    deps_linked "$entry" && { say "kept deps/$name/$base: workspace links to it"; continue; }
    in_use "$entry" && { say "kept deps/$name/$base: in use"; continue; }
    remove_tree "$entry"; say "removed deps/$name/$base"
  done
}

gate_sha() { sha256sum -- "$1" | awk '{print $1}'; }
gate_src_strict() { [ -n "$1" ] && [ ! -L "$1" ] && [ -f "$1" ] && [ -x "$1" ]; }
path_occupied() { [ -e "$1" ] || [ -L "$1" ]; }
installed_slot_matches() {
  local want have
  gate_src_strict "$1/$2" || return 1
  want=$(gate_sha "$3") && have=$(gate_sha "$1/$2") && [ -n "$want" ] && [ "$want" = "$have" ]
}

staged_gate_slot_verified() {
  local p=$1/$2 m
  if [ -L "$p" ] || [ ! -f "$p" ] || [ ! -x "$p" ]; then say "build: staged gate slot $2 not regular executable"; return 1; fi
  m=$(LC_ALL=C stat -c '%a' -- "$p" 2>/dev/null) || { say "build: cannot stat staged gate slot $2"; return 1; }
  [[ $m =~ ^[0-7]{3,4}$ ]] && [ $((8#$m & 0222)) -eq 0 ] && [ $((8#$m & 0111)) -ne 0 ] ||
    { say "build: staged gate slot $2 bad mode $m"; return 1; }
  installed_slot_matches "$1" "$2" "$3" || { say "build: staged gate slot $2 SHA-256 mismatch with $3"; return 1; }
}

slot_manifest_record() {
  local size sha
  size=$(LC_ALL=C stat -c %s -- "$3" 2>/dev/null) && sha=$(gate_sha "$3") || return 1
  printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$size" "$sha"
}
gate_descriptor_slot() { [ -z "$3" ] && printf '%s\t%s\tabsent\n' "$1" "$2" || slot_manifest_record "$1" "$2" "$3"; }

gate_request_fingerprint() {
  local legacy=$1 x86=$2 arm=$3
  if [ -z "$x86$arm" ]; then gate_sha "$legacy" | awk '{ print substr($1,1,8) }'; return 0; fi
  {
    printf 'spawn-controller-gate-set-v1\n'
    gate_descriptor_slot legacy "$SLOT_REL_LEGACY" "$legacy"
    gate_descriptor_slot x86_64 "$SLOT_REL_X86_64" "$x86"
    gate_descriptor_slot aarch64 "$SLOT_REL_AARCH64" "$arm"
  } | sha256sum | awk '{ print substr($1,1,8) }'
}

gate_slot_summary() {
  local p=$1/$2 sha
  path_occupied "$p" || { printf '%s\n' '-'; return 0; }
  gate_src_strict "$p" || { printf 'symlink\n'; return 0; }
  sha=$(gate_sha "$p" 2>/dev/null) || { printf 'unreadable\n'; return 0; }
  printf '%s\n' "${sha:0:16}"
}

write_slot_manifest() {
  local stage=$1 commit=$2
  {
    printf '%s\n%s\n' "$SLOT_MANIFEST_HEADER" "$commit"
    [ -z "$3" ] || slot_manifest_record legacy "$SLOT_REL_LEGACY" "$stage/$SLOT_REL_LEGACY"
    [ -z "$4" ] || slot_manifest_record x86_64 "$SLOT_REL_X86_64" "$stage/$SLOT_REL_X86_64"
    [ -z "$5" ] || slot_manifest_record aarch64 "$SLOT_REL_AARCH64" "$stage/$SLOT_REL_AARCH64"
  } >"$stage/.controller-slots"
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
        case "$label:$rel" in "legacy:$SLOT_REL_LEGACY"|"x86_64:$SLOT_REL_X86_64"|"aarch64:$SLOT_REL_AARCH64") ;; *) return 1 ;; esac
        [[ $size =~ ^[1-9][0-9]*$ ]] && [[ $sha =~ ^[0-9a-f]{64}$ ]] || return 1
        for j in "${META_RELS[@]+"${META_RELS[@]}"}"; do [ "$j" != "$rel" ] || return 1; done
        META_LABELS+=("$label") META_RELS+=("$rel") META_SIZES+=("$size") META_SHAS+=("$sha") ;;
    esac
  done <"$mp"
  [ "$lineno" -ge 2 ]
}

meta_records_rel() { local j; for j in "${META_RELS[@]+"${META_RELS[@]}"}"; do [ "$j" = "$1" ] && return 0; done; return 1; }
slot_record_matches() {
  local p=$1/$2
  gate_src_strict "$p" && [ "$(LC_ALL=C stat -c %s -- "$p" 2>/dev/null)" = "$3" ] && [ "$(gate_sha "$p" 2>/dev/null)" = "$4" ]
}
generation_slots_metadata_ok() {
  local g=$1 commit=$2 mp=$1/.controller-slots i rel
  [ -f "$mp" ] || return 0
  parse_slot_manifest "$mp" "$commit" || return 1
  for i in "${!META_RELS[@]}"; do slot_record_matches "$g" "${META_RELS[$i]}" "${META_SIZES[$i]}" "${META_SHAS[$i]}" || return 1; done
  for rel in "${SLOT_RELS[@]}"; do path_occupied "$g/$rel" && ! meta_records_rel "$rel" && return 1; done
  return 0
}
generation_readonly() { [ -d "$1" ] && [ "$(find "$1" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -eq 0 ]; }
generation_complete() { [ -f "$1/.controller" ] && [ "$(cat "$1/.controller" 2>/dev/null)" = "$2" ] && generation_readonly "$1" && generation_slots_metadata_ok "$1" "$2"; }
generation_gate_ok() {
  [ -n "$2$3$4" ] || return 0
  { [ -z "$2" ] || installed_slot_matches "$1" "$SLOT_REL_LEGACY" "$2"; } &&
    { [ -z "$3" ] || installed_slot_matches "$1" "$SLOT_REL_X86_64" "$3"; } &&
    { [ -z "$4" ] || installed_slot_matches "$1" "$SLOT_REL_AARCH64" "$4"; }
}
candidate_reusable() { generation_complete "$1" "$2" && generation_gate_ok "$1" "$3" "$4" "$5"; }

generation_target() {
  local name=$1 commit=$2 g1=$3 g2=$4 g3=$5 gate8 base cand n=2
  gate8=$(gate_request_fingerprint "$g1" "$g2" "$g3") || die "cannot fingerprint gate set"
  base=$dir/$name-$commit-$gate8
  if candidate_reusable "$base" "$commit" "$g1" "$g2" "$g3" || ! path_occupied "$base"; then printf '%s\n' "$base"; return; fi
  while :; do
    cand=$base.g$n
    if candidate_reusable "$cand" "$commit" "$g1" "$g2" "$g3" || ! path_occupied "$cand"; then printf '%s\n' "$cand"; return; fi
    n=$((n + 1))
  done
}

write_pin() { local b=${1##*/}; mkdir -p -- "$dir/.pins" && printf 'pin-pid=%s\ngeneration=%s\n' "$pin_pid" "$b" >"$dir/.pins/$b.$pin_pid"; }
clear_pins() { local m=$dir/.pins/$1.$pin_pid; path_occupied "$m" && rm -f -- "$m" || true; }
prune_pins() {
  local marker name pid
  [ -d "$dir/.pins" ] || return 0
  for marker in "$dir/.pins"/*; do
    path_occupied "$marker" || continue; name=${marker##*/} pid=${name##*.}
    [[ $pid =~ ^[0-9]+$ ]] && ! kill -0 "$pid" 2>/dev/null && { rm -f -- "$marker"; say "pruned stale pin $name"; } || true
  done
}
pin_live_for() {
  local base=$1 marker name pid
  for marker in "$dir/.pins/$base".*; do
    path_occupied "$marker" || continue; name=${marker##*/} pid=${name#"$base."}
    [[ $pid =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null && return 0
  done
  return 1
}
mtime_ns() {
  local stamp
  if stamp=$(LC_ALL=C stat -c '%.9Y' -- "$1" 2>/dev/null) && [[ $stamp == *.* ]]; then
    printf '%s%s\n' "${stamp%%.*}" "${stamp##*.}" | cut -c1-19
  else LC_ALL=C stat -c '%Y' -- "$1" 2>/dev/null || printf '0\n'; fi
}

find_surviving_generation() {
  local name=$1 commit=$2 g1=$3 g2=$4 g3=$5 current="" prev="" base entry mt best="" best_mtime=0
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  [ -L "$dir/$name.prev" ] && prev=$(readlink "$dir/$name.prev")
  for base in "$current" "$prev"; do
    [ -n "$base" ] && candidate_reusable "$dir/$base" "$commit" "$g1" "$g2" "$g3" && { printf '%s\n' "$base"; return 0; }
  done
  for entry in "$dir/$name-$commit" "$dir/$name-$commit"-*; do
    path_occupied "$entry" || continue; base=${entry##*/}
    [ "$base" = "$name-$commit" ] || [[ $base =~ ^"$name-$commit"-[0-9a-f]{8}(\.g[0-9]+)?$ ]] || continue
    candidate_reusable "$entry" "$commit" "$g1" "$g2" "$g3" || continue
    mt=$(mtime_ns "$entry"); [ "$mt" -ge "$best_mtime" ] && best_mtime=$mt best=$base
  done
  [ -z "$best" ] || printf '%s\n' "$best"
}

baseline_smoke_check() {
  local ctree=$1 scenarios=$1/rsi/scenarios target=${SPAWN_CONTROLLER_SMOKE_TARGET-} bin status=0
  [ -d "$scenarios" ] && [ -n "$(ls -A -- "$scenarios" 2>/dev/null)" ] ||
    die "MissingScenariosDir: $scenarios is missing or empty; active controller unchanged"
  [ -f "$scenarios/check-features.sh" ] || return 0
  if [ -n "$target" ]; then
    [ -f "$target/docs/feature-map/registry.json" ] || die "BaselineCheckFailed: SPAWN_CONTROLLER_SMOKE_TARGET $target holds no registry.json"
  elif [ ! -f "$ctree/docs/feature-map/registry.json" ]; then return 0; fi
  if [ "${SPAWN_BIN+x}" = x ]; then
    bin=$SPAWN_BIN
  else
    bin=$(command -v spawn 2>/dev/null || true)
    [ -n "$bin" ] || [ ! -x "$live/bin/spawn" ] || bin=$live/bin/spawn
  fi
  (
    if [ -z "$target" ]; then
      target=$(mktemp -d) || exit 1; trap 'remove_tree "$target"' EXIT
      tar -C "$ctree" --anchored --mode=u+w --exclude=./.controller --exclude=./.controller-slots --exclude=./.deps \
        --exclude="./$SLOT_REL_LEGACY" --exclude="./$SLOT_REL_X86_64" --exclude="./$SLOT_REL_AARCH64" \
        --exclude=./web/node_modules -cf - . | tar -C "$target" -xf - || exit 1
    fi
    cd "$target" && env -i "PATH=${PATH:-/usr/local/bin:/usr/bin:/bin}" "HOME=${HOME:-/}" "TMPDIR=${TMPDIR:-/tmp}" \
      SPAWN_BIN="$bin" SPAWN_GATE_SCENARIOS="$scenarios" sh "$scenarios/check-features.sh"
  ) >&2 || status=$?
  [ "$status" -eq 0 ] || die "BaselineCheckFailed: $scenarios/check-features.sh exited $status; active controller unchanged"
  say "baseline smoke passed: $scenarios/check-features.sh"
}

check_gate_src() { [ -z "$1" ] || gate_src_strict "$1" || die "$2 $1 is not a regular non-symlink executable"; }
finalize_gate_slot() {
  say "installed $2 from $3"
  chmod a-w -- "$1/$2" || die "failed to lock staged gate slot $2 read-only"
  staged_gate_slot_verified "$1" "$2" "$3" || die "early gate verification failed for $2; active controller unchanged"
}

overlay_default_gate_harness() {
  local name=$1 tmp=$2 harness helper
  [ "$name" != spawn ] && [ -d "$tmp/rsi/scenarios" ] &&
    [ ! -e "$tmp/scripts/rsi/gate.sh" ] && [ ! -L "$tmp/scripts/rsi/gate.sh" ] || return 0
  if [ -L "$dir/spawn" ] && [ -d "$dir/spawn/scripts/rsi" ]; then
    harness=$dir/spawn
  elif [ -d "$tree/scripts/rsi" ]; then
    harness=$tree
  else
    return 0
  fi
  [ -f "$harness/scripts/rsi/gate.sh" ] || return 0
  if [ -L "$tmp/scripts" ] || [ -L "$tmp/scripts/rsi" ]; then
    die "refusing gate harness overlay through symlinked scripts"
  fi
  mkdir -p -- "$tmp/scripts/rsi" || die "cannot create $tmp/scripts/rsi"
  tar -C "$harness/scripts/rsi" --exclude=./scenarios --exclude=scenarios -cf - . |
    tar -C "$tmp/scripts/rsi" -xf - || die "failed to overlay default scripts/rsi"
  chmod -R u+w "$tmp/scripts/rsi" || die "failed to unlock staged scripts/rsi"
  for helper in disk.sh stage.sh pg-url.sh; do
    if [ -f "$harness/scripts/$helper" ] && [ ! -e "$tmp/scripts/$helper" ] && [ ! -L "$tmp/scripts/$helper" ]; then
      cp -p -- "$harness/scripts/$helper" "$tmp/scripts/$helper" || die "failed to overlay scripts/$helper"
      chmod u+w -- "$tmp/scripts/$helper" || die "failed to unlock staged scripts/$helper"
    fi
  done
  if [ -d "$harness/deploy/gate" ] && [ ! -e "$tmp/deploy/gate" ] && [ ! -L "$tmp/deploy/gate" ]; then
    [ ! -L "$tmp/deploy" ] || die "refusing gate harness overlay through symlinked deploy"
    mkdir -p -- "$tmp/deploy" || die "cannot create $tmp/deploy"
    tar -C "$harness/deploy" -cf - gate | tar -C "$tmp/deploy" -xf - || die "failed to overlay deploy/gate"
    chmod -R u+w "$tmp/deploy/gate" || die "failed to unlock staged deploy/gate"
  fi
  if [ -f "$harness/deploy/gate-env.sh" ] && [ ! -e "$tmp/deploy/gate-env.sh" ] && [ ! -L "$tmp/deploy/gate-env.sh" ]; then
    [ ! -L "$tmp/deploy" ] || die "refusing gate harness overlay through symlinked deploy"
    mkdir -p -- "$tmp/deploy" || die "cannot create $tmp/deploy"
    cp -p -- "$harness/deploy/gate-env.sh" "$tmp/deploy/gate-env.sh" || die "failed to overlay deploy/gate-env.sh"
    chmod u+w -- "$tmp/deploy/gate-env.sh" || die "failed to unlock staged deploy/gate-env.sh"
  fi
  say "overlaid default gate harness from $harness"
}

smoke_archive() {
  local name=$1 git_dir=$2 commit=$3 tmp
  tmp=$(mktemp -d "$dir/.$name-$commit.tmp.XXXXXX")
  # shellcheck disable=SC2064
  trap "remove_tree '$tmp'" EXIT
  git --git-dir="$git_dir" archive "$commit" | tar -x -C "$tmp" || die "git archive | tar failed for $commit"
  baseline_smoke_check "$tmp"
  trap - EXIT; remove_tree "$tmp"
}

build() {
  local name=$1 git_dir=$2 commit=$3 modules=${4-} gate_bin=${5-} gate_x86=${OPT_GATE_X86_64-} gate_arm=${OPT_GATE_AARCH64-}
  check_gate_src "$gate_bin" "gate binary"; check_gate_src "$gate_x86" "--gate-linux-x86_64"; check_gate_src "$gate_arm" "--gate-linux-aarch64"
  valid_name "$name"
  commit=$(git --git-dir="$git_dir" rev-parse --verify --quiet "$commit^{commit}") || die "no commit $3 in $git_dir"
  local final=$dir/$name-$commit target="" reused
  lock "$name"
  reused=$(find_surviving_generation "$name" "$commit" "$gate_bin" "$gate_x86" "$gate_arm")
  if [ -n "$reused" ]; then
    smoke_archive "$name" "$git_dir" "$commit"
    say "$reused is already built"
    write_pin "$dir/$reused" || die "failed to write build pin for $reused"
    printf '%s\n' "$dir/$reused"; return
  fi
  if [ -f "$final/.controller" ] && [ "$(cat "$final/.controller")" = "$commit" ]; then
    [ -n "$gate_bin$gate_x86$gate_arm" ] || die "$final has .controller but is not a reusable read-only root"
    target=$(generation_target "$name" "$commit" "$gate_bin" "$gate_x86" "$gate_arm")
    if [ -f "$target/.controller" ] && generation_gate_ok "$target" "$gate_bin" "$gate_x86" "$gate_arm" && generation_readonly "$target"; then
      smoke_archive "$name" "$git_dir" "$commit"
      say "$(basename "$target") is already built"; write_pin "$target" || die "failed to write build pin"; printf '%s\n' "$target"; return
    fi
    say "publishing fresh generation $(basename "$target") while keeping $name-$commit intact"
  else
    ! path_occupied "$final" || die "$final exists but is not a complete controller"
    target=$final
  fi
  local sha; sha=$(deps_sha "$git_dir" "$commit")
  if [ -n "$sha" ] && { [ ! -f "$deps/$name/$sha/.deps" ] || [ "$(cat "$deps/$name/$sha/.deps")" != "$sha" ]; }; then
    die "$commit needs deps tree $deps/$name/$sha: deploy/controller.sh deps $name $git_dir $commit"
  fi
  if [ -n "$modules" ]; then
    modules=$(readlink -f "$modules") && [ -d "$modules" ] || die "no node_modules directory $4"
    if [ -f "$modules/.pnpm/lock.yaml" ] && ! git --git-dir="$git_dir" show "$commit:web/pnpm-lock.yaml" 2>/dev/null | cmp -s - "$modules/.pnpm/lock.yaml"; then
      die "$modules was installed from another lockfile than $commit's web/pnpm-lock.yaml"
    fi
  fi
  local tmp item
  tmp=$(mktemp -d "$dir/.$name-$commit.tmp.XXXXXX")
  # shellcheck disable=SC2064
  trap "remove_tree '$tmp'" EXIT
  git --git-dir="$git_dir" archive "$commit" | tar -x -C "$tmp" || die "git archive | tar failed for $commit"
  [ ! -L "$tmp/bin" ] && { [ ! -e "$tmp/bin" ] || [ -d "$tmp/bin" ]; } || die "commit $commit supplies invalid bin entry"
  for item in "${SLOT_RELS[@]}" .controller .deps .controller-slots; do
    ! path_occupied "$tmp/$item" || die "commit $commit already supplies $item in the archive"
  done
  if [ -n "$modules" ]; then
    [ -d "$tmp/web" ] && [ ! -L "$tmp/web" ] && [ ! -e "$tmp/web/node_modules" ] && [ ! -L "$tmp/web/node_modules" ] &&
      [ "$(readlink -f "$tmp/web")" = "$(readlink -f "$tmp")/web" ] || die "$commit invalid web/ for node_modules"
    copy_modules "$modules" "$tmp/web/node_modules" || die "failed to copy node_modules"
  fi
  baseline_smoke_check "$tmp"
  overlay_default_gate_harness "$name" "$tmp"
  if [ -n "$gate_bin$gate_x86$gate_arm" ]; then
    mkdir -p -- "$tmp/bin" || die "cannot create $tmp/bin"
    if [ -n "$gate_bin" ]; then
      install -T -m 0755 -- "$gate_bin" "$tmp/bin/spawn-gate" || die "failed to install $SLOT_REL_LEGACY"
      finalize_gate_slot "$tmp" "$SLOT_REL_LEGACY" "$gate_bin"
    fi
    if [ -n "$gate_x86" ]; then
      install -T -m 0755 -- "$gate_x86" "$tmp/bin/spawn-gate-linux-x86_64" || die "failed to install $SLOT_REL_X86_64"
      finalize_gate_slot "$tmp" "$SLOT_REL_X86_64" "$gate_x86"
    fi
    if [ -n "$gate_arm" ]; then
      install -T -m 0755 -- "$gate_arm" "$tmp/bin/spawn-gate-linux-aarch64" || die "failed to install $SLOT_REL_AARCH64"
      finalize_gate_slot "$tmp" "$SLOT_REL_AARCH64" "$gate_arm"
    fi
  fi
  printf '%s\n' "$commit" >"$tmp/.controller" || die "failed to write .controller"
  [ -z "$sha" ] || printf '%s\n' "$sha" >"$tmp/.deps" || die "failed to write .deps"
  write_slot_manifest "$tmp" "$commit" "$gate_bin" "$gate_x86" "$gate_arm" || die "failed to write .controller-slots"
  set_mode "$tmp" a-w || die "failed to lock staging tree read-only"
  mv -T -- "$tmp" "$target" || die "failed to publish $target; active controller unchanged"
  cache_gate_slots "$name" "$target"
  trap - EXIT; write_pin "$target" || die "failed to write build pin for $target"
  say "built $(basename "$target")"; printf '%s\n' "$target"
}

activate() {
  local name=$1 target=${2##*/} current="" sha=''
  valid_name "$name"
  case "$target" in "$name-"*) ;; *) die "activate target '$2' is not a generation of $name" ;; esac
  lock "$name"
  [ -f "$dir/$target/.controller" ] && [ -n "$(cat "$dir/$target/.controller")" ] || die "$dir/$target is not built"
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  [ ! -e "$dir/$name" ] || [ -L "$dir/$name" ] || die "$dir/$name exists and is not a symlink"
  if [ "$current" = "$target" ]; then
    say "$name is already $target"
  else
    case "${3-}" in rollback|checked) ;; *) baseline_smoke_check "$dir/$target" ;; esac
    [ -z "$current" ] || { ln -sfn "$current" "$dir/.$name.prev.new"; mv -T "$dir/.$name.prev.new" "$dir/$name.prev"; }
    ln -sfn "$target" "$dir/.$name.new"; mv -T "$dir/.$name.new" "$dir/$name"
    say "$name -> $target${current:+ (was $current)}"
  fi
  clear_pins "$target"; cleanup "$name"
  [ -f "$dir/$target/.deps" ] && sha=$(cat "$dir/$target/.deps")
  deps_point "$name" "$sha"; deps_prune "$name"
}

switch() {
  local name=$1 commit=$2 target="" prev_base cur_base primary=$1-$2
  valid_name "$name"; [[ $commit =~ ^[0-9a-f]{40}$ ]] || die "switch takes a full commit id, not $commit"
  lock "$name"
  if generation_complete "$dir/$primary" "$commit"; then target=$primary
  elif [ -L "$dir/$name.prev" ] && prev_base=$(readlink "$dir/$name.prev") && generation_complete "$dir/$prev_base" "$commit"; then target=$prev_base
  elif [ -L "$dir/$name" ] && cur_base=$(readlink "$dir/$name") && generation_complete "$dir/$cur_base" "$commit"; then target=$cur_base
  else target=$(find_surviving_generation "$name" "$commit" "" "" ""); fi
  [ -n "$target" ] || die "no built generation of $name for commit $commit"
  activate "$name" "$target" rollback
}

cleanup() {
  local name=$1 keep_current="" keep_prev="" entry base
  [ -L "$dir/$name" ] && keep_current=$(readlink "$dir/$name") || true
  [ -L "$dir/$name.prev" ] && keep_prev=$(readlink "$dir/$name.prev") || true
  prune_pins
  for entry in "$dir/$name"-* "$dir/.$name"-*.tmp.*; do
    [ -e "$entry" ] || continue; base=${entry##*/}
    case $base in
      "$name-"[0-9a-f]*) [[ ${base#"$name-"} =~ ^[0-9a-f]{40}(-[0-9a-f]{8}(\.g[0-9]+)?)?$ ]] || continue ;;
      ".$name-"*.tmp.*) ;;
      *) continue ;;
    esac
    [ "$base" = "$keep_current" ] || [ "$base" = "$keep_prev" ] && continue
    pin_live_for "$base" && { say "kept $base: live pin"; continue; }
    in_use "$entry" && { say "kept $base: in use"; continue; }
    judged "$entry" && { say "kept $base: $judged_why"; continue; }
    remove_tree "$entry"; say "removed $base"
  done
}

list_generations() {
  local name=$1 current="" prev="" entry base commit role found=0
  valid_name "$name"
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  [ -L "$dir/$name.prev" ] && prev=$(readlink "$dir/$name.prev")
  for entry in "$dir/$name"-*; do
    path_occupied "$entry" || continue; base=${entry##*/}
    [[ ${base#"$name-"} =~ ^[0-9a-f]{40}(-[0-9a-f]{8}(\.g[0-9]+)?)?$ ]] || continue
    found=1
    [ -f "$entry/.controller" ] && commit=$(cat "$entry/.controller") || { commit=${base#"$name-"}; commit=${commit:0:40}; }
    role=generation; [ "$base" = "$current" ] && role=current; [ "$base" = "$prev" ] && role="$role,prev"
    printf '%s\t%s\tcommit=%s\tgate=%s;x86_64=%s;aarch64=%s\n' "$role" "$base" "$commit" \
      "$(gate_slot_summary "$entry" "$SLOT_REL_LEGACY")" "$(gate_slot_summary "$entry" "$SLOT_REL_X86_64")" "$(gate_slot_summary "$entry" "$SLOT_REL_AARCH64")"
  done
  [ "$found" = 1 ] || say "no generations for $name under $dir"
}

slot_flag_for() {
  case "$1" in "$SLOT_REL_LEGACY") echo gate-sha256 ;; "$SLOT_REL_X86_64") echo gate-linux-x86_64-sha256 ;; "$SLOT_REL_AARCH64") echo gate-linux-aarch64-sha256 ;; esac
}

verify() {
  local name=$1 target commit line installed want rel i
  valid_name "$name"
  [ -L "$dir/$name" ] || die "$dir/$name is not a symlink"
  target=$(readlink "$dir/$name") gen=$dir/$target
  [ -f "$gen/.controller" ] && commit=$(cat "$gen/.controller") && [[ $commit =~ ^[0-9a-f]{40}$ ]] || die "active generation $target has bad .controller"
  line="verify $name -> $target commit=$commit"
  if [ -f "$gen/.controller-slots" ]; then
    parse_slot_manifest "$gen/.controller-slots" "$commit" || die "active generation $target has invalid .controller-slots"
    for i in "${!META_RELS[@]}"; do
      rel=${META_RELS[$i]}
      slot_record_matches "$gen" "$rel" "${META_SIZES[$i]}" "${META_SHAS[$i]}" || die "active generation $target: $rel failed .controller-slots verification"
      line="$line $(slot_flag_for "$rel")=${META_SHAS[$i]}"
    done
    for rel in "${SLOT_RELS[@]}"; do path_occupied "$gen/$rel" && ! meta_records_rel "$rel" && die "active generation $target: unlisted slot $rel"; done
    [ "${#META_RELS[@]}" -eq 0 ] && line="$line (no bin/spawn-gate: 4-arg build form)"
  else
    for rel in "${SLOT_RELS[@]}"; do
      installed=$gen/$rel
      if path_occupied "$installed"; then
        gate_src_strict "$installed" || die "active generation $target: $rel not regular executable"
        want=$(gate_sha "$installed") || die "cannot hash $installed"
        line="$line $(slot_flag_for "$rel")=$want"
      elif [ "$rel" = "$SLOT_REL_LEGACY" ]; then line="$line (no bin/spawn-gate: 4-arg build form)"; fi
    done
  fi
  printf '%s\n' "$line"
}

cache_gate_slots() {
  local name=$1 gen=$2 cache=$dir/.gate-slots/$1 rel src dst
  [ -d "$gen/bin" ] || return 0
  if ! gate_src_strict "$gen/$SLOT_REL_LEGACY" && ! gate_src_strict "$gen/$SLOT_REL_X86_64" && ! gate_src_strict "$gen/$SLOT_REL_AARCH64"; then
    return 0
  fi
  mkdir -p -- "$cache/bin" || return 0
  for rel in "${SLOT_RELS[@]}"; do
    src=$gen/$rel dst=$cache/$rel
    gate_src_strict "$src" || continue
    if install -T -m 0755 -- "$src" "$dst.tmp.$$"; then
      mv -f -- "$dst.tmp.$$" "$dst" || rm -f -- "$dst.tmp.$$"
    else
      rm -f -- "$dst.tmp.$$"
    fi
  done
}

adopt_gate_slots_from() {
  local root=$1 label=$2
  [ -d "$root/bin" ] || return 1
  if gate_src_strict "$root/$SLOT_REL_LEGACY" || gate_src_strict "$root/$SLOT_REL_X86_64" || gate_src_strict "$root/$SLOT_REL_AARCH64"; then
    gate_src_strict "$root/$SLOT_REL_LEGACY" && { BUILD_POS[3]=${BUILD_POS[3]-}; BUILD_POS[4]=$root/$SLOT_REL_LEGACY; }
    gate_src_strict "$root/$SLOT_REL_X86_64" && OPT_GATE_X86_64=$root/$SLOT_REL_X86_64
    gate_src_strict "$root/$SLOT_REL_AARCH64" && OPT_GATE_AARCH64=$root/$SLOT_REL_AARCH64
    say "carrying over gate slot(s) from $label"
    return 0
  fi
  return 1
}

inherit_gate_slots() {
  local name=$1 base cand entry
  [ -z "${BUILD_POS[4]-}$OPT_GATE_X86_64$OPT_GATE_AARCH64" ] || return 0
  for cand in "$dir/$name" "$dir/$name.prev"; do
    [ -L "$cand" ] || continue
    base=$(readlink "$cand") || continue
    adopt_gate_slots_from "$dir/$base" "$base" && return 0
  done
  adopt_gate_slots_from "$dir/.gate-slots/$name" ".gate-slots/$name" && return 0
  for entry in "$dir/$name-"*; do
    [ -d "$entry" ] && adopt_gate_slots_from "$entry" "${entry##*/}" && return 0
  done
  return 0
}

inherit_default_spawn_gate_slots() {
  local name=$1
  [ "$name" != spawn ] && [ -z "${BUILD_POS[4]-}$OPT_GATE_X86_64$OPT_GATE_AARCH64" ] || return 0
  if [ -L "$dir/spawn" ] && adopt_gate_slots_from "$dir/spawn" spawn; then return 0; fi
  adopt_gate_slots_from "$dir/.gate-slots/spawn" ".gate-slots/spawn" && return 0
  return 0
}

[ $# -ge 1 ] || usage
verb=$1; shift
case $verb in
  build) parse_build_args "$@"; [ "${#BUILD_POS[@]}" -ge 3 ] && [ "${#BUILD_POS[@]}" -le 5 ] || usage; build "${BUILD_POS[@]}" ;;
  activate) [ $# -eq 2 ] || usage; activate "$@" ;;
  switch) [ $# -eq 2 ] || usage; switch "$@" ;;
  update)
    parse_build_args "$@"; [ "${#BUILD_POS[@]}" -ge 3 ] && [ "${#BUILD_POS[@]}" -le 5 ] || usage
    inherit_gate_slots "${BUILD_POS[0]}"
    inherit_default_spawn_gate_slots "${BUILD_POS[0]}"
    sha=$(deps_sha "${BUILD_POS[1]}" "${BUILD_POS[2]}")
    [ -z "$sha" ] || [ -f "$deps/${BUILD_POS[0]}/$sha/.deps" ] || deps "${BUILD_POS[0]}" "${BUILD_POS[1]}" "${BUILD_POS[2]}" >/dev/null
    built=$(build "${BUILD_POS[@]}") || die "update: build failed for ${BUILD_POS[0]}; active controller unchanged"
    [ -n "$built" ] || die "update: build printed no generation path"
    activate "${BUILD_POS[0]}" "$built" checked ;;
  list) [ $# -eq 1 ] || usage; list_generations "$1" ;;
  verify) [ $# -eq 1 ] || usage; verify "$1" ;;
  gc) [ $# -eq 1 ] || usage; valid_name "$1"; lock "$1"; cleanup "$1" ;;
  deps) [ $# -eq 3 ] || usage; deps "$@" ;;
  deps-prune) [ $# -eq 1 ] || usage; valid_name "$1"; lock "$1"; deps_prune "$1" ;;
  path) [ $# -eq 1 ] || usage; valid_name "$1"; printf '%s\n' "$dir/$1" ;;
  *) usage ;;
esac
