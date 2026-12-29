#!/usr/bin/env bash
# Scratch-fixture contract tests for scripts/check-docs.py (T1-T45).
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck disable=SC1091
. "$SCRIPT_DIR/../deploy/test-common.sh"

CHECKER="$SCRIPT_DIR/check-docs.py"
PYTHON="${PYTHON:-python3}"
TMP_BASE=$(mktemp -d "${TMPDIR:-/tmp}/check-docs-test.XXXXXX")
trap 'rm_tree "$TMP_BASE"' EXIT

OUT="" RC=0
ZERO64=$(printf '%064d' 0)

run_check() {
  RC=0
  OUT=$("$PYTHON" -I "$CHECKER" --root "$1" 2>&1) || RC=$?
}
hash_of() { sha256sum -- "$1" | awk '{print $1}'; }
py_edit() {
  "$PYTHON" -I -c "import re, sys; p = sys.argv[1]; s = open(p, encoding='utf-8').read(); $2
open(p, 'w', encoding='utf-8').write(s)" "$1"
}
zero_hash() {
  py_edit "$1" "s = re.sub(r'^[0-9a-fA-F]{64}(?=.*' + r'''$2''' + r')', '$ZERO64', s, flags=re.M)"
}
edit_reg() {
  "$PYTHON" -I -c "import json, sys; p = sys.argv[1]; r = json.load(open(p, encoding='utf-8')); $2
open(p, 'w', encoding='utf-8').write(json.dumps(r, indent=2) + '\n')" "$1"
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
  printf '# Guide\nBack to [README](../README.md), [top](#guide), [storage GC](./storage.md#systemic-auto-gc).\n' \
    >"$d/docs/guide.md"
  # shellcheck disable=SC2016
  printf '# Storage\n## Disk room\nBody.\n<a id="systemic-auto-gc"></a>\n### Systemic Auto-GC (`spawn gc` & timer)\nBody.\n' \
    >"$d/docs/storage.md"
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
{"schema_version":1,"initiative_id":"t-test-fixture","boundary":{"exclusions":[]},"features":[{
  "id":"cap-fixture-docs","kind":"capability","title":"Fixture Docs","summary":"Fixture feature.",
  "files":["README.md","README.zh-CN.md","docs/guide.md","docs/storage.md","deploy/systemd/README.md",
    "deploy/systemd/spawn-x.service","deploy/session-backup.sh",
    "crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256",
    "crates/spawn-core/testdata/spawn-ipc-v1/events.ndjson","web/THIRD_PARTY_NOTICES.md",
    "web/src/inline-lib.js","web/src/components/ui/affectui.sha256",
    "web/src/components/ui/badge.tsx","docs/feature-map/registry.json"]}]}
EOF
}

new_fixture() { local d; d=$(mktemp -d "$TMP_BASE/case.XXXXXX"); build_fixture "$d"; printf '%s\n' "$d"; }
expect_has() { case "$OUT" in *"$2"*) pass "$1" ;; *) fail "$1 (missing '$2')" ;; esac; }
expect_not_has() { case "$OUT" in *"$2"*) fail "$1 (unexpected '$2')" ;; *) pass "$1" ;; esac; }
check_case() {
  local lbl=$1 want=$2 n1=${3-} n2=${4-}
  run_check "$FIX"
  assert_eq "$lbl" "$RC" "$want"
  [ -z "$n1" ] || expect_has "$lbl: $n1" "$n1"
  [ -z "$n2" ] || expect_has "$lbl: $n2" "$n2"
}

printf 'check-docs-test: checker=%s python=%s\n' "$CHECKER" "$PYTHON"

