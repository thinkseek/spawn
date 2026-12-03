#!/bin/sh
# Fixture plugin entrypoint for specs/pipelines/polyglot-service.pipeline
# (Wave 4 Track 4A, Dynamic Gate Pipeline DSL).
#
# Stands in for the Python hot-reload watcher plugin. The Track 4B pipeline
# runner executes plugin entrypoints inside the stage sandbox; a zero exit
# together with the readiness line is the successful reload probe. This
# checked-in fixture is dependency-free and deterministic so the spec's
# sha256 pin and the compiled golden IR stay stable.
set -eu

printf '{"plugin":"py-hot-reload","status":"ready","runtime":"python3"}\n'
exit 0
