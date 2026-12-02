#!/bin/sh
# Regression suite for scripts/rsi/gate-bin.sh (Codex R2 finding 4):
#   - gate_bin_strict truth table (symlinks and relative paths rejected);
#   - SPAWN_GATE_BIN validation (symlink / relative / missing fail closed);
#   - an immutable controller's packaged bin/spawn-gate beats
#     CARGO_TARGET_DIR and a symlinked packaged gate fails closed;
#   - a dev checkout with a SHARED CARGO_TARGET_DIR proves provenance by
#     running the offline locked build first (fake cargo, deterministic);
#   - a failed provenance build never falls back to a stale target binary;
#   - a manifest-less scratch copy scans strict conventional candidates;
#   - gate_binary_sha256 emits a 64-hex digest;
#   - when run inside the real checkout, the production resolver resolves
#     and the resolved spawn-gate answers --version.
#
# Self-contained: only POSIX sh, coreutils, and the sourced library. The
# fake cargo is a scratch executable; no network or real build is needed
# except the final real-tree smoke (skipped in the copied check-test-gate
# topology, which has no Cargo.toml next to scripts/).
set -eu

self_dir=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=scripts/rsi/gate-bin.sh
. "$self_dir/gate-bin.sh"

work=$(mktemp -d "${TMPDIR:-/tmp}/pr450-gate-bin-test.XXXXXX")
trap 'rm -rf -- "$work"' EXIT INT TERM

# Preserve the caller's environment before the cases mutate PATH and
# CARGO_TARGET_DIR (case 8's real-tree smoke must reuse the warm target).
saved_path=$PATH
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
# 4. Dev checkout + shared target: build-first provenance with fake cargo.
# ---------------------------------------------------------------------------
dev=$work/dev-root
mkdir -p "$dev"
printf '[workspace]\nmembers = []\n' >"$dev/Cargo.toml"
shared_dev=$work/dev-shared-target
mkdir -p "$shared_dev/debug"
mk_exec "$shared_dev/debug/spawn-gate" "STALE-SHARED-TARGET-BYTES"

fakebin=$work/fake-cargo-bin
mkdir -p "$fakebin"
fake_cargo=$fakebin/cargo
cat >"$fake_cargo" <<'FAKE_CARGO_EOF'
#!/bin/sh
# Test double for cargo: record the invocation, then materialize the
# "freshly built" spawn-gate in the CARGO_TARGET_DIR the resolver exported.
printf 'cargo %s\n' "$*" >>"$FAKE_CARGO_LOG"
if [ "${FAKE_CARGO_FAIL:-}" = "1" ]; then
    echo "fake cargo: simulated offline locked build failure" >&2
    exit 1
fi
out_dir=${CARGO_TARGET_DIR:-target}/debug
mkdir -p -- "$out_dir"
printf 'FRESH-PROVENANCE-BUILD-BYTES\n' >"$out_dir/spawn-gate"
chmod 0755 -- "$out_dir/spawn-gate"
exit 0
FAKE_CARGO_EOF
chmod 0755 -- "$fake_cargo"

export FAKE_CARGO_LOG="$work/fake-cargo.log"
: >"$FAKE_CARGO_LOG"
export PATH="$fakebin${PATH:+:$PATH}"
export CARGO_TARGET_DIR="$shared_dev"
unset SPAWN_GATE_BIN

status=0
probe_resolver "$dev" "$probe_out" "$probe_err" || status=$?
assert_status "dev resolver runs provenance build and accepts fresh output" 0 "$status"
resolved_dev=$(cat "$probe_out" 2>/dev/null || true)
if [ "$resolved_dev" = "$shared_dev/debug/spawn-gate" ]; then
    ok "dev resolver returns the shared-target debug binary path"
else
    bad "dev resolver returned '$resolved_dev'; stderr: $(cat "$probe_err")"
fi
expected_fresh=$work/expected-fresh-bytes
printf 'FRESH-PROVENANCE-BUILD-BYTES\n' >"$expected_fresh"
if cmp -s "$shared_dev/debug/spawn-gate" "$expected_fresh"; then
    ok "the trusted output is the build's fresh bytes, not the planted stale binary"
else
    bad "the target binary still holds stale/unexpected bytes"
fi
if grep -Fq 'build --offline --locked' "$FAKE_CARGO_LOG" &&
   grep -Fq -- '-p spawn-gate' "$FAKE_CARGO_LOG"; then
    ok "the provenance build used the mandated offline locked spawn-gate invocation"
else
    bad "fake cargo did not record the expected build invocation: $(cat "$FAKE_CARGO_LOG")"
fi

# ---------------------------------------------------------------------------
# 5. Provenance build failure with a stale strict candidate present: fail
#    closed (no blind reuse of the shared target binary).
# ---------------------------------------------------------------------------
printf 'STALE-AGAIN-BYTES\n' >"$shared_dev/debug/spawn-gate"
chmod 0755 -- "$shared_dev/debug/spawn-gate"
export FAKE_CARGO_FAIL=1
: >"$FAKE_CARGO_LOG"
status=0
probe_resolver "$dev" "$probe_out" "$probe_err" || status=$?
assert_status "failed provenance build fails closed" 1 "$status"
if [ ! -s "$probe_out" ]; then
    ok "failed build prints no resolved path"
else
    bad "failed build printed a path: $(cat "$probe_out")"
fi
if grep -Fq 'cannot prove the spawn-gate binary' "$probe_err"; then
    ok "failed build reports the provenance failure"
else
    bad "failed-build error unexpected: $(cat "$probe_err")"
fi
if [ -x "$shared_dev/debug/spawn-gate" ]; then
    ok "the stale candidate remains on disk but is not trusted"
else
    bad "test setup lost the stale candidate"
fi
unset FAKE_CARGO_FAIL
# Restore the real PATH and the caller's CARGO_TARGET_DIR before the scan and
# the real-tree smoke (case 8 must invoke the real cargo and reuse the warm
# target, not the fake double or a fresh target directory).
export PATH="$saved_path"
if [ -n "$saved_cargo_target_dir" ]; then
    export CARGO_TARGET_DIR="$saved_cargo_target_dir"
else
    unset CARGO_TARGET_DIR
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

if [ "$fail_count" -ne 0 ]; then
    echo "test-gate-bin: $fail_count failure(s), $ok_count ok" >&2
    exit 1
fi
echo "test-gate-bin: all $ok_count checks passed"
