#!/usr/bin/env bash
# Contract tests for deploy/session-backup.sh under a scratch root & HOME only.
set -euo pipefail
export LC_ALL=C
repo=$(cd "$(dirname "$0")/.." && pwd)
script=$repo/deploy/session-backup.sh
# shellcheck source=deploy/test-common.sh
. "$repo/deploy/test-common.sh"

real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
if [ "$(id -u)" = 0 ]; then
  [ -n "${SPAWN_TEST_ACCOUNT-}" ] && [ -n "${SPAWN_TEST_BACKUP_USER-}" ] || { echo "test-session-backup: run as root, name SPAWN_TEST_ACCOUNT and SPAWN_TEST_BACKUP_USER; nothing ran" >&2; exit 2; }
  account_uid=$(id -u -- "$SPAWN_TEST_ACCOUNT") && bkp_uid=$(id -u -- "$SPAWN_TEST_BACKUP_USER") &&
    [ "$account_uid" != 0 ] && [ "$bkp_uid" != 0 ] && [ "$account_uid" != "$bkp_uid" ] ||
    { echo "test-session-backup: SPAWN_TEST_ACCOUNT and SPAWN_TEST_BACKUP_USER must be two users, neither root; nothing ran" >&2; exit 2; }
  account_home=$(getent passwd "$account_uid" | cut -d: -f6)
  case $(getent passwd "$account_uid" | cut -d: -f7) in */nologin | */false) ;; *)
    echo "test-session-backup: SPAWN_TEST_ACCOUNT must be a throwaway user with no login shell; nothing ran" >&2; exit 2 ;;
  esac
  [ ! -e "$account_home/.claude" ] || { echo "test-session-backup: SPAWN_TEST_ACCOUNT has a $account_home/.claude: a person's account; nothing ran" >&2; exit 2; }
else
  account_uid=$(id -u); bkp_uid=$account_uid; account_home=$real_home
fi
scratch=$(mktemp -d "${TMPDIR:-/tmp}/spawn-session-backup-test.XXXXXX")
chmod 755 "$scratch"
cleanup() { case $scratch in "${TMPDIR:-/tmp}"/spawn-session-backup-test.??????) rm_tree "$scratch" ;; esac; }
trap cleanup EXIT

export HOME=$scratch/home/owner
alice=$scratch/home/alice bob=$scratch/home/bob root=$scratch/backups/spawn-sessions
mkdir -p "$HOME" "$alice/.claude/projects/p1" "$bob/.claude/projects/p9" "$scratch/tmp"
chmod 1777 "$scratch/tmp"
if [ "$(id -u)" = 0 ]; then
  mkdir -p "$root" "$scratch/backups2/spawn-sessions" "$scratch/backups3/spawn-sessions"
  chown "$bkp_uid" "$root" "$scratch/backups2/spawn-sessions" "$scratch/backups3/spawn-sessions"
fi
owned() { [ "$(id -u)" != 0 ] || chown -R -h "$account_uid" "$scratch/home"; }

