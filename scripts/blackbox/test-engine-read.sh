#!/usr/bin/env bash
# Offline tests for bb_engine and bb_read_line (scripts/blackbox/assertions.sh).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=deploy/test-common.sh
. "$here/../../deploy/test-common.sh"

scratch=$(mktemp -d "${TMPDIR:-/tmp}/engine-read-test.XXXXXX")
trap 'rm_tree "$scratch"' EXIT

mk_engine() {
  sh -c '. "$1/assertions.sh"; bb_engine' sh "$here" >"$scratch/engine"
  chmod 700 "$scratch/engine"
}
feed() { "$scratch/engine" >"$scratch/out"; }
has() { grep -qxE "$1" "$scratch/out"; }
not() { ! "$@"; }

mk_engine <<'ENGINE'
#!/usr/bin/env bash
part=mine held=mine status=mine
start=$(date +%s.%N)
at() { awk -v now="$(date +%s.%N)" -v start="$start" 'BEGIN { printf "%.1f", now - start }'; }
while :; do
  if bb_read_line typed; then
    echo "got[$typed] $(at)"
  else
    code=$?
    echo "quiet($code) $(at)"
    [ "$code" -le 128 ] && break
  fi
done
echo "vars $part $held $status"
ENGINE

{ printf 'one\n'; printf 'BB:S'; sleep 1.5; printf 'AY x\n'; sleep 1.3; } | feed
check "1. whole line read" has 'got\[one\] [0-9.]+'
check "2. cut line assembled whole" has 'got\[BB:SAY x\] [0-9.]+'
assert_eq "2. no quiet between one and BB:SAY x" "$(sed -n '2p' "$scratch/out" | cut -d' ' -f1)" 'got[BB:SAY'
check "3. quiet timeout status" has 'quiet\(1(29|[3-9][0-9]|[0-9]{3})\) [0-9.]+'
check "5. EOF status 1" has 'quiet\(1\) [0-9.]+'
check "6. engine variables untouched" has 'vars mine mine mine'

{ printf 'never ends'; sleep 12.5; } | feed
check "4. unterminated part returned" has 'got\[never ends\] [0-9.]+'
check "4. returned after ~10 s" awk '/^got\[never ends\]/ { exit !($NF >= 9.5 && $NF <= 12) }' "$scratch/out"
assert_eq "4. no quiet before unterminated part" "$(head -n 1 "$scratch/out" | cut -d' ' -f1)" 'got[never'

rc=0; printf '#!/bin/sh\nx\n' | sh -c '. "$1/assertions.sh"; bb_engine' sh "$here" >/dev/null 2>"$scratch/err" || rc=$?
check "7. #!/bin/sh engine refused" test "$rc" -ne 0
assert_grep "7. says not a bash #! line" "not a bash #! line" "$scratch/err"

rc=0; sh -c '. "$1/assertions.sh"; bb_engine' sh "$here" </dev/null >/dev/null 2>"$scratch/err" || rc=$?
check "7. empty stdin refused" test "$rc" -ne 0
assert_grep "7. says no engine on stdin" "no engine on standard input" "$scratch/err"

mk_engine <<'ENGINE'
#!/usr/bin/env bash
pending=0
while :; do
  if bb_read_line typed; then
    echo "you: $typed"
    pending=1
  elif [ "$pending" = 1 ]; then
    echo "turn"
    pending=0
  fi
done
echo "asked again"
ENGINE
rc=0; printf 'one\n' | "$scratch/engine" >"$scratch/out" || rc=$?
check "8. owed turn ran" has 'turn'
check "8. ended without asking again" not has 'asked again'
assert_eq "8. ended cleanly" "$rc" 0

finish_suite "test-engine-read"
