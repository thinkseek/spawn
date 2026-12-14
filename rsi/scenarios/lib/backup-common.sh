#!/bin/sh
# Shared POSIX sh helpers for backup, R2 stand-in, and restore scenarios.
# Sourced after blackbox-common.sh; safe under caller's `set -eu`.

bb_backup_world() {
    bb_world_tag=$1
    for name in SPAWN_R2_ENDPOINT SPAWN_R2_BUCKET SPAWN_R2_ACCESS_KEY_ID SPAWN_R2_SECRET_ACCESS_KEY \
        SPAWN_R2_ENV_FILE SPAWN_BACKUP_KEY_FILE SPAWN_BACKUP_DRILL_DATABASE_URL SPAWN_BACKUP_R2_BUDGET_MB \
        SPAWN_BACKUP_R2_ALERT_MB SPAWN_BACKUP_R2_LIMIT_MB SPAWN_BACKUP_TRANSCRIPT_DAYS \
        SPAWN_BACKUP_PG_BIN SPAWN_BACKUP_DUMP_COMPRESS SPAWN_ENV_FILE SPAWN_BACKUP_DIR XDG_CONFIG_HOME \
        SPAWN_WORKSPACE_ROOT SPAWN_GIT_REPO; do
        unset "$name" 2>/dev/null || true
    done
    HOME=$WORK/home
    mkdir -p "$HOME/.config/spawn"
    export HOME
    bb_scenario_git_config
    mkdir -m 700 "$GNUPGHOME"
    umask 077
    od -An -N32 -tx1 /dev/urandom | tr -d ' \n' >"$WORK/backup.key"
    passphrase=$(cat "$WORK/backup.key")
    r2_secret=$(od -An -N20 -tx1 /dev/urandom | tr -d ' \n')
    printf '%s' "$r2_secret" >"$WORK/r2.secret"
    access_key="bb$bb_world_tag$(od -An -N6 -tx1 /dev/urandom | tr -d ' \n')"
}

bb_backup_four_sources() {
    src_spawn=$WORK/spawn.git
    src_other=$WORK/other.git
    src_empty=$WORK/empty.git
    src_tag=$WORK/tag.git
    git init -q --initial-branch=main "$WORK/seed"
    printf 'spawn\n' >"$WORK/seed/README.md"
    mkdir -p "$WORK/seed/crates"
    printf 'fn main() {}\n' >"$WORK/seed/crates/main.rs"
    git -C "$WORK/seed" add -A
    git -C "$WORK/seed" commit -qm base
    git init -q --bare --initial-branch=main "$src_spawn"
    git -C "$WORK/seed" push -q "$src_spawn" main:main
    git -C "$WORK/seed" checkout -q -b work
    printf 'the agent work, checkpointed\n' >"$WORK/seed/work.txt"
    git -C "$WORK/seed" add -A
    git -C "$WORK/seed" commit -qm "spawn checkpoint exec_7"
    git -C "$WORK/seed" push -q "$src_spawn" work:refs/heads/spawn/agent_worker_objective_7
    seed2_head=$(bb_git_bare_repo "$src_other" "$WORK/seed2" README.md other)
    remote_ref=refs/remotes/github/main
    git --git-dir="$src_other" update-ref "$remote_ref" "$seed2_head"
    git init -q --bare --initial-branch=main "$src_empty"
    git init -q --bare --initial-branch=main "$src_tag"
    git -C "$WORK/seed2" push -q "$src_tag" main:main
    git --git-dir="$src_tag" update-ref refs/heads/scratch "$seed2_head"
}

