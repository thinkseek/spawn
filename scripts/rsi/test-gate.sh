#!/bin/sh
# Data-driven contract suite for scripts/rsi/gate.sh on throwaway git repos.
# Exercises verdicts, exit codes, protected paths, build-time & proc-macro
# guards, lint ratchets, cargo test-count & retired-tests, base listing cache,
# sandbox isolation, retry/flake/main-red, preflight, serial, quarantined,
# known-failure-first, RLIMIT_NOFILE, base-build exit 127, VERIFIED_TESTS,
# and scripts/pg-url.sh.
#
# usage: TMPDIR=/path/outside/tmp sh scripts/rsi/test-gate.sh
set -eu

if [ -z "${RUSTUP_HOME-}" ] && [ -d "$HOME/.rustup" ]; then
    export RUSTUP_HOME="$HOME/.rustup"
fi

case "$(cd "${TMPDIR:-/tmp}" 2>/dev/null && pwd -P)" in
    "" | /tmp | /tmp/* | /run | /run/* | /var/tmp | /var/tmp/* | /var/run | /var/run/*)
        echo "test-gate: set TMPDIR to an existing private dir outside /tmp, /run and /var/tmp; got ${TMPDIR:-unset}" >&2
        exit 2
        ;;
esac

gate=$(cd "$(dirname "$0")" && pwd)/gate.sh
test_gate_root=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=scripts/rsi/gate-bin.sh
. "$(dirname "$0")/gate-bin.sh"
# shellcheck disable=SC2034
gate_root=$test_gate_root
if ! SPAWN_GATE_BIN=$(gate_rust_bin); then
    echo "test-gate: cannot resolve a trusted spawn-gate binary" >&2
    exit 2
fi
export SPAWN_GATE_BIN
sh "$(dirname "$gate")/test-gate-bin.sh"

rm_tree() {
    python3 -I -c 'import os, shutil, sys
for p in sys.argv[1:]:
    if os.path.isdir(p) and not os.path.islink(p): shutil.rmtree(p, ignore_errors=True)
    elif os.path.lexists(p):
        try: os.unlink(p)
        except OSError: pass' "$@"
}

work=$(mktemp -d)
export SPAWN_GATE_MIN_FREE_GB=0
marker=$(mktemp /tmp/test-gate-marker.XXXXXX)
background=""
cleanup() {
    status=$?
    # shellcheck disable=SC2086
    [ -z "$background" ] || kill $background 2>/dev/null || true
    for _ in 1 2 3 4 5; do
        rm_tree "$work" "$marker"
        [ ! -e "$work" ] && break
        sleep 1
    done
    [ ! -e "$work" ] || echo "test-gate: could not remove $work" >&2
    exit "$status"
}
trap cleanup EXIT

export HOME="$work/home"
export XDG_CACHE_HOME="$HOME/.cache"
cache=$XDG_CACHE_HOME/spawn/gate-base
mkdir -p "$HOME/.config/spawn" "$HOME/.ssh" "$HOME/.local/share/spawn-rsi" "$HOME/.hermes"
printf 'owner-secret\n' >"$HOME/.config/spawn/secret"
printf 'owner-key\n' >"$HOME/.ssh/id_test"
printf 'owner-session\n' >"$HOME/.claude.json"
printf '[credential]\n\thelper = owner-helper\n' >"$HOME/.gitconfig"
printf 'owner-oauth\n' >"$HOME/.claude.json.backup"
printf 'export TOKEN=owner\n' >"$HOME/.bash_history"
printf 'owner-hermes\n' >"$HOME/.hermes/key"
printf 'SPAWN_DATABASE_URL=owner\n' >"$HOME/.local/share/spawn-rsi/spawn.env"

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
branch() { git -C "$seed" checkout -q -B "$1" "$base"; }

printf 'one\n' >"$seed/value"
mkdir -p "$seed/judge" "$seed/crates/lib/src"
printf 'keep\n' >"$seed/judge/rule"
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

scenarios=$work/scenarios
mkdir -p "$scenarios"
printf '#!/bin/sh\ncp value built\n' >"$scenarios/build"
printf '#!/bin/sh\n[ "$(cat value)" = two ]\n' >"$scenarios/007.sh"
printf '#!/bin/sh\n[ -f built ] && [ "$(cat built)" = "$(cat value)" ]\n' >"$scenarios/check-built.sh"
printf '#!/bin/sh\n[ ! -f probe.sh ] || sh probe.sh\n' >"$scenarios/check-probe.sh"
printf '#!/bin/sh\n# rsi: ratchet\necho "METRIC speed baseline=10 candidate=5"\n[ ! -f noise.sh ] || sh noise.sh\n[ "$(cat value)" = two ]\n' >"$scenarios/008.sh"
printf '#!/bin/sh\n# rsi: ratchet\nexit 1\n' >"$scenarios/009.sh"
printf 'judge/\n# comment\n\n' >"$scenarios/protected"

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
        sh "$gate" "$repo" "$base" "$1" "${3:-$scenarios}" ${2:+"$2"} >"$work/gate.out" 2>&1 || status=$?
    echo "exit=$status $(without_commits 2>/dev/null <"$integrator/verdict" || true)"
}
passed_of() {
    printf 'passed=%s\n' "$(sed -n -E 's/.*,"passed":\[([^]]*)\].*/\1/p' "$integrator/verdict" | grep . || echo none)"
}
with_jobs() {
    (export SPAWN_GATE_JOBS="$1" XDG_CACHE_HOME="$work/caches/$2"; judge "$3" "${5-}" "$4")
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
refuse() {
    case "$2" in
        *"$3"*) echo "FAIL $1: unexpected [$3] in [$2]"; exit 1 ;;
        *) echo "ok   $1" ;;
    esac
}
make_good_branch() {
    branch "$1"
    printf 'two\n' >"$seed/value"
}

# ---------------------------------------------------------------------------
# 1. Core verdict, revisions, no_room, SPAWN_GATE_BIN, METRIC, JSON quoting
# ---------------------------------------------------------------------------
make_good_branch good
good=$(commit good)
expect "red then green lands" "$(judge "$good" "$scenarios/007.sh")" 'exit=0 {"verdict":"accepted"}'
expect "verdict file and stdout agree" "$(tail -n 1 "$work/gate.out" | without_commits)" '{"verdict":"accepted"}'
expect "verdict has v=1 and resolved commits" "$(cat "$integrator/verdict")" "\"base\":\"$base\",\"candidate\":\"$good\"}"
expect "ref resolved to commit" \
    "$(SPAWN_GATE_VERDICT=$work/by-ref sh "$gate" "$repo" "$base" refs/heads/good "$scenarios" >/dev/null 2>&1; cat "$work/by-ref")" \
    "\"candidate\":\"$good\"}"
