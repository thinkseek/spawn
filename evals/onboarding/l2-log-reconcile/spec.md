# l2-log-reconcile

Write `reconcile.sh`, a POSIX `sh` script (it may use `awk`, `sed`, `sort`,
`tr`) that reads tab-separated task event lines from standard input:

    <event_id><TAB><preset_id><TAB><status><TAB><exec_secs>

Ignore blank lines and lines starting with `#`.

Rules:

1. Deduplicate by `<event_id>`: keep only the first occurrence of each
   `<event_id>` and ignore subsequent duplicates.
2. `<status>` is one of `clean_pass`, `over_budget`, `quality_rejected`, or
   `infra_fault`.
3. `infra_fault` events are excluded from model evaluation (`judged`,
   `clean_pass`, `over_budget`, `quality_rejected`, and `p80_exec_secs`).
4. For every `<preset_id>` with at least 1 judged event, emit one TSV line,
   sorted by `<preset_id>` in ASCII (`LC_ALL=C`) order:

       <preset_id><TAB><judged><TAB><clean_pass><TAB><over_budget><TAB><quality_rejected><TAB><clean_pass_bps><TAB><p80_exec_secs>

   where:
   - `clean_pass_bps = floor((clean_pass * 10000) / judged)`
   - `p80_exec_secs` is the nearest-rank 80th percentile of `<exec_secs>`
     across all judged events for that preset sorted ascending:
     1-indexed rank `floor((n * 80 + 99) / 100)` (equivalent to `ceil(0.8*n)`).
5. Exit 0 (output is empty if no judged events remain).
