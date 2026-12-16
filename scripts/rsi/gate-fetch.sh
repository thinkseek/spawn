#!/bin/sh
# Resolve, verify, or install a trusted standalone spawn-gate/spawn-check release binary.
set -eu

PATH=/usr/local/bin:/usr/bin:/bin
export PATH

usage() {
    cat >&2 <<'EOF'
usage: gate-fetch.sh [--platform <linux-x86_64|linux-aarch64>] [--check-manifest]
       gate-fetch.sh [--platform <linux-x86_64|linux-aarch64>]
           --verify-file <spawn-gate|spawn-check> <absolute-path>
       gate-fetch.sh [--platform <linux-x86_64|linux-aarch64>]
           --install-to <spawn-gate|spawn-check> <absolute-destination>
       gate-fetch.sh [--platform <linux-x86_64|linux-aarch64>]
           <spawn-gate|spawn-check>
EOF
    exit 2
}

fail() {
    echo "gate-fetch: $*" >&2
    exit 1
}

strict_executable() {
    case "$1" in /*) ;; *) return 1 ;; esac
    [ ! -L "$1" ] && [ -f "$1" ] && [ -x "$1" ]
}

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
manifest=$script_dir/../../deploy/gate/pin-manifest.json

mode=fetch
tool=
platform=
platform_explicit=0
verify_path=
install_dest=
while [ "$#" -gt 0 ]; do
    arg=$1
    shift
    case "$arg" in
    --platform)
        [ "$#" -gt 0 ] || usage
        platform=$1
        shift
        platform_explicit=1
        ;;
    --platform=*)
        platform=${arg#--platform=}
        platform_explicit=1
        ;;
    --check-manifest) mode=manifest ;;
    --verify-file)
        mode=verify
        [ "$#" -ge 2 ] || usage
        tool=$1
        verify_path=$2
        shift 2
        ;;
    --install-to)
        mode=install
        [ "$#" -ge 2 ] || usage
        tool=$1
        install_dest=$2
        shift 2
        ;;
    --)
        [ "$#" -eq 1 ] || usage
        [ -z "$tool" ] && [ "$mode" = fetch ] || usage
        tool=$1
        shift
        ;;
    -*) usage ;;
    *)
        [ -z "$tool" ] && [ "$mode" = fetch ] || usage
        tool=$arg
        ;;
    esac
done
case "$mode:$tool" in
manifest: | fetch:spawn-gate | fetch:spawn-check | verify:spawn-gate | verify:spawn-check | install:spawn-gate | install:spawn-check) ;;
*) usage ;;
esac
if [ "$platform_explicit" = 1 ]; then
    case "$platform" in
    linux-x86_64 | linux-aarch64) ;;
    *) fail "--platform must be one of: linux-x86_64 linux-aarch64 (got: $platform)" ;;
    esac
fi

override=
if [ "$platform_explicit" = 0 ] && { [ "$mode" = fetch ] || [ "$mode" = install ]; }; then
    case "$tool" in
    spawn-gate) override=${SPAWN_GATE_BIN:-} ;;
    spawn-check) override=${SPAWN_CHECK_BIN:-} ;;
    esac
    if [ "$mode" = fetch ] && [ -n "$override" ]; then
        strict_executable "$override" ||
            fail "$tool override must be an absolute, regular, non-symlink executable file: $override"
        printf '%s\n' "$override"
        exit 0
    fi
fi

if [ "$mode" != manifest ] && [ "$platform_explicit" = 0 ]; then
    host_os=$(uname -s) || fail "cannot detect the host operating system"
    host_arch=$(uname -m) || fail "cannot detect the host architecture"
    [ "$host_os" = Linux ] || fail "unsupported operating system: $host_os (only Linux is pinned)"
    case "$host_arch" in
    x86_64) platform=linux-x86_64 ;;
    aarch64 | arm64) platform=linux-aarch64 ;;
    *) fail "unsupported Linux architecture: $host_arch (only x86_64 and aarch64 are pinned)" ;;
    esac
fi
if [ "$mode" != manifest ] && [ -z "$platform" ]; then
    fail "cannot select a pinned platform for $tool"
fi

metadata=$(
    python3 -I - "$manifest" "$tool" "$platform" <<'PY'
import json, re, sys
from pathlib import Path

manifest_path, tool, platform = sys.argv[1:]
try:
    doc = json.loads(Path(manifest_path).read_text(encoding="utf-8"))
except (OSError, UnicodeError, json.JSONDecodeError) as exc:
    raise SystemExit(f"gate-fetch: cannot read pin manifest {manifest_path}: {exc}")

expected_scalars = {
    "repo": "thinkseek/spawn-gate",
    "version": "v0.2.0",
    "release_url": "https://github.com/thinkseek/spawn-gate/releases/tag/v0.2.0",
    "commit_sha": "3e88b35b5d1a8c0a728f55952c49462c6ae3ce21",
    "tag_object_sha": "5f0c59ea7bf8491b30a434b6b94709ffee1864b0",
    "linking": "static-musl",
}
if not isinstance(doc, dict) or set(doc) != set(expected_scalars) | {"assets"}:
    raise SystemExit("gate-fetch: pin manifest has an invalid top-level structure")
for k, v in expected_scalars.items():
    if doc[k] != v:
        raise SystemExit(f"gate-fetch: pin manifest {k} does not match the verified release")

assets = doc["assets"]
platforms = {"linux-x86_64", "linux-aarch64"}
tools = {"spawn-gate", "spawn-check"}
if not isinstance(assets, dict) or set(assets) != platforms:
    raise SystemExit("gate-fetch: pin manifest must contain exactly both Linux architectures")

seen, u64_max = set(), (1 << 64) - 1
for p in sorted(platforms):
    pa = assets[p]
    if not isinstance(pa, dict) or set(pa) != tools:
        raise SystemExit(f"gate-fetch: {p} must contain exactly both tools")
    for t in sorted(tools):
        pin = pa[t]
        if not isinstance(pin, dict) or set(pin) != {"sha256", "size"}:
            raise SystemExit(f"gate-fetch: {t}/{p} has an invalid pin")
        digest, size = pin["sha256"], pin["size"]
        if not isinstance(digest, str) or re.fullmatch(r"[0-9a-f]{64}", digest) is None:
            raise SystemExit(f"gate-fetch: {t}/{p} sha256 must be 64 lowercase hex characters")
        if len(set(digest)) == 1:
            raise SystemExit(f"gate-fetch: {t}/{p} sha256 is a placeholder")
        if type(size) is not int or size <= 0 or size > u64_max:
            raise SystemExit(f"gate-fetch: {t}/{p} size must be a positive integer no larger than u64::MAX ({u64_max})")
        if digest in seen:
            raise SystemExit("gate-fetch: release assets must not share a SHA-256 digest")
        seen.add(digest)

if not tool:
    print(f"ok: {doc['repo']} {doc['version']}: 4 verified asset pins")
else:
    pin = assets[platform][tool]
    print(doc["repo"], doc["version"], f"{tool}-{platform}", pin["sha256"], pin["size"], sep="\n")
PY
) || exit 1

if [ "$mode" = manifest ]; then
    printf '%s\n' "$metadata"
    exit 0
fi

old_ifs=$IFS
IFS='
'
set -- $metadata
IFS=$old_ifs
[ "$#" -eq 5 ] || fail "manifest parser returned malformed metadata"
repo=$1
version=$2
asset=$3
expected_sha=$4
expected_size=$5

file_matches() {
    match_path=$1
    case "$match_path" in /*) ;; *) return 1 ;; esac
    [ ! -L "$match_path" ] && [ -f "$match_path" ] || return 1
    match_size=$(wc -c <"$match_path") || return 1
    [ "$match_size" -eq "$expected_size" ] || return 1
    match_sum=$(sha256sum -- "$match_path" 2>/dev/null) || return 1
    [ "${match_sum%% *}" = "$expected_sha" ]
}

verify_file_fd() {
    python3 -I - "$1" "$2" "$3" <<'PY'
import hashlib, os, stat, sys

path, expected_size_s, expected_sha = sys.argv[1:4]
try:
    expected_size = int(expected_size_s, 10)
except ValueError:
    raise SystemExit("gate-fetch: internal error: expected size is not an integer")
if expected_size < 0:
    raise SystemExit("gate-fetch: internal error: expected size is negative")

flags = os.O_RDONLY | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0)
try:
    fd = os.open(path, flags)
except OSError as exc:
    raise SystemExit(f"gate-fetch: cannot open verify file {path} with O_NOFOLLOW: {exc}")
try:
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        raise SystemExit(f"gate-fetch: verify target {path} is not a regular file")
    digest, total = hashlib.sha256(), 0
    while True:
        chunk = os.read(fd, 1024 * 1024)
        if not chunk:
            break
        digest.update(chunk)
        total += len(chunk)
    if total != expected_size:
        raise SystemExit(f"gate-fetch: verify file {path} is {total} bytes but the pin names {expected_size}")
    if digest.hexdigest() != expected_sha:
        raise SystemExit(f"gate-fetch: verify file {path} SHA-256 does not match the pinned digest")
finally:
    os.close(fd)
PY
}

if [ "$mode" = verify ]; then
    verify_file_fd "$verify_path" "$expected_size" "$expected_sha" ||
        fail "$tool file does not match the pinned size and SHA-256: $verify_path"
    exit 0
fi

validate_install_destination() {
    case "$install_dest" in /*) ;; *) fail "install destination must be an absolute path: $install_dest" ;; esac
    [ ! -L "$install_dest" ] && [ ! -d "$install_dest" ] ||
        fail "install destination must not be a directory or symlink: $install_dest"
    install_parent=$(dirname -- "$install_dest")
    [ -d "$install_parent" ] && [ ! -L "$install_parent" ] ||
        fail "install destination parent must be a real non-symlink directory: $install_parent"
}

temporary_dir=
temporary_file=
cleanup_temporary() {
    [ -z "$temporary_file" ] || rm -f -- "$temporary_file" 2>/dev/null || :
    [ -z "$temporary_dir" ] || rmdir -- "$temporary_dir" 2>/dev/null || :
}
trap cleanup_temporary EXIT
trap 'cleanup_temporary; exit 1' HUP INT TERM

install_verified() {
    install_source=$1
    validate_install_destination
    temporary_dir=$(mktemp -d "$install_parent/.gate-install.XXXXXX") ||
        fail "cannot create a private install directory beside $install_dest"
    temporary_file=$temporary_dir/$asset
    cp -- "$install_source" "$temporary_file" || fail "cannot copy verified $tool into private staging"
    chmod 0755 -- "$temporary_file" || fail "cannot mark staged $tool executable"
    file_matches "$temporary_file" || fail "staged $tool copy changed during installation"
    validate_install_destination
    mv -f -T -- "$temporary_file" "$install_dest" ||
        fail "cannot atomically install verified $tool at $install_dest"
    temporary_file=
    rmdir -- "$temporary_dir" || fail "cannot remove private install staging directory"
    temporary_dir=
    file_matches "$install_dest" || fail "installed $tool failed exact size/SHA-256 verification"
    strict_executable "$install_dest" || fail "installed $tool is not a strict executable"
    printf '%s\n' "$install_dest"
}

emit_cached() {
    if [ "$mode" = install ]; then
        install_verified "$cached"
    else
        printf '%s\n' "$cached"
    fi
}

if [ "$mode" = install ]; then
    validate_install_destination
    if [ -n "$override" ]; then
        strict_executable "$override" ||
            fail "$tool override must be an absolute, regular, non-symlink executable file: $override"
        file_matches "$override" || fail "$tool override does not match the pinned release: $override"
        install_verified "$override"
        exit 0
    fi
fi

cache_base=${SPAWN_GATE_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/spawn-gate}
case "$cache_base" in
/*) ;;
*) fail "SPAWN_GATE_CACHE (or XDG_CACHE_HOME) must be absolute: $cache_base" ;;
esac
cache_dir=$cache_base/$version
cached=$cache_dir/$asset
umask 077

python3 -I - "$cache_dir" "$cached" <<'PY'
import os, stat, sys

cache_dir, cached = sys.argv[1:3]
if not os.path.isabs(cache_dir):
    raise SystemExit("gate-fetch: cache path is not absolute")
uid = os.getuid()
current = os.path.sep
parts = [p for p in cache_dir.split(os.path.sep) if p]
for idx, part in enumerate(parts):
    current = os.path.join(current, part)
    try:
        info = os.lstat(current)
    except FileNotFoundError:
        try:
            os.mkdir(current, 0o700)
        except FileExistsError:
            pass
        try:
            info = os.lstat(current)
        except OSError as exc:
            raise SystemExit(f"gate-fetch: cannot create cache component {current}: {exc}")
    except OSError as exc:
        raise SystemExit(f"gate-fetch: cannot inspect cache component {current}: {exc}")
    if stat.S_ISLNK(info.st_mode) or not stat.S_ISDIR(info.st_mode):
        raise SystemExit(f"gate-fetch: cache component is not a real directory: {current}")
    if idx == len(parts) - 1:
        if info.st_uid != uid:
            raise SystemExit(f"gate-fetch: cache directory is not owned by this UID: {current}")
        if stat.S_IMODE(info.st_mode) != 0o700:
            raise SystemExit(f"gate-fetch: cache directory must already be mode 0700: {current}")
    else:
        if info.st_uid not in (0, uid):
            raise SystemExit(f"gate-fetch: cache ancestor has an untrusted owner: {current}")
        if info.st_mode & 0o022 and not info.st_mode & stat.S_ISVTX:
            raise SystemExit(f"gate-fetch: cache ancestor is group/other-writable and non-sticky: {current}")

try:
    info = os.lstat(cached)
except FileNotFoundError:
    raise SystemExit(0)
except OSError as exc:
    raise SystemExit(f"gate-fetch: cannot inspect cached asset {cached}: {exc}")
if stat.S_ISLNK(info.st_mode) or stat.S_ISDIR(info.st_mode):
    raise SystemExit(f"gate-fetch: cache destination must not be a directory or symlink: {cached}")
if not stat.S_ISREG(info.st_mode):
    raise SystemExit(f"gate-fetch: cached asset is not a regular non-symlink file: {cached}")
if info.st_uid != uid:
    raise SystemExit(f"gate-fetch: cached asset is not owned by this UID: {cached}")
if info.st_mode & 0o022:
    raise SystemExit(f"gate-fetch: cached asset is group/other-writable: {cached}")
if info.st_nlink != 1:
    raise SystemExit(f"gate-fetch: cached asset must have exactly one hard link: {cached}")
PY

if file_matches "$cached"; then
    chmod 0755 -- "$cached" || fail "cannot make cached binary executable: $cached"
    strict_executable "$cached" || fail "cached binary failed the strict executable check: $cached"
    emit_cached
    exit 0
fi

command -v sha256sum >/dev/null 2>&1 || fail "sha256sum is required for fail-closed verification"
temporary_dir=$(mktemp -d "$cache_dir/.fetch.XXXXXX") || fail "cannot create a private download directory"
temporary_file=$temporary_dir/$asset

url=https://github.com/$repo/releases/download/$version/$asset
downloaded=
if command -v curl >/dev/null 2>&1; then
    if curl -fsSL "$url" -o "$temporary_file"; then
        downloaded=1
    else
        echo "gate-fetch: curl download failed for $url" >&2
    fi
fi
if [ -z "$downloaded" ] && command -v gh >/dev/null 2>&1; then
    rm -f -- "$temporary_file" || fail "cannot remove partial curl download: $temporary_file"
    echo "gate-fetch: trying gh release download for $repo $version $asset" >&2
    if gh release download "$version" --repo "$repo" --pattern "$asset" --dir "$temporary_dir" >&2; then
        downloaded=1
    fi
fi
[ -n "$downloaded" ] || fail "cannot download $asset (install curl or gh, or seed the verified cache)"
file_matches "$temporary_file" || fail "downloaded $asset does not match the pinned size and SHA-256"

chmod 0755 -- "$temporary_file" || fail "cannot mark verified asset executable: $asset"
mv -f -T -- "$temporary_file" "$cached" || fail "cannot atomically install verified asset: $cached"
temporary_file=
rmdir -- "$temporary_dir" || fail "cannot remove private download directory"
temporary_dir=
file_matches "$cached" || fail "installed asset failed final size/SHA-256 verification: $cached"
strict_executable "$cached" || fail "installed asset is not a strict executable: $cached"
emit_cached
