#!/bin/sh
# Manage Spawn's SHA-256-verified, relocatable gate toolchain bundle.
set -eu

PATH=/usr/local/bin:/usr/bin:/bin
export PATH

usage() {
    cat >&2 <<'EOF'
usage: gate-toolchain.sh --check-manifest
       gate-toolchain.sh install [--dest /data00/spawn-gate-toolchain] [--tarball <file>] [--platform linux-x86_64]
       gate-toolchain.sh doctor [--root /data00/spawn-gate-toolchain/current]
       gate-toolchain.sh config-snippet [--root /data00/spawn-gate-toolchain/current]
EOF
    exit 2
}

fail() { echo "gate-toolchain: $*" >&2; exit 1; }
rmtree() {
    [ -n "${1:-}" ] || return 0
    python3 -I -c 'import os, shutil, sys
p = sys.argv[1]
if os.path.islink(p): os.unlink(p)
elif os.path.isdir(p): shutil.rmtree(p, ignore_errors=True)
elif os.path.exists(p): os.unlink(p)' "$1"
}

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
manifest=$script_dir/../../deploy/gate/toolchain-manifest.json

[ "$#" -gt 0 ] || usage
cmd=$1
shift
dest=/data00/spawn-gate-toolchain
root=/data00/spawn-gate-toolchain/current
tarball=
platform=

while [ "$#" -gt 0 ]; do
    case "$1" in
    --dest) [ "$#" -ge 2 ] || usage; dest=$2; shift 2 ;;
    --dest=*) dest=${1#--dest=}; shift ;;
    --root) [ "$#" -ge 2 ] || usage; root=$2; shift 2 ;;
    --root=*) root=${1#--root=}; shift ;;
    --tarball) [ "$#" -ge 2 ] || usage; tarball=$2; shift 2 ;;
    --tarball=*) tarball=${1#--tarball=}; shift ;;
    --platform) [ "$#" -ge 2 ] || usage; platform=$2; shift 2 ;;
    --platform=*) platform=${1#--platform=}; shift ;;
    *) usage ;;
    esac
done

detect_platform() {
    if [ -n "$platform" ]; then printf '%s\n' "$platform"; return 0; fi
    [ "$(uname -s)" = Linux ] || fail "only Linux is supported"
    case "$(uname -m)" in
    x86_64) printf 'linux-x86_64\n' ;;
    *) fail "unsupported architecture: $(uname -m)" ;;
    esac
}

parse_manifest() {
    python3 -I - "$manifest" "${1:-}" <<'PY'
import json, re, sys
from pathlib import Path

mpath, plat = sys.argv[1], sys.argv[2]
doc = json.loads(Path(mpath).read_text(encoding="utf-8"))
req_top = {"repo", "tag", "version", "release_url", "glibc_floor", "assets", "tools"}
if not isinstance(doc, dict) or set(doc) != req_top:
    raise SystemExit("gate-toolchain: invalid top-level manifest keys")
if doc["repo"] != "thinkseek/spawn-gate":
    raise SystemExit("gate-toolchain: unexpected repo")
for k in ("tag", "version", "glibc_floor"):
    if not isinstance(doc[k], str) or not doc[k]:
        raise SystemExit(f"gate-toolchain: empty {k}")
if doc["release_url"] != f"https://github.com/{doc['repo']}/releases/tag/{doc['tag']}":
    raise SystemExit("gate-toolchain: release_url mismatch")
assets, tools = doc["assets"], doc["tools"]
req_tools = {"rustc", "postgres", "node", "pnpm", "git", "jq", "python3"}
if not isinstance(tools, dict) or set(tools) != req_tools or any(not isinstance(v, str) or not v for v in tools.values()):
    raise SystemExit("gate-toolchain: tools map must pin rustc/postgres/node/pnpm/git/jq/python3")
if not isinstance(assets, dict) or "linux-x86_64" not in assets:
    raise SystemExit("gate-toolchain: assets must include linux-x86_64")
u64_max = (1 << 64) - 1
for p, a in assets.items():
    if not isinstance(a, dict) or set(a) != {"filename", "sha256", "size"}:
        raise SystemExit(f"gate-toolchain: invalid asset entry for {p}")
    if not isinstance(a["filename"], str) or "/" in a["filename"] or not a["filename"].endswith(".tar.gz"):
        raise SystemExit(f"gate-toolchain: invalid filename for {p}")
    sha = a["sha256"]
    if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-f]{64}", sha) or len(set(sha)) == 1:
        raise SystemExit(f"gate-toolchain: invalid sha256 for {p}")
    if type(a["size"]) is not int or a["size"] <= 0 or a["size"] > u64_max:
        raise SystemExit(f"gate-toolchain: invalid size for {p}")
if not plat:
    print(f"ok: {doc['repo']} {doc['tag']} ({doc['version']}): {len(assets)} verified bundle asset(s)")
else:
    if plat not in assets:
        raise SystemExit(f"gate-toolchain: platform {plat} not in manifest")
    a = assets[plat]
    print(doc["repo"], doc["tag"], doc["version"], a["filename"], a["sha256"], a["size"], sep="\n")
