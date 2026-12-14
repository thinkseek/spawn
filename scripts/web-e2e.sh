#!/bin/sh
# Standalone web console browser E2E journeys + memory soak (headless Chrome + Node 22+).
# Exit: 0 pass, 1 build/journey failure, 2 missing Chrome or Node 22+.
set -eu
repo=$(cd "$(dirname "$0")/.." && pwd)
web=$repo/web
skip_build=0 shots=""
usage() {
    echo "usage: scripts/web-e2e.sh [--skip-build] [--screenshots <dir>]"
    echo "  --skip-build       reuse existing web/dist (built when missing)"
    echo "  --screenshots dir  save <journey>-<viewport>.png per journey"
}
while [ $# -gt 0 ]; do
    case "$1" in
    --skip-build) skip_build=1 ;;
    --screenshots) [ $# -ge 2 ] || { echo "web-e2e: --screenshots needs a directory" >&2; exit 2; }; shots=$2; shift ;;
    -h | --help) usage; exit 0 ;;
    *) echo "web-e2e: unknown argument $1" >&2; exit 2 ;;
    esac
    shift
done

command -v node >/dev/null 2>&1 || { echo "web-e2e: no node on PATH" >&2; exit 2; }
major=$(node -p 'process.versions.node.split(".")[0]')
[ "$major" -ge 22 ] || { echo "web-e2e: Node $major has no global WebSocket; Node 22+ is needed" >&2; exit 2; }

chrome=$(cd "$web" && node --input-type=module -e 'import { findChrome } from "./e2e/cdp.mjs"; console.log(findChrome() ?? "")')
[ -n "$chrome" ] || { echo "web-e2e: no Chrome or Chromium on this host (set CHROME_BIN): nothing ran" >&2; exit 2; }
echo "web-e2e: browser $chrome"

if [ "$skip_build" -eq 0 ] || [ ! -f "$web/dist/index.html" ]; then
    [ -d "$web/node_modules" ] || { echo "web-e2e: no web/node_modules (pnpm --dir web install --frozen-lockfile)" >&2; exit 1; }
    echo "web-e2e: building web/"
    (cd "$web" && npm run build --silent) || { echo "web-e2e: FAIL: the build failed" >&2; exit 1; }
fi

if [ -n "$shots" ]; then
    mkdir -p "$shots"
    SPAWN_WEB_E2E_SCREENSHOTS=$(cd "$shots" && pwd); export SPAWN_WEB_E2E_SCREENSHOTS
fi
export CHROME_BIN="$chrome"

status=0
(cd "$web" && node --test --test-concurrency=1 --test-reporter=spec e2e/journeys.mjs e2e/memorySoak.mjs) || status=$?
[ "$status" -eq 0 ] || { echo "web-e2e: FAIL (node --test exit $status)"; exit 1; }
echo "web-e2e: ok"
