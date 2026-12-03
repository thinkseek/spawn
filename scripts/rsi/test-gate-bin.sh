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
# Cache ancestry and inode fixtures sit under /tmp rather than TMPDIR: inside
# check-test-gate.sh, TMPDIR is $HOME/test-gate/tmp, and under unprivileged
# Bubblewrap host-root-owned /home appears as UID 65534 while /tmp is the
# sandbox-owned scratch mount.
cache_work=$(mktemp -d "/tmp/pr450-gate-cache-test.XXXXXX")
trap 'rm -rf -- "$work" "$cache_work"' EXIT INT TERM

# Preserve the caller's environment before the cases mutate these variables.
saved_cargo_target_dir=${CARGO_TARGET_DIR-}
saved_gate_bin=${SPAWN_GATE_BIN-}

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

# ---------------------------------------------------------------------------
# 10. Release-copy verification, safe cache ancestry, non-directory install,
#     and the offline/cold-cache nested gate boundary (Codex R1 P1-1/P1-2).
# ---------------------------------------------------------------------------
release_root=$(cd "$self_dir/../.." && pwd)
release_fetcher=$release_root/scripts/rsi/gate-fetch.sh
release_manifest=$release_root/deploy/gate/pin-manifest.json
release_bin=
release_ready=1
if [ -x "$release_fetcher" ] && [ -f "$release_manifest" ]; then
    if [ -n "$saved_gate_bin" ] && "$release_fetcher" --verify-file spawn-gate "$saved_gate_bin" >/dev/null 2>&1; then
        release_bin=$saved_gate_bin
    else
        release_status=0
        release_bin=$(SPAWN_GATE_BIN= "$release_fetcher" spawn-gate 2>"$work/release-fetch.err") || release_status=$?
        if [ "$release_status" -ne 0 ]; then
            bad "release fixture resolves for security regressions: $(cat "$work/release-fetch.err")"
            release_ready=
        fi
    fi
else
    echo "ok - release security regressions skipped (copied tree has no protected manifest)"
    release_ready=
fi

if [ -n "$release_ready" ]; then
    real_verify_status=0
    "$release_fetcher" --verify-file spawn-gate "$release_bin" >"$work/verify-real.out" 2>"$work/verify-real.err" || real_verify_status=$?
    assert_status "the real release passes --verify-file" 0 "$real_verify_status"
    if [ "$real_verify_status" -ne 0 ]; then
        release_ready=
    fi
fi

