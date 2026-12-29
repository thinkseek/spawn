#!/usr/bin/env bash
# End-to-end tests for `spawn backup restore-drill` against a local fake R2 and throwaway PG DB.
set -euo pipefail
umask 077

repo=$(git rev-parse --show-toplevel 2>/dev/null || (cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P))
PROG=test-restore-drill
# shellcheck source=deploy/backup/lib.sh
. "$repo/deploy/backup/lib.sh"
# shellcheck source=deploy/test-common.sh
. "$repo/deploy/test-common.sh"

spawn_bin=${SPAWN_BIN:-${CARGO_TARGET_DIR:-$repo/target}/debug/spawn}
[ -x "$spawn_bin" ] || die "no spawn build at $spawn_bin"
need_tools git gpg python3 curl psql tar
test_url_file=${SPAWN_RESTORE_DRILL_TEST_URL_FILE:-$HOME/.config/spawn/test-database.url}
[ -f "$test_url_file" ] || die "no $test_url_file"
test_url=$(cat "$test_url_file")
case $test_url in *:15433/*) die "test URL names live port 15433" ;; esac
db=spawn_restore_drill_test_$$; db_url=${test_url%/*}/$db

real_home=$(cd "$(getent passwd "$(id -u)" | cut -d: -f6)" && pwd -P)
scratch=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/spawn-restore-drill-test.XXXXXX")" && pwd -P)
fake_home=$scratch/home; mkdir -m 700 "$fake_home"
server_pid=""
cleanup() {
  [ -z "$server_pid" ] || { kill "$server_pid" 2>/dev/null || true; wait "$server_pid" 2>/dev/null || true; }
  with_db "$test_url" psql -XAtq -c "DROP DATABASE IF EXISTS $db WITH (FORCE)" >/dev/null 2>&1 || true
  rm_tree "$scratch"
}
trap cleanup EXIT

export HOME=$fake_home XDG_CACHE_HOME=$fake_home/.cache XDG_CONFIG_HOME=$fake_home/.config \
  XDG_DATA_HOME=$fake_home/.local/share XDG_RUNTIME_DIR=$scratch/run GNUPGHOME=$fake_home/.gnupg
unset SPAWN_LIVE
mkdir -m 700 "$XDG_RUNTIME_DIR" "$GNUPGHOME"
guard_scratch_home "$scratch" "$real_home" HOME XDG_CONFIG_HOME
with_db "$test_url" psql -XAtq -v ON_ERROR_STOP=1 -c "CREATE DATABASE $db" >/dev/null

bucket_dir=$scratch/r2; mkdir -p "$bucket_dir/drill-bucket" "$scratch/bin"
cat >"$scratch/bin/fake-r2.py" <<'PY'
import hashlib, http.server, json, os, sys, urllib.parse
from xml.sax.saxutils import escape
ROOT = sys.argv[1]
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *_): pass
    def split(self):
        u = urllib.parse.urlsplit(self.path)
        p = urllib.parse.unquote(u.path).lstrip("/").split("/", 1)
        return p[0], (p[1] if len(p) > 1 else ""), urllib.parse.parse_qs(u.query)
    def fp(self, b, k):
        p = os.path.realpath(os.path.join(ROOT, b, k))
        if not p.startswith(os.path.realpath(os.path.join(ROOT, b)) + os.sep): raise ValueError(k)
        return p
    def ans(self, st, body=b"", hdrs=()):
        self.send_response(st)
        for k, v in hdrs: self.send_header(k, v)
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_PUT(self):
        b, k, _ = self.split(); body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        p = self.fp(b, k); os.makedirs(os.path.dirname(p), exist_ok=True); open(p, "wb").write(body)
        json.dump({k.lower(): v for k, v in self.headers.items() if k.lower().startswith("x-amz-meta-")}, open(p + ".meta", "w"))
        self.ans(200, hdrs=[("ETag", f'"{hashlib.md5(body).hexdigest()}"')])
    def do_GET(self):
        b, k, q = self.split()
        if k == "" and "list-type" in q:
            base = os.path.join(ROOT, b)
            rows = [(os.path.relpath(os.path.join(d, n), base), os.path.getsize(os.path.join(d, n)))
                    for d, _, ns in os.walk(base) for n in ns if not n.endswith(".meta")]
            xml = "<ListBucketResult><IsTruncated>false</IsTruncated>" + "".join(
                f"<Contents><Key>{escape(x)}</Key><Size>{s}</Size></Contents>" for x, s in sorted(rows)) + "</ListBucketResult>"
            return self.ans(200, xml.encode())
        p = self.fp(b, k)
        if not os.path.isfile(p): return self.ans(404, b"<Error><Code>NoSuchKey</Code></Error>")
        hdrs = list(json.load(open(p + ".meta")).items()) if os.path.exists(p + ".meta") else []
        self.ans(200, open(p, "rb").read(), hdrs)
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
open(sys.argv[2], "w").write(str(srv.server_address[1])); srv.serve_forever()
PY
python3 -I "$scratch/bin/fake-r2.py" "$bucket_dir" "$scratch/port" &
server_pid=$!
for _ in $(seq 50); do [ -s "$scratch/port" ] && break; sleep 0.1; done
[ -s "$scratch/port" ] || die "fake R2 did not start"

mkdir -m 700 -p "$fake_home/.config/spawn"
passphrase="drill-passphrase-$RANDOM$RANDOM-not-printed"
printf '%s\n' "$passphrase" >"$fake_home/.config/spawn/backup.key"
printf 'SPAWN_R2_ENDPOINT=http://127.0.0.1:%s\nSPAWN_R2_BUCKET=drill-bucket\nSPAWN_R2_ACCESS_KEY_ID=test-access\nSPAWN_R2_SECRET_ACCESS_KEY=test-secret\n' "$(cat "$scratch/port")" >"$fake_home/.config/spawn/r2.env"
printf 'SPAWN_DATABASE_URL=%q\n' "$db_url" >"$scratch/spawn.env"
chmod 600 "$fake_home/.config/spawn/backup.key" "$fake_home/.config/spawn/r2.env" "$scratch/spawn.env"
spawn_run() { guard_scratch_home "$scratch" "$real_home" HOME; (set -a && . "$scratch/spawn.env" && set +a && "$spawn_bin" "$@"); }
spawn_run init-db >/dev/null

ws=$scratch/ws archive=$ws/.transcripts work=$scratch/work src=$scratch/missions/spawn.git empty=$scratch/missions/empty.git
mkdir -p "$archive/agent_a" "$archive/agent_b" "$scratch/drills"
printf '{"n":1}\n' >"$archive/agent_a/one.jsonl"; printf '{"n":1}\n{"n":2}\n' >"$archive/agent_b/two.jsonl"
git init -q -b main "$work"; git init -q --bare -b main "$src"; git init -q --bare -b main "$empty"
commit() { echo "$1" >>"$work/value"; git -C "$work" add -A; git -C "$work" -c user.name=t -c user.email=t@l commit -qm "$1"; git -C "$work" push -q "$src" HEAD:refs/heads/main; }
commit first; git -C "$work" push -q "$src" HEAD:refs/heads/side
spawn_run mission add --text "drill: spawn" --source "$src" >/dev/null
spawn_run mission add --text "drill: empty" --source "$empty" >/dev/null

out=$scratch/out
spawn_run backup bundle --root "$ws" >"$out" 2>&1; assert_grep "full bundle" "spawn backup bundle: full" "$out"
sleep 1.2
printf '{"n":2}\n' >>"$archive/agent_a/one.jsonl"; printf '{"n":1}\n' >"$archive/agent_b/three.jsonl"
commit second; git -C "$work" tag v1; git -C "$work" push -q "$src" refs/tags/v1
spawn_run backup bundle --root "$ws" >"$out" 2>&1; assert_grep "incremental bundle" "spawn backup bundle: incremental" "$out"
sleep 1.2
printf '{"n":3}\n' >>"$archive/agent_a/one.jsonl"; printf '{"n":1}\n' >"$archive/agent_b/four.jsonl"
commit third; git -C "$work" push -q "$src" HEAD:refs/heads/after; git -C "$src" update-ref -d refs/heads/side

drill() { status=0; spawn_run backup restore-drill --root "$ws" "$@" >"$out" 2>&1 || status=$?; cat "$out" >>"$scratch/all.out"; }
drills_left() { find "$scratch/drills" -mindepth 1 -maxdepth 1 | wc -l; }
live_state() { find "$ws" "$scratch/missions" -printf '%p %s %m %T@\n' | LC_ALL=C sort | sha256sum; }

# 1. Happy path chain restore
before=$(live_state); drill --into "$scratch/drills"
assert_eq "drill passes rc=0" "$status" "0"
assert_eq "live untouched" "$(live_state)" "$before"
assert_grep "chain & passed" "restore-drill: passed: bundle" "$out"
assert_eq "no scratch left" "$(drills_left)" "0"

# 2. --into safety guards
mkdir -p "$fake_home/drills"; ln -s "$fake_home" "$scratch/into-home"
for row in "$fake_home/drills|under \$HOME" "$ws|under the workspace root" "$scratch/into-home|under \$HOME" "drills|is not an absolute path"; do
  drill --into "${row%%|*}"; assert_eq "--into ${row%%|*} rc=2" "$status" "2"; assert_grep "--into msg" "${row#*|}" "$out"
done

# 3. Mismatches fail, restore passes again
cp "$archive/agent_b/two.jsonl" "$scratch/two.saved"; printf '{"n":9}\n{"n":2}\n' >"$archive/agent_b/two.jsonl"
main_before=$(git -C "$src" rev-parse refs/heads/main)
orphan=$(git -C "$src" -c user.name=t -c user.email=t@l commit-tree -m orphan "$(git -C "$src" mktree </dev/null)")
git -C "$src" update-ref refs/heads/main "$orphan"
drill --into "$scratch/drills"
assert_eq "mismatches exit 1" "$status" "1"
assert_grep "reports 2 mismatches" "restore-drill: FAILED: 2 mismatch(es) older than bundle" "$out"
cp "$scratch/two.saved" "$archive/agent_b/two.jsonl"; git -C "$src" update-ref refs/heads/main "$main_before"
drill --into "$scratch/drills"; assert_eq "restored passes rc=0" "$status" "0"

# 4. --keep & 5. corrupted bundle & passphrase redaction
drill --into "$scratch/drills" --keep
kept=$(sed -n 's/^restore-drill: kept //p' "$out")
check "--keep leaves mode-700 dir with transcripts" bash -c '[ -d "$1" ] && [ "$(stat -c %a "$1")" = 700 ] && [ -f "$1/transcripts/agent_a/one.jsonl" ]' _ "$kept"
rm_tree "$kept"

stored=$(find "$bucket_dir/drill-bucket/bundles/incr" -type f ! -name '*.meta' | head -1)
printf 'x' | dd of="$stored" bs=1 seek=100 conv=notrunc status=none
drill --into "$scratch/drills"
assert_eq "corrupt bundle exits 1" "$status" "1"
assert_grep "cannot be restored" "restore-drill: FAILED: the backup cannot be restored" "$out"
assert_not_grep "passphrase never printed" "$passphrase" "$scratch/all.out"

finish_suite "restore-drill"
