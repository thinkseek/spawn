#!/bin/sh
# The web console's browser journeys (docs/ui-blueprint.md, J-UI-01 ..
# J-UI-08): each at desktop 1440x900 and mobile 390x844 in a real headless
# Chrome/Chromium, against the built UI and a fixture `spawn serve`
# (web/e2e/). Then the page-switch memory soak (web/e2e/memorySoak.mjs):
# Home -> Missions -> Agents -> Features, its JS heap and DOM nodes after GC
# held to web/e2e/memory.mjs's budget. Node 22+ built-ins only: no package
# is added (web/package.json and web/pnpm-lock.yaml stay the reviewed set,
# rsi/scenarios/check-web.sh).
#
#   scripts/web-e2e.sh [--skip-build] [--screenshots <dir>]
#
# --skip-build       use the web/dist already there (built when missing)
# --screenshots dir  save each journey's last screen as <journey>-<viewport>.png
#
# The browser: $CHROME_BIN, else Google Chrome / Chromium where the OS puts
# them, else chromium / google-chrome on PATH, else a Playwright-cached one.
#
# Exit status (as rsi/scenarios/check-*.sh): 0 every journey passed; 1 a
# journey or the build failed; 2 no Chrome or Chromium on this host, or no
# Node 22+ (nothing ran). Standalone: no gate runs it, so a host without a
# browser (N199) never fails a gate on it.
set -eu
repo=$(cd "$(dirname "$0")/.." && pwd)
web=$repo/web
skip_build=0
shots=""
while [ $# -gt 0 ]; do
    case "$1" in
    --skip-build) skip_build=1 ;;
    --screenshots)
        [ $# -ge 2 ] || { echo "web-e2e: --screenshots needs a directory" >&2; exit 2; }
        shots=$2
        shift
        ;;
    -h | --help)
        sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    *)
        echo "web-e2e: unknown argument $1" >&2
        exit 2
        ;;
    esac
    shift
done

command -v node >/dev/null 2>&1 || { echo "web-e2e: no node on PATH" >&2; exit 2; }
major=$(node -p 'process.versions.node.split(".")[0]')
[ "$major" -ge 22 ] || { echo "web-e2e: Node $major has no global WebSocket; Node 22+ is needed" >&2; exit 2; }

chrome=$(cd "$web" && node --input-type=module -e 'import { findChrome } from "./e2e/cdp.mjs"; console.log(findChrome() ?? "")')
if [ -z "$chrome" ]; then
    echo "web-e2e: no Chrome or Chromium on this host (set CHROME_BIN): nothing ran" >&2
    exit 2
fi
echo "web-e2e: browser $chrome"

if [ "$skip_build" -eq 0 ] || [ ! -f "$web/dist/index.html" ]; then
    [ -d "$web/node_modules" ] || { echo "web-e2e: no web/node_modules (pnpm --dir web install --frozen-lockfile)" >&2; exit 1; }
    echo "web-e2e: building web/"
    (cd "$web" && npm run build --silent) || { echo "web-e2e: FAIL: the build failed" >&2; exit 1; }
fi

if [ -n "$shots" ]; then
    mkdir -p "$shots"
    SPAWN_WEB_E2E_SCREENSHOTS=$(cd "$shots" && pwd)
    export SPAWN_WEB_E2E_SCREENSHOTS
fi
export CHROME_BIN="$chrome"

status=0
(cd "$web" && node --test --test-concurrency=1 --test-reporter=spec e2e/journeys.mjs e2e/memorySoak.mjs) || status=$?
if [ "$status" -ne 0 ]; then
    echo "web-e2e: FAIL (node --test exit $status)"
    exit 1
fi
echo "web-e2e: ok"
