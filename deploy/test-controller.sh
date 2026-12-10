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
# before any temp directory is made); a 4-arg build -> activate -> 5-arg
# build of the SAME commit publishes a fresh read-only
# <commit>-<gate8> generation while the primary stays 100% intact
# (content-addressed reuse is idempotent; a second gate publishes a second
# generation; a taken name falls back to .g<N>; a symlink at the primary
# gate is never mutated); activate moves the pointer with one atomic swap
# under a reader that never misses; list/verify/gc handle the generations;
# the switch is atomic (a reader resolving the symlink in a loop never
# misses, while the same loop over unlink-then-symlink does); a process holding the previous
# controller (a running script, a working directory, an open file) keeps
# reading that commit's files across two switches, and its controller is
# kept while it runs and removed at the next switch after, also when the
# live directory is reached through a symlink (/proc names physical paths:
# issue #16, item 2); only the current
# and previous controllers remain otherwise; a leftover half build is
# removed; build and switch run again change nothing.
#
# R4 regressions (Codex R4 P1 #1-#3): build stamps
# .pins/<generation-basename>.<deploy-pid> markers so a staged generation
# survives gc while the deploying PID is alive; activate clears the target's
# markers only after the atomic swap; dead-PID markers are pruned. A fresh
# publication has every root write bit cleared BEFORE the rename, and reuse
# requires the root to pass `find -perm /0222` (a writable directory carrying
# .controller is never reused). Same-commit gate generations survive the
# primary's GC via the active -> .prev -> newest-matching survivor scan, and
# switch resolves a commit through primary -> .prev(.controller match) ->
# current -> newest <name>-<commit>-<gate8> generation, failing closed when
# nothing survives.
#
# R5 regressions (Codex R5 P1 #1-#3): activate clears ONLY its own exact
# <generation-basename>.<SPAWN_CONTROLLER_PIN_PID> marker (never a "$base".*
# wildcard that would delete a <base>.g<N>.<other-pid> generation marker or
# another live owner's <base>.<pid> marker); the survivor/switch newest
# comparison uses nanosecond mtimes (stat %.9Y concatenated to an integer) so
# two same-second generations order by sub-second publish time even when the
# older one has the lexicographically later gate8; and generation_target
# treats ANY existing path as occupied and only returns a complete read-only
# gate-matching generation for reuse, so a writable matching plant at the
# content-addressed name advances allocation to .g2 instead of failing mv -T.
#
# R6 regressions (Codex R6 P1 #1 + P2): mtime_ns forces LC_ALL=C on stat so a
# comma decimal LC_NUMERIC (de_DE/fr_FR/es_ES/it_IT) cannot turn %.9Y into
# `sec,frac`, defeat the dot parse, and re-tie same-second generations (the
# ns switch is re-run under a detected comma locale plus a direct mtime_ns
# harness assertion); and the generation-name suffix search is unbounded, so
# planting .g2.. .g12 as occupied leaves .g13 free and a real `ctl build`
# publishes <base>.g13 instead of dying with the old hardcoded cap.
#
# R7 multi-arch gate slots: build accepts --gate-linux-x86_64/
# --gate-linux-aarch64 flags (interspersed with the 3..5 positionals and as
# --flag=value) naming strict regular non-symlink executables installed at
# bin/spawn-gate-linux-<arch> alongside the legacy fifth-positional
# bin/spawn-gate (all mode 0555, byte-identical, executable). A first build
# of a fresh commit lands at the plain primary carrying every supplied slot;
# activate/verify/list report all slot SHA-256s and the list TSV keeps four
# tab fields. Legacy-only requests keep the exact <commit>-<legacy-sha8>
# naming and wording; any platform flag switches the generation suffix to an
# 8-hex fingerprint of a versioned descriptor of the whole requested gate set,
# so a legacy-only and a dual-arch build of one commit get distinct
# generations, a one-arch generation is never reused for a full three-slot
# request (the missing arch is published as a new content-addressed
# generation while the old primary stays intact), identical requests reuse
# idempotently, bad flag paths/modes/symlinks/unknown options/missing values
# are refused before any temp dir, and verify fails closed naming a
# symlinked platform slot.
#
# R8 regressions (Codex CR round 1, P1 #3/#4): the update dispatch captures
# build's stdout in `built=$(build ...)`, a context in which bash clears
# errexit for the build body, so every install / .controller write / chmod /
# rename now has an explicit `|| die`, the update call site guards a failed or
# empty build, and BEFORE mv -T each requested slot is re-verified as a
# regular non-symlink executable read-only (mode has no write bits, has exec
# bits) file whose SHA-256 equals the validated source. PATH shims simulate
# a failing slot install and a wrong-byte install; both must abort update
# with no pointer, no generation and no staging temp. P1 #4: a git archive
# that supplies a symlinked or non-directory bin (a symlink to a directory
# would let mkdir -p and the slot installs write THROUGH the staging tree to
# an outside target), or any archive-supplied bin/spawn-gate{,-linux-*}
# slot path (regular or symlink), is rejected before any install; the
# symlinked-bin case additionally proves no bytes escape to the symlink
# target. A clean all-three-slot update still succeeds and activates.
#
# R9 regressions (round-2 review, P1 #4 + P2 #5): the gate verification
# loop moves EARLY — immediately after the slot installs and a per-slot
# `chmod a-w`, BEFORE the .controller/.deps staging markers are written and
# before the whole-tree a-w pass — with the new
# "early gate verification failed for <rel> before writing staging markers"
# phrase; a sha256sum PATH shim proves the marker is absent when the staged
# slot is hashed and that a forced digest mismatch aborts before any marker
# write/rename. The archive-marker hole is closed by rejecting any
# archive-supplied .controller/.deps entry (symlink or otherwise) before the
# marker writes can redirect them outside staging (both-markers and
# single-marker arms with outside sentinels). Finally write_pin is guarded
# (mkdir/printf failures return 1) and all three call sites propagate it:
# replacing $dir/.pins with a regular file after a good build+activate+update
# makes both build and update fail with empty stdout and pin/build
# diagnostics while the live symlink and the blocker file are unchanged.
#
# R10 regressions (issue #534): every build writes a versioned
# .controller-slots record of the expected slot set with each installed
# slot's size and full SHA-256 (header + commit + labeled TSV records; the
# 4-arg build records the empty set). verify enforces presence, strict
# non-symlink type, size and digest against the record in both directions
# (a recorded slot missing/tampered or the manifest falsified fails closed),
# the reuse/complete predicate rejects a tampered generation and publishes a
# fresh content-addressed one instead, an archive-supplied
# .controller-slots is refused, and a markerless pre-#534 generation keeps
# the historical verify behavior and output.
#
# Issue #677 (baseline smoke): build, update and activate refuse a tree
# whose rsi/scenarios is missing or empty, and one whose check-features.sh
# fails against its registry (a script it names is missing, no spawn to run
# it, a SPAWN_CONTROLLER_SMOKE_TARGET without a registry), leaving both
# links as they were; a matching tree passes all three, and switch's
# rollback is not re-judged.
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
# the standalone release spawn-gate as bin/spawn-gate. A fake executable
# stands in for the fetched binary; the real deploy passes gate-fetch.sh's
# verified absolute path as the fifth argument.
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

echo "== same-commit gate rebuild: gap-free generations (R3 P1 #2)"
# A 4-arg build (no gate-bin) of a commit, activated as the current
# controller, then a 5-arg build of the SAME commit with the gate: the
# rebuild publishes a fresh read-only <commit>-<gate8> generation and leaves
# the active primary 100% intact (no rename/removal/mutation of a live
# tree); activate moves the pointer with one atomic symlink swap.
gen_commit=$(commit GEN-GATE)
gen_primary=$dir/gen-$gen_commit
gen_gate1=$scratch/gen-gate-1
cat >"$gen_gate1" <<'SH'
#!/bin/sh
printf 'gen-gate-bytes-1\n'
exit 0
SH
chmod 0755 "$gen_gate1"
g18=$(sha256sum "$gen_gate1" | awk '{print substr($1,1,8)}')
gen_g1=$dir/gen-$gen_commit-$g18

ctl build gen "$git_dir" "$gen_commit" "" >"$scratch/err-gen-4" 2>&1
check "the 4-arg build prints the primary" \
  [ -d "$gen_primary" ] && [ "$(cat "$gen_primary/.controller")" = "$gen_commit" ]
check "the 4-arg primary has no packaged gate" [ ! -e "$gen_primary/bin/spawn-gate" ]
ctl activate gen "$gen_primary" 2>"$scratch/err-gen-act0"
check "activate points gen at the primary" [ "$(readlink "$dir/gen")" = "gen-$gen_commit" ]
# Snapshot the primary's names, modes and mtimes: the rebuild must not touch it.
gen_primary_snap=$(find "$gen_primary" -printf '%p %m %T@\n' | LC_ALL=C sort)
check "the activated primary is read-only" \
  bash -c '! echo x 2>/dev/null >"$1/rsi/scenarios/which" && ! touch "$1/new-file" 2>/dev/null' _ "$gen_primary"

gen_out=$(ctl build gen "$git_dir" "$gen_commit" "" "$gen_gate1" 2>"$scratch/err-gen-5a")
check "the same-commit 5-arg build prints the content-addressed generation, not the primary" \
  [ "$gen_out" = "$gen_g1" ]
check "the rebuild says it publishes a fresh generation" \
  grep -q "publishing fresh generation gen-$gen_commit-$g18" "$scratch/err-gen-5a"
check "the old in-place rebuild message is gone" \
  bash -c '! grep -q "rebuilding it atomically" "$1"' _ "$scratch/err-gen-5a"
check "the primary survived the rebuild (names/modes/mtimes unchanged)" \
  [ "$(find "$gen_primary" -printf '%p %m %T@\n' | LC_ALL=C sort)" = "$gen_primary_snap" ]
check "the primary is still the complete 4-arg tree without a gate" \
  [ "$(cat "$gen_primary/.controller")" = "$gen_commit" ] && [ ! -e "$gen_primary/bin/spawn-gate" ]
check "the primary stays read-only after the generation publish" \
  bash -c '! echo x 2>/dev/null >"$1/rsi/scenarios/which"' _ "$gen_primary"
check "the new generation names the same commit" [ "$(cat "$gen_g1/.controller")" = "$gen_commit" ]
check "the new generation carries a regular non-symlink gate" \
  [ ! -L "$gen_g1/bin/spawn-gate" ] && [ -f "$gen_g1/bin/spawn-gate" ]
check "the new gate has the supplied bytes" cmp -s "$gen_gate1" "$gen_g1/bin/spawn-gate"
check "the new gate is mode 555" [ "$(stat -c %a "$gen_g1/bin/spawn-gate")" = "555" ]
check "the new gate runs through its exec bit" \
  bash -c '"$1" | grep -q gen-gate-bytes-1' _ "$gen_g1/bin/spawn-gate"
check "no rebuild backup or temp stage remains" \
  [ -z "$(find "$dir" -maxdepth 1 \( -name ".gen-$gen_commit.rebuild.tmp.*" -o -name ".gen-$gen_commit.tmp.*" \) -print -quit)" ]

# Re-calling build with the same commit and gate reuses the generation.
gen_g1_snap=$(find "$gen_g1" -printf '%p %m %T@\n' | LC_ALL=C sort)
gen_out_reuse=$(ctl build gen "$git_dir" "$gen_commit" "" "$gen_gate1" 2>"$scratch/err-gen-5b")
check "a matching same-commit gate reuses the generation path" [ "$gen_out_reuse" = "$gen_g1" ]
check "the reuse says so" \
  grep -q "already built with the supplied bin/spawn-gate" "$scratch/err-gen-5b"
check "the matching reuse changes no generation mtimes" \
  [ "$(find "$gen_g1" -printf '%p %m %T@\n' | LC_ALL=C sort)" = "$gen_g1_snap" ]

# read_through <stop-file> <link> <relative-file>: count failed reads of a
# file reached through the symlink while activates swap the pointer.
read_through() {
  local misses=0
  while [ ! -e "$1" ]; do
    if ! cat "$2/$3" >/dev/null 2>&1; then misses=$((misses + 1)); fi
  done
  echo "$misses"
}
# Move the pointer to the gate generation once: the primary becomes gen.prev,
# so both sides of the alternation below are current/previous and retained by
# cleanup. Every activate in the loop is then a real atomic swap.
ctl activate gen "$gen_g1" 2>"$scratch/err-gen-act1"
check "activate moves the pointer to the gate generation" \
  [ "$(readlink "$dir/gen")" = "gen-$gen_commit-$g18" ]
check "the replaced primary becomes gen.prev and stays intact" \
  [ "$(readlink "$dir/gen.prev")" = "gen-$gen_commit" ] && [ -d "$gen_primary" ]
read_through "$scratch/stop-gen" "$dir/gen" ".controller" >"$scratch/misses-gen" &
gen_reader=$!
for _ in $(seq 100); do
  ctl activate gen "$gen_primary" 2>/dev/null
  ctl activate gen "$gen_g1" 2>/dev/null
done
touch "$scratch/stop-gen"
wait "$gen_reader"
check "200 generation activates under a reader: zero misses (missed $(cat "$scratch/misses-gen"))" \
  [ "$(cat "$scratch/misses-gen")" = 0 ]
# Each pair ends on the gate generation (primary, then g1).
check "the pointer ends on the gate generation" \
  [ "$(readlink "$dir/gen")" = "gen-$gen_commit-$g18" ]
ctl verify gen >"$scratch/verify-gen" 2>"$scratch/err-verify-gen"
check "verify passes on the active generation and names its gate hash" \
  grep -q "gate-sha256=" "$scratch/verify-gen"

# A second, different gate for the same commit publishes a second generation;
# the earlier generations are not touched by the new build.
gen_gate2=$scratch/gen-gate-2
cat >"$gen_gate2" <<'SH'
#!/bin/sh
printf 'gen-gate-bytes-2-different\n'
exit 0
SH
chmod 0755 "$gen_gate2"
g28=$(sha256sum "$gen_gate2" | awk '{print substr($1,1,8)}')
gen_g2=$dir/gen-$gen_commit-$g28
gen_out2=$(ctl build gen "$git_dir" "$gen_commit" "" "$gen_gate2" 2>"$scratch/err-gen-5c")
check "the second gate prints its own content-addressed generation" [ "$gen_out2" = "$gen_g2" ]
check "the first generation keeps gate-1 bytes" cmp -s "$gen_gate1" "$gen_g1/bin/spawn-gate"
check "the primary snapshot is still unchanged" \
  [ "$(find "$gen_primary" -printf '%p %m %T@\n' | LC_ALL=C sort)" = "$gen_primary_snap" ]
check "the second generation carries gate-2 bytes and mode 555" \
  cmp -s "$gen_gate2" "$gen_g2/bin/spawn-gate" && \
  [ "$(stat -c %a "$gen_g2/bin/spawn-gate")" = "555" ]
# list enumerates the generations with roles (current is still g1; primary prev).
gen_list=$(ctl list gen 2>"$scratch/err-list-gen")
list_current=$(printf '%s\n' "$gen_list" | awk -F '\t' '$1 == "current" { print $2 }')
list_prev=$(printf '%s\n' "$gen_list" | awk -F '\t' '$1 ~ /(^|,)prev$/ { print $2 }')
check "list names all three generations" \
  bash -c 'printf "%s\n" "$1" | grep -qF "gen-$2" && printf "%s\n" "$1" | grep -qF "gen-$2-$3" && printf "%s\n" "$1" | grep -qF "gen-$2-$4"' \
  _ "$gen_list" "$gen_commit" "$g18" "$g28"
