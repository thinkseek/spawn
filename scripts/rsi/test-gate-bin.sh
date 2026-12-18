#!/bin/sh
# Regression suite for scripts/rsi/gate-bin.sh and gate-fetch.sh:
#   1-7.  gate_bin_strict, SPAWN_GATE_BIN, immutable controller, dev fetcher,
#         manifest-less target scan, gate_binary_sha256.
#   8-10. Real checkout smoke, gate_pin_binary 0500 snapshot, release verify,
#         safe cache ancestry/inode checks, offline & production sandbox_once.
#   11-14. Multi-arch slots, gate_host_platform, --platform, bwrap forwarding,
#          unsupported-host P2#6, named-slot evidence P1#1, legacy/manifest S13-S14.
set -eu

self_dir=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=scripts/rsi/gate-bin.sh
. "$self_dir/gate-bin.sh"

work=$(mktemp -d "${TMPDIR:-/tmp}/pr450-gate-bin-test.XXXXXX")
# Cache ancestry/inode fixtures sit under /tmp (sandbox-owned under bwrap).
cache_work=$(mktemp -d "/tmp/pr450-gate-cache-test.XXXXXX")
cleanup() {
    python3 -I -c 'import shutil,sys; [shutil.rmtree(p, ignore_errors=True) for p in sys.argv[1:]]' \
        "$work" "$cache_work"
}
trap cleanup EXIT INT TERM

saved_cargo_target_dir=${CARGO_TARGET_DIR-}
saved_gate_bin=${SPAWN_GATE_BIN-}
ok_count=0
fail_count=0

ok() { ok_count=$((ok_count + 1)); printf 'ok - %s\n' "$1"; }
bad() { fail_count=$((fail_count + 1)); printf 'not ok - %s\n' "$1" >&2; }
assert_status() {
    if [ "$2" = "$3" ]; then ok "$1 (status=$3)"; else bad "$1: want $2, got $3"; fi
}
assert_eq() {
    if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi
}
assert_grep() {
    if grep -Fq -- "$2" "$3" 2>/dev/null; then ok "$1"
    else bad "$1 (missing '$2'): $(cat "$3" 2>/dev/null || true)"; fi
}
assert_not_grep() {
    if grep -Fq -- "$2" "$3" 2>/dev/null; then bad "$1 (unexpected '$2'): $(cat "$3" 2>/dev/null || true)"
    else ok "$1"; fi
}
assert_empty() {
    if [ ! -s "$2" ]; then ok "$1"; else bad "$1 (non-empty): $(cat "$2" 2>/dev/null || true)"; fi
}
assert_cmp() {
    if cmp -s -- "$2" "$3"; then ok "$1"; else bad "$1: $2 != $3"; fi
}
mk_exec() { mkdir -p "$(dirname "$1")"; printf '%s\n' "$2" >"$1"; chmod 0755 -- "$1"; }
set_mode() { python3 -I -c 'import os,sys; os.chmod(sys.argv[1], int(sys.argv[2], 8))' "$1" "$2"; }

# probe_resolver <gate_root> <out> <err>
probe_resolver() { (gate_root=$1; gate_rust_bin) >"$2" 2>"$3"; }
probe_clean_resolver() { (unset SPAWN_GATE_BIN; gate_root=$1; gate_rust_bin) >"$2" 2>"$3"; }

# check_case <label> <want_rc> <want_out|-> <err_grep|-> <out> <err> <rc>
check_result() {
    assert_status "$1" "$2" "$7"
    if [ "$3" = - ]; then assert_empty "$1: no stdout" "$5"
    elif [ -n "$3" ]; then assert_eq "$1: stdout" "$(cat "$5" 2>/dev/null || true)" "$3"; fi
    if [ "$4" = - ]; then assert_empty "$1: no stderr" "$6"
    elif [ -n "$4" ]; then assert_grep "$1: stderr '$4'" "$4" "$6"; fi
}

# ---------------------------------------------------------------------------
# 1. gate_bin_strict truth table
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

