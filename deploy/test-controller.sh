#!/usr/bin/env bash
# deploy/controller.sh against a scratch live directory and a scratch repo;
# nothing live is touched.
#
#   deploy/test-controller.sh
#
# Covered: a build is the commit's tree, read-only, with web/node_modules
# copied in (and refused when installed from another lockfile); the optional
# fifth gate-bin argument installs bin/spawn-gate (bytes, exec bit, mode 555
# after the read-only pass, direct execution; a 5-arg update with an empty
# modules argument; refusal of a 0644 file, a directory and a missing path
# before any temp directory is made); a 4-arg build followed by a 5-arg
# build of the SAME commit upgrades the existing revision (strict
# non-symlink regular-file SHA-256 match reuses; missing/different/symlink
# gate triggers an atomic rebuild with backup and rollback); the switch
# is atomic (a reader resolving the symlink in a loop never misses, while
# the same loop over unlink-then-symlink does); a process holding the previous
# controller (a running script, a working directory, an open file) keeps
# reading that commit's files across two switches, and its controller is
# kept while it runs and removed at the next switch after, also when the
# live directory is reached through a symlink (/proc names physical paths:
# issue #16, item 2); only the current
# and previous controllers remain otherwise; a leftover half build is
# removed; build and switch run again change nothing.
#
# TEST_CONTROLLER_SCRIPT=<path> runs that script instead of the checkout's.
set -euo pipefail

repo=$(git rev-parse --show-toplevel)
script=${TEST_CONTROLLER_SCRIPT:-$repo/deploy/controller.sh}

