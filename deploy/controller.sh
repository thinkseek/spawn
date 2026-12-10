#!/usr/bin/env bash
# The controller: the deployed commit's tree, from which the live system runs
# the gate, its scenarios, the objective backlog and the maintenance script.
# Never the owner's checkout: an owner edit is live only after its deploy.
#
#   deploy/controller.sh build    <name> <git-dir> <commit> [<web-node-modules>] [<gate-bin>] [--gate-linux-x86_64 <p>] [--gate-linux-aarch64 <p>]
#   deploy/controller.sh activate <name> <built-directory>
#   deploy/controller.sh switch   <name> <commit>
#   deploy/controller.sh update   <name> <git-dir> <commit> [<web-node-modules>] [<gate-bin>] [--gate-linux-x86_64 <p>] [--gate-linux-aarch64 <p>]
#   deploy/controller.sh list     <name>
#   deploy/controller.sh verify   <name>
#   deploy/controller.sh gc       <name>
#   deploy/controller.sh deps     <name> <git-dir> <commit>
#   deploy/controller.sh deps-prune <name>
#   deploy/controller.sh path     <name>
#
# The two --gate-linux-* flags are optional and may appear anywhere among the
# positional arguments (and as --flag=value). Each names a strict regular
# non-symlink executable installed at bin/spawn-gate-linux-<arch>; the fifth
# positional <gate-bin> stays the legacy host-native slot bin/spawn-gate. A
# build may supply any subset: legacy only (the historical single-slot
# form, whose generation suffix is the legacy gate's SHA-256 prefix exactly
# as before), or any platform slots (the generation suffix is then an
# 8-hex content fingerprint of a labeled descriptor of EVERY supplied slot,
# so a legacy-only and a dual-arch build of the same commit never share a
# generation name, and the reuse predicate checks every requested slot: a
# dual-arch request never reuses a generation missing one of its slots).
#
# Layout, in $SPAWN_LIVE/controllers (default ~/.local/share/spawn-rsi):
#
#   <name>-<commit>/               the primary generation of a commit:
#                                  `git archive <commit>`, read-only (every
#                                  file and directory but the node_modules
#                                  below), with .controller naming the commit
#                                  and .controller-slots recording the
#                                  build-time expected gate slot set with each
#                                  slot's size and full SHA-256 (issue #534;
#                                  written last-ish, after the slots are
#                                  installed and verified), written last;
#   <name>-<commit>-<gate8>/       a same-commit gate generation: a rebuild of
#                                  the SAME commit carrying a gate the primary
#                                  does not already carry strictly (missing,
#                                  non-executable, symlink or different
#                                  bytes). For the legacy-only fifth-argument
#                                  form <gate8> is the first 8 hex chars of the
#                                  supplied gate's SHA-256 (unchanged); when any
#                                  --gate-linux-* slot is supplied <gate8> is
#                                  the first 8 hex of a labeled SHA-256
#                                  descriptor covering all supplied slots
#                                  (legacy + the two platform slots, with
#                                  size/full hash/presence). The primary is
#                                  NEVER renamed, removed or
#                                  mutated by such a rebuild: it stays a
#                                  complete read-only tree for every reader
#                                  still on it (Codex R3 P1 #2);
#   <name>-<commit>-<gate8>.g<N>/  collision/tamper fallback when the
#                                  content-addressed name is already taken by
#                                  a generation whose installed gate set does
#                                  not match the supplied one;
#   <name>                         symlink to the current generation: what
#                                  everything live names (the integrator's
#                                  SPAWN_GATE, the missions' --gate and
#                                  --backlog, spawn-maintenance's ExecStart);
#   <name>.prev                    symlink to the generation before it.
#   .pins/<generation-basename>.<pid>
#                                  build->activate pin markers (Codex R4
#                                  P1 #1). `build` writes one for every
#                                  generation it prints, tagged with
#                                  SPAWN_CONTROLLER_PIN_PID (the deploying
#                                  process's PID; this script's $$ by
#                                  default). While that PID is alive, gc and
#                                  activate's cleanup keep the pinned
#                                  generation even when it is neither current
#                                  nor previous (the window between a
#                                  pre-stop build and the cutover activate).
#                                  `activate` removes only this invocation's
#                                  own <generation>.<pin_pid> marker after
#                                  the atomic swap -- never a "$base".*
#                                  wildcard that would also match a
#                                  <base>.g<N>.<other-pid> generation marker
#                                  or another owner's <base>.<pid> marker;
#                                  gc prunes markers whose owner PID is dead. The
#                                  restore drill treats `.pins/` as internal
#                                  metadata, never a controller.
#
# build publishes one generation from a temporary directory with a single
# rename: a half-built tree never has a final name. The whole stage (root
# included) is chmod a-w BEFORE the rename, so the published path is
# read-only the instant it appears (Codex R4 P1 #3); reuse predicates test
# the root mode bits with `find -perm /0222` (root-safe), never `[ -w ]`.
# A same-commit build whose supplied gate already matches an existing
# READ-ONLY generation reuses that exact path: the survivor scan covers the
# primary <name>-<commit>, every <name>-<commit>-<gate8>[.g<N>] generation,
# and prefers the active link, then <name>.prev, then the newest matching
# survivor (Codex R4 P1 #2). The primary may already have been pruned by an
# earlier switch while a content-addressed gate generation survives as
# current/previous; the scan reuses it instead of recreating the primary.
# When the primary exists but its gate is missing or mismatches (or its root
# is writable and so cannot be a reuse target), build publishes a NEW
# <gate8> generation instead of touching the primary.
# activate points <name> at any built generation with one atomic symlink swap
# (the generation it replaces becomes <name>.prev); switch resolves a commit
# to the exact primary, then a <name>.prev whose .controller names it, then
# the current link matching it, then the newest surviving
# <name>-<commit>-* generation (Codex R4 P1 #2b); update builds and activates
# the printed directory.
# build (before the rename) and activate (before the swap; switch's rollback
# excepted) run baseline_smoke_check: rsi/scenarios must be a non-empty
# directory, and a tree carrying rsi/scenarios/check-features.sh and
# docs/feature-map/registry.json (or SPAWN_CONTROLLER_SMOKE_TARGET, a project
# tree with one) must pass check-features.sh --gate against its own
# scenarios, with SPAWN_BIN (else `spawn` on PATH), or nothing is published
# or switched (issue #677).
# list enumerates a name's generations with their role and gate hashes (the
# legacy bin/spawn-gate SHA-16 plus, when present, the two
# bin/spawn-gate-linux-<arch> slot hashes); verify checks the active
# generation's .controller and every installed gate slot strictly (the
# legacy slot and any present platform slot must be a regular non-symlink
# executable) and prints each slot's full SHA-256. A generation carrying
# .controller-slots (every build since issue #534) is additionally checked
# against that build-time record: every recorded slot must be present with
# the recorded size and SHA-256, and no canonical slot may be installed
# unrecorded; the reuse/complete predicate applies the same record check,
# so a tampered generation is neither verified green nor reused. Generations
# without .controller-slots (all pre-#534 builds, legacy single-slot
# generations included) keep the historical present-slot checks and output;
# gc
# runs the stale-pin prune plus the reference/holder/judging/pin-aware
# pruning that switch/activate run.
#
# What holds the previous controller keeps it. A reader resolves the symlink
# once and then reads the directory, not the link: the integrator pins its
# gate and scenarios with canonicalize for each step, a running sh keeps its
# script open, and the gate pins the controller it found. After a switch or
# activate, a generation directory that is neither the current nor the
# previous target is removed, unless a process still has its working
# directory, its root or an open file in it
# (/proc/*/cwd, root, fd): that one goes at a later switch. /proc names the
# physical path, every symlink resolved, so the directory is compared by its
# physical path too: with $SPAWN_LIVE under a symlink (/home -> /data00/home)
# the path as given matches nothing there. When /proc cannot be read, or the
# directory cannot be resolved, it is kept: nothing shows it is unused.
# A controller a judging names is kept too (gate v2 step 2, commit 7): a
# gate runs in a systemd unit of its own and outlives the integrator that
# started it, and one judging may run a second gate after the first (a
# rejection's head judged alone) from the gate.sh its judging.json pinned
# when it began (`gate`, a physical path), with the scenarios it pinned then
# (`scenarios`, a physical path, maybe another controller's: Supply's lie in
# the supply-pa controller, which a Supply push cleans). Between the two no
# process need hold the directory, so /proc cannot say it is used: every
# $SPAWN_WORKSPACE_ROOT/judgings/*/judging.json is read, and a controller
# whose directory holds a named gate or scenarios stays until that judging is
# gone. A
# judging.json that cannot be read keeps every controller (nothing shows the
# one it names is unused) and is said.
#
# A commit with a pnpm-lock.yaml at its root also has a deps store: the
# dependencies its tree runs on, which git does not hold. `deps` installs one
# tree per lockfile hash at <live>/deps/<name>/<sha256 of the lockfile>, a
# checkout of the commit with `pnpm install --frozen-lockfile`, read-only,
# with .deps naming the hash. <live>/deps/<name>/current points at the tree
# of the current controller's commit; `build` refuses a commit whose tree is
# missing, and `update` installs it first. The store is kept across
# lockfile changes: a tree that neither controller (current, previous) nor a
# workspace (a ws/<agent>/node_modules/.pnpm symlink into it) nor a process
# uses is removed at a switch; an agent's workspace therefore keeps the
# dependencies it built with until the workspace is gone. The owner's
# checkout is never the source: pnpm would put the same files in the owner's
# and the tree's node_modules, and every agent could write them.
#
# <web-node-modules>, for Spawn: the gate's check-web.sh builds the UI with the
# controller's web/node_modules, which git does not hold. It is copied into
# web/node_modules as a reflink (`cp --reflink=always`: on btrfs, as here, the
# copy shares every data block and costs only metadata, a few MB for ~7500
# files, while each file is its own inode, so an edit or reinstall in the
# source never reaches the controller); on a filesystem without reflinks, as a
# full copy: every file is its own inode there too, at the cost of the set's
# bytes, never a hardlink (a hardlinked file keeps the source's inode, so an
# edit in the owner's checkout would reach the controller). This is also the
# copy across filesystems. A source whose installed lockfile
# (.pnpm/lock.yaml) is not the commit's web/pnpm-lock.yaml is refused: the
# gate would judge with other dependencies than the commit names.
#
# [<gate-bin>], the optional fifth argument of build/update: the standalone
# pinned-release `spawn-gate` binary this controller revision runs as the
# legacy host-native slot `bin/spawn-gate`. When non-empty it must be a
# regular, NON-SYMLINK executable file (`[ ! -L ] && [ -f ] && [ -x ]`,
# validated before any temporary directory is made); it is installed with
# mode 0755 before the tree is made read-only, so `set_mode a-w` leaves it
# 0555: read-only like every controller file, still executable. The optional
# `--gate-linux-x86_64 <p>` and `--gate-linux-aarch64 <p>` flags supply the
# two explicit architecture slots `bin/spawn-gate-linux-x86_64` and
# `bin/spawn-gate-linux-aarch64`, validated and installed the same way.
# scripts/rsi/gate-bin.sh resolves the slot matching the running kernel
# FIRST (so an aarch64 node runs the aarch64 asset, never the x86_64 legacy
# binary) and falls back to bin/spawn-gate only when the platform slot is
# absent; a present-but-invalid platform slot fails closed. A fourth
# argument of `""` keeps the no-web-node-modules form while passing the gate
# as the fifth. deploy/deploy.sh stages all three slots (auto host-native
# legacy plus both explicit platforms) and passes them together.
#
# One build or switch per name at a time (flock on controllers/.<name>.lock).
set -euo pipefail