if gate_bin_strict "$t1/regular-exec"; then ok "strict accepts absolute regular executable"
else bad "strict rejected absolute regular executable"; fi
for bad_entry in \
    "non-executable regular|$t1/regular-nonexec" \
    "directory|$t1/regular-dir" \
    "symlink to exec|$t1/symlink-to-exec" \
    "symlink to non-exec|$t1/symlink-to-nonexec" \
    "dangling symlink|$t1/symlink-to-missing" \
    "symlink to dir|$t1/symlink-to-dir" \
    "relative path|relative/path/spawn-gate" \
    "missing absolute|$t1/missing-absolute"; do
    lbl=${bad_entry%%|*}
    pth=${bad_entry#*|}
    if gate_bin_strict "$pth"; then bad "strict accepted $lbl"; else ok "strict rejects $lbl"; fi
done

# ---------------------------------------------------------------------------
# 2. SPAWN_GATE_BIN validation through gate_rust_bin
# ---------------------------------------------------------------------------
unset SPAWN_GATE_BIN CARGO_TARGET_DIR
po=$work/probe.out; pe=$work/probe.err
for row in \
    "strict regular|$t1/regular-exec|0|$t1/regular-exec|" \
    "symlink fails closed|$t1/symlink-to-exec|1|-|non-symlink" \
    "relative fails|relative/spawn-gate|1|-|must be an absolute path" \
    "missing fails|$t1/missing-absolute|1|-|non-symlink"; do
    IFS='|' read -r lbl val wrc wout werr <<EOF
$row
EOF
    rc=0; SPAWN_GATE_BIN=$val probe_resolver "$work/any-root" "$po" "$pe" || rc=$?
    check_result "SPAWN_GATE_BIN $lbl" "$wrc" "$wout" "$werr" "$po" "$pe" "$rc"
done

# ---------------------------------------------------------------------------
# 3. Immutable controller precedence over CARGO_TARGET_DIR
# ---------------------------------------------------------------------------
ctl=$work/controller; shared_ctl=$work/controller-shared-target
mk_exec "$ctl/bin/spawn-gate" "CONTROLLER-PACKAGED-GATE-BYTES"
printf '0123456789abcdef0123456789abcdef01234567\n' >"$ctl/.controller"
chmod 0444 -- "$ctl/.controller"
mk_exec "$shared_ctl/debug/spawn-gate" "SHARED-TARGET-SHADOW-BYTES"

rc=0; SPAWN_GATE_BIN='' CARGO_TARGET_DIR=$shared_ctl probe_resolver "$ctl" "$po" "$pe" || rc=$?
check_result "immutable controller resolves packaged bin" 0 "$ctl/bin/spawn-gate" "" "$po" "$pe" "$rc"
printf 'CONTROLLER-PACKAGED-GATE-BYTES\n' >"$work/expected-ctl-bytes"
assert_cmp "controller binary has packaged bytes" "$ctl/bin/spawn-gate" "$work/expected-ctl-bytes"

rm -f -- "$ctl/bin/spawn-gate"
ln -s -- "$shared_ctl/debug/spawn-gate" "$ctl/bin/spawn-gate"
rc=0; CARGO_TARGET_DIR=$shared_ctl probe_resolver "$ctl" "$po" "$pe" || rc=$?
check_result "immutable controller symlink bin fails closed" 1 - "immutable controller" "$po" "$pe" "$rc"
assert_not_grep "CARGO_TARGET_DIR never leaks on immutable error" "$shared_ctl" "$pe"

rm -f -- "$ctl/.controller" "$ctl/bin/spawn-gate"
mk_exec "$ctl/bin/spawn-gate" "CONTROLLER-PACKAGED-GATE-BYTES"
printf '0123456789abcdef0123456789abcdef01234567\n' >"$work/ctl-marker-target"
ln -s -- "$work/ctl-marker-target" "$ctl/.controller"
rc=0; CARGO_TARGET_DIR=$shared_ctl probe_resolver "$ctl" "$po" "$pe" || rc=$?
check_result "symlinked marker falls through to strict local bin" 0 "$ctl/bin/spawn-gate" "" "$po" "$pe" "$rc"

# ---------------------------------------------------------------------------
# 4-5b. Dev checkout: pinned fetcher, fetch failure, missing fetcher
# ---------------------------------------------------------------------------
dev=$work/dev-root; shared_dev=$work/dev-shared-target; fetched_dev=$dev/fetched/spawn-gate
mkdir -p "$dev/scripts/rsi"
printf '[workspace]\nmembers = []\n' >"$dev/Cargo.toml"
mk_exec "$shared_dev/debug/spawn-gate" "STALE-SHARED-TARGET-BYTES"
mk_exec "$fetched_dev" "VERIFIED-PINNED-RELEASE-BYTES"

fake_fetcher=$dev/scripts/rsi/gate-fetch.sh
cat >"$fake_fetcher" <<'EOF'
#!/bin/sh
printf 'gate-fetch %s\n' "$*" >>"$FAKE_FETCH_LOG"
[ "${FAKE_FETCH_FAIL:-}" = "1" ] && { echo "fake gate-fetch: simulated failure" >&2; exit 1; }
printf '%s\n' "$FAKE_FETCH_BIN"
EOF
chmod 0755 -- "$fake_fetcher"

export FAKE_FETCH_LOG="$work/fake-fetch.log" FAKE_FETCH_BIN="$fetched_dev" CARGO_TARGET_DIR="$shared_dev"
unset SPAWN_GATE_BIN
: >"$FAKE_FETCH_LOG"
rc=0; probe_resolver "$dev" "$po" "$pe" || rc=$?
check_result "dev resolver uses pinned fetcher" 0 "$fetched_dev" "" "$po" "$pe" "$rc"
assert_eq "fetcher recorded spawn-gate" "$(cat "$FAKE_FETCH_LOG")" "gate-fetch spawn-gate"
: >"$FAKE_FETCH_LOG"
rc=0; probe_resolver "$dev" "$po" "$pe" || rc=$?
check_result "second pinned-fetch resolution stable" 0 "$fetched_dev" "" "$po" "$pe" "$rc"
[ -s "$FAKE_FETCH_LOG" ] && ok "each resolution invokes fetcher" || bad "second resolution skipped fetcher"

export FAKE_FETCH_FAIL=1
rc=0; probe_resolver "$dev" "$po" "$pe" || rc=$?
check_result "failed pinned fetch fails closed" 1 - "pinned spawn-gate fetch failed" "$po" "$pe" "$rc"
unset FAKE_FETCH_FAIL
if [ -n "$saved_cargo_target_dir" ]; then export CARGO_TARGET_DIR="$saved_cargo_target_dir"; else unset CARGO_TARGET_DIR; fi

mv -- "$fake_fetcher" "$work/saved-gate-fetch.sh"
rc=0; CARGO_TARGET_DIR="$shared_dev" SPAWN_GATE_BIN='' probe_resolver "$dev" "$po" "$pe" || rc=$?
check_result "missing fetcher fails closed (status 3)" 3 - "pinned fetcher" "$po" "$pe" "$rc"

# ---------------------------------------------------------------------------
# 6-8. Manifest-less scan, gate_binary_sha256, real checkout smoke
# ---------------------------------------------------------------------------
scratch=$work/scratch-root; scan_target=$work/scan-target
mkdir -p "$scratch"
mk_exec "$scan_target/release/spawn-gate" "RELEASE-CANDIDATE-BYTES"
mk_exec "$scan_target/debug/spawn-gate" "DEBUG-CANDIDATE-BYTES"
rc=0; CARGO_TARGET_DIR=$scan_target probe_resolver "$scratch" "$po" "$pe" || rc=$?
check_result "manifest-less scan prefers release" 0 "$scan_target/release/spawn-gate" "" "$po" "$pe" "$rc"

mk_exec "$scratch/target/debug/spawn-gate" "LOCAL-TARGET-CANDIDATE-BYTES"
rc=0; CARGO_TARGET_DIR='' probe_resolver "$scratch" "$po" "$pe" || rc=$?
check_result "manifest-less scan falls back to gate_root/target/debug" 0 "$scratch/target/debug/spawn-gate" "" "$po" "$pe" "$rc"

rc=0; CARGO_TARGET_DIR=relative/target probe_resolver "$scratch" "$po" "$pe" || rc=$?
check_result "relative CARGO_TARGET_DIR fails" 1 - "CARGO_TARGET_DIR must be an absolute path" "$po" "$pe" "$rc"

sha_actual=$(gate_binary_sha256 "$t1/regular-exec")
sha_expected=$(sha256sum -- "$t1/regular-exec" | awk '{ print $1 }')
assert_eq "gate_binary_sha256 matches sha256sum (64-hex)" "$sha_actual:${#sha_actual}" "$sha_expected:64"

real_root=$(cd "$self_dir/../.." && pwd)
if [ -f "$real_root/Cargo.toml" ]; then
    rc=0; probe_clean_resolver "$real_root" "$po" "$pe" || rc=$?
    assert_status "real checkout gate_rust_bin resolves" 0 "$rc"
    real_bin=$(cat "$po" 2>/dev/null || true)
    if [ "$rc" = 0 ] && gate_bin_strict "$real_bin" && "$real_bin" --version >"$work/real-ver.out" 2>&1; then
        ok "real checkout spawn-gate strict & --version ok ($(head -n 1 "$work/real-ver.out"))"
    else bad "real checkout resolver/--version failed: $(cat "$pe" 2>/dev/null)"; fi
else
    ok "real-tree smoke skipped (no Cargo.toml at $real_root)"
fi

# ---------------------------------------------------------------------------
# 9. gate_pin_binary: private 0500 snapshot survives source mutation
# ---------------------------------------------------------------------------
pin_src=$work/pin-source/spawn-gate; pin_dir=$work/pin-dir
mk_exec "$pin_src" "PIN-SOURCE-ORIGINAL-BYTES"
printf 'PIN-SOURCE-ORIGINAL-BYTES\n' >"$work/pin-orig.exp"
pin_path=$(gate_pin_binary "$pin_src" "$pin_dir") || pin_path=""
assert_eq "gate_pin_binary prints <pin-dir>/spawn-gate" "$pin_path" "$pin_dir/spawn-gate"
gate_bin_strict "$pin_path" && ok "pinned copy is strict" || bad "pinned copy not strict"
assert_eq "pinned file mode 0500" "$(stat -c '%a' -- "$pin_path" 2>/dev/null || true)" "500"
assert_eq "pin dir mode 0700" "$(stat -c '%a' -- "$pin_dir" 2>/dev/null || true)" "700"
assert_cmp "pinned bytes match source" "$pin_path" "$work/pin-orig.exp"

printf 'PIN-SOURCE-MUTATED-AFTER-PIN-BYTES\n' >"$pin_src"; chmod 0755 -- "$pin_src"
printf 'PIN-SOURCE-MUTATED-AFTER-PIN-BYTES\n' >"$work/pin-mut.exp"
assert_cmp "source mutation leaves pinned copy unchanged" "$pin_path" "$work/pin-orig.exp"
pin_path2=$(gate_pin_binary "$pin_src" "$pin_dir") || pin_path2=""
assert_cmp "re-pin refreshes snapshot over 0500 file" "$pin_path2" "$work/pin-mut.exp"

rc=0; gate_pin_binary "$t1/regular-nonexec" "$work/pin-bad-dir" >/dev/null 2>&1 || rc=$?
if [ "$rc" -ne 0 ] && [ ! -e "$work/pin-bad-dir/spawn-gate" ]; then ok "gate_pin_binary rejects non-exec source"
else bad "gate_pin_binary accepted non-exec source (status=$rc)"; fi

# ---------------------------------------------------------------------------
# 10. Release verification, cache ancestry/inodes, offline & sandbox_once
# ---------------------------------------------------------------------------
release_root=$real_root
release_fetcher=$release_root/scripts/rsi/gate-fetch.sh
release_manifest=$release_root/deploy/gate/pin-manifest.json
release_bin=; release_version=; release_ready=1
if [ -x "$release_fetcher" ] && [ -f "$release_manifest" ]; then
    release_version=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1], encoding="utf-8"))["version"])' "$release_manifest")
    if [ -n "$saved_gate_bin" ] && "$release_fetcher" --verify-file spawn-gate "$saved_gate_bin" >/dev/null 2>&1; then
        release_bin=$saved_gate_bin
    else
        rc=0; release_bin=$(SPAWN_GATE_BIN= "$release_fetcher" spawn-gate 2>"$work/rel-fetch.err") || rc=$?
        [ "$rc" = 0 ] || { bad "release fetch failed: $(cat "$work/rel-fetch.err")"; release_ready=; }
    fi
