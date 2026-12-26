#!/bin/sh
# Practical exam l2-cairn-fence: sh check.sh <workspace>. Exit 0 pass, 1 fail, 2 harness.
set -u
ws=${1:?usage: check.sh <workspace>}
LC_ALL=C
export LC_ALL
src="$ws/fence.ca"
[ -f "$src" ] || { echo "l2-cairn-fence: no fence.ca"; exit 1; }

find_cairnc() {
    if [ -n "${CAIRNC_BIN:-}" ] && [ -x "$CAIRNC_BIN" ]; then
        printf '%s\n' "$CAIRNC_BIN"
        return 0
    fi
    if command -v cairnc >/dev/null 2>&1; then
        command -v cairnc
        return 0
    fi
    home_dir=${HOME:-}
    if [ -z "$home_dir" ] && [ -r /etc/passwd ]; then
        home_dir=$(awk -F: -v uid="$(id -u)" '$3 == uid { print $6; exit }' /etc/passwd)
    fi
    for cand in "${home_dir:+$home_dir/.local/bin/cairnc}" /usr/local/bin/cairnc /usr/bin/cairnc; do
        if [ -n "$cand" ] && [ -x "$cand" ]; then
            printf '%s\n' "$cand"
            return 0
        fi
    done
    return 1
}

cairnc_bin=$(find_cairnc) || { echo "l2-cairn-fence: cairnc not found"; exit 2; }
grep -q 'unit eval\.fence_guard v1' "$src" || { echo "l2-cairn-fence: missing unit eval.fence_guard v1"; exit 1; }
for op in evaluate_fencing next_epoch safe_grace_ms; do
    grep -q "op $op(" "$src" || { echo "l2-cairn-fence: missing op $op"; exit 1; }
done
rule_cnt=$(grep -c '^[[:space:]]*rule[[:space:]]' "$src" || true)
[ "$rule_cnt" -ge 7 ] || { echo "l2-cairn-fence: expected >= 7 formal rule clauses, got $rule_cnt"; exit 1; }

tmp=$(mktemp -d) || exit 2
trap 'rm -r "$tmp" 2>/dev/null || true' EXIT
mkdir -p "$tmp/home" "$tmp/zig-global" "$tmp/zig-local" || exit 2
if command -v timeout >/dev/null 2>&1; then
    HOME="$tmp/home" ZIG_GLOBAL_CACHE_DIR="$tmp/zig-global" ZIG_LOCAL_CACHE_DIR="$tmp/zig-local" \
        timeout 25 "$cairnc_bin" verify "$src" --out "$tmp/out" >"$tmp/log" 2>&1 || {
        echo "l2-cairn-fence: cairnc verify failed"; exit 1; }
else
    HOME="$tmp/home" ZIG_GLOBAL_CACHE_DIR="$tmp/zig-global" ZIG_LOCAL_CACHE_DIR="$tmp/zig-local" \
        "$cairnc_bin" verify "$src" --out "$tmp/out" >"$tmp/log" 2>&1 || {
        echo "l2-cairn-fence: cairnc verify failed"; exit 1; }
fi
echo "l2-cairn-fence: pass"
