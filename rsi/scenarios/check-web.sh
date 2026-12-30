#!/bin/sh
# Check: web UI tests, dead-export check, and build using controller node_modules;
# rejects unreviewed dependency changes and removed web/test/ files.
# needs: controller:web/node_modules/
set -eu
[ -f web/package.json ] || exit 0
controller=$(cd "$(dirname "$0")/../.." && pwd)
reviewed="$(dirname "$0")/web-dependencies-reviewed"
config="web/pnpm-workspace.yaml web/.npmrc web/.pnpmfile.cjs web/.pnpmfile.mjs web/pnpmfile.cjs"
set_sha=$({
    cat web/package.json web/pnpm-lock.yaml
    for file in $config; do
        if [ -e "$file" ] || [ -L "$file" ]; then
            printf '== %s\n' "$file"
            cat "$file"
        fi
    done
} | sha256sum | cut -d' ' -f1)
if [ -f "$reviewed" ] && [ "$(grep -v '^#' "$reviewed" | head -n 1)" = "$set_sha" ]; then
    echo "web dependencies: the owner reviewed this set"
else
    for file in web/package.json web/pnpm-lock.yaml $config; do
        if { [ -e "$file" ] || [ -L "$file" ] || [ -e "$SPAWN_BASELINE_TREE/$file" ] || [ -L "$SPAWN_BASELINE_TREE/$file" ]; } &&
            ! cmp -s "$file" "$SPAWN_BASELINE_TREE/$file"; then
            echo "web dependencies changed ($file): a human reviews new packages"
            exit 1
        fi
    done
fi
if [ -d "$SPAWN_BASELINE_TREE/web/test" ]; then
    removed=$(cd "$SPAWN_BASELINE_TREE" && find web/test -type f | while IFS= read -r test_file; do
        [ -f "$OLDPWD/$test_file" ] || printf '%s ' "$test_file"
    done)
    if [ -n "$removed" ]; then
        echo "FAILED web-test-removed: $removed"
        exit 1
    fi
fi
[ -d "$controller/web/node_modules" ] || { echo "no node_modules in $controller/web"; exit 1; }
if [ -L web/node_modules ]; then rm -f web/node_modules
elif [ -d web/node_modules ]; then python3 -I -c 'import shutil; shutil.rmtree("web/node_modules", ignore_errors=True)'
fi
ln -s "$controller/web/node_modules" web/node_modules
cd web
node --test || exit 1
node scripts/checkDeadExports.mjs --enforce || exit 1
npm run build -- --configLoader runner || exit 1
