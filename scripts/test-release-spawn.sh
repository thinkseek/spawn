#!/usr/bin/env bash
# Offline contract suite for scripts/release-spawn.sh (zero network, zero real cargo).
set -euo pipefail

if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "test-release-spawn: bash >= 4.4 is required" >&2; exit 1
fi
[ "$(uname -s)" = "Linux" ] || { echo "test-release-spawn: skipping on $(uname -s)"; exit 0; }

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
release_sh="$script_dir/release-spawn.sh"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/test-release-spawn.XXXXXX")
REAPER_TEST_PIDS=()
cleanup() {
  local p
  for p in "${REAPER_TEST_PIDS[@]:-}"; do [ -n "$p" ] && kill -9 "$p" 2>/dev/null || true; done
  python3 -I -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$tmp"
}
trap cleanup EXIT

pass=0; fail=0; out=""; rc=0
assert() {
  local msg=$1; shift
  if "$@"; then printf 'ok   %s\n' "$msg"; pass=$((pass + 1))
  else printf 'FAIL %s\n' "$msg"; [ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/     | /'; fail=$((fail + 1)); fi
}
run_rel() { set +e; out=$(PATH="$fake_bin:$PATH" "$release_sh" "$@" 2>&1); rc=$?; set -e; }

# 1. Fixture repo (0644 scripts/web-install.sh, no fleet-build-manifest.sh)
src_repo="$tmp/src-repo"
mkdir -p "$src_repo/scripts" "$src_repo/docs/feature-map" "$src_repo/web/test"
cp "$script_dir/web-install.sh" "$src_repo/scripts/web-install.sh"; chmod 0644 "$src_repo/scripts/web-install.sh"
printf '[workspace]\nmembers = []\n[workspace.package]\nversion = "0.1.0"\n' >"$src_repo/Cargo.toml"
printf '{"schema_version":1,"initiative_id":"test-init","boundary":{"project_name":"spawn-test","description":"fixture","included_categories":["code"],"exclusions":[]},"features":[{"id":"cap-a","title":"Capability A","kind":"capability","summary":"fixture","files":["Cargo.toml"]}]}\n' >"$src_repo/docs/feature-map/registry.json"
printf '{"name":"spawn-web","private":true,"version":"0.1.0","type":"module","scripts":{"build":"vite build"}}\n' >"$src_repo/web/package.json"
printf 'lockfileVersion: 9.0\n' >"$src_repo/web/pnpm-lock.yaml"
printf 'minimumReleaseAgeExclude:\n  - tailwindcss@4.3.4\n' >"$src_repo/web/pnpm-workspace.yaml"
printf 'export default {};\n' >"$src_repo/web/vite.config.ts"
printf '// contract fixture\n' >"$src_repo/web/test/liveTopics.test.ts"
(
  cd "$src_repo"
  git init -q -b main && git config user.name Test && git config user.email test@example.invalid && git add .
  GIT_COMMITTER_DATE="2026-12-05T10:00:00Z" GIT_AUTHOR_DATE="2026-12-05T10:00:00Z" git commit -q -m "fixture initial commit"
)
fixture_sha=$(git -C "$src_repo" rev-parse HEAD)
fixture_short12=${fixture_sha:0:12}; fixture_short8=${fixture_sha:0:8}
fixture_commit_ms=$(( $(git -C "$src_repo" show -s --format=%ct "$fixture_sha") * 1000 ))

# 2. Fake toolchain, host-arch ELF wrapper, synth ELF generator, fake cargo/pnpm/node/gh
fake_bin="$tmp/fake-bin"; fake_sysroot="$tmp/fake-sysroot"; log_file="$tmp/invocations.log"
case "$(uname -m)" in
  x86_64|amd64) host_triple=x86_64-unknown-linux-gnu; host_target=linux/x86_64; host_em=62 ;;
  aarch64|arm64) host_triple=aarch64-unknown-linux-gnu; host_target=linux/aarch64; host_em=183 ;;
  *) echo "unsupported arch"; exit 1 ;;
