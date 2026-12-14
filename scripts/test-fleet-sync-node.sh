#!/usr/bin/env bash
# Offline smoke tests for scripts/fleet-sync-node.sh.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=deploy/test-common.sh
. "$here/../deploy/test-common.sh"

sync="$here/fleet-sync-node.sh"
root=$(mktemp -d "${TMPDIR:-/tmp}/test-fleet-sync-node.XXXXXX")
trap 'rm_tree "$root"' EXIT

if command -v sha256sum >/dev/null 2>&1; then sum() { sha256sum "$1" | cut -d' ' -f1; }
else sum() { shasum -a 256 "$1" | cut -d' ' -f1; }
fi

spawn_sha=$(printf 'a%.0s' {1..40})
node_sha=$(printf 'b%.0s' {1..40})
make_bin() { mk_exec "$1" "$(printf '#!/bin/sh\n[ "$1" = --version ] && { echo "%s"; exit 0; }\nexit 0' "$2")"; }

fake_systemctl="$root/systemctl"
mk_exec "$fake_systemctl" "$(printf '#!/bin/sh\necho "$*" >> "%s/systemctl.log"' "$root")"

art="$root/artifacts"
mkdir -p "$art/web"
make_bin "$art/spawn-node" v2-node
make_bin "$art/spawn" v2-spawn
make_bin "$art/spawn-hc" v2-hc
echo v2 >"$art/web/index.html"
tar -czf "$art/web.tar.gz" -C "$art/web" .
manifest="$root/manifest"
{
  printf '# test manifest\nspawn_sha=%s\nnode_sha=%s\nartifacts=%s\n' "$spawn_sha" "$node_sha" "$art"
  for f in spawn-node spawn spawn-hc web.tar.gz; do printf '%s  %s\n' "$(sum "$art/$f")" "$f"; done
} >"$manifest"

new_bin_dir() { local d="$root/$1/bin"; mkdir -p "$d"; make_bin "$d/spawn-node" v1-node; printf '%s' "$d"; }
run_sync() {
  rc=0
  bash "$sync" --systemctl "$fake_systemctl" --health-interval 0 --health-timeout 5 "$@" >"$root/out.txt" 2>&1 || rc=$?
}

# 1. --dry-run verifies and changes nothing.
bin=$(new_bin_dir dry); before=$(sum "$bin/spawn-node"); : >"$root/systemctl.log"
run_sync --dry-run --manifest "$manifest" --bin-dir "$bin"
assert_eq "dry-run exits 0" "$rc" 0
assert_grep "dry-run says nothing changed" "dry run: verified" "$root/out.txt"
assert_eq "dry-run leaves live binary" "$(sum "$bin/spawn-node")" "$before"
assert_eq "dry-run writes no .staged/.prev/state" "$(ls -A "$bin")" "spawn-node"
check "dry-run restarts nothing" test ! -s "$root/systemctl.log"

# 2. SHA-256 mismatch, unparsable manifest, missing checksum, failing smoke run.
bin=$(new_bin_dir mismatch)
bad_manifest="$root/manifest.bad"
sed "s/^[0-9a-f]\{64\}  spawn-node$/$(printf '0%.0s' {1..64})  spawn-node/" "$manifest" >"$bad_manifest"
: >"$root/systemctl.log"
run_sync --manifest "$bad_manifest" --bin-dir "$bin"
assert_eq "mismatch exits 1" "$rc" 1
assert_grep "mismatch is named" "sha256 mismatch for spawn-node" "$root/out.txt"
assert_eq "mismatch leaves live binary" "$(sum "$bin/spawn-node")" "$before"
assert_eq "mismatch leaves no .staged/.prev/lock" "$(ls -A "$bin")" "spawn-node"
check "mismatch restarts nothing" test ! -s "$root/systemctl.log"

garbled="$root/manifest.garbled"
{ cat "$manifest"; echo "this is not a checksum"; } >"$garbled"
run_sync --dry-run --manifest "$garbled" --bin-dir "$bin"
assert_eq "unparsable manifest exits 1" "$rc" 1
assert_grep "unparsable manifest reported" "does not parse" "$root/out.txt"

partial="$root/checksums.partial"
grep -v ' spawn-node$' "$manifest" | grep -E '^[0-9a-f]{64} ' >"$partial"
run_sync --dry-run --spawn-sha "$spawn_sha" --node-sha "$node_sha" --artifacts "$art" --checksums "$partial" --bin-dir "$bin"
assert_eq "missing checksum entry exits 1" "$rc" 1
assert_grep "missing checksum entry named" "no checksum listed for spawn-node" "$root/out.txt"

