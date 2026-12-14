#!/usr/bin/env bash
# Flock-isolated dual-arch release builder & publisher for Spawn (Linux only).
# Usage: scripts/release-spawn.sh [--sha <ref|40-hex>] [--tag <tag>]
#   [--source-repo <path|url>] [--cache-dir <dir>] [--out-dir <dir>]
#   [--mode fast|strict] [--targets <csv>] [--spawn-bin <path>] [--jobs <N>]
#   [--offline] [--no-proxy] [--publish] [--repo <owner/name>] [--notes <text>]
#   [--dry-run] [-h|--help]
# Exit codes: 0 ok, 1 build/validation/publish failure, 2 usage error.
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
now_ms() { python3 -c 'import time; print(int(time.monotonic() * 1000))'; }
rmtree() { python3 -c 'import shutil, sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$1"; }
redact_url() {
  printf '%s' "$1" | sed -E \
    -e 's#(://)[^/@[:space:]]+@#\1<redacted>@#g' \
    -e 's#([A-Za-z][A-Za-z0-9+.-]*://[^[:space:]?#]+)[?#][^[:space:]]*#\1#g'
}

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
source_repo=$(cd -- "$script_dir/.." && pwd -P)
sha_arg="HEAD" tag="" out_dir="" mode="fast" targets_csv="" spawn_bin_override=""
jobs="" offline=0 no_proxy=0 publish=0 gh_repo="" notes="" dry_run=0
cache_dir="${SPAWN_RELEASE_CACHE_DIR:-$HOME/.cache/spawn/release-cache}"

declare -A val_flags=(
  [--sha]=sha_arg [--tag]=tag [--source-repo]=source_repo [--cache-dir]=cache_dir
  [--out-dir]=out_dir [--mode]=mode [--targets]=targets_csv
  [--spawn-bin]=spawn_bin_override [--jobs]=jobs [--repo]=gh_repo [--notes]=notes
)
while [ "$#" -gt 0 ]; do
  if [ -n "${val_flags[$1]+x}" ]; then
    [ "$#" -ge 2 ] && [ -n "$2" ] || die_usage "$1 requires a value"
    printf -v "${val_flags[$1]}" '%s' "$2"
    shift 2
  else
    case "$1" in
      --offline) offline=1 ;;
      --no-proxy) no_proxy=1 ;;
      --publish) publish=1 ;;
      --dry-run) dry_run=1 ;;
      -h | --help) usage ;;
      *) die_usage "unknown argument: $1" ;;
    esac
    shift
  fi
done

case "$mode" in fast | strict) ;; *) die_usage "--mode must be 'fast' or 'strict', got '$mode'" ;; esac
[ -z "$jobs" ] || [[ "$jobs" =~ ^[1-9][0-9]*$ ]] || die_usage "--jobs must be a positive integer, got '$jobs'"

host_os=$(uname -s)
[ "$host_os" = "Linux" ] || die "release-spawn requires a Linux host (got $host_os)"
case "$(uname -m)" in
  x86_64 | amd64) host_target="linux/x86_64"; host_triple="x86_64-unknown-linux-gnu" ;;
  aarch64 | arm64) host_target="linux/aarch64"; host_triple="aarch64-unknown-linux-gnu" ;;
  *) die "unsupported host architecture: $(uname -m)" ;;
esac