failures=0
pass() { printf 'ok   %s\n' "$*"; }
fail() { printf 'FAIL %s\n' "$*"; failures=$((failures + 1)); }
check() { # check <description> <command...>
  local what=$1
  shift
  if "$@"; then pass "$what"; else fail "$what"; fi
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/spawn-controller-test.XXXXXX")
holders=()
cleanup() {
  for pid in "${holders[@]}"; do kill "$pid" 2>/dev/null || true; done
  chmod -R u+w "$scratch" 2>/dev/null || true
  rm -rf "$scratch"
}
trap cleanup EXIT

export SPAWN_LIVE=$scratch/live
mkdir -p "$SPAWN_LIVE"
dir=$SPAWN_LIVE/controllers
ctl() { bash "$script" "$@"; }

# The scratch repo: commits A..D, each naming itself in rsi/scenarios/which
# and in a script that sleeps first (a gate in the middle of its run).
src=$scratch/src
git init -q "$src"
commit() {
  mkdir -p "$src/rsi/scenarios" "$src/scripts" "$src/web"
  echo "$1" >"$src/rsi/scenarios/which"
  printf '#!/bin/sh\nwhile [ ! -e "$1" ]; do sleep 0.1; done\necho "ran %s"\ncat "$(dirname "$0")/../rsi/scenarios/which"\n' "$1" >"$src/scripts/gate.sh"
  echo "lockfile v1" >"$src/web/pnpm-lock.yaml"
  git -C "$src" add -A
  git -C "$src" -c user.name=t -c user.email=t@t commit -q -m "$1"
  git -C "$src" rev-parse HEAD
}
A=$(commit A)
B=$(commit B)
C=$(commit C)
D=$(commit D)
git_dir=$src/.git

modules=$scratch/node_modules
mkdir -p "$modules/.pnpm" "$modules/.bin"
echo "lockfile v1" >"$modules/.pnpm/lock.yaml"
echo "tool v1" >"$modules/.bin/tool"

echo "== build"
out=$(ctl build spawn "$git_dir" "$A" "$modules" 2>"$scratch/err")
check "prints the directory" [ "$out" = "$dir/spawn-$A" ]
check "holds the commit's tree" [ "$(cat "$dir/spawn-$A/rsi/scenarios/which")" = A ]
check "names its commit" [ "$(cat "$dir/spawn-$A/.controller")" = "$A" ]
check "web/node_modules is copied in" [ "$(cat "$dir/spawn-$A/web/node_modules/.bin/tool")" = "tool v1" ]
check "the copy is not the source's inodes (reflink or copy here)" \
  [ "$(stat -c %i "$modules/.bin/tool")" != "$(stat -c %i "$dir/spawn-$A/web/node_modules/.bin/tool")" ]

echo "== a filesystem without reflinks: the fallback is a full copy, not hardlinks"
# A PATH shim whose cp fails every --reflink=always attempt, as GNU cp does
# on ext4 ("Operation not supported"), passing other arguments through. The
# fallback must still give the controller its own inodes.
shim=$scratch/cp-shim
mkdir -p "$shim"
real_cp=$(command -v cp)
cat >"$shim/cp" <<SH
#!/bin/sh
for arg in "\$@"; do
  if [ "\$arg" = "--reflink=always" ]; then
    echo "cp: failed to clone: Operation not supported" >&2
    exit 1
  fi
done
exec "$real_cp" "\$@"
SH
chmod +x "$shim/cp"
out=$(PATH="$shim:$PATH" ctl build spawn "$git_dir" "$B" "$modules" 2>"$scratch/err-noreflink")
check "builds when the filesystem makes no reflinks" [ "$out" = "$dir/spawn-$B" ]
check "the fallback copy has its own inodes, not the source's" \
  [ "$(stat -c %i "$modules/.bin/tool")" != "$(stat -c %i "$dir/spawn-$B/web/node_modules/.bin/tool")" ]
check "the fallback copy holds the bytes" \
  [ "$(cat "$dir/spawn-$B/web/node_modules/.bin/tool")" = "tool v1" ]
check "it warns the set is a full copy" grep -q "full copy" "$scratch/err-noreflink"
chmod -R u+w "$dir/spawn-$B"
rm -rf "$dir/spawn-$B"

echo "tool v2" >"$modules/.bin/tool.new" && mv "$modules/.bin/tool.new" "$modules/.bin/tool"
check "a reinstall in the source does not reach it" [ "$(cat "$dir/spawn-$A/web/node_modules/.bin/tool")" = "tool v1" ]
check "a file of the tree is read-only" bash -c '! echo x 2>/dev/null >"$1"' _ "$dir/spawn-$A/rsi/scenarios/which"
check "no file can be added to the tree" bash -c '! touch "$1" 2>/dev/null' _ "$dir/spawn-$A/rsi/scenarios/new.sh"
check "nothing is current before a switch" [ ! -e "$dir/spawn" ]

echo "lockfile v2" >"$modules/.pnpm/lock.yaml"
set +e
ctl build spawn "$git_dir" "$B" "$modules" >/dev/null 2>"$scratch/err"
status=$?
set -e
check "a node_modules installed from another lockfile is refused" [ "$status" -ne 0 ]
check "says so" grep -q "installed from another lockfile" "$scratch/err"
check "and leaves nothing behind" [ -z "$(find "$dir" -maxdepth 1 -name "*$B*")" ]
echo "lockfile v1" >"$modules/.pnpm/lock.yaml"

echo "== the packaged gate binary (build's optional fifth argument)"
# deploy/controller.sh build ... [<web-node-modules>] [<gate-bin>] installs
# the release spawn-gate as bin/spawn-gate. A fake executable stands in for
# the cargo-built binary; the real deploy passes $target/release/spawn-gate.
fake_gate=$scratch/fake-spawn-gate
cat >"$fake_gate" <<'SH'
#!/bin/sh
printf 'fake-spawn-gate-7f3a9c\n'
exit 0
SH
chmod 0755 "$fake_gate"
gate_commit=$(commit GATE-PACK)
gate_out=$(ctl build spawn "$git_dir" "$gate_commit" "$modules" "$fake_gate" 2>"$scratch/err-gate")
check "a build with a gate prints its directory" [ "$gate_out" = "$dir/spawn-$gate_commit" ]
gate_dst=$dir/spawn-$gate_commit/bin/spawn-gate
check "the gate is installed at bin/spawn-gate" [ -f "$gate_dst" ]
check "the installed gate is a regular executable" [ -x "$gate_dst" ]
check "the installed gate keeps the source bytes" cmp -s "$fake_gate" "$gate_dst"
# install sets 0755; the tree-wide a-w pass then strips write bits, leaving
# 0555: read-only like every controller file, execute bits intact.
check "the installed gate is mode 555 after the read-only pass" \
  [ "$(stat -c %a "$gate_dst")" = "555" ]
check "the installed gate runs through its exec bit" \
  bash -c '"$1" | grep -q fake-spawn-gate-7f3a9c' _ "$gate_dst"
check "the build says it installed bin/spawn-gate" grep -q "installed bin/spawn-gate" "$scratch/err-gate"
# The empty fourth argument (no web node_modules) still takes the gate as
# the fifth, through update + switch on a separate name: the spawn/A state
# the switch section below expects is left exactly as it was.
gate_up_commit=$(commit GATE-UPDATE)
ctl update gatepack "$git_dir" "$gate_up_commit" "" "$fake_gate" 2>"$scratch/err-gate-update" >/dev/null
check "a 5-arg update with an empty modules argument builds and switches" \
  [ "$(readlink "$dir/gatepack")" = "gatepack-$gate_up_commit" ]
check "the updated gatepack controller carries an executable bin/spawn-gate through the symlink" \
  [ -x "$dir/gatepack/bin/spawn-gate" ] && cmp -s "$fake_gate" "$dir/gatepack/bin/spawn-gate"
# Refusals, each with a fresh commit: validation is before mktemp, so no
# controller directory or temp build is left behind.
fake_noexec=$scratch/fake-spawn-gate-0644
printf 'not executable\n' >"$fake_noexec"
chmod 0644 "$fake_noexec"
gate_bad_mode_commit=$(commit GATE-BAD-MODE)
set +e
ctl build spawn "$git_dir" "$gate_bad_mode_commit" "$modules" "$fake_noexec" 2>"$scratch/err-gate-bad-mode"
gate_bad_mode_status=$?
set -e
check "a 0644 regular file passed as the gate is refused" [ "$gate_bad_mode_status" -ne 0 ]
check "the 0644 refusal names the regular-executable requirement" \
  grep -q "regular executable file" "$scratch/err-gate-bad-mode"
check "the 0644 refusal leaves no controller directory" [ ! -e "$dir/spawn-$gate_bad_mode_commit" ]
check "the 0644 refusal leaves no temp build directory" \
  [ -z "$(find "$dir" -maxdepth 1 -name ".spawn-$gate_bad_mode_commit.tmp.*" -print -quit)" ]
gate_dir=$scratch/fake-gate-dir
mkdir -p "$gate_dir"
gate_bad_dir_commit=$(commit GATE-BAD-DIR)
set +e
ctl build spawn "$git_dir" "$gate_bad_dir_commit" "$modules" "$gate_dir" 2>"$scratch/err-gate-bad-dir"
gate_bad_dir_status=$?
set -e
check "a directory passed as the gate is refused" [ "$gate_bad_dir_status" -ne 0 ]
check "the directory refusal names the regular-executable requirement" \
  grep -q "regular executable file" "$scratch/err-gate-bad-dir"
check "the directory refusal leaves no controller directory" [ ! -e "$dir/spawn-$gate_bad_dir_commit" ]
gate_missing_commit=$(commit GATE-MISSING)
set +e
ctl build spawn "$git_dir" "$gate_missing_commit" "$modules" "$scratch/does-not-exist-gate" \
  2>"$scratch/err-gate-missing"
gate_missing_status=$?
set -e
check "a missing gate path is refused" [ "$gate_missing_status" -ne 0 ]
check "the missing-gate refusal is named the regular-executable requirement" \
  grep -q "regular executable file" "$scratch/err-gate-missing"
check "the missing-gate refusal leaves no controller directory" [ ! -e "$dir/spawn-$gate_missing_commit" ]

echo "== same-commit gate upgrade (R2 finding 1)"
# A 4-arg build (no gate-bin) of a commit, then a 5-arg build of the SAME
# commit with the gate binary: the early "already built" return used to
# leave the controller without bin/spawn-gate. The fixed build verifies the
# installed gate by strict non-symlink regular-file SHA-256 and rebuilds
# atomically when it is missing or differs.
up_commit=$(commit UPGRADE-GATE)
upg=$dir/upg-$up_commit
up_dst=$upg/bin/spawn-gate
up_gate1=$scratch/upg-gate-1
cat >"$up_gate1" <<'SH'
#!/bin/sh
printf 'upg-gate-bytes-1\n'
exit 0
SH
chmod 0755 "$up_gate1"
ctl build upg "$git_dir" "$up_commit" "" >"$scratch/err-upg-4" 2>"$scratch/err-upg-4"
check "the 4-arg same-commit build has no packaged gate" [ ! -e "$up_dst" ]
up_out=$(ctl build upg "$git_dir" "$up_commit" "" "$up_gate1" 2>"$scratch/err-upg-5a")
check "the same-commit 5-arg build prints the same directory" [ "$up_out" = "$upg" ]
check "the same-commit upgrade installs bin/spawn-gate" [ -f "$up_dst" ] && [ -x "$up_dst" ]
check "the installed gate is a regular non-symlink file" [ ! -L "$up_dst" ] && [ -f "$up_dst" ]
check "the installed gate has the supplied bytes" cmp -s "$up_gate1" "$up_dst"
check "the upgrade installs the gate into the existing revision" grep -q "installed bin/spawn-gate" "$scratch/err-upg-5a"
check "the upgraded tree still names the same commit" [ "$(cat "$upg/.controller")" = "$up_commit" ]
# A repeat 5-arg build with identical bytes must reuse the tree (hash match),
# touching nothing.
before_up=$(find "$upg" -printf '%p %T@\n' | sort)
ctl build upg "$git_dir" "$up_commit" "" "$up_gate1" 2>"$scratch/err-upg-5b"
check "a matching same-commit gate is reused" \
  grep -q "already built with the supplied bin/spawn-gate" "$scratch/err-upg-5b"
after_up=$(find "$upg" -printf '%p %T@\n' | sort)
check "the matching reuse changes no tree mtimes" [ "$before_up" = "$after_up" ]
# A different gate binary for the same commit (a rebuilt spawn-gate) must
# trigger the atomic rebuild and ship the new bytes/hash/mode.
up_gate2=$scratch/upg-gate-2
cat >"$up_gate2" <<'SH'
#!/bin/sh
printf 'upg-gate-bytes-2-different\n'
exit 0
SH
chmod 0755 "$up_gate2"
ctl build upg "$git_dir" "$up_commit" "" "$up_gate2" 2>"$scratch/err-upg-5c"
check "a mismatched gate triggers an atomic rebuild" grep -q "rebuilding it atomically" "$scratch/err-upg-5c"
check "the rebuilt gate has the new bytes" cmp -s "$up_gate2" "$up_dst"
check "the rebuilt gate SHA-256 equals the supplied binary's" \
  [ "$(sha256sum "$up_dst" | awk '{print $1}')" = "$(sha256sum "$up_gate2" | awk '{print $1}')" ]
check "the rebuilt gate is mode 555 after the read-only pass" [ "$(stat -c %a "$up_dst")" = "555" ]
check "the rebuilt tree still names the same commit" [ "$(cat "$upg/.controller")" = "$up_commit" ]
check "no rebuild backup or temp stage remains" \
  [ -z "$(find "$dir" -maxdepth 1 \( -name ".upg-$up_commit.rebuild.tmp.*" -o -name ".upg-$up_commit.tmp.*" \) -print -quit)" ]
# A symlink planted at bin/spawn-gate (a linked or corrupted deploy) fails
# the strict match and is replaced by a regular file from the fresh stage.
chmod -R u+w "$upg"
rm -f "$up_dst"
ln -s /etc/hosts "$up_dst"
ctl build upg "$git_dir" "$up_commit" "" "$up_gate1" 2>"$scratch/err-upg-symlink"
check "a symlink at bin/spawn-gate is rebuilt as a regular file" \
  [ ! -L "$up_dst" ] && [ -f "$up_dst" ] && cmp -s "$up_gate1" "$up_dst"
check "the symlink mismatch says why" \
  grep -q "missing, not a regular non-symlink executable, or differs" "$scratch/err-upg-symlink"
check "the symlink rebuild leaves no backup or temp" \
  [ -z "$(find "$dir" -maxdepth 1 \( -name ".upg-$up_commit.rebuild.tmp.*" -o -name ".upg-$up_commit.tmp.*" \) -print -quit)" ]

echo "== switch"
ctl switch spawn "$A" 2>/dev/null
check "spawn -> spawn-$A" [ "$(readlink "$dir/spawn")" = "spawn-$A" ]
check "the path through it is A's" [ "$(cat "$dir/spawn/rsi/scenarios/which")" = A ]
set +e
ctl switch spawn "$B" 2>"$scratch/err"
status=$?
set -e
check "a commit not built is refused" [ "$status" -ne 0 ]
check "and the controller stays" [ "$(readlink "$dir/spawn")" = "spawn-$A" ]

echo "== the switch is atomic"
ctl build spawn "$git_dir" "$B" "$modules" >/dev/null 2>&1
# reader <file>: resolve the symlink as fast as it can until <file> exists;
# prints how many reads found nothing.
reader() {
  local misses=0
  while [ ! -e "$1" ]; do
    { read -r _ <"$dir/spawn/rsi/scenarios/which"; } 2>/dev/null || misses=$((misses + 1))
  done
  echo "$misses"
}
reader "$scratch/stop-1" >"$scratch/misses-1" &
for _ in $(seq 100); do
  ctl switch spawn "$B" 2>/dev/null
  ctl switch spawn "$A" 2>/dev/null
done
touch "$scratch/stop-1"
wait
check "200 switches under a reader: it never missed (missed $(cat "$scratch/misses-1"))" \
  [ "$(cat "$scratch/misses-1")" = 0 ]
# The same reader over a replace that is not atomic (unlink, then symlink:
# what `ln -sfn` does outside recent GNU coreutils): this test sees a miss.
reader "$scratch/stop-2" >"$scratch/misses-2" &
for _ in $(seq 2000); do
  rm -f "$dir/spawn" && ln -s "spawn-$B" "$dir/spawn"
  rm -f "$dir/spawn" && ln -s "spawn-$A" "$dir/spawn"
done
touch "$scratch/stop-2"
wait
check "the same reader over unlink-then-symlink misses (missed $(cat "$scratch/misses-2")): the check above means something" \
  [ "$(cat "$scratch/misses-2")" -gt 0 ]
ctl switch spawn "$A" 2>/dev/null

echo "== a gate holding the previous controller"
# Three holders of A, each started through the symlink and pinned as the
# integrator and the gate pin it: a script being run (sh keeps it open), a
# working directory, an open file.
sh "$(readlink -f "$dir/spawn/scripts/gate.sh")" "$scratch/go" >"$scratch/gate.out" 2>&1 &
gate=$!
holders+=("$gate")
(cd -P "$dir/spawn/rsi/scenarios" && while [ ! -e "$scratch/go" ]; do sleep 0.1; done && cat which >"$scratch/cwd.out") &
holders+=($!)
held_cwd=$!
(exec 3<"$dir/spawn/rsi/scenarios/which" && while [ ! -e "$scratch/go" ]; do sleep 0.1; done && cat <&3 >"$scratch/fd.out") &
holders+=($!)
held_fd=$!
sleep 0.5
ctl update spawn "$git_dir" "$C" "$modules" 2>/dev/null >/dev/null
ctl update spawn "$git_dir" "$D" "$modules" 2>"$scratch/err" >/dev/null
check "two switches later spawn is D" [ "$(cat "$dir/spawn/rsi/scenarios/which")" = D ]
check "spawn.prev is C" [ "$(readlink "$dir/spawn.prev")" = "spawn-$C" ]
check "A, neither current nor previous, is kept: it is in use" [ -d "$dir/spawn-$A" ]
check "says so" grep -q "kept spawn-$A: a process still uses it" "$scratch/err"
check "B, which nothing uses, is removed" [ ! -e "$dir/spawn-$B" ]
touch "$scratch/go"
wait "$gate" "$held_cwd" "$held_fd"
holders=()
check "the running script finished as A's: $(tr '\n' ' ' <"$scratch/gate.out")" \
  [ "$(cat "$scratch/gate.out")" = "$(printf 'ran A\nA')" ]
check "the working directory still read A's scenarios" [ "$(cat "$scratch/cwd.out")" = A ]
check "the open file still read A's" [ "$(cat "$scratch/fd.out")" = A ]

echo "== a controller a judging names (gate v2 step 2)"
# A gate in a unit of its own may run a second gate of its judging from the
# gate.sh its judging.json pinned, with no process holding the directory in
# between: the judging keeps it; once the judging is gone, the next switch
# removes it. A judging.json that cannot be read keeps it too.
ws=$scratch/ws
mkdir -p "$ws/judgings/0193aa"
held=$(readlink -f "$dir/spawn-$C")
printf '{"kind":"task","gate":"%s/scripts/rsi/gate.sh"}\n' "$held" >"$ws/judgings/0193aa/judging.json"
wctl() { SPAWN_WORKSPACE_ROOT=$ws bash "$script" "$@"; }
wctl update spawn "$git_dir" "$A" "$modules" 2>/dev/null >/dev/null
wctl update spawn "$git_dir" "$B" "$modules" 2>"$scratch/err" >/dev/null
check "C, neither current nor previous, is kept: a judging names it" [ -d "$dir/spawn-$C" ]
check "says so" grep -q "kept spawn-$C: the judging 0193aa runs its gate from it" "$scratch/err"
check "D, which nothing names, is removed" [ ! -e "$dir/spawn-$D" ]
printf 'not json' >"$ws/judgings/0193aa/judging.json"
wctl update spawn "$git_dir" "$A" "$modules" 2>"$scratch/err" >/dev/null
check "a judging.json that cannot be read keeps C" [ -d "$dir/spawn-$C" ]
check "and says why" grep -q "kept spawn-$C: $ws/judgings/0193aa/judging.json cannot be read" "$scratch/err"
# Another judging names only its scenarios there (Supply's, in its own
# controller), with a gate elsewhere: kept as well.
printf '{"kind":"owner","gate":"/elsewhere/gate.sh","scenarios":"%s/rsi/scenarios"}\n' "$held" >"$ws/judgings/0193aa/judging.json"
wctl update spawn "$git_dir" "$B" "$modules" 2>"$scratch/err" >/dev/null
check "a judging whose scenarios lie in C keeps it" [ -d "$dir/spawn-$C" ]
check "and says so" grep -q "kept spawn-$C: the judging 0193aa runs its scenarios from it" "$scratch/err"
rm -rf "$ws/judgings/0193aa"
wctl update spawn "$git_dir" "$A" "$modules" 2>"$scratch/err" >/dev/null
check "C, once its judging is gone, is removed" [ ! -e "$dir/spawn-$C" ]
# Back to the state the next sections expect: D current.
ctl update spawn "$git_dir" "$D" "$modules" 2>/dev/null >/dev/null

echo "== a live directory under a symlink (/home -> /data00/home)"
# Everything names the live directory through the symlink, as on a host
# whose /home is one: the controller script, and the three holders, which
# enter by that path and never resolve the root (the script is pinned to
# its commit's directory, as the gate pins it, by the path under the
# symlink). /proc shows their working directory and files under the
# physical directory.
mkdir -p "$scratch/data00/live"
ln -s data00 "$scratch/home"
linked=$scratch/home/live
lctl() { SPAWN_LIVE=$linked bash "$script" "$@"; }
lctl update spawn "$git_dir" "$A" "$modules" 2>/dev/null >/dev/null
sh "$linked/controllers/spawn-$A/scripts/gate.sh" "$scratch/go-linked" >"$scratch/gate-linked.out" 2>&1 &
gate=$!
holders+=("$gate")
(cd "$linked/controllers/spawn/rsi/scenarios" && while [ ! -e "$scratch/go-linked" ]; do sleep 0.1; done && cat which >"$scratch/cwd-linked.out") &
holders+=($!)
held_cwd=$!
(exec 3<"$linked/controllers/spawn/rsi/scenarios/which" && while [ ! -e "$scratch/go-linked" ]; do sleep 0.1; done && cat <&3 >"$scratch/fd-linked.out") &
holders+=($!)
held_fd=$!
sleep 0.5
check "/proc names the physical path, not the one the holder entered by ($(readlink "/proc/$held_cwd/cwd"))" \
  [ "$(readlink "/proc/$held_cwd/cwd")" = "$(readlink -f "$scratch/data00")/live/controllers/spawn-$A/rsi/scenarios" ]
lctl update spawn "$git_dir" "$B" "$modules" 2>/dev/null >/dev/null
lctl update spawn "$git_dir" "$C" "$modules" 2>"$scratch/err" >/dev/null
check "two switches later spawn is C" [ "$(cat "$linked/controllers/spawn/rsi/scenarios/which")" = C ]
check "A, neither current nor previous, is kept: it is in use" [ -d "$linked/controllers/spawn-$A" ]
check "says so" grep -q "kept spawn-$A: a process still uses it" "$scratch/err"
touch "$scratch/go-linked"
wait "$gate" "$held_cwd" "$held_fd"
holders=()
check "the running script finished as A's: $(tr '\n' ' ' <"$scratch/gate-linked.out")" \
  [ "$(cat "$scratch/gate-linked.out")" = "$(printf 'ran A\nA')" ]
check "the working directory still read A's scenarios" [ "$(cat "$scratch/cwd-linked.out")" = A ]
check "the open file still read A's" [ "$(cat "$scratch/fd-linked.out")" = A ]
lctl update spawn "$git_dir" "$D" "$modules" 2>"$scratch/err" >/dev/null
check "A, no longer used, is removed at the next switch" [ ! -e "$linked/controllers/spawn-$A" ]
check "B, which nothing uses, is removed" [ ! -e "$linked/controllers/spawn-$B" ]

echo "== the cleanup"
mkdir -p "$dir/.spawn-$B.tmp.XXXXXX/rsi" # a build killed halfway
ctl update spawn "$git_dir" "$C" "$modules" 2>"$scratch/err" >/dev/null
check "back to C, D is the previous" \
  bash -c '[ "$(readlink "$1/spawn")" = "spawn-$2" ] && [ "$(readlink "$1/spawn.prev")" = "spawn-$3" ]' _ "$dir" "$C" "$D"
check "A, no longer used, is removed" [ ! -e "$dir/spawn-$A" ]
check "the half build is removed" [ ! -e "$dir/.spawn-$B.tmp.XXXXXX" ]
check "only the current and the previous remain" \
  [ "$(cd "$dir" && find . -mindepth 1 -maxdepth 1 -name 'spawn-*' | sort | tr '\n' ' ')" = "$(printf './spawn-%s ./spawn-%s ' "$C" "$D" | tr ' ' '\n' | sort | grep . | tr '\n' ' ')" ]

echo "== run again"
before=$(cd "$dir" && ls -la --time-style=+%s.%N)
ctl update spawn "$git_dir" "$C" "$modules" 2>"$scratch/err" >/dev/null
check "says it is built and current" \
  bash -c 'grep -q "spawn-$2 is already built" "$1" && grep -q "spawn is already spawn-$2" "$1"' _ "$scratch/err" "$C"
check "nothing changed" [ "$before" = "$(cd "$dir" && ls -la --time-style=+%s.%N)" ]

echo "== another name beside it"
ctl update supply-pa "$git_dir" "$B" 2>/dev/null >/dev/null
check "supply-pa is B, with no node_modules" \
  bash -c '[ "$(cat "$1/supply-pa/rsi/scenarios/which")" = B ] && [ ! -e "$1/supply-pa/web/node_modules" ]' _ "$dir"
check "spawn is untouched" [ "$(readlink "$dir/spawn")" = "spawn-$C" ]

echo "== a deps store (a commit with a pnpm-lock.yaml at its root)"
# A stub pnpm: `install` writes the installed lockfile where pnpm keeps it,
# and a tool a tree runs. A tree holding .pnpm-stub-hardlink makes it import
# as hardlinks, as pnpm's default import method may: the marker is a file of
# the commit, so it survives web-install.sh's `env -i`, which keeps only
# PATH, HOME and LC_ALL (an exported variable would not reach the stub).
pnpm_dir=$scratch/bin
mkdir -p "$pnpm_dir"
cat >"$pnpm_dir/pnpm" <<'SH'
#!/bin/sh
[ "${1-}" = install ] || { echo "stub pnpm: only install" >&2; exit 2; }
# A lifecycle script would run as the owner with network: the install must
# refuse them (controller.sh deps --ignore-scripts).
case " $* " in
*" --ignore-scripts "*) ;;
*)
    echo "stub pnpm: install without --ignore-scripts" >&2
    exit 3
    ;;
