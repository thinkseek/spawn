#!/usr/bin/env bash
# The controller: the deployed commit's tree, from which the live system runs
# the gate, its scenarios, the objective backlog and the maintenance script.
# Never the owner's checkout: an owner edit is live only after its deploy.
#
#   deploy/controller.sh build  <name> <git-dir> <commit> [<web-node-modules>] [<gate-bin>]
#   deploy/controller.sh switch <name> <commit>
#   deploy/controller.sh update <name> <git-dir> <commit> [<web-node-modules>] [<gate-bin>]
#   deploy/controller.sh deps   <name> <git-dir> <commit>
#   deploy/controller.sh deps-prune <name>
#   deploy/controller.sh path   <name>
#
# Layout, in $SPAWN_LIVE/controllers (default ~/.local/share/spawn-rsi):
#
#   <name>-<commit>/    one directory per commit: `git archive <commit>`,
#                       read-only (every file and directory but the
#                       node_modules below), with .controller naming the
#                       commit, written last;
#   <name>              symlink to the current one: what everything live names
#                       (the integrator's SPAWN_GATE, the missions' --gate and
#                       --backlog, spawn-maintenance's ExecStart);
#   <name>.prev         symlink to the one before it.
#
# build makes <name>-<commit> unless it is already there (in a temporary
# directory, then one rename: a half-built tree never has the final name).
# switch makes it current: the new symlink is made beside the old one and
# renamed over it (rename(2) is atomic; `ln -sfn` is unlink + symlink, and a
# reader in between would find nothing). update is both.
#
# What holds the previous controller keeps it. A reader resolves the symlink
# once and then reads the directory, not the link: the integrator pins its
# gate and scenarios with canonicalize for each step, a running sh keeps its
# script open, and the gate pins the controller it found. After a switch, a
# controller that is neither <name> nor <name>.prev is removed, unless a
# process still has its working directory, its root or an open file in it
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
# [<gate-bin>], the optional fifth argument of build/update: the release
# `spawn-gate` binary this controller revision runs. When non-empty it must
# be a regular executable file (`[ -f ] && [ -x ]`, validated before any
# temporary directory is made); it is installed as `bin/spawn-gate` with
# mode 0755 before the tree is made read-only, so `set_mode a-w` leaves it
# 0555: read-only like every controller file, still executable. The gate
# resolves `$gate_root/bin/spawn-gate` first, so a deployed controller and
# an unpacked remote controller tarball both run the gate built from the
# same revision instead of a PATH lookup. A fourth argument of `""` keeps
# the no-web-node-modules form while passing the gate as the fifth.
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

usage() { die "usage: deploy/controller.sh build|update <name> <git-dir> <commit> [<web-node-modules>] [<gate-bin>] | switch <name> <commit> | deps <name> <git-dir> <commit> | deps-prune <name> | path <name>"; }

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

# installed_gate_matches <final> <gate-bin>: the already-built controller's
# bin/spawn-gate is a NON-symlink regular executable whose bytes are exactly
# the supplied gate binary's. Returns 0 only on that strict hash match; a
# missing gate, a symlink or other non-regular entry, a non-executable file
# or any byte difference returns 1 so build rebuilds the revision.
installed_gate_matches() {
  local final=$1 gate_bin=$2 installed=$1/bin/spawn-gate want have
  [ ! -L "$installed" ] && [ -f "$installed" ] && [ -x "$installed" ] || return 1
  want=$(gate_sha "$gate_bin") || return 1
  have=$(gate_sha "$installed") || return 1
  [ -n "$want" ] && [ "$want" = "$have" ]
}