else
    ok "release security regressions skipped (copied tree has no protected manifest)"
    release_ready=
fi

real_os=$(uname -s); real_arch=$(uname -m)
native_platform=; foreign_platform=; release_asset=spawn-gate-linux-x86_64
case "$real_os:$real_arch" in
    Linux:x86_64 | Linux:amd64) native_platform=linux-x86_64; foreign_platform=linux-aarch64; release_asset=spawn-gate-linux-x86_64 ;;
    Linux:aarch64 | Linux:arm64) native_platform=linux-aarch64; foreign_platform=linux-x86_64; release_asset=spawn-gate-linux-aarch64 ;;
esac

if [ -n "$release_ready" ]; then
    rc=0; "$release_fetcher" --verify-file spawn-gate "$release_bin" >"$po" 2>"$pe" || rc=$?
    assert_status "real release passes --verify-file" 0 "$rc"
    [ "$rc" = 0 ] || release_ready=
fi

if [ -n "$release_ready" ]; then
    copied_rel=$work/copied-release; cp -- "$release_bin" "$copied_rel"; chmod 0755 -- "$copied_rel"
    printf 'post-copy-tamper\n' >>"$copied_rel"
    rc=0; "$release_fetcher" --verify-file spawn-gate "$copied_rel" >"$po" 2>"$pe" || rc=$?
    check_result "tampered release fails --verify-file" 1 "" "pinned size and SHA-256" "$po" "$pe" "$rc"

    rc=0; (unset SPAWN_GATE_BIN; gate_root=$release_root; gate_pin_binary "$release_bin" "$work/rel-pin") >"$po" 2>"$pe" || rc=$?
    assert_status "gate_pin_binary verifies private release copy" 0 "$rc"
    assert_cmp "verified private pin matches release" "$release_bin" "$(cat "$po" 2>/dev/null || true)"

    mkdir -p "$work/install-parent" "$work/existing-dir"
    install_dest=$work/install-parent/spawn-gate
    rc=0; installed=$(SPAWN_GATE_BIN=$release_bin "$release_fetcher" --install-to spawn-gate "$install_dest" 2>"$pe") || rc=$?
    assert_status "--install-to stages verified release" 0 "$rc"
    assert_eq "--install-to prints dest" "$installed" "$install_dest"
    assert_cmp "--install-to bytes match" "$release_bin" "$install_dest"

    ln -s -- "$work/existing-dir" "$work/existing-link"
    release_bin_name=$(basename "$release_bin")
    for dest_case in "existing dir|$work/existing-dir" "symlink-to-dir|$work/existing-link"; do
        lbl=${dest_case%%|*}; dst=${dest_case#*|}
        rc=0; SPAWN_GATE_BIN=$release_bin "$release_fetcher" --install-to spawn-gate "$dst" >"$po" 2>"$pe" || rc=$?
        assert_status "--install-to rejects $lbl" 1 "$rc"
        if [ ! -e "$work/existing-dir/$release_asset" ] && [ ! -e "$work/existing-dir/$release_bin_name" ]; then
            ok "--install-to $lbl never descends into dir"
        else bad "--install-to $lbl descended into dir"; fi
    done

    # Cache safety failure matrix
    mkdir -p "$cache_work/unsafe-parent"; set_mode "$cache_work/unsafe-parent" 0777
    mkdir -p "$cache_work/real-cache"; ln -s -- "$cache_work/real-cache" "$cache_work/linked-cache"
    mkdir -p "$cache_work/dir-dest/$release_version/$release_asset"; chmod 0700 "$cache_work/dir-dest/$release_version"
    mkdir -p "$cache_work/link-dest/$release_version"; chmod 0700 "$cache_work/link-dest/$release_version"
    ln -s -- "$work/existing-dir" "$cache_work/link-dest/$release_version/$release_asset"
    mkdir -p "$cache_work/final-1777/$release_version"; set_mode "$cache_work/final-1777/$release_version" 1777
    mkdir -p "$cache_work/final-0777/$release_version"; set_mode "$cache_work/final-0777/$release_version" 0777
    mkdir -p "$cache_work/writable-asset/$release_version"; chmod 0700 "$cache_work/writable-asset/$release_version"
    cp -- "$release_bin" "$cache_work/writable-asset/$release_version/$release_asset"
    set_mode "$cache_work/writable-asset/$release_version/$release_asset" 0666
    mkdir -p "$cache_work/hardlink-asset/$release_version"; chmod 0700 "$cache_work/hardlink-asset/$release_version"
    cp -- "$release_bin" "$cache_work/hardlink-asset/$release_version/$release_asset"
    chmod 0755 "$cache_work/hardlink-asset/$release_version/$release_asset"
    ln -- "$cache_work/hardlink-asset/$release_version/$release_asset" "$cache_work/hardlink-asset/$release_version/second-link"

    for ccase in \
        "writable non-sticky ancestor|$cache_work/unsafe-parent/cache|group/other-writable and non-sticky" \
        "symlinked cache component|$cache_work/linked-cache|not a real directory" \
        "directory asset dest|$cache_work/dir-dest|must not be a directory or symlink" \
        "symlink asset dest|$cache_work/link-dest|must not be a directory or symlink" \
        "1777 final cache dir|$cache_work/final-1777|must already be mode 0700" \
        "0777 final cache dir|$cache_work/final-0777|must already be mode 0700" \
        "writable cached asset|$cache_work/writable-asset|cached asset is group/other-writable" \
        "multiply-hardlinked asset|$cache_work/hardlink-asset|exactly one hard link"; do
        IFS='|' read -r lbl cpath werr <<EOF
$ccase
EOF
        rc=0; SPAWN_GATE_BIN= SPAWN_GATE_CACHE=$cpath "$release_fetcher" spawn-gate >"$po" 2>"$pe" || rc=$?
        check_result "cache safety: $lbl" 1 "" "$werr" "$po" "$pe" "$rc"
    done

    if [ -z "${SPAWN_GATE_BIN_TEST_NESTED-}" ]; then
        offline=$work/offline-nested-gate
        mkdir -p "$offline/tree/scripts/rsi" "$offline/tree/rsi/scenarios" \
            "$offline/tree/deploy/gate" "$offline/home" "$offline/tmp"
        cp -- "$release_fetcher" "$offline/tree/scripts/rsi/"
        cp -- "$release_root/rsi/scenarios/check-test-gate.sh" "$offline/tree/rsi/scenarios/"
        cp -- "$release_manifest" "$offline/tree/deploy/gate/"
        cat >"$offline/tree/scripts/rsi/test-gate.sh" <<'EOF'
#!/bin/sh
set -eu
[ -n "${SPAWN_GATE_TEST_MARKER:-}" ] || exit 80
[ ! -e "$SPAWN_GATE_CACHE" ] || { echo "cold cache created" >&2; exit 81; }
cmp -s -- "$SPAWN_GATE_BIN" "$SPAWN_GATE_HOST_BIN" || { echo "pin mismatch" >&2; exit 82; }
printf 'offline-ok\n' >"$SPAWN_GATE_TEST_MARKER"
EOF
        rc=0
        HOME=$offline/home SPAWN_GATE_BIN=$release_bin SPAWN_GATE_CACHE=$offline/cold-cache \
            SPAWN_GATE_TEST_TMPDIR=$offline/tmp SPAWN_GATE_TEST_MARKER=$offline/success \
            SPAWN_GATE_HOST_BIN=$release_bin \
            bwrap --dev-bind / / --ro-bind "$release_bin" "$release_bin" \
            --unshare-net --die-with-parent --chdir "$offline/tree" \
            sh rsi/scenarios/check-test-gate.sh >"$po" 2>"$pe" || rc=$?
        assert_status "check-test-gate succeeds offline with host pin" 0 "$rc"
        assert_eq "offline nested probe marker" "$(cat "$offline/success" 2>/dev/null || true)" "offline-ok"
        [ ! -e "$offline/cold-cache" ] && ok "offline nested probe left cache cold" || bad "cold cache created"

        mk_exec "$offline/tampered-gate" "not the pinned release"
        for bad_host in "tampered|$offline/tampered-gate" "missing|$offline/missing-gate"; do
            lbl=${bad_host%%|*}; binp=${bad_host#*|}
            rc=0
            (cd "$offline/tree" && HOME=$offline/home SPAWN_GATE_BIN=$binp \
                SPAWN_GATE_CACHE=$offline/$lbl-cache SPAWN_GATE_TEST_TMPDIR=$offline/tmp \
                SPAWN_GATE_TEST_MARKER=$offline/$lbl-ok sh rsi/scenarios/check-test-gate.sh) >"$po" 2>"$pe" || rc=$?
            if [ "$rc" -ne 0 ] && [ ! -e "$offline/$lbl-ok" ]; then ok "check-test-gate rejects $lbl host binary"
            else bad "check-test-gate accepted $lbl host binary (rc=$rc)"; fi
        done

        # Old-controller offline rollout boundary
        old_roll=$work/old-controller-rollout
        old_stale=$old_roll/stale-bin; old_trusted=$old_roll/trusted-bin; old_planted=$offline/tree/planted-bin
        mkdir -p "$old_stale" "$old_trusted" "$old_planted" "$old_roll/empty-tmp"
        mk_exec "$old_stale/spawn-gate" "stale non-release gate"
        cp -- "$release_bin" "$old_trusted/spawn-gate"; chmod 0755 "$old_trusted/spawn-gate"
        cp -- "$release_bin" "$old_planted/spawn-gate"; chmod 0755 "$old_planted/spawn-gate"
        run_old_rollout() {
            bwrap --ro-bind / / --dev /dev --proc /proc \
                --bind "$old_roll/empty-tmp" /tmp --tmpfs /run \
                --unshare-net --die-with-parent --tmpfs "$offline/home" \
                --ro-bind "$old_stale" "$old_stale" --ro-bind "$old_trusted" "$old_trusted" \
                --bind "$offline/tree" "$offline/tree" --chdir "$offline/tree" --clearenv \
                --setenv HOME "$offline/home" --setenv PATH "$1" --setenv TMPDIR /tmp \
                --setenv SPAWN_GATE_SANDBOX 1 --setenv SPAWN_GATE_CACHE /tmp/old-cold \
                --setenv SPAWN_GATE_TEST_MARKER "$2" --setenv SPAWN_GATE_HOST_BIN "$old_trusted/spawn-gate" \
                sh rsi/scenarios/check-test-gate.sh
        }
        bwrap_dir=$(dirname "$(command -v bwrap)")
        rc=0; run_old_rollout "$old_stale:$old_trusted:$bwrap_dir:/usr/bin:/bin" old-ok >"$po" 2>"$pe" || rc=$?
        assert_status "old-controller offline rollout finds verified PATH release" 0 "$rc"
        assert_eq "old-controller rollout marker" "$(cat "$offline/tree/old-ok" 2>/dev/null || true)" "offline-ok"

        for ocase in "tampered|$old_stale" "candidate-planted|$old_planted"; do
            lbl=${ocase%%|*}; pdir=${ocase#*|}
            rc=0; run_old_rollout "$pdir:$bwrap_dir:/usr/bin:/bin" "old-$lbl" >"$po" 2>"$pe" || rc=$?
            if [ "$rc" -ne 0 ] && [ ! -e "$offline/tree/old-$lbl" ] &&
                grep -Fq 'offline old-controller sandbox' "$pe" && ! grep -Fq 'curl download failed' "$pe"; then
                ok "old-controller sandbox rejects $lbl PATH gate offline"
            else bad "old-controller $lbl did not fail closed: $(cat "$pe")"; fi
        done

        # Real production sandbox_once extracted from gate.sh
        p_home=$work/prod-home; p_tmp=$p_home/test-gate/tmp; p_pin=$p_tmp/pin
        p_work=$work/prod-work; p_tree=$work/prod-tree
        mkdir -p "$p_pin" "$p_work/base-cache" "$p_tree/scripts/rsi" "$p_tree/rsi/scenarios" "$p_tree/deploy/gate"
        cp -- "$release_bin" "$p_pin/spawn-gate"; chmod 0500 "$p_pin/spawn-gate"
        cp -- "$release_fetcher" "$release_root/scripts/rsi/gate-bin.sh" "$release_root/scripts/rsi/test-gate-bin.sh" "$p_tree/scripts/rsi/"
        cp -- "$release_root/rsi/scenarios/check-test-gate.sh" "$p_tree/rsi/scenarios/"
        cp -- "$release_manifest" "$p_tree/deploy/gate/"
        : >"$p_work/gitconfig"; printf '#!/usr/bin/python3\n' >"$p_work/empty-locations.py"
        cat >"$p_tree/scripts/rsi/test-gate.sh" <<'EOF'
#!/bin/sh
set -eu
[ "$SPAWN_GATE_BIN" = "$HOME/test-gate/bin/spawn-gate" ] || exit 83
[ -f /tmp/spawn-gate-pin/spawn-gate ] && [ -x /tmp/spawn-gate-pin/spawn-gate ] || exit 84
cmp -s -- "$SPAWN_GATE_BIN" /tmp/spawn-gate-pin/spawn-gate || exit 85
"$SPAWN_GATE_BIN" --version >/dev/null || exit 86
SPAWN_GATE_BIN_TEST_NESTED=1 sh "$(dirname "$0")/test-gate-bin.sh"
printf 'production-sandbox-ok\n' >"$PWD/production-sandbox-success"
EOF
        awk '/^sandbox_once\(\) \{$/ { c=1 } c { print } c && /^\}$/ { exit }' \
            "$release_root/scripts/rsi/gate.sh" >"$old_roll/sandbox-once.sh"
        rc=0
        (
            HOME=$p_home TMPDIR=$p_tmp SPAWN_GATE_BIN=$p_pin/spawn-gate work=$p_work cargo_home=$p_work/cargo-home \
            base_cache=$p_work/base-cache solved_base= SPAWN_GATE_VERDICT= hidden_path_dirs= home_binds= home_links= \
            scenarios=$p_tree/rsi/scenarios scenario= db_socket= sandbox_db_socket= sandbox_db_url= socket_masks= \
            SPAWN_GATE_TEST_HOLD= sandbox_hold_here= LANG=C RUSTUP_HOME= SUPPLY_PA_DEPS=
            . "$old_roll/sandbox-once.sh"
            sandbox_once "$p_tree" sh rsi/scenarios/check-test-gate.sh
        ) >"$po" 2>"$pe" || rc=$?
        assert_status "production sandbox_once preserves pin with TMPDIR below HOME" 0 "$rc"
        assert_eq "production sandbox_once marker" "$(cat "$p_tree/production-sandbox-success" 2>/dev/null || true)" "production-sandbox-ok"
    fi
fi

# ---------------------------------------------------------------------------
# 11. Multi-arch gate slots, gate_host_platform, --platform, bwrap forwarding
# ---------------------------------------------------------------------------
b11_hp=
case "$real_os:$real_arch" in
    Linux:x86_64 | Linux:aarch64 | Linux:arm64)
        b11_hp=$(gate_host_platform)
        case "$b11_hp" in linux-x86_64 | linux-aarch64) ok "gate_host_platform maps kernel to $b11_hp" ;;
            *) bad "gate_host_platform unexpected '$b11_hp'" ;; esac ;;
    *) rc=0; gate_host_platform >"$po" 2>"$pe" || rc=$?; assert_status "unsupported real host rejected" 1 "$rc" ;;