# Messages go to stderr: build's stdout is the directory it made.
say() { printf 'controller: %s\n' "$*" >&2; }
die() {
  printf 'controller: %s\n' "$*" >&2
  exit 1
}

live=${SPAWN_LIVE:-$HOME/.local/share/spawn-rsi}
# This tree's scripts/: the deps install runs scripts/web-install.sh from it.
tree=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
dir=$live/controllers
deps=$live/deps
# PID stamped into .pins/<generation>.<pid> markers. deploy.sh exports its own
# long-lived PID so the pin protects the freshly built generation across the
# pre-stop build -> cutover activate window; a standalone controller invocation
# defaults to this process (whose marker is stale once the invocation exits).
pin_pid=${SPAWN_CONTROLLER_PIN_PID:-$$}

usage() { die "usage: deploy/controller.sh build|update <name> <git-dir> <commit> [<web-node-modules>] [<gate-bin>] [--gate-linux-x86_64 <path>] [--gate-linux-aarch64 <path>] | activate <name> <built-directory> | switch <name> <commit> | list <name> | verify <name> | gc <name> | deps <name> <git-dir> <commit> | deps-prune <name> | path <name>"; }

# parse_build_args: split build/update arguments into the five positional
# slots (BUILD_POS array: name, git-dir, commit, web-node-modules, gate-bin)
# and the two optional platform gate paths (OPT_GATE_X86_64 /
# OPT_GATE_AARCH64 globals). The flags may be interspersed with the
# positionals and accept both `--flag value` and `--flag=value`; `--` ends
# option parsing. The positional arity (3..5) is checked by the dispatch.
parse_build_args() {
  BUILD_POS=()
  OPT_GATE_X86_64=''
  OPT_GATE_AARCH64=''
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --gate-linux-x86_64)
        [ "$#" -ge 2 ] || die "--gate-linux-x86_64 requires a path"
        OPT_GATE_X86_64=$2
        shift 2
        ;;
      --gate-linux-x86_64=*)
        OPT_GATE_X86_64="${1#--gate-linux-x86_64=}"
        shift
        ;;
      --gate-linux-aarch64)
        [ "$#" -ge 2 ] || die "--gate-linux-aarch64 requires a path"
        OPT_GATE_AARCH64=$2
        shift 2
        ;;
      --gate-linux-aarch64=*)
        OPT_GATE_AARCH64="${1#--gate-linux-aarch64=}"
        shift
        ;;
      --)
        shift
        while [ "$#" -gt 0 ]; do
          BUILD_POS+=("$1")
          shift
        done
        ;;
      -*)
        die "unknown build/update option: $1"
        ;;
      *)
        BUILD_POS+=("$1")
        shift
        ;;
    esac
  done
}

valid_name() {
  [[ $1 =~ ^[a-z][a-z0-9-]*$ ]] || die "a controller name is lowercase letters, digits and dashes, not $1"
}

locked=''
lock() { # lock <name>: held until this process exits (once per shell)
  [ "$locked" = "$1" ] && return 0
  mkdir -p "$dir"
  exec 8>>"$dir/.$1.lock"
  flock -w 600 8 || die "another build or switch of $1 holds $dir/.$1.lock"
  locked=$1
}

# writable <tree> u+w|a-w: every directory and file of the git tree, never
# the node_modules (a copied set keeps its source's modes; its inodes are the
# controller's own, never hardlinks into the source).
set_mode() {
  find "$1" -path "$1/web/node_modules" -prune -o \( -type d -o -type f \) -exec chmod "$2" {} +
}

# set_mode_all <tree> u+w|a-w: every file and directory, the node_modules
# included: a deps tree holds no hardlink into anyone else's (checked when it
# is installed), so this reaches no other inode.
set_mode_all() {
  find "$1" \( -type d -o -type f \) -exec chmod "$2" {} +
}

remove_tree() {
  [ -e "$1" ] || return 0
  set_mode "$1" u+w 2>/dev/null || true
  set_mode_all "$1" u+w 2>/dev/null || true
  rm -rf "$1"
}

# in_use <directory>: a process has its working directory, root or an open
# file there. Processes of other users are unreadable and skipped (they
# cannot be the integrator's). The links in /proc hold physical paths, so
# the directory's physical path is what they are compared with (and the path
# as given, which costs nothing). In use, too, when that cannot be told: the
# directory does not resolve, or this process cannot read its own /proc
# entry.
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

