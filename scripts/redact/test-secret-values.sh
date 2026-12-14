#!/usr/bin/env bash
# Contract tests for scripts/redact/secret-values.py and emit-locations.py (Keep-first + K2b).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
# shellcheck source=deploy/test-common.sh
. "$repo/deploy/test-common.sh"
module=$here/secret-values.py
scratch=$(mktemp -d "${TMPDIR:-/tmp}/test-secret-values.XXXXXX")
case $scratch in "$HOME"|"$HOME"/.config*|/run/keep*) echo "refusing scratch $scratch"; exit 2 ;; esac
trap 'rm_tree "$scratch"' EXIT

set +e; out=$(python3 -I "$module" 2>&1); st=$?; set -e
if [ "$st" = 2 ] && [[ $out == *"is a module"* ]]; then pass "run as a command: exit 2, it is a module"
else fail "run as a command ($st)"; fi

python3 -I -B - "$module" "$scratch" "$repo/scripts/keep/credentials.manifest" <<'PY' || failures=$((failures + 1))
import importlib.util, os, shutil, sys

module, scratch, manifest = sys.argv[1:4]
spec = importlib.util.spec_from_file_location("secret_values", module)
sv = importlib.util.module_from_spec(spec); spec.loader.exec_module(sv)
home, root = os.path.join(scratch, "home"), os.path.join(scratch, "root")
PLAIN, KEEP = ".config/spawn/typesafe.env", "/run/keep/typesafe.api-key"
KV, PV = "synthetic-keep-value-0001", "synthetic-plain-value-0002"
DS_P, DS_K, DS_KV, DS_PV = ".config/spawn/model-relay.env", "/run/keep/deepseek.api-key", "synthetic-ds-keep-0005", "synthetic-ds-plain-0006"
K2B = {
    "spawn": (".local/share/spawn-rsi/spawn.env", "SPAWN_SYNTHETIC_TOKEN", "syn-spawn-leg-0201", "/run/keep/orb.spawn.env", "syn-spawn-keep-0202"),
    "r2": (".config/spawn/r2.env", "R2_SYNTHETIC_KEY", "syn-r2-leg-0203", "/run/keep/spawn.r2.env", "syn-r2-keep-0204"),
    "store": (".config/spawn/r2-store.env", "R2_STORE_SYNTHETIC_KEY", "syn-r2s-leg-0205", "/run/keep/orb.spawn.r2-store.env", "syn-r2s-keep-0206"),
}
K1, K2, BK_P, BK_K1, BK_K2 = "/run/keep/spawn.backup.key.k1", "/run/keep/spawn.backup.key.k2", ".config/spawn/backup.key", "syn-bk-k1-0207", "syn-bk-k2-0208"
K2B_P = [r for r, *_ in K2B.values()] + [BK_P]
K2B_K = [k for *_, k, _ in K2B.values()] + [K1, K2]
fails = 0


def w(p, t):
    os.makedirs(os.path.dirname(p), exist_ok=True)
    open(p, "w").write(t)


def case(name, ok):
    global fails
    print(("ok   " if ok else "FAIL ") + name)
    fails += 0 if ok else 1


def setup(keep=None, plain=None, plain_raw=None):
    shutil.rmtree(home, ignore_errors=True); shutil.rmtree(root, ignore_errors=True)
    os.makedirs(os.path.join(home, ".config/spawn")); os.makedirs(os.path.join(root, "run/keep"))
    if keep is not None: w(os.path.join(root, KEEP.lstrip("/")), keep)
    if plain is not None: w(os.path.join(home, PLAIN), plain and f"TYPESAFE_API_KEY={plain}\n")
    if plain_raw is not None: w(os.path.join(home, PLAIN), plain_raw)
    return sv.read(home, root)


# K0/K1 pair matrix: Keep-only, both, plain-only, both-gone, empty/comment/KEY=
v, m, _, a = setup(keep=KV)
case("Keep only: read & plaintext accepted", KV in v and PLAIN in a and PLAIN not in m and KEEP not in m + a)
v, m, _, a = setup(keep=KV, plain=PV)
case("both present: both read, none missing/accepted", {KV, PV} <= v and not {PLAIN, KEEP} & set(m + a))
v, m, _, a = setup(plain=PV)
case("plaintext only: Keep accepted", PV in v and KEEP in a and KEEP not in m and PLAIN not in m)
v, m, _, a = setup()
case("both gone: both missing", PLAIN in m and KEEP in m and not {PLAIN, KEEP} & set(a))
for lbl, kw, want_m in (
    ("Keep empty -> plain refuses", dict(keep=""), PLAIN),
    ("plain empty -> Keep refuses", dict(plain=""), KEEP),
    ("plain comments-only -> Keep refuses", dict(plain_raw="# comment\n\n"), KEEP),
    ("plain empty KEY= -> Keep refuses", dict(plain_raw="TYPESAFE_API_KEY=\n"), KEEP),
):
    _, m, _, a = setup(**kw)
    case(lbl, want_m in m and want_m not in a)

