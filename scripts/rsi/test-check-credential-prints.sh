#!/usr/bin/env bash
# Data-driven contract suite for scripts/rsi/check-credential-prints.py:
# positive findings, non-findings, heredocs/here-strings//dev outputs,
# tree scanning, collector validation, and repo scripts/deploy cleanliness.
set -uo pipefail

here=$(cd "$(dirname "$0")/../.." && pwd)
check_py=$here/scripts/rsi/check-credential-prints.py
fails=0; oks=0

ok() { echo "ok   $1"; oks=$((oks + 1)); }
bad() { echo "FAIL $1"; fails=$((fails + 1)); }
assert() { if "$@"; then ok "$DESC"; else bad "$DESC"; fi; }

scratch=$(mktemp -d "${TMPDIR:-/tmp}/test-check-credential-prints.XXXXXX")
real_home=$(getent passwd "$(id -u)" | cut -d: -f6)
export HOME=$scratch/home
case $HOME/ in "${real_home:-/nonexistent}"/*)
  echo "test-check-credential-prints: refused: HOME $HOME is in real home" >&2
  rmdir "$scratch"; exit 2 ;;
esac
mkdir -p "$HOME" "$scratch/cases"
trap 'python3 -I -c "import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)" "$scratch" 2>/dev/null || true' EXIT

cat >"$scratch/collector.py" <<'PY'
import re
KV = [".local/share/spawn-rsi/spawn.env", ".config/spawn/r2.env", ".hermes/.env"]
MIXED = [".config/spawn/gate-env"]
WHOLE = [".config/spawn/test-database.url", ".config/spawn/backup.key"]
WHOLE_ABSOLUTE = ["/data/tmp/ccd-pg/url"]
JSON_LEAVES = [".claude/.credentials.json"]
RETIRED = ".config/spawn/retired-values.env"
RENAMED = {".config/spawn/backup.key": ".config/spawn/backup.key.k1"}
CREDENTIAL_WORDS = {"TOKEN", "KEY", "SECRET", "PASSWORD", "PWD", "SESSION"}
CREDENTIAL_ENDINGS = ("PASSWORD", "PASSWD", "APIKEY", "SECRET", "TOKEN")
NAME_WORDS = re.compile(r"[_.\-]+|(?<=[a-z0-9])(?=[A-Z])")
CREDENTIAL_NAME_ENDINGS = (("DATABASE", "URL"),)
def credential_name(name):
    words = [w.upper() for w in NAME_WORDS.split(name) if w]
    return (any(w in CREDENTIAL_WORDS or w.endswith(CREDENTIAL_ENDINGS) for w in words)
            or any(tuple(words[-len(e):]) == e for e in CREDENTIAL_NAME_ENDINGS))
PY
export SPAWN_SECRET_VALUES=$scratch/collector.py

run() { out=$(python3 -I "$check_py" "$@" 2>"$scratch/err"); rc=$?; err=$(cat "$scratch/err"); }
case_file() { local f=$scratch/cases/$1.sh; { echo '#!/usr/bin/env bash'; cat; } >"$f"; echo "$f"; }

# 1. Single-line positive findings
while IFS='|' read -r name line; do
  f=$(printf '%s\n' "$line" | case_file "bad-$name")
  run "$f"
  if [ "$rc" = 1 ] && [ "$(grep -c "^$f:2: " <<<"$out")" = 1 ]; then ok "finding: $name"; else bad "finding: $name (rc=$rc out=$out)"; fi
done <<'CASES'
grep-lines|grep -rn 'SPAWN_BACKUP_KEY_FILE\|SPAWN_BACKUP_SEAL_KEY' ~/.config/systemd/user ~/.local/share/spawn-rsi/spawn.env
cat|cat ~/.config/spawn/backup.key
renamed|xxd "$HOME/.config/spawn/backup.key.k1"
older-copy|head -1 "$HOME/.config/spawn/r2.env.bak-relay"
sed-n-p|sed -n 1p /data/tmp/ccd-pg/url
sed-whole|sed 's/^/  /' ~/.config/spawn/retired-values.env
echo-cat|echo "url: $(cat ~/.config/spawn/test-database.url)"
backticks|printf '%s\n' `cat ~/.hermes/.env`
echo-var|echo "url: $SPAWN_DATABASE_URL"
echo-brace|printf 'k=%s\n' "${R2_SECRET}"
echo-lower-password|echo "$pg_password"
env-grep|env | grep TOKEN
printenv|printenv SPAWN_BACKUP_SEAL_KEY
to-stderr|cat ~/.config/spawn/backup.key >&2
stderr-and-out|cat ~/.config/spawn/backup.key 2>&1 >&2
stdin|tail -n 2 < ~/.config/spawn/gate-env
later-stage|cat ~/.local/share/spawn-rsi/spawn.env | cut -d= -f2
wrapped|sudo nice -n 19 timeout 5 cat /data/tmp/ccd-pg/url
env-prefix|LC_ALL=C sort ~/.config/spawn/r2.env
jq|jq . ~/.claude/.credentials.json
after-and|cd /x && less ~/.config/spawn/backup.key
unreasoned-ok|cat ~/.config/spawn/backup.key # credential-print: ok
dev-stderr|cat ~/.config/spawn/r2.env >/dev/stderr
dev-tty|cat ~/.config/spawn/r2.env > /dev/tty
dev-fd|sed -n 1p ~/.config/spawn/r2.env 1>/dev/fd/2
tee-stderr|cat ~/.config/spawn/r2.env | tee /dev/stderr >/dev/null
herestring-var|cat <<<"$API_TOKEN"
env-sort-grep|env | sort | grep TOKEN
declare-grep|declare -p | grep SECRET
logger|logger "$API_TOKEN"
env-grep-word|env | grep -i token
CASES

f=$(printf 'grep \\\n  KEY ~/.hermes/.env\n' | case_file bad-continued); run "$f"
[ "$rc" = 1 ] && grep -q "^$f:2: grep: shows .hermes/.env" <<<"$out" && ok "continued line finding" || bad "continued line"

f=$(printf 'cat ~/.config/spawn/backup.key; echo hunter174hunter174\n' | case_file bad-value); run "$f"
[ "$rc" = 1 ] && grep -q ": cat: shows backup.key$" <<<"$out" && ! grep -q hunter174 <<<"$out$err" && ok "finding omits secret value" || bad "finding value leak"

# 2. Single-line non-findings
while IFS='|' read -r name line; do
  f=$(printf '%s\n' "$line" | case_file "good-$name")
  run "$f"
  if [ "$rc" = 0 ] && [ -z "$out" ]; then ok "clean: $name"; else bad "clean: $name (rc=$rc out=$out)"; fi
done <<'CASES'
grep-count|grep -c 'SPAWN_BACKUP_SEAL_KEY' ~/.local/share/spawn-rsi/spawn.env
grep-count-files|grep -rc 'SPAWN_BACKUP_KEY_FILE\|SPAWN_BACKUP_SEAL_KEY' ~/.config/systemd/user ~/.local/share/spawn-rsi/spawn.env | grep -v ':0$'
grep-quiet|grep -q '^SPAWN_X=' ~/.local/share/spawn-rsi/spawn.env && echo set
grep-files|grep -l KEY ~/.config/spawn/r2.env
grep-combined|grep -qs KEY ~/.config/spawn/r2.env
into-variable|url=$(cat /data/tmp/ccd-pg/url)
compared|[ -z "$(tail -c1 ~/.local/share/spawn-rsi/spawn.env)" ] || echo no newline
hashed|cat ~/.config/spawn/backup.key | sha256sum
counted|cut -d= -f1 ~/.config/spawn/r2.env | wc -l
to-file|cat ~/.config/spawn/backup.key > "$scratch/copy"
stdout-to-file|sed -n 1p ~/.config/spawn/r2.env 1>/dev/null
both-to-file|cat ~/.config/spawn/backup.key >& "$scratch/copy"
script-not-file|cat deploy/gate-env.sh
sourced|. ~/.local/share/spawn-rsi/spawn.env
stat|stat -c %s ~/.config/spawn/backup.key; ls -l ~/.config/spawn/r2.env
lower-locals|echo "-- pane $session"; printf '%s\n' "$gate_key" "$binds_key"
env-grep-excluding|env | grep -vE '^(SPAWN_TEST_DATABASE_URL|PWD)=' | sort > "$scratch/env"
env-names|env | sed 's/=.*//'
child-env|SPAWN_DATABASE_URL=$url spawn alert record < "$scratch/a.json"
accepted|cat ~/.config/spawn/backup.key # credential-print: ok the made-up key of a test
pwd|echo "in $PWD, was $OLDPWD"
length|echo "${#API_TOKEN}"
sed-in-place|sed -i 's/a/b/' ~/.config/spawn/r2.env; sed --in-place=.bak 's/a/b/' ~/.config/spawn/r2.env
CASES

