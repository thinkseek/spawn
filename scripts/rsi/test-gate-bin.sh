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
#     and the resolved spawn-gate answers --version;
#   - section 11 pins the multi-arch slot contract: gate_host_platform's
#     closed Linux mapping (real kernel plus a fake uname PATH wrapper),
#     gate_packaged_resolve's host-arch-slot-first truth table for both
#     pinned arches (preferred slot wins; absent platform -> legacy; a
#     present-but-invalid slot fails closed with no legacy/other-arch
#     fallback in immutable and unpacked trees), gate-fetch's closed
#     --platform set, cross-arch pin mismatch, and explicit --platform
#     ignoring the host SPAWN_GATE_BIN override via a seeded cache, and a
#     real bwrap regression with a tmpfs-masked HOME and no network proving
#     SPAWN_GATE_BIN is forwarded and executed (positive) and that the
#     resolver fails closed with the pinned-fetch diagnostic (negative).
#   - section 12 is the Codex CR round-1 regression block: a mocked unsupported
#     platform (Linux/armv7l) drives the FULL resolver in a fresh dash child
#     (P2 #6 unset-global abort before legacy fallback), the named-slot
#     evidence gate refuses a target/ scan for markerless multi-arch trees
#     (P1 #1), and gate_pin_binary enforces the exact-platform manifest pin
#     for named sources including missing-manifest/fetcher and tamper cases.
#     Section 11's platform-cache seed selects the native platform and the
#     negative bwrap binds its masked fixtures back after masking /tmp
#     (P1 #5a/P1 #5b, so the suite also passes on aarch64 and with TMPDIR=/tmp).
#   - section 13 is the round-2 review regression block for P1 #2 (the
#     legacy fallback skipped pin verification inside a packaged multi-arch
#     tree): every gate_root call rejects a symlink/non-regular pin manifest
#     unconditionally; a legacy bin/spawn-gate source in a tree carrying ANY
#     named per-arch slot requires the regular manifest and executable
#     fetcher and is verified with the host-default pin (no --platform);
#     the zero-named-slot + absent-manifest scratch carve-out still pins and
#     returns the private copy byte-identical. A logging stub fetcher records
#     its argv so the no---platform invocation is asserted directly.
#   - section 14 is the issue #534 comment-1 regression block: the
#     symlink/non-regular pin-manifest guard in gate_pin_binary must run
#     OUTSIDE the `SPAWN_GATE_BIN`-unset branch, so a rooted call with an
#     explicit override still rejects a symlink or directory manifest in
#     both override states (unset and set), while a regular manifest with
#     SPAWN_GATE_BIN set keeps the override's digest-exemption (no fetcher
#     verification).
#
# Self-contained: only POSIX sh, coreutils, and the sourced library. The fake
# fetcher is a scratch executable; no network is needed except the final
# real-tree smoke (which reuses the verified cache when available) and the
# section 11 negative bwrap case, where network isolation makes the pinned
# fetch fail immediately and the suite asserts the fail-closed diagnostic.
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
    mkdir -p "$cache_dir_dest/v0.1.1/$release_asset"
    chmod 0700 "$cache_dir_dest/v0.1.1"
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
    mkdir -p "$cache_link_dest/v0.1.1"
    chmod 0700 "$cache_link_dest/v0.1.1"
    ln -s -- "$install_dir" "$cache_link_dest/v0.1.1/$release_asset"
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
        mkdir -p "$unsafe_final/v0.1.1"
        chmod "$cache_mode" "$unsafe_final/v0.1.1"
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
    mkdir -p "$writable_asset_cache/v0.1.1"
    chmod 0700 "$writable_asset_cache/v0.1.1"
    cp -- "$release_bin" "$writable_asset_cache/v0.1.1/$release_asset"
    chmod 0666 "$writable_asset_cache/v0.1.1/$release_asset"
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
    mkdir -p "$hardlink_asset_cache/v0.1.1"
    chmod 0700 "$hardlink_asset_cache/v0.1.1"
    cp -- "$release_bin" "$hardlink_asset_cache/v0.1.1/$release_asset"
    chmod 0755 "$hardlink_asset_cache/v0.1.1/$release_asset"
    ln -- "$hardlink_asset_cache/v0.1.1/$release_asset" "$hardlink_asset_cache/v0.1.1/second-link"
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

# ---------------------------------------------------------------------------
# 11. Multi-arch gate slots (fix/multiarch-gate-and-nested-bin).
#     The controller pack and the remote node tree carry three slots:
#     bin/spawn-gate (legacy host-native), bin/spawn-gate-linux-x86_64 and
#     bin/spawn-gate-linux-aarch64. The resolver must select the kernel's
#     arch slot first, fall back to the legacy slot only when the platform
#     slot was never installed, and fail closed when the preferred slot
#     exists but is not a strict regular executable. gate-fetch's explicit
#     --platform must select that arch's pin and ignore the host override.
# ---------------------------------------------------------------------------

# 11.1 gate_host_platform: the closed Linux x86_64/aarch64 mapping. The real
#      kernel is checked first; a fake `uname` directory on PATH exercises
#      every accepted and rejected OS/arch pair without touching the host.
b11_real_os=$(uname -s)
b11_real_arch=$(uname -m)
b11_hp=
case "$b11_real_os:$b11_real_arch" in
Linux:x86_64 | Linux:aarch64 | Linux:arm64)
    b11_hp=$(gate_host_platform)
    if [ "$b11_hp" = linux-x86_64 ] || [ "$b11_hp" = linux-aarch64 ]; then
        ok "gate_host_platform maps the real kernel ($b11_real_os/$b11_real_arch) to $b11_hp"
    else
        bad "gate_host_platform returned unexpected '$b11_hp' on $b11_real_os/$b11_real_arch"
    fi
    ;;
*)
    b11_real_hp_status=0
    gate_host_platform >"$work/b11-real-hp.out" 2>"$work/b11-real-hp.err" ||
        b11_real_hp_status=$?
    assert_status "gate_host_platform rejects an unsupported real host" 1 "$b11_real_hp_status"
    ;;
esac

# b11_hp_fake <label> <os> <arch> <want-rc> <want-stdout> <want-stderr-grep>
b11_hp_fake() {
    b11_label=$1
    b11_fake_os=$2
    b11_fake_arch=$3
    b11_want_rc=$4
    b11_want_out=$5
    b11_want_err=$6
    b11_fake_bin=$work/b11-uname-$b11_label
    mkdir -p -- "$b11_fake_bin"
    cat >"$b11_fake_bin/uname" <<'B11_UNAME_EOF'
#!/bin/sh
# Test double for uname: answers the controlled OS/arch pair from the env.
case "$1" in
-s) printf '%s\n' "$B11_FAKE_OS" ;;
-m) printf '%s\n' "$B11_FAKE_ARCH" ;;
*) printf '%s\n' "$B11_FAKE_ARCH" ;;
esac
B11_UNAME_EOF
    chmod 0755 -- "$b11_fake_bin/uname"
    b11_fake_rc=0
    # The wrapper is an external process, so the controlled pair must be
    # exported into the command-substitution subshell rather than passed as
    # temporary assignments on the gate_host_platform function call.
    b11_fake_out=$(
        export PATH="$b11_fake_bin:$PATH"
        export B11_FAKE_OS="$b11_fake_os"
        export B11_FAKE_ARCH="$b11_fake_arch"
        gate_host_platform 2>"$work/b11-hp-$b11_label.err"
    ) || b11_fake_rc=$?
    assert_status "gate_host_platform fake $b11_label status" "$b11_want_rc" "$b11_fake_rc"
    if [ "$b11_want_rc" = 0 ]; then
        if [ "$b11_fake_out" = "$b11_want_out" ]; then
            ok "gate_host_platform fake $b11_label prints $b11_want_out"
        else
            bad "gate_host_platform fake $b11_label printed '$b11_fake_out', want '$b11_want_out'"
        fi
    elif grep -Fq "$b11_want_err" "$work/b11-hp-$b11_label.err"; then
        ok "gate_host_platform fake $b11_label diagnostic names the closed-set rejection"
    else
        bad "gate_host_platform fake $b11_label missing '$b11_want_err': $(cat "$work/b11-hp-$b11_label.err")"
    fi
}
b11_hp_fake x86_64 Linux x86_64 0 linux-x86_64 ''
b11_hp_fake aarch64 Linux aarch64 0 linux-aarch64 ''
b11_hp_fake arm64 Linux arm64 0 linux-aarch64 ''
b11_hp_fake darwin Darwin x86_64 1 '' 'unsupported operating system: Darwin'
b11_hp_fake riscv64 Linux riscv64 1 '' 'unsupported Linux architecture: riscv64'

# 11.2 gate_packaged_resolve truth table. The helper is the strict predicate
#     core shared by the immutable and unpacked controller paths.
b11_slots=$work/b11-slots
mkdir -p -- "$b11_slots"
mk_exec "$b11_slots/full/bin/spawn-gate" 'legacy-host-native-marker'
mk_exec "$b11_slots/full/bin/spawn-gate-linux-x86_64" 'x86-slot-marker'
mk_exec "$b11_slots/full/bin/spawn-gate-linux-aarch64" 'arm-slot-marker'
mk_exec "$b11_slots/legacy-only/bin/spawn-gate" 'legacy-only-marker'
mk_exec "$b11_slots/arm-only/bin/spawn-gate-linux-aarch64" 'arm-only-marker'
mk_exec "$b11_slots/bad-symlink/bin/spawn-gate" 'legacy-strict-marker'
ln -s -- "$b11_slots/bad-symlink/bin/spawn-gate" \
    "$b11_slots/bad-symlink/bin/spawn-gate-linux-x86_64"
