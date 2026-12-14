//! Alerts: what Spawn tells about itself.
//!
//! The supervisor once ran a hand-written monitor that printed into one
//! pane; nothing of it was recorded, its state lived in its process, and no
//! view of Spawn showed an alert. The loop now raises its own
//! (docs/fleet-architecture.md, "Alerts"): each transition is a control
//! record, `alert.fired` or `alert.cleared` (and `alert.updated`, an open
//! alert's current text and evidence), written through the owner-only
//! `spawn_alert_record`, folded into `spawn_alerts` and shown by
//! `spawn alerts --once`, `spawn alerts --follow` and `GET /api/alerts`.
//!
//! An alert fires once per occurrence and clears at most once, whatever
//! restarts: the key names the occurrence, the store refuses a second
//! `alert.fired` for a key, and the step reads the keys back on start, so a
//! restarted loop fires nothing twice and still knows what is open. It
//! clears only on evidence after what it fired on (objective 050; [`after`]):
//! a record later in the log than the alert's own `event_id`, or a reading
//! at or after its `reading_ms`. A restart reads the last week of records
//! again, and an older one clears nothing; the records a pass reads are
//! recorded one at a time, so a halt and its resume in one read end the
//! alert cleared, naming the resume. A
//! notice is an `alert.fired` with `notice: true`: it is news, never a
//! condition, and never clears.
//!
//! Every alert rests on a named record (its `event_id`) or on a recorded
//! reading (its measure and threshold): a task's state change, a mission's
//! counters, a judgement, an admission's wait, a backup's age, a crash line
//! in the database's log, MemAvailable under its threshold, the used space
//! of the filesystem holding `SPAWN_ALERT_TMPFS_PATH`. Nothing rests on the
//! step's memory (it is rebuilt from the record on start), on absence (no
//! backup record means no alert, never "no backup"), or on time without a
//! record.
//!
//! The kinds, their keys, when they fire and clear:
//!
//! Notices (`notice: true`, never cleared), for every mission:
//! - `task_state`, `task #<id>`, key `task_state:<task>:<event>`: a control
//!   record after which the task's state differs from before it (its
//!   `task.assigned`: from none). A record that leaves it as it was (an
//!   `aborted` or `stale` gating) is no notice.
//! - `mission_state`, `mission #<id>`, key `mission_state:<mission>:<event>`:
//!   a record after which any of the mission's `state`, `halted`,
//!   `gate_rejections`, `gate_aborts`, `gate_room_escalated` differs. The
//!   step folds `gate_rejections` as the store does, with the run's
//!   objective (`gate_rejection_objective`, read back on start): a cancel of
//!   a task of the objective every rejection of the run was ends the run
//!   (objective 053).
//! - `gate_base_disagrees`, `mission #<id>`, key
//!   `gate_base_disagrees:<event>`: a `task.gated` host fault with
//!   `base_disagrees` and `alert` true (objective 033).
//! - `command_failed`, `command #<id>`, key `command_failed:<command>`: a
//!   command that finished failed, an owner's note (`owner-note-…`, which a
//!   person sent) excepted.
//!
//! Conditions:
//! - `scenario_red`, `mission #<id>`, key
//!   `scenario_red:<mission>:<scenario>:<the first task.gated naming it>`:
//!   a gate of the mission found main red on the scenario (the record's
//!   `main_red_scenarios`: solved, as the same scenario, on an ancestor of
//!   the base, and unsolved on it; scripts/rsi/gate.sh, "Main red on a
//!   scenario"), where an unsolved objective says nothing. The text names
//!   the mission, the task whose gate saw it and the base's first 8 hex: an
//!   observation at the fired time, not a present fact (issue #71). Once
//!   per mission and scenario while it stays red; clears at the first later `accepted`
//!   gating of the mission that does not name it (an accepted gate judged
//!   every scenario on the base; a rejection may come before the base, so
//!   it clears nothing).
//! - `source_main_red`, the source path, key
//!   `source_main_red:<source>:<scenario>:<the ledger episode's since_ms>`:
//!   at a reading (every `SPAWN_ALERT_CHECK_SECS`), the `mission_source_reds`
//!   ledger lists a red EPISODE — the real identity is `(source, scenario)`,
//!   "this scenario is red on this source's main" — for a source whose main
//!   is red on a gate scenario (the integrator's believed `MainRed`: the
//!   gate failed on `Class::Work`, no connection/database fault, no crash,
//!   and the probe found no green main). A source red on two checks at once
//!   is two episodes, two rows and two keys, each with its own evidence.
//!   This is the blind spot closed after main stayed red on
//!   `check-tests.sh` for 69.5 h while every candidate verdict was recorded
//!   `host_fault` and no alert named the red main: the ledger row already
//!   existed, only its surface was missing. The text names the scenario,
//!   how long the episode has lasted (`since_ms`, preserved by the fold
//!   across later red records that move the commit/failures), the exact
//!   failing-test count and the first three test names (the store bounds
//!   the names to five; failure messages are never dumped). Fires at the
//!   first reading after the row appears — within one check pass — with no
//!   threshold and no env knob; a moved commit/failure set updates the same
//!   alert in place; clears at the reading whose ledger no longer lists the
//!   exact episode key: the row is gone (`source.main_green` is
//!   scenario-scoped and deletes the matching `(source, scenario)` row), or
//!   a same-source new episode with a new `since_ms` replaces the stale
//!   open key in the same pass — the path that matters after a restart or
//!   failed read tick missed the green pass. Reconciliation is by the full
//!   `kind:source:scenario:since_ms` key, not by source alone, so one
//!   scenario's green clears only its own alert and the old critical alert
//!   clears instead of stacking beside the new one. A key the owner judged
//!   is not re-fired for the same episode; a later green-and-red is a new
//!   `since_ms` key. The source-level probe accounting (has this candidate
//!   SHA already been probed on this red main?) is a separate concept in
//!   `mission_source_red_probes`, keyed by source alone, joined onto every
//!   scenario row; it is not part of the alert identity and is reaped only
//!   when the source's last red episode ends.
//! - `host_fault_streak`, `mission #<id>`, key
//!   `host_fault_streak:<mission>:<the run's first task.gated event id>`:
//!   at a reading, a mission's current trailing run of consecutive
//!   `task.gated` `host_fault` verdicts (any other verdict breaks the run)
//!   has reached `Settings.host_fault_streak` (fixed default 5, injected at
//!   the configuration boundary; deliberately no `SPAWN_ALERT_*` env
//!   reader, ADR-013). The red-main path records each verdict as
//!   `host_fault` with evidence `main_red` and increments no mission
//!   counter: `HALT_AFTER = 3` in `integrate.rs` applies only to
//!   consecutive `gate_aborts` (the `mission_halted` path; a run of
//!   `gate_rejections` halts nothing), plain `gate_host_faults` "counts
//!   toward no halt"
//!   (`sql/schema.sql`) and only drives doubling backoff plus one
//!   supervisor escalation at `HOST_FAULT_ESCALATE_AT = 2`, and a
//!   self-disagreeing base alerts once at `BASE_DISAGREES_ALERT_AT = 3`;
//!   the `main_red` path advances neither counter and escalates not at
//!   all, so the 19-verdict, 69.5 h incident produced no `mission_halted`
//!   and no streak alert. The fixed threshold 5 sits above transient 1-4
//!   verdict blips and both existing escalation points. Mission level gives
//!   exactly one backstop alert per run (task level would storm when one
//!   red main spins many tasks; the shared root cause is already named once
//!   per source by `source_main_red`); the text carries the count, the
//!   `main_reds`/`other_host_faults` split, the run's start and span and
//!   the distinct task ids in evidence, and cross-references
//!   `source_main_red` only when `main_reds > 0` — a pure other-fault run
//!   points at the gate logs and host-fault records instead. Count growth
//!   updates the same key in place; a breaking verdict, the mission
//!   closing, or the run leaving the reading clears it. A run the owner
//!   judged under its stable key is not re-fired; the next run has a new
//!   first-event key.
//! - `validator_defect`: a validator (a regression) that fails on the base
//!   too, run again in the gate (scripts/rsi/gate.sh, "Three classes of a
//!   failing regression"), in either of two records, each its own alert
//!   (evidence `owner`, and `missions`, the missions it is about):
//!   - a task's `task.gated` `host_fault` with evidence `validator_defect`,
//!     `mission #<id>`, key `validator_defect:<mission>:<scenario>:<event>`:
//!     no candidate that fails it gets a verdict. Also clears at the
//!     mission's next `accepted` or `rejected` gating;
//!   - an owner's accepted landing (`source.moved` with
//!     `validator_defects`), `<source> (mission #<id>, ...)`, key
//!     `validator_defect:<source>:<scenario>:<event>`: one per source and
//!     scenario, about the moved missions that are not closed (none: no
//!     alert), naming `source` and `missions` (objective 056).
//!
//!   Either clears from the record (`cleared_evidence` `cause` and
//!   `event_id`): `passed`, a later gating of a mission it names (or a
//!   landing of its source) lists the scenario in `passed` or `reused`;
//!   `gone`, a later gating of a mission it names carries `scenario_names`
//!   without it, or at a reading no gate directory of an open mission on its
//!   source holds it (`reading_ms` and `gates`, no `event_id`); `closed`, every mission it names is closed; `quarantined`,
//!   a gate names it so.
//! - `task_parked`, `task #<id>`, key `task_parked:<task>:<event>`
//!   (sync/design-load-sensitive-bound.md): the integrator's load-sensitive
//!   bound parked the task, its `task.gated` `host_fault` with evidence
//!   `load_sensitive_parked`: its pushed commit was load-sensitive twice, so
//!   it is not judged again until a new commit is pushed or a person
//!   releases it. Names the scenarios and each one's root-fix owner, and the
//!   command that releases it (`spawn task release`). One open per task.
//!   Clears at the task's `task.released`, at a later verdict on it but
//!   `no_room` and `stale` (which judge nothing, as the store's fold keeps
//!   it parked then), or at its `task.landed`, `task.cancelled`,
//!   `task.aborted` or `task.over_budget` (each ends the task, and the
//!   store's fold takes it out of the bound); and at start, when the mirror
//!   finds the task no longer parked by that record (one parked while the
//!   step was down fires then).
//! - `task_undelivered`, `task #<id>`, key
//!   `task_undelivered:<task>:<its task.assigned event>`: in `assigned`
//!   longer than `SPAWN_ALERT_UNDELIVERED_SECS` (default 300) while its
//!   agent holds no delivered or reported task; clears at the record that
//!   moves it.
//! - `task_revise_stalled`, `task #<id>`, key
//!   `task_revise_stalled:<task>:<the revise-entry record's at_ms>`: a task
//!   in `revise` (a rejected/conflict/incompatible gate or a send-back) with
//!   no new `task.delivered` (the worker's rework) for
//!   `SPAWN_ALERT_TASK_REVISE_STALL_SECS` (default 3600; 0 disables). This is
//!   the loop the 2026-12-04 watchdog measurement found dark for hours: a
//!   non-accepting verdict followed by no handoff. Clears when the task
//!   leaves `revise`; a later re-entry starts a new episode keyed by the new
//!   entry time. A paused or closed mission suppresses it.
//! - `task_gate_wait_stalled`, `task #<id>`, key
//!   `task_gate_wait_stalled:<task>:<the reported-entry record's at_ms>`, plus
//!   `:<gate job>` once a remote gate run has been leased in the episode
//!   (#742): a
//!   task in `reported` on a mission configured with a gate directory
//!   (`mission_missions.gate` not null, set by `mission_configure` with a
//!   non-empty gate; a plain `mission_add` leaves the accept default
//!   `review` and never watches this kind) still waiting for a gate verdict
//!   for `SPAWN_ALERT_TASK_GATE_WAIT_STALL_SECS` (default 7800 s = 130 min;
//!   0 disables). The default sits above the integrator's 120-min
//!   `SPAWN_GATE_WALL_CLOCK_MINUTES` so a gate still inside its own budget is
//!   not alerted; the measured silent loops (a judging error recorded as
//!   nothing, or a backoff no longer honoured) left the single gate slot
//!   burned with zero gate starts for hours. Host-fault verdicts leave the
//!   task `reported` and do not re-time the episode. A remote gate job the
//!   ledger reads as judging the task now (state `leased`, its lease
//!   unexpired, inside the grant's own `timeout_s`) holds the watch and
//!   clears an open alert, naming the job: the gate's verdict is a
//!   `task.gated` record and the run writes none, so the ledger is the only
//!   record of it. When that run ends with a lease that lapsed, was removed,
//!   or passed its timeout, a wait still past the threshold alerts under
//!   its own key (`...:<since>:<job>`), which the store accepts because the
//!   episode's plain key may already have fired. Clears when a verdict or
//!   another record moves the task out of `reported`; a paused or closed
//!   mission suppresses it.
//! - `mission_halted`, `mission #<id>`, key
//!   `mission_halted:<mission>:<its mission.halted event>`: clears at the
//!   mission's `mission.resumed`.
//! - `postgres_crash`, `test` or `live`, key
//!   `postgres_crash:<subject>:<the line's stamp and [pid] as written, its
//!   spaces folded out so the key is one word>`: a
//!   log line holding `terminated by signal`, `No space left` or `could not
//!   resize`, stamped within the day; clears at the first `database system
//!   is ready to accept connections` line after it, or after
//!   `SPAWN_ALERT_PG_QUIET_SECS` (default 900) with no such line.
//! - `server_error`, `serve` or `node-gateway`, key
//!   `server_error:<service>:<fingerprint>:<first_at_ms>` (issue #444,
//!   R2 round-2 keying; alerts/server_errors.rs): the redacted JSONL spool
//!   (`SPAWN_SERVER_ERRORS_LOG`, default
//!   `~/.local/share/spawn-rsi/server-errors.jsonl`) the two serving
//!   binaries append every HTTP `>= 500` response, every caught request
//!   panic and every static `/overload` admission 503 to, each summary
//!   truncated on a UTF-8 boundary and scrubbed of query/fragment,
//!   credentials in headers/cookies/URL authority and raw secrets before
//!   `spawn_core::redact`; each fingerprint normalizes pure numeric path
//!   segments first, then long hex/UUID runs. Records aggregate into
//!   episodes: one Fire per episode key the store has never held, then
//!   `alert.updated` as count/first/last/route/sample/build SHA grow. An
//!   episode clears only after
//!   `SPAWN_ALERT_SERVER_ERROR_QUIET_SECS` (default 1800) with no new
//!   record of the shape; a later recurrence starts a NEW episode keyed
//!   with its own first timestamp and fires again (fired → quiet-cleared →
//!   recurring is not one lifetime key). On startup the reader seeds open
//!   episodes from the store and takes an immutable per-shape watermark of
//!   the latest cleared `last_at_ms`, so spool overlap across a restart is
//!   deduplicated while two same-millisecond records on an empty database
//!   still count together. The tail reader tracks `(dev, ino, offset)` with
//!   a raw-byte carry and drains `<spool>.1` when a rotation's backup
//!   identity matches the saved cursor. At most 256 active shapes per
//!   service fold the excess into one bounded `overflow` episode.
//! - `source_away`, `mission #<id>`, key `source_away:<mission>:<reading
//!   ms>`, evidence its `source`: at two readings in a row, a source of an
//!   open or active mission that is a path on this host (absolute) is not a
//!   directory, or not one git can read (`git ls-remote --heads` fails, or a
//!   take-back of a branch gone from its mirror failed to fetch from it in
//!   the last 120 s: objective 205 R5): an unmounted volume, a moved
//!   checkout, an empty directory in its place (one reading only
//!   notes it, so a path that comes and goes does not flap). Its agents' branches
//!   are not published to it until it is back (the pusher retries, and says
//!   so only once, in its log: fix-core-b item 6). One per mission and
//!   source while it is away; clears at the first reading that finds the
//!   directory, or once the mission no longer has the source or is no
//!   longer open or active. The supervisor hears of each, and of its end
//!   (dispatch's digest, `source_away_news`).
//! - `memory_low`, `host`, key `memory_low:<reading ms>`: MemAvailable
//!   under `SPAWN_ALERT_MEMORY_LOW_MB` (default 4096); clears at or above
//!   `SPAWN_ALERT_MEMORY_OK_MB` (default 8192), the margin that keeps a host
//!   hovering at the threshold from flapping.
//! - `load_high`, `host`, key `load_high:<reading ms>`: the 15-minute load
//!   of the host the loop runs on, as a share of its cores (per-mille of
//!   one core) over `SPAWN_ALERT_LOAD_HIGH_PERMILLE` (default 900);
//!   clears under `SPAWN_ALERT_LOAD_OK_PERMILLE` (default 750). The
//!   15-minute load: a build fills the cores for minutes and is no alert.
//!   On 2026-12-10 this host sat at 96% for 23 hours behind eight orphaned
//!   test engines and nothing said so. It is this host alone: another
//!   node's load rides on its heartbeats and raises nothing.
//! - `tmpfs_high`, `host`, key `tmpfs_high:<reading ms>`: the used space of
//!   the filesystem holding `SPAWN_ALERT_TMPFS_PATH` (default `/tmp`) over
//!   `SPAWN_ALERT_TMPFS_HIGH_MB` (default 8000); clears under
//!   `SPAWN_ALERT_TMPFS_OK_MB` (default 6000). A threshold of 0 disables its
//!   check. Only a tmpfs is read (objective 215): on a path whose
//!   filesystem is not one (a `/tmp` on the root disk, whose "used" is the
//!   whole disk's) nothing fires, and an open one clears with `{path,
//!   not_tmpfs: true, fs_type: "0x<hex>", reading_ms}`; free disk is
//!   `disk_low`'s. A path statfs cannot read is a line in the loop's log.
//! - `disk_low`, `host`, key `disk_low:<reading ms>` (objective 204): the
//!   free space of the filesystem holding the workspace root
//!   (`SPAWN_WORKSPACE_ROOT`, the Core lines' free disk) under
//!   `SPAWN_ALERT_DISK_LOW_GB` GiB; clears at or above
//!   `SPAWN_ALERT_DISK_OK_GB` (default 45). Off by default (0): the gate's
//!   scenarios run on a 15 GiB tmpfs, so the live loop's unit sets 40 and
//!   45. No workspace root, nothing read. Apart from the loop's own disk
//!   watch (crate disk.rs: `host.disk` under `SPAWN_DISK_WARN_GB`, dispatch
//!   held under `SPAWN_DISK_FLOOR_GB`), which it leaves as it is.
//! - `database_size`, `database <name>`, key `database_size:<name>:<reading
//!   ms>` (objective 074): every `SPAWN_ALERT_DATABASE_SECS` (default 600)
//!   the step reads the live database's size and its event log's bytes (the
//!   sum of `spawn_events.kind`'s stored size), and the size and schemas
//!   (other than `pg_*`, `information_schema` and `public`) of each test
//!   database it is given: the gates' (`SPAWN_TEST_DATABASE_URL`, role
//!   `test`) and the engines' (`SPAWN_FLEET_TEST_DATABASE_URL`, role
//!   `fleet_test`), each when set. A database at or above
//!   `SPAWN_ALERT_DATABASE_FLOOR_MB` (default 1024) and above
//!   `SPAWN_ALERT_DATABASE_RATIO` (default 10) times the log's bytes fires,
//!   evidence `{database, role, bytes, log_bytes, ratio, schemas}`; one open
//!   per database. Clears at the first reading that finds it no longer so,
//!   that reading its evidence. A test database that cannot be read is a
//!   line; its alert stays as it was. The fleet's test database once grew to
//!   2.7 GB (2533 schemas tests left) unmeasured, and was read as live bloat.
//! - `guardrail_out_of_range`, `guardrail <figure key>`, key
//!   `guardrail_out_of_range:<figure key>:<out since ms>` (objective 089):
//!   every `SPAWN_ALERT_GUARDRAIL_SECS` (default 300) the step reads the
//!   Core lines figures `GET /api/core-lines` gives, by the same code, the
//!   ranges file read at each reading. A figure out of its range at every
//!   reading for `SPAWN_GUARDRAIL_RAISE_SECS` (default 7200) fires, evidence
//!   `{line, key, name, value, range, out_since_ms, reading_ms}`; one open
//!   per figure. Clears once not out at any reading for
//!   `SPAWN_GUARDRAIL_CLEAR_SECS` (default 3600), evidence `{key, state,
//!   value, range, reading_ms}`, or at the next reading when the figure is
//!   gone (`state` `gone`). The holds live in the step's memory
//!   (alerts/guardrails.rs).
//! - `agent_stuck`, the session id, key `agent_stuck:<session>:<its
//!   observation>`: the session's latest `observation.recorded` says `stuck`
//!   at or above [`LIKELY`] (0.5), whatever the dispatcher does with it; a
//!   later observation still stuck fires nothing, and a session whose
//!   current execution has ended fires nothing; clears when the latest
//!   one is under 0.5, or when the session's current execution has ended,
//!   whatever the cause (stopped, exited, lost), with that end as evidence.
//!   An alert is a claim that someone must act (objective 057): none fires
//!   for an ephemeral worker (`agent_worker_*`; a resident outlives its
//!   tasks and takes other work) whose task is past its part (reported, gated, accepted,
//!   landing or held, landed: it waits on the gate, a reviewer or the
//!   owner), its open one clearing at the task record that moved it (that
//!   record's id its `event_id`), nor for the supervisor with nothing to
//!   dispatch (no question to the owner, no pending or told escalation of
//!   the attention view but a worker's own judgement while it holds its
//!   task, no mission of its own waiting for its first task), its open one
//!   clearing at the first pass that finds so. A worker's alert names its
//!   `task` and `command`, the one command that acts on it: `spawn task
//!   restart --id <task>` (a delivered task's). Its evidence and text also
//!   carry the observation's `ambiguity` (why the rules asked the model)
//!   and `progress_secs` (how long before it the engine last moved), when
//!   the observation records them, and its execution (`execution_event`).
//!   One the owner judged `false`, `stale` or `duplicate` holds its session
//!   (issue #80): no `agent_stuck` fires for it until its stuck stretch
//!   ends (a latest judgement under 0.5, a rules one with no `stuck`, the
//!   end of its execution or another execution current); rebuilt from the
//!   alert rows at start, so a restart does not fire it again.
//! - `judge_down`, the judge's name (`jev`), key `judge_down:<its
//!   host.judge down event>`: the model judge's watcher recorded `down` (two
//!   calls in a row failed after its last answer, crate judge_watch.rs) and
//!   no `up` after it, `SPAWN_ALERT_JUDGE_DOWN_SECS` (default 900) after the
//!   first of them failed (`first_failed_ms`): no call answered since. It
//!   rests on that record, not on the absence of judgements (a judge that
//!   is down writes few: the Observer records a failure once, not each
//!   retry). Clears at the `up` record, the first call answered, with its
//!   `failed_calls`; an `up` whose `down` is older than the history (a loop
//!   restarted during a week-long outage) clears the judge's open alert.
//! - `node_lost`, `node <name>`, key `node_lost:<name>:<its node.lost
//!   event>` (multi-host P1): raised and cleared only by the P1 SSH
//!   heartbeat worker, retired in ADR-008 Purge-2B; nothing raises one now,
//!   and this step never did (a spawn-node v1 node's liveness is its
//!   `spawn_node_state`).
//! - `admission_wait`, an execution's `agent_id` or a gate's `task #<id>`,
//!   key `admission_wait:<its admission.waiting event>`: an
//!   `admission.waiting` (029) older than `SPAWN_ALERT_ADMISSION_SECS`
//!   (default 600) with no `admission.admitted` of the same kind and agent
//!   or task after it; clears at that admitted.
//! - `backup_stale`, `dump` or `bundle`, key
//!   `backup_stale:<subject>:<the newest backup's event>`: the newest
//!   `backup.dumped` or `backup.bundled` older than
//!   `SPAWN_ALERT_BACKUP_DUMP_MAX_AGE_SECS` (default 7200, the hourly dump's
//!   schedule twice) or `SPAWN_ALERT_BACKUP_BUNDLE_MAX_AGE_SECS` (default
//!   93600, the daily bundle's day plus two hours); with no such record at
//!   all there is no alert; clears at a newer record, which growing old is a
//!   new occurrence.
//! - `backup_budget`, `r2`, key `backup_budget:<its record>`: a `backup.*`
//!   record with `over_alert` true (031) while none is open; clears at the
//!   first later one with `over_alert` false.
//! - `drill_failed`, subject `drill` for `backup.verified`, the controller
//!   name for a `backup.drilled.controllers` record that names one, the
//!   resource suffix (`missions`, `transcripts`, `sync`) for the flat
//!   `backup.drilled.*` drills, and `controllers` for the controller-less
//!   record a controllers run writes when its backup cannot be restored;
//!   key `drill_failed:<its record>`: any of those drill records with
//!   `ok` false, carrying the writer's `failure_category` and the reason
//!   summary in evidence/text. Clears at the next `ok` true record for the
//!   same subject; any per-controller record also clears a run-level
//!   `controllers` open, since reaching the per-controller loop means the
//!   run restored its bundle. Before PR #523 the four `backup.drilled.*`
//!   types were discarded by the feed's catch-all arm, so a controllers
//!   drill red for 40 hours reached neither alerts nor Home.
//! - `deploy_failed`, `deploy`, key `deploy_failed:<its record>`: a
//!   `deploy.finished` with `ok` false (deploy/deploy.sh, #54), while none
//!   is open; clears at the next with `ok` true, from any deploy. A deploy
//!   restarts the loop before it records how it ended, so a restarted step
//!   replays the `deploy.finished` records after the last one its
//!   `deploy_failed` alerts name, up to its watermark.
//! - `integrator_down`, `spawn-integrate`, key `integrator_down:<the first
//!   reading's ms>`: no backend holds the integrator's lock on this store
//!   (`pg_locks`, the lock `integrator_try_lock` takes) at every reading for
//!   `SPAWN_ALERT_INTEGRATOR_DOWN_SECS` (default 300, longer than a deploy's
//!   restart; 0 disables it) while a gated mission has a reported task that
//!   waits for a gate: open or active, not halted, its source held by no
//!   owner (a deploy and an owner's push hold it). Clears at the first
//!   reading that finds the lock held. It rests on readings: the first one
//!   that found the lock free is kept by the step, so a restarted loop
//!   starts the bound again (later, never sooner, never twice). The lock is
//!   read only while the step's fold has a reported task of a mission that
//!   is open and not halted, or this alert is open: an idle loop reads
//!   nothing more (objective 023).
//! - `controller_behind`, `mission #<id>`, key `controller_behind:<mission>:
//!   <the first reading's ms>`: at every reading for
//!   `SPAWN_ALERT_CONTROLLER_BEHIND_SECS` (default 1800; 0 disables it), the
//!   owner's latest landing on a gated mission's source (the latest
//!   `source.moved` record's `to`; the mission open or active, not halted,
//!   with a reported task) is newer than the controller its gate's
//!   scenarios come from (`controllers/<name>-<commit>`): a descendant of
//!   that commit. The integrator holds such a mission's gates until the
//!   deploy switches the controller (P22), and every owner's landing is
//!   followed by its deploy within a minute or so: a wait this long is a
//!   landing not deployed (deploy.sh's exit 5). A task's landing needs no
//!   deploy and counts for nothing. Clears at the first reading that finds
//!   the controller has the landing, or the mission no longer waiting
//!   (closed, halted, nothing reported). Read on the step's readings, only
//!   while its fold has such a reported task or this alert is open; the
//!   first reading behind is kept by the step, so a restarted loop starts
//!   the bound again (later, never sooner).
//! - `mission_idle`, `mission #<id>`, key `mission_idle:<mission>:<the
//!   record that ended its last task>` (objective 058): at a reading, a
//!   mission not closed that takes its work from an objective backlog
//!   (`objectives` on its record) has had no task in work since its last
//!   task ended (landed, accepted or cancelled), for
//!   `SPAWN_ALERT_MISSION_IDLE_SECS` (default 900; 0 disables it). Never for
//!   owner work, and never while the owner has the mission paused
//!   (`mission.paused`, objective 099). Clears at the mission's next
//!   `task.assigned`, its close or its pause (the cleared evidence names the
//!   record). The owner's resume of a pause (`mission.unpaused`) starts the
//!   idle time of a mission with no task in work again, from that record. A
//!   restart reads when the last task ended (or the unpause) from the store.
//! - `owner_request_waiting`, the source, key
//!   `owner_request_waiting:<request>` (S23): an owner's landing request
//!   (`source.push_requested`, `spawn mission push`) that has had no outcome
//!   (no `source.moved` or `source.push_refused` names it) for
//!   `SPAWN_ALERT_OWNER_REQUEST_SECS` (default 3600, longer than a gate and
//!   its backoff; 0 disables it): deploy-on-landing waits for such a
//!   request (deploy/on-landing.sh), so the integrator down or a judging
//!   that never ends stops every deploy. Evidence the request, its commit
//!   and the withdrawal that ends it (`spawn mission push --withdraw
//!   <request>`). Once per request; clears at its outcome. A restart reads
//!   the pending requests from the store (the integrator's queue) and
//!   clears an open one whose request ended meanwhile, naming the outcome.
//! - `cost_budget`, `mission #<id>`, key `cost_budget:<mission>:<the UTC
//!   day, YYYY-MM-DD>`: at a reading (every `SPAWN_ALERT_CHECK_SECS`), the
//!   mission's cost of the model calls timed in the current UTC day
//!   (crate::cost, priced when recorded) has reached its daily budget
//!   (`budget.daily_usd`, `spawn mission configure --daily-usd`). Once per
//!   mission and day, whatever restarts and however much more it spends;
//!   clears when the day ends, or at a reading that finds the budget removed
//!   or above the day's spend. A mission with no daily budget, or under it,
//!   raises none. It rests on the readings of the recorded costs.
//! - `unverified_landings`, `objectives`, key
//!   `unverified_landings:<the newest old landing's ms>:<the reading's ms>`
//!   (objective 135, lead-mac's review §2.8): at a reading (every
//!   `SPAWN_ALERT_CHECK_SECS`), objectives whose newest landing is on or
//!   after 2026-11-13 00:00 +08:00 (crate::verify's `LISTED_SINCE_MS`,
//!   when "Verified by:" became required) and whose newest verification
//!   after it is not a pass (`spawn verify list`'s rule) have landed
//!   `SPAWN_ALERT_UNVERIFIED_SECS` (default 86400, a day; 0 disables it and
//!   reads nothing) or more ago. Evidence how many (`old`), how many are
//!   unverified at all, the bound, the newest of the old landings, the
//!   listing's start and the reading. One open at a time: more growing old
//!   while it is open fire nothing. While it is open, a reading whose count
//!   (`old`) or newest old landing differs from its evidence records one
//!   `alert.updated` (objective 219): the same alert, its text and evidence
//!   as the count is now, with `fired_old`, the count it fired at; a reading
//!   that finds the same records nothing, and a restarted loop reads the
//!   evidence back from the table. An update is not a fire: nothing new is
//!   told. Clears at the first reading with none
//!   old; a fail recorded after a pass makes an objective unverified
//!   again, and a later reading fires a new one.
//! - `message_not_taken`, the session id, key `message_not_taken:<command>`,
//!   evidence the command, agent, session and whether it was typed
//!   (objective 045): a message (what the Bridge types for a command, with
//!   its marker) that no `message.taken` names `SPAWN_MESSAGE_TAKEN_SECS`
//!   (default 120) after it was recorded, or, if it waited for its turn,
//!   after the turn it waited behind ended (`spawn_command_message`): typed
//!   and never taken, or never typed. A typed one's evidence says how many
//!   transcript lines the Bridge recorded since the typing
//!   (`read_since_typed`, at most 100 counted, S17): with none, its text
//!   says Spawn has read nothing of the transcript since and cannot tell
//!   whether the agent took it, rather than that it did not. A typed message
//!   whose transcript moved after the typing (a positive count) fires nothing
//!   and leaves no pending bound (issue #66 Part 1). A command an older Spawn
//!   typed carries no marker (no `message.typed`) and is never one, nor is one
//!   sent while its session's transcript had held no marker yet. Once per
//!   message; clears when it is taken; else, typed, when a later message of
//!   its session is taken (objective 138: the agent went on past it, its marker
//!   missed; evidence `later_taken`, that command, and its `taken_at_ms`;
//!   another session's taking counts for nothing, and an untyped message is
//!   behind nothing the agent took); else when its session ends with it
//!   untaken (the execution it was typed into, or its own start's, ended);
//!   else, typed, when its transcript moved after the typing (evidence
//!   `read_since_typed`, the positive count). A message whose session ended
//!   first, a later message of whose session was taken first, or whose typed
//!   transcript moved first, fires nothing. Read on start (every message that
//!   can be one, and the open alerts), then when the log moved (the new
//!   commands, the pending messages due, the open alerts whose session took a
//!   message, ended or recorded a transcript event since) and when a pending
//!   one falls due.
//! - `archive_failed`, the agent, key `archive_failed:<agent>:<native>:<the
//!   occurrence's first archive.failed>` (objective 193, alerts/archives.rs):
//!   a transcript the archive copies nothing of, from the Bridge's
//!   `archive.failed` and `archive.resumed` (objective 179). Per transcript
//!   (agent and native session), an occurrence runs from its first
//!   `archive.failed` after the last `archive.resumed`; a repeat (a
//!   restarted Bridge says it again) or a new reason fires nothing more.
//!   Evidence `{agent_id, session_id, native, reason (scrubbed), since_ms,
//!   event_id}`, the line "the transcript archive of <agent> (session <s>,
//!   native session <n>) copies nothing: <reason>; unarchived since <time>
//!   UTC; at risk from Claude Code's cleanup". Clears at the transcript's
//!   next `archive.resumed`, each open one fired before it at once, so a
//!   failure after it in the same read is a new occurrence. A session that
//!   ended while failing keeps it open: its transcript is still at risk.
//!   The archive events are read after the last one read: at the first
//!   check, even on a log that does not move (from the first event, so a
//!   restarted loop rebuilds every occurrence), when the log moved, and
//!   again after a read that failed.
//! - `model_auth`, the session id, key
//!   `model_auth:<its execution.interrupted>`: an `execution.interrupted`
//!   (028) with cause `model_auth`; clears at that execution's
//!   `execution.cleared`.
//!
//! When: a record-borne alert is recorded within one pass of its record; a
//! host reading or a log line within `SPAWN_ALERT_CHECK_SECS` (default 30)
//! and one pass; a bound within one pass of falling due, never before,
//! measured on the database's clock from the record's `recorded_at_ms`. The
//! step runs when the event watermark moved or one of its timers is due, and
//! an idle pass reads the watermark once and nothing else (objective 023).
//! Like the disk watch it never fails a pass: an error is said and tried at
//! the next check.
//!
//! [`after`]: record::after
//! [`LIKELY`]: stuck::LIKELY

mod archives;
mod budgets;
mod cli;
mod databases;
mod defects;
mod gates;
mod guardrails;
mod host;
mod host_fault_streaks;
mod integrator;
mod messages;
mod missions;
mod notices;
mod operations;
mod owner_requests;
mod parked;
mod postgres_log;
mod record;
mod scrub;
mod server_errors;
mod settings;
mod source_reds;
mod sources;
mod start;
mod state;
mod step;
mod stuck;
mod tasks;
mod time;
mod unverified;

pub(crate) use cli::{JUDGE_USAGE, USAGE, active_window, alert, command, window};
pub(crate) use scrub::scrub;
pub(crate) use settings::test_database_urls;
pub(crate) use state::{Event, Monitor};
pub(crate) use time::time_text;

// Named outside the alerts by tests only.
#[cfg(test)]
pub(crate) use host::{TMPFS_MAGIC, fs_type};
#[cfg(test)]
pub(crate) use settings::Settings;
#[cfg(test)]
pub(crate) use state::Dispatch;

#[cfg(test)]
mod tests;
