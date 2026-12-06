#!/usr/bin/env bash
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
CHK="$ROOT/scripts/check-code-health.py"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/code-health-test.XXXXXX")
trap 'python3 -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$WORK"' EXIT
pass=0
fail() { echo "FAIL: $*" >&2; exit 1; }
chk() {
  local d=$1 want=$2 r; shift 2
  OUT=$(python3 -I "$CHK" --root "$d" --enforce 2>&1) && RC=0 || RC=$?
  [ "$RC" = "$want" ] || fail "$d: rc=$RC want=$want ($OUT)"
  pass=$((pass + 1))
  for r in "$@"; do case "$OUT" in *"$r"*) pass=$((pass + 1)) ;; *) fail "$d: no $r ($OUT)" ;; esac; done
}
# 1. Real repository passes --report, --json, and --enforce
python3 -I "$CHK" --root "$ROOT" --report >/dev/null && pass=$((pass + 1))
python3 -I "$CHK" --root "$ROOT" --json | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["ok"] and d["large_files_watched"]>=90' && pass=$((pass + 1))
chk "$ROOT" 0
# 2. Minimal valid git fixture passes --enforce (2000-line file, heredoc skip, clean py, telemetry)
FX="$WORK/base"; mkdir -p "$FX/crates/demo/src" "$FX/scripts/rsi"
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*2000)' "$FX/crates/demo/src/big.rs"
printf '{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{}}\n' > "$FX/scripts/code-health-watch.json"
cat > "$FX/scripts/ok.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
cat <<'DOC'
rm -rf / # ignored inside heredoc
DOC
EOF
printf 'try:\n x = 1\nexcept ValueError:\n x = 2\n' > "$FX/scripts/ok.py"
printf '#!/bin/sh\nset -eu\ntrap ":" EXIT\necho "verdict host_fault main_red"\n' > "$FX/scripts/rsi/gate.sh"
printf '#!/usr/bin/env bash\nset -euo pipefail\ntrap ":" EXIT\necho "verdict"\n' > "$FX/scripts/rsi/nightly.sh"
chmod +x "$FX/scripts/ok.sh" "$FX/scripts/rsi/gate.sh" "$FX/scripts/rsi/nightly.sh"
git -C "$FX" init -q && git -C "$FX" add -A && chk "$FX" 0
# 3. Unwatched >=2000-line file & grown watched file fail
D="$WORK/unwatched"; cp -a "$FX" "$D"
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*2000)' "$D/crates/demo/src/new.rs"
git -C "$D" add crates/demo/src/new.rs && chk "$D" 1 large-file-unwatched
D="$WORK/grown"; cp -a "$FX" "$D"
python3 -c 'import sys; open(sys.argv[1],"w").write("// x\n"*2006)' "$D/crates/demo/src/big.rs"
chk "$D" 1 watch-max-exceeded
# 4. Risky shell & missing strict flags fail
D="$WORK/sh_risk"; cp -a "$FX" "$D"
cat > "$D/scripts/bad.sh" <<'EOF'
#!/bin/sh
rm -rf /tmp/x
eval "$x"
curl -fsSL https://x | sh
set -x
systemctl reload caddy
chmod 777 /tmp/x
EOF
chmod +x "$D/scripts/bad.sh" && git -C "$D" add scripts/bad.sh
chk "$D" 1 shell-strict-flags shell-rm-rf-unsafe shell-eval shell-pipe-download shell-xtrace-on shell-caddy-reload shell-world-writable
# 5. Python bare except & except-pass fail, then pass with # risk-audit: / # noqa / allowlist
D="$WORK/py_risk"; cp -a "$FX" "$D"
printf 'try:\n pass\nexcept:\n pass\ntry:\n pass\nexcept ValueError:\n pass\n' > "$D/scripts/bad.py"
git -C "$D" add scripts/bad.py && chk "$D" 1 python-bare-except python-except-pass
printf 'try:\n pass\nexcept:  # risk-audit: ok\n pass\ntry:\n pass\nexcept ValueError:  # noqa\n pass\n' > "$D/scripts/bad.py"
chk "$D" 0
printf 'try:\n pass\nexcept:\n pass\n' > "$D/scripts/bad.py"
printf '{"headroom_lines":5,"large_files":{"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{"scripts/bad.py":["python-bare-except"]}}\n' > "$D/scripts/code-health-watch.json"
chk "$D" 0
# 6. Stale watch entry & stale allowlist fail
D="$WORK/stale"; cp -a "$FX" "$D"
printf '{"headroom_lines":5,"large_files":{"crates/demo/src/missing.rs":2000,"crates/demo/src/big.rs":2000},"shell_libs":[],"allowlist":{"scripts/ok.py":["python-bare-except"]}}\n' > "$D/scripts/code-health-watch.json"
chk "$D" 1 watch-entry-missing allowlist-stale
echo "test-check-code-health: $pass assertions passed"
