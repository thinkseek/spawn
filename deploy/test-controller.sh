#!/usr/bin/env bash
# Contract suite for deploy/controller.sh against scratch live/repo dirs:
#   - build, reflink fallback, read-only tree, lockfile check, deps store
#   - packaged gate binary (5th arg) & bad-arg refusals
#   - same-commit gap-free generations, content-addressed reuse, .g<N> fallback
#   - atomic switch/activate under concurrent reader, live holder retention,
#     symlinked $SPAWN_LIVE physical-path matching, list/verify/gc
#   - R4-R6 pin lifecycle, root read-only pre-rename, ns-mtime ordering,
#     comma-locale LC_NUMERIC safety, unbounded .g<N> allocation
#   - R7-R10 dual-arch gate slots, composite fingerprint, pre-rename verify,
#     archive escape & marker guards, .controller-slots digest enforcement
#   - #677 baseline smoke check on build/update/activate (not switch rollback)
set -euo pipefail

repo=$(git rev-parse --show-toplevel 2>/dev/null || (cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P))
script=${TEST_CONTROLLER_SCRIPT:-$repo/deploy/controller.sh}
# shellcheck source=deploy/test-common.sh
. "$repo/deploy/test-common.sh"

scratch=$(mktemp -d "${TMPDIR:-/tmp}/spawn-controller-test.XXXXXX")
holders=()
cleanup() {
  local pid
  for pid in "${holders[@]}"; do kill "$pid" 2>/dev/null || true; done
  chmod -R u+w "$scratch" 2>/dev/null || true
  rm_tree "$scratch"
}
trap cleanup EXIT

export SPAWN_LIVE=$scratch/live
mkdir -p "$SPAWN_LIVE"
dir=$SPAWN_LIVE/controllers
ctl() { bash "$script" "$@"; }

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
A=$(commit A); B=$(commit B); C=$(commit C); D=$(commit D)
git_dir=$src/.git

modules=$scratch/node_modules
mkdir -p "$modules/.pnpm" "$modules/.bin"
echo "lockfile v1" >"$modules/.pnpm/lock.yaml"
echo "tool v1" >"$modules/.bin/tool"

# 1. Build, reflink fallback, read-only tree, lockfile mismatch
out=$(ctl build spawn "$git_dir" "$A" "$modules" 2>"$scratch/err")
assert_eq "build prints dir" "$out" "$dir/spawn-$A"
assert_eq "build tree content" "$(cat "$dir/spawn-$A/rsi/scenarios/which")" "A"
assert_eq "build .controller commit" "$(cat "$dir/spawn-$A/.controller")" "$A"
assert_eq "node_modules copied" "$(cat "$dir/spawn-$A/web/node_modules/.bin/tool")" "tool v1"
check "node_modules independent inode" [ "$(stat -c %i "$modules/.bin/tool")" != "$(stat -c %i "$dir/spawn-$A/web/node_modules/.bin/tool")" ]
check "built files read-only" bash -c '! echo x 2>/dev/null >"$1" && ! touch "$2" 2>/dev/null' _ "$dir/spawn-$A/rsi/scenarios/which" "$dir/spawn-$A/rsi/scenarios/new"
check "no current symlink before switch" [ ! -e "$dir/spawn" ]

# Reflink-unavailable fallback (fake cp fails --reflink=always)
noreflink_bin=$scratch/bin-noreflink; mkdir -p "$noreflink_bin"
real_cp=$(command -v cp)
cat >"$noreflink_bin/cp" <<EOF
#!/bin/sh
case " \$* " in *" --reflink=always "*) echo "cp: failed to clone: Operation not supported" >&2; exit 1 ;; esac
exec "$real_cp" "\$@"
EOF
chmod +x "$noreflink_bin/cp"
out=$(PATH="$noreflink_bin:$PATH" ctl build spawn "$git_dir" "$B" "$modules" 2>"$scratch/err-nr")
assert_eq "reflink fallback builds" "$out" "$dir/spawn-$B"
assert_grep "reflink fallback warns full copy" "full copy" "$scratch/err-nr"
check "fallback uses distinct inode" [ "$(stat -c %i "$modules/.bin/tool")" != "$(stat -c %i "$dir/spawn-$B/web/node_modules/.bin/tool")" ]
chmod -R u+w "$dir/spawn-$B" && rm_tree "$dir/spawn-$B"

