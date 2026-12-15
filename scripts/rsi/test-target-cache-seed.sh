#!/bin/sh
# Contract suite for scripts/rsi/gate.sh trusted 3p target seeding:
# intra-gate baseline->candidate hardlinks, Cargo.lock manifest parity skip,
# external SPAWN_GATE_TARGET_SEED refusal/positive seeding, and read-only
# target cleanup via rm_tree.
#
# usage: TMPDIR=/path/outside/tmp sh scripts/rsi/test-target-cache-seed.sh
set -eu

if [ -z "${RUSTUP_HOME-}" ] && [ -d "$HOME/.rustup" ]; then
    export RUSTUP_HOME="$HOME/.rustup"
fi

case "$(cd "${TMPDIR:-/tmp}" 2>/dev/null && pwd -P)" in
    "" | /tmp | /tmp/* | /run | /run/* | /var/tmp | /var/tmp/* | /var/run | /var/run/*)
        echo "test-target-cache-seed: set TMPDIR to an existing private dir outside /tmp, /run and /var/tmp; got ${TMPDIR:-unset}" >&2
        exit 2
        ;;
esac

gate=$(cd "$(dirname "$0")" && pwd)/gate.sh
test_gate_root=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/rsi/gate-bin.sh disable=SC1091
. "$(dirname "$0")/gate-bin.sh"
# shellcheck disable=SC2034
gate_root=$test_gate_root
if ! SPAWN_GATE_BIN=$(gate_rust_bin); then
    echo "test-target-cache-seed: cannot resolve a trusted spawn-gate binary" >&2
    exit 2
fi
export SPAWN_GATE_BIN
sh "$(dirname "$gate")/test-gate-bin.sh"

rm_tree() {
    python3 -I - "$@" <<'PY' 2>/dev/null || :
import os, shutil, stat, sys


def unlock(path):
    try:
        st = os.lstat(path)
    except OSError:
        return
    if stat.S_ISLNK(st.st_mode):
        return
    mode = stat.S_IMODE(st.st_mode)
    if stat.S_ISDIR(st.st_mode):
        if (mode & 0o700) != 0o700:
            try:
                os.chmod(path, mode | 0o700)
            except OSError:
                pass
        try:
            with os.scandir(path) as entries:
                children = [entry.path for entry in entries]
        except OSError:
            children = []
        for child in children:
            unlock(child)
    elif stat.S_ISREG(st.st_mode) and (mode & 0o600) != 0o600:
        try:
            os.chmod(path, mode | 0o600)
        except OSError:
            pass


for path in sys.argv[1:]:
    if not os.path.lexists(path):
        continue
    try:
        st = os.lstat(path)
    except OSError:
        continue
    if stat.S_ISDIR(st.st_mode) and not stat.S_ISLNK(st.st_mode):
        unlock(path)
        shutil.rmtree(path, ignore_errors=True)
    else:
        try:
            os.unlink(path)
        except OSError:
            pass
PY
}

work=$(mktemp -d)
export SPAWN_GATE_MIN_FREE_GB=0
cleanup() {
    status=$?
    rm_tree "$work"
    exit "$status"
}
trap cleanup EXIT

export HOME="$work/home"
export XDG_CACHE_HOME="$HOME/.cache"
mkdir -p "$HOME/.config/spawn" "$HOME/.ssh" "$HOME/.local/share/spawn-rsi" "$HOME/.hermes"
printf 'owner-secret\n' >"$HOME/.config/spawn/secret"
printf 'owner-session\n' >"$HOME/.claude.json"

repo=$work/repo.git
seed=$work/seed
git init -q --bare "$repo"
git init -q --initial-branch=main "$seed"
mkdir -p "$seed/judge"
printf 'keep\n' >"$seed/judge/rule"
commit() {
    git -C "$seed" add -A
    git -C "$seed" -c user.name=t -c user.email=t@localhost commit -qm "$1"
    git -C "$seed" push -q -f "$repo" "HEAD:refs/heads/$1"
    git -C "$seed" rev-parse HEAD
}

printf '[package]\nname = "t"\nversion = "0.1.0"\nedition = "2021"\n' >"$seed/Cargo.toml"
mkdir -p "$seed/src" "$seed/tests"
cat >"$seed/src/lib.rs" <<'EOF'
//! A crate with tests.

/// One.
/// ```
/// assert_eq!(t::one(), 1);
/// ```
pub fn one() -> u32 { 1 }

#[cfg(test)]
mod tests {
    #[test]
    fn a() { assert_eq!(super::one(), 1); }
    #[test]
    #[ignore]
    fn c() { assert_eq!(super::one(), 1); }
}
EOF
printf '#[test]\nfn extra() { assert_eq!(t::one(), 1); }\n' >"$seed/tests/extra.rs"
(cd "$seed" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q)
rust_base=$(commit base-rust)

integrator=$work/integrator
without_commits() {
    sed -E -e 's/^\{"v":1,/{/' \
        -e 's/,"base":"[0-9a-f]+","candidate":"[0-9a-f]+"\}$/}/' \
        -e 's/,"passed":\[[^]]*\]//'
}
judge() {
    rm_tree "$integrator"
    mkdir -m 700 "$integrator"
    : >"$integrator/stdout"
    status=0
    SPAWN_GATE_VERDICT=$integrator/verdict \
        sh "$gate" "$repo" "$base" "$1" "$2" >"$work/gate.out" 2>&1 || status=$?
    echo "exit=$status $(without_commits 2>/dev/null <"$integrator/verdict" || true)"
}
judge_seed() {
    rm_tree "$integrator"
    mkdir -m 700 "$integrator"
    : >"$integrator/stdout"
    status=0
    SPAWN_GATE_VERDICT=$integrator/verdict SPAWN_GATE_TARGET_SEED=$1 \
        sh "$gate" "$repo" "$base" "$2" "$3" >"$work/gate.out" 2>&1 || status=$?
    echo "exit=$status $(without_commits 2>/dev/null <"$integrator/verdict" || true)"
}
expect() {
    case "$2" in
        *"$3"*) echo "ok   $1" ;;
        *)
            echo "FAIL $1: expected [$3] in [$2]"
            sed 's/^/     /' "$work/gate.out" 2>/dev/null | tail -n 25
            exit 1
            ;;
    esac
}

tc_protected() {
    printf 'judge/\n' >"$1/protected"
    printf '#!/bin/sh\nexit 0\n' >"$1/050.sh"
}

tc_seed_scen=$work/tc-seed-scen
mkdir -p "$tc_seed_scen"
tc_protected "$tc_seed_scen"
cat >"$tc_seed_scen/build" <<'EOF'
#!/bin/sh
set -eu
case "$PWD" in
*/candidate)
    [ -f target/debug/deps/libserde-0123456789abcdef.rlib ]
    [ "$(cat target/debug/deps/libserde-0123456789abcdef.rlib)" = serde ]
    [ "$(stat -c %a target/debug/deps/libserde-0123456789abcdef.rlib)" = 444 ]
    [ "$(stat -c %h target/debug/deps/libserde-0123456789abcdef.rlib)" -ge 2 ]
    [ -f target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp ]
    [ -w target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp ]
    [ ! -e target/debug/deps/libt-1111222233334444.rlib ]
    [ ! -e target/debug/.fingerprint/t-1111222233334444 ]
    ;;