esac

fake_uname_dir=$work/b11-uname
mkdir -p "$fake_uname_dir"
cat >"$fake_uname_dir/uname" <<'EOF'
#!/bin/sh
case "$1" in -s) printf '%s\n' "$B11_FAKE_OS" ;; *) printf '%s\n' "$B11_FAKE_ARCH" ;; esac
EOF
chmod 0755 "$fake_uname_dir/uname"
for row in \
    "x86_64|Linux|x86_64|0|linux-x86_64|" \
    "aarch64|Linux|aarch64|0|linux-aarch64|" \
    "arm64|Linux|arm64|0|linux-aarch64|" \
    "darwin|Darwin|x86_64|1|-|unsupported operating system: Darwin" \
    "riscv64|Linux|riscv64|1|-|unsupported Linux architecture: riscv64"; do
    IFS='|' read -r lbl fos farch wrc wout werr <<EOF
$row
EOF
    rc=0
    (export PATH="$fake_uname_dir:$PATH" B11_FAKE_OS="$fos" B11_FAKE_ARCH="$farch"; gate_host_platform) >"$po" 2>"$pe" || rc=$?
    check_result "gate_host_platform fake $lbl" "$wrc" "$wout" "$werr" "$po" "$pe" "$rc"
done

# 11.2 gate_packaged_resolve truth table
sdir=$work/b11-slots
mk_exec "$sdir/full/bin/spawn-gate" 'legacy-marker'
mk_exec "$sdir/full/bin/spawn-gate-linux-x86_64" 'x86-marker'
mk_exec "$sdir/full/bin/spawn-gate-linux-aarch64" 'arm-marker'
mk_exec "$sdir/legacy-only/bin/spawn-gate" 'legacy-only'
mk_exec "$sdir/arm-only/bin/spawn-gate-linux-aarch64" 'arm-only'
mk_exec "$sdir/bad-symlink/bin/spawn-gate" 'legacy-strict'
ln -s -- "$sdir/bad-symlink/bin/spawn-gate" "$sdir/bad-symlink/bin/spawn-gate-linux-x86_64"
mk_exec "$sdir/bad-mode/bin/spawn-gate" 'legacy-strict'
printf 'nonexec\n' >"$sdir/bad-mode/bin/spawn-gate-linux-x86_64"; chmod 0644 "$sdir/bad-mode/bin/spawn-gate-linux-x86_64"
mk_exec "$sdir/mixed-bad-arm/bin/spawn-gate" 'legacy-strict'
mk_exec "$sdir/mixed-bad-arm/bin/spawn-gate-linux-x86_64" 'x86-strict'
ln -s -- /etc/hosts "$sdir/mixed-bad-arm/bin/spawn-gate-linux-aarch64"
mkdir -p "$sdir/empty/bin" "$sdir/legacy-symlink/bin"
mk_exec "$sdir/legacy-symlink/bin/spawn-gate-target" 'legacy-target'
ln -s -- "$sdir/legacy-symlink/bin/spawn-gate-target" "$sdir/legacy-symlink/bin/spawn-gate"

