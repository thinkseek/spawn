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

[ -n "${SPAWN_BIN-}" ] && [ -x "$SPAWN_BIN" ] || harness "SPAWN_BIN is not executable"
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
            [ -n "${P-}" ] && [ -s "$P/$log.log" ] && jn_dump_tail "j10: lane $lane $log.log" "$P/$log.log" 15 || true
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
    else code=2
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
      case "$typed" in
      *"BB:WRITE:"*)
        job=${typed#*BB:WRITE:}
        job=${job%%[!a-z]*}
        [ -z "$job" ] || job="file $job" ;;
      esac ;;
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
      file\ *)
        file=${job#file }.txt
        printf '%s wrote %s\n' "$name" "${job#file }" >"$file" ;;
      write)
        file=$name.txt
        printf '%s was here\n' "$name" >"$file" ;;
      esac
      summary=$file
      [ "$part" != m016 ] || summary="$file now names $(cat "$file")"
      report_written "$file" "$src" "$agent" 30 "$summary"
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
wait_landed() {
    wl_t=$1 wl_s=$2 wl_l=$3
    shift 3
    wl_end=$(($(now) + wl_s))
    until [ "$(jn_task_state "$wl_t")" = landed ]; do
        [ "$(now)" -lt "$wl_end" ] || fail "$wl_l: task #$wl_t did not land within $wl_s s"
        integrate_once "$@"
        sleep 0.5
    done
}
wait_digest_tag() {
    wdt_end=$(($(now) + 60))
    until [ "$(jn_digest_count "$1")" -ge 1 ]; do
        [ "$(now)" -lt "$wdt_end" ] || { measured_fail "$3"; return 1; }
        jn_ping_supervisor "$2"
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
            fail "$4: mission halted: [$(jn_mcol "$mission" halted)]"
        fi
        [ "$(now)" -lt "$jn_end" ] || harness "task #$1 got no verdict within 90 s"
        sleep 0.5
    done
}
pings=0 next_ping=0

classes_hold() {
    echo "j10: [035 class] lane $lane"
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
    assert_eq "$wrong" "" "(035 class) wrong task.gated class"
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
        echo m016 >"$WORK/part-$name"
        echo "$s016" >"$WORK/src-$name"
        jn_resident_add "$name" "Owns 016 $name."
    done
    for name in hosta mixed olddb hostb disk memory dbase room; do
        echo write >"$WORK/part-$name"
        jn_resident_add "$name" "Owns $name."
    done
    for name in binda bindb; do
        echo w035 >"$WORK/part-$name"
        jn_resident_add "$name" "Owns 035."
    done

    m016=$(jn_mission_add "016 merged candidates" --source "$s016")
    m020=$(jn_mission_add "020 host faults" --source "$source")
    m018=""
    for name in disk memory dbase room; do m018="$m018 $(jn_mission_add "018 $name" --source "$source")"; done
    m035a=$(jn_mission_add "035 A" --source "$source")
    m035b=$(jn_mission_add "035 B" --source "$source")
    start_loop

    task_alpha=$(jn_task_assign "$m016" resident alpha "Add field c. BB:FIELDS a b c")
    task_beta=$(jn_task_assign "$m016" resident beta "Build Facts. BB:USE")
    task_gamma=$(jn_task_assign "$m016" resident gamma "Broken init. BB:BREAK")
    [ "$task_alpha" -lt "$task_beta" ] && [ "$task_beta" -lt "$task_gamma" ] || harness "016 task order"
    for name in hosta mixed olddb hostb; do
        eval "t_$name=\$(jn_task_assign \"\$m020\" resident \"\$name\" \"Write file. BB:WRITE\")"
    done
    [ "$t_hosta" -lt "$t_mixed" ] && [ "$t_mixed" -lt "$t_olddb" ] && [ "$t_olddb" -lt "$t_hostb" ] || harness "020 task order"
    all_018=""
    # shellcheck disable=SC2086
    set -- $m018
    for name in disk memory dbase room; do
        all_018="$all_018 $(jn_task_assign "$1" resident "$name" "Write file. BB:WRITE")"
        shift
    done
    task_a=$(jn_task_assign "$m035a" resident binda "Write file. BB:WRITE:one")
    task_b=$(jn_task_assign "$m035b" resident bindb "Write file. BB:WRITE:two")

    deadline=$(($(now) + 240))
    for id in $task_alpha $task_beta $task_gamma $t_hosta $t_mixed $t_olddb $t_hostb $all_018 $task_a $task_b; do
        until [ "$(jn_task_state "$id")" = reported ]; do
            [ "$(now)" -lt "$deadline" ] || harness "lane a tasks not reported ($(jn_tasks_line))"
            sleep 1
        done
    done
    for part in part_016 part_020 part_018 part_035 classes_hold; do "$part"; done
    P=""
    echo "j10: lane a passed"
}

