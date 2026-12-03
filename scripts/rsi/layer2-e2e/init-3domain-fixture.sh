#!/usr/bin/env bash
# Initialize the deterministic, isolated three-domain sample repository.
# Usage: init-3domain-fixture.sh TARGET_DIRECTORY
set -eu
umask 022

# Scrub inherited Git environment overrides so -C strictly targets the fixture.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
      GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
      GIT_NAMESPACE GIT_SUPER_PREFIX GIT_PREFIX \
      GIT_CONFIG GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null

usage() {
    echo "usage: $0 TARGET_DIRECTORY" >&2
}

if [ "$#" -ne 1 ]; then
    usage
    exit 2
fi

target=$1
if [ -e "$target" ]; then
    if [ ! -d "$target" ] || [ -n "$(find "$target" -mindepth 1 -print -quit 2>/dev/null)" ]; then
        echo "init-3domain-fixture: target must be absent or an empty directory" >&2
        exit 2
    fi
fi

command -v git >/dev/null 2>&1 || {
    echo "init-3domain-fixture: git is required" >&2
    exit 2
}
command -v python3 >/dev/null 2>&1 || {
    echo "init-3domain-fixture: python3 is required" >&2
    exit 2
}

mkdir -p -- "$target"
root=$(CDPATH='' cd -- "$target" && pwd -P)

# Fixed identity and timestamps make repeated fixtures reproducible without
# consulting or modifying the caller's global Git configuration.
GIT_AUTHOR_NAME="Layer2 E2E"
GIT_AUTHOR_EMAIL="layer2-e2e@example.invalid"
GIT_COMMITTER_NAME="Layer2 E2E"
GIT_COMMITTER_EMAIL="layer2-e2e@example.invalid"
GIT_AUTHOR_DATE="2001-01-01T00:00:00+0000"
GIT_COMMITTER_DATE="2001-01-01T00:00:00+0000"
export GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
export GIT_AUTHOR_DATE GIT_COMMITTER_DATE

git -C "$root" init -q
git -C "$root" checkout -q -B main
git -C "$root" config user.name "Layer2 E2E"
git -C "$root" config user.email "layer2-e2e@example.invalid"
git -C "$root" config commit.gpgsign false
git -C "$root" config core.autocrlf false

mkdir -p "$root/billing" "$root/inventory" "$root/notifications"

cat >"$root/.gitignore" <<'EOF'
__pycache__/
*.pyc
EOF

for domain in billing inventory notifications; do
    cat >"$root/$domain/domain.py" <<EOF
"""Pure deterministic operations for the $domain fixture domain."""

DOMAIN = "$domain"


def double(value):
    """Return twice an integer, rejecting booleans and non-integers."""
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError("value must be an integer")
    return value * 2
EOF

    cat >"$root/$domain/test_domain.py" <<'EOF'
"""Pure unit tests; no network, clock, database, or filesystem fixtures."""

import importlib.util
from pathlib import Path
import unittest

MODULE_PATH = Path(__file__).resolve().with_name("domain.py")
SPEC = importlib.util.spec_from_file_location("fixture_domain", MODULE_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("cannot load fixture domain module")
DOMAIN = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(DOMAIN)


class DomainTest(unittest.TestCase):
    def test_double(self):
        self.assertEqual(DOMAIN.double(0), 0)
        self.assertEqual(DOMAIN.double(21), 42)
        self.assertEqual(DOMAIN.double(-3), -6)

    def test_rejects_non_integer(self):
        for value in (True, False, 1.5, "2", None):
            with self.subTest(value=type(value).__name__):
                with self.assertRaises(TypeError):
                    DOMAIN.double(value)

    def test_domain_name(self):
        self.assertIn(DOMAIN.DOMAIN, {"billing", "inventory", "notifications"})


if __name__ == "__main__":
    unittest.main(verbosity=2)
EOF
done

cat >"$root/test-all.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

root=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
for domain in billing inventory notifications; do
    printf '== %s ==\n' "$domain" >&2
    python3 -I -B "$root/$domain/test_domain.py"
done
printf 'all three domain test suites passed\n' >&2
EOF
chmod 755 "$root/test-all.sh"

cat >"$root/README.md" <<'EOF'
# Three-domain Layer-2 fixture

This repository is generated test data. `billing`, `inventory`, and
`notifications` are independent domains. Run `./test-all.sh` to execute all
three pure Python unit-test suites without network or database access.
EOF

git -C "$root" add -- .gitignore README.md test-all.sh billing inventory notifications
git -C "$root" commit -q -m "chore: initialize three-domain fixture"

printf 'init-3domain-fixture: ready at %s\n' "$root" >&2