for row in \
    "full-x86|$sdir/full|linux-x86_64|bin/spawn-gate-linux-x86_64|-" \
    "full-arm|$sdir/full|linux-aarch64|bin/spawn-gate-linux-aarch64|-" \
    "legacy-only|$sdir/legacy-only|linux-x86_64|bin/spawn-gate|-" \
    "arm-only-arm|$sdir/arm-only|linux-aarch64|bin/spawn-gate-linux-aarch64|-" \
    "arm-only-x86|$sdir/arm-only|linux-x86_64|-|-" \
    "bad-symlink|$sdir/bad-symlink|linux-x86_64|-|bin/spawn-gate-linux-x86_64" \
    "bad-mode|$sdir/bad-mode|linux-x86_64|-|bin/spawn-gate-linux-x86_64" \
    "mixed-bad-arm|$sdir/mixed-bad-arm|linux-aarch64|-|bin/spawn-gate-linux-aarch64" \
    "empty|$sdir/empty|linux-x86_64|-|-" \
    "legacy-symlink|$sdir/legacy-symlink|linux-x86_64|-|-"; do
    IFS='|' read -r lbl tree plat wrel wbad <<EOF
$row
EOF
    gate_packaged_path=; gate_packaged_slot_bad=; rc=0
    gate_packaged_resolve "$tree" "$plat" || rc=$?
    if [ "$wrel" != - ]; then
        assert_status "packaged_resolve $lbl" 0 "$rc"
        assert_eq "packaged_resolve $lbl path" "$gate_packaged_path" "$tree/$wrel"
        assert_eq "packaged_resolve $lbl no bad slot" "$gate_packaged_slot_bad" ""
    else
        assert_status "packaged_resolve $lbl fails" 1 "$rc"
        assert_eq "packaged_resolve $lbl empty path" "$gate_packaged_path" ""
        want_bad=""; [ "$wbad" != - ] && want_bad="$tree/$wbad"
        assert_eq "packaged_resolve $lbl bad slot" "$gate_packaged_slot_bad" "$want_bad"
    fi
