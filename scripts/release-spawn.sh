#!/usr/bin/env bash
# Fast, flock-isolated, dual-arch release builder & publisher for Spawn.
#
# Usage:
#   scripts/release-spawn.sh [options]
#
# Options:
#   --sha <ref|40-hex>         Commit to build (default: HEAD of --source-repo)
#   --tag <tag>                Release tag (default: v<workspace-version>-<8-hex>)
#   --source-repo <path|url>   Source repository or bare mirror (default: this repo)
#   --cache-dir <dir>          Flock-isolated warm release cache
#                              (default: $SPAWN_RELEASE_CACHE_DIR or ~/.cache/spawn/release-cache)
#   --out-dir <dir>            Staged release output directory (default: <cache-dir>/out/<tag>)
#   --mode <fast|strict>       fast: warm incremental non-LTO release (default);
#                              strict: Cargo.toml [profile.release] reproducible ThinLTO
#   --targets <csv>            Comma-separated targets: linux/x86_64,linux/aarch64
#                              (default: current Linux host architecture)
#   --spawn-bin <path>         Optional host `spawn` binary for feature snapshots when
#                              cross-compiling without the host target in --targets
#   --jobs <N>                 Total cargo parallelism split across concurrent targets
#   --offline                  Pass --offline to cargo and pnpm (fail closed on missing cache)
#   --no-proxy                 Unset proxy env vars for git fetch and gh calls
#   --publish                  Create GitHub release via `gh release create` and verify SHA256SUMS
#   --repo <owner/name>        GitHub repository for --publish (default: inferred from origin)
#   --notes <text>             Release notes for --publish
#   --dry-run                  Validate inputs and print plan without building or publishing
#   -h, --help                 Show this help
#
# Architecture & invariants:
#   - Uses a dedicated flock-locked cache directory NEVER shared with CI, PR-verify,
#     gate, or developer target directories.
#   - Checks out the exact pinned commit in a fixed-path clean worktree (`<cache-dir>/repo`)
#     with `git checkout --force --detach` + `git clean -fdx` so untouched files keep
#     their exact canonical paths and mtimes (maximizing Cargo/incremental reuse while
#     guaranteeing zero untracked wild files for `spawn features scan`).
#   - Builds all requested Rust targets (`linux/x86_64`, `linux/aarch64`) AND the web UI
#     (skipped in 0s on `HEAD:web` tree-hash hit) concurrently in parallel.
#   - Stages artifacts and verifies every schema, cross-artifact binding, and SHA256SUMS
#     entry through `scripts/fleet-build-manifest.sh --mode control-plane`.
#   - Preserves the exact 8-asset `linux/x86_64` GitHub release layout expected by
#     `deploy/self-upgrade.sh`, and when `linux/aarch64` is included alongside `x86_64`,
#     also emits a deterministic `spawn-linux-aarch64.tar.gz` + `SHA256SUMS.aarch64`.
#   - Zero secrets printed; zero Co-Authored-By/AI trailers; zero test-only env vars.
#
# Exit codes:
#   0  succeeded
#   1  build, validation, or publish failed (fail-closed)
#   2  usage / argument error

set -euo pipefail

if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "release-spawn: bash >= 4.4 is required" >&2
  exit 1
fi

prog=release-spawn
say() { printf '%s: %s\n' "$prog" "$*"; }
warn() { printf '%s: %s\n' "$prog" "$*" >&2; }
die() { warn "error: $*"; exit 1; }
die_usage() { warn "$*"; exit 2; }
usage() { sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }

now_ms() {
  python3 -c 'import time; print(int(time.monotonic() * 1000))'
}

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
default_source_repo=$(cd -- "$script_dir/.." && pwd -P)

sha_arg="HEAD"
tag=""
source_repo="$default_source_repo"
cache_dir="${SPAWN_RELEASE_CACHE_DIR:-$HOME/.cache/spawn/release-cache}"
out_dir=""
mode="fast"
targets_csv=""
spawn_bin_override=""
jobs=""
offline=0
no_proxy=0
publish=0
gh_repo=""
notes=""
dry_run=0

need_arg() { if [ "$#" -lt 2 ] || [ -z "$2" ]; then die_usage "$1 requires a value"; fi; }

