#!/bin/sh
# Regression suite for scripts/rsi/gate-bin.sh (Codex R2 finding 4, R3 P1 #4):
#   - gate_bin_strict truth table (symlinks and relative paths rejected);
#   - SPAWN_GATE_BIN validation (symlink / relative / missing fail closed);
#   - an immutable controller's packaged bin/spawn-gate beats
#     CARGO_TARGET_DIR and a symlinked packaged gate fails closed;
#   - a dev checkout with Cargo.toml invokes the executable pinned fetcher
#     (a deterministic fake in these fixtures); a shared target never shadows
#     the fetched binary;
#   - a failed pinned fetch never falls back to a stale target binary;
#   - a manifest checkout with a missing fetcher fails closed with status 3
#     even when a strict valid binary sits in the shared CARGO_TARGET_DIR;
#   - a manifest-less scratch copy scans strict conventional candidates;
#   - gate_binary_sha256 emits a 64-hex digest;
#   - gate_pin_binary snapshots the resolved binary into a private 0500 copy
#     that stays byte-identical after the source is mutated/rebuilt;
#   - when run inside the real checkout, the production resolver resolves
#     and the resolved spawn-gate answers --version.
#
# Self-contained: only POSIX sh, coreutils, and the sourced library. The fake
# fetcher is a scratch executable; no network is needed except the final
# real-tree smoke (which reuses the verified cache when available).
set -eu

self_dir=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=scripts/rsi/gate-bin.sh
. "$self_dir/gate-bin.sh"

work=$(mktemp -d "${TMPDIR:-/tmp}/pr450-gate-bin-test.XXXXXX")
trap 'rm -rf -- "$work"' EXIT INT TERM

# Preserve the caller's environment before the cases mutate CARGO_TARGET_DIR.
saved_cargo_target_dir=${CARGO_TARGET_DIR-}

ok_count=0
fail_count=0
ok() {
    ok_count=$((ok_count + 1))
    printf 'ok - %s\n' "$1"
}
bad() {
    fail_count=$((fail_count + 1))
    printf 'not ok - %s\n' "$1" >&2
}
# assert_status <name> <expected> <actual>
assert_status() {
    if [ "$2" = "$3" ]; then
        ok "$1 (status=$3)"
    else
        bad "$1: expected status $2, got $3"
    fi
}
# mk_exec <path> <content>: regular executable file with the given bytes.
mk_exec() {
    mkdir -p "$(dirname "$1")"
    printf '%s\n' "$2" >"$1"
    chmod 0755 -- "$1"
}
# probe_resolver <gate_root> <stdout-file> <stderr-file>: run gate_rust_bin
# in a subshell so per-case env overrides do not leak into this shell.
probe_resolver() {
    (
        gate_root=$1
        gate_rust_bin
    ) >"$2" 2>"$3"
}
# ---------------------------------------------------------------------------
# 1. gate_bin_strict truth table.
# ---------------------------------------------------------------------------
t1=$work/strict
mk_exec "$t1/regular-exec" "regular executable bytes"
printf 'not executable\n' >"$t1/regular-nonexec"
chmod 0644 -- "$t1/regular-nonexec"
mkdir -p "$t1/regular-dir"
ln -s -- "$t1/regular-exec" "$t1/symlink-to-exec"
ln -s -- "$t1/regular-nonexec" "$t1/symlink-to-nonexec"
ln -s -- "$t1/does-not-exist" "$t1/symlink-to-missing"
ln -s -- "$t1/regular-dir" "$t1/symlink-to-dir"
mk_exec "$t1/relative-target" "relative target"

if gate_bin_strict "$t1/regular-exec"; then
    ok "strict accepts an absolute regular executable"
else
    bad "strict rejected an absolute regular executable"
fi
if gate_bin_strict "$t1/regular-nonexec"; then
    bad "strict accepted a non-executable regular file"
else
    ok "strict rejects a non-executable regular file"
fi
if gate_bin_strict "$t1/regular-dir"; then
    bad "strict accepted a directory"
else
    ok "strict rejects a directory"
fi
if gate_bin_strict "$t1/symlink-to-exec"; then
    bad "strict accepted a symlink to an executable (the -f/-x follow links)"
else
    ok "strict rejects a symlink to an executable"
fi
if gate_bin_strict "$t1/symlink-to-nonexec"; then
    bad "strict accepted a symlink to a non-executable file"