broken="$root/broken"; mkdir -p "$broken"
mk_exec "$broken/spawn-node" $'#!/bin/sh\nexit 7'
run_sync --spawn-sha "$spawn_sha" --node-sha "$node_sha" --artifacts "$broken" --bin-dir "$bin"
assert_eq "failing smoke run exits 1" "$rc" 1
assert_grep "failing smoke run named" "smoke run" "$root/out.txt"
assert_eq "failing smoke run leaves live binary" "$(sum "$bin/spawn-node")" "$before"
assert_eq "failing smoke run cleans dir" "$(ls -A "$bin")" "spawn-node"

# 3. Atomic swap & full mode.
bin=$(new_bin_dir swap); : >"$root/systemctl.log"
run_sync --manifest "$manifest" --bin-dir "$bin" --units "a.service b.service" --health-cmd "true"
assert_eq "swap exits 0" "$rc" 0
assert_eq "live binary is v2-node" "$("$bin/spawn-node" --version)" "v2-node"
assert_eq ".prev is v1-node" "$("$bin/spawn-node.prev" --version)" "v1-node"
check "no .staged left" bash -c '! ls "$1"/*.staged >/dev/null 2>&1' _ "$bin"
check "units restarted" grep -qx "restart -- a.service b.service" "$root/systemctl.log"
assert_grep "state records SHAs" "spawn_sha=$spawn_sha node_sha=$node_sha mode=node" "$bin/.fleet-sync.state"
run_sync --manifest "$manifest" --bin-dir "$bin" --units "a.service"
assert_eq "second run exits 0" "$rc" 0
assert_grep "second run is already current" "already current" "$root/out.txt"

bin=$(new_bin_dir full); web="$root/full/web"; mkdir -p "$web"; echo v1 >"$web/index.html"
run_sync --mode full --manifest "$manifest" --bin-dir "$bin" --web-dir "$web" --units "" --health-cmd "true"
assert_eq "full mode exits 0" "$rc" 0
assert_eq "full mode installs spawn" "$("$bin/spawn" --version)" "v2-spawn"
assert_eq "full mode installs spawn-hc" "$("$bin/spawn-hc" --version)" "v2-hc"
check "full mode swaps web" grep -qx v2 "$web/index.html"
check "full mode keeps web.prev" grep -qx v1 "$web.prev/index.html"

# 4. Failing health check rolls back to .prev.
bin=$(new_bin_dir rollback); web="$root/rollback/web"; mkdir -p "$web"; echo v1 >"$web/index.html"
: >"$root/systemctl.log"
health="test \"\$('$bin/spawn-node' --version)\" = v1-node"
run_sync --mode full --manifest "$manifest" --bin-dir "$bin" --web-dir "$web" \
  --units "a.service" --health-cmd "$health" --health-retries 2
assert_eq "rollback exits 3" "$rc" 3
assert_eq "rollback restores old binary" "$("$bin/spawn-node" --version)" "v1-node"
assert_eq "rollback keeps .prev" "$("$bin/spawn-node.prev" --version)" "v1-node"
check "rollback removes spawn" test ! -e "$bin/spawn"
check "rollback removes spawn-hc" test ! -e "$bin/spawn-hc"
check "rollback restores web" grep -qx v1 "$web/index.html"
assert_eq "rollback restarted twice" "$(grep -c "restart -- a.service" "$root/systemctl.log")" 2
check "rollback writes no state" test ! -e "$bin/.fleet-sync.state"
check "rollback releases lock" test ! -e "$bin/.fleet-sync.lock"

# 5. Hanging health check bounded by --health-timeout.
bin=$(new_bin_dir hang); start=$(date +%s)
run_sync --manifest "$manifest" --bin-dir "$bin" --units "" --health-cmd "sleep 30" --health-retries 1 --health-timeout 1
elapsed=$(($(date +%s) - start))
check "hanging health check rolls back" bash -c '[ "$1" = 4 ] || [ "$1" = 3 ]' _ "$rc"
check "hanging health check bounded" test "$elapsed" -lt 20

# 6. Usage errors & URL secret redaction.
run_sync --manifest "$manifest" --spawn-sha "$spawn_sha"; assert_eq "manifest+--spawn-sha rc 2" "$rc" 2
run_sync --mode weird --manifest "$manifest"; assert_eq "bad mode rc 2" "$rc" 2
run_sync --dry-run --spawn-sha "$spawn_sha" --node-sha "$node_sha" \
  --artifacts "https://user:pw@example.invalid/a?token=zzz" --bin-dir "$bin"
assert_not_grep "URL password not printed" "pw@" "$root/out.txt"
assert_not_grep "URL token not printed" "token=zzz" "$root/out.txt"

finish_suite "test-fleet-sync-node"
