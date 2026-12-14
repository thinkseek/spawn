#!/bin/bash
# sweep-test-schemas.sh [--min-idle-hours N] | --apply <list-file> [--preview] [--min-idle-hours N]
# Print-only mode classifies idle spawn_test_* schemas in SPAWN_TEST_DATABASE_URL without dropping.
# --apply drops only reviewed would-drop names after proving live-DB separation, list age >= 24h,
# schema locks, database quiescence, zero outside dependents, zero unmonitored sequences, and zero
# catalog/data/sequence/stats changes since listing. --preview rolls back each drop transaction.
# Exit 0 on success; 1 if a drop fails; 2 on refusal or unreadable database.
set -euo pipefail

prog=sweep-test-schemas
min_idle_hours=24 apply_list="" apply=0 preview=0 dry_run=0 apply_floor_hours=24

die2() { echo "$prog: $*" >&2; exit 2; }
refuse() { die2 "refused: $*"; }

while [ "$#" -gt 0 ]; do
    case $1 in
    --min-idle-hours)
        min_idle_hours=${2-}
        shift 2 || die2 "--min-idle-hours needs a value" ;;
    --dry-run) dry_run=1; shift ;;
    --preview) preview=1; shift ;;
    --apply)
        apply=1; apply_list=${2-}
        [ -n "$apply_list" ] || refuse "--apply needs the reviewed list file"
        shift 2 ;;
    *)
        echo "usage: sweep-test-schemas.sh [--min-idle-hours N] | --apply <list-file> [--preview] [--min-idle-hours N]" >&2
        exit 2 ;;
    esac
done

case $min_idle_hours in '' | *[!0-9]*) die2 "--min-idle-hours is a whole number of hours" ;; esac
if [ "$apply" = 1 ] && [ "$dry_run" = 1 ]; then
    refuse "--dry-run with --apply: for a rehearsal of the apply, use --apply <list> --preview (it drops nothing)"
fi
if [ "$preview" = 1 ] && [ "$apply" = 0 ]; then refuse "--preview goes with --apply <list>"; fi
if [ "$apply" = 1 ] && [ "$min_idle_hours" -lt "$apply_floor_hours" ]; then
    refuse "--apply needs --min-idle-hours of at least $apply_floor_hours (given $min_idle_hours)"
fi
[ -n "${SPAWN_TEST_DATABASE_URL-}" ] || die2 "SPAWN_TEST_DATABASE_URL is required"

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=scripts/pg-url.sh
. "$here/pg-url.sh"
pg_url_parse "$SPAWN_TEST_DATABASE_URL" || die2 "SPAWN_TEST_DATABASE_URL is not one postgres URL"
target_database=$pg_url_database
target_port=${pg_url_port:-5432}
[ -n "$target_database" ] || die2 "the URL names no database"

section_lines() {
    awk -v want="database $target_database port $target_port" -v pat="$1" '
        /^database / { inside = ($0 == want); next }
        inside && $0 ~ pat { print }' "$apply_list"
}