check "list marks gate1 current" [ "$list_current" = "gen-$gen_commit-$g18" ]
check "list marks the primary previous" [ "$list_prev" = "gen-$gen_commit" ]
# Activating g2 rotates the pointers: g2 current, g1 prev; the primary is
# now two generations back and the generation-aware cleanup prunes it.
ctl activate gen "$gen_g2" 2>"$scratch/err-gen-act2"
check "activate gate2 makes g2 current and g1 previous" \
  [ "$(readlink "$dir/gen")" = "gen-$gen_commit-$g28" ] && \
  [ "$(readlink "$dir/gen.prev")" = "gen-$gen_commit-$g18" ]
check "the unreferenced primary is pruned by the generation-aware cleanup" [ ! -e "$gen_primary" ]
check "the previous gate1 generation is retained" [ -d "$gen_g1" ]
check "the current gate2 generation is retained" [ -d "$gen_g2" ]
ctl gc gen 2>"$scratch/err-gen-gc"
check "gc runs cleanly and keeps the current and previous generations" \
  [ -d "$gen_g2" ] && [ -d "$gen_g1" ]
gen_list2=$(ctl list gen 2>/dev/null)
check "list after gc shows exactly the two gate generations" \
  [ "$(printf '%s\n' "$gen_list2" | grep -c .)" = "2" ]

# A content-addressed name already occupied by a non-matching generation
# allocates a free .g<N> name; the occupant is never overwritten.
col_commit=$(commit GEN-COLLIDE)
col_primary=$dir/gencol-$col_commit
col_gate=$scratch/col-gate
cat >"$col_gate" <<'SH'
#!/bin/sh
printf 'col-gate-bytes\n'
exit 0
SH
chmod 0755 "$col_gate"
col8=$(sha256sum "$col_gate" | awk '{print substr($1,1,8)}')
col_taken=$dir/gencol-$col_commit-$col8
ctl build gencol "$git_dir" "$col_commit" "" >/dev/null 2>&1
mkdir -p "$col_taken/bin"
printf 'tampered occupant\n' >"$col_taken/bin/spawn-gate"
printf '%s\n' "$col_commit" >"$col_taken/.controller"
col_out=$(ctl build gencol "$git_dir" "$col_commit" "" "$col_gate" 2>"$scratch/err-col")
check "a taken content-addressed name falls back to .g2" [ "$col_out" = "$col_taken.g2" ]
check "the mismatching occupant is untouched" \
  [ -d "$col_taken" ] && [ "$(cat "$col_taken/bin/spawn-gate")" = "tampered occupant" ]
check "the .g2 generation carries the real gate" cmp -s "$col_gate" "$col_taken.g2/bin/spawn-gate"
col_out_reuse=$(ctl build gencol "$git_dir" "$col_commit" "" "$col_gate" 2>"$scratch/err-col2")
check "the .g2 generation is idempotently reused" [ "$col_out_reuse" = "$col_taken.g2" ]
ctl activate gencol "$col_taken.g2" 2>"$scratch/err-col-act"
check "activate accepts the .g<N> generation" \
  [ "$(readlink "$dir/gencol")" = "gencol-$col_commit-$col8.g2" ]
ctl verify gencol >"$scratch/verify-col" 2>&1
check "verify accepts the .g<N> active generation" grep -q "gate-sha256=" "$scratch/verify-col"

# A symlink planted at an existing gated primary's bin/spawn-gate (a linked
# or corrupted deploy) fails the strict match: the rebuild publishes a
# generation with a REAL regular gate and leaves the planted symlink in the
# old primary exactly as it was (no in-place mutation of a live tree).
sym_commit=$(commit GEN-SYMLINK)
sym_primary=$dir/gensym-$sym_commit
sym_gate=$scratch/sym-gate
cat >"$sym_gate" <<'SH'
#!/bin/sh
printf 'sym-gate-bytes\n'
exit 0
SH
chmod 0755 "$sym_gate"
sym_out0=$(ctl build gensym "$git_dir" "$sym_commit" "" "$sym_gate" 2>"$scratch/err-sym-0")
check "a first 5-arg build of a fresh commit installs the gate in the primary" \
  [ "$sym_out0" = "$sym_primary" ]
sym_dst=$sym_primary/bin/spawn-gate
chmod -R u+w "$sym_primary"
rm -f "$sym_dst"
ln -s /etc/hosts "$sym_dst"
sym8=$(sha256sum "$sym_gate" | awk '{print substr($1,1,8)}')
sym_gen=$dir/gensym-$sym_commit-$sym8
sym_out=$(ctl build gensym "$git_dir" "$sym_commit" "" "$sym_gate" 2>"$scratch/err-sym-1")
check "a symlink at the primary gate makes the rebuild publish a generation" \
  [ "$sym_out" = "$sym_gen" ]
check "the planted symlink in the old primary is left exactly as planted" \
  [ -L "$sym_dst" ] && [ "$(readlink "$sym_dst")" = "/etc/hosts" ]
check "the new generation has a regular real gate" \
  [ ! -L "$sym_gen/bin/spawn-gate" ] && cmp -s "$sym_gate" "$sym_gen/bin/spawn-gate"
ctl activate gensym "$sym_gen" 2>/dev/null
check "activate moves gensym to the repaired generation" \
  [ "$(readlink "$dir/gensym")" = "gensym-$sym_commit-$sym8" ]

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
# The internal .pins/ directory (R4 P1 #1) gets a marker created and removed
# by every build->activate pair, so its mtime churns even on a pure reuse;
# exclude that one internal entry from the byte-exact directory snapshot.
snapshot_controllers() {
  local listing
  listing=$(cd "$dir" && ls -la --time-style=+%s.%N)
  # The internal .pins/ directory (R4 P1 #1) gets a marker created and removed
  # by every build->activate pair, so its mtime churns even on a pure reuse;
  # exclude that one internal entry from the byte-exact directory snapshot.
  printf '%s\n' "$listing" | grep -v -E ' \.pins$'
}
before=$(snapshot_controllers)
ctl update spawn "$git_dir" "$C" "$modules" 2>"$scratch/err" >/dev/null
check "says it is built and current" \
  bash -c 'grep -q "spawn-$2 is already built" "$1" && grep -q "spawn is already spawn-$2" "$1"' _ "$scratch/err" "$C"
check "nothing changed" [ "$before" = "$(snapshot_controllers)" ]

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
echo "== R4 P1 #1/#2/#3: pin lifecycle, read-only publication, survivor reuse"
# Isolated R4 scratch repo and controller names: these scenarios must not
# perturb the shared spawn/supply-pa state machine above. The R4 commits carry
# no root pnpm-lock.yaml, so build never requires a deps tree.
r4src=$scratch/r4src
git init -q "$r4src"
r4commit() { # r4commit <label> -> full commit sha on stdout
  mkdir -p "$r4src/rsi/scenarios"
  echo "$1" >"$r4src/rsi/scenarios/which"
  git -C "$r4src" add -A
  git -C "$r4src" -c user.name=t -c user.email=t@t commit -q -m "$1"
  git -C "$r4src" rev-parse HEAD
}
R4A=$(r4commit R4-A)
R4B=$(r4commit R4-B)
R4D=$(r4commit R4-D)
r4git=$r4src/.git
mkdir -p "$dir"

# Three distinct gate byte sets -> three distinct content-addressed gate8.
r4g0=$scratch/r4-gate-g0
cat >"$r4g0" <<'SH'
#!/bin/sh
printf 'r4-gate-G0-bytes\n'
exit 0
SH
chmod 0755 "$r4g0"
r4g1=$scratch/r4-gate-g1
cat >"$r4g1" <<'SH'
#!/bin/sh
printf 'r4-gate-G1-bytes\n'
exit 0
SH
chmod 0755 "$r4g1"
r4g2=$scratch/r4-gate-g2
cat >"$r4g2" <<'SH'
#!/bin/sh
printf 'r4-gate-G2-bytes\n'
exit 0
SH
chmod 0755 "$r4g2"
r4g08=$(sha256sum "$r4g0" | awk '{ print substr($1, 1, 8) }')
r4g18=$(sha256sum "$r4g1" | awk '{ print substr($1, 1, 8) }')
r4g28=$(sha256sum "$r4g2" | awk '{ print substr($1, 1, 8) }')
check "R4 fixture gate hashes are distinct" \
  bash -c '[ "$1" != "$2" ] && [ "$2" != "$3" ] && [ "$1" != "$3" ]' _ "$r4g08" "$r4g18" "$r4g28"