# 3. Multi-line heredoc & comment-heredoc cases
finding() {
  local f; f=$(case_file "ml-$1"); run "$f"
  if [ "$rc" = 1 ] && [ "$(grep -c . <<<"$out")" = 1 ] && grep -qF -- "$f:$2: " <<<"$out" && grep -qF -- ": shows $3" <<<"$out"; then
    ok "multiline finding: $1"
  else bad "multiline finding: $1 (rc=$rc out=$out)"; fi
}
clean_ml() {
  local f; f=$(case_file "mlg-$1"); run "$f"
  if [ "$rc" = 0 ] && [ -z "$out" ]; then ok "multiline clean: $1"; else bad "multiline clean: $1 (rc=$rc out=$out)"; fi
}

finding arith-shift 3 r2.env <<<$'x=$((1 << SHIFT))\ncat ~/.config/spawn/r2.env'
finding herestring-word 3 r2.env <<<$'tr a b <<<word\ncat ~/.config/spawn/r2.env'
finding quoted-heredoc 3 r2.env <<<$'echo "use <<EOF to start"\ncat ~/.config/spawn/r2.env'
finding comment-heredoc 3 r2.env <<<$'# bb_engine >FILE <<\'X\' ... X\ncat ~/.config/spawn/r2.env'
finding trailing-comment 3 r2.env <<<$'echo start # <<\'X\'\ncat ~/.config/spawn/r2.env'
finding heredoc-var 2 '$API_TOKEN' <<<$'cat <<EOF\nkey: $API_TOKEN\nEOF'
finding heredoc-cat 2 backup.key <<<$'cat <<-EOF\n\tkey: $(cat ~/.config/spawn/backup.key)\n\tEOF'
finding after-heredoc 5 r2.env <<<$'cat <<\'EOF\'\ntext\nEOF\ncat ~/.config/spawn/r2.env'