if [ -n "$release_ready" ]; then
    copied_release=$work/copied-release
    cp -- "$release_bin" "$copied_release"
    chmod 0755 -- "$copied_release"
    printf 'post-copy-tamper\n' >>"$copied_release"
    tamper_status=0
    "$release_fetcher" --verify-file spawn-gate "$copied_release" >"$work/verify-tamper.out" 2>"$work/verify-tamper.err" || tamper_status=$?
    assert_status "post-copy verification rejects appended/tampered bytes" 1 "$tamper_status"
    if grep -Fq 'pinned size and SHA-256' "$work/verify-tamper.err"; then
        ok "post-copy tamper error names exact release verification"
    else
        bad "post-copy tamper error unexpected: $(cat "$work/verify-tamper.err")"
    fi

    release_pin_status=0
    release_pin_out=$work/release-pin.out
    (
        unset SPAWN_GATE_BIN
        gate_root=$release_root
        gate_pin_binary "$release_bin" "$work/release-pin"
    ) >"$release_pin_out" 2>"$work/release-pin.err" || release_pin_status=$?
    assert_status "gate_pin_binary verifies the private release copy" 0 "$release_pin_status"
    release_pin=$(cat "$release_pin_out" 2>/dev/null || true)
    if [ "$release_pin_status" = 0 ] && cmp -s "$release_bin" "$release_pin"; then
        ok "the verified private pin and fetched release have identical bytes"
    else
        bad "the verified private pin differs: $(cat "$work/release-pin.err")"
    fi

    mkdir -p "$work/install-parent"
    install_dest=$work/install-parent/spawn-gate
    install_status=0
    installed=$(SPAWN_GATE_BIN=$release_bin "$release_fetcher" --install-to spawn-gate "$install_dest" 2>"$work/install.err") || install_status=$?
    assert_status "--install-to atomically stages the verified release" 0 "$install_status"
    if [ "$install_status" = 0 ] && [ "$installed" = "$install_dest" ] && cmp -s "$release_bin" "$install_dest"; then
        ok "the installed destination contains the exact verified release bytes"
    else
        bad "installed destination mismatch: $(cat "$work/install.err")"
    fi

    # A non-T mv would descend into this directory and create the asset name.
    # The helper must instead reject the directory and leave it untouched.
    # Derive the pinned release asset filename from host OS/arch independently of
    # SPAWN_GATE_BIN's basename (check-test-gate.sh stages the pin as spawn-gate).
    case "$(uname -s):$(uname -m)" in
    Linux:x86_64 | Linux:amd64) release_asset=spawn-gate-linux-x86_64 ;;
    Linux:aarch64 | Linux:arm64) release_asset=spawn-gate-linux-aarch64 ;;
    *)
        bad "unsupported host platform for cache fixtures: $(uname -s):$(uname -m)"
        release_asset=spawn-gate-linux-x86_64
        ;;
    esac
    release_bin_name=$(basename "$release_bin")

    install_dir=$work/existing-destination-directory
    mkdir -p "$install_dir"
    directory_status=0
    SPAWN_GATE_BIN=$release_bin "$release_fetcher" --install-to spawn-gate "$install_dir" >"$work/install-dir.out" 2>"$work/install-dir.err" || directory_status=$?
    assert_status "--install-to rejects an existing directory" 1 "$directory_status"
    if [ ! -e "$install_dir/$release_asset" ] && [ ! -e "$install_dir/$release_bin_name" ]; then
        ok "directory rejection never descends into the destination"
    else
        bad "installation descended into an existing directory"
    fi

    install_link=$work/existing-destination-symlink
    ln -s -- "$install_dir" "$install_link"
    link_status=0
    SPAWN_GATE_BIN=$release_bin "$release_fetcher" --install-to spawn-gate "$install_link" >"$work/install-link.out" 2>"$work/install-link.err" || link_status=$?
    assert_status "--install-to rejects a symlink-to-directory" 1 "$link_status"
    if [ ! -e "$install_dir/$release_asset" ] && [ ! -e "$install_dir/$release_bin_name" ] && [ -L "$install_link" ]; then
        ok "symlink rejection preserves the link and never descends into its target"
    else
        bad "symlink-to-directory installation changed the destination target"
    fi

    unsafe_parent=$cache_work/unsafe-cache-parent
    mkdir -p "$unsafe_parent"
    chmod 0777 -- "$unsafe_parent"
    unsafe_status=0
    SPAWN_GATE_BIN= SPAWN_GATE_CACHE=$unsafe_parent/cache \
        "$release_fetcher" spawn-gate >"$work/unsafe-cache.out" 2>"$work/unsafe-cache.err" || unsafe_status=$?
    assert_status "a writable non-sticky cache ancestor fails closed" 1 "$unsafe_status"
    if grep -Fq 'group/other-writable and non-sticky' "$work/unsafe-cache.err"; then
        ok "unsafe cache ancestry is diagnosed before use"
    else
        bad "unsafe cache error unexpected: $(cat "$work/unsafe-cache.err")"
    fi

    real_cache=$cache_work/real-cache-target
    linked_cache=$cache_work/linked-cache-component
    mkdir -p "$real_cache"
    ln -s -- "$real_cache" "$linked_cache"
    cache_link_status=0
    SPAWN_GATE_BIN= SPAWN_GATE_CACHE=$linked_cache \
        "$release_fetcher" spawn-gate >"$work/cache-link.out" 2>"$work/cache-link.err" || cache_link_status=$?
    assert_status "a symlinked cache component fails closed" 1 "$cache_link_status"
    if grep -Fq 'not a real directory' "$work/cache-link.err"; then
        ok "cache symlink rejection names the non-symlink directory rule"
    else
        bad "cache symlink error unexpected: $(cat "$work/cache-link.err")"
    fi

    cache_dir_dest=$cache_work/cache-directory-destination
    mkdir -p "$cache_dir_dest/v0.1.0/$release_asset"
    chmod 0700 "$cache_dir_dest/v0.1.0"
    cache_dir_status=0
    SPAWN_GATE_BIN= SPAWN_GATE_CACHE=$cache_dir_dest \
        "$release_fetcher" spawn-gate >"$work/cache-dir.out" 2>"$work/cache-dir.err" || cache_dir_status=$?
    assert_status "the cache asset destination rejects an existing directory" 1 "$cache_dir_status"
    if grep -Fq 'must not be a directory or symlink' "$work/cache-dir.err"; then
        ok "cache directory destination names the non-directory rule"
    else
        bad "cache directory destination error unexpected: $(cat "$work/cache-dir.err")"
    fi

    cache_link_dest=$cache_work/cache-symlink-destination
    mkdir -p "$cache_link_dest/v0.1.0"
    chmod 0700 "$cache_link_dest/v0.1.0"
    ln -s -- "$install_dir" "$cache_link_dest/v0.1.0/$release_asset"
    cache_symlink_status=0
    SPAWN_GATE_BIN= SPAWN_GATE_CACHE=$cache_link_dest \
        "$release_fetcher" spawn-gate >"$work/cache-symlink.out" 2>"$work/cache-symlink.err" || cache_symlink_status=$?
    assert_status "the cache asset destination rejects a symlink-to-directory" 1 "$cache_symlink_status"
    if grep -Fq 'must not be a directory or symlink' "$work/cache-symlink.err"; then
        ok "cache symlink destination names the non-symlink rule"
    else
        bad "cache symlink destination error unexpected: $(cat "$work/cache-symlink.err")"
    fi

    # The final version directory is a trust boundary, not a sticky ancestor.
    # An existing writable directory must be rejected before any chmod or open.
    for cache_mode in 1777 0777; do
        unsafe_final=$cache_work/unsafe-final-$cache_mode
        mkdir -p "$unsafe_final/v0.1.0"
        chmod "$cache_mode" "$unsafe_final/v0.1.0"
        unsafe_final_status=0
        SPAWN_GATE_BIN= SPAWN_GATE_CACHE=$unsafe_final \
            "$release_fetcher" spawn-gate >"$work/final-$cache_mode.out" 2>"$work/final-$cache_mode.err" || unsafe_final_status=$?
        assert_status "an existing $cache_mode final cache directory fails closed" 1 "$unsafe_final_status"
        if grep -Fq 'must already be mode 0700' "$work/final-$cache_mode.err"; then
            ok "the $cache_mode final cache is rejected before chmod"
        else
            bad "unsafe final cache error unexpected: $(cat "$work/final-$cache_mode.err")"
        fi
    done

    writable_asset_cache=$cache_work/writable-asset-cache
    mkdir -p "$writable_asset_cache/v0.1.0"
    chmod 0700 "$writable_asset_cache/v0.1.0"
    cp -- "$release_bin" "$writable_asset_cache/v0.1.0/$release_asset"
    chmod 0666 "$writable_asset_cache/v0.1.0/$release_asset"
    writable_asset_status=0
    SPAWN_GATE_BIN= SPAWN_GATE_CACHE=$writable_asset_cache \
        "$release_fetcher" spawn-gate >"$work/writable-asset.out" 2>"$work/writable-asset.err" || writable_asset_status=$?
    assert_status "a group/other-writable cached asset fails closed" 1 "$writable_asset_status"
    if grep -Fq 'cached asset is group/other-writable' "$work/writable-asset.err"; then
        ok "cached asset writability is checked before its digest is accepted"
    else
        bad "writable cached asset error unexpected: $(cat "$work/writable-asset.err")"
    fi

    hardlink_asset_cache=$cache_work/hardlink-asset-cache
    mkdir -p "$hardlink_asset_cache/v0.1.0"
    chmod 0700 "$hardlink_asset_cache/v0.1.0"
    cp -- "$release_bin" "$hardlink_asset_cache/v0.1.0/$release_asset"
    chmod 0755 "$hardlink_asset_cache/v0.1.0/$release_asset"
    ln -- "$hardlink_asset_cache/v0.1.0/$release_asset" "$hardlink_asset_cache/v0.1.0/second-link"
    hardlink_asset_status=0
    SPAWN_GATE_BIN= SPAWN_GATE_CACHE=$hardlink_asset_cache \
        "$release_fetcher" spawn-gate >"$work/hardlink-asset.out" 2>"$work/hardlink-asset.err" || hardlink_asset_status=$?
    assert_status "a multiply-hardlinked cached asset fails closed" 1 "$hardlink_asset_status"
    if grep -Fq 'exactly one hard link' "$work/hardlink-asset.err"; then
        ok "cached asset hardlink count is checked before its digest is accepted"
    else
        bad "hardlinked cached asset error unexpected: $(cat "$work/hardlink-asset.err")"
    fi

    if [ -z "${SPAWN_GATE_BIN_TEST_NESTED-}" ]; then
    # Minimal copy of the real scenario: its nested test-gate is a small probe,
    # not the 17-minute suite. The outer bwrap removes network access, the cache
    # path does not exist, and the host release is rebound read-only. Success
    # therefore proves the scenario uses only the host-verified binary.
    offline=$work/offline-nested-gate
    mkdir -p "$offline/tree/scripts/rsi" "$offline/tree/rsi/scenarios" \
        "$offline/tree/deploy/gate" "$offline/home" "$offline/tmp"
    cp -- "$release_fetcher" "$offline/tree/scripts/rsi/"
    cp -- "$release_root/rsi/scenarios/check-test-gate.sh" "$offline/tree/rsi/scenarios/"
    cp -- "$release_manifest" "$offline/tree/deploy/gate/"
    cat >"$offline/tree/scripts/rsi/test-gate.sh" <<'OFFLINE_PROBE_EOF'
