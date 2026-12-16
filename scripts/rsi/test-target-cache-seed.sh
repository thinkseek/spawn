#!/bin/sh
# Contract suite for scripts/rsi/gate.sh trusted 3p target seeding.
# usage: TMPDIR=/path/outside/tmp sh scripts/rsi/test-target-cache-seed.sh
set -eu
[ -n "${RUSTUP_HOME-}" ] || [ ! -d "$HOME/.rustup" ] || export RUSTUP_HOME="$HOME/.rustup"
case "$(cd "${TMPDIR:-/tmp}" 2>/dev/null && pwd -P)" in
    "" | /tmp | /tmp/* | /run | /run/* | /var/tmp | /var/tmp/* | /var/run | /var/run/*)
        echo "test-target-cache-seed: set TMPDIR outside /tmp, /run, /var/tmp; got ${TMPDIR:-unset}" >&2; exit 2 ;;
esac
gate=$(cd "$(dirname "$0")" && pwd)/gate.sh
test_gate_root=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/rsi/gate-bin.sh disable=SC1091
. "$(dirname "$0")/gate-bin.sh"
gate_root=$test_gate_root
if ! SPAWN_GATE_BIN=$(gate_rust_bin); then
    echo "test-target-cache-seed: cannot resolve a trusted spawn-gate binary" >&2; exit 2
fi
export SPAWN_GATE_BIN
sh "$(dirname "$gate")/test-gate-bin.sh"
work=$(mktemp -d); sed -n '/^rm_tree() {/,/^}/p' "$gate" >"$work/rm-tree.sh"; . "$work/rm-tree.sh"
export SPAWN_GATE_MIN_FREE_GB=0
cleanup() { status=$?; rm_tree "$work"; exit "$status"; }
trap cleanup EXIT
export HOME="$work/home" XDG_CACHE_HOME="$work/home/.cache"
mkdir -p "$HOME/.config/spawn" "$HOME/.ssh" "$HOME/.local/share/spawn-rsi" "$HOME/.hermes"
printf 'owner-secret\n' >"$HOME/.config/spawn/secret"; printf 'owner-session\n' >"$HOME/.claude.json"
repo=$work/repo.git seed=$work/seed
git init -q --bare "$repo"; git init -q --initial-branch=main "$seed"
mkdir -p "$seed/judge"; printf 'keep\n' >"$seed/judge/rule"
commit() {
    git -C "$seed" add -A
    git -C "$seed" -c user.name=t -c user.email=t@localhost commit -qm "$1"
    git -C "$seed" push -q -f "$repo" "HEAD:refs/heads/$1"
    git -C "$seed" rev-parse HEAD
}
printf '[package]\nname = "t"\nversion = "0.1.0"\nedition = "2021"\n' >"$seed/Cargo.toml"
mkdir -p "$seed/src" "$seed/tests"
cat >"$seed/src/lib.rs" <<'RS'
//! A crate with tests.
/// ```
/// assert_eq!(t::one(), 1);
/// ```
pub fn one() -> u32 { 1 }
#[cfg(test)]
mod tests {
    #[test] fn a() { assert_eq!(super::one(), 1); }
    #[test] #[ignore] fn c() { assert_eq!(super::one(), 1); }
}
RS
printf '#[test]\nfn extra() { assert_eq!(t::one(), 1); }\n' >"$seed/tests/extra.rs"
(cd "$seed" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q)
rust_base=$(commit base-rust)
case_ref() {
    git -C "$seed" checkout -q -f -B "$1" "$rust_base"
    printf '%s\n' "$1" >"$seed/value"; base=$(commit "$1")
}
integrator=$work/integrator
without_commits() {
    sed -E -e 's/^\{"v":1,/{/' -e 's/,"base":"[0-9a-f]+","candidate":"[0-9a-f]+"\}$/}/' \
        -e 's/,"passed":\[[^]]*\]//'
}
judge() { # <candidate> <scenario> [<seed>]
    rm_tree "$integrator"; mkdir -m 700 "$integrator"; : >"$integrator/stdout"
    if [ -n "${3-}" ]; then export SPAWN_GATE_TARGET_SEED="$3"; else unset SPAWN_GATE_TARGET_SEED || :; fi
    status=0
    SPAWN_GATE_VERDICT=$integrator/verdict \
        sh "$gate" "$repo" "$base" "$1" "$2" >"$work/gate.out" 2>&1 || status=$?
    echo "exit=$status $(without_commits 2>/dev/null <"$integrator/verdict" || true)"
}
expect() {
    case "$2" in *"$3"*) echo "ok   $1"; return ;; esac
    echo "FAIL $1: expected [$3] in [$2]"
    sed 's/^/     /' "$work/gate.out" 2>/dev/null | tail -n 25; exit 1
}
scen=$work/scenario
mkdir -p "$scen"; printf 'judge/\n' >"$scen/protected"; printf '#!/bin/sh\nexit 0\n' >"$scen/050.sh"
cat >"$scen/build" <<'EOF'
set -eu
if [ "${PWD##*/}" = candidate ]; then
    f=target/debug/deps/libserde-0123456789abcdef.rlib
    [ "$(cat "$f")" = serde ] && [ "$(stat -c %a "$f")" = 644 ] && [ "$(stat -c %h "$f")" = 1 ]
    fp=target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp
    [ -f "$fp" ] && [ -w "$fp" ]
    [ ! -e target/debug/deps/libt-1111222233334444.rlib ] && [ ! -e target/debug/.fingerprint/t-1111222233334444 ]
