#!/usr/bin/env bash
# Scratch-fixture contract tests for scripts/check-docs.py (T1-T35).
set -u

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
CHECKER="$SCRIPT_DIR/check-docs.py"
PYTHON="${PYTHON:-python3}"

TMP_BASE=$(mktemp -d "${TMPDIR:-/tmp}/check-docs-test.XXXXXX")
cleanup() {
  "$PYTHON" -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$TMP_BASE"
}
trap cleanup EXIT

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

run_check() {
  OUT=$("$PYTHON" -I "$CHECKER" --root "$1" 2>&1)
  RC=$?
}

expect_rc() {
  local want=$1 desc=$2
  if [ "$RC" -eq "$want" ]; then
    ok "$desc"
  else
    not_ok "$desc (expected rc$want, got rc$RC)"
  fi
}

expect_has() {
  local desc=$1 sub=$2
  case "$OUT" in
    *"$sub"*) ok "$desc" ;;
    *) not_ok "$desc (missing '$sub')" ;;
  esac
}

expect_not_has() {
  local desc=$1 sub=$2
  case "$OUT" in
    *"$sub"*) not_ok "$desc (unexpected '$sub')" ;;
    *) ok "$desc" ;;
  esac
}

hash_of() {
  sha256sum -- "$1" | awk '{print $1}'
}

zero_hash() {
  sed -i "\#$2#s#^[0-9a-fA-F]\{64\}#$ZERO64#" "$1"
}

edit_reg() {
  "$PYTHON" -I -c "import json, sys; p = sys.argv[1]; r = json.load(open(p, encoding='utf-8')); $2; open(p, 'w', encoding='utf-8').write(json.dumps(r, indent=2) + '\n')" "$1"
}

