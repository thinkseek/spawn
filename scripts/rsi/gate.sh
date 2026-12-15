#!/bin/sh
# Black-box gate judge for every landing (RSI or fleet; docs/fleet-architecture.md §10.2).
# usage: gate.sh [--base-only|--base-keys] <bare-repo> <base-commit> [<candidate-commit>] <scenarios-dir> [<scenario>]
# Exit: 0 verdict (or --base-only/--base-keys ok), 3 infra/config error, 4 base abort/disagree, 5 no_room, 6 host_fault/cannot_judge, 64 bad rev.
set -eu

# Raise soft RLIMIT_NOFILE to hard limit so stress tests inherit enough descriptors.
# shellcheck disable=SC3045
ulimit -n "$(ulimit -Hn)" 2>/dev/null || :

gate_root=$(cd "$(dirname "$0")/../.." && pwd) || { echo "gate: cannot resolve the directory of $0" >&2; exit 3; }
# Refuse trees under sandbox-masked roots BEFORE sourcing gate-bin.sh (standalone fixtures copy only gate.sh).
masked_root() {
    printf 'gate: refusing to run from %s: %s; the gate could not read its own scripts there (scripts/pg-url.sh) inside the sandbox, ' "$gate_root" "$1" >&2
    printf 'so its toolchain block would say "server: unreadable" and every base key it computed would be one no other host matches\n' >&2
    exit 3
}
case "$gate_root" in
/tmp | /tmp/* | /run | /run/* | /var/run | /var/run/* | /var/tmp | /var/tmp/*)
    masked_root "it is under /tmp, /run or /var/tmp, roots the sandbox empties" ;;
esac
case "${TMPDIR-}" in
'' | / | /tmp | /tmp/) ;;
*)
    tmpdir_root=$(cd "$TMPDIR" 2>/dev/null && pwd) || tmpdir_root=$TMPDIR
    case "$gate_root" in
    "$tmpdir_root" | "$tmpdir_root"/*)
        masked_root "it is under the host's TMPDIR ($tmpdir_root), which the sandbox empties too (TMPDIR is not /tmp)" ;;
    esac
    ;;
esac

base_only="" base_keys_only=""
case "${1-}" in
--base-only | --base-keys)
    mode_flag=$1
    shift
    [ $# -eq 3 ] || { echo "usage: gate.sh $mode_flag <bare-repo> <base-commit> <scenarios-dir>" >&2; exit 3; }
    if [ "$mode_flag" = --base-only ]; then base_only=1; else base_keys_only=1; fi
    set -- "$1" "$2" "$2" "$3"
    unset SPAWN_GATE_VERDICT
    ;;
esac

repo=$1 baseline=$2 candidate=$3 scenarios=$4 scenario=${5-}
while [ "${#scenarios}" -gt 1 ] && [ "${scenarios%/}" != "$scenarios" ]; do scenarios=${scenarios%/}; done

blank_revision() {
    blank_flat=$(printf '%s' "$1" | LC_ALL=C tr -d '\012')
    [ -z "$blank_flat" ] && return 0
    printf '%s' "$blank_flat" |
        LC_ALL=C grep -Eq '^([[:space:]]|…| | | | | | | | | | | | | | | | | |　)+$'
}
require_revision() { ! blank_revision "$2" || { echo "gate: $1 revision is empty or whitespace" >&2; exit 64; }; }
require_revision base "$baseline"
require_revision candidate "$candidate"
command -v bwrap >/dev/null 2>&1 || { echo "gate: bwrap is required to run candidate code" >&2; exit 3; }

# shellcheck source=scripts/disk.sh
. "$(dirname "$0")/../disk.sh"

rm_tree() {
    python3 -I -c 'import os, shutil, stat, sys
def unlock(path):
    try:
        st = os.lstat(path)
    except OSError:
        return
    if stat.S_ISLNK(st.st_mode):
        return
    mode = stat.S_IMODE(st.st_mode)
    if stat.S_ISDIR(st.st_mode):
        if (mode & 0o700) != 0o700:
            try:
                os.chmod(path, mode | 0o700)
            except OSError:
                pass
        try:
            with os.scandir(path) as entries:
                children = [entry.path for entry in entries]
        except OSError:
            children = []
        for child in children:
            unlock(child)
    elif stat.S_ISREG(st.st_mode) and (mode & 0o600) != 0o600:
        try:
            os.chmod(path, mode | 0o600)
        except OSError:
            pass
for path in sys.argv[1:]:
    if not os.path.lexists(path):
        continue
    try:
        st = os.lstat(path)
    except OSError:
        continue
    if stat.S_ISDIR(st.st_mode) and not stat.S_ISLNK(st.st_mode):
        unlock(path)
        shutil.rmtree(path, ignore_errors=True)
    else:
        try:
            os.unlink(path)
        except OSError:
            pass' "$@" 2>/dev/null || :
}

target_cache_helper() {
    [ -s "$work/target-cache.py" ] && return 0
    cat >"$work/target-cache.py" <<'PY'
import os, re, shutil, stat, sys


def fail(msg):
    print(msg)
    sys.exit(2)


def skip(msg):
    print(msg)
    sys.exit(3)


def remove_path(path):
    try:
        st = os.lstat(path)
    except OSError:
        return
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        try:
            os.unlink(path)
        except OSError:
            pass
        return

    def unlock(p):
        try:
            st = os.lstat(p)
        except OSError:
            return
        if stat.S_ISLNK(st.st_mode):
            return
        mode = stat.S_IMODE(st.st_mode)
        if stat.S_ISDIR(st.st_mode):
            if (mode & 0o700) != 0o700:
                try:
                    os.chmod(p, mode | 0o700)
                except OSError:
                    pass
            try:
                with os.scandir(p) as entries:
                    children = [entry.path for entry in entries]
            except OSError:
                children = []
            for child in children:
                unlock(child)
        elif stat.S_ISREG(st.st_mode) and (mode & 0o600) != 0o600:
            try:
                os.chmod(p, mode | 0o600)
            except OSError:
                pass

    unlock(path)
    shutil.rmtree(path, ignore_errors=True)


def check_dir(path, what):
    try:
        st = os.lstat(path)
    except OSError as exc:
        fail(f"{what} missing: {exc.strerror or exc}")
    if stat.S_ISLNK(st.st_mode):
        fail(f"{what} is a symlink")
    if not stat.S_ISDIR(st.st_mode):
        fail(f"{what} is not a directory")
    return st


def check_regular(path, what):
    try:
        st = os.lstat(path)
    except OSError as exc:
        fail(f"{what} missing: {exc.strerror or exc}")
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        fail(f"{what} is not a regular file")
    return st


def scan_no_symlinks(root):
    stack = [root]
    while stack:
        directory = stack.pop()
        try:
            with os.scandir(directory) as entries:
                items = list(entries)
        except OSError as exc:
            fail(f"unreadable seed entry {directory}: {exc.strerror or exc}")
        for entry in items:
            try:
                st = entry.stat(follow_symlinks=False)
            except OSError as exc:
                fail(f"unreadable seed entry {entry.path}: {exc.strerror or exc}")
            if stat.S_ISLNK(st.st_mode):
                fail(f"symlink in seed: {os.path.relpath(entry.path, root)}")
            if stat.S_ISDIR(st.st_mode):
                stack.append(entry.path)
            elif not stat.S_ISREG(st.st_mode):
                fail(f"special file in seed: {os.path.relpath(entry.path, root)}")


def copy_file(src, dst, mode):
    with open(src, "rb") as fsrc, open(dst, "xb") as fdst:
        shutil.copyfileobj(fsrc, fdst, 1024 * 1024)
    os.chmod(dst, mode)


def seed_tree(src, dst, kind, dst_dev, stats):
    os.mkdir(dst, 0o755)
    try:
        with os.scandir(src) as entries:
            items = sorted(entries, key=lambda entry: entry.name)
    except OSError as exc:
        fail(f"unreadable seed dir {src}: {exc.strerror or exc}")
    for entry in items:
        st = entry.stat(follow_symlinks=False)
        if stat.S_ISLNK(st.st_mode):
            fail(f"symlink in seed: {entry.path}")
        if stat.S_ISDIR(st.st_mode):
            seed_tree(entry.path, os.path.join(dst, entry.name), kind, dst_dev, stats)
            continue
        if not stat.S_ISREG(st.st_mode):
            fail(f"special file in seed: {entry.path}")
        mode = stat.S_IMODE(st.st_mode)
        target = os.path.join(dst, entry.name)
        if kind == "fingerprint":
            copy_file(entry.path, target, mode | 0o200)
            stats["copies"] += 1
            continue
        if mode & 0o222:
            fail(f"writable 3p file in seed: {entry.path}")
        if st.st_dev == dst_dev:
            try:
                os.link(entry.path, target, follow_symlinks=False)
                stats["hardlinks"] += 1
                continue
            except OSError:
                pass
        copy_file(entry.path, target, mode)
        stats["copies"] += 1


def cmd_seed(seed_root, target_dir, candidate_dir):
    check_dir(seed_root, "seed")
    seed_real = os.path.realpath(seed_root)
    if candidate_dir:
        cand_real = os.path.realpath(candidate_dir)
        if seed_real == cand_real or seed_real.startswith(cand_real + os.sep):
            fail("seed is inside the candidate tree")
    mode_path = os.path.join(seed_root, ".mode")
    if os.path.lexists(mode_path):
        check_regular(mode_path, "seed .mode")
        if os.lstat(mode_path).st_size > 64:
            fail("seed .mode is too large")
        with open(mode_path, encoding="utf-8", errors="replace") as handle:
            cache_mode = handle.read().strip()
        if cache_mode not in ("3p-ro", "ext4-3p-ro"):
            fail(f"seed .mode is {cache_mode!r}, not 3p-ro")
        seed_target = os.path.join(seed_root, "target")
    elif os.path.basename(os.path.normpath(seed_root)) == "target-seed":
        seed_target = seed_root
    else:
        fail("seed .mode is missing")
    scan_no_symlinks(seed_root)
    check_dir(seed_target, "seed target")
    seed_debug = os.path.join(seed_target, "debug")
    check_dir(seed_debug, "seed debug")
    seed_deps = os.path.join(seed_debug, "deps")
    check_dir(seed_deps, "seed deps")
    if os.path.lexists(target_dir):
        try:
            tst = os.lstat(target_dir)
        except OSError:
            tst = None
        if tst is None or stat.S_ISLNK(tst.st_mode) or not stat.S_ISDIR(tst.st_mode):
            skip("target path is not a directory")
        try:
            os.rmdir(target_dir)
        except OSError:
            skip("target already exists")
    parent = os.path.dirname(os.path.abspath(target_dir))
    staging = os.path.join(parent, f".{os.path.basename(target_dir)}.seed-{os.getpid()}")
    remove_path(staging)
    stats = {"hardlinks": 0, "copies": 0}
    try:
        os.mkdir(staging, 0o755)
        dst_dev = os.lstat(staging).st_dev
        for marker in (".rustc_info.json", "CACHEDIR.TAG"):
            src = os.path.join(seed_target, marker)
            if os.path.lexists(src):
                check_regular(src, f"seed {marker}")
                copy_file(src, os.path.join(staging, marker), 0o644)
                stats["copies"] += 1
        staging_debug = os.path.join(staging, "debug")
        os.mkdir(staging_debug, 0o755)
        seed_tree(seed_deps, os.path.join(staging_debug, "deps"), "ro", dst_dev, stats)
        fp_src = os.path.join(seed_debug, ".fingerprint")
        fp_dst = os.path.join(staging_debug, ".fingerprint")
        if os.path.lexists(fp_src):
            check_dir(fp_src, "seed fingerprint")
            seed_tree(fp_src, fp_dst, "fingerprint", dst_dev, stats)
        else:
            os.mkdir(fp_dst, 0o755)
        build_src = os.path.join(seed_debug, "build")
        if os.path.lexists(build_src):
            check_dir(build_src, "seed build")
            seed_tree(build_src, os.path.join(staging_debug, "build"), "ro", dst_dev, stats)
        os.rename(staging, target_dir)
    except SystemExit:
        remove_path(staging)
        raise
    except OSError as exc:
        remove_path(staging)
        fail(f"seed failed: {exc.strerror or exc}")
    print(f"hardlinks={stats['hardlinks']} copies={stats['copies']}")


def strip_toml_comment(line):
    quote = None
    out = []
    i = 0
    while i < len(line):
        ch = line[i]
        if quote:
            if quote == '"' and ch == "\\":
                out.append(ch)
                i += 1
                if i < len(line):
                    out.append(line[i])
                    i += 1
                continue
            if ch == quote:
                quote = None
            out.append(ch)
            i += 1
            continue
        if ch in ('"', "'"):
            quote = ch
        elif ch == "#":
            break
        out.append(ch)
        i += 1
    return "".join(out)


def parse_package_name(text):
    section = ""
    for raw in text.splitlines():
        line = strip_toml_comment(raw).strip()
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1].strip()
        elif section == "package":
            match = re.match(r"name\s*=\s*[\"']([^\"']+)[\"']", line)
            if match:
                return match.group(1)
    return None


def parse_members(text):
    section = ""
    collecting = False
    buf = []
    for raw in text.splitlines():
        line = strip_toml_comment(raw).strip()
        if not collecting and line.startswith("[") and line.endswith("]"):
            section = line[1:-1].strip()
        elif section == "workspace" and not collecting:
            match = re.match(r"members\s*=\s*(.*)", line)
            if match:
                rest = match.group(1)
                if "]" in rest:
                    return re.findall(r"[\"']([^\"']+)[\"']", rest.split("]", 1)[0])
                buf.append(rest)
                collecting = True
        elif collecting:
            if "]" in line:
                buf.append(line.split("]", 1)[0])
                break
            buf.append(line)
    return re.findall(r"[\"']([^\"']+)[\"']", " ".join(buf))


def read_text(path):
    try:
        with open(path, encoding="utf-8") as handle:
            return handle.read()
    except OSError:
        return None


def workspace_names(ws_root):
    variants = set()

    def add_name(name):
        if name:
            variants.add(name)
            variants.add(name.replace("-", "_"))

    root_toml = read_text(os.path.join(ws_root, "Cargo.toml"))
    if root_toml is None:
        return variants
    add_name(parse_package_name(root_toml))
    for member in parse_members(root_toml):
        if member == ".":
            continue
        if member.endswith("/*"):
            base = os.path.join(ws_root, member[:-2])
            try:
                with os.scandir(base) as entries:
                    dirs = [
                        entry.path
                        for entry in entries
                        if entry.is_dir(follow_symlinks=False) and not entry.is_symlink()
                    ]
            except OSError:
                dirs = []
            for directory in dirs:
                toml = read_text(os.path.join(directory, "Cargo.toml"))
                if toml is not None:
                    add_name(parse_package_name(toml))
        elif not member.startswith("/") and ".." not in member.split("/"):
            directory = os.path.join(ws_root, member)
            if os.path.isdir(directory) and not os.path.islink(directory):
                toml = read_text(os.path.join(directory, "Cargo.toml"))
                if toml is not None:
                    add_name(parse_package_name(toml))
    return variants


def ws_match(pkg, variants):
    return pkg in variants or (pkg.startswith("lib") and pkg[3:] in variants)


def split_pkg_hash(name):
    if "-" not in name:
        return None
    pkg, digest = name.rsplit("-", 1)
    if pkg and len(digest) == 16 and all(ch in "0123456789abcdef" for ch in digest):
        return pkg, digest
    return None


def dep_hash(name):
    return split_pkg_hash(name.split(".", 1)[0])


def depinfo_touches(text, prefixes):
    def touches(token):
        if not token:
            return False
        if not token.startswith("/"):
            return True
        return any(
            token.startswith(prefix) and not token.startswith(prefix + "target/")
            for prefix in prefixes
        )

    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if ": " in line:
            if any(touches(token) for token in line.split(": ", 1)[1].split()):
                return True
        elif line.endswith(":"):
            if touches(line[:-1].strip()):
                return True
    return False


def harvest_copy_ro(src, dst, dst_dev, stats):
    try:
        st = os.lstat(src)
    except OSError:
        return
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        return
    mode = stat.S_IMODE(st.st_mode)
    frozen = 0o555 if mode & 0o111 else 0o444
    if st.st_dev == dst_dev:
        try:
            os.link(src, dst, follow_symlinks=False)
            os.chmod(dst, frozen)
            stats["hardlinks"] += 1
            return
        except OSError:
            try:
                os.unlink(dst)
            except OSError:
                pass
    try:
        copy_file(src, dst, frozen)
    except OSError:
        return
    stats["copies"] += 1


def harvest_writable_tree(src, dst, stats):
    os.mkdir(dst, 0o755)
    try:
        with os.scandir(src) as entries:
            items = sorted(entries, key=lambda entry: entry.name)
    except OSError:
        return
    for entry in items:
        try:
            st = entry.stat(follow_symlinks=False)
        except OSError:
            continue
        if stat.S_ISLNK(st.st_mode):
            continue
        if stat.S_ISDIR(st.st_mode):
            harvest_writable_tree(entry.path, os.path.join(dst, entry.name), stats)
        elif stat.S_ISREG(st.st_mode):
            try:
                copy_file(
                    entry.path,
                    os.path.join(dst, entry.name),
                    (stat.S_IMODE(st.st_mode) & 0o777) | 0o200,
                )
                stats["copies"] += 1
            except OSError:
                pass


def harvest_frozen_tree(src, dst, dst_dev, stats):
    os.mkdir(dst, 0o755)
    try:
        with os.scandir(src) as entries:
            items = sorted(entries, key=lambda entry: entry.name)
    except OSError:
        return
    for entry in items:
        try:
            st = entry.stat(follow_symlinks=False)
        except OSError:
            continue
        if stat.S_ISLNK(st.st_mode):
            continue
        if stat.S_ISDIR(st.st_mode):
            harvest_frozen_tree(entry.path, os.path.join(dst, entry.name), dst_dev, stats)
        elif stat.S_ISREG(st.st_mode):
            harvest_copy_ro(entry.path, os.path.join(dst, entry.name), dst_dev, stats)


def cmd_harvest(baseline_target, ws_root, out_seed):
    check_dir(baseline_target, "baseline target")
    src_debug = os.path.join(baseline_target, "debug")
    check_dir(src_debug, "baseline debug")
    src_deps = os.path.join(src_debug, "deps")
    check_dir(src_deps, "baseline deps")
    src_fp = os.path.join(src_debug, ".fingerprint")
    src_build = os.path.join(src_debug, "build")
    ws_root = os.path.realpath(ws_root)
    prefixes = []
    for prefix_root in (ws_root, os.path.realpath(ws_root)):
        prefix = prefix_root if prefix_root.endswith("/") else prefix_root + "/"
        if prefix not in prefixes:
            prefixes.append(prefix)
    variants = workspace_names(ws_root)
    ws_hashes = set()
    if os.path.isdir(src_deps) and not os.path.islink(src_deps):
        try:
            with os.scandir(src_deps) as entries:
                dep_entries = sorted(entries, key=lambda entry: entry.name)
        except OSError:
            dep_entries = []
        for entry in dep_entries:
            if not entry.name.endswith(".d"):
                continue
            try:
                st = entry.stat(follow_symlinks=False)
                if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
                    continue
                if st.st_size > 4 * 1024 * 1024:
                    continue
                with open(entry.path, "rb") as handle:
                    text = handle.read().decode("utf-8", "replace")
            except OSError:
                continue
            sh = dep_hash(entry.name)
            if sh and depinfo_touches(text, prefixes):
                ws_hashes.add(sh[1])
    fp_entries = []
    if os.path.isdir(src_fp) and not os.path.islink(src_fp):
        try:
            with os.scandir(src_fp) as entries:
                fp_entries = sorted(entries, key=lambda entry: entry.name)
        except OSError:
            fp_entries = []
        for entry in fp_entries:
            sh = split_pkg_hash(entry.name)
            if sh and ws_match(sh[0], variants):
                ws_hashes.add(sh[1])
    if os.path.lexists(out_seed):
        skip("harvest output already exists")
    parent = os.path.dirname(os.path.abspath(out_seed))
    staging = os.path.join(parent, f".{os.path.basename(out_seed)}.stage-{os.getpid()}")
    remove_path(staging)
    stats = {"hardlinks": 0, "copies": 0, "stripped": 0}
    try:
        os.mkdir(staging, 0o755)
        dst_dev = os.lstat(staging).st_dev
        target = os.path.join(staging, "target")
        os.mkdir(target, 0o755)
        for marker in (".rustc_info.json", "CACHEDIR.TAG"):
            src = os.path.join(baseline_target, marker)
            if os.path.lexists(src):
                try:
                    st = os.lstat(src)
                except OSError:
                    continue
                if stat.S_ISREG(st.st_mode):
                    copy_file(src, os.path.join(target, marker), 0o644)
                    stats["copies"] += 1
        dst_debug = os.path.join(target, "debug")
        os.mkdir(dst_debug, 0o755)
        dst_deps = os.path.join(dst_debug, "deps")
        os.mkdir(dst_deps, 0o755)
        for entry in dep_entries:
            try:
                st = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
                continue
            sh = dep_hash(entry.name)
            if sh and (ws_match(sh[0], variants) or sh[1] in ws_hashes):
                stats["stripped"] += 1
                continue
            harvest_copy_ro(entry.path, os.path.join(dst_deps, entry.name), dst_dev, stats)
        dst_fp = os.path.join(dst_debug, ".fingerprint")
        os.mkdir(dst_fp, 0o755)
        for entry in fp_entries:
            try:
                st = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
                stats["stripped"] += 1
                continue
            sh = split_pkg_hash(entry.name)
            if not sh:
                stats["stripped"] += 1
                continue
            if ws_match(sh[0], variants) or sh[1] in ws_hashes:
                if ws_match(sh[0], variants):
                    ws_hashes.add(sh[1])
                stats["stripped"] += 1
                continue
            harvest_writable_tree(entry.path, os.path.join(dst_fp, entry.name), stats)
        if os.path.isdir(src_build) and not os.path.islink(src_build):
            dst_build = os.path.join(dst_debug, "build")
            os.mkdir(dst_build, 0o755)
            try:
                with os.scandir(src_build) as entries:
                    build_entries = sorted(entries, key=lambda entry: entry.name)
            except OSError:
                build_entries = []
            for entry in build_entries:
                try:
                    st = entry.stat(follow_symlinks=False)
                except OSError:
                    continue
                if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
                    stats["stripped"] += 1
                    continue
                sh = split_pkg_hash(entry.name)
                if not sh or ws_match(sh[0], variants) or sh[1] in ws_hashes:
                    if sh and ws_match(sh[0], variants):
                        ws_hashes.add(sh[1])
                    stats["stripped"] += 1
                    continue
                harvest_frozen_tree(entry.path, os.path.join(dst_build, entry.name), dst_dev, stats)
        with open(os.path.join(staging, ".mode"), "w", encoding="utf-8") as handle:
            handle.write("3p-ro\n")
        os.rename(staging, out_seed)
    except SystemExit:
        remove_path(staging)
        raise
    except OSError as exc:
        remove_path(staging)
        fail(f"harvest failed: {exc.strerror or exc}")
    print(f"hardlinks={stats['hardlinks']} copies={stats['copies']} stripped={stats['stripped']}")


command, args = sys.argv[1], sys.argv[2:]
if command == "seed" and len(args) == 3:
    cmd_seed(args[0], args[1], args[2])
elif command == "harvest" and len(args) == 3:
    cmd_harvest(args[0], args[1], args[2])
else:
    fail("usage: target-cache.py seed <seed> <target> <candidate> | harvest <target> <ws> <out>")
PY
}

target_cache_seed() { # <label> <seed-dir> <target-dir>
    tc_label=$1 tc_seed=$2 tc_target=$3
    if [ ! -d "$tc_seed" ] || [ -L "$tc_seed" ]; then
        echo "| target cache: $tc_label not seeded: seed is not a regular non-symlink directory"
        return 0
    fi
    target_cache_helper
    tc_rc=0
    tc_out=$(python3 -I "$work/target-cache.py" seed "$tc_seed" "$tc_target" "$work/candidate" 2>&1) || tc_rc=$?
    case "$tc_rc" in
    0) echo "| target cache: $tc_label seeded ($tc_out)" ;;
    3) ;;
    *) echo "| target cache: $tc_label not seeded: $tc_out" ;;
    esac
}

target_cache_seed_external() { # <label> <target-dir>
    [ -n "${SPAWN_GATE_TARGET_SEED-}" ] || return 0
    target_cache_seed "$1 from SPAWN_GATE_TARGET_SEED" "$SPAWN_GATE_TARGET_SEED" "$2"
}

target_cache_seed_tree() { # <baseline|candidate>
    case "$1" in
    baseline)
        if [ -e "$work/baseline/target" ] || [ -L "$work/baseline/target" ]; then return 0; fi
        target_cache_seed_external baseline "$work/baseline/target"
        ;;
    candidate)
        if [ -e "$work/candidate/target" ] || [ -L "$work/candidate/target" ]; then return 0; fi
        if [ ! -f "$work/candidate/Cargo.toml" ]; then return 0; fi
        tc_kind=""
        if [ -d "$work/trusted-3p-ro" ] && [ ! -L "$work/trusted-3p-ro" ]; then
            tc_kind=trusted
        elif [ -n "${SPAWN_GATE_TARGET_SEED-}" ]; then
            tc_kind=external
        fi
        if [ -z "$tc_kind" ]; then return 0; fi
        tc_base_lock=$(git --git-dir="$repo" rev-parse --verify --quiet "$base_commit:Cargo.lock" 2>/dev/null || :)
        tc_cand_lock=$(git --git-dir="$repo" rev-parse --verify --quiet "$candidate_commit:Cargo.lock" 2>/dev/null || :)
        tc_base_toml=$(git --git-dir="$repo" rev-parse --verify --quiet "$base_commit:Cargo.toml" 2>/dev/null || :)
        tc_cand_toml=$(git --git-dir="$repo" rev-parse --verify --quiet "$candidate_commit:Cargo.toml" 2>/dev/null || :)
        if [ "$tc_base_lock" != "$tc_cand_lock" ] || [ "$tc_base_toml" != "$tc_cand_toml" ] ||
            ! cmp -s "$work/baseline/Cargo.lock" "$work/candidate/Cargo.lock" ||
            ! cmp -s "$work/baseline/Cargo.toml" "$work/candidate/Cargo.toml"; then
            echo "| target cache: candidate not seeded: Cargo.lock or Cargo.toml differs from baseline"
            return 0
        fi
        if [ "$tc_kind" = trusted ]; then
            target_cache_seed "candidate from trusted 3p seed" "$work/trusted-3p-ro" "$work/candidate/target"
        else
            target_cache_seed "candidate from SPAWN_GATE_TARGET_SEED" "$SPAWN_GATE_TARGET_SEED" "$work/candidate/target"
        fi
        ;;
    esac
}

target_cache_seed_base_target() {
    tc_kind=""
    if [ -d "$work/trusted-3p-ro" ] && [ ! -L "$work/trusted-3p-ro" ]; then
        tc_kind=trusted
    elif [ -n "${SPAWN_GATE_TARGET_SEED-}" ]; then
        tc_kind=external
    fi
    if [ -z "$tc_kind" ]; then return 0; fi
    if [ "$tc_kind" = trusted ]; then
        target_cache_seed "base-target from trusted 3p seed" "$work/trusted-3p-ro" "$work/base-target"
    else
        target_cache_seed "base-target from SPAWN_GATE_TARGET_SEED" "$SPAWN_GATE_TARGET_SEED" "$work/base-target"
    fi
}

target_cache_harvest() {
    if [ -n "${candidate_started-}" ]; then return 0; fi
    if [ ! -d "$work/baseline/target/debug/deps" ] || [ -L "$work/baseline/target" ]; then return 0; fi
    if [ -e "$work/trusted-3p-ro" ] || [ -L "$work/trusted-3p-ro" ]; then return 0; fi
    target_cache_helper
    tc_rc=0
    tc_out=$(python3 -I "$work/target-cache.py" harvest "$work/baseline/target" \
        "$work/baseline" "$work/trusted-3p-ro" 2>&1) || tc_rc=$?
    if [ "$tc_rc" -eq 0 ]; then
        echo "| target cache: harvested trusted 3p seed from baseline ($tc_out)"
    else
        echo "| target cache: baseline harvest skipped: $tc_out"
    fi
}
norm_int() { printf '%s' "${1-}" | sed -e 's/^0*//' -e 's/^$/0/'; }
require_pos_int() { case "$1" in '' | *[!0-9]* | 0*) echo "gate: $2" >&2; exit 3 ;; esac; }
atomic_write_text() { # <dest> <content>
    if ! { printf '%s\n' "$2" >"$1.$$" && mv -fT -- "$1.$$" "$1"; } 2>/dev/null; then
        rm -f -- "$1.$$" 2>/dev/null || :
        return 1
    fi
}
no_room_json() {
    printf '{"v":1,"no_room":true,"free_kb":%s,"min_gb":%s,"tmpdir":"%s"}' \
        "$(norm_int "$2")" "$(norm_int "$3")" \
        "$(printf '%s' "$1" | tr -d '\000-\037' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')"
}
emit_no_room() {
    enr_json=$(no_room_json "$@")
    if [ -n "${work-}" ] && [ -d "$work" ]; then rm_tree "$work/base-target" "$work/candidate/target" "$work/baseline/target"; fi
    [ -z "${SPAWN_GATE_VERDICT-}" ] || printf '%s\n' "$enr_json" >"$SPAWN_GATE_VERDICT" 2>/dev/null || :
    printf '%s\n' "$enr_json"
    no_room_emitted=1
}
enospc_in_log() { grep -E -q 'No space left on device|os error 28|ENOSPC' "$@" 2>/dev/null; }
no_room_enospc() { # <trusted|candidate> <room-dir> <log>...
    nre_mode=$1 nre_dir=$2
    shift 2
    enospc_in_log "$@" || return 1
    nre_free_raw=$(disk_free_kb "$nre_dir" 2>/dev/null) || nre_free_raw=""
    nre_min=$(norm_int "${SPAWN_GATE_MIN_FREE_GB:-10}")
    if [ "$nre_mode" = candidate ]; then
        case $nre_free_raw in '' | *[!0-9]*) return 1 ;; esac
        if [ "$nre_min" -gt 0 ]; then nre_floor_kb=$((nre_min * 1048576)); else nre_floor_kb=65536; fi
        [ "$nre_free_raw" -lt "$nre_floor_kb" ] || return 1
        nre_free=$nre_free_raw
    else
        case $nre_free_raw in '' | *[!0-9]*) nre_free=0 ;; *) nre_free=$nre_free_raw ;; esac
    fi
    emit_no_room "$nre_dir" "$nre_free" "$nre_min"
    exit 5
}