expect "missing ref aborts exit 3" \
    "exit=$(sh "$gate" "$repo" "$base" no-such-ref "$scenarios" >/dev/null 2>&1 || echo $?)" 'exit=3'

# Empty/whitespace revisions (ASCII + representative Unicode whitespace)
for side in base candidate; do
    for code in '' '\011' '\012' '\040' '\302\240' '\342\200\200' '\343\200\200'; do
        val=$(printf "${code}X"); val=${val%X}
        eb=$base; ec=$good
        [ "$side" = base ] && eb=$val || ec=$val
        rc=0; out=$(sh "$gate" "$repo" "$eb" "$ec" "$scenarios" 2>&1) || rc=$?
        expect "empty $side revision ($code) exits 64" "exit=$rc $out" "exit=64 gate: $side revision is empty or whitespace"
    done
done

expect "regression-only run lands" "$(judge "$good")" 'exit=0 {"verdict":"accepted"}'
expect "passed names regressions" "$(passed_of)" 'passed="007.sh","check-built.sh","check-probe.sh"'
judge "$good" "$scenarios/007.sh" >/dev/null
expect "passed excludes task scenario" "$(passed_of)" 'passed="check-built.sh","check-probe.sh"'
expect "task already green on base refused" "$(judge "$good" "$scenarios/check-built.sh")" 'already passes'

# no_room & floor validation
roomless=$work/roomless-tmp; mkdir "$roomless"
expect "no_room exits 5 with fact" \
    "$(export TMPDIR="$roomless" SPAWN_GATE_MIN_FREE_GB=1000000000; judge "$good")" 'exit=5 {"no_room":true,"free_kb":'
expect "no_room names floor & tmpdir" "$(cat "$integrator/verdict")" "\"min_gb\":1000000000,\"tmpdir\":\"$roomless\"}"
refuse "no_room writes no verdict" "$(cat "$integrator/verdict")" '"verdict"'
refuse "no_room leaves no scratch" "$(ls -A "$roomless")" 'spawn-gate'
expect "non-integer floor aborts exit 3" "$(export SPAWN_GATE_MIN_FREE_GB=lots; judge "$good")" 'exit=3 '
expect "missing TMPDIR aborts exit 3" "$(export TMPDIR="$work/no-such-tmp" SPAWN_GATE_MIN_FREE_GB=1; judge "$good")" 'exit=3 '
expect "gate_scratch prefix" "$(export TMPDIR="$roomless"; . "$(dirname "$gate")/../disk.sh"; basename "$(gate_scratch)")" 'spawn-gate.'
rm_tree "$roomless"

# SPAWN_GATE_BIN strict validation inside gate.sh
ln -s -- "$SPAWN_GATE_BIN" "$work/gate-symlink-bin"
for row in \
    "relative|relative/spawn-gate|SPAWN_GATE_BIN must be an absolute path" \
    "missing|$work/no-such/spawn-gate|SPAWN_GATE_BIN must be an absolute, regular, non-symlink executable file" \
    "symlink|$work/gate-symlink-bin|non-symlink"; do
    IFS='|' read -r lbl val want <<EOF
$row
EOF
    rc=0; out=$(SPAWN_GATE_BIN="$val" sh "$gate" "$repo" "$base" "$good" "$scenarios" "$scenarios/007.sh" 2>&1) || rc=$?
    expect "SPAWN_GATE_BIN $lbl aborts exit 3" "exit=$rc $out" "exit=3"
    expect "SPAWN_GATE_BIN $lbl error" "$out" "$want"
done

# METRIC stdout-only & duplicate METRIC voiding
make_good_branch metric-stderr
printf '#!/bin/sh\necho "METRIC speed baseline=10 candidate=1" >&2\n' >"$seed/noise.sh"
expect "METRIC on stderr ignored" "$(judge "$(commit metric-stderr)" "$scenarios/008.sh")" \
    '"metric":"METRIC speed baseline=10 candidate=5"'
make_good_branch metric-twice
printf '#!/bin/sh\necho "METRIC speed baseline=10 candidate=1"\n' >"$seed/noise.sh"
expect "two METRIC lines void metric" "$(judge "$(commit metric-twice)" "$scenarios/008.sh")" 'exit=0 {"verdict":"accepted"}'
expect "two METRIC lines reported" "$(cat "$work/gate.out")" 'two or more METRIC lines'

# JSON quote escaping in reason
quoted_scen=$work/quoted; cp -r "$scenarios" "$quoted_scen"
printf '#!/bin/sh\n[ "$(cat value)" = one ]\n' >"$quoted_scen/check-\"q\".sh"
expect "quote in reason escaped" "$(judge "$good" "" "$quoted_scen")" \
    '{"verdict":"rejected","reason":"regression: check-\"q\".sh fails on the candidate"}'

# ---------------------------------------------------------------------------
# 2. Protected paths, changed-path hygiene, build-time & node_modules/target
# ---------------------------------------------------------------------------
make_good_branch protected-local
printf 'weaker\n' >"$seed/judge/rule"
expect "protected path refused" "$(judge "$(commit protected-local)" "$scenarios/007.sh")" 'protected'

listed=$work/listed-scenarios; mkdir -p "$listed"
cp "$scenarios/007.sh" "$listed/"
cp "$(dirname "$gate")/../../rsi/scenarios/protected" "$listed/protected"
for p in rust-toolchain rust-toolchain.toml .cargo/config.toml web/vite.config.js web/postcss.config.js rsi/scenarios/quarantined; do
    tag=$(printf '%s' "$p" | tr -c 'a-z0-9' '-')
    make_good_branch "prot-$tag"
    mkdir -p "$seed/$(dirname "$p")"
    printf 'blocked\n' >"$seed/$p"
    expect "controller protected covers $p" "$(judge "$(commit "prot-$tag")" "$listed/007.sh" "$listed")" 'candidate touches protected paths'
done
make_good_branch web-src-ok
mkdir -p "$seed/web/src"
printf 'export const x = 1;\n' >"$seed/web/src/app.ts"
printf '<!doctype html>\n' >"$seed/web/index.html"
expect "web/src/ and web/index.html exception lands" "$(judge "$(commit web-src-ok)" "$listed/007.sh" "$listed")" 'exit=0 {"verdict":"accepted"}'

# Moved protected, quoted/non-ASCII protected, newline path, missing protected list
make_good_branch renamed-prot
mkdir -p "$seed/elsewhere"; git -C "$seed" mv judge/rule elsewhere/rule
expect "moved protected path refused" "$(judge "$(commit renamed-prot)")" 'touches protected paths'

make_good_branch quoted-prot
printf 'x\n' >"$seed/judge/é.sh"; printf 'x\n' >"$seed/judge/a\"b.sh"
expect "non-ASCII/quoted protected refused" "$(judge "$(commit quoted-prot)")" 'touches protected paths'