esac
mkdir -p "$fake_bin" "$fake_sysroot/lib/rustlib/$host_triple/bin/gcc-ld" "$fake_sysroot/lib/rustlib/aarch64-unknown-linux-gnu/lib" "$fake_sysroot/lib/rustlib/x86_64-unknown-linux-gnu/lib"
printf '#!/bin/sh\nexit 0\n' >"$fake_sysroot/lib/rustlib/$host_triple/bin/gcc-ld/ld.lld"
chmod 0755 "$fake_sysroot/lib/rustlib/$host_triple/bin/gcc-ld/ld.lld"

mock_spawn_sh="$tmp/mock-spawn-impl.sh"
cat >"$mock_spawn_sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
printf 'spawn_exec gh_token=%s aws_profile=%s test_db=%s args=%s\n' "\${GH_TOKEN:-}" "\${AWS_PROFILE:-}" "\${SPAWN_TEST_DATABASE_URL:-}" "\$*" >>"$log_file"
[ "\${1-}" = --version ] && { echo "spawn 0.1.0"; exit 0; }
cmd="\${1-} \${2-}"; shift 2 || true; reg="" out_f=""
while [ "\$#" -gt 0 ]; do case "\$1" in --registry) reg=\$2; shift 2 ;; --out) out_f=\$2; shift 2 ;; *) shift ;; esac; done
hs=\$(git rev-parse HEAD); rs=\$(sha256sum "\$reg" | cut -d' ' -f1)
case "\$cmd" in
  "features scan")
    ms=\$(python3 -I -c 'import time; print(int(time.time()*1000))')
    printf '{"root":".","registry_path":"docs/feature-map/registry.json","registry_writable":false,"read_only_reason":"release snapshot","snapshot_head":"%s","registry_sha256":"%s","report":{"schema_version":1,"scanned_at_ms":%s,"initiative_id":"test-init","boundary":{"project_name":"spawn-test","description":"fixture","included_categories":["code"],"exclusions":[]},"counts":{"total_seen":1,"in_scope":1,"covered":1,"unassociated_wild":0,"stale_references":0,"explicit_exclusions":0,"multi_feature_files":0,"orphan_features":0,"invalid_relations":0},"unassociated_files":[],"stale_references":[],"excluded_files":[],"bidirectional_index":{"feature_to_files":{"cap-a":["Cargo.toml"]},"file_to_features":{"Cargo.toml":["cap-a"]}},"consistency":{"orphan_features":[],"dangling_relations":[],"self_links":[],"cycle_errors":[],"duplicate_feature_ids":[],"invalid_paths":[]}},"features":[{"id":"cap-a","title":"Capability A","kind":"capability","parent":null,"summary":"fixture","status_note":null,"file_count":1}]}\n' "\$hs" "\$rs" "\$ms" >"\$out_f" ;;
  "features landings")
    printf '{"cards":{"cap-a":[{"at_ms":1,"pr":null,"sha":"%s"}]},"deliverables":{"cap-a":["Cargo.toml"]},"head":"%s","registry_sha256":"%s","schema_version":1}\n' "\$hs" "\$hs" "\$rs" >"\$out_f" ;;
  "features truth")
    printf '{"schema_version":1,"project":"spawn-test","today":"1970-01-01","counts":{"by_code":{}},"findings":[],"purity":{"clean":true,"counts":{}},"graph":{"units":1,"files":1,"edges":0},"production_tree":{"excluded_test_edges":0},"snapshot_head":"%s","registry_sha256":"%s"}\n' "\$hs" "\$rs" >"\$out_f" ;;
  *) exit 1 ;;
esac
EOF
chmod 0755 "$mock_spawn_sh"

host_elf="$tmp/host-spawn-elf"
cat >"$tmp/stub.c" <<EOF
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
cc -O2 "$tmp/stub.c" -o "$host_elf"

