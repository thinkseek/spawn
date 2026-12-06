#!/usr/bin/env bash
# scripts/blackbox/test-e2e-stub.sh: the fake `claude` engine that
# scripts/e2e.sh generates through bb_engine (scripts/blackbox/assertions.sh).
#
# Regression for the production orphan on orb (2026-12-05): the generated
# stub ignored `--version` and its outer read loop spun at 100% CPU forever
# when stdin reached EOF (/dev/null, as the capabilities probe uses), leaving
# `bash /var/tmp/spawn/tmp.XXXXXX/claude --version` burning a core for hours.
#
# It renders the REAL stub from the ENGINE heredoc in scripts/e2e.sh (the same
# bb_engine pipeline e2e.sh uses) and asserts:
#   1. `claude --version` / `-v` print a version and exit 0 in under 1 s;
#   2. `claude </dev/null` hits EOF and exits cleanly in under 1 s (no spin,
#      no timeout kill);
#   3. a typed line is still processed and a pipe EOF ends the engine cleanly.
#
#   scripts/blackbox/test-e2e-stub.sh [path/to/e2e.sh]   # about 2 s; no DB
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
PROG=test-e2e-stub
e2e=${1:-$here/../e2e.sh}
if [ ! -f "$e2e" ]; then
  echo "test-e2e-stub: e2e.sh not found: $e2e" >&2
  exit 2
fi

scratch=$(mktemp -d "${TMPDIR:-/tmp}/e2e-stub-test.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch/work"

failures=0
check() { # check <description> <command...>
  local what=$1
  shift
  if "$@"; then
    printf 'ok   %s\n' "$what"
  else
    printf 'FAIL %s\n' "$what"
    failures=$((failures + 1))
  fi
}

# Extract the claude stub's ENGINE heredoc body (the first `<<'ENGINE'`
# opener and its exact `ENGINE` terminator) from the real e2e.sh, then run it
# through bb_engine exactly as e2e.sh does when it writes $work/claude.
awk '/<<.*ENGINE.$/ { in_heredoc=1; next }
     in_heredoc && $0 == "ENGINE" { exit }
     in_heredoc { print }' "$e2e" >"$scratch/engine-body"
if [ ! -s "$scratch/engine-body" ]; then
  echo "test-e2e-stub: could not extract the ENGINE heredoc from $e2e" >&2
  exit 2
fi
sh -c '. "$1/assertions.sh"; bb_engine' sh "$here" \
  <"$scratch/engine-body" >"$scratch/claude"
chmod 755 "$scratch/claude"

# The generated stub must carry the version guard (its exact output) and the
# EOF break in its outer loop (the behavioral cases below are the real proof).
check "the stub carries the e2e version guard" \
  grep -q '2\.1\.0 (e2e-stub)' "$scratch/claude"
check "the stub breaks on real EOF (status <= 128)" grep -q 'bb_rc" -le 128' "$scratch/claude"

run_timed() { # run_timed <out-file> -- <command...>; stdin is /dev/null via the call
  local out=$1
  shift
  [ "${1:-}" = "--" ] && shift
  local start end elapsed rc
  start=$(date +%s.%N)
  set +e
  "$@" >"$out" 2>"$out.err" < /dev/null
  rc=$?
  set -e
  end=$(date +%s.%N)
  elapsed=$(awk -v s="$start" -v e="$end" 'BEGIN { printf "%.3f", e - s }')
  printf '%s' "$rc" >"$out.rc"
  printf '%s' "$elapsed" >"$out.secs"
}

export E2E_WORK=$scratch/work
export SPAWN_SESSION_ID=test-session
export SPAWN_EXECUTION_ID=exec-test-e2e-stub

echo "== 1: --version / -v answer immediately"
run_timed "$scratch/version" -- timeout 5 bash "$scratch/claude" --version
v_rc=$(cat "$scratch/version.rc")
v_secs=$(cat "$scratch/version.secs")
printf '  --version: rc=%s elapsed=%ss output=%q\n' "$v_rc" "$v_secs" "$(cat "$scratch/version")"
check "--version exits 0" [ "$v_rc" -eq 0 ]
check "--version prints the e2e stub version" grep -q '2\.1\.0 (e2e-stub)' "$scratch/version"
check "--version returns in under 1 s" awk -v t="$v_secs" 'BEGIN { exit !(t < 1.0) }'

run_timed "$scratch/vshort" -- timeout 5 bash "$scratch/claude" -v
vs_rc=$(cat "$scratch/vshort.rc")
vs_secs=$(cat "$scratch/vshort.secs")
printf '  -v: rc=%s elapsed=%ss output=%q\n' "$vs_rc" "$vs_secs" "$(cat "$scratch/vshort")"
check "-v exits 0" [ "$vs_rc" -eq 0 ]
check "-v prints the e2e stub version" grep -q '2\.1\.0 (e2e-stub)' "$scratch/vshort"
check "-v returns in under 1 s" awk -v t="$vs_secs" 'BEGIN { exit !(t < 1.0) }'

echo "== 2: stdin EOF (/dev/null) exits cleanly instead of spinning"
run_timed "$scratch/eof" -- timeout 2 bash "$scratch/claude"
eof_rc=$(cat "$scratch/eof.rc")
eof_secs=$(cat "$scratch/eof.secs")
printf '  EOF: rc=%s elapsed=%ss\n' "$eof_rc" "$eof_secs"
check "EOF run exits 0 (not the timeout's 124)" [ "$eof_rc" -eq 0 ]
check "EOF run finishes in under 1 s (no 100% CPU spin)" \
  awk -v t="$eof_secs" 'BEGIN { exit !(t < 1.0) }'

# A second EOF run under a hard 1 s timeout must not be killed: a spinning
# loop would hit `timeout` (rc 124) and burn a core for the whole second.
set +e
timeout 1 bash "$scratch/claude" </dev/null >"$scratch/eof2.out" 2>"$scratch/eof2.err"
eof2_rc=$?
set -e
check "EOF run survives a 1 s timeout without being killed" [ "$eof2_rc" -eq 0 ]

echo "== 3: a typed line is processed and pipe EOF ends the engine"
set +e
printf 'hello e2e-stub\n' | timeout 2 bash "$scratch/claude" \
  >"$scratch/pipe.out" 2>"$scratch/pipe.err"
pipe_rc=$?
set -e
check "piped line run exits 0" [ "$pipe_rc" -eq 0 ]
check "the typed line is echoed as a you: line" grep -q 'you: hello e2e-stub' "$scratch/pipe.out"
check "the welcome banner is printed" grep -q 'Welcome to Claude Code' "$scratch/pipe.out"

if [ "$failures" -gt 0 ]; then
  echo "$PROG: $failures check(s) failed" >&2
  exit 1
fi
echo "test-e2e-stub: all checks pass"
