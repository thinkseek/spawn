#!/bin/bash
# Cases for scripts/redact/secret-values.py (issue 98): Keep first, the plaintext file as fallback.
# Everything is made up and lives in a scratch folder given to the module as its home and root, so
# it reads nothing real (no /run/keep, no ~/.config/spawn): synthetic strings only, never printed.
#
#   bash scripts/redact/test-secret-values.sh
#
# Covered: Keep's file alone (the plaintext file deleted) is no refusal; both there load both;
# the plaintext file alone (Keep not delivered) is no refusal; both gone, or one gone and the other
# empty (a plaintext file with no value: empty, comments only, KEY=), refuse; locate() places a Keep value; the module still has no command and its lists name
# the live Keep pair; a setting in NOT_SECRET (the workspace engine's name) is no value while another
# key's value in the same spawn.env still is; and credentials.manifest's rows agree with KEEP.
# Wave K2b: Keep's static files (orb.spawn.env, spawn.r2.env, orb.spawn.r2-store.env,
# spawn.backup.key.k1/.k2) stand in for their plaintext files under the same rules, both are read
# when both are there, a plaintext file deleted with its Keep file delivered is accepted-missing,
# and a host named gcp-edge reads gcp-edge.spawn.env where orb.spawn.env is absent.
set -u
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
module=$here/secret-values.py
scratch=$(mktemp -d) || exit 2
[ -n "$scratch" ] && [ -d "$scratch" ] || exit 2
case $scratch in "$HOME"|"$HOME"/.config*|/run/keep*) echo "refusing scratch $scratch"; exit 2 ;; esac
trap 'rm -rf -- "$scratch"' EXIT

out=$(python3 -I "$module" 2>&1); st=$?
fails=0
if [ "$st" = 2 ] && [[ $out == *"is a module"* ]]; then echo "ok   run as a command: exit 2, it is a module"
else echo "FAIL run as a command"; fails=1; fi

python3 -I -B - "$module" "$scratch" "$repo/scripts/keep/credentials.manifest" <<'PY' || fails=$((fails + 1))
import importlib.util, os, shutil, sys

module, scratch, manifest = sys.argv[1:4]
spec = importlib.util.spec_from_file_location("secret_values", module)
sv = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sv)
home, root = os.path.join(scratch, "home"), os.path.join(scratch, "root")
PLAIN, KEEP = ".config/spawn/typesafe.env", "/run/keep/typesafe.api-key"
KEEP_VALUE, PLAIN_VALUE = "synthetic-keep-value-0001", "synthetic-plain-value-0002"
fails = 0


def case(name, ok):
    global fails
    print(("ok   " if ok else "FAIL ") + name)
    fails += 0 if ok else 1


def setup(keep=None, plain=None, plain_raw=None):
    """keep/plain: None (absent), "" (empty) or a made-up value; plain_raw: the plaintext file's
    whole text instead."""
    shutil.rmtree(home, ignore_errors=True)
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(os.path.join(home, ".config/spawn"))
    os.makedirs(os.path.join(root, "run/keep"))
    if keep is not None:
        with open(os.path.join(root, KEEP.lstrip("/")), "w") as f:
            f.write(keep)
    if plain is not None:
        with open(os.path.join(home, PLAIN), "w") as f:
            f.write(plain and "TYPESAFE_API_KEY=" + plain + "\n")
    if plain_raw is not None:
        with open(os.path.join(home, PLAIN), "w") as f:
            f.write(plain_raw)
    return sv.read(home, root)


vals, missing, unreadable, accepted = setup(keep=KEEP_VALUE)
case("Keep only (plaintext deleted): its value read, the plaintext missing by acceptance, no refusal for the pair",
     KEEP_VALUE in vals and PLAIN in accepted and PLAIN not in missing and KEEP not in missing and KEEP not in accepted)
vals, missing, unreadable, accepted = setup(keep=KEEP_VALUE, plain=PLAIN_VALUE)
case("both there: both values read, neither missing nor accepted",
     {KEEP_VALUE, PLAIN_VALUE} <= vals and not {PLAIN, KEEP} & set(missing + accepted))