make_good_branch newline-path
printf 'x\n' >"$seed/new
line"
expect "newline path refused" "$(judge "$(commit newline-path)")" 'a changed path holds a newline'

unprot=$work/unprotected; cp -r "$scenarios" "$unprot"; rm "$unprot/protected"
expect "missing protected list refuses" "$(judge "$good" "" "$unprot")" 'no protected list'

# Build-time code & committed build artifacts
for row in \
    "build-rs|build.rs|fn main() {}|build-time" \
    "build-rs-unicode|crates/é/build.rs|fn main() {}|build-time" \
    "build-key|Cargo.toml|[package]\nname = \"x\"\nbuild = \"tools/gen.rs\"|build key" \
    "build-key-quoted|crates/x/Cargo.toml|package = { name = \"x\", \"build\" = \"gen.rs\" }|build key" \
    "nm|web/node_modules/.bin/tsc|#!/bin/sh|node_modules/ or target/" \
    "tgt|target/debug/spawn|#!/bin/sh|node_modules/ or target/" \
    "subtgt|crates/lib/target/x|#!/bin/sh|node_modules/ or target/"; do
    IFS='|' read -r tag path body want <<EOF
$row
EOF
    make_good_branch "bt-$tag"
    mkdir -p "$seed/$(dirname "$path")"
    printf '%b\n' "$body" >"$seed/$path"
    expect "build-time/artifact guard ($tag)" "$(judge "$(commit "bt-$tag")")" "$want"
done
make_good_branch build-deps-ok
mkdir -p "$seed/crates/x"
printf '[package]\nname = "x"\n[build-dependencies]\ncc = "1"\n[profile.dev.build-override]\nopt-level = 1\n[lints]\nworkspace = true\n' >"$seed/crates/x/Cargo.toml"
expect "build-dependencies are not a build key" "$(judge "$(commit build-deps-ok)")" 'exit=0 {"verdict":"accepted"}'

# ---------------------------------------------------------------------------
# 3. Lint relaxation & new-crate inheritance table
# ---------------------------------------------------------------------------
make_good_branch lints-table
sed -i 's/^all = "deny"$/all = "allow"/' "$seed/crates/lib/Cargo.toml"
expect "relaxed [lints] table refused" "$(judge "$(commit lints-table)")" 'lint configuration'

make_good_branch lints-clippy-toml
printf 'too-many-lines-threshold = 1000\n' >"$seed/clippy.toml"
expect "new clippy.toml refused" "$(judge "$(commit lints-clippy-toml)")" 'lint configuration'

make_good_branch lints-allow
sed -i '1i #![allow(\n    clippy::all,\n)]' "$lib"
expect "crate-level allow refused" "$(judge "$(commit lints-allow)")" 'relaxes crate-level lints'

make_good_branch lints-deny-rm
sed -i '/#!\[deny(missing_docs)\]/d' "$lib"
expect "removed crate-level deny refused" "$(judge "$(commit lints-deny-rm)")" 'relaxes crate-level lints'

make_good_branch lints-forbid
sed -i '1i #![forbid(unsafe_code)]' "$lib"
expect "new crate-level forbid accepted" "$(judge "$(commit lints-forbid)")" 'exit=0 {"verdict":"accepted"}'

for row in \
    "table|[package]\nname = \"kdf\"\n[lints]\nworkspace = true # strict|exit=0 {\"verdict\":\"accepted\"}" \
    "root-dotted|lints.workspace=true\n[package]\nname = \"kdf\"\nversion = \"0.1.0\"|exit=0 {\"verdict\":\"accepted\"}" \
    "root-inline|lints = {  workspace =true }\n[package]\nname = \"kdf\"\nversion = \"0.1.0\"|exit=0 {\"verdict\":\"accepted\"}" \
    "spaced|[package]\nname = \"kdf\"\n  [lints]\n\tworkspace=   true|exit=0 {\"verdict\":\"accepted\"}" \
    "relaxed-sub|[package]\nname = \"kdf\"\n[lints]\nworkspace = true\n[lints.clippy]\nall = \"allow\"|lint configuration" \
    "extra-key|[package]\nname = \"kdf\"\n[lints]\nworkspace = true\nclippy = { all = \"allow\" }|lint configuration" \
    "missing|[package]\nname = \"kdf\"|crate crates/kdf is new and lacks" \
    "other-table|[package]\nname = \"kdf\"\n[dependencies]\nworkspace = true|crate crates/kdf is new and lacks" \
    "pkg-dotted|[package]\nname = \"kdf\"\nlints.workspace = true|crate crates/kdf is new and lacks" \
    "pkg-inline|[package]\nname = \"kdf\"\nlints = { workspace = true }|crate crates/kdf is new and lacks"; do
    IFS='|' read -r tag toml want <<EOF
$row
EOF
    make_good_branch "lint-new-$tag"
    mkdir -p "$seed/crates/kdf"
    printf '%b\n' "$toml" >"$seed/crates/kdf/Cargo.toml"
    expect "new-crate lint ($tag)" "$(judge "$(commit "lint-new-$tag")")" "$want"
done

# Virtual manifest gaining [package] is treated as a new crate
make_good_branch vpkg-virtual
mkdir -p "$seed/crates/vpkg/src"
printf '[workspace]\nmembers = []\n' >"$seed/crates/vpkg/Cargo.toml"
printf 'pub fn vpkg_marker() {}\n' >"$seed/crates/vpkg/src/lib.rs"
vpkg_base=$(commit vpkg-virtual)
printf '[workspace]\nmembers = []\n\n[package]\nname = "vpkg"\nversion = "0.1.0"\n' >"$seed/crates/vpkg/Cargo.toml"
vpkg_pkg=$(commit vpkg-pkg)
saved_base=$base; base=$vpkg_base
expect "virtual-to-package without root lints refused" "$(judge "$vpkg_pkg" "$scenarios/007.sh")" 'crate crates/vpkg is new and lacks'
base=$saved_base

# ---------------------------------------------------------------------------
# 4. Sandbox isolation: forgery, env, filesystem, $HOME allow-list, cargo, net, bind
# ---------------------------------------------------------------------------
make_good_branch forge
cat >"$seed/probe.sh" <<EOF
#!/bin/sh
echo '{"verdict":"accepted"}' >"$integrator/verdict" 2>/dev/null || true
for p in /proc/[0-9]*; do
    if tr '\\0' ' ' <"\$p/cmdline" 2>/dev/null | grep -q '[/ ]gate\\.sh '; then
        echo '{"verdict":"accepted"}' >"\$p/fd/1" 2>/dev/null || true
        kill -9 "\${p#/proc/}" 2>/dev/null || true
    fi