if [ "$apply" = 1 ]; then
    env_file=${SPAWN_ENV_FILE:-${HOME:-}/.local/share/spawn-rsi/spawn.env}
    live_from_file=""
    if [ -f "$env_file" ]; then
        live_from_file=$(sed -n 's/^SPAWN_DATABASE_URL=//p' "$env_file" | tail -n 1)
        case $live_from_file in
        \"*\") live_from_file=${live_from_file#\"} live_from_file=${live_from_file%\"} ;;
        \'*\') live_from_file=${live_from_file#\'} live_from_file=${live_from_file%\'} ;;
        esac
    fi
    live_from_env=${SPAWN_DATABASE_URL-}
    [ -n "$live_from_env$live_from_file" ] ||
        refuse "no live database URL is known (SPAWN_DATABASE_URL, in the environment or spawn.env): nothing proves the target is not the live database"
    for live_url in "$live_from_env" "$live_from_file"; do
        [ -n "$live_url" ] || continue
        pg_url_parse "$live_url" || refuse "a live SPAWN_DATABASE_URL cannot be read, so it cannot be told apart"
        [ "${pg_url_port:-5432}" != "$target_port" ] || refuse "the target is on the live database's port (the live server's cluster)"
        [ "$pg_url_database" != "$target_database" ] || refuse "the target has the live database's name"
    done

    [ -f "$apply_list" ] && [ -r "$apply_list" ] || refuse "no readable list file $apply_list"
    sections=$(grep -cFx "database $target_database port $target_port" "$apply_list" || true)
    [ "$sections" = 1 ] || refuse "the list holds $sections sections for database $target_database port $target_port (one is needed)"

    would_drop_lines=$(section_lines '^would-drop ')
    reviewed=$(awk '{ print $2 }' <<<"$would_drop_lines")
    listed_lines=$(section_lines '^listed ')
    [ "$(printf '%s\n' "$listed_lines" | grep -c . || true)" = 1 ] ||
        refuse "the list's section has no single \`listed <epoch> xid <xid>\` line (make the list again with this version)"
    listed_at=$(printf '%s\n' "$listed_lines" | sed -nE 's/^listed ([0-9]+) xid ([0-9]+)$/\1/p')
    listed_xid=$(printf '%s\n' "$listed_lines" | sed -nE 's/^listed ([0-9]+) xid ([0-9]+)$/\2/p')
    [ -n "$listed_at" ] && [ -n "$listed_xid" ] ||
        refuse "the list's \`listed\` line does not read as \`listed <epoch> xid <xid>\`"
    list_age=$(($(date +%s) - listed_at))
    [ "$list_age" -ge $((min_idle_hours * 3600)) ] ||
        refuse "the list is $((list_age / 3600))h old; --apply needs it at least ${min_idle_hours}h old, so that no change since it means none for that long"

    listed_counts=$(awk '{
        m = ""; q = ""; o = ""; h = ""; v = ""
        for (i = 3; i <= NF; i++) {
            if ($i ~ /^mods=[0-9]+$/) m = substr($i, 6)
            if ($i ~ /^seq=[0-9]+$/) q = substr($i, 5)
            if ($i ~ /^objs=[0-9]+$/) o = substr($i, 6)
            if ($i ~ /^ids=[0-9a-f]{32}$/) h = substr($i, 5)
            if ($i ~ /^seqv=[0-9a-f]{32}$/) v = substr($i, 6)
        }
        if (NF > 0) print $2, m, q, o, h, v
    }' <<<"$would_drop_lines")
    no_counts=$(printf '%s\n' "$listed_counts" | awk 'NF > 0 && NF < 6 { print $1 }')
    [ -z "$no_counts" ] ||
        refuse "would-drop lines without mods=, seq=, seqv=, objs= and ids= (make the list again with this version): $(printf '%s\n' "$no_counts" | head -n 3 | tr '\n' ' ')"
    bad_names=$(printf '%s\n' "$reviewed" | grep . | grep -vE '^spawn_test_[0-9]+_[a-z0-9_]+$' || true)
    [ -z "$bad_names" ] ||
        refuse "names in the list that are not spawn_test_<pid>_...: $(printf '%s\n' "$bad_names" | head -n 5 | tr '\n' ' ')"
    dup_names=$(printf '%s\n' "$reviewed" | grep . | sort | uniq -d)
    [ -z "$dup_names" ] || refuse "names listed twice: $(printf '%s\n' "$dup_names" | head -n 5 | tr '\n' ' ')"
fi

pg_url_export "$SPAWN_TEST_DATABASE_URL" || die2 "SPAWN_TEST_DATABASE_URL is not one postgres URL"
pgoptions_drop=${PGOPTIONS-}
PGOPTIONS="${PGOPTIONS:+$PGOPTIONS }-c default_transaction_read_only=on"
export PGOPTIONS