mk_exec "$b11_slots/bad-mode/bin/spawn-gate" 'legacy-strict-marker'
printf 'not an executable platform slot\n' >"$b11_slots/bad-mode/bin/spawn-gate-linux-x86_64"
chmod 0644 -- "$b11_slots/bad-mode/bin/spawn-gate-linux-x86_64"
mk_exec "$b11_slots/mixed-bad-arm/bin/spawn-gate" 'legacy-strict-marker'
mk_exec "$b11_slots/mixed-bad-arm/bin/spawn-gate-linux-x86_64" 'x86-strict-marker'
ln -s -- /etc/hosts "$b11_slots/mixed-bad-arm/bin/spawn-gate-linux-aarch64"
mkdir -p -- "$b11_slots/empty/bin"
mkdir -p -- "$b11_slots/legacy-symlink/bin"
ln -s -- "$b11_slots/legacy-symlink/bin/spawn-gate-target" \
    "$b11_slots/legacy-symlink/bin/spawn-gate"
mk_exec "$b11_slots/legacy-symlink/bin/spawn-gate-target" 'legacy-target-marker'

# b11_resolve_expect <label> <tree> <platform> <want-rel|-> <want-bad-rel|->
b11_resolve_expect() {
    b11_label=$1
    b11_tree=$2
    b11_platform=$3
    b11_want_rel=$4
    b11_want_bad=$5
    gate_packaged_path=
    gate_packaged_slot_bad=
    b11_resolve_rc=0
    gate_packaged_resolve "$b11_tree" "$b11_platform" || b11_resolve_rc=$?
    if [ "$b11_want_rel" != - ]; then
        assert_status "$b11_label returns a trusted slot" 0 "$b11_resolve_rc"
        b11_want_path=$b11_tree/$b11_want_rel
        if [ "$gate_packaged_path" = "$b11_want_path" ]; then
            ok "$b11_label selects $b11_want_rel"
        else
            bad "$b11_label selected '$gate_packaged_path', want '$b11_want_path'"
        fi
        if [ -z "$gate_packaged_slot_bad" ]; then
            ok "$b11_label does not mark any slot bad"
        else
            bad "$b11_label unexpectedly marked slot bad: $gate_packaged_slot_bad"
        fi
        # Byte identity for the full three-slot tree; the other trees' marker
        # wording is checked through the gate_rust_bin wiring cases below.
        case "$b11_tree" in
        *"/full")
            b11_want_bytes=x86-slot-marker
            case "$b11_want_rel" in
            *aarch64) b11_want_bytes=arm-slot-marker ;;
            */spawn-gate) b11_want_bytes=legacy-host-native-marker ;;
            esac
            if [ "$(cat "$gate_packaged_path" 2>/dev/null || true)" = "$b11_want_bytes" ]; then
                ok "$b11_label resolves the exact fixture bytes"
            else
                bad "$b11_label full-tree bytes mismatch: $(cat "$gate_packaged_path" 2>/dev/null)"
            fi
            ;;
        esac
    else
        assert_status "$b11_label fails closed" 1 "$b11_resolve_rc"
        if [ -z "$gate_packaged_path" ]; then
            ok "$b11_label prints no trusted path"
        else
            bad "$b11_label printed a path after failure: $gate_packaged_path"
        fi
        if [ "$b11_want_bad" = - ]; then
            if [ -z "$gate_packaged_slot_bad" ]; then
                ok "$b11_label leaves the bad-slot marker empty (platform slot absent)"
            else
                bad "$b11_label unexpected bad slot: $gate_packaged_slot_bad"
            fi
        elif [ "$gate_packaged_slot_bad" = "$b11_tree/$b11_want_bad" ]; then
            ok "$b11_label records the present-but-invalid slot $b11_want_bad"
        else
            bad "$b11_label slot_bad='$gate_packaged_slot_bad', want '$b11_tree/$b11_want_bad'"
        fi
    fi
}
b11_resolve_expect full-x86 "$b11_slots/full" linux-x86_64 \
    bin/spawn-gate-linux-x86_64 -
b11_resolve_expect full-arm "$b11_slots/full" linux-aarch64 \
    bin/spawn-gate-linux-aarch64 -
b11_resolve_expect legacy-only-falls-back "$b11_slots/legacy-only" linux-x86_64 \
    bin/spawn-gate -
b11_resolve_expect arm-only-selects-arm "$b11_slots/arm-only" linux-aarch64 \
    bin/spawn-gate-linux-aarch64 -
b11_resolve_expect arm-only-on-x86-request-fails "$b11_slots/arm-only" linux-x86_64 \
    - -
b11_resolve_expect symlink-platform-slot-fails "$b11_slots/bad-symlink" linux-x86_64 \
    - bin/spawn-gate-linux-x86_64
b11_resolve_expect nonexec-platform-slot-fails "$b11_slots/bad-mode" linux-x86_64 \
    - bin/spawn-gate-linux-x86_64
b11_resolve_expect bad-arm-no-other-arch-fallback "$b11_slots/mixed-bad-arm" linux-aarch64 \
    - bin/spawn-gate-linux-aarch64
b11_resolve_expect empty-tree-fails "$b11_slots/empty" linux-x86_64 - -
b11_resolve_expect legacy-symlink-only-fails "$b11_slots/legacy-symlink" linux-x86_64 - -

