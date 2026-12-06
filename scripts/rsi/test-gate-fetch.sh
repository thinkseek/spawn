#!/usr/bin/env bash
# Regression tests for scripts/rsi/gate-fetch.sh issue #534 shell follow-ups:
#
#   1. `--verify-file` verifies through ONE O_NOFOLLOW file descriptor: the
#      final path component must be a regular non-symlink file, and the byte
#      size and SHA-256 are counted/hashed from that same descriptor (no
#      TOCTOU across separate path opens). A matching regular file passes;
#      appended/truncated bytes, a symlink (even to the exact pinned bytes),
#      a directory and a missing path all fail closed with exit 1.
#   2. The Python closed-domain manifest validator caps parsed `size` at
#      u64::MAX ((1 << 64) - 1), matching the Rust u64 pin parser: 2^64 and
#      larger Python big-ints are refused, u64::MAX is accepted.
#
# The tests build a scratch tree with a COPY of the real gate-fetch.sh and a
# synthetic pin manifest that reuses the real manifest's protected identity
# scalars (repo/version/commit/tag/linking) but pins four deterministic
# fixture contents, so no network or release binary is needed. Everything
# lives in a mktemp directory removed with Python shutil (the task's
# no-rm-rf hygiene rule). Run: bash scripts/rsi/test-gate-fetch.sh
set -euo pipefail

here=$(cd "$(dirname "$0")/../.." && pwd)
fetcher=$here/scripts/rsi/gate-fetch.sh
real_manifest=$here/deploy/gate/pin-manifest.json

failures=0
passed=0
ok() { printf 'ok   %s\n' "$1"; passed=$((passed + 1)); }
bad() { printf 'FAIL %s\n' "$1" >&2; failures=$((failures + 1)); }
# expect_status <name> <expected-rc> <actual-rc>
expect_status() {
  local what=$1 want=$2 got=$3
  if [ "$got" = "$want" ]; then ok "$what (rc=$got)"; else bad "$what: expected rc=$want, got $got"; fi
}

[ -x "$fetcher" ] || { echo "test-gate-fetch: $fetcher is not executable" >&2; exit 2; }
[ -f "$real_manifest" ] || { echo "test-gate-fetch: $real_manifest missing" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "test-gate-fetch: python3 required" >&2; exit 2; }