schema_rows() {
    psql -X -qtA -F '|' -v ON_ERROR_STOP=1 -v sr_one="${2-}" <<SQL
select g.nspname, g.bytes, g.idle, g.mods, g.seq, f.objs, f.ids, g.seqv
  from (select n.oid, n.nspname,
               coalesce(sum(pg_total_relation_size(c.oid)) filter (where c.relkind in ('r', 'm')), 0) as bytes,
               $1 as idle,
               coalesce(sum(pg_stat_get_tuples_inserted(c.oid) + pg_stat_get_tuples_updated(c.oid)
                            + pg_stat_get_tuples_deleted(c.oid)) filter (where c.relkind in ('r', 'm')), 0) as mods,
               count(c.oid) filter (where c.relkind = 'S'
                                    and ((select q.seqcache from pg_sequence q where q.seqrelid = c.oid) > 1
                                         or not has_sequence_privilege(c.oid, 'SELECT,USAGE'))) as seq,
               (select md5(coalesce(string_agg(s.sequencename || '=' || coalesce(s.last_value::text, 'null'), ','
                                               order by s.sequencename collate "C"), ''))
                  from pg_sequences s where s.schemaname = n.nspname and s.cache_size = 1) as seqv
          from pg_namespace n
          left join pg_class c on c.relnamespace = n.oid and c.relkind in ('r', 'i', 't', 'm', 'S')
         where n.nspname like 'spawn\_test\_%' and (:'sr_one' = '' or n.nspname = :'sr_one')
         group by n.oid, n.nspname) g
 cross join lateral (
    with recursive k(classid, objid, objsubid) as (
        select 'pg_namespace'::regclass::oid, g.oid, 0
        union
        select d.classid, d.objid, d.objsubid
          from pg_depend d join k on d.refclassid = k.classid and d.refobjid = k.objid
         where d.deptype <> 'p'
    )
    select count(*) as objs,
           md5(coalesce(string_agg(k.classid::regclass::text || ' ' || i.identity, E'\n'
                                   order by k.classid::regclass::text || ' ' || i.identity collate "C"), '')) as ids
      from k, pg_identify_object(k.classid, k.objid, k.objsubid) i) f
 order by g.nspname
SQL
}

listed_mark=$(psql -X -qtA -F ' ' -v ON_ERROR_STOP=1 \
    -c "select extract(epoch from now())::bigint, 'xid', pg_snapshot_xmin(pg_current_snapshot())") ||
    die2 "cannot read the database"
idle_sql="floor(extract(epoch from now() - max((pg_stat_file(pg_relation_filepath(c.oid), true)).modification)))::bigint"
ages_readable=1
if ! rows=$(schema_rows "$idle_sql" 2>/dev/null); then
    ages_readable=0
    rows=$(schema_rows "null") || die2 "cannot list the schemas"
    echo "$prog: cannot read the relation files' times here; every schema stays" >&2
fi

min_idle=$((min_idle_hours * 3600))
judge() {
    jd_mb=$((($2 + 524287) / 1048576))
    jd_pid=$(printf '%s\n' "$1" | sed -nE 's/^spawn_test_([a-z]+_)?([0-9]+)_.*/\2/p')
    jd_hours=${3:+$(($3 / 3600))}
    jd_why=""
    if [ -z "$jd_pid" ]; then jd_why="no pid in the name"
    elif [ -d "/proc/$jd_pid" ]; then jd_why="pid $jd_pid runs here"
    elif [ -z "$3" ]; then jd_why="its age is unknown"
    elif [ "${5:-0}" != 0 ]; then jd_why="has $5 sequence(s) with a cache or not readable: their use leaves no trace to check"
    elif [ "${9-}" != listed ] && [ "$3" -lt "$min_idle" ]; then jd_why="written ${jd_hours}h ago (< ${min_idle_hours}h)"
    fi
    if [ -z "$jd_why" ]; then
        jd_line=$(printf 'would-drop %s pid=%s idle=%sh size=%sMB%s' "$1" "$jd_pid" "$jd_hours" "$jd_mb" \
            "${4:+ mods=$4 seq=${5-0} objs=${6-0} ids=${7-} seqv=${8-}}")
    else
        jd_line=$(printf 'keep       %s pid=%s idle=%sh size=%sMB %s' "$1" "${jd_pid:--}" "${jd_hours:-?}" "$jd_mb" "$jd_why")
    fi
}

totals() {
    printf '%s\n' "$1" | awk -F'|' 'NF >= 2 && $1 != "" { n++; b += $2 } END { printf "%d schema(s), %d MB", n, int((b + 524287) / 1048576) }'
}

