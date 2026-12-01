#!/bin/sh
# Check: compiled artifacts under specs/generated match FoldSpec and GateSpec sources
# with zero drift, and generated POSIX shell scripts pass `sh -n`.
set -eu

for spec in specs/folds/*.fold; do
    cargo run --offline --quiet -p spawn-dsl -- fold check "$spec" --out-dir specs/generated/folds
done

for spec in specs/gates/*.gate; do
    cargo run --offline --quiet -p spawn-dsl -- gate check "$spec" --out-dir specs/generated/gates
done

sh -n specs/generated/gates/*.sh