[ -n "$targets_csv" ] || targets_csv="$host_target"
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
  [[ "$tag" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] && [[ "$tag" != */* ]] || die_usage "invalid --tag '$tag'"
fi
case "$sha_arg" in
  "" | -* | +* | *:* | *\** | *\?* | *\[* | *..* | *@\{* | *[[:space:]]* | *[[:cntrl:]]*)
    die_usage "invalid --sha '$sha_arg' (must be a single commit SHA or ref name)" ;;
esac

source_is_local=0
if [ -d "$source_repo" ]; then
  source_repo=$(cd -- "$source_repo" && pwd -P)
  source_is_local=1
else
  case "$source_repo" in
    *://*)
      case "$source_repo" in *\?* | *\#*) die "--source-repo URL must not contain a query string or fragment" ;; esac
      authority=${source_repo#*://}; authority=${authority%%/*}
      case "$authority" in *@*) die "--source-repo URL must not contain credentials/userinfo" ;; esac
      ;;
  esac
fi
source_repo_safe=$(redact_url "$source_repo")

if command -v sha256sum >/dev/null 2>&1; then
  sha256_of() { sha256sum -- "$1" | cut -d' ' -f1; }
  sha256_check_strict() {
    if sha256sum --help 2>&1 | grep -q -- '--strict'; then sha256sum -c --strict -- "$1"
    else sha256sum -c -- "$1"
    fi
  }
elif command -v shasum >/dev/null 2>&1; then
  sha256_of() { shasum -a 256 -- "$1" | cut -d' ' -f1; }
  sha256_check_strict() { shasum -a 256 -c -- "$1"; }
else
  die "neither sha256sum nor shasum is installed"
fi

if [ -z "$jobs" ]; then
  avail_cores=$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)
  jobs=$((avail_cores > 96 ? 96 : avail_cores))
fi
jobs_per_target=$((jobs / ${#targets[@]}))
[ "$jobs_per_target" -ge 1 ] || jobs_per_target=1

mkdir -p -- "$cache_dir"
cache_dir=$(cd -- "$cache_dir" && pwd -P)
if [ "$source_is_local" -eq 1 ]; then
  case "$cache_dir/" in
    "$source_repo/"*) die "--cache-dir ($cache_dir) must not live inside --source-repo ($source_repo)" ;;
  esac
fi

LOCK_FALLBACK_DIR=""
OUT_LOCK_FALLBACK_DIR=""
SCRATCH_DIRS=()
declare -A ACTIVE_BG_STARTS=()
WORKERS_SPAWNED=0
RUN_WORKER_TOKEN="spawn-rel-${$}-$(now_ms)"

proc_starttime_of() {
  local pid=$1 stat_line rest
  [ -r "/proc/$pid/stat" ] || return 1
  IFS= read -r stat_line < "/proc/$pid/stat" 2>/dev/null || return 1
  case "$stat_line" in *') '*) rest=${stat_line##*') '} ;; *) return 1 ;; esac
  local -a fields=()
  IFS=' ' read -r -a fields <<< "$rest"
  [ "${#fields[@]}" -ge 20 ] || return 1
  printf '%s' "${fields[19]}"
}

record_bg_pid() {
  local pid=$1 start=""
  start=$(proc_starttime_of "$pid" || true)
  ACTIVE_BG_STARTS["$pid"]="$start"
  WORKERS_SPAWNED=1
}

reap_worker_trees() {
  [ "$WORKERS_SPAWNED" -eq 1 ] || [ "${#ACTIVE_BG_STARTS[@]}" -gt 0 ] || return 0
  local -a root_specs=()
  local pid start
  for pid in "${!ACTIVE_BG_STARTS[@]}"; do
    start=${ACTIVE_BG_STARTS[$pid]}
    [ -z "$start" ] || root_specs+=("${pid}:${start}")
  done
  python3 - "$RUN_WORKER_TOKEN" ${root_specs[@]+"${root_specs[@]}"} <<'PYEOF' || true
import os, signal, sys, time

token = f"SPAWN_RELEASE_WORKER_TOKEN={sys.argv[1]}".encode()
tracked = {}
for raw in sys.argv[2:]:
    if ":" in raw:
        p_str, s_str = raw.split(":", 1)
        if p_str.isdigit() and s_str:
            tracked[int(p_str)] = s_str.encode()
my_pid, my_uid = os.getpid(), os.getuid()


def proc_info(pid):
    try:
        stat_txt = open(f"/proc/{pid}/stat", "rb").read()
        rp = stat_txt.rfind(b")")
        if rp < 0:
            return None
        fields = stat_txt[rp + 2:].split()
        return None if fields[0] in (b"Z", b"X", b"x") else (int(fields[1]), fields[19])
    except (OSError, IndexError, ValueError):
        return None


def find_targets(tracked):
    children, tagged, all_pids = {}, set(), {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid == my_pid:
            continue
        try:
            if os.stat(f"/proc/{pid}").st_uid != my_uid:
                continue
        except OSError:
            continue
        info = proc_info(pid)
        if info is None:
            continue
        ppid, start = info
        children.setdefault(ppid, []).append(pid)
        all_pids[pid] = start
        try:
            if token in open(f"/proc/{pid}/environ", "rb").read().split(b"\x00"):
                tagged.add(pid)
        except OSError:
            pass
    for p in list(tracked):
        if all_pids.get(p) != tracked[p]:
            del tracked[p]
    targets = set(tracked) | (tagged & set(all_pids))
    stack = list(targets)
    while stack:
        for ch in children.get(stack.pop(), ()):
            if ch not in targets:
                targets.add(ch)
                stack.append(ch)
    for p in targets:
        tracked[p] = all_pids[p]
    return targets


def send_sig(pids, sig, tracked):
    for p in pids:
        exp, info = tracked.get(p), proc_info(p)
        if exp is not None and (info is None or info[1] != exp):
            continue
        try:
            os.kill(p, sig)
        except OSError:
            pass


targets = find_targets(tracked)
if not targets:
    raise SystemExit(0)
send_sig(targets, signal.SIGTERM, tracked)
deadline = time.monotonic() + 3.0
while time.monotonic() < deadline:
    if not find_targets(tracked):
        raise SystemExit(0)
    time.sleep(0.05)
alive = find_targets(tracked)
if alive:
    send_sig(alive, signal.SIGKILL, tracked)
    d2 = time.monotonic() + 2.0
    while time.monotonic() < d2 and find_targets(tracked):
        time.sleep(0.05)
PYEOF
  for pid in "${!ACTIVE_BG_STARTS[@]}"; do [ -z "$pid" ] || wait "$pid" 2>/dev/null || true; done
  ACTIVE_BG_STARTS=()
  WORKERS_SPAWNED=0
}

cleanup() {
  local d
  reap_worker_trees
  for d in "${SCRATCH_DIRS[@]}"; do [ -z "$d" ] || rmtree "$d"; done
  for d in "$OUT_LOCK_FALLBACK_DIR" "$LOCK_FALLBACK_DIR"; do
    [ -z "$d" ] || [ ! -d "$d" ] || rmdir "$d" 2>/dev/null || true
  done
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

acquire_lock() { # <fd> <lock-file> <fallback-var>
  if command -v flock >/dev/null 2>&1; then
    if [ "$1" -eq 9 ]; then exec 9>"$2"; else exec 8>"$2"; fi
    flock -x "$1" || die "could not acquire exclusive lock on $2"
    return 0
  fi
  local lock_d="$2.d" waited=0
  local -n ref=$3
  while ! mkdir "$lock_d" 2>/dev/null; do
    sleep 1
    waited=$((waited + 1))
    [ "$waited" -lt 600 ] || die "timed out waiting for lock $lock_d"
  done
  ref=$lock_d
}
release_out_lock() {
  if command -v flock >/dev/null 2>&1; then
    exec 8>&-
  elif [ -n "$OUT_LOCK_FALLBACK_DIR" ] && [ -d "$OUT_LOCK_FALLBACK_DIR" ]; then
    rmdir "$OUT_LOCK_FALLBACK_DIR" 2>/dev/null || true
    OUT_LOCK_FALLBACK_DIR=""
  fi
}

run_unlocked() { (exec 8>&- 9>&-; "$@"); }
run_net() {
  if [ "$no_proxy" -eq 1 ]; then
    run_unlocked env -u HTTP_PROXY -u HTTPS_PROXY -u http_proxy -u https_proxy -u ALL_PROXY -u all_proxy "$@"
  else
    run_unlocked "$@"
  fi
}

# Allowlisted subprocess environment (scrubs tokens/secrets/userinfo URLs).
run_build_env() {
  run_unlocked python3 - "$RUN_WORKER_TOKEN" "$@" <<'PYEOF'
import os, re, sys

token, args = sys.argv[1], sys.argv[2:]
overrides, idx = [], 0
while idx < len(args) and "=" in args[idx] and not args[idx].startswith(("/", ".")):
    raw = args[idx]
    op, sep = ("append", "+=") if "+=" in raw and raw.index("+=") < raw.index("=") else ("set", "=")
    k, v = raw.split(sep, 1)
    if k and k.replace("_", "").isalnum():
        overrides.append((op, k, v))
        idx += 1
    else:
        break
cmd = args[idx:]
if not cmd:
    raise SystemExit("run_build_env: missing command")

exact_allow = {
    "PATH", "HOME", "TMPDIR", "USER", "LOGNAME", "SHELL", "LANG", "TERM", "TZ",
    "SPAWN_BUILD_SHA", "SPAWN_BUILD_VERSION", "SPAWN_PNPM", "PNPM_HOME", "COREPACK_HOME", "RUSTFLAGS",
    "RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "RUSTDOC",
    "SSL_CERT_FILE", "SSL_CERT_DIR", "LD_LIBRARY_PATH", "NO_PROXY", "no_proxy",
    "CC", "CXX", "AR", "LD", "CFLAGS", "CXXFLAGS", "LDFLAGS",
}
proxy_vars = {"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"}
prefix_allow = ("LC_", "XDG_", "CARGO_", "RUSTUP_", "CC_", "CXX_", "AR_", "ZIG_")
secret_markers = ("TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "AUTH", "API_KEY", "APIKEY", "PRIVATE_KEY")
url_userinfo_re = re.compile(r"[A-Za-z][A-Za-z0-9+.-]*://[^/\s?#]*@")

clean = {}
for k, v in os.environ.items():
    ku = k.upper()
    if any(m in ku for m in secret_markers):
        continue
    if k in proxy_vars or ("PROXY" in ku and ku != "NO_PROXY" and k.startswith(prefix_allow)):
        if "@" not in v:
            clean[k] = v
    elif k in exact_allow or k.startswith(prefix_allow):
        if not url_userinfo_re.search(v):
            clean[k] = v

for op, k, v in overrides:
    if url_userinfo_re.search(v):
        continue
    clean[k] = (f"{clean[k]} {v}" if clean.get(k) else v) if op == "append" else v
clean["SPAWN_RELEASE_WORKER_TOKEN"] = token
os.execvpe(cmd[0], cmd, clean)
PYEOF
}

rust_triple_for() {
  case "$1" in
    linux/x86_64 | linux/aarch64) printf '%s-unknown-linux-gnu' "${1#linux/}" ;;
    *) die "unknown target: $1" ;;
  esac
}
arch_slug_for() {
  case "$1" in
    linux/x86_64 | linux/aarch64) printf '%s' "${1/\//-}" ;;
    *) die "unknown target: $1" ;;
  esac
}
detect_bundled_lld_dir() {
  local sysroot lld_dir
  sysroot=$(run_build_env rustc --print sysroot 2>/dev/null) || return 1
  lld_dir="$sysroot/lib/rustlib/$host_triple/bin/gcc-ld"
  [ -x "$lld_dir/ld.lld" ] && printf '%s' "$lld_dir"
}
resolve_aarch64_cross_tools() {
  local cc_bin="${CC_aarch64_unknown_linux_gnu:-}" ar_bin="${AR_aarch64_unknown_linux_gnu:-}"
  local ld_bin="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER:-}"
  [ -n "$cc_bin" ] || cc_bin=$(command -v aarch64-linux-gnu-zigcc 2>/dev/null || command -v aarch64-linux-gnu-gcc 2>/dev/null || true)
  [ -n "$ar_bin" ] || ar_bin=$(command -v aarch64-linux-gnu-zigar 2>/dev/null || command -v aarch64-linux-gnu-ar 2>/dev/null || true)
  [ -n "$ld_bin" ] || ld_bin="$cc_bin"
  [ -n "$cc_bin" ] || die "cross-compiling linux/aarch64 requires aarch64-linux-gnu-zigcc, aarch64-linux-gnu-gcc, or CC_aarch64_unknown_linux_gnu"
  [ -n "$ar_bin" ] || die "cross-compiling linux/aarch64 requires aarch64-linux-gnu-zigar, aarch64-linux-gnu-ar, or AR_aarch64_unknown_linux_gnu"
  printf '%s\n%s\n%s\n' "$cc_bin" "$ar_bin" "$ld_bin"
}
check_target_toolchain() {
  local target=$1 triple sysroot
  triple=$(rust_triple_for "$target")
  sysroot=$(run_build_env rustc --print sysroot 2>/dev/null) || die "rustc --print sysroot failed"
  [ -d "$sysroot/lib/rustlib/$triple/lib" ] || die "Rust stdlib missing for $triple under $sysroot"
  if [ "$target" != "$host_target" ]; then
    [ "$target" = "linux/aarch64" ] || die "cross-compilation from $host_target to $target is not configured"
    resolve_aarch64_cross_tools >/dev/null
  fi
}

verify_elf_arch() {
  python3 - "$1" "$2" <<'PYEOF'
import struct, sys
path, target = sys.argv[1], sys.argv[2]
expected = {"linux/x86_64": 62, "linux/aarch64": 183}[target]
hdr = open(path, "rb").read(20)
if len(hdr) < 20 or hdr[:4] != b"\x7fELF":
    raise SystemExit(f"{path} is not an ELF binary")
if hdr[4] != 2 or hdr[5] != 1:
    raise SystemExit(f"{path} must be 64-bit little-endian ELF (class={hdr[4]}, data={hdr[5]})")
em = struct.unpack("<H", hdr[18:20])[0]
if em != expected:
    raise SystemExit(f"{path} ELF e_machine={em} does not match {target} (expected {expected})")
PYEOF
}

validate_release_tarball() {
  python3 - "$1" <<'PYEOF'
import stat, sys, tarfile
path, reg = sys.argv[1], 0
with tarfile.open(path, "r:gz") as tf:
    members = tf.getmembers()
    if not members:
        raise SystemExit(f"{path} is empty")
    for m in members:
        name = m.name
        if name.startswith("/") or "\\" in name:
            raise SystemExit(f"{path}: illegal member path {name!r}")
        trimmed = name[2:] if name.startswith("./") else name
        if any(p == ".." for p in trimmed.split("/") if p):
            raise SystemExit(f"{path}: path traversal member {name!r}")
        if not (m.isfile() or m.isdir()):
            raise SystemExit(f"{path}: disallowed non-regular/non-dir member {name!r}")
        if m.mode & (stat.S_ISUID | stat.S_ISGID):
            raise SystemExit(f"{path}: setuid/setgid bit disallowed on {name!r}")
        if m.isfile():
            reg += 1
if reg == 0:
    raise SystemExit(f"{path}: contains no regular files")
PYEOF
}

build_version_from_commit() {
  local repo=$1 commit=$2 ws_ver rev_count
  ws_ver=$(run_unlocked git -C "$repo" show "${commit}:Cargo.toml" 2>/dev/null | python3 -c '
import re, sys
m = re.search(r"(?ms)^\[workspace\.package\]\s.*?^version\s*=\s*\"([^\"]+)\"", sys.stdin.read())
print(m.group(1) if m else "0.1.0")
')
  rev_count=$(run_unlocked git -C "$repo" rev-list --first-parent --count "$commit") ||
    die "could not count first-parent commits at $commit"
  [[ "$rev_count" =~ ^[0-9]+$ ]] && [ "$rev_count" -ge 1 ] || die "invalid first-parent commit count '$rev_count'"
  if [[ "$ws_ver" =~ ^([0-9]+)\.([0-9]+)\.0$ ]]; then printf '%s\n' "${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.${rev_count}"
  else printf '%s\n' "$ws_ver"
  fi
}
build_version_from_tag() {
  if [[ "$1" =~ ^v?([0-9]+\.[0-9]+\.[0-9]+)-.+ ]]; then printf '%s\n' "${BASH_REMATCH[1]}"
  else printf '%s\n' "${1#v}"
  fi
}
infer_gh_repo() {
  local url
  url=$(run_unlocked git -C "$1" remote get-url origin 2>/dev/null || true)
  if [[ "$url" =~ github\.com[:/]([^/]+/[^/.]+)(\.git)?$ ]]; then printf '%s' "${BASH_REMATCH[1]}"; fi
}
gh_state_query() { # <not_found_regex> <desc> <gh args...>
  local re=$1 desc=$2 out_msg rc=0
  shift 2
  out_msg=$(run_net gh "$@" 2>&1) || rc=$?
  if [ "$rc" -eq 0 ]; then printf 'exists'; return 0; fi
  if printf '%s' "$out_msg" | grep -qiE "$re"; then printf 'missing'; return 0; fi
  die "failed to query $desc (rc=$rc): $(redact_url "$out_msg" | head -c 240)"
}
gh_tag_commit_sha() {
  local repo=$1 t=$2 ref_json obj_type obj_sha
  ref_json=$(run_net gh api "repos/${repo}/git/ref/tags/${t}") || return 1
  obj_type=$(printf '%s' "$ref_json" | jq -r '.object.type // empty')
  obj_sha=$(printf '%s' "$ref_json" | jq -r '.object.sha // empty')
  if [ "$obj_type" = "tag" ] && [ -n "$obj_sha" ]; then
    obj_sha=$(run_net gh api "repos/${repo}/git/tags/${obj_sha}" | jq -r '.object.sha // empty') || return 1
  fi
  printf '%s' "$obj_sha"
}
web_cache_valid() { [ -f "$1/.complete" ] && [ -f "$1/dist/index.html" ]; }
web_deps_valid() { [ -f "$1/.complete" ] && [ -d "$1/node_modules" ] && [ -x "$1/node_modules/.bin/tsc" ] && [ -x "$1/node_modules/.bin/vite" ]; }

t_total_start=$(now_ms)
acquire_lock 9 "$cache_dir/release.lock" LOCK_FALLBACK_DIR

# 1. Sync & pin exact full commit in fixed-path clean checkout
t_sync_start=$(now_ms)
repo_dir="$cache_dir/repo"
if [ ! -d "$repo_dir/.git" ]; then
  say "initializing clean release checkout at $repo_dir"
  run_net git clone --no-checkout "$source_repo" "$repo_dir"
else
  run_unlocked git -C "$repo_dir" remote set-url origin "$source_repo"
fi

target_commit=""
if [[ "$sha_arg" =~ ^[0-9a-fA-F]{40}$ ]]; then
  target_commit=$(printf '%s' "$sha_arg" | tr '[:upper:]' '[:lower:]')
elif [ "$source_is_local" -eq 1 ]; then
  target_commit=$(run_unlocked git -C "$source_repo" rev-parse --verify --end-of-options "${sha_arg}^{commit}" 2>/dev/null) ||
    die "could not resolve ref '$sha_arg' in local --source-repo $source_repo_safe"
fi

if [ -n "$target_commit" ]; then
  if ! full_sha=$(run_unlocked git -C "$repo_dir" rev-parse --verify --end-of-options "${target_commit}^{commit}" 2>/dev/null); then
    say "fetching $target_commit from $source_repo_safe"
    if [ "$source_is_local" -eq 1 ]; then
      run_unlocked git -C "$repo_dir" fetch --no-tags -- origin "$target_commit" 2>/dev/null ||
        run_unlocked git -C "$repo_dir" fetch --no-tags -- origin "$sha_arg" 2>/dev/null ||
        die "could not fetch commit '$target_commit' from $source_repo_safe"
    else
      run_net git -C "$repo_dir" fetch --no-tags -- origin "$target_commit" ||
        die "could not fetch commit '$target_commit' from $source_repo_safe"
    fi
    full_sha=$(run_unlocked git -C "$repo_dir" rev-parse --verify --end-of-options "${target_commit}^{commit}" 2>/dev/null) ||
      die "commit '$target_commit' unavailable after fetching $source_repo_safe"
  fi
else
  say "fetching ref '$sha_arg' from $source_repo_safe"
  run_net git -C "$repo_dir" fetch --no-tags -- origin "$sha_arg" || die "could not fetch ref '$sha_arg' from $source_repo_safe"
  [ -f "$repo_dir/.git/FETCH_HEAD" ] || die "missing FETCH_HEAD after fetching '$sha_arg'"
  fetch_lines=$(awk 'NF > 0 { c++ } END { print c + 0 }' "$repo_dir/.git/FETCH_HEAD")
  [ "$fetch_lines" -eq 1 ] || die "ref '$sha_arg' resolved to $fetch_lines fetch entries (expected exactly 1)"
  full_sha=$(run_unlocked git -C "$repo_dir" rev-parse --verify --end-of-options "FETCH_HEAD^{commit}" 2>/dev/null) ||
    die "fetched ref '$sha_arg' did not resolve to a commit"
fi

[ "$(run_unlocked git -C "$repo_dir" rev-parse --is-shallow-repository)" != "true" ] ||
  die "release checkout $repo_dir is shallow; full git history is required"

short_sha=${full_sha:0:12}
tag_sha=${full_sha:0:8}
commit_epoch=$(run_unlocked git -C "$repo_dir" show -s --format=%ct "$full_sha")
[[ "$commit_epoch" =~ ^[0-9]+$ ]] || die "could not read commit timestamp for $full_sha"
commit_ms=$((commit_epoch * 1000))

if [ "$dry_run" -eq 0 ]; then
  run_unlocked git -C "$repo_dir" checkout --quiet --force --detach "$full_sha"
  run_unlocked git -C "$repo_dir" clean -fdx -q
fi
t_sync_ms=$(($(now_ms) - t_sync_start))

if [ -z "$tag" ]; then
  build_ver=$(build_version_from_commit "$repo_dir" "$full_sha")
  tag="v${build_ver}-${tag_sha}"
else
  build_ver=$(build_version_from_tag "$tag")
fi
[ -n "$out_dir" ] || out_dir="$cache_dir/out/$tag"
mkdir -p -- "$out_dir"
out_dir=$(cd -- "$out_dir" && pwd -P)
[ "$out_dir" != "$repo_dir" ] || die "--out-dir cannot equal cache repo dir"

for tool in cargo rustc jq; do command -v "$tool" >/dev/null 2>&1 || die "$tool not found on PATH"; done
for t in "${targets[@]}"; do check_target_toolchain "$t"; done
if [ "$publish" -eq 1 ]; then
  command -v gh >/dev/null 2>&1 || die "--publish requires gh on PATH"
  [ -n "$gh_repo" ] || gh_repo=$(infer_gh_repo "$repo_dir")
  [ -n "$gh_repo" ] || die "--publish requires --repo <owner/name>"
fi

web_tree_sha=$(run_unlocked git -C "$repo_dir" rev-parse "${full_sha}:web" 2>/dev/null) || die "commit $full_sha has no web/ tree"
web_cache_slot="$cache_dir/web-cache/$web_tree_sha"
web_cache_hit=0
if web_cache_valid "$web_cache_slot"; then web_cache_hit=1; fi

if [ "$dry_run" -eq 1 ]; then
  say "dry-run ok: sha=$full_sha tag=$tag version=$build_ver mode=$mode targets=${targets[*]} jobs=$jobs" \
    "($jobs_per_target/target) web_cache_hit=$web_cache_hit cache_dir=$cache_dir out_dir=$out_dir publish=$publish"
  exit 0
fi

if [ "$publish" -eq 1 ]; then
  rel_state=$(gh_state_query 'release not found|HTTP 404' "GitHub release '$tag' in $gh_repo" release view "$tag" --repo "$gh_repo") || exit 1
  [ "$rel_state" != "exists" ] || die "GitHub release '$tag' already exists in $gh_repo"
  tag_state=$(gh_state_query 'HTTP 404|"status"[[:space:]]*:[[:space:]]*"404"|"message"[[:space:]]*:[[:space:]]*"Not Found"' \
    "remote Git tag '$tag' in $gh_repo" api "repos/${gh_repo}/git/ref/tags/${tag}") || exit 1
  [ "$tag_state" != "exists" ] || die "remote Git tag '$tag' already exists in $gh_repo"
fi

# 2. Parallel build phase
t_build_start=$(now_ms)
log_dir=$(mktemp -d "$cache_dir/run-logs.XXXXXX")
SCRATCH_DIRS+=("$log_dir")
bundled_lld_dir=""
if bundled_lld_dir=$(detect_bundled_lld_dir); then say "using bundled LLD from $bundled_lld_dir for native builds"; fi

build_rust_target() {
  exec 8>&- 9>&-
  export SPAWN_RELEASE_WORKER_TOKEN="$RUN_WORKER_TOKEN"
  local target=$1 triple tgt_dir t0
  triple=$(rust_triple_for "$target")
  tgt_dir="$cache_dir/target-${mode}-${triple}"
  mkdir -p -- "$tgt_dir"
  local -a cargo_args=(build --release --locked --bin spawn --bin spawn-hc --bin spawn-node-gateway --target "$triple")
  [ "$offline" -eq 0 ] || cargo_args+=(--offline)
  local -a env_args=("CARGO_TARGET_DIR=$tgt_dir" "CARGO_BUILD_JOBS=$jobs_per_target" \
    "SPAWN_BUILD_SHA=$short_sha" "SPAWN_BUILD_VERSION=$build_ver")
  if [ "$mode" = "fast" ]; then
    env_args+=("CARGO_PROFILE_RELEASE_LTO=off" "CARGO_PROFILE_RELEASE_CODEGEN_UNITS=64" \
      "CARGO_PROFILE_RELEASE_STRIP=symbols" "CARGO_INCREMENTAL=1")
  else
    env_args+=("CARGO_INCREMENTAL=0")
  fi
  if [ "$target" != "$host_target" ]; then
    if [ "$target" = "linux/aarch64" ]; then
      mapfile -t cross_tools < <(resolve_aarch64_cross_tools)
      env_args+=("CC_aarch64_unknown_linux_gnu=${cross_tools[0]}" \
        "AR_aarch64_unknown_linux_gnu=${cross_tools[1]}" \
        "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=${cross_tools[2]}")
    fi
  elif [ -n "$bundled_lld_dir" ]; then
    env_args+=("RUSTFLAGS+=-C link-arg=-fuse-ld=lld -C link-arg=-B$bundled_lld_dir")
  fi
  t0=$(now_ms)
  (cd -- "$repo_dir" && run_build_env "${env_args[@]}" cargo "${cargo_args[@]}")
  printf '%s' "$(($(now_ms) - t0))" > "$log_dir/cargo-$(arch_slug_for "$target").ms"
}

build_web_if_needed() {
  exec 8>&- 9>&-
  export SPAWN_RELEASE_WORKER_TOKEN="$RUN_WORKER_TOKEN"
  local t0
  t0=$(now_ms)
  command -v node >/dev/null 2>&1 || die "node is required to run web/test/liveTopics.test.ts"
  if [ -f "$repo_dir/web/test/liveTopics.test.ts" ]; then
    (cd -- "$repo_dir/web" && run_build_env node --test test/liveTopics.test.ts)
  fi
  if [ "$web_cache_hit" -eq 1 ]; then
    printf '%s' "$(($(now_ms) - t0))" > "$log_dir/web.ms"
    return 0
  fi
  command -v pnpm >/dev/null 2>&1 || die "pnpm is required to build changed web/ tree"
  [ -f "$repo_dir/web/pnpm-lock.yaml" ] || die "missing $repo_dir/web/pnpm-lock.yaml"
  local web_installer="$repo_dir/scripts/web-install.sh"
  [ -f "$web_installer" ] || web_installer="$script_dir/web-install.sh"
  [ -f "$web_installer" ] || die "web-install.sh not found"
  local lock_sha web_deps_dir work_web deps_tmp="" stage_slot=""
  lock_sha=$({
    sha256_of "$repo_dir/web/package.json"
    sha256_of "$repo_dir/web/pnpm-lock.yaml"
    [ ! -f "$repo_dir/web/pnpm-workspace.yaml" ] || sha256_of "$repo_dir/web/pnpm-workspace.yaml"
  } | python3 -c 'import hashlib, sys; print(hashlib.sha256(sys.stdin.buffer.read()).hexdigest())')
  web_deps_dir="$cache_dir/web-deps/$lock_sha"
  work_web=$(mktemp -d "$cache_dir/web-build.XXXXXX")
  cleanup_web_sub() {
    [ -z "${work_web-}" ] || rmtree "$work_web"
    [ -z "${deps_tmp-}" ] || rmtree "$deps_tmp"
    [ -z "${stage_slot-}" ] || rmtree "$stage_slot"
  }
  trap cleanup_web_sub EXIT
  run_unlocked git -C "$repo_dir" archive "$full_sha" web | tar -x -C "$work_web"
  ln -s "$repo_dir/crates" "$work_web/crates"
  if ! web_deps_valid "$web_deps_dir"; then
    deps_tmp=$(mktemp -d "$cache_dir/web-deps-tmp.XXXXXX")
    cp -- "$work_web/web/package.json" "$work_web/web/pnpm-lock.yaml" "$deps_tmp/"
    [ ! -f "$work_web/web/pnpm-workspace.yaml" ] || cp -- "$work_web/web/pnpm-workspace.yaml" "$deps_tmp/"
    local net_flag="--prefer-offline"
    [ "$offline" -eq 0 ] || net_flag="--offline"
    run_build_env sh "$web_installer" "$deps_tmp" "$net_flag" --strict=web
    touch "$deps_tmp/.complete"
    mkdir -p -- "$(dirname -- "$web_deps_dir")"
    rmtree "$web_deps_dir"
    mv "$deps_tmp" "$web_deps_dir"
    deps_tmp=""
  fi
  ln -s "$web_deps_dir/node_modules" "$work_web/web/node_modules"
  (
    cd -- "$work_web/web"
    run_build_env ./node_modules/.bin/tsc --noEmit
    run_build_env ./node_modules/.bin/vite build --config vite.config.ts --configLoader runner --logLevel warn \
      --outDir "$work_web/dist" --emptyOutDir
  )
  stage_slot=$(mktemp -d "$cache_dir/web-stage.XXXXXX")
  mv "$work_web/dist" "$stage_slot/dist"
  touch "$stage_slot/.complete"
  mkdir -p -- "$(dirname -- "$web_cache_slot")"
  rmtree "$web_cache_slot"
  mv "$stage_slot" "$web_cache_slot"
  stage_slot=""
  printf '%s' "$(($(now_ms) - t0))" > "$log_dir/web.ms"
}

declare -A build_pids=()
for t in "${targets[@]}"; do
  slug=$(arch_slug_for "$t")
  build_rust_target "$t" >"$log_dir/cargo-$slug.log" 2>&1 &
  build_pids["cargo-$slug"]=$!
  record_bg_pid "${build_pids["cargo-$slug"]}"
done
build_web_if_needed >"$log_dir/web.log" 2>&1 &
build_pids["web"]=$!
record_bg_pid "${build_pids["web"]}"

build_failed=0
for key in "${!build_pids[@]}"; do
  rc=0
  pid=${build_pids[$key]}
  wait "$pid" || rc=$?
  unset "ACTIVE_BG_STARTS[$pid]"
  if [ "$rc" -ne 0 ]; then
    warn "build step '$key' failed (rc=$rc); tail of log:"
    tail -n 40 "$log_dir/$key.log" >&2 || true
    build_failed=1
  fi
done
[ "$build_failed" -eq 0 ] || die "one or more parallel build jobs failed"
t_build_ms=$(($(now_ms) - t_build_start))
web_ms=$(cat "$log_dir/web.ms" 2>/dev/null || echo 0)

# 3. Stage & verify each architecture inside a run-private staging dir
t_stage_start=$(now_ms)
run_stage=$(mktemp -d "$cache_dir/stage.XXXXXX")
SCRATCH_DIRS+=("$run_stage")
manifest_builder="$script_dir/fleet-build-manifest.sh"
[ -x "$manifest_builder" ] || manifest_builder="$repo_dir/scripts/fleet-build-manifest.sh"
[ -x "$manifest_builder" ] || die "fleet-build-manifest.sh not found"

bin_dir_for() {
  local triple
  triple=$(rust_triple_for "$1")
  printf '%s/target-%s-%s/%s/release' "$cache_dir" "$mode" "$triple" "$triple"
}
verify_arch_binaries() {
  local dir=$1 target=$2 b
  for b in spawn spawn-hc spawn-node-gateway; do
    [ -x "$dir/$b" ] || die "missing executable binary $dir/$b"
    verify_elf_arch "$dir/$b" "$target" || die "ELF arch verification failed for $dir/$b ($target)"
  done
}
verify_staged_dir() {
  local dir=$1 target=$2
  verify_arch_binaries "$dir" "$target"
  validate_release_tarball "$dir/web.tar.gz" || die "web.tar.gz failed tarball contract in $dir"
  (cd -- "$dir" && sha256_check_strict SHA256SUMS >/dev/null) || die "SHA256SUMS check failed in $dir"
}

ordered_targets=()
if [ -n "${seen_targets[$host_target]+x}" ]; then ordered_targets+=("$host_target"); fi
for t in "${targets[@]}"; do [ "$t" = "$host_target" ] || ordered_targets+=("$t"); done

primary_target=${ordered_targets[0]}
primary_slug=$(arch_slug_for "$primary_target")
primary_stage="$run_stage/$primary_slug"
primary_bin_dir=$(bin_dir_for "$primary_target")
verify_arch_binaries "$primary_bin_dir" "$primary_target"

primary_manifest_args=(--mode control-plane --bin-dir "$primary_bin_dir" --web-dir "$web_cache_slot/dist"
  --feature-root "$repo_dir" --scanned-at-ms "$commit_ms" --out-dir "$primary_stage")
if [ "$primary_target" != "$host_target" ]; then
  [ -n "$spawn_bin_override" ] || die "building non-host target $primary_target without $host_target requires --spawn-bin"
  [ -x "$spawn_bin_override" ] || die "--spawn-bin is not executable: $spawn_bin_override"
  primary_manifest_args+=(--spawn-bin "$spawn_bin_override")
fi
run_build_env "$manifest_builder" "${primary_manifest_args[@]}"
verify_staged_dir "$primary_stage" "$primary_target"
if [ "$primary_target" = "$host_target" ]; then
  run_build_env "$primary_stage/spawn" --version >/dev/null || die "smoke test failed for $primary_stage/spawn --version"
fi

for t in "${ordered_targets[@]:1}"; do
  slug=$(arch_slug_for "$t")
  sec_stage="$run_stage/$slug"
  sec_bin_dir=$(bin_dir_for "$t")
  verify_arch_binaries "$sec_bin_dir" "$t"
  run_build_env "$manifest_builder" --mode control-plane --bin-dir "$sec_bin_dir" --web-dir "$web_cache_slot/dist" \
    --feature-coverage "$primary_stage/feature-coverage.json" --feature-landings "$primary_stage/feature-landings.json" \
    --feature-truth "$primary_stage/feature-truth.json" --feature-registry "$primary_stage/registry.json" --out-dir "$sec_stage"
  verify_staged_dir "$sec_stage" "$t"

  tar_name="spawn-${slug}.tar.gz"
  tar_opts=()
  if tar --version 2>/dev/null | grep -q 'GNU tar'; then
    tar_opts=(--sort=name --owner=0 --group=0 --numeric-owner --mtime=@0)
  fi
  tar -c "${tar_opts[@]}" -C "$sec_stage" -f - . | gzip -n -9 > "$run_stage/$tar_name"
  validate_release_tarball "$run_stage/$tar_name" || die "$tar_name failed tarball contract"
  sums_name="SHA256SUMS.${slug#linux-}"
  printf '%s  %s\n' "$(sha256_of "$run_stage/$tar_name")" "$tar_name" > "$run_stage/$sums_name"
  (cd -- "$run_stage" && sha256_check_strict "$sums_name" >/dev/null) || die "checksum verification failed for $tar_name"
done
t_stage_ms=$(($(now_ms) - t_stage_start))

# 4. Optional atomic draft publish strictly from run-private staging dir
t_publish_ms=0
if [ "$publish" -eq 1 ]; then
  t_pub_start=$(now_ms)
  if [ -z "$notes" ]; then
    notes="Verified release for ${full_sha} ($(run_unlocked git -C "$repo_dir" show -s --format=%s "$full_sha"))."
  fi
  publish_dir="$primary_stage"
  if [ -n "${seen_targets[linux/x86_64]+x}" ]; then publish_dir="$run_stage/linux-x86_64"; fi
  pub_assets=("$publish_dir/SHA256SUMS" "$publish_dir/feature-coverage.json" "$publish_dir/feature-landings.json"
    "$publish_dir/feature-truth.json" "$publish_dir/registry.json" "$publish_dir/spawn" "$publish_dir/spawn-hc"
    "$publish_dir/spawn-node-gateway" "$publish_dir/web.tar.gz")
  has_dual_aarch64=0
  if [ -n "${seen_targets[linux/x86_64]+x}" ] && [ -n "${seen_targets[linux/aarch64]+x}" ]; then
    has_dual_aarch64=1
    pub_assets+=("$run_stage/spawn-linux-aarch64.tar.gz" "$run_stage/SHA256SUMS.aarch64")
  fi
  run_net gh api -X POST "repos/${gh_repo}/git/refs" -f "ref=refs/tags/${tag}" -f "sha=${full_sha}" >/dev/null ||
    die "failed to atomically create remote Git tag '$tag' at $full_sha in $gh_repo"
  run_net gh release create "$tag" --draft --verify-tag --repo "$gh_repo" --target "$full_sha" \
    --title "$tag" --notes "$notes" "${pub_assets[@]}"
  published_commit=$(gh_tag_commit_sha "$gh_repo" "$tag") || die "could not resolve reserved Git tag '$tag'"
  [ "$published_commit" = "$full_sha" ] || die "reserved tag '$tag' points to $published_commit instead of $full_sha"
  verify_dir=$(mktemp -d "$cache_dir/verify-pub.XXXXXX")
  SCRATCH_DIRS+=("$verify_dir")
  run_net gh release download "$tag" --repo "$gh_repo" -p SHA256SUMS -D "$verify_dir"
  cmp -s "$publish_dir/SHA256SUMS" "$verify_dir/SHA256SUMS" || die "draft SHA256SUMS mismatch"
  if [ "$has_dual_aarch64" -eq 1 ]; then
    run_net gh release download "$tag" --repo "$gh_repo" -p SHA256SUMS.aarch64 -D "$verify_dir"
    cmp -s "$run_stage/SHA256SUMS.aarch64" "$verify_dir/SHA256SUMS.aarch64" || die "draft SHA256SUMS.aarch64 mismatch"
  fi
  run_net gh release edit "$tag" --repo "$gh_repo" --draft=false
  t_publish_ms=$(($(now_ms) - t_pub_start))
fi

# 5. Promote finalized release set into --out-dir under dedicated lock
acquire_lock 8 "$out_dir/.release-out.lock" OUT_LOCK_FALLBACK_DIR
declare -A keep_out_entries=()
for t in "${ordered_targets[@]}"; do
  slug=$(arch_slug_for "$t")
  keep_out_entries["$slug"]=1
  dest_tmp="$out_dir/${slug}.tmp.$$"
  rmtree "$dest_tmp"
  cp -a "$run_stage/$slug" "$dest_tmp"
  rmtree "$out_dir/$slug"
  mv "$dest_tmp" "$out_dir/$slug"
done
for t in "${ordered_targets[@]:1}"; do
  slug=$(arch_slug_for "$t")
  for f in "spawn-${slug}.tar.gz" "SHA256SUMS.${slug#linux-}"; do
    keep_out_entries["$f"]=1
    cp -- "$run_stage/$f" "$out_dir/${f}.tmp.$$"
    mv -f -- "$out_dir/${f}.tmp.$$" "$out_dir/$f"
  done
done
for stale in linux-x86_64 linux-aarch64 spawn-linux-x86_64.tar.gz spawn-linux-aarch64.tar.gz SHA256SUMS.x86_64 SHA256SUMS.aarch64; do
  if [ -z "${keep_out_entries[$stale]+x}" ] && [ -e "$out_dir/$stale" ]; then
    rmtree "$out_dir/$stale"
    rm -f -- "$out_dir/$stale"
  fi
done
release_out_lock

t_total_ms=$(($(now_ms) - t_total_start))
cargo_summary=""
for t in "${targets[@]}"; do
  slug=$(arch_slug_for "$t")
  ms=$(cat "$log_dir/cargo-$slug.ms" 2>/dev/null || echo 0)
  cargo_summary="${cargo_summary:+$cargo_summary }cargo_${slug}=${ms}ms"
done
say "done: tag=$tag version=$build_ver sha=$short_sha mode=$mode targets=${targets[*]} out=$out_dir"
say "timings: sync=${t_sync_ms}ms build=${t_build_ms}ms (${cargo_summary} web=${web_ms}ms web_hit=${web_cache_hit}) stage=${t_stage_ms}ms publish=${t_publish_ms}ms total=${t_total_ms}ms"