room=0
gate_room || room=$?
case $room in
0) ;;
2) emit_no_room "$disk_dir" "$disk_free" "$disk_min_gb"; exit 5 ;;
*) exit 3 ;;
esac

work=$(gate_scratch)
target_cache_helper || :
STAGE_PREFIX="| "
# shellcheck source=scripts/stage.sh
. "$(dirname "$0")/../stage.sh"
gate_started=$(stage_now) base_ms=0 candidate_ms=0 base_runs=0

bar() { BAR_PREFIX=$1 awk '{ print ENVIRON["BAR_PREFIX"] $0 }' ${2+"$2"}; }
stage_emit() { # <suite> <result> <ms> <name>
    case "$4" in
    total) ;;
    "base: build") base_ms=$((base_ms + $3)) ;;
    base:*) base_ms=$((base_ms + $3)) base_runs=$((base_runs + 1)) ;;
    *) candidate_ms=$((candidate_ms + $3)) ;;
    esac
    printf '%sstage %s %s %sms %s\n' "${STAGE_PREFIX-}" "$1" "$2" "$3" "$4"
    if [ -n "${SPAWN_STAGE_LOG-}" ]; then
        printf '{"suite":"%s","stage":"%s","result":"%s","ms":%s}\n' \
            "$(stage_json "$1")" "$(stage_json "$4")" "$(stage_json "$2")" "$3" >>"$SPAWN_STAGE_LOG"
    fi
}
times_said=""
gate_times() {
    [ -z "$times_said" ] || return 0
    times_said=1
    if [ "${phase_started:-0}" -gt 0 ]; then phase_time "$phase_open"; fi
    total_ms=$(($(stage_now) - gate_started))
    [ -n "${setup_ms-}" ] || setup_ms=$total_ms
    echo "| gate time: base $((base_ms / 1000)) s ($base_runs scenario runs," \
        "$(printf '%s' "${from_cache-}" | wc -w | tr -d ' ') results from the cache)," \
        "candidate $((candidate_ms / 1000)) s, setup $((setup_ms / 1000)) s" \
        "(exports, socket scan, static checks), total $((total_ms / 1000)) s"
    [ ! -s "${work-}/sandbox-retries" ] || bar '| ' "$work/sandbox-retries"
}
section() {
    [ -n "${setup_ms-}" ] || setup_ms=$(($(stage_now) - gate_started))
    stage_open gate "$1"
    echo "| == $1"
}
trap 'stage_close aborted; gate_times; rm_tree "$work"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

printf '[user]\n\tname = spawn-gate\n\temail = gate@localhost\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n[tag]\n\tgpgsign = false\n' >"$work/gitconfig"
printf 'import json\nprint(json.dumps({"sources":[],"entries":[],"missing":[],"unreadable":[],"accepted":[],"accepted_paths":[],"watch":[],"probe":[]}))\n' >"$work/empty-locations.py"
echo "| archive locations: an empty stand-in tool (no credential places) unless a scenario sets its own"

metric=""
for list_f in list-flakes list-passed list-reused list-validator-defects \
    list-quarantined list-red-scenarios list-verified-tests list-load-sensitive.jsonl; do
    : >"$work/$list_f"
done

# Lazy trusted spawn-gate resolver/pinner (kept inline so early root checks need no gate-bin.sh).
gate_pin_host_bin() {
    # shellcheck source=scripts/rsi/gate-bin.sh
    . "$(dirname "$0")/gate-bin.sh"
    gate_lazy_bin=$(gate_rust_bin) || {
        echo "gate: spawn-gate binary is required for $1 (set SPAWN_GATE_BIN or build from $gate_root)" >&2
        exit 3
    }
    gate_lazy_pin=$(gate_pin_binary "$gate_lazy_bin" "$work/gate-bin-pin") || {
        echo "gate: cannot pin the resolved spawn-gate binary: $gate_lazy_bin" >&2
        exit 3
    }
    export SPAWN_GATE_BIN="$gate_lazy_pin"
}
gate_ensure_bin() {
    case "${SPAWN_GATE_BIN-}" in
    /*) [ ! -L "$SPAWN_GATE_BIN" ] && [ -f "$SPAWN_GATE_BIN" ] && [ -x "$SPAWN_GATE_BIN" ] && return 0 ;;
    esac
    gate_pin_host_bin "verdict/key emission"
}
[ -z "${SPAWN_GATE_BIN-}" ] || gate_ensure_bin

gate_finalize() { # <stage-close-status> <total-result>
    stage_close "$1"
    gate_times
    stage_emit gate "$2" "$(($(stage_now) - gate_started))" total
    gate_ensure_bin
}
gate_emit_verdict() {
    "$SPAWN_GATE_BIN" emit-verdict "$@" \
        --main-red-file "$work/list-red-scenarios" \
        --base-check "${base_check_passed-}" \
        --base "$base_commit" --candidate "$candidate_commit"
    exit $?
}
verdict() { # <accepted|rejected> [reason]
    if [ -z "${sandbox_checked-}" ] && [ -s "$work/sandbox-never-started" ]; then
        sandbox_fault "$work/sandbox-never-started"
    fi
    if [ "$1" = accepted ]; then gate_finalize ok "$1"; else gate_finalize "$1" "$1"; fi
    if [ "$1" = accepted ] && [ -s "$work/list-verified-tests" ]; then
        LC_ALL=C sort -u "$work/list-verified-tests" | awk '
            /^[A-Za-z0-9_:-]+$/ {
                line = (n == 0) ? ("VERIFIED_TESTS " $0) : (line " " $0)
                if (++n == 40) { print line; n = 0 }
            }
            END { if (n > 0) print line }'
    fi
    gate_emit_verdict "$1" --reason "${2-}" --metric "$metric" \
        --flakes-file "$work/list-flakes" --passed-file "$work/list-passed" \
        --reused-file "$work/list-reused" --validator-defects-file "$work/list-validator-defects" \
        --quarantined-file "$work/list-quarantined"
}
host_fault() { # <scenario> <on> <runs> <reason> [<evidence> [<tree>]]
    [ -z "$base_only" ] || { echo "| $4"; exit 4; }
    gate_finalize host_fault host_fault
    gate_emit_verdict host-fault --scenario "$1" --on "$2" --runs "$3" --reason "$4" \
        --evidence "${5-}" --tree "${6-}" --validator-defects-file "$work/list-validator-defects"
}
main_red() { # <scenario> <runs> <failures file>
    [ -z "$base_only" ] || { echo "| $1 fails on the base twice ($2): main is red on it"; exit 4; }
    gate_finalize host_fault host_fault
    gate_emit_verdict main-red --scenario "$1" --runs "$2" --failures-file "$3" \
        --reason "$1 fails on the base twice ($2), with the same failing tests: main is red on it, not a verdict on the candidate"
}
cannot_judge() { # <scenario> <runs> [<prerequisite> [<reason>]]
    gate_finalize cannot_judge cannot_judge
    gate_emit_verdict cannot-judge --scenario "$1" --runs "$2" --prerequisite "${3-}" \
        --reason "${4-}" --load-sensitive-file "$work/list-load-sensitive.jsonl"
}
classify_must() { # <subcmd> <ctx> <args...>
    cm_sub=$1 cm_ctx=$2
    shift 2
    gate_ensure_bin
    "$SPAWN_GATE_BIN" classify-failures "$cm_sub" "$@" || {
        echo "gate: classify-failures $cm_sub failed for $cm_ctx (rc=$?); failing closed" >&2
        exit 3
    }
}
shared_failed() { gate_ensure_bin; "$SPAWN_GATE_BIN" classify-failures shared "$@"; }

base_commit=$(git --git-dir="$repo" rev-parse --verify --quiet "$baseline^{commit}") || { echo "gate: no commit $baseline in $repo" >&2; exit 3; }
candidate_commit=$(git --git-dir="$repo" rev-parse --verify --quiet "$candidate^{commit}") || { echo "gate: no commit $candidate in $repo" >&2; exit 3; }

for path in "$scenarios" ${scenario:+"$scenario"}; do
    case "$path" in /*) ;; *) verdict rejected "scenario path is not absolute"; exit 0 ;; esac
done
[ -d "$scenarios" ] || { verdict rejected "scenarios directory is missing"; exit 0; }
[ -z "$scenario" ] || [ -f "$scenario" ] || { verdict rejected "scenario is missing"; exit 0; }

cargo_home=${CARGO_HOME:-$HOME/.cargo}
rustup_home=${RUSTUP_HOME:-$HOME/.rustup}
base_cache=${XDG_CACHE_HOME:-$HOME/.cache}/spawn/gate-base
mkdir -p "$base_cache"
chmod 700 "$base_cache"
base_cache=$(cd "$base_cache" && pwd -P)

solved_root=$(git --git-dir="$repo" rev-list --max-parents=0 "$base_commit" 2>/dev/null | LC_ALL=C sort | head -n 1)
solved_base=$(dirname "$base_cache")/gate-solved
solved_dir=""
if [ -n "$solved_root" ] && mkdir -p "$solved_base/$solved_root" 2>/dev/null; then
    chmod 700 "$solved_base"
    solved_base=$(cd "$solved_base" && pwd -P)
    solved_dir=$solved_base/$solved_root
fi

known_failure_file="" known_failure=""
if [ -n "$solved_dir" ]; then
    known_failure_file=$solved_dir/.known-failure.$(cd "$scenarios" && ls | grep '\.sh$' | LC_ALL=C sort | sha256sum | cut -c1-16)
    known_failure=$(sed -n '1p' "$known_failure_file" 2>/dev/null) || known_failure=""
    case "$known_failure" in */* | '') known_failure="" ;; *) [ -f "$scenarios/$known_failure" ] || known_failure="" ;; esac
fi
known_failure_note() { [ -z "$known_failure_file" ] || atomic_write_text "$known_failure_file" "$(basename "$1")" || :; }

controller=$(cd "$scenarios/../.." && pwd)
gate_scripts=$(cd "$(dirname "$0")/.." && pwd)