else
    ok "strict rejects a symlink to a non-executable file"
fi
if gate_bin_strict "$t1/symlink-to-missing"; then
    bad "strict accepted a dangling symlink"
else
    ok "strict rejects a dangling symlink"
fi
if gate_bin_strict "$t1/symlink-to-dir"; then
    bad "strict accepted a symlink to a directory"
else
    ok "strict rejects a symlink to a directory"
fi
if gate_bin_strict "relative/path/spawn-gate"; then
    bad "strict accepted a relative path"
else
    ok "strict rejects a relative path"
fi
if gate_bin_strict "$t1/missing-absolute"; then
    bad "strict accepted a missing absolute path"
else
    ok "strict rejects a missing absolute path"
fi

# ---------------------------------------------------------------------------
# 2. SPAWN_GATE_BIN validation through gate_rust_bin.
# ---------------------------------------------------------------------------
unset SPAWN_GATE_BIN CARGO_TARGET_DIR
probe_out=$work/probe2.out
probe_err=$work/probe2.err

# A VAR=value prefix on the probe function is visible inside the function and
# its resolver subshell (a subshell forks the shell's variable context).
status=0
SPAWN_GATE_BIN=$t1/regular-exec probe_resolver "$work/any-root" "$probe_out" "$probe_err" || status=$?
assert_status "SPAWN_GATE_BIN strict regular resolves" 0 "$status"
if [ "$(cat "$probe_out")" = "$t1/regular-exec" ]; then
    ok "SPAWN_GATE_BIN prints the supplied path"
else
    bad "SPAWN_GATE_BIN printed unexpected path: $(cat "$probe_out")"
fi

status=0
SPAWN_GATE_BIN=$t1/symlink-to-exec probe_resolver "$work/any-root" "$probe_out" "$probe_err" || status=$?
assert_status "SPAWN_GATE_BIN symlink fails closed" 1 "$status"
if grep -Fq 'non-symlink' "$probe_err"; then
    ok "symlink injection names the non-symlink rule"
else
    bad "symlink injection error missing 'non-symlink': $(cat "$probe_err")"
fi
if [ -s "$probe_out" ]; then
    bad "symlink injection printed a resolved path: $(cat "$probe_out")"
else
    ok "symlink injection prints no path"
fi

status=0
SPAWN_GATE_BIN=relative/spawn-gate probe_resolver "$work/any-root" "$probe_out" "$probe_err" || status=$?
assert_status "SPAWN_GATE_BIN relative fails" 1 "$status"
if grep -Fq 'must be an absolute path' "$probe_err"; then
    ok "relative injection names the absolute-path rule"
else
    bad "relative injection error missing absolute-path message: $(cat "$probe_err")"
fi

status=0
SPAWN_GATE_BIN=$t1/missing-absolute probe_resolver "$work/any-root" "$probe_out" "$probe_err" || status=$?
assert_status "SPAWN_GATE_BIN missing fails" 1 "$status"
if grep -Fq 'non-symlink' "$probe_err"; then
    ok "missing injection uses the strict-file message"
else
    bad "missing injection error unexpected: $(cat "$probe_err")"
fi

# ---------------------------------------------------------------------------
# 3. Immutable controller precedence over CARGO_TARGET_DIR.
# ---------------------------------------------------------------------------
ctl=$work/controller
mkdir -p "$ctl/bin"
mk_exec "$ctl/bin/spawn-gate" "CONTROLLER-PACKAGED-GATE-BYTES"
printf '%s\n' "0123456789abcdef0123456789abcdef01234567" >"$ctl/.controller"
chmod 0444 -- "$ctl/.controller"

shared_ctl=$work/controller-shared-target
mkdir -p "$shared_ctl/debug"
mk_exec "$shared_ctl/debug/spawn-gate" "SHARED-TARGET-SHADOW-BYTES"

status=0
SPAWN_GATE_BIN='' CARGO_TARGET_DIR=$shared_ctl probe_resolver "$ctl" "$probe_out" "$probe_err" || status=$?
# An empty SPAWN_GATE_BIN must be treated as unset (the library tests -n).
assert_status "immutable controller resolves its packaged bin" 0 "$status"
if [ "$(cat "$probe_out")" = "$ctl/bin/spawn-gate" ]; then
    ok "immutable controller prefers \$gate_root/bin/spawn-gate over CARGO_TARGET_DIR"