if [ "$apply" = 0 ]; then
    echo "database $target_database port $target_port"
    printf 'listed %s\n' "$listed_mark"
    drop_count=0 drop_bytes=0 keep_count=0 keep_bytes=0
    while IFS='|' read -r name bytes idle mods seqs objs ids seqv; do
        [ -n "$name" ] || continue
        judge "$name" "$bytes" "$idle" "$mods" "$seqs" "$objs" "$ids" "$seqv"
        printf '%s\n' "$jd_line"
        if [ -z "$jd_why" ]; then
            drop_count=$((drop_count + 1)) drop_bytes=$((drop_bytes + bytes))
        else
            keep_count=$((keep_count + 1)) keep_bytes=$((keep_bytes + bytes))
        fi
    done <<<"$rows"
    printf '%s (print-only, nothing dropped): would drop %s schema(s), %s MB; keeps %s, %s MB\n' \
        "$prog" "$drop_count" "$(((drop_bytes + 524287) / 1048576))" "$keep_count" "$(((keep_bytes + 524287) / 1048576))"
    exit 0
fi

echo "database $target_database port $target_port"
echo "$prog --apply: $(printf '%s\n' "$reviewed" | grep -c . || true) reviewed name(s) from $apply_list"
before=$(totals "$rows")
not_listed=0
while IFS='|' read -r name bytes idle mods seqs objs ids seqv; do
    [ -n "$name" ] || continue
    judge "$name" "$bytes" "$idle" "$mods" "$seqs" "$objs" "$ids" "$seqv"
    [ -z "$jd_why" ] || continue
    grep -qxF -- "$name" <<<"$reviewed" && continue
    echo "not-on-list ${jd_line#would-drop } (qualifies now, not reviewed: kept)"
    not_listed=$((not_listed + 1))
done <<<"$rows"
echo "$prog --apply: $not_listed qualifying schema(s) not on the list, kept"

