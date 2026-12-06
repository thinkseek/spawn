#!/usr/bin/env bash
# Smoke tests for scripts/fleet-build-manifest.sh, paired with
# scripts/fleet-sync-node.sh: every manifest built here is read back by
# `fleet-sync-node.sh --dry-run --manifest`, and one is installed for real
# into a scratch bin dir. Everything happens in a temporary directory: fake
# binaries, a fake systemctl that only logs. Nothing on the host changes.
#
#   bash scripts/test-fleet-build-manifest.sh

# Checks are strings eval'd by check(), so their $vars expand there, late.
# shellcheck disable=SC2016,SC2034

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
build="$here/fleet-build-manifest.sh"
sync="$here/fleet-sync-node.sh"
root=$(mktemp -d "${TMPDIR:-/tmp}/test-fleet-build-manifest.XXXXXX")
trap 'rm -rf "$root"' EXIT

pass=0
fail=0
ok() { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -z "${out:-}" ] || printf '%s\n' "$out" | sed 's/^/     | /'; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

if command -v sha256sum >/dev/null 2>&1; then
  sum() { sha256sum "$1" | cut -d' ' -f1; }
else
  sum() { shasum -a 256 "$1" | cut -d' ' -f1; }
fi

spawn_sha=$(printf 'c%.0s' {1..40})
node_sha=$(printf 'd%.0s' {1..40})

# make_bin <path> <version>: a fake binary answering --version.
make_bin() {
  printf '#!/bin/sh\n[ "$1" = --version ] && { echo "%s"; exit 0; }\nexit 0\n' "$2" > "$1"
  chmod 0755 "$1"
}

fake_systemctl="$root/systemctl"
printf '#!/bin/sh\necho "$*" >> "%s/systemctl.log"\n' "$root" > "$fake_systemctl"
chmod 0755 "$fake_systemctl"

# The build's outputs: binaries (deliberately not executable, to show the
# staged copies are) and a web UI tree.
bins="$root/target/release"
web="$root/web/dist"
mkdir -p "$bins" "$web/assets"
make_bin "$bins/spawn-node" v3-node
make_bin "$bins/spawn" v3-spawn
make_bin "$bins/spawn-hc" v3-hc
chmod 0644 "$bins/spawn-node"
echo '<html>v3</html>' > "$web/index.html"
echo 'console.log(3)' > "$web/assets/app.js"

run_build() {
  set +e
  out=$(bash "$build" "$@" 2>&1)
  rc=$?
  set -e
}
run_sync() {
  set +e
  out=$(bash "$sync" --systemctl "$fake_systemctl" --health-interval 0 --health-timeout 5 "$@" 2>&1)
  rc=$?
  set -e
}
# manifest_line <manifest> <artifact>: the artifact's sha256 in the manifest.
manifest_sum() { awk -v n="$2" '$2 == n { print $1 }' "$1"; }

# 1. Node mode: spawn-node alone, exact checksums, the manifest round-trips.
out1="$root/out-node"
run_build --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --out-dir "$out1"
check "node: build exits 0" '[ "$rc" = 0 ]'
m="$out1/release.manifest"
check "node: manifest written, no temporary left" '[ -f "$m" ] && [ ! -e "$m.tmp" ]'
check "node: out dir holds spawn-node and the manifest only" \
  '[ "$(ls -A "$out1" | sort | tr "\n" " ")" = "release.manifest spawn-node " ]'
check "node: staged spawn-node is executable" '[ -x "$out1/spawn-node" ]'
check "node: spawn_sha line" 'grep -qx "spawn_sha=$spawn_sha" "$m"'
check "node: node_sha line" 'grep -qx "node_sha=$node_sha" "$m"'
check "node: artifacts line is the absolute out dir" \
  'grep -qx "artifacts=$(cd "$out1" && pwd -P)" "$m"'
check "node: checksum equals sha256 of the staged file" \
  '[ "$(manifest_sum "$m" spawn-node)" = "$(sum "$out1/spawn-node")" ]'
check "node: checksum equals sha256 of the input binary" \
  '[ "$(manifest_sum "$m" spawn-node)" = "$(sum "$bins/spawn-node")" ]'
check "node: no full-mode artifacts listed" '! grep -Eq "  (spawn|spawn-hc|web\.tar\.gz)$" "$m"'
check "node: every line is one fleet-sync-node.sh parses" \
  '! grep -Ev "^(#.*|spawn_sha=[0-9a-f]{40}|node_sha=[0-9a-f]{40}|artifacts=.+|[0-9a-f]{64}  [A-Za-z0-9._-]+)$" "$m"'
sync_bin="$root/sync-node/bin"
mkdir -p "$sync_bin"
run_sync --dry-run --manifest "$m" --bin-dir "$sync_bin"
check "node: fleet-sync-node.sh --dry-run accepts the manifest" '[ "$rc" = 0 ]'
check "node: dry run verified the checksums" \
  'grep -q "checksums: verified" <<<"$out" && grep -q "dry run: verified" <<<"$out"'
check "node: dry run names both SHAs" 'grep -q "spawn=$spawn_sha node=$node_sha" <<<"$out"'
check "node: dry run changed nothing" '[ -z "$(ls -A "$sync_bin")" ]'

# 2. Full mode: spawn-node, spawn, spawn-hc and web.tar.gz.
out2="$root/out-full"
run_build --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" \
  --bin-dir "$bins" --web-dir "$web" --out-dir "$out2"
check "full: build exits 0" '[ "$rc" = 0 ]'
m2="$out2/release.manifest"
for f in spawn-node spawn spawn-hc web.tar.gz; do
  check "full: $f checksum equals its staged sha256" \
    '[ -n "$(manifest_sum "$m2" '"$f"')" ] && [ "$(manifest_sum "$m2" '"$f"')" = "$(sum "$out2/'"$f"'")" ]'
done
check "full: manifest lists exactly four artifacts" '[ "$(grep -Ec "^[0-9a-f]{64}  " "$m2")" = 4 ]'
mkdir -p "$root/unpack"
tar -xzf "$out2/web.tar.gz" -C "$root/unpack"
check "full: web.tar.gz holds the web dir's contents at its root" \
  'cmp -s "$root/unpack/index.html" "$web/index.html" && cmp -s "$root/unpack/assets/app.js" "$web/assets/app.js"'
if tar --version 2>/dev/null | grep -q 'GNU tar'; then
  first=$(sum "$out2/web.tar.gz")
  sleep 1
  touch "$web/index.html"
  run_build --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" \
    --bin-dir "$bins" --web-dir "$web" --out-dir "$out2"
  check "full: web.tar.gz is the same bytes for the same tree (GNU tar)" \
    '[ "$rc" = 0 ] && [ "$(sum "$out2/web.tar.gz")" = "$first" ]'
fi
sync_full="$root/sync-full/bin"
mkdir -p "$sync_full"
run_sync --dry-run --mode full --manifest "$m2" --bin-dir "$sync_full"
check "full: fleet-sync-node.sh --dry-run --mode full accepts the manifest" '[ "$rc" = 0 ]'
check "full: dry run staged the web UI" 'grep -q "staged web" <<<"$out"'

# 3. A real (non-dry) sync from the built release, then already current.
: > "$root/systemctl.log"
run_sync --mode full --manifest "$m2" --bin-dir "$sync_full" --units "spawn-core.service"
check "install: sync from the built manifest exits 0" '[ "$rc" = 0 ]'
check "install: installed spawn-node is the built one" 'cmp -s "$sync_full/spawn-node" "$bins/spawn-node"'
check "install: web UI installed" 'cmp -s "$root/sync-full/web/index.html" "$web/index.html"'
check "install: state names both SHAs" \
  '[ "$(cat "$sync_full/.fleet-sync.state")" = "spawn_sha=$spawn_sha node_sha=$node_sha mode=full" ]'
check "install: units restarted" 'grep -q "restart -- spawn-core.service" "$root/systemctl.log"'
run_sync --mode full --manifest "$m2" --bin-dir "$sync_full"
check "install: second sync is already current" '[ "$rc" = 0 ] && grep -q "already current" <<<"$out"'