else
    mkdir -p target/debug/deps target/debug/build/serde-0123456789abcdef \
        target/debug/.fingerprint/serde-0123456789abcdef target/debug/.fingerprint/t-1111222233334444
    printf serde > target/debug/deps/libserde-0123456789abcdef.rlib
    printf ws > target/debug/deps/libt-1111222233334444.rlib
    printf ts > target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp
    printf ws > target/debug/.fingerprint/t-1111222233334444/lib
    printf gen > target/debug/build/serde-0123456789abcdef/out
fi
EOF
case_ref tc-same
expect "intra-gate trusted seed copies writable 3p into candidate" \
    "$(judge "$base" "$scen")" 'exit=0 {"verdict":"accepted"}'
expect "baseline 3p seed harvested" "$(cat "$work/gate.out")" "harvested trusted 3p seed from baseline"
expect "candidate seeded from trusted copies" "$(cat "$work/gate.out")" "candidate from trusted 3p seed seeded (copies="
cat >"$scen/build" <<'EOF'
set -eu
if [ "${PWD##*/}" = candidate ]; then [ ! -e target/debug/deps/libserde-0123456789abcdef.rlib ]
else
    mkdir -p target/debug/deps target/debug/.fingerprint/serde-0123456789abcdef
    printf serde > target/debug/deps/libserde-0123456789abcdef.rlib
    printf ts > target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp
fi
EOF
git -C "$seed" checkout -q -f -B tc-lock "$rust_base"
printf '\n' >>"$seed/Cargo.lock"; printf 'tc-lock\n' >"$seed/value"
tc_lock=$(commit tc-lock)
base=$rust_base
expect "candidate Cargo.lock change skips seed" \
    "$(judge "$tc_lock" "$scen")" 'exit=0 {"verdict":"accepted"}'
expect "manifest parity skip reported" "$(cat "$work/gate.out")" \
    "candidate not seeded: Cargo.lock or Cargo.toml differs from baseline"
tc_bad_seed=$work/tc-bad-seed
mkdir -p "$tc_bad_seed/target/debug/deps" "$tc_bad_seed/target/debug/.fingerprint"
printf '3p-ro\n' >"$tc_bad_seed/.mode"; printf serde >"$tc_bad_seed/target/debug/deps/libserde-1111222233334444.rlib"
chmod 444 "$tc_bad_seed/target/debug/deps/libserde-1111222233334444.rlib"
printf keep >"$work/tc-victim"; ln -s "$work/tc-victim" "$tc_bad_seed/target/debug/deps/evil"
cat >"$scen/build" <<'EOF'
set -eu
if [ "${PWD##*/}" = candidate ]; then
    [ ! -e target/debug/deps/evil ] && [ ! -L target/debug/deps/evil ] && mkdir -p target/debug/deps
    printf ok > target/debug/deps/libserde-1111222233334444.rlib
