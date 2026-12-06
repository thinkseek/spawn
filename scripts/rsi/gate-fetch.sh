#!/bin/sh
# Resolve, verify, or install a trusted standalone spawn-gate release binary.
#
# Explicit operator overrides are accepted only as absolute, regular,
# non-symlink executable files. Otherwise this script selects the host asset,
# reuses an already-verified cache entry, or downloads the exact release asset
# into a private temporary directory. Both byte size and SHA-256 must match the
# owner-protected manifest before the binary is installed with an atomic rename.
# Downloaded content is never sourced or passed to a shell interpreter.
#
# `--platform <linux-x86_64|linux-aarch64>` strictly selects one pinned
# architecture asset (used by the dual-arch controller packaging); when omitted
# the host architecture is detected with `uname -m`. An explicit platform never
# consults the host SPAWN_GATE_BIN/SPAWN_CHECK_BIN override, so a native-arch
# override cannot be copied into the other architecture's slot.
set -eu

# Core verification tools must not come from a candidate checkout's PATH. The
# release is Linux-only, so the standard system locations are sufficient for
# the parser, hashes, downloader, and atomic rename. Callers such as
# move-check.py additionally remove candidate-owned entries before invoking us.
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
    case "$1" in
    /*) ;;
    *) return 1 ;;
    esac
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
# Options may appear in any order and alongside any mode; `--platform` is a
# closed set that strictly selects one pinned architecture asset.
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
    --check-manifest)
        mode=manifest
        ;;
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
        if [ -n "$tool" ] || [ "$mode" != fetch ]; then usage; fi
        tool=$1
        shift
        ;;
    -*)
        usage
        ;;
    *)
        # The only bare positional is the tool name in fetch mode.
        if [ -n "$tool" ] || [ "$mode" != fetch ]; then
            usage
        fi
        tool=$arg
        ;;
    esac
done
case "$mode:$tool" in
manifest:) ;;
fetch:spawn-gate | fetch:spawn-check | verify:spawn-gate | verify:spawn-check | install:spawn-gate | install:spawn-check) ;;
*) usage ;;
esac
if [ "$platform_explicit" = 1 ]; then
    case "$platform" in
    linux-x86_64 | linux-aarch64) ;;
    *) fail "--platform must be one of: linux-x86_64 linux-aarch64 (got: $platform)" ;;
    esac
fi

# Explicit injection is part of the ordinary fetch trust contract, not a PATH
# lookup. Install mode is stronger: even an override must match the release
# before its bytes are copied into a controller or invocation-private staging
# directory. Verify mode never consults an override or the cache. An explicit
# --platform strictly resolves that architecture's pin and ignores the host
# SPAWN_GATE_BIN/SPAWN_CHECK_BIN override: an override is the controller host's
# native-arch pin path and must never be copied into the other arch's slot.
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
# Manifest mode with no explicit platform leaves platform empty; the Python
# validator then reports all four pins. Every other mode now has a platform.
if [ "$mode" != manifest ] && [ -z "$platform" ]; then
    fail "cannot select a pinned platform for $tool"
fi

# Python's isolated mode keeps a candidate checkout's json.py or other local
# modules out of the trust-root parser. Validate the complete four-asset closed
# domain even when only one asset is requested.
metadata=$(
    python3 -I - "$manifest" "$tool" "$platform" <<'PY'
import json
import re
import sys
from pathlib import Path

manifest_path, tool, platform = sys.argv[1:]
try:
    document = json.loads(Path(manifest_path).read_text(encoding="utf-8"))
except (OSError, UnicodeError, json.JSONDecodeError) as exc:
    raise SystemExit(f"gate-fetch: cannot read pin manifest {manifest_path}: {exc}")

if not isinstance(document, dict) or set(document) != {
    "repo", "version", "release_url", "commit_sha", "tag_object_sha", "linking", "assets"
}:
    raise SystemExit("gate-fetch: pin manifest has an invalid top-level structure")
expected_scalars = {
    "repo": "thinkseek/spawn-gate",
    "version": "v0.1.1",
    "release_url": "https://github.com/thinkseek/spawn-gate/releases/tag/v0.1.1",
    "commit_sha": "a7ed7202c44538d7b07eef2c6751f139f8ea12c4",
    "tag_object_sha": "7b7e3febba945a878ed7bdc2803443b50fb985f4",
    "linking": "static-musl",
}
for key, expected in expected_scalars.items():
    if document[key] != expected:
        raise SystemExit(f"gate-fetch: pin manifest {key} does not match the verified release")

assets = document["assets"]
expected_platforms = {"linux-x86_64", "linux-aarch64"}
expected_tools = {"spawn-gate", "spawn-check"}
if not isinstance(assets, dict) or set(assets) != expected_platforms:
    raise SystemExit("gate-fetch: pin manifest must contain exactly both Linux architectures")

seen_digests = set()
for asset_platform in sorted(expected_platforms):
    platform_assets = assets[asset_platform]
    if not isinstance(platform_assets, dict) or set(platform_assets) != expected_tools:
        raise SystemExit(f"gate-fetch: {asset_platform} must contain exactly both tools")
    for asset_tool in sorted(expected_tools):
        pin = platform_assets[asset_tool]
        if not isinstance(pin, dict) or set(pin) != {"sha256", "size"}:
            raise SystemExit(f"gate-fetch: {asset_tool}/{asset_platform} has an invalid pin")
        digest = pin["sha256"]
        size = pin["size"]
        if not isinstance(digest, str) or re.fullmatch(r"[0-9a-f]{64}", digest) is None:
            raise SystemExit(f"gate-fetch: {asset_tool}/{asset_platform} sha256 must be 64 lowercase hex characters")
        if len(set(digest)) == 1:
            raise SystemExit(f"gate-fetch: {asset_tool}/{asset_platform} sha256 is a placeholder")
        # The closed-domain manifest is shared with the Rust pin parser, whose
        # size field is u64: reject Python arbitrary-precision integers above
        # u64::MAX here so the two validators accept exactly the same domain
        # (issue #534 round-3 parity item 2).
        u64_max = (1 << 64) - 1
        if type(size) is not int or size <= 0 or size > u64_max:
            raise SystemExit(f"gate-fetch: {asset_tool}/{asset_platform} size must be a positive integer no larger than u64::MAX ({u64_max})")
        if digest in seen_digests:
            raise SystemExit("gate-fetch: release assets must not share a SHA-256 digest")
        seen_digests.add(digest)

if not tool:
    print(f"ok: {document['repo']} {document['version']}: 4 verified asset pins")
else:
    pin = assets[platform][tool]
    print(document["repo"])
    print(document["version"])
    print(f"{tool}-{platform}")
    print(pin["sha256"])
    print(pin["size"])
PY
) || exit 1

if [ "$mode" = manifest ]; then
    printf '%s\n' "$metadata"
    exit 0
fi

# Every emitted field is a fixed token or validated integer/hex value, so a
# newline split is unambiguous and cannot introduce shell evaluation.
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

# Silent probe used for cache hits, explicit verification, temporary copies,
# and final installed files. Size is checked independently of content so
# truncated or appended data is rejected before hashing.
file_matches() {
    match_path=$1
    case "$match_path" in
    /*) ;;
    *) return 1 ;;
    esac
    [ ! -L "$match_path" ] && [ -f "$match_path" ] || return 1
    match_size=$(wc -c <"$match_path") || return 1
    [ "$match_size" -eq "$expected_size" ] || return 1
    match_sum=$(sha256sum -- "$match_path" 2>/dev/null) || return 1
    match_sum=${match_sum%% *}
    [ "$match_sum" = "$expected_sha" ]
}

# verify_file_fd <path> <expected-size> <expected-sha>: the --verify-file
# path hardened against symlink swaps and TOCTOU between the type/size/hash
# checks (issue #534). The path is opened exactly ONCE with O_NOFOLLOW (so a
# symlinked final component fails the open with ELOOP instead of being
# followed), the descriptor is fstat'd to prove a regular file, and the byte
# count and SHA-256 are computed by reading that SAME descriptor to EOF.
# The size compared is the count actually read from the opened inode, so a
# concurrent append/truncate cannot split the checks across two path opens.
# File contents are never printed; only a non-zero status / a stderr reason.
verify_file_fd() {
    python3 -I - "$1" "$2" "$3" <<'PY'
import hashlib
import os
import stat
import sys

path, expected_size_s, expected_sha = sys.argv[1], sys.argv[2], sys.argv[3]
try:
    expected_size = int(expected_size_s, 10)
except ValueError:
    raise SystemExit("gate-fetch: internal error: expected size is not an integer")
if expected_size < 0:
    raise SystemExit("gate-fetch: internal error: expected size is negative")

flags = os.O_RDONLY | os.O_NOFOLLOW
if hasattr(os, "O_CLOEXEC"):
    flags |= os.O_CLOEXEC
try:
    fd = os.open(path, flags)
except OSError as exc:
    raise SystemExit(f"gate-fetch: cannot open verify file {path} with O_NOFOLLOW: {exc}")
try:
    st = os.fstat(fd)
    if not stat.S_ISREG(st.st_mode):
        raise SystemExit(f"gate-fetch: verify target {path} is not a regular file")
    digest = hashlib.sha256()
    total = 0
    while True:
        chunk = os.read(fd, 1024 * 1024)
        if not chunk:
            break
        digest.update(chunk)
        total += len(chunk)
    if total != expected_size:
        raise SystemExit(
            f"gate-fetch: verify file {path} is {total} bytes but the pin names {expected_size}"
        )
    actual_sha = digest.hexdigest()
    if actual_sha != expected_sha:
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

# Install destinations are explicit files, never directories to descend into.
# mv -T below provides the same non-directory guarantee if the name changes
# after this check: an existing real directory fails and a symlink itself is
# replaced rather than followed. An initial symlink or directory is refused.
validate_install_destination() {
    case "$install_dest" in
    /*) ;;
    *) fail "install destination must be an absolute path: $install_dest" ;;
    esac
    [ ! -L "$install_dest" ] && [ ! -d "$install_dest" ] ||
        fail "install destination must not be a directory or symlink: $install_dest"
    install_parent=$(dirname -- "$install_dest")
    [ -d "$install_parent" ] && [ ! -L "$install_parent" ] ||
        fail "install destination parent must be a real non-symlink directory: $install_parent"
}

temporary_dir=
temporary_file=
cleanup_temporary() {
    if [ -n "$temporary_file" ]; then
        rm -f -- "$temporary_file" 2>/dev/null || :
    fi
    if [ -n "$temporary_dir" ]; then
        rmdir -- "$temporary_dir" 2>/dev/null || :
    fi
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

    # Revalidate the pathname immediately before the atomic non-directory
    # replacement, then verify the actual destination bytes, not just source.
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
umask 077

# Create and validate one component at a time. No existing component may be a
# symlink. Every ancestor must be owned by root or this UID and must not be
# group/other-writable unless protected by the sticky bit. The version cache
# itself must already belong to this UID and be exactly mode 0700: chmod after
# accepting a shared writable directory cannot revoke another process's open
# descriptors. Only genuine ancestors such as /tmp may be writable and sticky.
# These rules prevent cache-tree swaps and cross-UID writes between verification
# and copying.
python3 -I - "$cache_dir" <<'PY'
import os
import stat
import sys

path = sys.argv[1]
if not os.path.isabs(path):
    raise SystemExit("gate-fetch: cache path is not absolute")
uid = os.getuid()
current = os.path.sep
parts = [part for part in path.split(os.path.sep) if part]
for index, part in enumerate(parts):
    current = os.path.join(current, part)
    final = index == len(parts) - 1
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
    if final:
        if info.st_uid != uid:
            raise SystemExit(f"gate-fetch: cache directory is not owned by this UID: {current}")
        if stat.S_IMODE(info.st_mode) != 0o700:
            raise SystemExit(f"gate-fetch: cache directory must already be mode 0700: {current}")
    else:
        if info.st_uid not in (0, uid):
            raise SystemExit(f"gate-fetch: cache ancestor has an untrusted owner: {current}")
        if info.st_mode & 0o022 and not info.st_mode & stat.S_ISVTX:
            raise SystemExit(f"gate-fetch: cache ancestor is group/other-writable and non-sticky: {current}")
PY
cached=$cache_dir/$asset
[ ! -L "$cached" ] && [ ! -d "$cached" ] ||
    fail "cache destination must not be a directory or symlink: $cached"

# A private parent is not enough if the cached file itself is writable by
# another UID or hardlinked into another directory. Check its inode before the
# size/digest hit test; malformed cache entries fail closed rather than being
# silently trusted or replaced.
if [ -e "$cached" ]; then
    python3 -I - "$cached" <<'PY'
import os
import stat
import sys

path = sys.argv[1]
try:
    info = os.lstat(path)
except OSError as exc:
    raise SystemExit(f"gate-fetch: cannot inspect cached asset {path}: {exc}")
if not stat.S_ISREG(info.st_mode) or stat.S_ISLNK(info.st_mode):
    raise SystemExit(f"gate-fetch: cached asset is not a regular non-symlink file: {path}")
if info.st_uid != os.getuid():
    raise SystemExit(f"gate-fetch: cached asset is not owned by this UID: {path}")
if info.st_mode & 0o022:
    raise SystemExit(f"gate-fetch: cached asset is group/other-writable: {path}")
if info.st_nlink != 1:
    raise SystemExit(f"gate-fetch: cached asset must have exactly one hard link: {path}")
PY
fi

if file_matches "$cached"; then
    chmod 0755 -- "$cached" || fail "cannot make cached binary executable: $cached"
    strict_executable "$cached" || fail "cached binary failed the strict executable check: $cached"
    if [ "$mode" = install ]; then
        install_verified "$cached"
    else
        printf '%s\n' "$cached"
    fi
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
    # curl may have left a partial asset. gh must see an empty private
    # directory rather than refusing to overwrite that unverified residue.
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
if [ "$mode" = install ]; then
    install_verified "$cached"
else
    printf '%s\n' "$cached"
fi
