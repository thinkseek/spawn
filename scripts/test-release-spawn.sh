#!/usr/bin/env bash
# Offline fixture tests for scripts/release-spawn.sh (zero network, zero real cargo).
set -euo pipefail

if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "test-release-spawn: bash >= 4.4 is required" >&2
  exit 1
fi

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
repo_root=$(cd -- "$script_dir/.." && pwd -P)
release_sh="$script_dir/release-spawn.sh"

pass=0
fail=0
out=""
rc=0

tmp=$(mktemp -d "${TMPDIR:-/tmp}/test-release-spawn.XXXXXX")
cleanup() {
  python3 -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$tmp"
}
trap cleanup EXIT

check() {
  local name=$1 expr=$2
  if eval "$expr"; then
    printf 'ok   %s\n' "$name"
    pass=$((pass + 1))
  else
    printf 'FAIL %s\n' "$name"
    [ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/     | /'
    fail=$((fail + 1))
  fi
}

run_rel() {
  set +e
  out=$(PATH="$fake_bin:$PATH" "$release_sh" "$@" 2>&1)
  rc=$?
  set -e
}

# Build a minimal valid fixture git repository with scripts/fleet-build-manifest.sh,
# Cargo.toml, docs/feature-map/registry.json, and web/.
src_repo="$tmp/src-repo"
mkdir -p "$src_repo/scripts" "$src_repo/docs/feature-map" "$src_repo/web/test"
cp "$script_dir/fleet-build-manifest.sh" "$src_repo/scripts/fleet-build-manifest.sh"
chmod 0755 "$src_repo/scripts/fleet-build-manifest.sh"
cat > "$src_repo/Cargo.toml" <<'EOF'
[workspace]
members = []

[workspace.package]
version = "0.1.0"
EOF
cat > "$src_repo/docs/feature-map/registry.json" <<'EOF'
{
  "schema_version": 1,
  "initiative_id": "test-init",
  "boundary": {
    "project_name": "spawn-test",
    "description": "fixture",
    "included_categories": ["code"],
    "exclusions": []
  },
  "features": [
    {
      "id": "cap-a",
      "title": "Capability A",
      "kind": "capability",
      "summary": "fixture",
      "files": ["Cargo.toml"]
    }
  ]
}
EOF
cat > "$src_repo/web/package.json" <<'EOF'
{"name":"spawn-web","private":true}
EOF
printf 'lockfileVersion: 9.0\n' > "$src_repo/web/pnpm-lock.yaml"
printf 'export default {};\n' > "$src_repo/web/vite.config.ts"
printf '// contract fixture\n' > "$src_repo/web/test/liveTopics.test.ts"

(
  cd "$src_repo"
  git init -q -b main
  git config user.name "Test"
  git config user.email "test@example.invalid"
  git add .
  git commit -q -m "fixture initial commit"
)
fixture_sha=$(git -C "$src_repo" rev-parse HEAD)
fixture_short12=${fixture_sha:0:12}
fixture_short8=${fixture_sha:0:8}

# Create mock toolchain (rustc sysroot with bundled lld + aarch64 stdlib, cargo,
# node, pnpm, aarch64-linux-gnu-zigcc/zigar, gh).
fake_bin="$tmp/fake-bin"
fake_sysroot="$tmp/fake-sysroot"
log_file="$tmp/invocations.log"
host_arch=$(uname -m)
case "$host_arch" in
  x86_64 | amd64) host_triple="x86_64-unknown-linux-gnu"; host_target="linux/x86_64" ;;
  aarch64 | arm64) host_triple="aarch64-unknown-linux-gnu"; host_target="linux/aarch64" ;;
  *) echo "unsupported host arch $host_arch"; exit 1 ;;
esac
mkdir -p \
  "$fake_bin" \
  "$fake_sysroot/lib/rustlib/$host_triple/bin/gcc-ld" \
  "$fake_sysroot/lib/rustlib/aarch64-unknown-linux-gnu/lib" \
  "$fake_sysroot/lib/rustlib/x86_64-unknown-linux-gnu/lib"
printf '#!/bin/sh\nexit 0\n' > "$fake_sysroot/lib/rustlib/$host_triple/bin/gcc-ld/ld.lld"
chmod 0755 "$fake_sysroot/lib/rustlib/$host_triple/bin/gcc-ld/ld.lld"

cat > "$fake_bin/rustc" <<EOF
#!/bin/sh
if [ "\$1" = "--print" ] && [ "\$2" = "sysroot" ]; then
  printf '%s\n' "$fake_sysroot"
  exit 0
fi
printf 'rustc 1.95.0\n'
EOF
chmod 0755 "$fake_bin/rustc"