else
    [ ! -e target/debug/deps/libserde-1111222233334444.rlib ] && [ ! -e target/debug/deps/evil ] && [ ! -L target/debug/deps/evil ] && mkdir -p target/debug/deps
fi
EOF
case_ref tc-sym
expect "symlink in external seed refused fail-closed" \
    "$(judge "$base" "$scen" "$tc_bad_seed")" 'exit=0 {"verdict":"accepted"}'
expect "symlink seed refusal reported" "$(cat "$work/gate.out")" "not seeded: symlink in seed"
expect "symlink seed victim untouched" "$(cat "$work/tc-victim")" 'keep'
tc_ext_seed=$work/tc-ext-seed
mkdir -p "$tc_ext_seed/target/debug/deps" "$tc_ext_seed/target/debug/.fingerprint/serde-2222222222222222"
printf '3p-ro\n' >"$tc_ext_seed/.mode"; printf serde >"$tc_ext_seed/target/debug/deps/libserde-2222222222222222.rlib"
printf ts >"$tc_ext_seed/target/debug/.fingerprint/serde-2222222222222222/invoked.timestamp"
chmod 444 "$tc_ext_seed/target/debug/deps/libserde-2222222222222222.rlib" \
    "$tc_ext_seed/target/debug/.fingerprint/serde-2222222222222222/invoked.timestamp"
cat >"$scen/build" <<'EOF'
set -eu
f=target/debug/deps/libserde-2222222222222222.rlib
fp=target/debug/.fingerprint/serde-2222222222222222/invoked.timestamp
[ -f "$f" ] && [ "$(cat "$f")" = serde ] && [ "$(stat -c %a "$f")" = 644 ] && [ -w "$fp" ]
if [ "${PWD##*/}" = candidate ]; then [ "$(stat -c %h "$f")" = 1 ]; fi
EOF
case_ref tc-ext
expect "external trusted seed seeds baseline and candidate" \
    "$(judge "$base" "$scen" "$tc_ext_seed")" 'exit=0 {"verdict":"accepted"}'