# T1-T5: happy path, links, anchors, EN/ZH heading parity
FIX=$(new_fixture); check_case "T1 happy fixture" 0 "check-docs: OK"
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
REG_PRE='{"schema_version":1,"features":['
FIX=$(new_fixture); printf '%s{"id":"a","kind":"capability","title":"A","summary":"x","files":["scripts/ghost-path.py"]}]}\n' "$REG_PRE" >"$FIX/docs/feature-map/registry.json"
check_case "T10 registry missing path" 1 "listed file does not exist on disk" "scripts/ghost-path.py"
FIX=$(new_fixture); printf '%s{"id":"a","kind":"capability","title":"A","summary":"x","files":["scripts/*.sh"]}]}\n' "$REG_PRE" >"$FIX/docs/feature-map/registry.json"
check_case "T11 registry glob wildcard" 1 "glob wildcards are not allowed" "scripts/*.sh"
FIX=$(new_fixture); printf '{ this is not json\n' >"$FIX/docs/feature-map/registry.json"
check_case "T12 invalid registry JSON" 1 "invalid JSON"
FIX=$(new_fixture)
printf '%s{"id":"dup-id","kind":"capability","title":"1","summary":"a","files":[]},{"id":"dup-id","kind":"capability","title":"2","summary":"b","files":[]}]}\n' "$REG_PRE" \
  >"$FIX/docs/feature-map/registry.json"
check_case "T13 duplicate feature id" 1 "duplicate feature id" "dup-id"
run_check "$TMP_BASE/does-not-exist-xyz"; assert_eq "T14 missing --root exits rc2" "$RC" 2

# T15-T19: fail-closed zero checksum sections
FIX=$(new_fixture); py_edit "$FIX/deploy/systemd/README.md" "s = re.sub(r'^([0-9a-fA-F]{64}\s+)', r'  \1', s, flags=re.M)"
check_case "T15 indented systemd checksums" 1 "deploy/systemd/README.md" "at least one sha256sum"
FIX=$(new_fixture); py_edit "$FIX/deploy/systemd/README.md" "s = re.sub(r'^[0-9a-fA-F]{64}\s+.*\n?', '', s, flags=re.M)"
check_case "T16 emptied systemd checksums" 1 "at least one sha256sum"
FIX=$(new_fixture); : >"$FIX/crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256"
check_case "T17 emptied IPC MANIFEST" 1 "MANIFEST.sha256" "at least one sha256 entry"
FIX=$(new_fixture); py_edit "$FIX/web/THIRD_PARTY_NOTICES.md" "s = s.replace('src/components/ui/affectui.sha256', 'src/components/ui/affectui-manifest.txt')"
check_case "T18 missing affectui.sha256 ref" 1 "*.sha256" "THIRD_PARTY_NOTICES.md"
FIX=$(new_fixture); : >"$FIX/web/src/components/ui/affectui.sha256"
check_case "T19 empty affectui.sha256" 1 "affectui.sha256" "contains zero sha256 entries"
FIX=$(new_fixture); py_edit "$FIX/deploy/systemd/README.md" "s = s.replace('deploy/systemd/spawn-x.service\n', 'deploy/systemd/spawn-x.service\nnot-a-checksum-line\n')"
check_case "T48 malformed line in README checksum block" 1 "malformed checksum line" "not-a-checksum-line"
FIX=$(new_fixture); printf 'this is not a sha256 line\n' >>"$FIX/web/src/components/ui/affectui.sha256"
check_case "T49 malformed line in .sha256 manifest" 1 "malformed checksum line" "affectui.sha256"

# T20-T27: GFM double-hyphen slugs, Pandoc {#id}, HTML anchors, fences, code-span placeholders
FIX=$(new_fixture); printf '\n## Safety & Recovery\n\n[ok](#safety--recovery)\n' >>"$FIX/docs/guide.md"
check_case "T20 GFM double-hyphen slug passes" 0
FIX=$(new_fixture); printf '\n## Safety & Recovery\n\n[bad](#safety-recovery)\n' >>"$FIX/docs/guide.md"
check_case "T21 collapsed single-hyphen slug fails" 1 "safety-recovery"
FIX=$(new_fixture); printf '\n## Legacy Heading {#legacy-id}\n\n[legacy](#legacy-id)\n' >>"$FIX/README.md"
check_case "T22 Pandoc {#id} rejected" 1 "legacy-id"
FIX=$(new_fixture)
printf '\n<a id="explicit-html-anchor"></a>\n<a name="named-html-anchor"></a>\n\n## Real HTML Anchor\n\n[id](#explicit-html-anchor) [name](#named-html-anchor)\n' \
  >>"$FIX/docs/guide.md"
