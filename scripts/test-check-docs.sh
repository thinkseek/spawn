#!/usr/bin/env bash
# test-check-docs.sh — scratch-fixture tests for scripts/check-docs.py.
#
# Builds a small valid repository in a mktemp directory, then injects one
# failure per rule and asserts check-docs.py exits non-zero and names the
# offending file/target. Every check rule gets a happy-path coverage in the
# base fixture (including CJK anchors, real GitHub <a id>/<a name> anchors,
# strict GFM double-hyphen slugs, fenced/inline code link hiding — including
# fences indented inside list items — and external URI schemes).
#
# The mutation suite additionally pins the review fixes: fail-closed zero
# checksum sections (indented/emptied systemd README, emptied IPC MANIFEST,
# removed affectui.sha256 mention / empty referenced manifest), the GitHub
# "each whitespace -> one hyphen, no collapse" anchor parity, rejection of
# Pandoc {#id} attributes, the unclosed-fence error, indented list fences,
# code-span <placeholder> slug fidelity (inner words survive), and the
# fail-closed feature-map wild-file audit (unregistered in-scope files fail;
# boundary.exclusions glob rules are honored).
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
A raw HTML anchor is reachable as [custom anchor](#custom-anchor).

```markdown
[broken inside a fence](./fenced-broken.md)
```

Inline code hides a whole fake link: `[broken inline](./inline-broken.md)`.

External schemes are skipped: [web](https://example.com/path),
[mail](mailto:ops@example.com), [thread](t3-thread://thread/123).

<a id="custom-anchor"></a>

## Custom Anchor

Custom anchor body.

## Storage Backends

[storage](#storage-backends)
EOF

  cat > "$d/README.zh-CN.md" <<'EOF'
# 夹具 Spawn

[English](./README.md) · 简体中文

## 第一节

见[指南](./docs/guide.md)与[页内锚点](#第一节)，以及[自定义锚点](#custom-anchor)。

<a id="custom-anchor"></a>

## 自定义锚点

自定义锚点正文。

## 存储后端

[存储](#存储后端)
EOF

  cat > "$d/docs/guide.md" <<'EOF'
# Guide

Back to [README](../README.md) and the [top anchor](#guide).
A cross-file HTML anchor: [storage GC](./storage.md#systemic-auto-gc).
EOF

  cat > "$d/docs/storage.md" <<'EOF'
# Storage

## Disk room

Disk room body.

<a id="systemic-auto-gc"></a>

### Systemic Auto-GC (`spawn gc` & timer)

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
        "crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256",
        "crates/spawn-core/testdata/spawn-ipc-v1/events.ndjson",
        "web/THIRD_PARTY_NOTICES.md",
        "web/src/inline-lib.js",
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

# --- T15: systemd README hash lines indented -> 0 entries -> fail closed -
FIX=$(new_fixture)
sed -i -E 's/^([0-9a-fA-F]{64}[[:space:]]+)/  \1/' "$FIX/deploy/systemd/README.md"
run_check "$FIX"
expect_rc1 "T15 indented systemd checksum lines hide all entries and fail closed"
expect_contains "T15 names deploy/systemd/README.md" "deploy/systemd/README.md"
expect_contains "T15 reports the minimum-entry rule" "at least one sha256sum"

# --- T16: systemd README checksum lines emptied -> fail closed ------------
FIX=$(new_fixture)
sed -i -E '/^[0-9a-fA-F]{64}[[:space:]]/d' "$FIX/deploy/systemd/README.md"
run_check "$FIX"
expect_rc1 "T16 emptied systemd checksum section fails closed"
expect_contains "T16 reports the minimum-entry rule" "at least one sha256sum"

# --- T17: spawn-ipc-v1 MANIFEST.sha256 emptied -> fail closed -------------
FIX=$(new_fixture)
: > "$FIX/crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256"
run_check "$FIX"
expect_rc1 "T17 emptied spawn-ipc-v1 MANIFEST fails closed"
expect_contains "T17 names MANIFEST.sha256" "MANIFEST.sha256"
expect_contains "T17 reports the minimum-entry rule" "at least one sha256 entry"

# --- T18: affectui.sha256 mention reworded away -> no manifest refs -------
FIX=$(new_fixture)
sed -i 's#src/components/ui/affectui\.sha256#src/components/ui/affectui-manifest.txt#g' \
  "$FIX/web/THIRD_PARTY_NOTICES.md"
run_check "$FIX"
expect_rc1 "T18 removing the affectui.sha256 manifest mention fails closed"
expect_contains "T18 reports the missing *.sha256 reference" "*.sha256"
expect_contains "T18 names THIRD_PARTY_NOTICES.md" "THIRD_PARTY_NOTICES.md"

# --- T19: referenced *.sha256 manifest exists but has 0 entries -----------
FIX=$(new_fixture)
: > "$FIX/web/src/components/ui/affectui.sha256"
run_check "$FIX"
expect_rc1 "T19 empty referenced affectui.sha256 manifest fails closed"
expect_contains "T19 names the empty manifest" "affectui.sha256"
expect_contains "T19 reports zero manifest entries" "contains zero sha256 entries"

# --- T20: strict GFM double-hyphen slug (#safety--recovery) passes --------
FIX=$(new_fixture)
cat >> "$FIX/docs/guide.md" <<'EOF'

## Safety & Recovery

The review example resolves at [safety double hyphen](#safety--recovery).
EOF
run_check "$FIX"
expect_rc0 "T20 GitHub GFM slug safety--recovery (each space -> '-', no collapse) passes"

# --- T21: collapsed single-hyphen slug (#safety-recovery) fails -----------
FIX=$(new_fixture)
cat >> "$FIX/docs/guide.md" <<'EOF'

## Safety & Recovery

The collapsed form is [safety single hyphen](#safety-recovery).
EOF
run_check "$FIX"
expect_rc1 "T21 collapsed safety-recovery anchor fails under strict GFM rules"
expect_contains "T21 names the rejected collapsed anchor" "safety-recovery"

# --- T22: Pandoc {#id} heading attribute is NOT a GitHub anchor ----------
FIX=$(new_fixture)
printf '\n## Legacy Heading {#legacy-id}\n\n[legacy attribute anchor](#legacy-id)\n' \
  >> "$FIX/README.md"
run_check "$FIX"
expect_rc1 "T22 Pandoc {#legacy-id} attribute is rejected as a GitHub anchor"
expect_contains "T22 reports the broken legacy-id anchor" "legacy-id"

# --- T23: real GitHub <a id>/<a name> HTML anchors pass --------------------
FIX=$(new_fixture)
cat >> "$FIX/docs/guide.md" <<'EOF'

<a id="explicit-html-anchor"></a>
<a name="named-html-anchor"></a>

## Real HTML Anchor Heading

[id link](#explicit-html-anchor) and [name link](#named-html-anchor).
EOF
run_check "$FIX"
expect_rc0 "T23 raw <a id> and <a name> HTML anchors resolve"

# --- T24: file ending with an unclosed code fence fails -------------------
FIX=$(new_fixture)
cat >> "$FIX/README.md" <<'EOF'

```markdown
[fake link inside the unclosed fence](./unclosed-fake.md)
EOF
run_check "$FIX"
expect_rc1 "T24 unclosed fenced code block fails closed"
expect_contains "T24 reports an unclosed code fence" "unclosed code fence"

# --- T25: indented fence inside a list item hides fake links --------------
FIX=$(new_fixture)
cat >> "$FIX/docs/guide.md" <<'EOF'

- List item whose fence is indented to the content column:

    ```text
    [fake link inside indented fence](./should-not-exist.md)
    ```

  A real link after the fence: [back to README](../README.md).
EOF
run_check "$FIX"
expect_rc0 "T25 indented list-item fence is tracked and its fake links are skipped"

# --- T26: angle placeholders inside inline code keep their inner words ----
# GitHub escapes code content before slugging; only the punctuation chars
# (< > / .) are dropped, so `fm/<x>.json` contributes `fmxjson` (no spaces
# are introduced where punctuation was removed).
FIX=$(new_fixture)
cat >> "$FIX/docs/guide.md" <<'EOF'

## Manifest Placeholder (`fm/<x>.json`)

Code-span angle brackets are literal to the slugger:
[placeholder slug](#manifest-placeholder-fmxjson).
EOF
run_check "$FIX"
expect_rc0 "T26 <placeholder> inside inline code slugs with inner words kept (GitHub parity)"

# --- T27: the old blanket HTML-tag strip deleted <x> words and must fail ---
FIX=$(new_fixture)
cat >> "$FIX/docs/guide.md" <<'EOF'

## Manifest Placeholder (`fm/<x>.json`)

The over-stripped slug that deleted the <x> token must not resolve:
[over-stripped slug](#manifest-placeholder-fmjson).
EOF
run_check "$FIX"
expect_rc1 "T27 deleting code-placeholder words via tag stripping is rejected"
expect_contains "T27 names the over-stripped anchor" "manifest-placeholder-fmjson"

# --- T28: an unregistered in-scope file fails the wild-file audit ----------
FIX=$(new_fixture)
printf 'export const fixtureWild = 1;\n' > "$FIX/web/src/wild-module.js"
run_check "$FIX"
expect_rc1 "T28 unregistered wild file fails closed"
expect_contains "T28 reports the wild-file rule" "wild file not registered to any feature"
expect_contains "T28 names the unregistered path" "web/src/wild-module.js"

# --- T29: boundary.exclusions glob rules keep excluded files out of wild ---
FIX=$(new_fixture)
"$PYTHON" -I - "$FIX/docs/feature-map/registry.json" <<'PY'
import json
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as handle:
    registry = json.load(handle)
registry["boundary"]["exclusions"] = [
    {
        "id": "transient-logs",
        "pattern": "**/*.log",
        "category": "transient",
        "reason": "fixture exclusion rule",
    }
]
with open(path, "w", encoding="utf-8") as handle:
    handle.write(json.dumps(registry, indent=2) + "\n")
PY
printf 'noise\n' > "$FIX/web/src/scratch.log"
printf 'export const stillWild = 1;\n' > "$FIX/web/src/still-wild.ts"
run_check "$FIX"
expect_rc1 "T29 a non-excluded wild file still fails while the excluded log is ignored"
expect_contains "T29 names the non-excluded wild path" "web/src/still-wild.ts"
case "$OUT" in
  *"scratch.log"*)
    not_ok "T29 excluded scratch.log must not be reported as a wild file"
    ;;
  *)
    ok "T29 boundary.exclusions pattern keeps scratch.log out of the wild audit"
    ;;
esac

# --- T30: tracked dangling symlinks count as wild; untracked ones do not ---
FIX=$(new_fixture)
"$PYTHON" -I - "$FIX/docs/feature-map/registry.json" <<'PY'
import json
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as handle:
    registry = json.load(handle)
registry["boundary"]["exclusions"] = [
    {
        "id": "git-metadata",
        "pattern": ".git/**",
        "category": "vcs",
        "reason": "git metadata",
    }
]
with open(path, "w", encoding="utf-8") as handle:
    handle.write(json.dumps(registry, indent=2) + "\n")
PY
git -C "$FIX" init -q
ln -s ./no-such-target "$FIX/web/src/dangling-wild.ts"
git -C "$FIX" add web/src/dangling-wild.ts
ln -s ./no-such-target "$FIX/web/src/untracked-dangling.ts"
run_check "$FIX"
expect_rc1 "T30 tracked dangling symlink fails wild-file audit"
expect_contains "T30 names tracked dangling symlink" "web/src/dangling-wild.ts"
case "$OUT" in
  *"untracked-dangling.ts"*)
    not_ok "T30 untracked dangling symlink must not be inventoried"
    ;;
  *)
    ok "T30 ignores untracked dangling symlink"
    ;;
esac

# Registering the tracked dangling symlink clears both wild-file and existence checks.
"$PYTHON" -I - "$FIX/docs/feature-map/registry.json" "web/src/dangling-wild.ts" <<'PY'
import json
import sys

path, rel = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as handle:
    registry = json.load(handle)
registry["features"][0]["files"].append(rel)
with open(path, "w", encoding="utf-8") as handle:
    handle.write(json.dumps(registry, indent=2) + "\n")
PY
run_check "$FIX"
expect_rc0 "T30 registering tracked dangling symlink clears the finding"

# Registering an untracked dangling symlink stays rejected as missing on disk.
"$PYTHON" -I - "$FIX/docs/feature-map/registry.json" "web/src/untracked-dangling.ts" <<'PY'
import json
import sys

path, rel = sys.argv[1], sys.argv[2]
with open(path, encoding="utf-8") as handle:
    registry = json.load(handle)
registry["features"][0]["files"].append(rel)
with open(path, "w", encoding="utf-8") as handle:
    handle.write(json.dumps(registry, indent=2) + "\n")
PY
run_check "$FIX"
expect_rc1 "T30 registering untracked dangling symlink is rejected"
expect_contains "T30 reports missing disk target for untracked symlink" "listed file does not exist on disk"

# --- T31: unreadable directory inside scope fails closed (never silent skip) -
if [ "$(id -u)" -ne 0 ]; then
  FIX=$(new_fixture)
  mkdir -p "$FIX/web/src/unreadable"
  chmod 000 "$FIX/web/src/unreadable"
  run_check "$FIX"
  chmod 0700 "$FIX/web/src/unreadable"
  expect_rc1 "T31 unreadable directory inside walk fails closed"
  expect_contains "T31 reports wild-file-walk error" "wild-file-walk"
fi

# --- T32: valid root intent and derives_from pass ------------------------
FIX=$(new_fixture)
"$PYTHON" -I - "$FIX/docs/feature-map/registry.json" <<'PY'
import json
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as handle:
    registry = json.load(handle)
registry["intent"] = [
    {"id": "intent-x", "statement": "Fixture intent.", "examples": [], "counterexamples": []}
]
registry["features"][0]["derives_from"] = ["intent-x"]
with open(path, "w", encoding="utf-8") as handle:
    handle.write(json.dumps(registry, indent=2) + "\n")
PY
run_check "$FIX"
expect_rc0 "T32 valid intent and derives_from pass"

# --- T33: a non-root feature with no derives_from is orphaned ------------
FIX=$(new_fixture)
"$PYTHON" -I - "$FIX/docs/feature-map/registry.json" <<'PY'
import json
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as handle:
    registry = json.load(handle)
registry["intent"] = [
    {"id": "intent-x", "statement": "Fixture intent.", "examples": [], "counterexamples": []}
]
with open(path, "w", encoding="utf-8") as handle:
    handle.write(json.dumps(registry, indent=2) + "\n")
PY
run_check "$FIX"
expect_rc1 "T33 missing derives_from fails"
expect_contains "T33 reports the orphaned feature" "orphaned: no \`derives_from\` intent"

# --- T34: derives_from naming an undeclared intent fails ------------------
FIX=$(new_fixture)
"$PYTHON" -I - "$FIX/docs/feature-map/registry.json" <<'PY'
import json
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as handle:
    registry = json.load(handle)
registry["intent"] = [
    {"id": "intent-x", "statement": "Fixture intent.", "examples": [], "counterexamples": []}
]
registry["features"][0]["derives_from"] = ["intent-ghost"]
with open(path, "w", encoding="utf-8") as handle:
    handle.write(json.dumps(registry, indent=2) + "\n")
PY
run_check "$FIX"
expect_rc1 "T34 undeclared intent id fails"
expect_contains "T34 reports the undeclared intent" "derives from undeclared intent \`intent-ghost\`"

# --- T35: a declared clause no feature derives from fails -----------------
FIX=$(new_fixture)
"$PYTHON" -I - "$FIX/docs/feature-map/registry.json" <<'PY'
import json
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as handle:
    registry = json.load(handle)
registry["intent"] = [
    {"id": "intent-x", "statement": "Fixture intent.", "examples": [], "counterexamples": []},
    {"id": "intent-unused", "statement": "Never derived.", "examples": [], "counterexamples": []}
]
registry["features"][0]["derives_from"] = ["intent-x"]
with open(path, "w", encoding="utf-8") as handle:
    handle.write(json.dumps(registry, indent=2) + "\n")
PY
run_check "$FIX"
expect_rc1 "T35 unused intent clause fails"
expect_contains "T35 reports the unused clause" "intent clause \`intent-unused\` is not derived by any feature"

printf '\ncheck-docs-test: %d passed, %d failed\n' "$OK_COUNT" "$BAD_COUNT"
if [ "$BAD_COUNT" -ne 0 ]; then
  exit 1
fi
exit 0