work=$(mktemp -d "${TMPDIR:-/tmp}/test-gate-fetch.XXXXXX")
cleanup() {
  python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$work" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

tree=$work/tree
fx=$work/fixtures
mkdir -p "$tree/scripts/rsi" "$tree/deploy/gate" "$fx"
cp -- "$fetcher" "$tree/scripts/rsi/gate-fetch.sh"
chmod 0755 -- "$tree/scripts/rsi/gate-fetch.sh"

# Generate the synthetic closed-domain manifest and the four pinned fixture
# files. The identity scalars come from the real protected manifest; only the
# four asset pins are replaced with deterministic contents this test makes.
python3 -I - "$real_manifest" "$tree/deploy/gate/pin-manifest.json" "$fx" <<'PY'
import hashlib
import json
import os
import sys

real_path, manifest_path, fx_dir = sys.argv[1:4]
with open(real_path, encoding="utf-8") as fh:
    real = json.load(fh)

contents = {
    ("linux-x86_64", "spawn-gate"): "r10-gate-x86-good-bytes\n",
    ("linux-x86_64", "spawn-check"): "r10-check-x86-good-bytes\n",
    ("linux-aarch64", "spawn-gate"): "r10-gate-arm-good-bytes\n",
    ("linux-aarch64", "spawn-check"): "r10-check-arm-good-bytes\n",
}

def pin(text):
    data = text.encode("utf-8")
    return {"sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}

assets = {}
for platform in ("linux-x86_64", "linux-aarch64"):
    assets[platform] = {
        tool: pin(contents[(platform, tool)])
        for tool in ("spawn-gate", "spawn-check")
    }

manifest = {key: real[key] for key in (
    "repo", "version", "release_url", "commit_sha", "tag_object_sha", "linking"
)}
manifest["assets"] = assets
with open(manifest_path, "w", encoding="utf-8") as fh:
    json.dump(manifest, fh)

for (platform, tool), text in contents.items():
    name = f"{tool}-{platform}"
    path = os.path.join(fx_dir, name)
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(text)
    os.chmod(path, 0o755)
PY

gf=$tree/scripts/rsi/gate-fetch.sh
x86_good=$fx/spawn-gate-linux-x86_64
arm_good=$fx/spawn-gate-linux-aarch64
x86_check=$fx/spawn-check-linux-x86_64

# run_verify <platform> <tool> <path> -> rc in $verify_rc, stderr in
# $work/verify.err (stdout discarded; verify mode is silent on success).
verify_rc=0
run_verify() {
  local platform=$1 tool=$2 path=$3
  set +e
  bash "$gf" --platform "$platform" --verify-file "$tool" "$path" \
    >"$work/verify.out" 2>"$work/verify.err"
  verify_rc=$?
  set -e
}

# 1. Positive: the exact pinned regular file passes for each platform/tool.
run_verify linux-x86_64 spawn-gate "$x86_good"
expect_status "O_NOFOLLOW verify accepts the exact x86_64 spawn-gate bytes" 0 "$verify_rc"
run_verify linux-aarch64 spawn-gate "$arm_good"
expect_status "O_NOFOLLOW verify accepts the exact aarch64 spawn-gate bytes" 0 "$verify_rc"
run_verify linux-x86_64 spawn-check "$x86_check"
expect_status "O_NOFOLLOW verify accepts the exact x86_64 spawn-check bytes" 0 "$verify_rc"

# 2. Content/size mismatches fail with the stable pinned-verification phrase
#    the existing test-gate-bin suite greps for.
tampered=$fx/tampered-append
cp -- "$x86_good" "$tampered"
printf 'post-copy-tamper\n' >>"$tampered"
run_verify linux-x86_64 spawn-gate "$tampered"
expect_status "appended bytes are rejected" 1 "$verify_rc"
if grep -q "pinned size and SHA-256" "$work/verify.err"; then
  ok "tamper failure keeps the 'pinned size and SHA-256' diagnostic"
else
  bad "tamper diagnostic missing the pinned phrase: $(cat "$work/verify.err")"
fi

truncated=$fx/truncated
printf 'r10-gate-x86-good-bytes' >"$truncated"
run_verify linux-x86_64 spawn-gate "$truncated"
expect_status "truncated bytes (size mismatch) are rejected" 1 "$verify_rc"
if grep -q "bytes but the pin names" "$work/verify.err"; then
  ok "size mismatch is reported from the single-descriptor byte count"
else
  bad "size diagnostic unexpected: $(cat "$work/verify.err")"
fi

# 3. Symlink to the EXACT pinned bytes must still be rejected: O_NOFOLLOW
#    makes the single open fail on the symlink final component. This is the
#    core TOCTOU/symlink regression.
symlink_good=$fx/symlink-to-good
ln -s -- "$x86_good" "$symlink_good"
run_verify linux-x86_64 spawn-gate "$symlink_good"
expect_status "a symlink even to the exact pinned bytes is rejected (O_NOFOLLOW)" 1 "$verify_rc"
if grep -q "O_NOFOLLOW" "$work/verify.err"; then
  ok "symlink rejection names the O_NOFOLLOW open"
else
  bad "symlink rejection should name O_NOFOLLOW: $(cat "$work/verify.err")"
fi

# A symlink to a tampered file is rejected too.
symlink_bad=$fx/symlink-to-tampered
ln -s -- "$tampered" "$symlink_bad"
run_verify linux-x86_64 spawn-gate "$symlink_bad"
expect_status "a symlink to tampered bytes is rejected" 1 "$verify_rc"

# 4. A directory and a missing path are not regular files.
mkdir -p "$fx/a-directory"
run_verify linux-x86_64 spawn-gate "$fx/a-directory"
expect_status "a directory verify target is rejected" 1 "$verify_rc"
if grep -q "not a regular file" "$work/verify.err"; then
  ok "directory target is diagnosed as not a regular file"
else
  bad "directory diagnostic unexpected: $(cat "$work/verify.err")"
fi

run_verify linux-x86_64 spawn-gate "$fx/does-not-exist"
expect_status "a missing verify target is rejected" 1 "$verify_rc"

# 5. Static contract: the hardened verifier opens with O_NOFOLLOW exactly in
#    the verify helper and verify mode calls it instead of the path-reopening
#    file_matches probe.
if grep -q 'os.O_RDONLY | os.O_NOFOLLOW' "$fetcher" &&
   grep -q 'verify_file_fd "\$verify_path"' "$fetcher"; then
  ok "gate-fetch routes --verify-file through the single-fd O_NOFOLLOW helper"
else
  bad "gate-fetch does not contain the O_NOFOLLOW verify wiring"
fi
if grep -q 'os.fstat(fd)' "$fetcher" && grep -q 'os.read(fd' "$fetcher"; then
  ok "the helper type-checks fstat and hashes the same descriptor"
else
  bad "the helper does not fstat/read the opened descriptor"
fi

# 6. u64 size domain parity with the Rust parser. A manifest with size 2^64
#    is refused by the closed-domain validator; u64::MAX is accepted.
manifest=$tree/deploy/gate/pin-manifest.json
python3 -I - "$manifest" <<'PY'
import json
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as fh:
    doc = json.load(fh)
doc["assets"]["linux-x86_64"]["spawn-gate"]["size"] = 1 << 64
with open(path, "w", encoding="utf-8") as fh:
    json.dump(doc, fh)
PY
set +e
bash "$gf" --check-manifest >"$work/big.out" 2>"$work/big.err"
big_rc=$?
set -e
expect_status "manifest size 2^64 (above u64::MAX) is refused" 1 "$big_rc"
if grep -q "u64::MAX" "$work/big.err"; then
  ok "oversized size error names the u64 bound"
else
  bad "oversized size diagnostic missing u64 bound: $(cat "$work/big.err")"
fi

python3 -I - "$manifest" <<'PY'
import json
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as fh:
    doc = json.load(fh)
doc["assets"]["linux-x86_64"]["spawn-gate"]["size"] = (1 << 64) - 1
with open(path, "w", encoding="utf-8") as fh:
    json.dump(doc, fh)
PY
set +e
bash "$gf" --check-manifest >"$work/max.out" 2>"$work/max.err"
max_rc=$?
set -e
expect_status "manifest size u64::MAX is accepted at the bound" 0 "$max_rc"

# A Python arbitrary-precision giant (10^30) is refused as well.
python3 -I - "$manifest" <<'PY'
import json
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as fh:
    doc = json.load(fh)
doc["assets"]["linux-aarch64"]["spawn-check"]["size"] = 10 ** 30
with open(path, "w", encoding="utf-8") as fh:
    json.dump(doc, fh)
PY
set +e
bash "$gf" --check-manifest >"$work/huge.out" 2>"$work/huge.err"
huge_rc=$?
set -e
expect_status "manifest size 10^30 (Python big-int) is refused" 1 "$huge_rc"

echo "test-gate-fetch: $passed passed, $failures failed"
[ "$failures" = 0 ] && echo "test-gate-fetch: all cases pass"
[ "$failures" = 0 ]