guard_home() {
  local gh_scratch gh_real gh_path gh_paths
  [ -n "$scratch" ] && [ -n "$real_home" ] && [ -n "${HOME-}" ] || { echo "test-session-backup: refused: an empty home or scratch variable; nothing ran" >&2; exit 2; }
  gh_scratch=$(readlink -f -- "$scratch") && gh_real=$(readlink -f -- "$real_home") || { echo "test-session-backup: refused: a path that does not resolve; nothing ran" >&2; exit 2; }
  case "$gh_scratch/" in "$(readlink -f -- "$account_home")"/*)
    echo "test-session-backup: refused: the scratch is in the home $account_home; nothing ran" >&2; exit 2 ;;
  esac
  IFS=: read -r -a gh_paths <<<"$HOME:${SPAWN_SESSION_BACKUP_ROOT-}:${SPAWN_SESSION_HOMES-}"
  for gh_path in "${gh_paths[@]}"; do
    [ -n "$gh_path" ] || continue
    gh_path=$(readlink -m -- "$gh_path")
    case $gh_path/ in "$gh_scratch"/*) ;; *) echo "test-session-backup: refused: $gh_path is not inside the scratch $gh_scratch; nothing ran" >&2; exit 2 ;; esac
    case $gh_path/ in "$gh_real"/*) echo "test-session-backup: refused: $gh_path is in the real home; nothing ran" >&2; exit 2 ;; esac
    case $gh_real/ in "$gh_path"/*) echo "test-session-backup: refused: $gh_path holds the real home; nothing ran" >&2; exit 2 ;; esac
  done
}
guard_home

out=$scratch/sb.out
sb() {
  local sb_env=()
  while [ $# -gt 0 ] && [ "$1" != -- ]; do sb_env+=("$1"); shift; done
  shift; status=0
  (
    export SPAWN_SESSION_BACKUP_ROOT=$root SPAWN_SESSION_HOMES=$alice:$bob TMPDIR=$scratch/tmp
    [ "$(id -u)" != 0 ] || export SPAWN_SESSION_BACKUP_USER=$SPAWN_TEST_BACKUP_USER
    for sb_assignment in "${sb_env[@]}"; do export "${sb_assignment?}"; done
    guard_home; owned
    case ${1-} in
      _*) if [ "$(id -u)" = 0 ]; then setpriv --reuid="$bkp_uid" --regid="$(getent passwd "$bkp_uid" | cut -d: -f4)" --clear-groups -- bash "$script" "$@"
          else bash "$script" "$@"; fi ;;
      *) bash "$script" "$@" ;;
    esac
  ) >"$out" 2>&1 || status=$?
}
day0=$(date -u -d 2026-11-01 +%s)
at() { echo $((day0 + $1)); }
ver_count() { find "$1" -mindepth 1 -maxdepth 1 -type d -name "2*Z" | wc -l; }

echo "== the guard"
sb SPAWN_SESSION_BACKUP_ROOT= -- copy
check "no root refused" grep -q "SPAWN_SESSION_BACKUP_ROOT is not set" "$out"
sb SPAWN_SESSION_BACKUP_ROOT="$scratch/backups/elsewhere" -- copy
check "root not ending in /spawn-sessions refused" bash -c '[ "$1" -eq 2 ] && grep -q "ending in /spawn-sessions" "$2"' _ "$status" "$out"
sb SPAWN_SESSION_BACKUP_ROOT="$alice/b/spawn-sessions" -- copy
check "root in home refused" bash -c '[ "$1" -eq 2 ] && grep -q "lies in the home" "$2"' _ "$status" "$out"
sb SPAWN_SESSION_HOMES="$root/x" -- copy
check "home in root refused" bash -c '[ "$1" -eq 2 ] && grep -q "holds the home" "$2"' _ "$status" "$out"
sb SPAWN_SESSION_HOMES="home/alice" -- copy
check "relative home refused" [ "$status" -eq 2 ]
check "refused runs create nothing" bash -c '[ -z "$(find "$1" -mindepth 1 ! -path "$2" 2>/dev/null)" ] && [ -z "$(ls -A -- "$2" 2>/dev/null)" ] && [ ! -e "$3" ]' _ "$scratch/backups" "$root" "$alice/b"
guard_status=0; (HOME=$real_home; guard_home) 2>"$scratch/guard.err" || guard_status=$?
check "guard refuses real HOME" bash -c '[ "$1" -eq 2 ] && grep -q "is not inside the scratch" "$2"' _ "$guard_status" "$scratch/guard.err"
guard_status=0; (SPAWN_SESSION_HOMES=$real_home; guard_home) 2>"$scratch/guard.err" || guard_status=$?
check "guard refuses real home in SPAWN_SESSION_HOMES" [ "$guard_status" -eq 2 ]

echo "== a version"
printf 'a1\n' >"$alice/.claude/projects/p1/a.jsonl"
printf 'b1\n' >"$alice/.claude/projects/p1/b.jsonl"
printf 'c-first-long-content\n' >"$alice/.claude/projects/p1/c.jsonl"
printf 'with space\n' >"$alice/.claude/projects/p1/name with space.md"
printf 'h1\n' >"$alice/.claude/history.jsonl"
mkdir -p "$alice/.claude/file-history/s1" "$alice/.claude/todos"
printf 'v1\n' >"$alice/.claude/file-history/s1/f@v1"
printf 'not copied\n' >"$alice/.claude/todos/t.json"
printf 'z\n' >"$bob/.claude/projects/p9/z.jsonl"
sb SPAWN_SESSION_BACKUP_NOW="$(at 0)" -- copy; v0=20261101T000000Z
check "copied v0" [ "$status" -eq 0 ]
check "alice version holds projects, history, file-history" bash -c 'cmp -s "$1/projects/p1/a.jsonl" "$2/.claude/projects/p1/a.jsonl" && cmp -s "$1/history.jsonl" "$2/.claude/history.jsonl" && [ -f "$1/file-history/s1/f@v1" ] && [ -f "$1/projects/p1/name with space.md" ]' _ "$root/alice/$v0" "$alice"
check "excluded todos" [ ! -e "$root/alice/$v0/todos" ]
check "bob copied" [ -f "$root/bob/$v0/projects/p9/z.jsonl" ]
check "counts uid/files/dirs" bash -c '[ "$(jq -r "[.uid, .files, .dirs] | @tsv" "$1")" = "'"$account_uid"'	6	4" ]' _ "$root/alice/$v0.counts"
check "no .incoming/.partial left" bash -c '! compgen -G "$1/*/.incoming-*" >/dev/null && ! compgen -G "$1/*/*.partial" >/dev/null' _ "$root"
check "manifest hashes match all 6 files" bash -c 'while read -r sha _ _ path; do [ "$(sha256sum <"$1/$path" | cut -d" " -f1)" = "$sha" ] || exit 1; done <"$1.manifest"; [ "$(wc -l <"$1.manifest")" -eq 6 ]' _ "$root/alice/$v0"
check "modes 711/700/644 & status.json" bash -c '[ "$(stat -c %a "$1")" = 711 ] && [ "$(stat -c %a "$1/alice")" = 700 ] && [ "$(stat -c %a "$1/alice/$2")" = 700 ] && [ "$(stat -c %a "$1/status.json")" = 644 ] && jq -e "(.accounts | map(.account) == [\"alice\", \"bob\"]) and .estimated_bytes > 0 and .free_bytes > 0" "$1/status.json" >/dev/null' _ "$root" "$v0"
sb SPAWN_SESSION_BACKUP_NOW="$(at 0)" -- copy
check "duplicate stamp refused" bash -c '[ "$1" -ne 0 ] && grep -q "exists already" "$2"' _ "$status" "$out"

echo "== append delta"
printf 'a2-appended\n' >>"$alice/.claude/projects/p1/a.jsonl"
sb SPAWN_SESSION_BACKUP_NOW="$(at 900)" -- copy
check "new_bytes=12 & unchanged sha kept" bash -c '[ "$(jq -r .new_bytes "$1/20261101T001500Z.counts")" = 12 ] && [ "$(grep " p1/b.jsonl$" "$1/20261101T000000Z.manifest" | cut -d" " -f1)" = "$(grep " p1/b.jsonl$" "$1/20261101T001500Z.manifest" | cut -d" " -f1)" ]' _ "$root/alice"

echo "== a day of versions & thinning"
for ((t = 1800; t < 24 * 3600; t += 900)); do
  [ "$t" -eq $((3 * 3600)) ] && rm -- "$alice/.claude/projects/p1/b.jsonl"
  [ "$t" -eq $((5 * 3600)) ] && printf 'c-second\n' >"$alice/.claude/projects/p1/c.jsonl"
  printf 'a at %s\n' "$t" >>"$alice/.claude/projects/p1/a.jsonl"
  sb SPAWN_SESSION_BACKUP_NOW="$(at "$t")" -- copy
  [ "$status" -eq 0 ] || { cat "$out"; exit 1; }
done
for t in $((24 * 3600)) $((30 * 3600)) $((36 * 3600)) $((47 * 3600)) $((48 * 3600)) $((60 * 3600)) \
  $((71 * 3600)) $((5 * 86400 - 7200)) $((5 * 86400 - 3600)) $((5 * 86400 - 2700)); do
  printf 'a at %s\n' "$t" >>"$alice/.claude/projects/p1/a.jsonl"
  sb SPAWN_SESSION_BACKUP_NOW="$(at "$t")" -- copy
done
now=$((5 * 86400))
count_all=$(ver_count "$root/alice")
check "106 versions of alice" [ "$count_all" -eq 106 ]
had_blocks=no; [ ! -e "$root/alice/20261101T060000Z.blocks" ] || had_blocks=yes
mkdir "$scratch/manifests"; cp -- "$root"/alice/*.manifest "$scratch/manifests/"

lost() {
  local lo_m lo_sha lo_size lo_mtime lo_path lo_v lo_found
  for lo_m in "$scratch"/manifests/*.manifest; do
    while read -r lo_sha lo_size lo_mtime lo_path; do
      lo_found=0
      for lo_v in "$root"/alice/2*Z; do
        [ -f "$lo_v/$lo_path" ] || continue
        if [ "$(head -c "$lo_size" <"$lo_v/$lo_path" | sha256sum | cut -d' ' -f1)" = "$lo_sha" ]; then lo_found=1; break; fi
      done
      [ "$lo_found" = 1 ] || echo "$(basename "$lo_m") $lo_path"
    done <"$lo_m"
  done
}

sb SPAWN_SESSION_BACKUP_NOW="$(at "$now")" SPAWN_SESSION_THIN_BUDGET=0 -- thin
check "first thin budget=0 leaves no marker & removes none" bash -c '[ "$1" -eq 0 ] && grep -q "is print-only (rule (c))" "$2" && ! grep -qE ": (would remove|kept|removed) " "$2" && grep -q "not judged yet (budget 0s)" "$2" && [ ! -e "$3/.thin-dry-run-done" ] && [ "$(find "$3/alice" -mindepth 1 -maxdepth 1 -type d -name "2*Z" | wc -l)" -eq "$4" ]' _ "$status" "$out" "$root" "$count_all"

sb SPAWN_SESSION_BACKUP_NOW="$(at "$now")" -- thin
cp -- "$out" "$scratch/thin-first.out"
check "first thin print-only leaves marker & removes none" bash -c 'grep -q "is print-only (rule (c))" "$1" && grep -q "would remove 20261101T" "$1" && [ -e "$2/.thin-dry-run-done" ] && [ "$(find "$2/alice" -mindepth 1 -maxdepth 1 -type d -name "2*Z" | wc -l)" -eq "$3" ]' _ "$out" "$root" "$count_all"

sb SPAWN_SESSION_BACKUP_NOW="$(at "$now")" -- thin --dry-run
check "--dry-run removes none & prints dry-run message" bash -c '[ "$(find "$1/alice" -mindepth 1 -maxdepth 1 -type d -name "2*Z" | wc -l)" -eq "$2" ] && ! grep -q "removed " "$3" && grep -q "thin --dry-run: prints what it would remove, removes nothing" "$3" && ! grep -q "the next one" "$3"' _ "$root" "$count_all" "$out"

verdicts() { grep -E '^session-backup: alice: (would remove|kept) ' "$1" || true; }
v_first=$(verdicts "$scratch/thin-first.out")
check "verdicts cached in mode-600 .thin-judged" bash -c 'grep -q ": would remove 20261101T070000Z " <<<"$1" && grep -q ": would remove 20261101T060000Z " <<<"$1" && [ "$(wc -l <"$2/alice/.thin-judged")" -eq "$(wc -l <<<"$1")" ] && [ "$(stat -c %a "$2/alice/.thin-judged")" = 600 ] && [ "$1" = "$3" ]' _ "$v_first" "$root" "$(verdicts "$out")"

unreadable=$(find "$root/alice/20261101T060000Z" "$root/alice/20261101T061500Z" -type f)
while read -r f; do chmod 000 -- "$f"; done <<<"$unreadable"
sb SPAWN_SESSION_BACKUP_NOW="$(at "$now")" -- thin --dry-run
check "--dry-run reuses cached verdicts without reading files" bash -c '[ "$1" -eq 0 ] && [ "$2" = "$3" ]' _ "$status" "$v_first" "$(verdicts "$out")"
[ ! -e "$root/alice/.thin-judged" ] || sed -i 's/^\(20261101T060000Z 20261101T061500Z [a-z]* [0-9a-f]* \)[0-9a-f]*$/\10000000000000000000000000000000000000000000000000000000000000000/' "$root/alice/.thin-judged"
sb SPAWN_SESSION_BACKUP_NOW="$(at "$now")" -- thin --dry-run
while read -r f; do chmod 400 -- "$f"; done <<<"$unreadable"
check "stale manifest sha invalidates cached verdict" bash -c '[ "$1" -eq 0 ] && grep -q "alice: kept 20261101T060000Z: " "$2" && ! grep -q "alice: would remove 20261101T060000Z " "$2"' _ "$status" "$out"

[ ! -e "$root/alice/.thin-judged" ] || mv -- "$root/alice/.thin-judged" "$scratch/thin-judged.saved"
sb SPAWN_SESSION_BACKUP_NOW="$(at "$now")" SPAWN_SESSION_THIN_BUDGET=0 -- thin --dry-run
check "budget=0 defers uncached alice verdicts" bash -c '[ "$1" -eq 0 ] && ! grep -qE "^session-backup: alice: (would remove|kept) " "$2" && grep -qE "^session-backup: bob: would remove " "$2" && grep -q "thin: $3 version(s) not judged yet (budget 0s); the next run goes on" "$2"' _ "$status" "$out" "$(wc -l <<<"$v_first")"
sb SPAWN_SESSION_BACKUP_NOW="$(at "$now")" -- thin --dry-run
check "next run finishes deferred verdicts" bash -c '[ "$1" = "$2" ] && ! grep -q "not judged yet" "$3"' _ "$v_first" "$(verdicts "$out")" "$out"
sb SPAWN_SESSION_BACKUP_NOW="$(at "$now")" SPAWN_SESSION_THIN_BUDGET=soon -- thin --dry-run
check "non-numeric thin budget refused" bash -c '[ "$1" -ne 0 ] && grep -q "SPAWN_SESSION_THIN_BUDGET must be a number of seconds" "$2"' _ "$status" "$out"

nf=$root/alice/20261101T071500Z/projects/p1/a.jsonl
nf_byte=$(head -c 1 "$nf"); chmod 600 -- "$nf"; printf 'X' | dd of="$nf" bs=1 seek=0 count=1 conv=notrunc status=none; chmod 400 -- "$nf"
sb SPAWN_SESSION_BACKUP_NOW="$(at "$now")" -- thin
kept=$(find "$root/alice" -mindepth 1 -maxdepth 1 -type d -name "2*Z" -printf '%f\n' | sort)
check "real thin removes superseded versions" bash -c '[ "$1" -eq 0 ] && [ "$(wc -l <<<"$2")" -lt "$3" ] && grep -q "removed 20261101T" "$4"' _ "$status" "$kept" "$count_all" "$out"
check "nothing ever copied is lost" bash -c '[ -z "$1" ]' _ "$(lost)"
check "keeps pre-delete, pre-rewrite, modified-next, daily-last & 48h versions" bash -c '
  grep -qx 20261101T024500Z <<<"$1" && [ -f "$2/alice/20261101T024500Z/projects/p1/b.jsonl" ] &&
  grep -qx 20261101T044500Z <<<"$1" && grep -qx 20261101T070000Z <<<"$1" &&
  grep -q "alice: kept 20261101T070000Z: a file of it is in no later version" "$3" &&
  ! grep -qx 20261103T120000Z <<<"$1" && ! grep -qx 20261101T060000Z <<<"$1" &&
  [ ! -e "$2/alice/20261101T060000Z.manifest" ] && [ ! -e "$2/alice/20261101T060000Z.counts" ] &&
  [ "$4" = yes ] && [ ! -e "$2/alice/20261101T060000Z.blocks" ] &&
  for v in 20261101T234500Z 20261102T230000Z 20261103T230000Z 20261105T220000Z 20261105T230000Z 20261105T231500Z; do grep -qx "$v" <<<"$1" || exit 1; done &&
  jq -e ".accounts[0].version == \"20261105T231500Z\"" "$2/status.json" >/dev/null
' _ "$kept" "$root" "$out" "$had_blocks"
check ".thin-judged pruned to surviving versions" bash -c 'while read -r v n _; do [ -d "$1/$v" ] && [ -d "$1/$n" ] || exit 1; done <"$1/.thin-judged"; [ -s "$1/.thin-judged" ]' _ "$root/alice"
chmod 600 -- "$nf"; printf '%s' "$nf_byte" | dd of="$nf" bs=1 seek=0 count=1 conv=notrunc status=none; chmod 400 -- "$nf"

for later in $((30 * 86400)) $((90 * 86400)) $((400 * 86400)); do sb SPAWN_SESSION_BACKUP_NOW="$(at "$later")" -- thin; done
check "deleted b.jsonl survives a year later & nothing lost" bash -c '[ -f "$1" ] && [ -z "$2" ]' _ "$root/alice/20261101T024500Z/projects/p1/b.jsonl" "$(lost)"

echo "== shrink & refused homes"
rm_tree "$alice/.claude/projects"; mkdir -p "$alice/.claude/projects"
before=$(ver_count "$root/alice")
sb SPAWN_SESSION_BACKUP_NOW="$(at $((5 * 86400 + 900)))" -- copy
check "shrink reported, recorded & keeps earlier versions" bash -c '[ "$1" -eq 0 ] && grep -q "SHRANK alice: 2 files now, 5 in 20261105T231500Z" "$2" && jq -e ".shrank" "$3/alice/20261106T001500Z.counts" >/dev/null && jq -e "[.accounts[]|select(.account==\"alice\")][0].shrank" "$3/status.json" >/dev/null && [ "$(find "$3/alice" -mindepth 1 -maxdepth 1 -type d -name "2*Z" | wc -l)" -eq $(($4 + 1)) ]' _ "$status" "$out" "$root" "$before"

carol=$scratch/home/carol dave=$scratch/home/dave
mkdir -p "$carol/elsewhere/.claude/projects/p" "$dave/.claude" "$dave/real-projects/p"
printf 'c\n' >"$carol/elsewhere/.claude/projects/p/c.jsonl"; ln -s elsewhere/.claude "$carol/.claude"
printf 'd\n' >"$dave/real-projects/p/d.jsonl"; ln -s ../real-projects "$dave/.claude/projects"
sb SPAWN_SESSION_HOMES="$carol:$dave:$bob" SPAWN_SESSION_BACKUP_NOW="$(at $((5 * 86400 + 1800)))" -- copy
check "symlinked homes refused while bob still copied & status updated" bash -c '[ "$1" -ne 0 ] && grep -q "REFUSED carol: .*/carol/.claude is a symlink" "$2" && grep -q "REFUSED dave: .*/dave/.claude/projects is a symlink" "$2" && [ ! -e "$3/carol" ] && [ ! -e "$3/dave" ] && [ -d "$3/bob/20261106T003000Z" ] && jq -e ".at == $4" "$3/status.json" >/dev/null' _ "$status" "$out" "$root" "$(at $((5 * 86400 + 1800)))"

echo "== restore & drill"
rt=$scratch/tmp
sb -- restore alice 20261101T024500Z "$rt/restored"
check "restore into scratch passes" bash -c '[ "$1" -eq 0 ] && grep -q "restored alice 20261101T024500Z" "$2" && [ -f "$3/projects/p1/b.jsonl" ]' _ "$status" "$out" "$rt/restored"
sb -- restore alice 20261101T024500Z "$rt/restored"
check "restore refuses non-empty target" bash -c '[ "$1" -eq 2 ] && grep -q "is not an empty directory" "$2"' _ "$status" "$out"
sb -- restore alice 20261101T024500Z "$alice/.claude/projects/r"
check "restore refuses live sessions" bash -c '[ "$1" -eq 2 ] && grep -q "is in the live sessions" "$2" && [ ! -e "$3" ]' _ "$status" "$out" "$alice/.claude/projects/r"
sb -- restore alice ../bob "$rt/r2"
check "restore refuses bad version" grep -q "not a version" "$out"

cp -- "$root/alice/20261101T024500Z.counts" "$scratch/counts.kept"
jq -c '.uid = 0' "$scratch/counts.kept" >"$root/alice/20261101T024500Z.counts"
sb -- restore alice 20261101T024500Z "$rt/restored-as-root"
check "restore refuses uid 0" bash -c '[ "$1" -ne 0 ] && grep -q "uid 0" "$2" && [ ! -e "$3" ]' _ "$status" "$out" "$rt/restored-as-root"
jq -c '.uid = 4242' "$scratch/counts.kept" >"$root/alice/20261101T024500Z.counts"
sb -- restore alice 20261101T024500Z "$rt/restored-as-other"
check "restore refuses mismatched uid" bash -c '[ "$1" -ne 0 ] && grep -q "names uid 4242, and alice.s .claude is uid" "$2" && [ ! -e "$3" ]' _ "$status" "$out" "$rt/restored-as-other"
cp -- "$scratch/counts.kept" "$root/alice/20261101T024500Z.counts"

sb -- drill
check "drill passes & cleans scratch" bash -c '[ "$1" -eq 0 ] && grep -q "DRILL PASSED .* alice 20261106T001500Z" "$2" && grep -q "DRILL PASSED .* bob " "$2" && ! compgen -G "$3/spawn-session-drill.*" >/dev/null' _ "$status" "$out" "$scratch/tmp"
printf 'damaged\n' >"$root/bob/20261106T003000Z/projects/p9/z.jsonl"
sb -- drill
check "drill fails on damaged version" bash -c '[ "$1" -ne 0 ] && grep -q "DRILL FAILED .* bob 20261106T003000Z.*does not match its manifest.*projects/p9/z.jsonl" "$2"' _ "$status" "$out"
printf 'z\n' >"$root/bob/20261106T003000Z/projects/p9/z.jsonl"

echo "== blocks & corruption detection"
frank=$scratch/home/frank root3=$scratch/backups3/spawn-sessions
mkdir -p "$frank/.claude/projects/p"
head -c 200000 /dev/urandom >"$frank/.claude/projects/p/big.bin"
printf 'small\n' >"$frank/.claude/projects/p/a.jsonl"
s3() { sb SPAWN_SESSION_BACKUP_ROOT="$root3" SPAWN_SESSION_HOMES="$frank" "$@"; }
s3 SPAWN_SESSION_BACKUP_NOW="$(at 0)" -- copy; f0=20261101T000000Z
check "f0 blocks index 0400 & 5 blocks verified" bash -c '[ "$1" -eq 0 ] && [ "$(stat -c %a "$2.blocks")" = 400 ] && grep -q "frank: blocks $3: 2 files, 5 blocks, 5 new (.*), 200006 bytes read" "$4" && cd "$5" && n=0 && for b in */*.zst; do [ "$(stat -c %a "$b")" = 400 ] && [ "$(zstd -d -q -c -- "$b" | sha256sum | cut -d" " -f1).zst" = "$(basename "$b")" ] || exit 1; n=$((n + 1)); done && [ "$n" -eq 5 ] && diff <(head -n -1 "$2.blocks" | jq -r "[.sha256, (.size|tostring), .path]|join(\" \")") <(awk "{print \$1,\$2,\$4}" "$2.manifest")' _ "$status" "$root3/frank/$f0" "$f0" "$out" "$root3/frank/blocks"

head -c 70000 /dev/urandom >>"$frank/.claude/projects/p/big.bin"
s3 SPAWN_SESSION_BACKUP_NOW="$(at 900)" -- copy; f1=20261101T001500Z
big() { head -n -1 "$1.blocks" | jq -c 'select(.path == "projects/p/big.bin") | .blocks'; }
check "grown file reads tail only (73392B, 2 new blocks)" bash -c '[ "$1" -eq 0 ] && grep -q "frank: blocks $2: 2 files, 6 blocks, 2 new (.*), 73392 bytes read" "$3" && [ "$(jq -c ".[:3]" <<<"$4")" = "$(jq -c ".[:3]" <<<"$5")" ] && [ "$(jq length <<<"$5")" -eq 5 ]' _ "$status" "$f1" "$out" "$(big "$root3/frank/$f0")" "$(big "$root3/frank/$f1")"
s3 -- _check frank; check "_check passes" bash -c '[ "$1" -eq 0 ] && grep -q "check frank: 2 indexes, 3 distinct files, 7 blocks named" "$2"' _ "$status" "$out"
s3 -- restore --from-blocks frank "$f1" "$rt/from-blocks"; fb_status=$status
s3 -- restore frank "$f1" "$rt/from-dir"
check "restore --from-blocks matches directory byte-for-byte" bash -c '[ "$1" -eq 0 ] && [ "$2" -eq 0 ] && diff -r -q -- "$3" "$4" && [ -s "$3/projects/p/big.bin" ]' _ "$fb_status" "$status" "$rt/from-blocks" "$rt/from-dir"
s3 -- drill; check "drill verifies blocks" bash -c '[ "$1" -eq 0 ] && grep -q "DRILL PASSED .* frank $2: .*rebuilt from its blocks byte for byte; check frank: " "$3"' _ "$status" "$f1" "$out"

idx=$root3/frank/$f1.blocks
b0=$(jq -r '.[0]' <<<"$(big "$root3/frank/$f1")") b4=$(jq -r '.[4]' <<<"$(big "$root3/frank/$f1")")
blk() { printf '%s/frank/blocks/%s/%s.zst' "$root3" "${1:0:2}" "$1"; }
cp -p -- "$idx" "$scratch/idx.kept"; cp -p -- "$(blk "$b0")" "$scratch/b0.kept"; cp -p -- "$(blk "$b4")" "$scratch/b4.kept"
put_back() { chmod 600 "$idx" "$(blk "$b0")" "$(blk "$b4")" 2>/dev/null || true; cp -- "$scratch/idx.kept" "$idx" && cp -- "$scratch/b0.kept" "$(blk "$b0")" && cp -- "$scratch/b4.kept" "$(blk "$b4")"; chmod 400 "$idx" "$(blk "$b0")" "$(blk "$b4")"; }
edit_index() { chmod 600 "$idx"; { head -n -1 "$scratch/idx.kept" | jq -c "if .path == \"projects/p/big.bin\" then $1 else . end"; tail -n 1 "$scratch/idx.kept"; } >"$idx"; }
expect_check_fail() { s3 -- _check frank; check "$1" bash -c '[ "$1" -eq 1 ] && grep -q "$2" "$3"' _ "$status" "$2" "$out"; }

chmod 600 "$(blk "$b0")"; head -c 65536 /dev/urandom | zstd -3 -q -c >"$(blk "$b0")"
expect_check_fail "bad block hash fails _check" "CHECK FAILED frank: .*block $b0 does not hash to its name"
s3 -- restore --from-blocks frank "$f1" "$rt/from-bad-block"; check "restore refuses bad block" bash -c '[ "$1" -ne 0 ] && grep -q "does not hash to its name" "$2"' _ "$status" "$out"
s3 -- drill; check "drill fails on bad block" bash -c '[ "$1" -ne 0 ] && grep -q "DRILL FAILED .* frank $2: from its blocks" "$3"' _ "$status" "$f1" "$out"
put_back

edit_index '.blocks = [.blocks[1], .blocks[0]] + .blocks[2:]'
expect_check_fail "reordered blocks fail _check" "CHECK FAILED frank: $f1 projects/p/big.bin: its blocks do not rebuild its sha256"
s3 -- restore --from-blocks frank "$f1" "$rt/from-bad-list"; check "restore refuses reordered blocks" bash -c '[ "$1" -ne 0 ] && grep -q "projects/p/big.bin: its blocks do not rebuild its sha256" "$2"' _ "$status" "$out"
put_back

edit_index '.sha256 = ("0" * 64)'; expect_check_fail "manifest mismatch fails _check" "CHECK FAILED frank: $f1.blocks disagrees with its manifest: projects/p/big.bin"; put_back

chmod 600 "$idx"
{ head -n -1 "$scratch/idx.kept" | jq -c 'select(.path != "projects/p/big.bin")'
  tail -n 1 "$scratch/idx.kept" | jq -c --argjson n "$(head -n -1 "$scratch/idx.kept" | jq -s '[.[]|select(.path!="projects/p/big.bin")]|{files:length,bytes:(map(.size)|add),blocks:(map(.blocks|length)|add)}')" '. + $n'; } >"$idx"
expect_check_fail "missing file line fails _check" "CHECK FAILED frank: $f1.blocks disagrees with its manifest: projects/p/big.bin"; put_back

chmod 600 "$idx"; { head -n -1 "$scratch/idx.kept"; head -n 1 "$scratch/idx.kept"; tail -n 1 "$scratch/idx.kept"; } >"$idx"
expect_check_fail "duplicate file line fails _check" "CHECK FAILED frank: $f1.blocks its file lines are not sorted and unique"; put_back

chmod 600 "$idx"; { head -n -1 "$scratch/idx.kept"; tail -n 1 "$scratch/idx.kept" | jq -c '.bytes += 1'; } >"$idx"
expect_check_fail "summary bytes mismatch fails _check" "CHECK FAILED frank: $f1.blocks its summary says"; put_back

mv -- "$idx" "$idx.partial"
expect_check_fail "unpublished .blocks.partial reported" "CHECK FAILED frank: $f1.blocks.partial is left"
s3 -- restore frank "$f1" "$rt/unpublished"; check "dir restore still works" [ "$status" -eq 0 ]
mv -- "$idx.partial" "$idx"

printf 'barrier\n' >>"$frank/.claude/projects/p/a.jsonl"
s3 SPAWN_SESSION_BACKUP_TEST_FAIL_AT=before-commit SPAWN_SESSION_BACKUP_NOW="$(at 1500)" -- copy
check "fail before commit leaves no blocks/dir" bash -c '[ "$1" -ne 0 ] && grep -q "failed before its commit" "$2" && [ ! -e "$3.blocks" ] && [ ! -e "$3.blocks.partial" ] && [ ! -d "$3" ]' _ "$status" "$out" "$root3/frank/20261101T002500Z"
expect_check_fail "orphan manifest reported" "CHECK FAILED frank: 20261101T002500Z.manifest has neither a .blocks nor a directory"
rm -f -- "$root3/frank/20261101T002500Z.manifest" "$root3/frank/20261101T002500Z.counts"

{ head -n -1 "$idx"; tail -n 1 "$idx" | jq -c '.version = "20261101T235900Z"'; } >"$root3/frank/20261101T235900Z.blocks"
expect_check_fail "uncommitted blocks index reported" "CHECK FAILED frank: 20261101T235900Z.blocks names no committed version"
chmod 600 "$root3/frank/20261101T235900Z.blocks"; rm -f -- "$root3/frank/20261101T235900Z.blocks"

chmod 600 "$idx"; head -n -1 "$scratch/idx.kept" >"$idx"
expect_check_fail "truncated index fails _check" "CHECK FAILED frank: $f1.blocks its last line is not the summary"; put_back

chmod 600 "$(blk "$b4")"; { zstd -d -q -c -- "$scratch/b4.kept"; head -c 70000 /dev/urandom; } | zstd -3 -q -c >"$(blk "$b4")"
expect_check_fail "overlong block fails _check" "CHECK FAILED frank: .*decompress beyond"
s3 -- restore --from-blocks frank "$f1" "$rt/from-overlong"; check "restore refuses overlong block" bash -c '[ "$1" -ne 0 ] && grep -q "decompress beyond" "$2"' _ "$status" "$out"
put_back

chmod 600 "$(blk "$b0")"; { cat -- "$scratch/b0.kept"; printf 'not a frame'; } >"$(blk "$b0")"
expect_check_fail "trailing garbage zstd fails _check" "CHECK FAILED frank: .*zstd failed on the blocks"
s3 -- restore --from-blocks frank "$f1" "$rt/from-zstd-failed"; check "restore refuses zstd trailing garbage" bash -c '[ "$1" -ne 0 ] && grep -q "zstd failed on the blocks" "$2"' _ "$status" "$out"
put_back

mf=$root3/frank/$f1.manifest; cp -p -- "$mf" "$scratch/mf.kept"; chmod 600 "$mf"
{ sed -n 1p "$scratch/mf.kept" | awk '{ $1 = "0000000000000000000000000000000000000000000000000000000000000000"; print }'; cat -- "$scratch/mf.kept"; } >"$mf"
expect_check_fail "duplicate manifest path fails _check" "CHECK FAILED frank: .*the manifest names .* twice"
cp -- "$scratch/mf.kept" "$mf"; chmod "$(stat -c %a "$scratch/mf.kept")" "$mf"

mv -- "$(blk "$b4")" "$scratch/b4.moved"
expect_check_fail "missing block fails _check" "CHECK FAILED frank: .*block $b4 is missing"
mv -- "$scratch/b4.moved" "$(blk "$b4")"
s3 -- _check frank; check "_check passes after restore" [ "$status" -eq 0 ]

find "$root3/frank/blocks" -type d -exec chmod 500 {} +
printf 'more\n' >>"$frank/.claude/projects/p/a.jsonl"
s3 SPAWN_SESSION_BACKUP_NOW="$(at 1800)" -- copy; f2=20261101T003000Z
find "$root3/frank/blocks" -type d -exec chmod 700 {} +
check "block write failure keeps dir version" bash -c '[ "$1" -eq 0 ] && grep -q "BLOCKS FAILED frank $2" "$3" && [ -d "$4/$2" ] && [ ! -e "$4/$2.blocks" ] && [ ! -e "$4/$2.blocks.partial" ]' _ "$status" "$f2" "$out" "$root3/frank"
printf 'more again\n' >>"$frank/.claude/projects/p/a.jsonl"
s3 SPAWN_SESSION_BACKUP_NOW="$(at 2700)" -- copy
s3 -- _check frank; check "next copy writes blocks & passes" bash -c '[ "$1" -eq 0 ] && [ -e "$2.blocks" ]' _ "$status" "$root3/frank/20261101T004500Z"

echo "== backup lock & status lock"
hold_lock() {
  bash -c 'exec 9<"$2" && flock "$1" 9 && exec sleep 120' _ "$1" "$root3" &
  holder=$!
  for _ in $(seq 100); do flock -n -x "$root3" true 2>/dev/null || return 0; sleep 0.1; done
  echo "test-session-backup: the lock was not taken" >&2; exit 2
}
release_lock() { kill "$holder" 2>/dev/null || true; wait "$holder" 2>/dev/null || true; }
status_at=$(jq .at "$root3/status.json") n3=$(ver_count "$root3/frank")
hold_lock -x
printf 'locked out\n' >>"$frank/.claude/projects/p/a.jsonl"
s3 SPAWN_SESSION_BACKUP_LOCK_WAIT=1 SPAWN_SESSION_BACKUP_NOW="$(at 3600)" -- copy
check "copy skips when locked & records last_skip" bash -c '[ "$1" -eq 0 ] && grep -q "SKIPPED copy: the backup lock on .* is held (waited 1 s)" "$2" && [ "$3" -eq "$4" ] && jq -e ".last_skip.what == \"copy\" and .last_skip.because == \"locked\" and .at == $5" "$6/status.json" >/dev/null' _ "$status" "$out" "$n3" "$(ver_count "$root3/frank")" "$status_at" "$root3"
s3 SPAWN_SESSION_BACKUP_LOCK_WAIT=1 SPAWN_SESSION_BACKUP_NOW="$(at 3700)" -- thin --dry-run
check "thin skips when locked" bash -c '[ "$1" -eq 0 ] && grep -q "SKIPPED thin" "$2" && jq -e ".last_skip.what == \"thin\"" "$3/status.json" >/dev/null' _ "$status" "$out" "$root3"
s3 SPAWN_SESSION_BACKUP_LOCK_WAIT=1 -- restore frank "$f1" "$rt/locked-out"
check "restore fails when locked" bash -c '[ "$1" -eq 2 ] && grep -q "nothing restored" "$2" && [ ! -e "$3" ]' _ "$status" "$out" "$rt/locked-out"
s3 SPAWN_SESSION_BACKUP_LOCK_WAIT=1 -- drill
check "drill fails when locked" bash -c '[ "$1" -eq 1 ] && grep -q "DRILL FAILED .*: the backup lock on .* is held" "$2"' _ "$status" "$out"
release_lock
hold_lock -s
s3 SPAWN_SESSION_BACKUP_LOCK_WAIT=1 -- restore frank "$f1" "$rt/shared"; check "restore shares lock" [ "$status" -eq 0 ]
s3 SPAWN_SESSION_BACKUP_LOCK_WAIT=1 SPAWN_SESSION_BACKUP_NOW="$(at 3800)" -- copy; check "copy waits on shared lock" bash -c '[ "$1" -eq 0 ] && grep -q "SKIPPED copy" "$2"' _ "$status" "$out"
release_lock
s3 SPAWN_SESSION_BACKUP_NOW="$(at 3900)" -- copy
check "copy runs once unlocked & keeps last_skip" bash -c '[ "$1" -eq 0 ] && [ "$(find "$2/frank" -mindepth 1 -maxdepth 1 -type d -name "2*Z" | wc -l)" -eq $(($3 + 1)) ] && jq -e ".last_skip.what == \"copy\" and .at == $4" "$2/status.json" >/dev/null' _ "$status" "$root3" "$n3" "$(at 3900)"

hold=$scratch/status-hold; mkdir -p "$hold" && chmod 1777 "$hold"
printf 'status race\n' >>"$frank/.claude/projects/p/a.jsonl"
(out=$scratch/a65-copy.out; s3 SPAWN_SESSION_BACKUP_TEST_STATUS_HOLD="$hold" SPAWN_SESSION_BACKUP_NOW="$(at 4100)" -- copy; echo "$status" >"$scratch/a65-copy.status") & a65_copy=$!
for _ in $(seq 300); do [ -e "$hold/in" ] && break; sleep 0.1; done
(out=$scratch/a65-skip.out; s3 SPAWN_SESSION_BACKUP_LOCK_WAIT=1 SPAWN_SESSION_BACKUP_NOW="$(at 4150)" -- copy; echo "$status" >"$scratch/a65-skip.status") & a65_skip=$!
for _ in $(seq 300); do grep -qs SKIPPED "$scratch/a65-skip.out" && break; sleep 0.1; done
sleep 1
check "skip waits for status lock" bash -c '[ -e "$1/in" ] && grep -q SKIPPED "$2" && [ ! -e "$3" ]' _ "$hold" "$scratch/a65-skip.out" "$scratch/a65-skip.status"
: >"$hold/go"; wait "$a65_copy" "$a65_skip" || true
check "status keeps both copy at and skip" bash -c '[ "$(cat "$1")" -eq 0 ] && [ "$(cat "$2")" -eq 0 ] && jq -e ".at == $4 and .last_skip.at == $5 and .last_skip.what == \"copy\"" "$3/status.json" >/dev/null && [ -z "$(find "$3" -maxdepth 1 -name "status.json.*")" ]' _ "$scratch/a65-copy.status" "$scratch/a65-skip.status" "$root3" "$(at 4100)" "$(at 4150)"

newest=$(find "$root3/frank" -mindepth 1 -maxdepth 1 -type d -name '2*Z' -printf '%f\n' | sort | tail -n 1)
nidx=$root3/frank/$newest.blocks; cp -p -- "$nidx" "$scratch/nidx.kept"; chmod 600 "$nidx"
{ head -n -1 "$scratch/nidx.kept" | jq -c 'if .path == "projects/p/big.bin" then .sha256 = ("0" * 64) else . end'; tail -n 1 "$scratch/nidx.kept"; } >"$nidx"
head -c 1000 /dev/urandom >>"$frank/.claude/projects/p/big.bin"
s3 SPAWN_SESSION_BACKUP_NOW="$(at 4200)" -- copy
check "grown file with wrong index sha read whole" bash -c '[ "$1" -eq 0 ] && grep -q "frank: blocks .*, $2 bytes read" "$3"' _ "$status" "$(stat -c %s "$frank/.claude/projects/p/big.bin")" "$out"
cp -- "$scratch/nidx.kept" "$nidx"; chmod 400 "$nidx"
s3 -- _check frank; check "_check still passes" [ "$status" -eq 0 ]

echo "== same-size mtime, appends, consistency & hostile archives"
erin=$scratch/home/erin root2=$scratch/backups2/spawn-sessions; mkdir -p "$erin/.claude/projects/p"
f=$erin/.claude/projects/p/f.jsonl
printf 'XXXX\n' >"$f"; touch -d '2026-10-01 00:00:00.123456789' "$f"
sb SPAWN_SESSION_BACKUP_ROOT="$root2" SPAWN_SESSION_HOMES="$erin" SPAWN_SESSION_BACKUP_NOW="$(at 0)" -- copy
printf 'YYYY\n' >"$f"; touch -d '2026-10-01 00:00:00.123456789' "$f"
sb SPAWN_SESSION_BACKUP_ROOT="$root2" SPAWN_SESSION_HOMES="$erin" SPAWN_SESSION_BACKUP_NOW="$(at 3600)" -- copy
check "same-size same-mtime rewrite inherits A" bash -c '[ "$(cut -d" " -f1 "$1/erin/20261101T000000Z.manifest")" = "$(cut -d" " -f1 "$1/erin/20261101T010000Z.manifest")" ] && grep -qx XXXX "$1/erin/20261101T010000Z/projects/p/f.jsonl"' _ "$root2"
printf 'XXXX\nmore\n' >"$f"; sb SPAWN_SESSION_BACKUP_ROOT="$root2" SPAWN_SESSION_HOMES="$erin" SPAWN_SESSION_BACKUP_NOW="$(at 7200)" -- copy
printf 'XXXX\nmore\nand more\n' >"$f"; sb SPAWN_SESSION_BACKUP_ROOT="$root2" SPAWN_SESSION_HOMES="$erin" SPAWN_SESSION_BACKUP_NOW="$(at 10800)" -- copy
check "appended bytes match" bash -c 'printf "XXXX\nmore\nand more\n" | cmp -s - "$1/erin/20261101T030000Z/projects/p/f.jsonl"' _ "$root2"
for _ in 1 2; do sb SPAWN_SESSION_BACKUP_ROOT="$root2" SPAWN_SESSION_HOMES="$erin" SPAWN_SESSION_BACKUP_NOW="$(at "$now")" -- thin; done
check "superseded appended version thinned" bash -c '[ ! -e "$1/erin/20261101T020000Z" ] && [ -d "$1/erin/20261101T030000Z" ]' _ "$root2"

consistent() {
  local cs_m cs_v cs_sha cs_size cs_mtime cs_path
  for cs_m in "$1"/*/2*Z.manifest; do
    cs_v=${cs_m%.manifest}
    while read -r cs_sha cs_size cs_mtime cs_path; do [ "$(sha256sum <"$cs_v/$cs_path" | cut -d' ' -f1)" = "$cs_sha" ] || { echo "$cs_v $cs_path"; return; }; done <"$cs_m"
    [ "$(find "$cs_v" -type f | wc -l)" -eq "$(wc -l <"$cs_m")" ] || echo "$cs_v: files beyond its manifest"
  done
}
check "all manifests match version files" bash -c 'printf "%s" "$1$2"; [ -z "$1$2" ]' _ "$(consistent "$root")" "$(consistent "$root2")"

mal=20261107T000000Z
tree_hash() { (cd "$1" && find . -path ./mallory -prune -o -type f -print0 | sort -z | xargs -0 -r sha256sum | sha256sum); }
before=$(tree_hash "$root")
printf '6\t1.0\tprojects/a/f\0' >"$scratch/mal.list"
hostile() {
  python3 -I -c "$2" "$scratch/$1.tar"
  sb -- _plan mallory "$mal" <"$scratch/mal.list"
  sb -- _receive mallory "$mal" "$account_uid" <"$scratch/$1.tar"
  receive_status=$status; cp -- "$out" "$scratch/$1.out"
  sb -- _abandon mallory "$mal"
}
mk='import sys, tarfile, io
t = tarfile.open(sys.argv[1], "w")
def link(name, to): i = tarfile.TarInfo(name); i.type = tarfile.SYMTYPE; i.linkname = to; t.addfile(i)
def file(name): d = b"pwned\n"; i = tarfile.TarInfo(name); i.size = len(d); t.addfile(i, io.BytesIO(d))
'
hostile dirlink "$mk"'link("projects/a", "../../alice"); file("projects/a/f"); t.close()'
check "hostile dirlink refused" bash -c '[ "$1" -ne 0 ] && grep -q "does not extract\|no file or directory" "$2"' _ "$receive_status" "$scratch/dirlink.out"
hostile abslink "$mk"'link("projects/a", "/etc"); t.close()'
check "hostile abslink refused" bash -c '[ "$1" -ne 0 ] && grep -q "holds what is no file or directory: projects/a" "$2"' _ "$receive_status" "$scratch/abslink.out"
hostile unasked "$mk"'file("projects/b"); t.close()'
check "hostile unasked file refused" bash -c '[ "$1" -ne 0 ] && grep -q "a file not asked for: projects/b" "$2"' _ "$receive_status" "$scratch/unasked.out"
hostile dotdot "$mk"'file("../../alice/x"); t.close()'
check "hostile dotdot refused & root untouched" bash -c '[ "$1" -ne 0 ] && [ "$2" = "$3" ] && [ ! -e "$4/mallory" ] && [ ! -e "$4/../alice" ]' _ "$receive_status" "$before" "$(tree_hash "$root")" "$root"
hostile setuid "$mk"'d = b"pwned\\n"; i = tarfile.TarInfo("projects/a/f"); i.size = len(d); i.mode = 0o6755; t.addfile(i, io.BytesIO(d)); t.close()'
check "hostile setuid bits never reach version" bash -c '[ -z "$(find "$1/mallory" -perm /7000)" ]' _ "$root"

finish_suite "test-session-backup"