*)
    mkdir -p target/debug/deps target/debug/build/serde-0123456789abcdef \
        target/debug/.fingerprint/serde-0123456789abcdef target/debug/.fingerprint/t-1111222233334444
    printf serde > target/debug/deps/libserde-0123456789abcdef.rlib
    printf ws > target/debug/deps/libt-1111222233334444.rlib
    printf ts > target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp
    printf ws > target/debug/.fingerprint/t-1111222233334444/lib
    printf gen > target/debug/build/serde-0123456789abcdef/out
    ;;
esac
EOF
git -C "$seed" checkout -q -f -B tc-same "$rust_base"
printf 'tc-same\n' >"$seed/value"
tc_same=$(commit tc-same)
base=$tc_same
expect "intra-gate trusted seed hardlinks 3p into candidate" \
    "$(judge "$tc_same" "$tc_seed_scen")" 'exit=0 {"verdict":"accepted"}'
expect "baseline 3p seed harvested" "$(cat "$work/gate.out")" "harvested trusted 3p seed from baseline"
expect "candidate seeded from trusted hardlinks" "$(cat "$work/gate.out")" "candidate from trusted 3p seed seeded (hardlinks="

tc_manifest_scen=$work/tc-manifest-scen
mkdir -p "$tc_manifest_scen"
tc_protected "$tc_manifest_scen"
cat >"$tc_manifest_scen/build" <<'EOF'
#!/bin/sh
set -eu
case "$PWD" in
*/candidate)
    [ ! -e target/debug/deps/libserde-0123456789abcdef.rlib ]
    ;;