PY
}

verify_and_audit_tarball() {
    python3 -I - "$1" "$2" "$3" <<'PY'
import hashlib, os, posixpath, stat, sys, tarfile

path, exp_size_s, exp_sha = sys.argv[1:4]
exp_size = int(exp_size_s, 10)
fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | getattr(os, "O_CLOEXEC", 0))
try:
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        raise SystemExit(f"gate-toolchain: not a regular file: {path}")
    h, total = hashlib.sha256(), 0
    while True:
        chunk = os.read(fd, 1024 * 1024)
        if not chunk:
            break
        h.update(chunk)
        total += len(chunk)
finally:
    os.close(fd)
if total != exp_size:
    raise SystemExit(f"gate-toolchain: size mismatch ({total} != {exp_size})")
if h.hexdigest() != exp_sha:
    raise SystemExit(f"gate-toolchain: sha256 mismatch ({h.hexdigest()} != {exp_sha})")
with tarfile.open(path, "r:gz") as tf:
    for m in tf.getmembers():
        if os.path.isabs(m.name) or ".." in m.name.split("/"):
            raise SystemExit(f"gate-toolchain: unsafe tar path: {m.name}")
        if m.issym() or m.islnk():
            if os.path.isabs(m.linkname):
                raise SystemExit(f"gate-toolchain: absolute link in tar: {m.name} -> {m.linkname}")
            base = "" if m.islnk() else posixpath.dirname(m.name)
            norm = posixpath.normpath(posixpath.join(base, m.linkname))
            if norm == ".." or norm.startswith("../"):
                raise SystemExit(f"gate-toolchain: escaping link in tar: {m.name} -> {m.linkname}")
        elif not (m.isfile() or m.isdir()):
            raise SystemExit(f"gate-toolchain: unsupported tar entry: {m.name}")
PY
}

run_doctor() {
    (
    doc_root=$1
    [ -d "$doc_root" ] || fail "bundle root does not exist: $doc_root"
    doc_root=$(CDPATH= cd -- "$doc_root" && pwd -P)
    [ -x "$doc_root/bin/bwrap" ] || fail "missing executable $doc_root/bin/bwrap"
    for pg_prog in postgres initdb; do
        [ ! -L "$doc_root/pg/bin/$pg_prog" ] && [ -f "$doc_root/pg/bin/$pg_prog" ] && [ -x "$doc_root/pg/bin/$pg_prog" ] ||
            fail "pg/bin/$pg_prog must be a regular non-symlink executable"
    done
    probe_tmp=$(mktemp -d "${TMPDIR:-/tmp}/gate-tc-doctor.XXXXXX")
    probe_out=$probe_tmp/toolchain.probe
    pg_work=$probe_tmp/pg-work
    pg_cache=$probe_tmp/pg-cache
    mkdir -p "$pg_cache"
    trap 'rmtree "$probe_tmp"' EXIT
    trap 'rmtree "$probe_tmp"; exit 1' INT TERM HUP
    "$doc_root/bin/bwrap" \
        --ro-bind / / --dev /dev --proc /proc --tmpfs /home --tmpfs /tmp \
        --unshare-all --die-with-parent --clearenv \
        --setenv PATH "$doc_root/bin:/usr/bin" --setenv HOME /tmp --setenv LANG C.UTF-8 \
        /usr/bin/sh -eu -c '
            for tool in "rustc -vV" "cargo -V" "node --version" "psql -V" "git --version" \
                "python3 -V" "jq --version"; do
                $tool 2>&1
                echo "${tool%% *}: $?"
            done
            echo "server: none"
            rustc --version >/dev/null
            rustdoc --version >/dev/null
            cargo clippy --version >/dev/null
            rustfmt --version >/dev/null
            pnpm --version >/dev/null
            git --attr-source=HEAD merge-tree --help >/dev/null
            python3 -I -c "import ssl, sqlite3, json, hashlib, shutil"
        ' >"$probe_out"
    pnpm_ver=$("$doc_root/bin/bwrap" --ro-bind / / --dev /dev --proc /proc --tmpfs /home --tmpfs /tmp \
        --unshare-all --die-with-parent --clearenv --setenv PATH "$doc_root/bin:/usr/bin" --setenv HOME /tmp \
        /usr/bin/sh -eu -c 'pnpm --version')
    python3 -I - "$manifest" "$probe_out" "$pnpm_ver" <<'PY'
import json, sys
from pathlib import Path

tools = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))["tools"]
out = Path(sys.argv[2]).read_text(encoding="utf-8")
pnpm_ver = sys.argv[3].strip()
checks = [
    ("rustc", f"release: {tools['rustc']}"),
    ("postgres", f"psql (PostgreSQL) {tools['postgres']}"),
    ("node", f"v{tools['node']}"),
    ("git", f"git version {tools['git']}"),
    ("jq", f"jq-{tools['jq']}"),
    ("python3", f"Python {tools['python3']}"),
]
for name, needle in checks:
    if needle not in out:
        raise SystemExit(f"gate-toolchain: doctor mismatch for {name} (expected {needle!r})")
