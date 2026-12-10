#!/usr/bin/env bash
# Offline fixture tests for scripts/release-spawn.sh (zero network, zero real cargo).
set -euo pipefail

if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "test-release-spawn: bash >= 4.4 is required" >&2
  exit 1
fi

if [ "$(uname -s)" != "Linux" ]; then
  echo "test-release-spawn: skipping on non-Linux host ($(uname -s))"
  exit 0
fi

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
release_sh="$script_dir/release-spawn.sh"

pass=0
fail=0
out=""
rc=0

tmp=$(mktemp -d "${TMPDIR:-/tmp}/test-release-spawn.XXXXXX")
REAPER_TEST_PIDS=()
cleanup() {
  local p
  if [ "${#REAPER_TEST_PIDS[@]}" -gt 0 ]; then
    for p in "${REAPER_TEST_PIDS[@]}"; do
      kill -9 "$p" 2>/dev/null || true
    done
  fi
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

# Build a minimal valid fixture git repository with non-executable 0644
# scripts/web-install.sh (matching git mode 100644) and WITHOUT
# fleet-build-manifest.sh (verifying historical commits predating --scanned-at-ms).
src_repo="$tmp/src-repo"
mkdir -p "$src_repo/scripts" "$src_repo/docs/feature-map" "$src_repo/web/test"
cp "$script_dir/web-install.sh" "$src_repo/scripts/web-install.sh"
chmod 0644 "$src_repo/scripts/web-install.sh"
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
{
  "name": "spawn-web",
  "private": true,
  "version": "0.1.0",
  "type": "module",
  "scripts": {
    "build": "vite build"
  }
}
EOF
printf 'lockfileVersion: 9.0\n' > "$src_repo/web/pnpm-lock.yaml"
cat > "$src_repo/web/pnpm-workspace.yaml" <<'EOF'
minimumReleaseAgeExclude:
  - tailwindcss@4.3.4
EOF
printf 'export default {};\n' > "$src_repo/web/vite.config.ts"
printf '// contract fixture\n' > "$src_repo/web/test/liveTopics.test.ts"

(
  cd "$src_repo"
  git init -q -b main
  git config user.name "Test"
  git config user.email "test@example.invalid"
  git add .
  GIT_COMMITTER_DATE="2026-12-05T10:00:00Z" GIT_AUTHOR_DATE="2026-12-05T10:00:00Z" \
    git commit -q -m "fixture initial commit"
)
fixture_sha=$(git -C "$src_repo" rev-parse HEAD)
fixture_short12=${fixture_sha:0:12}
fixture_short8=${fixture_sha:0:8}
fixture_commit_ms=$(( $(git -C "$src_repo" show -s --format=%ct "$fixture_sha") * 1000 ))

# Build a genuine tiny host-arch ELF wrapper so ELF64 e_machine validation passes
# honestly without any test-only bypass env var.
fake_bin="$tmp/fake-bin"
fake_sysroot="$tmp/fake-sysroot"
log_file="$tmp/invocations.log"
host_arch=$(uname -m)
case "$host_arch" in
  x86_64 | amd64) host_triple="x86_64-unknown-linux-gnu"; host_target="linux/x86_64"; host_em=62 ;;
  aarch64 | arm64) host_triple="aarch64-unknown-linux-gnu"; host_target="linux/aarch64"; host_em=183 ;;
  *) echo "unsupported host arch $host_arch"; exit 1 ;;
esac
mkdir -p \
  "$fake_bin" \
  "$fake_sysroot/lib/rustlib/$host_triple/bin/gcc-ld" \
  "$fake_sysroot/lib/rustlib/aarch64-unknown-linux-gnu/lib" \
  "$fake_sysroot/lib/rustlib/x86_64-unknown-linux-gnu/lib"
printf '#!/bin/sh\nexit 0\n' > "$fake_sysroot/lib/rustlib/$host_triple/bin/gcc-ld/ld.lld"
chmod 0755 "$fake_sysroot/lib/rustlib/$host_triple/bin/gcc-ld/ld.lld"