# 4. --artifacts-url goes into the manifest; --artifacts overrides it.
out3="$root/out-url"
run_build --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --out-dir "$out3" \
  --artifacts-url "https://releases.example.invalid/spawn/$spawn_sha"
check "url: build exits 0" '[ "$rc" = 0 ]'
check "url: artifacts line is the URL" \
  'grep -qx "artifacts=https://releases.example.invalid/spawn/$spawn_sha" "$out3/release.manifest"'
mkdir -p "$root/sync-url/bin"
run_sync --dry-run --manifest "$out3/release.manifest" --artifacts "$out3" --bin-dir "$root/sync-url/bin"
check "url: dry run against the staged copy (--artifacts) passes" '[ "$rc" = 0 ]'

# 5. A changed artifact after the build is refused by the sync (fail closed).
echo tampered >> "$out1/spawn-node"
run_sync --dry-run --manifest "$m" --bin-dir "$sync_bin"
check "tamper: dry run refuses a changed artifact" '[ "$rc" = 1 ] && grep -q "sha256 mismatch for spawn-node" <<<"$out"'

# 6. A rebuild replaces the manifest and the artifacts.
make_bin "$bins/spawn-node" v4-node
run_build --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --out-dir "$out1"
check "rebuild: exits 0" '[ "$rc" = 0 ]'
check "rebuild: checksum follows the new binary" \
  '[ "$(manifest_sum "$m" spawn-node)" = "$(sum "$bins/spawn-node")" ]'
check "rebuild: one spawn-node line" '[ "$(grep -c "  spawn-node$" "$m")" = 1 ]'
run_sync --dry-run --manifest "$m" --bin-dir "$sync_bin"
check "rebuild: round-trips again" '[ "$rc" = 0 ]'

# 7. Refusals: nothing published, and no secret-bearing URL written.
refused() { # <label> <want rc> <args...>
  local label=$1 want=$2 dir="$root/refused-$pass-$fail"
  shift 2
  run_build "$@" --out-dir "$dir"
  check "refuse: $label (exit $want, no manifest)" '[ "$rc" = '"$want"' ] && [ ! -e "$dir/release.manifest" ]'
}
refused "short spawn sha" 1 --spawn-sha abc1234 --node-sha "$node_sha" --bin-dir "$bins"
refused "upper-case node sha" 1 --spawn-sha "$spawn_sha" --node-sha "${node_sha^^}" --bin-dir "$bins"
refused "missing bin dir" 1 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$root/nope"
mkdir -p "$root/half"
make_bin "$root/half/spawn-node" x
refused "full mode without spawn/spawn-hc" 1 --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" \
  --bin-dir "$root/half" --web-dir "$web"
mkdir -p "$root/empty-web"
refused "full mode with an empty web dir" 1 --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" \
  --bin-dir "$bins" --web-dir "$root/empty-web"
refused "full mode without --web-dir" 2 --mode full --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins"
refused "--web-dir in node mode" 2 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --web-dir "$web"
refused "unknown mode" 2 --mode half --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins"
refused "unknown argument" 2 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --what x
refused "missing --node-sha" 2 --spawn-sha "$spawn_sha" --bin-dir "$bins"
refused "URL with userinfo" 1 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" \
  --artifacts-url "https://user:pw@releases.example.invalid/x"
check "refuse: the userinfo is not echoed" '! grep -q "pw@" <<<"$out"'
refused "URL with a query string" 1 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" \
  --artifacts-url "https://releases.example.invalid/x?token=abc"
refused "non-http URL" 1 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" \
  --artifacts-url "file:///srv/x"
run_build --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" --out-dir "$bins"
check "refuse: --out-dir equal to --bin-dir" '[ "$rc" = 1 ] && [ ! -e "$bins/release.manifest" ]'

# 8. Control-plane mode: stages SHA256SUMS, binaries, web.tar.gz, registry.json, and feature-coverage.json,
# natively compatible with deploy/self-upgrade.sh --role control-plane.
cp_bins="$root/cp-bins"
cp_repo="$root/cp-repo"
mkdir -p "$cp_bins" "$cp_repo/docs/feature-map"
cat > "$cp_bins/spawn" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
fake_head=$(printf 'a%.0s' {1..40})
if [ "${1-}" = "features" ] && [ "${2-}" = "scan" ]; then
  shift 2
  seen_root=""
  seen_registry=""
  out_file=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --root) seen_root=$2; shift 2 ;;
      --registry) seen_registry=$2; shift 2 ;;
      --out) out_file=$2; shift 2 ;;
      *) shift ;;
    esac
  done
  [ -n "$out_file" ] || exit 1
  # The binding digest is the SHA-256 of the exact registry bytes the real
  # scan would have read (the path is relative to the feature root cwd).
  reg_sha=$(sha256sum -- "$seen_registry" | cut -d' ' -f1)
  printf '{"root":"%s","registry_path":"%s","registry_writable":false,"read_only_reason":"precomputed snapshot","report":{"schema_version":1,"scanned_at_ms":1700000000000,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":[],"exclusions":[]},"counts":{"total_seen":2,"in_scope":2,"covered":2,"unassociated_wild":0,"stale_references":0,"explicit_exclusions":0,"multi_feature_files":0,"orphan_features":0,"invalid_relations":0},"unassociated_files":[],"stale_references":[],"excluded_files":[],"bidirectional_index":{"feature_to_files":{"cap-a":["crates/a/src/lib.rs"],"cap-b":["web/b.ts"]},"file_to_features":{"crates/a/src/lib.rs":["cap-a"],"web/b.ts":["cap-b"]}},"consistency":{"orphan_features":[],"dangling_relations":[],"self_links":[],"cycle_errors":[],"duplicate_feature_ids":[],"invalid_paths":[]}},"features":[{"id":"cap-a","title":"A","kind":"capability","parent":null,"summary":"","status_note":null,"file_count":1,"relations":[],"provenance":{}},{"id":"cap-b","title":"B","kind":"capability","parent":null,"summary":"","status_note":null,"file_count":1,"relations":[],"provenance":{}}],"snapshot_head":"%s","registry_sha256":"%s"}\n' \
    "$seen_root" "$seen_registry" "$fake_head" "$reg_sha" > "$out_file"
  exit 0
fi
# `features landings` as the real one answers: FAKE_LANDINGS=shallow refuses
# like a shallow clone, =bad writes a file of the wrong shape.
if [ "${1-}" = "features" ] && [ "${2-}" = "landings" ]; then
  shift 2
  out_file=""
  seen_registry=""
  args=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --out) out_file=$2; shift 2 ;;
      --registry) seen_registry=$2; args="$args --registry $2"; shift 2 ;;
      *) args="$args $1"; shift ;;
    esac
  done
  [ -n "$out_file" ] || exit 1
  case "${FAKE_LANDINGS-}" in
    shallow) echo "features landings: . is a shallow clone" >&2; exit 1 ;;
    bad) printf '{"schema_version":1,"head":"%s","cards":{"cap-a":[{"sha":"%s","at_ms":1,"pr":0}]}}\n' \
      "$fake_head" "$(printf 'b%.0s' {1..40})" > "$out_file" ;;
    *)
      reg_sha=$(sha256sum -- "$seen_registry" | cut -d' ' -f1)
      printf '{"schema_version":1,"head":"%s","registry_sha256":"%s","deliverables":{"cap-a":["crates/a/src/lib.rs"],"cap-b":["web/b.ts"]},"cards":{"cap-a":[{"sha":"%s","at_ms":1700000000000,"pr":304}],"cap-b":[]}}\n' \
        "$fake_head" "$reg_sha" "$(printf 'b%.0s' {1..40})" > "$out_file" ;;
  esac
  printf 'landings in %s:%s\n' "$PWD" "$args" >> "${FAKE_LOG:-/dev/null}"
  exit 0