setup(keep=KV)
case("read_named tags Keep path", sv.read_named(home, root)[0].get(KV) == {KEEP})
wh = sv.locate(home, root)
pl = [e for e in wh["entries"] if e["path"] == os.path.join(root, KEEP.lstrip("/"))]
case("locate() spans Keep & accepts plain without value leak", len(pl) == 1 and pl[0]["span"] == [0, len(KV)] and os.path.join(home, PLAIN) in wh["accepted_paths"] and KV not in repr(wh))
case(
    "WHOLE_ABSOLUTE & MOVED_TO_KEEP shape",
    sv.WHOLE_ABSOLUTE[-len(sv.KEEP):] == [sv.KEEP_DIR + "/" + k for k in sv.KEEP]
    and sv.MOVED_TO_KEEP == {r: sv.KEEP_DIR + "/" + k for k, r in sv.KEEP.items() if r}
    and callable(sv.credential_name),
)

# DeepSeek KEEP pair
setup(keep=KV); w(os.path.join(root, DS_K.lstrip("/")), DS_KV)
v, m, _, a = sv.read(home, root)
case("deepseek Keep-only accepted", DS_KV in v and DS_P in a and DS_P not in m and DS_K not in m + a)
setup(keep=KV, plain=PV); w(os.path.join(home, DS_P), f"DEEPSEEK_API_KEY={DS_PV}\n"); w(os.path.join(root, DS_K.lstrip("/")), DS_KV)
v, m, _, a = sv.read(home, root)
case("both KEEP pairs + plaintexts read all 4", {KV, PV, DS_KV, DS_PV} <= v and not {PLAIN, KEEP, DS_P, DS_K} & set(m + a))
wds = sv.locate(home, root)
dpl = [e for e in wds["entries"] if e["path"] == os.path.join(root, DS_K.lstrip("/"))]
case("locate() deepseek span & no leak", len(dpl) == 1 and dpl[0]["span"] == [0, len(DS_KV)] and DS_KV not in repr(wds))

# K2b fleet static files
def fleet(keep_static=True, spawn_keep=None):
    shutil.rmtree(home, ignore_errors=True); shutil.rmtree(root, ignore_errors=True)
    for p, t in (
        (".config/spawn/typesafe.env", "TYPESAFE_API_KEY=syn-ts-p\n"), (".config/spawn/model-relay.env", "DEEPSEEK_API_KEY=syn-ds-p\n"),
        (".config/spawn/gate-env", "PATH=/usr/bin:/bin\0HOME=/tmp\0"), (".config/spawn/test-database.url", "postgres://db.invalid/t\n"),
        (".config/spawn/fleet-test-database.url", "postgres://db.invalid/ft\n"), (".config/spawn/fleet-test-admin.pw", "syn-fa\n"),
        (".claude/settings.json", "{}\n"), (".claude/.credentials.json", "{}\n"),
    ): w(os.path.join(home, p), t)
    w(os.path.join(root, "run/keep/typesafe.api-key"), "syn-ts-k"); w(os.path.join(root, "run/keep/deepseek.api-key"), "syn-ds-k")
    for rel, key, leg, keep, kept in K2B.values():
        w(os.path.join(root, keep.lstrip("/")), f"{key}={kept}\n"); w(os.path.join(home, rel), f"{key}={leg}\n")
    w(os.path.join(root, K1.lstrip("/")), BK_K1 + "\n"); w(os.path.join(root, K2.lstrip("/")), BK_K2 + "\n"); w(os.path.join(home, BK_P), "syn-bk-leg-0214\n")
    for p in ([os.path.join(home, r) for r in K2B_P] if keep_static else [os.path.join(root, k.lstrip("/")) for k in K2B_K]): os.unlink(p)
    if spawn_keep is not None: w(os.path.join(root, K2B["spawn"][3].lstrip("/")), spawn_keep)
    return sv.read(home, root)