echo "-- R4 P1 #3a: a fresh publication is read-only the instant it appears"
r4ro_gen=$dir/r4ro-$R4A
r4ro_out=$(ctl build r4ro "$r4git" "$R4A" "" "$r4g0" 2>"$scratch/r4-ro-err")
check "R4#3a build prints the primary generation" [ "$r4ro_out" = "$r4ro_gen" ]
check "R4#3a the root has no write bits (find -perm /0222 count 0)" \
  [ "$(find "$r4ro_gen" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -eq 0 ]
check "R4#3a the root refuses a new file even for its owner" \
  bash -c '! touch "$1/.r4-write-probe" 2>/dev/null' _ "$r4ro_gen"
check "R4#3a a tracked file has no write bits" \
  [ "$(find "$r4ro_gen/rsi/scenarios/which" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -eq 0 ]
check "R4#3a the installed gate is mode 0555" [ "$(stat -c %a -- "$r4ro_gen/bin/spawn-gate")" = "555" ]
check "R4#3a the installed gate is a regular non-symlink executable" \
  bash -c '[ ! -L "$1" ] && [ -f "$1" ] && [ -x "$1" ]' _ "$r4ro_gen/bin/spawn-gate"
check "R4#3a the installed gate runs its own bytes" \
  [ "$("$r4ro_gen/bin/spawn-gate" 2>/dev/null)" = "r4-gate-G0-bytes" ]
check "R4#3a the marker names the commit" [ "$(cat "$r4ro_gen/.controller")" = "$R4A" ]

echo "-- R4 P1 #3b: a writable directory carrying .controller is never reused"
r4rw_primary=$dir/r4rw-$R4B
mkdir -p "$r4rw_primary/bin"
printf '%s\n' "$R4B" >"$r4rw_primary/.controller"
cp -- "$r4g2" "$r4rw_primary/bin/spawn-gate"
chmod 0755 -- "$r4rw_primary/bin/spawn-gate"
check "R4#3b fixture primary root is writable" \
  [ "$(find "$r4rw_primary" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -ge 1 ]
r4rw_gen=$dir/r4rw-$R4B-$r4g28
r4rw_out=$(ctl build r4rw "$r4git" "$R4B" "" "$r4g2" 2>"$scratch/r4-rw-err")
check "R4#3b build prints the read-only content-addressed generation" [ "$r4rw_out" = "$r4rw_gen" ]
check "R4#3b the new generation root is read-only" \
  [ "$(find "$r4rw_gen" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -eq 0 ]
check "R4#3b the writable synthetic primary was not reused or mutated" \
  bash -c '[ "$(find "$1" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -ge 1 ] && [ "$(cat "$1/.controller")" = "$2" ] && cmp -s "$3" "$1/bin/spawn-gate"' \
    _ "$r4rw_primary" "$R4B" "$r4g2"
check "R4#3b the build says it publishes fresh beside the writable primary" \
  grep -q "publishing fresh generation r4rw-$R4B-$r4g28" "$scratch/r4-rw-err"

echo "-- R4 P1 #1: live pins protect staged generations; activate clears; dead pins prune"
r4pin_gen=$dir/r4pin-$R4A
sleep 300 &
r4pin_owner=$!
holders+=("$r4pin_owner")
SPAWN_CONTROLLER_PIN_PID=$r4pin_owner ctl build r4pin "$r4git" "$R4A" "" "$r4g0" \
  >"$scratch/r4-pin-build-out" 2>"$scratch/r4-pin-build-err"
r4pin_out=$(cat "$scratch/r4-pin-build-out")
pin_marker=$dir/.pins/r4pin-$R4A.$r4pin_owner
check "R4#1 pinned build prints the primary generation" [ "$r4pin_out" = "$r4pin_gen" ]
check "R4#1 build writes .pins/<generation>.<pin-pid>" [ -f "$pin_marker" ]
check "R4#1 marker records the owner pid" grep -q "pin-pid=$r4pin_owner" "$pin_marker"
check "R4#1 marker records the generation basename" grep -q "^generation=r4pin-$R4A$" "$pin_marker"
ctl gc r4pin 2>"$scratch/r4-pin-gc-live"
check "R4#1 gc preserves the live-pinned staged generation" [ -d "$r4pin_gen" ]
check "R4#1 gc preserves the live pin marker" [ -f "$pin_marker" ]
check "R4#1 gc logs the live-pin keep" \
  grep -q "kept r4pin-$R4A: a build->activate pin names a live deployment pid" "$scratch/r4-pin-gc-live"
# R5 P1 #1 narrows clear_pins to the exact <base>.<pin_pid> marker, so the
# activate must run with the same SPAWN_CONTROLLER_PIN_PID as the pinned build
# (deploy.sh exports one deploy PID to both build and activate).
SPAWN_CONTROLLER_PIN_PID=$r4pin_owner ctl activate r4pin "$r4pin_gen" 2>"$scratch/r4-pin-act"
check "R4#1 activate points r4pin at the pinned generation" \
  [ "$(readlink "$dir/r4pin")" = "r4pin-$R4A" ]
check "R4#1 activate clears the target pin marker after the swap" [ ! -e "$pin_marker" ]
sleep 0.05 &
r4dead=$!
wait "$r4dead" 2>/dev/null || true
r4dead_marker=$dir/.pins/r4pin-deadgen-$R4B.$r4dead
printf 'pin-pid=%s\ngeneration=r4pin-deadgen-%s\n' "$r4dead" "$R4B" >"$r4dead_marker"
ctl gc r4pin 2>"$scratch/r4-pin-gc-dead"
check "R4#1 gc prunes a dead-PID stale pin marker" [ ! -e "$r4dead_marker" ]
check "R4#1 gc logs the stale pin prune" \
  grep -q "pruned stale pin r4pin-deadgen-$R4B.$r4dead: owner pid $r4dead is no longer alive" "$scratch/r4-pin-gc-dead"
kill "$r4pin_owner" 2>/dev/null || true

echo "-- R4 P1 #2: A(G0 primary) -> B(G1) -> C(G2), primary GC, survivor reuse, switch"
sA=$R4A
sD=$R4D
s_primary=$dir/r4surv-$sA
s_B=$dir/r4surv-$sA-$r4g18
s_C=$dir/r4surv-$sA-$r4g28
s_D=$dir/r4surv-$sD
r4g2_sha=$(sha256sum "$r4g2" | awk '{ print $1 }')

r4surv_out=$(ctl build r4surv "$r4git" "$sA" "" "$r4g0" 2>"$scratch/r4-s-1")
check "R4#2 step1 G0 build prints primary A" [ "$r4surv_out" = "$s_primary" ]
ctl activate r4surv "$s_primary" 2>"$scratch/r4-s-actA"
check "R4#2 step1 activate A: current=A and no prev" \
  bash -c '[ "$(readlink "$1/r4surv")" = "$2" ] && [ ! -L "$1/r4surv.prev" ]' _ "$dir" "r4surv-$sA"

r4surv_out=$(ctl build r4surv "$r4git" "$sA" "" "$r4g1" 2>"$scratch/r4-s-2")
check "R4#2 step2 G1 rebuild prints content-addressed B" [ "$r4surv_out" = "$s_B" ]
check "R4#2 step2 B carries G1 bytes" cmp -s "$r4g1" "$s_B/bin/spawn-gate"
ctl activate r4surv "$s_B" 2>"$scratch/r4-s-actB"
check "R4#2 step2 activate B: current=B, prev=A" \
  bash -c '[ "$(readlink "$1/r4surv")" = "$2" ] && [ "$(readlink "$1/r4surv.prev")" = "$3" ]' \
    _ "$dir" "r4surv-$sA-$r4g18" "r4surv-$sA"
check "R4#2 step2 primary A survives as .prev" [ -d "$s_primary" ]

r4surv_out=$(ctl build r4surv "$r4git" "$sA" "" "$r4g2" 2>"$scratch/r4-s-3")
check "R4#2 step3 G2 rebuild prints content-addressed C" [ "$r4surv_out" = "$s_C" ]
check "R4#2 step3 C carries G2 bytes" cmp -s "$r4g2" "$s_C/bin/spawn-gate"
ctl activate r4surv "$s_C" 2>"$scratch/r4-s-actC"
check "R4#2 step3 activate C: current=C, prev=B" \
  bash -c '[ "$(readlink "$1/r4surv")" = "$2" ] && [ "$(readlink "$1/r4surv.prev")" = "$3" ]' \
    _ "$dir" "r4surv-$sA-$r4g28" "r4surv-$sA-$r4g18"
check "R4#2 step3 primary A is GCd once C is current and B is prev" [ ! -e "$s_primary" ]
check "R4#2 step3 B retained as .prev" [ -d "$s_B" ]
check "R4#2 step3 C retained as current" [ -d "$s_C" ]

r4surv_out=$(ctl build r4surv "$r4git" "$sA" "" "$r4g2" 2>"$scratch/r4-s-4")
check "R4#2 step4 G2 rebuild after primary GC reuses surviving C" [ "$r4surv_out" = "$s_C" ]
check "R4#2 step4 reuse is announced" \
  grep -q "r4surv-$sA-$r4g28 is already built with the supplied bin/spawn-gate" "$scratch/r4-s-4"
check "R4#2 step4 no primary A is recreated" [ ! -e "$s_primary" ]
check "R4#2 step4 no .g<N> duplicate of C appears" \
  [ -z "$(find "$dir" -maxdepth 1 -name "r4surv-$sA-$r4g28.g*" -print -quit 2>/dev/null)" ]

ctl activate r4surv "$s_C" 2>"$scratch/r4-s-actC2"
check "R4#2 step5 re-activate C leaves .prev=B" \
  bash -c '[ "$(readlink "$1/r4surv")" = "$2" ] && [ "$(readlink "$1/r4surv.prev")" = "$3" ]' \
    _ "$dir" "r4surv-$sA-$r4g28" "r4surv-$sA-$r4g18"

r4surv_out=$(ctl build r4surv "$r4git" "$sD" "" 2>"$scratch/r4-s-5")
check "R4#2 step6 D 4-arg build prints primary D" [ "$r4surv_out" = "$s_D" ]
ctl activate r4surv "$s_D" 2>"$scratch/r4-s-actD"
check "R4#2 step6 activate D: current=D, prev=C" \
  bash -c '[ "$(readlink "$1/r4surv")" = "$2" ] && [ "$(readlink "$1/r4surv.prev")" = "$3" ]' \
    _ "$dir" "r4surv-$sD" "r4surv-$sA-$r4g28"
check "R4#2 step6 B is pruned once C is prev and D current" [ ! -e "$s_B" ]
check "R4#2 step6 C survives as .prev" [ -d "$s_C" ]

ctl switch r4surv "$sA" 2>"$scratch/r4-s-switchA"
check "R4#2 step7 switch to A resolves via .prev=C" \
  [ "$(readlink "$dir/r4surv")" = "r4surv-$sA-$r4g28" ]
check "R4#2 step7 after switch D becomes .prev" \
  [ "$(readlink "$dir/r4surv.prev")" = "r4surv-$sD" ]
ctl verify r4surv >"$scratch/r4-s-verify" 2>&1
check "R4#2 step7 verify names C and commit A" \
  grep -q "verify r4surv -> r4surv-$sA-$r4g28 commit=$sA gate-sha256=" "$scratch/r4-s-verify"
check "R4#2 step7 verify hashes the exact G2 bytes" \
  grep -q "$r4g2_sha" "$scratch/r4-s-verify"

set +e
ctl switch r4surv "$R4B" 2>"$scratch/r4-s-switchB-bad"
r4bad_status=$?
set -e
check "R4#2 step8 switch to a commit with no surviving generation fails" [ "$r4bad_status" -ne 0 ]
check "R4#2 step8 failed switch leaves current on C" \
  [ "$(readlink "$dir/r4surv")" = "r4surv-$sA-$r4g28" ]
check "R4#2 step8 failure names the missing generation" \
  grep -q "no built generation of r4surv for commit $R4B" "$scratch/r4-s-switchB-bad"

echo
echo "== R5 P1 #1/#2/#3: exact pin clearing, ns-mtime switch, occupied-name allocation"
# Fully isolated R5 scratch repo and controller names; every background owner
# PID is a live sleep registered in holders so pin protection is real.
r5src=$scratch/r5src
git init -q "$r5src"
r5commit() { # r5commit <label> -> full commit sha on stdout
  mkdir -p "$r5src/rsi/scenarios"
  echo "$1" >"$r5src/rsi/scenarios/which"
  git -C "$r5src" add -A
  git -C "$r5src" -c user.name=t -c user.email=t@t commit -q -m "$1"
  git -C "$r5src" rev-parse HEAD
}
R5A=$(r5commit R5-A)
r5git=$r5src/.git
mkdir -p "$dir/.pins"

# Three distinct gate byte sets -> distinct content-addressed gate8.
r5g0=$scratch/r5-gate-g0
cat >"$r5g0" <<'SH'
#!/bin/sh
printf 'r5-gate-G0-bytes\n'
exit 0
SH
chmod 0755 "$r5g0"
r5g1=$scratch/r5-gate-g1
cat >"$r5g1" <<'SH'
#!/bin/sh
printf 'r5-gate-G1-bytes\n'
exit 0
SH
chmod 0755 "$r5g1"
r5g2=$scratch/r5-gate-g2
cat >"$r5g2" <<'SH'
#!/bin/sh
printf 'r5-gate-G2-bytes\n'
exit 0
SH
chmod 0755 "$r5g2"
r5g08=$(sha256sum "$r5g0" | awk '{ print substr($1, 1, 8) }')
r5g18=$(sha256sum "$r5g1" | awk '{ print substr($1, 1, 8) }')
r5g28=$(sha256sum "$r5g2" | awk '{ print substr($1, 1, 8) }')
check "R5 fixture gate hashes are distinct" \
  bash -c '[ "$1" != "$2" ] && [ "$2" != "$3" ] && [ "$1" != "$3" ]' _ "$r5g08" "$r5g18" "$r5g28"

echo "-- R5 P1 #1: activate clears only its own exact <base>.<pid> marker"
# p1 is the deploying owner whose activate runs (SPAWN_CONTROLLER_PIN_PID).
# p2 owns the DIFFERENT generation <base>.g2; p3 is a second owner of the
# exact target <base>. The old "$base".* glob deleted all three markers and
# could also have removed the .g2 generation's protection.
sleep 300 &
r5p1=$!
holders+=("$r5p1")
sleep 300 &
r5p2=$!
holders+=("$r5p2")
sleep 300 &
r5p3=$!
holders+=("$r5p3")
r5p1_base=r5pin1-$R5A-$r5g08
r5p1_g2=$r5p1_base.g2
mkdir -p "$dir/$r5p1_base/bin" "$dir/$r5p1_g2/bin"
# activate's baseline smoke (issue #677) wants a non-empty rsi/scenarios.
mkdir -p "$dir/$r5p1_base/rsi/scenarios"
echo R5A >"$dir/$r5p1_base/rsi/scenarios/which"
printf '%s\n' "$R5A" >"$dir/$r5p1_base/.controller"
printf '%s\n' "$R5A" >"$dir/$r5p1_g2/.controller"
cp -- "$r5g0" "$dir/$r5p1_base/bin/spawn-gate"
chmod 0755 -- "$dir/$r5p1_base/bin/spawn-gate"
cp -- "$r5g2" "$dir/$r5p1_g2/bin/spawn-gate"
chmod 0755 -- "$dir/$r5p1_g2/bin/spawn-gate"
chmod -R a-w "$dir/$r5p1_base" "$dir/$r5p1_g2"
r5m1=$dir/.pins/$r5p1_base.$r5p1
r5m2=$dir/.pins/$r5p1_g2.$r5p2
r5m3=$dir/.pins/$r5p1_base.$r5p3
printf 'pin-pid=%s\ngeneration=%s\n' "$r5p1" "$r5p1_base" >"$r5m1"
printf 'pin-pid=%s\ngeneration=%s\n' "$r5p2" "$r5p1_g2" >"$r5m2"
printf 'pin-pid=%s\ngeneration=%s\n' "$r5p3" "$r5p1_base" >"$r5m3"
set +e
SPAWN_CONTROLLER_PIN_PID=$r5p1 ctl activate r5pin1 "$r5p1_base" 2>"$scratch/r5-p1-act"
r5p1_rc=$?
set -e
check "R5#1 activate rc0" [ "$r5p1_rc" -eq 0 ]
check "R5#1 current link points at the exact target" \
  [ "$(readlink "$dir/r5pin1" 2>/dev/null)" = "$r5p1_base" ]
check "R5#1 only owner PID1's exact marker is removed" [ ! -e "$r5m1" ]
check "R5#1 the .g2 generation's owner-PID2 marker survives" [ -e "$r5m2" ]
check "R5#1 the second owner PID3 marker on the target survives" [ -e "$r5m3" ]
check "R5#1 the <base>.g2 generation directory survives cleanup" [ -d "$dir/$r5p1_g2" ]
check "R5#1 the exact target generation survives as current" [ -d "$dir/$r5p1_base" ]
check "R5#1 activate logged the pointer switch" \
  grep -q "r5pin1 -> $r5p1_base" "$scratch/r5-p1-act"

echo "-- R5 P1 #2: switch picks the strictly newer NANOSECOND mtime, not the later name"
# Two complete read-only same-commit gate generations. The OLDER stamp has the
# lexicographically LATER gate8 (ffffffff); the NEWER stamp has the earlier
# name (00000001). Whole-second stat ties them at 1700000000 (the R5 bug);
# nanosecond precision separates .100000000 from .900000000.
r5mt_old=r5mt-$R5A-ffffffff
r5mt_new=r5mt-$R5A-00000001
mkdir -p "$dir/$r5mt_old" "$dir/$r5mt_new"
printf '%s\n' "$R5A" >"$dir/$r5mt_old/.controller"
printf '%s\n' "$R5A" >"$dir/$r5mt_new/.controller"
touch -d '@1700000000.100000000' -- "$dir/$r5mt_old"
touch -d '@1700000000.900000000' -- "$dir/$r5mt_new"
# Read-only AFTER stamping: chmod changes ctime only, never the dir mtime.
chmod a-w -- "$dir/$r5mt_old" "$dir/$r5mt_new"
check "R5#2 whole-second mtimes tie (the precision the old code compared)" \
  bash -c '[ "$(stat -c %Y "$1")" = 1700000000 ] && [ "$(stat -c %Y "$2")" = 1700000000 ]' \
    _ "$dir/$r5mt_old" "$dir/$r5mt_new"
check "R5#2 nanosecond mtimes order the older ffffffff below the newer 00000001" \
  bash -c 'o=$(stat -c "%.9Y" "$1"); n=$(stat -c "%.9Y" "$2"); oo=${o%%.*}${o##*.}; nn=${n%%.*}${n##*.}; [ "$nn" -gt "$oo" ]' \
    _ "$dir/$r5mt_old" "$dir/$r5mt_new"
set +e
ctl switch r5mt "$R5A" 2>"$scratch/r5-p2-switch"
r5p2sw_rc=$?
set -e
check "R5#2 switch rc0" [ "$r5p2sw_rc" -eq 0 ]
check "R5#2 switch selects the newer ns-mtime generation 00000001" \
  [ "$(readlink "$dir/r5mt" 2>/dev/null)" = "$r5mt_new" ]
check "R5#2 switch did not select the lexicographically-later older ffffffff" \
  bash -c '[ "$(readlink "$1/r5mt" 2>/dev/null)" != "$2" ]' _ "$dir" "$r5mt_old"
check "R5#2 switch logged the pointer at the newer generation" \
  grep -q "r5mt -> $r5mt_new" "$scratch/r5-p2-switch"

echo "-- R5 P1 #3: any occupied path is skipped; a matching writable plant allocates .g2"
r5alloc_primary=$dir/r5alloc-$R5A
r5alloc_plant=$dir/r5alloc-$R5A-$r5g18
r5alloc_g2=$r5alloc_plant.g2
r5alloc_out=$(ctl build r5alloc "$r5git" "$R5A" "" "$r5g0" 2>"$scratch/r5-p3-primary")
check "R5#3 G0 build prints the plain primary" [ "$r5alloc_out" = "$r5alloc_primary" ]
check "R5#3 primary carries the G0 bytes" cmp -s "$r5g0" "$r5alloc_primary/bin/spawn-gate"
# Plant a WRITABLE, nonempty content-addressed path for G1 with exactly the
# matching gate bytes and .controller naming R5A. The pre-R5 allocator
# returned this path on its .controller+bytes match (it ignored read-only),
# after which `mv -T` onto the nonempty directory failed.
mkdir -p "$r5alloc_plant/bin"
printf '%s\n' "$R5A" >"$r5alloc_plant/.controller"
cp -- "$r5g1" "$r5alloc_plant/bin/spawn-gate"
chmod 0755 -- "$r5alloc_plant/bin/spawn-gate"
printf 'r5-sentinel-plant-intact\n' >"$r5alloc_plant/SENTINEL"
chmod -R u+w -- "$r5alloc_plant"
check "R5#3 the planted G1 path is writable (so it is not a reuse target)" \
  [ "$(find "$r5alloc_plant" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -ge 1 ]
check "R5#3 the plant carries exactly the requested G1 bytes" \
  cmp -s "$r5g1" "$r5alloc_plant/bin/spawn-gate"
set +e
r5alloc_out=$(ctl build r5alloc "$r5git" "$R5A" "" "$r5g1" 2>"$scratch/r5-p3-build")
r5alloc_st=$?
set -e
check "R5#3 G1 rebuild over the occupied plant succeeds rc0" [ "$r5alloc_st" -eq 0 ]
check "R5#3 the allocator publishes the free .g2 name" [ "$r5alloc_out" = "$r5alloc_g2" ]
check "R5#3 stderr announces the fresh .g2 publication beside the primary" \
  grep -q "publishing fresh generation r5alloc-$R5A-$r5g18.g2" "$scratch/r5-p3-build"
check "R5#3 the .g2 root has no write bits" \
  [ "$(find "$r5alloc_g2" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -eq 0 ]
check "R5#3 .g2 carries the requested G1 bytes" cmp -s "$r5g1" "$r5alloc_g2/bin/spawn-gate"
check "R5#3 .g2 names commit R5A" [ "$(cat "$r5alloc_g2/.controller")" = "$R5A" ]
check "R5#3 the writable plant's sentinel is untouched" \
  [ "$(cat "$r5alloc_plant/SENTINEL" 2>/dev/null)" = "r5-sentinel-plant-intact" ]
check "R5#3 the plant still carries the G1 bytes" \
  cmp -s "$r5g1" "$r5alloc_plant/bin/spawn-gate"
check "R5#3 the plant remains writable and in place" \
  [ -d "$r5alloc_plant" ] && \
  [ "$(find "$r5alloc_plant" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -ge 1 ]
check "R5#3 no staging tmp directory is left behind" \
  [ -z "$(find "$dir" -maxdepth 1 -name ".r5alloc-$R5A.tmp.*" -print -quit 2>/dev/null)" ]
check "R5#3 the failed-old-behavior mv error is absent from the build log" \
  bash -c '! grep -qi "Directory not empty\|mv: cannot" "$1" || true' _ "$scratch/r5-p3-build"

echo
echo "== R6 P1 #1 + P2: comma-locale ns switch; unbounded .g<N> allocation"
# --- R6 P1 #1: mtime_ns must force LC_ALL=C so a comma LC_NUMERIC cannot
#     turn stat %.9Y's dot into a comma, defeat the dot parse, and re-tie
#     same-second generations (the pre-fix code fell back to whole seconds
#     and the >= tie-keeps-last glob order selected the OLDER ffffffff).
r6_loc=""
for cand_loc in de_DE.UTF-8 de_DE.utf8 fr_FR.UTF-8 fr_FR.utf8 es_ES.UTF-8 es_ES.utf8 it_IT.UTF-8 it_IT.utf8; do
  if LC_NUMERIC="$cand_loc" stat -c '%.9Y' -- "$scratch" 2>/dev/null | grep -q ','; then
    r6_loc=$cand_loc
    break
  fi
done
if [ -n "$r6_loc" ]; then
  check "R6#1 a comma decimal locale is available ($r6_loc) and raw %.9Y uses a comma" \
    bash -c 'LC_NUMERIC="$1" stat -c "%.9Y" -- "$2" | grep -q ","' _ "$r6_loc" "$scratch"

  r6loc_old=r6loc-$R5A-ffffffff
  r6loc_new=r6loc-$R5A-00000001
  mkdir -p "$dir/$r6loc_old" "$dir/$r6loc_new"
  printf '%s\n' "$R5A" >"$dir/$r6loc_old/.controller"
  printf '%s\n' "$R5A" >"$dir/$r6loc_new/.controller"
  touch -d '@1700000000.100000000' -- "$dir/$r6loc_old"
  touch -d '@1700000000.900000000' -- "$dir/$r6loc_new"
  # Read-only AFTER stamping: chmod changes ctime only, never the dir mtime.
  chmod a-w -- "$dir/$r6loc_old" "$dir/$r6loc_new"
  check "R6#1 raw whole-second stats tie under the comma locale" \
    bash -c 'LC_NUMERIC="$1" stat -c %Y "$2" | grep -qx 1700000000 && LC_NUMERIC="$1" stat -c %Y "$3" | grep -qx 1700000000' \
    _ "$r6_loc" "$dir/$r6loc_old" "$dir/$r6loc_new"

  # Directly exercise the REAL mtime_ns function sourced from the controller
  # under the comma locale. The sourced dispatch reaches `*) usage` -> die ->
  # `exit 1`; shadow exit with a returning function so sourcing completes and
  # the assertions run. Save the positional paths BEFORE source because the
  # controller's dispatch `shift` consumes the wrapper's positional params.
  check "R6#1 mtime_ns emits concatenated ns integers under LC_NUMERIC=$r6_loc" \
    env LC_NUMERIC="$r6_loc" bash -c '
      exit() { return 0; }
      f_new=$2
      f_old=$3
      source "$1" 2>/dev/null
      [ "$(mtime_ns "$f_new")" = "1700000000900000000" ] &&
      [ "$(mtime_ns "$f_old")" = "1700000000100000000" ]
    ' _ "$script" "$dir/$r6loc_new" "$dir/$r6loc_old"

  set +e
  LC_NUMERIC="$r6_loc" bash "$script" switch r6loc "$R5A" 2>"$scratch/r6-p1-switch"
  r6loc_rc=$?
  set -e
  check "R6#1 comma-locale switch rc0 under $r6_loc" [ "$r6loc_rc" -eq 0 ]
  check "R6#1 under a comma locale the newer .900000000 generation 00000001 is selected" \
    [ "$(readlink "$dir/r6loc" 2>/dev/null)" = "$r6loc_new" ]
  check "R6#1 the comma-locale switch did not select the older ffffffff" \
    bash -c '[ "$(readlink "$1/r6loc" 2>/dev/null)" != "$2" ]' _ "$dir" "$r6loc_old"
  check "R6#1 the comma-locale switch logged the newer generation" \
    grep -q "r6loc -> $r6loc_new" "$scratch/r6-p1-switch"
else
  check "R6#1 a comma decimal locale is installed for the locale regression" false
fi

# --- R6 P2: the .g<N> suffix search is unbounded. Plant the content-addressed
#     base AND every .g2.. .g12 suffix as occupied non-reusable directories;
#     the old `for n in 2..12` loop died with "cannot allocate a free
#     generation name"; the unbounded while allocates .g13 and a real build
#     publishes it with the requested gate bytes and read-only mode.
r6g13_commit=$(r5commit R6-G13)
r6g13_gate=$scratch/r6-g13-gate
cat >"$r6g13_gate" <<'SH'
#!/bin/sh
printf 'r6-g13-gate-bytes\n'
exit 0
SH
chmod 0755 "$r6g13_gate"
r6g13_g8=$(sha256sum "$r6g13_gate" | awk '{ print substr($1, 1, 8) }')
r6g13_primary=$dir/r6g13-$r6g13_commit
r6g13_base=$dir/r6g13-$r6g13_commit-$r6g13_g8
mkdir -p "$r6g13_primary"
printf '%s\n' "$r6g13_commit" >"$r6g13_primary/.controller"
mkdir -p "$r6g13_base"
for n in $(seq 2 12); do mkdir -p "$r6g13_base.g$n"; done
check "R6#2 planted base plus .g2.. .g12 are all occupied" \
  bash -c 'c=$1; [ -d "$c" ] || exit 1; for n in $(seq 2 12); do [ -d "$c.g$n" ] || exit 1; done' \
    _ "$r6g13_base"
set +e
r6g13_out=$(ctl build r6g13 "$r5git" "$r6g13_commit" "" "$r6g13_gate" 2>"$scratch/r6-g13-build")
r6g13_st=$?
set -e
check "R6#2 build with base and .g2.. .g12 occupied succeeds rc0 (unbounded suffix)" \
  [ "$r6g13_st" -eq 0 ]
check "R6#2 the allocator publishes the free .g13 name" [ "$r6g13_out" = "$r6g13_base.g13" ]
check "R6#2 the .g13 generation carries the requested gate bytes" \
  cmp -s "$r6g13_gate" "$r6g13_base.g13/bin/spawn-gate"
check "R6#2 the installed gate is executable with mode 0555" \
  bash -c '[ "$(stat -c %a "$1/bin/spawn-gate")" = 555 ]' _ "$r6g13_base.g13"
check "R6#2 the .g13 root has no write bits and names the commit" \
  [ "$(find "$r6g13_base.g13" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -eq 0 ] && \
  [ "$(cat "$r6g13_base.g13/.controller")" = "$r6g13_commit" ]
check "R6#2 the planted .g12 occupant is untouched" [ -d "$r6g13_base.g12" ]
check "R6#2 the planted .g2 occupant is untouched" [ -d "$r6g13_base.g2" ]
check "R6#2 no allocation-cap failure is logged" \
  bash -c '! grep -q "cannot allocate a free generation name" "$1"' _ "$scratch/r6-g13-build"

# --- R7: per-arch gate slots (--gate-linux-x86_64 / --gate-linux-aarch64).
#     Three distinct executable fixture gates stand in for the pinned
#     legacy host-native asset and the two closed platform slots. The arm
#     fixture is a POSIX shell script too (controller.sh never parses ELF;
#     the Rust pack side owns the header/OS assertions), so all three slots
#     can be executed here and prove their installed bytes.
echo "== R7: dual-arch gate slots, composite fingerprints, per-slot reuse"
r7src=$scratch/r7src
git init -q "$r7src"
r7commit() { # r7commit <label> -> full commit sha on stdout
  mkdir -p "$r7src/rsi/scenarios"
  echo "$1" >"$r7src/rsi/scenarios/which"
  git -C "$r7src" add -A
  git -C "$r7src" -c user.name=t -c user.email=t@t commit -q -m "$1"
  git -C "$r7src" rev-parse HEAD
}
r7git=$r7src/.git
R7A=$(r7commit R7-A)

r7legacy=$scratch/r7-legacy-gate
r7x86=$scratch/r7-x86-gate
r7arm=$scratch/r7-arm-gate
printf '#!/bin/sh\nprintf "r7-legacy-marker\\n"\n' >"$r7legacy"
printf '#!/bin/sh\nprintf "r7-x86-marker\\n"\n' >"$r7x86"
printf '#!/bin/sh\nprintf "r7-arm-marker\\n"\n' >"$r7arm"
chmod 0755 "$r7legacy" "$r7x86" "$r7arm"
r7_leg_sha=$(sha256sum "$r7legacy" | awk '{ print $1 }')
r7_x86_sha=$(sha256sum "$r7x86" | awk '{ print $1 }')
r7_arm_sha=$(sha256sum "$r7arm" | awk '{ print $1 }')
r7_leg8=${r7_leg_sha:0:8}
# The expected composite suffix, computed with the same versioned descriptor
# gate_request_fingerprint hashes (label<TAB>slot<TAB>size<TAB>sha lines).
r7_full8=$(
  {
    printf 'spawn-controller-gate-set-v1\n'
    printf 'legacy\tbin/spawn-gate\t%s\t%s\n' "$(stat -c %s "$r7legacy")" "$r7_leg_sha"
    printf 'x86_64\tbin/spawn-gate-linux-x86_64\t%s\t%s\n' "$(stat -c %s "$r7x86")" "$r7_x86_sha"
    printf 'aarch64\tbin/spawn-gate-linux-aarch64\t%s\t%s\n' "$(stat -c %s "$r7arm")" "$r7_arm_sha"
  } | sha256sum | awk '{ print substr($1,1,8) }'
)
check "R7 the three fixture gates have distinct sha256 prefixes" \
  bash -c 'a=$1; b=$2; c=$3; [ "$a" != "$b" ] && [ "$a" != "$c" ] && [ "$b" != "$c" ]' \
  _ "$r7_leg8" "${r7_x86_sha:0:8}" "${r7_arm_sha:0:8}"
check "R7 the composite fingerprint differs from the legacy-only sha8" \
  [ "$r7_full8" != "$r7_leg8" ]

# R7.1: a first dual-arch build of a fresh name lands at the plain primary
# carrying all three slots. One flag uses the space form, the other the
# --flag=value form; both sit after the positionals here (R7.2 covers flags
# before the positionals).
r7dual_primary=$dir/r7dual-$R7A
set +e
r7dual_out=$(ctl build r7dual "$r7git" "$R7A" "" "$r7legacy" \
  --gate-linux-x86_64 "$r7x86" --gate-linux-aarch64="$r7arm" \
  2>"$scratch/r7-dual-build")
r7dual_st=$?
set -e
check "R7.1 dual-arch build rc0" [ "$r7dual_st" -eq 0 ]
check "R7.1 first gated build of a fresh commit publishes the plain primary" \
  [ "$r7dual_out" = "$r7dual_primary" ]
for r7slot in spawn-gate spawn-gate-linux-x86_64 spawn-gate-linux-aarch64; do
  check "R7.1 slot $r7slot is a strict regular executable with mode 0555" \
    bash -c 'p=$1; [ ! -L "$p" ] && [ -f "$p" ] && [ -x "$p" ] && [ "$(stat -c %a "$p")" = 555 ]' \
    _ "$r7dual_primary/bin/$r7slot"
done
check "R7.1 legacy slot bytes match the source" cmp -s "$r7legacy" "$r7dual_primary/bin/spawn-gate"
check "R7.1 x86_64 slot bytes match the source" cmp -s "$r7x86" "$r7dual_primary/bin/spawn-gate-linux-x86_64"
check "R7.1 aarch64 slot bytes match the source" cmp -s "$r7arm" "$r7dual_primary/bin/spawn-gate-linux-aarch64"
check "R7.1 legacy slot executes its own marker" \
  bash -c '"$1" | grep -q r7-legacy-marker' _ "$r7dual_primary/bin/spawn-gate"
check "R7.1 x86_64 slot executes its own marker" \
  bash -c '"$1" | grep -q r7-x86-marker' _ "$r7dual_primary/bin/spawn-gate-linux-x86_64"
check "R7.1 aarch64 slot executes its own marker" \
  bash -c '"$1" | grep -q r7-arm-marker' _ "$r7dual_primary/bin/spawn-gate-linux-aarch64"
check "R7.1 build log records the legacy slot install" \
  grep -q "installed bin/spawn-gate from $r7legacy" "$scratch/r7-dual-build"
check "R7.1 build log records the x86_64 slot install" \
  grep -q "installed bin/spawn-gate-linux-x86_64 from $r7x86" "$scratch/r7-dual-build"
check "R7.1 build log records the aarch64 slot install" \
  grep -q "installed bin/spawn-gate-linux-aarch64 from $r7arm" "$scratch/r7-dual-build"

set +e
ctl activate r7dual "$r7dual_primary" >"$scratch/r7-dual-activate.out" 2>"$scratch/r7-dual-activate.err"
r7activate_st=$?
set -e
check "R7.1 activate the dual-arch primary rc0" [ "$r7activate_st" -eq 0 ]
check "R7.1 the active pointer names the dual primary" \
  [ "$(readlink "$dir/r7dual" 2>/dev/null)" = "r7dual-$R7A" ]

set +e
ctl verify r7dual >"$scratch/r7-dual-verify.out" 2>"$scratch/r7-dual-verify.err"
r7verify_st=$?
set -e
check "R7.1 verify rc0 on the dual-arch active generation" [ "$r7verify_st" -eq 0 ]
check "R7.1 verify reports the legacy full SHA-256" \
  grep -q "gate-sha256=$r7_leg_sha" "$scratch/r7-dual-verify.out"
check "R7.1 verify reports the linux-x86_64 full SHA-256" \
  grep -q "gate-linux-x86_64-sha256=$r7_x86_sha" "$scratch/r7-dual-verify.out"
check "R7.1 verify reports the linux-aarch64 full SHA-256" \
  grep -q "gate-linux-aarch64-sha256=$r7_arm_sha" "$scratch/r7-dual-verify.out"

set +e
ctl list r7dual >"$scratch/r7-dual-list.out" 2>"$scratch/r7-dual-list.err"
r7list_st=$?
set -e
check "R7.1 list rc0" [ "$r7list_st" -eq 0 ]
check "R7.1 list keeps the legacy sha16 in field 4" \
  grep -q "gate=${r7_leg_sha:0:16};" "$scratch/r7-dual-list.out"
check "R7.1 list appends the x86_64 sha16 summary" \
  grep -q "x86_64=${r7_x86_sha:0:16}" "$scratch/r7-dual-list.out"
check "R7.1 list appends the aarch64 sha16 summary" \
  grep -q "aarch64=${r7_arm_sha:0:16}" "$scratch/r7-dual-list.out"
check "R7.1 list keeps exactly four tab-separated fields per line" \
  awk -F '\t' 'NF != 4 { bad=1 } END { exit bad+0 }' "$scratch/r7-dual-list.out"

# R7.1 idempotency: the identical dual request reuses the active primary via
# the current-link survivor preference and never mutates the generation.
r7dual_mt_before=$(stat -c '%Y:%y' "$r7dual_primary")
set +e
r7dual_reout=$(ctl build r7dual "$r7git" "$R7A" "" "$r7legacy" \
  --gate-linux-x86_64 "$r7x86" --gate-linux-aarch64 "$r7arm" \
  2>"$scratch/r7-dual-rebuild")
r7dual_rest=$?
set -e
r7dual_mt_after=$(stat -c '%Y:%y' "$r7dual_primary")
check "R7.1 identical dual rebuild rc0" [ "$r7dual_rest" -eq 0 ]
check "R7.1 identical dual rebuild reuses the same primary path" \
  [ "$r7dual_reout" = "$r7dual_primary" ]
check "R7.1 identical dual rebuild logs the gate-set reuse message" \
  grep -q "already built with the supplied gate set" "$scratch/r7-dual-rebuild"
check "R7.1 reuse does not mutate the published generation" \
  [ "$r7dual_mt_before" = "$r7dual_mt_after" ]

# R7.2 parser coverage: a platform flag BEFORE the controller name and the
# --flag=value form after the positionals both parse and build all slots.
r7parse_primary=$dir/r7parse-$R7A
set +e
r7parse_out=$(ctl build --gate-linux-x86_64 "$r7x86" r7parse "$r7git" "$R7A" "" "$r7legacy" \
  --gate-linux-aarch64="$r7arm" 2>"$scratch/r7-parse-build")
r7parse_st=$?
set -e
check "R7.2 flags interspersed before/after positionals parse and build rc0" \
  [ "$r7parse_st" -eq 0 ]
check "R7.2 interspersed build publishes the r7parse primary" \
  [ "$r7parse_out" = "$r7parse_primary" ]
check "R7.2 interspersed build installs all three strict slots" \
  bash -c 'd="$1"; [ ! -L "$d/bin/spawn-gate" ] && [ -x "$d/bin/spawn-gate" ] && [ ! -L "$d/bin/spawn-gate-linux-x86_64" ] && [ -x "$d/bin/spawn-gate-linux-x86_64" ] && [ ! -L "$d/bin/spawn-gate-linux-aarch64" ] && [ -x "$d/bin/spawn-gate-linux-aarch64" ]' \
  _ "$r7parse_primary"

# R7.3 the legacy-only form keeps the historical plain-primary first build
# and the exact legacy sha8 suffix contract; a later dual request of the
# SAME commit must publish a DISTINCT composite generation and leave the
# legacy-only primary (with only its one slot) intact.
r7single_primary=$dir/r7single-$R7A
set +e
r7single_out=$(ctl build r7single "$r7git" "$R7A" "" "$r7legacy" \
  2>"$scratch/r7-single-legacy")
r7single_st=$?
set -e
check "R7.3 legacy-only first build rc0" [ "$r7single_st" -eq 0 ]
check "R7.3 legacy-only first build lands at the plain primary" \
  [ "$r7single_out" = "$r7single_primary" ]
check "R7.3 legacy-only primary carries the legacy slot and no platform slots" \
  bash -c 'd="$1"; [ -f "$d/bin/spawn-gate" ] && [ ! -e "$d/bin/spawn-gate-linux-x86_64" ] && [ ! -e "$d/bin/spawn-gate-linux-aarch64" ]' \
  _ "$r7single_primary"
r7single_dual=$dir/r7single-$R7A-$r7_full8
set +e
r7single_dual_out=$(ctl build r7single "$r7git" "$R7A" "" "$r7legacy" \
  --gate-linux-x86_64 "$r7x86" --gate-linux-aarch64 "$r7arm" \
  2>"$scratch/r7-single-dual")
r7single_dual_st=$?
set -e
check "R7.3 same-commit dual rebuild rc0" [ "$r7single_dual_st" -eq 0 ]
check "R7.3 dual rebuild publishes the composite-fingerprint generation" \
  [ "$r7single_dual_out" = "$r7single_dual" ]
check "R7.3 composite generation basename matches the 8-hex suffix contract" \
  bash -c '[[ "$1" =~ ^r7single-'"$R7A"'-[0-9a-f]{8}$ ]]' _ "${r7single_dual##*/}"
check "R7.3 the fresh-generation log names the composite target" \
  grep -q "publishing fresh generation ${r7single_dual##*/}" "$scratch/r7-single-dual"
for r7slot in spawn-gate spawn-gate-linux-x86_64 spawn-gate-linux-aarch64; do
  check "R7.3 composite generation slot $r7slot is strict mode 0555" \
    bash -c 'p=$1; [ ! -L "$p" ] && [ -f "$p" ] && [ -x "$p" ] && [ "$(stat -c %a "$p")" = 555 ]' \
    _ "$r7single_dual/bin/$r7slot"
done
check "R7.3 composite legacy bytes match" cmp -s "$r7legacy" "$r7single_dual/bin/spawn-gate"
check "R7.3 composite x86_64 bytes match" cmp -s "$r7x86" "$r7single_dual/bin/spawn-gate-linux-x86_64"
check "R7.3 composite aarch64 bytes match" cmp -s "$r7arm" "$r7single_dual/bin/spawn-gate-linux-aarch64"
check "R7.3 the old legacy-only primary still has only the legacy slot" \
  bash -c 'd="$1"; [ -f "$d/bin/spawn-gate" ] && [ ! -e "$d/bin/spawn-gate-linux-x86_64" ] && [ ! -e "$d/bin/spawn-gate-linux-aarch64" ]' \
  _ "$r7single_primary"
check "R7.3 the old legacy-only primary bytes are unchanged" \
  cmp -s "$r7legacy" "$r7single_primary/bin/spawn-gate"
check "R7.3 the old legacy-only primary stays read-only" \
  [ "$(find "$r7single_primary" -maxdepth 0 -perm /0222 -print 2>/dev/null | wc -l)" -eq 0 ]

# R7.4 a one-arch generation must never be reused for a full three-slot
# request: the missing arm slot forces a new content-addressed generation,
# and the old two-slot primary is left without the arm slot.
r7miss_primary=$dir/r7miss-$R7A
set +e
ctl build r7miss "$r7git" "$R7A" "" "$r7legacy" --gate-linux-x86_64 "$r7x86" \
  2>"$scratch/r7-miss-2slot"
r7miss1_st=$?
set -e
check "R7.4 legacy+x86 only build rc0" [ "$r7miss1_st" -eq 0 ]
check "R7.4 two-slot first build lands at the plain primary" \
  [ -f "$r7miss_primary/bin/spawn-gate" ] && \
  [ -f "$r7miss_primary/bin/spawn-gate-linux-x86_64" ] && \
  [ ! -e "$r7miss_primary/bin/spawn-gate-linux-aarch64" ]
r7miss_full=$dir/r7miss-$R7A-$r7_full8
set +e
r7miss_full_out=$(ctl build r7miss "$r7git" "$R7A" "" "$r7legacy" \
  --gate-linux-x86_64 "$r7x86" --gate-linux-aarch64 "$r7arm" \
  2>"$scratch/r7-miss-full")
r7miss2_st=$?
set -e
check "R7.4 full three-slot rebuild after a two-slot primary rc0" [ "$r7miss2_st" -eq 0 ]
check "R7.4 the missing-arch request publishes the composite generation" \
  [ "$r7miss_full_out" = "$r7miss_full" ]
check "R7.4 the new composite generation carries the arm slot bytes" \
  cmp -s "$r7arm" "$r7miss_full/bin/spawn-gate-linux-aarch64"
check "R7.4 the old two-slot primary still lacks the arm slot" \
  [ ! -e "$r7miss_primary/bin/spawn-gate-linux-aarch64" ]
set +e
r7miss_re_out=$(ctl build r7miss "$r7git" "$R7A" "" "$r7legacy" \
  --gate-linux-x86_64 "$r7x86" --gate-linux-aarch64 "$r7arm" \
  2>"$scratch/r7-miss-reuse")
r7miss_re_st=$?
set -e
check "R7.4 identical full request rebuild rc0" [ "$r7miss_re_st" -eq 0 ]
check "R7.4 identical full request reuses the composite generation" \
  [ "$r7miss_re_out" = "$r7miss_full" ]
check "R7.4 the reuse logs the gate-set message" \
  grep -q "already built with the supplied gate set" "$scratch/r7-miss-reuse"

# R7.5 refusals: parser and strict-source validation run before valid_name's
# controller work, the lock, a temp dir or any archive extraction.
r7mode644=$scratch/r7-x86-gate-0644
printf 'not executable\n' >"$r7mode644"
chmod 0644 "$r7mode644"
r7armsym=$scratch/r7-arm-gate-symlink
ln -s "$r7arm" "$r7armsym"

set +e
ctl build r7badval "$r7git" "$R7A" "" "$r7legacy" --gate-linux-x86_64 \
  2>"$scratch/r7-bad-val"
r7badval_st=$?
set -e
check "R7.5 --gate-linux-x86_64 without a value is refused" [ "$r7badval_st" -ne 0 ]
check "R7.5 missing flag value diagnostic names the flag" \
  grep -q "requires a path" "$scratch/r7-bad-val"

set +e
ctl build r7badopt "$r7git" "$R7A" "" "$r7legacy" --bogus-gate-flag \
  2>"$scratch/r7-bad-opt"
r7badopt_st=$?
set -e
check "R7.5 an unknown build option is refused" [ "$r7badopt_st" -ne 0 ]
check "R7.5 unknown option diagnostic names the option" \
  grep -q "unknown build/update option: --bogus-gate-flag" "$scratch/r7-bad-opt"

set +e
ctl build r7badarm "$r7git" "$R7A" "" "$r7legacy" \
  --gate-linux-aarch64 "$scratch/r7-no-such-arm-gate" \
  2>"$scratch/r7-bad-arm-missing"
r7badarm_st=$?
set -e
check "R7.5 a missing --gate-linux-aarch64 path is refused" [ "$r7badarm_st" -ne 0 ]
check "R7.5 missing arm refusal names the flag and regular-executable rule" \
  grep -q -- "--gate-linux-aarch64 path .* is not a regular executable file" "$scratch/r7-bad-arm-missing"

set +e
ctl build r7badmode "$r7git" "$R7A" "" "$r7legacy" \
  --gate-linux-x86_64 "$r7mode644" \
  2>"$scratch/r7-bad-x86-mode"
r7badmode_st=$?
set -e
check "R7.5 a 0644 --gate-linux-x86_64 source is refused" [ "$r7badmode_st" -ne 0 ]
check "R7.5 0644 flag refusal names the regular-executable requirement" \
  grep -q "regular executable file" "$scratch/r7-bad-x86-mode"

set +e
ctl build r7badsym "$r7git" "$R7A" "" "$r7legacy" \
  --gate-linux-aarch64 "$r7armsym" \
  2>"$scratch/r7-bad-arm-symlink"
r7badsym_st=$?
set -e
check "R7.5 a symlink --gate-linux-aarch64 source is refused" [ "$r7badsym_st" -ne 0 ]
check "R7.5 symlink flag refusal names the regular-executable requirement" \
  grep -q "regular executable file" "$scratch/r7-bad-arm-symlink"
for r7badname in r7badval r7badopt r7badarm r7badmode r7badsym; do
  check "R7.5 refusal of $r7badname leaves no controller directory" \
    [ ! -e "$dir/$r7badname-$R7A" ]
  check "R7.5 refusal of $r7badname leaves no staging temp directory" \
    [ -z "$(find "$dir" -maxdepth 1 -name ".$r7badname-$R7A.tmp.*" -print -quit)" ]
done

# R7.6 fail-closed verification of a tampered slot: replace the active dual
# generation's arm slot with a symlink. list summarizes it as `symlink` and
# verify exits non-zero naming the exact slot (the generation is left
# tampered for the trap's scratch cleanup).
chmod -R u+w "$r7dual_primary"
rm -f -- "$r7dual_primary/bin/spawn-gate-linux-aarch64"
ln -s /etc/hosts "$r7dual_primary/bin/spawn-gate-linux-aarch64"
set +e
ctl list r7dual >"$scratch/r7-dual-list-tampered.out" 2>&1
r7list_tamper_st=$?
ctl verify r7dual >"$scratch/r7-dual-verify-bad.out" 2>"$scratch/r7-dual-verify-bad.err"
r7verify_bad_st=$?
set -e
check "R7.6 list still rc0 with a tampered slot" [ "$r7list_tamper_st" -eq 0 ]
check "R7.6 list marks the swapped arm slot as symlink" \
  grep -q "aarch64=symlink" "$scratch/r7-dual-list-tampered.out"
check "R7.6 verify fails on the symlinked platform slot" [ "$r7verify_bad_st" -ne 0 ]
check "R7.6 verify failure names bin/spawn-gate-linux-aarch64" \
  grep -q "bin/spawn-gate-linux-aarch64 is not a regular non-symlink executable" \
    "$scratch/r7-dual-verify-bad.err"

# --- R8: Codex CR round 1 P1 #3 (explicit failure propagation + pre-rename
#     SHA/mode verification) and P1 #4 (staging escape through an
#     archive-supplied symlinked/non-directory bin or pre-existing slots). ---
echo "== R8: CR1 P1#3/P1#4 propagation, pre-rename verification, staging escape"
r8root=$scratch/r8
mkdir -p "$r8root"

# Three strict executable fixture gates (POSIX shell scripts stand in for the
# pinned release assets; controller.sh never parses ELF itself).
r8g0=$r8root/g0-legacy
r8g1=$r8root/g1-x86
r8g2=$r8root/g2-arm
printf '#!/bin/sh\nprintf "r8-legacy-good\\n"\n' >"$r8g0"
printf '#!/bin/sh\nprintf "r8-x86-good\\n"\n' >"$r8g1"
printf '#!/bin/sh\nprintf "r8-arm-good\\n"\n' >"$r8g2"
chmod 0755 "$r8g0" "$r8g1" "$r8g2"

r8_git_init() { # r8_git_init <dir> -> prints the new repo's .git path
  local d=$1
  mkdir -p "$d"
  git init -q "$d"
  printf '%s\n' "$d/.git"
}
r8_commit() { # r8_commit <repo-dir> <message> -> full commit sha
  local d=$1 msg=$2
  git -C "$d" add -A
  git -C "$d" -c user.name=t -c user.email=t@t commit -q -m "$msg"
  git -C "$d" rev-parse HEAD
}

# A clean commit with no root pnpm-lock.yaml (update then skips the deps
# step) for the positive control and the PATH-shim failure cases.
r8oksrc=$r8root/oksrc
r8okgit=$(r8_git_init "$r8oksrc")
mkdir -p "$r8oksrc/rsi/scenarios"
echo R8OK >"$r8oksrc/rsi/scenarios/which"
R8OK=$(r8_commit "$r8oksrc" R8-OK)

# R8.4a (P1 #4): the archive carries `bin` as a symlink to a directory
# OUTSIDE the staging tree. The old `mkdir -p "$tmp/bin"` accepted the link
# and the slot installs wrote through it into the escape target.
r8symsrc=$r8root/symsrc
r8escape=$r8root/escape-bin
mkdir -p "$r8escape"
r8symgit=$(r8_git_init "$r8symsrc")
ln -s "$r8escape" "$r8symsrc/bin"
R8SYM=$(r8_commit "$r8symsrc" R8-sym-bin)
set +e
ctl update r8symbin "$r8symgit" "$R8SYM" "" "$r8g0" \
  2>"$scratch/r8-symbin.err"
r8sym_st=$?
set -e
check "R8#4a update with an archive symlink at bin fails rc!=0" [ "$r8sym_st" -ne 0 ]
check "R8#4a diagnostic rejects the symlinked bin" \
  grep -q "supplies bin as a symbolic link" "$scratch/r8-symbin.err"
check "R8#4a diagnostic names the symlink target" \
  grep -Fq "$r8escape" "$scratch/r8-symbin.err"
check "R8#4a the update call-site guard reports the failed build" \
  grep -q "controller update: build failed for r8symbin" "$scratch/r8-symbin.err"
check "R8#4a no primary generation is published" \
  [ ! -e "$dir/r8symbin-$R8SYM" ]
check "R8#4a no active pointer is created" [ ! -e "$dir/r8symbin" ]
check "R8#4a no staging temp directory survives" \
  [ -z "$(find "$dir" -maxdepth 1 -name ".r8symbin-$R8SYM.tmp.*" -print -quit)" ]
check "R8#4a no gate bytes escape through the symlink target" \
  [ ! -e "$r8escape/spawn-gate" ]

# R8.4b (P1 #4): the archive itself supplies the exact legacy slot path as
# a regular file; the pre-install archive-slot guard rejects it.
r8slotregsrc=$r8root/slotregsrc
r8slotreggit=$(r8_git_init "$r8slotregsrc")
mkdir -p "$r8slotregsrc/bin"
printf 'archived-legacy-slot-bytes\n' >"$r8slotregsrc/bin/spawn-gate"
R8SLOTREG=$(r8_commit "$r8slotregsrc" R8-slot-regular)
set +e
ctl build r8slotreg "$r8slotreggit" "$R8SLOTREG" "" "$r8g0" \
  2>"$scratch/r8-slotreg.err"
r8slotreg_st=$?
set -e
check "R8#4b an archive-supplied regular bin/spawn-gate is rejected rc!=0" \
  [ "$r8slotreg_st" -ne 0 ]
check "R8#4b diagnostic names the pre-existing slot" \
  grep -q "already supplies bin/spawn-gate in the archive" "$scratch/r8-slotreg.err"
check "R8#4b no generation is published" [ ! -e "$dir/r8slotreg-$R8SLOTREG" ]
check "R8#4b no staging temp survives" \
  [ -z "$(find "$dir" -maxdepth 1 -name ".r8slotreg-$R8SLOTREG.tmp.*" -print -quit)" ]

# R8.4c (P1 #4): the archive supplies a NAMED slot as a symlink to a file
# outside staging; the guard rejects it and the external target stays intact.
r8slotsymsrc=$r8root/slotsymsrc
r8archarmtarget=$r8root/r8-arch-arm-target
printf 'archived-arm-target-bytes\n' >"$r8archarmtarget"
r8slotsymgit=$(r8_git_init "$r8slotsymsrc")
mkdir -p "$r8slotsymsrc/bin"
ln -s "$r8archarmtarget" "$r8slotsymsrc/bin/spawn-gate-linux-aarch64"
R8SLOTSYM=$(r8_commit "$r8slotsymsrc" R8-slot-symlink)
set +e
ctl build r8slotsym "$r8slotsymgit" "$R8SLOTSYM" "" "$r8g0" \
  --gate-linux-aarch64 "$r8g2" 2>"$scratch/r8-slotsym.err"
r8slotsym_st=$?
set -e
check "R8#4c an archive-supplied symlinked named slot is rejected rc!=0" \
  [ "$r8slotsym_st" -ne 0 ]
check "R8#4c diagnostic names the archived named slot" \
  grep -q "already supplies bin/spawn-gate-linux-aarch64 in the archive" "$scratch/r8-slotsym.err"
check "R8#4c the symlink target file outside staging is untouched" \
  [ "$(cat "$r8archarmtarget")" = "archived-arm-target-bytes" ]
check "R8#4c no generation is published" [ ! -e "$dir/r8slotsym-$R8SLOTSYM" ]
check "R8#4c no staging temp survives" \
  [ -z "$(find "$dir" -maxdepth 1 -name ".r8slotsym-$R8SLOTSYM.tmp.*" -print -quit)" ]

# R8.4d (P1 #4): `bin` itself is a regular file in the archive.
r8binfilesrc=$r8root/binfilesrc
r8binfilegit=$(r8_git_init "$r8binfilesrc")
printf 'i-am-a-regular-file-at-bin\n' >"$r8binfilesrc/bin"
R8BINFILE=$(r8_commit "$r8binfilesrc" R8-bin-file)
set +e
ctl build r8binfile "$r8binfilegit" "$R8BINFILE" "" "$r8g0" \
  2>"$scratch/r8-binfile.err"
r8binfile_st=$?
set -e
check "R8#4d an archive with a non-directory bin is rejected rc!=0" \
  [ "$r8binfile_st" -ne 0 ]
check "R8#4d diagnostic says bin is a non-directory" \
  grep -q "supplies bin as a non-directory" "$scratch/r8-binfile.err"
check "R8#4d no generation is published" [ ! -e "$dir/r8binfile-$R8BINFILE" ]

# R8.3a (P1 #3): a PATH shim makes the x86_64 named-slot install fail. In
# the `built=$(build ...)` context bash clears errexit for the build body;
# the explicit `install ... || die` plus the update call-site guard must
# propagate the failure and activate nothing.
r8failshim=$r8root/fail-install-shim
mkdir -p "$r8failshim"
real_install=$(command -v install)
cat >"$r8failshim/install" <<SH
#!/bin/bash
# R8#3a test double: fail the x86_64 named slot install; pass every other
# install invocation through to the real coreutils install.
for a in "\$@"; do
  case "\$a" in
    *spawn-gate-linux-x86_64)
      echo "install-shim: simulated x86_64 slot install failure" >&2
      exit 1
      ;;
  esac
done
exec "$real_install" "\$@"
SH
chmod +x "$r8failshim/install"
set +e
PATH="$r8failshim:$PATH" bash "$script" update r8failinst "$r8okgit" "$R8OK" "" "$r8g0" \
  --gate-linux-x86_64 "$r8g1" --gate-linux-aarch64 "$r8g2" \
  2>"$scratch/r8-failinst.err"
r8failinst_st=$?
set -e
check "R8#3a update with a failing slot install fails rc!=0" [ "$r8failinst_st" -ne 0 ]
check "R8#3a the install failure is propagated with the slot name" \
  grep -q "failed to install x86_64 named slot bin/spawn-gate-linux-x86_64" "$scratch/r8-failinst.err"
check "R8#3a the shim's simulated failure is visible" \
  grep -q "simulated x86_64 slot install failure" "$scratch/r8-failinst.err"
check "R8#3a the update call-site guard fires" \
  grep -q "controller update: build failed for r8failinst" "$scratch/r8-failinst.err"
check "R8#3a no active pointer is created" [ ! -e "$dir/r8failinst" ]
check "R8#3a no generation is published" [ ! -e "$dir/r8failinst-$R8OK" ]
check "R8#3a no staging temp survives" \
  [ -z "$(find "$dir" -maxdepth 1 -name ".r8failinst-$R8OK.tmp.*" -print -quit)" ]

# R8.3b (P1 #3): a PATH shim "installs" the legacy slot but substitutes wrong
# bytes while returning success and a normal mode. The pre-rename SHA-256 +
# mode verification must reject the staged generation before mv.
r8tampershim=$r8root/tamper-install-shim
mkdir -p "$r8tampershim"
cat >"$r8tampershim/install" <<SH
#!/bin/bash
# R8#3b test double: run the real install for the exact legacy destination,
# then overwrite that slot with wrong bytes (keeping 0755). The build's
# pre-rename SHA-256 verification must reject the staged generation.
for a in "\$@"; do
  case "\$a" in
    */bin/spawn-gate)
      "$real_install" "\$@" || exit \$?
      printf 'r8-tampered-wrong-bytes\n' >"\$a"
      chmod 0755 -- "\$a"
      echo "install-shim: substituted wrong bytes into \$a" >&2
      exit 0
      ;;
  esac
done
exec "$real_install" "\$@"
SH
chmod +x "$r8tampershim/install"
set +e
PATH="$r8tampershim:$PATH" bash "$script" update r8wrongbytes "$r8okgit" "$R8OK" "" "$r8g0" \
  --gate-linux-x86_64 "$r8g1" --gate-linux-aarch64 "$r8g2" \
  2>"$scratch/r8-wrongbytes.err"
r8wrong_st=$?
set -e
check "R8#3b update with wrong installed bytes fails rc!=0" [ "$r8wrong_st" -ne 0 ]
check "R8#3b early verification names the legacy slot" \
  grep -q "early gate verification failed for bin/spawn-gate" "$scratch/r8-wrongbytes.err"
check "R8#3b the SHA mismatch diagnostic names the source" \
  grep -q "bytes do not match the requested source" "$scratch/r8-wrongbytes.err"
check "R8#3b the tampering shim is visible in the log" \
  grep -q "substituted wrong bytes" "$scratch/r8-wrongbytes.err"
check "R8#3b no active pointer is created" [ ! -e "$dir/r8wrongbytes" ]
check "R8#3b no generation is published" [ ! -e "$dir/r8wrongbytes-$R8OK" ]
check "R8#3b no staging temp survives" \
  [ -z "$(find "$dir" -maxdepth 1 -name ".r8wrongbytes-$R8OK.tmp.*" -print -quit)" ]
check "R8#3b the trusted source gate is untouched" grep -q "r8-legacy-good" "$r8g0"

# R8.5 positive control: the hardened build/verify/rename path still accepts
# a clean all-three-slot update, publishes the plain primary and activates it.
r8good_primary=$dir/r8good-$R8OK
set +e
ctl update r8good "$r8okgit" "$R8OK" "" "$r8g0" \
  --gate-linux-x86_64 "$r8g1" --gate-linux-aarch64 "$r8g2" \
  >"$scratch/r8-good-update.out" 2>"$scratch/r8-good-update.err"
r8good_st=$?
set -e
check "R8.5 clean all-three-slot update rc0" [ "$r8good_st" -eq 0 ]
check "R8.5 update is stdout-silent (the pointer is the contract)" \
  [ ! -s "$scratch/r8-good-update.out" ]
check "R8.5 update logs the plain primary build success" \
  grep -q "controller: built r8good-$R8OK" "$scratch/r8-good-update.err"
check "R8.5 the active pointer names the new primary" \
  [ "$(readlink "$dir/r8good" 2>/dev/null)" = "r8good-$R8OK" ]
for r8slot in spawn-gate spawn-gate-linux-x86_64 spawn-gate-linux-aarch64; do
  check "R8.5 slot $r8slot passes verification as a strict regular 0555 executable" \
    bash -c 'p=$1; [ ! -L "$p" ] && [ -f "$p" ] && [ -x "$p" ] && [ "$(stat -c %a "$p")" = 555 ]' \
    _ "$r8good_primary/bin/$r8slot"
done
check "R8.5 legacy slot bytes are the trusted source" cmp -s "$r8g0" "$r8good_primary/bin/spawn-gate"
check "R8.5 x86 slot bytes are the trusted source" cmp -s "$r8g1" "$r8good_primary/bin/spawn-gate-linux-x86_64"
check "R8.5 arm slot bytes are the trusted source" cmp -s "$r8g2" "$r8good_primary/bin/spawn-gate-linux-aarch64"
check "R8.5 the update log records all three slot installs" \
  bash -c 'grep -q "installed bin/spawn-gate from $1" "$2" && grep -q "installed bin/spawn-gate-linux-x86_64 from $3" "$2" && grep -q "installed bin/spawn-gate-linux-aarch64 from $4" "$2"' \
  _ "$r8g0" "$scratch/r8-good-update.err" "$r8g1" "$r8g2"

# --- R9: round-2 review P1 #4 (archive marker redirect + early verify
#     ordering) and P2 #5 (write_pin failure propagation). ---
echo "== R9: CR2 P1#4 marker redirect / early verification ordering, P2#5 pin guard"
r9root=$scratch/r9
mkdir -p "$r9root"

# A strict executable fixture gate (POSIX shell stand-in for a release asset;
# controller.sh never parses ELF itself).
r9g0=$r9root/g0-legacy
printf '#!/bin/sh\nprintf "r9-legacy-good\\n"\n' >"$r9g0"
chmod 0755 "$r9g0"

# R9.1 (P1 #4): an archive that supplies .controller/.deps as symlinks to
# outside sentinel files must be rejected by the new marker guard BEFORE the
# marker writes can follow the links and redirect bytes outside staging.
# r9_mark_arm <arm-name> <marker-list> <expected-diagnostic-marker>
r9_mark_arm() {
  local arm=$1 markers=$2 expect=$3
  local src=$r9root/mark-$arm-src gitdir sentinel needle sha err out st
  src=$r9root/mark-$arm-src
  gitdir=$(r8_git_init "$src")
  for m in $markers; do
    sentinel=$r9root/mark-$arm-$m.sentinel
    needle="r9-$arm-$m-outside-sentinel-bytes"
    printf '%s\n' "$needle" >"$sentinel"
    ln -s -- "$sentinel" "$src/$m"
  done
  sha=$(r8_commit "$src" "R9-mark-$arm")
  err=$scratch/r9-mark-$arm.err
  out=$scratch/r9-mark-$arm.out
  st=0
  set +e
  ctl build "r9mark$arm" "$gitdir" "$sha" "" "$r9g0" >"$out" 2>"$err"
  st=$?
  set -e
  check "R9#1$arm archive marker symlink(s) ($markers) rejected rc!=0" \
    [ "$st" -ne 0 ]
  check "R9#1$arm the marker guard names the archived $expect entry" \
    grep -q "already supplies $expect in the archive" "$err"
  for m in $markers; do
    sentinel=$r9root/mark-$arm-$m.sentinel
    needle="r9-$arm-$m-outside-sentinel-bytes"
    check "R9#1$arm outside $m sentinel remains a regular file with its bytes" \
      bash -c 'p=$1; needle=$2; [ -f "$p" ] && [ ! -L "$p" ] && grep -Fq -- "$needle" "$p"' \
      _ "$sentinel" "$needle"
  done
  check "R9#1$arm no generation is published" [ ! -e "$dir/r9mark$arm-$sha" ]
  check "R9#1$arm no staging temp survives" \
    [ -z "$(find "$dir" -maxdepth 1 -name ".r9mark$arm-$sha.tmp.*" -print -quit)" ]
}
r9_mark_arm both ".controller .deps" ".controller"
r9_mark_arm c ".controller" ".controller"
r9_mark_arm d ".deps" ".deps"

# R9.2 (P1 #4 ordering): a sha256sum PATH shim returns a wrong digest for
# hashes of staged gate slots while exec'ing the real sha256sum for every
# other argument (source gates, git pipe input). It logs whether the staging
# root's .controller marker exists at each staged hash. The early loop runs
# before the marker write, so the log must contain marker=marker-absent and
# never marker=marker-present; the build must abort with the new early
# phrase plus the helper's own mismatch phrase, publishing nothing.
r9shimsrc=$r9root/shimsrc
r9shimgit=$(r8_git_init "$r9shimsrc")
mkdir -p "$r9shimsrc/rsi/scenarios"
echo R9-SHIM >"$r9shimsrc/rsi/scenarios/which"
R9SHIM=$(r8_commit "$r9shimsrc" R9-shim-order)

r9shimdir=$r9root/sha-shim
mkdir -p "$r9shimdir"
r9_real_sha=$(command -v sha256sum)
r9_shim_log=$scratch/r9-sha-shim.log
: >"$r9_shim_log"
cat >"$r9shimdir/sha256sum" <<'R9_SHA_SHIM_EOF'
#!/bin/bash
# R9#2 test double: observe the early-verify ordering and force a staged
# digest mismatch. Staged slot paths live under a mktemp staging dir whose
# basename contains ".tmp."; everything else delegates to the real sha256sum.
for arg in "$@"; do
  case "$arg" in
    *".tmp."*"/bin/spawn-gate"|*".tmp."*"/bin/spawn-gate-linux-"*)
      stage=${arg%/bin/*}
      if [ -e "$stage/.controller" ] || [ -L "$stage/.controller" ]; then
        printf '%s\n' 'marker=marker-present' >>"$R9_SHIM_LOG"
      else
        printf '%s\n' 'marker=marker-absent' >>"$R9_SHIM_LOG"
      fi
      printf '%s  %s\n' '0000000000000000000000000000000000000000000000000000000000000000' "$arg"
      exit 0
      ;;
  esac
done
exec "$R9_REAL_SHA256" "$@"
R9_SHA_SHIM_EOF
chmod 0755 "$r9shimdir/sha256sum"

r9shim_err=$scratch/r9-shim-order.err
r9shim_out=$scratch/r9-shim-order.out
r9shim_st=0
export R9_SHIM_LOG="$r9_shim_log" R9_REAL_SHA256="$r9_real_sha"
set +e
PATH="$r9shimdir:$PATH" ctl build r9shim "$r9shimgit" "$R9SHIM" "" "$r9g0" \
  >"$r9shim_out" 2>"$r9shim_err"
r9shim_st=$?
set -e
unset R9_SHIM_LOG R9_REAL_SHA256
check "R9#2 the sha-shim forced staged mismatch fails rc!=0" [ "$r9shim_st" -ne 0 ]
check "R9#2 the new early verification phrase names the legacy slot" \
  grep -q "early gate verification failed for bin/spawn-gate" "$r9shim_err"
check "R9#2 the helper's SHA mismatch diagnostic is present" \
  grep -q "bytes do not match the requested source" "$r9shim_err"
check "R9#2 the shim observed marker-absent while hashing the staged slot" \
  grep -q "marker=marker-absent" "$r9_shim_log"
check "R9#2 the staging marker was never present during slot hashing" \
  bash -c '! grep -q "marker=marker-present" "$1"' _ "$r9_shim_log"
check "R9#2 exactly one staged-slot hash was attempted before the abort" \
  [ "$(wc -l <"$r9_shim_log")" -eq 1 ]
check "R9#2 no active pointer is created" [ ! -e "$dir/r9shim" ]
check "R9#2 no generation is published" [ ! -e "$dir/r9shim-$R9SHIM" ]
check "R9#2 no staging temp survives" \
  [ -z "$(find "$dir" -maxdepth 1 -name ".r9shim-$R9SHIM.tmp.*" -print -quit)" ]
check "R9#2 the trusted source gate is untouched" grep -Fq "r9-legacy-good" "$r9g0"

# R9.3 (P2 #5): after a good build+activate+update, replace $dir/.pins (a
# directory holding pin markers) with a regular file. The same-commit build
# takes the surviving-generation reuse path and reaches the hardened
# write_pin, whose mkdir now fails and returns 1; the guarded call site dies
# with the build-pin diagnostic and prints no path. The update dispatch must
# propagate that failure. The live symlink and the regular-file blocker must
# both survive unchanged.
r9pinsrc=$r9root/pinsrc
r9pinsgit=$(r8_git_init "$r9pinsrc")
mkdir -p "$r9pinsrc/rsi/scenarios"
echo R9-PINS >"$r9pinsrc/rsi/scenarios/which"
R9PINS=$(r8_commit "$r9pinsrc" R9-pins-blocker)
r9pinsprimary=$dir/r9pins-$R9PINS

set +e
ctl build r9pins "$r9pinsgit" "$R9PINS" "" "$r9g0" \
  >"$scratch/r9-pins-build-good.out" 2>"$scratch/r9-pins-build-good.err"
r9pins_build_good_st=$?
ctl activate r9pins "$r9pinsprimary" \
  >"$scratch/r9-pins-activate.out" 2>"$scratch/r9-pins-activate.err"
r9pins_act_st=$?
ctl update r9pins "$r9pinsgit" "$R9PINS" "" "$r9g0" \
  >"$scratch/r9-pins-update-good.out" 2>"$scratch/r9-pins-update-good.err"
r9pins_update_good_st=$?
set -e
check "R9#3 good initial build rc0" [ "$r9pins_build_good_st" -eq 0 ]
check "R9#3 good activate rc0" [ "$r9pins_act_st" -eq 0 ]
check "R9#3 good update rc0" [ "$r9pins_update_good_st" -eq 0 ]
r9_live_before=$(readlink "$dir/r9pins" 2>/dev/null || true)
check "R9#3 the live pointer names the plain primary before sabotage" \
  [ "$r9_live_before" = "r9pins-$R9PINS" ]

# Sabotage: .pins is a directory with markers; replace it with a regular
# file (the suite's own scratch tree; the EXIT cleanup removes all of it).
rm -rf -- "$dir/.pins"
printf 'r9-pins-blocker-regular-file\n' >"$dir/.pins"
check "R9#3 the .pins blocker is a regular non-symlink file" \
  bash -c 'p=$1; [ -f "$p" ] && [ ! -L "$p" ]' _ "$dir/.pins"

set +e
ctl build r9pins "$r9pinsgit" "$R9PINS" "" "$r9g0" \
  >"$scratch/r9-pins-build-bad.out" 2>"$scratch/r9-pins-build-bad.err"
r9pins_build_bad_st=$?
ctl update r9pins "$r9pinsgit" "$R9PINS" "" "$r9g0" \
  >"$scratch/r9-pins-update-bad.out" 2>"$scratch/r9-pins-update-bad.err"
r9pins_update_bad_st=$?
set -e
check "R9#3 build with a regular file at .pins fails rc!=0" \
  [ "$r9pins_build_bad_st" -ne 0 ]
check "R9#3 the failed reuse build prints no generation path" \
  [ ! -s "$scratch/r9-pins-build-bad.out" ]
check "R9#3 build reports the write-pin failure for the reused generation" \
  grep -q "failed to write the build pin for r9pins-$R9PINS" \
    "$scratch/r9-pins-build-bad.err"
check "R9#3 update with a regular file at .pins fails rc!=0" \
  [ "$r9pins_update_bad_st" -ne 0 ]
check "R9#3 the failed update prints nothing to stdout" \
  [ ! -s "$scratch/r9-pins-update-bad.out" ]
check "R9#3 update propagates the failed build" \
  grep -q "controller update: build failed for r9pins" \
    "$scratch/r9-pins-update-bad.err"
check "R9#3 the update stderr also carries the write-pin diagnostic" \
  grep -q "failed to write the build pin for r9pins-$R9PINS" \
    "$scratch/r9-pins-update-bad.err"
check "R9#3 the live symlink still names the recorded generation" \
  [ "$(readlink "$dir/r9pins" 2>/dev/null || true)" = "$r9_live_before" ]
check "R9#3 the .pins blocker remains the regular file with its bytes" \
  bash -c 'p=$1; [ -f "$p" ] && [ ! -L "$p" ] && grep -Fq "r9-pins-blocker-regular-file" "$p"' \
  _ "$dir/.pins"
check "R9#3 the failed reuse build leaves no staging temp" \
  [ -z "$(find "$dir" -maxdepth 1 -name ".r9pins-$R9PINS.tmp.*" -print -quit)" ]

# --- R10: issue #534 build-time controller slot manifest (.controller-slots)
#     records the expected slot set with size + SHA-256; verify enforces
#     presence/digest in both directions and the reuse/complete predicate
#     rejects a tampered generation; markerless pre-#534 generations keep
#     the historical verify behavior. ---
echo "== R10: build-time slot digest metadata, verify and reuse enforcement"
# R9#3 leaves $dir/.pins as a regular-file blocker to prove write_pin failure
# propagation; R10 builds real generations again, so restore the pins dir.
rm -f -- "$dir/.pins"
mkdir -p -- "$dir/.pins"
r10root=$scratch/r10
r10src=$r10root/src
mkdir -p "$r10src/rsi/scenarios"
git init -q "$r10src"
r10_commit() { # r10_commit <src> <label> -> full sha
  local src=$1 label=$2
  mkdir -p "$src/rsi/scenarios"
  echo "$label" >"$src/rsi/scenarios/which"
  git -C "$src" add -A
  git -C "$src" -c user.name=t -c user.email=t@t commit -q -m "$label"
  git -C "$src" rev-parse HEAD
}
R10A=$(r10_commit "$r10src" R10-A)
r10leg=$r10root/leg-gate
r10x86=$r10root/x86-gate
r10arm=$r10root/arm-gate
printf '#!/bin/sh\nprintf "r10-legacy-marker\\n"\n' >"$r10leg"
printf '#!/bin/sh\nprintf "r10-x86-marker\\n"\n' >"$r10x86"
printf '#!/bin/sh\nprintf "r10-arm-marker\\n"\n' >"$r10arm"
chmod 0755 "$r10leg" "$r10x86" "$r10arm"
r10_leg_sha=$(sha256sum "$r10leg" | awk '{ print $1 }')
r10_x86_sha=$(sha256sum "$r10x86" | awk '{ print $1 }')
r10_arm_sha=$(sha256sum "$r10arm" | awk '{ print $1 }')
r10_leg_size=$(stat -c %s "$r10leg")
r10_x86_size=$(stat -c %s "$r10x86")
r10_arm_size=$(stat -c %s "$r10arm")
# The composite gate-set suffix the dual build's content-addressed name uses.
r10_gate8=$(
  {
    printf 'spawn-controller-gate-set-v1\n'
    printf 'legacy\tbin/spawn-gate\t%s\t%s\n' "$r10_leg_size" "$r10_leg_sha"
    printf 'x86_64\tbin/spawn-gate-linux-x86_64\t%s\t%s\n' "$r10_x86_size" "$r10_x86_sha"
    printf 'aarch64\tbin/spawn-gate-linux-aarch64\t%s\t%s\n' "$r10_arm_size" "$r10_arm_sha"
  } | sha256sum | awk '{ print substr($1,1,8) }'
)

# R10.1: a dual-arch build publishes the manifest with the exact records.
r10dual=$dir/r10dual-$R10A
set +e
r10_out=$(ctl build r10dual "$r10src/.git" "$R10A" "" "$r10leg" \
  --gate-linux-x86_64 "$r10x86" --gate-linux-aarch64 "$r10arm" \
  2>"$scratch/r10-build.err")
r10_build_st=$?
set -e
check "R10.1 dual build rc0 and publishes the plain primary" \
  bash -c 'st=$1; out=$2; want=$3; [ "$st" -eq 0 ] && [ "$out" = "$want" ]' \
  _ "$r10_build_st" "$r10_out" "$r10dual"
check "R10.1 .controller-slots is a regular file" \
  bash -c '[ -f "$1" ] && [ ! -L "$1" ]' _ "$r10dual/.controller-slots"
check "R10.1 manifest header is the v1 record" \
  grep -qxF 'spawn-controller-slots-v1' "$r10dual/.controller-slots"
check "R10.1 manifest second line names the commit" \
  [ "$(sed -n '2p' "$r10dual/.controller-slots")" = "$R10A" ]
check "R10.1 manifest records the legacy size and SHA-256" \
  grep -qF $'legacy\tbin/spawn-gate\t'"$r10_leg_size"$'\t'"$r10_leg_sha" \
    "$r10dual/.controller-slots"
check "R10.1 manifest records the x86_64 size and SHA-256" \
  grep -qF $'x86_64\tbin/spawn-gate-linux-x86_64\t'"$r10_x86_size"$'\t'"$r10_x86_sha" \
    "$r10dual/.controller-slots"
check "R10.1 manifest records the aarch64 size and SHA-256" \
  grep -qF $'aarch64\tbin/spawn-gate-linux-aarch64\t'"$r10_arm_size"$'\t'"$r10_arm_sha" \
    "$r10dual/.controller-slots"
check "R10.1 manifest has exactly the header, commit and three records" \
  [ "$(wc -l <"$r10dual/.controller-slots")" = 5 ]

# R10.2: verify compares against the record and prints the same fields.
ctl activate r10dual "$r10dual" >"$scratch/r10-activate.out" 2>&1
set +e
ctl verify r10dual >"$scratch/r10-verify.out" 2>"$scratch/r10-verify.err"
r10v_st=$?
set -e
check "R10.2 verify rc0 on the manifest-backed dual generation" [ "$r10v_st" -eq 0 ]
check "R10.2 verify reports the recorded legacy digest" \
  grep -q "gate-sha256=$r10_leg_sha" "$scratch/r10-verify.out"
check "R10.2 verify reports the recorded x86_64 digest" \
  grep -q "gate-linux-x86_64-sha256=$r10_x86_sha" "$scratch/r10-verify.out"
check "R10.2 verify reports the recorded aarch64 digest" \
  grep -q "gate-linux-aarch64-sha256=$r10_arm_sha" "$scratch/r10-verify.out"

# R10.3: a legacy-only build writes a one-record manifest; verify stays green
# with the historical gate-sha256 field.
r10leg_gen=$dir/r10leg-$R10A
ctl build r10leg "$r10src/.git" "$R10A" "" "$r10leg" \
  >"$scratch/r10-leg-build.out" 2>"$scratch/r10-leg-build.err"
check "R10.3 legacy-only manifest has header+commit+one record (3 lines)" \
  [ "$(wc -l <"$r10leg_gen/.controller-slots")" = 3 ]
check "R10.3 legacy manifest records only bin/spawn-gate" \
  bash -c 'm=$1; grep -q "^legacy	bin/spawn-gate	" "$m" && ! grep -q "spawn-gate-linux" "$m"' \
  _ "$r10leg_gen/.controller-slots"
ctl activate r10leg "$r10leg_gen" >/dev/null 2>&1
set +e
ctl verify r10leg >"$scratch/r10-leg-verify.out" 2>"$scratch/r10-leg-verify.err"
r10legv_st=$?
set -e
check "R10.3 legacy-only manifest verify rc0" [ "$r10legv_st" -eq 0 ]
check "R10.3 legacy verify keeps the gate-sha256 line" \
  grep -q "gate-sha256=$r10_leg_sha" "$scratch/r10-leg-verify.out"

# R10.4: the 4-arg (no gate) build records the empty slot set and verify
# prints the historical 4-arg note.
r10none_gen=$dir/r10none-$R10A
ctl build r10none "$r10src/.git" "$R10A" "" \
  >"$scratch/r10-none-build.out" 2>"$scratch/r10-none-build.err"
check "R10.4 empty-set manifest has only header and commit (2 lines)" \
  [ "$(wc -l <"$r10none_gen/.controller-slots")" = 2 ]
ctl activate r10none "$r10none_gen" >/dev/null 2>&1
set +e
ctl verify r10none >"$scratch/r10-none-verify.out" 2>"$scratch/r10-none-verify.err"
r10nonev_st=$?
set -e
check "R10.4 no-gate generation verify rc0" [ "$r10nonev_st" -eq 0 ]
check "R10.4 verify prints the 4-arg build-form note" \
  grep -q "(no bin/spawn-gate: 4-arg build form)" "$scratch/r10-none-verify.out"

# R10.5: mutating a recorded slot's bytes makes verify fail against the
# build-time record (size/digest), naming the record.
chmod u+w "$r10dual/bin/spawn-gate-linux-aarch64"
printf 'r10-tampered-arm-bytes\n' >>"$r10dual/bin/spawn-gate-linux-aarch64"
set +e
ctl verify r10dual >"$scratch/r10-tamper-verify.out" 2>"$scratch/r10-tamper-verify.err"
r10tamper_st=$?
set -e
check "R10.5 a byte-tampered recorded slot fails verify" [ "$r10tamper_st" -ne 0 ]
check "R10.5 failure names the build-time record mismatch" \
  grep -q "does not match the build-time record" "$scratch/r10-tamper-verify.err"

# R10.6: falsifying the manifest digest itself is caught (the installed bytes
# no longer equal the record).
chmod u+w "$r10leg_gen/.controller-slots"
awk 'BEGIN{OFS="\t"} /^legacy\t/ { $4="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" } { print }' \
  "$r10leg_gen/.controller-slots" >"$scratch/r10-manifest.new"
cat "$scratch/r10-manifest.new" >"$r10leg_gen/.controller-slots"
set +e
ctl verify r10leg >"$scratch/r10-manifest-tamper.out" 2>"$scratch/r10-manifest-tamper.err"
r10mt_st=$?
set -e
check "R10.6 a falsified manifest digest fails verify" [ "$r10mt_st" -ne 0 ]
check "R10.6 failure names the .controller-slots record" \
  grep -q "SHA-256 does not match the build-time .controller-slots record" \
    "$scratch/r10-manifest-tamper.err"

# R10.7: removing a recorded slot is a presence failure naming the slot.
r10miss_gen=$dir/r10miss-$R10A
ctl build r10miss "$r10src/.git" "$R10A" "" "$r10leg" \
  >/dev/null 2>"$scratch/r10-miss-build.err"
ctl activate r10miss "$r10miss_gen" >/dev/null 2>&1
chmod -R u+w "$r10miss_gen"
rm -f -- "$r10miss_gen/bin/spawn-gate"
set +e
ctl verify r10miss >"$scratch/r10-missing-verify.out" 2>"$scratch/r10-missing-verify.err"
r10missv_st=$?
set -e
check "R10.7 a missing recorded slot fails verify" [ "$r10missv_st" -ne 0 ]
check "R10.7 failure names bin/spawn-gate as not a strict executable" \
  grep -q "bin/spawn-gate is not a regular non-symlink executable" \
    "$scratch/r10-missing-verify.err"

# R10.8: a generation without .controller-slots (a pre-#534 legacy build)
# keeps the historical verify behavior and output.
r10old_gen=$dir/r10old-$R10A
ctl build r10old "$r10src/.git" "$R10A" "" "$r10leg" \
  >/dev/null 2>"$scratch/r10-old-build.err"
chmod u+w "$r10old_gen"
rm -f -- "$r10old_gen/.controller-slots"
ctl activate r10old "$r10old_gen" >/dev/null 2>&1
set +e
ctl verify r10old >"$scratch/r10-old-verify.out" 2>"$scratch/r10-old-verify.err"
r10oldv_st=$?
set -e
check "R10.8 markerless legacy generation still verifies rc0" [ "$r10oldv_st" -eq 0 ]
check "R10.8 legacy verify reports the gate digest" \
  grep -q "gate-sha256=$r10_leg_sha" "$scratch/r10-old-verify.out"
check "R10.8 legacy verify emits no manifest error" \
  bash -c '! grep -q "controller-slots" "$1"' _ "$scratch/r10-old-verify.err"

# R10.9: reuse must enforce the record too. r10dual's active primary carries
# the R10.5 tampered arm slot; rebuilding the SAME request must not reuse it
# and must publish the content-addressed gate generation instead, leaving
# the tampered primary intact (it becomes .prev on the activate below).
set +e
r10_reuse_out=$(ctl build r10dual "$r10src/.git" "$R10A" "" "$r10leg" \
  --gate-linux-x86_64 "$r10x86" --gate-linux-aarch64 "$r10arm" \
  2>"$scratch/r10-reuse-build.err")
r10_reuse_st=$?
set -e
check "R10.9 rebuild against a tampered active generation rc0 (publishes fresh)" \
  [ "$r10_reuse_st" -eq 0 ]
check "R10.9 the tampered primary is not reused" \
  [ "$r10_reuse_out" != "$r10dual" ]
check "R10.9 the fresh generation is the composite gate8 name" \
  bash -c 'base=${1##*/}; [ "$base" = "r10dual-'"$R10A"'-'"$r10_gate8"'" ]' _ "$r10_reuse_out"
check "R10.9 the tampered primary is left intact with its mutated bytes" \
  grep -q "r10-tampered-arm-bytes" "$r10dual/bin/spawn-gate-linux-aarch64"
ctl activate r10dual "$r10_reuse_out" >/dev/null 2>&1
set +e
ctl verify r10dual >"$scratch/r10-reuse-verify.out" 2>"$scratch/r10-reuse-verify.err"
r10_reusev_st=$?
set -e
check "R10.9 the freshly published generation verifies green" [ "$r10_reusev_st" -eq 0 ]
check "R10.9 the active pointer now names the fresh gate generation" \
  [ "$(readlink "$dir/r10dual" 2>/dev/null || true)" = "${r10_reuse_out##*/}" ]

# R10.10: an archive that supplies .controller-slots is rejected before any
# marker write, exactly like .controller/.deps.
r10mark_src=$r10root/markersrc
mkdir -p "$r10mark_src/rsi/scenarios"
echo R10-marker >"$r10mark_src/rsi/scenarios/which"
printf 'spawn-controller-slots-v1\n' >"$r10mark_src/.controller-slots"
git init -q "$r10mark_src"
git -C "$r10mark_src" add -A
git -C "$r10mark_src" -c user.name=t -c user.email=t@t commit -q -m R10-marker
R10MARK=$(git -C "$r10mark_src" rev-parse HEAD)
set +e
ctl build r10mark "$r10mark_src/.git" "$R10MARK" "" "$r10leg" \
  >"$scratch/r10-marker-build.out" 2>"$scratch/r10-marker-build.err"
r10mark_st=$?
set -e
check "R10.10 an archive-supplied .controller-slots is refused" [ "$r10mark_st" -ne 0 ]
check "R10.10 refusal names .controller-slots" \
  grep -q "already supplies .controller-slots in the archive" "$scratch/r10-marker-build.err"
check "R10.10 the refused build prints no generation path" \
  [ ! -s "$scratch/r10-marker-build.out" ]

echo "== #677 baseline smoke: build, update and activate refuse a controller tree that cannot gate"
# The controller's own check-features.sh, run with a stand-in spawn whose
# `features check --gate` fails a registry "check" naming a script the gate
# directory lacks, and fails when it is shown build's .controller-slots (the
# smoke must check the commit's files, not what build adds to them).
s677=$scratch/s677
fake_spawn=$scratch/fake-spawn
cat >"$fake_spawn" <<'SH'
#!/bin/sh
[ "$1 $2" = "features check" ] || exit 64
shift 2
while [ $# -gt 1 ]; do
  case $1 in --root) root=$2 ;; --registry) reg=$2 ;; --gate) gate=$2 ;; esac
  shift 2
done
[ -n "${gate-}" ] || { echo "no --gate"; exit 1; }
[ ! -e "$root/.controller-slots" ] || { echo "checked build's .controller-slots"; exit 1; }
bad=0
for s in $(sed -n 's/.*"check": *"\([^"]*\)".*/\1/p' "$reg"); do
  [ -f "$gate/$s" ] || { echo "the gate lacks $s"; bad=1; }
done
echo "feature coverage (fake) - in_scope=1 covered=1 wild=0 stale=0 multi_feature=0 excluded=0 orphans=0 invalid_relations=$bad"
exit "$bad"
SH
chmod +x "$fake_spawn"
git init -q "$s677"
commit677() { # commit677 <message> <script the registry names>|none|noscenarios
  rm -rf "$s677/rsi" "$s677/docs"
  if [ "$2" != noscenarios ]; then
    mkdir -p "$s677/rsi/scenarios"
    printf '#!/bin/sh\necho ok\n' >"$s677/rsi/scenarios/010.sh"
  fi
  if [ "$2" != none ] && [ "$2" != noscenarios ]; then
    cp "$repo/rsi/scenarios/check-features.sh" "$s677/rsi/scenarios/check-features.sh"
    mkdir -p "$s677/docs/feature-map"
    printf '{"features":[{"id":"f","check":"%s"}]}\n' "$2" >"$s677/docs/feature-map/registry.json"
  fi
  echo "$1" >"$s677/README"
  git -C "$s677" add -A
  git -C "$s677" -c user.name=t -c user.email=t@t commit -q -m "$1"
  git -C "$s677" rev-parse HEAD
}
G1=$(commit677 G1 010.sh)
G2=$(commit677 G2 010.sh)
BAD=$(commit677 BAD 011.sh)
NOSC=$(commit677 NOSC noscenarios)
links677() { printf '%s %s' "$(readlink "$dir/t677" 2>/dev/null)" "$(readlink "$dir/t677.prev" 2>/dev/null)"; }
run677() { # run677 <tag> <controller.sh args...>: status in $st677
  local tag=$1
  shift
  set +e
  SPAWN_BIN=${SPAWN_BIN677-$fake_spawn} ctl "$@" >"$scratch/677-$tag.out" 2>"$scratch/677-$tag.err"
  st677=$?
  set -e
}

# 3. A matching check-features.sh + registry.json passes all three verbs.
run677 build-ok build t677 "$s677/.git" "$G1"
check "#677 build of a tree whose registry's scripts are all there rc0" [ "$st677" -eq 0 ]
check "#677 it prints the generation" [ "$(cat "$scratch/677-build-ok.out")" = "$dir/t677-$G1" ]
check "#677 it says the smoke passed" grep -q "baseline smoke passed" "$scratch/677-build-ok.err"
run677 activate-ok activate t677 "$dir/t677-$G1"
check "#677 activate of it rc0" [ "$st677" -eq 0 ]
check "#677 activate smoked it before the swap" grep -q "baseline smoke passed" "$scratch/677-activate-ok.err"
run677 update-ok update t677 "$s677/.git" "$G2"
check "#677 update to the next good commit rc0" [ "$st677" -eq 0 ]
check "#677 t677 is G2 with G1 before it" [ "$(links677)" = "t677-$G2 t677-$G1" ]

# 1. A missing or empty rsi/scenarios refuses all three verbs.
run677 build-nosc build t677 "$s677/.git" "$NOSC"
check "#677 build of a tree without rsi/scenarios fails" [ "$st677" -ne 0 ]
check "#677 it says MissingScenariosDir" grep -q "MissingScenariosDir" "$scratch/677-build-nosc.err"
check "#677 it publishes and prints nothing" \
  bash -c '[ ! -s "$1" ] && [ ! -e "$2" ]' _ "$scratch/677-build-nosc.out" "$dir/t677-$NOSC"
run677 update-nosc update t677 "$s677/.git" "$NOSC"
check "#677 update to it fails" [ "$st677" -ne 0 ]
check "#677 update says MissingScenariosDir" grep -q "MissingScenariosDir" "$scratch/677-update-nosc.err"
empty677=t677-$(printf '%040d' 677)
mkdir -p "$dir/$empty677/rsi/scenarios"
printf '%040d\n' 677 >"$dir/$empty677/.controller"
run677 activate-empty activate t677 "$empty677"
check "#677 activate of a generation with an empty rsi/scenarios fails" [ "$st677" -ne 0 ]
check "#677 activate says MissingScenariosDir" grep -q "MissingScenariosDir" "$scratch/677-activate-empty.err"
check "#677 the links are still G2 and G1" [ "$(links677)" = "t677-$G2 t677-$G1" ]

# 2. A registry naming a scenario the controller lacks refuses all three.
run677 build-bad build t677 "$s677/.git" "$BAD"
check "#677 build of a tree whose registry names a missing script fails" [ "$st677" -ne 0 ]
check "#677 it says BaselineCheckFailed" grep -q "BaselineCheckFailed" "$scratch/677-build-bad.err"
check "#677 it names the missing script" grep -q "the gate lacks 011.sh" "$scratch/677-build-bad.err"
check "#677 it publishes and prints nothing" \
  bash -c '[ ! -s "$1" ] && [ ! -e "$2" ]' _ "$scratch/677-build-bad.out" "$dir/t677-$BAD"
run677 update-bad update t677 "$s677/.git" "$BAD"
check "#677 update to it fails with BaselineCheckFailed" \
  bash -c '[ "$1" -ne 0 ] && grep -q BaselineCheckFailed "$2"' _ "$st677" "$scratch/677-update-bad.err"
cp -a "$dir/t677-$G2" "$dir/t677-$BAD"
chmod -R u+w "$dir/t677-$BAD"
printf '%s\n' "$BAD" >"$dir/t677-$BAD/.controller"
printf '{"features":[{"id":"f","check":"011.sh"}]}\n' >"$dir/t677-$BAD/docs/feature-map/registry.json"
run677 activate-bad activate t677 "t677-$BAD"
check "#677 activate of a generation built elsewhere with that registry fails" \
  bash -c '[ "$1" -ne 0 ] && grep -q BaselineCheckFailed "$2"' _ "$st677" "$scratch/677-activate-bad.err"
SPAWN_BIN677=$scratch/no-such-spawn run677 activate-nobin activate t677 "t677-$G1"
check "#677 activate with no spawn to run the check fails closed (exit 2)" \
  bash -c '[ "$1" -ne 0 ] && grep -q "check-features.sh exited 2" "$2"' _ "$st677" "$scratch/677-activate-nobin.err"
mkdir -p "$scratch/path677"
ln -sf "$fake_spawn" "$scratch/path677/spawn"
PATH=$scratch/path677:$PATH SPAWN_BIN677='' run677 activate-emptybin activate t677 "t677-$G1"
check "#677 an explicitly empty SPAWN_BIN fails closed even with a spawn on PATH" \
  bash -c '[ "$1" -ne 0 ] && grep -q BaselineCheckFailed "$2"' _ "$st677" "$scratch/677-activate-emptybin.err"
SPAWN_CONTROLLER_SMOKE_TARGET=$scratch run677 activate-notarget activate t677 "t677-$G1"
check "#677 a SPAWN_CONTROLLER_SMOKE_TARGET without a registry fails closed" \
  bash -c '[ "$1" -ne 0 ] && grep -q "SPAWN_CONTROLLER_SMOKE_TARGET .* holds no" "$2"' _ "$st677" "$scratch/677-activate-notarget.err"
check "#677 the links are still G2 and G1" [ "$(links677)" = "t677-$G2 t677-$G1" ]
SPAWN_BIN677=$scratch/no-such-spawn run677 switch-back switch t677 "$G1"
check "#677 switch (rollback) to G1 is not re-judged, even with no spawn" \
  bash -c '[ "$1" -eq 0 ] && [ "$(readlink "$2")" = "t677-$3" ]' _ "$st677" "$dir/t677" "$G1"

echo
if [ "$failures" -eq 0 ]; then echo "test-controller: all passed"; else
  echo "test-controller: $failures failed"
  exit 1
fi