home_tools="node npm npx herdr" home_binds="" home_links=""
under_home() { case "$1" in "$HOME"/*) return 0 ;; esac; return 1; }
bind_home() { [ ! -e "$1" ] || home_binds="$home_binds$1
"; }
bound() {
    old_ifs=$IFS
    IFS='
'
    for bound_root in $home_binds; do
        case "$1" in "$bound_root" | "$bound_root"/*) IFS=$old_ifs; return 0 ;; esac
    done
    IFS=$old_ifs
    return 1
}
under_home "$cargo_home/bin" && bind_home "$cargo_home/bin"
under_home "$rustup_home" && bind_home "$rustup_home"
for tool in $home_tools; do
    found=$(command -v "$tool" 2>/dev/null) || continue
    real=$(readlink -f "$found")
    under_home "$real" || continue
    root=$(dirname "$real")
    [ "$(basename "$root")" = bin ] && root=$(dirname "$root")
    case "$root" in "$HOME" | "$HOME/.local") root=$real ;; esac
    bound "$real" || bind_home "$root"
    if [ "$found" != "$real" ] && under_home "$found" && ! bound "$found"; then
        home_links="$home_links$real|$found
"
    fi
done
for path in "$controller/scripts" "$controller/web/node_modules"; do
    under_home "$path" && bind_home "$path"
done
if [ "$gate_scripts" != "$controller/scripts" ] && under_home "$gate_scripts"; then bind_home "$gate_scripts"; fi
if [ -f "$scenarios/bind" ]; then
    while IFS= read -r path || [ -n "$path" ]; do
        case "$path" in '' | '#'*) continue ;; /*) ;; *) echo "gate: $scenarios/bind: not an absolute path: $path" >&2; exit 3 ;; esac
        [ -d "$path" ] || { echo "gate: $scenarios/bind: no directory $path" >&2; exit 3; }
        under_home "$path" && ! bound "$path" && bind_home "$path"
    done <"$scenarios/bind"
fi

cache_exposed() {
    for exposed in "$@"; do
        [ -n "$exposed" ] && [ -e "$exposed" ] || continue
        exposed=$(cd "$(dirname "$exposed")" && pwd -P)/$(basename "$exposed")
        case "$base_cache/" in "$exposed"/*)
            echo "gate: the base cache $base_cache lies under $exposed, which the sandbox shows" >&2
            return 0
            ;;
        esac
    done
    return 1
}

# shellcheck source=scripts/pg-url.sh
. "$(dirname "$0")/../pg-url.sh"
# shellcheck source=scripts/rsi/gate-pg.sh
. "$(dirname "$0")/gate-pg.sh"

default_jobs() {
    dj=$(($(nproc 2>/dev/null || echo 2) / 2))
    [ "$dj" -le 8 ] || dj=8
    [ "$dj" -ge 1 ] || dj=1
    printf '%s' "$dj"
}
gate_jobs=${SPAWN_GATE_JOBS-}
if [ -z "$gate_jobs" ]; then
    if [ -n "${SPAWN_TEST_DATABASE_URL-}" ] && [ -z "$gate_pg" ]; then gate_jobs=1; else gate_jobs=$(default_jobs); fi
fi
require_pos_int "$gate_jobs" "SPAWN_GATE_JOBS is a whole number from 1, not '$gate_jobs'"
[ -z "$base_only" ] || gate_jobs=1

gate_build_jobs=${SPAWN_GATE_BUILD_JOBS-}
[ -z "$gate_build_jobs" ] || require_pos_int "$gate_build_jobs" "SPAWN_GATE_BUILD_JOBS is a whole number from 1, not '$gate_build_jobs'"
[ -z "$base_only" ] || gate_build_jobs=1

owner_candidate=""
case "${SPAWN_GATE_OWNER_CANDIDATE-}" in '' | 0) ;; 1) owner_candidate=1 ;; *) echo "gate: SPAWN_GATE_OWNER_CANDIDATE is 0 or 1, not '$SPAWN_GATE_OWNER_CANDIDATE'" >&2; exit 3 ;; esac
gate_reuse=${SPAWN_GATE_REUSE-}
case "$gate_reuse" in '' | 1) gate_reuse=1 ;; 0) ;; *) echo "gate: SPAWN_GATE_REUSE is 0 or 1, not '$gate_reuse'" >&2; exit 3 ;; esac

slot_dir=$HOME/.cache/spawn/gate-slots slot_stated=""
if [ -f "$slot_dir/host_jobs" ]; then
    slot_stated=$(tr -d ' \t\n' <"$slot_dir/host_jobs" 2>/dev/null || true)
    require_pos_int "$slot_stated" "$slot_dir/host_jobs is not a whole number from 1: '$slot_stated'"
fi
if [ -n "$slot_stated" ]; then gate_slots=$slot_stated
else
    gate_slots=${SPAWN_GATE_HOST_JOBS-}
    if [ -z "$gate_slots" ]; then
        if [ -n "${SPAWN_GATE_JOBS-}" ]; then gate_slots=$gate_jobs; else gate_slots=$(default_jobs); fi
    fi
fi
require_pos_int "$gate_slots" "SPAWN_GATE_HOST_JOBS is a whole number from 1, not '$gate_slots'"
slot_wait=${SPAWN_GATE_SLOT_WAIT_SECS:-1800}
require_pos_int "$slot_wait" "SPAWN_GATE_SLOT_WAIT_SECS is a whole number of seconds from 1, not '$slot_wait'"

slot_priority=${SPAWN_GATE_SLOT_PRIORITY-}
if [ -z "$slot_priority" ]; then if [ -n "$base_only" ]; then slot_priority=low; else slot_priority=normal; fi; fi
case "$slot_priority" in normal | low) ;; *) echo "gate: SPAWN_GATE_SLOT_PRIORITY is normal or low, not '$slot_priority'" >&2; exit 3 ;; esac

slot_held="" slot_kept=""
if command -v flock >/dev/null 2>&1 && mkdir -p "$slot_dir" 2>/dev/null && chmod 700 "$slot_dir" 2>/dev/null; then
    slot_i=1
    while [ "$slot_i" -le "$gate_slots" ]; do
        (umask 077 && : >>"$slot_dir/slot.$slot_i") 2>/dev/null || { gate_slots=0; break; }
        slot_i=$((slot_i + 1))
    done
    [ "$gate_slots" -le 0 ] || (umask 077 && : >>"$slot_dir/demand") 2>/dev/null || slot_priority=normal
else
    gate_slots=0
fi
if [ "$gate_slots" = 0 ]; then
    echo "| host scenario slots: none (no flock, or $slot_dir cannot be written): each gate runs its own SPAWN_GATE_JOBS"
else
    if [ -z "$slot_stated" ]; then
        echo "| host scenario slots: no $slot_dir/host_jobs file: $gate_slots from SPAWN_GATE_HOST_JOBS" \
            "or the default, so a gate started with a larger value can exceed this cap"
    fi
    echo "| host scenario slots: $gate_slots (every gate on this host takes one per scenario run)"
    [ "$slot_priority" = normal ] ||
        echo "| host scenario slots: claimed last (a warm: a slot only when no gate is waiting for one)"
fi
if [ "$slot_priority" = normal ]; then
    slot_busy="all $gate_slots taken, shared by every gate on this host"
else
    slot_busy="claimed last: all $gate_slots taken, or a gate is waiting for one"
fi

jobs_dir=$work/jobs db_forwarder="" gate_shutdown_done=""
jobs_stop_all() { for stop_job in "$jobs_dir"/*/; do [ ! -d "$stop_job" ] || job_stop "${stop_job%/}"; done; }
job_stop() {
    [ ! -e "$1/result" ] || return 0
    for stop_pid in job.pid pid; do
        [ ! -s "$1/$stop_pid" ] || kill -KILL "$(cat "$1/$stop_pid" 2>/dev/null)" 2>/dev/null || :
    done
    : >"$1/stopped" 2>/dev/null || :
}
gate_stop_children() {
    [ ! -d "$jobs_dir" ] || jobs_stop_all || :
    [ -z "$db_forwarder" ] || kill "$db_forwarder" 2>/dev/null || :
    gate_pg_stop || :
}
gate_remove_work() {
    chmod -R u+w "$work" 2>/dev/null || :
    rm_tree "$work"
    [ ! -e "$work" ] && return 0
    sleep 1
    chmod -R u+w "$work" 2>/dev/null || :
    rm_tree "$work"
}
gate_shutdown() {
    [ -z "$gate_shutdown_done" ] || return 0
    gate_shutdown_done=1
    trap '' HUP INT TERM 2>/dev/null || :
    trap - EXIT 2>/dev/null || :
    if [ -z "${no_room_emitted-}" ]; then stage_close aborted || :; gate_times || :; fi
    gate_stop_children || :
    gate_remove_work || :
}
trap gate_shutdown EXIT
trap 'gate_shutdown; exit 129' HUP
trap 'gate_shutdown; exit 130' INT
trap 'gate_shutdown; exit 143' TERM

db_socket="" sandbox_db_socket="" db_forward="" sandbox_db_url="" sandbox_db_dir="" db_port=5432 sandbox_db_mount=""
start_server() { # <dir> <tree>
    start_option="" start_rc=0
    [ "${SPAWN_GATE_TEST_PG_FAIL-}" != "$2" ] || start_option=spawn_gate_test_no_such_setting=1
    gate_pg_start "$1" "$gate_jobs" "$start_option" || start_rc=$?
    [ "$start_rc" -eq 0 ] && return 0
    [ "$start_rc" -eq 2 ] || exit 3
    start_said=$(sed -n -E 's/^.*(FATAL|PANIC):/\1:/p' "$1/server.log" 2>/dev/null | head -n 1 | cut -c1-300) || start_said=""
    [ -n "$start_said" ] || start_said=$(head -n 1 "$1/start.said" 2>/dev/null | cut -c1-300) || start_said=""
    if [ "$2" = gate ]; then start_what="the gate's test server"; else start_what="the candidate phase's fresh test server"; fi
    host_fault "test server" "test server" "never started" \
        "$start_what did not start${start_said:+: $start_said}: a host fault, not a verdict on the candidate" \
        test_server_never_started "$2"
}
link_pg_socket() {
    ln -P "$gate_pg_socket" "$db_socket" && [ -S "$db_socket" ] || {
        echo "gate: cannot link $1 socket into $work/test-db" >&2; exit 3
    }
}
if [ -n "$gate_pg" ]; then
    start_server "$work/pg" gate
    mkdir -m 700 "$work/test-db"
    db_port=5432 db_socket=$work/test-db/.s.PGSQL.$db_port
    link_pg_socket "the private test server's"
    sandbox_db_dir=/run/spawn-gate-db sandbox_db_mount=$sandbox_db_dir/.s.PGSQL.$db_port
    sandbox_db_url="postgres://postgres:$gate_pg_password@$(pg_url_encode_host "$sandbox_db_dir"):$db_port/spawn_test"
    echo "| test database: a server of the gate's own, $gate_pg ($(printf '%s' "$gate_pg_id" | cut -c1-12)), up in $gate_pg_ms ms," \
        "max_connections $((100 + 50 * gate_jobs)); scenarios at once: $gate_jobs"
    (umask 077 && printf '%s\0' --setenv SPAWN_TEST_DATABASE_URL "$sandbox_db_url" >"$work/sandbox-db-args")
elif [ -n "${SPAWN_TEST_DATABASE_URL-}" ]; then
    pg_url_parse "$SPAWN_TEST_DATABASE_URL" || { echo "gate: SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL" >&2; exit 3; }
    db_port=$pg_url_port
    case "$pg_url_host" in
    /*)
        db_socket=$pg_url_host/.s.PGSQL.$db_port
        [ -S "$db_socket" ] || { echo "gate: no test database socket at $db_socket" >&2; exit 3; }
        db_socket=$(cd "$pg_url_host" && pwd -P)/.s.PGSQL.$db_port
        ;;
    "") echo "gate: SPAWN_TEST_DATABASE_URL names no host; name the socket directory or the address" >&2; exit 3 ;;
    *)
        command -v python3 >/dev/null 2>&1 || { echo "gate: a TCP test database URL needs python3 to forward it into the sandbox" >&2; exit 3; }
        mkdir -m 700 "$work/test-db"
        db_socket=$work/test-db/.s.PGSQL.$db_port db_forward="$pg_url_host $pg_url_port"
        ;;
    esac
    sandbox_db_dir=/run/spawn-gate-db sandbox_db_mount=$sandbox_db_dir/.s.PGSQL.$db_port
    sandbox_db_url="$pg_url_scheme://${pg_url_userinfo:+$pg_url_userinfo@}$(pg_url_encode_host "$sandbox_db_dir"):$db_port/$(pg_url_encode_component "$pg_url_database")"
    [ -z "$pg_url_options" ] || sandbox_db_url="$sandbox_db_url?$pg_url_options"
    (umask 077 && printf '%s\0' --setenv SPAWN_TEST_DATABASE_URL "$sandbox_db_url" >"$work/sandbox-db-args")
fi

if [ -n "$db_forward" ]; then
    cat >"$work/test-db-forward.py" <<'EOF'
import ctypes, os, socket, sys, threading
ctypes.CDLL(None).prctl(1, 15)
path, host, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
parent, name = os.path.split(path)
if parent: os.chdir(parent)
listener = socket.socket(socket.AF_UNIX)
listener.bind(name)
listener.listen(256)
def pump(src, dst):
    try:
        while True:
            data = src.recv(65536)
            if not data: break
            dst.sendall(data)
    except OSError: pass
    for end in (src, dst):
        try: end.shutdown(socket.SHUT_RDWR)
        except OSError: pass
def relay(client):
    try: upstream = socket.create_connection((host, port), 10)
    except OSError: client.close(); return
    upstream.settimeout(None)
    back = threading.Thread(target=pump, args=(upstream, client), daemon=True)
    back.start()
    pump(client, upstream)
    back.join()
    client.close(); upstream.close()
while True:
    client, _ = listener.accept()
    threading.Thread(target=relay, args=(client,), daemon=True).start()
EOF
    # shellcheck disable=SC2086
    python3 "$work/test-db-forward.py" "$db_socket" $db_forward </dev/null >/dev/null 2>"$work/test-db-forward.log" &
    db_forwarder=$!
    waited=0
    while [ ! -S "$db_socket" ]; do
        if ! kill -0 "$db_forwarder" 2>/dev/null || [ "$waited" -ge 100 ]; then
            echo "gate: the test database forwarder did not start:" >&2
            cat "$work/test-db-forward.log" >&2
            exit 3
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
fi

old_ifs=$IFS
IFS='
'
# shellcheck disable=SC2086
if cache_exposed "$scenarios" "$scenario" "$db_socket" $home_binds; then
    IFS=$old_ifs
    exit 3
fi
IFS=$old_ifs

hidden_path_dirs=""
old_ifs=$IFS
IFS=:
for path in $PATH; do
    [ -d "$path" ] || continue
    under_home "$path" && continue
    case "$path" in
    /tmp/* | /run/* | /var/run/* | /var/tmp/*) ;;
    *)
        case "${TMPDIR:-/tmp}" in / | /tmp | /tmp/) continue ;; esac
        case "$path" in "${TMPDIR%/}"/*) ;; *) continue ;; esac
        ;;
    esac
    hidden_path_dirs="$hidden_path_dirs$path
"
done
IFS=$old_ifs
socket_masks=""

# Self-contained (extracted verbatim by scripts/rsi/test-gate-bin.sh).
sandbox_once() {
    tree=$1
    shift
    count=$#
    sandbox_tmp=$(mktemp -d "$work/sandbox-tmp.XXXXXX")
    sandbox_masked=""
    sandbox_gate_bin=${SPAWN_GATE_BIN-}
    set -- "$@" bwrap --ro-bind / / --dev /dev --proc /proc --bind "$sandbox_tmp" /tmp --tmpfs /run \
        --unshare-pid --unshare-net --die-with-parent --new-session
    if [ -d /var/run ] && [ ! -L /var/run ]; then set -- "$@" --tmpfs /var/run; fi
    if [ -d /var/tmp ] && [ ! -L /var/tmp ]; then set -- "$@" --tmpfs /var/tmp; fi
    for name in credentials credentials.toml; do
        [ -e "$cargo_home/$name" ] && set -- "$@" --ro-bind /dev/null "$cargo_home/$name"
    done
    case "${TMPDIR:-/tmp}" in
    / | /tmp | /tmp/) ;;
    *) [ -d "$TMPDIR" ] && set -- "$@" --tmpfs "$TMPDIR" ;;
    esac
    set -- "$@" --tmpfs "$work" --tmpfs "$base_cache"
    if [ -n "$sandbox_gate_bin" ]; then
        case "$sandbox_gate_bin" in
        /*) ;;
        *)
            echo "gate: refusing a relative host gate pin in the sandbox: $sandbox_gate_bin" >&2
            return 3
            ;;
        esac
        [ ! -L "$sandbox_gate_bin" ] && [ -f "$sandbox_gate_bin" ] && [ -x "$sandbox_gate_bin" ] || {
            echo "gate: host gate pin is not a regular non-symlink executable: $sandbox_gate_bin" >&2
            return 3
        }
    fi
    [ ! -d "${solved_base-}" ] || set -- "$@" --tmpfs "$solved_base"
    if [ -n "${SPAWN_GATE_VERDICT-}" ]; then
        verdict_dir=$(dirname "$SPAWN_GATE_VERDICT")
        judgings=$(dirname "$(dirname "$verdict_dir")")
        case $judgings in
        */judgings) set -- "$@" --tmpfs "$judgings" ;;
        *) set -- "$@" --tmpfs "$verdict_dir" ;;
        esac
    fi
    set -- "$@" --tmpfs "$HOME"
    old_ifs=$IFS
    IFS='
'
    for path in $hidden_path_dirs; do set -- "$@" --ro-bind "$path" "$path"; done
    for path in $home_binds; do set -- "$@" --ro-bind "$path" "$path"; done
    for link in $home_links; do set -- "$@" --symlink "${link%%|*}" "${link#*|}"; done
    IFS=$old_ifs
    set -- "$@" --ro-bind "$scenarios" "$scenarios"
    [ -n "$scenario" ] && set -- "$@" --ro-bind "$scenario" "$scenario"
    if [ -n "$db_socket" ]; then
        set -- "$@" --dir "$sandbox_db_dir" \
            --ro-bind "${sandbox_db_socket:-$db_socket}" "$sandbox_db_mount"
    fi
    if [ "$tree" != "$work/baseline" ] && [ -d "$work/baseline" ]; then
        set -- "$@" --ro-bind "$work/baseline" "$work/baseline"
    fi
    set -- "$@" --bind "$tree" "$tree"
    set -- "$@" --ro-bind "$work/gitconfig" /tmp/gitconfig
    set -- "$@" --ro-bind "$work/empty-locations.py" /tmp/empty-locations.py
    set -- "$@" --dir /tmp/cargo-home
    for name in registry git; do
        [ -e "$cargo_home/$name" ] && set -- "$@" --ro-bind "$cargo_home/$name" "/tmp/cargo-home/$name"
    done
    old_ifs=$IFS
    IFS='
'
    for mask in $socket_masks; do
        case "$mask" in
        "directory "*)
            if [ -d "${mask#directory }" ]; then
                set -- "$@" --tmpfs "${mask#directory }"
                sandbox_masked="$sandbox_masked${mask#directory }
"
            fi
            ;;
        "file "*)
            if [ -e "${mask#file }" ]; then
                set -- "$@" --ro-bind /dev/null "${mask#file }"
                sandbox_masked="$sandbox_masked${mask#file }
"
            fi
            ;;
        esac
    done
    IFS=$old_ifs
    if [ -n "$sandbox_gate_bin" ]; then
        set -- "$@" --dir /tmp/spawn-gate-pin \
            --ro-bind "$sandbox_gate_bin" /tmp/spawn-gate-pin/spawn-gate
    fi
    set -- "$@" --clearenv --setenv HOME "$HOME" --setenv PATH "$PATH" --setenv TMPDIR /tmp \
        --setenv CARGO_HOME /tmp/cargo-home --setenv CARGO_NET_OFFLINE true \
        --setenv npm_config_cache /tmp/npm-cache --setenv GIT_CONFIG_GLOBAL /tmp/gitconfig \
        --setenv SPAWN_GATE_SANDBOX 1 --setenv SPAWN_ARCHIVE_LOCATIONS_TOOL /tmp/empty-locations.py
    [ -z "${LANG-}" ] || set -- "$@" --setenv LANG "$LANG"
    [ -z "${RUSTUP_HOME-}" ] || set -- "$@" --setenv RUSTUP_HOME "$RUSTUP_HOME"
    [ -z "${SUPPLY_PA_DEPS-}" ] || set -- "$@" --setenv SUPPLY_PA_DEPS "$SUPPLY_PA_DEPS"
    if [ -n "${SPAWN_GATE_IMPACTED_CRATES-}" ] && [ "$tree" = "$work/candidate" ] &&
        [ -z "${SPAWN_GATE_RED_UNSOLVED-}" ] && [ -z "${SPAWN_GATE_BASE_CHECK-}" ]; then
        set -- "$@" --setenv SPAWN_GATE_IMPACTED_CRATES "$SPAWN_GATE_IMPACTED_CRATES"
    fi
    [ -z "$sandbox_gate_bin" ] || set -- "$@" --setenv SPAWN_GATE_BIN /tmp/spawn-gate-pin/spawn-gate
    [ -n "$sandbox_db_url" ] && set -- "$@" --args 9
    set -- "$@" --chdir "$tree" --
    # shellcheck disable=SC2016
    set -- "$@" sh -c 'printf s >&4; exec 4>&- 2>&3 3>&-; exec "$@"' sandbox-start
    while [ "$count" -gt 0 ]; do
        set -- "$@" "$1"
        shift
        count=$((count - 1))
    done
    sandbox_status=0
    sandbox_started=""
    sandbox_said=""
    : >"$sandbox_tmp.started"
    if [ -n "${SPAWN_GATE_TEST_HOLD-}" ] && [ -e "$SPAWN_GATE_TEST_HOLD" ] &&
        [ -n "$sandbox_masked" ] && [ -n "${sandbox_hold_here-}" ]; then
        printf '%s\n' "$tree" >"$SPAWN_GATE_TEST_HOLD.held"
        sandbox_held=0
        while [ -e "$SPAWN_GATE_TEST_HOLD" ] && [ "$sandbox_held" -lt 600 ]; do
            sleep 0.1
            sandbox_held=$((sandbox_held + 1))
        done
    fi
    if [ -n "$sandbox_db_url" ]; then
        "$@" </dev/null 9<"$work/sandbox-db-args" 3>&2 2>"$sandbox_tmp.bwrap" 4>"$sandbox_tmp.started" ||
            sandbox_status=$?
    else
        "$@" </dev/null 3>&2 2>"$sandbox_tmp.bwrap" 4>"$sandbox_tmp.started" || sandbox_status=$?
    fi
    [ ! -s "$sandbox_tmp.started" ] || sandbox_started=1
    if [ -s "$sandbox_tmp.bwrap" ]; then
        sandbox_said=$(cat "$sandbox_tmp.bwrap")
        cat "$sandbox_tmp.bwrap" >&2
    fi
    rm -f "$sandbox_tmp.started" "$sandbox_tmp.bwrap"
    chmod -R u+w "$sandbox_tmp" 2>/dev/null || true
    python3 -I -c 'import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$sandbox_tmp"
    return "$sandbox_status"
}