while [ "$#" -gt 0 ]; do
  case "$1" in
    --sha) need_arg "$@"; sha_arg=$2; shift 2 ;;
    --tag) need_arg "$@"; tag=$2; shift 2 ;;
    --source-repo) need_arg "$@"; source_repo=$2; shift 2 ;;
    --cache-dir) need_arg "$@"; cache_dir=$2; shift 2 ;;
    --out-dir) need_arg "$@"; out_dir=$2; shift 2 ;;
    --mode) need_arg "$@"; mode=$2; shift 2 ;;
    --targets) need_arg "$@"; targets_csv=$2; shift 2 ;;
    --spawn-bin) need_arg "$@"; spawn_bin_override=$2; shift 2 ;;
    --jobs) need_arg "$@"; jobs=$2; shift 2 ;;
    --offline) offline=1; shift ;;
    --no-proxy) no_proxy=1; shift ;;
    --publish) publish=1; shift ;;
    --repo) need_arg "$@"; gh_repo=$2; shift 2 ;;
    --notes) need_arg "$@"; notes=$2; shift 2 ;;
    --dry-run) dry_run=1; shift ;;
    -h | --help) usage ;;
    *) die_usage "unknown argument: $1" ;;
  esac
done

case "$mode" in
  fast | strict) ;;
  *) die_usage "--mode must be 'fast' or 'strict', got '$mode'" ;;
esac

if [ -n "$jobs" ]; then
  [[ "$jobs" =~ ^[1-9][0-9]*$ ]] || die_usage "--jobs must be a positive integer, got '$jobs'"
fi

host_arch_raw=$(uname -m)
case "$host_arch_raw" in
  x86_64 | amd64)
    host_target="linux/x86_64"
    host_triple="x86_64-unknown-linux-gnu"
    ;;
  aarch64 | arm64)
    host_target="linux/aarch64"
    host_triple="aarch64-unknown-linux-gnu"
    ;;
  *)
    die "unsupported host architecture: $host_arch_raw"
    ;;
esac

if [ -z "$targets_csv" ]; then
  targets_csv="$host_target"
fi

IFS=',' read -r -a raw_targets <<< "$targets_csv"
[ "${#raw_targets[@]}" -gt 0 ] || die_usage "--targets cannot be empty"
declare -A seen_targets=()
targets=()
for t in "${raw_targets[@]}"; do
  case "$t" in
    linux/x86_64 | linux/aarch64) ;;
    *) die_usage "unsupported target '$t' (expected linux/x86_64 or linux/aarch64)" ;;
  esac
  [ -z "${seen_targets[$t]+x}" ] || die_usage "duplicate target '$t'"
  seen_targets[$t]=1
  targets+=("$t")
done