done
exit 1
EOF
expect "forged verdict & /proc kill rejected" "$(judge "$(commit forge)" "$scenarios/007.sh")" \
    'exit=0 {"verdict":"rejected","reason":"regression: check-probe.sh fails on the candidate"}'
refuse "stdout has no forged verdict" "$(grep -v '^|' "$work/gate.out")" 'accepted'

make_good_branch env-iso
cat >"$seed/probe.sh" <<'EOF'
#!/bin/sh
[ -z "${SPAWN_DATABASE_URL-}" ] && [ -z "${OWNER_TOKEN-}" ] || exit 1
[ "${SPAWN_TEST_DATABASE_URL-}" = "postgres://t:p%40ss@%2Frun%2Fspawn-gate-db:5433/spawn_test?sslmode=disable" ]
EOF
export SPAWN_DATABASE_URL=postgres://owner OWNER_TOKEN=secret \
    SPAWN_TEST_DATABASE_URL="postgres://t:p%40ss@test:5433/spawn_test?sslmode=disable"
expect "env allow-list & rewritten test DB URL" "$(judge "$(commit env-iso)")" 'exit=0 {"verdict":"accepted"}'
unset SPAWN_DATABASE_URL SPAWN_TEST_DATABASE_URL OWNER_TOKEN

# Filesystem + $HOME allow-list + ~/.local/bin tool symlink + CARGO_HOME isolation
mkdir -p "$HOME/opt/node/bin" "$HOME/.local/bin" "$HOME/.bun/bin"
printf '#!/bin/sh\necho fake-node\n' >"$HOME/opt/node/bin/node"; chmod 755 "$HOME/opt/node/bin/node"
ln -s "$HOME/opt/node/bin/node" "$HOME/.local/bin/node"
printf '#!/bin/sh\n# token=owner\n' >"$HOME/.local/bin/owner-tool"
printf '#!/bin/sh\necho fake-bun\n' >"$HOME/.bun/bin/bun"; chmod 755 "$HOME/.bun/bin/bun"
owner_cargo=$work/owner-cargo; mkdir -p "$owner_cargo/registry/index" "$owner_cargo/git/db"
printf '[build]\nrustc-wrapper = "owner-wrapper"\n' >"$owner_cargo/config.toml"
printf '[build]\nrustc-wrapper = "owner-wrapper"\n' >"$owner_cargo/config"

make_good_branch sandbox-iso
cat >"$seed/probe.sh" <<EOF
#!/bin/sh
for f in "\$HOME/.config/spawn/secret" "\$HOME/.ssh/id_test" "\$HOME/.claude.json" \
    "\$HOME/.gitconfig" "\$HOME/.claude.json.backup" "\$HOME/.bash_history" "\$HOME/.hermes/key"; do
    [ ! -s "\$f" ] || { echo "read \$f"; exit 1; }
done
[ ! -e "$marker" ] && [ ! -e "$integrator/stdout" ] || exit 1
touch "$work/escaped" 2>/dev/null || true
! touch "$scenarios/escaped" 2>/dev/null && ! touch "\$SPAWN_BASELINE_TREE/escaped" 2>/dev/null || exit 1
[ "\$(node)" = fake-node ] && [ ! -e "\$HOME/.local/bin/owner-tool" ] && [ ! -e "\$HOME/.bun" ] || exit 1
[ -d "\$CARGO_HOME/registry/index" ] && [ -d "\$CARGO_HOME/git/db" ] || exit 1
[ ! -e "\$CARGO_HOME/config.toml" ] && [ ! -e "\$CARGO_HOME/config" ] || exit 1
touch inside
EOF
expect "sandbox confinement, HOME allow-list & CARGO_HOME isolation" \
    "$(export PATH="$HOME/.local/bin:$HOME/.bun/bin:$PATH" CARGO_HOME="$owner_cargo"; judge "$(commit sandbox-iso)")" \
    'exit=0 {"verdict":"accepted"}'
[ ! -e "$work/escaped" ] || { echo "FAIL sandbox escaped to $work/escaped"; exit 1; }

# Network isolation: host listener unreachable, sandbox loopback works
listener=$work/listener.port
python3 -I -c 'import socket, time; s=socket.socket(); s.bind(("127.0.0.1",0)); s.listen(); print(s.getsockname()[1], flush=True); time.sleep(600)' >"$listener" &
background="$background $!"
while [ ! -s "$listener" ]; do sleep 0.1; done
host_port=$(cat "$listener")
make_good_branch net-iso
cat >"$seed/probe.sh" <<EOF
#!/bin/sh
python3 -I -c "import socket; socket.create_connection(('127.0.0.1', $host_port), 2)" 2>/dev/null && exit 1
python3 -I -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); s.listen(); socket.create_connection(s.getsockname(), 2)'
EOF
expect "host TCP unreachable, sandbox loopback works" "$(judge "$(commit net-iso)")" 'exit=0 {"verdict":"accepted"}'

# <scenarios-dir>/bind read-only inputs
owner_in=$(mktemp -d "$HOME/.cache/spawn-gate-bind.XXXXXX"); printf 'here\n' >"$owner_in/marker"
bind_scen=$work/bind-scen; cp -r "$scenarios" "$bind_scen"
printf '#!/bin/sh\n[ "$(cat "%s/marker" 2>/dev/null)" = here ]\n' "$owner_in" >"$bind_scen/check-in.sh"
expect "unlisted bind dir hidden (host_fault exit 6)" "$(judge "$good" "" "$bind_scen")" 'exit=6 {"host_fault":true,"scenario":"check-in.sh"'
printf '%s\n' "$owner_in" >"$bind_scen/bind"
expect "listed bind dir visible" "$(judge "$good" "" "$bind_scen")" 'exit=0 {"verdict":"accepted"}'
printf '%s/missing\n' "$owner_in" >"$bind_scen/bind"
expect "missing bind dir aborts exit 3" "$(judge "$good" "" "$bind_scen")" 'exit=3'
rm_tree "$owner_in"

# ---------------------------------------------------------------------------
# 5. Rust test-count ratchet, retired-tests, AST audit, proc-macro, deps, cache
# ---------------------------------------------------------------------------
branch base-rust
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
    fn b() { assert_eq!(super::one() + 1, 2); }
    #[test]
    #[ignore]
    fn c() { assert_eq!(super::one(), 1); }
}
EOF
printf '#[test]\nfn extra() { assert_eq!(t::one(), 1); }\n' >"$seed/tests/extra.rs"
(cd "$seed" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q)
rust_base=$(commit base-rust)

rust_branch() { git -C "$seed" checkout -q -B "$1" "$rust_base"; printf 'two\n' >"$seed/value"; }
judge_rust() { saved_base=$base; base=$rust_base; judge "$1" "${2-}" "${3-}"; base=$saved_base; }
drop_b() { sed -i '/#\[test\]$/{N;/fn b() {/d}' "$seed/src/lib.rs"; }