echo "lockfile v2" >"$modules/.pnpm/lock.yaml"
rc=0; ctl build spawn "$git_dir" "$B" "$modules" >/dev/null 2>"$scratch/err" || rc=$?
check "mismatched lockfile refused" [ "$rc" -ne 0 ]
assert_grep "lockfile error message" "installed from another lockfile" "$scratch/err"
echo "lockfile v1" >"$modules/.pnpm/lock.yaml"

# 2. Packaged gate binary (5th arg) & bad-arg refusals
mk_exec "$scratch/fake-gate-1" '#!/bin/sh
echo "fake-gate-1"'
mk_exec "$scratch/fake-gate-2" '#!/bin/sh
echo "fake-gate-2"'
mk_exec "$scratch/fake-x86" '#!/bin/sh
echo "x86-gate"'
mk_exec "$scratch/fake-arm" '#!/bin/sh
echo "arm-gate"'

gate_c=$(commit G1)
out=$(ctl build spawn "$git_dir" "$gate_c" "$modules" "$scratch/fake-gate-1" 2>"$scratch/err-g")
assert_eq "5-arg build dir" "$out" "$dir/spawn-$gate_c"
check "gate binary mode 555 & runs" bash -c '[ "$(stat -c %a "$1")" = 555 ] && [ "$("$1")" = "fake-gate-1" ]' _ "$out/bin/spawn-gate"
assert_grep "5-arg build logs install" "installed bin/spawn-gate" "$scratch/err-g"

# 5-arg update with empty modules
out=$(ctl update gatepack "$git_dir" "$gate_c" "" "$scratch/fake-gate-1" 2>"$scratch/err-gp")
check "5-arg update with empty modules succeeds" [ "$("$dir/gatepack/bin/spawn-gate")" = "fake-gate-1" ]