v, m, _, a = fleet()
case("K2b Keep-only reads all & accepts 4 plaintexts", m == [] and all(k in v for *_, k in K2B.values()) and {BK_K1, BK_K2} <= v and set(K2B_P) <= set(a))
_, m, _, a = fleet(spawn_keep="# comment\n")
case("K2b comments-only orb.spawn.env refuses spawn.env", m == [K2B["spawn"][0]] and set(K2B_P) - {K2B["spawn"][0]} <= set(a))
v, *_ = fleet(spawn_keep="SPAWN_WORKSPACE_BACKEND=syn-eng-0216\nSPAWN_SYNTHETIC_TOKEN=syn-tok-0217\nSPAWN_SYNTHETIC_URL=postgres://u:pw-syn-0218@db.invalid/s\n")
case("K2b KV parser excludes NOT_SECRET & extracts URL password", "syn-eng-0216" not in v and "syn-tok-0217" in v and "pw-syn-0218" in v)
fleet(); os.unlink(os.path.join(root, K2B["spawn"][3].lstrip("/"))); w(os.path.join(root, "run/keep/gcp-edge.spawn.env"), "SPAWN_SYNTHETIC_TOKEN=syn-gcp-0215\n")
v, m, _, a = sv.read(home, root)
case("K2b gcp-edge.spawn.env accepted", m == [] and "syn-gcp-0215" in v and K2B["spawn"][0] in a)
fleet(); [os.unlink(os.path.join(root, k.lstrip("/"))) for k in K2B_K]
_, m, _, a = sv.read(home, root)
case("K2b both gone refuses all 4", set(m) == set(K2B_P) and not set(K2B_P) & set(a))
v, m, _, a = fleet(keep_static=False)
case("K2b legacy-only reads all 4", m == [] and all(l in v for *_, l, _, _ in K2B.values()) and "syn-bk-leg-0214" in v and not set(K2B_P) & set(a))
fleet()
for rel, key, leg, _, _ in K2B.values(): w(os.path.join(home, rel), f"{key}={leg}\n")
w(os.path.join(home, BK_P), "syn-bk-leg-0214\n")
v, m, _, a = sv.read(home, root)
case("K2b both present reads Keep + legacy", m == [] and not set(K2B_P) & set(a) and all(l in v and k in v for _, _, l, _, k in K2B.values()) and {BK_K1, BK_K2} <= v)
fleet(); wh = sv.locate(home, root); srcs = {s["path"] for s in wh["sources"]}
case(
    "K2b locate() places Keep files & leaks no values",
    all(os.path.join(root, k.lstrip("/")) in srcs for k in K2B_K)
    and all(os.path.join(home, r) in wh["accepted_paths"] for r in K2B_P)
    and all(k not in repr(wh) for *_, k in K2B.values())
    and BK_K1 not in repr(wh),
)
case(
    "K2b static lists under KEEP_DIR",
    all(p.startswith(sv.KEEP_DIR + "/") for ps in list(sv.KEEP_STATIC_KV.values()) + list(sv.KEEP_STATIC_WHOLE.values()) for p in ps)
    and set(sv.KEEP_STATIC_KV) <= set(sv.KV)
    and set(sv.KEEP_STATIC_WHOLE) <= set(sv.WHOLE),
)

# NOT_SECRET + manifest parity
setup(keep=KV); w(os.path.join(home, ".local/share/spawn-rsi/spawn.env"), "SPAWN_WORKSPACE_BACKEND=syn-eng-3\nSPAWN_SYNTHETIC_OTHER=syn-oth-4\n")
v = sv.read(home, root)[0]
case("NOT_SECRET skips SPAWN_WORKSPACE_BACKEND only", "syn-eng-3" not in v and "syn-oth-4" in v)
rows = {f[0]: f[4] for line in open(manifest) if line.strip() and not line.lstrip().startswith("#") for f in [[x.strip() for x in line.split("|")]]}
case("credentials.manifest agrees with KEEP", rows == {k: "~/" + r if r else "-" for k, r in sv.KEEP.items()})
print(f"{fails} failed (secret-values)")
sys.exit(1 if fails else 0)
PY

emitter=$here/emit-locations.py
if [ -f "$emitter" ] && emit_out=$(python3 -I -B "$emitter" --home "$scratch/home" --root "$scratch/root" 2>&1); then
  python3 -I -B - "$emit_out" <<'PY' && passed=$((passed + 1)) || failures=$((failures + 1))
import json, sys
d = json.loads(sys.argv[1])
assert all(k in d for k in ("sources", "entries", "accepted_paths", "watch", "probe"))
assert "synthetic-keep-value-0001" not in sys.argv[1] and "synthetic-plain-value-0002" not in sys.argv[1]
print("ok   emit-locations.py prints metadata/spans JSON without values")
PY
else fail "emit-locations.py"; fi

finish_suite test-secret-values
