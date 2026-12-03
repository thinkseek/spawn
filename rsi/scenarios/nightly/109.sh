#!/bin/sh
set -eu
asserted=""
harness(){
echo "109: harness: $*" >&2
exit 2
}
[ -n "${SPAWN_BIN-}" ]&&[ -x "$SPAWN_BIN" ]||harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ]||harness "SPAWN_TEST_DATABASE_URL is required"
controller=$(cd "$(dirname "$0")/../.."&&pwd)
for tool in psql curl od sed grep;do
command -v "$tool" >/dev/null 2>&1||harness "$tool is not installed"
done
WORK=$(mktemp -d)||harness "mktemp failed"
real_home=$(getent passwd "$(id -u)"|cut -d: -f6)
HOME=$WORK/home
mkdir -m 700 "$HOME"
[ -z "$real_home" ]||case $HOME/ in "$real_home"/*)harness "HOME $HOME is in the real home $real_home";esac
export HOME
. "$controller/scripts/pg-url.sh"
pg_url_export "$SPAWN_TEST_DATABASE_URL"||harness "SPAWN_TEST_DATABASE_URL is not a single-host postgres:// URL"
run="$$_$(od -An -N4 -tu4 /dev/urandom|tr -d ' ')"
role="bb_109_$run"
db="bb_109_$run"
pw="bb109-$(od -An -N8 -tx1 /dev/urandom|tr -d ' \n')"
pw2="bb:109\\$(od -An -N4 -tx1 /dev/urandom|tr -d ' \n')"
role_made=""
db_made=""
serve_pid=""
cleanup(){
[ -z "$serve_pid" ]||{
kill "$serve_pid" 2>/dev/null||true
wait "$serve_pid" 2>/dev/null||true
}
[ -z "$db_made" ]||psql -d postgres -qtA -c "drop database if exists $db" >/dev/null 2>&1||true
[ -z "$role_made" ]||psql -d postgres -qtA -c "drop role if exists $role" >/dev/null 2>&1||true
rm -rf "$WORK"
}
finish(){
rc=$?
trap - EXIT
set +e
cleanup
if [ "$rc" -eq 0 ];then exit 0;fi
if [ "$rc" -eq 1 ]&&[ -n "$asserted" ];then exit 1;fi
[ "$rc" -eq 2 ]||echo "109: harness: unexpected exit $rc" >&2
exit 2
}
trap finish EXIT
trap 'exit 130' INT TERM
printf "create role %s login createrole password '%s'\n" "$role" "$pw"|psql -d postgres -qtA -v ON_ERROR_STOP=1 -f - >/dev/null 2>"$WORK/err"||harness "cannot create the scenario's login: $(head -c 300 "$WORK/err")"
role_made=1
psql -d postgres -qtA -v ON_ERROR_STOP=1 -c "create database $db owner $role" >/dev/null 2>"$WORK/err"||harness "cannot create the scenario's database: $(head -c 300 "$WORK/err")"
db_made=1
if env -u PGPASSWORD PGUSER="$role" PGPASSFILE=/dev/null psql -w -d "$db" -qtAc 'select 1' >/dev/null 2>&1;then
harness "the server lets $role in with no password: it cannot judge a password's source"
fi
host_enc=$(pg_url_encode_host "$pg_url_host")
url="$pg_url_scheme://$role@$host_enc:$pg_url_port/$db"
escape(){ printf '%s' "$1"|sed 's/\\/\\\\/g; s/:/\\:/g';}
line(){
printf '%s:%s:%s:%s:%s\n' "$(escape "$pg_url_host")" "$pg_url_port" "$db" "$role" "$(escape "$1")"
}
passfile(){
{
printf '# made by 109\n'
printf '*:*:*:someone_else_%s:not-this-one\n' "$run"
line "$3"
} >"$1"
chmod "$2" "$1"
}
: >"$WORK/printed"
spawn_run(){
name=$1
u=$2
shift 2
status=0
env -u PGPASSWORD -u PGPASSFILE -u PGUSER -u PGHOST -u PGPORT -u PGDATABASE \
SPAWN_DATABASE_URL="$u" "$@" "$SPAWN_BIN" init-db >"$WORK/$name.out" 2>"$WORK/$name.err" </dev/null||status=$?
cat "$WORK/$name.out" "$WORK/$name.err" >>"$WORK/printed"
}
check_failed(){
echo "blackbox: $*" >&2
echo "$*" >>"$WORK/failures"
}
passfile "$WORK/pass1" 600 "$pw"
spawn_run one "$url" PGPASSFILE="$WORK/pass1"
[ "$status" -eq 0 ]||check_failed "(1) spawn init-db with PGPASSFILE (0600, the matching line third) exited $status: $(head -c 300 "$WORK/one.err")"
mkdir "$WORK/web"
printf '<!doctype html><title>spawn</title>\n' >"$WORK/web/index.html"
env -u PGPASSWORD -u PGPASSFILE -u PGUSER SPAWN_DATABASE_URL="$url" PGPASSFILE="$WORK/pass1" \
"$SPAWN_BIN" serve --address 127.0.0.1:0 --web "$WORK/web" >"$WORK/serve.log" 2>&1 </dev/null&
serve_pid=$!
port=""
i=0
while [ "$i" -lt 100 ];do
i=$((i+1))
port=$(sed -n 's#^serve: http://[^ ]*:\([0-9][0-9]*\) .*#\1#p' "$WORK/serve.log" 2>/dev/null|head -n 1)
[ -n "$port" ]&&break
kill -0 "$serve_pid" 2>/dev/null||break
sleep 0.1
done
if [ -n "$port" ];then
code=$(curl -sS --noproxy '*' --max-time 30 -o "$WORK/fleet.json" -w '%{http_code}' "http://127.0.0.1:$port/api/fleet" 2>"$WORK/curl.err")||code=000
[ "$code" = 200 ]||check_failed "(1) spawn serve with PGPASSFILE answered GET /api/fleet with $code: $(head -c 200 "$WORK/fleet.json" 2>/dev/null)"
else
check_failed "(1) spawn serve with PGPASSFILE did not start: $(head -c 300 "$WORK/serve.log")"
fi
kill "$serve_pid" 2>/dev/null||true
wait "$serve_pid" 2>/dev/null||true
serve_pid=""
cat "$WORK/serve.log" >>"$WORK/printed"
echo "109: (1) checked: PGPASSFILE" >&2
pw2_sql=$(printf '%s' "$pw2"|sed "s/'/''/g")
printf "alter role %s password '%s'\n" "$role" "$pw2_sql"|psql -d postgres -qtA -v ON_ERROR_STOP=1 -f - >/dev/null 2>"$WORK/err"||harness "cannot change the login's password: $(head -c 300 "$WORK/err")"
passfile "$WORK/pass2" 600 "$pw2"
spawn_run two "$url" PGPASSFILE="$WORK/pass2"
[ "$status" -eq 0 ]||check_failed "(2) spawn init-db with a password holding ':' and '\\' written escaped exited $status: $(head -c 300 "$WORK/two.err")"
echo "109: (2) checked: escapes" >&2
passfile "$HOME/.pgpass" 600 "$pw2"
spawn_run three "$url"
[ "$status" -eq 0 ]||check_failed "(3) spawn init-db with the line in \$HOME/.pgpass and no PGPASSFILE exited $status: $(head -c 300 "$WORK/three.err")"
rm -f "$HOME/.pgpass"
echo "109: (3) checked: ~/.pgpass" >&2
spawn_run four "$url"
[ "$status" -ne 0 ]||check_failed "(4) spawn init-db with no password anywhere exited 0 (the server asked for one)"
echo "109: (4) checked: no password" >&2
passfile "$WORK/pass5" 644 "$pw2"
spawn_run five "$url" PGPASSFILE="$WORK/pass5"
[ "$status" -ne 0 ]||check_failed "(5) spawn init-db with PGPASSFILE mode 0644 exited 0"
grep -qF "$WORK/pass5" "$WORK/five.err"&&grep -qF "group or world access; not used" "$WORK/five.err"||check_failed "(5) stderr does not name $WORK/pass5 with 'group or world access; not used': $(head -c 300 "$WORK/five.err")"
echo "109: (5) checked: mode 0644" >&2
wrong="$pg_url_scheme://$role:bb-wrong-$run@$host_enc:$pg_url_port/$db"
spawn_run six "$wrong" PGPASSFILE="$WORK/pass2"
[ "$status" -ne 0 ]||check_failed "(6) spawn init-db with a wrong password in the URL and the right one in PGPASSFILE exited 0"
echo "109: (6) checked: the URL wins" >&2
if grep -qF -e "$pw" -e "$pw2" "$WORK/printed";then
check_failed "(7) spawn printed a made-up password in (1) to (6)"
fi
echo "109: (7) checked: nothing printed holds a password" >&2
if [ -s "$WORK/failures" ];then
asserted=1
echo "109: $(wc -l <"$WORK/failures"|tr -d ' ') check(s) failed" >&2
exit 1
fi
echo "109: spawn reads a URL's missing password from PGPASSFILE or ~/.pgpass, as libpq does, and never from a file others can read"
exit 0