mock_spawn_sh="$tmp/mock-spawn-impl.sh"
cat > "$mock_spawn_sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
printf 'spawn_exec gh_token=%s aws_profile=%s test_db=%s args=%s\n' \
  "\${GH_TOKEN:-}" "\${AWS_PROFILE:-}" "\${SPAWN_TEST_DATABASE_URL:-}" "\$*" >> "$log_file"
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
  reg_sha=\$(sha256sum "\$reg" | cut -d' ' -f1)
  now_ms=\$(python3 -c 'import time; print(int(time.time()*1000))')
  cat > "\$out_f" <<JSON
{"root":".","registry_path":"docs/feature-map/registry.json","registry_writable":false,"read_only_reason":"release snapshot","snapshot_head":"\$head_sha","registry_sha256":"\$reg_sha","report":{"schema_version":1,"scanned_at_ms":\$now_ms,"initiative_id":"test-init","boundary":{"project_name":"spawn-test","description":"fixture","included_categories":["code"],"exclusions":[]},"counts":{"total_seen":1,"in_scope":1,"covered":1,"unassociated_wild":0,"stale_references":0,"explicit_exclusions":0,"multi_feature_files":0,"orphan_features":0,"invalid_relations":0},"unassociated_files":[],"stale_references":[],"excluded_files":[],"bidirectional_index":{"feature_to_files":{"cap-a":["Cargo.toml"]},"file_to_features":{"Cargo.toml":["cap-a"]}},"consistency":{"orphan_features":[],"dangling_relations":[],"self_links":[],"cycle_errors":[],"duplicate_feature_ids":[],"invalid_paths":[]}},"features":[{"id":"cap-a","title":"Capability A","kind":"capability","parent":null,"summary":"fixture","status_note":null,"file_count":1}]}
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
  reg_sha=\$(sha256sum "\$reg" | cut -d' ' -f1)
  printf '{"cards":{"cap-a":[{"at_ms":1,"pr":null,"sha":"%s"}]},"deliverables":{"cap-a":["Cargo.toml"]},"head":"%s","registry_sha256":"%s","schema_version":1}\n' "\$head_sha" "\$head_sha" "\$reg_sha" > "\$out_f"
  exit 0
fi
if [ "\${1-}" = "features" ] && [ "\${2-}" = "truth" ]; then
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
  reg_sha=\$(sha256sum "\$reg" | cut -d' ' -f1)
  printf '{"schema_version":1,"project":"spawn-test","today":"1970-01-01","counts":{"by_code":{}},"findings":[],"purity":{"clean":true,"counts":{}},"graph":{"units":1,"files":1,"edges":0},"production_tree":{"excluded_test_edges":0},"snapshot_head":"%s","registry_sha256":"%s"}\n' "\$head_sha" "\$reg_sha" > "\$out_f"
  exit 0
fi
exit 1
EOF
chmod 0755 "$mock_spawn_sh"

host_elf_template="$tmp/host-spawn-elf"
cat > "$tmp/stub.c" <<EOF
#include <stdlib.h>
#include <unistd.h>
int main(int argc, char **argv) {
  char **nargv = calloc((size_t)argc + 2, sizeof(char *));
  nargv[0] = "$mock_spawn_sh";
  for (int i = 1; i < argc; i++) nargv[i] = argv[i];
  execv("$mock_spawn_sh", nargv);
  return 127;
}
EOF
cc -O2 "$tmp/stub.c" -o "$host_elf_template"

# Synthetic minimal ELF64 payloads for non-executed mock binaries (exact e_machine).
write_synth_elf="$tmp/write_elf.py"
cat > "$write_synth_elf" <<'PYEOF'
import struct, sys
path, em, tag = sys.argv[1], int(sys.argv[2]), sys.argv[3].encode()
hdr = b"\x7fELF" + bytes([2, 1, 1, 0]) + b"\x00" * 8 + struct.pack("<HHI", 3, em, 1) + b"\x00" * 40
with open(path, "wb") as fh:
    fh.write(hdr + tag + b"\n")
PYEOF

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
printf 'node gh_token=%s args=%s\n' "\${GH_TOKEN:-}" "\$*" >> "$log_file"
exit 0
EOF
chmod 0755 "$fake_bin/node"

