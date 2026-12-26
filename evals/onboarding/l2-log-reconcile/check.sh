#!/bin/sh
# Exam l2-log-reconcile: sh check.sh <workspace>. Exit 0 pass, 1 fail, 2 harness.
set -u
ws=${1:?usage: check.sh <workspace>}
LC_ALL=C
export LC_ALL
[ -f "$ws/reconcile.sh" ] || { echo "l2-log-reconcile: no reconcile.sh"; exit 1; }
tmp=$(mktemp -d) || exit 2
trap 'rm -r "$tmp" 2>/dev/null || true' EXIT
run() {
    if command -v timeout >/dev/null 2>&1; then timeout 20 sh "$@"; else sh "$@"; fi
}
check_case() {
    name=$1
    run "$ws/reconcile.sh" <"$tmp/in" >"$tmp/got" 2>"$tmp/err" || {
        echo "l2-log-reconcile: $name: exited non-zero"; exit 1; }
    cmp -s "$tmp/want" "$tmp/got" || {
        echo "l2-log-reconcile: $name: mismatch"
        diff "$tmp/want" "$tmp/got" | head -n 12; exit 1; }
}

printf '# event stream\n' >"$tmp/in"
printf '%s\t%s\t%s\t%s\n' \
    e1 slow-pi clean_pass 400 \
    e2 fast-cc clean_pass 60 \
    e3 slow-pi over_budget 500 \
    e2 fast-cc clean_pass 60 \
    e4 infra-only infra_fault 999 \
    e5 slow-pi quality_rejected 420 \
    e6 fast-cc clean_pass 90 \
    e7 slow-pi infra_fault 800 \
    e8 slow-pi clean_pass 380 \
    e9 fast-cc clean_pass 70 \
    e10 slow-pi over_budget 510 \
    e11 fast-cc clean_pass 80 \
    e12 fast-cc clean_pass 100 >>"$tmp/in"
printf '\n' >>"$tmp/in"

printf '%s\t%d\t%d\t%d\t%d\t%d\t%d\n' \
    fast-cc 5 5 0 0 10000 90 \
    slow-pi 5 2 2 1 4000 500 >"$tmp/want"
check_case mixed-dedup-and-infra

# Boundary: n=6 -> ceil(4.8)=5th sorted duration; n=1 -> 1st.
printf '%s\t%s\t%s\t%s\n' \
    a1 p6 clean_pass 10 \
    a2 p6 clean_pass 20 \
    a3 p6 clean_pass 30 \
    a4 p6 clean_pass 40 \
    a5 p6 quality_rejected 50 \
    a6 p6 over_budget 600 \
    b1 p1 clean_pass 77 >"$tmp/in"
printf '%s\t%d\t%d\t%d\t%d\t%d\t%d\n' \
    p1 1 1 0 0 10000 77 \
    p6 6 4 1 1 6666 50 >"$tmp/want"
check_case boundary-quantiles

printf '# only infra\nx1\tp\tinfra_fault\t10\n' >"$tmp/in"
: >"$tmp/want"
check_case only-infra

echo "l2-log-reconcile: pass"