# 11.3 gate_rust_bin wiring through the two packaged-tree shapes. The probe
#     always unsets SPAWN_GATE_BIN inside its subshell so the inherited
#     environment (including the nested production run's exported pin) cannot
#     short-circuit the packaged resolution under test.
b11_probe_resolver() {
    b11_pr_root=$1
    b11_pr_out=$2
    b11_pr_err=$3
    (
        unset SPAWN_GATE_BIN
        gate_root=$b11_pr_root
        gate_rust_bin
    ) >"$b11_pr_out" 2>"$b11_pr_err"
}
if [ -n "$b11_hp" ]; then
    b11_hp_slot=bin/spawn-gate-$b11_hp
    case "$b11_hp" in
    linux-x86_64) b11_other_hp=linux-aarch64 ;;
    *) b11_other_hp=linux-x86_64 ;;
    esac

    # Immutable controller with a symlinked host-arch slot and a strict
    # legacy slot: the immutable fail-closed diagnostic must name the slot
    # and refuse every fallback.
    b11_imm_bad=$work/b11-imm-bad
    mkdir -p -- "$b11_imm_bad/bin"
    mk_exec "$b11_imm_bad/bin/spawn-gate" 'immutable-legacy-marker'
    ln -s -- "$b11_imm_bad/bin/spawn-gate" "$b11_imm_bad/$b11_hp_slot"
    : >"$b11_imm_bad/.controller"
    b11_status=0
    b11_probe_resolver "$b11_imm_bad" "$work/b11-imm-bad.out" "$work/b11-imm-bad.err" ||
        b11_status=$?
    assert_status "immutable tree with a non-strict host slot fails closed" 1 "$b11_status"
    if grep -Fq 'immutable controller' "$work/b11-imm-bad.err" &&
        grep -Fq 'non-strict host-arch slot' "$work/b11-imm-bad.err" &&
        grep -Fq 'refusing to fall back' "$work/b11-imm-bad.err"; then
        ok "immutable bad-slot diagnostic names the controller, slot and no-fallback rule"
    else
        bad "immutable bad-slot diagnostic unexpected: $(cat "$work/b11-imm-bad.err")"
    fi
    if [ ! -s "$work/b11-imm-bad.out" ]; then
        ok "immutable bad-slot case prints no resolved path"
    else
        bad "immutable bad-slot case printed $(cat "$work/b11-imm-bad.out")"
    fi

    # Unpacked controller pack (no .controller marker) with the same tampered
    # host slot: the non-immutable diagnostic has its own wording and also
    # refuses the legacy/target fallback.
    b11_pack_bad=$work/b11-pack-bad
    mkdir -p -- "$b11_pack_bad/bin"
    mk_exec "$b11_pack_bad/bin/spawn-gate" 'pack-legacy-marker'
    printf 'not executable\n' >"$b11_pack_bad/$b11_hp_slot"
    chmod 0644 -- "$b11_pack_bad/$b11_hp_slot"
    b11_status=0
    b11_probe_resolver "$b11_pack_bad" "$work/b11-pack-bad.out" "$work/b11-pack-bad.err" ||
        b11_status=$?
    assert_status "unpacked pack with a non-strict host slot fails closed" 1 "$b11_status"
    if grep -Fq 'packaged host-arch gate slot' "$work/b11-pack-bad.err" &&
        grep -Fq 'present but not a regular non-symlink executable' "$work/b11-pack-bad.err" &&
        grep -Fq 'refusing to fall back to the legacy slot' "$work/b11-pack-bad.err"; then
        ok "unpacked bad-slot diagnostic names the slot and the legacy fallback refusal"
    else
        bad "unpacked bad-slot diagnostic unexpected: $(cat "$work/b11-pack-bad.err")"
    fi

    # Immutable dual-arch generation: the kernel's slot wins over both the
    # legacy slot and the other architecture's slot.
    b11_imm_ok=$work/b11-imm-ok
    mkdir -p -- "$b11_imm_ok/bin"
    mk_exec "$b11_imm_ok/bin/spawn-gate" 'immutable-legacy-wins-never'
    mk_exec "$b11_imm_ok/$b11_hp_slot" "immutable-host-$b11_hp-marker"
    mk_exec "$b11_imm_ok/bin/spawn-gate-$b11_other_hp" "immutable-other-$b11_other_hp-marker"
    : >"$b11_imm_ok/.controller"
    b11_status=0
    b11_probe_resolver "$b11_imm_ok" "$work/b11-imm-ok.out" "$work/b11-imm-ok.err" ||
        b11_status=$?
    assert_status "immutable dual-arch tree resolves the host slot" 0 "$b11_status"
    b11_resolved=$(cat "$work/b11-imm-ok.out" 2>/dev/null || true)
    if [ "$b11_resolved" = "$b11_imm_ok/$b11_hp_slot" ] &&
        [ "$(cat "$b11_resolved" 2>/dev/null || true)" = "immutable-host-$b11_hp-marker" ]; then
        ok "immutable resolver executes the kernel-arch slot bytes"
    else
        bad "immutable host-slot selection wrong: path='$b11_resolved' err=$(cat "$work/b11-imm-ok.err")"
    fi

    # Immutable legacy-only generation (the pre-multiarch naming contract):
    # with no platform slot the strict legacy bin/spawn-gate is selected.
    b11_imm_legacy=$work/b11-imm-legacy
    mkdir -p -- "$b11_imm_legacy/bin"
    mk_exec "$b11_imm_legacy/bin/spawn-gate" 'immutable-legacy-only-marker'
    : >"$b11_imm_legacy/.controller"
    b11_status=0
    b11_probe_resolver "$b11_imm_legacy" "$work/b11-imm-legacy.out" "$work/b11-imm-legacy.err" ||
        b11_status=$?
    assert_status "immutable legacy-only generation resolves bin/spawn-gate" 0 "$b11_status"
    b11_resolved=$(cat "$work/b11-imm-legacy.out" 2>/dev/null || true)
    if [ "$b11_resolved" = "$b11_imm_legacy/bin/spawn-gate" ]; then
        ok "legacy-only immutable generation keeps the legacy slot order"
    else
        bad "legacy-only immutable selection wrong: '$b11_resolved' err=$(cat "$work/b11-imm-legacy.err")"
    fi

    # Unpacked dual-arch pack (the remote-node path) selects the host slot.
    b11_pack_ok=$work/b11-pack-ok
    mkdir -p -- "$b11_pack_ok/bin"
    mk_exec "$b11_pack_ok/bin/spawn-gate" 'pack-legacy-marker'
    mk_exec "$b11_pack_ok/$b11_hp_slot" "pack-host-$b11_hp-marker"
    mk_exec "$b11_pack_ok/bin/spawn-gate-$b11_other_hp" "pack-other-$b11_other_hp-marker"
    b11_status=0
    b11_probe_resolver "$b11_pack_ok" "$work/b11-pack-ok.out" "$work/b11-pack-ok.err" ||
        b11_status=$?
    assert_status "unpacked dual-arch pack resolves the host slot" 0 "$b11_status"
    b11_resolved=$(cat "$work/b11-pack-ok.out" 2>/dev/null || true)
    if [ "$b11_resolved" = "$b11_pack_ok/$b11_hp_slot" ]; then
        ok "unpacked pack selects bin/spawn-gate-$b11_hp on this kernel"
    else
        bad "unpacked pack host-slot selection wrong: '$b11_resolved' err=$(cat "$work/b11-pack-ok.err")"
    fi
fi

# A manifest-less tree with no trusted slot scans the conventional targets
# and then fails with the top-level no-trusted-binary diagnostic.
b11_scan_empty=$work/b11-scan-empty
mkdir -p -- "$b11_scan_empty"
b11_status=0
b11_probe_resolver "$b11_scan_empty" "$work/b11-scan-empty.out" "$work/b11-scan-empty.err" ||
    b11_status=$?
assert_status "manifest-less empty tree fails closed" 1 "$b11_status"
if grep -Fq 'no trusted spawn-gate binary under' "$work/b11-scan-empty.err"; then
    ok "manifest-less failure names the resolver and the SPAWN_GATE_BIN remedy"
else
    bad "manifest-less diagnostic unexpected: $(cat "$work/b11-scan-empty.err")"
fi

# 11.4 gate-fetch --platform contract against the real owner-pinned manifest
#     and the verified release fixture. Verify mode never touches the cache or
#     the override, so these cases are also safe in the nested re-run.
if [ -n "$release_ready" ]; then
    b11_pf_status=0
    "$release_fetcher" --platform darwin --verify-file spawn-gate "$release_bin" \
        >"$work/b11-pf-bad.out" 2>"$work/b11-pf-bad.err" || b11_pf_status=$?
    assert_status "--platform closed set rejects an invalid space-form value" 1 "$b11_pf_status"
    if grep -Fq -- '--platform must be one of: linux-x86_64 linux-aarch64 (got: darwin)' \
        "$work/b11-pf-bad.err"; then
        ok "invalid --platform space form prints the exact closed-set diagnostic"
    else
        bad "space-form platform diagnostic unexpected: $(cat "$work/b11-pf-bad.err")"
    fi

    b11_pf_eq_status=0
    "$release_fetcher" --platform=linux-ppc64le --verify-file spawn-gate "$release_bin" \
        >"$work/b11-pf-eq.out" 2>"$work/b11-pf-eq.err" || b11_pf_eq_status=$?
    assert_status "--platform closed set rejects an invalid equals-form value" 1 "$b11_pf_eq_status"
    if grep -Fq -- '--platform must be one of: linux-x86_64 linux-aarch64 (got: linux-ppc64le)' \
        "$work/b11-pf-eq.err"; then
        ok "invalid --platform= form prints the exact closed-set diagnostic"
    else
        bad "equals-form platform diagnostic unexpected: $(cat "$work/b11-pf-eq.err")"
    fi

    b11_pf_missing_status=0
    "$release_fetcher" --platform >"$work/b11-pf-missing.out" 2>"$work/b11-pf-missing.err" ||
        b11_pf_missing_status=$?
    assert_status "--platform without a value uses the usage exit (2)" 2 "$b11_pf_missing_status"
    if grep -Fq 'usage: gate-fetch.sh' "$work/b11-pf-missing.err"; then
        ok "missing --platform value prints usage"
    else
        bad "missing --platform usage unexpected: $(cat "$work/b11-pf-missing.err")"
    fi

    # The host-native pin verifies under the explicit native platform; the
    # other architecture's pin rejects the same bytes as a size/SHA mismatch.
    case "$b11_real_os:$b11_real_arch" in
    Linux:x86_64 | Linux:amd64)
        b11_native_platform=linux-x86_64
        b11_foreign_platform=linux-aarch64
        ;;
    Linux:aarch64 | Linux:arm64)
        b11_native_platform=linux-aarch64
        b11_foreign_platform=linux-x86_64
        ;;
    *)
        b11_native_platform=
        b11_foreign_platform=
        ;;
    esac
    if [ -n "$b11_native_platform" ]; then
        b11_vnative_status=0
        "$release_fetcher" --platform "$b11_native_platform" \
            --verify-file spawn-gate "$release_bin" \
            >"$work/b11-vnative.out" 2>"$work/b11-vnative.err" || b11_vnative_status=$?
        assert_status "explicit --platform $b11_native_platform verifies the host pin" 0 \
            "$b11_vnative_status"

        b11_veq_status=0
        "$release_fetcher" --platform="$b11_native_platform" \
            --verify-file spawn-gate "$release_bin" \
            >"$work/b11-veq.out" 2>"$work/b11-veq.err" || b11_veq_status=$?
        assert_status "explicit --platform=$b11_native_platform equals form verifies" 0 \
            "$b11_veq_status"

        b11_vforeign_status=0
        "$release_fetcher" --platform "$b11_foreign_platform" \
            --verify-file spawn-gate "$release_bin" \
            >"$work/b11-vforeign.out" 2>"$work/b11-vforeign.err" || b11_vforeign_status=$?
        assert_status "verifying host bytes against the $b11_foreign_platform pin fails" 1 \
            "$b11_vforeign_status"
        if grep -Fq 'does not match the pinned size and SHA-256' "$work/b11-vforeign.err"; then
            ok "cross-arch verification reports the exact pin mismatch"
        else
            bad "cross-arch mismatch diagnostic unexpected: $(cat "$work/b11-vforeign.err")"
        fi
    fi

    # An explicit platform must ignore the host SPAWN_GATE_BIN override even
    # in install mode: seed a private cache with the real NATIVE-arch asset
    # and point SPAWN_GATE_BIN at a different strict executable. The install
    # must contain the pinned cache bytes, never the override bytes. The seed
    # cache lives under cache_work (the same /tmp fixture root the existing
    # cache-ancestry cases use and that is proven safe in the nested run).
    # Codex CR P1 #5a: the seeded slot name and the explicit --platform must
    # follow b11_native_platform; hardcoding linux-x86_64 seeded the x86_64
    # slot with the host's aarch64 binary on an aarch64 runner, so the cache
    # pin verification failed and the offline nested run could not satisfy
    # the pin. Unsupported hosts have no native pin and skip this block.
    b11_fake_override=$work/b11-fake-override/spawn-gate
    mk_exec "$b11_fake_override" 'this override is not the pinned release bytes'
    b11_platform_dest_dir=$work/b11-platform-install
    mkdir -p -- "$b11_platform_dest_dir"
    if [ -n "$b11_native_platform" ]; then
        b11_seed_cache=$cache_work/b11-platform-override-cache
        b11_seed_dir=$b11_seed_cache/v0.1.1
        mkdir -p -- "$b11_seed_dir"
        chmod 0700 -- "$b11_seed_dir"
        cp -- "$release_bin" "$b11_seed_dir/spawn-gate-$b11_native_platform"
        chmod 0755 -- "$b11_seed_dir/spawn-gate-$b11_native_platform"
        b11_platform_dest=$b11_platform_dest_dir/spawn-gate
        b11_pinstall_status=0
        SPAWN_GATE_BIN=$b11_fake_override SPAWN_GATE_CACHE=$b11_seed_cache \
            "$release_fetcher" --platform "$b11_native_platform" \
            --install-to spawn-gate "$b11_platform_dest" \
            >"$work/b11-pinstall.out" 2>"$work/b11-pinstall.err" || b11_pinstall_status=$?
        b11_pinstall_out=$(cat "$work/b11-pinstall.out" 2>/dev/null || true)
        assert_status "explicit --platform $b11_native_platform install ignores SPAWN_GATE_BIN and uses the pinned cache" 0 \
            "$b11_pinstall_status"
        if [ "$b11_pinstall_out" = "$b11_platform_dest" ] &&
            cmp -s -- "$b11_platform_dest" "$release_bin" &&
            ! cmp -s -- "$b11_platform_dest" "$b11_fake_override"; then
            ok "explicit-platform install contains the pinned native-arch bytes, not the override"
        else
            bad "explicit-platform override isolation failed: out='$b11_pinstall_out' err=$(cat "$work/b11-pinstall.err")"
        fi
    fi

    # Contrast: without --platform the same override is live in install mode
    # and a non-pinned override is rejected by the manifest match.
    b11_contrast_dest=$b11_platform_dest_dir/contrast-spawn-gate
    b11_contrast_status=0
    SPAWN_GATE_BIN=$b11_fake_override \
        "$release_fetcher" --install-to spawn-gate "$b11_contrast_dest" \
        >"$work/b11-contrast.out" 2>"$work/b11-contrast.err" || b11_contrast_status=$?
    assert_status "bare install still validates a SPAWN_GATE_BIN override against the pin" 1 \
        "$b11_contrast_status"
    if grep -Fq 'spawn-gate override does not match the pinned release' "$work/b11-contrast.err"; then
        ok "the override isolation is specific to an explicit --platform selection"
    else
        bad "override contrast diagnostic unexpected: $(cat "$work/b11-contrast.err")"
    fi