bb_r2_stand_in() {
    bucket=spawn-bb
    umask 022
    mkdir -p "$R2"
    cat >"$WORK/r2.py" <<'PY'
"""Local SigV4 S3/R2 stand-in for backup scenarios."""
import datetime, hashlib, hmac, json, os, sys, urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

root, bucket, access_key = sys.argv[1], sys.argv[2], sys.argv[3]
secret = open(sys.argv[4]).read().strip()
objects = os.path.join(root, "objects")
os.makedirs(objects, exist_ok=True)
LOCKED = ("postgres/", "bundles/")
PAGE = 4
UNRESERVED = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.~"


def enc(text, slash):
    safe = UNRESERVED + ("/" if slash else "")
    return "".join(c if c in safe else "".join("%%%02X" % b for b in c.encode()) for c in text)


def path_of(key):
    return os.path.join(objects, key.encode().hex())


def log(handler, key, status, why=""):
    with open(os.path.join(root, "requests.log"), "a") as out:
        out.write("%s %s %d %s\n" % (handler.command, key, status, why))


def hm(key, msg):
    return hmac.new(key, msg.encode(), hashlib.sha256).digest()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *_args): pass

    def reply(self, status, body=b"", headers=(), key="-", why=""):
        log(self, key, status, why)
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def error(self, status, code, key, why=""):
        body = ('<?xml version="1.0" encoding="UTF-8"?><Error><Code>%s</Code><Message>%s</Message></Error>'
                % (code, why or code)).encode()
        self.reply(status, body, [("Content-Type", "application/xml")], key, code + (": " + why if why else ""))

    def body(self):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            data = b""
            while True:
                size = int(self.rfile.readline().split(b";")[0].strip(), 16)
                if size == 0:
                    self.rfile.readline()
                    return data
                data += self.rfile.read(size)
                self.rfile.readline()
        return self.rfile.read(int(self.headers.get("Content-Length") or 0))

    def signed(self, payload):
        auth = self.headers.get("Authorization", "")
        if not auth.startswith("AWS4-HMAC-SHA256 "):
            return "no AWS4-HMAC-SHA256 Authorization"
        fields = dict(p.strip().partition("=")[::2] for p in auth[17:].split(","))
        credential = fields.get("Credential", "").split("/")
        if len(credential) != 5 or credential[0] != access_key or credential[3] != "s3" \
                or credential[2] not in ("auto", "us-east-1") or credential[4] != "aws4_request":
            return "credential scope %s" % "/".join(credential[1:])
        amzdate = self.headers.get("x-amz-date", "")
        try:
            when = datetime.datetime.strptime(amzdate, "%Y%m%dT%H%M%SZ").replace(tzinfo=datetime.timezone.utc)
        except ValueError:
            return "no x-amz-date"
        if abs((datetime.datetime.now(datetime.timezone.utc) - when).total_seconds()) > 900 \
                or not amzdate.startswith(credential[1]):
            return "x-amz-date out of range"
        signed_headers = fields.get("SignedHeaders", "")
        names = signed_headers.split(";")
        if "host" not in names:
            return "host is not signed"
        canonical_headers = ""
        for name in names:
            value = self.headers.get(name)
            if value is None:
                return "signed header %s missing" % name
            canonical_headers += "%s:%s\n" % (name, " ".join(value.strip().split()))
        hashed = self.headers.get("x-amz-content-sha256")
        if hashed is None:
            hashed = hashlib.sha256(payload).hexdigest()
        elif hashed != "UNSIGNED-PAYLOAD" and hashed != hashlib.sha256(payload).hexdigest():
            return "x-amz-content-sha256 is not the body's"
        raw_path, _, raw_query = self.path.partition("?")
        uri = enc(urllib.parse.unquote(raw_path), True)
        pairs = sorted((enc(k, False), enc(v, False))
                       for k, v in urllib.parse.parse_qsl(raw_query, keep_blank_values=True))
        query = "&".join("%s=%s" % pair for pair in pairs)
        request = "\n".join([self.command, uri, query, canonical_headers, signed_headers, hashed])
        scope = "/".join(credential[1:])
        to_sign = "\n".join(["AWS4-HMAC-SHA256", amzdate, scope,
                             hashlib.sha256(request.encode()).hexdigest()])
        key = hm(("AWS4" + secret).encode(), credential[1])
        for part in credential[2:]:
            key = hm(key, part)
        signature = hmac.new(key, to_sign.encode(), hashlib.sha256).hexdigest()
        return None if hmac.compare_digest(signature, fields.get("Signature", "")) else "signature"

    def target(self):
        raw_path, _, raw_query = self.path.partition("?")
        path = urllib.parse.unquote(raw_path)
        query = dict(urllib.parse.parse_qsl(raw_query, keep_blank_values=True))
        prefix = "/" + bucket
        if path in (prefix, prefix + "/"):
            return "", query
        if path.startswith(prefix + "/"):
            return path[len(prefix) + 1:], query
        return None, query

    def handle_any(self):
        payload = self.body() if self.command == "PUT" else b""
        key, query = self.target()
        shown = key if key else "?" + urllib.parse.urlencode(sorted(query.items()))
        why = self.signed(payload)
        if why:
            return self.error(403, "SignatureDoesNotMatch", shown, why)
        if key is None:
            return self.error(404, "NoSuchBucket", shown)
        if key == "":
            if self.command == "GET" and query.get("list-type") == "2":
                return self.listing(query, shown)
            return self.error(400, "InvalidRequest", shown)
        file = path_of(key)
        if self.command == "PUT":
            if os.path.exists(file) and key.startswith(LOCKED):
                return self.error(409, "ObjectLockedByBucketPolicy", key)
            meta = {k.lower(): v for k, v in self.headers.items() if k.lower().startswith("x-amz-meta-")}
            etag = hashlib.md5(payload).hexdigest()
            with open(file + ".part", "wb") as out:
                out.write(payload)
            os.replace(file + ".part", file)
            info = {"key": key, "etag": etag, "size": len(payload), "meta": meta,
                    "modified": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"}
            with open(file + ".json.part", "w") as out:
                json.dump(info, out)
            os.replace(file + ".json.part", file + ".json")
            return self.reply(200, b"", [("ETag", '"%s"' % etag)], key)
        if self.command == "DELETE":
            return self.error(409, "ObjectLockedByBucketPolicy", key, "delete")
        if self.command in ("GET", "HEAD"):
            if not os.path.exists(file + ".json"):
                return self.error(404, "NoSuchKey", key)
            info = json.load(open(file + ".json"))
            data = open(file, "rb").read()
            lm = datetime.datetime.strptime(info["modified"], "%Y-%m-%dT%H:%M:%S.%fZ").strftime("%a, %d %b %Y %H:%M:%S GMT")
            headers = [("ETag", '"%s"' % info["etag"]), ("Content-Type", "application/octet-stream"), ("Last-Modified", lm)]
            headers += sorted(info["meta"].items())
            return self.reply(200, data, headers, key)
        return self.error(405, "MethodNotAllowed", shown)

    def listing(self, query, shown):
        prefix = query.get("prefix", "")
        infos = [json.load(open(os.path.join(objects, n))) for n in os.listdir(objects) if n.endswith(".json")]
        infos = sorted((i for i in infos if i["key"].startswith(prefix)), key=lambda i: i["key"])
        after = query.get("continuation-token") or ""
        after = bytes.fromhex(after).decode() if after else query.get("start-after", "")
        infos = [i for i in infos if i["key"] > after]
        try:
            limit = max(1, min(int(query.get("max-keys", "1000")), 1000, PAGE))
        except ValueError:
            return self.error(400, "InvalidArgument", shown, "max-keys")
        page, more = infos[:limit], len(infos) > limit
        parts = ['<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">',
                 "<Name>%s</Name><Prefix>%s</Prefix><KeyCount>%d</KeyCount><MaxKeys>%d</MaxKeys><IsTruncated>%s</IsTruncated>"
                 % (bucket, prefix, len(page), limit, "true" if more else "false")]
        if more:
            parts.append("<NextContinuationToken>%s</NextContinuationToken>" % page[-1]["key"].encode().hex())
        for info in page:
            parts.append("<Contents><Key>%s</Key><LastModified>%s</LastModified><ETag>&quot;%s&quot;</ETag>"
                         "<Size>%d</Size><StorageClass>STANDARD</StorageClass></Contents>"
                         % (info["key"], info["modified"], info["etag"], info["size"]))
        parts.append("</ListBucketResult>")
        self.reply(200, "".join(parts).encode(), [("Content-Type", "application/xml")], shown)

    do_GET = do_PUT = do_HEAD = do_DELETE = do_POST = handle_any


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(os.path.join(root, "port.part"), "w") as out:
    out.write(str(server.server_address[1]))
os.replace(os.path.join(root, "port.part"), os.path.join(root, "port"))
server.serve_forever()
PY
    : >"$R2/requests.log"
    python3 -I "$WORK/r2.py" "$R2" "$bucket" "$access_key" "$WORK/r2.secret" 2>"$R2/err" &
    r2_pid=$!
    r2_endpoint="http://127.0.0.1:$(bb_wait_port_file "$R2/port" "the R2 stand-in" 100 "$r2_pid")"
    umask 077
    cat >"$WORK/r2.env" <<EOF
SPAWN_R2_ENDPOINT=$r2_endpoint
SPAWN_R2_BUCKET=$bucket
SPAWN_R2_ACCESS_KEY_ID=$access_key
SPAWN_R2_SECRET_ACCESS_KEY=$r2_secret
EOF
    umask 022
}