write_elf="$tmp/write_elf.py"
printf 'import struct, sys\np, em, t = sys.argv[1], int(sys.argv[2]), sys.argv[3].encode()\nopen(p, "wb").write(b"\\x7fELF" + bytes([2,1,1,0]) + b"\\0"*8 + struct.pack("<HHI",3,em,1) + b"\\0"*40 + t + b"\\n")\n' >"$write_elf"

printf '#!/bin/sh\n[ "${1-}" = --print ] && [ "${2-}" = sysroot ] && { printf "%%s\\n" "%s"; exit 0; }\nprintf "rustc 1.95.0\\n"\n' "$fake_sysroot" >"$fake_bin/rustc"
printf '#!/bin/sh\nexit 0\n' >"$fake_bin/aarch64-linux-gnu-zigcc"
cp "$fake_bin/aarch64-linux-gnu-zigcc" "$fake_bin/aarch64-linux-gnu-zigar"
printf '#!/bin/sh\nprintf "node gh_token=%%s args=%%s\\n" "${GH_TOKEN:-}" "$*" >>"%s"\n' "$log_file" >"$fake_bin/node"
cat >"$fake_bin/pnpm" <<EOF
#!/bin/sh
set -eu
printf 'pnpm pwd=%s workspace=%s gh_token=%s args=%s\n' "\$PWD" "\$( [ -f pnpm-workspace.yaml ] && echo yes || echo no )" "\${GH_TOKEN:-}" "\$*" >>"$log_file"
mkdir -p node_modules/.bin node_modules/.pnpm && cp pnpm-lock.yaml node_modules/.pnpm/lock.yaml
printf '#!/bin/sh\nexit 0\n' >node_modules/.bin/tsc
cat >node_modules/.bin/vite <<'V'
#!/bin/sh
out=dist
while [ "\$#" -gt 0 ]; do [ "\$1" = --outDir ] && { out=\$2; shift 2; } || shift; done
printf 'vite build_head=%s args=%s\n' "\${SPAWN_BUILD_HEAD:-}" "$*" >>"$log_file"
mkdir -p "\$out/assets"; printf '<!doctype html><title>spawn</title>\n' >"\$out/index.html"; printf 'console.log("ok");\n' >"\$out/assets/app.js"
V
chmod 0755 node_modules/.bin/tsc node_modules/.bin/vite
EOF
cat >"$fake_bin/cargo" <<EOF
#!/bin/sh
set -eu
target="" prev=""
for a in "\$@"; do [ "\$prev" = --target ] && target=\$a; prev=\$a; done
fd9=no; [ -e /proc/self/fd/9 ] && fd9=yes
printf 'cargo target=%s jobs=%s incr=%s lto=%s cgu=%s strip=%s sha=%s ver=%s gh_token=%s cargo_proxy=%s https_proxy=%s reg_idx=%s cookie_idx=%s cargo_apikey=%s xdg_privkey=%s fd9=%s rustflags=%s cc_arm=%s\n' \
  "\${target:-missing}" "\${CARGO_BUILD_JOBS:-}" "\${CARGO_INCREMENTAL:-}" "\${CARGO_PROFILE_RELEASE_LTO:-}" "\${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-}" "\${CARGO_PROFILE_RELEASE_STRIP:-}" \
  "\${SPAWN_BUILD_SHA:-}" "\${SPAWN_BUILD_VERSION:-}" "\${GH_TOKEN:-}" "\${CARGO_HTTP_PROXY:-}" "\${HTTPS_PROXY:-}" "\${CARGO_REGISTRIES_CORP_INDEX:-}" \
  "\${CARGO_REGISTRIES_COOKIE_INDEX:-}" "\${CARGO_API_KEY:-}" "\${XDG_PRIVATE_KEY:-}" "\$fd9" "\${RUSTFLAGS:-}" "\${CC_aarch64_unknown_linux_gnu:-}" >>"$log_file"