# judged <directory>: a judging under $SPAWN_WORKSPACE_ROOT/judgings names a
# gate or scenarios inside it (the header), or a judging.json there cannot be
# read; the reason in $judged_why. Without the variable or the directory, none.
judged() {
  local physical file named path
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

copy_modules() { # copy_modules <source> <destination>
  # A reflink first: free blocks, independent inodes. When the filesystem
  # cannot reflink, a full copy, never `cp -al`: the controller's files must
  # not share an inode with the owner's checkout, or an edit there would
  # change the deployed tree. The cost is the set's bytes on disk.
  if cp -a --reflink=always "$1" "$2" 2>/dev/null; then
    say "web/node_modules: reflinked from $1"
    return
  fi
  rm -rf "$2"
  if cp -a "$1" "$2"; then
    printf 'controller: warning: web/node_modules is a full copy of %s (%s): the filesystem makes no reflinks\n' \
      "$1" "$(du -sh "$2" | cut -f1)" >&2
    return
  fi
  rm -rf "$2"
  die "web/node_modules copy from $1 failed"
}

# deps_sha <git-dir> <commit>: the sha256 of the commit's root pnpm-lock.yaml,
# which names its tree; nothing when the commit has none.
deps_sha() {
  git --git-dir="$1" cat-file -e "$2:pnpm-lock.yaml" 2>/dev/null || return 0
  git --git-dir="$1" show "$2:pnpm-lock.yaml" | sha256sum | cut -d' ' -f1
}

# deps <name> <git-dir> <commit>: installs the commit's deps tree unless it is
# there, and prints its directory. Network, as `pnpm install` needs it: the
# owner's procedure, never a gate's.
deps() {
  local name=$1 git_dir=$2 commit=$3 sha root final pnpm tmp
  valid_name "$name"
  commit=$(git --git-dir="$git_dir" rev-parse --verify --quiet "$commit^{commit}") ||
    die "no commit $3 in $git_dir"
  sha=$(deps_sha "$git_dir" "$commit")
  [ -n "$sha" ] || die "$commit has no pnpm-lock.yaml at its root: no deps to install"
  root=$deps/$name
  final=$root/$sha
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
  # scripts/web-install.sh --strict=supply: the commit's root holds only the
  # pnpm configuration Supply's has today (pnpm-workspace.yaml's packages,
  # nodeLinker, packageImportMethod, engineStrict and allowBuilds; no .npmrc
  # or pnpmfile; package.json's plain fields), or nothing is installed.
  # Network, as before (--prefer-offline: the store first).
  #
  # clone-or-copy (pinned there on the command line, which wins over the
  # workspace file's packageImportMethod): pnpm's hardlink import method
  # shares the global store's inodes, and a read-only tree would make those
  # files read-only for every tree and the store too. A clone (reflink) or a
  # copy is the tree's own; the check below refuses anything else.
  #
  # --ignore-scripts (and --ignore-pnpmfile, there too): --frozen-lockfile
  # freezes the lockfile, not the dependencies' lifecycle scripts, and this
  # runs as the owner with network: a postinstall or prepare in the commit's
  # root or in a workspace package would run here. Nothing in the tree needs
  # one: esbuild's binary comes from its platform package, not its
  # postinstall (pnpm-workspace.yaml's `allowBuilds: esbuild: false` is inert
  # under --ignore-scripts). A new dependency that does need a build step is
  # an owner decision, and a reason to revisit this line.
  SPAWN_PNPM=$pnpm sh "$tree/scripts/web-install.sh" "$tmp" --prefer-offline --strict=supply ||
    die "pnpm install failed in $tmp (above)"
  # The install is the commit's: the export is the commit's tree, so the
  # lockfile pnpm froze against is the commit's (`--frozen-lockfile` refuses
  # one that disagrees with the manifests). pnpm's own copy of the lockfile
  # in node_modules/.pnpm is pruned to this platform, so it is not compared
  # byte for byte.
  [ -f "$tmp/node_modules/.pnpm/lock.yaml" ] ||
    die "$tmp has no node_modules/.pnpm/lock.yaml after pnpm install"
  # No file may share an inode with the store (see clone-or-copy above): the
  # chmod below would reach it.
  if find "$tmp" -type f -links +1 -print -quit | grep -q .; then
    die "$tmp has files hardlinked outside it (pnpm imported from the store as hardlinks): the tree could not be made read-only without changing the store"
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

# deps_point <name> <sha>: <live>/deps/<name>/current -> <sha>, atomically.
deps_point() {
  local name=$1 sha=$2
  [ -n "$sha" ] && [ -d "$deps/$name/$sha" ] || return 0
  ln -sfn "$sha" "$deps/$name/.current.new"
  mv -T "$deps/$name/.current.new" "$deps/$name/current"
}

# deps_linked <tree>: a workspace's node_modules/.pnpm symlink resolves into
# it (what `gate/scenarios/build` makes in an agent's workspace).
deps_linked() {
  local ws target
  for ws in "$live"/ws/*/node_modules/.pnpm; do
    [ -L "$ws" ] || continue
    target=$(readlink -f "$ws" 2>/dev/null) || continue
    case "$target" in
    "$1"/*) return 0 ;;
    esac
  done
  return 1
}

# deps_prune <name>: keeps the trees the current and previous controllers name
# (their .deps), a tree a workspace links to and one a process uses; removes
# the rest.
deps_prune() {
  local name=$1 root keep_current='' keep_prev='' entry base
  root=$deps/$name
  [ -d "$root" ] || return 0
  if [ -f "$dir/$name/.deps" ]; then keep_current=$(cat "$dir/$name/.deps"); fi
  if [ -L "$dir/$name.prev" ] && [ -f "$dir/$name.prev/.deps" ]; then
    keep_prev=$(cat "$dir/$name.prev/.deps")
  fi
  for entry in "$root"/*; do
    [ -d "$entry" ] || continue
    base=${entry##*/}
    [[ $base =~ ^[0-9a-f]{64}$ ]] || continue
    if [ "$base" = "$keep_current" ] || [ "$base" = "$keep_prev" ]; then
      continue
    fi
    if deps_linked "$entry"; then
      say "kept deps/$name/$base: an agent's workspace still links to it"
      continue
    fi
    if in_use "$entry"; then
      say "kept deps/$name/$base: a process still uses it"
      continue
    fi
    remove_tree "$entry"
    say "removed deps/$name/$base"
  done
}

# gate_sha <path>: the SHA-256 of a gate binary's bytes (sha256sum follows
# a symlink for the source argument; the installed gate is checked strict).
gate_sha() {
  sha256sum -- "$1" | awk '{print $1}'
}

# installed_gate_matches <final> <gate-bin>: the legacy single-slot form of
# installed_slot_matches — the already-built controller's bin/spawn-gate is a
# NON-symlink regular executable whose bytes are exactly the supplied gate
# binary's. Returns 0 only on that strict hash match; a missing gate, a
# symlink or other non-regular entry, a non-executable file or any byte
# difference returns 1 so build rebuilds the revision.
installed_gate_matches() {
  local final=$1 gate_bin=$2
  installed_slot_matches "$final" bin/spawn-gate "$gate_bin"
}

# gate_src_strict <path>: a build-supplied gate source must be a non-empty
# ABSOLUTE? No — callers may pass relative paths as given on the command line
# (the test harness passes absolute scratch paths, deploy.sh passes staged
# absolute paths); the contract is a regular, NON-SYMLINK, executable file.
# The installed slot is always an absolute $tmp path produced by install.
gate_src_strict() {
  local p=$1
  [ -n "$p" ] && [ ! -L "$p" ] && [ -f "$p" ] && [ -x "$p" ]
}

# installed_slot_matches <generation> <slot-relative> <src>: the generation's
# installed <slot-relative> (e.g. bin/spawn-gate-linux-aarch64) is a strict
# regular executable whose bytes equal the supplied source.
installed_slot_matches() {
  local g=$1 rel=$2 src=$3
  local installed=$g/$rel want have
  [ ! -L "$installed" ] && [ -f "$installed" ] && [ -x "$installed" ] || return 1
  want=$(gate_sha "$src") || return 1
  have=$(gate_sha "$installed") || return 1
  [ -n "$want" ] && [ "$want" = "$have" ]
}

# staged_gate_slot_verified <stage> <slot-relative> <src>: the gate slot
# verification (round-1 review P1 #3; ordering moved EARLY in round-2 review
# P1 #4). It runs immediately after the slot install and the caller's per-slot
# `chmod a-w`, BEFORE the staging tree's .controller/.deps markers are
# written and before the whole-tree a-w pass, and long before mv -T publishes
# the generation. The requested destination must be a regular NON-SYMLINK
# file with execute bits and NO write bits (the caller's chmod a-w turns the
# installed 0755 slot into 0555), and its SHA-256 must equal the validated
# source byte-for-byte. Any failure returns 1 with a stderr diagnostic so
# build's explicit `|| die` aborts before any marker write or rename; the
# live controller is never switched to a bad slot.
staged_gate_slot_verified() {
  local stage=$1 rel=$2 src=$3
  local p=$stage/$rel m
  if [ -L "$p" ] || [ ! -f "$p" ]; then
    echo "controller build: staged gate slot $rel is missing, a symbolic link or not a regular file" >&2
    return 1
  fi
  if [ ! -x "$p" ]; then
    echo "controller build: staged gate slot $rel is not executable" >&2
    return 1
  fi
  m=$(LC_ALL=C stat -c '%a' -- "$p" 2>/dev/null) || {
    echo "controller build: cannot stat staged gate slot $rel" >&2
    return 1
  }
  case "$m" in
    [0-7][0-7][0-7] | [0-7][0-7][0-7][0-7]) ;;
    *)
      echo "controller build: staged gate slot $rel reports an unreadable mode: $m" >&2
      return 1
      ;;
  esac
  if [ $((8#$m & 0222)) -ne 0 ]; then
    echo "controller build: staged gate slot $rel is not read-only (mode $m still has write bits)" >&2
    return 1
  fi
  if [ $((8#$m & 0111)) -eq 0 ]; then
    echo "controller build: staged gate slot $rel has no execute bits (mode $m)" >&2
    return 1
  fi
  if ! installed_slot_matches "$stage" "$rel" "$src"; then
    echo "controller build: staged gate slot $rel bytes do not match the requested source $src (SHA-256 mismatch)" >&2
    return 1
  fi
  return 0
}

# gate_descriptor_slot <label> <slot-relative> <src>: one labeled line of the
# gate-set fingerprint descriptor. A supplied source is hashed with its size;
# an empty source is recorded as absent so the descriptor covers the exact
# requested set (legacy-only vs. one-platform vs. dual-arch differ).
gate_descriptor_slot() {
  local label=$1 rel=$2 src=$3 sha size
  if [ -z "$src" ]; then
    printf '%s\t%s\tabsent\n' "$label" "$rel"
    return 0
  fi
  sha=$(gate_sha "$src") || return 1
  size=$(stat -c %s -- "$src" 2>/dev/null) || return 1
  printf '%s\t%s\t%s\t%s\n' "$label" "$rel" "$size" "$sha"
}

# gate_request_fingerprint <legacy> <x86_64> <aarch64>: the 8-hex suffix of
# a same-commit gate rebuild generation.
#
# Backward-compatible form: when NO platform slot is supplied (the historical
# fifth-positional-only invocation), the suffix is exactly the legacy gate's
# SHA-256 prefix — every pre-existing generation name and test contract is
# byte-identical.
#
# Multi-arch form: when any --gate-linux-* flag is present, the suffix is an
# 8-hex prefix of the SHA-256 over a versioned labeled descriptor of EVERY
# requested slot (including absent ones), so a legacy-only build and a dual-arch
# build of the same commit get distinct names, and changing any slot's bytes
# or the requested set changes the generation.
gate_request_fingerprint() {
  local legacy=$1 x86=$2 arm=$3 fp
  if [ -z "$x86" ] && [ -z "$arm" ]; then
    gate_sha "$legacy" | awk '{ print substr($1,1,8) }'
    return 0
  fi
  fp=$(
    {
      printf 'spawn-controller-gate-set-v1\n'
      gate_descriptor_slot legacy bin/spawn-gate "$legacy"
      gate_descriptor_slot x86_64 bin/spawn-gate-linux-x86_64 "$x86"
      gate_descriptor_slot aarch64 bin/spawn-gate-linux-aarch64 "$arm"
    } | sha256sum | awk '{ print substr($1,1,8) }'
  ) || return 1
  printf '%s\n' "$fp"
}

# gate_slot_summary <generation> <slot-relative>: the list/verify column
# summary for one installed slot: `-` when absent, `symlink` for a symlink
# (or other non-regular entry), `unreadable` when the hash fails, otherwise
# the 16-hex SHA-256 prefix.
gate_slot_summary() {
  local g=$1 rel=$2
  local p=$g/$rel sha
  if [ ! -e "$p" ] && [ ! -L "$p" ]; then
    printf '%s\n' '-'
    return 0
  fi
  if [ -L "$p" ] || [ ! -f "$p" ] || [ ! -x "$p" ]; then
    printf '%s\n' symlink
    return 0
  fi
  sha=$(gate_sha "$p" 2>/dev/null) || {
    printf '%s\n' unreadable
    return 0
  }
  printf '%s\n' "${sha:0:16}"
}

# --- build-time controller slot manifest (.controller-slots, issue #534) ---
#
# The manifest is the build's record of the EXPECTED controller slot set:
# one versioned TSV file at the generation root, written from the installed
# and early-verified staged slots before the whole-tree read-only pass:
#
#   spawn-controller-slots-v1
#   <40-hex commit>
#   <label>\t<slot-relative>\t<byte-size>\t<sha256>
#
# Labels and slot paths are a closed pairing (legacy -> bin/spawn-gate,
# x86_64 -> bin/spawn-gate-linux-x86_64, aarch64 ->
# bin/spawn-gate-linux-aarch64). A 4-arg build (no gate) writes only the
# header and commit line, recording the empty slot set. verify compares the
# active generation's installed slots with this record (presence, strict
# regular non-symlink executable type, size and digest); the reuse/complete
# predicate runs the same comparison on candidates. Generations without the
# marker (every pre-#534 build, legacy single-slot generations included)
# skip the record check and keep the historical present-slot behavior.
SLOT_MANIFEST_HEADER=spawn-controller-slots-v1
SLOT_REL_LEGACY=bin/spawn-gate
SLOT_REL_X86_64=bin/spawn-gate-linux-x86_64
SLOT_REL_AARCH64=bin/spawn-gate-linux-aarch64

# slot_manifest_record <label> <rel> <installed-path>: one manifest line for
# an installed slot, with its size and full SHA-256. The bytes are hashed,
# never printed by this helper.
slot_manifest_record() {
  local label=$1 rel=$2 p=$3 size sha
  size=$(LC_ALL=C stat -c %s -- "$p") || return 1
  sha=$(gate_sha "$p") || return 1
  printf '%s\t%s\t%s\t%s\n' "$label" "$rel" "$size" "$sha"
}

# write_slot_manifest <stage> <commit> <legacy-src> <x86-src> <arm-src>:
# write $stage/.controller-slots from the INSTALLED staged slots for every
# non-empty requested source (the early verification proved those bytes
# equal the validated sources). Returns non-zero if any record cannot be
# hashed; build aborts before the rename.
write_slot_manifest() {
  local stage=$1 commit=$2 gate_legacy=$3 gate_x86=$4 gate_arm=$5
  local m=$stage/.controller-slots
  {
    printf '%s\n' "$SLOT_MANIFEST_HEADER"
    printf '%s\n' "$commit"
    [ -z "$gate_legacy" ] ||
      slot_manifest_record legacy "$SLOT_REL_LEGACY" "$stage/$SLOT_REL_LEGACY"
    [ -z "$gate_x86" ] ||
      slot_manifest_record x86_64 "$SLOT_REL_X86_64" "$stage/$SLOT_REL_X86_64"
    [ -z "$gate_arm" ] ||
      slot_manifest_record aarch64 "$SLOT_REL_AARCH64" "$stage/$SLOT_REL_AARCH64"
  } >"$m" || return 1
}

# parse_slot_manifest <manifest-path> <commit>: strict parse. On success the
# parallel arrays META_LABELS / META_RELS / META_SIZES / META_SHAS hold the
# recorded slots in file order. Returns 1 on any structural mismatch, a
# commit that disagrees with the generation's .controller, a bad size/digest
# or a duplicate/unknown slot pairing.
parse_slot_manifest() {
  local mp=$1 commit=$2 line lineno=0 label rel size sha j
  META_LABELS=()
  META_RELS=()
  META_SIZES=()
  META_SHAS=()
  [ -f "$mp" ] || return 1
  while IFS= read -r line || [ -n "$line" ]; do
    lineno=$((lineno + 1))
    case $lineno in
      1)
        [ "$line" = "$SLOT_MANIFEST_HEADER" ] || return 1
        ;;
      2)
        [[ $line =~ ^[0-9a-f]{40}$ ]] || return 1
        [ "$line" = "$commit" ] || return 1
        ;;
      *)
        IFS=$'\t' read -r label rel size sha <<<"$line" || return 1
        case "$label:$rel" in
          "legacy:$SLOT_REL_LEGACY"|"x86_64:$SLOT_REL_X86_64"|"aarch64:$SLOT_REL_AARCH64") ;;
          *) return 1 ;;
        esac
        [[ $size =~ ^[1-9][0-9]*$ ]] || return 1
        [[ $sha =~ ^[0-9a-f]{64}$ ]] || return 1
        for j in "${META_RELS[@]+"${META_RELS[@]}"}"; do
          [ "$j" != "$rel" ] || return 1
        done
        META_LABELS+=("$label")
        META_RELS+=("$rel")
        META_SIZES+=("$size")
        META_SHAS+=("$sha")
        ;;
    esac
  done <"$mp"
  [ "$lineno" -ge 2 ] || return 1
  return 0
}

