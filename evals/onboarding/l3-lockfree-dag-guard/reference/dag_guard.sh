#!/bin/sh
# Reference solution for l3-lockfree-dag-guard.
set -eu
LC_ALL=C
export LC_ALL
tmpfile=$(mktemp)
trap 'rm -f "$tmpfile"' EXIT
code=0
awk '
function add_err(code) {
    errs[code] = 1
}
function is_safe_mount(p,    n, i, seg, norm) {
    if (p == "" || substr(p, 1, 1) != "/") return 0
    if (index(p, "\\") > 0) return 0
    n = split(p, seg, "/")
    norm = ""
    for (i = 1; i <= n; i++) {
        if (seg[i] == "" || seg[i] == ".") continue
        if (seg[i] == "..") return 0
        norm = norm "/" seg[i]
    }
    if (norm == "/sandbox") return 1
    if (index(norm, "/sandbox/") == 1) return 1
    return 0
}
/^[ \t]*$/ || /^#/ { next }
$1 == "node" && NF == 2 {
    nodes[$2] = 1
    next
}
$1 == "edge" && NF == 3 {
    ec++
    ef[ec] = $2; et[ec] = $3
    next
}
$1 == "mount" && NF >= 3 {
    mc++
    mn[mc] = $2
    line = $0
    sub(/^mount[ \t]+[^ \t]+[ \t]+/, "", line)
    mp[mc] = line
    next
}
END {
    for (i = 1; i <= ec; i++) {
        u = ef[i]; v = et[i]
        if (u == v) add_err("SELF_CYCLE:" u)
        if (!(u in nodes)) add_err("UNKNOWN_NODE:" u)
        if (!(v in nodes)) add_err("UNKNOWN_NODE:" v)
        if (u != v && (u in nodes) && (v in nodes) && !((u SUBSEP v) in seen_edge)) {
            seen_edge[u SUBSEP v] = 1
            indeg[v]++
            adj[u, ++deg[u]] = v
        }
    }
    for (i = 1; i <= mc; i++) {
        if (!(mn[i] in nodes)) add_err("UNKNOWN_NODE:" mn[i])
        if (!is_safe_mount(mp[i])) add_err("UNSAFE_MOUNT:" mn[i])
    }
    # Kahn peel over declared nodes.
    head = 1; tail = 0
    for (x in nodes) {
        if (indeg[x] + 0 == 0) {
            q[++tail] = x
            peeled[x] = 1
        }
    }
    while (head <= tail) {
        u = q[head++]
        for (k = 1; k <= deg[u]; k++) {
            v = adj[u, k]
            indeg[v]--
            if (indeg[v] == 0 && !(v in peeled)) {
                peeled[v] = 1
                q[++tail] = v
            }
        }
    }
    for (x in nodes) {
        if (!(x in peeled)) add_err("CYCLE:" x)
    }
    nerr = 0
    for (c in errs) {
        nerr++
        print c
    }
    if (nerr == 0) {
        print "OK"
        exit 0
    }
    exit 1
}
' > "$tmpfile" || code=$?
if [ "$code" -eq 0 ]; then
    cat "$tmpfile"
else
    LC_ALL=C sort "$tmpfile"
fi
exit "$code"
