#!/bin/sh
# Reference solution for l1-config-patch.
set -eu
[ "$#" -eq 3 ] || { echo "usage: patch_ini.sh <section> <key> <value>" >&2; exit 2; }
P_SEC=$1 P_KEY=$2 P_VAL=$3 exec awk '
function is_header(line,    s) {
    s = line
    sub(/^[ \t]+/, "", s)
    sub(/[ \t]+$/, "", s)
    return (s ~ /^\[[^]]+\]$/)
}
function header_name(line,    s) {
    s = line
    sub(/^[ \t]+\[/, "[", s)
    sub(/\][ \t]+$/, "]", s)
    return substr(s, 2, length(s) - 2)
}
BEGIN {
    sec = ENVIRON["P_SEC"]
    key = ENVIRON["P_KEY"]
    val = ENVIRON["P_VAL"]
    n = 0; in_sec = 0; found_sec = 0; updated = 0; last_nb = 0
}
{
    lines[++n] = $0
    if (is_header($0)) {
        if (in_sec && !updated) {
            insert_at = last_nb
        }
        if (header_name($0) == sec) {
            in_sec = 1; found_sec = 1; last_nb = n
        } else {
            in_sec = 0
        }
        next
    }
    if (in_sec) {
        if ($0 ~ /[^ \t]/) last_nb = n
        raw = $0
        sub(/^[ \t]+/, "", raw)
        if (raw !~ /^[#;]/ && !updated) {
            eq = index(raw, "=")
            if (eq > 0) {
                lhs = substr(raw, 1, eq - 1)
                sub(/[ \t]+$/, "", lhs)
                if (lhs == key) {
                    full_eq = index($0, "=")
                    prefix = substr($0, 1, full_eq)
                    if (substr($0, full_eq + 1, 1) == " ") prefix = prefix " "
                    lines[n] = prefix val
                    updated = 1
                }
            }
        }
    }
}
END {
    if (in_sec && !updated) insert_at = last_nb
    for (i = 1; i <= n; i++) {
        print lines[i]
        if (found_sec && !updated && i == insert_at) {
            print key "=" val
        }
    }
    if (!found_sec) {
        if (n > 0 && lines[n] ~ /[^ \t]/) print ""
        print "[" sec "]"
        print key "=" val
    }
}
'