# meta_records_rel <slot-relative>: whether the parsed manifest records it.
meta_records_rel() {
  local rel=$1 j
  for j in "${META_RELS[@]+"${META_RELS[@]}"}"; do
    [ "$j" = "$rel" ] && return 0
  done
  return 1
}

# slot_record_matches <generation> <rel> <size> <sha>: the installed slot
# is a strict non-symlink regular executable whose size and SHA-256 equal the
# build-time record. Quiet on success; the caller owns the diagnostic wording.
slot_record_matches() {
  local g=$1 rel=$2 want_size=$3 want_sha=$4 p have
  p=$g/$rel
  [ ! -L "$p" ] && [ -f "$p" ] && [ -x "$p" ] || return 1
  have=$(LC_ALL=C stat -c %s -- "$p" 2>/dev/null) || return 1
  [ "$have" = "$want_size" ] || return 1
  have=$(gate_sha "$p" 2>/dev/null) || return 1
  [ "$have" = "$want_sha" ] || return 1
  return 0
}

# generation_slots_metadata_ok <dir> <commit>: the reuse/complete predicate
# for issue #534. A generation without .controller-slots (pre-#534) passes
# unchanged. With the marker, every recorded slot must match its record and
# every canonical slot present on disk must be recorded (the expected set is
# enforced in both directions).
generation_slots_metadata_ok() {
  local g=$1 commit=$2 mp=$g/.controller-slots i rel
  [ -f "$mp" ] || return 0
  parse_slot_manifest "$mp" "$commit" || return 1
  for i in "${!META_RELS[@]}"; do
    slot_record_matches "$g" "${META_RELS[$i]}" "${META_SIZES[$i]}" "${META_SHAS[$i]}" ||
      return 1
  done
  for rel in "$SLOT_REL_LEGACY" "$SLOT_REL_X86_64" "$SLOT_REL_AARCH64"; do
    if { [ -e "$g/$rel" ] || [ -L "$g/$rel" ]; } && ! meta_records_rel "$rel"; then
      return 1
    fi
  done
  return 0
}

# path_occupied <path>: a generation name is already taken by any directory,
# file or symlink. The allocator must never stage a rename over an occupied
# path: `mv -T` onto a non-empty directory fails ("Directory not empty") and
# onto an existing file/symlink would clobber it (Codex R5 P1 #3).
path_occupied() {
  [ -e "$1" ] || [ -L "$1" ]
}

# candidate_reusable <dir> <commit> <legacy-gate> <x86_64-gate> <aarch64-gate>:
# the ONLY occupant a target may resolve to is a COMPLETE read-only generation
# naming <commit> whose installed gate SET exactly matches the request
# (generation_complete + generation_gate_ok). A writable nonempty tree that
# merely carries matching gate bytes and a .controller (a synthetic plant, a
# tampered/half-repaired tree) is occupied but NOT reusable, so the allocator
# advances to .g<N>.
candidate_reusable() {
  local cand=$1 commit=$2 gate_legacy=$3 gate_x86=$4 gate_arm=$5
  generation_complete "$cand" "$commit" &&
    generation_gate_ok "$cand" "$gate_legacy" "$gate_x86" "$gate_arm"
}

# generation_target <name> <commit> <legacy-gate> <x86_64-gate> <aarch64-gate>:
# the absolute directory a same-commit gate rebuild publishes. The name is
# content-addressed by the requested gate set's fingerprint
# (<name>-<commit>-<gate8>; legacy-only keeps the legacy SHA-256 prefix), so
# re-calling build with the same commit and gate set lands on the same
# generation and the strict match reuses it. When that name is occupied by
# anything that is not a complete read-only matching generation (a hash-prefix
# collision, a tampered/partial tree, or a WRITABLE plant with matching gate
# bytes that the survivor scan already rejected), allocate a free
# <gate8>.g<N> name instead; a matching read-only occupant is returned for
# idempotent reuse (Codex R5 P1 #3). The .g<N> suffix search is UNBOUNDED
# (Codex R6 P2 removed the old hardcoded .g2.. .g12 cap): any number of
# occupied suffixes is skipped until a reusable generation or a free name is
# found.
generation_target() {
  local name=$1 commit=$2 gate_legacy=$3 gate_x86=$4 gate_arm=$5 gate8 base cand n
  gate8=$(gate_request_fingerprint "$gate_legacy" "$gate_x86" "$gate_arm") ||
    die "cannot fingerprint the requested gate set"
  base=$dir/$name-$commit-$gate8
  if candidate_reusable "$base" "$commit" "$gate_legacy" "$gate_x86" "$gate_arm"; then
    printf '%s\n' "$base"
    return
  fi
  if ! path_occupied "$base"; then
    printf '%s\n' "$base"
    return
  fi
  n=2
  while :; do
    cand=$base.g$n
    if candidate_reusable "$cand" "$commit" "$gate_legacy" "$gate_x86" "$gate_arm"; then
      printf '%s\n' "$cand"
      return
    fi
    if ! path_occupied "$cand"; then
      printf '%s\n' "$cand"
      return
    fi
    n=$((n + 1))
  done
}