sandbox() {
    sandbox_rc=0
    sandbox_once "$@" || sandbox_rc=$?
    [ "$sandbox_rc" -ne 0 ] && [ -z "$sandbox_started" ] || return "$sandbox_rc"
    if sandbox_retry "$@"; then sandbox_rc=0; else sandbox_rc=$?; fi
    [ -n "$sandbox_started" ] || sandbox_never "$@"
    return "$sandbox_rc"
}
sandbox_retry() {
    sandbox_gone=""
    sandbox_ifs=$IFS
    IFS='
'
    for sandbox_path in $sandbox_masked; do
        case "$sandbox_said" in
        *"$sandbox_path"*)
            if [ ! -e "$sandbox_path" ] && [ ! -L "$sandbox_path" ]; then
                sandbox_gone=$sandbox_path sandbox_became="went away"
                break
            fi
            if [ -f "$sandbox_path" ] && [ ! -L "$sandbox_path" ]; then
                sandbox_gone=$sandbox_path sandbox_became="became a regular file"
                break
            fi
            ;;
        esac
    done
    IFS=$sandbox_ifs
    [ -n "$sandbox_gone" ] || return "$sandbox_rc"
    sandbox_line="sandbox: $sandbox_gone $sandbox_became between the mask check and bwrap's mount"
    sandbox_line="$sandbox_line (bwrap: $(printf '%s\n' "$sandbox_said" | head -n 1)); started again without it"
    echo "$sandbox_line" >&2
    printf '%s\n' "$sandbox_line" >>"$work/sandbox-retries" 2>/dev/null || :
    sandbox_once "$@"
}

sandbox_note=""
sandbox_started=""
sandbox_never() {
    sandbox_never_tree=$1
    shift
    if [ "${1-}" = env ]; then
        shift
        while [ $# -gt 0 ]; do
            case "$1" in *=*) shift ;; *) break ;; esac
        done
    fi
    sandbox_never_what=$(printf '%s %s' "${1-}" "${2-}" | sed 's/ *$//')
    sandbox_never_said=$(printf '%s\n' "$sandbox_said" | sed -n '/./{p;q;}')
    sandbox_never_line="sandbox: $sandbox_never_what in $sandbox_never_tree never started"
    sandbox_never_line="$sandbox_never_line (bwrap exited $sandbox_rc: ${sandbox_never_said:-it said nothing})"
    echo "$sandbox_never_line" >&2
    printf '%s|%s|%s\n' "$sandbox_never_tree" "$sandbox_never_what" "$sandbox_never_line" \
        >>"${sandbox_note:-$work/sandbox-never-started}" 2>/dev/null || :
}
sandbox_fault() { # <note> [<scenario>]
    sandbox_checked=1
    sandbox_fault_entry=$(awk -F'|' -v c="$work/candidate" '$1 == c { print; exit }' "$1" 2>/dev/null)
    if [ -n "$sandbox_fault_entry" ] && [ -z "$base_only" ]; then
        sandbox_once "$work/candidate" true >/dev/null 2>&1 || :
        sandbox_fault_candidate=$sandbox_started
        sandbox_once "$work/baseline" true >/dev/null 2>&1 || :
        sandbox_fault_base=$sandbox_started
        if [ -z "$sandbox_fault_candidate" ] && [ -n "$sandbox_fault_base" ]; then
            sandbox_once "$work/candidate" true >/dev/null 2>&1 || :
            sandbox_fault_candidate=$sandbox_started
        fi
        if [ -z "$sandbox_fault_candidate" ] && [ -n "$sandbox_fault_base" ]; then
            verdict rejected "the sandbox cannot start in the candidate's tree, where it starts in the base's: ${sandbox_fault_entry#*|*|}"
            exit 0
        fi
    else
        sandbox_fault_entry=$(sed -n '1p' "$1" 2>/dev/null)
    fi
    sandbox_fault_what=${sandbox_fault_entry#*|}
    sandbox_fault_what=${sandbox_fault_what%%|*}
    case "${sandbox_fault_entry%%|*}" in
    "$work/candidate") sandbox_fault_tree=candidate ;;
    "$work/baseline") sandbox_fault_tree=base ;;
    *) sandbox_fault_tree=gate ;;
    esac
    host_fault "${2:-${sandbox_fault_what:-sandbox}}" sandbox "never started" \
        "${sandbox_fault_entry#*|*|}: a host fault, not a verdict on the candidate" \
        sandbox_never_started "$sandbox_fault_tree"
}

extract() {
    mkdir -p "$2"
    git --git-dir="$repo" archive "$1" | tar -x -C "$2"
}

# Scan visible host writable sockets before running candidate code and mask them.
mkdir "$work/socket-scan"
sandbox "$work/socket-scan" find / \( -path /proc -o -path /sys -o -path /dev \) -prune -o \
    -type s -writable -print >"$work/sockets" 2>/dev/null || true
if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started" socket-scan; fi
sandbox_paths=$(printf '%s\n' /bin /etc /lib /lib32 /lib64 /libx32 /nix /gnu /opt /sbin /usr \
    "$work" "$scenarios" "$HOME" "$cargo_home" "$rustup_home" "$controller/scripts" "$gate_scripts" \
    "$controller/web/node_modules" "$scenario" "$db_socket" "$sandbox_db_mount" "$sandbox_db_dir" \
    "$PATH" | tr ':' '\n'
printf '%s%s' "$home_binds" "$hidden_path_dirs")
needed_by_sandbox() {
    [ "$1" = / ] && return 0
    printf '%s\n' "$sandbox_paths" | awk -v dir="${1%/}" '
        $0 == "" || $0 == "/" { next }
        { sub(/\/$/, "") }
        index(dir "/", $0 "/") == 1 || index($0 "/", dir "/") == 1 { found = 1; exit }
        END { exit !found }'
}
while IFS= read -r found_socket; do
    [ "$found_socket" = "$db_socket" ] && continue
    [ "$found_socket" = "$sandbox_db_mount" ] && continue
    found_dir=$(dirname "$found_socket")
    if needed_by_sandbox "$found_dir"; then mask="file $found_socket"; else mask="directory $found_dir"; fi
    case "
$socket_masks" in *"
$mask
"*) continue ;; esac
    socket_masks="$socket_masks$mask
"
done <"$work/sockets"
[ -z "$socket_masks" ] || echo "| sockets hidden from the sandbox: $(printf '%s' "$socket_masks" | grep -c .)"

build() { # 0 ok, 127 missing toolchain, 2 failed
    [ -f "$scenarios/build" ] || return 0
    sandbox_hold_here=1
    [ "$(sandbox_hold_at)" != base-run ] || sandbox_hold_here=""
    build_status=0
    sandbox "$1" env ${gate_build_jobs:+"CARGO_BUILD_JOBS=$gate_build_jobs"} sh "$scenarios/build" >"$work/build.log" 2>&1 ||
        build_status=$?
    sandbox_hold_here=""
    [ "$build_status" -eq 0 ] || {
        bar '| build: ' "$work/build.log" | tail -n 30
        if [ "$build_status" -eq 127 ]; then return 127; fi
        return 2
    }
}

# Host scenario slots & parallel job scheduler.
slot_acquire() {
    slot_held="" slot_n="" slot_wait_ms=0 slot_said="" slot_gave_up=""
    [ "$gate_slots" -gt 0 ] || return 0
    rm -f "$1/waiting" "$1/waiting.said" "$1/waiting.said.n" 2>/dev/null || :
    slot_from=$(stage_now)
    if [ "$slot_priority" = normal ] && [ -e "$slot_dir/demand" ] &&
        { exec 5>>"$slot_dir/demand"; } 2>/dev/null; then
        flock -s 5 2>/dev/null || exec 5>&-
    fi
    while [ -z "$slot_held" ]; do
        slot_scan=1
        if [ "$slot_priority" = low ]; then
            slot_scan=""
            if [ ! -e "$slot_dir/demand" ]; then
                if [ ! -e "$slot_dir/slot.1" ]; then gate_slots=0; return 0; fi
                (umask 077 && : >>"$slot_dir/demand") 2>/dev/null || :
            fi
            if [ -e "$slot_dir/demand" ] && { exec 5>>"$slot_dir/demand"; } 2>/dev/null; then
                flock -n -x 5 2>/dev/null && slot_scan=1
            else
                slot_scan=1
            fi
        fi
        slot_i=1
        while [ -n "$slot_scan" ] && [ "$slot_i" -le "$gate_slots" ]; do
            if [ ! -e "$slot_dir/slot.$slot_i" ]; then
                exec 5>&-
                gate_slots=0
                return 0
            fi
            exec 6>>"$slot_dir/slot.$slot_i"
            if flock -n 6 2>/dev/null; then
                slot_held=$slot_dir/slot.$slot_i
                slot_n=$slot_i
                break
            fi
            exec 6>&-
            slot_i=$((slot_i + 1))
        done
        [ "$slot_priority" != low ] || exec 5>&-
        if [ -z "$slot_held" ]; then
            slot_wait_ms=$(($(stage_now) - slot_from))
            if [ "$slot_wait_ms" -ge $((slot_wait * 1000)) ]; then
                exec 5>&-
                rm -f "$1/waiting" 2>/dev/null || :
                slot_gave_up=1
                return 0
            fi
            [ -n "$slot_said" ] || : >"$1/waiting" 2>/dev/null || :
            slot_said=1
            sleep 0.2
        fi
    done
    exec 5>&-
    [ -z "$slot_said" ] || rm -f "$1/waiting" 2>/dev/null || :
    slot_wait_ms=$(($(stage_now) - slot_from))
}
spoken_wait() {
    if [ "$1" -ge 60000 ]; then
        printf '%s.%s min' "$(($1 / 60000))" "$((($1 % 60000) / 6000))"
    else
        printf '%s.%s s' "$(($1 / 1000))" "$((($1 % 1000) / 100))"
    fi
}
slot_no_room() {
    slot_gave=$(cat "$1/slot-waited" 2>/dev/null || echo 0)
    slot_name=$(cat "$1/scenario" 2>/dev/null || true)
    gate_finalize no_room no_room
    echo "| $(basename "$slot_name"): gave up waiting for a host scenario slot after $(spoken_wait "$slot_gave") ($slot_busy)"
    gate_emit_verdict no-room --check "host scenario slot" --waited-ms "$slot_gave" --budget "$gate_slots" --scenario "$(basename "$slot_name")"
}
slot_release() { [ -z "$slot_held" ] || { exec 6>&-; slot_held=""; }; }
slot_claim() {
    slot_acquire "$1"
    if [ -n "$slot_gave_up" ]; then
        job_say "| gave up waiting for a host scenario slot after $(spoken_wait "$slot_wait_ms") ($slot_busy)"
        printf 'waited %s for a host scenario slot (all %s taken, shared by every gate on this host)\n' "$(spoken_wait "$slot_wait_ms")" "$gate_slots" >"$1/runs"
        printf '%s\n' "$slot_wait_ms" >"$1/slot-waited"
        job_done abort
        return 1
    fi
    if [ "$slot_wait_ms" -ge 200 ]; then
        job_say "| waited $((slot_wait_ms / 1000)).$((slot_wait_ms % 1000 / 100)) s for host scenario slot $slot_n of $gate_slots (shared by every gate on this host)"
    fi
}
sandbox_hold_at() { [ -n "${SPAWN_GATE_TEST_HOLD-}" ] && sed -n '1p' "$SPAWN_GATE_TEST_HOLD" 2>/dev/null || :; }
job_run() { # <job> <run> <tree> <scenario>
    sandbox_note=$1/never-started sandbox_hold_here=""
    [ "$3" = "$work/baseline" ] && [ "$(sandbox_hold_at)" = base-run ] && sandbox_hold_here=1
    [ -n "$slot_kept" ] || slot_claim "$1" || return 125
    {
        {
            run_status=0
            sandbox "$3" env SPAWN_BIN="$(spawn_bin "$3")" SPAWN_BASELINE_TREE="$work/baseline" \
                SPAWN_GATE_SCENARIOS="$scenarios" CARGO_TARGET_DIR="$3/target" sh "$4" 6>&- 8>&- &
            printf '%s\n' "$!" >"$1/pid"
            wait "$!" || run_status=$?
            rm -f "$1/pid"
            echo "$run_status" >"$1/status.$2"
        } | tee "$1/out.$2"
    } >"$1/log.$2" 2>&1
    [ -n "$slot_kept" ] || slot_release
    [ "${SPAWN_GATE_TEST_LOST_RUN-}" != "$(basename "$4")" ] || rm -f "$1/status.$2"
    if ! grep -qxE '[0-9]+' "$1/status.$2" 2>/dev/null; then
        echo "gate: the run of $(basename "$4") left no status: the gate lost it (not an exit of the scenario's)" >>"$1/log.$2" 2>/dev/null || :
        return 4
    fi
    return "$(cat "$1/status.$2")"
}
job_step() { # <run-num> <tree> <scenario> [base] -> sets step_rc, step_ms; returns 1 on slot-waited/base-never-started
    run_at=$(stage_now) step_rc=0
    job_run "$job" "$1" "$2" "$3" || step_rc=$?
    [ ! -e "$job/slot-waited" ] || return 1
    if [ "${4-}" = base ] && base_never_started; then return 1; fi
    job_output "$1"
    step_ms=$(($(stage_now) - run_at))
}
wait_alone() { : >"$job/alone.asked"; until [ -e "$job/alone.now" ]; do sleep 0.2; done; }
job_say() { printf '%s\n' "$*" >>"$job/text.$job_part"; }
job_output() { bar '| ' "$job/log.$1" | tail -n 60 >>"$job/text.$job_part"; }
job_stage() { printf 'text %s\nstage %s %s|%s\n' "$job/text.$job_part" "$1" "$2" "$3" >>"$job/events"; job_part=$((job_part + 1)); }
job_done() { printf 'text %s\n' "$job/text.$job_part" >>"$job/events"; printf '%s\n' "$*" >"$job/result.new" && mv -f "$job/result.new" "$job/result"; }
job_print() {
    while IFS= read -r event; do
        case "$event" in
        "text "*) [ ! -f "${event#text }" ] || cat -- "${event#text }" ;;
        "stage "*) event=${event#stage }; run_stage "${event#* }" "${event%% *}" ;;
        esac
    done <"$1/events"
}
run_stage() { phase_runs_ms=$((phase_runs_ms + $2)); phase_runs=$((phase_runs + 1)); stage_emit gate "${1%%|*}" "$2" "${1#*|}" ; }

snapshot_bin() {
    sandbox "$1" sh -c '[ -f target/debug/spawn ] || exit 0
        mkdir -p target/gate && cp target/debug/spawn target/gate/spawn.new && mv -f target/gate/spawn.new target/gate/spawn &&
        if [ -f target/debug/spawn-hc ] && [ ! -L target/debug/spawn-hc ]; then
            cp target/debug/spawn-hc target/gate/spawn-hc.new && mv -f target/gate/spawn-hc.new target/gate/spawn-hc
        else rm -f target/gate/spawn-hc; fi' >"$work/snapshot.log" 2>&1 || {
        bar '| snapshot: ' "$work/snapshot.log" | tail -n 5; return 1
    }
}
spawn_bin() { if [ -f "$1/target/gate/spawn" ]; then printf '%s' "$1/target/gate/spawn"; else printf '%s' "$1/target/debug/spawn"; fi; }
binary_hash() {
    [ -f "$1/target/gate/spawn" ] && [ ! -L "$1/target/gate/spawn" ] || return 0
    bh_spawn=$(sha256sum <"$1/target/gate/spawn" 2>/dev/null | cut -d' ' -f1) || return 0
    [ -n "$bh_spawn" ] || return 0
    if [ -L "$1/target/gate/spawn-hc" ]; then return 0
    elif [ -f "$1/target/gate/spawn-hc" ]; then
        bh_hc=$(sha256sum <"$1/target/gate/spawn-hc" 2>/dev/null | cut -d' ' -f1) || return 0
        [ -n "$bh_hc" ] || return 0
        printf 'spawn %s\nspawn-hc %s\n' "$bh_spawn" "$bh_hc" | sha256sum | cut -d' ' -f1
    else printf '%s\n' "$bh_spawn"
    fi
}

serial_list=""
[ ! -f "$scenarios/serial" ] || serial_list=$(grep -v '^#' "$scenarios/serial" | grep . || true)
runs_alone() { [ -n "$serial_list" ] && printf '%s\n' "$serial_list" | grep -qxF -- "$(basename "$1")"; }
solo_run() { # <job> <name>
    solo_name="$run_name (alone)" solo_as=", as the base ran" solo_pg=""
    [ -z "${solo_base_how-}" ] || solo_as=""
    job_say "| == $solo_name: it failed at $gate_jobs at a time on the candidate and the base passes it ${solo_base_how-alone}: once more on the candidate, alone, on a fresh test server$solo_as"
    if [ -n "$gate_pg" ]; then
        gate_pg_pid=""
        if ! gate_pg_start "$1/pg.solo" 1; then
            gate_pg_stop
            printf '%s\n' "$on_candidate on the candidate; $base_runs on the base, run now; no run alone" >"$1/runs"
            echo "the test server of its own for the candidate's run alone did not start" >"$1/infrastructure"
            run_status=abort
            return 0
        fi
        solo_pg=1 sandbox_db_socket=$gate_pg_socket
        job_say "| test database: a server of its own for the candidate's run alone, up in $gate_pg_ms ms"
    fi
    solo_step_ok=1
    job_step 6 "$work/candidate" "$job_scenario" || solo_step_ok=""
    if [ -n "$solo_pg" ]; then gate_pg_stop; sandbox_db_socket=""; fi
    [ -n "$solo_step_ok" ] || return 1
    solo=$step_rc solo_ms=$step_ms
    job_stage "$solo_ms" "exit $solo" "$solo_name"
    loaded=$on_candidate on_candidate="$loaded at $gate_jobs at a time, then $solo alone"
    printf '%s\n' "$on_candidate on the candidate; $base_runs on the base, run now" >"$1/runs"
    solo_slack=${SPAWN_GATE_SOLO_SLOW_MS-15000}
    case "$solo_slack" in '' | *[!0-9]*) solo_slack=15000 ;; esac
    case "$solo" in
    0)
        if [ "$solo_ms" -gt $((2 * base_ms_max)) ] && [ "$solo_ms" -gt $((base_ms_max + solo_slack)) ]; then
            echo "slower alone than the base (alone $solo_ms ms, the base $base_ms_list ms)" >"$1/slower"
            job_say "| $2 passes alone on the candidate but slower than the base by more than twice and $solo_slack ms (alone $solo_ms ms, the base $base_ms_list ms; $on_candidate): candidate failure"
            run_status=1
        else
            job_say "| $2: load-sensitive: fails at $gate_jobs at a time ($loaded), passes alone ($solo) as the base does ($base_runs): not this candidate's failure; root fix wanted"
            echo "load-sensitive on the candidate: fails at $gate_jobs at a time ($loaded), passes alone ($solo) as the base does ($base_runs): no verdict" >"$1/reason"
            "$SPAWN_GATE_BIN" load-sensitive-record --scenario "$2" --runs "$loaded at $gate_jobs at a time; $solo alone" \
                --base "$base_runs ${solo_base_how-alone}" --solo-ms "$solo_ms" --base-ms "$base_ms_list" >"$1/load-sensitive"
            run_status=load_sensitive
        fi
        ;;
    1) job_say "| $2 fails on the candidate ($on_candidate) and passes on the base, run now ($base_runs): candidate failure, alone too"; run_status=1 ;;
    *) : >"$1/solo"; run_status=harness ;;
    esac
    return 0
}

quarantine_list=""
[ ! -f "$scenarios/quarantined" ] || quarantine_list=$(grep -v '^#' "$scenarios/quarantined" | grep . || true)
is_quarantined() { [ -n "$quarantine_list" ] && [ "$1" != "$scenario" ] && printf '%s\n' "$quarantine_list" | grep -qxF -- "$(basename "$1")"; }

