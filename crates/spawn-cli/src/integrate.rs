//! `spawn integrate`: the one landing path (docs/fleet-architecture.md
//! §10.3).
//!
//! A pass first records, before any mission's step, `source.hold_expired`
//! for every owner's hold whose recorded `expires_ms` the database's clock
//! (`spawn_now_ms()`) has reached ([`expire_holds`]; the hold, below at 3).
//! Only that record ends a hold: past `expires_ms` without it nothing lands,
//! and a hold that expired while the integrator was down is recorded at its
//! first pass, before anything lands. Then, for every open mission with a
//! gate, and every done one while the closure rule
//! (`spawn_task_may_continue`) lets its work go on, one step:
//!
//! 0. next, still before any mission's step, the owner's landings
//!    ([`owner`]): every pending `source.push_requested` (`spawn mission
//!    push`, a request no `source.moved` or `source.push_refused` names yet),
//!    oldest first, is applied for its source, between the integrator's own
//!    steps. The owner's hold (3) stops task landings, not the owner's own:
//!    a request on a held source is applied too. Under
//!    the landing hold (the store's `spawn_landing_hold` lock, on a
//!    connection of its own so a judging's [`land`] is never granted it
//!    back, so no task landing's push and its record are ever split by it),
//!    it reads the source's main M from the source (never
//!    the mirror, which a judging may be using), moves main from M to the
//!    commit when M is in its history, or to a merge commit (first parent M,
//!    second the commit, by main's merge rules and the landing identity, its
//!    message naming the owner's landing, the request and the commit's
//!    subject), with a compare-and-swap (`update-ref <branch> <new> <M>` in
//!    the source), and records, in the same hold, `source.moved` {source,
//!    from M, to, request, by: human}: its fold moves the baselines of the
//!    missions on the source that were at M (and gives the new main to those
//!    with none yet), so no baseline check of the pass sees a main the owner
//!    moved. A conflict, a commit the source does not have or a
//!    compare-and-swap that fails twice records `source.push_refused`
//!    {request, reason}: nothing moves, nothing halts. It never moves main
//!    under a gate of its source (design-owner-push-between-gates.md, D1):
//!    a request on a source with a judging in flight waits (said once), and
//!    the pass that reaps that judging applies it before any new gate
//!    starts, so the judging's verdict is on the main it ran against, never
//!    `stale` because of the owner. A judging of another source goes on. A
//!    judging in flight is never stopped but by an urgent request
//!    (`--urgent`, D2): a task's judging on its source is stopped (its gate
//!    killed) and records itself discarded by the request (`task.gated`
//!    `stale`, found `discarded`, the request and the owner's reason),
//!    counted nowhere, and the request is applied or judged at the pass
//!    that reaps it; an owner judging is never stopped for one, only by
//!    its own request's withdrawal (`spawn mission push --withdraw`,
//!    [`owner::withdraw`]), which discards what it judged. The integrator is
//!    never stopped for an owner's landing. A gated request (`spawn mission push
//!    --gated`) is not applied here: it is an owner judging, a judging of its
//!    source started ahead of the source's ready tasks (never in place of a
//!    running judging, within the same caps): the mission's gate judges the
//!    candidate (the owner's commit, or the owner's landing merge on M, built
//!    in the mirror) against M with the candidate's own scenarios, `protected`
//!    emptied, and no red check on the base. The regression rule holds only
//!    for what M solves: a new contract's scenarios are unsolved on M, and so
//!    is a check main is red on, for the tests main fails (the gate runs with
//!    SPAWN_GATE_RED_UNSOLVED; a test the candidate newly fails in it is a
//!    regression), so the push is not rejected or held for them, only for
//!    the checks, tests and scenarios M solves. The same red-unsolved
//!    semantics judge a ready task's probe when its candidate is on a main
//!    the store folds as red on a check (issue #373): a candidate SHA not
//!    yet in the source probe ledger's `probed_candidates`
//!    (`mission_source_red_probes`, keyed by source and joined onto the red
//!    episode) probes immediately instead of waiting the hourly
//!    `MAIN_RED_PROBE_MS` interval, the probe record appends the SHA, and a
//!    SHA already probed keeps the backoff; a red row naming a main that
//!    moved still gets the base `BASE_CHECK` confirmation. Accepted, main
//!    moves by a compare-and-swap push
//!    under the landing hold and `source.moved` names the `verdict`;
//!    rejected: `source.push_refused` with the `verdict` and the `log`,
//!    counted by no mission; no verdict (the host's fault, an abort, no
//!    room): nothing recorded, judged again after the host-fault backoff,
//!    and refused when its gate ends with none for the reason the request's
//!    judging before it recorded ([`owner::Judged`]);
//! 1. a halt rule that fired stops the mission's landings until a human
//!    resumes it: three gate rejections in a row (in an objective mission,
//!    three of one objective's tasks yield that objective instead,
//!    `objectives::yields`, and only a run across objectives halts), three
//!    aborts in a row
//!    (neither a `no_room` nor a `host_fault` counts toward either, and no
//!    rule counts host faults: a halt needs a human), the
//!    scenario count below its floor, a remote source (agents' branches
//!    never reach it), or the source's main not where the last landing left
//!    it. That last one is read only from a fetch that succeeded this pass,
//!    only while no other mission's landing on the source is unresolved
//!    (its push may have moved main before its record), and only while no
//!    owner's landing on the source is pending after step 0 (one whose
//!    landing failed may have moved main before its record; it is applied
//!    or refused by a later pass). A main moved with no record at all (a
//!    push behind Spawn's back) still halts;
//! 2. a delivered task over its mission's budget keeps its work. Its worker
//!    is stopped (the Stop, and its final checkpoint on the task's branch)
//!    and the overrun is its own record, `task.over_budget` {`reason`,
//!    `tool_calls`, `elapsed_ms`, `budget`, and the work it keeps: `branch`,
//!    `commit`, `diff`} — never `task.aborted`, which keeps its other
//!    meaning (a landing gone stale after its mission was done). It counts
//!    toward no halt: `gate_aborts` and `gate_rejections` stay as they were,
//!    no run of either is broken or started, and the task leaves flight
//!    without a report or a gate. The record is written once the work has
//!    reached the source's `spawn/<agent>` (the pusher's head holds the
//!    final checkpoint, read from the source after the Stop, never
//!    assumed), so its `commit` and `diff` (`git diff --stat main
//!    <commit>`) name what the objective's next task continues; when the
//!    push failed, it says so instead. Its minutes are active time
//!    ([`active_ms`]): the gaps of its session's events, readings
//!    (`screen.observed`, `observation.recorded`) left out; a gap counts at
//!    most `SPAWN_BUDGET_GAP_SECS` (300 s), and only if it ends in the
//!    model's progress (a tool, a job, a stopped turn), not in a failed
//!    turn, a prompt or a command; a gap inside a tool or job that ended
//!    counts while the whole fleet was alive. So no outage (the fleet
//!    stopped, a frozen host, a dead engine, the model API down) can by
//!    itself put a task over budget (a subagent's job open across a model
//!    API outage adds up to its retry window, see [`active_ms`]);
//!    - the objective's next task continues it (`objectives.rs`): it is
//!      assigned once the overrun's work is on that branch, its
//!      `task.assigned` names `continues` (the overrun task) and its brief
//!      names that task, the branch, the commit and its diff stat, so its
//!      workspace starts from the work (`main_merge::fork_from_prior`) and
//!      not from main: 51 minutes of work are continued, not redone;
//!    - a second overrun of a task that continues one is escalated to the
//!      supervisor once (`dispatch::digest::over_budget_escalations`, the
//!      digest tag `host over-budget-<record>`), naming both tasks, the
//!      objective, the branch and its diff stat, the budget and the tool
//!      calls, and what can be done; the objective is then held — no task is
//!      issued for it — until the mission is configured again (a
//!      `mission.configured` record newer than the overrun's), while the
//!      mission's other objectives go on with the freed slot. A third
//!      overrun after such a configure is treated as a first;
//! 3. a task whose gate passed is landed (again, after a crash), unless the
//!    owner holds its source (`spawn mission hold`, a `source.held` record):
//!    [`land`] reads the hold from the store under the landing lock, before
//!    its push, never from memory, and on a held source pushes nothing. A
//!    candidate already under main landed before the hold and is recorded
//!    `task.landed`; any other records `task.held` (once per task and hold)
//!    and stays `landing`, so a hold never splits a push from its record.
//!    A task waiting behind the hold ends nothing early: the step goes on to
//!    the baseline check and the assignment (5), its source is not counted
//!    as moved, and the mission's other ready tasks wait behind it. After a
//!    record ends the hold (`source.released`, `source.hold_expired`) it
//!    lands at the next pass by the rules below (`stale` and judged again
//!    when main moved meanwhile);
//! 4. otherwise the next ready task is judged: accepted by the supervisor
//!    (`accept` = review), or also just reported (`gate`). The candidate is
//!    what the agent published: the source's `refs/heads/spawn/<agent>`
//!    (pushed by the Bridge's pusher, [`crate::push`]), fetched into this mirror's
//!    own `refs/spawn-integrate/<agent>`. The integrator never commits a
//!    mounted workspace and never moves the agent's `refs/heads/<agent>`,
//!    so it works the same on a host that never ran the agent, and a file
//!    written after the last checkpoint never lands.
//!
//!    **A landing is one commit per task on main's first-parent line.**
//!    The candidate is a new merge commit C ([`landing_candidate`]), never
//!    the worker's commit and never a fast-forward to one: first parent the
//!    source's main (the task's base), second parent the pushed head
//!    judged fresh; its tree is the head's when main is in it, and the merge
//!    by main's merge rules when main moved (a conflict is `conflict`). Its
//!    message ([`landing_message`]) says what landed, from the record alone:
//!    the objective's title with the objective and the task on the first
//!    line (a task without one: its brief's first line and the task), the
//!    report's `## What changed` (or the whole report, bounded) after a
//!    blank line, with no line of it able to pass for a `Spawn-` trailer,
//!    and the integrator's `Spawn-Task`, `Spawn-Objective` and `Spawn-Head`
//!    trailers. C is judged by `scripts/rsi/gate.sh` with the mission's
//!    scenarios, named in the accepted `task.gated` (`candidate`), pushed
//!    as it is, and named in `task.landed` (`to`). So `git log
//!    --first-parent` is one line per landed task, `git bisect start
//!    --first-parent` visits only gated landings, `git revert -m 1 <C>`
//!    undoes one task, and every checkpoint stays reachable from main
//!    through the second parents. Every verdict
//!    names the revision of the report it judged (the task's `revisions`),
//!    and the store refuses it once the task has moved on. A pass records
//!    the verdict before git moves, then moves the source's main with a
//!    compare-and-swap push and records the landing. A rejection sends the
//!    task back to its worker with the gate's output as the note;
//!
//!    **A head broken only by main's moves is sent back, not rejected.**
//!    When the gate rejects C and C is a real merge (the pushed head does
//!    not contain main, so C's tree is not the head's), the integrator
//!    judges the head alone before it records anything ([`rejection`]): the
//!    same gate, scenarios and task scenario, base `head_base` = `git
//!    merge-base <head> <main>` (the main the head last took in), candidate
//!    the pushed head itself. The head passes: `incompatible`, which, like
//!    `conflict`, sends the task back (`revise`, one more revision) and does
//!    not count toward the three-rejections halt (`gate_rejections` stays,
//!    `gate_aborts` resets as on `conflict`). Its record names `candidate`
//!    (C), `head`, `head_base`, `head_verdict` (`accepted`), `main_commits`
//!    (main's first-parent commits in `head_base..base`, oldest first: what
//!    the work must adapt to), C's `reason` and `log`, and a `note` that
//!    quotes C's gate output and lists those commits by hash and subject;
//!    the dispatcher's delivery of the revision merges main into the idle
//!    workspace, as every delivery does. The head fails too: `rejected`, as
//!    before, counted, naming `head`, `head_base` and `head_verdict`
//!    (`rejected`). The head's run gives no verdict: `aborted` (or
//!    `no_room`) naming the head, never `incompatible` on no evidence. When
//!    the head contains main, a rejection of C is a rejection, with no
//!    second run. The decision rests on two recorded gate verdicts on named
//!    commits, never on timing or the text of a reason. Cost: the second
//!    gate run happens only when C is rejected and is a real merge, and
//!    doubles that pass's gate time; nothing else changes;
//!
//!    **A recurring metric that did not improve is no failed work.** A
//!    rejection of a recurring objective's task whose only failure is its
//!    own scenario, which printed its metric ([`metric_only`]), is recorded
//!    `rejected` with `metric_only`: the task goes back as on any rejection,
//!    but `gate_rejections` and its run stay, so exploration never yields
//!    the objective nor halts the mission;
//!
//!    **Stale pushes do not land.** The pushed head must be the commit of
//!    the agent's latest `artifact.committed` event (its last checkpoint or
//!    merge of main) or a descendant of it. A push that lags (behind,
//!    diverged, missing that commit, or no `spawn/<agent>` at all while the
//!    agent has a checkpoint) is waited for briefly ([`PUSH_WAIT`], the
//!    pusher coalesces pushes), then gated `stale`: the gate does not run,
//!    the task goes back to `reported` (`accepted` under review), no
//!    rejection is counted, nothing reaches the worker, and a later pass
//!    judges again. An agent with neither a checkpoint nor a pushed branch
//!    has no branch to land;
//!
//!    **No room is not a verdict.** A gate that finds TMPDIR short of room
//!    (exit [`gate::NO_ROOM_EXIT`] with its no-room fact,
//!    [`GateFailure::NoRoom`]) is gated `no_room`: the task stays where it
//!    was, the verdict names the free space and TMPDIR, and neither the
//!    abort nor the rejection count moves. The store folds the mission's
//!    run of them (`gate_room_*`); the next try waits [`room_backoff`] after
//!    the latest, and the first `no_room` more than [`ROOM_ESCALATE_AFTER`]
//!    into a run carries `escalate`, which the dispatcher's digest takes to
//!    the supervisor once ([`crate::disk::gate_room_escalations`]). Every
//!    other gate failure, the gate's own exit 3 included (a missing bind
//!    directory, a bad SPAWN_GATE_MIN_FREE_GB), is an abort and counts;
//!
//!    **The gate's own host faults.** A gate that exits
//!    [`gate::HOST_FAULT_EXIT`] with its fact ([`GateFailure::HostFault`]: a
//!    scenario's harness error on the base, before any candidate code ran,
//!    or a check that failed twice on the candidate and once on the base)
//!    is gated `host_fault` with `evidence` `gate` and the gate's `fact`
//!    ([`gate_host_fault_fields`]), under the backoff, escalation and counts
//!    below: never an abort. A scenario the host cannot judge at all (029:
//!    no systemd user manager in the sandbox) states its own fact
//!    ([`GateFailure::CannotJudge`], the same exit 6 and the key
//!    `cannot_judge`): `host_fault` with evidence [`CANNOT_JUDGE`], likewise
//!    never a rejection and never an abort, so the objective is judged
//!    outside the gate, by the owner;
//!
//!    **A host fault is not a verdict.** When the gate rejects C with
//!    [`host::CHECK_TESTS_REGRESSION`], the integrator reads the failures
//!    check-tests.sh printed in the gate's recorded output
//!    ([`host::check_tests_failures`]: its `FAILED <test>: <message>` lines
//!    when the section holds one, else the panics and `Error:` lines of its
//!    excerpt). A failure is the host's when its message is a connection
//!    error to the test database ([`host::CONNECTION_ERRORS`]), or a
//!    database error of any kind (`db error`, `Error { kind: Db`) while the
//!    test database's log (`SPAWN_TEST_DATABASE_LOG`, optional; unset or
//!    unreadable is no evidence, said once) shows a crash stamped within the
//!    gate's run as this process measured it, give or take a second
//!    ([`host::crash_lines`]). At least one failure read, and every one the
//!    host's: `host_fault`, not `rejected`, and C's head is not judged
//!    alone. A mission whose gate needs no test database
//!    ([`NO_TEST_DATABASE`]) has no host faults: its rejections stay
//!    rejections. The task stays where it was, its revisions and note do not
//!    move, nothing goes back to the worker, and neither `gate_rejections`
//!    nor `gate_aborts` grows or resets. The record names `candidate`,
//!    `reason` (`host fault: ...`, saying which evidence), `log`,
//!    `evidence` (`failures` when every failure is a connection error, else
//!    `server_log`), `failures` (each `test`, first message line, `class`),
//!    `crash` (the log lines, when used), `host_faults` (the mission's count
//!    in a row, this one included, folded by the store as
//!    `gate_host_faults`), `backoff_ms` ([`host_fault_backoff`]:
//!    `SPAWN_GATE_HOST_FAULT_BACKOFF_SECS`, 300 by default, doubled per host
//!    fault in a row, at most an hour), `due_ms` (the record's own time plus
//!    the backoff, written by the store) and `escalate` (the second in a
//!    row only; the dispatcher's digest takes it to the supervisor once,
//!    [`crate::dispatch::digest::host_fault_escalations`]). No pass gates
//!    the task before `due_ms` ([`host_wait`], read from the store, never
//!    from memory, and measured by the database's clock, which stamped it,
//!    never the host's; its mission's other tasks wait behind it). A real failure
//!    among them, or none read, keeps it `rejected`; any other rejection is
//!    judged as before. The decision rests on the failures and the crash
//!    lines named in the record, never on the reason's text alone; the wait
//!    rests on the recorded `due_ms`;
//!
//!    **A base that disagrees with itself is the host's, not an abort.** The
//!    gate judges every objective scenario on the base before any candidate
//!    code runs, and an unsolved result needs two runs that agree. A first
//!    run that exits 1 and a second that exits 0 is no verdict on the
//!    candidate: no candidate code has run yet, and the base is code that
//!    already landed. It says the host was too loaded or too flaky to judge
//!    ([`GateFailure::BaseDisagrees`]: exit [`gate::BASE_DISAGREES_EXIT`]
//!    with the gate's own pair of lines at the end of its stdout, naming the
//!    scenario and both exits). The task is gated `host_fault` with the
//!    evidence [`BASE_DISAGREES`], never `aborted`: the task stays where it
//!    was, its revisions and note do not move, nothing goes back to the
//!    worker, and neither `gate_rejections` nor `gate_aborts` grows or
//!    resets. The record names, besides `base`, `candidate`, `revision`,
//!    `scenarios`, `reason` and `log`, `evidence` `base_disagrees`,
//!    `scenario`, `exits` ([1, 0]), `setup_s` (the gate's `| gate time:`
//!    line's `setup <n> s`, left out when it printed none), `host_faults`
//!    (020's run in a row, which both evidences share), `backoff_ms`,
//!    `due_ms` (the store's), `base_disagrees` (this evidence's own run in a
//!    row, folded by the store) and `alert`. A base disagreement never
//!    carries `escalate`: the one that makes the run
//!    [`BASE_DISAGREES_ALERT_AT`] carries `alert` true instead, and every
//!    other one, the later ones of the same run too, carries false. That
//!    record is the alert until objective 030 exists (named by its event
//!    id, no second record of it), and the dispatcher's digest takes it to
//!    the supervisor once ([`crate::dispatch::digest::base_disagrees_alerts`],
//!    the tag `host gate-base-disagrees-<event id>`); 030 raises its
//!    `gate_base_disagrees` notice from the same record. No halt counts a
//!    host fault, whatever its evidence, and the task waits its recorded
//!    `due_ms` like any ([`host_wait`]). Every other harness error on the
//!    base (a first run that exits 2, `1, then 2`, the pair with any other
//!    exit) stays an abort and counts. The decision rests on the gate's
//!    recorded exit status and the pair of lines named in the record, never
//!    on the reason's text, on time or on a scenario's name; the wait rests
//!    on the recorded `due_ms`;
//!
//!    **The host's room is measured before the gate, never learned from
//!    its crash** ([`gate::Room`]). At the start of each judging, after the
//!    candidate is built and before the gate starts (only for a task that
//!    got a gate slot: a task that waits is neither checked nor recorded),
//!    the integrator checks, in this order, stopping at the first that falls
//!    short: the free KiB (`df`) of the gate's TMPDIR against
//!    SPAWN_GATE_MIN_FREE_GB (default 10, the floor `scripts/disk.sh` reads:
//!    one floor, one meaning); `MemAvailable` in MiB against
//!    SPAWN_GATE_MIN_FREE_MEMORY_MB (default 2048, the integrator's only);
//!    and, when SPAWN_TEST_DATABASE_URL is set in the integrator's
//!    environment (whatever [`gate::withhold_owners_cluster`] then decides
//!    for the gate), a connection to the test database within 10 s and a
//!    forced parallel query (a Gather with a worker, so its dynamic shared
//!    memory is exercised) within 10 s; not for a mission marked
//!    [`NO_TEST_DATABASE`], whose gate never gets the URL, so a test server
//!    that is down never holds back its work. A check that falls short runs no
//!    gate: the task is gated `no_room`, the path above, unchanged in its
//!    meaning (no verdict, no count, the same `gate_room_*` run, backoff and
//!    escalation), and the record names `check` (`disk`, `memory`,
//!    `database`, or `host scenario slot` for a scenario run that gave up
//!    waiting for one of the host's slots), `measured` and `threshold`
//!    (free KiB and the floor in KiB, with `free_kb`, `min_gb` and
//!    `tmpdir`; available MiB and the floor in MiB; the error and the
//!    probe, with the server named host:port/database, never the URL's
//!    password; the wait in milliseconds and the host's scenario budget),
//!    and a reason that names the three ([`short_of_room`]). A threshold of 0 disables its check; one
//!    that does not parse is an abort. Every check met: the gate runs as
//!    before, its own floor and exit 5 included. The decision rests on
//!    measures taken at the judging, recorded with their thresholds (design
//!    §14): a host whose test database cannot run a parallel query is found
//!    in seconds, not by a gate whose every database test fails 25 minutes
//!    in and reads as a regression;
//!
//!    **A report is judged against the checkpoint of the turn that produced
//!    it.** The dispatcher collects a report only after the turn that wrote
//!    it ended in the log, and the Bridge records a turn's checkpoint before
//!    its end; the `task.reported` record names that checkpoint in `commit`.
//!    The pushed head must also be that commit or a descendant of it
//!    ([`report_freshness`]); otherwise the verdict is `stale`, as above. A
//!    report that names a commit is never judged for lack of a checkpoint
//!    (the branch pushed when the workspace was mounted is only the task's
//!    base). A report with a null commit (a record from before reports named
//!    one) is judged by the rule above alone;
//! 5. an objective mission's free slots are filled ([`objectives`]): it keeps
//!    up to its worker limit N (`--workers`, default 1) of its tasks in
//!    flight, each on its own agent (its resident, then per-task workers),
//!    and never two for one objective. Filling happens on every pass, for
//!    every mission that is not halted, whatever its gate or any other
//!    mission's gate is doing. A halted mission gets no new task.
//!
//! **Every mission gets its step in every pass.** A pass visits every
//! mission: halts, budgets, landings and assignments never wait for another
//! mission. Only a landing ends anything early: it moves its source's main
//! and the baselines of the missions on it, so the rest of that source
//! waits for the next pass, which reads everything again; other sources go
//! on. A task waiting behind the owner's hold is no landing: it moved
//! nothing, and once its `task.held` names the active hold it is no landing
//! in flight either ([`landing_elsewhere`]), so the other missions on the
//! held source are judged as usual (their accepted tasks wait too). The ready tasks the pass found are given gates after every mission
//! had its step ([`Integrator::start_ready`]): the one that has waited
//! longest first, from when it was reported or from when its mission's
//! previous judging ended, whichever is later. The mission id decides
//! nothing, so two missions that are always ready take turns.
//!
//! **Gates run per mission, on threads.** A judging (step 4, from the
//! fetch of the pushed branch to the landing) runs on a thread of its own:
//! - a mission has at most one judging in flight, its lowest ready task:
//!   its tasks stay serial, each landing on the main the next is judged
//!   against. While it runs, the pass leaves the mirror of that source
//!   alone (no landing, fetch or judging for the mission or any other on
//!   its source: they share the mirror and the main it judges against);
//!   halts, budgets and assignments go on;
//! - at most `--gates N` (`SPAWN_INTEGRATE_GATES`) judgings run at once
//!   across missions, and N is [`DEFAULT_GATES`], one: the gates share one
//!   test database server whose gate login is a superuser, so a second
//!   gate's candidate could disturb the first's base runs. N up to
//!   [`MAX_GATES`] is allowed only with [`PER_GATE_SERVER`]`=1`, once each
//!   gate has a server of its own. A ready task over the cap waits for a
//!   later pass (said once). A mission whose scenarios directory holds
//!   [`NO_TEST_DATABASE`] gets no SPAWN_TEST_DATABASE_URL, so its judgings
//!   cannot reach the shared server and do not count against the cap: they
//!   run beside the others, still one per mission and per source;
//! - every gate gets its SPAWN_GATE_JOBS from the integrator, and starts
//!   only within the host's cores ([`gate::Cpu`]): the owner's
//!   SPAWN_GATE_JOBS when set, 1 on the shared test server, else the cores
//!   less SPAWN_GATE_WORKER_CORES (default a quarter, at least 1) divided
//!   among the gates that can run at once ([`gates_at_once`]: one per
//!   source, those on the shared server within `--gates`), at most 8. A
//!   gate whose jobs, with the running gates' jobs and the cores kept for
//!   the workers, would exceed the cores waits for a later pass (said
//!   once), as over the cap: no record, no count, nothing against the
//!   task. With no gate running, one always starts. (2026-11-08: each gate
//!   took half the 9 cores by gate.sh's default, two or three gates and
//!   the workers made a load of 18-20, and task 172's gate failed on its
//!   base.)
//!
//! A verdict a gate run gave binds what it judged and where (`inputs`:
//! base, candidate, controller commit, scenario-set digest, task scenario;
//! `env`: host, toolchain, runner; [`inputs`]). Each pass also runs the
//! nodes' level-triggered sweep (`spawn_node_sweep`, [`remote`]).
//!
//! Every `task.gated` also names its `class` ([`verdict_class`]: `code` for
//! a verdict on the work, `infrastructure` for one the host could not
//! judge, `superseded` for `stale`). A head judged alone too adds
//! `head_inputs`, read just before the head's own gate started. A record no
//! gate ran for (`stale`, a conflict or rejection found before the gate, a
//! `no_room` from the room check) has `env` null and the inputs it knows
//! ([`inputs::known`]). Nothing is decided from any of them.
//!
//! Every judging records its own outcome (`task.gated`, `task.landed`), as
//! before; the pass reads those records, never the thread's result. An
//! owner's landing (step 0) never touches a judging: one on another source
//! goes on and lands by the usual rules; one on the same source holds the
//! owner's request until the pass that reaps it (D1 above). A main moved
//! by anything else while a judging ran (`spawn mission moved`, a recorded
//! move behind Spawn's back) still makes its landing's compare-and-swap
//! fail: [`land`] records `stale` and a later pass judges the task again
//! against the new main (never discarded, never counted). A
//! finished thread is reaped only at the start of a pass, before the
//! missions are read, so no pass acts on a snapshot older than a judging's
//! records. A judging that panics before any record of its own is recorded
//! `aborted` ([`judged_or_aborted`]), so the three-aborts halt bounds a bug.
//! One that returns an error records nothing, as before threads: the error
//! is the operator's to read (a git that cannot run a merge is the host's,
//! not the work's; objective 008), and a later pass judges the task again.
//! TERM stops the process at once, as before: the gate under it dies
//! before any record, and the next integrator judges the task again from
//! nothing.
//!
//! **A drain finishes what the integrator started** (objective 37: a deploy
//! restart cost a running gate, 22-40 minutes each). A drain request
//! (SIGUSR1, or `spawn integrate --drain` with the same root, which finds
//! the integrator by its pid file `<root>/integrate.pid`, sends it the
//! signal and waits until that process is gone) records
//! `integrator.draining` {`gates`: the tasks whose gates run, `bound_s`}.
//! From then on no gate, owner judging or base warm starts; the passes go
//! on otherwise (holds, step 0's owner landings, budgets, assignments, the
//! landing of a verdict that arrives). Once no judging of its runs and a
//! pass left no landing to act on (a task to land that landed, went stale
//! or failed is acted on by the next pass; one behind the owner's hold
//! waits for the hold, not for the drain), it records `integrator.drained`
//! and exits 0. `SPAWN_INTEGRATE_DRAIN_SECS` (default 7200, a whole number
//! from 1 to 86400, anything else refused at start) bounds it, counted from
//! the draining record: at the bound the gates still running are halted
//! ([`gate::Halt`]: their process groups killed, as a gate past its time
//! limit is, and their threads record nothing), `integrator.drain_expired`
//! names their tasks and the integrator exits 0; the dispatcher tells the
//! supervisor once (`dispatch::digest::drain_expiries`). So nothing the
//! integrator starts outlives it, as warm.rs requires.
//!
//! Like the dispatcher, it keeps no state of its own beyond the gates it is
//! running: the control stream says what was judged and landed. An advisory
//! lock allows one integrator per database (and schema); it belongs to the
//! connection.
//!
//! **One integrator per database, for its life** (objective 221: at 15:03 a
//! second integrator, started by hand where its default gate script was not,
//! took every pass the unit's integrator left idle and aborted every gate it
//! ran). At start, before the database is touched, the gate script must be
//! a file this process can read (the gate runs it with sh); otherwise the
//! start is refused, saying whether SPAWN_GATE named it or its default was
//! read from the working directory. Then the lock is taken on a connection
//! of its own, named "spawn integrate pid=<pid>" (`application_name`),
//! before anything is written, and kept for the process's life, idle or not
//! (`--once` too). A start that finds it held says so and asks every 0.5 s
//! for 15 s, so a deploy's restart takes it; still held, it exits 1 naming
//! the holder (its connection's name and start), nothing recorded and no
//! root made. Under the unit (Restart=always, RestartSec=10) a refused start
//! is started again 10 s later, each start waiting its 15 s, so systemd's
//! start limit is never reached. After a pass that failed it reads once
//! whether its connection still holds the lock, and keeps it if so; a
//! connection that ended is dropped, and the next pass asks for the lock on
//! a new one: refused by its own old connection it waits, refused by
//! another integrator it stops (exit 1, naming the holder). Nothing is read
//! on every pass.

use std::cell::RefCell;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde::de::Error as _;
use serde_json::{Value, json};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::port::CommandQueue;
use spawn_host::LocalWorkspaceStore;
use spawn_postgres::{ActivityEvent, PostgresStore};

use crate::commit_now::{CommitNow, commit_now};
use crate::config::{loop_interval, workspace_root};
use crate::gate::{self, GateFailure, RoomFailure};
use crate::{Flags, env_or, open_store};
use crate::{main_merge, objectives, objectives::frontier::MapReader, sources};

mod host;
mod inputs;
pub(crate) mod judging;
mod landing;
pub(crate) mod owner;
mod reads;
mod remote;
mod retained;
mod verdicts;
mod warm;

pub(crate) use remote::{is_result_name, publish_context_pack};

/// The lock file in a mounted gateway spool's root ([`remote::SPOOL_LOCK`]),
/// for the remote agents' tests to mount one.
#[cfg(test)]
pub(crate) const REMOTE_SPOOL_LOCK: &str = remote::SPOOL_LOCK;

#[cfg(test)]
use landing::SUMMARY_CHARS;
use landing::{
    LANDING_IDENTITY, Landing, Reading, TITLE_CHARS, cut, land, landing_candidate,
    landing_elsewhere, main_moved, materialize_candidate, merged_tree, read_main, short_commit,
    solved_on_base, stale_on_main_move, unlandable,
};
pub(crate) use landing::{SOLVED_ON_BASE, commit_landing, landing_message};

#[cfg(test)]
use verdicts::{
    CANNOT_JUDGE, MAIN_RED, NOTE_COMMITS, before_the_candidate, cannot_judge_cause,
    incompatible_note,
};
use verdicts::{
    LOAD_SENSITIVE, Rejection, aborted, base_disagrees_fields, base_only_fault,
    cannot_judge_fields, capped_host_fault, gate_host_fault_fields, host_fault_fields,
    load_sensitive_parked_fields, main_red_fields, markers_note, no_room, on_the_head, over_budget,
    red_as_host_fault, red_believed, rejected_fields, rejection, short_of_room,
};

/// Gate aborts in a row that halt a mission, or gate rejections of one
/// objective in a row that yield it (`objectives::yields`). Rejections
/// themselves halt nothing ([`halt_reason`]).
pub(crate) const HALT_AFTER: u32 = 3;

/// The wait before the first retry of a gate that had no room; it doubles
/// with each `no_room` in a row, up to [`ROOM_BACKOFF_MAX`].
const ROOM_BACKOFF: Duration = Duration::from_mins(5);

/// The longest wait between two tries of a gate that had no room.
const ROOM_BACKOFF_MAX: Duration = Duration::from_mins(40);

/// How long a mission's gate may go without room before the supervisor is
/// told, once per run.
const ROOM_ESCALATE_AFTER: Duration = Duration::from_hours(2);

/// The wait after the first host fault in a row, unless
/// `SPAWN_GATE_HOST_FAULT_BACKOFF_SECS` says otherwise; it doubles with each
/// host fault in a row, up to [`HOST_FAULT_BACKOFF_MAX`].
const HOST_FAULT_BACKOFF: Duration = Duration::from_mins(5);

/// The longest wait after a host fault.
const HOST_FAULT_BACKOFF_MAX: Duration = Duration::from_hours(1);

/// The host fault in a row that is escalated to the supervisor (once per
/// run: the later ones are not). Only 020's evidence escalates: a base that
/// disagrees with itself raises an alert at [`BASE_DISAGREES_ALERT_AT`].
const HOST_FAULT_ESCALATE_AT: u32 = 2;

/// The base disagreement in a row that raises the mission's alert (once per
/// run, carried by that record): the owner's ruling of 2026-11-06, where
/// 020's evidence escalates at two.
const BASE_DISAGREES_ALERT_AT: u32 = 3;

/// The test database server's log (`log_line_prefix` `%m [%p] `), read for
/// a crash in a gate's window. Optional.
const TEST_DATABASE_LOG: &str = "SPAWN_TEST_DATABASE_LOG";

/// Wall clock of one gate run: `SPAWN_GATE_WALL_CLOCK_MINUTES`, 120 by
/// default. The gate grows with every objective whose scenario it runs (an
/// unsolved one runs twice on the base), so the bound is a setting: on
/// 2026-11-06 a fixed 45 minutes aborted a healthy gate still in its
/// regression phase, and three such aborts halt a mission. spawn-maintenance
/// keeps the scratch of a gate that runs, whatever this is (the gate's own
/// record in its scratch, scripts/disk.sh); a scratch without that record
/// goes by its age, which scripts/maintenance.sh never takes under this.
fn gate_wall_clock() -> Duration {
    wall_clock_minutes(crate::config::env_value("SPAWN_GATE_WALL_CLOCK_MINUTES").as_deref())
}

/// [`gate_wall_clock`] from the setting's text: a whole number of minutes
/// from 1 up; anything else is the default.
fn wall_clock_minutes(text: Option<&str>) -> Duration {
    const DEFAULT_MINUTES: u64 = 120;
    let minutes = text
        .and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|minutes| *minutes > 0)
        .unwrap_or(DEFAULT_MINUTES);
    Duration::from_mins(minutes)
}

/// The most one silence adds to a task's active time, unless
/// `SPAWN_BUDGET_GAP_SECS` says otherwise ([`active_ms`]).
const BUDGET_GAP: Duration = Duration::from_mins(5);

/// [`BUDGET_GAP`] from the setting's text: a whole number of seconds from 1
/// up; anything else is the default.
pub(crate) fn budget_gap(text: Option<&str>) -> Duration {
    text.and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map_or(BUDGET_GAP, Duration::from_secs)
}

/// The events that are the model's progress: a gap ending in one is time a
/// worker worked ([`active_ms`]). Not `message.received`: that is a prompt
/// arriving (ingest's user turn: a delivery, a nudge, a job's
/// notification), and the gap before it is the worker waiting for it.
const PROGRESS: [&str; 6] = [
    "tool.started",
    "tool.completed",
    "tool.failed",
    "job.started",
    "job.ended",
    "turn.stopped",
];

/// Milliseconds a task delivered at `delivered_at_ms` could work by
/// `now_ms`: what its minute budget measures. `events` are its session's
/// events since delivery, in log order, without the readings (the Bridge's
/// `screen.observed`, the observer's `observation.recorded`: a busy pane
/// is re-read every 30 s, also while Claude Code only retries a model API
/// that is down, so a reading says the pane is busy, not that work moves).
///
/// The points are the delivery, each event and now. A gap that ends in the
/// model's progress (a tool call starting or ending, a background job
/// starting or ending, a turn stopping: [`PROGRESS`]) counts, at most
/// `gap_ms`: a worker at work makes progress far more often. Any other gap
/// counts nothing: one that ends in a failed turn (the model API did not
/// answer), in a prompt arriving or a command (a delivery, a nudge, a
/// resume: the worker waited), or in the engine's own events (a start, an
/// unmount). The gap
/// from the last event to now counts at most `gap_ms`. A long tool still
/// counts: a gap inside a tool call or background job that later ended (its
/// `tool.completed`, `tool.failed` or `job.ended` with the same id) gets
/// the time the whole fleet was alive in it (`fleet_alive(from_id, to_id)`:
/// the log's gaps between those two events, all events, readings included,
/// each capped at `gap_ms`), at least the cap and at most the gap.
///
/// Why no outage can by itself put a task over budget. The fleet stopped,
/// the host frozen or rebooted, a dead engine: the session is silent, and
/// the gap ends in the restart's command, which counts nothing, or is the
/// gap to now, at most `gap_ms`; a tool it interrupted never ends, so its
/// gap is not inside one, and a frozen host writes nothing anywhere, so the
/// fleet's own gap is capped. A model API outage: Claude Code retries behind
/// a busy pane, whose readings are no points; each retried turn ends in
/// `turn.failed` and each nudge in a command, which count nothing; only the
/// model's first progress after it counts the gap before it, at most
/// `gap_ms`. So an outage of any length or cause adds at most `gap_ms`,
/// with one bound that is not the cap: a subagent (an agent job,
/// `job.started` kind `agent`) open across a model API outage retries in
/// sidechain lines the log does not carry, and once it fails its
/// `job.ended` pairs with its start, so its gap counts the fleet's alive
/// time, which a model API outage does not interrupt. That adds up to
/// Claude Code's retry window for the subagent, not the outage's length:
/// a failed subagent ends its job (rev-e, session 145 on 2026-11-07).
/// The safe side: a model that thinks or streams for longer than `gap_ms`
/// without a tool call counts `gap_ms`, and a hung tool that never ends
/// counts `gap_ms` (the stall rules own a hung session).
pub(crate) fn active_ms(
    delivered_at_ms: i64,
    now_ms: i64,
    events: &[ActivityEvent],
    gap_ms: i64,
    mut fleet_alive: impl FnMut(i64, i64) -> Result<i64, String>,
) -> Result<i64, String> {
    let capped = |from: i64, to: i64| (to - from).clamp(0, gap_ms);
    let (Some(first), Some(last)) = (events.first(), events.last()) else {
        return Ok(capped(delivered_at_ms, now_ms));
    };
    // covered[k] > 0: the gap after events[k] lies inside a tool or job
    // that ended.
    let mut covered = vec![0i64; events.len()];
    let mut open: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (index, event) in events.iter().enumerate() {
        let Some(key) = event.key.as_deref() else {
            continue;
        };
        match event.name.as_str() {
            "tool.started" | "job.started" => {
                open.insert(key, index);
            }
            "tool.completed" | "tool.failed" | "job.ended" => {
                if let Some(start) = open.remove(key) {
                    covered[start] += 1;
                    covered[index] -= 1;
                }
            }
            _ => {}
        }
    }
    let progress = |event: &ActivityEvent| PROGRESS.contains(&event.name.as_str());
    let first_gap = if progress(first) {
        capped(delivered_at_ms, first.at_ms)
    } else {
        0
    };
    let mut total = first_gap + capped(last.at_ms, now_ms);
    let mut inside = 0;
    for (index, pair) in events.windows(2).enumerate() {
        inside += covered[index];
        let gap = (pair[1].at_ms - pair[0].at_ms).max(0);
        total += if inside > 0 && gap > gap_ms {
            fleet_alive(pair[0].id, pair[1].id)?.clamp(gap_ms, gap)
        } else if inside > 0 || progress(&pair[1]) {
            gap.min(gap_ms)
        } else {
            0
        };
    }
    Ok(total)
}

/// Guard against runaway candidates: `SPAWN_MAX_PATCH_BYTES`, 64 MiB by
/// default ([`patch_bytes`]).
const MAX_PATCH_BYTES: usize = 64 << 20;

/// The least a patch bound may be: 1 MiB.
const MIN_PATCH_BYTES: usize = 1 << 20;

/// The most a patch bound may be: 256 MiB.
const PATCH_BYTES_CEILING: usize = 256 << 20;

/// [`MAX_PATCH_BYTES`] from the setting's text: a whole number of bytes,
/// clamped to [`MIN_PATCH_BYTES`]`..=`[`PATCH_BYTES_CEILING`]; anything else
/// is the default. A generated change may be large (a lockfile, a rebuilt
/// table), so the bound is a setting, never the old 1 MiB constant that
/// rejected real work.
fn patch_bytes(text: Option<&str>) -> usize {
    text.and_then(|text| text.trim().parse::<usize>().ok())
        .map_or(MAX_PATCH_BYTES, |bytes| {
            bytes.clamp(MIN_PATCH_BYTES, PATCH_BYTES_CEILING)
        })
}

/// The patch bound now: [`patch_bytes`] of `SPAWN_MAX_PATCH_BYTES`.
fn max_patch_bytes() -> usize {
    patch_bytes(crate::config::env_value("SPAWN_MAX_PATCH_BYTES").as_deref())
}

/// A patch bound in words for a rejection: whole MiB when it is one, bytes
/// otherwise.
fn patch_bytes_words(bytes: usize) -> String {
    if bytes.is_multiple_of(1 << 20) {
        format!("{} MiB", bytes >> 20)
    } else {
        format!("{bytes} bytes")
    }
}

/// Characters of gate output quoted back to the worker.
const NOTE_LOG_CHARS: usize = 4000;

/// How long a pass waits for a pushed branch that lags the agent's latest
/// checkpoint before it gates the task `stale`: the pusher pushes a branch at
/// most once per [`crate::push::INTERVAL`].
const PUSH_WAIT: Duration = Duration::from_secs(12);

/// Pause between two looks at a lagging pushed branch.
const PUSH_POLL: Duration = Duration::from_millis(500);

/// Who the integrator's commands come from.
const PRINCIPAL: &str = "spawn-integrate";

/// The usage of `spawn integrate`, the only copy (main's help reads it).
pub(crate) const USAGE: &str =
    "usage: spawn integrate [--once | --drain] [--root <dir>] [--gates <n>]";

/// Gates that run at once, across missions, unless `--gates` or
/// `SPAWN_INTEGRATE_GATES` says otherwise. One: concurrent gates share one
/// test PostgreSQL server whose gate login is a superuser, so one gate's
/// candidate code could disturb another gate's base runs (and an
/// "unsolved" would be cached) or its candidate's checks.
pub(crate) const DEFAULT_GATES: usize = 1;

/// The opt-in that allows more than one gate: set to `1` only when each
/// gate gets a test database server of its own.
pub(crate) const PER_GATE_SERVER: &str = "SPAWN_TEST_DATABASE_PER_GATE";

/// Cluster-wide opt-out of the shared test database (`SPAWN_GATE_NO_DB=1`),
/// allowing concurrent multi-gate judging when gates need no Postgres server.
pub(crate) const GATE_NO_DB: &str = "SPAWN_GATE_NO_DB";

/// The most gates `--gates` allows: each holds two trees, their builds and
/// a share of the test database.
pub(crate) const MAX_GATES: usize = 64;

/// How many gates may run at once: `--gates`, else `SPAWN_INTEGRATE_GATES`,
/// else [`DEFAULT_GATES`]; a whole number from 1 to [`MAX_GATES`], and more
/// than one only with [`PER_GATE_SERVER`]`=1` (`per_gate`) or [`GATE_NO_DB`]`=1`.
#[cfg(test)]
pub(crate) fn gate_slots(
    flag: Option<String>,
    env: Option<String>,
    per_gate: Option<&str>,
) -> Result<usize, String> {
    gate_slots_with(flag, env, per_gate, None, false)
}

fn gate_slots_from(flags: &Flags) -> Result<usize, String> {
    let remote_required =
        remote::gate_remote(crate::config::env_value) == Ok(Some(remote::Fallback::RemoteRequired));
    gate_slots_with(
        flags.get("gates"),
        crate::config::env_value("SPAWN_INTEGRATE_GATES"),
        crate::config::env_value(PER_GATE_SERVER).as_deref(),
        crate::config::env_value(GATE_NO_DB).as_deref(),
        remote_required,
    )
    .map_err(|error| format!("{error}\n{USAGE}"))
}

/// [`gate_slots`] with [`GATE_NO_DB`] (`no_db`) and whether every gate is
/// judged on a node (`remote_required`, `SPAWN_GATE_REMOTE=node-required`):
/// each node gate runs its own PostgreSQL, so more than one judging at once
/// shares no test server here (AR-5C §3.3 item 11).
pub(crate) fn gate_slots_with(
    flag: Option<String>,
    env: Option<String>,
    per_gate: Option<&str>,
    no_db: Option<&str>,
    remote_required: bool,
) -> Result<usize, String> {
    let Some((name, text)) = flag
        .map(|text| ("--gates", text))
        .or_else(|| env.map(|text| ("SPAWN_INTEGRATE_GATES", text)))
    else {
        return Ok(DEFAULT_GATES);
    };
    let concurrent_safe = remote_required
        || per_gate.map(str::trim) == Some("1")
        || no_db.map(str::trim) == Some("1");
    match text.trim().parse::<usize>() {
        Ok(1) => Ok(1),
        Ok(slots) if (2..=MAX_GATES).contains(&slots) => {
            if concurrent_safe {
                Ok(slots)
            } else {
                Err(format!(
                    "{name}={slots}: more than one gate at once is unsafe while the gates share \
                     one test database server (its gate login is a superuser); set \
                     {PER_GATE_SERVER}=1 only once each gate has a server of its own, or \
                     {GATE_NO_DB}=1 when gates need no test database"
                ))
            }
        }
        _ => Err(format!(
            "{name} is a whole number from 1 to {MAX_GATES}, not '{text}'"
        )),
    }
}

/// Lifecycle state of a mission in `mission_missions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MissionState {
    #[default]
    Open,
    Active,
    Done,
    Dropped,
}

/// Who accepts a mission's task before the gate judges it (`mission_missions.accept`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcceptPolicy {
    Review,
    Gate,
}

impl AcceptPolicy {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "review" => Ok(Self::Review),
            "gate" => Ok(Self::Gate),
            other => Err(format!(
                "invalid mission accept policy {other:?}: expected \"review\" or \"gate\""
            )),
        }
    }
}

/// Coupled state of a mission's current `no_room` gate run (`gate_room_*`).
/// `since_ms` and `last_ms` record the store's `clock_timestamp()` wall clock,
/// which is not monotonic (`last_ms < since_ms` is valid; consumers use
/// saturating arithmetic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoomRun {
    Idle,
    Active {
        task: i64,
        since_ms: i64,
        last_ms: i64,
        waits: NonZeroU32,
        escalated: bool,
    },
}

impl RoomRun {
    fn try_from_fields(
        task: Option<i64>,
        since_ms: Option<i64>,
        last_ms: Option<i64>,
        waits: u32,
        escalated: bool,
    ) -> Result<Self, String> {
        match (task, since_ms, last_ms, NonZeroU32::new(waits), escalated) {
            (None, None, None, None, false) => Ok(Self::Idle),
            (Some(task), Some(since_ms), Some(last_ms), Some(waits), escalated) => {
                Ok(Self::Active {
                    task,
                    since_ms,
                    last_ms,
                    waits,
                    escalated,
                })
            }
            _ => Err(format!(
                "inconsistent gate room run fields: task={task:?}, since_ms={since_ms:?}, \
                 last_ms={last_ms:?}, waits={waits}, escalated={escalated}"
            )),
        }
    }
}

/// Coupled state of a mission's current `host_fault` gate run (`gate_host_*`,
/// `gate_base_disagrees`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostFaultRun {
    Idle,
    Active {
        faults: NonZeroU32,
        task: i64,
        due_ms: Option<i64>,
        base_disagrees: u32,
    },
}

impl HostFaultRun {
    fn try_from_fields(
        faults: u32,
        task: Option<i64>,
        due_ms: Option<i64>,
        base_disagrees: u32,
    ) -> Result<Self, String> {
        if base_disagrees > faults {
            return Err(format!(
                "invalid host fault run: gate_base_disagrees ({base_disagrees}) > \
                 gate_host_faults ({faults})"
            ));
        }
        match (NonZeroU32::new(faults), task, due_ms) {
            (None, None, None) => Ok(Self::Idle),
            (Some(faults), Some(task), due_ms) => Ok(Self::Active {
                faults,
                task,
                due_ms,
                base_disagrees,
            }),
            _ => Err(format!(
                "inconsistent host fault run fields: faults={faults}, task={task:?}, \
                 due_ms={due_ms:?}, base_disagrees={base_disagrees}"
            )),
        }
    }
}

/// Coupled state of a mission's current consecutive gate rejection run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RejectionRun {
    Idle,
    SingleObjective { count: NonZeroU32, objective: u32 },
    MixedOrUnscoped { count: NonZeroU32 },
}

impl RejectionRun {
    fn try_from_fields(rejections: u32, objective: Option<u32>) -> Result<Self, String> {
        match (NonZeroU32::new(rejections), objective) {
            (None, None) => Ok(Self::Idle),
            (None, Some(obj)) => Err(format!(
                "inconsistent rejection run: gate_rejection_objective ({obj}) set with \
                 gate_rejections == 0"
            )),
            (Some(count), Some(objective)) => Ok(Self::SingleObjective { count, objective }),
            (Some(count), None) => Ok(Self::MixedOrUnscoped { count }),
        }
    }
}

/// Coupled scenario count floor and the scenario filenames captured at that floor.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScenarioFloor<'a> {
    Unset,
    Set {
        count: NonZeroU32,
        names: Option<&'a [String]>,
    },
}

impl<'a> ScenarioFloor<'a> {
    fn try_from_fields(floor: u32, names: Option<&'a [String]>) -> Result<Self, String> {
        match (NonZeroU32::new(floor), names) {
            (None, None) => Ok(Self::Unset),
            (None, Some(_)) => Err(
                "inconsistent scenario floor: scenario_names present when scenario_floor == 0"
                    .to_string(),
            ),
            (Some(count), names) => Ok(Self::Set { count, names }),
        }
    }
}

/// Coupled state of a task's load-sensitive bound (`gate_load_sensitive_*`,
/// `gate_parked_pushed`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum LoadSensitiveState<'a> {
    Clear,
    Observed {
        pushed: &'a str,
        scenarios: &'a [String],
    },
    Parked {
        pushed: &'a str,
        scenarios: &'a [String],
    },
}

impl<'a> LoadSensitiveState<'a> {
    fn try_from_fields(
        pushed: Option<&'a str>,
        scenarios: Option<&'a [String]>,
        parked: Option<&'a str>,
    ) -> Result<Self, String> {
        match (pushed, scenarios, parked) {
            (None, None, None) => Ok(Self::Clear),
            (Some(pushed), sc, None) => Ok(Self::Observed {
                pushed,
                scenarios: sc.unwrap_or(&[]),
            }),
            (Some(pushed), sc, Some(parked)) if pushed == parked => Ok(Self::Parked {
                pushed: parked,
                scenarios: sc.unwrap_or(&[]),
            }),
            (Some(pushed), _, Some(parked)) => Err(format!(
                "inconsistent load-sensitive state: gate_parked_pushed ({parked:?}) != \
                 gate_load_sensitive_pushed ({pushed:?})"
            )),
            (None, sc, parked) => Err(format!(
                "inconsistent load-sensitive state: gate_load_sensitive_pushed is None with \
                 scenarios_present={}, parked={parked:?}",
                sc.is_some()
            )),
        }
    }
}

/// One mission with a gate the integrator visits, from `gated_missions`.
#[derive(Debug, Clone)]
pub(crate) struct Mission {
    pub(crate) id: i64,
    /// `open` or `active`; `done` while the closure rule lets its work go
    /// on (`spawn_task_may_continue`).
    pub(crate) state: MissionState,
    pub(crate) gate: String,
    pub(crate) accept: String,
    pub(crate) budget: Option<Value>,
    pub(crate) baseline: Option<String>,
    pub(crate) halted: Option<String>,
    /// The `mission.halted` record's database time (null for hand-built
    /// missions or a halt folded before the column existed): the anchor for
    /// the auto-resume repair signals (only events after it count).
    pub(crate) halt_at_ms: Option<i64>,
    /// The owner has paused it (objective 099): no objective is assigned
    /// to it (`spawn_objective_assign` would refuse) until it is resumed.
    pub(crate) paused: bool,
    pub(crate) scenario_floor: u32,
    /// The scenario file names (`*.sh`) the gate directory held at the
    /// gating that set `scenario_floor` (the latest at the floor since the
    /// mission's last resume), folded by the store from that `task.gated`'s
    /// `scenario_names`; none before such a gating, or from a record without
    /// them. A halt on the floor names the ones gone since ([`floor_gone`]).
    pub(crate) scenario_names: Option<Vec<String>>,
    /// The gate directory's scenario file names as this pass read them, for
    /// the gating's record (`scenario_names`): never the store's.
    pub(crate) scenarios_now: Option<Vec<String>>,
    pub(crate) gate_rejections: u32,
    /// The objective every rejection of the current `gate_rejections` run
    /// was a task of, folded by the store; none when there is no run or the
    /// run spans objectives (or a task without one). A run of one
    /// objective's rejections yields that objective
    /// ([`crate::objectives::yields`]) and does not halt the mission.
    pub(crate) gate_rejection_objective: Option<u32>,
    pub(crate) gate_aborts: u32,
    /// The latest infrastructure `aborted` verdict's retry due time (DB
    /// clock, the record's time plus the 15/60/180 s abort backoff):
    /// [`gate_wait`] holds the task until it.
    pub(crate) gate_abort_due_ms: Option<i64>,
    /// Bounded automatic abort-halt recoveries already taken in this episode
    /// (reset by a human/owner resume), and the DB time of the last one.
    pub(crate) auto_resume_count: u32,
    pub(crate) last_auto_resume_ms: Option<i64>,
    /// The mission's current run of `no_room` gate outcomes, folded by the
    /// store: the task it is about (a run is one task's; it ends when that
    /// task leaves the gate), when it began, when the latest was recorded,
    /// how many, and whether one carried `escalate`.
    pub(crate) gate_room_task: Option<i64>,
    pub(crate) gate_room_since_ms: Option<i64>,
    pub(crate) gate_room_last_ms: Option<i64>,
    pub(crate) gate_room_waits: u32,
    pub(crate) gate_room_escalated: bool,
    /// Main of the mission's source is red on a check ([`Red`], the store's
    /// `mission_source_reds` row): none while it is not.
    pub(crate) red: Option<Red>,
    /// The database's clock when the store read the mission
    /// (`spawn_now_ms()`, in the same query): the gate's due times are the
    /// store's (`gate_room_last_ms` is its record's time, `gate_host_due_ms`
    /// that plus the backoff), so a wait is measured against it, never the
    /// host's clock ([`gate_wait`]). Absent only in a mission built by hand.
    pub(crate) now_ms: Option<i64>,
    /// The mission's current run of `host_fault` gate outcomes, folded by
    /// the store: how many in a row, the task the latest was about, and the
    /// latest record's `due_ms` (its own time plus its backoff).
    pub(crate) gate_host_faults: u32,
    pub(crate) gate_host_task: Option<i64>,
    pub(crate) gate_host_due_ms: Option<i64>,
    /// The mission's current run of `host_fault` gate outcomes whose
    /// evidence is a base that disagreed with itself (objective 033), folded
    /// by the store: the record that makes it [`BASE_DISAGREES_ALERT_AT`]
    /// carries `alert`, and every other one does not.
    pub(crate) gate_base_disagrees: u32,
    pub(crate) objectives: Option<Value>,
    /// The labels a node must advertise to run the mission's agent and
    /// gate jobs (none: any node).
    pub(crate) node_labels: Vec<String>,
    /// When the mission was last configured (`mission.configured`), on the
    /// database's clock: an overrun chain's hold ends with a configure newer
    /// than its escalated record ([`crate::objectives`]).
    pub(crate) configured_ms: Option<i64>,
    pub(crate) source: Option<String>,
    /// The owner's active hold on its source (the `source.held` record's
    /// event id), if one, as the pass read it: which of its landing tasks
    /// wait behind it ([`Mission::in_flight`]). A landing never trusts it:
    /// [`land`] reads the hold from the store under the landing lock.
    pub(crate) hold: Option<i64>,
    /// Its tasks the closure rule lets go on: every open task of an open
    /// mission; of a done one, delivered, reported, accepted and landing.
    pub(crate) tasks: Vec<Task>,
}

#[derive(Deserialize)]
struct RawMission {
    id: i64,
    #[serde(default)]
    state: MissionState,
    gate: String,
    accept: String,
    #[serde(default)]
    budget: Option<Value>,
    #[serde(default)]
    baseline: Option<String>,
    #[serde(default)]
    halted: Option<String>,
    #[serde(default)]
    halt_at_ms: Option<i64>,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    scenario_floor: u32,
    #[serde(default)]
    scenario_names: Option<Vec<String>>,
    #[serde(default)]
    gate_rejections: u32,
    #[serde(default)]
    gate_rejection_objective: Option<u32>,
    #[serde(default)]
    gate_aborts: u32,
    #[serde(default)]
    gate_abort_due_ms: Option<i64>,
    #[serde(default)]
    auto_resume_count: u32,
    #[serde(default)]
    last_auto_resume_ms: Option<i64>,
    #[serde(default)]
    gate_room_task: Option<i64>,
    #[serde(default)]
    gate_room_since_ms: Option<i64>,
    #[serde(default)]
    gate_room_last_ms: Option<i64>,
    #[serde(default)]
    gate_room_waits: u32,
    #[serde(default)]
    gate_room_escalated: bool,
    #[serde(default)]
    red: Option<Red>,
    #[serde(default)]
    now_ms: Option<i64>,
    #[serde(default)]
    gate_host_faults: u32,
    #[serde(default)]
    gate_host_task: Option<i64>,
    #[serde(default)]
    gate_host_due_ms: Option<i64>,
    #[serde(default)]
    gate_base_disagrees: u32,
    #[serde(default)]
    objectives: Option<Value>,
    #[serde(default)]
    node_labels: Vec<String>,
    #[serde(default)]
    configured_ms: Option<i64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    hold: Option<i64>,
    #[serde(default)]
    tasks: Vec<Task>,
}

impl From<RawMission> for Mission {
    fn from(raw: RawMission) -> Self {
        Self {
            id: raw.id,
            state: raw.state,
            gate: raw.gate,
            accept: raw.accept,
            budget: raw.budget,
            baseline: raw.baseline,
            halted: raw.halted,
            halt_at_ms: raw.halt_at_ms,
            paused: raw.paused,
            scenario_floor: raw.scenario_floor,
            scenario_names: raw.scenario_names,
            scenarios_now: None,
            gate_rejections: raw.gate_rejections,
            gate_rejection_objective: raw.gate_rejection_objective,
            gate_aborts: raw.gate_aborts,
            gate_abort_due_ms: raw.gate_abort_due_ms,
            auto_resume_count: raw.auto_resume_count,
            last_auto_resume_ms: raw.last_auto_resume_ms,
            gate_room_task: raw.gate_room_task,
            gate_room_since_ms: raw.gate_room_since_ms,
            gate_room_last_ms: raw.gate_room_last_ms,
            gate_room_waits: raw.gate_room_waits,
            gate_room_escalated: raw.gate_room_escalated,
            red: raw.red,
            now_ms: raw.now_ms,
            gate_host_faults: raw.gate_host_faults,
            gate_host_task: raw.gate_host_task,
            gate_host_due_ms: raw.gate_host_due_ms,
            gate_base_disagrees: raw.gate_base_disagrees,
            objectives: raw.objectives,
            node_labels: raw.node_labels,
            configured_ms: raw.configured_ms,
            source: raw.source,
            hold: raw.hold,
            tasks: raw.tasks,
        }
    }
}

impl<'de> Deserialize<'de> for Mission {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawMission::deserialize(deserializer)?;
        let mission = Self::from(raw);
        mission.validate_wire().map_err(D::Error::custom)?;
        Ok(mission)
    }
}

/// Main of a source red on a check (docs/fleet-architecture.md §10.3, "Main
/// is red"; issue #373): the store's fold of its `source.main_red` records
/// less the scenario-scoped `source.main_green` that ends the episode. The
/// ledger's identity is `(source, scenario)` — one `Red` per red episode;
/// the GATED read restricts the episodes to the mission's baseline main
/// (commit-mapped, the same set the server's probe due guard uses) and
/// picks the NEWEST episode (`red_ms` desc, then `since_ms` desc, then
/// scenario) as the scenario the integrator judges — never the oldest,
/// which let a permanently stuck episode on an older main shadow the
/// current red. Every episode stays visible through the alert read.
/// `main` is the picked episode's main mapped through the commit map,
/// `scenario` the check, `since_ms` the first red record's time of the
/// picked episode, `latest_ms` the commit-mapped `max(red_ms)` over ALL of
/// the source's episodes on this main (the exact anchor the server due
/// guard compares, so this client's interval decision cannot disagree with
/// the `source.main_probe` rejection), and `probed_ms` the latest source
/// probe gate's (the store's `clock_timestamp()` wall clock all three, so
/// ordering is not monotonic and consumers use saturating arithmetic).
/// `probed_candidates` is the append-only ledger of candidate SHAs a probe
/// gate has already spent on this source's red main; it is folded in the
/// separate source-keyed `mission_source_red_probes` table and joined onto
/// the episode read (the JSON shape here is unchanged): a task whose
/// candidate SHA is absent probes immediately (the fresh-SHA bypass of the
/// one-hour `MAIN_RED_PROBE_MS` wait), while a SHA present in the ledger
/// keeps the interval backoff.
#[derive(Debug, Clone)]
pub(crate) struct Red {
    pub(crate) main: String,
    pub(crate) scenario: String,
    pub(crate) since_ms: i64,
    pub(crate) latest_ms: i64,
    pub(crate) probed_ms: Option<i64>,
    pub(crate) probed_candidates: Vec<String>,
}

#[derive(Deserialize)]
struct RawRed {
    main: String,
    scenario: String,
    since_ms: i64,
    latest_ms: i64,
    #[serde(default)]
    probed_ms: Option<i64>,
    #[serde(default)]
    probed_candidates: Vec<String>,
}

impl<'de> Deserialize<'de> for Red {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawRed::deserialize(deserializer)?;
        if raw.main.trim().is_empty() {
            return Err(D::Error::custom("red.main must not be empty"));
        }
        if raw.scenario.trim().is_empty() {
            return Err(D::Error::custom("red.scenario must not be empty"));
        }
        Ok(Self {
            main: raw.main,
            scenario: raw.scenario,
            since_ms: raw.since_ms,
            latest_ms: raw.latest_ms,
            probed_ms: raw.probed_ms,
            probed_candidates: raw.probed_candidates,
        })
    }
}

/// One open `mission_source_reds` episode for a source, read without the
/// baseline-`main` filter (issue #523). The GATED query only projects
/// the newest red matching the mission baseline; retirement must consider every
/// scenario episode so an old-SHA check that was deleted still clears.
#[derive(Debug, Deserialize)]
struct SourceRedEpisode {
    scenario: String,
    main: String,
    #[serde(default)]
    since_ms: i64,
    #[serde(default)]
    red_ms: i64,
}

/// Which scenario, if any, must be passed as `SPAWN_GATE_BASE_CHECK` for this
/// judging and credited with `source.main_green` when `base_check` succeeds.
///
/// A matching-main probe (`probe == true`) keeps the exact #373 contract: it
/// never receives `SPAWN_GATE_BASE_CHECK` and only uses `mission.red` to
/// recognize a passing `base_check`. Otherwise, when `mission.red` is absent
/// because `m.baseline` already moved past an older-main red episode, fall
/// back to the source-wide red ledger (`SOURCE_REDS_FOR_SOURCE`) and pick the
/// newest present `check-*.sh` episode whose `main` differs from `main`.
fn base_check_target_for_judging(
    store: &PostgresStore,
    mission: &Mission,
    source: &str,
    main: &str,
    scenarios: &Path,
    probe: bool,
) -> Option<String> {
    if probe {
        return mission.red.as_ref().map(|red| red.scenario.clone());
    }
    if let Some(red) = &mission.red {
        return Some(red.scenario.clone());
    }
    let reds_value = match store.source_reds_for_source(source) {
        Ok(value) => value,
        Err(error) => {
            eprintln!(
                "integrate: mission {}: read source reds for {source} base check: {error}",
                mission.id
            );
            return None;
        }
    };
    let mut episodes: Vec<SourceRedEpisode> = match serde_json::from_value(reds_value) {
        Ok(episodes) => episodes,
        Err(error) => {
            eprintln!(
                "integrate: mission {}: parse source reds for {source} base check: {error}",
                mission.id
            );
            return None;
        }
    };
    episodes.retain(|ep| {
        ep.main != main
            && gate::is_check_name(&ep.scenario)
            && scenarios.join(&ep.scenario).is_file()
    });
    episodes.sort_by(|a, b| {
        (
            std::cmp::Reverse(a.red_ms),
            std::cmp::Reverse(a.since_ms),
            a.scenario.as_str(),
        )
            .cmp(&(
                std::cmp::Reverse(b.red_ms),
                std::cmp::Reverse(b.since_ms),
                b.scenario.as_str(),
            ))
    });
    episodes.into_iter().next().map(|ep| ep.scenario)
}

/// One of its tasks the integrator may act on.
#[derive(Debug, Clone)]
pub(crate) struct Task {
    pub(crate) id: i64,
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    pub(crate) state: TaskState,
    pub(crate) base: Option<String>,
    pub(crate) candidate: Option<String>,
    pub(crate) scenario: Option<String>,
    pub(crate) delivered_at_ms: Option<i64>,
    /// The backlog objective it pursues, for an objective mission's task.
    pub(crate) objective: Option<u32>,
    /// The revision of its report (`mission_tasks.revisions`): every
    /// verdict names the one it judged, and the store refuses it once the
    /// task has moved on to another.
    pub(crate) revisions: i32,
    /// Its brief (`mission_tasks.brief`): an objective task's first line is
    /// `Objective <id>: <title>`.
    pub(crate) brief: String,
    /// The report the gate's verdict is for (`mission_tasks.report`), as the
    /// record holds it: the landing's message summarises it.
    pub(crate) report: Option<String>,
    /// When it last changed state (reported, accepted, or a verdict that
    /// left it ready): how long it has waited for a gate.
    pub(crate) updated_at_ms: i64,
    /// The owner's hold its landing last waited behind (its latest
    /// `task.held`), if any.
    pub(crate) held_by: Option<i64>,
    /// The overrun task whose work this one continues (its `task.assigned`
    /// names it), if any: a second overrun of such a task goes to the
    /// supervisor and holds its objective.
    pub(crate) continues: Option<i64>,
    /// The load-sensitive bound (sync/design-load-sensitive-bound.md): the
    /// pushed commit whose gate last found a regression load-sensitive, and
    /// every scenario found so across those judgings.
    pub(crate) gate_load_sensitive_pushed: Option<String>,
    pub(crate) gate_load_sensitive_scenarios: Option<Vec<String>>,
    /// The pushed commit the bound parked: not judged again until a new
    /// commit is pushed or a person releases it.
    pub(crate) gate_parked_pushed: Option<String>,
    /// It has a contract, and its report is not a handoff sealed under the
    /// latest one (`GATED`'s `unsealed`): no gate judges it, whatever its
    /// state, so a candidate is judged only under the contract it passed.
    pub(crate) unsealed: bool,
}

#[derive(Deserialize)]
struct RawTask {
    id: i64,
    agent_id: String,
    session_id: String,
    state: TaskState,
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    candidate: Option<String>,
    #[serde(default)]
    scenario: Option<String>,
    #[serde(default)]
    delivered_at_ms: Option<i64>,
    #[serde(default)]
    objective: Option<u32>,
    #[serde(default)]
    revisions: i32,
    #[serde(default)]
    brief: String,
    #[serde(default)]
    report: Option<String>,
    #[serde(default)]
    updated_at_ms: i64,
    #[serde(default)]
    held_by: Option<i64>,
    #[serde(default)]
    continues: Option<i64>,
    #[serde(default)]
    gate_load_sensitive_pushed: Option<String>,
    #[serde(default)]
    gate_load_sensitive_scenarios: Option<Vec<String>>,
    #[serde(default)]
    gate_parked_pushed: Option<String>,
    #[serde(default)]
    unsealed: bool,
}

impl From<RawTask> for Task {
    fn from(raw: RawTask) -> Self {
        Self {
            id: raw.id,
            agent_id: raw.agent_id,
            session_id: raw.session_id,
            state: raw.state,
            base: raw.base,
            candidate: raw.candidate,
            scenario: raw.scenario,
            delivered_at_ms: raw.delivered_at_ms,
            objective: raw.objective,
            revisions: raw.revisions,
            brief: raw.brief,
            report: raw.report,
            updated_at_ms: raw.updated_at_ms,
            held_by: raw.held_by,
            continues: raw.continues,
            gate_load_sensitive_pushed: raw.gate_load_sensitive_pushed,
            gate_load_sensitive_scenarios: raw.gate_load_sensitive_scenarios,
            gate_parked_pushed: raw.gate_parked_pushed,
            unsealed: raw.unsealed,
        }
    }
}

impl<'de> Deserialize<'de> for Task {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let task = Self::from(RawTask::deserialize(deserializer)?);
        task.load_sensitive_state().map_err(D::Error::custom)?;
        Ok(task)
    }
}

impl Task {
    fn load_sensitive_state(&self) -> Result<LoadSensitiveState<'_>, String> {
        LoadSensitiveState::try_from_fields(
            self.gate_load_sensitive_pushed.as_deref(),
            self.gate_load_sensitive_scenarios.as_deref(),
            self.gate_parked_pushed.as_deref(),
        )
    }
}

impl Mission {
    fn accept_policy(&self) -> Result<AcceptPolicy, String> {
        AcceptPolicy::parse(&self.accept)
    }

    fn room_run(&self) -> Result<RoomRun, String> {
        RoomRun::try_from_fields(
            self.gate_room_task,
            self.gate_room_since_ms,
            self.gate_room_last_ms,
            self.gate_room_waits,
            self.gate_room_escalated,
        )
    }

    fn host_fault_run(&self) -> Result<HostFaultRun, String> {
        HostFaultRun::try_from_fields(
            self.gate_host_faults,
            self.gate_host_task,
            self.gate_host_due_ms,
            self.gate_base_disagrees,
        )
    }

    fn rejection_run(&self) -> Result<RejectionRun, String> {
        RejectionRun::try_from_fields(self.gate_rejections, self.gate_rejection_objective)
    }

    fn scenario_floor_state(&self) -> Result<ScenarioFloor<'_>, String> {
        ScenarioFloor::try_from_fields(self.scenario_floor, self.scenario_names.as_deref())
    }

    fn validate_wire(&self) -> Result<(), String> {
        self.accept_policy()?;
        self.room_run()?;
        self.rejection_run()?;
        self.scenario_floor_state()?;
        if self.gate_base_disagrees > self.gate_host_faults {
            return Err(format!(
                "invalid host fault run: gate_base_disagrees ({}) > gate_host_faults ({})",
                self.gate_base_disagrees, self.gate_host_faults
            ));
        }
        if self.gate_host_due_ms.is_some() && self.gate_host_task.is_none() {
            return Err(
                "inconsistent host fault run: gate_host_due_ms set without gate_host_task"
                    .to_string(),
            );
        }
        if self.source.is_none() && (self.hold.is_some() || self.red.is_some()) {
            return Err(
                "inconsistent source state: hold/red present without mission source".to_string(),
            );
        }
        Ok(())
    }

    /// Strict validation enforced at the real Postgres `gated_missions` read boundary.
    fn validate_store_row(&self) -> Result<(), String> {
        self.validate_wire()?;
        if self.now_ms.is_none() {
            return Err("missing now_ms from gated_missions query".to_string());
        }
        self.host_fault_run()?;
        for task in &self.tasks {
            task.load_sensitive_state()
                .map_err(|error| format!("task {}: {error}", task.id))?;
        }
        Ok(())
    }

    fn can_judge(&self, task: &Task) -> bool {
        !task.unsealed
            && (task.state == TaskState::Accepted
                || (self.accept_policy().ok() == Some(AcceptPolicy::Gate)
                    && task.state == TaskState::Reported))
    }

    /// Every task the gate may judge, in mission order (the gated-missions
    /// SQL orders tasks by id, so the oldest ready task comes first): one the
    /// supervisor accepted, or, when the gate alone accepts, also one just
    /// reported; never one whose report is not sealed under its latest
    /// contract ([`Task::unsealed`]), and never one the load-sensitive bound
    /// parked. The caller scans the whole iterator because a task that is
    /// ready by state can still be in a per-task backoff or red-probe hold;
    /// skipping only that task must not starve a newer ready task with a
    /// fresh candidate SHA (Codex High CR R2 P1).
    fn ready_tasks(&self) -> impl Iterator<Item = &Task> {
        self.tasks.iter().filter(|task| {
            // A task the load-sensitive bound parked is not judged; the
            // mission's next one is ([`Integrator::parked`] says it once).
            !matches!(
                task.load_sensitive_state(),
                Ok(LoadSensitiveState::Parked { .. })
            ) && self.can_judge(task)
        })
    }

    /// Ready tasks in the order a pass considers them: longest wait first.
    ///
    /// `mission_missions` keeps a single `gate_host_task` / `gate_host_due_ms`,
    /// so the latest `host_fault` (or `no_room`) erases the previous task's
    /// backoff. Walking ready tasks by ascending id then lets two low ids
    /// overwrite each other forever and starve every higher id. Every
    /// `task.gated` stamps `mission_tasks.updated_at_ms`, including those
    /// verdicts, so the task that has waited longest — the same
    /// `(updated_at_ms, id)` tie-break [`Integrator::start_ready`] uses across
    /// missions — is considered first. A task still inside its own backoff is
    /// skipped; the next longest-waiting ready task is not.
    fn ready_in_fairness_order(&self) -> Vec<&Task> {
        let mut ready: Vec<&Task> = self.ready_tasks().collect();
        ready.sort_by_key(|task| (task.updated_at_ms, task.id));
        ready
    }

    /// The oldest task the gate judges next. Production selection scans
    /// [`Self::ready_in_fairness_order`] so a held older task can be skipped
    /// and a starved newer one is not left behind a ping-pong of host faults;
    /// this one-element view stays the id order of [`Self::ready_tasks`] for
    /// the ordering unit tests.
    #[cfg(test)]
    fn ready(&self) -> Option<&Task> {
        self.ready_tasks().next()
    }

    /// Its tasks the load-sensitive bound parked that would be judged
    /// otherwise.
    fn parked(&self) -> impl Iterator<Item = &Task> {
        self.tasks.iter().filter(|task| {
            matches!(
                task.load_sensitive_state(),
                Ok(LoadSensitiveState::Parked { .. })
            ) && self.can_judge(task)
        })
    }

    /// A task whose gate passed and whose landing is not recorded yet.
    fn landing(&self) -> Option<&Task> {
        self.tasks
            .iter()
            .find(|task| task.state == TaskState::Landing)
    }

    /// A landing in flight: a task in `landing` whose push may have moved
    /// main before its record. Not one whose `task.held` names the active
    /// hold on its source: its `land()` pushed nothing, so main says nothing
    /// about it.
    fn in_flight(&self) -> Option<&Task> {
        self.tasks.iter().find(|task| {
            task.state == TaskState::Landing
                && !(task.held_by.is_some() && task.held_by == self.hold)
        })
    }
}

/// Parse and validate rows returned by `PostgresStore::gated_missions`.
fn parse_gated_missions(value: Value) -> Result<Vec<Mission>, String> {
    let missions: Vec<Mission> =
        serde_json::from_value(value).map_err(|error| format!("gated missions: {error}"))?;
    for mission in &missions {
        mission
            .validate_store_row()
            .map_err(|error| format!("gated missions: mission {}: {error}", mission.id))?;
    }
    Ok(missions)
}

/// Whether a rejection is only a measured non-improvement: the task's own
/// scenario printed its metric and failed, naming no failing test (gate.sh's
/// reason for it, as `gate::decide` leaves it). Of a recurring objective,
/// it is recorded `metric_only` and counts toward no yield or halt.
fn metric_only(verdict: &gate::Verdict) -> bool {
    verdict.metric.is_some() && verdict.reason.trim() == "scenario fails on the candidate"
}

/// The halt rule that fires before anything is judged, if one does.
///
/// Rejections never halt a mission: a task's rejection is its own, and a
/// mission without objectives to yield keeps retrying its task rather than
/// freezing every worker it runs. Only repeated gate aborts (the runner
/// crashing, not the work failing) and the scenario floor halt.
pub(crate) fn halt_reason(mission: &Mission, scenarios: u32) -> Option<String> {
    if mission.gate_aborts >= HALT_AFTER {
        return Some(format!("{} gate aborts in a row", mission.gate_aborts));
    }
    floor_reason(mission, scenarios)
}

/// The scenario floor's halt rule: a candidate that deletes the scenario
/// that judges it passes by removing the work, so the count may not fall.
fn floor_reason(mission: &Mission, scenarios: u32) -> Option<String> {
    let Ok(ScenarioFloor::Set { count, .. }) = mission.scenario_floor_state() else {
        return None;
    };
    (scenarios < count.get())
        .then(|| format!("the scenarios fell from {} to {scenarios}", count.get()))
}

/// The scenarios a halt on the floor names as gone: the file names the
/// gating that set the floor saw (`scenario_names`) that `now` (the gate
/// directory's at the halt) no longer holds, sorted. None when that gating
/// named none (a record from before names were recorded).
pub(crate) fn floor_gone(mission: &Mission, now: &[String]) -> Option<Vec<String>> {
    let Ok(ScenarioFloor::Set {
        names: Some(then), ..
    }) = mission.scenario_floor_state()
    else {
        return None;
    };
    let mut gone: Vec<String> = then
        .iter()
        .filter(|name| !now.contains(name))
        .cloned()
        .collect();
    gone.sort();
    gone.dedup();
    Some(gone)
}

/// The wait after the `waits`-th `no_room` in a row: [`ROOM_BACKOFF`],
/// doubled each time, at most [`ROOM_BACKOFF_MAX`]. None before the first.
pub(crate) fn room_backoff(waits: u32) -> Duration {
    if waits == 0 {
        return Duration::ZERO;
    }
    ROOM_BACKOFF
        .saturating_mul(2u32.saturating_pow(waits - 1))
        .min(ROOM_BACKOFF_MAX)
}

/// How long `task`'s gate still waits for room at `now_ms` (the database's
/// clock, [`Mission::now_ms`]: the record's time is the store's), read from the
/// store's record of its latest `no_room` (never from memory). None when the
/// gate may run: also when the mission's run is another task's, which never
/// lends its backoff.
pub(crate) fn room_wait(mission: &Mission, task: i64, now_ms: i64) -> Option<Duration> {
    let Ok(RoomRun::Active {
        task: run_task,
        last_ms,
        waits,
        ..
    }) = mission.room_run()
    else {
        return None;
    };
    if run_task != task {
        return None;
    }
    let backoff = i64::try_from(room_backoff(waits.get()).as_millis()).ok()?;
    let left = last_ms.saturating_add(backoff).saturating_sub(now_ms);
    (left > 0).then(|| Duration::from_millis(left.unsigned_abs()))
}

/// The wait after the `faults`-th host fault in a row: `base`
/// (`SPAWN_GATE_HOST_FAULT_BACKOFF_SECS`, [`HOST_FAULT_BACKOFF`] by
/// default), doubled with each, at most [`HOST_FAULT_BACKOFF_MAX`]. Zero
/// before the first.
pub(crate) fn host_fault_backoff(base: Duration, faults: u32) -> Duration {
    if faults == 0 {
        return Duration::ZERO;
    }
    base.saturating_mul(2u32.saturating_pow(faults - 1))
        .min(HOST_FAULT_BACKOFF_MAX)
}

/// [`host_fault_backoff`]'s base from the setting's text: a whole number of
/// seconds from 1 up; anything else is [`HOST_FAULT_BACKOFF`].
pub(crate) fn host_fault_base(text: Option<&str>) -> Duration {
    text.and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map_or(HOST_FAULT_BACKOFF, Duration::from_secs)
}

/// How long `task`'s gate still waits after a host fault at `now_ms` (the
/// database's clock, [`Mission::now_ms`]), read from the store's record of
/// the latest one (its `due_ms`, folded into the mission), never from
/// memory. None when the gate may run: no run of host
/// faults, or the latest was about another task.
pub(crate) fn host_wait(mission: &Mission, task: i64, now_ms: i64) -> Option<Duration> {
    let Ok(HostFaultRun::Active {
        task: run_task,
        due_ms: Some(due_ms),
        ..
    }) = mission.host_fault_run()
    else {
        return None;
    };
    if run_task != task {
        return None;
    }
    let left = due_ms.saturating_sub(now_ms);
    (left > 0).then(|| Duration::from_millis(left.unsigned_abs()))
}

/// Default controlled backoff sequence after successive infrastructure
/// `aborted` gate verdicts (exit 3 / setup refusal, and the abort row of a
/// CannotJudge): 15 s -> 60 s -> 180 s. The first three hits then span at
/// least 75 s of waiting instead of landing inside 63 s and immediately
/// welding the whole mission `halted` (production task #4, 01:03:23 ->
/// 01:03:54 -> 01:04:26).
const ABORT_BACKOFF_DEFAULT_SECS: [u64; 3] = [15, 60, 180];

/// Parse `SPAWN_GATE_ABORT_BACKOFF_SECS`: a comma-separated sequence of whole
/// seconds (0 allowed, so fast tests can use `0,0,0` or `1,2,3`); a single
/// value applies to every streak. Any malformed entry or empty list falls
/// back to [`ABORT_BACKOFF_DEFAULT_SECS`].
pub(crate) fn abort_backoff_sequence(text: Option<&str>) -> Vec<u64> {
    let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) else {
        return ABORT_BACKOFF_DEFAULT_SECS.to_vec();
    };
    match text
        .split(',')
        .map(|part| part.trim().parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()
    {
        Some(seq) if !seq.is_empty() => seq,
        _ => ABORT_BACKOFF_DEFAULT_SECS.to_vec(),
    }
}

/// The backoff in milliseconds for the `streak`-th abort in a row (1-based);
/// streaks past the sequence use its last (longest) value as the cap.
pub(crate) fn abort_backoff_ms(streak: u32, text: Option<&str>) -> i64 {
    let seq = abort_backoff_sequence(text);
    let secs = seq
        .get(streak.saturating_sub(1) as usize)
        .copied()
        .unwrap_or_else(|| *seq.last().unwrap_or(&ABORT_BACKOFF_DEFAULT_SECS[2]));
    i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000)
}

/// How long a task's gate still waits after the latest infrastructure abort
/// at `now_ms` (the database's clock, [`Mission::now_ms`]): the folded
/// `gate_abort_due_ms` (the record's own time plus its backoff). None when
/// the wait has elapsed or no abort run is active. The abort streak is
/// mission-wide (one gate per mission at a time), so unlike [`host_wait`]
/// there is no task match to check.
pub(crate) fn abort_wait(mission: &Mission, now_ms: i64) -> Option<Duration> {
    let due_ms = mission.gate_abort_due_ms?;
    let left = due_ms.saturating_sub(now_ms);
    (left > 0).then(|| Duration::from_millis(left.unsigned_abs()))
}

/// The file of the scenarios' root-fix owners, under the integrator's
/// root: one `<scenario> <owner>` a line (`#` begins a comment). Outside the
/// scenarios directory, so it moves no base-cache key.
pub(crate) const SCENARIO_OWNERS: &str = "scenario-owners";

/// Each of `scenarios` with its root-fix owner from [`SCENARIO_OWNERS`]
/// under `root`; None when the file names none (or there is no file).
pub(crate) fn scenario_owners(root: &Path, scenarios: &[String]) -> Vec<(String, Option<String>)> {
    let text = std::fs::read_to_string(root.join(SCENARIO_OWNERS)).unwrap_or_default();
    let named: Vec<(&str, &str)> = text
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter_map(|line| {
            let (scenario, owner) = line.split_once(char::is_whitespace)?;
            Some((scenario, owner.trim()))
        })
        .filter(|(_, owner)| !owner.is_empty())
        .collect();
    scenarios
        .iter()
        .map(|scenario| {
            let owner = named
                .iter()
                .find(|(name, _)| name == scenario)
                .map(|(_, owner)| (*owner).to_string());
            (scenario.clone(), owner)
        })
        .collect()
}

/// A wait as the integrator says it: whole minutes, else seconds.
fn spoken(wait: Duration) -> String {
    let seconds = wait.as_secs();
    if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

/// Whether a pushed branch may be judged, against the agent's latest
/// checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Freshness {
    /// The pushed head is the checkpoint, a descendant of it, or there is
    /// no checkpoint to compare with: judge this commit.
    Fresh(String),
    /// The push lags the checkpoint: wait for the pusher.
    Stale(String),
    /// Neither a checkpoint nor a pushed branch: nothing to land.
    Nothing,
}

/// The stale rule. `contains(ancestor, commit)` says whether `ancestor` is
/// reachable from `commit` in the integrator's mirror; a commit the mirror
/// lacks is contained by nothing.
pub(crate) fn freshness(
    checkpoint: Option<&str>,
    pushed: Option<&str>,
    contains: impl Fn(&str, &str) -> bool,
) -> Freshness {
    match (checkpoint, pushed) {
        (None, None) => Freshness::Nothing,
        (None, Some(pushed)) => Freshness::Fresh(pushed.to_string()),
        (Some(checkpoint), None) => Freshness::Stale(format!(
            "the source has no spawn/<agent> yet, and the latest checkpoint is {checkpoint}"
        )),
        (Some(checkpoint), Some(pushed)) => {
            if pushed == checkpoint || contains(checkpoint, pushed) {
                Freshness::Fresh(pushed.to_string())
            } else if contains(pushed, checkpoint) {
                Freshness::Stale(format!(
                    "the pushed branch ({pushed}) is behind the latest checkpoint ({checkpoint})"
                ))
            } else {
                Freshness::Stale(format!(
                    "the pushed branch ({pushed}) does not contain the latest checkpoint \
                     ({checkpoint})"
                ))
            }
        }
    }
}

/// The stale rule for a reported task: the pushed head must be the
/// report's commit (`reported`, the agent's checkpoint the report's turn
/// ended with) or a descendant of it, and pass [`freshness`] against the
/// agent's latest checkpoint as well. A report that names a commit is never
/// judged for lack of a checkpoint: with no pushed branch, or one that lacks
/// the commit, it is stale. A report that names none (a record from before
/// reports named their checkpoint) is judged by [`freshness`] alone.
pub(crate) fn report_freshness(
    reported: Option<&str>,
    checkpoint: Option<&str>,
    pushed: Option<&str>,
    contains: impl Fn(&str, &str) -> bool,
) -> Freshness {
    if let Some(reported) = reported {
        match pushed {
            None => {
                return Freshness::Stale(format!(
                    "the source has no spawn/<agent> yet, and the report's checkpoint is \
                     {reported}"
                ));
            }
            Some(pushed) if pushed != reported && !contains(reported, pushed) => {
                return Freshness::Stale(if contains(pushed, reported) {
                    format!(
                        "the pushed branch ({pushed}) is behind the report's checkpoint \
                         ({reported})"
                    )
                } else {
                    format!(
                        "the pushed branch ({pushed}) does not contain the report's checkpoint \
                         ({reported})"
                    )
                });
            }
            Some(_) => {}
        }
    }
    freshness(checkpoint, pushed, contains)
}

/// A stale verdict whose report's checkpoint, or else whose latest
/// checkpoint, is no commit of the mirror (`known`), says so (objective
/// 177): after a history rewrite it is neither in the commit map nor in the
/// source. The verdict is still stale; any other verdict is as it was.
pub(crate) fn name_unknown(
    verdict: Freshness,
    reported: Option<&str>,
    checkpoint: Option<&str>,
    known: impl Fn(&str) -> bool,
) -> Freshness {
    if !matches!(verdict, Freshness::Stale(_)) {
        return verdict;
    }
    let unknown = [("report's", reported), ("latest", checkpoint)]
        .into_iter()
        .find_map(|(which, commit)| commit.filter(|commit| !known(commit)).map(|c| (which, c)));
    match unknown {
        Some((which, commit)) => Freshness::Stale(format!(
            "the {which} checkpoint {commit} is an unknown commit (in neither the commit map nor \
             the source)"
        )),
        None => verdict,
    }
}

/// A stale verdict whose report's checkpoint, or else whose latest
/// checkpoint, the rewrite guard refuses (`why_old`, objective 194) says
/// so: it is built on the history before the rewrite, and never lands. An
/// unknown commit is [`name_unknown`]'s to say; any other verdict is as it
/// was.
fn name_old(
    verdict: Freshness,
    reported: Option<&str>,
    checkpoint: Option<&str>,
    why_old: impl Fn(&str) -> Option<String>,
) -> Freshness {
    if !matches!(verdict, Freshness::Stale(_)) {
        return verdict;
    }
    let old = [("report's", reported), ("latest", checkpoint)]
        .into_iter()
        .find_map(|(which, commit)| {
            commit
                .and_then(&why_old)
                .filter(|reason| !reason.contains("is an unknown commit"))
                .map(|reason| (which, reason))
        });
    match old {
        Some((which, reason)) => Freshness::Stale(format!(
            "the {which} checkpoint is from before the rewrite: {reason}"
        )),
        None => verdict,
    }
}

/// Whether this integrator has not yet recorded the stale verdict (task,
/// revision, reason) of a checkpoint from before a rewrite ([`name_old`]):
/// each is recorded once in its life (objective 194); a restart records it
/// once more.
fn first_stale(task: i64, revision: i32, reason: &str) -> bool {
    static SAID: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<(i64, i32, String)>>,
    > = std::sync::OnceLock::new();
    SAID.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((task, revision, reason.to_string()))
}

/// Run the exact freshness chain the judge's unpinned candidate resolution
/// uses against an already-fetched pushed head: the task report's commit
/// must equal or be descended from the pushed head, the pushed head must
/// pass [`freshness`] against the agent's latest checkpoint, and a stale
/// verdict is then named by [`name_unknown`] (objective 177) and
/// [`name_old`] (objective 194).
///
/// Shared by [`Judge::pushed_candidate`] (which owns the `PUSH_WAIT` retry
/// and the lost-checkpoint re-push loop) and
/// [`Integrator::red_probe_decision`] (which must validate the red-probe
/// pin BEFORE the `source.main_probe` record spends the SHA in
/// `probed_candidates`): a pin that skips this chain could spend and land
/// older branch head A under a report naming newer commit B (Codex High CR
/// R3 P1).
fn validate_pushed_freshness(
    store: &PostgresStore,
    mirror: &Path,
    task: &Task,
    pushed: Option<&str>,
) -> Result<Freshness, String> {
    let agent = task.agent_id.as_str();
    let checkpoint = store
        .latest_checkpoint(agent)
        .map_err(|error| error.to_string())?;
    let reported = store
        .reported_commit(task.id)
        .map_err(|error| error.to_string())?;
    let mirror_path = mirror.to_string_lossy().to_string();
    let contains = |ancestor: &str, commit: &str| {
        git(&[
            "--git-dir",
            &mirror_path,
            "merge-base",
            "--is-ancestor",
            ancestor,
            commit,
        ])
        .is_ok()
    };
    let verdict = report_freshness(reported.as_deref(), checkpoint.as_deref(), pushed, contains);
    // A checkpoint the mirror lacks is named so (objective 177).
    let named = name_unknown(
        verdict.clone(),
        reported.as_deref(),
        checkpoint.as_deref(),
        |commit| {
            git(&[
                "--git-dir",
                &mirror_path,
                "cat-file",
                "-e",
                &format!("{commit}^{{commit}}"),
            ])
            .is_ok()
        },
    );
    if named != verdict {
        return Ok(named);
    }
    // One built on the history before a rewrite too (objective 194).
    Ok(name_old(
        verdict,
        reported.as_deref(),
        checkpoint.as_deref(),
        |commit| {
            crate::rewrite_guard::why_old(store, &mirror_path, commit).unwrap_or_else(|error| {
                eprintln!("integrate: task {}: {error}", task.id);
                None
            })
        },
    ))
}

/// Record a stale pushed branch exactly as the judge's unpinned path does:
/// a pre-rewrite reason is said once per task/revision/reason in this
/// integrator's life ([`first_stale`]); every other stale verdict writes a
/// `task.gated` `verdict:"stale"` control record and a line to stdout.
/// Returns `Ok(())` when the skip is accounted for (recorded or suppressed
/// by the once-guard); the caller runs no gate and spends no probe.
fn record_stale_push(
    store: &PostgresStore,
    main: &str,
    task: &Task,
    reason: &str,
) -> Result<(), String> {
    // Said once in this integrator's life (objective 194).
    if reason.contains("checkpoint is from before the rewrite: ")
        && !first_stale(task.id, task.revisions, reason)
    {
        return Ok(());
    }
    // Not a verdict on the work: the pusher has not caught up.
    record(
        store,
        &json!({"type": "task.gated", "id": task.id, "verdict": "stale",
                "revision": task.revisions, "reason": reason,
                "inputs": inputs::known(Some(main), None), "env": null}),
    )?;
    println!("integrate: task {} stale: {reason}", task.id);
    Ok(())
}

/// Decide the red-probe candidate after one [`recover_stale_candidate`] round
/// for a head the first freshness check judged [`Freshness::Stale`] with
/// `initial_reason` (issue #466). A recovered [`Freshness::Fresh`] commit is
/// the probe identity (`Ok(sha)`). Every other outcome skips the task
/// (`Err(())`) after accounting for the skip exactly once:
///
/// - [`Freshness::Stale`] from the re-check records the recovery's own
///   reason (the unrecovered stale head);
/// - [`Freshness::Nothing`] (no candidate after recovery) records the INITIAL
///   stale reason — the caller must NOT fall back to the originally fetched
///   behind-head SHA, which would probe the stale push;
/// - a recovery `Err` is logged and the INITIAL reason is recorded, so a
///   recovery failure never skips silently or probes the stale head.
///
/// A failure to write the stale record is logged (as the caller's other
/// record errors are) and still yields `Err(())`: the task is skipped this
/// pass regardless.
fn stale_recovery_decision(
    store: &PostgresStore,
    main: &str,
    task: &Task,
    mission_id: i64,
    initial_reason: &str,
    recovery: Result<Freshness, String>,
) -> Result<String, ()> {
    let record_or_log = |reason: &str| {
        if let Err(error) = record_stale_push(store, main, task, reason) {
            eprintln!(
                "integrate: mission {mission_id}: record task {} stale push: {error}",
                task.id
            );
        }
    };
    match recovery {
        Ok(Freshness::Fresh(validated)) => Ok(validated),
        Ok(Freshness::Stale(reason)) => {
            record_or_log(&reason);
            Err(())
        }
        Ok(Freshness::Nothing) => {
            record_or_log(initial_reason);
            Err(())
        }
        Err(error) => {
            eprintln!(
                "integrate: mission {mission_id}: recover task {} stale push: {error}",
                task.id
            );
            record_or_log(initial_reason);
            Err(())
        }
    }
}

/// The re-push of `task`'s agent's lost checkpoint `checkpoint` from this
/// host's mirror ([`sources::push_recorded`]), unless it is from before a
/// history rewrite ([`crate::rewrite_guard::why_old`], objective 177): then
/// nothing is pushed, and the refusal is recorded once (`push-again`).
fn push_again(store: &PostgresStore, mirror: &Path, source: &str, task: &Task, checkpoint: &str) {
    match crate::rewrite_guard::why_old(store, &mirror.to_string_lossy(), checkpoint) {
        Ok(None) => {}
        Ok(Some(reason)) => {
            println!(
                "integrate: task {}: {checkpoint} is not pushed again: {reason}",
                task.id
            );
            if let Err(error) =
                crate::rewrite_guard::refused(store, "push-again", task.id, checkpoint, &reason)
            {
                eprintln!("integrate: task {}: {error}", task.id);
            }
            return;
        }
        Err(error) => {
            eprintln!(
                "integrate: task {}: {checkpoint} is not pushed again: {error}",
                task.id
            );
            return;
        }
    }
    if let Some(again) = sources::push_recorded(mirror, source, &task.agent_id, checkpoint) {
        println!(
            "integrate: task {}: {checkpoint} pushed again: {again:?}",
            task.id
        );
    }
}

/// One issue-#8 lost-push recovery round for a stale candidate: re-push the
/// agent's latest recorded checkpoint from this host's mirror through the
/// guarded [`push_again`] (the rewrite refusal and
/// [`sources::push_recorded`]'s head-equality guard run inside it), then
/// re-fetch the agent's `spawn/<agent>` branch into the mirror and run the
/// shared [`validate_pushed_freshness`] chain again.
///
/// The selection-time red-probe decision runs this once before recording a
/// stale skip (Codex High CR R4 P1): when the pusher died after recording
/// checkpoint B while `spawn/<agent>` still points at older ancestor A, the
/// guarded re-push republishes B synchronously and the probe can spend B in
/// the same pass instead of recording `stale` forever and stranding the
/// repair while main stays red. [`Judge::pushed_candidate`]'s wait loop runs
/// the same round for its one recovery attempt, so the selection and judge
/// paths share one recovery truth and cannot drift.
fn recover_stale_candidate(
    store: &PostgresStore,
    mirror: &Path,
    source: &str,
    task: &Task,
) -> Result<Freshness, String> {
    let agent = task.agent_id.as_str();
    let checkpoint = store
        .latest_checkpoint(agent)
        .map_err(|error| error.to_string())?;
    if let Some(checkpoint) = checkpoint.as_deref() {
        push_again(store, mirror, source, task, checkpoint);
    }
    let pushed = sources::fetch_pushed_into(mirror, source, agent, &integrator_ref(agent))
        .map_err(|error| error.to_string())?;
    validate_pushed_freshness(store, mirror, task, pushed.as_deref())
}

/// The mirror's own copy of an agent's pushed branch: never
/// `refs/heads/<agent>`, which on the Bridge's host is the Bridge's.
fn integrator_ref(agent: &str) -> String {
    format!("refs/spawn-integrate/{agent}")
}

/// The base a remote agent job of a task starts from (AR-5C §3.4,
/// [`crate::agent_jobs`]), published for the gateway: the repository's
/// name, the commit, and its baseline bundle's artifact.
pub(crate) struct AgentBase {
    pub(crate) repo: String,
    pub(crate) base: String,
    pub(crate) baseline: spawn_core::node_proto::grant::ArtifactUrl,
    /// How the source's moved `main` was folded into this revision base
    /// (always [`crate::remote_main_sync::MainSync::UpToDate`] for a new
    /// task); rendered into the dispatch prompt.
    pub(crate) main_sync: crate::remote_main_sync::MainSync,
}

/// The repository's name a node's mirror has for the source mirror at
/// `mirror` (an agent's workspace `repo`, a checkpoint's project).
pub(crate) fn mirror_repo(mirror: &Path) -> String {
    remote::repo_slug(mirror)
}

/// A fresh id for an agent job on `base` (`agent-<12 hex>-<8 random>`).
pub(crate) fn agent_job_id(base: &str) -> String {
    remote::job_id("agent", base)
}

/// The base of `agent`'s remote job on `source`, under the integrator's
/// `root`, fetched into the source's mirror: for a task sent back
/// (`revise`) the head of its `spawn/<agent>`, which it must have; for a
/// new task the source's main, unless `spawn/<agent>` (a reused resident's
/// branch) shares history with main and holds work main does not (ahead of
/// it, or apart from it after main moved on): then that head, so the
/// returned work fast-forwards the branch. Its baseline bundle is published
/// where the gateway reads it (`SPAWN_NODE_ARTIFACTS`, or the admin bridge,
/// from `lookup`). A node that holds the base warm is not sent the bundle
/// (the gateway's `build_grant`). Whenever `returned` shares a common
/// ancestor with `main`, the base must hold it: a `spawn/<agent>` removed
/// (main taken instead) or made again without it is refused before anything
/// is published, since the job would start behind that work; an orphan or
/// pre-clean-slate `returned` commit with no common ancestor is ignored.
pub(crate) fn publish_agent_base(
    root: &Path,
    source: &str,
    agent: &str,
    revise: bool,
    returned: Option<&str>,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<AgentBase, String> {
    let spool = remote::spool_from(lookup)?;
    // Every source-facing read in the dispatch path is bounded: a hung
    // source must fail the dispatch quickly (and let the redispatch backoff
    // retry) instead of freezing `Integrator::pass`. The mirror ensure is
    // bounded too (#483): a missing or cold mirror must not block the pass
    // on an unbounded clone.
    let probe_timeout = crate::push::REMOTE_RETURN_PROBE_TIMEOUT;
    let mirror = sources::ensure_mirror_within(root, Some(source), probe_timeout)
        .map_err(|error| error.to_string())?;
    sources::refresh_bounded(&mirror, source, probe_timeout).map_err(String::from)?;
    let path = mirror.to_string_lossy().to_string();
    let tip = sources::fetch_pushed_into_bounded(
        &mirror,
        source,
        agent,
        &integrator_ref(agent),
        probe_timeout,
    )
    .map_err(|error| error.to_string())?;
    // The base is read, merged and checked under one hold of the mirror
    // while it is a mirror of its own ([`sources::hold_safe_mirror`]),
    // taken once the fetches above (which hold it themselves) are done: no
    // publication swaps it between the reads, and the revision merge's
    // fetch/publish of the dedicated base ref happens under the same hold.
    let hold = sources::hold_safe_mirror(&mirror).map_err(|error| error.to_string())?;
    let main = git(&["--git-dir", &path, "rev-parse", "refs/heads/main"])?
        .trim()
        .to_string();
    let (base, main_sync) = if revise {
        // A revision starts from the agent's recorded branch tip, which
        // must exist; fold the source's moved `main` into that base so the
        // node's session starts on current main (clean merge, or a
        // controller-committed marked merge the prompt tells the agent to
        // resolve).
        let tip = tip.ok_or_else(|| format!("{source} has no spawn/{agent} to revise"))?;
        crate::remote_main_sync::prepare_revision_base(root, &mirror, source, agent, &tip, &main)?
    } else {
        // A new task keeps the historical selection: the agent's branch
        // head when it shares history with main and holds work main does
        // not (ahead of it, or apart after main moved on), else current
        // main. A first delivery has no sync block.
        let base = match crate::agent_jobs::classify_branch_tip(&path, tip.as_deref(), &main)? {
            crate::agent_jobs::BranchRelation::ContainsTarget { tip }
            | crate::agent_jobs::BranchRelation::SameHistoryDiverged { tip } => tip,
            crate::agent_jobs::BranchRelation::Missing {}
            | crate::agent_jobs::BranchRelation::FastForwardable { .. }
            | crate::agent_jobs::BranchRelation::UnrelatedOrphan { .. } => main.clone(),
        };
        (base, crate::remote_main_sync::MainSync::UpToDate)
    };
    gate::validate_revision("base", &base)?;
    if let Some(commit) = returned
        && base != commit
        && crate::agent_jobs::shares_common_ancestor(&path, commit, &main)?
        && !crate::agent_jobs::is_ancestor(&path, commit, &base).unwrap_or(false)
    {
        return Err(format!(
            "the base {base} of {agent}'s job on {source} lacks its work returned from a node \
             ({commit}): spawn/{agent} there was removed or made again without it"
        ));
    }
    drop(hold);
    let staging = root.join(".remote-agent");
    let artifacts = match spool {
        remote::Spool::Shared { artifacts, .. } => remote::Artifacts::new(artifacts),
        remote::Spool::Bridge(bridge) => remote::Artifacts::bridged(staging, bridge),
    };
    let published = artifacts.baseline_bundle(&mirror, &base, &|| false)?;
    Ok(AgentBase {
        repo: remote::repo_slug(&mirror),
        base,
        baseline: published.url(spawn_core::node_proto::grant::ArtifactRole::BaselineBundle),
        main_sync,
    })
}

fn git(arguments: &[&str]) -> Result<String, String> {
    sources::git(arguments).map_err(|error| error.to_string())
}

/// The gateway's stored results of remote agent jobs, where the collection
/// reads and removes them (AR-5C, [`crate::agent_jobs`]): directories
/// shared with the gateway, or its admin bridge, as a gate's remote spool
/// is configured.
pub(crate) struct AgentResults {
    spool: remote::Spool,
    /// Where a result read through the bridge is copied.
    staging: PathBuf,
}

/// Why an agent job's stored result was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AgentResultUnread {
    /// Its files are not the result (one of them, or all, missing): the
    /// node's.
    Unreadable(String),
    /// The bridge was not reached: read again on a later pass.
    Unreached(String),
}

/// One agent job's stored result as a directory here, the copy a bridged
/// read made removed when dropped.
pub(crate) struct AgentResultDir {
    path: PathBuf,
    copied: bool,
}

impl AgentResultDir {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AgentResultDir {
    fn drop(&mut self) {
        if self.copied {
            remote::remove_tree(&self.path);
        }
    }
}

impl AgentResults {
    /// The remote spool `lookup` configures (`SPAWN_NODE_ARTIFACTS` and
    /// `SPAWN_NODE_RESULTS`, or the admin bridge), its bridged copies made
    /// under `root`; `None` when no remote spool is configured.
    pub(crate) fn configured(
        root: &Path,
        lookup: &impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let names = [
            remote::ARTIFACTS_ENV,
            remote::RESULTS_ENV,
            remote::ADMIN_URL_ENV,
            remote::ADMIN_TOKEN_FILE_ENV,
        ];
        if !names
            .iter()
            .any(|name| lookup(name).is_some_and(|value| !value.trim().is_empty()))
        {
            return Ok(None);
        }
        Ok(Some(Self {
            spool: remote::spool_from(lookup)?,
            staging: root.join(".remote-agent").join("results"),
        }))
    }

    /// Completed job `job_id`'s stored result at `lease_epoch` as a
    /// directory here. A result the gateway no longer holds is
    /// [`AgentResultUnread::Unreadable`] ([`remote::Spool::agent_result`]).
    pub(crate) fn read(
        &self,
        job_id: &str,
        lease_epoch: i64,
    ) -> Result<AgentResultDir, AgentResultUnread> {
        let copied = matches!(self.spool, remote::Spool::Bridge(_));
        let staging = self.staging.join(format!("{job_id}.{lease_epoch}"));
        // A copy a crashed pass left is never read as this one.
        remote::remove_tree(&staging);
        let read = self.spool.agent_result(job_id, lease_epoch, &staging);
        if copied && read.is_err() {
            remote::remove_tree(&staging);
        }
        match read {
            Ok(path) => Ok(AgentResultDir { path, copied }),
            Err(remote::Unread::Unreadable(why)) => Err(AgentResultUnread::Unreadable(why)),
            Err(remote::Unread::Unreached(why)) => Err(AgentResultUnread::Unreached(why)),
            Err(remote::Unread::Stopped) => Err(AgentResultUnread::Unreached("stopped".into())),
        }
    }

    /// Whether a result missing from the spool can be believed lost: the
    /// shared spool mounted ([`remote::Spool::live`]); an error naming why
    /// not, when the absence is the spool's and the job waits.
    pub(crate) fn live(&self) -> Result<(), String> {
        self.spool.live()
    }

    /// A settled result removed from the gateway's spool: whether it is
    /// gone (a failure is tried again by the next sweep).
    pub(crate) fn remove(&self, job_id: &str, lease_epoch: i64) -> bool {
        self.spool.remove_agent_result(job_id, lease_epoch)
    }

    /// One page of the results the gateway's spool holds, those after
    /// `after` (from the first when `None`), through either spool
    /// ([`remote::Spool::agent_results_page`]).
    pub(crate) fn left_page(&self, after: Option<&str>) -> Result<remote::ResultsPage, String> {
        self.spool.agent_results_page(after)
    }
}

pub(crate) use sources::source_head;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    Loop,
    Once,
    Drain,
}

impl RunMode {
    fn parse(rest: &[String]) -> Result<(Self, Vec<String>), String> {
        let once = rest.iter().any(|word| word == "--once");
        let drain = rest.iter().any(|word| word == "--drain");
        let mode = match (once, drain) {
            (true, true) => {
                return Err(format!("--once and --drain do not go together\n{USAGE}"));
            }
            (true, false) => Self::Once,
            (false, true) => Self::Drain,
            (false, false) => Self::Loop,
        };
        let valued = rest
            .iter()
            .filter(|word| *word != "--once" && *word != "--drain")
            .cloned()
            .collect();
        Ok((mode, valued))
    }
}

/// `spawn integrate [--once]`: pass after pass, or one. `spawn integrate
/// --drain`: ask the integrator running with the same root to drain
/// ([`request_drain`]).
pub(crate) fn integrate(rest: &[String], read_map: MapReader) -> Result<i32, String> {
    let (mode, valued) = RunMode::parse(rest)?;
    let flags = Flags::parse(&valued).map_err(|error| format!("{error}\n{USAGE}"))?;
    let root = workspace_root(&flags)
        .map(PathBuf::from)
        .ok_or_else(|| format!("--root or SPAWN_WORKSPACE_ROOT is required\n{USAGE}"))?;
    if mode == RunMode::Drain {
        return request_drain(&root);
    }
    // The drain's bound is checked before anything is judged or recorded.
    let drain_bound = drain_secs(crate::config::env_value(DRAIN_ENV).as_deref())?;
    // A drain request (SIGUSR1, `spawn integrate --drain`) from now on: its
    // default action would end the process like TERM.
    let drain_asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGUSR1, Arc::clone(&drain_asked))
        .map_err(|error| format!("cannot take drain requests (SIGUSR1): {error}"))?;
    let gate = gate_script()?;
    crate::config::require_git()?;
    // The integrator's lock, on a connection of its own, before anything is
    // written, kept for the process's life (objective 221).
    let lock = take_lock_at_start(&open_store, LOCK_WAIT)?;
    record_start(&lock.0, &gate, &root, mode == RunMode::Once);
    // The gate gets an allowlist of this environment, never all of it: the
    // owner's SPAWN_DATABASE_URL must not reach candidate code.
    let gate_env = gate::gate_env(|name| crate::config::process_var(name).ok());
    if crate::config::has_env_var("SPAWN_TEST_DATABASE_URL")
        && !gate_env
            .iter()
            .any(|(name, _)| name == "SPAWN_TEST_DATABASE_URL")
    {
        eprintln!(
            "integrate: SPAWN_TEST_DATABASE_URL names this integrator's own database; \
             the gate does not get it"
        );
    }
    let gates = gate_slots_from(&flags)?;
    // What the host must have before a gate starts, read once like the
    // gate's environment (gate::Room).
    let host_room = gate::Room::from_env(|name| crate::config::process_var(name).ok());
    let host_load_env = crate::config::gate_load_env();
    let owner_database_url = crate::config::process_var("SPAWN_DATABASE_URL").ok();
    let pg_passfile = crate::config::pg_passfile();
    // The host's cores, shared among the gates (gate::Cpu), read once.
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let cpu = gate::Cpu::from_env(|name| crate::config::process_var(name).ok(), cores)
        .map_err(|error| format!("{error}\n{USAGE}"))?;
    // Gates in units of their own when a user manager answers (gate v2 step
    // 2: they outlive a restart); else as children, which a restart stops.
    let units = gate::units_available();
    if units {
        println!("integrate: {UNITS_LINE}");
    } else {
        println!(
            "integrate: no systemd user manager answers: gates run as this process's children, \
             and a restart stops them"
        );
    }
    let mut integrator = Integrator::new(root, gate, gate_env, host_room, gates)
        .with_host_env(owner_database_url, pg_passfile, host_load_env)
        .with_cpu(cpu)
        .with_units(units)
        .with_lock(lock);
    let feature_sync = crate::config::env_value("SPAWN_FEATURE_SYNC").as_deref() != Some("0");
    integrator.feature_sync = feature_sync.then_some(read_map);
    // Primary remote gate dispatch on spawn-node v1 (remote.rs), first: it
    // decides whether anything of a gate runs on this host at all.
    integrator = integrator.with_nodes_from_env();
    let gate_env_file = crate::config::env_value(gate::GATE_ENV_FILE);
    give_deploy_gate_env(&integrator, gate_env_file.as_deref(), std::process::id());
    // The base warm after each landing (warm.rs), unless the owner turned
    // it off; its logs and pid file under the user's cache, beside the base
    // cache it fills. A control plane that judges no gate warms nothing
    // ([`Integrator::with_warm`]).
    match warm_dir(crate::config::env_value(WARM_ENV).as_deref()) {
        Ok(Some(dir)) => integrator = integrator.with_warm(dir),
        Ok(None) => println!("integrate: {WARM_ENV}=0: no base warm after a landing"),
        Err(error) => eprintln!("integrate: {error}; no base warm after a landing"),
    }
    if integrator.judge.host.server_log.is_none() {
        no_server_log(&format!("{TEST_DATABASE_LOG} is unset"));
    }
    match mode {
        RunMode::Once => {
            let pass = integrator.pass();
            // One pass, and the gates it started run to their records.
            integrator.settle();
            pass.map(|()| 0)
                .inspect_err(|error| eprintln!("integrate: {error}"))
        }
        RunMode::Loop => {
            write_pid_file(&integrator.judge.root);
            run_passes(&integrator, &drain_asked, drain_bound)
        }
        RunMode::Drain => unreachable!("handled above"),
    }
}

/// The gate's environment for a deploy's base-only gate, written to `path`
/// (`SPAWN_GATE_ENV_FILE`) under this process's `pid`, only when this
/// integrator judges gates here: a control plane that judges none
/// (`node-required`, AR-5C §3.1) gives a deploy no gate to warm, so it
/// starts none. Whether it was written.
fn give_deploy_gate_env(integrator: &Integrator, path: Option<&str>, pid: u32) -> bool {
    let Some(path) = path else {
        return false;
    };
    if !integrator.judge.remote.judges_here() {
        println!(
            "integrate: {} not written: no gate is judged on this host, so a deploy warms none",
            gate::GATE_ENV_FILE
        );
        return false;
    }
    match gate::write_gate_env(Path::new(path), pid, &integrator.judge.gate_env) {
        Ok(()) => true,
        Err(error) => {
            eprintln!(
                "integrate: {}: {error}; a deploy does not warm the gate's base cache",
                gate::GATE_ENV_FILE
            );
            false
        }
    }
}

/// How the integrator opens a connection to its store.
type Connect = dyn Fn() -> Result<PostgresStore, String>;

/// How long a start waits for a lock another integrator holds: a deploy's
/// restart (the old integrator just stopped) takes it within this.
const LOCK_WAIT: Duration = Duration::from_secs(15);

/// How often a waiting start asks for the lock again.
const LOCK_ASK: Duration = Duration::from_millis(500);

/// The name of the connection that holds the integrator's lock
/// (`application_name`): the pid alone, since the server keeps 63 bytes.
fn lock_name() -> String {
    format!("spawn integrate pid={}", std::process::id())
}

/// The lock's holder for a person: "<its connection's name>, connected at
/// <YYYY-MM-DD HH:MM:SS> UTC" (`integrator_lock_holder`'s answer).
pub(crate) fn holder_text(holder: &Value) -> String {
    let name = holder["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .map_or_else(
            || format!("an unnamed connection, server pid {}", holder["pid"]),
            str::to_string,
        );
    match holder["connected_ms"].as_i64() {
        Some(ms) => format!("{name}, connected at {} UTC", crate::alerts::time_text(ms)),
        None => name,
    }
}

/// The gate script, resolved against the working directory (the gate must
/// not resolve inside the tree it judges), or the refusal of the start when
/// it is not a readable file: checked before the database is touched
/// (objective 221: a second integrator started where scripts/rsi/gate.sh is
/// not aborted every gate it ran).
fn gate_script() -> Result<PathBuf, String> {
    let gate = std::path::absolute(env_or("SPAWN_GATE", "scripts/rsi/gate.sh"))
        .map_err(|error| format!("SPAWN_GATE: {error}"))?;
    let from_env = crate::config::env_value("SPAWN_GATE").is_some();
    let cwd = std::env::current_dir().unwrap_or_default();
    match gate_refusal(&gate, from_env, &cwd) {
        Some(refusal) => Err(refusal),
        None => Ok(gate),
    }
}

/// Why the gate script `gate` refuses the start, if it does: not there, or
/// not a file this process can read (the gate runs it with sh). `from_env`
/// says SPAWN_GATE named it; else its default was read from `cwd`.
pub(crate) fn gate_refusal(gate: &Path, from_env: bool, cwd: &Path) -> Option<String> {
    let what = match std::fs::metadata(gate) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "does not exist",
        Ok(meta) if meta.is_file() && std::fs::File::open(gate).is_ok() => return None,
        _ => "is not a readable file",
    };
    let named = if from_env {
        "(from SPAWN_GATE)".to_string()
    } else {
        format!(
            "(SPAWN_GATE is unset: its default scripts/rsi/gate.sh is read from the working \
             directory {})",
            cwd.display()
        )
    };
    Some(format!(
        "integrate: the gate script {} {what} {named}; this integrator does not start",
        gate.display()
    ))
}

/// Who this start is (objective 234), recorded on the lock's connection
/// `store` before anything else is written and said on stdout: a stray is
/// named from the store. A refused record is said on stderr and does not
/// stop the start (the lock keeps a second integrator out, not the record).
fn record_start(store: &PostgresStore, gate: &Path, root: &Path, once: bool) {
    let started = started_record(
        Path::new("/proc"),
        std::process::id(),
        std::os::unix::process::parent_id(),
        std::env::current_dir().ok().as_deref(),
        &Start {
            gate,
            gate_from_env: crate::config::env_value("SPAWN_GATE").is_some(),
            root: &std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf()),
            once,
        },
    );
    println!("{}", started_line(&started));
    if let Err(error) = store.integrator_record(&started) {
        eprintln!("integrate: cannot record integrator.started: {error}");
    }
}

/// At most this many ancestors are named in `integrator.started`.
const MAX_ANCESTORS: usize = 16;

/// The start's own fields of `integrator.started` (objective 234).
pub(crate) struct Start<'a> {
    pub(crate) gate: &'a Path,
    pub(crate) gate_from_env: bool,
    pub(crate) root: &'a Path,
    pub(crate) once: bool,
}

/// `<proc>/<pid>/comm`, its newline trimmed; `None` when it cannot be read.
fn proc_comm(proc: &Path, pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(proc.join(pid.to_string()).join("comm")).ok()?;
    Some(text.strip_suffix('\n').unwrap_or(&text).to_string())
}

/// The parent pid in `<proc>/<pid>/stat`, read after the comm's last `)`
/// (a comm may hold `)` itself); `None` when it cannot be read.
fn proc_ppid(proc: &Path, pid: u32) -> Option<u32> {
    let text = std::fs::read_to_string(proc.join(pid.to_string()).join("stat")).ok()?;
    let (_, rest) = text.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// The unified cgroup's path in `<proc>/<pid>/cgroup` (its `0::<path>`
/// line, after any v1 line); `None` without one or with an empty path.
fn proc_cgroup(proc: &Path, pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(proc.join(pid.to_string()).join("cgroup")).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .filter(|path| !path.is_empty())
        .map(str::to_string)
}

/// `integrator.started` (objective 234): who this start is, read from
/// `proc` for `pid` (its parent pid from its stat, else `parent_id`): its
/// parent's comm, its ancestors [{pid, comm}] from the parent up to pid 1
/// (at most [`MAX_ANCESTORS`]; one whose comm or stat cannot be read ends
/// the list), its working directory, its unified cgroup, and `start`'s
/// fields. What cannot be read is null.
pub(crate) fn started_record(
    proc: &Path,
    pid: u32,
    parent_id: u32,
    cwd: Option<&Path>,
    start: &Start,
) -> Value {
    let parent = proc_ppid(proc, pid).unwrap_or(parent_id);
    let mut ancestors = Vec::new();
    let mut at = parent;
    while at != 0 && ancestors.len() < MAX_ANCESTORS {
        let Some(comm) = proc_comm(proc, at) else {
            break;
        };
        ancestors.push(json!({"pid": at, "comm": comm}));
        if at == 1 {
            break;
        }
        match proc_ppid(proc, at) {
            Some(next) => at = next,
            None => break,
        }
    }
    json!({
        "type": "integrator.started",
        "pid": pid,
        "ppid": parent,
        "parent_comm": proc_comm(proc, parent),
        "ancestors": ancestors,
        "cwd": cwd.map(|cwd| cwd.display().to_string()),
        "cgroup": proc_cgroup(proc, pid),
        "gate": start.gate.display().to_string(),
        "gate_from_env": start.gate_from_env,
        "root": start.root.display().to_string(),
        "once": start.once,
    })
}

/// The start's line on stdout (objective 234), from its
/// `integrator.started`: unknown values say "unknown".
pub(crate) fn started_line(record: &Value) -> String {
    let said = |field: &str| match &record[field] {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => "unknown".to_string(),
    };
    let from = if record["gate_from_env"] == Value::Bool(true) {
        "from SPAWN_GATE"
    } else {
        "SPAWN_GATE unset: the default, read from the working directory"
    };
    format!(
        "integrate: started as pid {} by {} (pid {}) in {}, cgroup {}; gate {} ({from})",
        said("pid"),
        said("parent_comm"),
        said("ppid"),
        said("cwd"),
        said("cgroup"),
        said("gate"),
    )
}

/// The integrator's lock taken at start, on a connection of its own named
/// by this process ([`lock_name`]): held by another integrator, the start
/// says so and asks every [`LOCK_ASK`] for `wait`, so a deploy's restart
/// takes it; still held then, it is refused, naming the holder. The store
/// and its server pid.
fn take_lock_at_start(
    connect: &dyn Fn() -> Result<PostgresStore, String>,
    wait: Duration,
) -> Result<(Arc<PostgresStore>, i32), String> {
    let store = connect()?;
    let name = lock_name();
    let deadline = std::time::Instant::now() + wait;
    let mut said = false;
    loop {
        if store
            .integrator_lock(&name)
            .map_err(|error| error.to_string())?
        {
            let pid = store.backend_pid().map_err(|error| error.to_string())?;
            return Ok((Arc::new(store), pid));
        }
        let holder = store
            .integrator_lock_holder()
            .map_err(|error| error.to_string())?;
        let named = holder
            .as_ref()
            .map_or_else(|| "it was let go as it was read".to_string(), holder_text);
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "integrate: another integrator holds this database's lock ({named}); this one \
                 does not start. Stop that one first, or drain it with `spawn integrate --drain \
                 --root <its root>`."
            ));
        }
        if !said {
            println!(
                "integrate: another integrator holds this database's lock ({named}); waiting up \
                 to {} s for it to end",
                wait.as_secs()
            );
            said = true;
        }
        std::thread::sleep(LOCK_ASK);
    }
}

/// Pass after pass, until a drain asked by `drain_asked` ends (drained, or
/// at its bound of `drain_bound` seconds): then Ok(0). TERM ends the
/// process at once, wherever it is.
fn run_passes(
    integrator: &Integrator,
    drain_asked: &std::sync::atomic::AtomicBool,
    drain_bound: u64,
) -> Result<i32, String> {
    let asked = || drain_asked.load(std::sync::atomic::Ordering::SeqCst);
    let interval = loop_interval().max(Duration::from_secs(5));
    let mut listener = None;
    loop {
        // Subscribe before reading so commits during the pass also wake us.
        if listener.is_none()
            && let Some(store) = integrator.held.borrow().as_ref()
        {
            listener = store
                .listen()
                .map_err(|error| eprintln!("integrate: listen: {error}"))
                .ok();
        }
        if asked() && !integrator.draining() {
            integrator.begin_drain(integrator.own_store().as_deref(), drain_bound);
        }
        let pass = integrator.pass();
        if let Some(stopped) = integrator.stopped.borrow_mut().take() {
            return Err(stopped);
        }
        if let Err(error) = &pass {
            eprintln!("integrate: {error}");
        }
        if integrator.draining()
            && integrator.drained(integrator.own_store().as_deref(), pass.is_ok())
        {
            return Ok(0);
        }
        // Between passes, a drain request is taken at once and a drain's
        // bound is kept to the fifth of a second.
        let next = std::time::Instant::now() + interval;
        loop {
            let now = std::time::Instant::now();
            if integrator.drain_expired(now) {
                integrator.expire_drain(integrator.own_store().as_deref());
                return Ok(0);
            }
            if now >= next || (asked() && !integrator.draining()) {
                break;
            }
            let wait = (next - now).min(Duration::from_millis(200));
            if let Some(open) = &mut listener {
                match open.hear(wait, "") {
                    Ok(heard) if heard.event_wake => break,
                    Ok(_) => continue,
                    Err(error) => {
                        eprintln!("integrate: listen: {error}");
                        listener = None;
                    }
                }
            }
            std::thread::sleep(wait);
        }
    }
}

/// The drain's bound: `SPAWN_INTEGRATE_DRAIN_SECS`, seconds counted from
/// the `integrator.draining` record.
const DRAIN_ENV: &str = "SPAWN_INTEGRATE_DRAIN_SECS";

/// The drain's bound when [`DRAIN_ENV`] is unset: two hours, past the
/// longest gate seen (101 minutes).
const DRAIN_DEFAULT_SECS: u64 = 7200;

/// The longest drain [`DRAIN_ENV`] allows: a day.
const DRAIN_MAX_SECS: u64 = 86_400;

/// [`DRAIN_ENV`] from its text: a whole number of seconds from 1 to
/// [`DRAIN_MAX_SECS`], unset the default; anything else refuses to start.
pub(crate) fn drain_secs(text: Option<&str>) -> Result<u64, String> {
    let Some(text) = text else {
        return Ok(DRAIN_DEFAULT_SECS);
    };
    let trimmed = text.trim();
    trimmed
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| trimmed.parse::<u64>().ok())
        .flatten()
        .filter(|secs| (1..=DRAIN_MAX_SECS).contains(secs))
        .ok_or_else(|| {
            format!(
                "{DRAIN_ENV} is a whole number of seconds from 1 to {DRAIN_MAX_SECS}, not \
                 '{text}'; the integrator does not start"
            )
        })
}

/// What the integrator says at start when its gates run in units of their
/// own. deploy/deploy.sh reads the installed binary for these words
/// (`units_supported`) to stop it at once, without a drain: keep them as
/// they are, or change both (a test reads deploy.sh for them).
const UNITS_LINE: &str =
    "gates run in systemd user units (spawn-gate-*): a restart does not stop them";

/// The integrator's pid file in its root: its pid and start time, for
/// `spawn integrate --drain` with the same root ([`request_drain`]).
const PID_FILE: &str = "integrate.pid";

/// Write this process's [`PID_FILE`] under `root`; a failure is said, and
/// only `--drain` misses it (SIGUSR1 still drains).
fn write_pid_file(root: &Path) {
    let pid = std::process::id();
    let written = warm::start_ticks(pid)
        .ok_or_else(|| "cannot read this process's start time".to_string())
        .and_then(|ticks| {
            std::fs::create_dir_all(root).map_err(|error| error.to_string())?;
            let path = root.join(PID_FILE);
            let fresh = root.join(format!("{PID_FILE}.{pid}"));
            std::fs::write(&fresh, format!("{pid} {ticks}\n"))
                .map_err(|error| error.to_string())?;
            std::fs::rename(&fresh, &path).map_err(|error| error.to_string())
        });
    if let Err(error) = written {
        eprintln!(
            "integrate: {}: {error}; `spawn integrate --drain` cannot find this integrator \
             (SIGUSR1 still drains it)",
            root.join(PID_FILE).display()
        );
    }
}

/// A pid file's pid and start time.
pub(crate) fn read_pid_file(text: &str) -> Option<(u32, u64)> {
    let mut words = text.split_whitespace();
    let pid = words.next()?.parse().ok()?;
    let ticks = words.next()?.parse().ok()?;
    words.next().is_none().then_some((pid, ticks))
}

/// Whether the process `pid` that started at `ticks` still runs: not gone,
/// not a zombie, and not another process under a pid used again.
pub(crate) fn still_runs(pid: u32, ticks: u64) -> bool {
    warm::start_ticks(pid) == Some(ticks) && !warm::exited_unreaped(pid)
}

/// `spawn integrate --drain`: send a drain request (SIGUSR1) to the
/// integrator whose [`PID_FILE`] is under `root`, then wait until that
/// process is gone (it exits once drained, or at its bound), and exit 0.
fn request_drain(root: &Path) -> Result<i32, String> {
    let path = root.join(PID_FILE);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("no integrator runs under {}: {error}", root.display()))?;
    let (pid, ticks) = read_pid_file(&text)
        .ok_or_else(|| format!("{} is not an integrator's pid file", path.display()))?;
    if !still_runs(pid, ticks) {
        return Err(format!(
            "no integrator runs under {}: process {pid} ({}) is gone",
            root.display(),
            path.display()
        ));
    }
    let sent = std::process::Command::new("kill")
        .args(["-USR1", &pid.to_string()])
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|error| format!("kill -USR1 {pid}: {error}"))?;
    if !sent.status.success() && still_runs(pid, ticks) {
        return Err(format!(
            "kill -USR1 {pid}: {}",
            String::from_utf8_lossy(&sent.stderr).trim()
        ));
    }
    println!("integrate: asked the integrator (pid {pid}) to drain; waiting until it is gone");
    while still_runs(pid, ticks) {
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("integrate: the integrator (pid {pid}) is gone");
    Ok(0)
}

/// `SPAWN_INTEGRATE_WARM=0` turns the base warm after each landing off
/// (warm.rs); unset or 1, it is on.
const WARM_ENV: &str = "SPAWN_INTEGRATE_WARM";

/// Where the warm's logs and pid file go, from `SPAWN_INTEGRATE_WARM`:
/// `$XDG_CACHE_HOME/spawn/gate-warm`, else `$HOME/.cache/spawn/gate-warm`;
/// None when it is off.
fn warm_dir(setting: Option<&str>) -> Result<Option<PathBuf>, String> {
    match setting.map(str::trim) {
        None | Some("" | "1") => {}
        Some("0") => return Ok(None),
        Some(other) => return Err(format!("{WARM_ENV} is 0 or 1, not {other:?}")),
    }
    let cache = crate::config::env_value("XDG_CACHE_HOME")
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .or_else(|| crate::config::env_value("HOME").map(|home| Path::new(&home).join(".cache")))
        .ok_or_else(|| "neither XDG_CACHE_HOME nor HOME is set".to_string())?;
    Ok(Some(cache.join("spawn").join("gate-warm")))
}

struct Integrator {
    judge: Judge,
    /// Gates that may run at once ([`gate_slots_from`]).
    gates: usize,
    /// How the host's cores are shared among the gates ([`gate::Cpu`]):
    /// each gate's SPAWN_GATE_JOBS and whether it has room to start. None
    /// (tests) leaves the gate its own default and never waits for CPU.
    cpu: Option<gate::Cpu>,
    /// The judgings in flight, one per mission at most.
    running: RefCell<Vec<Running>>,
    /// The store whose connection holds the integrator's lock, kept for the
    /// process's life, idle or not (objective 221); the judgings' threads
    /// record through it. Dropped only after a pass that failed when the
    /// connection no longer holds the lock.
    held: RefCell<Option<Arc<PostgresStore>>>,
    /// The server pid of the connection that last held the lock: a re-take
    /// refused by it is this integrator's own old connection (wait); one
    /// refused by any other is a lock lost to another integrator.
    lock_pid: std::cell::Cell<Option<i32>>,
    /// Why this integrator stops (its lock lost to another integrator).
    stopped: RefCell<Option<String>>,
    /// How a new connection to the store is made: `open_store`, the
    /// environment's (tests: a schema of their own).
    connect: Box<Connect>,
    /// The waits already said, by task and kind ([`Wait`]): each is said
    /// once, when the task starts waiting, and again only after the task
    /// has had a gate ([`Integrator::wait_over`]).
    waiting: RefCell<std::collections::HashSet<(i64, Wait)>>,
    /// What step 0 keeps of the owner's requests between passes: the waits
    /// already said, and the owner judgings' backoffs ([`owner::Kept`]).
    owner: RefCell<owner::Kept>,
    /// When each mission's last judging ended (this process's reading):
    /// its next task waits for a gate from then.
    last_judged: RefCell<std::collections::HashMap<i64, i64>>,
    /// The base warm after each landing ([`warm`]); None leaves the base
    /// cache to the gates and the deploy (tests, and a warm directory that
    /// cannot be named).
    warms: RefCell<Option<warm::Warms>>,
    /// While a source's main is red, how long after the last red gate or
    /// probe one more gate on it runs anyway, a probe
    /// (`SPAWN_GATE_MAIN_RED_PROBE_MS`, [`main_red_probe_ms`]).
    red_probe_ms: i64,
    /// The drain asked of this integrator, once asked ([`Drain`]).
    drain: RefCell<Option<Drain>>,
    /// Whether the last pass left a landing to act on: a mission with a
    /// task to land that landed it (its source moved: the next pass reads
    /// it again), failed, or was not visited. A drain ends only after a
    /// pass with none.
    unlanded: std::cell::Cell<bool>,
    /// Whether the queued `gate` jobs a predecessor left were taken back
    /// (once, at the first pass, before any judging of this integrator
    /// starts; only with the primary path on).
    remote_reclaimed: std::cell::Cell<bool>,
    /// Per-task backoff and cap-exhaustion state for the automatic
    /// re-dispatch of unattended remote `revise` tasks, advanced once per
    /// pass in [`Integrator::pass_on`].
    redispatch: RefCell<crate::remote_redispatch::RedispatchState>,
    /// Process-local streak of identical non-verdict judging errors per
    /// task, bounding the silent "shown, not recorded, judged again" loop
    /// (watchdog-1204 item 1). The durable bound is the host-fault record
    /// and its fold-backed backoff; this only stops the fast in-process
    /// repeat before that record exists.
    silent_repeats: Arc<SilentRepeatTracker>,
    /// Sync the feature map unless `SPAWN_FEATURE_SYNC=0` (tests: off).
    feature_sync: Option<MapReader>,
    reads: RefCell<reads::PassReads>,
}

/// A drain: no gate, owner judging or base warm starts any more; the
/// passes go on until no judging of this integrator runs and what they
/// recorded was acted on, then `integrator.drained` and exit 0; at the
/// bound, `integrator.drain_expired` ([`Integrator::expire_drain`]).
struct Drain {
    /// When the bound is counted from: the `integrator.draining` record.
    since: std::time::Instant,
    bound_s: u64,
}

/// How long a source red on a check waits between probe gates by default:
/// an hour. A probe lets a candidate that fixes main reach the gate before
/// main moves by other means.
const MAIN_RED_PROBE_MS: i64 = 3_600_000;

/// [`MAIN_RED_PROBE_MS`] from `SPAWN_GATE_MAIN_RED_PROBE_MS`'s text: a whole
/// How long a main has been red, `ms` on the database's clock, for the
/// integrator's log: "3 h 12 min", "4 min".
fn red_for(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    if minutes >= 60 {
        format!("{} h {} min", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}

/// number of milliseconds from 1 up; anything else is the default.
fn main_red_probe_ms(text: Option<&str>) -> i64 {
    text.and_then(|text| text.trim().parse::<i64>().ok())
        .filter(|ms| *ms > 0)
        .unwrap_or(MAIN_RED_PROBE_MS)
}

/// What a judging needs, owned, so it runs on a thread of its own.
#[derive(Clone)]
struct Judge {
    root: PathBuf,
    gate: PathBuf,
    /// The gate's whole environment ([`gate::gate_env`]).
    gate_env: Vec<(String, String)>,
    /// How a rejection is told from a host fault.
    host: HostSettings,
    /// The host's room, checked before each gate starts ([`gate::Room`]).
    room: gate::Room,
    /// The landings the judging threads made, for the main thread's base
    /// warm ([`Integrator::poll_warm`]): a thread cannot start the warm
    /// itself (its parent-death signal follows the thread that spawned it).
    landed: Arc<std::sync::Mutex<Vec<warm::Want>>>,
    /// The stop of the judging this clone runs (set on its thread's clone,
    /// [`Integrator::start_judging`]); None on the main thread's.
    stop: Option<Arc<Stop>>,
    /// Gates run in units of their own (gate v2 step 2,
    /// [`gate::units_available`] at the start), else as this process's
    /// children.
    units: bool,
    /// The judging this clone takes over from an earlier integrator (D5,
    /// [`Integrator::adopt`]); None for one it starts.
    adopted: Option<Adopted>,
    /// Where the candidates' gates are judged ([`remote::Route`]): here
    /// (unset, empty or `local`), as before; on spawn-node v1 first
    /// (`SPAWN_GATE_REMOTE=node` or `node-required`); or nowhere
    /// (`node-required` with a setting refused).
    remote: remote::Route,
    /// Owner database URL (`SPAWN_DATABASE_URL`) captured at the process boundary.
    owner_database_url: Option<String>,
    /// Resolved `PGPASSFILE` path captured at the process boundary.
    pg_passfile: Option<PathBuf>,
    /// Host gate-load overrides (`SPAWN_GATE_*LOAD*`) captured at the process boundary.
    host_load_env: crate::config::GateLoadEnv,
}

/// What the primary path gives the judging in place of a local run of the
/// candidate's gate ([`Judge::remote_primary`]): the outcome to judge, what
/// was judged where, and the red check a believed node's gate passed on the
/// base before the candidate ([`remote::Believed::base_check`]).
struct RemoteJudged {
    judged: Result<gate::Verdict, GateFailure>,
    given: Value,
    env: Value,
    base_check: Option<String>,
}

/// Task `task`'s candidate judging a node's run gave no verdict on, under
/// node-required ([`remote::PrimaryOutcome::Unjudged`]): refused, except
/// that a red main it found is the outcome (recorded as a local gate's,
/// `source.main_red`), and the red check it passed on the base is kept.
fn node_unjudged(task: i64, unjudged: remote::Unjudged) -> RemoteJudged {
    let remote::Unjudged {
        given,
        env,
        why,
        failure,
        base_check,
    } = unjudged;
    println!("integrate: task {task}: not judged (remote_required): {why}");
    RemoteJudged {
        judged: Err(match failure {
            Some(red @ GateFailure::MainRed { .. }) => red,
            _ => remote::remote_required(&why),
        }),
        given,
        env,
        base_check,
    }
}

/// What an adopted judging judges, as its `judging.json` says: the
/// candidate and branch its gate runs on, and when that gate started (the
/// test server's crash window opens there).
#[derive(Clone, Debug)]
struct Adopted {
    candidate: String,
    branch: String,
    started_ms: i64,
}

/// A left judging to adopt ([`Integrator::adoption`]): what its thread
/// judges, and its gate's private directory.
struct Adoption {
    mission: Mission,
    task: Task,
    source: String,
    main: String,
    count: u32,
    shares_server: bool,
    jobs: Option<usize>,
    gate: PathBuf,
    adopted: Adopted,
}

/// The stop of one judging in flight: an owner's urgent landing on its
/// source (design-owner-push-between-gates.md, D2) sets `by` and then
/// `flag`, which kills its gate ([`gate::stop_with`]); the judging then
/// records itself discarded by that request, never a verdict on the work.
#[derive(Default)]
struct Stop {
    flag: Arc<std::sync::atomic::AtomicBool>,
    /// The request that stopped it, and the owner's reason.
    by: std::sync::Mutex<Option<(i64, Option<String>)>>,
}

impl Stop {
    /// Stop the judging for `request` (the owner's `reason`); false when it
    /// was stopped already.
    fn stop(&self, request: i64, reason: Option<String>) -> bool {
        let mut by = self
            .by
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if by.is_some() {
            return false;
        }
        *by = Some((request, reason));
        self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
        true
    }

    /// The request that stopped the judging, if one did.
    fn by(&self) -> Option<(i64, Option<String>)> {
        self.by
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// The settings of host faults: the test database's log
/// ([`TEST_DATABASE_LOG`], none when unset), the first backoff
/// (`SPAWN_GATE_HOST_FAULT_BACKOFF_SECS`, [`host_fault_base`]) and how many
/// host faults one report revision of a task may have before the next counts
/// as an abort (`SPAWN_GATE_HOST_FAULT_CAP`, [`host_fault_cap`]).
#[derive(Clone, Debug)]
struct HostSettings {
    server_log: Option<PathBuf>,
    backoff: Duration,
    cap: u32,
}

impl HostSettings {
    fn from_env() -> Self {
        Self {
            server_log: crate::config::env_value(TEST_DATABASE_LOG).map(PathBuf::from),
            backoff: host_fault_base(
                crate::config::env_value("SPAWN_GATE_HOST_FAULT_BACKOFF_SECS").as_deref(),
            ),
            cap: host_fault_cap(crate::config::env_value("SPAWN_GATE_HOST_FAULT_CAP").as_deref()),
        }
    }
}

/// How many `host_fault` verdicts one report revision of a task may have; the
/// next one is recorded as `aborted` instead, so it counts toward the abort
/// halt. A host fault is never a verdict on the work, but one that recurs on
/// the same work may be the work's own doing (a candidate that leaves the
/// shared test server broken for the base run after it), and an uncounted
/// fault would hold that task for ever. 3 by default, like the halts.
const HOST_FAULT_CAP: u32 = 3;

/// [`HOST_FAULT_CAP`] from `SPAWN_GATE_HOST_FAULT_CAP`'s text: a whole number
/// from 1 up; anything else is the default.
pub(crate) fn host_fault_cap(text: Option<&str>) -> u32 {
    text.and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|cap| *cap > 0)
        .unwrap_or(HOST_FAULT_CAP)
}

/// Whether the integrator said it has no log evidence: said once.
static SAID_NO_SERVER_LOG: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Say once, in the integrator's output, that the test database's log gives
/// no evidence, and why.
fn no_server_log(why: &str) {
    if !SAID_NO_SERVER_LOG.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "integrate: {why}: no log evidence of a test database crash; a gate failure is read \
             as the host's only when every failure is a connection error"
        );
    }
}

/// A task a mission may judge now, waiting for a gate.
struct Ready {
    mission: i64,
    source: String,
    mirror: PathBuf,
    main: String,
    /// The mission as read this pass, its gate the scenarios directory
    /// pinned once ([`pinned`]): the judging reads its no-room run too.
    gated: Mission,
    count: u32,
    task: Task,
    /// A probe of its source's red main ([`Integrator::red_holds`]): carries
    /// the red scenario when probing; its `source.main_probe` is written when
    /// its gate starts, never before.
    probe: Option<String>,
    /// The candidate SHA this pass resolved from the task's pushed
    /// `spawn/<agent>` branch via [`sources::fetch_pushed_into`] during
    /// selection, used as the identity for the red's
    /// `probed_candidates` ledger and — for a probe judging — pinned as the
    /// judge's branch identity so the ledger record and the gate judge the
    /// exact same resolved SHA even if the branch is pushed again between
    /// recording and judging (Codex R2 P2). The board's `Task.candidate`
    /// column is only set by an accepted verdict, so it is null for a first
    /// report and cannot drive the fresh-SHA bypass.
    candidate: Option<String>,
}

/// What a source's red main means for one ready task's gate
/// ([`Integrator::red_holds`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum RedHold {
    /// Main is not red, or not the red one: the gate runs as usual.
    No,
    /// Red, and a probe is due: the gate may run, as a probe on `scenario`.
    Probe { scenario: String },
    /// Red, no probe due: the gate waits.
    Held,
}

/// Whether a judging in flight serves a task's gate or an owner push request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunningKind {
    Task(i64),
    Owner(i64),
}

impl RunningKind {
    fn task(self) -> Option<i64> {
        match self {
            Self::Task(task) => Some(task),
            Self::Owner(_) => None,
        }
    }

    fn owner(self) -> Option<i64> {
        match self {
            Self::Owner(request) => Some(request),
            Self::Task(_) => None,
        }
    }
}

/// One judging in flight.
struct Running {
    mission: i64,
    source: String,
    task: i64,
    /// Whether this judging's gate gets the shared test server (it gets a
    /// test database, [`needs_test_database`], and the gate's environment
    /// names the shared server, [`gate::on_shared_server`], not a server of
    /// its own): only those count against `--gates`.
    shares_server: bool,
    /// The scenarios its gate runs at once (SPAWN_GATE_JOBS as given), 0
    /// when the integrator does not share the cores ([`gate::Cpu`]).
    jobs: usize,
    /// The owner's request this judging judges (an owner judging,
    /// [`Integrator::start_owner`]); None for a task's.
    owner: Option<i64>,
    /// Its stop: a task's, for an owner's urgent landing on its source
    /// ([`Stop`]); an owner's, for its request's withdrawal
    /// ([`Integrator::stop_withdrawn`]).
    stop: Arc<Stop>,
    /// Its halt, for a drain past its bound ([`gate::Halt`]).
    halt: Arc<gate::Halt>,
    /// Its judging's id (integrate/judging.rs): a judging directory no
    /// Running names is one an earlier integrator left ([`Integrator::adopt`]).
    judging: String,
    handle: std::thread::JoinHandle<()>,
}

impl Running {
    fn kind(&self) -> RunningKind {
        match self.owner {
            Some(request) => RunningKind::Owner(request),
            None => RunningKind::Task(self.task),
        }
    }
}

/// The marker a mission's owner puts in its scenarios directory when its gate
/// needs no test database (Supply PA's tests run on PGlite in process).
pub(crate) const NO_TEST_DATABASE: &str = "no-test-database";

/// Whether the gate of a mission whose scenarios are `scenarios` gets
/// SPAWN_TEST_DATABASE_URL: yes unless `SPAWN_GATE_NO_DB=1` is set globally
/// or its owner put [`NO_TEST_DATABASE`] there. One that does not get it
/// cannot reach the shared server, whose gate login is a superuser, so its
/// judging does not count against `--gates`: it may run beside one that does
/// (still one per mission and per source).
pub(crate) fn needs_test_database(scenarios: &Path) -> bool {
    let global_no_db =
        crate::config::env_value(GATE_NO_DB).is_some_and(|value| value.trim() == "1");
    needs_test_database_with(scenarios, global_no_db)
}

pub(crate) fn needs_test_database_with(scenarios: &Path, global_no_db: bool) -> bool {
    !global_no_db && !scenarios.join(NO_TEST_DATABASE).exists()
}

/// The gate's variables a mission marked [`NO_TEST_DATABASE`] does not get:
/// the shared test server's URL, and the programs (a docker image, or the
/// host's directory of them) the gate would run a server of its own from.
fn withheld_without_test_database(name: &str) -> bool {
    matches!(
        name,
        "SPAWN_TEST_DATABASE_URL" | "SPAWN_GATE_PG_IMAGE" | "SPAWN_GATE_PG_BIN"
    )
}

/// How many gates can run at once: one per source (`sources`: each gated
/// mission's source and whether its gate gets the shared test server, as
/// [`Running::shares_server`] says), those
/// whose gate gets the shared test server at most `gates` (`--gates`); at
/// least 1. A source with both kinds counts as one that gets the server.
pub(crate) fn gates_at_once(sources: impl Iterator<Item = (String, bool)>, gates: usize) -> usize {
    let mut kinds: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for (source, shares) in sources {
        *kinds.entry(source).or_default() |= shares;
    }
    let shared = kinds.values().filter(|shares| **shares).count();
    let alone = kinds.len() - shared;
    (shared.min(gates) + alone).max(1)
}

/// Whether a judging must wait for a gate: only one that shares the test
/// server, when `shared_running` such judgings already fill the `cap`.
fn waits_for_gate(shares_server: bool, shared_running: usize, cap: usize) -> bool {
    shares_server && shared_running >= cap
}

impl Integrator {
    fn new(
        root: PathBuf,
        gate: PathBuf,
        gate_env: Vec<(String, String)>,
        host_room: gate::Room,
        gates: usize,
    ) -> Self {
        Self {
            judge: Judge {
                root,
                gate,
                gate_env,
                host: HostSettings::from_env(),
                room: host_room,
                landed: Arc::new(std::sync::Mutex::new(Vec::new())),
                stop: None,
                units: false,
                adopted: None,
                remote: remote::Route::Here,
                owner_database_url: None,
                pg_passfile: None,
                host_load_env: crate::config::GateLoadEnv::default(),
            },
            gates,
            cpu: None,
            running: RefCell::new(Vec::new()),
            held: RefCell::new(None),
            lock_pid: std::cell::Cell::new(None),
            stopped: RefCell::new(None),
            connect: Box::new(open_store),
            waiting: RefCell::new(std::collections::HashSet::new()),
            owner: RefCell::new(owner::Kept::default()),
            last_judged: RefCell::new(std::collections::HashMap::new()),
            warms: RefCell::new(None),
            red_probe_ms: main_red_probe_ms(
                crate::config::env_value("SPAWN_GATE_MAIN_RED_PROBE_MS").as_deref(),
            ),
            drain: RefCell::new(None),
            unlanded: std::cell::Cell::new(false),
            remote_reclaimed: std::cell::Cell::new(false),
            redispatch: RefCell::new(crate::remote_redispatch::RedispatchState::default()),
            silent_repeats: SilentRepeatTracker::new(),
            feature_sync: None,
            reads: RefCell::new(reads::PassReads::default()),
        }
    }

    /// Its connections made by `connect` (tests: a schema of their own).
    #[cfg(test)]
    fn with_connect(mut self, connect: Box<Connect>) -> Self {
        self.connect = connect;
        self
    }

    /// The lock taken at start ([`take_lock_at_start`]), kept for life.
    fn with_lock(self, (store, pid): (Arc<PostgresStore>, i32)) -> Self {
        *self.held.borrow_mut() = Some(store);
        self.lock_pid.set(Some(pid));
        self
    }

    /// The store that holds the integrator's lock: the one held, else a new
    /// connection that takes it. `None` when another connection holds it:
    /// this integrator's own old one (asked again at the next pass), or,
    /// for one that never held it, another integrator. A lock this
    /// integrator held and lost to another integrator stops it
    /// ([`Self::stopped`], and an error).
    fn lock_store(&self) -> Result<Option<Arc<PostgresStore>>, String> {
        if let Some(store) = self.held.borrow().clone() {
            return Ok(Some(store));
        }
        let store = (self.connect)()?;
        if store
            .integrator_lock(&lock_name())
            .map_err(|error| error.to_string())?
        {
            let pid = store.backend_pid().map_err(|error| error.to_string())?;
            let store = Arc::new(store);
            *self.held.borrow_mut() = Some(Arc::clone(&store));
            self.lock_pid.set(Some(pid));
            return Ok(Some(store));
        }
        let Some(old) = self.lock_pid.get() else {
            return Ok(None);
        };
        let holder = store
            .integrator_lock_holder()
            .map_err(|error| error.to_string())?;
        match holder {
            None => Ok(None),
            Some(holder) if holder["pid"].as_i64() == Some(i64::from(old)) => Ok(None),
            Some(holder) => {
                let why = format!(
                    "integrate: this integrator's connection to the database ended and another \
                     integrator holds the lock now ({}); this one stops",
                    holder_text(&holder)
                );
                *self.stopped.borrow_mut() = Some(why.clone());
                Err(why)
            }
        }
    }

    /// Whether this integrator drains.
    fn draining(&self) -> bool {
        self.drain.borrow().is_some()
    }

    /// The task judgings in flight, by task: what a drain record names.
    fn gate_tasks(&self) -> Vec<i64> {
        let mut tasks: Vec<i64> = self
            .running
            .borrow()
            .iter()
            .filter_map(|gate| gate.kind().task())
            .collect();
        tasks.sort_unstable();
        tasks.dedup();
        tasks
    }

    /// The store the integrator's own records go through: the one its
    /// judgings use while one runs, else a new connection; None when none
    /// can be opened (said).
    fn own_store(&self) -> Option<Arc<PostgresStore>> {
        if let Some(store) = self.held.borrow().clone() {
            return Some(store);
        }
        match open_store() {
            Ok(store) => Some(Arc::new(store)),
            Err(error) => {
                eprintln!("integrate: no store for the integrator's own records: {error}");
                None
            }
        }
    }

    /// Record one of the integrator's own records (`integrator.*`); false
    /// when it could not be recorded (said).
    fn record_own(store: Option<&PostgresStore>, record: &Value) -> bool {
        let Some(store) = store else {
            eprintln!("integrate: cannot record {record}: no store");
            return false;
        };
        match store.integrator_record(record) {
            Ok(_) => true,
            Err(error) => {
                eprintln!("integrate: cannot record {record}: {error}");
                false
            }
        }
    }

    /// Begin the drain a request asked for (once): `integrator.draining`
    /// names the task judgings in flight and the bound, counted from now.
    /// From then on no gate, owner judging or base warm starts.
    fn begin_drain(&self, store: Option<&PostgresStore>, bound_s: u64) {
        if self.draining() {
            return;
        }
        self.reap();
        let gates = self.gate_tasks();
        let owners = self
            .running
            .borrow()
            .iter()
            .filter(|gate| gate.kind().owner().is_some())
            .count();
        Self::record_own(
            store,
            &json!({
                "type": "integrator.draining", "gates": gates, "bound_s": bound_s,
            }),
        );
        *self.drain.borrow_mut() = Some(Drain {
            since: std::time::Instant::now(),
            bound_s,
        });
        println!(
            "integrate: draining: no gate starts any more; {} task gate{} and {owners} owner \
             judging{} run to their records and landings, then the integrator exits (at most \
             {bound_s} s)",
            gates.len(),
            if gates.len() == 1 { "" } else { "s" },
            if owners == 1 { "" } else { "s" },
        );
    }

    /// Whether the drain is over after a pass (`pass_ok`: it ran): no
    /// judging of this integrator runs and the pass left no landing to act
    /// on. Then `integrator.drained` is recorded, and the caller exits.
    fn drained(&self, store: Option<&PostgresStore>, pass_ok: bool) -> bool {
        if !self.draining() || !pass_ok || self.unlanded.get() {
            return false;
        }
        self.reap();
        if !self.running.borrow().is_empty() {
            return false;
        }
        let bound_s = self
            .drain
            .borrow()
            .as_ref()
            .map_or(0, |drain| drain.bound_s);
        if !Self::record_own(
            store,
            &json!({"type": "integrator.drained", "bound_s": bound_s}),
        ) {
            return false;
        }
        println!("integrate: drained: every gate it ran recorded and landed; exiting");
        true
    }

    /// Whether the drain has reached its bound at `now`.
    fn drain_expired(&self, now: std::time::Instant) -> bool {
        self.drain.borrow().as_ref().is_some_and(|drain| {
            now.saturating_duration_since(drain.since) >= Duration::from_secs(drain.bound_s)
        })
    }

    /// The drain's bound: the gates still running are halted (their
    /// process groups killed, as a gate past its time limit is, and their
    /// threads record nothing: [`gate::Halt`]), `integrator.drain_expired`
    /// names their tasks, and the caller exits. Gates in units of their own
    /// (gate v2 step 2) are no process of this one: a halt leaves them
    /// running, the record says so (`left_running`), and the integrator
    /// that starts next adopts them.
    fn expire_drain(&self, store: Option<&PostgresStore>) {
        self.reap();
        let gates = self.gate_tasks();
        for gate in self.running.borrow().iter() {
            gate.halt.halt();
        }
        let bound_s = self
            .drain
            .borrow()
            .as_ref()
            .map_or(0, |drain| drain.bound_s);
        let mut expired = json!({
            "type": "integrator.drain_expired", "gates": gates, "bound_s": bound_s,
        });
        if self.judge.units {
            expired["left_running"] = json!(true);
        }
        Self::record_own(store, &expired);
        println!(
            "integrate: the drain reached its bound of {bound_s} s: the gates of {} {}; exiting",
            if gates.is_empty() {
                "no task".to_string()
            } else {
                gates
                    .iter()
                    .map(|task| format!("task {task}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
            if self.judge.units {
                "keep running in their units, for the integrator that starts next to adopt"
            } else {
                "stopped, nothing recorded for them"
            }
        );
    }

    /// Run gates in units of their own (gate v2 step 2): a restart of the
    /// integrator no longer stops them.
    fn with_units(mut self, units: bool) -> Self {
        self.judge.units = units;
        self
    }

    fn with_host_env(
        mut self,
        owner_database_url: Option<String>,
        pg_passfile: Option<PathBuf>,
        host_load_env: crate::config::GateLoadEnv,
    ) -> Self {
        self.judge.owner_database_url = owner_database_url;
        self.judge.pg_passfile = pg_passfile;
        self.judge.host_load_env = host_load_env;
        self
    }

    /// Whether `task` waits for the controller (P22), saying so when it
    /// starts to. Base and controller come from one commit: a gate on a
    /// main past an owner's landing the controller does not have judges it
    /// with the old controller's scenarios and gate (task 259, 2026-11-11:
    /// base d31d6dba, controller 983509fc, check-e2e failing on both). The
    /// window is the owner's landing (`source.moved`, which moves main)
    /// until its deploy (which switches the controller): the task waits for
    /// the deploy, without limit. Task landings need no deploy and hold
    /// nothing: only the owner's latest landing is compared. The alert
    /// `controller_behind` (alerts/integrator.rs) says when the wait is no window.
    fn controller_behind(
        &self,
        store: &PostgresStore,
        mission: &Mission,
        task: &Task,
        source: &str,
        mirror: &Path,
        scenarios: &Path,
    ) -> Result<bool, String> {
        if controller_commit(scenarios).is_none() {
            return Ok(false);
        }
        let Some(landed) = store
            .source_owner_landed(source)
            .map_err(|error| error.to_string())?
        else {
            return Ok(false);
        };
        let lag = controller_behind(mirror, scenarios, &landed, |commit| {
            commit_now(store, mirror, commit).map_err(|error| error.to_string())
        })?;
        let controller = match lag {
            ControllerLag::No => return Ok(false),
            ControllerLag::Behind(controller) => controller,
            ControllerLag::Unknown(why) => {
                if self
                    .waiting
                    .borrow_mut()
                    .insert((task.id, Wait::ControllerUnknown))
                {
                    println!(
                        "integrate: mission {}: task {}: {why}: it is not compared with the \
                         owner's landing {} on {source}, and is judged",
                        mission.id,
                        task.id,
                        short_commit(&landed)
                    );
                }
                return Ok(false);
            }
        };
        if self
            .waiting
            .borrow_mut()
            .insert((task.id, Wait::Controller))
        {
            println!(
                "integrate: mission {}: task {} waits: the owner's landing {} on {source} is \
                 newer than the controller its scenarios come from ({}): it waits for the \
                 deploy that switches the controller",
                mission.id,
                task.id,
                short_commit(&landed),
                short_commit(&controller)
            );
        }
        Ok(true)
    }

    /// Whether `task` is held by the nightly's red on its source (gate v2
    /// step 5b), saying so when it starts to be: while the nightly's fact
    /// has a red ([`nightly_red`]), no task of the source is judged, so no
    /// task lands on it (one already accepted when the red appeared lands:
    /// its gate judged before the red was known). The owner's pushes are
    /// judged and land as before (`owner.rs`): a fix or a revert is one. A
    /// green or flaky nightly, the timer's or one run by hand after the
    /// fix, ends the red and the hold.
    fn nightly_holds(&self, mission: &Mission, task: &Task, source: &str) -> bool {
        let Some(red) = nightly_red(&self.judge.root, source) else {
            return false;
        };
        if self
            .waiting
            .borrow_mut()
            .insert((task.id, Wait::NightlyRed))
        {
            println!(
                "integrate: mission {}: task {} held: main of {source} is red since {} on the \
                 nightly ({}): task landings wait for a green or flaky nightly; the owner's \
                 pushes still land",
                mission.id,
                task.id,
                short_commit(&red.since),
                if red.failed.is_empty() {
                    "no scenario named".to_string()
                } else {
                    red.failed.join(", ")
                }
            );
        }
        true
    }

    /// Each task of `mission` the load-sensitive bound parked
    /// ([`Self::parked_task`]). Its cost: per parked task, every pass, one
    /// read of the task's pushed head and its fetch into the mirror
    /// (`sources::fetch_pushed_into`), as a judged task's pass costs; a
    /// parked task stays so until a person or a new push releases it, so
    /// the number of them is the owner's to keep small (rev-e N2).
    fn parked(
        &self,
        store: &PostgresStore,
        mission: &Mission,
        source: &str,
        mirror: &Path,
    ) -> Result<(), String> {
        for task in mission.parked() {
            self.parked_task(store, mission, task, source, mirror)?;
        }
        Ok(())
    }

    /// A task the load-sensitive bound parked: a new commit pushed on its
    /// branch releases it (`task.released`, by the integrator, naming both
    /// commits), so its next pass judges the new one; else it stays parked,
    /// said once. Its mission's other tasks are judged meanwhile
    /// ([`Mission::ready`] skips it).
    fn parked_task(
        &self,
        store: &PostgresStore,
        mission: &Mission,
        task: &Task,
        source: &str,
        mirror: &Path,
    ) -> Result<(), String> {
        let LoadSensitiveState::Parked {
            pushed: parked,
            scenarios,
        } = task
            .load_sensitive_state()
            .map_err(|error| format!("task {}: {error}", task.id))?
        else {
            return Ok(());
        };
        let pushed = sources::fetch_pushed_into(
            mirror,
            source,
            &task.agent_id,
            &integrator_ref(&task.agent_id),
        )
        .map_err(|error| error.to_string())?;
        if let Some(pushed) = pushed.as_deref().filter(|pushed| *pushed != parked) {
            record(
                store,
                &json!({"type": "task.released", "id": task.id, "by": "spawn-integrate",
                        "reason": format!("a new commit {pushed} was pushed (parked pushed commit: {parked})")}),
            )?;
            println!(
                "integrate: mission {}: task {} released: a new commit {} was pushed (parked pushed commit: {})",
                mission.id,
                task.id,
                short_commit(pushed),
                short_commit(parked)
            );
            self.wait_over(task.id);
            return Ok(());
        }
        if self.waiting.borrow_mut().insert((task.id, Wait::Parked)) {
            println!(
                "integrate: mission {}: task {} parked: its pushed commit {} was load-sensitive \
                 twice ({}); it is judged again on a new commit or a person's release (spawn \
                 task release --id {}); the mission's other tasks go on",
                mission.id,
                task.id,
                short_commit(parked),
                scenarios.join(", "),
                task.id
            );
        }
        Ok(())
    }

    /// Whether `task`'s gate backs off this pass ([`gate_wait`]), saying
    /// so when it starts to: the line is printed once, not on every pass
    /// it goes on waiting, like every other wait.
    fn backs_off(&self, mission: &Mission, task: &Task) -> Option<Said> {
        let (kind, line) = gate_wait(mission, task)?;
        if self.waiting.borrow_mut().insert((task.id, kind)) {
            println!("{line}");
            return Some(Said::Now);
        }
        Some(Said::Before)
    }

    /// `task` has a gate now: each of its waits is said again when it
    /// starts again.
    fn wait_over(&self, task: i64) {
        self.waiting
            .borrow_mut()
            .retain(|(waiting, _)| *waiting != task);
    }

    /// Whether `task`'s gate waits because main of `source` is red on a
    /// check and has not moved (`main` is the red one), said when it does.
    /// A gate runs as a probe in either of two cases: once
    /// [`Self::red_probe_ms`] has passed since the last red gate or probe on
    /// it (the interval backoff), or `candidate` — the SHA resolved from the
    /// task's pushed `spawn/<agent>` branch for this pass — is absent from
    /// `red.probed_candidates` (a fresh candidate for this red main, issue
    /// #373), which is the repair the red is waiting for and must not sit
    /// behind the hourly wait. `candidate` is the pushed head the gate will
    /// judge, not the board's `Task.candidate` column (null until an accepted
    /// verdict). The probe is judged under
    /// `SPAWN_GATE_RED_UNSOLVED` diff semantics (see
    /// [`Judge::judge_pushed_using`]); its `source.main_probe` record names
    /// the candidate and the store appends it to the ledger, so the same
    /// SHA's next probe is back on the interval. Nothing is written here:
    /// the probe's record is written when its gate starts
    /// ([`Self::start_judging`]), so a ready task that gets no gate this
    /// pass (another on its source, no gate free, no CPU room) spends no
    /// probe, and the store takes one probe per interval per source, so two
    /// missions on it never both probe. A main that moved is judged as
    /// usual (with the red check run on its base first).
    fn red_holds(
        &self,
        mission: &Mission,
        source: &str,
        main: &str,
        task: &Task,
        candidate: Option<&str>,
    ) -> RedHold {
        let Some(red) = mission.red.as_ref().filter(|red| red.main == main) else {
            return RedHold::No;
        };
        // The database's clock, as the red's times are its own.
        let Some(now) = mission.now_ms else {
            return RedHold::No;
        };
        // Issue #373: a candidate SHA this red main's ledger has never
        // probed bypasses the interval once. A pass with no resolvable
        // pushed head (no branch yet, read failure) keeps interval-only
        // behavior, as does a SHA already in the ledger.
        let fresh_candidate = candidate.is_some_and(|candidate| {
            !red.probed_candidates
                .iter()
                .any(|probed| probed == candidate)
        });
        let last = red
            .probed_ms
            .map_or(red.latest_ms, |probed| probed.max(red.latest_ms));
        if fresh_candidate || now.saturating_sub(last) >= self.red_probe_ms {
            return RedHold::Probe {
                scenario: red.scenario.clone(),
            };
        }
        if self.waiting.borrow_mut().insert((task.id, Wait::Red)) {
            println!(
                "integrate: mission {}: main of {source} ({}) is red on {} for {}; task {} \
                 waits until main moves (or the next probe){}",
                mission.id,
                main.get(..12).unwrap_or(main),
                red.scenario,
                red_for(now.saturating_sub(red.since_ms)),
                task.id,
                candidate
                    .map(|candidate| format!(
                        "; candidate {} was already probed on this red main",
                        candidate.get(..12).unwrap_or(candidate)
                    ))
                    .unwrap_or_default()
            );
        }
        RedHold::Held
    }

    /// Resolve the candidate SHA the gate will judge for a red matching
    /// main and decide the red hold (issue #373). The SHA is the head of
    /// the task's pushed `spawn/<agent>` branch, which is what the gate
    /// resolves and judges; the board's `Task.candidate` column is null
    /// before the first accepted verdict (the `task.reported` fold stores
    /// the checkpoint only in the event), so it cannot identify a first
    /// probe. Returns `(probe scenario, candidate SHA)`; `Err(())` is
    /// [`RedHold::Held`] or a candidate that failed the same report/checkpoint
    /// freshness checks [`Judge::pushed_candidate`] applies: the caller
    /// skips this task this pass and no probe is spent.
    ///
    /// Codex High CR R3 P1: the fetched SHA is validated by
    /// [`validate_pushed_freshness`] BEFORE it becomes `Ready.candidate`
    /// (and thus the `source.main_probe`/ledger identity and the judge's
    /// pinned branch). The R2 pin path skipped `pushed_candidate` entirely,
    /// so a task reporting newer commit B while the remote branch still
    /// pointed at older A could spend A, judge A and land A under B's
    /// report. A stale/mismatched push first gets the same guarded issue-#8
    /// recovery [`recover_stale_candidate`] the judge's unpinned path runs:
    /// if the recorded checkpoint B is republished and re-validates Fresh,
    /// B is the pin and probe candidate; only an unrecoverable stale head
    /// is recorded exactly as the judge's stale arm does and the task is
    /// skipped. A missing branch or a read failure falls back to no
    /// candidate, i.e. the legacy interval-only probe whose unpinned judge
    /// path owns the `PUSH_WAIT` retry and full validation.
    fn red_probe_decision(
        &self,
        store: &PostgresStore,
        mission: &Mission,
        source: &str,
        main: &str,
        task: &Task,
        mirror: &Path,
    ) -> Result<(Option<String>, Option<String>), ()> {
        let pushed_candidate = if mission.red.as_ref().is_some_and(|red| red.main == main) {
            match sources::fetch_pushed_into(
                mirror,
                source,
                &task.agent_id,
                &integrator_ref(&task.agent_id),
            ) {
                Ok(Some(sha)) => {
                    match validate_pushed_freshness(store, mirror, task, Some(&sha)) {
                        Ok(Freshness::Fresh(validated)) => Some(validated),
                        Ok(Freshness::Stale(initial_reason)) => {
                            // Codex High CR R4 P1: the stale head may be the
                            // issue-#8 lost push of the agent's recorded
                            // checkpoint (the pusher died after recording B
                            // while the branch stays at older A). Run the
                            // exact guarded recovery the judge's unpinned
                            // path uses; a recovered Fresh B is spent and
                            // pinned in this same pass. The outcome handling
                            // (including issue #466's Nothing/Err accounting)
                            // lives in [`stale_recovery_decision`] so the
                            // initial-reason contract is directly testable.
                            let recovery = recover_stale_candidate(store, mirror, source, task);
                            match stale_recovery_decision(
                                store,
                                main,
                                task,
                                mission.id,
                                &initial_reason,
                                recovery,
                            ) {
                                Ok(validated) => Some(validated),
                                Err(()) => return Err(()),
                            }
                        }
                        // `Some(sha)` input cannot yield Nothing; keep the
                        // fetched SHA on the defensive arm.
                        Ok(Freshness::Nothing) => Some(sha),
                        Err(error) => {
                            eprintln!(
                                "integrate: mission {}: validate task {} pushed candidate: {error}",
                                mission.id, task.id
                            );
                            return Err(());
                        }
                    }
                }
                Ok(None) => None,
                Err(error) => {
                    eprintln!(
                        "integrate: mission {}: read task {} pushed candidate: {error}",
                        mission.id, task.id
                    );
                    None
                }
            }
        } else {
            None
        };
        let probe = match self.red_holds(mission, source, main, task, pushed_candidate.as_deref()) {
            RedHold::Held => return Err(()),
            RedHold::No => None,
            RedHold::Probe { scenario } => Some(scenario),
        };
        Ok((probe, pushed_candidate))
    }

    /// This integrator with the host's cores shared among its gates.
    fn with_cpu(mut self, cpu: gate::Cpu) -> Self {
        self.cpu = Some(cpu);
        self
    }

    /// This integrator warming the base cache after each landing, its logs
    /// and pid file in `dir`; a warm a predecessor left there is stopped
    /// first ([`warm::Warms::take_over`]), and the warm it cut off is warmed
    /// again for its source's main at the first passes ([`Self::poll_warm`]).
    /// Never on a control plane that judges no gate here
    /// ([`remote::Route::judges_here`], AR-5C §3.1 item 3): a warm is a
    /// gate's build, so its routing is set first ([`Self::with_nodes_from_env`]);
    /// there a predecessor's warm is still stopped, and nothing warms again.
    fn with_warm(self, dir: PathBuf) -> Self {
        let mut warms = warm::Warms::new(self.judge.gate.clone(), self.judge.gate_env.clone(), dir);
        // A predecessor's warm is stopped whatever this integrator does:
        // one that judges nothing here never warms it again either.
        warms.take_over();
        if !self.judge.remote.judges_here() {
            println!("integrate: no gate is judged on this host: no base warm after a landing");
            return self;
        }
        *self.warms.borrow_mut() = Some(warms);
        self
    }

    /// What this integrator does with spawn-node v1, from the environment:
    /// the primary path ([`Self::with_remote_primary_from_env`]).
    fn with_nodes_from_env(self) -> Self {
        self.with_remote_primary_from(crate::config::env_value)
    }

    /// This integrator judging the candidates' gates on spawn-node v1 first
    /// when `SPAWN_GATE_REMOTE` (in `lookup`) is `node` or `node-required`
    /// ([`remote::primary_settings`]). Unset, empty or `local` changes
    /// nothing. A setting refused (a value not known, a directory missing
    /// or relative, M3b not one the mode takes) is said; only under a value
    /// that reads as `node` do the gates stay on this host. Anything else,
    /// `node-required` or a value not known, refuses every judging
    /// ([`remote::Route::Refused`], AR-5C §3.1 item 4: a thin control plane
    /// never falls back to judging here because a setting is wrong).
    fn with_remote_primary_from(mut self, lookup: impl Fn(&str) -> Option<String>) -> Self {
        match remote::primary_settings(&lookup) {
            Ok(Some(settings)) => {
                println!(
                    "integrate: the candidates' gates are judged on spawn-node v1 first ({}), \
                     a lease awaited {} s; {}",
                    if settings.believe_reject {
                        "M3b: a node's acceptance or rejection is believed"
                    } else {
                        "M3a: a node's acceptance is believed"
                    },
                    settings.queue_wait.as_secs(),
                    match settings.fallback {
                        remote::Fallback::FallbackLocal => "what no node judges is judged here",
                        remote::Fallback::RemoteRequired => {
                            "what no node judges is refused (node-required)"
                        }
                    }
                );
                let work = self.judge.root.join(".remote-node");
                self.with_remote_primary(settings, work)
            }
            Ok(None) => self,
            Err(error) => {
                if let Ok(Some(remote::Fallback::FallbackLocal)) = remote::gate_remote(&lookup) {
                    eprintln!("integrate: {error}; every gate is judged on this host");
                } else {
                    eprintln!(
                        "integrate: {error}; no gate is judged on this host, every judging is \
                         refused"
                    );
                    self.judge.remote = remote::Route::Refused(error);
                }
                self
            }
        }
    }

    /// This integrator judging the candidates' gates on spawn-node v1 first
    /// ([`remote::Primary`]), its snapshots in `work`.
    fn with_remote_primary(mut self, settings: remote::PrimarySettings, work: PathBuf) -> Self {
        remote::remove_tree(&work);
        self.judge.remote = remote::Route::Nodes(Arc::new(remote::Primary::new(settings, work)));
        self
    }

    /// The nodes' level-triggered sweep (`spawn_node_sweep`: leases past
    /// their time wait for a result, then are fenced; silent nodes are
    /// recorded lost), once a pass; never an error of the pass.
    fn sweep_nodes(store: &PostgresStore) {
        remote::sync_failover_policy_from_env(store);
        match remote::sweep(store) {
            Ok(swept) if swept.waiting + swept.fenced + swept.lost > 0 => println!(
                "integrate: nodes swept: {} lease(s) waiting for a result, {} fenced, {} \
                 node(s) lost",
                swept.waiting, swept.fenced, swept.lost
            ),
            Ok(_) => {}
            Err(error) => eprintln!("integrate: the nodes' sweep: {error}"),
        }
    }

    /// Main of `source` is `commit` now: warm it for the gates that judge
    /// with `scenarios`, at the pass's end ([`Self::poll_warm`]).
    fn want_warm(&self, source: &str, commit: &str, scenarios: &Path) {
        if let Some(warms) = self.warms.borrow_mut().as_mut() {
            warms.want(warm::Want {
                source: source.to_string(),
                commit: commit.to_string(),
                scenarios: scenarios.to_path_buf(),
            });
        }
    }

    /// The pass's warm, after its gates were given out: started when the
    /// source's mirror has the commit. The mirror is fetched only while no
    /// gate of that source uses it; otherwise a later pass starts it.
    ///
    /// A warm a predecessor's restart cut off ([`warm::Warms::want_lost`])
    /// is wanted again in a pass whose steps went through (`stepped`: its
    /// halts are applied), for its source's main as it is now, and only
    /// while a mission on that source is not halted: a source whose
    /// missions are all halted is warmed for no gate.
    fn poll_warm(&self, store: &PostgresStore, stepped: bool) {
        // The judgings' landings since the last pass, in order: the last
        // one is the source's main now.
        let landed: Vec<warm::Want> = self
            .judge
            .landed
            .lock()
            .map(|mut landed| landed.drain(..).collect())
            .unwrap_or_default();
        // A drain starts no warm: the next integrator's gates warm their
        // base themselves.
        if self.draining() {
            return;
        }
        let mut warms = self.warms.borrow_mut();
        let Some(warms) = warms.as_mut() else {
            return;
        };
        for want in landed {
            warms.want(want);
        }
        if let Some(source) = warms.lost_source().map(str::to_string)
            && stepped
        {
            match store
                .gated_missions()
                .map_err(|error| error.to_string())
                .and_then(parse_gated_missions)
            {
                Ok(missions) => {
                    let live = missions.iter().any(|mission| {
                        mission.halted.is_none() && mission.source.as_deref() == Some(&source)
                    });
                    warms.want_lost(live, &|source: &str| {
                        source_head(source).map(|(_, commit)| commit)
                    });
                }
                Err(error) => eprintln!(
                    "integrate: the base warm a previous integrator's restart cut off on \
                     {source} waits: {error}"
                ),
            }
        }
        let root = self.judge.root.clone();
        let busy = |source: &str| {
            self.running
                .borrow()
                .iter()
                .any(|gate| gate.source == source)
        };
        warms.poll(&|want: &warm::Want| {
            let mirror = sources::ensure_mirror(&root, Some(&want.source)).ok()?;
            let has = |mirror: &Path| {
                git(&[
                    "--git-dir",
                    &mirror.to_string_lossy(),
                    "cat-file",
                    "-e",
                    &format!("{}^{{commit}}", want.commit),
                ])
                .is_ok()
            };
            if has(&mirror) {
                return Some(mirror);
            }
            if busy(&want.source) || sources::refresh(&mirror, &want.source).is_err() {
                return None;
            }
            has(&mirror).then_some(mirror)
        });
    }

    fn pass(&self) -> Result<(), String> {
        self.unlanded.set(false);
        self.reap();
        // The lock is kept for the process's life, idle or not (objective
        // 221): a second integrator never gets a pass this one leaves idle.
        let Some(store) = self.lock_store()? else {
            return Ok(());
        };
        let pass = self.pass_on(&store);
        // A pass that failed may have lost the connection: read once
        // whether it still holds the lock, and keep it if so; else the next
        // pass asks for the lock on a new connection.
        if pass.is_err() && !store.integrator_holds_lock().unwrap_or(false) {
            self.held.borrow_mut().take();
        }
        pass
    }

    /// Join the judgings that ended. Their records are in the log already;
    /// a thread that panicked recorded nothing, so its task is judged again.
    fn reap(&self) {
        let finished: Vec<Running> = {
            let mut running = self.running.borrow_mut();
            let (finished, still) = running
                .drain(..)
                .partition(|gate: &Running| gate.handle.is_finished());
            *running = still;
            finished
        };
        for gate in finished {
            self.join(gate);
        }
    }

    /// Wait for every judging in flight (`--once`, and tests).
    fn settle(&self) {
        let running: Vec<Running> = self.running.borrow_mut().drain(..).collect();
        for gate in running {
            self.join(gate);
        }
    }

    fn join(&self, gate: Running) {
        // The mission's next task waits for a gate from now.
        let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
        self.last_judged.borrow_mut().insert(gate.mission, now);
        let kind = gate.kind();
        if gate.handle.join().is_err() {
            match kind {
                RunningKind::Owner(request) => eprintln!(
                    "integrate: the owner judging of request {request} on {} panicked; it is \
                     judged again",
                    gate.source
                ),
                RunningKind::Task(task) => eprintln!(
                    "integrate: mission {}: the judging of task {task} panicked; it is judged again",
                    gate.mission
                ),
            }
        }
    }

    /// Whether a judging in flight keeps `mission` from the mirror this
    /// pass: its own, or one on its source.
    fn busy(&self, mission: &Mission) -> bool {
        self.running.borrow().iter().any(|gate| {
            gate.mission == mission.id || mission.source.as_deref() == Some(gate.source.as_str())
        })
    }

    /// One pass over every gated mission, holding the integrator's lock.
    fn pass_on(&self, store: &Arc<PostgresStore>) -> Result<(), String> {
        self.unlanded.set(false);
        // A hold past its bound ends by its record, before any mission's
        // step: nothing lands on its source until then.
        expire_holds(store)?;
        self.stop_withdrawn(store);
        // Step 0: the owner's landings, applied before any mission's step
        // reads its source's main, so no baseline check sees a main the
        // owner moved without its record. A source whose request is still
        // pending has its halts by baseline held this pass. Never under a
        // judging of the source (design-owner-push-between-gates.md, D1): a
        // request on a source with a judging in flight waits for the pass
        // after it, so no owner's landing moves main under a gate.
        let busy: std::collections::HashSet<String> = self
            .running
            .borrow()
            .iter()
            .map(|gate| gate.source.clone())
            .collect();
        let mut owner_moved = Vec::new();
        let mut owner_judge = Vec::new();
        let mut urgent = Vec::new();
        let pending = owner::apply_pending(
            store,
            &mut owner_moved,
            &busy,
            &mut self.owner.borrow_mut(),
            &mut owner_judge,
            &mut urgent,
        )?;
        self.stop_for(&urgent);
        // The primary path's jobs a predecessor queued and nobody waits for
        // any more, taken back before this integrator's first judging.
        if !matches!(self.judge.remote, remote::Route::Here) && !self.remote_reclaimed.replace(true)
        {
            remote::Primary::reclaim_orphans(store);
        }
        let steps = self.steps(store, &pending, &owner_moved, owner_judge);
        let mut sync_lines = Vec::new();
        self.reads.borrow_mut().sync_main(store, &mut sync_lines);
        for line in sync_lines {
            println!("{line}");
        }
        let upkeep = self.reads.borrow_mut().upkeep_due(store);
        if upkeep && let Some(read_map) = self.feature_sync {
            crate::feature_sync::sync(store);
            crate::objectives::frontier::plan_due(store, None, read_map);
        }
        self.poll_warm(store, steps.is_ok());
        Self::sweep_nodes(store);
        // Self-heal degraded nodes on the integrator's cadence as well as the
        // spawn loop's: a build/spec change or a healthy cooldown clears
        // `degraded` in the ledger and records `node.auto_undegraded`, which
        // is also one of the repair signals an abort-halted mission waits for.
        match store.node_auto_undegrade(integrate_node_degraded_cooldown_ms()) {
            Ok(value) => {
                if let Some(recovered) = value.get("recovered").and_then(Value::as_array) {
                    for node in recovered {
                        let name = node.get("name").and_then(Value::as_str).unwrap_or("?");
                        let reason = node.get("reason").and_then(Value::as_str).unwrap_or("?");
                        println!(
                            "integrate: node {name} auto-undegraded ({reason}); it is schedulable again"
                        );
                    }
                }
            }
            Err(error) => eprintln!("integrate: node auto-undegrade: {error}"),
        }
        if upkeep {
            crate::agent_jobs::collect_from_env(store, &self.judge.root);
            crate::agent_jobs::recovery::step_from_env(store, &self.judge.root);
            crate::remote_redispatch::redispatch_revisions_from_env(
                store,
                &self.judge.root,
                &mut self.redispatch.borrow_mut(),
            );
            crate::agent_jobs::reconcile_dead_letter_alerts(store);
        } else {
            // Queue deadlines and scheduled recovery timers can expire without a log append.
            crate::agent_jobs::recovery::step_from_env(store, &self.judge.root);
            crate::agent_jobs::queue_admission_watch(store);
        }
        steps
    }

    /// Stop the owner judgings in flight whose request its owner withdrew
    /// (`spawn mission push --withdraw`, [`owner::withdraw`]), each once:
    /// its gate is killed, as a task's is for an urgent landing, and its
    /// thread finds the request ended and discards what it judged
    /// ([`owner::Judged::Ended`]); the pass that reaps it goes on with its
    /// source. One it could not ask about is asked again next pass: its
    /// gate runs on, and its result is discarded all the same.
    fn stop_withdrawn(&self, store: &PostgresStore) {
        for gate in self.running.borrow().iter() {
            let RunningKind::Owner(request) = gate.kind() else {
                continue;
            };
            if !gate.handle.is_finished()
                && owner::ended(store, request).ok().flatten().as_deref() == Some(owner::WITHDRAWN)
                && gate.stop.stop(request, None)
            {
                println!(
                    "integrate: the owner withdrew request {request} on {}: its owner judging is \
                     stopped",
                    gate.source
                );
            }
        }
    }

    /// Stop the task judgings in flight on the sources of `urgent` (the
    /// owner's urgent requests step 0 found waiting, D2), each once: its
    /// gate is killed, and it records itself discarded by the request
    /// ([`Stop`]). An owner judging is never stopped for one.
    fn stop_for(&self, urgent: &[owner::Request]) {
        for request in urgent {
            for gate in self.running.borrow().iter() {
                if gate.source == request.source
                    && let RunningKind::Task(task) = gate.kind()
                    && gate.stop.stop(request.id, request.reason.clone())
                {
                    println!(
                        "integrate: the owner's urgent landing of {} on {} (request {}) stops the \
                         judging of task {} (mission {}): discarded, judged again on the new main",
                        request.commit, request.source, request.id, task, gate.mission
                    );
                }
            }
        }
    }

    /// Every mission's step, after the holds past their bound and step 0:
    /// `pending` names the sources with an owner's landing still pending
    /// (each with its oldest request), whose missions do not halt by
    /// baseline this pass.
    fn steps(
        &self,
        store: &Arc<PostgresStore>,
        pending: &std::collections::HashMap<String, i64>,
        owner_moved: &[(String, String)],
        owner_judge: Vec<owner::Request>,
    ) -> Result<(), String> {
        let mut cache = self.reads.borrow_mut();
        let (missions, fresh) = cache.missions(store)?;
        // Watchdog-1204 f2/f3: prune the process-local silent-repeat ledger
        // for tasks absent from the live gated projection (landed, aborted,
        // cancelled or otherwise gone). Episodes still reset themselves on
        // success, a terminal cap abort and a main-move stale outcome.
        let live_tasks: std::collections::HashSet<i64> = missions
            .iter()
            .flat_map(|mission| mission.tasks.iter().map(|task| task.id))
            .collect();
        self.silent_repeats.prune(&live_tasks);
        // The judgings an earlier integrator left: their gates are taken
        // over before any mission's step, so none is judged again (D5).
        self.adopt(store, missions);
        // The owner's landings of step 0 are warmed for the scenarios of
        // the first mission on their source that is not halted.
        for (source, to) in owner_moved {
            if let Some(mission) = missions.iter().find(|mission| {
                mission.halted.is_none() && mission.source.as_deref() == Some(source.as_str())
            }) {
                self.want_warm(source, to, &pinned(Path::new(&mission.gate)));
            }
        }
        // Every mission gets its step in every pass: halts, budgets,
        // landings and objective assignments never wait for another
        // mission's gate. A landing moves its source's main and the
        // baselines of the missions on it, so the rest of that source waits
        // for the next pass, which reads everything again; other sources go
        // on.
        let mut moved = std::collections::HashSet::new();
        let mut ready = Vec::new();
        for mission in missions {
            let source = mission.source.clone();
            // A task to land that this pass does not land for good (not
            // visited, landed or gone stale so the source moved, or an
            // error) is left for the next pass: a drain waits for it.
            let landing = mission.halted.is_none() && mission.landing().is_some();
            if source.as_ref().is_some_and(|source| moved.contains(source)) {
                if landing {
                    self.unlanded.set(true);
                }
                continue;
            }
            match self.mission(store, missions, mission, pending, &mut ready, fresh) {
                Ok(true) => {
                    if landing {
                        self.unlanded.set(true);
                    }
                    if let Some(source) = source {
                        moved.insert(source);
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    if landing {
                        self.unlanded.set(true);
                    }
                    eprintln!("integrate: mission {}: {error}", mission.id);
                }
            }
        }
        ready.retain(|candidate: &Ready| !moved.contains(&candidate.source));
        let at_once = gates_at_once(
            missions.iter().filter_map(|mission| {
                let source = mission.source.clone()?;
                Some((
                    source,
                    self.shares_server_here(&pinned(Path::new(&mission.gate))),
                ))
            }),
            self.gates,
        );
        // The gated owner's requests first (design-owner-push-between-gates.md):
        // each takes its source's slot ahead of the source's ready tasks, never
        // a running judging's, within the same caps. Not on a source a task
        // landed on this pass: its main moved, and the next pass reads it.
        // A drain starts no judging: the ready tasks and the gated owner's
        // requests wait for the next integrator.
        if self.draining() {
            return Ok(());
        }
        for request in owner_judge {
            if !moved.contains(&request.source) {
                self.start_owner(store, missions, request, at_once);
            }
        }
        self.start_ready(store, ready, at_once);
        Ok(())
    }

    /// Take over the judgings an earlier integrator left (gate v2 step 2,
    /// design-gate-survives-restart.md D5): every judging directory no
    /// judging of this integrator owns. One whose gate has a runner
    /// (`runner.json`) is adopted: a judging thread of its own, which waits
    /// for that gate instead of starting one (still running, done, or gone
    /// without its status: abandoned), and records as any judging does; it
    /// holds its slot until it ends, whatever `--gates` says now. One with
    /// no gate (its integrator stopped before or after it), one whose task
    /// no longer waits for it at that revision, an owner's judging (judged
    /// again from its request), and one this integrator cannot read are
    /// abandoned: their units stopped, their directories removed.
    fn adopt(&self, store: &Arc<PostgresStore>, missions: &[Mission]) {
        let owned: std::collections::HashSet<String> = self
            .running
            .borrow()
            .iter()
            .map(|gate| gate.judging.clone())
            .collect();
        for left in judging::left(&self.judge.root, &owned) {
            let id = left.judging.id().to_string();
            // A control plane that judges no gate here adopts none: the left
            // gate is stopped, and its task judged again on a node (AR-5C
            // §3.2 item 5).
            if left.gate.is_some() && !self.judge.remote.judges_here() {
                println!(
                    "integrate: judging {id} left by an earlier integrator: no gate is judged on \
                     this host; its gate is stopped"
                );
                left.judging.abandon();
                continue;
            }
            match Self::adoption(missions, &left) {
                Ok(Some(adopted)) => {
                    // Watchdog-1204 item 3: the ready loop honors the
                    // recorded room/host-fault backoff via `backs_off`, but
                    // adoption re-attached a leftover judging with no due
                    // check at all. A restart/deploy (the measured loops
                    // ended only at a restart) therefore re-ran a task whose
                    // `due_ms` was still an hour out, producing records
                    // 60-90 s apart carrying `backoff_ms 3600000`. Apply
                    // the same guard here: stop the leftover gate, drop its
                    // directory, and leave the task to the fold-backed due
                    // time; a later pass judges it when due.
                    if self.backs_off(&adopted.mission, &adopted.task).is_some() {
                        println!(
                            "integrate: judging {id} left by an earlier integrator: task {} is \
                             inside its recorded backoff; the leftover gate is stopped and the \
                             task waits for its due time",
                            adopted.task.id
                        );
                        left.judging.abandon();
                        continue;
                    }
                    if let Err(error) = self.start_adopted(store, left, adopted) {
                        eprintln!("integrate: adopt judging {id}: {error}");
                    }
                }
                Ok(None) => left.judging.abandon(),
                Err(why) => {
                    println!("integrate: judging {id} left by an earlier integrator: {why}");
                    left.judging.abandon();
                }
            }
        }
    }

    /// What adopting `left` takes, `None` when it has no gate to adopt (its
    /// task, untouched, is judged as any other), or why it is not adopted.
    fn adoption(missions: &[Mission], left: &judging::Left) -> Result<Option<Adoption>, String> {
        let Some(gate) = &left.gate else {
            return Ok(None);
        };
        let described = left
            .described
            .as_ref()
            .ok_or("its judging.json cannot be read; its gate is stopped")?;
        let version = described["version"].as_u64();
        if version != Some(judging::VERSION) {
            return Err(format!(
                "its judging.json is version {version:?}, this integrator reads {}; its gate is \
                 stopped",
                judging::VERSION
            ));
        }
        if described["kind"] != "task" {
            return Err(
                "an owner's judging is judged again from its request; its gate is stopped"
                    .to_string(),
            );
        }
        let field = |name: &str| {
            described[name].as_str().map(str::to_string).ok_or(format!(
                "its judging.json names no {name}; its gate is stopped"
            ))
        };
        let number = |name: &str| {
            described[name].as_i64().ok_or(format!(
                "its judging.json names no {name}; its gate is stopped"
            ))
        };
        let (mission_id, task_id) = (number("mission")?, number("task")?);
        let Some(mission) = missions.iter().find(|mission| mission.id == mission_id) else {
            return Err(format!("mission {mission_id} is gone; its gate is stopped"));
        };
        let revision = number("revision")?;
        let Some(task) = mission.tasks.iter().find(|task| {
            task.id == task_id
                && task.state == TaskState::Reported
                && i64::from(task.revisions) == revision
        }) else {
            return Err(format!(
                "task {task_id} no longer waits for this judging (revision {revision}); its gate \
                 is stopped"
            ));
        };
        let started_ms = gate::UnitRun::read(gate).map_or_else(now_ms, |run| run.started_ms);
        let mut gated = mission.clone();
        gated.gate = field("scenarios")?;
        gated.scenarios_now = serde_json::from_value(described["scenario_names"].clone())
            .ok()
            .flatten();
        Ok(Some(Adoption {
            mission: gated,
            task: task.clone(),
            source: field("source")?,
            main: field("base")?,
            count: u32::try_from(number("count")?).unwrap_or(0),
            shares_server: described["shares_server"].as_bool().unwrap_or(true),
            jobs: described["jobs"]
                .as_u64()
                .and_then(|jobs| usize::try_from(jobs).ok()),
            gate: gate.clone(),
            adopted: Adopted {
                candidate: field("candidate")?,
                branch: field("branch")?,
                started_ms,
            },
        }))
    }

    /// Start the judging thread of an adopted judging, as
    /// [`Self::start_judging`] does for a new one.
    fn start_adopted(
        &self,
        store: &Arc<PostgresStore>,
        left: judging::Left,
        adoption: Adoption,
    ) -> Result<(), String> {
        let Adoption {
            mission,
            task,
            source,
            main,
            count,
            shares_server,
            jobs,
            gate,
            adopted,
        } = adoption;
        let mirror = sources::ensure_mirror(&self.judge.root, Some(&source))
            .map_err(|error| error.to_string())?;
        let mut judge = self.judge.clone();
        let stop = Arc::new(Stop::default());
        judge.stop = Some(Arc::clone(&stop));
        judge.adopted = Some(adopted);
        let (task_id, mission_id) = (task.id, mission.id);
        let judging = left.judging;
        let judging_id = judging.id().to_string();
        let (store, source_owned) = (Arc::clone(store), source.clone());
        let halt = Arc::new(gate::Halt::default());
        let thread_halt = Arc::clone(&halt);
        let silent_repeats = Arc::clone(&self.silent_repeats);
        let host_backoff = self.judge.host.backoff;
        let host_cap = self.judge.host.cap;
        let handle = std::thread::Builder::new()
            .name(format!("gate-{task_id}"))
            .spawn(move || {
                gate::halt_with(thread_halt);
                if let Some(stop) = &judge.stop {
                    gate::stop_with(Arc::clone(&stop.flag));
                }
                judging.run_adopted(gate, || {
                    judged_or_aborted(
                        &store,
                        &task,
                        &main,
                        mission_id,
                        &silent_repeats,
                        host_backoff,
                        host_cap,
                        count,
                        mission.scenarios_now.as_deref().unwrap_or_default(),
                        || {
                            judge.judge(
                                &store,
                                &mirror,
                                &source_owned,
                                &main,
                                &mission,
                                count,
                                &task,
                                jobs,
                                // An adopted judging has no selection-resolved
                                // SHA to pin: keep the judge's own freshness
                                // resolution of the pushed head.
                                None,
                            )
                        },
                    );
                });
            })
            .map_err(|error| format!("start the adopted judging of task {task_id}: {error}"))?;
        println!(
            "integrate: mission {mission_id}: adopted the judging of task {task_id} ({judging_id}) \
             an earlier integrator left: its gate is not started again"
        );
        self.running.borrow_mut().push(Running {
            mission: mission_id,
            source,
            task: task_id,
            shares_server,
            jobs: jobs.unwrap_or(0),
            owner: None,
            stop,
            halt,
            judging: judging_id,
            handle,
        });
        Ok(())
    }

    /// Whether a gate of `gate` (a mission's gate directory) shares this
    /// host's test server: it needs a test database, the gates here run on
    /// the shared server, and this host judges gates at all (a control
    /// plane that judges none, AR-5C §3.1, gives its gates to nodes, whose
    /// servers are their own).
    fn shares_server_here(&self, gate: &Path) -> bool {
        self.judge.remote.judges_here()
            && needs_test_database(gate)
            && gate::on_shared_server(&self.judge.gate_env)
    }

    /// This host's cores as the gates' budget: none on a control plane
    /// that judges no gate here (its gates spend a node's cores).
    fn cpu_here(&self) -> Option<&gate::Cpu> {
        self.cpu
            .as_ref()
            .filter(|_| self.judge.remote.judges_here())
    }

    /// Whether an owner judging fits the caps now: its jobs
    /// ([`gate::Cpu::jobs_for`], None when the cores are not shared), or
    /// what it waits for, `running` being the judgings on the shared test
    /// server.
    fn room_for_owner(
        &self,
        shares_server: bool,
        running: usize,
        at_once: usize,
    ) -> Result<Option<usize>, String> {
        if waits_for_gate(shares_server, running, self.gates) {
            return Err(format!("a gate ({running} of {} running)", self.gates));
        }
        let Some(cpu) = self.cpu_here() else {
            return Ok(None);
        };
        let jobs = cpu.jobs_for(shares_server, at_once);
        let busy: usize = self.running.borrow().iter().map(|gate| gate.jobs).sum();
        if !cpu.fits(busy, jobs) {
            return Err(format!(
                "CPU room: its gate's {jobs} jobs and the running gates' {busy}"
            ));
        }
        Ok(Some(jobs))
    }

    /// Start the owner judging of `request` (a gated owner's request step 0
    /// handed over) when its source has no judging in flight and the caps
    /// leave room, judged with the scenarios of the first mission on its
    /// source that is not halted. Otherwise it stays pending, for a later
    /// pass.
    #[allow(clippy::too_many_lines)]
    fn start_owner(
        &self,
        store: &Arc<PostgresStore>,
        missions: &[Mission],
        request: owner::Request,
        at_once: usize,
    ) {
        let said = format!(
            "integrate: the owner's landing of {} on {} (request {})",
            request.commit, request.source, request.id
        );
        if self
            .running
            .borrow()
            .iter()
            .any(|gate| gate.source == request.source)
        {
            return;
        }
        let Some(mission) = missions.iter().find(|mission| {
            mission.halted.is_none() && mission.source.as_deref() == Some(request.source.as_str())
        }) else {
            if self.owner.borrow_mut().said.insert(request.id) {
                println!("{said} waits: no mission on its source that is not halted judges it");
            }
            return;
        };
        let mut gated = mission.clone();
        gated.gate = pinned(Path::new(&mission.gate))
            .to_string_lossy()
            .into_owned();
        let shares_server = self.shares_server_here(Path::new(&gated.gate));
        let running = self
            .running
            .borrow()
            .iter()
            .filter(|gate| gate.shares_server)
            .count();
        let jobs = match self.room_for_owner(shares_server, running, at_once) {
            Ok(jobs) => jobs,
            Err(wait) => {
                if self.owner.borrow_mut().said.insert(request.id) {
                    println!("{said} waits for {wait}");
                }
                return;
            }
        };
        let mirror = match sources::ensure_mirror(&self.judge.root, Some(&request.source)) {
            Ok(mirror) => mirror,
            Err(error) => {
                eprintln!("{said}: {error}");
                return;
            }
        };
        self.owner.borrow_mut().said.remove(&request.id);
        let judge = self.judge.clone();
        let backoff = Arc::clone(&self.owner.borrow().backoff);
        let (store, source, id, mission_id, reason) = (
            Arc::clone(store),
            request.source.clone(),
            request.id,
            mission.id,
            request.reason.clone(),
        );
        let judging = match judging::Judging::create(
            &self.judge.root,
            &json!({"kind": "owner", "mission": mission_id, "request": id, "source": source,
                    "shares_server": shares_server, "jobs": jobs,
                    "gate": pinned(&resolve_gate_script(&self.judge.gate, Path::new(&gated.gate))), "scenarios": gated.gate}),
            self.judge.units,
        ) {
            Ok(judging) => judging,
            Err(error) => {
                eprintln!("integrate: start the owner judging of request {id}: {error}");
                return;
            }
        };
        let halt = Arc::new(gate::Halt::default());
        let thread_halt = Arc::clone(&halt);
        // Its stop, for its owner's withdrawal ([`Self::stop_withdrawn`]).
        let stop = Arc::new(Stop::default());
        let thread_stop = Arc::clone(&stop.flag);
        let judging_id = judging.id().to_string();
        let handle = std::thread::Builder::new()
            .name(format!("owner-gate-{id}"))
            .spawn(move || {
                gate::halt_with(thread_halt);
                gate::stop_with(thread_stop);
                judging.run(|| {
                    let judged = judge.judge_owner(&store, &mirror, &gated, &request, jobs);
                    owner::judged(&store, id, &said, judged, &backoff, judge.host.backoff);
                });
            });
        let handle = match handle {
            Ok(handle) => handle,
            Err(error) => {
                eprintln!("integrate: start the owner judging of request {id}: {error}");
                return;
            }
        };
        println!(
            "integrate: judging the owner's landing of request {id} on {source} ({} of {} \
             gates){}",
            running + usize::from(shares_server),
            self.gates,
            reason
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default()
        );
        self.running.borrow_mut().push(Running {
            mission: mission_id,
            source,
            task: 0,
            shares_server,
            jobs: jobs.unwrap_or(0),
            owner: Some(id),
            stop,
            halt,
            judging: judging_id,
            handle,
        });
    }

    /// Issue #523 exit path B — retired/renamed check auto-green:
    /// retire every open [`SourceRedEpisode`] of `source` whose
    /// `check-<name>.sh` is absent from every mission that may still gate that
    /// source.
    ///
    /// The shared-source set is exactly the GATED projection's missions on
    /// the source that are not halted: `missions` is already the canonical
    /// gating set (`open`/`active`, plus `done` missions that still have a
    /// task the closure rule lets continue, e.g. a `reported` task). A
    /// `done` peer still owns a pinned dir whose check may still be judged,
    /// so it must be scanned like every other member; skipping done peers
    /// could falsely retire a check the done peer still owns. For every
    /// shared dir we require a readable, non-empty `*.sh` listing and
    /// compare THAT dir's controller against the judged main (a peer
    /// controller behind/unknown can predate a check added on newer main).
    /// Check presence uses `std::fs::metadata`: `Ok` means the path exists
    /// (never retire); `NotFound` means absent; any other error (EACCES/
    /// ELOOP/...) is fail-closed. Each absent episode emits its own
    /// scenario-scoped `source.main_green` carrying the row's own `main`;
    /// the fold deletes by `(source, scenario)` regardless of the baseline
    /// main. Returns `Ok(true)` when at least one episode was retired.
    #[allow(clippy::too_many_lines)]
    fn retire_missing_red_check(
        store: &Arc<PostgresStore>,
        missions: &[Mission],
        current: &Mission,
        source: &str,
        judgeable: Option<&(PathBuf, String)>,
        reds: &[SourceRedEpisode],
    ) -> Result<bool, String> {
        if reds.is_empty() {
            return Ok(false);
        }
        // Without the current main we cannot prove any controller is current;
        // never retire on a stale or unreadable mirror.
        let Some((mirror, main)) = judgeable else {
            return Ok(false);
        };
        // `missions` is the exact GATED set for this pass — the same
        // gating invariant the SQL fold's `spawn_source_has_gating_mission`
        // uses — so every matching member may still gate the source,
        // including `done` missions with a continuing task. A halted
        // mission's dir is not a trustworthy presence proof; the call site
        // already returns early for a halted current mission.
        let mut shared: Vec<&Mission> = missions
            .iter()
            .filter(|mission| mission.source.as_deref() == Some(source) && mission.halted.is_none())
            .collect();
        shared.sort_by_key(|mission| mission.id);

        let mut dirs = Vec::with_capacity(shared.len());
        for mission in &shared {
            let dir = pinned(Path::new(&mission.gate));
            // A missing dir lists empty; a read error propagates as `Err`.
            // Either way an empty listing cannot prove the check was deleted.
            if gate::scenario_names(&dir)?.is_empty() {
                println!(
                    "integrate: mission {}: red retirement on source {source} skipped: the \
                     scenarios dir {} has no readable scenario files",
                    mission.id,
                    dir.display()
                );
                return Ok(false);
            }
            // Controller freshness is enforced for EVERY shared mission's dir,
            // not only the current one: a stale peer checkout can predate a
            // check added on the judged main, so its absent listing is not
            // proof the check was retired.
            if controller_commit(&dir).is_some() {
                match controller_behind(mirror, &dir, main, |commit| {
                    commit_now(store, mirror, commit).map_err(|error| error.to_string())
                })? {
                    ControllerLag::No => {}
                    ControllerLag::Behind(controller) => {
                        println!(
                            "integrate: mission {}: red retirement on source {source} blocked: \
                             its controller {} in {} is behind the judged main {} (a newer \
                             controller may add the check)",
                            mission.id,
                            short_commit(&controller),
                            dir.display(),
                            short_commit(main)
                        );
                        return Ok(false);
                    }
                    ControllerLag::Unknown(why) => {
                        println!(
                            "integrate: mission {}: red retirement on source {source} blocked: \
                             the controller commit in {} cannot be compared with main: {why}",
                            mission.id,
                            dir.display()
                        );
                        return Ok(false);
                    }
                }
            }
            dirs.push(dir);
        }

        let mut retired_any = false;
        for red in reds {
            let check = red.scenario.as_str();
            if !gate::is_check_name(check) {
                continue;
            }
            // Presence mirrors the gate's exact check test (`[ -f
            // check-*.sh ]` via `gate::is_check_name` plus a stat). `Ok`
            // (a file, symlink or anything else at the path) means present and
            // never retires; only `NotFound` is absence; any other stat error
            // (EACCES/ELOOP/...) fails closed and leaves the red for a pass.
            let mut present = false;
            for dir in &dirs {
                match std::fs::metadata(dir.join(check)) {
                    Ok(_) => {
                        present = true;
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        eprintln!(
                            "integrate: mission {}: stat {} for red check {check} failed: \
                             {error}; not retiring (fail-closed)",
                            current.id,
                            dir.join(check).display()
                        );
                        return Ok(false);
                    }
                }
            }
            if present {
                continue;
            }
            store
                .integrator_record(&json!({
                    "type": "source.main_green",
                    "source": source,
                    "main": red.main,
                    "scenario": check,
                    "mission": current.id,
                    "retired": true,
                    "reason": "scenario_retired",
                }))
                .map_err(|error| error.to_string())?;
            println!(
                "integrate: mission {}: retired scenario {check} (red main {}) no longer exists \
                 in any shared mission on source {source}: cleared its red (issue #523)",
                current.id,
                short_commit(&red.main)
            );
            retired_any = true;
        }
        Ok(retired_any)
    }

    /// One mission's step. True when it landed a task (its source's main
    /// moved). A ready task it may judge goes to `ready`; the gates are
    /// given out after every mission had its step ([`Self::start_ready`]).
    /// `missions` is every mission of the pass, for the landings on a
    /// shared source; `pending`, the sources with an owner's landing
    /// pending.
    // The per-mission step is one linear guard chain (halt, budget, landing,
    // main read, assignment, backoff, red probe, holds) ending in the Ready
    // the gates start; splitting the chain would separate a guard from the
    // decision it protects.
    #[allow(clippy::too_many_lines)]
    fn mission(
        &self,
        store: &Arc<PostgresStore>,
        missions: &[Mission],
        mission: &Mission,
        pending: &std::collections::HashMap<String, i64>,
        ready: &mut Vec<Ready>,
        fresh: bool,
    ) -> Result<bool, String> {
        if mission.halted.is_some() {
            // A halt caused solely by the infrastructure abort streak can
            // recover itself once a repair signal (new main/controller move
            // or a node self-heal/new healthy node) lands, within the
            // cooldown and bounded budget; manual pauses and other halt
            // reasons are never touched.
            if maybe_auto_resume_abort_halt(store, mission)? {
                return Ok(true);
            }
            return Ok(false);
        }
        let scenarios = pinned(Path::new(&mission.gate));
        let names = gate::scenario_names(&scenarios)?;
        let count = u32::try_from(names.len()).unwrap_or(u32::MAX);
        if let Some(reason) = halt_reason(mission, count) {
            // A halt on the floor names the scenarios gone since the gating
            // that set it, so a human tells a replacement from a deletion.
            let gone = (floor_reason(mission, count).as_ref() == Some(&reason))
                .then(|| floor_gone(mission, &names))
                .flatten();
            return halt_naming(store, mission, &reason, gone).map(|()| false);
        }
        let aborted = Self::enforce_budget(store, mission)?;
        let Some(source) = mission.source.as_deref() else {
            return Ok(false);
        };
        if let Some(reason) = unlandable(source) {
            return halt(store, mission, &reason).map(|()| false);
        }
        // The mirror and main, when this mission may judge now: not while a
        // gate of its own, or of another mission on its source, runs (they
        // share the mirror and the main it judges against).
        let mut judgeable = None;
        // A task that waits behind the owner's hold on the source keeps the
        // mission's other ready tasks waiting (one task per mission between
        // its gate and its landing) and ends nothing early.
        let mut held = false;
        if !self.busy(mission) {
            let mirror = sources::ensure_mirror(&self.judge.root, Some(source))
                .map_err(|error| error.to_string())?;
            if let Some(task) = mission.landing() {
                match land(store, &self.judge.root, &mirror, source, task)? {
                    Landing::Held(_) => held = true,
                    Landing::Landed => {
                        // The next gates on this source judge against the
                        // new main: warm its base now, in the background.
                        if let Some(candidate) = task.candidate.as_deref() {
                            self.want_warm(source, candidate, &scenarios);
                        }
                        return Ok(true);
                    }
                    Landing::Stale | Landing::Gone => return Ok(true),
                }
            }
            // Another mission's landing on this source may have moved main
            // without its record yet (a crash between the push and
            // `task.landed`): main says nothing about this mission until
            // that landing is resolved, by its own mission's next step.
            if let Some((other, task)) = landing_elsewhere(missions, mission) {
                println!(
                    "integrate: mission {}: waits for task {task} of mission {other} to land on \
                     its source",
                    mission.id
                );
            } else {
                match read_main(store, mission, source, &mirror, pending)? {
                    Reading::Judge(main) => judgeable = Some((mirror, main)),
                    Reading::Nothing => {}
                    Reading::Halted => return Ok(false),
                }
            }
        }
        // An objective mission's free slots get their objectives, whatever
        // its gate is doing; a closed mission gets none, nor one the owner
        // paused.
        // A task this pass aborted, or one whose gate runs now, yields
        // nothing: the first is over, the second is being judged.
        let mut settled: std::collections::BTreeSet<i64> = aborted.into_iter().collect();
        settled.extend(
            self.running
                .borrow()
                .iter()
                .filter(|gate| gate.mission == mission.id)
                .filter_map(|gate| gate.kind().task()),
        );
        // Outcomes and landings change with the log. The periodic refresh
        // also retries assignments after a local backlog or mirror repair.
        if fresh
            && mission.state != MissionState::Done
            && !mission.paused
            && let Err(error) =
                objectives::assign_next(store, Some(self.judge.root.as_path()), mission, &settled)
        {
            eprintln!("integrate: mission {}: {error}", mission.id);
        }
        if held {
            return Ok(false);
        }
        // Issue #523 exit path B: a red check that was retired or renamed
        // out of every mission on its source is cleared with a
        // scenario-scoped `source.main_green` (`retired: true`). This only
        // runs when this pass could read the source main (`judgeable`), which
        // is also the `!self.busy(mission)` case (a judging on the source
        // leaves `judgeable` None). Returns Ok(true) so `steps` marks the
        // source moved and the next pass reads the cleared ledger.
        //
        // Iterate every open episode for the source, not just the
        // GATED representative projected for this mission's baseline: an
        // old-main row whose check was deleted after main advanced, or a
        // second scenario shadowed by a newer representative, must still be
        // retired. This is the same source-wide ledger `alert_source_reds`
        // reconciles.
        let reds_value = store
            .source_reds_for_source(source)
            .map_err(|error| error.to_string())?;
        let reds: Vec<SourceRedEpisode> =
            serde_json::from_value(reds_value).map_err(|error| error.to_string())?;
        if Self::retire_missing_red_check(
            store,
            missions,
            mission,
            source,
            judgeable.as_ref(),
            &reds,
        )? {
            return Ok(true);
        }
        if let Some((mirror, _)) = judgeable.as_ref() {
            self.parked(store, mission, source, mirror)?;
        }
        if let Some((mirror, main)) = judgeable {
            // Codex High CR R2 P1: iterate ALL ready tasks instead of judging
            // only the oldest. An older ready task can be in a per-task
            // host/room backoff or held by the red ledger (its resolved SHA
            // is already probed within the interval); skipping just that task
            // lets a newer ready task with a fresh candidate SHA (absent from
            // probed_candidates) be selected on the same pass. Order is
            // longest wait first ([`Mission::ready_in_fairness_order`]): the
            // mission stores only one host-fault backoff, so id order lets
            // two low ids erase each other's wait and starve every higher id.
            // The mission/source-global guards below still end the pass for
            // the whole mission, exactly as before.
            let mut selected: Option<Ready> = None;
            for task in mission.ready_in_fairness_order() {
                if self.backs_off(mission, task).is_some() {
                    continue;
                }
                // `Err(())` is RedHold::Held for this task's resolved SHA,
                // or a stale/mismatched pushed candidate that was recorded
                // and skipped (Codex R3 P1); a resolution read failure fell
                // back to no SHA.
                let Ok((probe, pushed_candidate)) =
                    self.red_probe_decision(store, mission, source, &main, task, &mirror)
                else {
                    continue;
                };
                if self.controller_behind(store, mission, task, source, &mirror, &scenarios)? {
                    return Ok(false);
                }
                if self.nightly_holds(mission, task, source) {
                    return Ok(false);
                }
                let mut gated = mission.clone();
                gated.gate = scenarios.to_string_lossy().into_owned();
                gated.scenarios_now = Some(names.clone());
                selected = Some(Ready {
                    mission: mission.id,
                    source: source.to_string(),
                    mirror,
                    main,
                    gated,
                    count,
                    task: task.clone(),
                    probe,
                    candidate: pushed_candidate,
                });
                break;
            }
            if let Some(ready_one) = selected {
                ready.push(ready_one);
            }
        }
        Ok(false)
    }

    /// Give the free gates to the ready tasks that have waited longest:
    /// since they were reported (`updated_at_ms`, which every verdict also
    /// moves), or since their mission's last judging ended, whichever is
    /// later (a task cannot have a gate while its mission's previous one
    /// runs). Two missions that are always ready thus take turns, and the
    /// mission id decides nothing. At most one judging per mission and per
    /// source.
    /// Start the gates of `ready` that may run now: one per mission and per
    /// source, those on the shared test server within `--gates`, and each
    /// within the host's cores ([`gate::Cpu::fits`]), `at_once` being how
    /// many gates can run at once ([`gates_at_once`]) for the default jobs.
    fn start_ready(&self, store: &Arc<PostgresStore>, mut ready: Vec<Ready>, at_once: usize) {
        let since = |candidate: &Ready| {
            let ended = self
                .last_judged
                .borrow()
                .get(&candidate.mission)
                .copied()
                .unwrap_or(0);
            candidate.task.updated_at_ms.max(ended)
        };
        ready.sort_by_key(|candidate| (since(candidate), candidate.task.id));
        for candidate in ready {
            let taken =
                self.running.borrow().iter().any(|gate| {
                    gate.mission == candidate.mission || gate.source == candidate.source
                });
            if taken {
                continue;
            }
            // A gate shares the test server only when it gets one and that
            // one is the shared server: with SPAWN_GATE_PG_IMAGE or
            // SPAWN_GATE_PG_BIN every gate runs a server of its own, and
            // `--gates` (a bound on the shared server) does not hold it.
            let shares_server = self.shares_server_here(Path::new(&candidate.gated.gate));
            let running = self
                .running
                .borrow()
                .iter()
                .filter(|gate| gate.shares_server)
                .count();
            if waits_for_gate(shares_server, running, self.gates) {
                if self
                    .waiting
                    .borrow_mut()
                    .insert((candidate.task.id, Wait::Gate))
                {
                    println!(
                        "integrate: mission {}: task {} waits for a gate ({running} of {} \
                         running)",
                        candidate.mission, candidate.task.id, self.gates
                    );
                }
                continue;
            }
            let jobs = self
                .cpu_here()
                .map(|cpu| cpu.jobs_for(shares_server, at_once));
            if let (Some(cpu), Some(jobs)) = (self.cpu_here(), jobs) {
                let busy: usize = self.running.borrow().iter().map(|gate| gate.jobs).sum();
                if !cpu.fits(busy, jobs) {
                    if self
                        .waiting
                        .borrow_mut()
                        .insert((candidate.task.id, Wait::Cpu))
                    {
                        println!(
                            "integrate: mission {}: task {} waits for CPU room: its gate's {jobs} \
                             jobs, the running gates' {busy} and the {} cores kept for the \
                             workers (SPAWN_GATE_WORKER_CORES) exceed the {} cores",
                            candidate.mission, candidate.task.id, cpu.reserved, cpu.cores
                        );
                    }
                    continue;
                }
            }
            self.wait_over(candidate.task.id);
            let mission = candidate.mission;
            if let Err(error) = self.start_judging(store, candidate, running, shares_server, jobs) {
                eprintln!("integrate: mission {mission}: {error}");
            }
        }
    }

    /// Judge a ready task on a thread of its own.
    // One linear setup plus the judging-thread spawn; extracting the closure
    // would pass a dozen captured values as arguments.
    #[allow(clippy::too_many_lines)]
    fn start_judging(
        &self,
        store: &Arc<PostgresStore>,
        candidate: Ready,
        running: usize,
        shares_server: bool,
        jobs: Option<usize>,
    ) -> Result<(), String> {
        let Ready {
            mission: mission_id,
            source,
            mirror,
            main,
            gated,
            count,
            task,
            probe,
            candidate,
        } = candidate;
        // P2 (Codex R2): bind the probe ledger record and the judge to the
        // exact SHA resolved during selection. The record below takes
        // `candidate`; the judging thread gets this clone as the pinned
        // branch so `Judge::judge` does not re-resolve the pushed head and
        // judge a concurrent newer push while the ledger recorded this SHA.
        let pinned_candidate = candidate.clone();
        // A probe of a red main is spent here, as its gate starts: the
        // store refuses one that is not due (another mission's on the same
        // source took it), and then the gate does not start. The resolved
        // pushed candidate SHA rides the record so the fold appends it to
        // the source-level probe ledger
        // `mission_source_red_probes.probed_candidates`: the fresh-SHA
        // bypass in `red_holds` is then backed by the store's own due
        // guard and the same SHA cannot bypass the interval twice
        // (issue #373).
        if let Some(red) = probe.as_deref() {
            if let Err(error) = store.integrator_record(&json!({
                "type": "source.main_probe", "source": source, "main": main,
                "scenario": red, "task": task.id, "mission": mission_id,
                "probe_ms": self.red_probe_ms,
                "candidate": candidate,
            })) {
                println!(
                    "integrate: mission {mission_id}: no probe of {source}'s red main now: {error}"
                );
                return Ok(());
            }
            println!(
                "integrate: mission {mission_id}: main of {source} is red on {red}; task {} is \
                 judged anyway, a probe",
                task.id
            );
        }
        let mut judge = self.judge.clone();
        let stop = Arc::new(Stop::default());
        judge.stop = Some(Arc::clone(&stop));
        let task_id = task.id;
        let judging = judging::Judging::create(
            &self.judge.root,
            &json!({"kind": "task", "mission": mission_id, "task": task_id,
                    "revision": task.revisions, "source": source, "base": main,
                    "count": count, "shares_server": shares_server, "jobs": jobs,
                    "gate": pinned(&resolve_gate_script(&self.judge.gate, Path::new(&gated.gate))), "scenarios": gated.gate,
                    "scenario_names": gated.scenarios_now,
                    "probe": probe.is_some()}),
            self.judge.units,
        )
        .map_err(|error| format!("start the judging of task {task_id}: {error}"))?;
        let judging_id = judging.id().to_string();
        let (store, source_owned) = (Arc::clone(store), source.clone());
        let halt = Arc::new(gate::Halt::default());
        let thread_halt = Arc::clone(&halt);
        let silent_repeats = Arc::clone(&self.silent_repeats);
        let host_backoff = self.judge.host.backoff;
        let host_cap = self.judge.host.cap;
        let handle = std::thread::Builder::new()
            .name(format!("gate-{task_id}"))
            .spawn(move || {
                gate::halt_with(thread_halt);
                if let Some(stop) = &judge.stop {
                    gate::stop_with(Arc::clone(&stop.flag));
                }
                judging.run(|| {
                    judged_or_aborted(
                        &store,
                        &task,
                        &main,
                        mission_id,
                        &silent_repeats,
                        host_backoff,
                        host_cap,
                        count,
                        gated.scenarios_now.as_deref().unwrap_or_default(),
                        || {
                            judge.judge(
                                &store,
                                &mirror,
                                &source_owned,
                                &main,
                                &gated,
                                count,
                                &task,
                                jobs,
                                pinned_candidate.as_deref(),
                            )
                        },
                    );
                });
            })
            .map_err(|error| format!("start the judging of task {task_id}: {error}"))?;
        if shares_server {
            println!(
                "integrate: mission {mission_id}: judging task {task_id} ({} of {} gates)",
                running + 1,
                self.gates
            );
        } else {
            println!(
                "integrate: mission {mission_id}: judging task {task_id} (not on the shared \
                 test server: beside the {running} of {} gates)",
                self.gates
            );
        }
        self.running.borrow_mut().push(Running {
            mission: mission_id,
            source,
            task: task_id,
            shares_server,
            jobs: jobs.unwrap_or(0),
            owner: None,
            stop,
            halt,
            judging: judging_id,
            handle,
        });
        Ok(())
    }

    /// Stop the delivered tasks over budget and record each as its own
    /// `task.over_budget`, with the work it keeps; the ids of those it
    /// recorded. A task whose work has not reached its branch yet waits for
    /// the push ([`kept_work`]) and is recorded by a later pass.
    fn enforce_budget(store: &PostgresStore, mission: &Mission) -> Result<Vec<i64>, String> {
        let Some(budget) = &mission.budget else {
            return Ok(Vec::new());
        };
        let mut over: Vec<i64> = Vec::new();
        let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
        let gap_ms = budget_gap(crate::config::env_value("SPAWN_BUDGET_GAP_SECS").as_deref())
            .as_millis()
            .try_into()
            .unwrap_or(i64::MAX);
        for task in &mission.tasks {
            let (TaskState::Delivered, Some(at)) = (task.state, task.delivered_at_ms) else {
                continue;
            };
            let events = store
                .session_activity(&task.session_id, at)
                .map_err(|error| error.to_string())?;
            let calls = events
                .iter()
                .filter(|event| event.name == "tool.started")
                .count()
                .try_into()
                .unwrap_or(i64::MAX);
            let active = active_ms(at, now, &events, gap_ms, |from, to| {
                store
                    .fleet_alive_ms(from, to, gap_ms)
                    .map_err(|error| error.to_string())
            })?;
            let Some(reason) = over_budget(budget, active, calls) else {
                continue;
            };
            // The Stop first, under its fixed key: if the record then
            // fails, the next pass finds the task still delivered and
            // over budget, and submits (a no-op) and records again.
            stop(store, task)?;
            let (branch, commit, diff) = match kept_work(store, mission, task)? {
                // Its work has not reached the source yet: the next pass
                // records what the pusher's head will hold.
                Kept::Waiting => continue,
                Kept::Work {
                    branch,
                    commit,
                    diff,
                } => (branch, Some(commit), diff),
                Kept::Lost { branch } => (branch, None, String::new()),
            };
            // `measure` says the active-time budget made this overrun, with
            // what it measured. `Outcome::failure` (objectives.rs) does not
            // count it as a failed attempt: attempts are per objective since
            // its last yield, so a counted overrun would yield the
            // continuation task on assignment. The measure stays on the
            // record for a later rule.
            let mut overrun = json!({"type": "task.over_budget", "id": task.id,
                                     "reason": reason, "tool_calls": calls,
                                     "elapsed_ms": active, "budget": budget.clone(),
                                     "measure": objectives::ACTIVE_MEASURE,
                                     "branch": branch});
            if let Some(commit) = &commit {
                overrun["commit"] = json!(commit);
            }
            if !diff.is_empty() {
                overrun["diff"] = json!(diff);
            }
            if let Some(continues) = task.continues {
                overrun["continues"] = json!(continues);
                // A second overrun of a chain: a task that continues an
                // overrun task, while no configure came between (a third
                // overrun after a configure is a first).
                let earlier = store
                    .overrun_at(continues)
                    .map_err(|error| error.to_string())?;
                if earlier.is_some_and(|at| {
                    mission
                        .configured_ms
                        .is_none_or(|configured| configured <= at)
                }) {
                    overrun["chain"] = json!(true);
                }
            }
            if let Some(objective) = task.objective {
                overrun["objective"] = json!(objective);
            }
            if commit.is_none() {
                overrun["pushed"] = json!(false);
            }
            record(store, &overrun)?;
            println!(
                "integrate: task {} over its budget, its work kept on {branch}: {reason}",
                task.id
            );
            if commit.is_none() {
                eprintln!(
                    "integrate: task {}: its work never reached {branch} (the push failed): its \
                     next task is told so",
                    task.id
                );
            }
            over.push(task.id);
        }
        Ok(over)
    }
}

/// How a missing candidate commit is pinned by live refs in the held mirror.
enum JudgeBranchPin {
    /// Reached by this task's private tracking ref (`refs/spawn-integrate/<agent>`),
    /// whose direct commit tip OID in `mirror` is `tip_oid` (`tip_oid == branch` or descendant).
    TrackingRef {
        ref_name: String,
        tip_oid: spawn_cas::GitOid,
    },
    /// Reached by a public head or tag in `mirror`; `ref_name` and `tip_oid`
    /// are the exact ref and peeled commit selected by `for-each-ref`.
    PublicRef {
        ref_name: String,
        tip_oid: spawn_cas::GitOid,
    },
}

pub(super) enum D6SnapshotLookup {
    Found(spawn_host::LedgerSnapshot),
    NotInD6,
}

/// A judge-pair side's recorded row and CAS completeness. A row whose CAS
/// envelope or tree content was collected is repairable from the mirror, but
/// is not treated as an ordinary absent snapshot.
enum JudgeD6Side {
    FoundComplete(spawn_host::LedgerSnapshot),
    NotInD6,
    MissingCasObject(String),
}

impl Judge {
    /// The gate's environment for a judging with `scenarios`, given `jobs`:
    /// the test server never the owner's, by identity, asked now (a socket
    /// mount or a DNS name can change between gate runs); none at all for a
    /// mission marked [`NO_TEST_DATABASE`]; SPAWN_GATE_JOBS the jobs it was
    /// given room for, never its own default.
    fn judging_env(&self, scenarios: &Path, jobs: Option<usize>) -> Vec<(String, String)> {
        let owner = self.owner_database_url.as_deref();
        let (mut gate_env, warning) = gate::withhold_owners_cluster(&self.gate_env, owner, |url| {
            spawn_postgres::cluster_identity_with_passfile(url, self.pg_passfile.as_deref())
                .map_err(|error| error.to_string())
        });
        if !needs_test_database(scenarios) {
            gate_env.retain(|(name, _)| !withheld_without_test_database(name));
        }
        if let Some(jobs) = jobs {
            gate_env.retain(|(name, _)| name != "SPAWN_GATE_JOBS");
            gate_env.push(("SPAWN_GATE_JOBS".to_string(), jobs.to_string()));
        }
        if let Some(warning) = warning {
            eprintln!("integrate: {warning}");
        }
        gate_env
    }

    /// The agent's pushed branch, fetched into the mirror, checked against
    /// the checkpoint the task's report names and the agent's latest
    /// checkpoint ([`validate_pushed_freshness`] / [`report_freshness`]). A
    /// lagging push is fetched again for up to [`PUSH_WAIT`] before it
    /// counts as stale; the one issue-#8 lost-checkpoint re-push runs the
    /// shared [`recover_stale_candidate`] round - the same guarded recovery
    /// the selection-time red-probe decision runs (Codex High CR R4).
    fn pushed_candidate(
        store: &PostgresStore,
        mirror: &Path,
        source: &str,
        task: &Task,
    ) -> Result<Freshness, String> {
        let agent = task.agent_id.as_str();
        let deadline = std::time::Instant::now() + PUSH_WAIT;
        let mut recovered = false;
        loop {
            let pushed = sources::fetch_pushed_into(mirror, source, agent, &integrator_ref(agent))
                .map_err(|error| error.to_string())?;
            let verdict = validate_pushed_freshness(store, mirror, task, pushed.as_deref())?;
            if !matches!(verdict, Freshness::Stale(_)) || std::time::Instant::now() >= deadline {
                return Ok(verdict);
            }
            // A recorded checkpoint whose push was lost (issue #8) is
            // pushed again from this host's mirror, once per resolution:
            // the shared guarded round re-pushes and immediately re-checks.
            // A Fresh recheck is the answer; otherwise keep polling until
            // the deadline for a still-alive pusher.
            if !recovered {
                recovered = true;
                let rechecked = recover_stale_candidate(store, mirror, source, task)?;
                if !matches!(rechecked, Freshness::Stale(_)) {
                    return Ok(rechecked);
                }
            }
            std::thread::sleep(PUSH_POLL);
        }
    }

    /// Judge one task from its pushed branch, on its own thread. True when
    /// the gate ran; a stale push runs none.
    ///
    /// `pinned_branch` is the pushed head SHA the selection pass resolved
    /// and (for a red probe) recorded in `source.main_probe` and the red
    /// ledger. When given, the judge binds to that exact SHA instead of
    /// re-resolving the branch: a concurrent push between the probe record
    /// and this thread must not make the ledger name SHA A while the gate
    /// judges SHA B (Codex High CR R2 P2). `None` keeps the normal
    /// freshness-checked resolution ([`Self::pushed_candidate`]).
    #[allow(clippy::too_many_arguments)]
    fn judge(
        &self,
        store: &Arc<PostgresStore>,
        mirror: &Path,
        source: &str,
        main: &str,
        mission: &Mission,
        count: u32,
        task: &Task,
        jobs: Option<usize>,
        pinned_branch: Option<&str>,
    ) -> Result<bool, String> {
        if gate::validate_revision("base", main).is_err() {
            // judge_pushed records the parameter abort before it reads a
            // branch. Do not let fetch/freshness turn bad trusted input into
            // an unrecorded retry or a stale verdict.
            return self
                .judge_pushed(
                    store, mirror, source, main, mission, count, task, None, jobs,
                )
                .map(|()| false);
        }
        // An adopted judging's branch was read when its gate started.
        if let Some(adopted) = &self.adopted {
            return self
                .judge_pushed(
                    store,
                    mirror,
                    source,
                    main,
                    mission,
                    count,
                    task,
                    Some(&adopted.branch),
                    jobs,
                )
                .map(|()| true);
        }
        let branch = if let Some(pinned) = pinned_branch {
            // The selection-resolved SHA is already fetched into the mirror
            // and is the one the probe ledger record names; judge it.
            Some(pinned.to_string())
        } else {
            match Self::pushed_candidate(store, mirror, source, task)? {
                Freshness::Fresh(branch) => Some(branch),
                Freshness::Nothing => None,
                Freshness::Stale(reason) => {
                    // Same accounting as the selection-time validation in
                    // red_probe_decision (once-guard for pre-rewrite reasons,
                    // the task.gated stale record, the stdout line).
                    record_stale_push(store, main, task, &reason)?;
                    return Ok(false);
                }
            }
        };
        self.judge_pushed(
            store,
            mirror,
            source,
            main,
            mission,
            count,
            task,
            branch.as_deref(),
            jobs,
        )
        .map(|()| true)
    }

    pub(super) fn lookup_d6_snapshot<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        rev: &str,
    ) -> Result<D6SnapshotLookup, String> {
        d6.try_resolve_snapshot(rev)
            .map(|opt| match opt {
                Some(snap) => D6SnapshotLookup::Found(snap),
                None => D6SnapshotLookup::NotInD6,
            })
            .map_err(|error| error.to_string())
    }

    /// Resolve a judge-pair side through the authorized ledger resolver, then
    /// verify its complete commit-parent DAG and snapshot content. Ledger and
    /// authorization errors stay errors; only typed absent/damaged CAS objects
    /// become the repairable [`JudgeD6Side::MissingCasObject`] state.
    fn lookup_judge_d6_side<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        rev: &str,
        verified_commits: &mut std::collections::HashSet<spawn_cas::Digest>,
        complete_objects: &mut spawn_host::VerifiedCasObjects,
    ) -> Result<JudgeD6Side, String> {
        let snap = match d6.try_resolve_authorized_snapshot(rev) {
            Ok(Some(snap)) => snap,
            Ok(None) => return Ok(JudgeD6Side::NotInD6),
            Err(error) => return Err(error.to_string()),
        };

        // A tree alone is not enough: merkle merge and ancestry read every
        // commit envelope in the parent DAG. Dedup successfully verified
        // commits across both sides. Keep this walk's newly verified IDs in a
        // local set and publish them only after the complete snapshot check
        // succeeds, so a failed attempt cannot hide an unverified ancestor.
        let mut scheduled = std::collections::HashSet::new();
        let mut visited = std::collections::HashSet::new();
        let mut queue = std::collections::VecDeque::new();
        scheduled.insert(snap.id.clone());
        queue.push_back(snap.id.clone());
        while let Some(id) = queue.pop_front() {
            if verified_commits.contains(&id) {
                continue;
            }
            let commit = match d6.store().cas().get_commit_object(&id) {
                Ok(commit) => commit,
                Err(error)
                    if error.is_not_found()
                        || error.is_mismatch()
                        || matches!(
                            &error,
                            spawn_cas::CasError::TooLarge { .. }
                                | spawn_cas::CasError::BadFormat(_)
                        ) =>
                {
                    return Ok(JudgeD6Side::MissingCasObject(format!(
                        "snapshot {} for {rev} is missing CAS commit object {id}",
                        snap.id
                    )));
                }
                Err(error) => return Err(error.to_string()),
            };
            visited.insert(id);
            for parent in commit.parents() {
                if !verified_commits.contains(parent) && scheduled.insert(parent.clone()) {
                    queue.push_back(parent.clone());
                }
            }
        }

        match d6
            .store()
            .missing_object(&snap.id, &snap.tree, complete_objects)
        {
            Ok(None) => {
                verified_commits.extend(visited);
                Ok(JudgeD6Side::FoundComplete(snap))
            }
            Ok(Some(missing)) => Ok(JudgeD6Side::MissingCasObject(format!(
                "snapshot {} for {rev} is missing CAS object {missing}",
                snap.id
            ))),
            Err(error) => Err(error.to_string()),
        }
    }

    fn resolve_d6_snapshot<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        rev: &str,
    ) -> Result<spawn_host::LedgerSnapshot, String> {
        d6.resolve_snapshot(rev).map_err(|error| error.to_string())
    }

    fn d6_is_ancestor<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        ancestor: &spawn_cas::Digest,
        desc: &spawn_cas::Digest,
    ) -> Result<bool, String> {
        use std::collections::{HashSet, VecDeque};

        if ancestor == desc {
            return Ok(true);
        }
        let mut seen = HashSet::new();
        let mut queue = VecDeque::new();
        seen.insert(desc.clone());
        queue.push_back(desc.clone());
        while let Some(id) = queue.pop_front() {
            if &id == ancestor {
                return Ok(true);
            }
            // Read the local content-addressed commit object FIRST. This BFS
            // walks every commit between `desc` and `ancestor`; preferring the
            // on-disk CAS turns each node into a local read instead of a
            // sequential `RefLedger::get_snapshot` RPC (PostgreSQL-backed in
            // production, thousands of round trips over a cross-region link
            // when `main` has advanced far past a branch).
            // `get_commit_object` decodes both canonical formats a D6 ledger
            // row may be keyed at: legacy `spawn-snapshot-v1` envelopes
            // (border imports and `publish_snapshot`) and native
            // `spawn-commit-v2` commits (the D6 commit path); both carry
            // parent digests. The ledger is consulted only for a commit object
            // this local CAS does not hold. A genuine CAS failure (corrupt
            // object, hash mismatch, unknown format, I/O error) is propagated,
            // never swallowed into the ledger fallback.
            let parents = match d6.store().cas().get_commit_object(&id) {
                Ok(object) => object.parents().to_vec(),
                Err(error) if error.is_not_found() => {
                    match d6
                        .ledger()
                        .get_snapshot(&id)
                        .map_err(|error| error.to_string())?
                    {
                        Some(row) => row.parents,
                        // Absent from both the local CAS and the ledger: the
                        // ancestry cannot be walked faithfully. Fail closed,
                        // matching the previous CAS-read `?` on a missing node.
                        None => {
                            return Err(format!(
                                "commit {id} is absent from both the local CAS and the D6 \
                                 RefLedger"
                            ));
                        }
                    }
                }
                Err(error) => return Err(error.to_string()),
            };
            for parent in parents {
                if &parent == ancestor {
                    return Ok(true);
                }
                if seen.insert(parent.clone()) {
                    queue.push_back(parent);
                }
            }
        }
        Ok(false)
    }

    /// D6-native equivalent of [`landing_candidate`]: merges `main` and `branch`
    /// in CAS, records the candidate merge `spawn-snapshot-v1` in `RefLedger` without
    /// moving any ref, and returns its deterministic 40-hex commit OID.
    pub(super) fn d6_landing_candidate<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        main: &str,
        branch: &str,
        message: &str,
    ) -> Result<Option<String>, String> {
        let main_snap = Self::resolve_d6_snapshot(d6, main)?;
        let branch_snap = Self::resolve_d6_snapshot(d6, branch)?;
        let main_is_in = Self::d6_is_ancestor(d6, &main_snap.id, &branch_snap.id)?;
        let merged_tree = if main_is_in {
            branch_snap.tree.clone()
        } else {
            match spawn_host::merkle_merge::merge_snapshots(
                d6.store(),
                &main_snap.id,
                &branch_snap.id,
                None,
            ) {
                Ok((_base, report)) => {
                    if !report.is_clean() {
                        return Ok(None);
                    }
                    report.tree
                }
                Err(spawn_host::merkle_merge::MergeBaseError::NoCommonAncestor { .. }) => {
                    return Ok(None);
                }
                Err(error) => return Err(error.to_string()),
            }
        };
        let merged_tree =
            landing::strip_handoff_from_d6_tree(d6.store(), &main_snap.tree, &merged_tree)?;
        let (name, email) = LANDING_IDENTITY;
        let secs = now_ms().div_euclid(1000);
        let at_ms = secs.saturating_mul(1000);
        let ident = format!("{name} <{email}> {secs} +0000");
        let commit_body = spawn_host::format_commit_body(&ident, &ident, message);
        let parents = vec![main_snap.id.clone(), branch_snap.id.clone()];
        let snapshot = spawn_cas::Snapshot {
            tree: merged_tree.clone(),
            parents: parents.clone(),
            commit_body,
        };
        let snap_id = d6
            .store()
            .cas()
            .put_merkle_snapshot(&snapshot)
            .map_err(|error| error.to_string())?;
        let git_oid = d6
            .store()
            .project_snapshot_oid(&snapshot, &[main_snap.git_oid, branch_snap.git_oid])
            .map_err(|error| error.to_string())?;
        d6.store()
            .cas()
            .sync_store()
            .map_err(|error| error.to_string())?;
        let _ = d6
            .ledger()
            .record_snapshot(
                &snap_id,
                &git_oid,
                &merged_tree,
                &parents,
                d6.project_name(),
                at_ms,
            )
            .map_err(|error| error.to_string())?;
        Ok(Some(git_oid.to_hex()))
    }

    pub(super) fn store_tree_id(
        repo: &LocalWorkspaceStore,
        mirror_path: &str,
        commit: &str,
    ) -> Result<String, String> {
        if let D6SnapshotLookup::Found(snap) =
            Self::lookup_d6_snapshot(repo.d6_workspace(), commit)?
        {
            return Ok(snap.tree.to_string());
        }
        // The Git fallback reads the mirror only while it is one of its
        // own, held ([`sources::hold_safe_mirror`]).
        let _hold =
            sources::hold_safe_mirror(Path::new(mirror_path)).map_err(|error| error.to_string())?;
        git(&[
            "--git-dir",
            mirror_path,
            "rev-parse",
            &format!("{commit}^{{tree}}"),
        ])
    }

    pub(super) fn store_has_pending_merge(repo: &LocalWorkspaceStore, agent: &str) -> bool {
        repo.has_pending_merge(agent) || repo.root().join(".merge").join(agent).is_file()
    }

    pub(super) fn store_conflict_markers(
        repo: &LocalWorkspaceStore,
        mirror_path: &str,
        base: &str,
        commit: &str,
    ) -> Result<Vec<String>, String> {
        match (
            Self::lookup_d6_snapshot(repo.d6_workspace(), base)?,
            Self::lookup_d6_snapshot(repo.d6_workspace(), commit)?,
        ) {
            (D6SnapshotLookup::Found(_), _) | (_, D6SnapshotLookup::Found(_)) => {
                return repo
                    .conflict_markers(base, commit)
                    .map_err(|error| error.to_string());
            }
            (D6SnapshotLookup::NotInD6, D6SnapshotLookup::NotInD6) => {}
        }
        // The Git fallback reads the mirror (the diff, then each blob) only
        // while it is one of its own, held ([`sources::hold_safe_mirror`]).
        let _hold =
            sources::hold_safe_mirror(Path::new(mirror_path)).map_err(|error| error.to_string())?;
        let diff = sources::controller_git()
            .args([
                "--git-dir",
                mirror_path,
                "diff",
                "--name-only",
                "--diff-filter=AM",
                "-z",
                base,
                commit,
            ])
            .output()
            .map_err(|error| format!("git diff failed: {error}"))?;
        if !diff.status.success() {
            return Err(String::from_utf8_lossy(&diff.stderr).trim().to_string());
        }
        let mut marked = Vec::new();
        for raw_path in diff
            .stdout
            .split(|&byte| byte == 0)
            .filter(|p| !p.is_empty())
        {
            let path = std::str::from_utf8(raw_path)
                .map_err(|error| format!("non-utf8 path in mirror diff: {error}"))?;
            let spec = format!("{commit}:{path}");
            let blob = sources::controller_git()
                .args(["--git-dir", mirror_path, "cat-file", "blob", &spec])
                .output()
                .map_err(|error| format!("git cat-file failed: {error}"))?;
            if blob.status.success() && spawn_host::has_conflict_block(&blob.stdout) {
                marked.push(path.to_string());
            }
        }
        marked.sort();
        Ok(marked)
    }

    fn entry_blob_bytes(
        cas: &spawn_host::CasMerkleStore,
        entry: &spawn_cas::TreeEntry,
    ) -> Result<Vec<u8>, String> {
        let Some(digest) = entry.digest() else {
            return Ok(Vec::new());
        };
        cas.cas()
            .read_blob(&digest)
            .map_err(|error| error.to_string())
    }

    fn text_diff_bytes(old: &[u8], new: &[u8]) -> usize {
        if spawn_host::merkle_merge::is_binary_buffer(old)
            || spawn_host::merkle_merge::is_binary_buffer(new)
        {
            return 96;
        }
        let mut old_lines: Vec<&[u8]> = old.split_inclusive(|&b| b == b'\n').collect();
        let mut new_lines: Vec<&[u8]> = new.split_inclusive(|&b| b == b'\n').collect();
        let mut prefix = 0usize;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        old_lines.drain(..prefix);
        new_lines.drain(..prefix);
        while let (Some(a), Some(b)) = (old_lines.last(), new_lines.last()) {
            if a == b {
                old_lines.pop();
                new_lines.pop();
            } else {
                break;
            }
        }
        if old_lines.is_empty() && new_lines.is_empty() {
            return 0;
        }
        let old_bytes: usize = old_lines.iter().map(|l| l.len() + 1).sum();
        let new_bytes: usize = new_lines.iter().map(|l| l.len() + 1).sum();
        old_bytes + new_bytes + 32
    }

    pub(super) fn d6_patch_len<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        base: &str,
        candidate: &str,
        limit: usize,
    ) -> Result<usize, String> {
        let base_snap = Self::resolve_d6_snapshot(d6, base)?;
        let cand_snap = Self::resolve_d6_snapshot(d6, candidate)?;
        let base_flat = d6
            .store()
            .flatten_tree(&base_snap.tree)
            .map_err(|error| error.to_string())?;
        let cand_flat = d6
            .store()
            .flatten_tree(&cand_snap.tree)
            .map_err(|error| error.to_string())?;
        let mut total = 0usize;
        for path in base_flat
            .keys()
            .chain(cand_flat.keys())
            .collect::<std::collections::BTreeSet<_>>()
        {
            let old_entry = base_flat.get(path);
            let new_entry = cand_flat.get(path);
            if old_entry == new_entry {
                continue;
            }
            total = total.saturating_add(path.len().saturating_mul(2).saturating_add(96));
            match (old_entry, new_entry) {
                (None, Some(entry)) | (Some(entry), None) => {
                    let bytes = Self::entry_blob_bytes(d6.store(), entry)?;
                    let line_overhead = bytes.split(|&b| b == b'\n').count();
                    total = total.saturating_add(bytes.len() + line_overhead);
                }
                (Some(old_e), Some(new_e)) => {
                    let old_bytes = Self::entry_blob_bytes(d6.store(), old_e)?;
                    let new_bytes = Self::entry_blob_bytes(d6.store(), new_e)?;
                    total = total.saturating_add(Self::text_diff_bytes(&old_bytes, &new_bytes));
                }
                (None, None) => {}
            }
            if total > limit {
                return Ok(total);
            }
        }
        Ok(total)
    }

    pub(super) fn store_patch_len(
        repo: &LocalWorkspaceStore,
        mirror_path: &str,
        base: &str,
        candidate: &str,
        limit: usize,
    ) -> Result<usize, String> {
        match (
            Self::lookup_d6_snapshot(repo.d6_workspace(), base)?,
            Self::lookup_d6_snapshot(repo.d6_workspace(), candidate)?,
        ) {
            (D6SnapshotLookup::Found(_), _) | (_, D6SnapshotLookup::Found(_)) => {
                return Self::d6_patch_len(repo.d6_workspace(), base, candidate, limit);
            }
            (D6SnapshotLookup::NotInD6, D6SnapshotLookup::NotInD6) => {}
        }
        // The Git fallback reads the mirror only while it is one of its
        // own, held ([`sources::hold_safe_mirror`]).
        let _hold =
            sources::hold_safe_mirror(Path::new(mirror_path)).map_err(|error| error.to_string())?;
        let out = sources::controller_git()
            .args([
                "--git-dir",
                mirror_path,
                "diff",
                "--binary",
                base,
                candidate,
            ])
            .output()
            .map_err(|error| format!("git diff --binary failed: {error}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(out.stdout.len())
    }

    /// Import either side of the judged pair that is absent or has missing CAS
    /// content, so the pair can use the D6 conflict/landing reads.
    ///
    /// An externally advanced `main` may be in the mirror but absent from the
    /// RefLedger while the worker is recorded. Conversely, a remote-returned
    /// worker may exist only in Git while `main` is recorded. In either state
    /// [`Judge::store_conflict_markers`] takes the D6 path because one side is
    /// present and fails with `commit <missing> missing from D6 RefLedger`.
    ///
    /// Missing `main` keeps the full bare-repository border import. A missing
    /// candidate is imported only when a live tracking ref reaches it or a
    /// head/tag contains it; [`GitBorderAdapter::import_bare_commit`] records
    /// its unrecorded ancestors without publishing the private tracking ref as
    /// a D6 branch. Both sides complete or both absent are no-ops, preserving
    /// the Git-only path. A recorded row with missing CAS content is imported
    /// again from the mirror; if the mirror has no `HEAD`, or the post-import
    /// CAS check still fails, that missing-object error is returned. A missing
    /// commit or an unpinned/dangling candidate is otherwise left untouched so
    /// the caller's D6 reads fail closed. Real lookup and import errors
    /// propagate.
    fn sync_judge_main_into_d6<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        mirror: &Path,
        main: &str,
        branch: Option<&str>,
        tracking_ref: Option<&str>,
    ) -> Result<(), String> {
        // With no candidate there is no D6 pair to complete.
        let Some(branch) = branch else {
            return Ok(());
        };
        let mut verified_commits = std::collections::HashSet::new();
        let mut complete_objects = spawn_host::VerifiedCasObjects::default();
        let main_state =
            Self::lookup_judge_d6_side(d6, main, &mut verified_commits, &mut complete_objects)?;
        let branch_state =
            Self::lookup_judge_d6_side(d6, branch, &mut verified_commits, &mut complete_objects)?;
        if matches!(
            (&main_state, &branch_state),
            (JudgeD6Side::NotInD6, JudgeD6Side::NotInD6)
        ) {
            return Ok(());
        }
        let mut need_main = !matches!(&main_state, JudgeD6Side::FoundComplete(_));
        let mut need_branch = !matches!(&branch_state, JudgeD6Side::FoundComplete(_));
        let mut merge_base_missing = None;
        let mut merge_base_pair = None;
        if let (JudgeD6Side::FoundComplete(main_snap), JudgeD6Side::FoundComplete(branch_snap)) =
            (&main_state, &branch_state)
            && main_snap.id != branch_snap.id
        {
            merge_base_pair = Some((main_snap.id.clone(), branch_snap.id.clone()));
            merge_base_missing = Self::missing_judge_merge_base(
                d6,
                &main_snap.id,
                &branch_snap.id,
                &mut complete_objects,
            )?;
            if merge_base_missing.is_some() {
                // Either import may be the one that reaches the missing
                // ancestor, so repair both sides before rechecking the base.
                need_main = true;
                need_branch = true;
            }
        }
        if !need_main && !need_branch {
            return Ok(());
        }
        if !mirror.join("HEAD").is_file() {
            if let Some(missing) = &merge_base_missing {
                return Err(format!(
                    "judge merge-base content {missing} is missing and mirror has no HEAD"
                ));
            }
            if let JudgeD6Side::MissingCasObject(error) = &main_state {
                return Err(error.clone());
            }
            if let JudgeD6Side::MissingCasObject(error) = &branch_state {
                return Err(error.clone());
            }
            return Ok(());
        }
        if need_main {
            Self::import_missing_main(d6, mirror, main)?;
        }
        if need_branch {
            Self::import_missing_branch(d6, mirror, branch, tracking_ref)?;
        }
        // A still-absent row remains the caller's fail-closed D6 read, but a
        // recorded row whose CAS is still gone must never be swallowed.
        if need_main
            && let JudgeD6Side::MissingCasObject(error) =
                Self::lookup_judge_d6_side(d6, main, &mut verified_commits, &mut complete_objects)?
        {
            return Err(error);
        }
        if need_branch
            && let JudgeD6Side::MissingCasObject(error) = Self::lookup_judge_d6_side(
                d6,
                branch,
                &mut verified_commits,
                &mut complete_objects,
            )?
        {
            return Err(error);
        }
        if merge_base_missing.is_some()
            && let Some((main_id, branch_id)) = &merge_base_pair
        {
            let still_missing =
                Self::missing_judge_merge_base(d6, main_id, branch_id, &mut complete_objects)?;
            if let Some(missing) = still_missing {
                return Err(format!(
                    "judge merge-base content {missing} is still missing after import"
                ));
            }
        }
        Ok(())
    }

    /// Return a missing merge-base commit/tree/blob description, or `None`
    /// when there is no distinct single base to verify. Criss-cross and
    /// unrelated histories are left to the downstream merge engine.
    fn missing_judge_merge_base<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        main: &spawn_cas::Digest,
        branch: &spawn_cas::Digest,
        complete_objects: &mut spawn_host::VerifiedCasObjects,
    ) -> Result<Option<String>, String> {
        use spawn_host::merkle_merge::MergeBaseError;

        let base = match spawn_host::merkle_merge::find_single_merge_base(d6.store(), main, branch)
        {
            Ok(base) => base,
            Err(
                MergeBaseError::NoCommonAncestor { .. } | MergeBaseError::MultipleMergeBases { .. },
            ) => return Ok(None),
            Err(MergeBaseError::Store(spawn_host::D6StoreError::Cas(error)))
                if error.is_not_found()
                    || error.is_mismatch()
                    || matches!(
                        &error,
                        spawn_cas::CasError::TooLarge { .. } | spawn_cas::CasError::BadFormat(_)
                    ) =>
            {
                return Ok(Some("commit".to_string()));
            }
            Err(error) => return Err(error.to_string()),
        };
        if &base == main || &base == branch {
            return Ok(None);
        }
        let commit = match d6.store().cas().get_commit_object(&base) {
            Ok(commit) => commit,
            Err(error)
                if error.is_not_found()
                    || error.is_mismatch()
                    || matches!(
                        &error,
                        spawn_cas::CasError::TooLarge { .. } | spawn_cas::CasError::BadFormat(_)
                    ) =>
            {
                return Ok(Some(base.to_string()));
            }
            Err(error) => return Err(error.to_string()),
        };
        match d6
            .store()
            .missing_object(&base, commit.tree(), complete_objects)
        {
            Ok(None) => Ok(None),
            Ok(Some(missing)) => Ok(Some(missing.to_string())),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Import an externally advanced `main` after proving its commit exists
    /// in the held mirror. The border adapter never moves an existing D6 main
    /// ref.
    fn import_missing_main<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        mirror: &Path,
        main: &str,
    ) -> Result<(), String> {
        let hold = sources::hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
        let present = sources::controller_git()
            .arg("--git-dir")
            .arg(mirror)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{main}^{{commit}}"),
            ])
            .output()
            .map_err(|error| format!("resolve judge d6 sync main {main}: {error}"))?;
        if !present.stderr.is_empty() {
            return Err(format!(
                "resolve judge d6 sync main {main} in mirror {} failed with {}: {}",
                mirror.display(),
                present.status,
                String::from_utf8_lossy(&present.stderr).trim()
            ));
        }
        match present.status.code() {
            Some(0) => {}
            Some(1) => {
                drop(hold);
                return Ok(());
            }
            _ => {
                return Err(format!(
                    "resolve judge d6 sync main {main} in mirror {} failed with {}: {}",
                    mirror.display(),
                    present.status,
                    String::from_utf8_lossy(&present.stderr).trim()
                ));
            }
        }
        spawn_host::GitBorderAdapter::new()
            .import_bare_repo(
                d6.store(),
                d6.ledger().as_ref(),
                d6.project_name(),
                mirror,
                "judge d6 sync",
            )
            .map_err(|error| {
                format!(
                    "import judge d6 sync main {main} into D6 project {}: {error}",
                    d6.project_name()
                )
            })?;
        drop(hold);
        Ok(())
    }

    /// Import a missing candidate only when a live ref pins it. A tracking
    /// ref imports its direct tip so this project's mirror reaches reused
    /// canonical ancestors; a public head/tag gets the full ref import.
    fn import_missing_branch<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        mirror: &Path,
        branch: &str,
        tracking_ref: Option<&str>,
    ) -> Result<(), String> {
        if spawn_cas::GitOid::parse_hex(branch).is_err() {
            return Ok(());
        }
        let hold = sources::hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
        if !Self::rev_object_is_commit(mirror, branch)? {
            drop(hold);
            return Ok(());
        }
        let Some(pinned) = Self::pinned_judge_branch_ref(mirror, branch, tracking_ref)? else {
            drop(hold);
            return Ok(());
        };
        Self::import_pinned_judge_branch(d6, mirror, branch, pinned)?;
        drop(hold);
        Ok(())
    }

    /// Import a previously captured live pin. Public-ref imports reconcile
    /// the full-repo report against the exact captured tip before falling
    /// back to a commit-only import.
    fn import_pinned_judge_branch<L: spawn_host::RefLedger>(
        d6: &spawn_host::d6_workspace::D6Workspace<L>,
        mirror: &Path,
        branch: &str,
        pinned: JudgeBranchPin,
    ) -> Result<(), String> {
        let pin_name = match &pinned {
            JudgeBranchPin::TrackingRef { ref_name, .. }
            | JudgeBranchPin::PublicRef { ref_name, .. } => ref_name.clone(),
        };
        let adapter = spawn_host::GitBorderAdapter::new();
        let imported = match pinned {
            JudgeBranchPin::TrackingRef { ref_name, tip_oid } => adapter
                .import_bare_commit(
                    d6.store(),
                    d6.ledger().as_ref(),
                    d6.project_name(),
                    mirror,
                    tip_oid,
                    &ref_name,
                )
                .map(|_| ()),
            JudgeBranchPin::PublicRef { ref_name, tip_oid } => {
                match adapter.import_bare_repo(
                    d6.store(),
                    d6.ledger().as_ref(),
                    d6.project_name(),
                    mirror,
                    "judge d6 sync",
                ) {
                    Ok(report) => {
                        // The ref may have moved between pinning and the shared
                        // mirror hold. Accept the report only when this exact
                        // ref still names the captured tip; otherwise import
                        // that tip directly below.
                        if report
                            .refs
                            .iter()
                            .any(|r| r.git_ref == ref_name && r.git_oid == tip_oid)
                        {
                            Ok(())
                        } else {
                            adapter
                                .import_bare_commit(
                                    d6.store(),
                                    d6.ledger().as_ref(),
                                    d6.project_name(),
                                    mirror,
                                    tip_oid,
                                    &ref_name,
                                )
                                .map(|_| ())
                        }
                    }
                    Err(spawn_host::D6StoreError::OidMismatch { what: "ref", .. }) => adapter
                        .import_bare_commit(
                            d6.store(),
                            d6.ledger().as_ref(),
                            d6.project_name(),
                            mirror,
                            tip_oid,
                            &ref_name,
                        )
                        .map(|_| ()),
                    Err(error) => Err(error),
                }
            }
        };
        imported.map_err(|error| {
            format!(
                "import judge d6 sync branch {branch} from {pin_name} into D6 project {}: {error}",
                d6.project_name()
            )
        })
    }

    /// Whether `rev` names a commit object present in `mirror`. A missing or
    /// non-commit object is a safe no-op; failure to execute Git is an error.
    fn rev_object_is_commit(mirror: &Path, rev: &str) -> Result<bool, String> {
        let out = sources::controller_git()
            .arg("--git-dir")
            .arg(mirror)
            .args(["cat-file", "-t", rev])
            .output()
            .map_err(|error| format!("git cat-file -t {rev}: {error}"))?;
        if out.status.success() && out.stderr.is_empty() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim() == "commit");
        }
        if out.status.success() {
            return Err(format!(
                "git cat-file -t {rev} emitted warnings in mirror {}: {}",
                mirror.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }

        // `cat-file` uses 128 for both an absent object and a broken mirror.
        // `rev-parse --verify --quiet` uses 1 only for an unresolvable name;
        // repository, object-read and spawn failures remain errors.
        let resolved = sources::controller_git()
            .arg("--git-dir")
            .arg(mirror)
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(format!("{rev}^{{commit}}"))
            .output()
            .map_err(|error| format!("resolve judge branch object {rev}: {error}"))?;
        match resolved.status.code() {
            Some(1) if resolved.stderr.is_empty() => Ok(false),
            _ => Err(format!(
                "git cat-file -t {rev} failed in mirror {} with {}: {}",
                mirror.display(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    fn tracking_judge_branch_pin(
        mirror: &Path,
        branch: &str,
        tracking: &str,
    ) -> Result<Option<JudgeBranchPin>, String> {
        let rev_parse = |spec: &str| -> Result<Option<String>, String> {
            let out = sources::controller_git()
                .arg("--git-dir")
                .arg(mirror)
                .args(["rev-parse", "--verify", "--quiet"])
                .arg(spec)
                .output()
                .map_err(|error| format!("resolve judge tracking ref {tracking}: {error}"))?;
            if !out.stderr.is_empty() {
                return Err(format!(
                    "resolve judge tracking ref {tracking} failed with {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            match out.status.code() {
                Some(0) => Ok(Some(
                    String::from_utf8_lossy(&out.stdout).trim().to_string(),
                )),
                Some(1) => Ok(None),
                _ => Err(format!(
                    "resolve judge tracking ref {tracking} failed with {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                )),
            }
        };
        let peeled_spec = format!("{tracking}^{{commit}}");
        if let (Some(direct_oid), Some(peeled_oid)) =
            (rev_parse(tracking)?, rev_parse(&peeled_spec)?)
            && direct_oid == peeled_oid
            && let Ok(tip_oid) = spawn_cas::GitOid::parse_hex(&direct_oid)
        {
            let reaches_branch = if direct_oid == branch {
                true
            } else {
                let out = sources::controller_git()
                    .arg("--git-dir")
                    .arg(mirror)
                    .args(["merge-base", "--is-ancestor", branch, &direct_oid])
                    .output()
                    .map_err(|error| {
                        format!("check whether {tracking} contains judge branch {branch}: {error}")
                    })?;
                match out.status.code() {
                    Some(0) => true,
                    Some(1) => false,
                    _ => {
                        return Err(format!(
                            "check whether {tracking} contains judge branch {branch} failed \
                             with {}: {}",
                            out.status,
                            String::from_utf8_lossy(&out.stderr).trim()
                        ));
                    }
                }
            };
            if reaches_branch {
                return Ok(Some(JudgeBranchPin::TrackingRef {
                    ref_name: tracking.to_string(),
                    tip_oid,
                }));
            }
        }
        Ok(None)
    }

    fn peel_nested_judge_tag(
        mirror: &Path,
        tag_oid: &str,
    ) -> Result<Option<spawn_cas::GitOid>, String> {
        let resolved = sources::controller_git()
            .arg("--git-dir")
            .arg(mirror)
            .args(["rev-parse", "--verify"])
            .arg(format!("{tag_oid}^{{}}"))
            .output()
            .map_err(|error| format!("resolve nested judge tag {tag_oid}: {error}"))?;
        if !resolved.status.success() || !resolved.stderr.is_empty() {
            return Err(format!(
                "resolve nested judge tag {tag_oid} in mirror {} failed with {}: {}",
                mirror.display(),
                resolved.status,
                String::from_utf8_lossy(&resolved.stderr).trim()
            ));
        }
        let final_oid = String::from_utf8_lossy(&resolved.stdout).trim().to_string();
        let kind = sources::controller_git()
            .arg("--git-dir")
            .arg(mirror)
            .args(["cat-file", "-t", &final_oid])
            .output()
            .map_err(|error| format!("inspect nested judge tag {tag_oid}: {error}"))?;
        if !kind.status.success() || !kind.stderr.is_empty() {
            return Err(format!(
                "inspect nested judge tag {tag_oid} in mirror {} failed with {}: {}",
                mirror.display(),
                kind.status,
                String::from_utf8_lossy(&kind.stderr).trim()
            ));
        }
        match String::from_utf8_lossy(&kind.stdout).trim() {
            "commit" => spawn_cas::GitOid::parse_hex(&final_oid)
                .map(Some)
                .map_err(|error| format!("invalid nested judge tag tip {final_oid}: {error}")),
            "tree" | "blob" => Ok(None),
            other => Err(format!(
                "nested judge tag {tag_oid} peeled to unsupported object type {other:?}"
            )),
        }
    }

    /// A live ref that reaches `branch`: the judge's own commit tracking ref
    /// first, then any head or tag. An unreachable or unpinned object is `None`.
    fn pinned_judge_branch_ref(
        mirror: &Path,
        branch: &str,
        tracking_ref: Option<&str>,
    ) -> Result<Option<JudgeBranchPin>, String> {
        if let Some(tracking) = tracking_ref
            && let Some(pin) = Self::tracking_judge_branch_pin(mirror, branch, tracking)?
        {
            return Ok(Some(pin));
        }

        let out = sources::controller_git()
            .arg("--git-dir")
            .arg(mirror)
            .args([
                "for-each-ref",
                "--count=1",
                "--format=%(refname)%00%(objecttype)%00%(objectname)%00%(*objecttype)%00%(*objectname)",
                &format!("--contains={branch}"),
                "refs/heads",
                "refs/tags",
            ])
            .output()
            .map_err(|error| format!("find a head or tag containing {branch}: {error}"))?;
        if !out.status.success() || !out.stderr.is_empty() {
            return Err(format!(
                "find a head or tag containing {branch} failed with {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(line) = stdout.lines().find(|line| !line.is_empty()) {
            let fields: Vec<&str> = line.split('\0').collect();
            let [ref_name, object_type, object_hex, peeled_type, peeled_hex] = fields.as_slice()
            else {
                return Err(format!(
                    "malformed for-each-ref output while finding a public ref containing {branch}"
                ));
            };
            // An annotated tag names its tag object; its one-level peeled
            // field is the commit the import must capture exactly. Git 2.39
            // does not recursively peel nested tags in this format.
            let tip_oid = match (*object_type, *peeled_type) {
                ("commit", _) => spawn_cas::GitOid::parse_hex(object_hex).map_err(|error| {
                    format!("invalid public ref tip {object_hex} for {ref_name}: {error}")
                })?,
                ("tag", "commit") => spawn_cas::GitOid::parse_hex(peeled_hex).map_err(|error| {
                    format!("invalid public tag tip {peeled_hex} for {ref_name}: {error}")
                })?,
                ("tag", "tag") => {
                    let Some(oid) = Self::peel_nested_judge_tag(mirror, peeled_hex)? else {
                        return Ok(None);
                    };
                    oid
                }
                ("tag", "tree" | "blob") | ("tree" | "blob", _) => return Ok(None),
                _ => {
                    return Err(format!(
                        "unsupported public ref object types {object_type:?}/{peeled_type:?} \
                         for {ref_name}"
                    ));
                }
            };
            return Ok(Some(JudgeBranchPin::PublicRef {
                ref_name: (*ref_name).to_string(),
                tip_oid,
            }));
        }
        Ok(None)
    }

    /// Judge `branch`, the agent's pushed head already in the mirror (`None`:
    /// the agent has nothing to land).
    #[allow(clippy::too_many_arguments)]
    fn judge_pushed(
        &self,
        store: &Arc<PostgresStore>,
        mirror: &Path,
        source: &str,
        main: &str,
        mission: &Mission,
        count: u32,
        task: &Task,
        branch: Option<&str>,
        jobs: Option<usize>,
    ) -> Result<(), String> {
        let repo = sources::open_workspace_store_readonly(mirror, &self.root, store)?;
        // An externally advanced main or a remote-returned worker head may
        // be absent from the RefLedger while the other side is already in it.
        // Import main from the mirror, or a candidate pinned by this task's
        // private tracking ref/head/tag, so the missing revision resolves on
        // the D6 conflict/landing paths. Missing CAS content is rehydrated from
        // a live Git pin and otherwise fails closed; both absent/complete and
        // unpinned candidates retain their existing behavior.
        Self::sync_judge_main_into_d6(
            repo.d6_workspace(),
            mirror,
            main,
            branch,
            Some(&integrator_ref(&task.agent_id)),
        )?;
        if matches!(
            Self::lookup_d6_snapshot(repo.d6_workspace(), main)?,
            D6SnapshotLookup::Found(_)
        ) {
            return self.judge_pushed_using(
                store,
                mirror,
                source,
                main,
                mission,
                count,
                task,
                branch,
                jobs,
                |_mirror_path, base, head, message| {
                    Self::d6_landing_candidate(repo.d6_workspace(), base, head, message)
                },
            );
        }
        self.judge_pushed_using(
            store,
            mirror,
            source,
            main,
            mission,
            count,
            task,
            branch,
            jobs,
            landing_candidate,
        )
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn judge_pushed_using(
        &self,
        store: &Arc<PostgresStore>,
        mirror: &Path,
        source: &str,
        main: &str,
        mission: &Mission,
        count: u32,
        task: &Task,
        branch: Option<&str>,
        jobs: Option<usize>,
        landing: impl FnOnce(&str, &str, &str, &str) -> Result<Option<String>, String>,
    ) -> Result<(), String> {
        let scenarios = Path::new(&mission.gate);
        // Read only: the integrator opens the configured workspace backend without claiming root.
        let repo = sources::open_workspace_store_readonly(mirror, &self.root, store)?;
        // The checks the candidate's gate run saw fail once and pass again
        // (its verdict's `flakes`), carried on whichever record this judging
        // writes: set once the run has a verdict.
        let flakes: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        // The scenarios the gate found main red on (its verdict's
        // `main_red_scenarios`: solved on an ancestor of this base, unsolved
        // on it), carried the same way: alerts/missions.rs opens `scenario_red` from
        // them and clears it when a later gate of the mission no longer
        // names one.
        let red_scenarios: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        // `quarantined`: the regressions the owner's list kept from running
        // (gate.sh), named on the record so a gate that judged without them
        // says so.
        let quarantined: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        // `passed` and `reused`: the regressions that passed in the gate (run
        // on the candidate, or taken from the base's cache as solved), which
        // clear a validator alert (crate::alerts, `validator_defect`).
        let passed: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        let reused: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        let verified_tests: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        let impacted_crates: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        // A gate on a main that is red (design-main-red.md) runs only as a
        // probe ([`Integrator::red_holds`]): its record says so.
        let probe = mission.red.as_ref().is_some_and(|red| red.main == main);
        // Where main is now, read once per judging after the gate ends (one
        // `ls-remote`), by whichever of the main_red record and `gated` asks
        // first; the error when it could not be read.
        let moved: std::cell::OnceCell<Result<Option<String>, String>> = std::cell::OnceCell::new();
        let main_now = || moved.get_or_init(|| main_moved(source, main)).clone();
        // What the candidate's gate run judged and where (objective 035's
        // `inputs` and `env`, [`inputs`]), carried on the record of the
        // verdict it gave: set as that run starts (`env` once it ended).
        let bound: std::cell::RefCell<Option<(Value, Value)>> = std::cell::RefCell::new(None);
        // Until a gate runs, what is known (the base, the candidate once
        // there is one), and the head's `inputs` when the head is judged
        // alone too.
        let known: std::cell::RefCell<Value> =
            std::cell::RefCell::new(inputs::known(Some(main), None));
        let head_inputs: std::cell::RefCell<Option<Value>> = std::cell::RefCell::new(None);
        // A `stale` record judged nothing: what is known, no environment.
        let superseded = |record: &mut Value| {
            let candidate = known.borrow()["candidate"].as_str().map(str::to_string);
            record["inputs"] = inputs::known(Some(main), candidate.as_deref());
            record["env"] = Value::Null;
        };
        let gated = |verdict: &str, extra: Value| -> Result<(), String> {
            // Stopped for an owner's urgent landing (D2): whatever the gate
            // found but an acceptance (which lands as usual), the judging is
            // discarded by that request, `stale`, counted nowhere, and the
            // task is judged again on the main the owner lands.
            if verdict != "accepted"
                && let Some((request, reason)) = self.stop.as_ref().and_then(|stop| stop.by())
            {
                let mut discarded = json!({"type": "task.gated", "id": task.id,
                "verdict": "stale", "found": "discarded", "revision": task.revisions,
                "base": main, "scenarios": count, "scenario_names": mission.scenarios_now,
                "request": request,
                "reason": format!(
                    "discarded by the owner's urgent landing (request {request}){}",
                    reason.map(|reason| format!(": {reason}")).unwrap_or_default()
                )});
                if let Some(log) = extra.get("log") {
                    discarded["log"] = log.clone();
                }
                superseded(&mut discarded);
                record(store, &discarded)?;
                println!(
                    "integrate: task {} gated: stale (discarded by the owner's request {request})",
                    task.id
                );
                return Ok(());
            }
            let mut unread = None;
            // Main moved while the gate ran: what it found is about a main
            // that is no longer main, so it is `stale`, judged again on the
            // new one, before anything is counted (the cap below, the abort
            // halt). An `accepted` keeps the landing's compare-and-swap as
            // its guard ([`land`]). A parameter error does not depend on main
            // and must keep its bounded abort classification. A reaped adopter
            // has no outcome of its own to supersede either: its abort must
            // reach the judging-id dedup even when the first outcome landed main.
            let reaped =
                verdict == "aborted" && extra["reason"] == aborted(&GateFailure::Reaped)["reason"];
            let now = if verdict == "accepted"
                || reaped
                || extra["evidence"].as_str() == Some("parameter_error")
            {
                None
            } else {
                main_now().unwrap_or_else(|error| {
                    eprintln!("integrate: task {}: where main is now: {error}", task.id);
                    unread = Some(error);
                    None
                })
            };
            if let Some(now) = now {
                let reason = extra["reason"].as_str().unwrap_or_default();
                let mut stale = stale_on_main_move(main, &now, verdict, reason);
                stale["id"] = json!(task.id);
                stale["revision"] = json!(task.revisions);
                stale["scenarios"] = json!(count);
                stale["scenario_names"] = json!(mission.scenarios_now);
                if let Some(log) = extra.get("log") {
                    stale["log"] = log.clone();
                }
                superseded(&mut stale);
                record(store, &stale)?;
                println!(
                    "integrate: task {} gated: stale ({verdict} on {}, main is {} now)",
                    task.id,
                    short_commit(main),
                    short_commit(&now)
                );
                return Ok(());
            }
            // A host fault past the cap for this revision counts as an abort
            // ([`HOST_FAULT_CAP`]). Only a fault that may be the candidate's
            // does: a base-only one (the gate's fact `on` `base`) comes
            // before any candidate code, and one on the candidate and the
            // base fails on main too; neither counts toward a halt, so
            // neither reaches the cap nor is ever capped.
            let (verdict, extra) = if verdict == "host_fault" && !base_only_fault(&extra) {
                let faults = store
                    .task_host_faults(task.id, i64::from(task.revisions), main)
                    .map_err(|error| error.to_string())?;
                if faults >= i64::from(self.host.cap) {
                    (
                        "aborted",
                        capped_host_fault(task, main, faults, self.host.cap, extra),
                    )
                } else {
                    (verdict, extra)
                }
            } else {
                (verdict, extra)
            };
            let mut record_value = json!({"type": "task.gated", "id": task.id, "verdict": verdict,
                                          "revision": task.revisions, "base": main,
                                          "scenarios": count,
                                          "scenario_names": mission.scenarios_now});
            // Infrastructure aborts (exit 3 / setup refusal, including the
            // host-fault cap converted to an abort) get the controlled
            // 15/60/180 s backoff the ledger stamps as `due_ms` and folds
            // into `gate_abort_due_ms`; the next passes' gate_wait spaces the
            // hits so three cannot weld the mission halt inside a minute.
            // The mission snapshot predates this record's fold, so the new
            // streak is the folded count plus this verdict.
            if verdict == "aborted" {
                let streak = mission.gate_aborts.saturating_add(1);
                let backoff_text = crate::config::env_value("SPAWN_GATE_ABORT_BACKOFF_SECS");
                record_value["backoff_ms"] =
                    json!(abort_backoff_ms(streak, backoff_text.as_deref()));
            }
            // The project whose snapshots the gate judged: `spawn_ref_land_main`
            // lands only that project's main, so an accepted verdict for one
            // mission's task can never advance another mission's main.
            record_value["project"] = json!(repo.d6_workspace().project_name());
            if let (Some(target), Some(extra)) = (record_value.as_object_mut(), extra.as_object()) {
                target.extend(extra.clone());
            }
            if !flakes.borrow().is_empty() {
                record_value["flakes"] = json!(*flakes.borrow());
            }
            if !quarantined.borrow().is_empty() {
                record_value["quarantined"] = json!(*quarantined.borrow());
            }
            if !passed.borrow().is_empty() {
                record_value["passed"] = json!(*passed.borrow());
            }
            if !reused.borrow().is_empty() {
                record_value["reused"] = json!(*reused.borrow());
            }
            if !verified_tests.borrow().is_empty() {
                record_value["verified_tests"] = json!(*verified_tests.borrow());
            }
            if !impacted_crates.borrow().is_empty() {
                record_value["impacted_crates"] = json!(*impacted_crates.borrow());
            }
            if !red_scenarios.borrow().is_empty() {
                record_value["main_red_scenarios"] = json!(*red_scenarios.borrow());
            }
            if probe {
                record_value["probe"] = json!(true);
            }
            // Main could not be read: the verdict as found, and the record
            // says main was never checked.
            if let Some(error) = unread {
                record_value["main_read"] = json!(error);
            }
            if let Some((inputs, env)) = bound.borrow().as_ref() {
                record_value["inputs"] = inputs.clone();
                record_value["env"] = env.clone();
            } else {
                record_value["inputs"] = known.borrow().clone();
                record_value["env"] = Value::Null;
            }
            if let Some(head) = head_inputs.borrow().clone() {
                record_value["head_inputs"] = head;
            }
            if verdict == "accepted" {
                let mut prepared =
                    judging::named(&crate::integrate::bound(&record_value)).into_owned();
                attach_gate_attestation(
                    store,
                    repo.d6_workspace().store().as_ref(),
                    task.id,
                    &mut prepared,
                )?;
                record_value = prepared;
            }
            // A quality rejection steps the rework up in the verdict's own
            // statement (agent grading, [`record_gated`]).
            let rerouted = record_gated(store, &record_value)?;
            println!("integrate: task {} gated: {verdict}", task.id);
            if let Some(rerouted) = rerouted {
                println!(
                    "integrate: task {} rerouted to preset {} ({}) for its rework",
                    task.id, rerouted["preset_id"], rerouted["routed_difficulty"]
                );
            }
            Ok(())
        };
        let rejected = |reason: &str, log: &str| gated("rejected", rejected_fields(reason, log));

        // Invalid trusted inputs become bounded aborts before any git work.
        // Returning an error here would record nothing and retry forever.
        if let Err(error) = gate::validate_revision("base", main) {
            return gated("aborted", aborted(&GateFailure::Parameter(error)));
        }
        // A contract whose evidence no script of the gate can give is not
        // judged: its attestation would fail on every run, each a host fault
        // until the aborts halt the mission. It goes back, counted nowhere
        // (`conflict`), and the dispatcher yields it while its objective
        // waits for the frontier planner's repair.
        if let Some(script) = crate::objectives::gaps::contract_gap(store, task.id, scenarios)? {
            let note = format!(
                "gate {} lacks {script}, which this task's contract accepts on: no gate run \
                 can accept it until the objective's check is repaired",
                mission.gate
            );
            return gated(
                "conflict",
                json!({"note": note, "reason": note, "gate_missing": script}),
            );
        }
        let mirror_path = mirror.to_string_lossy().to_string();
        let Some(branch) = branch.map(str::to_string) else {
            return rejected("the worker has no branch to land", "");
        };
        let scenario = task_scenario(scenarios, task.scenario.as_deref());
        let tree_of = |commit: &str| Self::store_tree_id(&repo, &mirror_path, commit);
        // An adopted judging (gate v2 step 2, D5) judges the candidate its
        // gate already runs on, as judging.json names it: the checks before
        // a gate were made when it started, and the candidate, a merge made
        // then, would not come out the same.
        let candidate = if let Some(adopted) = &self.adopted {
            if let Err(error) = gate::validate_revision("candidate", &adopted.candidate) {
                return gated("aborted", aborted(&GateFailure::Parameter(error)));
            }
            known.replace(inputs::known(Some(main), Some(&adopted.candidate)));
            adopted.candidate.clone()
        } else {
            // A merge of main whose markers are not resolved is not judged: the
            // markers could land, and a file rewritten instead of resolved would
            // revert main.
            let marked = Self::store_conflict_markers(&repo, &mirror_path, main, &branch)?;
            if let Some(note) = markers_note(
                Self::store_has_pending_merge(&repo, &task.agent_id),
                &marked,
            ) {
                // Markers of an earlier merge, still in the branch: the
                // worker has them to resolve.
                return gated("conflict", json!({ "note": note, "merge": "pending" }));
            }
            let message = landing_message(task, &branch);
            let Some(candidate) = landing(&mirror_path, main, &branch, &message)? else {
                // The worker cannot merge main itself: merge it into the
                // workspace now, while the worker waits for this verdict, so
                // the note names what it has to resolve.
                let merge =
                    main_merge::merge_main(store, &self.root, &task.agent_id, &task.session_id);
                println!(
                    "integrate: task {}: main into its workspace: {merge:?}",
                    task.id
                );
                // A remote task's main fold already happened at dispatch and
                // its prompt carries the sync block; the local-workspace
                // merge (normally `NotMounted` for a node session) must not
                // append the resident-worker paragraph.
                let remote_job = store
                    .task_remote_facts(task.id)
                    .map_err(|error| error.to_string())?
                    .and_then(|facts| {
                        facts
                            .get("remote_job")
                            .and_then(Value::as_str)
                            .filter(|job| !job.is_empty())
                            .map(str::to_string)
                    });
                let note = match remote_job {
                    Some(_) => main_merge::conflict_note_remote(main, &merge),
                    None => main_merge::conflict_note(main, &merge),
                };
                return gated("conflict", json!({"note": note, "merge": merge.kind()}));
            };
            if let Err(error) = gate::validate_revision("candidate", &candidate) {
                return gated("aborted", aborted(&GateFailure::Parameter(error)));
            }
            known.replace(inputs::known(Some(main), Some(&candidate)));
            // A candidate equal to main in an objective mission is not judged
            // here: the gate's base check answers what it means before it builds
            // anything (a scenario that passes on the base is the objective
            // solved there, not a failed task; a scenario that fails there is a
            // rejection like any other). Mission 4's task 182 was rejected three
            // times for "the work changes nothing on main" when the owner batch
            // had already landed the behaviour (three rejections then halted
            // the mission; they no longer halt anything).
            if tree_of(&candidate)? == tree_of(main)? && task.objective.is_none() {
                return rejected("the work changes nothing on main", "");
            }
            let patch_limit = max_patch_bytes();
            let patch_len =
                Self::store_patch_len(&repo, &mirror_path, main, &candidate, patch_limit)?;
            if patch_len > patch_limit {
                return rejected(
                    &format!(
                        "the patch is larger than {}",
                        patch_bytes_words(patch_limit)
                    ),
                    "",
                );
            }
            // The host's room, measured now, before any gate starts: a gate
            // must never be how the integrator learns the host had none. A gate
            // that gets no test database has none to probe. A control plane
            // that judges no gate here measures nothing for one (AR-5C §3.2
            // item 6): its own room says nothing of a node's.
            if self.remote.judges_here() {
                let room = if needs_test_database(scenarios) {
                    self.room.clone()
                } else {
                    self.room.without_test_database()
                };
                match room.check(&self.gate_env) {
                    Ok(checks) => println!(
                        "integrate: task {}: room to judge: {}",
                        task.id,
                        checks.lines().collect::<Vec<_>>().join("; ")
                    ),
                    Err(RoomFailure::Short { short, log }) => {
                        println!(
                            "integrate: task {}: no room to judge now ({}); the gate does not \
                             run",
                            task.id,
                            short.check()
                        );
                        return gated(
                            "no_room",
                            short_of_room(mission, task.id, &short, &log, database_now(store)?),
                        );
                    }
                    Err(RoomFailure::Bad(reason)) => {
                        return gated("aborted", json!({ "reason": reason }));
                    }
                }
            }
            // What a later integrator needs to adopt this judging's gate,
            // written before it starts.
            judging::describe(&json!({"candidate": candidate, "branch": branch}))?;
            candidate
        };
        match try_pre_gate_contract_hygiene(&PreGateHygieneRequest {
            store: store.as_ref(),
            repo: &repo,
            mirror,
            mirror_path: &mirror_path,
            task_id: task.id,
            main,
            candidate: &candidate,
        })? {
            PreGateHygieneOutcome::Pass { impacted } => {
                impacted_crates.replace(impacted);
            }
            PreGateHygieneOutcome::Rejected(reason) => {
                return rejected(&reason, "");
            }
        }
        // The gate reads the mirror. A D6-native candidate is in the ledger
        // and CAS only ([`Self::d6_landing_candidate`]), so the border puts
        // it there first; a git-side one ([`landing_candidate`]) is there
        // already and the probe is one `cat-file`.
        materialize_candidate(store, &self.root, mirror, &candidate)?;
        let mut gate_env = self.judging_env(scenarios, jobs);
        // Main of the source is red on a check and this judging is of a
        // candidate on that same red main (the `RedHold::Probe` path,
        // issue #373): the candidate is judged under RED_UNSOLVED diff
        // semantics exactly like an owner's push during a red main — the
        // red's own shared failures are the diff baseline and are excused,
        // while a test the candidate newly fails is a regression. We do NOT
        // set SPAWN_GATE_BASE_CHECK here: the base pre-check would stop at
        // the red before building the candidate (exit 6 `main_red`), which is
        // precisely the #373 dead end where a fix for main's red can never be
        // judged. When the red row names a main that has since moved, the
        // candidate's base is the new main and the red scenario is instead
        // run as the BASE_CHECK confirmation: green writes `base_check` and
        // clears the row (`source.main_green`), still red folds a new
        // `source.main_red` forward.
        let base_check_target =
            base_check_target_for_judging(store, mission, source, main, scenarios, probe);
        gate_env.retain(|(name, _)| {
            name != "SPAWN_GATE_BASE_CHECK" && name != "SPAWN_GATE_RED_UNSOLVED"
        });
        if probe {
            gate_env.push(("SPAWN_GATE_RED_UNSOLVED".to_string(), "1".to_string()));
        } else if let Some(scenario) = &base_check_target {
            gate_env.push(("SPAWN_GATE_BASE_CHECK".to_string(), scenario.clone()));
        }
        let gate_path = pinned(&resolve_gate_script(&self.gate, scenarios));
        // The head's re-judgings ([`rejection`]) run on an older base, where
        // neither the red check on main nor the red-unsolved diff says
        // anything about that base: strip both flags for the head run.
        let head_env: Vec<(String, String)> = gate_env
            .iter()
            .filter(|(name, _)| {
                name != "SPAWN_GATE_BASE_CHECK" && name != "SPAWN_GATE_RED_UNSOLVED"
            })
            .cloned()
            .collect();
        gate_env.retain(|(name, _)| name != "SPAWN_GATE_IMPACTED_CRATES");
        if !impacted_crates.borrow().is_empty() {
            gate_env.push((
                "SPAWN_GATE_IMPACTED_CRATES".to_string(),
                impacted_crates.borrow().join(","),
            ));
        }
        // Only a gate that runs on the test database can fail because it
        // did: a mission whose gate needs none ([`NO_TEST_DATABASE`]) has no
        // host faults, and the test server's log says nothing about it.
        let test_database = needs_test_database(scenarios);
        let run_gate = |base: &str, judged: &str| {
            // SPAWN_GATE_REMOTE=node-required: the head alone is judged on a
            // node too ([`Self::head_on_node`]), never a gate on this host;
            // with no node's verdict its re-judging ends refused (an abort
            // naming remote_required).
            if let Some(refused) = self.remote.refusal("the head's re-judging") {
                let on_node = self.head_on_node(
                    store,
                    task,
                    &remote::HeadRequest {
                        mirror,
                        base,
                        head: judged,
                        scenarios,
                        scenario: scenario.as_deref(),
                        gate_env: &head_env,
                        test_database,
                        required_labels: &mission.node_labels,
                    },
                );
                return match on_node {
                    Some(Ok((verdict, given))) => {
                        head_inputs.replace(Some(given));
                        Ok(verdict)
                    }
                    Some(Err(failure)) => Err(failure),
                    None => {
                        println!(
                            "integrate: task {}: the head {} alone not judged (remote_required)",
                            task.id,
                            judged.get(..12).unwrap_or(judged)
                        );
                        Err(refused)
                    }
                };
            }
            // The head's run is bound as the candidate's is: read just
            // before its gate starts.
            head_inputs.replace(Some(inputs::read(
                base,
                judged,
                scenarios,
                scenario.as_deref(),
            )));
            gate::judge(
                &gate_path,
                mirror,
                base,
                judged,
                scenarios,
                scenario.as_deref(),
                &head_env,
                gate_wall_clock(),
                &self.host_load_env,
            )
        };
        // The candidate's gate run, measured: a crash in the test
        // database's log counts only inside this window (an adopted gate's
        // from when it started).
        let started = self
            .adopted
            .as_ref()
            .map_or_else(now_ms, |adopted| adopted.started_ms);
        let given = inputs::read(main, &candidate, scenarios, scenario.as_deref());
        bound.replace(Some((given.clone(), Value::Null)));
        // SPAWN_GATE_REMOTE=node: the candidate's gate on a node first, its
        // verdict believed by M3a or M3b; anything else is judged here, as
        // without it ([`Judge::remote_primary`]).
        let d6 = repo.d6_workspace();
        let d6_border = match Self::lookup_d6_snapshot(d6, main)? {
            D6SnapshotLookup::Found(_) => {
                Some((Arc::clone(d6.store()), Arc::clone(&**d6.ledger())))
            }
            D6SnapshotLookup::NotInD6 => None,
        };
        let gate_script_sha256 = inputs::gate_script_sha256(&gate_path);
        let remote = self.remote_primary(
            store,
            mirror,
            main,
            &candidate,
            scenarios,
            scenario.as_deref(),
            &gate_env,
            task,
            test_database,
            &mission.node_labels,
            d6_border,
        );
        let (judged, base_check) = if let Some(mut remote) = remote {
            inputs::with_gate_script_sha256(&mut remote.env, gate_script_sha256.as_deref());
            bound.replace(Some((remote.given, remote.env)));
            (remote.judged, remote.base_check)
        } else {
            let (judged, base_check) = gate::judge_seeing_base_check(
                &gate_path,
                mirror,
                main,
                &candidate,
                scenarios,
                scenario.as_deref(),
                &gate_env,
                gate_wall_clock(),
                &self.host_load_env,
            );
            let mut env = inputs::env_here(gate_log(&judged));
            inputs::with_gate_script_sha256(&mut env, gate_script_sha256.as_deref());
            bound.replace(Some((given, env)));
            (judged, base_check)
        };
        let ended = now_ms();
        // The candidate's gate has ended: any gate this judging runs after
        // it (a rejection's head re-judging) is not the candidate's, and a
        // later integrator must not adopt it as that (rev-e G1): it
        // abandons the judging instead ([`judging::left`]).
        if let Err(error) = judging::describe(&json!({"candidate_judged": true})) {
            eprintln!(
                "integrate: task {}: note its candidate judged: {error}",
                task.id
            );
        }
        if let Ok(verdict) = &judged {
            flakes.replace(verdict.flakes.clone());
            red_scenarios.replace(verdict.main_red_scenarios.clone());
            quarantined.replace(verdict.quarantined.clone());
            passed.replace(verdict.passed.clone());
            reused.replace(verdict.reused.clone());
            verified_tests.replace(verdict.verified_tests.clone());
        }
        // The red check passed on this base before the candidate ran: main
        // of the source is green on it again, whatever the gate ended with
        // after (a verdict, a host fault on another check, no room, an
        // abort). Recorded first, so a red the same gate found on another
        // check is the source's next red, not undone by this green.
        if let (Some(expected), Some(passed)) =
            (base_check_target.as_deref(), base_check.as_deref())
            && passed == expected
        {
            match store.integrator_record(&json!({
                "type": "source.main_green", "source": source, "main": main,
                "scenario": passed, "task": task.id, "mission": mission.id,
            })) {
                Ok(_) => println!(
                    "integrate: main of {source} ({}) passes {passed} again: green",
                    main.get(..12).unwrap_or(main)
                ),
                Err(error) => eprintln!("integrate: main of {source} green again: {error}"),
            }
        }
        match judged {
            Ok(verdict) if verdict.accepted => {
                // The verdict is stored before git moves, so a crash lands
                // on the next pass instead of judging again.
                gated(
                    "accepted",
                    json!({"candidate": candidate, "log": verdict.output, "metric": verdict.metric}),
                )?;
                let landed_commit = candidate.clone();
                let landing = Task {
                    state: TaskState::Landing,
                    base: Some(main.to_string()),
                    candidate: Some(candidate),
                    ..task.clone()
                };
                // On a held source this records its `task.held`: it waits.
                if let Landing::Landed = land(store, &self.root, mirror, source, &landing)? {
                    // The next gates on this source judge against the new
                    // main: the main thread warms its base ([`warm`]).
                    if let Ok(mut landed) = self.landed.lock() {
                        landed.push(warm::Want {
                            source: source.to_string(),
                            commit: landed_commit,
                            scenarios: pinned(scenarios),
                        });
                    }
                }
                Ok(())
            }
            // The objective's scenario passes on the base: a fact about the
            // objective, not about the task's work. The objective is
            // recorded solved there and the task ends without a rejection,
            // whatever the backlog says (objective 210: it may no longer
            // hold the objective, or not be readable), unless it positively
            // reads the objective as recurring.
            Ok(verdict)
                if verdict.reason.trim() == SOLVED_ON_BASE
                    && task.objective.is_some_and(|objective| {
                        !crate::objectives::recurring(Some(self.root.as_path()), mission, objective)
                    }) =>
            {
                solved_on_base(
                    store,
                    mission,
                    task,
                    scenario.as_deref(),
                    main,
                    &verdict.output,
                )
            }
            // A rejection whose every failure is the host's (the test
            // database failed) is no verdict on the work: `host_fault`, not
            // counted, judged again after a backoff.
            Ok(verdict)
                if test_database
                    && let Some(fault) =
                        host::host_fault(&verdict.reason, &verdict.output, || {
                            self.crash_in(started, ended)
                        }) =>
            {
                let faults = mission.gate_host_faults.saturating_add(1);
                let backoff = host_fault_backoff(self.host.backoff, faults);
                let mut extra = host_fault_fields(&fault, faults, backoff, &verdict.output);
                extra["candidate"] = json!(candidate);
                println!(
                    "integrate: task {}: {}",
                    task.id,
                    extra["reason"].as_str().unwrap_or_default()
                );
                gated("host_fault", extra)
            }
            // A rejected merge is judged again as the head alone, against
            // the main the head last took in: main's moves alone may have
            // broken it (`incompatible`, never counted).
            Ok(verdict) => {
                match rejection(&mirror_path, main, &candidate, &branch, &verdict, &run_gate)? {
                    Rejection::Record(said, mut extra) => {
                        if said == "rejected"
                            && metric_only(&verdict)
                            && task.objective.is_some_and(|objective| {
                                crate::objectives::recurring(
                                    Some(self.root.as_path()),
                                    mission,
                                    objective,
                                )
                            })
                        {
                            extra["metric_only"] = json!(true);
                        }
                        gated(said, extra)
                    }
                    Rejection::HeadNoRoom { short, log, head } => {
                        let mut extra =
                            no_room(mission, task.id, &short, &log, database_now(store)?);
                        extra = on_the_head(extra, &head, main, &verdict.reason);
                        gated("no_room", extra)
                    }
                    Rejection::HeadBaseDisagrees {
                        scenario,
                        setup_s,
                        log,
                        head,
                    } => {
                        let faults = mission.gate_host_faults.saturating_add(1);
                        let disagreements = mission.gate_base_disagrees.saturating_add(1);
                        let backoff = host_fault_backoff(self.host.backoff, faults);
                        let mut extra = base_disagrees_fields(
                            &scenario,
                            [1, 0],
                            setup_s,
                            faults,
                            disagreements,
                            backoff,
                            &log,
                        );
                        extra = on_the_head(extra, &head, main, &verdict.reason);
                        gated("host_fault", extra)
                    }
                    Rejection::HeadHostFault { failure, head } => {
                        let mut extra = self.gate_host_fault(mission, task.id, &failure);
                        extra = on_the_head(extra, &head, main, &verdict.reason);
                        gated("host_fault", extra)
                    }
                    Rejection::HeadCannotJudge {
                        scenario,
                        log,
                        load_sensitive,
                        head,
                    } => {
                        let mut extra = if load_sensitive.is_empty() {
                            self.cannot_judge(mission, task.id, &scenario, &log)
                        } else {
                            self.load_sensitive(
                                mission,
                                task,
                                &branch,
                                &scenario,
                                &log,
                                &load_sensitive,
                            )
                        };
                        extra = on_the_head(extra, &head, main, &verdict.reason);
                        gated("host_fault", extra)
                    }
                }
            }
            // No room to judge: a fact about the host, never a count.
            Err(GateFailure::NoRoom { short, log }) => gated(
                "no_room",
                no_room(mission, task.id, &short, &log, database_now(store)?),
            ),
            // The base disagreed with itself: a scenario of it exited 1 and
            // then 0, before any candidate code ran. The host was too loaded
            // or too flaky to judge: `host_fault` with that evidence, never
            // a count toward a halt, judged again after the run's backoff.
            Err(GateFailure::BaseDisagrees {
                scenario,
                setup_s,
                log,
            }) => {
                let faults = mission.gate_host_faults.saturating_add(1);
                let disagreements = mission.gate_base_disagrees.saturating_add(1);
                let backoff = host_fault_backoff(self.host.backoff, faults);
                let mut extra = base_disagrees_fields(
                    &scenario,
                    [1, 0],
                    setup_s,
                    faults,
                    disagreements,
                    backoff,
                    &log,
                );
                extra["candidate"] = json!(candidate);
                println!(
                    "integrate: task {}: {}",
                    task.id,
                    extra["reason"].as_str().unwrap_or_default()
                );
                gated("host_fault", extra)
            }
            // Main is red on a check: it failed twice on the base with the
            // same failing tests. Believed only when a failure is the work's
            // and the test server's log shows no crash in the gate's window:
            // then `source.main_red` (one row per `(source, scenario)`
            // episode; the owner is alerted once per episode, and a second
            // check red on the same source is its own row/alert) and the
            // task's `host_fault` with evidence `main_red`, which starts no
            // run, no backoff and no count. Else it is the host's, as a
            // check failing on the candidate and on the base.
            Err(GateFailure::MainRed {
                scenario,
                runs,
                failures,
                log,
            }) => {
                let classes: Vec<host::Class> = failures
                    .iter()
                    .map(|failure| host::classify(&failure.message))
                    .collect();
                let crash = if test_database {
                    self.crash_in(started, ended)
                } else {
                    Vec::new()
                };
                if red_believed(&classes) && crash.is_empty() && !matches!(main_now(), Ok(Some(_)))
                {
                    let listed: Vec<Value> = failures
                        .iter()
                        .zip(&classes)
                        .map(|(failure, class)| {
                            json!({"test": failure.test, "message": crate::text_util::one_line(&failure.message, 200),
                                   "class": class.name()})
                        })
                        .collect();
                    store
                        .integrator_record(&json!({
                            "type": "source.main_red", "source": source, "main": main,
                            "scenario": scenario, "runs": runs, "failures": listed,
                            "task": task.id, "mission": mission.id,
                        }))
                        .map_err(|error| error.to_string())?;
                    let mut extra =
                        main_red_fields(mission, source, main, &scenario, &runs, &listed, &log);
                    extra["candidate"] = json!(candidate);
                    println!(
                        "integrate: task {}: {}",
                        task.id,
                        extra["reason"].as_str().unwrap_or_default()
                    );
                    gated("host_fault", extra)
                } else {
                    let failure = red_as_host_fault(scenario, runs, &crash, log);
                    let mut extra = self.gate_host_fault(mission, task.id, &failure);
                    extra["candidate"] = json!(candidate);
                    gated("host_fault", extra)
                }
            }
            // The gate found a host or harness fault, not a verdict: a
            // scenario's harness error on the base, or a check failing on
            // the candidate and the base. `host_fault`: retried after a
            // backoff, never counted toward a halt.
            // A regression failing on the candidate and on the base, run
            // again now, is the validator's defect, never a rejection, and
            // no verdict for a task's candidate (gate.sh's "Three classes
            // of a failing regression"): `host_fault` with its own evidence,
            // so the record and its escalation say what it is.
            Err(
                failure @ (GateFailure::HostFault { .. } | GateFailure::ValidatorDefect { .. }),
            ) => {
                let mut extra = self.gate_host_fault(mission, task.id, &failure);
                extra["candidate"] = json!(candidate);
                gated("host_fault", extra)
            }
            // The host cannot judge this objective's scenario at all: the
            // objective is judged outside the gate, by the owner.
            // `host_fault`: retried after a backoff, never counted toward a
            // halt, never a rejection and never an abort.
            // A regression gate.sh found load-sensitive (failed at load,
            // passed alone as the base does): the same, with its own
            // evidence and its bound ([`Judge::load_sensitive`]).
            Err(GateFailure::CannotJudge {
                scenario,
                log,
                load_sensitive,
            }) => {
                let mut extra = if load_sensitive.is_empty() {
                    self.cannot_judge(mission, task.id, &scenario, &log)
                } else {
                    self.load_sensitive(mission, task, &branch, &scenario, &log, &load_sensitive)
                };
                extra["candidate"] = json!(candidate);
                gated("host_fault", extra)
            }
            Err(failure @ GateFailure::Reaped) => {
                // Normally the starting integrator's outcome already exists and the
                // store returns it without appending. If it left no outcome, this abort
                // bounds repeated no-record judgings just as Timeout does.
                gated("aborted", aborted(&failure))
            }
            Err(failure) => gated("aborted", aborted(&failure)),
        }
    }
}

impl Judge {
    /// The primary path for a task's candidate (`SPAWN_GATE_REMOTE=node`,
    /// design §12.2 S5): None, and the gate runs here as ever, when it is
    /// off, for an adopted judging (its gate already runs here), and
    /// whenever the node's run is not believed (fallback_local: no lease
    /// in time and the take-back won, the node's fault or skew, settled on
    /// the ledger alone, or a rejection M3a judges again). A believed
    /// verdict (M3a: an acceptance on the job's own inputs; M3b,
    /// `SPAWN_GATE_REMOTE_BELIEVE_REJECT=1`: a rejection too) is judged as a
    /// local run's is, except a rejection whose every failure reads as the
    /// node's test database, which is judged again here rather than become
    /// a host fault of the task. A judging stopped while it waits (an
    /// owner's urgent landing) ends as a stopped gate does: discarded.
    /// Under `node-required` what would be judged here is refused instead
    /// ([`remote::Fallback::RemoteRequired`]), and with a setting refused
    /// every judging is ([`remote::Route::Refused`]): an adopted judging, a
    /// red main's base check and a rejection naming no failure of the work
    /// included (AR-5C §3.1, §3.2), so `None` means "judge here" only on a
    /// route that judges here ([`remote::Route::judges_here`]).
    #[allow(clippy::too_many_arguments)]
    fn remote_primary(
        &self,
        store: &PostgresStore,
        mirror: &Path,
        main: &str,
        candidate: &str,
        scenarios: &Path,
        scenario: Option<&Path>,
        gate_env: &[(String, String)],
        task: &Task,
        test_database: bool,
        required_labels: &[String],
        d6_border: Option<(
            Arc<spawn_host::CasMerkleStore>,
            spawn_host::workspace::DynRefLedger,
        )>,
    ) -> Option<RemoteJudged> {
        let refused = |failure: GateFailure| RemoteJudged {
            judged: Err(failure),
            given: inputs::known(Some(main), Some(candidate)),
            env: Value::Null,
            base_check: None,
        };
        // An adopted judging's gate runs here already; a route that judges
        // nothing here never adopts one ([`Integrator::adopt`]), and refuses
        // it should one get this far.
        if self.adopted.is_some() {
            return self.remote.refusal("an adopted gate").map(refused);
        }
        let primary = match &self.remote {
            remote::Route::Here => return None,
            remote::Route::Nodes(primary) => primary,
            // node-required with a setting refused: nothing is queued, and
            // nothing is judged here (fail closed).
            remote::Route::Refused(why) => {
                println!(
                    "integrate: task {}: not judged (remote_required): {why}",
                    task.id
                );
                return Some(refused(remote::remote_required(why)));
            }
        };
        // A red row naming the current main's predecessor runs its check on
        // the base before the candidate (SPAWN_GATE_BASE_CHECK), to confirm
        // green and clear the row. A route that judges here keeps such a gate
        // judging here, as before; under node-required the grant carries the
        // check (remote::GATE_FLAGS), and a believed node's pass on the base
        // says main is green again (`base_check`). A matching-main probe
        // instead carries SPAWN_GATE_RED_UNSOLVED (issue #373), which is
        // node-routable exactly like an owner push's red-unsolved gate.
        if self.remote.judges_here()
            && let Some((_, check)) = gate_env
                .iter()
                .find(|(name, _)| name == "SPAWN_GATE_BASE_CHECK")
        {
            println!(
                "integrate: task {}: judged on this host (fallback_local): main is red on \
                 {check}; the base check runs here",
                task.id
            );
            return None;
        }
        let request = remote::PrimaryRequest {
            task: Some(task.id),
            whose: format!("task {}", task.id),
            priority: None,
            prefix: "gate",
            judging_id: judging::current_id(),
            repo: mirror,
            base: main,
            candidate,
            scenarios,
            scenario,
            gate_env,
            test_database,
            required_labels,
            d6_border,
        };
        let stopped = || self.stop.as_ref().is_some_and(|stop| stop.by().is_some());
        match primary.judge(store, &request, &stopped) {
            remote::PrimaryOutcome::Believed(believed) => {
                self.believed_verdict(task.id, *believed, test_database, refused)
            }
            remote::PrimaryOutcome::Local { why } => {
                println!(
                    "integrate: task {}: judged on this host (fallback_local): {why}",
                    task.id
                );
                None
            }
            // SPAWN_GATE_REMOTE=node-required: this host compiles nothing,
            // so a gate no node judged ends without a verdict (fail closed).
            remote::PrimaryOutcome::Refused { why } => {
                println!(
                    "integrate: task {}: not judged (remote_required): {why}",
                    task.id
                );
                Some(refused(remote::remote_required(&why)))
            }
            remote::PrimaryOutcome::Stopped => Some(refused(GateFailure::Aborted {
                reason: gate::STOPPED.to_string(),
                log: String::new(),
            })),
            // No verdict, but a red main the node found on the job's own
            // inputs is the source's, recorded as a local gate's is
            // (`source.main_red`); and a red check it passed on the base
            // says main is green again, whatever the candidate ended with.
            remote::PrimaryOutcome::Unjudged(unjudged) => Some(node_unjudged(task.id, *unjudged)),
        }
    }

    /// Task `task`'s verdict a node's run is believed for: judged as a local
    /// run's is, except a rejection with no failure of the work's
    /// (connection or database errors only,
    /// [`remote::names_no_work_failure`]), which is judged here (None), or,
    /// on a route that judges nothing here, refused as `refused` says.
    fn believed_verdict(
        &self,
        task: i64,
        believed: remote::Believed,
        test_database: bool,
        refused: impl Fn(GateFailure) -> RemoteJudged,
    ) -> Option<RemoteJudged> {
        let remote::Believed {
            verdict,
            given,
            env,
            job_id,
            belief,
            base_check,
        } = believed;
        if remote::names_no_work_failure(&verdict, test_database) {
            let what = format!("{job_id}'s rejection naming no failure of the work's");
            if let Some(refusal) = self.remote.refusal(&what) {
                println!("integrate: task {task}: {what}: not judged here (remote_required)");
                return Some(refused(refusal));
            }
            println!(
                "integrate: task {task}: the node's rejection on {job_id} names no failure of \
                 the work's ({belief} not applied): judged on this host"
            );
            return None;
        }
        Some(RemoteJudged {
            judged: Ok(verdict),
            given,
            env,
            base_check,
        })
    }

    /// The head's re-judging on a node, under `node-required` (AR-5C §3.3
    /// item 12): queued as the candidate's gate is, on the head's own base
    /// and without the red check. A believed verdict, with what the node
    /// judged; a refusal or a stop as the failure the re-judging ends with;
    /// None when no node route is configured (the caller refuses it).
    fn head_on_node(
        &self,
        store: &PostgresStore,
        task: &Task,
        head: &remote::HeadRequest<'_>,
    ) -> Option<Result<(gate::Verdict, Value), GateFailure>> {
        let remote::Route::Nodes(primary) = &self.remote else {
            return None;
        };
        let request = remote::PrimaryRequest {
            task: Some(task.id),
            whose: format!("task {}'s head", task.id),
            priority: None,
            prefix: "gate",
            judging_id: judging::current_id(),
            repo: head.mirror,
            base: head.base,
            candidate: head.head,
            scenarios: head.scenarios,
            scenario: head.scenario,
            gate_env: head.gate_env,
            test_database: head.test_database,
            required_labels: head.required_labels,
            d6_border: None,
        };
        let stopped = || self.stop.as_ref().is_some_and(|stop| stop.by().is_some());
        Some(match primary.judge(store, &request, &stopped) {
            remote::PrimaryOutcome::Believed(believed) => {
                let believed = *believed;
                Ok((believed.verdict, believed.given))
            }
            remote::PrimaryOutcome::Stopped => Err(GateFailure::Aborted {
                reason: gate::STOPPED.to_string(),
                log: String::new(),
            }),
            // The head's base is red, or fails the check with the head (on
            // the job's own inputs): the merge's rejection stands, as a
            // local re-judging leaves it (the unjudged head of `verdicts`).
            remote::PrimaryOutcome::Unjudged(unjudged) => {
                let remote::Unjudged { why, failure, .. } = *unjudged;
                failure.map_or_else(
                    || {
                        println!(
                            "integrate: task {}: the head {} alone not judged \
                             (remote_required): {why}",
                            task.id,
                            head.head.get(..12).unwrap_or(head.head),
                        );
                        Err(remote::remote_required(&why))
                    },
                    Err,
                )
            }
            remote::PrimaryOutcome::Refused { why } | remote::PrimaryOutcome::Local { why } => {
                println!(
                    "integrate: task {}: the head {} alone not judged (remote_required): {why}",
                    task.id,
                    head.head.get(..12).unwrap_or(head.head)
                );
                Err(remote::remote_required(&why))
            }
        })
    }

    /// The record of a host fault the gate itself reported
    /// ([`GateFailure::HostFault`]) for `task`: the mission's next in a row,
    /// with its backoff, said on stdout as the other host faults are.
    fn gate_host_fault(&self, mission: &Mission, task: i64, failure: &GateFailure) -> Value {
        let faults = mission.gate_host_faults.saturating_add(1);
        let backoff = host_fault_backoff(self.host.backoff, faults);
        let extra = gate_host_fault_fields(failure, faults, backoff);
        println!(
            "integrate: task {task}: {}",
            extra["reason"].as_str().unwrap_or_default()
        );
        extra
    }

    /// The record of a scenario the host cannot judge
    /// ([`GateFailure::CannotJudge`]) for `task`: the mission's next host
    /// fault in a row, with its backoff, said on stdout as the others are.
    fn cannot_judge(&self, mission: &Mission, task: i64, scenario: &str, log: &str) -> Value {
        let faults = mission.gate_host_faults.saturating_add(1);
        let backoff = host_fault_backoff(self.host.backoff, faults);
        let extra = cannot_judge_fields(scenario, faults, backoff, log);
        println!(
            "integrate: task {task}: {}",
            extra["reason"].as_str().unwrap_or_default()
        );
        extra
    }

    /// The record of a gate that found regressions `named` load-sensitive
    /// on `task`'s pushed commit `pushed` (sync/design-load-sensitive-
    /// bound.md). The first time for that commit: a host fault with evidence
    /// [`LOAD_SENSITIVE`], the mission's next in a row with its backoff, as
    /// [`Self::cannot_judge`]. The second time for the same commit, whatever
    /// its scenarios: parked ([`LOAD_SENSITIVE_PARKED`]), naming every
    /// scenario found and each one's root-fix owner, with no backoff: the
    /// store ends the mission's run of host faults, so its other tasks are
    /// judged, and this one waits for a new commit or a person's release.
    fn load_sensitive(
        &self,
        mission: &Mission,
        task: &Task,
        pushed: &str,
        scenario: &str,
        log: &str,
        named: &[String],
    ) -> Value {
        let (again, mut scenarios) = match task.load_sensitive_state() {
            Ok(
                LoadSensitiveState::Observed {
                    pushed: prev,
                    scenarios,
                }
                | LoadSensitiveState::Parked {
                    pushed: prev,
                    scenarios,
                },
            ) if prev == pushed => (true, scenarios.to_vec()),
            _ => (false, Vec::new()),
        };
        for name in named {
            if !scenarios.contains(name) {
                scenarios.push(name.clone());
            }
        }
        if again {
            let owners = scenario_owners(&self.root, &scenarios);
            let extra = load_sensitive_parked_fields(pushed, &scenarios, &owners, log);
            println!(
                "integrate: task {}: {}",
                task.id,
                extra["reason"].as_str().unwrap_or_default()
            );
            return extra;
        }
        let faults = mission.gate_host_faults.saturating_add(1);
        let backoff = host_fault_backoff(self.host.backoff, faults);
        let mut extra = cannot_judge_fields(scenario, faults, backoff, log);
        extra["evidence"] = json!(LOAD_SENSITIVE);
        extra["pushed"] = json!(pushed);
        extra["sensitive"] = json!(scenarios);
        extra["reason"] = json!(format!(
            "host fault: {} load-sensitive on this task's pushed commit (failed at load, passed \
             alone as the base does); not a verdict on the work, judged again in {}; a second time \
             on the same pushed commit parks it",
            scenarios.join(", "),
            spoken(backoff)
        ));
        println!(
            "integrate: task {}: {}",
            task.id,
            extra["reason"].as_str().unwrap_or_default()
        );
        extra
    }

    /// The test database's log lines that show a crash stamped inside the
    /// gate's window [`started`, `ended`] (with [`host::WINDOW_SLACK_MS`]
    /// around it). None to read (unset, unreadable): no evidence, said once.
    fn crash_in(&self, started: i64, ended: i64) -> Vec<String> {
        let Some(path) = &self.host.server_log else {
            no_server_log(&format!("{TEST_DATABASE_LOG} is unset"));
            return Vec::new();
        };
        match host::read_log(path) {
            Ok(text) => host::crash_lines(&text, started, ended),
            Err(error) => {
                no_server_log(&format!(
                    "{TEST_DATABASE_LOG} ({}) cannot be read: {error}",
                    path.display()
                ));
                Vec::new()
            }
        }
    }
}

/// How many consecutive failures of one normalized judging-error shape for
/// one task episode (same revision) may be shown-only before the loop is
/// bounded with a recorded `host_fault` ([`bound_silent_repeat`]).
///
/// Chosen from the measured watchdog-1204 loops: the RefLedger error
/// printed 2,748 times at ~12.7 s per pass and the criss-cross error ~290
/// times at ~25 s per pass, so three same-shape failures still burn only
/// roughly a minute of the source's single judging slot before a verdict
/// exists; and three matches the factory's existing "3 by default, like
/// the halts" bounds ([`HOST_FAULT_CAP`],
/// `watchdog::DEFAULT_RECOVERY_LIMIT`). The recorded fault then escalates the
/// existing backoff (5 min, 10 min, … capped at 1 h) and the fold holds
/// the slot durably across restarts; the per-episode ledger caps these
/// bounds at [`HOST_FAULT_CAP`] and converts the episode to `aborted`.
const SILENT_REPEAT_LIMIT: u32 = 3;

/// The `scenario` token of the bound record: it must match the control
/// record scenario shape (`^[^[:space:]|]+$`) and names the mechanism so
/// the ledger and the alerts can tell a bounded silent loop from a gate's
/// own `cannot_judge` fact.
const SILENT_REPEAT_SCENARIO: &str = "integrator-silent-repeat";

/// Normalize a non-verdict judging error to its stable episode shape for the
/// silent-repeat streak key. The measured loop-2 text
/// (`refusing criss-cross merge between sha256:<hashA>… and sha256:<hashB>…`)
/// changes its two digests on every pass, and loop-1's RefLedger error
/// carries a commit id; absolute paths, ISO/13-digit timestamps and
/// durations vary the same way. Every such variable run becomes a fixed
/// token and whitespace runs collapse, so passes that differ only in those
/// values accumulate one streak instead of resetting at count 1. The FULL
/// error text is still quoted in the bound record's reason; this key only
/// decides episode identity.
pub(crate) fn silent_repeat_key(reason: &str) -> String {
    let chars: Vec<char> = reason.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(reason.len());
    let mut i = 0;
    while i < n {
        let ch = chars[i];
        if ch.is_whitespace() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        if let Some(len) = iso_timestamp_len(&chars, i) {
            out.push_str("<ts>");
            i += len;
            continue;
        }
        if ch == '/' {
            // An absolute path: consume the whole path token (including hex
            // file-name segments) so it normalizes as one variable.
            let mut j = i + 1;
            while j < n
                && matches!(
                    chars[j],
                    'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | '_' | '-' | '~' | '/'
                )
            {
                j += 1;
            }
            if j > i + 1 {
                out.push_str("<path>");
                i = j;
                continue;
            }
        }
        if ch.is_ascii_hexdigit() {
            // A duration (`12.7 s`, `300ms`) is a digit-leading numeric
            // token with a unit and wins over hex classification.
            if ch.is_ascii_digit()
                && let Some(len) = duration_token_len(&chars, i)
            {
                out.push_str("<dur>");
                i += len;
                continue;
            }
            // The maximal hex run is ONE variable token. A SHA-256 digest
            // may start with decimal digits and not show its first a-f
            // letter until many chars in; splitting on the leading decimal
            // run would tokenize the same digest as `<ms><hex>` on one pass
            // and `<hex>` on another, defeating the streak key.
            let mut hex_end = i;
            while hex_end < n && chars[hex_end].is_ascii_hexdigit() {
                hex_end += 1;
            }
            let hex_len = hex_end - i;
            if hex_len >= 7 {
                let all_digits = chars[i..hex_end].iter().all(char::is_ascii_digit);
                if all_digits && hex_len == 13 {
                    // A 13-digit epoch millis (the measured clock shape).
                    out.push_str("<ms>");
                } else {
                    // Hex digest / short commit id / long numeric id.
                    out.push_str("<hex>");
                }
                i = hex_end;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out.trim().to_string()
}

/// Length in chars of an ISO-8601 timestamp starting at `start`
/// (`YYYY-MM-DD`, optionally `T`/space `HH:MM:SS[.fraction][Z|±HH:MM]`),
/// or `None` when the date prefix is not shaped like one.
fn iso_timestamp_len(text: &[char], start: usize) -> Option<usize> {
    let len = text.len();
    let two_digits =
        |pos: usize| pos + 1 < len && text[pos].is_ascii_digit() && text[pos + 1].is_ascii_digit();
    if !(two_digits(start)
        && two_digits(start + 2)
        && text[start + 4] == '-'
        && two_digits(start + 5)
        && text[start + 7] == '-'
        && two_digits(start + 8))
    {
        return None;
    }
    let mut pos = start + 10;
    if pos < len && (text[pos] == 'T' || text[pos] == ' ') {
        let time_start = pos + 1;
        if two_digits(time_start)
            && text[time_start + 2] == ':'
            && two_digits(time_start + 3)
            && text[time_start + 5] == ':'
            && two_digits(time_start + 6)
        {
            pos = time_start + 8;
            if pos < len && text[pos] == '.' {
                let mut frac_end = pos + 1;
                if frac_end < len && text[frac_end].is_ascii_digit() {
                    while frac_end < len && text[frac_end].is_ascii_digit() {
                        frac_end += 1;
                    }
                    pos = frac_end;
                }
            }
            if pos < len && (text[pos] == 'Z' || text[pos] == 'z') {
                pos += 1;
            } else if pos < len && (text[pos] == '+' || text[pos] == '-') && two_digits(pos + 1) {
                let mut tz_end = pos + 3;
                if tz_end < len && text[tz_end] == ':' && two_digits(tz_end + 1) {
                    tz_end += 3; // `:MM`
                } else if two_digits(tz_end) {
                    tz_end += 2; // `MM` without the colon
                }
                pos = tz_end;
            }
        }
    }
    Some(pos - start)
}

/// Duration unit tokens accepted by [`duration_token_len`], longest first so
/// `seconds` is not read as `s`.
const DURATION_UNITS: &[&str] = &[
    "milliseconds",
    "millisecond",
    "msecs",
    "msec",
    "seconds",
    "second",
    "secs",
    "sec",
    "minutes",
    "minute",
    "mins",
    "min",
    "hours",
    "hour",
    "hrs",
    "hr",
    "ms",
    "s",
    "m",
    "h",
];

/// Length in chars of a duration token starting at `start`: a number (with an
/// optional fraction) followed by an optional space and a unit
/// (`ms`, `s`, `sec`, `min`, `m`, `h`, and their long forms). `None` when
/// no unit follows, so ordinary numbers are copied verbatim.
fn duration_token_len(text: &[char], start: usize) -> Option<usize> {
    let len = text.len();
    let mut pos = start;
    while pos < len && text[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos < len && text[pos] == '.' {
        let mut frac_end = pos + 1;
        if frac_end < len && text[frac_end].is_ascii_digit() {
            while frac_end < len && text[frac_end].is_ascii_digit() {
                frac_end += 1;
            }
            pos = frac_end;
        }
    }
    let mut unit_start = pos;
    while unit_start < len && text[unit_start].is_whitespace() {
        unit_start += 1;
    }
    for unit in DURATION_UNITS {
        let unit_chars: Vec<char> = unit.chars().collect();
        let unit_len = unit_chars.len();
        if unit_start + unit_len <= len
            && unit_chars
                .iter()
                .enumerate()
                .all(|(offset, ch)| text[unit_start + offset] == *ch)
        {
            let after = unit_start + unit_len;
            if after >= len || !text[after].is_ascii_alphabetic() {
                return Some(after - start);
            }
        }
    }
    None
}

/// Process-local ledger of non-verdict judging failures, per task and
/// episode. An episode is one `(revision, normalized reason shape)` pair;
/// the exact text is not part of the key (see [`silent_repeat_key`]) so a
/// loop whose error varies only in digests, paths or timestamps still
/// accumulates. `streak` counts consecutive same-shape failures since the
/// last bound record; `bounds` counts the bound `host_fault` records already
/// emitted for the episode. This ledger is the cap authority: the bound
/// records carry evidence [`verdicts::CANNOT_JUDGE`], which
/// `spawn_postgres::missions::TASK_HOST_FAULTS` excludes and the
/// `Judge::gated` cap never counts ([`base_only_fault`]), so without the
/// ledger the episode would emit host faults forever with the backoff pinned
/// at its 1 h cap.
#[derive(Default)]
struct SilentRepeatTracker {
    episodes: std::sync::Mutex<std::collections::HashMap<i64, SilentRepeatEpisode>>,
}

#[derive(Default)]
struct SilentRepeatEpisode {
    revision: i32,
    shape: String,
    streak: u32,
    bounds: u32,
}

/// The fold of one noted failure, handed to [`judged_or_aborted`].
struct SilentNote {
    /// Consecutive same-shape failures after this one (1-based).
    streak: u32,
    /// Bound records already taken for this episode before this failure.
    bounds: u32,
}

impl SilentRepeatTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Note one non-verdict failure of `task` at `revision` with `reason`.
    /// A new revision or a new normalized shape starts a fresh episode
    /// (streak and bound ledger reset); the same shape advances the streak.
    fn note(&self, task: i64, revision: i32, reason: &str) -> SilentNote {
        let shape = silent_repeat_key(reason);
        let mut episodes = self
            .episodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let episode = episodes.entry(task).or_default();
        if episode.revision == revision && episode.shape == shape {
            episode.streak = episode.streak.saturating_add(1);
        } else {
            *episode = SilentRepeatEpisode {
                revision,
                shape,
                streak: 1,
                bounds: 0,
            };
        }
        SilentNote {
            streak: episode.streak,
            bounds: episode.bounds,
        }
    }

    /// A non-terminal bound record was taken for the current streak: the
    /// next [`SILENT_REPEAT_LIMIT`] same-shape failures start a fresh
    /// streak, while the episode's bound ledger grows so the cap eventually
    /// terminates the episode.
    fn mark_bound(&self, task: i64) {
        let mut episodes = self
            .episodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(episode) = episodes.get_mut(&task) {
            episode.streak = 0;
            episode.bounds = episode.bounds.saturating_add(1);
        }
    }

    /// Forget a task's episode after a successful judging, a terminal abort,
    /// a stale/main-move outcome, a gone projection or an explicit reset.
    fn reset(&self, task: i64) {
        let mut episodes = self
            .episodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        episodes.remove(&task);
    }

    /// Drop episodes for tasks absent from the pass's live gated projection
    /// (landed, aborted, cancelled or otherwise gone): the per-pass prune
    /// keeps the map bounded to tasks the integrator still judges.
    fn prune(&self, live: &std::collections::HashSet<i64>) {
        let mut episodes = self
            .episodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        episodes.retain(|task, _| live.contains(task));
    }
}

/// Run a judging closure and record its outcome. A successful `Ok(_)` resets
/// the task's silent-repeat episode. A returned `Err(error)` is no verdict on
/// the work (objective 008): it is printed and normally retried later with
/// no record, but a streak of [`SILENT_REPEAT_LIMIT`] failures sharing one
/// normalized shape is bounded via [`bound_silent_repeat`]; the episode
/// ledger then converts the cap-exceeding repetition to the existing
/// `aborted` verdict through [`verdicts::capped_host_fault`]. A panic is
/// formatted and recorded as an `aborted` via [`abort_unrecorded`] unless
/// the shared projection/main-move guard suppresses it.
#[allow(clippy::too_many_arguments)] // one judging outcome path: tracker/cap plus the stale envelope
fn judged_or_aborted(
    store: &PostgresStore,
    task: &Task,
    main: &str,
    mission: i64,
    silent: &SilentRepeatTracker,
    backoff_base: Duration,
    host_cap: u32,
    scenarios: u32,
    scenario_names: &[String],
    judging: impl FnOnce() -> Result<bool, String>,
) {
    let reason = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(judging)) {
        Ok(Ok(_)) => {
            silent.reset(task.id);
            return;
        }
        // An error is no verdict: shown, not recorded, judged again later.
        // Watchdog-1204 items 1-3: a streak of the SAME normalized failure
        // shape is bounded instead of looping forever silently and starving
        // the source's only judging slot; the episode ledger then caps the
        // bound host faults and terminates the episode as `aborted`.
        Ok(Err(error)) => {
            eprintln!("integrate: mission {mission}: task {}: {error}", task.id);
            let note = silent.note(task.id, task.revisions, &error);
            if note.streak < SILENT_REPEAT_LIMIT {
                return;
            }
            // The streak reached the bound threshold. `note.bounds` is the
            // number of bound host-fault records already taken for this
            // episode; the next one is the cap-exceeding abort once the
            // ledger has `host_cap` bounds.
            match bound_silent_repeat(
                store,
                task,
                main,
                mission,
                &error,
                backoff_base,
                note.bounds,
                host_cap,
                scenarios,
                scenario_names,
            ) {
                Ok(Some(verdict)) => {
                    println!("integrate: task {} gated: {verdict}", task.id);
                    if verdict == "host_fault" {
                        silent.mark_bound(task.id);
                    } else {
                        // `aborted` (the cap terminal) or `stale` (main
                        // moved): the episode is over.
                        silent.reset(task.id);
                    }
                }
                // The task moved on (state/revision or a main move recorded
                // `stale`): the episode is over either way.
                Ok(None) => silent.reset(task.id),
                Err(error) => eprintln!(
                    "integrate: mission {mission}: task {}: record the bounded repeat: {error}",
                    task.id
                ),
            }
            return;
        }
        Err(panic) => format!(
            "the judging panicked: {}",
            panic
                .downcast_ref::<&str>()
                .map(ToString::to_string)
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default()
        ),
    };
    eprintln!("integrate: mission {mission}: task {}: {reason}", task.id);
    match abort_unrecorded(store, task, main, &reason, scenarios, scenario_names) {
        Ok(Some(verdict)) => println!("integrate: task {} gated: {verdict}", task.id),
        Ok(None) => {}
        Err(error) => eprintln!(
            "integrate: mission {mission}: task {}: record the abort: {error}",
            task.id
        ),
    }
}

/// Record the bounded outcome of a non-verdict judging error that repeated
/// [`SILENT_REPEAT_LIMIT`] times under one normalized shape. For the first
/// [`HOST_FAULT_CAP`] bound episodes of a `(task, revision, shape)` ledger
/// the codebase's existing non-verdict path is used: a `task.gated`
/// `host_fault` with evidence [`verdicts::CANNOT_JUDGE`] and scenario
/// [`SILENT_REPEAT_SCENARIO`], carrying the mission's next host-fault count
/// and the backoff the store injects `due_ms` from. Once the ledger already
/// holds `host_cap` bound faults (`prior_bounds >= host_cap`), this
/// repetition is the cap-exceeding one and is recorded as the existing
/// `aborted` verdict built by [`verdicts::capped_host_fault`] — the same
/// taxonomy `Judge::gated` uses for a counted host fault past the cap — so a
/// permanently failing episode reaches a terminal record instead of endless
/// uncounted host faults with the backoff pinned at its 1 h cap.
///
/// The projection guard and the main-move `stale` conversion are shared with
/// [`abort_unrecorded`] via [`record_unverdict_outcome`]; the stale record
/// carries the `scenarios`/`scenario_names` envelope the ordinary verdict
/// path writes (parity with the `Judge::gated` stale branch). Returns the
/// verdict recorded (`host_fault`, `aborted` or `stale`), or `None` when
/// the task is gone from the projection.
#[allow(clippy::too_many_arguments)] // one ordered record path: ledger ordinal/cap plus the scenario envelope
fn bound_silent_repeat(
    store: &PostgresStore,
    task: &Task,
    main: &str,
    mission: i64,
    error: &str,
    backoff_base: Duration,
    prior_bounds: u32,
    host_cap: u32,
    scenarios: u32,
    scenario_names: &[String],
) -> Result<Option<&'static str>, String> {
    let missions =
        parse_gated_missions(store.gated_missions().map_err(|error| error.to_string())?)?;
    let Some(current) = missions
        .iter()
        .flat_map(|mission| &mission.tasks)
        .find(|now| now.id == task.id)
    else {
        return Ok(None);
    };
    if current.state != task.state || current.revisions != task.revisions {
        return Ok(None);
    }
    let faults = missions
        .iter()
        .find(|candidate| candidate.id == mission)
        .map_or(1, |candidate| candidate.gate_host_faults.saturating_add(1));
    let backoff = host_fault_backoff(backoff_base, faults);
    let reason = format!(
        "host fault: the same judging failure shape repeated {SILENT_REPEAT_LIMIT} times in a row and \
         the silent re-judge loop was bounded; the last error was: {error}; not a verdict on the \
         work, judged again in {}",
        spoken(backoff)
    );
    let fault = json!({
        "type": "task.gated",
        "id": task.id,
        "verdict": "host_fault",
        "revision": task.revisions,
        "base": main,
        "reason": reason,
        "evidence": verdicts::CANNOT_JUDGE,
        "scenario": SILENT_REPEAT_SCENARIO,
        "host_faults": faults,
        "backoff_ms": u64::try_from(backoff.as_millis()).unwrap_or(u64::MAX),
        "escalate": faults == HOST_FAULT_ESCALATE_AT,
    });
    if prior_bounds >= host_cap {
        // The episode ledger's cap is reached: convert THIS repetition to
        // the terminal aborted record through the shared cap taxonomy. The
        // fault payload is nested under `host_fault`, exactly as the
        // `Judge::gated` cap path nests the capped fault.
        let capped =
            verdicts::capped_host_fault(task, main, i64::from(prior_bounds), host_cap, fault);
        let mut aborted = json!({
            "type": "task.gated",
            "id": task.id,
            "verdict": "aborted",
            "revision": task.revisions,
            "base": main,
        });
        if let (Some(record), Some(capped)) = (aborted.as_object_mut(), capped.as_object()) {
            for (key, value) in capped {
                record.insert(key.clone(), value.clone());
            }
        }
        return record_unverdict_outcome(
            store,
            task,
            main,
            &missions,
            aborted,
            "aborted",
            scenarios,
            scenario_names,
        );
    }
    record_unverdict_outcome(
        store,
        task,
        main,
        &missions,
        fault,
        "host_fault",
        scenarios,
        scenario_names,
    )
}

/// Record a `task.gated` outcome for a judging that returned no verdict of
/// its own ([`abort_unrecorded`]'s panic/error abort or
/// [`bound_silent_repeat`]'s bounded loop), after the shared projection
/// guard and main-move check. `record` is the fully built record for the
/// main the judging ran against. When the task is no longer at the judged
/// state/revision, nothing is recorded and `Ok(None)` is returned. When
/// main moved while the judging ran, `record` is replaced by a `stale`
/// envelope from [`stale_on_main_move`] labelled with `stale_label` (the
/// verdict the judging would have carried, e.g. `"aborted"` or
/// `"host_fault"`) and carrying the `scenarios`/`scenario_names` envelope
/// the ordinary verdict path writes. A main-read error annotates the record
/// with `main_read` and records it as built. Returns the verdict label
/// actually recorded.
#[allow(clippy::too_many_arguments)] // one ordered record path: projection guard, main-move stale, scenario envelope
fn record_unverdict_outcome(
    store: &PostgresStore,
    task: &Task,
    main: &str,
    missions: &[Mission],
    mut record_value: Value,
    stale_label: &str,
    scenarios: u32,
    scenario_names: &[String],
) -> Result<Option<&'static str>, String> {
    let Some(current) = missions
        .iter()
        .flat_map(|mission| &mission.tasks)
        .find(|now| now.id == task.id)
    else {
        return Ok(None);
    };
    if current.state != task.state || current.revisions != task.revisions {
        return Ok(None);
    }
    let source = missions
        .iter()
        .find(|mission| mission.tasks.iter().any(|now| now.id == task.id))
        .and_then(|mission| mission.source.clone());
    match source.map(|source| main_moved(&source, main)) {
        Some(Ok(Some(now))) => {
            let reason = record_value["reason"].as_str().unwrap_or_default();
            let mut stale = stale_on_main_move(main, &now, stale_label, reason);
            stale["id"] = json!(task.id);
            stale["revision"] = json!(task.revisions);
            stale["scenarios"] = json!(scenarios);
            stale["scenario_names"] = json!(scenario_names);
            record(store, &stale)?;
            Ok(Some("stale"))
        }
        Some(Err(error)) => {
            eprintln!("integrate: task {}: where main is now: {error}", task.id);
            record_value["main_read"] = json!(error);
            record(store, &record_value)?;
            Ok(Some(record_verdict_label(&record_value)))
        }
        Some(Ok(None)) | None => {
            record(store, &record_value)?;
            Ok(Some(record_verdict_label(&record_value)))
        }
    }
}

/// The static verdict label of a record built by
/// [`record_unverdict_outcome`] (the label is one of the `'static` literals
/// the callers print).
fn record_verdict_label(record: &Value) -> &'static str {
    match record["verdict"].as_str() {
        Some("aborted") => "aborted",
        Some("host_fault") => "host_fault",
        Some("stale") => "stale",
        _ => "recorded",
    }
}

/// What a gate run printed, whatever it ended with; None for a gate that
/// never ran (it could not start, or ran past its wall clock).
fn gate_log(judged: &Result<gate::Verdict, GateFailure>) -> Option<&str> {
    match judged {
        Ok(verdict) => Some(&verdict.output),
        // Reaped (gate v2 step 2): the integrator that started it read it;
        // this judging read nothing.
        Err(
            GateFailure::Timeout
            | GateFailure::Failed(_)
            | GateFailure::Parameter(_)
            | GateFailure::Reaped,
        ) => None,
        Err(
            GateFailure::Aborted { log, .. }
            | GateFailure::NoRoom { log, .. }
            | GateFailure::HostFault { log, .. }
            | GateFailure::MainRed { log, .. }
            | GateFailure::CannotJudge { log, .. }
            | GateFailure::BaseDisagrees { log, .. }
            | GateFailure::ValidatorDefect { log, .. },
        ) => Some(log),
    }
}

/// Record `task.gated aborted` for a judging that ended in an error, when
/// the log shows it recorded nothing: the task is still in the state and at
/// the revision it was judged from. `stale` instead when main moved since
/// (`main` is no longer main), via the shared
/// [`record_unverdict_outcome`] guard (which also carries the scenario
/// envelope on the stale record). The verdict it recorded, if any.
fn abort_unrecorded(
    store: &PostgresStore,
    task: &Task,
    main: &str,
    reason: &str,
    scenarios: u32,
    scenario_names: &[String],
) -> Result<Option<&'static str>, String> {
    let missions =
        parse_gated_missions(store.gated_missions().map_err(|error| error.to_string())?)?;
    // The mission snapshot this pass read carries the abort streak before this
    // record; the new verdict makes it `prior + 1` for the backoff sequence.
    let prior_aborts = missions
        .iter()
        .find(|mission| mission.tasks.iter().any(|now| now.id == task.id))
        .map_or(0, |mission| mission.gate_aborts);
    let backoff_text = crate::config::env_value("SPAWN_GATE_ABORT_BACKOFF_SECS");
    let mut aborted = json!({"type": "task.gated", "id": task.id, "verdict": "aborted",
                         "revision": task.revisions, "base": main, "reason": reason});
    aborted["backoff_ms"] = json!(abort_backoff_ms(
        prior_aborts.saturating_add(1),
        backoff_text.as_deref()
    ));
    record_unverdict_outcome(
        store,
        task,
        main,
        &missions,
        aborted,
        "aborted",
        scenarios,
        scenario_names,
    )
}

fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

/// The database's clock now (`spawn_now_ms()`): what a no-room record's
/// escalation compares with `gate_room_since_ms`, the store's own time of
/// the run's first record, after a gate that took minutes (the mission's
/// `now_ms` was read before it).
fn database_now(store: &PostgresStore) -> Result<i64, String> {
    store.database_now_ms().map_err(|error| error.to_string())
}

/// Whether `task`'s gate waits this pass, with its kind and the line that
/// says why: the gate had no room last time (it waits out the backoff, then
/// tries), or its last run on it was a host fault (it waits until the
/// recorded due time, then judges it again). The mission's other tasks wait
/// behind it. [`Integrator::backs_off`] says the line once.
fn gate_wait(mission: &Mission, task: &Task) -> Option<(Wait, String)> {
    // One clock, the database's: the due times are its own. A mission read
    // without it (never from the store) waits for nothing.
    let now = mission.now_ms?;
    if let Some(wait) = room_wait(mission, task.id, now) {
        return Some((
            Wait::Room,
            format!(
                "integrate: mission {}: the gate had no room; task {} is judged again in {}s",
                mission.id,
                task.id,
                wait.as_secs()
            ),
        ));
    }
    host_wait(mission, task.id, now)
        .map(|wait| {
            (
                Wait::HostFault,
                format!(
                    "integrate: mission {}: the gate's last run on task {} was a host fault ({} in \
                 a row); it is judged again in {}s",
                    mission.id,
                    task.id,
                    mission.gate_host_faults,
                    wait.as_millis().div_ceil(1000)
                ),
            )
        })
        .or_else(|| {
            abort_wait(mission, now).map(|wait| {
                (
                    Wait::Abort,
                    format!(
                        "integrate: mission {}: the gate's last run on task {} aborted as \
                     infrastructure ({} abort(s) in a row); it is judged again in {}s",
                        mission.id,
                        task.id,
                        mission.gate_aborts,
                        wait.as_millis().div_ceil(1000)
                    ),
                )
            })
        })
}

/// The nightly's red on a source (gate v2 step 5b, sync/design-nightly-
/// min.md): its fact file `<root>/nightly/<name>.json`, which
/// scripts/rsi/nightly.sh writes for `$SPAWN_LIVE/missions/<name>.git`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NightlyRed {
    /// The main of the first red run of this red.
    pub(crate) since: String,
    /// The scenarios that failed.
    pub(crate) failed: Vec<String>,
}

/// The nightly's red on `source`, read from `<root>/nightly/<name>.json`
/// (`<name>`: the source's last path component without `.git`): the fact's
/// `red_since` while it is set. nightly.sh sets it at a red run, keeps it
/// through a skipped run (nothing ran that showed main fixed), and clears
/// it at a green or flaky run. None for a source with no fact, a fact that
/// cannot be read, or one with no red: a nightly that does not run holds
/// nothing (its own alert, nightly_stale, says so).
pub(crate) fn nightly_red(root: &Path, source: &str) -> Option<NightlyRed> {
    let name = Path::new(source).file_name()?.to_str()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return None;
    }
    let text = std::fs::read_to_string(root.join("nightly").join(format!("{name}.json"))).ok()?;
    let fact: Value = serde_json::from_str(&text).ok()?;
    let since = fact["red_since"]
        .as_str()
        .filter(|since| !since.is_empty())?;
    let failed = fact["failed"]
        .as_array()
        .map(|names| {
            names
                .iter()
                .filter_map(|name| name.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some(NightlyRed {
        since: since.to_string(),
        failed,
    })
}

/// The commit the controller holding `scenarios` was built from: the
/// `<name>-<40 hex>` directory under a `controllers` directory on the
/// scenarios' physical path (deploy/controller.sh builds
/// `controllers/<name>-<commit>`; the mission's gate names it through the
/// `controllers/<name>` symlink). None for scenarios not in a controller.
pub(crate) fn controller_commit(scenarios: &Path) -> Option<String> {
    let physical = std::fs::canonicalize(scenarios).unwrap_or_else(|_| scenarios.to_path_buf());
    let parts: Vec<&std::ffi::OsStr> = physical.iter().collect();
    parts.windows(2).find_map(|pair| {
        if pair[0] != "controllers" {
            return None;
        }
        let name = pair[1].to_str()?;
        let (_, commit) = name.rsplit_once('-')?;
        (commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| commit.to_ascii_lowercase())
    })
}

/// Whether the controller holding `scenarios` lags the commit `landed`
/// (the owner's latest landing, already read through the commit map, in the
/// repository at `repository`: the mirror or the source itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ControllerLag {
    /// Not behind: one commit, the scenarios in no controller, or the
    /// controller's commit not `landed`'s ancestor there.
    No,
    /// `landed` is newer than the controller's commit (as it is now, the
    /// commit map's new id for one built before a history rewrite).
    Behind(String),
    /// The controller's commit was dropped by the rewrite, or is in neither
    /// the commit map nor the repository: why (objective 178). Never behind.
    Unknown(String),
}

/// Whether the controller `scenarios` come from is behind the commit
/// `landed`: its commit (`controller_commit`) is read through `now` (the
/// commit map, then the repository: [`crate::commit_now::commit_now`])
/// before the ancestry check, so a controller built before a history
/// rewrite is compared by its new id. A dropped or unknown commit is
/// [`ControllerLag::Unknown`] with its sentence; an error of `now` (the
/// store's) is an error, not a verdict.
pub(crate) fn controller_behind(
    repository: &Path,
    scenarios: &Path,
    landed: &str,
    now: impl FnOnce(&str) -> Result<CommitNow, String>,
) -> Result<ControllerLag, String> {
    let Some(recorded) = controller_commit(scenarios) else {
        return Ok(ControllerLag::No);
    };
    let controller = match now(&recorded)?.id_or_why("the controller's commit", &recorded) {
        Ok(controller) => controller,
        Err(why) => return Ok(ControllerLag::Unknown(why)),
    };
    if landed.eq_ignore_ascii_case(&controller) {
        return Ok(ControllerLag::No);
    }
    let repository = repository.to_string_lossy();
    let behind = git(&[
        "-C",
        &repository,
        "merge-base",
        "--is-ancestor",
        &controller,
        landed,
    ])
    .is_ok();
    Ok(if behind {
        ControllerLag::Behind(controller)
    } else {
        ControllerLag::No
    })
}

/// Why a task waits, for saying each wait once ([`Integrator::waiting`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Wait {
    /// The gate had no room last time: its backoff.
    Room,
    /// The gate's last run on it was a host fault: until the due time.
    HostFault,
    /// The gate's last run was an infrastructure abort (exit 3 / setup
    /// refusal): the controlled 15/60/180 s backoff until `gate_abort_due_ms`.
    Abort,
    /// Main of its source is red.
    Red,
    /// Every gate slot is taken.
    Gate,
    /// The CPU has no room for its gate.
    Cpu,
    /// The owner's latest landing on its source is newer than the
    /// controller its scenarios come from: its deploy has not switched the
    /// controller yet (P22).
    Controller,
    /// The controller's commit was dropped by a history rewrite or is an
    /// unknown commit (objective 178): said once, never a wait.
    ControllerUnknown,
    /// The nightly found main of its source red (gate v2 step 5b).
    NightlyRed,
    /// The load-sensitive bound parked its pushed commit.
    Parked,
}

/// Whether a wait was said this pass or before, for [`Integrator::backs_off`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    /// It starts waiting: the line was printed.
    Now,
    /// It went on waiting: said when it started.
    Before,
}

/// One active owner's hold, as [`PostgresStore::source_holds`] reads it.
#[derive(Debug, Clone, Deserialize)]
struct SourceHold {
    source: String,
    hold: i64,
    expires_ms: i64,
}

/// The active holds and the database's clock when they were read.
#[derive(Debug, Clone, Deserialize)]
struct SourceHolds {
    now_ms: i64,
    #[serde(default)]
    holds: Vec<SourceHold>,
}

/// The holds whose `expires_ms` the database's clock (`now_ms`) has reached.
fn expired(holds: &SourceHolds) -> impl Iterator<Item = &SourceHold> {
    holds
        .holds
        .iter()
        .filter(move |hold| hold.expires_ms <= holds.now_ms)
}

/// Record `source.hold_expired` for every active hold whose `expires_ms` the
/// database's clock has reached, whichever missions are on its source. Only
/// that record ends the hold: past `expires_ms` without it nothing lands.
/// The store refuses it for a hold released or renewed meanwhile (the
/// record first wins), which is said and changes nothing.
fn expire_holds(store: &PostgresStore) -> Result<(), String> {
    let holds: SourceHolds =
        serde_json::from_value(store.source_holds().map_err(|error| error.to_string())?)
            .map_err(|error| format!("source holds: {error}"))?;
    for hold in expired(&holds) {
        match store.hold_expired(&hold.source, hold.hold) {
            Ok(event) => println!(
                "integrate: the owner's hold {} on {} reached its bound: expired (record {event}); \
                 landings there resume",
                hold.hold, hold.source
            ),
            Err(error) => eprintln!(
                "integrate: the owner's hold {} on {}: {error}",
                hold.hold, hold.source
            ),
        }
    }
    Ok(())
}

pub(crate) fn record(store: &PostgresStore, value: &Value) -> Result<(), String> {
    record_id(store, value).map(|_| ())
}

/// [`record`], returning the record's event id: what a drift caused by the
/// record names (`crate::drift`).
pub(crate) fn record_id(store: &PostgresStore, value: &Value) -> Result<i64, String> {
    store
        .integrator_record(&judging::named(&bound(value)))
        .map_err(|error| error.to_string())
}

/// [`record`] a gate's verdict and, when it is a quality rejection
/// (`rejected`; never a conflict, an incompatible head, a host fault, no
/// room, an abort or a stale judging) of a task routed through the grading
/// catalog whose stepped-up rework its preset no longer takes
/// (crate::grading `gate_reroute`), reroute the rework in the same
/// statement (`task.rerouted`, docs/agent-grading.md): the verdict and its
/// reroute are recorded both or neither, as a review's `spawn task
/// reject` records them. A reroute the catalog or the store refuses never
/// costs the verdict: it is said, and the verdict is recorded alone.
/// Returns the `task.rerouted` record when there is one.
pub(crate) fn record_gated(store: &PostgresStore, value: &Value) -> Result<Option<Value>, String> {
    let task = value["id"].as_i64();
    let verdict = value["verdict"].as_str().unwrap_or_default();
    let reroute = match task.map(|task| crate::grading::gate_reroute(store, task, verdict)) {
        Some(Ok(reroute)) => reroute,
        Some(Err(error)) => {
            eprintln!("integrate: task {task:?}: agent grading's step-up not read: {error}");
            None
        }
        None => None,
    };
    let bounded = bound(value);
    let named = judging::named(&bounded);
    // Why the step-up was not recorded with the verdict, said only once the
    // verdict itself is recorded: a verdict the integrator refuses (a stale
    // revision, one already recorded) is refused as before, alone.
    let unrouted = match reroute {
        Some(crate::missions::ReworkReroute {
            route: Ok(decision),
            revision,
            ..
        }) => match store.integrator_record_rerouted(
            &named,
            &decision.preset_id,
            revision,
            decision.routed_difficulty,
        ) {
            Ok((_, rerouted)) => return Ok(Some(rerouted)),
            Err(error) => Some(format!(
                "the gate's rework step-up to preset {} was refused ({error}): the verdict \
                 is recorded alone",
                decision.preset_id
            )),
        },
        Some(crate::missions::ReworkReroute {
            route: Err(error), ..
        }) => Some(format!(
            "the gate's rejection steps its rework up, but {error}: it stays on its preset"
        )),
        None => None,
    };
    store
        .integrator_record(&named)
        .map_err(|error| error.to_string())?;
    if let Some(why) = unrouted {
        eprintln!("integrate: task {task:?}: {why}");
    }
    Ok(None)
}

/// What a verdict is a statement about (objective 035): `code` for a verdict
/// on the work (`accepted`, `rejected`, `conflict`, `incompatible`),
/// `infrastructure` for one where the host could not judge it (`aborted`,
/// `host_fault` whatever its evidence, `no_room`), `superseded` for `stale`
/// (nothing was judged). A verdict added later must be given its class
/// here; `None` for one that has none, and no record carries any other.
pub(crate) fn verdict_class(verdict: &str) -> Option<&'static str> {
    match verdict {
        "accepted" | "rejected" | "conflict" | "incompatible" => Some("code"),
        "aborted" | "host_fault" | "no_room" => Some("infrastructure"),
        "stale" => Some("superseded"),
        _ => None,
    }
}

/// A record as the integrator writes it: every `task.gated` names its
/// verdict's class ([`verdict_class`]), and one that does not say what it
/// judged and where (a record no gate ran for) carries `inputs` with what it
/// knows (its `base`, its `candidate`, the rest null) and `env` null. Any
/// other record goes as it is.
fn bound(value: &Value) -> Value {
    let mut value = value.clone();
    if value["type"] != "task.gated" {
        return value;
    }
    if let Some(class) = verdict_class(value["verdict"].as_str().unwrap_or_default()) {
        value["class"] = json!(class);
    }
    if value.get("inputs").is_none() {
        value["inputs"] = inputs::known(value["base"].as_str(), value["candidate"].as_str());
    }
    if value.get("env").is_none() {
        value["env"] = Value::Null;
    }
    value
}

fn attach_gate_attestation(
    store: &PostgresStore,
    d6_store: &spawn_host::CasMerkleStore,
    task_id: i64,
    record_value: &mut Value,
) -> Result<(), String> {
    let has_contract = store
        .task_contract_held(task_id)
        .map_err(|error| error.to_string())?
        .is_some();
    let Some(ctx) = store
        .task_signing_context(task_id)
        .map_err(|error| error.to_string())?
    else {
        if has_contract {
            return Err(format!(
                "contracted task {task_id} lacks sealed handoff or D6 snapshots for gate attestation"
            ));
        }
        return Ok(());
    };
    let candidate_str = record_value
        .get("candidate")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("task {task_id} accepted record lacks candidate"))?
        .to_string();
    let verifier = crate::config::env_value("SPAWN_GATE_VERIFIER")
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            record_value["env"]["host"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "spawn-integrator".to_string());
    let key_path = crate::config::env_value("SPAWN_GATE_SIGNING_KEY_FILE")
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            format!("contracted task {task_id} requires SPAWN_GATE_SIGNING_KEY_FILE for gate attestation")
        })?;
    let verifier_digest =
        resolve_gate_verifier_digest(&record_value["inputs"], &record_value["env"])?;
    record_value["handoff_digest"] = json!(ctx.handoff_digest.to_string());
    record_value["handoff_commit"] = json!(ctx.handoff.commit.as_str());
    record_value["verifier"] = json!(verifier);
    record_value["verifier_digest"] = json!(verifier_digest.to_string());
    let sig = sign_gate_attestation(&GateSigningRequest {
        store,
        d6_store,
        ctx: &ctx,
        candidate_str: &candidate_str,
        verifier: &verifier,
        verifier_digest,
        record_value,
        key_path: std::path::Path::new(&key_path),
    })?;
    record_value["attestation_signature"] = json!(sig);
    Ok(())
}

pub(super) fn resolve_gate_verifier_digest(
    inputs: &Value,
    env: &Value,
) -> Result<spawn_core::coord::Sha256, String> {
    let hex = inputs
        .get("scenarios_sha256")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "gate inputs missing scenarios_sha256 required for verifier_digest".to_string()
        })?;
    let scenarios_digest: spawn_core::coord::Sha256 = format!("sha256:{hex}")
        .parse()
        .map_err(|error| format!("gate inputs invalid scenarios_sha256 {hex:?}: {error}"))?;
    let gate_hex = env
        .get("gate_script_sha256")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "gate env missing gate_script_sha256 required for verifier_digest".to_string()
        })?;
    let gate_digest: spawn_core::coord::Sha256 = format!("sha256:{gate_hex}")
        .parse()
        .map_err(|error| format!("gate env invalid gate_script_sha256 {gate_hex:?}: {error}"))?;
    let mut preimage = Vec::from(b"spawn-gate-verifier-v1".as_slice());
    preimage.extend_from_slice(scenarios_digest.as_bytes());
    preimage.extend_from_slice(gate_digest.as_bytes());
    Ok(spawn_core::coord::Sha256::of(&preimage))
}

fn normalize_scenario_token(raw: &str) -> String {
    let base = raw.trim().rsplit('/').next().unwrap_or(raw.trim());
    base.strip_suffix(".sh").unwrap_or(base).to_owned()
}

fn collect_norm_set(value: Option<&Value>) -> std::collections::BTreeSet<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(normalize_scenario_token)
        .filter(|s| !s.is_empty())
        .collect()
}

fn matches_test_token(entry: &str, expected: &str) -> bool {
    let entry = entry.trim();
    let expected = expected.trim();
    entry == expected
        || entry
            .strip_prefix(expected)
            .is_some_and(|rest| rest.starts_with("::"))
        || entry
            .strip_suffix(expected)
            .is_some_and(|prefix| prefix.ends_with("::"))
}

#[cfg(test)]
pub(super) fn verify_gate_acceptance_evidence(
    acceptance: &[spawn_core::coord::Acceptance],
    record_value: &Value,
) -> Result<(), String> {
    verify_gate_acceptance_evidence_with_review(acceptance, record_value, false)
}

pub(super) fn verify_gate_acceptance_evidence_with_review(
    acceptance: &[spawn_core::coord::Acceptance],
    record_value: &Value,
    has_signed_review: bool,
) -> Result<(), String> {
    use spawn_core::coord::Acceptance;

    if record_value.get("verdict").and_then(Value::as_str) != Some("accepted") {
        return Err("cannot sign gate attestation unless verdict is accepted".to_string());
    }
    if record_value.get("probe").and_then(Value::as_bool) == Some(true) {
        return Err("cannot sign full gate acceptance on a red-main probe verdict".to_string());
    }
    let mut excluded = collect_norm_set(record_value.get("quarantined"));
    excluded.extend(collect_norm_set(record_value.get("main_red_scenarios")));
    let passed: std::collections::BTreeSet<String> = collect_norm_set(record_value.get("passed"))
        .difference(&excluded)
        .cloned()
        .collect();
    let task_scenario = record_value
        .get("inputs")
        .and_then(|inputs| inputs.get("scenario"))
        .and_then(Value::as_str)
        .map(normalize_scenario_token)
        .filter(|s| !s.is_empty() && !excluded.contains(s));
    let verified_tests: Vec<&str> = record_value
        .get("verified_tests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    for item in acceptance {
        match item {
            Acceptance::Check { name } => {
                let norm = normalize_scenario_token(name.as_str());
                let ok = passed.contains(&norm) || passed.contains(&format!("check-{norm}"));
                if !ok {
                    return Err(format!(
                        "gate verdict lacks passed check evidence for Check({})",
                        name.as_str()
                    ));
                }
            }
            Acceptance::Scenario { name } => {
                let norm = normalize_scenario_token(name.as_str());
                let ok = passed.contains(&norm) || task_scenario.as_deref() == Some(norm.as_str());
                if !ok {
                    return Err(format!(
                        "gate verdict lacks executed Scenario({}) evidence",
                        name.as_str()
                    ));
                }
            }
            Acceptance::Test { name } => {
                let ran_tests = passed.contains("check-tests");
                let has_test = verified_tests
                    .iter()
                    .any(|entry| matches_test_token(entry, name.as_str()));
                if !ran_tests || !has_test {
                    return Err(format!(
                        "gate verdict lacks verified test evidence for Test({})",
                        name.as_str()
                    ));
                }
            }
            Acceptance::Review {} => {
                if !has_signed_review {
                    return Err(
                        "contract requires independent signed Review acceptance before gate landing"
                            .to_string(),
                    );
                }
            }
        }
    }
    Ok(())
}

struct GateSigningRequest<'a> {
    store: &'a PostgresStore,
    d6_store: &'a spawn_host::CasMerkleStore,
    ctx: &'a spawn_postgres::TaskSigningContext,
    candidate_str: &'a str,
    verifier: &'a str,
    verifier_digest: spawn_core::coord::Sha256,
    record_value: &'a Value,
    key_path: &'a std::path::Path,
}

fn resolve_judged_base(
    store: &PostgresStore,
    task_id: i64,
    record_value: &Value,
) -> Result<(spawn_core::coord::BaseRef, String), String> {
    let base_str = record_value
        .get("base")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("task {task_id} accepted record lacks base commit"))?;
    let commit = spawn_core::id::CommitId::new(base_str)
        .map_err(|error| format!("task {task_id} judged base commit: {error}"))?;
    let snap = store
        .get_snapshot_by_oid(base_str)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("task {task_id} judged base {base_str} has no D6 snapshot"))?;
    let snapshot = snap
        .id
        .parse()
        .map_err(|error| format!("task {task_id} judged base snapshot {}: {error}", snap.id))?;
    Ok((spawn_core::coord::BaseRef { commit, snapshot }, snap.tree))
}

fn build_gate_result_merge(
    ctx: &spawn_postgres::TaskSigningContext,
    result_commit: &spawn_core::id::CommitId,
    judged_base: spawn_core::coord::BaseRef,
    snap_parents: &[String],
) -> Result<spawn_core::coord::ResultMerge, String> {
    use spawn_core::coord::{MergeCandidateBinding, NonEmpty, ResultMerge, Sha256};

    if *result_commit == ctx.handoff.commit {
        return Ok(if judged_base == ctx.held.contract.base {
            ResultMerge::Direct {}
        } else {
            ResultMerge::Rebased { judged_base }
        });
    }
    let parents = snap_parents
        .iter()
        .map(|p| {
            p.parse::<Sha256>()
                .map_err(|error| format!("candidate parent {p}: {error}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let result_parents = NonEmpty::new(parents)
        .map_err(|error| format!("task {} merge parents: {error}", ctx.held.contract.task))?;
    Ok(ResultMerge::Merged(MergeCandidateBinding {
        base_snapshot: ctx.held.contract.base.snapshot,
        judged_base,
        handoff_commit: ctx.handoff.commit.clone(),
        handoff_snapshot: ctx.handoff_snapshot,
        result_parents,
    }))
}

fn sign_gate_attestation(req: &GateSigningRequest<'_>) -> Result<String, String> {
    use spawn_core::coord::{
        AttestationKind, AttestationStatement, BaseRef, Sha256, Text, attestation_statement_bytes,
        merkle_changes_digest,
    };

    let task_id = req.ctx.held.contract.task;
    if req
        .verifier
        .trim()
        .eq_ignore_ascii_case(req.ctx.producer.trim())
    {
        return Err(format!(
            "self-verification refused: verifier {:?} matches task {task_id} producer {:?}",
            req.verifier, req.ctx.producer
        ));
    }
    let needs_review = req
        .ctx
        .held
        .contract
        .acceptance
        .iter()
        .any(|item| matches!(item, spawn_core::coord::Acceptance::Review {}));
    let has_signed_review = if needs_review {
        req.store
            .has_signed_review_for_handoff(task_id, &req.ctx.handoff_digest, &req.ctx.producer)
            .map_err(|error| error.to_string())?
    } else {
        false
    };
    verify_gate_acceptance_evidence_with_review(
        &req.ctx.held.contract.acceptance,
        req.record_value,
        has_signed_review,
    )?;
    let key = crate::coord_store::keys::load_signing_key(req.key_path)?;
    let (judged_base, judged_base_tree) =
        resolve_judged_base(req.store, task_id, req.record_value)?;
    let snap_row = req
        .store
        .get_snapshot_by_oid(req.candidate_str)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "task {task_id} accepted candidate {} has no D6 snapshot",
                req.candidate_str
            )
        })?;
    let result_commit = spawn_core::id::CommitId::new(req.candidate_str)
        .map_err(|error| format!("task {task_id} candidate commit: {error}"))?;
    let result_snapshot: Sha256 = snap_row
        .id
        .parse()
        .map_err(|error| format!("task {task_id} candidate snapshot {}: {error}", snap_row.id))?;
    let merkle_changes = crate::coord_store::keys::compute_d6_merkle_changes(
        req.d6_store,
        &judged_base_tree,
        &snap_row.tree,
    )?;
    let merkle_paths: std::collections::BTreeSet<spawn_core::coord::RepoPath> = merkle_changes
        .iter()
        .map(|change| change.path().clone())
        .collect();
    if merkle_paths != req.ctx.handoff.touched {
        return Err(format!(
            "task {task_id} judged D6 Merkle diff paths do not match sealed handoff.touched"
        ));
    }
    let evidence_digest = spawn_postgres::evidence_record_digest("task.gated", req.record_value)
        .map_err(|error| error.to_string())?;
    let result_merge =
        build_gate_result_merge(req.ctx, &result_commit, judged_base, &snap_row.parents)?;
    let statement = AttestationStatement {
        contract: req.ctx.held.digest,
        handoff: req.ctx.handoff_digest,
        producer: Text::new(&req.ctx.producer)
            .map_err(|error| format!("task {task_id} producer {:?}: {error}", req.ctx.producer))?,
        result: BaseRef {
            commit: result_commit,
            snapshot: result_snapshot,
        },
        result_merge,
        acceptance: req.ctx.held.contract.acceptance.clone(),
        merkle_changes_digest: merkle_changes_digest(&merkle_changes),
        signer: Text::new(req.verifier)
            .map_err(|error| format!("verifier identity {:?}: {error}", req.verifier))?,
        kind: AttestationKind::Gate {
            verifier_digest: req.verifier_digest,
            evidence_digest,
        },
    };
    let msg = attestation_statement_bytes(&statement).map_err(|error| error.to_string())?;
    Ok(key.sign_b64u(&msg))
}

struct PreGateHygieneRequest<'a> {
    store: &'a PostgresStore,
    repo: &'a LocalWorkspaceStore,
    mirror: &'a Path,
    mirror_path: &'a str,
    task_id: i64,
    main: &'a str,
    candidate: &'a str,
}

enum PreGateHygieneOutcome {
    Pass { impacted: Vec<String> },
    Rejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PreGateHygieneViolation {
    pub(super) invariant: &'static str,
    pub(super) path: Option<spawn_core::coord::RepoPath>,
    pub(super) detail: String,
}

pub(super) fn evaluate_pre_gate_contract_hygiene(
    contract: &spawn_core::coord::TaskContract,
    merkle_changes: &[spawn_core::coord::MerkleFileChange],
    protected_lists: &std::collections::BTreeMap<
        spawn_core::coord::Sha256,
        spawn_core::coord::ProtectedList,
    >,
    production_sources: &[spawn_core::coord::ProductionSource],
) -> Vec<PreGateHygieneViolation> {
    use spawn_core::coord::{Invariant, find_test_env_in_production};

    let mut violations = Vec::new();
    for change in merkle_changes {
        let path = change.path();
        if !contract.leases.iter().any(|lease| lease.path.covers(path)) {
            violations.push(PreGateHygieneViolation {
                invariant: "leases_respected",
                path: Some(path.clone()),
                detail: format!("modified {} outside contract leases", path.as_str()),
            });
        }
    }
    for invariant in &contract.invariants {
        let Invariant::ProtectedPathsUntouched { list } = invariant else {
            continue;
        };
        let Some(protected) = protected_lists.get(list) else {
            violations.push(PreGateHygieneViolation {
                invariant: "protected_paths_untouched",
                path: None,
                detail: format!("protected list {list} missing from CAS"),
            });
            continue;
        };
        for change in merkle_changes {
            let path = change.path();
            if protected.protects(path.as_str()) {
                violations.push(PreGateHygieneViolation {
                    invariant: "protected_paths_untouched",
                    path: Some(path.clone()),
                    detail: format!("touched protected path {}", path.as_str()),
                });
            }
        }
    }
    for source in production_sources {
        if let Some(variable) = find_test_env_in_production(&source.path, &source.content) {
            violations.push(PreGateHygieneViolation {
                invariant: "no_build_time_code",
                path: Some(source.path.clone()),
                detail: format!(
                    "production source {} references test env {variable} (ADR-013)",
                    source.path.as_str()
                ),
            });
        }
    }
    violations
}

fn format_hygiene_violations(violations: &[PreGateHygieneViolation]) -> String {
    let shown: Vec<String> = violations
        .iter()
        .take(5)
        .map(|violation| match &violation.path {
            Some(path) => format!(
                "[{}] {}: {}",
                violation.invariant,
                path.as_str(),
                violation.detail
            ),
            None => format!("[{}] {}", violation.invariant, violation.detail),
        })
        .collect();
    match violations.len().saturating_sub(5) {
        0 => format!("pre-gate contract hygiene violation: {}", shown.join("; ")),
        extra => format!(
            "pre-gate contract hygiene violation: {}; (+{extra} more)",
            shown.join("; ")
        ),
    }
}

fn filter_impact_crates(
    impact_result: Result<crate::coord_store::dag::WorkspaceImpact, String>,
) -> Vec<String> {
    match impact_result {
        Ok(impact) if !impact.root_wide => impact.impacted_crates,
        _ => Vec::new(),
    }
}

fn compute_d6_workspace_impact(
    cas: &spawn_host::CasMerkleStore,
    cand_tree: &str,
    touched: &[spawn_core::coord::RepoPath],
) -> Vec<String> {
    if touched.is_empty() {
        return Vec::new();
    }
    let result = crate::coord_store::dag::compute_workspace_impact_with_reader(
        |rel| {
            let path = spawn_core::coord::RepoPath::new(rel).map_err(|e| e.to_string())?;
            crate::coord_store::keys::read_d6_tree_text_file(
                cas,
                cand_tree,
                &path,
                crate::coord_store::dag::MAX_MANIFEST_BYTES,
            )
        },
        touched,
    );
    filter_impact_crates(result)
}

fn load_contract_protected_lists(
    cas_root: &Path,
    contract: &spawn_core::coord::TaskContract,
) -> Result<
    std::collections::BTreeMap<spawn_core::coord::Sha256, spawn_core::coord::ProtectedList>,
    String,
> {
    use spawn_core::coord::{Invariant, ProtectedList, Sha256};

    let mut needed = std::collections::BTreeSet::new();
    for invariant in &contract.invariants {
        if let Invariant::ProtectedPathsUntouched { list } = invariant {
            needed.insert(*list);
        }
    }
    let mut loaded = std::collections::BTreeMap::new();
    if needed.is_empty() {
        return Ok(loaded);
    }
    let ctx_cas = crate::coord_store::cas::ContextCas::open(cas_root)?;
    for digest in needed {
        let bytes = ctx_cas
            .get(&digest)?
            .ok_or_else(|| format!("protected list {digest} is missing from CAS"))?;
        let actual = Sha256::of(&bytes);
        if actual != digest {
            return Err(format!(
                "protected list {digest} digest mismatch: got {actual}"
            ));
        }
        let parsed = ProtectedList::parse(&bytes)?;
        loaded.insert(digest, parsed);
    }
    Ok(loaded)
}

fn read_git_blob_capped(
    mirror_path: &str,
    spec: &str,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let size_out = sources::controller_git()
        .args(["--git-dir", mirror_path, "cat-file", "-s", spec])
        .output()
        .map_err(|error| format!("git cat-file -s {spec}: {error}"))?;
    if !size_out.status.success() {
        return Err(format!(
            "unreadable git object for {label} ({spec}): {}",
            String::from_utf8_lossy(&size_out.stderr).trim()
        ));
    }
    let size: usize = std::str::from_utf8(&size_out.stdout)
        .unwrap_or_default()
        .trim()
        .parse()
        .map_err(|_| format!("invalid git object size for {label} ({spec})"))?;
    if size > max_bytes {
        return Err(format!(
            "{label} is {size} bytes, exceeding the {max_bytes}-byte hygiene limit"
        ));
    }
    let blob_out = sources::controller_git()
        .args(["--git-dir", mirror_path, "cat-file", "blob", spec])
        .output()
        .map_err(|error| format!("git cat-file blob {spec}: {error}"))?;
    if !blob_out.status.success() {
        return Err(format!("failed reading git blob {label} ({spec})"));
    }
    if blob_out.stdout.len() > max_bytes {
        return Err(format!("{label} exceeded {max_bytes}-byte hygiene limit"));
    }
    Ok(blob_out.stdout)
}

fn read_git_candidate_manifest(
    mirror_path: &str,
    candidate: &str,
    rel: &str,
) -> Result<Option<String>, String> {
    let list_out = sources::controller_git()
        .args([
            "--git-dir",
            mirror_path,
            "ls-tree",
            "-z",
            candidate,
            "--",
            rel,
        ])
        .output()
        .map_err(|error| format!("git ls-tree {candidate} {rel}: {error}"))?;
    if !list_out.status.success() {
        return Err(format!("git ls-tree failed for {rel}"));
    }
    if list_out.stdout.is_empty() {
        return Ok(None);
    }
    let rec = list_out
        .stdout
        .split(|&b| b == 0)
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let line = std::str::from_utf8(rec).map_err(|_| format!("{rel} git ls-tree not UTF-8"))?;
    let meta = line.split('\t').next().unwrap_or_default();
    let mut parts = meta.split_whitespace();
    let (Some(mode), Some(kind), Some(oid)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("malformed ls-tree entry for {rel}"));
    };
    if kind != "blob" || !matches!(mode, "100644" | "100755") {
        return Err(format!("manifest {rel} has non-regular mode {mode}/{kind}"));
    }
    let bytes = read_git_blob_capped(
        mirror_path,
        oid,
        crate::coord_store::dag::MAX_MANIFEST_BYTES,
        rel,
    )?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| format!("manifest {rel} is not valid UTF-8"))
}

fn parse_git_file_mode(
    mode: &str,
    path: &spawn_core::coord::RepoPath,
) -> Result<Option<spawn_core::coord::FileMode>, String> {
    use spawn_core::coord::FileMode;

    match mode {
        "000000" => Ok(None),
        "100644" => Ok(Some(FileMode::Regular)),
        "100755" => Ok(Some(FileMode::Executable)),
        other => Err(format!(
            "unsupported non-regular git Merkle entry mode {other} at {path}"
        )),
    }
}

fn parse_git_diff_entry(
    mirror_path: &str,
    header: &str,
    path: spawn_core::coord::RepoPath,
) -> Result<
    (
        spawn_core::coord::MerkleFileChange,
        Option<spawn_core::coord::ProductionSource>,
    ),
    String,
> {
    use spawn_core::coord::{MerkleFileChange, ProductionSource, Sha256, is_documentation_path};

    let meta = header
        .strip_prefix(':')
        .ok_or_else(|| format!("unexpected git diff header {header:?}"))?;
    let parts: Vec<&str> = meta.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(format!("malformed git diff header {header:?}"));
    }
    let (old_mode, new_mode, old_oid, new_oid, status) =
        (parts[0], parts[1], parts[2], parts[3], parts[4]);
    let base_mode = parse_git_file_mode(old_mode, &path)?;
    let res_mode = parse_git_file_mode(new_mode, &path)?;
    if status == "D" {
        let _ = base_mode.ok_or_else(|| format!("deleted git path {path} missing old mode"))?;
        return Ok((
            MerkleFileChange::Deleted {
                path,
                base_blob: Sha256::of(old_oid.as_bytes()),
            },
            None,
        ));
    }
    if !matches!(status, "A" | "M") {
        return Err(format!("unsupported git diff status {status:?} at {path}"));
    }
    let need_source =
        !is_documentation_path(&path) && !spawn_core::coord::is_pure_binary_asset(&path);
    let (result_blob, source) = if need_source {
        let bytes = read_git_blob_capped(
            mirror_path,
            new_oid,
            crate::coord_store::keys::MAX_SOURCE_BLOB_BYTES,
            path.as_str(),
        )?;
        let content = String::from_utf8(bytes)
            .map_err(|_| format!("production file {path} is not valid UTF-8"))?;
        let blob = Sha256::of(content.as_bytes());
        (
            blob,
            Some(ProductionSource {
                path: path.clone(),
                content,
            }),
        )
    } else {
        (Sha256::of(new_oid.as_bytes()), None)
    };
    let change = if status == "A" {
        MerkleFileChange::Added { path, result_blob }
    } else if old_oid == new_oid {
        let bm = base_mode.ok_or_else(|| format!("modified path {path} missing base mode"))?;
        let rm = res_mode.ok_or_else(|| format!("modified path {path} missing result mode"))?;
        if bm == rm {
            return Err(format!("git diff reported no-op change at {path}"));
        }
        MerkleFileChange::ModeChanged {
            path,
            blob: result_blob,
            base_mode: bm,
            result_mode: rm,
        }
    } else {
        MerkleFileChange::Modified {
            path,
            base_blob: Sha256::of(old_oid.as_bytes()),
            result_blob,
        }
    };
    Ok((change, source))
}

struct GitFallbackHygieneData {
    merkle_changes: Vec<spawn_core::coord::MerkleFileChange>,
    prod_sources: Vec<spawn_core::coord::ProductionSource>,
    impacted: Vec<String>,
}

fn git_fallback_merkle_and_impact(
    req: &PreGateHygieneRequest<'_>,
) -> Result<GitFallbackHygieneData, String> {
    let _hold = sources::hold_safe_mirror(req.mirror).map_err(|error| error.to_string())?;
    let diff = sources::controller_git()
        .args([
            "--git-dir",
            req.mirror_path,
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            req.main,
            req.candidate,
        ])
        .output()
        .map_err(|error| format!("git diff --raw: {error}"))?;
    if !diff.status.success() {
        return Err(format!(
            "git diff --raw failed: {}",
            String::from_utf8_lossy(&diff.stderr).trim()
        ));
    }
    let mut changes = Vec::new();
    let mut prod_sources = Vec::new();
    let mut fields = diff.stdout.split(|&byte| byte == 0);
    while let Some(header_raw) = fields.next() {
        if header_raw.is_empty() {
            continue;
        }
        let header = std::str::from_utf8(header_raw)
            .map_err(|_| "git diff header is not valid UTF-8".to_string())?;
        let path_raw = fields
            .next()
            .ok_or_else(|| "truncated git diff -z output".to_string())?;
        let path_str = std::str::from_utf8(path_raw)
            .map_err(|_| "git diff path is not valid UTF-8".to_string())?;
        let path = spawn_core::coord::RepoPath::new(path_str)
            .map_err(|error| format!("invalid repo path {path_str:?}: {error}"))?;
        let (change, source) = parse_git_diff_entry(req.mirror_path, header, path)?;
        changes.push(change);
        if let Some(src) = source {
            prod_sources.push(src);
        }
    }
    let touched: Vec<spawn_core::coord::RepoPath> =
        changes.iter().map(|c| c.path().clone()).collect();
    let impacted = if touched.is_empty() {
        Vec::new()
    } else {
        filter_impact_crates(
            crate::coord_store::dag::compute_workspace_impact_with_reader(
                |rel| read_git_candidate_manifest(req.mirror_path, req.candidate, rel),
                &touched,
            ),
        )
    };
    Ok(GitFallbackHygieneData {
        merkle_changes: changes,
        prod_sources,
        impacted,
    })
}

fn evaluate_held_contract_hygiene(
    cas_root: &Path,
    store: &PostgresStore,
    task_id: i64,
    merkle_changes: &[spawn_core::coord::MerkleFileChange],
    production_sources: &[spawn_core::coord::ProductionSource],
    impacted: Vec<String>,
) -> Result<PreGateHygieneOutcome, String> {
    let Some(held) = store
        .task_contract_held(task_id)
        .map_err(|error| error.to_string())?
    else {
        return Ok(PreGateHygieneOutcome::Pass { impacted });
    };
    let protected_lists = match load_contract_protected_lists(cas_root, &held.contract) {
        Ok(lists) => lists,
        Err(msg) => {
            return Ok(PreGateHygieneOutcome::Rejected(format!(
                "pre-gate contract hygiene violation: {msg}"
            )));
        }
    };
    let violations = evaluate_pre_gate_contract_hygiene(
        &held.contract,
        merkle_changes,
        &protected_lists,
        production_sources,
    );
    if violations.is_empty() {
        Ok(PreGateHygieneOutcome::Pass { impacted })
    } else {
        Ok(PreGateHygieneOutcome::Rejected(format_hygiene_violations(
            &violations,
        )))
    }
}

fn try_pre_gate_contract_hygiene(
    req: &PreGateHygieneRequest<'_>,
) -> Result<PreGateHygieneOutcome, String> {
    let cas = req.repo.d6_workspace().store().as_ref();
    let cas_root = cas.cas().root();
    let (D6SnapshotLookup::Found(base_snap), D6SnapshotLookup::Found(cand_snap)) = (
        Judge::lookup_d6_snapshot(req.repo.d6_workspace(), req.main)?,
        Judge::lookup_d6_snapshot(req.repo.d6_workspace(), req.candidate)?,
    ) else {
        let GitFallbackHygieneData {
            merkle_changes,
            prod_sources,
            impacted,
        } = match git_fallback_merkle_and_impact(req) {
            Ok(res) => res,
            Err(msg) => {
                return Ok(PreGateHygieneOutcome::Rejected(format!(
                    "pre-gate contract hygiene violation: {msg}"
                )));
            }
        };
        return evaluate_held_contract_hygiene(
            cas_root,
            req.store,
            req.task_id,
            &merkle_changes,
            &prod_sources,
            impacted,
        );
    };
    let merkle_changes = crate::coord_store::keys::compute_d6_merkle_changes(
        cas,
        &base_snap.tree.to_string(),
        &cand_snap.tree.to_string(),
    )?;
    let touched: Vec<spawn_core::coord::RepoPath> = merkle_changes
        .iter()
        .map(|change| change.path().clone())
        .collect();
    let impacted = compute_d6_workspace_impact(cas, &cand_snap.tree.to_string(), &touched);
    let text_changes: Vec<spawn_core::coord::MerkleFileChange> = merkle_changes
        .iter()
        .filter(|change| !spawn_core::coord::is_pure_binary_asset(change.path()))
        .cloned()
        .collect();
    let production_sources = match crate::coord_store::keys::read_d6_production_sources(
        cas,
        req.task_id,
        &cand_snap.tree.to_string(),
        &text_changes,
    ) {
        Ok(sources) => sources,
        Err(msg) => {
            return Ok(PreGateHygieneOutcome::Rejected(format!(
                "pre-gate contract hygiene violation: {msg}"
            )));
        }
    };
    evaluate_held_contract_hygiene(
        cas_root,
        req.store,
        req.task_id,
        &merkle_changes,
        &production_sources,
        impacted,
    )
}

fn halt(store: &PostgresStore, mission: &Mission, reason: &str) -> Result<(), String> {
    halt_naming(store, mission, reason, None)
}

/// [`halt`], naming the scenarios `gone` for a halt on the scenario floor
/// ([`floor_gone`]): the record's `gone`, which the board shows.
fn halt_naming(
    store: &PostgresStore,
    mission: &Mission,
    reason: &str,
    gone: Option<Vec<String>>,
) -> Result<(), String> {
    let mut halted = json!({"type": "mission.halted", "id": mission.id, "reason": reason});
    if let Some(gone) = &gone {
        halted["gone"] = json!(gone);
    }
    record(store, &halted)?;
    match gone {
        Some(gone) if !gone.is_empty() => println!(
            "integrate: mission {} HALTED: {reason} (gone: {})",
            mission.id,
            gone.join(", ")
        ),
        _ => println!("integrate: mission {} HALTED: {reason}", mission.id),
    }
    Ok(())
}

/// Recognize the halt reason [`halt_reason`] writes for the consecutive
/// infrastructure-abort rule: exactly `"<n> gate aborts in a row"` with
/// `n >= HALT_AFTER`. Other halts (scenario floor, unlandable source, ...)
/// and a human pause are never auto-resumed.
pub(crate) fn abort_halt_streak(reason: &str) -> Option<u32> {
    let rest = reason.strip_suffix(" gate aborts in a row")?;
    rest.parse::<u32>().ok().filter(|n| *n >= HALT_AFTER)
}

/// Maximum automatic `mission.resumed(by='auto-recovery')` recoveries per
/// human-reset episode (`SPAWN_MISSION_AUTO_RESUME_MAX`, default 3; a value
/// below 1 keeps the default). After the budget is spent the halt stays for a
/// human and is still alerted.
fn auto_resume_max() -> u32 {
    crate::config::env_value("SPAWN_MISSION_AUTO_RESUME_MAX")
        .and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(3)
}

/// Minimum gap between two automatic resumes (`SPAWN_MISSION_AUTO_RESUME_COOLDOWN_SECS`,
/// default 600 s = 10 min; 0 allowed for tests).
fn auto_resume_cooldown_ms() -> i64 {
    const DEFAULT_SECS: u64 = 600;
    crate::config::env_value("SPAWN_MISSION_AUTO_RESUME_COOLDOWN_SECS")
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or_else(
            || {
                i64::try_from(DEFAULT_SECS)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(1000)
            },
            |secs| i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000),
        )
}

/// The node degraded cooldown for the integrator's own poll (same env and
/// default as the spawn loop's): `SPAWN_NODE_DEGRADED_COOLDOWN_SECS` seconds,
/// default 900 (15 min).
fn integrate_node_degraded_cooldown_ms() -> i64 {
    const DEFAULT_SECS: u64 = 15 * 60;
    crate::config::env_value("SPAWN_NODE_DEGRADED_COOLDOWN_SECS")
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or_else(
            || {
                i64::try_from(DEFAULT_SECS)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(1000)
            },
            |secs| i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000),
        )
}

/// Why an abort-streak halt is auto-resumed now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoResume {
    /// A `source.moved` landed after the halt (a new controller/main commit).
    SourceMoved,
    /// A node auto-undegraded, enrolled or was undrained after the halt.
    NodeRecovered,
    /// Neither came, the halt's cooldown has elapsed and the cluster still
    /// runs a node that can take work: a transient gateway/engine blip that
    /// recovered without an event of its own.
    CooldownElapsed,
}

/// The reason an abort-streak halt may be auto-resumed now, from
/// `spawn_mission_auto_resume_signals`'s answer, the halt's time and its
/// cooldown: `None` when no repair signal came and the cooldown (or a
/// runnable node) does not justify it either.
pub(crate) fn auto_resume_reason(
    signals: &Value,
    halt_at: i64,
    now: i64,
    cooldown_ms: i64,
) -> Option<AutoResume> {
    let flag = |name: &str| signals.get(name).and_then(Value::as_bool).unwrap_or(false);
    if flag("source_moved") {
        return Some(AutoResume::SourceMoved);
    }
    if flag("node_recovered") {
        return Some(AutoResume::NodeRecovered);
    }
    let runnable = signals
        .get("runnable_nodes")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0;
    (runnable && now.saturating_sub(halt_at) >= cooldown_ms).then_some(AutoResume::CooldownElapsed)
}

/// When an abort-streak-halted mission may be auto-resumed at all (its
/// `halt_at`), given the auto-resume budget `max` and the inter-resume
/// cooldown: never a mission a human paused, never one past its budget, never
/// one resumed again inside the cooldown, and never a hand-built/old snapshot
/// without the halt time (the repair signals cannot be ordered without it;
/// a GATED read carries it). `None` otherwise (the halt stays for a human).
pub(crate) fn auto_resume_halt_time(
    mission: &Mission,
    now: i64,
    max: u32,
    cooldown_ms: i64,
) -> Option<i64> {
    mission.halted.as_deref().and_then(abort_halt_streak)?;
    if mission.paused || mission.auto_resume_count >= max {
        return None;
    }
    if let Some(last) = mission.last_auto_resume_ms
        && now.saturating_sub(last) < cooldown_ms
    {
        return None;
    }
    mission.halt_at_ms
}

/// Bounded automatic recovery of a mission halted ONLY by the consecutive
/// infrastructure-abort rule (PR self-heal, production task #4: three exit 3
/// in 63 s welded the mission for 6 h). It never lifts a human `pause` and
/// never touches a code rejection/floor halt. It records `mission.resumed`
/// with `by: "auto-recovery"` through the integrator channel (the SQL fold
/// clears the halt and counters and counts the budget) only when:
///
/// - the per-episode auto-resume budget and the inter-resume cooldown allow;
/// - a repair signal landed AFTER the halt (`source.moved` on the mission's
///   source — a new controller/main commit/deploy — or a node
///   auto-undegrade/enroll/undrain event), or the halt's cooldown elapsed
///   while a runnable node remained (a gateway/engine blip that recovered
///   without an event: live mission #1 sat halted 3 h after one, with the
///   worker nodes live the whole time).
///
/// Returns `Ok(true)` when the resume record was written (the caller treats
/// the source as moved and re-reads next pass). A racing human resume makes
/// the SQL guard refuse the record; that error is returned to the pass log.
fn maybe_auto_resume_abort_halt(store: &PostgresStore, mission: &Mission) -> Result<bool, String> {
    if mission
        .halted
        .as_deref()
        .and_then(abort_halt_streak)
        .is_none()
    {
        return Ok(false);
    }
    let max = auto_resume_max();
    let cooldown_ms = auto_resume_cooldown_ms();
    let now = mission.now_ms.unwrap_or_else(now_ms);
    let Some(halt_at) = auto_resume_halt_time(mission, now, max, cooldown_ms) else {
        if !mission.paused && mission.auto_resume_count >= max {
            eprintln!(
                "integrate: mission {}: abort-halt auto-resume budget ({max}) exhausted; \
                 the halt stays for a human (`spawn mission resume --id {})",
                mission.id, mission.id
            );
        }
        return Ok(false);
    };
    let signals = store
        .mission_auto_resume_signals(mission.id, halt_at)
        .map_err(|error| format!("mission {}: auto-resume signals: {error}", mission.id))?;
    let Some(reason) = auto_resume_reason(&signals, halt_at, now, cooldown_ms) else {
        return Ok(false);
    };
    let resume_record = json!({
        "type": "mission.resumed",
        "id": mission.id,
        "by": "auto-recovery",
        "reason": "abort-streak-infrastructure-recovered",
        "signals": {"source_moved": reason == AutoResume::SourceMoved,
                    "node_recovered": reason == AutoResume::NodeRecovered,
                    "cooldown_elapsed": reason == AutoResume::CooldownElapsed},
        "auto_resume": true,
    });
    record(store, &resume_record)?;
    println!(
        "integrate: mission {} AUTO-RESUMED after an abort-streak halt \
         (repair signal: {reason:?}; auto-resume {}/{} this episode); \
         the stuck gates and tasks continue",
        mission.id,
        mission.auto_resume_count + 1,
        max
    );
    Ok(true)
}

/// Submit the Stop of an aborted task's worker. Its outcome is the
/// command's: one that fails is pursued and escalated by the dispatcher
/// (`dispatch::stops`), like every Stop.
fn stop(store: &PostgresStore, task: &Task) -> Result<(), String> {
    stop_worker(store, task, "integrate-abort")
}

/// Submit the Stop of `task`'s worker, keyed `<key>-<task>` so a retried
/// pass submits it once (an abort over budget, a yield of its slot).
pub(crate) fn stop_worker(store: &PostgresStore, task: &Task, key: &str) -> Result<(), String> {
    let error = |error: &dyn std::fmt::Display| format!("stop task {}'s worker: {error}", task.id);
    let submission = Submission {
        agent_id: AgentId::new(task.agent_id.clone()).map_err(|e| error(&e))?,
        session_id: SessionId::new(task.session_id.clone()).map_err(|e| error(&e))?,
        idempotency_key: IdempotencyKey::new(format!("{key}-{}", task.id))
            .map_err(|e| error(&e))?,
        action: CommandAction::Stop {},
    };
    let principal = Principal::new(PRINCIPAL).map_err(|e| error(&e))?;
    store
        .submit(&principal, &submission)
        .map(|_| ())
        .map_err(|e| error(&e))
}

/// The work an overrun task keeps on its branch, once it reached the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kept {
    /// The source's `spawn/<agent>` holds the checkpoint: the branch, the
    /// commit and `git diff --stat main <commit>`.
    Work {
        branch: String,
        commit: String,
        diff: String,
    },
    /// The push has not happened yet: the next pass looks again.
    Waiting,
    /// The work never reached the branch (no checkpoint, no source, or the
    /// push failed): the branch alone is named, and the next task is told so.
    Lost { branch: String },
}

/// How long a Stop's final checkpoint may take to reach the source before
/// the work counts as lost (the pusher pushes within its interval, and
/// retries a failed push): `SPAWN_KEPT_WAIT_SECS`, a whole number of
/// seconds from 1 up; anything else is 30.
fn kept_wait_ms(text: Option<&str>) -> i64 {
    const DEFAULT: i64 = 30;
    text.and_then(|text| text.trim().parse::<i64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT)
        .saturating_mul(1_000)
}

/// Whether the source's `spawn/<agent>` holds `commit` (its ancestry), read
/// from the source itself, never assumed.
fn source_holds(source: &str, agent: &str, commit: &str) -> bool {
    sources::git(&[
        "--git-dir",
        source,
        "merge-base",
        "--is-ancestor",
        commit,
        &format!("refs/heads/spawn/{agent}"),
    ])
    .is_ok()
}

/// `git diff --stat main <commit>` in the source, the work's shape for the
/// task that continues it.
fn diff_stat(source: &str, commit: &str) -> String {
    sources::git(&["--git-dir", source, "diff", "--stat", "main", commit])
        .map(|text| text.trim_end().to_string())
        .unwrap_or_default()
}

/// The work `task` keeps on its branch: [`Kept`].
fn kept_work(store: &PostgresStore, mission: &Mission, task: &Task) -> Result<Kept, String> {
    let branch = format!("spawn/{}", task.agent_id);
    let Some(source) = mission.source.as_deref() else {
        return Ok(Kept::Lost { branch });
    };
    let wait_ms = kept_wait_ms(crate::config::env_value("SPAWN_KEPT_WAIT_SECS").as_deref());
    let Some(checkpoint) = store
        .checkpoint_at(&task.agent_id)
        .map_err(|error| error.to_string())?
    else {
        return Ok(Kept::Lost { branch });
    };
    let commit = checkpoint["commit"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let at_ms = checkpoint["at_ms"].as_i64().unwrap_or_default();
    if commit.is_empty() {
        return Ok(Kept::Lost { branch });
    }
    if source_holds(source, &task.agent_id, &commit) {
        return Ok(Kept::Work {
            diff: diff_stat(source, &commit),
            branch,
            commit,
        });
    }
    let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
    if now - at_ms >= wait_ms {
        return Ok(Kept::Lost { branch });
    }
    Ok(Kept::Waiting)
}

/// A path through the controller's symlink (`controllers/<name>` in the
/// live directory, switched by deploy/controller.sh), resolved once for a
/// step: what counts the scenarios, the gate and its scenarios are then one
/// deployed commit's, even if a switch happens while the gate runs (the
/// previous controller stays until nothing uses it). A path that does not
/// resolve stays as named; the step that reads it reports it.
fn pinned(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Per-mission gate script override (`<scenarios>/gate.sh`) when present,
/// falling back to the integrator's default gate script.
pub(crate) fn resolve_gate_script(default_gate: &Path, scenarios: &Path) -> PathBuf {
    let local = scenarios.join("gate.sh");
    if local.is_file() {
        local
    } else {
        default_gate.to_path_buf()
    }
}

/// The scenario that judges an objective task: its file (`<objective>.sh`,
/// named when the task was assigned) in the mission's scenarios directory as
/// it is now. Not the recorded path: a mission moved to another directory (the
/// owner's checkout to the deployed controller) must not keep judging its
/// tasks in flight with a scenario from the old one, which nothing deploys.
fn task_scenario(scenarios: &Path, recorded: Option<&str>) -> Option<PathBuf> {
    let name = Path::new(recorded?).file_name()?;
    Some(scenarios.join(name))
}

#[cfg(test)]
mod tests;

/// Objective 20: a gate failure that is the host's. The failures
/// check-tests.sh printed, in both of its forms; whose each one is; the test
/// database's log over the gate's window; the backoff, the hold and the
/// escalation; and no halt.
#[cfg(test)]
mod main_red_tests;

#[cfg(test)]
mod host_fault_tests;

/// Objective 33: a base that disagrees with itself (a scenario of it exited
/// 1 and then 0, before any candidate code ran) is objective 020's
/// `host_fault` with the evidence `base_disagrees`. Its record, its share of
/// 020's run and backoff, its own count in a row and the alert at three, and
/// no halt.
#[cfg(test)]
mod base_disagrees_tests;

/// A scenario the host cannot judge here (029's systemd user scopes): the
/// record says so, names the scenario, and is a host fault like any other.
#[cfg(test)]
mod cannot_judge_tests;

/// The integrator's passes against the test database
/// (`SPAWN_TEST_DATABASE_URL`; like the spawn-postgres tests, they do not
/// skip), each in a schema of its own, dropped afterwards, with real git
/// sources and a stub gate.
#[cfg(test)]
mod database_tests;

/// spawn-node v1 PR S5: the candidates' gates judged on a node first
/// (`SPAWN_GATE_REMOTE=node`), M3a and M3b, and the outcomes of section 6.2
/// on the ledger alone, against the test database.
#[cfg(test)]
mod remote_primary_tests;

#[cfg(test)]
mod adt_tests {
    use super::*;

    /// Only the task scenario's own measured failure, naming no failing test,
    /// is a metric non-improvement; a regression, an unstable scenario, a
    /// failing test or a scenario that printed no metric never is.
    #[test]
    fn only_a_measured_task_scenario_failure_is_metric_only() {
        let verdict = |reason: &str, metric: Option<&str>| gate::Verdict {
            accepted: false,
            reason: reason.to_string(),
            metric: metric.map(str::to_string),
            flakes: Vec::new(),
            main_red_scenarios: Vec::new(),
            validator_defects: Vec::new(),
            quarantined: Vec::new(),
            passed: Vec::new(),
            reused: Vec::new(),
            verified_tests: Vec::new(),
            output: String::new(),
        };
        let measured = Some("METRIC modern_share x=0.41");
        assert!(metric_only(&verdict(
            "scenario fails on the candidate",
            measured
        )));
        assert!(!metric_only(&verdict(
            "scenario fails on the candidate",
            None
        )));
        for reason in [
            "regression: 012.sh fails on the candidate",
            "scenario fails on the candidate (failing tests: a::b)",
            "scenario is unstable on the candidate (1 of 3): it must pass 3 of 3 runs",
        ] {
            assert!(!metric_only(&verdict(reason, measured)), "{reason}");
        }
    }

    fn base_mission_json() -> Value {
        json!({
            "id": 1,
            "gate": "/g",
            "accept": "review",
        })
    }

    fn parse_mission(patch: &[(&str, Value)]) -> Result<Mission, String> {
        let mut obj = base_mission_json();
        let map = obj.as_object_mut().expect("object");
        for (k, v) in patch {
            map.insert((*k).to_string(), v.clone());
        }
        serde_json::from_value(obj).map_err(|e| e.to_string())
    }

    fn base_task_json() -> Value {
        json!({
            "id": 10,
            "agent_id": "agent_a",
            "session_id": "session_a",
            "state": "reported",
        })
    }

    fn parse_task(patch: &[(&str, Value)]) -> Result<Task, String> {
        let mut obj = base_task_json();
        let map = obj.as_object_mut().expect("object");
        for (k, v) in patch {
            map.insert((*k).to_string(), v.clone());
        }
        serde_json::from_value(obj).map_err(|e| e.to_string())
    }

    #[test]
    fn mission_state_and_accept_policy_validate_at_boundary() {
        assert_eq!(
            parse_mission(&[]).expect("default").state,
            MissionState::Open
        );
        for (raw, expected) in [
            ("open", MissionState::Open),
            ("active", MissionState::Active),
            ("done", MissionState::Done),
            ("dropped", MissionState::Dropped),
        ] {
            let m = parse_mission(&[("state", json!(raw))]).expect(raw);
            assert_eq!(m.state, expected);
        }
        for bad in ["", "closed", "Open"] {
            assert!(parse_mission(&[("state", json!(bad))]).is_err(), "{bad}");
        }

        assert_eq!(
            parse_mission(&[("accept", json!("review"))])
                .expect("review")
                .accept_policy(),
            Ok(AcceptPolicy::Review)
        );
        assert_eq!(
            parse_mission(&[("accept", json!("gate"))])
                .expect("gate")
                .accept_policy(),
            Ok(AcceptPolicy::Gate)
        );
        for bad in ["", "auto", "GATE"] {
            assert!(parse_mission(&[("accept", json!(bad))]).is_err(), "{bad}");
        }
    }

    #[test]
    fn room_run_enforces_coupled_invariants() {
        assert_eq!(
            parse_mission(&[]).expect("idle").room_run(),
            Ok(RoomRun::Idle)
        );
        let active = parse_mission(&[
            ("gate_room_task", json!(7)),
            ("gate_room_since_ms", json!(1000)),
            ("gate_room_last_ms", json!(1000)),
            ("gate_room_waits", json!(1)),
            ("gate_room_escalated", json!(false)),
        ])
        .expect("active same ts");
        assert_eq!(
            active.room_run(),
            Ok(RoomRun::Active {
                task: 7,
                since_ms: 1000,
                last_ms: 1000,
                waits: NonZeroU32::new(1).expect("nz"),
                escalated: false,
            })
        );
        assert!(parse_mission(&[("gate_room_waits", json!(1))]).is_err());
        assert!(parse_mission(&[("gate_room_escalated", json!(true))]).is_err());
        assert!(parse_mission(&[("gate_room_task", json!(7))]).is_err());
        assert!(
            parse_mission(&[
                ("gate_room_task", json!(7)),
                ("gate_room_since_ms", json!(1000)),
                ("gate_room_last_ms", json!(1200)),
                ("gate_room_waits", json!(0)),
            ])
            .is_err()
        );
        let backward = parse_mission(&[
            ("gate_room_task", json!(7)),
            ("gate_room_since_ms", json!(2000)),
            ("gate_room_last_ms", json!(1000)),
            ("gate_room_waits", json!(1)),
        ])
        .expect("non-monotonic wall clock last_ms < since_ms is accepted");
        assert_eq!(
            backward.room_run(),
            Ok(RoomRun::Active {
                task: 7,
                since_ms: 2000,
                last_ms: 1000,
                waits: NonZeroU32::new(1).expect("nz"),
                escalated: false,
            })
        );
    }

    #[test]
    fn host_fault_run_enforces_wire_and_store_boundaries() {
        let valid_active = parse_mission(&[
            ("now_ms", json!(5000)),
            ("gate_host_faults", json!(2)),
            ("gate_host_task", json!(4)),
            ("gate_host_due_ms", json!(8000)),
            ("gate_base_disagrees", json!(1)),
        ])
        .expect("active host fault");
        assert_eq!(
            valid_active.host_fault_run(),
            Ok(HostFaultRun::Active {
                faults: NonZeroU32::new(2).expect("nz"),
                task: 4,
                due_ms: Some(8000),
                base_disagrees: 1,
            })
        );
        assert!(parse_mission(&[("gate_base_disagrees", json!(1))]).is_err());
        assert!(parse_mission(&[("gate_host_due_ms", json!(8000))]).is_err());

        // DB boundary rejects partial host fault runs and missing now_ms.
        let mut store_row = base_mission_json();
        assert!(parse_gated_missions(json!([store_row])).is_err());
        store_row["now_ms"] = json!(5000);
        assert!(parse_gated_missions(json!([store_row.clone()])).is_ok());
        store_row["gate_host_task"] = json!(4);
        assert!(parse_gated_missions(json!([store_row.clone()])).is_err());
        store_row["gate_host_faults"] = json!(1);
        store_row["gate_host_task"] = Value::Null;
        assert!(parse_gated_missions(json!([store_row])).is_err());
    }

    #[test]
    fn rejection_run_and_scenario_floor_enforce_invariants() {
        assert_eq!(
            parse_mission(&[]).expect("idle").rejection_run(),
            Ok(RejectionRun::Idle)
        );
        assert!(parse_mission(&[("gate_rejection_objective", json!(19))]).is_err());

        let scoped = parse_mission(&[
            ("gate_rejections", json!(3)),
            ("gate_rejection_objective", json!(19)),
            ("objectives", json!({"backlog": "/b", "resident": "r"})),
        ])
        .expect("scoped");
        assert_eq!(
            scoped.rejection_run(),
            Ok(RejectionRun::SingleObjective {
                count: NonZeroU32::new(3).expect("nz"),
                objective: 19,
            })
        );
        assert_eq!(halt_reason(&scoped, 0), None, "rejections halt nothing");

        let mixed = parse_mission(&[
            ("gate_rejections", json!(3)),
            ("objectives", json!({"backlog": "/b", "resident": "r"})),
        ])
        .expect("mixed");
        assert_eq!(
            mixed.rejection_run(),
            Ok(RejectionRun::MixedOrUnscoped {
                count: NonZeroU32::new(3).expect("nz"),
            })
        );
        assert_eq!(halt_reason(&mixed, 0), None, "a mixed run halts nothing");

        assert!(parse_mission(&[("scenario_names", json!(["a.sh"]))]).is_err());
        let floor = parse_mission(&[("scenario_floor", json!(2))]).expect("legacy floor");
        assert_eq!(
            floor.scenario_floor_state(),
            Ok(ScenarioFloor::Set {
                count: NonZeroU32::new(2).expect("nz"),
                names: None,
            })
        );
    }

    /// `SPAWN_MAX_PATCH_BYTES`: a whole number of bytes clamped to
    /// 1 MiB..=256 MiB, the 64 MiB default for anything else.
    #[test]
    fn the_patch_bound_is_a_clamped_setting() {
        assert_eq!(patch_bytes(None), MAX_PATCH_BYTES);
        assert_eq!(MAX_PATCH_BYTES, 64 << 20);
        assert_eq!(patch_bytes(Some(" 8388608 ")), 8 << 20);
        assert_eq!(patch_bytes(Some("1")), MIN_PATCH_BYTES, "clamped up");
        assert_eq!(
            patch_bytes(Some("9999999999")),
            PATCH_BYTES_CEILING,
            "clamped down"
        );
        assert_eq!(patch_bytes(Some("lots")), MAX_PATCH_BYTES);
        assert_eq!(patch_bytes(Some("-1")), MAX_PATCH_BYTES);
        assert_eq!(patch_bytes_words(64 << 20), "64 MiB");
        assert_eq!(patch_bytes_words(1_500_000), "1500000 bytes");
    }

    #[test]
    fn source_red_hold_and_load_sensitive_validate_at_boundary() {
        assert!(parse_mission(&[("hold", json!(7))]).is_err());
        assert!(
            parse_mission(&[(
                "red",
                json!({"main": "abc", "scenario": "01.sh", "since_ms": 10, "latest_ms": 20}),
            )])
            .is_err()
        );
        assert!(
            parse_mission(&[
                ("source", json!("/srv/repo.git")),
                (
                    "red",
                    json!({"main": "", "scenario": "01.sh", "since_ms": 10, "latest_ms": 20}),
                ),
            ])
            .is_err()
        );
        let backward_red = parse_mission(&[
            ("source", json!("/srv/repo.git")),
            (
                "red",
                json!({"main": "abc", "scenario": "01.sh", "since_ms": 30, "latest_ms": 20}),
            ),
        ])
        .expect("non-monotonic wall clock latest_ms < since_ms is accepted");
        let red = backward_red.red.expect("red");
        assert_eq!(red.since_ms, 30);
        assert_eq!(red.latest_ms, 20);

        let observed =
            parse_task(&[("gate_load_sensitive_pushed", json!("deadbeef"))]).expect("obs");
        assert!(matches!(
            observed.load_sensitive_state(),
            Ok(LoadSensitiveState::Observed {
                pushed: "deadbeef",
                scenarios: []
            })
        ));
        let parked = parse_task(&[
            ("gate_load_sensitive_pushed", json!("deadbeef")),
            ("gate_load_sensitive_scenarios", json!(["09.sh"])),
            ("gate_parked_pushed", json!("deadbeef")),
        ])
        .expect("parked");
        assert!(matches!(
            parked.load_sensitive_state(),
            Ok(LoadSensitiveState::Parked {
                pushed: "deadbeef",
                ..
            })
        ));
        assert!(parse_task(&[("gate_parked_pushed", json!("deadbeef"))]).is_err());
        assert!(parse_task(&[("gate_load_sensitive_scenarios", json!(["09.sh"]))]).is_err());
        assert!(
            parse_task(&[
                ("gate_load_sensitive_pushed", json!("aaa")),
                ("gate_parked_pushed", json!("bbb")),
            ])
            .is_err()
        );
    }

    #[test]
    fn run_mode_and_running_kind_are_exhaustive() {
        let args = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            RunMode::parse(&args(&["--root", "/r"])),
            Ok((RunMode::Loop, args(&["--root", "/r"])))
        );
        assert_eq!(
            RunMode::parse(&args(&["--once", "--root", "/r"])),
            Ok((RunMode::Once, args(&["--root", "/r"])))
        );
        assert_eq!(
            RunMode::parse(&args(&["--drain", "--root", "/r"])),
            Ok((RunMode::Drain, args(&["--root", "/r"])))
        );
        assert!(RunMode::parse(&args(&["--once", "--drain"])).is_err());

        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let task_gate = Running {
            mission: 1,
            source: "/s".to_string(),
            task: 42,
            shares_server: false,
            jobs: 1,
            owner: None,
            stop: Arc::new(Stop::default()),
            halt: Arc::new(gate::Halt::default()),
            judging: String::new(),
            handle: std::thread::spawn(move || {
                let _ = rx.recv();
            }),
        };
        assert_eq!(task_gate.kind(), RunningKind::Task(42));
        assert_eq!(task_gate.kind().task(), Some(42));
        assert_eq!(task_gate.kind().owner(), None);
        drop(tx);
        let _ = task_gate.handle.join();

        let owner_gate = Running {
            mission: 1,
            source: "/s".to_string(),
            task: 0,
            shares_server: false,
            jobs: 1,
            owner: Some(99),
            stop: Arc::new(Stop::default()),
            halt: Arc::new(gate::Halt::default()),
            judging: String::new(),
            handle: std::thread::spawn(|| {}),
        };
        assert_eq!(owner_gate.kind(), RunningKind::Owner(99));
        assert_eq!(owner_gate.kind().task(), None);
        assert_eq!(owner_gate.kind().owner(), Some(99));
        let _ = owner_gate.handle.join();
    }

    #[test]
    fn wall_clock_regression_parses_and_handles_room_wait_and_red_without_panic() {
        let mut row = base_mission_json();
        let obj = row.as_object_mut().expect("object");
        obj.insert("source".to_string(), json!("/srv/repo.git"));
        obj.insert("now_ms".to_string(), json!(500));
        obj.insert("gate_room_task".to_string(), json!(7));
        obj.insert("gate_room_since_ms".to_string(), json!(2000));
        obj.insert("gate_room_last_ms".to_string(), json!(1000));
        obj.insert("gate_room_waits".to_string(), json!(1));
        obj.insert(
            "red".to_string(),
            json!({
                "main": "deadbeefdeadbeef",
                "scenario": "01.sh",
                "since_ms": 3000,
                "latest_ms": 1000,
            }),
        );
        let task = parse_task(&[("id", json!(7))]).expect("task");

        let mut missions = parse_gated_missions(json!([row])).expect("parse backward clock row");
        assert_eq!(missions.len(), 1);
        let mission = &mut missions[0];

        // room_wait and gate_wait handle last_ms < since_ms and now_ms < last_ms safely.
        assert_eq!(
            room_wait(mission, 7, 500),
            Some(Duration::from_millis(
                u64::try_from(ROOM_BACKOFF.as_millis()).expect("ms") + 500
            ))
        );
        assert_eq!(
            room_wait(mission, 7, 1500),
            Some(Duration::from_millis(
                u64::try_from(ROOM_BACKOFF.as_millis()).expect("ms") - 500
            ))
        );
        assert_eq!(
            room_wait(mission, 7, 1000 + 300_000),
            None,
            "wait expires once backoff elapses past last_ms"
        );
        assert!(matches!(gate_wait(mission, &task), Some((Wait::Room, _))));

        // Red checks and elapsed display saturate cleanly when now < latest_ms < since_ms.
        let integrator = Integrator::new(
            PathBuf::from("/tmp/fix-pr248-clock-unused"),
            PathBuf::from("/tmp/fix-pr248-clock-gate.sh"),
            Vec::new(),
            crate::gate::Room::from_env(|_| None),
            1,
        );
        assert_eq!(
            integrator.red_holds(mission, "/srv/repo.git", "deadbeefdeadbeef", &task, None),
            RedHold::Held
        );
        assert_eq!(red_for(500i64.saturating_sub(3000)), "0 min");

        // Once the database clock advances past latest_ms + red_probe_ms, probing resumes normally.
        mission.now_ms = Some(1000 + integrator.red_probe_ms);
        assert_eq!(
            integrator.red_holds(mission, "/srv/repo.git", "deadbeefdeadbeef", &task, None),
            RedHold::Probe {
                scenario: "01.sh".to_string()
            }
        );

        // Extreme timestamp differences never panic or wrap.
        mission.gate_room_since_ms = Some(i64::MAX);
        mission.gate_room_last_ms = Some(i64::MIN);
        assert_eq!(room_wait(mission, 7, i64::MAX), None);
        assert_eq!(red_for(i64::MIN.saturating_sub(i64::MAX)), "0 min");
    }

    /// Fixture for the issue #373 ledger truth table: a red row on
    /// `red_main` whose append-only ledger already holds `probed_sha`, with
    /// the clock well inside the one-hour `MAIN_RED_PROBE_MS` backoff after
    /// the last red/probe times.
    fn red_ledger_fixture() -> (Mission, Integrator, &'static str, &'static str) {
        let red_main: &'static str = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let probed_sha: &'static str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut row = base_mission_json();
        let obj = row.as_object_mut().expect("object");
        obj.insert("source".to_string(), json!("/srv/repo.git"));
        obj.insert("now_ms".to_string(), json!(2_000));
        obj.insert(
            "red".to_string(),
            json!({
                "main": red_main,
                "scenario": "check-tests.sh",
                "since_ms": 3000,
                "latest_ms": 1000,
                "probed_ms": 1000,
                "probed_candidates": [probed_sha],
            }),
        );
        let mut missions = parse_gated_missions(json!([row])).expect("mission with a red ledger");
        let mission = missions.pop().expect("one mission");
        let mut integrator = Integrator::new(
            PathBuf::from("/tmp/fix-pr373-fresh-sha-unused"),
            PathBuf::from("/tmp/fix-pr373-fresh-sha-gate.sh"),
            Vec::new(),
            crate::gate::Room::from_env(|_| None),
            1,
        );
        integrator.red_probe_ms = 3_600_000;
        (mission, integrator, red_main, probed_sha)
    }

    #[test]
    fn fresh_candidate_sha_bypasses_red_probe_interval_but_ledger_sha_waits() {
        // Issue #373 Option (a): a candidate SHA the red ledger has never
        // probed bypasses the hourly interval once; a SHA already in the
        // ledger keeps the backoff; a task with no resolvable candidate is
        // interval-only.
        let (mission, integrator, red_main, probed_sha) = red_ledger_fixture();

        // The SHA already in the ledger keeps the interval backoff.
        let probed = parse_task(&[("id", json!(1)), ("candidate", json!(probed_sha))])
            .expect("a task whose candidate was already probed");
        assert_eq!(
            integrator.red_holds(
                &mission,
                "/srv/repo.git",
                red_main,
                &probed,
                probed.candidate.as_deref(),
            ),
            RedHold::Held,
            "a candidate SHA already probed on this red main must not bypass the wait"
        );

        // A brand-new SHA on the same red main probes immediately, hour or no hour.
        let fresh = parse_task(&[
            ("id", json!(2)),
            (
                "candidate",
                json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            ),
        ])
        .expect("a task with a fresh candidate");
        assert_eq!(
            integrator.red_holds(
                &mission,
                "/srv/repo.git",
                red_main,
                &fresh,
                fresh.candidate.as_deref(),
            ),
            RedHold::Probe {
                scenario: "check-tests.sh".to_string()
            },
            "a never-probed candidate SHA is the repair the red waits for"
        );

        // Every distinct fresh SHA gets its own immediate probe.
        let another = parse_task(&[
            ("id", json!(3)),
            (
                "candidate",
                json!("cccccccccccccccccccccccccccccccccccccccc"),
            ),
        ])
        .expect("a second fresh candidate");
        assert!(matches!(
            integrator.red_holds(
                &mission,
                "/srv/repo.git",
                red_main,
                &another,
                another.candidate.as_deref(),
            ),
            RedHold::Probe { .. }
        ));

        // A task with no candidate keeps the legacy interval-only behavior.
        let no_candidate = parse_task(&[("id", json!(4))]).expect("a task without a candidate");
        assert_eq!(
            integrator.red_holds(
                &mission,
                "/srv/repo.git",
                red_main,
                &no_candidate,
                no_candidate.candidate.as_deref(),
            ),
            RedHold::Held
        );
    }

    #[test]
    fn red_probe_interval_repeats_ledger_sha_and_moved_main_is_not_held() {
        let (mut mission, integrator, red_main, probed_sha) = red_ledger_fixture();
        let probed = parse_task(&[("id", json!(1)), ("candidate", json!(probed_sha))])
            .expect("a task whose candidate was already probed");
        let fresh = parse_task(&[
            ("id", json!(2)),
            (
                "candidate",
                json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            ),
        ])
        .expect("a task with a fresh candidate");
        let no_candidate = parse_task(&[("id", json!(4))]).expect("a task without a candidate");

        // Once the interval elapses, both the no-candidate task and the
        // ledger-known SHA probe again (the backoff is the bound for repeats).
        mission.now_ms = Some(1_000 + integrator.red_probe_ms);
        assert_eq!(
            integrator.red_holds(
                &mission,
                "/srv/repo.git",
                red_main,
                &no_candidate,
                no_candidate.candidate.as_deref(),
            ),
            RedHold::Probe {
                scenario: "check-tests.sh".to_string()
            }
        );
        assert_eq!(
            integrator.red_holds(
                &mission,
                "/srv/repo.git",
                red_main,
                &probed,
                probed.candidate.as_deref(),
            ),
            RedHold::Probe {
                scenario: "check-tests.sh".to_string()
            }
        );

        // A red row naming a main that has since moved does not hold the new
        // main: the usual BASE_CHECK confirmation path judges it.
        assert_eq!(
            integrator.red_holds(
                &mission,
                "/srv/repo.git",
                "0123456789012345678901234567890123456789",
                &fresh,
                fresh.candidate.as_deref(),
            ),
            RedHold::No
        );
    }
}
