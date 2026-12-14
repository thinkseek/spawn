#!/usr/bin/env bash
# Regression tests for scripts/rsi/gate-fetch.sh:
#   1. --verify-file single-fd O_NOFOLLOW verification (exact/tampered/truncated/symlink/dir/missing).
#   2. Closed-domain manifest validator u64::MAX size bound parity with Rust.
set -euo pipefail

here=$(cd "$(dirname "$0")/../.." && pwd)
fetcher=$here/scripts/rsi/gate-fetch.sh
real_manifest=$here/deploy/gate/pin-manifest.json
[ -x "$fetcher" ] && [ -f "$real_manifest" ] && command -v python3 >/dev/null 2>&1 || exit 2

passed=0; failures=0
ok() { printf 'ok   %s\n' "$1"; passed=$((passed + 1)); }
bad() { printf 'FAIL %s\n' "$1" >&2; failures=$((failures + 1)); }

work=$(mktemp -d "${TMPDIR:-/tmp}/test-gate-fetch.XXXXXX")
trap 'python3 -I -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$work" 2>/dev/null || true' EXIT INT TERM

tree=$work/tree; fx=$work/fixtures
mkdir -p "$tree/scripts/rsi" "$tree/deploy/gate" "$fx"
cp -- "$fetcher" "$tree/scripts/rsi/gate-fetch.sh"
chmod 0755 -- "$tree/scripts/rsi/gate-fetch.sh"

python3 -I - "$real_manifest" "$tree/deploy/gate/pin-manifest.json" "$fx" <<'PY'
import hashlib, json, os, sys
real = json.load(open(sys.argv[1], encoding="utf-8"))
contents = {
    ("linux-x86_64", "spawn-gate"): "r10-gate-x86-good-bytes\n",
    ("linux-x86_64", "spawn-check"): "r10-check-x86-good-bytes\n",
    ("linux-aarch64", "spawn-gate"): "r10-gate-arm-good-bytes\n",
    ("linux-aarch64", "spawn-check"): "r10-check-arm-good-bytes\n",
}
assets = {p: {t: {"sha256": hashlib.sha256(contents[(p, t)].encode()).hexdigest(), "size": len(contents[(p, t)])}
              for t in ("spawn-gate", "spawn-check")} for p in ("linux-x86_64", "linux-aarch64")}
m = {k: real[k] for k in ("repo", "version", "release_url", "commit_sha", "tag_object_sha", "linking")}
m["assets"] = assets
json.dump(m, open(sys.argv[2], "w", encoding="utf-8"))
for (p, t), txt in contents.items():
    fp = os.path.join(sys.argv[3], f"{t}-{p}")
    open(fp, "w", encoding="utf-8").write(txt)
    os.chmod(fp, 0o755)
PY

gf=$tree/scripts/rsi/gate-fetch.sh
x86_good=$fx/spawn-gate-linux-x86_64
cp -- "$x86_good" "$fx/tampered"; printf 'post-copy-tamper\n' >>"$fx/tampered"
printf 'r10-gate-x86-good-bytes' >"$fx/truncated"
ln -s -- "$x86_good" "$fx/symlink-good"
ln -s -- "$fx/tampered" "$fx/symlink-bad"
mkdir -p "$fx/a-dir"

# 1-4. Single-fd O_NOFOLLOW verify matrix
while IFS='|' read -r lbl plat tool path want_rc want_err; do
  rc=0
  bash "$gf" --platform "$plat" --verify-file "$tool" "$path" >"$work/v.out" 2>"$work/v.err" || rc=$?
  if [ "$rc" = "$want_rc" ] && { [ -z "$want_err" ] || grep -Fq "$want_err" "$work/v.err"; }; then
    ok "$lbl (rc=$rc)"
  else
    bad "$lbl: got rc=$rc (want $want_rc), err=$(cat "$work/v.err")"
  fi
done <<EOF
x86 spawn-gate exact|linux-x86_64|spawn-gate|$x86_good|0|
arm spawn-gate exact|linux-aarch64|spawn-gate|$fx/spawn-gate-linux-aarch64|0|
x86 spawn-check exact|linux-x86_64|spawn-check|$fx/spawn-check-linux-x86_64|0|
appended bytes rejected|linux-x86_64|spawn-gate|$fx/tampered|1|pinned size and SHA-256
truncated bytes rejected|linux-x86_64|spawn-gate|$fx/truncated|1|bytes but the pin names
symlink to exact bytes rejected|linux-x86_64|spawn-gate|$fx/symlink-good|1|O_NOFOLLOW
symlink to tampered rejected|linux-x86_64|spawn-gate|$fx/symlink-bad|1|O_NOFOLLOW
directory rejected|linux-x86_64|spawn-gate|$fx/a-dir|1|not a regular file
missing target rejected|linux-x86_64|spawn-gate|$fx/no-such-file|1|
EOF

# 5. Static wiring check
if grep -q 'os.O_RDONLY | os.O_NOFOLLOW' "$fetcher" && grep -q 'verify_file_fd "\$verify_path"' "$fetcher" \
   && grep -q 'os.fstat(fd)' "$fetcher" && grep -q 'os.read(fd' "$fetcher"; then
  ok "gate-fetch routes --verify-file through single-fd O_NOFOLLOW + fstat/read"
else
  bad "gate-fetch missing O_NOFOLLOW/fstat/read wiring"
fi

# 6. u64::MAX size domain parity
manifest=$tree/deploy/gate/pin-manifest.json
while IFS='|' read -r lbl plat tool expr want_rc want_err; do
  python3 -I - "$manifest" "$plat" "$tool" "$expr" <<'PY'
import json, sys
doc = json.load(open(sys.argv[1], encoding="utf-8"))
vals = {"u64_over": 1 << 64, "u64_max": (1 << 64) - 1, "huge": 10 ** 30}
doc["assets"][sys.argv[2]][sys.argv[3]]["size"] = vals[sys.argv[4]]
json.dump(doc, open(sys.argv[1], "w", encoding="utf-8"))
PY
  rc=0; bash "$gf" --check-manifest >"$work/m.out" 2>"$work/m.err" || rc=$?
  if [ "$rc" = "$want_rc" ] && { [ -z "$want_err" ] || grep -Fq "$want_err" "$work/m.err"; }; then
    ok "manifest size $lbl (rc=$rc)"
  else
    bad "manifest size $lbl: got rc=$rc (want $want_rc), err=$(cat "$work/m.err")"
  fi
done <<'EOF'
2^64 refused|linux-x86_64|spawn-gate|u64_over|1|u64::MAX
u64::MAX accepted|linux-x86_64|spawn-gate|u64_max|0|
10^30 refused|linux-aarch64|spawn-check|huge|1|
EOF

echo "test-gate-fetch: $passed passed, $failures failed"
[ "$failures" = 0 ] && echo "test-gate-fetch: all cases pass"
[ "$failures" = 0 ]