vals, missing, unreadable, accepted = setup(plain=PLAIN_VALUE)
case("plaintext only (Keep not delivered): its value read, Keep's file missing by acceptance",
     PLAIN_VALUE in vals and KEEP in accepted and KEEP not in missing and PLAIN not in missing)
vals, missing, unreadable, accepted = setup()
case("both gone: both refuse (missing, not accepted)",
     PLAIN in missing and KEEP in missing and not {PLAIN, KEEP} & set(accepted))
vals, missing, unreadable, accepted = setup(keep="")
case("Keep's file empty, plaintext gone: the plaintext refuses", PLAIN in missing and PLAIN not in accepted)
vals, missing, unreadable, accepted = setup(plain="")
case("plaintext empty, Keep's file gone: Keep's file refuses", KEEP in missing and KEEP not in accepted)
vals, missing, unreadable, accepted = setup(plain_raw="# a made-up comment, no value\n\n")
case("plaintext with comments only, Keep's file gone: Keep's file refuses (no value)",
     KEEP in missing and KEEP not in accepted)
vals, missing, unreadable, accepted = setup(plain_raw="TYPESAFE_API_KEY=\n")
case("plaintext with an empty KEY=, Keep's file gone: Keep's file refuses (no value)",
     KEEP in missing and KEEP not in accepted)

setup(keep=KEEP_VALUE)
named = sv.read_named(home, root)[0]
case("read_named names the Keep value by its path", named.get(KEEP_VALUE) == {KEEP})
where = sv.locate(home, root)
placed = [e for e in where["entries"] if e["path"] == os.path.join(root, KEEP.lstrip("/"))]
case("locate() places the Keep value and gives the plaintext's accepted path",
     len(placed) == 1 and placed[0]["span"] == [0, len(KEEP_VALUE)]
     and os.path.join(home, PLAIN) in where["accepted_paths"] and KEEP_VALUE not in repr(where))
case("the lists keep the live shape: WHOLE_ABSOLUTE ends with every Keep file in KEEP order",
     sv.WHOLE_ABSOLUTE[-len([sv.KEEP_DIR + "/" + k for k in sv.KEEP]):]
     == [sv.KEEP_DIR + "/" + k for k in sv.KEEP])
case("MOVED_TO_KEEP maps every KEEP legacy file to its Keep file and credential_name stays live",
     sv.MOVED_TO_KEEP == {rel: sv.KEEP_DIR + "/" + k for k, rel in sv.KEEP.items() if rel}
     and callable(sv.credential_name))

# Wave K1 (issue 98): the second KEEP pair deepseek.api-key <-
# .config/spawn/model-relay.env (DEEPSEEK_API_KEY) follows the same Keep-first
# contract as the typesafe pair; everything is made up in the scratch tree.
DS_PLAIN, DS_KEEP = ".config/spawn/model-relay.env", "/run/keep/deepseek.api-key"
DS_KEEP_VALUE, DS_PLAIN_VALUE = "synthetic-deepseek-keep-0005", "synthetic-deepseek-plain-0006"
setup(keep=KEEP_VALUE)
with open(os.path.join(root, DS_KEEP.lstrip("/")), "w") as f:
    f.write(DS_KEEP_VALUE)
vals, missing, unreadable, accepted = sv.read(home, root)
case("deepseek pair Keep-only (model-relay.env deleted): its value read, the plaintext accepted, no refusal for the pair",
     DS_KEEP_VALUE in vals and DS_PLAIN in accepted and DS_PLAIN not in missing
     and DS_KEEP not in missing and DS_KEEP not in accepted)
setup(keep=KEEP_VALUE, plain=PLAIN_VALUE)
with open(os.path.join(home, DS_PLAIN), "w") as f:
    f.write("DEEPSEEK_API_KEY=" + DS_PLAIN_VALUE + "\n")
with open(os.path.join(root, DS_KEEP.lstrip("/")), "w") as f:
    f.write(DS_KEEP_VALUE)