expect "external seed baseline log" "$(cat "$work/gate.out")" "baseline from SPAWN_GATE_TARGET_SEED seeded ("
expect "external seed candidate log" "$(cat "$work/gate.out")" "candidate from trusted 3p seed seeded ("
git -C "$seed" checkout -q -f -B tc-transitive "$rust_base"
printf '[package]\nname = "t"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\nmembers = ["leaf"]\nexclude = ["vendor/git-wrapper"]\n' >"$seed/Cargo.toml"
mkdir -p "$seed/leaf/src" "$seed/vendor/git-wrapper/src"
printf 'pub fn leaf() {}\n' >"$seed/leaf/src/lib.rs"
printf 'pub fn wrapper() {}\n' >"$seed/vendor/git-wrapper/src/lib.rs"
printf '[package]\nname = "leaf"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\ngit-wrapper = { path = "../vendor/git-wrapper" }\n' >"$seed/leaf/Cargo.toml"
printf '[package]\nname = "git-wrapper"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nt = { path = "../.." }\n' >"$seed/vendor/git-wrapper/Cargo.toml"
(cd "$seed" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q)
printf 'tc-transitive\n' >"$seed/value"
base=$(commit tc-transitive)
cat >"$scen/build" <<'EOF'
set -eu
if [ "${PWD##*/}" = candidate ]; then
    rlib=target/debug/deps/libserde-0123456789abcdef.rlib
    [ -f "$rlib" ] || { echo "rlib missing" >&2; exit 1; }
    [ "$(cat "$rlib")" = serde ] || { echo "rlib content" >&2; exit 1; }
    [ "$(stat -c %a "$rlib")" = 644 ] || { echo "rlib mode" >&2; exit 1; }
    [ "$(stat -c %h "$rlib")" = 1 ] || { echo "rlib nlink" >&2; exit 1; }
    [ "$(stat -c %Y "$rlib")" = 1700000000 ] || { echo "rlib mtime" >&2; exit 1; }
    depinfo=target/debug/deps/serde-0123456789abcdef.d
    [ -f "$depinfo" ] || { echo "depinfo missing" >&2; exit 1; }
    [ "$(cat "$depinfo")" = /external/serde.rs: ] || { echo "depinfo content" >&2; exit 1; }
    [ "$(stat -c %a "$depinfo")" = 644 ] || { echo "depinfo mode" >&2; exit 1; }
    [ "$(stat -c %h "$depinfo")" = 1 ] || { echo "depinfo nlink" >&2; exit 1; }
    [ -w "$depinfo" ] || { echo "depinfo writable" >&2; exit 1; }
    [ "$(stat -c %Y "$depinfo")" = 1700000001 ] || { echo "depinfo mtime" >&2; exit 1; }
    fp=target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp
    [ -f "$fp" ] && [ -w "$fp" ] || { echo "fp missing or not writable" >&2; exit 1; }
    [ "$(stat -c %Y "$fp")" = 1700000002 ] || { echo "fp mtime" >&2; exit 1; }
    build_ts=target/debug/build/serde-0123456789abcdef/invoked.timestamp
    [ -f "$build_ts" ] || { echo "build_ts missing" >&2; exit 1; }
    [ "$(cat "$build_ts")" = ts ] || { echo "build_ts content" >&2; exit 1; }
    [ "$(stat -c %a "$build_ts")" = 644 ] || { echo "build_ts mode" >&2; exit 1; }
    [ "$(stat -c %h "$build_ts")" = 1 ] || { echo "build_ts nlink" >&2; exit 1; }
    [ -w "$build_ts" ] || { echo "build_ts writable" >&2; exit 1; }
    [ "$(stat -c %Y "$build_ts")" = 1700000003 ] || { echo "build_ts mtime" >&2; exit 1; }
    build_out=target/debug/build/serde-0123456789abcdef/out
    [ -f "$build_out" ] && [ -w "$build_out" ] || { echo "build_out missing or not writable" >&2; exit 1; }
    [ "$(stat -c %h "$build_out")" = 1 ] || { echo "build_out nlink" >&2; exit 1; }
    [ "$(stat -c %Y "$build_out")" = 1700000004 ] || { echo "build_out mtime" >&2; exit 1; }
    for gone in \
        deps/libgit_wrapper-1111222233334444.rlib \
        deps/git_wrapper-1111222233334444.d \
        deps/libt-2222333344445555.rlib \
        build/git-wrapper-1111222233334444 \
        .fingerprint/git-wrapper-1111222233334444 \
        .fingerprint/t-2222333344445555; do
        if [ -e "target/debug/$gone" ] || [ -L "target/debug/$gone" ]; then
            echo "not stripped: $gone" >&2; exit 1
        fi
    done
else
    mkdir -p target/debug/deps target/debug/build/serde-0123456789abcdef \
        target/debug/build/git-wrapper-1111222233334444 \
        target/debug/.fingerprint/serde-0123456789abcdef \
        target/debug/.fingerprint/git-wrapper-1111222233334444 \
        target/debug/.fingerprint/t-2222333344445555
    printf serde > target/debug/deps/libserde-0123456789abcdef.rlib
    touch -d @1700000000 target/debug/deps/libserde-0123456789abcdef.rlib
    printf '/external/serde.rs:\n' > target/debug/deps/serde-0123456789abcdef.d
    touch -d @1700000001 target/debug/deps/serde-0123456789abcdef.d
    printf ts > target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp
    touch -d @1700000002 target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp
    printf ts > target/debug/build/serde-0123456789abcdef/invoked.timestamp
    touch -d @1700000003 target/debug/build/serde-0123456789abcdef/invoked.timestamp
    printf gen > target/debug/build/serde-0123456789abcdef/out
    touch -d @1700000004 target/debug/build/serde-0123456789abcdef/out
    printf git > target/debug/deps/libgit_wrapper-1111222233334444.rlib
    printf '/cargo-home/git/checkouts/git-wrapper-abc/src/lib.rs:\n' > target/debug/deps/git_wrapper-1111222233334444.d
    printf git > target/debug/build/git-wrapper-1111222233334444/out
    printf git > target/debug/.fingerprint/git-wrapper-1111222233334444/invoked.timestamp
    printf ws > target/debug/deps/libt-2222333344445555.rlib
    printf ws > target/debug/.fingerprint/t-2222333344445555/lib