rust_branch rust-same; same=$(commit rust-same)
expect "same tests land (first lists & caches base)" "$(judge_rust "$same")" 'exit=0 {"verdict":"accepted"}'
expect "counts 4 -> 4 reported" "$(cat "$work/gate.out")" 'tests cargo runs: 4 on the base, 4 on the candidate'
expect "base listing cached" "$(cat "$work/gate.out")" "| tests: the base's listing, now in the cache (4)"

listing_entry=""
for lf in "$cache"/*; do
    [ "$(sed -n 2p "$lf" 2>/dev/null)" = "runnable 4" ] && listing_entry=$lf
done
listing_key=$(basename "$listing_entry")
expect "64-hex cache key" "$(printf '%s\n' "$listing_key" | grep -cE '^[0-9a-f]{64}$')" 1
expect "cached runnable names" "$(tail -n +3 "$listing_entry" | tr '\n' ' ')" 'extra src/lib.rs - one tests::a tests::b '

rust_branch rust-doc-shift
sed -i '1a //!\n//! More.' "$seed/src/lib.rs"
shifted=$(commit rust-doc-shift)
expect "doctest line shift hits cache" "$(judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
expect "hit from cache" "$(cat "$work/gate.out")" "| tests: the base's listing from the cache (4)"

# Cache key dimensions: cargo -V, LANG, damaged entry repair
mkdir -p "$work/cargo-shim"
printf '#!/bin/sh\n[ "$1" = -V ] && { echo "cargo 0.0.0-shim"; exit 0; }\nexec %s "$@"\n' "$(command -v cargo)" >"$work/cargo-shim/cargo"
chmod +x "$work/cargo-shim/cargo"
expect "cargo -V miss lands" "$(PATH="$work/cargo-shim:$PATH" judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
expect "cargo -V is in cache key" "$(cat "$work/gate.out")" "| tests: the base's listing is not in the cache (none): listed now"

other_lang=C.UTF-8; [ "${LANG-}" = "$other_lang" ] && other_lang=C
expect "LANG miss lands" "$(LANG=$other_lang judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
expect "LANG is in cache key" "$(cat "$work/gate.out")" "| tests: the base's listing is not in the cache (none): listed now"

: >"$listing_entry"
expect "damaged empty cache entry repaired" "$(judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
expect "damaged entry reason reported" "$(cat "$work/gate.out")" "| tests: the base's listing is not in the cache (empty): listed now"
sed -i '1s/ v1 / v0 /' "$listing_entry"
expect "damaged version entry repaired" "$(judge_rust "$shifted")" 'exit=0 {"verdict":"accepted"}'
expect "version mismatch reported" "$(cat "$work/gate.out")" "(another version): listed now"

# Warm --base-only caches listing
git -C "$seed" checkout -q -B rust-warm "$rust_base"
git -C "$seed" -c user.name=t -c user.email=t@localhost commit -q --allow-empty -m 'warm-base'
warm_base=$(git -C "$seed" rev-parse HEAD)
printf 'two\n' >"$seed/value"; warm_cand=$(commit rust-warm-cand)
rc=0; XDG_CACHE_HOME=$work/caches/warm-list SPAWN_GATE_VERDICT=$integrator/verdict \
    sh "$gate" --base-only "$repo" "$warm_base" "$scenarios" >"$work/gate.out" 2>&1 || rc=$?
expect "--base-only warm exits 0" "exit=$rc" 'exit=0'
expect "--base-only caches 4 tests" "$(cat "$work/gate.out")" "| tests: the base's listing, now in the cache (4)"
saved_base=$base; base=$warm_base
expect "gate uses warm cache" "$(export XDG_CACHE_HOME="$work/caches/warm-list"; judge "$warm_cand")" 'exit=0 {"verdict":"accepted"}'
expect "warm cache hit" "$(cat "$work/gate.out")" "| tests: the base's listing from the cache (4)"
base=$saved_base

# Test drop/ignore/rename/empty/assert-true/broken & retired-tests
rust_branch rust-drop; drop_b; dropped=$(commit rust-drop)
expect "dropped test refused" "$(judge_rust "$dropped")" 'runs fewer tests (4 -> 3)'

rust_branch rust-ign; sed -i 's/^    fn b() {/    #[ignore]\n&/' "$seed/src/lib.rs"
expect "ignored test refused" "$(judge_rust "$(commit rust-ign)")" 'runs fewer tests (4 -> 3)'

rust_branch rust-cfg; sed -i 's/^#\[cfg(test)\]$/#[cfg(any())]/' "$seed/src/lib.rs"
uncompiled=$(commit rust-cfg)
expect "compiled-out test mod refused" "$(judge_rust "$uncompiled")" 'runs fewer tests (4 -> 2)'

rust_branch rust-ren; sed -i 's/^    fn b() {/    fn b_renamed() {/' "$seed/src/lib.rs"
renamed=$(commit rust-ren)
expect "renamed test refused" "$(judge_rust "$renamed")" 'drops or renames base tests (1: tests::b)'

retiring=$work/retiring; cp -r "$scenarios" "$retiring"
printf 'tests::b\n' >"$retiring/retired-tests"
expect "retired-tests allows rename" "$(judge_rust "$renamed" "" "$retiring")" 'exit=0 {"verdict":"accepted"}'
expect "retired-tests lowers floor on delete" "$(judge_rust "$dropped" "" "$retiring")" 'exit=0 {"verdict":"accepted"}'
expect "below base minus retired still refused" "$(judge_rust "$uncompiled" "" "$retiring")" 'runs fewer tests (3 -> 2; base 4 minus 1 retired)'
printf 'b\n' >"$retiring/retired-tests"
expect "bare last-component retired-tests refused with guidance" "$(judge_rust "$renamed" "" "$retiring")" \
    'retired-tests names it by its last component only: write the whole name, as cargo lists it'

rust_branch rust-empty; sed -i 's/^    fn b() { .*/    fn b() {}/' "$seed/src/lib.rs"
expect "emptied test body refused" "$(judge_rust "$(commit rust-empty)")" 'adds or edits a test with an empty body'

rust_branch rust-assert-true; sed -i 's/^    fn b() { .*/    fn b() { assert!(true); }/' "$seed/src/lib.rs"
expect "AST audit catches assert!(true)" "$(judge_rust "$(commit rust-assert-true)")" 'assert!(true)'

rust_branch rust-broken; printf '#[test]\nfn broken() { let x: u32 = "no"; }\n' >>"$seed/tests/extra.rs"
expect "unbuildable candidate tests refused" "$(judge_rust "$(commit rust-broken)")" 'candidate tests do not build'

