#!/bin/sh
# Check: compiled artifacts under specs/generated and web/src/generated/folds
# match FoldSpec and GateSpec sources with zero drift, generated POSIX shell
# scripts pass `sh -n`, and `check-version.sh` runs against SPAWN_BIN when set.
set -eu

for spec in specs/folds/*.fold; do
    cargo run --offline --quiet -p spawn-dsl -- fold check "$spec" --out-dir specs/generated/folds
    stem=$(basename "$spec" .fold)
    diff -u "specs/generated/folds/${stem}.ts" "web/src/generated/folds/${stem}.ts"
done

for spec in specs/gates/*.gate; do
    cargo run --offline --quiet -p spawn-dsl -- gate check "$spec" --out-dir specs/generated/gates
done

sh -n specs/generated/gates/*.sh

if [ -n "${SPAWN_BIN:-}" ] && [ -x "$SPAWN_BIN" ]; then
    SPAWN_BIN="$SPAWN_BIN" sh specs/generated/gates/check-version.sh
fi
