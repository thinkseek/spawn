#!/bin/sh
set -eu
harness(){
echo "107: harness: $*" >&2
exit 2
}
command -v cargo >/dev/null 2>&1||harness "cargo is not installed"
tree=$(pwd)
[ -f "$tree/Cargo.toml" ]&&[ -d "$tree/crates/spawn-cli" ]||harness "run from the tree under test: no Cargo.toml and crates/spawn-cli under $tree"
runs=${SPAWN_107_RUNS:-96}
case $runs in ''|0|*[!0-9]*)harness "SPAWN_107_RUNS is not a whole number from 1: $runs";esac
p=serve::core_lines::drills::tests::
tests="${p}a_unit_call_is_argv_with_the_unit_after_the_double_dash
${p}a_unit_call_that_runs_over_is_killed_and_no_pass
${p}a_unit_call_whose_child_holds_the_output_ends_at_its_limit
${p}a_refused_name_is_never_run"
WORK=$(mktemp -d)
cleanup(){
chmod -R u+rwX "$WORK" 2>/dev/null||true
rm -rf "$WORK"
}
trap 'status=$?; set +e; cleanup; case $status in 0 | 1 | 2) exit "$status" ;; *) echo "107: harness: unexpected exit $status" >&2; exit 2 ;; esac' EXIT
trap 'exit 130' INT TERM
if ! (cd "$tree"&&cargo test --quiet -p spawn-cli --bin spawn --no-run --message-format=json) > \
"$WORK/build.json" 2>"$WORK/build.err";then
grep -E '^error' -A5 "$WORK/build.err"|head -n 40
echo "107: (1) the spawn-cli tests do not build" >&2
exit 1
fi
bin=$(grep -o '"executable":"[^"]*"' "$WORK/build.json"|sed 's/^"executable":"//; s/"$//'|grep '/spawn-[0-9a-f]*$'|tail -n 1)
[ -n "$bin" ]&&[ -x "$bin" ]||harness "no spawn-cli test executable in cargo's build output"
"$bin" --list --exact $tests >"$WORK/list" 2>&1||harness "listing the tests failed: $(head -c 300 "$WORK/list")"
for t in $tests;do
grep -qx "$t: test" "$WORK/list"||{
echo "107: (1) the test $t is not in spawn-cli's tests (a renamed test is a dropped test)" >&2
exit 1
}
done
i=0
while [ "$i" -lt "$runs" ];do
i=$((i+1))
tmp=$WORK/run-$i
mkdir "$tmp"
if TMPDIR=$tmp "$bin" --exact --test-threads=16 $tests >"$WORK/out" 2>&1;then
rm -rf "$tmp"
continue
fi
echo "107: (1) run $i of $runs failed:" >&2
grep -E -e '^test .* FAILED$' -e 'panicked at' -e 'Text file busy' -e '^(Ok|Err)\(' -e 'assertion' -e 'left:' -e 'right:' "$WORK/out"|head -n 16 >&2
exit 1
done
echo "107: $runs runs of the 4 tests that run a fake systemctl, 16 threads: every run passed"