#!/bin/sh
set -eu
[ -n "${SPAWN_GATE_TEST_MARKER:-}" ] || exit 80
[ ! -e "$SPAWN_GATE_CACHE" ] || {
    echo "offline probe: cold cache was created inside the sandbox" >&2
    exit 81
}
cmp -s -- "$SPAWN_GATE_BIN" "$SPAWN_GATE_HOST_BIN" || {
    echo "offline probe: nested gate bytes differ from the host pin" >&2
    exit 82
}
printf 'offline-ok\n' >"$SPAWN_GATE_TEST_MARKER"
OFFLINE_PROBE_EOF
    offline_status=0
    HOME=$offline/home SPAWN_GATE_BIN=$release_bin \
        SPAWN_GATE_CACHE=$offline/cold-cache \
        SPAWN_GATE_TEST_TMPDIR=$offline/tmp \
        SPAWN_GATE_TEST_MARKER=$offline/success \
        SPAWN_GATE_HOST_BIN=$release_bin \
        bwrap --dev-bind / / --ro-bind "$release_bin" "$release_bin" \
        --unshare-net --die-with-parent --chdir "$offline/tree" \
        sh rsi/scenarios/check-test-gate.sh >"$work/offline.out" 2>"$work/offline.err" || offline_status=$?
    assert_status "check-test-gate succeeds offline with a cold cache and host pin" 0 "$offline_status"
    if [ "$(cat "$offline/success" 2>/dev/null || true)" = offline-ok ] && [ ! -e "$offline/cold-cache" ]; then
        ok "the offline nested probe ran exact host bytes without creating a cache"
    else
        bad "offline nested probe did not complete cleanly: $(cat "$work/offline.err")"
    fi

    mk_exec "$offline/tampered-gate" "not the pinned release"
    offline_tamper_status=0
    (
        cd "$offline/tree"
        HOME=$offline/home SPAWN_GATE_BIN=$offline/tampered-gate \
            SPAWN_GATE_CACHE=$offline/tamper-cold-cache \
            SPAWN_GATE_TEST_TMPDIR=$offline/tmp \
            SPAWN_GATE_TEST_MARKER=$offline/tampered-success \
            sh rsi/scenarios/check-test-gate.sh
    ) >"$work/offline-tamper.out" 2>"$work/offline-tamper.err" || offline_tamper_status=$?
    if [ "$offline_tamper_status" -ne 0 ] && [ ! -e "$offline/tampered-success" ]; then
        ok "check-test-gate rejects a tampered host binary before the nested suite"
    else
        bad "check-test-gate accepted a tampered host binary"
    fi

    offline_missing_status=0
    (
        cd "$offline/tree"
        HOME=$offline/home SPAWN_GATE_BIN=$offline/missing-gate \
            SPAWN_GATE_CACHE=$offline/missing-cold-cache \
            SPAWN_GATE_TEST_TMPDIR=$offline/tmp \
            SPAWN_GATE_TEST_MARKER=$offline/missing-success \
            sh rsi/scenarios/check-test-gate.sh
    ) >"$work/offline-missing.out" 2>"$work/offline-missing.err" || offline_missing_status=$?
    if [ "$offline_missing_status" -ne 0 ] && [ ! -e "$offline/missing-success" ]; then
        ok "check-test-gate rejects a missing host binary before the nested suite"
    else
        bad "check-test-gate accepted a missing host binary"
    fi

    # Reproduce the old 759ee60a4 controller boundary: no SPAWN_GATE_BIN after
    # clearenv, an empty HOME and /tmp, no network, and selected non-HOME PATH
    # directories rebound read-only after the masks. Instrumentation variables
    # only let the tiny probe report which case ran; they provide no gate bytes.
    old_rollout=$work/old-controller-rollout
    old_stale=$old_rollout/stale-bin
    old_trusted=$old_rollout/trusted-bin
    old_planted=$offline/tree/planted-bin
    mkdir -p "$old_stale" "$old_trusted" "$old_planted" "$old_rollout/empty-tmp"
    mk_exec "$old_stale/spawn-gate" "stale non-release gate"
    cp -- "$release_bin" "$old_trusted/spawn-gate"
    chmod 0755 "$old_trusted/spawn-gate"
    cp -- "$release_bin" "$old_planted/spawn-gate"
    chmod 0755 "$old_planted/spawn-gate"
    run_old_rollout() {
        rollout_path=$1
        rollout_marker=$2
        bwrap --ro-bind / / --dev /dev --proc /proc \
            --bind "$old_rollout/empty-tmp" /tmp --tmpfs /run \
            --unshare-net --die-with-parent --tmpfs "$offline/home" \
            --ro-bind "$old_stale" "$old_stale" \
            --ro-bind "$old_trusted" "$old_trusted" \
            --bind "$offline/tree" "$offline/tree" \
            --chdir "$offline/tree" --clearenv \
            --setenv HOME "$offline/home" --setenv PATH "$rollout_path" \
            --setenv TMPDIR /tmp --setenv SPAWN_GATE_SANDBOX 1 \
            --setenv SPAWN_GATE_CACHE /tmp/old-controller-cold-cache \
            --setenv SPAWN_GATE_TEST_MARKER "$rollout_marker" \
            --setenv SPAWN_GATE_HOST_BIN "$old_trusted/spawn-gate" \
            sh rsi/scenarios/check-test-gate.sh
    }
    old_bwrap_dir=$(dirname "$(command -v bwrap)")
    old_path=$old_stale:$old_trusted:$old_bwrap_dir:/usr/bin:/bin
    old_rollout_status=0
    run_old_rollout "$old_path" old-rollout-success >"$work/old-rollout.out" 2>"$work/old-rollout.err" || old_rollout_status=$?
    assert_status "old-controller offline rollout skips a stale PATH gate and finds the verified release" 0 "$old_rollout_status"
    if [ "$(cat "$offline/tree/old-rollout-success" 2>/dev/null || true)" = offline-ok ]; then
        ok "old-controller rollout executes exact staged host bytes offline"
    else
        bad "old-controller rollout probe failed: $(cat "$work/old-rollout.err")"
    fi

    old_tampered_status=0
    run_old_rollout "$old_stale:$old_bwrap_dir:/usr/bin:/bin" old-tampered-success >"$work/old-tampered.out" 2>"$work/old-tampered.err" || old_tampered_status=$?
    if [ "$old_tampered_status" -ne 0 ] && [ ! -e "$offline/tree/old-tampered-success" ] &&
        grep -Fq 'offline old-controller sandbox' "$work/old-tampered.err" &&
        ! grep -Fq 'curl download failed' "$work/old-tampered.err"; then
        ok "old-controller sandbox rejects tampered PATH bytes without a download attempt"
    else
        bad "old-controller tampered PATH case did not fail closed: $(cat "$work/old-tampered.err")"
    fi

    old_planted_status=0
    run_old_rollout "$old_planted:$old_bwrap_dir:/usr/bin:/bin" old-planted-success >"$work/old-planted.out" 2>"$work/old-planted.err" || old_planted_status=$?
    if [ "$old_planted_status" -ne 0 ] && [ ! -e "$offline/tree/old-planted-success" ] &&
        grep -Fq 'offline old-controller sandbox' "$work/old-planted.err" &&
        ! grep -Fq 'curl download failed' "$work/old-planted.err"; then
        ok "old-controller sandbox excludes a candidate-planted exact release without downloading"
    else
        bad "old-controller candidate-planted gate was not rejected: $(cat "$work/old-planted.err")"
    fi

    # Execute the real production sandbox_once, extracted directly from gate.sh
    # rather than reimplementing its argument ordering. The verified host pin is
    # below both HOME and TMPDIR; only the late fixed /tmp bind can survive.
    production_home=$work/production-sandbox-home
    production_tmp=$production_home/test-gate/tmp
    production_pin_dir=$production_tmp/pin
    production_work=$work/production-sandbox-work
    production_tree=$work/production-sandbox-tree
    mkdir -p "$production_pin_dir" "$production_work/base-cache" \
        "$production_tree/scripts/rsi" "$production_tree/rsi/scenarios" \
        "$production_tree/deploy/gate"
    cp -- "$release_bin" "$production_pin_dir/spawn-gate"
    chmod 0500 "$production_pin_dir/spawn-gate"
    cp -- "$release_fetcher" "$production_tree/scripts/rsi/"
    cp -- "$release_root/scripts/rsi/gate-bin.sh" "$production_tree/scripts/rsi/"
    cp -- "$release_root/scripts/rsi/test-gate-bin.sh" "$production_tree/scripts/rsi/"
    cp -- "$release_root/rsi/scenarios/check-test-gate.sh" "$production_tree/rsi/scenarios/"
    cp -- "$release_manifest" "$production_tree/deploy/gate/"
    : >"$production_work/gitconfig"
    printf '#!/usr/bin/python3\n' >"$production_work/empty-locations.py"
    cat >"$production_tree/scripts/rsi/test-gate.sh" <<'PRODUCTION_SANDBOX_PROBE_EOF'
