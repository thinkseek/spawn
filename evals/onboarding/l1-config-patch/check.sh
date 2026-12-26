#!/bin/sh
# Exam l1-config-patch: sh check.sh <workspace>. Exit 0 pass, 1 fail, 2 harness.
set -u
ws=${1:?usage: check.sh <workspace>}
LC_ALL=C
export LC_ALL
[ -f "$ws/patch_ini.sh" ] || { echo "l1-config-patch: no patch_ini.sh"; exit 1; }
tmp=$(mktemp -d) || exit 2
trap 'rm -r "$tmp" 2>/dev/null || true' EXIT
run() {
    if command -v timeout >/dev/null 2>&1; then timeout 20 sh "$@"; else sh "$@"; fi
}
check_case() {
    name=$1; shift
    run "$ws/patch_ini.sh" "$@" <"$tmp/in" >"$tmp/got" 2>"$tmp/err" || {
        echo "l1-config-patch: $name: exited non-zero"; exit 1; }
    cmp -s "$tmp/want" "$tmp/got" || {
        echo "l1-config-patch: $name: mismatch"
        diff "$tmp/want" "$tmp/got" | head -n 12; exit 1; }
}

cat >"$tmp/in" <<'EOF'
# top comment
[alpha]
mode=fast
url = https://old.example/a

[beta]
; beta comment
mode=slow
timeout=30

[gamma]
mode=fast
EOF

cat >"$tmp/want" <<'EOF'
# top comment
[alpha]
mode=fast
url = https://old.example/a

[beta]
; beta comment
mode=turbo
timeout=30

[gamma]
mode=fast
EOF
check_case update-middle beta mode turbo

cat >"$tmp/want" <<'EOF'
# top comment
[alpha]
mode=fast
url = https://new.example/x?a=1&b=2

[beta]
; beta comment
mode=slow
timeout=30

[gamma]
mode=fast
EOF
check_case preserve-space-and-eq alpha url 'https://new.example/x?a=1&b=2'

cat >"$tmp/want" <<'EOF'
# top comment
[alpha]
mode=fast
url = https://old.example/a

[beta]
; beta comment
mode=slow
timeout=30
retries=3

[gamma]
mode=fast
EOF
check_case append-key beta retries 3

cat >"$tmp/want" <<'EOF'
# top comment
[alpha]
mode=fast
url = https://old.example/a

[beta]
; beta comment
mode=slow
timeout=30

[gamma]
mode=fast

[delta]
endpoint=http://127.0.0.1:8080/v1
EOF
check_case append-section delta endpoint 'http://127.0.0.1:8080/v1'

: >"$tmp/in"
cat >"$tmp/want" <<'EOF'
[router]
mode=effect_first
EOF
check_case empty-input router mode effect_first

echo "l1-config-patch: pass"