fi
EOF
expect "transitive Cargo.lock workspace deps stripped, .d writable, mtimes preserved" \
    "$(judge "$base" "$scen")" 'exit=0 {"verdict":"accepted"}'
expect "transitive Cargo.lock harvest ran" "$(cat "$work/gate.out")" \
    "harvested trusted 3p seed from baseline"
expect "transitive Cargo.lock candidate seeded" "$(cat "$work/gate.out")" \
    "candidate from trusted 3p seed seeded ("
# Gate -> check-tests.sh: shards from the build budget, weights bound read-only, a green run's rows merged,
# and SPAWN_GATE_TIMES_READ_DIR seeding a cache that has neither yet.
printf '#!/bin/sh\nexit 0\n' >"$scen/build"
cat >"$scen/check-tests.sh" <<'EOF'
#!/bin/sh
# Stands in for check-tests.sh: reports what the gate forwarded, emits the rows kept next to it.
d=$(dirname "$0")
echo "ct-env shards=${SPAWN_CHECK_TESTS_SHARDS-unset} weights=${SPAWN_CHECK_TESTS_WEIGHTS-unset} out=${SPAWN_CHECK_TESTS_WEIGHTS_OUT-unset} jobs=${CARGO_BUILD_JOBS-unset}"
if [ -n "${SPAWN_CHECK_TESTS_WEIGHTS-}" ]; then
    [ ! -w "$SPAWN_CHECK_TESTS_WEIGHTS" ] || { echo "ct-weights writable"; exit 3; }
    echo "ct-weights $(tr '\n\t' '@ ' <"$SPAWN_CHECK_TESTS_WEIGHTS")"
fi
if [ -n "${SPAWN_CHECK_TESTS_WEIGHTS_OUT-}" ] && [ -f "$d/ct-rows" ]; then
    cp "$d/ct-rows" "$SPAWN_CHECK_TESTS_WEIGHTS_OUT"
    echo "ct-out $(tr '\n\t' '@ ' <"$SPAWN_CHECK_TESTS_WEIGHTS_OUT")"
fi
[ ! -e "$d/ct-fail" ] || exit 1
EOF
chmod +x "$scen/check-tests.sh"
ct_w=$XDG_CACHE_HOME/spawn/gate-times/$rust_base/check-tests-weights.tsv
ct_dump() { tr '\n\t' '@ ' <"$1"; }  # -> a weights file as one line
ct_rows() { [ ! -e "$ct_w" ] || ct_dump "$ct_w"; }
printf 't\tlib\tt\t5\nnot a row\nt\ttest\textra\t9\n' >"$scen/ct-rows"
expect "gate: check-tests gets build-budget shards, CARGO_BUILD_JOBS, no weights yet, a writable weights out" \
    "$(export SPAWN_GATE_BUILD_JOBS=24; judge "$base" "$scen")" 'exit=0 {"verdict":"accepted"}'
expect "gate: check-tests first run's environment" "$(cat "$work/gate.out")" \
    "ct-env shards=6 weights=unset out=/tmp/check-tests-weights.out jobs=24"
expect "gate: a green check-tests keeps its valid rows only" "$(ct_rows)" 't lib t 5@t test extra 9@'
printf 't\ttest\textra\t12\n' >"$scen/ct-rows"
expect "gate: default build budget halves the shards" "$(judge "$base" "$scen")" 'exit=0 {"verdict":"accepted"}'
expect "gate: check-tests starts from the kept weights, read-only" "$(cat "$work/gate.out")" \
    "ct-env shards=2 weights=/tmp/check-tests-weights.tsv out=/tmp/check-tests-weights.out jobs=unset"
expect "gate: check-tests reads the kept weights through a read-only bind" "$(cat "$work/gate.out")" "ct-weights t lib t 5@t test extra 9"
expect "gate: the scoped run wrote only its own targets' rows" "$(cat "$work/gate.out")" "ct-out t test extra 12@"
expect "gate: a scoped run keeps the targets it did not run" "$(ct_rows)" 't lib t 5@t test extra 12@'
: >"$scen/ct-fail"
expect "gate: a check red on both trees is a host fault, not a verdict" "$(judge "$base" "$scen")" \
    'exit=6 {"host_fault":true,"scenario":"check-tests.sh"'