bb_backup_transcript_lines() { # <start> <end> <type> <uuid-prefix> <content-fmt>
    awk -v s="$1" -v e="$2" -v t="$3" -v u="$4" -v c="$5" 'BEGIN {
        for (i = s; i <= e; i++)
            printf "{\"type\":\"%s\",\"uuid\":\"%s-%d\",\"message\":{\"role\":\"%s\",\"content\":%s}}\n",
                t, u, i, t, sprintf(c, i, i * 7)
    }'
}

bb_backup_transcript_archive() {
    archive=$SPAWN_WORKSPACE_ROOT/.transcripts
    mkdir -p "$archive/agent_supervisor" "$archive/agent_worker_objective_7" "$archive/agent_worker_objective_3"
    bb_backup_transcript_lines 1 1500 assistant s \
        '[{"type":"text","text":"step %d: I read the fleet and the missions, and nothing needs a person"}]' \
        >"$archive/agent_supervisor/0b7e3c52-5d1e-4c1a-9a36-1f0c6f2d0001.jsonl"
    bb_backup_transcript_lines 1 400 user w \
        '[{"type":"tool_result","tool_use_id":"toolu_%d","content":"ok %d"}]' \
        >"$archive/agent_worker_objective_7/5f2a9e10-7c44-4b8e-8f00-2a4e9d3c0002.jsonl"
    old_transcript=agent_worker_objective_3/3e8b1f20-4a6c-4d2e-9b70-6c1a2f8e0004.jsonl
    bb_backup_transcript_lines 1 50 user o '"an old session, line %d"' >"$archive/$old_transcript"
    touch -d '20 days ago' "$archive/$old_transcript"
}