cat > "$fake_bin/aarch64-linux-gnu-zigcc" <<'EOF'
#!/bin/sh
exit 0
EOF
cp "$fake_bin/aarch64-linux-gnu-zigcc" "$fake_bin/aarch64-linux-gnu-zigar"
chmod 0755 "$fake_bin/aarch64-linux-gnu-zigcc" "$fake_bin/aarch64-linux-gnu-zigar"

cat > "$fake_bin/node" <<EOF
#!/bin/sh
printf 'node %s\n' "\$*" >> "$log_file"
exit 0
EOF
chmod 0755 "$fake_bin/node"

cat > "$fake_bin/pnpm" <<EOF
#!/bin/sh
printf 'pnpm %s\n' "\$*" >> "$log_file"
dir="."
while [ "\$#" -gt 0 ]; do
  case "\$1" in
    --dir) dir="\$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "\$dir/node_modules/.bin"
cat > "\$dir/node_modules/.bin/tsc" <<'INNER'
#!/bin/sh
exit 0
INNER
cat > "\$dir/node_modules/.bin/vite" <<'INNER'
#!/bin/sh
out="dist"
while [ "\$#" -gt 0 ]; do
  case "\$1" in
    --outDir) out="\$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "\$out/assets"
printf '<!doctype html><title>spawn</title>\n' > "\$out/index.html"
printf 'console.log("ok");\n' > "\$out/assets/app.js"
INNER
chmod 0755 "\$dir/node_modules/.bin/tsc" "\$dir/node_modules/.bin/vite"
EOF
chmod 0755 "$fake_bin/pnpm"

cat > "$fake_bin/cargo" <<EOF
#!/bin/sh
set -eu
target=""
prev=""
for arg in "\$@"; do
  if [ "\$prev" = "--target" ]; then
    target="\$arg"
  fi
  prev="\$arg"
done
printf 'cargo target=%s jobs=%s incr=%s lto=%s cgu=%s strip=%s sha=%s rustflags=%s cc_arm=%s\n' \
  "\${target:-host}" "\${CARGO_BUILD_JOBS:-}" "\${CARGO_INCREMENTAL:-}" \
  "\${CARGO_PROFILE_RELEASE_LTO:-}" "\${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-}" \
  "\${CARGO_PROFILE_RELEASE_STRIP:-}" "\${SPAWN_BUILD_SHA:-}" \
  "\${RUSTFLAGS:-}" "\${CC_aarch64_unknown_linux_gnu:-}" >> "$log_file"

if [ -n "\$target" ]; then
  out_dir="\$CARGO_TARGET_DIR/\$target/release"
else
  out_dir="\$CARGO_TARGET_DIR/release"
fi
mkdir -p "\$out_dir"

# Mock spawn binary supporting --version, features scan --snapshot, and features landings.
cat > "\$out_dir/spawn" <<'SPAWNBIN'
#!/usr/bin/env bash
set -euo pipefail
if [ "\${1-}" = "--version" ]; then
  echo "spawn 0.1.0"
  exit 0
fi
if [ "\${1-}" = "features" ] && [ "\${2-}" = "scan" ]; then
  shift 2
  reg="" out_f=""
  while [ "\$#" -gt 0 ]; do
    case "\$1" in
      --registry) reg="\$2"; shift 2 ;;
      --out) out_f="\$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  head_sha=\$(git rev-parse HEAD)
  reg_sha=\$(sha256sum "\$reg" 2>/dev/null | cut -d' ' -f1 || shasum -a 256 "\$reg" | cut -d' ' -f1)
  cat > "\$out_f" <<JSON
{"root":".","registry_path":"docs/feature-map/registry.json","registry_writable":false,"read_only_reason":"release snapshot","snapshot_head":"\$head_sha","registry_sha256":"\$reg_sha","report":{"schema_version":1,"scanned_at_ms":1,"initiative_id":"test-init","boundary":{"project_name":"spawn-test","description":"fixture","included_categories":["code"],"exclusions":[]},"counts":{"total_seen":1,"in_scope":1,"covered":1,"unassociated_wild":0,"stale_references":0,"explicit_exclusions":0,"multi_feature_files":0,"orphan_features":0,"invalid_relations":0},"unassociated_files":[],"stale_references":[],"excluded_files":[],"bidirectional_index":{"feature_to_files":{"cap-a":["Cargo.toml"]},"file_to_features":{"Cargo.toml":["cap-a"]}},"consistency":{"orphan_features":[],"dangling_relations":[],"self_links":[],"cycle_errors":[],"duplicate_feature_ids":[],"invalid_paths":[]}},"features":[{"id":"cap-a","title":"Capability A","kind":"capability","parent":null,"summary":"fixture","status_note":null,"file_count":1}]}
JSON
  exit 0