fi

# 11.5 Real bwrap regression for the nested factory boundary. A tmpfs masks
#     HOME, the network namespace is unshared, and SPAWN_GATE_BIN points at a
#     copied verified pin outside the masked home; a probe sources the real
#     gate-bin.sh and must resolve and execute it. The negative twin removes
#     the override and gives the resolver a manifest-bearing tree with a cold
#     cache: the real pinned fetcher runs, fails offline, and gate_rust_bin
#     fails closed with the pinned-fetch diagnostic. Skipped in the nested
#     self-run (this whole file is re-executed inside the production sandbox
#     probe, which already covers the forwarding chain) and where bwrap is
#     absent.
if [ -z "${SPAWN_GATE_BIN_TEST_NESTED-}" ] && command -v bwrap >/dev/null 2>&1 &&
    [ -n "$release_ready" ]; then
    b11_bw=$work/b11-bwrap
    mkdir -p -- "$b11_bw/pos/home" "$b11_bw/pos/pin" "$b11_bw/pos/tree" \
        "$b11_bw/neg/home" "$b11_bw/neg/empty-tmp" \
        "$b11_bw/neg/tree/scripts/rsi" "$b11_bw/neg/tree/deploy/gate"
    cp -- "$release_bin" "$b11_bw/pos/pin/spawn-gate"
    chmod 0755 -- "$b11_bw/pos/pin/spawn-gate"

    cat >"$b11_bw/pos-probe.sh" <<'B11_POS_PROBE_EOF'
#!/bin/sh
set -eu
# Exercise the exact resolver library under test inside the masked sandbox.
. "$B11_GATE_LIB"
gate_root=$B11_TREE
resolved=$(gate_rust_bin)
[ "$resolved" = "$SPAWN_GATE_BIN" ] || {
    echo "b11 positive probe: resolved='$resolved' want='$SPAWN_GATE_BIN'" >&2
    exit 90
}
version=$("$resolved" --version)
{
    printf 'resolved=%s\n' "$resolved"
    printf 'version=%s\n' "$version"
} >"$B11_MARKER"
printf 'b11-positive-ok\n' >>"$B11_MARKER"
B11_POS_PROBE_EOF
    chmod 0755 -- "$b11_bw/pos-probe.sh"

    b11_pos_status=0
    bwrap --dev-bind / / --unshare-net --die-with-parent \
        --tmpfs "$b11_bw/pos/home" \
        --clearenv \
        --setenv PATH /usr/local/bin:/usr/bin:/bin \
        --setenv HOME "$b11_bw/pos/home" \
        --setenv TMPDIR /tmp \
        --setenv SPAWN_GATE_BIN "$b11_bw/pos/pin/spawn-gate" \
        --setenv B11_GATE_LIB "$self_dir/gate-bin.sh" \
        --setenv B11_TREE "$b11_bw/pos/tree" \
        --setenv B11_MARKER "$b11_bw/pos/marker" \
        sh "$b11_bw/pos-probe.sh" >"$work/b11-pos.out" 2>"$work/b11-pos.err" ||
        b11_pos_status=$?
    assert_status "bwrap masked-HOME SPAWN_GATE_BIN positive probe exits 0" 0 "$b11_pos_status"
    if grep -Fq "resolved=$b11_bw/pos/pin/spawn-gate" "$b11_bw/pos/marker" 2>/dev/null &&
        grep -Eq '^version=spawn-gate [0-9]' "$b11_bw/pos/marker" 2>/dev/null &&
        grep -Fq 'b11-positive-ok' "$b11_bw/pos/marker" 2>/dev/null; then
        ok "masked-HOME net-isolated bwrap resolves and runs the forwarded SPAWN_GATE_BIN pin"
    else
        bad "positive bwrap forwarding probe failed: rc=$b11_pos_status marker=$(cat "$b11_bw/pos/marker" 2>/dev/null) err=$(cat "$work/b11-pos.err")"
    fi

    # Negative tree: real fetcher + manifest + Cargo.toml, no packaged slots.
    cp -- "$release_fetcher" "$b11_bw/neg/tree/scripts/rsi/gate-fetch.sh"
    chmod 0755 -- "$b11_bw/neg/tree/scripts/rsi/gate-fetch.sh"
    cp -- "$release_manifest" "$b11_bw/neg/tree/deploy/gate/pin-manifest.json"
    printf '[package]\nname = "b11-negative-probe"\nversion = "0.1.0"\n' \
        >"$b11_bw/neg/tree/Cargo.toml"
    cat >"$b11_bw/neg-probe.sh" <<'B11_NEG_PROBE_EOF'
#!/bin/sh
set -eu
. "$B11_GATE_LIB"
gate_root=$B11_NEG_TREE
b11_neg_rc=0
resolved=$(gate_rust_bin 2>"$B11_RESOLVER_ERR") || b11_neg_rc=$?
printf '%s\n' "$b11_neg_rc" >"$B11_RC_MARKER"
if [ "$b11_neg_rc" -ne 0 ]; then
    printf 'b11-negative-fail-closed\n' >"$B11_FAIL_MARKER"