cat > "$fake_bin/pnpm" <<EOF
#!/bin/sh
set -eu
printf 'pnpm pwd=%s workspace=%s gh_token=%s args=%s\n' \
  "\$PWD" "\$( [ -f pnpm-workspace.yaml ] && echo yes || echo no )" "\${GH_TOKEN:-}" "\$*" >> "$log_file"
mkdir -p "node_modules/.bin" "node_modules/.pnpm"
cp pnpm-lock.yaml node_modules/.pnpm/lock.yaml
cat > "node_modules/.bin/tsc" <<'INNER'
#!/bin/sh
exit 0
INNER
cat > "node_modules/.bin/vite" <<'INNER'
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
chmod 0755 "node_modules/.bin/tsc" "node_modules/.bin/vite"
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
# Verify lock FD 9 was NOT leaked into cargo subprocess.
fd9_open="no"
if [ -e /proc/self/fd/9 ]; then fd9_open="yes"; fi
printf 'cargo target=%s jobs=%s incr=%s lto=%s cgu=%s strip=%s sha=%s ver=%s gh_token=%s cargo_proxy=%s https_proxy=%s reg_idx=%s cookie_idx=%s cargo_apikey=%s xdg_privkey=%s fd9=%s rustflags=%s cc_arm=%s\n' \
  "\${target:-missing}" "\${CARGO_BUILD_JOBS:-}" "\${CARGO_INCREMENTAL:-}" \
  "\${CARGO_PROFILE_RELEASE_LTO:-}" "\${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-}" \
  "\${CARGO_PROFILE_RELEASE_STRIP:-}" "\${SPAWN_BUILD_SHA:-}" "\${SPAWN_BUILD_VERSION:-}" "\${GH_TOKEN:-}" \
  "\${CARGO_HTTP_PROXY:-}" "\${HTTPS_PROXY:-}" "\${CARGO_REGISTRIES_CORP_INDEX:-}" \
  "\${CARGO_REGISTRIES_COOKIE_INDEX:-}" "\${CARGO_API_KEY:-}" "\${XDG_PRIVATE_KEY:-}" \
  "\$fd9_open" "\${RUSTFLAGS:-}" "\${CC_aarch64_unknown_linux_gnu:-}" >> "$log_file"

out_dir="\$CARGO_TARGET_DIR/\$target/release"
mkdir -p "\$out_dir"
if [ "\$target" = "$host_triple" ]; then
  cp "$host_elf_template" "\$out_dir/spawn"
  python3 "$write_synth_elf" "\$out_dir/spawn-hc" "$host_em" "hc-\${SPAWN_BUILD_SHA:-}"
  python3 "$write_synth_elf" "\$out_dir/spawn-node-gateway" "$host_em" "gw-\${SPAWN_BUILD_SHA:-}"
else
  python3 "$write_synth_elf" "\$out_dir/spawn" 183 "arm-spawn-\${SPAWN_BUILD_SHA:-}"
  python3 "$write_synth_elf" "\$out_dir/spawn-hc" 183 "arm-hc-\${SPAWN_BUILD_SHA:-}"
  python3 "$write_synth_elf" "\$out_dir/spawn-node-gateway" 183 "arm-gw-\${SPAWN_BUILD_SHA:-}"
fi
chmod 0755 "\$out_dir/spawn" "\$out_dir/spawn-hc" "\$out_dir/spawn-node-gateway"
EOF
chmod 0755 "$fake_bin/cargo"

