#!/usr/bin/env bash
# Offline contract tests for resident task-state waits lifted from scripts/e2e.sh.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=deploy/test-common.sh
. "$here/../deploy/test-common.sh"

e2e=${1:-$here/e2e.sh}
[ -r "$e2e" ] || { echo "test-e2e-waits: no $e2e" >&2; exit 2; }
work=$(mktemp -d)
trap 'rm_tree "$work"' EXIT

lift() {
  local lines
  lines=$(grep -F -- "$1" "$e2e") || { echo "test-e2e-waits: no line with $1 in $e2e" >&2; exit 2; }
  [ "$(printf '%s\n' "$lines" | wc -l)" -eq 1 ] || { echo "test-e2e-waits: $1 on several lines" >&2; exit 2; }
  printf '%s\n' "$lines" | sed -E 's/^wait_for [0-9]+ /wait_for 2 /'
}
{
  sed -n '/^wait_for() {$/,/^}$/p' "$e2e"
  grep -E '^(task_state|state_is)\(\) ' "$e2e"
  sed -n '/^state_in() {$/,/^}$/p' "$e2e"
} >"$work/helpers.sh"
if ! grep -q '^wait_for() {' "$work/helpers.sh" || ! grep -q '^task_state() ' "$work/helpers.sh"; then
  echo "test-e2e-waits: helpers not found in $e2e" >&2
  exit 2
fi
# shellcheck disable=SC2016
{
  printf 'first_wait() {\n%s\n}\n' "$(lift 'wait_for 60 "task $t1 to be delivered"')"
  printf 'one_at_a_time() {\n%s\n}\n' "$(lift 'fail "the resident got two tasks at once"')"
  printf 'second_wait() {\n%s\n}\n' "$(lift '"task $t2 to be delivered after $t1"')"
} >"$work/lines.sh"

check_wait() {
  local name=$1 s1=$2 s2=$3 steps=$4 expected=$5 got
  got=$(
    # shellcheck disable=SC2034,SC2317
    t1=1 t2=2
    # shellcheck disable=SC2317
    board() { printf '{"missions":[{"tasks":[{"id":1,"state":"%s"},{"id":2,"state":"%s"}]}]}\n' "$s1" "$s2"; }
    # shellcheck disable=SC2317
    fail() { echo "$*"; exit 1; }
    # shellcheck source=/dev/null
    . "$work/helpers.sh"
    # shellcheck source=/dev/null
    . "$work/lines.sh"
    for step in $steps; do "$step"; done
    echo ok
  ) || true
  assert_eq "$name" "$got" "$expected"
}

check_wait "(1) task 1 already reported at first poll" reported assigned "first_wait one_at_a_time" ok
check_wait "(1) task 1 delivered at first poll" delivered assigned "first_wait one_at_a_time" ok
check_wait "(2) two tasks delivered at once" delivered delivered "first_wait one_at_a_time" \
  "the resident got two tasks at once"
check_wait "(3) task 1 never delivered" assigned assigned "first_wait" \
  "timed out waiting for task 1 to be delivered"
check_wait "(4) task 2 already reported at first poll" accepted reported "second_wait" ok

finish_suite "test-e2e-waits"