gate_times_dir=""
job_times_dir() {
    if [ -z "$gate_times_dir" ]; then
        jt_root=$(git --git-dir="$repo" rev-list --max-parents=0 "$base_commit" 2>/dev/null | LC_ALL=C sort | head -n 1)
        gate_times_dir=${XDG_CACHE_HOME:-$HOME/.cache}/spawn/gate-times/${jt_root:-unknown}
        mkdir -p "$gate_times_dir" 2>/dev/null || :
    fi
    printf '%s' "$gate_times_dir"
}
job_time() {
    jt_held=$(cat "$(job_times_dir)/$1.$2" 2>/dev/null) || jt_held=""
    case "$jt_held" in '' | *[!0-9]*) ;; *) printf '%s' "$jt_held" ;; esac
}
job_time_note() {
    case "$(cat "$2/result" 2>/dev/null)" in 0 | solved | unsolved) ;; *) return 0 ;; esac
    [ ! -e "$2/slot-waited" ] && [ ! -s "$2/never-started" ] || return 0
    jn_ms=$(awk '$1 == "stage" { ms += $2 } END { print ms + 0 }' "$2/events" 2>/dev/null) || return 0
    jn_last=$(cat "$2/ms" 2>/dev/null) || jn_last=0
    case "$jn_last" in '' | *[!0-9]*) jn_last=0 ;; esac
    jn_ms=$((jn_ms + jn_last))
    [ "${jn_ms:-0}" -gt 0 ] 2>/dev/null || return 0
    atomic_write_text "$(job_times_dir)/$1.$(basename "$(cat "$2/scenario")")" "$jn_ms" || :
}
job_order() { # <phase> <count>
    jo_i=1 jo_known=0 jo_rest=0
    : >"$work/order.$1"
    while [ "$jo_i" -le "$2" ]; do
        jo_job=$jobs_dir/$1.$jo_i
        if [ -e "$jo_job/first" ]; then
            jo_group=-1 jo_ms=0
        elif [ -e "$jo_job/alone" ]; then
            jo_group=0 jo_ms=0
        elif [ -e "$jo_job/head" ]; then
            jo_group=1 jo_ms=0
        else
            jo_group=2
            jo_ms=$(job_time "$1" "$(basename "$(cat "$jo_job/scenario")")")
            if [ ! -e "$jo_job/result" ]; then
                jo_rest=$((jo_rest + 1))
                [ -z "$jo_ms" ] || jo_known=$((jo_known + 1))
            fi
            [ -n "$jo_ms" ] || jo_ms=999999999999
        fi
        [ "$gate_jobs" -gt 1 ] || [ "$jo_group" -lt 0 ] || jo_group=0 jo_ms=0
        printf '%s %s %s\n' "$jo_group" "$jo_ms" "$jo_i" >>"$work/order.$1"
        jo_i=$((jo_i + 1))
    done
    jo_order=$(sort -k1,1n -k2,2nr -k3,3n "$work/order.$1" | awk '{ printf "%s%s", sep, $3; sep = " " }')
    if [ "$jo_order" != "$(seq -s ' ' 1 "$2")" ] && [ "$2" -gt 0 ]; then
        jo_names=""
        for jo_i in $jo_order; do
            [ ! -e "$jobs_dir/$1.$jo_i/result" ] || continue
            jo_names="$jo_names $(basename "$(cat "$jobs_dir/$1.$jo_i/scenario")")"
        done
        [ -z "$jo_names" ] ||
            echo "| $1 start order (serial list first, then the task and check-tests, then longest first by the last runs' times, $jo_known of $jo_rest known):$jo_names"
    fi
}

run_jobs() { # <phase> <count> <start> <finished> <printed>
    rj_phase=$1 rj_count=$2 rj_start=$3 rj_finished=$4 rj_printed=$5
    jobs_stop=$rj_count
    rj_print=1 rj_running="" rj_busy=0 rj_alone=""
    job_order "$rj_phase" "$rj_count"
    rj_pending=$jo_order
    while [ "$rj_print" -le "$jobs_stop" ]; do
        rj_changed="" rj_left="" rj_blocked=""
        for rj_next in $rj_pending; do
            [ "$rj_next" -le "$jobs_stop" ] || continue
            rj_job=$jobs_dir/$rj_phase.$rj_next
            [ ! -e "$rj_job/result" ] || continue
            if [ -n "$rj_blocked" ] || [ -n "$rj_alone" ]; then rj_left="$rj_left $rj_next"; continue; fi
            if [ -e "$rj_job/alone" ]; then
                if [ "$rj_busy" -ne 0 ]; then rj_blocked=1 rj_left="$rj_left $rj_next"; continue; fi
                rj_alone=$rj_next
            elif [ "$rj_busy" -ge "$gate_jobs" ]; then
                rj_blocked=1 rj_left="$rj_left $rj_next"; continue
            fi
            (
                trap - EXIT HUP INT TERM
                "$rj_start" "$rj_job" || :
                [ -e "$rj_job/result" ] || {
                    job=$rj_job job_part=error
                    job_say "| gate: the run of $(basename "$(cat "$rj_job/scenario")") ended without a result"
                    job_done error
                }
            ) </dev/null >>"$rj_job/errors" 2>&1 &
            printf '%s\n' "$!" >"$rj_job/job.pid"
            phase_started=$((phase_started + 1)) rj_running="$rj_running $rj_next" rj_busy=$((rj_busy + 1)) rj_changed=1
        done
        rj_pending=$rj_left rj_still=""
        for rj_i in $rj_running; do
            rj_job=$jobs_dir/$rj_phase.$rj_i
            if [ -e "$rj_job/waiting" ]; then
                rj_wait_name=$(basename "$rj_job")
                if [ ! -e "$rj_job/waiting.said" ]; then
                    echo "| $rj_wait_name: waiting for a host scenario slot ($slot_busy)"
                    : >"$rj_job/waiting.said" 2>/dev/null || :
                    echo 0 >"$rj_job/waiting.said.n" 2>/dev/null || :
                else
                    rj_wait_from=$(date -r "$rj_job/waiting" +%s 2>/dev/null || echo 0)
                    rj_wait_due=$((($(date +%s) - rj_wait_from) / 600))
                    rj_wait_said=$(cat "$rj_job/waiting.said.n" 2>/dev/null || echo 0)
                    if [ "$rj_wait_due" -gt "$rj_wait_said" ] && [ "$rj_wait_due" -gt 0 ]; then
                        echo "| $rj_wait_name: still waiting for a host scenario slot ($((rj_wait_due * 10)) min; $slot_busy)"
                        echo "$rj_wait_due" >"$rj_job/waiting.said.n" 2>/dev/null || :
                    fi
                fi
            fi
            if [ ! -e "$rj_job/result" ] && ! kill -0 "$(cat "$rj_job/job.pid")" 2>/dev/null && [ ! -e "$rj_job/result" ]; then
                { echo "gate: the run of $(basename "$(cat "$rj_job/scenario")") was killed"; cat "$rj_job/errors"; } | bar '| ' >"$rj_job/text.killed"
                printf 'text %s\n' "$rj_job/text.killed" >>"$rj_job/events"
                echo error >"$rj_job/result"
            fi
            if [ -e "$rj_job/result" ]; then
                "$rj_finished" "$rj_job" "$rj_i"
                job_time_note "$rj_phase" "$rj_job"
                [ "$rj_alone" != "$rj_i" ] || rj_alone=""
                rj_busy=$((rj_busy - 1)) rj_changed=1
            else
                rj_still="$rj_still $rj_i"
            fi
        done
        rj_running=""
        for rj_i in $rj_still; do
            if [ "$rj_i" -gt "$jobs_stop" ]; then
                job_stop "$jobs_dir/$rj_phase.$rj_i"
                [ "$rj_alone" != "$rj_i" ] || rj_alone=""
                rj_busy=$((rj_busy - 1)) rj_changed=1
            else rj_running="$rj_running $rj_i"
            fi
        done
        if [ -z "$rj_alone" ]; then
            for rj_i in $rj_running; do
                rj_job=$jobs_dir/$rj_phase.$rj_i
                if [ -e "$rj_job/alone.asked" ] && [ ! -e "$rj_job/alone.now" ]; then rj_alone=$rj_i; break; fi
            done
        fi
        if [ -n "$rj_alone" ] && [ -e "$jobs_dir/$rj_phase.$rj_alone/alone.asked" ] && [ ! -e "$jobs_dir/$rj_phase.$rj_alone/alone.now" ]; then
            rj_beside=""
            for rj_i in $rj_running; do
                [ "$rj_i" != "$rj_alone" ] || continue
                rj_job=$jobs_dir/$rj_phase.$rj_i
                [ -e "$rj_job/alone.asked" ] && [ ! -e "$rj_job/alone.now" ] || rj_beside=1
            done
            if [ -z "$rj_beside" ]; then : >"$jobs_dir/$rj_phase.$rj_alone/alone.now"; rj_changed=1; fi
        fi
        while [ "$rj_print" -le "$jobs_stop" ] && [ -e "$jobs_dir/$rj_phase.$rj_print/result" ]; do
            "$rj_printed" "$jobs_dir/$rj_phase.$rj_print" "$rj_print"
            rj_print=$((rj_print + 1)) rj_changed=1
        done
        [ -n "$rj_changed" ] || sleep 0.2
    done
    for rj_i in $rj_running; do job_stop "$jobs_dir/$rj_phase.$rj_i"; done
}

phase_start() { # <base|candidate>
    [ -n "${setup_ms-}" ] || setup_ms=$(($(stage_now) - gate_started))
    phase_open=$1 phase_at=$(stage_now)
    phase_base_ms=$base_ms phase_candidate_ms=$candidate_ms
    phase_runs_ms=0 phase_runs=0 phase_started=0
}
phase_time() { # <base|candidate>
    [ "$phase_started" -gt 0 ] || return 0
    phase_started=0
    phase_wall=$(($(stage_now) - phase_at))
    case "$1" in
    base) base_ms=$((phase_base_ms + phase_wall)) ;;
    candidate) candidate_ms=$((phase_candidate_ms + phase_wall)) ;;
    esac
    [ "$phase_runs" -gt 0 ] || return 0
    echo "| $1 runs: $phase_runs in $((phase_wall / 1000)) s, $gate_jobs at a time" \
        "(their own time: $((phase_runs_ms / 1000)) s)"
}

# Static checks (paths, build-keys, cargo metadata, lints-and-tests).
run_static_check() {
    rc=0
    "$SPAWN_GATE_BIN" static-check "$@" --reason-file "$work/static.reason" || rc=$?
    case "$rc" in
    0) return 0 ;;
    1) verdict rejected "$(cat "$work/static.reason")"; exit 0 ;;
    *) echo "gate: spawn-gate static-check failed (exit $rc)" >&2; exit 3 ;;
    esac
}

git -c core.quotePath=false --git-dir="$repo" diff --no-renames --no-ext-diff --name-only -z \
    "$base_commit" "$candidate_commit" >"$work/changed.nul"
gate_pin_host_bin "static checks"
run_static_check --stage paths --changed-nul "$work/changed.nul" --protected "$scenarios/protected"
tr '\000' '\n' <"$work/changed.nul" >"$work/changed"
changed=$(cat "$work/changed")

extract "$baseline" "$work/baseline"
extract "$candidate" "$work/candidate"

run_static_check --stage build-keys --candidate-dir "$work/candidate"
if [ -f "$work/candidate/Cargo.toml" ] && command -v cargo >/dev/null 2>&1; then
    if ! sandbox "$work/candidate" cargo metadata --no-deps --offline --format-version 1 \
        >"$work/metadata.json" 2>"$work/metadata.log"; then
        bar '| metadata: ' "$work/metadata.log" | tail -n 20
        verdict rejected "candidate's manifests do not parse"
        exit 0
    fi
    if grep -q '"custom-build"' "$work/metadata.json"; then
        echo "| a workspace member of the candidate has a build script"
        verdict rejected "candidate adds build-time code (a build script target)"
        exit 0
    fi
    if grep -q '"proc-macro"' "$work/metadata.json"; then
        echo "| a workspace member of the candidate is a proc-macro crate"
        verdict rejected "candidate adds build-time code (a proc-macro crate)"
        exit 0
    fi
    command -v jq >/dev/null 2>&1 || { echo "gate: jq is required to read cargo metadata" >&2; exit 3; }
    host_triple=$(cd "$work" && rustc -vV 2>/dev/null | sed -n 's/^host: //p')
    local_build_time() {
        sandbox "$1" cargo metadata --offline --format-version 1 --manifest-path "$2/Cargo.toml" \
            ${host_triple:+--filter-platform "$host_triple"} >"$work/metadata-full.json" 2>>"$work/metadata.log" || return 1
        jq -r --arg tree "$2/" '.packages[] | select(.source == null)
            | select([.targets[].kind[]] | any(. == "proc-macro" or . == "custom-build"))
            | "\(.manifest_path | ltrimstr($tree) | sub("/?Cargo.toml$"; ""))\t\(.name)"' \
            "$work/metadata-full.json" | LC_ALL=C sort
    }
    : >"$work/build-time.base"
    if ! local_build_time "$work/candidate" "$work/candidate" >"$work/build-time.candidate"; then
        bar '| metadata: ' "$work/metadata.log" | tail -n 20
        if [ -f "$work/baseline/Cargo.toml" ] && { mkdir -p "$work/base-metadata"; ! local_build_time "$work/base-metadata" "$work/baseline" >/dev/null; }; then
            echo "| dependencies: cannot judge: the base's dependency graph does not resolve offline on this host either (its cargo registry lacks a crate the base needs)"
            [ -z "$base_only" ] || exit 4
            cannot_judge dependencies 1
        fi
        verdict rejected "candidate's dependency graph does not resolve offline"
        exit 0
    fi
    if [ -s "$work/build-time.candidate" ] && [ -f "$work/baseline/Cargo.toml" ]; then
        mkdir -p "$work/base-metadata"
        local_build_time "$work/base-metadata" "$work/baseline" >"$work/build-time.base" || : >"$work/build-time.base"
    fi
    new_build_time=$(LC_ALL=C comm -23 "$work/build-time.candidate" "$work/build-time.base" | cut -f2)
    edited_build_time=$(LC_ALL=C comm -12 "$work/build-time.candidate" "$work/build-time.base" |
        while IFS='	' read -r crate_dir crate_name; do
            printf '%s\n' "$changed" | awk -v dir="$crate_dir/" 'dir == "/" || index($0, dir) == 1 { found = 1 } END { exit !found }' && printf '%s\n' "$crate_name"
        done || true)
    new_build_time=$(printf '%s\n%s\n' "$new_build_time" "$edited_build_time" | grep . || true)
    if [ -n "$new_build_time" ]; then
        bt_flat=$(printf '%s' "$new_build_time" | tr '\n' ' ' | sed 's/ $//')
        echo "| local crates with build-time code, new or changed: $bt_flat"
        verdict rejected "candidate adds build-time code (a local proc-macro or build script outside the workspace: $bt_flat)"
        exit 0
    fi
fi

git -c core.quotePath=false --git-dir="$repo" diff -U0 --no-renames --no-color --no-ext-diff \
    --no-textconv --src-prefix=a/ --dst-prefix=b/ "$base_commit" "$candidate_commit" -- '*.rs' >"$work/touched-rust.diff"
run_static_check --stage lints-and-tests --base-dir "$work/baseline" --candidate-dir "$work/candidate" --touched-diff "$work/touched-rust.diff"

# Base cache keys, toolchain probe, and preflight (# needs:).
blob() { git hash-object --no-filters -- "$1"; }
gate_key="gate $(blob "$0")"
[ -f "$(dirname "$0")/../pg-url.sh" ] && gate_key="$gate_key $(blob "$(dirname "$0")/../pg-url.sh")"
[ -f "$(dirname "$0")/gate-pg.sh" ] && gate_key="$gate_key $(blob "$(dirname "$0")/gate-pg.sh")"
gate_bin_lib=$(dirname "$0")/gate-bin.sh
gate_key="$gate_key gate-bin-lib $(blob "$gate_bin_lib")"
gate_bin_sha=$(gate_binary_sha256 "$SPAWN_GATE_BIN") || {
    echo "gate: cannot sha256 the resolved spawn-gate binary: $SPAWN_GATE_BIN" >&2
    exit 3
}
case "$gate_bin_sha" in
'' | *[!0-9a-f]*) echo "gate: bad sha256 for resolved spawn-gate binary: $SPAWN_GATE_BIN" >&2; exit 3 ;;
esac
gate_key="$gate_key gate-bin-sha256 $gate_bin_sha"

scenarios_key=$(cd "$scenarios" && find . -type f ! -path './protected' ! -path './retired-tests' \
    ! -path './serial' ! -path './quarantined' | grep -vE '^\./[^/]*\.sh$' | LC_ALL=C sort |
    while IFS= read -r file; do printf '%s %s\n' "$(blob "$file")" "$file"; done |
    sha256sum | cut -d' ' -f1)
bind_fingerprint() {
    bind_marked=""
    for bind_marker in .modules.yaml .pnpm/lock.yaml; do
        if [ -f "$1/$bind_marker" ]; then
            printf '%s %s\n' "$bind_marker" "$(blob "$1/$bind_marker")"
            bind_marked=1
        fi
    done
    [ -n "$bind_marked" ] ||
        printf 'listing %s\n' "$(find "$1" -printf '%P %y %s %T@ %l\n' 2>/dev/null | LC_ALL=C sort | sha256sum | cut -d' ' -f1)"
}
binds_key=none
if [ -f "$scenarios/bind" ]; then
    binds_key=$(while IFS= read -r path || [ -n "$path" ]; do
        case "$path" in '' | '#'*) continue ;; esac
        printf '%s\n%s\n' "$path" "$(bind_fingerprint "$path")"
    done <"$scenarios/bind" | sha256sum | cut -d' ' -f1)
fi
named_by() {
    sed -e 's/^[[:space:]]*#.*//' -e 's/[[:space:]]#.*//' "$1" 2>/dev/null >"$work/deps.code" || :
    grep -oE 'scripts/[A-Za-z0-9_./-]*[A-Za-z0-9_-]' "$work/deps.code" | sed "s|^|$controller/|" || true
    grep -oE '[A-Za-z0-9_-]+\.sh' "$work/deps.code" | while IFS= read -r name; do
        [ ! -f "$scenarios/$name" ] || printf '%s\n' "$scenarios/$name"
    done
    if grep -qE 'scripts/?([^A-Za-z0-9_./-]|$)|scripts/[A-Za-z0-9_./-]*[$`{]' "$work/deps.code"; then
        printf '%s\n' "$controller/scripts"
    fi
}
depends_on() {
    printf '%s\n' "$1" >"$work/deps.files"
    while :; do
        while IFS= read -r file; do [ -f "$file" ] && named_by "$file"; done <"$work/deps.files" |
            while IFS= read -r path; do
                if [ -d "$path" ]; then find "$path" -type f; else printf '%s\n' "$path"; fi
            done | cat "$work/deps.files" - | LC_ALL=C sort -u >"$work/deps.next"
        cmp -s "$work/deps.next" "$work/deps.files" && break
        mv "$work/deps.next" "$work/deps.files"
    done
    while IFS= read -r file; do
        name=${file#"$scenarios"/}
        [ "$name" != "$file" ] || name=${file#"$controller"/}
        if [ -f "$file" ]; then printf '%s %s\n' "$(blob "$file")" "$name"; else printf 'missing %s\n' "$name"; fi
    done <"$work/deps.files" | LC_ALL=C sort
}
toolchain_probe() {
    sandbox "$1" sh -c '
        for tool in "rustc -vV" "cargo -V" "node --version" "psql -V" "git --version" \
            "python3 -V" "jq --version"; do
            $tool 2>&1
            echo "${tool%% *}: $?"
        done
        if [ -z "${SPAWN_TEST_DATABASE_URL-}" ]; then
            echo "server: none"
        elif [ -f "$1" ] && . "$1" && pg_url_export "$SPAWN_TEST_DATABASE_URL"; then
            PGDATABASE=$pg_url_database PGCONNECT_TIMEOUT=10 psql -XtAc "show server_version_num" 2>&1
            echo "server: $?"
        else
            echo "server: unreadable"
        fi' toolchain "$gate_scripts/pg-url.sh" >"$2" 2>&1 || true
    if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started" toolchain; fi
    [ -z "$gate_pg_id" ] || echo "server: the gate's own, $gate_pg_kind $gate_pg_id" >>"$2"
    sha256sum <"$2" | cut -d' ' -f1
}
toolchain_key=""
toolchain() {
    [ -z "$toolchain_key" ] || return 0
    toolchain_key=$(toolchain_probe "$work/baseline" "$work/toolchain")
    echo "| base cache: toolchain $(sed -n 's/^release: /rustc /p' "$work/toolchain" | head -n 1)" \
        "$(sed -n 's/^\(cargo [^ ]*\).*/\1/p' "$work/toolchain" | head -n 1)" \
        "$(sed -n 's/^\(psql\) (PostgreSQL) \([^ ]*\).*/\1 \2/p' "$work/toolchain" | head -n 1)" \
        "$(toolchain_server)"
}
toolchain_server() {
    tc_version=$(sed -n 's/^\([0-9]\{5,6\}\)$/\1/p' "$work/toolchain" | head -n 1)
    tc_status=$(sed -n -E 's/^server: (none|unreadable|[0-9]+)$/\1/p' "$work/toolchain" | head -n 1)
    if [ -n "$tc_version" ]; then
        printf 'server %s' "$tc_version"
    elif [ "$tc_status" = none ]; then
        printf 'server none'
    elif [ "$tc_status" = unreadable ]; then
        printf "server unreadable (the gate's pg-url.sh is not visible in the sandbox)"
    else
        tc_said=$(awk '/^jq: [0-9]+$/ { after = 1; next } after && !/^server: / { print; exit }' \
            "$work/toolchain" | cut -c1-160)
        printf 'server unreachable: psql exit %s%s' "${tc_status:-unknown}" "${tc_said:+ ($tc_said)}"
    fi
}
entry_read() {
    entry_held="" entry_bin=""
    if [ -e "$1" ] || [ -L "$1" ]; then entry_held=$(cat -- "$1" 2>/dev/null) || entry_held=""; fi
    entry_last=${entry_held##*
}
    case "$entry_last" in
    "binary "*)
        if [ "$entry_last" != "$entry_held" ] && printf '%s\n' "$entry_last" | grep -qE '^binary [0-9a-f]{64}$'; then
            entry_bin=" ${entry_last#binary }"
            entry_held=${entry_held%
*}
            case "$entry_held" in
            solved | "solved
seeded-by-gate "*) ;;
            *) entry_held="" ;;
            esac
        else
            entry_held=""
        fi
        ;;
    esac
    case "$entry_held" in
    solved) printf 'solved%s' "$entry_bin" ;;
    unsolved | cannot_judge) printf '%s' "$entry_held" ;;
    "solved
