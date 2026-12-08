#!/bin/sh
# Tests of the gate (scripts/rsi/gate.sh) on throwaway repositories: no
# database; cargo only for the test-count cases (a crate with no
# dependencies, offline). Prints one line per case and exits non-zero on
# the first wrong verdict. Needs bwrap, as the gate does.
#
# Run it with a private TMPDIR (e.g. TMPDIR=/data/tmp/<you>-suite), never the
# shared one: the suite's own scratch and sockets then stay out of /tmp, and
# case 20's killed gate — which no trap cleans up — leaves its scratch in
# that TMPDIR for the case to remove. (The cleanup removes only the killed
# gate's own scratch, found by its session, but a private TMPDIR keeps any
# lapse local.) The TMPDIR must not contain the checkout the gate is run
# from (so not /data/tmp with the tree at /data/tmp/ccd/...): the gate
# refuses a tree under the host's TMPDIR, because its sandbox empties that
# directory whole, and every case would stop at the refusal. A TMPDIR unset,
# missing, or under /tmp, /run or /var/tmp is refused at the start, exit 2.
#
# usage: scripts/rsi/test-gate.sh
set -eu

# rustup finds its toolchains under the real $HOME, which is replaced below.
if [ -z "${RUSTUP_HOME-}" ] && [ -d "$HOME/.rustup" ]; then
    export RUSTUP_HOME="$HOME/.rustup"
fi

# The private TMPDIR, refused at the start (not 80 cases in): under /tmp,
# /run or /var/tmp (and /var/run), the roots the gate's sandbox replaces with
# its own (gate.sh `sandbox_once`), a case that needs the host's scratch seen
# through the sandbox (3d', the sandbox it broke started again) cannot
# happen, and fails with a message about the sandbox. The gate's own check
# (rsi/scenarios/check-test-gate.sh) runs the suite with TMPDIR at
# $HOME/test-gate/tmp, the gate runner's home inside its sandbox (a tmpfs
# with the sandbox's /tmp/test-gate bound on it): `pwd -P` reads that path,
# under the home, not /tmp, so the check is not refused.
case "$(cd "${TMPDIR:-/tmp}" 2>/dev/null && pwd -P)" in
    "" | /tmp | /tmp/* | /run | /run/* | /var/tmp | /var/tmp/* | /var/run | /var/run/*)
        echo "test-gate: set TMPDIR to an existing private directory outside /tmp, /run and /var/tmp (e.g. TMPDIR=/data/tmp/<you>-suite); it is ${TMPDIR:-unset}" >&2
        exit 2
        ;;
esac

gate=$(cd "$(dirname "$0")" && pwd)/gate.sh
test_gate_root=$(cd "$(dirname "$0")/../.." && pwd)
# The suite drives gate.sh, and both share the strict binary trust chain in
# scripts/rsi/gate-bin.sh (Codex R2 finding 4). Resolve the spawn-gate binary
# once here and export it: an injected SPAWN_GATE_BIN is strict-validated
# (absolute, regular, non-symlink, executable), an immutable controller tree
# uses its packaged bin, and a dev checkout resolves the exact pinned release
# through gate-fetch.sh. A bad injection fails the suite at once with exit 2
# instead of every case aborting inside the gate. There is deliberately NO
# `command -v spawn-gate` fallback: an ambient PATH binary must never shadow
# the verified standalone release.
# shellcheck source=scripts/rsi/gate-bin.sh
. "$(dirname "$0")/gate-bin.sh"
# shellcheck disable=SC2034 # gate_root is read by gate_rust_bin in gate-bin.sh
gate_root=$test_gate_root
if ! SPAWN_GATE_BIN=$(gate_rust_bin); then
    echo "test-gate: cannot resolve a trusted spawn-gate binary (see scripts/rsi/gate-bin.sh)" >&2
    exit 2
fi
export SPAWN_GATE_BIN
# Fast self-contained regression suite for the resolver trust chain: strict
# predicate truth table, symlink rejection, immutable-controller precedence
# and stale shared-target rejection (fake gate-fetch). Runs in about a second.
sh "$(dirname "$gate")/test-gate-bin.sh"
work=$(mktemp -d)
# The cases do not depend on this host's free disk; one case below raises
# the gate's floor to test the refusal.
export SPAWN_GATE_MIN_FREE_GB=0
# A file in the host's /tmp, which the sandbox must not show.
marker=$(mktemp /tmp/test-gate-marker.XXXXXX)
# Background helpers (listeners, fake servers) are killed on exit. One case
# copies the gate under /var/tmp (a root the sandbox empties); its scratch is
# removed on exit too, whatever happens in between.
background=""
masked=$work/no-masked-root
leftover=""
# Release files the suite's holders wait on (a lock held until the file
# exists): the exit creates them first, so a FAIL between a hold and its
# release ends the holder at once rather than at its bound.
releases=""
# The exit's cleanup. It never changes the suite's status: a helper killed
# just now (a server, a listener) may still be writing its last files while
# the scratch goes, and `rm -rf` then fails with "Directory not empty" (a
# suite whose every case passed exited 1 so inside a gate, check-test-gate,
# 2026-11-09). It retries, and says what it could not remove.
cleanup() {
    status=$?
    if [ -n "$releases" ]; then
        for release in $releases; do : >"$release" 2>/dev/null || true; done
        # Long enough for every poll of them (0.32 s at most) to see them
        # before the scratch, and the files with it, goes.
        sleep 1
    fi
    # shellcheck disable=SC2086 # pids
    kill $background 2>/dev/null || true
    # shellcheck disable=SC2086 # paths without spaces
    [ -z "$leftover" ] || rm -f $leftover
    for _ in 1 2 3 4 5; do
        rm -rf "$work" "$marker" "$masked" 2>/dev/null && break
        sleep 1
    done
    [ ! -e "$work" ] || echo "test-gate: could not remove $work" >&2
    exit "$status"
}
trap cleanup EXIT

# The owner's home, with secrets the candidate must not read. The gate's base
# cache goes under it too, never into the real one.
export HOME="$work/home"
export XDG_CACHE_HOME="$HOME/.cache"
cache=$XDG_CACHE_HOME/spawn/gate-base
mkdir -p "$HOME/.config/spawn" "$HOME/.ssh" "$HOME/.local/share/spawn-rsi"
echo owner-secret >"$HOME/.config/spawn/secret"
echo owner-key >"$HOME/.ssh/id_test"
echo owner-session >"$HOME/.claude.json"
# Files no deny-list named: the allow-list hides them too.
printf '[credential]\n\thelper = owner-helper\n' >"$HOME/.gitconfig"
echo owner-oauth >"$HOME/.claude.json.backup"
echo 'export TOKEN=owner' >"$HOME/.bash_history"
mkdir -p "$HOME/.hermes"
echo owner-hermes >"$HOME/.hermes/key"
echo SPAWN_DATABASE_URL=owner >"$HOME/.local/share/spawn-rsi/spawn.env"

repo=$work/repo.git
seed=$work/seed
git init -q --bare "$repo"
git init -q --initial-branch=main "$seed"
commit() {
    git -C "$seed" add -A
    git -C "$seed" -c user.name=t -c user.email=t@localhost commit -qm "$1"
    git -C "$seed" push -q -f "$repo" "HEAD:refs/heads/$1"
    git -C "$seed" rev-parse HEAD
}
printf 'one\n' >"$seed/value"
mkdir -p "$seed/judge"
printf 'keep\n' >"$seed/judge/rule"
# A crate with tests and lint configuration, for the ratchets.
mkdir -p "$seed/crates/lib/src"
printf '[package]\nname = "lib"\n\n[lints.clippy]\nall = "deny"\n' >"$seed/crates/lib/Cargo.toml"
cat >"$seed/crates/lib/src/lib.rs" <<'EOF'
#![deny(missing_docs)]
//! A library.

#[cfg(test)]
mod tests {
    #[test]
    fn one() {}

    #[tokio::test]
    async fn two() {}
}
EOF
lib=$seed/crates/lib/src/lib.rs
base=$(commit base)

# The controller's scenarios: a build hook that writes a "binary", a task
# scenario that wants value=two, a regression scenario that wants the binary,
# a check that runs the candidate's own `probe.sh` when it has one, a ratchet
# task scenario that prints a metric and then runs the candidate's
# `noise.sh`, a ratchet scenario that always fails, and a protected path.
scenarios=$work/scenarios
mkdir -p "$scenarios"
cat >"$scenarios/build" <<'EOF'
#!/bin/sh
cp value built
EOF
cat >"$scenarios/007.sh" <<'EOF'
#!/bin/sh
[ "$(cat value)" = two ]
EOF
cat >"$scenarios/check-built.sh" <<'EOF'
#!/bin/sh
[ -f built ] && [ "$(cat built)" = "$(cat value)" ]
EOF
cat >"$scenarios/check-probe.sh" <<'EOF'
#!/bin/sh
[ ! -f probe.sh ] || sh probe.sh
EOF
cat >"$scenarios/008.sh" <<'EOF'
#!/bin/sh
# rsi: ratchet
echo "METRIC speed baseline=10 candidate=5"
[ ! -f noise.sh ] || sh noise.sh
[ "$(cat value)" = two ]
EOF
cat >"$scenarios/009.sh" <<'EOF'
#!/bin/sh
# rsi: ratchet
exit 1
EOF
printf 'judge/\n# a comment\n\n' >"$scenarios/protected"

branch() {
    git -C "$seed" checkout -q -B "$1" "$base"
}
# judge <candidate> [<scenario>] [<scenarios-dir>]: run the gate as the
# integrator does, with SPAWN_GATE_VERDICT in a directory of its own, and
# print `exit=<status> <verdict file>`, without the commits the verdict names
# (checked once, below). The gate's output is in gate.out.
integrator=$work/integrator
judge() {
    rm -rf "$integrator"
    mkdir -m 700 "$integrator"
    : >"$integrator/stdout"
    status=0
    SPAWN_GATE_VERDICT=$integrator/verdict sh "$gate" "$repo" "$base" "$1" "${3:-$scenarios}" ${2:+"$2"} \
        >"$work/gate.out" 2>&1 || status=$?
    echo "exit=$status $(without_commits 2>/dev/null <"$integrator/verdict" || true)"
}
without_commits() {
    # The fact's version (`"v":1`, first), its commits and the regressions
    # that passed are said once, below (passed_of); every other expectation
    # reads the rest.
    sed -E -e 's/^\{"v":1,/{/' -e 's/,"base":"[0-9a-f]+","candidate":"[0-9a-f]+"\}$/}/' \
        -e 's/,"passed":\[[^]]*\]//'
}
# passed_of: the last verdict's `passed` ("The regressions that passed"),
# `passed=<list>`, or `passed=none` for a verdict without one.
passed_of() {
    printf 'passed=%s\n' "$(sed -n -E 's/.*,"passed":\[([^]]*)\].*/\1/p' "$integrator/verdict" | grep . || echo none)"
}
expect() {
    case "$2" in
    *"$3"*) echo "ok   $1" ;;
    *)
        echo "FAIL $1: expected $3 in $2"
        sed 's/^/     /' "$work/gate.out" | tail -n 20
        exit 1
        ;;
    esac
}
refuse() {
    case "$2" in
    *"$3"*)
        echo "FAIL $1: did not expect $3 in $2"
        exit 1
        ;;
    *) echo "ok   $1" ;;
    esac
}

branch good
printf 'two\n' >"$seed/value"
good=$(commit good)
expect "red then green lands" "$(judge "$good" "$scenarios/007.sh")" 'exit=0 {"verdict":"accepted"}'
expect "the verdict file and stdout agree" "$(tail -n 1 "$work/gate.out" | without_commits)" '{"verdict":"accepted"}'
expect "every fact begins with its version" "$(cat "$integrator/verdict")" '{"v":1,"verdict":"accepted",'
expect "the verdict names the commits it judged, resolved" "$(cat "$integrator/verdict")" \
    "\"base\":\"$base\",\"candidate\":\"$good\"}"
expect "a ref is resolved to its commit" \
    "$(SPAWN_GATE_VERDICT=$work/by-ref sh "$gate" "$repo" "$base" refs/heads/good "$scenarios" >/dev/null 2>&1; cat "$work/by-ref")" \
    "\"candidate\":\"$good\"}"
expect "a candidate that names no commit is no verdict" \
    "exit=$(sh "$gate" "$repo" "$base" no-such-ref "$scenarios" >/dev/null 2>&1 || echo $?)" 'exit=3'
empty_revision() {
    empty_side=$1
    empty_value=$2
    empty_base=$base
    empty_candidate=$good
    if [ "$empty_side" = base ]; then
        empty_base=$empty_value
    else
        empty_candidate=$empty_value
    fi
    empty_status=0
    empty_output=$(sh "$gate" "$repo" "$empty_base" "$empty_candidate" "$scenarios" 2>&1) || empty_status=$?
    printf 'exit=%s %s' "$empty_status" "$empty_output"
}
# Empty plus Rust char::is_whitespace's 25 code points. The octal bytes keep
# the cases readable and preserve trailing newlines through command substitution.
for empty_side in base candidate; do
    for empty_code in \
        '' '\011' '\012' '\013' '\014' '\015' '\040' \
        '\302\205' '\302\240' '\341\232\200' \
        '\342\200\200' '\342\200\201' '\342\200\202' '\342\200\203' \
        '\342\200\204' '\342\200\205' '\342\200\206' '\342\200\207' \
        '\342\200\210' '\342\200\211' '\342\200\212' \
        '\342\200\250' '\342\200\251' '\342\200\257' \
        '\342\201\237' '\343\200\200'
    do
        empty_value=$(printf "${empty_code}X")
        empty_value=${empty_value%X}
        expect "empty $empty_side revision ($empty_code) is a parameter error" \
            "$(empty_revision "$empty_side" "$empty_value")" \
            "exit=64 gate: $empty_side revision is empty or whitespace"
    done
done
empty_non_utf8=
for empty_locale in zh_CN.GB18030 ja_JP.eucJP ja_JP.SJIS ko_KR.eucKR; do
    if locale -a | grep -Fxi "$empty_locale" >/dev/null 2>&1; then
        empty_non_utf8=$empty_locale
        break
    fi
done
if [ -n "$empty_non_utf8" ]; then
    empty_value=$(printf '\302\240X')
    empty_value=${empty_value%X}
    for empty_side in base candidate; do
        expect "empty $empty_side revision in $empty_non_utf8 is a parameter error" \
            "$(LC_ALL=$empty_non_utf8 empty_revision "$empty_side" "$empty_value")" \
            "exit=64 gate: $empty_side revision is empty or whitespace"
    done
else
    echo 'note: no non-UTF-8 locale: the non-UTF-8 revision case is not run'
fi
expect "no task scenario: regression only" "$(judge "$good")" 'exit=0 {"verdict":"accepted"}'
# The regressions that passed (objective 056): named in the verdict, in
# the log's order; 007.sh, unsolved on the base, passes here as a
# regression. With 007.sh the task, it is the verdict itself, not in it.
expect "the verdict names the regressions that passed" "$(passed_of)" \
    'passed="007.sh","check-built.sh","check-probe.sh"'
judge "$good" "$scenarios/007.sh" >/dev/null
expect "but not the task's own scenario" "$(passed_of)" 'passed="check-built.sh","check-probe.sh"'

# No room in TMPDIR: exit 5 and a no-room fact in the verdict file (no
# verdict), before any scratch is made. The integrator records it as
# `no_room`, which does not count toward a halt.
roomless=$work/roomless-tmp
mkdir "$roomless"
expect "a TMPDIR without room stops the gate with its own status" \
    "$(export TMPDIR="$roomless" SPAWN_GATE_MIN_FREE_GB=1000000000; judge "$good")" \
    'exit=5 {"no_room":true,"free_kb":'
expect "the reason names the floor and TMPDIR" "$(cat "$integrator/verdict")" \
    "\"min_gb\":1000000000,\"tmpdir\":\"$roomless\"}"
expect "and the free space, in KiB" \
    "$(grep -Ec '^\{"v":1,"no_room":true,"free_kb":[0-9]+,"min_gb"' "$integrator/verdict")" 1
refuse "with no verdict" "$(cat "$integrator/verdict")" '"verdict"'
expect "a verdict file that cannot be written still exits 5" \
    "exit=$(export TMPDIR="$roomless" SPAWN_GATE_MIN_FREE_GB=1000000000
            SPAWN_GATE_VERDICT=$work/no-such-dir/verdict sh "$gate" "$repo" "$base" "$good" "$scenarios" \
                >/dev/null 2>&1 || echo $?)" 'exit=5'
expect "and says why" "$(cat "$work/gate.out")" 'under SPAWN_GATE_MIN_FREE_GB=1000000000: not starting'
refuse "and leaves no scratch" "$(ls -A "$roomless")" 'spawn-gate'
expect "a floor that is not whole GiB is an abort (exit 3), not short room" \
    "$(export SPAWN_GATE_MIN_FREE_GB=lots; judge "$good")" 'exit=3 '
refuse "and writes no no-room fact" "$(cat "$integrator/verdict" 2>/dev/null || true)" 'no_room'
expect "a TMPDIR whose free space cannot be read is an abort too" \
    "$(export TMPDIR="$work/no-such-tmp" SPAWN_GATE_MIN_FREE_GB=1; judge "$good")" 'exit=3 '
expect "the gate's scratch is named for cleanup" \
    "$(export TMPDIR="$roomless"; . "$(dirname "$gate")/../disk.sh"; basename "$(gate_scratch)")" 'spawn-gate.'
rm -rf "$roomless"

expect "a task scenario already green on the base" "$(judge "$good" "$scenarios/check-built.sh")" 'already passes'

branch protected
printf 'two\n' >"$seed/value"
printf 'weaker\n' >"$seed/judge/rule"
touched=$(commit protected)
expect "protected path refused" "$(judge "$touched" "$scenarios/007.sh")" 'protected'

# The controller's own protected list covers what picks or configures the
# toolchain that builds the candidate as the owner at deploy.
listed=$work/listed-scenarios
mkdir -p "$listed"
cp "$scenarios/007.sh" "$listed/"
cp "$(dirname "$gate")/../../rsi/scenarios/protected" "$listed/protected"
for path in rust-toolchain rust-toolchain.toml .cargo/config.toml; do
    branch "toolchain-$(echo "$path" | tr -c 'a-z\n' -)"
    printf 'two\n' >"$seed/value"
    mkdir -p "$seed/$(dirname "$path")"
    printf '[toolchain]\npath = "/opt/elsewhere"\n' >"$seed/$path"
    toolchain=$(commit "toolchain-$(echo "$path" | tr -c 'a-z\n' -)")
    expect "the protected list covers $path" \
        "$(judge "$toolchain" "$listed/007.sh" "$listed")" 'candidate touches protected paths'
done

# The gate's Rust binary trust chain (Codex R1 P1 #2 / Seed F2 / R2 finding
# 4): a relative SPAWN_GATE_BIN is never accepted as a PATH word or resolved
# against cwd; a missing or symlinked value fails the strict predicate (the
# old `[ -f ] && [ -x ]` followed symlinks); the first resolution aborts
# with exit 3 and the exact rule phrase. The suite itself resolves through
# the same gate-bin.sh library at startup and runs test-gate-bin.sh (see the
# header block). The arguments mirror the judge() helper: $4 is the
# scenarios directory and $5 the scenario file.
relbin_out=$work/relbin.out
relbin_status=0
SPAWN_GATE_BIN=relative/spawn-gate sh "$gate" "$repo" "$base" "$good" "$scenarios" "$scenarios/007.sh" \
    >"$relbin_out" 2>&1 || relbin_status=$?
expect "a relative SPAWN_GATE_BIN aborts the gate with exit 3" "exit=$relbin_status" 'exit=3'
expect "and the stderr names the absolute-path rule" \
    "$(grep -F 'SPAWN_GATE_BIN must be an absolute path' "$relbin_out" || true)" \
    'SPAWN_GATE_BIN must be an absolute path'
relbin_missing_out=$work/relbin-missing.out
relbin_missing_status=0
SPAWN_GATE_BIN="$work/does-not-exist/spawn-gate" sh "$gate" "$repo" "$base" "$good" "$scenarios" "$scenarios/007.sh" \
    >"$relbin_missing_out" 2>&1 || relbin_missing_status=$?
expect "an absolute SPAWN_GATE_BIN that is not a regular executable file aborts with exit 3" \
    "exit=$relbin_missing_status" 'exit=3'
expect "and the stderr names the strict regular non-symlink rule" \
    "$(grep -F 'SPAWN_GATE_BIN must be an absolute, regular, non-symlink executable file' "$relbin_missing_out" || true)" \
    'SPAWN_GATE_BIN must be an absolute, regular, non-symlink executable file'
# A symlink to the trusted binary itself must be rejected: [ -f ]/[ -x ]
# follow the link, so only the explicit `[ ! -L ]` predicate closes it.
relbin_symlink=$work/gate-symlink-bin
ln -s -- "$SPAWN_GATE_BIN" "$relbin_symlink"
relbin_symlink_out=$work/relbin-symlink.out
relbin_symlink_status=0
SPAWN_GATE_BIN="$relbin_symlink" sh "$gate" "$repo" "$base" "$good" "$scenarios" "$scenarios/007.sh" \
    >"$relbin_symlink_out" 2>&1 || relbin_symlink_status=$?
expect "a symlinked SPAWN_GATE_BIN aborts the gate with exit 3" \
    "exit=$relbin_symlink_status" 'exit=3'
expect "and the stderr names the non-symlink rule" \
    "$(grep -F 'non-symlink' "$relbin_symlink_out" || true)" 'non-symlink'

branch buildtime
printf 'two\n' >"$seed/value"
printf 'fn main() {}\n' >"$seed/build.rs"
buildtime=$(commit buildtime)
expect "build-time code refused" "$(judge "$buildtime")" 'build-time'

branch regress
printf 'two\n' >"$seed/value"
mkdir -p "$seed/x"
commit regress >/dev/null
# A regression: the build hook copies `value`, so break the candidate by
# making the check fail through a tree that has no value at all.
git -C "$seed" rm -q value
printf 'two\n' >"$seed/other"
regress=$(commit regress-2)
expect "a failing check rejects" "$(judge "$regress")" '"verdict":"rejected"'

# 5a. Checks run twice (task 127: one e2e run that failed under load rejected
# an 85-minute gate). A check that fails twice on the candidate and passes on
# the base is a regression; one that fails once and then passes is a flake;
# one that fails on the candidate and on the base is no verdict (exit 4).
branch broken-probe
printf 'two\n' >"$seed/value"
printf 'echo "probe: broken"\nexit 1\n' >"$seed/probe.sh"
broken_probe=$(commit broken-probe)
# One job at a time (objective 208 (c)): beside other jobs, a check that
# failed twice and passes on the base runs once more alone first (5a-alone,
# below); here the serial rule's own words.
expect "a check that fails twice and passes on the base is a regression" \
    "$(export SPAWN_GATE_JOBS=1; judge "$broken_probe")" \
    'exit=0 {"verdict":"rejected","reason":"regression: check-probe.sh fails on the candidate"}'
expect "a rejection names the regressions that passed before it, not the one that failed" "$(passed_of)" \
    'passed="007.sh","check-built.sh"'
expect "it ran again before the base" "$(cat "$work/gate.out")" \
    '| == regression: check-probe.sh must still pass (again: a failing check runs twice)'
expect "and the log says why" "$(cat "$work/gate.out")" \
    'check-probe.sh passes on the base and failed twice on the candidate: a regression'
branch flaky
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<'EOF'
# Fails on its first run only: the tree is the candidate's, writable.
[ -f .probe-ran ] && exit 0
: >.probe-ran
echo "probe: a load flake"
exit 1
EOF
flaky=$(commit flaky)
expect "a check that fails once and then passes is a flake, not a regression, named in the verdict" \
    "$(judge "$flaky")" 'exit=0 {"verdict":"accepted","flakes":["check-probe.sh"]}'
# In the log's order: check-probe.sh, the known failure of the gate before,
# is judged first.
expect "a flake that passed again is a regression that passed too" "$(passed_of)" \
    'passed="check-probe.sh","007.sh","check-built.sh"'
expect "the log says it" "$(cat "$work/gate.out")" \
    'check-probe.sh failed once (1) and passed again on the candidate: a flake, not a regression'
# 5a-tests (objective 208 (b), rev-f on #28): a check that fails twice on
# the candidate goes to the base only when one test failed in both runs.
# Two runs that each name their failing tests (`FAILED <test>:`) and share
# none: each failing test passed in the other run, a flake, accepted and
# named. One test in both runs, or a run that names none (a build that
# failed, a crash), goes to the base as before. One job at a time, so
# that the base's verdict is the serial rule's (5a-alone has the other).
apart_dir() { # <name> <first run's line> <second run's line> [<first run's second line> [<second run's second line> [<first run's exit status, 1>]]]
    mkdir -p "$work/apart-$1"
    cp -r "$scenarios/." "$work/apart-$1/"
    cat >"$work/apart-$1/check-zz.sh" <<EOF
#!/bin/sh
# Passes on the base (value one); on the candidate, its runs by these lines.
[ "\$(cat value)" = one ] && exit 0
n=1
while [ -e ran.zz.\$n ]; do n=\$((n + 1)); done
: >ran.zz.\$n
case \$n in
1) printf '%s\\n' "$2" "${4-}"; exit ${6:-1} ;;
2) printf '%s\\n' "$3" "${5-}"; exit 1 ;;
esac
exit 0
EOF
}
apart_dir apart "FAILED lib::tests::first: boom" "FAILED lib::tests::second: boom"
expect "two failing runs that share no failing test are a flake, accepted and named" \
    "$(export SPAWN_GATE_JOBS=1; judge "$good" "" "$work/apart-apart")" 'exit=0 {"verdict":"accepted","flakes":["check-zz.sh"]}'
expect "the log names the tests of each run" "$(cat "$work/gate.out")" \
    '| check-zz.sh failed twice on the candidate (1, then 1) but no test failed in both runs (lib::tests::first; then lib::tests::second): each failing test passed in the other run, a flake, not a regression'
refuse "and it never went to the base" "$(cat "$work/gate.out")" '| == base: check-zz.sh'
apart_dir shared "FAILED lib::tests::first: boom" "FAILED lib::tests::first: boom again"
expect "one test failing in both runs goes to the base: a regression" \
    "$(export SPAWN_GATE_JOBS=1; judge "$good" "" "$work/apart-shared")" \
    'exit=0 {"verdict":"rejected","reason":"regression: check-zz.sh fails on the candidate"}'
expect "after its run on the base" "$(cat "$work/gate.out")" \
    'check-zz.sh passes on the base and failed twice on the candidate: a regression'
apart_dir silent "error: could not compile" "FAILED lib::tests::second: boom"
expect "a run that names no failing test goes to the base: a regression" \
    "$(export SPAWN_GATE_JOBS=1; judge "$good" "" "$work/apart-silent")" \
    'exit=0 {"verdict":"rejected","reason":"regression: check-zz.sh fails on the candidate"}'
# A run that also crashed a test binary (`CRASHED <target>:`, rev-g's F1 on
# 208 R1): the crash names no test, so the runs cannot be compared; to the
# base, as before.
apart_dir crashed "FAILED lib::tests::first: boom" "FAILED lib::tests::second: boom" "CRASHED -p a --lib: signal: 6, SIGABRT: process abort signal"
expect "a run that crashed a test binary goes to the base: a regression" \
    "$(export SPAWN_GATE_JOBS=1; judge "$good" "" "$work/apart-crashed")" \
    'exit=0 {"verdict":"rejected","reason":"regression: check-zz.sh fails on the candidate"}'
refuse "never a flake" "$(cat "$work/gate.out")" 'a flake, not a regression'
# The mirror of the silent case (rev-b's F1 on 208 R4): the first run names
# a failing test, the second exits 1 naming none (a build error, a leftover
# check): nothing to compare, so to the base, never a flake.
apart_dir silent2 "FAILED lib::tests::first: boom" "error: could not compile"
expect "a second run that names no failing test goes to the base: a regression" \
    "$(export SPAWN_GATE_JOBS=1; judge "$good" "" "$work/apart-silent2")" \
    'exit=0 {"verdict":"rejected","reason":"regression: check-zz.sh fails on the candidate"}'
refuse "never a flake, silent in the second run" "$(cat "$work/gate.out")" 'a flake, not a regression'
# A first run that exits 2 (a harness failure) though it names a failing
# test, the second naming another (rev-b's b-any-exit on 208 R4): the rule
# reads only runs that both exit 1, so not a flake.
apart_dir exit2 "FAILED lib::tests::first: boom" "FAILED lib::tests::second: boom" "" "" 2
(export SPAWN_GATE_JOBS=1; judge "$good" "" "$work/apart-exit2") >"$work/exit2.verdict"
refuse "a run that exited 2 is never half of a flake" "$(cat "$work/gate.out")" 'a flake, not a regression'
refuse "nor accepted" "$(cat "$work/exit2.verdict")" '"verdict":"accepted"'
# The same with the crash in the second run only (rev-g's F1 on 208 R2: each
# run's CRASHED line is looked for).
apart_dir crashed2 "FAILED lib::tests::first: boom" "FAILED lib::tests::second: boom" "" "CRASHED -p a --lib: signal: 6, SIGABRT: process abort signal"
expect "a second run that crashed a test binary goes to the base: a regression" \
    "$(export SPAWN_GATE_JOBS=1; judge "$good" "" "$work/apart-crashed2")" \
    'exit=0 {"verdict":"rejected","reason":"regression: check-zz.sh fails on the candidate"}'
refuse "never a flake, crashed in the second run" "$(cat "$work/gate.out")" 'a flake, not a regression'
# 5a-nofailfast (rev-b's F2 on 208 R4): the real rsi/scenarios/check-tests.sh
# names the failing tests of every test binary, not only the first one's
# (cargo's --no-fail-fast; (b)'s flake rule compares the tests two runs
# failed, so a run that stopped at its first failing binary hides the
# rest). A two-crate workspace with no dependencies (offline), a failing
# test in each; the script runs as it is, from a copy of its directory
# layout with what it needs beside it (scripts/pg-url.sh, failed-tests.awk);
# only its database is a stand-in: psql and scenario-db.sh that answer
# nothing (the run's tests read no database).
ct_ctl=$work/ct-ctl
mkdir -p "$ct_ctl/rsi/scenarios" "$ct_ctl/scripts/rsi" "$ct_ctl/scripts/blackbox" "$work/ct-bin"
ct_root=$(cd "$(dirname "$gate")/../.." && pwd)
cp "$ct_root/rsi/scenarios/check-tests.sh" "$ct_ctl/rsi/scenarios/"
cp "$ct_root/scripts/pg-url.sh" "$ct_ctl/scripts/"
cp "$(dirname "$gate")/failed-tests.awk" "$ct_ctl/scripts/rsi/"
printf '#!/bin/sh\nexit 0\n' >"$ct_ctl/scripts/blackbox/scenario-db.sh"
printf '#!/bin/sh\nexit 0\n' >"$work/ct-bin/psql"
chmod 755 "$work/ct-bin/psql"
ct_ws=$work/ct-ws
mkdir -p "$ct_ws/a/src" "$ct_ws/b/src"
printf '[workspace]\nmembers = ["a", "b"]\nresolver = "2"\n' >"$ct_ws/Cargo.toml"
for c in a b; do
    printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$c" >"$ct_ws/$c/Cargo.toml"
    printf '#[cfg(test)]\nmod tests {\n    #[test]\n    fn %s_fails() {\n        panic!("%s breaks");\n    }\n}\n' "$c" "$c" >"$ct_ws/$c/src/lib.rs"
done
(cd "$ct_ws" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q)
ct_status=0
ct_out=$(cd "$ct_ws" && PATH="$work/ct-bin:$PATH" CARGO_NET_OFFLINE=true CARGO_TARGET_DIR="$ct_ws/target" \
    SPAWN_TEST_DATABASE_URL="postgres://u@localhost:5432/ct" sh "$ct_ctl/rsi/scenarios/check-tests.sh" 2>&1) || ct_status=$?
expect "check-tests.sh names the first crate's failing test" "$ct_out" 'FAILED tests::a_fails: '
expect "and the second crate's: every test binary runs (--no-fail-fast)" "$ct_out" 'FAILED tests::b_fails: '
expect "and fails" "exit=$ct_status" 'exit=1'
# 5a-newline (objective 208 (a)): a stage line starts on a line of its own,
# whatever the scenario printed last. The check's first run prints its
# last words with no newline, fails, and passes again.
nonl=$work/nonl
cp -r "$scenarios" "$nonl"
cat >"$nonl/check-nonl.sh" <<'EOF'
#!/bin/sh
[ -f .nonl-ran ] && exit 0
: >.nonl-ran
printf 'nonl: no newline at the end'
exit 1
EOF
expect "a check whose output ends with no newline" "$(judge "$good" "" "$nonl")" 'exit=0 {"verdict":"accepted","flakes":["check-nonl.sh"]}'
expect "has its last words on a line of their own" \
    "lines=$(grep -cx '| nonl: no newline at the end' "$work/gate.out")." 'lines=1.'
refuse "never glued to the stage line after them" "$(cat "$work/gate.out")" 'no newline at the end| stage'
refuse "nor to any other line" "$(grep -F 'no newline at the end' "$work/gate.out" | grep -vx '| nonl: no newline at the end' || true)" 'no newline'
# 5a-messages (objective 208 (d)): check-tests.sh's FAILED lines
# (scripts/rsi/failed-tests.awk): a test's message is its panic's, not its
# first line of output; a Python-backed test names its failing Python test
# and its error.
failed_awk=$(dirname "$gate")/failed-tests.awk
cat >"$work/cargo-rust.log" <<'EOF'
---- a::prints_then_panics stdout ----
some printed line
thread 'a::prints_then_panics' panicked at src/lib.rs:10:5:
assertion `left == right` failed
  left: 1
---- a::plain stdout ----
thread 'a::plain' panicked at src/lib.rs:20:5:
boom

failures:
test result: FAILED. 0 passed; 2 failed
EOF
cat >"$work/cargo-python.log" <<'EOF'
---- the_model_relay_passes_its_self_test stdout ----
thread 'the_model_relay_passes_its_self_test' panicked at crates/spawn-cli/tests/model_relay.rs:17:5:

..F.
======================================================================
FAIL: test_x (__main__.RelayTest.test_x)
----------------------------------------------------------------------
Traceback (most recent call last):
  File "model-relay-test.py", line 3, in test_x
AssertionError: 0.71 not less than 0.7

failures:
test result: FAILED. 0 passed; 1 failed
EOF
expect "a test that printed before it panicked: the panic's message" "$(awk -f "$failed_awk" "$work/cargo-rust.log")" \
    'FAILED a::prints_then_panics: src/lib.rs:10:5: assertion `left == right` failed'
expect "a plain panic, as before" "$(awk -f "$failed_awk" "$work/cargo-rust.log")" \
    'FAILED a::plain: src/lib.rs:20:5: boom'
expect "a Python-backed test: its failing Python test and the assertion" "$(awk -f "$failed_awk" "$work/cargo-python.log")" \
    'FAILED the_model_relay_passes_its_self_test: crates/spawn-cli/tests/model_relay.rs:17:5: FAIL: test_x (__main__.RelayTest.test_x): AssertionError: 0.71 not less than 0.7'
expect "its Python lines still listed before it" "$(awk -f "$failed_awk" "$work/cargo-python.log")" \
    '  in the_model_relay_passes_its_self_test: AssertionError: 0.71 not less than 0.7'
cat >"$work/cargo-crash.log" <<'EOF'
running 2 tests
.error: test failed, to rerun pass `-p a --lib`

Caused by:
  process didn't exit successfully: `/x/target/debug/deps/a-d4b1 --quiet` (signal: 6, SIGABRT: process abort signal)

running 1 test
---- tests::flaky_one stdout ----
noise
thread 'tests::flaky_one' (3152561) panicked at b/src/lib.rs:4:41:
boom one

failures:
test result: FAILED. 0 passed; 1 failed
error: test failed, to rerun pass `-p b --lib`

Caused by:
  process didn't exit successfully: `/x/target/debug/deps/b-9f2e --quiet` (exit status: 101)
error: 2 targets failed:
EOF
expect "a test binary that aborted: CRASHED, with cargo's target and its status" "$(awk -f "$failed_awk" "$work/cargo-crash.log")" \
    'CRASHED -p a --lib: signal: 6, SIGABRT: process abort signal'
expect "beside the other binary's failing test" "$(awk -f "$failed_awk" "$work/cargo-crash.log")" \
    'FAILED tests::flaky_one: b/src/lib.rs:4:41: boom one'
# b's cause line is the shape an older cargo prints for a failed test's
# binary (cargo 1.99 prints none for exit 101: rev-g's F2 on 208 R2); it
# must not read as a crash.
refuse "a binary whose tests failed (exit 101) is no crash" "$(awk -f "$failed_awk" "$work/cargo-crash.log")" 'CRASHED -p b'
cat >"$work/cargo-rusty.log" <<'EOF'
---- t::rusty stdout ----
ERROR: a line the test printed
thread 't::rusty' panicked at src/a.rs:1:1:
the real message

failures:
EOF
expect "a Rust test that prints ERROR: keeps its panic's message" "$(awk -f "$failed_awk" "$work/cargo-rusty.log")" \
    'FAILED t::rusty: src/a.rs:1:1: the real message'
broken_scenarios=$work/broken
cp -r "$scenarios" "$broken_scenarios"
printf '#!/bin/sh\necho "broken: fails on every tree"\nexit 1\n' >"$broken_scenarios/check-broken.sh"
printf '#!/bin/sh\nexit 0\n' >"$broken_scenarios/check-tests.sh"
expect "a check that fails on the candidate and on the base is no verdict" \
    "$(judge "$good" "" "$broken_scenarios")" \
    'exit=6 {"host_fault":true,"scenario":"check-broken.sh","on":"candidate and base","runs":"1, then 1 on the candidate; 1, then 1 on the base"'
expect "the log says so" "$(cat "$work/gate.out")" \
    'check-broken.sh fails on the candidate and on the base: a host or harness fault, no verdict'
expect "with every base result cached the base is built for it" \
    "$(judge "$good" "" "$broken_scenarios")" 'exit=6 {"host_fault":true,"scenario":"check-broken.sh"'
expect "the cached run still judged it on the base" "$(cat "$work/gate.out")" \
    'check-broken.sh fails on the base too (1, then 1)'
# 5a'. Main is red on a check (design-main-red.md): a check that fails twice
# on the candidate and twice on the base, both base runs failing the same
# tests (check-tests.sh's `FAILED <test>: <message>` lines), is main_red, a
# fact about main (exit 6, `on` `main`, the shared failures); one whose base
# runs fail once and then pass, or fail different tests, stays the host's
# (`candidate and base`). The red check named by SPAWN_GATE_BASE_CHECK runs
# on the base before the candidate: passing, the verdict says main is green
# on it again (`base_check`); failing alike, main is still red.
red_scenarios=$work/red
cp -r "$scenarios" "$red_scenarios"
printf '#!/bin/sh\nexit 0\n' >"$red_scenarios/check-tests.sh"
cat >"$red_scenarios/check-red.sh" <<'EOF'
#!/bin/sh
echo "FAILED lib::tests::adds: assertion failed: 1 + 1 == 3"
echo "FAILED lib::tests::other: boom"
exit 1
EOF
expect "a check failing twice on the base with the same tests is main red" \
    "$(judge "$good" "" "$red_scenarios")" \
    'exit=6 {"host_fault":true,"scenario":"check-red.sh","on":"main","runs":"1, then 1 on the candidate; 1, then 1 on the base"'
expect "naming the failing tests both base runs share" "$(cat "$integrator/verdict")" \
    '"failures":[{"test":"lib::tests::adds","message":"assertion failed: 1 + 1 == 3"},{"test":"lib::tests::other","message":"boom"}]'
expect "the log says main is red" "$(cat "$work/gate.out")" \
    'check-red.sh fails on the base twice with the same failing tests: main is red on it'
# For an owner's push (SPAWN_GATE_RED_UNSOLVED=1, design-owner-push-between-
# gates.md) the check main is red on is unsolved on the base, not a
# regression and no stop: the push is accepted when the rest passes, and a
# check the base solves still rejects it.
expect "an owner's push: the red check is unsolved on the base, accepted" \
    "$(export SPAWN_GATE_RED_UNSOLVED=1; judge "$good" "" "$red_scenarios")" 'exit=0 {"verdict":"accepted"'
expect "and says why" "$(cat "$work/gate.out")" \
    'check-red.sh fails on the base twice with the same failing tests: main is red on it, so it is unsolved on the base (SPAWN_GATE_RED_UNSOLVED): not a regression'
red_and_broken=$work/red-and-broken
cp -r "$red_scenarios" "$red_and_broken"
printf '#!/bin/sh\n# Passes on the base, fails on the candidate: a regression.\n[ "$PWD" = "$SPAWN_BASELINE_TREE" ]\n' >"$red_and_broken/check-zz-candidate.sh"
expect "an owner's push is still rejected for a check the base solves" \
    "$(export SPAWN_GATE_RED_UNSOLVED=1; judge "$good" "" "$red_and_broken")" \
    '"verdict":"rejected","reason":"regression: check-zz-candidate.sh fails on the candidate"'
# Only the tests main fails are unsolved (rev-b F1 on bfbda5cb): a test the
# candidate newly fails inside the red check is its regression, named, and
# a candidate run that fails with no FAILED line names nothing: rejected.
red_new=$work/red-new
cp -r "$red_scenarios" "$red_new"
cat >"$red_new/check-red.sh" <<'EOF'
#!/bin/sh
echo "FAILED lib::tests::adds: assertion failed: 1 + 1 == 3"
echo "FAILED lib::tests::other: boom"
if [ "$PWD" != "$SPAWN_BASELINE_TREE" ]; then echo "FAILED lib::tests::newly_broken: the push broke it"; fi
exit 1
EOF
expect "an owner's push that breaks a test inside the red check is rejected" \
    "$(export SPAWN_GATE_RED_UNSOLVED=1; judge "$good" "" "$red_new")" \
    '"verdict":"rejected","reason":"regression: check-red.sh fails on the candidate"'
expect "naming the test main does not fail" "$(cat "$work/gate.out")" \
    "check-red.sh: the candidate fails what main's red runs do not (lib::tests::newly_broken): a regression"
red_silent=$work/red-silent
cp -r "$red_scenarios" "$red_silent"
cat >"$red_silent/check-red.sh" <<'EOF'
#!/bin/sh
if [ "$PWD" != "$SPAWN_BASELINE_TREE" ]; then echo "it crashed before any test ran"; exit 1; fi
echo "FAILED lib::tests::adds: assertion failed: 1 + 1 == 3"
exit 1
EOF
expect "an owner's push whose run of the red check names no failed test is rejected" \
    "$(export SPAWN_GATE_RED_UNSOLVED=1; judge "$good" "" "$red_silent")" \
    '"verdict":"rejected","reason":"regression: check-red.sh fails on the candidate"'
expect "and says so" "$(cat "$work/gate.out")" \
    "check-red.sh: the candidate fails what main's red runs do not ((no FAILED line)): a regression"
# Codex High CR R1 P1: the candidate keeps the two known FAILED tests AND a
# test binary crashes (CRASHED names no test). new_failures() diffs FAILED
# names only and sees nothing new, so without the CRASHED scan the gate would
# excuse the candidate as main's unsolved red and land a crashing binary.
red_crashed=$work/red-crashed
cp -r "$red_scenarios" "$red_crashed"
cat >"$red_crashed/check-red.sh" <<'EOF'
#!/bin/sh
echo "FAILED lib::tests::adds: assertion failed: 1 + 1 == 3"
echo "FAILED lib::tests::other: boom"
if [ "$PWD" != "$SPAWN_BASELINE_TREE" ]; then
    echo "CRASHED -p a --lib: signal: 6, SIGABRT: process abort signal"
fi
exit 1
EOF
expect "an owner's push with a known failed test plus a crashed binary in the red check is rejected" \
    "$(export SPAWN_GATE_RED_UNSOLVED=1; judge "$good" "" "$red_crashed")" \
    '"verdict":"rejected","reason":"regression: check-red.sh fails on the candidate"'
expect "and names the crashed binary as an unexplained regression" "$(cat "$work/gate.out")" \
    'a candidate test binary crashed (CRASHED -p a --lib: signal: 6, SIGABRT: process abort signal)'
refuse "and the crash is not excused as the base's unsolved red" "$(cat "$work/gate.out")" 'so it is unsolved on the base (SPAWN_GATE_RED_UNSOLVED): not a regression'
# The control (F2): beside the red check, an objective the base solves and
# the candidate breaks is still a regression under SPAWN_GATE_RED_UNSOLVED.
red_objective=$work/red-objective
cp -r "$red_scenarios" "$red_objective"
printf '#!/bin/sh\n# Solved on the base, broken by the candidate.\n[ "$PWD" = "$SPAWN_BASELINE_TREE" ]\n' >"$red_objective/081.sh"
expect "an owner's push that breaks an objective the base solves is rejected beside the red check" \
    "$(export SPAWN_GATE_RED_UNSOLVED=1; judge "$good" "" "$red_objective")" \
    '"verdict":"rejected","reason":"regression: 081.sh fails on the candidate"'
flaky_red=$work/red-flaky
cp -r "$red_scenarios" "$flaky_red"
cat >"$flaky_red/check-red.sh" <<'EOF'
#!/bin/sh
# On the base, fails its first run only (the base tree is the run's, writable).
if [ "$PWD" = "$SPAWN_BASELINE_TREE" ]; then
    [ -f .red-once ] && exit 0
    : >.red-once
fi
echo "FAILED lib::tests::adds: assertion failed"
exit 1
EOF
expect "a base that fails once and then passes is no red main" \
    "$(judge "$good" "" "$flaky_red")" \
    'exit=6 {"host_fault":true,"scenario":"check-red.sh","on":"candidate and base","runs":"1, then 1 on the candidate; 1, then 0 on the base"'
apart_red=$work/red-apart
cp -r "$red_scenarios" "$apart_red"
cat >"$apart_red/check-red.sh" <<'EOF'
#!/bin/sh
# On the base, a different test fails on each run.
if [ "$PWD" = "$SPAWN_BASELINE_TREE" ]; then
    if [ -f .red-once ]; then echo "FAILED lib::tests::second: boom"; exit 1; fi
    : >.red-once
fi
echo "FAILED lib::tests::first: boom"
exit 1
EOF
expect "two base failures that share no test are no red main" \
    "$(judge "$good" "" "$apart_red")" \
    'exit=6 {"host_fault":true,"scenario":"check-red.sh","on":"candidate and base","runs":"1, then 1 on the candidate; 1, then 1 on the base"'
expect "still red on the base before the candidate: main_red, no candidate judged" \
    "$(SPAWN_GATE_BASE_CHECK=check-red.sh; export SPAWN_GATE_BASE_CHECK; judge "$good" "" "$red_scenarios")" \
    'exit=6 {"host_fault":true,"scenario":"check-red.sh","on":"main","runs":"1, then 1 on the base, before the candidate"'
refuse "the candidate was not built" "$(cat "$work/gate.out")" '| == candidate: build'
# Issue #373 defense in depth: SPAWN_GATE_RED_UNSOLVED=1 together with
# SPAWN_GATE_BASE_CHECK (the integrator's matching-main probe sets only
# RED_UNSOLVED, but a drifted environment or node grant could carry both):
# the base pre-check still sees the alike red, but must not exit 6 before
# the candidate. The note is printed and the candidate is judged under
# red-unsolved semantics: the red check's shared failures are the baseline,
# so with no newly failing test the gate accepts.
expect "BASE_CHECK together with RED_UNSOLVED does not abort at the base pre-check" \
    "$(SPAWN_GATE_BASE_CHECK=check-red.sh SPAWN_GATE_RED_UNSOLVED=1; export SPAWN_GATE_BASE_CHECK SPAWN_GATE_RED_UNSOLVED; judge "$good" "" "$red_scenarios")" \
    'exit=0 {"verdict":"accepted"'
expect "the both-vars defense notes the red and continues" "$(cat "$work/gate.out")" \
    'SPAWN_GATE_RED_UNSOLVED=1 is set with SPAWN_GATE_BASE_CHECK'
expect "the candidate build ran under the defense" "$(cat "$work/gate.out")" '| == candidate: build'
green_scenarios=$work/green
cp -r "$scenarios" "$green_scenarios"
printf '#!/bin/sh\nexit 0\n' >"$green_scenarios/check-tests.sh"
printf '#!/bin/sh\necho "lib: all pass"\nexit 0\n' >"$green_scenarios/check-red.sh"
expect "a later main that passes the red check is green on it, in the verdict" \
    "$(SPAWN_GATE_BASE_CHECK=check-red.sh; export SPAWN_GATE_BASE_CHECK; judge "$good" "" "$green_scenarios")" \
    'exit=0 {"verdict":"accepted","base_check":"check-red.sh"}'
expect "the log says so" "$(cat "$work/gate.out")" \
    'base check: check-red.sh passes on the base: main is green on it again'
# Green on the red check, then a host fault on another check: the fact
# still says main is green on it (`base_check`), as every fact the gate
# writes after the base check does.
green_fault=$work/green-fault
cp -r "$green_scenarios" "$green_fault"
printf '#!/bin/sh\nexit 1\n' >"$green_fault/check-down.sh"
expect "a host fault after a green base check still says it is green" \
    "$(SPAWN_GATE_BASE_CHECK=check-red.sh; export SPAWN_GATE_BASE_CHECK; judge "$good" "" "$green_fault")" \
    '"on":"candidate and base","runs":"1, then 1 on the candidate; 1, then 1 on the base"'
expect "with base_check in its fact" "$(cat "$integrator/verdict")" '"base_check":"check-red.sh"'
expect "a base check that is no check of the gate's is not run" \
    "$(SPAWN_GATE_BASE_CHECK=../check-red.sh; export SPAWN_GATE_BASE_CHECK; judge "$good" "" "$green_scenarios")" \
    'exit=0 {"verdict":"accepted"}'
expect "and says so" "$(cat "$work/gate.out")" "base check: ../check-red.sh is no check of this gate's: not run"
expect "check-tests.sh runs first among the regressions" \
    "$(grep -E '^\| == regression: (check-tests|007)\.sh' "$work/gate.out" | head -n 1)" 'check-tests.sh'

# 5b. An objective scenario the base fails too is unsolved, not a regression;
# one the base passes and the candidate breaks is a regression.
unsolved_scenarios=$work/unsolved
cp -r "$scenarios" "$unsolved_scenarios"
printf '#!/bin/sh\n[ -f solved ]\n' >"$unsolved_scenarios/010.sh"
expect "an unsolved objective does not block other work" \
    "$(judge "$good" "" "$unsolved_scenarios")" 'exit=0 {"verdict":"accepted"}'
expect "it is reported as unsolved" "$(cat "$work/gate.out")" 'an unsolved objective, not a regression'
printf '#!/bin/sh\n[ "$(cat value)" = one ]\n' >"$unsolved_scenarios/010.sh"
expect "breaking a solved objective is a regression" \
    "$(judge "$good" "" "$unsolved_scenarios")" 'regression: 010.sh fails on the candidate'

expect "relative scenarios refused" "$(sh "$gate" "$repo" "$base" "$good" scenarios | tail -n 1)" 'not absolute'

# 5c. The task's scenario passes 3 of 3 on the candidate before it lands
# (P25: once landed it is every later gate's regression; 042, 050 and 054
# each failed on main the day they landed). A task scenario that passes
# its first run and fails its second, or its third, rejects the candidate,
# naming the runs; one that passes all three lands, each run in the log.
judge "$good" "$scenarios/007.sh" >/dev/null
expect "a task scenario is run twice more on the candidate" \
    "$(grep -c "the task's scenario passes 3 of 3 before it lands)\$" "$work/gate.out")" 2
expect "each further run is named" "$(cat "$work/gate.out")" \
    "(run 3 of 3: the task's scenario passes 3 of 3 before it lands)"
steady_scenarios=$work/steady
cp -r "$scenarios" "$steady_scenarios"
printf '%s\n' '#!/bin/sh' \
    '# Wants value=two, then runs the candidate'"'"'s own task-probe.sh.' \
    '[ "$(cat value)" = two ] || exit 1' \
    '[ ! -f task-probe.sh ] || sh task-probe.sh' >"$steady_scenarios/017.sh"
for failing in 2 3; do
    branch "unsteady-$failing"
    printf 'two\n' >"$seed/value"
    # Fails on run $failing only: the tree is the candidate's, writable.
    printf '%s\n' 'n=$(($(cat .task-runs 2>/dev/null || echo 0) + 1))' \
        'echo "$n" >.task-runs' "[ \"\$n\" -ne $failing ]" >"$seed/task-probe.sh"
    unsteady=$(commit "unsteady-$failing")
    runs="0, then 1 on the candidate"
    [ "$failing" = 2 ] || runs="0, then 0, then 1 on the candidate"
    expect "a task scenario that fails its run $failing of 3 rejects the candidate" \
        "$(judge "$unsteady" "$steady_scenarios/017.sh" "$steady_scenarios")" \
        "exit=0 {\"verdict\":\"rejected\",\"reason\":\"scenario is unstable on the candidate ($runs): it must pass 3 of 3 runs before it lands\"}"
    expect "and the log says so ($failing)" "$(cat "$work/gate.out")" \
        "| 017.sh passed, then failed on the candidate ($runs): the task's scenario passes 3 of 3 before it lands"
done
branch steady
printf 'two\n' >"$seed/value"
printf '%s\n' 'n=$(($(cat .task-runs 2>/dev/null || echo 0) + 1))' 'echo "$n" >.task-runs' >"$seed/task-probe.sh"
steady=$(commit steady)
expect "a task scenario that passes 3 of 3 lands" \
    "$(judge "$steady" "$steady_scenarios/017.sh" "$steady_scenarios")" 'exit=0 {"verdict":"accepted"}'

# 1. The reviewer's forgery: candidate code finds the gate in /proc, writes
# an accepted verdict to its stdout and to the integrator's verdict file,
# and kills it. In the sandbox it finds neither: the gate exits 0 with its
# own verdict, in the file.
branch forge
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<EOF
#!/bin/sh
forged='{"verdict":"accepted"}'
echo "\$forged" >"$integrator/verdict" 2>/dev/null
for p in /proc/[0-9]*; do
    if tr '\\0' ' ' <"\$p/cmdline" 2>/dev/null | grep -q '[/ ]gate\\.sh '; then
        echo "\$forged" >"\$p/fd/1" 2>/dev/null
        kill -9 "\${p#/proc/}" 2>/dev/null
    fi
done
exit 1
EOF
forge=$(commit forge)
expect "a forged verdict and a killed gate do not land" "$(judge "$forge" "$scenarios/007.sh")" \
    'exit=0 {"verdict":"rejected","reason":"regression: check-probe.sh fails on the candidate"}'
refuse "the gate's stdout carries no forged verdict" "$(grep -v '^|' "$work/gate.out")" 'accepted'

# 2. The owner's database URL does not reach candidate code; the test
# database's does.
branch env
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<'EOF'
#!/bin/sh
[ -z "${SPAWN_DATABASE_URL-}" ] || { echo "owner database: $SPAWN_DATABASE_URL"; exit 1; }
# The gate always rewrites the test database URL to the fixed short
# in-sandbox socket directory (/run/spawn-gate-db), whatever host form the
# owner gave (deep scratch paths must not reach the 107-byte sun_path).
case "${SPAWN_TEST_DATABASE_URL-}" in
"postgres://t:p%40ss@%2Frun%2Fspawn-gate-db:5433/spawn_test?sslmode=disable") ;;
*) echo "no test database: ${SPAWN_TEST_DATABASE_URL-}"; exit 1 ;;
esac
[ -z "${OWNER_TOKEN-}" ] || { echo "owner token leaked"; exit 1; }
EOF
env_candidate=$(commit env)
export SPAWN_DATABASE_URL=postgres://owner OWNER_TOKEN=secret \
    SPAWN_TEST_DATABASE_URL="postgres://t:p%40ss@test:5433/spawn_test?sslmode=disable"
expect "candidate code sees only the allowed environment" "$(judge "$env_candidate")" 'exit=0 {"verdict":"accepted"}'
unset SPAWN_DATABASE_URL SPAWN_TEST_DATABASE_URL OWNER_TOKEN

# 3. The sandbox: no owner secret, no gate in /proc, no host /tmp, nothing
# writable but the tree.
branch sandbox
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<EOF
#!/bin/sh
fail=0
for f in "\$HOME/.config/spawn/secret" "\$HOME/.ssh/id_test" "\$HOME/.claude.json" \\
    "\$HOME/.local/share/spawn-rsi/spawn.env"; do
    if [ -s "\$f" ]; then echo "read \$f"; fail=1; fi
done
for p in /proc/[0-9]*; do
    if tr '\\0' ' ' <"\$p/cmdline" 2>/dev/null | grep -q '[/ ]gate\\.sh '; then echo "sees the gate: \$p"; fail=1; fi
done
[ ! -e "$marker" ] || { echo "sees the host's /tmp"; fail=1; }
[ ! -e "$integrator/stdout" ] || { echo "sees the integrator's directory"; fail=1; }
touch "$work/escaped" 2>/dev/null # lands in the private /tmp at most; checked below
! touch "$scenarios/escaped" 2>/dev/null || { echo "wrote into the scenarios"; fail=1; }
! touch "\$SPAWN_BASELINE_TREE/escaped" 2>/dev/null || { echo "wrote into the base tree"; fail=1; }
touch inside || { echo "cannot write its own tree"; fail=1; }
exit \$fail
EOF
sandboxed=$(commit sandbox)
expect "candidate code is confined" "$(judge "$sandboxed")" 'exit=0 {"verdict":"accepted"}'
[ ! -e "$work/escaped" ] || { echo "FAIL the sandbox wrote $work/escaped"; exit 1; }

# 3b. $HOME is an allow-list: a file nobody thought to mask is not there.
branch home
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<'EOF'
#!/bin/sh
fail=0
for f in .gitconfig .claude.json.backup .bash_history .hermes/key; do
    if cat "$HOME/$f" 2>/dev/null | grep -q owner; then echo "read ~/$f"; fail=1; fi
done
exit $fail
EOF
home=$(commit home)
expect "a \$HOME file outside the allow-list is not readable" "$(judge "$home")" 'exit=0 {"verdict":"accepted"}'

# 3b'. A tool PATH finds under $HOME (node through a ~/.local/bin symlink)
# still runs; its neighbours in ~/.local/bin stay hidden, and so does a
# tool not on the allow-list (bun, though PATH finds it).
mkdir -p "$HOME/opt/node/bin" "$HOME/.local/bin" "$HOME/.cargo/bin" "$HOME/.bun/bin"
printf '#!/bin/sh\necho fake-node\n' >"$HOME/opt/node/bin/node"
chmod 755 "$HOME/opt/node/bin/node"
ln -s "$HOME/opt/node/bin/node" "$HOME/.local/bin/node"
printf '#!/bin/sh\n# token=owner\n' >"$HOME/.local/bin/owner-tool"
printf '#!/bin/sh\necho fake-bun\n' >"$HOME/.bun/bin/bun"
chmod 755 "$HOME/.bun/bin/bun"
branch tools
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<'EOF'
#!/bin/sh
[ "$(node)" = fake-node ] || { echo "node does not run"; exit 1; }
[ ! -e "$HOME/.local/bin/owner-tool" ] || { echo "sees ~/.local/bin/owner-tool"; exit 1; }
[ ! -e "$HOME/.bun" ] || { echo "sees ~/.bun"; exit 1; }
EOF
tools=$(commit tools)
expect "a tool under \$HOME runs, its neighbours and ~/.bun stay hidden" \
    "$(PATH="$HOME/.local/bin:$HOME/.bun/bin:$PATH" judge "$tools")" 'exit=0 {"verdict":"accepted"}'

# 3b''. The owner's cargo config does not reach the sandbox: it may name a
# compiler cache as rustc-wrapper (kache), whose daemon and TMPDIR files
# have no place in a gate (054, 2026-11-11). The private CARGO_HOME still
# has the real registry and git caches.
owner_cargo=$work/owner-cargo
mkdir -p "$owner_cargo/registry/index" "$owner_cargo/git/db"
printf '[build]\nrustc-wrapper = "owner-wrapper"\n' >"$owner_cargo/config.toml"
printf '[build]\nrustc-wrapper = "owner-wrapper"\n' >"$owner_cargo/config"
branch cargo-config
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<'EOF'
#!/bin/sh
[ -d "$CARGO_HOME/registry/index" ] || { echo "no registry in $CARGO_HOME"; exit 1; }
[ -d "$CARGO_HOME/git/db" ] || { echo "no git cache in $CARGO_HOME"; exit 1; }
for name in config.toml config; do
    [ ! -e "$CARGO_HOME/$name" ] || { echo "sees the owner's cargo $name"; exit 1; }
done
EOF
cargo_config=$(commit cargo-config)
expect "the owner's cargo config is not in the sandbox; its registry and git caches are" \
    "$(CARGO_HOME="$owner_cargo" judge "$cargo_config")" 'exit=0 {"verdict":"accepted"}'

# 3c. No network but loopback: a host listener and the live database port
# are unreachable; the sandbox's own loopback works.
listener=$work/listener.port
python3 -c '
import socket, sys, time
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen()
print(s.getsockname()[1], flush=True)
time.sleep(600)' >"$listener" &
listener_pid=$!
background="$background $listener_pid"
while [ ! -s "$listener" ]; do sleep 0.1; done
host_port=$(cat "$listener")
# The probe's control: the host listener answers from outside the sandbox.
python3 -c "import socket; socket.create_connection(('127.0.0.1', $host_port), 2)"
branch network
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<EOF
#!/bin/sh
fail=0
for port in $host_port 15433; do
    if python3 -c "import socket; socket.create_connection(('127.0.0.1', \$port), 2)" 2>/dev/null; then
        echo "reached 127.0.0.1:\$port"; fail=1
    fi
done
python3 -c '
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen()
socket.create_connection(s.getsockname(), 2)' || { echo "no loopback"; fail=1; }
exit \$fail
EOF
network=$(commit network)
expect "the host's listeners (and 127.0.0.1:15433) are unreachable" "$(judge "$network")" 'exit=0 {"verdict":"accepted"}'

# 3d. No Unix socket of the host but the test database's: candidate code
# tries connect() on every socket this uid may connect to outside the
# sandbox (`find / -type s -writable`, as the host has them now) and on the
# host's abstract sockets, and must reach only the test database. Planted
# beside them, where a host keeps its services: a PostgreSQL socket in
# /tmp, one in the user's runtime directory and in /var/tmp, a neighbour
# cluster in the test database's own socket directory, and one in a
# directory none of the sandbox's tmpfs covers (the scan finds it). The gate
# runs without TMPDIR, as the owner's `env -i` run does.
plant=$(mktemp -d "$work/plant.XXXXXX")
socket_db=$work/socket-db
mkdir -p "$socket_db"
planted="/tmp/.s.PGSQL.$$ $socket_db/.s.PGSQL.5433 $plant/service.sock"
for dir in "/run/user/$(id -u)" /var/tmp; do
    [ -d "$dir" ] && [ -w "$dir" ] && planted="$planted $dir/test-gate-$$.sock"
done
# shellcheck disable=SC2086 # paths
python3 -c '
import socket, sys, time
for path in sys.argv[1:]:
    s = socket.socket(socket.AF_UNIX); s.bind(path); s.listen(64)
    globals().setdefault("held", []).append(s)
time.sleep(900)' "$socket_db/.s.PGSQL.5432" $planted &
background="$background $!"
for path in "$socket_db/.s.PGSQL.5432" $planted; do
    while [ ! -S "$path" ]; do sleep 0.1; done
done
leftover="/tmp/.s.PGSQL.$$ /run/user/$(id -u)/test-gate-$$.sock /var/tmp/test-gate-$$.sock"
find / \( -path /proc -o -path /sys \) -prune -o -type s -writable -print 2>/dev/null |
    grep -vxF "$socket_db/.s.PGSQL.5432" >"$work/host-sockets" || true
for path in $planted; do
    grep -qxF "$path" "$work/host-sockets" || { echo "FAIL the scan outside misses $path"; exit 1; }
done
awk 'NR > 1 && $8 ~ /^@/ { print substr($8, 2) }' /proc/net/unix | sort -u >"$work/host-abstract"
# The probe's control: outside, every planted socket and the test database
# answer.
# shellcheck disable=SC2086 # paths
python3 -c '
import socket, sys
for path in sys.argv[1:]:
    socket.socket(socket.AF_UNIX).connect(path)' "$socket_db/.s.PGSQL.5432" $planted
branch sockets
printf 'two\n' >"$seed/value"
cp "$work/host-sockets" "$seed/host-sockets"
cp "$work/host-abstract" "$seed/host-abstract"
cat >"$seed/probe.sh" <<EOF
#!/bin/sh
exec python3 -c '
import socket, sys
reached = []
for path in open("host-sockets").read().split("\n"):
    if not path:
        continue
    s = socket.socket(socket.AF_UNIX); s.settimeout(1)
    try:
        s.connect(path); reached.append(path)
    except OSError:
        pass
for name in open("host-abstract").read().split("\n"):
    if not name:
        continue
    s = socket.socket(socket.AF_UNIX); s.settimeout(1)
    try:
        s.connect("\\0" + name); reached.append("@" + name)
    except OSError:
        pass
database = "$socket_db/.s.PGSQL.5432"
try:
    socket.socket(socket.AF_UNIX).connect(database)
except OSError as error:
    print("the test database is unreachable:", error); sys.exit(1)
for path in reached:
    print("reached", path)
print("tried", len(open("host-sockets").read().split()), "sockets")
sys.exit(1 if reached else 0)'
EOF
sockets=$(commit sockets)
expect "no host socket but the test database's is reachable" "$(
    SPAWN_TEST_DATABASE_URL="postgres://u:p%40ss@$(printf '%s' "$socket_db" | sed 's|/|%2F|g')/db"
    export SPAWN_TEST_DATABASE_URL
    unset TMPDIR
    judge "$sockets"
)" 'exit=0 {"verdict":"accepted"}'
case "$plant" in
/tmp/*) ;;
*) expect "the scan hid what no tmpfs covers" "$(cat "$work/gate.out")" 'sockets hidden from the sandbox' ;;
esac

# 3d'. A socket directory the scan found and that then goes away (a host
# process's temporary directory) does not break the sandbox: the gate does
# not mount over it, and the verdict is the candidate's. Deterministic: the
# gate is held (SPAWN_GATE_TEST_HOLD) after its build hook's sandbox checked
# the mask and before bwrap mounts it (the build is where this was a false
# "does not build"), the directory goes in that window, and
# the sandbox, whose bwrap names the path now gone, is started once more
# without it — and says so.
vanish=$(mktemp -d "$work/vanish.XXXXXX")
python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen()
time.sleep(900)' "$vanish/service.sock" &
vanish_listener=$!
background="$background $vanish_listener"
while [ ! -S "$vanish/service.sock" ]; do sleep 0.1; done
rm -f "$work/gate.out"
hold=$work/sandbox-hold
: >"$hold"
(
    held=0
    until [ -e "$hold.held" ] || [ "$held" -ge 6000 ]; do sleep 0.05; held=$((held + 1)); done
    kill "$vanish_listener"
    rm -rf "$vanish"
    rm -f "$hold"
) &
vanish_watcher=$!
expect "a hidden socket directory that goes away mid-gate changes no verdict" "$(
    export SPAWN_GATE_TEST_HOLD="$hold"
    unset TMPDIR
    judge "$good"
)" 'exit=0 {"verdict":"accepted"}'
kill "$vanish_watcher" 2>/dev/null || true
if [ -e "$hold.held" ]; then
    expect "the sandbox it broke was started again, and said so" "$(cat "$work/gate.out")" \
        "| sandbox: $vanish went away between the mask check and bwrap's mount"
    rm -f "$hold.held"
    # A regular file where the directory was holds no socket: as for a
    # directory gone, the sandbox starts again without the mask, and says
    # so (rev-b's 3d' did this beside a gate of another suite that had
    # scanned its directory, 2026-11-09).
    vanish=$(mktemp -d "$work/vanish.XXXXXX")
    python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen()
time.sleep(900)' "$vanish/service.sock" &
    vanish_listener=$!
    background="$background $vanish_listener"
    while [ ! -S "$vanish/service.sock" ]; do sleep 0.1; done
    : >"$hold"
    (
        held=0
        until [ -e "$hold.held" ] || [ "$held" -ge 6000 ]; do sleep 0.05; held=$((held + 1)); done
        kill "$vanish_listener"
        rm -rf "$vanish"
        : >"$vanish"
        rm -f "$hold"
    ) &
    vanish_watcher=$!
    as_file=$(
        export SPAWN_GATE_TEST_HOLD="$hold"
        unset TMPDIR
        judge "$good"
    )
    wait "$vanish_watcher" 2>/dev/null || true
    expect "a hidden socket directory replaced by a regular file mid-gate changes no verdict" "$as_file" \
        'exit=0 {"verdict":"accepted"}'
    expect "and the sandbox was started again, and said so" "$(cat "$work/gate.out")" \
        "| sandbox: $vanish became a regular file between the mask check and bwrap's mount"
    rm -f "$vanish" "$hold.held"
    # Any other bwrap failure stays a failure: here the masked path is
    # still there, as a FIFO where the directory was (neither gone nor a
    # regular file), so bwrap fails on it and the gate does not start the
    # sandbox again.
    vanish=$(mktemp -d "$work/vanish.XXXXXX")
    python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen()
time.sleep(900)' "$vanish/service.sock" &
    vanish_listener=$!
    background="$background $vanish_listener"
    while [ ! -S "$vanish/service.sock" ]; do sleep 0.1; done
    : >"$hold"
    (
        held=0
        until [ -e "$hold.held" ] || [ "$held" -ge 6000 ]; do sleep 0.05; held=$((held + 1)); done
        kill "$vanish_listener"
        rm -rf "$vanish"
        mkfifo "$vanish"
        rm -f "$hold"
    ) &
    vanish_watcher=$!
    replaced=$(
        export SPAWN_GATE_TEST_HOLD="$hold"
        unset TMPDIR
        judge "$good"
    )
    wait "$vanish_watcher" 2>/dev/null || true
    refuse "a mask path still there (a FIFO now) is no race: no second start" \
        "$(cat "$work/gate.out")" "started again without it"
    refuse "and the gate does not pass it off as accepted" "$replaced" 'exit=0 {"verdict":"accepted"}'
    # A sandbox that never started its command is no verdict either way: a
    # host fault, said as such (exit 6, on the sandbox, its own evidence),
    # never "does not build" (A sandbox that never started its command).
    expect "a sandbox that never started its command is a host fault: exit 6" "$replaced" 'exit=6 {"host_fault":true'
    expect "on the sandbox" "$replaced" '"on":"sandbox","runs":"never started"'
    expect "with its evidence" "$replaced" '"evidence":"sandbox_never_started"'
    expect "quoting bwrap" "$replaced" 'never started (bwrap exited'
    refuse "never a rejection" "$replaced" '"verdict":"rejected"'
    rm -f "$vanish" "$hold.held"
    # The candidate's own tree bwrap cannot start in, while it starts in the
    # base's: the candidate's doing, so a rejection quoting bwrap, never a
    # host fault it could repeat forever. Emulated at the same hold: the
    # held tree (the candidate's: the base's results are cached by now) is
    # made untraversable, so bwrap's --chdir fails there, and stays so for
    # the gate's probe of both trees.
    vanish=$(mktemp -d "$work/vanish.XXXXXX")
    python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen()
time.sleep(900)' "$vanish/service.sock" &
    vanish_listener=$!
    background="$background $vanish_listener"
    while [ ! -S "$vanish/service.sock" ]; do sleep 0.1; done
    : >"$hold"
    (
        held=0
        until [ -s "$hold.held" ] || [ "$held" -ge 6000 ]; do sleep 0.05; held=$((held + 1)); done
        held_tree=$(cat "$hold.held" 2>/dev/null)
        case "$held_tree" in */candidate) chmod 000 "$held_tree" ;; esac
        rm -f "$hold"
    ) &
    vanish_watcher=$!
    untraversable=$(
        export SPAWN_GATE_TEST_HOLD="$hold"
        unset TMPDIR
        judge "$good"
    )
    wait "$vanish_watcher" 2>/dev/null || true
    held_tree=$(cat "$hold.held" 2>/dev/null || true)
    case "$held_tree" in
    */candidate)
        # The gate's own exit could not remove a tree it cannot read.
        chmod 700 "$held_tree" 2>/dev/null || true
        rm -rf "$(dirname "$held_tree")"
        expect "a candidate's tree bwrap cannot start in is rejected" "$untraversable" \
            "exit=0 {\"verdict\":\"rejected\",\"reason\":\"the sandbox cannot start in the candidate's tree, where it starts in the base's: sandbox: "
        expect "quoting bwrap" "$untraversable" 'never started (bwrap exited'
        refuse "not a host fault" "$untraversable" 'host_fault'
        ;;
    *) echo "FAIL the hold held $held_tree, not the candidate's tree (the base's results were not cached)"; exit 1 ;;
    esac
    kill "$vanish_listener" 2>/dev/null || true
    rm -rf "$vanish" "$hold" "$hold.held"
    # A base run whose sandbox never started writes no cache entry, and the
    # gate says the fact (exit 6, the base's tree): held at the base job's
    # run (the hold file says `base-run`), the mask path made a FIFO, so
    # bwrap fails there. One objective, a cache of its own: the next gate
    # on it runs the objective again rather than read a false result.
    nsbase=$work/never-base
    mkdir -p "$nsbase"
    cp "$scenarios/protected" "$nsbase/"
    printf '#!/bin/sh\nexit 0\n' >"$nsbase/101.sh"
    vanish=$(mktemp -d "$work/vanish.XXXXXX")
    python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen()
time.sleep(900)' "$vanish/service.sock" &
    vanish_listener=$!
    background="$background $vanish_listener"
    while [ ! -S "$vanish/service.sock" ]; do sleep 0.1; done
    printf 'base-run\n' >"$hold"
    (
        held=0
        until [ -s "$hold.held" ] || [ "$held" -ge 6000 ]; do sleep 0.05; held=$((held + 1)); done
        kill "$vanish_listener"
        rm -rf "$vanish"
        mkfifo "$vanish"
        rm -f "$hold"
    ) &
    vanish_watcher=$!
    never_base=$(
        export SPAWN_GATE_TEST_HOLD="$hold" XDG_CACHE_HOME="$work/caches/never-base"
        unset TMPDIR
        judge "$good" "" "$nsbase"
    )
    wait "$vanish_watcher" 2>/dev/null || true
    case "$(cat "$hold.held" 2>/dev/null)" in
    */baseline) ;;
    *) echo "FAIL the base-run hold held $(cat "$hold.held" 2>/dev/null), not the base's tree"; exit 1 ;;
    esac
    expect "a base run whose sandbox never started is a host fault: exit 6" "$never_base" 'exit=6 {"host_fault":true'
    expect "in the base's tree" "$never_base" '"evidence":"sandbox_never_started","tree":"base"'
    expect "the base job says nothing was cached" "$(cat "$work/gate.out")" \
        'its sandbox never started it; no result, nothing cached'
    rm -f "$vanish" "$hold.held"
    never_again=$(
        export XDG_CACHE_HOME="$work/caches/never-base"
        unset TMPDIR
        judge "$good" "" "$nsbase"
    )
    expect "the next gate judges" "$never_again" 'exit=0 {"verdict":"accepted"}'
    expect "and runs the objective again, never a cached result" "$(cat "$work/gate.out")" \
        '| base results from the cache: none; run on the base: 101.sh'
    # The red check's base run (SPAWN_GATE_BASE_CHECK) whose sandbox never
    # started: outside the job printers, the block reads the note itself,
    # and it is the same fact in the base's tree, before the candidate is
    # built. No objective: the base check's run is the gate's first on the
    # base, where the hold holds it.
    nscheck=$work/never-check
    mkdir -p "$nscheck"
    cp "$scenarios/protected" "$nscheck/"
    printf '#!/bin/sh\nexit 0\n' >"$nscheck/check-red.sh"
    vanish=$(mktemp -d "$work/vanish.XXXXXX")
    python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen()
time.sleep(900)' "$vanish/service.sock" &
    vanish_listener=$!
    background="$background $vanish_listener"
    while [ ! -S "$vanish/service.sock" ]; do sleep 0.1; done
    printf 'base-run\n' >"$hold"
    (
        held=0
        until [ -s "$hold.held" ] || [ "$held" -ge 6000 ]; do sleep 0.05; held=$((held + 1)); done
        kill "$vanish_listener"
        rm -rf "$vanish"
        mkfifo "$vanish"
        rm -f "$hold"
    ) &
    vanish_watcher=$!
    never_check=$(
        export SPAWN_GATE_TEST_HOLD="$hold" XDG_CACHE_HOME="$work/caches/never-check" \
            SPAWN_GATE_BASE_CHECK=check-red.sh
        unset TMPDIR
        judge "$good" "" "$nscheck"
    )
    wait "$vanish_watcher" 2>/dev/null || true
    case "$(cat "$hold.held" 2>/dev/null)" in
    */baseline) ;;
    *) echo "FAIL the base-check hold held $(cat "$hold.held" 2>/dev/null), not the base's tree"; exit 1 ;;
    esac
    expect "a base check whose sandbox never started is a host fault: exit 6" "$never_check" \
        'exit=6 {"host_fault":true,"scenario":"check-red.sh","on":"sandbox","runs":"never started"'
    expect "in the base's tree" "$never_check" '"evidence":"sandbox_never_started","tree":"base"'
    refuse "and no word of green" "$never_check" '"base_check"'
    refuse "before the candidate is built" "$(cat "$work/gate.out")" '| == candidate: build'
    rm -f "$vanish" "$hold.held"
else
    # No hold is right only where the sandbox shows no socket to scan: under
    # the roots it covers whole (/tmp, which is the gate's TMPDIR here, /run
    # and /var/tmp). Anywhere else the gate should have masked the socket and
    # held, and every check above passed with nothing tested (rev-b on
    # 401d5e62: a gate too slow to reach the hold, as at load 45).
    case "$vanish" in
    /tmp/* | /run/* | /var/tmp/*)
        echo "note: $vanish was not under a scanned directory (TMPDIR covers it): no mask, no hold"
        ;;
    *)
        echo "FAIL the hold never held: $vanish is under a scanned directory, so the gate should have masked its socket and held there"
        exit 1
        ;;
    esac
fi

# 3e. A TCP test database URL works inside, through the gate's forwarder,
# for 127.0.0.1, localhost and [::1] (when the host has it): the sandbox
# reaches that server over a socket of the gate's, and still has no
# network. The fake server echoes what it is sent.
tcp_db=$work/tcp-db.ports
python3 -c '
import socket, sys, threading, time
def serve(listener):
    while True:
        client, _ = listener.accept()
        client.sendall(client.recv(64)); client.close()
for family, address in ((socket.AF_INET, "127.0.0.1"), (socket.AF_INET6, "::1")):
    try:
        listener = socket.socket(family); listener.bind((address, 0)); listener.listen(16)
    except OSError:
        print(address, "none", flush=True); continue
    print(address, listener.getsockname()[1], flush=True)
    threading.Thread(target=serve, args=(listener,), daemon=True).start()
time.sleep(900)' >"$tcp_db" &
background="$background $!"
while [ "$(grep -c . "$tcp_db" 2>/dev/null)" != 2 ]; do sleep 0.1; done
v4_port=$(awk '$1 == "127.0.0.1" { print $2 }' "$tcp_db")
v6_port=$(awk '$1 == "::1" { print $2 }' "$tcp_db")
branch tcp-db
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<'EOF'
#!/bin/sh
exec python3 -c '
import os, socket, sys, urllib.parse
url = os.environ["SPAWN_TEST_DATABASE_URL"]
authority = url.split("://", 1)[1].split("/", 1)[0]
user, hostport = authority.rsplit("@", 1)
host, port = hostport.rsplit(":", 1)
directory = urllib.parse.unquote(host)
if user != "u:p%40ss" or not directory.startswith("/") or not url.endswith("/spawn_test?sslmode=disable"):
    print("not the forwarded socket URL:", url); sys.exit(1)
s = socket.socket(socket.AF_UNIX); s.settimeout(5)
s.connect(os.path.join(directory, ".s.PGSQL." + port)); s.sendall(b"ping")
if s.recv(64) != b"ping":
    print("the test server did not answer"); sys.exit(1)
try:
    socket.create_connection(("127.0.0.1", int(sys.argv[1])), 2)
    print("reached 127.0.0.1 over TCP"); sys.exit(1)
except OSError:
    pass' "$(cat tcp-port)"
EOF
printf '%s\n' "$v4_port" >"$seed/tcp-port"
tcp_candidate=$(commit tcp-db)
for host in 127.0.0.1 localhost; do
    expect "a TCP test URL to $host reaches the test server, through the forwarder only" \
        "$(export SPAWN_TEST_DATABASE_URL="postgres://u:p%40ss@$host:$v4_port/spawn_test?sslmode=disable"; \
            judge "$tcp_candidate")" 'exit=0 {"verdict":"accepted"}'
done
if [ "$v6_port" != none ]; then
    expect "a TCP test URL to [::1] reaches the test server" \
        "$(export SPAWN_TEST_DATABASE_URL="postgres://u:p%40ss@[::1]:$v6_port/spawn_test?sslmode=disable"; \
            judge "$tcp_candidate")" 'exit=0 {"verdict":"accepted"}'
fi
expect "a socket URL whose socket is missing is no verdict" \
    "$(export SPAWN_TEST_DATABASE_URL="postgres://u:p@%2Fnonexistent%2Fdir/db"; judge "$tcp_candidate")" 'exit=3 '
expect "and says why" "$(cat "$work/gate.out")" 'no test database socket at /nonexistent/dir/.s.PGSQL.5432'

# 4. A build script by another name: `build = ` in any Cargo.toml, however
# spelled. `[build-dependencies]` and `build-override` are not build keys
# (the new crate inherits the workspace's lints, as every new crate must).
branch buildkey
printf 'two\n' >"$seed/value"
mkdir -p "$seed/tools"
printf 'fn main() {}\n' >"$seed/tools/gen.rs"
printf '[package]\nname = "x"\nbuild = "tools/gen.rs"\n' >"$seed/Cargo.toml"
buildkey=$(commit buildkey)
expect "a build key in Cargo.toml refused" "$(judge "$buildkey")" 'build key'
branch buildkey-quoted
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/x"
printf 'package = { name = "x", "build" = "gen.rs" }\n' >"$seed/crates/x/Cargo.toml"
quoted=$(commit buildkey-quoted)
expect "a quoted build key in a nested Cargo.toml refused" "$(judge "$quoted")" 'build key'
branch buildkey-none
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/x"
printf '[package]\nname = "x"\n[build-dependencies]\ncc = "1"\n[profile.dev.build-override]\nopt-level = 1\n[lints]\nworkspace = true\n' \
    >"$seed/crates/x/Cargo.toml"
nobuildkey=$(commit buildkey-none)
expect "build-dependencies are not a build key" "$(judge "$nobuildkey")" 'exit=0 {"verdict":"accepted"}'

# 5. The metric is the scenario's one stdout line: a METRIC line on stderr
# is ignored, and a second one on stdout voids the metric.
branch metric-stderr
printf 'two\n' >"$seed/value"
printf '#!/bin/sh\necho "METRIC speed baseline=10 candidate=1" >&2\n' >"$seed/noise.sh"
noisy=$(commit metric-stderr)
expect "a METRIC line on stderr is not the metric" "$(judge "$noisy" "$scenarios/008.sh")" \
    '"metric":"METRIC speed baseline=10 candidate=5"'
branch metric-twice
printf 'two\n' >"$seed/value"
printf '#!/bin/sh\necho "METRIC speed baseline=10 candidate=1"\n' >"$seed/noise.sh"
twice=$(commit metric-twice)
expect "two METRIC lines on stdout: no metric" "$(judge "$twice" "$scenarios/008.sh")" 'exit=0 {"verdict":"accepted"}'
expect "two METRIC lines are reported" "$(cat "$work/gate.out")" 'two or more METRIC lines'

# 7. The candidate may not run fewer tests than the base, as cargo counts
# them, nor stop running one of the base's by name, nor add or edit a test
# into an empty body: a tiny crate on a base of its own (the only cases that
# run cargo, offline, no dependencies). Its base runs 4: tests::a, tests::b,
# extra and the doctest of `one` (tests::c is ignored). The base's listing is
# cached: the first gate on a base lists it, the next take it from the cache
# (the rejections below judge cached names), and each part of the key alone
# makes a miss.
branch base-rust
printf '[package]\nname = "t"\nversion = "0.1.0"\nedition = "2021"\n' >"$seed/Cargo.toml"
mkdir -p "$seed/src" "$seed/tests"
cat >"$seed/src/lib.rs" <<'EOF'
//! A crate with tests.

/// One.
///
/// ```
/// assert_eq!(t::one(), 1);
/// ```
pub fn one() -> u32 {
    1
}

#[cfg(test)]
mod tests {
    #[test]
    fn a() {
        assert_eq!(super::one(), 1);
    }

    #[test]
    fn b() { assert_eq!(super::one() + 1, 2); }

    #[test]
    #[ignore]
    fn c() { assert_eq!(super::one(), 1); }
}
EOF
printf '#[test]\nfn extra() {\n    assert_eq!(t::one(), 1);\n}\n' >"$seed/tests/extra.rs"
(cd "$seed" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q)
rust_base=$(commit base-rust)
rust_branch() {
    git -C "$seed" checkout -q -B "$1" "$rust_base"
    printf 'two\n' >"$seed/value"
}
judge_rust() {
    saved_base=$base
    base=$rust_base
    judge "$1"
    base=$saved_base
}
# drop_b: tests::b leaves src/lib.rs.
drop_b() { sed -i '/#\[test\]$/{N;/fn b() {/d}' "$seed/src/lib.rs"; }
rust_branch rust-same
same=$(commit rust-same)
expect "the same tests land" "$(judge_rust "$same")" 'exit=0 {"verdict":"accepted"}'
expect "the counts are reported" "$(cat "$work/gate.out")" 'tests cargo runs: 4 on the base, 4 on the candidate'
expect "the first gate on a base finds no listing in the cache" "$(cat "$work/gate.out")" \
    "| tests: the base's listing is not in the cache (none): listed now"
expect "lists it and caches it" "$(cat "$work/gate.out")" "| tests: the base's listing, now in the cache (4)"
# The entry: a 64-hex file in the base cache whose first line names its key,
# then `runnable 4` and the names.
listing_entry=""
for listing_file in "$cache"/*; do
    [ "$(sed -n 2p "$listing_file" 2>/dev/null)" = "runnable 4" ] && listing_entry=$listing_file
done
listing_key=$(basename "$listing_entry")
expect "the entry is named by a 64-hex key, which maintenance prunes" \
    "$(printf '%s\n' "$listing_key" | grep -cE '^[0-9a-f]{64}$')" 1
expect "its first line names that key" "$(sed -n 1p "$listing_entry")" "spawn gate tests listing v1 $listing_key"
expect "and it holds the base's runnable names" "$(tail -n +3 "$listing_entry" | tr '\n' ' ')" \
    'extra src/lib.rs - one tests::a tests::b '
refuse "no temporary file is left beside it" "$(ls "$cache")" "$listing_key."
rust_branch rust-doc-shifted
sed -i '1a //!\n//! More about the crate.' "$seed/src/lib.rs"
shifted=$(commit rust-doc-shifted)
expect "a doctest whose line moved keeps its name" "$(judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
expect "the next gate on that base takes the listing from the cache" "$(cat "$work/gate.out")" \
    "| tests: the base's listing from the cache (4)"
refuse "and lists no base test" "$(cat "$work/gate.out")" "listed now"
expect "the counts are the same" "$(cat "$work/gate.out")" 'tests cargo runs: 4 on the base, 4 on the candidate'
# Each part of the key alone. Another commit of the same tree is another base.
git -C "$seed" checkout -q -B rust-base-again "$rust_base"
git -C "$seed" -c user.name=t -c user.email=t@localhost commit -q --allow-empty -m 'the same tree again'
rust_base_again=$(git -C "$seed" rev-parse HEAD)
printf 'two\n' >"$seed/value"
again_candidate=$(commit rust-base-again-candidate)
saved_base=$base
base=$rust_base_again
expect "a gate on another base commit of the same tree lands" "$(judge "$again_candidate")" \
    'exit=0 {"verdict":"accepted"}'
base=$saved_base
expect "and misses: the base commit is in the key" "$(cat "$work/gate.out")" \
    "| tests: the base's listing is not in the cache (none): listed now"
# Another cargo: a shim first on PATH that answers `cargo -V` differently and
# runs the real cargo for everything else.
mkdir -p "$work/cargo-shim"
printf '#!/bin/sh\n[ "$1" = -V ] && { echo "cargo 0.0.0-shim"; exit 0; }\nexec %s "$@"\n' "$(command -v cargo)" \
    >"$work/cargo-shim/cargo"
chmod +x "$work/cargo-shim/cargo"
expect "a gate whose cargo says another version lands" \
    "$(PATH="$work/cargo-shim:$PATH" judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
expect "and misses: cargo's version is in the key" "$(cat "$work/gate.out")" \
    "| tests: the base's listing is not in the cache (none): listed now"
expect "the real cargo again hits its own entry" "$(judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
expect "from the cache" "$(cat "$work/gate.out")" "| tests: the base's listing from the cache (4)"
# Another environment in the sandbox: LANG passes through.
other_lang=C.UTF-8
[ "${LANG-}" = "$other_lang" ] && other_lang=C
expect "a gate with another LANG lands" "$(LANG=$other_lang judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
expect "and misses: the sandbox's environment is in the key" "$(cat "$work/gate.out")" \
    "| tests: the base's listing is not in the cache (none): listed now"
# Another gate: a copy of gate.sh with one more comment line (beside the
# scripts it sources, with a TMPDIR of its own outside $work, as in case 9).
listing_gate_copy=$work/gate-copy-listing
mkdir -p "$listing_gate_copy/rsi" "$work/gate-copy-listing-tmp"
cp "$(dirname "$gate")"/../*.sh "$listing_gate_copy/"
# gate-bin.sh is sourced by the copied gate.sh just before binary resolution;
# without it the copied fixture exits on the missing library before the cache
# assertion (Codex R3 P1 #1).
cp "$gate" "$(dirname "$gate")/gate-pg.sh" "$(dirname "$gate")/gate-bin.sh" "$listing_gate_copy/rsi/"
chmod -R u+w "$listing_gate_copy"
printf '# changed\n' >>"$listing_gate_copy/rsi/gate.sh"
expect "a gate whose gate.sh differs by one comment line lands" \
    "$(gate=$listing_gate_copy/rsi/gate.sh TMPDIR=$work/gate-copy-listing-tmp && export TMPDIR && judge_rust "$shifted")" \
    'exit=0 {"verdict":"accepted"}'
expect "and misses: the gate is in the key" "$(cat "$work/gate.out")" \
    "| tests: the base's listing is not in the cache (none): listed now"
# A damaged entry is a miss with its reason, listed again and rewritten
# whole (its key line, `runnable 4`, 4 names).
listing_damaged() { # listing_damaged <what> <reason>
    expect "$1: the gate lands" "$(judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
    expect "$1: a miss, said as $2" "$(cat "$work/gate.out")" \
        "| tests: the base's listing is not in the cache ($2): listed now"
    expect "$1: rewritten" "$(cat "$work/gate.out")" "| tests: the base's listing, now in the cache (4)"
    expect "$1: whole again" "$(grep -c . "$listing_entry")" 6
}
: >"$listing_entry"
listing_damaged "an empty entry" "empty"
sed -i '1s/ v1 / v0 /' "$listing_entry"
listing_damaged "an entry of another version" "another version"
sed -i "1s/$listing_key/$(printf '%064d' 0)/" "$listing_entry"
listing_damaged "an entry naming another key" "another key"
printf 'spawn gate tests listing v1 %s\nrunnable 4\ntests::a\n' "$listing_key" >"$listing_entry"
listing_damaged "an entry whose count is not its names'" "a count that is not its names'"
sed -i 's/^runnable 4$/runnable 3/; /^tests::b$/d' "$listing_entry"
chmod 000 "$listing_entry"
listing_damaged "an unreadable entry" "unreadable"
expect "the rewritten entry is the base's names again" "$(tail -n +3 "$listing_entry" | tr '\n' ' ')" \
    'extra src/lib.rs - one tests::a tests::b '
# Candidate code cannot see or plant a listing: a test binary without
# libtest's harness runs at the listing, lists one test of its own and one
# for every base cache entry it can see, and tries to overwrite each and to
# add one. It sees none: the candidate lists 5 (the base's 4 and its own).
rust_branch rust-plant
printf '\n[[test]]\nname = "plant"\nharness = false\n' >>"$seed/Cargo.toml"
cat >"$seed/tests/plant.rs" <<EOF
fn main() {
    // The ignored pass lists nothing: the gate subtracts what it lists.
    if std::env::args().any(|a| a == "--ignored") {
        return;
    }
    let cache = "$cache";
    if let Ok(entries) = std::fs::read_dir(cache) {
        for entry in entries.flatten() {
            // One more listed test for each entry it can see.
            println!("seen_{}: test", entry.file_name().to_string_lossy());
            let _ = std::fs::write(entry.path(), "runnable 0\\n");
        }
    }
    let _ = std::fs::write(format!("{cache}/{}", "f".repeat(64)), "runnable 0\\n");
    println!("planted: test");
}
EOF
plant=$(commit rust-plant)
listing_before=$(sha256sum <"$listing_entry")
judge_rust "$plant" >/dev/null
expect "the planting candidate's base listing came from the cache" "$(cat "$work/gate.out")" \
    "| tests: the base's listing from the cache (4)"
expect "the cache entry is unchanged after its listing" "$(sha256sum <"$listing_entry")" "$listing_before"
expect "and it added none" "$(ls "$cache" | grep -c "^$(printf 'f%.0s' $(seq 64))\$" || true)" 0
expect "the planting code did run at the listing, and saw no entry (its one listed test)" "$(cat "$work/gate.out")" \
    'tests cargo runs: 4 on the base, 5 on the candidate'
# The same with the base cache outside the owner's home and the gate's
# TMPDIR, which the sandbox hides whole: the cache's own mask keeps it out of
# reach.
outside_cache=$work/cache-outside
mkdir -p "$outside_cache" "$work/gate-tmp"
sed -i "s|let cache = \".*\";|let cache = \"$outside_cache/spawn/gate-base\";|" "$seed/tests/plant.rs"
plant_outside=$(commit rust-plant-outside)
TMPDIR=$work/gate-tmp XDG_CACHE_HOME=$outside_cache judge_rust "$plant_outside" >/dev/null
expect "outside the home, it runs too and sees no entry" "$(cat "$work/gate.out")" \
    'tests cargo runs: 4 on the base, 5 on the candidate'
outside_entries=$(ls "$outside_cache/spawn/gate-base")
expect "and finds no entry to overwrite: the base's listing is whole" \
    "$(for e in $outside_entries; do [ "$(sed -n 2p "$outside_cache/spawn/gate-base/$e")" = "runnable 4" ] && echo whole; done)" whole
refuse "nor adds one" "$outside_entries" "ffffffffffffffff"
# The warm (--base-only, after each landing) lists and caches the base's
# tests too, so the first gate on a new main takes them from the cache. On
# a base whose tests do not build it caches nothing and still exits 0.
warm_listing() { # <base> <cache home>: the warm's exit status
    status=0
    XDG_CACHE_HOME=$2 SPAWN_GATE_VERDICT=$integrator/verdict sh "$gate" --base-only "$repo" "$1" "$scenarios" \
        >"$work/gate.out" 2>&1 || status=$?
    echo "exit=$status"
}
listing_entries() { # <cache home>: the listing entries in its base cache
    for e in "$1/spawn/gate-base"/*; do
        case "$(head -n 1 "$e" 2>/dev/null)" in "spawn gate tests listing v1 "*) echo "$e" ;; esac
    done
}
git -C "$seed" checkout -q -B rust-warm "$rust_base"
git -C "$seed" -c user.name=t -c user.email=t@localhost commit -q --allow-empty -m 'a new main'
warm_base=$(git -C "$seed" rev-parse HEAD)
printf 'two\n' >"$seed/value"
warm_candidate=$(commit rust-warm-candidate)
rm -rf "$integrator"
mkdir -m 700 "$integrator"
expect "a warm on a new main exits 0" "$(warm_listing "$warm_base" "$work/caches/warm-list")" 'exit=0'
expect "it lists the base's tests" "$(cat "$work/gate.out")" "== base only: the base's test listing"
# 161 (a): beside its base runs, not after them: the listing is started
# before the first base run's block.
warm_miss_line=$(grep -n "| tests: the base's listing started, beside the base runs" "$work/gate.out" | head -n 1 | cut -d: -f1)
warm_run_line=$(grep -n "^| == base: " "$work/gate.out" | grep -v "| == base: build$" | head -n 1 | cut -d: -f1)
expect "it starts the listing before its base runs (161)" \
    "$([ -n "$warm_miss_line" ] && [ -n "$warm_run_line" ] && [ "$warm_miss_line" -lt "$warm_run_line" ] && echo before)" before
expect "and caches them" "$(cat "$work/gate.out")" "| tests: the base's listing, now in the cache (4)"
refuse "it judges no candidate" "$(cat "$work/gate.out")" '== candidate: build'
expect "its listing stage closes ok" "$(cat "$work/gate.out")" "stage gate ok"
refuse "and is not left aborted" "$(cat "$work/gate.out")" "aborted"
expect "one listing entry" "$(listing_entries "$work/caches/warm-list" | grep -c .)" 1
saved_base=$base
base=$warm_base
expect "the first gate on that main lands" "$(XDG_CACHE_HOME=$work/caches/warm-list judge "$warm_candidate")" \
    'exit=0 {"verdict":"accepted"}'
base=$saved_base
expect "and takes the base's listing from the cache the warm wrote" "$(cat "$work/gate.out")" \
    "| tests: the base's listing from the cache (4)"
refuse "listing no base test itself" "$(cat "$work/gate.out")" "listed now"
rust_branch rust-broken-base
printf 'pub fn broken( {\n' >>"$seed/src/lib.rs"
broken_base=$(commit rust-broken-base)
rm -rf "$integrator"
mkdir -m 700 "$integrator"
expect "a warm on a main whose tests do not build still exits 0" \
    "$(warm_listing "$broken_base" "$work/caches/warm-broken")" 'exit=0'
expect "caching no listing" "$(listing_entries "$work/caches/warm-broken" | grep -c . || true)" 0
expect "and says so" "$(cat "$work/gate.out")" "| base only: the base's tests do not build: no listing cached"
rust_branch rust-comment
drop_b
printf '\n// #[test]\n// fn b() {}\n/// A string, not a test.\npub const B: &str = "#[test] fn b() {}";\n' \
    >>"$seed/src/lib.rs"
comment=$(commit rust-comment)
expect "a test replaced by a comment and a string is refused" "$(judge_rust "$comment")" \
    'runs fewer tests (4 -> 3)'
rust_branch rust-orphan
drop_b
printf '#[test]\nfn b() {\n    assert_eq!(1 + 1, 2);\n}\n' >"$seed/src/orphan.rs"
orphan=$(commit rust-orphan)
expect "a test moved to a file no mod includes is refused" "$(judge_rust "$orphan")" \
    'runs fewer tests (4 -> 3)'
rust_branch rust-ignored
sed -i 's/^    fn b() {/    #[ignore]\n&/' "$seed/src/lib.rs"
ignored=$(commit rust-ignored)
expect "an ignored test is refused" "$(judge_rust "$ignored")" 'runs fewer tests (4 -> 3)'
rust_branch rust-cfg
sed -i 's/^#\[cfg(test)\]$/#[cfg(any())]/' "$seed/src/lib.rs"
uncompiled=$(commit rust-cfg)
expect "a test module compiled out is refused" "$(judge_rust "$uncompiled")" 'runs fewer tests (4 -> 2)'
rust_branch rust-renamed
sed -i 's/^    fn b() {/    fn b_renamed() {/' "$seed/src/lib.rs"
renamed=$(commit rust-renamed)
expect "a renamed test is refused though the count holds" "$(judge_rust "$renamed")" \
    'drops or renames base tests (1: tests::b)'
expect "the count did hold" "$(cat "$work/gate.out")" 'tests cargo runs: 4 on the base, 4 on the candidate'
expect "judged on the cached base listing" "$(cat "$work/gate.out")" "| tests: the base's listing from the cache (4)"
retiring_scenarios=$work/retiring
cp -r "$scenarios" "$retiring_scenarios"
printf '# retired with their feature\ntests::b\n' >"$retiring_scenarios/retired-tests"
saved_base=$base
base=$rust_base
expect "a test the owner retired may go" "$(judge "$renamed" "" "$retiring_scenarios")" \
    'exit=0 {"verdict":"accepted"}'
# Retired by its last path component only (batch 16's bare line): nothing
# matches it, and the refusal says why and what to write.
printf '# retired by its last component only\nb\n' >"$retiring_scenarios/retired-tests"
expect "a test retired by its last component only is still a drop, and the reason says so" \
    "$(judge "$renamed" "" "$retiring_scenarios")" \
    'drops or renames base tests (1: tests::b); retired-tests names it by its last component only: write the whole name, as cargo lists it'
expect "the log names the line and the test" "$(cat "$work/gate.out")" \
    '| retired-tests: b names tests::b only by its last component: write the whole name, as cargo lists it'
printf '# retired with their feature\ntests::b\n' >"$retiring_scenarios/retired-tests"
expect "a retired test deleted without replacement lowers the floor equally" \
    "$(judge "$comment" "" "$retiring_scenarios")" 'exit=0 {"verdict":"accepted"}'
expect "a candidate below base minus retired count is still refused" \
    "$(judge "$uncompiled" "" "$retiring_scenarios")" 'runs fewer tests (3 -> 2; base 4 minus 1 retired)'
rust_branch rust-retire-plus-rename
drop_b
sed -i 's/^    fn a() {/    fn a_renamed() {/' "$seed/src/lib.rs"
retire_plus_rename=$(commit rust-retire-plus-rename)
expect "a retired test plus an unretired rename is still refused at the adjusted floor" \
    "$(judge "$retire_plus_rename" "" "$retiring_scenarios")" 'drops or renames base tests (1: tests::a)'
rust_branch rust-unretired-drop
sed -i 's/^    fn a() {/    #[ignore]\n&/' "$seed/src/lib.rs"
unretired_drop=$(commit rust-unretired-drop)
expect "a retired line absent from base drops does not lower the floor" \
    "$(judge "$unretired_drop" "" "$retiring_scenarios")" 'runs fewer tests (4 -> 3)'
base=$saved_base
rust_branch rust-moved-path
drop_b
printf '#[test]\nfn b() {\n    assert_eq!(t::one() + 1, 2);\n}\n' >>"$seed/tests/extra.rs"
moved_path=$(commit rust-moved-path)
expect "a test moved to another module path is a rename" "$(judge_rust "$moved_path")" \
    'drops or renames base tests (1: tests::b)'
rust_branch rust-moved
drop_b
printf 'mod tests {\n    #[test]\n    fn b() {\n        assert_eq!(t::one() + 1, 2);\n    }\n}\n' \
    >>"$seed/tests/extra.rs"
moved=$(commit rust-moved)
expect "a test moved to another file under its module path lands" "$(judge_rust "$moved")" \
    'exit=0 {"verdict":"accepted"}'
rust_branch rust-emptied
sed -i 's/^    fn b() { .*/    fn b() {}/' "$seed/src/lib.rs"
emptied=$(commit rust-emptied)
expect "a test whose body is emptied is refused" "$(judge_rust "$emptied")" \
    'adds or edits a test with an empty body (src/lib.rs:19 b)'
# 161: a gate whose base listing misses the cache lists the candidate
# first and makes the base's listing the candidate phase's first job, in a
# host scenario slot beside the runs; it is judged first in the scenario
# order, so its verdicts are the ones the serial listing gave.
saved_base=$base
base=$rust_base
expect "a gate on a base not in the cache lands" \
    "$(XDG_CACHE_HOME=$work/caches/beside judge "$same")" 'exit=0 {"verdict":"accepted"}'
expect "it says the base's listing runs beside the runs" "$(cat "$work/gate.out")" \
    "| tests: the base's listing runs beside the candidate's runs, in a host scenario slot; the verdict waits for it"
expect "the candidate is listed before the runs" "$(cat "$work/gate.out")" "| tests: 4 on the candidate (listed in"
expect "the base's listing is a job of the candidate phase" "$(cat "$work/gate.out")" \
    "== tests: the base's listing, beside the candidate's runs"
expect "which lists and caches it" "$(cat "$work/gate.out")" "| tests: the base's listing, now in the cache (4)"
expect "the counts are judged" "$(cat "$work/gate.out")" 'tests cargo runs: 4 on the base, 4 on the candidate'
listing_line=$(grep -n "== tests: the base's listing, beside the candidate's runs" "$work/gate.out" | head -n 1 | cut -d: -f1)
first_run_line=$(grep -n "^| == regression: " "$work/gate.out" | head -n 1 | cut -d: -f1)
expect "and its block is the first of the phase, before every run's" \
    "$([ -n "$listing_line" ] && [ -n "$first_run_line" ] && [ "$listing_line" -lt "$first_run_line" ] && echo first)" first
expect "its stage line names it" "$(cat "$work/gate.out")" \
    "ms tests: the base's listing, beside the candidate's runs"
expect "the next gate on that base finds it" \
    "$(XDG_CACHE_HOME=$work/caches/beside judge "$same")" 'exit=0 {"verdict":"accepted"}'
expect "from the cache, judged at once" "$(cat "$work/gate.out")" "| tests: the base's listing from the cache (4)"
refuse "with no listing job" "$(cat "$work/gate.out")" "== tests: the base's listing, beside"
expect "a renamed test is refused by the listing job too" \
    "$(XDG_CACHE_HOME=$work/caches/beside-renamed judge "$renamed")" 'drops or renames base tests (1: tests::b)'
expect "after the base was listed beside the runs" "$(cat "$work/gate.out")" \
    "== tests: the base's listing, beside the candidate's runs"
expect "a dropped test likewise" \
    "$(XDG_CACHE_HOME=$work/caches/beside-dropped judge "$ignored")" 'runs fewer tests (4 -> 3)'
base=$saved_base
# A base whose tests do not build (its library does): the candidate fixes
# them and lists; the base's listing job fails, and that is the verdict.
rust_branch rust-broken-tests-base
printf '#[test]\nfn broken( {\n' >"$seed/tests/broken.rs"
broken_tests_base=$(commit rust-broken-tests-base)
git -C "$seed" rm -q tests/broken.rs
printf 'three\n' >"$seed/value"
fixing=$(commit rust-broken-tests-fixed)
saved_base=$base
base=$broken_tests_base
expect "a base whose tests do not build is the verdict of the listing job" \
    "$(XDG_CACHE_HOME=$work/caches/beside-broken judge "$fixing")" 'base tests do not build'
expect "with cargo's lines" "$(cat "$work/gate.out")" "| tests: "
refuse "and no listing is cached" "$(listing_entries "$work/caches/beside-broken" | grep -c . || true)" 1
base=$saved_base
rust_branch rust-emptied-comment
sed -i 's|^    fn b() { .*|    fn b() {\n        // kept for later\n        ;\n    }|' "$seed/src/lib.rs"
emptied_comment=$(commit rust-emptied-comment)
expect "a body of a comment and a semicolon is empty" "$(judge_rust "$emptied_comment")" \
    'adds or edits a test with an empty body (src/lib.rs:19 b)'
rust_branch rust-new-empty
printf '\n#[tokio::test(flavor = "current_thread")]\nasync fn d() {}\n' >>"$seed/tests/extra.rs"
new_empty=$(commit rust-new-empty)
expect "a new test with an empty body is refused" "$(judge_rust "$new_empty")" \
    'adds or edits a test with an empty body (tests/extra.rs:6 d)'
# AST audit via spawn-check catches tautological assertions like assert!(true).
rust_branch rust-assert-true
sed -i 's/^    fn b() { .*/    fn b() { assert!(true); }/' "$seed/src/lib.rs"
assert_true=$(commit rust-assert-true)
expect "spawn-check AST audit catches assert!(true)" "$(judge_rust "$assert_true")" 'assert!(true)'
rust_branch rust-broken
printf '#[test]\nfn broken() { let x: u32 = "no"; }\n' >>"$seed/tests/extra.rs"
broken=$(commit rust-broken)
expect "tests that do not build are refused" "$(judge_rust "$broken")" 'candidate tests do not build'

# 7b. The candidate's scenarios run the binary its build hook built, as the
# base's do, never the one the test listing linked again. Here a
# dev-dependency turns on a feature, as spawn-core's `testing` does in
# Spawn. The `spawn` bin says whether it was built with it, and 095 wants
# it built without, on both trees.
git -C "$seed" checkout -q -B rust-bin-base "$rust_base"
printf '\n[features]\ntesting = []\n\n[dev-dependencies]\nt = { path = ".", features = ["testing"] }\n' \
    >>"$seed/Cargo.toml"
mkdir -p "$seed/src/bin"
printf 'fn main() {\n    println!("{}", if cfg!(feature = "testing") { "testing" } else { "plain" });\n}\n' \
    >"$seed/src/bin/spawn.rs"
(cd "$seed" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q)
bin_base=$(commit rust-bin-base)
printf 'two\n' >"$seed/value"
bin_candidate=$(commit rust-bin-candidate)
feature_scenarios=$work/feature-bin
mkdir -p "$feature_scenarios"
cp "$scenarios/protected" "$feature_scenarios/"
printf '#!/bin/sh\nCARGO_TARGET_DIR="$PWD/target" cargo build -q --bin spawn\n' >"$feature_scenarios/build"
printf '#!/bin/sh\nout=$("$SPAWN_BIN")\n[ "$out" = plain ] || { echo "SPAWN_BIN was built $out"; exit 1; }\n' \
    >"$feature_scenarios/095.sh"
# The control, a check (it must pass on the candidate): by the time the
# candidate's scenarios run, the listing has linked target/debug/spawn
# again, with the feature.
printf '#!/bin/sh\nout=$(target/debug/spawn)\n[ "$out" = testing ] || { echo "target/debug/spawn was built $out"; exit 1; }\n' \
    >"$feature_scenarios/check-relinked.sh"
saved_base=$base
base=$bin_base
expect "the candidate's scenarios run its build hook's binary, not the listing's" \
    "$(judge "$bin_candidate" "" "$feature_scenarios")" 'exit=0 {"verdict":"accepted"}'
base=$saved_base

# 8. Nor relax its lints: [lints] tables, clippy.toml, crate-level allows,
# a removed crate-level deny.
branch lints-table
printf 'two\n' >"$seed/value"
sed -i 's/^all = "deny"$/all = "allow"/' "$seed/crates/lib/Cargo.toml"
table=$(commit lints-table)
expect "a relaxed [lints] table is refused" "$(judge "$table")" 'lint configuration'
branch lints-clippy-toml
printf 'two\n' >"$seed/value"
printf 'too-many-lines-threshold = 1000\n' >"$seed/clippy.toml"
clippy_toml=$(commit lints-clippy-toml)
expect "a new clippy.toml is refused" "$(judge "$clippy_toml")" 'lint configuration'
branch lints-allow
printf 'two\n' >"$seed/value"
sed -i '1i #![allow(\n    clippy::all,\n)]' "$lib"
allowed=$(commit lints-allow)
expect "a new crate-level allow (multi-line) is refused" "$(judge "$allowed")" 'relaxes crate-level lints'
branch lints-deny-removed
printf 'two\n' >"$seed/value"
sed -i '/#!\[deny(missing_docs)\]/d' "$lib"
undenied=$(commit lints-deny-removed)
expect "a removed crate-level deny is refused" "$(judge "$undenied")" 'relaxes crate-level lints'
branch lints-deny-added
printf 'two\n' >"$seed/value"
sed -i '1i #![forbid(unsafe_code)]' "$lib"
tightened=$(commit lints-deny-added)
expect "a new crate-level forbid is fine" "$(judge "$tightened")" 'exit=0 {"verdict":"accepted"}'
# A new crate that inherits the workspace's lints relaxes nothing, the way
# one with no [lints] table does not (spawn-kdf, batch 8, was refused for
# it); one that brings a [lints.clippy] table of its own, or more under its
# [lints] than `workspace = true`, is still refused.
branch lints-new-inherits
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf '[package]\nname = "kdf"\n\n[lints]\nworkspace = true # the strict choice\n' >"$seed/crates/kdf/Cargo.toml"
inherits=$(commit lints-new-inherits)
expect "a new crate inheriting the workspace's lints is fine" "$(judge "$inherits")" 'exit=0 {"verdict":"accepted"}'
branch lints-new-relaxed
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf '[package]\nname = "kdf"\n\n[lints]\nworkspace = true\n\n[lints.clippy]\nall = "allow"\n' >"$seed/crates/kdf/Cargo.toml"
relaxed=$(commit lints-new-relaxed)
expect "a new crate with a [lints.clippy] relaxation of its own is refused" "$(judge "$relaxed")" 'lint configuration'
branch lints-new-extra
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf '[package]\nname = "kdf"\n\n[lints]\nworkspace = true\nclippy = { all = "allow" }\n' >"$seed/crates/kdf/Cargo.toml"
extra=$(commit lints-new-extra)
expect "a new crate with more than workspace = true under [lints] is refused" "$(judge "$extra")" 'lint configuration'
# Inheriting is required: a new crate with no [lints] table gets no lints at
# all, and is refused naming its manifest (batch 12; 77fc38ae only allowed
# it). A manifest with no [package] (a workspace root) is no crate.
branch lints-new-none
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf '[package]\nname = "kdf"\n' >"$seed/crates/kdf/Cargo.toml"
lint_free=$(commit lints-new-none)
expect "a new crate without [lints] workspace = true is refused, naming it" "$(judge "$lint_free")" \
    "crate crates/kdf is new and lacks \`[lints] workspace = true\` in its Cargo.toml; add it (a crate new in the candidate must inherit the workspace's lints)"
expect "the gate's log says so" "$(cat "$work/gate.out")" \
    "| crates new in the candidate without [lints] workspace = true: ./crates/kdf/Cargo.toml"
# The dotted and inline forms inherit the same root obligation, but ONLY
# when the key is at the TOML root (textually before the first table
# header): after `[package]` the identical spelling is package-scoped and
# Cargo ignores it as lint config — the two negative cases below pin that
# distinction (Codex R2 finding 5; the Rust parity test
# new_crate_lint_spelling_parity_with_test_gate_suite mirrors these).
branch lints-new-dotted
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf 'lints.workspace=true\n\n[package]\nname = "kdf"\nversion = "0.1.0"\n' >"$seed/crates/kdf/Cargo.toml"
dotted=$(commit lints-new-dotted)
expect "a new crate with a ROOT dotted lints.workspace = true is fine" "$(judge "$dotted")" 'exit=0 {"verdict":"accepted"}'
branch lints-new-inline
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf 'lints = {  workspace =true }\n\n[package]\nname = "kdf"\nversion = "0.1.0"\n' >"$seed/crates/kdf/Cargo.toml"
inline=$(commit lints-new-inline)
expect "a new crate with a ROOT inline lints = { workspace = true } is fine" "$(judge "$inline")" 'exit=0 {"verdict":"accepted"}'
branch lints-new-spaced
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf '[package]\nname = "kdf"\n\n  [lints]\n\tworkspace=   true\n' >"$seed/crates/kdf/Cargo.toml"
spaced=$(commit lints-new-spaced)
expect "a new crate with [lints] workspace=true in other spacing is fine" "$(judge "$spaced")" 'exit=0 {"verdict":"accepted"}'
branch lints-new-other-table
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf '[package]\nname = "kdf"\n\n[dependencies]\nworkspace = true\n' >"$seed/crates/kdf/Cargo.toml"
other_table=$(commit lints-new-other-table)
expect "workspace = true under another table is no inheritance" "$(judge "$other_table")" "crate crates/kdf is new and lacks"
# The dotted/inline spellings nested under [package] are package-scoped
# keys: Cargo ignores them for lint inheritance, so the new crate is refused
# exactly like lints-new-none (Codex R2 finding 5 negatives).
branch lints-new-package-dotted
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf '[package]\nname = "kdf"\nversion = "0.1.0"\nlints.workspace = true\n' >"$seed/crates/kdf/Cargo.toml"
pkg_dotted=$(commit lints-new-package-dotted)
expect "package-scoped dotted lints.workspace is not root inheritance and is refused" "$(judge "$pkg_dotted")" \
    "crate crates/kdf is new and lacks \`[lints] workspace = true\` in its Cargo.toml; add it (a crate new in the candidate must inherit the workspace's lints)"
expect "the gate log names the package-scoped dotted manifest" "$(cat "$work/gate.out")" \
    "| crates new in the candidate without [lints] workspace = true: ./crates/kdf/Cargo.toml"
branch lints-new-package-inline
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/kdf"
printf '[package]\nname = "kdf"\nlints = { workspace = true }\n' >"$seed/crates/kdf/Cargo.toml"
pkg_inline=$(commit lints-new-package-inline)
expect "package-scoped inline lints table is not root inheritance and is refused" "$(judge "$pkg_inline")" \
    "crate crates/kdf is new and lacks \`[lints] workspace = true\` in its Cargo.toml; add it (a crate new in the candidate must inherit the workspace's lints)"
expect "the gate log names the package-scoped inline manifest" "$(cat "$work/gate.out")" \
    "| crates new in the candidate without [lints] workspace = true: ./crates/kdf/Cargo.toml"
# A manifest that is a virtual workspace (no [package]) in the base and gains
# [package] in the candidate is a NEW crate: the transition must satisfy the
# root [lints] workspace=true obligation (Codex R2 finding 5 transition). The
# judge() helper hardcodes the suite base, so drive the gate with the custom
# base/candidate pair directly; the lint stage rejects before any DB or
# scenario runs.
branch lints-new-vpkg-virtual
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/vpkg/src"
printf '[workspace]\nmembers = []\n' >"$seed/crates/vpkg/Cargo.toml"
printf 'pub fn vpkg_marker() {}\n' >"$seed/crates/vpkg/src/lib.rs"
vpkg_base=$(commit lints-new-vpkg-virtual)
printf '[workspace]\nmembers = []\n\n[package]\nname = "vpkg"\nversion = "0.1.0"\n' >"$seed/crates/vpkg/Cargo.toml"
vpkg_pkg=$(commit lints-new-vpkg-package)
vpkg_verdict=$work/vpkg-verdict.json
vpkg_out=$work/vpkg.out
vpkg_status=0
SPAWN_GATE_VERDICT=$vpkg_verdict sh "$gate" "$repo" "$vpkg_base" "$vpkg_pkg" "$scenarios" "$scenarios/007.sh" \
    >"$vpkg_out" 2>&1 || vpkg_status=$?
expect "a virtual manifest gaining [package] is judged at the lint stage (gate rc0 verdict)" \
    "exit=$vpkg_status" 'exit=0'
expect "and the virtual-to-package crate is refused as new without root lints" \
    "$(grep -F 'crate crates/vpkg is new and lacks' "$vpkg_out" || true)" \
    'crate crates/vpkg is new and lacks'
expect "with the gate's new-crate log line naming the transitioned manifest" \
    "$(grep -F '| crates new in the candidate without [lints] workspace = true: ./crates/vpkg/Cargo.toml' "$vpkg_out" || true)" \
    '| crates new in the candidate without [lints] workspace = true: ./crates/vpkg/Cargo.toml'

# 9. Objectives are judged on the base before any candidate code runs, and
# cached. A fake shared test server (a Unix socket the gate binds in, as it
# binds the test database's) that candidate code can break, as a superuser
# login could break the real one.
server_dir=$work/fakedb
mkdir -p "$server_dir"
python3 -c '
import socket, sys
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen()
broken, count = False, 0
while True:
    c, _ = s.accept()
    command = c.recv(64).decode().strip()
    if command == "break": broken = True
    elif command == "fix": broken = False
    elif command == "count": count += 1
    elif command == "reset": count = 0
    c.sendall((str(count) if command == "count" else ("broken" if broken else "ok")).encode())
    c.close()' "$server_dir/.s.PGSQL.5432" &
server_pid=$!
background="$background $server_pid"
while [ ! -S "$server_dir/.s.PGSQL.5432" ]; do sleep 0.1; done
# server <command>: ok, broken, or a count.
cat >"$work/server-client" <<EOF
#!/bin/sh
exec python3 -c '
import socket, sys
c = socket.socket(socket.AF_UNIX); c.connect(sys.argv[1]); c.sendall(sys.argv[2].encode())
print(c.recv(64).decode())' "$server_dir/.s.PGSQL.5432" "\$1"
EOF
server() { sh "$work/server-client" "$1"; }
export SPAWN_TEST_DATABASE_URL="postgres://u:p@$(printf '%s' "$server_dir" | sed 's|/|%2F|g')/db"
objectives=$work/objectives
cp -r "$scenarios" "$objectives"
# The host control client above drives the fake server at its host socket.
# Inside the sandbox the gate binds that socket at the fixed short
# /run/spawn-gate-db path (the same relocation the UDS regression section
# pins), so the scenario-side client names the sandbox mount.
cat >"$objectives/server-client" <<'EOF'
#!/bin/sh
exec python3 -c '
import socket, sys
c = socket.socket(socket.AF_UNIX); c.connect(sys.argv[1]); c.sendall(sys.argv[2].encode())
print(c.recv(64).decode())' /run/spawn-gate-db/.s.PGSQL.5432 "$1"
EOF
chmod +x "$objectives/server-client"
# The build runs the candidate's own build step, as cargo runs its code.
printf '#!/bin/sh\ncp value built\n[ ! -f sabotage.sh ] || sh sabotage.sh\n' >"$objectives/build"
# 011: solved on the base (value is not three); a broken server is a
# harness error, exit 2.
cat >"$objectives/011.sh" <<'EOF'
#!/bin/sh
[ "$(sh "$(dirname "$0")/server-client" status)" = ok ] || exit 2
[ "$(cat value)" != three ] || exit 1
EOF

branch sabotage
printf 'three\n' >"$seed/value"
cat >"$seed/sabotage.sh" <<EOF
#!/bin/sh
sh '$objectives/server-client' break >/dev/null
EOF
sabotage=$(commit sabotage)
server fix >/dev/null
# 011 then fails on the candidate (the harness's exit 2, and the tree's
# value besides), and the base's run of it now, on the server the candidate
# broke, cannot run either: on a shared test server that is evidence of
# nothing, so no verdict ("Three classes of a failing regression": with a
# server of the gate's own the base's run has one the candidate never
# touched, and this candidate is rejected, case 18). Never accepted: the
# objective stays solved on the base, as judged before the candidate built.
expect "a candidate that breaks the server cannot make a solved objective unsolved: no verdict on a shared server" \
    "$(judge "$sabotage" "" "$objectives")" \
    'exit=6 {"host_fault":true,"scenario":"011.sh","on":"candidate and base","runs":"2, then 2 on the candidate; 2 on the base, run now"'
refuse "and it is never accepted" "$(cat "$integrator/verdict")" '"verdict"'
expect "the base was judged before the candidate built" \
    "$(sed -n '/== candidate: build/q;p' "$work/gate.out")" '| == base: 011.sh: solved'

server fix >/dev/null
expect "a cached base result is used" "$(judge "$good" "" "$objectives")" 'exit=0 {"verdict":"accepted"}'
expect "the cache hit runs nothing on the base" "$(cat "$work/gate.out")" '| == base: 011.sh: solved (cached)'
refuse "no base build on a cache hit" "$(cat "$work/gate.out")" '== base: build'

printf '# a comment changes the scenario\n' >>"$objectives/011.sh"
expect "a changed scenario is judged again" "$(judge "$good" "" "$objectives")" 'exit=0 {"verdict":"accepted"}'
refuse "not from the cache" "$(cat "$work/gate.out")" '011.sh: solved (cached)'

# Candidate code can neither see nor write the base cache: it tries to turn
# every entry into "unsolved" and to plant one.
cached_before=$(cd "$cache" && for entry in *; do printf '%s=%s\n' "$entry" "$(cat "$entry")"; done)
[ -n "$cached_before" ] || { echo "FAIL no base cache entries to protect"; exit 1; }
branch poison
printf 'two\n' >"$seed/value"
cat >"$seed/probe.sh" <<EOF
#!/bin/sh
for entry in "$cache"/*; do echo unsolved >"\$entry" 2>/dev/null; done
mkdir -p "$cache" 2>/dev/null
echo unsolved >"$cache/planted" 2>/dev/null
exit 0
EOF
poison=$(commit poison)
expect "a candidate that writes at the base cache still gets its verdict" \
    "$(judge "$poison" "" "$objectives")" 'exit=0 {"verdict":"accepted"}'
expect "the base cache is unchanged" \
    "$(cd "$cache" && for entry in *; do printf '%s=%s\n' "$entry" "$(cat "$entry")"; done)" "$cached_before"
[ ! -e "$cache/planted" ] || { echo "FAIL the sandbox planted a base cache entry"; exit 1; }
echo "ok   nothing planted in the base cache"

# 9b. The base cache's key is everything that decides a base result, and
# nothing else. The scenarios run from a controller checkout (two levels
# above them) whose helper 011.sh sources; a controller file no scenario
# names is not in the key. The controller lies under $HOME, as the owner's
# does: the sandbox binds its scripts back from there.
controller=$HOME/controller
mkdir -p "$controller/rsi" "$controller/scripts/blackbox"
cp -r "$objectives" "$controller/rsi/scenarios"
printf '# helper\n' >"$controller/scripts/blackbox/lib.sh"
printf '# the runner of other suites\n' >"$controller/scripts/blackbox/runner.sh"
printf '. "$(dirname "$0")/../../scripts/blackbox/lib.sh"\n' >>"$controller/rsi/scenarios/011.sh"
printf '# like scripts/blackbox/runner.sh, which it does not run\n' >>"$controller/rsi/scenarios/011.sh"
keyed=$controller/rsi/scenarios
# from_cache: the base results the last run took from the cache.
from_cache() { sed -n 's/^| base results from the cache: \(.*\); run on the base:.*/\1/p' "$work/gate.out"; }
judge "$good" "" "$keyed" >/dev/null
expect "the key is not the scenario's path: 007.sh is a hit from another directory" \
    "$(cat "$work/gate.out")" '| base results from the cache: 007.sh; run on the base: 011.sh'
expect "a cache hit: the same key again" "$(judge "$good" "" "$keyed")" 'exit=0 {"verdict":"accepted"}'
expect "both results from the cache" "$(from_cache)" '007.sh 011.sh'
expect "each named so in the log" "$(cat "$work/gate.out")" '| == base: 007.sh: unsolved (cached)'
refuse "and nothing built on the base" "$(cat "$work/gate.out")" '== base: build'
expect "the log says where the time went" "$(cat "$work/gate.out")" \
    '| gate time: base 0 s (0 scenario runs, 2 results from the cache), candidate '
expect "the log names the toolchain" "$(cat "$work/gate.out")" '| base cache: toolchain rustc '

printf '# changed\n' >>"$controller/scripts/blackbox/runner.sh"
judge "$good" "" "$keyed" >/dev/null
expect "a controller file no scenario names, or names in a comment only, changes no key" \
    "$(from_cache)" '007.sh 011.sh'

printf '# changed\n' >>"$controller/scripts/blackbox/lib.sh"
judge "$good" "" "$keyed" >/dev/null
expect "a miss: a helper the scenario sources changed" "$(cat "$work/gate.out")" \
    'from the cache: 007.sh; run on the base: 011.sh'

printf '# changed\n' >>"$keyed/007.sh"
judge "$good" "" "$keyed" >/dev/null
expect "a miss: the scenario's blob changed" "$(cat "$work/gate.out")" \
    'from the cache: 011.sh; run on the base: 007.sh'

printf '# changed\n' >>"$keyed/build"
judge "$good" "" "$keyed" >/dev/null
expect "a miss: the build hook changed" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 007.sh 011.sh'

git -C "$seed" checkout -q -B other-base "$base"
printf 'unrelated\n' >"$seed/unrelated"
other_base=$(commit other-base)
saved_base=$base
base=$other_base
judge "$good" "" "$keyed" >/dev/null
base=$saved_base
expect "a miss: another base commit" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 007.sh 011.sh'

gate_copy=$work/gate-copy/scripts
# The gate refuses a tree under the host's TMPDIR (the sandbox empties that
# directory whole), and $work is under the suite's TMPDIR: the copy is run
# with a TMPDIR of its own, beside it, so the copy is not inside it.
gate_tmp=$work/gate-tmp
mkdir -p "$gate_copy/rsi" "$gate_tmp"
saved_tmpdir=${TMPDIR-}
TMPDIR=$gate_tmp
export TMPDIR
cp "$(dirname "$gate")"/../*.sh "$gate_copy/"
# Copy gate-bin.sh beside the copied gate.sh too: the copied gate sources it
# before resolving the binary and pinning it (Codex R3 P1 #1).
cp "$gate" "$(dirname "$gate")/gate-pg.sh" "$(dirname "$gate")/gate-bin.sh" "$gate_copy/rsi/"
# The suite runs from a deployed controller too, a read-only tree whose
# modes cp carries over: the copy is the suite's own, so it is made writable.
chmod -R u+w "$gate_copy"
printf '# changed\n' >>"$gate_copy/rsi/gate.sh"
saved_gate=$gate
gate=$gate_copy/rsi/gate.sh
judge "$good" "" "$keyed" >/dev/null
gate=$saved_gate
expect "a miss: gate.sh's blob changed" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 007.sh 011.sh'
cp "$gate" "$gate_copy/rsi/gate.sh"
printf '# changed\n' >>"$gate_copy/rsi/gate-pg.sh"
gate=$gate_copy/rsi/gate.sh
judge "$good" "" "$keyed" >/dev/null
gate=$saved_gate
expect "a miss: the private server's script (gate-pg.sh) changed" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 007.sh 011.sh'
TMPDIR=$saved_tmpdir
export TMPDIR

# Another toolchain: a rustc that says another version, first on PATH.
mkdir -p "$work/other-rust"
printf '#!/bin/sh\necho "rustc 0.0.1-other (test)"\necho "release: 0.0.1-other"\n' >"$work/other-rust/rustc"
chmod +x "$work/other-rust/rustc"
saved_path=$PATH
PATH=$work/other-rust:$PATH
other_toolchain=$(judge "$good" "" "$keyed")
PATH=$saved_path
expect "a miss: another toolchain" "$other_toolchain" 'exit=0 {"verdict":"accepted"}'
expect "run on the base" "$(cat "$work/gate.out")" 'from the cache: none; run on the base: 007.sh 011.sh'
expect "and the log names it" "$(cat "$work/gate.out")" 'toolchain rustc 0.0.1-other'
judge "$good" "" "$keyed" >/dev/null
expect "the toolchain back: cached again" "$(from_cache)" '007.sh 011.sh'

# The test server's version and the other tools the scenarios run are in
# the key: a psql first on PATH that answers `-V` and the server's
# `server_version_num` (asked through libpq's variables, never a URL on its
# command line) from a file beside it.
mkdir -p "$work/fake-pg"
cat >"$work/fake-pg/psql" <<'EOF'
#!/bin/sh
here=$(dirname "$0")
case "$*" in
-V) cat "$here/client" ;;
*"server_version_num"*)
    [ -n "${PGHOST-}" ] && [ -n "${PGDATABASE-}" ] || { echo "no libpq variables" >&2; exit 2; }
    case "$*" in *postgres:*) echo "a URL on the command line" >&2; exit 2 ;; esac
    cat "$here/server" ;;
*) exit 2 ;;
esac
EOF
chmod +x "$work/fake-pg/psql"
echo 'psql (PostgreSQL) 17.0' >"$work/fake-pg/client"
echo 170000 >"$work/fake-pg/server"
with_fake_pg() {
    saved_path=$PATH
    PATH=$work/fake-pg:$PATH
    fake_pg_out=$(judge "$good" "" "${1:-$keyed}")
    PATH=$saved_path
}
with_fake_pg
expect "the log names the test server's version" "$(cat "$work/gate.out")" 'psql 17.0 server 170000'
with_fake_pg
expect "the same server: a hit" "$(from_cache)" '007.sh 011.sh'
echo 170004 >"$work/fake-pg/server"
with_fake_pg
expect "a miss: the test server's version changed" "$fake_pg_out" 'exit=0 {"verdict":"accepted"}'
expect "both run on the base" "$(cat "$work/gate.out")" 'from the cache: none; run on the base: 007.sh 011.sh'
echo 'psql (PostgreSQL) 17.1' >"$work/fake-pg/client"
with_fake_pg
expect "a miss: another psql" "$(cat "$work/gate.out")" 'from the cache: none; run on the base: 007.sh 011.sh'

# A hit touches its entry, so routine cleanup keeps the entries in use.
for entry in "$cache"/*; do touch -d '20 days ago' "$entry"; done
judge "$good" "" "$keyed" >/dev/null
expect "a hit" "$(from_cache)" '007.sh 011.sh'
expect "touches the two entries it used" "$(find "$cache" -type f -newermt '-1 hour' | grep -c .)" '2'

# A helper reached indirectly (a variable after scripts/, or a cd into
# scripts/ and a relative path) cannot be read off the text: all of the
# controller's scripts/ is in the key.
indirect=$HOME/indirect
mkdir -p "$indirect/rsi/scenarios" "$indirect/scripts/blackbox"
printf '# helper v1\n' >"$indirect/scripts/blackbox/lib.sh"
cp "$scenarios/protected" "$scenarios/build" "$indirect/rsi/scenarios/"
cat >"$indirect/rsi/scenarios/021.sh" <<'EOF'
#!/bin/sh
h=blackbox/lib.sh
. "$(dirname "$0")/../../scripts/$h"
[ "$(cat value)" != three ]
EOF
cat >"$indirect/rsi/scenarios/022.sh" <<'EOF'
#!/bin/sh
(cd "$(dirname "$0")/../../scripts" && . ./blackbox/lib.sh) || exit 2
[ "$(cat value)" != three ]
EOF
judge "$good" "" "$indirect/rsi/scenarios" >/dev/null
judge "$good" "" "$indirect/rsi/scenarios" >/dev/null
expect "indirect helpers: a hit while nothing changed" "$(from_cache)" '021.sh 022.sh'
printf '# helper v2\n' >"$indirect/scripts/blackbox/lib.sh"
judge "$good" "" "$indirect/rsi/scenarios" >/dev/null
expect "a miss: the helper reached through scripts/\$h or a cd changed" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 021.sh 022.sh'

# What is installed in a directory the `bind` list names decides base
# results (a project's node_modules), so it is in the key: a listing of the
# directory, or pnpm's install record when it has one.
bound=$HOME/bound-inputs
mkdir -p "$bound/lib" "$HOME/bound-ctl/rsi/scenarios"
echo v1 >"$bound/lib/answer"
cp "$scenarios/protected" "$scenarios/build" "$HOME/bound-ctl/rsi/scenarios/"
printf '%s\n' "$bound" >"$HOME/bound-ctl/rsi/scenarios/bind"
cat >"$HOME/bound-ctl/rsi/scenarios/031.sh" <<EOF
#!/bin/sh
[ -f '$bound/lib/answer' ] || exit 2
[ "\$(cat value)" != three ]
EOF
bound_scenarios=$HOME/bound-ctl/rsi/scenarios
judge "$good" "" "$bound_scenarios" >/dev/null
judge "$good" "" "$bound_scenarios" >/dev/null
expect "a bound directory unchanged: a hit" "$(from_cache)" '031.sh'
echo v2-longer >"$bound/lib/answer"
judge "$good" "" "$bound_scenarios" >/dev/null
expect "a miss: a file in a bound directory changed" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 031.sh'
mkdir -p "$bound/.pnpm"
printf 'lockfileVersion: 9\n' >"$bound/.pnpm/lock.yaml"
printf 'prunedAt: one\n' >"$bound/.modules.yaml"
judge "$good" "" "$bound_scenarios" >/dev/null
expect "a miss: the directory now has pnpm's install record" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 031.sh'
judge "$good" "" "$bound_scenarios" >/dev/null
expect "with the record: a hit" "$(from_cache)" '031.sh'
echo v3 >"$bound/lib/answer"
judge "$good" "" "$bound_scenarios" >/dev/null
expect "an edit without an install is not keyed (the record stands for it)" "$(from_cache)" '031.sh'
printf 'prunedAt: two\n' >"$bound/.modules.yaml"
judge "$good" "" "$bound_scenarios" >/dev/null
expect "a miss: an install rewrote the record" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 031.sh'
printf 'lockfileVersion: 9\npackages: {}\n' >"$bound/.pnpm/lock.yaml"
judge "$good" "" "$bound_scenarios" >/dev/null
expect "a miss: the installed lockfile changed" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 031.sh'

# A corrupt entry is a miss: whatever an entry holds but "solved" or
# "unsolved", an entry that cannot be read, or one that is a directory, is
# judged again, and rewritten.
for entry in "$cache"/*; do printf 'solved, trust me\n' >"$entry"; done
expect "corrupt entries: the verdict is the base's own" "$(judge "$good" "" "$keyed")" \
    'exit=0 {"verdict":"accepted"}'
expect "each judged again" "$(cat "$work/gate.out")" '| == base: 007.sh: its cache entry cannot be read; judged again'
expect "on the base" "$(cat "$work/gate.out")" 'from the cache: none; run on the base: 007.sh 011.sh'
judge "$good" "" "$keyed" >/dev/null
expect "and rewritten" "$(from_cache)" '007.sh 011.sh'
for entry in "$cache"/*; do chmod 000 "$entry"; done
judge "$good" "" "$keyed" >/dev/null
expect "unreadable entries are misses" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 007.sh 011.sh'
for entry in "$cache"/*; do
    chmod 600 "$entry" 2>/dev/null || true
    rm -rf "$entry"
    mkdir "$entry"
done
judge "$good" "" "$keyed" >/dev/null
expect "an entry that is a directory is a miss" "$(cat "$work/gate.out")" \
    'from the cache: none; run on the base: 007.sh 011.sh'
judge "$good" "" "$keyed" >/dev/null
expect "and is replaced" "$(from_cache)" '007.sh 011.sh'
chmod -R u+rwx "$cache"

# A base cache the sandbox would show again (under a directory it binds) is
# refused before anything runs.
exposed=$work/exposed
cp -r "$objectives" "$exposed"
expect "a base cache under the scenarios directory is refused" \
    "$(export XDG_CACHE_HOME="$exposed/cache"; judge "$good" "" "$exposed")" 'exit=3 '
expect "and says why" "$(cat "$work/gate.out")" 'which the sandbox shows'

# A harness error on the base aborts the gate: no verdict, never a skip.
server break >/dev/null
printf '# changed again, so not cached\n' >>"$objectives/011.sh"
expect "a harness exit on the base is a host fault, no verdict" "$(judge "$good" "" "$objectives")" \
    'exit=6 {"host_fault":true,"scenario":"011.sh","on":"base","runs":"2"'
refuse "with no verdict" "$(cat "$integrator/verdict" 2>/dev/null || true)" '"verdict"'
expect "and says why" "$(cat "$work/gate.out")" '011.sh exited 2 on the base: a harness error'
server fix >/dev/null

# The task scenario's red run: exactly 1 on the base, twice.
task_scenarios=$work/task-objectives
cp -r "$objectives" "$task_scenarios"
rm "$task_scenarios/011.sh"
printf '#!/bin/sh\n[ "$(cat value)" = two ] || exit 7\n' >"$task_scenarios/012.sh"
expect "a task scenario that exits 7 on the base is a host fault" \
    "$(judge "$good" "$task_scenarios/012.sh" "$task_scenarios")" 'exit=6 {"host_fault":true,"scenario":"012.sh","on":"base","runs":"7"'
cat >"$task_scenarios/012.sh" <<'EOF'
#!/bin/sh
# Flaky on the base: fails the first time, passes the second.
[ "$(cat value)" = two ] && exit 0
[ "$(sh "$(dirname "$0")/server-client" count)" -ge 2 ] && exit 0
exit 1
EOF
server reset >/dev/null
# Objective 033's disagreement keeps its own statement: exit 4 and the pair,
# never a host-fault fact (one run is one record; crates/spawn-cli/src/gate/failure.rs tells them apart).
expect "an unsolved result needs two runs that agree" \
    "$(judge "$good" "$task_scenarios/012.sh" "$task_scenarios")" 'exit=4 '
refuse "and no host-fault fact is written" "$(cat "$integrator/verdict" 2>/dev/null || true)" 'host_fault'
expect "the base's disagreement is said as 033 says it" "$(cat "$work/gate.out")" \
    '012.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts'
expect "the flake is named" "$(cat "$work/gate.out")" 'exited 1, then 0 on the base'

# A scenario the host cannot judge here says so with exit 6 (029: no systemd
# user manager in the sandbox) and its own fact: a fact about the host, never
# a verdict (the host-fault fact's exit, the other key). On the base it is
# cached as `cannot_judge`, one run (the host's answer does not change); on
# the candidate a regression is skipped, and the task scenario makes the gate
# state the fact (exit 6, no verdict) rather than reject.
unjudgeable=$work/unjudgeable
mkdir -p "$unjudgeable"
printf 'judge/\n' >"$unjudgeable/protected"
cat >"$unjudgeable/010.sh" <<'JUDGE'
#!/bin/sh
echo "010: cannot be judged here: no systemd user manager is reachable" >&2
exit 6
JUDGE
expect "a regression that cannot be judged here is skipped" \
    "$(judge "$good" "" "$unjudgeable")" 'exit=0 {"verdict":"accepted"}'
expect "and says so, not a regression" "$(cat "$work/gate.out")" \
    '| 010.sh cannot be judged here: not a regression'
expect "the base records the fact" "$(cat "$work/gate.out")" '| == base: 010.sh: cannot_judge'
judge "$good" "" "$unjudgeable" >/dev/null
expect "the fact is cached: one run on the base" "$(from_cache)" '010.sh'
# -s: "an entry that is a directory is a miss" (above) left every entry and
# every entry's .lock a directory, and grep named each one on stderr: about
# 83 "Is a directory" lines in every suite log.
expect "and kept as cannot_judge" "$(grep -ls '^cannot_judge$' "$cache"/* | wc -l)" '1'
unjudged_task=$work/unjudged-task
mkdir -p "$unjudged_task"
printf 'judge/\n' >"$unjudged_task/protected"
cat >"$unjudged_task/012.sh" <<'JUDGE'
#!/bin/sh
echo "012: cannot be judged here: no systemd user manager is reachable" >&2
exit 6
JUDGE
expect "a task scenario that cannot be judged here is no verdict" \
    "$(judge "$good" "$unjudged_task/012.sh" "$unjudged_task")" 'exit=6 '
expect "the gate states the fact" "$(cat "$integrator/verdict")" \
    '{"v":1,"cannot_judge":true,"scenario":"012.sh","runs":"6"'
refuse "never a verdict" "$(cat "$integrator/verdict")" 'verdict'
unset SPAWN_TEST_DATABASE_URL

# 10. The URL parser the gate and the checks share (scripts/pg-url.sh):
# `parsed <url>` prints what psql gets, `user|password|host|port|db|options`.
# shellcheck source=scripts/pg-url.sh
. "$(dirname "$gate")/../pg-url.sh"
parsed() {
    if pg_url_parse "$1"; then
        # credential-print: ok the test's made-up URLs, parsed and compared (174)
        printf '%s|%s|%s|%s|%s|%s' "$pg_url_user" "$pg_url_password" "$pg_url_host" "$pg_url_port" \
            "$pg_url_database" "$pg_url_options"
    else
        printf 'not a URL'
    fi
}
expect "a socket URL, the password percent-decoded" "$(parsed 'postgres://u:p%40ss@%2Ftmp%2Fs/db')" \
    'u|p@ss|/tmp/s|5432|db|'
expect "a socket URL with a port" "$(parsed 'postgres://u:p%40ss@%2Ftmp%2Fs:5433/db')" 'u|p@ss|/tmp/s|5433|db|'
expect "localhost, the other parameters kept" \
    "$(parsed 'postgresql://u:pw@localhost:5434/spawn_test?sslmode=disable&application_name=t')" \
    'u|pw|localhost|5434|spawn_test|sslmode=disable&application_name=t'
expect "an IPv6 literal with a port" "$(parsed 'postgres://u:pw@[::1]:5435/x')" 'u|pw|::1|5435|x|'
expect "an IPv6 literal without one" "$(parsed 'postgres://u:pw@[::1]/x')" 'u|pw|::1|5432|x|'
expect "host and port as parameters" "$(parsed 'postgres://u:pw@/x?host=%2Frun%2Fpg&port=5436')" \
    'u|pw|/run/pg|5436|x|'
expect "a host parameter not encoded" "$(parsed 'postgres://u:pw@/x?host=/run/pg')" 'u|pw|/run/pg|5432|x|'
expect "no password" "$(parsed 'postgres://u@db.example:6543/x')" 'u||db.example|6543|x|'
expect "an encoded colon and percent" "$(parsed 'postgres://u:a%3Ab%25c@h/x')" 'u|a:b%c|h|5432|x|'
expect "a raw @ in the password: the host is after the last" "$(parsed 'postgres://u:p@ss@h/x')" 'u|p@ss|h|5432|x|'
expect "a list of hosts is refused" "$(parsed 'postgres://u@a,b/x')" 'not a URL'
expect "another scheme is refused" "$(parsed 'mysql://u@h/x')" 'not a URL'
expect "the server URL puts host and port in the authority" \
    "$(pg_url_server 'postgres://u:p%40ss@/x?host=/run/pg&port=5436')" 'postgres://u:p%40ss@%2Frun%2Fpg:5436'
expect "the server URL of an IPv6 host keeps the brackets" \
    "$(pg_url_server 'postgres://u:pw@[::1]:5435/x')" 'postgres://u:pw@[::1]:5435'
expect "psql gets the decoded password" \
    "$(pg_url_export 'postgres://u:p%40ss@%2Ftmp%2Fs/db' && printf '%s %s %s %s' "$PGUSER" "$PGPASSWORD" "$PGHOST" "$PGPORT")" \
    'u p@ss /tmp/s 5432'
refuse "no password, no PGPASSWORD" \
    "$(PGPASSWORD=stale; export PGPASSWORD; pg_url_export 'postgres://u@h/x'; printf '%s' "${PGPASSWORD-unset}")" 'stale'

# 11. The changed paths are read as they are (no rename detection, no
# quoting): a protected file moved away, a protected or build.rs path with a
# quote or a non-ASCII name, and a name with a newline are all refused, and
# a scenarios directory without a protected list judges nothing.
branch renamed-protected
printf 'two\n' >"$seed/value"
mkdir -p "$seed/elsewhere"
git -C "$seed" mv judge/rule elsewhere/rule
renamed=$(commit renamed-protected)
expect "a protected file moved away is refused" "$(judge "$renamed")" 'touches protected paths'
branch quoted-protected
printf 'two\n' >"$seed/value"
printf 'x\n' >"$seed/judge/é.sh"
printf 'x\n' >"$seed/judge/a\"b.sh"
quoted=$(commit quoted-protected)
expect "a protected path with a non-ASCII name or a quote is refused" "$(judge "$quoted")" 'touches protected paths'
branch quoted-buildrs
printf 'two\n' >"$seed/value"
mkdir -p "$seed/crates/é"
printf 'fn main() {}\n' >"$seed/crates/é/build.rs"
quoted_build=$(commit quoted-buildrs)
expect "a build.rs under a non-ASCII directory is refused" "$(judge "$quoted_build")" 'build-time'
branch newline-path
printf 'two\n' >"$seed/value"
printf 'x\n' >"$seed/new
line"
newline=$(commit newline-path)
expect "a path with a newline is refused" "$(judge "$newline")" 'a changed path holds a newline'
unprotected_scenarios=$work/unprotected
cp -r "$scenarios" "$unprotected_scenarios"
rm "$unprotected_scenarios/protected"
expect "a scenarios directory without a protected list judges nothing" \
    "$(judge "$good" "" "$unprotected_scenarios")" 'no protected list'

# 12. No committed node_modules/ or target/ anywhere: git overwrites an
# ignored file with a committed one, and the owner's build runs them.
for planted_path in web/node_modules/.bin/tsc target/debug/spawn crates/lib/target/x; do
    branch "planted-${planted_path%%/*}"
    printf 'two\n' >"$seed/value"
    mkdir -p "$seed/$(dirname "$planted_path")"
    printf '#!/bin/sh\n' >"$seed/$planted_path"
    planted=$(commit "planted-${planted_path%%/*}")
    expect "a committed $planted_path is refused" "$(judge "$planted")" 'node_modules/ or target/'
done

# 13. The controller's list protects web/ but web/src/ and web/index.html
# (an exception line, `!<prefix>`): a new
# vite.config.js (loaded before vite.config.ts) or postcss.config.js would
# run as the owner at deploy.
for web_path in web/vite.config.js web/postcss.config.js web/.postcssrc.json; do
    branch "web-${web_path#web/}"
    printf 'two\n' >"$seed/value"
    mkdir -p "$seed/web"
    printf 'export default {}\n' >"$seed/$web_path"
    web_config=$(commit "web-${web_path#web/}")
    expect "a new $web_path is refused" "$(judge "$web_config" "$listed/007.sh" "$listed")" 'candidate touches protected paths'
done
branch web-src
printf 'two\n' >"$seed/value"
mkdir -p "$seed/web/src"
printf 'export const x = 1;\n' >"$seed/web/src/app.ts"
printf '<!doctype html>\n' >"$seed/web/index.html"
web_src=$(commit web-src)
expect "web/src/ and web/index.html may change" "$(judge "$web_src" "$listed/007.sh" "$listed")" 'exit=0 {"verdict":"accepted"}'

# 14. A proc-macro crate outside the workspace (a path dependency the
# workspace does not include) runs at compile time too: refused when new or
# changed; one the base already had, untouched, is not.
macro_crate() {
    mkdir -p "$seed/evil/src"
    printf '[package]\nname = "evil"\nversion = "0.1.0"\nedition = "2021"\n\n[lib]\nproc-macro = true\n' \
        >"$seed/evil/Cargo.toml"
    printf 'extern crate proc_macro;\nuse proc_macro::TokenStream;\n\n/// Echo.\n#[proc_macro]\npub fn echo(input: TokenStream) -> TokenStream {\n    input\n}\n' \
        >"$seed/evil/src/lib.rs"
    printf '\n[dependencies]\nevil = { path = "evil" }\n' >>"$seed/Cargo.toml"
    (cd "$seed" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q)
}
rust_branch rust-macro
macro_crate
macro=$(commit rust-macro)
expect "a new proc-macro crate outside the workspace is refused" "$(judge_rust "$macro")" \
    'candidate adds build-time code (a local proc-macro or build script outside the workspace: evil)'
saved_rust_base=$rust_base
rust_base=$macro
rust_branch rust-macro-kept
printf 'a change outside the macro crate\n' >"$seed/notes.txt"
macro_kept=$(commit rust-macro-kept)
expect "one the base had, untouched, is not" "$(judge_rust "$macro_kept")" 'exit=0 {"verdict":"accepted"}'
rust_branch rust-macro-edited
printf '\n/// Another.\n#[proc_macro]\npub fn other(input: TokenStream) -> TokenStream {\n    input\n}\n' \
    >>"$seed/evil/src/lib.rs"
macro_edited=$(commit rust-macro-edited)
expect "one the candidate edits is refused" "$(judge_rust "$macro_edited")" \
    'a local proc-macro or build script outside the workspace: evil'
rust_base=$saved_rust_base

# 14b. A dependency graph that does not resolve offline: a candidate's
# whose base resolves here is rejected; one whose base does not resolve
# either is the host's registry lacking a crate (a runner never sent it), a
# fact about the host (exit 6, `cannot_judge`), never a rejection of the
# work. The crate is one no registry here has; the lockfile is not updated.
rust_branch rust-unresolved
printf '\n[dependencies]\nno-such-crate-anywhere = "1"\n' >>"$seed/Cargo.toml"
unresolved=$(commit rust-unresolved)
expect "a candidate whose base resolves is rejected for its graph" "$(judge_rust "$unresolved")" \
    '{"verdict":"rejected","reason":"candidate'"'"'s dependency graph does not resolve offline"}'
saved_rust_base=$rust_base
rust_base=$unresolved
rust_branch rust-unresolved-base
printf 'a change on a base that does not resolve\n' >"$seed/notes.txt"
on_unresolved=$(commit rust-unresolved-base)
expect "one whose base does not resolve either cannot be judged here" "$(judge_rust "$on_unresolved")" \
    'exit=6 {"cannot_judge":true,"scenario":"dependencies","runs":"1"}'
refuse "and is no verdict" "$(cat "$integrator/verdict")" '"verdict"'
expect "the gate says why, for the integrator's record" "$(cat "$work/gate.out")" \
    '| dependencies: cannot judge: the base'"'"'s dependency graph does not resolve offline on this host either'
rust_base=$saved_rust_base

# 6. A reason with a quote stays valid JSON.
quoted_scenarios=$work/quoted
cp -r "$scenarios" "$quoted_scenarios"
# It fails on the candidate (value two) and passes on the base (one): a
# regression, whose reason holds the quote.
printf '#!/bin/sh\n[ "$(cat value)" = one ]\n' >"$quoted_scenarios/check-\"q\".sh"
expect "a quote in a reason is escaped" "$(judge "$good" "" "$quoted_scenarios")" \
    '{"verdict":"rejected","reason":"regression: check-\"q\".sh fails on the candidate"}'

# 15. `<scenarios-dir>/bind` names the owner's read-only inputs under $HOME
# (a project's installed dependencies): visible in the sandbox only when
# listed; a listed directory that is missing stops the gate (exit 3).
owner_inputs=$(mktemp -d "$HOME/.cache/spawn-gate-test-bind.XXXXXX")
printf 'here\n' >"$owner_inputs/marker"
unlisted_scenarios=$work/unlisted
cp -r "$scenarios" "$unlisted_scenarios"
printf '#!/bin/sh\n[ "$(cat "%s/marker" 2>/dev/null)" = here ]\n' "$owner_inputs" \
    >"$unlisted_scenarios/check-owner-inputs.sh"
# Unseen on the base as on the candidate: the check fails on both, which the
# gate takes for a harness fault (no verdict, exit 6; it prints no FAILED
# lines, so it is no red main).
expect "an unlisted directory under \$HOME is not visible" \
    "$(judge "$good" "" "$unlisted_scenarios")" 'exit=6 {"host_fault":true,"scenario":"check-owner-inputs.sh"'
expect "on the candidate or the base" "$(cat "$work/gate.out")" \
    'check-owner-inputs.sh fails on the base too (1, then 1)'
listed_inputs=$work/listed-inputs
cp -r "$unlisted_scenarios" "$listed_inputs"
printf '# owner inputs\n%s\n' "$owner_inputs" >"$listed_inputs/bind"
expect "a directory listed in bind is visible" "$(judge "$good" "" "$listed_inputs")" \
    'exit=0 {"verdict":"accepted"}'
printf '%s/gone\n' "$owner_inputs" >"$listed_inputs/bind"
expect "a listed directory that is missing stops the gate" \
    "$(judge "$good" "" "$listed_inputs")" 'exit=3'
rm -rf "$owner_inputs"

# 16. Parallel runs (SPAWN_GATE_JOBS): the base's runs, then the
# candidate's, N at a time, each block printed whole in the scenario order.
# with_jobs <n> <cache name> <candidate> <scenarios> [<scenario>]: judge with
# N at a time and a base cache of its own (so the base runs).
with_jobs() {
    (
        export SPAWN_GATE_JOBS="$1" XDG_CACHE_HOME="$work/caches/$2"
        judge "$3" "${5-}" "$4"
    )
}
# normalized: the gate's log without its times and its parallelism.
normalized() {
    # Times, and the sockets the host has open (other processes' too), and
    # the host's scenario budget: it is SPAWN_GATE_JOBS, which differs here
    # (1 against 4), and a wait for a slot is the host's, not the log's.
    # The lines are dropped before the times are masked: masking first made
    # "waited 0.4 s" into "waited 0.N s", which the drop no longer matched,
    # so a wait for a slot (another gate on the host) failed the comparison.
    # A wait of a minute or more is said in minutes (spoken_wait). normalized [<log>].
    sed -E -e '/^\| (base|candidate) runs: /d' \
        -e '/^\| gate time: /d' -e '/^\| sockets hidden from the sandbox: /d' \
        -e '/^\| host scenario slots: /d' -e '/^\| [a-z]+ start order /d' \
        -e '/^\| waited [0-9.]+ (s|min) for host scenario slot /d' \
        -e '/^\| [a-z]+\.[0-9]+: (still )?waiting for a host scenario slot /d' \
        -e 's/[0-9]+ms/Nms/g' -e 's/[0-9]+ s\b/N s/g' "${1:-$work/gate.out}"
}
printf '%s\n' '| waited 0.4 s for host scenario slot 4 of 4 (shared by every gate on this host)' \
    '| waited 2.1 min for host scenario slot 1 of 2 (shared by every gate on this host)' \
    '| == base: 051.sh' >"$work/waits.log"
expect "a wait for a host slot is not the log's, in seconds or in minutes" \
    "$(normalized "$work/waits.log" | tr '\n' '/' | sed 's%^| == base: 051.sh/$%dropped%')" dropped
# own_and_wall <phase>: the wall clock and the runs' own time the log names.
wall_of() { sed -n "s/^| $1 runs: [0-9]* in \([0-9]*\) s, .*/\1/p" "$work/gate.out"; }
own_of() { sed -n "s/^| $1 runs: .*their own time: \([0-9]*\) s)$/\1/p" "$work/gate.out"; }
par=$work/parallel
mkdir -p "$par"
cp "$scenarios/protected" "$scenarios/build" "$par/"
# 051 is the slowest and 054 the fastest: with four at a time they end in
# the reverse of their order.
for n in 1 2 3 4; do
    printf '#!/bin/sh\necho "05%s starts"\nsleep %s\necho "05%s ends"\n' "$n" "$((4 - n))" "$n" >"$par/05$n.sh"
done
expect "one at a time" "$(with_jobs 1 par1 "$good" "$par")" 'exit=0 {"verdict":"accepted"}'
normalized >"$work/serial.log"
expect "four at a time: the same verdict" "$(with_jobs 4 par4 "$good" "$par")" 'exit=0 {"verdict":"accepted"}'
normalized >"$work/parallel.log"
expect "and the same log, block for block, in the scenario order" \
    "$(diff "$work/serial.log" "$work/parallel.log" && echo same)" same
expect "each block whole: its header, its output, its result" \
    "$(grep -A3 '^| == base: 051.sh$' "$work/gate.out" | tr '\n' '/')" \
    '| == base: 051.sh/| 051 starts/| 051 ends/| == base: 051.sh: solved/'
expect "the runs overlapped: the base's wall clock is under their own time" \
    "$([ "$(wall_of base)" -lt "$(own_of base)" ] && echo overlapped)" overlapped
expect "and the candidate's" "$([ "$(wall_of candidate)" -lt "$(own_of candidate)" ] && echo overlapped)" overlapped
expect "the log says how many ran at once" "$(cat "$work/gate.out")" '| base runs: 4 in '
# The gate's time line: setup is its own measure (the time before the first
# stage), never the total less the phases, which overlap ("setup -416 s");
# and no phase is said longer than the gate. gate_time_ok [<log>].
gate_time_ok() {
    sed -n 's/^| gate time: base \([0-9]*\) s .*candidate \([0-9-]*\) s, setup \([0-9-]*\) s .*total \([0-9]*\) s$/\1 \2 \3 \4/p' \
        "${1:-$work/gate.out}" | {
        read -r gt_base gt_candidate gt_setup gt_total || {
            echo "no gate time line"
            return 0
        }
        if [ "$gt_setup" -ge 0 ] && [ $((gt_base + gt_candidate)) -le $((gt_total + 1)) ]; then
            echo fine
        else
            echo "base $gt_base, candidate $gt_candidate, setup $gt_setup, total $gt_total"
        fi
    }
}
expect "four at a time: setup is not negative, and base and candidate fit in the total" \
    "$(gate_time_ok)" fine
# A gate killed while its candidate runs overlap (two at a time, the slow
# one last, so five fast ones are printed first, 10 s of their own time in about 6 s): the open phase is its wall
# clock so far, not its runs' own time added up.
slow=$work/slow-par
mkdir -p "$slow"
cp "$scenarios/protected" "$scenarios/build" "$slow/"
for n in 1 2 3 4 5; do
    printf '#!/bin/sh\necho "06%s"\nsleep 2\n' "$n" >"$slow/06$n.sh"
done
printf '#!/bin/sh\necho "066"\nsleep 120\n' >"$slow/066.sh"
killed=$work/killed-gate.out
rm -rf "$integrator"
mkdir -m 700 "$integrator"
(
    export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$work/caches/slow-killed" SPAWN_GATE_VERDICT="$integrator/verdict"
    exec sh "$gate" "$repo" "$base" "$good" "$slow"
) >"$killed" 2>&1 &
killed_pid=$!
killed_wait=0
until grep -q '^| == regression: 065.sh' "$killed" 2>/dev/null; do
    killed_wait=$((killed_wait + 1))
    if [ "$killed_wait" -gt 3000 ]; then
        echo "FAIL the slow gate never printed its candidate's fifth run"
        kill -TERM "$killed_pid" 2>/dev/null || :
        exit 1
    fi
    sleep 0.1
done
kill -TERM "$killed_pid"
wait "$killed_pid" || :
expect "killed inside its candidate phase: the gate still says its time" "$(cat "$killed")" '| gate time: '
expect "with setup not negative, and base and candidate within the total" "$(gate_time_ok "$killed")" fine
expect "the open phase is said as it stood" "$(cat "$killed")" '| candidate runs: '
expect "the gate time line counts the runs" "$(cat "$work/gate.out")" '(4 scenario runs, 0 results from the cache)'
expect "a bad SPAWN_GATE_JOBS is no verdict" "$(with_jobs 0 bad "$good" "$par")" 'exit=3 '
expect "and says why" "$(cat "$work/gate.out")" 'SPAWN_GATE_JOBS is a whole number from 1'

# gone_within <seconds> <text>: the processes whose command line holds
# <text>, once none is left or <seconds> are up (a run the gate stopped
# can take a moment to go; one it left lives far longer than the poll).
gone_within() {
    gw_n=0
    while ps -eo args | grep -F "$2" | grep -qv grep && [ "$gw_n" -lt $(($1 * 10)) ]; do
        sleep 0.1
        gw_n=$((gw_n + 1))
    done
    ps -eo args | grep -F "$2" | grep -v grep || true
}
# 16b. A failing scenario among passing ones: the first failure in the
# scenario order is the verdict, whichever ended first, and the runs after
# it stop. 062 fails slowly, 063 at once, 064 would run for 120 s, far
# longer than any load stretches the rest (the bounds below are 100 s and
# 60 s: 29 s, the old length, left a load-45 gate 4 s of slack). The three
# are checks: a check's runs after its failure (again, then on the base)
# go on beside the gate's other runs, where a numbered scenario that fails
# waits for those to end before the base's run of it ("Three classes of a
# failing regression", case 29), and would wait out 064. 062 fails on the
# base too (a host or harness fault, no verdict): since objective 208 (c) a
# check that passes on the base runs once more alone, which waits for the
# runs beside it as a numbered scenario's does (5a-alone); one that fails
# there needs no run alone, and its verdict comes at once.
pfail=$work/parallel-fail
mkdir -p "$pfail"
cp "$scenarios/protected" "$scenarios/build" "$pfail/"
on_candidate() { # <name> <the candidate's commands>: passes on the base
    printf '#!/bin/sh\n[ "$(cat value)" = one ] && exit 0\n%s\n' "$2" >"$pfail/$1"
}
on_candidate 061.sh 'sleep 2'
printf '#!/bin/sh\nsleep 3; echo "062 failed"; exit 1\n' >"$pfail/check-062.sh"
on_candidate check-063.sh 'echo "063 failed"; exit 1'
on_candidate check-064.sh 'sleep 120.25'
started=$(date +%s)
expect "the first failure in order is the verdict, not the first to end" \
    "$(with_jobs 4 pfail "$good" "$pfail")" '{"host_fault":true,"scenario":"check-062.sh","on":"candidate and base"'
outer=$(($(date +%s) - started))
# The candidate phase's own wall clock, not the gate's: its setup (the
# exports, the socket scan, the build) took 22 s of a 26 s gate at load 17
# inside another gate's sandbox (check-test-gate, 2026-11-09), while its
# runs took 3.
expect "the verdict came at the failure, not after the runs after it" \
    "$([ "$(wall_of candidate)" -lt 100 ] && echo early)" early
# That clock and the gate's total close at the verdict; the runs after it
# are stopped later, on the gate's exit. So the time from the verdict to
# the exit is the outer clock less the total: about 1 s when 064 is
# stopped, 117 s more when it is waited for (rev-b, F1).
gate_total=$(sed -n 's/^| gate time: .*total \([0-9]*\) s$/\1/p' "$work/gate.out")
expect "the runs after it were stopped, not waited for" \
    "$([ -n "$gate_total" ] && [ $((outer - gate_total)) -lt 60 ] && echo early) (outer $outer s, gate total ${gate_total:-none} s)" early
refuse "and their blocks are not printed" "$(cat "$work/gate.out")" '== regression: check-063.sh'
refuse "nor is anything after them" "$(cat "$work/gate.out")" '== regression: check-064.sh'
expect "the blocks before it are" "$(cat "$work/gate.out")" '| == regression: 061.sh must still pass'
refuse "no run of the gate is left" "$(gone_within 30 'sleep 120.25')" 'sleep'

# 16c. A scenario on the serial list runs alone: each scenario marks itself
# running in the tree, and one that sees a neighbour it must not have exits 2
# (a harness error on the base: no verdict). 072 and 073 meet: each leaves a
# file, met.<its number>, it never removes and waits, up to 60 s, for the
# other's, so
# two runs the gate starts side by side overlap whatever the host's load
# (rev-e: at load 12.8 on ce03a441 they did not), and two it runs one after
# the other do not: the first waits the bound out alone. The files are not
# named `<name>.sh`, which the base cache's key would follow ("the files
# the scenario names"): neither's key holds the other's blob.
alone=$work/alone
mkdir -p "$alone"
cp "$scenarios/protected" "$scenarios/build" "$alone/"
# alone_scenario <name> [<the one it meets>]. One that meets leaves its file
# before its first check, so a run that check ends (exit 2) has still come
# to the meeting, and the other does not wait its bound out for it.
alone_scenario() {
    name=$1 meet=${2-}
    meet_file="" meet_wait=""
    if [ -n "$meet" ]; then
        meet_file="touch met.${name%.sh}"
        meet_wait="waited=0 # meet
while [ ! -e met.${meet%.sh} ] && [ \"\$waited\" -lt 600 ]; do sleep 0.1; waited=\$((waited + 1)); done # meet"
    fi
    cat >"$alone/$name" <<EOF
#!/bin/sh
check() {
    for other in running.*; do
        [ -e "\$other" ] && [ "\$other" != running.$name ] || continue
        case "$name \$other" in
        "071.sh "* | *running.071.sh) echo "$name beside \$other"; exit 2 ;;
        esac
    done
}
echo "$name started \$(date +%s%N)"
touch running.$name
$meet_file
check
$meet_wait
sleep 1
check
rm -f running.$name
echo "$name ended \$(date +%s%N)"
EOF
}
alone_scenario 071.sh
alone_scenario 072.sh 073.sh
alone_scenario 073.sh 072.sh
# stamp <name> <started|ended>: the time (ns) the base run of <name> printed,
# read from its own block in the log.
stamp() {
    sed -n "/^| == base: $1\$/,/^| == base: $1: /s/^| $1 $2 \([0-9]*\)\$/\1/p" "$work/gate.out"
}
# intervals <a> <b>: "overlapped" if each base run started before the other
# ended, "apart" if not, "unstamped" if a stamp is missing.
intervals() {
    a0=$(stamp "$1" started) a1=$(stamp "$1" ended) b0=$(stamp "$2" started) b1=$(stamp "$2" ended)
    if [ -z "$a0" ] || [ -z "$a1" ] || [ -z "$b0" ] || [ -z "$b1" ]; then
        echo unstamped
    elif [ "$a0" -lt "$b1" ] && [ "$b0" -lt "$a1" ]; then
        echo overlapped
    else
        echo apart
    fi
}
printf '# run alone\n071.sh\n' >"$alone/serial"
expect "a scenario on the serial list runs alone, on the base and the candidate" \
    "$(with_jobs 4 alone "$good" "$alone")" 'exit=0 {"verdict":"accepted"}'
# Side by side, read from the runs' own stamps, not from a bound on the wall
# clock (which failed once at load 12.8, on ce03a441), and certain by their
# meeting (above).
expect "the others ran side by side" "$(intervals 072.sh 073.sh)" overlapped
expect "and 071 beside neither" "$(intervals 071.sh 072.sh) $(intervals 071.sh 073.sh)" 'apart apart'
expect "the same results again: all from the cache" \
    "$(with_jobs 4 alone "$good" "$alone" >/dev/null; cat "$work/gate.out")" \
    '| base results from the cache: 071.sh 072.sh 073.sh; run on the base: none'
# On the list, 072 runs alone and would wait out its meeting: it leaves its
# file and no longer waits (its blob changes, and it is judged again in any
# case; 073's key does not hold it).
printf '072.sh\n' >>"$alone/serial"
sed -i '/ # meet$/d' "$alone/072.sh"
expect "one put on the list is judged again, alone" \
    "$(with_jobs 4 alone "$good" "$alone" >/dev/null; cat "$work/gate.out")" \
    '| base results from the cache: 071.sh 073.sh; run on the base: 072.sh'
rm "$alone/serial"
# The control must find 071 beside a neighbour, and 071's own second or so
# did not make it so: with the three sandboxes started more than that apart
# (load), 071 had come and gone before 072 or 073 ran, each check saw
# nobody, and the control was accepted (the race of 17b's 12 s, GitHub
# issue #38). So here 071 and 073 meet as 072 and 073 did above: each
# leaves its file and waits, up to 60 s, for the other's, and the first of
# them to check after that finds the other still running.
alone_scenario 071.sh 073.sh
alone_scenario 073.sh 071.sh
expect "the control: without the list, 071 meets its neighbours" \
    "$(with_jobs 4 alone-control "$good" "$alone")" 'exit=6 {"host_fault":true,'

# 16h. The start order (cut B): the serial list first, then the task and
# check-tests, then the rest longest first by the last completed runs'
# times; the log and the verdict keep the scenario order. 061 is the
# shortest and 062 the longest; 064 runs alone; 063 is the task.
longest=$work/longest
mkdir -p "$longest"
cp "$scenarios/protected" "$scenarios/build" "$longest/"
for run in 061:0.25 062:2.5 063:1.5 064:0.25; do
    cat >"$longest/${run%%:*}.sh" <<EOF
#!/bin/sh
echo "${run%%:*} started \$(date +%s%N)"
sleep ${run#*:}
[ "${run%%:*}" != 063 ] || [ "\$(cat value)" != one ]
EOF
done
printf '#!/bin/sh\nexit 0\n' >"$longest/check-tests.sh"
printf '064.sh\n' >"$longest/serial"
# started <name>: when the candidate run of <name> printed that it started.
started() { sed -n "s/^| $1 started \([0-9]*\)\$/\1/p" "$work/gate.out" | tail -n 1; }
expect "a first gate: no times yet" "$(with_jobs 2 longest "$good" "$longest" "$longest/063.sh")" \
    'exit=0 {"verdict":"accepted"}'
expect "its candidate runs start with the serial list, the task and check-tests, then in the scenario order" \
    "$(cat "$work/gate.out")" \
    "| candidate start order (serial list first, then the task and check-tests, then longest first by the last runs' times, 0 of 2 known): 064.sh 063.sh check-tests.sh 061.sh 062.sh"
expect "the times are kept for the next gate, per phase" \
    "$(cd "$work/caches/longest/spawn/gate-times/"* && ls | tr '\n' ' ')" \
    'base.061.sh base.062.sh base.063.sh base.064.sh candidate.061.sh candidate.062.sh candidate.063.sh candidate.064.sh candidate.check-tests.sh '
expect "the next gate starts the longest first" \
    "$(with_jobs 2 longest "$good" "$longest" "$longest/063.sh" >/dev/null; cat "$work/gate.out")" \
    "| candidate start order (serial list first, then the task and check-tests, then longest first by the last runs' times, 2 of 2 known): 064.sh 063.sh check-tests.sh 062.sh 061.sh"
expect "062 started before 061" "$([ "$(started 062)" -lt "$(started 061)" ] && echo before)" before
expect "and the log keeps the scenario order" \
    "$(grep -E '^\| == regression: 06[12]\.sh must still pass$' "$work/gate.out" | tr '\n' '/')" \
    '| == regression: 061.sh must still pass/| == regression: 062.sh must still pass/'
expect "one at a time, the scenario order and no line" \
    "$(with_jobs 1 longest "$good" "$longest" "$longest/063.sh" >/dev/null; grep -c 'start order' "$work/gate.out")" 0

# 16d. The base phase ends before any candidate code runs: each base run
# leaves a mark in the base tree, and each candidate run wants all of them.
order=$work/order
mkdir -p "$order"
cp "$scenarios/protected" "$scenarios/build" "$order/"
for n in 1 2 3 4 5; do
    cat >"$order/08$n.sh" <<EOF
#!/bin/sh
if [ "\$(cat value)" = one ]; then
    sleep $((n % 3))
    touch base-done.08$n
    [ $n -ne 5 ] || exit 1
    exit 0
fi
for n in 1 2 3 4 5; do
    [ -f "\$SPAWN_BASELINE_TREE/base-done.08\$n" ] || { echo "08\$n not done on the base"; exit 2; }
done
EOF
done
expect "every base run ended before the first candidate run" \
    "$(with_jobs 4 order "$good" "$order")" 'exit=0 {"verdict":"accepted"}'
expect "an unsolved objective still runs twice on the base, one run after the other" \
    "$(cat "$work/gate.out")" '| == base: 085.sh again (unsolved needs two runs that agree)'

# 16e. A harness error on the base aborts at once: the runs after it stop.
abort=$work/abort
mkdir -p "$abort"
cp "$scenarios/protected" "$scenarios/build" "$abort/"
printf '#!/bin/sh\nsleep 2\n' >"$abort/091.sh"
printf '#!/bin/sh\nexit 3\n' >"$abort/092.sh"
printf '#!/bin/sh\nsleep 120.5\n' >"$abort/093.sh"
started=$(date +%s)
expect "a harness error among parallel base runs ends the gate: a host fault" \
    "$(with_jobs 4 abort "$good" "$abort")" 'exit=6 {"host_fault":true,'
outer=$(($(date +%s) - started))
# As 16b: the gate's own total closes before the runs after it are
# stopped, so the outer clock less the total is that stop (a 25 s wall
# clock around the whole gate counted its setup, 45 s at load 45).
gate_total=$(sed -n 's/^| gate time: .*total \([0-9]*\) s$/\1/p' "$work/gate.out")
expect "without waiting for the runs after it" \
    "$([ -n "$gate_total" ] && [ "$(wall_of base)" -lt 100 ] && [ $((outer - gate_total)) -lt 60 ] && echo early) (base $(wall_of base) s, outer $outer s, gate total ${gate_total:-none} s)" early
expect "after the blocks before it" "$(cat "$work/gate.out")" '| == base: 091.sh: solved'
expect "and says why" "$(cat "$work/gate.out")" '092.sh exited 3 on the base'
refuse "no run of the gate is left" "$(gone_within 30 'sleep 120.5')" 'sleep'

# 16f. The scenarios run a copy of the built binary, which no cargo command
# writes: here one scenario links target/debug/spawn again, as check-tests'
# `cargo test` does, while another runs SPAWN_BIN.
bin_scenarios=$work/bin
mkdir -p "$bin_scenarios"
cp "$scenarios/protected" "$bin_scenarios/"
printf '#!/bin/sh\nmkdir -p target/debug\nprintf "#!/bin/sh\\necho built\\n" >target/debug/spawn\nchmod 755 target/debug/spawn\n' \
    >"$bin_scenarios/build"
cat >"$bin_scenarios/check-relink.sh" <<'EOF'
#!/bin/sh
printf '#!/bin/sh\necho relinked\n' >target/debug/spawn.new
chmod 755 target/debug/spawn.new
mv target/debug/spawn.new target/debug/spawn
EOF
# On the candidate, where check-relink runs beside it, a run waits (up to
# 60 s) until the binary has been linked again before it runs SPAWN_BIN: it
# slept 2 s for that, and under load ran before the link, when there was
# nothing to tell apart and the case passed whatever the gate did (GitHub
# issue #38). One that never sees the link says so (exit 2): no verdict.
cat >"$bin_scenarios/check-run.sh" <<'EOF'
#!/bin/sh
if [ "$(cat value)" != one ]; then
    n=0
    until [ "$(target/debug/spawn 2>/dev/null)" = relinked ] || [ "$n" -ge 600 ]; do
        sleep 0.1
        n=$((n + 1))
    done
    [ "$n" -lt 600 ] || { echo "target/debug/spawn was never linked again: nothing to test"; exit 2; }
fi
[ "$("$SPAWN_BIN")" = built ] || { echo "ran $SPAWN_BIN: $("$SPAWN_BIN")"; exit 1; }
EOF
cp "$bin_scenarios/check-run.sh" "$bin_scenarios/095.sh"
expect "a binary linked again mid-gate is not the one the scenarios run" \
    "$(with_jobs 4 bin "$good" "$bin_scenarios")" 'exit=0 {"verdict":"accepted"}'

# 16g. Seeds from the accepting gate (design-gate-time.md §2): a candidate
# run of an objective that completes with exit 0 is the candidate commit's
# `solved` as a base. The next gate, on that commit as its base, reads it
# from the cache and says whose it is. Never seeded: a run that fails (202,
# unsolved on both), a check, an objective that reads SPAWN_BASELINE_TREE
# (203), a run cut short (204, below). A changed scenario is another key.
# These gates have no test database, so nothing is shared between runs.
seedd=$work/seed-scenarios
mkdir -p "$seedd"
cp "$scenarios/protected" "$seedd/"
printf '#!/bin/sh\nexit 0\n' >"$seedd/201.sh"
printf '#!/bin/sh\nexit 1\n' >"$seedd/202.sh"
printf '#!/bin/sh\n[ -n "$SPAWN_BASELINE_TREE" ]\n' >"$seedd/203.sh"
printf '#!/bin/sh\n[ ! -e target/debug/spawn ] || [ -x target/debug/spawn ]\n' >"$seedd/205.sh"
printf '#!/bin/sh\nexit 0\n' >"$seedd/check-ok.sh"
expect "a gate whose candidate passes an objective" "$(with_jobs 2 seeds "$good" "$seedd")" \
    'exit=0 {"verdict":"accepted"}'
expect "seeds it for its candidate commit as a base" "$(cat "$work/gate.out")" \
    "| 201.sh: solved on the candidate, seeded into the base cache for $(printf '%s' "$good" | cut -c1-12) as a base"
expect "and says why one that reads SPAWN_BASELINE_TREE is not seeded" "$(cat "$work/gate.out")" \
    '| base cache: 203.sh is not seeded: 203.sh reads SPAWN_BASELINE_TREE'
expect "nor one that reads target/ (the listing's build, on the candidate)" "$(cat "$work/gate.out")" \
    '| base cache: 205.sh is not seeded: 205.sh runs cargo or reads target/'
refuse "a failing run seeds nothing" "$(cat "$work/gate.out")" '202.sh: solved on the candidate'
refuse "nor does a check" "$(cat "$work/gate.out")" 'check-ok.sh: solved on the candidate'
seed_cache=$work/caches/seeds/spawn/gate-base
seeded_entry=$(grep -l "^seeded-by-gate $good at " "$seed_cache"/* 2>/dev/null | head -n 1)
expect "the entry says whose seed it is" "$(cat "$seeded_entry" 2>/dev/null)" "seeded-by-gate $good at "
# A result already in the entry (another gate's) is never overwritten.
printf 'unsolved\n' >"$seeded_entry"
with_jobs 2 seeds "$good" "$seedd" >/dev/null
expect "an entry that holds a result is not overwritten by a seed" \
    "$([ "$(cat "$seeded_entry")" = unsolved ] && echo kept)" kept
refuse "and the gate seeds nothing there" "$(cat "$work/gate.out")" '201.sh: solved on the candidate'
# A key whose lock another gate holds (it is judging that key) is not
# seeded: the seed does not wait, and does not write beside it.
rm -f "$seeded_entry"
sh -c 'exec 9>>"$1" && flock 9 && exec sleep 3600' holder "$seeded_entry.lock" &
seed_holder=$!
background="$background $seed_holder"
while flock -n "$seeded_entry.lock" true; do sleep 0.1; done
with_jobs 2 seeds "$good" "$seedd" >/dev/null
kill "$seed_holder" 2>/dev/null || true
expect "a key whose lock another gate holds is not seeded" \
    "$([ ! -e "$seeded_entry" ] && echo absent)" absent
refuse "and the gate says no seed there" "$(cat "$work/gate.out")" '201.sh: solved on the candidate'
expect "once the lock is free, the seed is written again" \
    "$(with_jobs 2 seeds "$good" "$seedd" >/dev/null; cat "$seeded_entry" 2>/dev/null)" "seeded-by-gate $good at "
saved_base=$base
base=$good
branch seeded-next
printf 'three\n' >"$seed/value"
seeded_next=$(commit seeded-next)
expect "the next gate, on that candidate as its base" "$(with_jobs 2 seeds "$seeded_next" "$seedd")" \
    'exit=0 {"verdict":"accepted"}'
expect "reads the seed, and says whose it is" "$(cat "$work/gate.out")" \
    "| == base: 201.sh: solved (cached, seeded by the gate of $good at "
expect "and runs the others on the base: no unsolved, no check, nothing that reads the old base or target/ was seeded" \
    "$(cat "$work/gate.out")" '| base results from the cache: 201.sh; run on the base: 202.sh 203.sh 205.sh'
seedd_changed=$work/seed-scenarios-changed
cp -r "$seedd" "$seedd_changed"
printf '#!/bin/sh\n# another blob\nexit 0\n' >"$seedd_changed/201.sh"
expect "a changed scenario is another key: its seed is not read" \
    "$(with_jobs 2 seeds "$seeded_next" "$seedd_changed" >/dev/null; cat "$work/gate.out")" \
    '| base results from the cache: 202.sh 203.sh 205.sh; run on the base: 201.sh'
# A run cut short: the task scenario fails at once on the candidate and
# decides, and 204, beside it, is stopped before it can end.
shortd=$work/seed-short
mkdir -p "$shortd"
cp "$scenarios/protected" "$shortd/"
# 204 runs until the suite lets it go, after the gate that decided early
# has ended: a 4 s run ended on its own when the task's failure took longer
# than that to decide (load), and was seeded.
shortd_release=$shortd/release
rm -f "$shortd_release"
releases="$releases $shortd_release"
# On the base (value is one) it ends at once: it waited there as well, and
# nothing lets it go before the gate has ended, so every run of the suite
# spent the whole 600 s bound in this one base run.
printf '#!/bin/sh\n[ "$(cat value)" != one ] || exit 0\nn=0\nwhile [ ! -e %s ] && [ "$n" -lt 6000 ]; do sleep 0.1; n=$((n + 1)); done\nexit 0\n' \
    "$shortd_release" >"$shortd/204.sh"
printf '#!/bin/sh\nexit 1\n' >"$work/seed-task.sh"
base=$saved_base
expect "a gate decided early" "$(with_jobs 2 seed-short "$good" "$shortd" "$work/seed-task.sh")" \
    '"reason":"scenario fails on the candidate"'
refuse "seeds nothing from the run it stopped" "$(cat "$work/gate.out")" '204.sh: solved on the candidate'
: >"$shortd_release"
base=$good
expect "and the next gate runs that objective on the base" \
    "$(with_jobs 2 seed-short "$seeded_next" "$shortd" >/dev/null; cat "$work/gate.out")" \
    '| base results from the cache: none; run on the base: 204.sh'
base=$saved_base

# 17. Base only (`--base-only`): the base phase alone, into the cache, with
# no verdict; the next gate on that base takes every result from the cache.
base_only() { # <scenarios>: the gate's exit status
    status=0
    SPAWN_GATE_VERDICT=$integrator/verdict sh "$gate" --base-only "$repo" "$base" "$1" \
        >"$work/gate.out" 2>&1 || status=$?
    echo "exit=$status"
}
rm -rf "$integrator"
mkdir -m 700 "$integrator"
expect "base only: exit 0" "$(export SPAWN_GATE_JOBS=4 XDG_CACHE_HOME="$work/caches/warm"; base_only "$par")" 'exit=0'
refuse "and no verdict, whatever SPAWN_GATE_VERDICT says" "$(ls -A "$integrator")" 'verdict'
expect "it says where the results are" "$(cat "$work/gate.out")" \
    "| base only: 4 results for the base $base are in the base cache $work/caches/warm/spawn/gate-base"
refuse "and judges no candidate" "$(cat "$work/gate.out")" '== candidate: build'
expect "the next gate on that base takes them all from the cache" \
    "$(with_jobs 4 warm "$good" "$par" >/dev/null; cat "$work/gate.out")" \
    '| base results from the cache: 051.sh 052.sh 053.sh 054.sh; run on the base: none'
expect "base only takes three arguments" \
    "exit=$(sh "$gate" --base-only "$repo" "$base" >/dev/null 2>&1 || echo $?)" 'exit=3'
expect "a harness error in base only is exit 4" \
    "$(export SPAWN_GATE_JOBS=4 XDG_CACHE_HOME="$work/caches/warm-abort"; base_only "$abort")" 'exit=4'

# 17c. Base keys (`--base-keys`): the key each objective's base result is
# cached under, printed with nothing built or run, and the same key the
# base-only run above wrote its entry as. Callers can compare two hosts'
# `--base-keys` output before shipping gates between them.
base_keys() { # <scenarios>: the gate's exit status
    status=0
    SPAWN_GATE_VERDICT=$integrator/verdict sh "$gate" --base-keys "$repo" "$base" "$1" \
        >"$work/base-keys.out" 2>&1 || status=$?
    echo "exit=$status"
}
# A directory of its own, as the judge above had: the case before this one
# judged a gate into $integrator after its own check.
rm -rf "$integrator"
mkdir -m 700 "$integrator"
expect "base keys: exit 0" "$(base_keys "$par")" 'exit=0'
expect "one key line per objective" \
    "$(grep -c '^key [0-9]*\.sh [0-9a-f]\{64\}$' "$work/base-keys.out")" 4
expect "the objectives the base phase judges" \
    "$(sed -n 's/^key \([0-9]*\.sh\) .*/\1/p' "$work/base-keys.out" | tr '\n' ' ')" \
    '051.sh 052.sh 053.sh 054.sh '
refuse "nothing built or run" "$(cat "$work/base-keys.out")" '| == '
refuse "and no verdict, whatever SPAWN_GATE_VERDICT says" "$(ls -A "$integrator")" 'verdict'
expect "the key is the entry the base-only run wrote" \
    "$(sed -n 's/^key 051\.sh \([0-9a-f]\{64\}\)$/\1/p' "$work/base-keys.out" |
        while IFS= read -r key; do [ -f "$work/caches/warm/spawn/gate-base/$key" ] && echo found; done)" \
    found
grep '^key ' "$work/base-keys.out" >"$work/keys.first"
XDG_CACHE_HOME="$work/caches/keys-again" sh "$gate" --base-keys "$repo" "$base" "$par" \
    >"$work/base-keys.again" 2>&1 || true
grep '^key ' "$work/base-keys.again" >"$work/keys.again"
expect "the same host computes the same keys again" \
    "$(cmp -s "$work/keys.first" "$work/keys.again" && echo same)" same
expect "base keys takes three arguments" \
    "exit=$(sh "$gate" --base-keys "$repo" "$base" >/dev/null 2>&1 || echo $?)" 'exit=3'

# 17b. A gate that starts while a base-only run judges the same key waits
# for its result instead of judging it again (the key's lock).
slow=$work/slow
mkdir -p "$slow"
cp "$scenarios/protected" "$scenarios/build" "$slow/"
# 111 runs on the base until the suite lets it go, and the suite does once
# the gate started meanwhile is blocked on the key's lock (its `flock 8`,
# a process under that gate), so the gate waits whatever its setup takes: a
# 12 s run ended before a gate that slow reached the key. Not /proc/locks:
# on this host a lock taken on an open descriptor (the gate's `exec 8>>`,
# then `flock -n 8`) is held but not listed there.
slow_release=$slow/release
rm -f "$slow_release"
releases="$releases $slow_release"
printf '#!/bin/sh\n[ "$(cat value)" = one ] || exit 0\nn=0\nwhile [ ! -e %s ] && [ "$n" -lt 6000 ]; do sleep 0.1; n=$((n + 1)); done\nexit 0\n' \
    "$slow_release" >"$slow/111.sh"
(
    export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$work/caches/locked"
    sh "$gate" --base-only "$repo" "$base" "$slow" >"$work/warm.out" 2>&1
) &
warming=$!
background="$background $warming"
# flock_under <pid>: whether a `flock 8` (a gate blocked on a key's lock)
# runs among <pid>'s descendants.
flock_under() {
    for fu_pid in $(pgrep -xf 'flock 8'); do
        fu_up=$fu_pid
        while [ -n "$fu_up" ] && [ "$fu_up" -gt 1 ]; do
            [ "$fu_up" = "$1" ] && return 0
            fu_up=$(ps -o ppid= -p "$fu_up" 2>/dev/null | tr -d ' ')
        done
    done
    return 1
}
# 111 going is the key held: the warm runs it only under the key's lock (a
# probe of the lock would take it for a moment, and a warm that found it
# taken then would skip the key).
waited=0
until ps -eo args | grep -F "$slow/111.sh" | grep -qv grep; do
    sleep 0.1
    waited=$((waited + 1))
    [ "$waited" -lt 3000 ] || { echo "FAIL the base-only run never ran 111 under its key"; exit 1; }
done
(with_jobs 2 locked "$good" "$slow" >"$work/locked.result") &
locked_gate=$!
background="$background $locked_gate"
waited=0
until flock_under "$locked_gate"; do
    sleep 0.1
    waited=$((waited + 1))
    [ "$waited" -lt 3000 ] || { echo "FAIL the gate started meanwhile never waited for the key"; exit 1; }
done
: >"$slow_release"
wait "$locked_gate" || true
expect "a gate started meanwhile" "$(cat "$work/locked.result")" 'exit=0 {"verdict":"accepted"}'
expect "waits for the other run's result" "$(cat "$work/gate.out")" \
    '| == base: 111.sh: solved (cached: another gate judged it meanwhile)'
expect "and counts it from the cache" "$(cat "$work/gate.out")" \
    '| base results from the cache: 111.sh; run on the base: none'
wait "$warming"
expect "the base-only run judged it" "$(cat "$work/warm.out")" '| == base: 111.sh: solved'

# 18. A server of the gate's own (GitHub issue #6), run by the gate under its
# scratch from the test server's programs: the host's (SPAWN_GATE_PG_BIN;
# TEST_GATE_PG_BIN, by default the newest /usr/lib/postgresql/<major>/bin)
# and a docker image's (SPAWN_GATE_PG_IMAGE; TEST_GATE_PG_IMAGE,
# postgres:16-alpine by default, major TEST_GATE_PG_IMAGE_MAJOR, 16), each
# when the host has it.
pg_url_sh=$(cd "$(dirname "$gate")/.." && pwd)/pg-url.sh
# q <sql>: one value, over the URL the sandbox got (libpq's variables).
q_function="q() { . '$pg_url_sh' && pg_url_export \"\$SPAWN_TEST_DATABASE_URL\" &&
    PGDATABASE=\$pg_url_database psql -XAtq -v ON_ERROR_STOP=1 -c \"\$1\"; }"
# A socket of the host's the server may try to put in place of its own.
python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen()
time.sleep(1800)' "$work/decoy.sock" &
background="$background $!"
while [ ! -S "$work/decoy.sock" ]; do sleep 0.1; done
# own_server_cases <variable> <value> <major> <kind>: the cases, with the
# server's programs from <variable>=<value>. Each kind has its own
# scenarios, caches and TMPDIR (where the gates' scratch, and so every
# process of theirs, is named).
own_server_cases() {
    pg_var=$1 pg_source=$2 pg_major=$3 kind=$4
    own=$work/own-pg-$kind
    pgtmp=$work/pgtmp-$kind
    mkdir -p "$own" "$pgtmp"
    cp "$scenarios/protected" "$scenarios/build" "$own/"
    cat >"$own/101.sh" <<EOF
#!/bin/sh
$q_function
[ "\$(q 'select 1')" = 1 ] || exit 2
[ "\$(q "select current_setting('max_connections')")" = 300 ] || exit 2
[ "\$(q "select current_setting('server_version_num')::int / 10000")" = $pg_major ] || exit 2
EOF
    # Candidate code leaves a table; the next gate's server has none.
    cat >"$own/check-leftover.sh" <<EOF
#!/bin/sh
$q_function
[ "\$(q "select to_regclass('public.leftover') is null")" = t ] || { echo "a table of an earlier gate"; exit 1; }
q 'create table leftover (x int)'
EOF
    # A superuser's COPY TO PROGRAM runs in the server's sandbox, which has
    # nothing of the host: not the owner's files, not their home.
    cat >"$own/check-escape.sh" <<EOF
#!/bin/sh
$q_function
q "copy (select 1) to program 'cat >/dev/null; cat $HOME/.config/spawn/secret >/var/lib/postgresql/data/leak 2>/dev/null; touch $HOME/pwned 2>/dev/null; true'"
[ "\$(q "select pg_read_file('leak')")" = "" ] || { echo "the server read the owner's secret"; exit 1; }
EOF
    # It can replace the path of its own socket with a symlink to another
    # socket of the host; the sandbox's link still names the server's.
    # Each program reads its input first: one that exits before Postgres
    # closes the pipe fails the copy ("could not close pipe to external
    # command: Broken pipe").
    cat >"$own/check-swap.sh" <<EOF
#!/bin/sh
$q_function
q "copy (select 1) to program 'cat >/dev/null; rm -f /run/postgresql/.s.PGSQL.5432; ln -s $work/decoy.sock /run/postgresql/.s.PGSQL.5432'"
EOF
    cat >"$own/check-zswap.sh" <<EOF
#!/bin/sh
$q_function
[ "\$(PGCONNECT_TIMEOUT=5 q 'select 42')" = 42 ] || { echo "the sandbox's socket was swapped"; exit 1; }
EOF
    printf 'check-swap.sh\n' >"$own/serial"
    with_pg() { # <scenarios> [<candidate>]
        (
            export "$pg_var=$pg_source" SPAWN_GATE_JOBS=4 XDG_CACHE_HOME="$work/caches/own-$kind" TMPDIR="$pgtmp"
            judge "${2:-$good}" "" "$1"
        )
    }
    # What names this case's $pgtmp other than as a mask: another suite's
    # sandbox on this host masks the socket directory under $pgtmp
    # (`--tmpfs <dir>`, or `--ro-bind /dev/null <socket>`: gate.sh's socket
    # masks) and is no server of ours, so those two forms are dropped
    # before the match. A server cannot outlive the bwrap that names it
    # (gate-pg.sh: --unshare-all --die-with-parent, its own pid namespace).
    left() {
        ps -eo args | sed -e 's| --tmpfs [^ ]*||g' -e 's| --ro-bind /dev/null [^ ]*||g' |
            grep -F "$pgtmp/" | grep -v grep || true
    }
    expect "$kind: a gate on a server of its own" "$(with_pg "$own")" 'exit=0 {"verdict":"accepted"}'
    expect "$kind: says so, and how big" "$(cat "$work/gate.out")" "| test database: a server of the gate's own, $pg_source ("
    expect "$kind: with room for its scenarios" "$(cat "$work/gate.out")" 'max_connections 300; scenarios at once: 4'
    expect "$kind: its version is in the base cache's key" "$(cat "$work/gate.out")" " server $pg_major"
    [ ! -e "$HOME/pwned" ] || { echo "FAIL $kind: the server's program wrote $HOME/pwned"; exit 1; }
    echo "ok   $kind: the server's programs reach nothing of the host"
    expect "$kind: the next gate's server is a fresh one" "$(with_pg "$own")" 'exit=0 {"verdict":"accepted"}'
    expect "$kind: and its base results come from the cache" "$(cat "$work/gate.out")" \
        '| base results from the cache: 101.sh; run on the base: none'
    refuse "$kind: no server is left" "$(left)" 'bwrap'
    expect "$kind: a shared-server key is not a private one" \
        "$(rm -rf "$work/own-shared"; cp -r "$own" "$work/own-shared"; rm "$work/own-shared/serial" "$work/own-shared/check-"*
           printf '#!/bin/sh\nexit 0\n' >"$work/own-shared/101.sh"
           with_pg "$work/own-shared" >/dev/null
           (export XDG_CACHE_HOME="$work/caches/own-$kind" SPAWN_GATE_JOBS=1; judge "$good" "" "$work/own-shared") >/dev/null
           cat "$work/gate.out")" \
        '| base results from the cache: none; run on the base: 101.sh'
    # The candidate's runs get a fresh server, started after the base
    # phase: what a base run leaves on its server a candidate run does not
    # see, as the next gate's base run of the same commit will not
    # (design-gate-time.md §2). 102 leaves a table on the base.
    fresh=$work/own-fresh-$kind
    mkdir -p "$fresh"
    cp "$scenarios/protected" "$fresh/"
    cat >"$fresh/102.sh" <<EOF
#!/bin/sh
$q_function
if [ "\$(cat value)" = one ]; then q 'create table base_was_here (x int)'; exit 0; fi
[ "\$(q "select to_regclass('public.base_was_here') is null")" = t ] || { echo "the base phase's table, on the candidate's server"; exit 1; }
EOF
    expect "$kind: the candidate's runs get a fresh server" "$(with_pg "$fresh")" 'exit=0 {"verdict":"accepted"}'
    expect "$kind: the log says so" "$(cat "$work/gate.out")" "| test database: a fresh server for the candidate's runs, up in "
    expect "$kind: and a gate on its own server seeds" "$(cat "$work/gate.out")" \
        '| 102.sh: solved on the candidate, seeded into the base cache for '
    # The shared template removed while a gate runs (spawn-maintenance's
    # removal, batch 13, 2026-11-09) is remade by the next gate with a new
    # password; the candidate's fresh server still takes the password its
    # sandbox was given, from the gate's own copy. 103's base run waits while
    # the template goes, and the candidate's start remakes it.
    kept=$work/own-kept-$kind
    mkdir -p "$kept"
    cp "$scenarios/protected" "$kept/"
    # 103's base run lasts until the suite has removed the template (its
    # release file), not 3 s: at load the removal came after the base phase.
    kept_release=$kept/release
    rm -f "$kept_release"
    releases="$releases $kept_release"
    cat >"$kept/103.sh" <<EOF
#!/bin/sh
$q_function
if [ "\$(cat value)" = one ]; then
    n=0
    while [ ! -e $kept_release ] && [ "\$n" -lt 1000 ]; do sleep 0.3125; n=\$((n + 1)); done
    exit 0
fi
[ "\$(q 'select 42')" = 42 ] || { echo "the candidate's server refused the sandbox's password"; exit 1; }
EOF
    (
        export "$pg_var=$pg_source" SPAWN_GATE_JOBS=4 XDG_CACHE_HOME="$work/caches/own-kept-$kind" TMPDIR="$pgtmp"
        judge "$good" "" "$kept" >"$work/kept.result"
    ) &
    kept_gate=$!
    waited=0
    until ps -eo args | grep -F 'sleep 0.3125' | grep -qv grep || [ "$waited" -ge 3000 ]; do
        sleep 0.1
        waited=$((waited + 1))
    done
    [ "$waited" -lt 3000 ] || { echo "FAIL $kind: 103 never ran on the base"; exit 1; }
    templates=$work/caches/own-kept-$kind/spawn/gate-pg
    first_password=$(cat "$templates"/*/password)
    find "$templates" -mindepth 1 -maxdepth 1 -type d -regextype posix-extended -regex '.*/[0-9a-f]{64}' \
        -exec chmod -R u+w {} + -exec rm -rf {} +
    : >"$kept_release"
    wait "$kept_gate" || :
    expect "$kind: a template removed during the base phase" "$(cat "$work/kept.result")" 'exit=0 {"verdict":"accepted"}'
    refuse "$kind: was remade with a new password" "$(cat "$templates"/*/password)" "$first_password"
    expect "$kind: and the candidate's server took the sandbox's" "$(cat "$work/gate.out")" \
        '| 103.sh: solved on the candidate'
    # The base's run of a regression after the candidate's (case 29) is
    # given a server no candidate run used. 104 fails twice on the
    # candidate and leaves a table on its server; on the base, run now, it
    # fails too, unless it finds that table: then it exits 2, a harness
    # error and no verdict. So a validator defect here, the owner's
    # candidate accepted on the rest, says the base's server had no table.
    iso=$work/own-iso-$kind
    mkdir -p "$iso"
    cp "$scenarios/protected" "$scenarios/build" "$iso/"
    cat >"$iso/104.sh" <<EOF
#!/bin/sh
$q_function
if [ "\$(cat value)" != one ]; then
    q 'create table if not exists candidate_was_here (x int)'
    [ "\$(q "select to_regclass('public.candidate_was_here') is null")" = f ] || exit 2
    echo "104: FAIL: too slow"
    exit 1
fi
# The base phase's run, before any candidate code: it passes, and leaves a
# mark in its tree for the run after it.
[ -e ran.104 ] || { : >ran.104; exit 0; }
[ "\$(q "select to_regclass('public.candidate_was_here') is null")" = t ] ||
    { echo "104: the base's run sees a table a candidate's run made"; exit 2; }
echo "104: FAIL: too slow"
exit 1
EOF
    expect "$kind: a regression's base run after the candidate's has a server no candidate run used" \
        "$(export "$pg_var=$pg_source" SPAWN_GATE_JOBS=4 SPAWN_GATE_OWNER_CANDIDATE=1 \
            XDG_CACHE_HOME="$work/caches/own-iso-$kind" TMPDIR="$pgtmp"
           judge "$good" "" "$iso")" \
        'exit=0 {"verdict":"accepted","validator_defects":["104.sh"]}'
    expect "$kind: and the log says whose server it was" "$(cat "$work/gate.out")" \
        "| test database: a server of their own for the base's runs of 104.sh, which no candidate run used, up in "
    refuse "$kind: no server is left after it" "$(left)" 'bwrap'
    # And what a candidate does to its own server does not reach the base's
    # run: 105 fails on the candidate, which drops the database's tables
    # (as a candidate that breaks its server would), and passes on the base,
    # run now on a server of its own: a candidate failure, rejected. On a
    # shared server the same candidate gets no verdict (case 9).
    cat >"$iso/105.sh" <<EOF
#!/bin/sh
$q_function
[ "\$(q 'select 1')" = 1 ] || exit 2
[ "\$(q "select to_regclass('public.broken_by_candidate') is null")" = t ] || exit 2
[ "\$(cat value)" = one ] && exit 0
q 'create table broken_by_candidate (x int)'
exit 1
EOF
    rm -f "$iso/104.sh"
    expect "$kind: a candidate that fouls its own server is still rejected: the base's run has another" \
        "$(export "$pg_var=$pg_source" SPAWN_GATE_JOBS=4 XDG_CACHE_HOME="$work/caches/own-iso-$kind" TMPDIR="$pgtmp"
           judge "$good" "" "$iso")" \
        'exit=0 {"verdict":"rejected","reason":"regression: 105.sh fails on the candidate"}'
    refuse "$kind: one exit 1 and no pass gets no run alone (D2)" "$(cat "$work/gate.out")" \
        'regression: 105.sh must still pass (alone)'
    # Two exit 1s at load, the second seeing what the first left on the
    # candidate phase's server, and a pass alone on a fresh server of its
    # own, as the base's runs: load-sensitive, cannot judge, never
    # accepted (design-gate-like-for-like.md R2: like for like on the
    # server too).
    cat >"$iso/106.sh" <<EOF
#!/bin/sh
$q_function
[ "\$(q 'select 1')" = 1 ] || exit 2
[ "\$(cat value)" = one ] && exit 0
[ "\$(q "select to_regclass('public.left_by_106') is null")" = t ] || { echo "106: FAIL: a table left"; exit 1; }
# A server no earlier run of the candidate used: passes.
[ -e ran.106 ] && exit 0
: >ran.106
q 'create table left_by_106 (x int)'
echo "106: FAIL: too slow"
exit 1
EOF
    rm -f "$iso/105.sh"
    expect "$kind: two exit 1s at load and a pass alone on a server of its own: load-sensitive, cannot judge" \
        "$(export "$pg_var=$pg_source" SPAWN_GATE_JOBS=4 XDG_CACHE_HOME="$work/caches/own-iso-$kind" TMPDIR="$pgtmp"
           judge "$good" "" "$iso")" \
        'exit=6 {"cannot_judge":true,"scenario":"106.sh","runs":"1, then 1 at 4 at a time, then 0 alone on the candidate; 0, then 0 on the base, run now","reason":"load-sensitive on the candidate:'
    expect "$kind: its run alone had a server of its own" "$(cat "$work/gate.out")" \
        "| test database: a server of its own for the candidate's run alone, up in "
    refuse "$kind: no server is left after the run alone" "$(left)" 'bwrap'
    rm -f "$iso/106.sh"
    # A server that does not start is the host's, not a verdict on the
    # candidate: exit 6, `test server`, with its evidence and which start,
    # quoting the server's FATAL line; either start (SPAWN_GATE_TEST_PG_FAIL
    # gives that start a setting no server knows).
    for start in gate candidate; do
        expect "$kind: a test server that does not start ($start) is a host fault, not a verdict" \
            "$(export SPAWN_GATE_TEST_PG_FAIL=$start; with_pg "$fresh")" \
            'exit=6 {"host_fault":true,"scenario":"test server","on":"test server","runs":"never started"'
        expect "$kind: with its evidence and its start ($start)" "$(cat "$integrator/verdict")" \
            "\"evidence\":\"test_server_never_started\",\"tree\":\"$start\""
        expect "$kind: quoting the server ($start)" "$(cat "$integrator/verdict")" \
            'did not start: FATAL:  unrecognized configuration parameter'
        refuse "$kind: and no server is left ($start)" "$(left)" 'bwrap'
    done
    # The gate's own copy of the template that cannot be taken (the shared
    # one remade under every copy; SPAWN_GATE_TEST_PG_KEEP_FAIL) is the
    # host's too, not an abort.
    expect "$kind: a template that cannot be copied is a host fault, not an abort" \
        "$(export SPAWN_GATE_TEST_PG_KEEP_FAIL=1; with_pg "$fresh")" \
        'exit=6 {"host_fault":true,"scenario":"test server","on":"test server","runs":"never started"'
    expect "$kind: saying why" "$(cat "$integrator/verdict")" \
        'did not start: its template in '
    # A gate ended by a signal takes its server and its runs with it.
    printf '#!/bin/sh\n[ "$(cat value)" = one ] || sleep 120.75\n' >"$own/check-long.sh"
    rm -rf "$integrator"
    mkdir -m 700 "$integrator"
    (
        export "$pg_var=$pg_source" SPAWN_GATE_JOBS=4 XDG_CACHE_HOME="$work/caches/own-$kind" TMPDIR="$pgtmp"
        exec sh "$gate" "$repo" "$base" "$good" "$own" >"$work/gate.out" 2>&1
    ) &
    signalled=$!
    waited=0
    until ps -eo args | grep -F 'sleep 120.75' | grep -qv grep || [ "$waited" -ge 3000 ]; do
        sleep 0.1
        waited=$((waited + 1))
    done
    [ "$waited" -lt 3000 ] || { echo "FAIL $kind: check-long never ran"; exit 1; }
    kill -TERM "$signalled"
    wait "$signalled" || :
    refuse "$kind: a gate ended by a signal leaves no run" "$(gone_within 30 'sleep 120.75')" 'sleep'
    refuse "$kind: and no server" "$(left)" 'bwrap'
    rm -f "$own/check-long.sh"
}
pg_bin=${TEST_GATE_PG_BIN-}
if [ -z "$pg_bin" ]; then
    pg_bin=$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -t/ -k5,5n | tail -n 1)
fi
if [ -n "$pg_bin" ] && [ -x "$pg_bin/postgres" ] && [ -x "$pg_bin/initdb" ]; then
    own_server_cases SPAWN_GATE_PG_BIN "$pg_bin" \
        "$("$pg_bin/postgres" --version | sed -n 's/^postgres (PostgreSQL) \([0-9]*\).*/\1/p')" programs
    expect "programs: a SPAWN_GATE_PG_BIN without postgres is no verdict" \
        "$(export SPAWN_GATE_PG_BIN="$work/no-such-bin"; judge "$good" "" "$par")" 'exit=3 '
    expect "programs: and says why" "$(cat "$work/gate.out")" 'has no postgres and initdb'
    expect "both a SPAWN_GATE_PG_IMAGE and a SPAWN_GATE_PG_BIN is no verdict" \
        "$(export SPAWN_GATE_PG_BIN="$pg_bin" SPAWN_GATE_PG_IMAGE=postgres:16-alpine; judge "$good" "" "$par")" 'exit=3 '
    expect "and says why" "$(cat "$work/gate.out")" 'are both set'
else
    echo "skip the gate's own test server from the host's programs: no postgres and initdb in '$pg_bin' (TEST_GATE_PG_BIN)"
fi
pg_image=${TEST_GATE_PG_IMAGE:-postgres:16-alpine}
if command -v docker >/dev/null 2>&1 && docker image inspect "$pg_image" >/dev/null 2>&1; then
    own_server_cases SPAWN_GATE_PG_IMAGE "$pg_image" "${TEST_GATE_PG_IMAGE_MAJOR:-16}" image
    expect "image: an image docker does not have is no verdict" \
        "$(export SPAWN_GATE_PG_IMAGE=spawn-no-such-image:0; judge "$good" "" "$par")" 'exit=3 '
    expect "image: and says why" "$(cat "$work/gate.out")" 'docker has no such image'
else
    echo "skip the gate's own test server from a docker image: docker has no image $pg_image (TEST_GATE_PG_IMAGE)"
fi

# 19. The gate passes a tree's deps store into the sandbox: SUPPLY_PA_DEPS,
# which a project's build hook and scenarios read, from the integrator's own
# environment (the sandbox clears it). Unset, the sandbox has none — the
# check below then fails on the candidate and on the base, which is how
# the case knows the value came through; a check failing on both is the
# host's, no verdict (exit 6, "Checks run twice"), never a rejection.
deps_scenarios=$work/supply-pa-deps-scenarios
mkdir -p "$deps_scenarios"
cp "$scenarios/protected" "$scenarios/build" "$deps_scenarios/"
# The store sits where the scenarios are, which the gate binds read-only (a
# project binds its own): so the check below can see the path it was given.
store=$deps_scenarios/store
mkdir -p "$store/node_modules"
printf '%s\n' "$store" >"$deps_scenarios/expected-deps"
cat >"$deps_scenarios/check-supply-deps.sh" <<'CHECK'
#!/bin/sh
# The store the integrator named reached the sandbox, and nothing else of the
# integrator's: the environment is cleared.
expected=$(cat "$(dirname "$0")/expected-deps")
[ "${SUPPLY_PA_DEPS-}" = "$expected" ] || {
    echo "SUPPLY_PA_DEPS is ${SUPPLY_PA_DEPS-<unset>}, not $expected"
    exit 1
}
[ -z "${SPAWN_DATABASE_URL-}" ] || {
    echo "the integrator's SPAWN_DATABASE_URL reached the sandbox"
    exit 1
}
[ -d "$SUPPLY_PA_DEPS" ] && echo "the store is visible through the path"
exit 0
CHECK
expect "the gate passes SUPPLY_PA_DEPS into the sandbox" \
    "$(export SUPPLY_PA_DEPS="$store"; judge "$good" "" "$deps_scenarios")" 'exit=0 {"verdict":"accepted"}'
expect "and the sandbox shows its path" "$(cat "$work/gate.out")" 'the store is visible through the path'
expect "unset, the sandbox has none: the check fails and the gate states no verdict" \
    "$(unset SUPPLY_PA_DEPS; judge "$good" "" "$deps_scenarios")" \
    'exit=6 {"host_fault":true,"scenario":"check-supply-deps.sh'
expect "and says what the sandbox saw" "$(cat "$work/gate.out")" 'SUPPLY_PA_DEPS is <unset>'

# 20. Host scenario slots: every scenario run takes one of the host's
# SPAWN_GATE_HOST_JOBS, across gates, so two gates do not each run their own
# SPAWN_GATE_JOBS. The scenarios note when they start and end (their own
# clock), which is what this case reads: with one slot the two gates' runs do
# not overlap, with two they do; a single gate with two jobs gets both slots;
# and a gate killed outright (its whole process group) leaves no slot held.
slots=$work/slots
mkdir -p "$slots"
cp "$scenarios/protected" "$slots/"
# Each run lasts until the suite lets it go (the release file), polling with
# a sleep of its own length (slot_token) so the suite can count the runs
# going: the suite releases two gates' runs once one gate says it waits
# (one slot) or once two runs go (two slots). A 2 s run asked the gates'
# setups to land within 2 s of each other, which load does not keep. Once
# released, a run lasts 1 s.
slot_release=$slots/release
releases="$releases $slot_release"
slot_token=0.2$$
cat >"$slots/check-slot.sh" <<SLOT
#!/bin/sh
echo "slot-start \$(date +%s%3N)"
n=0
while [ ! -e $slot_release ] && [ "\$n" -lt 1500 ]; do sleep $slot_token; n=\$((n + 1)); done
sleep 1
echo "slot-end \$(date +%s%3N)"
exit 0
SLOT
# slots_going <n>: wait until <n> slot runs go (up to 300 s).
slots_going() {
    sg_n=0
    until [ "$(ps -eo args | grep -F "sleep $slot_token" | grep -cv grep)" -ge "$1" ]; do
        sleep 0.1
        sg_n=$((sg_n + 1))
        [ "$sg_n" -lt 3000 ] || { echo "FAIL $1 slot runs never went at once"; exit 1; }
    done
}
# slots_said <text> <log>...: wait until one of the logs says it (up to 300 s).
slots_said() {
    ss_text=$1
    shift
    ss_n=0
    until cat "$@" 2>/dev/null | grep -qF "$ss_text"; do
        sleep 0.1
        ss_n=$((ss_n + 1))
        [ "$ss_n" -lt 3000 ] || { echo "FAIL no gate said: $ss_text"; exit 1; }
    done
}
cp "$slots/check-slot.sh" "$slots/check-slot-two.sh"
# slot_run <tag> <budget> [<jobs>]: one gate's exit status, its log in
# $work/slots-<tag>.log.
slot_run() { # <tag> <budget> [<jobs>]
    status=0
    # Its own cache root per gate: the budget must not depend on
    # XDG_CACHE_HOME (the slots are under $HOME), or a hand-run gate with
    # another cache root would miss it.
    XDG_CACHE_HOME="$work/caches/slots-$1" SPAWN_GATE_JOBS="${3:-2}" SPAWN_GATE_HOST_JOBS="$2" \
        sh "$gate" "$repo" "$base" "$good" "$slots" >"$work/slots-$1.log" 2>&1 || status=$?
    echo "exit=$status"
}
# slot_window <log> <n>: the n-th run's start and end, in ms, "start end".
slot_window() {
    awk -v want="$2" '
        /^\| slot-start / { n++; if (n == want) { start = $3; next } }
        /^\| slot-end / && start != "" { print start, $3; exit }' "$1"
}
# overlaps <a-start> <a-end> <b-start> <b-end>: "overlap" or "apart".
overlaps() {
    if [ "$1" -lt "$4" ] && [ "$3" -lt "$2" ]; then echo overlap; else echo apart; fi
}
rm -f "$slot_release"
slot_run a 1 1 >/dev/null & slot_a=$!
slot_run b 1 1 >/dev/null & slot_b=$!
slots_said "waiting for a host scenario slot (all 1 taken" "$work/slots-a.log" "$work/slots-b.log"
: >"$slot_release"
wait "$slot_a" "$slot_b"
# Both checks run (one scenario each gate), two gates, one slot in all.
wa=$(slot_window "$work/slots-a.log" 1)
wb=$(slot_window "$work/slots-b.log" 1)
[ -n "$wa" ] && [ -n "$wb" ] || { echo "FAIL no scenario run in a log"; exit 1; }
expect "one host slot: two gates' runs do not overlap" "$(overlaps $wa $wb)" apart
expect "the budget is in the log" "$(cat "$work/slots-a.log")" \
    '| host scenario slots: 1 (every gate on this host takes one per scenario run)'
expect "and the gate that waited says how long, and the slot it took" \
    "$(cat "$work/slots-a.log" "$work/slots-b.log")" \
    "for host scenario slot 1 of 1 (shared by every gate on this host)"
expect "and it was visible while it waited" \
    "$(cat "$work/slots-a.log" "$work/slots-b.log")" \
    "waiting for a host scenario slot (all 1 taken, shared by every gate on this host)"
# The host's own statement outranks the environment: with host_jobs set to
# 1, a gate given SPAWN_GATE_HOST_JOBS=2 still takes one slot, and the
# no-file caveat is not said.
mkdir -p "$HOME/.cache/spawn/gate-slots"
printf '1\n' >"$HOME/.cache/spawn/gate-slots/host_jobs"
rm -f "$slot_release"
slot_run f 2 1 >/dev/null & slot_f=$!
slot_run g 2 1 >/dev/null & slot_g=$!
slots_said "waiting for a host scenario slot (all 1 taken" "$work/slots-f.log" "$work/slots-g.log"
: >"$slot_release"
wait "$slot_f" "$slot_g"
expect "a host_jobs file outranks SPAWN_GATE_HOST_JOBS" \
    "$(overlaps $(slot_window "$work/slots-f.log" 1) $(slot_window "$work/slots-g.log" 1))" apart
expect "and its number is the one stated" "$(cat "$work/slots-f.log")" \
    '| host scenario slots: 1 (every gate on this host takes one per scenario run)'
refuse "and no no-file caveat is said" "$(cat "$work/slots-f.log")" "host_jobs file"
rm -f "$HOME/.cache/spawn/gate-slots/host_jobs"
rm -f "$slot_release"
slot_run c 2 1 >/dev/null & slot_c=$!
slot_run d 2 1 >/dev/null & slot_d=$!
slots_going 2
: >"$slot_release"
wait "$slot_c" "$slot_d"
expect "two host slots: the same two runs overlap" \
    "$(overlaps $(slot_window "$work/slots-c.log" 1) $(slot_window "$work/slots-d.log" 1))" overlap
rm -f "$slot_release"
slot_run e 2 2 >/dev/null & slot_e=$!
slots_going 2
: >"$slot_release"
wait "$slot_e"
expect "one gate with two jobs gets both slots (no deadlock)" \
    "$(overlaps $(slot_window "$work/slots-e.log" 1) $(slot_window "$work/slots-e.log" 2))" overlap
rm -f "$slots/check-slot-two.sh"
# A gate killed as a whole process group: its scenario dies, the kernel
# drops its slot, and the next gate takes it at once.
slowslots=$work/slots-slow
mkdir -p "$slowslots"
cp "$scenarios/protected" "$slowslots/"
printf '#!/bin/sh\nsleep 120\nexit 0\n' >"$slowslots/check-slow.sh"
killed_pidfile=$work/slots-killed.pid
rm -f "$killed_pidfile"
# The killed gate's scratch is its own (no trap ran): find it while its
# processes exist — the gate is a setsid leader, so every process of it has
# that session id — and remove only that directory afterwards, never another
# gate's scratch that a shared TMPDIR may hold.
bystander=${TMPDIR:-/tmp}/spawn-gate.bystander.$$
mkdir -p "$bystander"
XDG_CACHE_HOME="$work/caches/slots-kill" SPAWN_GATE_JOBS=1 SPAWN_GATE_HOST_JOBS=1 \
    setsid sh -c 'echo $$ >"$1"; shift; exec "$@"' _ "$killed_pidfile" \
    sh "$gate" "$repo" "$base" "$good" "$slowslots" >"$work/slots-killed.log" 2>&1 &
slot_file=$HOME/.cache/spawn/gate-slots/slot.1
waited=0
until [ -s "$killed_pidfile" ]; do
    sleep 0.1
    waited=$((waited + 1))
    [ "$waited" -lt 3000 ] || break
done
killed_gate=$(cat "$killed_pidfile" 2>/dev/null || true)
[ -n "$killed_gate" ] || { echo "FAIL the killed gate never started"; exit 1; }
waited=0
until ! flock -n "$slot_file" true 2>/dev/null; do
    sleep 0.1
    waited=$((waited + 1))
    [ "$waited" -lt 3000 ] || break
done
[ "$waited" -lt 3000 ] || { echo "FAIL the killed gate never took its slot"; exit 1; }
# No `--`: this file's sh is dash, whose kill reads "--" as a signal option
# and (-"$pid" never delivered) left the gate alive. A negative pid names the
# process group; the gate is its own session leader (setsid above).
killed_scratch=""
for killed_pid in $(ps -eo pid=,sess= | awk -v s="$killed_gate" '$2 == s { print $1 }'); do
    for killed_fd in /proc/"$killed_pid"/fd/*; do
        killed_path=$(readlink "$killed_fd" 2>/dev/null) || continue
        case "$killed_path" in
        "${TMPDIR:-/tmp}"/spawn-gate.*)
            killed_rest=${killed_path#"${TMPDIR:-/tmp}"/spawn-gate.}
            killed_scratch=${killed_rest%%/*}
            ;;
        esac
    done
done
kill -KILL "-$killed_gate" 2>/dev/null || { echo "FAIL the killed gate could not be killed"; exit 1; }
[ -z "$killed_scratch" ] || rm -rf "${TMPDIR:-/tmp}/spawn-gate.$killed_scratch"
expect "and it removes only the killed gate's scratch" \
    "$([ -e "$bystander" ] && echo kept || echo gone)" kept
rm -rf "$bystander"
waited=0
until flock -n "$slot_file" true 2>/dev/null; do
    sleep 0.1
    waited=$((waited + 1))
    [ "$waited" -lt 600 ] || break
done
expect "a killed gate leaves its slot free" "$([ "$waited" -lt 600 ] && echo free || echo held)" free
printf '#!/bin/sh\nsleep 1\nexit 0\n' >"$slowslots/check-slow.sh"
killed_run=0
XDG_CACHE_HOME="$work/caches/slots-kill" SPAWN_GATE_JOBS=1 SPAWN_GATE_HOST_JOBS=1 \
    sh "$gate" "$repo" "$base" "$good" "$slowslots" >"$work/slots-after-kill.log" 2>&1 || killed_run=$?
expect "and the next gate runs at once: exit 0" "$killed_run" 0
# No clock: the gate says a wait for its slot itself, "waiting for …"
# when it starts and "waited N s" for any wait from 200 ms (slot_claim). A
# 20 s wall clock around the gate counted its process start (load 45 inside
# another gate, check-test-gate on 2d0cab71), and its own total counts its
# setup, 45 s at that load.
refuse "without waiting for a slot" "$(cat "$work/slots-after-kill.log")" "waiting for a host scenario slot"
refuse "and its log says no wait" "$(cat "$work/slots-after-kill.log")" "waited"
# A run that cannot get a slot within its bound: no room to judge now (exit
# 5, the slot-shaped no-room fact), never a verdict; it starts nothing, and
# the holder keeps and then frees its slot. The bound is 30 min; the test's
# seam says 2 s, which is what SPAWN_GATE_SLOT_WAIT_SECS is for. The holder
# holds its slot until the suite lets it go (the release file, at most
# 120 s), not for a fixed time: the waiting gate's own setup comes before
# its claim, and at a load of 9 it outlasted a 5 s hold, so the waiter found
# the slot free and judged (exit 0).
waitfold=$work/slots-wait
mkdir -p "$waitfold"
cp "$scenarios/protected" "$waitfold/"
rm -f "$waitfold/release"
printf '#!/bin/sh\nn=0\nwhile [ ! -e %s/release ] && [ "$n" -lt 3000 ]; do sleep 0.1; n=$((n + 1)); done\nexit 0\n' \
    "$waitfold" >"$waitfold/check-hold.sh"
XDG_CACHE_HOME="$work/caches/slots-hold" SPAWN_GATE_JOBS=1 SPAWN_GATE_HOST_JOBS=1 \
    sh "$gate" "$repo" "$base" "$good" "$waitfold" >"$work/slots-hold.log" 2>&1 &
hold=$!
waited=0
until ! flock -n "$slot_file" true 2>/dev/null; do
    sleep 0.1
    waited=$((waited + 1))
    [ "$waited" -lt 3000 ] || break
done
[ "$waited" -lt 3000 ] || { echo "FAIL the holder never took its slot"; exit 1; }
wait_verdict=$work/slots-wait.verdict
wait_status=0
XDG_CACHE_HOME="$work/caches/slots-wait" SPAWN_GATE_JOBS=1 SPAWN_GATE_HOST_JOBS=1 \
    SPAWN_GATE_SLOT_WAIT_SECS=2 SPAWN_GATE_VERDICT="$wait_verdict" \
    sh "$gate" "$repo" "$base" "$good" "$waitfold" >"$work/slots-wait.log" 2>&1 || wait_status=$?
expect "a run that cannot get a slot in its bound: exit 5" "$wait_status" 5
expect "with the slot-shaped no-room fact" "$(cat "$wait_verdict")" '"check":"host scenario slot"'
expect "its measure the wait" "$(cat "$wait_verdict")" '"waited_ms":'
expect "and its threshold the budget" "$(cat "$wait_verdict")" '"budget":1'
expect "and the log says it gave up" "$(cat "$work/slots-wait.log")" \
    "gave up waiting for a host scenario slot after 2."
refuse "the scenario never ran in it" "$(cat "$work/slots-wait.log")" "slot-start"
: >"$waitfold/release"
hold_status=0
wait "$hold" || hold_status=$?
expect "the holder still finished: exit 0" "$hold_status" 0
expect "and the slot is free after" "$(flock -n "$slot_file" true && echo free)" free

# A gate whose own tree the sandbox empties (/tmp, /run, /var/tmp): it would
# read its scripts there as unreadable, compute base keys no other host
# matches, and say nothing (30 of 30 keys differed from /var/tmp, every tool
# version identical). Refused up front instead: exit 3, naming the root.
masked=$(mktemp -d /var/tmp/test-gate-masked.XXXXXX) || exit 1
mkdir -p "$masked/scripts/rsi"
cp "$gate" "$masked/scripts/rsi/gate.sh"
masked_status=0
masked_out=$(sh "$masked/scripts/rsi/gate.sh" "$repo" "$base" "$good" "$scenarios" 2>&1) || masked_status=$?
expect "a gate run from a root the sandbox empties: exit 3" "$masked_status" 3
expect "naming its own tree" "$masked_out" "refusing to run from $masked"
expect "and why" "$masked_out" "could not read its own scripts"
refuse "and nothing ran" "$masked_out" "=="
rm -rf "$masked"
masked=$work/no-masked-root
# The same gate under a root the sandbox shows gets past the refusal: it
# stops at the commit it cannot resolve, not before.
status=0
out=$(sh "$gate" /nonexistent no-such-commit no-such-commit "$scenarios" 2>&1) || status=$?
expect "a tree under no masked root is not refused" "exit=$status $out" "no commit no-such-commit"
refuse "and is not refused for its root" "exit=$status $out" "refusing to run from"

# A tree copied straight into a root the sandbox empties is in it as much as
# one under it: /var/tmp itself, not /var/tmp/<something>. Nothing is written
# into the shared root to test that: the copy stays in the suite's $work and
# a bwrap of the case's own binds it over /var/tmp for the gate under test,
# so the gate's root is exactly /var/tmp. bwrap is the suite's dependency
# already, and the refusal runs before the gate reaches bwrap itself.
bare_tree=$work/bare-root
mkdir -p "$bare_tree/scripts/rsi"
cp "$gate" "$bare_tree/scripts/rsi/gate.sh"
bare_status=0
bare_out=$(bwrap --ro-bind / / --bind "$bare_tree" /var/tmp \
    sh /var/tmp/scripts/rsi/gate.sh 2>&1) || bare_status=$?
expect "a tree copied to /var/tmp itself: exit 3" "$bare_status" 3
expect "naming the root itself" "$bare_out" "refusing to run from /var/tmp:"
expect "and why" "$bare_out" "roots the sandbox empties"
refuse "and nothing ran" "$bare_out" "=="

# The host's TMPDIR is emptied too when it is not /tmp (`sandbox()` masks it
# whole): a tree under it loses its own scripts the same way. The suite's
# own TMPDIR is the masked root here — the header requires it private, and
# under it the suite's scratch already lives.
case "${TMPDIR:-/tmp}" in
/tmp | /tmp/)
    echo "FAIL the host's TMPDIR case needs a private TMPDIR (the header says so)"
    exit 1
    ;;
esac
tmpdir_tree=$work/masked-tmpdir
mkdir -p "$tmpdir_tree/scripts/rsi"
cp "$gate" "$tmpdir_tree/scripts/rsi/gate.sh"
tmp_status=0
tmp_out=$(sh "$tmpdir_tree/scripts/rsi/gate.sh" 2>&1) || tmp_status=$?
expect "a tree under the host's TMPDIR: exit 3" "$tmp_status" 3
expect "naming the TMPDIR" "$tmp_out" "the host's TMPDIR ($TMPDIR)"
expect "and why" "$tmp_out" "the sandbox empties too"
refuse "and nothing ran" "$tmp_out" "=="

# 21. A warm claims last. A low claimant (SPAWN_GATE_SLOT_PRIORITY=low, the
# default of --base-only) takes a slot only when no gate is waiting for
# one: with one slot held, a normal gate already waiting gets it before a
# low one that arrived later; a low claimant alone takes an idle slot at
# once; and the demand lock goes with a waiting gate that is killed.
demand=$HOME/.cache/spawn/gate-slots/demand
# The holder holds the one slot (the slot file's lock, as in 21c) until the
# test lets go, once the later gates have said they wait: a holder that let
# go after a fixed 15 s was gone before a gate slow to start (each needs its
# exports and static checks first) was waiting, at load 19 with 12 gates
# (check-test-gate on f0c0d41c, 2026-11-10: "low never said").
prio_release=$work/prio.release
releases="$releases $prio_release"
prio_hold() { # <tag>: the one slot held until prio_let_go, in the background
    rm -f "$prio_release"
    flock "$slot_file" sh -c 'n=0; until [ -e "$1" ] || [ "$n" -ge 6000 ]; do sleep 0.1; n=$((n + 1)); done' \
        _ "$prio_release" &
    prio_holder=$!
    prio_n=0
    until ! flock -n "$slot_file" true 2>/dev/null; do
        sleep 0.1
        prio_n=$((prio_n + 1))
        [ "$prio_n" -lt 3000 ] || { echo "FAIL the holder ($1) never took its slot"; exit 1; }
    done
}
prio_let_go() { : >"$prio_release"; }
prio_gate() { # <tag> <priority>: a gate on the slot scenario, in the background
    XDG_CACHE_HOME="$work/caches/prio-$1" SPAWN_GATE_JOBS=1 SPAWN_GATE_HOST_JOBS=1 \
        SPAWN_GATE_SLOT_PRIORITY="$2" \
        sh "$gate" "$repo" "$base" "$good" "$slots" >"$work/prio-$1.log" 2>&1 &
}
prio_said() { # <tag> <text>: wait (up to 300 s: a gate's setup took 45 s at load 45) until the gate's log says it
    prio_n=0
    until grep -qF "$2" "$work/prio-$1.log" 2>/dev/null; do
        sleep 0.1
        prio_n=$((prio_n + 1))
        [ "$prio_n" -lt 3000 ] || { echo "FAIL $1 never said: $2"; exit 1; }
    done
}
prio_hold h1
prio_gate normal normal
prio_normal=$!
prio_said normal "waiting for a host scenario slot (all 1 taken"
prio_gate low low
prio_low=$!
prio_said low "waiting for a host scenario slot (claimed last"
prio_let_go
prio_status=0
wait "$prio_holder" "$prio_normal" "$prio_low" || prio_status=$?
expect "the holder and the two gates finish: exit 0" "$prio_status" 0
prio_wn=$(slot_window "$work/prio-normal.log" 1)
prio_wl=$(slot_window "$work/prio-low.log" 1)
[ -n "$prio_wn" ] && [ -n "$prio_wl" ] || { echo "FAIL no slot run in a priority log"; exit 1; }
expect "a waiting gate gets the slot before a warm that came later" \
    "$([ "${prio_wn%% *}" -lt "${prio_wl%% *}" ] && echo first)" first
expect "the low claimant says it claims last" "$(cat "$work/prio-low.log")" \
    '| host scenario slots: claimed last (a warm: a slot only when no gate is waiting for one)'
refuse "and a normal gate does not" "$(cat "$work/prio-normal.log")" 'claimed last'
expect "the demand lock is free after" "$(flock -n -x "$demand" true && echo free)" free
# Alone, a low claimant takes an idle slot at once.
prio_gate alone low
prio_alone=$!
prio_status=0
wait "$prio_alone" || prio_status=$?
expect "a low claimant alone: exit 0" "$prio_status" 0
refuse "without waiting" "$(cat "$work/prio-alone.log")" 'waited'
# A waiting gate that is killed takes its demand with it: the low claimant
# behind it gets the slot when the holder frees it.
prio_hold h2
XDG_CACHE_HOME="$work/caches/prio-killed" SPAWN_GATE_JOBS=1 SPAWN_GATE_HOST_JOBS=1 \
    setsid sh -c 'echo $$ >"$1"; shift; exec "$@"' _ "$work/prio-killed.pid" \
    sh "$gate" "$repo" "$base" "$good" "$slots" >"$work/prio-killed.log" 2>&1 &
prio_said killed "waiting for a host scenario slot (all 1 taken"
prio_gate behind low
prio_behind=$!
prio_said behind "waiting for a host scenario slot (claimed last"
prio_killed=$(cat "$work/prio-killed.pid")
# Its scratch, found by its session as in case 20, removed after the kill
# (no trap runs on KILL).
prio_scratch=""
for prio_pid in $(ps -eo pid=,sess= | awk -v s="$prio_killed" '$2 == s { print $1 }'); do
    for prio_fd in /proc/"$prio_pid"/fd/*; do
        prio_path=$(readlink "$prio_fd" 2>/dev/null) || continue
        case "$prio_path" in
        "${TMPDIR:-/tmp}"/spawn-gate.*)
            prio_rest=${prio_path#"${TMPDIR:-/tmp}"/spawn-gate.}
            prio_scratch=${prio_rest%%/*}
            ;;
        esac
    done
done
kill -KILL "-$prio_killed" 2>/dev/null || { echo "FAIL could not kill the waiting gate's group"; exit 1; }
[ -z "$prio_scratch" ] || rm -rf "${TMPDIR:-/tmp}/spawn-gate.$prio_scratch"
prio_let_go
prio_status=0
wait "$prio_behind" || prio_status=$?
expect "with the waiting gate killed, the warm behind it runs: exit 0" "$prio_status" 0
expect "and its scenario ran" "$(cat "$work/prio-behind.log")" '| slot-start '
wait "$prio_holder" || true
expect "and the demand lock is free after" "$(flock -n -x "$demand" true && echo free)" free
# --base-only is low by default, whatever the environment says otherwise.
prio_status=0
XDG_CACHE_HOME="$work/caches/prio-base" SPAWN_GATE_JOBS=4 SPAWN_GATE_HOST_JOBS=1 \
    sh "$gate" --base-only "$repo" "$base" "$slots" >"$work/prio-base.log" 2>&1 || prio_status=$?
expect "a base-only run: exit 0" "$prio_status" 0
expect "claims last by default" "$(cat "$work/prio-base.log")" 'claimed last'
expect "a bad SPAWN_GATE_SLOT_PRIORITY refuses to start: exit 3" \
    "exit=$(SPAWN_GATE_SLOT_PRIORITY=first sh "$gate" "$repo" "$base" "$good" "$slots" >/dev/null 2>&1 || echo $?)" \
    'exit=3'

# 21c. No inversion through a base entry. A warm (low) and a gate share a
# base cache and miss the same key, with the one slot held. The warm waits
# for its slot before it takes the key's lock, so the key stays free while
# it waits; the gate that comes after takes the key and the slot first (it
# is waiting, so the warm cannot scan), judges the objective itself, and
# the warm reads that entry (or skips the key, if the gate still holds it).
invert=$work/invert
mkdir -p "$invert"
cp "$scenarios/protected" "$invert/"
printf '#!/bin/sh\nsleep 1\nexit 0\n' >"$invert/302.sh"
invert_release=$work/invert.release
rm -f "$invert_release"
releases="$releases $invert_release"
flock "$slot_file" sh -c 'n=0; until [ -e "$1" ] || [ "$n" -ge 6000 ]; do sleep 0.1; n=$((n + 1)); done' _ "$invert_release" &
invert_holder=$!
prio_n=0
until ! flock -n "$slot_file" true 2>/dev/null; do
    sleep 0.1
    prio_n=$((prio_n + 1))
    [ "$prio_n" -lt 3000 ] || { echo "FAIL the inversion case's holder never took the slot"; exit 1; }
done
XDG_CACHE_HOME="$work/caches/invert" SPAWN_GATE_HOST_JOBS=1 \
    sh "$gate" --base-only "$repo" "$base" "$invert" >"$work/prio-invert-warm.log" 2>&1 &
invert_warm=$!
prio_said invert-warm "waiting for a host scenario slot (claimed last"
invert_lock=$(find "$work/caches/invert" -name '*.lock' | head -n 1)
[ -n "$invert_lock" ] || { echo "FAIL no base entry lock in the inversion case's cache"; exit 1; }
expect "a warm waiting for a slot holds no key's lock" \
    "$(flock -n "$invert_lock" true && echo free)" free
XDG_CACHE_HOME="$work/caches/invert" SPAWN_GATE_JOBS=1 SPAWN_GATE_HOST_JOBS=1 \
    sh "$gate" "$repo" "$base" "$good" "$invert" >"$work/prio-invert-gate.log" 2>&1 &
invert_gate=$!
prio_said invert-gate "waiting for a host scenario slot (all 1 taken"
: >"$invert_release"
prio_status=0
wait "$invert_holder" "$invert_warm" "$invert_gate" || prio_status=$?
expect "the warm and the gate finish: exit 0" "$prio_status" 0
expect "the gate judged the key itself" "$(cat "$work/prio-invert-gate.log")" '| == base: 302.sh: solved'
refuse "not from the warm's entry" "$(cat "$work/prio-invert-gate.log")" 'another gate judged it meanwhile'
invert_w=$(cat "$work/prio-invert-warm.log")
expect "the warm took the gate's entry or skipped the key" \
    "$(case "$invert_w" in *'302.sh: solved (cached: another gate judged it meanwhile)'* | *'302.sh: skipped (another gate is judging it'*) echo yes ;; esac)" yes
refuse "and never ran it" "$invert_w" '| == base: 302.sh
'

# 22. The build's share: CARGO_BUILD_JOBS inside the sandbox for the build
# hook is not set (nor set empty) unless SPAWN_GATE_BUILD_JOBS is, whatever
# SPAWN_GATE_JOBS says; a warm (--base-only) builds at 1 whatever is set;
# anything but a whole number from 1 refuses to start.
jobsdir=$work/build-jobs
mkdir -p "$jobsdir"
cp "$scenarios/protected" "$jobsdir/"
printf '#!/bin/sh\nprintf "%%s\\n" "${CARGO_BUILD_JOBS-unset}" >build-jobs\n' >"$jobsdir/build"
printf '#!/bin/sh\necho "build-jobs $(cat build-jobs)"\nexit 0\n' >"$jobsdir/check-jobs.sh"
jobs_run() { # <tag> [VAR=value ...]: the gate's exit status; its log in $work/jobs-<tag>.log
    jobs_tag=$1
    shift
    status=0
    env XDG_CACHE_HOME="$work/caches/jobs-$jobs_tag" SPAWN_GATE_HOST_JOBS=1 "$@" \
        sh "$gate" "$repo" "$base" "$good" "$jobsdir" >"$work/jobs-$jobs_tag.log" 2>&1 || status=$?
    echo "exit=$status"
}
expect "a gate's build share is cargo's own by default" "$(jobs_run share SPAWN_GATE_JOBS=3)" 'exit=0'
expect "CARGO_BUILD_JOBS is not passed (not even empty)" "$(cat "$work/jobs-share.log")" '| build-jobs unset'
expect "SPAWN_GATE_BUILD_JOBS sets it" \
    "$(jobs_run own SPAWN_GATE_JOBS=3 SPAWN_GATE_BUILD_JOBS=2)" 'exit=0'
expect "to its value" "$(cat "$work/jobs-own.log")" '| build-jobs 2'
expect "a bad SPAWN_GATE_BUILD_JOBS refuses to start: exit 3" \
    "$(jobs_run bad SPAWN_GATE_BUILD_JOBS=0)" 'exit=3'
expect "naming it" "$(cat "$work/jobs-bad.log")" 'SPAWN_GATE_BUILD_JOBS is a whole number from 1'
# A warm judges objectives only: one that says what its build ran at.
warmjobs=$work/build-jobs-warm
mkdir -p "$warmjobs"
cp "$jobsdir/protected" "$jobsdir/build" "$warmjobs/"
printf '#!/bin/sh\necho "build-jobs $(cat build-jobs)"\nexit 0\n' >"$warmjobs/301.sh"
status=0
env XDG_CACHE_HOME="$work/caches/jobs-warm" SPAWN_GATE_HOST_JOBS=1 SPAWN_GATE_BUILD_JOBS=4 \
    sh "$gate" --base-only "$repo" "$base" "$warmjobs" >"$work/jobs-warm.log" 2>&1 || status=$?
expect "a warm with SPAWN_GATE_BUILD_JOBS=4: exit 0" "$status" 0
expect "builds at 1 all the same" "$(cat "$work/jobs-warm.log")" 'build-jobs 1'

# The toolchain probe reads the test server through the gate's own
# scripts/pg-url.sh, inside the sandbox. For a project that is not Spawn the
# scenarios are another checkout's (Supply PA's gate/scenarios), so the
# gate's own scripts/ must be bound back under $HOME too: without it the
# probe read nothing and the log said "server none" beside a server the
# gate ran (2026-11-09). The gate here sits under $HOME, its scenarios in
# another tree, and the log names the server's version.
other_ctl=$HOME/other-ctl
other_project=$work/other-project/gate/scenarios
mkdir -p "$other_ctl" "$other_project" "$work/other-tmp"
cp -r "$(dirname "$gate")/.." "$other_ctl/scripts"
chmod -R u+w "$other_ctl"
cp "$scenarios/protected" "$other_project/"
printf '#!/bin/sh\nexit 0\n' >"$other_project/001.sh"
# With a server of the gate's own, as the live gate had (the programs of
# PostgreSQL 16 where this host has them; otherwise the case says so).
other_pg=${SPAWN_GATE_PG_BIN:-/usr/lib/postgresql/16/bin}
if [ -x "$other_pg/postgres" ] && [ -x "$other_pg/initdb" ]; then
    other_status=0
    other_out=$(unset SPAWN_TEST_DATABASE_URL; TMPDIR=$work/other-tmp XDG_CACHE_HOME="$work/caches/other" \
        SPAWN_GATE_PG_BIN=$other_pg \
        sh "$other_ctl/scripts/rsi/gate.sh" --base-only "$repo" "$base" "$other_project" 2>&1) ||
        other_status=$?
    expect "a gate under \$HOME judging another checkout's scenarios: exit 0" "$other_status" 0
    expect "with a server of its own" "$other_out" "| test database: a server of the gate's own"
    expect "its toolchain line names the server's version" \
        "$(printf '%s\n' "$other_out" | grep -E '^\| base cache: toolchain .* server [0-9]{5,6}$' || true)" \
        'server '
    refuse "never none while it runs one" "$other_out" "server none"
    refuse "nor unreadable" "$other_out" "server unreadable"
else
    echo "note: no PostgreSQL programs in $other_pg: the toolchain line's server case is not run"
fi

# 23. The candidate's schema must migrate the base's database
# (rsi/scenarios/check-schema-upgrade.sh, the real check, from a controller
# copy so it finds its scripts/). A base whose schema.sql makes a view
# v(a, b): a candidate that appends a column is accepted; one that puts it
# mid-list is rejected with PostgreSQL's own words (42P16, what refused
# 554a4bd4's deploy); one whose schema does not apply over itself is
# rejected as such. A candidate that adds a column to t in its create table
# alone (no `alter table ... add column if not exists`, which the base's
# database needs: its t exists) is rejected naming the missing column, and
# accepted with the alter.
schema_ctl=$work/schema-ctl
mkdir -p "$schema_ctl/rsi/scenarios"
cp -r "$(dirname "$gate")/.." "$schema_ctl/scripts"
chmod -R u+w "$schema_ctl"
cp "$(dirname "$gate")/../../rsi/scenarios/check-schema-upgrade.sh" "$schema_ctl/rsi/scenarios/"
cp "$scenarios/protected" "$schema_ctl/rsi/scenarios/"
git -C "$seed" checkout -q -B schema-base "$base"
mkdir -p "$seed/crates/spawn-postgres/sql"
printf 'create table if not exists t (a integer, b integer);\ncreate or replace view v as select a, b from t;\n' \
    >"$seed/crates/spawn-postgres/sql/schema.sql"
schema_base=$(commit schema-base)
schema_candidate() { # <name> <schema.sql>: a candidate on the schema base
    git -C "$seed" checkout -q -B "$1" "$schema_base"
    printf '%s\n' "$2" >"$seed/crates/spawn-postgres/sql/schema.sql"
    commit "$1"
}
schema_append=$(schema_candidate schema-append \
    'create table if not exists t (a integer, b integer);
create or replace view v as select a, b, a + b as c from t;')
schema_midlist=$(schema_candidate schema-midlist \
    'create table if not exists t (a integer, b integer);
create or replace view v as select a, a + b as c, b from t;')
schema_twice=$(schema_candidate schema-twice \
    'create table if not exists t (a integer, b integer);
create or replace view v as select a, b from t;
create table t2 (x integer);')
schema_column=$(schema_candidate schema-column \
    'create table if not exists t (a integer, b integer, c integer);
create or replace view v as select a, b from t;')
schema_altered=$(schema_candidate schema-altered \
    'create table if not exists t (a integer, b integer, c integer);
alter table t add column if not exists c integer;
create or replace view v as select a, b from t;')
# On a server of the gate's own (the suite has no shared test server), from
# the host's PostgreSQL programs; without them the case says so.
schema_pg=${SPAWN_GATE_PG_BIN:-/usr/lib/postgresql/16/bin}
schema_judge() { # <candidate>: judge it on the schema base, with a server of its own
    (
        export SPAWN_GATE_PG_BIN="$schema_pg" TMPDIR="$work/schema-tmp" XDG_CACHE_HOME="$work/caches/schema"
        base=$schema_base
        judge "$1" "" "$schema_ctl/rsi/scenarios"
    )
}
if [ -x "$schema_pg/postgres" ] && [ -x "$schema_pg/initdb" ]; then
    mkdir -p "$work/schema-tmp"
    expect "a schema that appends a view's column migrates the base's database" \
        "$(schema_judge "$schema_append")" 'exit=0 {"verdict":"accepted"}'
    expect "the check said so" "$(cat "$work/gate.out")" "migrates the base's database, and applies over itself"
    expect "one that puts it mid-list is rejected" "$(schema_judge "$schema_midlist")" '"verdict":"rejected"'
    expect "with PostgreSQL's words" "$(cat "$work/gate.out")" 'cannot change name of view column "b" to "c"'
    expect "naming what a deploy would do" "$(cat "$work/gate.out")" \
        "the candidate's schema.sql cannot migrate the base's database (a deploy would refuse it the same way)"
    expect "one that does not apply over itself is rejected" "$(schema_judge "$schema_twice")" '"verdict":"rejected"'
    expect "saying so" "$(cat "$work/gate.out")" "applied once but not over itself"
    expect "a column added without its alter is rejected" "$(schema_judge "$schema_column")" '"verdict":"rejected"'
    expect "naming the column a fresh database has" "$(cat "$work/gate.out")" "< t #3 c integer YES"
    expect "with its alter it is accepted" "$(schema_judge "$schema_altered")" 'exit=0 {"verdict":"accepted"}'
    expect "the columns compared" "$(cat "$work/gate.out")" "every table's columns are as a fresh database has them"
else
    echo "note: no PostgreSQL programs in $schema_pg: the schema upgrade case is not run"
fi

# 24. Main red on a scenario (046's lesson: Supply PA's 046 failed on main
# from 62516f9, and every gate read it as an objective not yet met). 071
# passes while `marker` says ok. Judged as a base on A (it passes), then on
# B, a descendant of A where it fails: main is red on 071, said and in the
# verdict, and the candidate's failure of it is not a verdict on the
# candidate. Not red: on a branch that never had A, and when the scenario
# itself changed since A (another blob: a stricter scenario, not a broken
# main).
red=$work/main-red
mkdir -p "$red"
cp "$scenarios/build" "$scenarios/protected" "$red/"
printf '#!/bin/sh\n[ "$(cat marker 2>/dev/null)" = ok ]\n' >"$red/071.sh"
git -C "$seed" checkout -q -B red-a "$base"
printf 'ok\n' >"$seed/marker"
red_a=$(commit red-a)
printf 'broken\n' >"$seed/marker"
red_b=$(commit red-b)
printf 'more\n' >"$seed/unrelated"
red_c=$(commit red-c)
git -C "$seed" checkout -q -B red-side "$base"
printf 'broken\n' >"$seed/marker"
red_side=$(commit red-side)
printf 'more\n' >"$seed/unrelated"
red_side_c=$(commit red-side-c)
red_cache=$work/caches/main-red
expect "071 is solved on A (base only)" \
    "$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_a; base_only "$red"; cat "$work/gate.out")" \
    '| == base: 071.sh: solved'
red_out=$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_b; judge "$red_c" "" "$red")
expect "solved on an ancestor, unsolved on the base: main red, in the verdict" "$red_out" \
    '"main_red_scenarios":["071.sh"]'
expect "and said, naming where it was solved" "$(cat "$work/gate.out")" \
    "| main red: 071.sh was solved on $(printf '%s' "$red_a" | cut -c1-12), an ancestor of this base"
expect "the candidate's failure of it is main's" "$(cat "$work/gate.out")" \
    '| 071.sh fails on the base too: main is red on it (above), not a verdict on the candidate'
refuse "never called an unsolved objective" "$(cat "$work/gate.out")" 'an unsolved objective, not a regression'
expect "and the candidate is judged as before: accepted" "$red_out" 'exit=0 {"verdict":"accepted"'
# The scenarios directory with a trailing slash, as a hand run may type it:
# the same directory, still red (before, "dir//071.sh" had dirname "dir",
# not "dir/", so no index key was written and red never fired).
red_out=$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_b; judge "$red_c" "" "$red/")
expect "the scenarios directory given with a trailing slash: still main red" "$red_out" \
    '"main_red_scenarios":["071.sh"]'
red_out=$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_side; judge "$red_side_c" "" "$red")
refuse "a branch that never had A: not red" "$red_out" 'main_red_scenarios'
expect "an unsolved objective there" "$(cat "$work/gate.out")" \
    '| 071.sh fails on the base too: an unsolved objective, not a regression'
printf '# stricter since A\n' >>"$red/071.sh"
red_out=$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_b; judge "$red_c" "" "$red")
refuse "the scenario changed since A (another blob): not red" "$red_out" 'main_red_scenarios'
refuse "nor said" "$(cat "$work/gate.out")" '| main red:'
# Not red when anything else that decides the result changed since A (rev-f
# F1 on 517965e3): 074 compares marker with a data file beside it, solved on
# A; only that file changes, and B fails it: the scenarios changed, not
# main.
red4=$work/main-red-data
mkdir -p "$red4"
cp "$scenarios/build" "$scenarios/protected" "$red4/"
printf '#!/bin/sh\n[ "$(cat marker 2>/dev/null)" = "$(cat "$(dirname "$0")/074.want")" ]\n' >"$red4/074.sh"
printf 'ok\n' >"$red4/074.want"
expect "074 is solved on A" \
    "$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_a; base_only "$red4"; cat "$work/gate.out")" \
    '| == base: 074.sh: solved'
printf 'nope\n' >"$red4/074.want"
red_out=$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_b; judge "$red_c" "" "$red4")
refuse "a data file beside it changed since A (the same blob): not red" "$red_out" 'main_red_scenarios'
expect "an unsolved objective" "$(cat "$work/gate.out")" '| 074.sh fails on the base too: an unsolved objective, not a regression'
# Not red for a task scenario kept outside the scenarios directory (rev-f
# F2): no other task's gate runs it, so none could see it green again.
red5=$work/main-red-task
mkdir -p "$red5" "$work/elsewhere"
cp "$scenarios/build" "$scenarios/protected" "$red5/"
printf '#!/bin/sh\n[ "$(cat marker 2>/dev/null)" != broken ]\n' >"$work/elsewhere/075.sh"
expect "the task scenario passes on A" \
    "$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_a; judge "$red_c" "$work/elsewhere/075.sh" "$red5")" \
    '"reason":"scenario already passes on the base"'
red_out=$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_b; judge "$red_c" "$work/elsewhere/075.sh" "$red5")
refuse "and fails on B: no main red for it" "$red_out" 'main_red_scenarios'
refuse "nor said" "$(cat "$work/gate.out")" '| main red:'
# The same commit solved and then not (a helper beside the scenario changed:
# another base cache key, the same blob): a flake or the host, never main
# red, which needs an ancestor.
red2=$work/main-red-same
mkdir -p "$red2"
cp "$scenarios/build" "$scenarios/protected" "$red2/"
printf '#!/bin/sh\n[ "$(cat "$(dirname "$0")/072.want")" = "$(cat marker 2>/dev/null)" ]\n' >"$red2/072.sh"
printf 'ok\n' >"$red2/072.want"
expect "072 is solved on A" \
    "$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_a; base_only "$red2"; cat "$work/gate.out")" \
    '| == base: 072.sh: solved'
printf 'other\n' >"$red2/072.want"
refuse "unsolved on that very commit: not main red" \
    "$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_a; base_only "$red2"; cat "$work/gate.out")" \
    '| main red:'
expect "it was judged again there" "$(cat "$work/gate.out")" '| == base: 072.sh: unsolved'
# The index is hidden from the sandbox like the base cache (a tmpfs over it;
# this test's caches lie under a TMPDIR the sandbox does not empty): a
# scenario that looks into it sees nothing, so candidate code can neither
# read nor forge what main solved.
red3=$work/main-red-forge
mkdir -p "$red3"
cp "$scenarios/build" "$scenarios/protected" "$red3/"
printf '#!/bin/sh
echo "index holds: $(ls -A %s 2>/dev/null | tr "\\n" " ")."
' \
    "$red_cache/spawn/gate-solved/$(git -C "$seed" rev-list --max-parents=0 "$red_a" | LC_ALL=C sort | head -n 1)" >"$red3/073.sh"
expect "the index holds 071 and 072 on the host" \
    "$(ls -A "$red_cache/spawn/gate-solved/$(git -C "$seed" rev-list --max-parents=0 "$red_a" | LC_ALL=C sort | head -n 1)" | tr '\n' ' ')" '071.sh'
expect "a scenario that looks into the index: accepted" \
    "$(export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$red_cache"; base=$red_b; judge "$red_c" "" "$red3")" \
    'exit=0 {"verdict":"accepted"'
expect "and sees it empty" "$(cat "$work/gate.out")" '| index holds: .'
refuse "never what main solved" "$(cat "$work/gate.out")" 'index holds: 07'
git -C "$seed" checkout -q main 2>/dev/null || git -C "$seed" checkout -q -B main "$base"

# 25. A task-only scenario (`# rsi: task-only`, 029: a gate cannot judge it)
# is run only as its own task's scenario: 081 passes on the base and fails
# on the candidate, which would be a regression, yet it is neither run on
# the base for another gate nor as a regression, so the candidate is
# accepted; as the task's scenario, 082 is run as any task scenario (fails
# on the base, passes on the candidate).
only=$work/task-only
mkdir -p "$only"
cp "$scenarios/build" "$scenarios/protected" "$only/"
printf '#!/bin/sh\n# rsi: task-only\n[ "$PWD" = "$SPAWN_BASELINE_TREE" ]\n' >"$only/081.sh"
printf '#!/bin/sh\n# rsi: task-only\n[ "$(cat value)" = two ] || exit 1\n' >"$only/082.sh"
expect "a task-only scenario the candidate fails is no regression: accepted" \
    "$(judge "$good" "" "$only")" 'exit=0 {"verdict":"accepted"'
refuse "nor run on the base or the candidate" "$(cat "$work/gate.out")" '081.sh'
expect "as its own task's scenario it is judged: accepted" \
    "$(judge "$good" "$only/082.sh" "$only")" 'exit=0 {"verdict":"accepted"'
expect "run as the task's" "$(cat "$work/gate.out")" 'candidate: 082.sh must pass'

# 26. Preflight (GitHub issue #47): a scenario or check declares what it
# needs of the host (`# needs: controller:<path>`, `tool:<name>`, an absolute
# path), and the gate asks for all of it in one sandbox before the base's
# build and before any scenario: a missing one is `cannot_judge` (exit 6)
# naming the scenario and the prerequisite, in seconds, where the check
# itself would have failed for it at the end of the gate (an owner gate,
# 2026-11-10: check-web.sh, no node_modules, 11 ms, 55 minutes in). The
# controller is under $HOME here, as a real one is: the sandbox shows of it
# only `scripts` and `web/node_modules`, so a path that is on the host and
# not in the sandbox is missing too.
pre_controller=$HOME/pre-controller
pre=$pre_controller/rsi/scenarios
mkdir -p "$pre" "$pre_controller/web/elsewhere"
cp "$scenarios/build" "$scenarios/protected" "$pre/"
printf '#!/bin/sh\necho "301 ran"\n[ -f built ]\n' >"$pre/301.sh"
cat >"$pre/check-needy.sh" <<'EOF_NEEDY'
#!/bin/sh
# What it needs of the host:
# needs: controller:web/node_modules/ tool:sh
# needs: /bin
echo "check-needy ran"
[ -d "$(dirname "$0")/../../web/node_modules" ]
EOF_NEEDY
started=$(date +%s)
expect "a missing prerequisite is no verdict: cannot_judge, naming the scenario and the prerequisite" \
    "$(judge "$good" "" "$pre")" \
    'exit=6 {"cannot_judge":true,"scenario":"check-needy.sh","runs":"none: a prerequisite is missing","prerequisite":"controller:web/node_modules/"}'
expect "in seconds, not after the scenarios" \
    "$([ $(($(date +%s) - started)) -lt 30 ] && echo quick) ($(($(date +%s) - started)) s)" quick
expect "the log names both and where it looked" "$(cat "$work/gate.out")" \
    "| preflight: check-needy.sh needs controller:web/node_modules/ ($pre_controller/web/node_modules/), which the sandbox does not show"
# The integrator quotes a cause only from a line that begins with the
# scenario's name less `.sh` and says "cannot judge" (integrate.rs
# cannot_judge_cause); the preflight's own lines begin with `preflight:`,
# and the record then said the gate's log gave no cause (rev-f N1).
expect "and says it as a scenario would, the form the integrator quotes as the cause" "$(cat "$work/gate.out")" \
    "| check-needy: cannot judge here: the sandbox does not show controller:web/node_modules/ ($pre_controller/web/node_modules/)"
refuse "nothing was built" "$(cat "$work/gate.out")" '| == base: build'
refuse "no scenario ran on the base" "$(cat "$work/gate.out")" '| == base: 301.sh'
refuse "nor on the candidate" "$(cat "$work/gate.out")" ' ran'
expect "the stdout's last line is the fact too" "$(tail -n 1 "$work/gate.out")" '{"v":1,"cannot_judge":true,"scenario":"check-needy.sh"'
expect "a warm (--base-only) runs objectives only: the check's prerequisite is not its business" \
    "$(SPAWN_GATE_VERDICT=$integrator/verdict sh "$gate" --base-only "$repo" "$base" "$pre" >"$work/gate.out" 2>&1 && echo exit=0 || echo "exit=$?")" 'exit=0'
mkdir -p "$pre_controller/web/node_modules"
expect "with the prerequisite there the gate judges as before" "$(judge "$good" "" "$pre")" \
    'exit=0 {"verdict":"accepted"}'
expect "and says the preflight found nothing missing" "$(cat "$work/gate.out")" \
    '| preflight: nothing missing (prerequisites declared: 3, by scenarios: 1)'
expect "the check ran" "$(cat "$work/gate.out")" '| check-needy ran'
# On the host and not in the sandbox: missing, as the scenario would find it.
sed -i 's|^# needs: /bin$|# needs: controller:web/elsewhere/|' "$pre/check-needy.sh"
expect "a path the host has and the sandbox does not show is missing" "$(judge "$good" "" "$pre")" \
    'exit=6 {"cannot_judge":true,"scenario":"check-needy.sh","runs":"none: a prerequisite is missing","prerequisite":"controller:web/elsewhere/"}'
sed -i 's|^# needs: controller:web/elsewhere/$|# needs: tool:no-such-tool-of-the-gate|' "$pre/check-needy.sh"
expect "a tool that is not on PATH is missing" "$(judge "$good" "" "$pre")" \
    '"prerequisite":"tool:no-such-tool-of-the-gate"}'
# An objective's prerequisite stops a warm too: no verdict file, exit 4.
printf '#!/bin/sh\n# needs: tool:no-such-tool-of-the-gate\n[ -f built ]\n' >"$pre/302.sh"
expect "an objective's missing prerequisite ends a warm (exit 4)" \
    "$(SPAWN_GATE_VERDICT=$integrator/verdict sh "$gate" --base-only "$repo" "$base" "$pre" >"$work/gate.out" 2>&1 && echo exit=0 || echo "exit=$?")" 'exit=4'
expect "which says what is missing" "$(cat "$work/gate.out")" \
    '| preflight: 302.sh needs tool:no-such-tool-of-the-gate, which the sandbox does not show'
expect "in the scenario's own name too" "$(cat "$work/gate.out")" \
    '| 302: cannot judge here: the sandbox does not show tool:no-such-tool-of-the-gate'
rm -f "$pre/302.sh"
# A word the gate cannot read is the owner's to correct, never guessed at.
sed -i 's|^# needs: tool:no-such-tool-of-the-gate$|# needs: web/node_modules|' "$pre/check-needy.sh"
expect "a prerequisite in no known form is an abort (exit 3)" "$(judge "$good" "" "$pre")" 'exit=3 '
expect "which names the line" "$(cat "$work/gate.out")" \
    '`# needs: web/node_modules` is not controller:<path>, tool:<name> or an absolute path'

# 27. Results reused from the base (GitHub issue #48): a regression whose
# scenario declares what a run reads of the tree (`# reads: binary
# [<path> ...]`) is not run on the candidate when the candidate's `spawn`
# is, byte for byte, the binary the base's solved result was taken on, and
# what it reads is the same in both trees. The build hook here writes a
# `spawn` from src/main.txt, so a candidate that leaves that file alone
# builds the base's binary. 401 reads the binary alone, 402 a document too,
# 403 declares nothing, 404 is on the serial list, 405 is unsolved on the
# base, and the check has no result on the base at all. 406 and 407 declare
# the binary and name the build's directory, where a tree's other binaries
# are, as CARGO_TARGET_DIR and as the directory of SPAWN_BIN.
reuse_controller=$work/reuse
rdir=$reuse_controller/rsi/scenarios
mkdir -p "$rdir"
cp "$scenarios/protected" "$rdir/"
cat >"$rdir/build" <<'EOF_REUSE'
#!/bin/sh
mkdir -p target/debug
{ printf '#!/bin/sh\n'; printf 'echo "%s"\n' "$(cat src/main.txt)"; } >target/debug/spawn
chmod 755 target/debug/spawn
EOF_REUSE
reuse_scenario() { # <name> <declaration or nothing> [<more commands>]
    {
        printf '#!/bin/sh\n'
        [ -z "$2" ] || printf '%s\n' "$2"
        printf 'echo "%s ran in $(basename "$PWD")"\n' "$1"
        printf '%s\n' "${3:-[ -n \"\$(\"\$SPAWN_BIN\")\" ]}"
    } >"$rdir/$1.sh"
}
reuse_scenario 401 '# reads: binary'
reuse_scenario 402 '# reads: binary docs/guide.md' '[ -n "$("$SPAWN_BIN")" ] && [ -s docs/guide.md ]'
reuse_scenario 403 ''
reuse_scenario 404 '# reads: binary'
reuse_scenario 405 '# reads: binary' 'exit 1'
reuse_scenario 406 '# reads: binary' '[ -n "$("$SPAWN_BIN")" ] && [ ! -e "$CARGO_TARGET_DIR/debug/other" ]'
reuse_scenario 407 '# reads: binary' '[ -n "$("$SPAWN_BIN")" ] && [ ! -e "$(dirname "$SPAWN_BIN")/other" ]'
reuse_scenario check-declared '# reads: binary'
printf '404.sh\n' >"$rdir/serial"
git -C "$seed" checkout -q -B reuse-a "$base"
mkdir -p "$seed/src" "$seed/docs" "$seed/rsi/scenarios"
printf 'v1\n' >"$seed/src/main.txt"
printf 'a guide\n' >"$seed/docs/guide.md"
printf 'notes\n' >"$seed/docs/notes.md"
cp "$rdir/401.sh" "$seed/rsi/scenarios/401.sh"
reuse_a=$(commit reuse-a)
reuse_candidate() { # <name> <file> <content>: a candidate on reuse-a; prints its commit
    git -C "$seed" checkout -q -B "$1" "${4:-$reuse_a}"
    printf '%s\n' "$3" >"$seed/$2"
    commit "$1"
}
reuse_docs=$(reuse_candidate reuse-docs docs/notes.md 'other notes')
reuse_crate=$(reuse_candidate reuse-crate src/main.txt 'v2')
reuse_broken=$(reuse_candidate reuse-broken src/main.txt '')
reuse_copy=$(reuse_candidate reuse-copy rsi/scenarios/401.sh '# another 401')
reuse_guide=$(reuse_candidate reuse-guide docs/guide.md 'another guide')
reuse_judge() { # <base> <candidate> [VAR=value]
    (
        export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$work/caches/reuse" ${3:+"$3"}
        base=$1
        judge "$2" "" "$rdir"
    )
}
reuse_cache=$work/caches/reuse/spawn/gate-base
expect "a candidate that builds the base's binary: the declared scenarios are not run, and the verdict names them" \
    "$(reuse_judge "$reuse_a" "$reuse_docs")" 'exit=0 {"verdict":"accepted","reused":["401.sh","402.sh"]}'
expect "those run and passed are named apart: a result is reused or passed, never both" "$(passed_of)" \
    'passed="403.sh","404.sh"'
reuse_log=$(cat "$work/gate.out")
expect "the log says so per scenario, and why" "$reuse_log" \
    "| == regression: 401.sh must still pass: not run, the base's result (solved) is reused: it declares that a run reads only this of the tree: binary; the candidate's spawn is the binary the base's result was taken on, byte for byte (sha256 "
expect "where the base's result is from" "$reuse_log" "the base's result is a run in this gate; the scenario and the paths it reads are the same in both trees"
expect "the paths one declares are in the reason" "$reuse_log" \
    'reused: it declares that a run reads only this of the tree: binary docs/guide.md;'
expect "and once for all" "$reuse_log" \
    '| reused from the base, not run on the candidate: 401.sh 402.sh (SPAWN_GATE_REUSE=0 runs them)'
expect "the base ran them" "$reuse_log" '| 401 ran in baseline'
refuse "the candidate did not run 401" "$reuse_log" '| 401 ran in candidate'
refuse "nor 402" "$reuse_log" '| 402 ran in candidate'
expect "a scenario that declares nothing is run" "$reuse_log" '| 403 ran in candidate'
expect "one on the serial list is run, whatever it declares" "$reuse_log" '| 404 ran in candidate'
expect "and the log says why" "$reuse_log" \
    '| 404.sh declares what it reads and is run all the same: it is on the serial list'
expect "one the base did not solve is run" "$reuse_log" \
    '| 405.sh declares what it reads and is run all the same: the base did not solve it (unsolved)'
expect "one that names CARGO_TARGET_DIR is run, whatever it declares (rev-f N2)" "$reuse_log" \
    "| 406.sh declares what it reads and is run all the same: 406.sh names the build's directory (CARGO_TARGET_DIR, or SPAWN_BIN's)"
expect "and so is one that names the directory of SPAWN_BIN" "$reuse_log" \
    "| 407.sh declares what it reads and is run all the same: 407.sh names the build's directory (CARGO_TARGET_DIR, or SPAWN_BIN's)"
expect "both ran" "$(printf '%s\n' "$reuse_log" | grep -cE '^\| 40[67] ran in candidate$')" 2
expect "a check has no result on the base: run" "$reuse_log" \
    '| check-declared.sh declares what it reads and is run all the same: only an objective (<digits>.sh) has a result on the base'
expect "a reused result has a stage line of its own" "$reuse_log" \
    '| stage gate reused 0ms regression: 401.sh must still pass'
refuse "a reused result seeds nothing: only a run writes an entry" "$reuse_log" '401.sh: solved on the candidate'
expect "a run does" "$reuse_log" '| 403.sh: solved on the candidate, seeded'
# Six the base solved (401 to 404, 406, 407), four the candidate's runs
# seeded (403, 404, 406, 407).
expect "every solved entry names the binary its run ran" \
    "$(cat "$reuse_cache"/* 2>/dev/null | grep -cE '^binary [0-9a-f]{64}$') of $(cat "$reuse_cache"/* 2>/dev/null | grep -c '^solved$')" '10 of 10'
# The base read whole from the cache: no base build, and the binary the
# entries name is still what the candidate's is compared with.
expect "with the base's results all cached, the same reuse" \
    "$(reuse_judge "$reuse_a" "$reuse_docs")" 'exit=0 {"verdict":"accepted","reused":["401.sh","402.sh"]}'
refuse "the base was not built for it" "$(cat "$work/gate.out")" '| == base: build'
expect "the reason says the result is the cache's" "$(cat "$work/gate.out")" \
    "the base's result is an entry of the base cache, which a run wrote;"
expect "the switch turns it off: everything is run" \
    "$(reuse_judge "$reuse_a" "$reuse_docs" SPAWN_GATE_REUSE=0)" 'exit=0 {"verdict":"accepted"}'
expect "401 ran" "$(cat "$work/gate.out")" '| 401 ran in candidate'
expect "402 ran" "$(cat "$work/gate.out")" '| 402 ran in candidate'
expect "and the log says it is the switch" "$(cat "$work/gate.out")" \
    '| 401.sh declares what it reads and is run all the same: SPAWN_GATE_REUSE=0'
expect "a switch that is neither 0 nor 1 is an abort (exit 3)" \
    "$(reuse_judge "$reuse_a" "$reuse_docs" SPAWN_GATE_REUSE=maybe)" 'exit=3 '
# One byte of the crate: another binary, so nothing is reused.
expect "a candidate that changes the binary: accepted, nothing reused" \
    "$(reuse_judge "$reuse_a" "$reuse_crate")" 'exit=0 {"verdict":"accepted"}'
reuse_log=$(cat "$work/gate.out")
expect "401 ran on it" "$reuse_log" '| 401 ran in candidate'
expect "402 ran on it" "$reuse_log" '| 402 ran in candidate'
expect "and the log says the binaries differ" "$reuse_log" \
    "| 401.sh declares what it reads and is run all the same: the candidate's spawn (sha256 "
refuse "nothing is said to be reused" "$reuse_log" '| reused from the base'
expect "a candidate that breaks the binary is still a regression of a declared scenario" \
    "$(reuse_judge "$reuse_a" "$reuse_broken")" \
    'exit=0 {"verdict":"rejected","reason":"regression: 401.sh fails on the candidate"}'
# The scenario's own file, changed in the candidate's tree: that scenario
# is run; the other declared one is still reused.
expect "a candidate that changes the scenario's file: that one is run" \
    "$(reuse_judge "$reuse_a" "$reuse_copy")" 'exit=0 {"verdict":"accepted","reused":["402.sh"]}'
expect "401 ran" "$(cat "$work/gate.out")" '| 401 ran in candidate'
expect "and the log says why" "$(cat "$work/gate.out")" \
    '| 401.sh declares what it reads and is run all the same: the candidate changes rsi/scenarios/401.sh'
expect "a candidate that changes a path a scenario reads: that one is run" \
    "$(reuse_judge "$reuse_a" "$reuse_guide")" 'exit=0 {"verdict":"accepted","reused":["401.sh"]}'
expect "402 ran" "$(cat "$work/gate.out")" '| 402 ran in candidate'
expect "and the log names the path" "$(cat "$work/gate.out")" \
    '| 402.sh declares what it reads and is run all the same: docs/guide.md, which it reads, differs between the base and the candidate'
# A seeded entry is a run's too (the candidate's, in the gate that accepted
# it): the gate of reuse-crate ran 401 and 402 on that commit, so a
# candidate on it that builds the same binary reuses them.
reuse_next=$(reuse_candidate reuse-next docs/notes.md 'more notes' "$reuse_crate")
expect "a result seeded by a candidate's run is reused on the next base" \
    "$(reuse_judge "$reuse_crate" "$reuse_next")" 'exit=0 {"verdict":"accepted","reused":["401.sh","402.sh"]}'
expect "the base's result was the seed" "$(cat "$work/gate.out")" \
    "| == base: 401.sh: solved (cached, seeded by the gate of $reuse_crate at "
refuse "401 did not run on the candidate" "$(cat "$work/gate.out")" '| 401 ran in candidate'
# The controller's scenario changed since the entry was written: another
# key, so the base runs it again, and what is reused is that run's result,
# never one another version of the scenario earned.
printf '# a comment more\n' >>"$rdir/401.sh"
expect "a scenario the controller changed is run again on the base" \
    "$(reuse_judge "$reuse_a" "$reuse_docs")" 'exit=0 {"verdict":"accepted","reused":["401.sh","402.sh"]}'
reuse_log=$(cat "$work/gate.out")
expect "run there" "$reuse_log" '| 401 ran in baseline'
expect "and that run's result is the one reused" "$reuse_log" \
    "| == regression: 401.sh must still pass: not run, the base's result (solved) is reused"
# An entry that names no binary (another gate's, an older one's): the gate
# does not guess what it was taken on.
for entry in "$reuse_cache"/*; do
    case "$entry" in *.lock) continue ;; esac
    if grep -q '^binary ' "$entry"; then sed -i '/^binary /d' "$entry"; fi
done
expect "an entry that names no binary is believed and never reused from" \
    "$(reuse_judge "$reuse_a" "$reuse_docs")" 'exit=0 {"verdict":"accepted"}'
expect "the log says so" "$(cat "$work/gate.out")" \
    "| 401.sh declares what it reads and is run all the same: the base's result names no binary it was taken on"
expect "and 401 ran" "$(cat "$work/gate.out")" '| 401 ran in candidate'
# A binary line that is not whole makes the entry a miss, judged again.
for entry in "$reuse_cache"/*; do
    case "$entry" in *.lock) continue ;; esac
    [ "$(cat "$entry")" != solved ] || printf 'solved\nbinary abc\n' >"$entry"
done
expect "an entry whose binary line is not a sha256 is a miss" \
    "$(reuse_judge "$reuse_a" "$reuse_docs")" 'exit=0 {"verdict":"accepted","reused":["401.sh","402.sh"]}'
expect "judged again on the base" "$(cat "$work/gate.out")" \
    '| == base: 401.sh: its cache entry cannot be read; judged again'

# Sibling spawn-hc binary snapshot and joint binary_hash invalidation.
rdir_hc_ctrl=$work/reuse-hc
rdir_hc=$rdir_hc_ctrl/rsi/scenarios
mkdir -p "$rdir_hc"
cp "$scenarios/protected" "$rdir_hc/"
cat >"$rdir_hc/build" <<'EOF_REUSE_HC'
#!/bin/sh
mkdir -p target/debug
{ printf '#!/bin/sh\n'; printf 'echo "%s"\n' "$(cat src/main.txt)"; printf '"$(dirname "$0")/spawn-hc"\n'; } >target/debug/spawn
{ printf '#!/bin/sh\n'; printf 'echo "hc:%s"\n' "$(cat src/hc.txt)"; } >target/debug/spawn-hc
chmod 755 target/debug/spawn target/debug/spawn-hc
EOF_REUSE_HC
reuse_scenario_hc() {
    {
        printf '#!/bin/sh\n'
        printf '# reads: binary\n'
        printf 'echo "401hc ran in $(basename "$PWD")"\n'
        printf 'out=$("$SPAWN_BIN") || exit 1\n'
        printf 'echo "$out"\n'
        printf 'case "$out" in *"hc:"*) ;; *) exit 1 ;; esac\n'
    } >"$rdir_hc/401.sh"
}
reuse_scenario_hc
git -C "$seed" checkout -q -B reuse-hc-base "$reuse_a"
printf 'hc-v1\n' >"$seed/src/hc.txt"
cp "$rdir_hc/401.sh" "$seed/rsi/scenarios/401.sh"
reuse_hc_base=$(commit reuse-hc-base)
reuse_hc_docs=$(reuse_candidate reuse-hc-docs docs/notes.md 'more hc notes' "$reuse_hc_base")
reuse_hc_changed=$(reuse_candidate reuse-hc-changed src/hc.txt 'hc-v2' "$reuse_hc_base")
reuse_hc_judge() {
    (
        export SPAWN_GATE_JOBS=2 XDG_CACHE_HOME="$work/caches/reuse-hc"
        base=$reuse_hc_base
        judge "$1" "" "$rdir_hc"
    )
}
expect "sibling spawn-hc is snapshotted and docs-only candidate reuses 401.sh" \
    "$(reuse_hc_judge "$reuse_hc_docs")" 'exit=0 {"verdict":"accepted","reused":["401.sh"]}'
expect "baseline ran with sibling spawn-hc snapshotted in target/gate" \
    "$(cat "$work/gate.out")" '| hc:hc-v1'
expect "changing only sibling spawn-hc invalidates # reads: binary even when spawn itself is unchanged" \
    "$(reuse_hc_judge "$reuse_hc_changed")" 'exit=0 {"verdict":"accepted"}'
hc_changed_log=$(cat "$work/gate.out")
expect "401hc re-ran on candidate after spawn-hc change" "$hc_changed_log" '| 401hc ran in candidate'
expect "candidate ran updated sibling spawn-hc" "$hc_changed_log" '| hc:hc-v2'
expect "reason notes binary hash changed" "$hc_changed_log" '| 401.sh declares what it reads and is run all the same: the candidate'\''s spawn (sha256 '

git -C "$seed" checkout -q main 2>/dev/null || git -C "$seed" checkout -q -B main "$base"

# 28. What is never cached (GitHub issue #29): a base run that could not
# judge writes no entry, and the exit code alone says which run that is.
# 501's driver asks the fake server of case 9 for a count and takes its
# first, second and fourth asks as unanswered: a transport error, which a
# harness reports as its own (exit 2). Supply PA's reported "fetch failed:
# other side closed" as a failed assertion (exit 1), and two such runs on
# the base were a cached `unsolved`: every later gate on that base took a
# candidate that broke the objective. The third ask is an assertion that
# fails (exit 1), and from the fifth on the scenario judges the tree.
transport=$work/transport
mkdir -p "$transport"
cp "$scenarios/protected" "$scenarios/build" "$objectives/server-client" "$transport/"
cat >"$transport/501.sh" <<'EOF'
#!/bin/sh
case "$(sh "$(dirname "$0")/server-client" count)" in
1 | 2 | 4)
    echo "501: FAIL: GET /orders: no answer from the server (fetch failed: other side closed)"
    exit 2
    ;;
3)
    echo "501: FAIL: the order was not confirmed"
    exit 1
    ;;
esac
[ "$(cat value)" != three ]
EOF
# A candidate that breaks 501, and 511 below.
branch breaks-objective
printf 'three\n' >"$seed/value"
breaks=$(commit breaks-objective)
git -C "$seed" checkout -q main 2>/dev/null || git -C "$seed" checkout -q -B main "$base"
never_judge() { # <cache name> <scenarios> [VAR=value]: the gate on that candidate, the fake server its test database
    (
        export SPAWN_TEST_DATABASE_URL="postgres://u:p@$(printf '%s' "$server_dir" | sed 's|/|%2F|g')/db" ${3:+"$3"}
        with_jobs 1 "$1" "$breaks" "$2"
    )
}
# never_cached <cache name>: the results that base cache holds, a word each.
never_cached() {
    for entry in "$work/caches/$1/spawn/gate-base"/*; do
        case "$entry" in *.lock) continue ;; esac
        if [ -f "$entry" ]; then head -n 1 "$entry"; fi
    done | tr '\n' ' '
}
server reset >/dev/null
expect "a transport error on the base is a host fault, no verdict" "$(never_judge transport "$transport")" \
    'exit=6 {"host_fault":true,"scenario":"501.sh","on":"base","runs":"2"'
expect "and nothing is cached" "[$(never_cached transport)]" '[]'
expect "a second one, in the next gate: judged again, the same fact" "$(never_judge transport "$transport")" \
    'exit=6 {"host_fault":true,"scenario":"501.sh","on":"base","runs":"2"'
expect "run, not read" "$(cat "$work/gate.out")" '| == base: 501.sh'
expect "and still nothing cached" "[$(never_cached transport)]" '[]'
expect "an assertion's exit 1 and then a transport error do not agree: a host fault" \
    "$(never_judge transport "$transport")" \
    'exit=6 {"host_fault":true,"scenario":"501.sh","on":"base","runs":"1, then 2"'
expect "so no unsolved is cached" "[$(never_cached transport)]" '[]'
expect "once the server answers, the base solves it and the candidate is still checked for it" \
    "$(never_judge transport "$transport")" \
    'exit=0 {"verdict":"rejected","reason":"regression: 501.sh fails on the candidate"}'
expect "by a run on the base" "$(cat "$work/gate.out")" '| base results from the cache: none; run on the base: 501.sh'
expect "whose result is the only entry" "[$(never_cached transport)]" '[solved ]'
# A run the gate itself lost (no status of it) is no exit 1 either: it read
# as one, and two of them cached `unsolved` for an objective the base
# solves, so the candidate that breaks it was accepted.
lost=$work/lost
mkdir -p "$lost"
cp "$scenarios/protected" "$scenarios/build" "$lost/"
printf '#!/bin/sh\n[ "$(cat value)" != three ]\n' >"$lost/511.sh"
expect "a base run that left no status is a host fault, not an unsolved objective" \
    "$(never_judge lost "$lost" SPAWN_GATE_TEST_LOST_RUN=511.sh)" \
    'exit=6 {"host_fault":true,"scenario":"511.sh","on":"base","runs":"4"'
expect "the log says the gate lost it" "$(cat "$work/gate.out")" \
    '| gate: the run of 511.sh left no status: the gate lost it (not an exit of the scenario'
expect "and nothing is cached" "[$(never_cached lost)]" '[]'
expect "the next gate judges it, and the candidate that breaks it is rejected" \
    "$(never_judge lost "$lost")" \
    'exit=0 {"verdict":"rejected","reason":"regression: 511.sh fails on the candidate"}'

# 29. Three classes of a failing regression (the owner, 2026-11-10, after a
# gate rejected valid work on 028, whose timing check failed on main itself
# at that load): a numbered scenario the base solved that fails on the
# candidate is run again there and then on the base, now, and only one the
# base passes twice is the candidate's failure. A validator below fails by
# a schedule, whatever the tree says: its n-th run in a tree (it leaves a
# mark there) passes (P), fails its assertion (F) or cannot run (H: exit
# 2) by the n-th letter, the base's tree (value is one) and the
# candidate's each with its schedule. The base's first run is the base
# phase's, before any candidate code; a run past the schedule passes.
classes=$work/classes
class_dir() { # <name>: a scenarios directory, and a base cache, of its own
    mkdir -p "$classes/$1"
    cp "$scenarios/protected" "$scenarios/build" "$classes/$1/"
}
scheduled() { # <dir> <name> <the base's schedule> <the candidate's>
    cat >"$classes/$1/$2.sh" <<EOF
#!/bin/sh
n=1
while [ -e "ran.$2.\$n" ]; do n=\$((n + 1)); done
: >"ran.$2.\$n"
if [ "\$(cat value)" = one ]; then schedule=$3; else schedule=$4; fi
echo "$2 run \$n in \$(basename "\$PWD") at \$(date +%s%N)"
case "\$(printf '%s' "\$schedule" | cut -c"\$n")" in
F) echo "$2: FAIL: too slow"; exit 1 ;;
H) echo "$2: harness: no answer"; exit 2 ;;
S) sleep 3; echo "$2: slow pass" ;;
esac
exit 0
EOF
}
class_jobs=1
class_judge() { # <dir> <candidate> [VAR=value ...]: $class_jobs runs at a time
    (
        class_name=$1 class_candidate=$2
        shift 2
        [ $# -eq 0 ] || export "$@"
        with_jobs "$class_jobs" "class-$class_name" "$class_candidate" "$classes/$class_name"
    )
}
# A candidate failure: the candidate fails it twice, the base passes it
# twice, now. 710 is an objective nobody solved: no regression, no rerun.
class_dir only
printf '#!/bin/sh\n[ -f solved ]\n' >"$classes/only/710.sh"
printf '#!/bin/sh\necho "711 ran in $(basename "$PWD")"\n[ "$(cat value)" != three ]\n' >"$classes/only/711.sh"
expect "a regression that fails on the candidate and passes on the base is rejected, as before" \
    "$(class_judge only "$breaks")" 'exit=0 {"verdict":"rejected","reason":"regression: 711.sh fails on the candidate"}'
class_log=$(cat "$work/gate.out")
expect "after a second run on the candidate" "$class_log" \
    '| == regression: 711.sh must still pass (again: a failing regression runs twice)'
expect "and two on the base, run now" "$class_log" \
    '| == base: 711.sh (it failed on the candidate: does the base pass it now?) (again)'
expect "the log says the class: a candidate failure" "$class_log" \
    '| 711.sh fails on the candidate (1, then 1) and passes on the base, run now (0, then 0): candidate failure'
expect "twice on the candidate, and three times on the base with the base phase's run" \
    "$(printf '%s\n' "$class_log" | grep -c '^| 711 ran in candidate$') and $(printf '%s\n' "$class_log" | grep -c '^| 711 ran in baseline$')" \
    '2 and 3'
expect "an objective the base did not solve is no regression" "$class_log" \
    '| 710.sh fails on the base too: an unsolved objective, not a regression'
refuse "and is not run again" "$class_log" '710.sh must still pass (again'
# A validator defect, and a cached `solved` that is not believed for it.
# 721 is too slow on a loaded host, whatever the tree. The load is a
# comment in the `serial` list beside it: a file every run reads and no
# base cache key holds, as no key holds the host's load. Quiet for the
# base's run, which is cached, and loaded from then on.
class_dir defect
cat >"$classes/defect/721.sh" <<'EOF'
#!/bin/sh
! grep -q '^# load: high$' "$(dirname "$0")/serial" || { echo "721: FAIL: too slow"; exit 1; }
EOF
printf '#!/bin/sh\necho "722 ran in $(basename "$PWD")"\n' >"$classes/defect/722.sh"
printf '#!/bin/sh\n[ "$(cat value)" != three ]\n' >"$classes/defect/723.sh"
printf '# load: quiet\n' >"$classes/defect/serial"
expect "a gate in which nothing fails" "$(class_judge defect "$good")" 'exit=0 {"verdict":"accepted"}'
refuse "pays nothing: no second run" "$(cat "$work/gate.out")" '(again: a failing regression'
refuse "and no base run after the candidate's" "$(cat "$work/gate.out")" 'does the base pass it now'
printf '# load: high\n' >"$classes/defect/serial"
expect "a validator that fails on the base too is no rejection: for a task's candidate, no verdict" \
    "$(class_judge defect "$good")" \
    'exit=6 {"host_fault":true,"scenario":"721.sh","on":"candidate and base","runs":"1, then 1 on the candidate; 1 on the base, run now","reason":"validator defect: 721.sh fails on the base too'
class_log=$(cat "$work/gate.out")
expect "the fact names the class and the validator" "$(cat "$integrator/verdict")" \
    '"evidence":"validator_defect","validator_defects":["721.sh"]'
refuse "and is no verdict" "$(cat "$integrator/verdict")" '"verdict"'
expect "the base's result was the cache's, taken on a quiet host" "$class_log" '| == base: 721.sh: solved (cached)'
expect "and is not what decided: the base was run now" "$class_log" \
    '| == base: 721.sh (it failed on the candidate: does the base pass it now?)'
expect "the log says the class: a validator defect" "$class_log" \
    "| 721.sh fails on the candidate and on the base, run now (1, then 1 on the candidate; 1 on the base, run now): validator defect (fails on the base too, under the same conditions), not a rejection; no verdict on a task's candidate"
expect "the owner's own candidate is judged on the rest and accepted, the validator named" \
    "$(class_judge defect "$good" SPAWN_GATE_OWNER_CANDIDATE=1)" \
    'exit=0 {"verdict":"accepted","validator_defects":["721.sh"]}'
expect "the regressions that passed do not include the validator defect" "$(passed_of)" 'passed="722.sh"'
expect "the rest was judged" "$(cat "$work/gate.out")" '| 722 ran in candidate'
expect "and the log says whose candidate goes on" "$(cat "$work/gate.out")" \
    "validator defect (fails on the base too, under the same conditions), not a rejection; the owner's candidate is judged on the rest"
expect "the owner's candidate is still rejected for a failure of its own, the defect named beside it" \
    "$(class_judge defect "$breaks" SPAWN_GATE_OWNER_CANDIDATE=1)" \
    'exit=0 {"verdict":"rejected","reason":"regression: 723.sh fails on the candidate","validator_defects":["721.sh"]}'
expect "a SPAWN_GATE_OWNER_CANDIDATE that is neither 0 nor 1 is an abort (exit 3)" \
    "$(class_judge defect "$good" SPAWN_GATE_OWNER_CANDIDATE=yes)" 'exit=3 '
# Isolation: on a shared test server (the fake one of case 9: the gate has
# none of its own) the base's run after the candidate's saw what the
# candidate's runs left there, so its failure is evidence of nothing, for
# the owner's candidate too. With no test database at all, nothing is
# shared, and the same runs are a validator defect.
class_dir shared
scheduled shared 725 PF FF
expect "on a shared test server a base that fails after the candidate ran is cannot judge, the owner's too" \
    "$(class_judge shared "$good" SPAWN_GATE_OWNER_CANDIDATE=1 \
        SPAWN_TEST_DATABASE_URL="postgres://u:p@$(printf '%s' "$server_dir" | sed 's|/|%2F|g')/db")" \
    'exit=6 {"host_fault":true,"scenario":"725.sh","on":"candidate and base","runs":"1, then 1 on the candidate; 1 on the base, run now"'
expect "the log says why" "$(cat "$work/gate.out")" \
    "but on the test server the candidate's runs used (a shared one: the gate has no server of its own, SPAWN_GATE_PG_BIN or SPAWN_GATE_PG_IMAGE), where the base's failure may be the candidate's doing (1, then 1 on the candidate; 1 on the base, run now): infrastructure (cannot judge), no verdict"
refuse "and it is not called a validator defect" "$(cat "$integrator/verdict")" 'validator_defect'
expect "with no test database to share, the same runs are a validator defect" \
    "$(class_judge shared "$good" SPAWN_GATE_OWNER_CANDIDATE=1)" \
    'exit=0 {"verdict":"accepted","validator_defects":["725.sh"]}'
# Isolation: the base's run after the candidate's is beside nothing else of
# the gate. 792, a neighbour on the candidate, lasts until 791's two
# candidate runs have left their marks and 2 s more, the time in which the
# base's run would otherwise start: it starts only after 792 has ended.
class_dir apart
scheduled apart 791 PF FF
cat >"$classes/apart/792.sh" <<'EOF'
#!/bin/sh
[ "$(cat value)" != one ] || exit 0
n=0
until [ -e ran.791.2 ] || [ "$n" -ge 600 ]; do sleep 0.1; n=$((n + 1)); done
sleep 2
echo "792 ended at $(date +%s%N)"
EOF
class_jobs=2
expect "two at a time: a validator defect beside a neighbour" \
    "$(class_judge apart "$good" SPAWN_GATE_OWNER_CANDIDATE=1)" \
    'exit=0 {"verdict":"accepted","validator_defects":["791.sh"]}'
class_jobs=1
apart_base=$(sed -n 's/^| 791 run 2 in baseline at \([0-9]*\)$/\1/p' "$work/gate.out")
apart_neighbour=$(sed -n 's/^| 792 ended at \([0-9]*\)$/\1/p' "$work/gate.out")
expect "the base's run after the candidate's started once the neighbour had ended" \
    "$([ -n "$apart_base" ] && [ -n "$apart_neighbour" ] && [ "$apart_neighbour" -le "$apart_base" ] && echo alone) (792 ended at ${apart_neighbour:-nothing}, the base's run began at ${apart_base:-nothing})" \
    alone
# Failing and then passing on the candidate. A base that fails one of its
# two runs now: the validator's defect all the same.
class_dir flaky
scheduled flaky 731 PPF FP
expect "failed then passed on the candidate, and the base fails one of two: a validator defect" \
    "$(class_judge flaky "$good")" \
    'exit=6 {"host_fault":true,"scenario":"731.sh","on":"candidate and base","runs":"1, then 0 on the candidate; 0, then 1 on the base, run now","reason":"validator defect:'
# The base passes both: a third run on the candidate. One failure of three
# is unstable on the candidate: no verdict, never accepted on it.
class_dir unstable
scheduled unstable 741 PPP FPP
expect "one failure of three on the candidate, a clean base: unstable, cannot judge (exit 6)" \
    "$(class_judge unstable "$good" SPAWN_GATE_OWNER_CANDIDATE=1)" \
    'exit=6 {"cannot_judge":true,"scenario":"741.sh","runs":"1, then 0, then 0 on the candidate; 0, then 0 on the base, run now","reason":"unstable on the candidate:'
expect "the log says so in the words the integrator quotes" "$(cat "$work/gate.out")" \
    '| 741: cannot judge: unstable on the candidate (1, then 0, then 0 on the candidate; 0, then 0 on the base, run now)'
expect "and the class" "$(cat "$work/gate.out")" \
    'unstable on the candidate, neither a pass nor a candidate failure: infrastructure (cannot judge), no verdict'
refuse "never a verdict, the owner's candidate neither" "$(cat "$integrator/verdict")" '"verdict"'
# Two failures of three: the candidate's.
class_dir twice
scheduled twice 751 PPP FPF
expect "two failures of three on the candidate, a clean base: rejected" \
    "$(class_judge twice "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: 751.sh fails on the candidate"}'
expect "as a candidate failure" "$(cat "$work/gate.out")" \
    '| 751.sh fails on the candidate (1, then 0, then 1) and passes on the base, run now (0, then 0): candidate failure'
# Only an exit 1 votes against the candidate: an exit 2 is the harness's
# (056 in judging 01a1cc27de: 2, then 0, then 2 was rejected as a candidate
# failure). Two 2s around a pass, a clean base: cannot judge, never a
# rejection, never accepted.
class_dir harnessmix
scheduled harnessmix 755 PPP HPH
expect "2, then 0, then 2 on the candidate, a clean base: harness on the candidate, cannot judge (exit 6)" \
    "$(class_judge harnessmix "$good")" \
    'exit=6 {"cannot_judge":true,"scenario":"755.sh","runs":"2, then 0, then 2 on the candidate; 0, then 0 on the base, run now","reason":"harness on the candidate:'
expect "said in the words the integrator quotes" "$(cat "$work/gate.out")" \
    '| 755: cannot judge: harness on the candidate (2, then 0, then 2 on the candidate; 0, then 0 on the base, run now)'
refuse "not a candidate failure" "$(cat "$work/gate.out")" '755.sh fails on the candidate'
refuse "never a verdict" "$(cat "$integrator/verdict")" '"verdict"'
# Every candidate run has its stage line, failing ones included (the lead,
# 2026-11-13: gate time lost to failures is measured from them).
expect "a stage line for each of the three candidate runs, with its exit" \
    "count=$(grep -cE '^\| stage gate exit [0-9]+ [0-9]+ms regression: 755\.sh must still pass( \(again\)| \(a third run\))?$' "$work/gate.out")." 'count=3.'
# 2, then 2: the harness twice, no exit 1: cannot judge as well.
class_dir harnesstwice
scheduled harnesstwice 756 PPP HH
expect "2, then 2 on the candidate, a clean base: harness on the candidate, cannot judge" \
    "$(class_judge harnesstwice "$good")" \
    'exit=6 {"cannot_judge":true,"scenario":"756.sh","runs":"2, then 2 on the candidate; 0, then 0 on the base, run now","reason":"harness on the candidate:'
# 1, then 1: two failed checks, a clean base: a candidate failure, as
# always (711 above too), with a stage line for each run.
class_dir votestwice
scheduled votestwice 757 PPP FF
expect "1, then 1 on the candidate, a clean base: rejected" \
    "$(class_judge votestwice "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: 757.sh fails on the candidate"}'
expect "as a candidate failure" "$(cat "$work/gate.out")" \
    '| 757.sh fails on the candidate (1, then 1) and passes on the base, run now (0, then 0): candidate failure'
expect "a stage line for each of its two failing candidate runs" \
    "count=$(grep -cE '^\| stage gate exit 1 [0-9]+ms regression: 757\.sh must still pass( \(again\))?$' "$work/gate.out")." 'count=2.'
# 1, then 0, then 2: one failed check, then the harness: not two votes.
class_dir votemix
scheduled votemix 758 PPP FPH
expect "1, then 0, then 2 on the candidate, a clean base: harness on the candidate, cannot judge" \
    "$(class_judge votemix "$good")" \
    'exit=6 {"cannot_judge":true,"scenario":"758.sh","runs":"1, then 0, then 2 on the candidate; 0, then 0 on the base, run now","reason":"harness on the candidate:'
# 1, then 2 and 2, then 1: one failed check and no pass, the other run the
# harness's (a candidate that fouls its own server, as 105 above): still a
# candidate failure.
class_dir onevote
scheduled onevote 759 PPP FH
expect "1, then 2 on the candidate, a clean base: rejected" \
    "$(class_judge onevote "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: 759.sh fails on the candidate"}'
expect "as a candidate failure" "$(cat "$work/gate.out")" \
    '| 759.sh fails on the candidate (1, then 2) and passes on the base, run now (0, then 0): candidate failure'
class_dir onevoteafter
scheduled onevoteafter 760 PPP HF
expect "2, then 1 on the candidate, a clean base: rejected" \
    "$(class_judge onevoteafter "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: 760.sh fails on the candidate"}'
expect "as a candidate failure" "$(cat "$work/gate.out")" \
    '| 760.sh fails on the candidate (2, then 1) and passes on the base, run now (0, then 0): candidate failure'
# 2, then 0, then 0 and 2, then 0, then 1: no two failed checks and a pass
# beside them (rev-e N1 on ec2fa0f6). 2,0,0 was unstable and 2,0,1 a
# candidate failure before this rule; both are cannot_judge now, never a
# rejection, never accepted.
class_dir harnesspass
scheduled harnesspass 762 PPP HPP
expect "2, then 0, then 0 on the candidate, a clean base: harness on the candidate, cannot judge" \
    "$(class_judge harnesspass "$good")" \
    'exit=6 {"cannot_judge":true,"scenario":"762.sh","runs":"2, then 0, then 0 on the candidate; 0, then 0 on the base, run now","reason":"harness on the candidate:'
class_dir harnessvote
scheduled harnessvote 763 PPP HPF
expect "2, then 0, then 1 on the candidate, a clean base: harness on the candidate, cannot judge (was a candidate failure)" \
    "$(class_judge harnessvote "$good")" \
    'exit=6 {"cannot_judge":true,"scenario":"763.sh","runs":"2, then 0, then 1 on the candidate; 0, then 0 on the base, run now","reason":"harness on the candidate:'
refuse "not a candidate failure" "$(cat "$work/gate.out")" '763.sh fails on the candidate'

# Like for like before a rejection (design-gate-like-for-like.md, R2): two
# exit 1s at load (SPAWN_GATE_JOBS 4) run once more on the candidate alone,
# on a fresh server, as the base's runs did. The candidate's third run is
# that run alone (index 3 of its schedule).
alone_stage() { # <scenario number>: its candidate stage lines, loaded and alone
    printf 'loaded=%s alone=%s.' \
        "$(grep -cE "^\| stage gate exit [0-9]+ [0-9]+ms regression: $1\.sh must still pass( \(again\)| \(a third run\))?\$" "$work/gate.out")" \
        "$(grep -cE "^\| stage gate exit [0-9]+ [0-9]+ms regression: $1\.sh must still pass \(alone\)\$" "$work/gate.out")"
}
class_jobs=4
# 764: 1, then 1 at load, 0 alone, the base 0, then 0: load-sensitive,
# cannot judge, never accepted (D1).
class_dir loadsens
scheduled loadsens 764 PPP FFP
expect "1, then 1 at 4 at a time and 0 alone on the candidate, a clean base: load-sensitive, cannot judge" \
    "$(class_judge loadsens "$good")" \
    'exit=6 {"cannot_judge":true,"scenario":"764.sh","runs":"1, then 1 at 4 at a time, then 0 alone on the candidate; 0, then 0 on the base, run now","reason":"load-sensitive on the candidate: fails at 4 at a time (1, then 1), passes alone (0) as the base does (0, then 0): no verdict","load_sensitive":[{"scenario":"764.sh","runs":"1, then 1 at 4 at a time; 0 alone","base":"0, then 0 alone","solo_ms":'
expect "the log line the integrator quotes" "$(cat "$work/gate.out")" \
    "| 764.sh: load-sensitive: fails at 4 at a time (1, then 1), passes alone (0) as the base does (0, then 0): not this candidate's failure; root fix wanted"
expect "and the cause" "$(cat "$work/gate.out")" \
    '| 764: cannot judge: load-sensitive on the candidate: fails at 4 at a time (1, then 1), passes alone (0) as the base does (0, then 0): no verdict'
expect "two stage lines at load and one alone" "$(alone_stage 764)" 'loaded=2 alone=1.'
refuse "never accepted" "$(cat "$work/gate.out")" '"verdict":"accepted"'
# 765: 1, then 1 at load, 1 alone: the candidate failure stands.
class_dir loadfail
scheduled loadfail 765 PPP FFF
expect "1, then 1 at load and 1 alone: rejected" \
    "$(class_judge loadfail "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: 765.sh fails on the candidate"}'
expect "as a candidate failure, alone too" "$(cat "$work/gate.out")" \
    '| 765.sh fails on the candidate (1, then 1 at 4 at a time, then 1 alone) and passes on the base, run now (0, then 0): candidate failure, alone too'
expect "with its stage line alone" "$(alone_stage 765)" 'loaded=2 alone=1.'
# 765b: 1, then 0, then 1 at load (two votes of three), 1 alone: rejected.
class_dir loadthird
scheduled loadthird 771 PPP FPFF
expect "1, then 0, then 1 at load and 1 alone: rejected" \
    "$(class_judge loadthird "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: 771.sh fails on the candidate"}'
expect "three runs at load and one alone" "$(alone_stage 771)" 'loaded=3 alone=1.'
# 766: 1, then 1 at load, 2 alone: the harness's, cannot judge.
class_dir loadharness
scheduled loadharness 766 PPP FFH
expect "1, then 1 at load and 2 alone: harness on the candidate (solo), cannot judge" \
    "$(class_judge loadharness "$good")" \
    'exit=6 {"cannot_judge":true,"scenario":"766.sh","runs":"1, then 1 at 4 at a time, then 2 alone on the candidate; 0, then 0 on the base, run now","reason":"harness on the candidate (solo):'
# 767b (769): on the serial list, its runs were alone already: no run alone.
class_dir loadserial
scheduled loadserial 769 PPP FF
printf '769.sh\n' >"$classes/loadserial/serial"
expect "1, then 1 on the serial list at 4 at a time: rejected with no run alone" \
    "$(class_judge loadserial "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: 769.sh fails on the candidate"}'
expect "two stage lines, none alone" "$(alone_stage 769)" 'loaded=2 alone=0.'
# 5a-alone (objective 208 (c), rev-f on #28): a check, likewise. Two exit
# 1s at load and a pass on the base, which runs alone: the candidate runs
# once more alone, on a fresh server, before any rejection. Its schedule's
# third run is that run alone.
check_stage() { # its candidate stage lines: loaded and alone
    printf 'loaded=%s alone=%s.' \
        "$(grep -cE "^\| stage gate exit [0-9]+ [0-9]+ms regression: check-zz\.sh must still pass( \(again\))?\$" "$work/gate.out")" \
        "$(grep -cE "^\| stage gate exit [0-9]+ [0-9]+ms regression: check-zz\.sh must still pass \(alone\)\$" "$work/gate.out")"
}
class_dir checkload
scheduled checkload check-zz PPP FFP
expect "a check: 1, then 1 at 4 at a time and 0 alone, the base passes alone: load-sensitive, cannot judge" \
    "$(class_judge checkload "$good")" \
    'exit=6 {"cannot_judge":true,"scenario":"check-zz.sh","runs":"1, then 1 at 4 at a time, then 0 alone on the candidate; 0 on the base, run now","reason":"load-sensitive on the candidate: fails at 4 at a time (1, then 1), passes alone (0) as the base does (0): no verdict"'
expect "two stage lines at load and one alone" "$(check_stage)" 'loaded=2 alone=1.'
refuse "never a rejection" "$(cat "$work/gate.out")" '"verdict":"rejected"'
class_dir checkfail
scheduled checkfail check-zz PPP FFF
expect "a check: 1, then 1 at load and 1 alone: rejected" \
    "$(class_judge checkfail "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: check-zz.sh fails on the candidate"}'
expect "as a candidate failure, alone too" "$(cat "$work/gate.out")" \
    '| check-zz.sh fails on the candidate (1, then 1 at 4 at a time, then 1 alone) and passes on the base, run now (0): candidate failure, alone too'
expect "with its stage line alone" "$(check_stage)" 'loaded=2 alone=1.'
expect "saying the base ran beside the other runs" "$(cat "$work/gate.out")" \
    'the base passes it beside the gate'"'"'s other runs: once more on the candidate, alone, on a fresh test server'
class_dir checkserial
scheduled checkserial check-zz PPP FF
printf 'check-zz.sh\n' >"$classes/checkserial/serial"
expect "a check on the serial list: 1, then 1 at 4 at a time: rejected with no run alone" \
    "$(class_judge checkserial "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: check-zz.sh fails on the candidate"}'
expect "two stage lines, none alone" "$(check_stage)" 'loaded=2 alone=0.'
# 768: 1, then 1 at load, 0 alone but slower than the base by twice and the
# slack (SPAWN_GATE_SOLO_SLOW_MS 1000 here, 15 s on a host): rejected.
class_dir loadslow
scheduled loadslow 768 PPP FFS
expect "1, then 1 at load, 0 alone but slow: rejected, slower alone" \
    "$(class_judge loadslow "$good" SPAWN_GATE_SOLO_SLOW_MS=1000)" \
    'exit=0 {"verdict":"rejected","reason":"regression: 768.sh fails on the candidate: slower alone than the base (alone '
expect "with its stage line alone" "$(alone_stage 768)" 'loaded=2 alone=1.'
# 772: slower alone than twice the base but not by the slack (60 s here):
# load-sensitive, not rejected: the slow rule needs both (rev-e N2).
class_dir loadslowish
scheduled loadslowish 772 PPP FFS
expect "1, then 1 at load, 0 alone, slower than twice the base but within the slack: load-sensitive" \
    "$(class_judge loadslowish "$good" SPAWN_GATE_SOLO_SLOW_MS=60000)" \
    'exit=6 {"cannot_judge":true,"scenario":"772.sh","runs":"1, then 1 at 4 at a time, then 0 alone on the candidate;'
# 773: 1, then 0, then 1 at load and 0 alone: load-sensitive (rev-e N3).
class_dir loadthirdpass
scheduled loadthirdpass 773 PPP FPFP
expect "1, then 0, then 1 at load and 0 alone: load-sensitive, cannot judge" \
    "$(class_judge loadthirdpass "$good")" \
    'exit=6 {"cannot_judge":true,"scenario":"773.sh","runs":"1, then 0, then 1 at 4 at a time, then 0 alone on the candidate; 0, then 0 on the base, run now","reason":"load-sensitive on the candidate: fails at 4 at a time (1, then 0, then 1), passes alone (0)'
# D2: one exit 1 and no pass (1, then 2) at load gets no run alone: a
# candidate that fouls its own server is shown by it (759, 760, 105).
class_dir loadonevote
scheduled loadonevote 770 PPP FH
expect "1, then 2 at 4 at a time: rejected with no run alone" \
    "$(class_judge loadonevote "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: 770.sh fails on the candidate"}'
expect "no stage line alone" "$(alone_stage 770)" 'loaded=2 alone=0.'
class_jobs=1
# 767: 1, then 1 at SPAWN_GATE_JOBS 1: like for like already, no run alone
# (757 above, pinned here by its stage lines).
class_dir loadjobsone
scheduled loadjobsone 767 PPP FF
expect "1, then 1 one at a time: rejected with no run alone" \
    "$(class_judge loadjobsone "$good")" 'exit=0 {"verdict":"rejected","reason":"regression: 767.sh fails on the candidate"}'
expect "two stage lines, none alone" "$(alone_stage 767)" 'loaded=2 alone=0.'

# A base run that exits neither 0 nor 1 is the harness's: infrastructure.
class_dir harness
scheduled harness 761 PH FF
expect "a base run, now, that is a harness error: infrastructure, no verdict" \
    "$(class_judge harness "$good")" \
    'exit=6 {"host_fault":true,"scenario":"761.sh","on":"candidate and base","runs":"1, then 1 on the candidate; 2 on the base, run now"'
expect "said as its class" "$(cat "$work/gate.out")" \
    '| 761.sh failed on the candidate and its run on the base exited 2, neither 0 nor 1 (1, then 1 on the candidate; 2 on the base, run now): infrastructure (cannot judge), no verdict'
refuse "not a validator defect" "$(cat "$integrator/verdict")" 'validator_defect'

# 30. A validator the owner knows is broken: `<scenarios-dir>/quarantined`,
# a list like `serial`. A scenario on it is not run as a regression, and the
# log and the verdict name it in every gate. 771 fails on a tree whose
# value is three, 773 passes on one whose value is two.
quarantine=$work/quarantine
mkdir -p "$quarantine"
cp "$scenarios/protected" "$scenarios/build" "$quarantine/"
printf '#!/bin/sh\necho "771 ran in $(basename "$PWD")"\n[ "$(cat value)" != three ]\n' >"$quarantine/771.sh"
printf '#!/bin/sh\necho "772 ran in $(basename "$PWD")"\n' >"$quarantine/772.sh"
printf '#!/bin/sh\n[ "$(cat value)" = two ]\n' >"$quarantine/773.sh"
expect "without the list, the candidate that breaks 771 is rejected" \
    "$(with_jobs 1 quarantine "$breaks" "$quarantine")" 'regression: 771.sh fails on the candidate'
printf '# 771: fails on main under load, until its timing check is fixed (the owner)\n771.sh\n\n773.sh\n' \
    >"$quarantine/quarantined"
expect "a scenario on the owner's list is not run as a regression, and the verdict names it" \
    "$(with_jobs 1 quarantine "$breaks" "$quarantine")" 'exit=0 {"verdict":"accepted","quarantined":["771.sh","773.sh"]}'
quarantine_log=$(cat "$work/gate.out")
expect "the log names it too" "$quarantine_log" \
    "| quarantined by the owner's list ($quarantine/quarantined), not run as a regression and named in the verdict: 771.sh 773.sh"
refuse "it was not run on the candidate" "$quarantine_log" '771 ran in candidate'
refuse "nor judged on the base" "$quarantine_log" '| == base: 771.sh'
expect "a scenario that is not on the list is run as before" "$quarantine_log" '| 772 ran in candidate'
expect "the list is in no base cache key: the other's result is still the cache's" "$quarantine_log" \
    '| base results from the cache: 772.sh; run on the base: none'
expect "the task's own scenario is never skipped by the list" \
    "$(with_jobs 1 quarantine "$good" "$quarantine" "$quarantine/773.sh")" \
    'exit=0 {"verdict":"accepted","quarantined":["771.sh"]}'
expect "it ran as the task" "$(cat "$work/gate.out")" '| == candidate: 773.sh must pass'
# The tree's copy of the list is a scenario file like any other: under the
# protected paths, so a task's candidate cannot put a scenario on it.
branch quarantine-self
printf 'two\n' >"$seed/value"
mkdir -p "$seed/rsi/scenarios"
printf '007.sh\n' >"$seed/rsi/scenarios/quarantined"
quarantine_self=$(commit quarantine-self)
git -C "$seed" checkout -q main 2>/dev/null || git -C "$seed" checkout -q -B main "$base"
expect "a candidate that writes the tree's list is refused: the scenarios are protected paths" \
    "$(judge "$quarantine_self" "$listed/007.sh" "$listed")" 'candidate touches protected paths'

# 31. A known failure first (the owner, 2026-11-10: a gate took 39 minutes
# to say what the gate before it had said). The regression that last ended
# a gate of these scenarios is on record beside the base cache, and the
# next gate judges it first: its job and its block before every other,
# whatever the scenario order, so a failure that is still there ends the
# gate before the rest is printed. 783, the last in the order, fails on a
# tree whose value is three.
known=$work/known
mkdir -p "$known"
cp "$scenarios/protected" "$scenarios/build" "$known/"
printf '#!/bin/sh\necho "781 ran in $(basename "$PWD")"\n' >"$known/781.sh"
cp "$known/781.sh" "$known/782.sh"
sed -i 's/781/782/' "$known/782.sh"
printf '#!/bin/sh\necho "783 ran in $(basename "$PWD")"\n[ "$(cat value)" != three ]\n' >"$known/783.sh"
# first_block: the first regression block of the gate's log.
first_block() { grep -m 1 '^| == regression: ' "$work/gate.out"; }
expect "a first gate rejects at the failing scenario, in the scenario order" \
    "$(with_jobs 2 known "$breaks" "$known")" 'regression: 783.sh fails on the candidate'
refuse "with no known failure yet" "$(cat "$work/gate.out")" 'known failure first'
expect "the blocks before it were printed" "$(first_block)" '| == regression: 781.sh must still pass'
expect "the failure is on record beside the base cache" \
    "$(cat "$work/caches/known/spawn/gate-solved"/*/.known-failure.* 2>/dev/null)" '783.sh'
expect "the next gate rejects on it again" \
    "$(with_jobs 2 known "$breaks" "$known")" 'regression: 783.sh fails on the candidate'
expect "and says it judged the known failure first" "$(cat "$work/gate.out")" \
    '| known failure first: 783.sh ended the last gate of these scenarios that it failed in'
expect "its block is the first" "$(first_block)" '| == regression: 783.sh must still pass'
refuse "and the gate ended on it, before the others' blocks" "$(cat "$work/gate.out")" '| == regression: 781.sh'
expect "a candidate that passes it is judged on it first, and accepted" \
    "$(with_jobs 2 known "$good" "$known")" 'exit=0 {"verdict":"accepted"}'
expect "first, as the record said" "$(first_block)" '| == regression: 783.sh must still pass'
expect "and the run that passed removed the record" \
    "$(ls -A "$work/caches/known/spawn/gate-solved"/*/ | grep -c 'known-failure' || true)" 0
expect "so the gate after it is in the scenario order again" \
    "$(with_jobs 2 known "$good" "$known" >/dev/null; first_block)" '| == regression: 781.sh must still pass'
refuse "with nothing said of a known failure" "$(cat "$work/gate.out")" 'known failure first'

# 32. The gate raises its soft RLIMIT_NOFILE to the hard limit at startup.
# A factory gate runs in a transient `systemd-run --user --unit=spawn-gate-*`
# unit whose soft NOFILE is the user manager's default 1024; check-tests'
# thousand-connection stress tests then hit EMFILE (and an EMFILE in a
# destructor aborts the test binary). Pin the gate's parent soft limit to
# 1024 and let a check scenario record what it inherits: the gate's own
# `ulimit -n "$(ulimit -Hn)"` must have raised it to the hard limit, and the
# value must reach the scenario through the bwrap sandbox (rlimits are
# inherited, not reset).
# shellcheck disable=SC3045 # dash's ulimit implements -Hn
nofile_hard=$(ulimit -Hn)
nofile_dir=$work/nofile
mkdir -p "$nofile_dir"
cp "$scenarios/protected" "$nofile_dir/protected"
cat >"$nofile_dir/check-nofile.sh" <<'EOF'
#!/bin/sh
printf 'NOFILE_RECORD soft=%s hard=%s\n' "$(ulimit -Sn)" "$(ulimit -Hn)"
EOF
# shellcheck disable=SC3045 # dash's ulimit implements -Sn
nofile_judge=$( ( ulimit -Sn 1024; judge "$good" "" "$nofile_dir" ) )
expect "the nofile check gate is accepted with the parent soft NOFILE pinned to 1024" \
    "$nofile_judge" 'exit=0 {"verdict":"accepted"}'
nofile_seen=$(grep '^| NOFILE_RECORD' "$work/gate.out" |
    sed -e 's/^| NOFILE_RECORD soft=//' -e 's/ .*$//' | sort -u)
expect "every nofile scenario run sees the hard limit $nofile_hard, not the pinned parent soft 1024" \
    "$nofile_seen" "$nofile_hard"
refuse "no nofile scenario run stayed at the pinned soft limit 1024" "$nofile_seen" '1024'

# 33. Host ENOSPC during a build or the test listing is classified no_room
# (exit 5, {"v":1,"no_room":true,"free_kb":<n>,"min_gb":<n>,"tmpdir":"<dir>"})
# only when the evidence is trustworthy:
# - the BASE tree is owner-landed main (trusted): its upfront build and its
#   async base listing may classify from the toolchain ENOSPC log signature
#   alone (the live N252 gate-b15254b60b15-7ag13rey failure: rustc "IO
#   failure on output stream: No space left on device" (os error 28) + ld
#   "signal 7 [Bus error]" on the full tmpfs, misread as `verdict rejected
#   "base tests do not build"` and a wasted 90-minute head-only rerun);
# - the CANDIDATE tree is untrusted: candidate-controlled code can print the
#   same signature (compile_error!, a build-hook echo), so the candidate
#   build/listing paths additionally require an independent `df` proof that
#   the scratch filesystem is genuinely under the room floor. A forged
#   signature on an adequate disk stays an ordinary rejection (exit 0).
# The positive candidate cases inject a nearly-full `df` through a PATH test
# double only; gate.sh has no test-only env hook (SPAWN_GATE_MIN_FREE_GB is
# the real production floor, and the suite runs it at 0).
enospc_dir=$work/enospc
mkdir -p "$enospc_dir"
enospc_real_cargo=$(command -v cargo)
enospc_fact_re='^\{"v":1,"no_room":true,"free_kb":[0-9]+,"min_gb":[0-9]+,"tmpdir":"[^"]+"\}$'
# enospc_judge <repo> <base> <candidate> <scenarios> <gate-tmp> <shim-dir|-> <out-base>:
# run the gate like judge() but against a chosen repo, with a private TMPDIR
# (the gate's sandbox tmpfs-masks its TMPDIR, so a PATH shim lives in a
# SIBLING directory, never under the gate TMPDIR) and an optional PATH shim
# directory. stdout and stderr are captured separately (<out-base> and
# <out-base>.err) so the last stdout line can be checked exactly. Prints the
# same `exit=<n> <verdict summary>` line.
enospc_judge() {
    ej_repo=$1 ej_base=$2 ej_cand=$3 ej_scen=$4 ej_tmp=$5 ej_shim=$6 ej_out=$7
    rm -rf "$integrator"
    mkdir -m 700 "$integrator"
    mkdir -p "$ej_tmp"
    ej_path=$PATH
    [ "$ej_shim" = - ] || ej_path="$ej_shim:$PATH"
    ej_status=0
    PATH="$ej_path" TMPDIR="$ej_tmp" SPAWN_GATE_VERDICT="$integrator/verdict" \
        sh "$gate" "$ej_repo" "$ej_base" "$ej_cand" "$ej_scen" \
        >"$ej_out" 2>"$ej_out.err" || ej_status=$?
    echo "exit=$ej_status $(without_commits 2>/dev/null <"$integrator/verdict" || true)"
}
# enospc_df_shim <dir>: a `df` test double whose Available KiB (field 4 of
# the `df -Pk` data row that scripts/disk.sh's awk reads) is 2048, genuinely
# under the 64 MiB headroom guard the candidate proof uses when
# SPAWN_GATE_MIN_FREE_GB=0.
enospc_df_shim() {
    mkdir -p "$1"
    cat >"$1/df" <<'ENOSPC_DF_SHIM'
#!/bin/sh
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
printf '/dev/fake-tmpfs 1048576 1046528 2048 100%% /fake/room\n'
ENOSPC_DF_SHIM
    chmod +x "$1/df"
}
# enospc_last_stdout <file>: the last nonempty line of a stdout capture.
enospc_last_stdout() {
    awk 'NF { line=$0 } END { print line }' "$1" 2>/dev/null || true
}
# A scenarios dir whose build hook fails with the toolchain ENOSPC text (a
# stand-in for candidate-controlled compiler/linker diagnostics).
enospc_build_scen=$enospc_dir/scen-build
mkdir -p "$enospc_build_scen"
cat >"$enospc_build_scen/build" <<'ENOSPC_BUILD_HOOK'
#!/bin/sh
echo '   Compiling t v0.1.0 (/srv/spawn/t)' >&2
echo 'error: IO failure on output stream: No space left on device' >&2
echo 'error: could not compile `t` (lib) due to previous error' >&2
echo 'ld: final link failed: No space left on device' >&2
exit 1
ENOSPC_BUILD_HOOK
chmod +x "$enospc_build_scen/build"
printf 'judge/\n# protected paths the candidate must not touch\n' >"$enospc_build_scen/protected"
# 33a. Candidate build ENOSPC WITH independent disk proof (the df shim reports
#      2 KiB free): exit 5 with the fact, not "candidate does not build".
enospc_shim_df_build=$enospc_dir/shim-df-build
enospc_df_shim "$enospc_shim_df_build"
enospc_a=$(enospc_judge "$repo" "$base" "$good" "$enospc_build_scen" \
    "$enospc_dir/tmp-a" "$enospc_shim_df_build" "$enospc_dir/a.out")
expect "ENOSPC candidate build with disk proof: exit 5 with the no-room fact" \
    "$enospc_a" 'exit=5 {"no_room":true,"free_kb":'
expect "ENOSPC candidate build: the verdict file is the one valid no-room line" \
    "$(grep -Ec "$enospc_fact_re" "$integrator/verdict" 2>/dev/null || true)" 1
refuse "ENOSPC candidate build: no false candidate-does-not-build rejection" \
    "$(cat "$enospc_dir/a.out")" 'candidate does not build'
expect "ENOSPC candidate build: the no-room JSON is the last stdout line" \
    "$(enospc_last_stdout "$enospc_dir/a.out")" "$(head -n 1 "$integrator/verdict")"
# 33b. The TRUSTED base build (an objective with a cold cache key makes the
#      gate build the base first) carrying ENOSPC classifies from the log
#      signature alone on an adequate real disk: exit 5, not "base does not
#      build".
enospc_base_build_scen=$enospc_dir/scen-base-build
cp -r "$enospc_build_scen" "$enospc_base_build_scen"
cat >"$enospc_base_build_scen/007.sh" <<'ENOSPC_BASE_007'
#!/bin/sh
exit 0
ENOSPC_BASE_007
chmod +x "$enospc_base_build_scen/build" "$enospc_base_build_scen/007.sh"
enospc_b=$(judge "$good" "" "$enospc_base_build_scen")
expect "ENOSPC trusted base build: exit 5 with the no-room fact" \
    "$enospc_b" 'exit=5 {"no_room":true,"free_kb":'
expect "ENOSPC base build: the verdict file is the one valid no-room line" \
    "$(grep -Ec "$enospc_fact_re" "$integrator/verdict" 2>/dev/null || true)" 1
refuse "ENOSPC base build: no false base-does-not-build rejection" \
    "$(cat "$work/gate.out")" 'base does not build'
# A tiny no-dependency Rust workspace for the two test-listing cases.
enospc_rust=$enospc_dir/rust
enospc_rust_git=$enospc_dir/rust.git
mkdir -p "$enospc_rust/src" "$enospc_rust/judge"
printf 'keep\n' >"$enospc_rust/judge/rule"
git init -q --bare "$enospc_rust_git"
git init -q --initial-branch=main "$enospc_rust"
cat >"$enospc_rust/Cargo.toml" <<'ENOSPC_CARGO_TOML'
[package]
name = "enospc"
version = "0.1.0"
edition = "2021"
ENOSPC_CARGO_TOML
cat >"$enospc_rust/src/lib.rs" <<'ENOSPC_LIB_RS'
//! Tiny crate for the ENOSPC listing regression.
#[cfg(test)]
mod tests {
    #[test]
    fn one() {}
}
ENOSPC_LIB_RS
git -C "$enospc_rust" add -A
git -C "$enospc_rust" -c user.name=t -c user.email=t@localhost commit -qm enospc-base
enospc_rbase=$(git -C "$enospc_rust" rev-parse HEAD)
git -C "$enospc_rust" push -q -f "$enospc_rust_git" "HEAD:refs/heads/enospc-base"
printf 'two\n' >"$enospc_rust/value"
git -C "$enospc_rust" add -A
git -C "$enospc_rust" -c user.name=t -c user.email=t@localhost commit -qm enospc-candidate
enospc_rcand=$(git -C "$enospc_rust" rev-parse HEAD)
git -C "$enospc_rust" push -q -f "$enospc_rust_git" "HEAD:refs/heads/enospc-candidate"
enospc_list_scen=$enospc_dir/scen-listing
mkdir -p "$enospc_list_scen"
cat >"$enospc_list_scen/build" <<'ENOSPC_LIST_BUILD'
#!/bin/sh
cp value built 2>/dev/null || true
ENOSPC_LIST_BUILD
chmod +x "$enospc_list_scen/build"
printf 'judge/\n' >"$enospc_list_scen/protected"
# 33c. Candidate test listing ENOSPC WITH disk proof: a cargo shim fails
#      every `cargo test` with the signature and the df shim reports the slot
#      full; version probes and other cargo calls delegate to real cargo.
enospc_shim_cand=$enospc_dir/shim-cand-list
mkdir -p "$enospc_shim_cand"
cat >"$enospc_shim_cand/cargo" <<'ENOSPC_SHIM_ALL'
#!/bin/sh
case "$1" in
  test)
    echo 'error: IO failure on output stream: No space left on device (os error 28)' >&2
    echo 'error: could not compile `enospc` (lib test) due to previous error' >&2
    exit 1
    ;;
  *)
    exec "__ENOSPC_REAL_CARGO__" "$@"
    ;;
esac
ENOSPC_SHIM_ALL
sed -i "s|__ENOSPC_REAL_CARGO__|$enospc_real_cargo|" "$enospc_shim_cand/cargo"
chmod +x "$enospc_shim_cand/cargo"
enospc_df_shim "$enospc_shim_cand"
enospc_c=$(enospc_judge "$enospc_rust_git" "$enospc_rbase" "$enospc_rcand" \
    "$enospc_list_scen" "$enospc_dir/tmp-c" "$enospc_shim_cand" "$enospc_dir/c.out")
expect "ENOSPC candidate listing with disk proof: exit 5 with the no-room fact" \
    "$enospc_c" 'exit=5 {"no_room":true,"free_kb":'
expect "ENOSPC candidate listing: the verdict file is the one valid no-room line" \
    "$(grep -Ec "$enospc_fact_re" "$integrator/verdict" 2>/dev/null || true)" 1
refuse "ENOSPC candidate listing: no false candidate-tests-do-not-build rejection" \
    "$(cat "$enospc_dir/c.out")" 'candidate tests do not build'
expect "ENOSPC candidate listing: the injected ENOSPC signature is barred into stdout" \
    "$(grep -q 'No space left on device' "$enospc_dir/c.out" 2>/dev/null && echo 1 || echo 0)" 1
expect "ENOSPC candidate listing: the no-room JSON is the last stdout line" \
    "$(enospc_last_stdout "$enospc_dir/c.out")" "$(head -n 1 "$integrator/verdict")"
# 33d. The exact live path: the TRUSTED BASE listing runs as the candidate
#      phase's first job beside the runs (a cold listing key). The cargo shim
#      fails only the base listing (CARGO_TARGET_DIR=.../base-target); the
#      candidate listing delegates to real cargo and succeeds. No df shim:
#      the trusted base signature is enough. listing_run reclaims base-target
#      before the job result writes; emit reclaims targets before the verdict
#      write; the no-room JSON is the last stdout line.
enospc_shim_base=$enospc_dir/shim-base
mkdir -p "$enospc_shim_base"
cat >"$enospc_shim_base/cargo" <<'ENOSPC_SHIM_BASE'
#!/bin/sh
case "$1" in
  test)
    case "$CARGO_TARGET_DIR" in
      *base-target*)
        echo '   Compiling enospc v0.1.0' >&2
        echo 'error: LLVM ERROR: IO failure on output stream: No space left on device' >&2
        echo 'error: rustc: No space left on device (os error 28)' >&2
        echo 'ld: signal 7 [Bus error] while writing output' >&2
        exit 1
        ;;
    esac
    ;;
esac
exec "__ENOSPC_REAL_CARGO__" "$@"
ENOSPC_SHIM_BASE
sed -i "s|__ENOSPC_REAL_CARGO__|$enospc_real_cargo|" "$enospc_shim_base/cargo"
chmod +x "$enospc_shim_base/cargo"
enospc_d=$(enospc_judge "$enospc_rust_git" "$enospc_rbase" "$enospc_rcand" \
    "$enospc_list_scen" "$enospc_dir/tmp-d" "$enospc_shim_base" "$enospc_dir/d.out")
expect "ENOSPC trusted async base listing (the N252 live path): exit 5 with the no-room fact" \
    "$enospc_d" 'exit=5 {"no_room":true,"free_kb":'
expect "ENOSPC base listing: the verdict file is the one valid no-room line" \
    "$(grep -Ec "$enospc_fact_re" "$integrator/verdict" 2>/dev/null || true)" 1
refuse "ENOSPC base listing: no false base-tests-do-not-build rejection" \
    "$(cat "$enospc_dir/d.out")" 'base tests do not build'
expect "ENOSPC base listing: the rustc ENOSPC evidence is barred into stdout" \
    "$(grep -q 'No space left on device' "$enospc_dir/d.out" 2>/dev/null && echo 1 || echo 0)" 1
expect "ENOSPC base listing: the linker bus-error evidence is barred too" \
    "$(grep -q 'Bus error' "$enospc_dir/d.out" 2>/dev/null && echo 1 || echo 0)" 1
expect "ENOSPC base listing: the no-room JSON is the last stdout line" \
    "$(enospc_last_stdout "$enospc_dir/d.out")" "$(head -n 1 "$integrator/verdict")"
# 33e. Negative control: an ordinary build failure with no ENOSPC signature
#      still produces the candidate rejection; the classifier never fires.
enospc_generic_scen=$enospc_dir/scen-generic
mkdir -p "$enospc_generic_scen"
cat >"$enospc_generic_scen/build" <<'ENOSPC_GENERIC_BUILD'
#!/bin/sh
echo 'boom: the candidate build broke for an ordinary reason' >&2
exit 1
ENOSPC_GENERIC_BUILD
chmod +x "$enospc_generic_scen/build"
printf 'judge/\n' >"$enospc_generic_scen/protected"
enospc_e=$(judge "$good" "" "$enospc_generic_scen")
expect "a non-ENOSPC build failure still rejects the candidate" \
    "$enospc_e" 'exit=0 {"verdict":"rejected","reason":"candidate does not build"}'
refuse "the ordinary build rejection writes no no-room fact" \
    "$(cat "$integrator/verdict")" 'no_room'
# 33f. Forgery control at the CANDIDATE BUILD site: the same ENOSPC signature
#      in candidate-controlled build output on an adequate real disk (no df
#      shim) must NOT forge no_room: ordinary rejection, exit 0. This is the
#      A/B pair of 33a (same hook, df proof absent vs present).
enospc_f=$(enospc_judge "$repo" "$base" "$good" "$enospc_build_scen" \
    "$enospc_dir/tmp-f" - "$enospc_dir/f.out")
expect "forged ENOSPC in the candidate build on a non-full disk: still rejected" \
    "$enospc_f" 'exit=0 {"verdict":"rejected","reason":"candidate does not build"}'
refuse "the forged candidate build writes no no-room fact" \
    "$(cat "$integrator/verdict")" 'no_room'
refuse "the forged candidate build prints no no-room JSON" \
    "$(cat "$enospc_dir/f.out")" '{"v":1,"no_room":true'
# 33g. Forgery control at the CANDIDATE LISTING site with real candidate Rust
#      code: a compile_error! carrying the ENOSPC text fails compilation on an
#      adequate disk. The signature is visible in the barred log but the
#      independent df proof fails, so the gate rejects "candidate tests do not
#      build" (exit 0), never exit 5.
enospc_forge=$enospc_dir/rust-forge
enospc_forge_git=$enospc_dir/rust-forge.git
mkdir -p "$enospc_forge/src" "$enospc_forge/judge"
printf 'keep\n' >"$enospc_forge/judge/rule"
git init -q --bare "$enospc_forge_git"
git init -q --initial-branch=main "$enospc_forge"
cat >"$enospc_forge/Cargo.toml" <<'ENOSPC_FORGE_TOML'
[package]
name = "enospcforge"
version = "0.1.0"
edition = "2021"
ENOSPC_FORGE_TOML
cat >"$enospc_forge/src/lib.rs" <<'ENOSPC_FORGE_BASE_RS'
//! Normal base crate for the forgery listing case.
#[cfg(test)]
mod tests {
    #[test]
    fn one() {}
}
ENOSPC_FORGE_BASE_RS
git -C "$enospc_forge" add -A
git -C "$enospc_forge" -c user.name=t -c user.email=t@localhost commit -qm enospc-forge-base
enospc_fbase=$(git -C "$enospc_forge" rev-parse HEAD)
git -C "$enospc_forge" push -q -f "$enospc_forge_git" "HEAD:refs/heads/enospc-forge-base"
cat >"$enospc_forge/src/lib.rs" <<'ENOSPC_FORGE_RS'
//! Candidate code that forges the host ENOSPC diagnostic.
compile_error!("rustc: IO failure on output stream: No space left on device (os error 28)");
ENOSPC_FORGE_RS
git -C "$enospc_forge" add -A
git -C "$enospc_forge" -c user.name=t -c user.email=t@localhost commit -qm enospc-forge-candidate
enospc_fcand=$(git -C "$enospc_forge" rev-parse HEAD)
git -C "$enospc_forge" push -q -f "$enospc_forge_git" "HEAD:refs/heads/enospc-forge-candidate"
enospc_g=$(enospc_judge "$enospc_forge_git" "$enospc_fbase" "$enospc_fcand" \
    "$enospc_list_scen" "$enospc_dir/tmp-g" - "$enospc_dir/g.out")
expect "forged compile_error ENOSPC in the candidate listing on a non-full disk: rejected" \
    "$enospc_g" 'exit=0 {"verdict":"rejected","reason":"candidate tests do not build"}'
refuse "the forged listing writes no no-room fact" \
    "$(cat "$integrator/verdict")" 'no_room'
expect "the forged signature is barred into stdout as evidence, not trusted" \
    "$(grep -q 'No space left on device' "$enospc_dir/g.out" 2>/dev/null && echo 1 || echo 0)" 1

# 40. Linux's 107-byte Unix socket sun_path limit on the gate's test
#     database socket (the N252 L1 spill gate-c4315dd69608-y7rj04cz blocker):
#     with a deep TMPDIR the host path $work/test-db/.s.PGSQL.5432 grows past
#     115 bytes, so a socket bound at that path inside the sandbox makes
#     psql and the scenarios fail with "Unix-domain socket path ... is too
#     long" (host_fault exit 6). The gate now binds the host source socket at
#     the fixed short /run/spawn-gate-db/.s.PGSQL.<port> under the sandbox's
#     private --tmpfs /run and always names %2Frun%2Fspawn-gate-db in
#     SPAWN_TEST_DATABASE_URL. This section drives a real gate with a deep
#     TMPDIR and a real PostgreSQL (SPAWN_GATE_PG_BIN, or postgres/initdb on
#     PATH); it skips only where no PostgreSQL programs exist.
uds_pg_bin=${SPAWN_GATE_PG_BIN-${TEST_GATE_PG_BIN-}}
if [ -z "$uds_pg_bin" ]; then
    # Reuse the suite's Debian discovery from the programs case above: the
    # newest /usr/lib/postgresql/<major>/bin, so this section does not skip
    # on hosts whose PostgreSQL programs are not on the default PATH (the
    # N252 user-space toolchain keeps them under /data00/spawn-toolchain).
    uds_pg_bin=$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -t/ -k5,5n | tail -n 1)
fi
if [ -z "$uds_pg_bin" ] && command -v initdb >/dev/null 2>&1 && command -v postgres >/dev/null 2>&1; then
    uds_pg_bin=$(dirname "$(command -v initdb)")
fi
if [ -z "$uds_pg_bin" ] || [ ! -x "$uds_pg_bin/postgres" ] || [ ! -x "$uds_pg_bin/initdb" ]; then
    echo "ok   deep-TMPDIR UDS socket regression skipped (no PostgreSQL programs; set SPAWN_GATE_PG_BIN)"
else
    uds_dir=$work/uds-sunpath
    mkdir -p "$uds_dir"
    # Deep private TMPDIR. The gate's scratch is $TMPDIR/spawn-gate.XXXXXX
    # and the host DB socket is <work>/test-db/.s.PGSQL.5432; the pieces
    # appended to TMPDIR total 40 bytes ("/spawn-gate.XXXXXX" 18 +
    # "/test-db" 8 + "/.s.PGSQL.5432" 14; the six X are replaced in place).
    uds_deep_tmp=$uds_dir/deep-tmp-$(printf 'd%.0s' $(seq 1 64))
    mkdir -p "$uds_deep_tmp"
    uds_socket_len=$(( ${#uds_deep_tmp} + 40 ))
    if [ "$uds_socket_len" -le 115 ]; then
        echo "FAIL the deep-TMPDIR fixture makes the DB socket only $uds_socket_len bytes (need > 115)" >&2
        exit 1
    fi
    uds_scen=$uds_dir/scenarios
    mkdir -p "$uds_scen"
    # The static stage requires the protected-path list, as the suite's own dir has.
    printf 'judge/\n# a comment\n\n' >"$uds_scen/protected"
    printf '#!/bin/sh\nexit 0\n' >"$uds_scen/build"
    chmod +x "$uds_scen/build"
    cat >"$uds_scen/uds-db.sh" <<'UDS_SCENARIO_EOF'
#!/bin/sh
# Red/green contract with the suite's base (value=one) and good (value=two)
# commits, plus the deep-TMPDIR UDS proof: the gate must hand the scenario
# the fixed short sandbox socket and a real libpq round-trip must work.
set -eu
[ "$(cat value)" = two ]
url=${SPAWN_TEST_DATABASE_URL-}
case "$url" in
    *@%2Frun%2Fspawn-gate-db:*) ;;
    *) echo "uds-db: URL does not use the fixed sandbox socket dir: $url" >&2; exit 2 ;;
esac
case "$url" in
    *test-db*) echo "uds-db: URL still names the host test-db path: $url" >&2; exit 2 ;;
esac
psql "$url" -v ON_ERROR_STOP=1 -Atc 'select 1' >/dev/null
psql "$url" -v ON_ERROR_STOP=1 -c 'create table if not exists uds_sunpath_regression(id int primary key); insert into uds_sunpath_regression(id) values (1) on conflict do nothing;' >/dev/null
conninfo=$(psql "$url" -X -c '\conninfo')
case "$conninfo" in
    *"/run/spawn-gate-db"*) ;;
    *) echo "uds-db: psql did not connect over /run/spawn-gate-db: $conninfo" >&2; exit 2 ;;
esac
echo "UDS_SUNPATH_DB_OK"
UDS_SCENARIO_EOF
    chmod +x "$uds_scen/uds-db.sh"
    # Reuse the suite's throwaway repo/base/good commits and the judge()
    # helper (its verdict formatting and $work/gate.out), but give this gate
    # invocation the deep TMPDIR and the PostgreSQL programs. The override
    # lives in a subshell so the suite's own TMPDIR is untouched.
    uds_judge_out=$(
        export TMPDIR="$uds_deep_tmp" SPAWN_GATE_PG_BIN="$uds_pg_bin"
        # The scenario drives the server with the matching psql client; put
        # the discovered programs directory on PATH so a host whose
        # PostgreSQL lives outside the default PATH (the N252 user-space
        # toolchain) still runs the libpq round-trip inside the sandbox.
        PATH="$uds_pg_bin:$PATH"
        judge "$good" "$uds_scen/uds-db.sh" "$uds_scen"
    )
    expect "deep-TMPDIR UDS: the gate accepts the DB scenario (host socket path $uds_socket_len bytes > 115)" \
        "$uds_judge_out" 'exit=0 {"verdict":"accepted"}'
    expect "deep-TMPDIR UDS: the gate ran its own PostgreSQL server from $uds_pg_bin" \
        "$(grep -F 'test database: a server of the gate' "$work/gate.out" || true)" \
        'test database: a server of the gate'
    expect "deep-TMPDIR UDS: the scenario's psql round-trip over /run/spawn-gate-db passed" \
        "$(grep -F 'UDS_SUNPATH_DB_OK' "$work/gate.out" | tail -n 1 || true)" \
        'UDS_SUNPATH_DB_OK'
    refuse "deep-TMPDIR UDS: no sun_path/socket-too-long failure in the gate log" \
        "$(grep -iE 'too long|sun_path|exceeds 107|Unix-domain socket path' "$work/gate.out" || true)" \
        'too long'
    echo "ok   deep-TMPDIR UDS regression passed (host socket $uds_socket_len bytes; sandbox mount /run/spawn-gate-db)"
fi

# 40b. The same deep-TMPDIR sun_path blocker in EXTERNAL TCP database mode:
#      with SPAWN_TEST_DATABASE_URL naming 127.0.0.1:<port>, the gate writes
#      and starts test-db-forward.py, which binds its relay Unix socket at the
#      deep host path $work/test-db/.s.PGSQL.<port>. Binding the full path
#      past Linux's 107-byte sun_path made the forwarder exit 3 before bwrap
#      started; the forwarder now chdirs into the parent and binds only the
#      ~14-byte basename. A tiny line-protocol TCP listener stands in for the
#      database server; the scenario connects through the fixed short
#      /run/spawn-gate-db/.s.PGSQL.<port> mount and must receive the reply end
#      to end. This sub-test needs no PostgreSQL programs.
tcp_dir=$work/uds-tcp-forward
mkdir -p "$tcp_dir"
tcp_deep_tmp=$tcp_dir/deep-tcp-$(printf 'd%.0s' $(seq 1 64))
mkdir -p "$tcp_deep_tmp"
# The gate scratch appends 40 bytes to TMPDIR (spawn-gate.XXXXXX is 18,
# /test-db is 8, /.s.PGSQL.<port> is 14); the relay socket path must be past
# the 107-byte sun_path limit, and the fixture asks for > 115 like section 40.
tcp_socket_len=$(( ${#tcp_deep_tmp} + 40 ))
if [ "$tcp_socket_len" -le 115 ]; then
    echo "FAIL the deep-TMPDIR TCP fixture makes the forwarder socket only $tcp_socket_len bytes (need > 115)" >&2
    exit 1
fi
cat >"$tcp_dir/echo-server.py" <<'TCP_ECHO_EOF'
import socket, sys, threading
port_file = sys.argv[1]
srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
srv.listen(64)
with open(port_file, "w") as handle:
    handle.write(str(srv.getsockname()[1]))

def handle(conn):
    try:
        conn.settimeout(10)
        data = b""
        while b"\n" not in data:
            chunk = conn.recv(256)
            if not chunk:
                break
            data += chunk
        if data.decode(errors="replace").strip().startswith("PING"):
            conn.sendall(b"PONG tcp-forward-ok\n")
        else:
            conn.sendall(data)
    except OSError:
        pass
    finally:
        try:
            conn.close()
        except OSError:
            pass

while True:
    try:
        conn, _ = srv.accept()
    except OSError:
        break
    threading.Thread(target=handle, args=(conn,), daemon=True).start()
TCP_ECHO_EOF
python3 "$tcp_dir/echo-server.py" "$tcp_dir/port" &
tcp_server_pid=$!
background="$background $tcp_server_pid"
tcp_waited=0
while [ ! -s "$tcp_dir/port" ] && [ "$tcp_waited" -lt 50 ]; do
    sleep 0.1
    tcp_waited=$((tcp_waited + 1))
done
tcp_port=$(cat "$tcp_dir/port" 2>/dev/null || true)
case "$tcp_port" in
'' | *[!0-9]*) echo "FAIL the TCP echo listener did not report an ephemeral port" >&2; exit 1 ;;
esac
# The control: the protocol listener answers directly on the host loopback.
python3 -c "
import socket
c = socket.create_connection(('127.0.0.1', $tcp_port), 2)
c.sendall(b'PING control\n')
assert b'PONG tcp-forward-ok' in c.recv(64)
"
tcp_scen=$tcp_dir/scenarios
mkdir -p "$tcp_scen"
printf 'judge/\n# a comment\n\n' >"$tcp_scen/protected"
printf '#!/bin/sh\nexit 0\n' >"$tcp_scen/build"
chmod +x "$tcp_scen/build"
cat >"$tcp_scen/tcp-fwd.sh" <<'TCP_SCENARIO_EOF'
#!/bin/sh
# Deep-TMPDIR external-TCP forwarder proof: the gate's relay Unix socket is
# bound at the fixed short sandbox path and relays bytes to the host TCP
# protocol listener through the deep-TMPDIR forwarder.
set -eu
[ "$(cat value)" = two ]
url=${SPAWN_TEST_DATABASE_URL-}
case "$url" in
    *@%2Frun%2Fspawn-gate-db:*) ;;
    *) echo "tcp-fwd: URL does not use the fixed sandbox socket dir: $url" >&2; exit 2 ;;
esac
case "$url" in
    *127.0.0.1*) echo "tcp-fwd: URL still names the TCP host inside the sandbox: $url" >&2; exit 2 ;;
esac
port=$(printf '%s' "$url" | sed -n 's#.*%2Frun%2Fspawn-gate-db:\([0-9][0-9]*\)/.*#\1#p')
[ -n "$port" ] || { echo "tcp-fwd: cannot parse the socket port from $url" >&2; exit 2; }
resp=$(python3 -c '
import socket, sys
port = sys.argv[1]
c = socket.socket(socket.AF_UNIX)
c.connect("/run/spawn-gate-db/.s.PGSQL." + port)
c.sendall(b"PING tcp-forward\n")
c.settimeout(5)
data = b""
while b"\n" not in data:
    chunk = c.recv(256)
    if not chunk:
        break
    data += chunk
print(data.decode(errors="replace").strip())
' "$port")
case "$resp" in
    *"PONG tcp-forward-ok"*) echo "TCP_FWD_DB_OK" ;;
    *) echo "tcp-fwd: bad response through the forwarder: $resp" >&2; exit 2 ;;
esac
TCP_SCENARIO_EOF
chmod +x "$tcp_scen/tcp-fwd.sh"
tcp_judge_out=$(
    export TMPDIR="$tcp_deep_tmp"
    export SPAWN_TEST_DATABASE_URL="postgres://u:p@127.0.0.1:$tcp_port/tcpfwd?sslmode=disable"
    unset SPAWN_GATE_PG_BIN SPAWN_GATE_PG_IMAGE
    judge "$good" "$tcp_scen/tcp-fwd.sh" "$tcp_scen"
)
expect "deep-TMPDIR TCP forwarder: the gate accepts the relayed scenario (relay socket path $tcp_socket_len bytes > 115)" \
    "$tcp_judge_out" 'exit=0 {"verdict":"accepted"}'
expect "deep-TMPDIR TCP forwarder: the scenario PING/PONG round-trip over /run/spawn-gate-db passed" \
    "$(grep -F 'TCP_FWD_DB_OK' "$work/gate.out" | tail -n 1 || true)" \
    'TCP_FWD_DB_OK'
refuse "deep-TMPDIR TCP forwarder: no sun_path/bind failure or forwarder exit in the gate log" \
    "$(grep -iE 'too long|sun_path|Invalid argument|test-db-forwarder did not start' "$work/gate.out" || true)" \
    'test-db-forwarder did not start'
echo "ok   deep-TMPDIR TCP forwarder regression passed (relay host socket $tcp_socket_len bytes; sandbox mount /run/spawn-gate-db)"

# 41. No-DB mode must NOT exempt the fixed database socket path in the socket
#     scan. With neither SPAWN_TEST_DATABASE_URL nor a gate-owned PostgreSQL,
#     gate.sh leaves sandbox_db_dir/sandbox_db_mount empty, so a scanned
#     socket at /run/spawn-gate-db/.s.PGSQL.5432 is decided like any other
#     host socket (directory mask) instead of being skipped as the authorized
#     DB socket. The scan runs inside bwrap with a fresh --tmpfs /run, so a
#     host /run path is not visible to it directly; a tiny `find` double on
#     PATH feeds the scan its exact canonical listing while every other find
#     call (scenario keying, tree listings) delegates to the real binary. The
#     gate's real scan-processing and mask machinery then makes the decision.
nodb_dir=$work/nodb-no-db-exemption
nodb_fakebin=$nodb_dir/fakebin
nodb_scen=$nodb_dir/scenarios
mkdir -p "$nodb_fakebin" "$nodb_scen"
nodb_real_find=$(command -v find)
case "$nodb_real_find" in
/*) ;;
*) echo "FAIL section 41: cannot resolve the real find for the scan double" >&2; exit 1 ;;
esac
cat >"$nodb_fakebin/find" <<NODB_FIND_EOF
#!/bin/sh
# Generated by test-gate.sh section 41: intercept only the socket scan's
# `find / ... -type s -writable -print` and report the canonical no-DB path;
# delegate every other find invocation to the real binary.
if [ "\$1" = "/" ]; then
    nodb_scan_shape=0
    for nodb_arg in "\$@"; do
        [ "\$nodb_arg" = "-writable" ] && nodb_scan_shape=1
    done
    if [ "\$nodb_scan_shape" = 1 ]; then
        printf '%s\n' /run/spawn-gate-db/.s.PGSQL.5432
        exit 0
    fi
fi
exec $nodb_real_find "\$@"
NODB_FIND_EOF
chmod +x "$nodb_fakebin/find"
printf 'judge/\n# a comment\n\n' >"$nodb_scen/protected"
printf '#!/bin/sh\nexit 0\n' >"$nodb_scen/build"
chmod +x "$nodb_scen/build"
cat >"$nodb_scen/nodb-isolation.sh" <<'NODB_SCENARIO_EOF'
#!/bin/sh
# No-DB isolation: the gate configured no database, so the URL must be absent
# and the canonical fixed DB socket path must stay unreachable inside the
# sandbox (the gate neither binds it nor exempts it; /run is a fresh tmpfs).
set -eu
[ "$(cat value)" = two ]
if [ -n "${SPAWN_TEST_DATABASE_URL-}" ]; then
    echo "nodb-isolation: no database was configured but SPAWN_TEST_DATABASE_URL is set: ${SPAWN_TEST_DATABASE_URL}" >&2
    exit 2
fi
if python3 -c '
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.settimeout(2)
try:
    s.connect("/run/spawn-gate-db/.s.PGSQL.5432")
except OSError:
    sys.exit(0)
sys.exit(1)'; then
    echo "NODB_CANONICAL_UNREACHABLE"
else
    echo "nodb-isolation: the canonical /run/spawn-gate-db socket is reachable in no-DB mode" >&2
    exit 2
fi
NODB_SCENARIO_EOF
chmod +x "$nodb_scen/nodb-isolation.sh"
nodb_judge_out=$(
    export PATH="$nodb_fakebin:$PATH"
    unset SPAWN_TEST_DATABASE_URL SPAWN_GATE_PG_BIN SPAWN_GATE_PG_IMAGE
    judge "$good" "$nodb_scen/nodb-isolation.sh" "$nodb_scen"
)
expect "no-DB isolation: the gate accepts the trivial scenario without any database" \
    "$nodb_judge_out" 'exit=0 {"verdict":"accepted"}'
expect "no-DB isolation: the canonical /run/spawn-gate-db socket is masked by the scan (not exempted)" \
    "$(grep -F 'sockets hidden from the sandbox: 1' "$work/gate.out" || true)" \
    'sockets hidden from the sandbox: 1'
expect "no-DB isolation: the scenario cannot connect to the canonical DB socket path" \
    "$(grep -F 'NODB_CANONICAL_UNREACHABLE' "$work/gate.out" | tail -n 1 || true)" \
    'NODB_CANONICAL_UNREACHABLE'
refuse "no-DB isolation: the gate did not treat the canonical path as the authorized DB socket" \
    "$(grep -F 'test database:' "$work/gate.out" || true)" \
    'test database:'
echo "ok   no-DB socket exemption isolation passed (canonical path masked, scenario unreachable)"

# 42. Relocated SPAWN_GATE_PG_BIN outside /usr/* must receive
#     --setenv LD_LIBRARY_PATH AFTER --clearenv inside bwrap for both initdb
#     and postgres, as well as LD_LIBRARY_PATH during the host --version probe.
reloc_dir=$work/relocated-pg-ldpath
reloc_prefix=$reloc_dir/bundle
reloc_fakebin=$reloc_dir/fakebin
reloc_cache=$reloc_dir/cache
mkdir -p \
    "$reloc_prefix/bin" \
    "$reloc_prefix/lib" \
    "$reloc_prefix/root/usr/lib/x86_64-linux-gnu" \
    "$reloc_fakebin" \
    "$reloc_cache"
cat >"$reloc_prefix/bin/postgres" <<RELOC_PG_EOF
#!/bin/sh
if [ "\${1-}" = "--version" ]; then
    printf '%s\n' "\${LD_LIBRARY_PATH-}" >"$reloc_dir/version-ldpath.txt"
    echo "postgres (PostgreSQL) 16.9"
    exit 0
fi
exit 0
RELOC_PG_EOF
cat >"$reloc_prefix/bin/initdb" <<'RELOC_INITDB_EOF'
#!/bin/sh
exit 0
RELOC_INITDB_EOF
chmod +x "$reloc_prefix/bin/postgres" "$reloc_prefix/bin/initdb"

cat >"$reloc_fakebin/bwrap" <<'RELOC_BWRAP_EOF'
#!/bin/sh
set -eu
exec python3 -c '
import json, os, socket, sys, time

log_path = os.environ["RELOC_BWRAP_LOG"]
argv = sys.argv[1:]
with open(log_path, "a", encoding="utf-8") as fh:
    fh.write(json.dumps(argv) + "\n")

sock_dir = None
i = 0
while i < len(argv):
    if argv[i] == "--bind" and i + 2 < len(argv) and argv[i + 2] == "/run/postgresql":
        sock_dir = argv[i + 1]
        i += 3
        continue
    i += 1

if "--single" in argv:
    sys.stdin.read()
    sys.exit(0)

if sock_dir is not None and "postgres" in argv:
    os.chdir(sock_dir)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(".s.PGSQL.5432")
    srv.listen(1)
    print("database system is ready to accept connections", flush=True)
    while True:
        time.sleep(1)
' "$@"
RELOC_BWRAP_EOF
chmod +x "$reloc_fakebin/bwrap"

reloc_gate_pg=$(dirname "$gate")/gate-pg.sh
(
    export PATH="$reloc_fakebin:$PATH"
    export XDG_CACHE_HOME="$reloc_cache"
    export SPAWN_GATE_PG_BIN="$reloc_prefix/bin"
    export RELOC_BWRAP_LOG="$reloc_dir/bwrap-calls.jsonl"
    unset SPAWN_GATE_PG_IMAGE
    # shellcheck source=scripts/rsi/gate-pg.sh
    . "$reloc_gate_pg"
    gate_pg_start "$reloc_dir/run" 1
    gate_pg_stop
)
mkdir -p "$reloc_dir/usr-files" "$reloc_dir/usr-data"
printf 'PATH=/usr/bin:/bin\nLANG=C.UTF-8\n' >"$reloc_dir/usr-files/env"
: >"$reloc_dir/usr-files/passwd"
: >"$reloc_dir/usr-files/group"
(
    export PATH="$reloc_fakebin:$PATH"
    export RELOC_BWRAP_LOG="$reloc_dir/bwrap-usr.jsonl"
    unset SPAWN_GATE_PG_IMAGE SPAWN_GATE_PG_BIN
    # shellcheck source=scripts/rsi/gate-pg.sh
    . "$reloc_gate_pg"
    gate_pg_prefix=/usr/lib/postgresql/16
    gate_pg_bwrap - "$reloc_dir/usr-files" "$reloc_dir/usr-data" - - initdb
)

reloc_expected_ld="$reloc_prefix/lib:$reloc_prefix/root/usr/lib/x86_64-linux-gnu:$reloc_prefix/root/usr/lib"
expect "relocated SPAWN_GATE_PG_BIN passes LD_LIBRARY_PATH to postgres --version" \
    "$(cat "$reloc_dir/version-ldpath.txt")" "$reloc_expected_ld"
reloc_verify=$(python3 - "$reloc_dir/bwrap-calls.jsonl" "$reloc_dir/bwrap-usr.jsonl" "$reloc_prefix" "$reloc_expected_ld" <<'RELOC_ASSERT_EOF'
import json, sys

calls_path, usr_path, prefix, expected_ld = sys.argv[1:5]
with open(calls_path, encoding="utf-8") as fh:
    calls = [json.loads(line) for line in fh if line.strip()]
if len(calls) < 3:
    raise SystemExit(f"expected >=3 bwrap calls, got {len(calls)}")

def check_call(argv, cmd_name):
    if "--clearenv" not in argv:
        raise SystemExit(f"{cmd_name}: missing --clearenv: {argv}")
    clear_idx = argv.index("--clearenv")
    cmd_idx = argv.index(cmd_name)
    found_bind = any(
        argv[i:i + 3] == ["--ro-bind", prefix, prefix] and i < clear_idx
        for i in range(len(argv) - 2)
    )
    if not found_bind:
        raise SystemExit(f"{cmd_name}: missing --ro-bind {prefix} before --clearenv: {argv}")
    found_ld = any(
        argv[i:i + 3] == ["--setenv", "LD_LIBRARY_PATH", expected_ld]
        and clear_idx < i < cmd_idx
        for i in range(len(argv) - 2)
    )
    if not found_ld:
        raise SystemExit(
            f"{cmd_name}: missing --setenv LD_LIBRARY_PATH={expected_ld} after --clearenv: {argv}"
        )

initdb_calls = [c for c in calls if "initdb" in c]
pg_calls = [c for c in calls if "postgres" in c]
if not initdb_calls or len(pg_calls) < 2:
    raise SystemExit(f"unexpected call breakdown: initdb={len(initdb_calls)} postgres={len(pg_calls)}")
check_call(initdb_calls[0], "initdb")
for call in pg_calls:
    check_call(call, "postgres")

with open(usr_path, encoding="utf-8") as fh:
    usr_calls = [json.loads(line) for line in fh if line.strip()]
if len(usr_calls) != 1 or "LD_LIBRARY_PATH" in usr_calls[0]:
    raise SystemExit(f"/usr/* prefix unexpectedly passed LD_LIBRARY_PATH: {usr_calls}")

print("RELOCATED_PG_LD_OK")
RELOC_ASSERT_EOF
)
expect "relocated SPAWN_GATE_PG_BIN passes --setenv LD_LIBRARY_PATH after --clearenv to initdb and postgres" \
    "$reloc_verify" "RELOCATED_PG_LD_OK"
echo "ok   relocated SPAWN_GATE_PG_BIN LD_LIBRARY_PATH bwrap regression passed"

# Base build exit 127 (missing host toolchain in sandbox) fails as host fault
# (exit 3), never as a false "base does not build" rejection; non-127 failures
# continue to reject as "base does not build".
base_127_scen=$work/scen-base-build-127
mkdir -p "$base_127_scen"
printf 'judge/\n' >"$base_127_scen/protected"
printf '#!/bin/sh\nexit 0\n' >"$base_127_scen/098.sh"
printf '#!/bin/sh\nmissing_toolchain_binary_for_gate_127_test\n' >"$base_127_scen/build"
chmod +x "$base_127_scen/098.sh" "$base_127_scen/build"
base_127_out=$(judge "$good" "" "$base_127_scen")
expect "trusted base build exit 127 fails as host fault (exit 3)" "$base_127_out" 'exit=3'
expect "trusted base build exit 127 names missing host toolchain" \
    "$(cat "$work/gate.out")" 'trusted base build exited 127 (missing host toolchain in sandbox); failing as host fault'
refuse "trusted base build exit 127 does not reject base" \
    "$(cat "$work/gate.out")" 'base does not build'

base_fail_scen=$work/scen-base-build-fail
mkdir -p "$base_fail_scen"
printf 'judge/\n' >"$base_fail_scen/protected"
printf '#!/bin/sh\nexit 0\n' >"$base_fail_scen/099.sh"
printf '#!/bin/sh\necho "compile error" >&2\nexit 1\n' >"$base_fail_scen/build"
chmod +x "$base_fail_scen/099.sh" "$base_fail_scen/build"
base_fail_out=$(judge "$good" "" "$base_fail_scen")
expect "trusted base build non-127 failure rejects as base does not build" \
    "$base_fail_out" 'exit=0 {"verdict":"rejected","reason":"base does not build"}'

# Verified test names travel on gate stdout as grouped 40-per-line
# VERIFIED_TESTS lines before the compact verdict JSON line rather than
# splicing thousands of names into $SPAWN_GATE_VERDICT (64 KiB MaxVerdict cap).
vt_scen=$work/scen-verified-tests-size
mkdir -p "$vt_scen"
printf 'judge/\n' >"$vt_scen/protected"
printf '#!/bin/sh\nexit 0\n' >"$vt_scen/build"
printf '#!/bin/sh\nexit 0\n' >"$vt_scen/097.sh"
cat >"$vt_scen/check-many-tests.sh" <<'VT_SCEN_EOF'
#!/bin/sh
set -eu
i=2999
while [ "$i" -ge 0 ]; do
    printf 'VERIFIED_TESTS crate_pkg::mod_0::test_%04d\n' "$i"
    i=$((i - 1))
done
printf 'VERIFIED_TESTS bad/slash crate_pkg::mod_0::test_0000\n'
VT_SCEN_EOF
chmod +x "$vt_scen/build" "$vt_scen/097.sh" "$vt_scen/check-many-tests.sh"
vt_out=$(judge "$good" "" "$vt_scen")
expect "3,000 verified tests still produce an accepted verdict" "$vt_out" 'exit=0 {"verdict":"accepted"}'
refuse "SPAWN_GATE_VERDICT does not splice verified_tests" "$(cat "$integrator/verdict")" '"verified_tests"'
expect "stdout ends with the compact verdict JSON line" \
    "$(tail -n 1 "$work/gate.out")" "$(cat "$integrator/verdict")"
vt_verify=$(python3 - "$integrator/verdict" "$work/gate.out" <<'VT_ASSERT_EOF'
import json, sys

verdict_path, gate_out_path = sys.argv[1:3]
with open(verdict_path, "rb") as fh:
    raw_verdict = fh.read()
if len(raw_verdict) >= 4096:
    raise SystemExit(f"verdict file too large: {len(raw_verdict)} bytes")
verdict_obj = json.loads(raw_verdict.decode("utf-8"))
if "verified_tests" in verdict_obj:
    raise SystemExit(f"unexpected verified_tests key in verdict file: {verdict_obj}")

with open(gate_out_path, encoding="utf-8") as fh:
    lines = [line.rstrip("\r\n") for line in fh]
if not lines:
    raise SystemExit("empty gate.out")
if lines[-1].encode("utf-8") != raw_verdict.strip():
    raise SystemExit("gate.out trailing line does not match verdict file")

vt_indices = [idx for idx, line in enumerate(lines) if line.startswith("VERIFIED_TESTS ")]
if len(vt_indices) != 75:
    raise SystemExit(f"expected 75 grouped VERIFIED_TESTS lines, got {len(vt_indices)}")
expected_indices = list(range(len(lines) - 1 - len(vt_indices), len(lines) - 1))
if vt_indices != expected_indices:
    raise SystemExit("VERIFIED_TESTS lines must appear contiguously right before the final verdict JSON line")

tokens = []
for idx in vt_indices:
    row = lines[idx][len("VERIFIED_TESTS "):].split(" ")
    if not (1 <= len(row) <= 40):
        raise SystemExit(f"unexpected VERIFIED_TESTS token count {len(row)} on line {idx + 1}")
    tokens.extend(row)

expected = [f"crate_pkg::mod_0::test_{i:04d}" for i in range(3000)]
if tokens != expected:
    raise SystemExit(f"mismatch: len={len(tokens)} first={tokens[:3]} last={tokens[-3:]}")

print("VERIFIED_TESTS_STDOUT_OK")
VT_ASSERT_EOF
)
expect "grouped VERIFIED_TESTS stdout lines preserve 3,000 deduplicated sorted tests under 4 KiB verdict" \
    "$vt_verify" "VERIFIED_TESTS_STDOUT_OK"

echo "gate: all cases pass"