bb_backup_add_missions() { # <tag> <from> <to>
    bb_am_tag=$1
    bb_am_i=$2
    while [ "$bb_am_i" -le "$3" ]; do
        if [ $((bb_am_i % 2)) -eq 0 ]; then bb_am_src=$src_spawn; else bb_am_src=$src_other; fi
        capture "$SPAWN_BIN" mission add --source "$bb_am_src" \
            --text "$bb_am_tag mission $bb_am_i: back the fleet's record up off this host, every hour, and prove it restores"
        [ "$status" -eq 0 ] || harness "mission add failed: $(err)"
        bb_am_i=$((bb_am_i + 1))
    done
}

bb_init_backup_world() { # <label> <db_prefix> <world_tag> <ws_mode: work|home>
    bb_ibw_label=$1
    bb_ibw_db=$2
    bb_ibw_tag=$3
    bb_ibw_ws=$4
    bb_scenario_bootstrap "$bb_ibw_label" "$bb_ibw_db" --no-runtime-dir \
        psql pg_dump pg_restore gpg git jq od sha256sum python3 tar gzip awk sed cmp
    bb_scenario_xdg_dirs "$WORK"
    db_password=${PGPASSWORD-}
    r2_pid=""
    serve_pid=""
    R2=$WORK/r2
    GNUPGHOME=$WORK/gnupg
    export GNUPGHOME
    finish() { bb_backup_finish $? "$bb_ibw_label"; }
    trap finish EXIT
    trap 'exit 130' INT TERM
    bb_scenario_database_create
    # shellcheck source=scripts/blackbox/assertions.sh
    . "$controller/scripts/blackbox/assertions.sh"
    bb_scenario_install_db_fail
    bb_backup_world "$bb_ibw_tag"
    bb_r2_stand_in
    bb_backup_four_sources
    if [ "$bb_ibw_ws" = home ]; then
        live_dir=$HOME/.local/share/spawn-rsi
        SPAWN_WORKSPACE_ROOT=$live_dir/ws
    else
        SPAWN_WORKSPACE_ROOT=$WORK/ws
    fi
    bb_backup_transcript_archive
    SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
    SPAWN_R2_ENV_FILE=$WORK/r2.env
    SPAWN_BACKUP_KEY_FILE=$WORK/backup.key
    export SPAWN_DATABASE_URL SPAWN_WORKSPACE_ROOT SPAWN_R2_ENV_FILE SPAWN_BACKUP_KEY_FILE
    bb_scenario_init_db
}

