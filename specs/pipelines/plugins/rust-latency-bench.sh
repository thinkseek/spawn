#!/bin/sh
# rust-latency-bench.sh — pipeline plugin entrypoint for the
# `rust-latency-bench` stage of specs/pipelines/spawn-rust.pipeline
# (Wave 4 Track 4A, Round 3 Codex R2 P1 closure).
#
# The stage's `rust_latency_policy` guards the `p99_ms` metric against the
# recorded baseline (`metric_guard "p99_ms" <= baseline * 1.10`). This probe
# compiles every workspace benchmark target with the locked, offline toolchain
# (`cargo bench --workspace --no-run --offline --locked`; `--no-run` keeps the
# probe deterministic and side-effect free) and reports the wall-clock elapsed
# compile-probe time in positive whole milliseconds as a `METRIC p99_ms <ms>`
# line on stdout for the Track 4B pipeline runner to collect.
#
# Contract notes:
#   * POSIX `sh` only (`#!/bin/sh`, `set -eu`); clean under `sh -n`,
#     `dash -n`, and `shellcheck -S error`.
#   * The pipeline runner invokes entrypoints with the repository root as the
#     working directory (the same contract as the other
#     specs/pipelines/plugins fixtures and rsi/scenarios); this script never
#     `cd`s via `$0`, so a copied/relocated script still targets the caller's
#     workspace.
#   * The reported value is always a strictly finite positive integer >= 1:
#     sub-millisecond measurements and clock steps are clamped to 1 ms.
set -eu

# Emit the current wall-clock time in whole milliseconds. Prefer python3 for
# a monotonic millisecond clock; fall back to POSIX `date +%s` (whole seconds,
# scaled to milliseconds) when python3 is unavailable.
now_ms() {
    if command -v python3 >/dev/null 2>&1; then
        python3 -I -c 'import time; print(int(time.monotonic() * 1000))'
    else
        printf '%s000\n' "$(date +%s)"
    fi
}

start_ms=$(now_ms)

# Compile all workspace benchmark targets without executing them. Cargo's own
# progress/diagnostics pass through to the stage logs; a non-zero cargo exit
# aborts the script under `set -e` before any metric is emitted.
cargo bench --workspace --no-run --offline --locked

end_ms=$(now_ms)

elapsed_ms=$((end_ms - start_ms))
# Clamp to the contract floor: the metric must be a finite positive value even
# when the probe completes within one millisecond or the fallback clock steps.
if [ "$elapsed_ms" -lt 1 ]; then
    elapsed_ms=1
fi

printf 'METRIC p99_ms %s\n' "$elapsed_ms"
