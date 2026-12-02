#!/usr/bin/env bash
# test-check-docs.sh — scratch-fixture tests for scripts/check-docs.py.
#
# Builds a small valid repository in a mktemp directory, then injects one
# failure per rule and asserts check-docs.py exits non-zero and names the
# offending file/target. Every check rule gets a happy-path coverage in the
# base fixture (including CJK anchors, explicit {#id} anchors, fenced/inline
# code link hiding and external URI schemes).
#
# Runs in a few seconds with only python3 + coreutils + sha256sum.
set -u

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
CHECKER="$SCRIPT_DIR/check-docs.py"
PYTHON="${PYTHON:-python3}"

TMP_BASE=$(mktemp -d "${TMPDIR:-/tmp}/check-docs-test.XXXXXX")
trap 'rm -rf -- "$TMP_BASE"' EXIT

OK_COUNT=0
BAD_COUNT=0
OUT=""
RC=0
ZERO64=$(printf '%064d' 0)

ok() {
  OK_COUNT=$((OK_COUNT + 1))
  printf '  ok - %s\n' "$1"
}

not_ok() {
  BAD_COUNT=$((BAD_COUNT + 1))
  printf '  NOT OK - %s\n' "$1" >&2
  if [ -n "$OUT" ]; then
    printf '%s\n' "$OUT" | sed 's/^/      | /' >&2
  fi
}

# run_check <fixture-dir>
run_check() {
  OUT=$("$PYTHON" -I "$CHECKER" --root "$1" 2>&1)
  RC=$?
}

expect_rc0() {
  if [ "$RC" -eq 0 ]; then
    ok "$1"
  else
    not_ok "$1 (expected rc0, got rc$RC)"
  fi
}

expect_rc1() {
  if [ "$RC" -eq 1 ]; then
    ok "$1"
  else
    not_ok "$1 (expected rc1 from findings, got rc$RC)"
  fi
}

expect_contains() {
  # expect_contains <description> <substring>
  case "$OUT" in
    *"$2"*) ok "$1" ;;
    *) not_ok "$1 (output missing substring: $2)" ;;
  esac
}

# hash_of <file> — sha256 hex of a fixture file.
hash_of() {
  sha256sum -- "$1" | awk '{print $1}'
}