q() { scalar "$1"; }
now_ms() { echo $(($(date +%s%N) / 1000000)); }
records() {
    sql "select e.id || '|' || (e.kind -> 'detail' -> 'record')::text from spawn_events e
          where e.session_id = 'session_control' and e.event_name = 'control.recorded'
            and e.kind -> 'detail' -> 'record' ->> 'type' = '$1' order by e.id"
}
newest() { records "$1" | tail -n 1; }
count_records() { records "$1" | grep -c . || true; }
field() { printf '%s' "$1" | cut -d'|' -f2- | jq -r "$2"; }
event_of() { printf '%s' "$1" | cut -d'|' -f1; }
others() {
    q "select count(*) || ' ' || coalesce(max(id), 0) from spawn_events
        where coalesce(kind -> 'detail' -> 'record' ->> 'type', '') not like 'backup.%'"
}
events_now() { q "select count(*) || ' ' || coalesce(max(id), 0) from spawn_events"; }
object() { echo "$R2/objects/$(printf '%s' "$1" | od -An -tx1 | tr -d ' \n')"; }
has_object() { [ -f "$(object "$1").json" ]; }
meta() { jq -r --arg h "$2" '.meta[$h] // empty' "$(object "$1").json"; }
held() {
    set -- "$R2"/objects/*.json
    if [ -f "$1" ]; then jq -s 'map(.size) | add' "$@"; else echo 0; fi
}
log_lines() { wc -l <"$R2/requests.log" | tr -d ' '; }
requests_since() { tail -n "+$(($1 + 1))" "$R2/requests.log"; }
decrypt() {
    gpg --batch --quiet --no-tty --pinentry-mode loopback --no-symkey-cache \
        --passphrase-file "$SPAWN_BACKUP_KEY_FILE" -o "$2" -d "$1" 2>"$WORK/gpg.err"
}
sha() { sha256sum <"$1" | cut -d' ' -f1; }
size() { wc -c <"$1" | tr -d ' '; }
dump_events() {
    pg_restore -a -t spawn_events -f - "$1" | awk '
        /^COPY [a-z_."]*spawn_events / {
            on = 1; col = 0
            line = $0; sub(/^[^(]*\(/, "", line); sub(/\).*$/, "", line)
            n = split(line, names, /, */)
            for (i = 1; i <= n; i++) if (names[i] == "id") col = i
            next
        }
        on && /^\\\.$/ { on = 0; next }
        on { rows++; split($0, f, "\t"); if (f[col] + 0 > max) max = f[col] + 0 }
        END { print rows + 0, max + 0 }'
}
backup() {
    verb=$1
    shift
    started=$(now_ms)
    capture sh -c 'b=$1 v=$2; shift 2; for s in "$@"; do export "$s"; done; exec "$b" backup "$v"' sh "$SPAWN_BIN" "$verb" "$@"
    took=$(($(now_ms) - started))
    cat "$WORK/out.txt" "$WORK/err.txt" >>"$WORK/backup.log"
}
secrets_leaked() {
    for secret in "$passphrase" "$r2_secret"; do
        if grep -qF -- "$secret" "$WORK/backup.log" 2>/dev/null; then echo "the command's output"; return; fi
        if [ "$(q "select count(*) from spawn_events where kind::text like '%$secret%'")" != 0 ] ||
            [ "$(q "select count(*) from spawn_commands where action::text like '%$secret%'")" != 0 ]; then
            echo "the database"
            return
        fi
    done
}
db_exists() { [ "$(psql -d postgres -tA -c "select count(*) from pg_database where datname = '$1'")" != 0 ]; }