if [ -n "$tag" ]; then
  [[ "$tag" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || die_usage "invalid --tag '$tag'"
  [[ "$tag" != */* ]] || die_usage "invalid --tag '$tag'"
fi

run_net() {
  if [ "$no_proxy" -eq 1 ]; then
    env -u HTTP_PROXY -u HTTPS_PROXY -u http_proxy -u https_proxy -u ALL_PROXY -u all_proxy "$@"
  else
    "$@"
  fi
}

if command -v sha256sum >/dev/null 2>&1; then
  sha256_of() { sha256sum -- "$1" | cut -d' ' -f1; }
  sha256_check_strict() {
    if sha256sum --help 2>&1 | grep -q -- '--strict'; then
      sha256sum -c --strict -- "$1"
    else
      sha256sum -c -- "$1"
    fi
  }
elif command -v shasum >/dev/null 2>&1; then
  sha256_of() { shasum -a 256 -- "$1" | cut -d' ' -f1; }
  sha256_check_strict() { shasum -a 256 -c -- "$1"; }
else
  die "neither sha256sum nor shasum is installed"
fi

rmtree() {
  python3 -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$1"
}

detect_cores() {
  if command -v nproc >/dev/null 2>&1; then
    nproc
  elif command -v getconf >/dev/null 2>&1; then
    getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4
  else
    echo 4
  fi
}

if [ -z "$jobs" ]; then
  avail_cores=$(detect_cores)
  # Cap default jobs at 96 so massive 192-core hosts avoid diminishing returns
  # while still saturating parallel dual-arch codegen.
  if [ "$avail_cores" -gt 96 ]; then
    jobs=96
  else
    jobs=$avail_cores
  fi
fi
jobs_per_target=$((jobs / ${#targets[@]}))
[ "$jobs_per_target" -ge 1 ] || jobs_per_target=1

# Resolve cache_dir to an absolute path and guard against placing cache inside source repo.
mkdir -p -- "$cache_dir"
cache_dir=$(cd -- "$cache_dir" && pwd -P)
if [ -d "$source_repo" ]; then
  abs_source=$(cd -- "$source_repo" && pwd -P)
  case "$cache_dir/" in
    "$abs_source/"*)
      die "--cache-dir ($cache_dir) must not live inside --source-repo ($abs_source)"
      ;;
  esac
fi

LOCK_FD=9
LOCK_FALLBACK_DIR=""
SCRATCH_DIRS=()
cleanup() {
  local d
  for d in "${SCRATCH_DIRS[@]}"; do
    [ -z "$d" ] || rmtree "$d"
  done
  if [ -n "$LOCK_FALLBACK_DIR" ] && [ -d "$LOCK_FALLBACK_DIR" ]; then
    rmdir "$LOCK_FALLBACK_DIR" 2>/dev/null || true
  fi
}
trap cleanup EXIT

acquire_cache_lock() {
  if command -v flock >/dev/null 2>&1; then
    exec 9>"$cache_dir/release.lock"
    flock -x "$LOCK_FD" || die "could not acquire exclusive lock on $cache_dir/release.lock"
  else
    local lock_d="$cache_dir/release.lock.d"
    local waited=0
    while ! mkdir "$lock_d" 2>/dev/null; do
      sleep 1
      waited=$((waited + 1))
      [ "$waited" -lt 600 ] || die "timed out waiting for lock $lock_d"
    done
    LOCK_FALLBACK_DIR=$lock_d
  fi
}

rust_triple_for() {
  case "$1" in
    linux/x86_64) printf 'x86_64-unknown-linux-gnu' ;;
    linux/aarch64) printf 'aarch64-unknown-linux-gnu' ;;
    *) die "unknown target: $1" ;;
  esac
}

arch_slug_for() {
  case "$1" in
    linux/x86_64) printf 'linux-x86_64' ;;
    linux/aarch64) printf 'linux-aarch64' ;;
    *) die "unknown target: $1" ;;
  esac
}

# Resolve bundled rust-lld for native builds if available under rustc sysroot.
detect_bundled_lld_dir() {
  local sysroot lld_dir
  sysroot=$(rustc --print sysroot 2>/dev/null) || return 1
  lld_dir="$sysroot/lib/rustlib/$host_triple/bin/gcc-ld"
  if [ -x "$lld_dir/ld.lld" ]; then
    printf '%s' "$lld_dir"
    return 0
  fi
  return 1
}

resolve_aarch64_cross_tools() {
  # Outputs three NUL-free lines: CC, AR, LINKER
  local cc_bin="${CC_aarch64_unknown_linux_gnu:-}"
  local ar_bin="${AR_aarch64_unknown_linux_gnu:-}"
  local ld_bin="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER:-}"

  if [ -z "$cc_bin" ]; then
    if command -v aarch64-linux-gnu-zigcc >/dev/null 2>&1; then
      cc_bin=$(command -v aarch64-linux-gnu-zigcc)
    elif command -v aarch64-linux-gnu-gcc >/dev/null 2>&1; then
      cc_bin=$(command -v aarch64-linux-gnu-gcc)
    fi
  fi
  if [ -z "$ar_bin" ]; then
    if command -v aarch64-linux-gnu-zigar >/dev/null 2>&1; then
      ar_bin=$(command -v aarch64-linux-gnu-zigar)
    elif command -v aarch64-linux-gnu-ar >/dev/null 2>&1; then
      ar_bin=$(command -v aarch64-linux-gnu-ar)
    fi
  fi
  if [ -z "$ld_bin" ]; then
    ld_bin="$cc_bin"
  fi
  [ -n "$cc_bin" ] || die "cross-compiling linux/aarch64 requires aarch64-linux-gnu-zigcc, aarch64-linux-gnu-gcc, or CC_aarch64_unknown_linux_gnu"
  [ -n "$ar_bin" ] || die "cross-compiling linux/aarch64 requires aarch64-linux-gnu-zigar, aarch64-linux-gnu-ar, or AR_aarch64_unknown_linux_gnu"
  printf '%s\n%s\n%s\n' "$cc_bin" "$ar_bin" "$ld_bin"
}

check_target_toolchain() {
  local target=$1 triple sysroot
  triple=$(rust_triple_for "$target")
  if [ "$target" != "$host_target" ]; then
    sysroot=$(rustc --print sysroot 2>/dev/null) || die "rustc --print sysroot failed"
    if [ ! -d "$sysroot/lib/rustlib/$triple/lib" ]; then
      die "Rust target stdlib missing for $triple under $sysroot (install with: rustup target add $triple)"
    fi
    if [ "$target" = "linux/aarch64" ]; then
      resolve_aarch64_cross_tools >/dev/null
    else
      die "cross-compilation from $host_target to $target is not configured"
    fi
  fi
}

workspace_version_of() {
  local cargo_toml=$1
  python3 - "$cargo_toml" <<'PYEOF'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
m = re.search(r'(?ms)^\[workspace\.package\]\s.*?^version\s*=\s*"([^"]+)"', text)
print(m.group(1) if m else "0.1.0")
PYEOF
}

infer_gh_repo() {
  local repo_dir=$1 url
  url=$(git -C "$repo_dir" remote get-url origin 2>/dev/null || true)
  if [[ "$url" =~ github\.com[:/]([^/]+/[^/.]+)(\.git)?$ ]]; then
    printf '%s' "${BASH_REMATCH[1]}"
  fi
}

t_total_start=$(now_ms)
acquire_cache_lock

# 1. Sync & pin exact full commit in fixed-path clean checkout (<cache-dir>/repo)
t_sync_start=$(now_ms)
repo_dir="$cache_dir/repo"
if [ ! -d "$repo_dir/.git" ]; then
  say "initializing clean release checkout at $repo_dir"
  run_net git clone --no-checkout "$source_repo" "$repo_dir"
else
  git -C "$repo_dir" remote set-url origin "$source_repo"
fi

# Always resolve symbolic refs (HEAD, branch names, tags) against --source-repo
# rather than the cached detached checkout, so advancing HEAD is never stale.
target_commit=""
if [[ "$sha_arg" =~ ^[0-9a-fA-F]{40}$ ]]; then
  target_commit=$(printf '%s' "$sha_arg" | tr '[:upper:]' '[:lower:]')
elif [ -d "$source_repo" ]; then
  target_commit=$(git -C "$source_repo" rev-parse --verify "${sha_arg}^{commit}" 2>/dev/null) ||
    die "could not resolve ref '$sha_arg' in local --source-repo $source_repo"
fi

if [ -n "$target_commit" ]; then
  if ! full_sha=$(git -C "$repo_dir" rev-parse --verify "${target_commit}^{commit}" 2>/dev/null); then
    say "fetching $target_commit from $source_repo"
    run_net git -C "$repo_dir" fetch --no-tags origin "$target_commit" 2>/dev/null ||
      run_net git -C "$repo_dir" fetch --no-tags origin
    full_sha=$(git -C "$repo_dir" rev-parse --verify "${target_commit}^{commit}" 2>/dev/null) ||
      die "could not resolve commit '$target_commit' after fetching $source_repo"
  fi
else
  say "fetching $sha_arg from $source_repo"
  run_net git -C "$repo_dir" fetch --no-tags origin "$sha_arg" 2>/dev/null ||
    run_net git -C "$repo_dir" fetch --no-tags origin
  full_sha=$(git -C "$repo_dir" rev-parse --verify "FETCH_HEAD^{commit}" 2>/dev/null) ||
    full_sha=$(git -C "$repo_dir" rev-parse --verify "${sha_arg}^{commit}" 2>/dev/null) ||
    die "could not resolve commit '$sha_arg' in $source_repo"
fi

if [ "$(git -C "$repo_dir" rev-parse --is-shallow-repository)" = "true" ]; then
  die "release checkout $repo_dir is shallow; full git history is required for feature-landings.json"
fi

short_sha=${full_sha:0:12}
tag_sha=${full_sha:0:8}

if [ "$dry_run" -eq 0 ]; then
  # Checkout only updates files whose contents changed between commits, keeping
  # untouched source mtimes intact for Cargo/incremental cache hits.
  git -C "$repo_dir" checkout --quiet --force --detach "$full_sha"
  git -C "$repo_dir" clean -fdx -q
fi
t_sync_ms=$(($(now_ms) - t_sync_start))

if [ -z "$tag" ]; then
  if [ -f "$repo_dir/Cargo.toml" ]; then
    ws_ver=$(workspace_version_of "$repo_dir/Cargo.toml")
  else
    ws_ver=$(workspace_version_of "$default_source_repo/Cargo.toml")
  fi
  tag="v${ws_ver}-${tag_sha}"
fi

if [ -z "$out_dir" ]; then
  out_dir="$cache_dir/out/$tag"
fi
mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd -P)
[ "$out_dir" != "$repo_dir" ] || die "--out-dir cannot equal cache repo dir"

command -v cargo >/dev/null 2>&1 || die "cargo not found on PATH"
command -v rustc >/dev/null 2>&1 || die "rustc not found on PATH"
command -v jq >/dev/null 2>&1 || die "jq not found on PATH"
for t in "${targets[@]}"; do
  check_target_toolchain "$t"
done

if [ "$publish" -eq 1 ]; then
  command -v gh >/dev/null 2>&1 || die "--publish requires gh on PATH"
  if [ -z "$gh_repo" ]; then
    gh_repo=$(infer_gh_repo "$repo_dir")
  fi
  [ -n "$gh_repo" ] || die "--publish requires --repo <owner/name> (could not infer from origin)"
fi

web_tree_sha=$(git -C "$repo_dir" rev-parse "${full_sha}:web" 2>/dev/null) ||
  die "commit $full_sha has no web/ tree"
web_cache_slot="$cache_dir/web-cache/$web_tree_sha"
web_cache_hit=0
if [ -f "$web_cache_slot/.complete" ] && [ -f "$web_cache_slot/dist/index.html" ]; then
  web_cache_hit=1
fi

if [ "$dry_run" -eq 1 ]; then
  say "dry-run ok: sha=$full_sha tag=$tag mode=$mode targets=${targets[*]} jobs=$jobs ($jobs_per_target/target) web_cache_hit=$web_cache_hit cache_dir=$cache_dir out_dir=$out_dir publish=$publish"
  exit 0
fi

# Pre-flight: if publishing, refuse BEFORE building if the release tag already exists.
if [ "$publish" -eq 1 ]; then
  if run_net gh release view "$tag" --repo "$gh_repo" >/dev/null 2>&1; then
    die "GitHub release '$tag' already exists in $gh_repo"
  fi
fi

# 2. Parallel build phase: all requested Rust targets + web (on cache miss)
t_build_start=$(now_ms)
log_dir=$(mktemp -d "$cache_dir/run-logs.XXXXXX")
SCRATCH_DIRS+=("$log_dir")

bundled_lld_dir=""
if bundled_lld_dir=$(detect_bundled_lld_dir); then
  say "using bundled LLD from $bundled_lld_dir for native builds"
fi

build_rust_target() {
  local target=$1 triple tgt_dir t0 elapsed
  local -a cargo_args=(build --release --locked --bin spawn --bin spawn-hc --bin spawn-node-gateway)
  local -a env_args=()

  triple=$(rust_triple_for "$target")
  tgt_dir="$cache_dir/target-${mode}-${triple}"
  mkdir -p -- "$tgt_dir"

  [ "$offline" -eq 0 ] || cargo_args+=(--offline)
  env_args+=(
    "CARGO_TARGET_DIR=$tgt_dir"
    "CARGO_BUILD_JOBS=$jobs_per_target"
    "SPAWN_BUILD_SHA=$short_sha"
  )

  if [ "$mode" = "fast" ]; then
    env_args+=(
      "CARGO_PROFILE_RELEASE_LTO=off"
      "CARGO_PROFILE_RELEASE_CODEGEN_UNITS=64"
      "CARGO_PROFILE_RELEASE_STRIP=symbols"
      "CARGO_INCREMENTAL=1"
    )
  else
    env_args+=(
      "CARGO_INCREMENTAL=0"
    )
  fi

  if [ "$target" != "$host_target" ]; then
    cargo_args+=(--target "$triple")
    if [ "$target" = "linux/aarch64" ]; then
      local cc_bin ar_bin ld_bin
      mapfile -t cross_tools < <(resolve_aarch64_cross_tools)
      cc_bin=${cross_tools[0]}
      ar_bin=${cross_tools[1]}
      ld_bin=${cross_tools[2]}
      env_args+=(
        "CC_aarch64_unknown_linux_gnu=$cc_bin"
        "AR_aarch64_unknown_linux_gnu=$ar_bin"
        "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=$ld_bin"
      )
    fi
  elif [ -n "$bundled_lld_dir" ]; then
    local rf="${RUSTFLAGS:-}"
    rf="${rf:+$rf }-C link-arg=-fuse-ld=lld -C link-arg=-B$bundled_lld_dir"
    env_args+=("RUSTFLAGS=$rf")
  fi

  t0=$(now_ms)
  (
    cd -- "$repo_dir"
    env "${env_args[@]}" cargo "${cargo_args[@]}"
  )
  elapsed=$(($(now_ms) - t0))
  printf '%s' "$elapsed" > "$log_dir/cargo-$(arch_slug_for "$target").ms"
}

build_web_if_needed() {
  local t0 elapsed
  t0=$(now_ms)

  command -v node >/dev/null 2>&1 || die "node is required to run web/test/liveTopics.test.ts"
  if [ -f "$repo_dir/web/test/liveTopics.test.ts" ]; then
    (
      cd -- "$repo_dir/web"
      node --test test/liveTopics.test.ts
    )
  fi

  if [ "$web_cache_hit" -eq 1 ]; then
    elapsed=$(($(now_ms) - t0))
    printf '%s' "$elapsed" > "$log_dir/web.ms"
    return 0
  fi

  command -v pnpm >/dev/null 2>&1 || die "pnpm is required to build changed web/ tree"
  [ -f "$repo_dir/web/pnpm-lock.yaml" ] || die "missing $repo_dir/web/pnpm-lock.yaml"

  local lock_sha web_deps_dir work_web stage_slot
  lock_sha=$(sha256_of "$repo_dir/web/pnpm-lock.yaml")
  web_deps_dir="$cache_dir/web-deps/$lock_sha"
  work_web=$(mktemp -d "$cache_dir/web-build.XXXXXX")
  # Ensure local scratch is cleaned even inside the background subshell.
  trap 'rmtree "$work_web"' EXIT

  git -C "$repo_dir" archive "$full_sha" web | tar -x -C "$work_web"
  ln -s "$repo_dir/crates" "$work_web/crates"

  if [ ! -f "$web_deps_dir/.complete" ]; then
    local deps_tmp="${web_deps_dir}.tmp.$$"
    rmtree "$deps_tmp"
    mkdir -p -- "$deps_tmp"
    cp -- "$work_web/web/package.json" "$work_web/web/pnpm-lock.yaml" "$deps_tmp/"
    local -a pnpm_args=(install --frozen-lockfile)
    if [ "$offline" -eq 1 ]; then
      pnpm_args+=(--offline)
      pnpm --dir "$deps_tmp" "${pnpm_args[@]}"
    else
      pnpm --dir "$deps_tmp" "${pnpm_args[@]}" --offline 2>/dev/null ||
        run_net pnpm --dir "$deps_tmp" "${pnpm_args[@]}"
    fi
    touch "$deps_tmp/.complete"
    mkdir -p -- "$(dirname -- "$web_deps_dir")"
    if [ ! -d "$web_deps_dir" ]; then
      mv "$deps_tmp" "$web_deps_dir"
    else
      rmtree "$deps_tmp"
    fi
  fi

  ln -s "$web_deps_dir/node_modules" "$work_web/web/node_modules"

  # Run typecheck + Vite build (liveTopics contract test already passed above).
  (
    cd -- "$work_web/web"
    ./node_modules/.bin/tsc --noEmit
    ./node_modules/.bin/vite build --config vite.config.ts --configLoader runner --logLevel warn \
      --outDir "$work_web/dist" --emptyOutDir
  )

  stage_slot="${web_cache_slot}.tmp.$$"
  rmtree "$stage_slot"
  mkdir -p -- "$stage_slot"
  mv "$work_web/dist" "$stage_slot/dist"
  touch "$stage_slot/.complete"
  mkdir -p -- "$(dirname -- "$web_cache_slot")"
  if [ ! -f "$web_cache_slot/.complete" ]; then
    rmtree "$web_cache_slot"
    mv "$stage_slot" "$web_cache_slot"
  else
    rmtree "$stage_slot"
  fi

  elapsed=$(($(now_ms) - t0))
  printf '%s' "$elapsed" > "$log_dir/web.ms"
}

declare -A build_pids=()
for t in "${targets[@]}"; do
  slug=$(arch_slug_for "$t")
  build_rust_target "$t" >"$log_dir/cargo-$slug.log" 2>&1 &
  build_pids["cargo-$slug"]=$!
done

build_web_if_needed >"$log_dir/web.log" 2>&1 &
build_pids["web"]=$!

build_failed=0
for key in "${!build_pids[@]}"; do
  rc=0
  wait "${build_pids[$key]}" || rc=$?
  if [ "$rc" -ne 0 ]; then
    warn "build step '$key' failed (rc=$rc); tail of log:"
    tail -n 40 "$log_dir/$key.log" >&2 || true
    build_failed=1
  fi
done
[ "$build_failed" -eq 0 ] || die "one or more parallel build jobs failed"

t_build_ms=$(($(now_ms) - t_build_start))
web_ms=$(cat "$log_dir/web.ms" 2>/dev/null || echo 0)

# 3. Stage & strictly verify each architecture via scripts/fleet-build-manifest.sh
t_stage_start=$(now_ms)
manifest_builder="$repo_dir/scripts/fleet-build-manifest.sh"
[ -x "$manifest_builder" ] || manifest_builder="$script_dir/fleet-build-manifest.sh"
[ -x "$manifest_builder" ] || die "fleet-build-manifest.sh not found"

bin_dir_for() {
  local target=$1 triple tgt_dir
  triple=$(rust_triple_for "$target")
  tgt_dir="$cache_dir/target-${mode}-${triple}"
  if [ "$target" = "$host_target" ]; then
    printf '%s/release' "$tgt_dir"
  else
    printf '%s/%s/release' "$tgt_dir" "$triple"
  fi
}

# Prefer native host target first so its fresh `spawn` binary generates the
# feature snapshots (`feature-coverage.json` + `feature-landings.json`).
ordered_targets=()
if [ -n "${seen_targets[$host_target]+x}" ]; then
  ordered_targets+=("$host_target")
fi
for t in "${targets[@]}"; do
  [ "$t" = "$host_target" ] || ordered_targets+=("$t")
done

primary_target=${ordered_targets[0]}
primary_slug=$(arch_slug_for "$primary_target")
primary_out="$out_dir/$primary_slug"
primary_bin_dir=$(bin_dir_for "$primary_target")

primary_out_tmp="${primary_out}.tmp.$$"
rmtree "$primary_out_tmp"
primary_manifest_args=(
  --mode control-plane
  --bin-dir "$primary_bin_dir"
  --web-dir "$web_cache_slot/dist"
  --feature-root "$repo_dir"
  --out-dir "$primary_out_tmp"
)

if [ "$primary_target" != "$host_target" ]; then
  if [ -n "$spawn_bin_override" ]; then
    [ -x "$spawn_bin_override" ] || die "--spawn-bin is not executable: $spawn_bin_override"
    primary_manifest_args+=(--spawn-bin "$spawn_bin_override")
  else
    die "building non-host target $primary_target without host target $host_target requires --spawn-bin <host-spawn> (or include $host_target in --targets)"
  fi
fi

"$manifest_builder" "${primary_manifest_args[@]}"

(
  cd -- "$primary_out_tmp"
  sha256_check_strict SHA256SUMS >/dev/null
  if [ "$primary_target" = "$host_target" ]; then
    ./spawn --version >/dev/null
  fi
) || {
  rmtree "$primary_out_tmp"
  die "staged primary release verification failed in $primary_out_tmp"
}
rmtree "$primary_out"
mv "$primary_out_tmp" "$primary_out"

# Stage secondary targets reusing the exact verified feature JSONs from primary.
for t in "${ordered_targets[@]:1}"; do
  slug=$(arch_slug_for "$t")
  sec_out="$out_dir/$slug"
  sec_out_tmp="${sec_out}.tmp.$$"
  sec_bin_dir=$(bin_dir_for "$t")
  rmtree "$sec_out_tmp"

  "$manifest_builder" \
    --mode control-plane \
    --bin-dir "$sec_bin_dir" \
    --web-dir "$web_cache_slot/dist" \
    --feature-coverage "$primary_out/feature-coverage.json" \
    --feature-landings "$primary_out/feature-landings.json" \
    --feature-registry "$primary_out/registry.json" \
    --out-dir "$sec_out_tmp"

  (
    cd -- "$sec_out_tmp"
    sha256_check_strict SHA256SUMS >/dev/null
  ) || {
    rmtree "$sec_out_tmp"
    die "staged secondary release verification failed in $sec_out_tmp"
  }
  rmtree "$sec_out"
  mv "$sec_out_tmp" "$sec_out"

  # Pack deterministic self-contained tarball for arm64 / secondary hosts so
  # `self-upgrade.sh` can extract directly into `releases/<tag>/`.
  tar_name="spawn-${slug}.tar.gz"
  tar_opts=()
  if tar --version 2>/dev/null | grep -q 'GNU tar'; then
    tar_opts=(--sort=name --owner=0 --group=0 --numeric-owner --mtime=@0)
  fi
  rm -f -- "$out_dir/${tar_name}.tmp"
  tar -c "${tar_opts[@]}" -C "$sec_out" -f - . | gzip -n -9 > "$out_dir/${tar_name}.tmp"
  mv -f -- "$out_dir/${tar_name}.tmp" "$out_dir/$tar_name"
  tar_sum=$(sha256_of "$out_dir/$tar_name")
  printf '%s  %s\n' "$tar_sum" "$tar_name" > "$out_dir/SHA256SUMS.${slug#linux-}.tmp"
  mv -f -- "$out_dir/SHA256SUMS.${slug#linux-}.tmp" "$out_dir/SHA256SUMS.${slug#linux-}"
  (
    cd -- "$out_dir"
    sha256_check_strict "SHA256SUMS.${slug#linux-}" >/dev/null
  ) || die "tarball checksum verification failed for $tar_name"
done
t_stage_ms=$(($(now_ms) - t_stage_start))

# 4. Optional publish via gh release create
t_publish_ms=0
if [ "$publish" -eq 1 ]; then
  t_pub_start=$(now_ms)
  if [ -z "$notes" ]; then
    subject=$(git -C "$repo_dir" show -s --format=%s "$full_sha")
    notes="Verified release for ${full_sha} (${subject})."
  fi

  publish_dir="$primary_out"
  if [ -n "${seen_targets[linux/x86_64]+x}" ]; then
    publish_dir="$out_dir/linux-x86_64"
  fi
  pub_assets=(
    "$publish_dir/SHA256SUMS"
    "$publish_dir/feature-coverage.json"
    "$publish_dir/feature-landings.json"
    "$publish_dir/registry.json"
    "$publish_dir/spawn"
    "$publish_dir/spawn-hc"
    "$publish_dir/spawn-node-gateway"
    "$publish_dir/web.tar.gz"
  )
  if [ -n "${seen_targets[linux/x86_64]+x}" ] && [ -n "${seen_targets[linux/aarch64]+x}" ]; then
    pub_assets+=(
      "$out_dir/spawn-linux-aarch64.tar.gz"
      "$out_dir/SHA256SUMS.aarch64"
    )
  fi

  run_net gh release create "$tag" \
    --repo "$gh_repo" \
    --target "$full_sha" \
    --title "$tag" \
    --notes "$notes" \
    "${pub_assets[@]}"

  verify_dir=$(mktemp -d "$cache_dir/verify-pub.XXXXXX")
  SCRATCH_DIRS+=("$verify_dir")
  run_net gh release download "$tag" --repo "$gh_repo" -p SHA256SUMS -D "$verify_dir"
  cmp -s "$publish_dir/SHA256SUMS" "$verify_dir/SHA256SUMS" ||
    die "published SHA256SUMS does not match local staged SHA256SUMS"
  t_publish_ms=$(($(now_ms) - t_pub_start))
fi

t_total_ms=$(($(now_ms) - t_total_start))

cargo_summary=""
for t in "${targets[@]}"; do
  slug=$(arch_slug_for "$t")
  ms=$(cat "$log_dir/cargo-$slug.ms" 2>/dev/null || echo 0)
  cargo_summary="${cargo_summary:+$cargo_summary }cargo_${slug}=${ms}ms"
done

say "done: tag=$tag sha=$short_sha mode=$mode targets=${targets[*]} out=$out_dir"
say "timings: sync=${t_sync_ms}ms build=${t_build_ms}ms (${cargo_summary} web=${web_ms}ms web_hit=${web_cache_hit}) stage=${t_stage_ms}ms publish=${t_publish_ms}ms total=${t_total_ms}ms"
