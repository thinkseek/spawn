#!/bin/sh
# Journey j10, verdicts: folds 016 (incompatible vs rejected), 020 (connection/DB-crash
# host_fault backoff + escalation), 018 (no_room disk/mem/DB), 035 (task.gated class),
# 008 (b) (unrunnable merge-tree != conflict), and 033 (base_disagrees host_fault + alert).
# Two parallel lanes: A (016, 020, 018, 035) and B (008b, 033).
# Exit: 0 pass, 1 assertion failure, 2 harness failure.
set -eu

BB_SCENARIO_ID=j10
controller=$(cd "$(dirname "$0")/../.." && pwd)
# shellcheck source=rsi/scenarios/lib/journey-common.sh
. "$controller/rsi/scenarios/lib/journey-common.sh"

[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not an executable"
[ -n "${SPAWN_TEST_DATABASE_URL-}" ] || harness "SPAWN_TEST_DATABASE_URL is required"
bb_scenario_require_assertions
bb_scenario_require_tools psql git jq od bash sed grep awk date df cut sha1sum

real_git=$(command -v git)
real_version=$("$real_git" --version | sed -n 's/^git version \([0-9]*\)\.\([0-9]*\).*/\1 \2/p')
[ -n "$real_version" ] || harness "cannot read git version"
# shellcheck disable=SC2086
set -- $real_version
[ "$1" -gt 2 ] || { [ "$1" -eq 2 ] && [ "$2" -ge 43 ]; } || harness "git $1.$2 < 2.43"

TEST_URL=$SPAWN_TEST_DATABASE_URL
SPAWN_PSQL=psql
export SPAWN_PSQL
bb_scenario_pg_url
jn_clear_env
SPAWN_INTEGRATE_WARM=0
export SPAWN_INTEGRATE_WARM

# --- shared lane & judging helpers ---------------------------------------------

lane_finish() {
    bb_finish_begin
    if [ "$rc" -ne 0 ] && [ "$rc" -ne 130 ]; then
        echo "j10: lane $lane failed in part ${P##*/}" >&2
        jn_dump_tail "j10: lane $lane loop.log" "$WORK/loop.log" 12
        for log in integrate judged passes engine; do
            if [ -n "${P-}" ] && [ -s "$P/$log.log" ]; then
                echo "j10: lane $lane, ${P##*/}: $log.log:" >&2
                grep -v '^[[:space:]]*$' "$P/$log.log" | grep -v '^| ' | tail -n 15 >&2 || true
            fi
        done
        jn_dump_gate_records "j10: lane $lane gate records"
    fi
    bb_scenario_kill_pid "${loop_pid-}"
    herdr_cleanup
    bb_scenario_database_drop
    bb_rm_tree "$WORK"
    if [ "$rc" -eq 0 ]; then code=0
    elif [ "$rc" -eq 1 ] && [ -n "$asserted" ]; then code=1
    elif [ "$rc" -eq 130 ]; then code=130
    else
        [ "$rc" -eq 2 ] || echo "j10: harness: lane $lane: unexpected exit $rc" >&2
        code=2
    fi
    echo "$code" >"$lanes/$lane.rc"
    exit "$code"
}

lane_world() {
    lane=$1 asserted="" database_made="" loop_pid="" P=""
    bb_scenario_new_work
    bb_scenario_home
    bb_scenario_runtime_bus
    bb_scenario_db_name "bb_j10${lane}_verdicts"
    # shellcheck source=scripts/blackbox/lib-herdr.sh
    . "$controller/scripts/blackbox/lib-herdr.sh"
    herdr_setup "$WORK" "j10$lane"
    export WORK SPAWN_DB_NAME
    trap lane_finish EXIT
    trap 'exit 130' INT TERM
    bb_scenario_database_create
    # shellcheck source=scripts/blackbox/assertions.sh
    . "$controller/scripts/blackbox/assertions.sh"
    bb_scenario_install_db_fail
    measured_fail() { fail "$*"; }
    expect_eq() { [ "$1" = "$2" ] || measured_fail "$3: expected [$2], got [$1]"; }
    bb_scenario_git_config
}

lane_loop_env() {
    jn_export_loop_env "$repo" "$WORK/claude" 1
    mkdir -p "$WORK/integrator"
    jn_write_engine "$WORK/claude" <<'ENGINE'
name=${SPAWN_SESSION_ID#session_resident_} agent=agent_resident_$name
case "$SPAWN_SESSION_ID" in
session_resident_*) part=$(cat "$BB_WORK/part-$name" 2>/dev/null || echo write) ;;
*) part=none ;;
esac
src=$(cat "$BB_WORK/src-$name" 2>/dev/null || echo "$BB_WORK/source.git")
printf 'Welcome to Claude Code\n\n❯ '
pending=0 job=
while :; do
  if bb_read_line typed; then
    printf 'you: %s\n' "$typed"
    [ "$pending" = 0 ] && line '"type":"user","message":{"role":"user","content":"prompt"}'
    pending=1
    case "$part" in
    m016)
      case "$typed" in
      *"BB:FIELDS "*) [ -n "$job" ] || job="fields ${typed#*BB:FIELDS }" ;;
      *"BB:USE"*) [ -n "$job" ] || job=use ;;
      *"BB:BREAK"*) [ -n "$job" ] || job=break ;;
      *"[Review of your report on task #"*) [ -n "$job" ] || job=revise ;;
      esac ;;
    w035)
      case "$typed" in *"BB:WRITE:"*) job=${typed#*BB:WRITE:}; job=${job%%[!a-z]*}; [ -z "$job" ] || job="file $job" ;; esac ;;
    write) case "$typed" in *"BB:WRITE"*) job=write ;; esac ;;
    esac
  elif [ "$pending" = 1 ]; then
    if [ -n "$job" ]; then
      mkdir -p uses
      file=uses/$name.txt
      case "$job" in
      fields\ *)
        fields=${job#fields }
        printf '%s\n' "$fields" >struct.txt
        for used in uses/*.txt; do printf '%s\n' "$fields" >"$used"; done
        file=struct.txt ;;
      use) cp struct.txt "$file" ;;
      break) printf '%s z\n' "$(cat struct.txt)" >"$file" ;;
      revise)
        printf 'revision %s %s\n' "$(date +%s)" "$name" >>"$BB_WORK/engine.log"
        until [ -e "$BB_WORK/fix-$name" ]; do sleep 0.5; done
        cp struct.txt "$file" ;;
      file\ *) file=${job#file }.txt; printf '%s wrote %s\n' "$name" "${job#file }" >"$file" ;;
      write) file=$name.txt; printf '%s was here\n' "$name" >"$file" ;;
      esac
      printf 'wrote %s %s %s %s\n' "$(date +%s)" "$name" "$file" "$(cat "$file")" >>"$BB_WORK/engine.log"
      turn_ends "wrote $file"
      wait_pushed "$src" "$agent" "$file" 30
      line '"type":"user","message":{"role":"user","content":"report"}'
      sleep 2
      if [ "$part" = m016 ]; then write_report "$file now names $(cat "$file")"; else write_report "$file"; fi
      printf 'reported %s %s\n' "$(date +%s)" "$name" >>"$BB_WORK/engine.log"
      job=
    fi
    turn_ends idle
    pending=0
  fi
done
ENGINE
    : >"$WORK/engine.log"
}

gate_on() { capture "$SPAWN_BIN" mission configure --id "$1" --gate "$2" --accept gate; [ "$status" -eq 0 ] || harness "gate_on $1 failed: $(err)"; }
gate_off() { for id in "$@"; do capture "$SPAWN_BIN" mission configure --id "$id" --accept review --no-gate; [ "$status" -eq 0 ] || harness "gate_off $id failed: $(err)"; done; }
wait_landed() { # <task> <secs> <label> [extra_env...]
    wl_t=$1 wl_s=$2 wl_l=$3
    shift 3
    wl_end=$(($(now) + wl_s))
    until [ "$(jn_task_state "$wl_t")" = landed ]; do
        [ "$(now)" -lt "$wl_end" ] || fail "$wl_l: task #$wl_t did not land within $wl_s s"
        integrate_once "$@"
        sleep 0.5
    done
}
judge_next_col() { # <task> <after_ev> <col> [halt_label]
    jn_end=$(($(now) + 90))
    while :; do
        before_count=$(jn_mcol "$mission" "$3")
        integrate_once
        found=$(jn_first_verdict "$1" "$2")
        if [ -n "$found" ]; then
            # shellcheck disable=SC2086
            set -- $found "$3"
            event=$1 verdict=$2 before=$before_count after=$(jn_mcol "$mission" "$3")
            return 0
        fi
        if [ -n "${4-}" ] && [ -n "$(jn_mcol "$mission" halted)" ]; then
            measured_fail "$4: mission halted: [$(jn_mcol "$mission" halted)]"
        fi
        [ "$(now)" -lt "$jn_end" ] || harness "task #$1 got no verdict within 90 s"
        sleep 0.5
    done
}
expect_event_fields() { # <event> <label> k=v ...
    eef_ev=$1 eef_lbl=$2
    shift 2
    for eef_kv in "$@"; do
        expect_eq "$(jn_control_field "$eef_ev" "${eef_kv%%=*}")" "${eef_kv#*=}" "$eef_lbl ${eef_kv%%=*}"
    done
}
wait_digest_tag() { # <tag> <ping_part> <fail_msg>
    wdt_end=$(($(now) + 60))
    until [ "$(jn_digest_count "$1")" -ge 1 ]; do
        [ "$(now)" -lt "$wdt_end" ] || { measured_fail "$3"; return 1; }
        jn_ping_supervisor "$2"
        sleep 0.5
    done
}
pings=0 next_ping=0

classes_hold() {
    echo "j10: [035 class] every task.gated of lane $lane carries its class"
    wrong=$(q "select coalesce(string_agg((r ->> 'id') || ':' || (r ->> 'verdict') || ':' ||
                                         coalesce(r ->> 'class', '(none)'), ' ' order by e.id), '')
                 from spawn_events e, lateral (select e.kind -> 'detail' -> 'record' as r) x
                where e.session_id = 'session_control' and r ->> 'type' = 'task.gated'
                  and coalesce(r ->> 'class', '') <> case r ->> 'verdict'
                        when 'accepted' then 'code' when 'rejected' then 'code'
                        when 'conflict' then 'code' when 'incompatible' then 'code'
                        when 'aborted' then 'infrastructure' when 'host_fault' then 'infrastructure'
                        when 'no_room' then 'infrastructure' when 'stale' then 'superseded'
                        else '?' end")
    gated=$(q "select count(*) from spawn_events where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'")
    assert_eq "$wrong" "" "(035 class) task.gated records (of $gated) with wrong class"
}

# --- Lane A: 016, 020, 018, 035 ------------------------------------------------

lane_a() {
    lane_world a
    repo=$WORK/repo.git s016=$WORK/s016.git source=$WORK/source.git
    git init -q --initial-branch=main "$WORK/seed"
    printf 'base\n' >"$WORK/seed/README.md"
    printf 'a b\n' >"$WORK/seed/struct.txt"
    mkdir -p "$WORK/seed/uses"
    printf 'a b\n' >"$WORK/seed/uses/base.txt"
    git -C "$WORK/seed" add -A
    git -C "$WORK/seed" commit -qm "base: Facts {a, b}"
    for bare in "$repo" "$s016" "$source"; do
        git init -q --bare --initial-branch=main "$bare"
        git -C "$WORK/seed" push -q "$bare" main:main
    done
    lane_loop_env
    jn_init_db_retry

    for name in alpha beta gamma; do
        echo m016 >"$WORK/part-$name"; echo "$s016" >"$WORK/src-$name"
        jn_resident_add "$name" "Owns the 016 $name change."
    done
    for name in hosta mixed olddb hostb disk memory dbase room; do
        echo write >"$WORK/part-$name"; jn_resident_add "$name" "Owns the $name change."
    done
    for name in binda bindb; do
        echo w035 >"$WORK/part-$name"; jn_resident_add "$name" "Owns the 035 change."
    done

    m016=$(jn_mission_add "016 merged candidates" --source "$s016")
    m020=$(jn_mission_add "020 host faults" --source "$source")
    m018=""
    for name in disk memory dbase room; do m018="$m018 $(jn_mission_add "018 $name" --source "$source")"; done
    m035a=$(jn_mission_add "035 a verdict binds its inputs (A)" --source "$source")
    m035b=$(jn_mission_add "035 a verdict binds its inputs (B)" --source "$source")
    start_loop

    task_alpha=$(jn_task_assign "$m016" resident alpha "Add field c to Facts. BB:FIELDS a b c")
    task_beta=$(jn_task_assign "$m016" resident beta "Add a test that builds Facts. BB:USE")
    task_gamma=$(jn_task_assign "$m016" resident gamma "Add a broken initializer. BB:BREAK")
    [ "$task_alpha" -lt "$task_beta" ] && [ "$task_beta" -lt "$task_gamma" ] || harness "016 task order"
    for name in hosta mixed olddb hostb; do
        eval "t_$name=\$(jn_task_assign \"\$m020\" resident \"\$name\" \"Write your file. BB:WRITE\")"
    done
    [ "$t_hosta" -lt "$t_mixed" ] && [ "$t_mixed" -lt "$t_olddb" ] && [ "$t_olddb" -lt "$t_hostb" ] || harness "020 task order"
    all_018=""
    # shellcheck disable=SC2086
    set -- $m018
    for name in disk memory dbase room; do
        all_018="$all_018 $(jn_task_assign "$1" resident "$name" "Write your file. BB:WRITE")"; shift
    done
    task_a=$(jn_task_assign "$m035a" resident binda "Write your file. BB:WRITE:one")
    task_b=$(jn_task_assign "$m035b" resident bindb "Write your file. BB:WRITE:two")

    deadline=$(($(now) + 240))
    for id in $task_alpha $task_beta $task_gamma $t_hosta $t_mixed $t_olddb $t_hostb $all_018 $task_a $task_b; do
        until [ "$(jn_task_state "$id")" = reported ]; do
            [ "$(now)" -lt "$deadline" ] || harness "lane a tasks not reported within 240 s ($(jn_tasks_line))"
            sleep 1
        done
    done
    for part in part_016 part_020 part_018 part_035 classes_hold; do "$part"; done
    P=""
    echo "j10: lane a: 016, 020, 018 and 035 passed"
}

part_016() {
    P=$WORK/p016
    mkdir -p "$P"
    source=$s016 mission=$m016 base=$(git --git-dir="$s016" rev-parse main)
    : >"$P/judged.log"
    : >"$P/passes.log"
    jn_make_stub_gate "$P/gate"

    cat >"$P/build.sh" <<'EOF'
#!/bin/sh
dir=$1 commit=$2
fields=$(git --git-dir="$dir" show "$commit:struct.txt" 2>/dev/null) || { echo "error: struct.txt is missing"; exit 1; }
status=0
for path in $(git --git-dir="$dir" ls-tree -r --name-only "$commit" uses/); do
    used=$(git --git-dir="$dir" show "$commit:$path")
    for f in $fields; do
        case " $used " in *" $f "*) ;; *) echo "error[E0063]: missing field \`$f\` in initializer of \`Facts\`"; echo " --> $path:1"; status=1 ;; esac
    done
    for f in $used; do
        case " $fields " in *" $f "*) ;; *) echo "error[E0560]: struct \`Facts\` has no field named \`$f\`"; echo " --> $path:1"; status=1 ;; esac
    done
done
exit $status
EOF
    chmod 755 "$P/build.sh"

    cat >"$P/fake-gate.sh" <<EOF
#!/bin/sh
echo "== candidate: build"
if out=\$('$P/build.sh' "\$1" "\$3" 2>&1); then
    printf '%s\n' "\$out"
    echo "| build: ok"
    printf '%s %s %s accepted\n' "\$(date +%s)" "\$2" "\$3" >>'$P/judged.log'
    printf '{"verdict":"accepted"}\n' >"\$SPAWN_GATE_VERDICT"
    echo '{"verdict":"accepted"}'
else
    printf '%s\n' "\$out" | sed 's/^/| tests: /'
    printf '%s %s %s rejected\n' "\$(date +%s)" "\$2" "\$3" >>'$P/judged.log'
    printf '{"verdict":"rejected","reason":"candidate tests do not build"}\n' >"\$SPAWN_GATE_VERDICT"
    echo '{"verdict":"rejected","reason":"candidate tests do not build"}'
fi
EOF
    chmod 755 "$P/fake-gate.sh"

    integrate_once() {
        before_count=$(jn_mcol "$mission" gate_rejections)
        before_event=$(jn_last_event)
        jn_integrate_once "$P/fake-gate.sh" "$WORK/integrator" "$P/integrate.log"
        verdicts=$(sql "select e.id || ' ' || (e.kind -> 'detail' -> 'record' ->> 'id') || ' ' || (e.kind -> 'detail' -> 'record' ->> 'verdict')
                          from spawn_events e where e.session_id = 'session_control'
                           and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
                           and e.kind -> 'detail' -> 'record' ->> 'verdict' <> 'stale' and e.id > $before_event order by e.id" | tr '\n' ';')
        printf '%s %s -> %s %s\n' "$before_event" "$before_count" "$(jn_mcol "$mission" gate_rejections)" "$verdicts" >>"$P/passes.log"
    }
    counted() {
        pass=$(grep -E "[ ;]$1 [0-9]+ [a-z]+(;|\$)" "$P/passes.log" | head -1 || true)
        [ -n "$pass" ] || harness "no pass recorded event $1"
        # shellcheck disable=SC2086
        set -- $pass
        [ "$(printf '%s\n' "$pass" | cut -d' ' -f5- | tr ';' '\n' | grep -c . || true)" -eq 1 ] || harness "multi-verdict pass: $pass"
        echo "$2 $4"
    }
    holder() {
        for dir in "$source" "$WORK"/integrator/.sources/*.git; do
            git --git-dir="$dir" cat-file -e "$1^{commit}" 2>/dev/null && { echo "$dir"; return 0; }
        done
        echo "$source"
    }
    wait_verdict() {
        deadline=$(($(now) + 120))
        until verdict=$(jn_first_verdict "$1" "$2") && [ -n "$verdict" ]; do
            [ "$(now)" -lt "$deadline" ] || harness "task #$1 got no verdict within 120 s"
            integrate_once
            sleep 0.5
        done
    }

    [ "$(git --git-dir="$source" rev-parse main)" = "$base" ] || harness "main moved before pass"
    for name in alpha beta gamma; do
        git --git-dir="$source" merge-base --is-ancestor "$base" "refs/heads/spawn/agent_resident_$name" || harness "$name lacks M0"
    done
    gate_on "$mission" "$P/gate"

    wait_landed "$task_alpha" 120 "016 alpha"
    alpha_landing=$(jn_ctrl_field "$task_alpha" task.landed to)
    [ -n "$alpha_landing" ] || harness "alpha task.landed missing"
    main1=$(git --git-dir="$source" rev-parse main)
    [ "$(git --git-dir="$source" show "$main1:struct.txt")" = "a b c" ] || harness "main1 missing field c"
    landed_at=$(q "select max(id) from spawn_events where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'task.landed' and kind -> 'detail' -> 'record' ->> 'id' = '$task_alpha'")
    [ "$(jn_mcol "$mission" gate_rejections)" = 0 ] || harness "rejections != 0 after alpha"

    beta_head=$(git --git-dir="$source" rev-parse "refs/heads/spawn/agent_resident_beta")
    gamma_head=$(git --git-dir="$source" rev-parse "refs/heads/spawn/agent_resident_gamma")
    "$P/build.sh" "$source" "$beta_head" >/dev/null || harness "beta head broken alone"
    ! "$P/build.sh" "$source" "$gamma_head" >/dev/null || harness "gamma head builds alone"
    git --git-dir="$source" merge-base --is-ancestor "$main1" "$beta_head" && harness "beta already has main1"

    echo "j10: [016 (1)(2)] beta: incompatible, not counted, record says why"
    wait_verdict "$task_beta" "$landed_at"
    # shellcheck disable=SC2086
    set -- $verdict
    beta_event=$1 beta_verdict=$2
    # shellcheck disable=SC2046
    set -- $(counted "$beta_event")
    [ "$beta_verdict" = incompatible ] || fail "(1) beta gated '$beta_verdict' ($(jn_control_field "$beta_event" reason)), not incompatible"
    [ "$2" = "$1" ] || fail "(1) incompatible moved gate_rejections $1 -> $2"
    case "$(jn_task_state "$task_beta")" in revise | delivered) ;; *) fail "(1) beta state $(jn_task_state "$task_beta")" ;; esac
    assert_eq "$(jn_mcol "$mission" halted)" "" "(1) halt after beta"

    cand=$(jn_control_field "$beta_event" candidate) head=$(jn_control_field "$beta_event" head)
    head_base=$(jn_control_field "$beta_event" head_base) vbase=$(jn_control_field "$beta_event" base) note=$(jn_control_field "$beta_event" note)
    [ -n "$cand" ] && [ -n "$head" ] && [ -n "$head_base" ] || fail "(2) beta record missing candidate/head/head_base"
    jn_expect_fields "$beta_event" "(2)" base="$main1" head_verdict=accepted
    dir=$(holder "$cand")
    assert_eq "$(git --git-dir="$dir" rev-parse --verify -q "$cand^2" || echo none)" "$head" "(2) cand^2"
    assert_eq "$(git --git-dir="$dir" rev-parse --verify -q "$cand^1" || echo none)" "$main1" "(2) cand^1"
    git --git-dir="$source" merge-base --is-ancestor "$head" "refs/heads/spawn/agent_resident_beta" || fail "(2) head not on beta"
    assert_eq "$(git --git-dir="$dir" merge-base "$head" "$vbase")" "$head_base" "(2) head_base"
    grep -q "^[0-9]* $vbase $cand rejected\$" "$P/judged.log" || fail "(2) merged candidate not rejected"
    grep -q "^[0-9]* $head_base $head accepted\$" "$P/judged.log" || fail "(2) head alone not accepted"
    main_commits=$(q "select string_agg(c, ' ') from spawn_events,
        jsonb_array_elements_text(case when jsonb_typeof(kind -> 'detail' -> 'record' -> 'main_commits') = 'array'
                                       then kind -> 'detail' -> 'record' -> 'main_commits' else '[]'::jsonb end) c
        where id = $beta_event")
    assert_contains " $main_commits " " $alpha_landing " "(2) main_commits"
    short=$(printf '%s' "$alpha_landing" | cut -c1-7)
    assert_contains "$note" "missing field \`c\` in initializer of \`Facts\`" "(2) note compiler line"
    assert_contains "$note" "$short" "(2) note alpha commit"

    echo "j10: [016 (4)] gamma: broken alone -> rejected and counted"
    wait_verdict "$task_gamma" "$landed_at"
    # shellcheck disable=SC2086
    set -- $verdict
    gamma_event=$1
    assert_eq "$2" rejected "(4) gamma verdict"
    # shellcheck disable=SC2046
    set -- $(counted "$gamma_event")
    assert_eq "$2" "$(($1 + 1))" "(4) gate_rejections after gamma"
    [ "$(grep -c " $gamma_head rejected\$" "$P/judged.log" || true)" -ge 1 ] || fail "(4) gamma head never judged alone"

    echo "j10: [016 (3)(5)] beta gets note, adapts, and lands"
    verdict_ms=$(jn_rec_ms "$beta_event")
    revision() {
        q "select id from spawn_commands where session_id = 'session_resident_beta' and principal = 'spawn-dispatch'
              and action ->> 'type' = 'input' and state = 'finished' and succeeded
              and created_at_ms >= $verdict_ms and action ->> 'text' like '%Task #$task_beta%' order by id limit 1"
    }
    has_rev() { [ -n "$(revision)" ]; }
    jn_wait_for 150 1 has_rev || fail "(3) nothing delivered to beta within 150 s ($(jn_task_state "$task_beta"))"
    text=$(sql "select action ->> 'text' from spawn_commands where id = $(revision)")
    assert_contains "$text" "Task #$task_beta" "(3) beta revision task"
    assert_contains "$text" "missing field \`c\` in initializer of \`Facts\`" "(3) beta revision compiler line"
    assert_contains "$text" "$short" "(3) beta revision alpha commit"

    jn_wait_for 60 0.5 grep -q "^revision [0-9]* beta\$" "$WORK/engine.log" || harness "beta never took revision"
    : >"$WORK/fix-beta"
    deadline=$(($(now) + 240))
    until [ "$(jn_task_state "$task_beta")" = landed ]; do
        [ "$(now)" -lt "$deadline" ] || fail "(5) beta did not land within 240 s"
        [ -z "$(jn_mcol "$mission" halted)" ] || fail "(5) mission halted: $(jn_mcol "$mission" halted)"
        integrate_once
        sleep 0.5
    done
    assert_eq "$(jn_mcol "$mission" halted)" "" "(5) halt after beta landed"
    main2=$(git --git-dir="$source" rev-parse main)
    "$P/build.sh" "$source" "$main2" >/dev/null || fail "(5) main2 does not build"
    assert_eq "$(git --git-dir="$source" show "$main2:uses/beta.txt")" "a b c" "(5) uses/beta.txt on main"
    gate_off "$mission"
}

part_020() {
    P=$WORK/p020
    mkdir -p "$P"
    source=$WORK/source.git mission=$m020
    : >"$P/judged.log"
    : >"$P/integrate.log"
    jn_make_stub_gate "$P/gate"

    pglog=$P/postgres.log
    old=$(date -u -d '-1 hour' '+%Y-%m-%d %H:%M:%S.000 UTC' 2>/dev/null) ||
        old=$(date -u -r $(($(date +%s) - 3600)) '+%Y-%m-%d %H:%M:%S.000 UTC')
    {
        printf '%s [1] LOG:  server process (PID 311) was terminated by signal 11: Segmentation fault\n' "$old"
        printf '%s [1] LOG:  terminating any other active server processes\n' "$old"
        printf '%s [1] LOG:  all server processes terminated; reinitializing\n' "$old"
        printf '%s [1] LOG:  database system is ready to accept connections\n' "$old"
    } >"$pglog"

    cat >"$P/fake-gate.sh" <<EOF
#!/bin/sh
has() { git --git-dir="\$1" cat-file -e "\$3:\$4" 2>/dev/null; }
accept() {
    printf '%s %s %s\n' "\$(date +%s)" "\$1" "\$cand" >>'$P/judged.log'
    echo "== candidate: build"; echo "| build: ok"
    printf '{"verdict":"accepted"}\n' >"\$SPAWN_GATE_VERDICT"; echo '{"verdict":"accepted"}'; exit 0
}
reject() {
    printf '%s %s %s\n' "\$(date +%s)" "\$1" "\$cand" >>'$P/judged.log'
    printf '{"verdict":"rejected","reason":"regression: check-tests.sh fails on the candidate"}\n' >"\$SPAWN_GATE_VERDICT"
    echo "| stage gate rejected 1200ms regression: check-tests.sh must still pass"
    echo '{"verdict":"rejected","reason":"regression: check-tests.sh fails on the candidate"}'; exit 0
}
fails() {
    t=\$1; shift
    echo "| ---- \$t stdout ----"; echo "| thread '\$t' panicked at crates/spawn-postgres/tests/common/mod.rs:31:10:"
    for text in "\$@"; do echo "| \$text"; done
    echo "| note: run with \\\`RUST_BACKTRACE=1\\\` environment variable to display a backtrace"; echo "| --"
}
failed() { echo "| FAILED \$1: \$2"; }
header() { echo "== candidate: build"; echo "| build: ok"; echo "| stage gate ok 900ms candidate: build"; echo "| == regression: check-tests.sh must still pass"; }
cand=\$3
REFUSED='connect to the test database: error connecting to server: Connection refused (os error 111)'
CRASHED='called \`Result::unwrap()\` on an \`Err\` value: Error { kind: Db, cause: Some(DbError { severity: "FATAL", parsed_severity: Some(Fatal), code: SqlState(E57P02), '
CRASHED="\${CRASHED}message: \"terminating connection because of crash of another server process\" }) }"
RECOVERING='db error: FATAL: the database system is in recovery mode'
LOST_OID='called \`Result::unwrap()\` on an \`Err\` value: Database("db error: ERROR: could not open relation with OID 16421")'
LOST_CACHE='db error: ERROR: cache lookup failed for relation 16388'
if has "\$1" "\$2" "\$3" hostb.txt; then
    n=\$(( \$(cat '$P/hostB-runs' 2>/dev/null || echo 0) + 1 )); echo "\$n" >'$P/hostB-runs'
    if [ "\$n" -eq 1 ]; then
        header; fails sources::tests::lists_every_source "\$REFUSED"; fails stalls::delivery_is_measured_from_its_record "\$RECOVERING"
        echo "| test result: FAILED. 41 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.02s"; reject hostB-\$n
    elif [ "\$n" -eq 2 ]; then
        sleep 1; stamp=\$(date -u '+%Y-%m-%d %H:%M:%S.%3N UTC')
        {
            printf '%s [1] LOG:  server process (PID 4242) was terminated by signal 11: Segmentation fault\n' "\$stamp"
            printf '%s [1] DETAIL:  Failed process was running: select * from spawn_claim(\$1)\n' "\$stamp"
            printf '%s [1] LOG:  terminating any other active server processes\n' "\$stamp"
            printf '%s [1] LOG:  all server processes terminated; reinitializing\n' "\$stamp"
        } >>'$pglog'
        sleep 1; header
        failed merges::tests::a_conflict_is_recorded "\$LOST_OID"; failed sources::tests::lists_every_source "\$LOST_CACHE"
        fails merges::tests::a_conflict_is_recorded "\$LOST_OID"; fails sources::tests::lists_every_source "\$LOST_CACHE"
        echo "| test result: FAILED. 41 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.40s"; reject hostB-\$n
    fi
    accept hostB-\$n
fi
if has "\$1" "\$2" "\$3" olddb.txt; then
    header; fails merges::tests::a_conflict_is_recorded "\$LOST_OID"; fails sources::tests::lists_every_source "\$LOST_CACHE"
    echo "| test result: FAILED. 41 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.40s"; reject olddb
fi
if has "\$1" "\$2" "\$3" mixed.txt; then
    header; failed api::tests::claims_in_order "\$REFUSED"; failed control::tests::the_fold_replays "\$CRASHED"
    failed integrate::tests::a_landing_moves_main_once 'assertion \`left == right\` failed: the landing moved main'
    fails api::tests::claims_in_order "\$REFUSED"; fails control::tests::the_fold_replays "\$CRASHED"; reject mixed
fi
if has "\$1" "\$2" "\$3" hosta.txt && [ ! -e '$P/fixed-hostA' ]; then
    header; failed api::tests::claims_in_order "\$REFUSED"; failed control::tests::the_fold_replays "\$CRASHED"
    failed stalls::tests::delivery_is_measured_from_its_record "\$RECOVERING"; fails api::tests::claims_in_order "\$REFUSED"; reject hostA
fi
accept accept
EOF
    chmod 755 "$P/fake-gate.sh"

    BACKOFF_SECS=5
    runs_of() { grep -c " $1 " "$P/judged.log" || true; }
    run_after() { awk -v name="$1" -v t="$2" '$2 == name && $1 >= t { print $1; exit }' "$P/judged.log"; }
    integrate_once() {
        jn_integrate_once "$P/fake-gate.sh" "$WORK/integrator" "$P/integrate.log" \
            "SPAWN_TEST_DATABASE_URL=$TEST_URL" "SPAWN_TEST_DATABASE_LOG=$pglog" \
            "SPAWN_GATE_HOST_FAULT_BACKOFF_SECS=$BACKOFF_SECS"
    }

    for name in hosta mixed olddb hostb; do
        git --git-dir="$source" cat-file -e "refs/heads/spawn/agent_resident_$name:$name.txt" 2>/dev/null || harness "$name lacks $name.txt"
    done
    gate_on "$mission" "$P/gate"

    echo "j10: [020 (1)(2)] hostA: connection errors -> host_fault, backoff, then lands"
    start=$(jn_last_event) rev_b=$(jn_tcol "$t_hosta" revisions) ab_b=$(jn_mcol "$mission" gate_aborts)
    judge_next_col "$t_hosta" "$start" gate_rejections
    [ "$verdict" = host_fault ] || fail "(1) hostA gated '$verdict', not host_fault"
    assert_eq "$after" "$before" "(1) gate_rejections"
    assert_eq "$(jn_task_state "$t_hosta")" reported "(1) hostA state"
    assert_eq "$(jn_tcol "$t_hosta" revisions)" "$rev_b" "(1) hostA revisions"
    jn_expect_mcols "$mission" "(1)" gate_aborts="$ab_b" halted="" gate_host_faults=1
    due=$(jn_control_field "$event" due_ms)
    jn_expect_fields "$event" "(1)" evidence=failures host_faults=1 escalate=false \
        backoff_ms=$((BACKOFF_SECS * 1000)) due_ms=$(($(jn_rec_ms "$event") + BACKOFF_SECS * 1000))
    assert_eq "$(q "select string_agg(f ->> 'test', ' ' order by f ->> 'test') from spawn_events, jsonb_array_elements(kind -> 'detail' -> 'record' -> 'failures') f where id = $event")" \
        "api::tests::claims_in_order control::tests::the_fold_replays stalls::tests::delivery_is_measured_from_its_record" "(1) failing tests"

    : >"$P/fixed-hostA"
    judge_next_col "$t_hosta" "$event" gate_rejections
    assert_eq "$verdict" accepted "(2) hostA after fix"
    jn_check_due "$(run_after accept 0)" "$((due / 1000))" "(2) re-judged"
    assert_eq "$(runs_of accept)" 1 "(2) accepted runs"
    wait_landed "$t_hosta" 60 "(2)"
    assert_eq "$(jn_mcol "$mission" gate_host_faults)" 0 "(2) host_faults reset"

    echo "j10: [020 (3)(4)] mixed and olddb -> rejected"
    for spec in "$t_mixed:mixed:(3)" "$t_olddb:olddb:(4)"; do
        tid=${spec%%:*} rest=${spec#*:}
        judge_next_col "$tid" "$start" gate_rejections
        [ "$verdict" = rejected ] || fail "${rest#*:} ${rest%%:*} gated '$verdict', not rejected"
        assert_eq "$after" "$((before + 1))" "${rest#*:} gate_rejections"
    done
    assert_eq "$(jn_mcol "$mission" gate_host_faults)" 0 "(4) host_faults"

    echo "j10: [020 (5)] hostB: two host_faults escalated, never halted"
    jn_wait_for 120 0.5 jn_session_waiting session_supervisor || harness "supervisor never waiting"
    judge_next_col "$t_hostb" "$start" gate_rejections
    [ "$verdict" = host_fault ] || fail "(5) hostB #1 gated '$verdict', not host_fault"
    assert_eq "$after" "$before" "(5) rejections #1"
    jn_expect_fields "$event" "(5) #1" host_faults=1 backoff_ms=$((BACKOFF_SECS * 1000))
    due=$(jn_control_field "$event" due_ms) first=$event

    judge_next_col "$t_hostb" "$event" gate_rejections
    [ "$verdict" = host_fault ] || fail "(5) hostB #2 gated '$verdict', not host_fault"
    jn_check_due "$(run_after hostB-2 0)" "$((due / 1000))" "(5) hostB #2"
    assert_eq "$after" "$before" "(5) rejections #2"
    assert_contains "$(jn_control_field "$event" crash)" "was terminated by signal 11" "(5) crash lines"
    jn_expect_fields "$event" "(5) #2" evidence=server_log host_faults=2 \
        backoff_ms=$((2 * BACKOFF_SECS * 1000)) due_ms=$(($(jn_rec_ms "$event") + 2 * BACKOFF_SECS * 1000)) escalate=true
    jn_expect_mcols "$mission" "(5) #2" gate_host_faults=2 halted=""
    due=$(jn_control_field "$event" due_ms)
    tag="host gate-host-fault-$event"
    wait_digest_tag "$tag" j10a "(5) two host_faults not escalated within 60 s"
    line=$(jn_digest_text "$tag" | grep -F "task #$t_hostb" | head -n 1)
    assert_contains "$line" "task #$t_hostb" "(5) escalation task"
    assert_contains "$line" "was terminated by signal 11" "(5) escalation crash"

    judge_next_col "$t_hostb" "$event" gate_rejections
    assert_eq "$verdict" accepted "(5) hostB #3 accepted"
    jn_check_due "$(run_after hostB-3 0)" "$((due / 1000))" "(5) hostB #3"
    wait_landed "$t_hostb" 60 "(5)"
    jn_expect_mcols "$mission" "(5)" gate_host_faults=0 halted=""
    assert_eq "$(jn_digest_count 'host gate-host-fault-%')" 1 "(5) host-fault escalations"
    assert_eq "$(jn_digest_count "host gate-host-fault-$first")" 0 "(5) no escalation on first"
    gate_off "$mission"
}

part_018() {
    P=$WORK/p018
    mkdir -p "$P"
    : >"$P/integrate.log"
    jn_make_accept_gate "$P/gate" "$P/fake-gate.sh" "$P/judged.log"

    runs() { grep -c . "$P/judged.log" || true; }
    integrate_once() { jn_integrate_once "$P/fake-gate.sh" "$WORK/integrator" "$P/integrate.log" "$@"; }
    phase() {
        what=$1
        shift
        runs_before=$(runs) from=$(jn_last_event) deadline=$(($(now) + 90))
        while :; do
            integrate_once "$@"
            found=$(q "select e.id || ' ' || (e.kind -> 'detail' -> 'record' ->> 'id') || ' ' || (e.kind -> 'detail' -> 'record' ->> 'verdict')
                         from spawn_events e where e.session_id = 'session_control'
                          and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
                          and e.kind -> 'detail' -> 'record' ->> 'verdict' <> 'stale' and e.id > $from order by e.id limit 1")
            [ -z "$found" ] || break
            [ "$(now)" -lt "$deadline" ] || harness "($what) no gate record within 90 s"
            sleep 0.5
        done
        # shellcheck disable=SC2086
        set -- $found
        event=$1 task=$2 verdict=$3
        recs=$(q "select count(*) from spawn_events where session_id = 'session_control' and id > $from
            and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' and kind -> 'detail' -> 'record' ->> 'verdict' <> 'stale'")
        [ "$recs" -eq 1 ] || fail "($what) pass recorded $recs gate outcomes, expected 1"
    }
    held_back() {
        [ "$verdict" = no_room ] || fail "($1) $3 gated '$verdict', not no_room"
        assert_eq "$(runs)" "$runs_before" "($1) gate runs"
        assert_eq "$(jn_control_field "$event" check)" "$2" "($1) check"
        assert_eq "$(jn_task_state "$task")" reported "($1) state"
        jn_expect_mcols "$(jn_tcol "$task" mission_id)" "($1)" \
            gate_rejections=0 gate_aborts=0 gate_room_task="$task" gate_room_waits=1
        measured=$(jn_control_field "$event" measured)
        reason=$(jn_control_field "$event" reason)
    }
    assert_num() { case "$1" in '' | *[!0-9]*) fail "$2 not numeric: [$1]" ;; esac; }

    for id in $m018; do gate_on "$id" "$P/gate"; done
    ok_disk=SPAWN_GATE_MIN_FREE_GB=0 ok_memory=SPAWN_GATE_MIN_FREE_MEMORY_MB=1 ok_db="SPAWN_TEST_DATABASE_URL=$TEST_URL"
    tmpdir=${TMPDIR:-/tmp}

    echo "j10: [018 (1)-(4)] disk, memory, database no_room then room"
    phase 1 SPAWN_GATE_MIN_FREE_GB=1000000 "$ok_memory" "$ok_db"
    held_back 1 disk "disk < 1000000G"
    assert_num "$measured" "(1) disk measured"
    df_kb=$(df -Pk "$tmpdir" | awk 'NR == 2 { print $4 }')
    jn_expect_fields "$event" "(1) disk" threshold=$((1000000 * 1048576)) free_kb="$measured" min_gb=1000000
    diff_kb=$((measured > df_kb ? measured - df_kb : df_kb - measured))
    [ "$diff_kb" -le 1048576 ] || [ "$diff_kb" -le $((df_kb / 20)) ] || fail "(1) disk measured $measured vs df $df_kb"
    assert_contains "$reason" "SPAWN_GATE_MIN_FREE_GB=1000000" "(1) disk reason"
    assert_contains "$reason" "not a verdict" "(1) disk reason"

    phase 2 "$ok_disk" SPAWN_GATE_MIN_FREE_MEMORY_MB=100000000 "$ok_db"
    held_back 2 memory "memory < 100000000M"
    assert_num "$measured" "(2) memory measured"
    assert_eq "$(jn_control_field "$event" threshold)" 100000000 "(2) memory threshold"
    if [ -r /proc/meminfo ]; then
        avail=$(awk '/^MemAvailable:/ { print int($2 / 1024) }' /proc/meminfo)
        [ -z "$avail" ] || [ "$avail" -le 0 ] || { [ "$measured" -le $((avail * 2)) ] && [ "$measured" -ge $((avail / 2)) ]; } ||
            fail "(2) mem $measured vs $avail"
    fi
    assert_contains "$reason" "$measured" "(2) mem reason"
    assert_contains "$reason" "SPAWN_GATE_MIN_FREE_MEMORY_MB=100000000" "(2) mem reason"

    mkdir -p "$P/nodb"
    nodb=$(printf '%s' "$P/nodb" | sed 's#/#%2F#g')
    phase 3 "$ok_disk" "$ok_memory" "SPAWN_TEST_DATABASE_URL=postgres://bb:bb018secret@$nodb/bb_none"
    held_back 3 database "db unreachable"
    [ -n "$measured" ] && [ -n "$(jn_control_field "$event" threshold)" ] || fail "(3) db measured/threshold empty"
    assert_contains "$reason" "test database" "(3) db reason"
    assert_not_contains "$(q "select (kind -> 'detail' -> 'record')::text from spawn_events where id = $event")" "bb018secret" "(3) db password redacted"

    phase 4 "$ok_disk" "$ok_memory" "$ok_db"
    [ "$verdict" = accepted ] || fail "(4) gated '$verdict', not accepted"
    assert_eq "$(runs)" "$((runs_before + 1))" "(4) gate ran"
    wait_landed "$task" 60 "(4)" "$ok_disk" "$ok_memory" "$ok_db"
    # shellcheck disable=SC2086
    gate_off $m018
}

part_035() {
    P=$WORK/p035
    mkdir -p "$P"
    : >"$P/judged.log"
    : >"$P/integrate.log"
    ctl=$P/ctl gate=$ctl/rsi/scenarios
    mkdir -p "$gate/sub"
    printf '%s\n' "$(printf 'bb-035-controller' | sha1sum | cut -c1-40)" >"$ctl/.controller"
    jn_make_stub_gate "$gate"
    printf 'a file in a subdirectory: part of the set\n' >"$gate/sub/notes"
    toolchain="rustc 1.95.0-bb cargo 1.95.0-bb psql 16.bb server 160099"

    cat >"$P/fake-gate.sh" <<EOF
#!/bin/sh
has() { git --git-dir="\$1" cat-file -e "\$2:\$3" 2>/dev/null; }
repo=\$1 base=\$2 cand=\$3
note() { printf '%s %s %s %s %s %s\n' "\$(date +%s%3N)" "\$1" "\$3" "\$4" "\$5" "\${6:--}" >>'$P/judged.log'; }
setup() { echo "| == setup"; echo "| base cache: toolchain $toolchain"; echo "| == base: build"; echo "| build: ok"; echo "| stage gate ok 10512ms base: build"; }
verdict() {
    if [ "\$1" = rejected ]; then json="{\"verdict\":\"rejected\",\"reason\":\"\$2\"}"; else json='{"verdict":"accepted"}'; fi
    echo "| == candidate: build"; echo "| stage gate ok 900ms candidate: build"
    printf '%s\n' "\$json" >"\$SPAWN_GATE_VERDICT"; echo "\$json"; exit 0
}
if has "\$repo" "\$cand" two.txt; then note task-b "\$@"; setup; echo "| check-ok.sh failed"; verdict rejected "scenario fails on the candidate"; fi
if has "\$repo" "\$cand" one.txt; then
    n=\$(( \$(cat '$P/runs-a' 2>/dev/null || echo 0) + 1 ))
    echo "\$n" >'$P/runs-a'
    case "\$n" in
    1) note a-1 "\$@"; setup; echo "| == base: 011.sh"; echo "| 011.sh exited 2, then 1 on the base"
       json="{\"host_fault\":true,\"scenario\":\"011.sh\",\"on\":\"base\",\"runs\":\"2, then 1\",\"reason\":\"011.sh exited 2, then 1 on the base\",\"base\":\"\$base\",\"candidate\":\"\$cand\"}"
       printf '%s\n' "\$json" >"\$SPAWN_GATE_VERDICT"; echo "\$json"; exit 6 ;;
    2) note a-2 "\$@"; echo "gate: SPAWN_GATE_MIN_FREE_GB is a whole number, not 'x'" >&2; exit 3 ;;
    *) note "a-\$n" "\$@"; setup; verdict accepted ;;
    esac
fi
note other "\$@"; verdict accepted
EOF
    chmod 755 "$P/fake-gate.sh"

    integrate_once() {
        jn_integrate_once "$P/fake-gate.sh" "$WORK/integrator" "$P/integrate.log" \
            "SPAWN_TEST_DATABASE_URL=$TEST_URL" SPAWN_GATE_HOST_FAULT_BACKOFF_SECS=2
    }

    start=$(jn_last_event) rej_a=$(jn_mcol "$m035a" gate_rejections) rej_b=$(jn_mcol "$m035b" gate_rejections)
    gate_on "$m035a" "$gate"
    gate_on "$m035b" "$gate"

    echo "j10: [035 (1)-(4)] class for host_fault, aborted, accepted, rejected"
    mission=$m035a
    prev=$start
    for step in "1:host_fault:infrastructure" "2:aborted:infrastructure" "3:accepted:code"; do
        num=${step%%:*} rest=${step#*:} want_v=${rest%%:*} want_c=${rest#*:}
        judge_next_col "$task_a" "$prev" gate_rejections
        prev=$event
        [ "$verdict" = "$want_v" ] || harness "035 ($num) got $verdict"
        expect_eq "$(jn_control_field "$event" class)" "$want_c" "($num) class"
        expect_eq "$(jn_mcol "$m035a" gate_rejections)" "$rej_a" "($num) rejections"
    done
    wait_landed "$task_a" 60 "(3)"

    mission=$m035b
    judge_next_col "$task_b" "$start" gate_rejections
    [ "$verdict" = rejected ] || harness "035 (4) got $verdict"
    expect_eq "$(jn_control_field "$event" class)" code "(4) class"
    expect_eq "$(jn_mcol "$m035b" gate_rejections)" "$((rej_b + 1))" "(4) rejections"
    gate_off "$m035a" "$m035b"
}

# --- Lane B: 008 (b) then 033 --------------------------------------------------

lane_b() {
    lane_world b
    part_008b
    part_033
    classes_hold
    P=""
    echo "j10: lane b: 008 (b) and 033 passed"
}

part_008b() {
    P=$WORK/p008
    mkdir -p "$P/git-no-attr-source" "$P/host" "$WORK/integrator"
    cat >"$P/git-no-attr-source/git" <<EOF
#!/bin/sh
attr="" merge=""
for arg in "\$@"; do
  case "\$arg" in --attr-source=*) attr=\$arg ;; merge-tree) merge=1 ;; esac
done
if [ -n "\$attr" ] && [ -n "\$merge" ]; then
  echo "unknown option: \$attr" >&2
  echo "usage: git [-v | --version] [-h | --help] [-C <path>] [-c <name>=<value>]" >&2
  exit 129
fi
exec '$real_git' "\$@"
EOF
    chmod 755 "$P/git-no-attr-source/git"

    source=$P/source.git default=$P/default.git
    jn_seed_bares "$P/seed" "$source" "$default"
    jn_make_accept_gate "$P/gate" "$P/fake-gate.sh" "$P/judged.log"
    jn_write_put_engine "$P/claude" "$P/engine.log"

    SPAWN_DATABASE_URL="$server_url/$SPAWN_DB_NAME"
    SPAWN_GIT_REPO=$default SPAWN_CLAUDE_PROGRAM=$P/claude SPAWN_CLAUDE_PROJECTS=$P/projects SPAWN_WORKER=worker-bb
    export SPAWN_DATABASE_URL SPAWN_GIT_REPO SPAWN_CLAUDE_PROGRAM SPAWN_CLAUDE_PROJECTS SPAWN_WORKER
    jn_init_db_retry

    mission=$(jn_mission_add "008 landing" --source "$source" --gate "$P/gate" --accept gate)
    task=$(jn_task_assign "$mission" ephemeral x "work of x")
    agent=$(jn_tcol "$task" agent_id) session=$(jn_tcol "$task" session_id)
    capture "$SPAWN_BIN" submit --agent "$agent" --session "$session" --key kx1 --action '{"type":"start","engine":"claude","prompt":"put X.txt from-x exit"}'
    [ "$status" -eq 0 ] || harness "submit failed: $(err)"
    deadline=$(($(now) + 180))
    while [ "$(q "select count(*) from agent_executions where session_id = '$session' and ended_at_ms is not null")" -lt 1 ]; do
        capture env SPAWN_WORKSPACE_ROOT="$P/host" "$SPAWN_BIN" tick
        [ "$status" -eq 0 ] || fail "tick exited $status: $(err)"
        [ "$(now)" -lt "$deadline" ] || harness "008b worker did not end"
        sleep 0.25
    done
    grep -qx "X.txt from-x" "$P/engine.log" 2>/dev/null || harness "engine did not write X.txt"
    git -C "$P/seed" pull -q "$source" main
    printf 'other\n' >"$P/seed/OTHER.txt"
    git -C "$P/seed" add -A
    git -C "$P/seed" commit -qm "main moves"
    git -C "$P/seed" push -q "$source" main:main
    moved=$(git --git-dir="$source" rev-parse main)

    cmd=$(q "select id from spawn_commands where idempotency_key = 'kx1'")
    [ "$(q "select spawn_task_delivered($task, $cmd)")" = t ] || harness "not delivered"
    [ "$(q "select spawn_task_reported($task, 'done')")" = t ] || harness "not reported"

    echo "j10: [008 (b)] a merge git cannot run is no conflict"
    capture env PATH="$P/git-no-attr-source:$PATH" -u SPAWN_TEST_DATABASE_URL \
        SPAWN_GATE="$P/fake-gate.sh" SPAWN_GATE_MIN_FREE_GB=0 SPAWN_GATE_MIN_FREE_MEMORY_MB=1 \
        "$SPAWN_BIN" integrate --once --root "$WORK/integrator"
    output="$(out) $(err)"
    assert_eq "$(jn_ctrl_count "$task" task.gated)" 0 "(b) gate verdicts"
    assert_eq "$(jn_task_state "$task")" reported "(b) state"
    assert_eq "$(jn_tcol "$task" revisions)" 0 "(b) revisions"
    assert_contains "$output" "unknown option" "(b) git error shown"
    assert_eq "$(git --git-dir="$source" rev-parse main)" "$moved" "(b) main unchanged"

    jn_integrate_once "$P/fake-gate.sh" "$WORK/integrator" "$P/integrate.log"
    assert_eq "$(jn_task_state "$task")" landed "(b) landed once git works"
    assert_eq "$(git --git-dir="$source" show main:X.txt 2>/dev/null || echo missing)" from-x "(b) X.txt"
    assert_eq "$(git --git-dir="$source" show main:OTHER.txt 2>/dev/null || echo missing)" other "(b) OTHER.txt"
    herdr_kill_server
}

part_033() {
    P=$WORK/p033
    mkdir -p "$P"
    repo=$WORK/repo.git source=$WORK/source.git
    jn_seed_bares "$WORK/seed" "$repo" "$source"
    jn_make_stub_gate "$P/gate"
    : >"$P/judged.log"
    : >"$P/integrate.log"

    cat >"$P/fake-gate.sh" <<EOF
#!/bin/sh
has() { git --git-dir="\$1" cat-file -e "\$3:\$4" 2>/dev/null; }
cand=\$3
note() { printf '%s %s %s\n' "\$(date +%s%3N)" "\$1" "\$cand" >>'$P/judged.log'; }
accept() { note "\$1"; echo "| == candidate: build"; echo "| stage gate ok 900ms candidate: build"; printf '{"verdict":"accepted"}\n' >"\$SPAWN_GATE_VERDICT"; echo '{"verdict":"accepted"}'; exit 0; }
gate_time() { echo "| gate time: base 141 s (2 scenario runs, 19 results from the cache), candidate 0 s, setup \$1 s (exports, socket scan, static checks), total \$((\$1 + 141)) s"; }
build() { echo "| == base: build"; echo "| build: ok"; echo "| stage gate ok 10512ms base: build"; }
disagrees() {
    build; echo "| == base: 011.sh"
    echo "| blackbox: (1) coverage: the latest observation of session_resident_core is based on seq 41, its latest fact is seq 44"
    echo "| stage gate exit 1 74210ms base: 011.sh"
    echo "| == base: 011.sh again (unsolved needs two runs that agree)"
    [ -z "\${2-}" ] || echo "| | 102.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts"
    echo "| 011: covered within 10 s, delivered within 30 s, no churn"
    echo "| 011.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts"
    echo "| stage gate aborted 66871ms base: 011.sh again (unsolved needs two runs that agree)"
    gate_time "\$1"; exit 4
}
if has "\$1" "\$2" "\$3" flaky.txt; then
    n=\$(( \$(cat '$P/runs' 2>/dev/null || echo 0) + 1 ))
    echo "\$n" >'$P/runs'
    case "\$n" in
    1) note run-1; disagrees 244 nested ;;
    2) note run-2; disagrees 31 ;;
    3) note run-3; disagrees 29 ;;
    4) note run-4; build; echo "| == base: 011.sh"; echo "| 011: harness: init-db failed 5 times"
       echo "| 011.sh exited 2 on the base: a harness error, not a verdict; the gate aborts"
       echo "| stage gate aborted 5120ms base: 011.sh"; gate_time 30; exit 4 ;;
    5) note run-5; build; echo "| == base: 011.sh"; echo "| stage gate exit 1 70112ms base: 011.sh"
       echo "| == base: 011.sh again (unsolved needs two runs that agree)"
       echo "| 011: harness: the database is unreachable"
       echo "| 011.sh exited 1, then 2 on the base: a harness error, not a verdict; the gate aborts"
       echo "| stage gate aborted 12003ms base: 011.sh again (unsolved needs two runs that agree)"; gate_time 28; exit 4 ;;
    *) accept "run-\$n" ;;
    esac
fi
accept other
EOF
    chmod 755 "$P/fake-gate.sh"

    lane_loop_env
    echo write >"$WORK/part-flaky"
    BACKOFF_SECS=4
    run_at() { awk -v name="$1" '$2 == name { print $1; exit }' "$P/judged.log"; }
    integrate_once() {
        jn_integrate_once "$P/fake-gate.sh" "$WORK/integrator" "$P/integrate.log" \
            "SPAWN_TEST_DATABASE_URL=$TEST_URL" "SPAWN_GATE_HOST_FAULT_BACKOFF_SECS=$BACKOFF_SECS"
    }

    mission=$(jn_mission_add "033 a base that disagrees with itself" --source "$source")
    jn_resident_add flaky "Owns the 033 change."
    start_loop
    gate_on "$mission" "$P/gate"
    task=$(jn_task_assign "$mission" resident flaky "Write your file. BB:WRITE")
    flaky_rep() { [ "$(jn_task_state "$task")" = reported ]; }
    jn_wait_for 120 0.5 flaky_rep || harness "033 task #$task not reported"
    jn_wait_for 120 0.5 jn_session_waiting session_supervisor || harness "supervisor never waiting"

    echo "j10: [033 (1)-(4)] 3x base_disagrees -> host_fault, backoff, alert at 3, no halt"
    start=$(jn_last_event) rev_b=$(jn_tcol "$task" revisions) rej_b=$(jn_mcol "$mission" gate_rejections)
    judge_next_col "$task" "$start" gate_aborts "(1)"
    e1=$event t1=$(jn_rec_ms "$e1")
    [ "$verdict" = host_fault ] || measured_fail "(1) gated '$verdict', not host_fault"
    expect_eq "$after" "$before" "(1) aborts"
    expect_eq "$(jn_task_state "$task")" reported "(1) state"
    expect_eq "$(jn_tcol "$task" revisions)" "$rev_b" "(1) revisions"
    expect_eq "$(q "select coalesce((kind -> 'detail' -> 'record' -> 'exits')::text, '') from spawn_events where id = $e1")" "[1, 0]" "(1) exits"
    expect_event_fields "$e1" "(1)" evidence=base_disagrees scenario=011.sh setup_s=244 host_faults=1 \
        escalate=false base_disagrees=1 alert=false backoff_ms=$((BACKOFF_SECS * 1000)) due_ms=$((t1 + BACKOFF_SECS * 1000))
    jn_expect_mcols "$mission" "(1)" gate_rejections="$rej_b" halted="" gate_host_faults=1 gate_base_disagrees=1
    due1=$(jn_control_field "$e1" due_ms)

    judge_next_col "$task" "$e1" gate_aborts "(2)"
    e2=$event t2=$(jn_rec_ms "$e2")
    jn_check_due "$(run_at run-2)" "$due1" "(2)"
    [ "$verdict" = host_fault ] || measured_fail "(3) #2 gated '$verdict', not host_fault"
    expect_eq "$after" "$before" "(3) aborts"
    expect_event_fields "$e2" "(3)" evidence=base_disagrees host_faults=2 escalate=false base_disagrees=2 \
        alert=false backoff_ms=$((2 * BACKOFF_SECS * 1000)) due_ms=$((t2 + 2 * BACKOFF_SECS * 1000))
    jn_expect_mcols "$mission" "(3)" gate_host_faults=2 gate_base_disagrees=2 halted=""
    due2=$(jn_control_field "$e2" due_ms)

    judge_next_col "$task" "$e2" gate_aborts "(4)"
    e3=$event
    jn_check_due "$(run_at run-3)" "$due2" "(4)"
    [ "$verdict" = host_fault ] || measured_fail "(4) #3 gated '$verdict', not host_fault"
    expect_event_fields "$e3" "(4)" host_faults=3 backoff_ms=$((4 * BACKOFF_SECS * 1000)) escalate=false base_disagrees=3 alert=true
    expect_eq "$(jn_mcol "$mission" gate_base_disagrees)" 3 "(4) mission base_disagrees3"
    due3=$(jn_control_field "$e3" due_ms)
    tag="host gate-base-disagrees-$e3"
    if wait_digest_tag "$tag" j10b "(4) 3 base_disagrees not alerted within 60 s"; then
        line=$(jn_digest_text "$tag" | grep -F "task #$task" | head -n 1)
        for need in "task #$task" "011.sh" "1, then 0" "3 in a row"; do
            printf '%s\n' "$line" | grep -qF -- "$need" || measured_fail "(4) alert missing '$need': $line"
        done
    fi
    integrate_once
    sleep 0.3
    integrate_once
    jn_expect_mcols "$mission" "(4)" halted="" gate_aborts=0

    echo "j10: [033 (5)] real base harness errors stay aborted, then run 6 lands"
    judge_next_col "$task" "$e3" gate_aborts "(5)"
    e4=$event
    jn_check_due "$(run_at run-4)" "$due3" "(5)"
    [ "$verdict" = aborted ] || fail "(5) exit 2 gated '$verdict', not aborted"
    assert_eq "$after" "$((before + 1))" "(5) aborts +1"
    jn_expect_mcols "$mission" "(5)" gate_host_faults=0 gate_base_disagrees=0
    judge_next_col "$task" "$e4" gate_aborts "(5)"
    e5=$event
    [ "$verdict" = aborted ] || fail "(5) exit 1,2 gated '$verdict', not aborted"
    assert_eq "$after" "$((before + 1))" "(5) aborts +1"
    judge_next_col "$task" "$e5" gate_aborts "(5)"
    assert_eq "$verdict" accepted "(5) run 6 accepted"
    wait_landed "$task" 60 "(5)"
    jn_expect_mcols "$mission" "(5)" gate_aborts=0 halted=""
    expect_eq "$(jn_digest_count 'host gate-base-disagrees-%')" 1 "(5) base_disagrees alerts"
    expect_eq "$(jn_digest_count 'host gate-host-fault-%')" 0 "(5) no host-fault escalation"
    expect_eq "$(jn_ctrl_count "$mission" mission.halted)" 0 "(5) mission.halted count"
}

# --- run both lanes in parallel ------------------------------------------------

started=$(date +%s)
pid_a="" pid_b=""
lanes=$(mktemp -d) || harness "mktemp failed"
stop_lanes() {
    for pid in $pid_a $pid_b; do kill "$pid" 2>/dev/null || true; done
    for pid in $pid_a $pid_b; do wait "$pid" 2>/dev/null || true; done
    bb_rm_tree "$lanes"
}
trap 'trap - EXIT; set +e; stop_lanes' EXIT
trap 'exit 130' INT TERM

(lane_a) & pid_a=$!
(lane_b) & pid_b=$!

rc_a="" rc_b=""
lane_result() {
    if [ -s "$lanes/$1.rc" ]; then
        wait "$2" 2>/dev/null || true
        cat "$lanes/$1.rc"
    elif ! kill -0 "$2" 2>/dev/null; then
        echo 2
    fi
}
while [ -z "$rc_a" ] || [ -z "$rc_b" ]; do
    [ -n "$rc_a" ] || { rc_a=$(lane_result a "$pid_a"); [ -z "$rc_a" ] || pid_a=""; }
    [ -n "$rc_b" ] || { rc_b=$(lane_result b "$pid_b"); [ -z "$rc_b" ] || pid_b=""; }
    [ -n "$rc_a" ] && [ -n "$rc_b" ] || sleep 1
done
trap - EXIT
bb_rm_tree "$lanes"

if [ "$rc_a" -eq 1 ] || [ "$rc_b" -eq 1 ]; then
    echo "j10: an assertion failed (lane a exit $rc_a, lane b exit $rc_b)" >&2
    exit 1
fi
if [ "$rc_a" -ne 0 ] || [ "$rc_b" -ne 0 ]; then
    echo "j10: harness: lane a exit $rc_a, lane b exit $rc_b" >&2
    exit 2
fi
echo "j10: the verdicts journey passed in $(($(date +%s) - started)) s"
exit 0