cleanup() {
    bb_scenario_kill_pid "${serve_pid-}"
    bb_scenario_kill_pid "${r2_pid-}"
    bb_scenario_kill_pid "${r2s_pid-}"
    if command -v gpgconf >/dev/null 2>&1 && [ -d "$GNUPGHOME" ]; then
        gpgconf --homedir "$GNUPGHOME" --kill gpg-agent >/dev/null 2>&1 || true
        gpgconf --homedir "$GNUPGHOME" --remove-socketdir >/dev/null 2>&1 || true
    fi
    if [ -n "$database_made" ]; then
        for left in $(psql -d "$SPAWN_DB_NAME" -tA -c "select distinct e.kind -> 'detail' -> 'record' ->> 'database'
                from spawn_events e where e.session_id = 'session_control'
                 and e.kind -> 'detail' -> 'record' ->> 'type' = 'backup.verified'" 2>/dev/null); do
            case "$left" in
            *"$run"*) sh "$controller/scripts/blackbox/scenario-db.sh" drop "$left" >/dev/null 2>&1 || true ;;
            esac
        done
        sh "$controller/scripts/blackbox/scenario-db.sh" drop "$SPAWN_DB_NAME" >/dev/null 2>&1 || true
    fi
    bb_rm_tree "$WORK"
}

bb_backup_stage_units() {
    tree=$(pwd)
    units=$tree/deploy/systemd
    [ -f "$units/spawn-backup-bundle.service" ] ||
        harness "no deploy/systemd/spawn-backup-bundle.service under $tree"
    mkdir -p "$live_dir/bin"
    ln -s "$SPAWN_BIN" "$live_dir/bin/spawn"
    umask 077
    printf 'SPAWN_DATABASE_URL=%s\nSPAWN_R2_ENV_FILE=%s\nSPAWN_BACKUP_KEY_FILE=%s\n' \
        "$SPAWN_DATABASE_URL" "$SPAWN_R2_ENV_FILE" "$SPAWN_BACKUP_KEY_FILE" >"$live_dir/spawn.env"
    umask 022
}

bb_backup_unit_run() { # <unit_file> [args...]
    ur_file=$1
    shift
    ur_exec=$(sed -n 's/^ExecStart=//p' "$ur_file" | head -n 1 | sed "s#%h#$HOME#g")
    ur_envfile=$(sed -n 's/^EnvironmentFile=//p' "$ur_file" | head -n 1 | sed "s#%h#$HOME#g")
    [ -n "$ur_exec" ] && [ -n "$ur_envfile" ] || return 3
    sed -n 's/^Environment=//p' "$ur_file" | sed "s#%h#$HOME#g" |
        sed '/^SPAWN_BACKUP_SYNC_DIR=/d' >"$WORK/unit.environment"
    (
        ur_caller_path=$PATH
        for ur_name in $(env | sed -n 's/^\(SPAWN_[A-Za-z0-9_]*\)=.*/\1/p; s/^\(PG[A-Z]*\)=.*/\1/p'); do
            unset "$ur_name"
        done
        unset GIT_CONFIG_GLOBAL
        set -a
        # shellcheck disable=SC1090
        . "$ur_envfile"
        set +a
        while read -r ur_line; do
            for ur_setting in $ur_line; do export "$ur_setting"; done
        done <"$WORK/unit.environment"
        PATH="$live_dir/bin:${ur_caller_path:+$ur_caller_path:}$PATH"
        export PATH
        # shellcheck disable=SC2086
        exec $ur_exec "$@"
    )
}