check_case "T23 HTML <a id>/<a name> anchors pass" 0
FIX=$(new_fixture); printf '\n```markdown\n[fake](./unclosed-fake.md)\n' >>"$FIX/README.md"
check_case "T24 unclosed fence fails" 1 "unclosed code fence"
FIX=$(new_fixture)
# shellcheck disable=SC2016
printf '\n- List item with indented fence:\n\n  ```text\n  [fake](./should-not-exist.md)\n  ```\n\n  Real link: [back](../README.md).\n' >>"$FIX/docs/guide.md"
check_case "T25 up-to-3-space indented fence passes" 0
FIX=$(new_fixture)
cat >>"$FIX/docs/guide.md" <<'EOF'

    ```text
    [fake](./should-not-exist.md)
    ```
EOF
check_case "T25b 4-space-indented fence is not a fence" 1 "should-not-exist.md"
FIX=$(new_fixture); printf '\n## Manifest Placeholder (%s)\n\n[ok](#manifest-placeholder-fmxjson)\n' "\`fm/<x>.json\`" >>"$FIX/docs/guide.md"
check_case "T26 code-span <placeholder> keeps inner words" 0
FIX=$(new_fixture); printf '\n## Manifest Placeholder (%s)\n\n[bad](#manifest-placeholder-fmjson)\n' "\`fm/<x>.json\`" >>"$FIX/docs/guide.md"
check_case "T27 over-stripped code-span slug fails" 1 "manifest-placeholder-fmjson"