expect "gate: a red check-tests leaves the weights alone" "$(ct_rows)" 't lib t 5@t test extra 12@'
rm -f "$scen/ct-fail"
expect "gate: SPAWN_CHECK_TESTS_SHARDS is forwarded, a fresh cache reads the last gate's weights under SPAWN_GATE_TIMES_READ_DIR" \
    "$(ct_seed=$XDG_CACHE_HOME/spawn/gate-times
      export SPAWN_CHECK_TESTS_SHARDS=5 XDG_CACHE_HOME=$work/ct-cache SPAWN_GATE_TIMES_READ_DIR=$ct_seed; \
      judge "$base" "$scen")" 'exit=0 {"verdict":"accepted"}'
expect "gate: forwarded shard count, seeded weights bound read-only" "$(cat "$work/gate.out")" \
    "ct-env shards=5 weights=/tmp/check-tests-weights.tsv"
expect "gate: the seeded rows reach check-tests" "$(cat "$work/gate.out")" "ct-weights t lib t 5@t test extra 12"
expect "gate: the fresh cache keeps its own copy" "$(ct_dump "$work/ct-cache/spawn/gate-times/$rust_base/check-tests-weights.tsv")" \
    't lib t 5@t test extra 12@'
expect "gate: the read-only seed is never written" "$(ct_dump "$ct_w")" 't lib t 5@t test extra 12@'
sed -n '/^job_times_root() {/,/^}/p; /^times_seed() {/,/^}/p; /^job_time() {/,/^}/p' "$gate" >"$work/job-time.sh"
ct_time() { # <own cache dir> <read dir> -> the ms job_time reports for candidate.050.sh, or none
    ct_own=$1
    ( job_times_dir() { printf '%s' "$ct_own"; }
      # shellcheck disable=SC2034  # job_times_root, sourced below, caches the root here
      SPAWN_GATE_TIMES_READ_DIR=$2 gate_times_root=r
      ct_v=$(. "$work/job-time.sh" && job_time candidate 050.sh) || return
      echo "${ct_v:-none}" )
}
mkdir -p "$work/ct-seed/r"; printf '4321\n' >"$work/ct-seed/r/candidate.050.sh"
expect "gate: a time the cache lacks comes from the read-only seed" "$(ct_time "$work/ct-empty" "$work/ct-seed")" "4321"
mkdir -p "$work/ct-own"; printf '77\n' >"$work/ct-own/candidate.050.sh"
expect "gate: the cache's own time wins over the seed" "$(ct_time "$work/ct-own" "$work/ct-seed")" "77"
printf 'soon\n' >"$work/ct-own/candidate.050.sh"
expect "gate: an invalid own time falls back to the seed" "$(ct_time "$work/ct-own" "$work/ct-seed")" "4321"
ln -s "$work/ct-seed" "$work/ct-seed-link"
expect "gate: a symlinked seed directory is ignored" "$(ct_time "$work/ct-empty" "$work/ct-seed-link")" "none"
rm -f "$work/ct-seed/r/candidate.050.sh"; ln -s "$work/ct-own/candidate.050.sh" "$work/ct-seed/r/candidate.050.sh"
expect "gate: a symlinked seed file is ignored" "$(ct_time "$work/ct-empty" "$work/ct-seed")" "none"
mw=$work/rmtest; mkdir -p "$mw/tree/ro-dir/sub" "$mw/victimdir"
printf data >"$mw/tree/ro-dir/sub/file"; printf keep >"$mw/victimdir/victim"
ln "$mw/victimdir/victim" "$mw/tree/ro-dir/sub/hardlinked"
chmod 444 "$mw/tree/ro-dir/sub/file" "$mw/victimdir/victim"; chmod 555 "$mw/tree/ro-dir/sub" "$mw/tree/ro-dir" "$mw/victimdir"
ln -s "$mw/victimdir" "$mw/tree/linkdir"; ln -s "$mw/victimdir/victim" "$mw/tree/linkfile"; ln -s /etc/passwd "$mw/tree/passwd-link"
sh -c '. "$1"; rm_tree "$2"' sh "$work/rm-tree.sh" "$mw/tree"
expect "rm_tree removes 0444/0555 read-only trees" \
    "$([ ! -e "$mw/tree" ] && [ ! -L "$mw/tree" ] && echo gone || echo kept)" 'gone'