fi
# `features truth` as the real one answers: FAKE_TRUTH=fail exits non-zero
# like a checkout without a HEAD; =bad writes a payload that fails the
# truth schema/binding gate. The happy payload carries the exact
# /api/features/truth shape plus the same head/registry digest the scan and
# landings fakes bind to.
if [ "${1-}" = "features" ] && [ "${2-}" = "truth" ]; then
  shift 2
  out_file=""
  seen_registry=""
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --root) shift 2 ;;
      --registry) seen_registry=$2; shift 2 ;;
      --out) out_file=$2; shift 2 ;;
      --json) shift ;;
      *) shift ;;
    esac
  done
  [ -n "$out_file" ] || exit 1
  case "${FAKE_TRUTH-}" in
    fail) echo "features truth: not a git checkout with a 40-hex HEAD" >&2; exit 1 ;;
    bad)
      printf '{"schema_version":1,"project":"Fake","today":"2026-12-06","counts":{"by_code":{}},"findings":[],"purity":{"clean":true,"counts":{}},"graph":{"units":0,"files":0,"edges":0},"production_tree":{"excluded_test_edges":0},"snapshot_head":"not-a-commit","registry_sha256":"%s"}\n' \
        "$(sha256sum -- "$seen_registry" | cut -d' ' -f1)" > "$out_file"
      exit 0
      ;;
  esac
  reg_sha=$(sha256sum -- "$seen_registry" | cut -d' ' -f1)
  printf '{"schema_version":1,"project":"Spawn","root":".","registry_path":"docs/feature-map/registry.json","git_head":"%s","today":"2026-12-06","projection":{"internal":0,"external":0,"hierarchy":0,"structural":0},"counts":{"error":0,"warn":0,"info":0,"waived":0,"enforced_violations":0,"by_code":{}},"enforced_violations":[],"findings":[],"purity":{"schema_version":1,"clean":true,"counts":{"error":0,"warn":0,"by_code":{}},"findings":[]},"graph":{"units":2,"files":2,"edges":3,"diagnostics":0},"production_tree":{"edges":3,"excluded_test_edges":20001},"snapshot_head":"%s","registry_sha256":"%s"}\n' \
    "$fake_head" "$fake_head" "$reg_sha" > "$out_file"
  printf 'truth in %s --registry %s\n' "$PWD" "$seen_registry" >> "${FAKE_LOG:-/dev/null}"
  exit 0
fi
[ "${1-}" = --version ] && { echo "v3-spawn"; exit 0; }
exit 0
EOF
chmod 0755 "$cp_bins/spawn"
make_bin "$cp_bins/spawn-node-gateway" v3-gw
make_bin "$cp_bins/spawn-hc" v3-hc
cat > "$cp_repo/docs/feature-map/registry.json" <<'EOF'
{"schema_version":1,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":["tracked-source","docs"],"exclusions":[]},"features":[
{"id":"cap-a","title":"A","kind":"capability","parent":null,"summary":"","files":["crates/a/src/lib.rs"],"relations":[],"provenance":{}},
{"id":"cap-b","title":"B","kind":"capability","parent":null,"summary":"","files":["web/b.ts"],"relations":[],"provenance":{}}
]}
EOF

out_cp="$root/out-control-plane"
export FAKE_LOG="$root/fake-spawn.log"
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo" --out-dir "$out_cp"
check "control-plane: build exits 0" '[ "$rc" = 0 ]'
check "control-plane: SHA256SUMS written and no release.manifest" '[ -f "$out_cp/SHA256SUMS" ] && [ ! -e "$out_cp/release.manifest" ] && [ ! -e "$out_cp/SHA256SUMS.tmp" ]'
check "control-plane: exactly expected artifacts staged" \
  '[ "$(ls -A "$out_cp" | LC_ALL=C sort | tr "\n" " ")" = "SHA256SUMS feature-coverage.json feature-landings.json feature-truth.json registry.json spawn spawn-hc spawn-node-gateway web.tar.gz " ]'
check "control-plane: feature-truth.json is written by spawn features truth over the feature root" \
  'grep -qxF "truth in $(cd "$cp_repo" && pwd -P) --registry docs/feature-map/registry.json" "$FAKE_LOG"'
check "control-plane: feature-truth.json is non-empty, non-executable 0644 and listed in SHA256SUMS" \
  '[ -s "$out_cp/feature-truth.json" ] && [ ! -x "$out_cp/feature-truth.json" ] && [ "$(manifest_sum "$out_cp/SHA256SUMS" feature-truth.json)" = "$(sum "$out_cp/feature-truth.json")" ]'
check "control-plane: feature-truth.json carries the exact truth schema plus the head/registry binding" \
  'jq -e --arg regsha "$(sum "$cp_repo/docs/feature-map/registry.json")" \
     ".schema_version == 1 and .project == \"Spawn\" and (.counts.by_code | type == \"object\")
      and (.purity.clean == true) and (.graph.edges == 3)
      and (.production_tree.excluded_test_edges == 20001)
      and .snapshot_head == \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"
      and .registry_sha256 == \$regsha" \
     "$out_cp/feature-truth.json" >/dev/null'
check "control-plane: truth binds the same head and digest as coverage and landings" \
  'jq -e --arg regsha "$(sum "$cp_repo/docs/feature-map/registry.json")" \
     "(.snapshot_head == \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\") and (.registry_sha256 == \$regsha)" \
     "$out_cp/feature-truth.json" >/dev/null \
   && [ "$(jq -r ".snapshot_head" "$out_cp/feature-coverage.json")" = "$(jq -r ".snapshot_head" "$out_cp/feature-truth.json")" ] \
   && [ "$(jq -r ".head" "$out_cp/feature-landings.json")" = "$(jq -r ".snapshot_head" "$out_cp/feature-truth.json")" ]'
check "control-plane: feature-landings.json is written by spawn features landings over the feature root" \
  'grep -qxF "landings in $(cd "$cp_repo" && pwd -P): --root . --registry docs/feature-map/registry.json" "$FAKE_LOG"'
check "control-plane: feature-landings.json is non-empty, non-executable 0644 and listed in SHA256SUMS" \
  '[ -s "$out_cp/feature-landings.json" ] && [ ! -x "$out_cp/feature-landings.json" ] && [ "$(manifest_sum "$out_cp/SHA256SUMS" feature-landings.json)" = "$(sum "$out_cp/feature-landings.json")" ]'
check "control-plane: JSON artifacts are non-empty and non-executable 0644" \
  '[ -s "$out_cp/feature-coverage.json" ] && [ ! -x "$out_cp/feature-coverage.json" ] && [ -s "$out_cp/registry.json" ] && [ ! -x "$out_cp/registry.json" ]'
check "control-plane: feature-coverage.json uses portable relative root and registry paths" \
  'grep -q "\"root\":\"\\.\"" "$out_cp/feature-coverage.json" && grep -q "\"registry_path\":\"docs/feature-map/registry.json\"" "$out_cp/feature-coverage.json"'
check "control-plane: SHA256SUMS verifies cleanly" '(cd "$out_cp" && sha256sum -c SHA256SUMS >/dev/null 2>&1)'
check "control-plane: coverage binds head a*40 and the exact registry sha" \
  'jq -e --arg regsha "$(sum "$cp_repo/docs/feature-map/registry.json")" \
     ".snapshot_head == \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" and .registry_sha256 == \$regsha" \
     "$out_cp/feature-coverage.json" >/dev/null'