else
    bad "immutable controller resolved $(cat "$probe_out") instead of $ctl/bin/spawn-gate; stderr: $(cat "$probe_err")"
fi
expected_ctl_bytes=$work/expected-ctl-bytes
printf 'CONTROLLER-PACKAGED-GATE-BYTES\n' >"$expected_ctl_bytes"
if cmp -s "$ctl/bin/spawn-gate" "$expected_ctl_bytes"; then
    ok "the resolved controller binary is the packaged bytes"
else
    bad "the resolved controller binary has unexpected bytes"
fi

# A symlinked packaged gate inside an immutable controller is fail-closed:
# the shared target must NOT be consulted.
rm -f -- "$ctl/bin/spawn-gate"
ln -s -- "$shared_ctl/debug/spawn-gate" "$ctl/bin/spawn-gate"
status=0
CARGO_TARGET_DIR=$shared_ctl probe_resolver "$ctl" "$probe_out" "$probe_err" || status=$?
assert_status "immutable controller with symlinked bin fails closed" 1 "$status"
if grep -Fq 'immutable controller' "$probe_err"; then
    ok "symlinked controller bin produces the immutable-controller error"
else
    bad "symlinked controller bin error unexpected: $(cat "$probe_err")"
fi
if [ -s "$probe_out" ]; then
    bad "symlinked controller bin printed a path: $(cat "$probe_out")"
else
    ok "symlinked controller bin prints no fallback path"
fi
if grep -Fq "$shared_ctl" "$probe_out" "$probe_err"; then
    bad "the shared CARGO_TARGET_DIR path leaked into the resolution result"
else
    ok "CARGO_TARGET_DIR never shadows the immutable controller"
fi

# A symlinked .controller marker is not the immutable contract; the strict
# checkout-local bin (recreated regular) is still accepted.
rm -f -- "$ctl/.controller" "$ctl/bin/spawn-gate"
mk_exec "$ctl/bin/spawn-gate" "CONTROLLER-PACKAGED-GATE-BYTES"
marker_target=$work/controller-marker-target
printf '%s\n' "0123456789abcdef0123456789abcdef01234567" >"$marker_target"
ln -s -- "$marker_target" "$ctl/.controller"
status=0
CARGO_TARGET_DIR=$shared_ctl probe_resolver "$ctl" "$probe_out" "$probe_err" || status=$?
assert_status "symlinked marker falls through to strict local bin" 0 "$status"
if [ "$(cat "$probe_out")" = "$ctl/bin/spawn-gate" ]; then
    ok "a non-immutable tree still trusts a strict local bin/spawn-gate"
else
    bad "symlinked-marker tree resolved $(cat "$probe_out"); stderr: $(cat "$probe_err")"
fi

# ---------------------------------------------------------------------------
# 4. Dev checkout: the pinned fetcher beats a planted shared target binary.
# ---------------------------------------------------------------------------
dev=$work/dev-root
mkdir -p "$dev/scripts/rsi" "$dev/fetched"
printf '[workspace]\nmembers = []\n' >"$dev/Cargo.toml"
shared_dev=$work/dev-shared-target
mkdir -p "$shared_dev/debug"
mk_exec "$shared_dev/debug/spawn-gate" "STALE-SHARED-TARGET-BYTES"
fetched_dev=$dev/fetched/spawn-gate
mk_exec "$fetched_dev" "VERIFIED-PINNED-RELEASE-BYTES"

fake_fetcher=$dev/scripts/rsi/gate-fetch.sh
cat >"$fake_fetcher" <<'FAKE_FETCH_EOF'
#!/bin/sh
# Test double for the pinned fetcher. It records the selected tool and returns
# only the explicit strict executable provisioned by this test.
printf 'gate-fetch %s\n' "$*" >>"$FAKE_FETCH_LOG"
if [ "${FAKE_FETCH_FAIL:-}" = "1" ]; then
    echo "fake gate-fetch: simulated download or verification failure" >&2
    exit 1
fi
printf '%s\n' "$FAKE_FETCH_BIN"
FAKE_FETCH_EOF
chmod 0755 -- "$fake_fetcher"

export FAKE_FETCH_LOG="$work/fake-fetch.log"
export FAKE_FETCH_BIN="$fetched_dev"
: >"$FAKE_FETCH_LOG"
export CARGO_TARGET_DIR="$shared_dev"
unset SPAWN_GATE_BIN