*)
    mkdir -p target/debug/deps target/debug/.fingerprint/serde-0123456789abcdef
    printf serde > target/debug/deps/libserde-0123456789abcdef.rlib
    printf ts > target/debug/.fingerprint/serde-0123456789abcdef/invoked.timestamp
    ;;
esac
EOF
git -C "$seed" checkout -q -f -B tc-lock "$rust_base"
printf '\n' >>"$seed/Cargo.lock"
printf 'tc-lock\n' >"$seed/value"
tc_lock=$(commit tc-lock)
base=$rust_base
expect "candidate Cargo.lock change skips seed" \
    "$(judge "$tc_lock" "$tc_manifest_scen")" 'exit=0 {"verdict":"accepted"}'
expect "manifest parity skip reported" "$(cat "$work/gate.out")" \
    "candidate not seeded: Cargo.lock or Cargo.toml differs from baseline"

tc_bad_seed=$work/tc-bad-seed
mkdir -p "$tc_bad_seed/target/debug/deps" "$tc_bad_seed/target/debug/.fingerprint"
printf '3p-ro\n' >"$tc_bad_seed/.mode"
printf serde >"$tc_bad_seed/target/debug/deps/libserde-1111222233334444.rlib"
chmod 444 "$tc_bad_seed/target/debug/deps/libserde-1111222233334444.rlib"
printf keep >"$work/tc-victim"
ln -s "$work/tc-victim" "$tc_bad_seed/target/debug/deps/evil"
tc_symlink_scen=$work/tc-symlink-scen
mkdir -p "$tc_symlink_scen"
tc_protected "$tc_symlink_scen"
cat >"$tc_symlink_scen/build" <<'EOF'
#!/bin/sh
set -eu
case "$PWD" in
*/candidate)
    [ ! -e target/debug/deps/evil ] && [ ! -L target/debug/deps/evil ]
    ;;
*)
    [ ! -e target/debug/deps/libserde-1111222233334444.rlib ]
    [ ! -e target/debug/deps/evil ] && [ ! -L target/debug/deps/evil ]
    mkdir -p target/debug/deps
    printf ok > target/debug/deps/libserde-1111222233334444.rlib
    ;;
esac
EOF
git -C "$seed" checkout -q -f -B tc-sym "$rust_base"
printf 'tc-sym\n' >"$seed/value"
tc_sym=$(commit tc-sym)
base=$tc_sym
expect "symlink in external seed refused fail-closed" \
    "$(judge_seed "$tc_bad_seed" "$tc_sym" "$tc_symlink_scen")" 'exit=0 {"verdict":"accepted"}'
expect "symlink seed refusal reported" "$(cat "$work/gate.out")" "not seeded: symlink in seed"
expect "symlink seed victim untouched" "$(cat "$work/tc-victim")" 'keep'