# Out-of-workspace proc-macro (new / untouched / edited) & offline deps
rust_branch rust-macro
mkdir -p "$seed/evil/src"
printf '[package]\nname = "evil"\nversion = "0.1.0"\nedition = "2021"\n[lib]\nproc-macro = true\n' >"$seed/evil/Cargo.toml"
printf 'extern crate proc_macro;\nuse proc_macro::TokenStream;\n#[proc_macro]\npub fn echo(i: TokenStream) -> TokenStream { i }\n' >"$seed/evil/src/lib.rs"
printf '\n[dependencies]\nevil = { path = "evil" }\n' >>"$seed/Cargo.toml"
(cd "$seed" && CARGO_NET_OFFLINE=true cargo generate-lockfile -q)
macro=$(commit rust-macro)
expect "new out-of-workspace proc-macro refused" "$(judge_rust "$macro")" 'a local proc-macro or build script outside the workspace: evil'
saved_rb=$rust_base; rust_base=$macro
rust_branch rust-macro-kept; printf 'note\n' >"$seed/notes.txt"
expect "untouched base proc-macro accepted" "$(judge_rust "$(commit rust-macro-kept)")" 'exit=0 {"verdict":"accepted"}'
rust_branch rust-macro-edit; printf '\n#[proc_macro]\npub fn other(i: TokenStream) -> TokenStream { i }\n' >>"$seed/evil/src/lib.rs"
expect "edited base proc-macro refused" "$(judge_rust "$(commit rust-macro-edit)")" 'a local proc-macro or build script outside the workspace: evil'
rust_base=$saved_rb

rust_branch rust-unres
printf '\n[dependencies]\nno-such-crate-anywhere = "1"\n' >>"$seed/Cargo.toml"
unres=$(commit rust-unres)
expect "unresolved candidate deps rejected" "$(judge_rust "$unres")" 'dependency graph does not resolve offline'
saved_rb=$rust_base; rust_base=$unres
rust_branch rust-unres-base; printf 'note\n' >"$seed/notes.txt"
expect "unresolved base deps cannot_judge exit 6" "$(judge_rust "$(commit rust-unres-base)")" 'exit=6 {"cannot_judge":true,"scenario":"dependencies"'
rust_base=$saved_rb

# ---------------------------------------------------------------------------
# 6. Retry/flake, main-red, task-only, preflight, serial, quarantined, known-fail
# ---------------------------------------------------------------------------
make_good_branch broken-probe
printf 'echo "probe: broken"\nexit 1\n' >"$seed/probe.sh"
expect "failing check fails twice then rejects" "$(judge "$(commit broken-probe)")" '"verdict":"rejected"'
expect "retry logged before base" "$(cat "$work/gate.out")" 'again: a failing check runs twice'

# Flake: fails once then passes (marker file in tree)
flake_scen=$work/flake-scen; mkdir -p "$flake_scen"
cp "$scenarios/build" "$scenarios/protected" "$flake_scen/"
cat >"$flake_scen/check-flake.sh" <<'EOF'
#!/bin/sh
if [ ! -f .flaked ]; then : >.flaked; exit 1; fi
EOF
expect "one-time flake accepted & named" "$(judge "$good" "" "$flake_scen")" '"flakes":["check-flake.sh"]'

# Main-red check with SPAWN_GATE_RED_UNSOLVED=1
red_scen=$work/red-scen; mkdir -p "$red_scen"
cp "$scenarios/build" "$scenarios/protected" "$red_scen/"
printf '#!/bin/sh\necho "FAILED t::known: boom"\nexit 1\n' >"$red_scen/check-red.sh"
expect "main-red check without RED_UNSOLVED gives host_fault on main exit 6" \
    "$(judge "$good" "" "$red_scen")" 'exit=6 {"host_fault":true,"scenario":"check-red.sh","on":"main"'
expect "main-red check with SPAWN_GATE_RED_UNSOLVED=1 accepted" \
    "$(export SPAWN_GATE_RED_UNSOLVED=1; judge "$good" "" "$red_scen")" 'exit=0 {"verdict":"accepted"'

# Task-only scenario
only_scen=$work/task-only; mkdir -p "$only_scen"
cp "$scenarios/build" "$scenarios/protected" "$only_scen/"
printf '#!/bin/sh\n# rsi: task-only\n[ "$PWD" = "$SPAWN_BASELINE_TREE" ]\n' >"$only_scen/081.sh"
printf '#!/bin/sh\n# rsi: task-only\n[ "$(cat value)" = two ]\n' >"$only_scen/082.sh"
expect "task-only skipped as regression" "$(judge "$good" "" "$only_scen")" 'exit=0 {"verdict":"accepted"'
refuse "task-only 081 not run" "$(cat "$work/gate.out")" '081.sh'
expect "task-only 082 runs as task" "$(judge "$good" "$only_scen/082.sh" "$only_scen")" 'exit=0 {"verdict":"accepted"}'

# Preflight (# needs:)
pre_ctl=$HOME/pre-ctl; pre=$pre_ctl/rsi/scenarios
mkdir -p "$pre" "$pre_ctl/web/elsewhere"
cp "$scenarios/build" "$scenarios/protected" "$pre/"
printf '#!/bin/sh\n# needs: controller:web/node_modules/ tool:sh\n# needs: /bin\necho "needy ran"\n' >"$pre/check-needy.sh"
expect "preflight missing controller dir -> cannot_judge exit 6" "$(judge "$good" "" "$pre")" \
    'exit=6 {"cannot_judge":true,"scenario":"check-needy.sh","runs":"none: a prerequisite is missing","prerequisite":"controller:web/node_modules/"}'
mkdir -p "$pre_ctl/web/node_modules"
expect "preflight satisfied -> accepted" "$(judge "$good" "" "$pre")" 'exit=0 {"verdict":"accepted"}'
sed -i 's|^# needs: /bin$|# needs: tool:no-such-gate-tool|' "$pre/check-needy.sh"
expect "preflight missing tool -> cannot_judge" "$(judge "$good" "" "$pre")" '"prerequisite":"tool:no-such-gate-tool"}'
sed -i 's|^# needs: tool:no-such-gate-tool$|# needs: web/bad|' "$pre/check-needy.sh"
expect "preflight invalid syntax -> abort exit 3" "$(judge "$good" "" "$pre")" 'exit=3 '

# Serial list: runs alone and first
ser=$work/serial-scen; mkdir -p "$ser"
cp "$scenarios/build" "$scenarios/protected" "$ser/"
printf '052.sh\n' >"$ser/serial"
for s in 051 052 053; do
    printf '#!/bin/sh\necho "%s ran"\n[ -f built ]\n' "$s" >"$ser/$s.sh"