# build_fixture <dir> — populate a fully valid mini-repository.
build_fixture() {
  local d=$1
  mkdir -p "$d/docs/feature-map" "$d/deploy/systemd" \
    "$d/web/src/components/ui" "$d/crates/spawn-core/testdata/spawn-ipc-v1"

  cat > "$d/README.md" <<'EOF'
# Fixture Spawn

English · [简体中文](./README.zh-CN.md)

## Section One

A relative doc [guide](./docs/guide.md) and an in-page [anchor](#section-one).
An explicit-id heading is reachable as [custom anchor](#custom-anchor).

```markdown
[broken inside a fence](./fenced-broken.md)
```

Inline code hides a whole fake link: `[broken inline](./inline-broken.md)`.

External schemes are skipped: [web](https://example.com/path),
[mail](mailto:ops@example.com), [thread](t3-thread://thread/123).

## Custom Anchor {#custom-anchor}

Custom anchor body.

## Storage Backends

[storage](#storage-backends)
EOF

  cat > "$d/README.zh-CN.md" <<'EOF'
# 夹具 Spawn

[English](./README.md) · 简体中文

## 第一节

见[指南](./docs/guide.md)与[页内锚点](#第一节)，以及[自定义锚点](#custom-anchor)。

## 自定义锚点 {#custom-anchor}

自定义锚点正文。

## 存储后端

[存储](#存储后端)
EOF

  cat > "$d/docs/guide.md" <<'EOF'
# Guide

Back to [README](../README.md) and the [top anchor](#guide).
A cross-file explicit id: [storage GC](./storage.md#systemic-auto-gc).
EOF

  cat > "$d/docs/storage.md" <<'EOF'
# Storage

## Disk room

Disk room body.

### Systemic Auto-GC (`spawn gc` & timer) {#systemic-auto-gc}

Systemic GC body.
EOF

  cat > "$d/deploy/systemd/spawn-x.service" <<'EOF'
[Unit]
Description=Fixture systemd unit

[Service]
ExecStart=/bin/true
EOF

  cat > "$d/deploy/session-backup.sh" <<'EOF'
#!/bin/sh
echo "fixture session backup"
EOF

  cat > "$d/deploy/systemd/README.md" <<'EOF'
# Systemd units

A cross link to the [guide](../../docs/guide.md).

These are the reviewed files of this fixture tree:

```text
__HASH_SESSION_BACKUP__  deploy/session-backup.sh
__HASH_UNIT__  deploy/systemd/spawn-x.service
```
EOF
  sed -i \
    -e "s/__HASH_SESSION_BACKUP__/$(hash_of "$d/deploy/session-backup.sh")/" \
    -e "s/__HASH_UNIT__/$(hash_of "$d/deploy/systemd/spawn-x.service")/" \
    "$d/deploy/systemd/README.md"

  cat > "$d/web/src/inline-lib.js" <<'EOF'
export const fixtureInline = 1;
EOF

  cat > "$d/web/src/components/ui/badge.tsx" <<'EOF'
export const badge = "fixture badge";
EOF

  printf '%s  badge.tsx\n' "$(hash_of "$d/web/src/components/ui/badge.tsx")" \
    > "$d/web/src/components/ui/affectui.sha256"

  cat > "$d/web/THIRD_PARTY_NOTICES.md" <<'EOF'
Third-party notices: fixture web dashboard
==========================================

The component hashes live in src/components/ui/affectui.sha256 and verify OK.

An inline reviewed file:

```text
__HASH_INLINE_LIB__  src/inline-lib.js
```
EOF
  sed -i "s/__HASH_INLINE_LIB__/$(hash_of "$d/web/src/inline-lib.js")/" \
    "$d/web/THIRD_PARTY_NOTICES.md"

  printf '{"type":"hello","fixture":true}\n' \
    > "$d/crates/spawn-core/testdata/spawn-ipc-v1/events.ndjson"
  printf '%s  events.ndjson\n' \
    "$(hash_of "$d/crates/spawn-core/testdata/spawn-ipc-v1/events.ndjson")" \
    > "$d/crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256"

  cat > "$d/docs/feature-map/registry.json" <<'EOF'
{
  "schema_version": 1,
  "initiative_id": "t-test-fixture",
  "boundary": { "exclusions": [] },
  "features": [
    {
      "id": "cap-fixture-docs",
      "kind": "capability",
      "title": "Fixture Docs",
      "summary": "A fixture feature covering the docs checker.",
      "files": [
        "README.md",
        "README.zh-CN.md",
        "docs/guide.md",
        "docs/storage.md",
        "deploy/systemd/README.md",
        "deploy/systemd/spawn-x.service",
        "deploy/session-backup.sh",
        "web/THIRD_PARTY_NOTICES.md",
        "web/src/components/ui/affectui.sha256",
        "web/src/components/ui/badge.tsx",
        "docs/feature-map/registry.json"
      ]
    }
  ]
}
EOF
}

new_fixture() {
  local d
  d=$(mktemp -d "$TMP_BASE/case.XXXXXX")
  build_fixture "$d"
  printf '%s\n' "$d"
}

zero_first_hash_on_line() {
  # zero_first_hash_on_line <file> <line-substring>
  # Use '#' as the sed delimiter because the needle is a path containing '/'.
  local file=$1 needle=$2
  sed -i "\#$needle#s#^[0-9a-fA-F]\{64\}#$ZERO64#" "$file"
}

printf 'check-docs-test: checker=%s python=%s\n' "$CHECKER" "$PYTHON"

# --- T1: happy path -------------------------------------------------------
FIX=$(new_fixture)
run_check "$FIX"
expect_rc0 "T1 happy fixture (links, CJK/explicit anchors, parity, all checksums, registry)"
expect_contains "T1 success summary printed" "check-docs: OK"

# --- T2: broken relative link --------------------------------------------
FIX=$(new_fixture)
printf '\n[broken relative](./does-not-exist.md)\n' >> "$FIX/README.md"
run_check "$FIX"
expect_rc1 "T2 broken relative link fails with rc1"
expect_contains "T2 error names README.md with line" "README.md:"
expect_contains "T2 error names the missing target" "does-not-exist.md"

# --- T3: broken pure in-page anchor --------------------------------------
FIX=$(new_fixture)
printf '\n[bad anchor](#no-such-heading-xyz)\n' >> "$FIX/README.md"
run_check "$FIX"
expect_rc1 "T3 broken in-page anchor fails"
expect_contains "T3 error names the missing anchor" "no-such-heading-xyz"

# --- T4: broken cross-file anchor ----------------------------------------
FIX=$(new_fixture)
printf '\n[bad cross anchor](./docs/guide.md#missing-anchor-xyz)\n' >> "$FIX/README.md"
run_check "$FIX"
expect_rc1 "T4 broken cross-file anchor fails"
expect_contains "T4 error names the missing cross-file anchor" "missing-anchor-xyz"

# --- T5: EN/ZH heading structure mismatch --------------------------------
FIX=$(new_fixture)
printf '\n## Extra English Heading\n' >> "$FIX/README.md"
run_check "$FIX"
expect_rc1 "T5 EN/ZH heading level mismatch fails"
expect_contains "T5 error reports heading structure mismatch" "heading structure mismatch"
expect_contains "T5 error names both README files" "README.zh-CN.md"

# --- T6: tampered deploy/systemd unit sha256 ----------------------------
FIX=$(new_fixture)
zero_first_hash_on_line "$FIX/deploy/systemd/README.md" 'deploy/session-backup\.sh'
run_check "$FIX"
expect_rc1 "T6 tampered systemd unit checksum fails"
expect_contains "T6 reports sha256 mismatch" "sha256 mismatch"
expect_contains "T6 names the tampered unit path" "deploy/session-backup.sh"

# --- T7: tampered THIRD_PARTY_NOTICES inline sha256 ---------------------
FIX=$(new_fixture)
zero_first_hash_on_line "$FIX/web/THIRD_PARTY_NOTICES.md" 'src/inline-lib\.js'
run_check "$FIX"
expect_rc1 "T7 tampered THIRD_PARTY_NOTICES checksum fails"
expect_contains "T7 names THIRD_PARTY_NOTICES.md" "THIRD_PARTY_NOTICES.md"
expect_contains "T7 reports sha256 mismatch" "sha256 mismatch"
expect_contains "T7 names the tampered web file" "src/inline-lib.js"

# --- T8: tampered referenced affectui.sha256 manifest -------------------
FIX=$(new_fixture)
printf '%s  badge.tsx\n' "$ZERO64" > "$FIX/web/src/components/ui/affectui.sha256"
run_check "$FIX"
expect_rc1 "T8 tampered referenced .sha256 manifest fails"
expect_contains "T8 names the manifest" "affectui.sha256"
expect_contains "T8 names the manifest entry" "badge.tsx"

# --- T9: tampered spawn-ipc-v1 MANIFEST.sha256 ---------------------------
FIX=$(new_fixture)
zero_first_hash_on_line "$FIX/crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256" 'events\.ndjson'
run_check "$FIX"
expect_rc1 "T9 tampered IPC MANIFEST fails"
expect_contains "T9 names MANIFEST.sha256" "MANIFEST.sha256"
expect_contains "T9 names the fixture file" "events.ndjson"

# --- T10: registry lists a missing path ----------------------------------
FIX=$(new_fixture)
cat > "$FIX/docs/feature-map/registry.json" <<'JSON'
{
  "schema_version": 1,
  "features": [
    {
      "id": "cap-bad-path",
      "kind": "capability",
      "title": "Bad Path",
      "summary": "mutation",
      "files": ["scripts/ghost-path.py"]
    }
  ]
}
JSON
run_check "$FIX"
expect_rc1 "T10 registry missing file path fails"
expect_contains "T10 reports listed file does not exist" "listed file does not exist on disk"
expect_contains "T10 names the missing registry path" "scripts/ghost-path.py"

# --- T11: registry uses a glob wildcard ----------------------------------
FIX=$(new_fixture)
cat > "$FIX/docs/feature-map/registry.json" <<'JSON'
{
  "schema_version": 1,
  "features": [
    {
      "id": "cap-glob",
      "kind": "capability",
      "title": "Glob",
      "summary": "mutation",
      "files": ["scripts/*.sh"]
    }
  ]
}
JSON
run_check "$FIX"
expect_rc1 "T11 registry glob wildcard fails"
expect_contains "T11 reports glob not allowed" "glob wildcards are not allowed"
expect_contains "T11 names the glob entry" "scripts/*.sh"

# --- T12: registry is invalid JSON --------------------------------------
FIX=$(new_fixture)
printf '{ this is not json\n' > "$FIX/docs/feature-map/registry.json"
run_check "$FIX"
expect_rc1 "T12 invalid registry JSON fails"
expect_contains "T12 reports invalid JSON" "invalid JSON"

# --- T13: duplicate feature ids ------------------------------------------
FIX=$(new_fixture)
cat > "$FIX/docs/feature-map/registry.json" <<'JSON'
{
  "schema_version": 1,
  "features": [
    { "id": "dup-id", "kind": "capability", "title": "One", "summary": "a", "files": [] },
    { "id": "dup-id", "kind": "capability", "title": "Two", "summary": "b", "files": [] }
  ]
}
JSON
run_check "$FIX"
expect_rc1 "T13 duplicate feature ids fail"
expect_contains "T13 reports duplicate feature id" "duplicate feature id"
expect_contains "T13 names the duplicated id" "dup-id"

# --- T14: missing root is a usage error (rc2), not a finding -------------
OUT=$("$PYTHON" -I "$CHECKER" --root "$TMP_BASE/does-not-exist-xyz" 2>&1)
RC=$?
if [ "$RC" -eq 2 ]; then
  ok "T14 missing --root exits rc2"
else
  not_ok "T14 missing --root expected rc2, got rc$RC"
fi

printf '\ncheck-docs-test: %d passed, %d failed\n' "$OK_COUNT" "$BAD_COUNT"
if [ "$BAD_COUNT" -ne 0 ]; then
  exit 1
fi
exit 0