fi
exit 0
B11_NEG_PROBE_EOF
    chmod 0755 -- "$b11_bw/neg-probe.sh"

    b11_neg_status=0
    # Codex CR P1 #5b: when the suite scratch root is itself under the
    # default /tmp (TMPDIR=/tmp), the `--bind <empty-tmp> /tmp` mask hides
    # the negative probe script, its fixture tree and its markers (the child
    # dies with "Can't open .../neg-probe.sh", rc=127). Bind the masked
    # fixtures and the resolver library back at their original absolute paths
    # AFTER the /tmp mask so the probe can open them and write its markers.
    bwrap --dev-bind / / \
        --bind "$b11_bw/neg/empty-tmp" /tmp \
        --bind "$b11_bw/neg" "$b11_bw/neg" \
        --bind "$b11_bw/neg-probe.sh" "$b11_bw/neg-probe.sh" \
        --ro-bind "$self_dir/gate-bin.sh" "$self_dir/gate-bin.sh" \
        --tmpfs "$b11_bw/neg/home" \
        --unshare-net --die-with-parent --clearenv \
        --setenv PATH /usr/local/bin:/usr/bin:/bin \
        --setenv HOME "$b11_bw/neg/home" \
        --setenv TMPDIR /tmp \
        --setenv SPAWN_GATE_CACHE /tmp/b11-cold-cache \
        --unsetenv SPAWN_GATE_BIN \
        --setenv B11_GATE_LIB "$self_dir/gate-bin.sh" \
        --setenv B11_NEG_TREE "$b11_bw/neg/tree" \
        --setenv B11_RESOLVER_ERR "$b11_bw/neg/resolver.err" \
        --setenv B11_RC_MARKER "$b11_bw/neg/rc.marker" \
        --setenv B11_FAIL_MARKER "$b11_bw/neg/fail.marker" \
        sh "$b11_bw/neg-probe.sh" >"$work/b11-neg.out" 2>"$work/b11-neg.bwrap.err" ||
        b11_neg_status=$?
    assert_status "bwrap negative probe records the resolver failure and exits 0" 0 \
        "$b11_neg_status"
    b11_neg_rc_seen=$(cat "$b11_bw/neg/rc.marker" 2>/dev/null || echo missing)
    if [ "$b11_neg_rc_seen" = 1 ]; then
        ok "the masked sandbox resolver returned status 1 with no trusted gate"
    else
        bad "negative probe resolver rc marker is '$b11_neg_rc_seen': $(cat "$work/b11-neg.bwrap.err")"
    fi
    if [ "$(cat "$b11_bw/neg/fail.marker" 2>/dev/null || true)" = b11-negative-fail-closed ]; then
        ok "the negative probe wrote its fail-closed marker"
    else
        bad "negative probe missing fail-closed marker: $(cat "$work/b11-neg.bwrap.err")"
    fi
    if grep -Fq 'pinned spawn-gate fetch failed' "$b11_bw/neg/resolver.err" 2>/dev/null; then
        ok "the offline masked sandbox reports the pinned-fetch fail-closed diagnostic"
    else
        bad "negative resolver diagnostic missing: $(cat "$b11_bw/neg/resolver.err" 2>/dev/null || cat "$work/b11-neg.bwrap.err")"
    fi
    if grep -Fq 'cannot download spawn-gate-' "$b11_bw/neg/resolver.err" 2>/dev/null; then
        ok "the real pinned fetcher was attempted and failed without network/cache"
    else
        bad "negative case did not reach the real fetcher download failure: $(cat "$b11_bw/neg/resolver.err" 2>/dev/null)"
    fi
    if [ ! -s "$work/b11-neg.out" ]; then
        ok "the failed negative resolver printed no gate path"
    else
        bad "negative resolver unexpectedly printed: $(cat "$work/b11-neg.out")"
    fi
fi

# ---------------------------------------------------------------------------
# 12. Codex CR round-1 regressions for PR #532 (review items P1 #1 and P2 #6):
#   P2 #6 — an unsupported host (mocked uname answering Linux/armv7l) must
#     not abort the FULL resolver with `gate_packaged_slot_bad: parameter
#     not set` (dash exit 2) before the legacy fallback; the packaged globals
#     are initialized at the top of gate_rust_bin.
#   P1 #1 — a markerless tree carrying a named arch slot is packaged-tree
#     evidence: without a usable host slot or a strict legacy gate the
#     resolver fails closed before the target/ scan, and gate_pin_binary
#     verifies a named source against the EXACT platform pin with a mandatory
#     regular manifest/fetcher (verification is never skipped).
# ---------------------------------------------------------------------------

# s12_unsup_probe <label> <tree> <want-rc> <want-stdout-rel|-> <err-grep|->
# Runs the complete gate_rust_bin in a FRESH `sh` child with `set -eu` and a
# fake uname answering Linux/armv7l (an unsupported Linux architecture with
# no pinned slot). A fresh process is required: the parent suite shell already
# holds the gate_packaged_* globals from earlier direct helper calls, which
# would hide the P2 #6 unbound-variable abort.
s12_unsup_probe() {
    s12_label=$1
    s12_tree=$2
    s12_want_rc=$3
    s12_want_rel=$4
    s12_err_grep=$5
    s12_fakebin=$work/s12-uname-$s12_label
    mkdir -p -- "$s12_fakebin"
    cat >"$s12_fakebin/uname" <<'S12_UNAME_EOF'
#!/bin/sh
# Test double: an unsupported Linux architecture (armv7l has no pinned slot).
case "$1" in
-s) printf '%s\n' Linux ;;
-m) printf '%s\n' armv7l ;;
*) printf '%s\n' armv7l ;;
esac
S12_UNAME_EOF
    chmod 0755 -- "$s12_fakebin/uname"
    s12_out=$work/s12-unsup-$s12_label.out
    s12_err=$work/s12-unsup-$s12_label.err
    s12_rc=0
    PATH="$s12_fakebin:/usr/local/bin:/usr/bin:/bin" sh -c '
        set -eu
        . "$1"
        unset SPAWN_GATE_BIN
        gate_root=$2
        gate_rust_bin
    ' sh "$self_dir/gate-bin.sh" "$s12_tree" >"$s12_out" 2>"$s12_err" || s12_rc=$?
    assert_status "P2#6 unsupported-host $s12_label full resolver status" "$s12_want_rc" "$s12_rc"
    if ! grep -Fq 'parameter not set' "$s12_err" 2>/dev/null; then
        ok "P2#6 unsupported-host $s12_label never trips dash set -u on the packaged globals"
    else
        bad "P2#6 unsupported-host $s12_label aborted on an unset global: $(cat "$s12_err")"
    fi
    if [ "$s12_err_grep" = - ]; then
        if [ ! -s "$s12_err" ]; then
            ok "P2#6 unsupported-host $s12_label emits no resolver diagnostic"
        else
            bad "P2#6 unsupported-host $s12_label unexpected stderr: $(cat "$s12_err")"
        fi
    elif grep -Fq "$s12_err_grep" "$s12_err"; then
        ok "P2#6 unsupported-host $s12_label diagnostic matches: $s12_err_grep"
    else
        bad "P2#6 unsupported-host $s12_label missing '$s12_err_grep': $(cat "$s12_err")"
    fi
    if [ "$s12_want_rel" = - ]; then
        if [ ! -s "$s12_out" ]; then
            ok "P2#6 unsupported-host $s12_label prints no resolved path"
        else
            bad "P2#6 unsupported-host $s12_label unexpectedly printed $(cat "$s12_out")"
        fi
    elif [ "$(cat "$s12_out" 2>/dev/null || true)" = "$s12_tree/$s12_want_rel" ]; then
        ok "P2#6 unsupported-host $s12_label falls back to $s12_want_rel"
    else
        bad "P2#6 unsupported-host $s12_label selected '$(cat "$s12_out" 2>/dev/null)' want '$s12_tree/$s12_want_rel'"
    fi
}

# 12.1 Unsupported host + immutable strict legacy generation: the legacy
#      fallback must run despite the empty host platform (the P2 #6 abort was
#      at gate-bin.sh:235 on the immutable path).
s12_u_imm=$work/s12-u-imm-legacy
mkdir -p -- "$s12_u_imm/bin"
mk_exec "$s12_u_imm/bin/spawn-gate" 's12-unsup-imm-legacy-marker'
: >"$s12_u_imm/.controller"
s12_unsup_probe imm-legacy "$s12_u_imm" 0 bin/spawn-gate -
if [ "$(cat "$work/s12-unsup-imm-legacy.out" 2>/dev/null || true)" = "$s12_u_imm/bin/spawn-gate" ] &&
    [ "$(cat "$s12_u_imm/bin/spawn-gate" 2>/dev/null || true)" = 's12-unsup-imm-legacy-marker' ]; then
    ok "P2#6 unsupported host resolves and keeps the immutable legacy slot bytes"
else
    bad "P2#6 immutable legacy byte selection wrong: out=$(cat "$work/s12-unsup-imm-legacy.out" 2>/dev/null)"
fi

# 12.2 Unsupported host + markerless unpacked strict legacy pack: the abort
#      was at gate-bin.sh:255 on the unpacked path, immediately before the
#      legacy attempt.
s12_u_pack=$work/s12-u-pack-legacy
mkdir -p -- "$s12_u_pack/bin"
mk_exec "$s12_u_pack/bin/spawn-gate" 's12-unsup-pack-legacy-marker'
s12_unsup_probe pack-legacy "$s12_u_pack" 0 bin/spawn-gate -
if [ "$(cat "$work/s12-unsup-pack-legacy.out" 2>/dev/null || true)" = "$s12_u_pack/bin/spawn-gate" ]; then
    ok "P2#6 unsupported host resolves the unpacked legacy slot"
else
    bad "P2#6 unpacked legacy selection wrong: $(cat "$work/s12-unsup-pack-legacy.out" 2>/dev/null)"
fi

# 12.3 Unsupported host + empty tree: a clean fail-closed status 1 with the
#      normal diagnostic, never the dash exit-2 unbound-variable abort.
s12_u_empty=$work/s12-u-empty
mkdir -p -- "$s12_u_empty"
s12_unsup_probe empty "$s12_u_empty" 1 - 'no trusted spawn-gate binary under'