esac
[ -f pnpm-lock.yaml ] || { echo "stub pnpm: no pnpm-lock.yaml" >&2; exit 2; }
mkdir -p node_modules/.pnpm node_modules/.bin
cp pnpm-lock.yaml node_modules/.pnpm/lock.yaml
printf 'tool: %s\n' "$(cat pnpm-lock.yaml)" >node_modules/.bin/tool
[ -f .pnpm-stub-hardlink ] && ln pnpm-lock.yaml node_modules/.pnpm/hardlinked
exit 0
SH
chmod +x "$pnpm_dir/pnpm"
export SPAWN_PNPM=$pnpm_dir/pnpm
deps_dir=$SPAWN_LIVE/deps
lock_sha() { sha256sum | cut -d' ' -f1; }
sha_of() { printf '%s\n' "$1" | lock_sha; }
commit_root() { # commit_root <label> <lockfile> [<hardlink-marker>]
  mkdir -p "$src/rsi/scenarios" "$src/scripts" "$src/web"
  echo "$1" >"$src/rsi/scenarios/which"
  printf '#!/bin/sh\nexec cat "$(dirname "$0")/../rsi/scenarios/which"\n' >"$src/scripts/gate.sh"
  printf '%s\n' "$2" >"$src/pnpm-lock.yaml"
  # web-install.sh --strict=supply requires a real pnpm-workspace.yaml and
  # package.json at the root; the packages glob points at a directory the
  # fixture never creates, which the validator skips.
  printf 'packages:\n  - apps/*\n' >"$src/pnpm-workspace.yaml"
  printf '{}\n' >"$src/package.json"
  # A third argument plants the stub-hardlink marker in the commit's tree.
  [ -z "${3-}" ] || printf '%s\n' "$3" >"$src/.pnpm-stub-hardlink"
  git -C "$src" add -A
  git -C "$src" -c user.name=t -c user.email=t@t commit -q -m "$1"
  git -C "$src" rev-parse HEAD
}
E=$(commit_root E "lockfile v1")
F=$(commit_root F "lockfile v2")
G=$(commit_root G "lockfile v3")
H=$(commit_root H "lockfile v4" hardlink)
one=$(sha_of "lockfile v1")
two=$(sha_of "lockfile v2")
three=$(sha_of "lockfile v3")
set +e
ctl build supply-pa "$git_dir" "$E" >/dev/null 2>"$scratch/err"
status=$?
set -e
check "build refuses a commit whose deps tree is not installed" [ "$status" -ne 0 ]
check "and says how to install it" grep -q "controller.sh deps supply-pa" "$scratch/err"
out=$(ctl deps supply-pa "$git_dir" "$E" 2>"$scratch/err")
check "deps prints the tree under the lockfile's hash" [ "$out" = "$deps_dir/supply-pa/$one" ]
check "with the commit's tree" [ "$(cat "$deps_dir/supply-pa/$one/rsi/scenarios/which")" = E ]
check "installed from that lockfile" [ "$(cat "$deps_dir/supply-pa/$one/node_modules/.pnpm/lock.yaml")" = "lockfile v1" ]
check "naming its hash" [ "$(cat "$deps_dir/supply-pa/$one/.deps")" = "$one" ]
check "its files are read-only" bash -c '! echo x 2>/dev/null >>"$1/pnpm-lock.yaml"' _ "$deps_dir/supply-pa/$one"
check "and nothing can be added" bash -c '! touch "$1/node_modules/new" 2>/dev/null' _ "$deps_dir/supply-pa/$one"
ctl deps supply-pa "$git_dir" "$E" >/dev/null 2>"$scratch/err"
check "installing it again changes nothing" grep -q "already installed" "$scratch/err"
check "no current pointer before the switch" [ ! -e "$deps_dir/supply-pa/current" ]
ctl update supply-pa "$git_dir" "$E" >/dev/null 2>&1
check "the controller names its deps tree" [ "$(cat "$dir/supply-pa-$E/.deps")" = "$one" ]
check "current names it" [ "$(readlink "$deps_dir/supply-pa/current")" = "$one" ]
check "a tree built with deps is read-only too" bash -c '! touch "$1/new" 2>/dev/null' _ "$dir/supply-pa-$E"
ctl update supply-pa "$git_dir" "$F" >/dev/null 2>"$scratch/err"
check "a new lockfile is installed by update itself" [ -d "$deps_dir/supply-pa/$two" ]
check "current moves to it" [ "$(readlink "$deps_dir/supply-pa/current")" = "$two" ]
check "the previous controller's tree is kept" [ -d "$deps_dir/supply-pa/$one" ]
# An agent's workspace, built against the first tree, outlives both
# controllers: the workspace's node_modules/.pnpm is a symlink into it.
ws=$SPAWN_LIVE/ws/agent_1
mkdir -p "$ws/node_modules"
ln -s "$deps_dir/supply-pa/$one/node_modules/.pnpm" "$ws/node_modules/.pnpm"
ctl update supply-pa "$git_dir" "$G" >/dev/null 2>"$scratch/err"
check "the first tree, named by no controller now, is kept: a workspace links to it" \
  [ -d "$deps_dir/supply-pa/$one" ]
check "says so" grep -q "kept deps/supply-pa/$one: an agent's workspace still links to it" "$scratch/err"
check "the one only the previous controller names stays" [ -d "$deps_dir/supply-pa/$two" ]
rm -f "$ws/node_modules/.pnpm"
ctl deps-prune supply-pa >/dev/null 2>"$scratch/err"
check "once the workspace is gone, deps-prune removes it" [ ! -e "$deps_dir/supply-pa/$one" ]
check "and keeps the current one" [ -d "$deps_dir/supply-pa/$three" ]
set +e
ctl deps supply-pa "$git_dir" "$H" >/dev/null 2>"$scratch/err"
status=$?
set -e
four=$(sha_of "lockfile v4")
check "a tree pnpm imported as hardlinks is refused" [ "$status" -ne 0 ]
check "says why" grep -q "hardlinked outside it" "$scratch/err"
check "and leaves nothing behind" [ ! -e "$deps_dir/supply-pa/$four" ]

echo
if [ "$failures" -eq 0 ]; then echo "test-controller: all passed"; else
  echo "test-controller: $failures failed"
  exit 1
fi