if pnpm_ver != tools["pnpm"]:
    raise SystemExit(f"gate-toolchain: doctor mismatch for pnpm ({pnpm_ver!r} != {tools['pnpm']!r})")
PY
    pg_id=$(
        PATH="$doc_root/bin:/usr/bin" XDG_CACHE_HOME="$pg_cache" SPAWN_GATE_PG_BIN="$doc_root/pg/bin" LANG=C.UTF-8
        export PATH XDG_CACHE_HOME SPAWN_GATE_PG_BIN LANG
        # shellcheck source=scripts/rsi/gate-pg.sh
        . "$script_dir/gate-pg.sh"
        trap 'gate_pg_stop' EXIT
        gate_pg_start "$pg_work" 2 >&2
        ver=$(PGHOST="$pg_work/socket" PGUSER=postgres PGPASSWORD="$gate_pg_password" PGDATABASE=spawn_test psql -XtAc "SHOW server_version_num;")
        jit=$(PGHOST="$pg_work/socket" PGUSER=postgres PGPASSWORD="$gate_pg_password" PGDATABASE=spawn_test psql -XtAc "SHOW jit;")
        [ "$ver" = "160016" ] || fail "unexpected PG server_version_num: $ver"
        [ "$jit" = "off" ] || fail "expected PG jit=off, got: $jit"
        gate_pg_stop
        printf '%s\n' "$gate_pg_id"
    )
    printf "server: the gate's own, programs %s\n" "$pg_id" >>"$probe_out"
    probe_sha=$(sha256sum <"$probe_out" | cut -d' ' -f1)
    printf 'doctor: ok root=%s pg_id=%s toolchain_probe_sha256=%s\n' "$doc_root" "$pg_id" "$probe_sha"
    cat "$probe_out"
    )
}

case "$cmd" in
--check-manifest | check-manifest)
    parse_manifest ""
    ;;
config-snippet)
    python3 -I - "$root" <<'PY'
import json, sys
r = sys.argv[1].rstrip("/")
print(json.dumps({
    "gate_path": f"{r}/bin:/usr/local/bin:/usr/bin:/bin",
    "gate_pg_bin": f"{r}/pg/bin",
    "rustup_home": f"{r}/rustup",
    "git": f"{r}/bin/git",
    "holds": {"pg": "16"},
}, indent=2))
PY
    ;;
doctor)
    run_doctor "$root"
    ;;
install)
    case "$dest" in /*) ;; *) fail "--dest must be absolute: $dest" ;; esac
    plat=$(detect_platform)
    meta=$(parse_manifest "$plat")
    old_ifs=$IFS
    IFS='
'
    # shellcheck disable=SC2086
    set -- $meta
    IFS=$old_ifs
    [ "$#" -eq 6 ] || fail "malformed manifest metadata"
    repo=$1 tag=$2 version=$3 filename=$4 sha=$5 size=$6
    releases=$dest/releases
    mkdir -p "$releases"
    dl_dir=
    stage_dir=$releases/.staging-$$
    trap 'rmtree "$stage_dir"; rmtree "$dl_dir"' EXIT INT TERM HUP
    rmtree "$stage_dir"
    mkdir -p "$stage_dir"
    if [ -n "$tarball" ]; then
        src_tar=$tarball
    else
        dl_dir=$releases/.download-$$
        rmtree "$dl_dir"
        mkdir -p "$dl_dir"
        src_tar=$dl_dir/$filename
        url=https://github.com/$repo/releases/download/$tag/$filename
        if ! curl -fsSL "$url" -o "$src_tar"; then
            rm -f -- "$src_tar"
            command -v gh >/dev/null 2>&1 || fail "download failed for $url"
            gh release download "$tag" --repo "$repo" --pattern "$filename" --dir "$dl_dir" >&2 ||
                fail "gh release download failed for $repo $tag $filename"
        fi
    fi
    verify_and_audit_tarball "$src_tar" "$size" "$sha"
    tar -xzf "$src_tar" -C "$stage_dir"
    run_doctor "$stage_dir"
    final_dir=$releases/$version
    old_dir=
    if [ -e "$final_dir" ] || [ -L "$final_dir" ]; then
        old_dir=$releases/.replaced-$$
        rmtree "$old_dir"
        mv -T -- "$final_dir" "$old_dir"
    fi
    mv -T -- "$stage_dir" "$final_dir"
    stage_dir=
    link_tmp=$dest/.current.tmp.$$
    rm -f -- "$link_tmp"
    ln -s "releases/$version" "$link_tmp"
    mv -Tf -- "$link_tmp" "$dest/current"
    rmtree "$old_dir"
    rmtree "$dl_dir"
    dl_dir=
    trap - EXIT INT TERM HUP
    printf 'installed: %s/current -> releases/%s\n' "$dest" "$version"
    ;;
*)
    usage
    ;;
esac
