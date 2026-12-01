#!/bin/sh
# Check: Observer/Jev offline golden eval suite achieves 100% pass against dataset.
set -eu

cargo run --offline --quiet -p spawn-eval -- --dataset evals/observer/golden_cases.json --min-accuracy 1.0