vals, missing, unreadable, accepted = sv.read(home, root)
case("both KEEP pairs with both plaintext files: all four synthetic values read, none of the four sources missing or accepted",
     {KEEP_VALUE, PLAIN_VALUE, DS_KEEP_VALUE, DS_PLAIN_VALUE} <= vals
     and not {PLAIN, KEEP, DS_PLAIN, DS_KEEP} & set(missing + accepted))
where_ds = sv.locate(home, root)
ds_placed = [e for e in where_ds["entries"] if e["path"] == os.path.join(root, DS_KEEP.lstrip("/"))]
case("locate() places the deepseek Keep value at its own file span and never prints the value",
     len(ds_placed) == 1 and ds_placed[0]["span"] == [0, len(DS_KEEP_VALUE)]
     and DS_KEEP_VALUE not in repr(where_ds))

# Wave K2b (fleet static delivery): Keep writes a host's credential files as static files in
# /run/keep, named for the host: orb.spawn.env (.local/share/spawn-rsi/spawn.env), spawn.r2.env
# (.config/spawn/r2.env), orb.spawn.r2-store.env (.config/spawn/r2-store.env) and
# spawn.backup.key.k1/.k2 (.config/spawn/backup.key). Each is read in its plaintext file's shape,
# and the plaintext file's absence is by acceptance once its Keep file gave a value. The fixture is
# a whole made-up host, so missing == [] says the four plaintext files left nothing missing.
K2B = {"spawn": (".local/share/spawn-rsi/spawn.env", "SPAWN_SYNTHETIC_TOKEN",
                 "synthetic-spawn-legacy-0201", "/run/keep/orb.spawn.env", "synthetic-spawn-keep-0202"),
       "r2": (".config/spawn/r2.env", "R2_SYNTHETIC_KEY",
              "synthetic-r2-legacy-0203", "/run/keep/spawn.r2.env", "synthetic-r2-keep-0204"),
       "store": (".config/spawn/r2-store.env", "R2_STORE_SYNTHETIC_KEY",
                 "synthetic-r2store-legacy-0205", "/run/keep/orb.spawn.r2-store.env",
                 "synthetic-r2store-keep-0206")}
SPAWN_PLAIN, SPAWN_KEEP = K2B["spawn"][0], K2B["spawn"][3]
K1, K2 = "/run/keep/spawn.backup.key.k1", "/run/keep/spawn.backup.key.k2"
BK_PLAIN, BK_K1, BK_K2 = ".config/spawn/backup.key", "synthetic-backup-k1-0207", "synthetic-backup-k2-0208"
K2B_PLAIN = [rel for rel, *_ in K2B.values()] + [BK_PLAIN]
K2B_KEEP = [keep for *_, keep, _ in K2B.values()] + [K1, K2]


def write(path, text):
    with open(path, "w") as f:
        f.write(text)


def fleet(keep_static=True, spawn_env_keep=None):
    """A made-up host's whole credential set in the scratch tree, so that no source is missing:
    Keep's two ids, every plaintext file, and the K2b static files. keep_static=False leaves the
    K2b plaintext files in place and writes no Keep static file (a host without Keep);
    spawn_env_keep replaces orb.spawn.env's text."""
    shutil.rmtree(home, ignore_errors=True)
    shutil.rmtree(root, ignore_errors=True)
    for folder in (".local/share/spawn-rsi", ".config/spawn", ".claude"):
        os.makedirs(os.path.join(home, folder))
    os.makedirs(os.path.join(root, "run/keep"))
    write(os.path.join(home, ".config/spawn/typesafe.env"), "TYPESAFE_API_KEY=synthetic-typesafe-plain-0209\n")
    write(os.path.join(home, ".config/spawn/model-relay.env"), "DEEPSEEK_API_KEY=synthetic-deepseek-plain-0210\n")
    write(os.path.join(home, ".config/spawn/gate-env"), "PATH=/usr/bin:/bin\0HOME=/tmp\0")
    write(os.path.join(home, ".config/spawn/test-database.url"), "postgres://db.invalid/spawn-test\n")
    write(os.path.join(home, ".config/spawn/fleet-test-database.url"), "postgres://db.invalid/fleet-test\n")
    write(os.path.join(home, ".config/spawn/fleet-test-admin.pw"), "synthetic-fleet-admin-0211\n")
    write(os.path.join(home, ".claude/settings.json"), "{}\n")
    write(os.path.join(home, ".claude/.credentials.json"), "{}\n")
    write(os.path.join(root, "run/keep/typesafe.api-key"), "synthetic-typesafe-keep-0212")
    write(os.path.join(root, "run/keep/deepseek.api-key"), "synthetic-deepseek-keep-0213")
    for rel, key, legacy, keep, kept in K2B.values():
        write(os.path.join(root, keep.lstrip("/")), key + "=" + kept + "\n")
        write(os.path.join(home, rel), key + "=" + legacy + "\n")
    write(os.path.join(root, K1.lstrip("/")), BK_K1 + "\n")
    write(os.path.join(root, K2.lstrip("/")), BK_K2 + "\n")
    write(os.path.join(home, BK_PLAIN), "synthetic-backup-legacy-0214\n")
    if keep_static:
        for rel in K2B_PLAIN:
            os.unlink(os.path.join(home, rel))
    else:
        for keep in K2B_KEEP:
            os.unlink(os.path.join(root, keep.lstrip("/")))
    if spawn_env_keep is not None:
        write(os.path.join(root, SPAWN_KEEP.lstrip("/")), spawn_env_keep)
    return sv.read(home, root)