od="\$CARGO_TARGET_DIR/\$target/release"; mkdir -p "\$od"
if [ "\$target" = "$host_triple" ]; then
  cp "$host_elf" "\$od/spawn"
  python3 -I "$write_elf" "\$od/spawn-hc" "$host_em" "hc-\${SPAWN_BUILD_SHA:-}"
  python3 -I "$write_elf" "\$od/spawn-node-gateway" "$host_em" "gw-\${SPAWN_BUILD_SHA:-}"
else
  for b in spawn spawn-hc spawn-node-gateway; do python3 -I "$write_elf" "\$od/\$b" 183 "arm-\$b-\${SPAWN_BUILD_SHA:-}"; done
fi
chmod 0755 "\$od/spawn" "\$od/spawn-hc" "\$od/spawn-node-gateway"
EOF

gh_state="$tmp/gh-state"; mkdir -p "$gh_state/tags" "$gh_state/releases"
cat >"$fake_bin/gh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
printf 'gh proxy=%s args=%s\n' "\${HTTP_PROXY:-}" "\$*" >>"$log_file"
case "\${1-} \${2-}" in
  api\ *)
    shift; m=GET p="" rv="" sv=""
    while [ "\$#" -gt 0 ]; do case "\$1" in -X) m=\$2; shift 2 ;; -f) case "\$2" in ref=*) rv=\${2#ref=} ;; sha=*) sv=\${2#sha=} ;; esac; shift 2 ;; *) p=\$1; shift ;; esac; done
    if [ "\$m" = POST ] && [[ "\$p" == repos/*/git/refs ]]; then
      t=\${rv#refs/tags/}; [ -f "$gh_state/tags/\$t" ] && { echo "HTTP 422" >&2; exit 1; }
      printf '%s' "\$sv" >"$gh_state/tags/\$t"; printf '{"ref":"%s","object":{"type":"commit","sha":"%s"}}\n' "\$rv" "\$sv"; exit 0
    fi
    if [[ "\$p" == repos/*/git/ref/tags/* ]]; then
      t=\${p##*/}; [ "\$t" = v0.1.0-api-500 ] && { echo "HTTP 500" >&2; exit 1; }
      [ -f "$gh_state/tags/\$t" ] && { printf '{"ref":"refs/tags/%s","object":{"type":"commit","sha":"%s"}}\n' "\$t" "\$(cat "$gh_state/tags/\$t")"; exit 0; }
      echo "HTTP 404" >&2; exit 1
    fi; exit 1 ;;
  "release view") [ -d "$gh_state/releases/\$3" ] && exit 0 || { echo "release not found" >&2; exit 1; } ;;
  "release create")
    t=\$3; mkdir -p "$gh_state/releases/\$t"; dr=false vt=false; shift 3
    while [ "\$#" -gt 0 ]; do case "\$1" in --draft) dr=true; shift ;; --verify-tag) vt=true; shift ;; --target|--repo|--title|--notes) printf '%s=%s\n' "\$1" "\$2" >>"$gh_state/releases/\$t/meta.txt"; shift 2 ;; *) cp "\$1" "$gh_state/releases/\$t/\$(basename "\$1")"; shift ;; esac; done
    [ "\$vt" = true ] && [ ! -f "$gh_state/tags/\$t" ] && { echo "no tag" >&2; exit 1; }
    printf '%s' "\$dr" >"$gh_state/releases/\$t/draft.state" ;;
  "release edit")
    t=\$3; shift 3
    while [ "\$#" -gt 0 ]; do case "\$1" in --draft=false) printf false >"$gh_state/releases/\$t/draft.state"; shift ;; --repo) shift 2 ;; *) shift ;; esac; done ;;
  "release download")
    t=\$3 d=. pat=""; shift 3
    while [ "\$#" -gt 0 ]; do case "\$1" in -p) pat=\$2; shift 2 ;; -D) d=\$2; shift 2 ;; --repo) shift 2 ;; *) shift ;; esac; done
    cp "$gh_state/releases/\$t/\$pat" "\$d/\$pat" ;;
  *) exit 1 ;;