part_016() {
    P=$WORK/p016
    mkdir -p "$P"
    source=$s016 mission=$m016 base=$(jn_git_rev "$s016" main)
    : >"$P/judged.log"
    : >"$P/passes.log"
    jn_make_stub_gate "$P/gate"

    cat >"$P/build.sh" <<'EOF'
#!/bin/sh
dir=$1 commit=$2
fields=$(git --git-dir="$dir" show "$commit:struct.txt" 2>/dev/null) || { echo "error: struct.txt missing"; exit 1; }
status=0
for path in $(git --git-dir="$dir" ls-tree -r --name-only "$commit" uses/); do
    used=$(git --git-dir="$dir" show "$commit:$path")
    for f in $fields; do
        case " $used " in *" $f "*) ;; *) echo "error[E0063]: missing field \`$f\` in initializer of \`Facts\`"; status=1 ;; esac
    done
    for f in $used; do
        case " $fields " in *" $f "*) ;; *) echo "error[E0560]: struct \`Facts\` has no field named \`$f\`"; status=1 ;; esac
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
    json='{"verdict":"accepted"}'
else
    printf '%s\n' "\$out" | sed 's/^/| tests: /'
    printf '%s %s %s rejected\n' "\$(date +%s)" "\$2" "\$3" >>'$P/judged.log'
    json='{"verdict":"rejected","reason":"candidate tests do not build"}'
