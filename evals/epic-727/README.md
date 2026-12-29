# Epic #727 isolated eight-scenario proof harness

This directory contains the zero-mock implementation harness for the eight
end-to-end scenarios in [`thinkseek/spawn#727`](https://github.com/thinkseek/spawn/issues/727).

The harness drives the real `spawn` binary, a disposable PostgreSQL 16 cluster,
and an isolated `spawn serve` process. It does **not** mock Spawn internals.
External peers are explicit isolated simulations:

- a local HTTP receiver stands in for a vendor/model endpoint;
- a local Unix-socket HTTP server implements the minimal Keep agent state used
  by `GET /api/subscriptions`;
- database-backed node/job fixtures stand in for real `spawn-node` hosts.

Those simulations are recorded in every scorecard result and must not be read
as live vendor, Keep, node, or production proof.

## Run

From a clean checkout, build both executables into a **new external target**
(the `mkdir` without `-p` deliberately refuses an existing target). Stamp the
full HEAD into `spawn version` and capture the two binary hashes at build time:

```sh
set -eu
test -z "$(git status --porcelain)"
head=$(git rev-parse HEAD)
export PATH="$HOME/.cargo/bin:/data00/spawn-gate-toolchain/current/bin:$PATH"
export CARGO_TARGET_DIR=/data01/autoprogram/w5-target/w5-1
export TMPDIR=/data01/autoprogram/w5-tmp/w5-1
mkdir -p "$(dirname "$CARGO_TARGET_DIR")" "$TMPDIR"
mkdir "$CARGO_TARGET_DIR"
SPAWN_BUILD_SHA="$head" cargo build --locked --bin spawn --bin spawn-hc
test "$(git rev-parse HEAD)" = "$head"
test -z "$(git status --porcelain)"
(cd "$CARGO_TARGET_DIR/debug" && { printf '%s\n' "$head"; sha256sum spawn spawn-hc; } > epic-727.build)

python3 -I evals/epic-727/run_scenarios.py \
  --cargo-target-dir "$CARGO_TARGET_DIR" \
  --out /data01/autoprogram/artifacts/wave5/epic-727-scorecard.json
```

To reuse a trusted build, keep `spawn`, its sibling `spawn-hc`, and the original
`epic-727.build` together; pass `--spawn-bin /path/to/spawn`. Do not regenerate
a receipt for an unknown binary. Before database setup the harness compares the
receipt's commit and both hashes, and independently requires the full compiled
SHA from `spawn version` to equal checkout HEAD. `spawn-hc` does not expose a
Spawn commit; its provenance comes from the same-build receipt, not its version.

The script:

1. chooses ephemeral loopback PostgreSQL and HTTP ports outside the protected
   host set `{5432, 15432, 15433, 55510}` (it loops until an unprotected port
   is returned);
2. creates `/data01/autoprogram/w5-pg/w5-1` with `initdb` and writes an
   ownership marker `.epic727-pg-owner` inside the data directory;
3. runs `spawn init-db` with a generated owner password held only in the child
   process environment;
4. starts `spawn serve` on another ephemeral loopback port;
5. executes S1–S8 against real CLI, HTTP, and PostgreSQL paths;
6. stops PostgreSQL with `pg_ctl -m fast -w stop`;
7. removes the PG directory with Python `shutil.rmtree` **only** when the
   ownership marker is present and the postmaster is confirmed stopped;
8. writes the redacted JSON scorecard.

### Fail-closed data-directory safety

The harness never runs `rm -rf` and never deletes a PostgreSQL directory it
cannot prove it created. If `--pg-root` is non-empty and lacks
`.epic727-pg-owner`, setup fails closed with an error instead of deleting it.
If `pg_ctl stop` returns non-zero or `postmaster.pid` still names a live
process after the fast stop, teardown **refuses** to remove the directory,
leaves it in place, and records the refusal in
`isolation.teardown_errors` in the scorecard. The serve log file handle is
closed when `spawn serve` stops.

The runtime uses an allowlisted environment: neither ambient `SPAWN_DATABASE_URL`
nor `SPAWN_SERVE_DATABASE_URL` can select a database. Before migration, the
harness checks the server's port and data directory and reads its actual version.
The scorecard never contains the database password, URL userinfo, signing key material, or
raw credential values. Every account identifier — including all
`observed.audit` rows and any string nested in evidence — is masked with the
same first-character/`***@domain` form used by the subscription pool view, and
a recursive email/secret redactor runs over the whole scorecard.

## Scenario coverage

| ID | Scenario | Real product paths exercised |
| --- | --- | --- |
| S1 | 接入即用 | `policy account/grant/dispatch`, task creation, `/api/subscriptions`, `/api/tasks`, `/api/home`, revocation |
| S2 | 单账号耗尽 | locked-account wait; lock refuses a fallback candidate **before** it is cleared; authorized independent bounded pool; real outbound receipt; same-idempotency-key paid replay blocked at the reservation boundary and subscription replay blocked by the dedicated `spawn_dispatch_idempotency` fence. S2 executes **2 total isolated vendor calls — 1 metered paid fallback + 1 subscription** — and both are strictly once-only on replay (`vendor_calls == 2` for the scenario, `1` per boundary); masked audit |
| S3 | 所有订阅耗尽 | subscription and unauthorized PAYG denials with a vendor URL configured; zero outbound calls; `/api/missions` folds a SQL-seeded `retry_scheduled` event into one pending attempt with the same deadline across a **serve** restart. The supervisor does not produce the event, consume a wake or enqueue a successor. |
| S4 | 节点中断 | checkpoint API **body** digest/field assertions, remote-agent enqueue/recover, lease fencing, stale result rejection, recovery onto a distinct replacement node `w5-node-s4-b`; failed recovery is a hard FAIL |
| S5 | 模型交接 | cross-project 403 refusal, approved handoff, persisted `spec->'handoff'` goal/constraints/progress/attribution fields, CLI recovery, target-model persistence, asserted `grade route` JSON |
| S6 | 离线一夜 | interval misfire skip/catch-up, event deduplication, automation reconciliation, draft-only outbound block |
| S7 | 单次对账 | 17-execution coverage matrix, model mismatch, bill import/idempotency, pool-level bill allocation vs missing per-execution receipt linkage, EUR FX unreconciled state, timeout duplicate-charge flag with `auto_reversed is false` |
| S8 | Live 可追溯 | signed feature baseline, trust-anchor reuse, tampered-proof reuse rejection, deploy facts, live anchor, runtime probe |

S2 proves once-only replay on both real product boundaries: metered paid
admission via its unique budget reservation, and subscription admission via
the dedicated `spawn_dispatch_idempotency` outbound fence (the replay is
refused with `outbound_already_dispatched` and the fence stays `outbound`).
Across the whole scenario the isolated vendor endpoint receives exactly
**2** calls in total — one for the metered paid fallback and one for the
subscription dispatch — and each is strictly once-only when its
idempotency key is replayed (the locked-account wait and the lock-refused
fallback make zero calls). Production vendor quota timing, Keep leases, and
signed receipts remain live-only boundaries; the harness makes no real
production-host claim.

S5 checks the CLI successor against two distinct inputs: its goal is the
original enqueued prompt, while its progress summary comes from the checkpoint.
It must also carry the approved envelope's completed and pending items and its
fixture test result. A successor rebuilt with empty work lists or only a digest
check **fails** S5, even if its snapshot and model match. This is a product
coverage gap, not evidence that a real model consumed the handoff.

## Status meanings

Per-scenario statuses:

- `VERIFIED_ISOLATED`: the asserted behavior was observed through real Spawn
  code and the isolated fixtures.
- `PARTIAL_ISOLATED`: the local product behavior was verified, but a required
  live-only action cannot be proven by this harness.
- `FAIL`: an assertion failed and the scorecard records the observed error.
  Failures are never downgraded to partial success.

`overall_status` is computed from **all eight** scenarios being present:

- `FAILED`: any scenario is `FAIL`, fewer than eight scenarios ran, or teardown recorded an error;
- `ALL_VERIFIED_ISOLATED`: all eight scenarios are `VERIFIED_ISOLATED`;
- `ISOLATED_PARTIAL_EVIDENCE_NO_FAILURES`: 8/8 scenarios ran with zero FAIL
  and at least one `PARTIAL_ISOLATED`, with explicit `live_only_checkboxes`.

The scorecard records `scenarios_expected`, `scenarios_present`, and
`missing_scenarios` so a partial `--only` run can never be mistaken for a
complete proof. `environment.repo_head` is the exact `git rev-parse HEAD` of the
run; commit/amend first, then run the harness so the recorded SHA equals the
PR head.

Every scenario includes `live_only_boundary` (and, where applicable,
`live_only_checkboxes`). The harness intentionally leaves the live-only
checkboxes on issue #727 unchecked, including real multi-hour disconnects,
real vendor invoices and FX, production host deploy/rollback, real
Keep/OAuth flows, and real cross-machine CAS transfer.

## Validation

The new files are registered under `cap-rsi-integration-gate` in
`docs/feature-map/registry.json`, the feature entry that already owns eval
harnesses and fault-E2E scripts.

Run the documentation and code-health gates from the repository root:

```sh
export PATH="$HOME/.cargo/bin:/data00/spawn-gate-toolchain/current/bin:$PATH"
python3 -I scripts/check-docs.py
python3 -I scripts/check-code-health.py --enforce
```

The repository ships `rsi/scenarios/check-features.sh` (there is no
`scripts/check-features.sh` in this checkout). Run the shipped checker with
the built binary in `PATH`:

```sh
PATH="/data01/autoprogram/w5-target/w5-1/debug:$PATH" \
  bash rsi/scenarios/check-features.sh
```