def restore_plaintext():
    """The four K2b plaintext files, with their old values, beside Keep's static files."""
    for rel, key, legacy, _, _ in K2B.values():
        write(os.path.join(home, rel), key + "=" + legacy + "\n")
    write(os.path.join(home, BK_PLAIN), "synthetic-backup-legacy-0214\n")


vals, missing, unreadable, accepted = fleet()
case("K2b Keep-only (four plaintext files deleted): nothing missing, every value read from its Keep static file, all four accepted",
     missing == [] and all(kept in vals for *_, kept in K2B.values())
     and {BK_K1, BK_K2} <= vals and set(K2B_PLAIN) <= set(accepted))
vals, missing, unreadable, accepted = fleet(spawn_env_keep="# delivered, but with no value here\n")
case("K2b Keep-only with a comments-only orb.spawn.env: spawn.env refuses, the other three accepted",
     missing == [SPAWN_PLAIN] and set(K2B_PLAIN) - {SPAWN_PLAIN} <= set(accepted))
vals, missing, unreadable, accepted = fleet(spawn_env_keep="SPAWN_WORKSPACE_BACKEND=synthetic-engine-0216\n"
    "SPAWN_SYNTHETIC_TOKEN=synthetic-spawn-keep-0217\n"
    "SPAWN_SYNTHETIC_URL=postgres://user:pw-synthetic-0218@db.invalid/spawn\n")
case("K2b static file read by the KV parser: NOT_SECRET still left out, a key's value and a URL's password read",
     "synthetic-engine-0216" not in vals and "synthetic-spawn-keep-0217" in vals
     and "pw-synthetic-0218" in vals)
vals, missing, unreadable, accepted = fleet()
os.unlink(os.path.join(root, SPAWN_KEEP.lstrip("/")))
write(os.path.join(root, "run/keep/gcp-edge.spawn.env"), "SPAWN_SYNTHETIC_TOKEN=synthetic-spawn-gcp-0215\n")
vals, missing, unreadable, accepted = sv.read(home, root)
case("K2b Keep-only on a host named gcp-edge (orb's file absent): accepted, its value read, the absent file no refusal",
     missing == [] and "synthetic-spawn-gcp-0215" in vals and SPAWN_PLAIN in accepted)
vals, missing, unreadable, accepted = fleet()
for keep in K2B_KEEP:
    os.unlink(os.path.join(root, keep.lstrip("/")))
vals, missing, unreadable, accepted = sv.read(home, root)
case("K2b both gone (plaintext files deleted, no Keep static file): all four refuse, none accepted",
     set(missing) == set(K2B_PLAIN) and not set(K2B_PLAIN) & set(accepted))
vals, missing, unreadable, accepted = fleet(keep_static=False)
case("legacy-only (no K2b Keep files): every plaintext value read, nothing missing, none accepted",
     missing == [] and all(legacy in vals for *_, legacy, _, _ in K2B.values())
     and "synthetic-backup-legacy-0214" in vals and not set(K2B_PLAIN) & set(accepted))