expect "rm_tree leaves symlink targets untouched" \
    "$([ "$(cat "$mw/victimdir/victim")" = keep ] &&
        [ "$(stat -c %a "$mw/victimdir")" = 555 ] &&
        [ "$(stat -c %a "$mw/victimdir/victim")" = 444 ] && echo yes || echo no)" 'yes'
expect "rm_tree never chmods regular files (hardlinked 0444 inode keeps its mode)" \
    "$(stat -c %a "$mw/victimdir/victim")" '444'
sed -n '/^target_cache_helper() {/,/^}/p' "$gate" >"$work/tc-helper.sh"
# shellcheck source=/dev/null
. "$work/tc-helper.sh"
target_cache_helper
hb=$work/harvest-build
mkdir -p "$hb/target/debug/deps" "$hb/target/debug/.fingerprint/ring-0123456789abcdef" \
    "$hb/target/debug/build/ring-0123456789abcdef"
printf '[package]\nname = "t"\nversion = "0.1.0"\nedition = "2021"\n' >"$hb/Cargo.toml"
printf 'version = 3\n\n[[package]]\nname = "t"\nversion = "0.1.0"\n' >"$hb/Cargo.lock"
rmeta=debug/deps/libring-0123456789abcdef.rmeta
printf ring >"$hb/target/$rmeta"
printf fp >"$hb/target/debug/.fingerprint/ring-0123456789abcdef/invoked.timestamp"
printf ts >"$hb/target/debug/build/ring-0123456789abcdef/invoked.timestamp"
chmod 644 "$hb/target/debug/build/ring-0123456789abcdef/invoked.timestamp"
hb_seed=$work/harvest-build-seed
hb_out=$(python3 -I "$work/target-cache.py" harvest "$hb/target" "$hb" "$hb_seed" 2>&1)
expect "cmd_harvest succeeds on baseline with debug/build" "$hb_out" "copies="
hb_orig=$hb/target/debug/build/ring-0123456789abcdef/invoked.timestamp
hb_harv=$hb_seed/target/debug/build/ring-0123456789abcdef/invoked.timestamp
expect "cmd_harvest keeps baseline and harvested debug/build invoked.timestamp writable and unlinked" \
    "$(python3 -I -c 'import os, stat, sys
so, sh = os.lstat(sys.argv[1]), os.lstat(sys.argv[2])
print(
    f"orig_w={bool(stat.S_IMODE(so.st_mode) & 0o200)}",
    f"orig_nlink={so.st_nlink}",
    f"harv_w={bool(stat.S_IMODE(sh.st_mode) & 0o200)}",
    f"harv_nlink={sh.st_nlink}",
)' "$hb_orig" "$hb_harv")" \
    "orig_w=True orig_nlink=1 harv_w=True harv_nlink=1"
hb_seeded=$work/harvest-build-seeded
hb_seed_out=$(python3 -I "$work/target-cache.py" seed "$hb_seed" "$hb_seeded" "" 2>&1)
expect "cmd_seed accepts harvested seed with writable debug/build" "$hb_seed_out" "copies="
expect "cmd_seed keeps seeded debug/build invoked.timestamp writable" \
    "$(python3 -I -c 'import os, stat, sys; s = os.lstat(sys.argv[1]); print(bool(stat.S_IMODE(s.st_mode) & 0o200), s.st_nlink)' \
        "$hb_seeded/debug/build/ring-0123456789abcdef/invoked.timestamp")" \
    "True 1"
printf rebuilt >"$hb_seeded/$rmeta"
expect "nested Clippy gets its own writable ring metadata" \
    "$(stat -c '%a %h' "$hb_seeded/clippy-env-guard/$rmeta") $(cat "$hb_seeded/clippy-env-guard/$rmeta")" \
    "644 1 ring"
expect "rebuilding ring leaves baseline writable and seed frozen" \
    "$(stat -c '%a %h' "$hb/target/$rmeta" "$hb_seed/target/$rmeta" "$hb_seeded/$rmeta" | tr '\n' ' ')$(cat "$hb_seed/target/$rmeta")" \
    "644 1 444 1 644 1 ring"
echo "target cache seed: all cases pass"