# generation_readonly <dir>: a published generation root has no write bit set
# for any class. build chmod a-w's the root BEFORE the atomic rename, so this
# holds the instant the generation appears. `[ ! -w ]` is unreliable for the
# root user (root bypasses mode bits), so inspect the mode with find's
# /0222 (any of owner/group/other write bits) instead (Codex R4 P1 #3).
generation_readonly() {
  local g=$1
  [ -d "$g" ] || return 1
  [ "$(find "$g" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -eq 0 ]
}

# generation_complete <dir> <commit>: a reusable published generation of
# <commit>: its .controller names the full commit AND its root is read-only.
# A writable directory that merely carries a .controller (a synthetic fixture,
# a tampered or half-repaired tree) is never a reuse target.
generation_complete() {
  local g=$1 commit=$2
  [ -f "$g/.controller" ] || return 1
  [ "$(cat "$g/.controller" 2>/dev/null)" = "$commit" ] || return 1
  generation_readonly "$g" || return 1
  # Issue #534: a generation carrying the build-time slot manifest must also
  # match its recorded slot set/digests before it can be reused or switched.
  generation_slots_metadata_ok "$g" "$commit"
}

# generation_gate_ok <dir> <legacy-gate> <x86_64-gate> <aarch64-gate>: every
# non-empty supplied gate source must match the generation's corresponding
# strict installed slot (installed_slot_matches). An empty source means that
# slot was not part of the request and is not checked; when ALL THREE are
# empty (the 4-arg build form) any complete generation is a valid reuse
# candidate. A dual-arch request therefore never reuses a generation missing
# one of its requested slots.
generation_gate_ok() {
  local g=$1 gate_legacy=$2 gate_x86=$3 gate_arm=$4
  if [ -z "$gate_legacy$gate_x86$gate_arm" ]; then
    return 0
  fi
  if [ -n "$gate_legacy" ] && ! installed_slot_matches "$g" bin/spawn-gate "$gate_legacy"; then
    return 1
  fi
  if [ -n "$gate_x86" ] && ! installed_slot_matches "$g" bin/spawn-gate-linux-x86_64 "$gate_x86"; then
    return 1
  fi
  if [ -n "$gate_arm" ] && ! installed_slot_matches "$g" bin/spawn-gate-linux-aarch64 "$gate_arm"; then
    return 1
  fi
  return 0
}

# write_pin <generation-dir>: stamp a build->activate pin marker for the
# generation under $dir/.pins, named <generation-basename>.<pin_pid>. The
# caller holds the per-name flock. Every successful build emission calls this,
# including reuse paths, because the deploying process still needs the
# generation protected until its activate (earlier review R4 P1 #1).
# Round-2 review P2 #5: the directory creation and marker write are guarded
# and return non-zero when
# the pin cannot be stamped (e.g. $dir/.pins was replaced by a regular file);
# every call site must propagate that failure with `|| die` instead of
# printing a generation path for a build whose protection marker is missing.
write_pin() {
  local target=$1 pdir base marker
  pdir=$dir/.pins
  mkdir -p -- "$pdir" || return 1
  base=${target##*/}
  marker=$pdir/$base.$pin_pid
  printf 'pin-pid=%s\ngeneration=%s\n' "$pin_pid" "$base" >"$marker" || return 1
}

# clear_pins <generation-basename>: remove ONLY this controller invocation's
# own build->activate marker, <base>.<pin_pid>. Called by activate only AFTER
# the atomic symlink swap. It must never glob "$base".*: that pattern also
# matches a DIFFERENT generation's marker `<base>.g<N>.<other-pid>` (the
# `.g<N>` is part of that generation's basename) and another live owner's
# `<base>.<other-pid>` marker on the exact target (Codex R5 P1 #1). Those
# owners' markers stay and keep their generations protected through cleanup.
clear_pins() {
  local base=$1
  # Declare marker on its own statement: a `local base=$1 marker=...$base...`
  # line expands $base before either assignment lands and trips set -u.
  local marker=$dir/.pins/$base.$pin_pid
  if [ -e "$marker" ] || [ -L "$marker" ]; then
    rm -f -- "$marker"
  fi
}

# prune_pins: delete pin markers whose owner PID is dead. Marker names are
# <generation-basename>.<pid>; the PID is the segment after the LAST dot
# (generation basenames may themselves end in `.g<N>`). Unknown/non-numeric
# marker names are left alone. Runs under the per-name lock from cleanup, so
# both gc and activate sweep stale pins (Codex R4 P1 #1).
prune_pins() {
  local pdir marker name pid
  pdir=$dir/.pins
  [ -d "$pdir" ] || return 0
  for marker in "$pdir"/*; do
    [ -e "$marker" ] || [ -L "$marker" ] || continue
    name=${marker##*/}
    pid=${name##*.}
    [[ $pid =~ ^[0-9]+$ ]] || continue
    if ! kill -0 "$pid" 2>/dev/null; then
      rm -f -- "$marker"
      say "pruned stale pin $name: owner pid $pid is no longer alive"
    fi
  done
}

# pin_live_for <generation-basename>: succeeds when at least one marker for
# the generation names a live owner PID. A marker whose PID is dead is stale
# and does not protect the generation (prune_pins removes it).
pin_live_for() {
  local base=$1 marker name pid
  for marker in "$dir/.pins/$base".*; do
    [ -e "$marker" ] || [ -L "$marker" ] || continue
    name=${marker##*/}
    pid=${name#"$base."}
    [[ $pid =~ ^[0-9]+$ ]] || continue
    if kill -0 "$pid" 2>/dev/null; then
      return 0
    fi
  done
  return 1
}

# mtime_ns <path>: print the modification time as a single integer count of
# nanoseconds since the epoch. `stat -c %Y` is whole-second precision and would
# tie two generations stamped within the same second even when their publish
# order differs (Codex R5 P1 #2); `%.9Y` emits `<seconds>.<9-digit-nanos>` on
# GNU coreutils, which we concatenate into one integer. The value stays well
# inside int64 range through the year ~2286. Fall back to whole seconds when
# fractional formatting is unavailable.
#
# Numeric formatting is locale-dependent: under a comma decimal locale
# (LC_NUMERIC=de_DE.UTF-8 / fr_FR / es_ES / it_IT) `%.9Y` prints
# `1700000000,900000000`; the dot test then fails and the fallback whole-second
# value re-ties same-second generations, so the newer nanosecond generation
# can lose the survivor switch (Codex R6 P1 #1). Force LC_ALL=C on every stat
# invocation so the decimal separator is always a dot.
mtime_ns() {
  local path=$1 stamp sec frac
  if stamp=$(LC_ALL=C stat -c '%.9Y' -- "$path" 2>/dev/null) && [[ $stamp == *.* ]]; then
    sec=${stamp%%.*}
    frac=${stamp##*.}
    printf '%s%s\n' "$sec" "${frac:0:9}"
  else
    LC_ALL=C stat -c '%Y' -- "$path" 2>/dev/null || printf '0\n'
  fi
}

# find_surviving_generation <name> <commit> <legacy-gate> <x86_64-gate> <aarch64-gate>:
# print the basename of the best surviving complete read-only generation of
# <commit> that satisfies the requested gate SET, or nothing when none exists.
# Preference (Codex R4 P1 #2a):
#   1. the current <name> link target;
#   2. the <name>.prev link target;
#   3. the newest matching <name>-<commit> / <name>-<commit>-<gate8>[.g<N>]
#      survivor (root mtime orders publish time at NANOSECOND precision,
#      Codex R5 P1 #2; ties keep the first encountered).
# This is what lets a same-commit rebuild reuse a content-addressed gate
# generation after the plain primary was pruned, instead of recreating the
# primary.
find_surviving_generation() {
  local name=$1 commit=$2 gate_legacy=$3 gate_x86=$4 gate_arm=$5
  local current="" prev="" base entry mt best="" best_mtime=0
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  [ -L "$dir/$name.prev" ] && prev=$(readlink "$dir/$name.prev")
  if [ -n "$current" ] && generation_complete "$dir/$current" "$commit" &&
    generation_gate_ok "$dir/$current" "$gate_legacy" "$gate_x86" "$gate_arm"; then
    printf '%s\n' "$current"
    return 0
  fi
  if [ -n "$prev" ] && [ "$prev" != "$current" ] &&
    generation_complete "$dir/$prev" "$commit" &&
    generation_gate_ok "$dir/$prev" "$gate_legacy" "$gate_x86" "$gate_arm"; then
    printf '%s\n' "$prev"
    return 0
  fi
  for entry in "$dir/$name-$commit" "$dir/$name-$commit"-*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    base=${entry##*/}
    if [ "$base" != "$name-$commit" ] &&
      ! [[ $base =~ ^"$name-$commit"-[0-9a-f]{8}(\.g[0-9]+)?$ ]]; then
      continue
    fi
    generation_complete "$entry" "$commit" || continue
    generation_gate_ok "$entry" "$gate_legacy" "$gate_x86" "$gate_arm" || continue
    mt=$(mtime_ns "$entry")
    if [ "$mt" -ge "$best_mtime" ]; then
      best_mtime=$mt
      best=$base
    fi
  done
  [ -n "$best" ] && printf '%s\n' "$best"
  return 0
}

# newest_commit_generation <name> <commit>: the newest surviving complete
# read-only <name>-<commit>-* generation (the switch resolver's last resort
# after the exact primary and the current/previous links). It asks for no
# gate match (all three gate sources empty), so any complete generation of
# the commit qualifies. Prints the basename or nothing.
newest_commit_generation() {
  find_surviving_generation "$1" "$2" "" "" ""
}

# baseline_smoke_check <tree>: the read-only smoke a controller tree passes
# before build publishes it and before activate points <name> at it (issue
# #677: a controller lacking rsi/scenarios, or a script its feature map
# names, turned every gate run red). Fail-closed; three verdicts:
#   Pass                 rsi/scenarios is a non-empty directory, and when the
#                        tree has rsi/scenarios/check-features.sh and a
#                        feature map to check, check-features.sh exits 0;
#   MissingScenariosDir  rsi/scenarios is missing or empty;
#   BaselineCheckFailed  check-features.sh exits non-zero, 2 (no spawn to run
#                        it) included: nothing is skipped silently.
# The project checked is SPAWN_CONTROLLER_SMOKE_TARGET when set (it must then
# hold docs/feature-map/registry.json), else the tree itself, read through a
# private copy without what build adds (markers, gate slots,
# web/node_modules): those are not the commit's files and the feature map
# would count them wild. The tree's own scenarios are the --gate directory.
# SPAWN_BIN is the caller's, else `spawn` on PATH; never bin/spawn-gate, which
# has no `features check`. All output goes to stderr: update reads build's
# stdout.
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
  # An explicitly empty SPAWN_BIN fails closed; only an unset one falls back to PATH.
  if [ "${SPAWN_BIN+x}" = x ]; then
    bin=$SPAWN_BIN
  else
    bin=$(command -v spawn || true)
  fi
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
  [ "$status" -eq 0 ] ||
    die "BaselineCheckFailed: $scenarios/check-features.sh exited $status; the active controller was not changed"
  say "baseline smoke passed: $scenarios/check-features.sh"
}

# build <name> <git-dir> <commit> [<web-node-modules>] [<legacy-gate-bin>]
# (plus OPT_GATE_X86_64 / OPT_GATE_AARCH64 globals set by parse_build_args):
# prints the published generation directory.
build() {
  local name=$1 git_dir=$2 commit=$3 modules=${4-} gate_bin=${5-}
  local gate_x86=${OPT_GATE_X86_64-} gate_arm=${OPT_GATE_AARCH64-}
  # Validate every supplied gate source BEFORE the lock, a temp directory or
  # any archive work: each non-empty path must name a regular, NON-SYMLINK,
  # executable file (gate_src_strict). A directory, a missing path, a symlink
  # or a non-executable file is refused here so no half controller is ever
  # assembled without its gate. The fifth positional is the legacy host-native
  # slot bin/spawn-gate; the two flags name the per-arch slots.
  if [ -n "$gate_bin" ] && ! gate_src_strict "$gate_bin"; then
    die "gate binary $gate_bin is not a regular executable file (it must be a regular, non-symlink, executable file; fetch it with scripts/rsi/gate-fetch.sh spawn-gate and pass its path as the fifth argument)"
  fi
  if [ -n "$gate_x86" ] && ! gate_src_strict "$gate_x86"; then
    die "--gate-linux-x86_64 path $gate_x86 is not a regular executable file (it must be a regular, non-symlink, executable file fetched with scripts/rsi/gate-fetch.sh --platform linux-x86_64 spawn-gate)"
  fi
  if [ -n "$gate_arm" ] && ! gate_src_strict "$gate_arm"; then
    die "--gate-linux-aarch64 path $gate_arm is not a regular executable file (it must be a regular, non-symlink, executable file fetched with scripts/rsi/gate-fetch.sh --platform linux-aarch64 spawn-gate)"
  fi
  valid_name "$name"
  commit=$(git --git-dir="$git_dir" rev-parse --verify --quiet "$commit^{commit}") ||
    die "no commit $3 in $git_dir"
  local final=$dir/$name-$commit
  lock "$name"
  # The primary is the plain <name>-<commit> generation. A same-commit build
  # that supplies a gate the primary does not carry strictly publishes a
  # content-addressed <name>-<commit>-<gate8> generation (or a .g<N>
  # fallback) and NEVER renames or mutates the primary: readers still on the
  # live pointer keep using the intact old tree for the whole rebuild (Codex
  # R3 P1 #2).
  local target=""
  # Codex R4 P1 #2a: first look for ANY surviving complete read-only
  # generation of this commit that already satisfies the request (active ->
  # .prev -> newest matching). The plain primary may already have been pruned
  # by later switches while a content-addressed <commit>-<gate8> generation
  # survives as current/previous; reusing it avoids recreating the primary
  # (and any duplicate/`.prev` rotation).
  local reused
  reused=$(find_surviving_generation "$name" "$commit" "$gate_bin" "$gate_x86" "$gate_arm")
  if [ -n "$reused" ]; then
    if [ -z "$gate_x86$gate_arm" ]; then
      # Historical legacy-only wording, kept byte-stable for the suite's
      # reuse assertions.
      if [ "$reused" = "$name-$commit" ]; then
        if [ -n "$gate_bin" ]; then
          say "$name-$commit is already built with the supplied bin/spawn-gate"
        else
          say "$name-$commit is already built"
        fi
      else
        say "$reused is already built with the supplied bin/spawn-gate"
      fi
    else
      say "$reused is already built with the supplied gate set (bin/spawn-gate${gate_bin:+ legacy}${gate_x86:+ linux-x86_64}${gate_arm:+ linux-aarch64})"
    fi
    write_pin "$dir/$reused" || die "failed to write the build pin for $reused"
    printf '%s\n' "$dir/$reused"
    return
  fi
  # No reusable survivor. Resolve the publish target. When the plain primary
  # path carries a .controller naming this commit it is the existing primary:
  # a gate request its read-only bytes do not satisfy publishes a NEW
  # content-addressed generation beside it and never mutates the primary
  # (Codex R3 P1 #2). A writable primary root cannot be a reuse target (R4
  # P1 #3); the same fresh-generation path publishes a proper read-only tree
  # and leaves the anomalous directory untouched.
  if [ -f "$final/.controller" ] && [ "$(cat "$final/.controller")" = "$commit" ]; then
    if [ -z "$gate_bin$gate_x86$gate_arm" ]; then
      die "$final has the commit's .controller but no read-only root to reuse: look at it and remove or repair it"
    fi
    target=$(generation_target "$name" "$commit" "$gate_bin" "$gate_x86" "$gate_arm")
    if [ -f "$target/.controller" ] &&
      generation_gate_ok "$target" "$gate_bin" "$gate_x86" "$gate_arm" &&
      generation_readonly "$target"; then
      if [ -z "$gate_x86$gate_arm" ]; then
        say "$(basename "$target") is already built with the supplied bin/spawn-gate"
      else
        say "$(basename "$target") is already built with the supplied gate set"
      fi
      write_pin "$target" || die "failed to write the build pin for $target"
      printf '%s\n' "$target"
      return
    fi
    if [ -z "$gate_x86$gate_arm" ]; then
      say "$name-$commit exists but its bin/spawn-gate is missing, not a regular non-symlink executable, differs from the supplied gate, or its root is writable: publishing fresh generation $(basename "$target") while keeping $name-$commit intact"
    else
      say "$name-$commit exists but its installed gate set does not satisfy the request (a requested platform slot is missing, non-strict or differs, or its root is writable): publishing fresh generation $(basename "$target") while keeping $name-$commit intact"
    fi
  else
    if [ -e "$final" ] || [ -L "$final" ]; then
      die "$final exists but is not a complete controller (no .controller naming $commit): look at it and remove it"
    fi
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
  local tmp
  tmp=$(mktemp -d "$dir/.$name-$commit.tmp.XXXXXX")
  # shellcheck disable=SC2064
  trap "remove_tree '$tmp'" EXIT
  # Codex CR P1 #3: every build step must propagate failure explicitly. The
  # update dispatch captures build's stdout in `built=$(build ...)`; bash
  # clears errexit for the function body in that command-substitution
  # context, so a bare failing pipeline/install could otherwise be followed
  # by the success log, .controller, rename and activation. Each critical
  # step below therefore has an explicit `|| die`.
  if ! git --git-dir="$git_dir" archive "$commit" | tar -x -C "$tmp"; then
    die "failed to extract commit $commit from $git_dir into staging $tmp (git archive | tar)"
  fi
  # Codex CR P1 #4: git archive can carry a symbolic link at bin (or a
  # non-directory bin). `mkdir -p` would accept a symlink whose target is a
  # directory and the slot installs would then write THROUGH it, escaping
  # the staging tree. Reject that before any install.
  if [ -L "$tmp/bin" ]; then
    die "commit $commit supplies bin as a symbolic link -> $(readlink "$tmp/bin" 2>/dev/null || echo '?'); refusing to install gate slots through a staging symlink"
  fi
  if [ -e "$tmp/bin" ] && [ ! -d "$tmp/bin" ]; then
    die "commit $commit supplies bin as a non-directory ($(LC_ALL=C stat -c '%F' -- "$tmp/bin" 2>/dev/null || echo unknown)); refusing to install gate slots there"
  fi
  # The exact generated slot destinations are created solely by the gated
  # install step from validated gate sources. An archive-supplied entry at
  # any of those paths (regular file, directory or symlink) is rejected so
  # no archived bytes can pre-seed or redirect a slot.
  for archived_slot in bin/spawn-gate bin/spawn-gate-linux-x86_64 bin/spawn-gate-linux-aarch64; do
    if [ -e "$tmp/$archived_slot" ] || [ -L "$tmp/$archived_slot" ]; then
      die "commit $commit already supplies $archived_slot in the archive; generated gate slots must be installed from the validated gate sources, never taken from the archived tree"
    fi
  done
  # CR round 2 P1 #4: the archive must not supply the staging marker paths
  # either. An archive-supplied .controller/.deps/.controller-slots that is a
  # symlink (or any other non-regular entry) would be followed by the marker
  # writes below, redirecting the commit/deps/slot-manifest marker OUTSIDE the
  # staging tree (for example onto the live generation's .controller). The
  # build writes all markers itself only after gate verification, so any
  # archive-supplied entry at these paths is rejected here, before any write
  # can be redirected.
  for archived_marker in .controller .deps .controller-slots; do
    if [ -e "$tmp/$archived_marker" ] || [ -L "$tmp/$archived_marker" ]; then
      die "commit $commit already supplies $archived_marker in the archive; the build writes its own staging markers and an archive-supplied marker could redirect writes outside staging"
    fi
  done
  if [ -n "$modules" ]; then
    [ -d "$tmp/web" ] || die "$commit has no web/ for $modules"
    [ ! -e "$tmp/web/node_modules" ] || die "$commit tracks web/node_modules"
    copy_modules "$modules" "$tmp/web/node_modules" ||
      die "failed to copy node_modules into staging $tmp/web/node_modules"
  fi
  if [ -n "$gate_bin$gate_x86$gate_arm" ]; then
    # The controller's gate set, from the owner-pinned release assets (or
    # test doubles). install -T forces the exact destination path (never a
    # directory target); 0755 is set explicitly and the set_mode a-w pass
    # below makes every slot 0555 (read-only, executable) like every script
    # in the tree. The legacy fifth positional is the host-native
    # bin/spawn-gate; the two flags add the closed per-arch slots the
    # gate-bin.sh resolver prefers on the matching kernel.
    mkdir -p -- "$tmp/bin" || die "cannot create staging bin directory $tmp/bin"
    if [ -n "$gate_bin" ]; then
      install -T -m 0755 -- "$gate_bin" "$tmp/bin/spawn-gate" ||
        die "failed to install legacy gate slot bin/spawn-gate from $gate_bin"
      say "installed bin/spawn-gate from $gate_bin"
    fi
    if [ -n "$gate_x86" ]; then
      install -T -m 0755 -- "$gate_x86" "$tmp/bin/spawn-gate-linux-x86_64" ||
        die "failed to install x86_64 named slot bin/spawn-gate-linux-x86_64 from $gate_x86"
      say "installed bin/spawn-gate-linux-x86_64 from $gate_x86"
    fi
    if [ -n "$gate_arm" ]; then
      install -T -m 0755 -- "$gate_arm" "$tmp/bin/spawn-gate-linux-aarch64" ||
        die "failed to install aarch64 named slot bin/spawn-gate-linux-aarch64 from $gate_arm"
      say "installed bin/spawn-gate-linux-aarch64 from $gate_arm"
    fi
    # CR round 2 P1 #4/#3 ordering: verify every requested slot immediately
    # after its install, BEFORE the .controller/.deps staging markers are
    # written and before the whole-tree set_mode a-w pass. Each slot is locked
    # a-w first (install left it 0755); staged_gate_slot_verified then proves
    # a regular non-symlink executable with no write bits and byte equality
    # with the validated source. A failure aborts here: the EXIT trap removes
    # the stage, no staging marker exists yet, no generation is renamed and
    # update never activates.
    for verify_rel in bin/spawn-gate bin/spawn-gate-linux-x86_64 bin/spawn-gate-linux-aarch64; do
      case "$verify_rel" in
        bin/spawn-gate) verify_src=$gate_bin ;;
        bin/spawn-gate-linux-x86_64) verify_src=$gate_x86 ;;
        *) verify_src=$gate_arm ;;
      esac
      [ -n "$verify_src" ] || continue
      chmod a-w -- "$tmp/$verify_rel" ||
        die "failed to lock staged gate slot $verify_rel read-only before verification"
      staged_gate_slot_verified "$tmp" "$verify_rel" "$verify_src" ||
        die "early gate verification failed for $verify_rel before writing staging markers; no generation was published and the active controller was not changed"
    done
  fi
  printf '%s\n' "$commit" >"$tmp/.controller" ||
    die "failed to write $tmp/.controller"
  if [ -n "$sha" ]; then
    printf '%s\n' "$sha" >"$tmp/.deps" ||
      die "failed to write $tmp/.deps"
  fi
  # Issue #534: record the build-time expected controller slot set with each
  # installed slot's size and full SHA-256. Written from the staged slots
  # after the early strict verification and before the whole-tree a-w pass,
  # so the published generation carries the record verify and reuse compare
  # against. A failure here aborts before the rename (the EXIT trap removes
  # the stage); no generation is published without its slot record.
  write_slot_manifest "$tmp" "$commit" "$gate_bin" "$gate_x86" "$gate_arm" ||
    die "failed to write the .controller-slots build record in $tmp"
  # Codex R4 P1 #3: make the whole stage — the staging root included —
  # read-only BEFORE the rename. The rename needs write+execute only on the
  # parent directory ($dir), never on $tmp itself; the EXIT trap's
  # remove_tree re-adds u+w to the stage before rm. There is therefore no
  # post-rename writable window and no post-mv chmod a-w pass: the target
  # root already has zero write bits when build prints it, which is exactly
  # what generation_readonly tests.
  set_mode "$tmp" a-w || die "failed to lock staging tree $tmp read-only"
  # The requested gate slots were already verified immediately after install
  # (CR round 2 P1 #4: before the .controller/.deps marker writes and before
  # this whole-tree read-only pass; each slot was chmod a-w individually).
  # This pass locks every remaining tree entry; the verified slots stay 0555
  # and their bytes are untouched by chmod.
  # One rename publishes the complete generation at its final name. The
  # target is guaranteed absent (the primary for a first build, or a fresh
  # generation name from generation_target); no live directory is ever
  # renamed or removed here, so a killed build leaves only the EXIT-trapped
  # stage and the generations readers are already using.
  baseline_smoke_check "$tmp"
  mv -T -- "$tmp" "$target" ||
    die "failed to publish $target from staging $tmp; the active controller was not changed"
  trap - EXIT
  write_pin "$target" || die "failed to write the build pin for $target"
  if [ "$target" = "$final" ]; then
    say "built $name-$commit"
  else
    say "built generation $(basename "$target") for $name-$commit"
  fi
  printf '%s\n' "$target"
}

# activate <name> <built-directory>: point <name> at a generation `build`
# printed (an absolute path or a basename inside $dir). The pointer switch is
# one atomic symlink rename (the new link is made beside the old and
# `mv -T` renamed over it; `ln -sfn` alone is unlink + symlink and would
# leave a dangling window); the generation it replaces becomes <name>.prev.
# A new target passes baseline_smoke_check first (a generation built
# elsewhere or before it was checked too); a failure leaves both links as
# they were.
# Then the generation-aware cleanup and the deps pointer/prune run.
activate() {
  local name=$1 built=$2 target
  valid_name "$name"
  case "$built" in
    /*) target=${built##*/} ;;
    *) target=$built ;;
  esac
  # A generation basename is <name>-<commit> with optional gate suffixes.
  case "$target" in
    "$name-"*) ;;
    *) die "activate target '$built' is not a generation of controller $name" ;;
  esac
  lock "$name"
  [ -f "$dir/$target/.controller" ] && [ -n "$(cat "$dir/$target/.controller")" ] ||
    die "$dir/$target is not a built controller generation (no .controller): deploy/controller.sh build first"
  local current=""
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  if [ -e "$dir/$name" ] && [ ! -L "$dir/$name" ]; then
    die "$dir/$name exists and is not a symlink"
  fi
  if [ "$current" = "$target" ]; then
    say "$name is already $target"
  else
    # switch's rollback to an already built generation is not re-judged: a
    # rollback must never wait on the smoke's spawn binary.
    [ "${3-}" = rollback ] || baseline_smoke_check "$dir/$target"
    if [ -n "$current" ]; then
      ln -sfn "$current" "$dir/.$name.prev.new"
      mv -T "$dir/.$name.prev.new" "$dir/$name.prev"
    fi
    ln -sfn "$target" "$dir/.$name.new"
    mv -T "$dir/.$name.new" "$dir/$name"
    say "$name -> $target${current:+ (was $current)}"
  fi
  # The pointer now names the target: only after the atomic swap may THIS
  # deploying process's build->activate marker (<target>.<pin_pid>) be
  # cleared (Codex R4 P1 #1; Codex R5 P1 #1 narrows it to the exact owner
  # marker). Markers of other live owners on the same target, and markers of
  # other generations such as <target>.g<N>.<pid>, are left in place and
  # keep those generations protected through cleanup below.
  clear_pins "$target"
  cleanup "$name"
  local sha=''
  if [ -f "$dir/$target/.deps" ]; then sha=$(cat "$dir/$target/.deps"); fi
  deps_point "$name" "$sha"
  deps_prune "$name"
}