check "control-plane: landings carry the same sha and canonical deliverables" \
  'jq -e --arg regsha "$(sum "$cp_repo/docs/feature-map/registry.json")" \
     ".head == \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" and .registry_sha256 == \$regsha
      and .deliverables == {\"cap-a\":[\"crates/a/src/lib.rs\"],\"cap-b\":[\"web/b.ts\"]}
      and (.deliverables | keys) == (.cards | keys)" \
     "$out_cp/feature-landings.json" >/dev/null'
check "control-plane: the three artifacts share the card id sets" \
  '[ "$(jq -r ".features[].id" "$out_cp/feature-coverage.json" | LC_ALL=C sort)" = "$(jq -r ".features[].id" "$out_cp/registry.json" | LC_ALL=C sort)" ] && [ "$(jq -r ".features[].id" "$out_cp/registry.json" | LC_ALL=C sort)" = "$(jq -r ".cards | keys[]" "$out_cp/feature-landings.json" | LC_ALL=C sort)" ] && [ "$(jq -r ".cards | keys[]" "$out_cp/feature-landings.json" | LC_ALL=C sort)" = "$(jq -r ".deliverables | keys[]" "$out_cp/feature-landings.json" | LC_ALL=C sort)" ]'

# The landings are main's history: a shallow clone, or a file of another shape, is no release.
FAKE_LANDINGS=shallow refused "control-plane landings from a shallow clone" 1 \
  --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo"
check "refuse: a failed landings run names the full clone it needs" 'grep -q "must be a full git clone" <<<"$out"'
FAKE_LANDINGS=bad refused "control-plane landings of the wrong shape" 1 \
  --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo"
check "refuse: the wrong shape is named" 'grep -q "feature-landings.json failed schema validation" <<<"$out"'

# feature-truth.json is generated from the same root/HEAD/registry: a failing
# truth command or a malformed payload stops the build before SHA256SUMS.
FAKE_TRUTH=fail refused "control-plane truth generation failure" 1 \
  --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo"
check "refuse: a failed truth run names the git-HEAD requirement" 'grep -q "failed to generate feature-truth.json via" <<<"$out"'
FAKE_TRUTH=bad refused "control-plane truth of the wrong shape" 1 \
  --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-root "$cp_repo"
check "refuse: the wrong truth shape is named" 'grep -q "feature-truth.json failed schema validation" <<<"$out"'
# --feature-truth only belongs to the prebuilt --feature-coverage path.
refused "control-plane --feature-truth without --feature-coverage" 2 \
  --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
  --feature-truth "$root/pre-truth-does-not-exist.json"

# Live scan with external --feature-registry normalizes portable paths and leaks zero host paths.
cp "$cp_repo/docs/feature-map/registry.json" "$root/ext-registry.json"
out_cp_ext="$root/out-control-plane-ext-reg"
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
  --feature-root "$cp_repo" --feature-registry "$root/ext-registry.json" --out-dir "$out_cp_ext"
check "control-plane external registry: build exits 0" '[ "$rc" = 0 ]'
check "control-plane external registry: normalized to portable root/registry_path with zero host paths" \
  'grep -q "\"root\":\"\\.\"" "$out_cp_ext/feature-coverage.json" && grep -q "\"registry_path\":\"docs/feature-map/registry.json\"" "$out_cp_ext/feature-coverage.json" && ! grep -qF "$root" "$out_cp_ext/feature-coverage.json"'
check "control-plane external registry: SHA256SUMS verifies cleanly" '(cd "$out_cp_ext" && sha256sum -c SHA256SUMS >/dev/null 2>&1)'
check "control-plane external registry: landings read the same registry" \
  'grep -qxF "landings in $(cd "$cp_repo" && pwd -P): --root . --registry $(cd "$root" && pwd -P)/ext-registry.json" "$FAKE_LOG"'

# Prebuilt coverage snapshot cross-compile path without running $bin_dir/spawn.
out_cp_pre="$root/out-control-plane-prebuilt"
printf '#!/bin/sh\necho "should not execute target binary" >&2; exit 99\n' > "$cp_bins/spawn-cross"
# A matching realistic prebuilt triple: the same cap-a/cap-b registry the
# section-8 fake builds from, one head (a*40) and the registry's real
# SHA-256 in both JSON artifacts, with canonical deliverables.
pre_head=$(printf 'a%.0s' {1..40})
pre_reg_sha=$(sum "$cp_repo/docs/feature-map/registry.json")
cat > "$root/pre-cov.json" <<EOF
{"root":".","registry_path":"docs/feature-map/registry.json","registry_writable":false,"read_only_reason":"precomputed","report":{"schema_version":1,"scanned_at_ms":1700000000000,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":[],"exclusions":[]},"counts":{"total_seen":2,"in_scope":2,"covered":2,"unassociated_wild":0,"stale_references":0,"explicit_exclusions":0,"multi_feature_files":0,"orphan_features":0,"invalid_relations":0},"unassociated_files":[],"stale_references":[],"excluded_files":[],"bidirectional_index":{"feature_to_files":{"cap-a":["crates/a/src/lib.rs"],"cap-b":["web/b.ts"]},"file_to_features":{"crates/a/src/lib.rs":["cap-a"],"web/b.ts":["cap-b"]}},"consistency":{"orphan_features":[],"dangling_relations":[],"self_links":[],"cycle_errors":[],"duplicate_feature_ids":[],"invalid_paths":[]}},"features":[{"id":"cap-a","title":"A","kind":"capability","parent":null,"summary":"","status_note":null,"file_count":1,"relations":[],"provenance":{}},{"id":"cap-b","title":"B","kind":"capability","parent":null,"summary":"","status_note":null,"file_count":1,"relations":[],"provenance":{}}],"snapshot_head":"$pre_head","registry_sha256":"$pre_reg_sha"}
EOF
printf '{"schema_version":1,"head":"%s","registry_sha256":"%s","deliverables":{"cap-a":["crates/a/src/lib.rs"],"cap-b":["web/b.ts"]},"cards":{"cap-a":[{"sha":"%s","at_ms":1700000000000,"pr":304},{"sha":"%s","at_ms":1690000000000,"pr":null}],"cap-b":[]}}\n' \
  "$pre_head" "$pre_reg_sha" "$(printf 'b%.0s' {1..40})" "$(printf 'e%.0s' {1..64})" > "$root/pre-landings.json"
pre_landings=(--feature-landings "$root/pre-landings.json")
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
  --feature-coverage "$root/pre-cov.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" \
  "${pre_landings[@]}" --out-dir "$out_cp_pre"
check "control-plane prebuilt: valid portable snapshot exits 0" '[ "$rc" = 0 ] && cmp -s "$out_cp_pre/feature-coverage.json" "$root/pre-cov.json"'
check "control-plane prebuilt: the prebuilt landings are staged as they are and listed" \
  'cmp -s "$out_cp_pre/feature-landings.json" "$root/pre-landings.json" && (cd "$out_cp_pre" && sha256sum -c SHA256SUMS >/dev/null 2>&1) && grep -q "  feature-landings.json$" "$out_cp_pre/SHA256SUMS"'
refused "control-plane prebuilt coverage without its landings" 2 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
  --feature-coverage "$root/pre-cov.json" --feature-registry "$cp_repo/docs/feature-map/registry.json"
refused "control-plane --feature-landings beside a --feature-root build" 2 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
  --feature-root "$cp_repo" "${pre_landings[@]}"
refused "--feature-landings in node mode" 2 --spawn-sha "$spawn_sha" --node-sha "$node_sha" --bin-dir "$bins" "${pre_landings[@]}"
: > "$root/empty-landings.json"
refused "control-plane prebuilt empty landings" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
  --feature-coverage "$root/pre-cov.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" \
  --feature-landings "$root/empty-landings.json"
for bad_landings in \
  '.cards["cap-a"][0].extra = 1' \
  '.cards["cap-a"][0].pr = 0' \
  '.cards["cap-a"][0].sha |= ascii_upcase' \
  '.cards["cap-a"][1] |= del(.pr)' \
  '.head = "abc1234"' \
  '.schema_version = 2' \
  '.cards["cap-b"] = {}'; do
  jq -c "$bad_landings" "$root/pre-landings.json" > "$root/bad-landings.json"
  refused "control-plane prebuilt landings with $bad_landings" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
    --feature-coverage "$root/pre-cov.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" \
    --feature-landings "$root/bad-landings.json"
done

# Blocker 5 regressions: prebuilt inputs with host absolute paths or incomplete schema MUST fail closed.
printf '{"root":"/pre","registry_path":"/pre/registry.json","registry_writable":false,"read_only_reason":"precomputed","report":{"schema_version":1,"scanned_at_ms":1700000000000,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":[],"exclusions":[]},"counts":{"total_seen":0,"in_scope":0,"covered":0,"unassociated_wild":0,"stale_references":0,"explicit_exclusions":0,"multi_feature_files":0,"orphan_features":0,"invalid_relations":0},"unassociated_files":[],"stale_references":[],"excluded_files":[],"bidirectional_index":{"feature_to_files":{},"file_to_features":{}},"consistency":{"orphan_features":[],"dangling_relations":[],"self_links":[],"cycle_errors":[],"duplicate_feature_ids":[],"invalid_paths":[]}},"features":[]}\n' > "$root/pre-cov-abs.json"
refused "control-plane prebuilt absolute paths" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/pre-cov-abs.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" "${pre_landings[@]}"
printf '{"root":".","registry_path":"docs/feature-map/registry.json","registry_writable":false,"read_only_reason":"precomputed","report":{"schema_version":1},"features":[]}\n' > "$root/pre-cov-incomplete.json"
refused "control-plane prebuilt incomplete report schema" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/pre-cov-incomplete.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" "${pre_landings[@]}"
sed 's/"registry_writable":false/"registry_writable":true/' "$root/pre-cov.json" > "$root/pre-cov-writable.json"
refused "control-plane prebuilt writable flag" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/pre-cov-writable.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" "${pre_landings[@]}"
sed 's/"schema_version":1/"schema_version":2/' "$root/pre-cov.json" > "$root/pre-cov-badver.json"
refused "control-plane prebuilt wrong schema_version" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/pre-cov-badver.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" "${pre_landings[@]}"

# Control-plane error paths fail closed.
refused "control-plane missing feature-root/coverage" 2 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web"
refused "control-plane coverage without registry" 2 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/pre-cov.json"
mkdir -p "$root/cp-no-gw"
cp "$cp_bins/spawn" "$root/cp-no-gw/spawn"
chmod 0755 "$root/cp-no-gw/spawn"
refused "control-plane missing spawn-node-gateway" 1 --mode control-plane --bin-dir "$root/cp-no-gw" --web-dir "$web" --feature-root "$cp_repo"
: > "$root/empty-cov.json"
refused "control-plane empty coverage file" 1 --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" --feature-coverage "$root/empty-cov.json" --feature-registry "$cp_repo/docs/feature-map/registry.json" "${pre_landings[@]}"

# 9. R2 cross-artifact binding negatives: every tampered triple is refused
# with rc=1, no SHA256SUMS/final JSON published, and the specific reason is
# in the captured output. Each case gets its own --out-dir.
bind_neg() { # <label> <coverage.json> <landings.json> <grep needle>
  local label=$1 cov=$2 land=$3 needle=$4
  local dir="$root/bind-neg-$(printf '%s' "$label" | tr -c 'A-Za-z0-9' '_')-$pass-$fail"
  run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
    --feature-coverage "$cov" --feature-registry "$cp_repo/docs/feature-map/registry.json" \
    --feature-landings "$land" --out-dir "$dir"
  check "binding negative: $label (rc=1, nothing published, reason named)" \
    '[ "$rc" = 1 ] && [ ! -e "'"$dir"'/SHA256SUMS" ] && [ ! -e "'"$dir"'/feature-coverage.json" ] && [ ! -e "'"$dir"'/feature-landings.json" ] && grep -qF "'"$needle"'" <<<"$out"'
}
jq -c '.snapshot_head = ("f" * 40)' "$root/pre-cov.json" > "$root/bind-cov-head.json"
bind_neg "coverage head differs" "$root/bind-cov-head.json" "$root/pre-landings.json" "snapshot_head"
jq -c '.registry_sha256 = ("1" * 64)' "$root/pre-cov.json" > "$root/bind-cov-sha.json"
bind_neg "coverage registry sha mismatch" "$root/bind-cov-sha.json" "$root/pre-landings.json" "registry_sha256"
jq -c '.registry_sha256 = ("0" * 64)' "$root/pre-landings.json" > "$root/bind-land-sha.json"
bind_neg "landings registry sha mismatch" "$root/pre-cov.json" "$root/bind-land-sha.json" "registry_sha256"
jq -c '.features = []' "$root/pre-cov.json" > "$root/bind-cov-nocards.json"
bind_neg "zero-feature coverage vs two-card landings" "$root/bind-cov-nocards.json" "$root/pre-landings.json" "card id sets"
jq -c '.deliverables["cap-a"] = ["crates/tampered.rs"]' "$root/pre-landings.json" > "$root/bind-land-deliv.json"
bind_neg "tampered deliverables set" "$root/pre-cov.json" "$root/bind-land-deliv.json" "deliverables do not match"
jq -c '.deliverables["cap-a"] = ["z.rs", "a.rs"]' "$root/pre-landings.json" > "$root/bind-land-unsorted.json"
bind_neg "unsorted deliverables refused by schema" "$root/pre-cov.json" "$root/bind-land-unsorted.json" "feature-landings.json failed schema validation"
jq -c '.deliverables["cap-a"] = ["/etc/passwd"]' "$root/pre-landings.json" > "$root/bind-land-abs.json"
bind_neg "absolute deliverable path refused by schema" "$root/pre-cov.json" "$root/bind-land-abs.json" "feature-landings.json failed schema validation"
jq -c '.deliverables["cap-a"] = ["../escape.rs"]' "$root/pre-landings.json" > "$root/bind-land-dotdot.json"
bind_neg "parent-segment deliverable path refused by schema" "$root/pre-cov.json" "$root/bind-land-dotdot.json" "feature-landings.json failed schema validation"

# 9b. feature-truth.json rides the same binding chain: a matching prebuilt
# truth artifact is staged 0644 and checksummed; a head/digest mismatch or a
# malformed/empty payload fails closed before SHA256SUMS is published.
cat > "$root/pre-truth.json" <<EOF
{"schema_version":1,"project":"Spawn","today":"2026-12-06","projection":{"internal":0,"external":0,"hierarchy":0,"structural":0},"counts":{"error":0,"warn":0,"info":0,"waived":0,"enforced_violations":0,"by_code":{}},"enforced_violations":[],"findings":[],"purity":{"schema_version":1,"clean":true,"counts":{"error":0,"warn":0,"by_code":{}},"findings":[]},"graph":{"units":2,"files":2,"edges":3,"diagnostics":0},"production_tree":{"edges":3,"excluded_test_edges":20001},"snapshot_head":"$pre_head","registry_sha256":"$pre_reg_sha"}
EOF
out_truth_pre="$root/out-control-plane-prebuilt-truth"
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
  --feature-coverage "$root/pre-cov.json" --feature-landings "$root/pre-landings.json" \
  --feature-truth "$root/pre-truth.json" \
  --feature-registry "$cp_repo/docs/feature-map/registry.json" --out-dir "$out_truth_pre"
check "control-plane prebuilt truth: matching feature-truth.json builds (rc=0)" '[ "$rc" = 0 ]'
check "control-plane prebuilt truth: staged bytes are the prebuilt truth, 0644 and in SHA256SUMS" \
  'cmp -s "$out_truth_pre/feature-truth.json" "$root/pre-truth.json" && [ ! -x "$out_truth_pre/feature-truth.json" ] && grep -q "  feature-truth.json$" "$out_truth_pre/SHA256SUMS" && (cd "$out_truth_pre" && sha256sum -c SHA256SUMS >/dev/null 2>&1)'
check "control-plane prebuilt truth: the truth head/digest match the coverage and landings bindings" \
  '[ "$(jq -r .snapshot_head "$out_truth_pre/feature-truth.json")" = "$pre_head" ] && [ "$(jq -r .registry_sha256 "$out_truth_pre/feature-truth.json")" = "$pre_reg_sha" ] && [ "$(jq -r .snapshot_head "$out_truth_pre/feature-coverage.json")" = "$pre_head" ] && [ "$(jq -r .head "$out_truth_pre/feature-landings.json")" = "$pre_head" ]'

truth_neg() { # <label> <truth.json> <needle>
  local label=$1 truth=$2 needle=$3
  local dir="$root/truth-neg-$(printf '%s' "$label" | tr -c 'A-Za-z0-9' '_')-$pass-$fail"
  run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
    --feature-coverage "$root/pre-cov.json" --feature-landings "$root/pre-landings.json" \
    --feature-truth "$truth" \
    --feature-registry "$cp_repo/docs/feature-map/registry.json" --out-dir "$dir"
  check "truth binding negative: $label (rc=1, nothing published, reason named)" \
    '[ "$rc" = 1 ] && [ ! -e "'"$dir"'/SHA256SUMS" ] && [ ! -e "'"$dir"'/feature-truth.json" ] && grep -qF "'"$needle"'" <<<"$out"'
}
jq -c '.snapshot_head = ("f" * 40)' "$root/pre-truth.json" > "$root/truth-head.json"
truth_neg "truth head differs" "$root/truth-head.json" "feature-truth.json snapshot_head"
jq -c '.registry_sha256 = ("1" * 64)' "$root/pre-truth.json" > "$root/truth-sha.json"
truth_neg "truth registry sha mismatch" "$root/truth-sha.json" "feature-truth.json registry_sha256"
jq -c '.snapshot_head = "bad"' "$root/pre-truth.json" > "$root/truth-badhead.json"
truth_neg "truth malformed head refused by schema" "$root/truth-badhead.json" "feature-truth.json failed schema validation"
jq -c 'del(.production_tree.excluded_test_edges)' "$root/pre-truth.json" > "$root/truth-no-tree.json"
truth_neg "truth missing production_tree edge count refused by schema" "$root/truth-no-tree.json" "feature-truth.json failed schema validation"
: > "$root/empty-truth.json"
truth_neg "empty prebuilt truth" "$root/empty-truth.json" "feature truth missing or empty"

# 10. R4 strict canonical path parity (Fix A/B): the Rust reader
# (feature_landings.rs::is_canonical_relative_path, the runtime binding in
# serve/feature_map/main_landings.rs and spawn-core's normalize_repo_path),
# the packager jq in fleet-build-manifest.sh and this harness enforce ONE
# grammar with NO leading-"./" stripping anywhere:
#   * every registry files entry is checked exactly as written — "./x" is a
#     "." segment and is rejected by the registry/consistency gates;
#   * the doc classifier is the exact jq twin of Rust Path::extension: a
#     docs/ prefix or a FINAL segment anchored at ^.+\.(md|txt)$ — ".md"
#     and "dir/.md" are NOT docs (the leading dot is part of the name)
#     while "..md" and "README.md" are;
#   * "files": null, control characters, duplicate feature ids and a
#     non-empty report.consistency.invalid_paths all fail closed.
parity_dir="$root/parity-r4"
mkdir -p "$parity_dir"
parity_head=$(printf 'a%.0s' {1..40})
parity_commit_b=$(printf 'b%.0s' {1..40})
parity_commit_c=$(printf 'c%.0s' {1..40})
cat > "$parity_dir/registry.json" <<'EOF'
{"schema_version":1,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":["tracked-source","docs"],"exclusions":[]},"features":[
{"id":"cap-mixed","title":"Mixed docs and code","kind":"capability","parent":null,"summary":"","files":["docs/config.json","src/lib.rs"],"relations":[],"provenance":{}},
{"id":"cap-dot","title":"Plain code","kind":"capability","parent":null,"summary":"","files":["src/lib.rs"],"relations":[],"provenance":{}},
{"id":"cap-docs","title":"Docs only","kind":"capability","parent":null,"summary":"","files":["docs/notes.txt"],"relations":[],"provenance":{}}
]}
EOF
parity_reg_sha=$(sum "$parity_dir/registry.json")
cat > "$parity_dir/coverage.json" <<EOF
{"root":".","registry_path":"docs/feature-map/registry.json","registry_writable":false,"read_only_reason":"precomputed","report":{"schema_version":1,"scanned_at_ms":1700000000000,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":[],"exclusions":[]},"counts":{"total_seen":3,"in_scope":3,"covered":3,"unassociated_wild":0,"stale_references":0,"explicit_exclusions":0,"multi_feature_files":0,"orphan_features":0,"invalid_relations":0},"unassociated_files":[],"stale_references":[],"excluded_files":[],"bidirectional_index":{"feature_to_files":{"cap-mixed":["src/lib.rs"],"cap-dot":["src/lib.rs"],"cap-docs":["docs/notes.txt"]},"file_to_features":{"src/lib.rs":["cap-mixed","cap-dot"],"docs/notes.txt":["cap-docs"]}},"consistency":{"orphan_features":[],"dangling_relations":[],"self_links":[],"cycle_errors":[],"duplicate_feature_ids":[],"invalid_paths":[]}},"features":[{"id":"cap-mixed","title":"Mixed","kind":"capability","parent":null,"summary":"","status_note":null,"file_count":2,"relations":[],"provenance":{}},{"id":"cap-dot","title":"Dot","kind":"capability","parent":null,"summary":"","status_note":null,"file_count":1,"relations":[],"provenance":{}},{"id":"cap-docs","title":"Docs","kind":"capability","parent":null,"summary":"","status_note":null,"file_count":1,"relations":[],"provenance":{}}],"snapshot_head":"$parity_head","registry_sha256":"$parity_reg_sha"}
EOF
cat > "$parity_dir/landings.json" <<EOF
{"schema_version":1,"head":"$parity_head","registry_sha256":"$parity_reg_sha","deliverables":{"cap-mixed":["src/lib.rs"],"cap-dot":["src/lib.rs"],"cap-docs":["docs/notes.txt"]},"cards":{"cap-mixed":[{"sha":"$parity_commit_b","at_ms":1700000000000,"pr":402}],"cap-dot":[{"sha":"$parity_commit_c","at_ms":1690000000000,"pr":null}],"cap-docs":[]}}
EOF

# The exact is_doc arrows the consistency gate embeds, pinned against the
# Rust Path::extension semantics (the matching Rust arrows live in
# feature_landings.rs unit tests).
parity_doc_arrows=$(jq -c '
  def is_doc: startswith("docs/") or ((split("/") | last) | test("^.+\\.(md|txt)$"));
  [ (".md" | is_doc), ("dir/.md" | is_doc), ("..md" | is_doc), ("README.md" | is_doc),
    ("docs/notes.txt" | is_doc), ("docs/config.json" | is_doc), ("src/lib.rs" | is_doc) ]' -n)
check "R4 jq parity: is_doc arrows [.md, dir/.md, ..md, README.md, docs/notes.txt, docs/config.json, src/lib.rs]" \
  '[ "$parity_doc_arrows" = "[false,false,true,true,true,true,false]" ]'

# The full expected-deliverables expression from validate_feature_artifacts_consistent
# on the dotfile edge cases: a hidden ".md" is a CODE path (not a doc), while
# "..md" has extension "md" and is a doc, so code-wins drops it.
parity_arrow_dotfile_mix=$(printf '%s' '{"features":[{"id":"cap-x","files":[".md","src/lib.rs"]}]}' | jq -c '
  def is_doc: startswith("docs/") or ((split("/") | last) | test("^.+\\.(md|txt)$"));
  .features | map({key: .id, value: (
      (if has("files") then .files else [] end) as $all
      | ([$all[] | select(length > 0)]) as $paths
      | ([$paths[] | select(is_doc | not)]) as $code
      | (if ($code | length) > 0 then $code else $paths end)
      | unique | sort)}) | from_entries | .["cap-x"]')
check "R4 jq parity: [.md, src/lib.rs] code-wins keeps the hidden dotfile as code" \
  '[ "$parity_arrow_dotfile_mix" = "[\".md\",\"src/lib.rs\"]" ]'
parity_arrow_dotdot_mix=$(printf '%s' '{"features":[{"id":"cap-x","files":["..md","src/lib.rs"]}]}' | jq -c '
  def is_doc: startswith("docs/") or ((split("/") | last) | test("^.+\\.(md|txt)$"));
  .features | map({key: .id, value: (
      (if has("files") then .files else [] end) as $all
      | ([$all[] | select(length > 0)]) as $paths
      | ([$paths[] | select(is_doc | not)]) as $code
      | (if ($code | length) > 0 then $code else $paths end)
      | unique | sort)}) | from_entries | .["cap-x"]')
check "R4 jq parity: [..md, src/lib.rs] classifies ..md as a doc and keeps only code" \
  '[ "$parity_arrow_dotdot_mix" = "[\"src/lib.rs\"]" ]'

# The strict grammar predicate itself, identical text to all four validators.
parity_strict_arrows=$(jq -c '
  def is_clean_rel_path:
    type == "string" and length > 0
    and (test("[[:cntrl:]]") | not)
    and (startswith("/") | not)
    and (contains("\\") | not)
    and (test("^[A-Za-z]:") | not)
    and (split("/") | all(. != "" and . != "." and . != ".."));
  [ ("./src/lib.rs" | is_clean_rel_path), ("./docs/config.json" | is_clean_rel_path),
    ("src/lib.rs" | is_clean_rel_path), ("src/lib.rs/" | is_clean_rel_path),
    ("src//lib.rs" | is_clean_rel_path), ("src/./lib.rs" | is_clean_rel_path),
    ("src/../lib.rs" | is_clean_rel_path), ("/src/lib.rs" | is_clean_rel_path),
    ("src\\lib.rs" | is_clean_rel_path), ("C:/src/lib.rs" | is_clean_rel_path),
    ("src/a\u0001b.rs" | is_clean_rel_path), (".md" | is_clean_rel_path) ]' -n)
check "R4 strict grammar arrows: ./ and every non-canonical shape rejected; clean paths accepted" \
  '[ "$parity_strict_arrows" = "[false,false,true,false,false,false,false,false,false,false,false,true]" ]'

# The registry files-shape clause (omitted vs files:null distinction) used by
# both validate_feature_registry_json and the consistency pre-gate.
parity_files_shape_arrows=$(jq -c '
  def is_clean_rel_path:
    type == "string" and length > 0
    and (test("[[:cntrl:]]") | not)
    and (startswith("/") | not)
    and (contains("\\") | not)
    and (test("^[A-Za-z]:") | not)
    and (split("/") | all(. != "" and . != "." and . != ".."));
  def files_pred:
    [.features[] | ((has("files") | not)
       or (.files | type == "array" and all(.[]; is_clean_rel_path)))] | all;
  [ ({"features":[{"id":"x","files":null}]} | files_pred),
    ({"features":[{"id":"x"}]} | files_pred),
    ({"features":[{"id":"x","files":["src/lib.rs","docs/a.txt"]}]} | files_pred),
    ({"features":[{"id":"x","files":["./src/lib.rs"]}]} | files_pred) ]' -n)
check "R4 files-shape arrows: files:null rejected, omitted accepted, clean array accepted, ./ array rejected" \
  '[ "$parity_files_shape_arrows" = "[false,true,true,false]" ]'

# The full prebuilt packaging path accepts the STRICT registry and its
# canonical matching landings (rc=0), stages the exact registry bytes and
# the code-wins deliverable map, and verifies SHA256SUMS.
out_parity="$root/out-parity-r4"
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
  --feature-coverage "$parity_dir/coverage.json" --feature-registry "$parity_dir/registry.json" \
  --feature-landings "$parity_dir/landings.json" --out-dir "$out_parity"
check "R4 parity packaging: strict canonical triple builds (rc=0)" '[ "$rc" = 0 ]'
check "R4 parity packaging: staged registry.json is the strict canonical bytes" \
  'cmp -s "$out_parity/registry.json" "$parity_dir/registry.json"'
if jq -e '.deliverables == {"cap-mixed":["src/lib.rs"],"cap-dot":["src/lib.rs"],"cap-docs":["docs/notes.txt"]}' \
     "$out_parity/feature-landings.json" >/dev/null 2>&1; then
  parity_deliv_ok=1
else
  parity_deliv_ok=0
fi
check "R4 parity packaging: staged deliverables equal the canonical jq/Rust set" \
  '[ "$parity_deliv_ok" = 1 ]'
check "R4 parity packaging: SHA256SUMS verifies cleanly" \
  '(cd "$out_parity" && sha256sum -c SHA256SUMS >/dev/null 2>&1)'

# pbind_neg is bind_neg with a caller-chosen registry (the parity triple has
# its own card ids); every case must die rc=1 before any final JSON/SHA256SUMS
# is published and name the gate that refused it.
pbind_neg() { # <label> <coverage.json> <landings.json> <registry.json> <needle>
  local label=$1 cov=$2 land=$3 reg=$4 needle=$5
  local dir="$root/parity-neg-$(printf '%s' "$label" | tr -c 'A-Za-z0-9' '_')-$pass-$fail"
  run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
    --feature-coverage "$cov" --feature-registry "$reg" \
    --feature-landings "$land" --out-dir "$dir"
  check "R4 binding negative: $label (rc=1, nothing published, reason named)" \
    '[ "$rc" = 1 ] && [ ! -e "'"$dir"'/SHA256SUMS" ] && [ ! -e "'"$dir"'/feature-coverage.json" ] && [ ! -e "'"$dir"'/feature-landings.json" ] && grep -qF "'"$needle"'" <<<"$out"'
}

# A stale landings list that kept the normalized docs path beside the code
# passes the shape schema but fails the cross-artifact canonical equality:
# the packager's code-wins rule must drop docs/config.json exactly as Rust does.
jq -c '.deliverables["cap-mixed"] = ["docs/config.json","src/lib.rs"]' \
  "$parity_dir/landings.json" > "$parity_dir/landings-stale.json"
pbind_neg "stale docs+code deliverables apply code-wins canonicalization" \
  "$parity_dir/coverage.json" "$parity_dir/landings-stale.json" "$parity_dir/registry.json" \
  "deliverables do not match"

# Finding (iii), registry declaration side: the two exact rejected shapes
# die in the registry schema gate (canonicalization does not repair them).
jq -c '.features[0].files = ["src/lib.rs/"]' \
  "$parity_dir/registry.json" > "$parity_dir/registry-trail.json"
pbind_neg "registry trailing-slash path rejected by the strict segment rule" \
  "$parity_dir/coverage.json" "$parity_dir/landings.json" "$parity_dir/registry-trail.json" \
  "staged registry.json failed schema validation"
jq -c '.features[0].files = ["src//lib.rs"]' \
  "$parity_dir/registry.json" > "$parity_dir/registry-double.json"
pbind_neg "registry repeated-slash path rejected by the strict segment rule" \
  "$parity_dir/coverage.json" "$parity_dir/landings.json" "$parity_dir/registry-double.json" \
  "staged registry.json failed schema validation"

# Finding (iii), stored landings side: the same shapes die in the landings
# schema gate, the jq twin of Rust feature_landings::read's validator.
jq -c '.deliverables["cap-mixed"] = ["src/lib.rs/"]' \
  "$parity_dir/landings.json" > "$parity_dir/landings-trail.json"
pbind_neg "landings trailing-slash path rejected by the strict segment rule" \
  "$parity_dir/coverage.json" "$parity_dir/landings-trail.json" "$parity_dir/registry.json" \
  "feature-landings.json failed schema validation"
jq -c '.deliverables["cap-mixed"] = ["src//lib.rs"]' \
  "$parity_dir/landings.json" > "$parity_dir/landings-double.json"
pbind_neg "landings repeated-slash path rejected by the strict segment rule" \
  "$parity_dir/coverage.json" "$parity_dir/landings-double.json" "$parity_dir/registry.json" \
  "feature-landings.json failed schema validation"

# R4 Fix A/B new negatives: the old permissive "./"-declaring registry is
# refused outright (no strip in the packager, the Rust reader or the runtime
# binding), and the null/control/duplicate/invalid-list shapes fail closed.
cat > "$parity_dir/registry-dotslash.json" <<'EOF'
{"schema_version":1,"initiative_id":"spawn","boundary":{"project_name":"Spawn","description":"d","included_categories":["tracked-source","docs"],"exclusions":[]},"features":[
{"id":"cap-mixed","title":"Mixed dot-docs and code","kind":"capability","parent":null,"summary":"","files":["./docs/config.json","src/lib.rs"],"relations":[],"provenance":{}},
{"id":"cap-dot","title":"Dot-prefixed code","kind":"capability","parent":null,"summary":"","files":["./src/lib.rs"],"relations":[],"provenance":{}},
{"id":"cap-docs","title":"Dot-prefixed docs only","kind":"capability","parent":null,"summary":"","files":["./docs/notes.txt"],"relations":[],"provenance":{}}
]}
EOF
pbind_neg "registry leading ./ declarations rejected with no stripping" \
  "$parity_dir/coverage.json" "$parity_dir/landings.json" "$parity_dir/registry-dotslash.json" \
  "staged registry.json failed schema validation"
jq -c '.features[0].files = null' \
  "$parity_dir/registry.json" > "$parity_dir/registry-nullfiles.json"
pbind_neg "registry files:null rejected instead of coerced to empty" \
  "$parity_dir/coverage.json" "$parity_dir/landings.json" "$parity_dir/registry-nullfiles.json" \
  "staged registry.json failed schema validation"
jq -c '.features[0].files = ["src/a\u0001b.rs"]' \
  "$parity_dir/registry.json" > "$parity_dir/registry-ctrl.json"
pbind_neg "registry control-character path rejected" \
  "$parity_dir/coverage.json" "$parity_dir/landings.json" "$parity_dir/registry-ctrl.json" \
  "staged registry.json failed schema validation"
jq -c '.features += [.features[0]]' \
  "$parity_dir/registry.json" > "$parity_dir/registry-dupid.json"
pbind_neg "duplicate registry feature ids rejected" \
  "$parity_dir/coverage.json" "$parity_dir/landings.json" "$parity_dir/registry-dupid.json" \
  "staged registry.json failed schema validation"
jq -c '.features += [.features[0]]' \
  "$parity_dir/coverage.json" > "$parity_dir/coverage-dupid.json"
pbind_neg "duplicate coverage feature ids rejected" \
  "$parity_dir/coverage-dupid.json" "$parity_dir/landings.json" "$parity_dir/registry.json" \
  "staged feature-coverage.json failed schema"
jq -c '.report.consistency.invalid_paths = ["docs/bad//x.json"]' \
  "$parity_dir/coverage.json" > "$parity_dir/coverage-invalidpaths.json"
pbind_neg "non-empty report.consistency.invalid_paths rejected" \
  "$parity_dir/coverage-invalidpaths.json" "$parity_dir/landings.json" "$parity_dir/registry.json" \
  "staged feature-coverage.json failed schema"

# R5 P1: collapsed excluded directory sentinels (".git/", "target/") carry a
# single trailing "/" and must pass excluded_files validation alongside plain
# excluded files, while malformed excluded paths and trailing-"/" paths in
# unassociated_files remain rejected.
jq -c '.report.excluded_files = [
    {"path":".git/","rule_id":"excl-git","category":"vcs","reason":"git metadata"},
    {"path":"target/","rule_id":"excl-target","category":"build-output","reason":"cargo target"},
    {"path":"foo/bar.tmp","rule_id":"excl-tmp","category":"scratch","reason":"temp file"}
  ] | .report.counts.total_seen = 6 | .report.counts.explicit_exclusions = 3' \
  "$parity_dir/coverage.json" > "$parity_dir/coverage-excluded-dirs.json"
out_excluded_ok="$root/out-excluded-dirs-r5"
run_build --mode control-plane --bin-dir "$cp_bins" --web-dir "$web" \
  --feature-coverage "$parity_dir/coverage-excluded-dirs.json" --feature-registry "$parity_dir/registry.json" \
  --feature-landings "$parity_dir/landings.json" --out-dir "$out_excluded_ok"
check "R5: excluded_files accepts .git/, target/ and regular excluded files (rc=0)" '[ "$rc" = 0 ]'
check "R5: excluded_files build publishes valid SHA256SUMS" \
  '(cd "$out_excluded_ok" && [ -f SHA256SUMS ] && sha256sum -c SHA256SUMS >/dev/null 2>&1)'

for bad_excl in "/" ".git//" "./.git/" "../target/"; do
  jq -c --arg p "$bad_excl" '.report.excluded_files = [
      {"path":$p,"rule_id":"excl-bad","category":"vcs","reason":"bad sentinel"}
    ] | .report.counts.total_seen = 4 | .report.counts.explicit_exclusions = 1' \
    "$parity_dir/coverage.json" > "$parity_dir/coverage-bad-excl.json"
  pbind_neg "malformed excluded_files path $bad_excl rejected" \
    "$parity_dir/coverage-bad-excl.json" "$parity_dir/landings.json" "$parity_dir/registry.json" \
    "staged feature-coverage.json failed schema"
done

jq -c '.report.unassociated_files = [
    {"path":"dir/","tracked":true,"size_bytes":0,"reason":"bad dir","evidence":[],"suggested_features":[]}
  ]' \
  "$parity_dir/coverage.json" > "$parity_dir/coverage-unassoc-dir.json"
pbind_neg "unassociated_files trailing-slash path dir/ remains rejected" \
  "$parity_dir/coverage-unassoc-dir.json" "$parity_dir/landings.json" "$parity_dir/registry.json" \
  "staged feature-coverage.json failed schema"

# The committed release registry in this checkout must itself pass the R4
# strict grammar and unique-id gate (the same predicate the packager runs).
real_registry="$here/../docs/feature-map/registry.json"
real_registry_ok=0
if [ -f "$real_registry" ] && jq -e '
  def is_clean_rel_path:
    type == "string" and length > 0
    and (test("[[:cntrl:]]") | not)
    and (startswith("/") | not)
    and (contains("\\") | not)
    and (test("^[A-Za-z]:") | not)
    and (split("/") | all(. != "" and . != "." and . != ".."));
  (.features | type == "array")
  and (([.features[].id] | length) == ([.features[].id] | unique | length))
  and (.features | all(.[]; ((has("files") | not) or (.files | type == "array" and all(.[]; is_clean_rel_path)))))
' "$real_registry" >/dev/null 2>&1; then
  real_registry_ok=1
fi
check "R4: committed docs/feature-map/registry.json passes the strict grammar and unique-id gate" \
  '[ "$real_registry_ok" = 1 ]'

# Native deploy/self-upgrade.sh compatibility check (SHA256SUMS + current/{feature-coverage,registry}.json + unit drop-ins).
upgrade_sh="$here/../deploy/self-upgrade.sh"
if [ -x "$upgrade_sh" ]; then
  rsi_cp="$root/rsi-cp"
  cp_units="$root/cp-units"
  mkdir -p "$rsi_cp/releases/v1-cp" "$rsi_cp/bin" "$cp_units"
  cp -a "$out_cp/." "$rsi_cp/releases/v1-cp/"
  set +e
  up_out=$(SPAWN_RSI_DIR="$rsi_cp" SPAWN_UNIT_DIR="$cp_units" bash "$upgrade_sh" --role control-plane --version v1-cp --rsi-dir "$rsi_cp" --allow-no-active-units 2>&1)
  up_rc=$?
  set -e
  check "control-plane self-upgrade accepts feature-coverage.json + registry.json + feature-landings.json (rc=$up_rc)" '[ "$up_rc" = 0 ]'
  check "control-plane self-upgrade serves feature-landings.json beside the coverage snapshot, never as a binary" \
    '[ -f "$rsi_cp/current/feature-landings.json" ] && cmp -s "$rsi_cp/current/feature-landings.json" "$out_cp/feature-landings.json" && [ ! -e "$rsi_cp/bin/feature-landings.json" ]'
  check "control-plane self-upgrade exposes current JSONs, excludes from bin/, and enables snapshot drop-ins" \
    '[ -f "$rsi_cp/current/feature-coverage.json" ] && [ -f "$rsi_cp/current/registry.json" ] && [ -L "$rsi_cp/bin/spawn" ] && [ -L "$rsi_cp/bin/spawn-node-gateway" ] && [ ! -e "$rsi_cp/bin/feature-coverage.json" ] && [ ! -e "$rsi_cp/bin/registry.json" ] && grep -qxF "Environment=SPAWN_FEATURE_COVERAGE_SNAPSHOT=$rsi_cp/current/feature-coverage.json" "$cp_units/spawn-serve.service.d/50-feature-coverage-snapshot.conf" && grep -qxF "Environment=SPAWN_FEATURE_REGISTRY=$rsi_cp/current/registry.json" "$cp_units/spawn-core.service.d/50-feature-coverage-snapshot.conf"'
  echo 'tamper' >> "$rsi_cp/releases/v1-cp/feature-coverage.json"
  set +e
  tamper_out=$(SPAWN_RSI_DIR="$rsi_cp" SPAWN_UNIT_DIR="$cp_units" bash "$upgrade_sh" --role control-plane --version v1-cp --rsi-dir "$rsi_cp" --allow-no-active-units 2>&1)
  tamper_rc=$?
  set -e
  check "control-plane self-upgrade refuses tampered feature-coverage.json" '[ "$tamper_rc" = 1 ]'
fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" = 0 ]
