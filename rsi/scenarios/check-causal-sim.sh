#!/bin/sh
# Check: cross-loop causal chaos simulator sweeps 200 seeds with 0 invariant violations
# and confirms every injected §14 bug variant is caught.
set -eu

cargo run --offline --quiet -p spawn-sim -- --seeds 200 --steps 300 --verify-bug-detection