clean_ml quoted-body <<<$'cat <<\'EOF\'\nkey: $API_TOKEN $(cat ~/.config/spawn/backup.key)\nEOF'
clean_ml escaped-body <<<$'cat <<EOF\nkey: \\$API_TOKEN and \\$PWD/verdict.json\nEOF'
clean_ml heredoc-psql <<<$'psql <<EOF\nselect \'$API_TOKEN\';\nEOF'
clean_ml written-accepted <<<$'cat >"$scratch/spawn.env" <<EOF\nSPAWN_R2_SECRET=made-up\nEOF\n# credential-print: ok made-up\ncat "$scratch/backup.key"'
grep -q "0 finding(s), 1 accepted" <<<"$err" && ok "accepted count reported" || bad "accepted count"

f=$(printf 'echo start\ncat <<EOF\nnever ended\n' | case_file open-hd); run "$f"
[ "$rc" = 2 ] && grep -qF "$f:3: a heredoc with no delimiter line: refused" <<<"$err" && ok "open heredoc refused" || bad "open heredoc"
f=$(printf 'cat <<EOF\none\ntwo\nEOF\n' | case_file counted); run "$f"
grep -q "(5 line(s), 2 of them heredoc bodies)" <<<"$err" && ok "heredoc line summary" || bad "heredoc line summary"