gh_state="$tmp/gh-state"
mkdir -p "$gh_state/tags" "$gh_state/releases"
cat > "$fake_bin/gh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
printf 'gh proxy=%s args=%s\n' "\${HTTP_PROXY:-}" "\$*" >> "$log_file"
if [ "\$1" = "api" ]; then
  shift
  method="GET"
  path=""
  ref_val=""
  sha_val=""
  while [ "\$#" -gt 0 ]; do
    case "\$1" in
      -X) method="\$2"; shift 2 ;;
      -f)
        kv="\$2"
        case "\$kv" in
          ref=*) ref_val="\${kv#ref=}" ;;
          sha=*) sha_val="\${kv#sha=}" ;;
        esac
        shift 2
        ;;
      *) path="\$1"; shift ;;
    esac
  done
  if [ "\$method" = "POST" ]; then
    case "\$path" in
      repos/*/git/refs)
        tag="\${ref_val#refs/tags/}"
        if [ -f "$gh_state/tags/\$tag" ]; then
          echo "HTTP 422: Reference already exists" >&2
          exit 1
        fi
        printf '%s' "\$sha_val" > "$gh_state/tags/\$tag"
        printf '{"ref":"%s","object":{"type":"commit","sha":"%s"}}\n' "\$ref_val" "\$sha_val"
        exit 0
        ;;
    esac
  fi
  case "\$path" in
    repos/*/git/ref/tags/*)
      tag="\${path##*/}"
      if [ "\$tag" = "v0.1.0-api-500" ]; then
        echo "HTTP 500: Internal Server Error" >&2
        exit 1
      fi
      if [ -f "$gh_state/tags/\$tag" ]; then
        sha=\$(cat "$gh_state/tags/\$tag")
        printf '{"ref":"refs/tags/%s","object":{"type":"commit","sha":"%s"}}\n' "\$tag" "\$sha"
        exit 0
      fi
      echo "HTTP 404: Not Found" >&2
      exit 1
      ;;
  esac
  exit 1
fi
if [ "\$1" = "release" ] && [ "\$2" = "view" ]; then
  tag="\$3"
  if [ -d "$gh_state/releases/\$tag" ]; then
    exit 0
  fi
  echo "release not found" >&2
  exit 1
fi
if [ "\$1" = "release" ] && [ "\$2" = "create" ]; then
  tag="\$3"
  mkdir -p "$gh_state/releases/\$tag"
  is_draft="false"
  verify_tag="false"
  target_sha=""
  shift 3
  while [ "\$#" -gt 0 ]; do
    case "\$1" in
      --draft) is_draft="true"; shift ;;
      --verify-tag) verify_tag="true"; shift ;;
      --target)
        target_sha="\$2"
        printf '%s=%s\n' "\$1" "\$2" >> "$gh_state/releases/\$tag/meta.txt"
        shift 2
        ;;
      --repo|--title|--notes)
        printf '%s=%s\n' "\$1" "\$2" >> "$gh_state/releases/\$tag/meta.txt"
        shift 2
        ;;
      *)
        cp "\$1" "$gh_state/releases/\$tag/\$(basename "\$1")"
        shift
        ;;
    esac
  done
  if [ "\$verify_tag" = "true" ] && [ ! -f "$gh_state/tags/\$tag" ]; then
    echo "tag \$tag does not exist on remote" >&2
    exit 1
  fi
  printf '%s' "\$is_draft" > "$gh_state/releases/\$tag/draft.state"
  exit 0
fi
if [ "\$1" = "release" ] && [ "\$2" = "edit" ]; then
  tag="\$3"
  shift 3
  while [ "\$#" -gt 0 ]; do
    case "\$1" in
      --draft=false) printf 'false' > "$gh_state/releases/\$tag/draft.state"; shift ;;
      --repo) shift 2 ;;
      *) shift ;;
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
  cp "$gh_state/releases/\$tag/\$pat" "\$dest/\$pat"
  exit 0
fi
exit 1
EOF
chmod 0755 "$fake_bin/gh"

cache_dir="$tmp/cache"

# 1. Argument, credential-URL, and safety boundary checks
run_rel --mode bogus --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects invalid --mode" '[ "$rc" -eq 2 ]'

run_rel --tag "../escape" --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects path-traversal --tag" '[ "$rc" -eq 2 ]'

run_rel --targets "linux/x86_64,linux/x86_64" --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects duplicate --targets" '[ "$rc" -eq 2 ]'

run_rel --source-repo "https://user:secret@github.com/thinkseek/spawn.git" --cache-dir "$cache_dir"
check "refuses credential-bearing --source-repo URL without echoing secret" \
  '[ "$rc" -eq 1 ] && ! printf "%s" "$out" | grep -q "secret"'