esac
EOF
chmod 0755 "$fake_bin/rustc" "$fake_bin/aarch64-linux-gnu-zigcc" "$fake_bin/aarch64-linux-gnu-zigar" "$fake_bin/node" "$fake_bin/pnpm" "$fake_bin/cargo" "$fake_bin/gh"

cache_dir="$tmp/cache"

# 3. Argument, credential-URL, and safety boundary checks
check_rej() { local lbl=$1 want=$2; shift 2; run_rel "$@"; assert "$lbl (rc=$want)" test "$rc" -eq "$want"; }
check_rej "invalid --mode" 2 --mode bogus --source-repo "$src_repo" --cache-dir "$cache_dir"
check_rej "path-traversal --tag" 2 --tag "../escape" --source-repo "$src_repo" --cache-dir "$cache_dir"
check_rej "duplicate --targets" 2 --targets "linux/x86_64,linux/x86_64" --source-repo "$src_repo" --cache-dir "$cache_dir"
check_rej "option-shaped --sha" 2 --sha "--all" --source-repo "$src_repo" --cache-dir "$cache_dir"
check_rej "wildcard --sha" 2 --sha "refs/heads/*" --source-repo "$src_repo" --cache-dir "$cache_dir"
check_rej "refspec --sha" 2 --sha "HEAD:refs/heads/foo" --source-repo "$src_repo" --cache-dir "$cache_dir"
check_rej "forced + --sha" 2 --sha "+HEAD" --source-repo "$src_repo" --cache-dir "$cache_dir"
check_rej "--cache-dir inside --source-repo" 1 --source-repo "$src_repo" --cache-dir "$src_repo/nested-cache"
check_rej "missing --sha ref" 1 --dry-run --source-repo "$src_repo" --sha "refs/heads/no-such-branch" --cache-dir "$cache_dir" --targets "$host_target"

run_rel --source-repo "https://user:secret@github.com/thinkseek/spawn.git" --cache-dir "$cache_dir"
assert "credential-URL refused without echo" bash -c '[ "$1" -eq 1 ] && ! grep -q "secret" <<<"$2"' _ "$rc" "$out"
run_rel --source-repo "https://github.com/thinkseek/spawn.git?token=a'b_secret_tail" --cache-dir "$cache_dir"
assert "query-URL refused without echo" bash -c '[ "$1" -eq 1 ] && ! grep -q "secret_tail" <<<"$2"' _ "$rc" "$out"

# 4. Dry-run with relative --source-repo
rel_src=$(python3 -I -c 'import os,sys; print(os.path.relpath(sys.argv[1], os.getcwd()))' "$src_repo")
run_rel --dry-run --source-repo "$rel_src" --cache-dir "$cache_dir" --out-dir "$tmp/dry-out" --targets "$host_target"
assert "dry-run resolves commit & version, no cargo" bash -c '[ "$1" -eq 0 ] && grep -q "sha=$3 tag=v0.1.1-$4 version=0.1.1 " <<<"$2" && [ ! -s "$5" ]' _ "$rc" "$out" "$fixture_sha" "$fixture_short8" "$log_file"

