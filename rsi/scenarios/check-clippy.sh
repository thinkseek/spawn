#!/bin/sh
# Check: workspace rustfmt and cargo clippy with no warnings.
set -eu
log=$(mktemp)
trap 'rm -f "$log"' EXIT
if ! cargo fmt --all -- --check >"$log" 2>&1; then
    echo "check-clippy: FAIL: rustfmt diff detected (run 'cargo fmt --all'):"
    head -n 20 "$log"
    exit 1
fi
set -- --workspace
if [ -n "${SPAWN_GATE_IMPACTED_CRATES-}" ]; then
    known_crates=$(awk '
        /^\[package\][[:space:]]*$/ { in_pkg=1; next }
        /^\[/ { in_pkg=0 }
        in_pkg && /^[[:space:]]*name[[:space:]]*=[[:space:]]*"[a-zA-Z0-9_-]+"/ {
            sub(/^[^"]*"/, ""); sub(/".*$/, ""); print
        }
    ' Cargo.toml crates/*/Cargo.toml 2>/dev/null || true)
    valid=1
    tmp_scope=""
    old_ifs=$IFS
    IFS=','
    for crate in $SPAWN_GATE_IMPACTED_CRATES; do
        case "$crate" in
        "" | *[!a-zA-Z0-9_-]*)
            valid=0
            break
            ;;
        esac
        if printf '%s\n' "$known_crates" | grep -qxF -- "$crate"; then
            tmp_scope="$tmp_scope -p $crate"
        else
            valid=0
            break
        fi
    done
    IFS=$old_ifs
    if [ "$valid" = 1 ] && [ -n "$tmp_scope" ]; then
        # shellcheck disable=SC2086 # tokens are strictly [a-zA-Z0-9_-]+ above
        set -- $tmp_scope
    fi
fi
if ! cargo clippy --quiet "$@" --all-targets >"$log" 2>&1; then
    tail -n 30 "$log"
    exit 1
fi
if grep -qE '^(warning|error)' "$log"; then
    grep -E '^(warning|error)' -A4 "$log" | head -n 30
    exit 1
fi
