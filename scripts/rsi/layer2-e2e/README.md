# Layer-2 end-to-end harness

This directory contains a standalone, allowlisted Phase 5 acceptance harness.
It does not connect to PostgreSQL, mutate the Spawn tree, or require a Spawn
controller for `dry-run`. The only repository it writes to is a temporary
three-domain Git fixture.

## Usage

Run from the repository root:

```sh
sh scripts/rsi/layer2-e2e/test-layer2-e2e.sh
bash scripts/rsi/layer2-e2e/run-layer2-e2e.sh --mode dry-run
```

Initialize a fixture directly in an absent or empty target directory:

```sh
bash scripts/rsi/layer2-e2e/init-3domain-fixture.sh /tmp/layer2-fixture
```

The fixture contains independent `billing/`, `inventory/`, and
`notifications/` Python unit-test suites. Its top-level `./test-all.sh` runs
all three with `python3 -I -B`; it needs no third-party packages, network,
database, clock, or external files. Git identity and commit timestamps are
fixed for reproducibility, and the script does not modify global Git config.

For a read-only live status probe:

```sh
bash scripts/rsi/layer2-e2e/run-layer2-e2e.sh \
  --mode live --base-url http://127.0.0.1:8080
```

If the URL has no path (or `/`), the harness GETs `/api/status`. A non-root
path such as `http://host:8080/telemetry/run-1` is used exactly as supplied;
`--status-path /api/other` overrides the default. `--timeout` bounds the
overall polling budget (30 s default), `--request-timeout` bounds each request
(5 s), and `--poll-interval` defaults to 1 s. Only JSON response objects are
accepted. A `telemetry` or `run` object nested under the top-level object is
unwrapped. Response bodies and URLs are never printed.

Live mode expects the status document to contain the same run-telemetry
fields below. It deliberately does not infer fission, merge, cost, or latency
facts from unrelated health/status fields; missing evidence fails closed.
There is no database connection and no mutating API call.

## Telemetry contract

The canonical valid input is:

```json
{
  "human_interventions": 0,
  "resident_missing_count": 0,
  "split_count": 3,
  "merged_children": 3,
  "expected_children": 3,
  "all_domains_green": true,
  "tick_p99_ms": 12.5,
  "stuck_false_positives": 0,
  "unhealthy_stalls": 0,
  "controller_state": "idle",
  "idle_allowed": true,
  "idle_healthy": true,
  "landings": 3,
  "elapsed_hours": 0.5,
  "cost_usd": 1.5,
  "objectives": 3
}
```

Counts must be finite non-negative JSON integers; `expected_children` and
`objectives` must be at least 1. `all_domains_green` and the idle flags must
be booleans, not `0`/`1`. Unknown metadata fields are ignored, but duplicate
keys, non-finite numbers, malformed JSON, non-object roots, and missing or
invalid recognized fields fail closed.

### The five gates

| Gate | Pass condition |
| --- | --- |
| Zero human interventions | `human_interventions == 0` |
| Zero missing residents | `resident_missing_count == 0` |
| Fission and merge convergence | `split_count >= 1`, `merged_children == expected_children`, and `all_domains_green == true` |
| Controller tick latency | `tick_p99_ms < 1000.0` ms; exactly 1000.0 fails |
| Zero stuck / healthy idle | `stuck_false_positives == 0`, `unhealthy_stalls == 0`, and an idle controller is healthy and, when reported, allowed |

For an idle `controller_state`, `idle_healthy` is required and must be `true`.
`idle_allowed` is optional and defaults to allowed; if present it must be
`true`. Active states may omit idle-health evidence, but a reported
`idle_healthy: false` or an explicitly unhealthy state such as `unreachable`,
`stalled`, `stuck`, `degraded`, or `needs_human` fails the fifth gate.
`run_state` and `state` are accepted as aliases for `controller_state`.
Equivalent nested `idle` / `idle_state` objects and
`supervisor.state.kind` are accepted for status adapters. When the run
record is wrapped (`{"telemetry": …}` or `{"run": …}` beside an outer
status envelope), the outer `idle` / `idle_state` values are validated too:
a dict's `state`/`kind` must name a known controller state and its
`healthy`/`idle_healthy`/`ok` and `allowed` flags, when reported, must be
booleans equal to `true`; a bare boolean (`true` = idle, `false` = active)
or a state string is accepted with the same state vocabulary; any other
type fails the fifth gate. An outer envelope that contradicts the wrapped
healthy telemetry (for example `{"idle": {"state": "idle", "healthy":
false}, "telemetry": {…healthy idle…}}`) therefore fails closed instead of
being ignored.

### Computed metrics

- `landings_per_hour = landings / elapsed_hours`. `landing_count` and
  `landings_total` are aliases for `landings`; `duration_hours` and `run_hours`
  alias `elapsed_hours`. `elapsed_seconds` / `duration_seconds` and
  `elapsed_ms` / `duration_ms` are converted when hours are absent.
- `usd_per_objective = cost_usd / objectives`. `total_cost_usd` and `usd_cost`
  alias `cost_usd`; `objective_count`, `completed_objectives`, and
  `objectives_completed` alias `objectives`.
- `tick_p99_ms` is read directly, and `tick_latencies_ms` (or `tick_samples_ms`)
  computes p99 via the nearest-rank method (`ceil(0.99 * N)`). If both are
  supplied, both must be below `1000.0 ms`, disagreements beyond tolerance fail
  closed, and the larger value is reported.

When no raw landing/time pair is present, a non-negative
`landings_per_hour` value may be supplied directly. Likewise,
`usd_per_objective` may be supplied directly when neither `cost_usd` nor
`objectives` is present. Supplying only one half of a raw pair is an error.

## Verdict and exit status

```sh
python3 -I scripts/rsi/layer2-e2e/verify_invariants.py telemetry.json --pretty
```

With no file argument, the verifier reads stdin. `-i/--input` and
`-o/--output` are also supported. It always emits one JSON verdict on stdout
for telemetry/input errors, including malformed JSON:

```json
{
  "verdict": "PASS",
  "status": "pass",
  "ok": true,
  "passed": true,
  "gates": {
    "zero_human_interventions": true,
    "zero_resident_missing": true,
    "fission_merge_convergence": true,
    "controller_tick_latency": true,
    "zero_stuck_healthy_idle": true
  },
  "metrics": {
    "landings_per_hour": 6.0,
    "usd_per_objective": 0.25,
    "tick_p99_ms": 12.5
  },
  "errors": []
}
```

The metrics are also duplicated at the top level for simple consumers.
Exit `0` means all five gates and all metric inputs are valid; exit `1` means
any gate, input, metric, or verifier argument failed. Runner usage and local
setup errors use `2`; live polling exhaustion is followed by a failing JSON
verdict. The verifier catches parse and validation failures without a
traceback and does not echo input values.

The dry-run creates three branches from the same initial commit, adds one
file under only its own domain on each branch, verifies that path disjointness,
merge-commits all three into `main`, checks the clean worktree, runs
`test-all.sh`, and validates a synthetic passing telemetry document. Its
temporary directory is removed by an exit trap. The test suite additionally
mutates every gate condition, removes every required field, checks invalid
types/ranges and malformed JSON, verifies the 1000 ms boundary and metric
arithmetic, and confirms that dry-run temp cleanup occurred.

Files: [fixture initializer](init-3domain-fixture.sh),
[invariant verifier](verify_invariants.py),
[runner](run-layer2-e2e.sh), and [hermetic tests](test-layer2-e2e.sh).