done

# 11.3 gate_rust_bin wiring through packaged shapes
if [ -n "$b11_hp" ]; then
    hp_slot=bin/spawn-gate-$b11_hp
    other_hp=linux-aarch64; [ "$b11_hp" = linux-aarch64 ] && other_hp=linux-x86_64

    mk_exec "$work/b11-imm-bad/bin/spawn-gate" 'imm-legacy'
    ln -s -- "$work/b11-imm-bad/bin/spawn-gate" "$work/b11-imm-bad/$hp_slot"
    : >"$work/b11-imm-bad/.controller"
    rc=0; probe_clean_resolver "$work/b11-imm-bad" "$po" "$pe" || rc=$?
    check_result "immutable non-strict host slot fails" 1 - "non-strict host-arch slot" "$po" "$pe" "$rc"

    mk_exec "$work/b11-pack-bad/bin/spawn-gate" 'pack-legacy'
    printf 'noexec\n' >"$work/b11-pack-bad/$hp_slot"; chmod 0644 "$work/b11-pack-bad/$hp_slot"
    rc=0; probe_clean_resolver "$work/b11-pack-bad" "$po" "$pe" || rc=$?
    check_result "unpacked non-strict host slot fails" 1 - "refusing to fall back to the legacy slot" "$po" "$pe" "$rc"

    for shape in imm-ok pack-ok; do
        mk_exec "$work/b11-$shape/bin/spawn-gate" 'legacy-never'
        mk_exec "$work/b11-$shape/$hp_slot" "host-$shape"
        mk_exec "$work/b11-$shape/bin/spawn-gate-$other_hp" "other-$shape"
        [ "$shape" = imm-ok ] && : >"$work/b11-$shape/.controller"
        rc=0; probe_clean_resolver "$work/b11-$shape" "$po" "$pe" || rc=$?
        check_result "$shape resolves host slot" 0 "$work/b11-$shape/$hp_slot" "" "$po" "$pe" "$rc"
    done

    mk_exec "$work/b11-imm-legacy/bin/spawn-gate" 'imm-legacy-only'; : >"$work/b11-imm-legacy/.controller"
    rc=0; probe_clean_resolver "$work/b11-imm-legacy" "$po" "$pe" || rc=$?
    check_result "immutable legacy-only resolves legacy" 0 "$work/b11-imm-legacy/bin/spawn-gate" "" "$po" "$pe" "$rc"
fi
mkdir -p "$work/b11-scan-empty"
rc=0; probe_clean_resolver "$work/b11-scan-empty" "$po" "$pe" || rc=$?
check_result "manifest-less empty fails closed" 1 - "no trusted spawn-gate binary under" "$po" "$pe" "$rc"

# 11.4 gate-fetch --platform contract
if [ -n "$release_ready" ]; then
    rc=0; "$release_fetcher" --platform darwin --verify-file spawn-gate "$release_bin" >"$po" 2>"$pe" || rc=$?
    check_result "--platform space invalid" 1 "" "--platform must be one of: linux-x86_64 linux-aarch64 (got: darwin)" "$po" "$pe" "$rc"
    rc=0; "$release_fetcher" --platform=linux-ppc64le --verify-file spawn-gate "$release_bin" >"$po" 2>"$pe" || rc=$?
    check_result "--platform= invalid" 1 "" "--platform must be one of: linux-x86_64 linux-aarch64 (got: linux-ppc64le)" "$po" "$pe" "$rc"
    rc=0; "$release_fetcher" --platform >"$po" 2>"$pe" || rc=$?
    check_result "--platform missing value" 2 "" "usage: gate-fetch.sh" "$po" "$pe" "$rc"

    if [ -n "$native_platform" ]; then
        rc=0; "$release_fetcher" --platform "$native_platform" --verify-file spawn-gate "$release_bin" >"$po" 2>"$pe" || rc=$?
        assert_status "--platform $native_platform verifies host pin" 0 "$rc"
        rc=0; "$release_fetcher" --platform="$native_platform" --verify-file spawn-gate "$release_bin" >"$po" 2>"$pe" || rc=$?
        assert_status "--platform=$native_platform equals verifies" 0 "$rc"
        rc=0; "$release_fetcher" --platform "$foreign_platform" --verify-file spawn-gate "$release_bin" >"$po" 2>"$pe" || rc=$?
        check_result "cross-arch --platform fails pin" 1 "" "does not match the pinned size and SHA-256" "$po" "$pe" "$rc"

        mk_exec "$work/b11-fake-ov/spawn-gate" 'not pinned release'
        mkdir -p "$work/b11-pinstall" "$cache_work/b11-seed/$release_version"
        chmod 0700 "$cache_work/b11-seed/$release_version"
        cp -- "$release_bin" "$cache_work/b11-seed/$release_version/spawn-gate-$native_platform"
        chmod 0755 "$cache_work/b11-seed/$release_version/spawn-gate-$native_platform"
        rc=0; SPAWN_GATE_BIN=$work/b11-fake-ov/spawn-gate SPAWN_GATE_CACHE=$cache_work/b11-seed \
            "$release_fetcher" --platform "$native_platform" --install-to spawn-gate "$work/b11-pinstall/spawn-gate" >"$po" 2>"$pe" || rc=$?
        check_result "--platform install ignores SPAWN_GATE_BIN" 0 "$work/b11-pinstall/spawn-gate" "" "$po" "$pe" "$rc"
        assert_cmp "--platform install uses pinned cache bytes" "$work/b11-pinstall/spawn-gate" "$release_bin"

        rc=0; SPAWN_GATE_BIN=$work/b11-fake-ov/spawn-gate \
            "$release_fetcher" --install-to spawn-gate "$work/b11-pinstall/contrast" >"$po" 2>"$pe" || rc=$?
        check_result "bare install validates SPAWN_GATE_BIN" 1 "" "spawn-gate override does not match the pinned release" "$po" "$pe" "$rc"
    fi