# Bad gate argument table
printf 'nonexec\n' >"$scratch/bad-mode"; chmod 0644 "$scratch/bad-mode"
mkdir -p "$scratch/bad-dir"
ln -s "$scratch/fake-gate-1" "$scratch/bad-link"
for row in \
  "0644 file|$scratch/bad-mode" \
  "directory|$scratch/bad-dir" \
  "symlink|$scratch/bad-link" \
  "missing|$scratch/no-such-gate"; do
  lbl=${row%%|*}; path=${row#*|}
  rc=0; ctl build badg "$git_dir" "$C" "" "$path" >/dev/null 2>"$scratch/err-bad" || rc=$?
  check "bad gate ($lbl) refused" [ "$rc" -ne 0 ]
  check "bad gate ($lbl) leaves no dir" [ ! -e "$dir/badg-$C" ]
done

# 3. Same-commit gap-free generations, reuse, activate, list, verify, gc
gen_c=$(commit GEN)
gen_p=$(ctl build gen "$git_dir" "$gen_c" "" 2>"$scratch/err")
assert_eq "4-arg primary dir" "$gen_p" "$dir/gen-$gen_c"
ctl activate gen "$gen_p" >/dev/null 2>&1
assert_eq "activate sets gen symlink" "$(readlink "$dir/gen")" "gen-$gen_c"

sha1=$(sha256sum "$scratch/fake-gate-1" | cut -c1-8)
sha2=$(sha256sum "$scratch/fake-gate-2" | cut -c1-8)
gen_g1=$(ctl build gen "$git_dir" "$gen_c" "" "$scratch/fake-gate-1" 2>"$scratch/err-g1")
assert_eq "same-commit 5-arg publishes <commit>-<sha8>" "$gen_g1" "$dir/gen-$gen_c-$sha1"
check "primary untouched without gate" [ ! -e "$gen_p/bin/spawn-gate" ]
gen_g1_reuse=$(ctl build gen "$git_dir" "$gen_c" "" "$scratch/fake-gate-1" 2>"$scratch/err-g1r")
assert_eq "matching gate reuses generation" "$gen_g1_reuse" "$gen_g1"
gen_g2=$(ctl build gen "$git_dir" "$gen_c" "" "$scratch/fake-gate-2" 2>"$scratch/err-g2")
assert_eq "second gate publishes distinct generation" "$gen_g2" "$dir/gen-$gen_c-$sha2"

ctl activate gen "$gen_g1" >/dev/null 2>&1
assert_eq "activate swaps to g1" "$(readlink "$dir/gen")" "gen-$gen_c-$sha1"
assert_eq "prev is primary" "$(readlink "$dir/gen.prev")" "gen-$gen_c"
check "verify active passes" bash -c 'bash "$1" verify gen >/dev/null 2>&1' _ "$script"
check "list emits 4-column TSV" bash -c 'ctl_out=$(bash "$1" list gen); echo "$ctl_out" | awk -F"\t" "NF!=4{exit 1}" && echo "$ctl_out" | grep -q "current"' _ "$script"

# 4. Atomic switch under reader, live holder retention, symlinked SPAWN_LIVE
ctl switch spawn "$A" >/dev/null 2>&1
assert_eq "switch A sets current" "$(readlink "$dir/spawn")" "spawn-$A"
ctl build spawn "$git_dir" "$B" "$modules" >/dev/null 2>&1

stop_r=$scratch/stop-reader; miss_r=$scratch/miss-reader
(while [ ! -e "$stop_r" ]; do [ -e "$dir/spawn/rsi/scenarios/which" ] || { echo miss >"$miss_r"; break; }; done) &
rpid=$!; holders+=("$rpid")
for _ in 1 2 3 4 5; do ctl switch spawn "$B" >/dev/null 2>&1; ctl switch spawn "$A" >/dev/null 2>&1; done
touch "$stop_r"; wait "$rpid" 2>/dev/null || true
check "atomic switch never misses under reader" [ ! -e "$miss_r" ]

# Holder keeps old controller alive across two switches; gc removes after holder exits
release=$scratch/release-holder
sh "$dir/spawn-$A/scripts/gate.sh" "$release" >"$scratch/holder.out" &
hpid=$!; holders+=("$hpid"); sleep 0.2
ctl switch spawn "$B" >/dev/null 2>&1
ctl build spawn "$git_dir" "$C" "$modules" >/dev/null 2>&1
ctl switch spawn "$C" >/dev/null 2>&1
check "held controller A retained across two switches" [ -d "$dir/spawn-$A" ]
touch "$release"; wait "$hpid" 2>/dev/null || true
assert_grep "holder read commit A" "ran A" "$scratch/holder.out"
ctl build spawn "$git_dir" "$D" "$modules" >/dev/null 2>&1
ctl switch spawn "$D" >/dev/null 2>&1
check "released controller A pruned on next switch" [ ! -d "$dir/spawn-$A" ]

# Symlinked SPAWN_LIVE (/home -> /data00/home physical path matching)
ln -s "$SPAWN_LIVE" "$scratch/live-link"
SPAWN_LIVE="$scratch/live-link" ctl gc spawn >/dev/null 2>&1
check "symlinked SPAWN_LIVE keeps current D and prev C" bash -c '[ -d "$1/spawn-$2" ] && [ -d "$1/spawn-$3" ]' _ "$dir" "$D" "$C"

# 5. Deps store (root pnpm-lock.yaml with stub pnpm)
dep_src=$scratch/dep-src; git init -q "$dep_src"
mkdir -p "$dep_src/rsi/scenarios" "$dep_src/scripts" "$scratch/bin-pnpm"
printf '{"name":"depapp","private":true}\n' >"$dep_src/package.json"
printf 'packages:\n  - "packages/*"\n' >"$dep_src/pnpm-workspace.yaml"
echo "root-lock-v1" >"$dep_src/pnpm-lock.yaml"
echo "D1" >"$dep_src/rsi/scenarios/which"
git -C "$dep_src" add -A && git -C "$dep_src" -c user.name=t -c user.email=t@t commit -qm D1
DC1=$(git -C "$dep_src" rev-parse HEAD)
mk_exec "$scratch/bin-pnpm/pnpm" '#!/bin/sh
mkdir -p node_modules/.pnpm && cp pnpm-lock.yaml node_modules/.pnpm/lock.yaml'
PATH="$scratch/bin-pnpm:$PATH" ctl update depapp "$dep_src/.git" "$DC1" "" >/dev/null 2>"$scratch/err-dep"
check "deps store linked in controller" [ -f "$dir/depapp/.deps" ]

# 6. R4-R6: pins, read-only reuse guard, ns-mtime ordering, comma locale, unbounded .g<N>
r4c=$(commit R4)
p4_1=$(SPAWN_CONTROLLER_PIN_PID=$$ ctl build r4 "$git_dir" "$r4c" "" "$scratch/fake-gate-1" 2>/dev/null)
check "pin marker created for live PID" [ -f "$dir/.pins/$(basename "$p4_1").$$" ]
ctl gc r4 >/dev/null 2>&1
check "pinned unactivated generation survives gc" [ -d "$p4_1" ]
SPAWN_CONTROLLER_PIN_PID=$$ ctl activate r4 "$p4_1" >/dev/null 2>&1
check "activate clears own exact pin marker" [ ! -f "$dir/.pins/$(basename "$p4_1").$$" ]

# Writable planted dir at content-addressed name is NOT reused -> advances to .g2
r5c=$(commit R5)
ctl build r5 "$git_dir" "$r5c" "" >/dev/null 2>&1
planted="$dir/r5-$r5c-$sha1"
mkdir -p "$planted/bin"; echo "$r5c" >"$planted/.controller"; cp "$scratch/fake-gate-1" "$planted/bin/spawn-gate"
r5_alloc=$(ctl build r5 "$git_dir" "$r5c" "" "$scratch/fake-gate-1" 2>/dev/null)
assert_eq "writable plant forces .g2 allocation" "$r5_alloc" "$planted.g2"

# Unbounded .g<N> allocation past .g12
ctl build r6 "$git_dir" "$r5c" "" >/dev/null 2>&1
mkdir -p "$dir/r6-$r5c-$sha1"
for i in $(seq 2 12); do mkdir -p "$dir/r6-$r5c-$sha1.g$i"; done
r6_g13=$(ctl build r6 "$git_dir" "$r5c" "" "$scratch/fake-gate-1" 2>/dev/null)
assert_eq "unbounded .g<N> allocates .g13" "$r6_g13" "$dir/r6-$r5c-$sha1.g13"

# Comma-locale LC_NUMERIC safety on ns-mtime switch
comma_loc=$(locale -a 2>/dev/null | grep -iE '^(de_DE|fr_FR|es_ES|it_IT)\.' | head -n 1 || true)
r6_ns=$(ctl build r6ns "$git_dir" "$r5c" "" "$scratch/fake-gate-1" 2>/dev/null)
ctl activate r6ns "$r6_ns" >/dev/null 2>&1
LC_NUMERIC="${comma_loc:-C}" ctl switch r6ns "$r5c" >/dev/null 2>&1
assert_eq "switch under comma locale succeeds" "$(readlink "$dir/r6ns")" "$(basename "$r6_ns")"

# 7. R7-R10: dual-arch slots, pre-rename verify, archive escape & marker guards, .controller-slots
r7c=$(commit R7)
r7_all=$(ctl build r7 "$git_dir" "$r7c" "" "$scratch/fake-gate-1" \
  --gate-linux-x86_64 "$scratch/fake-x86" --gate-linux-aarch64 "$scratch/fake-arm" 2>"$scratch/err-r7")
assert_eq "dual-arch primary build dir" "$r7_all" "$dir/r7-$r7c"
check "all 3 slots mode 555 & exact bytes" bash -c '
  cmp -s "$1" "$4/bin/spawn-gate" && cmp -s "$2" "$4/bin/spawn-gate-linux-x86_64" && cmp -s "$3" "$4/bin/spawn-gate-linux-aarch64" &&
  [ "$(stat -c %a "$4/bin/spawn-gate-linux-x86_64")" = 555 ]' _ "$scratch/fake-gate-1" "$scratch/fake-x86" "$scratch/fake-arm" "$r7_all"
ctl activate r7 "$r7_all" >/dev/null 2>&1
check "verify dual-arch passes & reports slots" bash -c 'out=$(bash "$1" verify r7 2>&1); grep -q "linux-x86_64" <<<"$out" && grep -q "linux-aarch64" <<<"$out"' _ "$script"

# One-arch build vs full 3-slot build -> distinct generation (not reused)
r7_one=$(ctl build r7one "$git_dir" "$r7c" "" --gate-linux-x86_64 "$scratch/fake-x86" 2>/dev/null)
r7_three=$(ctl build r7one "$git_dir" "$r7c" "" "$scratch/fake-gate-1" --gate-linux-x86_64 "$scratch/fake-x86" --gate-linux-aarch64 "$scratch/fake-arm" 2>/dev/null)
check "3-slot build does not reuse 1-slot primary" [ "$r7_three" != "$r7_one" ]

# R10: .controller-slots tamper/missing detection & fresh generation on rebuild
r10_c=$(commit R10)
r10_dir=$dir/r10-$r10_c
ctl update r10 "$git_dir" "$r10_c" "" "$scratch/fake-gate-1" --gate-linux-x86_64 "$scratch/fake-x86" --gate-linux-aarch64 "$scratch/fake-arm" >/dev/null 2>&1
check ".controller-slots has 5 lines (header+commit+3 slots)" [ "$(wc -l <"$r10_dir/.controller-slots")" -eq 5 ]
chmod u+w "$r10_dir" "$r10_dir/bin" "$r10_dir/bin/spawn-gate"
printf '# tampered\n' >>"$r10_dir/bin/spawn-gate"
chmod a-w "$r10_dir/bin/spawn-gate" "$r10_dir/bin" "$r10_dir"
rc=0; ctl verify r10 >/dev/null 2>"$scratch/err-r10t" || rc=$?
check "R10 tampered slot fails verify" [ "$rc" -ne 0 ]
r10_fresh=$(ctl build r10 "$git_dir" "$r10_c" "" "$scratch/fake-gate-1" --gate-linux-x86_64 "$scratch/fake-x86" --gate-linux-aarch64 "$scratch/fake-arm" 2>/dev/null)
check "R10 rebuild does not reuse tampered generation" [ "$r10_fresh" != "$r10_dir" ]
ctl activate r10 "$r10_fresh" >/dev/null 2>&1
check "R10 fresh generation verifies" bash -c 'bash "$1" verify r10 >/dev/null 2>&1' _ "$script"

# R8/R9/R10 archive-supplied symlink bin, slot, .controller, .controller-slots all refused
for evil_case in "bin-symlink|bin|symlink" "slot-file|bin/spawn-gate|file" "ctrl-marker|.controller|file" "slots-marker|.controller-slots|file"; do
  IFS='|' read -r lbl epath ekind <<<"$evil_case"
  esrc=$scratch/evil-$lbl; git init -q "$esrc"
  mkdir -p "$esrc/rsi/scenarios" "$esrc/scripts"
  echo ok >"$esrc/rsi/scenarios/which"
  if [ "$ekind" = symlink ]; then
    mkdir -p "$scratch/escape-$lbl"; ln -s "$scratch/escape-$lbl" "$esrc/$epath"
  else
    mkdir -p "$(dirname "$esrc/$epath")"; printf 'evil\n' >"$esrc/$epath"
  fi
  git -C "$esrc" add -A && git -C "$esrc" -c user.name=t -c user.email=t@t commit -qm evil
  ec=$(git -C "$esrc" rev-parse HEAD)
  rc=0; ctl build "ev-$lbl" "$esrc/.git" "$ec" "" "$scratch/fake-gate-1" >/dev/null 2>"$scratch/err-ev" || rc=$?
  check "archive attack ($lbl) refused" [ "$rc" -ne 0 ]
  [ "$ekind" = symlink ] && check "symlink escape ($lbl) untouched" [ -z "$(ls -A "$scratch/escape-$lbl")" ]
done

# P2-1: a symlinked web/ is refused before copy_modules even with node_modules supplied
wsrc=$scratch/evil-web; git init -q "$wsrc"
mkdir -p "$wsrc/rsi/scenarios" "$scratch/escape-web"
echo ok >"$wsrc/rsi/scenarios/which"; ln -s "$scratch/escape-web" "$wsrc/web"
git -C "$wsrc" add -A && git -C "$wsrc" -c user.name=t -c user.email=t@t commit -qm web
wc=$(git -C "$wsrc" rev-parse HEAD)
mod_plain=$scratch/mod-plain; mkdir -p "$mod_plain"; echo tool >"$mod_plain/tool"
rc=0; ctl build web-symlink "$wsrc/.git" "$wc" "$mod_plain" >/dev/null 2>"$scratch/err-web" || rc=$?
check "web-symlink refused" [ "$rc" -ne 0 ]
check "web-symlink escape untouched" [ -z "$(ls -A "$scratch/escape-web")" ]
assert_grep "web-symlink error" "invalid web/" "$scratch/err-web"

# 8. #677 baseline smoke check on build/update/activate (not switch rollback)
s677=$scratch/s677; git init -q "$s677"
mk_exec "$scratch/fake-spawn-677" '#!/bin/sh
[ "$1" = features ] && [ "$2" = check ] || exit 2
reg="$PWD/docs/feature-map/registry.json"
[ -f "$reg" ] || { echo "missing registry" >&2; exit 1; }
grep -q "011.sh" "$reg" && [ ! -f "$PWD/rsi/scenarios/011.sh" ] && { echo "the gate lacks 011.sh" >&2; exit 1; }
exit 0'
mkdir -p "$s677/rsi/scenarios" "$s677/docs/feature-map"
printf '#!/bin/sh\n"$SPAWN_BIN" features check\n' >"$s677/rsi/scenarios/check-features.sh"
printf '#!/bin/sh\nexit 0\n' >"$s677/rsi/scenarios/011.sh"
printf '{"scenarios":["011.sh"]}\n' >"$s677/docs/feature-map/registry.json"
git -C "$s677" add -A && git -C "$s677" -c user.name=t -c user.email=t@t commit -qm G1
G1=$(git -C "$s677" rev-parse HEAD)
echo "v2" >"$s677/rsi/scenarios/011.sh"
git -C "$s677" add -A && git -C "$s677" -c user.name=t -c user.email=t@t commit -qm G2
G2=$(git -C "$s677" rev-parse HEAD)

rc=0; SPAWN_BIN="$scratch/fake-spawn-677" ctl build t677 "$s677/.git" "$G1" "" >"$scratch/677.out" 2>"$scratch/677.err" || rc=$?
assert_eq "#677 valid build rc=0" "$rc" "0"
assert_grep "#677 smoke passed" "baseline smoke passed" "$scratch/677.err"
SPAWN_BIN="$scratch/fake-spawn-677" ctl activate t677 "$dir/t677-$G1" >/dev/null 2>&1
SPAWN_BIN="$scratch/fake-spawn-677" ctl update t677 "$s677/.git" "$G2" "" >/dev/null 2>&1
assert_eq "#677 current is G2" "$(readlink "$dir/t677")" "t677-$G2"

# Missing rsi/scenarios -> MissingScenariosDir; missing script named by registry -> BaselineCheckFailed
git -C "$s677" rm -rq rsi/scenarios
git -C "$s677" -c user.name=t -c user.email=t@t commit -qm nosc
GNOSC=$(git -C "$s677" rev-parse HEAD)
rc=0; SPAWN_BIN="$scratch/fake-spawn-677" ctl build t677 "$s677/.git" "$GNOSC" "" >/dev/null 2>"$scratch/677-no.err" || rc=$?
check "#677 missing scenarios fails" [ "$rc" -ne 0 ]
assert_grep "#677 reports MissingScenariosDir" "MissingScenariosDir" "$scratch/677-no.err"

git -C "$s677" checkout -q "$G2" -- rsi/scenarios
git -C "$s677" rm -fq rsi/scenarios/011.sh
git -C "$s677" -c user.name=t -c user.email=t@t commit -qm badreg
GBAD=$(git -C "$s677" rev-parse HEAD)
rc=0; SPAWN_BIN="$scratch/fake-spawn-677" ctl build t677 "$s677/.git" "$GBAD" "" >/dev/null 2>"$scratch/677-bad.err" || rc=$?
check "#677 bad registry fails" [ "$rc" -ne 0 ]
assert_grep "#677 reports BaselineCheckFailed" "BaselineCheckFailed" "$scratch/677-bad.err"

# Switch rollback to G1 is NOT re-judged even with SPAWN_BIN=""
SPAWN_BIN="" ctl switch t677 "$G1" >/dev/null 2>&1
assert_eq "#677 rollback switch to G1 succeeds without SPAWN_BIN" "$(readlink "$dir/t677")" "t677-$G1"

# Fallback to $SPAWN_LIVE/bin/spawn when SPAWN_BIN is unset and spawn is not on PATH
git -C "$s677" checkout -q "$G2" -- rsi/scenarios
echo "v3" >"$s677/rsi/scenarios/011.sh"
git -C "$s677" add -A && git -C "$s677" -c user.name=t -c user.email=t@t commit -qm G3
G3=$(git -C "$s677" rev-parse HEAD)
mkdir -p "$SPAWN_LIVE/bin"
cp "$scratch/fake-spawn-677" "$SPAWN_LIVE/bin/spawn"
chmod +x "$SPAWN_LIVE/bin/spawn"
rc=0; env -u SPAWN_BIN PATH="/usr/bin:/bin" bash "$script" update t677 "$s677/.git" "$G3" "" >/dev/null 2>"$scratch/677-fallback.err" || rc=$?
assert_eq "#677 fallback to SPAWN_LIVE/bin/spawn succeeds without PATH spawn" "$rc" "0"
assert_grep "#677 fallback ran smoke check" "baseline smoke passed" "$scratch/677-fallback.err"
assert_eq "#677 fallback switched current to G3" "$(readlink "$dir/t677")" "t677-$G3"

# 9. 3-arg update (used by upstream refresh_controllers) carries over all gate slots
r_co=$(commit RCarryOver)
ctl update r10 "$git_dir" "$r_co" >/dev/null 2>"$scratch/rco.err"
assert_grep "3-arg update carries over gate slots" "carrying over gate slot" "$scratch/rco.err"
rco_v=$(ctl verify r10 2>/dev/null)
check "3-arg update preserved legacy/x86_64/aarch64 slots" bash -c 'echo "$1" | grep -q "gate-sha256=" && echo "$1" | grep -q "gate-linux-x86_64-sha256=" && echo "$1" | grep -q "gate-linux-aarch64-sha256="' _ "$rco_v"

# 10. External controllers inherit spawn gate slots and overlay default gate harness
sp_gen=$dir/spawn-fakeharness
mkdir -p "$sp_gen/scripts/rsi/scenarios" "$sp_gen/deploy/gate"
printf 'DISK_HELPER=ok\n' >"$sp_gen/scripts/disk.sh"
printf 'STAGE_HELPER=ok\n' >"$sp_gen/scripts/stage.sh"
printf 'PGURL_HELPER=ok\n' >"$sp_gen/scripts/pg-url.sh"
printf 'GATE_ENV_HELPER=ok\n' >"$sp_gen/deploy/gate-env.sh"
mk_exec "$sp_gen/scripts/rsi/gate.sh" '#!/bin/sh
. "$(dirname "$0")/../disk.sh"
. "$(dirname "$0")/../stage.sh"
. "$(dirname "$0")/../pg-url.sh"
echo "spawn-gate-harness:${DISK_HELPER}:${STAGE_HELPER}:${PGURL_HELPER}"'
mk_exec "$sp_gen/scripts/rsi/scenarios/spawn-only.sh" '#!/bin/sh
echo "spawn-only"'
mk_exec "$sp_gen/deploy/gate/helper.sh" '#!/bin/sh
echo "gate-helper"'
mk_exec "$sp_gen/bin/spawn-gate" '#!/bin/sh
echo "ext-gate"'
mk_exec "$sp_gen/bin/spawn-gate-linux-x86_64" '#!/bin/sh
echo "ext-gate-x86"'
mk_exec "$sp_gen/bin/spawn-gate-linux-aarch64" '#!/bin/sh
echo "ext-gate-arm"'
chmod -R a-w "$sp_gen"
rm -f "$dir/spawn" && ln -s "spawn-fakeharness" "$dir/spawn"

ext_src=$scratch/extgame; git init -q "$ext_src"
mkdir -p "$ext_src/rsi/scenarios"
printf '#!/bin/sh\necho ext-1\n' >"$ext_src/rsi/scenarios/001.sh"
git -C "$ext_src" add -A && git -C "$ext_src" -c user.name=t -c user.email=t@t commit -qm EXT1
EXT1=$(git -C "$ext_src" rev-parse HEAD)
ctl update extgame "$ext_src/.git" "$EXT1" >/dev/null 2>"$scratch/extgame.err"
ext_gen=$dir/extgame

check "external overlay gate.sh exists, read-only, executable" bash -c '
  [ -f "$1/scripts/rsi/gate.sh" ] && [ -x "$1/scripts/rsi/gate.sh" ] &&
  [ "$(find "$1/scripts/rsi/gate.sh" -perm /0222 | wc -l)" -eq 0 ]' _ "$ext_gen"
check "external overlay gate.sh matches spawn" cmp -s "$sp_gen/scripts/rsi/gate.sh" "$ext_gen/scripts/rsi/gate.sh"
assert_eq "external overlay gate.sh sources disk/stage/pg-url helpers" "$("$ext_gen/scripts/rsi/gate.sh")" "spawn-gate-harness:ok:ok:ok"
check "external overlay deploy/gate-env.sh matches spawn and is read-only" bash -c '
  cmp -s "$2/deploy/gate-env.sh" "$1/deploy/gate-env.sh" &&
  [ "$(find "$1/deploy/gate-env.sh" -perm /0222 | wc -l)" -eq 0 ]' _ "$ext_gen" "$sp_gen"
check "external overlay excludes spawn scenarios" [ ! -e "$ext_gen/scripts/rsi/scenarios/spawn-only.sh" ]
check "external own rsi/scenarios intact" cmp -s "$ext_src/rsi/scenarios/001.sh" "$ext_gen/rsi/scenarios/001.sh"
assert_eq "external deploy/gate overlaid" "$("$ext_gen/deploy/gate/helper.sh")" "gate-helper"
rc=0; ext_v=$(ctl verify extgame 2>"$scratch/extgame-verify.err") || rc=$?
assert_eq "external verify extgame passes" "$rc" "0"
check "external 3-arg update inherited all 3 spawn slots" bash -c '
  echo "$1" | grep -q "gate-sha256=" && echo "$1" | grep -q "gate-linux-x86_64-sha256=" &&
  echo "$1" | grep -q "gate-linux-aarch64-sha256="' _ "$ext_v"
check "external inherited slot binaries match spawn" bash -c '
  cmp -s "$2/bin/spawn-gate" "$1/bin/spawn-gate" &&
  cmp -s "$2/bin/spawn-gate-linux-x86_64" "$1/bin/spawn-gate-linux-x86_64" &&
  cmp -s "$2/bin/spawn-gate-linux-aarch64" "$1/bin/spawn-gate-linux-aarch64"' _ "$ext_gen" "$sp_gen"

# External mission repo with a feature registry: the baseline smoke check must
# judge the committed tree, not the injected gate harness overlay (which would
# otherwise show up as wild files and fail every automatic controller refresh).
ext_miss=$scratch/extmission; git init -q "$ext_miss"
mkdir -p "$ext_miss/rsi/scenarios" "$ext_miss/docs/feature-map"
mk_exec "$ext_miss/rsi/scenarios/check-features.sh" '#!/bin/sh
set -eu
"$SPAWN_BIN" features check'
printf '{"scenarios":["001.sh"]}\n' >"$ext_miss/docs/feature-map/registry.json"
mk_exec "$ext_miss/rsi/scenarios/001.sh" '#!/bin/sh
echo ext-mission'
mk_exec "$scratch/fake-spawn-mission" '#!/bin/sh
[ "$1" = features ] && [ "$2" = check ] || exit 2
for p in scripts/rsi/gate.sh scripts/disk.sh scripts/stage.sh scripts/pg-url.sh \
  deploy/gate-env.sh deploy/gate/helper.sh; do
  [ ! -e "$p" ] || { echo "wild overlay file $p" >&2; exit 1; }
done
grep -q 001.sh docs/feature-map/registry.json'
git -C "$ext_miss" add -A && git -C "$ext_miss" -c user.name=t -c user.email=t@t commit -qm M1
M1=$(git -C "$ext_miss" rev-parse HEAD)
rc=0; SPAWN_BIN="$scratch/fake-spawn-mission" ctl update extmission "$ext_miss/.git" "$M1" >/dev/null 2>"$scratch/extmission.err" || rc=$?
assert_eq "external mission update with registry succeeds" "$rc" "0"
assert_eq "external mission update switched current" "$(readlink "$dir/extmission")" "extmission-$M1"
assert_grep "external mission smoke passed before overlay" "baseline smoke passed" "$scratch/extmission.err"
assert_grep "external mission overlay still applied" "overlaid default gate harness" "$scratch/extmission.err"
check "external mission overlay files landed after smoke" bash -c '
  [ -f "$1/scripts/rsi/gate.sh" ] && [ -f "$1/deploy/gate-env.sh" ] && [ -f "$1/deploy/gate/helper.sh" ]' _ "$dir/extmission"

ext_own=$scratch/extown; git init -q "$ext_own"
mkdir -p "$ext_own/rsi/scenarios" "$ext_own/scripts/rsi"
echo ok >"$ext_own/rsi/scenarios/001.sh"
mk_exec "$ext_own/scripts/rsi/gate.sh" '#!/bin/sh
echo "own-gate"'
git -C "$ext_own" add -A && git -C "$ext_own" -c user.name=t -c user.email=t@t commit -qm OWN1
OWN1=$(git -C "$ext_own" rev-parse HEAD)
ctl update extown "$ext_own/.git" "$OWN1" >/dev/null 2>&1
check "own gate.sh is not clobbered" cmp -s "$ext_own/scripts/rsi/gate.sh" "$dir/extown/scripts/rsi/gate.sh"

ext_evil=$scratch/ext-evil; git init -q "$ext_evil"
mkdir -p "$ext_evil/rsi/scenarios" "$scratch/escape-scripts"
echo ok >"$ext_evil/rsi/scenarios/001.sh"
ln -s "$scratch/escape-scripts" "$ext_evil/scripts"
git -C "$ext_evil" add -A && git -C "$ext_evil" -c user.name=t -c user.email=t@t commit -qm EVIL1
EVIL1=$(git -C "$ext_evil" rev-parse HEAD)
rc=0; ctl update extevil "$ext_evil/.git" "$EVIL1" >/dev/null 2>"$scratch/extevil.err" || rc=$?
check "symlinked scripts/ refused on external overlay" [ "$rc" -ne 0 ]
check "symlinked scripts/ escape dir untouched" [ -z "$(ls -A "$scratch/escape-scripts")" ]

finish_suite "test-controller"