seeded-by-gate "*)
        if [ "$(printf '%s\n' "$entry_held" | wc -l)" -eq 2 ] &&
            printf '%s\n' "$entry_held" | sed -n 2p |
            grep -qE '^seeded-by-gate [0-9a-f]{40} at [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$'; then
            printf 'solved%s' "$entry_bin"
        fi
        ;;
    esac
}
entry_result() {
    entry_said=$(entry_read "$1")
    printf '%s' "${entry_said%% *}"
}
entry_origin() {
    sed -n '2s/^seeded-by-gate \([0-9a-f]\{40\}\) at \(.*\)$/seeded by the gate of \1 at \2/p' -- "$1" 2>/dev/null || :
}

# Base phase job runners.
base_job() {
    job=$1 job_part=0
    objective=$(cat "$job/scenario") entry=$(cat "$job/entry") name=$(basename "$objective")
    slot_kept="" result=""
    if command -v flock >/dev/null 2>&1 && { command exec 8>>"$entry.lock"; } 2>/dev/null; then
        if [ "$slot_priority" = low ] && [ "$gate_slots" -gt 0 ]; then
            while :; do
                slot_claim "$job" || return 0
                if flock -n 8; then slot_kept=1; break; fi
                slot_release
                if [ -n "$base_only" ]; then
                    job_say "| == base: $name: skipped (another gate is judging it; that gate writes the entry)"
                    job_done skipped
                    return 0
                fi
                flock 8
                base_job_read
                [ -z "$result" ] || break
                flock -u 8
            done
        else
            flock 8
        fi
        [ -n "$result" ] || base_job_read
        if [ -n "$result" ]; then
            base_job_release
            touch -c -- "$entry" 2>/dev/null || :
            job_say "| == base: $name: $result (cached: another gate judged it meanwhile)"
            job_done cached "$result"
            return 0
        fi
    fi
    run_name="base: $name"
    job_say "| == $run_name"
    job_step 1 "$work/baseline" "$objective" base || return 0
    first=$step_rc result=""
    case "$first" in
    0) result=solved ;;
    1)
        job_stage "$step_ms" "exit 1" "$run_name"
        run_name="base: $name again (unsolved needs two runs that agree)"
        job_say "| == $run_name"
        job_step 2 "$work/baseline" "$objective" base || return 0
        [ "$step_rc" -eq 1 ] && result=unsolved
        first="1, then $step_rc"
        ;;
    6)
        job_stage "$step_ms" "cannot judge" "$run_name"
        result=cannot_judge
        ;;
    esac
    if [ -z "$result" ]; then
        printf '%s\n' "$first" >"$job/runs"
        if [ "$first" = "1, then 0" ]; then
            job_say "| $name exited $first on the base: a harness error, not a verdict; the gate aborts"
        else
            job_say "| $name exited $first on the base: a harness error, not a verdict on the candidate"
        fi
        job_stage "$(($(stage_now) - run_at))" aborted "$run_name"
        job_done abort
        base_job_release
        return 0
    fi
    entry_text=$result
    if [ "$result" = solved ]; then
        base_bin=$(cat "$work/base-binary" 2>/dev/null) || base_bin=""
        if [ -n "$base_bin" ] && [ "$(binary_hash "$work/baseline")" = "$base_bin" ]; then
            entry_text="solved
binary $base_bin"
            printf '%s\n' "$base_bin" >"$job/binary"
        fi
    fi
    if [ -d "$entry" ] && [ ! -L "$entry" ]; then rm_tree "$entry"; fi
    atomic_write_text "$entry" "$entry_text" || job_say "| base cache: could not write the entry of $name"
    job_say "| == base: $name: $result"
    job_stage "$(($(stage_now) - run_at))" "$result" "$run_name"
    job_done "$result"
    base_job_release
}
base_job_read() {
    base_held=$(entry_read "$entry")
    result=${base_held%% *}
    case "$base_held" in "solved "*) printf '%s\n' "${base_held#solved }" >"$job/binary" ;; esac
}
base_never_started() {
    [ -s "$job/never-started" ] || return 1
    job_say "| == base: $name: its sandbox never started it; no result, nothing cached"
    job_done abort
    base_job_release
    return 0
}
base_job_release() { [ -z "$slot_kept" ] || { slot_kept=""; slot_release; }; }
base_finished() { case "$(cat "$1/result")" in abort | error) [ "$2" -ge "$jobs_stop" ] || jobs_stop=$2 ;; esac; }
base_printed() {
    job_print "$1"
    printed_name=$(basename "$(cat "$1/scenario")")
    # shellcheck disable=SC2046
    set -- "$1" $(cat "$1/result")
    if [ -e "$1/slot-waited" ]; then slot_no_room "$1"; fi
    if [ -s "$1/never-started" ]; then sandbox_fault "$1/never-started" "$printed_name"; fi
    case "$2" in
    cached)
        from_cache="$from_cache $printed_name"
        result=$3
        base_how="an entry of the base cache, which a run wrote"
        ;;
    solved | unsolved | cannot_judge)
        run_on_base="$run_on_base $printed_name"
        result=$2
        base_how="a run in this gate"
        ;;
    skipped)
        skipped_on_base="$skipped_on_base $printed_name"
        return 0
        ;;
    abort)
        phase_time base
        [ "$(cat "$1/runs" 2>/dev/null)" = "1, then 0" ] && exit 4
        host_fault "$printed_name" base "$(cat "$1/runs" 2>/dev/null)" \
            "$printed_name exited $(cat "$1/runs" 2>/dev/null) on the base, before any candidate code ran: a host or harness fault, not a verdict on the candidate"
        ;;
    *)
        phase_time base
        echo "| $printed_name: the gate could not run it on the base; the gate aborts"
        exit 4
        ;;
    esac
    printf '%s|%s\n' "$result" "$(cat "$1/scenario")" >>"$work/base-results"
    case "$result" in
    solved)
        solved_note "$(cat "$1/scenario")" "$(cat "$1/solved-key" 2>/dev/null)"
        if [ -s "$1/binary" ]; then
            printf '%s|%s|%s\n' "$(cat "$1/binary")" "$base_how" "$(cat "$1/scenario")" >>"$work/base-binaries"
        fi
        ;;
    unsolved)
        red_at=$(main_red_of "$(cat "$1/scenario")" "$(cat "$1/solved-key" 2>/dev/null)")
        if [ -n "$red_at" ]; then
            echo "| main red: $printed_name was solved on $(printf '%s' "$red_at" | cut -c1-12)," \
                "an ancestor of this base, by this very scenario, and is unsolved on the base" \
                "$(printf '%s' "$base_commit" | cut -c1-12): something that landed or was pushed since broke it"
            printf '%s\n' "$printed_name" >>"$work/list-red-scenarios"
        fi
        ;;
    esac
}
solved_note() {
    [ -n "$solved_dir" ] && [ -n "$2" ] || return 0
    solved_file=$solved_dir/$(basename "$1")
    solved_line="$base_commit $2"
    grep -qxF -- "$solved_line" "$solved_file" 2>/dev/null && return 0
    if ! { { tail -n 49 "$solved_file" 2>/dev/null || :; printf '%s\n' "$solved_line"; } >"$solved_file.$$" &&
        mv -f -- "$solved_file.$$" "$solved_file"; } 2>/dev/null; then
        rm -f -- "$solved_file.$$"
    fi
}
main_red_of() {
    [ -n "$solved_dir" ] && [ -n "$2" ] && [ -f "$solved_dir/$(basename "$1")" ] || return 0
    red_key=$2
    tac -- "$solved_dir/$(basename "$1")" | while read -r red_commit red_was; do
        [ "$red_was" = "$red_key" ] && [ "$red_commit" != "$base_commit" ] || continue
        if git --git-dir="$repo" merge-base --is-ancestor "$red_commit" "$base_commit" 2>/dev/null; then
            printf '%s\n' "$red_commit"
            break
        fi
    done
}
objective_key() { # <commit> <toolchain key> <objective>
    depends_on "$3" >"$work/deps.key.lines"
    gate_ensure_bin
    alone_flag=""
    ! runs_alone "$3" || alone_flag=--runs-alone
    "$SPAWN_GATE_BIN" cache-key --shell objective \
        --base "$1" --scenario-blob "$(blob "$3")" --gate-key "$gate_key" \
        --toolchain-key "$2" --scenarios-key "$scenarios_key" --binds-key "$binds_key" \
        ${alone_flag:+"$alone_flag"} --deps-file "$work/deps.key.lines"
}
not_a_regression() { grep -qE '^# rsi: (ratchet|task-only)' "$1"; }
declared() { sed -n "s/^# $1:[[:space:]]*//p" "$2" | tr -s ' \t' '\n\n' | grep . || true; }

: >"$work/needs"
if [ -z "$base_keys_only" ]; then
    for needy in ${scenario:+"$scenario"} "$scenarios"/*.sh; do
        [ -f "$needy" ] || continue
        if [ "$needy" != "$scenario" ]; then
            not_a_regression "$needy" && continue
            is_quarantined "$needy" && continue
            if [ -n "$base_only" ]; then
                case "$(basename "$needy")" in *[!0-9].sh | .sh) continue ;; esac
            fi
        fi
        for need in $(declared needs "$needy"); do
            case "$need" in
            *[!A-Za-z0-9_./:+@-]* | tool: | controller: | tool:*/* | controller:/* | *..*) need_form="" ;;
            tool:* | controller:* | /*) need_form=1 ;;
            *) need_form="" ;;
            esac
            if [ -z "$need_form" ]; then
                echo "gate: $needy: \`# needs: $need\` is not controller:<path>, tool:<name> or an absolute path" >&2
                exit 3
            fi
            printf '%s %s\n' "$(basename "$needy")" "$need" >>"$work/needs"
        done
    done
fi
if [ -s "$work/needs" ]; then
    mkdir "$work/preflight"
    preflight_rc=0
    # shellcheck disable=SC2016,SC2046
    sandbox "$work/preflight" sh -c '
        controller=$1; shift
        for need in "$@"; do
            case "$need" in
            tool:*) command -v "${need#tool:}" >/dev/null 2>&1 || echo "$need" ;;
            controller:*) [ -e "$controller/${need#controller:}" ] || echo "$need" ;;
            *) [ -e "$need" ] || echo "$need" ;;
            esac
        done' preflight "$controller" $(cut -d' ' -f2 "$work/needs" | LC_ALL=C sort -u) \
        >"$work/needs.missing" 2>"$work/needs.log" || preflight_rc=$?
    if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started" preflight; fi
    if [ "$preflight_rc" -ne 0 ]; then
        bar '| preflight: ' "$work/needs.log" | tail -n 5
        echo "gate: the preflight could not ask for the scenarios' prerequisites (exit $preflight_rc)" >&2
        exit 3
    fi
    awk 'FNR == NR { missing[$0] = 1; next } $2 in missing' "$work/needs.missing" "$work/needs" >"$work/needs.lacking"
    if [ -s "$work/needs.lacking" ]; then
        while read -r needy need; do
            case "$need" in
            controller:*) need_where=" ($controller/${need#controller:})" ;;
            *) need_where="" ;;
            esac
            echo "| preflight: $needy needs $need$need_where, which the sandbox does not show"
            echo "| ${needy%%.*}: cannot judge here: the sandbox does not show $need$need_where"
        done <"$work/needs.lacking"
        echo "| preflight: a prerequisite is missing on this host: no build and no scenario was started;" \
            "a fact about the host, not a verdict on the candidate"
        [ -z "$base_only" ] || exit 4
        read -r needy need <"$work/needs.lacking"
        cannot_judge "$needy" "none: a prerequisite is missing" "$need"
    fi
    echo "| preflight: nothing missing (prerequisites declared:" \
        "$(cut -d' ' -f2 "$work/needs" | LC_ALL=C sort -u | grep -c .), by scenarios:" \
        "$(cut -d' ' -f1 "$work/needs" | LC_ALL=C sort -u | grep -c .))"
fi

# Base phase discovery and execution.
: >"$work/base-results"
: >"$work/base-binaries"
: >"$work/base-keys"
from_cache="" run_on_base="" skipped_on_base=""
mkdir -p "$jobs_dir"
base_count=0 base_misses=0
for objective in "$scenarios"/*.sh ${scenario:+"$scenario"}; do
    [ -f "$objective" ] || continue
    if [ "$objective" != "$scenario" ]; then
        case "$(basename "$objective")" in *[!0-9].sh | .sh) continue ;; esac
        not_a_regression "$objective" && continue
        is_quarantined "$objective" && continue
    fi
    grep -qxF "$objective" "$work/base-results.seen" 2>/dev/null && continue
    printf '%s\n' "$objective" >>"$work/base-results.seen"
    objective_name=$(basename "$objective")
    toolchain
    key=$(objective_key "$base_commit" "$toolchain_key" "$objective")
    entry=$base_cache/$key
    [ -z "$base_keys_only" ] || printf 'key %s %s\n' "$objective_name" "$key" >>"$work/base-keys"
    base_count=$((base_count + 1))
    job=$jobs_dir/base.$base_count
    mkdir "$job"
    printf '%s\n' "$objective" >"$job/scenario"
    printf '%s\n' "$entry" >"$job/entry"
    if [ "$(dirname "$objective")" = "$scenarios" ]; then
        objective_key - "$toolchain_key" "$objective" >"$job/solved-key"
    fi
    if runs_alone "$objective"; then : >"$job/alone"; fi
    held=$(entry_read "$entry")
    result=${held%% *}
    if [ -z "$result" ] && { [ -e "$entry" ] || [ -L "$entry" ]; }; then
        echo "| == base: $objective_name: its cache entry cannot be read; judged again" >"$job/text.0"
    fi
    if [ -n "$result" ]; then
        touch -c -- "$entry" 2>/dev/null || :
        origin=$(entry_origin "$entry")
        echo "| == base: $objective_name: $result (cached${origin:+, $origin})" >"$job/text.0"
        printf 'text %s\n' "$job/text.0" >"$job/events"
        echo "cached $result" >"$job/result"
        case "$held" in "solved "*) printf '%s\n' "${held#solved }" >"$job/binary" ;; esac
    else
        base_misses=$((base_misses + 1))
    fi
done
if [ -n "$base_keys_only" ]; then
    times_said=1
    LC_ALL=C sort "$work/base-keys"
    exit 0
fi
if [ "$base_misses" -gt 0 ]; then
    section "base: build"
    base_build_rc=0
    target_cache_seed_tree baseline
    build "$work/baseline" || base_build_rc=$?
    if [ "$base_build_rc" -ne 0 ]; then
        if [ "$base_build_rc" -eq 127 ]; then
            echo "gate: trusted base build exited 127 (missing host toolchain in sandbox); failing as host fault" >&2
            exit 3
        fi
        no_room_enospc trusted "$work" "$work/build.log" || verdict rejected "base does not build"
        exit 0
    fi
    if ! snapshot_bin "$work/baseline"; then
        echo "gate: cannot copy the base's spawn for its scenarios" >&2
        exit 3
    fi
    binary_hash "$work/baseline" >"$work/base-binary"
    : >"$work/base-built"
    target_cache_harvest
    stage_close ok
fi

# Runnable cargo test listing & cache.
listing_cargo='test --quiet --workspace'
listing_libtest='--list --format terse'
tests_log=$work/tests.log
runnable_tests() {
    list_dir=$1 list_tree=$2 list_target=$3 list_names=$4
    for list_mode in all ignored; do
        # shellcheck disable=SC2086
        set -- $listing_libtest
        [ "$list_mode" = ignored ] && set -- "$@" --ignored
        # shellcheck disable=SC2086
        sandbox "$list_dir" env CARGO_TARGET_DIR="$list_target" ${gate_build_jobs:+"CARGO_BUILD_JOBS=$gate_build_jobs"} \
            cargo $listing_cargo --manifest-path "$list_tree/Cargo.toml" -- "$@" \
            >"$list_names.listed.$list_mode" 2>>"$tests_log" || return 1
        sed -n 's/: test$//p' "$list_names.listed.$list_mode" | sed -E 's/ \(line [0-9]+\)$//' |
            LC_ALL=C sort >"$list_names.$list_mode"
    done
    LC_ALL=C comm -23 "$list_names.all" "$list_names.ignored" >"$list_names"
    grep -c . "$list_names" || true
}
listing_probe() {
    sandbox "$work/base-target" sh -c '
        rustc -vV 2>&1; echo "rustc: $?"
        cargo -V 2>&1; echo "cargo: $?"
        env | grep -vE "^(SPAWN_TEST_DATABASE_URL|PWD|OLDPWD|SHLVL|_)=" | LC_ALL=C sort' \
        >"$work/listing-probe" 2>&1 || true
    if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started" toolchain; fi
}
listing_key() {
    listing_probe
    listing_tree=$(git --git-dir="$repo" rev-parse "$base_commit^{tree}")
    listing_lock=$(git --git-dir="$repo" rev-parse --verify --quiet "$base_commit:Cargo.lock" || echo none)
    gate_ensure_bin
    "$SPAWN_GATE_BIN" cache-key --shell listing \
        --base "$base_commit" --tree "$listing_tree" --lock "$listing_lock" \
        --cargo-args "$listing_cargo" --libtest-args "$listing_libtest" \
        --gate-key "$gate_key" --probe-file "$work/listing-probe"
}
listing_read() {
    listing_miss="none"; [ -e "$1" ] || return 1
    listing_miss="unreadable"; [ -r "$1" ] || return 1
    listing_miss="empty"; [ -s "$1" ] || return 1
    listing_miss="unreadable"
    listing_head=$(head -n 2 -- "$1" 2>/dev/null) || return 1
    listing_first=$(printf '%s\n' "$listing_head" | sed -n 1p)
    case "$listing_first" in
    "spawn gate tests listing v1 "*) ;;
    *) listing_miss="another version"; return 1 ;;
    esac
    [ "${listing_first#spawn gate tests listing v1 }" = "${1##*/}" ] || { listing_miss="another key"; return 1; }
    listing_miss="a count that is not its names'"
    listing_count=$(printf '%s\n' "$listing_head" | sed -n 's/^runnable \([0-9][0-9]*\)$/\1/p')
    [ -n "$listing_count" ] || return 1
    tail -n +3 -- "$1" >"$2" 2>/dev/null || { listing_miss="unreadable"; return 1; }
    [ "$(grep -c . "$2" || true)" = "$listing_count" ] || return 1
    [ "$(wc -l <"$2")" = "$listing_count" ] || return 1
}
base_listing_lookup() {
    mkdir -p "$work/base-target"
    listing_entry=$base_cache/$(listing_key)
    if listing_read "$listing_entry" "$work/tests.base-names"; then
        base_tests=$listing_count
        touch -c -- "$listing_entry" 2>/dev/null || :
        echo "| tests: the base's listing from the cache ($base_tests)"
        return 0
    fi
    echo "| tests: the base's listing is not in the cache ($listing_miss): listed now"
    return 1
}
base_listing_make() {
    : >"$tests_log"
    target_cache_seed_base_target
    runnable_tests "$work/base-target" "$work/baseline" "$work/base-target" \
        "$work/tests.base-names" >"$work/tests.base-count" || return 1
    base_tests=$(cat "$work/tests.base-count")
    case $base_tests in '' | *[!0-9]*) return 1 ;; esac
    [ -f "$work/tests.base-names" ] || return 1
    if [ ! -s "$work/sandbox-never-started" ] &&
        { printf 'spawn gate tests listing v1 %s\nrunnable %s\n' "${listing_entry##*/}" "$base_tests" &&
            cat "$work/tests.base-names"; } >"$listing_entry.$$" 2>/dev/null &&
        mv -f -- "$listing_entry.$$" "$listing_entry" 2>/dev/null; then
        echo "| tests: the base's listing, now in the cache ($base_tests)"
    else
        rm -f -- "$listing_entry.$$" 2>/dev/null || :
        echo "| tests: the base's listing was not cached"
    fi
}
listing_job=""
base_listing_start() {
    listing_job=$jobs_dir/tests-listing
    mkdir -p "$listing_job"
    echo "| tests: the base's listing started, beside the base runs"
    (
        trap - EXIT HUP INT TERM
        tests_log=$listing_job/tests.log
        if base_listing_make; then
            printf 'ok %s\n' "$base_tests" >"$listing_job/result.tmp"
        else
            echo failed >"$listing_job/result.tmp"
        fi
        mv -f "$listing_job/result.tmp" "$listing_job/result"
    ) >"$listing_job/out" 2>&1 &
    printf '%s\n' "$!" >"$listing_job/job.pid"
}
base_listing_wait() {
    wait "$(cat "$listing_job/job.pid")" 2>/dev/null || :
    [ ! -s "$listing_job/out" ] || cat "$listing_job/out"
    lw_result=$(cat "$listing_job/result" 2>/dev/null || echo failed)
    case $lw_result in "ok "*) base_tests=${lw_result#ok }; return 0 ;; esac
    return 1
}

