#!/usr/bin/env bash
# Shared offline test harness helpers for deploy/test-*.sh suites.
set -euo pipefail

failures=0
passed=0

pass() { printf 'ok   %s\n' "$*"; passed=$((passed + 1)); }
fail() { printf 'FAIL %s\n' "$*"; failures=$((failures + 1)); }

check() {
  local what=$1
  shift
  if "$@"; then pass "$what"; else fail "$what"; fi
}

assert_eq() {
  local what=$1 got=$2 want=$3
  if [ "$got" = "$want" ]; then pass "$what"; else fail "$what (got '$got', want '$want')"; fi
}

assert_grep() {
  local what=$1 needle=$2 file=$3
  if grep -Fq -- "$needle" "$file" 2>/dev/null; then pass "$what"
  else fail "$what (missing '$needle' in $file)"; fi
}

assert_not_grep() {
  local what=$1 needle=$2 file=$3
  if grep -Fq -- "$needle" "$file" 2>/dev/null; then fail "$what (unexpected '$needle' in $file)"
  else pass "$what"; fi
}

jq_ok() { jq -e "$1" "$2" >/dev/null; }

mk_exec() {
  mkdir -p "$(dirname "$1")"
  if [ "$#" -ge 2 ]; then printf '%s\n' "$2" >"$1"; else cat >"$1"; fi
  chmod 0755 -- "$1"
}

rm_tree() {
  python3 -I -c 'import os, shutil, sys
for p in sys.argv[1:]:
    if os.path.isdir(p) and not os.path.islink(p): shutil.rmtree(p, ignore_errors=True)
    elif os.path.lexists(p):
        try: os.unlink(p)
        except OSError: pass' "$@"
}

# guard_scratch_home <scratch> <real_home> <var_names...>
guard_scratch_home() {
  local gs_scratch gs_real gs_name gs_val
  gs_scratch=$(readlink -f -- "$1") && gs_real=$(readlink -f -- "$2") || {
    echo "test-common: refused: unresolved scratch/home path" >&2
    exit 2
  }
  shift 2
  for gs_name in "$@"; do
    gs_val=${!gs_name-}
    [ -n "$gs_val" ] || { echo "test-common: refused: $gs_name is empty" >&2; exit 2; }
    gs_val=$(readlink -m -- "$gs_val")
    case "$gs_val/" in "$gs_scratch"/*) ;; *)
      echo "test-common: refused: $gs_name $gs_val is not inside scratch $gs_scratch" >&2; exit 2 ;;
    esac
    case "$gs_val/" in "$gs_real"/*)
      echo "test-common: refused: $gs_name $gs_val is in real home $gs_real" >&2; exit 2 ;;
    esac
    case "$gs_real/" in "$gs_val"/*)
      echo "test-common: refused: $gs_name $gs_val holds real home $gs_real" >&2; exit 2 ;;
    esac
  done
}

finish_suite() {
  local name=$1
  echo "$name: $passed ok, $failures failed"
  [ "$failures" -eq 0 ]
}