fi
if [ "\${1-}" = "features" ] && [ "\${2-}" = "landings" ]; then
  shift 2
  reg="" out_f=""
  while [ "\$#" -gt 0 ]; do
    case "\$1" in
      --registry) reg="\$2"; shift 2 ;;
      --out) out_f="\$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  head_sha=\$(git rev-parse HEAD)
  reg_sha=\$(sha256sum "\$reg" 2>/dev/null | cut -d' ' -f1 || shasum -a 256 "\$reg" | cut -d' ' -f1)
  printf '{"cards":{"cap-a":[{"at_ms":1,"pr":null,"sha":"%s"}]},"deliverables":{"cap-a":["Cargo.toml"]},"head":"%s","registry_sha256":"%s","schema_version":1}\n' "\$head_sha" "\$head_sha" "\$reg_sha" > "\$out_f"
  exit 0
fi
exit 1
SPAWNBIN
printf '#!/bin/sh\necho "spawn-hc %s"\n' "\${target:-host}" > "\$out_dir/spawn-hc"
printf '#!/bin/sh\necho "spawn-node-gateway %s"\n' "\${target:-host}" > "\$out_dir/spawn-node-gateway"
chmod 0755 "\$out_dir/spawn" "\$out_dir/spawn-hc" "\$out_dir/spawn-node-gateway"
EOF
chmod 0755 "$fake_bin/cargo"

gh_state="$tmp/gh-state"
mkdir -p "$gh_state"
cat > "$fake_bin/gh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
printf 'gh proxy=%s args=%s\n' "\${HTTP_PROXY:-}" "\$*" >> "$log_file"
if [ "\$1" = "release" ] && [ "\$2" = "view" ]; then
  tag="\$3"
  [ -d "$gh_state/\$tag" ] && exit 0 || exit 1
fi
if [ "\$1" = "release" ] && [ "\$2" = "create" ]; then
  tag="\$3"
  mkdir -p "$gh_state/\$tag"
  shift 3
  while [ "\$#" -gt 0 ]; do
    case "\$1" in
      --repo|--target|--title|--notes)
        printf '%s=%s\n' "\$1" "\$2" >> "$gh_state/\$tag/meta.txt"
        shift 2
        ;;
      *)
        cp "\$1" "$gh_state/\$tag/\$(basename "\$1")"
        shift
        ;;
    esac
  done
  exit 0
fi
if [ "\$1" = "release" ] && [ "\$2" = "download" ]; then
  tag="\$3"
  dest="."
  pat=""
  shift 3
  while [ "\$#" -gt 0 ]; do
    case "\$1" in
      -p) pat="\$2"; shift 2 ;;
      -D) dest="\$2"; shift 2 ;;
      --repo) shift 2 ;;
      *) shift ;;
    esac
  done
  cp "$gh_state/\$tag/\$pat" "\$dest/\$pat"
  exit 0
fi
exit 1
EOF
chmod 0755 "$fake_bin/gh"

cache_dir="$tmp/cache"

# 1. Argument & safety checks
run_rel --mode bogus --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects invalid --mode" '[ "$rc" -eq 2 ]'

run_rel --tag "../escape" --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects path-traversal --tag" '[ "$rc" -eq 2 ]'

run_rel --targets "linux/x86_64,linux/x86_64" --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects duplicate --targets" '[ "$rc" -eq 2 ]'

run_rel --source-repo "$src_repo" --cache-dir "$src_repo/nested-cache"
check "refuses --cache-dir inside --source-repo" '[ "$rc" -eq 1 ]'

# 2. Dry run
run_rel --dry-run --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/dry-out" --targets "$host_target"
check "dry-run exits 0" '[ "$rc" -eq 0 ]'
check "dry-run resolves exact commit and default tag" 'printf "%s" "$out" | grep -q "sha=$fixture_sha tag=v0.1.0-$fixture_short8"'
check "dry-run does not invoke cargo" '[ ! -s "$log_file" ]'

# 3. Full fast build (dual-arch when on x86_64, single-arch otherwise)
if [ "$host_target" = "linux/x86_64" ]; then
  build_targets="linux/x86_64,linux/aarch64"
else
  build_targets="$host_target"
fi

out_fast="$tmp/out-fast"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_fast" \
  --mode fast --targets "$build_targets" --jobs 16 --offline
check "fast build exits 0" '[ "$rc" -eq 0 ]'
check "fast build passes incremental=1, lto=off, cgu=64, strip=symbols, build_sha" \
  'grep -q "incr=1 lto=off cgu=64 strip=symbols sha=$fixture_short12" "$log_file"'
check "fast build enables bundled lld on native target" \
  'grep -q "target=host.*-fuse-ld=lld" "$log_file"'