bb_backup_snapshot() { # <root1> [root2...]
    for bb_bs_root in "$@"; do
        find "$bb_bs_root" -type f | LC_ALL=C sort | while read -r bb_bs_file; do
            printf '%s %s %s\n' "$bb_bs_file" "$(size "$bb_bs_file")" "$(sha "$bb_bs_file")"
        done
    done
}

bb_backup_drill_only() { # <log> [args...]
    bb_do_log=$1
    shift
    mkdir -p "$WORK/drills"
    capture "$SPAWN_BIN" backup restore-drill --into "$WORK/drills" "$@"
    cat "$WORK/out.txt" "$WORK/err.txt" >"$bb_do_log"
    cat "$bb_do_log" >>"$WORK/backup.log"
}

bb_backup_drilled_count() {
    q "select count(*) from spawn_events where session_id = 'session_control'
        and kind -> 'detail' -> 'record' ->> 'type' like 'backup.drilled.%'"
}

bb_backup_unpack_bundle() { # <key> <dest_dir> [label]
    bb_ub_stored=$(object "$1")
    rm -f "$WORK/bundle.raw" "$WORK/bundle.tar"
    decrypt "$bb_ub_stored" "$WORK/bundle.raw" || return 1
    bb_ub_magic=$(head -c 4 "$WORK/bundle.raw" | od -An -tx1 | tr -d ' \n')
    case "$bb_ub_magic" in
    1f8b*) gzip -dc <"$WORK/bundle.raw" >"$WORK/bundle.tar" ;;
    28b52ffd)
        command -v zstd >/dev/null 2>&1 || harness "the bundle is zstd-compressed and zstd is not installed"
        zstd -q -dc <"$WORK/bundle.raw" >"$WORK/bundle.tar"
        ;;
    *) cp "$WORK/bundle.raw" "$WORK/bundle.tar" ;;
    esac
    mkdir -p "$2"
    tar -xf "$WORK/bundle.tar" -C "$2" 2>"$WORK/tar.err" ||
        fail "${3:-(3)} the bundle $1 decrypts to no tar archive (magic $bb_ub_magic): $(head -c 200 "$WORK/tar.err")"
}

bb_backup_heads_of() { git --git-dir="$1" for-each-ref --format='%(objectname) %(refname)' refs/heads refs/tags | sort; }
bb_backup_bundle_heads() { git bundle list-heads "$1" 2>/dev/null | awk '$2 != "HEAD"' | sort; }

bb_backup_finish() {
    bb_finish_rc=$1
    bb_finish_label=$2
    trap - EXIT
    set +e
    if [ "$bb_finish_rc" -ne 0 ]; then
        if [ -s "$R2/requests.log" ]; then
            echo "$bb_finish_label: the stand-in's last requests:" >&2
            tail -n 12 "$R2/requests.log" >&2
        fi
        if [ -s "$R2/err" ]; then
            echo "$bb_finish_label: the stand-in's errors:" >&2
            tail -n 8 "$R2/err" >&2
        fi
        if [ -n "$database_made" ]; then
            echo "$bb_finish_label: the backup records:" >&2
            psql -d "$SPAWN_DB_NAME" -tA -c "select e.id, left((e.kind -> 'detail' -> 'record')::text, 300)
                from spawn_events e where e.session_id = 'session_control'
                 and e.kind -> 'detail' -> 'record' ->> 'type' like 'backup.%' order by e.id" >&2 2>/dev/null || true
        fi
    fi
    bb_scenario_finish "$bb_finish_rc" "$bb_finish_label"
}