# T28-T31: wild-file audit, boundary exclusions, dangling symlinks, unreadable dir
FIX=$(new_fixture); printf 'export const w = 1;\n' >"$FIX/web/src/wild-module.js"
check_case "T28 wild file fails" 1 "wild file not registered to any feature" "web/src/wild-module.js"
FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" \
  'r["boundary"]["exclusions"]=[{"id":"logs","pattern":"**/*.log","category":"transient","reason":"test"}]'
printf 'noise\n' >"$FIX/web/src/scratch.log"; printf 'export const s = 1;\n' >"$FIX/web/src/still-wild.ts"
check_case "T29 exclusion ignores log, catches wild ts" 1 "web/src/still-wild.ts"
expect_not_has "T29 scratch.log excluded" "scratch.log"

FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" \
  'r["boundary"]["exclusions"]=[{"id":"git","pattern":".git/**","category":"vcs","reason":"git"}]'
git -C "$FIX" init -q
ln -s ./no-such-target "$FIX/web/src/dangling-wild.ts"; git -C "$FIX" add web/src/dangling-wild.ts
ln -s ./no-such-target "$FIX/web/src/untracked-dangling.ts"
check_case "T30 tracked dangling symlink fails wild" 1 "web/src/dangling-wild.ts"
expect_not_has "T30 untracked dangling ignored" "untracked-dangling.ts"
edit_reg "$FIX/docs/feature-map/registry.json" 'r["features"][0]["files"].append("web/src/dangling-wild.ts")'
check_case "T30 registering tracked dangling clears" 0
edit_reg "$FIX/docs/feature-map/registry.json" 'r["features"][0]["files"].append("web/src/untracked-dangling.ts")'
check_case "T30 registering untracked dangling rejected" 1 "listed file does not exist on disk"

if [ "$(id -u)" -ne 0 ]; then
  FIX=$(new_fixture); mkdir -p "$FIX/web/src/unreadable"; chmod 000 "$FIX/web/src/unreadable"
  run_check "$FIX"; chmod 0700 "$FIX/web/src/unreadable"
  assert_eq "T31 unreadable dir fails closed" "$RC" 1
  expect_has "T31 reports wild-file-walk" "wild-file-walk"
fi

# T32-T35: intent & derives_from governance
INTENT_ONE='[{"id":"intent-x","statement":"x","examples":[],"counterexamples":[]}]'
INTENT_TWO='[{"id":"intent-x","statement":"x","examples":[],"counterexamples":[]},{"id":"intent-unused","statement":"u","examples":[],"counterexamples":[]}]'
FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" "r['intent']=$INTENT_ONE; r['features'][0]['derives_from']=['intent-x']"
check_case "T32 valid intent & derives_from pass" 0
FIX=$(new_fixture); edit_reg "$FIX/docs/feature-map/registry.json" "r['intent']=$INTENT_ONE"
check_case "T33 missing derives_from fails" 1 "orphaned: no \`derives_from\` intent"
FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" "r['intent']=$INTENT_ONE; r['features'][0]['derives_from']=['intent-ghost']"
check_case "T34 undeclared intent fails" 1 "derives from undeclared intent \`intent-ghost\`"
FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" "r['intent']=$INTENT_TWO; r['features'][0]['derives_from']=['intent-x']"
check_case "T35 unused intent clause fails" 1 "intent clause \`intent-unused\` is not derived by any feature"

# T36-T45: SSOT manual, docs/*.md manifest, web routes, legacy tombstones, HTTP ROUTES & BridgeRpcCommand parity
build_ssot_fixture() {
  local d=$1
  build_fixture "$d"
  mkdir -p "$d/crates/spawn-cli/src" "$d/crates/spawn-node-proto/src" "$d/web/src/components/agents"
  printf '[workspace]\nmembers = []\n' >"$d/Cargo.toml"
  printf '\nSee [Design Manual](./docs/SPAWN-MANUAL.tree.md).\n' >>"$d/README.md"
  printf '\n见[设计手册](./docs/SPAWN-MANUAL.tree.md)。\n' >>"$d/README.zh-CN.md"
  printf '# Agents\nRead [manual](./docs/SPAWN-MANUAL.tree.md).\n' >"$d/AGENTS.md"
  cat >"$d/docs/SPAWN-MANUAL.tree.md" <<'EOF'
# Spawn Manual
```text
spawn/SPAWN-MANUAL
├── 0_Authority_And_Doc_Manifest
│   └── Allowed_Docs_Manifest
│       ├── `docs/SPAWN-MANUAL.tree.md`
│       ├── `docs/api.md`
│       ├── `docs/guide.md`
│       ├── `docs/node-protocol-v1.md`
│       └── `docs/storage.md`
├── 2_Control_Plane_And_Isomorphic_Node
│   └── `guardian.ensure`
├── 4_Web_UI_Mental_Model_Constitution
│   └── `#/fleet`, `#/agents`, `#/settings`
└── 6_Legacy_Tombstones_And_Hard_Guardrails
    └── Banned_Legacy_Files
        └── `web/src/components/agents/AgentDiscoverySidebar.tsx`
```
EOF
  cat >"$d/docs/api.md" <<'EOF'
# API
| GET | `/api/home` | home |
| POST | `/api/nodes/<name>/guardian/ensure` | ensure |
EOF
  cat >"$d/docs/node-protocol-v1.md" <<'EOF'
# Node Proto
Methods: `terminal.send`, `guardian.ensure`.
EOF
  printf 'export type NavView = "fleet" | "agents" | "settings";\n' >"$d/web/src/navigation.ts"
  printf 'export default function App(view: string) { return view === "fleet" || view === "agents"; }\n' >"$d/web/src/App.tsx"
  cat >"$d/crates/spawn-cli/src/serve.rs" <<'EOF'
pub(super) const ROUTES: &[(&str, &str)] = &[
    ("GET", "/api/home"),
    ("POST", "/api/nodes/<name>/guardian/ensure"),
];
EOF
  cat >"$d/crates/spawn-node-proto/src/terminal_bridge.rs" <<'EOF'
pub enum BridgeRpcCommand {
    #[serde(rename = "terminal.send")]
    Send { text: String },
    #[serde(rename = "guardian.ensure")]
    EnsureGuardian {},
}
EOF
  edit_reg "$d/docs/feature-map/registry.json" 'r["features"][0]["files"].extend([
    "Cargo.toml","AGENTS.md","docs/SPAWN-MANUAL.tree.md","docs/api.md","docs/node-protocol-v1.md",
    "web/src/navigation.ts","web/src/App.tsx",
    "crates/spawn-cli/src/serve.rs","crates/spawn-node-proto/src/terminal_bridge.rs"])'
}
new_ssot_fixture() { local d; d=$(mktemp -d "$TMP_BASE/ssot.XXXXXX"); build_ssot_fixture "$d"; printf '%s\n' "$d"; }

FIX=$(new_ssot_fixture); check_case "T36 full SSOT + auto-gates fixture passes" 0 "check-docs: OK"
FIX=$(new_ssot_fixture); rm "$FIX/AGENTS.md"
edit_reg "$FIX/docs/feature-map/registry.json" 'r["features"][0]["files"].remove("AGENTS.md")'
check_case "T37 missing AGENTS.md fails closed" 1 "AGENTS.md is missing"
FIX=$(new_ssot_fixture); py_edit "$FIX/README.md" "s = ''.join(l for l in s.splitlines(True) if 'SPAWN-MANUAL.tree.md' not in l)"
check_case "T38 README missing SSOT link fails" 1 "README.md must link to docs/SPAWN-MANUAL.tree.md"
FIX=$(new_ssot_fixture); printf '# Rogue\n' >"$FIX/docs/rogue.md"
edit_reg "$FIX/docs/feature-map/registry.json" 'r["features"][0]["files"].append("docs/rogue.md")'
check_case "T39 unlisted rogue docs/*.md fails manifest guard" 1 "unlisted docs/*.md" "docs/rogue.md"
FIX=$(new_ssot_fixture)
py_edit "$FIX/docs/SPAWN-MANUAL.tree.md" "s = s.replace('\`docs/storage.md\`', '\`docs/storage.md\`\n│       └── \`docs/ghost.md\`', 1)"
check_case "T40 manifest declaring missing doc fails" 1 "Allowed_Docs_Manifest declares missing file" "docs/ghost.md"
FIX=$(new_ssot_fixture); printf 'export type NavView = "fleet" | "agents" | "settings" | "unlisted";\n' >"$FIX/web/src/navigation.ts"
check_case "T41 undocumented web route fails parity" 1 "missing canonical web route" "#/unlisted"
FIX=$(new_ssot_fixture); printf 'export const dead = 1;\n' >"$FIX/web/src/components/agents/AgentDiscoverySidebar.tsx"
edit_reg "$FIX/docs/feature-map/registry.json" 'r["features"][0]["files"].append("web/src/components/agents/AgentDiscoverySidebar.tsx")'
check_case "T42 banned legacy tombstone reappearing fails" 1 "banned legacy tombstone file reappeared" "AgentDiscoverySidebar.tsx"
FIX=$(new_ssot_fixture); py_edit "$FIX/docs/api.md" "s = ''.join(l for l in s.splitlines(True) if 'guardian/ensure' not in l)"
check_case "T43 undocumented HTTP ROUTE fails parity" 1 "missing canonical HTTP route" "/api/nodes/<name>/guardian/ensure"
FIX=$(new_ssot_fixture)
cat >"$FIX/docs/node-protocol-v1.md" <<'EOF'
# Node Proto
Methods: `terminal.send`.
EOF
check_case "T44 undocumented BridgeRpcCommand fails parity" 1 "missing BridgeRpcCommand method" "guardian.ensure"
FIX=$(new_ssot_fixture); py_edit "$FIX/docs/SPAWN-MANUAL.tree.md" "s = ''.join(l for l in s.splitlines(True) if 'guardian.ensure' not in l)"
check_case "T45 missing guardian.ensure in SPAWN-MANUAL fails" 1 "missing \`guardian.ensure\` RPC" "docs/SPAWN-MANUAL.tree.md"
FIX=$(new_ssot_fixture); py_edit "$FIX/AGENTS.md" "s += 'x' * (4096 - len(s.encode()))"
check_case "T46 AGENTS.md exactly 4096 bytes passes" 0 "check-docs: OK"
FIX=$(new_ssot_fixture); py_edit "$FIX/AGENTS.md" "s += 'é' * 2049"
agents_bytes=$(wc -c <"$FIX/AGENTS.md")
check_case "T47 AGENTS.md over 4096 bytes reports actual size" 1 "AGENTS.md is ${agents_bytes} bytes" "4096-byte hard limit"

# T50-T59: symlink inventory & escapes, exclusion validation, checksum path/fence guards, single-quoted routes
FIX=$(new_fixture); ln -s inline-lib.js "$FIX/web/src/alias-link.js"
check_case "T50 in-repo file symlink is in-scope wild" 1 "wild file not registered to any feature" "web/src/alias-link.js"
edit_reg "$FIX/docs/feature-map/registry.json" 'r["features"][0]["files"].append("web/src/alias-link.js")'
check_case "T50 registered in-repo file symlink passes" 0 "check-docs: OK"
FIX=$(new_fixture); ln -s components "$FIX/web/src/components-link"
check_case "T51 in-repo directory symlink is in-scope wild" 1 "wild file not registered to any feature" "web/src/components-link"
edit_reg "$FIX/docs/feature-map/registry.json" 'r["features"][0]["files"].append("web/src/components-link")'
check_case "T51 registered directory symlink passes" 0 "check-docs: OK"
outside_target=$TMP_BASE/outside-escape.png
printf 'x' >"$outside_target"
FIX=$(new_fixture); ln -s "$outside_target" "$FIX/web/src/escape.js"
check_case "T52 symlink escaping repo fails closed" 1 "symlink resolves outside repository root" "web/src/escape.js"
FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" 'r["boundary"]["exclusions"]=[{"id":"all","pattern":"**","category":"transient","reason":"test"}]'
check_case "T53 overly broad exclusion ** rejected" 1 "overly broad" "boundary.exclusions"
FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" 'r["boundary"]["exclusions"]=[{"id":"all","pattern":"*","category":"transient","reason":"test"}]'
check_case "T53b overly broad exclusion * rejected" 1 "overly broad" "boundary.exclusions"
FIX=$(new_fixture)
edit_reg "$FIX/docs/feature-map/registry.json" 'r["boundary"]["exclusions"]=[{"id":"crates","pattern":"crates/**","category":"transient","reason":"test"}]'
check_case "T54 blanket source exclusion crates/** rejected" 1 "blanket-excludes source tree crates/**"
FIX=$(new_fixture)
printf '%s  deploy/session-backup.sh\n' "$(hash_of "$FIX/deploy/session-backup.sh")" >>"$FIX/deploy/systemd/README.md"
check_case "T55 unfenced systemd checksum line rejected" 1 "unfenced sha256 checksum line" "deploy/systemd/README.md"
FIX=$(new_fixture)
printf '%s  ../outside.sh\n' "$ZERO64" >>"$FIX/crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256"
check_case "T56 checksum path traversal rejected" 1 "unsafe checksum path" "../outside.sh"
FIX=$(new_fixture)
printf '%s  /etc/passwd\n' "$ZERO64" >>"$FIX/crates/spawn-core/testdata/spawn-ipc-v1/MANIFEST.sha256"
check_case "T57 absolute checksum path rejected" 1 "unsafe checksum path" "/etc/passwd"
FIX=$(new_ssot_fixture)
printf "export type NavView = 'fleet' | 'agents' | 'settings' | 'unlisted-sq';\n" >"$FIX/web/src/navigation.ts"
check_case "T58 single-quoted nav route extracted" 1 "missing canonical web route" "#/unlisted-sq"
FIX=$(new_ssot_fixture)
printf "export default function App(view: string) { return view === 'fleet' || view === 'unlisted-app'; }\n" >"$FIX/web/src/App.tsx"
check_case "T59 single-quoted App view route extracted" 1 "missing canonical web route" "#/unlisted-app"

# T60-T64: CommonMark fence parity, unfenced checksum prefixes, bounded exclusion patterns
FIX=$(new_fixture)
py_edit "$FIX/deploy/systemd/README.md" "s = s.replace('deploy/session-backup.sh\n', 'deploy/session-backup.sh\n~~~\n', 1)"
zero_hash "$FIX/deploy/systemd/README.md" 'deploy/systemd/spawn-x\.service'
check_case "T60 tilde fence inside backtick text fence does not split checksum block" 1 "sha256 mismatch" "deploy/systemd/spawn-x.service"

FIX=$(new_fixture)
printf -- '- %s  deploy/session-backup.sh\n' "$(hash_of "$FIX/deploy/session-backup.sh")" >>"$FIX/deploy/systemd/README.md"
check_case "T61 list-prefixed unfenced checksum line rejected" 1 "unfenced sha256 checksum line" "deploy/systemd/README.md"

FIX=$(new_fixture)
printf -- '> %s  deploy/session-backup.sh\n' "$(hash_of "$FIX/deploy/session-backup.sh")" >>"$FIX/deploy/systemd/README.md"
check_case "T62 blockquote-prefixed unfenced checksum line rejected" 1 "unfenced sha256 checksum line" "deploy/systemd/README.md"

FIX=$(new_fixture)
printf -- '- %s  src/inline-lib.js\n' "$(hash_of "$FIX/web/src/inline-lib.js")" >>"$FIX/web/THIRD_PARTY_NOTICES.md"
check_case "T63 THIRD_PARTY_NOTICES rejects list-prefixed unfenced checksum" 1 "unfenced sha256 checksum line" "THIRD_PARTY_NOTICES.md"

FIX=$(new_fixture)
deep_pat=$(python3 -I -c 'print("/".join(["**"] * 99 + ["zzz"]))')
edit_reg "$FIX/docs/feature-map/registry.json" \
  "r['boundary']['exclusions']=[{'id':'deep','pattern':'${deep_pat}','category':'transient','reason':'test'}]"
check_case "T64 100-segment exclusion pattern rejected fast" 1 "boundary.exclusions" "segments"

FIX=$(new_fixture)
long_pat=$(python3 -I -c 'print("a" * 1100)')
edit_reg "$FIX/docs/feature-map/registry.json" \
  "r['boundary']['exclusions']=[{'id':'long','pattern':'${long_pat}','category':'transient','reason':'test'}]"
check_case "T65 over-1KiB exclusion pattern rejected" 1 "boundary.exclusions" "1024-byte limit"

for bad_pat in 'crates/**//**' 'crates///**'; do
  FIX=$(new_fixture)
  edit_reg "$FIX/docs/feature-map/registry.json" \
    "r['boundary']['exclusions']=[{'id':'bad','pattern':'${bad_pat}','category':'transient','reason':'test'}]"
  check_case "T66 empty-segment exclusion ${bad_pat} rejected" 1 "boundary.exclusions" "empty path segment"
done

finish_suite "check-docs-test"
