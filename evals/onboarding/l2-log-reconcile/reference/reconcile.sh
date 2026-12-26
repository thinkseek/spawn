#!/bin/sh
# Reference solution for l2-log-reconcile.
set -eu
LC_ALL=C
export LC_ALL
awk -F'\t' '
/^[ \t]*$/ || /^#/ { next }
{
    eid = $1; preset = $2; status = $3; secs = $4 + 0
    if (eid in seen) next
    seen[eid] = 1
    if (status == "infra_fault") next
    judged[preset]++
    if (status == "clean_pass") clean[preset]++
    else if (status == "over_budget") timeout[preset]++
    else if (status == "quality_rejected") rework[preset]++
    cnt[preset]++
    dur[preset, cnt[preset]] = secs
}
END {
    for (p in judged) {
        n = judged[p]
        # Insertion sort numeric durations for preset p.
        for (i = 2; i <= n; i++) {
            v = dur[p, i]
            j = i - 1
            while (j >= 1 && dur[p, j] > v) {
                dur[p, j + 1] = dur[p, j]
                j--
            }
            dur[p, j + 1] = v
        }
        rank = int((n * 80 + 99) / 100)
        if (rank < 1) rank = 1
        if (rank > n) rank = n
        c = clean[p] + 0
        t = timeout[p] + 0
        r = rework[p] + 0
        bps = int((c * 10000) / n)
        printf "%s\t%d\t%d\t%d\t%d\t%d\t%d\n", p, n, c, t, r, bps, dur[p, rank]
    }
}
' | sort -t "$(printf '\t')" -k1,1