# 12.4 Unsupported host + a markerless tree carrying only a named slot and a
#      planted dev target decoy: the P1 #1 evidence gate fires on the path
#      where gate_packaged_resolve is skipped entirely.
s12_u_ev=$work/s12-u-evidence
mkdir -p -- "$s12_u_ev/bin" "$s12_u_ev/target/release"
mk_exec "$s12_u_ev/bin/spawn-gate-linux-x86_64" 's12-unsup-named-slot-marker'
mk_exec "$s12_u_ev/target/release/spawn-gate" 's12-unsup-target-decoy'
s12_unsup_probe named-evidence "$s12_u_ev" 1 - 'carries named arch slots but no trusted host slot or legacy gate'
if grep -Fq 'refusing to fall through to a target/ scan' "$work/s12-unsup-named-evidence.err" 2>/dev/null; then
    ok "P1#1 unsupported-host named-slot evidence refuses the target scan"
else
    bad "P1#1 unsupported-host evidence missing target-scan refusal: $(cat "$work/s12-unsup-named-evidence.err" 2>/dev/null)"
fi

# 12.5 Real-kernel P1 #1 evidence gate: a markerless tree with ONLY the
#      foreign architecture's named slot plus a strict development target
#      decoy must fail closed with the evidence phrase and never print the
#      target path (on the old library the scan selected the decoy rc=0).
s12_host_platform=$(gate_host_platform 2>/dev/null) || s12_host_platform=
case "$s12_host_platform" in
linux-x86_64) s12_foreign_platform=linux-aarch64 ;;
linux-aarch64) s12_foreign_platform=linux-x86_64 ;;
*) s12_foreign_platform=linux-x86_64 ;;
esac
s12_ev=$work/s12-evidence-foreign
mkdir -p -- "$s12_ev/bin" "$s12_ev/target/release"
mk_exec "$s12_ev/bin/spawn-gate-$s12_foreign_platform" "s12-foreign-$s12_foreign_platform-slot"
mk_exec "$s12_ev/target/release/spawn-gate" 's12-dev-target-decoy'
s12_ev_status=0
b11_probe_resolver "$s12_ev" "$work/s12-ev.out" "$work/s12-ev.err" || s12_ev_status=$?
assert_status "P1#1 foreign-only named slot with target decoy fails closed" 1 "$s12_ev_status"
if grep -Fq 'packaged multi-arch gate tree' "$work/s12-ev.err" &&
    grep -Fq 'carries named arch slots but no trusted host slot or legacy gate' "$work/s12-ev.err" &&
    grep -Fq 'refusing to fall through to a target/ scan' "$work/s12-ev.err"; then
    ok "P1#1 evidence diagnostic names the packaged tree and the target-scan refusal"
else
    bad "P1#1 evidence diagnostic unexpected: $(cat "$work/s12-ev.err")"
fi
if [ ! -s "$work/s12-ev.out" ]; then
    ok "P1#1 the planted target/ decoy is never selected for an evidence-bearing tree"
else
    bad "P1#1 evidence tree leaked a resolved path: $(cat "$work/s12-ev.out")"
fi

# 12.6 gate_pin_binary named-slot enforcement against the REAL protected
#      manifest and fetcher. These cases also run inside the nested
#      production-sandbox re-run, where release_bin is the forwarded pin
#      (basename spawn-gate) copied to a canonical named-slot filename.
s12_pin_platform=${b11_native_platform-}
if [ -z "$s12_pin_platform" ]; then
    s12_pin_platform=$s12_host_platform
fi
if [ -n "$release_ready" ] && [ -n "$s12_pin_platform" ]; then
    s12_named_src_dir=$work/s12-named-src
    mkdir -p -- "$s12_named_src_dir"
    s12_named_src=$s12_named_src_dir/spawn-gate-$s12_pin_platform
    cp -- "$release_bin" "$s12_named_src"
    chmod 0755 -- "$s12_named_src"

    s12_pin_ok_status=0
    (
        unset SPAWN_GATE_BIN
        gate_root=$release_root
        gate_pin_binary "$s12_named_src" "$work/s12-pin-ok"
    ) >"$work/s12-pin-ok.out" 2>"$work/s12-pin-ok.err" || s12_pin_ok_status=$?
    assert_status "P1#1 gate_pin_binary verifies the named $s12_pin_platform copy against the exact pin" 0 \
        "$s12_pin_ok_status"
    s12_pin_ok_path=$(cat "$work/s12-pin-ok.out" 2>/dev/null || true)
    if [ "$s12_pin_ok_path" = "$work/s12-pin-ok/spawn-gate" ] && cmp -s -- "$s12_pin_ok_path" "$release_bin"; then
        ok "P1#1 exact-platform named pin snapshot is byte-identical to the verified release"
    else
        bad "P1#1 named pin happy path failed: path='$s12_pin_ok_path' err=$(cat "$work/s12-pin-ok.err")"
    fi

    # Tampered named bytes: the exact-platform verify must reject the copy
    # with the named-slot mismatch phrase (not the host-default pin path).
    s12_tamper_dir=$work/s12-named-tamper
    mkdir -p -- "$s12_tamper_dir"
    s12_tamper_src=$s12_tamper_dir/spawn-gate-$s12_pin_platform
    cp -- "$release_bin" "$s12_tamper_src"
    chmod 0755 -- "$s12_tamper_src"
    printf 's12-named-tamper-bytes\n' >>"$s12_tamper_src"
    s12_tamper_status=0
    (
        unset SPAWN_GATE_BIN
        gate_root=$release_root
        gate_pin_binary "$s12_tamper_src" "$work/s12-pin-tamper"
    ) >"$work/s12-pin-tamper.out" 2>"$work/s12-pin-tamper.err" || s12_tamper_status=$?
    assert_status "P1#1 tampered named slot is rejected by exact-platform pin verification" 1 \
        "$s12_tamper_status"
    if grep -Fq "copied $s12_pin_platform named slot bytes do not match the protected release pin" \
        "$work/s12-pin-tamper.err"; then
        ok "P1#1 named-slot mismatch diagnostic names the exact platform"
    else
        bad "P1#1 tamper diagnostic unexpected: $(cat "$work/s12-pin-tamper.err")"
    fi

    # Named source with NO manifest in gate_root: verification is mandatory,
    # not skipped (the old library pinned and returned rc=0).
    s12_noman_root=$work/s12-noman-root
    mkdir -p -- "$s12_noman_root"
    s12_noman_src_dir=$work/s12-noman-src
    mkdir -p -- "$s12_noman_src_dir"
    s12_noman_src=$s12_noman_src_dir/spawn-gate-$s12_pin_platform
    mk_exec "$s12_noman_src" 's12-noman-named-bytes'
    s12_noman_status=0
    (
        unset SPAWN_GATE_BIN
        gate_root=$s12_noman_root
        gate_pin_binary "$s12_noman_src" "$work/s12-pin-noman"
    ) >"$work/s12-pin-noman.out" 2>"$work/s12-pin-noman.err" || s12_noman_status=$?
    assert_status "P1#1 named slot without a pin manifest fails the pin" 1 "$s12_noman_status"
    if grep -Fq 'requires the regular pin manifest' "$work/s12-pin-noman.err" &&
        grep -Fq 'deploy/gate/pin-manifest.json' "$work/s12-pin-noman.err"; then
        ok "P1#1 missing-manifest diagnostic requires the regular pin manifest path"
    else
        bad "P1#1 no-manifest diagnostic unexpected: $(cat "$work/s12-pin-noman.err")"
    fi
    if [ ! -s "$work/s12-pin-noman.out" ]; then
        ok "P1#1 a manifest-less named pin prints no pinned path"
    else
        bad "P1#1 manifest-less named pin unexpectedly printed $(cat "$work/s12-pin-noman.out")"
    fi

    # Manifest present but the regular executable fetcher absent: hard error.
    s12_nofetch_root=$work/s12-nofetch-root
    mkdir -p -- "$s12_nofetch_root/deploy/gate"
    cp -- "$release_manifest" "$s12_nofetch_root/deploy/gate/pin-manifest.json"
    s12_nofetch_status=0
    (
        unset SPAWN_GATE_BIN
        gate_root=$s12_nofetch_root
        gate_pin_binary "$s12_noman_src" "$work/s12-pin-nofetch"
    ) >"$work/s12-pin-nofetch.out" 2>"$work/s12-pin-nofetch.err" || s12_nofetch_status=$?
    assert_status "P1#1 named slot without the release fetcher fails the pin" 1 "$s12_nofetch_status"
    if grep -Fq 'regular executable release fetcher' "$work/s12-pin-nofetch.err"; then
        ok "P1#1 missing-fetcher diagnostic names the required gate-fetch.sh"
    else
        bad "P1#1 no-fetcher diagnostic unexpected: $(cat "$work/s12-pin-nofetch.err")"
    fi
else
    echo "ok - Section 12 named-slot pin enforcement skipped (no release fixture or native platform)"
fi