# 5. Fast build (dual-arch on x86_64): env scrubbing, lld, web-install, deterministic scanned_at_ms
build_targets="$host_target"; [ "$host_target" = linux/x86_64 ] && build_targets="linux/x86_64,linux/aarch64"
out_fast="$tmp/out-fast"
set +e
out=$(GH_TOKEN="ghp_should_not_leak_to_builds" AWS_PROFILE="prod-secret" AWS_WEB_IDENTITY_TOKEN_FILE="/tmp/fake" \
  SPAWN_SERVE_DATABASE_URL="postgres://secret@localhost/s" SPAWN_TEST_DATABASE_URL="postgres://secret@localhost/db" \
  HTTPS_PROXY="http://user:httpssecret@proxy.invalid:8080" CARGO_HTTP_PROXY="http://user:cargoproxysecret@proxy.invalid:8080" \
  CARGO_REGISTRIES_CORP_INDEX="https://user:regsecret@registry.invalid/index" \
  CARGO_REGISTRIES_COOKIE_INDEX="https://registry.example/index?contact=ops@example.com" \
  CARGO_API_KEY="apikeysecret" XDG_PRIVATE_KEY="privkeysecret" RUSTFLAGS="https://user:rustflagsecret@evil.invalid/flag" \
  PATH="$fake_bin:$PATH" "$release_sh" --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_fast" \
  --mode fast --targets "$build_targets" --jobs 16 --offline 2>&1)
rc=$?; set -e
assert "fast build ok & reports tag/version" bash -c '[ "$1" -eq 0 ] && grep -q "done: tag=v0.1.1-$3 version=0.1.1 " <<<"$2"' _ "$rc" "$out" "$fixture_short8"
assert "fast build cargo flags, lld & env scrubbing" bash -c '
  grep -q "target=$1 jobs=.* incr=1 lto=off cgu=64 strip=symbols sha=$2 ver=0.1.1 " "$3" \
  && grep -q "gh_token= cargo_proxy= https_proxy= reg_idx= cookie_idx=https://registry.example/index?contact=ops@example.com cargo_apikey= xdg_privkey= fd9=no" "$3" \
  && grep -q "spawn_exec gh_token= aws_profile= test_db= " "$3" \
  && ! grep -Eq "ghp_should_not_leak|prod-secret|httpssecret|cargoproxysecret|regsecret|apikeysecret|privkeysecret|rustflagsecret" "$3" \
  && grep -q "pnpm .*workspace=yes gh_token= args=install --frozen-lockfile --offline --ignore-scripts" "$3" \
  && grep -q "target=$1.*-fuse-ld=lld" "$3"
' _ "$host_triple" "$fixture_short12" "$log_file"
assert "fast build deterministic scanned_at_ms & SHA256SUMS" bash -c '
  [ "$(jq -r .report.scanned_at_ms "$1/feature-coverage.json")" = "$2" ] && (cd "$1" && sha256sum -c --strict SHA256SUMS >/dev/null 2>&1)
' _ "$out_fast/${host_target//\//-}" "$fixture_commit_ms"
if [ "$host_target" = linux/x86_64 ]; then
  assert "dual-arch zigcc, arm64 tarball & shared web/coverage" bash -c '
    grep -q "target=aarch64-unknown-linux-gnu.*cc_arm=$1/aarch64-linux-gnu-zigcc" "$2" \
    && [ -f "$3/spawn-linux-aarch64.tar.gz" ] && (cd "$3" && sha256sum -c --strict SHA256SUMS.aarch64 >/dev/null 2>&1) \
    && cmp -s "$3/linux-x86_64/web.tar.gz" "$3/linux-aarch64/web.tar.gz" && cmp -s "$3/linux-x86_64/feature-coverage.json" "$3/linux-aarch64/feature-coverage.json"
  ' _ "$fake_bin" "$log_file" "$out_fast"
fi

# 6. Strict mode determinism
out_s1="$tmp/out-strict-1"; out_s2="$tmp/out-strict-2"; : >"$log_file"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_s1" --mode strict --targets "$build_targets" --jobs 8 --offline
assert "strict build 1 flags" bash -c '[ "$1" -eq 0 ] && grep -q "incr=0 lto= cgu= strip= sha=$2" "$3"' _ "$rc" "$fixture_short12" "$log_file"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_s2" --mode strict --targets "$build_targets" --jobs 8 --offline
assert "strict rebuild byte-identical" bash -c '
  [ "$1" -eq 0 ] && cmp -s "$2/$4/feature-coverage.json" "$3/$4/feature-coverage.json" && cmp -s "$2/$4/SHA256SUMS" "$3/$4/SHA256SUMS" \
  && { [ "$4" != linux-x86_64 ] || { cmp -s "$2/spawn-linux-aarch64.tar.gz" "$3/spawn-linux-aarch64.tar.gz" && cmp -s "$2/SHA256SUMS.aarch64" "$3/SHA256SUMS.aarch64"; }; }
' _ "$rc" "$out_s1" "$out_s2" "${host_target//\//-}"

# 7. Advancing HEAD bakes a new SPAWN_BUILD_HEAD into web/dist, same-commit rebuild stays cached,
#    self-healing broken cache, stale dual-arch cleanup
printf '\n# second commit\n' >>"$src_repo/Cargo.toml"
(cd "$src_repo" && git add Cargo.toml && git commit -q -m "advance HEAD")
sha2=$(git -C "$src_repo" rev-parse HEAD); : >"$log_file"
set +e; out=$(RUSTFLAGS="-C debuginfo=0" PATH="$fake_bin:$PATH" "$release_sh" --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-warm" --mode fast --targets "$host_target" --jobs 8 --offline 2>&1); rc=$?; set -e
assert "new HEAD rebuilds web with its own build head, RUSTFLAGS preserved, liveTopics run, deps stay warm" bash -c '
  [ "$1" -eq 0 ] && grep -q "web_hit=0" <<<"$2" && grep -q "rustflags=-C debuginfo=0 -C link-arg=-fuse-ld=lld" "$3" \
  && grep -q "sha=${4:0:12} ver=0.1.2 " "$3" && grep -q "^vite build_head=$4 " "$3" \
  && ! grep -q "^pnpm " "$3" && grep -q "^node gh_token= args=--test test/liveTopics.test.ts" "$3"
' _ "$rc" "$out" "$log_file" "$sha2"
: >"$log_file"; out=$(RUSTFLAGS="-C debuginfo=0" PATH="$fake_bin:$PATH" "$release_sh" --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-warm" --mode fast --targets "$host_target" --jobs 8 --offline 2>&1); rc=$?
assert "same-commit rebuild reuses the web cache" bash -c '[ "$1" -eq 0 ] && grep -q "web_hit=1" <<<"$2" && ! grep -q "^vite " "$3"' _ "$rc" "$out" "$log_file"

wt_sha=$(git -C "$src_repo" rev-parse "${sha2}:web")
rm -f "$cache_dir/web-cache/$wt_sha-${sha2:0:12}/dist/index.html" "$cache_dir"/web-deps/*/node_modules/.bin/tsc; : >"$log_file"
run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-heal" --mode fast --targets "$host_target" --jobs 8 --offline
assert "broken web cache & deps self-heal" bash -c '[ "$1" -eq 0 ] && [ -f "$2/web-cache/${3}-${4:0:12}/dist/index.html" ] && grep -q "^pnpm " "$5"' _ "$rc" "$cache_dir" "$wt_sha" "$sha2" "$log_file"

if [ "$host_target" = linux/x86_64 ]; then
  run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$out_fast" --mode fast --targets linux/x86_64 --jobs 8 --offline
  assert "single-arch reuse clears stale aarch64 outputs" test "$rc" -eq 0 -a -d "$out_fast/linux-x86_64" -a ! -e "$out_fast/linux-aarch64" -a ! -e "$out_fast/SHA256SUMS.aarch64"
fi

# 8. Atomic draft publish + --no-proxy + duplicate/orphan-tag/API-500 preflight refusals
: >"$log_file"
set +e; out=$(HTTP_PROXY="http://127.0.0.1:18118" PATH="$fake_bin:$PATH" "$release_sh" --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-pub" --mode fast --targets "$build_targets" --jobs 8 --offline --publish --no-proxy --repo thinkseek/spawn --tag v0.1.0-testpub 2>&1); rc=$?; set -e
assert "atomic publish, --no-proxy, assets & zero Co-Authored-By" bash -c '
  [ "$1" -eq 0 ] && grep -q "^cargo .* ver=0.1.0 " "$2" \
  && grep -q "^gh proxy= args=api -X POST repos/thinkseek/spawn/git/refs" "$2" \
  && grep -q "^gh proxy= args=release create v0.1.0-testpub --draft --verify-tag" "$2" \
  && grep -q "^gh proxy= args=release edit v0.1.0-testpub --repo thinkseek/spawn --draft=false" "$2" \
  && [ "$(cat "$3/draft.state")" = false ] && [ -f "$3/SHA256SUMS" ] && [ -f "$3/spawn" ] && [ -f "$3/web.tar.gz" ] \
  && ! grep -qi "Co-Authored-By" "$3/meta.txt"
' _ "$rc" "$log_file" "$gh_state/releases/v0.1.0-testpub"

printf '%s' "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" >"$gh_state/tags/v0.1.0-orphan-tag"
for bad_tag in v0.1.0-testpub v0.1.0-orphan-tag v0.1.0-api-500; do
  : >"$log_file"
  run_rel --source-repo "$src_repo" --cache-dir "$cache_dir" --out-dir "$tmp/out-$bad_tag" --mode fast --targets "$host_target" --publish --repo thinkseek/spawn --tag "$bad_tag"
  assert "publish preflight refuses $bad_tag before cargo" bash -c '[ "$1" -eq 1 ] && ! grep -q "^cargo " "$2"' _ "$rc" "$log_file"
done

# 9. Reaper regression: kills reparented SIGTERM-ignoring worker, spares unrelated PID
reaper_py="$tmp/reaper.py"
python3 -I - "$release_sh" "$reaper_py" <<'PYEOF'
import pathlib, re, sys
m = re.search(r"reap_worker_trees\(\).*?<<'PYEOF' \|\| true\n(.*?)\nPYEOF", pathlib.Path(sys.argv[1]).read_text(), re.S)
assert m, "reap_worker_trees python block not found"
pathlib.Path(sys.argv[2]).write_text(m.group(1) + "\n")
PYEOF
sleep 60 & decoy_pid=$!; REAPER_TEST_PIDS+=("$decoy_pid")
reaper_tok="spawn-rel-test-$$"; gc_pid_file="$tmp/gc.pid"
SPAWN_RELEASE_WORKER_TOKEN="$reaper_tok" bash -c '(trap "" TERM; printf "%s" "$BASHPID" >"$1"; exec sleep 60) &' _ "$gc_pid_file"
for _ in $(seq 20); do [ -s "$gc_pid_file" ] && break; sleep 0.05; done
gc_pid=$(cat "$gc_pid_file"); REAPER_TEST_PIDS+=("$gc_pid")
is_live() { kill -0 "$1" 2>/dev/null && [ -r "/proc/$1/stat" ] && case "$(cat "/proc/$1/stat" 2>/dev/null)" in *') '[ZXx]*) return 1 ;; *) return 0 ;; esac; }
python3 -I "$reaper_py" "$reaper_tok" "${decoy_pid}:999999999999" "$decoy_pid"
assert "reaper kills reparented worker & spares decoy" bash -c '! kill -0 "$1" 2>/dev/null || case "$(cat "/proc/$1/stat" 2>/dev/null)" in *") "[ZXx]*) exit 0 ;; *) exit 1 ;; esac' _ "$gc_pid"
assert "reaper spares unrelated decoy PID" is_live "$decoy_pid"
kill -9 "$decoy_pid" 2>/dev/null || true; wait "$decoy_pid" 2>/dev/null || true

printf '\ntest-release-spawn: %d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
