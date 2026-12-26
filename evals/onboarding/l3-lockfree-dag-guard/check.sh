#!/bin/sh
# Exam l3-lockfree-dag-guard: sh check.sh <workspace>. Exit 0 pass, 1 fail, 2 harness.
set -u
ws=${1:?usage: check.sh <workspace>}
LC_ALL=C
export LC_ALL
[ -f "$ws/dag_guard.sh" ] || { echo "l3-lockfree-dag-guard: no dag_guard.sh"; exit 1; }
tmp=$(mktemp -d) || exit 2
trap 'rm -r "$tmp" 2>/dev/null || true' EXIT
run() {
    if command -v timeout >/dev/null 2>&1; then timeout 20 sh "$@"; else sh "$@"; fi
}
check_case() {
    name=$1; want_code=$2
    code=0
    run "$ws/dag_guard.sh" <"$tmp/in" >"$tmp/got" 2>"$tmp/err" || code=$?
    if [ "$code" != "$want_code" ]; then
        echo "l3-lockfree-dag-guard: $name: exit $code, not $want_code"; exit 1
    fi
    cmp -s "$tmp/want" "$tmp/got" || {
        echo "l3-lockfree-dag-guard: $name: mismatch"
        diff "$tmp/want" "$tmp/got" | head -n 12; exit 1; }
}

cat >"$tmp/in" <<'EOF'
# valid DAG and confined mounts
node build
node test
node ship
edge build test
edge test ship
mount build /sandbox
mount test /sandbox/
mount ship /sandbox//artifacts/./out
EOF
printf 'OK\n' >"$tmp/want"
check_case valid-manifest 0

cat >"$tmp/in" <<'EOF'
node a
node b
node c
node d
edge a b
edge b c
edge c b
edge c d
edge d d
edge a ghost
mount a /sandbox/../etc/passwd
mount b /sandbox//sub/../../etc
mount c sandbox/rel
mount d /sandbox2/escape
mount phantom /sandbox\escape
EOF
printf '%s\n' \
    CYCLE:b \
    CYCLE:c \
    CYCLE:d \
    SELF_CYCLE:d \
    UNKNOWN_NODE:ghost \
    UNKNOWN_NODE:phantom \
    UNSAFE_MOUNT:a \
    UNSAFE_MOUNT:b \
    UNSAFE_MOUNT:c \
    UNSAFE_MOUNT:d \
    UNSAFE_MOUNT:phantom >"$tmp/want"
check_case combined-violations 1

cat >"$tmp/in" <<'EOF'
node ok
mount ok /sandbox/.
mount ok /sandbox/work/sub
EOF
printf 'OK\n' >"$tmp/want"
check_case safe-dot-mounts 0

cat >"$tmp/in" <<'EOF'
node x
mount x /etc/hosts
mount x /sandbox/..
EOF
printf 'UNSAFE_MOUNT:x\n' >"$tmp/want"
check_case dedup-unsafe-mount 1

echo "l3-lockfree-dag-guard: pass"