status=0
probe_resolver "$dev" "$probe_out" "$probe_err" || status=$?
assert_status "dev resolver accepts the pinned fetcher's strict executable" 0 "$status"
resolved_dev=$(cat "$probe_out" 2>/dev/null || true)
if [ "$resolved_dev" = "$fetched_dev" ]; then
    ok "dev resolver returns the verified fetched binary path"
else
    bad "dev resolver returned '$resolved_dev', expected '$fetched_dev'; stderr: $(cat "$probe_err")"
fi
stale_expected=$work/expected-stale-bytes
printf 'STALE-SHARED-TARGET-BYTES\n' >"$stale_expected"
if cmp -s "$shared_dev/debug/spawn-gate" "$stale_expected"; then
    ok "the shared CARGO_TARGET_DIR binary is never touched or selected"
else
    bad "the shared debug binary changed unexpectedly"
fi
if [ "$(cat "$FAKE_FETCH_LOG")" = "gate-fetch spawn-gate" ]; then
    ok "the resolver selected spawn-gate through the pinned fetcher"
else
    bad "fake fetcher did not record the expected invocation: $(cat "$FAKE_FETCH_LOG")"
fi
: >"$FAKE_FETCH_LOG"
status=0
probe_resolver "$dev" "$probe_out" "$probe_err" || status=$?
assert_status "second pinned-fetch resolution still succeeds" 0 "$status"
if [ "$(cat "$probe_out" 2>/dev/null || true)" = "$fetched_dev" ]; then
    ok "pinned resolution is stable across invocations"
else
    bad "second resolution returned '$(cat "$probe_out")' instead of '$fetched_dev'"
fi
if [ -s "$FAKE_FETCH_LOG" ]; then
    ok "each manifest resolution invokes the pinned fetcher"
else
    bad "the second resolution did not invoke the fetcher"
fi

# ---------------------------------------------------------------------------
# 5. Fetch failure with a stale strict candidate present: fail closed.
# ---------------------------------------------------------------------------
printf 'STALE-AGAIN-BYTES\n' >"$shared_dev/debug/spawn-gate"
chmod 0755 -- "$shared_dev/debug/spawn-gate"
export FAKE_FETCH_FAIL=1
: >"$FAKE_FETCH_LOG"
status=0
probe_resolver "$dev" "$probe_out" "$probe_err" || status=$?
assert_status "failed pinned fetch fails closed" 1 "$status"
if [ ! -s "$probe_out" ]; then
    ok "failed fetch prints no resolved path"
else
    bad "failed fetch printed a path: $(cat "$probe_out")"
fi
if grep -Fq 'pinned spawn-gate fetch failed' "$probe_err"; then
    ok "failed fetch reports the pinned-resolution failure"
else
    bad "failed-fetch error unexpected: $(cat "$probe_err")"
fi
if [ -x "$shared_dev/debug/spawn-gate" ]; then
    ok "the stale candidate remains on disk but is not trusted"
else
    bad "test setup lost the stale candidate"
fi
unset FAKE_FETCH_FAIL
if [ -n "$saved_cargo_target_dir" ]; then
    export CARGO_TARGET_DIR="$saved_cargo_target_dir"
else
    unset CARGO_TARGET_DIR
fi

# ---------------------------------------------------------------------------
# 5b. Manifest checkout with a missing fetcher: fail closed with status 3 even
#     when a strict valid spawn-gate sits in the shared CARGO_TARGET_DIR.
# ---------------------------------------------------------------------------
mv -- "$fake_fetcher" "$work/saved-gate-fetch.sh"
status=0
CARGO_TARGET_DIR="$shared_dev" SPAWN_GATE_BIN='' \
    probe_resolver "$dev" "$probe_out" "$probe_err" || status=$?
assert_status "manifest checkout without its fetcher fails closed with status 3" 3 "$status"
if grep -Fq 'pinned fetcher' "$probe_err"; then
    ok "missing-fetcher error names the mandatory pinned fetcher"
else
    bad "missing-fetcher error unexpected: $(cat "$probe_err")"
fi
if [ -s "$probe_out" ]; then
    bad "missing-fetcher resolution printed a path: $(cat "$probe_out")"
else
    ok "missing-fetcher resolution prints no resolved path"
fi
if grep -Fq "$shared_dev/debug/spawn-gate" "$probe_out"; then
    bad "the planted shared-target binary was returned despite the missing fetcher"