fi

# 11.5 bwrap nested factory boundary (positive & negative)
if [ -z "${SPAWN_GATE_BIN_TEST_NESTED-}" ] && command -v bwrap >/dev/null 2>&1 && [ -n "$release_ready" ]; then
    bw=$work/b11-bwrap
    mkdir -p "$bw/pos/home" "$bw/pos/pin" "$bw/pos/tree" \
        "$bw/neg/home" "$bw/neg/empty-tmp" "$bw/neg/tree/scripts/rsi" "$bw/neg/tree/deploy/gate"
    cp -- "$release_bin" "$bw/pos/pin/spawn-gate"; chmod 0755 "$bw/pos/pin/spawn-gate"
    cat >"$bw/pos-probe.sh" <<'EOF'
#!/bin/sh
set -eu
. "$B11_GATE_LIB"; gate_root=$B11_TREE; resolved=$(gate_rust_bin)
[ "$resolved" = "$SPAWN_GATE_BIN" ] || exit 90
printf 'resolved=%s\nversion=%s\nb11-positive-ok\n' "$resolved" "$("$resolved" --version)" >"$B11_MARKER"
EOF
    chmod 0755 "$bw/pos-probe.sh"
    rc=0
    bwrap --dev-bind / / --unshare-net --die-with-parent --tmpfs "$bw/pos/home" --clearenv \
        --setenv PATH /usr/local/bin:/usr/bin:/bin --setenv HOME "$bw/pos/home" --setenv TMPDIR /tmp \
        --setenv SPAWN_GATE_BIN "$bw/pos/pin/spawn-gate" --setenv B11_GATE_LIB "$self_dir/gate-bin.sh" \
        --setenv B11_TREE "$bw/pos/tree" --setenv B11_MARKER "$bw/pos/marker" \
        sh "$bw/pos-probe.sh" >"$po" 2>"$pe" || rc=$?
    assert_status "bwrap positive SPAWN_GATE_BIN probe" 0 "$rc"
    assert_grep "bwrap positive marker" "b11-positive-ok" "$bw/pos/marker"

    cp -- "$release_fetcher" "$bw/neg/tree/scripts/rsi/gate-fetch.sh"; chmod 0755 "$bw/neg/tree/scripts/rsi/gate-fetch.sh"
    cp -- "$release_manifest" "$bw/neg/tree/deploy/gate/pin-manifest.json"
    printf '[package]\nname = "b11-neg"\nversion = "0.1.0"\n' >"$bw/neg/tree/Cargo.toml"
    cat >"$bw/neg-probe.sh" <<'EOF'
#!/bin/sh
set -eu
. "$B11_GATE_LIB"; gate_root=$B11_NEG_TREE; rc=0
gate_rust_bin 2>"$B11_RESOLVER_ERR" || rc=$?
printf '%s\n' "$rc" >"$B11_RC_MARKER"
EOF
    chmod 0755 "$bw/neg-probe.sh"
    rc=0
    bwrap --dev-bind / / --bind "$bw/neg/empty-tmp" /tmp --bind "$bw/neg" "$bw/neg" \
        --bind "$bw/neg-probe.sh" "$bw/neg-probe.sh" --ro-bind "$self_dir/gate-bin.sh" "$self_dir/gate-bin.sh" \
        --tmpfs "$bw/neg/home" --unshare-net --die-with-parent --clearenv \
        --setenv PATH /usr/local/bin:/usr/bin:/bin --setenv HOME "$bw/neg/home" --setenv TMPDIR /tmp \
        --setenv SPAWN_GATE_CACHE /tmp/b11-cold-cache --unsetenv SPAWN_GATE_BIN \
        --setenv B11_GATE_LIB "$self_dir/gate-bin.sh" --setenv B11_NEG_TREE "$bw/neg/tree" \
        --setenv B11_RESOLVER_ERR "$bw/neg/resolver.err" --setenv B11_RC_MARKER "$bw/neg/rc.marker" \
        sh "$bw/neg-probe.sh" >"$po" 2>"$pe" || rc=$?
    assert_status "bwrap negative probe completes" 0 "$rc"
    assert_eq "bwrap negative resolver rc=1" "$(cat "$bw/neg/rc.marker" 2>/dev/null || true)" "1"
    assert_grep "bwrap negative pinned-fetch error" "pinned spawn-gate fetch failed" "$bw/neg/resolver.err"
    assert_empty "bwrap negative prints no path" "$po"
fi

# ---------------------------------------------------------------------------
# 12. Unsupported host (P2#6) & named-slot evidence/pin enforcement (P1#1)
# ---------------------------------------------------------------------------
s12_unsup_probe() {
    rc=0
    PATH="$fake_uname_dir:/usr/local/bin:/usr/bin:/bin" B11_FAKE_OS=Linux B11_FAKE_ARCH=armv7l \
        sh -c 'set -eu; . "$1"; unset SPAWN_GATE_BIN; gate_root=$2; gate_rust_bin' \
        sh "$self_dir/gate-bin.sh" "$2" >"$po" 2>"$pe" || rc=$?
    want_out="-"; [ "$4" != - ] && want_out="$2/$4"
    check_result "P2#6 unsup $1" "$3" "$want_out" "$5" "$po" "$pe" "$rc"
    assert_not_grep "P2#6 unsup $1 no set -u abort" "parameter not set" "$pe"
}
mk_exec "$work/s12-imm/bin/spawn-gate" 's12-imm'; : >"$work/s12-imm/.controller"
mk_exec "$work/s12-pack/bin/spawn-gate" 's12-pack'
mkdir -p "$work/s12-empty"
mk_exec "$work/s12-ev/bin/spawn-gate-linux-x86_64" 's12-named'
mk_exec "$work/s12-ev/target/release/spawn-gate" 's12-decoy'

s12_unsup_probe imm-legacy "$work/s12-imm" 0 bin/spawn-gate -
s12_unsup_probe pack-legacy "$work/s12-pack" 0 bin/spawn-gate -
s12_unsup_probe empty "$work/s12-empty" 1 - 'no trusted spawn-gate binary under'
s12_unsup_probe named-ev "$work/s12-ev" 1 - 'carries named arch slots but no trusted host slot or legacy gate'