# ---------------------------------------------------------------------------
# 13. CR round-2 P1 #2: the legacy bin/spawn-gate fallback must not skip pin
#     verification inside a packaged multi-arch tree. Every fixture here is
#     self-contained: the release fetcher is a logging stub, so there is no
#     network, no real release and no dependence on the checkout's manifest.
# ---------------------------------------------------------------------------
s13_host_platform=$(gate_host_platform 2>/dev/null) || s13_host_platform=
case "$s13_host_platform" in
linux-x86_64) s13_foreign_platform=linux-aarch64 ;;
linux-aarch64) s13_foreign_platform=linux-x86_64 ;;
*) s13_foreign_platform=linux-x86_64 ;;
esac

# s13_run_pin <gate_root> <source> <pin_dir> <out> <err>: run gate_pin_binary
# in a fresh subshell with SPAWN_GATE_BIN unset; the status lands in
# s13_run_rc. The helper itself returns 0 so `set -e` never aborts the suite
# on an expected non-zero probe.
s13_run_rc=0
s13_run_pin() {
    s13_run_rc=0
    (
        unset SPAWN_GATE_BIN
        # gate_root is the global read by the sourced gate-bin.sh callee;
        # ShellCheck cannot see that cross-function global reference.
        # shellcheck disable=SC2034
        gate_root=$1
        gate_pin_binary "$2" "$3"
    ) >"$4" 2>"$5" || s13_run_rc=$?
}

# s13_plant_stub_fetcher <tree>: install a regular executable gate-fetch.sh
# that appends its argv as one line to the file named by the exported
# S13_STUB_CALL_LOG and succeeds. The quoted heredoc keeps the stub literal.
s13_plant_stub_fetcher() {
    mkdir -p -- "$1/scripts/rsi"
    cat >"$1/scripts/rsi/gate-fetch.sh" <<'S13_STUB_EOF'
#!/bin/sh
# Section 13 verification double: record the argv, then succeed.
printf '%s\n' "$*" >>"$S13_STUB_CALL_LOG"
exit 0
S13_STUB_EOF
    chmod 0755 -- "$1/scripts/rsi/gate-fetch.sh"
}

s13_assert_grep() {
    if grep -Fq -- "$2" "$3" 2>/dev/null; then
        ok "$1"
    else
        bad "$1 (missing '$2' in $3): $(cat "$3" 2>/dev/null || true)"
    fi
}

s13_assert_empty_file() {
    if [ ! -s "$2" ]; then
        ok "$1"
    else
        bad "$1 (file $2 is non-empty): $(cat "$2" 2>/dev/null || true)"
    fi
}

# S13#1: legacy source + a named foreign slot in the tree + NO manifest.
# The new named-tree branch must fail closed with the dedicated phrase and
# must never invoke the fetcher.
s13_c1_tree=$work/s13-case1-tree
mkdir -p -- "$s13_c1_tree/bin"
mk_exec "$s13_c1_tree/bin/spawn-gate" "s13-case1-legacy-source-bytes"
mk_exec "$s13_c1_tree/bin/spawn-gate-$s13_foreign_platform" \
    "s13-case1-foreign-named-slot-$s13_foreign_platform"
s13_c1_log=$work/s13-case1-call.log
S13_STUB_CALL_LOG=$s13_c1_log
export S13_STUB_CALL_LOG
s13_plant_stub_fetcher "$s13_c1_tree"
s13_c1_out=$work/s13-case1.out
s13_c1_err=$work/s13-case1.err
s13_run_pin "$s13_c1_tree" "$s13_c1_tree/bin/spawn-gate" \
    "$work/s13-case1-pin" "$s13_c1_out" "$s13_c1_err"
assert_status "S13#1 legacy source in a named-slot tree without a manifest fails closed" \
    1 "$s13_run_rc"
s13_assert_grep "S13#1 the named-tree legacy branch names the missing regular pin manifest" \
    'carries named gate slots but no regular pin manifest' "$s13_c1_err"
s13_assert_empty_file "S13#1 the failed legacy pin prints no pinned path" "$s13_c1_out"
s13_assert_empty_file "S13#1 the stub fetcher is never invoked on the missing-manifest path" \
    "$s13_c1_log"

# S13#2: same multi-arch topology, but the manifest is a SYMLINK. The
# unconditional guard fires before branch selection.
s13_c2_tree=$work/s13-case2-tree
mkdir -p -- "$s13_c2_tree/bin" "$s13_c2_tree/deploy/gate"
mk_exec "$s13_c2_tree/bin/spawn-gate" "s13-case2-legacy-source-bytes"
mk_exec "$s13_c2_tree/bin/spawn-gate-$s13_foreign_platform" \
    "s13-case2-foreign-named-slot-$s13_foreign_platform"
s13_c2_target=$work/s13-case2-manifest-target.json
printf '{"closed":"s13-case2-manifest"}\n' >"$s13_c2_target"
ln -s -- "$s13_c2_target" "$s13_c2_tree/deploy/gate/pin-manifest.json"
s13_c2_log=$work/s13-case2-call.log
S13_STUB_CALL_LOG=$s13_c2_log
export S13_STUB_CALL_LOG
s13_plant_stub_fetcher "$s13_c2_tree"
s13_c2_out=$work/s13-case2.out
s13_c2_err=$work/s13-case2.err
s13_run_pin "$s13_c2_tree" "$s13_c2_tree/bin/spawn-gate" \
    "$work/s13-case2-pin" "$s13_c2_out" "$s13_c2_err"
assert_status "S13#2 a symlinked pin manifest in a named-slot tree is rejected" \
    1 "$s13_run_rc"
s13_assert_grep "S13#2 the unconditional manifest guard names the symlink/non-regular entry" \
    'symlink or non-regular file' "$s13_c2_err"
s13_assert_empty_file "S13#2 the guarded pin prints no pinned path" "$s13_c2_out"
s13_assert_empty_file "S13#2 the stub fetcher is never invoked behind the manifest guard" \
    "$s13_c2_log"

# S13#3: ZERO named slots and a strict legacy source, but the manifest is a
# symlink. The unconditional guard still rejects it (the old generic branch
# only accepted `[ -f ] && [ ! -L ]` and silently skipped verification).
s13_c3_tree=$work/s13-case3-tree
mkdir -p -- "$s13_c3_tree/bin" "$s13_c3_tree/deploy/gate"
mk_exec "$s13_c3_tree/bin/spawn-gate" "s13-case3-legacy-source-bytes"
s13_c3_target=$work/s13-case3-manifest-target.json
printf '{"closed":"s13-case3-manifest"}\n' >"$s13_c3_target"
ln -s -- "$s13_c3_target" "$s13_c3_tree/deploy/gate/pin-manifest.json"
s13_c3_log=$work/s13-case3-call.log
S13_STUB_CALL_LOG=$s13_c3_log
export S13_STUB_CALL_LOG
s13_plant_stub_fetcher "$s13_c3_tree"
s13_c3_out=$work/s13-case3.out
s13_c3_err=$work/s13-case3.err
s13_run_pin "$s13_c3_tree" "$s13_c3_tree/bin/spawn-gate" \
    "$work/s13-case3-pin" "$s13_c3_out" "$s13_c3_err"
assert_status "S13#3 a symlinked manifest in a zero-named-slot tree is rejected" \
    1 "$s13_run_rc"
s13_assert_grep "S13#3 the unconditional manifest guard fires without named slots" \
    'symlink or non-regular file' "$s13_c3_err"
s13_assert_empty_file "S13#3 the guarded pin prints no pinned path" "$s13_c3_out"
s13_assert_empty_file "S13#3 the stub fetcher is never invoked behind the manifest guard" \
    "$s13_c3_log"

# S13#4: ZERO named slots and NO manifest: the manifest-less scratch/checkout
# carve-out must survive — rc 0, the private 0500 copy is byte-identical and
# no fetcher runs.
s13_c4_tree=$work/s13-case4-tree
mkdir -p -- "$s13_c4_tree/bin"
s13_c4_src=$s13_c4_tree/bin/spawn-gate
mk_exec "$s13_c4_src" "s13-case4-legacy-pinned-bytes"
s13_c4_log=$work/s13-case4-call.log
S13_STUB_CALL_LOG=$s13_c4_log
export S13_STUB_CALL_LOG
s13_plant_stub_fetcher "$s13_c4_tree"
s13_c4_pin=$work/s13-case4-pin
s13_c4_out=$work/s13-case4.out
s13_c4_err=$work/s13-case4.err
s13_run_pin "$s13_c4_tree" "$s13_c4_src" "$s13_c4_pin" "$s13_c4_out" "$s13_c4_err"
assert_status "S13#4 a manifest-less tree with no named slots keeps the scratch carve-out" \
    0 "$s13_run_rc"
s13_c4_path=$(cat "$s13_c4_out" 2>/dev/null || true)
if [ "$s13_c4_path" = "$s13_c4_pin/spawn-gate" ]; then
    ok "S13#4 the carve-out prints the private pin path"
else
    bad "S13#4 unexpected pin path '$s13_c4_path': $(cat "$s13_c4_err" 2>/dev/null || true)"
fi
if cmp -s -- "$s13_c4_path" "$s13_c4_src"; then
    ok "S13#4 the carve-out private copy is byte-identical to the strict source"
else
    bad "S13#4 the carve-out copy differs from the source"
fi
s13_assert_empty_file "S13#4 no fetcher verification runs when no manifest exists" "$s13_c4_log"