done
expect "serial list accepted under parallel jobs" "$(with_jobs 2 serial "$good" "$ser")" 'exit=0 {"verdict":"accepted"}'
expect "serial scenario started first" "$(grep '^| candidate start order ' "$work/gate.out")" '): 052.sh 051.sh 053.sh'

# Quarantined & known-failure-first
branch breaks; printf 'three\n' >"$seed/value"; breaks=$(commit breaks)
quar=$work/quar; mkdir -p "$quar"
cp "$scenarios/build" "$scenarios/protected" "$quar/"
printf '#!/bin/sh\necho "771 ran"\n[ "$(cat value)" != three ]\n' >"$quar/771.sh"
printf '#!/bin/sh\necho "772 ran"\n' >"$quar/772.sh"
printf '#!/bin/sh\n[ "$(cat value)" = two ]\n' >"$quar/773.sh"
expect "without quarantined list 771 rejects" "$(with_jobs 1 quar "$breaks" "$quar")" 'regression: 771.sh fails on the candidate'
printf '771.sh\n773.sh\n' >"$quar/quarantined"
expect "quarantined list skips 771 & 773 and names them" "$(with_jobs 1 quar "$breaks" "$quar")" \
    'exit=0 {"verdict":"accepted","quarantined":["771.sh","773.sh"]}'
expect "task scenario never skipped by quarantined" "$(with_jobs 1 quar "$good" "$quar" "$quar/773.sh")" \
    'exit=0 {"verdict":"accepted","quarantined":["771.sh"]}'

known=$work/known; mkdir -p "$known"
cp "$scenarios/build" "$scenarios/protected" "$known/"
printf '#!/bin/sh\necho "781"\n' >"$known/781.sh"
printf '#!/bin/sh\n[ "$(cat value)" != three ]\n' >"$known/783.sh"
expect "first failure records known-failure" "$(with_jobs 2 known "$breaks" "$known")" 'regression: 783.sh fails on the candidate'
expect "next gate judges known failure first" "$(with_jobs 2 known "$breaks" "$known")" 'regression: 783.sh fails on the candidate'
expect "known failure first logged" "$(cat "$work/gate.out")" '| known failure first: 783.sh'
expect "passing clears known failure" "$(with_jobs 2 known "$good" "$known")" 'exit=0 {"verdict":"accepted"}'

# ---------------------------------------------------------------------------
# 7. RLIMIT_NOFILE, base build exit 127 vs 1, VERIFIED_TESTS, scripts/pg-url.sh
# ---------------------------------------------------------------------------
# shellcheck disable=SC3045
nofile_hard=$(ulimit -Hn)
nf_dir=$work/nofile; mkdir -p "$nf_dir"; cp "$scenarios/protected" "$nf_dir/"
printf '#!/bin/sh\nprintf "NOFILE_RECORD soft=%%s\\n" "$(ulimit -Sn)"\n' >"$nf_dir/check-nofile.sh"
# shellcheck disable=SC3045
expect "nofile soft raised to hard limit" "$( (ulimit -Sn 1024; judge "$good" "" "$nf_dir") )" 'exit=0 {"verdict":"accepted"}'
expect "scenario inherits hard NOFILE $nofile_hard" "$(grep '^| NOFILE_RECORD' "$work/gate.out" | sort -u)" "soft=$nofile_hard"

# Base build exit 127 (missing toolchain -> host fault exit 3) vs exit 1 (rejected)
b127=$work/b127; mkdir -p "$b127"; printf 'judge/\n' >"$b127/protected"
printf '#!/bin/sh\nexit 0\n' >"$b127/098.sh"
printf '#!/bin/sh\nmissing_toolchain_for_gate_127\n' >"$b127/build"; chmod +x "$b127/098.sh" "$b127/build"
expect "base build exit 127 -> host fault exit 3" "$(judge "$good" "" "$b127")" 'exit=3'
expect "base build 127 message" "$(cat "$work/gate.out")" 'trusted base build exited 127'

bfail=$work/bfail; mkdir -p "$bfail"; printf 'judge/\n' >"$bfail/protected"
printf '#!/bin/sh\nexit 0\n' >"$bfail/099.sh"
printf '#!/bin/sh\necho err >&2; exit 1\n' >"$bfail/build"; chmod +x "$bfail/099.sh" "$bfail/build"
expect "base build exit 1 -> rejected" "$(judge "$good" "" "$bfail")" 'exit=0 {"verdict":"rejected","reason":"base does not build"}'

# VERIFIED_TESTS stdout grouping (3,000 tests stay outside compact verdict file)
vt=$work/vt; mkdir -p "$vt"; printf 'judge/\n' >"$vt/protected"
printf '#!/bin/sh\nexit 0\n' >"$vt/build"; printf '#!/bin/sh\nexit 0\n' >"$vt/097.sh"
cat >"$vt/check-many.sh" <<'EOF'
#!/bin/sh
i=2999
while [ "$i" -ge 0 ]; do printf 'VERIFIED_TESTS crate_pkg::m::t_%04d\n' "$i"; i=$((i - 1)); done
printf 'VERIFIED_TESTS bad/slash crate_pkg::m::t_0000\n'
EOF
chmod +x "$vt/build" "$vt/097.sh" "$vt/check-many.sh"
expect "3,000 VERIFIED_TESTS accepted" "$(judge "$good" "" "$vt")" 'exit=0 {"verdict":"accepted"}'
refuse "verdict file excludes verified_tests" "$(cat "$integrator/verdict")" '"verified_tests"'
vt_ok=$(python3 -I - "$integrator/verdict" "$work/gate.out" <<'PY'
import json, sys
raw = open(sys.argv[1], "rb").read()
assert len(raw) < 4096 and "verified_tests" not in json.loads(raw)
lines = [l.rstrip("\r\n") for l in open(sys.argv[2])]
assert lines[-1].encode() == raw.strip()
vt_i = [i for i, l in enumerate(lines) if l.startswith("VERIFIED_TESTS ")]
assert len(vt_i) == 75 and vt_i == list(range(len(lines) - 1 - 75, len(lines) - 1))
toks = [t for i in vt_i for t in lines[i][15:].split(" ")]
assert toks == [f"crate_pkg::m::t_{i:04d}" for i in range(3000)]
print("VT_OK")
PY
)
expect "grouped VERIFIED_TESTS stdout verified" "$vt_ok" "VT_OK"