else
    ok "the planted shared CARGO_TARGET_DIR binary is never returned for a manifest root"
fi

# ---------------------------------------------------------------------------
# 6. Manifest-less scratch copy: strict candidate scan.
# ---------------------------------------------------------------------------
scratch=$work/scratch-root
mkdir -p "$scratch"
scan_target=$work/scan-target
mkdir -p "$scan_target/release" "$scan_target/debug"
mk_exec "$scan_target/release/spawn-gate" "RELEASE-CANDIDATE-BYTES"
mk_exec "$scan_target/debug/spawn-gate" "DEBUG-CANDIDATE-BYTES"

status=0
CARGO_TARGET_DIR=$scan_target probe_resolver "$scratch" "$probe_out" "$probe_err" || status=$?
assert_status "manifest-less root scans CARGO_TARGET_DIR candidates" 0 "$status"
if [ "$(cat "$probe_out")" = "$scan_target/release/spawn-gate" ]; then
    ok "candidate scan prefers the strict release output"
else
    bad "scan resolved $(cat "$probe_out"); stderr: $(cat "$probe_err")"
fi

mkdir -p "$scratch/target/debug"
mk_exec "$scratch/target/debug/spawn-gate" "LOCAL-TARGET-CANDIDATE-BYTES"
# Empty prefix forces gate_target_dir's default ($gate_root/target) even when
# the caller exported a real CARGO_TARGET_DIR; the main shell's value is kept
# for the real-tree smoke in case 8.
status=0
CARGO_TARGET_DIR='' probe_resolver "$scratch" "$probe_out" "$probe_err" || status=$?
assert_status "manifest-less root scans gate_root/target" 0 "$status"
if [ "$(cat "$probe_out")" = "$scratch/target/debug/spawn-gate" ]; then
    ok "candidate scan falls back to \$gate_root/target/debug"
else
    bad "local scan resolved $(cat "$probe_out"); stderr: $(cat "$probe_err")"
fi

# A relative CARGO_TARGET_DIR is rejected rather than resolved against cwd.
status=0
CARGO_TARGET_DIR=relative/target probe_resolver "$scratch" "$probe_out" "$probe_err" || status=$?
assert_status "relative CARGO_TARGET_DIR fails" 1 "$status"
if grep -Fq 'CARGO_TARGET_DIR must be an absolute path' "$probe_err"; then
    ok "relative CARGO_TARGET_DIR names the absolute-path rule"
else
    bad "relative CARGO_TARGET_DIR error unexpected: $(cat "$probe_err")"
fi

# ---------------------------------------------------------------------------
# 7. gate_binary_sha256 shape.
# ---------------------------------------------------------------------------
sha_path=$t1/regular-exec
sha_actual=$(gate_binary_sha256 "$sha_path")
sha_expected=$(sha256sum -- "$sha_path" | awk '{ print $1 }')
case "$sha_actual" in
[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]*)
    if [ "${#sha_actual}" = 64 ] && [ "$sha_actual" = "$sha_expected" ]; then
        ok "gate_binary_sha256 returns the file's 64-hex SHA-256"
    else
        bad "gate_binary_sha256 mismatch: '$sha_actual' vs '$sha_expected'"
    fi
    ;;
*) bad "gate_binary_sha256 returned non-hex/short digest: '$sha_actual'" ;;
esac

# ---------------------------------------------------------------------------
# 8. Real checkout smoke (skipped in the copied check-test-gate tree, where
#    only scripts/ and rsi/scenarios/ are copied and there is no Cargo.toml).
# ---------------------------------------------------------------------------
real_root=$(cd "$self_dir/../.." && pwd)
if [ -f "$real_root/Cargo.toml" ]; then
    real_out=$work/real-resolve.out
    real_err=$work/real-resolve.err
    status=0
    (
        unset SPAWN_GATE_BIN
        gate_root=$real_root
        gate_rust_bin
    ) >"$real_out" 2>"$real_err" || status=$?
    assert_status "real checkout gate_rust_bin resolves" 0 "$status"
    real_bin=$(cat "$real_out" 2>/dev/null || true)
    if [ "$status" = 0 ] && gate_bin_strict "$real_bin"; then
        ok "real resolver returns a strict regular non-symlink executable: $real_bin"
        version_out=$work/real-version.out
        if "$real_bin" --version >"$version_out" 2>&1; then
            ok "resolved spawn-gate --version exits 0: $(head -n 1 "$version_out")"
        else
            bad "resolved spawn-gate --version failed: $(cat "$version_out")"
        fi
    else
        bad "real checkout resolver failed: $(cat "$real_err")"
    fi