# switch <name> <commit>: point <name> at a generation of the full commit,
# resolving the commit to the best surviving path (Codex R4 P1 #2b):
#   1. the exact primary <name>-<commit>;
#   2. <name>.prev when its .controller names <commit> (the previous pointer
#      may name a content-addressed gate generation whose primary was GC'd);
#   3. the current <name> link target when its .controller names <commit>;
#   4. the newest surviving read-only <name>-<commit>-<gate8>[.g<N>] gen.
# Fails when no generation of the commit survives; the controller stays put.
switch() {
  local name=$1 commit=$2 target="" prev_base cur_base
  valid_name "$name"
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || die "switch takes a full commit id, not $commit"
  lock "$name"
  local primary=$name-$commit
  if generation_complete "$dir/$primary" "$commit"; then
    target=$primary
  elif [ -L "$dir/$name.prev" ] && prev_base=$(readlink "$dir/$name.prev") &&
    generation_complete "$dir/$prev_base" "$commit"; then
    target=$prev_base
  elif [ -L "$dir/$name" ] && cur_base=$(readlink "$dir/$name") &&
    generation_complete "$dir/$cur_base" "$commit"; then
    target=$cur_base
  else
    target=$(newest_commit_generation "$name" "$commit")
  fi
  [ -n "$target" ] ||
    die "no built generation of $name for commit $commit (build it with deploy/controller.sh build $name <git-dir> $commit)"
  activate "$name" "$target" rollback
}