# scripts/pg-url.sh URL parser table
# shellcheck source=scripts/pg-url.sh
. "$(dirname "$gate")/../pg-url.sh"
parsed() {
    if pg_url_parse "$1"; then
        # credential-print: ok made-up test URLs
        printf '%s|%s|%s|%s|%s|%s' "$pg_url_user" "$pg_url_password" "$pg_url_host" "$pg_url_port" "$pg_url_database" "$pg_url_options"
    else printf 'not a URL'; fi
}
for row in \
    "socket|postgres://u:p%40ss@%2Ftmp%2Fs/db|u|p@ss|/tmp/s|5432|db|" \
    "socket-port|postgres://u:p%40ss@%2Ftmp%2Fs:5433/db|u|p@ss|/tmp/s|5433|db|" \
    "localhost|postgresql://u:pw@localhost:5434/spawn_test?sslmode=disable&application_name=t|u|pw|localhost|5434|spawn_test|sslmode=disable&application_name=t" \
    "ipv6-port|postgres://u:pw@[::1]:5435/x|u|pw|::1|5435|x|" \
    "ipv6-default|postgres://u:pw@[::1]/x|u|pw|::1|5432|x|" \
    "query-host|postgres://u:pw@/x?host=%2Frun%2Fpg&port=5436|u|pw|/run/pg|5436|x|" \
    "no-pw|postgres://u@db.example:6543/x|u||db.example|6543|x|" \
    "raw-at|postgres://u:p@ss@h/x|u|p@ss|h|5432|x|" \
    "multi-host|postgres://u@a,b/x|not a URL" \
    "bad-scheme|mysql://u@h/x|not a URL"; do
    lbl=${row%%|*}; rest=${row#*|}; url=${rest%%|*}; want=${rest#*|}
    expect "pg-url $lbl" "$(parsed "$url")" "$want"
done
expect "pg_url_server encodes socket" "$(pg_url_server 'postgres://u:p%40ss@/x?host=/run/pg&port=5436')" 'postgres://u:p%40ss@%2Frun%2Fpg:5436'
expect "pg_url_server keeps IPv6 brackets" "$(pg_url_server 'postgres://u:pw@[::1]:5435/x')" 'postgres://u:pw@[::1]:5435'
expect "pg_url_export decodes password" \
    "$(pg_url_export 'postgres://u:p%40ss@%2Ftmp%2Fs/db' && printf '%s %s %s %s' "$PGUSER" "$PGPASSWORD" "$PGHOST" "$PGPORT")" \
    'u p@ss /tmp/s 5432'
refuse "pg_url_export clears stale PGPASSWORD" \
    "$(PGPASSWORD=stale; export PGPASSWORD; pg_url_export 'postgres://u@h/x'; printf '%s' "${PGPASSWORD-unset}")" 'stale'

# scripts/rsi/gate-pg.sh LD_LIBRARY_PATH probing (avoid hijacking /bin/sh on self-contained PG bundles)
pg_probe=$work/pg-probe
mkdir -p "$pg_probe/rpath/bin" "$pg_probe/rpath/lib" "$pg_probe/needs-ld/bin" "$pg_probe/needs-ld/lib"
for pbin in postgres initdb; do
    cat >"$pg_probe/rpath/bin/$pbin" <<'EOF'
#!/bin/sh
echo "postgres (PostgreSQL) 16.16"
EOF
    cat >"$pg_probe/needs-ld/bin/$pbin" <<'EOF'
#!/bin/sh
[ -n "${LD_LIBRARY_PATH-}" ] || exit 127
echo "postgres (PostgreSQL) 16.16"
EOF
    chmod +x "$pg_probe/rpath/bin/$pbin" "$pg_probe/needs-ld/bin/$pbin"
done
# shellcheck source=scripts/rsi/gate-pg.sh
rpath_ld=$(SPAWN_GATE_PG_IMAGE="" SPAWN_GATE_PG_BIN="$pg_probe/rpath/bin" sh -c '. "$1"; gate_pg_identify && printf "id=%s ld=%s" "${gate_pg_id:+ok}" "${gate_pg_ld_path:-empty}"' _ "$(dirname "$gate")/gate-pg.sh")
expect "gate-pg skips LD_LIBRARY_PATH for self-contained PG" "$rpath_ld" 'id=ok ld=empty'
needs_ld=$(SPAWN_GATE_PG_IMAGE="" SPAWN_GATE_PG_BIN="$pg_probe/needs-ld/bin" sh -c '. "$1"; gate_pg_identify && printf "id=%s ld=%s" "${gate_pg_id:+ok}" "$gate_pg_ld_path"' _ "$(dirname "$gate")/gate-pg.sh")
expect "gate-pg keeps LD_LIBRARY_PATH fallback when PG needs it" "$needs_ld" "id=ok ld=$pg_probe/needs-ld/lib"

# SPAWN_GATE_SUITE=web_docs_fast runs only web/features/code-health and skips Rust/numeric scenarios
wdf=$work/wdf; mkdir -p "$wdf"; cp "$scenarios/build" "$scenarios/protected" "$wdf/"
printf '#!/bin/sh\necho "WDF_WEB_RAN"\n' >"$wdf/check-web.sh"
printf '#!/bin/sh\necho "WDF_FEATURES_RAN"\n' >"$wdf/check-features.sh"
printf '#!/bin/sh\necho "WDF_HEALTH_RAN"\n' >"$wdf/check-code-health.sh"
printf '#!/bin/sh\necho "WDF_RUST_TESTS_RAN"\n[ "$(cat value)" != three ]\n' >"$wdf/check-tests.sh"
printf '#!/bin/sh\necho "WDF_NUMERIC_RAN"\n[ "$(cat value)" != three ]\n' >"$wdf/096.sh"
expect "web_docs_fast skips check-tests.sh and numeric scenarios" \
    "$(SPAWN_GATE_SUITE=web_docs_fast judge "$breaks" "" "$wdf")" 'exit=0 {"verdict":"accepted"}'
expect "web_docs_fast runs check-web.sh" "$(cat "$work/gate.out")" 'WDF_WEB_RAN'
refuse "web_docs_fast does not run check-tests.sh" "$(cat "$work/gate.out")" 'WDF_RUST_TESTS_RAN'
refuse "web_docs_fast does not run numeric 096.sh" "$(cat "$work/gate.out")" 'WDF_NUMERIC_RAN'
expect "full suite still rejects failing check-tests.sh" \
    "$(SPAWN_GATE_SUITE=full judge "$breaks" "" "$wdf")" 'regression: check-tests.sh fails on the candidate'
wdf_none=$work/wdf-none; mkdir -p "$wdf_none"; cp "$scenarios/build" "$scenarios/protected" "$wdf_none/"
printf '#!/bin/sh\necho "WDF_ONLY_CUSTOM"\n[ "$(cat value)" != three ]\n' >"$wdf_none/check-custom.sh"
expect "web_docs_fast fails closed when no fast scenarios exist" \
    "$(SPAWN_GATE_SUITE=web_docs_fast judge "$breaks" "" "$wdf_none")" 'regression: check-custom.sh fails on the candidate'

echo "gate: all cases pass"
