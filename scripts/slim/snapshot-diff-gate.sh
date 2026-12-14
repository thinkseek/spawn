#!/usr/bin/env bash
# Run only on a disposable, quiescent clone. init-db runs the real migration.
set -euo pipefail
base=${1:?usage: snapshot-diff-gate.sh BASE_BIN CAND_BIN SNAP_DSN [OUT_DIR]}
cand=${2:?candidate binary}
export SPAWN_DATABASE_URL=${3:?clone DSN}
umask 077
tmp=$(mktemp -d)
out=${4:-$tmp}
pid=
stop() {
    if [[ $pid ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
        pid=
    fi
}
cleanup() {
    stop
    python3 -I -c 'import shutil,sys; shutil.rmtree(sys.argv[1], ignore_errors=True)' "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
mkdir -p "$out" "$tmp/base.bodies" "$tmp/cand.bodies"
if [[ ${ROUTES_FILE:-} ]]; then
    cp "$ROUTES_FILE" "$tmp/routes"
else
    printf 'GET /api/%s\n' home fleet agents missions scorecard cost alerts features \
        features/truth automations subscriptions nodes attention health > "$tmp/routes"
fi

schema_guard() {
    psql -d "$SPAWN_DATABASE_URL" -XqAt -v ON_ERROR_STOP=1 <<'SQL'
select md5(string_agg(x, E'\n' order by x collate "C")) from (
    select 'col:' || to_jsonb(c)::text x from information_schema.columns c where table_schema='public'
    union all select 'view:' || viewname || definition from pg_views where schemaname='public'
    union all select 'fn:' || pg_get_functiondef(p.oid) || coalesce(proacl::text,'')
      from pg_proc p where pronamespace='public'::regnamespace and prokind in ('f','p','w')
    union all select 'trigger:' || pg_get_triggerdef(oid) || tgenabled::text from pg_trigger where not tgisinternal
    union all select 'role:' || rolname || jsonb_build_array(rolcanlogin,rolsuper,rolcreaterole,rolcreatedb,
        rolreplication,rolbypassrls,rolinherit)::text from pg_roles where starts_with(rolname,'spawn_')
    union all select 'member:' || roleid::regrole || '/' || member::regrole || '/' || admin_option
      from pg_auth_members where starts_with(roleid::regrole::text,'spawn_') or starts_with(member::regrole::text,'spawn_')
    union all select 'acl:' || relname || coalesce(relacl::text,'') from pg_class where relnamespace='public'::regnamespace
    union all select 'schema:' || coalesce(nspacl::text,'') from pg_namespace where nspname='public'
    union all select 'db:' || coalesce(datacl::text,'') from pg_database where datname=current_database()
) s;
SQL
}

# Strip only wall-clock timestamps and live host OS/proc telemetry while keeping
# every business field, count, status, alert, and DB-recorded gauge byte-exact.
canonicalize_json() {
    local route=${1%%\?*} body=$2
    jq -cS --arg route "$route" '
        walk(if type == "object" then
            del(.generated_at_ms, .server_build_head, .generated_at, .captured_at_ms,
                .uptime_ms, .now_ms)
        else . end)
        | if $route == "/api/home" and type == "object" then
            (if (.cluster | type) == "object" and (.cluster.nodes | type) == "array" then
                .cluster.nodes |= map(if type == "object" and .kind == "control_plane" then del(.last_seen_ms) else . end)
            else . end)
            | (if (.freshness | type) == "object" and (.freshness.groups | type) == "array" then
                .freshness.groups |= map(if type == "object" then del(.age_ms, .as_of_ms, .stale_since_ms, .refresh_ms) else . end)
            else . end)
            | (if (.system_status | type) == "object" then
                (if (.system_status.host_resources | type) == "object" then
                    (if (.system_status.host_resources.memory | type) == "object" then
                        .system_status.host_resources.memory |= del(.available_bytes)
                    else . end)
                    | (if (.system_status.host_resources.disk | type) == "object" then
                        .system_status.host_resources.disk |= del(.available_bytes)
                    else . end)
                else . end)
                | (if (.system_status.reasons | type) == "array" then
                    .system_status.reasons |= map(
                        if type == "object" and (.kind == "low_disk" or .kind == "disk_full") then del(.free_bytes)
                        elif type == "object" and .kind == "low_memory" then del(.available_bytes)
                        else . end
                    )
                else . end)
            else . end)
        elif $route == "/api/fleet" and type == "object" then
            (if (.agents | type) == "array" then
                .agents |= map(if type == "object" and (.activity | type) == "object" and (.activity.jobs | type) == "array" then
                    .activity.jobs |= map(if type == "object" then del(.age_ms) else . end)
                else . end)
            else . end)
            | (if (.health | type) == "object" then
                (if (.health.memory | type) == "object" then
                    .health.memory |= del(.available_bytes)
                else . end)
                | (if (.health.disk | type) == "array" then
                    .health.disk |= map(if type == "object" then del(.free_bytes) else . end)
                else . end)
                | (if (.health.storage | type) == "object" then
                    .health.storage |= (
                        del(.read_at_ms)
                        | (if (.database | type) == "object" then
                            .database |= del(.bytes)
                        else . end)
                        | (if (.disks | type) == "array" then
                            .disks |= map(if type == "object" then
                                del(.avail_bytes, .used_bytes, .used_pct, .inodes_free, .inodes_used, .inodes_used_pct)
                            else . end)
                        else . end)
                        | (if (.ram | type) == "object" then
                            .ram |= del(.avail_bytes, .used_bytes, .free_bytes, .ephemeral_ram_budget_bytes)
                        else . end)
                        | (if (.placement | type) == "array" then
                            .placement |= map(if type == "object" then
                                del(.ephemeral_ram_budget_bytes, .recommended_avail_bytes, .root_avail_bytes)
                            else . end)
                        else . end)
                    )
                else . end)
            else . end)
        elif $route == "/api/agents" and type == "object" then
            (if (.agents | type) == "array" then
                .agents |= map(if type == "object" and (.telemetry | type) == "object" then
                    .telemetry |= del(.process_count, .child_count, .total_rss_kib,
                        .active_command, .session_bytes, .session_mtime_ms)
                else . end)
            else . end)
        elif $route == "/api/attention" and type == "object" then
            (if (.on_own_jobs | type) == "array" then
                .on_own_jobs |= map(if type == "object" and (.jobs | type) == "array" then
                    .jobs |= map(if type == "object" then del(.age_ms) else . end)
                else . end)
            else . end)
        elif $route == "/api/cost" and type == "object" then
            del(.since_ms, .until_ms)
            | (if (.previous | type) == "object" then .previous |= del(.since_ms, .until_ms) else . end)
            | (if (.trend | type) == "array" then
                .trend |= map(if type == "object" then del(.since_ms) else . end)
            else . end)
            | (if (.reconciliation | type) == "object" and (.reconciliation.watermark | type) == "object" then
                .reconciliation.watermark |= del(.as_of_ms)
            else . end)
        elif ($route == "/api/scorecard" or $route == "/api/scorecard/fleet" or $route == "/api/interventions") and type == "object" then
            del(.since_ms, .until_ms, .previous_since_ms)
        elif $route == "/api/core-lines" and type == "object" then
            (if (.freshness | type) == "object" and (.freshness.groups | type) == "array" then
                .freshness.groups |= map(if type == "object" then del(.age_ms, .as_of_ms, .stale_since_ms, .refresh_ms) else . end)
            else . end)
        elif $route == "/api/subscriptions" and type == "object" then
            (if (.keep | type) == "object" then
                .keep |= del(.clock_skew_ms)
            else . end)
        else . end
    ' "$body"
}

replay() {
    local tag=$1 bin=$2 port url method path extra code hash idx=0 canon
    port=$(python3 -I -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1])')
    url=http://127.0.0.1:$port
    SPAWN_KEEP_AGENT_SOCKET=${SPAWN_KEEP_AGENT_SOCKET:-$tmp/no-keep.sock} \
        "$bin" serve --address "127.0.0.1:$port" > "$tmp/serve.log" 2>&1 &
    pid=$!
    for _ in {1..300}; do
        kill -0 "$pid" 2>/dev/null || { echo "$tag serve failed" >&2; return 1; }
        curl -qs --noproxy '*' --max-time 1 "$url/api/auth/session" >/dev/null && break
        sleep 0.1
    done
    : > "$out/$tag.hashes"
    : > "$out/$tag.act_count"
    while read -r method path extra || [[ $method ]]; do
        [[ $method && $method != '#'* ]] || continue
        if [[ $method == /* ]]; then path=$method; method=GET; fi
        [[ $method == GET && $path == /api/* && ! $extra ]] || { echo "invalid GET route: $path" >&2; return 1; }
        idx=$((idx + 1))
        canon="$tmp/$tag.bodies/$idx.json"
        code=$(curl -qsS --noproxy '*' --max-time 90 -o "$tmp/body" -w '%{http_code}' "$url$path")
        if [[ $code == 404 && $path == /api/health && ! -s $tmp/body ]]; then
            # This router has no /api/health. Pin its empty 404, too.
            : > "$canon"
            hash=$(sha256sum < "$tmp/body")
        else
            [[ $code == 2?? ]] || { echo "$tag $path HTTP $code" >&2; return 1; }
            canonicalize_json "$path" "$tmp/body" > "$canon"
            hash=$(sha256sum < "$canon")
        fi
        printf '%s %s %s %s\n' "$method" "$path" "$code" "${hash%% *}" >> "$out/$tag.hashes"
        if [[ ${path%%\?*} == /api/home ]]; then
            jq -e '.action_required.act_count | numbers' "$tmp/body" >> "$out/$tag.act_count"
        fi
    done < "$tmp/routes"
    stop
    [[ -s $out/$tag.hashes ]] || { echo "empty route corpus" >&2; return 1; }
}

replay base "$base"
schema_guard > "$out/base.guard"
"$cand" init-db > /dev/null
replay cand "$cand"
schema_guard > "$out/cand.guard"
diff -u "$out/base.guard" "$out/cand.guard"
diff -u "$out/base.act_count" "$out/cand.act_count"
if ! diff -u "$out/base.hashes" "$out/cand.hashes"; then
    idx=0
    while read -r method path extra || [[ $method ]]; do
        [[ $method && $method != '#'* ]] || continue
        if [[ $method == /* ]]; then path=$method; fi
        idx=$((idx + 1))
        if ! cmp -s "$tmp/base.bodies/$idx.json" "$tmp/cand.bodies/$idx.json"; then
            echo "=== canonical JSON diff for $path ===" >&2
            diff -u <(jq -S . "$tmp/base.bodies/$idx.json") <(jq -S . "$tmp/cand.bodies/$idx.json") >&2 || true
        fi
    done < "$tmp/routes"
    exit 1
fi
psql -d "$SPAWN_DATABASE_URL" -Xq -v ON_ERROR_STOP=1 <<'SQL'
begin;
do $probe$
declare r text;
begin
  foreach r in array array['spawn_reader_'||current_database(),'spawn_supervisor_'||current_database()] loop
    if not exists (select from pg_roles where rolname=r and not rolsuper and not rolcreaterole)
       or has_table_privilege(r,'public.spawn_events','INSERT,UPDATE,DELETE,TRUNCATE')
       or has_function_privilege(r,'public.spawn_alert_record(jsonb)','EXECUTE')
    then raise exception 'unexpected restricted grants for %',r; end if;
  end loop;
  begin
    delete from public.spawn_commit_map where false;
    raise exception 'commit map tamper guard failed';
  exception when insufficient_privilege then
    if sqlerrm not like 'the commit map is never changed%' then raise; end if;
  end;
end $probe$;
rollback;
SQL
echo "SNAPSHOT-DIFF-GATE PASS"