check "fast build stages verified primary SHA256SUMS" \
  '(cd "$out_fast/${host_target//\//-}" && (sha256sum -c SHA256SUMS >/dev/null 2>&1 || shasum -a 256 -c SHA256SUMS >/dev/null 2>&1))'

if [ "$host_target" = "linux/x86_64" ]; then
  check "dual-arch passes zigcc cross compiler for aarch64" \
    'grep -q "target=aarch64-unknown-linux-gnu.*cc_arm=$fake_bin/aarch64-linux-gnu-zigcc" "$log_file"'
  check "dual-arch produces verified spawn-linux-aarch64.tar.gz and SHA256SUMS.aarch64" \
    '[ -f "$out_fast/spawn-linux-aarch64.tar.gz" ] && (cd "$out_fast" && (sha256sum -c SHA256SUMS.aarch64 >/dev/null 2>&1 || shasum -a 256 -c SHA256SUMS.aarch64 >/dev/null 2>&1))'
  check "dual-arch shares byte-identical web.tar.gz and feature JSONs" \
    'cmp -s "$out_fast/linux-x86_64/web.tar.gz" "$out_fast/linux-aarch64/web.tar.gz" && cmp -s "$out_fast/linux-x86_64/feature-coverage.json" "$out_fast/linux-aarch64/feature-coverage.json"'
fi

# 4. Warm second run on an advancing HEAD commit (same web/ tree) hits web cache
# while resolving the new HEAD commit rather than the stale cached detached HEAD.
printf '\n# second commit\n' >> "$src_repo/Cargo.toml"
(
  cd "$src_repo"
  git add Cargo.toml
  git commit -q -m "advance HEAD without touching web"
)
fixture_sha2=$(git -C "$src_repo" rev-parse HEAD)
fixture_short12_2=${fixture_sha2:0:12}
: > "$log_file"
out_warm="$tmp/out-warm"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_warm" \
  --mode fast --targets "$host_target" --jobs 8 --offline
check "warm run exits 0 and reports web_hit=1" '[ "$rc" -eq 0 ] && printf "%s" "$out" | grep -q "web_hit=1"'
check "warm run resolves advancing HEAD commit instead of stale cache HEAD" \
  'grep -q "sha=$fixture_short12_2" "$log_file"'
check "warm run skips pnpm on cached web tree" '! grep -q "^pnpm " "$log_file"'
check "warm run still executes liveTopics contract test" 'grep -q "^node --test test/liveTopics.test.ts" "$log_file"'

# 5. Strict mode uses Cargo.toml profile without incremental
: > "$log_file"
out_strict="$tmp/out-strict"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_strict" \
  --mode strict --targets "$host_target" --jobs 8 --offline
check "strict mode exits 0" '[ "$rc" -eq 0 ]'
check "strict mode disables incremental and omits lto/cgu overrides" \
  'grep -q "incr=0 lto= cgu= strip= sha=$fixture_short12_2" "$log_file"'

# 6. Publish + --no-proxy + duplicate tag refusal
: > "$log_file"
out_pub="$tmp/out-pub"
set +e
out=$(HTTP_PROXY="http://127.0.0.1:18118" PATH="$fake_bin:$PATH" "$release_sh" \
  --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_pub" \
  --mode fast --targets "$build_targets" --jobs 8 --offline \
  --publish --no-proxy --repo "thinkseek/spawn" --tag "v0.1.0-testpub" 2>&1)
rc=$?
set -e
check "publish exits 0" '[ "$rc" -eq 0 ]'
check "--no-proxy clears HTTP_PROXY for gh calls" 'grep -q "^gh proxy= args=release create v0.1.0-testpub" "$log_file"'
check "publish uploads canonical 8 x86_64 assets" \
  '[ -f "$gh_state/v0.1.0-testpub/SHA256SUMS" ] && [ -f "$gh_state/v0.1.0-testpub/spawn" ] && [ -f "$gh_state/v0.1.0-testpub/web.tar.gz" ]'
check "publish notes contain zero Co-Authored-By trailers" \
  '! grep -qi "Co-Authored-By" "$gh_state/v0.1.0-testpub/meta.txt"'
if [ "$host_target" = "linux/x86_64" ]; then
  check "dual-arch publish also uploads aarch64 tarball + SHA256SUMS.aarch64" \
    '[ -f "$gh_state/v0.1.0-testpub/spawn-linux-aarch64.tar.gz" ] && [ -f "$gh_state/v0.1.0-testpub/SHA256SUMS.aarch64" ]'
fi

: > "$log_file"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-dup" \
  --mode fast --targets "$host_target" --publish --repo "thinkseek/spawn" --tag "v0.1.0-testpub"
check "publish refuses pre-existing tag before running cargo" '[ "$rc" -eq 1 ] && ! grep -q "^cargo " "$log_file"'

printf '\ntest-release-spawn: %d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