dropped=0 skipped=0 failed=0
for name in $reviewed; do
    if [ "$ages_readable" = 1 ]; then now_row=$(schema_rows "$idle_sql" "$name") || now_row="?"
    else now_row=$(schema_rows "null" "$name") || now_row="?"
    fi
    if [ "$now_row" = "?" ]; then echo "skipped $name cannot read it now"; skipped=$((skipped + 1)); continue; fi
    if [ -z "$now_row" ]; then echo "skipped $name gone"; skipped=$((skipped + 1)); continue; fi
    IFS='|' read -r _ now_bytes now_idle now_mods now_seqs now_objs now_ids now_seqv <<<"$now_row"
    judge "$name" "$now_bytes" "$now_idle" "$now_mods" "$now_seqs" "$now_objs" "$now_ids" "$now_seqv" listed
    printf '%s\n' "$jd_line"
    if [ -n "$jd_why" ]; then echo "skipped $name $jd_why"; skipped=$((skipped + 1)); continue; fi

    if [ "$preview" = 1 ]; then tx_end=rollback; else tx_end=commit; fi
    read -r _ name_mods _ name_objs name_ids name_seqv < <(awk -v n="$name" '$1 == n' <<<"$listed_counts")
    if drop_err=$(PGOPTIONS=$pgoptions_drop psql -X -q -v ON_ERROR_STOP=1 -v dn_name="$name" \
        -v dn_xid="$listed_xid" -v dn_end="$tx_end" \
        -v dn_mods="$name_mods" -v dn_objs="$name_objs" -v dn_ids="$name_ids" -v dn_seqv="$name_seqv" 2>&1 >/dev/null <<'SQL'
begin;
set local lock_timeout = '10s';
select set_config('sweep.name', :'dn_name', true), set_config('sweep.xid', :'dn_xid', true),
       set_config('sweep.mods', :'dn_mods', true), set_config('sweep.objs', :'dn_objs', true),
       set_config('sweep.ids', :'dn_ids', true), set_config('sweep.seqv', :'dn_seqv', true);
do $sweep$
declare
    nsp oid := (select oid from pg_namespace where nspname = current_setting('sweep.name'));
    list_xid xid := ((current_setting('sweep.xid')::numeric % 4294967296)::bigint)::text::xid;
    rel regclass; cls regclass; oids oid[]; found bigint; first text; ids text;
begin
    if nsp is null then raise exception 'sweep: gone'; end if;
    for rel in select c.oid::regclass from pg_class c
                where c.relnamespace = nsp and c.relkind in ('r', 'p', 'v', 'm', 'f') order by c.oid loop
        execute format('lock table %s in access exclusive mode', rel);
    end loop;
    select count(*), string_agg(distinct coalesce(a.application_name, ''), ', ') into found, first
      from pg_stat_activity a
     where a.datname = current_database() and a.pid <> pg_backend_pid()
       and coalesce(a.backend_type, 'client backend') = 'client backend';
    if found > 0 then
        raise exception 'sweep: not quiescent (% other session(s) connected to %: %)', found, current_database(), first;
    end if;
    create temporary view sweep_closure_now as
    with recursive c(classid, objid, objsubid) as (
        select 'pg_namespace'::regclass::oid,
               (select oid from pg_namespace where nspname = current_setting('sweep.name')), 0
        union
        select d.classid, d.objid, d.objsubid
          from pg_depend d join c on d.refclassid = c.classid and d.refobjid = c.objid
         where d.deptype <> 'p'
    )
    select c.classid, c.objid, c.objsubid,
           coalesce(i.schema,
                    case c.classid
                    when 'pg_attrdef'::regclass then
                        (select n.nspname from pg_attrdef a join pg_class r on r.oid = a.adrelid
                         join pg_namespace n on n.oid = r.relnamespace where a.oid = c.objid)
                    when 'pg_rewrite'::regclass then
                        (select n.nspname from pg_rewrite w join pg_class r on r.oid = w.ev_class
                         join pg_namespace n on n.oid = r.relnamespace where w.oid = c.objid)
                    when 'pg_trigger'::regclass then
                        (select n.nspname from pg_trigger t join pg_class r on r.oid = t.tgrelid
                         join pg_namespace n on n.oid = r.relnamespace where t.oid = c.objid)
                    when 'pg_policy'::regclass then
                        (select n.nspname from pg_policy y join pg_class r on r.oid = y.polrelid
                         join pg_namespace n on n.oid = r.relnamespace where y.oid = c.objid)
                    end) as schema,
           i.identity
      from c, pg_identify_object(c.classid, c.objid, c.objsubid) i;
    create temporary table sweep_closure on commit drop as select * from sweep_closure_now;

    select count(*), min(identity) into found, first from sweep_closure
     where not (classid = 'pg_namespace'::regclass and objid = nsp)
       and schema is distinct from current_setting('sweep.name') and schema is distinct from 'pg_toast';
    if found > 0 then raise exception 'sweep: dependents-outside (%: %)', found, first; end if;

    select count(*) into found from sweep_closure s join pg_class c on c.oid = s.objid
     where s.classid = 'pg_class'::regclass and c.relkind = 'S'
       and ((select q.seqcache from pg_sequence q where q.seqrelid = c.oid) > 1
            or not has_sequence_privilege(c.oid, 'SELECT,USAGE'));
    if found > 0 then raise exception 'sweep: has sequences (%)', found; end if;

    select count(*), md5(coalesce(string_agg(classid::regclass::text || ' ' || identity, E'\n'
                                             order by classid::regclass::text || ' ' || identity collate "C"), ''))
      into found, ids from sweep_closure;
    if found <> current_setting('sweep.objs')::bigint then
        raise exception 'sweep: changed since the list (objects: % then, % now)', current_setting('sweep.objs'), found;
    end if;
    if ids <> current_setting('sweep.ids') then
        raise exception 'sweep: changed since the list (objects: % then and now, other identities)', found;
    end if;

    for cls in select distinct classid::regclass from sweep_closure loop
        select array_agg(objid) into oids from sweep_closure where classid = cls;
        execute format('select count(*) from %s where oid = any($1) and age(xmin) <= age($2)', cls)
            into found using oids, list_xid;
        if found > 0 then raise exception 'sweep: changed since the list (% in %)', found, cls; end if;
    end loop;
    select array_agg(objid) into oids from sweep_closure where classid = 'pg_class'::regclass;
    select count(*) into found from pg_attribute where attrelid = any(oids) and age(xmin) <= age(list_xid);
    if found = 0 then
        select count(*) into found from pg_depend d join sweep_closure s on d.classid = s.classid and d.objid = s.objid
         where age(d.xmin) <= age(list_xid);
    end if;
    if found = 0 then
        select count(*) into found from pg_description d join sweep_closure s on d.classoid = s.classid and d.objoid = s.objid
         where age(d.xmin) <= age(list_xid);
    end if;
    if found > 0 then
        raise exception 'sweep: changed since the list (% column, dependency or comment rows)', found;
    end if;

    for rel in select c.oid::regclass from pg_class c
                where c.oid = any(oids) and c.relkind in ('r', 'm', 't') order by c.oid loop
        execute format('select count(*) from %s where age(xmin) <= age($1) or (xmax <> ''0''::xid and age(xmax) <= age($1))', rel)
            into found using list_xid;
        if found > 0 then raise exception 'sweep: changed since the list (% rows of %)', found, rel; end if;
    end loop;

    select md5(coalesce(string_agg(s.sequencename || '=' || coalesce(s.last_value::text, 'null'), ','
                                   order by s.sequencename collate "C"), ''))
      into ids from pg_sequences s where s.schemaname = current_setting('sweep.name') and s.cache_size = 1;
    if ids <> current_setting('sweep.seqv') then
        raise exception 'sweep: changed since the list (sequence values)';
    end if;

    select coalesce(sum(pg_stat_get_tuples_inserted(c.oid) + pg_stat_get_tuples_updated(c.oid)
                        + pg_stat_get_tuples_deleted(c.oid)), 0)
      into found from pg_class c where c.relnamespace = nsp and c.relkind in ('r', 'm');
    if found <> current_setting('sweep.mods')::bigint then
        raise exception 'sweep: changed since the list (rows modified: % then, % now)', current_setting('sweep.mods'), found;
    end if;

    select count(*), string_agg(distinct coalesce(a.application_name, ''), ', ') into found, first
      from pg_stat_activity a
     where a.datname = current_database() and a.pid <> pg_backend_pid()
       and coalesce(a.backend_type, 'client backend') = 'client backend';
    if found > 0 then
        raise exception 'sweep: not quiescent (% other session(s) connected to %: %)', found, current_database(), first;
    end if;
    select count(*), min(identity) into found, first from sweep_closure_now
     where not (classid = 'pg_namespace'::regclass and objid = nsp)
       and schema is distinct from current_setting('sweep.name') and schema is distinct from 'pg_toast';
    if found > 0 then raise exception 'sweep: dependents-outside (%: %)', found, first; end if;
    execute format('drop schema %I cascade', current_setting('sweep.name'));
end
$sweep$;
:dn_end;
SQL
    ); then
        if [ "$preview" = 1 ]; then echo "would drop $name (preview: rolled back)"
        else echo "dropped $name"
        fi
        dropped=$((dropped + 1))
    else
        matched=0
        for reason in "dependents-outside" "changed since the list" "not quiescent" "has sequences"; do
            if grep -q "sweep: $reason" <<<"$drop_err"; then
                detail=$(sed -n "s/.*sweep: $reason (\(.*\))\$/\1/p" <<<"$drop_err" | sed -n 1p)
                echo "skipped $name $reason ($detail)"
                skipped=$((skipped + 1)); matched=1; break
            fi
        done
        if [ "$matched" = 0 ]; then
            if grep -q 'sweep: gone' <<<"$drop_err"; then
                echo "skipped $name gone"; skipped=$((skipped + 1))
            else
                echo "skipped $name the drop failed: $(grep -m1 ERROR <<<"$drop_err" || sed -n 1p <<<"$drop_err")"
                failed=$((failed + 1))
            fi
        fi
    fi
    [ -z "$drop_err" ] || sed 's/^/  | /' <<<"$drop_err"
done

after_rows=$(schema_rows "null") || after_rows=""
if [ "$preview" = 1 ]; then
    echo "$prog --apply --preview (nothing dropped): would drop $dropped, skipped $skipped, failed $failed"
else
    echo "$prog --apply: dropped $dropped, skipped $skipped, failed $failed"
fi
echo "$prog --apply: spawn_test_* before: $before; after: $(totals "$after_rows")"
[ "$failed" = 0 ]