s12_for=${foreign_platform:-linux-x86_64}
mk_exec "$work/s12-ev-real/bin/spawn-gate-$s12_for" 'foreign-slot'
mk_exec "$work/s12-ev-real/target/release/spawn-gate" 'dev-decoy'
rc=0; probe_clean_resolver "$work/s12-ev-real" "$po" "$pe" || rc=$?
check_result "P1#1 real-kernel foreign-only fails closed" 1 - "refusing to fall through to a target/ scan" "$po" "$pe" "$rc"

if [ -n "$release_ready" ] && [ -n "$native_platform" ]; then
    mkdir -p "$work/s12-src" "$work/s12-noman" "$work/s12-nofetch/deploy/gate"
    cp -- "$release_bin" "$work/s12-src/spawn-gate-$native_platform"; chmod 0755 "$work/s12-src/spawn-gate-$native_platform"
    cp -- "$release_bin" "$work/s12-src/tamper-$native_platform"; chmod 0755 "$work/s12-src/tamper-$native_platform"
    printf 'tamper\n' >>"$work/s12-src/tamper-$native_platform"
    mv "$work/s12-src/tamper-$native_platform" "$work/s12-src/t-dir-tmp"
    mkdir -p "$work/s12-tdir"; mv "$work/s12-src/t-dir-tmp" "$work/s12-tdir/spawn-gate-$native_platform"
    cp -- "$release_manifest" "$work/s12-nofetch/deploy/gate/pin-manifest.json"

    rc=0; (unset SPAWN_GATE_BIN; gate_root=$release_root; gate_pin_binary "$work/s12-src/spawn-gate-$native_platform" "$work/s12-pin-ok") >"$po" 2>"$pe" || rc=$?
    check_result "P1#1 named pin ok" 0 "$work/s12-pin-ok/spawn-gate" "" "$po" "$pe" "$rc"
    assert_cmp "P1#1 named pin matches release" "$work/s12-pin-ok/spawn-gate" "$release_bin"

    rc=0; (unset SPAWN_GATE_BIN; gate_root=$release_root; gate_pin_binary "$work/s12-tdir/spawn-gate-$native_platform" "$work/s12-pin-bad") >"$po" 2>"$pe" || rc=$?
    check_result "P1#1 tampered named pin fails" 1 - "copied $native_platform named slot bytes do not match" "$po" "$pe" "$rc"

    rc=0; (unset SPAWN_GATE_BIN; gate_root=$work/s12-noman; gate_pin_binary "$work/s12-src/spawn-gate-$native_platform" "$work/s12-pin-nm") >"$po" 2>"$pe" || rc=$?
    check_result "P1#1 named pin without manifest fails" 1 - "requires the regular pin manifest" "$po" "$pe" "$rc"

    rc=0; (unset SPAWN_GATE_BIN; gate_root=$work/s12-nofetch; gate_pin_binary "$work/s12-src/spawn-gate-$native_platform" "$work/s12-pin-nf") >"$po" 2>"$pe" || rc=$?
    check_result "P1#1 named pin without fetcher fails" 1 - "regular executable release fetcher" "$po" "$pe" "$rc"
fi

# ---------------------------------------------------------------------------
# 13-14. Legacy fallback pin verification (P1#2) & unconditional manifest guard (#534)
# ---------------------------------------------------------------------------
plant_stub_fetcher() {
    mkdir -p "$1/scripts/rsi"
    cat >"$1/scripts/rsi/gate-fetch.sh" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$STUB_CALL_LOG"
EOF
    chmod 0755 "$1/scripts/rsi/gate-fetch.sh"
}
run_pin_case() {
    # run_pin_case <tree> <src> <pin_dir> <override 0|1>
    rc=0
    (
        if [ "$4" = 1 ]; then SPAWN_GATE_BIN=$2; else unset SPAWN_GATE_BIN; fi
        # shellcheck disable=SC2034
        gate_root=$1
        gate_pin_binary "$2" "$3"
    ) >"$po" 2>"$pe" || rc=$?
}

printf '{"repo":"thinkseek/spawn-gate"}\n' >"$work/stub-manifest-target.json"
for row in \
    "S13#1 named-slot no manifest|1|none|0|1|-|carries named gate slots but no regular pin manifest|empty" \
    "S13#2 named-slot symlink manifest|1|symlink|0|1|-|symlink or non-regular file|empty" \
    "S13#3 zero-slot symlink manifest|0|symlink|0|1|-|symlink or non-regular file|empty" \
    "S13#4 zero-slot no manifest carve-out|0|none|0|0|PIN||empty" \
    "S13#5 named-slot regular manifest|1|regular|0|0|PIN||verify" \
    "S14 symlink manifest ov=0|0|symlink|0|1|-|symlink or non-regular file|empty" \
    "S14 symlink manifest ov=1|0|symlink|1|1|-|symlink or non-regular file|empty" \
    "S14 dir manifest ov=0|0|dir|0|1|-|symlink or non-regular file|empty" \
    "S14 dir manifest ov=1|0|dir|1|1|-|symlink or non-regular file|empty" \
    "S14 regular manifest ov=1 exempt|0|regular|1|0|PIN||empty"; do
    IFS='|' read -r lbl named mkind ov wrc wout werr wlog <<EOF
$row
EOF
    id=$(printf '%s' "$lbl" | tr ' #=' '---')
    tree=$work/m-$id; pin=$work/p-$id; log=$work/l-$id.log
    mk_exec "$tree/bin/spawn-gate" "bytes-$id"
    [ "$named" = 1 ] && mk_exec "$tree/bin/spawn-gate-$s12_for" "foreign-$id"
    plant_stub_fetcher "$tree"
    case "$mkind" in
        symlink) mkdir -p "$tree/deploy/gate"; ln -s -- "$work/stub-manifest-target.json" "$tree/deploy/gate/pin-manifest.json" ;;
        dir) mkdir -p "$tree/deploy/gate/pin-manifest.json" ;;
        regular) mkdir -p "$tree/deploy/gate"; cp -- "$work/stub-manifest-target.json" "$tree/deploy/gate/pin-manifest.json" ;;
    esac
    : >"$log"; export STUB_CALL_LOG="$log"
    run_pin_case "$tree" "$tree/bin/spawn-gate" "$pin" "$ov"
    [ "$wout" = PIN ] && wout="$pin/spawn-gate"
    check_result "$lbl" "$wrc" "$wout" "$werr" "$po" "$pe" "$rc"
    [ "$wrc" = 0 ] && assert_cmp "$lbl: pin bytes match source" "$pin/spawn-gate" "$tree/bin/spawn-gate"
    if [ "$wlog" = empty ]; then
        assert_empty "$lbl: fetcher not called" "$log"
    else
        assert_grep "$lbl: host-default --verify-file" "--verify-file spawn-gate" "$log"
        assert_grep "$lbl: verified private pin copy" "$pin/spawn-gate" "$log"
        assert_not_grep "$lbl: no --platform on legacy branch" "--platform" "$log"
    fi
done

if [ "$fail_count" -ne 0 ]; then
    echo "test-gate-bin: $fail_count failure(s), $ok_count ok" >&2
    exit 1
fi
echo "test-gate-bin: all $ok_count checks passed"