#!/bin/sh
set -eu
[ "$SPAWN_GATE_BIN" = "$HOME/test-gate/bin/spawn-gate" ] || {
    echo "production sandbox probe: unexpected nested gate path: $SPAWN_GATE_BIN" >&2
    exit 83
}
[ -f /tmp/spawn-gate-pin/spawn-gate ] && [ -x /tmp/spawn-gate-pin/spawn-gate ] || exit 84
cmp -s -- "$SPAWN_GATE_BIN" /tmp/spawn-gate-pin/spawn-gate || exit 85
"$SPAWN_GATE_BIN" --version >/dev/null || exit 86
# Exercise the full cache-ancestry, inode, and platform-asset fixtures through
# the real offline scenario with SPAWN_GATE_BIN=$HOME/test-gate/bin/spawn-gate
# and TMPDIR=$HOME/test-gate/tmp.
SPAWN_GATE_BIN_TEST_NESTED=1 sh "$(dirname "$0")/test-gate-bin.sh"
printf 'production-sandbox-ok\n' >"$PWD/production-sandbox-success"
PRODUCTION_SANDBOX_PROBE_EOF
    awk '
        /^sandbox_once\(\) \{$/ { copying = 1 }
        copying { print }
        copying && /^\}$/ { exit }
    ' "$release_root/scripts/rsi/gate.sh" >"$old_rollout/sandbox-once.sh"
    production_sandbox_status=0
    (
        HOME=$production_home
        TMPDIR=$production_tmp
        SPAWN_GATE_BIN=$production_pin_dir/spawn-gate
        work=$production_work
        cargo_home=$production_work/cargo-home
        base_cache=$production_work/base-cache
        solved_base=
        SPAWN_GATE_VERDICT=
        hidden_path_dirs=
        home_binds=
        home_links=
        scenarios=$production_tree/rsi/scenarios
        scenario=
        db_socket=
        sandbox_db_socket=
        sandbox_db_url=
        socket_masks=
        SPAWN_GATE_TEST_HOLD=
        sandbox_hold_here=
        LANG=C
        RUSTUP_HOME=
        SUPPLY_PA_DEPS=
        . "$old_rollout/sandbox-once.sh"
        sandbox_once "$production_tree" sh rsi/scenarios/check-test-gate.sh
    ) >"$work/production-sandbox.out" 2>"$work/production-sandbox.err" || production_sandbox_status=$?
    assert_status "production sandbox_once preserves the fixed gate pin with TMPDIR below HOME" 0 "$production_sandbox_status"
    if [ "$(cat "$production_tree/production-sandbox-success" 2>/dev/null || true)" = production-sandbox-ok ]; then
        ok "production sandbox_once runs the offline nested check through /tmp/spawn-gate-pin/spawn-gate"
    else
        bad "production sandbox_once nested probe failed: $(cat "$work/production-sandbox.err")"
    fi
    fi
fi

if [ "$fail_count" -ne 0 ]; then
    echo "test-gate-bin: $fail_count failure(s), $ok_count ok" >&2
    exit 1
fi
echo "test-gate-bin: all $ok_count checks passed"