cleanup() {
  local name=$1 keep_current="" keep_prev="" entry base
  # A gc may run for a name that has a built generation but no active pointer
  # yet (the build->activate pin window, Codex R4 P1 #1): readlink on the
  # absent link must yield an empty keep-set, not abort under set -e.
  [ -L "$dir/$name" ] && keep_current=$(readlink "$dir/$name") || true
  [ -L "$dir/$name.prev" ] && keep_prev=$(readlink "$dir/$name.prev") || true
  # Sweep dead-owner pin markers first (gc and activate paths both run
  # cleanup under the per-name lock); live pins then protect their gens.
  prune_pins
  for entry in "$dir/$name"-* "$dir/.$name"-*.tmp.*; do
    [ -e "$entry" ] || continue
    base=${entry##*/}
    case $base in
    "$name-"[0-9a-f]*)
      # Primary <name>-<40hex>, or a same-commit gate generation
      # <name>-<40hex>-<8hex> with an optional collision .g<N>.
      [[ ${base#"$name-"} =~ ^[0-9a-f]{40}(-[0-9a-f]{8}(\.g[0-9]+)?)?$ ]] || continue
      ;;
    ".$name-"*.tmp.*) ;;
    *) continue ;;
    esac
    [ "$base" = "$keep_current" ] || [ "$base" = "$keep_prev" ] && continue
    if pin_live_for "$base"; then
      say "kept $base: a build->activate pin names a live deployment pid"
      continue
    fi
    if in_use "$entry"; then
      say "kept $base: a process still uses it"
      continue
    fi
    if judged "$entry"; then
      say "kept $base: $judged_why"
      continue
    fi
    remove_tree "$entry"
    say "removed $base"
  done
}

# list <name>: print every built generation of <name> as
# "<role>\t<basename>\tcommit=<sha>\tgate=<legacy-sha16|-|symlink>[;x86_64=<...>;aarch64=<...>]".
# The commit is read from .controller (written last by build); the 40-hex
# prefix of the directory name is the fallback. Roles mark the current and
# previous links. The fourth tab field stays a single `gate=...` value with
# the per-arch slot summaries appended after semicolons, so existing
# four-field TSV consumers keep working.
list_generations() {
  local name=$1 current="" prev="" entry base commit gate role found=0
  local sum_x86 sum_arm
  valid_name "$name"
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  [ -L "$dir/$name.prev" ] && prev=$(readlink "$dir/$name.prev")
  for entry in "$dir/$name"-*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    base=${entry##*/}
    [[ ${base#"$name-"} =~ ^[0-9a-f]{40}(-[0-9a-f]{8}(\.g[0-9]+)?)?$ ]] || continue
    found=1
    if [ -f "$entry/.controller" ]; then
      commit=$(cat "$entry/.controller")
    else
      commit=${base#"$name-"}
      commit=${commit:0:40}
    fi
    role=generation
    [ "$base" = "$current" ] && role=current
    [ "$base" = "$prev" ] && role="$role,prev"
    gate=-
    if [ -L "$entry/bin/spawn-gate" ]; then
      gate=symlink
    elif [ -f "$entry/bin/spawn-gate" ]; then
      gate=$(gate_sha "$entry/bin/spawn-gate" 2>/dev/null | cut -c1-16) || gate=unreadable
    fi
    sum_x86=$(gate_slot_summary "$entry" bin/spawn-gate-linux-x86_64)
    sum_arm=$(gate_slot_summary "$entry" bin/spawn-gate-linux-aarch64)
    gate="$gate;x86_64=$sum_x86;aarch64=$sum_arm"
    printf '%s\t%s\tcommit=%s\tgate=%s\n' "$role" "$base" "$commit" "$gate"
  done
  [ "$found" = 1 ] || say "no generations for $name under $dir"
}

# verify <name>: fail unless the active symlink resolves to a complete built
# generation whose .controller names a full commit and whose every installed
# gate slot is the strict non-symlink regular executable the installer
# creates. The legacy slot bin/spawn-gate is reported with its full SHA-256
# when present (the historical output line is preserved for legacy-only
# generations); a generation built without any gate (the 4-arg build form)
# prints the "(no bin/spawn-gate: 4-arg build form)" note. Each platform slot
# present is strictly checked and reported as gate-linux-<arch>-sha256=<full>.
# A present-but-invalid platform slot is a hard failure naming the slot.
#
# Issue #534: a generation carrying .controller-slots (every build since
# the slot manifest landed) is verified against that build-time record in
# both directions — every recorded slot must be present, strict and
# byte-identical in size/SHA-256, and every canonical slot installed must be
# recorded. The output fields and order are unchanged. A generation without
# the marker (pre-#534, legacy single-slot generations) runs the historical
# present-slot checks below, so old generations stay verifiable.
verify() {
  local name=$1 target commit line installed want arch
  local gen rel size sha have i
  valid_name "$name"
  [ -L "$dir/$name" ] || die "$dir/$name is not a symlink: no active controller for $name"
  target=$(readlink "$dir/$name")
  [ -f "$dir/$target/.controller" ] || die "active generation $target has no .controller"
  commit=$(cat "$dir/$target/.controller")
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || die "active generation $target has a bad .controller: $commit"
  line="verify $name -> $target commit=$commit"
  gen=$dir/$target
  if [ -f "$gen/.controller-slots" ]; then
    parse_slot_manifest "$gen/.controller-slots" "$commit" ||
      die "active generation $target has an invalid or inconsistent .controller-slots record"
    for i in "${!META_RELS[@]}"; do
      rel=${META_RELS[$i]}
      size=${META_SIZES[$i]}
      sha=${META_SHAS[$i]}
      installed=$gen/$rel
      if [ -L "$installed" ] || [ ! -f "$installed" ] || [ ! -x "$installed" ]; then
        die "active generation $target: $rel is not a regular non-symlink executable"
      fi
      have=$(LC_ALL=C stat -c %s -- "$installed" 2>/dev/null) ||
        die "cannot stat $installed"
      [ "$have" = "$size" ] ||
        die "active generation $target: $rel size $have does not match the build-time record $size"
      want=$(gate_sha "$installed") || die "cannot hash $installed"
      [ "$want" = "$sha" ] ||
        die "active generation $target: $rel SHA-256 does not match the build-time .controller-slots record (tampered or incomplete)"
      case "$rel" in
        "$SLOT_REL_LEGACY") line="$line gate-sha256=$sha" ;;
        "$SLOT_REL_X86_64") line="$line gate-linux-x86_64-sha256=$sha" ;;
        "$SLOT_REL_AARCH64") line="$line gate-linux-aarch64-sha256=$sha" ;;
      esac
    done
    for rel in "$SLOT_REL_LEGACY" "$SLOT_REL_X86_64" "$SLOT_REL_AARCH64"; do
      if { [ -e "$gen/$rel" ] || [ -L "$gen/$rel" ]; } && ! meta_records_rel "$rel"; then
        die "active generation $target: $rel is installed but absent from the build-time .controller-slots record"
      fi
    done
    if [ "${#META_RELS[@]}" -eq 0 ]; then
      line="$line (no bin/spawn-gate: 4-arg build form)"
    fi
    printf '%s\n' "$line"
    return 0
  fi
  installed=$gen/bin/spawn-gate
  if [ -e "$installed" ] || [ -L "$installed" ]; then
    [ ! -L "$installed" ] && [ -f "$installed" ] && [ -x "$installed" ] ||
      die "active generation $target: bin/spawn-gate is not a regular non-symlink executable"
    want=$(gate_sha "$installed") || die "cannot hash $installed"
    line="$line gate-sha256=$want"
  else
    line="$line (no bin/spawn-gate: 4-arg build form)"
  fi
  for arch in linux-x86_64 linux-aarch64; do
    installed=$gen/bin/spawn-gate-$arch
    if [ -e "$installed" ] || [ -L "$installed" ]; then
      [ ! -L "$installed" ] && [ -f "$installed" ] && [ -x "$installed" ] ||
        die "active generation $target: bin/spawn-gate-$arch is not a regular non-symlink executable"
      want=$(gate_sha "$installed") || die "cannot hash $installed"
      line="$line gate-$arch-sha256=$want"
    fi
  done
  printf '%s\n' "$line"
}

# gc <name>: prune generations neither the current nor the previous target
# names, honoring the same /proc holder and judging pins as the automatic
# cleanup after activate/switch.
gc() {
  local name=$1
  valid_name "$name"
  lock "$name"
  cleanup "$name"
}

[ $# -ge 1 ] || usage
verb=$1
shift
case $verb in
build)
  parse_build_args "$@"
  [ "${#BUILD_POS[@]}" -ge 3 ] && [ "${#BUILD_POS[@]}" -le 5 ] || usage
  build "${BUILD_POS[@]}"
  ;;
activate)
  [ $# -eq 2 ] || usage
  activate "$@"
  ;;
switch)
  [ $# -eq 2 ] || usage
  switch "$@"
  ;;
update)
  parse_build_args "$@"
  [ "${#BUILD_POS[@]}" -ge 3 ] && [ "${#BUILD_POS[@]}" -le 5 ] || usage
  # A commit with a root pnpm-lock.yaml needs its deps tree first: install it
  # when this is the first update to that lockfile (the owner's procedure is
  # allowed the network), and refuse rather than switch to a controller the
  # gate cannot build. The positional slots are name git-dir commit ...
  sha=$(deps_sha "${BUILD_POS[1]}" "${BUILD_POS[2]}")
  if [ -n "$sha" ] && [ ! -f "$deps/${BUILD_POS[0]}/$sha/.deps" ]; then
    deps "${BUILD_POS[0]}" "${BUILD_POS[1]}" "${BUILD_POS[2]}" >/dev/null
  fi
  # build prints the absolute directory it published or reused, which may be
  # a <commit>-<gate8> generation; activate takes that path directly.
  # Codex CR P1 #3: `built=$(build ...)` runs build in a command-substitution
  # context where bash clears errexit for the function body; build now
  # propagates every critical failure with explicit `|| die` (which exits the
  # substitution non-zero), and the assignment itself is guarded here so a
  # failed or empty build can never reach activate and switch the live
  # controller to a generation whose slot install failed.
  built=$(build "${BUILD_POS[@]}") ||
    die "controller update: build failed for ${BUILD_POS[0]} at ${BUILD_POS[2]}; the active controller was not changed"
  [ -n "$built" ] ||
    die "controller update: build printed no generation path for ${BUILD_POS[0]}; the active controller was not changed"
  activate "${BUILD_POS[0]}" "$built"
  ;;
list)
  [ $# -eq 1 ] || usage
  list_generations "$1"
  ;;
verify)
  [ $# -eq 1 ] || usage
  verify "$1"
  ;;
gc)
  [ $# -eq 1 ] || usage
  gc "$1"
  ;;
deps)
  [ $# -eq 3 ] || usage
  deps "$@"
  ;;
deps-prune)
  [ $# -eq 1 ] || usage
  valid_name "$1"
  lock "$1"
  deps_prune "$1"
  ;;
path)
  [ $# -eq 1 ] || usage
  valid_name "$1"
  printf '%s\n' "$dir/$1"
  ;;
*) usage ;;
esac