phase_start base
if [ -n "$base_only" ] && [ -f "$work/baseline/Cargo.toml" ] && ! base_listing_lookup; then
    base_listing_start
fi
run_jobs base "$base_count" base_job base_finished base_printed
phase_time base
if [ -n "$from_cache$run_on_base" ]; then
    echo "| base results from the cache:${from_cache:- none}; run on the base:${run_on_base:- none}"
fi
base_result() {
    awk -F'|' -v want="$1" '$2 == want { print $1; found = 1; exit } END { if (!found) print "none" }' \
        "$work/base-results"
}

if [ -n "$base_only" ]; then
    if [ -f "$work/baseline/Cargo.toml" ]; then
        section "base only: the base's test listing"
        if [ -n "$listing_job" ] && ! base_listing_wait; then
            echo "| base only: the base's tests do not build: no listing cached ($(tail -n 1 "$listing_job/tests.log" 2>/dev/null))"
        fi
        stage_close ok
    fi
    echo "| base only: $(grep -c . "$work/base-results" || true) results for the base $base_commit" \
        "are in the base cache $base_cache"
    [ -z "$skipped_on_base" ] || echo "| base only: skipped, another gate was judging them:$skipped_on_base"
    exit 0
fi

if [ -n "$scenario" ] && [ "$(base_result "$scenario")" = solved ]; then
    verdict rejected "scenario already passes on the base"
    exit 0
fi

base_ready() {
    if command -v flock >/dev/null 2>&1 && { command exec 7>>"$work/base-build.lock"; } 2>/dev/null; then
        flock 7
    fi
    if [ ! -e "$work/base-built" ]; then
        target_cache_seed_tree baseline
        if build "$work/baseline" >"$work/base-build.out" 2>&1 &&
            snapshot_bin "$work/baseline" >>"$work/base-build.out" 2>&1; then
            : >"$work/base-built"
            target_cache_harvest
        else
            bar '| ' "$work/base-build.out" | tail -n 20 >>"$job/text.$job_part"
        fi
    fi
    exec 7>&-
    [ -e "$work/base-built" ]
}

# Pre-check a source's known-red check on base before judging candidate.
base_check_passed=""
if [ -n "${SPAWN_GATE_BASE_CHECK-}" ]; then
    base_check_name=$SPAWN_GATE_BASE_CHECK
    case "$base_check_name" in
    check-*.sh) base_check_file=$scenarios/$base_check_name ;;
    *) base_check_file="" ;;
    esac
    case "$base_check_name" in */*) base_check_file="" ;; esac
    if [ -z "$base_check_file" ] || [ ! -f "$base_check_file" ]; then
        echo "| base check: $base_check_name is no check of this gate's: not run"
    else
        section "base: $base_check_name (main was red on it)"
        job=$jobs_dir/base-check
        mkdir -p "$job"
        job_part=0
        : >"$job/text.0"
        if ! base_ready; then
            cat "$job/text.0"
            echo "| base check: the base cannot be built to run $base_check_name: neither red nor green"
        else
            base_check_first=0
            job_run "$job" 1 "$work/baseline" "$base_check_file" || base_check_first=$?
            bar '| ' "$job/log.1" | tail -n 20
            if [ -s "$job/never-started" ]; then sandbox_fault "$job/never-started" "$base_check_name"; fi
            if [ -e "$job/slot-waited" ]; then
                echo "| base check: no scenario slot for $base_check_name: neither red nor green"
            elif [ "$base_check_first" -eq 0 ]; then
                echo "| base check: $base_check_name passes on the base: main is green on it again"
                base_check_passed=$base_check_name
                if [ -n "${SPAWN_GATE_VERDICT-}" ]; then
                    printf '{"base_check":"%s","base":"%s","candidate":"%s"}\n' \
                        "$base_check_passed" "$base_commit" "$candidate_commit" >"$SPAWN_GATE_VERDICT"
                fi
            else
                base_check_again=0
                job_run "$job" 2 "$work/baseline" "$base_check_file" || base_check_again=$?
                bar '| ' "$job/log.2" | tail -n 20
                if [ -s "$job/never-started" ]; then sandbox_fault "$job/never-started" "$base_check_name"; fi
                if [ ! -e "$job/slot-waited" ] && [ "$base_check_first" -eq 1 ] && [ "$base_check_again" -eq 1 ]; then
                    base_check_shared_rc=0
                    shared_failed "$job/out.1" "$job/out.2" "$job/main-red" || base_check_shared_rc=$?
                    if [ "$base_check_shared_rc" -eq 0 ]; then
                        if [ "${SPAWN_GATE_RED_UNSOLVED-}" = "1" ]; then
                            echo "| base check: $base_check_name fails twice alike on the base, but SPAWN_GATE_RED_UNSOLVED=1" \
                                "is set with SPAWN_GATE_BASE_CHECK: the base red is the diff baseline, not a stop;" \
                                "the candidate is judged under red-unsolved semantics"
                        else
                            main_red "$base_check_name" "$base_check_first, then $base_check_again on the base, before the candidate" "$job/main-red"
                        fi
                    elif [ "$base_check_shared_rc" -eq 1 ]; then
                        echo "| base check: $base_check_name exited $base_check_first, then $base_check_again on the base with disjoint failures: neither red nor green"
                    else
                        echo "gate: classify-failures shared failed for the base check $base_check_name (rc=$base_check_shared_rc); failing closed" >&2
                        exit 3
                    fi
                else
                    echo "| base check: $base_check_name exited $base_check_first, then $base_check_again on the base: neither red nor green"
                fi
            fi
        fi
        stage_close ok
        sandbox_note=""
    fi
fi

# Candidate build, test-count/name check, and scenario execution.
candidate_started=1
target_cache_seed_tree candidate
section "candidate: build"
if ! build "$work/candidate"; then
    no_room_enospc candidate "$work" "$work/build.log" || verdict rejected "candidate does not build"
    exit 0
fi
if ! snapshot_bin "$work/candidate"; then
    echo "gate: cannot copy the candidate's spawn for its scenarios" >&2
    exit 3
fi
candidate_binary=$(binary_hash "$work/candidate")

tests_judge() {
    raw_dropped=$(LC_ALL=C comm -23 "$work/tests.base-names" "$work/tests.candidate-names")
    retired_dropped=0
    dropped=$raw_dropped
    if [ -n "$raw_dropped" ] && [ -f "$scenarios/retired-tests" ]; then
        grep -v '^#' "$scenarios/retired-tests" | grep . | LC_ALL=C sort -u >"$work/tests.retired"
        retired_dropped=$(printf '%s\n' "$raw_dropped" | LC_ALL=C comm -12 - "$work/tests.retired" | grep -c . || true)
        dropped=$(printf '%s\n' "$raw_dropped" | LC_ALL=C comm -23 - "$work/tests.retired")
    fi
    effective_base_tests=$((base_tests - retired_dropped))
    if [ "$candidate_tests" -lt "$effective_base_tests" ]; then
        if [ "$retired_dropped" -gt 0 ]; then
            verdict rejected "candidate runs fewer tests ($effective_base_tests -> $candidate_tests; base $base_tests minus $retired_dropped retired)"
        else
            verdict rejected "candidate runs fewer tests ($base_tests -> $candidate_tests)"
        fi
        exit 0
    fi
    if [ -n "$dropped" ]; then
        echo "| base tests the candidate does not run by name: $(printf '%s\n' "$dropped" | head -n 20 | tr '\n' ' ')"
        near_miss=""
        if [ -s "$work/tests.retired" ]; then
            near_miss=$(printf '%s\n' "$dropped" | awk -F'::' '
                FNR == NR { if (index($0, "::") == 0) bare[$0] = 1; next }
                NF > 1 && ($NF in bare) { print $NF " names " $0 " only by its last component" }
            ' "$work/tests.retired" - | head -n 3)
        fi
        if [ -n "$near_miss" ]; then
            printf '%s\n' "$near_miss" | sed 's/^/| retired-tests: /; s/$/: write the whole name, as cargo lists it/'
        fi
        dropped_n=$(printf '%s\n' "$dropped" | grep -c .)
        dropped_head=$(printf '%s\n' "$dropped" | head -n 3 | tr '\n' ' ' | sed 's/ $//')
        near_hint="${near_miss:+; retired-tests names it by its last component only: write the whole name, as cargo lists it}"
        verdict rejected "candidate drops or renames base tests ($dropped_n: $dropped_head)$near_hint"
        exit 0
    fi
}

if [ -f "$work/baseline/Cargo.toml" ] && [ -f "$work/candidate/Cargo.toml" ] &&
    [ "$base_commit" != "$candidate_commit" ]; then
    section "tests: what cargo runs, base and candidate"
    listing_started=$(date +%s)
    tests_pending=""
    if ! base_listing_lookup; then
        tests_pending=1
        echo "| tests: the base's listing runs beside the candidate's runs, in a host scenario slot; the verdict waits for it"
    fi
    : >"$tests_log"
    if ! candidate_tests=$(runnable_tests "$work/candidate" "$work/candidate" "$work/candidate/target" \
        "$work/tests.candidate-names"); then
        bar '| tests: ' "$tests_log" | tail -n 30
        no_room_enospc candidate "$work" "$tests_log" || verdict rejected "candidate tests do not build"
        exit 0
    fi
    if [ -n "$tests_pending" ]; then
        echo "| tests: $candidate_tests on the candidate (listed in $(($(date +%s) - listing_started)) s); the base's count follows its listing"
    else
        echo "| tests cargo runs: $base_tests on the base, $candidate_tests on the candidate" \
            "(listed in $(($(date +%s) - listing_started)) s)"
        tests_judge
    fi
fi

candidate_job() {
    if [ -e "$1/listing" ]; then listing_run "$1"; return 0; fi
    job=$1 job_part=0
    run_name=$(cat "$job/section") job_scenario=$(cat "$job/scenario")
    job_name=$(basename "$job_scenario")
    job_say "| == $run_name"
    job_step 1 "$work/candidate" "$job_scenario" || return 0
    run_status=$step_rc
    if [ -e "$job/task" ] && [ "$run_status" -eq 0 ]; then
        task_runs=0
        for part in 2 3; do
            job_stage "$step_ms" "exit 0" "$run_name"
            job_say "| == $run_name (run $part of 3: the task's scenario passes 3 of 3 before it lands)"
            job_step "$part" "$work/candidate" "$job_scenario" || return 0
            again=$step_rc
            task_runs="$task_runs, then $again"
            if [ "$again" -ne 0 ]; then
                run_status=$again
                printf '%s\n' "$task_runs on the candidate" >"$job/runs"
                : >"$job/unsteady"
                break
            fi
        done
    fi
    if [ "$run_status" -eq 0 ] && [ -s "$job/seed-entry" ] && [ ! -s "$job/never-started" ]; then seed; fi
    is_check=""
    case "$job_name" in check-*) is_check=1 ;; esac
    if [ -n "$is_check" ] && [ "$run_status" -ne 0 ]; then
        job_stage "$step_ms" "exit $run_status" "$run_name"
        job_say "| == $run_name (again: a failing check runs twice)"
        job_step 2 "$work/candidate" "$job_scenario" || return 0
        again=$step_rc
        if [ "$again" -eq 0 ]; then
            job_say "| $job_name failed once ($run_status) and passed again on the candidate: a flake, not a regression"
            printf '%s\n' "$job_name" >"$job/flake"
            run_status=0
        else
            again_ms=$step_ms
            job_stage "$again_ms" "exit $again" "$run_name (again)"
            run_at=$(stage_now)
            base_name="base: $job_name (it failed twice on the candidate)" apart=""
            if [ "$run_status" -eq 1 ] && [ "$again" -eq 1 ] &&
                grep -q '^FAILED ' "$job/out.1" 2>/dev/null && grep -q '^FAILED ' "$job/out.2" 2>/dev/null &&
                ! grep -q '^CRASHED ' "$job/out.1" 2>/dev/null && ! grep -q '^CRASHED ' "$job/out.2" 2>/dev/null; then
                apart_shared_rc=0
                shared_failed "$job/out.1" "$job/out.2" "$job/shared" || apart_shared_rc=$?
                if [ "$apart_shared_rc" -eq 1 ]; then apart=1
                elif [ "$apart_shared_rc" -ge 2 ]; then
                    echo "gate: classify-failures shared failed for $job_name candidate runs (rc=$apart_shared_rc); failing closed" >&2
                    exit 3
                fi
            fi
            if [ -n "$apart" ]; then
                names1=$(classify_must names "$job/out.1" "$job/out.1")
                names2=$(classify_must names "$job/out.2" "$job/out.2")
                job_say "| $job_name failed twice on the candidate (1, then 1) but no test failed in both runs \
($names1; then $names2): each failing test passed in the other run, a flake, not a regression"
                printf '%s\n' "$job_name" >"$job/flake"
                run_status=0
            else
                check_alone=""
                [ "$gate_jobs" -gt 1 ] && ! runs_alone "$job_scenario" && check_alone=1
                job_say "| == $base_name"
                if ! base_ready; then
                    job_say "| the base cannot be built to run it: no verdict on the candidate"
                    printf '%s\n' "$run_status, then $again on the candidate; the base does not build" >"$job/runs"
                    run_status=abort
                else
                    job_step 3 "$work/baseline" "$job_scenario" || return 0
                    on_base=$step_rc base_ms=$step_ms
                    job_stage "$base_ms" "exit $on_base" "$base_name"
                    if [ "$on_base" -eq 0 ] && [ -n "$check_alone" ]; then
                        on_candidate="$run_status, then $again"
                        base_runs=$on_base base_ms_list=$base_ms base_ms_max=$base_ms
                        wait_alone
                        solo_base_how="beside the gate's other runs"
                        solo_run "$job" "$job_name" || return 0
                    elif [ "$on_base" -eq 0 ]; then
                        job_say "| $job_name passes on the base and failed twice on the candidate: a regression"
                        run_status=$again
                    else
                        job_say "| == $base_name (again: is main red on it?)"
                        job_step 4 "$work/baseline" "$job_scenario" || return 0
                        on_base2=$step_rc
                        job_stage "$step_ms" "exit $on_base2" "$base_name (again)"
                        printf '%s\n' "$run_status, then $again on the candidate; $on_base, then $on_base2 on the base" >"$job/runs"
                        base_red_shared_rc=0 base_red_preconditions=0
                        if [ "$on_base" -eq 1 ] && [ "$on_base2" -eq 1 ]; then
                            base_red_preconditions=1
                            shared_failed "$job/out.3" "$job/out.4" "$job/main-red" || base_red_shared_rc=$?
                        fi
                        if [ "$base_red_preconditions" -eq 1 ] && [ "$base_red_shared_rc" -eq 0 ]; then
                            job_say "| $job_name fails on the base twice with the same failing tests: main is red on it, no verdict on the candidate"
                            run_status=main_red
                            if [ "${SPAWN_GATE_RED_UNSOLVED-}" = 1 ]; then
                                red_crashed=$(classify_must crashed "$job_name candidate runs" "$job/out.1" "$job/out.2")
                                if [ -n "$red_crashed" ]; then
                                    rc_flat=$(printf '%s' "$red_crashed" | tr '\n' ' ' | sed 's/ $//')
                                    job_say "| $job_name: a candidate test binary crashed ($rc_flat): \
CRASHED names no failed test and main's red baseline tracks FAILED tests only under SPAWN_GATE_RED_UNSOLVED: a regression"
                                    run_status=$again
                                fi
                                red_new=$(classify_must new "$job_name" "$job/main-red" "$job/out.1" "$job/out.2")
                                if [ -n "$red_new" ]; then
                                    rn_flat=$(printf '%s' "$red_new" | tr '\n' ' ' | sed 's/ $//')
                                    job_say "| $job_name: the candidate fails what main's red runs do not ($rn_flat): a regression"
                                    run_status=$again
                                fi
                            fi
                        elif [ "$base_red_preconditions" -eq 1 ] && [ "$base_red_shared_rc" -ge 2 ]; then
                            echo "gate: classify-failures shared failed for the base re-runs of $job_name (rc=$base_red_shared_rc); failing closed" >&2
                            exit 3
                        else
                            rm -f "$job/main-red"
                            job_say "| $job_name fails on the base too ($on_base, then $on_base2): a host or harness fault, no verdict on the candidate"
                            run_status=abort
                        fi
                    fi
                    run_name=$base_name
                fi
            fi
        fi
    fi
    if [ -z "$is_check" ] && [ ! -e "$job/task" ] && [ "$run_status" -ne 0 ] && [ "$run_status" -ne 6 ] &&
        [ "$(base_result "$job_scenario")" = solved ]; then
        job_stage "$step_ms" "exit $run_status" "$run_name"
        job_say "| == $run_name (again: a failing regression runs twice)"
        job_step 2 "$work/candidate" "$job_scenario" || return 0
        again=$step_rc again_ms=$step_ms
        job_stage "$again_ms" "exit $again" "$run_name (again)"
        on_candidate="$run_status, then $again" failed=1 third=0 votes=0
        [ "$again" -eq 0 ] || failed=2
        [ "$run_status" -ne 1 ] || votes=$((votes + 1))
        [ "$again" -ne 1 ] || votes=$((votes + 1))
        base_name="base: $job_name (it failed on the candidate: does the base pass it now?)"
        wait_alone
        job_say "| == $base_name"
        run_at=$(stage_now) late_pg=""
        if ! base_ready; then
            printf '%s\n' "$on_candidate on the candidate; the base does not build" >"$job/runs"
            echo "the base cannot be built to run it" >"$job/infrastructure"
            run_status=abort
        elif [ -n "$gate_pg" ] && ! { gate_pg_pid=""; gate_pg_start "$job/pg.base" 1; }; then
            gate_pg_stop
            printf '%s\n' "$on_candidate on the candidate; no run on the base" >"$job/runs"
            echo "the test server of its own for the base's run did not start" >"$job/infrastructure"
            run_status=abort
        else
            if [ -n "$gate_pg" ]; then
                late_pg=1 sandbox_db_socket=$gate_pg_socket
                job_say "| test database: a server of their own for the base's runs of $job_name, which no candidate run used, up in $gate_pg_ms ms"
            fi
            base_step_ok=1
            job_step 3 "$work/baseline" "$job_scenario" || base_step_ok=""
            if [ -z "$base_step_ok" ]; then
                if [ -n "$late_pg" ]; then gate_pg_stop; sandbox_db_socket=""; fi
                return 0
            fi
            on_base=$step_rc base_ms=$step_ms
            job_stage "$base_ms" "exit $on_base" "$base_name"
            base_runs=$on_base base_ms_list=$base_ms base_ms_max=$base_ms
            if [ "$on_base" -eq 0 ]; then
                job_say "| == $base_name (again)"
                job_step 4 "$work/baseline" "$job_scenario" || base_step_ok=""
                if [ -z "$base_step_ok" ]; then
                    if [ -n "$late_pg" ]; then gate_pg_stop; sandbox_db_socket=""; fi
                    return 0
                fi
                on_base=$step_rc base_ms=$step_ms
                job_stage "$base_ms" "exit $on_base" "$base_name (again)"
                base_runs="0, then $on_base" base_ms_list="$base_ms_list,$base_ms"
                [ "$base_ms" -le "$base_ms_max" ] || base_ms_max=$base_ms
            fi
            if [ -n "$late_pg" ]; then gate_pg_stop; sandbox_db_socket=""; fi
            if [ "$on_base" -eq 0 ] && [ "$failed" -eq 1 ]; then
                job_say "| == $run_name (a third run: it failed once and passed once)"
                job_step 5 "$work/candidate" "$job_scenario" || return 0
                third=$step_rc
                job_stage "$step_ms" "exit $third" "$run_name (a third run)"
                on_candidate="$on_candidate, then $third"
                [ "$third" -eq 0 ] || failed=2
                [ "$third" -ne 1 ] || votes=$((votes + 1))
            fi
            printf '%s\n' "$on_candidate on the candidate; $base_runs on the base, run now" >"$job/runs"
            case "$on_base" in
            0)
                if [ "$votes" -ge 2 ] && [ "$gate_jobs" -gt 1 ] && ! runs_alone "$job_scenario"; then
                    solo_run "$job" "$job_name" || return 0
                elif [ "$votes" -ge 2 ] || { [ "$votes" -eq 1 ] && [ "$again" -ne 0 ]; }; then
                    job_say "| $job_name fails on the candidate ($on_candidate) and passes on the base, run now ($base_runs): candidate failure"
                    [ "$again" -eq 0 ] || run_status=$again
                    [ "${third:-0}" -eq 0 ] || run_status=$third
                elif [ "$votes" -eq 1 ] && [ "$failed" -lt 2 ]; then run_status=unstable
                else run_status=harness
                fi
                ;;
            1)
                run_status=defect
                if [ -z "$gate_pg" ] && [ -n "$db_socket" ]; then
                    printf '%s\n' "it fails on the base too, run now, but on the test server the candidate's runs used \
(a shared one: the gate has no server of its own, SPAWN_GATE_PG_BIN or SPAWN_GATE_PG_IMAGE), \
where the base's failure may be the candidate's doing" >"$job/infrastructure"
                    run_status=abort
                fi
                ;;
            *) echo "its run on the base exited $on_base, neither 0 nor 1" >"$job/infrastructure"; run_status=abort ;;
            esac
        fi
        run_name=$base_name
    fi
    if [ -n "${again_ms-}" ]; then echo 0 >"$job/ms"; else echo "$(($(stage_now) - run_at))" >"$job/ms"; fi
    echo "$run_name" >"$job/last"
    job_done "$run_status"
}

decisive() {
    d_res=$(cat "$1/result")
    [ "$d_res" != 0 ] && [ "$d_res" != 6 ] || return 1
    if [ "$d_res" = main_red ] && [ "${SPAWN_GATE_RED_UNSOLVED-}" = 1 ]; then return 1; fi
    if [ "$d_res" = defect ] && [ -n "$owner_candidate" ]; then return 1; fi
    [ -e "$1/task" ] || [ "$d_res" = error ] || [ "$(base_result "$(cat "$1/scenario")")" != unsolved ]
}
candidate_finished() {
    if decisive "$1"; then [ "$2" -ge "$jobs_stop" ] || jobs_stop=$2; fi
}
printed_cannot_judge() { # <job> <scenario> <runs> <detail-log> <cause-line> <reason>
    known_failure_note "$2"
    run_stage "cannot_judge|$(cat "$1/last")" "$printed_ms"
    phase_time candidate
    [ -z "$4" ] || echo "| $4"
    echo "| $(basename "$2" .sh): cannot judge: $5"
    cannot_judge "$(basename "$2")" "$3" "" "$6"
}
candidate_printed() {
    job_print "$1"
    if [ -e "$1/listing" ]; then
        listing_printed "$1"
        return 0
    fi
    [ ! -s "$1/flake" ] || printf '%s\n' "$(cat "$1/flake")" >>"$work/list-flakes"
    if [ -e "$1/reused" ]; then
        printf '%s\n' "$(basename "$(cat "$1/scenario")")" >>"$work/list-reused"
        stage_emit gate reused 0 "$(cat "$1/section")"
        return 0
    fi
    printed_name=$(cat "$1/section")
    printed_ms=$(cat "$1/ms" 2>/dev/null || echo 0)
    printed_status=$(cat "$1/result")
    printed_scenario=$(cat "$1/scenario")
    printed_base=$(basename "$printed_scenario")
    if [ -e "$1/slot-waited" ]; then slot_no_room "$1"; fi
    if [ -s "$1/never-started" ]; then sandbox_fault "$1/never-started" "$printed_base"; fi
    case "$printed_status" in
    error)
        phase_time candidate
        echo "gate: the gate could not run $printed_base on the candidate" >&2
        exit 3
        ;;
    6)
        if [ -e "$1/task" ]; then
            phase_time candidate
            run_stage "cannot_judge|$printed_name" "$printed_ms"
            cannot_judge "$printed_base" "$printed_status"
        fi
        echo "| $printed_base cannot be judged here: not a regression"
        run_stage "skipped|$printed_name" "$printed_ms"
        return 0
        ;;
    main_red)
        if [ "${SPAWN_GATE_RED_UNSOLVED-}" = 1 ]; then
            echo "| $printed_base fails on the base twice with the same failing tests:" \
                "main is red on it, so it is unsolved on the base (SPAWN_GATE_RED_UNSOLVED): not a regression"
            run_stage "skipped|$printed_name" "$printed_ms"
            return 0
        fi
        run_stage "host_fault|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        echo "| $printed_base fails on the base twice with the same failing tests: main is red on it, no verdict"
        main_red "$printed_base" "$(cat "$1/runs" 2>/dev/null)" "$1/main-red"
        ;;
    defect)
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        printf '%s\n' "$printed_base" >>"$work/list-validator-defects"
        known_failure_note "$printed_scenario"
        if [ -n "$owner_candidate" ]; then
            echo "| $printed_base fails on the candidate and on the base, run now ($printed_runs):" \
                "validator defect (fails on the base too, under the same conditions), not a rejection;" \
                "the owner's candidate is judged on the rest, and the verdict names it"
            run_stage "validator_defect|$printed_name" "$printed_ms"
            return 0
        fi
        run_stage "host_fault|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        echo "| $printed_base fails on the candidate and on the base, run now ($printed_runs):" \
            "validator defect (fails on the base too, under the same conditions), not a rejection;" \
            "no verdict on a task's candidate from a base run that came after its code ran"
        host_fault "$printed_base" "candidate and base" "$printed_runs" \
            "validator defect: $printed_base fails on the base too, run now under the same conditions ($printed_runs): not a verdict on the candidate, and never a rejection" \
            validator_defect
        ;;
    unstable)
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        printed_cannot_judge "$1" "$printed_scenario" "$printed_runs" \
            "$printed_base failed one of three runs on the candidate and the base passes it ($printed_runs): \
unstable on the candidate, neither a pass nor a candidate failure: infrastructure (cannot judge), no verdict" \
            "unstable on the candidate ($printed_runs)" \
            "unstable on the candidate: it failed one of three runs there and the base passes it ($printed_runs)"
        ;;
    load_sensitive)
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        cat "$1/load-sensitive" >>"$work/list-load-sensitive.jsonl"
        ls_reason=$(cat "$1/reason")
        printed_cannot_judge "$1" "$printed_scenario" "$printed_runs" "" "$ls_reason" "$ls_reason"
        ;;
    harness)
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        if [ -e "$1/solo" ]; then
            printed_cannot_judge "$1" "$printed_scenario" "$printed_runs" \
                "$printed_base failed twice on the candidate at load, and its run alone there exited with the harness's own exit (2 or more), \
and the base passes it ($printed_runs): harness on the candidate (solo), neither a pass nor a candidate failure: infrastructure (cannot judge), no verdict" \
                "harness on the candidate (solo) ($printed_runs)" \
                "harness on the candidate (solo): it failed twice at load, its run alone exited with the harness's own exit, and the base passes it ($printed_runs)"
        fi
        printed_cannot_judge "$1" "$printed_scenario" "$printed_runs" \
            "$printed_base failed on the candidate with the harness's own exit (2 or more) and fewer than two failed checks (exit 1), \
and the base passes it ($printed_runs): harness on the candidate, neither a pass nor a candidate failure: infrastructure (cannot judge), no verdict" \
            "harness on the candidate ($printed_runs)" \
            "harness on the candidate: its failures there are the harness's own exits, fewer than two failed checks, and the base passes it ($printed_runs)"
        ;;
    abort)
        run_stage "host_fault|$(cat "$1/last")" "$printed_ms"
        phase_time candidate
        printed_runs=$(cat "$1/runs" 2>/dev/null)
        if [ -s "$1/infrastructure" ]; then
            infra=$(cat "$1/infrastructure")
            echo "| $printed_base failed on the candidate and $infra ($printed_runs): infrastructure (cannot judge), no verdict"
            host_fault "$printed_base" "candidate and base" "$printed_runs" \
                "$printed_base failed on the candidate and $infra ($printed_runs): a host or harness fault, not a verdict on the candidate"
        fi
        echo "| $printed_base fails on the candidate and on the base: a host or harness fault, no verdict"
        host_fault "$printed_base" "candidate and base" "$printed_runs" \
            "$printed_base failed twice on the candidate and on the base: a host or harness fault, not a verdict on the candidate"
        ;;
    esac
    if [ -e "$1/task" ]; then
        metrics=$(grep -E '^METRIC [A-Za-z0-9_]+( [a-z]+=[0-9.]+)*$' "$1/out.1" 2>/dev/null || true)
        case "$(printf '%s' "$metrics" | grep -c . || true)" in
        0) ;;
        1) metric=$metrics ;;
        *) echo "| two or more METRIC lines on the scenario's stdout: no metric" ;;
        esac
        if [ "$printed_status" -ne 0 ]; then
            run_stage "rejected|$printed_name" "$printed_ms"
            phase_time candidate
            if [ -e "$1/unsteady" ]; then
                printed_runs=$(cat "$1/runs" 2>/dev/null)
                echo "| $printed_base passed, then failed on the candidate ($printed_runs): the task's scenario passes 3 of 3 before it lands"
                verdict rejected "scenario is unstable on the candidate ($printed_runs): it must pass 3 of 3 runs before it lands"
            fi
            verdict rejected "scenario fails on the candidate"
        fi
    elif [ "$printed_status" -ne 0 ]; then
        if [ "$(base_result "$printed_scenario")" = unsolved ]; then
            if grep -qxF -- "$printed_base" "$work/list-red-scenarios"; then
                echo "| $printed_base fails on the base too: main is red on it (above), not a verdict on the candidate"
            else
                echo "| $printed_base fails on the base too: an unsolved objective, not a regression"
            fi
            run_stage "unsolved|$printed_name" "$printed_ms"
            return 0
        fi
        run_stage "rejected|$printed_name" "$printed_ms"
        phase_time candidate
        known_failure_note "$printed_scenario"
        rejected_why="regression: $printed_base fails on the candidate"
        [ ! -s "$1/slower" ] || rejected_why="$rejected_why: $(cat "$1/slower")"
        verdict rejected "$rejected_why"
    fi
    [ ! -e "$1/first" ] || [ -z "$known_failure_file" ] || rm -f -- "$known_failure_file" 2>/dev/null || :
    [ -e "$1/task" ] || printf '%s\n' "$printed_base" >>"$work/list-passed"
    for out_file in "$1"/out.[0-9]*; do
        [ -f "$out_file" ] || continue
        awk '/^VERIFIED_TESTS / { for (i = 2; i <= NF; i++) if ($i ~ /^[A-Za-z0-9_:-]+$/) print $i }' "$out_file" >>"$work/list-verified-tests"
    done
    run_stage "ok|$printed_name" "$printed_ms"
}

seeding="" seed_toolchain_key=""
if [ -z "$base_only" ]; then
    if [ -n "$gate_pg" ] || { [ -z "$db_socket" ] && [ -z "$sandbox_db_url" ]; }; then seeding=1
    else echo "| base cache: no seeds from this gate's candidate runs: they share the test server, not a fresh one"
    fi
fi
candidate_count=0
add_candidate_job() { # <scenario> <section> [regression]
    candidate_count=$((candidate_count + 1))
    job=$jobs_dir/candidate.$candidate_count
    mkdir "$job"
    printf '%s\n' "$1" >"$job/scenario"
    printf '%s\n' "$2" >"$job/section"
    if runs_alone "$1"; then : >"$job/alone"; fi
    if [ "${3-}" = regression ]; then
        reuse_plan "$1"
        if [ -n "$reuse_why" ]; then
            printf '%s\n' "$reuse_why" >"$job/reused"
            echo "| == $2: not run, the base's result (solved) is reused: $reuse_why" >"$job/text.0"
            printf 'text %s\n' "$job/text.0" >"$job/events"
            echo 0 >"$job/result"
            reused_names="$reused_names $(basename "$1")"
            return 0
        fi
        [ -z "$reuse_not" ] || echo "| $(basename "$1") declares what it reads and is run all the same: $reuse_not"
    fi
    seed_plan "$1"
}
add_listing_job() {
    candidate_count=$((candidate_count + 1))
    job=$jobs_dir/candidate.$candidate_count
    mkdir "$job"
    echo base-test-listing >"$job/scenario"
    echo "tests: the base's listing, beside the candidate's runs" >"$job/section"
    : >"$job/listing"
    : >"$job/head"
}
listing_run() {
    job=$1 job_part=0
    job_say "| == $(cat "$job/section")"
    run_at=$(stage_now) tests_log=$job/tests.log
    slot_claim "$job" || return 0
    listing_status=0
    base_listing_make >>"$job/text.$job_part" 2>&1 || listing_status=1
    rm_tree "$work/base-target"
    slot_release
    echo "$(($(stage_now) - run_at))" >"$job/ms" 2>/dev/null || :
    job_done "$listing_status"
}
listing_printed() {
    [ ! -e "$1/slot-waited" ] || slot_no_room "$1"
    if [ -s "$work/sandbox-never-started" ]; then sandbox_fault "$work/sandbox-never-started"; fi
    if [ "$(cat "$1/result")" != 0 ]; then
        bar '| tests: ' "$1/tests.log" 2>/dev/null | tail -n 30
        phase_time candidate
        no_room_enospc trusted "$work" "$1/tests.log" || verdict rejected "base tests do not build"
        exit 0
    fi
    base_tests=$(cat "$work/tests.base-count")
    run_stage "ok|$(cat "$1/section")" "$(cat "$1/ms" 2>/dev/null || echo 0)"
    echo "| tests cargo runs: $base_tests on the base, $candidate_tests on the candidate"
    tests_judge
}
same_in_commits() {
    [ "$(git --git-dir="$repo" rev-parse --verify --quiet "$base_commit:$1" 2>/dev/null || echo none)" = \
        "$(git --git-dir="$repo" rev-parse --verify --quiet "$candidate_commit:$1" 2>/dev/null || echo none)" ]
}
deps_disqualify_reason() { # <strict_dir: 0|1>
    dep_disqualify=""
    while IFS= read -r df; do
        [ -f "$df" ] || continue
        df_rel=${df#"$scenarios"/}
        if grep -q 'SPAWN_BASELINE_TREE' -- "$df"; then dep_disqualify="$df_rel reads SPAWN_BASELINE_TREE"; return 0; fi
        if grep -qE '(^|[^A-Za-z0-9_])cargo([^A-Za-z0-9_-]|$)|target/' -- "$df"; then dep_disqualify="$df_rel runs cargo or reads target/"; return 0; fi
        if [ "$1" = 1 ] && grep -qE 'CARGO_TARGET_DIR|dirname[^|;&]*SPAWN_BIN' -- "$df"; then
            dep_disqualify="$df_rel names the build's directory (CARGO_TARGET_DIR, or SPAWN_BIN's)"; return 0
        fi
    done <"$work/deps.files"
}
reused_names="" quarantined_names=""
reuse_plan() {
    reuse_why="" reuse_not=""
    reuse_reads=$(declared reads "$1")
    [ -n "$reuse_reads" ] || return 0
    [ "$gate_reuse" != 0 ] || { reuse_not="SPAWN_GATE_REUSE=0"; return 0; }
    reuse_name=$(basename "$1")
    case "$reuse_name" in *[!0-9].sh | .sh) reuse_not="only an objective (<digits>.sh) has a result on the base"; return 0 ;; esac
    [ "$(dirname "$1")" = "$scenarios" ] && [ "$1" != "$scenario" ] || { reuse_not="it is not a regression of the scenarios directory"; return 0; }
    ! runs_alone "$1" || { reuse_not="it is on the serial list (load-sensitive: a result there is that run's own)"; return 0; }
    reuse_base=$(base_result "$1")
    [ "$reuse_base" = solved ] || { reuse_not="the base did not solve it ($reuse_base)"; return 0; }
    reuse_held=$(awk -F'|' -v want="$1" '$3 == want { print $1 "|" $2; exit }' "$work/base-binaries")
    [ -n "$reuse_held" ] || { reuse_not="the base's result names no binary it was taken on"; return 0; }
    [ -n "$candidate_binary" ] || { reuse_not="the candidate's build made no target/gate/spawn"; return 0; }
    if [ "${reuse_held%%|*}" != "$candidate_binary" ]; then
        cb_short=$(printf '%s' "$candidate_binary" | cut -c1-12) rb_short=$(printf '%s' "${reuse_held%%|*}" | cut -c1-12)
        reuse_not="the candidate's spawn (sha256 $cb_short) is not the one the base's result was taken on ($rb_short)"
        return 0
    fi
    for reuse_read in $reuse_reads; do
        [ "$reuse_read" != binary ] || continue
        case "$reuse_read" in
        *[!A-Za-z0-9_./+@-]* | /* | -* | . | ./* | */. | */./* | *..* | target | target/* | */)
            reuse_not="its \`# reads: $reuse_read\` is neither \`binary\` nor a path inside the tree (target/ is no such path)"; return 0 ;;
        esac
        same_in_commits "$reuse_read" || { reuse_not="$reuse_read, which it reads, differs between the base and the candidate"; return 0; }
        if { [ -e "$work/baseline/$reuse_read" ] || [ -L "$work/baseline/$reuse_read" ] ||
            [ -e "$work/candidate/$reuse_read" ] || [ -L "$work/candidate/$reuse_read" ]; } &&
            ! diff -rq --no-dereference -- "$work/baseline/$reuse_read" "$work/candidate/$reuse_read" >/dev/null 2>&1; then
            reuse_not="$reuse_read, which it reads, differs between the base's tree and the candidate's as they are now"; return 0
        fi
    done
    reuse_copy=${scenarios#"$controller"/}/$reuse_name
    same_in_commits "$reuse_copy" || { reuse_not="the candidate changes $reuse_copy"; return 0; }
    depends_on "$1" >/dev/null
    deps_disqualify_reason 1
    [ -z "$dep_disqualify" ] || { reuse_not=$dep_disqualify; return 0; }
    rr_flat=$(printf '%s' "$reuse_reads" | tr '\n' ' ') cb_short=$(printf '%s' "$candidate_binary" | cut -c1-12)
    reuse_why="it declares that a run reads only this of the tree: $rr_flat; \
the candidate's spawn is the binary the base's result was taken on, byte for byte (sha256 $cb_short); \
the base's result is ${reuse_held#*|}; the scenario and the paths it reads are the same in both trees"
}
seed_plan() {
    [ -n "$seeding" ] || return 0
    if [ "$1" != "$scenario" ]; then case "$(basename "$1")" in *[!0-9].sh | .sh) return 0 ;; esac; fi
    grep -q '^# rsi: ratchet' "$1" && return 0
    [ -n "$seed_toolchain_key" ] || seed_toolchain_key=$(toolchain_probe "$work/candidate" "$work/toolchain.candidate")
    seed_key=$(objective_key "$candidate_commit" "$seed_toolchain_key" "$1")
    deps_disqualify_reason 0
    [ -z "$dep_disqualify" ] || { echo "| base cache: $(basename "$1") is not seeded: $dep_disqualify"; return 0; }
    printf '%s\n' "$base_cache/$seed_key" >"$job/seed-entry"
}
seed() {
    seed_entry=$(cat "$job/seed-entry")
    [ -z "$(entry_result "$seed_entry")" ] && command -v flock >/dev/null 2>&1 || return 0
    { command exec 8>>"$seed_entry.lock"; } 2>/dev/null || return 0
    seed_bin=""
    if [ -n "$candidate_binary" ] && [ "$(binary_hash "$work/candidate")" = "$candidate_binary" ]; then seed_bin="binary $candidate_binary"; fi
    if flock -n 8 && [ -z "$(entry_result "$seed_entry")" ] &&
        printf 'solved\nseeded-by-gate %s at %s\n%s' "$candidate_commit" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "${seed_bin:+$seed_bin
}" >"$seed_entry.seed.$$" 2>/dev/null && mv -f "$seed_entry.seed.$$" "$seed_entry" 2>/dev/null; then
        job_say "| $(basename "$job_scenario"): solved on the candidate, seeded into the base cache for $(printf '%s' "$candidate_commit" | cut -c1-12) as a base"
    fi
    rm -f "$seed_entry.seed.$$" 2>/dev/null || :
    exec 8>&-
}