tc_ext_seed=$work/tc-ext-seed
mkdir -p "$tc_ext_seed/target/debug/deps" "$tc_ext_seed/target/debug/.fingerprint/serde-2222222222222222"
printf '3p-ro\n' >"$tc_ext_seed/.mode"
printf serde >"$tc_ext_seed/target/debug/deps/libserde-2222222222222222.rlib"
chmod 444 "$tc_ext_seed/target/debug/deps/libserde-2222222222222222.rlib"
printf ts >"$tc_ext_seed/target/debug/.fingerprint/serde-2222222222222222/invoked.timestamp"
chmod 444 "$tc_ext_seed/target/debug/.fingerprint/serde-2222222222222222/invoked.timestamp"
tc_ext_scen=$work/tc-ext-scen
mkdir -p "$tc_ext_scen"
tc_protected "$tc_ext_scen"
cat >"$tc_ext_scen/build" <<'EOF'
#!/bin/sh
set -eu
case "$PWD" in
*/candidate)
    [ -f target/debug/deps/libserde-2222222222222222.rlib ]
    [ "$(cat target/debug/deps/libserde-2222222222222222.rlib)" = serde ]
    [ "$(stat -c %a target/debug/deps/libserde-2222222222222222.rlib)" = 444 ]
    [ "$(stat -c %h target/debug/deps/libserde-2222222222222222.rlib)" -ge 2 ]
    [ -w target/debug/.fingerprint/serde-2222222222222222/invoked.timestamp ]
    ;;
*)
    [ -f target/debug/deps/libserde-2222222222222222.rlib ]
    [ "$(stat -c %a target/debug/deps/libserde-2222222222222222.rlib)" = 444 ]
    [ -w target/debug/.fingerprint/serde-2222222222222222/invoked.timestamp ]
    ;;
esac
EOF
git -C "$seed" checkout -q -f -B tc-ext "$rust_base"
printf 'tc-ext\n' >"$seed/value"
tc_ext=$(commit tc-ext)
base=$tc_ext
expect "external trusted seed seeds baseline and candidate" \
    "$(judge_seed "$tc_ext_seed" "$tc_ext" "$tc_ext_scen")" 'exit=0 {"verdict":"accepted"}'
expect "external seed baseline log" "$(cat "$work/gate.out")" "baseline from SPAWN_GATE_TARGET_SEED seeded ("
expect "external seed candidate log" "$(cat "$work/gate.out")" "candidate from trusted 3p seed seeded ("

sed -n '/^rm_tree() {/,/^}/p' "$gate" >"$work/gate-rmtree.sh"
mkdir -p "$work/rmtest/tree/ro-dir/sub" "$work/rmtest/victimdir"
printf data >"$work/rmtest/tree/ro-dir/sub/file"
chmod 444 "$work/rmtest/tree/ro-dir/sub/file"
chmod 555 "$work/rmtest/tree/ro-dir/sub" "$work/rmtest/tree/ro-dir"
printf keep >"$work/rmtest/victimdir/victim"
chmod 444 "$work/rmtest/victimdir/victim"
chmod 555 "$work/rmtest/victimdir"
ln -s "$work/rmtest/victimdir" "$work/rmtest/tree/linkdir"
ln -s "$work/rmtest/victimdir/victim" "$work/rmtest/tree/linkfile"
ln -s /etc/passwd "$work/rmtest/tree/passwd-link"
sh -c '. "$1"; rm_tree "$2"' sh "$work/gate-rmtree.sh" "$work/rmtest/tree"
expect "rm_tree removes 0444/0555 read-only trees" \
    "$([ ! -e "$work/rmtest/tree" ] && [ ! -L "$work/rmtest/tree" ] && echo gone || echo kept)" 'gone'
expect "rm_tree leaves symlink targets untouched" \
    "$([ "$(cat "$work/rmtest/victimdir/victim")" = keep ] &&
        [ "$(stat -c %a "$work/rmtest/victimdir")" = 555 ] &&
        [ "$(stat -c %a "$work/rmtest/victimdir/victim")" = 444 ] && echo yes || echo no)" 'yes'
chmod 755 "$work/rmtest/victimdir"
chmod 644 "$work/rmtest/victimdir/victim"

echo "target cache seed: all cases pass"