fi
printf '%s\n' "\$json" >"\$SPAWN_GATE_VERDICT"
echo "\$json"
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
        [ "$(printf '%s\n' "$pass" | cut -d' ' -f5- | tr ';' '\n' | grep -c . || true)" -eq 1 ] || harness "multi-verdict pass"
        echo "$2 $4"
    }
    holder() {
        for dir in "$source" "$WORK"/integrator/.sources/*.git; do
            git --git-dir="$dir" cat-file -e "$1^{commit}" 2>/dev/null && { echo "$dir"; return 0; }
        done
        echo "$source"
    }
    wait_verdict() {
        wv_t=$1 wv_after=$2
        has_v() { verdict=$(jn_first_verdict "$wv_t" "$wv_after"); [ -n "$verdict" ]; }
        jn_wait_int 120 has_v || harness "task #$wv_t got no verdict"
    }

    [ "$(jn_git_rev "$source" main)" = "$base" ] || harness "main moved before pass"
    gate_on "$mission" "$P/gate"

    wait_landed "$task_alpha" 120 "016 alpha"
    alpha_landing=$(jn_ctrl_field "$task_alpha" task.landed to)
    [ -n "$alpha_landing" ] || harness "alpha task.landed missing"
    main1=$(jn_git_rev "$source" main)
    [ "$(git --git-dir="$source" show "$main1:struct.txt" 2>/dev/null || echo missing)" = "a b c" ] || harness "main1 missing field c"
    landed_at=$(jn_ctrl_event_id max task.landed "$task_alpha")
    assert_eq "$(jn_mcol "$mission" gate_rejections)" 0 "016 rejections after alpha"

    beta_head=$(jn_git_rev "$source" "refs/heads/spawn/agent_resident_beta")
    gamma_head=$(jn_git_rev "$source" "refs/heads/spawn/agent_resident_gamma")
    "$P/build.sh" "$source" "$beta_head" >/dev/null || harness "beta head broken alone"
    ! "$P/build.sh" "$source" "$gamma_head" >/dev/null || harness "gamma head builds alone"

    echo "j10: [016 (1)(2)] beta incompatible"
    wait_verdict "$task_beta" "$landed_at"
    # shellcheck disable=SC2086
    set -- $verdict
    beta_event=$1 beta_verdict=$2
    # shellcheck disable=SC2046
    set -- $(counted "$beta_event")
    assert_eq "$beta_verdict" incompatible "(1) beta verdict"
    assert_eq "$2" "$1" "(1) gate_rejections unchanged"
    case "$(jn_task_state "$task_beta")" in revise | delivered) ;; *) fail "(1) beta state $(jn_task_state "$task_beta")" ;; esac
    assert_eq "$(jn_mcol "$mission" halted)" "" "(1) halt"

    cand=$(jn_control_field "$beta_event" candidate)
    head=$(jn_control_field "$beta_event" head)
    head_base=$(jn_control_field "$beta_event" head_base)
    vbase=$(jn_control_field "$beta_event" base)
    note=$(jn_control_field "$beta_event" note)
    [ -n "$cand" ] && [ -n "$head" ] && [ -n "$head_base" ] || fail "(2) beta missing fields"
    jn_expect_fields "$beta_event" "(2)" base="$main1" head_verdict=accepted
    dir=$(holder "$cand")
    assert_eq "$(jn_git_rev "$dir" "$cand^2")" "$head" "(2) cand^2"
    assert_eq "$(jn_git_rev "$dir" "$cand^1")" "$main1" "(2) cand^1"
    git --git-dir="$source" merge-base --is-ancestor "$head" "refs/heads/spawn/agent_resident_beta" || fail "(2) head not on beta"
    assert_eq "$(git --git-dir="$dir" merge-base "$head" "$vbase")" "$head_base" "(2) head_base"
    grep -q "^[0-9]* $vbase $cand rejected\$" "$P/judged.log" || fail "(2) candidate not rejected"
    grep -q "^[0-9]* $head_base $head accepted\$" "$P/judged.log" || fail "(2) head alone not accepted"
    main_commits=$(q "select string_agg(c, ' ') from spawn_events,
        jsonb_array_elements_text(case when jsonb_typeof(kind -> 'detail' -> 'record' -> 'main_commits') = 'array'
                                       then kind -> 'detail' -> 'record' -> 'main_commits' else '[]'::jsonb end) c
        where id = $beta_event")
    assert_contains " $main_commits " " $alpha_landing " "(2) main_commits"
    short=$(printf '%s' "$alpha_landing" | cut -c1-7)
    jn_expect_contains_all "$note" "(2) note" "missing field \`c\` in initializer of \`Facts\`" "$short"

    echo "j10: [016 (4)] gamma rejected"
    wait_verdict "$task_gamma" "$landed_at"
    # shellcheck disable=SC2086
    set -- $verdict
    gamma_event=$1
    assert_eq "$2" rejected "(4) gamma verdict"
    # shellcheck disable=SC2046
    set -- $(counted "$gamma_event")
    assert_eq "$2" "$(($1 + 1))" "(4) gate_rejections"
    [ "$(grep -c " $gamma_head rejected\$" "$P/judged.log" || true)" -ge 1 ] || fail "(4) gamma head never judged alone"

    echo "j10: [016 (3)(5)] beta adapts and lands"
    verdict_ms=$(jn_rec_ms "$beta_event")
    revision() {
        q "select id from spawn_commands where session_id = 'session_resident_beta' and principal = 'spawn-dispatch'
              and action ->> 'type' = 'input' and state = 'finished' and succeeded
              and created_at_ms >= $verdict_ms and action ->> 'text' like '%Task #$task_beta%' order by id limit 1"
    }
    has_rev() { [ -n "$(revision)" ]; }
    jn_wait_for 150 1 has_rev || fail "(3) revision not delivered to beta"
    text=$(sql "select action ->> 'text' from spawn_commands where id = $(revision)")
    jn_expect_contains_all "$text" "(3) beta revision" "Task #$task_beta" "missing field \`c\` in initializer of \`Facts\`" "$short"

    jn_wait_for 60 0.5 grep -q "^revision [0-9]* beta\$" "$WORK/engine.log" || harness "beta never took revision"
    : >"$WORK/fix-beta"
    wait_landed "$task_beta" 240 "(5) beta"
    assert_eq "$(jn_mcol "$mission" halted)" "" "(5) halt"
    main2=$(jn_git_rev "$source" main)
    "$P/build.sh" "$source" "$main2" >/dev/null || fail "(5) main2 does not build"
    assert_eq "$(git --git-dir="$source" show "$main2:uses/beta.txt" 2>/dev/null || echo missing)" "a b c" "(5) uses/beta.txt"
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
    printf '%s [1] LOG:  server process (PID 311) was terminated by signal 11: Segmentation fault\n' "$old" >"$pglog"
    printf '%s [1] LOG:  database system is ready to accept connections\n' "$old" >>"$pglog"

    cat >"$P/fake-gate.sh" <<EOF
#!/bin/sh
has() { git --git-dir="\$1" cat-file -e "\$3:\$4" 2>/dev/null; }
emit() {
    printf '%s %s %s\n' "\$(date +%s)" "\$1" "\$cand" >>'$P/judged.log'
    printf '%s\n' "\$2" >"\$SPAWN_GATE_VERDICT"
    echo "\$2"
    exit 0
}
accept() { echo "== candidate: build"; echo "| build: ok"; emit "\$1" '{"verdict":"accepted"}'; }
reject() {
    echo "| test result: FAILED. 41 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.02s"
    echo "| stage gate rejected 1200ms regression: check-tests.sh must still pass"
    emit "\$1" '{"verdict":"rejected","reason":"regression: check-tests.sh fails on the candidate"}'
}
fails() {
    echo "| ---- \$1 stdout ----"
    echo "| thread '\$1' panicked at crates/spawn-postgres/tests/common/mod.rs:31:10:"
    echo "| \$2"
    echo "| note: run with \\\`RUST_BACKTRACE=1\\\` environment variable to display a backtrace"
    echo "| --"
}
failed() { echo "| FAILED \$1: \$2"; }
header() {
    echo "== candidate: build"
    echo "| build: ok"
    echo "| stage gate ok 900ms candidate: build"
    echo "| == regression: check-tests.sh must still pass"
}
cand=\$3
REFUSED='connect to the test database: error connecting to server: Connection refused (os error 111)'
CRASHED='called \`Result::unwrap()\` on an \`Err\` value: Error { kind: Db, cause: Some(DbError { severity: "FATAL", parsed_severity: Some(Fatal), code: SqlState(E57P02), '
CRASHED="\${CRASHED}message: \"terminating connection because of crash of another server process\" }) }"
RECOVERING='db error: FATAL: the database system is in recovery mode'
LOST_OID='called \`Result::unwrap()\` on an \`Err\` value: Database("db error: ERROR: could not open relation with OID 16421")'
LOST_CACHE='db error: ERROR: cache lookup failed for relation 16388'
if has "\$1" "\$2" "\$3" hostb.txt; then
    n=\$(( \$(cat '$P/hostB-runs' 2>/dev/null || echo 0) + 1 ))
    echo "\$n" >'$P/hostB-runs'
    if [ "\$n" -eq 1 ]; then
        header
        fails sources::tests::lists_every_source "\$REFUSED"
        fails stalls::delivery_is_measured_from_its_record "\$RECOVERING"
        reject "hostB-\$n"
    elif [ "\$n" -eq 2 ]; then
        sleep 1
        stamp=\$(date -u '+%Y-%m-%d %H:%M:%S.%3N UTC')
        printf '%s [1] LOG:  server process (PID 4242) was terminated by signal 11: Segmentation fault\n' "\$stamp" >>'$pglog'
        printf '%s [1] LOG:  terminating any other active server processes\n' "\$stamp" >>'$pglog'
        sleep 1
        header
        failed merges::tests::a_conflict_is_recorded "\$LOST_OID"
        failed sources::tests::lists_every_source "\$LOST_CACHE"
        fails merges::tests::a_conflict_is_recorded "\$LOST_OID"
        fails sources::tests::lists_every_source "\$LOST_CACHE"
        reject "hostB-\$n"
    fi
    accept "hostB-\$n"
fi
if has "\$1" "\$2" "\$3" olddb.txt; then
    header
    fails merges::tests::a_conflict_is_recorded "\$LOST_OID"
    fails sources::tests::lists_every_source "\$LOST_CACHE"
    reject olddb
fi
if has "\$1" "\$2" "\$3" mixed.txt; then
    header
    failed api::tests::claims_in_order "\$REFUSED"
    failed control::tests::the_fold_replays "\$CRASHED"
    failed integrate::tests::a_landing_moves_main_once 'assertion \`left == right\` failed: the landing moved main'
    fails api::tests::claims_in_order "\$REFUSED"
    fails control::tests::the_fold_replays "\$CRASHED"
    reject mixed
fi
if has "\$1" "\$2" "\$3" hosta.txt && [ ! -e '$P/fixed-hostA' ]; then
    header
    failed api::tests::claims_in_order "\$REFUSED"
    failed control::tests::the_fold_replays "\$CRASHED"
    failed stalls::tests::delivery_is_measured_from_its_record "\$RECOVERING"
    fails api::tests::claims_in_order "\$REFUSED"
    reject hostA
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
    gate_on "$mission" "$P/gate"

    echo "j10: [020 (1)(2)] hostA host_fault -> backoff -> lands"
    start=$(jn_last_event) rev_b=$(jn_tcol "$t_hosta" revisions) ab_b=$(jn_mcol "$mission" gate_aborts)
    judge_next_col "$t_hosta" "$start" gate_rejections
    assert_eq "$verdict" host_fault "(1) hostA verdict"
    assert_eq "$after" "$before" "(1) gate_rejections"
    assert_eq "$(jn_task_state "$t_hosta")" reported "(1) hostA state"
    assert_eq "$(jn_tcol "$t_hosta" revisions)" "$rev_b" "(1) revisions"
    jn_expect_mcols "$mission" "(1)" gate_aborts="$ab_b" halted="" gate_host_faults=1
    due=$(jn_control_field "$event" due_ms)
    jn_expect_fields "$event" "(1)" evidence=failures host_faults=1 escalate=false \
        backoff_ms=$((BACKOFF_SECS * 1000)) due_ms=$(($(jn_rec_ms "$event") + BACKOFF_SECS * 1000))
    assert_eq "$(q "select string_agg(f ->> 'test', ' ' order by f ->> 'test')
                    from spawn_events, jsonb_array_elements(kind -> 'detail' -> 'record' -> 'failures') f where id = $event")" \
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
        assert_eq "$verdict" rejected "${rest#*:} ${rest%%:*}"
        assert_eq "$after" "$((before + 1))" "${rest#*:} gate_rejections"
    done
    assert_eq "$(jn_mcol "$mission" gate_host_faults)" 0 "(4) host_faults"

    echo "j10: [020 (5)] hostB two host_faults escalated, never halted"
    jn_wait_for 120 0.5 jn_session_waiting session_supervisor || harness "supervisor never waiting"
    judge_next_col "$t_hostb" "$start" gate_rejections
    assert_eq "$verdict" host_fault "(5) hostB #1"
    assert_eq "$after" "$before" "(5) rejections #1"
    jn_expect_fields "$event" "(5) #1" host_faults=1 backoff_ms=$((BACKOFF_SECS * 1000))
    due=$(jn_control_field "$event" due_ms)
    first=$event

    judge_next_col "$t_hostb" "$event" gate_rejections
    assert_eq "$verdict" host_fault "(5) hostB #2"
    jn_check_due "$(run_after hostB-2 0)" "$((due / 1000))" "(5) hostB #2"
    assert_eq "$after" "$before" "(5) rejections #2"
    assert_contains "$(jn_control_field "$event" crash)" "was terminated by signal 11" "(5) crash"
    jn_expect_fields "$event" "(5) #2" evidence=server_log host_faults=2 \
        backoff_ms=$((2 * BACKOFF_SECS * 1000)) due_ms=$(($(jn_rec_ms "$event") + 2 * BACKOFF_SECS * 1000)) escalate=true
    jn_expect_mcols "$mission" "(5) #2" gate_host_faults=2 halted=""
    due=$(jn_control_field "$event" due_ms)
    tag="host gate-host-fault-$event"
    wait_digest_tag "$tag" j10a "(5) host_fault not escalated"
    line=$(jn_digest_text "$tag" | grep -F "task #$t_hostb" | head -n 1)
    jn_expect_contains_all "$line" "(5) escalation" "task #$t_hostb" "was terminated by signal 11"

    judge_next_col "$t_hostb" "$event" gate_rejections
    assert_eq "$verdict" accepted "(5) hostB #3"
    jn_check_due "$(run_after hostB-3 0)" "$((due / 1000))" "(5) hostB #3"
    wait_landed "$t_hostb" 60 "(5)"
    jn_expect_mcols "$mission" "(5)" gate_host_faults=0 halted=""
    assert_eq "$(jn_digest_count 'host gate-host-fault-%')" 1 "(5) escalation count"
    assert_eq "$(jn_digest_count "host gate-host-fault-$first")" 0 "(5) no first escalation"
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
            [ "$(now)" -lt "$deadline" ] || harness "($what) no gate record"
            sleep 0.5
        done
        # shellcheck disable=SC2086
        set -- $found
        event=$1 task=$2 verdict=$3
        recs=$(q "select count(*) from spawn_events where session_id = 'session_control' and id > $from
            and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated' and kind -> 'detail' -> 'record' ->> 'verdict' <> 'stale'")
        assert_eq "$recs" 1 "($what) gate outcomes"
    }
    held_back() {
        assert_eq "$verdict" no_room "($1) $3"
        assert_eq "$(runs)" "$runs_before" "($1) gate runs"
        assert_eq "$(jn_control_field "$event" check)" "$2" "($1) check"
        assert_eq "$(jn_task_state "$task")" reported "($1) state"
        jn_expect_mcols "$(jn_tcol "$task" mission_id)" "($1)" gate_rejections=0 gate_aborts=0 gate_room_task="$task" gate_room_waits=1
        measured=$(jn_control_field "$event" measured)
        reason=$(jn_control_field "$event" reason)
    }
    assert_num() { case "$1" in '' | *[!0-9]*) fail "$2 not numeric: [$1]" ;; esac; }

    for id in $m018; do gate_on "$id" "$P/gate"; done
    ok_disk=SPAWN_GATE_MIN_FREE_GB=0
    ok_memory=SPAWN_GATE_MIN_FREE_MEMORY_MB=1
    ok_db="SPAWN_TEST_DATABASE_URL=$TEST_URL"

    echo "j10: [018 (1)-(4)] disk, memory, database no_room then room"
    phase 1 SPAWN_GATE_MIN_FREE_GB=1000000 "$ok_memory" "$ok_db"
    held_back 1 disk "disk"
    assert_num "$measured" "(1) disk measured"
    df_kb=$(df -Pk "${TMPDIR:-/tmp}" | awk 'NR == 2 { print $4 }')
    jn_expect_fields "$event" "(1) disk" threshold=$((1000000 * 1048576)) free_kb="$measured" min_gb=1000000
    diff_kb=$((measured > df_kb ? measured - df_kb : df_kb - measured))
    [ "$diff_kb" -le 1048576 ] || [ "$diff_kb" -le $((df_kb / 20)) ] || fail "(1) disk $measured vs $df_kb"
    jn_expect_contains_all "$reason" "(1) disk reason" "SPAWN_GATE_MIN_FREE_GB=1000000" "not a verdict"

    phase 2 "$ok_disk" SPAWN_GATE_MIN_FREE_MEMORY_MB=100000000 "$ok_db"
    held_back 2 memory "memory"
    assert_num "$measured" "(2) mem measured"
    assert_eq "$(jn_control_field "$event" threshold)" 100000000 "(2) mem threshold"
    if [ -r /proc/meminfo ]; then
        avail=$(awk '/^MemAvailable:/ { print int($2 / 1024) }' /proc/meminfo)
        [ -z "$avail" ] || [ "$avail" -le 0 ] || { [ "$measured" -le $((avail * 2)) ] && [ "$measured" -ge $((avail / 2)) ]; } ||
            fail "(2) mem $measured vs $avail"
    fi
    jn_expect_contains_all "$reason" "(2) mem reason" "$measured" "SPAWN_GATE_MIN_FREE_MEMORY_MB=100000000"

    mkdir -p "$P/nodb"
    nodb=$(printf '%s' "$P/nodb" | sed 's#/#%2F#g')
    phase 3 "$ok_disk" "$ok_memory" "SPAWN_TEST_DATABASE_URL=postgres://bb:bb018secret@$nodb/bb_none"
    held_back 3 database "db"
    [ -n "$measured" ] && [ -n "$(jn_control_field "$event" threshold)" ] || fail "(3) db fields empty"
    assert_contains "$reason" "test database" "(3) db reason"
    assert_not_contains "$(q "select (kind -> 'detail' -> 'record')::text from spawn_events where id = $event")" "bb018secret" "(3) redacted"

    phase 4 "$ok_disk" "$ok_memory" "$ok_db"
    assert_eq "$verdict" accepted "(4) room accepted"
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
    printf 'notes\n' >"$gate/sub/notes"
    toolchain="rustc 1.95.0-bb cargo 1.95.0-bb psql 16.bb server 160099"

    cat >"$P/fake-gate.sh" <<EOF
#!/bin/sh
has() { git --git-dir="\$1" cat-file -e "\$2:\$3" 2>/dev/null; }
repo=\$1 base=\$2 cand=\$3
setup() { echo "| == setup"; echo "| base cache: toolchain $toolchain"; echo "| == base: build"; echo "| build: ok"; }
verdict() {
    json='{"verdict":"accepted"}'
    [ "\$1" != rejected ] || json="{\"verdict\":\"rejected\",\"reason\":\"\$2\"}"
    printf '%s\n' "\$json" >"\$SPAWN_GATE_VERDICT"
    echo "\$json"
    exit 0
}
if has "\$repo" "\$cand" two.txt; then setup; verdict rejected "scenario fails on the candidate"; fi
if has "\$repo" "\$cand" one.txt; then
    n=\$(( \$(cat '$P/runs-a' 2>/dev/null || echo 0) + 1 ))
    echo "\$n" >'$P/runs-a'
    case "\$n" in
    1)
        setup
        json="{\"host_fault\":true,\"scenario\":\"011.sh\",\"on\":\"base\",\"runs\":\"2, then 1\","
        json="\${json}\"reason\":\"011.sh exited 2, then 1\",\"base\":\"\$base\",\"candidate\":\"\$cand\"}"
        printf '%s\n' "\$json" >"\$SPAWN_GATE_VERDICT"
        echo "\$json"
        exit 6 ;;
    2) echo "gate: bad config" >&2; exit 3 ;;
    *) setup; verdict accepted ;;
    esac
fi
verdict accepted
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
    mission=$m035a prev=$start
    for step in "1:host_fault:infrastructure" "2:aborted:infrastructure" "3:accepted:code"; do
        num=${step%%:*} rest=${step#*:} want_v=${rest%%:*} want_c=${rest#*:}
        judge_next_col "$task_a" "$prev" gate_rejections
        prev=$event
        [ "$verdict" = "$want_v" ] || harness "035 ($num) got $verdict"
        assert_eq "$(jn_control_field "$event" class)" "$want_c" "($num) class"
        assert_eq "$(jn_mcol "$m035a" gate_rejections)" "$rej_a" "($num) rejections"
    done
    wait_landed "$task_a" 60 "(3)"

    mission=$m035b
    judge_next_col "$task_b" "$start" gate_rejections
    [ "$verdict" = rejected ] || harness "035 (4) got $verdict"
    assert_eq "$(jn_control_field "$event" class)" code "(4) class"
    assert_eq "$(jn_mcol "$m035b" gate_rejections)" "$((rej_b + 1))" "(4) rejections"
    gate_off "$m035a" "$m035b"
}

# --- Lane B: 008 (b) then 033 --------------------------------------------------

lane_b() {
    lane_world b
    part_008b
    part_033
    classes_hold
    P=""
    echo "j10: lane b passed"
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
    SPAWN_GIT_REPO=$default
    SPAWN_CLAUDE_PROGRAM=$P/claude
    SPAWN_CLAUDE_PROJECTS=$P/projects
    SPAWN_WORKER=worker-bb
    export SPAWN_DATABASE_URL SPAWN_GIT_REPO SPAWN_CLAUDE_PROGRAM SPAWN_CLAUDE_PROJECTS SPAWN_WORKER
    jn_init_db_retry

    mission=$(jn_mission_add "008 landing" --source "$source" --gate "$P/gate" --accept gate)
    task=$(jn_task_assign "$mission" ephemeral x "work of x")
    agent=$(jn_tcol "$task" agent_id) session=$(jn_tcol "$task" session_id)
    capture "$SPAWN_BIN" submit --agent "$agent" --session "$session" --key kx1 --action '{"type":"start","engine":"claude","prompt":"put X.txt from-x exit"}'
    [ "$status" -eq 0 ] || harness "submit failed: $(err)"
    deadline=$(($(now) + 180))
    while [ "$(jn_exec_ended "$session")" -lt 1 ]; do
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
    moved=$(jn_git_rev "$source" main)
    cmd=$(q "select id from spawn_commands where idempotency_key = 'kx1'")
    [ "$(q "select spawn_task_delivered($task, $cmd)")" = t ] || harness "not delivered"
    [ "$(q "select spawn_task_reported($task, 'done')")" = t ] || harness "not reported"

    echo "j10: [008 (b)] unrunnable merge-tree != conflict"
    capture env PATH="$P/git-no-attr-source:$PATH" -u SPAWN_TEST_DATABASE_URL \
        SPAWN_GATE="$P/fake-gate.sh" SPAWN_GATE_MIN_FREE_GB=0 SPAWN_GATE_MIN_FREE_MEMORY_MB=1 \
        "$SPAWN_BIN" integrate --once --root "$WORK/integrator"
    assert_eq "$(jn_ctrl_count "$task" task.gated)" 0 "(b) verdicts"
    assert_eq "$(jn_task_state "$task")" reported "(b) state"
    assert_eq "$(jn_tcol "$task" revisions)" 0 "(b) revisions"
    assert_contains "$(out) $(err)" "unknown option" "(b) git error"
    assert_eq "$(jn_git_rev "$source" main)" "$moved" "(b) main unchanged"

    jn_integrate_once "$P/fake-gate.sh" "$WORK/integrator" "$P/integrate.log"
    assert_eq "$(jn_task_state "$task")" landed "(b) landed"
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
cand=\$3
note() { printf '%s %s %s\n' "\$(date +%s%3N)" "\$1" "\$cand" >>'$P/judged.log'; }
accept() {
    note "\$1"
    printf '{"verdict":"accepted"}\n' >"\$SPAWN_GATE_VERDICT"
    echo '{"verdict":"accepted"}'
    exit 0
}
gate_time() { echo "| gate time: base 141 s (2 scenario runs), candidate 0 s, setup \$1 s (exports), total \$((\$1 + 141)) s"; }
build() { echo "| == base: build"; echo "| build: ok"; }
disagrees() {
    build
    echo "| == base: 011.sh"
    echo "| stage gate exit 1 74210ms base: 011.sh"
    echo "| == base: 011.sh again (unsolved needs two runs that agree)"
    [ -z "\${2-}" ] || echo "| | 102.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts"
    echo "| 011.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts"
    gate_time "\$1"
    exit 4
}
if git --git-dir="\$1" cat-file -e "\$3:flaky.txt" 2>/dev/null; then
    n=\$(( \$(cat '$P/runs' 2>/dev/null || echo 0) + 1 ))
    echo "\$n" >'$P/runs'
    case "\$n" in
    1) note run-1; disagrees 244 nested ;;
    2) note run-2; disagrees 31 ;;
    3) note run-3; disagrees 29 ;;
    4)
        note run-4; build; echo "| == base: 011.sh"
        echo "| 011.sh exited 2 on the base: a harness error, not a verdict; the gate aborts"
        gate_time 30; exit 4 ;;
    5)
        note run-5; build; echo "| == base: 011.sh"
        echo "| 011.sh exited 1, then 2 on the base: a harness error, not a verdict; the gate aborts"
        gate_time 28; exit 4 ;;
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

    mission=$(jn_mission_add "033 base disagrees" --source "$source")
    jn_resident_add flaky "Owns 033."
    start_loop
    gate_on "$mission" "$P/gate"
    task=$(jn_task_assign "$mission" resident flaky "Write file. BB:WRITE")
    jn_wait_state "$task" reported 120 harness "033 task #$task not reported"
    jn_wait_for 120 0.5 jn_session_waiting session_supervisor || harness "supervisor never waiting"

    echo "j10: [033 (1)-(4)] 3x base_disagrees -> host_fault, backoff, alert at 3"
    prev=$(jn_last_event) rev_b=$(jn_tcol "$task" revisions) rej_b=$(jn_mcol "$mission" gate_rejections)
    due=""
    for spec in "1:1:false:(1)" "2:2:false:(3)" "3:4:true:(4)"; do
        idx=${spec%%:*} rest=${spec#*:} mult=${rest%%:*} rest=${rest#*:} want_alert=${rest%%:*} lbl=${rest#*:}
        judge_next_col "$task" "$prev" gate_aborts "$lbl"
        [ -z "$due" ] || jn_check_due "$(run_at "run-$idx")" "$due" "$lbl"
        assert_eq "$verdict" host_fault "$lbl verdict"
        assert_eq "$after" "$before" "$lbl aborts"
        t_ms=$(jn_rec_ms "$event")
        jn_expect_fields "$event" "$lbl" evidence=base_disagrees host_faults="$idx" escalate=false \
            base_disagrees="$idx" alert="$want_alert" backoff_ms=$((mult * BACKOFF_SECS * 1000)) \
            due_ms=$((t_ms + mult * BACKOFF_SECS * 1000))
        jn_expect_mcols "$mission" "$lbl" gate_host_faults="$idx" gate_base_disagrees="$idx" halted=""
        if [ "$idx" -eq 1 ]; then
            assert_eq "$(jn_task_state "$task")" reported "(1) state"
            assert_eq "$(jn_tcol "$task" revisions)" "$rev_b" "(1) revisions"
            assert_eq "$(jn_mcol "$mission" gate_rejections)" "$rej_b" "(1) rejections"
            assert_eq "$(q "select coalesce((kind -> 'detail' -> 'record' -> 'exits')::text, '') from spawn_events where id = $event")" \
                "[1, 0]" "(1) exits"
            jn_expect_fields "$event" "(1)" scenario=011.sh setup_s=244
        fi
        due=$(jn_control_field "$event" due_ms)
        prev=$event
    done

    tag="host gate-base-disagrees-$prev"
    wait_digest_tag "$tag" j10b "(4) 3 base_disagrees not alerted"
    line=$(jn_digest_text "$tag" | grep -F "task #$task" | head -n 1)
    jn_expect_contains_all "$line" "(4) alert" "task #$task" "011.sh" "1, then 0" "3 in a row"
    integrate_once
    sleep 0.3
    integrate_once
    jn_expect_mcols "$mission" "(4)" halted="" gate_aborts=0

    echo "j10: [033 (5)] real base harness errors stay aborted, then run 6 lands"
    for r in 4 5; do
        judge_next_col "$task" "$prev" gate_aborts "(5)"
        [ "$r" -ne 4 ] || jn_check_due "$(run_at run-4)" "$due" "(5)"
        assert_eq "$verdict" aborted "(5) run $r"
        assert_eq "$after" "$((before + 1))" "(5) aborts +1"
        [ "$r" -ne 4 ] || jn_expect_mcols "$mission" "(5)" gate_host_faults=0 gate_base_disagrees=0
        prev=$event
    done
    judge_next_col "$task" "$prev" gate_aborts "(5)"
    assert_eq "$verdict" accepted "(5) run 6"
    wait_landed "$task" 60 "(5)"
    jn_expect_mcols "$mission" "(5)" gate_aborts=0 halted=""
    assert_eq "$(jn_digest_count 'host gate-base-disagrees-%')" 1 "(5) base_disagrees alerts"
    assert_eq "$(jn_digest_count 'host gate-host-fault-%')" 0 "(5) host-fault escalations"
    assert_eq "$(jn_ctrl_count "$mission" mission.halted)" 0 "(5) mission.halted"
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

(lane_a) &
pid_a=$!
(lane_b) &
pid_b=$!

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
    if [ -z "$rc_a" ]; then
        rc_a=$(lane_result a "$pid_a")
        [ -z "$rc_a" ] || pid_a=""
    fi
    if [ -z "$rc_b" ]; then
        rc_b=$(lane_result b "$pid_b")
        [ -z "$rc_b" ] || pid_b=""
    fi
    [ -n "$rc_a" ] && [ -n "$rc_b" ] || sleep 1
done
trap - EXIT
bb_rm_tree "$lanes"

if [ "$rc_a" -eq 1 ] || [ "$rc_b" -eq 1 ]; then
    echo "j10: assertion failed (a=$rc_a, b=$rc_b)" >&2
    exit 1
fi
if [ "$rc_a" -ne 0 ] || [ "$rc_b" -ne 0 ]; then
    echo "j10: harness error (a=$rc_a, b=$rc_b)" >&2
    exit 2
fi
echo "j10: passed in $(($(date +%s) - started)) s"
exit 0