else
    echo "ok - real-tree smoke skipped (no Cargo.toml at $real_root; copied suite topology)"
fi

# ---------------------------------------------------------------------------
# 9. gate_pin_binary: invocation-private 0500 snapshot whose bytes survive a
#    later mutation/rebuild of the source output (Codex R3 P1 #4 regression b).
# ---------------------------------------------------------------------------
pin_src=$work/pin-source/spawn-gate
mk_exec "$pin_src" "PIN-SOURCE-ORIGINAL-BYTES"
pin_orig_expected=$work/pin-orig.expected
printf 'PIN-SOURCE-ORIGINAL-BYTES\n' >"$pin_orig_expected"
pin_dir=$work/pin-dir
pin_path=$(gate_pin_binary "$pin_src" "$pin_dir") || pin_path=""
if [ "$pin_path" = "$pin_dir/spawn-gate" ]; then
    ok "gate_pin_binary prints <pin-dir>/spawn-gate"
else
    bad "gate_pin_binary returned unexpected path: '$pin_path'"
fi
if [ -n "$pin_path" ] && gate_bin_strict "$pin_path"; then
    ok "the pinned copy is an absolute regular non-symlink executable"
else
    bad "the pinned copy fails the strict executable predicate"
fi
pin_mode=$(stat -c '%a' -- "$pin_path" 2>/dev/null || true)
if [ "$pin_mode" = "500" ]; then
    ok "the pinned file is mode 0500 (read-only for the owner)"
else
    bad "pinned file mode expected 500, got '${pin_mode:-unknown}'"
fi
pin_dir_mode=$(stat -c '%a' -- "$pin_dir" 2>/dev/null || true)
if [ "$pin_dir_mode" = "700" ]; then
    ok "the pin directory is mode 0700 (invocation-private)"
else
    bad "pin directory mode expected 700, got '${pin_dir_mode:-unknown}'"
fi
if cmp -s "$pin_path" "$pin_orig_expected"; then
    ok "the pinned bytes are an exact snapshot of the resolved binary"
else
    bad "the pinned bytes differ from the source snapshot"
fi
# Simulate the fetched source being overwritten after pinning. The private
# invocation snapshot must remain byte-identical.
printf 'PIN-SOURCE-MUTATED-AFTER-PIN-BYTES\n' >"$pin_src"
chmod 0755 -- "$pin_src"
pin_mut_expected=$work/pin-mut.expected
printf 'PIN-SOURCE-MUTATED-AFTER-PIN-BYTES\n' >"$pin_mut_expected"
if cmp -s "$pin_path" "$pin_orig_expected"; then
    ok "mutating the source after pinning leaves the private copy unchanged"
else
    bad "the pinned copy changed after the source was mutated"
fi
if grep -Fq 'PIN-SOURCE-MUTATED' "$pin_path" 2>/dev/null; then
    bad "the pinned copy contains the mutated source bytes"
else
    ok "the stages/hash would keep using the original pinned bytes"
fi
# Re-pinning the same directory replaces the read-only 0500 destination.
pin_path2=$(gate_pin_binary "$pin_src" "$pin_dir") || pin_path2=""
if [ "$pin_path2" = "$pin_dir/spawn-gate" ] && cmp -s "$pin_path2" "$pin_mut_expected"; then
    ok "a re-pin refreshes the snapshot over the existing 0500 file"
else
    bad "re-pin failed or did not refresh bytes: '$pin_path2'"
fi
# A non-strict source is rejected rather than pinned.
pin_bad_status=0
gate_pin_binary "$t1/regular-nonexec" "$work/pin-bad-dir" >/dev/null 2>&1 || pin_bad_status=$?
if [ "$pin_bad_status" -ne 0 ] && [ ! -e "$work/pin-bad-dir/spawn-gate" ]; then
    ok "gate_pin_binary rejects a non-executable source"
else
    bad "gate_pin_binary accepted a non-strict source (status=$pin_bad_status)"
fi

if [ "$fail_count" -ne 0 ]; then
    echo "test-gate-bin: $fail_count failure(s), $ok_count ok" >&2
    exit 1
fi
echo "test-gate-bin: all $ok_count checks passed"