run_rel --source-repo "https://github.com/thinkseek/spawn.git?token=a'b_secret_tail" --cache-dir "$cache_dir"
check "refuses query-bearing --source-repo URL without leaking past single quotes" \
  '[ "$rc" -eq 1 ] && ! printf "%s" "$out" | grep -q "secret_tail"'

run_rel --sha "--all" --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects option-shaped --sha" '[ "$rc" -eq 2 ]'

run_rel --sha "refs/heads/*" --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects wildcard --sha" '[ "$rc" -eq 2 ]'

run_rel --sha "HEAD:refs/heads/foo" --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects refspec --sha" '[ "$rc" -eq 2 ]'

run_rel --sha "+HEAD" --source-repo "$src_repo" --cache-dir "$cache_dir"
check "rejects forced-refspec + prefix in --sha" '[ "$rc" -eq 2 ]'

run_rel --source-repo "$src_repo" --cache-dir "$src_repo/nested-cache"
check "refuses --cache-dir inside --source-repo" '[ "$rc" -eq 1 ]'

# 2. Dry run (using a relative --source-repo path to verify canonicalization)
rel_src=$(python3 -c 'import os, sys; print(os.path.relpath(sys.argv[1], os.getcwd()))' "$src_repo")
run_rel --dry-run --source-repo "$rel_src" --cache-dir "$cache_dir" --out-dir "$tmp/dry-out" --targets "$host_target"
check "dry-run exits 0 with relative --source-repo" '[ "$rc" -eq 0 ]'
check "dry-run resolves exact commit and first-parent build version from commit Cargo.toml" \
  'printf "%s" "$out" | grep -q "sha=$fixture_sha tag=v0.1.1-$fixture_short8 version=0.1.1 "'
check "dry-run does not invoke cargo" '[ ! -s "$log_file" ]'

# Missing remote/local ref must fail closed (never silently build default branch).
run_rel --dry-run --source-repo "$src_repo" --sha "refs/heads/no-such-branch" --cache-dir "$cache_dir" --targets "$host_target"
check "missing --sha ref fails closed" '[ "$rc" -eq 1 ]'

# 3. Full fast build (dual-arch when on x86_64, single-arch otherwise)
if [ "$host_target" = "linux/x86_64" ]; then
  build_targets="linux/x86_64,linux/aarch64"
else
  build_targets="$host_target"
fi