# build <name> <git-dir> <commit> [<web-node-modules>] [<gate-bin>]: prints the directory.
build() {
  local name=$1 git_dir=$2 commit=$3 modules=${4-} gate_bin=${5-}
  # Validate the optional gate binary before the lock, a temp directory or
  # any archive work: a non-empty path must name a regular executable file.
  # A directory, a missing path or a non-executable file is refused here so
  # no half controller is ever assembled without its gate.
  if [ -n "$gate_bin" ]; then
    [ -f "$gate_bin" ] && [ -x "$gate_bin" ] ||
      die "gate binary $gate_bin is not a regular executable file (build it with cargo build --release -p spawn-gate and pass its path as the fifth argument)"
  fi
  valid_name "$name"
  commit=$(git --git-dir="$git_dir" rev-parse --verify --quiet "$commit^{commit}") ||
    die "no commit $3 in $git_dir"
  local final=$dir/$name-$commit
  lock "$name"
  local rebuild_existing=0
  if [ -f "$final/.controller" ] && [ "$(cat "$final/.controller")" = "$commit" ]; then
    if [ -z "$gate_bin" ]; then
      say "$name-$commit is already built"
      printf '%s\n' "$final"
      return
    fi
    # A same-commit build that now supplies <gate-bin> must not take the
    # plain "already built" return: a first 4-arg build (or an older deploy)
    # has no bin/spawn-gate, and a rebuilt binary for the same commit may
    # differ. Reuse only when the installed gate is the strict regular
    # non-symlink file with the exact supplied SHA-256; otherwise rebuild
    # the whole revision into a fresh stage and swap it atomically below.
    if installed_gate_matches "$final" "$gate_bin"; then
      say "$name-$commit is already built with the supplied bin/spawn-gate"
      printf '%s\n' "$final"
      return
    fi
    say "$name-$commit exists but its bin/spawn-gate is missing, not a regular non-symlink executable, or differs from the supplied gate: rebuilding it atomically"
    rebuild_existing=1
  else
    [ ! -e "$final" ] || die "$final exists but is not a complete controller (no .controller naming $commit): look at it and remove it"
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
  git --git-dir="$git_dir" archive "$commit" | tar -x -C "$tmp"
  if [ -n "$modules" ]; then
    [ -d "$tmp/web" ] || die "$commit has no web/ for $modules"
    [ ! -e "$tmp/web/node_modules" ] || die "$commit tracks web/node_modules"
    copy_modules "$modules" "$tmp/web/node_modules"
  fi
  if [ -n "$gate_bin" ]; then
    # The controller's gate, from the release build of this revision.
    # install sets 0755 explicitly; the set_mode a-w pass below then makes
    # it 0555 (read-only, executable) like every script in the tree.
    mkdir -p "$tmp/bin"
    install -m 0755 -- "$gate_bin" "$tmp/bin/spawn-gate"
    say "installed bin/spawn-gate from $gate_bin"
  fi
  printf '%s\n' "$commit" >"$tmp/.controller"
  if [ -n "$sha" ]; then printf '%s\n' "$sha" >"$tmp/.deps"; fi
  set_mode "$tmp" a-w
  chmod u+w "$tmp" # the rename below needs only the parent; this keeps rm simple
  if [ "$rebuild_existing" = 1 ]; then
    # Atomic replacement of the complete same-commit tree. The old tree is
    # renamed aside to a unique rebuild-temp name (which switch's cleanup
    # also reaps if this process is killed mid-swap), the fresh stage takes
    # the final name, and the old tree is removed. A failed install rolls the
    # old tree back; the EXIT trap still removes only the unfinished stage.
    local backup
    backup=$(mktemp -d "$dir/.$name-$commit.rebuild.tmp.XXXXXX") && rmdir "$backup" ||
      die "cannot allocate a rebuild backup name under $dir"
    mv -T "$final" "$backup" || die "cannot move the existing controller aside: $final"
    if ! mv -T "$tmp" "$final"; then
      if mv -T "$backup" "$final" 2>/dev/null; then
        die "cannot install the rebuilt controller at $final; the previous tree was restored"
      fi
      die "cannot install the rebuilt controller at $final and rollback failed; the previous tree is kept at $backup"
    fi
    trap - EXIT
    chmod a-w "$final"
    remove_tree "$backup"
    say "rebuilt $name-$commit with the supplied bin/spawn-gate"
  else
    mv -T "$tmp" "$final"
    chmod a-w "$final"
    trap - EXIT
    say "built $name-$commit"
  fi
  printf '%s\n' "$final"
}

# switch <name> <commit>: <name> -> <name>-<commit>, atomically; the one it
# replaces becomes <name>.prev; then the cleanup.
switch() {
  local name=$1 commit=$2
  valid_name "$name"
  [[ $commit =~ ^[0-9a-f]{40}$ ]] || die "switch takes a full commit id, not $commit"
  local target=$name-$commit
  lock "$name"
  [ -f "$dir/$target/.controller" ] && [ "$(cat "$dir/$target/.controller")" = "$commit" ] ||
    die "$dir/$target is not built: deploy/controller.sh build first"
  local current=""
  [ -L "$dir/$name" ] && current=$(readlink "$dir/$name")
  [ -L "$dir/$name" ] || [ ! -e "$dir/$name" ] || die "$dir/$name exists and is not a symlink"
  if [ "$current" = "$target" ]; then
    say "$name is already $target"
  else
    if [ -n "$current" ]; then
      ln -sfn "$current" "$dir/.$name.prev.new"
      mv -T "$dir/.$name.prev.new" "$dir/$name.prev"
    fi
    ln -sfn "$target" "$dir/.$name.new"
    mv -T "$dir/.$name.new" "$dir/$name"
    say "$name -> $target${current:+ (was $current)}"
  fi
  cleanup "$name"
  local sha=''
  if [ -f "$dir/$target/.deps" ]; then sha=$(cat "$dir/$target/.deps"); fi
  deps_point "$name" "$sha"
  deps_prune "$name"
}

cleanup() {
  local name=$1 keep_current keep_prev="" entry base
  keep_current=$(readlink "$dir/$name")
  [ -L "$dir/$name.prev" ] && keep_prev=$(readlink "$dir/$name.prev")
  for entry in "$dir/$name"-* "$dir/.$name"-*.tmp.*; do
    [ -e "$entry" ] || continue
    base=${entry##*/}
    case $base in
    "$name-"[0-9a-f]*) [[ ${base#"$name-"} =~ ^[0-9a-f]{40}$ ]] || continue ;;
    ".$name-"*.tmp.*) ;;
    *) continue ;;
    esac
    [ "$base" = "$keep_current" ] || [ "$base" = "$keep_prev" ] && continue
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

[ $# -ge 1 ] || usage
verb=$1
shift
case $verb in
build)
  if [ $# -lt 3 ] || [ $# -gt 5 ]; then usage; fi
  build "$@"
  ;;
switch)
  [ $# -eq 2 ] || usage
  switch "$@"
  ;;
update)
  if [ $# -lt 3 ] || [ $# -gt 5 ]; then usage; fi
  # A commit with a root pnpm-lock.yaml needs its deps tree first: install it
  # when this is the first update to that lockfile (the owner's procedure is
  # allowed the network), and refuse rather than switch to a controller the
  # gate cannot build.
  sha=$(deps_sha "$2" "$3")
  if [ -n "$sha" ] && [ ! -f "$deps/$1/$sha/.deps" ]; then
    deps "$1" "$2" "$3" >/dev/null
  fi
  built=$(build "$@")
  switch "$1" "${built##*-}"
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