fleet()
restore_plaintext()
vals, missing, unreadable, accepted = sv.read(home, root)
case("both there: Keep's and the plaintext files' values all read (a rotated-out value is still caught), none missing or accepted",
     missing == [] and not set(K2B_PLAIN) & set(accepted)
     and all(legacy in vals for *_, legacy, _, _ in K2B.values())
     and all(kept in vals for *_, kept in K2B.values()) and {BK_K1, BK_K2} <= vals)
vals, missing, unreadable, accepted = fleet()
where = sv.locate(home, root)
sources = {s["path"] for s in where["sources"]}
case("locate() places the K2b Keep values at their static files, accepts the plaintext paths, prints no value",
     missing == [] and all(os.path.join(root, keep.lstrip("/")) in sources for keep in K2B_KEEP)
     and all(os.path.join(home, rel) in where["accepted_paths"] for rel in K2B_PLAIN)
     and all(kept not in repr(where) for *_, kept in K2B.values())
     and BK_K1 not in repr(where) and BK_K2 not in repr(where))
case("K2b lists: every static path under KEEP_DIR, the KV files for KV sources and the keys for WHOLE",
     all(p.startswith(sv.KEEP_DIR + "/") for pats in
         list(sv.KEEP_STATIC_KV.values()) + list(sv.KEEP_STATIC_WHOLE.values()) for p in pats)
     and set(sv.KEEP_STATIC_KV) <= set(sv.KV) and set(sv.KEEP_STATIC_WHOLE) <= set(sv.WHOLE))

# SPAWN_WORKSPACE_BACKEND names a workspace engine from a fixed set of documented words (docs/storage.md).
# Commit subjects and docs quote it, and every quote made the file that held it a "hit": it is a setting,
# not a credential. A made-up other key in the same spawn.env is still a value (the list stays fail-closed).
SETTING, OTHER = "synthetic-engine-0003", "synthetic-other-setting-0004"
setup(keep=KEEP_VALUE)
env_file = os.path.join(home, ".local/share/spawn-rsi/spawn.env")
os.makedirs(os.path.dirname(env_file), exist_ok=True)
with open(env_file, "w") as f:
    f.write("SPAWN_WORKSPACE_BACKEND=" + SETTING + "\nSPAWN_SYNTHETIC_OTHER=" + OTHER + "\n")
vals = sv.read(home, root)[0]
case("SPAWN_WORKSPACE_BACKEND's value is a setting, not a value; another key's value in spawn.env still is",
     SETTING not in vals and OTHER in vals)

rows = {}
for line in open(manifest):
    if line.strip() and not line.lstrip().startswith("#"):
        f = [x.strip() for x in line.split("|")]
        rows[f[0]] = f[4]
case("credentials.manifest agrees with KEEP: each id, and its legacy_file as ~/<KEEP's file>",
     rows == {k: "~/" + rel if rel else "-" for k, rel in sv.KEEP.items()})
print(f"{fails} failed (secret-values)")
sys.exit(1 if fails else 0)
PY

emitter=$here/emit-locations.py
if [ -f "$emitter" ]; then
  emit_out=$(python3 -I -B "$emitter" --home "$scratch/home" --root "$scratch/root" 2>&1) || {
    echo "FAIL emit-locations.py exited non-zero"
    fails=$((fails + 1))
  }
  python3 -I -B - "$emit_out" <<'PY' || fails=$((fails + 1))
import json, sys

doc = json.loads(sys.argv[1])
assert "sources" in doc and "entries" in doc and "accepted_paths" in doc
assert "watch" in doc and "probe" in doc
assert "synthetic-keep-value-0001" not in sys.argv[1]
assert "synthetic-plain-value-0002" not in sys.argv[1]
print("ok   emit-locations.py prints metadata/spans JSON without values")
PY
else
  echo "FAIL emit-locations.py missing at $emitter"
  fails=$((fails + 1))
fi

echo "$fails failed"
[ "$fails" -eq 0 ]