build_fixture() {
  local d=$1
  mkdir -p "$d/docs/feature-map" "$d/deploy/systemd" \
    "$d/web/src/components/ui" "$d/crates/spawn-core/testdata/spawn-ipc-v1"

  cat >"$d/README.md" <<'EOF'
# Fixture Spawn

English · [简体中文](./README.zh-CN.md)

## Section One

A relative doc [guide](./docs/guide.md), [anchor](#section-one), [custom](#custom-anchor).

```markdown
[broken inside a fence](./fenced-broken.md)
```

Inline code hides `[broken inline](./inline-broken.md)`.
External: [web](https://example.com/path), [mail](mailto:ops@example.com), [t3](t3-thread://thread/123).

<a id="custom-anchor"></a>

## Custom Anchor

Body.

## Storage Backends

[storage](#storage-backends)
EOF

  cat >"$d/README.zh-CN.md" <<'EOF'
# 夹具 Spawn

[English](./README.md) · 简体中文

## 第一节

见[指南](./docs/guide.md)与[页内锚点](#第一节)，[自定义锚点](#custom-anchor)。

<a id="custom-anchor"></a>

## 自定义锚点

正文。

## 存储后端

[存储](#存储后端)
EOF

  cat >"$d/docs/guide.md" <<'EOF'
# Guide

Back to [README](../README.md), [top](#guide), [storage GC](./storage.md#systemic-auto-gc).
EOF

  cat >"$d/docs/storage.md" <<'EOF'
# Storage

## Disk room

Body.

<a id="systemic-auto-gc"></a>

### Systemic Auto-GC (`spawn gc` & timer)

Body.
EOF

  printf '[Unit]\nDescription=Fixture\n\n[Service]\nExecStart=/bin/true\n' >"$d/deploy/systemd/spawn-x.service"
  printf '#!/bin/sh\necho fixture\n' >"$d/deploy/session-backup.sh"
  cat >"$d/deploy/systemd/README.md" <<EOF
# Systemd units

Cross link: [guide](../../docs/guide.md).

\`\`\`text
$(hash_of "$d/deploy/session-backup.sh")  deploy/session-backup.sh
$(hash_of "$d/deploy/systemd/spawn-x.service")  deploy/systemd/spawn-x.service
\`\`\`
EOF

  printf 'export const fixtureInline = 1;\n' >"$d/web/src/inline-lib.js"
  printf 'export const badge = "fixture badge";\n' >"$d/web/src/components/ui/badge.tsx"
  printf '%s  badge.tsx\n' "$(hash_of "$d/web/src/components/ui/badge.tsx")" >"$d/web/src/components/ui/affectui.sha256"
  cat >"$d/web/THIRD_PARTY_NOTICES.md" <<EOF
Third-party notices: fixture web dashboard
==========================================

Hashes live in src/components/ui/affectui.sha256.

\`\`\`text
$(hash_of "$d/web/src/inline-lib.js")  src/inline-lib.js
\`\`\`
EOF

  printf '{"type":"hello","fixture":true}\n' >"$d/crates/spawn-core/testdata/spawn-ipc-v1/events.ndjson"
  printf '%s  events.ndjson\n' "$(hash_of "$d/crates/spawn-core/testdata/spawn-ipc-v1/events.ndjson")" \
    >"$d/crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256"

  cat >"$d/docs/feature-map/registry.json" <<'EOF'
{
  "schema_version": 1,
  "initiative_id": "t-test-fixture",
  "boundary": { "exclusions": [] },
  "features": [
    {
      "id": "cap-fixture-docs",
      "kind": "capability",
      "title": "Fixture Docs",
      "summary": "Fixture feature.",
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

check_case() {
  # check_case <label> <want_rc> <needle1> [needle2]
  local lbl=$1 want=$2 n1=${3-} n2=${4-}
  run_check "$FIX"
  expect_rc "$want" "$lbl"
  [ -n "$n1" ] && expect_has "$lbl: $n1" "$n1"
  [ -n "$n2" ] && expect_has "$lbl: $n2" "$n2"
}

printf 'check-docs-test: checker=%s python=%s\n' "$CHECKER" "$PYTHON"

# T1: happy path
FIX=$(new_fixture)
check_case "T1 happy fixture" 0 "check-docs: OK"

# T2-T5: links, anchors, EN/ZH heading parity
FIX=$(new_fixture); printf '\n[broken](./does-not-exist.md)\n' >>"$FIX/README.md"
check_case "T2 broken relative link" 1 "README.md:" "does-not-exist.md"

FIX=$(new_fixture); printf '\n[bad](#no-such-heading-xyz)\n' >>"$FIX/README.md"
check_case "T3 broken in-page anchor" 1 "no-such-heading-xyz"

FIX=$(new_fixture); printf '\n[bad](./docs/guide.md#missing-anchor-xyz)\n' >>"$FIX/README.md"
check_case "T4 broken cross-file anchor" 1 "missing-anchor-xyz"

FIX=$(new_fixture); printf '\n## Extra English Heading\n' >>"$FIX/README.md"
check_case "T5 EN/ZH heading mismatch" 1 "heading structure mismatch" "README.zh-CN.md"

# T6-T9: tampered sha256 checksums
FIX=$(new_fixture); zero_hash "$FIX/deploy/systemd/README.md" 'deploy/session-backup\.sh'
check_case "T6 tampered systemd sha256" 1 "sha256 mismatch" "deploy/session-backup.sh"

FIX=$(new_fixture); zero_hash "$FIX/web/THIRD_PARTY_NOTICES.md" 'src/inline-lib\.js'
check_case "T7 tampered THIRD_PARTY_NOTICES sha256" 1 "THIRD_PARTY_NOTICES.md" "src/inline-lib.js"

FIX=$(new_fixture); printf '%s  badge.tsx\n' "$ZERO64" >"$FIX/web/src/components/ui/affectui.sha256"
check_case "T8 tampered affectui.sha256" 1 "affectui.sha256" "badge.tsx"

FIX=$(new_fixture); zero_hash "$FIX/crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256" 'events\.ndjson'
check_case "T9 tampered IPC MANIFEST" 1 "MANIFEST.sha256" "events.ndjson"

# T10-T14: registry errors & missing --root
FIX=$(new_fixture); printf '{"schema_version":1,"features":[{"id":"a","kind":"capability","title":"A","summary":"x","files":["scripts/ghost-path.py"]}]}\n' >"$FIX/docs/feature-map/registry.json"
check_case "T10 registry missing path" 1 "listed file does not exist on disk" "scripts/ghost-path.py"

FIX=$(new_fixture); printf '{"schema_version":1,"features":[{"id":"a","kind":"capability","title":"A","summary":"x","files":["scripts/*.sh"]}]}\n' >"$FIX/docs/feature-map/registry.json"
check_case "T11 registry glob wildcard" 1 "glob wildcards are not allowed" "scripts/*.sh"

FIX=$(new_fixture); printf '{ this is not json\n' >"$FIX/docs/feature-map/registry.json"
check_case "T12 invalid registry JSON" 1 "invalid JSON"

FIX=$(new_fixture); printf '{"schema_version":1,"features":[{"id":"dup-id","kind":"capability","title":"1","summary":"a","files":[]},{"id":"dup-id","kind":"capability","title":"2","summary":"b","files":[]}]}\n' >"$FIX/docs/feature-map/registry.json"
check_case "T13 duplicate feature id" 1 "duplicate feature id" "dup-id"

run_check "$TMP_BASE/does-not-exist-xyz"
expect_rc 2 "T14 missing --root exits rc2"

# T15-T19: fail-closed zero checksum sections
FIX=$(new_fixture); sed -i -E 's/^([0-9a-fA-F]{64}[[:space:]]+)/  \1/' "$FIX/deploy/systemd/README.md"
check_case "T15 indented systemd checksums" 1 "deploy/systemd/README.md" "at least one sha256sum"

FIX=$(new_fixture); sed -i -E '/^[0-9a-fA-F]{64}[[:space:]]/d' "$FIX/deploy/systemd/README.md"
check_case "T16 emptied systemd checksums" 1 "at least one sha256sum"

FIX=$(new_fixture); : >"$FIX/crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256"
check_case "T17 emptied IPC MANIFEST" 1 "MANIFEST.sha256" "at least one sha256 entry"

FIX=$(new_fixture); sed -i 's#src/components/ui/affectui\.sha256#src/components/ui/affectui-manifest.txt#g' "$FIX/web/THIRD_PARTY_NOTICES.md"
check_case "T18 missing affectui.sha256 ref" 1 "*.sha256" "THIRD_PARTY_NOTICES.md"

FIX=$(new_fixture); : >"$FIX/web/src/components/ui/affectui.sha256"
check_case "T19 empty affectui.sha256" 1 "affectui.sha256" "contains zero sha256 entries"

# T20-T27: GFM double-hyphen slugs, Pandoc {#id}, HTML anchors, fences, code-span placeholders
FIX=$(new_fixture); printf '\n## Safety & Recovery\n\n[ok](#safety--recovery)\n' >>"$FIX/docs/guide.md"
check_case "T20 GFM double-hyphen slug passes" 0

FIX=$(new_fixture); printf '\n## Safety & Recovery\n\n[bad](#safety-recovery)\n' >>"$FIX/docs/guide.md"
check_case "T21 collapsed single-hyphen slug fails" 1 "safety-recovery"

FIX=$(new_fixture); printf '\n## Legacy Heading {#legacy-id}\n\n[legacy](#legacy-id)\n' >>"$FIX/README.md"
check_case "T22 Pandoc {#id} rejected" 1 "legacy-id"

FIX=$(new_fixture); printf '\n<a id="explicit-html-anchor"></a>\n<a name="named-html-anchor"></a>\n\n## Real HTML Anchor\n\n[id](#explicit-html-anchor) [name](#named-html-anchor)\n' >>"$FIX/docs/guide.md"
check_case "T23 HTML <a id>/<a name> anchors pass" 0

FIX=$(new_fixture); printf '\n```markdown\n[fake](./unclosed-fake.md)\n' >>"$FIX/README.md"
check_case "T24 unclosed fence fails" 1 "unclosed code fence"

FIX=$(new_fixture)
cat >>"$FIX/docs/guide.md" <<'EOF'

- List item with indented fence:

    ```text
    [fake](./should-not-exist.md)
    ```

  Real link: [back](../README.md).
EOF
check_case "T25 indented list-item fence passes" 0

FIX=$(new_fixture); printf '\n## Manifest Placeholder (%s)\n\n[ok](#manifest-placeholder-fmxjson)\n' "\`fm/<x>.json\`" >>"$FIX/docs/guide.md"
check_case "T26 code-span <placeholder> keeps inner words" 0

FIX=$(new_fixture); printf '\n## Manifest Placeholder (%s)\n\n[bad](#manifest-placeholder-fmjson)\n' "\`fm/<x>.json\`" >>"$FIX/docs/guide.md"
check_case "T27 over-stripped code-span slug fails" 1 "manifest-placeholder-fmjson"

# T28-T31: wild-file audit, boundary exclusions, dangling symlinks, unreadable dir
FIX=$(new_fixture); printf 'export const w = 1;\n' >"$FIX/web/src/wild-module.js"
check_case "T28 wild file fails" 1 "wild file not registered to any feature" "web/src/wild-module.js"

FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" 'r["boundary"]["exclusions"]=[{"id":"logs","pattern":"**/*.log","category":"transient","reason":"test"}]'
printf 'noise\n' >"$FIX/web/src/scratch.log"
printf 'export const s = 1;\n' >"$FIX/web/src/still-wild.ts"
check_case "T29 exclusion ignores log, catches wild ts" 1 "web/src/still-wild.ts"
expect_not_has "T29 scratch.log excluded" "scratch.log"

FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" 'r["boundary"]["exclusions"]=[{"id":"git","pattern":".git/**","category":"vcs","reason":"git"}]'
git -C "$FIX" init -q
ln -s ./no-such-target "$FIX/web/src/dangling-wild.ts"
git -C "$FIX" add web/src/dangling-wild.ts
ln -s ./no-such-target "$FIX/web/src/untracked-dangling.ts"
check_case "T30 tracked dangling symlink fails wild" 1 "web/src/dangling-wild.ts"
expect_not_has "T30 untracked dangling ignored" "untracked-dangling.ts"

edit_reg "$FIX/docs/feature-map/registry.json" 'r["features"][0]["files"].append("web/src/dangling-wild.ts")'
check_case "T30 registering tracked dangling clears" 0

edit_reg "$FIX/docs/feature-map/registry.json" 'r["features"][0]["files"].append("web/src/untracked-dangling.ts")'
check_case "T30 registering untracked dangling rejected" 1 "listed file does not exist on disk"

if [ "$(id -u)" -ne 0 ]; then
  FIX=$(new_fixture)
  mkdir -p "$FIX/web/src/unreadable"
  chmod 000 "$FIX/web/src/unreadable"
  run_check "$FIX"
  chmod 0700 "$FIX/web/src/unreadable"
  expect_rc 1 "T31 unreadable dir fails closed"
  expect_has "T31 reports wild-file-walk" "wild-file-walk"
fi

# T32-T35: intent & derives_from governance
FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" 'r["intent"]=[{"id":"intent-x","statement":"x","examples":[],"counterexamples":[]}]; r["features"][0]["derives_from"]=["intent-x"]'
check_case "T32 valid intent & derives_from pass" 0

FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" 'r["intent"]=[{"id":"intent-x","statement":"x","examples":[],"counterexamples":[]}]'
check_case "T33 missing derives_from fails" 1 "orphaned: no \`derives_from\` intent"

FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" 'r["intent"]=[{"id":"intent-x","statement":"x","examples":[],"counterexamples":[]}]; r["features"][0]["derives_from"]=["intent-ghost"]'
check_case "T34 undeclared intent fails" 1 "derives from undeclared intent \`intent-ghost\`"

FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" 'r["intent"]=[{"id":"intent-x","statement":"x","examples":[],"counterexamples":[]},{"id":"intent-unused","statement":"u","examples":[],"counterexamples":[]}]; r["features"][0]["derives_from"]=["intent-x"]'
check_case "T35 unused intent clause fails" 1 "intent clause \`intent-unused\` is not derived by any feature"

printf '\ncheck-docs-test: %d passed, %d failed\n' "$OK_COUNT" "$BAD_COUNT"
[ "$BAD_COUNT" -eq 0 ]