[ -z "${tests_pending-}" ] || add_listing_job
known_first=""
if [ -n "$known_failure" ] && [ "$scenarios/$known_failure" != "$scenario" ] &&
    ! not_a_regression "$scenarios/$known_failure" && ! is_quarantined "$scenarios/$known_failure"; then
    known_first=$scenarios/$known_failure
    echo "| known failure first: $known_failure ended the last gate of these scenarios that it failed in ($known_failure_file): judged first"
    add_candidate_job "$known_first" "regression: $known_failure must still pass" regression
    : >"$job/first"
    : >"$job/alone"
    [ "$known_failure" != check-tests.sh ] || tests_queued=1
fi
if [ -n "$scenario" ]; then
    add_candidate_job "$scenario" "candidate: $(basename "$scenario") must pass"
    : >"$job/task"
    : >"$job/head"
fi
for other in "$scenarios"/check-tests.sh "$scenarios"/*.sh; do
    [ -f "$other" ] || continue
    [ "$other" = "$scenario" ] && continue
    [ "$other" = "$known_first" ] && continue
    [ "$other" = "$scenarios/check-tests.sh" ] && [ -n "${tests_queued-}" ] && continue
    [ "$other" = "$scenarios/check-tests.sh" ] && tests_queued=1
    not_a_regression "$other" && continue
    if is_quarantined "$other"; then
        printf '%s\n' "$(basename "$other")" >>"$work/list-quarantined"
        quarantined_names="$quarantined_names $(basename "$other")"
        continue
    fi
    add_candidate_job "$other" "regression: $(basename "$other") must still pass" regression
    [ "$other" != "$scenarios/check-tests.sh" ] || : >"$job/head"
done
[ -z "$quarantined_names" ] ||
    echo "| quarantined by the owner's list ($scenarios/quarantined), not run as a regression and named in the verdict:$quarantined_names"
[ -z "$reused_names" ] ||
    echo "| reused from the base, not run on the candidate:$reused_names (SPAWN_GATE_REUSE=0 runs them)"
stage_close ok

if [ -n "$gate_pg" ] && [ "$candidate_count" -gt 0 ]; then
    gate_pg_stop
    start_server "$work/pg.candidate" candidate
    rm -f "$db_socket"
    link_pg_socket "the candidate's fresh test server's"
    echo "| test database: a fresh server for the candidate's runs, up in $gate_pg_ms ms"
fi
phase_start candidate
run_jobs candidate "$candidate_count" candidate_job candidate_finished candidate_printed
phase_time candidate
verdict accepted