# S13#5 (happy arm): a complete named-slot tree with a REGULAR manifest and
# the logging stub fetcher. The legacy source takes the new named-tree branch
# and is verified with the host-default pin invocation: --verify-file
# spawn-gate against the private copy, with NO --platform argument.
s13_c5_tree=$work/s13-case5-tree
mkdir -p -- "$s13_c5_tree/bin" "$s13_c5_tree/deploy/gate"
s13_c5_src=$s13_c5_tree/bin/spawn-gate
mk_exec "$s13_c5_src" "s13-case5-happy-legacy-bytes"
mk_exec "$s13_c5_tree/bin/spawn-gate-linux-x86_64" "s13-case5-x86-named-slot"
mk_exec "$s13_c5_tree/bin/spawn-gate-linux-aarch64" "s13-case5-arm-named-slot"
printf '{"repo":"thinkseek/spawn-gate","note":"s13 stub closed-domain manifest"}\n' \
    >"$s13_c5_tree/deploy/gate/pin-manifest.json"
chmod 0644 -- "$s13_c5_tree/deploy/gate/pin-manifest.json"
s13_c5_log=$work/s13-case5-call.log
S13_STUB_CALL_LOG=$s13_c5_log
export S13_STUB_CALL_LOG
s13_plant_stub_fetcher "$s13_c5_tree"
s13_c5_pin=$work/s13-case5-pin
s13_c5_out=$work/s13-case5.out
s13_c5_err=$work/s13-case5.err
s13_run_pin "$s13_c5_tree" "$s13_c5_src" "$s13_c5_pin" "$s13_c5_out" "$s13_c5_err"
assert_status "S13#5 the legacy source in a regular-manifest named-slot tree verifies" \
    0 "$s13_run_rc"
s13_c5_path=$(cat "$s13_c5_out" 2>/dev/null || true)
if [ "$s13_c5_path" = "$s13_c5_pin/spawn-gate" ]; then
    ok "S13#5 the named-tree legacy branch prints the private pin path"
else
    bad "S13#5 unexpected pin path '$s13_c5_path': $(cat "$s13_c5_err" 2>/dev/null || true)"
fi
if cmp -s -- "$s13_c5_path" "$s13_c5_src"; then
    ok "S13#5 the verified legacy private copy is byte-identical to the source"
else
    bad "S13#5 the verified legacy copy differs from the source"
fi
s13_assert_grep "S13#5 the stub recorded the host-default --verify-file spawn-gate invocation" \
    '--verify-file spawn-gate' "$s13_c5_log"
s13_assert_grep "S13#5 the verification targeted the private 0500 pin copy" \
    "$s13_c5_pin/spawn-gate" "$s13_c5_log"
if grep -Fq -- '--platform' "$s13_c5_log" 2>/dev/null; then
    bad "S13#5 the legacy named-tree branch must not pass --platform: $(cat "$s13_c5_log")"
else
    ok "S13#5 the legacy named-tree branch verifies without an explicit --platform"
fi

# 14. Issue #534 comment 1: the symlink/non-regular pin-manifest guard in
#     gate_pin_binary must be independent of the SPAWN_GATE_BIN branch.
#     Before the fix the guard lived inside `if [ -z "${SPAWN_GATE_BIN:-}" ]`,
#     so a rooted call with an explicit override skipped it (and all pin
#     verification). The matrix below probes a symlink manifest and a
#     directory (non-regular) manifest with the override unset and set; the
#     final arm proves the override's digest exemption survives for a
#     regular manifest.
# ---------------------------------------------------------------------------

# s14_run_pin <gate_root> <source> <pin_dir> <out> <err> <override 0|1>:
# run gate_pin_binary in a fresh subshell; override=1 exports
# SPAWN_GATE_BIN=<source> (the explicit-override call shape from issue
# #534), override=0 unsets it. Status lands in s14_run_rc.
s14_run_rc=0
s14_run_pin() {
    s14_run_rc=0
    (
        if [ "$6" = 1 ]; then
            SPAWN_GATE_BIN=$2
        else
            unset SPAWN_GATE_BIN
        fi
        # gate_root is the global read by the sourced gate-bin.sh callee;
        # ShellCheck cannot see that cross-function global reference.
        # shellcheck disable=SC2034
        gate_root=$1
        gate_pin_binary "$2" "$3"
    ) >"$4" 2>"$5" || s14_run_rc=$?
}

# s14_make_bad_manifest_tree <tree> <symlink|dir>: a strict legacy source,
# the logging stub fetcher and a malformed deploy/gate/pin-manifest.json
# (a symlink to a regular target, or a real directory).
s14_make_bad_manifest_tree() {
    s14_tree_arg=$1
    s14_kind_arg=$2
    mkdir -p -- "$s14_tree_arg/bin" "$s14_tree_arg/deploy/gate"
    mk_exec "$s14_tree_arg/bin/spawn-gate" "s14-$s14_kind_arg-source-bytes"
    s13_plant_stub_fetcher "$s14_tree_arg"
    if [ "$s14_kind_arg" = symlink ]; then
        s14_target=$work/s14-$s14_kind_arg-manifest-target.json
        printf '{"closed":"s14-%s-manifest"}\n' "$s14_kind_arg" >"$s14_target"
        ln -s -- "$s14_target" "$s14_tree_arg/deploy/gate/pin-manifest.json"
    else
        mkdir -p -- "$s14_tree_arg/deploy/gate/pin-manifest.json"
    fi
}

for s14_kind in symlink dir; do
    s14_tree=$work/s14-$s14_kind-tree
    s14_make_bad_manifest_tree "$s14_tree" "$s14_kind"
    for s14_ov in 0 1; do
        if [ "$s14_ov" = 1 ]; then s14_ov_label="SPAWN_GATE_BIN set"; else s14_ov_label="SPAWN_GATE_BIN unset"; fi
        s14_tag="S14 $s14_kind pin-manifest with $s14_ov_label"
        s14_out=$work/s14-$s14_kind-ov$s14_ov.out
        s14_err=$work/s14-$s14_kind-ov$s14_ov.err
        s14_pin=$work/s14-$s14_kind-ov$s14_ov-pin
        s14_log=$work/s14-$s14_kind-ov$s14_ov-call.log
        S13_STUB_CALL_LOG=$s14_log
        export S13_STUB_CALL_LOG
        s14_run_pin "$s14_tree" "$s14_tree/bin/spawn-gate" "$s14_pin" \
            "$s14_out" "$s14_err" "$s14_ov"
        assert_status "$s14_tag is rejected (rc=1)" 1 "$s14_run_rc"
        s13_assert_grep "$s14_tag names the symlink/non-regular guard" \
            'symlink or non-regular file' "$s14_err"
        s13_assert_empty_file "$s14_tag prints no pinned path" "$s14_out"
        s13_assert_empty_file "$s14_tag never invokes the fetcher" "$s14_log"
    done
done

# S14 happy/exemption arm: a REGULAR manifest with SPAWN_GATE_BIN set must
# still pin successfully (rc 0, byte-identical private copy) and must NOT
# run the stub fetcher — the explicit override keeps its digest exemption;
# only the malformed-manifest guard is unconditional.
s14_ok_tree=$work/s14-ok-tree
mkdir -p -- "$s14_ok_tree/bin" "$s14_ok_tree/deploy/gate"
s14_ok_src=$s14_ok_tree/bin/spawn-gate
mk_exec "$s14_ok_src" "s14-regular-manifest-override-bytes"
printf '{"repo":"thinkseek/spawn-gate","note":"s14 closed-domain manifest"}\n' \
    >"$s14_ok_tree/deploy/gate/pin-manifest.json"
chmod 0644 -- "$s14_ok_tree/deploy/gate/pin-manifest.json"
s14_ok_log=$work/s14-ok-call.log
S13_STUB_CALL_LOG=$s14_ok_log
export S13_STUB_CALL_LOG
s13_plant_stub_fetcher "$s14_ok_tree"
s14_ok_pin=$work/s14-ok-pin
s14_ok_out=$work/s14-ok.out
s14_ok_err=$work/s14-ok.err
s14_run_pin "$s14_ok_tree" "$s14_ok_src" "$s14_ok_pin" \
    "$s14_ok_out" "$s14_ok_err" 1
assert_status "S14 regular manifest with SPAWN_GATE_BIN set keeps the override exemption (rc=0)" \
    0 "$s14_run_rc"
s14_ok_path=$(cat "$s14_ok_out" 2>/dev/null || true)
if [ "$s14_ok_path" = "$s14_ok_pin/spawn-gate" ]; then
    ok "S14 the override arm prints the private pin path"
else
    bad "S14 the override arm printed unexpected path '$s14_ok_path': $(cat "$s14_ok_err" 2>/dev/null || true)"
fi
if cmp -s -- "$s14_ok_path" "$s14_ok_src"; then
    ok "S14 the override arm private copy is byte-identical to the source"
else
    bad "S14 the override arm private copy differs from the source"
fi
s13_assert_empty_file "S14 the override digest exemption skips the fetcher" "$s14_ok_log"

if [ "$fail_count" -ne 0 ]; then
    echo "test-gate-bin: $fail_count failure(s), $ok_count ok" >&2
    exit 1
fi
echo "test-gate-bin: all $ok_count checks passed"