out_fast="$tmp/out-fast"
set +e
out=$(GH_TOKEN="ghp_should_not_leak_to_builds" AWS_PROFILE="prod-secret" \
  AWS_WEB_IDENTITY_TOKEN_FILE="/tmp/fake-aws-token" \
  SPAWN_SERVE_DATABASE_URL="postgres://secret@localhost/serve" \
  SPAWN_TEST_DATABASE_URL="postgres://secret@localhost/db" \
  HTTPS_PROXY="http://user:httpssecret@proxy.invalid:8080" \
  CARGO_HTTP_PROXY="http://user:cargoproxysecret@proxy.invalid:8080" \
  CARGO_REGISTRIES_CORP_INDEX="https://user:regsecret@registry.invalid/index" \
  CARGO_REGISTRIES_COOKIE_INDEX="https://registry.example/index?contact=ops@example.com" \
  CARGO_API_KEY="apikeysecret" \
  XDG_PRIVATE_KEY="privkeysecret" \
  RUSTFLAGS="https://user:rustflagsecret@evil.invalid/flag" \
  PATH="$fake_bin:$PATH" "$release_sh" \
  --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_fast" \
  --mode fast --targets "$build_targets" --jobs 16 --offline 2>&1)
rc=$?
set -e
check "fast build exits 0 (including non-executable 0644 web-install.sh and historical commit without manifest script)" '[ "$rc" -eq 0 ]'
check "fast build passes explicit --target, incremental=1, lto=off, cgu=64, strip=symbols, build_sha" \
  'grep -q "target=$host_triple jobs=.* incr=1 lto=off cgu=64 strip=symbols sha=$fixture_short12 ver=0.1.1 " "$log_file"'
check "fast build reports the derived tag and build version" \
  'printf "%s" "$out" | grep -q "done: tag=v0.1.1-$fixture_short8 version=0.1.1 "'
check "fast build strips secrets/credentialed proxies/userinfo RUSTFLAGS while preserving clean COOKIE registry with query @" \
  'grep -q "gh_token= cargo_proxy= https_proxy= reg_idx= cookie_idx=https://registry.example/index?contact=ops@example.com cargo_apikey= xdg_privkey= fd9=no" "$log_file" && grep -q "spawn_exec gh_token= aws_profile= test_db= " "$log_file" && ! grep -q "ghp_should_not_leak\|prod-secret\|httpssecret\|cargoproxysecret\|regsecret\|apikeysecret\|privkeysecret\|rustflagsecret" "$log_file"'
check "web build runs through web-install.sh with pnpm-workspace.yaml" \
  'grep -q "pnpm .*workspace=yes gh_token= args=install --frozen-lockfile --offline --ignore-scripts" "$log_file"'
check "fast build enables bundled lld on native target" \
  'grep -q "target=$host_triple.*-fuse-ld=lld" "$log_file"'
check "feature-coverage.json pins scanned_at_ms to deterministic commit timestamp" \
  '[ "$(jq -r ".report.scanned_at_ms" "$out_fast/${host_target//\//-}/feature-coverage.json")" = "$fixture_commit_ms" ]'
check "fast build stages verified primary SHA256SUMS" \
  '(cd "$out_fast/${host_target//\//-}" && sha256sum -c --strict SHA256SUMS >/dev/null 2>&1)'

if [ "$host_target" = "linux/x86_64" ]; then
  check "dual-arch passes zigcc cross compiler for aarch64" \
    'grep -q "target=aarch64-unknown-linux-gnu.*cc_arm=$fake_bin/aarch64-linux-gnu-zigcc" "$log_file"'
  check "dual-arch produces verified spawn-linux-aarch64.tar.gz and SHA256SUMS.aarch64" \
    '[ -f "$out_fast/spawn-linux-aarch64.tar.gz" ] && (cd "$out_fast" && sha256sum -c --strict SHA256SUMS.aarch64 >/dev/null 2>&1)'
  check "dual-arch shares byte-identical web.tar.gz and feature JSONs" \
    'cmp -s "$out_fast/linux-x86_64/web.tar.gz" "$out_fast/linux-aarch64/web.tar.gz" && cmp -s "$out_fast/linux-x86_64/feature-coverage.json" "$out_fast/linux-aarch64/feature-coverage.json"'
fi

# 4. Determinism: rebuilding the exact same commit in strict mode produces
# byte-identical feature-coverage.json, SHA256SUMS, and arm64 tarball.
out_strict_1="$tmp/out-strict-1"
out_strict_2="$tmp/out-strict-2"
: > "$log_file"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_strict_1" \
  --mode strict --targets "$build_targets" --jobs 8 --offline
check "strict build 1 exits 0" '[ "$rc" -eq 0 ]'
check "strict mode disables incremental and omits lto/cgu overrides" \
  'grep -q "incr=0 lto= cgu= strip= sha=$fixture_short12" "$log_file"'

run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_strict_2" \
  --mode strict --targets "$build_targets" --jobs 8 --offline
check "strict build 2 exits 0" '[ "$rc" -eq 0 ]'
check "strict rebuild produces byte-identical feature-coverage.json and SHA256SUMS" \
  'cmp -s "$out_strict_1/${host_target//\//-}/feature-coverage.json" "$out_strict_2/${host_target//\//-}/feature-coverage.json" && cmp -s "$out_strict_1/${host_target//\//-}/SHA256SUMS" "$out_strict_2/${host_target//\//-}/SHA256SUMS"'
if [ "$host_target" = "linux/x86_64" ]; then
  check "strict rebuild produces byte-identical spawn-linux-aarch64.tar.gz and SHA256SUMS.aarch64" \
    'cmp -s "$out_strict_1/spawn-linux-aarch64.tar.gz" "$out_strict_2/spawn-linux-aarch64.tar.gz" && cmp -s "$out_strict_1/SHA256SUMS.aarch64" "$out_strict_2/SHA256SUMS.aarch64"'
fi

# 5. Advancing HEAD (same web/ tree) hits web cache and resolves the new commit.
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
set +e
out=$(RUSTFLAGS="-C debuginfo=0" PATH="$fake_bin:$PATH" "$release_sh" \
  --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_warm" \
  --mode fast --targets "$host_target" --jobs 8 --offline 2>&1)
rc=$?
set -e
check "warm run exits 0 and reports web_hit=1" '[ "$rc" -eq 0 ] && printf "%s" "$out" | grep -q "web_hit=1"'
check "warm run preserves clean inherited RUSTFLAGS alongside bundled lld" \
  'grep -q "rustflags=-C debuginfo=0 -C link-arg=-fuse-ld=lld" "$log_file"'
check "warm run resolves advancing HEAD commit instead of stale cache HEAD" \
  'grep -q "sha=$fixture_short12_2 ver=0.1.2 " "$log_file"'
run_rel --dry-run --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/dry-out-2" --targets "$host_target"
check "next first-parent commit increments the build version monotonically" \
  '[ "$rc" -eq 0 ] && printf "%s" "$out" | grep -q "sha=$fixture_sha2 tag=v0.1.2-${fixture_sha2:0:8} version=0.1.2 "'
check "warm run skips pnpm on cached web tree" '! grep -q "^pnpm " "$log_file"'
check "warm run still executes liveTopics contract test" 'grep -q "^node gh_token= args=--test test/liveTopics.test.ts" "$log_file"'

# 6. Broken web cache (.complete without dist/index.html) and broken web-deps
# (.complete without tsc/vite binaries) both self-heal cleanly.
web_tree_sha=$(git -C "$src_repo" rev-parse "${fixture_sha2}:web")
rm -f "$cache_dir/web-cache/$web_tree_sha/dist/index.html"
rm -f "$cache_dir"/web-deps/*/node_modules/.bin/tsc
: > "$log_file"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-heal" \
  --mode fast --targets "$host_target" --jobs 8 --offline
check "broken web cache and broken web-deps self-heal on rebuild" \
  '[ "$rc" -eq 0 ] && [ -f "$cache_dir/web-cache/$web_tree_sha/dist/index.html" ] && grep -q "^pnpm " "$log_file"'

# 6b. Reusing --out-dir from dual-arch for single-arch removes stale secondary outputs.
if [ "$host_target" = "linux/x86_64" ]; then
  run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_fast" \
    --mode fast --targets "linux/x86_64" --jobs 8 --offline
  check "reusing --out-dir for x86-only clears stale aarch64 outputs" \
    '[ "$rc" -eq 0 ] && [ -d "$out_fast/linux-x86_64" ] && [ ! -e "$out_fast/linux-aarch64" ] && [ ! -e "$out_fast/spawn-linux-aarch64.tar.gz" ] && [ ! -e "$out_fast/SHA256SUMS.aarch64" ]'
fi

# 7. Atomic draft publish + --no-proxy + tag-commit verification + pre-existing tag & API error checks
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
check "explicit --tag passes its version to cargo" 'grep -q "^cargo .* ver=0.1.0 " "$log_file"'
check "--no-proxy clears HTTP_PROXY and reserves tag atomically before draft create + final publish" \
  'grep -q "^gh proxy= args=api -X POST repos/thinkseek/spawn/git/refs" "$log_file" && grep -q "^gh proxy= args=release create v0.1.0-testpub --draft --verify-tag" "$log_file" && grep -q "^gh proxy= args=release edit v0.1.0-testpub --repo thinkseek/spawn --draft=false" "$log_file" && [ "$(cat "$gh_state/releases/v0.1.0-testpub/draft.state")" = "false" ]'
check "publish uploads canonical 8 x86_64 assets" \
  '[ -f "$gh_state/releases/v0.1.0-testpub/SHA256SUMS" ] && [ -f "$gh_state/releases/v0.1.0-testpub/spawn" ] && [ -f "$gh_state/releases/v0.1.0-testpub/web.tar.gz" ]'
check "publish notes contain zero Co-Authored-By trailers" \
  '! grep -qi "Co-Authored-By" "$gh_state/releases/v0.1.0-testpub/meta.txt"'
if [ "$host_target" = "linux/x86_64" ]; then
  check "dual-arch publish uploads and verifies SHA256SUMS.aarch64" \
    '[ -f "$gh_state/releases/v0.1.0-testpub/spawn-linux-aarch64.tar.gz" ] && [ -f "$gh_state/releases/v0.1.0-testpub/SHA256SUMS.aarch64" ] && grep -q "release download v0.1.0-testpub .*SHA256SUMS.aarch64" "$log_file"'
fi

# Pre-existing Release refused before cargo.
: > "$log_file"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-dup" \
  --mode fast --targets "$host_target" --publish --repo "thinkseek/spawn" --tag "v0.1.0-testpub"
check "publish refuses pre-existing release before running cargo" '[ "$rc" -eq 1 ] && ! grep -q "^cargo " "$log_file"'

# Pre-existing Git tag WITHOUT a GitHub release is ALSO refused before cargo.
printf '%s' "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" > "$gh_state/tags/v0.1.0-orphan-tag"
: > "$log_file"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-orphan" \
  --mode fast --targets "$host_target" --publish --repo "thinkseek/spawn" --tag "v0.1.0-orphan-tag"
check "publish refuses pre-existing remote Git tag without release before cargo" \
  '[ "$rc" -eq 1 ] && ! grep -q "^cargo " "$log_file"'

# Non-404 API error during preflight fails closed before cargo.
: > "$log_file"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-apierr" \
  --mode fast --targets "$host_target" --publish --repo "thinkseek/spawn" --tag "v0.1.0-api-500"
check "publish fails closed on non-404 tag API error before cargo" \
  '[ "$rc" -eq 1 ] && ! grep -q "^cargo " "$log_file"'

# 8. Reaper regression: kills reparented SIGTERM-ignoring worker descendants
# while refusing to signal an unrelated process whose PID matches a stale
# starttime or bare PID.
reaper_py="$tmp/reaper.py"
python3 - "$release_sh" "$reaper_py" <<'PYEOF'
import pathlib, re, sys
src = pathlib.Path(sys.argv[1]).read_text()
m = re.search(r"reap_worker_trees\(\).*?<<'PYEOF' \|\| true\n(.*?)\nPYEOF", src, re.S)
assert m, "reap_worker_trees python block not found"
pathlib.Path(sys.argv[2]).write_text(m.group(1) + "\n")
PYEOF

sleep 60 &
decoy_pid=$!
REAPER_TEST_PIDS+=("$decoy_pid")

reaper_tok="spawn-rel-test-$$"
gc_pid_file="$tmp/gc.pid"
SPAWN_RELEASE_WORKER_TOKEN="$reaper_tok" bash -c '
  (
    trap "" TERM
    printf "%s" "$BASHPID" > "$1"
    exec sleep 60
  ) &
' _ "$gc_pid_file"
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  [ -s "$gc_pid_file" ] && break
  sleep 0.05
done
gc_pid=$(cat "$gc_pid_file")
REAPER_TEST_PIDS+=("$gc_pid")

is_live_pid() {
  local pid=$1 stat_line rest
  kill -0 "$pid" 2>/dev/null || return 1
  [ -r "/proc/$pid/stat" ] || return 1
  IFS= read -r stat_line < "/proc/$pid/stat" 2>/dev/null || return 1
  rest=${stat_line##*') '}
  case "$rest" in
    Z* | X* | x*) return 1 ;;
  esac
  return 0
}

python3 "$reaper_py" "$reaper_tok" "${decoy_pid}:999999999999" "$decoy_pid"
check "reaper SIGKILLs reparented SIGTERM-ignoring worker descendant" '! is_live_pid "$gc_pid"'
check "reaper spares unrelated process on mismatched starttime or bare PID" 'is_live_pid "$decoy_pid"'
kill -9 "$decoy_pid" 2>/dev/null || true
wait "$decoy_pid" 2>/dev/null || true

printf '\ntest-release-spawn: %d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