# 4. Tree scan & collector validation
mkdir -p "$scratch/tree/deploy" "$scratch/tree/tools"
printf '#!/bin/sh\ncat ~/.config/spawn/backup.key\n' >"$scratch/tree/tools/precheck"
printf 'cat ~/.config/spawn/backup.key\n' >"$scratch/tree/tools/notes.md"
printf '#!/usr/bin/env python3\nprint(open("backup.key").read())\n' >"$scratch/tree/tools/tool.py"
printf 'echo "$SPAWN_DATABASE_URL"\n' >"$scratch/tree/deploy/a.sh"
printf '#!/bin/dash\nlogger "$SPAWN_DATABASE_URL"\n' >"$scratch/tree/tools/dash-script"
run "$scratch/tree"
if [ "$rc" = 1 ] && [ "$(grep -c . <<<"$out")" = 3 ] && grep -q "^check-credential-prints: 3 script(s)" <<<"$err"; then
  ok "tree scan reads sh/dash/.sh only"
else bad "tree scan (rc=$rc out=$out err=$err)"; fi

good=$scratch/cases/good-stat.sh
printf 'raise SystemExit(3)\n' >"$scratch/broken.py"
grep -v '^MIXED' "$scratch/collector.py" >"$scratch/partial.py"
for row in \
  "missing collector|$scratch/none.py|no value collector" \
  "broken collector|$scratch/broken.py|cannot be read" \
  "partial collector|$scratch/partial.py|has no MIXED"; do
  IFS='|' read -r lbl col msg <<<"$row"
  SPAWN_SECRET_VALUES=$col run "$good"
  [ "$rc" = 2 ] && grep -q "$msg" <<<"$err" && ok "$lbl refused (2)" || bad "$lbl (rc=$rc err=$err)"
done
{ cat "$scratch/collector.py"; printf 'def credential_name(n):\n    w=[x.upper() for x in NAME_WORDS.split(n) if x]\n    return any(x in CREDENTIAL_WORDS or x.endswith(CREDENTIAL_ENDINGS) for x in w)\n'; } >"$scratch/older.py"
SPAWN_SECRET_VALUES=$scratch/older.py run "$scratch/cases/bad-echo-var.sh"
[ "$rc" = 0 ] && ok "name rule comes solely from collector" || bad "collector name rule"
run "$scratch/no-such-root"
[ "$rc" = 2 ] && ok "missing root refused (2)" || bad "missing root"

# 5. Repository collector & host collector cleanliness
own=$here/scripts/redact/secret-values.py
if [ -f "$own" ]; then
  SPAWN_SECRET_VALUES=$own python3 -I -B "$check_py" "$here/scripts" "$here/deploy" >/dev/null 2>"$scratch/err"
  [ $? = 0 ] && ok "repo secret-values.py: scripts/ and deploy/ clean" || bad "repo collector failed: $(cat "$scratch/err")"
fi
default=/usr/local/lib/spawn/redact/secret-values.py
if [ -f "$default" ] && grep -q '^def credential_name(' "$default"; then
  env -u SPAWN_SECRET_VALUES python3 -I "$check_py" "$here/scripts" "$here/deploy" >/dev/null 2>"$scratch/err"
  [ $? = 0 ] && ok "host collector: scripts/ and deploy/ clean" || bad "host collector failed"
fi

echo "test-check-credential-prints: $oks ok, $fails FAIL"
[ "$fails" = 0 ]
